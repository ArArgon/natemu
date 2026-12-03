"""testkit.launch: natemu started from a launch file and --set only, watched and stopped as a process group."""
import json
import os
import signal
import sys
import time
import tomllib

import pytest

from testkit import launch
from testkit.launchfile import LaunchError, LaunchFile

# A stand-in for natemu: records its argv, writes COM1 where the launch says, reports a stop on
# standard error. With `debug.run.inspect = true` it starts a child and both sleep (a running VM).
FAKE = r'''#!{python}
import json, os, pathlib, subprocess, sys, time, tomllib
cfg = pathlib.Path(sys.argv[sys.argv.index('--config') + 1])
t = tomllib.loads(cfg.read_text())
pathlib.Path(sys.argv[0] + '.argv').write_text(json.dumps({{'argv': sys.argv[1:]}}))
serial = open(t['serial']['output'], 'wb')
serial.write(b'boot\r\nlogin: \r\n'); serial.flush()
if t.get('debug', {{}}).get('run', {{}}).get('inspect'):
    child = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(60)'])
    pathlib.Path(sys.argv[0] + '.child').write_text(str(child.pid))
    time.sleep(60)
print('natemu: pci: something', file=sys.stderr)
print('natemu: Power(1)', file=sys.stderr)
'''


@pytest.fixture
def fake(tmp_path):
    f = tmp_path / 'natemu'
    f.write_text(FAKE.format(python=sys.executable)); f.chmod(0o755)
    return f


def _launch(tmp_path, **debug):
    lf = LaunchFile({'engine': {'compile_cache': str(tmp_path / 'cc')}, 'machine': {'vcpus': 1}})
    if debug: lf.set('debug.run', debug)
    return lf


def test_start_uses_only_config_and_set(tmp_path, fake):
    path = _launch(tmp_path).save(tmp_path / 'framework.toml')
    with launch.Natemu(fake, path, tmp_path / 'w', launch.sets({'engine.fp': 'accurate', 'debug.pool.enabled': False,
                                                                  'debug.translation.hide_features': ['afp', 'x']})) as vm:
        assert vm.wait(10) == 0
    seen = json.loads((tmp_path / 'natemu.argv').read_text())
    w = tmp_path / 'w'
    assert seen['argv'] == ['--config', str(w / 'launch.toml'), '--set', 'engine.fp=accurate', '--set', 'debug.pool.enabled=false',
                            '--set', 'debug.translation.hide_features=afp,x']
    t = tomllib.loads((w / 'launch.toml').read_text())
    assert t['serial']['output'] == str(w / 'serial.log') and t['machine'] == {'vcpus': 1}
    assert tomllib.loads(path.read_text()).get('serial') is None             # the framework's file is not changed
    assert (w / 'stdout.log').exists() and 'Power(1)' in (w / 'stderr.log').read_text()


def test_serial_is_cleaned(tmp_path, fake):
    with launch.Natemu(fake, _launch(tmp_path), tmp_path / 'w') as vm:
        assert vm.wait_for(r'login: \n', 10) is not None
        vm.wait(10)
    assert vm.serial() == 'boot\nlogin: \n'


def test_stop_reason_is_read_from_stderr(tmp_path, fake):
    with launch.Natemu(fake, _launch(tmp_path), tmp_path / 'w') as vm:
        vm.wait(10)
    assert vm.exit_status == 0 and vm.stop_reason == 'Power(1)'


def test_stop_kills_the_group(tmp_path, fake):
    vm = launch.Natemu(fake, _launch(tmp_path, inspect=True), tmp_path / 'w').start()
    try:
        assert vm.wait_for('login', 10)
        for _ in range(100):
            if (tmp_path / 'natemu.child').exists(): break
            time.sleep(0.05)
        child = int((tmp_path / 'natemu.child').read_text())
        assert vm.wait(0.2) is None                       # still running
    finally:
        vm.stop()
    assert vm.exit_status == -signal.SIGTERM
    for _ in range(100):
        try: os.kill(child, 0)
        except ProcessLookupError: break
        time.sleep(0.05)
    else:
        pytest.fail('the child natemu started outlived stop()')


