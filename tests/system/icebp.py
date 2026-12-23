"""MOV SS, watchpoints and ICEBP: one check per #DB stack, variant and block size. The programs and what each must show are
run_icebp.py's, whose docstring explains them."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)

import run_icebp as logic
from testkit.driver import Check, Driver, Group, Run


class Icebp(Driver):
    def groups(self, ctx, case):
        for ist in (0, 1):
            for variant in ('icebp', 'movss-icebp', 'watch-icebp', 'watch-nop', 'watch-int3'):
                for block in (None, 1):
                    name = f'{variant}-ist{ist}-block{block}'
                    text, labels = logic.program(ist, variant)
                    yield Group(name, runs=(Run(name, text, (block,) if block else (), {'debug.run.watchdog': 5}, deadline=30),),
                                data=(ist, variant, labels))

    def judge(self, ctx, case, group, results):
        r = results[group.name]
        errors = logic.judge(r.report if r.status == 0 else None, *group.data)
        yield Check(group.name, 'fail' if errors else 'match', errors)
