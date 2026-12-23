"""run_pic.py's driver (the modes are explained there)."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import types
from dataclasses import dataclass, field

from run_pic import MODES, run_mode
from testkit.driver import Check, Driver, Group, build


class Pic(Driver):
    @dataclass
    class Params:
        modes: str = MODES
        cpus: list = field(default_factory=lambda: [1, 2])
        programs: str = ''              # the K1 programs, comma-separated; all without

    def groups(self, ctx, case):
        for mode in case.params.modes.split(','):
            yield Group(mode)

    def run(self, ctx, case, group):
        p = case.params
        a = types.SimpleNamespace(fexc=str(ctx.need('fexc')), out=ctx.out, launch=ctx.launch_file, cpus=p.cpus,
                                  programs=p.programs.split(',') if p.programs else None, build=build)
        bad = run_mode(a, group.name)
        ctx.check(Check(group.name, 'fail' if bad else 'match', bad))
