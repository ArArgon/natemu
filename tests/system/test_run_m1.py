"""run_m1's `only`: a prefix that selects no check fails the run (no VM starts: natemu's runs are replaced)."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import pathlib, sys, tempfile, tomllib, types, unittest
from unittest import mock

HERE = pathlib.Path(__file__).resolve().parent
sys.path[:0] = [str(HERE)]
import run_m1 as R  # noqa: E402
from testkit import driver as drivers  # noqa: E402
from testkit.launchfile import LaunchFile  # noqa: E402


class Only(unittest.TestCase):
    def run_only(self, only):
        """{check: outcome} of a run whose every selected program stops `driver`: only the `inside-*` checks (which want that
        stop) can pass."""
        report = {'stop': 'driver', 'reason': 'is guest RAM'}
        rows = {}
        with tempfile.TemporaryDirectory() as d:
            case = drivers.Case('m1', '', R.M1.Params(only=only), LaunchFile({}))
            ctx = types.SimpleNamespace(out=pathlib.Path(d), launch_file=case.launch.save(pathlib.Path(d) / 'launch.toml'), need=lambda name: 'x',
                                        check=lambda c: rows.__setitem__(c.name, c.outcome))
            with mock.patch.object(R, 'build', lambda name: ('x', 'x')), \
                    mock.patch.object(R.program_harness, 'run_program', lambda *a, **k: types.SimpleNamespace(returncode=0, report=report, stderr='')):
                for g in R.M1().groups(ctx, case): R.M1().run(ctx, case, g)
        return rows

    def test_a_name_that_selects_nothing_fails(self):
        self.assertEqual(self.run_only(['inside-']), {f'inside-{r:#x}': 'match' for r in (4 << 20, 2 << 30, 3 << 30)})
        self.assertEqual(self.run_only(['nosuch']), {'--only nosuch': 'fail'})
        rows = self.run_only(['inside-', 'nosuch'])
        self.assertEqual([n for n, o in rows.items() if o == 'fail'], ['--only nosuch'])

    def test_the_family_selects_cases_that_exist(self):
        suite = next(s for s in tomllib.loads((HERE / 'family.toml').read_text())['suite'] if s['name'] == 'm1')
        rows = self.run_only(suite['cases']['m1-ram-ipa-off']['params']['only'])
        self.assertFalse([n for n in rows if n.startswith('--only')], rows)


if __name__ == '__main__':
    unittest.main()
