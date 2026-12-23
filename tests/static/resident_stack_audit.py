"""The resident's stack bounds and ERET path, on the framework's build. The judge is check_resident_stack.py's, whose docstring
explains it."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
from dataclasses import dataclass

import check_resident_stack as logic
from testkit.driver import Check, Driver, Group, build


class ResidentStack(Driver):
    @dataclass
    class Params:
        profile: bool = False       # the EL0 sampler's resident (`--features perf,profile`)

    def groups(self, ctx, case):
        yield Group('audit')

    def run(self, ctx, case, group):
        profile = case.params.profile
        if profile: runtime = ctx.need('profile-runtime')
        else:
            ctx.need('natemu')
            runtime = build('natemu')[1]
        r = ctx.run('objdump', '-d', '-C', '--no-show-raw-insn', runtime)
        r.check_returncode()
        lines, problems = logic.check(r.stdout, profile=profile)
        print('\n'.join(lines))
        ctx.check(Check(group.name, 'fail' if problems else 'match', problems))
