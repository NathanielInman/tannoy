# Tannoy

`docs/design.md` is the spec; the README is the tour. Read the spec section
for whatever you change.

## Crates

- `bar-anchor` is no longer in this repo: it's the shared
  [bar-anchor](https://github.com/NathanielInman/bar-anchor) crate, pinned by tag in the root `Cargo.toml`.
  Change it there and move the tag; its `Anchor` JSON must stay
  identical across the apps.
- `tannoy-core`: the model, MPRIS parsing (`mpris.rs`), the SMTC and
  macOS helpers (`smtc.rs`, `macos.rs`), the player pick
  (`pick.rs`), the daemon's state and its transitions (`state.rs`: what
  happened in, effects out), the bar line (`bar.rs`), config, cover art, the
  socket protocol, the waybar reader and the swaync, dunst, mako and wpctl
  parsers. No D-Bus, no UI.
- `tannoy`: the daemon (`daemon.rs`: threads and sockets around
  `state::Model`), the CLI and the waybar module (one binary, `tannoy`).
  Players come through the `Source` trait (`source.rs`): MPRIS on Linux
  (`mpris.rs`, zbus glue in `dbus.rs`), SMTC on Windows (`smtc.rs`), Music
  and Spotify on macOS (`macos.rs`). Do not disturb, screen shares and the
  waybar signal are Linux only (`desktop.rs`). A new rule about what the
  daemon shows belongs in `state.rs` with a test, not here.
- `tannoy-board`: the Linux GTK4 layer-shell drawer. The window, its
  placement next to the bar, the open motion and the click outside are
  `bar_anchor::drawer`'s; this crate builds what is in the panel.

## Build and test

`cargo build --workspace --locked`, `cargo test --workspace --locked`,
`cargo clippy --workspace --all-targets -- -D warnings` and `tools/e2e.sh`
(the real daemon, bar and CLI against fake players on a private bus; CI
runs it too). CI also runs `cargo deny check` (`deny.toml`: advisories,
licenses, bans, sources); an ignored advisory needs a reason there. The drawer needs
gtk4-layer-shell; CI gets it from bar-anchor's `gtk4-layer-shell` action, and
releases go through bar-anchor's shared release workflow
(`.github/workflows/release.yml` calls it after the tests and `tools/e2e.sh`).
A release is a `build: X.Y.Z` commit (the workspace version and the lock)
with its notes in `docs/releases/X.Y.Z.md`, written for users, then the tag
`vX.Y.Z`; the release fails without the notes. `packaging/aur/README.md` has
the AUR bump that follows.
`.githooks/pre-push` is a verbatim copy of bar-anchor's `tools/pre-push`:
change it there and copy it back.

Parsers are pure functions over plain data and are tested against real
samples in `crates/tannoy-core/fixtures/` (busctl `GetAll` dumps, a busctl
monitor captures of swaync, dunst and mako, wpctl output). D-Bus values become
`MValue`s in `dbus.rs`; everything after that is testable without a bus.
Add a recorded sample when you touch a parser.

`tools/fake-desktop.py` is a Hyprland event socket and a swaync for e2e.
`tools/fake-player.py` owns an MPRIS name and behaves like a player (it
needs python-gobject). Use it instead of pressing play on real media.

## Isolation

The machine you work on may run an installed Tannoy. Point a dev build
somewhere else with `TANNOY_RUNTIME_DIR`, `TANNOY_STATE_DIR` and
`TANNOY_CACHE_DIR` (and `TANNOY_CONFIG_DIR` for a test config). A dev config
with `[art] signal = 0` keeps a dev daemon from signalling the real waybar.

## Rules

- No subprocesses and no polling in the daemon. Metadata comes from
  signals; the position is read only while the drawer is open.
- Nothing may stall the bar stream. D-Bus calls have a 3 second timeout and
  run on helper or connection threads, never while a signal stream waits;
  downloads run on their own thread.
- `tannoy art` runs on waybar's main thread: it must answer in well under a
  second and never start the daemon.
- What a player sends is untrusted (a web page writes it): clean it where it
  is parsed, and never touch its files under the daemon's lock.
- "No answer" is not "no": a read that times out keeps what was known, and
  hiding stays on when in doubt.
- Do not disturb and screen shares hide titles and covers everywhere they
  reach the screen. A new surface that shows track text checks
  `snapshot.hidden`.
- Hands off other programs: Tannoy reads notification daemons, Hyprland
  and waybar but never changes their state (no `SetDnd`, no compositor
  commands; the one exception is the mouse binds `bar_anchor::outside` has in
  Hyprland while the drawer is open, which must go when it closes or exits),
  and never calls a name nobody owns (the bus could start it). Users
  run different tools alongside it; the only things it sends are the player
  controls the user asks for, waybar's redraw signal and the user's own
  `output.command`.
- The notification daemon (swaync, dunst, mako) is optional. None running
  means do not disturb is off, never an error.

## When behavior changes

Update in the same commit:

- `docs/design.md` for a new config key, protocol message, signal or rule.
- The README for anything a new user meets (CLI, keys, install, config).
- `packaging/man/tannoy.1` and the three files in `packaging/completions`
  for a new command or flag (a test fails until each one mentions it).
- `docs/assets/hero.py` when the drawer or the bar module looks different,
  then run `python3 docs/assets/hero.py` to rewrite `hero.svg` (never edit
  the SVG by hand).

Commits are conventional, scoped by area: `anchor`, `core`, `mpris`,
`pick`, `art`, `cli`, `daemon`, `board`, `docs`, `ci`.

## Platforms

The suite targets Linux, Windows and macOS. `platforms` in
`docs/assets/suite.toml` lists where this app builds today, and `planned`
what a port still owes; CI and the pre-push hook hold it to `platforms`. The Windows and macOS ports
here are frozen: keep them compiling, add nothing to them.

- Turn the hook on once per clone: `git config core.hooksPath .githooks`.
  Before a push it runs clippy for every platform listed (needs
  `rustup target add x86_64-pc-windows-gnu aarch64-apple-darwin` and, for
  crates with C code, `mingw-w64-gcc`). A failure there is a broken build on
  that platform: fix it, don't push past it with `--no-verify`.
- Code for one platform goes behind `#[cfg(...)]`, helpers included: a
  function only Linux calls is dead code on Windows, and `-D warnings` fails
  the build there.
- A test that needs something one platform has (a Linux-only binary, Unix
  socket behavior, a POSIX shell, a path layout) is gated with `#[cfg(...)]`
  or skips elsewhere.
