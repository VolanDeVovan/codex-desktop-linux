#!/usr/bin/env bash
# Invisible sway for Skydive's layer-shell surfaces: headless backend, pixman
# renderer, its own socket. Nothing shows on the real desktop. No blur here.
#
#   dev/headless-sway.sh start       # prints its WAYLAND_DISPLAY
#   dev/headless-sway.sh run CMD     # runs CMD inside it
#   dev/headless-sway.sh shot FILE   # screenshot (grim)
#   dev/headless-sway.sh stop
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
state="${XDG_RUNTIME_DIR:?}/skydive-headless"
mkdir -p "$state"

start() {
  if [ -f "$state/pid" ] && kill -0 "$(cat "$state/pid")" 2>/dev/null; then
    cat "$state/socket"
    return
  fi
  # sway picks the next free wayland-N itself; note the sockets before.
  local before after
  before="$(cd "$XDG_RUNTIME_DIR" && ls -d wayland-* 2>/dev/null | grep -v lock || true)"
  rm -f "$state/sway.sock"
  env -u WAYLAND_DISPLAY -u DISPLAY -u SWAYSOCK -u NIRI_SOCKET \
    WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDERER=pixman \
    SWAYSOCK="$state/sway.sock" \
    setsid nix run nixpkgs#sway -- -c "$here/headless.sway" >"$state/sway.log" 2>&1 &
  echo $! >"$state/pid"
  for _ in $(seq 150); do
    [ -S "$state/sway.sock" ] && break
    sleep 0.1
  done
  after="$(cd "$XDG_RUNTIME_DIR" && ls -d wayland-* 2>/dev/null | grep -v lock || true)"
  comm -13 <(echo "$before") <(echo "$after") | head -1 >"$state/socket"
  [ -s "$state/socket" ] || {
    echo "headless sway did not start; see $state/sway.log" >&2
    exit 1
  }
  cat "$state/socket"
}

case "${1:-start}" in
start) start ;;
run)
  shift
  socket="$(start)"
  exec env -u NIRI_SOCKET -u HYPRLAND_INSTANCE_SIGNATURE -u DISPLAY \
    WAYLAND_DISPLAY="$socket" SWAYSOCK="$state/sway.sock" XDG_CURRENT_DESKTOP=sway "$@"
  ;;
shot)
  socket="$(start)"
  WAYLAND_DISPLAY="$socket" nix run nixpkgs#grim -- "${2:?file}"
  ;;
stop)
  if [ -f "$state/pid" ]; then
    kill -- "-$(cat "$state/pid")" 2>/dev/null || kill "$(cat "$state/pid")" 2>/dev/null || true
  fi
  rm -f "$state/pid" "$state/socket"
  ;;
*)
  echo "usage: $0 start|run CMD...|shot FILE|stop" >&2
  exit 2
  ;;
esac
