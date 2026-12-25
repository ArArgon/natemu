"""Stock Linux drivers against natemu's devices: one VM and one check per case. The cases, the guests' init, what the host does
meanwhile and the judges are the scripts', whose docstrings explain them: run_platform.py,
run_console.py, run_audio.py, run_display.py."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import hashlib
import importlib
from dataclasses import dataclass

import run_audio
import run_console
import run_display
import run_platform
from device_guest import device_vm
from io_common import write_json
from testkit.driver import Check, Driver, Group


def verdict(ctx, group, errors: list, **notes) -> None:
    """The group's one check; `notes`: what the run left beside its logs, for a failure's reader."""
    write_json(ctx.out / 'result.json', {'name': group.name, 'errors': errors, **notes})
    ctx.check(Check(group.name, 'fail' if errors else 'match', errors))


class Platform(Driver):
    @dataclass
    class Params:
        case: str                               # of run_platform.py's CASES
        skip_capability: bool = False           # pvpanic-panic: panic without checking the capability file first (a failure demonstration)

    def groups(self, ctx, case):
        yield Group(case.params.case)

    def run(self, ctx, case, group):
        r = run_platform.boot(device_vm(ctx, case, 'platform-inputs', 'platform.cpio'), group.name, case.params.skip_capability)
        verdict(ctx, group, run_platform.CASES[group.name].judge(r), returncode=r.returncode, timeout=r.timeout,
                after_trigger=r.after_trigger, options=sorted(r.options))


class Live(Driver):
    @dataclass
    class Params:
        case: str                               # live-map or live-rate, of run_platform.py's CASES
        rounds: int = 2000
        drops: int = 0                          # live-map's controls: 1 no vCPU drops its shadows, 2 no halted one; the VM must stop

    def groups(self, ctx, case):
        yield Group(case.params.case)

    def run(self, ctx, case, group):
        p = case.params
        r = run_platform.boot(device_vm(ctx, case, 'platform-inputs', 'platform.cpio'), group.name,
                              words=(f'live_rounds={p.rounds}', f'live_drops={p.drops}'))
        judge = run_platform.judge_live_break if p.drops else run_platform.CASES[group.name].judge
        lines = [l for l in r.serial.splitlines() if l.startswith('LIVE-')] + [l for l in r.stderr.splitlines() if l.startswith('natemu: live')]
        verdict(ctx, group, judge(r), returncode=r.returncode, timeout=r.timeout, live=lines)


class Console(Driver):
    @dataclass
    class Params:
        case: str                               # console-file or console-socket
        transport: str                          # mmio or pci
        sink: str = 'fifo'                      # console-file: fifo or file (run_console.boot)

    def groups(self, ctx, case):
        p = case.params
        yield Group(f'{p.case}-{p.transport}' + (f'-{p.sink}' if p.case == 'console-file' else ''))

    def run(self, ctx, case, group):
        p = case.params
        r = run_console.boot(device_vm(ctx, case, 'console-inputs', 'console.cpio'), p.case, p.transport, p.sink)
        (ctx.out / 'received.bin').write_bytes(r.received)
        verdict(ctx, group, run_console.JUDGES[p.case](r), returncode=r.returncode, timeout=r.timeout, received_bytes=len(r.received),
                received_sha256=hashlib.sha256(r.received).hexdigest(), sent_bytes=r.sent, nonce=r.nonce, timings=r.timings)


class Audio(Driver):
    @dataclass
    class Params:
        case: str                               # of run_audio.py's CASES

    def groups(self, ctx, case):
        yield Group(case.params.case)

    def run(self, ctx, case, group):
        r = run_audio.boot(device_vm(ctx, case, 'audio-inputs', 'audio.cpio'), group.name)
        verdict(ctx, group, run_audio.CASES[group.name].judge(r), returncode=r.returncode, timeout=r.timeout, control=r.control)


class Display(Driver):
    @dataclass
    class Params:
        case: str                               # of run_display.py's CASES

    def groups(self, ctx, case):
        yield Group(case.params.case)

    def run(self, ctx, case, group):
        r = run_display.boot(device_vm(ctx, case, 'display-inputs', 'display.cpio'), group.name, ctx.out)
        verdict(ctx, group, run_display.CASES[group.name].judge(r), returncode=r.returncode, timeout=r.timeout, control=r.control)


class SelfCheck(Driver):
    """A script's self_check, no VM: a failed assertion is the group's error."""
    @dataclass
    class Params:
        script: str

    def groups(self, ctx, case):
        yield Group('self-check')

    def run(self, ctx, case, group):
        importlib.import_module(case.params.script).self_check()
        ctx.check(Check(group.name))
