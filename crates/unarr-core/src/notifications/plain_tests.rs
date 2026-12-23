//! Emby, Jellyfin and e-mail through the events of Sonarr and Radarr: what
//! reaches the server, in which words, and what a failure costs.

use std::sync::Arc;

use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use super::*;
use crate::decision::testing::{episode, series};
use crate::movies::decision::testing::movie;
use crate::movies::notifications::MovieNotifier;

fn now() -> DateTime<Utc> {
    "2026-12-23T09:00:00Z".parse().unwrap()
}

/// A request as the server saw it: the method and path, the query, the key,
/// the body.
type Seen = (String, String, String, Value);

#[derive(Clone)]
struct Jellyfin {
    /// What `/Items` answers.
    items: Value,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Jellyfin {
    /// A server that, like Jellyfin, has no route for messages.
    async fn start(items: Value) -> (Jellyfin, u16) {
        let jellyfin = Jellyfin {
            items,
            seen: Arc::default(),
        };
        let app = axum::Router::new().fallback(answer).with_state(jellyfin.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (jellyfin, port)
    }

    fn requests(&self) -> Vec<String> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|(path, ..)| path.clone())
            .collect()
    }

    /// The bodies of the library reports.
    fn reports(&self) -> Vec<Value> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(path, ..)| path == "POST /Library/Media/Updated")
            .map(|(.., body)| body["updates"][0].clone())
            .collect()
    }
}

async fn answer(
    State(jellyfin): State<Jellyfin>,
    method: Method,
    uri: Uri,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    body: String,
) -> (StatusCode, String) {
    let key = headers
        .get("authorization")
        .map(|v| v.to_str().unwrap().to_string())
        .unwrap_or_default();
    jellyfin.seen.lock().unwrap().push((
        format!("{method} {}", uri.path()),
        query.unwrap_or_default(),
        key.clone(),
        serde_json::from_str(&body).unwrap_or(Value::Null),
    ));
    if key != "MediaBrowser Token=\"key\"" {
        return (StatusCode::UNAUTHORIZED, String::new());
    }
    match uri.path() {
        "/Items" => (StatusCode::OK, jellyfin.items.to_string()),
        "/Library/Media/Updated" => (StatusCode::NO_CONTENT, String::new()),
        "/System/Configuration" => (StatusCode::OK, "{}".into()),
        _ => (StatusCode::NOT_FOUND, String::new()),
    }
}

fn provider(implementation: &str, settings: Value) -> Provider {
    let mut attributes = json!({});
    for flag in FLAGS.iter().chain(crate::movies::notifications::FLAGS) {
        attributes[*flag] = json!(true);
    }
    Provider {
        kind: ProviderKind::Notification,
        id: 1,
        name: implementation.into(),
        implementation: implementation.into(),
        config_contract: format!("{implementation}Settings"),
        settings,
        tags: Vec::new(),
        attributes,
    }
}

fn notifier(personality: crate::Personality, provider: Provider) -> Notifier {
    let db = Db::open_in_memory_for(personality).unwrap();
    db.call_blocking(move |conn| store::providers::insert_provider(conn, &provider))
        .unwrap();
    let identity = Identity {
        app_name: personality.app_name().into(),
        ..Identity::default()
    };
    Notifier::new(db, identity, now())
}

fn jellyfin_at(port: u16, notify: bool) -> Value {
    json!({
        "host": "127.0.0.1", "port": port, "apiKey": "key", "updateLibrary": true, "notify": notify,
        "mapFrom": "/tv", "mapTo": "/data/tv",
    })
}

fn the_pitt() -> Series {
    let mut s = series(1, "The Pitt", 1);
    s.path = "/tv/The Pitt".into();
    s.tvdb_id = 448176;
    s.year = 2025;
    s
}

async fn failures_of(n: &Notifier) -> i64 {
    n.db()
        .call(|conn| store::provider_status::provider_status(conn, KIND, 1))
        .await
        .unwrap()
        .escalation_level
}

#[tokio::test]
async fn jellyfin_is_told_the_folder_once_the_queue_is_processed() {
    let items = json!({"Items": [
        {"Name": "The Pitt", "Path": "/other/The Pitt (2025)", "ProviderIds": {"Tvdb": "448176"}},
    ]});
    let (jellyfin, port) = Jellyfin::start(items).await;
    let n = notifier(
        crate::Personality::Sonarr,
        provider("MediaBrowser", jellyfin_at(port, false)),
    );
    let s = the_pitt();

    n.on_rename(&s, &[], now()).await;
    n.on_rename(&s, &[], now()).await;
    assert!(jellyfin.requests().is_empty());
    n.process_queue(now()).await;

    assert_eq!(
        jellyfin.requests(),
        [
            "GET /Items",
            "POST /Library/Media/Updated",
            "POST /Library/Media/Updated"
        ]
    );
    let query = jellyfin.seen.lock().unwrap()[0].1.clone();
    assert_eq!(
        query,
        "recursive=true&includeItemTypes=Series&fields=Path%2CProviderIds&years=2025"
    );
    assert_eq!(
        jellyfin.reports(),
        [
            json!({"path": "/other/The Pitt (2025)", "updateType": "Modified"}),
            json!({"path": "/data/tv/The Pitt", "updateType": "Modified"}),
        ]
    );

    // Nothing waits any more.
    n.process_queue(now()).await;
    assert_eq!(jellyfin.requests().len(), 3);

    // Two kinds of change: the server decides.
    n.on_series_add(&s, now()).await;
    n.on_series_delete(std::slice::from_ref(&s), true, now()).await;
    n.process_queue(now()).await;
    assert!(jellyfin.reports()[2..]
        .iter()
        .all(|r| r.get("updateType").is_none()));
    assert_eq!(failures_of(&n).await, 0);
}

