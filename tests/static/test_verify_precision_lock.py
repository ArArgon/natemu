"""verify_precision.py fails a program fexc does not compile, or compiles only in part, unless NO_CODE lists it."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import tempfile
import types
import unittest
from unittest import mock

sys.path.insert(0, str(testenv.ROOT / 'tools' / 'fexc'))
import verify_precision as v  # noqa: E402
from fexc_precision import FexcPrecision  # noqa: E402
from testkit.driver import Case  # noqa: E402


class Lock(unittest.TestCase):
    def run_corpus(self, label, answers, listed=()):
        """`answers`: {name: bytes translated of 2, or None for no code}; returns (failed checks, what they say)."""
        progs = [{'name': n, 'code': '9090', 'rip': '0x1000'} for n in answers]

        def compile_(fexc, hexs, rip, extra=()):
            n = answers[next(names)]
            if n is None: return {'status': 'no_code', 'guest': {'end': {'reason': 'system_instruction'}}}
            return {'status': 'ok', 'sites': [], 'guest': {'instructions_translated': n, 'bytes_translated': n, 'end': {'reason': 'x'}}}
        names, checks = iter(answers), []
        driver, case = FexcPrecision(), Case('bits32', '', FexcPrecision.Params(bits32=True), None)
        with tempfile.TemporaryDirectory() as t, mock.patch.object(v, 'compile_', compile_), mock.patch.object(v, 'verify', lambda *a: ([], {})), \
                mock.patch.object(v, 'corpora32', lambda: [(label, progs)]), mock.patch.dict(v.NO_CODE, {'programs32': set(listed)}), \
                mock.patch.object(v, 'FEXC', ''), mock.patch.object(v, 'BITS', []):
            ctx = types.SimpleNamespace(need=lambda name: name, out=pathlib.Path(t), check=checks.append)
            for g in driver.groups(ctx, case): driver.run(ctx, case, g)
        bad = [c for c in checks if c.outcome == 'fail']
        return len(bad), '\n'.join(f'{c.name}: {"; ".join(c.diffs)}' for c in bad)

    def test_whole_programs_and_listed_refusals_pass(self):
        self.assertEqual(self.run_corpus('programs32', {'a': 2, 'b': None}, listed=['b'])[0], 0)

    def test_each_loss_fails_by_name(self):
        for answers, listed, what in (({'a': None, 'b': 2}, [], 'a: not compiled'), ({'a': 1}, [], 'a: cut short'),
                                      ({'a': 2}, ['a'], 'a: listed in NO_CODE but compiles'), ({'a': 2}, ['gone'], 'gone: listed')):
            bad, out = self.run_corpus('programs32', answers, listed)
            self.assertEqual(bad, 1, what)
            self.assertIn(what, out)

    def test_a_corpus_file_locks_nothing(self):
        self.assertEqual(self.run_corpus('mine.json', {'a': None, 'b': 1})[0], 0)


if __name__ == '__main__':
    unittest.main()
