//! Emby and Jellyfin, after the originals' `MediaBrowser`,
//! `MediaBrowserService` and `MediaBrowserProxy`: the server's
//! administrators are told of an event (Emby alone has the route), and the
//! folder of a series or a movie that changed is reported to the library,
//! which then scans that folder and nothing else.
//!
//! Sonarr's and Radarr's connections are the same code: a series and a
//! movie differ in the type of item and the identifiers it is looked up
//! by ([`Item`]). Lidarr's asks other routes and is not driven.

use std::collections::BTreeSet;

use serde_json::{json, Value};

use super::{SendError, TestOutcome};
use crate::downloadclients::settings::{valid_host, valid_url_base_for};
use crate::model::Series;
use crate::movies::model::Movie;
use crate::validation::ValidationFailure;

/// `MediaBrowser.Created`, `Modified` and `Deleted`: what the library is
/// told happened to the folder.
pub const CREATED: &str = "Created";
pub const MODIFIED: &str = "Modified";
pub const DELETED: &str = "Deleted";

/// `MediaBrowserSettings`.
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub host: String,
    pub port: i64,
    pub use_ssl: bool,
    pub url_base: String,
    pub api_key: String,
    /// *Send Notifications*.
    pub notify: bool,
    pub update_library: bool,
    pub map_from: String,
    pub map_to: String,
}

impl Settings {
    pub fn from_value(v: &Value) -> Settings {
        let text = |key: &str| v[key].as_str().unwrap_or("").to_string();
        Settings {
            host: text("host"),
            port: v["port"].as_i64().unwrap_or(8096),
            use_ssl: v["useSsl"].as_bool().unwrap_or(false),
            url_base: text("urlBase"),
            api_key: text("apiKey"),
            notify: v["notify"].as_bool().unwrap_or(false),
            update_library: v["updateLibrary"].as_bool().unwrap_or(true),
            map_from: text("mapFrom"),
            map_to: text("mapTo"),
        }
    }

    /// `MediaBrowserSettingsValidator`. Radarr lists the URL base before
    /// the mapped paths, Sonarr after them.
    pub fn validate(&self, personality: crate::Personality) -> Vec<ValidationFailure> {
        let mut f = valid_host(&self.host);
        if self.api_key.trim().is_empty() {
            f.push(ValidationFailure::setting_not_empty(
                "ApiKey",
                json!(self.api_key),
            ));
        }
        let mut paths = Vec::new();
        if self.map_from.trim().is_empty() && !self.map_to.trim().is_empty() {
            paths.push(ValidationFailure::setting_not_empty(
                "MapFrom",
                json!(self.map_from),
            ));
        }
        if self.map_to.trim().is_empty() && !self.map_from.trim().is_empty() {
            paths.push(ValidationFailure::setting_not_empty("MapTo", json!(self.map_to)));
        }
        if personality == crate::Personality::Radarr {
            f.extend(valid_url_base_for("radarr", &self.url_base));
            f.extend(paths);
        } else {
            f.extend(paths);
            f.extend(valid_url_base_for("sonarr", &self.url_base));
        }
        f
    }

    /// `Address`, with the scheme: where the server is.
    pub fn address(&self) -> String {
        let scheme = if self.use_ssl { "https" } else { "http" };
        // `ToUrlHost`: an IPv6 address in brackets.
        let host = if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        let base = self.url_base.trim_matches('/');
        if base.is_empty() {
            format!("{scheme}://{host}:{}", self.port)
        } else {
            format!("{scheme}://{host}:{}/{base}", self.port)
        }
    }
}

/// The identifiers the server and the library both have an item by.
#[derive(Debug, Clone, Default, PartialEq)]
struct Ids {
    imdb: Option<String>,
    /// The key of `ProviderIds` and the number; 0 is none.
    numbers: Vec<(&'static str, i64)>,
}

/// The series or the movie whose folder changed.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub id: i64,
    /// `includeItemTypes`.
    kind: &'static str,
    title: String,
    year: i64,
    path: String,
    ids: Ids,
}

