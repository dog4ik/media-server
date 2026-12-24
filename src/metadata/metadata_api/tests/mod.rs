//! Tests for the metadata_api resolve/write/reconcile pipeline.

use sqlx::SqlitePool;

use crate::{
    db::{Db, DbActions, DbHistory, LocalContentId},
    library::Source,
    metadata::metadata_api::asset_saver::AssetTasks,
};

use super::{
    MetadataLookup,
    reconcile::reconcile_show_tree,
    show::{ShowItem, ShowMetadataApi},
};

use std::assert_matches;

pub mod provider_mock;

/// Minimal [`ShowItem`] standing in for a library video. `fallback_source` is
/// `None`, modelling an episode marked watched outside the library.
#[derive(Clone)]
pub struct TestItem {
    pub season: usize,
    pub episode: usize,
}

impl ShowItem for TestItem {
    fn title(&self) -> &str {
        "test show"
    }

    fn season(&self) -> usize {
        self.season
    }
    fn episode(&self) -> usize {
        self.episode
    }
    fn fallback_source(&self) -> Option<Source> {
        None
    }
}

pub fn leak_db(pool: SqlitePool) -> &'static Db {
    Box::leak(Box::new(Db { pool }))
}

mod search_show {
    use super::provider_mock::{MockProvider, ShowTreeBuilder};
    use super::*;

    #[sqlx::test]
    async fn search_show_by_id_external(pool: SqlitePool) -> anyhow::Result<()> {
        let db = leak_db(pool);
        // The provider knows the show, but it is absent from the local db -> New.
        let show_tree = ShowTreeBuilder::new(1).season(1, 1..=1);
        let expected = show_tree.show_key().show_metadata();
        let api = ShowMetadataApi::new_test(MockProvider::new([show_tree], []), db);

        let show = api
            .search_show_by_id::<LocalContentId>(&expected.metadata_id)
            .await?;
        let MetadataLookup::New { metadata } = show else {
            panic!("metadata must be new");
        };
        assert_eq!(metadata.metadata_id, expected.metadata_id);
        assert_eq!(metadata.seasons, Some(vec![1]));
        assert_eq!(metadata.metadata_provider, expected.metadata_provider);
        Ok(())
    }

    #[sqlx::test]
    async fn search_show_by_id_internal(pool: SqlitePool) -> anyhow::Result<()> {
        let db = leak_db(pool);
        // Seed the show locally and let the provider serve the very same show.
        let builder = ShowTreeBuilder::new(1).season(1, 1..=1);
        let saved = builder.save(db).await?;
        let api = ShowMetadataApi::new_test(MockProvider::new([builder], []), db);

        let show = api
            .search_show_by_id::<LocalContentId>(&saved.key.show_metadata().metadata_id)
            .await?;
        let MetadataLookup::Local(local_id) = show else {
            panic!("metadata must be local");
        };
        assert_eq!(local_id.metadata_id, saved.metadata_id);
        assert_eq!(local_id.id, saved.content_id);
        Ok(())
    }
}

#[sqlx::test]
async fn title_buckets_merge_before_resolving_episodes(pool: SqlitePool) -> anyhow::Result<()> {
    use super::{bucket::BucketKey, show::BatchShowApi};
    use provider_mock::{MockProvider, ShowTreeBuilder};

    let db = leak_db(pool);
    let new_show = ShowTreeBuilder::new(12).season(1, [1, 2]);
    let local_show = ShowTreeBuilder::new(34).season(1, [3]);
    let saved = local_show.save(db).await?;
    let api = ShowMetadataApi::new_test(MockProvider::new([new_show, local_show], []), db);
    let buckets = [("show 12", 1), ("ow 12", 2), ("show 34", 3)]
        .into_iter()
        .map(|(title, episode)| {
            (
                BucketKey {
                    title: title.into(),
                    year: None,
                },
                vec![TestItem { season: 1, episode }],
            )
        })
        .collect();
    let trees = BatchShowApi::<_, ()>::resolve_title_buckets(&api, buckets, 2).await?;
    assert_eq!(trees.len(), 2);
    for tree in trees {
        let episodes = &tree.seasons[0].episodes;
        match tree.show_lookup {
            MetadataLookup::New { metadata } => {
                assert_eq!(metadata.metadata_id, "show_12");
                assert_eq!(metadata.external_ids.unwrap()[0].id, "show_12");
                assert_eq!(
                    episodes
                        .iter()
                        .map(|ep| ep.items[0].episode)
                        .collect::<Vec<_>>(),
                    [1, 2]
                );
            }
            MetadataLookup::Local(local) => {
                assert_eq!(local.id, saved.content_id);
                assert_eq!(episodes[0].items[0].episode, 3);
            }
            MetadataLookup::Missing => panic!("all bucket titles should match"),
        }
    }
    Ok(())
}

