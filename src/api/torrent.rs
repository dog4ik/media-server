use std::{convert::Infallible, path::PathBuf, str::FromStr};

use anyhow::Context;
use axum::{
    Json,
    extract::{FromRequest, Multipart, State},
    response::{
        Sse,
        sse::{Event, KeepAlive},
    },
};
use axum_extra::extract::OptionalQuery;
use reqwest::StatusCode;
use serde::{Deserialize, Deserializer};
use tokio_stream::{Stream, StreamExt};
use torrent::{DownloadParams, MagnetLink, TorrentFile};

use crate::{
    AppError,
    api::{Path, Query},
    app_state::AppState,
    config,
    metadata::ParentMediaType,
    torrent::{
        Action, Priority, SessionState, TorrentClient, TorrentState, torrent_contents::TorrentInfo,
    },
};

use super::{StringIdQuery, TorrentIndexQuery};
use utoipa_axum::{router::OpenApiRouter, routes};

#[derive(Debug, Clone, utoipa::ToSchema)]
#[schema(value_type = String)]
pub struct InfoHash(pub [u8; 20]);

#[derive(Debug, Deserialize, utoipa::ToSchema, utoipa::IntoParams)]
pub struct DownloadContentHint {
    pub content_type: ParentMediaType,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct TorrentDownloadPayload {
    // TODO: look up how other clients handle paths
    // They must be cross platform
    pub save_location: String,
    pub enabled_files: Option<Vec<usize>>,
    pub magnet_link: String,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub struct ResolveMagnetLinkPayload {
    pub magnet_link: String,
    /// Content type
    pub content_type: Option<ParentMediaType>,
}

impl<'de> Deserialize<'de> for InfoHash {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct HexVisitor;

        impl serde::de::Visitor<'_> for HexVisitor {
            type Value = InfoHash;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a hex string representing 20 bytes")
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                InfoHash::from_str(v).map_err(E::custom)
            }
        }

        deserializer.deserialize_str(HexVisitor)
    }
}

impl InfoHash {
    /// Hex string of info hash
    pub fn hex(&self) -> String {
        self.to_string()
    }
}

impl FromStr for InfoHash {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        anyhow::ensure!(s.len() == 40);
        pub fn decode_hex(s: &str) -> Result<Vec<u8>, std::num::ParseIntError> {
            (0..s.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&s[i..i + 2], 16))
                .collect()
        }
        let bytes = decode_hex(s)?;
        let mut array = [0u8; 20];
        array.copy_from_slice(&bytes);
        Ok(Self(array))
    }
}

impl AsRef<[u8; 20]> for InfoHash {
    fn as_ref(&self) -> &[u8; 20] {
        &self.0
    }
}

impl From<InfoHash> for [u8; 20] {
    fn from(val: InfoHash) -> Self {
        val.0
    }
}

impl std::fmt::Display for InfoHash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:x}", bytes::Bytes::copy_from_slice(&self.0))
    }
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct PriorityPayload {
    files: Vec<usize>,
    priority: Priority,
}

#[derive(Debug, utoipa::ToSchema)]
pub struct MultipartTorrent {
    #[schema(value_type = Option<String>)]
    save_location: PathBuf,
    #[schema(format = Binary, value_type = String, content_media_type = "application/octet-stream")]
    torrent_file: TorrentFile,
}

impl MultipartTorrent {
    pub async fn from_multipart(mut multipart: Multipart) -> anyhow::Result<Self> {
        let mut save_location = None;
        let mut torrent_file = None;
        while let Ok(Some(field)) = multipart.next_field().await {
            if let Some("save_location") = field.name() {
                save_location = field.text().await.ok().map(Into::into);
                continue;
            }
            let data = field.bytes().await?;
            torrent_file = Some(TorrentFile::from_bytes(data)?);
        }
        Ok(Self {
            torrent_file: torrent_file.context("get torrent file")?,
            save_location: save_location.context("get save location")?,
        })
    }
}

impl<S> FromRequest<S> for MultipartTorrent
where
    S: Send + Sync,
{
    type Rejection = AppError;

    /// Perform the extraction.
    async fn from_request(req: axum::extract::Request, state: &S) -> Result<Self, Self::Rejection> {
        let multipart = Multipart::from_request(req, state)
            .await
            .map_err(|_| AppError::bad_request("failed to extract multipart from request"))?;
        let res = MultipartTorrent::from_multipart(multipart).await?;
        Ok(res)
    }
}

