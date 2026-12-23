"""I5b: one check per program, both block sizes in it (`images`: the final state; `faults`: the fault or the effect). The
programs, their expected states and the judges are run_i5b.py's, whose docstring explains them."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import types
from dataclasses import dataclass

import run_i5b as logic
from testkit import program_harness
from testkit.driver import Check, Driver, Group, Run


class I5b(Driver):
    @dataclass
    class Params:
        part: str                               # images or faults

    def groups(self, ctx, case):
        if case.params.part == 'images': yield from (Group(p['name']) for p, _ in logic.image_cases())
        else: yield from (Group(c['name'], data=c) for c in logic.fault_cases())        # (a worker need not make the list again)

    def run(self, ctx, case, group):
        def natemu(text, work, limit):
            options = (*program_harness.frame_alias_args(), *program_harness.CODE_SHAPE, *([limit] if limit else []))
            r = ctx.program(Run(work.name, text, options))
            return r.status, r.report, r.stderr[-2000:]

        a = types.SimpleNamespace(only=group.name, cases=[group.data], out=ctx.out, natemu=natemu)
        results = []
        if case.params.part == 'images': logic.run_images(a, None, None, None, results)
        else: logic.run_faults(a, None, None, results)
        for r in results:
            kind = r.get('outcome') or ('ok' if r.get('ok', True) else 'fail')
            if kind == 'deviated':          # a documented deviation: excluded, its class named
                ctx.check(Check(r['name'], 'excluded', [f"deviated as documented: {r.get('tag')}"]))
            else:
                ctx.check(Check(r['name'], 'fail' if kind == 'fail' else 'match', r['problems']))
