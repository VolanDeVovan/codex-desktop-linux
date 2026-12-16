#!/usr/bin/env bash
# Replay recorded server scenarios against the real helper (the session,
# its executor, hands and capture pipeline) on a headless stand, with
# skydive-probe as the focused, busy window, and judge each run. See
# dev/replay/README.md.
#
#   dev/replay/run.sh [options] STAND [SCENARIO.json]...
#
# STAND: sway | sway-two | kwin | gnome   (the stands in dev/)
#   sway-two shares HEADLESS-2, 3840x2160 at scale 1.5 at (1080,350) beside a
#   portrait HEADLESS-1: a mixed-scale two-monitor desk on wlroots.
# Without scenarios, every dev/replay/scenarios/*.json is played.
#
# Options:
#   --lag-ms N    the stream's pointer reaches the hands N ms late (default 30)
#   --still       the probe draws once: a still screen
#   --pace P      balanced (default) | deliberate | fast
#   --keep        leave the stand running afterwards
#   --no-build    use the debug build as it is
#
# Results: $XDG_CACHE_HOME/codex-desktop-dev/replay/<time>-<stand>/<scenario>/
# (report.json, probe.jsonl, replay.log). Exit status: 0 all passed, 1 a
# scenario failed, 2 the harness could not run.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
crate="$(cd "$here/../.." && pwd)"
lag=30 still= pace= keep= build=1
while [ $# -gt 0 ]; do
  case "$1" in
  --lag-ms) lag="$2"; shift 2 ;;
  --still) still=--still; shift ;;
  --pace) pace="$2"; shift 2 ;;
  --keep) keep=1; shift ;;
  --no-build) build=; shift ;;
  -*) echo "unknown option $1" >&2; exit 2 ;;
  *) break ;;
  esac
done
stand="${1:?usage: run.sh [options] sway|sway-two|kwin|gnome [SCENARIO.json]...}"
shift
scenarios=("$@")
[ ${#scenarios[@]} -gt 0 ] || scenarios=("$here"/scenarios/*.json)

cache="${XDG_CACHE_HOME:-$HOME/.cache}/codex-desktop-dev"
mkdir -p "$cache/tmp"
export TMPDIR="$cache/tmp"
out="$cache/replay/$(date +%Y%m%d-%H%M%S)-$stand"
mkdir -p "$out"

share=
case "$stand" in
sway) script="$crate/dev/headless-sway.sh" ;;
sway-two)
  script="$crate/dev/headless-sway.sh"
  export SKYDIVE_SWAY_LAYOUT=two SKYDIVE_SWAY_SHARE=HEADLESS-2
  share=HEADLESS-2
  ;;
kwin) script="$crate/dev/headless-kwin.sh" ;;
gnome) script="$crate/dev/headless-gnome.sh" ;;
*) echo "unknown stand $stand" >&2; exit 2 ;;
esac

# SKYDIVE_REPLAY_BIN: binaries built elsewhere (another variant of the
# helper, e.g. in its own CARGO_TARGET_DIR); nothing is built then.
if [ -n "${SKYDIVE_REPLAY_BIN:-}" ]; then
  bin="$SKYDIVE_REPLAY_BIN"
else
  if [ -n "$build" ]; then
    (cd "$crate" && nix-shell shell.nix --run "cargo build --features stand" >&2) || exit 2
  fi
  bin="$crate/target/debug"
fi

# The development shell's environment (GStreamer plugins, the libraries
# GPUI and xkbcommon load), once.
nixenv="$cache/replay/nix-env.sh"
if [ ! -s "$nixenv" ] || [ "$crate/shell.nix" -nt "$nixenv" ]; then
  nix-shell "$crate/shell.nix" --run 'export -p' |
    grep -E '^declare -x (LD_LIBRARY_PATH|GST_[A-Z_0-9]*|GIO_EXTRA_MODULES)=' >"$nixenv.new"
  mv "$nixenv.new" "$nixenv"
fi

# A fresh stand without the sample applications: the probe is the only
# window. (Its portal permissions and restore tokens stay in its state.)
"$script" stop
env_file="$(SKYDIVE_STAND_APPS=0 "$script" start)"
state="$(dirname "$env_file")"
cleanup() {
  [ -n "${probe_pid:-}" ] && kill "$probe_pid" 2>/dev/null || true
  [ -n "$keep" ] || "$script" stop
}
trap cleanup EXIT

