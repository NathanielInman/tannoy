//! Plain-data side of the macOS source. macOS has no MPRIS: the system's
//! Now Playing (the private MediaRemote framework) stopped answering apps
//! outside Apple's own in macOS 15.4. What is left to a third-party program
//! is what the players publish themselves. Music and Spotify post a
//! distributed notification whenever their track or state changes, and
//! both answer AppleScript, which carries out controls and reads what a
//! notification leaves out (the position, shuffle, repeat, the cover).
//!
//! This module names the apps, builds their scripts and reads both kinds
//! of reply into a [`Player`]. It is pure, so it is tested on every
//! platform; the Cocoa calls are in the `tannoy` crate's `macos.rs`.

use crate::model::{Player, Status, Track};
use std::collections::BTreeMap;

/// A player app Tannoy follows on macOS.
#[derive(Debug, PartialEq, Eq)]
pub struct App {
    pub bundle: &'static str,
    pub key: &'static str,
    pub name: &'static str,
    /// The distributed notification it posts on every change.
    pub notification: &'static str,
}

pub const SPOTIFY: App = App {
    bundle: "com.spotify.client",
    key: "spotify",
    name: "Spotify",
    notification: "com.spotify.client.PlaybackStateChanged",
};

pub const MUSIC: App = App {
    bundle: "com.apple.Music",
    key: "music",
    name: "Music",
    notification: "com.apple.Music.playerInfo",
};

pub const APPS: [&App; 2] = [&SPOTIFY, &MUSIC];

pub fn by_notification(name: &str) -> Option<&'static App> {
    APPS.into_iter().find(|a| a.notification == name)
}

pub fn by_bundle(bundle: &str) -> Option<&'static App> {
    APPS.into_iter().find(|a| a.bundle == bundle)
}

/// One value from a notification's `userInfo` or a script's reply.
#[derive(Debug, Clone, PartialEq)]
pub enum Info {
    Str(String),
    /// An `NSNumber`, read both ways: track ids need every bit of the
    /// integer, times need the fraction.
    Num {
        float: f64,
        int: i64,
    },
}

impl Info {
    fn str(&self) -> Option<&str> {
        match self {
            Info::Str(s) => Some(s.trim()),
            Info::Num { .. } => None,
        }
    }

    fn float(&self) -> Option<f64> {
        match self {
            Info::Num { float, .. } => Some(*float),
            // AppleScript writes numbers the way the user's locale does.
            Info::Str(s) => s.trim().replace(',', ".").parse().ok(),
        }
    }
}

pub type InfoMap = BTreeMap<String, Info>;

/// A new player for an app, before anything was heard from it.
pub fn player(app: &App) -> Player {
    Player {
        bus: app.bundle.to_string(),
        key: app.key.to_string(),
        name: app.name.to_string(),
        rate: 1.0,
        can_control: true,
        can_play: true,
        can_pause: true,
        can_go_next: true,
        can_go_previous: true,
        can_seek: true,
        // AppleScript's `activate` brings the app forward.
        can_raise: true,
        ..Default::default()
    }
}

/// The track id: Spotify's `Track ID` (`spotify:track:...`), or Music's
/// `PersistentID`, written as AppleScript's `persistent ID` writes it (16
/// hex digits) so both sources agree.
fn track_id(info: &InfoMap) -> Option<String> {
    if let Some(id) = info.get("Track ID").and_then(Info::str) {
        return Some(id.to_string());
    }
    match info.get("PersistentID")? {
        Info::Num { int, .. } => Some(format!("{:016X}", *int as u64)),
        Info::Str(s) => Some(s.trim().to_ascii_uppercase()),
    }
}

fn status(s: &str) -> Status {
    match s.trim().to_ascii_lowercase().as_str() {
        "playing" => Status::Playing,
        "paused" => Status::Paused,
        _ => Status::Stopped,
    }
}

