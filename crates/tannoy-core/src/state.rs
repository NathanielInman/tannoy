//! What the daemon knows and how it changes, without D-Bus, threads, sockets
//! or the clock. The daemon tells the [`Model`] what happened (a player
//! appeared, a property changed, the config was saved) and carries out the
//! [`Effect`]s that [`Model::refresh`] returns.

use crate::config::Config;
use crate::model::{Player, Snapshot, Status};
use crate::mpris::{self, Props};
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// Something the daemon has to do after a refresh.
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    /// Copy or download the active cover, then report back with
    /// [`Model::art_fetched`], naming the same `seq`.
    FetchArt { url: String, seq: u64 },
    /// A new line for the bar subscribers.
    Bar(String),
    /// What `tannoy art` prints changed: signal waybar's image module.
    SignalWaybar,
}

/// What is known about reading one player.
#[derive(Debug, Default, Clone)]
struct Load {
    /// Counts everything the player itself said (a signal, its name changing
    /// hands). A reply asked for before one of those is out of date.
    changes: u64,
    /// The player answered since it appeared.
    loaded: bool,
    /// A read is running, and (`again`) another was asked for meanwhile.
    running: bool,
    again: bool,
    /// Retries are planned.
    retrying: bool,
}

/// What a finished read should do next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Next {
    /// Nothing: it was applied, or the player is gone.
    Done,
    /// Read the player again: it changed while it answered.
    Again,
    /// It did not answer. Try again later.
    Failed,
}

/// The track a cover belongs to: its URL, and the id and title, since a
/// player may write every cover to one file.
#[derive(Debug, Clone, PartialEq)]
struct ArtKey {
    url: String,
    id: String,
    title: String,
}

#[derive(Debug, Default)]
pub struct Model {
    pub cfg: Config,
    pub cfg_error: Option<String>,
    /// By well-known bus name.
    pub players: BTreeMap<String, Player>,
    /// Unique name (`:1.39`) to the well-known names it owns. Signals carry
    /// the former.
    owners: HashMap<String, BTreeSet<String>>,
    loads: HashMap<String, Load>,
    pub picked: Option<String>,
    pub dnd: bool,
    pub sharing: bool,
    /// Hyprland's event socket is being read.
    pub share_watch: bool,
    /// The bar should redraw with nothing new to see (see
    /// [`crate::screencast`]).
    nudge: bool,
    /// The cover wanted, its cached copy, and the fetch that is the latest.
    art: Option<ArtKey>,
    art_path: Option<String>,
    art_seq: u64,
    /// What `tannoy art` prints.
    art_line: Option<String>,
    bar_line: String,
    /// App icons for `art.fallback = "player"`, by player key. Finding one
    /// searches the icon theme on disk, so it happens once per player.
    icons: HashMap<String, Option<String>>,
    /// The last snapshot made by [`Model::refresh`].
    pub snap: Snapshot,
}

impl Model {
    pub fn new(cfg: Config, cfg_error: Option<String>, picked: Option<String>, dnd: bool) -> Model {
        Model {
            cfg,
            cfg_error,
            picked,
            dnd,
            ..Default::default()
        }
    }

    /// The bar line as last sent (empty before the first refresh).
    pub fn bar_line(&self) -> &str {
        &self.bar_line
    }

    /// What `tannoy art` prints now.
    pub fn art_line(&self) -> Option<&str> {
        self.art_line.as_deref()
    }

    /// A read of this player begins. The generation to hand back to
    /// [`Model::track`] and [`Model::loaded`], or `None` when the config
    /// ignores it or a read is already running (which then reads again).
    pub fn begin_load(&mut self, bus: &str) -> Option<u64> {
        if self.cfg.ignored(mpris::suffix(bus)) {
            return None;
        }
        let l = self.loads.entry(bus.to_string()).or_default();
        if l.running {
            l.again = true;
            return None;
        }
        l.running = true;
        Some(l.changes)
    }

    /// The player did not answer: true when the caller should plan the
    /// retries, false when they are planned already.
    pub fn plan_retries(&mut self, bus: &str) -> bool {
        self.loads
            .get_mut(bus)
            .is_some_and(|l| !std::mem::replace(&mut l.retrying, true))
    }

