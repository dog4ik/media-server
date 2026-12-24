use std::convert::Infallible;
use std::fmt::Display;
use std::path::PathBuf;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::{
    Json,
    response::{
        Sse,
        sse::{Event, KeepAlive},
    },
};
use axum_extra::headers::Range;
use axum_extra::{TypedHeader, headers};
use base64::Engine;
use serde::ser::SerializeStruct;
use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use tokio_stream::{Stream, StreamExt};
use tokio_util::io::ReaderStream;
use uuid::Uuid;

use super::{ContentTypeQuery, OptionalContentTypeQuery, ProviderQuery, StringIdQuery};
use super::{IdQuery, SearchQuery, VariantQuery};
use crate::AppError;
use crate::api::api_data::LocalDataLookup;
use crate::api::api_data::api_types::Actor;
use crate::api::api_data::local_movie::Movie;
use crate::api::api_data::local_show::{Episode, Season, Show};
use crate::api::{
    ContentFilterQuery, CursorQuery, DynMovieProviderQuery, DynShowProviderQuery,
    OptionalTorrentIndexQuery, Path, Query, TakeQuery,
};
use crate::config::{
    self, APP_RESOURCES, Capabilities, ConfigurationApplyResult, SerializedSetting,
};
use crate::db::query_builders::DbActorsQuery;
use crate::db::{self, DbActions};
use crate::ffmpeg::{PreviewsJob, TranscodeJob};
use crate::ffmpeg_abi::{self, Audio, Subtitle, Track};
use crate::library::assets::{
    self, BackdropAsset, BackdropContentType, FileAsset, PosterAsset, PosterContentType,
    PreviewAsset, VariantAsset,
};
use crate::library::assets::{AssetDir, PreviewsDirAsset};
use crate::library::media::Resolution;
use crate::library::media::codec::audio::AudioCodec;
use crate::library::media::codec::subtitles::SubtitlesCodec;
use crate::library::media::codec::video::VideoCodec;
use crate::library::media::container::VideoContainer;
use crate::library::{ContentIdentifier, Source, TranscodePayload};
use crate::metadata::metadata_api::fix::{MovieMetadataFix, ShowMetadataFix};
use crate::metadata::metadata_api::movie::MovieMetadataApi;
use crate::metadata::metadata_api::reset::{MovieMetadataReset, ShowMetadataReset};
use crate::metadata::metadata_api::show::ShowMetadataApi;
use crate::metadata::{
    EpisodeMetadata, MovieMetadata, ParentMediaType, SeasonMetadata, ShowMetadata,
    metadata_stack::MetadataProvidersStack,
};
use crate::metadata::{ExternalIdMetadata, MetadataProvider, MetadataSearchResult};
use crate::progress::{ProgressDispatcher, Task, TaskError, TaskResource};
use crate::scan::{self, LibraryScanTask};
use crate::torrent_index::{Torrent, TorrentIndexIdentifier};
use crate::watch::hls_stream::HlsStreamConfiguration;
use crate::watch::{ClientType, WatchTask};
use crate::{app_state::AppState, db::Db, progress::ProgressChannel};
use utoipa_axum::{router::OpenApiRouter, routes};

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct DetailedSubtitlesAsset {
    id: i64,
    language: Option<String>,
    #[schema(value_type = String)]
    path: PathBuf,
    file_stem: String,
    is_external: bool,
    is_available: bool,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct DetailedVideo {
    pub id: i64,
    #[schema(value_type = String)]
    pub path: PathBuf,
    pub previews_count: usize,
    pub size: u64,
    pub duration: crate::MediaDuration,
    pub video_tracks: Vec<DetailedVideoTrack>,
    pub audio_tracks: Vec<DetailedAudioTrack>,
    pub subtitle_tracks: Vec<DetailedSubtitleTrack>,
    pub variants: Vec<DetailedVariant>,
    #[serde(with = "time::serde::rfc3339")]
    pub scan_date: time::OffsetDateTime,
    pub chapters: Vec<DetailedChapter>,
    pub subtitles: Vec<DetailedSubtitlesAsset>,
    pub container: VideoContainer,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct DetailedVariant {
    pub id: String,
    #[schema(value_type = String)]
    pub path: PathBuf,
    pub size: u64,
    pub duration: crate::MediaDuration,
    pub video_tracks: Vec<DetailedVideoTrack>,
    pub audio_tracks: Vec<DetailedAudioTrack>,
    pub container: VideoContainer,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct DetailedAudioTrack {
    pub is_default: bool,
    pub is_dub: bool,
    pub is_visual_impaired: bool,
    pub is_hearing_impaired: bool,
    pub sample_rate: String,
    pub channels: u16,
    pub profile_idc: i32,
    pub codec: AudioCodec,
    pub language: Option<String>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct DetailedSubtitleTrack {
    pub is_default: bool,
    pub is_visual_impaired: bool,
    pub is_hearing_impaired: bool,
    pub is_text_format: bool,
    pub language: Option<String>,
    pub codec: SubtitlesCodec,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct DetailedVideoTrack {
    pub is_default: bool,
    pub resolution: Resolution,
    pub level: i32,
    pub profile_idc: i32,
    pub bitrate: usize,
    pub framerate: f64,
    pub codec: VideoCodec,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct Intro {
    pub start_sec: i64,
    pub end_sec: i64,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct DetailedChapter {
    pub start: crate::MediaDuration,
    pub end: crate::MediaDuration,
    pub title: Option<String>,
}

impl DetailedVideo {
    pub async fn new(db: Db, source: Source) -> anyhow::Result<Self> {
        let id = source.id;

        let db_video = sqlx::query!(
            r#"SELECT videos.scan_date, videos.path, videos.metadata_id AS video_content_id
        FROM videos
        LEFT JOIN episodes ON episodes.metadata_id = videos.metadata_id
        WHERE videos.id = ?;"#,
            id
        )
        .fetch_one(&db.pool)
        .await?;

        let db_subtitles = sqlx::query!(
            "SELECT id, language, external_path, file_stem FROM subtitles WHERE video_id = ?",
            id,
        )
        .fetch_all(&db.pool)
        .await?;

        let mut subtitles = Vec::with_capacity(db_subtitles.len());

        for record in db_subtitles {
            if let Some(external_path) = record.external_path {
                let is_available = tokio::fs::try_exists(&external_path).await.unwrap_or(false);
                subtitles.push(DetailedSubtitlesAsset {
                    id: record.id,
                    language: record.language,
                    path: PathBuf::from(external_path),
                    file_stem: record.file_stem,
                    is_external: true,
                    is_available,
                });
            } else {
                let asset = assets::SubtitleAsset::new(id, record.id);
                let is_available = tokio::fs::try_exists(asset.path()).await.unwrap_or(false);
                subtitles.push(DetailedSubtitlesAsset {
                    id: record.id,
                    language: record.language,
                    path: asset.path(),
                    file_stem: record.file_stem,
                    is_external: false,
                    is_available,
                });
            }
        }

        let video_metadata = source.video.metadata().await?;

        let mut detailed_variants = Vec::with_capacity(source.variants.len());
        for variant in &source.variants {
            match DetailedVariant::from_video(variant).await {
                Ok(variant) => detailed_variants.push(variant),
                Err(err) => {
                    tracing::warn!(
                        "Failed to construct variant {}: {err}",
                        variant.path().display()
                    );
                    continue;
                }
            };
        }

        let date = db_video.scan_date.expect("scan date always defined");

        let previews_count = PreviewsDirAsset::new(id).previews_count();

        Ok(DetailedVideo {
            id,
            path: source.video.path().to_path_buf(),
            previews_count,
            size: source.video.file_size().await?,
            duration: video_metadata.duration().into(),
            variants: detailed_variants,
            scan_date: date,
            video_tracks: video_metadata.video_streams().map(Into::into).collect(),
            audio_tracks: video_metadata.audio_streams().map(Into::into).collect(),
            subtitle_tracks: video_metadata.subtitle_streams().map(Into::into).collect(),
            chapters: video_metadata.chapters().iter().map(Into::into).collect(),
            subtitles,
            container: source.video.container(),
        })
    }
}

impl From<&Track<ffmpeg_abi::Video>> for DetailedVideoTrack {
    fn from(val: &Track<ffmpeg_abi::Video>) -> Self {
        Self {
            is_default: val.is_default(),
            resolution: val.stream.resolution(),
            level: val.stream.level,
            profile_idc: val.stream.profile,
            bitrate: val.stream.bit_rate,
            framerate: val.stream.avg_frame_rate,
            codec: val.stream.codec.clone(),
        }
    }
}

impl From<&Track<Audio>> for DetailedAudioTrack {
    fn from(val: &Track<Audio>) -> Self {
        DetailedAudioTrack {
            is_default: val.is_default(),
            is_hearing_impaired: val.stream.is_hearing_impaired,
            is_visual_impaired: val.stream.is_visual_impaired,
            is_dub: val.stream.is_dub,
            sample_rate: val.stream.sample_rate.to_string(),
            channels: val.stream.channels,
            profile_idc: val.stream.profile_idc,
            codec: val.stream.codec.clone(),
            language: val.stream.language.clone(),
        }
    }
}

impl From<&Track<Subtitle>> for DetailedSubtitleTrack {
    fn from(val: &Track<Subtitle>) -> Self {
        DetailedSubtitleTrack {
            is_default: val.is_default(),
            is_hearing_impaired: val.stream.is_hearing_impaired,
            is_visual_impaired: val.stream.is_visual_impaired,
            is_text_format: val.stream.codec.supports_text(),
            language: val.stream.language.clone(),
            codec: val.stream.codec.clone(),
        }
    }
}

impl From<&ffmpeg_abi::Chapter> for DetailedChapter {
    fn from(val: &ffmpeg_abi::Chapter) -> Self {
        DetailedChapter {
            start: val.start.into(),
            end: val.end.into(),
            title: val.title.clone(),
        }
    }
}

impl DetailedVariant {
    pub async fn from_video(video: &crate::library::media::Video) -> anyhow::Result<Self> {
        let id = video
            .path()
            .file_stem()
            .expect("file to have stem like {size}.{hash}")
            .to_string_lossy()
            .to_string();
        let metadata = video.metadata().await?;
        Ok(Self {
            id,
            size: video.file_size().await?,
            duration: crate::MediaDuration(metadata.duration()),
            video_tracks: metadata.video_streams().map(Into::into).collect(),
            audio_tracks: metadata.audio_streams().map(Into::into).collect(),
            path: video.path().to_path_buf(),
            container: video.container(),
        })
    }
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(tag = "content_type", rename_all = "lowercase")]
#[allow(clippy::large_enum_variant)]
pub enum VideoContentMetadata {
    Episode { show: Show, episode: Episode },
    Movie { movie: Movie },
}

/// Get metadata related to the video
#[utoipa::path(
    get,
    path = "/video/{id}/metadata",
    params(
        ("id", description = "Video id"),
    ),
    responses(
        (status = 200, description = "Metadata related to the video", body = VideoContentMetadata),
    ),
    tag = "Videos",
)]
async fn video_content_metadata(
    Path(video_id): Path<i64>,
    State(app_state): State<AppState>,
) -> crate::Result<Json<VideoContentMetadata>> {
    let video = {
        let library = app_state.library.lock().unwrap();
        library
            .videos
            .get(&video_id)
            .ok_or(AppError::not_found("Video is not found"))?
            .clone()
    };
    let db = app_state.db;
    let video_metadata = video.source.video.metadata().await?;
    let duration = crate::MediaDuration(video_metadata.duration());
    let metadata = match video.identifier {
        ContentIdentifier::Show(_) => {
            let query = sqlx::query!(
                r#"SELECT episodes.id AS episode_id, seasons.show_id AS show_id FROM videos
            JOIN episodes ON episodes.metadata_id = videos.metadata_id
            JOIN seasons ON seasons.id = episodes.season_id WHERE videos.id = ?;"#,
                video_id
            )
            .fetch_one(&db.pool)
            .await?;
            let episode_id = query.episode_id;
            let show_id = query.show_id;
            let episode_query = db.get_episode_by_id(episode_id);
            let show_query = db.get_show(show_id);
            let (episode, show) = tokio::join!(episode_query, show_query);
            let (mut episode, show) = (episode?, show?);
            episode.runtime = Some(duration);
            VideoContentMetadata::Episode { show, episode }
        }
        ContentIdentifier::Movie(_) => {
            let query = sqlx::query!(
                "SELECT movies.id FROM videos JOIN movies ON movies.metadata_id = videos.metadata_id WHERE videos.id = ?;",
                video_id
            )
            .fetch_one(&db.pool)
            .await?;
            let mut movie = db.get_movie(query.id).await?;
            movie.runtime = Some(duration);
            VideoContentMetadata::Movie { movie }
        }
    };
    Ok(Json(metadata))
}

/// Get preview by video id
#[utoipa::path(
    get,
    path = "/video/{id}/previews/{number}",
    params(
        ("id", description = "video id"),
        ("number", description = "preview number"),
    ),
    responses(
        (status = 200, description = "Binary image", body = [u8]),
        (status = 304),
        (status = 404, description = "Preiew is not found", body = AppError),
    ),
    tag = "Videos",
)]
async fn previews(
    Path((video_id, number)): Path<(i64, usize)>,
    is_modified_since: Option<TypedHeader<axum_extra::headers::IfModifiedSince>>,
) -> crate::Result<impl IntoResponse> {
    let preview_asset = PreviewAsset::new(video_id, number);
    let response = preview_asset
        .into_response(axum_extra::headers::ContentType::jpeg(), is_modified_since)
        .await?;
    Ok(response)
}

/// Video stream
#[utoipa::path(
    get,
    path = "/video/{id}/watch",
    params(
        ("id", description = "video id"),
        VariantQuery,
    ),
    responses(
        (status = 206, description = "Video progressive download stream", body = [u8], content_type = "video/*"),
        (status = 404, description = "Video is not found", body = AppError),
    ),
    tag = "Videos",
)]
#[tracing::instrument(skip_all, fields(%video_id))]
async fn watch(
    Path(video_id): Path<i64>,
    variant: Query<VariantQuery>,
    State(state): State<AppState>,
    range: Option<TypedHeader<Range>>,
) -> crate::Result<impl IntoResponse> {
    if let Query(VariantQuery {
        variant: Some(variant),
    }) = variant
    {
        let variant_asset = VariantAsset::new(video_id, variant);
        let video = variant_asset.video().await?;
        Ok(video.serve(range).await)
    } else {
        let AppState { library, .. } = state;
        let video = {
            let library = library.lock().unwrap();
            library
                .get_source(video_id)
                .map(|x| x.video.clone())
                .ok_or(AppError::not_found("Video not found"))?
        };
        Ok(video.serve(range).await)
    }
}

/// Watch episode video
#[utoipa::path(
    get,
    path = "/local_episode/{id}/watch",
    params(
        ("id", description = "episode id"),
        VariantQuery,
    ),
    responses(
        (status = 206, description = "Video progressive download stream", content_type = "video/*"),
        (status = 404, description = "Video is not found", body = AppError),
    ),
    tag = "Shows",
)]
#[tracing::instrument(skip_all, fields(%episode_id))]
async fn watch_episode(
    Path(episode_id): Path<i64>,
    variant: Query<VariantQuery>,
    State(state): State<AppState>,
    range: Option<TypedHeader<Range>>,
) -> crate::Result<impl IntoResponse> {
    let video_id = sqlx::query!(
        "SELECT videos.id FROM videos JOIN episodes ON episodes.metadata_id = videos.metadata_id WHERE episodes.id = ?;",
        episode_id
    )
    .fetch_one(&state.db.pool)
    .await?
    .id;

    watch(Path(video_id), variant, State(state), range).await
}

