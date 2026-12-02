//! The drawer: the cover, the track, a scrub bar, the controls, the
//! players to pick from and the output device. While do not disturb or a
//! screen share hides titles it says which and keeps only the controls.

use crate::anim::{Motion, Spring};
use crate::cover::Cover;
use crate::stage::Stage;
use bar_anchor::Anchor;
use bar_anchor::outside::Outside;
use gtk::prelude::*;
use gtk::{gdk, glib};
use gtk4_layer_shell::{Edge as LsEdge, Layer, LayerShell};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};
use tannoy_core::audio::Sink;
use tannoy_core::config::Config;
use tannoy_core::model::{Player, Snapshot, Status};
use tannoy_core::protocol::{Event, Request};
use tannoy_core::text::clock;

pub enum Msg {
    /// Another app's drawer opened: close this one.
    OtherDrawerOpened,
    Event(Event),
    /// The daemon went away (a crash, a restart).
    Disconnected,
    /// A watched stylesheet or the config changed.
    Restyle,
    /// The default output device, read off the main thread.
    Sink(Option<Sink>),
    /// A command the user gave failed ("Chrome has no next track").
    Error(String),
}

const PLAY: &str = "\u{f040a}";
const PAUSE: &str = "\u{f03e4}";
const PREV: &str = "\u{f04ae}";
const NEXT: &str = "\u{f04ad}";
const MUSIC: &str = "\u{f075a}";
// Shuffle and repeat are dim while off and take the accent while on.
const SHUFFLE: &str = "\u{f049d}";
const REPEAT: &str = "\u{f0456}";
const REPEAT_ONE: &str = "\u{f0458}";
const SPEAKER: &str = "\u{f04c3}";
const SPEAKER_BT: &str = "\u{f00af}";

/// Glyphs for the podcast skip buttons, by how far they jump.
fn skip_glyphs(secs: u32) -> (String, String) {
    match secs {
        5 => ("\u{f11f9}".into(), "\u{f11f8}".into()),
        10 => ("\u{f0d2a}".into(), "\u{f0d71}".into()),
        15 => ("\u{f1946}".into(), "\u{f193a}".into()),
        30 => ("\u{f0d96}".into(), "\u{f0d06}".into()),
        n => (format!("\u{f045f} {n}"), format!("{n} \u{f0211}")),
    }
}

/// How long after a drag the scrub bar ignores the daemon's position, so
/// it does not jump back before the player catches up.
const SCRUB_HOLD: Duration = Duration::from_millis(1500);

fn label(text: &str, classes: &[&str]) -> gtk::Label {
    let l = gtk::Label::new(Some(text));
    l.set_xalign(0.0);
    for c in classes {
        l.add_css_class(c);
    }
    l
}

fn glyph_button(text: &str, tip: &str) -> gtk::Button {
    let b = gtk::Button::with_label(text);
    b.set_focus_on_click(false);
    describe(&b, tip);
    b
}

/// The tooltip, and the name a screen reader reads instead of the glyph.
fn describe(w: &impl IsA<gtk::Widget>, tip: &str) {
    w.set_tooltip_text(Some(tip));
    w.upcast_ref::<gtk::Widget>()
        .update_property(&[gtk::accessible::Property::Label(tip)]);
}

/// Sends a request the drawer does not need an answer to.
fn send_quiet(req: Request) {
    std::thread::spawn(move || {
        let _ = tannoy_core::protocol::request(&req);
    });
}

/// Sends a command the user gave, and reports its error back to the drawer
/// so a button that cannot work says why instead of doing nothing.
fn send_with(tx: &async_channel::Sender<Msg>, req: Request) {
    let tx = tx.clone();
    std::thread::spawn(move || {
        let error = match tannoy_core::protocol::request(&req) {
            Ok(r) => r.error,
            Err(e) => Some(format!("{e:#}")),
        };
        if let Some(e) = error {
            let _ = tx.send_blocking(Msg::Error(e));
        }
    });
}

/// How long a command's error stays in the notice line.
const ERROR_FOR: Duration = Duration::from_secs(4);

fn find_monitor(name: &str) -> Option<gdk::Monitor> {
    let display = gdk::Display::default()?;
    let list = display.monitors();
    (0..list.n_items())
        .filter_map(|i| list.item(i).and_downcast::<gdk::Monitor>())
        .find(|m| m.connector().is_some_and(|c| c == name))
}

