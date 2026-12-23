"""No instruction a guest program can execute stops the machine: one check per program. The programs and the judges are run_nostop.py's,
whose docstring explains them."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import json
import types
from dataclasses import dataclass

import run_nostop as logic
from testkit.driver import Check, Driver, Group

BLOCKS = ('cpl3-None', 'cpl3-1', 'cpl0-None', 'cpl0-1')         # the CPL and the block size
PARTS = {'maskmov': (*BLOCKS, 'ts-vex', 'ts-sse', 'em-sse', 'osxsave', 'inline-hot', 'inline-edges'),
         'splitlock': (*BLOCKS, 'faults-cpl3', 'faults-cpl0', 'cmpxchg16b-misaligned', 'smp-1', 'smp-2', 'smp-4', 'cost'),
         'refused': ('cpl3', 'cpl0'),
         'sweep': tuple(logic.SWEEP_WANT)}


class Nostop(Driver):
    @dataclass
    class Params:
        part: str               # of PARTS

    def groups(self, ctx, case):
        yield Group(case.params.part, tuple(f'{case.params.part}/{c}' for c in PARTS[case.params.part]))

    def run(self, ctx, case, group):
        report = {}
        getattr(logic, group.name)(types.SimpleNamespace(ctx=ctx, out=ctx.out), report)
        for r in report[group.name]['runs']:
            more = {k: v for k, v in r.items() if k not in ('case', 'ok', 'problems')}
            ctx.check(Check(f"{group.name}/{r['case']}", 'match' if r['ok'] else 'fail', r['problems'], json.dumps(more) if more else ''))
