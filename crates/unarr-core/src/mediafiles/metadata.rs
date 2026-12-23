//! The `.nfo` next to an episode file (`XbmcMetadata.EpisodeMetadata`,
//! `MetadataService.ProcessEpisodeMetadata`): what Kodi, Jellyfin and Emby
//! read an episode's title, number and streams from.
//!
//! This is the one file of the one consumer Unarr drives: *Kodi (XBMC) /
//! Emby* with *Episode Metadata* on. Its series file and its images, and
//! the other consumers, are still settings alone.
//!
//! A file is written after an import and after a scan, and only when its
//! text changed since it was last written (`extra_files.hash`).

use std::fmt::Write as _;
use std::path::Path;

use chrono::{DateTime, Utc};
use rusqlite::Connection;
use serde_json::Value;

use super::extras::{self, ExtraFile, Kind};
use super::{format, transfer};
use crate::db::Db;
use crate::model::{Episode, EpisodeFile, ProviderKind, Series};
use crate::store;
use crate::store::config::MediaManagementConfig;

/// The consumer, as the original's rows name it.
pub const KODI: &str = "XbmcMetadata";

/// `MetadataType.EpisodeMetadata`.
pub const EPISODE_METADATA: i64 = 2;
/// `MetadataType.EpisodeImage`.
pub const EPISODE_IMAGE: i64 = 5;

/// Beyond this a file is not read to see whose it is.
const MAX_NFO_BYTES: u64 = 10 << 20;

/// What the enabled consumer is set to write next to episodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Options {
    /// `EpisodeImageThumb`: the address of the episode's picture.
    image_thumb: bool,
}

/// The consumer's options, or `None` when no episode file is to be written.
fn options(conn: &Connection) -> anyhow::Result<Option<Options>> {
    let consumers = store::providers::list_providers(conn, ProviderKind::Metadata)?;
    Ok(consumers
        .iter()
        .find(|p| p.implementation == KODI && p.attributes["enable"].as_bool() == Some(true))
        // On unless the settings say otherwise, as the original's default.
        .filter(|p| p.settings["episodeMetadata"].as_bool() != Some(false))
        .map(|p| Options {
            image_thumb: p.settings["episodeImageThumb"].as_bool() == Some(true),
        }))
}

/// `CreateAfterSeriesScan`: the file of every episode file of the series.
/// The rows of files that are gone have been dropped
/// ([`extras::import_existing`]).
pub fn after_scan(
    db: &Db,
    config: &MediaManagementConfig,
    series: &Series,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    let series_id = series.id;
    let loaded = db.call_blocking(move |conn| {
        let Some(options) = options(conn)? else {
            return Ok(None);
        };
        Ok(Some((
            options,
            store::episodes::list_files(conn, series_id)?,
            store::episodes::list_episodes(conn, series_id, None)?,
            extras::list_by_series(conn, series_id)?,
        )))
    })?;
    let Some((options, files, episodes, rows)) = loaded else {
        return Ok(());
    };
    let mut by_file: std::collections::HashMap<i64, Vec<Episode>> = std::collections::HashMap::new();
    for e in episodes.into_iter().filter(|e| e.episode_file_id > 0) {
        by_file.entry(e.episode_file_id).or_default().push(e);
    }
    for file in &files {
        let Some(episodes) = by_file.get(&file.id) else {
            continue;
        };
        let own: Vec<ExtraFile> = rows.iter().filter(|r| r.is_nfo_of(file.id)).cloned().collect();
        if let Err(e) = write(db, config, options, series, file, episodes, own, now) {
            tracing::warn!(error = %e, "Unable to write the metadata of {}", file.relative_path);
        }
    }
    Ok(())
}

/// `CreateAfterEpisodeImport`: the file of one episode file just imported.
pub fn after_import(
    db: &Db,
    config: &MediaManagementConfig,
    series: &Series,
    file: &EpisodeFile,
    episodes: &[Episode],
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    let Some(options) = db.call_blocking(|conn| options(conn))? else {
        return Ok(());
    };
    write(db, config, options, series, file, episodes, Vec::new(), now)
}