    pub fn retries_done(&mut self, bus: &str) {
        if let Some(l) = self.loads.get_mut(bus) {
            l.retrying = false;
        }
    }

    /// The read ended without reaching [`Model::loaded`].
    pub fn cancel_load(&mut self, bus: &str) -> Next {
        self.end_load(bus, Next::Done)
    }

    fn end_load(&mut self, bus: &str, next: Next) -> Next {
        let gone = !self.players.contains_key(bus);
        let Some(l) = self.loads.get_mut(bus) else {
            return Next::Done;
        };
        l.running = false;
        if std::mem::take(&mut l.again) {
            return Next::Again;
        }
        if gone {
            self.loads.remove(bus);
            return Next::Done;
        }
        next
    }

    /// The generation now, for a reply about to be asked for.
    pub fn generation(&self, bus: &str) -> u64 {
        self.loads.get(bus).map(|l| l.changes).unwrap_or_default()
    }

    /// The player has answered a read. Until then its abilities are unknown.
    pub fn is_loaded(&self, bus: &str) -> bool {
        self.loads.get(bus).is_none_or(|l| l.loaded)
    }

    /// A player's name has an owner: map its unique name and start tracking
    /// it. False when the name changed hands since the read that asked began
    /// (`gen`), or the config ignores it.
    pub fn track(&mut self, bus: &str, owner: &str, generation: u64) -> bool {
        if self.cfg.ignored(mpris::suffix(bus)) || self.generation(bus) != generation {
            return false;
        }
        self.owners
            .entry(owner.to_string())
            .or_default()
            .insert(bus.to_string());
        self.players
            .entry(bus.to_string())
            .or_insert_with(|| Player::new(bus));
        true
    }

    /// Both interfaces were read (`GetAll`) for a tracked player. `player`
    /// was asked for at `generation`; if the player said anything since, the
    /// reply is older than what is known and is not applied, unless `force`.
    pub fn loaded(
        &mut self,
        bus: &str,
        player: Option<&Props>,
        root: Option<&Props>,
        generation: u64,
        force: bool,
        now: f64,
    ) -> Next {
        let fresh = force || self.generation(bus) == generation;
        let mut next = Next::Done;
        if let Some(p) = self.players.get_mut(bus) {
            if let Some(props) = root {
                mpris::apply_root(p, props);
            }
            match player {
                None => next = Next::Failed,
                Some(_) if !fresh => next = Next::Again,
                Some(props) => {
                    mpris::apply_player(p, props, now);
                    if let Some(l) = self.loads.get_mut(bus) {
                        l.loaded = true;
                    }
                }
            }
        }
        self.end_load(bus, next)
    }

    /// A source that reads a player whole (SMTC on Windows, Music and
    /// Spotify on macOS) reports it here, keyed by its `bus`. It keeps when
    /// it started or stopped playing, which the pick goes by; one the config ignores
    /// is dropped. True when anything changed.
    pub fn put(&mut self, mut p: Player, now: f64) -> bool {
        p.clean();
        if self.cfg.ignored(&p.key) {
            return self.forget(&p.bus);
        }
        let old = self.players.get(&p.bus);
        let was_playing = old.is_some_and(|o| o.status == Status::Playing);
        p.last_playing = match old {
            // Both ends of playing count, as in `mpris::apply_player`.
            _ if (p.status == Status::Playing) != was_playing => now,
            Some(o) => o.last_playing,
            None => 0.0,
        };
        if old == Some(&p) {
            return false;
        }
        self.players.insert(p.bus.clone(), p);
        true
    }

    /// A player's name lost its owner. True when it was tracked.
    pub fn forget(&mut self, bus: &str) -> bool {
        self.owners.retain(|_, buses| {
            buses.remove(bus);
            !buses.is_empty()
        });
        // A read that is running must not bring it back.
        match self.loads.get_mut(bus) {
            Some(l) if l.running => {
                l.changes += 1;
                l.loaded = false;
            }
            _ => {
                self.loads.remove(bus);
            }
        }
        self.players.remove(bus).is_some()
    }

