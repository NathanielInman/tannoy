#!/usr/bin/env bash
# End-to-end check of the real daemon, bar module and CLI against fake MPRIS
# players, a fake Hyprland event socket and a fake swaync, on a private session
# bus. Needs dbus-run-session, jq and python-gobject (tools/fake-*.py).
#
#   tools/e2e.sh [path/to/tannoy]      (default: target/debug/tannoy)
#
# Every check polls for up to 5 seconds instead of sleeping a fixed time; only
# a check that something does not happen has to wait.
set -euo pipefail

if [[ -z ${TANNOY_E2E_INNER:-} ]]; then
  bin=$(realpath "${1:-target/debug/tannoy}")
  [[ -x $bin ]] || { echo "e2e: no tannoy at $bin (cargo build first)" >&2; exit 1; }
  # A private bus, and nothing from the desktop this may run on.
  exec env -u HYPRLAND_INSTANCE_SIGNATURE -u WAYLAND_DISPLAY \
    TANNOY_E2E_INNER=1 TANNOY_BIN="$bin" \
    dbus-run-session -- "$0"
fi

here=$(cd "$(dirname "$0")" && pwd)
tannoy=$TANNOY_BIN
python=${PYTHON:-python3}
# Socket paths must stay short (sun_path), so not a deep workspace path.
root=$(mktemp -d /tmp/tn-e2e.XXXXXX)
export TANNOY_RUNTIME_DIR=$root/run TANNOY_STATE_DIR=$root/state
export TANNOY_CACHE_DIR=$root/cache TANNOY_CONFIG_DIR=$root/config
# Where Hyprland's sockets are looked for: never the real one's.
export XDG_RUNTIME_DIR=$root/xdg
mkdir -p "$TANNOY_CONFIG_DIR" "$XDG_RUNTIME_DIR"
chmod 700 "$XDG_RUNTIME_DIR"
printf '[art]\nsignal = 0\n' > "$TANNOY_CONFIG_DIR/config.toml"

pids=()
cleanup() {
  kill "${pids[@]}" 2>/dev/null || true
  pkill -f "^$tannoy daemon" 2>/dev/null || true
  rm -rf "$root"
}
trap cleanup EXIT

passed=0
fail() {
  echo "e2e: FAIL: $1" >&2
  echo "--- bar" >&2; tail -5 "$root/bar.out" >&2 || true
  echo "--- status" >&2; "$tannoy" status >&2 || true
  echo "--- daemon.log" >&2; cat "$TANNOY_STATE_DIR/daemon.log" >&2 || true
  exit 1
}
# expect "what" 'shell condition'   (WAIT=n: up to n tenths of a second)
expect() {
  for _ in $(seq "${WAIT:-50}"); do
    if eval "$2" >/dev/null 2>&1; then
      passed=$((passed + 1))
      echo "ok   $1"
      return
    fi
    sleep 0.1
  done
  fail "$1"
}
# always "what" 'shell condition' tenths: it holds the whole time
always() {
  for _ in $(seq "$3"); do
    eval "$2" >/dev/null 2>&1 || fail "$1"
    sleep 0.1
  done
  passed=$((passed + 1))
  echo "ok   $1"
}
status() { "$tannoy" status --json; }
# run tannoy <args>, failing the test with its output if it fails
run() { "$tannoy" "$@" > "$root/run.out" 2>&1 || fail "tannoy $* ($(cat "$root/run.out"))"; }
bar() { tail -1 "$root/bar.out"; }
fake() {
  "$python" "$here/fake-player.py" "$@" > "$root/fake-$2.out" 2>&1 &
  pids+=($!)
}

# A tiny PNG for file:// cover art.
"$python" - "$root/cover.png" <<'EOF'
import struct, sys, zlib
def chunk(t, d):
    return struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d))
png = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", 1, 1, 8, 2, 0, 0, 0))
png += chunk(b"IDAT", zlib.compress(b"\x00\x88\xc0\xd0")) + chunk(b"IEND", b"")
open(sys.argv[1], "wb").write(png)
EOF

