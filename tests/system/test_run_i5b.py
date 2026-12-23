"""run_i5b's `faults` verdict without QEMU: the SDM rule of each case (`want`) alone decides, so a wrong natemu fault
fails the case; a case that runs is judged by the instruction's effect (plan 2026-11-18-campaign-onboarding, Part C)."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import contextlib, copy, io, pathlib, re, struct, sys, tempfile, types, unittest
from unittest import mock

HERE = pathlib.Path(__file__).resolve().parent
sys.path[:0] = [str(HERE)]
import i5b_expected, run_i5b as R  # noqa: E402


def cpu(stop, rip, fault=None):
    return {'stop': stop, 'reason': stop, 'rip': hex(rip), 'fault': [hex(x) for x in fault] if fault else [],
            'gpr': ['0x0'] * 16, 'xmm': [], 'mxcsr': '0x1f80', 'x87': {}}


class FaultVerdict(unittest.TestCase):
    def verdict(self, case_name, full):
        """run_faults on one case with natemu's run of the whole program given by `full(at)` (its prefix run reaches the
        instruction): its problems."""
        case = next(c for c in R.fault_cases() if c['name'] == case_name)
        pre = list(case['prefix']) + case['lines'][:-1]
        at = i5b_expected.CODE + len(R.ref.assemble('\n'.join(pre)))
        calls = []
        def natemu(a, host, runtime, text, work, limit=None):
            calls.append(text)
            return 0, {'cpus': [full(at) if len(calls) % 2 else cpu('reached', at)]}, ''
        saved = R.fault_cases, R.natemu, R.natemu_smp.vm_state
        R.fault_cases = lambda: [case]
        R.natemu = natemu
        R.natemu_smp.vm_state = lambda prog, out: {'memory': [{'data': b'same'}]}
        try:
            with tempfile.TemporaryDirectory() as d:
                results = []
                bad = R.run_faults(types.SimpleNamespace(only=None, out=pathlib.Path(d), no_qemu=False, fexc=None), None, None, results)
        finally:
            R.fault_cases, R.natemu, R.natemu_smp.vm_state = saved
        self.assertEqual(bad, int(bool(results[0]['problems'])))
        return results[0]['problems']

    def test_the_rule_passes_the_right_fault(self):
        # XGETBV with ECX = 1: #GP(0) at the instruction (SDM Vol.2 XGETBV).
        self.assertEqual(self.verdict('xgetbv-ecx1', lambda at: cpu('guest_fault', at, (13, 0, 0, at))), [])

    def test_the_rule_fails_a_wrong_fault(self):
        problems = self.verdict('xgetbv-ecx1', lambda at: cpu('guest_fault', at, (6, 0, 0, at)))
        self.assertTrue(problems and all('want (13, 0' in p for p in problems), problems)

    def test_the_rule_fails_a_missing_fault(self):
        problems = self.verdict('xgetbv-ecx1', lambda at: cpu('reached', at + 3))
        self.assertTrue(problems)

    def test_ss_by_the_rule_where_qemu_gave_gp(self):
        # QEMU 11.1.2 raises #GP(0) here; the rule (the AMD machine's, the default segment SS) is #SS(0) and decides alone.
        ok = self.verdict('segment-ds-rbp-load-noncanonical', lambda at: cpu('guest_fault', at, (12, 0, 0, at)))
        gp = self.verdict('segment-ds-rbp-load-noncanonical', lambda at: cpu('guest_fault', at, (13, 0, 0, at)))
        self.assertEqual(ok, [])
        self.assertTrue(gp)

    def test_nm_under_ts_by_the_rule(self):
        # QEMU 11.1.2 never raises #NM for XSAVE under CR0.TS; the SDM does.
        ok = self.verdict('ts-xsave', lambda at: cpu('guest_fault', at, (7, 0, 0, at)))
        ran = self.verdict('ts-xsave', lambda at: cpu('reached', at + 4))
        self.assertEqual(ok, [])
        self.assertTrue(ran)


def flip(v, bit=0): return hex(int(v, 0) ^ 1 << bit)


class RunVerdict(unittest.TestCase):
    """run_faults on a case that runs without a fault: the instruction's own effect on the state before it, and no other."""
    @staticmethod
    def report(s, at, x87):
        two = lambda regs: [hex(q) for r in regs for q in struct.unpack('<2Q', r)]
        stack = bytearray(0x1000)
        if s.pushed is not None: struct.pack_into('<Q', stack, s.g['rsp'] - i5b_expected.STACK + 0x1000, s.pushed)
        return {'stop': 'reached', 'reason': '', 'rip': hex(at), 'gpr': [hex(s.g[r] & 2 ** 64 - 1) for r in R.smp.REGS], 'rflags': hex(s.flags),
                'xmm': two(s.xmm), 'ymmh': two(s.ymmh), 'mxcsr': hex(s.mxcsr), 'x87': {**x87, 'fcw': hex(s.fcw), 'top': s.top},
                'memory': [{'addr': hex(i5b_expected.D), 'data': bytes(s.mem).hex()}, {'addr': hex(i5b_expected.STACK - 0x1000), 'data': stack.hex()}]}

    def states(self, case):
        """natemu's reports of the program cut before the instruction and of the whole one, as the model has them; the prefix's
        lines the model does not read (segment bases) are left out."""
        import i5b_expected as E
        before = E.After(case['d'])
        for line in case['prefix']: before.run(line)
        for line in case['lines'][:-1]:
            if m := re.fullmatch(r'mov (?:e|r)(\w\w), (0x[0-9a-f]+|\d+)', line): before.g['r' + m[1]] = int(m[2], 0)
            elif line == 'xor edx, edx': before.g['rdx'] = 0
            elif line.startswith('mov dword ptr [rdi'): before.run(line)
        report = self.report(before, 0, {'ftw': '0x3f'})
        after = E.after(case, report, bytes(before.mem))
        return report, self.report(after, 0, {'ftw': '0x3f'})

    def verdict(self, case, change=lambda report: None):
        report, full = self.states(case)
        full = copy.deepcopy(full); change(full)
        def natemu(a, host, runtime, text, work, limit=None):
            end = i5b_expected.CODE + len(re.search(r'^body \S+ (\S*)$', text, re.M)[1]) // 2
            r = report if work.name.endswith('-prefix') else full
            return 0, {'cpus': [{**r, 'rip': hex(end + int(r['rip'], 0))}]}, ''
        results = []
        with mock.patch.object(R, 'fault_cases', lambda: [case]), mock.patch.object(R, 'natemu', natemu), contextlib.redirect_stdout(io.StringIO()):
            R.run_faults(types.SimpleNamespace(only=None, out=pathlib.Path('/nonexistent'), fexc=None), None, None, results)
        return results[0]['problems']

    @classmethod
    def setUpClass(cls):
        cls.cases = {c['name']: c for c in R.fault_cases() if c['want'] is None}

    def test_every_case_that_runs_is_judged(self):
        self.assertEqual(len(self.cases), 170)
        for name, case in self.cases.items():
            with self.subTest(name):
                self.assertEqual(self.verdict(case), [])
                self.assertTrue(self.verdict(case, lambda r: r.update(rip='0x1')))
                def other(r): r['gpr'][13] = flip(r['gpr'][13])                    # a register no case touches
                self.assertTrue(self.verdict(case, other))
                def byte(r): r['memory'][0]['data'] = r['memory'][0]['data'][:-2] + '%02x' % (int(r['memory'][0]['data'][-2:], 16) ^ 1)
                self.assertTrue(self.verdict(case, byte))

    def test_a_load_from_the_wrong_address_fails(self):
        def rax(r): r['gpr'][0] = '0x1234'
        for name in ('segment-ds-rbp-load-canonical', 'segment-fs-gs-last-canonical', 'segment-ss-lods-canonical', 'xgetbv-cpl3-runs'):
            self.assertTrue(self.verdict(self.cases[name], rax), name)
        def flags(r): r['rflags'] = flip(r['rflags'], 6)
        for name in ('segment-fs-scas-canonical', 'segment-ss-cmps-canonical', 'segment-ds-rbp-rmw-canonical'):
            self.assertTrue(self.verdict(self.cases[name], flags), name)
        def mxcsr(r): r['mxcsr'] = '0x3f80'
        self.assertTrue(self.verdict(self.cases['segment-fs-gs-ldmxcsr-canonical'], mxcsr))
        def pushed(r): r['memory'][1]['data'] = '00' * 0x1000
        self.assertTrue(self.verdict(self.cases['segment-ds-rbp-push-canonical'], pushed))

    def effect(self, name):
        """(the data region and the report before, and after)."""
        return [(bytes.fromhex(r['memory'][0]['data']), r) for r in self.states(self.cases[name])]

    def test_flags_by_hand(self):
        import i5b_expected as E
        s, top = E.After(R.data()), 1 << 63
        CF, PF, AF, ZF, SF, OF = 1, 4, 0x10, 0x40, 0x80, 0x800
        for x, y, sub, want in ((2 ** 64 - 1, 1, False, CF | PF | AF | ZF), (top - 1, 1, False, PF | AF | SF | OF), (top, top, False, CF | PF | ZF | OF),
                                (1, 2, False, PF), (0, 1, True, CF | PF | AF | SF), (top, 1, True, PF | AF | OF), (5, 5, True, PF | ZF), (3, 1, True, 0)):
            s.arith(x, y, sub)
            self.assertEqual(s.flags & E.FLAGS, want, (hex(x), hex(y), sub))

    def test_the_effects_by_hand(self):
        q = lambda d, at=0x1000: int.from_bytes(d[at:at + 8], 'little')
        (m0, r0), (m, r) = self.effect('segment-ds-rbp-rmw-canonical')
        self.assertEqual(m, m0[:0x1000] + (q(m0) + 1).to_bytes(8, 'little') + m0[0x1008:])
        (m0, r0), (m, r) = self.effect('segment-ds-rbp-btr-canonical')           # bit 45H: bit 5 of the next quadword
        self.assertEqual((q(m), q(m, 0x1008), int(r['rflags'], 0) & 1), (q(m0), q(m0, 0x1008) & ~0x20, q(m0, 0x1008) >> 5 & 1))
        (m0, r0), (m, r) = self.effect('segment-none-rbx-load-canonical')
        self.assertEqual((m, int(r['gpr'][0], 0)), (m0, q(m0)))
        (m0, r0), (m, r) = self.effect('xsavec-cpl3-runs')                       # AVX in its initial state: not saved
        self.assertEqual((q(m, 0x1200), q(m, 0x1208), m[0x1210:0x1340]), (3, 1 << 63 | 7, m0[0x1210:0x1340]))
        self.assertEqual(m[0x10a0:0x11a0], m0[0x100:0x200])                      # XMM0..15, which the prelude loaded
        (m0, r0), (m, r) = self.effect('xrstor-compacted-bv0-xcomp0')            # every component initialized
        self.assertEqual((m, r['mxcsr'], r['x87']['fcw'], set(r['xmm'])), (m0, '0x1f80', '0x37f', {'0x0'}))
        (m0, r0), (m, r) = self.effect('xrstor-compacted-mxcsr-reserved-avx-only')
        self.assertEqual((r['mxcsr'], r['xmm'], m[0x1240:0x1250]), (r0['mxcsr'], r0['xmm'], struct.pack('<2Q', *(int(x, 0) for x in r['ymmh'][:2]))))


