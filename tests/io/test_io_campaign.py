"""run_io_campaign's arguments of each step (no VM)."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import unittest
from pathlib import Path

import run_io_campaign as c

ROOT = Path('/root')


def plan(case, out='/o'):
    return c.plan(case, ROOT, Path('/o/launch.toml'), Path('/b/release/natemu'), Path(out))


class IoCampaign(unittest.TestCase):
    def test_serial_loaded_uses_factor_3_and_cpu_load(self):
        prepare, run, _, _ = plan('serial-loaded')
        self.assertEqual((prepare.factor, prepare.cpu_load, prepare.stress), (3, True, ROOT / c.STRESS / 'bin/stress-ng'))
        self.assertIsNotNone(prepare.stress_provenance)
        self.assertEqual(run.mode, 'unpaced')

    def test_serial_unpaced_and_paced_run_factor_1_without_load(self):
        for case, mode in (('serial-unpaced', 'unpaced'), ('serial-paced', 'paced')):
            prepare, run, src, clone = plan(case)
            self.assertEqual((prepare.factor, prepare.cpu_load, prepare.stress, clone), (1, False, None, None))
            self.assertEqual((prepare.matrix_inputs, run.mode), (ROOT / c.MATRIX, mode))

    def test_soak_prepares_on_a_writable_clone_inside_out(self):
        prepare, run, src, clone = plan('soak', '/o')
        self.assertEqual((src, clone, prepare.matrix_inputs), (ROOT / c.MATRIX, Path('/o/matrix-clone'), clone))
        self.assertIsNotNone(prepare.stress_provenance)
        self.assertEqual((run.backend, run.executable, run.build_manifest, run.launch),
                         ('natemu', Path('/b/release/natemu'), Path('/o/build-manifest.json'), Path('/o/launch.toml')))


if __name__ == '__main__': unittest.main()
