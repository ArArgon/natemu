"""run_unittest.py: a skipped test is never a pass."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import io
import json
import tempfile
import unittest
from unittest import mock

import run_unittest


# the judged classes: written to a module of their own, so that no test runner collects the failing ones from this file
SAMPLES = '''import unittest
from run_unittest import NOT_HERE


class Passes(unittest.TestCase):
    def test_passes(self): pass


class NotHere(unittest.TestCase):
    def test_passes(self): pass

    @unittest.skip(NOT_HERE + 'no such feature')
    def test_needs_it(self): pass


class MissingInput(unittest.TestCase):
    @unittest.skip('set $X')
    def test_needs_x(self): pass


class NoTests(unittest.TestCase):
    pass


class Subtests(unittest.TestCase):
    def test_one_bad_part(self):
        for k in (0, 1):
            with self.subTest(k=k): self.assertEqual(k, 0)
'''


class Judge(unittest.TestCase):
    def judge(self, cls):
        with tempfile.TemporaryDirectory() as t, mock.patch('sys.stderr', io.StringIO()), mock.patch.object(sys, 'path', [t, *sys.path]):
            (pathlib.Path(t) / 'unittest_samples.py').write_text(SAMPLES)
            sys.modules.pop('unittest_samples', None)
            rc = run_unittest.run([f'unittest_samples.{cls}'], pathlib.Path(t))
            rows = json.loads((pathlib.Path(t) / 'results.json').read_text())['results']
        return rc, {r['name']: r['outcome'] for r in rows}

    def test_outcomes(self):
        self.assertEqual(self.judge('Passes'), (0, {'Passes.test_passes': 'match'}))
        rc, rows = self.judge('NotHere')
        self.assertEqual((rc, rows), (0, {'NotHere.test_passes': 'match', 'NotHere.test_needs_it': 'not-runnable'}))
        self.assertEqual(self.judge('MissingInput'), (1, {'MissingInput.test_needs_x': 'fail'}))
        self.assertEqual(self.judge('NoTests'), (1, {'result': 'fail'}))
        self.assertEqual(self.judge('Subtests'), (1, {'Subtests.test_one_bad_part': 'fail'}))


if __name__ == '__main__':
    unittest.main()
