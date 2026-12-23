"""Unit tests for run_smp.py's litmus verdict: no QEMU, every run's outcomes are given here."""
import json
import pathlib
import sys
import tempfile
import types
import unittest
from unittest import mock

HERE = pathlib.Path(__file__).resolve().parent
sys.path[:0] = [str(HERE), str(HERE.parents[1])]
import programs  # noqa: E402
import run_smp  # noqa: E402
from models import ordering_model  # noqa: E402


class LitmusVerdictTest(unittest.TestCase):
    def litmus(self, tests, seen, allowed=None):
        """cmd_litmus over runs that show the outcomes `seen`; `allowed`: the model's set, when not the real one."""
        model = ordering_model.enumerate_outcomes
        given = (lambda test: types.SimpleNamespace(outcomes=allowed)) if allowed else model
        with tempfile.TemporaryDirectory() as d, mock.patch.multiple(
                run_smp, manifest=lambda out: None, build_stub=lambda out: b'', build_image=lambda prog, stub: b'',
                run_image=lambda *a, **k: (1, '', b'', 0.0), parse_dump=lambda prog, data: None), \
                mock.patch.object(programs, 'litmus_outcomes', lambda *a: seen), \
                mock.patch.object(ordering_model, 'enumerate_outcomes', given), mock.patch('builtins.print'):
            args = types.SimpleNamespace(out=d, tests=tests, runs=1, k=len(seen), single_runs=0, single_k=0)
            try: run_smp.cmd_litmus(args)
            finally: self.results = json.loads((pathlib.Path(d) / 'litmus-results.json').read_text())

    def test_allowed_outcomes_pass(self): self.litmus('sb', [(0, 0), (0, 1), (1, 0)])

    def test_outcome_outside_the_model_fails_after_the_results(self):
        with self.assertRaisesRegex(SystemExit, r"outside the memory model.*sb-mfence/multi.*'0,0': 1"):
            self.litmus('sb-mfence', [(0, 0), (0, 1)])
        self.assertEqual(self.results['sb-mfence/multi']['observed_outside_model'], {'0,0': 1})

    def test_one_outcome_removed_from_the_allowed_set_fails(self):
        with self.assertRaises(SystemExit): self.litmus('sb', [(0, 0), (0, 1)], allowed={(0, 1), (1, 0), (1, 1)})

    def test_no_test_selected_fails(self):
        with self.assertRaisesRegex(SystemExit, 'no litmus test ran'): self.litmus('sbx', [(0, 1)])


if __name__ == '__main__':
    unittest.main()