fake --name daft --identity Daft --modes --title "Get Lucky" --title "Instant Crush" \
  --artist "Daft Punk" --art "file://$root/cover.png"
"$tannoy" bar > "$root/bar.out" 2>&1 &
pids+=($!)

expect "the bar starts the daemon and shows the track" \
  'bar | jq -e ".text == \"Daft Punk · Get Lucky\" and .class == [\"playing\", \"with-art\"]"'
expect "status sees the player" \
  'status | jq -e ".active == \"org.mpris.MediaPlayer2.daft\""'
expect "the cover is cached and tannoy art prints it" \
  '[[ $("$tannoy" art) == "$TANNOY_CACHE_DIR/art/"*.png && -s $("$tannoy" art) ]]'

run next
expect "next reaches the player" 'bar | jq -e ".text == \"Daft Punk · Instant Crush\""'
run play-pause
expect "play-pause pauses" 'bar | jq -e ".class[0] == \"paused\""'
run seek 90
expect "seek sets the position" \
  'status | jq -e "[.players[] | select(.key == \"daft\")][0].position >= 89000000"'
run seek -30
expect "a relative seek moves back" \
  'status | jq -e "[.players[] | select(.key == \"daft\")][0].position | . >= 59000000 and . < 61000000"'

run shuffle
expect "shuffle flips" 'status | jq -e "[.players[] | select(.key == \"daft\")][0].shuffle == true"'
run loop
run loop
expect "loop steps to one track" 'status | jq -e "[.players[] | select(.key == \"daft\")][0].loop_status == \"Track\""'
run loop none
expect "loop takes a setting" 'status | jq -e "[.players[] | select(.key == \"daft\")][0].loop_status == \"None\""'

fake --name other --identity Other --title "Somewhere Else" --artist "Someone"
expect "a player that starts playing takes the bar" \
  'bar | jq -e ".text == \"Someone · Somewhere Else\""'
run pick daft
expect "a pick wins over the latest" \
  'status | jq -e ".picked == \"daft\" and .active == \"org.mpris.MediaPlayer2.daft\""'
expect "a pick survives in state.json" \
  'jq -e ".picked == \"daft\"" "$TANNOY_STATE_DIR/state.json"'
if "$tannoy" raise 2>/dev/null; then fail "raise on a player that cannot raise"; fi
expect "raise explains a player that cannot" \
  '{ "$tannoy" raise 2>&1 || true; } | grep -q "cannot bring its window forward"'

printf '[art]\nsignal = 0\n[bar]\nmax_chars = 12\n' > "$TANNOY_CONFIG_DIR/config.toml"
expect "a config change applies without a restart" \
  'bar | jq -e ".text == \"Daft Punk…\""'
printf '[art]\nsignal = 0\n[bar]\nmax_char = 12\n' > "$TANNOY_CONFIG_DIR/config.toml"
expect "a broken config reports its error" 'status | jq -e ".config_error != null"'
printf '[art]\nsignal = 0\n' > "$TANNOY_CONFIG_DIR/config.toml"

old=$(pgrep -f "^$tannoy daemon")
run restart
expect "restart replaces the daemon" \
  '[[ $(pgrep -f "^$tannoy daemon") != "$old" ]] && status | jq -e ".players | length >= 2"'

run pick auto

# ---- what may not be shown

mkfifo "$root/hypr.in" "$root/swaync.in"
"$python" "$here/fake-desktop.py" hyprland "$XDG_RUNTIME_DIR/hypr/e2e/.socket2.sock" \
  < "$root/hypr.in" > "$root/hypr.out" &
pids+=($!)
hypr_pid=$!
exec 5> "$root/hypr.in"
hypr() { printf '%s\n' "$@" >&5; }
"$python" "$here/fake-desktop.py" swaync < "$root/swaync.in" &
pids+=($!)
exec 6> "$root/swaync.in"
swaync() { echo "$1" >&6; }

fake --name secret --identity Secret --title "SECRET SONG" --artist "SECRET BAND" \
  --art "file://$root/cover.png"