/// Spotify's `repeating` (true or false) or Music's `song repeat` (off,
/// one, all) as a `LoopStatus`.
fn repeat(s: &str) -> Option<&'static str> {
    match s.trim().to_ascii_lowercase().as_str() {
        "false" | "off" => Some("None"),
        "one" => Some("Track"),
        "true" | "all" => Some("Playlist"),
        _ => None,
    }
}

/// Applies a notification's `userInfo`, or a reply from
/// [`parse_snapshot`], which uses the same keys. A stop with no track
/// clears the track (the app quit or its queue ended).
pub fn apply(p: &mut Player, info: &InfoMap, now: f64) {
    if let Some(st) = info.get("Player State").and_then(Info::str) {
        let st = status(st);
        if st != p.status {
            // Keep the extrapolated position across a pause or a resume.
            p.position = p.position_now(now);
            p.position_at = now;
            p.status = st;
        }
    }
    let s = |k: &str| info.get(k).and_then(Info::str).unwrap_or_default();
    let has_track = ["Name", "Artist", "Album", "Track ID", "PersistentID"]
        .iter()
        .any(|k| info.contains_key(*k));
    if has_track {
        let ms = info
            .get("Total Time")
            .or_else(|| info.get("Duration"))
            .and_then(Info::float)
            .filter(|ms| *ms > 0.0);
        let mut t = Track {
            id: track_id(info).unwrap_or_default(),
            title: s("Name").to_string(),
            album: s("Album").to_string(),
            length: ms.map(|ms| (ms * 1000.0) as u64),
            ..Default::default()
        };
        if !s("Artist").is_empty() {
            t.artists = vec![s("Artist").to_string()];
        }
        if !s("Album Artist").is_empty() {
            t.album_artists = vec![s("Album Artist").to_string()];
        }
        if !s("Genre").is_empty() {
            t.genres = vec![s("Genre").to_string()];
        }
        let same = t.id == p.track.id && t.title == p.track.title;
        if same {
            // A notification carries no cover; keep the one read before.
            t.art_url = p.track.art_url.clone();
        } else {
            // A new track starts from its beginning until told otherwise.
            p.position = 0;
            p.position_at = now;
        }
        if let Some(url) = info.get("Artwork URL").and_then(Info::str)
            && !url.is_empty()
        {
            t.art_url = Some(url.to_string());
        }
        p.track = t;
    } else if p.status == Status::Stopped {
        p.track = Track::default();
        p.position = 0;
        p.position_at = now;
    }
    if let Some(secs) = info.get("Playback Position").and_then(Info::float) {
        p.position = (secs.max(0.0) * 1e6) as u64;
        p.position_at = now;
    }
    if let Some(b) = info.get("Shuffle").and_then(Info::str) {
        p.shuffle = match b {
            "true" => Some(true),
            "false" => Some(false),
            _ => p.shuffle,
        };
    }
    if let Some(r) = info.get("Repeat").and_then(Info::str).and_then(repeat) {
        p.loop_status = Some(r.to_string());
    }
}

/// What the snapshot script returns, field by field, after the state.
const SNAPSHOT_FIELDS: [&str; 9] = [
    "Name",
    "Artist",
    "Album",
    "Duration",
    "Playback Position",
    "Track ID",
    "Shuffle",
    "Repeat",
    "Artwork URL",
];

/// The reply of [`Command::Snapshot`]: tab-separated fields, or only the
/// state when nothing is loaded.
pub fn parse_snapshot(reply: &str) -> InfoMap {
    let mut out = InfoMap::new();
    let mut fields = reply.trim_end_matches(['\r', '\n']).split('\t');
    if let Some(st) = fields.next() {
        out.insert("Player State".into(), Info::Str(st.trim().to_string()));
    }
    for (k, v) in SNAPSHOT_FIELDS.iter().zip(fields) {
        out.insert((*k).to_string(), Info::Str(v.to_string()));
    }
    out
}

/// Something to ask an app.
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    PlayPause,
    Next,
    Previous,
    /// Bring the app forward.
    Raise,
    Shuffle(bool),
    /// `None`, `Track` or `Playlist`.
    Loop(&'static str),
    /// Go to this many seconds into the track.
    Position(f64),
    /// Read the position, in seconds.
    ReadPosition,
    /// Read everything at once (see [`parse_snapshot`]).
    Snapshot,
    /// Music's cover, as image data.
    Artwork,
}

