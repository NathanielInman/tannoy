//! The macOS source: Music and Spotify.
//!
//! macOS has no MPRIS, and its system-wide Now Playing (the private
//! MediaRemote framework) stopped answering apps outside Apple's own in
//! macOS 15.4, so a browser tab or another player is not seen. What is left
//! is what the two big players publish: each posts a distributed
//! notification whenever its track or state changes, and each answers
//! AppleScript. So, as on Linux, nothing polls: the notifications drive the
//! bar, and AppleScript carries out controls and reads what a notification
//! leaves out (the position, shuffle, repeat and the cover).
//!
//! Everything Cocoa runs on the main thread: the notifications arrive on
//! its run loop, and scripts are sent to its dispatch queue and waited for
//! (each gives up after 3 seconds). A script is only ever sent to an app
//! that is running, since AppleScript would launch one that is not.
//!
//! The first control asks the user to let Tannoy control the app (System
//! Settings, Privacy and Security, Automation).

use crate::daemon::{self, Shared};
use crate::source::{Control, Source};
use anyhow::{Result, anyhow};
use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{AnyThread, msg_send};
use objc2_app_kit::{
    NSRunningApplication, NSWorkspace, NSWorkspaceApplicationKey,
    NSWorkspaceDidTerminateApplicationNotification,
};
use objc2_foundation::{
    NSAppleEventDescriptor, NSAppleScript, NSDictionary, NSDistributedNotificationCenter,
    NSNotification, NSNumber, NSRunLoop, NSString, NSThread,
};
use std::ptr::NonNull;
use std::time::Duration;
use tannoy_core::macos::{self as apps, App, Command, Info, InfoMap};
use tannoy_core::model::{Player, Status};
use tannoy_core::{art, paths};

/// How long a caller waits for the main thread to run its script.
const TIMEOUT: Duration = Duration::from_secs(5);

pub struct Apps;

impl Apps {
    pub fn new() -> Apps {
        Apps
    }
}

fn app(p: &Player) -> Result<&'static App> {
    apps::by_bundle(&p.bus).ok_or_else(|| anyhow!("{} is not Music or Spotify", p.bus))
}

impl Source for Apps {
    fn name(&self) -> &'static str {
        "Music and Spotify"
    }

    /// The notifications are watched from [`main_loop`], on the main thread.
    fn watch(&self, _d: &Shared) {}

    fn scan(&self, d: &Shared) -> Vec<std::thread::JoinHandle<()>> {
        let d = d.clone();
        vec![std::thread::spawn(move || {
            let d2 = d.clone();
            if let Err(e) = on_main(move || {
                for app in apps::APPS {
                    if running(app) {
                        read(&d2, app);
                    }
                }
                Ok(())
            }) {
                eprintln!("tannoy: reading Music and Spotify: {e:#}");
            }
        })]
    }

    fn position(&self, p: &Player) -> Result<i64> {
        let app = app(p)?;
        let secs = on_main(move || Ok(run(app, &Command::ReadPosition)?.doubleValue()))?;
        Ok((secs.max(0.0) * 1e6) as i64)
    }

    fn control(&self, p: &Player, c: Control) -> Result<()> {
        let app = app(p)?;
        let cmd = match c {
            Control::PlayPause => Command::PlayPause,
            Control::Next => Command::Next,
            Control::Previous => Command::Previous,
            Control::Raise => Command::Raise,
            Control::Shuffle(on) => Command::Shuffle(on),
            Control::Loop(s) => Command::Loop(s),
            Control::Position { target, .. } => Command::Position(target as f64 / 1e6),
        };
        // Play, pause and skips post a notification; the rest do not, so
        // the player is read again after them.
        let reread = !matches!(cmd, Command::PlayPause | Command::Next | Command::Previous);
        let d = DAEMON.get().cloned();
        on_main(move || {
            run(app, &cmd)?;
            if reread && let Some(d) = d {
                read(&d, app);
            }
            Ok(())
        })
    }
}

/// The daemon, for [`Apps::control`] to report a reread to.
static DAEMON: std::sync::OnceLock<Shared> = std::sync::OnceLock::new();

