"""The judge of run_asm.py --selftest (case `asm-selftest`): every synthetic test must come out as SELFTEST says."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import json
import pathlib
import sys
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path[:0] = [str(ROOT), str(ROOT / 'tools' / 'fexc' / 'upstream_tests')]
import run_asm  # noqa: E402


class Selftest(unittest.TestCase):
    def judge(self, results):
        with tempfile.TemporaryDirectory() as t:
            rc = run_asm.judge_selftest(results, pathlib.Path(t))
            rows = json.loads((pathlib.Path(t) / 'results.json').read_text())['results']
        return rc, [r['name'] for r in rows if r['outcome'] == 'fail']

    def expected(self):
        return [{'test': n, 'outcome': o, 'reason': why} for n, (_, o, why) in run_asm.SELFTEST.items()]

    def test_the_expected_outcomes_pass(self):
        self.assertEqual(self.judge(self.expected()), (0, []))

    def test_a_hole_that_passes_fails(self):
        results = self.expected()
        next(r for r in results if r['test'] == 'hole_mm_far.asm').update(outcome='precision deviation', reason='80-bit')
        self.assertEqual(self.judge(results), (1, ['hole_mm_far.asm']))

    def test_a_test_that_did_not_run_fails(self):
        self.assertEqual(self.judge(self.expected()[1:]), (1, [next(iter(run_asm.SELFTEST))]))


if __name__ == '__main__':
    unittest.main()
