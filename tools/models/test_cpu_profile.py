"""cpu_profile.json against the accepted records (CPU 9/10/12/13/16/17), written from the record text, not from the JSON."""
import copy
import json
import pathlib
import sys
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[1]))   # tools: runnable by path from the repo root
from models import cpu_profile as cp

P = cp.load()
RAW = json.loads(cp.PATH.read_text())


def bitset(*b): return sum(1 << i for i in b)


class Cpuid(unittest.TestCase):
    """CPU 16 table, leaf by leaf (bit positions from SDM Vol.2A Table 3-8)."""

    def test_leaf0_1(self):
        self.assertEqual(P.cpuid(0), (0x15, 0x756e6547, 0x6c65746e, 0x49656e69))     # GenuineIntel
        eax, ebx, ecx, edx = P.cpuid(1)
        self.assertEqual(eax, 0x000306C3)                                              # family 6, model 0x3c, stepping 3
        # CPU 16: EDX FPU DE PSE TSC MSR PAE MTRR CX8 APIC(dyn) SEP PGE CMOV PAT PSE36 CLFSH MMX FXSR SSE SSE2; HT conditional;
        # MCE (7) and MCA (14) since December 2 (sources.WIN)
        self.assertEqual(edx, bitset(0, 2, 3, 4, 5, 6, 7, 8, 11, 12, 13, 14, 15, 16, 17, 19, 23, 24, 25, 26) | 1 << 9)
        # ECX SSE3 PCLMUL SSSE3 FMA CX16 PCID SSE4.1 SSE4.2 x2APIC MOVBE POPCNT AES XSAVE AVX F16C RDRAND hypervisor; OSXSAVE dynamic
        self.assertEqual(ecx, bitset(0, 1, 9, 12, 13, 17, 19, 20, 21, 22, 23, 25, 26, 28, 29, 30, 31))

    def test_leaf1_dynamic(self):
        _, ebx, ecx, edx = P.cpuid(1, n=4, vcpu=3, cr4=1 << 18, apic_en=False)
        self.assertEqual((ebx >> 24, ebx >> 16 & 0xFF, ebx >> 8 & 0xFF), (3, 4, 8))
        self.assertTrue(ecx >> 27 & 1)                      # OSXSAVE follows CR4
        self.assertFalse(edx >> 9 & 1)                      # APIC follows IA32_APIC_BASE.EN
        self.assertTrue(edx >> 28 & 1)                      # HT iff N > 1
        self.assertFalse(P.cpuid(1)[3] >> 28 & 1)
        self.assertFalse(P.cpuid(1)[2] >> 27 & 1)

    def test_cache_and_topology(self):
        self.assertEqual(P.cpuid(2), (0xff01, 0, 0, 0))
        l1d, l1i, l2, l3, end = (P.cpuid(4, i) for i in range(5))
        self.assertEqual(l1d, (0x121, 0x01c0003f, 63, 1))   # 32 KiB 8-way 64 sets, type 1 level 1, self-init
        self.assertEqual((l1i[0] & 0x1f, l1i[2]), (2, 63))
        self.assertEqual(((l2[1] >> 22) + 1, l2[2] + 1, l2[0] >> 5 & 7), (8, 512, 2))      # 256 KiB 8-way
        self.assertEqual(((l3[1] >> 22) + 1, l3[2] + 1, l3[0] >> 5 & 7), (16, 8192, 3))    # 8 MiB 16-way
        self.assertEqual(end, (0, 0, 0, 0))
        self.assertEqual(P.cpuid(4, 3, n=6)[0] >> 14 & 0xFFF, 5)       # L3 shared by N; L1 private
        self.assertEqual(P.cpuid(4, 0, n=6)[0] >> 14 & 0xFFF, 0)
        self.assertEqual(P.cpuid(4, 0, n=6)[0] >> 26, 5)               # package core count - 1
        self.assertEqual(P.cpuid(6), (4, 0, 0, 0))                     # ARAT only
        self.assertEqual(P.cpuid(0xB, 0, n=5, vcpu=2), (0, 1, 0x100, 2))
        self.assertEqual(P.cpuid(0xB, 1, n=5, vcpu=2), (3, 5, 0x201, 2))     # ceil(log2 5)
        self.assertEqual(P.cpuid(0xB, 2, vcpu=2), (0, 0, 2, 2))              # terminating level
        self.assertEqual(P.cpuid(0xB, 9, vcpu=2), (0, 0, 9, 2))

    def test_leaf7_and_extended_state(self):
        self.assertEqual(P.cpuid(7, 0), (1, bitset(0, 3, 5, 7, 8, 10, 18, 19, 23, 24, 29), bitset(2, 9, 10, 22, 25), bitset(29)))   # FSGSBASE BMI1 AVX2 SMEP BMI2 INVPCID RDSEED ADX CLFLUSHOPT CLWB SHA; UMIP VAES VPCLMULQDQ RDPID CLDEMOTE; ARCH_CAPABILITIES
        self.assertEqual(P.cpuid(7, 1), (bitset(4), 0, 0, 0))   # AVX_VNNI
        self.assertEqual(P.cpuid(0xD, 0, xcr0=7), (7, 832, 832, 0))
        self.assertEqual(P.cpuid(0xD, 0, xcr0=3)[1], 576)
        self.assertEqual(P.cpuid(0xD, 1, xcr0=7), (3, 832, 0, 0))   # XSAVEOPT, XSAVEC; XSAVEC's size for XCR0
        self.assertEqual(P.cpuid(0xD, 1, xcr0=3)[:2], (3, 576))
        self.assertEqual(P.cpuid(0xD, 0, xcr0=1)[1], 576)
        self.assertEqual(P.cpuid(0xD, 1), (3, 576, 0, 0))                     # reset XCR0 = 1: x87 + header
        self.assertEqual(P.cpuid(0xD, 2), (256, 576, 0, 0))
        self.assertEqual(P.cpuid(0xD, 3), (0, 0, 0, 0))

    def test_time_hypervisor_extended(self):
        self.assertEqual(P.cpuid(0x15), (3, 125, 24000000, 0))
        self.assertEqual(P.cpuid(0x40000000), (0x40000005, 0x7263694d, 0x666f736f, 0x76482074))  # "Microsoft Hv"
        self.assertEqual(P.cpuid(0x40000001), (0x31237648, 0, 0, 0))         # "Hv#1"
        self.assertEqual(P.cpuid(0x40000002), (0, 0, 0, 0))
        self.assertEqual(P.cpuid(0x40000003), (0x00000a7e, 0, 0, 0x00080100))
        self.assertEqual(P.cpuid(0x40000004), (0x0000062c, 0x00000fff, 0, 0))
        self.assertEqual(P.cpuid(0x40000005), (64, 64, 0, 0))
        self.assertEqual(P.cpuid(0x40000006), (0, 0, 0, 0))
        self.assertEqual(P.cpuid(0x4fffffff), (0, 0, 0, 0))
        self.assertEqual(P.cpuid(0x80000000)[0], 0x80000008)
        _, _, ecx, edx = P.cpuid(0x80000001)
        self.assertEqual(ecx, bitset(0, 5, 8))                               # LAHF, LZCNT, PREFETCHW
        self.assertEqual(edx, bitset(20, 27, 29) | 1 << 11)                  # NX RDTSCP LM, SYSCALL in 64-bit mode
        self.assertEqual(P.cpuid(0x80000001, mode64=False)[3], bitset(20, 27, 29))
        brand = b''.join(r.to_bytes(4, 'little') for l in (2, 3, 4) for r in P.cpuid(0x80000000 + l))
        self.assertEqual(brand, b'Natemu Virtual x86-64 CPU'.ljust(48, b'\0'))
        self.assertEqual(P.cpuid(0x80000005), (0, 0, 0, 0))
        self.assertEqual(P.cpuid(0x80000006), (0, 0, 0x01006040, 0))
        self.assertEqual(P.cpuid(0x80000007), (0, 0, 0, 0x100))             # invariant TSC
        self.assertEqual(P.cpuid(0x80000008), (0x3028, 0, 0, 0))            # 40 / 48

    def test_holes_and_out_of_range(self):
        for leaf in (3, 5, 9, 0xA, 0x14):
            self.assertEqual(P.cpuid(leaf), (0, 0, 0, 0), hex(leaf))        # CPU 16: holes return zero, PMU 0AH zero
        self.assertEqual(P.cpuid(0x16), P.cpuid(0x15))                      # highest basic leaf (Intel), leaf 16 not advertised
        self.assertEqual(P.cpuid(0x80000009), P.cpuid(0x15))

    def test_misc_enable_limit(self):
        self.assertEqual(P.cpuid(0, misc_enable=0x1801 | 1 << 22)[0], 2)    # CPU 17 bit 22
        self.assertEqual(P.cpuid(4, misc_enable=1 << 22), P.cpuid(2))       # basic query above 2: limited highest-basic response
        self.assertEqual(P.cpuid(0x80000008, misc_enable=1 << 22)[0], 0x3028)   # extended namespace unaffected
        self.assertEqual(P.cpuid(0x40000000, misc_enable=1 << 22)[1], 0x7263694d)


