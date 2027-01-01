"""Linux integration test only: mock the XDG portal, not the PipeWire or codec stack."""
import asyncio
import json
import os
import socket
import subprocess
import tempfile
from contextlib import ExitStack
from pathlib import Path

from dbus_next import Message, MessageType, Variant
from dbus_next.aio import MessageBus


class Portal:
    def __init__(self, bus, root, node, handles):
        self.bus, self.root, self.handles = bus, root, handles
        self.node = node['id']
        self.serial = node['info']['props']['object.serial']
        self.session = None
        self.input = []
        self.closed = 0
        self.rejected = 0

    def handle(self, msg):
        if msg.message_type != MessageType.METHOD_CALL:
            return
        reply = Message.new_method_return
        method = msg.member
        if method == 'GetAll':
            return reply(msg, 'a{sv}', [{'version': Variant('u', 6)}])
        if method == 'Get':
            return reply(msg, 'v', [Variant('u', 6)])
        if method in ('CreateSession', 'SelectDevices', 'SelectSources', 'Start'):
            who = msg.sender[1:].replace('.', '_')
            path = '/org/freedesktop/portal/desktop'
            opts, data = msg.body[-1], {}
            req = f"{path}/request/{who}/{opts['handle_token'].value}"
            if method == 'CreateSession':
                assert self.session is None
                assert msg.interface.endswith('RemoteDesktop' if self.closed == 1 else 'ScreenCast')
                self.session = f"{path}/session/{who}/{opts['session_handle_token'].value}"
                data['session_handle'] = Variant('s', self.session)
            elif method == 'SelectDevices':
                assert self.closed == 1 and opts['types'].value == 3
                assert opts['persist_mode'].value == 0
            elif method == 'SelectSources':
                assert opts['types'].value == (2 if self.closed >= 2 else 1)
                assert 'persist_mode' not in opts and not opts['multiple'].value
                assert opts['cursor_mode'].value == 2  # EMBEDDED
            else:
                assert msg.body[0] == self.session
                props = {'size': Variant('(ii)', [320, 240]), 'source_type': Variant('u', 1),
                         'pipewire-serial': Variant('t', self.serial)}
                streams = [[self.node, props]]
                if self.closed == 2:
                    props['source_type'] = Variant('u', 2)
                elif self.closed == 3:
                    # Invalid grants: monitor, unknown, then multiple windows.
                    if self.rejected == 1:
                        del props['source_type']
                    elif self.rejected == 2:
                        props['source_type'] = Variant('u', 2)
                        streams.append([self.node + 1, props])
                    self.rejected += 1
                    self.session = None
                data['streams'] = Variant('a(ua{sv})', streams)
                if self.closed == 1:
                    data['devices'] = Variant('u', 3)
            signal = Message.new_signal(req, 'org.freedesktop.portal.Request', 'Response',
                                        'ua{sv}', [0, data])
            asyncio.get_running_loop().call_soon(self.bus.send, signal)
            return reply(msg, 'o', [req])
        if method == 'OpenPipeWireRemote':
            assert msg.body[0] == self.session
            sock = self.handles.enter_context(socket.socket(socket.AF_UNIX, socket.SOCK_STREAM))
            sock.connect(str(self.root / 'pipewire-0'))
            return reply(msg, 'h', [0], unix_fds=[sock.fileno()])
        if method.startswith('Notify'):
            assert self.closed == 1 and msg.body[0] == self.session
            self.input.append((method, msg.body[2:]))
            return reply(msg)

    def revoke(self):
        (self.root / 'revoke').unlink()
        self.bus.send(Message.new_signal(self.session, 'org.freedesktop.portal.Session',
                                         'Closed', 'a{sv}', [{}]))
        self.session = None
        self.closed += 1


async def run(root, handles):
    # No service activation, display, session manager, system bus or real user sockets.
    for key in ['DISPLAY', 'WAYLAND_DISPLAY', 'PIPEWIRE_CORE', 'PIPEWIRE_NODE']:
        os.environ.pop(key, None)
    os.environ.update(RAINREMOTE_PORTAL_FIXTURE=str(root), XDG_RUNTIME_DIR=str(root),
                      XDG_CONFIG_HOME=str(root), PIPEWIRE_RUNTIME_DIR=str(root),
                      PIPEWIRE_REMOTE='pipewire-0', DBUS_SYSTEM_BUS_ADDRESS='unix:path=/dev/null/rr',
                      DBUS_SESSION_BUS_ADDRESS=f'unix:path={root}/bus')
    conf = root / 'bus.conf'
    conf.write_text(f'''<busconfig><type>session</type><listen>unix:path={root}/bus</listen>
        <auth>EXTERNAL</auth><policy context="default"><allow own="*"/>
        <allow send_destination="*"/><allow receive_sender="*"/></policy></busconfig>''')

    def start(*args):
        process = handles.enter_context(subprocess.Popen(args))
        handles.callback(process.kill)
        return process

    start('dbus-daemon', '--nofork', f'--config-file={conf}')
    while not (root / 'bus').is_socket():
        await asyncio.sleep(.02)
    bus = await MessageBus(negotiate_unix_fd=True).connect()
    handles.callback(bus.disconnect)
    start('pipewire')
    while not (root / 'pipewire-0').is_socket():
        await asyncio.sleep(.02)
    start('gst-launch-1.0', '-q', 'videotestsrc', 'is-live=true', 'pattern=blue', '!',
          'video/x-raw,format=RGB,width=640,height=480,framerate=30/1', '!', 'pipewiresink',
          'mode=provide', 'stream-properties=props,node.name=sim,media.class=Video/Source')
    while True:
        nodes = json.loads(subprocess.check_output(['pw-dump'], timeout=3))
        source = next((n for n in nodes if n.get('info', {}).get('props', {}).get('node.name') == 'sim'), None)
        if source:
            break
        await asyncio.sleep(.05)
    portal = Portal(bus, root, source, handles)
    bus.add_message_handler(portal.handle)
    await bus.request_name('org.freedesktop.portal.Desktop')
    test = start('cargo', 'test', '--locked', '--all-features', '--test', 'portal', '--',
                 '--ignored', '--exact', 'private_portal_roundtrip')
    linked = False
    while test.poll() is None:
        if (root / 'revoke').exists():
            portal.revoke()
            linked = False
        if portal.session and not linked:
            ports = await asyncio.to_thread(subprocess.check_output, ['pw-link', '-i'], text=True, timeout=3)
            inputs = ports.splitlines()
            if inputs:
                await asyncio.to_thread(subprocess.run, ['pw-link', 'sim:capture_1', inputs[0]], check=True, timeout=3)
                linked = True
        await asyncio.sleep(.03)
    assert test.returncode == 0 and portal.closed == 3 and portal.rejected == 3
    assert portal.input == [('NotifyPointerMotionAbsolute', [portal.node, 319., 239.]),
                            ('NotifyKeyboardKeycode', [30, 1]), ('NotifyKeyboardKeycode', [30, 0])]


if __name__ == '__main__':
    if not __debug__:
        raise RuntimeError('Run without -O so assertions are checked')
    with tempfile.TemporaryDirectory(dir='/tmp') as tmp, ExitStack() as resources:
        asyncio.run(asyncio.wait_for(run(Path(tmp), resources), 120))
