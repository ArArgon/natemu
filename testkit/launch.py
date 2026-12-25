"""The one place a test starts natemu, a VM (docs/dev/testing.md, "A case's launch"): Natemu.start. natemu-host starts in
testkit.program_harness (testkit/tests/test_layout.py).

natemu reads every setting from its launch file and `--set KEY=VALUE`; it reads no environment variable. A test takes
the framework's rendered launch file, sets what it decides at run time and starts natemu (a driver through `ctx.natemu`):

    lf = LaunchFile.load(a.launch).set('boot.kernel.cmdline', cmdline).set('disk.root.path', overlay)
    with Natemu(n.stub, lf, out / 'boot-1') as vm:
        m = vm.wait_for(r'login: ', timeout=300)
        ...
    status, reason, text = vm.exit_status, vm.stop_reason, vm.serial()

natemu-host takes the same format (testkit.program_harness.command).
"""
import ctypes
import os
import pathlib
import pty
import re
import signal
import struct
import subprocess
import time
from typing import Sequence

from testkit.launchfile import LaunchError, LaunchFile
from testkit.settings import apply, word

POLL = 0.1
STOP_GRACE = 5.0            # seconds between SIGTERM and SIGKILL
_STOP = re.compile(r'^natemu: ([A-Z]\w*(?:\(.*\))?)\s*$', re.M)


def sets(settings: dict[str, object]) -> list[str]:
    """`--set KEY=VALUE` words for natemu or natemu-host: booleans as true/false, lists comma-joined."""
    return [w for k, v in settings.items() for w in ('--set', f'{k}={word(v)}')]


def stop_group(process: subprocess.Popen, grace: float = 2.0) -> None:
    """Stops a process started with start_new_session (a server, QEMU, a compiler) and its whole group: SIGTERM, then
    SIGKILL after `grace` seconds, for a descendant that outlived it too; reaps it."""
    try: os.killpg(process.pid, signal.SIGTERM)
    except ProcessLookupError: return
    try: process.wait(timeout=grace)
    except subprocess.TimeoutExpired: pass
    try: os.killpg(process.pid, signal.SIGKILL)
    except ProcessLookupError: pass
    process.wait()


def clean(raw: bytes | str) -> str:
    """Serial text with its line endings cleaned (`\\r\\n` and stray `\\r` gone)."""
    s = raw.decode(errors='replace') if isinstance(raw, bytes) else raw
    return s.replace('\r\n', '\n').replace('\r', '')


