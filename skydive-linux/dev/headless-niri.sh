#!/usr/bin/env bash
# Invisible niri for Skydive tests. niri has no headless backend to pick, so
# it runs nested (winit) as a window of the headless sway stand: its window
# is "on screen" there and renders, and nothing shows on the real desktop.
# A nested niri has no GBM device and so no screencast stream: the stand
# shows the surfaces, the probe and the virtual pointer and keyboard
# (`codex-skydive-linux wlr-hand`), not a session. It gets a private D-Bus session with xdg-desktop-portal and
# xdg-desktop-portal-gnome, which is how niri serves the ScreenCast portal.
#
#   dev/headless-niri.sh start       # prints the env file
#   dev/headless-niri.sh run CMD     # runs CMD inside the test session
#   dev/headless-niri.sh shot FILE   # screenshot of the niri output (grim)
#   dev/headless-niri.sh stop
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
state="${XDG_RUNTIME_DIR:?}/skydive-niri"

# shellcheck source=stand-lib.sh
source "$here/stand-lib.sh"

start() {
  if [ -f "$state/env" ] && [ -f "$state/pid" ] && kill -0 "$(cat "$state/pid")" 2>/dev/null; then
    echo "$state/env"
    return
  fi
  rm -f "$state/env" "$state/pid" "$state/niri.sock"
  mkdir -p "$state/data" "$state/state" "$state/config" "$state/cache"
  install_desktop_file "$state/data"
  local outer niri portal gnome_portal calculator editor
  # shellcheck disable=SC1090
  outer="$(source "$("$here/headless-sway.sh" start)" && echo "$WAYLAND_DISPLAY")"
  [ -n "$outer" ] || {
    echo "the headless sway gave no display for niri to nest in" >&2
    exit 1
  }
  editor="$(pkg gnome-text-editor)"
  niri="$(pkg niri)"
  portal="$(pkg xdg-desktop-portal)"
  gnome_portal="$(pkg xdg-desktop-portal-gnome)"
  calculator="$(pkg gnome-calculator)"
  # With XDG_DESKTOP_PORTAL_DIR set, the portal reads portals.conf from that
  # directory only: give it one with the backend and niri's own choice.
  mkdir -p "$state/portals"
  ln -sf "$gnome_portal/share/xdg-desktop-portal/portals/gnome.portal" "$state/portals/gnome.portal"
  printf '[preferred]\ndefault=gnome\n' >"$state/portals/portals.conf"
  cat >"$state/niri.kdl" <<'KDL'
// Skydive test stand: no binds, no startup programs.
prefer-no-csd
hotkey-overlay { skip-at-startup; }
layout { background-color "#2f7a96"; gaps 16; }
// A nested niri keeps off the session bus unless told otherwise; the
// portal needs its org.gnome.Mutter.ScreenCast there.
debug { dbus-interfaces-in-non-session-instances; }
KDL

  cat >"$state/session.sh" <<EOS
set -u
export XDG_CURRENT_DESKTOP=niri XDG_SESSION_TYPE=wayland GSETTINGS_BACKEND=memory
export XDG_CONFIG_HOME="$state/config" XDG_CACHE_HOME="$state/cache" XDG_DATA_HOME="$state/data"
export XDG_DESKTOP_PORTAL_DIR="$state/portals"
unset DISPLAY SWAYSOCK HYPRLAND_INSTANCE_SIGNATURE NIRI_SOCKET
WAYLAND_DISPLAY=$outer $niri/bin/niri -c "$state/niri.kdl" >"$state/niri.log" 2>&1 &
# niri picks its own socket names and logs them.
display= socket=
for _ in \$(seq 100); do
  display="\$(sed -n 's/.*listening on Wayland socket: //p' "$state/niri.log" | head -1)"
  socket="\$(sed -n 's/.*IPC listening on: //p' "$state/niri.log" | head -1)"
  [ -n "\$display" ] && [ -n "\$socket" ] && break
  sleep 0.1
done
export WAYLAND_DISPLAY="\$display" NIRI_SOCKET="\$socket"
dbus-update-activation-environment WAYLAND_DISPLAY NIRI_SOCKET DISPLAY= XDG_CURRENT_DESKTOP XDG_SESSION_TYPE \\
  XDG_CONFIG_HOME XDG_CACHE_HOME XDG_DATA_HOME XDG_DESKTOP_PORTAL_DIR GSETTINGS_BACKEND
$portal/libexec/xdg-permission-store --replace >"$state/permission-store.log" 2>&1 &
$gnome_portal/libexec/xdg-desktop-portal-gnome --replace >"$state/portal-gnome.log" 2>&1 &
sleep 1
$portal/libexec/xdg-desktop-portal --replace >"$state/portal.log" 2>&1 &
$editor/bin/gnome-text-editor --ignore-session --standalone >"$state/editor.log" 2>&1 &
sleep 1
$calculator/bin/gnome-calculator >"$state/calculator.log" 2>&1 &
cat >"$state/env" <<ENV
export DBUS_SESSION_BUS_ADDRESS='\$DBUS_SESSION_BUS_ADDRESS'
export WAYLAND_DISPLAY=\$display
export NIRI_SOCKET=\$socket
export XDG_CURRENT_DESKTOP=niri
export XDG_SESSION_TYPE=wayland
export GSETTINGS_BACKEND=memory
export XDG_STATE_HOME=$state/state
export XDG_CONFIG_HOME=$state/config
export XDG_CACHE_HOME=$state/cache
unset DISPLAY SWAYSOCK HYPRLAND_INSTANCE_SIGNATURE
ENV
wait
EOS
  setsid nix shell nixpkgs#dbus -c dbus-run-session -- bash "$state/session.sh" >"$state/session.log" 2>&1 &
  echo $! >"$state/pid"
  for _ in $(seq 200); do
    [ -f "$state/env" ] && break
    sleep 0.1
  done
  [ -f "$state/env" ] || {
    echo "headless niri did not start; see $state" >&2
    exit 1
  }
  echo "$state/env"
}

case "${1:-start}" in
start) start ;;
stop)
  if [ -f "$state/pid" ]; then
    kill -- "-$(cat "$state/pid")" 2>/dev/null || true
  fi
  rm -f "$state/pid" "$state/env"
  ;;
run)
  shift
  env_file="$(start)"
  # shellcheck disable=SC1090
  source "$env_file"
  exec "$@"
  ;;
shot)
  env_file="$(start)"
  # shellcheck disable=SC1090
  source "$env_file"
  exec nix run nixpkgs#grim -- "${2:?file}"
  ;;
*)
  echo "usage: $0 start|run CMD...|shot FILE|stop" >&2
  exit 2
  ;;
esac