/// The AppleScript for `c`, or `None` when the app has no such thing
/// (Spotify cannot repeat one track, and its cover comes as a URL in the
/// snapshot). Every script gives up after 3 seconds.
pub fn script(app: &App, c: &Command) -> Option<String> {
    let spotify = app == &SPOTIFY;
    let body = match c {
        Command::PlayPause => "playpause".to_string(),
        Command::Next => "next track".to_string(),
        Command::Previous => "previous track".to_string(),
        Command::Raise => "activate".to_string(),
        Command::Shuffle(on) if spotify => format!("set shuffling to {on}"),
        Command::Shuffle(on) => format!("set shuffle enabled to {on}"),
        Command::Loop("Track") if spotify => return None,
        Command::Loop(s) if spotify => format!("set repeating to {}", *s == "Playlist"),
        Command::Loop(s) => format!(
            "set song repeat to {}",
            match *s {
                "Track" => "one",
                "Playlist" => "all",
                _ => "off",
            }
        ),
        // A dot, whatever the locale: AppleScript source is not localized.
        Command::Position(secs) => format!("set player position to {:.3}", secs.max(0.0)),
        Command::ReadPosition => "return player position".to_string(),
        Command::Snapshot if spotify => snapshot_body(
            "(duration of t) as text",
            "id of t",
            "shuffling as text",
            "repeating as text",
            "artwork url of t",
        ),
        Command::Snapshot => snapshot_body(
            "((duration of t) * 1000) as integer as text",
            "persistent ID of t",
            "shuffle enabled as text",
            "song repeat as text",
            "\"\"",
        ),
        Command::Artwork if spotify => return None,
        Command::Artwork => "return raw data of artwork 1 of current track".to_string(),
    };
    Some(format!(
        "with timeout of 3 seconds\ntell application id \"{}\"\n{body}\nend tell\nend timeout",
        app.bundle
    ))
}

fn snapshot_body(duration: &str, id: &str, shuffle: &str, repeat: &str, art: &str) -> String {
    format!(
        "set s to player state as text\n\
         try\n\
         set t to current track\n\
         return s & tab & (name of t) & tab & (artist of t) & tab & (album of t) & tab & ({duration}) & tab & ((player position) as text) & tab & ({id}) & tab & ({shuffle}) & tab & ({repeat}) & tab & ({art})\n\
         on error\n\
         return s\n\
         end try"
    )
}