class Natemu:
    """natemu started from a launch file, in its own process group: `binary --config WORKDIR/launch.toml [--set ...]`,
    standard output and error in WORKDIR/stdout.log and stderr.log, COM1 in WORKDIR/serial.log unless the launch names
    another file. `sets` are extra command-line words, as `sets()` gives them. Leaving the `with` block stops the group.
    `stdin` and `stdout` replace the defaults (/dev/null, WORKDIR/stdout.log): `subprocess.PIPE` for a pipe the caller
    writes (`proc.stdin`; with `serial.stdin`, the guest's console input) or reads (a test of what happens when nobody
    does), or a pty's file descriptor. A launch with `serial.stdin` and neither given gets a pty console: natemu's standard
    input and output are the pty, COM1 on standard output unless the launch names a file, and the caller reads and writes
    the guest's console through `console` (the pty's controller descriptor, closed by `stop`)."""

    def __init__(self, binary, launch: pathlib.Path | LaunchFile, workdir, sets: Sequence[str] = (), stdin=None, stdout=None,
                 preexec_fn=None):
        self.binary, self.workdir, self.sets = pathlib.Path(binary), pathlib.Path(workdir), list(sets)
        self.stdin, self.stdout = stdin, stdout
        self.preexec_fn = preexec_fn            # run in the child before exec (a resource limit, say)
        self.launch = launch if isinstance(launch, LaunchFile) else LaunchFile.load(launch)
        self.proc: subprocess.Popen | None = None
        self.console: int | None = None

    @property
    def argv(self) -> list[str]:
        """natemu's command line: `binary --config WORKDIR/launch.toml [--set ...]`."""
        return [str(self.binary), '--config', str(self.workdir / 'launch.toml'), *self.sets]

    def start(self) -> 'Natemu':
        self.sets = apply(self.launch.table, self.sets)
        if not self.launch.get('engine.compile_cache'):
            raise LaunchError('the launch names no engine.compile_cache: every launch gets the framework\'s cache '
                              '(the rendered launch file) or "off"')
        self.workdir.mkdir(parents=True, exist_ok=True)
        stdin, stdout, tty = self.stdin, self.stdout, None
        if self.launch.get('serial.stdin') and stdin is None and stdout is None:
            self.console, tty = pty.openpty()
            stdin = stdout = tty
            if not self.launch.get('serial.output'): self.launch.set('serial.output', 'stdout')
        elif not self.launch.get('serial.output'): self.launch.set('serial.output', str(self.workdir / 'serial.log'))
        self.launch.save(self.workdir / 'launch.toml')
        try:
            with open(self.workdir / 'stdout.log', 'wb') as out, open(self.workdir / 'stderr.log', 'wb') as err:
                how = dict(stdin=subprocess.DEVNULL if stdin is None else stdin, stdout=out if stdout is None else stdout,
                           stderr=err, start_new_session=True, preexec_fn=self.preexec_fn)
                self.proc = subprocess.Popen(self.argv, **how)
        finally:
            if tty is not None: os.close(tty)
        return self

    def __enter__(self) -> 'Natemu':
        return self.start() if self.proc is None else self

    def __exit__(self, *exc) -> None:
        self.stop()

    # --- what it did ---

    def serial(self) -> str:
        if self.launch.get('serial.output') == 'stdout': return ''       # a console: the caller reads it
        f = pathlib.Path(self.launch.get('serial.output') or self.workdir / 'serial.log')
        try: return clean(f.read_bytes())
        except FileNotFoundError: return ''

    def stderr(self) -> str:
        try: return (self.workdir / 'stderr.log').read_text(errors='replace')
        except FileNotFoundError: return ''

    @property
    def exit_status(self) -> int | None:
        return None if self.proc is None else self.proc.poll()

    @property
    def stop_reason(self) -> str | None:
        """natemu's last `natemu: <Stop>` line on standard error (`Power(1)`), or None."""
        found = _STOP.findall(self.stderr())
        return found[-1] if found else None

    # --- waiting and stopping ---

    def wait_for(self, pattern, timeout: float) -> re.Match | None:
        """The first match of `pattern` in the serial output, or None at `timeout` seconds or when natemu ended first."""
        rx = re.compile(pattern)
        end = time.monotonic() + timeout
        while True:
            if m := rx.search(self.serial()): return m
            if self.proc is None or self.proc.poll() is not None or time.monotonic() >= end:
                return rx.search(self.serial())
            time.sleep(POLL)

    def send_signal_at(self, pattern, sig: int, timeout: float) -> bool:
        """Send `sig` to natemu's group once `pattern` is in the serial output; False if it never was."""
        if self.wait_for(pattern, timeout) is None: return False
        self._signal(sig)
        return True

    def wait(self, timeout: float | None = None) -> int | None:
        """natemu's exit status, or None when it still runs after `timeout` seconds."""
        if self.proc is None: return None
        try: return self.proc.wait(timeout)
        except subprocess.TimeoutExpired: return None

    def stop(self) -> int | None:
        """SIGTERM to the group, then SIGKILL after STOP_GRACE seconds; returns the exit status."""
        if self.proc is None: return None
        if self.proc.poll() is None:
            self._signal(signal.SIGTERM)
            if self.wait(STOP_GRACE) is None:
                self._signal(signal.SIGKILL)
                self.proc.wait()
        self._signal(signal.SIGKILL)            # whatever the group left behind
        if self.console is not None: os.close(self.console); self.console = None
        return self.proc.returncode

    def threads(self) -> list[tuple[bool, str, int]]:
        """(in a child process, name, base priority) of every thread of natemu and its children now, from macOS's libproc
        (sys/proc_info.h: PROC_PIDLISTTHREADIDS, PROC_PIDTHREADID64INFO; struct proc_threadinfo is 2 u64, 8 i32, the name)."""
        lib, found = ctypes.CDLL('/usr/lib/libproc.dylib'), []
        children = (ctypes.c_int * 1024)()
        n = lib.proc_listchildpids(self.proc.pid, children, ctypes.sizeof(children))
        for pid in (self.proc.pid, *children[:max(n, 0)]):
            ids, info = (ctypes.c_uint64 * 1024)(), ctypes.create_string_buffer(112)
            size = lib.proc_pidinfo(pid, 28, ctypes.c_uint64(0), ids, ctypes.sizeof(ids))
            for t in ids[:max(size, 0) // 8]:
                if lib.proc_pidinfo(pid, 15, ctypes.c_uint64(t), info, len(info)) == len(info):
                    name = info.raw[48:].split(b'\0')[0].decode(errors='replace')
                    found.append((pid != self.proc.pid, name, struct.unpack_from('8i', info.raw, 16)[6]))
        return found

    def _signal(self, sig: int) -> None:
        try: os.killpg(self.proc.pid, sig)
        except (ProcessLookupError, PermissionError): pass