/// Watch movie video
#[utoipa::path(
    get,
    path = "/local_movie/{id}/watch",
    params(
        ("id", description = "movie id"),
        VariantQuery,
    ),
    responses(
        (status = 206, description = "Movie video progressive download stream", content_type = "video/*"),
        (status = 404, description = "Video is not found", body = AppError),
    ),
    tag = "Movies",
)]
#[tracing::instrument(skip_all, fields(%movie_id))]
async fn watch_movie(
    Path(movie_id): Path<i64>,
    variant: Query<VariantQuery>,
    State(state): State<AppState>,
    range: Option<TypedHeader<Range>>,
) -> crate::Result<impl IntoResponse> {
    let video_id = sqlx::query!(
        "SELECT videos.id FROM videos JOIN movies ON movies.metadata_id = videos.metadata_id WHERE movies.id = ?;",
        movie_id
    )
    .fetch_one(&state.db.pool)
    .await?
    .id;
    watch(Path(video_id), variant, State(state), range).await
}

#[utoipa::path(
    get,
    path = "/local_shows",
    responses(
        (status = 200, description = "All local shows", body = CursoredResponse<Show>),
    ),
    params(
        ContentFilterQuery,
    ),
    tag = "Shows",
)]
/// All local shows
async fn all_local_shows(
    Query(filter): Query<ContentFilterQuery>,
    State(db): State<Db>,
) -> crate::Result<Json<CursoredResponse<Show>>> {
    let shows = db.all_shows(filter.into()).await?;

    let cursor = shows.last().and_then(|s| s.local.as_ref()).map(|l| l.id);

    Ok(Json(CursoredResponse::new(shows, cursor)))
}

#[utoipa::path(
    get,
    path = "/local_episode/{id}",
    params(
        ("id", description = "Local id"),
    ),
    responses(
        (status = 200, description = "Local episode", body = EpisodeMetadata),
        (status = 404, description = "Episode is not found", body = AppError),
    ),
    tag = "Shows",
)]
/// Local episode metadata by local episode id
async fn local_episode(Path(id): Path<i64>, State(db): State<Db>) -> crate::Result<Json<Episode>> {
    Ok(Json(db.get_episode_by_id(id).await?))
}

