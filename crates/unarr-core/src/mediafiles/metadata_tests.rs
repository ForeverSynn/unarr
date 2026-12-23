use std::fs;

use serde_json::json;

use super::*;
use crate::mediafiles::extras::tests::{library, Library};
use crate::model::{Image, Provider};

/// What Sonarr 4.0.20 writes for such an episode, byte for byte.
const NFO: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<episodedetails>
  <title>Salt &amp; "Pepper" &lt;1&gt;</title>
  <season>1</season>
  <episode>1</episode>
  <aired>2026-12-23</aired>
  <plot>One—two.</plot>
  <uniqueid type="tvdb" default="true">101</uniqueid>
  <uniqueid type="sonarr">1</uniqueid>
  <watched>false</watched>
  <rating>8.1</rating>
  <fileinfo>
    <streamdetails>
      <video>
        <aspect>1.7777778</aspect>
        <bitrate>2860438</bitrate>
        <codec>h264</codec>
        <framerate>23.976023976023978</framerate>
        <height>1080</height>
        <scantype>Progressive</scantype>
        <width>1920</width>
        <duration>47.175583333333336</duration>
        <durationinseconds>2831</durationinseconds>
      </video>
      <audio>
        <bitrate>768000</bitrate>
        <channels>6</channels>
        <codec>EAC3 Atmos</codec>
        <language>engita</language>
      </audio>
      <subtitle>
        <language>eng</language>
      </subtitle>
      <subtitle>
        <language>fre</language>
      </subtitle>
    </streamdetails>
  </fileinfo>
</episodedetails>"#;

fn media_info() -> Value {
    json!({
        "videoFormat": "h264", "videoCodecID": "", "videoBitrate": 2860438, "width": 1920, "height": 1080,
        "videoFps": 23.976023976023978, "scanType": "Progressive", "runTime": "00:47:10.5350000",
        "audioFormat": "eac3", "audioCodecID": "ec+3", "audioBitrate": 768000, "audioChannels": 6,
        "audioLanguages": ["eng", "ita"], "subtitles": ["eng", "fre"],
    })
}

fn screenshot() -> Image {
    Image {
        cover_type: "screenshot".into(),
        remote_url: Some("https://example.invalid/1.jpg".into()),
        url: None,
    }
}

/// The library's first episode dressed as [`NFO`] says, and stored, with
/// the consumer on.
fn dressed(name: &str) -> (Library, Episode) {
    let mut lib = library(name);
    lib.file.media_info = Some(media_info());
    let file = lib.file.clone();
    let episode = lib
        .db
        .call_blocking(move |conn| {
            store::episodes::update_file(conn, &file)?;
            let mut e = store::episodes::list_episodes(conn, 1, None)?.remove(0);
            e.title = Some("Salt & \"Pepper\" <1>".into());
            e.overview = Some("One—two.".into());
            e.air_date = chrono::NaiveDate::from_ymd_opt(2026, 12, 23);
            e.images = vec![screenshot()];
            e.ratings = crate::model::Ratings { votes: 3, value: 8.1 };
            store::episodes::update_episode(conn, &e)?;
            Ok(e)
        })
        .unwrap();
    consumer(&lib, true, json!({"episodeMetadata": true}));
    (lib, episode)
}

/// Kodi's consumer with these settings.
fn consumer(lib: &Library, enable: bool, settings: Value) {
    lib.db
        .call_blocking(move |conn| {
            conn.execute("DELETE FROM providers WHERE kind = 'metadata'", [])?;
            store::providers::insert_provider(
                conn,
                &Provider {
                    kind: ProviderKind::Metadata,
                    id: 1,
                    name: "Kodi (XBMC) / Emby".into(),
                    implementation: KODI.into(),
                    config_contract: "XbmcMetadataSettings".into(),
                    settings,
                    tags: Vec::new(),
                    attributes: json!({"enable": enable}),
                },
            )
        })
        .unwrap();
}

const PATH: &str = "Season 01/Show - S01E01 - Pilot.nfo";

impl Library {
    fn nfo(&self) -> std::path::PathBuf {
        Path::new(&self.series.path).join(PATH)
    }

    fn scan(&self) {
        let now = Utc::now();
        let config = MediaManagementConfig::default();
        let on_disk: Vec<String> = super::super::scan::files_in(&self.series.path, true)
            .into_iter()
            .filter(|f| !f.ends_with(".mkv"))
            .collect();
        let series = self.series.clone();
        self.db
            .call_blocking(move |conn| extras::import_existing(conn, &series, &on_disk, now))
            .unwrap();
        after_scan(&self.db, &config, &self.series, now).unwrap();
    }
}

