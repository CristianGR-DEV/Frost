#!/usr/bin/env python3
"""Exercise Frost's real sd-bus protocol without registering a desktop shortcut.
Usage: python3 src/hotkey/mock_portal.py /path/to/desktop-test-binary
Requires dbus-run-session, PyGObject Gio. Never accesses the real session bus.
"""
import os
import pathlib
import subprocess
import sys
import time
import secrets

# Always create a fresh, isolated D-Bus daemon. Do not copy any real portal.
if len(sys.argv) == 2:
    binary = str(pathlib.Path(sys.argv[1]).resolve())
    for case in ("success", "denied", "unassigned", "cancel"):
        token = secrets.token_hex(16)
        env = {**os.environ, "FROST_MOCK_ORIGINAL_BUS": os.environ.get("DBUS_SESSION_BUS_ADDRESS", ""), "FROST_MOCK_TOKEN": token}
        subprocess.run(["dbus-run-session", "--", sys.executable, __file__, binary, case, token], check=True, timeout=20, env=env)
    sys.exit(0)

if len(sys.argv) != 4 or sys.argv[2] not in {"success", "denied", "unassigned", "cancel"}:
    raise SystemExit(__doc__)

binary, case, token = sys.argv[1:]
assert token and token == os.environ.get("FROST_MOCK_TOKEN"), "private launcher token missing"
private_bus = os.environ.get("DBUS_SESSION_BUS_ADDRESS")
assert private_bus and private_bus != os.environ.get("FROST_MOCK_ORIGINAL_BUS"), "not a private bus"
from gi.repository import Gio, GLib
loop = GLib.MainLoop()
conn = Gio.bus_get_sync(Gio.BusType.SESSION, None)
root = '/org/freedesktop/portal/desktop'
api = 'org.freedesktop.portal.GlobalShortcuts'
request_api = 'org.freedesktop.portal.Request'
session_api = 'org.freedesktop.portal.Session'
owner = 'org.freedesktop.portal.Desktop'
request_names = set()
session = None
bind_seen = False
close_seen = False
cancel_seen = False
failed = []
regs = []

# Signatures defined by the public GlobalShortcuts portal v1/v2 interface.
xml = f'''<node>
<interface name="{api}">
  <method name="CreateSession"><arg type="a{{sv}}" direction="in"/><arg type="o" direction="out"/></method>
  <method name="BindShortcuts"><arg type="o" direction="in"/><arg type="a(sa{{sv}})" direction="in"/><arg type="s" direction="in"/><arg type="a{{sv}}" direction="in"/><arg type="o" direction="out"/></method>
</interface><interface name="{request_api}"><method name="Close"/></interface>
<interface name="{session_api}"><method name="Close"/></interface>
</node>'''
node = Gio.DBusNodeInfo.new_for_xml(xml)

def register(path, interface):
    regs.append(conn.register_object(path, node.lookup_interface(interface), method, None, None))
    assert regs[-1]

def later(callback):
    def run():
        try: callback()
        except Exception as exc:
            failed.append(str(exc)); loop.quit()
        return GLib.SOURCE_REMOVE
    GLib.timeout_add(25, run)

def response(path, code, results):
    conn.emit_signal(None, path, request_api, 'Response', GLib.Variant('(ua{sv})', (code, results)))

def event(name, path=None, key='toggle'):
    conn.emit_signal(None, root, api, name, GLib.Variant('(osta{sv})', (path or session, key, time.monotonic_ns() // 1_000_000, {})))

def method(connection, sender, path, iface, name, params, invocation):
    global session, bind_seen, close_seen, cancel_seen
    try:
        if iface == request_api:
            assert name == 'Close' and path in request_names
            cancel_seen = True
            invocation.return_value(None)
            return
        if iface == session_api:
            assert name == 'Close' and path == session
            close_seen = True
            invocation.return_value(None)
            return
        args = params.unpack()
        sender_path = sender.removeprefix(':').replace('.', '_')
        if name == 'CreateSession':
            options = args[0]
            assert set(options) == {'handle_token', 'session_handle_token'}
            session = f'{root}/session/{sender_path}/{options["session_handle_token"]}'
            register(session, session_api)
            req = f'{root}/request/{sender_path}/{options["handle_token"]}'
            request_names.add(req)
            register(req, request_api)
            invocation.return_value(GLib.Variant('(o)', (req,)))
            later(lambda: response(req, 0, {'session_handle': GLib.Variant('s', session)}))
        elif name == 'BindShortcuts':
            handle, shortcuts, parent, options = args
            assert handle == session and parent == '' and len(shortcuts) == 1
            key_id, data = shortcuts[0]
            assert key_id == 'toggle' and data['preferred_trigger'] == 'CTRL+SHIFT+F11'
            assert data['description']
            bind_seen = True
            req = f'{root}/request/{sender_path}/{options["handle_token"]}'
            request_names.add(req)
            register(req, request_api)
            invocation.return_value(GLib.Variant('(o)', (req,)))
            if case == 'cancel':
                return  # Keep request pending; the receiver is dropped.
            if case == 'denied':
                later(lambda: response(req, 2, {}))
            elif case == 'unassigned':
                later(lambda: response(req, 0, {'shortcuts': GLib.Variant('a(sa{sv})', [])}))
            else:
                def finish_bind():
                    response(req, 0, {'shortcuts': GLib.Variant('a(sa{sv})', [('toggle', {'trigger_description': GLib.Variant('s', 'Mock Ctrl+Shift+F11')})])})
                    later(lambda: (event('Activated', '/other/session'), event('Activated', key='other'), event('Activated'), event('Activated'), event('Deactivated'), event('Activated')))
                later(finish_bind)
        else:
            raise AssertionError(f'Unexpected method: {name}')
    except Exception as exc:
        failed.append(str(exc))
        invocation.return_dbus_error('org.freedesktop.portal.Error.Failed', str(exc) or 'mock assertion failed')

# Own the mock service on the private daemon before spawning the client.
result = conn.call_sync('org.freedesktop.DBus', '/org/freedesktop/DBus', 'org.freedesktop.DBus', 'RequestName', GLib.Variant('(su)', (owner, 4)), GLib.VariantType.new('(u)'), Gio.DBusCallFlags.NONE, 2000, None)
assert result.unpack() == (1,)
register(root, api)
child = subprocess.Popen([binary, '--exact', 'hotkey::private_portal_client', '--ignored', '--nocapture'], env={**os.environ, 'FROST_MOCK_PORTAL_CASE': case})
deadline = time.monotonic() + 14

def poll():
    if child.poll() is not None or time.monotonic() > deadline or failed:
        loop.quit()
        return GLib.SOURCE_REMOVE
    return GLib.SOURCE_CONTINUE
GLib.timeout_add(30, poll)
loop.run()
if child.poll() is None:
    child.terminate()
    child.wait(timeout=3)
assert child.returncode == 0, (case, child.returncode, failed)
assert bind_seen and close_seen and not failed, (case, bind_seen, close_seen, failed)
if case == 'cancel':
    assert cancel_seen, 'Pending request was not closed on cancellation'
print(f'Private portal mock ({case}): passed; session closed')