class ControlBits(unittest.TestCase):
    def test_masks(self):
        self.assertEqual(P.cr0_valid_mask(), bitset(0, 1, 2, 3, 4, 5, 16, 18, 29, 30, 31))
        # plan section 1 CR4 row: DE TSD PSE PAE PGE PCE OSFXSR OSXMMEXCPT FSGSBASE OSXSAVE SMEP; UMIP (November 3); MCE
        # (a recorded deviation without CPUID.1:EDX.MCE from November 22; with the feature since December 2)
        self.assertEqual(P.cr4_valid_mask(), bitset(2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 16, 17, 18, 20))   # PCIDE since PCID stage 1
        self.assertEqual(P.efer_valid_mask(), bitset(0, 8, 10, 11))
        self.assertTrue(P.feature('1.edx.MCE'))
        self.assertEqual(RAW['control']['cr4']['bits']['MCE']['gate'], '1.edx.MCE')
        for name in ('VME', 'PVI', 'LA57', 'VMXE', 'SMXE', 'SMAP', 'PKE', 'CET', 'PKS', 'UINTR', 'KL'):
            self.assertFalse(RAW['control']['cr4']['bits'][name]['valid'], name)

    def test_xcr0(self):
        self.assertEqual([v for v in range(16) if P.xcr0_ok(v)], [1, 3, 7])   # bit 0 required, bit 2 needs bit 1, mask 0x7