#[test]
fn an_episodes_nfo_reads_as_the_originals() {
    let (lib, episode) = dressed("nfo_text");
    let text = episode_nfo(&lib.file, std::slice::from_ref(&episode), false, false);
    assert_eq!(text, NFO);
    // The address of the picture, when asked for.
    let text = episode_nfo(&lib.file, std::slice::from_ref(&episode), true, true);
    assert!(text.contains("\n  <thumb>https://example.invalid/1.jpg</thumb>\n  <watched>true</watched>\n"));

    // Two specials in one file, with nothing known of them.
    let mut first = episode.clone();
    first.season_number = 0;
    first.title = None;
    first.overview = Some(String::new());
    first.air_date = None;
    first.images = Vec::new();
    first.ratings.votes = 0;
    first.aired_after_season_number = Some(2);
    first.aired_before_season_number = Some(3);
    let mut second = first.clone();
    second.id = 2;
    second.aired_after_season_number = None;
    let mut file = lib.file.clone();
    file.media_info = None;
    assert_eq!(
        episode_nfo(&file, &[first, second], false, false),
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<episodedetails>
  <title />
  <season>0</season>
  <episode>1</episode>
  <aired />
  <plot></plot>
  <displayafterseason>2</displayafterseason>
  <uniqueid type="tvdb" default="true">101</uniqueid>
  <uniqueid type="sonarr">1</uniqueid>
  <thumb />
  <watched>false</watched>
</episodedetails>
<episodedetails>
  <title />
  <season>0</season>
  <episode>1</episode>
  <aired />
  <plot></plot>
  <displayseason>3</displayseason>
  <displayepisode>-1</displayepisode>
  <uniqueid type="tvdb" default="true">101</uniqueid>
  <uniqueid type="sonarr">2</uniqueid>
  <thumb />
  <watched>false</watched>
</episodedetails>"#
    );
    let _ = fs::remove_dir_all(&lib.root);
}

#[test]
fn text_is_escaped_and_kept_to_what_xml_can_hold() {
    assert_eq!(escape("a\r\nb\rc\nd\te\u{b}\u{0}f 'g'"), "a\nb\nc\nd\tef 'g'");
    assert_eq!(number(f64::NAN, String::new()), "NaN");
    assert_eq!(number(f64::INFINITY, String::new()), "INF");
    assert_eq!(nfo_path("Season 01/A.B.mkv"), "Season 01/A.B.nfo");
}

/// A scan writes the file, once; what the user changed in it stays until
/// what it says changes, and *watched* stays even then.
#[test]
fn a_scan_writes_an_nfo_when_it_changed() {
    let (lib, mut episode) = dressed("nfo_scan");
    lib.scan();
    assert_eq!(fs::read_to_string(lib.nfo()).unwrap(), NFO);
    let rows = lib.rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (
            rows[0].kind,
            rows[0].metadata_type,
            rows[0].consumer.as_deref(),
            rows[0].relative_path.as_str()
        ),
        (Kind::Metadata, Some(EPISODE_METADATA), Some(KODI), PATH)
    );
    assert_eq!(rows[0].hash.as_deref(), Some(sha256(NFO).as_str()));

    let watched = NFO.replace("<watched>false", "<watched>true");
    fs::write(lib.nfo(), &watched).unwrap();
    lib.scan();
    // Watched is part of the text: it is written again, as watched.
    assert_eq!(fs::read_to_string(lib.nfo()).unwrap(), watched);

    fs::write(lib.nfo(), format!("{watched}<!-- mine -->")).unwrap();
    lib.scan();
    assert!(fs::read_to_string(lib.nfo()).unwrap().ends_with("<!-- mine -->"));

    episode.title = Some("Renamed".into());
    lib.db
        .call_blocking(move |conn| store::episodes::update_episode(conn, &episode))
        .unwrap();
    lib.scan();
    let text = fs::read_to_string(lib.nfo()).unwrap();
    assert!(text.contains("<title>Renamed</title>") && text.contains("<watched>true<"));
    assert!(!text.contains("mine"));
    // One removed by hand is written again.
    fs::remove_file(lib.nfo()).unwrap();
    lib.scan();
    assert!(lib.nfo().is_file());
    assert_eq!(lib.rows().len(), 1);
    let _ = fs::remove_dir_all(&lib.root);
}

#[test]
fn nothing_is_written_unless_the_consumer_asks_for_it() {
    let (lib, episode) = dressed("nfo_off");
    let import = || {
        let config = MediaManagementConfig::default();
        let episodes = std::slice::from_ref(&episode);
        after_import(&lib.db, &config, &lib.series, &lib.file, episodes, Utc::now()).unwrap();
    };
    consumer(&lib, false, json!({"episodeMetadata": true}));
    lib.scan();
    import();
    consumer(&lib, true, json!({"episodeMetadata": false}));
    lib.scan();
    import();
    assert!(!lib.nfo().exists());
    assert!(lib.rows().is_empty());
    consumer(&lib, true, json!({}));
    import();
    assert_eq!(fs::read_to_string(lib.nfo()).unwrap(), NFO);
    // The scan after an import writes nothing more.
    let written = fs::metadata(lib.nfo()).unwrap().modified().unwrap();
    lib.scan();
    assert_eq!(fs::metadata(lib.nfo()).unwrap().modified().unwrap(), written);
    assert_eq!(lib.rows().len(), 1);
    let _ = fs::remove_dir_all(&lib.root);
}

