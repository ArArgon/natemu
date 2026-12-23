"""Speculation barriers of the resident's page walk, on the framework's build. The judge is check_resident_barriers.py's, whose
docstring explains it."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)

import check_resident_barriers as logic
from testkit.driver import Check, Driver, Group, build


class ResidentBarriers(Driver):
    def groups(self, ctx, case):
        yield Group('audit')

    def run(self, ctx, case, group):
        ctx.need('natemu')
        r = ctx.run('objdump', '-d', '-C', '--no-show-raw-insn', build('natemu')[1])
        r.check_returncode()
        lines, problems = logic.check(r.stdout)
        print('\n'.join(lines))
        ctx.check(Check(group.name, 'fail' if problems else 'match', problems))