impl Item {
    pub fn series(s: &Series) -> Item {
        Item {
            id: s.id,
            kind: "Series",
            title: s.title.clone(),
            year: s.year,
            path: s.path.clone(),
            ids: Ids {
                imdb: s.imdb_id.clone(),
                numbers: vec![
                    ("Tvdb", s.tvdb_id),
                    ("TvMaze", s.tv_maze_id),
                    ("Tmdb", s.tmdb_id),
                    ("TvRage", s.tv_rage_id),
                ],
            },
        }
    }

    pub fn movie(m: &Movie) -> Item {
        Item {
            id: m.id,
            kind: "Movie",
            title: m.metadata.title.clone(),
            year: m.metadata.year,
            path: m.path.clone(),
            ids: Ids {
                imdb: m.metadata.imdb_id.clone(),
                numbers: vec![("Tmdb", m.metadata.tmdb_id)],
            },
        }
    }
}

/// `UpdateQueueItem`: an item awaiting its report, with what happened to
/// it since the last one.
#[derive(Debug, Clone, PartialEq)]
pub struct Pending {
    pub item: Item,
    pub changes: BTreeSet<&'static str>,
}

/// Queue a change of `item`: one entry per item, the changes gathered.
pub(crate) fn enqueue(queue: &mut Vec<Pending>, item: Item, change: &'static str) {
    match queue.iter_mut().find(|p| p.item.id == item.id) {
        Some(p) => {
            p.changes.insert(change);
        }
        None => queue.push(Pending {
            item,
            changes: BTreeSet::from([change]),
        }),
    }
}

/// `BuildRequest`: the key in the header old servers read and in the one
/// Jellyfin keeps.
fn request(
    http: &reqwest::Client,
    settings: &Settings,
    method: reqwest::Method,
    resource: &str,
) -> reqwest::RequestBuilder {
    http.request(method, format!("{}{resource}", settings.address()))
        .header("X-MediaBrowser-Token", &settings.api_key)
        .header(
            reqwest::header::AUTHORIZATION,
            format!("MediaBrowser Token=\"{}\"", settings.api_key),
        )
}

/// `MediaBrowserProxy.Notify`: a message to the server's administrators.
/// Jellyfin dropped the route and answers 404.
pub(crate) async fn notify(
    http: &reqwest::Client,
    settings: &Settings,
    app_name: &str,
    title: &str,
    message: &str,
) -> Result<(), SendError> {
    let body = json!({
        "name": title,
        "description": message,
        "imageUrl": format!("https://raw.github.com/{app_name}/{app_name}/develop/Logo/64.png"),
    });
    let r = request(http, settings, reqwest::Method::POST, "/Notifications/Admin").json(&body);
    super::send_json(http, r).await.map(|_| ())
}

/// A value of `ProviderIds`, by a key of any case.
fn provider_id<'a>(item: &'a Value, key: &str) -> Option<&'a Value> {
    item["ProviderIds"]
        .as_object()?
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v)
}

/// `MediaBrowserMatchQuality`: how surely an item of the server is the
/// library's, the surest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Match {
    Id,
    Name,
    None,
}

fn match_of(found: &Value, item: &Item) -> Match {
    let number = |v: &Value| v.as_i64().or_else(|| v.as_str()?.trim().parse().ok());
    let by_number = item
        .ids
        .numbers
        .iter()
        .any(|(key, id)| *id != 0 && provider_id(found, key).and_then(number) == Some(*id));
    let by_imdb =
        item.ids.imdb.as_deref().is_some_and(|id| {
            !id.is_empty() && provider_id(found, "Imdb").and_then(Value::as_str) == Some(id)
        });
    if by_number || by_imdb {
        Match::Id
    } else if found["Name"].as_str() == Some(item.title.as_str()) {
        Match::Name
    } else {
        Match::None
    }
}

