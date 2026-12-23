"""No forward branch inside a guest instruction's native code skips a recorded access site. The scan is
tools/fexc/scan_skips.py's, whose docstring explains it."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)

sys.path.insert(0, str(testenv.ROOT / 'tools' / 'fexc'))
import scan_skips
from testkit.driver import Check, Driver, Group
import memory_forms  # noqa: E402


class FexcSkips(Driver):
    def groups(self, ctx, case):
        yield Group('sites')

    def run(self, ctx, case, group):
        scan_skips.FEXC = str(ctx.need('fexc'))
        cut, bad, fixtures = scan_skips.scan()
        n = len(memory_forms.matrix())
        print(f'{n} single-instruction forms ({len(cut)} cut by the profile) and {fixtures} fixture programs scanned; {len(bad)} with a skippable or missing site')
        ctx.check(Check(group.name, 'fail' if bad else 'match', [f'{k} {v}' for k, v in bad.items()]))