#[sqlx::test]
async fn reset_uses_fallback_for_an_unmatched_title(pool: SqlitePool) -> anyhow::Result<()> {
    use super::reset::ShowMetadataReset;
    use crate::db::DbVideo;
    use provider_mock::{MockProvider, ShowTreeBuilder};

    let db = leak_db(pool);
    let original = ShowTreeBuilder::new(9).season(1, [1]).save(db).await?;
    let original_episode = original.episode(1, 1).unwrap().metadata_id;
    let target = ShowTreeBuilder::new(12).season(1, [1]);
    let saved = target.save(db).await?;
    for path in ["Show 12 S01E01.mkv", "S01E02.mkv"] {
        db.insert_video(DbVideo {
            path: path.into(),
            metadata_id: Some(original_episode),
            ..Default::default()
        })
        .await?;
    }
    let reset = ShowMetadataReset::new(ShowMetadataApi::new_test(
        MockProvider::new([target], []),
        db,
    ));
    let video_links = || {
        sqlx::query_scalar::<_, i64>("SELECT metadata_id FROM videos ORDER BY path")
            .fetch_all(&db.pool)
    };
    let tree_counts = || {
        sqlx::query_as::<_, (i64, i64, i64)>(
            "SELECT (SELECT count(*) FROM shows), (SELECT count(*) FROM seasons),
                    (SELECT count(*) FROM episodes)",
        )
        .fetch_one(&db.pool)
    };

    let error = reset.reset(original.content_id).await.unwrap_err();
    assert_eq!(error.kind, crate::AppErrorKind::Unprocessable);
    assert_eq!(video_links().await?, [original_episode; 2]);
    assert_eq!(tree_counts().await?, (2, 2, 2));

    sqlx::query("UPDATE videos SET path = 'Unknown S01E02.mkv' WHERE path = 'S01E02.mkv'")
        .execute(&db.pool)
        .await?;
    reset.reset(original.content_id).await?;
    let fallback = sqlx::query_as::<_, (i64, String, i64, String, i64, String)>(
        "select episodes.metadata_id, show_meta.title, seasons.number, season_meta.title,
                episodes.number, episode_meta.title
         from videos
         join episodes on episodes.metadata_id = videos.metadata_id
         join seasons on seasons.id = episodes.season_id
         join shows on shows.id = seasons.show_id
         join metadata as show_meta on show_meta.id = shows.metadata_id
         join metadata as season_meta on season_meta.id = seasons.metadata_id
         join metadata as episode_meta on episode_meta.id = episodes.metadata_id
         where videos.path = 'Unknown S01E02.mkv'",
    )
    .fetch_one(&db.pool)
    .await?;
    let (fallback_episode, show_title, season_number, season_title, episode_number, episode_title) =
        fallback;
    assert_eq!(show_title, "Unknown");
    assert_eq!((season_number, season_title.as_str()), (1, "Season 1"));
    assert_eq!((episode_number, episode_title.as_str()), (2, "Episode 2"));
    let expected_links = [saved.episode(1, 1).unwrap().metadata_id, fallback_episode];
    assert_eq!(video_links().await?, expected_links);
    assert_eq!(tree_counts().await?, (3, 3, 3));

    reset.reset(original.content_id).await?;
    assert_eq!(video_links().await?, expected_links);
    assert_eq!(tree_counts().await?, (3, 3, 3));
    Ok(())
}

#[sqlx::test]
async fn movie_reset_uses_fallback_for_unmatched_titles(pool: SqlitePool) -> anyhow::Result<()> {
    use super::{movie::MovieMetadataApi, reset::MovieMetadataReset};
    use crate::db::DbVideo;
    use provider_mock::{MockProvider, MovieKey};

    let db = leak_db(pool);
    let api = MovieMetadataApi::new_test(
        MockProvider::new([], [MovieKey::new(9), MovieKey::new(12)]),
        db,
    );
    let original = api.get_or_insert_movie("movie9").await?;
    let original_id = original.content;
    original.commit(1).await?;
    let target = api.get_or_insert_movie("movie12").await?;
    let target_id = target.content;
    target.commit(1).await?;
    for path in ["2024.mkv", "Movie 12.mkv", "Second Local Movie 2024.mkv"] {
        db.insert_video(DbVideo {
            path: path.into(),
            metadata_id: Some(original_id.metadata_id),
            ..Default::default()
        })
        .await?;
    }

    let reset = MovieMetadataReset::new(api);
    let video_links = || {
        sqlx::query_as::<_, (i64, String, Option<String>)>(
            "select movies.metadata_id, metadata.title, external_ids.external_id
             from videos
             join movies on movies.metadata_id = videos.metadata_id
             join metadata on metadata.id = movies.metadata_id
             left join external_ids on external_ids.metadata_id = metadata.id
             order by videos.path",
        )
        .fetch_all(&db.pool)
    };
    let movie_count =
        || sqlx::query_scalar::<_, i64>("select count(*) from movies").fetch_one(&db.pool);

    let original_links = video_links().await?;
    let error = reset.reset(original_id.id).await.unwrap_err();
    assert_eq!(error.kind, crate::AppErrorKind::Unprocessable);
    assert_eq!(video_links().await?, original_links);
    assert_eq!(movie_count().await?, 2);

    sqlx::query("update videos set path = 'A Local Story 2024.mkv' where path = '2024.mkv'")
        .execute(&db.pool)
        .await?;
    reset.reset(original_id.id).await?;
    let links = video_links().await?;
    assert_eq!(links.len(), 3);
    assert_eq!(
        (links[0].1.as_str(), links[0].2.as_deref()),
        ("A Local Story", None)
    );
    assert_eq!(links[1].0, target_id.metadata_id);
    assert_eq!(links[1].2.as_deref(), Some("movie12"));
    assert_eq!(
        (links[2].1.as_str(), links[2].2.as_deref()),
        ("Second Local Movie", None)
    );
    assert_eq!(movie_count().await?, 4);

    reset.reset(original_id.id).await?;
    assert_eq!(video_links().await?, links);
    assert_eq!(movie_count().await?, 4);
    Ok(())
}

