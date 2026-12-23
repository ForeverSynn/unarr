//! Plex's two lists against a server of this test's own.

use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;
use crate::db::Db;
use crate::model::ProviderKind;
use crate::notifications::Identity;

/// A server that answers each request with what `answer` makes of its
/// request line, and keeps the heads.
async fn server(
    answer: impl Fn(&str) -> (&'static str, String) + Send + 'static,
) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let heads = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut head = Vec::new();
            let mut chunk = [0u8; 4096];
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                match socket.read(&mut chunk).await {
                    Ok(n) if n > 0 => head.extend_from_slice(&chunk[..n]),
                    _ => break,
                }
            }
            let head = String::from_utf8_lossy(&head).to_string();
            let (status, body) = answer(head.lines().next().unwrap_or(""));
            heads.lock().unwrap().push(head);
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(reply.as_bytes()).await;
        }
    });
    (url, seen)
}

/// A notifier that has pinged plex.tv for `token` today already, so that
/// the tests count the list's own requests.
fn notifier(upstreams: &Upstreams) -> Notifier {
    let identity = Identity {
        app_name: "Sonarr".into(),
        app_version: "4.0.0.1".into(),
        ..Identity::default()
    };
    let db = Db::open_in_memory().unwrap();
    let notifier = Notifier::new(db, identity, chrono::Utc::now());
    notifier.set_upstreams(upstreams.clone());
    assert!(notifier.plex_tv_ping_due("a-token"));
    notifier
}

async fn watchlist_from(url: &str, media: Media, extent: Extent) -> Result<Vec<Found>, Failure> {
    let upstreams = Upstreams::mock(url);
    fetch_items(
        crate::http::shared(),
        &upstreams,
        &notifier(&upstreams),
        WATCHLIST,
        &json!({"accessToken": "a-token"}),
        media,
        extent,
    )
    .await
}

async fn feed_from(url: &str, media: Media) -> Result<Vec<Found>, Failure> {
    let upstreams = Upstreams::real();
    fetch_items(
        crate::http::shared(),
        &upstreams,
        &notifier(&upstreams),
        RSS,
        &json!({"url": url}),
        media,
        Extent::All,
    )
    .await
}

fn page(items: impl Iterator<Item = usize>) -> String {
    let items: Vec<Value> = items
        .map(|n| json!({"title": format!("Show {n}"), "Guid": [{"id": format!("tvdb://{}", n + 1)}]}))
        .collect();
    json!({"MediaContainer": {"Metadata": items}}).to_string()
}

