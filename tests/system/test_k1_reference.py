"""tests/system/run_k1_reference.py, the seed-only case that gives K1's static expectations QEMU's answers: one case per
program in family.toml, the selection of programs, the refusal outside seeding, and the comparison with the expectation."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import copy, json, os, pathlib, sys, tempfile, tomllib, unittest
from unittest import mock

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path[:0] = [str(ROOT / 'tools'), str(ROOT / 'tools' / 'reference'), str(ROOT / 'tools' / 'bench' / 'smp')]
import answers, smp  # noqa: E402
import k1_expected as E, run_k1_reference as R  # noqa: E402
from testkit.driver import Group  # noqa: E402

SUITES = tomllib.loads((ROOT / 'tests' / 'system' / 'family.toml').read_text())['suite']
CASES = next(s for s in SUITES if s['name'] == 'k1-reference')['cases']


class K1Reference(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        with tempfile.TemporaryDirectory() as d: cls.stub = smp.build_stub(pathlib.Path(d))

    def test_family_has_one_seed_only_case_per_program(self):
        got = {c[len('k1-qemu-reference-'):]: s for c, s in CASES.items() if c.startswith('k1-qemu-reference-')}
        self.assertEqual(sorted(got), sorted(E.names()))
        for name, spec in got.items():
            self.assertIs(spec.get('seed_only'), True, name)
            self.assertEqual(spec['params'], {'programs': [name]}, name)

    def test_selection(self):
        self.assertEqual(R.select(None), E.names())
        moved = ['l1-pair', 'l1-triple', 'l1-triple-d', 'l1-pair-invlpg', 'l1-pair-cr3', 'l1-pair-write', 'l1-global',
                 'miss-counts', 'miss-step', 'miss-dr7', 'miss-boundary']
        self.assertEqual(sorted(R.select(moved)), sorted(moved))
        self.assertEqual(R.select(['adv-smep', 'cr3-switch']), ['cr3-switch', 'adv-smep'])      # program order, not the argument's
        with self.assertRaises(SystemExit) as c: R.select(['l1-pair', 'no-such-program'])
        self.assertIn('no-such-program', str(c.exception))
        with self.assertRaises(SystemExit): R.select(['l1-triple-t0'])                          # measured, never judged by a state

    def test_refuses_to_run_outside_seeding(self):
        with mock.patch.object(smp, 'run_image', side_effect=AssertionError('QEMU started')), \
                mock.patch.dict(os.environ, {'NATEMU_ANSWERS': 'locked'}):
            with self.assertRaises(SystemExit) as c: R.K1Reference().run(None, None, Group('l1-pair@1', data=('l1-pair', 1)))
            self.assertIn('TESTKIT_SEED_ANSWERS=1', str(c.exception))

    def test_a_seeded_answer_is_recorded_and_compared_with_the_expectation(self):
        name, n = 'l1-pair', 2
        prog = R.program_of(name, n, 50)
        want = E.expected(name, n, 50, prog)
        wrong = copy.deepcopy(want); wrong['cpus'][1]['gpr'][smp.REGS.index('r9')] ^= 1
        with tempfile.TemporaryDirectory() as d:
            log = pathlib.Path(d, 'answers.jsonl')
            env = {'NATEMU_ANSWERS': 'seed', 'NATEMU_ANSWERS_LOG': str(log), 'NATEMU_QEMU_PIN': 'qemu-system 11.1.2 src'}
            for qemu, differs in ((want, False), (wrong, True)):
                log.unlink(missing_ok=True)
                ref = answers.Ref(qemu, 'key-of-' + str(differs), {})
                with mock.patch.dict(os.environ, env), mock.patch.object(smp, 'run_image', return_value=(1, '', b'dump', 0.0)), \
                        mock.patch.object(smp, 'parse_dump', return_value=ref):
                    problems = R.seed_one(name, n, 50, self.stub, pathlib.Path(d, 'w'))
                self.assertEqual(bool(problems), differs, problems)
                if differs: self.assertIn('cpu1 r9', problems[0])
                lines = [json.loads(x) for x in log.read_text().splitlines()]
                self.assertEqual({x['key'] for x in lines}, {ref.key})                         # QEMU's answer, not the expectation
                self.assertEqual({x['sha256'] for x in lines}, {answers.digest(answers.system_projection(qemu))})

    def test_a_qemu_failure_is_a_problem_not_a_pass(self):
        with mock.patch.object(smp, 'run_image', return_value=('timeout', 'x', b'', 1.0)), tempfile.TemporaryDirectory() as d:
            self.assertIn('no dump', R.seed_one('l1-pair', 1, 50, self.stub, pathlib.Path(d))[0])
        with mock.patch.object(smp, 'run_image', return_value=(1, '', b'short', 1.0)), \
                mock.patch.object(smp, 'parse_dump', side_effect=ValueError('dump is 5 bytes')), tempfile.TemporaryDirectory() as d:
            self.assertIn('dump is 5 bytes', R.seed_one('l1-pair', 1, 50, self.stub, pathlib.Path(d))[0])


if __name__ == '__main__': unittest.main()
