//! The Linux source: every MPRIS player on the session bus.
//!
//! Nothing here polls for metadata. Players announce changes with
//! PropertiesChanged, come and go with NameOwnerChanged, and report jumps
//! with Seeked. The one thing MPRIS never signals is the position, which
//! the daemon asks for through [`Source::position`] while the drawer is
//! open. Every D-Bus call runs on a helper thread or a client's connection
//! thread, never under the lock that feeds the bar.

use crate::daemon::{self, Shared};
use crate::dbus;
use crate::source::{Control, Source};
use anyhow::{Result, anyhow};
use std::collections::HashMap;
use tannoy_core::model::Player;
use tannoy_core::mpris::{self, PATH, PLAYER_IFACE, ROOT_IFACE};
use tannoy_core::state::Next;
use zbus::message::Type as MsgType;
use zbus::{Connection, MatchRule, OwnedVariant};

pub struct Mpris {
    conn: Connection,
}

impl Mpris {
    pub fn connect() -> Result<Mpris> {
        Ok(Mpris {
            conn: dbus::connect()?,
        })
    }

    /// The session bus connection, shared with the desktop watchers.
    pub fn conn(&self) -> &Connection {
        &self.conn
    }
}

impl Source for Mpris {
    fn name(&self) -> &'static str {
        "MPRIS on the session bus"
    }

    fn watch(&self, d: &Shared) {
        crate::desktop::keep(d, &self.conn, "player", watch_names);
        crate::desktop::keep(d, &self.conn, "properties", watch_properties);
        crate::desktop::keep(d, &self.conn, "seek", watch_seeked);
    }

    fn scan(&self, d: &Shared) -> Vec<std::thread::JoinHandle<()>> {
        let names = dbus::list_players(&self.conn).unwrap_or_default();
        let known: Vec<String> = {
            let m = &d.lock().m;
            let loaded = m.players.keys().filter(|b| m.is_loaded(b));
            loaded.cloned().collect()
        };
        names
            .into_iter()
            .filter(|n| !known.contains(n))
            .map(|n| load(d.clone(), self.conn.clone(), n))
            .collect()
    }

    fn position(&self, p: &Player) -> Result<i64> {
        dbus::position(&self.conn, &p.bus)
    }

    fn control(&self, p: &Player, c: Control) -> Result<()> {
        let (conn, bus) = (&self.conn, p.bus.as_str());
        match c {
            Control::PlayPause => dbus::player_call(conn, bus, "PlayPause"),
            Control::Next => dbus::player_call(conn, bus, "Next"),
            Control::Previous => dbus::player_call(conn, bus, "Previous"),
            Control::Raise => dbus::raise(conn, bus),
            Control::Shuffle(on) => dbus::set_player_prop(conn, bus, "Shuffle", on.into()),
            Control::Loop(status) => dbus::set_player_prop(conn, bus, "LoopStatus", status.into()),
            Control::Position { target, current } => {
                if valid_track_id(&p.track.id) {
                    dbus::set_position(conn, bus, &p.track.id, target)
                } else {
                    let current = i64::try_from(current).unwrap_or(i64::MAX);
                    dbus::seek(conn, bus, target.saturating_sub(current))
                }
            }
        }
    }
}

/// A usable `mpris:trackid` for SetPosition.
fn valid_track_id(id: &str) -> bool {
    id.starts_with('/') && id != "/org/mpris/MediaPlayer2/TrackList/NoTrack"
}

/// How often a read is repeated at once because the player changed while it
/// answered; the last one is applied whatever happened meanwhile.
const REREADS: u32 = 5;
/// When a player that did not answer is tried again. After that, when it next
/// says something.
const RETRIES: [u64; 4] = [2, 5, 15, 60];

/// Starts tracking a player: maps its unique name, then reads both MPRIS
/// interfaces, all on a helper thread. One read of a player runs at a time;
/// asking again meanwhile makes it read once more.
fn load(d: Shared, conn: Connection, bus: String) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        if read(&d, &conn, &bus) == Next::Failed && d.lock().m.plan_retries(&bus) {
            // Not on this thread: the first scan waits for it.
            std::thread::spawn(move || {
                let answered = RETRIES.into_iter().any(|secs| {
                    std::thread::sleep(std::time::Duration::from_secs(secs));
                    d.lock().m.is_loaded(&bus) || read(&d, &conn, &bus) != Next::Failed
                });
                d.lock().m.retries_done(&bus);
                if !answered {
                    eprintln!("tannoy: {bus} does not answer");
                }
            });
        }
    })
}

/// Reads a player until the answer is current, or it does not answer.
fn read(d: &Shared, conn: &Connection, bus: &str) -> Next {
    for attempt in 0..=REREADS {
        if attempt > 1 {
            std::thread::sleep(std::time::Duration::from_millis(50 << attempt));
        }
        match read_once(d, conn, bus, attempt == REREADS) {
            Next::Again => {}
            other => return other,
        }
    }
    Next::Done
}

