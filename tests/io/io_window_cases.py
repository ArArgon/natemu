"""run_io_window_cases.py as a driver: one VM and one check per case; fixtures and judge are that script's."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import run_io_window_cases as logic
from testkit.driver import Check, Driver, Group, Run


class IoWindowCases(Driver):
    def groups(self, ctx, case):
        for name in logic.CASES: yield Group(name)

    def run(self, ctx, case, group):
        work = ctx.out / 'fixture'; work.mkdir(); config = logic.fixture(group.name, work)
        r = ctx.program(Run(group.name, (work / 'program.txt').read_text(),
                            ['--code-shape', '--io-windows', hex(config['base']), '--io-window-code', hex(config['function']), *config['extra']],
                            sets={'machine.ram': hex(config['ram'])}, deadline=120))
        errors = logic.judge_run(group.name, r.status, r.status == 'timeout', r.stderr, r.stdout)
        ctx.check(Check(group.name, 'fail' if errors else 'match', errors))
