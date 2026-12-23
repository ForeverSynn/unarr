//! What the connections without a layout of their own send of an event:
//! a title and a line of text. Emby and Jellyfin's *Send Notifications*
//! and the e-mail read the same event, worded by each as in the
//! originals' `MediaBrowser` and `Email`.

use super::media_browser::Item;
use super::{Episode, QualityModel, Series, SeriesType};

/// One event, for the two of them.
#[derive(Debug, Clone, PartialEq)]
pub struct Plain {
    /// `…_TITLE`, without the application's name.
    pub title: &'static str,
    /// The message's `Message`.
    pub message: String,
    /// The e-mail's text; the message where the original adds nothing.
    pub body: String,
    /// The e-mail's subject starts with the application's name
    /// (`…_TITLE_BRANDED`): all but Sonarr's *Import Complete*.
    pub branded: bool,
    /// `MediaBrowser` overrides the event's handler, or `Email` does.
    pub to_media_browser: bool,
    pub to_email: bool,
    /// The folder to report to the library, and what happened to it.
    pub change: Option<(Item, &'static str)>,
}

impl Plain {
    pub fn new(title: &'static str, message: String) -> Plain {
        Plain {
            title,
            body: message.clone(),
            message,
            branded: true,
            to_media_browser: true,
            to_email: true,
            change: None,
        }
    }

    /// A rename: no one is told, the library is updated.
    pub fn change_only(item: Item, change: &'static str) -> Plain {
        Plain {
            to_media_browser: false,
            to_email: false,
            ..Plain::new("", String::new()).changed(item, change)
        }
    }

    pub fn body(mut self, body: String) -> Plain {
        self.body = body;
        self
    }

    pub fn changed(mut self, item: Item, change: &'static str) -> Plain {
        self.change = Some((item, change));
        self
    }

    pub fn email_only(mut self) -> Plain {
        self.to_media_browser = false;
        self
    }

    pub fn unbranded(mut self) -> Plain {
        self.branded = false;
        self
    }

    /// `Health Check Failure` and `Health Check Restored`.
    pub fn health(message: &str, restored: bool) -> Plain {
        if restored {
            Plain::new(
                "Health Check Restored",
                format!("The following issue is now resolved: {message}"),
            )
        } else {
            Plain::new("Health Check Failure", message.to_string())
        }
    }

    pub fn application_update(message: &str) -> Plain {
        Plain::new("Application Updated", message.to_string())
    }

    /// `ManualInteractionRequiredMessage`, which `MediaBrowser` leaves.
    pub fn manual_interaction(message: String) -> Plain {
        let body = format!("{message} requires manual interaction.");
        Plain::new("Manual Interaction", message).body(body).email_only()
    }
}

/// Sonarr's `GetQualityString`.
fn quality(series: &Series, q: &QualityModel) -> String {
    let name = super::quality_name(q);
    if q.version <= 1 {
        name.to_string()
    } else if series.series_type == SeriesType::Anime {
        format!("{name} v{}", q.version)
    } else {
        format!("{name} Proper")
    }
}

/// Sonarr's `NotificationService.GetMessage`.
pub fn episodes(series: &Series, episodes: &[Episode], q: &QualityModel) -> String {
    let quality = quality(series, q);
    let title = |e: &Episode| e.title.clone().unwrap_or_default();
    if series.series_type == SeriesType::Daily {
        if let Some(e) = episodes.first() {
            let date = e.air_date.map(|d| d.to_string()).unwrap_or_default();
            return format!("{} - {date} - {} [{quality}]", series.title, title(e));
        }
    }
    let numbers: String = episodes
        .iter()
        .map(|e| format!("x{:02}", e.episode_number))
        .collect();
    let titles: Vec<String> = episodes.iter().map(title).collect();
    format!(
        "{} - {}{numbers} - {} [{quality}]",
        series.title,
        episodes.first().map(|e| e.season_number).unwrap_or(0),
        titles.join(" + "),
    )
}

/// Sonarr's `GetFullSeasonMessage`.
pub fn full_season(series: &Series, season: i64, q: &QualityModel) -> String {
    format!("{} - Season {season} [{}]", series.title, quality(series, q))
}
