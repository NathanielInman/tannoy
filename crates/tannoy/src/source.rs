//! Where players come from. On Linux that is MPRIS on the session bus
//! (`mpris.rs`); on Windows, the system media transport controls
//! (`smtc.rs`); on macOS, Music and Spotify (`macos.rs`). The daemon keeps
//! the model, the socket and the bar; a source finds the players, reports
//! what they do, and carries out the controls the user asks for.
//!
//! A source reports from its own threads, never while the daemon's lock
//! is waited on by a stream, and every call it makes to a player gives up
//! after 3 seconds.

use crate::daemon::Shared;
use anyhow::Result;
#[cfg(not(target_os = "linux"))]
use std::sync::Arc;
use std::thread::JoinHandle;
use tannoy_core::model::Player;

/// One thing the user asked the active player to do. The daemon has
/// already checked that the player says it can.
#[derive(Debug, Clone, PartialEq)]
pub enum Control {
    PlayPause,
    Next,
    Previous,
    /// Bring the player's window forward.
    Raise,
    Shuffle(bool),
    /// `None`, `Track` or `Playlist`.
    Loop(&'static str),
    /// Move to `target` microseconds (already clamped to the track).
    /// `current` is where the player is now, for a source that can only
    /// seek relative to it.
    Position {
        target: i64,
        current: u64,
    },
}

pub trait Source: Send + Sync {
    /// What `tannoy doctor` calls it.
    fn name(&self) -> &'static str;

    /// Starts the watchers. They report into `d` for as long as the daemon
    /// runs.
    fn watch(&self, d: &Shared);

    /// Reads every player that is not tracked yet. The daemon joins the
    /// first scan's handles before it answers commands.
    fn scan(&self, d: &Shared) -> Vec<JoinHandle<()>>;

    /// The player's position now, in microseconds. Read about once a second
    /// while the drawer is open and before a relative seek, never otherwise.
    fn position(&self, p: &Player) -> Result<i64>;

    fn control(&self, p: &Player, c: Control) -> Result<()>;
}

// Linux builds its MPRIS source in the daemon, which shares the bus
// connection with the do not disturb watchers.

/// This platform's source.
#[cfg(windows)]
pub fn native() -> Result<Arc<dyn Source>> {
    Ok(Arc::new(crate::smtc::Smtc::new()))
}

/// This platform's source.
#[cfg(target_os = "macos")]
pub fn native() -> Result<Arc<dyn Source>> {
    Ok(Arc::new(crate::macos::Apps::new()))
}
