#!/usr/bin/env bash
# A real GTK/AT-SPI application, driven through both Waymux CLI and MCP.
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
wmx_pick_bindir

out=$(mktemp -d /tmp/wmx-a11y.XXXXXX)
export XDG_RUNTIME_DIR="$out/run"
export WAYMUX_SOCKET="$XDG_RUNTIME_DIR/waymux.sock" WAYMUX_NO_AUTOSPAWN=1
export WAYMUX_DISABLE_SYNCOBJ=1 LIBGL_ALWAYS_SOFTWARE=1 GALLIUM_DRIVER=llvmpipe
mkdir -m 700 "$XDG_RUNTIME_DIR"
waymuxd >"$out/daemon.log" 2>&1 &
daemon=$!
cleanup() {
  local status=$?
  kill "$daemon" 2>/dev/null || true
  wait "$daemon" 2>/dev/null || true
  if [ "$status" -ne 0 ]; then cat "$out/daemon.log" >&2; fi
  rm -rf "$out"
}
trap cleanup EXIT
for _ in $(seq 1 100); do
  [ -S "$WAYMUX_SOCKET" ] && break
  kill -0 "$daemon"
  sleep 0.05
done
test -S "$WAYMUX_SOCKET"

cat >"$out/app.py" <<'PY'
import gi

gi.require_version('Gtk', '3.0')
from gi.repository import Gtk

window = Gtk.Window(title='Waymux AT-SPI fixture')
window.set_default_size(420, 260)
box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=8)
window.add(box)
entry = Gtk.Entry()
entry.get_accessible().set_name('Greeting')
status = Gtk.Label(label='Not saved')
save = Gtk.Button(label='Save')
save.connect('clicked', lambda _: status.set_text('Saved: ' + entry.get_text()))
for widget in (entry, save, Gtk.Button(label='Duplicate'), Gtk.Button(label='Duplicate'), status):
    box.pack_start(widget, True, True, 0)
window.connect('destroy', Gtk.main_quit)
window.show_all()
Gtk.main()
PY

/usr/bin/python3 - "$out" <<'PY'
import json
import pathlib
import stat
import subprocess
import sys
import time

root = pathlib.Path(sys.argv[1])


def cli(*args, ok=True):
    run = subprocess.run(['waymux', '--json', *args], text=True, capture_output=True, timeout=35)
    result = json.loads(run.stdout)
    assert result['ok'] == ok and (run.returncode == 0) == ok, (args, result, run.stderr)
    return result['data'] if ok else result['error']


def access(session, op, *args, ok=True):
    return cli('accessibility', session, '--op', json.dumps(op), *args, ok=ok)


def windows(session):
    return cli('windows', session)['windows']


def wait_for(fn):
    deadline = time.monotonic() + 12
    while time.monotonic() < deadline:
        value = fn()
        if value:
            return value
        time.sleep(0.1)
    raise AssertionError('fixture did not expose expected state before deadline')


def names(snapshot):
    return {node['name'] for node in snapshot['nodes']}


for session in ('native', 'other'):
    cli('new', session, '--size', '640x480')
access('native', {'kind': 'enable'})
for session in ('native', 'other'):
    cli('spawn', session, '--', '/usr/bin/python3', str(root / 'app.py'))
window_id = wait_for(lambda: windows('native'))[0]['id']
other_id = wait_for(lambda: windows('other'))[0]['id']
snapshot = {'kind': 'snapshot', 'window_id': window_id}


def accessible_snapshot():
    run = subprocess.run(['waymux', '--json', 'accessibility', 'native', '--op', json.dumps(snapshot)],
                         text=True, capture_output=True, timeout=6)
    result = json.loads(run.stdout)
    if result['ok']:
        return result['data']
    assert 'no AT-SPI application' in result['error']['message'], result
    return None


before = wait_for(accessible_snapshot)
assert not before['truncated'] and {'Save', 'Not saved', 'Greeting'} <= names(before), before
assert 'not enabled' in access('other', {'kind': 'snapshot', 'window_id': other_id}, ok=False)['message']
assert 'not found' in access('native', {**snapshot, 'window_id': 4294967295}, ok=False)['message']

def run_steps(steps):
    return {'kind': 'run', 'window_id': window_id, 'steps': steps}


button_role = next(node['role'] for node in before['nodes'] if node['name'] == 'Save')
assert button_role in ('button', 'push button'), button_role
duplicate = {'kind': 'invoke', 'target': {'role': button_role, 'name': 'Duplicate'}}
ambiguous_error = access('native', run_steps([duplicate]), ok=False)
assert 'ambiguous' in ambiguous_error['message'], (ambiguous_error, before)
text = '你好, Waymux'
steps = [
    {'kind': 'set_text', 'target': {'name': 'Greeting'}, 'text': text},
    {'kind': 'invoke', 'target': {'role': button_role, 'name': 'Save'}},
    {'kind': 'wait_absent', 'target': {'role': 'label', 'name': 'Not saved'}},
    {'kind': 'expect', 'target': {'role': 'label', 'name': 'Saved: ' + text}},
]
trace = root / 'trace'
result = access('native', run_steps(steps), '--trace-dir', str(trace))
assert 'Saved: ' + text in names(result), result
assert stat.S_IMODE(trace.stat().st_mode) == 0o700
assert json.loads((trace / 'trace.json').read_text())['ok'] is True
assert 'Not saved' in names(json.loads((trace / 'before.json').read_text()))
assert 'Saved: ' + text in names(json.loads((trace / 'after.json').read_text()))
for file in ('before.png', 'after.png'):
    image = trace / file
    assert stat.S_IMODE(image.stat().st_mode) == 0o600
    assert image.read_bytes().startswith(b'\x89PNG\r\n\x1a\n')

failure = root / 'failed-trace'
fail_step = {'kind': 'expect', 'target': {'name': 'Never present'}, 'timeout_ms': 0}
error = access('native', run_steps([fail_step]), '--trace-dir', str(failure), ok=False)
assert 'step 1' in error['message'] and not json.loads((failure / 'trace.json').read_text())['ok'], error

rpc = {'jsonrpc': '2.0', 'id': 1, 'method': 'tools/call', 'params': {
    'name': 'waymux_accessibility', 'arguments': {'name': 'native', 'op': snapshot}}}
response = subprocess.run(['waymux-mcp'], input=json.dumps(rpc) + '\n', text=True,
                          capture_output=True, timeout=10, check=True)
mcp = json.loads(response.stdout)['result']
assert not mcp.get('isError') and 'Saved: ' + text in names(mcp['structuredContent']), mcp
for session in ('native', 'other'):
    cli('rm', session)
print('PASS: GTK state, semantic input and assertions, MCP, session scoping, private traces')
PY