/// Runs `f` on the main thread and waits for it.
fn on_main<T, F>(f: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    if NSThread::isMainThread_class() {
        return f();
    }
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    DispatchQueue::main().exec_async(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(TIMEOUT)
        .map_err(|_| anyhow!("no answer in {} seconds", TIMEOUT.as_secs()))?
}

/// The app is open. AppleScript would launch one that is not.
fn running(app: &App) -> bool {
    NSRunningApplication::runningApplicationsWithBundleIdentifier(&NSString::from_str(app.bundle))
        .iter()
        .any(|a| !a.isTerminated())
}

/// Runs one script against a running app. Main thread only.
fn run(app: &App, cmd: &Command) -> Result<Retained<NSAppleEventDescriptor>> {
    if !running(app) {
        return Err(anyhow!("{} is not running", app.name));
    }
    let src = apps::script(app, cmd).ok_or_else(|| anyhow!("{} cannot do that", app.name))?;
    let script = NSAppleScript::initWithSource(NSAppleScript::alloc(), &NSString::from_str(&src))
        .ok_or_else(|| anyhow!("cannot load a script for {}", app.name))?;
    let mut err: Option<Retained<NSDictionary<NSString, AnyObject>>> = None;
    // SAFETY: executeAndReturnError: returns nil and fills in the error
    // dictionary when the script fails.
    let reply: Option<Retained<NSAppleEventDescriptor>> =
        unsafe { msg_send![&*script, executeAndReturnError: Some(&mut err)] };
    reply.ok_or_else(|| {
        let why = err
            .and_then(|e| e.objectForKey(&NSString::from_str("NSAppleScriptErrorMessage")))
            .and_then(|m| m.downcast::<NSString>().ok())
            .map(|m| m.to_string())
            .unwrap_or_else(|| "the script failed".into());
        anyhow!("{}: {why}", app.name)
    })
}

fn text(d: &NSAppleEventDescriptor) -> String {
    d.stringValue().map(|s| s.to_string()).unwrap_or_default()
}

/// Reads an app whole (state, track, position, shuffle, repeat, cover) and
/// reports it. Main thread only.
fn read(d: &Shared, app: &'static App) {
    let mut p = known(d, app);
    match run(app, &Command::Snapshot) {
        Ok(reply) => {
            apps::apply(
                &mut p,
                &apps::parse_snapshot(&text(&reply)),
                tannoy_core::now(),
            );
            cover(d, app, &mut p);
            daemon::put(d, p);
        }
        Err(e) => eprintln!("tannoy: reading {}: {e:#}", app.name),
    }
}

/// The player as the daemon has it, or a new one.
fn known(d: &Shared, app: &App) -> Player {
    d.lock()
        .m
        .players
        .get(app.bundle)
        .cloned()
        .unwrap_or_else(|| apps::player(app))
}

/// Music hands over its cover as image data; it is cached under a key made
/// from the track. Spotify's comes as a URL in the snapshot, which the
/// daemon downloads like any other.
fn cover(d: &Shared, app: &App, p: &mut Player) {
    if app != &apps::MUSIC || p.track.id.is_empty() || !d.lock().m.cfg.art.enabled {
        return;
    }
    let key = apps::art_key(app, &p.track.id);
    let dir = paths::art_dir();
    if art::cached(&dir, &key).is_some() {
        p.track.art_url = Some(key);
        return;
    }
    let stored = run(app, &Command::Artwork)
        .and_then(|reply| art::store(&dir, &key, &reply.data().to_vec()));
    match stored {
        Ok(_) => p.track.art_url = Some(key),
        Err(e) => eprintln!("tannoy: no cover from {}: {e:#}", app.name),
    }
}

/// A notification's `userInfo` as plain data.
fn info(n: &NSNotification) -> InfoMap {
    let mut out = InfoMap::new();
    let Some(dict) = n.userInfo() else {
        return out;
    };
    let (keys, values) = dict.to_vecs();
    for (k, v) in keys.into_iter().zip(values) {
        let Ok(k) = k.downcast::<NSString>() else {
            continue;
        };
        let v = match v.downcast::<NSString>() {
            Ok(s) => Info::Str(s.to_string()),
            Err(v) => match v.downcast::<NSNumber>() {
                Ok(n) => Info::Num {
                    float: n.doubleValue(),
                    int: n.longLongValue(),
                },
                Err(_) => continue,
            },
        };
        out.insert(k.to_string(), v);
    }
    out
}

/// A player posted a change. A new track is read whole, for what the
/// notification leaves out.
fn notified(d: &Shared, app: &'static App, info: &InfoMap) {
    let mut p = known(d, app);
    let before = (p.track.id.clone(), p.track.title.clone());
    apps::apply(&mut p, info, tannoy_core::now());
    let new_track = (p.track.id.clone(), p.track.title.clone()) != before;
    if new_track && p.status != Status::Stopped && running(app) {
        if let Ok(reply) = run(app, &Command::Snapshot) {
            apps::apply(
                &mut p,
                &apps::parse_snapshot(&text(&reply)),
                tannoy_core::now(),
            );
        }
        cover(d, app, &mut p);
    }
    daemon::put(d, p);
}

/// Watches Music, Spotify and apps quitting, then runs the main thread's
/// run loop for good.
pub fn main_loop(d: &Shared) -> ! {
    let _ = DAEMON.set(d.clone());
    let mut tokens = vec![];
    let center = NSDistributedNotificationCenter::defaultCenter();
    for app in apps::APPS {
        let d = d.clone();
        let block = RcBlock::new(move |n: NonNull<NSNotification>| {
            // SAFETY: the center passes a valid notification.
            let n = unsafe { n.as_ref() };
            notified(&d, app, &info(n));
        });
        // SAFETY: the block takes the notification the center passes.
        tokens.push(unsafe {
            center.addObserverForName_object_queue_usingBlock(
                Some(&NSString::from_str(app.notification)),
                None,
                None,
                &block,
            )
        });
    }
    let workspace = NSWorkspace::sharedWorkspace().notificationCenter();
    let d2 = d.clone();
    let quit = RcBlock::new(move |n: NonNull<NSNotification>| {
        // SAFETY: the center passes a valid notification.
        let n = unsafe { n.as_ref() };
        // SAFETY: the key is a valid NSString.
        let key: &NSString = unsafe { NSWorkspaceApplicationKey };
        let bundle = n
            .userInfo()
            .and_then(|u| u.objectForKey(key))
            .and_then(|a| a.downcast::<NSRunningApplication>().ok())
            .and_then(|a| a.bundleIdentifier());
        if let Some(app) = bundle.and_then(|b| apps::by_bundle(&b.to_string())) {
            daemon::forget(&d2, app.bundle);
        }
    });
    // SAFETY: as above; the name is AppKit's own constant.
    tokens.push(unsafe {
        workspace.addObserverForName_object_queue_usingBlock(
            Some(NSWorkspaceDidTerminateApplicationNotification),
            None,
            None,
            &quit,
        )
    });
    loop {
        NSRunLoop::mainRunLoop().run();
        // run returns only when the loop has nothing to wait on.
        std::thread::sleep(Duration::from_secs(1));
    }
}
