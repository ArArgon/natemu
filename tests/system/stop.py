"""Stops by the private tail: the K1 programs under the resident's stop tests, and programs of its own at chosen stops. The modes, their
programs and the judges are run_stop.py's, whose docstring explains them."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import types
from dataclasses import dataclass, field

import run_stop as logic
from testkit.driver import Check, Driver, Group, build

DIRECT = {      # mode -> what runs it, the checks it reports
    'r3-probe': (logic.run_r3_probe, ('r3-probe',)),
    'd6-shadow': (logic.run_d6_shadow, ('pic-and', 'pic-str', 'pic-body', 'pic-and-tail-irq', 'first-test-fires', 'step-sti-pending', 'tail-x87-guess')),
    'd5-guard': (logic.run_d5_guard, ('guard-rf', 'step-dispatch-merge', 'dispatch-merge', 'self-link-rf', 'spurious-resume'))}


class Stop(Driver):
    @dataclass
    class Params:
        modes: list                                             # of DIRECT, or stop tests of the K1 programs (run_stop.LEAST)
        cpus: list = field(default_factory=lambda: [2, 4])      # the K1 programs' vCPU counts
        programs: str = logic.PROGRAMS                          # the K1 programs

    def groups(self, ctx, case):
        for mode in case.params.modes:
            if mode not in DIRECT and mode not in logic.LEAST: raise ValueError(f'no mode {mode}')
            yield Group(mode, DIRECT[mode][1] if mode in DIRECT else ())

    def run(self, ctx, case, group):
        if group.name in DIRECT: return DIRECT[group.name][0](ctx)
        p = case.params
        a = types.SimpleNamespace(out=ctx.out, fexc=str(ctx.need('fexc')), launch=case.launch, cpus=p.cpus, programs=p.programs, build=build)
        bad = logic.run_k1_mode(a, group.name)
        ctx.check(Check(group.name, 'fail' if bad else 'match', bad))
