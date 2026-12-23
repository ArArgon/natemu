"""tools/bench/smp/run_smp.py's commands as drivers (suites bench-smp and mixed-far): the programs, runs and verdicts are run_smp.py's."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import json
import os
import types
from dataclasses import dataclass

_TOOLS = pathlib.Path(__file__).resolve().parents[2] / 'tools' / 'bench'
sys.path.insert(0, str(_TOOLS)); sys.path.insert(0, str(_TOOLS / 'smp'))
import run_smp  # noqa: E402

from testkit import driver as drivers  # noqa: E402
from testkit.driver import Check, Driver, Group  # noqa: E402


def _live():
    """These are timings and samples against a real QEMU, never the locked reference answers."""
    os.environ['NATEMU_ANSWERS'] = 'live'


class Selftest(Driver):
    def groups(self, ctx, case):
        yield Group('selftest')

    def run(self, ctx, case, group):
        _live()
        run_smp.cmd_selftest(types.SimpleNamespace(out=str(ctx.out)))        # its asserts raise
        ctx.check(Check('selftest'))


class Det(Driver):
    @dataclass
    class Params:
        reps: int = 5
        cpus: str = '2,3,4'
        programs: str = ''
        modes: str = 'multi,single'

    def groups(self, ctx, case):
        p = case.params
        for prog in run_smp.load('programs.json'):
            if p.programs and prog['name'].split('@')[0] not in p.programs.split(','): continue
            if str(prog['ncpu']) not in p.cpus.split(','): continue
            for mode in p.modes.split(','):
                yield Group(f"{prog['name']}/{mode}", data=(prog['name'].split('@')[0], str(prog['ncpu']), mode))

    def run(self, ctx, case, group):
        _live()
        name, ncpu, mode = group.data
        try: run_smp.cmd_det(types.SimpleNamespace(out=str(ctx.out), reps=case.params.reps, cpus=ncpu, programs=name, modes=mode))
        except SystemExit as e: print(e, flush=True)
        r = json.loads((ctx.out / 'det-results.json').read_text())[group.name]
        ok = r['pass'] == r['reps'] and r['distinct_dumps'] == 1
        ctx.check(Check(group.name, 'match' if ok else 'fail',
                        [] if ok else [f"model-match {r['pass']}/{r['reps']}, distinct dumps {r['distinct_dumps']}: {json.dumps(r['failures'])}"]))


class Litmus(Driver):
    @dataclass
    class Params:
        runs: int = 20
        k: int = 32768
        tests: str = ''
        single_runs: int = 3
        single_k: int = 4096

    def groups(self, ctx, case):
        import programs
        p = case.params
        modes = [m for m, runs in (('multi', p.runs), ('single', p.single_runs)) if runs]
        for t in programs.LITMUS_NAMES:
            if p.tests and t not in p.tests.split(','): continue
            yield Group(t, checks=tuple(f'{t}/{m}' for m in modes), data=t)

    def run(self, ctx, case, group):
        _live()
        p = case.params
        try:
            run_smp.cmd_litmus(types.SimpleNamespace(out=str(ctx.out), runs=p.runs, k=p.k, tests=group.data, single_runs=p.single_runs,
                                                     single_k=p.single_k))
        except SystemExit as e:
            if not (ctx.out / 'litmus-results.json').exists(): raise
            print(e, flush=True)
        res = json.loads((ctx.out / 'litmus-results.json').read_text())
        for name in group.checks:
            outside = res[name]['observed_outside_model']
            ctx.check(Check(name, 'fail' if outside else 'match', [f'outcomes outside the memory model: {outside}'] if outside else []))


class MixedCost(Driver):
    @dataclass
    class Params:
        emu: str = 'natemu'             # natemu | qemu
        build: str = 'natemu'           # natemu, or perf-runtime for a profile
        iterations: int = 1_000_000

    def groups(self, ctx, case):
        yield Group('mixed-cost')

    def run(self, ctx, case, group):
        _live()
        p = case.params
        natemu = [str(x) for x in (*drivers.build(p.build), ctx.need('fexc'))] if p.emu == 'natemu' else None
        run_smp.cmd_mixed_cost(types.SimpleNamespace(out=str(ctx.out), iterations=p.iterations, natemu=natemu))
        ctx.check(Check('mixed-cost'))