secret_pid=$!
shown='bar | grep -q "SECRET SONG"'
# Nothing a screen shows names the track or its cover.
hidden='bar | jq -e ".class == [\"hidden\"]" && ! bar | grep -q SECRET \
  && [[ $("$tannoy" art) == "$TANNOY_CACHE_DIR/art/none" ]] \
  && ! "$tannoy" status | grep -qE "SECRET (SONG|BAND)|/art/" \
  && ! status | grep -qE "SECRET (SONG|BAND)|/art/|cover.png"'
# Two players play, and a restarted daemon cannot know which started last.
expect "a player can be picked" '"$tannoy" pick secret'
expect "a title shows while nothing hides it" "$shown"
WAIT=150 expect "a Hyprland that starts later is found" 'status | jq -e .share_watch'

hypr 'screencast>>1,monitor' 'screencastv2>>1,monitor,DP-1'
expect "a screen share hides the track everywhere" "$hidden"
hypr 'screencast>>1,monitor' 'screencast>>0,monitor'
always "one share ending leaves the other hidden" "$hidden" 20
hypr "windowtitlev2>>1,$(printf 'x%.0s' $(seq 1010))\\xe3\\x81"
always "a window title cut inside a character changes nothing" "$hidden" 5

# The screen stands still: Hyprland says stop, and the bar's probe is the next
# frame. The title must not be what wakes the share.
probed='bar | jq -e ".text | endswith(\"​\")"'
for _ in 1 2; do
  hypr 'screencast>>0,monitor'
  expect "a share that stopped is probed" "$probed"
  hypr 'screencast>>1,monitor'
  expect "a copied probe keeps the track hidden" "! $probed && $hidden"
done
if tail -n +"$(grep -n -m1 '"hidden"' "$root/bar.out" | cut -d: -f1)" "$root/bar.out" | grep -q SECRET; then
  fail "the title reached the bar during the share"
fi

run restart
expect "a share survives a restart of the daemon" "$hidden"
expect "the new daemon watches too" 'status | jq -e .share_watch'
always "and the track stays hidden" "$hidden" 10
hypr 'screencast>>0,monitor'
WAIT=100 expect "the title comes back once nobody copies the bar" "$shown"

kill "$hypr_pid"
expect "a Hyprland that went away is noticed" 'status | jq -e ".share_watch == false"'
"$python" "$here/fake-desktop.py" hyprland "$XDG_RUNTIME_DIR/hypr/e2e2/.socket2.sock" \
  < "$root/hypr.in" > "$root/hypr.out" &
pids+=($!)
exec 5> "$root/hypr.in"
WAIT=150 expect "and the next one is watched" 'status | jq -e .share_watch'
hypr 'screencast>>1,window'
expect "its shares hide the track" "$hidden"
hypr 'screencast>>0,window'
WAIT=100 expect "until they end" "$shown"

swaync on
expect "do not disturb hides the track everywhere" "$hidden"
swaync hang
printf '[art]\nsignal = 0\n[dnd]\nmako_mode = "x"\n' > "$TANNOY_CONFIG_DIR/config.toml"
always "a notification daemon that does not answer changes nothing" "$hidden" 45
swaync answer
run restart
expect "do not disturb is read at the start" "$hidden"
swaync off
expect "do not disturb ends" "$shown"
kill "$secret_pid"
run pick auto

# ---- players that misbehave

fake --name clip --identity Clip --title "A Clip" --artist "Someone"
clip_pid=$!
expect "a clip takes the bar" 'bar | jq -e ".text == \"Someone · A Clip\""'
"$python" -c 'from gi.repository import Gio; Gio.bus_get_sync(Gio.BusType.SESSION).call_sync(
  "org.mpris.MediaPlayer2.clip", "/org/mpris/MediaPlayer2", "org.mpris.MediaPlayer2.Player",
  "Pause", None, None, 0, -1, None)'