#[utoipa::path(
    get,
    path = "/local_movies",
    responses(
        (status = 200, description = "All local movies", body = CursoredResponse<Movie>),
    ),
    params(
        ContentFilterQuery,
    ),
    tag = "Movies",
)]
/// All local movies
async fn all_local_movies(
    State(db): State<Db>,
    Query(filter): Query<ContentFilterQuery>,
) -> crate::Result<Json<CursoredResponse<Movie>>> {
    let movies = db.all_movies(filter.into()).await?;
    let cursor = movies.last().and_then(|s| s.local.as_ref()).map(|l| l.id);

    Ok(Json(CursoredResponse::new(movies, cursor)))
}

/// List external ids for desired content
#[utoipa::path(
    get,
    path = "/external_ids/{id}",
    params(
        ("id", description = "External id"),
        ProviderQuery,
        ContentTypeQuery,
    ),
    responses(
        (status = 200, description = "External ids", body = Vec<ExternalIdMetadata>),
    ),
    tag = "Metadata",
)]
async fn external_ids(
    State(providers): State<&'static MetadataProvidersStack>,
    Path(id): Path<String>,
    Query(ProviderQuery { provider }): Query<ProviderQuery>,
    Query(ContentTypeQuery { content_type }): Query<ContentTypeQuery>,
) -> crate::Result<Json<Vec<ExternalIdMetadata>>> {
    let res = providers
        .get_external_ids(&id, content_type, provider)
        .await?;
    Ok(Json(res))
}

/// Videos for local content
#[utoipa::path(
    get,
    path = "/video/by_content",
    params(
        ContentTypeQuery,
        IdQuery,
    ),
    responses(
        (status = 200, description = "Videos for the content", body = Vec<DetailedVideo>),
        (status = 404, description = "Content is not found", body = AppError),
    ),
    tag = "Videos",
)]
async fn contents_video(
    Query(IdQuery { id }): Query<IdQuery>,
    Query(content_type): Query<ContentTypeQuery>,
    State(state): State<AppState>,
) -> crate::Result<Json<Vec<DetailedVideo>>> {
    #[derive(FromRow)]
    struct VideoId {
        id: i64,
    }

    let video_ids = match content_type.content_type {
        crate::metadata::ParentMediaType::Movie => {
            sqlx::query_as!(
                VideoId,
                "SELECT videos.id FROM videos JOIN movies ON movies.metadata_id = videos.metadata_id WHERE movies.id = ?",
                id
            )
            .fetch_all(&state.db.pool)
            .await
        }
        crate::metadata::ParentMediaType::Show => {
            sqlx::query_as!(
                VideoId,
                "SELECT videos.id FROM videos JOIN episodes ON episodes.metadata_id = videos.metadata_id WHERE episodes.id = ?",
                id
            )
            .fetch_all(&state.db.pool)
            .await
        }
    }?;

    let mut out = Vec::with_capacity(video_ids.len());

    for VideoId { id } in video_ids {
        match get_video_by_id(Path(id), State(state.clone())).await {
            Ok(v) => out.push(v.0),
            Err(e) => {
                tracing::warn!("Failed to construct detailed video: {e}");
            }
        };
    }
    Ok(Json(out))
}

/// Get all videos that have transcoded variants
#[utoipa::path(
    get,
    path = "/variants",
    responses(
        (status = 200, body = Vec<DetailedVideo>),
    ),
    tag = "Videos",
)]
async fn get_all_variants(State(state): State<AppState>) -> Json<Vec<DetailedVideo>> {
    let videos: Vec<Source> = {
        let library = state.library.lock().unwrap();
        library
            .videos
            .values()
            .map(|v| &v.source)
            .filter(|s| !s.variants.is_empty())
            .cloned()
            .collect()
    };
    let mut summary = Vec::with_capacity(videos.len());
    for video in videos.into_iter() {
        match DetailedVideo::new(state.db.clone(), video).await {
            Ok(v) => summary.push(v),
            Err(e) => {
                tracing::error!("Failed to construct detailed video: {e}");
            }
        }
    }
    Json(summary)
}

/// Get video by id
#[utoipa::path(
    get,
    path = "/video/{id}",
    params(
        ("id", description = "Video id")
    ),
    responses(
        (status = 200, description = "Requested video", body = DetailedVideo),
    ),
    tag = "Videos",
)]
async fn get_video_by_id(
    Path(id): Path<i64>,
    State(state): State<AppState>,
) -> crate::Result<Json<DetailedVideo>> {
    let AppState { library, db, .. } = state;
    let source = {
        let library = library.lock().unwrap();
        library
            .get_source(id)
            .cloned()
            .ok_or(AppError::not_found("Video is not found"))?
    };
    let detailed_video = DetailedVideo::new(db.clone(), source).await?;
    Ok(Json(detailed_video))
}

/// Get show by id and provider
#[utoipa::path(
    get,
    path = "/show/{id}",
    params(
        ("id", description = "Show id"),
        ProviderQuery,
    ),
    responses(
        (status = 200, description = "Requested show", body = Show),
        (status = 404, body = AppError)
    ),
    tag = "Shows",
)]
async fn get_show(
    State(providers): State<&'static MetadataProvidersStack>,
    State(db): State<Db>,
    Query(ProviderQuery { provider }): Query<ProviderQuery>,
    Path(id): Path<String>,
) -> crate::Result<Json<Show>> {
    let res = if provider.is_local() {
        db.get_show(id.parse()?).await?
    } else {
        let meta = providers.get_show(&id, provider).await?;
        Show::extend_with_lookup(meta, LocalDataLookup::new(db)).await?
    };
    Ok(Json(res))
}

/// Get movie by id and provider
#[utoipa::path(
    get,
    path = "/movie/{id}",
    params(
        ("id", description = "Movie id"),
        ProviderQuery,
    ),
    responses(
        (status = 200, description = "Requested movie", body = Movie),
        (status = 404, body = AppError)
    ),
    tag = "Movies",
)]
async fn get_movie(
    State(providers): State<&'static MetadataProvidersStack>,
    State(db): State<Db>,
    Query(ProviderQuery { provider }): Query<ProviderQuery>,
    Path(id): Path<String>,
) -> crate::Result<Json<Movie>> {
    let movie = if provider.is_local() {
        db.get_movie(id.parse()?).await?
    } else {
        let res = providers.get_movie(&id, provider).await?;
        Movie::extend_with_lookup(res, LocalDataLookup::new(db)).await?
    };
    Ok(Json(movie))
}

/// Get show poster
#[utoipa::path(
    get,
    path = "/show/{id}/poster",
    params(
        ("id", description = "Show id"),
    ),
    responses(
        (status = 200, content_type = "image/*"),
        (status = 304),
        (status = 404, body = AppError)
    ),
    tag = "Shows",
)]
async fn show_poster(
    Path(id): Path<i64>,
    is_modified_since: Option<TypedHeader<axum_extra::headers::IfModifiedSince>>,
) -> crate::Result<impl IntoResponse> {
    let asset = PosterAsset::new(id, PosterContentType::Show);
    let response = asset
        .into_response(axum_extra::headers::ContentType::jpeg(), is_modified_since)
        .await?;
    Ok(response)
}

/// Get season poster
#[utoipa::path(
    get,
    path = "/season/{id}/poster",
    params(
        ("id", description = "Season id"),
    ),
    responses(
        (status = 200, content_type = "image/*"),
        (status = 304),
        (status = 404, body = AppError)
    ),
    tag = "Shows",
)]
async fn season_poster(
    Path(id): Path<i64>,
    is_modified_since: Option<TypedHeader<axum_extra::headers::IfModifiedSince>>,
) -> crate::Result<impl IntoResponse> {
    let asset = PosterAsset::new(id, PosterContentType::Season);
    let response = asset
        .into_response(axum_extra::headers::ContentType::jpeg(), is_modified_since)
        .await?;
    Ok(response)
}

/// Get show backdrop image
#[utoipa::path(
    get,
    path = "/show/{id}/backdrop",
    params(
        ("id", description = "Show id"),
    ),
    responses(
        (status = 200, content_type = "image/*"),
        (status = 304),
        (status = 404, description = "Image not found", body = AppError)
    ),
    tag = "Shows",
)]
async fn show_backdrop(
    Path(id): Path<i64>,
    is_modified_since: Option<TypedHeader<axum_extra::headers::IfModifiedSince>>,
) -> crate::Result<impl IntoResponse> {
    let asset = BackdropAsset::new(id, BackdropContentType::Show);
    let response = asset
        .into_response(axum_extra::headers::ContentType::jpeg(), is_modified_since)
        .await?;
    Ok(response)
}

/// Get movie poster
#[utoipa::path(
    get,
    path = "/movie/{id}/poster",
    params(
        ("id", description = "Movie id"),
    ),
    responses(
        (status = 200, content_type = "image/*"),
        (status = 304),
        (status = 404, body = AppError)
    ),
    tag = "Movies",
)]
async fn movie_poster(
    Path(id): Path<i64>,
    is_modified_since: Option<TypedHeader<axum_extra::headers::IfModifiedSince>>,
) -> crate::Result<impl IntoResponse> {
    let asset = PosterAsset::new(id, PosterContentType::Movie);
    let response = asset
        .into_response(axum_extra::headers::ContentType::jpeg(), is_modified_since)
        .await?;
    Ok(response)
}

