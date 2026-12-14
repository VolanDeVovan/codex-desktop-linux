#!/usr/bin/env bash
# Invisible GNOME for Skydive tests: headless mutter with a virtual monitor,
# xdg-desktop-portal + xdg-desktop-portal-gnome on a private D-Bus session.
# The real portal stack (ScreenCast, RemoteDesktop, Clipboard) without
# touching the user's desktop, session bus, dconf or permission store.
#
#   dev/headless-gnome.sh start    # prints the env file
#   dev/headless-gnome.sh run CMD  # runs CMD inside the test session
#   dev/headless-gnome.sh stop
set -euo pipefail
state="${XDG_RUNTIME_DIR:?}/skydive-gnome"
display=wayland-skydive-gnome

pkg() { nix build --no-link --print-out-paths "nixpkgs#$1" | grep -v -- '-man$' | head -1; }

start() {
  if [ -f "$state/env" ] && [ -f "$state/pid" ] && kill -0 "$(cat "$state/pid")" 2>/dev/null; then
    echo "$state/env"
    return
  fi
  # Portal permissions and restore tokens of the test session live here
  # and survive restarts; the user's own are not touched.
  rm -f "$state/env" "$state/pid"
  mkdir -p "$state/data" "$state/state"
  local mutter portal gnome_portal calculator editor
  mutter="$(pkg mutter)"
  portal="$(pkg xdg-desktop-portal)"
  gnome_portal="$(pkg xdg-desktop-portal-gnome)"
  calculator="$(pkg gnome-calculator)"
  editor="$(pkg gnome-text-editor)"

  cat >"$state/session.sh" <<EOF
set -u
export XDG_CURRENT_DESKTOP=GNOME XDG_SESSION_TYPE=wayland
export GSETTINGS_BACKEND=memory
export XDG_DESKTOP_PORTAL_DIR=$gnome_portal/share/xdg-desktop-portal/portals
unset DISPLAY WAYLAND_DISPLAY
$mutter/bin/mutter --headless --wayland --no-x11 --virtual-monitor 1920x1200 \
  --wayland-display $display >"$state/mutter.log" 2>&1 &
for _ in \$(seq 100); do [ -S "\$XDG_RUNTIME_DIR/$display" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY=$display
XDG_DATA_HOME="$state/data" $portal/libexec/xdg-permission-store --replace >"$state/permission-store.log" 2>&1 &
$gnome_portal/libexec/xdg-desktop-portal-gnome --replace >"$state/portal-gnome.log" 2>&1 &
sleep 1
$portal/libexec/xdg-desktop-portal --replace >"$state/portal.log" 2>&1 &
$editor/bin/gnome-text-editor --ignore-session --standalone >"$state/editor.log" 2>&1 &
sleep 1
$calculator/bin/gnome-calculator >"$state/calculator.log" 2>&1 &
cat >"$state/env" <<ENV
export DBUS_SESSION_BUS_ADDRESS='\$DBUS_SESSION_BUS_ADDRESS'
export WAYLAND_DISPLAY=$display
export XDG_CURRENT_DESKTOP=GNOME
export XDG_SESSION_TYPE=wayland
export GSETTINGS_BACKEND=memory
export XDG_STATE_HOME=$state/state
unset DISPLAY
ENV
wait
EOF
  # Own process group, so stop can take the whole session down.
  setsid nix shell nixpkgs#dbus -c dbus-run-session -- bash "$state/session.sh" >"$state/session.log" 2>&1 &
  echo $! >"$state/pid"
  for _ in $(seq 150); do
    [ -f "$state/env" ] && break
    sleep 0.1
  done
  [ -f "$state/env" ] || {
    echo "headless GNOME did not start; see $state" >&2
    exit 1
  }
  echo "$state/env"
}

stop() {
  if [ -f "$state/pid" ]; then
    kill -- "-$(cat "$state/pid")" 2>/dev/null || true
  fi
  pkill -f -- "--wayland-display $display" 2>/dev/null || true
  rm -f "$state/pid" "$state/env"
}

case "${1:-start}" in
start) start ;;
stop) stop ;;
run)
  shift
  env_file="$(start)"
  # shellcheck disable=SC1090
  source "$env_file"
  exec "$@"
  ;;
*)
  echo "usage: $0 start|stop|run CMD..." >&2
  exit 2
  ;;
esac
