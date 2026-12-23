"""Unit tests for tests/smp/run_vector_split_smp.py's judge: no VM, reports made here."""
import pathlib
import sys
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib'))
import testenv  # noqa: E402,F401

import run_vector_split_smp as V  # noqa: E402


def report(first=5000, second=5000, torn=0):
    cpus = []
    for i in range(3):
        gpr, loops = ['0x0'] * 16, V.LOOPS * (2 if i < 2 else 1)
        gpr[13] = hex(loops)
        if i == 2: gpr[12], gpr[14], gpr[15] = hex(torn), hex(first), hex(second)
        cpus.append({'stop': 'reached', 'gpr': gpr, 'stats': {'splits': loops}, 'memory': [{'addr': hex(V.DATA), 'data': '00' * 0x4000}]})
    return {'cpus': cpus}


class CheckTest(unittest.TestCase):
    def test_overlapping_run_passes(self): self.assertEqual(V.check(report()), [])

    def test_run_without_overlap_fails(self):
        """Every other check holds, but one writer had finished before the reader began (0 changes, or 1 half way)."""
        for kw, cpu in (({'first': 0}, 0), ({'second': 1}, 1)):
            errors = V.check(report(**kw))
            self.assertEqual(len(errors), 1)
            self.assertIn(f'cpu2 saw cpu{cpu} change', errors[0])

    def test_torn_value_fails(self): self.assertEqual(V.check(report(torn=1)), ['cpu2 saw partial locked value'])

    def test_program_assembles(self): self.assertEqual(V.program().count('body '), 3)


if __name__ == '__main__':
    unittest.main()
