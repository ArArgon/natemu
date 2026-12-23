"""Bit-test footprint, INSERTPS loads and memory carry rotates: one check per form, privilege level and block size. The forms
and their expected results are run_cpu_forms.py's."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)

import run_cpu_forms as logic
from testkit.driver import Check, Driver, Group, Run


class CpuForms(Driver):
    def groups(self, ctx, case):
        for c in logic.cases():
            for name, text, block, data in logic.executions(c):
                yield Group(name, runs=(Run(name, text, (block,) if block else (), {'debug.run.watchdog': 5}, deadline=30),), data=data)

    def judge(self, ctx, case, group, results):
        r = results[group.name]
        errors = logic.judge(r.report if r.status == 0 else None, *group.data)
        yield Check(group.name, 'fail' if errors else 'match', errors)