/// Get list of all torrents
#[utoipa::path(
    get,
    path = "/torrent/all",
    responses(
        (status = 200, body = Vec<TorrentState>),
    ),
    tag = "Torrent",
)]
async fn all_torrents(State(client): State<&'static TorrentClient>) -> Json<Vec<TorrentState>> {
    Json(client.all_downloads().await)
}

/// Get full session state
#[utoipa::path(
    get,
    path = "/torrent/session_state",
    responses(
        (status = 200, body = SessionState),
    ),
    tag = "Torrent",
)]
async fn session_state(State(client): State<&'static TorrentClient>) -> Json<SessionState> {
    Json(client.fetch_session_state().await)
}

/// Set file priority
#[utoipa::path(
    post,
    path = "/torrent/{info_hash}/files_priority",
    params(
        ("info_hash", description = "Hex encoded info_hash of the torrent"),
    ),
    request_body = PriorityPayload,
    responses(
        (status = 200),
    ),
    tag = "Torrent",
)]
#[tracing::instrument(skip_all, fields(%info_hash))]
async fn set_files_priority(
    Path(info_hash): Path<InfoHash>,
    State(client): State<&'static TorrentClient>,
    Json(payload): Json<PriorityPayload>,
) -> crate::Result<()> {
    let priority: torrent::Priority = payload.priority.into();
    client
        .update_files_priority(info_hash.as_ref(), payload.files, priority)
        .await?;

    Ok(())
}

/// Open torrent using magnet link
#[utoipa::path(
    post,
    path = "/torrent/open",
    request_body = TorrentDownloadPayload,
    responses(
        (status = 201, description = "Torrent is added"),
        (status = 400, description = "Magnet link is incorrect", body = AppError),
        (status = 500, description = "Failed to add torrent", body = AppError),
    ),
    tag = "Torrent",
)]
#[tracing::instrument(skip_all)]
async fn open_torrent(
    State(AppState { torrent_client, .. }): State<AppState>,
    Json(payload): Json<TorrentDownloadPayload>,
) -> crate::Result<StatusCode> {
    let magnet_link = MagnetLink::from_str(&payload.magnet_link)
        .map_err(|_| AppError::bad_request("Failed to parse magnet link"))?;
    let tracker_list = magnet_link.all_trackers().ok_or(AppError::bad_request(
        "Magnet links without tracker list are not supported",
    ))?;
    let info = torrent_client.resolve_magnet_link(&magnet_link).await?;
    let mut files_priorities = vec![torrent::Priority::Disabled; info.files_amount()];
    let enabled_files = payload
        .enabled_files
        .unwrap_or_else(|| (0..info.files_amount()).collect());
    for enabled_idx in &enabled_files {
        if let Some(priority) = files_priorities.get_mut(*enabled_idx) {
            *priority = torrent::Priority::Medium;
        }
    }
    let save_location = PathBuf::from(payload.save_location);
    tracing::debug!("Selected torrent output: {}", save_location.display());
    let params = DownloadParams::empty(info, tracker_list, files_priorities, save_location);
    torrent_client.add_torrent(params).await?;

    Ok(StatusCode::CREATED)
}

/// Parse .torrent file
#[utoipa::path(
    post,
    path = "/torrent/parse_torrent_file",
    params(
        ("content_type" = Option<ParentMediaType>, Query, description = "Content type"),
        ("metadata_provider" = Option<crate::metadata::MetadataProvider>, Query, description = "Metadata provider"),
        ("metadata_id" = Option<String>, Query, description = "Metadata id"),
    ),
    request_body(content = inline(MultipartTorrent), content_type = "multipart/form-data"),
    responses(
        (status = 200, body = TorrentInfo),
        (status = 400, description = "Failed to parse torrent file", body = AppError),
    ),
    tag = "Torrent",
)]
async fn parse_torrent_file(
    State(AppState {
        db,
        providers_stack,
        http_client,
        ..
    }): State<AppState>,
    OptionalQuery(hint): OptionalQuery<DownloadContentHint>,
    MultipartTorrent { torrent_file, .. }: MultipartTorrent,
) -> crate::Result<Json<TorrentInfo>> {
    let content_type = hint.map(|hint| hint.content_type);
    let torrent_info = TorrentInfo::new(
        &torrent_file.info,
        db,
        http_client,
        content_type,
        providers_stack,
    )
    .await;
    Ok(Json(torrent_info))
}

