//! The Linux desktop around the bar: do not disturb from swaync, dunst or
//! mako (from their signals), screen shares from Hyprland's event socket,
//! and the signal that makes waybar's image module read the cover again.
//! Tannoy reads these and changes nothing outside itself.

use crate::daemon::{self, Shared};
use crate::dbus;
use anyhow::{Result, anyhow};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, ErrorKind};
use std::os::unix::net::UnixStream;
use std::time::Duration;
use tannoy_core::screencast::{self, Shares};
use tannoy_core::state::Model;
use tannoy_core::{dnd, paths};
use zbus::message::Type as MsgType;
use zbus::{Connection, MatchRule, OwnedVariant};

/// Do not disturb as the desktop has it now, for the daemon's first
/// snapshot, and whether that is known: a notification daemon that does not
/// answer counts as on until it does.
pub fn dnd_at_start(conn: &Connection, mako_mode: &str) -> (bool, bool) {
    match dbus::read_dnd(conn, mako_mode) {
        Ok(found) => (found.is_some_and(|(_, on)| on), true),
        Err(dbus::NoAnswer) => (true, false),
    }
}

/// Starts the do not disturb and screen share watchers.
pub fn watch(d: &Shared, conn: &Connection, shares: Resumed, dnd_known: bool) {
    keep(d, conn, "do not disturb", watch_dnd);
    keep(d, conn, "dunst", watch_dunst);
    keep(d, conn, "mako", watch_mako);
    if !dnd_known {
        let (d, conn) = (d.clone(), conn.clone());
        std::thread::spawn(move || reread_dnd(&d, &conn));
    }
    let d = d.clone();
    std::thread::spawn(move || watch_screencast(d, shares));
}