/// The files of a library brought over: one that says the same but for the
/// digits of its frame rate is not written, one of an older text is.
#[test]
fn an_nfo_already_there_is_taken_over() {
    let (lib, _) = dressed("nfo_there");
    let same = NFO.replace("23.976023976023978", "23.976023976023976023976023976");
    fs::write(lib.nfo(), &same).unwrap();
    lib.scan();
    assert_eq!(fs::read_to_string(lib.nfo()).unwrap(), same);
    assert_eq!(lib.rows()[0].hash.as_deref(), Some(sha256(NFO).as_str()));

    lib.db
        .call_blocking(|conn| Ok(conn.execute("DELETE FROM extra_files", [])?))
        .unwrap();
    fs::write(lib.nfo(), NFO.replace("<season>1", "<season>9")).unwrap();
    lib.scan();
    assert_eq!(fs::read_to_string(lib.nfo()).unwrap(), NFO);
    assert_eq!(lib.rows().len(), 1);
    let _ = fs::remove_dir_all(&lib.root);
}

/// A release's own `.nfo` under the episode's name is kept as `-orig`; one
/// of Kodi's remembered as an ordinary extra becomes the consumer's.
#[test]
fn another_nfo_makes_room() {
    let (lib, _) = dressed("nfo_orig");
    fs::write(lib.nfo(), "a release").unwrap();
    lib.scan();
    assert_eq!(fs::read_to_string(lib.nfo()).unwrap(), NFO);
    let orig = format!("{PATH}-orig");
    assert_eq!(
        fs::read_to_string(Path::new(&lib.series.path).join(&orig)).unwrap(),
        "a release"
    );
    assert_eq!(lib.paths(), [PATH, orig.as_str()]);
    lib.scan();
    assert_eq!(lib.paths(), [PATH, orig.as_str()]);

    lib.db
        .call_blocking(|conn| {
            conn.execute(
                "UPDATE extra_files SET kind = 'other', consumer = NULL, metadata_type = NULL, hash = NULL
                 WHERE kind = 'metadata'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    lib.scan();
    assert_eq!(lib.paths(), [PATH, orig.as_str()]);
    assert_eq!(lib.rows().iter().filter(|r| r.kind == Kind::Metadata).count(), 1);
    let _ = fs::remove_dir_all(&lib.root);
}

/// The files of the consumer follow a rename: the `.nfo`, and the picture
/// the original wrote.
#[test]
fn metadata_follows_the_episode_file() {
    let (lib, _) = dressed("nfo_rename");
    lib.scan();
    let folder = Path::new(&lib.series.path).join("Season 01");
    fs::write(folder.join("Show - S01E01 - Pilot-thumb.jpg"), "picture").unwrap();
    let (series, file) = (lib.series.clone(), lib.file.clone());
    lib.db
        .call_blocking(move |conn| {
            let mut thumb =
                ExtraFile::kodi_nfo(&series, &file, "Season 01/Show - S01E01 - Pilot-thumb.jpg".into());
            thumb.metadata_type = Some(EPISODE_IMAGE);
            thumb.extension = ".jpg".into();
            extras::upsert(conn, &mut thumb, Utc::now())
        })
        .unwrap();
    let mut renamed = lib.file.clone();
    renamed.relative_path = "Season 01/Show - 1x01.mkv".into();
    let moved = extras::move_after_rename(&lib.db, &lib.series, &[renamed], Utc::now()).unwrap();
    assert_eq!(moved, 2);
    assert_eq!(
        lib.paths(),
        ["Season 01/Show - 1x01-thumb.jpg", "Season 01/Show - 1x01.nfo"]
    );
    assert!(folder.join("Show - 1x01.nfo").is_file() && folder.join("Show - 1x01-thumb.jpg").is_file());
    let _ = fs::remove_dir_all(&lib.root);
}

/// Of two rows for one file the first counts, and the other's file goes.
#[test]
fn a_second_nfo_of_a_file_goes() {
    let (lib, _) = dressed("nfo_twice");
    lib.scan();
    let folder = Path::new(&lib.series.path).join("Season 01");
    fs::write(folder.join("Show S01E01 old.nfo"), NFO).unwrap();
    lib.scan();
    assert_eq!(lib.paths(), [PATH]);
    assert!(lib.nfo().is_file());
    assert!(!folder.join("Show S01E01 old.nfo").exists());
    let _ = fs::remove_dir_all(&lib.root);
}
