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
# Keep the Waymux sockets legal, but leave Chrome's generated SingletonSocket
# suffix too little room if it uses the session directory as TMPDIR.
export XDG_RUNTIME_DIR="$out/long-runtime-path-for-browser-socket-regression"
export XDG_STATE_HOME="$out/state"
mkdir -m 700 "$XDG_RUNTIME_DIR"
mkdir -m 700 "$XDG_STATE_HOME"
export WAYMUX_DISABLE_SYNCOBJ=1 LIBGL_ALWAYS_SOFTWARE=1 GALLIUM_DRIVER=llvmpipe
waymuxd >"$out/daemon.log" 2>&1 &
daemon=$!
cleanup() {
  local status=$?
  waymux rm browser-e2e >/dev/null 2>&1 || true
  waymux rm browser-peer >/dev/null 2>&1 || true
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
from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import shlex
import struct
import subprocess
import sys
import time
from threading import Thread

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
<button id="replace">Replace apply button</button>
<button id="confirm">Open confirmation</button>
<button id="prompt">Open prompt</button>
<p id="dialog-result" role="status">No dialog result</p>
<script>
  document.addEventListener('click', (event) => {
    if (event.target.matches('[data-action="apply"]')) {
      document.querySelector('#result').textContent = 'Applied: ' + document.querySelector('#message').value;
    }
  });
  document.querySelector('#file').addEventListener('change', async (event) => {
    document.querySelector('#upload').textContent = 'Uploaded: ' + await event.target.files[0].text();
  });
  document.querySelector('#replace').onclick = () => {
    const old = document.querySelector('[data-action="apply"]');
    old.replaceWith(old.cloneNode(true));
    document.querySelector('#message').value = '';
  };
  const result = document.querySelector('#dialog-result');
  document.querySelector('#confirm').onclick = () => {
    result.textContent = confirm('Confirm fixture?') ? 'Confirmed' : 'Confirmation dismissed';
  };
  document.querySelector('#prompt').onclick = () => {
    const text = prompt('Enter fixture text', 'default');
    result.textContent = text === null ? 'Prompt dismissed' : 'Prompt: ' + text;
  };
</script>
''', encoding='utf-8')
payload = root / 'upload.txt'
payload.write_text('waymux-upload-payload', encoding='utf-8')
ref_payload = root / 'ref-upload.txt'
ref_payload.write_text('waymux-ref-upload-payload', encoding='utf-8')


class FixtureHandler(SimpleHTTPRequestHandler):
    def log_message(self, format, *args):
        pass


def serve():
    server = ThreadingHTTPServer(('127.0.0.1', 0), partial(FixtureHandler, directory=root))
    Thread(target=server.serve_forever, daemon=True).start()
    return server


main_server, cross_server = serve(), serve()
origin = f'http://127.0.0.1:{main_server.server_port}'
same_frame_url = f'{origin}/same.html'
cross_frame_url = f'http://localhost:{cross_server.server_port}/cross.html'
(root / 'frames.html').write_text(f'''<!doctype html><title>Frame fixture</title>
<iframe title="Same origin" src="{same_frame_url}"></iframe>
<iframe id="cross" title="Cross site" src="{cross_frame_url}"></iframe>
<button onclick="document.querySelector('#cross').style.transform = 'scale(1.5)'">Scale frame</button>
''', encoding='utf-8')
for frame_file, label in [('same.html', 'Same-origin'), ('cross.html', 'Cross-site')]:
    (root / frame_file).write_text(f'''<!doctype html><title>{label} fixture</title>
<label>Frame message <input id="message"></label>
<button onclick="document.querySelector('p').textContent =
    '{label}: ' + document.querySelector('#message').value">Apply frame message</button>
<p role="status">Not applied in frame</p>
''', encoding='utf-8')

profile_url = f'{origin}/profile.html'
(root / 'profile.html').write_text('''<!doctype html><title>Profile fixture</title>
<button id="save">Save profile state</button>
<h1></h1>
<script>
  function showState() {
    const cookie = document.cookie.split('; ').find((item) => item.startsWith('fixture='));
    document.querySelector('h1').textContent =
      'Cookie: ' + (cookie || 'none') + ', storage: ' + (localStorage.getItem('fixture') || 'none');
  }
  document.querySelector('#save').onclick = () => {
    document.cookie = 'fixture=persisted; Max-Age=3600; Path=/';
    localStorage.setItem('fixture', 'persisted');
    showState();
  };
  showState();
</script>
''', encoding='utf-8')


def waymux(*args, error=None):
    proc = subprocess.run(['waymux', '--json', *args], capture_output=True, text=True, timeout=45)
    if error is not None:
        assert proc.returncode != 0 and error in proc.stdout + proc.stderr, proc
        return None
    assert proc.returncode == 0, proc
    response = json.loads(proc.stdout)
    assert response['ok'], response
    return response['data']


def browser(kind, *, trace=None, error=None, session='browser-e2e', **params):
    extra = ('--trace-dir', str(trace)) if trace else ()
    return waymux('browser', session, '--op', json.dumps({'kind': kind, **params}), *extra, error=error)


def named(snapshot, name, role=None):
    return any(node['name'] == name and (role is None or node['role'] == role) for node in snapshot['nodes'])


def element_ref(snapshot, name, role, action):
    nodes = [node for node in snapshot['nodes'] if node['name'] == name
             and (role is None or node['role'] == role) and action in node.get('actions', [])]
    assert len(nodes) == 1 and nodes[0].get('ref'), snapshot
    return nodes[0]['ref']


def until(request, accepts):
    deadline = time.monotonic() + 5
    value = request()
    while not accepts(value) and time.monotonic() < deadline:
        time.sleep(0.1)
        value = request()
    assert accepts(value), value
    return value


session_dir = Path(os.environ['XDG_RUNTIME_DIR']) / 'waymux' / 'browser-e2e'
launch_env = root / 'chromium-launch.env'
quoted_env = shlex.quote(str(launch_env))


def launcher(name, launch):
    script = root / name
    script.write_text(
        f'#!/bin/sh\nprintf "%s\\n" "$TMPDIR" "$HOME" "$XDG_RUNTIME_DIR" > {quoted_env}\n{launch}\n',
        encoding='utf-8',
    )
    script.chmod(0o700)
    return str(script)


def launch_paths():
    tmp, home, runtime = map(Path, launch_env.read_text(encoding='utf-8').splitlines())
    assert home.parent == session_dir and runtime == home, (home, runtime)
    assert tmp.is_absolute() and not tmp.is_relative_to(session_dir), tmp
    return tmp, home


waymux('new', 'browser-e2e', '--size', '1024x768')
assert (session_dir / 'wayland.sock').is_socket(), session_dir
# The old TMPDIR layout cannot fit the additional SingletonSocket suffix.
assert len(os.fsencode(session_dir / 'browser-abcdef' / '.org.chromium.Chromium.abcdef' / 'SingletonSocket')) >= 108
browser('start', executable='chromium', error='absolute path')
delay = ''
if os.environ.get('WAYMUX_E2E_COLD_START') == '1':
    # Deliberately beyond the command deadline, but not the first CDP handshake's.
    delay = 'sleep 9\n'
first_executable = launcher('launch-chromium', f'{delay}exec {shlex.quote(chromium)} "$@"')
assert browser('start', executable=first_executable)['browser'].startswith(('Chrome/', 'Chromium/'))
socket_tmp, browser_home = launch_paths()
assert socket_tmp.stat().st_mode & 0o777 == 0o700, socket_tmp
assert browser_home.stat().st_mode & 0o777 == 0o700, browser_home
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
assert directory.parent == browser_home, directory
assert Path(download['path']).parent == directory, download
assert Path(download['path']).read_bytes() == b'waymux-download-payload', download

# Refs target the actual node in the tab, not a selector reconstructed from its
# accessible name. An identical replacement must not inherit the old ref.
browser('navigate', tab=tab, url=initial.as_uri())
browser('navigate', tab=tab, url=fixture.as_uri())
snapshot = browser('snapshot', tab=tab)
apply_ref = element_ref(snapshot, 'Apply message', 'button', 'click')
text_ref = element_ref(snapshot, 'Message', 'textbox', 'type')
browser('click', tab=tab, selector='[data-action=apply]', ref=apply_ref, error='exactly one')
upload_ref = element_ref(snapshot, 'Fixture file', None, 'upload')
browser('type', tab=tab, ref=text_ref, text='Using refs')
browser('click', tab=tab, ref=apply_ref)
until(lambda: browser('snapshot', tab=tab), lambda tree: named(tree, 'Applied: Using refs'))
browser('upload', tab=tab, ref=upload_ref, paths=[str(ref_payload)])
until(lambda: browser('snapshot', tab=tab), lambda tree: named(tree, 'Uploaded: waymux-ref-upload-payload'))
other_tab = browser('new_tab', url=fixture.as_uri())['tab']
browser('snapshot', tab=other_tab)
stale_ref_error = 'stale browser element reference'
browser('click', tab=other_tab, ref=apply_ref, error=stale_ref_error)
browser('close_tab', tab=other_tab)
apply_ref = element_ref(browser('snapshot', tab=tab), 'Apply message', 'button', 'click')
browser('click', tab=tab, selector='#replace')
browser('click', tab=tab, ref=apply_ref, error=stale_ref_error)
replacement = element_ref(browser('snapshot', tab=tab), 'Apply message', 'button', 'click')
browser('type', tab=tab, selector='#message', text='Using replacement')
browser('click', tab=tab, ref=replacement)
until(lambda: browser('snapshot', tab=tab), lambda tree: named(tree, 'Applied: Using replacement'))
browser('navigate', tab=tab, url=initial.as_uri())
browser('navigate', tab=tab, url=fixture.as_uri())
browser('click', tab=tab, ref=replacement, error=stale_ref_error)
assert named(browser('snapshot', tab=tab), 'Not applied')

# A detached or adopted DOM node keeps its backend ID. The ref must still
# belong to the same frame, and a new ref in the destination must work.
adoption = root / 'adoption.html'
adoption.write_text("""<!doctype html>
<input id="target" aria-label="Move me">
<button id="detach" onclick="window.held = document.querySelector('#target'); held.remove()">Detach</button>
<button id="adopt" onclick="document.querySelector('iframe').contentDocument.body.append(window.held)">Adopt</button>
<iframe srcdoc="<title>Destination</title>"></iframe>""", encoding='utf-8')
adoption_tab = browser('new_tab', url=adoption.as_uri())['tab']
old_ref = element_ref(browser('snapshot', tab=adoption_tab), 'Move me', 'textbox', 'type')
browser('click', tab=adoption_tab, selector='#detach')
browser('type', tab=adoption_tab, ref=old_ref, text='wrong', error=stale_ref_error)
browser('click', tab=adoption_tab, selector='#adopt')
browser('type', tab=adoption_tab, ref=old_ref, text='wrong', error=stale_ref_error)
destination = next(frame['id'] for frame in browser('frames', tab=adoption_tab)['frames'] if frame.get('parent'))
new_ref = element_ref(browser('snapshot', tab=adoption_tab, frame=destination), 'Move me', 'textbox', 'type')
browser('type', tab=adoption_tab, ref=new_ref, text='right')
assert any(node['name'] == 'Move me' and node['value'] == 'right'
           for node in browser('snapshot', tab=adoption_tab, frame=destination)['nodes'])
browser('close_tab', tab=adoption_tab)

assert browser('dialog', tab=tab)['dialog'] is None
confirm_ref = element_ref(browser('snapshot', tab=tab), 'Open confirmation', 'button', 'click')
browser('click', tab=tab, ref=confirm_ref)
confirmation = until(lambda: browser('dialog', tab=tab)['dialog'], lambda dialog: dialog is not None)
assert (confirmation['kind'], confirmation['message']) == ('confirm', 'Confirm fixture?'), confirmation
browser('dismiss_dialog', tab=tab, id=confirmation['id'])
until(lambda: browser('snapshot', tab=tab), lambda tree: named(tree, 'Confirmation dismissed'))
browser('click', tab=tab, selector='#prompt')
prompt = until(lambda: browser('dialog', tab=tab)['dialog'], lambda dialog: dialog is not None)
assert (prompt['kind'], prompt['message']) == ('prompt', 'Enter fixture text'), prompt
browser('accept_dialog', tab=tab, id=confirmation['id'], error='stale browser dialog')
assert browser('dialog', tab=tab)['dialog']['id'] == prompt['id']
browser('accept_dialog', tab=tab, id=prompt['id'], text='Prompt café')
until(lambda: browser('snapshot', tab=tab), lambda tree: named(tree, 'Prompt: Prompt café'))
assert browser('dialog', tab=tab)['dialog'] is None

frames_url = f'{origin}/frames.html'
browser('navigate', tab=tab, url=frames_url)
frames = until(
    lambda: {frame['url']: frame for frame in browser('frames', tab=tab)['frames']},
    lambda listing: all(url in listing for url in (frames_url, same_frame_url, cross_frame_url)),
)
assert frames[frames_url].get('parent') is None, frames
browser('snapshot', tab=tab, frame='not-a-frame', error='browser frame not found')
for url in (same_frame_url, cross_frame_url):
    assert frames[url]['parent'] == frames[frames_url]['id'], frames
    assert named(browser('snapshot', tab=tab, frame=frames[url]['id']), 'Not applied in frame')
for url, label in [(same_frame_url, 'Same-origin'), (cross_frame_url, 'Cross-site')]:
    frame = frames[url]['id']
    snapshot = browser('snapshot', tab=tab, frame=frame)
    browser('type', tab=tab, ref=element_ref(snapshot, 'Frame message', 'textbox', 'type'), text=label)
    browser('click', tab=tab, ref=element_ref(snapshot, 'Apply frame message', 'button', 'click'))
    until(lambda: browser('snapshot', tab=tab, frame=frame), lambda tree: named(tree, f'{label}: {label}'))
    sibling_url, unaffected = (
        (cross_frame_url, 'Not applied in frame') if url == same_frame_url
        else (same_frame_url, 'Same-origin: Same-origin')
    )
    assert named(browser('snapshot', tab=tab, frame=frames[sibling_url]['id']), unaffected)
browser('click', tab=tab, selector='button')
frame = frames[cross_frame_url]['id']
frame_snapshot = browser('snapshot', tab=tab, frame=frame)
browser('type', tab=tab, ref=element_ref(frame_snapshot, 'Frame message', 'textbox', 'type'), text='Wrong')
browser('click', tab=tab, ref=element_ref(frame_snapshot, 'Apply frame message', 'button', 'click'),
        error='transformed Chromium iframe')
assert named(browser('snapshot', tab=tab, frame=frame), 'Cross-site: Cross-site')

browser('close_tab', tab=tab)
assert all(info['id'] != tab for info in browser('tabs')['tabs'])
browser('stop')
assert not browser_home.exists(), f'Chromium scope survived stop: {browser_home}'
assert not socket_tmp.exists(), f'Chromium socket directory survived stop: {socket_tmp}'
browser('tabs', error='no browser is running')

failed_executable = launcher('fail-chromium', 'exit 1')
browser('start', executable=failed_executable, error='initialize Chromium debugging pipe')
failed_tmp, failed_home = launch_paths()
assert not failed_home.exists(), f'Chromium scope survived startup failure: {failed_home}'
assert not failed_tmp.exists(), f'Chromium socket directory survived startup failure: {failed_tmp}'

profile = 'Browser_proof-1'
clean = 'Cookie: none, storage: none'
saved = 'Cookie: fixture=persisted, storage: persisted'
for invalid in ('', '../escape', 'a' * 65, 'café'):
    browser('start', executable=chromium, profile=invalid, error='profile')
browser('start', executable=chromium, profile=profile)
tab = browser('new_tab', url=profile_url)['tab']
assert named(browser('snapshot', tab=tab), clean, 'heading')
browser('click', tab=tab, selector='#save')
assert named(browser('snapshot', tab=tab), saved, 'heading')
waymux('new', 'browser-peer', '--size', '1024x768')
browser('start', session='browser-peer', executable=chromium, profile=profile, error='in use')
waymux('rm', 'browser-peer')
assert browser('stop')['graceful']

tracked_executable = launcher('track-chromium', f'exec {shlex.quote(chromium)} "$@"')
browser('start', executable=tracked_executable, profile=profile)
recreated_tmp, recreated_home = launch_paths()
tab = browser('new_tab', url=profile_url)['tab']
assert named(browser('snapshot', tab=tab), saved, 'heading')
waymux('rm', 'browser-e2e')
waymux('new', 'browser-e2e', '--size', '1024x768')
assert not recreated_home.exists(), f'Chromium scope survived recreation: {recreated_home}'
assert not recreated_tmp.exists(), f'Chromium socket directory survived recreation: {recreated_tmp}'
browser('start', executable=chromium, profile=profile)
tab = browser('new_tab', url=profile_url)['tab']
assert named(browser('snapshot', tab=tab), saved, 'heading')
assert browser('stop')['graceful']

for _ in range(2):
    browser('start', executable=chromium)
    tab = browser('new_tab', url=profile_url)['tab']
    assert named(browser('snapshot', tab=tab), clean, 'heading')
    browser('click', tab=tab, selector='#save')
    assert named(browser('snapshot', tab=tab), saved, 'heading')
    browser('stop')

print('PASS: sandboxed Chromium tabs, AX refs, CSS input, frames, dialogs, trace PNGs, transfers, profiles, and teardown')
PY
