"""fexc's access sites against the fixture programs and the emitted code: one check per program. The check is
tools/fexc/check_sites.py's, whose docstring explains it."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
from dataclasses import dataclass

sys.path.insert(0, str(testenv.ROOT / 'tools' / 'fexc'))
import check_sites
from testkit.driver import Check, Driver, Group
import access_sites  # noqa: E402


class FexcSites(Driver):
    @dataclass
    class Params:
        known_ok: bool = False      # eliminated compare loads are reported, not failed
        slice1: bool = False        # compile with `--profile slice1`

    def groups(self, ctx, case):
        for p in access_sites.fixture_programs():
            yield Group(p['name'], data=p)

    def run(self, ctx, case, group):
        access_sites.FEXC = str(ctx.need('fexc'))
        check_sites.KNOWN_OK = case.params.known_ok
        access_sites.PROFILE = ['--profile', 'slice1'] if case.params.slice1 else []
        p = group.data
        problems, n = access_sites.check_program(p, ctx.out)
        for kind, msg in problems:
            print(f"{kind:10} {p['name']}: {msg}")
        bad = any(k == 'ERROR' or (k == 'ELIMINATED' and not check_sites.KNOWN_OK) for k, _ in problems)
        diffs = [f'{kind}: {msg}' for kind, msg in problems]
        ctx.check(Check(group.name, 'fail' if bad else 'match', diffs if bad else (), '' if bad else '; '.join(diffs)))