/// Keeps a watcher alive: if its stream ends, it starts again. If the bus
/// itself is gone (the session ended), the daemon exits instead of retrying
/// forever; the next session's bar starts a new one.
pub fn keep(
    d: &Shared,
    conn: &Connection,
    name: &'static str,
    f: fn(Shared, Connection) -> Result<()>,
) {
    let d = d.clone();
    let conn = conn.clone();
    std::thread::spawn(move || {
        loop {
            if let Err(e) = f(d.clone(), conn.clone()) {
                eprintln!("tannoy: {name} watcher: {e:#}");
            }
            if !dbus::bus_alive(&conn) {
                eprintln!("tannoy: the session bus is gone");
                daemon::retire(&mut d.lock());
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    });
}

/// A bus name that is not a player gained or lost its owner: a
/// notification daemon may have started or stopped.
pub fn name_changed(d: &Shared, conn: &Connection, name: &str, owned: bool) {
    if name != dbus::SWAYNC && name != dnd::NOTIFICATIONS {
        return;
    }
    let d = d.clone();
    let conn = conn.clone();
    std::thread::spawn(move || {
        if owned {
            std::thread::sleep(Duration::from_millis(300));
        }
        reread_dnd(&d, &conn);
    });
}

/// swaync's do not disturb, from its Subscribe signals.
fn watch_dnd(d: Shared, conn: Connection) -> Result<()> {
    let r = MatchRule::builder()
        .msg_type(MsgType::Signal)
        .interface(dbus::SWAYNC)
        .path(dbus::SWAYNC_PATH)
        .build()?;
    for msg in dbus::signals(&conn, r, 64)? {
        let Ok(msg) = msg else { continue };
        let header = msg.header();
        let member = header.member().map(|m| m.to_string()).unwrap_or_default();
        // SubscribeV2 is (count, dnd, cc_open, inhibited); Subscribe drops
        // the last.
        let args = match member.as_str() {
            "SubscribeV2" => msg
                .body()
                .deserialize::<(u32, bool, bool, bool)>()
                .ok()
                .map(|(n, d, c, i)| vec![n.into(), d.into(), c.into(), i.into()]),
            "Subscribe" => msg
                .body()
                .deserialize::<(u32, bool, bool)>()
                .ok()
                .map(|(n, d, c)| vec![n.into(), d.into(), c.into()]),
            _ => None,
        };
        let dnd = args.and_then(|a| tannoy_core::swaync::dnd_from_signal(&member, &a));
        if let Some(dnd) = dnd {
            set_dnd(&d, dnd);
        }
    }
    Err(anyhow!("the session bus closed"))
}

/// dunst's pause or mako's modes, from PropertiesChanged on `path`. mako
/// sends only the name of what changed, so its modes are read again on a
/// helper thread, never while this stream waits.
fn watch_notifier(d: Shared, conn: Connection, path: &str) -> Result<()> {
    let r = MatchRule::builder()
        .msg_type(MsgType::Signal)
        .interface("org.freedesktop.DBus.Properties")
        .member("PropertiesChanged")
        .path(path.to_string())
        .build()?;
    for msg in dbus::signals(&conn, r, 64)? {
        let Ok(msg) = msg else { continue };
        let Ok((iface, changed, invalidated)) =
            msg.body()
                .deserialize::<(String, HashMap<String, OwnedVariant>, Vec<String>)>()
        else {
            continue;
        };
        let props = dbus::props(&changed);
        if let Some(paused) = dnd::dunst_paused(&iface, &props) {
            set_dnd(&d, paused);
        } else if dnd::mako_modes_changed(&iface, &props, &invalidated) {
            let d = d.clone();
            let conn = conn.clone();
            std::thread::spawn(move || {
                reread_dnd(&d, &conn);
            });
        }
    }
    Err(anyhow!("the session bus closed"))
}

fn watch_dunst(d: Shared, conn: Connection) -> Result<()> {
    watch_notifier(d, conn, dnd::DUNST_PATH)
}

fn watch_mako(d: Shared, conn: Connection) -> Result<()> {
    watch_notifier(d, conn, dnd::MAKO_PATH)
}

fn set_dnd(d: &Shared, dnd: bool) {
    let mut st = d.lock();
    if st.m.set_dnd(dnd) {
        daemon::refresh(d, &mut st);
    }
}

/// Reads do not disturb from whichever notification daemon runs. One that
/// does not answer leaves it as it was, and is asked again a few times. Call
/// it on a helper thread.
pub fn reread_dnd(d: &Shared, conn: &Connection) {
    for wait in [0, 2, 10, 30] {
        std::thread::sleep(Duration::from_secs(wait));
        let mode = d.lock().m.cfg.dnd.mako_mode.clone();
        if let Ok(found) = dbus::read_dnd(conn, &mode) {
            return set_dnd(d, found.is_some_and(|(_, on)| on));
        }
    }
    eprintln!("tannoy: the notification daemon does not answer; do not disturb stays as it was");
}

/// The share the last daemon saw, when it was still running: which Hyprland
/// it was under. Kept in the runtime directory, so a restart or an upgrade in
/// the middle of a share does not show titles in it.
pub struct Resumed(Option<String>);

pub fn shares_at_start(m: &mut Model) -> Resumed {
    let saved = std::fs::read_to_string(paths::share_file())
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    // Only if that Hyprland is still there.
    let alive = saved.filter(|i| {
        screencast::sockets()
            .iter()
            .any(|s| screencast::instance(s) == *i && UnixStream::connect(s).is_ok())
    });
    m.set_sharing(alive.is_some(), false);
    Resumed(alive)
}

/// Remembers (or forgets) that a share runs, for the next daemon.
fn save_share(instance: Option<&str>) {
    let file = paths::share_file();
    let _ = match instance {
        Some(i) => std::fs::write(file, format!("{i}\n")),
        None => std::fs::remove_file(file),
    };
}

/// Tells the model what the shares came to: titles hide while one runs, as
/// they do for do not disturb.
fn apply_shares(d: &Shared, shares: &Shares, instance: &str) {
    let mut st = d.lock();
    if st.m.sharing != shares.sharing() {
        save_share(shares.sharing().then_some(instance));
    }
    if st.m.set_sharing(shares.sharing(), shares.probing()) {
        daemon::refresh(d, &mut st);
    }
}

fn share_watch(d: &Shared, on: bool) {
    let mut st = d.lock();
    if st.m.set_share_watch(on) {
        daemon::refresh(d, &mut st);
    }
}

/// Screen shares from Hyprland's event socket. With no Hyprland this sleeps
/// until one starts; when one goes away it looks for the next, since the
/// daemon outlives it.
fn watch_screencast(d: Shared, Resumed(resumed): Resumed) {
    let open = || {
        screencast::sockets()
            .into_iter()
            .find_map(|p| Some((screencast::instance(&p), UnixStream::connect(&p).ok()?)))
    };
    let mut running = resumed;
    loop {
        if let Some((instance, stream)) = open() {
            // Cut off from the same Hyprland in the middle of a share: its
            // end may have been missed. Another one starts with none.
            let shares = if running.as_deref() == Some(&instance) {
                Shares::resume(tannoy_core::now())
            } else {
                Shares::default()
            };
            apply_shares(&d, &shares, &instance);
            share_watch(&d, true);
            let shares = read_shares(&d, stream, shares, &instance);
            running = shares.sharing().then_some(instance);
            share_watch(&d, false);
            std::thread::sleep(Duration::from_secs(1));
            continue;
        }
        // Hyprland is gone, and the share with it.
        if running.take().is_some() {
            apply_shares(&d, &Shares::default(), "");
        }
        let Some(dir) = screencast::hypr_dir() else {
            return;
        };
        if !crate::watch::wait_for_child(&dir, || open().is_some()) {
            return;
        }
        // A new one makes its directory a moment before its socket.
        for _ in 0..20 {
            if open().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }
}

/// Reads one event socket until it ends. Lines are bytes: Hyprland cuts long
/// ones (window titles) at 1024 bytes, in the middle of a character or not.
fn read_shares(d: &Shared, stream: UnixStream, mut shares: Shares, instance: &str) -> Shares {
    let mut reader = BufReader::new(stream);
    let mut line = vec![];
    loop {
        let now = tannoy_core::now();
        let wait = shares
            .deadline()
            .map(|t| Duration::from_secs_f64((t - now).clamp(0.001, 60.0)));
        if reader.get_ref().set_read_timeout(wait).is_err() {
            return shares;
        }
        // What was read of a line before the timeout stays in `line`.
        match reader.read_until(b'\n', &mut line) {
            Ok(0) => return shares,
            Ok(_) => {
                shares.apply(&String::from_utf8_lossy(&line), tannoy_core::now());
                line.clear();
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(_) => return shares,
        }
        shares.tick(tannoy_core::now());
        apply_shares(d, &shares, instance);
    }
}

/// Sends `SIGRTMIN+n` to every waybar of this user that handles it, so
/// its image module runs `tannoy art` again.
pub fn signal_waybar(n: u8) {
    if n == 0 {
        return;
    }
    let sig = libc::SIGRTMIN() + n as i32;
    let uid = unsafe { libc::getuid() };
    for (pid, status) in tannoy_core::proc::find(std::path::Path::new("/proc"), "waybar", uid) {
        if tannoy_core::proc::catches(&status, sig) {
            unsafe {
                libc::kill(pid, sig);
            }
        }
    }
}
