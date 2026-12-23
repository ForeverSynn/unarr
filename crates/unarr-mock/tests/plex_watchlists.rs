//! `ImportListSync` over Plex's two lists (`PlexImport` and
//! `PlexRssImport`), as Sonarr and as Radarr drive it. A server of this
//! test's own stands in for plex.tv and for the feed's host; the metadata
//! is the mock's.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{header, StatusCode, Uri};
use chrono::{DateTime, TimeZone, Utc};
use serde_json::{json, Value};
use unarr_core::commands::{CommandBody, CommandPriority, CommandStatus, CommandTrigger, Runtime};
use unarr_core::db::Db;
use unarr_core::downloadclients::{DownloadClientService, RADARR, SONARR};
use unarr_core::downloads::Downloads;
use unarr_core::indexers::{IndexerClient, IndexerService};
use unarr_core::metadata::Upstreams;
use unarr_core::model::ProviderKind;
use unarr_core::movies::commands::MovieSide;
use unarr_core::movies::downloads::MovieDownloads;
use unarr_core::movies::search::MovieSearchService;
use unarr_core::store;
use unarr_core::Personality;
use unarr_mock::fixtures_dir;

const LIST: i64 = 1;

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, 9, 19, 40, 0).unwrap()
}

/// What plex.tv has: a show and a film each original's library lacks, and
/// one it has.
fn plex_answer(path: &str, query: &str) -> Option<String> {
    if path == "/friend" {
        return Some(
            r#"<rss version="2.0"><channel>
<item><title>Chernobyl</title><category>show</category><guid>tvdb://360893</guid></item>
<item><title>Interstellar</title><category>movie</category><guid>tmdb://157336</guid></item>
</channel></rss>"#
                .into(),
        );
    }
    if path != "/discover.provider.plex.tv/library/sections/watchlist/all" {
        return None;
    }
    let items = if query.contains("&type=2&") {
        json!([
            {"title": "The Pitt", "year": 2025, "Guid": [{"id": "tvdb://448176"}]},
            {"title": "Chernobyl", "year": 2019, "Guid": [{"id": "imdb://tt7366338"}, {"id": "tvdb://360893"}]},
        ])
    } else {
        json!([
            {"title": "Interstellar", "year": 2014, "Guid": [{"id": "tmdb://157336"}]},
            {"title": "Dune", "year": 2021, "Guid": [{"id": "imdb://tt1160419"}]},
        ])
    };
    Some(json!({"MediaContainer": {"Metadata": items}}).to_string())
}

/// The stand-in; the requests it got for plex.tv's watchlist and the feed.
async fn upstream() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let asked = seen.clone();
    let app = axum::Router::new().fallback(move |uri: Uri| {
        let asked = asked.clone();
        async move {
            let query = uri.query().unwrap_or("");
            if let Some(body) = plex_answer(uri.path(), query) {
                asked.lock().unwrap().push(uri.to_string());
                return (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, "text/plain")],
                    body.into_bytes(),
                );
            }
            match unarr_mock::metadata::handle(&fixtures_dir(), uri.path(), query) {
                Some(r) => (r.status, [(header::CONTENT_TYPE, r.content_type)], r.body),
                None => (
                    StatusCode::NOT_FOUND,
                    [(header::CONTENT_TYPE, "text/plain")],
                    Vec::new(),
                ),
            }
        }
    });
    tokio::spawn(async move { axum::serve(listener, app).await });
    (url, seen)
}

/// The fixture's one list made `implementation`, due now.
async fn set_list(db: &Db, implementation: &'static str, settings: Value) {
    db.call(move |conn| {
        let mut list = store::providers::get_provider(conn, ProviderKind::ImportList, LIST)?.unwrap();
        list.implementation = implementation.into();
        list.config_contract = if implementation == "PlexImport" {
            "PlexListSettings".into()
        } else {
            "PlexRssImportSettings".into()
        };
        list.settings = settings;
        list.attributes["enabled"] = json!(true);
        list.attributes["enableAuto"] = json!(true);
        list.attributes["enableAutomaticAdd"] = json!(true);
        store::providers::update_provider(conn, &list)?;
        conn.execute("DELETE FROM import_list_status", [])?;
        store::config::set_config(conn, "listsynclevel", "disabled")?;
        Ok(())
    })
    .await
    .unwrap();
}

async fn sync(runtime: &Runtime) {
    let model = runtime
        .queue()
        .push(
            CommandBody::ImportListSync { definition_id: None },
            CommandPriority::Normal,
            CommandTrigger::Manual,
            runtime.now(),
        )
        .await
        .unwrap();
    while let Some(started) = runtime.queue().try_start(runtime.now()) {
        tokio::time::timeout(Duration::from_secs(30), runtime.execute(started))
            .await
            .expect("a command finishes within 30 s");
    }
    let done = runtime.queue().get(model.id).await.unwrap().unwrap();
    assert_eq!(done.status, CommandStatus::Completed, "{:?}", done.exception);
}

