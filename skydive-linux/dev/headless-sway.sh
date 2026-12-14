#!/usr/bin/env bash
# Start an invisible sway for Skydive tests and print its WAYLAND_DISPLAY.
# The headless backend only needs a GPU-free pixman renderer.
# Usage: dev/headless-sway.sh start|stop|status
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
state="${XDG_RUNTIME_DIR:?}/skydive-headless"
mkdir -p "$state"

case "${1:-start}" in
start)
  if [ -f "$state/pid" ] && kill -0 "$(cat "$state/pid")" 2>/dev/null; then
    cat "$state/socket"
    exit 0
  fi
  # sway picks the next free wayland-N itself; note the sockets before.
  before="$(cd "$XDG_RUNTIME_DIR" && ls -d wayland-* 2>/dev/null | grep -v lock || true)"
  env -u WAYLAND_DISPLAY -u DISPLAY -u SWAYSOCK \
    WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDERER=pixman \
    SWAYSOCK="$state/sway.sock" \
    nix run nixpkgs#sway -- -c "$here/headless.sway" >"$state/sway.log" 2>&1 &
  echo $! >"$state/pid"
  for _ in $(seq 100); do
    [ -S "$state/sway.sock" ] && break
    sleep 0.1
  done
  after="$(cd "$XDG_RUNTIME_DIR" && ls -d wayland-* 2>/dev/null | grep -v lock || true)"
  comm -13 <(echo "$before") <(echo "$after") | head -1 >"$state/socket"
  cat "$state/socket"
  ;;
stop)
  [ -f "$state/pid" ] && kill "$(cat "$state/pid")" 2>/dev/null || true
  pkill -f "sway -c $here/headless.sway" 2>/dev/null || true
  rm -f "$state/pid" "$state/socket"
  ;;
status)
  SWAYSOCK="$state/sway.sock" nix run nixpkgs#sway -- --version >/dev/null 2>&1 || true
  SWAYSOCK="$state/sway.sock" nix shell nixpkgs#sway -c swaymsg -t get_outputs -r | head -c 400
  ;;
esac
