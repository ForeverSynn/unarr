//! Plex's watchlists, after the originals' `PlexImport` (the user's own,
//! asked of plex.tv with the token of the sign-in) and `PlexRssImport` (a
//! watchlist's RSS feed, which is how a friend's is read).
//!
//! Both originals have both, and differ only in what they keep: Sonarr the
//! shows, Radarr the movies ([`Media`]). The sign-in, the daily ping and
//! the client's identity are the Plex connection's (`notifications::plex`).

use chrono::Duration;
use roxmltree::{Document, Node, ParsingOptions};
use serde_json::{json, Value};

use super::simkl::Failure;
use crate::metadata::Upstreams;
use crate::model::Provider;
use crate::notifications::{plex, Notifier};
use crate::validation::ValidationFailure;

/// The signed-in user's own watchlist.
pub const WATCHLIST: &str = "PlexImport";
/// A watchlist's RSS feed.
pub const RSS: &str = "PlexRssImport";

/// `MinRefreshInterval` of both lists.
pub const MIN_REFRESH_INTERVAL: Duration = Duration::hours(6);

const WATCHLIST_URL: &str = "https://discover.provider.plex.tv/library/sections/watchlist/all";
/// `PlexImport.PageSize`.
const PAGE_SIZE: usize = 100;
/// `PlexListRequestGenerator.MaxPages`.
const MAX_PAGES: usize = 10;
/// `PlexImport.RateLimit`: the wait between two pages.
const PAGE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(if cfg!(test) { 0 } else { 5 });

/// `HttpAccept.Rss`.
const ACCEPT_RSS: &str = "application/rss+xml, text/rss+xml, application/xml, text/xml";

/// Whether `implementation` is one of the two.
pub fn is_plex(implementation: &str) -> bool {
    implementation == WATCHLIST || implementation == RSS
}

/// What an original keeps of a watchlist, which mixes both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Media {
    Movie,
    Show,
}

impl Media {
    /// `PlexMediaType`.
    fn number(self) -> &'static str {
        match self {
            Media::Movie => "1",
            Media::Show => "2",
        }
    }

    /// The feed's `category`.
    fn category(self) -> &'static str {
        match self {
            Media::Movie => "movie",
            Media::Show => "show",
        }
    }
}

/// What a watchlist names, with the ids Plex knows it by.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Found {
    pub title: String,
    pub year: i64,
    pub tvdb_id: i64,
    pub tmdb_id: i64,
    pub imdb_id: Option<String>,
}

impl Found {
    /// `HttpImportListBase.IsValidItem`.
    fn valid(&self) -> bool {
        !self.title.trim().is_empty() || self.imdb_id.is_some() || self.tmdb_id != 0
    }
}

/// `PlexListSettingsValidator` and `PlexRssImportSettingsValidator`.
pub fn validate(implementation: &str, settings: &Value) -> Vec<ValidationFailure> {
    let (key, failure): (_, fn(Value) -> ValidationFailure) = if implementation == WATCHLIST {
        ("accessToken", |v| {
            ValidationFailure::setting("SignIn", "Must authenticate with Plex", v)
        })
    } else {
        ("url", |v| ValidationFailure::setting_not_empty("Url", v))
    };
    let value = settings[key].as_str().unwrap_or("");
    if value.trim().is_empty() {
        vec![failure(json!(value))]
    } else {
        Vec::new()
    }
}

/// `PlexImport.RequestAction`: the Plex connection's sign-in, whose token
/// this list calls `accessToken`. The names are matched in any case, as the
/// other lists' are. The feed has no actions.
pub async fn action(
    notifier: &Notifier,
    provider: &Provider,
    name: &str,
    query: &[(String, String)],
) -> Result<Value, plex::ActionError> {
    let name = ["startOAuth", "continueOAuth", "getOAuthToken"]
        .into_iter()
        .find(|n| n.eq_ignore_ascii_case(name));
    let Some(name) = name.filter(|_| provider.implementation == WATCHLIST) else {
        return Ok(json!({}));
    };
    let answer = plex::action(notifier, &plex::Settings::from_value(&json!({})), name, query).await?;
    if name != "getOAuthToken" {
        return Ok(answer);
    }
    Ok(match answer["authToken"].as_str() {
        Some(token) => json!({"accessToken": token}),
        None => json!({}),
    })
}

