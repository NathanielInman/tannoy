# Tannoy design

Tannoy is a now-playing widget for a Wayland bar. The bar shows the cover
and `artist · title`; clicking it opens a drawer that springs out of that
icon with the cover, a scrub bar, the controls and the players. This
document is the reference for how it works and why. The README is the tour;
this is the spec.

## Goals

1. **Signals, not polling.** Metadata, state, players and do not disturb all
   arrive as signals. Nothing samples on a timer while the drawer is
   closed. (After a screen share the daemon wakes a few times to learn
   whether it is over; see Screen share.)
2. **The player you meant.** Commands and the bar follow the user's pick,
   else the most recently playing player, so two open players never fight
   over the media keys.
3. **Private by default.** Do not disturb and screen shares hide the title
   and the cover everywhere they would show on screen.
4. **Zero setup.** Every MPRIS player is found on its own, and the drawer
   has the look every drawer in the suite shares.
5. **Hands off.** Tannoy reads other programs (players, the notification
   daemon, Hyprland,
   waybar's config) and changes none of them except through the player
   controls the user presses. One exception: while the drawer is open it has
   three mouse binds in Hyprland (see Anchoring), which go when it closes.

## Non-goals

- **Not a player.** Tannoy controls players over MPRIS. It never plays
  audio, keeps a library or a queue.
- **Not a mixer.** The output row names the default device and runs your
  own switcher. Volume stays with the bar's audio module.
- **No lyrics, no scrobbling.** Both need network services Tannoy does not
  talk to.

## Architecture

```mermaid
flowchart LR
  P["MPRIS players"] -- "PropertiesChanged, Seeked" --> D["tannoy daemon"]
  S["swaync, dunst or mako"] -- "SubscribeV2, PropertiesChanged" --> D
  Y["Hyprland event socket"] -- "screencast" --> D
  N["dbus-daemon"] -- "NameOwnerChanged" --> D
  D <-- "local socket, JSON lines" --> B["tannoy-board (GTK4 layer-shell)"]
  D -- socket --> W["tannoy bar<br/>waybar custom module"]
  D -- "SIGRTMIN+12" --> I["waybar image module<br/>runs tannoy art"]
  D <-- socket --> C["tannoy CLI, media keys"]
  C -. "anchor from" .-> H["Hyprland, sway or niri IPC"]
```

| Crate | Role |
|---|---|
| [`bar-anchor`](https://github.com/NathanielInman/bar-anchor) | Anchoring and panel placement, shared by the waybar apps and pinned by tag in the root `Cargo.toml`. |
| `tannoy-core` | The model, MPRIS parsing, the player pick, the daemon's state (`state::Model`: events in, effects out), the bar line, config, cover art, the socket protocol, the waybar reader and the swaync, dunst, mako and wpctl parsers. No D-Bus, no UI. |
| `tannoy` | The `tannoy` binary: daemon, CLI and waybar module. Owns the threads, the sockets and the platform's player source (`source.rs`: MPRIS over zbus on Linux, SMTC on Windows, Music and Spotify on macOS), and carries out the model's effects (fetch a cover, send a bar line, signal waybar). |
| `tannoy-board` | The Linux drawer: GTK4 on `gtk4-layer-shell`, overlay layer, namespace `tannoy`, holds the keyboard while open (`bar_anchor::outside`). |

## Paths

| What | Where | Override |
|---|---|---|
| Config | `~/.config/tannoy/config.toml` | `TANNOY_CONFIG_DIR` |
| User stylesheet | `~/.config/tannoy/style.css` (and `~/.config/bar-anchor/style.css` for every drawer) | `TANNOY_CONFIG_DIR` |
| Picked player | `$XDG_STATE_HOME/tannoy/state.json` | `TANNOY_STATE_DIR` |
| Logs | `$XDG_STATE_HOME/tannoy/daemon.log`, `board.log` (over 1 MB, moved to `.1` when next opened) | `TANNOY_STATE_DIR` |
| Cover cache | `$XDG_CACHE_HOME/tannoy/art/` | `TANNOY_CACHE_DIR` |
| Socket | `$XDG_RUNTIME_DIR/tannoy/tannoy.sock` | `TANNOY_RUNTIME_DIR` |
| Daemon lock | `$XDG_RUNTIME_DIR/tannoy/daemon.lock` | `TANNOY_RUNTIME_DIR` |
| The share now running | `$XDG_RUNTIME_DIR/tannoy/share` | `TANNOY_RUNTIME_DIR` |

The runtime, state and cover directories are mode 0700, the socket and the
logs 0600. With `TANNOY_RUNTIME_DIR` set the drawer also keeps its part of
what the drawers share (`BAR_ANCHOR_RUNTIME_DIR`) there, so a development
drawer neither closes the installed ones nor clears their mouse binds. The
daemon holds an
`flock` on the lock file for its lifetime: the bar module and a media key can
both start a daemon at the same moment, and the loser exits instead of
unlinking the winner's socket.

A `tannoy daemon` that finds the lock taken exits with status 75, not 1:
`packaging/systemd/tannoy.service` uses `Restart=always` with
`RestartPreventExitStatus=75` and `SuccessExitStatus=75`, so whichever
daemon starts first (the unit, the bar, a media key) is the one, and the
unit neither loops nor reports a failure when it is not.

## Platforms

Linux is what Tannoy is made for. The Windows and macOS builds are
**experimental and frozen**: a daemon and a CLI that CI builds and tests and
nobody has run on a real desktop. They stay as long as they cost nothing;
no bar or drawer is planned for them.

Players reach the daemon through one trait, `Source` (`crates/tannoy/src/source.rs`):
it starts the watchers, reads the players there are, reads a position on
request and carries out a control (play/pause, next, previous, raise,
shuffle, loop, go to a position). The daemon, the model, the pick, the
bar line, the cover cache, the protocol and the CLI are the same
everywhere.

| | Linux | Windows | macOS |
|---|---|---|---|
| Players | every MPRIS player (`mpris.rs`) | every app in the system media transport controls (`smtc.rs`) | Music and Spotify (`macos.rs`) |
| Changes from | D-Bus signals | SMTC events (sessions, media properties, playback info, timeline) | each app's distributed notification |
| Controls | MPRIS methods | SMTC `Try...Async` calls | AppleScript |
| Cover | `mpris:artUrl`, copied or downloaded | the session's thumbnail, cached under `smtc:<app, title, artist, album>` | Spotify's `artwork url` (downloaded); Music's artwork data, cached under `com.apple.Music:<persistent ID>` |
| Raise | `Raise` where the player has it | no | AppleScript `activate` |
| Socket | Unix socket, 0600 | localhost TCP port and a random token in `%LOCALAPPDATA%\tannoy\run\tannoy.port`; a client's first line is `AUTH <token>` | Unix socket, 0600 |
| Lock | `flock` | the lock file opened with no sharing | `flock` |
| Do not disturb, screen shares | swaync, dunst, mako; Hyprland | not yet | not yet |
| Bar and drawer | waybar module, layer-shell drawer | not yet: `tannoy status` and the media commands | not yet: `tannoy status` and the media commands |
| Config reload | inotify | `tannoy restart` | `tannoy restart` |

Windows keeps its files under `%APPDATA%\tannoy` (config) and
`%LOCALAPPDATA%\tannoy` (`state`, `cache`, `run`); macOS uses the XDG
layout, like Linux, with the socket under `$TMPDIR`.

macOS's own Now Playing (the private MediaRemote framework) would see every
player, browsers included, but since macOS 15.4 it answers only Apple's
own processes. Working around that means a helper run through a
system binary that still has access, which is a subprocess and a
private-API dependency for the daemon. Tannoy instead follows the two
players that publish their state: Music and Spotify post a distributed
notification on every change, so the bar still updates from signals.
AppleScript runs on the main thread, gives up after 3 seconds, and is only
sent to an app that is running (AppleScript would launch one that is not).
The first control asks for Automation permission.

The Windows source keeps the WinRT callbacks small: each queues a message
for one worker thread, which reads the session and reports it. Every WinRT
call waits at most 3 seconds.

## MPRIS

The daemon keeps one session-bus connection (zbus 6, each call and each
signal read driven on its own thread with `zbus::block_on`, every
method call limited to 3 seconds) and six signal streams:

| Signal | Match | Effect |
|---|---|---|
| `NameOwnerChanged` | `org.freedesktop.DBus` | A name under `org.mpris.MediaPlayer2.` gaining an owner is loaded; losing one forgets the player. `org.erikreider.swaync.cc` or `org.freedesktop.Notifications` coming or going rereads do not disturb. |
| `PropertiesChanged` | path `/org/mpris/MediaPlayer2` | `Metadata`, `PlaybackStatus`, `Rate`, `Shuffle`, `LoopStatus`, `Can*` on the Player interface; `Identity`, `DesktopEntry` and `CanRaise` on the root interface. An invalidated property makes the daemon read the player again. |
| `Seeked` | `org.mpris.MediaPlayer2.Player` | The new position. |
| `SubscribeV2`, `Subscribe` | `org.erikreider.swaync.cc` | swaync's do not disturb (the second argument). |
| `PropertiesChanged` | path `/org/freedesktop/Notifications` | dunst's `paused` on `org.dunstproject.cmd0`. |
| `PropertiesChanged` | path `/fr/emersion/Mako` | mako's `Modes` invalidated: read again on a helper thread. |

Signals carry the sender's unique name (`:1.39`), so loading a player first
asks `GetNameOwner` and records the mapping, then calls `GetAll` on both
interfaces. Loading runs on a helper thread: a hung player costs a thread,
never the bar. `org.mpris.MediaPlayer2.playerctld` is always ignored because
it mirrors another player. A connection may own several player names; its
signals go to all of them.

A reply can be older than a signal that arrived while it was on its way, so
each player has a generation that every signal from it (and its name changing
hands) moves on. `loaded` applies a reply only if the generation is the one
it was asked at, and the player is read again otherwise (up to 5 times, then
the last answer counts). One read of a player runs at a time. A player that
does not answer within 3 seconds stays tracked but not loaded: it is tried
again after 2, 5, 15 and 60 seconds and whenever it signals, and commands
other than play and pause say it is not answering.

Everything a player sends is untrusted: through a browser, any web page
writes it. Text is cleaned as it is parsed (`text::clean`: control characters
and line breaks become spaces, bidirectional overrides go, 500 characters at
most), lists keep 32 entries, a length of a week or more is a live stream's
and counts as none, and an art URL that cannot be fetched (`data:`) or is over
4 KB is dropped.

A signal stream that ends is opened again after 2 seconds. If the bus itself
no longer answers (`GetId` fails: the session ended and left the daemon
behind), the daemon tells the drawer to quit and exits instead of retrying
forever; the next session's bar starts a new one.

MPRIS never signals the position. While the drawer reports it is visible
(`board_visible`), the daemon reads `Position` from the active player about
once a second; the drawer extrapolates between readings from `position`,
`position_at` and `rate`. With the drawer closed the position is only what
the last status change, `Seeked` or command left behind.

The parsers in `tannoy_core::mpris` take plain values (`MValue`), not zbus
types, and are tested against `GetAll` dumps recorded with
`busctl --json=pretty` (see `crates/tannoy-core/fixtures/`).

A track reads as a **podcast** when its `mpris:trackid` contains `episode`
or `podcast` (Spotify episodes are `/com/spotify/episode/...`), a genre
contains "podcast", or it is longer than 20 minutes and has no album (a
podcast or a talk in a browser tab).

## Player pick

`tannoy_core::pick::choose`:

1. The **pick**, stored by key, wins while any player with that key exists,
   whatever its state. The key is the bus name after the prefix, up to
   `.instance` and lowercased: `chromium.instance910` is `chromium`, so the
   pick survives a restart.
   When two running players share a key, picking one by its whole suffix (or
   its chip) stores the suffix; once that one is gone it counts for the key.
2. Otherwise a playing player: the first in `players.prefer`, else the one
   that most recently started playing (a player that repeats `Playing` with
   each track has not).
3. Otherwise, among the rest: the first in `players.prefer`, then the one
   that stopped playing most recently, then paused over stopped, then
   bus-name order.

`tannoy pick <query>` matches a key, a bus-name suffix or an `Identity`
("Chrome"), exactly or as a prefix, case-insensitively. `auto` (or `none`)
clears the pick. The pick is saved to `state.json` as `{"picked": "spotify"}`.

Every command goes to the active player. Seeking reads `Position` fresh
first, for a relative and an absolute target alike, clamps the target to the track (one second short of the end, since
seeking past it skips the track in most players) and uses `SetPosition` when
the track id is usable, else `Seek` with the difference. The new position is
kept only if the player still plays that track. A change of `Rate` first
settles the position at the old rate.

## The bar

`tannoy bar` subscribes to the daemon and prints a waybar JSON line whenever
it changes. If the daemon is not running it starts one (detached, in its own
session), at most every 10 seconds, so a crash heals itself; while it
cannot connect it prints an empty `offline` line and retries every 2
seconds.

## Upgrades

Installing a new `tannoy` replaces the file (`install` and `cargo install`
write a new one), and Linux then shows a running copy's `/proc/self/exe` as
`<path> (deleted)`. That is how each process knows it runs old code, and
`tannoy_core::paths::exe` strips the suffix to find the new binary:

- The daemon checks before every refresh, so the next player event after an
  install makes it send the drawer `quit` and exit. Nothing polls for it.
- `ping` replies `stale: true` from a replaced daemon. Commands (media keys,
  clicks) ping first and swap a stale daemon for the new one before they
  send, so the first key after an install already reaches new code.
- `tannoy bar` re-executes itself in the same process (waybar keeps its
  pipe) when its stream ends and its own binary was replaced, and the new
  bar starts the new daemon.
- The drawer exits on `quit`; the daemon starts the new one on the next
  click.

`tannoy --version`, `ping` and the drawer's subscription each carry their
build (the version and the commit), and `tannoy doctor` fails when the
command, the daemon and the drawer are not the same one.

`tannoy restart` does the same by hand: it sends `quit`, waits for that
daemon's end of the socket to close, and starts a new one. A 0.1 daemon does
not know `quit` and has to be stopped once with `pkill -f 'tannoy daemon'`.

| State | Text | Class |
|---|---|---|
| No player, a stopped player, or an empty track | empty (waybar hides the module) | `stopped` |
| Do not disturb is on and `dnd.hide` | `bar.icon_hidden`, then `dnd.text` | `hidden` |
| Playing | `bar.icon_playing`, then `artist · title` | `playing` |
| Paused | `bar.icon_paused`, then `artist · title` | `paused` |
| Daemon unreachable | empty | `offline` |

The class is a list: the state, then `with-art` while `tannoy art` prints a
cover. Waybar cannot style a group by what its modules show (a group of
empty modules keeps its padding and border), so a bar that wants the cover
and text in one pill draws the pill on the modules and uses `with-art` to
join them.

The text is `artist`, `bar.separator` and `title` (or whichever exists),
shortened by `tannoy_core::text::ellipsize`: at most `bar.max_chars`
characters, cut at the last word boundary with `…`, with a dangling
separator dropped. Only a single word longer than the limit is cut inside
itself. The tooltip is the full title, artist, album and player; while
hidden it only says why: do not disturb or a screen share. Text and tooltip
are escaped for Pango markup.

## Do not disturb

The rule from the script Tannoy replaced: while do not disturb is on, the
title stays off screen. With `dnd.hide = true` (the default):

- the bar shows only the hidden glyph, with no title in the tooltip;
- `tannoy art` prints no cover, so the image module hides;
- the drawer shows a "Hidden" card instead of the cover and title, and keeps
  the controls, players and output row;
- `tannoy status` prints "hidden while do not disturb is on" and no track,
  and `tannoy status --json` has no tracks (`Snapshot::redacted`). The socket
  itself still carries them, to the drawer.

The drawer leaves the track page at once, without its crossfade, and empties
it. When the daemon goes away the drawer shows no track until the next one
says what may be shown.

Tannoy only reads do not disturb; it never sets it.

Do not disturb comes from whichever notification daemon runs; they all own
`org.freedesktop.Notifications`, so only one does at a time, and each is
told apart by its own interface (`tannoy_core::swaync`, `tannoy_core::dnd`):

| Daemon | Read at startup and when it appears | Then follows |
|---|---|---|
| swaync | `GetDnd` on `org.erikreider.swaync.cc` | `SubscribeV2` (or `Subscribe`), the second argument |
| dunst | `paused` on `org.dunstproject.cmd0` | PropertiesChanged with `paused` |
| mako | `Modes` on `fr.emersion.Mako`: on when it has `dnd.mako_mode` | PropertiesChanged invalidating `Modes`, then `Modes` again |

Before calling any of them the daemon asks `NameHasOwner`: a call to a name
nobody owns can make the bus start that service, and Tannoy never starts
other programs. With none running, do not disturb is off. One that runs and
does not answer is not "off": do not disturb stays as it was (at the start:
on), and it is asked again after 2, 10 and 30 seconds.

## Screen share

Under Hyprland the daemon also reads Hyprland's event socket
(`.socket2.sock` beside the IPC socket), on its own thread, for the line
`screencast>>STATE,KIND`. With `dnd.screen_share = true` (the default), a
share hides titles exactly as do not disturb does (the bar, `tannoy art`, the
drawer and `tannoy status`). The snapshot's `sharing` says whether a share is
running, and `hidden` covers both reasons. The bar's tooltip, the drawer's
card and `tannoy status` say which one is hiding the title. Notifications are
left to the notification daemon: Tannoy does not turn on do not disturb for a
share.

**A stop is not the end.** Hyprland sends state 1 when a client's session
copies its first frame, and 0 when the session ends or has copied no frame
for 500 ms. Clients wait for something to change on screen before they copy,
so a slide that stands still "stops" half a second after it appears, and some
recorders (wf-recorder, and grim for its one picture) open a session per
frame. `tannoy_core::screencast::Shares` counts starts and stops by kind, and
after the last stop:

1. keeps titles hidden for 0.5 seconds;
2. asks the bar to redraw with nothing new to see (the hidden glyph gains a
   zero-width space) and waits 1.2 seconds. A client copying that monitor
   copies the redraw, and Hyprland sends 1: the share is alive, and the next
   wait is twice as long, up to 30 seconds;
3. shows titles only when nothing copied the redraw. The frame that shows a
   title is therefore never what wakes the share.

So titles come back about 2 seconds after a share that kept moving, and up to
half a minute after one that stood still. A screenshot hides them for about 2
seconds. The bar and the probe only run while something is copying, so this
costs nothing otherwise.

`screencastv2` adds the target, which for a window is its title and can
change between its start and its stop, so it is ignored. Lines are read as
bytes: Hyprland cuts them at 1024 bytes, inside a character or not.

The daemon outlives the compositor and can start before its environment names
one, so it looks for a socket that accepts: this session's signature first,
then every directory in `$XDG_RUNTIME_DIR/hypr`, newest first. When the socket
closes it looks again, and with none it sleeps in inotify until a directory
appears. `share_watch` in the snapshot says whether a socket is open;
`tannoy doctor` reports that and not its own environment.

While a share runs its Hyprland's name is in `$XDG_RUNTIME_DIR/tannoy/share`,
so a daemon that starts in the middle of it (`tannoy restart`, an upgrade, a
crash) hides from its first snapshot, until a stop arrives or at most 30
minutes (2 minutes after a start, which is most likely that share again).

What this cannot do: Hyprland reports a share once the client is already
copying, so its first frames can show the title; a share that began before
the first daemon of the session is not known until its next start; a probe
cannot be seen while a fullscreen window covers the bar; and other compositors
report nothing. Hyprland's own `no_screen_share` layer rule on the `waybar` and
`tannoy` namespaces keeps both out of every capture, and is what to use when
it must never happen.

## Cover art

The active track's `mpris:artUrl` is cached into `$XDG_CACHE_HOME/tannoy/art/`
on a helper thread:

- `file://` (Chrome writes a temporary file per cover; local players point at
  the album folder): copied, under a name made from its contents. Chrome
  writing the same picture to a new file gives the same path, so nothing
  redraws; a player writing a new picture over the same file gives a new one.
  Only a regular file is opened (never a FIFO or a device). A file that is not
  readable yet gets three more tries 300 ms apart.
- `https://` and `http://` (Spotify's `i.scdn.co`): downloaded with ureq and
  rustls, `art.timeout` seconds, at most 5 redirects, named after the URL. A
  redirect from the internet to this machine or its network is refused; a
  cover that is on the network in the first place (a media server) is not.

A cover is wanted again when the URL, the track id or the title changes. The
old one stays up until the fetch ends when the URL or the track is the same,
and goes at once otherwise. Nothing under the daemon's lock touches the
player's file, which may be on a mount that hangs; at most 4 fetches run at
once.

Only PNG, JPEG, WebP, GIF and BMP are kept (by their first bytes), of at most
10 MB, 8192 pixels a side and 25 megapixels by their own header: gdk-pixbuf,
which waybar draws with, aborts on a huge one. The newest 200 files stay, at
most 100 MB; older ones are pruned after each fetch.

`tannoy art` asks the daemon (400 ms deadline, never starts it, since waybar
runs it on its main thread) and prints the cover's path, or with no cover
`$XDG_CACHE_HOME/tannoy/art/none`, which is never created: waybar hides an
image module whose path does not exist, but an empty line leaves the
previous image up. There is no cover with no active track, a stopped
player, do not disturb hiding titles, or `art.enabled = false`. With no cover, `art.fallback = "player"`
prints the player's app icon from the hicolor theme or `/usr/share/pixmaps`,
and any other value is an image path.

When what `tannoy art` would print changes, the daemon sends
`SIGRTMIN+art.signal` to each waybar process of the same user that catches
it (read from `SigCgt` in `/proc/<pid>/status`, since an uncaught real-time
signal kills the process). Waybar catches `SIGRTMIN+1` and up.

## Anchoring

As in Roundhouse: `tannoy toggle` asks Hyprland's IPC socket for the cursor,
its monitor and the bar's layer surface (`bar.namespace`) while the cursor
is still on the icon, and sends the `Anchor` with the request. The drawer
covers the monitor with a transparent overlay surface, places the panel
next to the bar centered on the click (`bar_anchor::place`), and unfolds it
from the click point, coming in from the bar's side (`bar_anchor::drawer`;
nothing is drawn scaled). Under another compositor, or with `--center`, it
opens centered.

A click anywhere outside the panel, on any monitor, closes the drawer and
still lands where it was aimed (`bar_anchor::outside`). The surface takes the
pointer on the panel only; while the drawer is open Hyprland binds the mouse
buttons to a non-consuming event, which reports presses elsewhere, and closing
gives up the keyboard and the pointer before the close animation. A press on
the bar icon closes the drawer, and the toggle the bar then sends for that
press is dropped. Without Hyprland's Lua config (0.55) the surface takes the
pointer everywhere: a click on its own monitor closes it and is spent. The
same with a touch screen attached, since Hyprland reports mouse presses only.
The binds are Hyprland's and outlive the process, so a drawer that is told to
quit removes them before it exits.

Sway and niri do not tell a client where the cursor is, or where layer
surfaces are, so there the anchor is coarser (`bar_anchor::anchor` picks the
compositor from `HYPRLAND_INSTANCE_SIGNATURE`, `NIRI_SOCKET` or `SWAYSOCK`):

- The monitor is the focused output. Moving onto a bar focuses its output
  under sway's default `focus_follows_mouse yes`, and a click focuses it
  under niri, before waybar runs `on-click`.
- The edge is waybar's `position` (`top` when unset). Sway also reports the
  space bars take from the visible workspace, so its edge and size come from
  there when the config has none.
- The click point is a stand-in: the middle of the bar's thickness, at the
  start, middle or end of the bar for a module in `modules-left`,
  `modules-center` or `modules-right` (`waybar::BarLayout::hint`, which
  finds the bar whose module runs `tannoy bar`, inside a `group/` too).

`docs/research/compositor-anchoring.md` has the sources, and a probe that
could find the exact icon on both.

## Look

The drawer has the look every drawer in the suite shares
(`bar_anchor::look`): its palette as `@ba_` CSS tokens and a base
stylesheet for the panel, header, notice line, footer, section labels and
scrollbars. It does not follow waybar's colors or font. Tannoy's own
`style.css` styles only its own widgets (the cover, the scrub bar, the
controls, the cards and the player chips) and uses the tokens: the lamp is
`go` while playing, `frost` while paused, `caution` while hidden and `idle`
with nothing playing. Layers, lowest first: the tokens and the base,
Tannoy's `style.css`, `theme.font`, then `~/.config/bar-anchor/style.css`
(every drawer) and `~/.config/tannoy/style.css` (this one). An edit to
either override file applies at once (`bar_anchor::look` watches them), and
so does a new `theme.font` (the drawer watches the config).

## Output device

The drawer, not the daemon, runs `wpctl inspect @DEFAULT_AUDIO_SINK@` and
`wpctl get-volume @DEFAULT_AUDIO_SINK@` on a helper thread when it opens,
and shows `node.description` (else `node.nick`, else `node.name`), the
volume and a Bluetooth glyph when `device.api` is `bluez5`. The Change
button closes the drawer (the switcher usually needs the keyboard), runs
`output.command` with `sh -c`, and reads the device again when it exits. The
button is there when the command's program is (a bare name is taken on trust;
the default names a script of one waybar setup).

## Protocol

Newline-delimited JSON on the socket, one request per line, one reply per
request. Shapes follow Roundhouse's and Switchyard's.

```json
{"cmd":"ping"}
{"cmd":"snapshot"}
{"cmd":"art"}
{"cmd":"subscribe","kind":"bar"}
{"cmd":"subscribe","kind":"board"}
{"cmd":"toggle","anchor":{"monitor":"DP-2","edge":"bottom","x":1720,"y":1417,"width":2560,"height":1440,"reserved":[0,0,0,40],"center":false}}
{"cmd":"show","anchor":null}
{"cmd":"hide"}
{"cmd":"board_visible","visible":true}
{"cmd":"play_pause"}
{"cmd":"next"}
{"cmd":"previous"}
{"cmd":"raise"}
{"cmd":"shuffle","on":null}
{"cmd":"loop","status":"Playlist"}
{"cmd":"seek","offset":-15.0}
{"cmd":"set_position","position":90.0}
{"cmd":"pick","player":"spotify"}
{"cmd":"pick","player":null}
{"cmd":"quit"}
```

`toggle` and `show` may carry `session` (`wayland_display`, `hyprland`,
`sway`, `niri`), the desktop session of the click: a drawer is started in that
one, not in the one the daemon started in. `subscribe` may carry the
subscriber's `version`.

Replies are `{"ok":true}` with optional `snapshot`, `version`, `art`,
`error`, or `stale` and `board` (the drawer's version) in a `ping` reply (see
Upgrades). A client waits 12 seconds for one: the daemon may spend 3 on its
first scan, 3 on reading a position and 3 on the command. The drawer shows the
`error` of a command the user gave in its notice line for 4 seconds, over a
config problem, which comes back after. Commands wait up to 3 seconds for the daemon's first scan of the
bus, so a media key that starts the daemon still reaches a player.

A `board` subscription receives `{"event":"snapshot","snapshot":{...}}` on
every change, plus `{"event":"show",...}`, `{"event":"toggle",...}`,
`{"event":"hide"}` and `{"event":"quit"}` (the drawer exits). The drawer
follows its subscription with `bar_anchor::link`: it skips a line it cannot
read (a newer daemon's event) instead of dropping the link, tries again every
0.8 s while the daemon is away, and says `board_visible` again when the link
comes back with the drawer open. A quit event, SIGTERM and SIGINT all leave
through `bar_anchor::drawer`, which gives the mouse binds back first. A `bar` subscription receives waybar JSON lines, already
formatted, only when they change. Each subscriber has its own writer
thread and a queue of 64 lines, so a reader that stops reading never holds
up the daemon or the other subscribers; one that falls that far behind is
dropped (a bar reconnects). The daemon reads each subscriber's end too, so one
that goes away is dropped at once, and with the last drawer goes the reading
of positions. When a toggle arrives and no drawer is
subscribed, the daemon starts `tannoy-board` (next to `tannoy`, else on
`PATH`) and holds the show until it subscribes.

The snapshot (`tannoy status --json`) is `version`, `now`, `players` (each
with `bus`, `key`, `name`, `desktop_entry`, `status`, `track`, `position`,
`shuffle` and `loop_status` (null when the player has neither),
`position_at`, `rate`, the `can_*` flags and `last_playing`), `active`,
`picked`, `dnd`, `hidden`, `sharing`, `share_watch`, `art` and
`config_error`. Positions and lengths
are microseconds, times are Unix seconds.

## Config keys

| Key | Default | Meaning |
|---|---|---|
| `bar.max_chars` | `40` | Longest bar text in characters |
| `bar.separator` | `" · "` | Between artist and title |
| `bar.icon_playing` | `""` | Glyph before the text while playing |
| `bar.icon_paused` | `""` | Glyph before the text while paused |
| `bar.icon_hidden` | `"\U000F075A"` | What do not disturb leaves in the bar |
| `bar.namespace` | `"waybar"` | The bar's layer-shell namespace, for anchoring |
| `dnd.hide` | `true` | Hide title and cover while do not disturb is on |
| `dnd.text` | `""` | Text after `icon_hidden` while hidden |
| `dnd.screen_share` | `true` | Hide title and cover while the screen is shared (Hyprland) |
| `dnd.mako_mode` | `"do-not-disturb"` | The mako mode that means do not disturb |
| `art.enabled` | `true` | Cache covers for `tannoy art` and the drawer |
| `art.signal` | `12` | `SIGRTMIN+N` sent to waybar on a cover change; `0` sends nothing |
| `art.fallback` | `"none"` | No cover: `none`, `player` (app icon) or an image path |
| `art.timeout` | `5` | Seconds for an https download |
| `players.ignore` | `[]` | Keys or bus-name suffixes never tracked (`playerctld` always is) |
| `players.prefer` | `[]` | Keys that win when nothing is picked, first listed first, within playing and then within the rest |
| `drawer.width` | `400` | Panel width in logical pixels |
| `drawer.max_height` | `0.85` | Largest height as a fraction of the monitor |
| `drawer.gap` | `8` | Gap between the bar and the panel |
| `drawer.skip` | `15` | Seconds the podcast buttons jump |
| `drawer.skips` | `"auto"` | Skip buttons: `auto` (podcasts), `always`, `never` |
| `output.command` | `"~/.config/waybar/scripts/audio-switch.sh output"` | Run by the Change button; empty hides it |
| `theme.font` | none | The drawer's font family; none keeps the suite's |

Unknown keys are errors, and so is a file that cannot be read: the drawer and
`tannoy doctor` say what is wrong, and the last config that parsed stays in
use (at the start, the defaults). The daemon rereads the config when
inotify reports a change in its directory (the directory, not the file, so
an editor that saves by renaming a new file over the old one is seen; for a
symbolic link, the target's directory too), and
applies it only if it parses to something different. If the directory does
not exist yet, the daemon waits for it to be created.

## Keyboard

| Key | Action |
|---|---|
| <kbd>Space</kbd>, <kbd>k</kbd> | Play or pause |
| <kbd>←</kbd>, <kbd>j</kbd> | Back 5 seconds |
| <kbd>→</kbd>, <kbd>l</kbd> | Forward 5 seconds |
| <kbd>n</kbd>, <kbd>p</kbd> | Next, previous |
| <kbd>Esc</kbd> | Close |

These come before whatever has the focus, so the arrows always seek 5 seconds
and Space always plays or pauses; <kbd>Tab</kbd> and <kbd>Enter</kbd> reach
the buttons. They follow the keyboard every drawer in the suite shares
(`bar_anchor::keys`): Esc closes, the letters and Space never fire with
Ctrl, Alt, Super, Meta or Hyper held and act once per press (holding one does
not repeat it), and the arrows repeat while held.