/// Get movie backdrop image
#[utoipa::path(
    get,
    path = "/movie/{id}/backdrop",
    params(
        ("id", description = "Movie id"),
    ),
    responses(
        (status = 200, content_type = "image/*"),
        (status = 304),
        (status = 404, body = AppError)
    ),
    tag = "Movies",
)]
async fn movie_backdrop(
    Path(id): Path<i64>,
    is_modified_since: Option<TypedHeader<axum_extra::headers::IfModifiedSince>>,
) -> crate::Result<impl IntoResponse> {
    let asset = BackdropAsset::new(id, BackdropContentType::Movie);
    let response = asset
        .into_response(axum_extra::headers::ContentType::jpeg(), is_modified_since)
        .await?;
    Ok(response)
}

/// Get episode poster
#[utoipa::path(
    get,
    path = "/episode/{id}/poster",
    params(
        ("id", description = "Episode id"),
    ),
    responses(
        (status = 200, content_type = "image/*"),
        (status = 304),
        (status = 404, body = AppError)
    ),
    tag = "Shows",
)]
async fn episode_poster(
    Path(id): Path<i64>,
    is_modified_since: Option<TypedHeader<axum_extra::headers::IfModifiedSince>>,
) -> crate::Result<impl IntoResponse> {
    let asset = PosterAsset::new(id, PosterContentType::Episode);
    let response = asset
        .into_response(axum_extra::headers::ContentType::jpeg(), is_modified_since)
        .await?;
    Ok(response)
}

/// Get actor poster
#[utoipa::path(
    get,
    path = "/actor/{id}/poster",
    params(
        ("id", description = "Actor id"),
    ),
    responses(
        (status = 200, content_type = "image/*"),
        (status = 304),
        (status = 404, body = AppError)
    ),
    tag = "Actors",
)]
async fn actor_poster(
    Path(id): Path<i64>,
    is_modified_since: Option<TypedHeader<axum_extra::headers::IfModifiedSince>>,
) -> crate::Result<impl IntoResponse> {
    let asset = PosterAsset::new(id, PosterContentType::Actor);
    let response = asset
        .into_response(axum_extra::headers::ContentType::jpeg(), is_modified_since)
        .await?;
    Ok(response)
}

/// Get actor list
#[utoipa::path(
    get,
    path = "/actor/list",
    params(
        TakeQuery,
        CursorQuery,
    ),
    responses(
        (status = 200, description = "Actor list", body = CursoredResponse<Actor>),
    ),
    tag = "Actors",
)]
async fn actor_list(
    State(db): State<Db>,
    Query(CursorQuery { cursor }): Query<CursorQuery>,
    Query(TakeQuery { take }): Query<TakeQuery>,
    Query(SearchQuery { search }): Query<SearchQuery>,
) -> crate::Result<impl IntoResponse> {
    let mut builder = db::DbQueryBuilder::default();
    DbActorsQuery::build(&mut builder);

    if !search.is_empty() {
        builder
            .push(" where actors.name like ")
            .push_bind(format!("%{search}%"));
        if let Some(cursor) = cursor {
            builder.push("and actors.id < ").push_bind(cursor);
        }
    } else if let Some(cursor) = cursor {
        builder.push(" where actors.id < ").push_bind(cursor);
    }

    let actors: Vec<Actor> = builder
        .push(" order by actors.id desc ")
        .push("limit ")
        .push_bind(take.unwrap_or(50))
        .build_query_as::<DbActorsQuery>()
        .fetch_all(&db.pool)
        .await?
        .into_iter()
        .map(Into::into)
        .collect();

    let cursor = actors
        .last()
        .map(|x| x.local.as_ref().unwrap().id.to_string());
    Ok(Json(CursoredResponse::new(actors, cursor)))
}

/// Get season metadata
#[utoipa::path(
    get,
    path = "/show/{id}/{season}",
    params(
        ("id", description = "Show id"),
        ("season", description = "Season number"),
        ProviderQuery,
    ),
    responses(
        (status = 200, description = "Desired season metadata", body = Season),
        (status = 404, body = AppError)
    ),
    tag = "Shows",
)]
async fn get_season(
    State(providers): State<&'static MetadataProvidersStack>,
    State(db): State<Db>,
    Query(ProviderQuery { provider }): Query<ProviderQuery>,
    Path((show_id, season)): Path<(String, usize)>,
) -> crate::Result<Json<Season>> {
    let res = if provider.is_local() {
        db.get_season(show_id.parse()?, season).await?
    } else {
        let season = providers.get_season(&show_id, season, provider).await?;
        Season::extend_from_metadata(season, LocalDataLookup::new(db)).await?
    };
    Ok(Json(res))
}

/// Get episode metadata
#[utoipa::path(
    get,
    path = "/show/{id}/{season}/{episode}",
    params(
        ("id", description = "Show id"),
        ("season", description = "Season number"),
        ("episode", description = "Episode number"),
        ProviderQuery,
    ),
    responses(
        (status = 200, description = "Desired episode metadata", body = Episode),
        (status = 404, body = AppError)
    ),
    tag = "Shows",
)]
async fn get_episode(
    State(providers): State<&'static MetadataProvidersStack>,
    State(db): State<Db>,
    Query(ProviderQuery { provider }): Query<ProviderQuery>,
    Path((show_id, season, episode)): Path<(String, usize, usize)>,
) -> crate::Result<Json<Episode>> {
    let res = if provider.is_local() {
        db.get_episode(show_id.parse()?, season, episode).await?
    } else {
        let metadata = providers
            .get_episode(&show_id, season, episode, provider)
            .await?;
        Episode::extend_from_metadata(metadata, LocalDataLookup::new(db)).await?
    };
    Ok(Json(res))
}

/// Search for torrent
#[utoipa::path(
    get,
    path = "/torrent/search",
    params(
        SearchQuery,
        OptionalContentTypeQuery,
        OptionalTorrentIndexQuery,
    ),
    responses(
        (status = 200, description = "Torrent search results", body = Vec<Torrent>),
        (status = 400, body = AppError),
    ),
    tag = "Torrent",
)]
#[tracing::instrument(skip_all, fields(query = %search))]
async fn search_torrent(
    Query(SearchQuery { search }): Query<SearchQuery>,
    Query(content_type): Query<OptionalContentTypeQuery>,
    Query(OptionalTorrentIndexQuery { provider }): Query<OptionalTorrentIndexQuery>,
    State(providers): State<&'static MetadataProvidersStack>,
) -> crate::Result<Json<Vec<Torrent>>> {
    if search.is_empty() {
        return Ok(Json(Vec::new()));
    }
    Ok(Json(
        match provider {
            Some(p) => {
                let lang: config::MetadataLanguage = config::CONFIG.get_value();
                let fetch_params = crate::metadata::FetchParams { lang: lang.0 };
                let provider = providers
                    .torrent_index(p)
                    .ok_or(AppError::not_found("Provider is not found"))?;
                match content_type.content_type {
                    Some(ParentMediaType::Show) => {
                        provider.search_show_torrent(&search, &fetch_params).await?
                    }
                    Some(ParentMediaType::Movie) => {
                        provider
                            .search_movie_torrent(&search, &fetch_params)
                            .await?
                    }

                    None => provider.search_any_torrent(&search, &fetch_params).await?,
                }
            }
            None => {
                providers
                    .get_torrents(&search, content_type.content_type)
                    .await
            }
        }
        .into_iter()
        .map(|meta| Torrent::from_meta(meta, content_type.content_type))
        .collect(),
    ))
}

/// Get trending shows
#[utoipa::path(
    get,
    path = "/search/trending_shows",
    responses(
        (status = 200, description = "List of trending shows", body = Vec<Show>),
    ),
    tag = "Search",
)]
async fn get_trending_shows(
    State(providers): State<&'static MetadataProvidersStack>,
    State(db): State<Db>,
) -> crate::Result<Json<Vec<Show>>> {
    let language: config::MetadataLanguage = config::CONFIG.get_value();
    let tmdb_api = providers
        .tmdb
        .ok_or(AppError::bad_request("tmdb provider is not available"))?;
    let trending_shows = tmdb_api.trending_shows(language.0).await?;
    let lookup = LocalDataLookup::new(db);
    let res = lookup
        .extend_shows_with_local_data(trending_shows.results.into_iter().map(Into::into).collect())
        .await?;
    Ok(Json(res))
}

/// Get trending movies
#[utoipa::path(
    get,
    path = "/search/trending_movies",
    responses(
        (status = 200, description = "List of trending shows", body = Vec<Movie>),
    ),
    tag = "Search",
)]
async fn get_trending_movies(
    State(providers): State<&'static MetadataProvidersStack>,
    State(db): State<Db>,
) -> crate::Result<Json<Vec<Movie>>> {
    let language: config::MetadataLanguage = config::CONFIG.get_value();
    let tmdb_api = providers
        .tmdb
        .ok_or(AppError::bad_request("tmdb provider is not available"))?;
    let res = tmdb_api.trending_movies(language.0).await?;
    let lookup = LocalDataLookup::new(db);
    let res = lookup
        .extend_movies_with_local_data(res.results.into_iter().map(Into::into).collect())
        .await?;
    Ok(Json(res))
}