/// The paths the server has the item under: those of the items matched by
/// an identifier or, without any, by the title.
fn matching_paths(found: &Value, item: &Item) -> Vec<String> {
    let Some(items) = found["Items"].as_array() else {
        return Vec::new();
    };
    let matches: Vec<(Match, &Value)> = items.iter().map(|i| (match_of(i, item), i)).collect();
    let Some(best) = matches
        .iter()
        .map(|(m, _)| *m)
        .min()
        .filter(|m| *m != Match::None)
    else {
        tracing::trace!("could not find {} by name or id", item.title);
        return Vec::new();
    };
    let mut paths: Vec<String> = Vec::new();
    for (_, i) in matches.iter().filter(|(m, _)| *m == best) {
        if let Some(path) = i["Path"].as_str().filter(|p| !p.is_empty()) {
            if !paths.iter().any(|p| p == path) {
                paths.push(path.to_string());
            }
        }
    }
    paths
}

/// `MediaBrowserProxy.GetPaths`.
async fn paths(http: &reqwest::Client, settings: &Settings, item: &Item) -> Result<Vec<String>, String> {
    let year = item.year.to_string();
    let r = request(http, settings, reqwest::Method::GET, "/Items").query(&[
        ("recursive", "true"),
        ("includeItemTypes", item.kind),
        ("fields", "Path,ProviderIds"),
        ("years", &year),
    ]);
    let response = super::send_json(http, r).await.map_err(message_of)?;
    let body = crate::http::read_text(response, crate::http::MAX_RESPONSE_BYTES)
        .await
        .map_err(|e| e.to_string())?;
    let found: Value = serde_json::from_str(&body).map_err(|e| format!("Invalid JSON answer: {e}"))?;
    Ok(matching_paths(&found, item))
}

fn message_of(e: SendError) -> String {
    match e {
        SendError::Status(_, m) | SendError::Transport(m) => m,
    }
}

/// `MediaBrowserService.Update`: every folder the server has the item
/// under, and the library's own as the server sees it, are reported.
async fn update(http: &reqwest::Client, settings: &Settings, pending: &Pending) -> Result<(), String> {
    let mut paths = paths(http, settings, &pending.item).await?;
    let own = super::plex::mapped_path(&pending.item.path, &settings.map_from, &settings.map_to);
    if !paths.contains(&own) {
        paths.push(own);
    }
    // With a single kind of change, that one; otherwise the server decides.
    let change = match pending.changes.len() {
        1 => pending.changes.first(),
        _ => None,
    };
    for path in paths {
        let mut entry = json!({"path": path});
        if let Some(change) = change {
            entry["updateType"] = json!(change);
        }
        let r = request(http, settings, reqwest::Method::POST, "/Library/Media/Updated")
            .json(&json!({"updates": [entry]}));
        super::send_json(http, r).await.map_err(message_of)?;
    }
    Ok(())
}

/// `ProcessQueue`'s update. The originals stop at the first item that
/// fails and forget the rest; here the others are still reported, and the
/// first failure is what comes back.
pub(crate) async fn update_library(
    http: &reqwest::Client,
    settings: &Settings,
    items: &[Pending],
) -> Result<(), String> {
    let mut result = Ok(());
    for pending in items {
        if let Err(e) = update(http, settings, pending).await {
            tracing::debug!(title = %pending.item.title, error = %e, "library update failed");
            if result.is_ok() {
                result = Err(e);
            }
        }
    }
    result
}