/// Open .torrent file
#[utoipa::path(
    post,
    path = "/torrent/open_torrent_file",
    request_body(content = inline(MultipartTorrent), content_type = "multipart/form-data"),
    responses(
        (status = 200),
        (status = 400, description = "Failed to parse/open torrent file", body = AppError),
    ),
    tag = "Torrent",
)]
async fn open_torrent_file(
    State(app_state): State<AppState>,
    MultipartTorrent {
        save_location,
        torrent_file,
    }: MultipartTorrent,
) -> crate::Result<()> {
    let file_priorities = (0..torrent_file.info.files_amount())
        .map(|_| torrent::Priority::default())
        .collect();
    let trackers = torrent_file.all_trackers();
    let download_params =
        DownloadParams::empty(torrent_file.info, trackers, file_priorities, save_location);

    app_state
        .torrent_client
        .add_torrent(download_params)
        .await?;
    Ok(())
}

/// Resolve magnet link
#[utoipa::path(
    get,
    path = "/torrent/resolve_magnet_link",
    params(
        ResolveMagnetLinkPayload,
        ("metadata_provider" = Option<crate::metadata::MetadataProvider>, Query, description = "Metadata provider"),
        ("metadata_id" = Option<String>, Query, description = "Metadata id"),
    ),
    responses(
        (status = 200, body = TorrentInfo),
        (status = 400, description = "Failed to parse magnet link", body = AppError),
    ),
    tag = "Torrent",
)]
#[tracing::instrument(skip_all)]
async fn resolve_magnet_link(
    State(AppState {
        db,
        torrent_client,
        http_client,
        providers_stack,
        ..
    }): State<AppState>,
    Query(payload): Query<ResolveMagnetLinkPayload>,
) -> crate::Result<Json<TorrentInfo>> {
    let magnet_link = MagnetLink::from_str(&payload.magnet_link)
        .map_err(|_| AppError::bad_request("Failed to parse magnet link"))?;
    let info = torrent_client.resolve_magnet_link(&magnet_link).await?;
    let torrent_info = TorrentInfo::new(
        &info,
        db,
        http_client,
        payload.content_type,
        providers_stack,
    )
    .await;
    Ok(Json(torrent_info))
}

#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct IndexMagnetLink {
    magnet_link: String,
}

/// Get magnet link by torrent provider index
#[utoipa::path(
    get,
    path = "/torrent/index_magnet_link",
    params(
        StringIdQuery,
        TorrentIndexQuery,
    ),
    responses(
        (status = 200, body = IndexMagnetLink),
        (status = 404, description = "Failed to obtain magnet link", body = AppError),
    ),
    tag = "Torrent",
)]
async fn index_magnet_link(
    Query(TorrentIndexQuery { provider }): Query<TorrentIndexQuery>,
    Query(StringIdQuery { id }): Query<StringIdQuery>,
    State(app_state): State<AppState>,
) -> crate::Result<Json<IndexMagnetLink>> {
    let index = app_state
        .providers_stack
        .torrent_index(dbg!(provider))
        .ok_or(AppError::bad_request("Torrent index is not found"))?;
    let link = index.fetch_magnet_link(&id).await?;
    Ok(Json(IndexMagnetLink {
        magnet_link: link.to_string(),
    }))
}

/// Get fresh full torrent state
#[utoipa::path(
    get,
    path = "/torrent/{info_hash}/state",
    params(
        ("info_hash", description = "Hex encoded info_hash of the torrent"),
    ),
    responses(
        (status = 200, body = TorrentState),
        (status = 404, description = "Torrent not found", body = AppError),
    ),
    tag = "Torrent",
)]
#[tracing::instrument(skip_all, fields(%info_hash))]
async fn torrent_state(
    State(client): State<&'static TorrentClient>,
    Path(info_hash): Path<InfoHash>,
) -> crate::Result<Json<TorrentState>> {
    let progress = client
        .full_progress(info_hash.as_ref())
        .await
        .ok_or(AppError::not_found("Torrent is not found"))?;
    Ok(Json(progress))
}

/// SSE stream of torrent updates
#[utoipa::path(
    get,
    path = "/torrent/updates",
    responses(
        (status = 200, body = [u8]),
    ),
    tag = "Torrent",
)]
async fn updates(
    State(client): State<&'static TorrentClient>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let channel = &client.progress_broadcast.clone();
    let rx = channel.subscribe();

    let stream = tokio_stream::wrappers::BroadcastStream::new(rx).map(|item| {
        if let Ok(item) = item {
            Ok(Event::default().json_data(item).unwrap())
        } else {
            Ok(Event::default())
        }
    });

    Sse::new(stream).keep_alive(KeepAlive::default())
}