#[sqlx::test]
async fn reconcile_updates_in_place(pool: SqlitePool) -> anyhow::Result<()> {
    use provider_mock::{MockProvider, ShowTreeBuilder};

    let db = leak_db(pool);

    // Seed the existing local show: one season with episodes s1e1 and s1e2.
    let saved = ShowTreeBuilder::new(1).season(1, 1..=2).save(db).await?;
    let s1e1 = *saved.episode(1, 1).expect("s1e1 was seeded");
    let s1e2 = *saved.episode(1, 2).expect("s1e2 was seeded");

    // Watch history on s1e1, to prove the FK survives the in-place metadata update.
    db.insert_history(DbHistory {
        id: None,
        time: 42,
        is_finished: true,
        update_time: Some(time::OffsetDateTime::now_utc().into()),
        metadata_id: s1e1.metadata_id,
    })
    .await?;

    // The corrected metadata is a *different* show served by the provider: it keeps
    // s1e1 (matches the existing tree), adds s1e3 and omits the existing s1e2.
    let corrected = ShowTreeBuilder::new(2).season(1, [1, 3]);
    let corrected_show = corrected.show_key();
    let corrected_meta = corrected_show.show_metadata();
    let corrected_s1e1 = corrected_show
        .season_key(1)
        .episode_key(1)
        .external_metadata();
    let api = ShowMetadataApi::new_test(MockProvider::new([corrected], []), db);

    // The corrected show is not in the local db -> all New nodes.
    let show = api
        .search_show_by_id::<LocalContentId>(&corrected_meta.metadata_id)
        .await?;
    assert_matches!(show, MetadataLookup::New { .. });
    let fresh = api
        .fetch_show_tree(
            show,
            vec![
                TestItem {
                    season: 1,
                    episode: 1,
                },
                TestItem {
                    season: 1,
                    episode: 3,
                },
            ],
        )
        .await?;

    let mut tx = db.begin().await?;
    let written = reconcile_show_tree(
        db,
        &mut tx,
        &mut AssetTasks::new(reqwest::Client::new()),
        saved.content_id,
        fresh,
    )
    .await?;
    tx.commit().await?;

    // The show metadata row is reused (ids unchanged) and updated in place.
    assert_eq!(written.show_id, saved.content_id);
    assert_eq!(written.metadata_id, saved.metadata_id);
    let show_title: String =
        sqlx::query_scalar!("SELECT title FROM metadata WHERE id = ?", saved.metadata_id)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(show_title, corrected_meta.title);
    let show_count: i64 = sqlx::query_scalar!("SELECT COUNT(*) FROM shows")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(show_count, 1);

    // Show external ids recreated: the old show's id deleted, the corrected one inserted.
    let show_ext: Vec<String> = sqlx::query_scalar!(
        "SELECT external_id FROM external_ids WHERE metadata_id = ?",
        saved.metadata_id
    )
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(show_ext, vec![corrected_meta.metadata_id.clone()]);

    // Episode 1 metadata reused, updated, and its external id recreated.
    let ep1_title: String =
        sqlx::query_scalar!("SELECT title FROM metadata WHERE id = ?", s1e1.metadata_id)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(ep1_title, corrected_s1e1.title);
    let ep1_ext: Vec<String> = sqlx::query_scalar!(
        "SELECT external_id FROM external_ids WHERE metadata_id = ?",
        s1e1.metadata_id
    )
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(ep1_ext, vec![corrected_s1e1.metadata_id.clone()]);

    // The existing episode 2 (absent from the fresh tree) is kept untouched.
    let ep2_title: String =
        sqlx::query_scalar!("SELECT title FROM metadata WHERE id = ?", s1e2.metadata_id)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(ep2_title, s1e2.key.external_metadata().title);

    // The new s1e3 is inserted -> three episodes total.
    let episode_count: i64 = sqlx::query_scalar!("SELECT COUNT(*) FROM episodes")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(episode_count, 3);
    let new_episode_count: i64 =
        sqlx::query_scalar!("SELECT COUNT(*) FROM episodes WHERE number = 3")
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(new_episode_count, 1);

    // The history row (a FK onto episode 1's metadata) survived the in-place update.
    let history_count: i64 = sqlx::query_scalar!(
        "SELECT COUNT(*) FROM history WHERE metadata_id = ?",
        s1e1.metadata_id
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(history_count, 1);

    Ok(())
}