fn set_on(w: &impl IsA<gtk::Widget>, on: bool) {
    if on {
        w.add_css_class("on");
    } else {
        w.remove_css_class("on");
    }
}

fn set_state_class(w: &impl IsA<gtk::Widget>, state: &str) {
    for c in ["playing", "paused", "hidden", "idle"] {
        w.remove_css_class(c);
    }
    w.add_css_class(state);
}

/// Reads the default sink with wpctl. Runs on a helper thread.
fn read_sink() -> Option<Sink> {
    let run = |args: &[&str]| {
        std::process::Command::new("wpctl")
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
    };
    let mut sink = tannoy_core::audio::parse_inspect(&run(&["inspect", "@DEFAULT_AUDIO_SINK@"])?);
    if let Some((v, muted)) = run(&["get-volume", "@DEFAULT_AUDIO_SINK@"])
        .as_deref()
        .and_then(tannoy_core::audio::parse_volume)
    {
        sink.volume = Some(v);
        sink.muted = muted;
    }
    (!sink.name.is_empty()).then_some(sink)
}

/// What a button does.
type Action = Box<dyn Fn(&Rc<Drawer>)>;

pub struct Drawer {
    window: gtk::ApplicationWindow,
    /// Closes the drawer on an outside press, which still lands.
    outside: Rc<Outside>,
    tx: async_channel::Sender<Msg>,
    stage: Stage,
    spring: Spring,
    visible: Cell<bool>,
    anchor: RefCell<Option<Anchor>>,
    snap: RefCell<Option<Snapshot>>,
    cfg: RefCell<Config>,

    lamp: gtk::Label,
    sub: gtk::Label,
    chip: gtk::Label,
    notice: gtk::Label,
    /// The last command error, shown over the config notice until it clears.
    error: RefCell<Option<String>>,
    error_timer: RefCell<Option<glib::SourceId>>,

    now: gtk::Stack,
    art_slot: gtk::Stack,
    art: Cover,
    art_path: RefCell<Option<String>>,
    kind: gtk::Label,
    title: gtk::Label,
    artist: gtk::Label,
    album: gtk::Label,
    scale: gtk::Scale,
    pos: gtk::Label,
    len: gtk::Label,
    /// When the user last moved the scrub bar.
    scrubbed: Cell<Option<Instant>>,
    /// A seek waiting for the drag to settle.
    seek_to: Cell<Option<f64>>,
    seek_timer: RefCell<Option<glib::SourceId>>,
    /// Set while the scrub bar is updated from the daemon, so that update
    /// is not taken for a drag.
    updating: Cell<bool>,

    controls: gtk::Box,
    back: gtk::Button,
    prev: gtk::Button,
    play: gtk::Button,
    next: gtk::Button,
    fwd: gtk::Button,
    shuffle: gtk::Button,
    repeat: gtk::Button,

    players_label: gtk::Label,
    players_aside: gtk::Label,
    players: gtk::Box,
    players_sig: RefCell<String>,

    out_card: gtk::Box,
    out_icon: gtk::Label,
    out_name: gtk::Label,
    out_btn: gtk::Button,
    /// Why the hidden card shows: do not disturb or a screen share.
    hidden_why: gtk::Label,
    /// Moves the position between the daemon's readings, while open.
    ticking: RefCell<Option<glib::SourceId>>,
    /// The daemon was away: tell the next one the drawer is open.
    reconnecting: Cell<bool>,
}

