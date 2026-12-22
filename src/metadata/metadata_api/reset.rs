use std::{collections::HashMap, path::PathBuf};

use crate::{
    AppError, AppErrorKind, Db, config, db,
    library::{Source, media::Video},
    metadata::{
        MovieMetadataProvider, ShowMetadataProvider,
        metadata_api::{
            asset_saver::AssetTasks,
            bucket::{BucketItem, BucketKey, bucket_items},
            merge::try_merge_chunks,
            movie::MovieMetadataApi,
            show::{BatchShowApi, ShowItem, ShowMetadataApi},
        },
    },
    parser::{movie::MovieIdentifier, show::ShowIdentifier},
    utils,
};

struct ShowVideoItem {
    source: Source,
    metadata_id: i64,
    identifier: ShowIdentifier,
}

impl BucketItem for ShowVideoItem {
    fn title(&self) -> &str {
        &self.identifier.title
    }

    fn year(&self) -> Option<u16> {
        self.identifier.year
    }
}

impl ShowItem for ShowVideoItem {
    fn title(&self) -> &str {
        &self.identifier.title
    }

    fn season(&self) -> usize {
        self.identifier.season.into()
    }

    fn episode(&self) -> usize {
        self.identifier.episode.into()
    }

    fn fallback_source(&self) -> Option<Source> {
        Some(self.source.clone())
    }
}

async fn bucket_show_videos(
    db: &Db,
    show_id: i64,
) -> crate::Result<HashMap<BucketKey, Vec<ShowVideoItem>>> {
    let rows = sqlx::query!(
        "select videos.id, videos.path, episodes.metadata_id, seasons.number as season, episodes.number as episode
         from seasons
         join episodes on episodes.season_id = seasons.id
         join videos on videos.metadata_id = episodes.metadata_id
         where seasons.show_id = ?",
        show_id
    )
    .fetch_all(&db.pool)
    .await?;
    if rows.is_empty() {
        sqlx::query_scalar!("select metadata_id from shows where id = ?", show_id)
            .fetch_one(&db.pool)
            .await?;
    }
    let videos = rows.into_iter().map(|row| {
        let path = PathBuf::from(row.path);
        let identifier =
            ShowIdentifier::from_path(&path).unwrap_or_else(|partial| ShowIdentifier {
                episode: partial.episode.unwrap_or(row.episode as u16),
                season: partial.season.unwrap_or(row.season as u16),
                title: partial.title,
                year: partial.year,
                attributes: partial.attributes,
            });
        ShowVideoItem {
            source: Source {
                id: row.id,
                video: Video::from_path_unchecked(path),
                variants: Vec::new(),
            },
            metadata_id: row.metadata_id,
            identifier,
        }
    });
    Ok(bucket_items(videos))
}

pub struct ShowMetadataReset<T> {
    api: ShowMetadataApi<T>,
}

impl<T> ShowMetadataReset<T>
where
    T: ShowMetadataProvider + Clone + Send + Sync + 'static,
{
    pub fn new(api: ShowMetadataApi<T>) -> Self {
        Self { api }
    }

    pub async fn reset(&self, show_id: i64) -> crate::Result<()> {
        let buckets = bucket_show_videos(self.api.db, show_id).await?;
        if buckets.is_empty() {
            return Ok(());
        }
        let (
            config::scan::MaxShowConcurrency(concurrency),
            config::scan::MaxAssetConcurrency(assets_concurrency),
        ) = config::CONFIG.get_values();

        let resolved =
            BatchShowApi::<_, ()>::resolve_title_buckets(&self.api, buckets, concurrency).await?;

        let mut assets = AssetTasks::new(self.api.http_client.clone());
        let mut tx = self.api.db.pool.begin_with(db::BEGIN_IMMEDIATE).await?;
        for tree in resolved {
            let written = self.api.flush_show_tree(&mut tx, &mut assets, tree).await?;
            for episode in written.episodes() {
                for video in &episode.items {
                    let path = video.source.video.path().to_string_lossy();
                    let updated = sqlx::query!(
                        "update videos set metadata_id = ? where id = ? and metadata_id = ? and path = ?",
                        episode.metadata_id,
                        video.source.id,
                        video.metadata_id,
                        path,
                    )
                    .execute(&mut *tx)
                    .await?;
                    if updated.rows_affected() != 1 {
                        return Err(AppError::new(
                            "video changed during the reset, retry the request.",
                            AppErrorKind::Duplicate,
                        ));
                    }
                }
            }
        }
        tx.commit().await?;
        assets.save(assets_concurrency.max(1), ()).await;
        Ok(())
    }
}