/// `MediaBrowserService.Test`: the server's configuration read with the
/// key and, with *Send Notifications* on, a message sent.
pub(crate) async fn test(http: &reqwest::Client, settings: &Settings, app_name: &str) -> TestOutcome {
    let failure = |property: &str, message: &str| {
        TestOutcome::Failures(vec![ValidationFailure::error(property, message)])
    };
    let r = request(http, settings, reqwest::Method::GET, "/System/Configuration");
    match super::send_json(http, r).await {
        Ok(_) => {}
        Err(SendError::Status(401, _)) => return failure("ApiKey", "API Key is invalid"),
        Err(SendError::Status(_, m) | SendError::Transport(m)) => {
            tracing::error!(error = %m, "unable to connect to Emby/Jellyfin");
            return failure("Host", &format!("Unable to send test message: {m}"));
        }
    }
    if settings.notify {
        let title = format!("Test from {app_name}");
        let message = "Success! MediaBrowser has been successfully configured!";
        match notify(http, settings, app_name, &title, message).await {
            Ok(()) => {}
            Err(SendError::Status(404, _)) => return failure(
                "Notify",
                "Unable to send notification to Emby. If you're using Jellyfin disable 'Send Notifications'",
            ),
            Err(SendError::Status(_, m) | SendError::Transport(m)) => return TestOutcome::Error(m),
        }
    }
    TestOutcome::Failures(Vec::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item() -> Item {
        Item {
            id: 1,
            kind: "Series",
            title: "The Pitt".into(),
            year: 2025,
            path: "/tv/The Pitt".into(),
            ids: Ids {
                imdb: Some("tt31938062".into()),
                numbers: vec![("Tvdb", 448176), ("TvMaze", 0)],
            },
        }
    }

    #[test]
    fn an_identifier_wins_over_the_title() {
        let found = json!({"Items": [
            {"Name": "The Pitt", "Path": "/other/The Pitt", "ProviderIds": {"Tvdb": "1"}},
            {"Name": "Pitt, The", "Path": "/data/tv/The Pitt", "ProviderIds": {"tvdb": "448176"}},
            {"Name": "Pitt (4K)", "Path": "/data/tv4k/The Pitt", "ProviderIds": {"Imdb": "tt31938062"}},
        ]});
        assert_eq!(
            matching_paths(&found, &item()),
            ["/data/tv/The Pitt", "/data/tv4k/The Pitt"]
        );
    }

    #[test]
    fn the_title_serves_without_an_identifier_and_nothing_else_does() {
        let found = json!({"Items": [
            {"Name": "The Pitt", "Path": "/data/tv/The Pitt"},
            {"Name": "Another", "Path": "/data/tv/Another", "ProviderIds": {"TvMaze": "0"}},
        ]});
        assert_eq!(matching_paths(&found, &item()), ["/data/tv/The Pitt"]);
        let none = json!({"Items": [{"Name": "Another", "Path": "/data/tv/Another", "ProviderIds": {"TvMaze": "0"}}]});
        assert!(matching_paths(&none, &item()).is_empty());
        assert!(matching_paths(&json!({"Items": []}), &item()).is_empty());
    }

    #[test]
    fn an_item_waits_once_with_its_changes_gathered() {
        let mut queue = Vec::new();
        enqueue(&mut queue, item(), CREATED);
        enqueue(&mut queue, item(), CREATED);
        assert_eq!(queue[0].changes.len(), 1);
        enqueue(&mut queue, item(), DELETED);
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].changes.len(), 2);
    }

    #[test]
    fn the_address_has_the_scheme_and_the_url_base() {
        let at = |v: Value| Settings::from_value(&v).address();
        assert_eq!(at(json!({"host": "jellyfin"})), "http://jellyfin:8096");
        assert_eq!(
            at(json!({"host": "::1", "port": 8920, "useSsl": true, "urlBase": "/jellyfin/"})),
            "https://[::1]:8920/jellyfin"
        );
    }

    #[test]
    fn the_settings_are_checked_as_the_originals_do() {
        let names = |v: Value, p| -> Vec<String> {
            Settings::from_value(&v)
                .validate(p)
                .into_iter()
                .map(|f| f.property_name)
                .collect()
        };
        let bad = json!({"host": "http://x", "urlBase": "http://x", "mapTo": "/data"});
        assert_eq!(
            names(bad.clone(), crate::Personality::Sonarr),
            ["Host", "ApiKey", "MapFrom", "UrlBase"]
        );
        assert_eq!(
            names(bad, crate::Personality::Radarr),
            ["Host", "ApiKey", "UrlBase", "MapFrom"]
        );
        assert!(names(
            json!({"host": "jellyfin", "apiKey": "k"}),
            crate::Personality::Sonarr
        )
        .is_empty());
    }
}