impl Drawer {
    pub fn new(app: &gtk::Application, tx: async_channel::Sender<Msg>) -> Rc<Drawer> {
        let (cfg, _) = Config::load();
        let window = gtk::ApplicationWindow::new(app);
        window.add_css_class("tannoy");
        window.set_decorated(false);
        window.set_title(Some("Tannoy"));
        window.init_layer_shell();
        window.set_layer(Layer::Overlay);
        window.set_namespace(Some("tannoy"));
        for e in [LsEdge::Top, LsEdge::Bottom, LsEdge::Left, LsEdge::Right] {
            window.set_anchor(e, true);
        }
        window.set_exclusive_zone(0);

        // ---- header
        let lamp = label("\u{25cf}", &["lamp", "idle"]);
        lamp.set_valign(gtk::Align::Center);
        let brand = label("TANNOY", &["brand"]);
        let sub = label("", &["sub"]);
        sub.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let who = gtk::Box::new(gtk::Orientation::Vertical, 0);
        who.append(&brand);
        who.append(&sub);
        who.set_hexpand(true);
        let chip = label("idle", &["chip", "idle"]);
        chip.set_valign(gtk::Align::Center);
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        header.append(&lamp);
        header.append(&who);
        header.append(&chip);

        let notice = label("", &["notice"]);
        notice.set_wrap(true);
        notice.set_visible(false);

        // ---- the track
        let art = Cover::new(112, 8.0);
        art.add_css_class("art");
        let none = label(MUSIC, &["art-none"]);
        none.set_xalign(0.5);
        none.set_size_request(112, 112);
        let art_slot = gtk::Stack::new();
        art_slot.add_named(&art, Some("art"));
        art_slot.add_named(&none, Some("none"));
        art_slot.set_visible_child_name("none");
        art_slot.set_valign(gtk::Align::Start);
        art_slot.set_hhomogeneous(true);
        art_slot.set_vhomogeneous(true);

        let kind = label("", &["kind"]);
        let title = label("", &["title"]);
        title.set_wrap(true);
        title.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        title.set_lines(3);
        title.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let artist = label("", &["artist"]);
        artist.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let album = label("", &["album"]);
        album.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let info = gtk::Box::new(gtk::Orientation::Vertical, 3);
        info.set_hexpand(true);
        info.set_valign(gtk::Align::Center);
        info.append(&kind);
        info.append(&title);
        info.append(&artist);
        info.append(&album);
        let top = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        top.append(&art_slot);
        top.append(&info);

        let scale = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 1.0);
        scale.set_draw_value(false);
        scale.add_css_class("scrub");
        scale.set_hexpand(true);
        scale.update_property(&[gtk::accessible::Property::Label("Position")]);
        let pos = label("0:00", &["time"]);
        let len = label("", &["time"]);
        len.set_hexpand(true);
        len.set_xalign(1.0);
        let times = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        times.append(&pos);
        times.append(&len);
        let track = gtk::Box::new(gtk::Orientation::Vertical, 4);
        track.append(&top);
        track.append(&scale);
        track.append(&times);

        // ---- hidden by do not disturb or a screen share
        let hidden = gtk::Box::new(gtk::Orientation::Vertical, 6);
        hidden.add_css_class("card");
        hidden.add_css_class("hidden");
        let hrow = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let hl = label("HIDDEN", &["t-label", "head"]);
        hl.set_hexpand(true);
        hrow.append(&hl);
        let hidden_why = label("DO NOT DISTURB IS ON", &["t-label"]);
        hrow.append(&hidden_why);
        hidden.append(&hrow);
        let htext = label(
            "The title and cover stay off the bar while do not disturb is on or the screen is shared. The controls still work.",
            &[],
        );
        htext.set_wrap(true);
        hidden.append(&htext);

        // ---- nothing playing
        let empty = gtk::Box::new(gtk::Orientation::Vertical, 6);
        empty.add_css_class("card");
        let et = label(
            "Nothing is playing. Spotify, a browser tab or any MPRIS player shows up here as soon as it starts.",
            &[],
        );
        et.set_wrap(true);
        empty.append(&et);

        let now = gtk::Stack::new();
        now.set_vhomogeneous(false);
        now.set_interpolate_size(true);
        now.set_transition_type(gtk::StackTransitionType::Crossfade);
        now.set_transition_duration(160);
        now.add_named(&track, Some("track"));
        now.add_named(&hidden, Some("hidden"));
        now.add_named(&empty, Some("empty"));

        // ---- controls
        let (b15, f15) = skip_glyphs(cfg.drawer.skip);
        let back = glyph_button(&b15, &format!("Back {} seconds", cfg.drawer.skip));
        back.add_css_class("skip");
        let prev = glyph_button(PREV, "Previous");
        let play = glyph_button(PLAY, "Play or pause");
        play.add_css_class("primary");
        let next = glyph_button(NEXT, "Next");
        let fwd = glyph_button(&f15, &format!("Forward {} seconds", cfg.drawer.skip));
        fwd.add_css_class("skip");
        // Shown only for players that have them.
        let shuffle = glyph_button(SHUFFLE, "Shuffle");
        shuffle.add_css_class("mode");
        let repeat = glyph_button(REPEAT, "Repeat");
        repeat.add_css_class("mode");
        let controls = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        controls.add_css_class("controls");
        controls.set_halign(gtk::Align::Center);
        for b in [&shuffle, &back, &prev, &play, &next, &fwd, &repeat] {
            controls.append(b);
        }

