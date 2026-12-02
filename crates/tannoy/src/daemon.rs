//! The daemon: keeps the snapshot of every player the platform's
//! [`Source`] reports, serves the socket, feeds the bar module, caches cover
//! art, and starts the drawer the first time it is asked for.
//!
//! Nothing here polls for metadata: the source reports changes as they
//! happen. The one thing players never announce is the position, so the
//! daemon reads it about once a second while the drawer is open, and never
//! otherwise. Every call to a player and every download runs on a helper
//! thread or a client's connection thread, never under the lock that feeds
//! the bar.

use crate::source::{Control, Source};
use anyhow::{Result, anyhow};
use std::io::{BufRead, BufReader, Write};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tannoy_core::config::Config;
use tannoy_core::model::Player;
use tannoy_core::protocol::{Event, Reply, Request, Session, SubKind};
use tannoy_core::state::{Effect, Model};
use tannoy_core::transport::{Auth, Listener, Stream};
use tannoy_core::{art, mpris, paths, text};

/// Cover fetches running at once. One stuck on a mount that hangs costs its
/// thread until the mount answers; this is how many it may cost.
const ART_FETCHES: u32 = 4;

/// How often the position is read while the drawer is open.
const POSITION_EVERY: Duration = Duration::from_secs(1);

pub(crate) struct State {
    /// Players, pick, do not disturb, config and art: everything that is
    /// not a connection, kept testable in tannoy-core.
    pub m: Model,
    visible: bool,
    /// The first scan of the bus is done; commands wait for it.
    ready: bool,
    boards: Vec<Sub>,
    bars: Vec<Sub>,
    /// A show the drawer has not received yet because it is still starting.
    pending: Option<Event>,
    board_started: Option<Instant>,
    position_busy: bool,
    fetching: u32,
    /// Names the next subscriber.
    next_sub: u64,
}

pub struct Daemon {
    state: Mutex<State>,
    cv: Condvar,
    source: Arc<dyn Source>,
    /// The session bus, for do not disturb.
    #[cfg(target_os = "linux")]
    bus: zbus::Connection,
}

pub(crate) type Shared = Arc<Daemon>;

impl Daemon {
    pub(crate) fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn send_line(s: &mut Stream, line: &str) -> bool {
    s.write_all(line.as_bytes())
        .and_then(|_| s.write_all(b"\n"))
        .and_then(|_| s.flush())
        .is_ok()
}

/// Lines a subscriber may fall behind by before it counts as stuck.
const SUB_QUEUE: usize = 64;

/// A bar or drawer subscription. Its own thread writes to the socket, so a
/// reader that stops reading never holds up the state lock (and with it
/// every other bar and the drawer).
struct Sub {
    id: u64,
    /// The build it said it is.
    version: Option<String>,
    tx: std::sync::mpsc::SyncSender<String>,
    writer: std::thread::JoinHandle<()>,
}

impl Sub {
    fn new(id: u64, version: Option<String>, mut s: Stream) -> Sub {
        let (tx, rx) = std::sync::mpsc::sync_channel::<String>(SUB_QUEUE);
        let writer = std::thread::spawn(move || {
            for line in rx {
                if !send_line(&mut s, &line) {
                    break;
                }
            }
            // The thread that reads from it holds it open too; this is what
            // tells both ends that it is over.
            let _ = s.shutdown(std::net::Shutdown::Both);
        });
        Sub {
            id,
            version,
            tx,
            writer,
        }
    }

    /// Queues a line; false when the subscriber is gone or stuck.
    fn send(&self, line: &str) -> bool {
        self.tx.try_send(line.to_string()).is_ok()
    }

