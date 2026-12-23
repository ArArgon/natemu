"""run_io_windows.py as a driver: one VM and one check per vCPU count; fixture and judge are that script's."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
from dataclasses import dataclass

import run_io_windows as logic
from testkit.driver import Check, Driver, Group, Run
import window_program  # noqa: E402


class IoWindows(Driver):
    @dataclass
    class Params:
        preserve_code: bool = False     # also require unrelated compiled code to survive I/O writes

    def groups(self, ctx, case):
        for n in (1, 2, 4): yield Group(f'n{n}', data=n)

    def run(self, ctx, case, group):
        n = group.data
        work = ctx.out / 'fixture'; work.mkdir(); logic.fixture(n, work)
        r = ctx.program(Run(group.name, (work / 'program.txt').read_text(),
                            ['--code-shape', '--io-windows', hex(window_program.BASE), '--io-window-code', hex(window_program.FUNCTION)], deadline=120))
        errors = logic.judge_run(n, case.params.preserve_code, r.status, r.status == 'timeout', r.stderr, r.stdout)
        ctx.check(Check(group.name, 'fail' if errors else 'match', errors))
