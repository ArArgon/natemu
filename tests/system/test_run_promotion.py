"""run_promotion's verdict on region-b1-irred-and-split, given natemu's report: the right end state alone is not enough, the
block_at oracle must have compared lookups and one of the host's doorbells must have stopped a REGION."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import pathlib, sys, types, unittest

sys.path[:0] = [str(pathlib.Path(__file__).resolve().parent)]
import run_promotion as R  # noqa: E402

GPR = {'r8': 20_010_001, 'r9': 10_000_000 * 8 + 5_001 * 5 + 5_000 * 3, 'r10': 200_000 * 3 * 6}


class Verdict(unittest.TestCase):
    def verdict(self, k1=None, kicks=None):
        def program(run):
            code = next(l.split()[2] for l in run.program.splitlines() if l.startswith(f'memory {R.P.SYS_CODE(0):#x} '))
            report = {'cpus': [{'stop': 'resident', 'reason': 'halted', 'rip': hex(R.P.SYS_CODE(0) + len(code) // 2),
                                 'gpr': [hex(GPR.get(r, 0)) for r in R.P.REGS], 'links_check': 'ok',
                                 'stats': {'region_compiles': 2, 'k1': {'block_at_oracle_checks': 9} if k1 is None else k1},
                                 'kicks': {'stops': 3, 'stops_exit': 1} if kicks is None else kicks}]}
            return types.SimpleNamespace(status=0, report=report, stderr='check_links ok')
        return R._run_region_b1_irred_and_split(types.SimpleNamespace(program=program))

    def test_right_report_passes(self):
        self.assertEqual(self.verdict(), [])

    def test_the_oracle_must_have_run(self):
        self.assertTrue(self.verdict(k1={}))                         # check_block_at off: both counters left out
        self.assertTrue(self.verdict(k1={'block_at_oracle_checks': 9, 'block_at_oracle_mismatches': 1}))

    def test_a_doorbell_must_have_stopped_a_region(self):
        for kicks in ({}, {'stops': 0, 'stops_exit': 0}, {'stops': 3, 'stops_exit': 0}):      # {}: `--kicks 0`
            self.assertTrue(self.verdict(kicks=kicks), kicks)


if __name__ == '__main__':
    unittest.main()
