#!/usr/bin/env python3
"""The mutation tables of run_pcid_mutations.py and run_fault_around_mutations.py: every pattern still applies to today's
sources, and a mutation counts as caught only by the check that is meant to catch it. No suite runs the mutations
themselves."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import unittest

import run_fault_around_mutations as F, run_pcid_mutations as M  # noqa: E402

ROOT = pathlib.Path(__file__).resolve().parents[2]


class Patterns(unittest.TestCase):
    def test_every_pattern_applies_exactly_once(self):
        for module in (M, F):
            for name, (edits, _) in module.MUTATIONS.items():
                texts = {}
                for path, old, new in edits:   # (in order, each on what the ones before it left, as run_one applies them)
                    text = texts.setdefault(path, (ROOT / path).read_text())
                    with self.subTest(script=module.__name__, mutation=name, path=path):
                        self.assertEqual(text.count(old), 1, 'the source changed: update this mutation')
                        self.assertNotEqual(old, new)
                    texts[path] = text.replace(old, new, 1)


class Verdicts(unittest.TestCase):
    def pcid(self, *entries, name='noflush-keeps'):
        return M.verdict(name, [{'name': 'x', 'problems': p + o, 'oracle': o} for p, o in entries])

    def test_pcid(self):
        self.assertEqual(self.pcid(([], ['cpu0: 1 of 9 checks failed'])), 'red')
        self.assertEqual(self.pcid(([], [])), 'GREEN')
        self.assertRegex(self.pcid(), '^broken: nothing ran')
        self.assertRegex(self.pcid((['driver exit timeout: killed after 300 s'], [])), '^broken: driver exit timeout')
        self.assertRegex(self.pcid(([], ['cpu0: wrong']), (['driver exit 1: no such file'], [])), '^broken')
        stop = ['cpu0 stopped resident no_progress at 0x1 (end 0x2)']
        self.assertRegex(self.pcid((stop, [])), '^not the oracle')
        self.assertEqual(self.pcid((stop, []), name='capacity-cross-no-progress'), 'red')
        self.assertRegex(self.pcid((['cpu0 stopped resident bad_link at 0x1'], []), name='capacity-cross-no-progress'), '^not the oracle')
        self.assertLessEqual(set(M.STOPS), set(M.MUTATIONS))

    def fill(self, failures, ran=('k1-fa-fill-ad@1-fa16',)):
        doc = {'report': [{'name': n} for n in ran], 'failures': failures}
        return F.verdict('fa-fill-ad', doc)

    def test_fault_around(self):
        self.assertEqual(self.fill(['k1-fa-fill-ad@1 (fault-around 16): r8 = 0x1, want 0x2']), 'red')
        self.assertEqual(self.fill([]), 'GREEN')
        self.assertEqual(self.fill(['counts k=50: cpu0 stopped']), 'GREEN')   # (not the named program's)
        self.assertRegex(self.fill(['k1-fa-fill-ad@1 (fault-around 16): driver exit 1: no such file']), '^broken: .*driver exit')
        self.assertRegex(self.fill([], ran=()), '^broken: no report')


if __name__ == '__main__':
    unittest.main()