/// How much of a list to read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Extent {
    /// `TestConnection`: the first page.
    First,
    All,
}

/// The list's items of `media`, whichever of the two it is.
pub async fn fetch_items(
    client: &reqwest::Client,
    upstreams: &Upstreams,
    notifier: &Notifier,
    implementation: &str,
    settings: &Value,
    media: Media,
    extent: Extent,
) -> Result<Vec<Found>, Failure> {
    let mut found = if implementation == WATCHLIST {
        let token = settings["accessToken"].as_str().unwrap_or("");
        watchlist(client, upstreams, notifier, token, media, extent).await?
    } else {
        feed(client, settings["url"].as_str().unwrap_or("").trim(), media).await?
    };
    found.retain(Found::valid);
    Ok(found)
}

fn failure(message: String) -> Failure {
    Failure {
        message,
        minimum_back_off: Duration::zero(),
        connection: false,
    }
}

/// `PlexListRequestGenerator`: a page at a time until one is not full.
async fn watchlist(
    client: &reqwest::Client,
    upstreams: &Upstreams,
    notifier: &Notifier,
    token: &str,
    media: Media,
    extent: Extent,
) -> Result<Vec<Found>, Failure> {
    plex::ping_plex_tv(notifier, token).await;
    let mut found = Vec::new();
    for page in 0..if extent == Extent::First { 1 } else { MAX_PAGES } {
        if page > 0 {
            tokio::time::sleep(PAGE_INTERVAL).await;
        }
        let query = plex::watchlist_query(notifier, token, media.number(), PAGE_SIZE, page * PAGE_SIZE).await;
        let url = format!("{WATCHLIST_URL}?{query}");
        let body = get(client, &upstreams.url(&url), "application/json", &url).await?;
        let items = parse_watchlist(&body).map_err(failure)?;
        let full = items.len() >= PAGE_SIZE;
        found.extend(items);
        if !full {
            break;
        }
    }
    Ok(found)
}

/// `PlexRssImport`: the feed at the address the user gave.
async fn feed(client: &reqwest::Client, url: &str, media: Media) -> Result<Vec<Found>, Failure> {
    let body = get(client, url, ACCEPT_RSS, &nameless(url)).await?;
    parse_feed(&String::from_utf8_lossy(&body), media).map_err(failure)
}

/// The feed's address for a log or an answer. Who has it can read the
/// watchlist, so only the host is told.
fn nameless(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(u) => format!("{}://{}/(removed)", u.scheme(), u.host_str().unwrap_or("")),
        Err(_) => "(not an address)".into(),
    }
}

/// `FetchImportListResponse`; `shown` stands for the address in errors.
async fn get(
    client: &reqwest::Client,
    url: &str,
    accept: &'static str,
    shown: &str,
) -> Result<Vec<u8>, Failure> {
    let response = client
        .get(url)
        .header(reqwest::header::ACCEPT, accept)
        .send()
        .await
        .map_err(|e| Failure {
            connection: e.is_connect(),
            ..failure(crate::downloadclients::transport_message(&e))
        })?;
    let status = response.status();
    if !status.is_success() {
        // `TooManyRequestsException`: an hour unless the answer says.
        let minimum_back_off = if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<u32>().ok())
                .filter(|s| *s > 0)
                .map_or(Duration::hours(1), |s| Duration::seconds(i64::from(s)))
        } else {
            Duration::zero()
        };
        return Err(Failure {
            minimum_back_off,
            ..failure(crate::downloadclients::http_error_message(status, "GET", shown))
        });
    }
    crate::http::read_body(response, crate::http::MAX_RESPONSE_BYTES)
        .await
        .map_err(|e| failure(e.to_string()))
}

