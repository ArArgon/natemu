#!/usr/bin/env python3
"""run_pic.py's forge modes: wrong values are expected of a forged run, a halt of the resident or a run that died is not."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import contextlib, io, re, tempfile, types, unittest
from unittest import mock

import run_pic as M  # noqa: E402

ROOT = pathlib.Path(__file__).resolve().parents[2]
WRONG = 'k1-pic-two@1: cpu0 r8 = 0x1, allowed [0x2]'


def pic_mode(mode, *failures):
    """Whether run_pic.py fails, and its problems, for `mode` when the K1 programs left `failures` and every counter it wants."""
    rows = [{'name': 'k1-pic-two@1', 'max_block': None, 'problems': [f.split(': ', 1)[1] for f in failures if f.startswith('k1-')],
             'stats': [{'k1': {'pic': [0 if i == M.UNPROVED else 1 for i in range(33)], 'tail': [1, 1]}}]}]
    with tempfile.TemporaryDirectory() as d, contextlib.redirect_stdout(io.StringIO()):
        d = pathlib.Path(d)
        (d / 'launch.toml').write_text('')
        a = types.SimpleNamespace(fexc='x', out=d, launch=d / 'launch.toml', cpus=[1, 2], programs=None, build=lambda _: ('x', 'x'))
        with mock.patch.object(M.run_k1, 'whole', lambda _: {'report': rows, 'failures': list(failures)}), mock.patch.object(M, 'USER', {}):
            bad = M.run_mode(a, mode)
    return int(bool(bad)), bad


class Forge(unittest.TestCase):
    def test_wrong_values_are_expected(self):
        self.assertEqual(pic_mode('forge', WRONG), (0, []))
        self.assertEqual(pic_mode('and', WRONG)[0], 1)      # (not in the other modes)

    def test_a_run_that_died_is_not(self):
        for f in ('k1-pic-two@1: driver exit -6: ', 'k1-pic-two@1: driver exit timeout: killed after 300 s',
                  'k1-pic-two@1: K=16: driver exit 1: vCPU parked unasked', 'counts k=50: driver exit timeout: killed after 300 s'):
            for mode in ('forge', 'forge-noncanonical', 'forge-half'):
                self.assertEqual(pic_mode(mode, WRONG, f), (1, [f]))

    def test_a_halt_is_not(self):
        for halt in M.HALTS:
            f = f'k1-pic-two@1: cpu0 stopped resident {halt} at 0x1'
            self.assertEqual(pic_mode('forge', f), (1, [f]))
        again = 'k1-pic-again@1: cpu0 r8 = 0x1, allowed [0x2]'
        self.assertEqual(pic_mode('forge', again), (1, [again]))

    def test_no_run_is_not(self):
        self.assertTrue(M.forge_problems({'report': [], 'failures': []}))

    def test_the_halts_are_natemus_words(self):
        names = set(re.findall(r'=> "(\w+)",', (ROOT / 'crates/abi/src/execution.rs').read_text()))
        self.assertLessEqual(set(M.HALTS) - {'status=4'}, names)
        self.assertIn('pub const PANIC: u64 = 4;', (ROOT / 'crates/abi/src/lib.rs').read_text())
        self.assertIn('{} status={status} detail={detail}', (ROOT / 'crates/driver/src/drivers/program.rs').read_text())


if __name__ == '__main__':
    unittest.main()
