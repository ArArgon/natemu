"""The block coverage judges' self-checks (no VM): every case's synthetic pass, and the mutations each judge must reject."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import contextlib
import io
import tomllib
import unittest

import run_io_coverage
import run_virtio_lifecycle


class JudgeControls(unittest.TestCase):
    def test_linux_coverage_judge(self):
        with contextlib.redirect_stdout(io.StringIO()): run_io_coverage.self_check()

    def test_lifecycle_judge(self):
        with contextlib.redirect_stdout(io.StringIO()): run_virtio_lifecycle.self_check()

    def test_every_lifecycle_case_is_in_a_suite_and_hook_cases_use_the_hooks_build(self):
        family = tomllib.loads((pathlib.Path(__file__).parent / 'family.toml').read_text())
        seen = []
        for suite in family['suite']:
            if suite.get('driver') != 'run_virtio_lifecycle:VirtioLifecycle': continue
            for spec in suite['cases'].values():
                cases = spec['params']['cases']
                seen += cases
                hooks = {c.startswith('publish-') for c in cases}
                self.assertEqual(hooks, {spec['params'].get('build') == 'hooks' and 'hooks' in spec.get('uses', [])})
        self.assertEqual(sorted(seen), sorted(run_virtio_lifecycle.CASES))

    def test_linux_coverage_controls_fail_only_for_their_own_reason(self):
        for case, errors in run_io_coverage.CONTROL_ERRORS.items():
            caught = lambda errors, phase='write': run_io_coverage.control_caught(case, [{'phase': phase, 'errors': list(errors)}])
            self.assertTrue(caught(errors))
            self.assertTrue(caught(errors[:1]))
            self.assertFalse(caught([]))
            self.assertFalse(caught(errors[1:]))
            self.assertFalse(caught(errors, 'verify'))
            for other in ('VM timed out', 'wrong/missing begin, case, phase or kernel', "stop None rc=-9, expected 'natemu: Power(1)' rc=0",
                          'guest did not finish', 'guest/kernel/filesystem error'):
                self.assertFalse(caught([other]))
                self.assertFalse(caught([*errors, other]))


if __name__ == '__main__': unittest.main()