    /// The players a unique name owns.
    fn owned(&self, sender: &str) -> Vec<String> {
        self.owners
            .get(sender)
            .map(|b| b.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// PropertiesChanged from `sender` on one of the MPRIS interfaces.
    /// Returns the bus names of the players it was applied to.
    pub fn properties(
        &mut self,
        sender: &str,
        iface: &str,
        props: &Props,
        now: f64,
    ) -> Vec<String> {
        if iface != mpris::PLAYER_IFACE && iface != mpris::ROOT_IFACE {
            return vec![];
        }
        let buses = self.owned(sender);
        for bus in &buses {
            let Some(p) = self.players.get_mut(bus) else {
                continue;
            };
            if iface == mpris::PLAYER_IFACE {
                mpris::apply_player(p, props, now);
                self.loads.entry(bus.clone()).or_default().changes += 1;
            } else {
                mpris::apply_root(p, props);
            }
        }
        buses
    }

    /// `Seeked` from `sender`. True when it was a tracked player.
    pub fn seeked(&mut self, sender: &str, pos: i64, now: f64) -> bool {
        let buses = self.owned(sender);
        for bus in &buses {
            self.position(bus, None, pos, now);
            self.loads.entry(bus.clone()).or_default().changes += 1;
        }
        !buses.is_empty()
    }

    /// A position read from the player, or the target of our own seek, for
    /// `track` (its id and title; `None`: whichever plays). False when it
    /// plays another by now.
    pub fn position(&mut self, bus: &str, track: Option<(&str, &str)>, pos: i64, now: f64) -> bool {
        let Some(p) = self.players.get_mut(bus) else {
            return false;
        };
        if track.is_some_and(|t| t != (p.track.id.as_str(), p.track.title.as_str())) {
            return false;
        }
        p.position = pos.max(0) as u64;
        p.position_at = now;
        true
    }

    /// True when it changed.
    pub fn set_dnd(&mut self, dnd: bool) -> bool {
        std::mem::replace(&mut self.dnd, dnd) != dnd
    }

    /// Whether a screen share runs, and whether the bar should redraw
    /// without a title to find out. True when either changed.
    pub fn set_sharing(&mut self, on: bool, nudge: bool) -> bool {
        let before = (self.sharing, self.nudge);
        self.sharing = on;
        self.nudge = nudge;
        before != (on, nudge)
    }

    /// Whether Hyprland's event socket is being read. True when it changed.
    pub fn set_share_watch(&mut self, on: bool) -> bool {
        std::mem::replace(&mut self.share_watch, on) != on
    }

    /// `tannoy pick <query>`: the key picked (`None` for auto), or why
    /// nothing matched. The caller saves it.
    pub fn pick(&mut self, query: Option<&str>) -> Result<Option<String>, String> {
        let players: Vec<Player> = self.players.values().cloned().collect();
        let key = crate::pick::resolve(&players, query.unwrap_or("auto"))?;
        self.picked = key.clone();
        Ok(key)
    }

    /// A reread config. False when it parsed to the same thing. Players the
    /// new config ignores are dropped. A broken one changes nothing but the
    /// error shown: a typo must not bring back ignored players or titles.
    pub fn reload(&mut self, cfg: Config, cfg_error: Option<String>) -> bool {
        if cfg_error.is_some() {
            let changed = cfg_error != self.cfg_error;
            self.cfg_error = cfg_error;
            return changed;
        }
        if cfg == self.cfg && cfg_error == self.cfg_error {
            return false;
        }
        self.cfg = cfg;
        self.cfg_error = cfg_error;
        self.icons.clear();
        let ignored: Vec<String> = self
            .players
            .keys()
            .filter(|b| self.cfg.ignored(mpris::suffix(b)))
            .cloned()
            .collect();
        for b in ignored {
            self.forget(&b);
        }
        true
    }

    /// The latest fetch finished: its cover's path, or `None` when there is
    /// none to show. False when the active track moved on in the meantime
    /// (the result is dropped) or nothing changed.
    pub fn art_fetched(&mut self, seq: u64, path: Option<String>) -> bool {
        if self.art_seq != seq || self.art.is_none() || self.art_path == path {
            return false;
        }
        self.art_path = path;
        true
    }

    /// Picks the active player, works out the cover and the hiding, makes
    /// the snapshot, and says what changed. `cached` finds a downloaded cover
    /// in the cache; it runs under the daemon's lock, so it must not touch
    /// the player's own files.
    pub fn refresh(&mut self, now: f64, cached: impl Fn(&str) -> Option<String>) -> Vec<Effect> {
        let mut effects = vec![];
        let players: Vec<Player> = self.players.values().cloned().collect();
        let active =
            crate::pick::choose(&players, self.picked.as_deref(), &self.cfg.players.prefer)
                .map(|i| players[i].bus.clone());

        let want = active
            .as_ref()
            .and_then(|b| self.players.get(b))
            .filter(|_| self.cfg.art.enabled)
            .and_then(|p| {
                Some(ArtKey {
                    url: p.track.art_url.clone()?,
                    id: p.track.id.clone(),
                    title: p.track.title.clone(),
                })
            });
        if want != self.art {
            // Until the fetch says otherwise, the cover that shows stands
            // for the same track under a new URL (Chrome writes a new file
            // for the same picture) and for a new track with the same URL
            // (an album's cover), so neither makes the bar flicker.
            let keeps = match (&self.art, &want) {
                (Some(a), Some(b)) => a.url == b.url || (a.id == b.id && a.title == b.title),
                _ => false,
            };
            if !keeps {
                self.art_path = None;
            }
            self.art_seq += 1;
            if let Some(k) = &want {
                match cached(&k.url) {
                    Some(p) => self.art_path = Some(p),
                    None => effects.push(Effect::FetchArt {
                        url: k.url.clone(),
                        seq: self.art_seq,
                    }),
                }
            }
            self.art = want;
        }

        let cfg = &self.cfg;
        let snap = Snapshot {
            version: crate::version(),
            now,
            players,
            active,
            picked: self.picked.clone(),
            dnd: self.dnd,
            hidden: (self.dnd && cfg.dnd.hide) || (self.sharing && cfg.dnd.screen_share),
            sharing: self.sharing,
            share_watch: self.share_watch,
            art: self.art_path.clone(),
            config_error: self.cfg_error.clone(),
        };
        let icons = &mut self.icons;
        let art_line = crate::bar::art_path_with(&snap, cfg, |p| {
            icons
                .entry(p.key.clone())
                .or_insert_with(|| crate::bar::player_icon(p))
                .clone()
        });
        let mut line = crate::bar::line_with(&snap, cfg, art_line.is_some());
        if self.nudge && snap.hidden && !line.text.is_empty() {
            // A zero-width space: the bar redraws and looks the same.
            line.text.push('\u{200b}');
        }
        let bar = serde_json::to_string(&line).unwrap_or_default();
        if bar != self.bar_line {
            self.bar_line = bar.clone();
            effects.push(Effect::Bar(bar));
        }
        if art_line != self.art_line {
            self.art_line = art_line;
            effects.push(Effect::SignalWaybar);
        }
        self.snap = snap;
        effects
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mpris::props_from_busctl;

    const CHROME: &str = "org.mpris.MediaPlayer2.chromium.instance910";
    const FAKE: &str = "org.mpris.MediaPlayer2.tannoyfake";

    fn chrome_props() -> Props {
        props_from_busctl(include_str!("../fixtures/chrome-player.json"))
    }

    fn fake_props() -> Props {
        props_from_busctl(include_str!("../fixtures/fake-player.json"))
    }

    fn bars(effects: &[Effect]) -> Vec<String> {
        effects
            .iter()
            .filter_map(|e| match e {
                Effect::Bar(l) => serde_json::from_str::<serde_json::Value>(l)
                    .ok()
                    .and_then(|v| v["text"].as_str().map(String::from)),
                _ => None,
            })
            .collect()
    }

    /// Reads a player the way the daemon does when nothing gets in between.
    fn load(m: &mut Model, bus: &str, owner: &str, props: &Props, now: f64) {
        let g = m.begin_load(bus).unwrap();
        assert!(m.track(bus, owner, g));
        assert_eq!(m.loaded(bus, Some(props), None, g, false, now), Next::Done);
    }

    fn status(s: &str) -> Props {
        Props::from([("PlaybackStatus".into(), mpris::MValue::Str(s.into()))])
    }

    fn fetches(effects: &[Effect]) -> Vec<(String, u64)> {
        effects
            .iter()
            .filter_map(|e| match e {
                Effect::FetchArt { url, seq } => Some((url.clone(), *seq)),
                _ => None,
            })
            .collect()
    }

    /// Chrome loaded and refreshed once, with no cover cached.
    fn with_chrome() -> (Model, Vec<Effect>) {
        let mut m = Model::default();
        load(&mut m, CHROME, ":1.39", &chrome_props(), 10.0);
        let fx = m.refresh(10.0, |_| None);
        (m, fx)
    }

    #[test]
    fn a_new_player_fetches_its_cover_and_fills_the_bar() {
        let (m, fx) = with_chrome();
        assert!(fetches(&fx)[0].0.starts_with("file://"));
        assert_eq!(
            bars(&fx),
            vec!["StarTalk · Why We Haven\u{2019}t Reached\u{2026}"]
        );
        // No cover yet, so nothing for the image module.
        assert!(!fx.contains(&Effect::SignalWaybar));
        assert_eq!(m.snap.active.as_deref(), Some(CHROME));
    }

    #[test]
    fn an_unchanged_refresh_does_nothing() {
        let (mut m, _) = with_chrome();
        assert_eq!(m.refresh(11.0, |_| None), vec![]);
    }

    #[test]
    fn a_fetched_cover_signals_waybar_once() {
        let (mut m, fx) = with_chrome();
        let seq = fetches(&fx)[0].1;
        assert!(m.art_fetched(seq, Some("/c/art/a.png".into())));
        let fx = m.refresh(11.0, |_| None);
        assert!(fx.contains(&Effect::SignalWaybar));
        assert_eq!(m.art_line(), Some("/c/art/a.png"));
        // The bar text is the same; only its class gains with-art.
        assert!(m.bar_line().contains("with-art"));
        assert!(!m.refresh(12.0, |_| None).contains(&Effect::SignalWaybar));
    }

    #[test]
    fn a_late_cover_for_an_old_track_is_dropped() {
        let (mut m, fx) = with_chrome();
        let seq = fetches(&fx)[0].1;
        assert!(!m.art_fetched(seq + 1, Some("/c/art/old.png".into())));
        // A new track with no cover: the fetch for the old one comes late.
        let md = Props::from([(
            "Metadata".into(),
            mpris::MValue::Dict(Props::from([(
                "xesam:title".into(),
                mpris::MValue::Str("Next".into()),
            )])),
        )]);
        m.properties(":1.39", mpris::PLAYER_IFACE, &md, 11.0);
        m.refresh(11.0, |_| None);
        assert!(!m.art_fetched(seq, Some("/c/art/old.png".into())));
        assert_eq!(m.art_line(), None);
    }

    #[test]
    fn a_cached_cover_needs_no_fetch() {
        let mut m = Model::default();
        load(&mut m, CHROME, ":1.39", &chrome_props(), 10.0);
        let fx = m.refresh(10.0, |_| Some("/c/art/hit.png".into()));
        assert_eq!(fetches(&fx), vec![]);
        assert!(fx.contains(&Effect::SignalWaybar));
        assert_eq!(m.snap.art.as_deref(), Some("/c/art/hit.png"));
    }

    #[test]
    fn signals_find_their_player_by_unique_name() {
        let (mut m, _) = with_chrome();
        let props = status("Playing");
        assert!(
            m.properties(":1.40", mpris::PLAYER_IFACE, &props, 20.0)
                .is_empty()
        );
        assert_eq!(
            m.properties(":1.39", mpris::PLAYER_IFACE, &props, 20.0),
            vec![CHROME]
        );
        assert_eq!(m.players[CHROME].status, Status::Playing);
        assert!(m.seeked(":1.39", 5_000_000, 21.0));
        assert_eq!(m.players[CHROME].position, 5_000_000);
        assert!(!m.seeked(":1.40", 1, 21.0));
        assert!(m.forget(CHROME));
        assert!(
            !m.seeked(":1.39", 1, 22.0),
            "the owner goes with the player"
        );
    }

    #[test]
    fn do_not_disturb_and_a_share_hide_titles_and_art() {
        let (mut m, fx) = with_chrome();
        m.art_fetched(fetches(&fx)[0].1, Some("/c/art/a.png".into()));
        m.refresh(11.0, |_| None);

        assert!(m.set_dnd(true));
        assert!(!m.set_dnd(true));
        let fx = m.refresh(12.0, |_| None);
        assert!(m.snap.hidden);
        assert!(fx.contains(&Effect::SignalWaybar), "the cover goes away");
        assert!(m.bar_line().contains("\"hidden\""));

        m.set_dnd(false);
        m.set_sharing(true, false);
        m.refresh(13.0, |_| None);
        assert!(m.snap.hidden && m.snap.sharing);

        let mut cfg = Config::default();
        cfg.dnd.screen_share = false;
        assert!(m.reload(cfg, None));
        m.refresh(14.0, |_| None);
        assert!(
            !m.snap.hidden,
            "dnd.screen_share = false lets a share show titles"
        );
        assert_eq!(m.art_line(), Some("/c/art/a.png"));
    }

    #[test]
    fn the_pick_and_the_latest_player() {
        let (mut m, _) = with_chrome();
        load(&mut m, FAKE, ":1.50", &fake_props(), 30.0);
        m.refresh(30.0, |_| None);
        assert_eq!(
            m.snap.active.as_deref(),
            Some(CHROME),
            "both paused: bus order"
        );
        m.properties(":1.50", mpris::PLAYER_IFACE, &status("Playing"), 30.5);
        m.refresh(30.5, |_| None);
        assert_eq!(m.snap.active.as_deref(), Some(FAKE), "playing beats paused");
        assert_eq!(m.pick(Some("chrom")), Ok(Some("chromium".into())));
        m.refresh(31.0, |_| None);
        assert_eq!(m.snap.active.as_deref(), Some(CHROME));
        assert!(m.pick(Some("vlc")).is_err());
        assert_eq!(
            m.picked.as_deref(),
            Some("chromium"),
            "a failed pick keeps the old one"
        );
        assert_eq!(m.pick(None), Ok(None));
    }

    #[test]
    fn a_reload_drops_ignored_players_and_skips_no_ops() {
        let (mut m, _) = with_chrome();
        assert!(!m.reload(Config::default(), None));
        let mut cfg = Config::default();
        cfg.players.ignore = vec!["chromium".into()];
        assert!(m.reload(cfg, None));
        assert!(m.players.is_empty());
        assert!(!m.seeked(":1.39", 1, 1.0));
        assert!(
            m.begin_load(CHROME).is_none(),
            "an ignored player is not read again"
        );
        let fx = m.refresh(15.0, |_| None);
        assert_eq!(bars(&fx), vec![""]);
        assert_eq!(m.snap.active, None);
    }

    #[test]
    fn the_player_icon_is_looked_up_once() {
        let (mut m, _) = with_chrome();
        let mut cfg = Config::default();
        cfg.art.enabled = true;
        cfg.art.fallback = "player".into();
        m.reload(cfg, None);
        m.refresh(1.0, |_| None);
        m.refresh(2.0, |_| None);
        assert_eq!(m.icons.len(), 1, "one entry for chromium, found or not");
        m.reload(Config::default(), None);
        assert!(m.icons.is_empty(), "a reload forgets the icons");
    }

    #[test]
    fn a_broken_config_reaches_the_snapshot() {
        let mut m = Model::default();
        m.cfg.players.ignore = vec!["chromium".into()];
        assert!(m.reload(Config::default(), Some("config.toml: bad".into())));
        assert!(!m.reload(Config::default(), Some("config.toml: bad".into())));
        m.refresh(1.0, |_| None);
        assert_eq!(m.snap.config_error.as_deref(), Some("config.toml: bad"));
        assert!(m.cfg.ignored("chromium"), "the last good config stays");
        assert!(m.reload(Config::default(), None));
        assert_eq!(m.cfg_error, None);
    }

    fn native(bus: &str, status: Status) -> Player {
        Player {
            status,
            name: bus.into(),
            ..Player::new(bus)
        }
    }

    #[test]
    fn a_whole_player_keeps_when_it_started_playing() {
        let mut m = Model::default();
        assert!(m.put(native("spotify", Status::Paused), 5.0));
        assert_eq!(m.players["spotify"].last_playing, 0.0);
        assert!(m.put(native("spotify", Status::Playing), 10.0));
        assert_eq!(m.players["spotify"].last_playing, 10.0);
        // Still playing: the same reading is no change, and the start stays.
        assert!(!m.put(native("spotify", Status::Playing), 20.0));
        assert_eq!(m.players["spotify"].last_playing, 10.0);
        // It stopped at 30.
        assert!(m.put(native("spotify", Status::Paused), 30.0));
        assert_eq!(m.players["spotify"].last_playing, 30.0);
    }

    #[test]
    fn the_player_that_stopped_last_gets_the_keys() {
        // A podcast plays, a clip starts and stops over it, then the podcast
        // is paused: play resumes the podcast, not the clip.
        let mut m = Model::default();
        m.put(native("podcast", Status::Playing), 10.0);
        m.put(native("clip", Status::Playing), 20.0);
        m.put(native("clip", Status::Paused), 25.0);
        m.put(native("podcast", Status::Paused), 30.0);
        m.refresh(30.0, |_| None);
        assert_eq!(m.snap.active.as_deref(), Some("podcast"));

        let mut m = Model::default();
        load(&mut m, CHROME, ":1.1", &Props::new(), 1.0);
        load(&mut m, FAKE, ":1.2", &Props::new(), 1.0);
        for (who, what, at) in [
            (":1.1", "Playing", 10.0),
            (":1.2", "Playing", 20.0),
            (":1.2", "Paused", 25.0),
            (":1.1", "Paused", 30.0),
        ] {
            m.properties(who, mpris::PLAYER_IFACE, &status(what), at);
        }
        m.refresh(30.0, |_| None);
        assert_eq!(m.snap.active.as_deref(), Some(CHROME));
    }

    #[test]
    fn a_reply_older_than_a_signal_is_read_again() {
        let mut m = Model::default();
        let g = m.begin_load(CHROME).unwrap();
        assert!(m.track(CHROME, ":1.39", g));
        let g = m.generation(CHROME);
        m.properties(":1.39", mpris::PLAYER_IFACE, &status("Playing"), 5.0);
        let stale = status("Paused");
        assert_eq!(
            m.loaded(CHROME, Some(&stale), None, g, false, 5.1),
            Next::Again
        );
        assert_eq!(m.players[CHROME].status, Status::Playing);
        assert!(!m.is_loaded(CHROME));
        let g = m.begin_load(CHROME).unwrap();
        assert_eq!(
            m.loaded(CHROME, Some(&status("Playing")), None, g, false, 5.2),
            Next::Done
        );
        assert!(m.is_loaded(CHROME));
    }

    #[test]
    fn one_read_runs_at_a_time_and_failures_are_told() {
        let mut m = Model::default();
        let g = m.begin_load(CHROME).unwrap();
        assert!(m.track(CHROME, ":1.39", g));
        for _ in 0..500 {
            assert!(m.begin_load(CHROME).is_none());
        }
        assert_eq!(m.loaded(CHROME, None, None, g, false, 1.0), Next::Again);
        let g = m.begin_load(CHROME).unwrap();
        assert_eq!(m.loaded(CHROME, None, None, g, false, 2.0), Next::Failed);
        assert!(!m.is_loaded(CHROME));
        assert!(m.plan_retries(CHROME) && !m.plan_retries(CHROME));
        m.retries_done(CHROME);
        assert!(m.plan_retries(CHROME));
    }

    #[test]
    fn a_player_that_left_is_not_brought_back() {
        let mut m = Model::default();
        let g = m.begin_load(CHROME).unwrap();
        // It quits while its owner is asked for.
        m.forget(CHROME);
        assert!(!m.track(CHROME, ":1.39", g));
        assert_eq!(m.cancel_load(CHROME), Next::Done);
        assert!(m.players.is_empty() && m.loads.is_empty() && m.owners.is_empty());
        // It quits while it is read, and another takes the name.
        let g = m.begin_load(CHROME).unwrap();
        assert!(m.track(CHROME, ":1.39", g));
        assert!(m.forget(CHROME));
        assert!(m.begin_load(CHROME).is_none());
        assert_eq!(
            m.loaded(CHROME, Some(&chrome_props()), None, g, false, 1.0),
            Next::Again
        );
        load(&mut m, CHROME, ":1.50", &chrome_props(), 2.0);
        assert!(m.seeked(":1.50", 1, 3.0) && !m.seeked(":1.39", 1, 3.0));
    }

    #[test]
    fn two_names_on_one_connection_both_follow_it() {
        const ONE: &str = "org.mpris.MediaPlayer2.vlc";
        const TWO: &str = "org.mpris.MediaPlayer2.vlc.instance77";
        let mut m = Model::default();
        load(&mut m, ONE, ":1.7", &Props::new(), 1.0);
        load(&mut m, TWO, ":1.7", &Props::new(), 1.0);
        let got = m.properties(":1.7", mpris::PLAYER_IFACE, &status("Playing"), 2.0);
        assert_eq!(got, vec![ONE, TWO]);
        m.forget(TWO);
        m.properties(":1.7", mpris::PLAYER_IFACE, &status("Paused"), 3.0);
        assert_eq!(m.players[ONE].status, Status::Paused);
    }

    #[test]
    fn a_cover_stays_until_its_replacement_is_known() {
        let track = |title: &str, url: &str| {
            Props::from([(
                "Metadata".into(),
                mpris::MValue::Dict(Props::from([
                    ("xesam:title".into(), mpris::MValue::Str(title.into())),
                    ("mpris:artUrl".into(), mpris::MValue::Str(url.into())),
                ])),
            )])
        };
        let mut m = Model::default();
        load(&mut m, FAKE, ":1.2", &track("One", "/a.png"), 1.0);
        m.properties(":1.2", mpris::PLAYER_IFACE, &status("Playing"), 1.0);
        let f = fetches(&m.refresh(1.0, |_| None));
        m.art_fetched(f[0].1, Some("/c/1.png".into()));
        m.refresh(1.1, |_| None);
        // The same track, its picture in a new file with the same contents.
        m.properties(":1.2", mpris::PLAYER_IFACE, &track("One", "/b.png"), 2.0);
        let fx = m.refresh(2.0, |_| None);
        assert!(!fx.contains(&Effect::SignalWaybar));
        assert!(!m.art_fetched(fetches(&fx)[0].1, Some("/c/1.png".into())));
        // Another track over the same file: fetched again.
        m.properties(":1.2", mpris::PLAYER_IFACE, &track("Two", "/b.png"), 3.0);
        let fx = m.refresh(3.0, |_| None);
        assert!(m.art_fetched(fetches(&fx)[0].1, Some("/c/2.png".into())));
        // Another track, another file: the old cover goes at once.
        m.properties(":1.2", mpris::PLAYER_IFACE, &track("Three", "/c.png"), 4.0);
        let fx = m.refresh(4.0, |_| None);
        assert!(fx.contains(&Effect::SignalWaybar));
        assert_eq!(m.art_line(), None);
    }

    #[test]
    fn a_seek_is_not_stamped_on_the_next_track() {
        let (mut m, _) = with_chrome();
        assert!(!m.position(CHROME, Some(("x", "Other")), 305_000_000, 11.0));
        let t = m.players[CHROME].track.clone();
        assert!(m.position(CHROME, Some((&t.id, &t.title)), 5, 11.0));
    }

    #[test]
    fn a_probe_redraws_the_bar_without_the_title() {
        let (mut m, _) = with_chrome();
        assert!(m.set_sharing(true, false));
        m.refresh(11.0, |_| None);
        let hidden = m.bar_line().to_string();
        assert!(m.set_sharing(true, true));
        let fx = m.refresh(12.0, |_| None);
        assert_eq!(bars(&fx), vec!["\u{f075a}\u{200b}"]);
        assert!(!m.bar_line().contains("StarTalk"));
        assert!(m.set_sharing(true, false));
        m.refresh(13.0, |_| None);
        assert_eq!(m.bar_line(), hidden);
    }

    #[test]
    fn the_last_player_to_start_wins() {
        let mut m = Model::default();
        m.put(native("spotify", Status::Playing), 10.0);
        m.put(native("chrome", Status::Playing), 20.0);
        m.refresh(20.0, |_| None);
        assert_eq!(m.snap.active.as_deref(), Some("chrome"));
        m.put(native("spotify", Status::Paused), 25.0);
        m.put(native("spotify", Status::Playing), 30.0);
        m.refresh(30.0, |_| None);
        assert_eq!(m.snap.active.as_deref(), Some("spotify"));
    }

    #[test]
    fn an_ignored_player_is_never_put() {
        let mut m = Model::default();
        m.cfg.players.ignore = vec!["chrome".into()];
        assert!(!m.put(native("chrome", Status::Playing), 1.0));
        assert!(m.players.is_empty());
    }
}