class Msrs(unittest.TestCase):
    def ok(self, idx, val, **kw): self.assertTrue(P.msr_write_ok(idx, val, **kw), hex(idx))
    def gp(self, idx, val, **kw): self.assertFalse(P.msr_write_ok(idx, val, **kw), hex(idx))

    def test_arch_capabilities(self):
        # PCID plan P1: read-only; the profile's bits (TAA_NO, IF_PSCHANGE_MC_NO, the three MMIO bits, GDS_NO, RFDS_NO,
        # ITS_NO), RDCL_NO only from the host's FEAT_CSV3; MDS_NO, RSBA and RRSBA 0.
        self.assertTrue(P.msr_read_ok(0x10a))
        for v in (0, P.arch_capabilities(True), cp.MASK64): self.gp(0x10a, v)
        self.assertEqual(P.arch_capabilities(False), bitset(6, 8, 13, 14, 15, 26, 27, 62))
        self.assertEqual(P.arch_capabilities(True), bitset(0, 6, 8, 13, 14, 15, 26, 27, 62))

    def test_windows_registers(self):
        # December 2 (sources.WIN): MCE and MCA (Windows' feature mask 789F3FDH, APIC bit 9 dynamic); IA32_FEATURE_CONTROL 0 at
        # power-on with Lock alone writable, 1 (locked, nothing enabled) from the virtual firmware, every write #GP once locked
        # (SDM Vol.4 Table 2-2 3AH); IA32_TSC_ADJUST 0, any value (Vol.3 17.17.3), its CPUID bit clear; IA32_MCG_CAP 0,
        # read-only (15.3.1.1); IA32_MCG_STATUS 0, bits 2:0 writable (15.3.1.2).
        self.assertEqual(P.cpuid(1)[3] & 0x789F3FD, 0x789F3FD)
        self.assertTrue(P.feature('1.edx.MCA'))
        self.assertFalse(P.feature('7.0.ebx.TSC_ADJUST'))
        for idx, reset in ((0x3a, 0), (0x3b, 0), (0x179, 0), (0x17a, 0)):
            self.assertTrue(P.msr_read_ok(idx), hex(idx))
            self.assertEqual(cp._i(P.msr(idx)['reset']), reset, hex(idx))
        self.assertEqual(P.firmware_values(), {0x3a: 1})
        for b in range(64): (self.ok if b == 0 else self.gp)(0x3a, 1 << b, old=0)
        for v in (0, 1, 5): self.gp(0x3a, v, old=1); self.gp(0x179, v)
        for v in (0, 1, 1 << 63, cp.MASK64): self.ok(0x3b, v)
        for b in range(64): (self.ok if b < 3 else self.gp)(0x17a, 1 << b)

    def test_absent_is_gp(self):
        for idx in (0xce, 0x140, 0x79, 0x6e0, 0xda0, 0x48, 0x1d9, 0x17b, 0x280, 0x400, 0x473, 0x4d0, 0x12345678, 0xc0000104):
            self.assertFalse(P.msr_read_ok(idx), hex(idx))
            self.gp(idx, 0)

    def test_every_listed_msr_reads_and_takes_its_reset_value(self):
        for e in RAW['msrs']:
            if 'index_last' in e: continue
            i = int(e['index'], 16)
            if e['access'] == 'none':                    # 0x79: #GP both ways (CPU 17)
                self.assertFalse(P.msr_read_ok(i)); self.gp(i, 0); continue
            self.assertTrue(P.msr_read_ok(i), e['name'])
            if e['access'] == 'rw': self.ok(i, int(e['reset'], 16))
            else: self.gp(i, 0)
        self.assertEqual(len([e for e in RAW['msrs'] if e['index'].startswith('0x2') and 'MTRR' in e['name']]), 16 + 11 + 1)

    def test_canonical(self):
        bad, good = 0x0000800000000000, 0xFFFF800000000000
        for idx in (0xC0000100, 0xC0000101, 0xC0000102, 0xC0000082, 0x175, 0x176):      # SDM WRMSR canonical list
            self.gp(idx, bad); self.ok(idx, good); self.ok(idx, 0x00007fffffffffff)
        self.ok(0xC0000083, bad)             # CSTAR: no canonical rule in CPU 9/16
        self.ok(0xC0000081, bad)             # STAR holds selectors

    def test_efer(self):
        self.ok(0xC0000080, 0x500); self.ok(0xC0000080, 0xd01)
        self.gp(0xC0000080, 0x502); self.gp(0xC0000080, 1 << 14); self.gp(0xC0000080, 1 << 32)
        self.gp(0xC0000080, 0xc00, cr0=0x80010011, efer=0xd00)      # LME cleared with paging on (CPU 10)
        self.ok(0xC0000080, 0xd01, cr0=0x80010011, efer=0xd00)      # SCE change only
        self.ok(0xC0000080, 0xd00 ^ 0x100, cr0=0x11, efer=0xd00)    # paging off: LME may change

    def test_tsc_aux_and_ucode(self):
        self.ok(0xC0000103, 0xFFFFFFFF); self.gp(0xC0000103, 1 << 32)
        self.ok(0x8b, 0); self.ok(0x8b, 1 << 32); self.gp(0x8b, 1)
        self.gp(0x17, 0); self.gp(0xfe, 0)

    def test_misc_enable(self):
        for v in (0x1801, 0x401801, 0x1800, 0x1881):
            self.ok(0x1a0, v)
        for bit in (1, 3, 6, 8, 16, 18, 23, 34, 38, 63):
            self.gp(0x1a0, 0x1801 | 1 << bit)
        self.assertEqual(P.misc_enable_after_write(0), 0x1800)          # bits 11/12 fixed 1, bit 0 cleared
        self.assertEqual(P.misc_enable_after_write(0x401881), 0x401801) # status bit 7 reads 0

    def test_memory_types(self):
        self.assertEqual(P.msr(0x277)['reset'], '0x7040600070406')
        self.ok(0x277, 0x0007040600070406); self.ok(0x277, 0x0101010101010101)
        for v in (2, 3, 8, 0xff):
            self.gp(0x277, v << 24 | 6)
        self.ok(0x2ff, 0xc06); self.ok(0x2ff, 0); self.gp(0x2ff, 0x206); self.gp(0x2ff, 0xc02); self.gp(0x2ff, 1 << 12)
        self.ok(0x200, 0x12345000 | 6); self.gp(0x200, 0x12345000 | 2); self.gp(0x200, 0x100 | 6); self.gp(0x200, 1 << 40 | 6)
        self.ok(0x201, 0xFFF00800); self.gp(0x201, 0x400); self.gp(0x201, 1 << 40)
        self.ok(0x250, 0x0606060606060606); self.gp(0x250, 0x0606060606060206); self.gp(0x26f, 0x0300000000000000)
        self.assertEqual(int(P.msr(0xfe)['reset'], 16), 0x508)          # VCNT 8, FIX, WC

    def test_apic_base(self):
        self.ok(0x1b, 0xfee00900 & ~0x100); self.ok(0x1b, 0xfee00800 | 1 << 10)
        self.gp(0x1b, 0xfee00000 | 1 << 10)                              # x2APIC without global enable
        self.gp(0x1b, 0xfee00800 | 1 << 9); self.gp(0x1b, 1 << 40 | 1 << 11)

    def test_x2apic_is_the_lapic_owners(self):
        self.assertIsNotNone(P.msr(0x808))
        self.assertRaises(ValueError, P.msr_read_ok, 0x808)


