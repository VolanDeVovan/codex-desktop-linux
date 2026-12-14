#!/usr/bin/env bash
# Runs dev/gnome-hand.py inside the headless GNOME session with its deps.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
exec "$here/headless-gnome.sh" run nix-shell --quiet -p 'python3.withPackages (p: [ p.pygobject3 ])' \
  glib gobject-introspection pipewire gst_all_1.gstreamer gst_all_1.gst-plugins-base gst_all_1.gst-plugins-good \
  --run "python3 $here/gnome-hand.py $(printf '%q ' "$@")"