/// `int.TryParse`: 0 when it is not a 32-bit number.
fn number(text: &str) -> i64 {
    text.trim().parse::<i32>().map_or(0, i64::from)
}

/// `PlexParser.ParseResponse`.
pub fn parse_watchlist(body: &[u8]) -> Result<Vec<Found>, String> {
    let json: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
    let container = &json["MediaContainer"];
    if !container.is_object() {
        return Err("plex.tv's answer is not a watchlist".into());
    }
    let items = container["Metadata"].as_array().into_iter().flatten();
    Ok(items
        .map(|item| {
            // `FindGuid`: the first of its scheme.
            let guid = |scheme: &str| {
                item["Guid"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|g| g["id"].as_str())
                    .find_map(|id| id.strip_prefix(scheme))
            };
            Found {
                title: item["title"].as_str().unwrap_or("").to_string(),
                year: item["year"].as_i64().unwrap_or(0),
                tvdb_id: guid("tvdb://").map_or(0, number),
                tmdb_id: guid("tmdb://").map_or(0, number),
                imdb_id: guid("imdb://")
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_string),
            }
        })
        .collect())
}

/// `PlexRssImportParser` over `RssImportBaseParser`: the channel's items of
/// the category, each with an id.
pub fn parse_feed(xml: &str, media: Media) -> Result<Vec<Found>, String> {
    let xml = crate::indexers::rss::clean_xml(xml);
    let options = ParsingOptions {
        allow_dtd: true,
        ..ParsingOptions::default()
    };
    let doc = Document::parse_with_options(&xml, options).map_err(|e| e.to_string())?;
    let Some(channel) = child(doc.root_element(), "channel") else {
        return Ok(Vec::new());
    };
    let mut found = Vec::new();
    for item in channel.children().filter(|n| named(n, "item")) {
        if child(item, "category").map(text).as_deref() != Some(media.category()) {
            continue;
        }
        let guid = child(item, "guid").map(text).unwrap_or_default();
        // A bare number is taken for each of the ids, as the originals do.
        let id = |scheme: &str| number(&guid.replace(scheme, ""));
        let entry = Found {
            title: child(item, "title").map_or_else(|| "Unknown".into(), text),
            year: 0,
            tvdb_id: if media == Media::Show { id("tvdb://") } else { 0 },
            tmdb_id: id("tmdb://"),
            imdb_id: guid.strip_prefix("imdb://").and_then(imdb_id),
        };
        if entry.imdb_id.is_none() && entry.tvdb_id == 0 && entry.tmdb_id == 0 {
            tracing::warn!(
                "Each item in the RSS feed must have a guid element with a IMDB ID, TVDB ID or TMDB ID: '{}'",
                entry.title
            );
            continue;
        }
        found.push(entry);
    }
    Ok(found)
}

/// `XElement.Element(name)`: an element of no namespace.
fn named(node: &Node, name: &str) -> bool {
    node.is_element() && node.tag_name().namespace().is_none() && node.tag_name().name() == name
}

fn child<'a, 'i>(node: Node<'a, 'i>, name: &str) -> Option<Node<'a, 'i>> {
    node.children().find(|n| named(n, name))
}

/// `XElement.Value`: every text under the element.
fn text(node: Node) -> String {
    node.descendants()
        .filter(Node::is_text)
        .filter_map(|n| n.text())
        .collect()
}

/// `ParseImdbId`: the first `tt` with seven or eight digits after it.
fn imdb_id(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    (0..bytes.len()).find_map(|at| {
        let rest = &bytes[at..];
        if rest.len() < 9 || !rest[..2].eq_ignore_ascii_case(b"tt") {
            return None;
        }
        let digits = rest[2..]
            .iter()
            .take(8)
            .take_while(|b| b.is_ascii_digit())
            .count();
        (digits >= 7).then(|| value[at..at + 2 + digits].to_string())
    })
}

#[cfg(test)]
#[path = "plex_tests.rs"]
mod tests;
