#!/usr/bin/env bash
# Inside the niri VM (dev/replay/vm/niri.nix), as the session's user: play
# the scenarios as dev/replay/run.sh does on a stand. /skydive is the crate,
# /out the results folder (with nix-env.sh, the development shell's
# environment, put there by run-vm.sh).
#
#   in-vm.sh [--lag-ms N] [--still] [--share OUTPUT] [--scale S] [--gdb] [--env NAME=VALUE]...
#            [SCENARIO.json]...
set -uo pipefail
lag=30 still= share=Virtual-1 gdb= scale=
while [ $# -gt 0 ]; do
  case "$1" in
  --lag-ms) lag="$2"; shift 2 ;;
  --still) still=--still; shift ;;
  --gdb) gdb=1; shift ;;
  --env) export "${2?}"; shift 2 ;;
  --scale) scale="$2"; shift 2 ;;
  --share) share="$2"; shift 2 ;;
  *) break ;;
  esac
done
scenarios=("$@")
[ ${#scenarios[@]} -gt 0 ] || scenarios=(/skydive/dev/replay/scenarios/*.json)
bin=/skydive/target/debug
export XDG_RUNTIME_DIR=/run/user/$(id -u)
export DBUS_SESSION_BUS_ADDRESS=unix:path=$XDG_RUNTIME_DIR/bus
eval "$(systemctl --user show-environment | grep -E '^(WAYLAND_DISPLAY|NIRI_SOCKET|XDG_CURRENT_DESKTOP|XDG_SESSION_TYPE)=' | sed 's/^/export /')"
# shellcheck disable=SC1091
source /out/nix-env.sh
export LD_LIBRARY_PATH="$LD_LIBRARY_PATH:/run/opengl-driver/lib"
export SKYDIVE_REPLAY_STAND=niri-vm SKYDIVE_REPLAY_HUMAN="$bin/skydive-stand wlr-hand on:$share"
# --scale S: the shared monitor at another scale than the configured 1.5.
[ -z "$scale" ] || { niri msg output "$share" scale "$scale"; sleep 1; }
niri msg outputs >/out/outputs.txt 2>&1
# The portal's chooser of the GNOME backend: the test script outside
# answers it with the VM's keyboard when asked (niri.nix).
grant() {
  # The chooser (one tile per monitor, Share at the top right) opens
  # floating on the focused output: focus it, pick the first tile, Share;
  # with a test hand of its own, before the helper's hands exist. The test
  # script outside photographs it before and after (niri.nix).
  niri msg windows >"/out/windows-$1.txt" 2>&1
  local dialog
  dialog=$(niri msg --json windows | jq -c '[.[] | select(.app_id // "" | test("portal"))][0] // empty')
  touch "/out/need-grant-$1"
  for _ in $(seq 50); do [ -e "/out/need-grant-$1" ] || break; sleep 0.2; done
  if [ -n "$dialog" ]; then
    niri msg action focus-window --id "$(jq -r .id <<<"$dialog")"
    read -r x y w h < <(jq -r '[.layout.tile_pos_in_workspace_view[0], .layout.tile_pos_in_workspace_view[1],
      .layout.window_size[0], .layout.window_size[1]] | map(floor) | @tsv' <<<"$dialog")
    "$bin/skydive-stand" wlr-hand on:"$share" click:$((x + w / 2)),$((y + h * 64 / 100)) wait:0.5 \
      click:$((x + w - 45)),$((y + 24)) >&2 || true
  fi
  sleep 1
  grim "/out/dialog-$1-after.png" 2>/dev/null
}
summary=()
failed=0
for scenario in "${scenarios[@]}"; do
  name="$(basename "$scenario" .json)"
  dir="/out/$name"
  mkdir -p "$dir"
  "$bin/skydive-probe" "$share" $still >"$dir/probe.jsonl" 2>"$dir/probe.log" &
  probe=$!
  for _ in $(seq 50); do grep -q '"ev":"ready"' "$dir/probe.jsonl" && break; sleep 0.1; done
  echo "== niri-vm: $name" >&2
  # --gdb runs it under gdb, for a backtrace of a crash.
  timeout -s KILL 900 ${gdb:+gdb -q -batch -ex run -ex "thread apply all bt 25" --args} "$bin/skydive-replay" "$scenario" --probe "$dir/probe.jsonl" --report "$dir/report.json" \
    --lag-ms "$lag" >"$dir/verdict.txt" 2>"$dir/replay.log" &
  replay=$!
  for try in 1 2 3; do
    for _ in $(seq 100); do
      grep -q '^replay: .* on .*pointer metadata' "$dir/replay.log" && break 2
      kill -0 "$replay" 2>/dev/null || break 2
      sleep 0.1
    done
    echo "no screen share yet: answering the portal's dialog (try $try)" >&2
    grant "$name-$try"
  done
  status=0
  wait "$replay" || status=$?
  kill "$probe" 2>/dev/null
  wait "$probe" 2>/dev/null
  grim "/out/$name.png" 2>/dev/null
  cat "$dir/verdict.txt"
  case $status in
  0) summary+=("PASS niri-vm $name") ;;
  1) summary+=("FAIL niri-vm $name"); failed=1 ;;
  *) summary+=("ERROR niri-vm $name (see $dir/replay.log)"); failed=1 ;;
  esac
done
printf '%s\n' "${summary[@]}"
echo $failed >/out/status
exit $failed
