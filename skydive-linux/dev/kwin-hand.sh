#!/usr/bin/env bash
# Runs dev/kwin-hand.py inside the headless KWin session with its deps.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
helper="${SKYDIVE_HELPER:-$here/../target/debug/codex-skydive-linux}"
exec "$here/headless-kwin.sh" run nix-shell --quiet -p 'python3.withPackages (p: [ p.pygobject3 ])' \
  glib gobject-introspection \
  --run "python3 $here/kwin-hand.py $helper $(printf '%q ' "$@")"
