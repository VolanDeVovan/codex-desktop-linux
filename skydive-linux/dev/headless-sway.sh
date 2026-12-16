#!/usr/bin/env bash
# Invisible sway for Skydive tests: headless backend, its own socket, a
# private D-Bus session with xdg-desktop-portal and xdg-desktop-portal-wlr.
# This is the desktop of the `wlr` input backend: no RemoteDesktop portal,
# virtual pointer and keyboard instead. Nothing shows on the real desktop.
#
#   dev/headless-sway.sh start         # prints the env file
#   dev/headless-sway.sh run CMD       # runs CMD inside the test session
#   dev/headless-sway.sh helper ARGS   # the debug helper inside it, e.g. `helper toggle`
#   dev/headless-sway.sh tool ARGS     # the debug skydive-stand inside it, e.g. `tool check`
#   dev/headless-sway.sh shot FILE [OUTPUT]   # screenshot (grim), of one output if named
#   dev/headless-sway.sh stop
#
# SKYDIVE_SWAY_RENDERER picks the wlroots renderer (default pixman).
# SKYDIVE_SWAY_LAYOUT=two is a stand of its own with two monitors, one turned
# a quarter and one at a fractional scale (headless-two.sway);
# SKYDIVE_SWAY_SHARE names the monitor its portal shares (default HEADLESS-1).
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
case "${SKYDIVE_SWAY_LAYOUT:-one}" in
one) state="${XDG_RUNTIME_DIR:?}/skydive-sway" config="$here/headless.sway" outputs=1 ;;
two) state="${XDG_RUNTIME_DIR:?}/skydive-sway-two" config="$here/headless-two.sway" outputs=2 ;;
*)
  echo "SKYDIVE_SWAY_LAYOUT is one or two" >&2
  exit 2
  ;;
esac
share="${SKYDIVE_SWAY_SHARE:-HEADLESS-1}"

# shellcheck source=stand-lib.sh
source "$here/stand-lib.sh"

start() {
  if [ -f "$state/env" ] && [ -f "$state/pid" ] && kill -0 "$(cat "$state/pid")" 2>/dev/null; then
    echo "$state/env"
    return
  fi
  rm -f "$state/env" "$state/pid" "$state/sway.sock" "$state/display"
  mkdir -p "$state/data" "$state/state" "$state/config" "$state/cache" "$state/portals"
  local sway portal wlr_portal calculator editor
  sway="$(pkg sway)"
  portal="$(pkg xdg-desktop-portal)"
  wlr_portal="$(pkg xdg-desktop-portal-wlr)"
  calculator="$(pkg gnome-calculator)"
  editor="$(pkg gnome-text-editor)"
  ln -sf "$wlr_portal/share/xdg-desktop-portal/portals/wlr.portal" "$state/portals/wlr.portal"
  printf '[preferred]\ndefault=wlr\n' >"$state/portals/portals.conf"
  # No chooser to click on a stand: the output is named here.
  printf '[screencast]\nchooser_type=none\noutput_name=%s\n' "$share" >"$state/xdpw.conf"
  install_desktop_file "$state/data"

  cat >"$state/session.sh" <<EOS
set -u
export XDG_CURRENT_DESKTOP=sway XDG_SESSION_TYPE=wayland GSETTINGS_BACKEND=memory
export XDG_CONFIG_HOME="$state/config" XDG_CACHE_HOME="$state/cache" XDG_DATA_HOME="$state/data"
export XDG_DESKTOP_PORTAL_DIR="$state/portals"
unset DISPLAY WAYLAND_DISPLAY NIRI_SOCKET HYPRLAND_INSTANCE_SIGNATURE
export SWAYSOCK="$state/sway.sock"
# The headless backend never opens a seat or a DRM master.
WLR_BACKENDS=headless WLR_HEADLESS_OUTPUTS=$outputs WLR_LIBINPUT_NO_DEVICES=1 \\
  WLR_RENDERER=${SKYDIVE_SWAY_RENDERER:-pixman} \\
  $sway/bin/sway -c "$config" >"$state/sway.log" 2>&1 &
for _ in \$(seq 150); do [ -S "$state/sway.sock" ] && break; sleep 0.1; done
# sway picks its own socket name; its children know it.
$sway/bin/swaymsg -s "$state/sway.sock" exec "sh -c 'echo \\\$WAYLAND_DISPLAY >$state/display'" >/dev/null
for _ in \$(seq 50); do [ -s "$state/display" ] && break; sleep 0.1; done
export WAYLAND_DISPLAY="\$(cat "$state/display")"
[ -n "\$WAYLAND_DISPLAY" ] || exit 1
dbus-update-activation-environment WAYLAND_DISPLAY SWAYSOCK DISPLAY= XDG_CURRENT_DESKTOP XDG_SESSION_TYPE \\
  XDG_CONFIG_HOME XDG_CACHE_HOME XDG_DATA_HOME XDG_DESKTOP_PORTAL_DIR GSETTINGS_BACKEND
$portal/libexec/xdg-permission-store --replace >"$state/permission-store.log" 2>&1 &
$wlr_portal/libexec/xdg-desktop-portal-wlr -r -c "$state/xdpw.conf" -l INFO >"$state/portal-wlr.log" 2>&1 &
sleep 1
$portal/libexec/xdg-desktop-portal --replace >"$state/portal.log" 2>&1 &
if [ "${SKYDIVE_STAND_APPS:-1}" = 1 ]; then
  $editor/bin/gnome-text-editor --ignore-session --standalone >"$state/editor.log" 2>&1 &
  sleep 1
  $calculator/bin/gnome-calculator >"$state/calculator.log" 2>&1 &
fi
cat >"$state/env" <<ENV
export DBUS_SESSION_BUS_ADDRESS='\$DBUS_SESSION_BUS_ADDRESS'
export WAYLAND_DISPLAY=\$WAYLAND_DISPLAY
export SWAYSOCK=$state/sway.sock
export XDG_CURRENT_DESKTOP=sway
export XDG_SESSION_TYPE=wayland
export GSETTINGS_BACKEND=memory
export XDG_STATE_HOME=$state/state
export XDG_CONFIG_HOME=$state/config
export XDG_CACHE_HOME=$state/cache
export XDG_DATA_HOME=$state/data
unset DISPLAY NIRI_SOCKET HYPRLAND_INSTANCE_SIGNATURE
ENV
wait
EOS
  setsid nix shell nixpkgs#dbus -c dbus-run-session -- bash "$state/session.sh" >"$state/session.log" 2>&1 &
  echo $! >"$state/pid"
  for _ in $(seq 300); do
    [ -f "$state/env" ] && break
    sleep 0.1
  done
  [ -f "$state/env" ] || {
    echo "headless sway did not start; see $state" >&2
    exit 1
  }
  echo "$state/env"
}

shot() { exec nix run nixpkgs#grim -- ${2:+-o "$2"} "$1"; }

stand_main "$@"
