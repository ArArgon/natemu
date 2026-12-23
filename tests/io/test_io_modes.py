"""Checks that only some cases ask for (no VM): each must be asked for by a case, and must be able to fail."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import tomllib
import unittest

import window_program
import run_net_linux

SUITES = tomllib.loads((pathlib.Path(__file__).parent / 'family.toml').read_text())['suite']
CASES = {name: spec for suite in SUITES for name, spec in suite['cases'].items()}


class Modes(unittest.TestCase):
    def test_copy_windows_require_compiled_code_to_survive(self):
        self.assertTrue(CASES['io-windows']['params']['preserve_code'])
        kept = {'stats': {'k1': {'flushes': 1, 'global_flushes': 0}}}
        self.assertEqual(window_program.cache_preservation_errors([kept], ordinary_writes=True), [])
        for key, value in (('flushes', 2), ('global_flushes', 1)):
            lost = {'stats': {'k1': dict(kept['stats']['k1'], **{key: value})}}
            self.assertTrue(window_program.cache_preservation_errors([lost], ordinary_writes=True), key)

    def test_one_case_reaches_the_internet_and_judges_it(self):
        params = CASES['net-linux-internet']['params']
        self.assertFalse(params.get('offline'))
        self.assertIn('basic', params['cases'])
        judged = lambda text, internet: run_net_linux.judge('basic', text, '', 0, 1.0, 'ab' * 32, internet)
        for marker, reason in (('NET-DNS-OK', 'DNS'), ('NET-HTTPS-OK', 'HTTPS')):
            self.assertIn(reason, judged('', True))
            self.assertNotIn(reason, judged(marker + '\n', True))
            self.assertNotIn(reason, judged('', False))


if __name__ == '__main__': unittest.main()
