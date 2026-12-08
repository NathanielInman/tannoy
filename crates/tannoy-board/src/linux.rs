//! Startup: the daemon subscription, and a file watch that rereads
//! Tannoy's config when it changes.

use crate::drawer::{Board, Msg};
use gtk::prelude::*;
use gtk::{gio, glib};
use std::cell::RefCell;
use std::time::Duration;
use tannoy_core::protocol::SubKind;

thread_local! {
    static WATCHES: RefCell<Vec<gio::FileMonitor>> = const { RefCell::new(Vec::new()) };
}

/// Watches a file, and what it points at when it is a link (a dot-files
/// checkout).
fn watch(path: std::path::PathBuf, on_change: impl Fn() + Clone + 'static) {
    if let Ok(target) = std::fs::canonicalize(&path)
        && target != path
    {
        watch_one(target, on_change.clone());
    }
    watch_one(path, on_change);
}

fn watch_one(path: std::path::PathBuf, on_change: impl Fn() + 'static) {
    let file = gio::File::for_path(&path);
    if let Ok(m) = file.monitor_file(gio::FileMonitorFlags::NONE, gio::Cancellable::NONE) {
        m.connect_changed(move |_, _, _, ev| {
            if matches!(
                ev,
                gio::FileMonitorEvent::ChangesDoneHint
                    | gio::FileMonitorEvent::Created
                    | gio::FileMonitorEvent::Deleted
            ) {
                on_change();
            }
        });
        WATCHES.with(|w| w.borrow_mut().push(m));
    }
}

/// Keeps a subscription to the daemon open, reconnecting forever.
fn connection(tx: async_channel::Sender<Msg>) {
    loop {
        if let Ok(events) = tannoy_core::protocol::subscribe(SubKind::Board) {
            for ev in events {
                match ev {
                    Ok(e) => {
                        if tx.send_blocking(Msg::Event(e)).is_err() {
                            return;
                        }
                    }
                    Err(_) => break,
                }
            }
            // Nothing says what may be shown until the next snapshot.
            if tx.send_blocking(Msg::Disconnected).is_err() {
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(800));
    }
}

pub fn main() -> glib::ExitCode {
    if std::env::args().any(|a| a == "--version" || a == "-V") {
        println!("tannoy-board {}", tannoy_core::version());
        return glib::ExitCode::SUCCESS;
    }
    let app = gtk::Application::builder()
        .application_id("io.github.nathanielinman.Tannoy")
        // The daemon decides when a drawer starts; a second one (a dev build)
        // must not hand itself to the first over D-Bus.
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    let built = std::rc::Rc::new(std::cell::Cell::new(false));
    app.connect_activate(move |app| {
        if built.replace(true) {
            return;
        }
        if !gtk4_layer_shell::is_supported() {
            eprintln!("tannoy-board: this compositor does not support wlr-layer-shell");
        }
        let (tx, rx) = async_channel::unbounded::<Msg>();
        // One drawer open at a time across the apps: another app's drawer
        // opening closes this one.
        let drawers = {
            let tx = tx.clone();
            bar_anchor::drawers::listen("tannoy", move || {
                let _ = tx.send_blocking(Msg::OtherDrawerOpened);
            })
            .inspect_err(|e| eprintln!("tannoy-board: {e}"))
            .ok()
        };
        let drawer = Board::new(app, tx.clone());
        {
            let tx = tx.clone();
            watch(tannoy_core::paths::config_file(), move || {
                let _ = tx.send_blocking(Msg::ConfigChanged);
            });
        }
        std::mem::forget(app.hold());
        std::thread::spawn(move || connection(tx));
        glib::spawn_future_local(async move {
            let _drawers = drawers;
            while let Ok(msg) = rx.recv().await {
                drawer.handle(msg);
            }
        });
    });
    app.run_with_args::<&str>(&[])
}