/// Validate torrent by info hash
#[utoipa::path(
    post,
    path = "/torrent/{info_hash}/validate",
    params(
        ("info_hash", description = "Hex encoded info_hash of the torrent"),
    ),
    responses(
        (status = 202),
        (status = 404, description = "Torrent is not found", body = AppError),
    ),
    tag = "Torrent",
)]
#[tracing::instrument(skip_all, fields(%info_hash))]
async fn validate_torrent(
    Path(info_hash): Path<InfoHash>,
    State(client): State<&'static TorrentClient>,
) -> crate::Result<StatusCode> {
    client
        .get_download(&info_hash.0)
        .ok_or(AppError::not_found("Torrent is not found"))?;
    client.validate(info_hash.0).await;
    Ok(StatusCode::ACCEPTED)
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct BatchActionPayload {
    hashes: Vec<InfoHash>,
    action: Action,
}

/// Run action on a list of torrents
#[utoipa::path(
    post,
    path = "/torrent/batch_action",
    request_body = BatchActionPayload,
    responses(
        (status = 202),
    ),
    tag = "Torrent",
)]
async fn batch_action(
    State(client): State<&'static TorrentClient>,
    Json(BatchActionPayload { hashes, action }): Json<BatchActionPayload>,
) -> crate::Result<StatusCode> {
    if action == Action::Abort {
        client.remove_downloads(&hashes).await;
    }
    client
        .client
        .handle()
        .batch_action(hashes.into_iter().map(Into::into).collect(), action.into())
        .await;
    Ok(StatusCode::ACCEPTED)
}

/// Remove torrent by its info hash
#[utoipa::path(
    delete,
    path = "/torrent/{info_hash}",
    params(
        ("info_hash", description = "Hex encoded info_hash of the torrent"),
    ),
    responses(
        (status = 200),
        (status = 404, description = "Torrent is not found", body = AppError),
    ),
    tag = "Torrent",
)]
#[tracing::instrument(skip_all, fields(%info_hash))]
async fn delete_torrent(
    Path(info_hash): Path<InfoHash>,
    State(client): State<&'static TorrentClient>,
) -> crate::Result<()> {
    client
        .remove_download(info_hash.0)
        .await
        .ok_or(AppError::not_found("Torrent is not found"))?;
    Ok(())
}

#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct TorrentDefaultLocation {
    movie_location: Option<String>,
    show_location: Option<String>,
}

/// Torrent default output location
#[utoipa::path(
    get,
    path = "/torrent/output_location",
    responses(
        (status = 200, body = TorrentDefaultLocation),
    ),
    tag = "Torrent",
)]
async fn output_location() -> Json<TorrentDefaultLocation> {
    let movie_dirs = config::CONFIG.get_value::<config::MovieFolders>().0;
    let show_dirs = config::CONFIG.get_value::<config::ShowFolders>().0;
    async fn find_try_exists(dirs: Vec<PathBuf>) -> Option<String> {
        for dir in dirs {
            if tokio::fs::try_exists(&dir).await.unwrap_or(false) {
                return Some(dir.to_string_lossy().to_string());
            }
        }
        None
    }
    let movie_location = find_try_exists(movie_dirs).await;
    let show_location = find_try_exists(show_dirs).await;

    Json(TorrentDefaultLocation {
        movie_location,
        show_location,
    })
}

pub(super) fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(all_torrents))
        .routes(routes!(batch_action))
        .routes(routes!(index_magnet_link))
        .routes(routes!(open_torrent))
        .routes(routes!(open_torrent_file))
        .routes(routes!(output_location))
        .routes(routes!(parse_torrent_file))
        .routes(routes!(resolve_magnet_link))
        .routes(routes!(session_state))
        .routes(routes!(updates))
        .routes(routes!(delete_torrent))
        .routes(routes!(set_files_priority))
        .routes(routes!(torrent_state))
        .routes(routes!(validate_torrent))
}

#[cfg(test)]
mod tests {
    use axum::{extract::FromRequestParts, http::Request};

    use super::*;

    #[tokio::test]
    async fn resolve_magnet_link_reads_movie_hint_from_query() {
        let (mut parts, _) = Request::builder()
            .uri("/api/torrent/resolve_magnet_link?magnet_link=magnet%3A%3Fxt%3Durn%253Abtih%253A0123456789012345678901234567890123456789&content_type=movie")
            .body(())
            .unwrap()
            .into_parts();
        let Query(payload) = Query::<ResolveMagnetLinkPayload>::from_request_parts(&mut parts, &())
            .await
            .unwrap();

        assert!(matches!(payload.content_type, Some(ParentMediaType::Movie)));
    }
}