# Run a command inside the stand, as in_stand in stand-lib.sh does: the
# stand's display and bus, a runtime directory of its own.
in_stand() {
  (
    real="$XDG_RUNTIME_DIR"
    # shellcheck disable=SC1090
    source "$env_file"
    # shellcheck disable=SC1090
    source "$nixenv"
    case "$WAYLAND_DISPLAY" in /*) ;; *) export WAYLAND_DISPLAY="$real/$WAYLAND_DISPLAY" ;; esac
    export XDG_RUNTIME_DIR="$state/run" XDG_STATE_HOME="$state/state" XDG_CONFIG_HOME="$state/config"
    export LD_LIBRARY_PATH="$LD_LIBRARY_PATH:/run/opengl-driver/lib"
    mkdir -p "$XDG_RUNTIME_DIR"
    chmod 700 "$XDG_RUNTIME_DIR"
    exec "$@"
  )
}

case "$stand" in
sway | sway-two) human="$bin/skydive-stand wlr-hand${share:+ on:$share}" ;;
kwin) human="$bin/skydive-stand kwin-hand" ;;
gnome)
  # gnome-hand.sh starts a nix-shell each time, seconds too slow for a hand
  # that has to come while a review counts down: its environment, once.
  pyenv="$cache/replay/gnome-hand-env.sh"
  if [ ! -s "$pyenv" ]; then
    nix-shell --quiet -p 'python3.withPackages (p: [ p.pygobject3 ])' glib gobject-introspection \
      pipewire gst_all_1.gstreamer gst_all_1.gst-plugins-base gst_all_1.gst-plugins-good \
      --run 'export -p' | grep -E '^declare -x (PATH|GI_TYPELIB_PATH|GST_[A-Z_0-9]*|LD_LIBRARY_PATH|PYTHONPATH|XDG_DATA_DIRS)=' >"$pyenv.new"
    mv "$pyenv.new" "$pyenv"
  fi
  # Now and then mutter cannot start the hand's remote desktop session
  # ("Couldn't connect pipewire context"): a second try.
  human="$script run bash -c 'source $pyenv; for try in 1 2 3; do python3 $crate/dev/gnome-hand.py \"\$@\" \&\& exit; sleep 0.3; done; exit 1' --"
  ;;
esac
export SKYDIVE_REPLAY_HUMAN="$human" SKYDIVE_REPLAY_STAND="$stand"

# Answer the portal's dialog the way a user would, where the stand shows
# one (a remembered grant or a restore token skips it). Coordinates are
# those of the dialogs on the stands' 1920x1200 monitor; KWin's own test
# hand and GNOME's (mutter's RemoteDesktop API) are devices of their own,
# used only before the helper's hands exist.
grant() {
  case "$stand" in
  kwin) in_stand "$bin/skydive-stand" kwin-hand click:1061,702 >&2 ;;
  gnome) sh -c "$human click:1211,509 wait:0.5 click:1245,373" >&2 ;;
  *) return 0 ;;
  esac
}

failed=0
summary=()
for scenario in "${scenarios[@]}"; do
  name="$(basename "$scenario" .json)"
  # On GNOME the test hand is a second mutter remote-desktop session, and
  # mutter will not start one while the helper's is in use ("Couldn't
  # connect pipewire context"): a human step would never happen.
  if [ "$stand" = gnome ] && grep -q '"human"' "$scenario" && [ -z "${SKYDIVE_REPLAY_GNOME_HUMAN:-}" ]; then
    summary+=("SKIP $stand $name (no second hand on GNOME; SKYDIVE_REPLAY_GNOME_HUMAN=1 tries)")
    continue
  fi
  dir="$out/$name"
  mkdir -p "$dir"
  in_stand "$bin/skydive-probe" $share $still >"$dir/probe.jsonl" 2>"$dir/probe.log" &
  probe_pid=$!
  for _ in $(seq 50); do
    grep -q '"ev":"ready"' "$dir/probe.jsonl" 2>/dev/null && break
    sleep 0.1
  done
  if ! grep -q '"ev":"ready"' "$dir/probe.jsonl"; then
    echo "the probe did not come up on $stand; see $dir/probe.log" >&2
    exit 2
  fi
  echo "== $stand: $name" >&2
  status=0
  in_stand "$bin/skydive-replay" "$scenario" --probe "$dir/probe.jsonl" \
    --report "$dir/report.json" --lag-ms "$lag" ${pace:+--pace "$pace"} \
    >"$dir/verdict.txt" 2>"$dir/replay.log" &
  replay_pid=$!
  for try in 1 2 3; do
    for _ in $(seq 80); do
      grep -q '^replay: .* on .*pointer metadata' "$dir/replay.log" 2>/dev/null && break 2
      kill -0 "$replay_pid" 2>/dev/null || break 2
      sleep 0.1
    done
    echo "no screen share yet: answering the portal's dialog (try $try)" >&2
    grant || true
  done
  wait "$replay_pid" || status=$?
  kill "$probe_pid" 2>/dev/null || true
  wait "$probe_pid" 2>/dev/null || true
  probe_pid=
  cat "$dir/verdict.txt"
  case $status in
  0) summary+=("PASS $stand $name") ;;
  1) summary+=("FAIL $stand $name"); failed=1 ;;
  *) summary+=("ERROR $stand $name (see $dir/replay.log)"); failed=1 ;;
  esac
done
printf '%s\n' "${summary[@]}"
echo "results: $out"
exit $failed
