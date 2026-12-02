//! Plain-data helpers for the Windows source: the system media transport
//! controls (SMTC) name a session by its app's AppUserModelID and count time
//! in 100 nanosecond ticks. Pure functions, so they are tested on every
//! platform; the WinRT calls are in the `tannoy` crate's `smtc.rs`.

/// 100 ns ticks to microseconds.
pub fn ticks_to_us(ticks: i64) -> u64 {
    (ticks.max(0) / 10) as u64
}

/// Microseconds to 100 ns ticks.
pub fn us_to_ticks(us: i64) -> i64 {
    us.saturating_mul(10)
}

/// Ticks since 1601 (a Windows `DateTime`) to Unix seconds; `None` for an
/// unset time.
pub fn unix_seconds(universal_time: i64) -> Option<f64> {
    const UNIX_EPOCH: i64 = 116_444_736_000_000_000;
    (universal_time > UNIX_EPOCH).then(|| (universal_time - UNIX_EPOCH) as f64 / 1e7)
}

/// The app part of an AppUserModelID: `Spotify.exe` → `Spotify.exe`,
/// `Microsoft.ZuneMusic_8wekyb3d8bbwe!Microsoft.ZuneMusic` →
/// `Microsoft.ZuneMusic`, `C:\Program Files\VideoLAN\VLC\vlc.exe` → `vlc.exe`.
fn app_part(aumid: &str) -> &str {
    let s = aumid.trim();
    let s = s.rsplit('!').next().unwrap_or(s);
    s.rsplit(['\\', '/']).next().unwrap_or(s)
}

/// A player key from an AppUserModelID, the way MPRIS keys look:
/// `Spotify.exe` → `spotify`, `Chrome` → `chrome`,
/// `Microsoft.ZuneMusic_8wekyb3d8bbwe!Microsoft.ZuneMusic` → `zunemusic`.
pub fn player_key(aumid: &str) -> String {
    let app = app_part(aumid);
    let app = match app.len().checked_sub(4) {
        Some(i) if app.is_char_boundary(i) && app[i..].eq_ignore_ascii_case(".exe") => &app[..i],
        _ => app,
    };
    // A packaged app's family name carries a publisher hash after `_`.
    let app = app.split('_').next().unwrap_or(app);
    let last = app.rsplit('.').next().unwrap_or(app);
    let key = if last.is_empty() { app } else { last };
    if key.is_empty() {
        "player".into()
    } else {
        key.to_ascii_lowercase()
    }
}

/// What to call the player: a known app by its usual name, else its key
/// with a capital.
pub fn app_name(key: &str) -> String {
    let known = [
        ("spotify", "Spotify"),
        ("spotifymusic", "Spotify"),
        ("chrome", "Chrome"),
        ("msedge", "Edge"),
        ("firefox", "Firefox"),
        ("zunemusic", "Media Player"),
        ("vlc", "VLC"),
        ("foobar2000", "foobar2000"),
        ("musicbee", "MusicBee"),
        ("itunes", "iTunes"),
        ("applemusic", "Apple Music"),
    ];
    if let Some((_, name)) = known.iter().find(|(k, _)| *k == key) {
        return (*name).to_string();
    }
    let mut c = key.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => key.to_string(),
    }
}

/// `MediaPlaybackAutoRepeatMode` (0 none, 1 track, 2 list) as the
/// `LoopStatus` Tannoy uses everywhere.
pub fn loop_status(mode: i32) -> Option<&'static str> {
    match mode {
        0 => Some("None"),
        1 => Some("Track"),
        2 => Some("Playlist"),
        _ => None,
    }
}

/// A `LoopStatus` as `MediaPlaybackAutoRepeatMode`.
pub fn repeat_mode(status: &str) -> i32 {
    match status {
        "Track" => 1,
        "Playlist" => 2,
        _ => 0,
    }
}

/// The key the cover of one track is cached under: SMTC hands over the
/// image itself, not a URL.
pub fn art_key(aumid: &str, title: &str, artist: &str, album: &str) -> String {
    format!("smtc:{aumid}\u{1f}{title}\u{1f}{artist}\u{1f}{album}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_from_app_ids() {
        assert_eq!(player_key("Spotify.exe"), "spotify");
        assert_eq!(player_key("Chrome"), "chrome");
        assert_eq!(player_key("MSEdge"), "msedge");
        assert_eq!(
            player_key("Microsoft.ZuneMusic_8wekyb3d8bbwe!Microsoft.ZuneMusic"),
            "zunemusic"
        );
        assert_eq!(
            player_key("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify"),
            "spotify"
        );
        assert_eq!(player_key(r"C:\Program Files\VideoLAN\VLC\vlc.exe"), "vlc");
        assert_eq!(player_key("308046B0AF4A39CB"), "308046b0af4a39cb");
        assert_eq!(player_key(""), "player");
    }

    #[test]
    fn names() {
        assert_eq!(app_name("spotify"), "Spotify");
        assert_eq!(app_name("msedge"), "Edge");
        assert_eq!(app_name("tidal"), "Tidal");
    }

    #[test]
    fn times() {
        assert_eq!(ticks_to_us(20_000_000), 2_000_000);
        assert_eq!(ticks_to_us(-5), 0);
        assert_eq!(us_to_ticks(1_500_000), 15_000_000);
        assert_eq!(unix_seconds(0), None);
        // 2026-12-01T00:00:00Z
        assert_eq!(
            unix_seconds(116_444_736_000_000_000 + 1_796_083_200 * 10_000_000),
            Some(1_796_083_200.0)
        );
    }

    #[test]
    fn repeat_modes() {
        for s in ["None", "Track", "Playlist"] {
            assert_eq!(loop_status(repeat_mode(s)), Some(s));
        }
        assert_eq!(loop_status(7), None);
    }
}