/// Search for content. Allows to search for all types of content at once
#[utoipa::path(
    get,
    path = "/search/content",
    params(
        SearchQuery,
    ),
    responses(
        (status = 200, description = "Content search results", body = Vec<MetadataSearchResult>),
    ),
    tag = "Search",
)]
#[tracing::instrument(skip_all, fields(query = %query.search))]
async fn search_content(
    Query(query): Query<SearchQuery>,
    State(providers): State<&'static MetadataProvidersStack>,
) -> crate::Result<Json<Vec<MetadataSearchResult>>> {
    if query.search.is_empty() {
        return Ok(Json(Vec::new()));
    }
    let res = providers.multi_search(&query.search).await?;
    Ok(Json(res))
}

/// Debug library files
pub async fn library_state(
    State(app_state): State<AppState>,
) -> crate::Result<Json<serde_json::Value>> {
    let library = app_state.library.lock().unwrap();
    let map: serde_json::Map<String, serde_json::Value> = library
        .videos
        .iter()
        .map(|(id, v)| (id.to_string(), serde_json::to_value(&v.identifier).unwrap()))
        .collect();

    Ok(Json(map.into()))
}

/// Perform full library refresh
#[utoipa::path(
    post,
    path = "/scan",
    responses(
        (status = 202, description = "Scan is successfully started"),
        (status = 400, body = AppError, description = "Scan is already in progress"),
    ),
    tag = "Videos",
)]
async fn reconciliate_lib(State(app_state): State<AppState>) -> crate::Result<StatusCode> {
    let tasks = app_state.tasks;
    let config = scan::ScanConfig::new_from_server_configuration();
    let task_id = tasks
        .library_scan_tasks
        .start_task(LibraryScanTask::new(config.clone()), None)?;
    tokio::spawn(async move {
        match app_state.reconciliate_library(task_id, config).await {
            Ok(_) => {
                tasks.library_scan_tasks.finish_task(task_id);
            }
            Err(err) => {
                tracing::error!("Library reconcilliation task failed: {err}");
                tasks
                    .library_scan_tasks
                    .error_task(task_id, TaskError::Failure);
            }
        };
    });
    Ok(StatusCode::ACCEPTED)
}

#[derive(Debug, utoipa::ToSchema)]
pub struct CursoredResponse<T> {
    data: Vec<T>,
    cursor: Option<String>,
}

impl<T> CursoredResponse<T> {
    pub fn new(data: Vec<T>, cursor: Option<impl Display>) -> Self {
        let cursor = cursor.map(|x| x.to_string());
        Self { data, cursor }
    }
}

impl<T> Serialize for CursoredResponse<T>
where
    T: Serialize,
{
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut out = serializer.serialize_struct("cursored_response", 2)?;
        out.serialize_field("data", &self.data)?;
        let encoded_cursor = self.cursor.as_ref().map(|cursor| {
            let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
            engine.encode(cursor)
        });
        out.serialize_field("cursor", &encoded_cursor)?;
        out.end()
    }
}

/// Remove video from library. WARN: It will actually delete video file
#[utoipa::path(
    delete,
    path = "/video/{id}",
    params(
        ("id", description = "Video id"),
    ),
    responses(
        (status = 200),
        (status = 404, description = "Video is not found", body = AppError),
    ),
    tag = "Videos",
)]
async fn remove_video(State(state): State<AppState>, Path(id): Path<i64>) -> crate::Result<()> {
    state.remove_video(id).await
}

/// Delete episode from library. WARN: It will actually delete video files
#[utoipa::path(
    delete,
    path = "/local_episode/{id}",
    params(
        ("id", description = "Episode id"),
    ),
    responses(
        (status = 200),
        (status = 404, description = "Episode is not found", body = AppError),
    ),
    tag = "Shows",
)]
async fn delete_episode(State(state): State<AppState>, Path(id): Path<i64>) -> crate::Result<()> {
    state.delete_episode(id).await
}

/// Delete season from library. WARN: It will actually delete video files
#[utoipa::path(
    delete,
    path = "/local_season/{id}",
    params(
        ("id", description = "Season id"),
    ),
    responses(
        (status = 200, description = "Successfully deleted season"),
        (status = 404, description = "Season is not found", body = AppError),
    ),
    tag = "Shows",
)]
async fn delete_season(State(state): State<AppState>, Path(id): Path<i64>) -> crate::Result<()> {
    state.delete_season(id).await
}

/// Delete show from library. WARN: It will actually delete video files
#[utoipa::path(
    delete,
    path = "/local_show/{id}",
    params(
        ("id", description = "Show id"),
    ),
    responses(
        (status = 200, description = "Successfully deleted show"),
        (status = 404, description = "Show is not found", body = AppError),
    ),
    tag = "Shows",
)]
async fn delete_show(State(state): State<AppState>, Path(id): Path<i64>) -> crate::Result<()> {
    state.delete_show(id).await
}

/// Delete movie from library. WARN: It will actually delete video files
#[utoipa::path(
    delete,
    path = "/local_movie/{id}",
    params(
        ("id", description = "Movie id"),
    ),
    responses(
        (status = 200, description = "Successfully deleted movie"),
        (status = 404, description = "Movie is not found", body = AppError),
    ),
    tag = "Movies",
)]
async fn delete_movie(State(state): State<AppState>, Path(id): Path<i64>) -> crate::Result<()> {
    state.delete_movie(id).await
}

/// Remove variant from the library. WARN: It will actually delete video file
#[utoipa::path(
    delete,
    path = "/video/{id}/variant/{variant_id}",
    params(
        ("id", description = "Video id"),
        ("variant_id", description = "Variant id"),
    ),
    responses(
        (status = 200, description = "Successfully deleted variant"),
        (status = 404, description = "Variant is not found", body = AppError),
    ),
    tag = "Videos",
)]
async fn remove_variant(
    State(state): State<AppState>,
    Path((video_id, variant_id)): Path<(i64, String)>,
) -> crate::Result<()> {
    state.remove_variant(video_id, &variant_id).await?;
    Ok(())
}

/// Update show metadata
#[utoipa::path(
    put,
    path = "/show/{id}",
    params(
        ("id", description = "Show id"),
    ),
    request_body = ShowMetadata,
    responses(
        (status = 200, description = "Updated show metadata"),
        (status = 404, description = "Show is not found", body = AppError),
    ),
    tag = "Shows",
)]
async fn alter_show_metadata(
    State(db): State<Db>,
    Path(show_id): Path<i64>,
    Json(metadata): Json<ShowMetadata>,
) -> crate::Result<()> {
    sqlx::query!(
        "UPDATE metadata SET title = ?, plot = ? WHERE id = (SELECT metadata_id FROM shows WHERE id = ?);",
        metadata.title,
        metadata.plot,
        show_id
    )
    .execute(&db.pool)
    .await?;
    Ok(())
}

/// Update season metadata
#[utoipa::path(
    put,
    path = "/show/{id}/{season}",
    params(
        ("id", description = "Show id"),
        ("season", description = "Season number"),
    ),
    request_body = SeasonMetadata,
    responses(
        (status = 200, description = "Updated season metadata"),
        (status = 404, description = "Season is not found", body = AppError),
    ),
    tag = "Shows",
)]
async fn alter_season_metadata(
    State(db): State<Db>,
    Path((show_id, season)): Path<(i64, i64)>,
    Json(metadata): Json<SeasonMetadata>,
) -> crate::Result<()> {
    sqlx::query!(
        "UPDATE metadata SET plot = ? WHERE id = (SELECT metadata_id FROM seasons WHERE show_id = ? AND number = ?);",
        metadata.plot,
        show_id,
        season
    )
    .execute(&db.pool)
    .await?;
    Ok(())
}

/// Update episode metadata
#[utoipa::path(
    put,
    path = "/show/{id}/{season}/{episode}",
    params(
        ("id", description = "Show id"),
        ("season", description = "Season number"),
        ("episode", description = "Episode number"),
    ),
    request_body = EpisodeMetadata,
    responses(
        (status = 200, description = "Updated episode metadata"),
        (status = 404, description = "Episode is not found", body = AppError),
    ),
    tag = "Shows",
)]
async fn alter_episode_metadata(
    State(db): State<Db>,
    Path((show_id, season, episode)): Path<(i64, i64, i64)>,
    Json(metadata): Json<EpisodeMetadata>,
) -> crate::Result<()> {
    sqlx::query!(
        r#"UPDATE metadata SET title = ?, plot = ?
        WHERE id = (
            SELECT episodes.metadata_id FROM episodes
            JOIN seasons ON seasons.id = episodes.season_id
            WHERE seasons.show_id = ? AND seasons.number = ? AND episodes.number = ?
        );"#,
        metadata.title,
        metadata.plot,
        show_id,
        season,
        episode
    )
    .execute(&db.pool)
    .await?;
    Ok(())
}