struct MovieVideoItem {
    source: Source,
    metadata_id: i64,
    identifier: MovieIdentifier,
}

impl BucketItem for MovieVideoItem {
    fn title(&self) -> &str {
        &self.identifier.title
    }

    fn year(&self) -> Option<u16> {
        self.identifier.year
    }
}

async fn bucket_movie_videos(
    db: &Db,
    movie_id: i64,
) -> crate::Result<HashMap<BucketKey, Vec<MovieVideoItem>>> {
    let rows = sqlx::query!(
        "select videos.id, videos.path, movies.metadata_id
         from movies
         join videos on videos.metadata_id = movies.metadata_id
         where movies.id = ?",
        movie_id
    )
    .fetch_all(&db.pool)
    .await?;
    let videos = rows.into_iter().map(|row| {
        let path = PathBuf::from(row.path);
        let identifier =
            MovieIdentifier::from_path(&path).unwrap_or_else(|partial| MovieIdentifier {
                title: partial.title,
                year: partial.year,
                attributes: partial.attributes,
            });
        MovieVideoItem {
            source: Source {
                id: row.id,
                video: Video::from_path_unchecked(path),
                variants: Vec::new(),
            },
            metadata_id: row.metadata_id,
            identifier,
        }
    });
    Ok(bucket_items(videos))
}

pub struct MovieMetadataReset<T> {
    api: MovieMetadataApi<T>,
}

impl<T> MovieMetadataReset<T>
where
    T: MovieMetadataProvider + Clone + Send + Sync + 'static,
{
    pub fn new(api: MovieMetadataApi<T>) -> Self {
        Self { api }
    }

    pub async fn reset(&self, movie_id: i64) -> crate::Result<()> {
        let buckets = bucket_movie_videos(self.api.db, movie_id).await?;
        if buckets.is_empty() {
            return Ok(());
        }
        let (
            config::scan::MaxMovieConcurrency(concurrency),
            config::scan::MaxAssetConcurrency(assets_concurrency),
        ) = config::CONFIG.get_values();

        let api = self.api.clone();
        let searches = buckets.into_iter().map(|(key, items)| {
            let api = api.clone();
            async move {
                if key.title.is_empty() {
                    return Err(AppError::unprocessable(
                        "could not identify a movie title from its video paths",
                    ));
                }
                let movie = api
                    .search_movie_title(&key.title, key.year)
                    .await?
                    .ok_or_else(|| {
                        AppError::unprocessable(format!("no movie matched '{}'", key.title))
                    })?;
                Ok((movie, items))
            }
        });
        let (matches, mut groups): (Vec<_>, Vec<_>) =
            utils::run_concurrent_tasks(searches, concurrency)
                .await?
                .into_iter()
                .unzip();
        try_merge_chunks(&matches, &mut groups);

        let mut assets = AssetTasks::new(self.api.http_client.clone());
        let mut tx = self.api.db.pool.begin_with(db::BEGIN_IMMEDIATE).await?;
        for (lookup, items) in matches
            .into_iter()
            .zip(groups)
            .filter(|(_, videos)| !videos.is_empty())
        {
            let local_id = api
                .get_or_insert_lookup(lookup, &mut tx, &mut assets)
                .await?;
            for video in items {
                let path = video.source.video.path().to_string_lossy();
                let updated = sqlx::query!(
                    "update videos set metadata_id = ? where id = ? and metadata_id = ? and path = ?",
                    local_id.metadata_id,
                    video.source.id,
                    video.metadata_id,
                    path,
                )
                .execute(&mut *tx)
                .await?;

                if updated.rows_affected() != 1 {
                    return Err(AppError::new(
                        "video changed during the reset, retry the request.",
                        AppErrorKind::Duplicate,
                    ));
                }
            }
        }

        tx.commit().await?;
        assets.save(assets_concurrency.max(1), ()).await;
        Ok(())
    }
}
