//! What the daemon knows: every MPRIS player, which one is active, whether
//! do not disturb is hiding titles, and where the active cover art is cached.
//! The snapshot is what the drawer receives and `tannoy status --json`
//! prints.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Playing,
    Paused,
    #[default]
    Stopped,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Playing => "playing",
            Status::Paused => "paused",
            Status::Stopped => "stopped",
        }
    }
}

/// One track's metadata (`xesam:*` and `mpris:*`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Track {
    /// `mpris:trackid`, needed for `SetPosition`.
    pub id: String,
    pub title: String,
    pub artists: Vec<String>,
    pub album: String,
    pub album_artists: Vec<String>,
    pub genres: Vec<String>,
    /// Microseconds.
    pub length: Option<u64>,
    pub art_url: Option<String>,
    pub url: Option<String>,
}

/// Longer than this with no album reads as a podcast or an episode.
pub const PODCAST_LENGTH_US: u64 = 20 * 60 * 1_000_000;

/// A length from here on means a live stream: some players send the largest
/// number they have.
pub const MAX_LENGTH_US: u64 = 7 * 24 * 3600 * 1_000_000;
/// Longest URL and most artists or genres kept.
const MAX_URL: usize = 4096;
const MAX_LIST: usize = 32;

impl Track {
    pub fn artist(&self) -> String {
        let list = if self.artists.iter().any(|a| !a.trim().is_empty()) {
            &self.artists
        } else {
            &self.album_artists
        };
        list.iter()
            .map(|a| a.trim())
            .filter(|a| !a.is_empty())
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Makes what a player sent safe to show, whatever it sent.
    pub fn clean(&mut self) {
        use crate::text::clean;
        let list = |v: &mut Vec<String>| {
            v.truncate(MAX_LIST);
            for s in v.iter_mut() {
                *s = clean(s);
            }
        };
        self.title = clean(&self.title);
        self.album = clean(&self.album);
        list(&mut self.artists);
        list(&mut self.album_artists);
        list(&mut self.genres);
        self.length = self.length.filter(|l| (1..MAX_LENGTH_US).contains(l));
        let url = |u: &String| u.len() <= MAX_URL;
        self.art_url = self.art_url.take().filter(url);
        self.url = self.url.take().filter(url);
    }

    pub fn is_empty(&self) -> bool {
        self.title.trim().is_empty() && self.artist().is_empty()
    }

    /// Spotify episodes (`/com/spotify/episode/...`), anything tagged as a
    /// podcast, and long tracks without an album (a podcast or a talk in a
    /// browser tab).
    pub fn is_podcast(&self) -> bool {
        let id = self.id.to_ascii_lowercase();
        if id.contains("episode") || id.contains("podcast") {
            return true;
        }
        if self
            .genres
            .iter()
            .any(|g| g.to_ascii_lowercase().contains("podcast"))
        {
            return true;
        }
        self.album.trim().is_empty() && self.length.is_some_and(|l| l > PODCAST_LENGTH_US)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Player {
    /// The well-known bus name, `org.mpris.MediaPlayer2.chromium.instance910`.
    pub bus: String,
    /// The bus name without the prefix and instance (`chromium`): what a
    /// pick remembers, since the instance changes with every restart.
    pub key: String,
    /// `Identity` ("Chrome", "Spotify"), else the key.
    pub name: String,
    pub desktop_entry: Option<String>,
    pub status: Status,
    pub track: Track,
    /// Microseconds, as of `position_at`.
    pub position: u64,
    /// Unix seconds when `position` was read.
    pub position_at: f64,
    pub rate: f64,
    pub can_control: bool,
    pub can_play: bool,
    pub can_pause: bool,
    pub can_seek: bool,
    pub can_go_next: bool,
    pub can_go_previous: bool,
    /// The player can bring its own window forward (`Raise`).
    pub can_raise: bool,
    /// `Shuffle`, when the player has it.
    pub shuffle: Option<bool>,
    /// `LoopStatus` (`None`, `Track` or `Playlist`), when the player has it.
    pub loop_status: Option<String>,
    /// Unix seconds when this player last started or stopped playing (0:
    /// never).
    pub last_playing: f64,
}

impl Player {
    pub fn new(bus: &str) -> Player {
        let suffix = crate::mpris::suffix(bus);
        let key = crate::mpris::player_key(suffix);
        Player {
            bus: bus.to_string(),
            name: key.clone(),
            key,
            rate: 1.0,
            can_control: true,
            can_play: true,
            can_pause: true,
            ..Default::default()
        }
    }

    /// The loop status after this one, in the order players cycle it: off,
    /// the whole playlist, one track.
    pub fn next_loop_status(&self) -> &'static str {
        match self.loop_status.as_deref() {
            Some("Playlist") => "Track",
            Some("Track") => "None",
            _ => "Playlist",
        }
    }

    /// Makes what the player sent safe to show.
    pub fn clean(&mut self) {
        self.name = crate::text::clean(&self.name);
        if self.name.is_empty() {
            self.name = self.key.clone();
        }
        self.track.clean();
    }

    /// The position now, extrapolated from the last reading while playing.
    pub fn position_now(&self, now: f64) -> u64 {
        let mut p = self.position as f64;
        if self.status == Status::Playing && self.position_at > 0.0 {
            let rate = if self.rate > 0.0 { self.rate } else { 1.0 };
            p += (now - self.position_at).max(0.0) * 1e6 * rate;
        }
        let p = p.max(0.0) as u64;
        match self.track.length {
            Some(l) if l > 0 => p.min(l),
            _ => p,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Snapshot {
    pub version: String,
    /// Unix seconds when this was made.
    pub now: f64,
    pub players: Vec<Player>,
    /// Bus name of the player commands go to.
    pub active: Option<String>,
    /// The user's pick (a player key), kept even while that player is gone.
    pub picked: Option<String>,
    /// swaync's do not disturb.
    pub dnd: bool,
    /// Titles are hidden: do not disturb with `dnd.hide`, or a screen share
    /// with `dnd.screen_share`.
    pub hidden: bool,
    /// A screen share is running (seen through Hyprland).
    pub sharing: bool,
    /// Screen shares are being watched for: Hyprland's event socket is open.
    pub share_watch: bool,
    /// The active track's cover, cached on disk.
    pub art: Option<String>,
    pub config_error: Option<String>,
}

impl Snapshot {
    pub fn active_player(&self) -> Option<&Player> {
        let bus = self.active.as_deref()?;
        self.players.iter().find(|p| p.bus == bus)
    }

    /// Without what `hidden` keeps off the screen: every player's track (its
    /// length stays) and the cover.
    pub fn redacted(mut self) -> Snapshot {
        for p in &mut self.players {
            p.track = Track {
                length: p.track.length,
                ..Track::default()
            };
        }
        self.art = None;
        self
    }

    /// Why titles are hidden, to finish "hidden while ...".
    pub fn hidden_reason(&self, cfg: &crate::config::Config) -> &'static str {
        if self.sharing && cfg.dnd.screen_share {
            "the screen is shared"
        } else {
            "do not disturb is on"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn podcast_rules() {
        let mut t = Track {
            id: "/com/spotify/episode/4rOoJ6Egrf8K2IrywzwOMk".into(),
            album: "StarTalk Radio".into(),
            length: Some(60_000_000),
            ..Default::default()
        };
        assert!(t.is_podcast());
        t.id = "/com/spotify/track/4uLU6hMCjMI75M1A2tKUQC".into();
        assert!(!t.is_podcast());
        t.genres = vec!["Podcast".into()];
        assert!(t.is_podcast());
        t.genres.clear();
        t.album.clear();
        t.length = Some(77 * 60 * 1_000_000);
        assert!(t.is_podcast());
        t.length = Some(4 * 60 * 1_000_000);
        assert!(!t.is_podcast());
    }

    #[test]
    fn artist_falls_back_to_album_artist() {
        let t = Track {
            artists: vec!["".into()],
            album_artists: vec!["Daft Punk".into()],
            ..Default::default()
        };
        assert_eq!(t.artist(), "Daft Punk");
    }

    #[test]
    fn redacting_leaves_no_track() {
        let mut p = Player::new("org.mpris.MediaPlayer2.spotify");
        p.track = Track {
            id: "/com/spotify/track/x".into(),
            title: "SECRET".into(),
            artists: vec!["SECRET".into()],
            album: "SECRET".into(),
            album_artists: vec!["SECRET".into()],
            genres: vec!["SECRET".into()],
            length: Some(5),
            art_url: Some("https://x/SECRET".into()),
            url: Some("https://x/SECRET".into()),
        };
        let s = Snapshot {
            players: vec![p],
            art: Some("/c/art/SECRET.png".into()),
            ..Default::default()
        }
        .redacted();
        let json = serde_json::to_string(&s).unwrap();
        assert!(!json.contains("SECRET") && !json.contains("/com/spotify"));
        assert_eq!(s.players[0].track.length, Some(5));
    }

    #[test]
    fn a_live_stream_has_no_length() {
        let mut t = Track {
            length: Some(i64::MAX as u64),
            artists: vec!["x".into(); 100],
            art_url: Some("y".repeat(MAX_URL + 1)),
            ..Default::default()
        };
        t.clean();
        assert_eq!(
            (t.length, t.artists.len(), t.art_url),
            (None, MAX_LIST, None)
        );
        assert!(!Track::default().is_podcast());
    }

    #[test]
    fn position_extrapolates_while_playing() {
        let mut p = Player::new("org.mpris.MediaPlayer2.spotify");
        p.position = 10_000_000;
        p.position_at = 100.0;
        p.track.length = Some(12_000_000);
        assert_eq!(p.position_now(101.0), 10_000_000);
        p.status = Status::Playing;
        assert_eq!(p.position_now(101.0), 11_000_000);
        assert_eq!(p.position_now(200.0), 12_000_000);
    }
}
