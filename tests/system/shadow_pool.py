"""The shadow-table pool's full reset: one check per program, block size and pool size. The programs and what each must show
are run_shadow_pool.py's, whose docstring explains them."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)

import run_shadow_pool as logic
from testkit.driver import Check, Driver, Group, Run


class ShadowPool(Driver):
    def groups(self, ctx, case):
        for name, text, options, sets, data in logic.cases():
            yield Group(name, runs=(Run(name, text, options, sets, deadline=600),), data=data)

    def judge(self, ctx, case, group, results):
        r = results[group.name]
        if r.status != 0:
            c = {'stop': 'driver', 'reason': r.stderr.strip().splitlines()[-1] if r.stderr.strip() else f'exit {r.status}'}
        else:
            c = r.report['cpus'][0] if 'cpus' in r.report else r.report
        problems = logic.judge(c, *group.data)
        yield Check(group.name, 'fail' if problems else 'match', problems)
