"""The resident checks judge the framework's build of the resident (the case's `uses` names it), never one found in target/."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import pathlib
import sys
import tomllib
import types
import unittest
from unittest import mock

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import resident_barriers_audit  # noqa: E402
import resident_stack_audit  # noqa: E402


class Artifact(unittest.TestCase):
    def test_no_runtime_named_is_refused(self):
        """A check that is given no build judges nothing: none looks for one in target/."""
        for d in (resident_stack_audit.ResidentStack(), resident_barriers_audit.ResidentBarriers()):
            ctx = mock.Mock(need=mock.Mock(side_effect=KeyError('natemu is not in the case\'s `uses`')))
            with self.assertRaises(KeyError):
                d.run(ctx, types.SimpleNamespace(params=d.Params()), None)
            ctx.run.assert_not_called()

    def test_every_case_names_the_artifact(self):
        suites = tomllib.loads((HERE / 'family.toml').read_text())['suite']
        cases = [{**c, 'uses': s.get('uses', []) + c.get('uses', [])}
                 for s in suites if s.get('driver', '').startswith('resident_') for c in s['cases'].values()]
        self.assertEqual(len(cases), 3)
        for c in cases:
            self.assertTrue({'natemu', 'profile-runtime'} & set(c.get('uses', [])), c)


if __name__ == '__main__':
    unittest.main()
