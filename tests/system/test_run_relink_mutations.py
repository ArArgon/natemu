"""Unit self-checks for tests/system/run_relink_mutations.py classification logic; no VM needed."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import unittest

import run_relink_mutations as R  # noqa: E402


class ClassifyK1ResultTests(unittest.TestCase):
    def test_multi_program_mixed_audit_and_pass_is_partial_not_red(self):
        k1_data = {
            'failures': ['k1-place-global@1'],
            'report': [
                {
                    'name': 'k1-place-global@1',
                    'problems': ['driver exit 9: bad_link at 0x1000'],
                    'stats': [{'k1': {'store': [0]}}],
                },
                {
                    'name': 'k1-pf-global-remap@1',
                    'problems': [],
                    'stats': [{'k1': {'store': [0]}}],
                },
            ],
        }
        verdict = R.classify_k1_result(
            1,
            'natemu: resident stop 9 (bad_link)\n',
            '',
            k1_data,
            expected_programs=['place-global', 'pf-global-remap'],
        )
        self.assertTrue(verdict.startswith('partial:'), verdict)
        self.assertIn('pf-global-remap', verdict)

    def test_multi_program_mixed_audit_without_stats_is_still_partial(self):
        k1_data = {
            'failures': ['k1-place-global@1'],
            'report': [
                {
                    'name': 'k1-place-global@1',
                    'problems': ['bad_link'],
                    'stats': None,
                },
                {
                    'name': 'k1-pf-global-remap@1',
                    'problems': [],
                    'stats': [{'k1': {'store': [0]}}],
                },
            ],
        }
        verdict = R.classify_k1_result(
            1,
            'bad_link\n',
            '',
            k1_data,
            expected_programs=['place-global', 'pf-global-remap'],
        )
        self.assertTrue(verdict.startswith('partial:'), verdict)
        self.assertIn('pf-global-remap', verdict)

    def test_multi_program_both_failing_is_red(self):
        k1_data = {
            'failures': ['k1-place-global@1', 'k1-pf-global-remap@1'],
            'report': [
                {
                    'name': 'k1-place-global@1',
                    'problems': ['bad_link'],
                    'stats': None,
                },
                {
                    'name': 'k1-pf-global-remap@1',
                    'problems': ['wrong guest hash'],
                    'stats': [{'k1': {'store': [0]}}],
                },
            ],
        }
        verdict = R.classify_k1_result(
            1,
            'bad_link\n',
            '',
            k1_data,
            expected_programs=['place-global', 'pf-global-remap'],
        )
        self.assertEqual(verdict, 'red')

    def test_single_program_link_audit_abort_is_red(self):
        verdict = R.classify_k1_result(
            1,
            'D3 link audit failed: record 0 names a dead block\n',
            '',
            None,
            expected_programs=['pge-slot-ctx'],
        )
        self.assertEqual(verdict, 'red')

        k1_data = {
            'failures': ['k1-pge-slot-ctx@1'],
            'report': [
                {
                    'name': 'k1-pge-slot-ctx@1',
                    'problems': ['D3 link audit failed: record 0 names a dead block'],
                    'stats': None,
                }
            ],
        }
        verdict_with_report = R.classify_k1_result(
            1,
            'D3 link audit failed: record 0 names a dead block\n',
            '',
            k1_data,
            expected_programs=['pge-slot-ctx'],
        )
        self.assertEqual(verdict_with_report, 'red')

    def test_multi_program_missing_report_with_audit_diagnostic_is_not_red(self):
        verdict = R.classify_k1_result(
            1,
            'PASS pf-global-remap\nFAIL place-global bad_link\n',
            '',
            None,
            expected_programs=['place-global', 'pf-global-remap'],
        )
        self.assertNotEqual(verdict, 'red')
        self.assertNotEqual(verdict, 'GREEN')
        self.assertTrue(verdict.startswith('partial:'), verdict)

        single_verdict = R.classify_k1_result(
            1,
            'LINK_CHECK failed at 0x1000\n',
            '',
            None,
            expected_programs=['place-global'],
        )
        self.assertEqual(single_verdict, 'red')


if __name__ == '__main__':
    unittest.main()
