"""How a natemu-host runs (docs/dev/testing.md, "A case's launch"). A driver starts one through `ctx.program`; a module that drives it
itself does

    cmd = program_harness.command(host, runtime, fexc, program, work, case.launch, sets=launch.sets({'debug.pool.enabled': True}))
    run = program_harness.execute(cmd, timeout)

A run's own settings are `--set` words over the case's launch file; nothing reaches natemu-host through the environment.

natemu-host starts only in this file, in `_host` (testkit/tests/test_layout.py): `execute` gives a Run, `start` what
subprocess.run would, `logged` leaves both streams in files, `boot_linux` is the driver's Linux and firmware boot.
"""
import json
import os
import pathlib
import subprocess
import time
from dataclasses import dataclass
from typing import NamedTuple, Sequence

from testkit.launch import stop_group
from testkit.launchfile import LaunchFile, write
from testkit.settings import Case


@dataclass
class Run:
    """One run-program invocation: its exit status, the report it printed (None unless it exited 0 with JSON) and both streams."""
    returncode: int | str       # 'timeout' for a run killed at its time limit
    report: dict | None
    stdout: str
    stderr: str
    elapsed: float = 0.0


_STARTED: dict = {}         # a command's fixed part -> (its case, its settings record): _host() completes the record


def command(host, runtime, fexc, program, work, launch=None, sets: Sequence[str] = (), extra: Sequence = ()) -> list[str]:
    """`natemu-host [--config LAUNCH] [--set K=V ...] RUNTIME run-program FEXC PROGRAM WORK EXTRA`. A profile or `--set`
    gives it its own launch file, WORK/vm-launch.toml (testkit.settings)."""
    record = None
    if launch and (case := Case.beside(launch)):
        r, record = case.start(pathlib.Path(work).name, sets)
        if case.changed: launch, sets = write(r.table, pathlib.Path(work) / 'vm-launch.toml'), r.words
    cfg = ['--config', str(launch)] if launch else []
    cmd = [str(host), *cfg, *sets, str(runtime), 'run-program', str(fexc), str(program), str(work)]
    if record: _STARTED[_fixed(cmd)] = case, record
    return [*cmd, *map(str, extra)]


def _fixed(cmd: Sequence) -> tuple | None:
    """RUNTIME run-program FEXC PROGRAM WORK of a command, which name one run."""
    words = tuple(map(str, cmd))
    return words[(i := words.index('run-program')) - 1:i + 4] if 'run-program' in words else None


class Ended(NamedTuple):
    """How a natemu-host ended. `late`: killed at its time limit. A stream that went to a file is None."""
    returncode: int | None
    late: bool
    stdout: str | bytes | None
    stderr: str | bytes | None
    elapsed: float


def _run(cmd: list[str], timeout, stdout, stderr, group: bool) -> Ended:
    t0 = time.monotonic()
    ended = lambda *a: Ended(*a, time.monotonic() - t0)
    if group:
        p = subprocess.Popen(cmd, stdin=subprocess.DEVNULL, stdout=stdout, stderr=stderr, start_new_session=True)
        try: p.wait(timeout=timeout)
        except subprocess.TimeoutExpired: stop_group(p); return ended(p.returncode, True, None, None)
        except BaseException: stop_group(p); raise
        return ended(p.returncode, False, None, None)
    pipe = lambda f: subprocess.PIPE if f is None else f
    try: r = subprocess.run(cmd, stdout=pipe(stdout), stderr=pipe(stderr), text=True, timeout=timeout)
    except subprocess.TimeoutExpired as e: return ended(None, True, e.stdout, e.stderr)
    return ended(r.returncode, False, r.stdout, r.stderr)


def _host(cmd: Sequence, timeout: float | None, stdout=None, stderr=None, group=False) -> Ended:
    """The one place natemu-host starts. `stdout`, `stderr`: open files (None: captured as text). `group`: a process group
    of its own, stopped as a whole at the time limit, without standard input."""
    cmd = [str(c) for c in cmd]
    e = _run(cmd, timeout, stdout, stderr, group)
    if started := _STARTED.pop(_fixed(cmd), None):
        text = lambda s, f: pathlib.Path(f.name).read_text(errors='replace') if f else s.decode(errors='replace') if isinstance(s, bytes) else s or ''
        started[0].confirm(started[1], text(e.stderr, stderr) + text(e.stdout, stdout))
    return e


def start(cmd: Sequence, timeout: float | None = None, stdout=None, stderr=None) -> subprocess.CompletedProcess:
    """`subprocess.run(cmd, capture_output=True, text=True, timeout=timeout)` for a natemu-host command, TimeoutExpired
    included; a stream goes to an open file where one is given."""
    e = _host(cmd, timeout, stdout, stderr)
    if e.late: raise subprocess.TimeoutExpired(cmd, timeout, e.stdout, e.stderr)
    return subprocess.CompletedProcess(cmd, e.returncode, e.stdout, e.stderr)


