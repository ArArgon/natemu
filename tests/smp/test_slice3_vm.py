"""Unit tests for tests/smp/run_slice3_vm.py's judges: no VM and no QEMU, reports made here."""
import json
import os
import pathlib
import sys
import tempfile
import types
import unittest
from unittest import mock

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib'))
import testenv  # noqa: E402

import run_slice3_vm as S  # noqa: E402


class FlowCorpusTest(unittest.TestCase):
    """The control-flow corpus is part of `corpora`: it cannot be left out, and its locked answers are compared."""
    PROGRAM = {'name': 'flow-x', 'flow': True, 'code': '90', 'rip': '0x100000', 'gpr': ['0x0'] * 16, 'rflags': '0x0',
               'memory': [{'addr': '0x200000', 'data': '00' * 4096}], 'insns': [{'op': 'nop'}], 'offsets': [0]}

    def setUp(self):
        d = tempfile.TemporaryDirectory(); self.addCleanup(d.cleanup)
        self.dir = pathlib.Path(d.name)

    def items(self):
        args = types.SimpleNamespace(out=self.dir / 'out', no_faults=True)
        with mock.patch.object(S, 'RAW_ROOT', self.dir), mock.patch.object(S, 'slice1_corpus', lambda a: ([], {})):
            return S.corpus_items(args)

    def test_missing_corpus_is_an_error(self):
        with self.assertRaises(FileNotFoundError): self.items()

    def test_locked_answer_is_compared(self):
        (self.dir / 's2d/corpus').mkdir(parents=True)
        (self.dir / 's2d/corpus/programs.json').write_text(json.dumps({'programs': [self.PROGRAM]}))
        end = {'stop': 'reached', 'reason': '', 'gpr': ['0x0'] * 16, 'rflags': '0x0', 'rip': '0x100001',
               'memory': self.PROGRAM['memory'], 'pages': [{'va': '0x100000', 'accessed': True, 'dirty': False}]}
        A = S.answers
        key, repro = A.user_key(S.ref.norm(self.PROGRAM), S.ref.qemu_args(S.ref.norm(self.PROGRAM)))
        good = A.digest(A.user_projection(end['gpr'], end['rflags'], end['rip'], end['memory'], 0x8d5))
        for name, sha, outcome in (('good', good, 'match'), ('altered', good[:-1] + ('0' if good[-1] != '0' else '1'), 'fail')):
            lock = self.dir / f'{name}.lock'
            A.write_lock({key: A.Entry(sha, aux={'mask': 0x8d5}, repro=repro)}, lock)
            with mock.patch.dict(os.environ, {'NATEMU_ANSWERS': 'locked', 'NATEMU_ANSWERS_LOCK': str(lock)}):
                (item, _, data), = self.items()
                self.assertEqual((item, S.evaluate_item(data, end)[0]), ('flow/flow-x', outcome))


class LitmusControlTest(unittest.TestCase):
    """The controls fail unless every cell shows a forbidden outcome; the normal run fails if one does."""
    K = 4

    def run_litmus(self, control, outcome):
        """cmd_litmus with every iteration of every cell ending in `outcome(family, n)`; (failing checks, {check: outcome})."""
        def groups(a, groups, judge):
            family, n = self.cells[-1]
            want = outcome(family, n)
            with mock.patch.object(S.programs, 'litmus_outcomes', lambda *x: [want] * self.K):
                cpus = [{'stop': 'reached', 'reason': '', 'rip': '0x0', 'memory': []} for _ in range(n)]
                return judge(0, 0, {'cpus': cpus}, '')
        real, self.cells = S.programs.family_program, []
        def program(test, *x, **k):
            self.cells.append((test.name.split('@')[0], len(test.programs)))
            return real(test, *x, **k)
        with mock.patch.object(S, 'run_groups', groups), \
                mock.patch.object(S.programs, 'family_program', program), mock.patch.object(S.vcpu_checks, 'per_vcpu_checks', lambda c: []), \
                mock.patch.object(S.natemu_smp, 'body_end', lambda prog, rip: 0), mock.patch('builtins.print'):
            args = types.SimpleNamespace(control=control, families=None if control else ['sb-mfence'], variants=['aligned', 'unaligned'],
                                         cpus=[2, 3, 4], k=self.K, runs=1)
            args.data = S.litmus_cells(args)
            rows = {name: 'fail' if diffs else 'match' for name, diffs in S.cmd_litmus(args)}
        return list(rows.values()).count('fail'), rows

    @staticmethod
    def forbidden(family, n):      # SB: every load missed the store; xadd: every CPU read 0, the counter ends at 1
        return (0,) * n + (1,) if family == 'xadd' else (0,) * n

    @staticmethod
    def allowed(family, n):        # one CPU after the other
        return tuple(range(n)) + (n,) if family == 'xadd' else (0,) * (n - 1) + (1,)

    def test_controls_need_a_forbidden_outcome(self):
        for control, cells in (('drop-fence', 2), ('drop-lock', 2 + 6)):
            failed, rows = self.run_litmus(control, self.forbidden)
            self.assertEqual((failed, len(rows), set(rows.values())), (0, cells, {'match'}))
            failed, rows = self.run_litmus(control, self.allowed)     # as if the fences or LOCKs were still there
            self.assertEqual((failed, len(rows), set(rows.values())), (cells, cells, {'fail'}))

    def test_normal_run_fails_on_a_forbidden_outcome(self):
        self.assertEqual(self.run_litmus(None, self.allowed)[0], 0)
        self.assertEqual(self.run_litmus(None, self.forbidden)[0], 6)

    def test_the_control_drops_only_what_it_names(self):
        for family, word in (('sb-mfence', '0faef0'), ('xadd', 'f0'), ('sb-xadd', 'f0')):
            test = S.programs.litmus_family(family, 2)
            code = lambda fences: ''.join(b['code'] for b in S.programs.family_program(test, 'aligned', 8, fences=fences)['bodies'])
            self.assertEqual(len(code(True)) - len(code(False)), 2 * len(word), family)


class PrivilegeTest(unittest.TestCase):
    def test_retries_that_were_not_compared_fail(self):
        a = types.SimpleNamespace(pick=lambda name: name == 'loop-retries')
        with mock.patch.object(S, 'run_one', lambda *_: (1, None, 'no report')), mock.patch('builtins.print'):
            self.assertEqual(len(dict(S.cmd_privilege(a))['loop-retries']), 4)     # (1 and 4 vCPUs, two block sizes)


if __name__ == '__main__':
    unittest.main()