        // ---- players
        let prow = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let players_label = label("PLAYERS", &["t-label"]);
        players_label.set_hexpand(true);
        let players_aside = label("", &["t-label"]);
        prow.append(&players_label);
        prow.append(&players_aside);
        let players = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        players.add_css_class("players");
        let pbox = gtk::Box::new(gtk::Orientation::Vertical, 6);
        pbox.append(&prow);
        pbox.append(&players);

        // ---- output
        let out_card = gtk::Box::new(gtk::Orientation::Vertical, 6);
        out_card.add_css_class("card");
        out_card.append(&label("OUTPUT", &["t-label"]));
        let orow = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let out_icon = label(SPEAKER, &["output-icon"]);
        let out_name = label("", &[]);
        out_name.set_hexpand(true);
        out_name.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let out_btn = gtk::Button::with_label("Change");
        out_btn.add_css_class("change");
        out_btn.set_focus_on_click(false);
        out_btn.set_valign(gtk::Align::Center);
        orow.append(&out_icon);
        orow.append(&out_name);
        orow.append(&out_btn);
        out_card.append(&orow);

        let foot = label(
            "Space play/pause \u{b7} \u{2190}/\u{2192} seek \u{b7} Esc close",
            &["foot"],
        );

        let panel = gtk::Box::new(gtk::Orientation::Vertical, 12);
        panel.add_css_class("panel");
        panel.append(&header);
        panel.append(&notice);
        panel.append(&now);
        panel.append(&controls);
        panel.append(&pbox);
        panel.append(&out_card);
        panel.append(&foot);

        let spring = Spring::new(&panel, Motion::PANEL);
        let stage = Stage::new(
            &spring,
            cfg.drawer.width,
            cfg.drawer.max_height,
            cfg.drawer.gap,
        );
        window.set_child(Some(&stage));