    /// Waits until everything queued is written, or the socket gave up.
    fn finish(self) {
        let Sub { tx, writer, .. } = self;
        drop(tx);
        let _ = writer.join();
    }
}

/// Queues a line for every subscriber and drops the ones that went away or
/// fell too far behind (their socket closes; a bar reconnects). Returns how
/// many took it.
fn broadcast(subs: &mut Vec<Sub>, line: &str) -> usize {
    subs.retain(|s| s.send(line));
    subs.len()
}

fn event_line(e: &Event) -> String {
    serde_json::to_string(e).unwrap_or_default()
}

fn load_pick() -> Option<String> {
    let text = std::fs::read_to_string(paths::state_file()).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    v.get("picked")?.as_str().map(String::from)
}

fn save_pick(picked: Option<&str>) {
    let _ = paths::private_dir(&paths::state_dir());
    let body = serde_json::json!({ "picked": picked });
    let _ = std::fs::write(paths::state_file(), format!("{body}\n"));
}

/// Tells the drawer to exit and exits: a restart, or an upgrade replaced
/// this binary. Bars see their stream end and start the new daemon.
pub(crate) fn retire(st: &mut State) -> ! {
    let quit = event_line(&Event::Quit);
    for b in std::mem::take(&mut st.boards) {
        b.send(&quit);
        b.finish();
    }
    eprintln!("tannoy: exiting");
    std::process::exit(0)
}

/// Recomputes the snapshot and pushes whatever changed: the bar line to bar
/// subscribers, the snapshot to the drawer, a signal to waybar when the art
/// path changed.
///
/// An upgrade that replaced this binary is noticed here, on the next thing
/// that happens, and the old daemon retires instead of serving old code.
pub(crate) fn refresh(d: &Shared, st: &mut State) {
    if paths::exe_replaced() {
        retire(st);
    }
    let dir = paths::art_dir();
    let effects = st.m.refresh(tannoy_core::now(), |url| {
        art::cached(&dir, url).map(|p| p.display().to_string())
    });
    for e in effects {
        match e {
            Effect::FetchArt { url, seq } => {
                if st.fetching < ART_FETCHES {
                    st.fetching += 1;
                    fetch_art(d.clone(), url, seq, st.m.cfg.art.timeout);
                } else {
                    eprintln!("tannoy: no art: {ART_FETCHES} fetches are stuck");
                }
            }
            Effect::Bar(line) => {
                broadcast(&mut st.bars, &line);
            }
            Effect::SignalWaybar => {
                #[cfg(target_os = "linux")]
                {
                    let n = st.m.cfg.art.signal;
                    std::thread::spawn(move || crate::desktop::signal_waybar(n));
                }
            }
        }
    }
    let ev = event_line(&Event::Snapshot {
        snapshot: Box::new(st.m.snap.clone()),
    });
    broadcast(&mut st.boards, &ev);
}

/// Copies or downloads the art on a helper thread. A local file may be
/// announced a moment before the player finishes writing it, so those get
/// a few tries.
fn fetch_art(d: Shared, url: String, seq: u64, timeout: u64) {
    std::thread::spawn(move || {
        let local = matches!(art::source(&url), Some(art::Source::File(_)));
        let tries = if local { 4 } else { 1 };
        let mut result = Err(anyhow!("not tried"));
        for i in 0..tries {
            if i > 0 {
                std::thread::sleep(Duration::from_millis(300));
            }
            result = art::fetch(&paths::art_dir(), &url, Duration::from_secs(timeout.max(1)));
            if result.is_ok() {
                break;
            }
        }
        if let Err(e) = &result {
            eprintln!("tannoy: no art from {}: {e:#}", text::short(&url));
        }
        let mut st = d.lock();
        st.fetching -= 1;
        if st
            .m
            .art_fetched(seq, result.ok().map(|p| p.display().to_string()))
        {
            refresh(&d, &mut st);
        }
    });
}

/// A player went away. Used by every source.
pub(crate) fn forget(d: &Shared, bus: &str) {
    let mut st = d.lock();
    if st.m.forget(bus) {
        refresh(d, &mut st);
    }
}

/// A source's full reading of one player (SMTC, macOS): applied, and the
/// bar and drawer told when it changed.
#[cfg(not(target_os = "linux"))]
pub(crate) fn put(d: &Shared, p: tannoy_core::model::Player) {
    let mut st = d.lock();
    if st.m.put(p, tannoy_core::now()) {
        refresh(d, &mut st);
    }
}

/// Reads the position about once a second while the drawer is open, and
/// sleeps until it opens otherwise.
fn ticker(d: Shared) {
    loop {
        let mut st = d.lock();
        while !st.visible {
            st = d.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        st =
            d.cv.wait_timeout(st, POSITION_EVERY)
                .map(|(g, _)| g)
                .unwrap_or_else(|e| e.into_inner().0);
        if st.visible
            && !st.position_busy
            && let Some(p) = st.m.snap.active_player().cloned()
        {
            st.position_busy = true;
            let d = d.clone();
            std::thread::spawn(move || {
                let pos = d.source.position(&p);
                let mut st = d.lock();
                st.position_busy = false;
                let track = (p.track.id.as_str(), p.track.title.as_str());
                if let Ok(pos) = pos
                    && st.m.position(&p.bus, Some(track), pos, tannoy_core::now())
                {
                    refresh(&d, &mut st);
                }
            });
        }
    }
}

/// Rereads the config after inotify saw it change. One save can arrive as
/// several events; only a config that really changed is applied. Only
/// Linux watches the config for now.
#[cfg(target_os = "linux")]
fn reload_config(d: &Shared) {
    let (cfg, err) = Config::load();
    let mut st = d.lock();
    if !st.m.reload(cfg, err) {
        return;
    }
    refresh(d, &mut st);
    let d2 = d.clone();
    std::thread::spawn(move || d2.source.scan(&d2));
    // `dnd.mako_mode` may have changed.
    #[cfg(target_os = "linux")]
    {
        let d3 = d.clone();
        std::thread::spawn(move || crate::desktop::reread_dnd(&d3, &d3.bus));
    }
}

/// Starts `tannoy-board`, preferring the one installed next to `tannoy`, in
/// the session the click came from.
fn spawn_board(session: Option<&Session>) {
    let exe = paths::exe();
    let local = exe
        .as_ref()
        .and_then(|e| e.parent())
        .map(|dir| dir.join("tannoy-board"))
        .filter(|p| p.exists());
    let bin = local
        .map(|p| p.into_os_string())
        .unwrap_or_else(|| "tannoy-board".into());
    let log = paths::board_log();
    let mut cmd = std::process::Command::new(&bin);
    cmd.stdin(std::process::Stdio::null());
    for (var, value) in session.map(Session::vars).into_iter().flatten() {
        match value {
            Some(v) => cmd.env(var, v),
            None => cmd.env_remove(var),
        };
    }
    // A development daemon's drawer leaves the installed ones alone.
    if let Some(dir) = std::env::var_os("TANNOY_RUNTIME_DIR").filter(|d| !d.is_empty()) {
        cmd.env(
            "BAR_ANCHOR_RUNTIME_DIR",
            std::path::PathBuf::from(dir).join("bar-anchor"),
        );
    }
    if let Ok(f) = paths::open_log(&log)
        && let Ok(f2) = f.try_clone()
    {
        cmd.stdout(f).stderr(f2);
    }
    match cmd.spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(e) => eprintln!("tannoy: cannot start {}: {e}", bin.to_string_lossy()),
    }
}

/// Delivers a show or toggle to the drawer, starting it when none is
/// connected.
fn to_board(st: &mut State, ev: Event, session: Option<Session>) {
    if broadcast(&mut st.boards, &event_line(&ev)) > 0 {
        return;
    }
    let show = match ev {
        Event::Toggle { anchor } | Event::Show { anchor } => Event::Show { anchor },
        other => other,
    };
    if matches!(show, Event::Hide) {
        return;
    }
    st.pending = Some(show);
    if st
        .board_started
        .is_none_or(|t| t.elapsed() > Duration::from_secs(5))
    {
        st.board_started = Some(Instant::now());
        spawn_board(session.as_ref());
    }
}

/// The active player, once the first scan is done.
fn active(d: &Shared) -> Result<Player> {
    let mut st = d.lock();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !st.ready {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        st =
            d.cv.wait_timeout(st, left)
                .map(|(g, _)| g)
                .unwrap_or_else(|e| e.into_inner().0);
    }
    st.m.snap
        .active_player()
        .cloned()
        .ok_or_else(|| anyhow!("no player is running"))
}

/// The player's position now, read fresh: it is only polled while the drawer
/// is open.
fn position_now(d: &Shared, p: &Player) -> u64 {
    d.source
        .position(p)
        .map(|x| x.max(0) as u64)
        .unwrap_or_else(|_| p.position_now(tannoy_core::now()))
}

/// Moves to `target` microseconds, clamped to the track.
fn seek_to(d: &Shared, p: &Player, current: u64, target: i64) -> Result<()> {
    if !p.can_seek {
        return Err(anyhow!("{} cannot seek this track", p.name));
    }
    let mut target = target.max(0);
    if let Some(len) = p.track.length {
        // Seeking past the end skips the track; stop just short of it.
        target = target.min(len.saturating_sub(1_000_000) as i64);
    }
    d.source.control(p, Control::Position { target, current })?;
    let mut st = d.lock();
    let track = (p.track.id.as_str(), p.track.title.as_str());
    st.m.position(&p.bus, Some(track), target, tannoy_core::now());
    refresh(d, &mut st);
    Ok(())
}

fn control(d: &Shared, req: Request) -> Result<()> {
    let p = active(d)?;
    // Until it answers, what it can do is unknown: say that instead of "no
    // next track". Play and pause go through either way.
    if !matches!(req, Request::PlayPause) && !d.lock().m.is_loaded(&p.bus) {
        return Err(anyhow!("{} is not answering", p.name));
    }
    let send = |c: Control| d.source.control(&p, c);
    match req {
        Request::PlayPause => send(Control::PlayPause),
        Request::Next if !p.can_go_next => Err(anyhow!("{} has no next track", p.name)),
        Request::Next => send(Control::Next),
        Request::Previous if !p.can_go_previous => Err(anyhow!("{} has no previous track", p.name)),
        Request::Previous => send(Control::Previous),
        Request::Raise if !p.can_raise => {
            Err(anyhow!("{} cannot bring its window forward", p.name))
        }
        Request::Raise => send(Control::Raise),
        Request::Shuffle { on } => {
            let Some(cur) = p.shuffle else {
                return Err(anyhow!("{} has no shuffle", p.name));
            };
            let on = on.unwrap_or(!cur);
            send(Control::Shuffle(on))
        }
        Request::Loop { status } => {
            if p.loop_status.is_none() {
                return Err(anyhow!("{} has no loop setting", p.name));
            }
            let next = match status.as_deref() {
                Some(s) => mpris::loop_status(s)
                    .ok_or_else(|| anyhow!("`{s}` is not none, track or playlist"))?,
                None => p.next_loop_status(),
            };
            send(Control::Loop(next))
        }
        Request::Seek { offset } => {
            let now = position_now(d, &p);
            let at = i64::try_from(now).unwrap_or(i64::MAX);
            seek_to(d, &p, now, at.saturating_add((offset * 1e6) as i64))
        }
        Request::SetPosition { position } => {
            let now = position_now(d, &p);
            seek_to(d, &p, now, (position * 1e6) as i64)
        }
        _ => Ok(()),
    }
}

/// Adds a subscriber and sends it where things stand. `None` when it is gone
/// already.
fn subscribe(d: &Shared, kind: SubKind, version: Option<String>, w: Stream) -> Option<u64> {
    let mut st = d.lock();
    st.next_sub += 1;
    let id = st.next_sub;
    let sub = Sub::new(id, version, w);
    match kind {
        SubKind::Board => {
            let mut ok = sub.send(&event_line(&Event::Snapshot {
                snapshot: Box::new(st.m.snap.clone()),
            }));
            if let Some(p) = st.pending.take() {
                ok &= sub.send(&event_line(&p));
            }
            ok.then(|| st.boards.push(sub))?;
        }
        SubKind::Bar => {
            let line = st.m.bar_line().to_string();
            (line.is_empty() || sub.send(&line)).then(|| st.bars.push(sub))?;
        }
    }
    Some(id)
}

/// A subscriber's connection ended. With the last drawer goes the reading of
/// positions for it.
fn unsubscribe(d: &Shared, id: u64) {
    let mut st = d.lock();
    st.bars.retain(|s| s.id != id);
    st.boards.retain(|s| s.id != id);
    if st.boards.is_empty() {
        st.visible = false;
    }
}

fn handle(d: Shared, auth: &Auth, stream: Stream) {
    let Ok(read_half) = stream.try_clone() else {
        return;
    };
    let mut writer = stream;
    let mut reader = BufReader::new(read_half);
    if !auth.check(&mut reader) {
        return;
    }
    let mut lines = reader.lines();
    while let Some(Ok(line)) = lines.next() {
        if line.trim().is_empty() {
            continue;
        }
        let req: Request = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                let _ = send_line(
                    &mut writer,
                    &serde_json::to_string(&Reply::err(format!("bad request: {e}")))
                        .unwrap_or_default(),
                );
                continue;
            }
        };
        let reply = match req {
            Request::Ping => Reply {
                version: Some(tannoy_core::version()),
                stale: paths::exe_replaced(),
                board: d.lock().boards.iter().find_map(|b| b.version.clone()),
                ..Reply::ok()
            },
            Request::Quit => {
                let _ = send_line(
                    &mut writer,
                    &serde_json::to_string(&Reply::ok()).unwrap_or_default(),
                );
                retire(&mut d.lock());
            }
            Request::Snapshot => Reply {
                snapshot: Some(Box::new(d.lock().m.snap.clone())),
                ..Reply::ok()
            },
            Request::Art => Reply {
                art: d.lock().m.art_line().map(String::from),
                ..Reply::ok()
            },
            Request::Subscribe { kind, version } => {
                let _ = writer.set_write_timeout(Some(Duration::from_secs(2)));
                let Some(id) = subscribe(&d, kind, version, writer) else {
                    return;
                };
                // It sends nothing more; this is how its end is noticed at
                // once instead of at the next line nobody reads.
                while let Some(Ok(_)) = lines.next() {}
                unsubscribe(&d, id);
                return;
            }
            Request::Toggle { anchor, session } => {
                to_board(&mut d.lock(), Event::Toggle { anchor }, session);
                Reply::ok()
            }
            Request::Show { anchor, session } => {
                to_board(&mut d.lock(), Event::Show { anchor }, session);
                Reply::ok()
            }
            Request::Hide => {
                let mut st = d.lock();
                st.pending = None;
                broadcast(&mut st.boards, &event_line(&Event::Hide));
                Reply::ok()
            }
            Request::BoardVisible { visible } => {
                let mut st = d.lock();
                st.visible = visible;
                d.cv.notify_all();
                Reply::ok()
            }
            Request::Pick { player } => {
                let mut st = d.lock();
                match st.m.pick(player.as_deref()) {
                    Ok(key) => {
                        save_pick(key.as_deref());
                        refresh(&d, &mut st);
                        Reply::ok()
                    }
                    Err(e) => Reply::err(e),
                }
            }
            req => match control(&d, req) {
                Ok(()) => Reply::ok(),
                Err(e) => Reply::err(format!("{e:#}")),
            },
        };
        if !send_line(
            &mut writer,
            &serde_json::to_string(&reply).unwrap_or_default(),
        ) {
            return;
        }
    }
}