/// Update movie metadata
#[utoipa::path(
    put,
    path = "/movie/{id}",
    params(
        ("id", description = "Movie id"),
    ),
    request_body = MovieMetadata,
    responses(
        (status = 200, description = "Updated movie metadata"),
        (status = 404, description = "Movie is not found", body = AppError),
    ),
    tag = "Movies",
)]
async fn alter_movie_metadata(
    State(db): State<Db>,
    Path(id): Path<i64>,
    Json(metadata): Json<MovieMetadata>,
) -> crate::Result<()> {
    sqlx::query!(
        "UPDATE metadata SET title = ?, plot = ? WHERE id = (SELECT metadata_id FROM movies WHERE id = ?);",
        metadata.title,
        metadata.plot,
        id
    )
    .execute(&db.pool)
    .await?;
    Ok(())
}

/// Fix show metadata match
#[utoipa::path(
    post,
    path = "/show/{id}/fix_metadata",
    params(
        ("id", description = "Id of the show that needs to be fixed"),
        ProviderQuery,
        StringIdQuery,
    ),
    responses(
        (status = 200, description = "Fixed show metadata"),
        (status = 404, description = "Show is not found", body = AppError),
    ),
    tag = "Shows",
)]
async fn fix_show_metadata(
    Path(show_id): Path<i64>,
    DynShowProviderQuery(provider): DynShowProviderQuery,
    Query(StringIdQuery { id }): Query<StringIdQuery>,
    State(AppState {
        db, http_client, ..
    }): State<AppState>,
) -> crate::Result<()> {
    let api = ShowMetadataFix::new(ShowMetadataApi::new(provider, db, http_client));
    api.show_metadata_fix(show_id, &id).await?;
    Ok(())
}

/// Fix movie metadata match
#[utoipa::path(
    post,
    path = "/movie/{id}/fix_metadata",
    params(
        ("id", description = "Id of the movie that needs to be fixed"),
        ProviderQuery,
        StringIdQuery,
    ),
    responses(
        (status = 200, description = "Fixed movie metadata"),
        (status = 404, description = "Movie is not found", body = AppError),
    ),
    tag = "Movies",
)]
async fn fix_movie_metadata(
    Path(movie_id): Path<i64>,
    DynMovieProviderQuery(provider): DynMovieProviderQuery,
    Query(StringIdQuery { id }): Query<StringIdQuery>,
    State(AppState {
        db, http_client, ..
    }): State<AppState>,
) -> crate::Result<()> {
    let api = MovieMetadataFix::new(MovieMetadataApi::new(provider, db, http_client));
    api.movie_metadata_fix(movie_id, &id).await?;
    Ok(())
}

/// Fix metadata match
#[utoipa::path(
    post,
    path = "/fix_metadata/{metadata_id}",
    params(
        ("metadata_id", description = "Id of the content that needs to be fixed"),
        ProviderQuery,
        StringIdQuery,
        ContentTypeQuery,
    ),
    responses(
        (status = 200, description = "Fixed metadata match"),
        (status = 404, description = "Content is not found", body = AppError),
    ),
    tag = "Metadata",
)]
async fn fix_metadata() -> crate::Result<()> {
    unimplemented!("fixing metadata is not yet implemented");
}

/// Reset show metadata by searching video filenames with the first configured show provider.
#[utoipa::path(
    post,
    path = "/show/{id}/reset_metadata",
    params(
        ("id", description = "Id of the show to reset"),
    ),
    responses(
        (status = 200, description = "Successfully reset show metadata"),
        (status = 404, description = "Show is not found", body = AppError),
        (status = 409, description = "A video changed during reset", body = AppError),
        (status = 422, description = "A show title could not be identified from its video paths or no show provider is configured", body = AppError),
    ),
    tag = "Shows",
)]
async fn reset_show_metadata(
    Path(show_id): Path<i64>,
    State(AppState {
        db,
        http_client,
        providers_stack,
        ..
    }): State<AppState>,
) -> crate::Result<()> {
    let provider = providers_stack
        .show_providers()
        .into_iter()
        .next()
        .ok_or_else(|| AppError::unprocessable("No show metadata provider is configured"))?;
    ShowMetadataReset::new(ShowMetadataApi::new(provider, db, http_client))
        .reset(show_id)
        .await
}

/// Reset movie metadata
#[utoipa::path(
    post,
    path = "/movie/{id}/reset_metadata",
    params(
        ("id", description = "Id of the movie that needs to be fixed"),
    ),
    responses(
        (status = 200, description = "Successfully reset movie metadata"),
        (status = 404, description = "Movie is not found", body = AppError),
        (status = 409, description = "A video changed during reset", body = AppError),
        (status = 422, description = "A movie title could not be identified from its video paths or no movie provider is configured", body = AppError),
    ),
    tag = "Movies",
)]
async fn reset_movie_metadata(
    Path(movie_id): Path<i64>,
    State(AppState {
        db,
        http_client,
        providers_stack,
        ..
    }): State<AppState>,
) -> crate::Result<()> {
    let provider = providers_stack
        .movie_providers()
        .into_iter()
        .next()
        .ok_or_else(|| AppError::unprocessable("No movie metadata provider is configured"))?;
    MovieMetadataReset::new(MovieMetadataApi::new(provider, db, http_client))
        .reset(movie_id)
        .await
}

/// Start transcode video job
#[utoipa::path(
    post,
    path = "/video/{id}/transcode",
    params(
        ("id", description = "Video id"),
    ),
    request_body = TranscodePayload,
    responses(
        (status = 202, description = "Transcode task is started"),
        (status = 404, description = "Video is not found", body = AppError),
    ),
    tag = "Videos",
)]
async fn transcode_video(
    State(app_state): State<AppState>,
    Path(id): Path<i64>,
    Json(payload): Json<TranscodePayload>,
) -> crate::Result<StatusCode> {
    app_state.transcode_video(id, payload).await?;
    Ok(StatusCode::ACCEPTED)
}

/// Start previews generation job on video
#[utoipa::path(
    post,
    path = "/video/{id}/previews",
    params(
        ("id", description = "Video id"),
    ),
    responses(
        (status = 202, description = "Previews task is started"),
        (status = 404, description = "Video is not found", body = AppError),
    ),
    tag = "Videos",
)]
async fn generate_previews(
    State(app_state): State<AppState>,
    Path(id): Path<i64>,
) -> crate::Result<StatusCode> {
    app_state.generate_previews(id).await?;
    Ok(StatusCode::ACCEPTED)
}

/// Delete previews on video
#[utoipa::path(
    delete,
    path = "/video/{id}/previews",
    params(
        ("id", description = "Video id"),
    ),
    responses(
        (status = 200),
        (status = 404, description = "Previews directory is not found", body = AppError),
    ),
    tag = "Videos",
)]
async fn delete_previews(Path(id): Path<i64>) -> crate::Result<()> {
    let previews_dir = PreviewsDirAsset::new(id);
    previews_dir.delete_dir().await?;
    Ok(())
}

/// Cancel task with provided id
#[utoipa::path(
    delete,
    path = "/tasks/transcode/{id}",
    params(
        ("id", description = "Task id"),
    ),
    responses(
        (status = 200),
        (status = 400, description = "Task can't be canceled or it is not found", body = AppError),
    ),
    tag = "Tasks",
)]
async fn cancel_transcode_task(
    State(tasks): State<&'static TaskResource>,
    Path(task_id): Path<Uuid>,
) -> Result<(), StatusCode> {
    tasks
        .transcode_tasks
        .cancel_task(task_id)
        .map_err(|_| StatusCode::BAD_REQUEST)
}

/// Get all running transcode tasks
#[utoipa::path(
    get,
    path = "/tasks/transcode",
    responses(
        (status = 200, body = inline(Vec<Task<TranscodeJob>>)),
    ),
    tag = "Tasks",
)]
async fn transcode_tasks(State(tasks): State<&'static TaskResource>) -> Json<serde_json::Value> {
    Json(tasks.transcode_tasks.tasks())
}

/// Cancel task with provided id
#[utoipa::path(
    delete,
    path = "/tasks/previews/{id}",
    params(
        ("id", description = "Task id"),
    ),
    responses(
        (status = 200),
        (status = 400, description = "Task can't be canceled", body = AppError),
        (status = 400, description = "Task can't be found", body = AppError),
    ),
    tag = "Tasks",
)]
async fn cancel_previews_task(
    State(tasks): State<&'static TaskResource>,
    Path(task_id): Path<Uuid>,
) -> crate::Result<()> {
    tasks.previews_tasks.cancel_task(task_id)?;
    Ok(())
}