/// `ProcessEpisodeMetadata`: `own` are the rows of the file's metadata.
#[allow(clippy::too_many_arguments)]
fn write(
    db: &Db,
    config: &MediaManagementConfig,
    options: Options,
    series: &Series,
    file: &EpisodeFile,
    episodes: &[Episode],
    own: Vec<ExtraFile>,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    // A file no episode refers to has nothing to say. The original writes
    // one with an XML declaration alone.
    if episodes.is_empty() {
        return Ok(());
    }
    let relative = nfo_path(&file.relative_path);
    let path = super::join(&series.path, &relative);
    let mut own = own.into_iter();
    let mut row = own.next();
    for duplicate in own {
        forget_duplicate(db, config, series, &duplicate, &relative)?;
    }
    let mut changed = false;
    if row.is_none() {
        row = take_over(db, config, series, &path, &relative, now)?;
        changed = row.is_some();
    } else {
        set_aside(db, config, series, &path, &relative, now)?;
    }
    let mut row = match row {
        Some(mut row) => {
            if row.relative_path != relative {
                let from = super::join(&series.path, &row.relative_path);
                if !super::path_equals(&from, &path) {
                    anyhow::ensure!(!Path::new(&path).exists(), "there is already a file at {path}");
                    std::fs::rename(&from, &path)?;
                }
                row.relative_path = relative;
                changed = true;
            }
            row
        }
        None => ExtraFile::kodi_nfo(series, file, relative),
    };
    let existing = read(&path);
    let watched = existing
        .as_deref()
        .is_some_and(|t| t.contains("<watched>true</watched>"));
    let text = episode_nfo(file, episodes, watched, options.image_thumb);
    let hash = sha256(&text);
    if row.hash.as_deref() != Some(hash.as_str()) {
        // One that says the same already is left as it is: a library
        // brought over from the original is not written all over again for
        // the digits of a frame rate.
        if !existing.as_deref().is_some_and(|e| says_the_same(e, &text)) {
            tracing::debug!("Writing Episode Metadata to: {path}");
            std::fs::write(&path, &text)?;
            transfer::set_permissions(config, Path::new(&path));
        }
        row.hash = Some(hash);
        changed = true;
    }
    if changed {
        db.call_blocking(move |conn| extras::upsert(conn, &mut row, now))?;
    }
    Ok(())
}

/// `GetMetadataFile`: of several rows of one file the first counts; the
/// others go, with what they stand for.
fn forget_duplicate(
    db: &Db,
    config: &MediaManagementConfig,
    series: &Series,
    row: &ExtraFile,
    keep: &str,
) -> anyhow::Result<()> {
    let path = super::join(&series.path, &row.relative_path);
    if row.relative_path != keep && Path::new(&path).is_file() {
        tracing::debug!("Removing duplicate Metadata file: {path}");
        extras::recycle(config, series, &path);
    }
    let id = row.id;
    db.call_blocking(move |conn| extras::delete_rows(conn, &[id]))
}

