"""The one boot-timing harness of tools/bench boot.py, fwboot.py and run.py: one boot, natemu or another emulator,
its console file polled from process start until the caller has what it times, the cap or the process's end, with a
check for foreign VM processes every half second (a timing taken beside another VM is `contended`).

    boot = time_boot(Natemu(stub, lf, out / name) or qemu_argv, out, name, cap, tick)
    # tick(now, t0) runs every `interval` s (time.monotonic() values); it reads the console and returns True to stop
    boot.t0, boot.ended, boot.process.returncode, boot.capped, boot.others, boot.cmd, boot.stderr()

natemu starts through testkit.launch (its files in OUT/NAME/: launch.toml, stdout.log, stderr.log); another emulator's
command line runs with standard input /dev/null and its output in OUT/NAME.stdout and OUT/NAME.stderr. A boot still
running at the end is stopped: natemu by Natemu.stop (SIGTERM, then SIGKILL), another emulator by SIGINT (QEMU's
clean exit), then SIGKILL after 10 s.
"""
import pathlib
import signal
import subprocess
import time
from dataclasses import dataclass, field
from typing import Callable, Sequence

from testkit import paths
from testkit.launch import Natemu

FOREIGN_EVERY = 0.5


def foreign(me: int) -> set[str]:
    """Foreign VM processes (tools/bench/vms.sh): not `me` and not one of its children."""
    found = set()
    vms = paths.repo_root() / 'tools' / 'bench' / 'vms.sh'
    for line in subprocess.run(['sh', vms], capture_output=True, text=True).stdout.splitlines():
        pid, ppid, command = (line.split(None, 2) + [''])[:3]
        if int(pid) != me and int(ppid) != me: found.add(f'{pid} {command.strip()[:160]}')
    return found


@dataclass
class Boot:
    t0: float                       # time.monotonic() just before the process started
    process: subprocess.Popen
    cmd: list[str]
    stderr_path: pathlib.Path
    capped: bool = False            # still running at the end (the cap, or the caller's stop): stopped here
    ended: float = 0.0              # time.monotonic() when the polling ended (before any stop)
    others: set = field(default_factory=set)

    def stderr(self) -> str:
        try: return self.stderr_path.read_text(errors='replace')
        except FileNotFoundError: return ''


def time_boot(target: Natemu | Sequence, out, name: str, cap: float, tick: Callable[[float, float], bool],
              interval: float = 0.05) -> Boot:
    """Starts `target` (natemu or another emulator's argv), then every `interval` s: the foreign-VM check (every
    FOREIGN_EVERY s) and tick(now, t0) (time.monotonic() values), until tick returns True, `cap` s from the start or the process's end.
    A boot still running then is stopped (`capped`)."""
    out = pathlib.Path(out)
    t0 = time.monotonic()
    if isinstance(target, Natemu):
        p = target.start().proc
        b = Boot(t0, p, target.argv, target.workdir / 'stderr.log')
    else:
        cmd = [str(c) for c in target]
        with open(out / f'{name}.stdout', 'w') as so, open(out / f'{name}.stderr', 'w') as se:
            p = subprocess.Popen(cmd, stdin=subprocess.DEVNULL, stdout=so, stderr=se)
        b = Boot(t0, p, cmd, out / f'{name}.stderr')
    last = 0.0
    while time.monotonic() - t0 < cap and p.poll() is None:
        time.sleep(interval)
        now = time.monotonic()
        if now - last >= FOREIGN_EVERY:
            b.others |= foreign(p.pid); last = now
        if tick(now, t0): break
    b.ended = time.monotonic()
    b.capped = p.poll() is None
    if isinstance(target, Natemu): target.stop()        # also one that ended by itself: its settings are confirmed there
    elif b.capped:
        p.send_signal(signal.SIGINT)
        try: p.wait(10)
        except subprocess.TimeoutExpired: p.kill(); p.wait()
    return b