pub fn run() -> Result<i32> {
    let listener = match Listener::bind() {
        Ok(l) => l,
        Err(e) if e.is::<tannoy_core::transport::AlreadyRunning>() => {
            eprintln!("tannoy: {e}");
            return Ok(tannoy_core::transport::ALREADY_RUNNING);
        }
        Err(e) => return Err(e),
    };
    #[cfg(target_os = "linux")]
    let (source, bus): (Arc<dyn Source>, _) = {
        let m = crate::mpris::Mpris::connect()?;
        let bus = m.conn().clone();
        (Arc::new(m), bus)
    };
    #[cfg(not(target_os = "linux"))]
    let source = crate::source::native()?;
    let (cfg, cfg_error) = Config::load();
    if let Some(e) = &cfg_error {
        eprintln!("tannoy: {e}");
    }
    #[cfg(target_os = "linux")]
    let (dnd, dnd_known) = crate::desktop::dnd_at_start(&bus, &cfg.dnd.mako_mode);
    // Do not disturb is read from Linux notification daemons only.
    #[cfg(not(target_os = "linux"))]
    let dnd = false;
    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
    let mut m = Model::new(cfg, cfg_error, load_pick(), dnd);
    // Before anything is shown: a share the last daemon saw still hides.
    #[cfg(target_os = "linux")]
    let shares = crate::desktop::shares_at_start(&mut m);
    let d: Shared = Arc::new(Daemon {
        state: Mutex::new(State {
            m,
            visible: false,
            ready: false,
            boards: vec![],
            bars: vec![],
            pending: None,
            board_started: None,
            position_busy: false,
            fetching: 0,
            next_sub: 0,
        }),
        cv: Condvar::new(),
        source,
        #[cfg(target_os = "linux")]
        bus,
    });
    // Watch first, then scan, so nothing that changes in between is lost.
    d.source.watch(&d);
    #[cfg(target_os = "linux")]
    crate::desktop::watch(&d, &d.bus, shares, dnd_known);
    {
        let d = d.clone();
        std::thread::spawn(move || {
            for h in d.source.scan(&d) {
                let _ = h.join();
            }
            let mut st = d.lock();
            st.ready = true;
            refresh(&d, &mut st);
            d.cv.notify_all();
        });
    }
    {
        let d = d.clone();
        std::thread::spawn(move || ticker(d));
    }
    #[cfg(target_os = "linux")]
    {
        let d = d.clone();
        std::thread::spawn(move || {
            crate::watch::watch_file(&paths::config_file(), || reload_config(&d));
            eprintln!("tannoy: cannot watch the config; restart to pick up changes");
        });
    }
    #[cfg(not(target_os = "linux"))]
    eprintln!("tannoy: config changes apply after `tannoy restart`");
    eprintln!(
        "tannoy: {} players, listening on {}",
        d.source.name(),
        paths::socket_path().display()
    );
    // macOS delivers the players' notifications to the main thread's run
    // loop, so the main thread runs that and another one accepts.
    #[cfg(target_os = "macos")]
    {
        let d2 = d.clone();
        std::thread::spawn(move || serve(d2, listener));
        crate::macos::main_loop(&d)
    }
    #[cfg(not(target_os = "macos"))]
    serve(d, listener)
}