/// Stop watch session
#[utoipa::path(
    delete,
    path = "/tasks/watch_session/{id}",
    params(
        ("id", description = "Task id"),
    ),
    responses(
        (status = 200),
        (status = 400, description = "Task can't be canceled", body = AppError),
        (status = 400, description = "Task can't be found", body = AppError),
    ),
    tag = "Tasks",
)]
async fn stop_watch_session(
    State(tasks): State<&'static TaskResource>,
    Path(task_id): Path<Uuid>,
) -> crate::Result<()> {
    tasks.watch_sessions.cancel_task(task_id)?;
    Ok(())
}

/// Get all running tasks
#[utoipa::path(
    get,
    path = "/tasks/previews",
    responses(
        (status = 200, body = inline(Vec<Task<PreviewsJob>>))
    ),
    tag = "Tasks",
)]
async fn previews_tasks(State(tasks): State<&'static TaskResource>) -> Json<serde_json::Value> {
    Json(tasks.previews_tasks.tasks())
}

/// SSE stream of current tasks progress
#[utoipa::path(
    get,
    path = "/tasks/progress",
    responses(
        (status = 200, body = [u8]),
    ),
    tag = "Tasks",
)]
async fn progress(
    State(tasks): State<&'static TaskResource>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let ProgressChannel(channel) = &tasks.progress_channel;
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

/// Server configuration
#[utoipa::path(
    get,
    path = "/configuration",
    responses(
        (status = 200, body = config::UtoipaConfigSchema),
    ),
    tag = "Configuration",
)]
async fn server_configuration() -> Json<Vec<SerializedSetting>> {
    Json(config::CONFIG.json())
}

/// Server version
#[utoipa::path(
    get,
    path = "/version",
    responses(
        (status = 200, body = String),
    ),
    tag = "Configuration",
)]
async fn server_version() -> &'static str {
    #[cfg(debug_assertions)]
    {
        concat!(env!("CARGO_PKG_VERSION"), "\n", "debug build")
    }
    #[cfg(not(debug_assertions))]
    {
        concat!(env!("CARGO_PKG_VERSION"), "\n", "release build")
    }
}

/// Server capabilities
#[utoipa::path(
    get,
    path = "/configuration/capabilities",
    responses(
        (status = 200, body = Capabilities),
    ),
    tag = "Configuration",
)]
async fn server_capabilities() -> Json<Capabilities> {
    Json(Capabilities::parse().await)
}

/// Update server configuration
#[utoipa::path(
    patch,
    path = "/configuration",
    request_body(
        content = serde_json::Value, description = "Key/value configuration pairs", content_type = "application/json"
    ),
    responses(
        (status = 200, body = ConfigurationApplyResult),
    ),
    tag = "Configuration",
)]
async fn update_server_configuration(
    Json(new_config): Json<serde_json::Value>,
) -> crate::Result<Json<ConfigurationApplyResult>> {
    let result = config::CONFIG.apply_json(new_config)?;
    let table = config::CONFIG.construct_table();

    let config_path = APP_RESOURCES.config_path.to_owned();
    let mut config_file = config::ConfigFile::open(config_path).await?;

    config_file.write_toml(table).await?;
    Ok(Json(result))
}

/// Reset server configuration to its defaults
#[utoipa::path(
    post,
    path = "/configuration/reset",
    responses(
        (status = 200, description = "Server configuration is reset"),
    ),
    tag = "Configuration",
)]
async fn reset_server_configuration() -> crate::Result<()> {
    config::CONFIG.reset_config_values();

    let table = config::CONFIG.construct_table();

    let config_path = APP_RESOURCES.config_path.to_owned();
    let mut config_file = config::ConfigFile::open(config_path).await?;

    config_file.write_toml(table).await?;
    Ok(())
}

#[derive(Debug, Deserialize, serde::Serialize, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum ProviderOrder {
    Discover(Vec<MetadataProvider>),
    Movie(Vec<MetadataProvider>),
    Show(Vec<MetadataProvider>),
    Torrent(Vec<TorrentIndexIdentifier>),
}

/// Update providers order
///
/// Returns updated order
#[utoipa::path(
    put,
    path = "/configuration/providers",
    request_body = ProviderOrder,
    responses(
        (status = 200, body = Vec<String>, description = "Updated ordering of providers"),
    ),
    tag = "Configuration",
)]
async fn order_providers(
    State(providers): State<&'static MetadataProvidersStack>,
    Json(new_order): Json<ProviderOrder>,
) -> Json<Vec<String>> {
    let new_order: Vec<_> = match new_order {
        ProviderOrder::Discover(order) => providers
            .order_discover_providers(order)
            .into_iter()
            .map(|x| x.provider_identifier().to_string())
            .collect(),
        ProviderOrder::Movie(order) => providers
            .order_movie_providers(order)
            .into_iter()
            .map(|x| x.provider_identifier().to_string())
            .collect(),
        ProviderOrder::Show(order) => providers
            .order_show_providers(order)
            .into_iter()
            .map(|x| x.provider_identifier().to_string())
            .collect(),
        ProviderOrder::Torrent(order) => providers
            .order_torrent_indexes(order)
            .into_iter()
            .map(|x| x.provider_identifier().to_string())
            .collect(),
    };
    Json(new_order)
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ProviderOrderResponse {
    discover: Vec<MetadataProvider>,
    movie: Vec<MetadataProvider>,
    show: Vec<MetadataProvider>,
    torrent: Vec<TorrentIndexIdentifier>,
}

/// Get providers order
#[utoipa::path(
    get,
    path = "/configuration/providers",
    responses(
        (status = 200, body = ProviderOrderResponse, description = "Ordering of providers"),
    ),
    tag = "Configuration",
)]
async fn get_providers_order(
    State(providers): State<&'static MetadataProvidersStack>,
) -> Json<ProviderOrderResponse> {
    let movie = providers
        .movie_providers()
        .iter()
        .map(|p| p.provider_identifier())
        .collect();

    let show = providers
        .show_providers()
        .iter()
        .map(|p| p.provider_identifier())
        .collect();
    let discover = providers
        .discover_providers()
        .iter()
        .map(|p| p.provider_identifier())
        .collect();

    let torrent = providers
        .torrent_indexes()
        .iter()
        .map(|p| p.provider_identifier())
        .collect();

    Json(ProviderOrderResponse {
        movie,
        show,
        discover,
        torrent,
    })
}

#[derive(Debug, serde::Deserialize, utoipa::ToSchema)]
pub struct StartHlsStreamRequest {
    variant_id: Option<uuid::Uuid>,
    video_codec: Option<VideoCodec>,
    audio_codec: Option<AudioCodec>,
    video_track: Option<usize>,
    audio_track: Option<usize>,
}

#[derive(Debug, serde::Deserialize, utoipa::ToSchema)]
pub struct StartDirectStreamRequest {
    variant_id: Option<uuid::Uuid>,
}

#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct StartWatchSessionResponse {
    task_id: uuid::Uuid,
}

/// Start direct stream session
#[utoipa::path(
    post,
    path = "/watch/direct/start/{id}",
    params(
        ("id", description = "Video id"),
    ),
    responses(
        (status = 200, body = StartWatchSessionResponse),
        (status = 404, description = "Video is not found", body = AppError),
    ),
    tag = "Watch",
)]
#[tracing::instrument(skip_all, fields(%video_id))]
async fn start_direct_stream(
    Path(video_id): Path<i64>,
    State(app_state): State<AppState>,
    TypedHeader(user_agent): TypedHeader<axum_extra::headers::UserAgent>,
    Json(payload): Json<StartDirectStreamRequest>,
) -> crate::Result<Json<StartWatchSessionResponse>> {
    let watch_sessions = &app_state.tasks.watch_sessions;
    let source = app_state.get_source_by_id(video_id)?;
    let total_duration = source.video.fetch_duration().await.map(Into::into)?;
    let exit_token = app_state.tasks.parent_cancellation_token.child_token();

    let task = WatchTask {
        video_id,
        total_duration,
        variant_id: payload.variant_id,
        method: crate::watch::StreamMethod::DirectPlay,
        client_agent: user_agent.to_string(),
        client_type: ClientType::WebClient,
        exit_token: exit_token.clone(),
        stream: crate::watch::Stream::DirectPlay,
    };
    let task_id = watch_sessions.start_task(task, Some(exit_token))?;
    Ok(Json(StartWatchSessionResponse { task_id }))
}