fn read_once(d: &Shared, conn: &Connection, bus: &str, force: bool) -> Next {
    let Some(began) = d.lock().m.begin_load(bus) else {
        return Next::Done;
    };
    // A player that goes away while this asks must not come back with the
    // answer; `began` is how the model tells.
    let Some(owner) = dbus::name_owner(conn, bus) else {
        return d.lock().m.cancel_load(bus);
    };
    {
        let m = &mut d.lock().m;
        if !m.track(bus, &owner, began) {
            return m.cancel_load(bus);
        }
    }
    // The player's own state last, so that nothing else is waited for
    // between its answer and using it.
    let root = dbus::get_all(conn, bus, ROOT_IFACE);
    let asked = d.lock().m.generation(bus);
    let player = dbus::get_all(conn, bus, PLAYER_IFACE);
    if let Err(e) = &player {
        eprintln!("tannoy: reading {bus}: {e:#}");
    }
    let mut st = d.lock();
    let next = st.m.loaded(
        bus,
        player.as_ref().ok(),
        root.as_ref().ok(),
        asked,
        force,
        tannoy_core::now(),
    );
    daemon::refresh(d, &mut st);
    next
}

fn rule(iface: &str, member: &str, path: &str) -> Result<MatchRule<'static>> {
    Ok(MatchRule::builder()
        .msg_type(MsgType::Signal)
        .interface(iface.to_string())
        .member(member.to_string())
        .path(path.to_string())
        .build()?)
}

/// Players appearing and leaving, and notification daemons starting or
/// stopping.
fn watch_names(d: Shared, conn: Connection) -> Result<()> {
    let r = rule(
        "org.freedesktop.DBus",
        "NameOwnerChanged",
        "/org/freedesktop/DBus",
    )?;
    for msg in dbus::signals(&conn, r, 256)? {
        let Ok(msg) = msg else { continue };
        let Ok((name, old, new)) = msg.body().deserialize::<(String, String, String)>() else {
            continue;
        };
        if mpris::is_player_bus(&name) {
            if !old.is_empty() {
                daemon::forget(&d, &name);
            }
            if !new.is_empty() {
                load(d.clone(), conn.clone(), name);
            }
        } else {
            crate::desktop::name_changed(&d, &conn, &name, !new.is_empty());
        }
    }
    Err(anyhow!("the session bus closed"))
}

/// Metadata, status and capability changes.
fn watch_properties(d: Shared, conn: Connection) -> Result<()> {
    let r = rule("org.freedesktop.DBus.Properties", "PropertiesChanged", PATH)?;
    for msg in dbus::signals(&conn, r, 256)? {
        let Ok(msg) = msg else { continue };
        let header = msg.header();
        let Some(sender) = header.sender().map(|s| s.to_string()) else {
            continue;
        };
        let Ok((iface, changed, invalidated)) =
            msg.body()
                .deserialize::<(String, HashMap<String, OwnedVariant>, Vec<String>)>()
        else {
            continue;
        };
        let props = dbus::props(&changed);
        let mut st = d.lock();
        let buses = st.m.properties(&sender, &iface, &props, tannoy_core::now());
        if buses.is_empty() {
            continue;
        }
        daemon::refresh(&d, &mut st);
        // A player may announce a change without the new value, or be one
        // that did not answer before; read it.
        let reread: Vec<String> = buses
            .into_iter()
            .filter(|b| (iface == PLAYER_IFACE && !invalidated.is_empty()) || !st.m.is_loaded(b))
            .collect();
        drop(st);
        for bus in reread {
            load(d.clone(), conn.clone(), bus);
        }
    }
    Err(anyhow!("the session bus closed"))
}

/// Jumps in position (the player's own scrub bar, or ours).
fn watch_seeked(d: Shared, conn: Connection) -> Result<()> {
    let r = rule(PLAYER_IFACE, "Seeked", PATH)?;
    for msg in dbus::signals(&conn, r, 64)? {
        let Ok(msg) = msg else { continue };
        let header = msg.header();
        let Some(sender) = header.sender().map(|s| s.to_string()) else {
            continue;
        };
        let Ok((pos,)) = msg.body().deserialize::<(i64,)>() else {
            continue;
        };
        let mut st = d.lock();
        if st.m.seeked(&sender, pos, tannoy_core::now()) {
            daemon::refresh(&d, &mut st);
        }
    }
    Err(anyhow!("the session bus closed"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn track_ids() {
        assert!(valid_track_id(
            "/org/chromium/MediaPlayer2/TrackList/Track62E6C8AAB7C2EEA1334E85716070335A"
        ));
        assert!(!valid_track_id("/org/mpris/MediaPlayer2/TrackList/NoTrack"));
        assert!(!valid_track_id(""));
    }
}
