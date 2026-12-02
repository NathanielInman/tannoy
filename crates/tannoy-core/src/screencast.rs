//! Screen shares, from Hyprland's event socket (`.socket2.sock`).
//!
//! Hyprland writes `screencast>>STATE,KIND` when a client's session copies
//! its first frame, and again with state 0 when the session ends **or copies
//! no frame for 500 ms**. A shared screen that stands still therefore looks
//! stopped until its next frame, and some recorders open a session per
//! frame, so a stop alone never means the share is over.
//!
//! [`Shares`] counts starts and stops, and after the last stop keeps the
//! titles hidden while it finds out:
//!
//! 1. it waits ([`FIRST_HOLD`], doubling each time the share turns out to be
//!    alive, up to [`MAX_HOLD`]);
//! 2. it asks the bar to redraw with nothing new to see ([`Shares::probing`]).
//!    Someone copying the bar's monitor copies that redraw, and Hyprland
//!    reports a start;
//! 3. only when no start follows within [`PROBE`] are the titles shown, so
//!    the frame that shows them is never the one that wakes the share.
//!
//! `screencastv2` adds the target's name, which for a window is its title
//! and can change between a start and its stop, so it is not used.

use std::collections::BTreeMap;
use std::path::PathBuf;

/// Seconds after the last stop before the first probe.
pub const FIRST_HOLD: f64 = 0.5;
/// The longest wait between two probes of a share that stands still.
pub const MAX_HOLD: f64 = 30.0;
/// How long a probe waits for a copied frame.
pub const PROBE: f64 = 1.2;
/// A share taken over from a daemon that restarted, or from before the event
/// socket dropped, whose stop may have been missed. It counts as running
/// until a stop arrives, at most this long.
pub const UNSURE: f64 = 30.0 * 60.0;
/// The same, once a start arrives: most likely that share, which stood still.
pub const UNSURE_AFTER_START: f64 = 120.0;

/// The event sockets to try, best first: this session's Hyprland, then the
/// others under `$XDG_RUNTIME_DIR/hypr`, newest first. The daemon outlives a
/// compositor that restarts, and can start before its environment names one.
pub fn sockets() -> Vec<PathBuf> {
    let own = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").map(PathBuf::from);
    let mut out = vec![];
    let dirs = [
        std::env::var_os("XDG_RUNTIME_DIR").map(|d| PathBuf::from(d).join("hypr")),
        own.is_some().then(|| PathBuf::from("/tmp/hypr")),
    ];
    for dir in dirs.into_iter().flatten() {
        if let Some(sig) = &own {
            out.push(dir.join(sig).join(".socket2.sock"));
        }
    }
    if let Some(dir) = hypr_dir()
        && let Ok(rd) = std::fs::read_dir(dir)
    {
        let mut found: Vec<_> = rd
            .flatten()
            .filter_map(|e| {
                let p = e.path().join(".socket2.sock");
                let t = std::fs::metadata(&p).and_then(|m| m.modified()).ok()?;
                Some((t, p))
            })
            .collect();
        found.sort_by_key(|f| std::cmp::Reverse(f.0));
        out.extend(found.into_iter().map(|(_, p)| p));
    }
    let mut seen = std::collections::BTreeSet::new();
    out.retain(|p| p.exists() && seen.insert(p.clone()));
    out
}

/// Where Hyprland keeps a directory per running instance.
pub fn hypr_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR").map(|d| PathBuf::from(d).join("hypr"))
}

