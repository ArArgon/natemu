"""The display benchmark: kms_pattern bench under natemu and under QEMU, run_display.py's bench_natemu and bench_qemu."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import json
from dataclasses import dataclass

import run_display
from device_guest import device_vm
from testkit.driver import Check, Driver, Group


class DisplayFill(Driver):
    """The time to fill the framebuffer and guest RAM, and natemu's of a snapshot. The check says that every number came."""
    @dataclass
    class Params:
        emu: str                                # natemu or qemu
        bytes: int = 1 << 30
        snapshots: int = 100                    # natemu only

    def groups(self, ctx, case):
        yield Group('display-fill')

    def run(self, ctx, case, group):
        p = case.params
        if p.emu == 'natemu':
            result = run_display.bench_natemu(device_vm(ctx, case, 'display-inputs', 'display.cpio'), ctx.out, p.bytes, p.snapshots)
        else:
            result = run_display.bench_qemu(ctx.need('qemu-system') / 'qemu-system-x86_64', ctx.need('display-inputs'), ctx.out, p.bytes)
        result.update(emu=p.emu, bytes_asked=p.bytes)
        for name, unit, better in (('vram_s', 's', 'lower'), ('ram_s', 's', 'lower'), ('vram_gib_s', 'GiB/s', 'higher'),
                                   ('ram_gib_s', 'GiB/s', 'higher'), ('vram_over_ram', 'ratio', 'lower')):
            ctx.metric(name, result[name], unit, better=better)
        if 'snapshot' in result: ctx.metric('snapshot_mean_ms', result['snapshot']['mean_ms'], 'ms', better='lower')
        ctx.check(Check(group.name, note=json.dumps(result)))
