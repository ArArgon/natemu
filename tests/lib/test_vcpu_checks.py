"""Unit tests for tests/lib/vcpu_checks.py: no VM, reports made here."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import unittest

import vcpu_checks


class PerVcpuChecksTest(unittest.TestCase):
    def _output(self, **stats):
        base = {
            'flushes': 1,
            'invalidations': 0,
            'steps': 0,
            'requests': 2,
            'distinct': 2,
            'distinct_mappings': 2,
            'ordinary_requests': 2,
            'host_requests': 2,
            'k1': {'global_flushes': 0, 'reuse': {'checks': 0}},
        }
        base.update(stats)
        return {'tso': True, 'frame_intact': True, 'stats': base}

    def test_accepts_recheck_without_global_flush(self):
        out = self._output(
            distinct_mappings=2,
            ordinary_requests=2,
            host_requests=5,
            requests=2,
            k1={'global_flushes': 0, 'reuse': {'checks': 3}},
        )
        self.assertEqual(vcpu_checks.per_vcpu_checks(out), [])

    def test_rejects_duplicate_ordinary_request_masked_by_recheck(self):
        out = self._output(
            distinct_mappings=1,
            ordinary_requests=2,
            host_requests=3,
            requests=1,
            k1={'global_flushes': 1, 'reuse': {'checks': 1}},
        )
        problems = vcpu_checks.per_vcpu_checks(out)
        self.assertTrue(problems)
        self.assertIn('ordinary host requests 2 != 1', problems[0])

    def test_rejects_total_requests_exceeding_ordinary_plus_checks(self):
        out = self._output(
            distinct_mappings=2,
            ordinary_requests=2,
            host_requests=5,
            requests=2,
            k1={'global_flushes': 0, 'reuse': {'checks': 2}},
        )
        problems = vcpu_checks.per_vcpu_checks(out)
        self.assertTrue(problems)
        self.assertIn('total host requests 5 outside [2, 4]', problems[0])

    def test_accepts_legacy_report_without_ordinary_requests_after_global_flush(self):
        out = self._output(
            distinct_mappings=2,
            requests=2,
            host_requests=3,
            k1={'global_flushes': 1, 'reuse': {'checks': 1}},
        )
        out['stats'].pop('ordinary_requests')
        self.assertEqual(vcpu_checks.per_vcpu_checks(out), [])

    def test_rejects_legacy_report_without_ordinary_requests_exceeding_checks(self):
        out = self._output(
            distinct_mappings=2,
            requests=2,
            host_requests=4,
            k1={'global_flushes': 1, 'reuse': {'checks': 1}},
        )
        out['stats'].pop('ordinary_requests')
        self.assertTrue(vcpu_checks.per_vcpu_checks(out))

    def test_accepts_post_turnover_region_recompile(self):
        out = self._output(
            distinct_mappings=1,
            ordinary_requests=2,
            host_requests=2,
            requests=2,
            region_compiles=1,
        )
        self.assertEqual(vcpu_checks.per_vcpu_checks(out), [])

    def test_rejects_ordinary_requests_exceeding_mappings_plus_region_recompiles(self):
        out = self._output(
            distinct_mappings=1,
            ordinary_requests=3,
            host_requests=3,
            requests=3,
            region_compiles=1,
        )
        self.assertTrue(vcpu_checks.per_vcpu_checks(out))


if __name__ == '__main__': unittest.main()