fn covers(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("unarr_plex_lists_{name}_{}", std::process::id()))
}

async fn last_sync(db: &Db) -> Option<DateTime<Utc>> {
    db.call(|conn| store::import_lists::sync_status(conn, LIST))
        .await
        .unwrap()
        .last_info_sync
}

/// The two lists' settings, the feed's at `url`.
fn lists(url: &str) -> [(&'static str, Value); 2] {
    [
        ("PlexImport", json!({"accessToken": "a-made-up-token"})),
        ("PlexRssImport", json!({"url": format!("{url}/friend")})),
    ]
}

#[tokio::test]
async fn sonarr_adds_the_shows_of_a_watchlist_and_of_a_friends_feed() {
    let (url, seen) = upstream().await;
    for (implementation, settings) in lists(&url) {
        let db = Db::open_in_memory().unwrap();
        unarr_import::sonarr::import(&fixtures_dir().join("sonarr/sonarr.db"), &db).unwrap();
        set_list(&db, implementation, settings).await;
        let http = unarr_core::http::build(Duration::from_secs(10));
        let downloads = Arc::new(Downloads::new(
            db.clone(),
            DownloadClientService::with_client(db.clone(), http, SONARR),
        ));
        let runtime = Runtime::new(db.clone(), downloads, Arc::new(now), Default::default())
            .await
            .unwrap();
        runtime.set_upstreams(Upstreams::mock(&url));
        runtime.set_media_cover_dir(covers(implementation));
        let titles = || async {
            db.call(|conn| {
                let mut ids: Vec<i64> = store::series::list(conn)?.iter().map(|s| s.tvdb_id).collect();
                ids.sort_unstable();
                Ok(ids)
            })
            .await
            .unwrap()
        };
        let mut before = titles().await;
        sync(&runtime).await;

        // Chernobyl alone: The Pitt is there, the film is not a show.
        before.push(360893);
        before.sort_unstable();
        assert_eq!(titles().await, before, "{implementation}");
        assert_eq!(last_sync(&db).await, Some(now()), "{implementation}");
        assert_eq!(seen.lock().unwrap().len(), 1, "{implementation}");
        // Not due again for six hours.
        sync(&runtime).await;
        assert_eq!(std::mem::take(&mut *seen.lock().unwrap()).len(), 1);
        let _ = std::fs::remove_dir_all(covers(implementation));
    }
}

#[tokio::test]
async fn radarr_adds_the_films_of_a_watchlist_and_of_a_friends_feed() {
    let (url, seen) = upstream().await;
    for (implementation, settings) in lists(&url) {
        let db = Db::open_in_memory_for(Personality::Radarr).unwrap();
        unarr_import::radarr::import(&fixtures_dir().join("radarr/radarr.db"), &db).unwrap();
        set_list(&db, implementation, settings).await;
        let http = unarr_core::http::build(Duration::from_secs(10));
        let indexers: &'static IndexerClient = Box::leak(Box::new(IndexerClient::for_personality(
            http.clone(),
            Personality::Radarr,
        )));
        let downloads = Arc::new(MovieDownloads::new(
            db.clone(),
            DownloadClientService::with_client(db.clone(), http, RADARR),
        ));
        let service = IndexerService::with_client(db.clone(), indexers);
        let side = MovieSide {
            downloads: downloads.clone(),
            search: MovieSearchService::new(db.clone(), service.clone()).with_queue(downloads.queue_source()),
            indexers: service,
            http: None,
            notification_http: None,
        };
        let runtime = Runtime::new_radarr(db.clone(), side, Arc::new(now), Default::default())
            .await
            .unwrap();
        runtime.set_upstreams(Upstreams::mock(&url));
        runtime.set_media_cover_dir(covers(&format!("radarr_{implementation}")));
        let ids = || async {
            db.call(|conn| {
                let mut ids: Vec<i64> = unarr_core::movies::store::all_movie_tmdb_ids(conn)?
                    .into_iter()
                    .collect();
                ids.sort_unstable();
                Ok(ids)
            })
            .await
            .unwrap()
        };
        let mut before = ids().await;
        sync(&runtime).await;

        before.push(157336);
        // Dune, by its IMDb id, is on the watchlist and not in the feed.
        if implementation == "PlexImport" {
            before.push(438631);
        }
        before.sort_unstable();
        assert_eq!(ids().await, before, "{implementation}");
        assert_eq!(last_sync(&db).await, Some(now()), "{implementation}");
        assert_eq!(std::mem::take(&mut *seen.lock().unwrap()).len(), 1);
        let _ = std::fs::remove_dir_all(covers(&format!("radarr_{implementation}")));
    }
}