def test_send_signal_at(tmp_path, fake):
    vm = launch.Natemu(fake, _launch(tmp_path, inspect=True), tmp_path / 'w').start()
    try:
        assert vm.send_signal_at('login', signal.SIGINT, 10)
        assert vm.wait(10) is not None and vm.exit_status != 0
        assert not vm.send_signal_at('never printed', signal.SIGINT, 0.2)
    finally:
        vm.stop()


def test_launchfile_set_edits_a_device_by_id(tmp_path):
    lf = LaunchFile({'disk': [{'id': 'root', 'path': 'a.raw'}, {'id': 'data', 'path': 'b.raw'}], 'machine': {'vcpus': 1}})
    lf.set('disk.data.path', tmp_path / 'c.raw').set('disk.root.readonly', True).set('boot.kernel.image', 'vmlinuz')
    assert lf.get('disk.data.path') == tmp_path / 'c.raw' and lf.get('disk.root.readonly') is True
    assert lf.get('disk.none.path', 'x') == 'x' and lf.get('machine.ram') is None
    with pytest.raises(KeyError, match='no \\[\\[disk\\]\\] with id = "none"'):
        lf.set('disk.none.path', 'x')
    t = tomllib.loads(lf.save(tmp_path / 'l.toml').read_text())
    assert t['disk'] == [{'id': 'root', 'path': 'a.raw', 'readonly': True}, {'id': 'data', 'path': str(tmp_path / 'c.raw')}]
    assert t['boot'] == {'kernel': {'image': 'vmlinuz'}} and LaunchFile.load(tmp_path / 'l.toml').table == t


def test_a_launch_without_a_compile_cache_is_refused(tmp_path, fake):
    with pytest.raises(LaunchError, match='compile_cache'):
        launch.Natemu(fake, LaunchFile({'machine': {'vcpus': 1}}), tmp_path / 'w').start()
    assert not (tmp_path / 'natemu.argv').exists()
    with launch.Natemu(fake, LaunchFile({'engine': {'compile_cache': 'off'}}), tmp_path / 'w') as vm:   # "off" is a choice
        assert vm.wait(10) == 0


def test_sets_words():
    assert launch.sets({'a.b': True, 'c': [1, 'x'], 'd': 3}) == ['--set', 'a.b=true', '--set', 'c=1,x', '--set', 'd=3']


def test_preexec_fn_runs_in_the_child(tmp_path, fake):
    marker = tmp_path / 'child-saw-this'
    path = _launch(tmp_path).save(tmp_path / 'framework.toml')
    with launch.Natemu(fake, path, tmp_path / 'w', preexec_fn=lambda: os.environ.__setitem__('X', '1') or marker.write_text('x')) as vm:
        assert vm.wait(10) == 0
    assert marker.exists()


def test_serial_stdin_gets_a_pty_console(tmp_path):
    """A launch with serial.stdin and no stdin/stdout given: natemu's standard input and output are a pty, COM1 on standard
    output; the caller talks to the guest through `console`, which `stop` closes."""
    f = tmp_path / 'natemu'
    f.write_text(f'#!{sys.executable}\nimport os, sys\nprint("tty" if os.isatty(0) and os.isatty(1) else "no", flush=True)\n'
                 'print("got " + sys.stdin.readline().strip(), flush=True)\n')
    f.chmod(0o755)
    lf = LaunchFile({'engine': {'compile_cache': 'off'}, 'serial': {'stdin': True}})
    with launch.Natemu(f, lf, tmp_path / 'w') as vm:
        os.write(vm.console, b'hello\n')
        seen, end = b'', time.monotonic() + 10
        while b'got hello' not in seen and time.monotonic() < end:
            try: seen += os.read(vm.console, 4096)
            except OSError: break
        assert vm.wait(10) == 0
    assert b'tty' in seen and b'got hello' in seen, seen
    assert vm.console is None and vm.serial() == ''
    assert tomllib.loads((tmp_path / 'w' / 'launch.toml').read_text())['serial'] == {'stdin': True, 'output': 'stdout'}
    assert vm.argv == [str(f), '--config', str(tmp_path / 'w' / 'launch.toml')]
