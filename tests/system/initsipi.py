"""INIT and start-up IPIs in natemu: one program and one check per scenario of tools/models/initsipi_model.py. The programs and the judge
are run_initsipi.py's, whose docstring explains them."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
from dataclasses import dataclass

import run_initsipi as logic
from testkit.driver import Check, Driver, Group, Run


class InitSipi(Driver):
    @dataclass
    class Params:
        regime: str = 'entry'   # or interpreter: what observes a start (run_initsipi.py's docstring)
        max_block: int = 0      # instructions per block; 0: no cap

    def groups(self, ctx, case):
        p = case.params
        if p.regime not in ('entry', 'interpreter'): raise ValueError(f'no regime {p.regime}')
        for name in logic.SCENARIOS:
            if p.regime == 'interpreter' and name in logic.FIRMWARE: continue
            text, vec, syms = logic.description(name, p.regime, ctx.out / case.name / name)
            options, sets = logic.options(p.regime, p.max_block)
            yield Group(name, runs=(Run(name, text, options, sets, deadline=300),), data=(vec, syms))

    def judge(self, ctx, case, group, results):
        r = results[group.name]
        problems = logic.judge(group.name, case.params.regime, *group.data, r.status, r.report, r.stderr[-2000:])
        yield Check(group.name, 'fail' if problems else 'match', problems)