/// The key Music's cover is cached under: it comes as image data, not a
/// URL.
pub fn art_key(app: &App, track_id: &str) -> String {
    format!("{}:{track_id}", app.bundle)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &str) -> Info {
        Info::Str(v.into())
    }

    fn num(v: f64) -> Info {
        Info::Num {
            float: v,
            int: v as i64,
        }
    }

    // The keys Spotify and Music put in their notifications. These are
    // written from the apps' documented payloads, not recorded: there is
    // no Mac to record them on yet.
    fn spotify_playing() -> InfoMap {
        [
            ("Name", s("Where the Night Trains Go")),
            ("Artist", s("Slow Signals")),
            ("Album", s("Platform Nine")),
            ("Album Artist", s("Slow Signals")),
            ("Player State", s("Playing")),
            ("Playback Position", num(12.5)),
            ("Duration", num(215_000.0)),
            ("Track ID", s("spotify:track:4uLU6hMCjMI75M1A2tKUQC")),
            ("Has Artwork", num(1.0)),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect()
    }

    #[test]
    fn a_spotify_notification_fills_the_player() {
        let mut p = player(&SPOTIFY);
        apply(&mut p, &spotify_playing(), 100.0);
        assert_eq!(p.status, Status::Playing);
        assert_eq!(p.track.title, "Where the Night Trains Go");
        assert_eq!(p.track.artist(), "Slow Signals");
        assert_eq!(p.track.length, Some(215_000_000));
        assert_eq!(p.position, 12_500_000);
        assert_eq!(p.position_at, 100.0);
        assert!(!p.track.is_podcast());
    }

    #[test]
    fn music_ids_match_applescript() {
        let mut p = player(&MUSIC);
        let info: InfoMap = [
            ("Name", s("Song")),
            ("Player State", s("Paused")),
            (
                "PersistentID",
                Info::Num {
                    float: 0.0,
                    int: -1_234_567_890_123,
                },
            ),
            ("Total Time", num(61_000.0)),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        apply(&mut p, &info, 1.0);
        assert_eq!(p.track.id, "FFFFFEE08E04FB35");
        assert_eq!(p.track.length, Some(61_000_000));
        assert_eq!(p.status, Status::Paused);
    }

    #[test]
    fn a_cover_survives_a_state_change_but_not_a_new_track() {
        let mut p = player(&SPOTIFY);
        apply(&mut p, &spotify_playing(), 1.0);
        apply(
            &mut p,
            &parse_snapshot(
                "playing\tWhere the Night Trains Go\tSlow Signals\tPlatform Nine\t215000\t13,25\tspotify:track:4uLU6hMCjMI75M1A2tKUQC\ttrue\tfalse\thttps://i.scdn.co/image/ab67",
            ),
            2.0,
        );
        assert_eq!(
            p.track.art_url.as_deref(),
            Some("https://i.scdn.co/image/ab67")
        );
        assert_eq!(p.position, 13_250_000);
        assert_eq!(p.shuffle, Some(true));
        assert_eq!(p.loop_status.as_deref(), Some("None"));
        let mut paused = spotify_playing();
        paused.insert("Player State".into(), s("Paused"));
        apply(&mut p, &paused, 3.0);
        assert!(p.track.art_url.is_some());
        let mut next = spotify_playing();
        next.insert(
            "Track ID".into(),
            s("spotify:episode:4rOoJ6Egrf8K2IrywzwOMk"),
        );
        apply(&mut p, &next, 4.0);
        assert_eq!(p.track.art_url, None);
        assert!(p.track.is_podcast());
    }

    #[test]
    fn a_bare_stop_clears_the_track() {
        let mut p = player(&MUSIC);
        apply(&mut p, &spotify_playing(), 1.0);
        let stop: InfoMap = [("Player State".to_string(), s("Stopped"))].into();
        apply(&mut p, &stop, 2.0);
        assert_eq!(p.status, Status::Stopped);
        assert!(p.track.is_empty());
    }

    #[test]
    fn a_snapshot_with_nothing_loaded_is_only_the_state() {
        let info = parse_snapshot("stopped\n");
        assert_eq!(info.len(), 1);
        assert_eq!(info["Player State"], s("stopped"));
    }

    #[test]
    fn scripts() {
        let pp = script(&SPOTIFY, &Command::PlayPause).unwrap();
        assert!(pp.contains("tell application id \"com.spotify.client\""));
        assert!(pp.contains("with timeout of 3 seconds"));
        assert!(pp.contains("\nplaypause\n"));
        assert_eq!(script(&SPOTIFY, &Command::Loop("Track")), None);
        assert!(
            script(&SPOTIFY, &Command::Loop("Playlist"))
                .unwrap()
                .contains("set repeating to true")
        );
        assert!(
            script(&MUSIC, &Command::Loop("Track"))
                .unwrap()
                .contains("set song repeat to one")
        );
        assert!(
            script(&MUSIC, &Command::Position(90.5))
                .unwrap()
                .contains("set player position to 90.500")
        );
        assert_eq!(script(&SPOTIFY, &Command::Artwork), None);
        let snap = script(&MUSIC, &Command::Snapshot).unwrap();
        assert!(snap.contains("persistent ID of t"));
        assert_eq!(by_notification("com.apple.Music.playerInfo"), Some(&MUSIC));
        assert_eq!(by_bundle("com.spotify.client"), Some(&SPOTIFY));
    }
}
