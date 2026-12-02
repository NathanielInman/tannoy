//! Everything Tannoy knows that is not D-Bus or drawing: where files live,
//! the config, the model, MPRIS parsing, the player pick, cover art, the
//! socket protocol, the waybar reader and Hyprland's screen-share events.

pub mod art;
pub mod audio;
pub mod bar;
pub mod config;
pub mod dnd;
pub mod macos;
pub mod model;
pub mod mpris;
pub mod paths;
pub mod pick;
pub mod proc;
pub mod protocol;
pub mod screencast;
pub mod smtc;
pub mod state;
pub mod swaync;
pub mod text;
pub mod transport;
pub mod waybar;

pub use bar_anchor::{Anchor, Edge};

/// This build: the version, and the commit it was built from when known.
/// The daemon, the drawer and the CLI each report theirs, so `tannoy doctor`
/// can tell when one was left behind by an install.
pub fn version() -> String {
    match env!("TANNOY_COMMIT") {
        "" => env!("CARGO_PKG_VERSION").into(),
        commit => format!("{} ({commit})", env!("CARGO_PKG_VERSION")),
    }
}

/// Unix time in seconds.
pub fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or_default()
}