#[test]
fn a_watchlist_is_read_by_the_ids_plex_gives() {
    let found = parse_watchlist(
        br#"{"MediaContainer": {"Metadata": [
            {"title": "All ids", "year": 2025, "guid": "plex://show/1", "Guid": [
                {"id": "imdb://tt0000001"}, {"id": "tmdb://12"}, {"id": "tvdb://34"}, {"id": "tvdb://56"}]},
            {"title": "No ids"},
            {"title": "Not a number", "Guid": [{"id": "tvdb://x"}, {"id": "imdb://"}]}
        ]}}"#,
    )
    .unwrap();
    assert_eq!(
        found,
        [
            Found {
                title: "All ids".into(),
                year: 2025,
                tvdb_id: 34,
                tmdb_id: 12,
                imdb_id: Some("tt0000001".into()),
            },
            Found {
                title: "No ids".into(),
                ..Found::default()
            },
            Found {
                title: "Not a number".into(),
                ..Found::default()
            },
        ]
    );
    // An empty watchlist has no `Metadata`.
    assert_eq!(parse_watchlist(br#"{"MediaContainer": {"size": 0}}"#), Ok(vec![]));
    assert!(parse_watchlist(b"<html>").is_err());
    assert!(parse_watchlist(b"{}").is_err());
}

const FEED: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:media="http://search.yahoo.com/mrss/"><channel><title>Watchlist</title>
<item><title>A &amp; B</title><media:category>movie</media:category><category>show</category><guid isPermaLink="false">tvdb://10</guid></item>
<item><title>A film</title><category>movie</category><guid>tmdb://20</guid></item>
<item><title>By IMDb</title><category>show</category><guid>imdb://tt12345678</guid></item>
<item><title>Film by IMDb</title><category>movie</category><guid>imdb://tt1234567</guid></item>
<item><title>Bare</title><category>show</category><guid>30</guid></item>
<item><title>No id</title><category>show</category><guid>https://example.invalid/1</guid></item>
<item><title>A film by TVDB</title><category>movie</category><guid>tvdb://40</guid></item>
<item><category>show</category><guid>tmdb://50</guid></item>
</channel></rss>"#;

#[test]
fn a_feed_gives_each_original_its_own_kind() {
    let seen = |media| {
        parse_feed(FEED, media)
            .unwrap()
            .into_iter()
            .map(|f| (f.title, f.tvdb_id, f.tmdb_id, f.imdb_id))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        seen(Media::Show),
        [
            ("A & B".to_string(), 10, 0, None),
            ("By IMDb".to_string(), 0, 0, Some("tt12345678".to_string())),
            ("Bare".to_string(), 30, 30, None),
            ("Unknown".to_string(), 0, 50, None),
        ]
    );
    assert_eq!(
        seen(Media::Movie),
        [
            ("A film".to_string(), 0, 20, None),
            ("Film by IMDb".to_string(), 0, 0, Some("tt1234567".to_string())),
        ]
    );
    assert_eq!(parse_feed("<rss/>", Media::Show), Ok(vec![]));
    assert!(parse_feed("not a feed", Media::Show).is_err());
}

#[test]
fn an_imdb_id_is_found_as_the_originals_pattern_finds_it() {
    assert_eq!(imdb_id("tt1234567").as_deref(), Some("tt1234567"));
    assert_eq!(imdb_id("ttt123456789").as_deref(), Some("tt12345678"));
    assert_eq!(imdb_id("title/TT1234567/").as_deref(), Some("TT1234567"));
    assert_eq!(imdb_id("tt123456"), None);
    assert_eq!(imdb_id("\u{e9}\u{e9}tt123\u{e9}\u{e9}\u{e9}"), None);
}

#[test]
fn a_list_needs_its_sign_in_or_its_address() {
    let failure = |implementation: &str, settings: Value| {
        validate(implementation, &settings)
            .into_iter()
            .map(|f| (f.property_name, f.error_message))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        failure(WATCHLIST, json!({"accessToken": " "})),
        [("SignIn".to_string(), "Must authenticate with Plex".to_string())]
    );
    assert_eq!(
        failure(RSS, json!({})),
        [("Url".to_string(), "'Url' must not be empty.".to_string())]
    );
    assert!(failure(WATCHLIST, json!({"accessToken": "a"})).is_empty());
    assert!(failure(RSS, json!({"url": "https://rss.plex.tv/a"})).is_empty());
}

#[tokio::test]
async fn a_watchlist_is_asked_for_a_page_at_a_time() {
    let (url, seen) = server(|line| {
        let start = if line.contains("X-Plex-Container-Start=100") {
            100
        } else {
            0
        };
        ("200 OK", page(start..if start == 0 { 100 } else { 103 }))
    })
    .await;
    let found = watchlist_from(&url, Media::Show, Extent::All).await.unwrap();
    assert_eq!(found.len(), 103);
    assert_eq!(found[102].tvdb_id, 103);
    let heads = std::mem::take(&mut *seen.lock().unwrap());
    assert_eq!(heads.len(), 2);
    let line = heads[0].lines().next().unwrap();
    assert!(
        line.starts_with("GET /discover.provider.plex.tv/library/sections/watchlist/all?clientID="),
        "{line}"
    );
    for part in [
        "&context%5Bdevice%5D%5Bproduct%5D=Sonarr&",
        "&context%5Bdevice%5D%5Bversion%5D=4.0.0.1&",
        "&includeGuids=1&sort=watchlistedAt%3Adesc&type=2&",
        "&X-Plex-Container-Size=100&X-Plex-Container-Start=0&X-Plex-Token=a-token ",
    ] {
        assert!(line.contains(part), "{part} in {line}");
    }
    assert!(heads[0].to_ascii_lowercase().contains("accept: application/json"));

    // The test of a list reads its first page alone.
    let first = watchlist_from(&url, Media::Movie, Extent::First).await.unwrap();
    assert_eq!(first.len(), 100);
    let heads = seen.lock().unwrap();
    assert_eq!(heads.len(), 1);
    assert!(heads[0].contains("&type=1&"));
}

#[tokio::test]
async fn a_watchlist_stops_at_ten_pages() {
    let (url, seen) = server(|_| ("200 OK", page(0..100))).await;
    let found = watchlist_from(&url, Media::Show, Extent::All).await.unwrap();
    assert_eq!(found.len(), 1000);
    assert_eq!(seen.lock().unwrap().len(), 10);
}

#[tokio::test]
async fn a_refusal_is_a_failure_that_names_no_secret() {
    let (url, _) = server(|_| ("401 Unauthorized", String::new())).await;
    let refused = watchlist_from(&url, Media::Show, Extent::All).await.unwrap_err();
    assert!(
        refused.message.starts_with(
            "HTTP request failed: [401:Unauthorized] [GET] at [https://discover.provider.plex.tv/"
        ),
        "{}",
        refused.message
    );
    assert!(!refused.message.contains("a-token"), "{}", refused.message);
    assert!(!refused.connection);

    let refused = feed_from(&format!("{url}/a-secret-feed"), Media::Show)
        .await
        .unwrap_err();
    assert_eq!(
        refused.message,
        "HTTP request failed: [401:Unauthorized] [GET] at [http://127.0.0.1/(removed)]"
    );
}

#[tokio::test]
async fn too_many_requests_say_how_long_to_wait() {
    let (url, _) = server(|_| ("429 Too Many Requests\r\nRetry-After: 90", String::new())).await;
    let refused = feed_from(&url, Media::Show).await.unwrap_err();
    assert_eq!(refused.minimum_back_off, Duration::seconds(90));
    let (url, _) = server(|_| ("429 Too Many Requests", String::new())).await;
    let refused = feed_from(&url, Media::Show).await.unwrap_err();
    assert_eq!(refused.minimum_back_off, Duration::hours(1));
}

#[tokio::test]
async fn a_feed_is_read_from_the_address_given() {
    let (url, seen) = server(|_| ("200 OK", FEED.into())).await;
    let found = feed_from(&format!(" {url}/feed "), Media::Movie).await.unwrap();
    assert_eq!(found.len(), 2);
    let head = seen.lock().unwrap()[0].to_ascii_lowercase();
    assert!(head.starts_with("get /feed "), "{head}");
    assert!(head.contains("accept: application/rss+xml, "), "{head}");
}

#[tokio::test]
async fn the_sign_in_hands_the_list_its_token() {
    let (url, _) = server(|line| {
        let token = if line.contains("/pins/7?") {
            json!("new-token")
        } else {
            Value::Null
        };
        ("200 OK", json!({"id": 7, "authToken": token}).to_string())
    })
    .await;
    let notifier = notifier(&Upstreams::mock(&url));
    let list = |implementation: &str| Provider {
        kind: ProviderKind::ImportList,
        id: 0,
        name: implementation.into(),
        implementation: implementation.into(),
        config_contract: String::new(),
        settings: json!({}),
        tags: Vec::new(),
        attributes: json!({}),
    };
    let pin = |id: &str| vec![("pinId".to_string(), id.to_string())];
    // The router lower-cases the name.
    let answer = action(&notifier, &list(WATCHLIST), "getoauthtoken", &pin("7")).await;
    assert_eq!(answer.unwrap(), json!({"accessToken": "new-token"}));
    let answer = action(&notifier, &list(WATCHLIST), "getOAuthToken", &pin("8")).await;
    assert_eq!(answer.unwrap(), json!({}));
    let answer = action(&notifier, &list(WATCHLIST), "startoauth", &[])
        .await
        .unwrap();
    assert!(answer["url"]
        .as_str()
        .unwrap()
        .starts_with("https://plex.tv/api/v2/pins?"));
    assert!(action(&notifier, &list(WATCHLIST), "continueoauth", &[])
        .await
        .is_err());
    // The connection's server list is not this list's, and a feed has none.
    let none = action(&notifier, &list(WATCHLIST), "servers", &[]).await.unwrap();
    assert_eq!(none, json!({}));
    assert_eq!(
        action(&notifier, &list(RSS), "startoauth", &[]).await.unwrap(),
        json!({})
    );
}