        let outside = Outside::new(&window, "tannoy");
        let d = Rc::new(Drawer {
            window,
            outside,
            tx,
            stage,
            spring,
            visible: Cell::new(false),
            anchor: RefCell::new(None),
            snap: RefCell::new(None),
            cfg: RefCell::new(cfg),
            lamp,
            sub,
            chip,
            notice,
            error: RefCell::new(None),
            error_timer: RefCell::new(None),
            now,
            art_slot,
            art,
            art_path: RefCell::new(None),
            kind,
            title,
            artist,
            album,
            scale,
            pos,
            len,
            scrubbed: Cell::new(None),
            seek_to: Cell::new(None),
            seek_timer: RefCell::new(None),
            updating: Cell::new(false),
            controls,
            back,
            prev,
            play,
            next,
            fwd,
            shuffle,
            repeat,
            players_label,
            players_aside,
            players,
            players_sig: RefCell::new(String::new()),
            out_card,
            out_icon,
            out_name,
            out_btn,
            hidden_why,
            ticking: RefCell::new(None),
            reconnecting: Cell::new(false),
        });
        d.connect();
        d
    }

    fn connect(self: &Rc<Self>) {
        {
            // A click on the cover brings the player forward. The drawer
            // closes first, since it holds the keyboard. A player that
            // cannot raise says so in the notice line instead.
            let click = gtk::GestureClick::new();
            let w = Rc::downgrade(self);
            click.connect_released(move |_, _, _, _| {
                let Some(d) = w.upgrade() else { return };
                let can = d.active().is_some_and(|p| p.can_raise);
                if can {
                    d.hide();
                }
                d.send(Request::Raise);
            });
            self.art_slot.add_controller(click);
        }
        {
            let w = Rc::downgrade(self);
            self.stage.connect_outside(move || {
                if let Some(d) = w.upgrade() {
                    d.hide();
                }
            });
            let w = Rc::downgrade(self);
            self.outside.connect(move || {
                if let Some(d) = w.upgrade() {
                    d.hide();
                }
            });
            let w = Rc::downgrade(self);
            self.stage.connect_placed(move |(x, y)| {
                if let Some(d) = w.upgrade() {
                    d.spring.set_origin(x, y);
                    d.outside.placed(d.stage.rect());
                }
            });
        }
        let skip = |d: &Rc<Drawer>, sign: f64| {
            let secs = d.cfg.borrow().drawer.skip as f64;
            d.send(Request::Seek {
                offset: sign * secs,
            });
        };
        let bind = |b: &gtk::Button, f: Action| {
            let w = Rc::downgrade(self);
            b.connect_clicked(move |_| {
                if let Some(d) = w.upgrade() {
                    f(&d);
                }
            });
        };
        bind(&self.back, Box::new(move |d| skip(d, -1.0)));
        bind(&self.fwd, Box::new(move |d| skip(d, 1.0)));
        bind(&self.prev, Box::new(|d| d.send(Request::Previous)));
        bind(&self.next, Box::new(|d| d.send(Request::Next)));
        bind(&self.play, Box::new(|d| d.send(Request::PlayPause)));
        bind(
            &self.shuffle,
            Box::new(|d| d.send(Request::Shuffle { on: None })),
        );
        bind(
            &self.repeat,
            Box::new(|d| d.send(Request::Loop { status: None })),
        );
        bind(&self.out_btn, Box::new(|d| d.change_output()));
        {
            let w = Rc::downgrade(self);
            self.scale.connect_change_value(move |_, _, value| {
                if let Some(d) = w.upgrade()
                    && !d.updating.get()
                {
                    d.scrub(value);
                }
                glib::Propagation::Proceed
            });
        }
        {
            let keys = gtk::EventControllerKey::new();
            // Before the focused widget: the scrub bar would take the arrows
            // and a button would take Space. Tab and Enter still reach them.
            keys.set_propagation_phase(gtk::PropagationPhase::Capture);
            let w = Rc::downgrade(self);
            keys.connect_key_pressed(move |_, key, _, mods| {
                let chord = gdk::ModifierType::CONTROL_MASK
                    | gdk::ModifierType::ALT_MASK
                    | gdk::ModifierType::SUPER_MASK;
                match w.upgrade() {
                    Some(d) if !mods.intersects(chord) => d.key(key),
                    _ => glib::Propagation::Proceed,
                }
            });
            self.window.add_controller(keys);
        }
    }

    /// Moves the position between the daemon's readings while the drawer is
    /// open. Closed, nothing wakes up.
    fn start_ticking(self: &Rc<Self>) {
        if self.ticking.borrow().is_some() {
            return;
        }
        let w = Rc::downgrade(self);
        let id = glib::timeout_add_local(Duration::from_millis(250), move || {
            let Some(d) = w.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if d.visible.get() {
                d.tick();
                return glib::ControlFlow::Continue;
            }
            d.ticking.borrow_mut().take();
            glib::ControlFlow::Break
        });
        *self.ticking.borrow_mut() = Some(id);
    }

    pub fn handle(self: &Rc<Self>, msg: Msg) {
        match msg {
            Msg::OtherDrawerOpened => self.hide(),
            Msg::Event(Event::Snapshot { snapshot }) => {
                *self.snap.borrow_mut() = Some(*snapshot);
                if self.visible.get() {
                    if self.reconnecting.get() {
                        send_quiet(Request::BoardVisible { visible: true });
                    }
                    self.render();
                }
                self.reconnecting.set(false);
            }
            Msg::Disconnected => {
                self.reconnecting.set(true);
                self.snap.borrow_mut().take();
                if self.visible.get() {
                    self.render();
                }
            }
            Msg::Event(Event::Show { anchor }) => self.show(anchor),
            Msg::Event(Event::Toggle { anchor }) => {
                if self.visible.get() {
                    self.hide();
                } else if !self.outside.swallow_toggle() {
                    self.show(anchor);
                }
            }
            Msg::Event(Event::Hide) => self.hide(),
            // The daemon is restarting or was upgraded; it starts the new
            // drawer the next time one is asked for.
            Msg::Event(Event::Quit) => {
                // Its mouse binds are Hyprland's, not this process's: they
                // would outlive it.
                self.outside.shutdown();
                std::process::exit(0)
            }
            Msg::Restyle => {
                crate::linux::apply_styles();
                let cfg = match Config::load() {
                    (cfg, None) => cfg,
                    // The notice says so; the last good one stays.
                    _ => self.cfg.borrow().clone(),
                };
                self.stage
                    .set_geometry(cfg.drawer.width, cfg.drawer.max_height, cfg.drawer.gap);
                let (b, f) = skip_glyphs(cfg.drawer.skip);
                self.back.set_label(&b);
                self.fwd.set_label(&f);
                *self.cfg.borrow_mut() = cfg;
                if self.visible.get() {
                    self.render();
                }
            }
            Msg::Sink(sink) => self.render_sink(sink),
            Msg::Error(e) => self.flash_error(e),
        }
    }

    fn send(&self, req: Request) {
        send_with(&self.tx, req);
    }

    /// Shows a command's error for a few seconds.
    fn flash_error(self: &Rc<Self>, text: String) {
        *self.error.borrow_mut() = Some(text);
        if let Some(id) = self.error_timer.borrow_mut().take() {
            id.remove();
        }
        let w = Rc::downgrade(self);
        let id = glib::timeout_add_local_once(ERROR_FOR, move || {
            let Some(d) = w.upgrade() else { return };
            d.error_timer.borrow_mut().take();
            d.error.borrow_mut().take();
            d.render_notice();
        });
        *self.error_timer.borrow_mut() = Some(id);
        self.render_notice();
    }

    /// The notice line: a command's error while it lasts, else a broken
    /// config, else nothing.
    fn render_notice(&self) {
        let config = self
            .snap
            .borrow()
            .as_ref()
            .and_then(|s| s.config_error.clone());
        let error = self.error.borrow().clone();
        self.notice.set_visible(error.is_some() || config.is_some());
        match (error, config) {
            (Some(e), _) => {
                self.notice.add_css_class("error");
                self.notice.set_label(&e);
            }
            (None, Some(e)) => {
                self.notice.remove_css_class("error");
                self.notice
                    .set_label(&format!("Config problem, not applied: {e}"));
            }
            (None, None) => {}
        }
    }

    fn key(self: &Rc<Self>, key: gdk::Key) -> glib::Propagation {
        match key {
            gdk::Key::Escape => self.hide(),
            gdk::Key::space | gdk::Key::k => self.send(Request::PlayPause),
            gdk::Key::Left | gdk::Key::j => self.send(Request::Seek { offset: -5.0 }),
            gdk::Key::Right | gdk::Key::l => self.send(Request::Seek { offset: 5.0 }),
            gdk::Key::n => self.send(Request::Next),
            gdk::Key::p => self.send(Request::Previous),
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    }

    fn show(self: &Rc<Self>, anchor: Option<Anchor>) {
        self.outside.opened();
        if let Some(name) = anchor.as_ref().and_then(|a| a.monitor.clone())
            && let Some(m) = find_monitor(&name)
        {
            self.window.set_monitor(Some(&m));
        }
        *self.anchor.borrow_mut() = anchor.clone();
        self.stage.set_anchor(anchor);
        let was_visible = self.visible.replace(true);
        self.render();
        self.window.set_visible(true);
        self.window.present();
        if !was_visible {
            bar_anchor::drawers::opened("tannoy");
            self.spring.play_in(0);
            self.start_ticking();
            send_quiet(Request::BoardVisible { visible: true });
            self.refresh_sink();
        }
    }

    fn hide(self: &Rc<Self>) {
        if !self.visible.replace(false) {
            return;
        }
        self.outside.closing();
        let w = Rc::downgrade(self);
        self.spring.play_out(move || {
            if let Some(d) = w.upgrade()
                && !d.visible.get()
            {
                d.window.set_visible(false);
            }
        });
        send_quiet(Request::BoardVisible { visible: false });
    }

    fn refresh_sink(&self) {
        if self.cfg.borrow().runnable_output_command().is_none() && !self.out_card.is_visible() {
            return;
        }
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send_blocking(Msg::Sink(read_sink()));
        });
    }

    /// Runs the output command with the drawer closed (it usually opens a
    /// picker that needs the keyboard), then reads the device again.
    fn change_output(self: &Rc<Self>) {
        let Some(cmd) = self.cfg.borrow().runnable_output_command() else {
            return;
        };
        self.hide();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let _ = std::process::Command::new("sh")
                .arg("-c")
                .arg(&cmd)
                .stdin(std::process::Stdio::null())
                .status();
            let _ = tx.send_blocking(Msg::Sink(read_sink()));
        });
    }

    fn render_sink(&self, sink: Option<Sink>) {
        let has_cmd = self.cfg.borrow().runnable_output_command().is_some();
        self.out_btn.set_visible(has_cmd);
        match sink {
            Some(s) => {
                self.out_card.set_visible(true);
                self.out_icon
                    .set_label(if s.bluetooth { SPEAKER_BT } else { SPEAKER });
                let mut text = s.name.clone();
                if let Some(v) = s.volume {
                    text.push_str(&format!(" \u{b7} {:.0}%", v * 100.0));
                }
                if s.muted {
                    text.push_str(" \u{b7} muted");
                }
                self.out_name.set_label(&text);
            }
            None => self.out_card.set_visible(has_cmd),
        }
    }

    /// The user dragged or clicked the scrub bar: seek once it settles.
    fn scrub(self: &Rc<Self>, value: f64) {
        self.scrubbed.set(Some(Instant::now()));
        self.seek_to.set(Some(value));
        self.pos.set_label(&clock((value.max(0.0) * 1e6) as u64));
        if let Some(id) = self.seek_timer.borrow_mut().take() {
            id.remove();
        }
        let w = Rc::downgrade(self);
        let id = glib::timeout_add_local_once(Duration::from_millis(120), move || {
            let Some(d) = w.upgrade() else { return };
            d.seek_timer.borrow_mut().take();
            if let Some(v) = d.seek_to.take() {
                d.send(Request::SetPosition {
                    position: v.max(0.0),
                });
            }
        });
        *self.seek_timer.borrow_mut() = Some(id);
    }

    fn active(&self) -> Option<Player> {
        self.snap.borrow().as_ref()?.active_player().cloned()
    }

    /// Moves the scrub bar and the clock between the daemon's readings.
    fn tick(&self) {
        let Some(p) = self.active() else { return };
        if self
            .scrubbed
            .get()
            .is_some_and(|t| t.elapsed() < SCRUB_HOLD)
        {
            return;
        }
        let now = tannoy_core::now();
        let at = p.position_now(now);
        self.pos.set_label(&clock(at));
        if let Some(len) = p.track.length {
            self.updating.set(true);
            self.scale.set_range(0.0, (len as f64 / 1e6).max(1.0));
            self.scale.set_value(at as f64 / 1e6);
            self.updating.set(false);
        }
    }

    fn render(&self) {
        let snap = self.snap.borrow();
        let Some(s) = snap.as_ref() else {
            self.sub.set_label("waiting for the daemon");
            self.show_page("empty");
            self.controls.set_visible(false);
            return;
        };
        let cfg = self.cfg.borrow();
        self.render_notice();

        let active = s
            .active_player()
            .filter(|p| p.status != Status::Stopped || !p.track.is_empty());
        let n = s.players.len();
        let count = match n {
            0 => "no players".to_string(),
            1 => "1 player".to_string(),
            n => format!("{n} players"),
        };
        self.sub.set_label(&match active {
            Some(p) => format!("{} \u{b7} {count}", p.name),
            None => count,
        });

        let state = match active {
            None => "idle",
            Some(_) if s.hidden => "hidden",
            Some(p) => match p.status {
                Status::Playing => "playing",
                Status::Paused => "paused",
                Status::Stopped => "idle",
            },
        };
        set_state_class(&self.lamp, state);
        set_state_class(&self.chip, state);
        self.chip.set_label(match state {
            "playing" => "playing",
            "paused" => "paused",
            "hidden" => "hidden",
            _ => "idle",
        });

        match active {
            None => {
                self.show_page("empty");
                self.controls.set_visible(false);
            }
            Some(p) => {
                self.controls.set_visible(true);
                if s.hidden {
                    self.hidden_why
                        .set_label(&s.hidden_reason(&cfg).to_uppercase());
                    self.show_page("hidden");
                } else {
                    self.render_track(p, s);
                    self.show_page("track");
                }
                self.render_controls(p, &cfg);
            }
        }
        self.render_players(s);
        drop(cfg);
        drop(snap);
        self.tick();
    }

    /// Shows one page of the now stack. Leaving the track for another page is
    /// instant and empties it: a title must not fade out into a share.
    fn show_page(&self, page: &str) {
        if page != "track" {
            for l in [&self.kind, &self.title, &self.artist, &self.album] {
                l.set_label("");
            }
            self.art.set_path(None);
            self.art_path.borrow_mut().take();
            self.art_slot.set_visible_child_name("none");
            self.art_slot.set_tooltip_text(None);
        }
        self.now.set_visible_child_full(
            page,
            if page == "track" {
                gtk::StackTransitionType::Crossfade
            } else {
                gtk::StackTransitionType::None
            },
        );
    }

    fn render_track(&self, p: &Player, s: &Snapshot) {
        let t = &p.track;
        let player = p.name.to_uppercase();
        self.kind.set_label(&if t.is_podcast() {
            format!("PODCAST \u{b7} {player}")
        } else {
            player
        });
        self.title.set_label(if t.title.is_empty() {
            "Untitled"
        } else {
            &t.title
        });
        let artist = t.artist();
        self.artist.set_label(&artist);
        self.artist.set_visible(!artist.is_empty());
        self.album.set_label(&t.album);
        self.album.set_visible(!t.album.is_empty());
        self.len.set_label(&t.length.map(clock).unwrap_or_default());
        self.scale.set_sensitive(p.can_seek && t.length.is_some());
        self.art_slot
            .set_cursor_from_name(p.can_raise.then_some("pointer"));
        self.art_slot
            .set_tooltip_text(p.can_raise.then(|| format!("Show {}", p.name)).as_deref());

        if *self.art_path.borrow() != s.art {
            let shown = self.art.set_path(s.art.as_deref());
            self.art_slot
                .set_visible_child_name(if shown { "art" } else { "none" });
            *self.art_path.borrow_mut() = s.art.clone();
        }
    }

    fn render_controls(&self, p: &Player, cfg: &Config) {
        let (glyph, tip) = if p.status == Status::Playing {
            (PAUSE, "Pause")
        } else {
            (PLAY, "Play")
        };
        self.play.set_label(glyph);
        describe(&self.play, tip);
        self.play.set_sensitive(p.can_control);
        self.prev.set_sensitive(p.can_go_previous);
        self.next.set_sensitive(p.can_go_next);
        let skips = match cfg.drawer.skips.as_str() {
            "always" => true,
            "never" => false,
            _ => p.track.is_podcast(),
        };
        for b in [&self.back, &self.fwd] {
            b.set_visible(skips);
            b.set_sensitive(p.can_seek);
        }
        self.shuffle.set_visible(p.shuffle.is_some());
        let on = p.shuffle == Some(true);
        let tip = if on {
            "Shuffle is on"
        } else {
            "Shuffle is off"
        };
        describe(&self.shuffle, tip);
        set_on(&self.shuffle, on);
        self.repeat.set_visible(p.loop_status.is_some());
        let (glyph, tip, on) = match p.loop_status.as_deref() {
            Some("Playlist") => (REPEAT, "Repeating the playlist", true),
            Some("Track") => (REPEAT_ONE, "Repeating this track", true),
            _ => (REPEAT, "Not repeating", false),
        };
        self.repeat.set_label(glyph);
        describe(&self.repeat, tip);
        set_on(&self.repeat, on);
    }

    fn render_players(&self, s: &Snapshot) {
        let sig = format!(
            "{:?}|{:?}|{}",
            s.active,
            s.picked,
            s.players
                .iter()
                .map(|p| format!("{}:{}:{}", p.bus, p.name, p.status.as_str()))
                .collect::<Vec<_>>()
                .join(",")
        );
        self.players_aside.set_label(match s.picked {
            Some(_) => "PICKED \u{b7} MEDIA KEYS FOLLOW IT",
            None => "MEDIA KEYS FOLLOW THE LATEST",
        });
        self.players_label.set_visible(!s.players.is_empty());
        self.players_aside.set_visible(!s.players.is_empty());
        if *self.players_sig.borrow() == sig {
            return;
        }
        *self.players_sig.borrow_mut() = sig;
        while let Some(c) = self.players.first_child() {
            self.players.remove(&c);
        }
        let chip = |text: &str, dot: Option<&str>, on: bool, req: Request, tip: &str| {
            let tx = self.tx.clone();
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 5);
            if let Some(state) = dot {
                row.append(&label("\u{25cf}", &["dot", state]));
            }
            row.append(&label(text, &[]));
            let b = gtk::Button::new();
            b.set_child(Some(&row));
            b.set_focus_on_click(false);
            describe(&b, tip);
            if on {
                b.add_css_class("on");
            }
            b.connect_clicked(move |_| send_with(&tx, req.clone()));
            b
        };
        for p in &s.players {
            let on = s.active.as_deref() == Some(p.bus.as_str());
            let b = chip(
                &p.name,
                Some(p.status.as_str()),
                on,
                Request::Pick {
                    player: Some(tannoy_core::pick::pick_name(p, &s.players)),
                },
                &format!("Send the media keys to {}", p.name),
            );
            self.players.append(&b);
        }
        if s.picked.is_some() {
            let b = chip(
                "Auto",
                None,
                false,
                Request::Pick { player: None },
                "Follow whichever player started playing last",
            );
            self.players.append(&b);
        }
    }
}