class ImageVerdict(unittest.TestCase):
    """run_images on fxsave-full-stack, given natemu's final state and the run's report: x86's state (FSW.DE set) passes
    unless the report says no AFP and fast mode; there only the documented `masked-x87-de` state (DE clear) does."""
    def verdict(self, report, deviated):
        import i5b_expected as E
        prog, mask = next(c for c in R.image_cases() if c[0]['name'] == 'fxsave-full-stack')
        state = E.expected(prog, mask, 'masked-x87-de' if deviated else None)
        end = i5b_expected.CODE + len(prog['bodies'][0]['code']) // 2
        natemu = lambda a, host, runtime, text, work, limit=None: (0, {'cpus': [{'stop': 'reached', 'rip': hex(end), **report}]}, '')
        saved = R.image_cases, R.natemu, R.natemu_smp.vm_state, R.vcpu_checks.per_vcpu_checks
        R.image_cases, R.natemu = (lambda: [(prog, mask)]), natemu
        R.natemu_smp.vm_state, R.vcpu_checks.per_vcpu_checks = (lambda p, o: state), (lambda cpu: [])
        try:
            with tempfile.TemporaryDirectory() as d:
                results = []
                bad = R.run_images(types.SimpleNamespace(only=None, out=pathlib.Path(d)), None, None, None, results)
        finally:
            R.image_cases, R.natemu, R.natemu_smp.vm_state, R.vcpu_checks.per_vcpu_checks = saved
        self.assertEqual(bad, int(results[0]['outcome'] == 'fail'))
        return results[0]['outcome'], ' '.join(results[0]['problems'])

    def test_exact_where_afp_or_accurate(self):
        for report in ({'afp': True, 'fp': 'fast'}, {'afp': False, 'fp': 'accurate'}, {'afp': True, 'fp': 'accurate'}, {}):
            self.assertEqual(self.verdict(report, deviated=False), ('ok', ''), report)
            kind, why = self.verdict(report, deviated=True)
            self.assertEqual(kind, 'fail', report)
            self.assertIn('+0x1002: 0x00 != 0x02', why)

    def test_deviated_only_without_afp_in_fast_mode(self):
        m2 = {'afp': False, 'fp': 'fast'}
        self.assertEqual(self.verdict(m2, deviated=True), ('deviated', ''))
        kind, why = self.verdict(m2, deviated=False)
        self.assertEqual(kind, 'fail')
        self.assertIn('tagged masked-x87-de but exact', why)


if __name__ == '__main__':
    unittest.main()
