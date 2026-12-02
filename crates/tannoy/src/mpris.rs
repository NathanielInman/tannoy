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
        let known: Vec<String> = d.lock().m.players.keys().cloned().collect();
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
                    dbus::seek(conn, bus, target - current as i64)
                }
            }
        }
    }
}

/// A usable `mpris:trackid` for SetPosition.
fn valid_track_id(id: &str) -> bool {
    id.starts_with('/') && id != "/org/mpris/MediaPlayer2/TrackList/NoTrack"
}

/// Starts tracking a player: maps its unique name, then reads both MPRIS
/// interfaces on this helper thread.
fn load(d: Shared, conn: Connection, bus: String) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        // Skip the bus calls for a player the config ignores.
        if d.lock().m.cfg.ignored(mpris::suffix(&bus)) {
            return;
        }
        let Some(owner) = dbus::name_owner(&conn, &bus) else {
            return;
        };
        if !d.lock().m.track(&bus, &owner) {
            return;
        }
        let player = dbus::get_all(&conn, &bus, PLAYER_IFACE);
        let root = dbus::get_all(&conn, &bus, ROOT_IFACE);
        if let Err(e) = &player {
            eprintln!("tannoy: reading {bus}: {e:#}");
        }
        let mut st = d.lock();
        st.m.loaded(
            &bus,
            player.as_ref().ok(),
            root.as_ref().ok(),
            tannoy_core::now(),
        );
        daemon::refresh(&d, &mut st);
    })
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
        let Some(bus) = st.m.properties(&sender, &iface, &props, tannoy_core::now()) else {
            continue;
        };
        daemon::refresh(&d, &mut st);
        drop(st);
        // A player may announce a change without the new value; read it.
        if iface == PLAYER_IFACE && !invalidated.is_empty() {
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
