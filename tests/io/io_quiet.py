"""run_io_quiet.py as a driver: one VM; its fixture and judge are that script's."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import run_io_quiet as logic
from testkit.driver import Check, Driver, Group, Run
import quiet_window_program  # noqa: E402


class IoQuiet(Driver):
    def groups(self, ctx, case):
        yield Group('result')

    def run(self, ctx, case, group):
        work = ctx.out / 'fixture'; work.mkdir(); config = quiet_window_program.fixture(work)
        r = ctx.program(Run(group.name, (work / 'program.txt').read_text(), ['--io-quiet', '--code-shape'],
                            sets={'machine.ram': hex(config['ram'])}, deadline=120))
        errors = logic.judge_run(config, r.status, r.status == 'timeout', r.stderr, r.stdout)
        ctx.check(Check(group.name, 'fail' if errors else 'match', errors))