class Consistency(unittest.TestCase):
    """The validator must actually fail when the profile contradicts itself."""

    def mutate(self, fn):
        d = copy.deepcopy(RAW); fn(d)
        return cp.Profile(d).problems()

    def leaf(self, d, leaf, sub=None):
        return next(e for e in d['cpuid'] if int(e['leaf'], 16) == leaf and e['subleaf'] == sub)

    def test_clean(self):
        self.assertEqual(P.problems(), [])

    def test_avx_needs_xcr0_bit2(self):
        def f(d): self.leaf(d, 0xD, 0)['eax'] = '0x3'
        self.assertTrue(any('XCR0' in m or 'EAX' in m for m in self.mutate(f)))
        def g(d): d['control']['xcr0']['supported_mask'] = '0x5'
        self.assertTrue(any('XCR0' in m for m in self.mutate(g)))

    def test_cr4_bit_without_feature(self):
        def f(d): d['control']['cr4']['bits']['LA57']['valid'] = True
        self.assertTrue(any('LA57' in m for m in self.mutate(f)))
        def h(d): self.leaf(d, 7, 0)['ecx'] = '0x0'                                             # UMIP off, CR4.UMIP still valid
        self.assertTrue(any('UMIP' in m for m in self.mutate(h)))
        def g(d): self.leaf(d, 1)['ecx'] = hex(int(self.leaf(d, 1)['ecx'], 16) & ~(1 << 26))   # XSAVE off, OSXSAVE still valid
        self.assertTrue(any('OSXSAVE' in m for m in self.mutate(g)))

    def test_feature_without_msr(self):
        def f(d): d['msrs'] = [m for m in d['msrs'] if m['index'] != '0xc0000103']
        self.assertTrue(any('RDTSCP' in m for m in self.mutate(f)))
        def g(d): self.leaf(d, 1)['ecx'] = hex(int(self.leaf(d, 1)['ecx'], 16) | 1 << 24)      # TSC-deadline advertised
        self.assertTrue(any('TSC_DEADLINE' in m for m in self.mutate(g)))

    def test_unnamed_or_misdescribed_bit(self):
        def f(d): self.leaf(d, 7, 0)['ebx'] = hex(int(self.leaf(d, 7, 0)['ebx'], 16) | 1 << 20)   # SMAP set, field says clear
        self.assertTrue(any('SMAP' in m for m in self.mutate(f)))

    def test_kernel_site_would_fault(self):
        def f(d): d['absent_msrs'].append({'index': '0xc0000103', 'name': 'x'}); d['msrs'] = [m for m in d['msrs'] if m['index'] != '0xc0000103']
        self.assertTrue(any('0xc0000103' in m for m in self.mutate(f)))

    def test_every_unconditional_unsafe_kernel_site_is_a_present_msr(self):
        sites = [s for s in RAW['kernel_msr_sites'] if not s['safe'] and s['gate'] is None]
        self.assertGreaterEqual(len(sites), 15)
        for s in sites: self.assertIsNotNone(P.msr(int(s['msr'], 16)), s)

    def test_flags_cover_the_requested_features(self):
        slugs = {f['slug'] for f in RAW['census_flags']}
        for want in ('bmi1-bmi2-lzcnt-tzcnt', 'cet-shadow-stack', 'rdseed', 'smap-clac-stac', 'popcnt', 'rdtscp-tsc-aux', 'invpcid-pcid'):
            self.assertIn(want, slugs)

    def test_mtrr_initial_is_the_owners_choice(self):
        m = RAW['parameters']['mtrr_initial']
        self.assertEqual(m['selected'], 'enabled')                       # owner decision Oct 28
        self.assertEqual(set(m['choices']), {'disabled', 'enabled'})
        self.assertIn('0xc06', P.mtrr_initial('enabled')['IA32_MTRR_DEF_TYPE'])

    def test_mtrr_initial_matches_the_m69_map(self):
        st = P.mtrr_state()
        mt = lambda a: P.memory_type(st, a)
        WB, UC = 6, 0
        # M69 table: RAM 0x1000..0xa0000, 0x1000000..L (L = 2 GiB), optional high RAM; holes 0xa0000..0x100000, L..4 GiB
        for a in (0, 0x1000, 0x9ffff, 0x100000, 0x200000, 0x600000, 0x7ffffff, 0x1000000, 0x7fffffff, 0x100000000, 0x200000000):
            self.assertEqual(mt(a), WB, hex(a))
        for a in (0xa0000, 0xbffff, 0xc0000, 0xfffff, 0x80000000, 0xf0000000, 0xf0002fff, 0xfec00000, 0xfee00000, 0xffffffff):
            self.assertEqual(mt(a), UC, hex(a))                         # VGA/legacy hole, virtio-MMIO, IOAPIC, LAPIC
        self.assertEqual(P.memory_type({}, 0x1000), UC)                  # MTRRs disabled: UC (SDM 11.11.2.1)

    def test_mtrr_initial_for_other_ram_limits(self):
        for L in (1 << 30, 3 << 30, 0xC0000000, 0x70000000):               # configurable 1..3 GiB (M69)
            st = P.mtrr_state(L)
            self.assertLessEqual(len([k for k in st if 0x200 <= k < 0x210 and k % 2 == 0]), 3)
            for a in (0x1000000, L - 1): self.assertEqual(P.memory_type(st, a), 6, hex(a))
            for a in (L, 0xf0000000, 0xfee00000, 0xffffffff): self.assertEqual(P.memory_type(st, a), 0, (hex(L), hex(a)))
            for k, v in st.items(): self.assertTrue(P.msr_write_ok(k, v), hex(k))
        self.assertEqual(cp.uc_pairs(1 << 30, 1 << 32), [(1 << 30, 1 << 30), (2 << 30, 2 << 30)])

    def test_mtrr_initial_follows_every_ram_size(self):
        """M2 addendum: for guest RAM of every 2 MiB multiple to 3 GiB (M1) the state fits IA32_MTRRCAP.VCNT pairs, WRMSR
        accepts it, RAM is WB and the rest below 4 GiB UC (every 2 MiB block at 1, 2 and 3 GiB; the edges at the others)."""
        WB, UC, MiB = 6, 0, 1 << 20
        for L in range(2 * MiB, (3 << 30) + 1, 2 * MiB):
            st = P.mtrr_state(L)
            self.assertLessEqual(len([k for k in st if 0x200 <= k < 0x210 and k % 2 == 0]), 8, hex(L))
            for k, v in st.items(): self.assertTrue(P.msr_write_ok(k, v), (hex(L), hex(k)))
            full = L in (1 << 30, 2 << 30, 3 << 30)
            blocks = range(0, 1 << 32, 2 * MiB) if full else {0, L - 2 * MiB, L, (L + (1 << 32)) // 2 & ~(2 * MiB - 1), (1 << 32) - 2 * MiB}
            for a in blocks:
                for x in {max(a, MiB), a + 2 * MiB - 0x1000}:
                    self.assertEqual(P.memory_type(st, x), WB if x < L else UC, (hex(L), hex(x)))
            for a in (0x1000, 0x9f000, 0xa0000, 0xff000, 0xfec00000, 0xfee00000):
                self.assertEqual(P.memory_type(st, a), WB if a < 0xa0000 else UC, (hex(L), hex(a)))


class Catalogue(unittest.TestCase):
    """The guest feature catalogue (cpu-features plan sec. 2.1): every validator rule fires on a mutated profile."""

    @staticmethod
    def field(d, name):
        for e in d['cpuid']:
            for r, fs in e.get('fields', {}).items():
                for b, f in fs.items():
                    if f['name'] == name: return e, r, b, f

    def mutate(self, name, **kw):
        """Problems after replacing keys of feature `name`'s entry (a value None removes the key)."""
        d = copy.deepcopy(RAW)
        f = self.field(d, name)[3]
        for k, v in kw.items():
            if v is None: f.pop(k, None)
            else: f[k] = v
        return cp.Profile(d).problems()

    def clear(self, name):
        """Problems after the feature is clear in both its word and its entry."""
        d = copy.deepcopy(RAW)
        e, r, b, f = self.field(d, name)
        f['state'] = 'clear'
        e[r] = hex(int(e[r], 16) & ~(1 << int(b)))
        return cp.Profile(d).problems()

    def fires(self, problems, *words):
        self.assertTrue(any(all(w in m for w in words) for m in problems), (words, problems))

    def test_profile_is_core(self):
        feats = P.features()
        adv = [f[0] for f in feats.values() if f[0]['state'] == 'advertised']
        self.assertGreater(len(adv), 40)
        for f in adv: self.assertTrue(P.core(f), f['name'])          # every advertised feature is core
        self.assertTrue(cp.FLOOR <= cp.ARM_FEATURES)
        self.assertEqual({n for n in cp.V3} - set(feats), set())

    def test_candidates_classify_themselves(self):
        feats = {n: dict(f[0], built=True) for n, f in P.features().items()}
        for n in ('VAES', 'VPCLMULQDQ', 'AVX_VNNI'):
            self.assertTrue(P.core(feats[n]), n)   # AES, PMULL: in the floor; AVX-VNNI needs no Arm feature (FEX has a plain-SIMD fallback)
            self.assertTrue(P.features()[n][0]['built'], n)
            self.assertEqual(P.features()[n][0]['state'], 'advertised', n)
        self.assertFalse(P.core(feats['WAITPKG']))                                          # WFxT is above the floor: optional
        self.assertFalse(P.features()['WAITPKG'][0]['built'])
        self.assertEqual(P.features()['AVX_VNNI'][0]['sub'], 1)
        self.assertEqual(P.cpuid(7, 1), (bitset(4), 0, 0, 0))

    def test_requires_not_advertised(self):
        self.fires(self.mutate('AES', requires=['GFNI']), 'AES', 'requires GFNI', 'not advertised')
        self.fires(self.clear('XSAVE'), 'AVX', 'requires XSAVE', 'not advertised')

    def test_state_is_one_of_the_three(self):
        self.fires(self.mutate('VAES', state='not-built'), 'VAES', "state 'not-built'")

    def test_catalogue_host_data(self):
        f = P.features()
        self.assertEqual(f['AVX_VNNI'][0]['host'], {'speed': ['i8mm', 'dotprod']})
        for n in ('CX8', 'CX16'): self.assertEqual(f[n][0]['host']['required'], ['atomics_lse'])
        for n in ('SSE', 'FPU'): self.assertIn('flagm2', f[n][0]['host']['speed'])

    def test_requires_unknown_feature(self):
        self.fires(self.mutate('AES', requires=['NOPE']), 'AES', "requires 'NOPE'")

    def test_not_built_but_advertised(self):
        self.fires(self.mutate('SHA', built=False), 'SHA', 'advertised but not built')

    def test_v3_not_advertised(self):
        self.fires(self.clear('CX16'), 'x86-64-v3 feature CX16 is not advertised')

    def test_v3_made_non_core_by_an_arm_feature_above_the_floor(self):
        self.fires(self.mutate('AVX', host={'required': ['ecv']}), 'AVX', 'not core', 'ecv')
        self.fires(self.mutate('AVX', host={'required': [['i8mm', 'ecv']]}), 'AVX', 'not core')    # any-of group, none in the floor
        self.assertEqual([m for m in self.mutate('AVX', host={'required': [['i8mm', 'dotprod']]}) if 'AVX' in m], [])

    def test_unknown_arm_feature(self):
        self.fires(self.mutate('AES', host={'required': ['aes_typo']}), 'AES', 'aes_typo', 'not an fexc Arm feature')

    def test_optional_layout_feature(self):
        self.fires(self.mutate('MPX', built=True, host={'required': ['wfxt']}), 'MPX', 'optional layout')
        self.fires(self.mutate('MPX', built=True), 'MPX', 'built and core but not advertised')   # a built core feature is advertised

    def test_built_optional_feature_is_refused_until_the_mask_exists(self):
        self.fires(self.mutate('WAITPKG', built=True), 'WAITPKG', 'host-derived mask (chunk 5)')
        self.assertEqual([m for m in P.problems() if 'WAITPKG' in m], [])             # not built: allowed

    def test_remote_key_needs_the_subleaf_to_have_no_entry(self):
        d = copy.deepcopy(RAW)
        l7_0 = next(e for e in d['cpuid'] if e['leaf'] == '0x7' and e['subleaf'] == 0)
        l7_1 = next(e for e in d['cpuid'] if e['leaf'] == '0x7' and e['subleaf'] == 1)
        l7_0['fields']['1.eax'] = l7_1['fields'].pop('eax')
        self.fires(cp.Profile(d).problems(), 'AVX_VNNI', 'move it there')

    def test_unknown_gate_consumer(self):
        self.fires(self.mutate('AES', gates=['kernel']), 'AES', "gates names 'kernel'")

    def test_leaf7_max_subleaf(self):
        d = copy.deepcopy(RAW)
        next(e for e in d['cpuid'] if e['leaf'] == '0x7' and e['subleaf'] == 0)['eax'] = '0x2'
        self.fires(cp.Profile(d).problems(), 'leaf 7 max subleaf')
        d = copy.deepcopy(RAW)                    # AVX-VNNI advertised without leaf 7's EAX saying subleaf 1 exists
        next(e for e in d['cpuid'] if e['leaf'] == '0x7' and e['subleaf'] == 0)['eax'] = '0x0'
        self.fires(cp.Profile(d).problems(), 'leaf 7 max subleaf')

    def test_msr_listed_under_a_clear_feature_is_defined(self):
        self.fires(self.mutate('TSC_ADJUST', msrs=['0x10a']), 'TSC_ADJUST', 'clear but MSR 0x10a present')

    def test_msr_listed_under_an_advertised_feature_is_missing(self):
        self.fires(self.mutate('RDTSCP', msrs=['0x6e0']), 'RDTSCP', 'MSR 0x6e0 missing')

    def test_cr4_listing_follows_the_control_gates(self):
        self.fires(self.mutate('UMIP', cr4=None), 'CR4.UMIP')
        self.fires(self.mutate('UMIP', cr4=['SMEP']), 'cr4 SMEP is not gated on it')

    def test_subleaf_follows_where_the_feature_lives(self):
        self.fires(self.mutate('AVX_VNNI', subleaf=0), 'AVX_VNNI', 'subleaf')

    # ---- exceptions (plan sec. 2.1): every built feature names its SDM exception class and the tests that cover it --------
    def test_exceptions_are_present_on_every_built_feature(self):
        built = [f[0] for f in P.features().values() if f[0]['built']]
        self.assertGreater(len(built), 50)
        for f in built:
            self.assertIn('exceptions', f, f['name'])
            self.assertIsInstance(f['simd_fp'], bool, f['name'])
            for t in f.get('tests', []): self.assertTrue((cp.ROOT / t).is_file(), (f['name'], t))
        self.assertEqual(P.features()['AVX_VNNI'][0]['exceptions'], ['VEX Type 4'])    # the plan's worked example, not built yet

    def test_built_without_exceptions(self):
        self.fires(self.mutate('SHA', exceptions=None), 'SHA', 'built but has no `exceptions`')
        self.fires(self.mutate('SHA', simd_fp=None), 'SHA', '`simd_fp` is not true or false')

    def test_exception_classes_are_a_closed_vocabulary(self):
        self.fires(self.mutate('SHA', exceptions=['SSE Type 99x']), 'SHA', 'exceptions')
        for t in ('SSE Type 6', 'SSE Type 8', 'SSE Type 11'): self.fires(self.mutate('SHA', exceptions=[t]), 'SHA', 'exceptions')   # VEX-only classes
        self.assertEqual([m for m in self.mutate('SHA', exceptions=['VEX Type 6']) if 'SHA' in m], [])
        self.fires(self.mutate('SHA', exceptions=[]), 'SHA', 'exceptions')
        self.fires(self.mutate('SHA', exceptions='SSE Type 4'), 'SHA', 'exceptions')
        self.fires(self.mutate('SHA', exceptions=['none', 'GP']), 'SHA', '`none` with other classes')
        self.assertEqual([m for m in self.mutate('SHA', exceptions=['SSE Type 4', 'GP']) if 'SHA' in m], [])

    def test_built_feature_lists_its_fault_tests(self):
        self.fires(self.mutate('SHA', tests=[]), 'SHA', 'lists no fault tests')
        self.assertEqual([m for m in self.mutate('SHA', tests=[], test_gap='none exercises it') if 'SHA' in m], [])   # a stated gap
        self.fires(self.mutate('SHA', test_gap='x'), 'SHA', 'test_gap')                                          # not beside tests
        self.fires(self.mutate('SHA', tests=['tools/run_nonesuch.py']), 'SHA', 'existing files')
        self.assertEqual([m for m in self.mutate('X2APIC', tests=[]) if 'X2APIC' in m], [])      # `none`: no instruction of its own

    def test_simd_fp_needs_an_xm_test(self):
        self.fires(self.mutate('SSE', tests=['tests/faults/run_i6_faults.py']), 'SSE', 'simd_fp but no #XM-covering test')
        self.fires(self.mutate('SHA', simd_fp=True), 'SHA', 'simd_fp but no #XM-covering test')
        self.fires(self.mutate('CMOV', simd_fp=True, tests=['tests/faults/run_i5c.py']), 'CMOV', 'simd_fp but no SSE or VEX')
        self.assertEqual([m for m in self.mutate('SSE', tests=['tests/faults/run_i5c.py']) if 'SSE' in m], [])

    def test_baseline_is_for_advertised_features(self):
        self.fires(self.mutate('MONITOR', baseline=True), 'MONITOR', 'baseline')
        self.fires(self.mutate('NX', baseline=1), 'NX', 'baseline')

    def test_generated_lists(self):
        self.assertEqual(P.startup_names(), ['adx', 'aes', 'avx_vnni', 'cldemote', 'clflushopt', 'clwb', 'fsgsbase', 'invpcid', 'pcid', 'pclmulqdq',
                                            'prefetchw', 'rdpid', 'rdrand', 'rdseed', 'rdtscp', 'sha', 'smep', 'umip', 'vaes', 'vpclmulqdq',
                                            'xsavec', 'xsaveopt'])
        self.assertEqual(P.host_required(), ['aes', 'atomics_lse', 'crc32', 'pmull128', 'sha'])     # built features only: not wfxt
        self.assertEqual({f['name'] for f in P.gated('resident')}, set())


if __name__ == '__main__':
    unittest.main()