def logged(cmd: Sequence, work: pathlib.Path, timeout: float = 120) -> tuple[int, bool]:
    """The command in its own process group, its streams in WORK/stdout.log and WORK/stderr.log: (exit status, whether it
    was stopped at `timeout` seconds)."""
    with (work / 'stdout.log').open('wb') as out, (work / 'stderr.log').open('wb') as err:
        e = _host(cmd, timeout, out, err, group=True)
    return e.returncode, e.late


def boot_linux(host, runtime, launch, extra: Sequence = (), timeout: float | None = None) -> subprocess.CompletedProcess:
    """`natemu-host --config LAUNCH RUNTIME boot-linux EXTRA` (a kernel, or a firmware image, as LAUNCH says), as start()."""
    return start([host, '--config', launch, runtime, 'boot-linux', *extra], timeout)


def run_program(args, program_text: str, work: pathlib.Path, extra: Sequence = (), sets: Sequence[str] = (),
                timeout: float | None = None) -> Run:
    """Writes `program_text` to WORK/program.txt and runs it with the case's launch (`args.launch`), `sets` over it
    (`testkit.launch.sets({...})`) and run-program's own options `extra`. A run still going after `timeout` seconds is
    killed: returncode 'timeout'."""
    work.mkdir(parents=True, exist_ok=True)
    (work / 'program.txt').write_text(program_text)
    cmd = command(args.host, args.runtime, args.fexc, work / 'program.txt', work, getattr(args, 'launch', None), sets, extra)
    return execute(cmd, timeout)


def execute(cmd: Sequence, timeout: float | None = None) -> Run:
    """A natemu-host command's Run."""
    e = _host(cmd, timeout)
    if e.late:
        err = e.stderr.decode(errors='replace') if isinstance(e.stderr, bytes) else e.stderr or ''
        return Run('timeout', None, '', f'killed after {timeout} s; stderr: {err[-1800:]}', e.elapsed)
    return Run(e.returncode, json.loads(e.stdout) if e.returncode == 0 and e.stdout.strip() else None, e.stdout, e.stderr, e.elapsed)


# The driver option that turns on admission's code-shape debug check (off by default in the host). Passed by every test
# runner (the programs harness, the fault families, `driver` below unless told not to, upstream_tests/run_asm); not by
# run_slice3_vm's `contain` (isolation must not depend on it) or
# tools/bench/run_natemu.py (the host's default admission).
CODE_SHAPE = ['--code-shape']


def frame_alias_args():
    """Test-driver override only: make selected-page and unmapped-hole probes deterministic."""
    va = os.environ.get('NATEMU_TEST_GUEST_STATE_ALIAS')
    return ['--guest-state-alias', va] if va is not None else []


def driver(host, runtime, fexc, text, work, extra=(), timeout=None, shape=True, launch=None, sets=()):
    """Runs one description; (returncode, stdout JSON or None, stderr). A run still going after `timeout` seconds is
    killed: returncode 'timeout'. `launch`: the case's launch file , `sets` (`testkit.launch.sets`)
    over it. `shape` False: without `--code-shape` (so without the reuse check), as production runs."""
    work.mkdir(parents=True, exist_ok=True)
    (work / 'program.txt').write_text(text)
    run = execute(command(host, runtime, fexc, work / 'program.txt', work, launch, sets,
                          [*frame_alias_args(), *(CODE_SHAPE if shape else []), *extra]), timeout)
    return run.returncode, run.report, run.stderr[-1800:] if run.returncode == 'timeout' else run.stderr[-2000:]


def watchdog_ms(ms: int) -> list[str]:
    """`--set debug.run.watchdog=SECONDS` for a budget given in milliseconds (the key takes fractions of a second)."""
    return ['--set', f'debug.run.watchdog={ms / 1000:g}']


def launch_file(args) -> LaunchFile:
    """The case's launch (`args.launch`, its file or a driver's `case.launch`) for reading what the case sets; an empty one when
    the script runs without."""
    given = getattr(args, 'launch', None)
    return given if isinstance(given, LaunchFile) else LaunchFile.load(given) if given else LaunchFile()


def setting(args, key: str, default=None):
    """One of the case's launch settings (dotted key, e.g. `debug.translation.stop_at`), `default` when it names none."""
    return launch_file(args).get(key, default)


def ram_bytes(args) -> int:
    """The guest RAM the case's launch gives (`machine.ram`: bytes, 0x hex or a K/M/G suffix), 2 GiB when it gives none."""
    v = setting(args, 'machine.ram')
    if v is None: return 2 << 30
    if isinstance(v, int): return v
    text = str(v).strip()
    shift = {'k': 10, 'm': 20, 'g': 30}.get(text[-1].lower(), 0)
    return int(text[:-1] if shift else text, 0) << shift
