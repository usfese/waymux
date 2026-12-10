#!/usr/bin/env bash
# Runs the sandboxed Chromium browser in its own Waymux daemon/session.
set -euo pipefail
# shellcheck source=tests/e2e/lib.sh
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
wmx_pick_bindir

if [ "$(id -u)" -eq 0 ]; then
  echo 'Browser e2e needs an unprivileged user and a working Chromium sandbox.' >&2
  exit 1
fi
chromium=${WAYMUX_CHROMIUM:-$(command -v chromium || command -v chromium-browser || command -v google-chrome-stable || command -v google-chrome || true)}
if [[ "$chromium" != /* || ! -x "$chromium" ]]; then
  echo 'Set WAYMUX_CHROMIUM to the absolute path of an installed Chromium executable.' >&2
  exit 1
fi

out=$(mktemp -d /tmp/wmx-browser.XXXXXX)
export XDG_RUNTIME_DIR="$out/run"
mkdir -m 700 "$XDG_RUNTIME_DIR"
export WAYMUX_DISABLE_SYNCOBJ=1 LIBGL_ALWAYS_SOFTWARE=1 GALLIUM_DRIVER=llvmpipe
waymuxd >"$out/daemon.log" 2>&1 &
daemon=$!
cleanup() {
  local status=$?
  waymux rm browser-e2e >/dev/null 2>&1 || true
  kill "$daemon" 2>/dev/null || true
  wait "$daemon" 2>/dev/null || true
  if [ "$status" -ne 0 ]; then
    cat "$out/daemon.log" >&2
  fi
  rm -rf "$out"
}
trap cleanup EXIT
for _ in $(seq 1 100); do
  [ -S "$XDG_RUNTIME_DIR/waymux.sock" ] && break
  kill -0 "$daemon"
  sleep 0.05
done
test -S "$XDG_RUNTIME_DIR/waymux.sock"

python3 - "$out" "$chromium" <<'PY'
import json
from pathlib import Path
import struct
import subprocess
import sys
import time

root = Path(sys.argv[1])
chromium = sys.argv[2]
initial = root / 'initial.html'
initial.write_text('<!doctype html><title>Initial Page</title><h1>First document</h1>', encoding='utf-8')
fixture = root / 'automation.html'
fixture.write_text('''<!doctype html>
<meta charset="utf-8">
<title>Browser Automation Fixture</title>
<style>
  body { font: 22px sans-serif; margin: 30px; }
  button, input, a { font: inherit; margin: 6px; }
</style>
<label>Message <input id="message" type="text"></label>
<button data-action="apply">Apply message</button>
<button disabled>Inactive button</button>
<p id="result" role="status">Not applied</p>
<label>Fixture file <input id="file" type="file"></label>
<p id="upload" role="status">No upload</p>
<a id="download" href="data:text/plain,waymux-download-payload" download="fixture.txt">Download fixture</a>
<script>
  document.querySelector('[data-action="apply"]').addEventListener('click', () => {
    document.querySelector('#result').textContent = 'Applied: ' + document.querySelector('#message').value;
  });
  document.querySelector('#file').addEventListener('change', async (event) => {
    document.querySelector('#upload').textContent = 'Uploaded: ' + await event.target.files[0].text();
  });
</script>
''', encoding='utf-8')
payload = root / 'upload.txt'
payload.write_text('waymux-upload-payload', encoding='utf-8')


def waymux(*args, error=None):
    proc = subprocess.run(['waymux', '--json', *args], capture_output=True, text=True, timeout=45)
    if error is not None:
        assert proc.returncode != 0 and error in proc.stdout + proc.stderr, proc
        return None
    assert proc.returncode == 0, proc
    response = json.loads(proc.stdout)
    assert response['ok'], response
    return response['data']


def browser(kind, *, trace=None, error=None, **params):
    extra = ('--trace-dir', str(trace)) if trace else ()
    return waymux('browser', 'browser-e2e', '--op', json.dumps({'kind': kind, **params}), *extra, error=error)


def named(snapshot, name, role=None):
    return any(node['name'] == name and (role is None or node['role'] == role) for node in snapshot['nodes'])


def until(request, accepts):
    deadline = time.monotonic() + 5
    value = request()
    while not accepts(value) and time.monotonic() < deadline:
        time.sleep(0.1)
        value = request()
    assert accepts(value), value
    return value


waymux('new', 'browser-e2e', '--size', '1024x768')
browser('start', executable='chromium', error='absolute path')
assert browser('start', executable=chromium)['browser'].startswith(('Chrome/', 'Chromium/'))
browser('start', executable=chromium, error='already running')
tab = browser('new_tab', url=initial.as_uri())['tab']
first = browser('snapshot', tab=tab)
assert named(first, 'First document', 'heading'), first
browser('navigate', tab=tab, url='javascript:alert(1)', error='browser URL must use')
browser('navigate', tab=tab, url=fixture.as_uri())
snapshot = browser('snapshot', tab=tab)
assert named(snapshot, 'Apply message', 'button'), snapshot
assert any(node['role'] == 'button' and node['name'] == 'Inactive button' and not node['enabled'] for node in snapshot['nodes']), snapshot
assert not named(snapshot, 'First document', 'heading'), snapshot
assert any(info['id'] == tab and info['url'] == fixture.as_uri() for info in browser('tabs')['tabs'])

browser('snapshot', tab='0' * 32, error='cannot find Chromium tab')
browser('click', tab=tab, selector='#missing', error='no element matches')
browser('click', tab=tab, selector='button', error='multiple elements match')
browser('click', tab=tab, selector='[', error='invalid browser CSS selector')
browser('click', tab=tab, selector='button:disabled', error='cannot click browser selector')
message = 'Waymux café'
browser('type', tab=tab, selector='input#message', text=message)
snapshot = browser('snapshot', tab=tab)
assert any(node['role'] == 'textbox' and node['name'] == 'Message' and node['value'] == message for node in snapshot['nodes']), snapshot

trace = root / 'trace'
assert browser('click', tab=tab, selector='button[data-action="apply"]', trace=trace)['trace_dir'] == str(trace)
manifest = json.loads((trace / 'trace.json').read_bytes())
assert manifest['operation'] == 'browser click' and manifest['ok'], manifest
for phase, expected, unexpected in [('before', 'Not applied', f'Applied: {message}'), ('after', f'Applied: {message}', 'Not applied')]:
    recorded = manifest[phase]
    assert recorded == {'state': {'file': phase + '.json'}, 'screenshot': {'file': phase + '.png'}}, recorded
    state = json.loads((trace / recorded['state']['file']).read_bytes())
    assert named(state, expected) and not named(state, unexpected), state
    png = (trace / recorded['screenshot']['file']).read_bytes()
    assert png.startswith(b'\x89PNG\r\n\x1a\n') and png[12:16] == b'IHDR', f'invalid {phase} PNG'
    assert min(struct.unpack('>II', png[16:24])) > 32, f'invalid {phase} screenshot dimensions'

browser('upload', tab=tab, selector='input#file', paths=[str(payload)])
until(lambda: browser('snapshot', tab=tab), lambda tree: named(tree, 'Uploaded: waymux-upload-payload'))
browser('click', tab=tab, selector='a#download')
downloads = until(
    lambda: browser('downloads'),
    lambda listing: any(entry['name'] == 'fixture.txt' and entry['state'] == 'completed' and entry['path'] for entry in listing['downloads']),
)
download = next(entry for entry in downloads['downloads'] if entry['name'] == 'fixture.txt')
directory = Path(downloads['directory'])
assert directory.is_relative_to(root / 'run' / 'waymux' / 'browser-e2e'), directory
assert Path(download['path']).parent == directory, download
assert Path(download['path']).read_bytes() == b'waymux-download-payload', download

browser('close_tab', tab=tab)
assert all(info['id'] != tab for info in browser('tabs')['tabs'])
browser('stop')
assert not directory.exists(), f'Chromium scope survived stop: {directory}'
browser('tabs', error='no browser is running')
print('PASS: sandboxed Chromium tab, AX, CSS input, trace PNGs, upload, download, and teardown')
PY