/// Start new hls watch session
#[utoipa::path(
    post,
    path = "/watch/hls/start/{id}",
    params(
        ("id", description = "Video id"),
    ),
    request_body = StartHlsStreamRequest,
    responses(
        (status = 200, body = StartWatchSessionResponse),
        (status = 404, description = "Video is not found", body = AppError),
    ),
    tag = "Watch",
)]
#[tracing::instrument(skip_all, fields(%video_id))]
async fn start_hls_stream(
    Path(video_id): Path<i64>,
    State(app_state): State<AppState>,
    TypedHeader(user_agent): TypedHeader<axum_extra::headers::UserAgent>,
    Json(payload): Json<StartHlsStreamRequest>,
) -> crate::Result<Json<StartWatchSessionResponse>> {
    let tracker = app_state.tasks.tracker.clone();
    let watch_sessions = &app_state.tasks.watch_sessions;
    let source = app_state.get_source_by_id(video_id)?;
    let video = payload
        .variant_id
        .and_then(|id| source.find_variant_video(&id.to_string()))
        .unwrap_or(&source.video);

    let metadata = video.metadata().await?;
    let video_track = match payload.video_track {
        Some(t) => metadata.video_streams().nth(t),
        None => metadata
            .video_streams()
            .find(|t| t.is_default())
            .or(metadata.video_streams().next()),
    }
    .map(|t| t.index)
    .ok_or(AppError::not_found("video stream is not found"))?;

    let audio_track = match payload.audio_track {
        Some(t) => metadata.audio_streams().nth(t),
        None => metadata
            .audio_streams()
            .find(|t| t.is_default())
            .or(metadata.audio_streams().next()),
    }
    .map(|t| t.index)
    .ok_or(AppError::not_found("audio stream is not found"))?;

    let total_duration = metadata.duration().into();
    let exit_token = app_state.tasks.parent_cancellation_token.child_token();
    let task_id = uuid::Uuid::new_v4();
    let dispatcher = ProgressDispatcher::<WatchTask>::new(watch_sessions, task_id);
    let configuration = HlsStreamConfiguration::new(
        payload.video_codec,
        payload.audio_codec,
        video_track,
        audio_track,
    )
    .await;
    let stream = WatchTask::spawn_hls(
        video,
        configuration.clone(),
        dispatcher,
        exit_token.clone(),
        tracker,
    )
    .await;

    let task = WatchTask {
        video_id,
        total_duration,
        variant_id: payload.variant_id,
        method: crate::watch::StreamMethod::Hls,
        client_agent: user_agent.to_string(),
        client_type: ClientType::WebClient,
        exit_token: exit_token.clone(),
        stream: crate::watch::Stream::Hls {
            handle: stream,
            configuration,
        },
    };
    watch_sessions.start_with_id(task, task_id, Some(exit_token))?;
    Ok(Json(StartWatchSessionResponse { task_id }))
}

/// M3U8 manifest of live transcode task
#[utoipa::path(
    get,
    path = "/watch/hls/{id}/manifest",
    params(
        ("id", description = "Task id"),
    ),
    responses(
        (status = 200, body = String),
        (status = 400, description = "Task uuid is incorrect", body = AppError),
        (status = 404, description = "Task is not found", body = AppError),
    ),
    tag = "Watch",
)]
async fn hls_manifest(
    Path(stream_id): Path<uuid::Uuid>,
    State(tasks): State<&'static TaskResource>,
) -> crate::Result<String> {
    let sessions = tasks.watch_sessions.tasks.lock().unwrap();
    let job = sessions
        .iter()
        .find_map(|v| {
            if v.id != stream_id {
                return None;
            }
            match &v.kind.stream {
                crate::watch::Stream::DirectPlay => None,
                crate::watch::Stream::Hls { handle, .. } => Some(handle),
            }
        })
        .ok_or(AppError::not_found("Hls task not found"))?;
    Ok(job.playlist().to_string())
}

/// Retrieve init segment
#[utoipa::path(
    get,
    path = "/watch/hls/{id}/init",
    params(
        ("id", description = "Transcode job"),
        ("segment", description = "Desired segment"),
    ),
    responses(
        (status = 200, body = [u8]),
        (status = 404, description = "Transcode job is not found", body = AppError),
        (status = 500, description = "Transcode job is available", body = AppError),
    ),
    tag = "Watch",
)]
async fn hls_init(
    Path(stream_id): Path<uuid::Uuid>,
    State(tasks): State<&'static TaskResource>,
) -> crate::Result<axum::response::Response> {
    use axum_extra::headers::{HeaderMap, HeaderMapExt};
    use std::str::FromStr;
    use tokio::fs::File;

    let job = {
        let sessions = tasks.watch_sessions.tasks.lock().unwrap();
        sessions
            .iter()
            .find_map(|v| {
                if v.id != stream_id {
                    return None;
                }
                match &v.kind.stream {
                    crate::watch::Stream::DirectPlay => None,
                    crate::watch::Stream::Hls { handle, .. } => Some(handle),
                }
            })
            .cloned()
            .ok_or(AppError::not_found("Hls task not found"))?
    };
    let mut header_map = HeaderMap::new();
    let path = job.request_init().await?;
    let file = File::open(&path).await?;
    let metadata = file.metadata().await?;
    let stream = ReaderStream::new(file);
    if let Ok(modified) = metadata.modified() {
        header_map.typed_insert(headers::LastModified::from(modified));
    }
    header_map.typed_insert(headers::ContentType::from_str("video/mp4").unwrap());
    let file_stream = axum_extra::response::FileStream::new(stream)
        .file_name("init.mp4")
        .content_size(metadata.len());
    Ok((header_map, file_stream).into_response())
}

/// Retrieve hls segment
#[utoipa::path(
    get,
    path = "/watch/hls/{id}/segment/{segment}",
    params(
        ("id", description = "Transcode job"),
        ("segment", description = "Desired segment"),
    ),
    responses(
        (status = 200, body = [u8]),
        (status = 404, description = "Transcode job is not found", body = AppError),
        (status = 500, description = "Transcode job is available", body = AppError),
    ),
    tag = "Watch",
)]
#[tracing::instrument(level = "debug", skip(tasks), fields(%stream_id))]
async fn hls_segment(
    Path((stream_id, index)): Path<(uuid::Uuid, usize)>,
    State(tasks): State<&'static TaskResource>,
) -> crate::Result<axum::response::Response> {
    use axum_extra::headers::{HeaderMap, HeaderMapExt};
    use std::str::FromStr;
    use tokio::fs::File;

    let job = {
        let sessions = tasks.watch_sessions.tasks.lock().unwrap();
        sessions
            .iter()
            .find_map(|v| {
                if v.id != stream_id {
                    return None;
                }
                match &v.kind.stream {
                    crate::watch::Stream::DirectPlay => None,
                    crate::watch::Stream::Hls { handle, .. } => Some(handle),
                }
            })
            .cloned()
            .ok_or(AppError::not_found("Hls task not found"))?
    };

    let path = job.request_segment(index).await?;

    let mut header_map = HeaderMap::new();
    let file = File::open(&path).await?;
    let metadata = file.metadata().await?;
    let stream = ReaderStream::new(file);
    if let Ok(modified) = metadata.modified() {
        header_map.typed_insert(headers::LastModified::from(modified));
    }
    header_map.typed_insert(headers::ContentType::from_str("video/mp4").unwrap());
    let file_stream = axum_extra::response::FileStream::new(stream)
        .file_name("init.mp4")
        .content_size(metadata.len());
    Ok((header_map, file_stream).into_response())
}

pub(super) fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(actor_list))
        .routes(routes!(actor_poster))
        .routes(routes!(server_configuration, update_server_configuration))
        .routes(routes!(server_capabilities))
        .routes(routes!(get_providers_order, order_providers))
        .routes(routes!(reset_server_configuration))
        .routes(routes!(episode_poster))
        .routes(routes!(external_ids))
        .routes(routes!(fix_metadata))
        .routes(routes!(watch_episode))
        .routes(routes!(delete_episode, local_episode))
        .routes(routes!(delete_movie))
        .routes(routes!(watch_movie))
        .routes(routes!(all_local_movies))
        .routes(routes!(delete_season))
        .routes(routes!(delete_show))
        .routes(routes!(all_local_shows))
        .routes(routes!(alter_movie_metadata, get_movie))
        .routes(routes!(movie_backdrop))
        .routes(routes!(fix_movie_metadata))
        .routes(routes!(movie_poster))
        .routes(routes!(reset_movie_metadata))
        .routes(routes!(reconciliate_lib))
        .routes(routes!(search_content))
        .routes(routes!(get_trending_movies))
        .routes(routes!(get_trending_shows))
        .routes(routes!(season_poster))
        .routes(routes!(alter_show_metadata, get_show))
        .routes(routes!(show_backdrop))
        .routes(routes!(fix_show_metadata))
        .routes(routes!(show_poster))
        .routes(routes!(reset_show_metadata))
        .routes(routes!(alter_season_metadata, get_season))
        .routes(routes!(alter_episode_metadata, get_episode))
        .routes(routes!(previews_tasks))
        .routes(routes!(cancel_previews_task))
        .routes(routes!(progress))
        .routes(routes!(transcode_tasks))
        .routes(routes!(cancel_transcode_task))
        .routes(routes!(stop_watch_session))
        .routes(routes!(search_torrent))
        .routes(routes!(get_all_variants))
        .routes(routes!(server_version))
        .routes(routes!(contents_video))
        .routes(routes!(get_video_by_id, remove_video))
        .routes(routes!(video_content_metadata))
        .routes(routes!(delete_previews, generate_previews))
        .routes(routes!(previews))
        .routes(routes!(transcode_video))
        .routes(routes!(remove_variant))
        .routes(routes!(watch))
        .routes(routes!(start_direct_stream))
        .routes(routes!(start_hls_stream))
        .routes(routes!(hls_init))
        .routes(routes!(hls_manifest))
        .routes(routes!(hls_segment))
}