expect "and gives it back when it pauses" 'bar | jq -e ".text == \"Someone · Somewhere Else\""'
run play-pause
expect "the player that was paused last keeps the keys" \
  'status | jq -e ".active == \"org.mpris.MediaPlayer2.other\"" \
   && bar | jq -e ".class[0] == \"paused\""'
run play-pause
expect "and play resumes it" 'bar | jq -e ".class[0] == \"playing\" and .text == \"Someone · Somewhere Else\""'
kill "$clip_pid"

fake --name forged --identity Forged --artist "Band" \
  --title "$(printf 'One\nartist    Forged\033]52;c;aGk=\007')"
forged_pid=$!
expect "control characters never reach the bar or a terminal" \
  'bar | jq -e ".text | startswith(\"Band · One artist Forged\")" \
   && ! "$tannoy" status | grep -qP "\x1b|^artist +Forged"'
kill "$forged_pid"

mkfifo "$root/fifo.png"
fake --name stuck --identity Stuck --title "Stuck" --artist "Art" --art "$root/fifo.png"
stuck_pid=$!
expect "a cover nobody writes is no cover" \
  'bar | jq -e ".text == \"Art · Stuck\" and .class == [\"playing\"]"'
kill "$stuck_pid"

cp "$root/cover.png" "$root/same.png"
fake --name rewrites --identity Rewrites --title "First" --title "Second" --artist "Album" \
  --art "$root/same.png" --log-reads
rewrites_pid=$!
reads() { grep -c "read Position" "$root/fake-rewrites.out" || true; }
expect "a cover shows" 'bar | grep -q First && [[ -s $("$tannoy" art) ]]'
first=$("$tannoy" art)
printf 'more' >> "$root/same.png"
run next
expect "a cover written over the same file is read again" \
  '[[ $("$tannoy" art) != "$first" ]] && cmp "$("$tannoy" art)" "$root/same.png"'

before=$(reads)
"$python" -c 'import socket, sys, time
def line(text):
    s = socket.socket(socket.AF_UNIX)
    s.connect(sys.argv[1])
    s.sendall(text)
    return s
board = line(b"{\"cmd\":\"subscribe\",\"kind\":\"board\"}\n")
line(b"{\"cmd\":\"board_visible\",\"visible\":true}\n").recv(100)
time.sleep(2.5)' "$TANNOY_RUNTIME_DIR/tannoy.sock"
expect "an open drawer has positions read" '(( $(reads) > before ))'
sleep 1.5
before=$(reads)
sleep 2.5
expect "a drawer that went away has none" '(( $(reads) == before ))'
kill "$rewrites_pid"

fake --name slow --identity Slow --title "Slow" --title "Slower" --artist "Player" --hang 7
slow_pid=$!
WAIT=200 expect "a player that was slow to answer is read again" 'bar | jq -e ".text == \"Player · Slow\""'
run next
expect "and can be told what to do" 'bar | jq -e ".text == \"Player · Slower\""'

# ---- the config behind a link

mkdir "$root/dots"
printf '[art]\nsignal = 0\n[players]\nignore = ["slow"]\n' > "$root/dots/tannoy.toml"
ln -sfn "$root/dots/tannoy.toml" "$TANNOY_CONFIG_DIR/config.toml"
expect "a linked config applies" '! status | grep -q "MediaPlayer2.slow"'
printf '[art]\nsignal = 0\n[players]\nignore = [\n' > "$root/dots/tannoy.toml"
expect "an edit behind the link is seen" 'status | jq -e ".config_error != null"'
always "and a broken one leaves the last good one" '! status | grep -q "MediaPlayer2.slow"' 5
printf '[art]\nsignal = 0\n' > "$root/dots/tannoy.toml"
expect "until it is fixed" \
  'status | jq -e ".config_error == null" && status | grep -q "MediaPlayer2.slow"'

kill "${pids[0]}" "${pids[2]}" "$slow_pid"
expect "with every player gone the bar empties" \
  'bar | jq -e ".text == \"\" and .class == [\"stopped\"]"'

echo "e2e: $passed checks passed"
