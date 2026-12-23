"""The fault runner's paging model (`Machine`) on hand-derived SDM vol. 3 ch. 4 cases."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import pathlib, sys, unittest

HERE = pathlib.Path(__file__).resolve().parent
sys.path[:0] = [str(HERE)]
import ref, memory_faults, fault_cases  # noqa: E402

CODE, DATA = 0x100000, 0x200000


def machine(**mut): return memory_faults.Machine({CODE}, {DATA}, mut)


class MachineTests(unittest.TestCase):
    def test_error_codes(self):
        self.assertEqual(machine(unmap=[DATA]).walk(DATA, 'w'), (None, 6))                 # U|W, P=0
        self.assertEqual(machine(readonly=[DATA]).walk(DATA, 'w'), (None, 7))              # protection
        self.assertEqual(machine(cpl=0, readonly=[DATA]).walk(DATA, 'w'), (None, 3))       # CPL0, WP=1
        self.assertEqual(machine(entry=[(DATA, 1, 0, memory_faults.US)]).walk(DATA, 'r'), (None, 5))   # supervisor page at CPL3
        self.assertEqual(machine(entry=[(DATA, 1, 1 << 51, 0)]).walk(DATA, 'r'), (None, 13))      # RSVD|U|P
        self.assertEqual(machine(entry=[(DATA, 3, memory_faults.M64 & ~1, 1)]).walk(DATA, 'r'), (None, 4))   # not present: rest ignored
        self.assertEqual(machine().fetch(DATA, 1), (14, DATA, 0x15))                       # NX data page: I|U|P
        self.assertEqual(machine(nxe=0).fetch(DATA, 1), None)                               # no NX without NXE
        self.assertEqual(machine(nxe=0, entry=[(CODE, 2, memory_faults.XD, 0)]).fetch(CODE, 1), (14, CODE, 13))   # XD reserved, no I
        self.assertEqual(machine(cpl=0, smep=1).fetch(CODE, 1), (14, CODE, 0x11))           # SMEP: user code at CPL0
        self.assertEqual(machine(entry=[(CODE, 4, memory_faults.PS, 0)]).fetch(CODE, 1), (14, CODE, 0x1d))     # PS in a PML4E

    def test_permissions_and_ad(self):
        m = machine(cpl=0, wp=0, readonly=[DATA], entry=[(DATA, 1, 0, memory_faults.US)])
        self.assertEqual(m.walk(DATA + 8, 'w'), ((1, DATA >> 12), 0))                       # WP=0: supervisor write ok
        self.assertEqual((m.a, m.d), ({(1, DATA >> 12)}, {(1, DATA >> 12)}))
        m = machine(entry=[(DATA, 2, 0, memory_faults.RW)])                                              # parent read-only
        self.assertEqual((m.walk(DATA, 'r')[1], m.walk(DATA, 'w')[1]), (0, 7))
        self.assertEqual((m.a, m.d), ({(1, DATA >> 12)}, set()))

    def test_large_leaf(self):
        m = machine(large=[DATA])
        self.assertEqual(m.walk(0x3ff008, 'w'), ((2, 1), 0))                                # the whole 2 MiB is present
        self.assertEqual((m.leaf(DATA), m.d), ((2, 1), {(2, 1)}))
        self.assertEqual(machine(large=[DATA], entry=[(DATA, 2, 1 << 13, 0)]).walk(DATA, 'r'), (None, 13))
        self.assertRaises(ValueError, machine, large=[DATA], entry=[(DATA, 1, 0, memory_faults.P)])

    def test_xchg_writes_its_memory_operand_in_either_position(self):
        for line in ('xchg qword ptr [rbx], rax', 'xchg rax, qword ptr [rbx]'):
            self.assertEqual(memory_faults.events(line, fault_cases.REGS, 0), [('access', fault_cases.REGS['rbx'], 8, True, False)])

    def test_bit_tests_access_the_complete_operand_unit(self):
        # The selected bit can be in any byte, but CR2 is the operand unit's first byte on a missing first page.
        for size, width in [('word', 2), ('dword', 4), ('qword', 8)]:
            for op in ('bt', 'bts', 'btr', 'btc', 'lock bts', 'lock btr', 'lock btc'):
                write = op != 'bt'
                for bit in (0, width * 8 - 1, 255):
                    line = f'{op} {size} ptr [rbx], {bit}'
                    evs = memory_faults.events(line, dict(fault_cases.REGS, rbx=DATA+3), 0)
                    self.assertEqual(evs, [('access', DATA+3, width, write, False)])
                    self.assertEqual(memory_faults.first_fault(evs, machine(unmap=[DATA]), lambda *_: b''),
                                     (14, DATA+3, 4 | (2 if write else 0)))
                # Even bit0 requires the last operand byte. The previous byte-only model misses this page fault.
                evs = memory_faults.events(f'{op} {size} ptr [rbx], 0', dict(fault_cases.REGS, rbx=DATA+4097-width), 0)
                m = memory_faults.Machine({CODE}, {DATA, DATA+4096}, {'unmap':[DATA+4096]})
                self.assertEqual(memory_faults.first_fault(evs, m, lambda *_: b''), (14, DATA+4096, 4 | (2 if write else 0)))

    def test_bit_test_canonical_span_precedes_paging(self):
        for base, vector in [('rbx',13), ('rbp',12)]:
            evs = memory_faults.events(f'bts qword ptr [{base}], 5', dict(fault_cases.REGS, **{base:0x7ffffffffffc}), 0)
            self.assertEqual(memory_faults.first_fault(evs, machine(), lambda *_: b''), (vector,0,0))

    def test_bit_test_full_span_updates_both_pages_before_later_fault(self):
        m = memory_faults.Machine({CODE}, {DATA, DATA+4096}, {'readonly':[DATA]})
        evs = memory_faults.events('bt qword ptr [rbx], 0', dict(fault_cases.REGS, rbx=DATA+4095), 0)
        self.assertIsNone(memory_faults.first_fault(evs, m, lambda *_: b''))
        self.assertEqual(m.a, {(1, DATA >> 12), (1, (DATA+4096) >> 12)})
        self.assertEqual(m.d, set())

    def test_stack_accesses_across_the_canonical_gap(self):
        for a, name, line in fault_cases.SS_SPAN:
            evs = memory_faults.events(line, dict(fault_cases.REGS, rsp=a), 0)
            self.assertEqual(memory_faults.first_fault(evs, machine(), lambda *_: bytes(8)), (12, 0, 0), (hex(a), line))


class AccessFormTests(unittest.TestCase):
    def test_every_program_faults_at_its_access_in_every_placement(self):
        # From the initial state alone (the prelude only changes rcx, rdx and flags): unmapping the leaf of each page the
        # access touches (CPL 3) must stop at the access instruction, not at the fetch or the prelude's store.
        for p in fault_cases.paging_programs():
            offs = memory_faults.offsets(p['asm'])[1]
            for where, deltas in fault_cases.PLACEMENTS:
                q, _ = fault_cases.relocate(p, [], [], *deltas)
                regs, rip = dict(zip(ref.REGS, (ref.num(v) for v in q['gpr']))), ref.num(q['rip'])
                evs = {k: memory_faults.events(l, regs, rip + offs[k + 1]) for k, l in enumerate(q['asm']) if '[' in l or l.split()[0] in fault_cases.IMPLICIT_ACCESS}
                regions = [(ref.num(m['addr']), bytes.fromhex(m['data'])) for m in q['memory']]
                def read(k):
                    return lambda a, n: next(d[a - b:a - b + n] for b, d in regions if b <= a < b + len(d))
                code_pages = set(memory_faults.pages(rip, offs[-1]))
                touched = {pg for e in evs[p['access']] if e[0] == 'access' for pg in (e[1] & ~4095, (e[1] + e[2] - 1) & ~4095)}
                for pg in touched:
                    fault, i, fetched, _ = fault_cases.run_case(q, offs, evs, read, fault_cases.cell(fault_cases.LEAF_VARIANTS[0], pg, code_pages)[1])
                    self.assertEqual((bool(fault), i, fetched), (True, p['access'], False), (p['name'], where, hex(pg)))

    def test_ret_returns_to_the_next_instruction(self):
        p = next(p for p in fault_cases.paging_programs() if p['name'] == 'paging-ret')
        _, offs = memory_faults.offsets(p['asm'])
        stack = bytes.fromhex(p['memory'][1]['data'])
        self.assertEqual(int.from_bytes(stack[0x1000:0x1008], 'little'), ref.num(p['rip']) + offs[len(fault_cases.PRELUDE) + 1])
        q, _ = fault_cases.relocate(p, [], [], memory_faults.HIGH, 0, 2 * fault_cases.SLOT)
        self.assertEqual(int.from_bytes(bytes.fromhex(q['memory'][1]['data'])[0x1000:0x1008], 'little'), ref.num(q['rip']) + offs[len(fault_cases.PRELUDE) + 1])


if __name__ == '__main__': unittest.main()
