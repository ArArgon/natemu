"""The fault runners' judges, given altered results: each check must fail when it should (no VM)."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import contextlib, io, pathlib, sys, types, unittest, unittest.mock

HERE = pathlib.Path(__file__).resolve().parent
sys.path[:0] = [str(HERE)]
import ref, run_fexc_load_sra_fault as sra, run_i10_faults as i10, run_i6_faults as i6, run_tier0_rmw_fault as rmw, memory_faults, fault_judge, fault_cases, x87_fault_program  # noqa: E402
import simd_fault_program, slice2_faults  # noqa: E402


class RmwTests(unittest.TestCase):
    def test_a_wrong_register_result_fails(self):
        init, operand = 0x1234_5678, 0x0102_0304
        for op in ('add', 'lock-add', 'xadd', 'lock-xadd', 'cmpxchg', 'lock-cmpxchg'):
            mem, flags, eax, ecx = rmw._expected_rmw(op, init, operand, init)
            good = {'r8': eax, 'r9': flags, 'r10': mem, 'r11': mem, 'rcx': ecx}
            self.assertEqual(rmw._result_problems(op, init, operand, init, good), [], op)
            # XADD that did not write its loaded value back leaves the operand in ECX.
            wrong = dict(good, rcx=operand if ecx != operand else init)
            self.assertEqual(len(rmw._result_problems(op, init, operand, init, wrong)), 1, op)
        self.assertEqual(rmw._expected_rmw('xadd', init, operand, init)[3], init)


class Slice1Tests(unittest.TestCase):
    def test_a_refusal_before_the_tested_instruction_fails(self):
        p = next(p for p in fault_cases.paging_programs() if p['name'] == 'paging-crossing-store')
        _, offs = memory_faults.offsets(p['asm'])
        case = ('refused-early', p, {}, None, offs[-1], None, 'runs to its end', None)
        out = {'stop': 'guest_fault', 'reason': '', 'fault': ['0x6', '0x0', '0x0', p['rip']], 'rip': p['rip'],
               'stats': {'decodes': {'0x7b': 1}}, 'native': [], 'frame_intact': True}
        got = fault_judge.evaluate(case, out)
        self.assertEqual(got['outcome'], 'fail', got)


    def test_a_dropped_program_or_cell_fails(self):
        names = {'i7-edge-prefix-null', 'i7-edge-prefix-fsgs', 'x'}
        known = sorted(fault_cases.UNMODELLED)
        fault_cases.check_skips(names, known, [])
        fault_cases.check_skips({'x'}, [], [])
        for skips, cells in [(known + [('x', 'low', fault_cases.BYTE_LINES)], []), (known + [('x', '-', 'asm does not assemble to the code')], []),
                             (known[:1], []), (known, ['x@low/cell'])]:
            with self.assertRaises(SystemExit): fault_cases.check_skips(names, skips, cells)

    def test_a_corpus_program_with_byte_lines_stops_the_run(self):
        code, _ = memory_faults.offsets(['.byte 0x90'])
        p = {'name': 'x', 'asm': ['.byte 0x90'], 'code': code.hex()}
        with self.assertRaises(SystemExit) as e, unittest.mock.patch.object(ref, 'run_programs', return_value=([None], None)):
            fault_cases.expectations([dict(p, rip='0x100000', gpr=['0x0'] * 16, memory=[])], [], pathlib.Path('unused'), paging=False)
        self.assertIn("'x'", str(e.exception))


class Slice2Tests(unittest.TestCase):
    def test_a_refused_program_fails(self):
        from testkit.driver import Group
        out = {'stop': 'guest_fault', 'reason': '', 'fault': ['0x6', '0x0', '0x0', '0x100000'], 'rip': '0x100000', 'rflags': '0x2', 'gpr': ['0x0'] * 16,
               'stats': {'decodes': {'0x7b': 1}}, 'frame_intact': True, 'memory': []}
        for report, why in ((out, 'refused (#UD)'), (dict(out, stop='no_code', reason='unsupported_form'), 'unsupported_form')):
            run = types.SimpleNamespace(status=0, report=report, stderr='')
            group = Group('x', data=('x', {}, [], None, {'fault': None, 'executed_insns': 0}))
            with contextlib.redirect_stdout(io.StringIO()):
                check, = slice2_faults.Slice2Faults().judge(None, types.SimpleNamespace(params=slice2_faults.Slice2Faults.Params()), group, {'x': run})
            self.assertEqual((check.outcome, check.diffs), ('fail', [f'refused: {why}']))


class I6Tests(unittest.TestCase):
    def test_a_control_word_not_loaded_fails(self):
        cases = {c['name']: c for c in i6.cases()}
        for name, fcw in [('fldcw-unmasked', 0x037e), ('fldenv-unmasked', 0x0373), ('frstor-unmasked', 0x0233), ('fldcw-masked-ok', 0x0f7f)]:
            c = dict(cases[name], x87=None)
            offsets = [0] * len(c['lines'])

            def judged(word):
                mem = bytearray(0x2000)
                mem[0x240:0x242] = word.to_bytes(2, 'little')
                vm = {'stop': 'no_code', 'reason': '', 'rip': hex(simd_fault_program.CODE), 'gpr': ['0x0'] * 16, 'memory': [{'data': mem.hex()}]}
                return x87_fault_program.judge(c, b'', vm, offsets, {})
            self.assertEqual(judged(fcw), [], name)
            self.assertEqual(len(judged(0x037f)), 1, name)      # FNINIT's: the instruction loaded nothing


class I10Tests(unittest.TestCase):
    def test_every_no_fault_move_is_checked(self):
        unchecked = [c['name'] for c in i10.cases() if c['want'] is None and 'expect' not in c]
        self.assertEqual(unchecked, ['invlpg-garbage-ok'])

    def test_a_load_from_elsewhere_or_a_store_that_went_nowhere_fails(self):
        cases = {c['name']: c for c in i10.cases()}
        pattern = bytes(range(256)) * 32        # what a wrong address holds, and what an unwritten one still does
        for name in ('load32-garbage-ok', 'load64-fs-ok', 'eip-ok', 'store64-noncanon64-ok', 'movdqu-garbage-ok'):
            c = cases[name]
            vm = {'stop': 'no_code', 'reason': '', 'rip': hex(i10.CODE), 'fault': ['0x0'] * 4, 'gpr': ['0x0'] * 16,
                  'xmm': ['0x0'] * 32, 'ymmh': ['0x0'] * 32, 'memory': [{'data': pattern.hex()}]}
            offsets = [0] * 64
            with unittest.mock.patch.object(i10.simd_fault_program, 'run', return_value=(vm, offsets, None)):
                self.assertNotEqual(i10.judge(None, None, None, c), [], name)


class LoadSraTests(unittest.TestCase):
    def test_pop_rbx_runs_and_a_clobbered_register_fails(self):
        self.assertEqual([c[0] for c in sra.CASES if c[1] == 'pop rbx'], ['pop-rbx-cross'])
        addr, at = 0x200ffc, sra.FN_ADDR + 4
        self.assertEqual(sra._function('pop-rbx-cross', 'pop rbx')[1], at)

        def judged(rbx=sra.CANARY64, rsp=addr, after=sra.WANT64, popped=addr + 8):
            log = b''.join(v.to_bytes(8, 'little') for v in (1, 0, rbx, 0, rsp, at, sra.DATA1, 0)).ljust(0x1000, b'\0')
            return sra._problems('pop-rbx-cross', addr, at, log, {'rbx': after, 'r12': popped})
        self.assertEqual(judged(), [])
        for wrong in (dict(rbx=0), dict(rsp=addr + 8), dict(after=sra.CANARY64), dict(popped=addr)):
            self.assertEqual(len(judged(**wrong)), 1, wrong)


class I5aDeTests(unittest.TestCase):
    def test_one_case_runs_with_the_real_afp(self):
        from testkit import family
        import types
        fam = family.load(HERE / 'family.toml')
        suite = next(s for s in fam.suites if s.name == 'faults-afp')
        variant, = family.expand(suite)
        with_afp = family.placement(variant, types.SimpleNamespace(features={'afp': True}))
        self.assertEqual((with_afp.runnable, with_afp.natemu_settings()), (True, {}))
        self.assertFalse(family.placement(variant, types.SimpleNamespace(features={'afp': False})).runnable)


if __name__ == '__main__': unittest.main()
