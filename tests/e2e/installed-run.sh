#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
set -euo pipefail
root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
bindir=$(realpath -- "${1:?Pass the directory of built Waymux binaries}")
work=$(mktemp -d /tmp/wmx-install.XXXXXX)
trap 'rm -rf -- "$work"' EXIT
opts=()
if [[ -n "${WAYMUX_TEST_FFMPEG_PREFIX:-}" ]]; then
  opts+=(--ffmpeg-prefix "$WAYMUX_TEST_FFMPEG_PREFIX")
fi
bash "$root/scripts/install-local" --prefix "$work/install" --bindir "$bindir" "${opts[@]}"
export PATH="$work/install/bin:$PATH"
unset XDG_RUNTIME_DIR WAYLAND_DISPLAY WAYMUX_BINDIR WAYMUX_SOCKET WAYMUX_STATE_DIR WAYMUX_SESSION_BIN WAYMUXD_BIN WAYMUX_NO_AUTOSPAWN LD_LIBRARY_PATH
mkdir "$work/project with spaces"
cd "$work/project with spaces"
cat >fixture.py <<'PY'
import os
import sys
from pathlib import Path
import gi

gi.require_version('Gtk', '3.0')
from gi.repository import Gtk

assert 'DISPLAY' not in os.environ
assert sys.argv[1:] == ['argument with spaces']
assert Path('fixture.py').is_file()
window = Gtk.Window(title='Installed Waymux capture')
window.set_default_size(240, 180)
window.add(Gtk.Label(label='Screenshot of a real GTK app'))
window.show_all()
Gtk.main()
PY
waymux-run --first-frame --name installed --timeout-ms 10000 --artifacts out -- /usr/bin/python3 fixture.py 'argument with spaces'
python3 - <<'PY'
import struct
from pathlib import Path
png = Path('out/installed.png').read_bytes()
assert png.startswith(b'\x89PNG\r\n\x1a\n') and png[12:16] == b'IHDR'
assert min(struct.unpack('>II', png[16:24])) >= 128
PY
if waymux-run --first-frame --name no-window --timeout-ms 150 --artifacts out -- /bin/sleep 2; then
  echo 'unmapped client unexpectedly satisfied the frame wait' >&2; exit 1
fi
test ! -e out/no-window.png
status=0
waymux-run --name legacy --artifacts out -- /bin/sh -c 'test -S "$WAYLAND_DISPLAY" || exit 1; exit 23' || status=$?
test "$status" -eq 23
printf 'PASS: installed siblings, native first-frame screenshot, timeout and legacy status\n'