/// Jellyfin answers a message with a 404: that is a failure of the
/// connection, and the library is updated all the same.
#[tokio::test]
async fn a_message_jellyfin_refuses_does_not_cost_the_update() {
    let (jellyfin, port) = Jellyfin::start(json!({"Items": []})).await;
    let n = notifier(
        crate::Personality::Sonarr,
        provider("MediaBrowser", jellyfin_at(port, true)),
    );
    n.on_series_add(&the_pitt(), now()).await;
    assert_eq!(jellyfin.requests(), ["POST /Notifications/Admin"]);
    let message = jellyfin.seen.lock().unwrap()[0].3.clone();
    assert_eq!(message["name"], "Sonarr - Series Added");
    assert_eq!(message["description"], "The Pitt");
    assert_eq!(failures_of(&n).await, 1);
    n.process_queue(now()).await;
    assert_eq!(
        jellyfin.reports(),
        [json!({"path": "/data/tv/The Pitt", "updateType": "Created"})]
    );
}

#[tokio::test]
async fn the_test_says_what_is_wrong() {
    let (_jellyfin, port) = Jellyfin::start(json!({"Items": []})).await;
    let test = |settings: Value| async move {
        let n = notifier(
            crate::Personality::Sonarr,
            provider("MediaBrowser", settings.clone()),
        );
        let def = NotificationDefinition::from_provider(&provider("MediaBrowser", settings));
        match n.test(&def, now()).await {
            TestOutcome::Failures(f) => f
                .into_iter()
                .map(|f| (f.property_name, f.error_message))
                .collect::<Vec<_>>(),
            TestOutcome::Error(e) => panic!("{e}"),
        }
    };
    assert!(test(jellyfin_at(port, false)).await.is_empty());
    assert_eq!(test(jellyfin_at(port, true)).await[0].0, "Notify");
    let mut wrong = jellyfin_at(port, false);
    wrong["apiKey"] = json!("another");
    assert_eq!(
        test(wrong).await,
        [("ApiKey".to_string(), "API Key is invalid".to_string())]
    );
    assert_eq!(
        test(jellyfin_at(1, false)).await,
        [(
            "Host".to_string(),
            "Unable to send test message: Connection refused (127.0.0.1:1)".to_string()
        )]
    );
}

#[tokio::test]
async fn a_deleted_movie_is_reported_when_its_files_went() {
    let items = json!({"Items": [
        {"Name": "Candyman", "Path": "/data/movies/Candyman (1992)", "ProviderIds": {"Tmdb": "9529"}},
    ]});
    let (jellyfin, port) = Jellyfin::start(items).await;
    let mut settings = jellyfin_at(port, false);
    settings["mapFrom"] = json!("/movies");
    settings["mapTo"] = json!("/data/movies");
    let n = MovieNotifier::new(Arc::new(notifier(
        crate::Personality::Radarr,
        provider("MediaBrowser", settings),
    )));
    let mut m = movie(1, "Candyman", 1992);
    m.metadata.tmdb_id = 9529;
    m.path = "/movies/Candyman (1992)".into();
    let sizes = HashMap::new();

    n.on_movies_deleted(std::slice::from_ref(&m), &sizes, false, now())
        .await;
    n.process_queue(now()).await;
    assert!(jellyfin.requests().is_empty());

    n.on_movies_deleted(std::slice::from_ref(&m), &sizes, true, now())
        .await;
    n.process_queue(now()).await;
    // The server's path and the mapped one are the same folder: one report.
    assert_eq!(
        jellyfin.reports(),
        [json!({"path": "/data/movies/Candyman (1992)", "updateType": "Deleted"})]
    );
}

#[tokio::test]
async fn an_email_tells_the_event() {
    let (port, server) = email::tests::server("220 hi\r\n", "250 ok\r\n").await;
    let settings = json!({
        "server": "127.0.0.1", "port": port, "useEncryption": 2,
        "from": "a@example.org", "to": ["b@example.org"],
    });
    let n = notifier(crate::Personality::Prowlarr, provider("Email", settings));
    let check = HealthCheck {
        source: "IndexerStatusCheck",
        kind: HealthType::Warning,
        message: "Indexers unavailable due to failures: One".into(),
        wiki_url: String::new(),
    };
    n.on_health_restored(&check, now()).await;
    let heard = server.await.unwrap();
    assert!(
        heard.contains("Subject: Prowlarr - Health Check Restored\n"),
        "{heard}"
    );
    assert!(
        heard.contains("The following issue is now resolved: Indexers unavailable due to failures:"),
        "{heard}"
    );
    assert_eq!(failures_of(&n).await, 0);

    // The mail server is gone: the connection's failure is recorded.
    n.on_health_issue(&check, now()).await;
    assert_eq!(failures_of(&n).await, 1);
}

#[test]
fn the_messages_are_the_originals() {
    let mut s = the_pitt();
    let mut first = episode(1, 1, 1, 1);
    first.title = Some("7:00 A.M.".into());
    let mut second = episode(2, 1, 1, 2);
    second.title = Some("8:00 A.M.".into());
    let episodes = [first, second];
    let mut q = QualityModel {
        quality_id: 7,
        version: 1,
        ..QualityModel::default()
    };
    assert_eq!(
        plain::episodes(&s, &episodes, &q),
        "The Pitt - 1x01x02 - 7:00 A.M. + 8:00 A.M. [Bluray-1080p]"
    );
    q.version = 2;
    assert_eq!(
        plain::full_season(&s, 1, &q),
        "The Pitt - Season 1 [Bluray-1080p Proper]"
    );
    s.series_type = SeriesType::Anime;
    assert_eq!(
        plain::full_season(&s, 1, &q),
        "The Pitt - Season 1 [Bluray-1080p v2]"
    );
}