/// Accepts clients forever, one thread each.
fn serve(d: Shared, listener: Listener) -> ! {
    let auth = listener.auth();
    loop {
        match listener.accept() {
            Ok(stream) => {
                let d = d.clone();
                let auth = auth.clone();
                std::thread::spawn(move || handle(d, &auth, stream));
            }
            Err(e) => {
                eprintln!("tannoy: accept failed: {e}");
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair() -> (Stream, Stream) {
        let (a, b) = tannoy_core::transport::pair().unwrap();
        a.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
        (a, b)
    }

    #[test]
    fn subscribers_get_lines_in_order() {
        let (a, b) = pair();
        let mut subs = vec![Sub::new(1, None, a)];
        assert_eq!(broadcast(&mut subs, "one"), 1);
        assert_eq!(broadcast(&mut subs, "two"), 1);
        subs.pop().unwrap().finish();
        let lines: Vec<String> = BufReader::new(b).lines().map(|l| l.unwrap()).collect();
        assert_eq!(lines, vec!["one", "two"]);
    }

    #[test]
    fn a_stuck_subscriber_never_blocks_a_broadcast() {
        // Nobody reads `unread`: the socket buffer fills, the writer thread
        // blocks, the queue fills, and the subscriber is dropped, while
        // every broadcast returns at once.
        let (a, unread) = pair();
        let mut subs = vec![Sub::new(1, None, a)];
        let big = "x".repeat(64 * 1024);
        let start = Instant::now();
        for _ in 0..(SUB_QUEUE + 40) {
            broadcast(&mut subs, &big);
        }
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "broadcast waited on a stuck reader: {:?}",
            start.elapsed()
        );
        assert!(subs.is_empty(), "the stuck subscriber was kept");
        drop(unread);
    }
}
