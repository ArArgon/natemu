"""testkit.boot_timing: one boot polled from its start to the caller's line, the cap or its end, then stopped."""
import sys
import time

from testkit import boot_timing
from testkit.launch import Natemu
from testkit.launchfile import LaunchFile

# Another emulator's stand-in: writes its console file, then the end line after a pause, then idles (or exits).
EMU = '''import sys, time
open(sys.argv[1], 'w').write('booting\\n'); time.sleep(0.3)
open(sys.argv[1], 'a').write('login: \\n'); print('err', file=sys.stderr, flush=True)
if sys.argv[2] == 'idle': time.sleep(60)
'''


def _emu(tmp_path, mode):
    s = tmp_path / 'emu.py'; s.write_text(EMU)
    return [sys.executable, s, tmp_path / 'serial', mode]


def test_marks_are_timed_from_start(tmp_path, monkeypatch):
    monkeypatch.setattr(boot_timing, 'foreign', lambda me: set())
    seen = {}

    def tick(now, t0):
        text = (tmp_path / 'serial').read_text() if (tmp_path / 'serial').exists() else ''
        if 'login: ' in text: seen.setdefault('login', now - t0)
        return 'login' in seen
    b = boot_timing.time_boot(_emu(tmp_path, 'idle'), tmp_path, 'q', 30, tick)
    assert 0.25 < seen['login'] < 10 and b.capped and b.process.returncode is not None        # stopped by SIGINT
    assert b.cmd[0] == sys.executable and 'err' in b.stderr() and (tmp_path / 'q.stdout').exists()


def test_a_missing_mark_is_none_not_an_error(tmp_path, monkeypatch):
    """A boot that ends before the caller's line: not capped, the line never seen; the cap stops one that idles."""
    monkeypatch.setattr(boot_timing, 'foreign', lambda me: {'1 other-vm'})
    b = boot_timing.time_boot(_emu(tmp_path, 'exit'), tmp_path, 'q', 30, lambda now, t0: False)
    assert not b.capped and b.process.returncode == 0 and b.others == {'1 other-vm'}
    t = time.monotonic()
    b = boot_timing.time_boot(_emu(tmp_path, 'idle'), tmp_path, 'q', 1, lambda now, t0: False)
    assert b.capped and time.monotonic() - t < 15 and b.ended - b.t0 >= 1


def test_natemu_starts_through_launch(tmp_path, monkeypatch):
    monkeypatch.setattr(boot_timing, 'foreign', lambda me: set())
    f = tmp_path / 'natemu'
    f.write_text(f'#!{sys.executable}\nimport sys, time\nprint("natemu: Power(1)", file=sys.stderr, flush=True); time.sleep(60)\n')
    f.chmod(0o755)
    vm = Natemu(f, LaunchFile({'engine': {'compile_cache': 'off'}}), tmp_path / 'n')
    err = tmp_path / 'n' / 'stderr.log'
    b = boot_timing.time_boot(vm, tmp_path, 'n', 30, lambda now, t0: err.exists() and 'Power(1)' in err.read_text())
    assert b.capped and b.cmd == vm.argv and 'Power(1)' in b.stderr() and b.stderr_path == tmp_path / 'n' / 'stderr.log'
