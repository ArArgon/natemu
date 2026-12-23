"""The drivers of the benchmark scripts under tools/bench (docs/dev/testing.md, "A test driver"): each calls its script's
function; what the script measures and verifies is in the script. A benchmark is one check, named like its case."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import dataclasses
import types

from bench_boot import Boot, exit_check, vcpus  # noqa: F401  (Boot: the family's driver)
from testkit import driver as drivers
from testkit.driver import Check, Driver, Group


class DebianBoot(Driver):
    """tools/bench/boot.py: one Debian boot timed to its end-point line."""
    @dataclasses.dataclass
    class Params:
        emu: str = 'natemu'             # natemu, qemu-multi, qemu-single
        vcpus: int = 1

    def groups(self, ctx, case):
        return [Group(case.name)]

    def run(self, ctx, case, group):
        from bench import boot as logic     # tools/bench/boot.py
        p = case.params
        a = types.SimpleNamespace(out=str(ctx.out), name='boot', emu=p.emu, vcpus=str(p.vcpus), kernel=str(ctx.need('debian-kernel')),
                                  initrd=None, kaslr=False, launch=None, cache_dir=None, natemu=None, natemu_set=[],
                                  qemu='/opt/homebrew/bin/qemu-system-x86_64')
        if p.emu == 'natemu':
            ctx.need('natemu')
            a.launch, a.natemu = str(ctx.launch_file), str(drivers.natemu().stub)
        exit_check(ctx, case.name, logic.boot(a))


class Micro(Driver):
    """tools/bench/run_natemu.py: ns per guest instruction, a check per benchmark of benchmarks.json (steady state)."""
    @dataclasses.dataclass
    class Params:
        reps: int = 5
        scale: float = 1.0
        bench: str = ''                 # names, comma-separated; '': all
        max_block: int | None = None

    def groups(self, ctx, case):
        from bench import run_natemu as logic       # tools/bench/run_natemu.py
        p = case.params
        names = [b['name'] for b in logic.bench.load()['benchmarks'] if not p.bench or b['name'] in p.bench.split(',')]
        return [Group(case.name, checks=tuple(names))]

    def run(self, ctx, case, group):
        from bench import run_natemu as logic
        from testkit.driver import build
        p = case.params
        ctx.need('natemu')
        a = types.SimpleNamespace(fexc=ctx.need('fexc'), out=ctx.out, reps=p.reps, scale=p.scale, bench=p.bench or None,
                                  max_block=None if p.max_block is None else str(p.max_block))
        for r in logic.measure(a, *build('natemu')):
            ctx.check(Check(r['name']) if r['steady'] else Check(r['name'], 'fail', [f'not steady: {r["stats"]}']))


class MicroQemu(Driver):
    """tools/bench/run_qemu.py: QEMU TCG's ns per guest instruction, a check per benchmark (its runs' registers equal the model's;
    one that differs stops the script, so the others are then reported missing)."""
    @dataclasses.dataclass
    class Params:
        reps: int = 7
        scale: float = 1.0
        bench: str = ''                 # names, comma-separated; '': all
        mults: str = '1,2,4'
        linux_user: bool = True         # the reference under the pinned container's QEMU user mode
        system: bool = True

    def groups(self, ctx, case):
        from bench import run_qemu as logic         # tools/bench/run_qemu.py
        p = case.params
        names = [b['name'] for b in logic.bb.load()['benchmarks'] if not p.bench or b['name'] in p.bench.split(',')]
        return [Group(case.name, checks=tuple(names))]

    def run(self, ctx, case, group):
        from bench import run_qemu as logic
        p = case.params
        a = types.SimpleNamespace(out=ctx.out, reps=p.reps, scale=p.scale, bench=p.bench or None, mults=p.mults,
                                  no_linux_user=not p.linux_user, no_system=not p.system)
        result = logic.measure(a)
        engines = [result[e] for e, on in (('system', p.system), ('linux_user', p.linux_user)) if on]
        for name in group.checks:
            if not engines or not all(name in e for e in engines): continue     # not measured: a missing check
            count = result['insn_count_check'].get(name)
            ctx.check(Check(name, note='' if not count or count['ok'] else f'WARNING insn-count mismatch: {count}'))