/// The extra remembered at the place of the file, when it is one of
/// Kodi's: it was remembered before Unarr wrote these, and becomes the
/// consumer's. Anything else there is set aside ([`set_aside`]).
fn take_over(
    db: &Db,
    config: &MediaManagementConfig,
    series: &Series,
    path: &str,
    relative: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<ExtraFile>> {
    let Some(mut row) = other_at(db, series, relative)? else {
        return Ok(None);
    };
    if !Path::new(path).is_file() {
        return Ok(None);
    }
    if !is_kodi_nfo(path) {
        move_aside(db, config, series, row, path, now)?;
        return Ok(None);
    }
    row.kind = Kind::Metadata;
    row.consumer = Some(KODI.into());
    row.metadata_type = Some(EPISODE_METADATA);
    row.hash = None;
    Ok(Some(row))
}

/// `OtherExtraFileRenamer.RenameOtherExtraFile`: an extra that has the
/// name the metadata file is about to take becomes `<name>-orig`.
fn set_aside(
    db: &Db,
    config: &MediaManagementConfig,
    series: &Series,
    path: &str,
    relative: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    match other_at(db, series, relative)? {
        Some(row) if Path::new(path).is_file() => move_aside(db, config, series, row, path, now),
        _ => Ok(()),
    }
}

fn move_aside(
    db: &Db,
    config: &MediaManagementConfig,
    series: &Series,
    mut row: ExtraFile,
    path: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    let aside = format!("{path}-orig");
    // One set aside before goes to the recycling bin.
    let before = other_at(db, series, &format!("{}-orig", row.relative_path))?;
    if let Some(before) = before.filter(|_| Path::new(&aside).is_file()) {
        extras::recycle(config, series, &aside);
        db.call_blocking(move |conn| extras::delete_rows(conn, &[before.id]))?;
    }
    anyhow::ensure!(!Path::new(&aside).exists(), "there is already a file at {aside}");
    std::fs::rename(path, &aside)?;
    row.relative_path.push_str("-orig");
    row.extension.push_str("-orig");
    db.call_blocking(move |conn| extras::upsert(conn, &mut row, now))
}

/// `OtherExtraFileService.FindByPath`.
fn other_at(db: &Db, series: &Series, relative: &str) -> anyhow::Result<Option<ExtraFile>> {
    let (series_id, relative) = (series.id, relative.to_string());
    db.call_blocking(move |conn| {
        Ok(extras::list_by_series(conn, series_id)?
            .into_iter()
            .find(|r| r.kind == Kind::Other && r.relative_path == relative))
    })
}

/// `Path.ChangeExtension(path, "nfo")`.
fn nfo_path(relative: &str) -> String {
    let extension = super::extension(relative);
    format!("{}.nfo", &relative[..relative.len() - extension.len()])
}

fn read(path: &str) -> Option<String> {
    let size = std::fs::metadata(path).ok().filter(|m| m.is_file())?.len();
    if size > MAX_NFO_BYTES {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// `XbmcNfoDetector.IsXbmcNfoFile`.
pub(super) fn is_kodi_nfo(path: &str) -> bool {
    const ROOTS: [&str; 6] = [
        "<movie>",
        "<tvshow>",
        "<episodedetails>",
        "<artist>",
        "<album>",
        "<musicvideo>",
    ];
    read(path).is_some_and(|text| ROOTS.iter().any(|r| text.contains(r)))
}

/// `SHA256Hash()`.
fn sha256(text: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, text.as_bytes());
    digest.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// Whether two files differ in nothing but how a frame rate is written:
/// the original keeps 28 digits of one it just measured, and fewer of one
/// it read back.
fn says_the_same(a: &str, b: &str) -> bool {
    const OPEN: &str = "<framerate>";
    let rate = |l: &str| -> Option<f64> {
        let l = l.trim().strip_prefix(OPEN)?.strip_suffix("</framerate>")?;
        l.parse().ok()
    };
    let (mut a, mut b) = (a.trim_end().lines(), b.trim_end().lines());
    loop {
        match (a.next(), b.next()) {
            (None, None) => return true,
            (Some(x), Some(y)) if x == y => {}
            (Some(x), Some(y)) => match (rate(x), rate(y)) {
                (Some(x), Some(y)) if (x - y).abs() < 1e-9 => {}
                _ => return false,
            },
            _ => return false,
        }
    }
}

/// An XML text being written the way .NET's indenting `XmlWriter` does:
/// two spaces a level, `<name />` for an element with nothing in it.
struct Xml {
    out: String,
    open: Vec<&'static str>,
}

impl Xml {
    fn line(&mut self) {
        if !self.out.is_empty() {
            self.out.push('\n');
        }
        for _ in &self.open {
            self.out.push_str("  ");
        }
    }

    fn start(&mut self, name: &'static str) {
        self.line();
        let _ = write!(self.out, "<{name}>");
        self.open.push(name);
    }

    fn end(&mut self) {
        if let Some(name) = self.open.pop() {
            self.line();
            let _ = write!(self.out, "</{name}>");
        }
    }

    /// `new XElement(name, text)`: a null text leaves the element empty.
    fn element(&mut self, name: &str, text: Option<&str>) {
        self.line();
        match text {
            None => {
                let _ = write!(self.out, "<{name} />");
            }
            Some(text) => {
                let _ = write!(self.out, "<{name}>{}</{name}>", escape(text));
            }
        }
    }

    fn value(&mut self, name: &str, value: impl std::fmt::Display) {
        self.element(name, Some(&value.to_string()));
    }

    fn unique_id(&mut self, attributes: &str, id: i64) {
        self.line();
        let _ = write!(self.out, "<uniqueid {attributes}>{id}</uniqueid>");
    }
}

/// The text of an element: escaped, its line ends made one, and without the
/// characters XML has no way to write (the original fails on those).
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            }
            '\t' | '\n' => out.push(c),
            c if c < ' ' || c == '\u{FFFE}' || c == '\u{FFFF}' => {}
            c => out.push(c),
        }
    }
    out
}