/// The instance an event socket belongs to (its directory's name).
pub fn instance(socket: &std::path::Path) -> String {
    socket
        .parent()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
enum Phase {
    /// Nothing copies the screen.
    #[default]
    Clear,
    /// Waiting since the last stop.
    Hold(f64),
    /// Waiting for the probe's frame.
    Probe(f64),
}

/// The shares running now. Feed it every event line, and call
/// [`Shares::tick`] when [`Shares::deadline`] passes.
#[derive(Debug)]
pub struct Shares {
    /// Starts minus stops, by kind (`monitor`, `window`, ...).
    running: BTreeMap<String, u32>,
    /// A share taken over from earlier counts until this time.
    unsure: Option<f64>,
    phase: Phase,
    hold: f64,
}

impl Default for Shares {
    fn default() -> Self {
        Shares {
            running: BTreeMap::new(),
            unsure: None,
            phase: Phase::Clear,
            hold: FIRST_HOLD,
        }
    }
}

impl Shares {
    /// A share was running when the last reader of this socket stopped
    /// (a restart, a dropped connection).
    pub fn resume(now: f64) -> Shares {
        Shares {
            unsure: Some(now + UNSURE),
            ..Shares::default()
        }
    }

    /// The screen is shared, or may still be: titles stay hidden.
    pub fn sharing(&self) -> bool {
        self.busy() || self.phase != Phase::Clear
    }

    /// The bar should redraw now, with no title, to see whether someone
    /// copies it.
    pub fn probing(&self) -> bool {
        matches!(self.phase, Phase::Probe(_))
    }

    fn busy(&self) -> bool {
        self.unsure.is_some() || self.running.values().any(|n| *n > 0)
    }

    /// When to call [`Shares::tick`].
    pub fn deadline(&self) -> Option<f64> {
        match self.phase {
            Phase::Hold(t) | Phase::Probe(t) => Some(t),
            Phase::Clear => self.unsure,
        }
    }

    /// Time passed.
    pub fn tick(&mut self, now: f64) {
        if self.unsure.is_some_and(|t| now >= t) {
            self.unsure = None;
            self.stopped(now);
        }
        match self.phase {
            Phase::Hold(t) if now >= t => self.phase = Phase::Probe(now + PROBE),
            Phase::Probe(t) if now >= t => {
                self.phase = Phase::Clear;
                self.hold = FIRST_HOLD;
            }
            _ => {}
        }
    }

    fn stopped(&mut self, now: f64) {
        if !self.busy() {
            self.phase = Phase::Hold(now + self.hold);
        }
    }

    /// Applies one line from the event socket.
    pub fn apply(&mut self, line: &str, now: f64) {
        let Some((event, data)) = line.trim_end().split_once(">>") else {
            return;
        };
        if event != "screencast" {
            return;
        }
        let (state, kind) = data.split_once(',').unwrap_or((data, ""));
        match state {
            "1" => {
                *self.running.entry(kind.to_string()).or_default() += 1;
                if self.probing() {
                    // Still there, only still: look less often.
                    self.hold = (self.hold * 2.0).min(MAX_HOLD);
                }
                self.phase = Phase::Clear;
                self.unsure = self.unsure.map(|t| t.min(now + UNSURE_AFTER_START));
            }
            "0" => {
                let known = self.running.get_mut(kind).filter(|n| **n > 0);
                match known {
                    Some(n) => *n -= 1,
                    // The stop of a share that started before this reader.
                    None => self.unsure = None,
                }
                // Also for a share nobody saw start: it may only stand still.
                if self.phase == Phase::Clear {
                    self.stopped(now);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs `time line` pairs and returns when the title showed or hid.
    fn run(events: &[(f64, &str)], until: f64) -> Vec<(f64, bool)> {
        let mut s = Shares::default();
        let mut out: Vec<(f64, bool)> = vec![];
        let mut note = |s: &Shares, t: f64| {
            if out.last().is_some_and(|l| l.1) != s.sharing() {
                out.push((t, s.sharing()));
            }
        };
        let mut events = events.iter().peekable();
        loop {
            let next = events.peek().map(|e| e.0).unwrap_or(until);
            match s.deadline().filter(|d| *d < next) {
                Some(d) => {
                    s.tick(d);
                    note(&s, d);
                }
                None => match events.next() {
                    Some((t, l)) => {
                        s.apply(l, *t);
                        note(&s, *t);
                    }
                    None => return out,
                },
            }
        }
    }

    const HIDDEN: f64 = FIRST_HOLD + PROBE;

    #[test]
    fn recorded_recording() {
        // wf-recorder for 3 seconds on two monitors under Hyprland 0.55:
        // one share, hidden from the first start until the probe after the
        // last stop finds nobody.
        let lines: Vec<(f64, &str)> = include_str!("../fixtures/hyprland-screencast.txt")
            .lines()
            .map(|l| (if l.contains(">>0") { 3.0 } else { 0.0 }, l))
            .collect();
        assert_eq!(run(&lines, 60.0), vec![(0.0, true), (3.0 + HIDDEN, false)]);
    }

    #[test]
    fn a_share_that_stands_still_stays_hidden() {
        // Hyprland 0.57: the stop comes 500 ms after the last frame, and
        // the probe's redraw is the next frame.
        let mut s = Shares::default();
        s.apply("screencast>>1,monitor", 0.0);
        let mut now = 0.5;
        let mut waits = vec![];
        for _ in 0..10 {
            s.apply("screencast>>0,monitor", now);
            assert!(s.sharing(), "hidden while it waits");
            let probe = s.deadline().unwrap();
            waits.push(((probe - now) * 1000.0).round() / 1000.0);
            s.tick(probe);
            assert!(s.probing() && s.sharing(), "hidden while it looks");
            s.apply("screencast>>1,monitor", probe + 0.05);
            assert!(s.sharing() && !s.probing());
            now = probe + 0.55;
        }
        assert_eq!(&waits[..3], &[0.5, 1.0, 2.0]);
        assert_eq!(*waits.last().unwrap(), MAX_HOLD);
        // It really ends: nobody copies the probe, and the next share
        // starts over with the short wait.
        s.apply("screencast>>0,monitor", now);
        s.tick(s.deadline().unwrap());
        s.tick(s.deadline().unwrap());
        assert!(!s.sharing());
        s.apply("screencast>>1,monitor", now + 100.0);
        s.apply("screencast>>0,monitor", now + 100.0);
        assert_eq!(s.deadline(), Some(now + 100.0 + FIRST_HOLD));
    }

    #[test]
    fn a_session_per_frame_never_shows_the_title() {
        // wf-recorder under 0.57 starts and stops for every frame.
        let mut ev = vec![];
        for i in 0..200 {
            let t = i as f64 * 0.02;
            ev.push((t, "screencast>>1,region"));
            ev.push((t + 0.005, "screencast>>0,region"));
        }
        let got = run(&ev, 60.0);
        assert_eq!(got.len(), 2, "{got:?}");
        assert!(got[1].0 > 4.0);
    }

    #[test]
    fn one_stop_does_not_end_another_share() {
        // Two clients on one monitor send the same lines.
        let got = run(
            &[
                (0.0, "screencast>>1,monitor"),
                (0.1, "screencast>>1,monitor"),
                (2.0, "screencast>>0,monitor"),
                (9.0, "screencast>>0,monitor"),
            ],
            60.0,
        );
        assert_eq!(got, vec![(0.0, true), (9.0 + HIDDEN, false)]);
    }

    #[test]
    fn a_window_whose_title_changes_still_ends() {
        let got = run(
            &[
                (0.0, "screencast>>1,window"),
                (0.0, "screencastv2>>1,window,Inbox"),
                (5.0, "screencast>>0,window"),
                (5.0, "screencastv2>>0,window,Inbox (1)"),
            ],
            60.0,
        );
        assert_eq!(got, vec![(0.0, true), (5.0 + HIDDEN, false)]);
    }

    #[test]
    fn a_share_taken_over_lasts_until_its_stop() {
        let mut s = Shares::resume(100.0);
        assert!(s.sharing() && !s.probing());
        s.apply("screencast>>1,window", 101.0);
        s.apply("screencast>>0,window", 102.0);
        assert_eq!(
            s.deadline(),
            Some(101.0 + UNSURE_AFTER_START),
            "still unsure"
        );
        s.apply("screencast>>0,monitor", 110.0);
        s.tick(s.deadline().unwrap());
        s.tick(s.deadline().unwrap());
        assert!(!s.sharing());
        // Its stop never comes: it ends on its own, with a probe.
        let mut s = Shares::resume(0.0);
        s.tick(UNSURE);
        assert!(s.sharing());
        s.tick(s.deadline().unwrap());
        s.tick(s.deadline().unwrap());
        assert!(!s.sharing());
    }

    #[test]
    fn a_stop_nobody_saw_start_is_looked_into() {
        let mut s = Shares::default();
        s.apply("screencast>>0,monitor", 1.0);
        assert!(s.sharing());
    }

    #[test]
    fn other_lines() {
        assert_eq!(
            run(
                &[
                    (0.0, "workspace>>2"),
                    (0.0, "activewindow>>kitty,~"),
                    (0.0, "screencastv2>>1,monitor,DP-2"),
                    (0.0, "screencast>>x"),
                    (0.0, "screencast"),
                ],
                9.0
            ),
            vec![]
        );
    }

    #[test]
    fn instances() {
        assert_eq!(
            instance(std::path::Path::new(
                "/run/user/1000/hypr/abc_1/.socket2.sock"
            )),
            "abc_1"
        );
    }
}