/// A `float` or `double` as `XmlConvert` writes it.
fn number(value: f64, shortest: String) -> String {
    if value.is_nan() {
        "NaN".into()
    } else if value.is_infinite() {
        if value > 0.0 { "INF" } else { "-INF" }.into()
    } else {
        shortest
    }
}

/// `XbmcMetadata.EpisodeMetadata`: one `episodedetails` for each episode of
/// the file.
fn episode_nfo(file: &EpisodeFile, episodes: &[Episode], watched: bool, image_thumb: bool) -> String {
    let mut xml = Xml {
        out: r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#.into(),
        open: Vec::new(),
    };
    for episode in episodes {
        xml.start("episodedetails");
        xml.element("title", episode.title.as_deref());
        xml.value("season", episode.season_number);
        xml.value("episode", episode.episode_number);
        let aired = episode.air_date.map(|d| d.format("%Y-%m-%d").to_string());
        xml.element("aired", aired.as_deref());
        xml.element("plot", episode.overview.as_deref());
        if episode.season_number == 0 {
            if let Some(season) = episode.aired_after_season_number {
                xml.value("displayafterseason", season);
            } else if let Some(season) = episode.aired_before_season_number {
                xml.value("displayseason", season);
                xml.value(
                    "displayepisode",
                    episode.aired_before_episode_number.unwrap_or(-1),
                );
            }
        }
        xml.unique_id(r#"type="tvdb" default="true""#, episode.tvdb_id);
        xml.unique_id(r#"type="sonarr""#, episode.id);
        let image = episode
            .images
            .iter()
            .find(|i| i.cover_type.eq_ignore_ascii_case("screenshot"));
        match image {
            None => xml.element("thumb", None),
            Some(image) if image_thumb => xml.element("thumb", image.remote_url.as_deref()),
            Some(_) => {}
        }
        xml.value("watched", watched);
        if episode.ratings.votes > 0 {
            xml.value("rating", episode.ratings.value);
        }
        if let Some(info) = &file.media_info {
            streams(&mut xml, file, info);
        }
        xml.end();
    }
    xml.out
}

/// The `fileinfo` of a file, from its media info.
fn streams(xml: &mut Xml, file: &EpisodeFile, info: &Value) {
    // `GetSceneOrFileName`.
    let scene = file
        .scene_name
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| super::file_stem(&file.relative_path));
    xml.start("fileinfo");
    xml.start("streamdetails");

    xml.start("video");
    let (width, height) = (format::int(info, "width"), format::int(info, "height"));
    let aspect = width as f32 / height as f32;
    xml.value("aspect", number(f64::from(aspect), aspect.to_string()));
    xml.value("bitrate", format::int(info, "videoBitrate"));
    let codec = format::video_codec(
        format::str(info, "videoFormat"),
        format::str(info, "videoCodecID").unwrap_or(""),
        Some(scene),
    );
    xml.element("codec", codec.as_deref());
    xml.value("framerate", info["videoFps"].as_f64().unwrap_or(0.0));
    xml.value("height", height);
    xml.element("scantype", format::str(info, "scanType"));
    xml.value("width", width);
    let seconds =
        super::mediainfo::parse_timespan_seconds(format::str(info, "runTime").unwrap_or("00:00:00"));
    // `TimeSpan` counts tenths of a microsecond.
    let ticks = (seconds * 1e7).round();
    xml.value("duration", ticks / 6e8);
    xml.value("durationinseconds", (ticks / 1e7).round_ties_even());
    xml.end();

    xml.start("audio");
    let audio = format::primary_audio(info);
    xml.value("bitrate", audio.bitrate);
    xml.value("channels", audio.channels);
    let codec = audio.codec_for(crate::Personality::Sonarr);
    xml.element("codec", codec.as_deref());
    // The original hands the list to the element, which joins it.
    let languages = format::list(info, "audioLanguages");
    let joined = languages.concat();
    xml.element("language", (!languages.is_empty()).then_some(joined.as_str()));
    xml.end();

    for language in format::list(info, "subtitles") {
        xml.start("subtitle");
        xml.element("language", Some(&language));
        xml.end();
    }
    xml.end();
    xml.end();
}

#[cfg(test)]
#[path = "metadata_tests.rs"]
mod tests;
