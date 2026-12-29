"""Structural checks of the fexc native compiler output.

Run: python3 -m unittest tools/fexc/test_fexc.py   (or python3 tools/fexc/test_fexc.py)
The binary is taken from $FEXC (default: the retained C1b build); the whole file
is skipped when it is missing. Only structure is asserted, except for one
old-vs-native identity check against a pinned I4-V producer body.
"""
import json
import os
import re
import subprocess
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1])); from raw_root import RAW_ROOT  # noqa: E402
FEXC = os.environ.get('FEXC', str(RAW_ROOT / 'fexc-native-20261026-01/series20/obj/fexc'))
HERE = Path(__file__).resolve().parent

# (name, x86 hex, rip, bitness, decoded instructions, expected end reason)
INPUTS = [
    ('xor17', '660fefc14801d1488b030f94c2f30f7f07', 0x102000, 64, 5, 'end_of_input'),
    ('xor17-high', '660fefc14801d1488b030f94c2f30f7f07', 0xffff800000102000, 64, 5, 'end_of_input'),
    ('stack20', '68bbbcbdbe6668525166686261488b42f88b5af4', 0x102000, 64, 5, 'end_of_input'),
    ('moffs37-32', 'ba00001000b8420000008902b8ffffffffa10000100089c2b8ffffffff66a10000100089c1', 0x102000, 32, 9, 'end_of_input'),
    ('rip-relative', '488d0500000000', 0x102000, 64, 1, 'end_of_input'),
    ('rip-relative-high', '488d0500000000', 0xffff800000102000, 64, 1, 'end_of_input'),
    ('fence', '0f58c14801d10faee89f0f90c048890f66894708f30f7f47100fae5f20', 0x100000, 64, 9, 'end_of_input'),
    ('jmp', '90e9fbffffff', 0x102000, 64, 2, 'block_ending_instruction'),
]


def run(hexs, rip, bitness, *extra):
    r = subprocess.run([FEXC, '--hex', hexs, '--rip', hex(rip), '--bitness', str(bitness), *extra],
                       capture_output=True, text=True, timeout=120)
    return json.loads(r.stdout), r.returncode


def body(d):
    code = d['code']
    raw = bytes.fromhex(code['hex'])
    entry = code['layout']['entries'][0]
    return raw[entry['body_native_offset']:code['layout']['end_marker_offset']]


@unittest.skipUnless(os.access(FEXC, os.X_OK), f'fexc binary not built or not executable: {FEXC} (set $FEXC or run tools/fexc/build.sh)')
class FexcStructure(unittest.TestCase):
    def check(self, name, hexs, rip, bitness, count, reason):
        d, rc = run(hexs, rip, bitness)
        self.assertEqual(rc, 0, name)
        self.assertEqual(d['format'], 'natemu-fexc-v2')
        self.assertEqual(d['status'], 'ok', name)
        code, layout = d['code'], d['code']['layout']
        raw = bytes.fromhex(code['hex'])
        self.assertTrue(raw, name)
        self.assertEqual(len(raw), code['size'])
        self.assertEqual(code['size'] % code['alignment'], 0)
        # layout offsets lie inside the block and in order
        begin, end = layout['code_region_begin'], layout['code_region_end']
        self.assertLessEqual(layout['header']['offset'] + layout['header']['size'], begin)
        self.assertLessEqual(begin, end)
        self.assertLessEqual(end, code['size'])
        entries = layout['entries']
        self.assertTrue(entries)
        for e in entries:
            self.assertTrue(begin <= e['entry_native_offset'] < e['body_native_offset'] <= end, name)
        self.assertTrue(begin <= layout['end_marker_offset'] < end)
        self.assertGreaterEqual(layout['end_marker_offset'], entries[0]['body_native_offset'])
        self.assertEqual(raw[layout['end_marker_offset']:layout['end_marker_offset'] + 4], bytes.fromhex('0f420000'))  # udf #0x420f
        tail = layout['tail']
        self.assertEqual(tail['offset'], end)
        self.assertLessEqual(tail['offset'] + tail['size'], code['size'])
        # relocations lie inside the block, do not overlap, and their slots are zeroed
        spans = []
        for r in code['relocations']:
            size = r['size'] or 4  # guest_rip_move has no fixed size; at least one instruction
            self.assertTrue(0 <= r['offset'] and r['offset'] + size <= code['size'], (name, r))
            spans.append((r['offset'], r['offset'] + size))
            if r['size']:
                self.assertEqual(raw[r['offset']:r['offset'] + r['size']], bytes(r['size']), (name, r))
                self.assertIn('emitted_value', r)
            if r['kind'] == 'guest_rip_literal':
                self.assertEqual(r['size'], 8)
        spans.sort()
        for a, b in zip(spans, spans[1:]):
            self.assertLessEqual(a[1], b[0], (name, 'overlapping relocations'))
        # PC table: native offsets monotone and inside the code region, guest offsets inside the input
        pcs = d['pc_table']['entries']
        self.assertTrue(pcs)
        native = [p['native_offset'] for p in pcs]
        self.assertEqual(native, sorted(native))
        for p in pcs:
            self.assertTrue(begin <= p['native_offset'] < end, (name, p))
            self.assertTrue(0 <= p['guest_offset'] <= len(hexs) // 2, (name, p))  # == length: trailing exit entry
        # guest side
        g = d['guest']
        self.assertEqual(g['instructions_translated'], count, name)
        translated = [i for i in g['instructions'] if i['translated']]
        self.assertEqual(len(translated), count)
        self.assertEqual(sum(i['size'] for i in translated), g['bytes_translated'])
        self.assertEqual(g['end']['reason'], reason, name)
        self.assertEqual(int(g['end']['rip'], 16), rip + g['bytes_translated'])
        if reason == 'end_of_input':
            self.assertEqual(g['bytes_translated'], len(hexs) // 2)
        return d

    def test_structure(self):
        for case in INPUTS:
            with self.subTest(case[0]):
                self.check(*case)

    def test_max_instructions(self):
        d, rc = run(INPUTS[0][1], 0x102000, 64, '--max-insts', '2')
        self.assertEqual(rc, 0)
        self.assertEqual(d['guest']['instructions_translated'], 2)
        self.assertEqual(d['guest']['end']['reason'], 'max_instructions')

    def test_rip_moves_with_input(self):
        low = self.check(*INPUTS[0])
        high = self.check(*INPUTS[1])
        lit = lambda d: sorted(r['guest_rip'] for r in d['code']['relocations'] if r['kind'] == 'guest_rip_literal')
        self.assertEqual(lit(low), sorted(['0x102000', '0x102011']))
        self.assertEqual(lit(high), sorted(['0xffff800000102000', '0xffff800000102011']))

    def test_partial_decode_reports_failure(self):
        d, rc = run('48', 0x102000, 64)  # REX prefix alone
        self.assertEqual(rc, 1)
        self.assertEqual(d['status'], 'no_instructions_translated')
        self.assertEqual(d['guest']['instructions_translated'], 0)
        self.assertEqual(d['guest']['end']['reason'], 'partial_decode')

    def test_bad_arguments(self):
        r = subprocess.run([FEXC, '--hex', 'zz', '--rip', '0x1000'], capture_output=True, text=True, timeout=60)
        self.assertEqual(r.returncode, 2)

    def test_old_producer_identity(self):
        """One pinned I4-V body (same FEX commit, TSO, no SVE/LRCPC, LSE on) must be reproduced exactly."""
        CASES = json.loads((HERE / 'producer_bodies.json').read_text())['cases']
        self.assertEqual(CASES['fex_order_sb']['bitness'], 64)
        # Site recording, the dense PC table and the feature profile must not change emitted code: every pinned body
        # with a recorded bitness, at two RIPs for the 64-bit ones.
        for name, case in CASES.items():
            if 'bitness' not in case:
                continue
            for rip in ((0x102000, 0xffff800000102000) if case['bitness'] == 64 else (0x1000,)):  # bodies are RIP independent
                with self.subTest(name, rip=hex(rip)):
                    d, rc = run(case['source'], rip, case['bitness'], '--max-insts', str(case['instructions']))
                    self.assertEqual(rc, 0)
                    self.assertEqual(body(d).hex(), case['body'])

    def test_sites(self):
        """Exact sites for hand-checked single instructions (x86 bytes assembled by hand; registers per the SRA map)."""
        def sites(hexs, n=1):
            d, rc = run(hexs, 0x102000, 64, '--max-insts', str(n))
            self.assertEqual(rc, 0)
            return d['sites']
        [s] = sites('8b06')  # mov eax, [rsi]
        self.assertEqual((s['kind'], s['width'], s['intent'], s['rmw'], s['segment'], s['base_reg'], s['index_reg'], s['writeback'],
                          s['guest_offset'], s['ordering'], s['nzcv'], s['completed_effects']),
                         ('load', 4, 'read', 'none', 'ds', 10, None, 'none', 0, 'acquire', 'pstate', 'unverified'))
        [s] = sites('8906')  # mov [rsi], eax
        self.assertEqual((s['kind'], s['width'], s['intent'], s['rmw'], s['data_regs'], s['ordering']), ('store', 4, 'write', 'none', [4], 'release'))
        ld, st = sites('0106')  # add [rsi], eax: read-modify-write
        self.assertEqual((ld['kind'], ld['rmw'], ld['intent'], st['kind'], st['rmw'], st['intent']), ('load', 'load', 'write', 'store', 'store', 'write'))
        self.assertEqual(ld['guest_offset'], st['guest_offset'])
        self.assertLess(ld['native_offset'], st['native_offset'])
        [s] = sites('50')  # push rax
        self.assertEqual((s['kind'], s['width'], s['segment'], s['base_reg'], s['writeback'], s['writeback_delta']), ('push', 8, 'ss', 8, 'pre', -8))
        [s] = sites('5b')  # pop rbx
        self.assertEqual((s['kind'], s['width'], s['segment'], s['base_reg'], s['writeback'], s['writeback_delta'], s['data_regs']), ('pop', 8, 'ss', 8, 'post', 8, [6]))
        [s] = sites('488b4508')  # mov rax, [rbp+8]: RBP-based operand uses SS
        self.assertEqual((s['kind'], s['width'], s['segment']), ('load', 8, 'ss'))
        self.assertEqual(sites('4801d8'), [])  # add rax, rbx: no memory

    def test_sites_in_structure(self):
        for name, hexs, rip, bitness, count, reason in INPUTS:
            with self.subTest(name):
                d = self.check(name, hexs, rip, bitness, count, reason)
                begin, end = d['code']['layout']['code_region_begin'], d['code']['layout']['code_region_end']
                offsets = [s['native_offset'] for s in d['sites']]
                self.assertEqual(offsets, sorted(set(offsets)))
                insn_offsets = {i['offset'] for i in d['guest']['instructions'] if i['translated']}
                for s in d['sites']:
                    self.assertTrue(begin <= s['native_offset'] < end and s['native_offset'] % 4 == 0)
                    self.assertIn(s['guest_offset'], insn_offsets)
                    self.assertTrue(s['located'])
                for e in d['pc_table']['entries']:
                    self.assertIn(e['cf_inverted'], (True, False, None))

    def test_config_option(self):
        # --config sets any FEX config option: X87ReducedPrecision changes the x87 code (fld/fadd), is echoed, and bad names are refused
        base, _ = run('d9c0d8c1', 0x102000, 64)
        red, rc = run('d9c0d8c1', 0x102000, 64, '--config', 'FEX_X87REDUCEDPRECISION=1')
        self.assertEqual(rc, 0)
        self.assertNotEqual(base['code']['hex'], red['code']['hex'])
        self.assertEqual(red['settings']['config'], {'FEX_X87REDUCEDPRECISION': '1'})
        self.assertNotIn('config', base['settings'])
        r = subprocess.run([FEXC, '--hex', '90', '--rip', '0x1000', '--config', 'NOSUCHOPTION=1'], capture_output=True, text=True)
        self.assertEqual(r.returncode, 2)

    def test_object_file(self):
        import struct, tempfile
        with tempfile.TemporaryDirectory() as tmp:
            o = Path(tmp) / 'o.bin'
            d, rc = run('0106', 0x102000, 64, '--object', str(o))
            self.assertEqual(rc, 0)
            f = o.read_bytes()
            magic, version, hsize, total, bitness, rip = struct.unpack_from('<8sIIIIQ', f, 0)
            self.assertEqual((magic, version, hsize, total, bitness, rip), (b'NFXOBJ\0\x01', 6, 128, len(f), 64, 0x102000))
            sys.path.insert(0, str(HERE))
            import fexc_compile
            obj = fexc_compile.read_object(o)
            self.assertEqual(fexc_compile.object_vs_json(obj, d), [])   # profile, settings, end reason, feature profile, counts
            self.assertEqual((obj['profile'], obj['settings']), (0, 1 | 4 | 8))   # default profile: TSO, dense PC, end marker
            self.assertEqual(obj['pre_nzcv'], 0xFFFFFFFF)   # default profile: no saved-NZCV sites
            self.assertTrue(all(s[24] == 1 for s in obj['sites']))
            code_off, code_size, body, marker, region, spill = struct.unpack_from('<6I', f, 40)
            soff, scount = struct.unpack_from('<II', f, 64)
            self.assertEqual(f[code_off:code_off + code_size].hex(), d['code']['hex'])
            self.assertEqual(scount, len(d['sites']))
            self.assertEqual(struct.unpack_from('<I', f, soff)[0], d['sites'][0]['native_offset'])


def run_region_bytes(page_bytes, rip, *extra):
    import tempfile
    with tempfile.TemporaryDirectory() as tmp:
        p = Path(tmp) / 'page.bin'
        o = Path(tmp) / 'out.nfx'
        p.write_bytes(page_bytes)
        r = subprocess.run(
            [FEXC, '--file', str(p), '--rip', hex(rip), '--bitness', '64',
             '--profile', 'slice1', '--region', '--object', str(o), *extra],
            capture_output=True, text=True, timeout=120,
        )
        d = json.loads(r.stdout) if r.stdout.strip() else {}
        obj_bytes = o.read_bytes() if o.exists() else None
        return d, r.returncode, obj_bytes


def words_in(code_hex, end):
    raw = bytes.fromhex(code_hex)
    return [int.from_bytes(raw[o:o + 4], 'little') for o in range(0, end, 4)]


@unittest.skipUnless(os.access(FEXC, os.X_OK), f'fexc binary not built or not executable: {FEXC} (set $FEXC or run tools/fexc/build.sh)')
class FexcRegionVariantC(unittest.TestCase):
    def test_zstd_loop_diamond_h_lt_a_and_top_canonical_page(self):
        import struct, tempfile
        sys.path.insert(0, str(HERE))
        import fexc_compile
        # H at 0x10 < A at 0x40: loop with internal diamond + two RETs + RSP/RBP SEG_SS + MMIO loads.
        page = bytearray(b'\x90' * 4096)
        # 0x10 (H): movzx eax, byte [rdi]; add rdi, 1; test eax, eax; je 0x20
        # 0x1b:     add rdx, rax; jmp 0x24
        # 0x20:     add rdx, 1
        # 0x24:     cmp rdi, rsi; jb 0x10; ret
        h_code = bytes.fromhex('0fb6074883c70185c074054801c2eb044883c2014839f772e7c3')
        page[0x10:0x10 + len(h_code)] = h_code
        # 0x40 (A): mov rax, [rsp+8]; mov r8, [rbp-8]; mov ecx, [rdi]; cmp rdi, rsi; jb 0x10; ret
        # offsets: 0x40 (+5) -> 0x45 (+4) -> 0x49 (+2) -> 0x4b (+3) -> 0x4e (72 c0: 0x50 - 0x40 = 0x10!) -> 0x50: c3
        a_code = bytes.fromhex('488b4424084c8b45f88b0f4839f772c0c3')
        page[0x40:0x40 + len(a_code)] = a_code

        for rip in (0x100040, 0xfffffffffffff040):
            d, rc, obj_bytes = run_region_bytes(bytes(page), rip)
            self.assertEqual(rc, 0, (hex(rip), d))
            self.assertEqual(d['status'], 'ok')
            self.assertIsNotNone(obj_bytes)

            # Verify NFXOBJ v6 binary header and RegionStop table.
            with tempfile.TemporaryDirectory() as tmp:
                op = Path(tmp) / 'r.nfx'
                op.write_bytes(obj_bytes)
                obj = fexc_compile.read_object(op)
            self.assertEqual(obj['version'], 6)
            self.assertEqual(obj['settings'] & 16, 16)
            self.assertEqual(obj['span_lo'], 0x10)
            self.assertEqual(obj['gbytes'], (0x40 + len(a_code)) - 0x10)
            self.assertEqual(obj['spill'], 0)
            self.assertEqual(len(obj['stops']), 1)
            stop_native, stop_guest = obj['stops'][0]
            self.assertGreater(stop_native, 4)
            self.assertEqual(stop_guest, 0x10)

            # Stage 2 Variant C (B1/S1): +4 entry NOP is always emitted in region mode, and every canonical stop
            # emits an unconditional NOP at `stop_native >= 8` (> ENTRY_OFFSET).
            w = words_in(d['code']['hex'], d['code']['layout']['code_region_end'])
            self.assertEqual(w[1], 0xd503201f)
            self.assertGreaterEqual(stop_native, 8)
            self.assertEqual(w[stop_native // 4], 0xd503201f)

            # Verify SEG_SS on RSP/RBP loads and MMIO records attached via FexcGuestBase().
            by_goff = {s['guest_offset']: s for s in d['sites'] if s['kind'] == 'load'}
            self.assertEqual(by_goff[0x40]['segment'], 'ss')
            self.assertIsNotNone(by_goff[0x40].get('mmio'))
            self.assertEqual(by_goff[0x45]['segment'], 'ss')
            self.assertIsNotNone(by_goff[0x45].get('mmio'))
            self.assertEqual(by_goff[0x49]['segment'], 'ds')
            self.assertIsNotNone(by_goff[0x49].get('mmio'))
            self.assertEqual(by_goff[0x10]['segment'], 'ds')
            self.assertIsNotNone(by_goff[0x10].get('mmio'))

            # Multi-RET shares exactly ONE RELOC_DISPATCH_BRANCH (`b .`), and both RETs branch to it.
            disp = [r for r in d['code']['relocations'] if r['kind'] == 'dispatch_branch']
            self.assertEqual(len(disp), 1)
            disp_off = disp[0]['offset']
            self.assertEqual(w[disp_off // 4], 0x14000000)
            b_to_disp = [
                i * 4 for i, ins in enumerate(w)
                if i * 4 != disp_off and (ins & 0xfc000000) == 0x14000000
                and i * 4 + ((((ins << 6) & 0xffffffff) - (1 << 32 if ins & 0x02000000 else 0)) >> 6) * 4 == disp_off
            ]
            self.assertEqual(len(b_to_disp), 2, f'expected 2 RET branches to shared dispatch word {disp_off:#x}, got {b_to_disp}')

            # Non-stop diamond arm eliminates dead flags: `add rdx, 1` emits flagless `add` (0x910004..), not `adds` (0xb10004..).
            adds_imm1 = [ins for ins in w if (ins & 0xffc00000) == 0xb1000000]
            add_imm1 = [ins for ins in w if (ins & 0xffc00000) == 0x91000000]
            self.assertEqual(adds_imm1, [], 'non-stop diamond adds should be flagless')
            self.assertGreaterEqual(len(add_imm1), 2)

    def test_backedge_to_a_dynamic_header_and_flag_preservation_b6(self):
        # Backedge directly to A (0x00), where A clobbers all flags (`add rax, 1; cmp rax, rbx`)
        # and latch sets flags right before jumping to A (`add rcx, 1; jmp A`).
        code = bytes.fromhex('4883c0014839d873064883c101ebf1c3')
        d, rc, obj_bytes = run_region_bytes(code, 0x100000)
        self.assertEqual(rc, 0, d)
        w = words_in(d['code']['hex'], d['code']['layout']['code_region_end'])
        # Public +4 NOP -> PrivateAOffset >= 8.
        self.assertEqual(w[1], 0xd503201f)
        stops = d['region']['stops']
        self.assertEqual(len(stops), 1)
        priv_a = stops[0]['native_offset']
        self.assertGreaterEqual(priv_a, 8)
        self.assertEqual(stops[0]['guest_offset'], 0)
        # Backedge branches to PrivateAOffset (not +4), and latch preserves flags (`adds` + `cfinv` = 0xd500401f).
        back_branches = [
            i * 4 for i, ins in enumerate(w)
            if (ins & 0xfc000000) == 0x14000000
            and i * 4 + ((((ins << 6) & 0xffffffff) - (1 << 32 if ins & 0x02000000 else 0)) >> 6) * 4 == priv_a
        ]
        self.assertEqual(len(back_branches), 1)
        latch_b = back_branches[0] // 4
        # `cfinv` (0xd500401f) and `adds imm #1` (0xb1000400 mask) must precede the backedge to canonical stop A!
        latch_window = w[max(priv_a // 4, latch_b - 6):latch_b]
        self.assertIn(0xd500401f, latch_window, 'cfinv must be preserved before canonical RegionStop')
        self.assertTrue(any((ins & 0xffc00000) == 0xb1000000 for ins in latch_window),
                        'latch adds must preserve flags before canonical RegionStop even though header overwrites all flags')

        # FoldBranch forbidden when target is canonical stop: `cmp rdi, 0; jne H` into loop header H must NOT fold to cbnz.
        # 0x00: 48 83 c0 01  add rax, 1
        # 0x04: 48 83 ff 00  cmp rdi, 0
        # 0x08: 75 f6        jne 0x00 (0x0a - 10 = 0x00)
        # 0x0a: c3           ret
        code_fold = bytes.fromhex('4883c0014883ff0075f6c3')
        d2, rc2, _ = run_region_bytes(code_fold, 0x100000)
        self.assertEqual(rc2, 0, d2)
        w2 = words_in(d2['code']['hex'], d2['code']['layout']['code_region_end'])
        # No cbz/cbnz (0x34/0x35/0xb4/0xb5) branching to PrivateAOffset!
        priv2 = d2['region']['stops'][0]['native_offset']
        for i, ins in enumerate(w2):
            if (ins & 0x7e000000) == 0x34000000:
                imm = ((((ins >> 5) & 0x7ffff) - (1 << 19 if ins & (1 << 23) else 0)) * 4)
                self.assertNotEqual(i * 4 + imm, priv2, 'FoldBranch must not fold compare into cbz/cbnz targeting canonical stop')

    def test_non_afp_accurate_sse_avx_fma_loop(self):
        # sqrtss + roundss (inexact imm8=0) + vfmadd213ss + sub rcx, 1; jne 0x00; ret
        code = bytes.fromhex('f30f51c0660f3a0ac000c4e271a9c24883e90175ebc3')
        d, rc, obj_bytes = run_region_bytes(code, 0x100000, '--feature', 'afp=0', '--accurate')
        self.assertEqual(rc, 0, d)
        self.assertIsNotNone(obj_bytes)
        self.assertEqual(d['code']['layout']['spill_bytes'], 0)
        w = words_in(d['code']['hex'], d['code']['layout']['code_region_end'])
        self.assertEqual(w[1], 0xd503201f)
        self.assertGreaterEqual(d['region']['stops'][0]['native_offset'], 8)
        fma_sites = [s for s in d['sites'] if s['kind'] == 'fma']
        self.assertEqual(len(fma_sites), 1)
        self.assertEqual(fma_sites[0]['guest_offset'], 10)

    def test_stop_bound_relower_and_decline(self):
        # 1a. Oversized ~550w+ single-block loop (6x inline `pcmpistri xmm0, xmm1, 0` with live `add rdx, rcx`):
        #     mid-block stop split divides the single block and succeeds with >= 2 stops and <= 512 words!
        # Each `pcmpistri xmm0, xmm1, 0` (6B) + `add rdx, rcx` (3B) = 9B; 6x = 54B; `sub rdi, 1; jne 0x00` = 6B -> -60.
        step_insn = '660f3a63c100' + '4801ca'
        blk_550 = bytes.fromhex(step_insn * 6 + '4883ef0175') + bytes([(-6 * 9 - 6) & 0xff]) + b'\xc3'
        d, rc, obj_bytes = run_region_bytes(blk_550, 0x100000)
        self.assertEqual(rc, 0, d)
        self.assertIsNotNone(obj_bytes)
        self.assertGreaterEqual(len(d['region']['stops']), 2, 'mid-block split must add an interior stop')
        self.assertLessEqual(d['region']['max_words_to_stop'], 512)

        # 1b. Oversized ~1050w+ single-block loop (11x inline `pcmpistri xmm0, xmm1, 0` + `add rdx, rcx`):
        #     multi-pass mid-block stop split divides across passes and succeeds with >= 3 stops and <= 512 words!
        blk_1050 = bytes.fromhex(step_insn * 11 + '4883ef0175') + bytes([(-11 * 9 - 6) & 0xff]) + b'\xc3'
        d1b, rc1b, obj1b = run_region_bytes(blk_1050, 0x100000)
        self.assertEqual(rc1b, 0, d1b)
        self.assertIsNotNone(obj1b)
        self.assertGreaterEqual(len(d1b['region']['stops']), 3, '~1050w block must split into >= 3 stops')
        self.assertLessEqual(d1b['region']['max_words_to_stop'], 512)

        # 2. Multi-block loop whose initial body exceeds 512 words with only the header stopped,
        # split across 7 blocks (~85 words each with 16-bit `pcmpistri`, imm8=1) so re-lower inserts
        # an extra interior canonical stop and succeeds with <= 512 words!
        body = bytearray()
        exit_off = 7 * (6 + 3 + 6) + 6
        for _ in range(7):
            body += bytes.fromhex('660f3a63c101')  # inline 16-bit pcmpistri (~80 native words)
            body += bytes.fromhex('4839f8')        # cmp rax, rdi (3 B)
            rel = exit_off - (len(body) + 6)
            body += b'\x0f\x84' + rel.to_bytes(4, 'little', signed=True)  # je exit_off (6 B)
        # Latch: sub rcx, 1 (4 B) + jne 0x00 (2 B) -> 6 B
        body += bytes.fromhex('4883e901')
        back_rel = 0 - (len(body) + 2)
        body += b'\x75' + bytes([back_rel & 0xff])
        assert len(body) == exit_off
        body += b'\xc3'  # ret
        d2, rc2, obj2 = run_region_bytes(bytes(body), 0x100000)
        self.assertEqual(rc2, 0, d2)
        self.assertIsNotNone(obj2)
        self.assertGreaterEqual(len(d2['region']['stops']), 2, 're-lower should insert an extra canonical stop')
        self.assertLessEqual(d2['region']['max_words_to_stop'], 512)

    def test_parity_fixed_point_b6(self):
        # Header (0x0e, canonical stop) reads PF (`jp 0x15`), while pre-entry and latch write 0/1 to PF via `comiss`.
        # `OptimizeParity` must force Full=true at canonical stop `H` (keeping the 3-step `eor lsr #4/#2/#1` parity tree)
        # and converge cleanly across the CFG!
        code = bytes.fromhex('0f2fc17a090f2fc1eb04909090907a050f2fc1ebf9c3')
        d, rc, obj_bytes = run_region_bytes(code, 0x100000)
        self.assertEqual(rc, 0, d)
        self.assertIsNotNone(obj_bytes)
        w = words_in(d['code']['hex'], d['code']['layout']['code_region_end'])
        # At H's RegionStop, `jp` reads full 8-bit PF via `eor w..., w26, w26, lsr #4` (0x4a5a1340): must NOT be dropped!
        stop_off = d['region']['stops'][0]['native_offset']
        self.assertEqual(d['region']['stops'][0]['guest_offset'], 0x0e)
        h_words = w[stop_off // 4:stop_off // 4 + 8]
        # `eor Wd, Wn, Wm, lsr #4`: opc=0x4a400000, imm6=4 (bit 10..15 == 4 << 10 = 0x1000)
        self.assertTrue(any((ins & 0xffc0fc00) == 0x4a401000 for ins in h_words),
                        f'OptimizeParity must keep full 8-bit parity reduction (eor lsr #4) at canonical stop header H; got {[hex(x) for x in h_words]}')

    def test_declines_and_cuts(self):
        loop = bytes.fromhex('4883c0014839d872fa' + 'c3')
        cases = [
            ('no_multiblock_gain', bytes.fromhex('4883c0014883c301c3'), [], 'no_multiblock_gain'),
            ('x87', bytes.fromhex('d9e8dec1c3'), [], 'root_cut:x87'),
            ('mmx', bytes.fromhex('0f77c3'), [], 'root_cut:mmx'),
            ('evex_root', bytes.fromhex('62f17c4858c1c3'), [], 'root_cut:decoder_error'),
            ('lock_neg_root', bytes.fromhex('f048f71fc3'), [], 'root_cut:lock_neg'),
            ('sti_cpl0', bytes.fromhex('fb4883c001ebfbc3'), ['--cpl0'], 'root_cut:system'),
            ('verw_cpl0', bytes.fromhex('0f00284883c001ebf9c3'), ['--cpl0'], 'root_cut:system'),
            ('mov_cr8_cpl0', bytes.fromhex('440f22c04883c001ebf8c3'), ['--cpl0'], 'root_cut:system'),
            ('call_plus_0', bytes.fromhex('e800000000c3'), [], 'root_cut:call_plus_zero'),
            # Valid VEX.128.66.0F38.W0 90: vpgatherdd xmm0, [rdi + xmm1*4], xmm2 (dst=0, idx=1, mask=2 distinct)
            ('gather_no_inline_gather', bytes.fromhex('c4e26990048fc3'), ['--bulk', '--no-inline-gather'], 'root_cut:system'),
            ('gather_no_bulk', bytes.fromhex('c4e26990048fc3'), [], 'root_cut:system'),
            ('caller_cut', loop, ['--region-cuts', '0x0'], 'root_cut:caller_cut'),
        ]
        for name, b, extra, want_reason in cases:
            d, rc, obj_bytes = run_region_bytes(b, 0x100000, *extra)
            self.assertEqual(rc, 1, (name, d))
            self.assertEqual(d.get('status'), 'declined', (name, d))
            self.assertEqual(d.get('reason'), want_reason, (name, d))
            self.assertIsNone(obj_bytes, name)

    def test_bottom_tested_loop_entry_jmp_fallthrough(self):
        # B1 closure: entry `A` is a bare `jmp hdr` (0 hoisted constants, 0 body words) falling straight into
        # loop header `hdr` (Block 1 in IR order). With unconditional `+4` entry NOP and unconditional stop NOP,
        # `hdr` binds at `StopOff >= 8` (> ENTRY_OFFSET) and compiles cleanly without `invalid_stop_layout`.
        # 0x00 (A):    eb 04        jmp 0x06
        # 0x02 (body): 48 83 c0 01  add rax, 1
        # 0x06 (hdr):  48 83 e9 01  sub rcx, 1
        # 0x0a:        75 f6        jne 0x02
        # 0x0c:        c3           ret
        code = bytes.fromhex('eb044883c0014883e90175f6c3')
        d, rc, obj_bytes = run_region_bytes(code, 0x100000)
        self.assertEqual(rc, 0, d)
        self.assertEqual(d.get('status'), 'ok', d)
        self.assertIsNotNone(obj_bytes)
        w = words_in(d['code']['hex'], d['code']['layout']['code_region_end'])
        self.assertEqual(w[1], 0xd503201f)
        stops = d['region']['stops']
        self.assertEqual(len(stops), 1)
        stop_off = stops[0]['native_offset']
        self.assertGreaterEqual(stop_off, 8)
        self.assertEqual(stops[0]['guest_offset'], 0x06)
        self.assertEqual(w[stop_off // 4], 0xd503201f)

    def test_hot_trace_block_ordering_and_loop_core_fallback(self):
        # 1. Loop with a backward body + cold side exit: `0x20` (entry) branches back to `0x00`, which falls through
        #    `0x00 -> 0x0b -> 0x16 -> 0x20`, while cold exit `0x28` is pushed after all cycle blocks!
        page = bytearray(b'\x90' * 4096)
        # 0x00: add rax, 1 (4B); cmp rax, rbx (3B); je 0x28 (2B -> +0x1f)  [size=9, end=0x09]
        # 0x09: add rdx, 1 (4B); cmp rdx, rsi (3B); je 0x28 (2B -> +0x16)  [size=9, end=0x12]
        # 0x12: add r8, 1  (4B); cmp r8, r9   (3B); je 0x28 (2B -> +0x0d)  [size=9, end=0x1b]
        # 0x1b: sub rcx, 1 (4B); jne 0x00     (2B -> -0x21 = 0xdf)         [size=6, end=0x21]
        # 0x21: nop*7 -> 0x28: ret
        blk0 = bytes.fromhex('4883c0014839d8741f')
        blk1 = bytes.fromhex('4883c2014839f27416')
        blk2 = bytes.fromhex('4983c0014d39c8740d')
        blk3 = bytes.fromhex('4883e90175df')
        body = blk0 + blk1 + blk2 + blk3
        assert len(body) == 0x21
        page[0x00:0x21] = body
        page[0x28] = 0xc3
        d, rc, obj_bytes = run_region_bytes(bytes(page), 0x10001b)
        self.assertEqual(rc, 0, d)
        self.assertIsNotNone(obj_bytes)
        entries = [b['entry'] for b in d['guest']['blocks']]
        # Entry block 0x1b first, then hot fallthrough chain 0x00 -> 0x09 -> 0x12 contiguous, cold 0x28 last!
        self.assertEqual(entries[:4], ['0x10001b', '0x100000', '0x100009', '0x100012'])
        self.assertEqual(entries[-1], '0x100028')

    def test_tier3_gather_and_pinned_avx_high_region(self):
        # 1. Pure integer Variant C loop must NOT pollute args_read with simd_unmasked / accurate.
        int_loop = bytes.fromhex('4883c0014883e90175f6c3')  # add rax,1; sub rcx,1; jne 0; ret
        d_int, rc_int, _ = run_region_bytes(int_loop, 0x100000)
        self.assertEqual((rc_int, d_int.get('status')), (0, 'ok'), d_int)
        self.assertNotIn('simd_unmasked', d_int.get('args_read', []), d_int)
        self.assertNotIn('accurate', d_int.get('args_read', []), d_int)

        # 2. 256-bit AVX2 gather loop with --bulk: admitted with inline gather + pinned avx_high + AVXHIGHMAP at RegionStop.
        # 0x00: vpcmpeqd ymm2, ymm2, ymm2     (c5 ed 76 d2)
        # 0x04: vpgatherdd ymm0, [rdi+ymm1*4], ymm2 (c4 e2 6d 90 04 8f)
        # 0x0a: vpaddd ymm3, ymm3, ymm0       (c5 e5 fe d8)
        # 0x0e: add rdi, 32                   (48 83 c7 20)
        # 0x12: sub rcx, 1                    (48 83 e9 01)
        # 0x16: jne 0x00                      (75 e8)
        # 0x18: ret                           (c3)
        gather_loop = bytes.fromhex('c5ed76d2c4e26d90048fc5e5fed84883c7204883e90175e8c3')
        d_g, rc_g, obj_g = run_region_bytes(gather_loop, 0x100000, '--bulk')
        self.assertEqual((rc_g, d_g.get('status')), (0, 'ok'), d_g)
        self.assertIsNotNone(obj_g)
        self.assertNotIn('simd_unmasked', d_g.get('args_read', []), d_g)
        self.assertTrue(any(s.get('guest_offset2') == 0xC0000002 for s in d_g['sites']), d_g['sites'])
        stops = d_g['region']['stops']
        self.assertEqual(len(stops), 1)
        stop_off = stops[0]['native_offset']
        maps_by_off = {m['insn_native_offset']: m['regs'] for m in d_g.get('avx_high_maps', [])}
        self.assertIn(stop_off, maps_by_off, 'RegionStop must carry pinned AVXHIGHMAP')
        # ymm3 (index 3) is written in the loop and must be pinned in v12..v15 (12..15).
        self.assertTrue(12 <= maps_by_off[stop_off][3] <= 15, maps_by_off[stop_off])

        # 3. Regression for C1: VPCMPISTRM implicitly writes XMM0 (zeroing YMM0[255:128]).
        # Even if YMM0 is only read at 256-bit width in the loop, VPCMPISTRM must mark YMM0 writable (epilogue str + AVXHIGHMAP).
        # 0x00: vpaddd ymm4, ymm4, ymm0       (c5 dd fe e0)  -- ymm0 read at 256b, ymm4 read+write
        # 0x04: vpcmpistrm xmm1, xmm2, 0      (c4 e3 79 62 ca 00) -- implicitly writes xmm0 (zeros ymm0.hi)
        # 0x0a: sub rcx, 1                    (48 83 e9 01)
        # 0x0e: jne 0x00                      (75 f0)
        # 0x10: ret                           (c3)
        istrm_loop = bytes.fromhex('c5ddfee0c4e37962ca004883e90175f0c3')
        d_s, rc_s, _ = run_region_bytes(istrm_loop, 0x100000)
        self.assertEqual((rc_s, d_s.get('status')), (0, 'ok'), d_s)
        stop_s = d_s['region']['stops'][0]['native_offset']
        maps_s = {m['insn_native_offset']: m['regs'] for m in d_s.get('avx_high_maps', [])}
        self.assertIn(stop_s, maps_s)
        self.assertTrue(12 <= maps_s[stop_s][0] <= 15, f'ymm0 must be writable pinned in AVXHIGHMAP: {maps_s[stop_s]}')
        # Verify epilogue stores ymm0.hi (`str q{r}, [x28, #0xc0]` -> opcode 0x3d803380 | r) before ret exit.
        w_s = words_in(d_s['code']['hex'], d_s['code']['layout']['code_region_end'])
        pin_reg0 = maps_s[stop_s][0]
        self.assertIn(0x3d803380 | pin_reg0, w_s, f'missing epilogue str q{pin_reg0}, [x28, #0xc0]')

        # 2. Tight 3-insn loop followed by a giant cold post-loop tail (55x inline `pcmpistri` > 4900 words, exceeding
        #    even 8 mid-block splits at 512w/split): must succeed via `loop_core` fallback instead of declining `stop_bound_exceeded`!
        giant_tail = bytes.fromhex('4883c0014883e90175f6' + '660f3a63c100' * 55 + 'c3')
        d2, rc2, obj2 = run_region_bytes(giant_tail, 0x100000)
        self.assertEqual(rc2, 0, d2)
        self.assertEqual(d2.get('status'), 'ok', d2)
        self.assertIsNotNone(obj2)
        self.assertEqual(len(d2['guest']['blocks']), 1)
        self.assertEqual(d2['guest']['instructions_translated'], 3)

    def test_region_avx_high_zero_cfg_and_loop_pinning(self):
        def stp_xzr_count(d):
            ws = words_in(d['code']['hex'], d['code']['layout']['code_region_end'])
            return sum(1 for w in ws if (w & 0xffc07fff) == 0xa9007f9f and 0x18 <= ((w >> 15) & 0x7f) <= 0x36)

        def q12_15_mem_count(d):
            ws = words_in(d['code']['hex'], d['code']['layout']['code_region_end'])
            return sum(
                1 for w in ws
                if (w & 0xff8003e0) == 0x3d800380 and 0x0c <= ((w >> 10) & 0xfff) <= 0x1b and 12 <= (w & 31) <= 15
            )

        # 1. Preheader zeros xmm8/xmm9 then enters 128-bit VEX loop: loop body emits 0 stp xzr and 0 q12..15 spills!
        #    vxorpd xmm8,xmm8,xmm8 (c4 41 39 57 c0); vxorpd xmm9,xmm9,xmm9 (c4 41 31 57 c9);
        #    L0: vmovsd xmm8,[rsi] (c5 7b 10 06); vmulsd xmm8,xmm8,xmm0 (c5 3b 59 c0);
        #        vaddsd xmm9,xmm9,xmm8 (c4 41 33 58 c8); add rsi,8 (48 83 c6 08); sub rcx,1 (48 83 e9 01); jne L0 (75 e7); ret (c3)
        pre_loop = bytes.fromhex('c4413957c0c4413157c9c57b1006c53b59c0c4413358c84883c6084883e90175e9c3')
        d1, rc1, _ = run_region_bytes(pre_loop, 0x100000)
        self.assertEqual((rc1, d1.get('status')), (0, 'ok'), d1)
        self.assertEqual(stp_xzr_count(d1), 2, 'only preheader should emit stp xzr for xmm8/xmm9 (0 in loop)')
        self.assertEqual(q12_15_mem_count(d1), 0, 'preheader-zeroed 128-bit regs must not need q12..15 pinning')

        # 2. 1-block 128-bit VEX self-loop (no preheader): xmm8/xmm9 pinned in v14..v15 -> 0 stp xzr inside loop,
        #    with AVXHIGHMAP at RegionStop and epilogue stores at ret!
        self_loop = bytes.fromhex('c57b1006c53b59c0c4413358c84883c6084883e90175e9c3')
        d2, rc2, _ = run_region_bytes(self_loop, 0x100000)
        self.assertEqual((rc2, d2.get('status')), (0, 'ok'), d2)
        self.assertEqual(stp_xzr_count(d2), 0, '128-bit self-loop must eliminate stp xzr via loop pinning')
        stop2 = d2['region']['stops'][0]['native_offset']
        maps2 = {m['insn_native_offset']: m['regs'] for m in d2.get('avx_high_maps', [])}
        self.assertIn(stop2, maps2)
        self.assertTrue(12 <= maps2[stop2][8] <= 15 and 12 <= maps2[stop2][9] <= 15, maps2[stop2])

        # 3. Diamond where BOTH arms zero xmm8: join elides stp xzr (2 total, not 3).
        #    test rdi,rdi (48 85 ff); je +7 (74 07); vaddsd xmm8,xmm8,xmm0 (c5 3b 58 c0); jmp +4 (eb 04);
        #    vsubsd xmm8,xmm8,xmm0 (c5 3b 5c c0); vmulsd xmm8,xmm8,xmm1 (c5 3b 59 c1); ret (c3)
        diam_both = bytes.fromhex('4885ff7406c53b58c0eb04c53b5cc0c53b59c1c3')
        d3, rc3, _ = run_region_bytes(diam_both, 0x100000)
        self.assertEqual((rc3, d3.get('status')), (0, 'ok'), d3)
        self.assertEqual(stp_xzr_count(d3), 2, 'join after both arms zeroing xmm8 must elide stp xzr')

        # 4. Diamond where ONLY ONE arm zeros xmm8: intersection is empty -> join MUST keep stp xzr (2 total).
        #    test rdi,rdi (48 85 ff); je +4 (74 04); vaddsd xmm8,xmm8,xmm0 (c5 3b 58 c0);
        #    vmulsd xmm8,xmm8,xmm1 (c5 3b 59 c1); ret (c3)
        diam_one = bytes.fromhex('4885ff7404c53b58c0c53b59c1c3')
        d4, rc4, _ = run_region_bytes(diam_one, 0x100000)
        self.assertEqual((rc4, d4.get('status')), (0, 'ok'), d4)
        self.assertEqual(stp_xzr_count(d4), 2, 'join with unzeroed arm must preserve stp xzr')

        # 5. Acyclic 256-bit diamond (no loop): must NOT pin avx_high in q12..15 (0 prologue/epilogue spills).
        #    test rdi,rdi (48 85 ff); je +6 (74 06); vpaddd ymm0,ymm1,ymm2 (c5 f5 fe c2); jmp +4 (eb 04);
        #    vpsubd ymm0,ymm1,ymm2 (c5 f5 fa c2); vmovdqu [rsi],ymm0 (c5 fe 7f 06); ret (c3)
        diam_256 = bytes.fromhex('4885ff7406c5f5fec2eb04c5f5fac2c5fe7f06c3')
        d5, rc5, _ = run_region_bytes(diam_256, 0x100000)
        self.assertEqual((rc5, d5.get('status')), (0, 'ok'), d5)
        self.assertEqual(q12_15_mem_count(d5), 0, 'acyclic diamond must not pin avx_high into q12..15')

        # 6. Preheader zeros xmm8, loop writes 256-bit ymm8 then 128-bit xmm8: 256-bit kill must prevent unsound elision!
        #    vxorpd xmm8,xmm8,xmm8 (c4 41 39 57 c0);
        #    L0: vpaddd ymm8,ymm8,ymm1 (c5 3d fe c1); vaddsd xmm8,xmm8,xmm0 (c5 3b 58 c0);
        #        sub rcx,1 (48 83 e9 01); jne L0 (75 f2); ret (c3)
        kill_loop = bytes.fromhex('c4413957c0c53dfec1c53b58c04883e90175f2c3')
        d6, rc6, _ = run_region_bytes(kill_loop, 0x100000)
        self.assertEqual((rc6, d6.get('status')), (0, 'ok'), d6)
        stop6 = d6['region']['stops'][0]['native_offset']
        maps6 = {m['insn_native_offset']: m['regs'] for m in d6.get('avx_high_maps', [])}
        self.assertIn(stop6, maps6)
        self.assertTrue(12 <= maps6[stop6][8] <= 15, f'256-bit in-cycle ymm8 must stay pinned: {maps6[stop6]}')

        # 7. 8 live 256-bit YMMs in a loop (4 RW accumulators ymm0..3 + 4 RO constants ymm4..7):
        #    pin_max_k=10 pins all 8 into v8..v15 (beyond the old v12..v15 cap), with 8 prologue ldrs,
        #    4 epilogue strs (RW only), and 0 avx_high reloads in the loop body.
        #    vaddps ymm0,ymm0,ymm4 (c5 fc 58 c4); vaddps ymm1,ymm1,ymm5 (c5 f4 58 cd);
        #    vaddps ymm2,ymm2,ymm6 (c5 ec 58 d6); vaddps ymm3,ymm3,ymm7 (c5 e4 58 df);
        #    sub rcx,1 (48 83 e9 01); jne 0 (75 ea); ret (c3)
        wide_loop = bytes.fromhex('c5fc58c4c5f458cdc5ec58d6c5e458df4883e90175eac3')
        d7, rc7, _ = run_region_bytes(wide_loop, 0x100000)
        self.assertEqual((rc7, d7.get('status')), (0, 'ok'), d7)
        stop7 = d7['region']['stops'][0]['native_offset']
        w7 = words_in(d7['code']['hex'], d7['code']['layout']['code_region_end'])
        # Prologue (before stop7) loads all 8 pinned avx_high slots into q8..q15 (`ldr qT, [x28, #0xc0..0x1b0]`).
        pro_ldrs = [w & 31 for w in w7[:stop7 // 4] if (w & 0xffc003e0) == 0x3dc00380 and 0x0c <= ((w >> 10) & 0xfff) <= 0x1b]
        self.assertEqual(sorted(pro_ldrs), list(range(8, 16)), f'expected 8 pinned prologue ldrs into q8..q15, got {pro_ldrs}')
        # Epilogue stores only the 4 RW accumulators (not the 4 RO constants).
        epi_strs = [w & 31 for w in w7[stop7 // 4:] if (w & 0xffc003e0) == 0x3d800380 and 0x0c <= ((w >> 10) & 0xfff) <= 0x1b]
        self.assertEqual(len(epi_strs), 4, f'expected 4 RW epilogue strs (0 for RO constants), got {epi_strs}')
        # Zero avx_high ldrs in the loop body (at or after stop7).
        body_ldrs = [w for w in w7[stop7 // 4:] if (w & 0xffc003e0) == 0x3dc00380 and 0x0c <= ((w >> 10) & 0xfff) <= 0x1b]
        self.assertEqual(len(body_ldrs), 0, f'expected 0 avx_high reloads in loop body, got {len(body_ldrs)}')

        # 8. Regression for FPRFixed >= 20 (pin slots 4..9) with a faulting memory access inside the loop:
        #    8 live YMMs (4 RW ymm0..3 + 4 RO ymm4..7) + aligned load `vmovaps ymm0, [rsi]` inside the loop
        #    so RegisterAllocationPass FaultPoint/StaticBarrier must barrier all pinned FPRFixed slots 16..23!
        #    vmovaps ymm0,[rsi] (c5 fc 28 06); vaddps ymm0,ymm0,ymm4 (c5 fc 58 c4);
        #    vaddps ymm1,ymm1,ymm5 (c5 f4 58 cd); vaddps ymm2,ymm2,ymm6 (c5 ec 58 d6);
        #    vaddps ymm3,ymm3,ymm7 (c5 e4 58 df); add rsi,32 (48 83 c6 20);
        #    sub rcx,1 (48 83 e9 01); jne 0 (75 e2); ret (c3)
        wide_mem_loop = bytes.fromhex('c5fc2806c5fc58c4c5f458cdc5ec58d6c5e458df4883c6204883e90175e2c3')
        d8, rc8, _ = run_region_bytes(wide_mem_loop, 0x100000)
        self.assertEqual((rc8, d8.get('status')), (0, 'ok'), d8)
        stop8 = d8['region']['stops'][0]['native_offset']
        w8 = words_in(d8['code']['hex'], d8['code']['layout']['code_region_end'])
        pro8 = [w & 31 for w in w8[:stop8 // 4] if (w & 0xffc003e0) == 0x3dc00380 and 0x0c <= ((w >> 10) & 0xfff) <= 0x1b]
        self.assertEqual(sorted(pro8), list(range(8, 16)), f'expected 8 pinned prologue ldrs with mem access, got {pro8}')
        maps8 = {m['insn_native_offset']: m['regs'] for m in d8.get('avx_high_maps', [])}
        load_sites8 = [s for s in d8['sites'] if s['kind'] in ('load', 'load_pair')]
        self.assertTrue(load_sites8, d8['sites'])
        self.assertIn(load_sites8[0]['insn_native_offset'], maps8, 'load site must carry pinned AVXHIGHMAP')
        # All 4 RW accumulators ymm0..3 must be mapped in v8..v15 at the load site.
        for r in range(4):
            self.assertTrue(8 <= maps8[load_sites8[0]['insn_native_offset']][r] <= 15, maps8[load_sites8[0]['insn_native_offset']])

        # 9. Profitability-gated pinning beyond 6 slots: 4 RW 256-bit accumulators (ymm0..3) +
        #    4 single-write 128-bit VEX-written XMMs (xmm8..11 via vaddsd xmm8..11, xmm8..11, xmm0):
        #    slots 6..9 reject non-profitable 128-bit-only candidates, capping pins at 6 (q10..q15)!
        #    vaddps ymm0,ymm0,ymm1 (c5 fc 58 c1); vaddps ymm1,ymm1,ymm2 (c5 f4 58 ca);
        #    vaddps ymm2,ymm2,ymm3 (c5 ec 58 d3); vaddps ymm3,ymm3,ymm0 (c5 e4 58 d8);
        #    vaddsd xmm8,xmm8,xmm0 (c5 3b 58 c0); vaddsd xmm9,xmm9,xmm0 (c5 33 58 c8);
        #    vaddsd xmm10,xmm10,xmm0 (c5 2b 58 d0); vaddsd xmm11,xmm11,xmm0 (c5 23 58 d8);
        #    sub rcx,1 (48 83 e9 01); jne 0 (75 da); ret (c3)
        prof_loop = bytes.fromhex(
            'c5fc58c1c5f458cac5ec58d3c5e458d8'
            'c53b58c0c53358c8c52b58d0c52358d8'
            '4883e90175dac3'
        )
        d9, rc9, _ = run_region_bytes(prof_loop, 0x100000)
        self.assertEqual((rc9, d9.get('status')), (0, 'ok'), d9)
        stop9 = d9['region']['stops'][0]['native_offset']
        w9 = words_in(d9['code']['hex'], d9['code']['layout']['code_region_end'])
        pro9 = [w & 31 for w in w9[:stop9 // 4] if (w & 0xffc003e0) == 0x3dc00380 and 0x0c <= ((w >> 10) & 0xfff) <= 0x1b]
        self.assertEqual(sorted(pro9), list(range(10, 16)), f'slots >= 6 must skip 128-bit-only candidates, got {pro9}')

    def test_region_forward_carried_stack_alignment_and_stop_reset(self):
        # 1. Forward diamond inside a loop with `--push-run`: 4 stack stores share ONE STACK stub!
        diamond = bytes.fromhex(
            '4889442408'      # 0x00: mov [rsp+8], rax
            '4885ff7407'      # 0x05: test rdi, rdi; je 0x11
            '48895c2410eb05'  # 0x0a: mov [rsp+16], rbx; jmp 0x16
            '48894c2418'      # 0x11: mov [rsp+24], rcx
            '4889542420'      # 0x16: mov [rsp+32], rdx
            '4883ee0175df'    # 0x1b: sub rsi, 1; jne 0x00
            'c3'              # 0x21: ret
        )
        d, rc, _ = run_region_bytes(diamond, 0x100000, '--push-run')
        self.assertEqual(rc, 0, d)
        stack_sites = [s for s in d['sites'] if s['kind'] == 'stack']
        self.assertEqual(len(stack_sites), 1, f'expected 1 STACK stub via forward FexcCarried, got {stack_sites}')

        # 2. Pre-header store before canonical RegionStop header whose loop preserves RSP: fixed-point carries alignment (1 STACK stub)!
        pre_stop = bytes.fromhex(
            '4889442408'      # 0x00: mov [rsp+8], rax
            '48895c2410'      # 0x05: mov [rsp+16], rbx (loop header = RegionStop)
            '4883e90175f5'    # 0x0a: sub rcx, 1; jne 0x05
            'c3'              # 0x10: ret
        )
        d2, rc2, _ = run_region_bytes(pre_stop, 0x100000, '--push-run')
        self.assertEqual(rc2, 0, d2)
        stack_sites2 = [s for s in d2['sites'] if s['kind'] == 'stack']
        self.assertEqual(len(stack_sites2), 1, f'expected 1 STACK stub via fixed-point backedge alignment, got {stack_sites2}')

        # 3. Loop body that misaligns RSP (`sub rsp, 4`) MUST restart fixed-point and emit 2 STACK stubs!
        misalign_loop = bytes.fromhex(
            '4889442408'      # 0x00: mov [rsp+8], rax
            '48895c2410'      # 0x05: mov [rsp+16], rbx (loop header = RegionStop)
            '4883ec04'        # 0x0a: sub rsp, 4 (misaligns RSP on backedge!)
            '4883e90175f1'    # 0x0e: sub rcx, 1; jne 0x05
            'c3'              # 0x14: ret
        )
        d3, rc3, _ = run_region_bytes(misalign_loop, 0x100000, '--push-run')
        self.assertEqual(rc3, 0, d3)
        stack_sites3 = [s for s in d3['sites'] if s['kind'] == 'stack']
        self.assertEqual(len(stack_sites3), 2, f'expected 2 STACK stubs when loop misaligns RSP, got {stack_sites3}')

    def test_region_call_push_pop_mem_admitted(self):
        # Loop containing PUSH [rdi], POP [rsi], and a conditional branch to CALL [rax] (computed exit):
        #   0x00: push qword ptr [rdi]      (ff 37)
        #   0x02: pop  qword ptr [rsi]      (8f 06)
        #   0x04: test rdx, rdx             (48 85 d2)
        #   0x07: jz   0x0d                 (74 04)
        #   0x09: dec  rcx                  (48 ff c9)
        #   0x0c: jnz  0x00                 (75 f2)
        #   0x0e: ret                       (c3)
        #   0x0f: call qword ptr [rax]      (ff 10)  -- targeted by jz (+6 -> 0x0f!)
        code = bytes.fromhex(
            'ff37'          # 0x00: push [rdi]
            '8f06'          # 0x02: pop [rsi]
            '4885d2'        # 0x04: test rdx, rdx
            '7406'          # 0x07: jz 0x0f (call [rax])
            '48ffc9'        # 0x09: dec rcx
            '75f2'          # 0x0c: jnz 0x00
            'c3'            # 0x0e: ret
            'ff10'          # 0x0f: call [rax]
        )
        d, rc, _ = run_region_bytes(code, 0x100000, '--push-run')
        self.assertEqual(rc, 0, d)
        self.assertEqual(d['region']['span_hi'], 17)
        # Verify CALL [rax] is inside the region (guest offset 0xf appears in pc_table) and has its guard + push sites.
        goffs = {e['guest_offset'] for e in d['pc_table']['entries']}
        self.assertIn(0x0, goffs)
        self.assertIn(0x2, goffs)
        self.assertIn(0xf, goffs)
        call_sites = [s['kind'] for s in d['sites'] if s['guest_offset'] == 0xf]
        self.assertIn('load', call_sites)
        self.assertIn('push', call_sites)
        self.assertIn('guard', call_sites)

    def test_region_more_than_4_literal_exits_and_priority_ranking(self):
        # 1. Loop with 6 external literal exits spanning priority tiers:
        #    - Tier 1 (in-cycle non-cut): taken to 0x102000..0x105000 (4 exits)
        #    - Tier 2 (non-cycle non-cut): taken to 0x106000..0x109000 (4 exits)
        #    - Tier 3 (CALL): call 0x10a000
        #    - Tier 4 (is_cut): fallthrough into `lock add [rdi], rax`
        #    Top 8 slots (MAX_LINK_POINTS = 8) MUST go to tier 1+2 exits; CALL + is_cut route via dispatch!
        def jcc32(op2, cur, target):
            rel = target - (cur + 6)
            return bytes([0x0f, op2]) + rel.to_bytes(4, 'little', signed=True)
        def jmp32(cur, target):
            rel = target - (cur + 5)
            return b'\xe9' + rel.to_bytes(4, 'little', signed=True)
        def call32(cur, target):
            rel = target - (cur + 5)
            return b'\xe8' + rel.to_bytes(4, 'little', signed=True)

        page = bytearray(b'\x90' * 4096)
        base = 0x100000
        p = 0x00
        # 4 in-cycle blocks (tier 1): cmp rax, 1..4; je 0x102000..0x105000
        for idx in range(4):
            c = bytes([0x48, 0x83, 0xf8, idx + 1]) + jcc32(0x84, base + p + 4, 0x102000 + idx * 0x1000)
            page[p:p + len(c)] = c; p += len(c)
        # Latch (in_cycle): sub rcx, 1; jne 0x00; falls through to non-cycle blocks
        c = bytes.fromhex('4883e901') + b'\x75' + bytes([(0 - (p + 6)) & 0xff])
        page[p:p + len(c)] = c; p += len(c)
        # 4 non-cycle blocks (tier 2): cmp rbx, 1..4; je 0x106000..0x109000
        for idx in range(4):
            c = bytes([0x48, 0x83, 0xfb, idx + 1]) + jcc32(0x84, base + p + 4, 0x106000 + idx * 0x1000)
            page[p:p + len(c)] = c; p += len(c)
        # Branch block: cmp rbx, 5; je blk_call (tier 3), fallthrough -> blk_cut (tier 4)
        blk_cut_off = p + 4 + 6
        blk_call_off = blk_cut_off + 9
        c = bytes.fromhex('4883fb05') + jcc32(0x84, base + p + 4, base + blk_call_off)
        page[p:p + len(c)] = c; p += len(c)
        # blk_cut (tier 4): add rdx, 1 (4 B); lock neg qword [rdi] (4 B, cut!); ret (1 B)
        assert p == blk_cut_off
        cut_rip = base + p + 4
        c = bytes.fromhex('4883c201' + 'f048f71f' + 'c3')
        page[p:p + len(c)] = c; p += len(c)
        # blk_call (tier 3): call 0x10a000
        assert p == blk_call_off
        c = call32(base + p, 0x10a000)
        page[p:p + len(c)] = c; p += len(c)

        d, rc, obj = run_region_bytes(bytes(page), base)
        self.assertEqual(rc, 0, d)
        self.assertIsNotNone(obj)
        w = words_in(d['code']['hex'], d['code']['layout']['code_region_end'])
        def after_move(ws, off):
            i = off // 4 + 1
            while i < len(ws) and (ws[i] & 0x7f80001f) == 0x72800000:
                i += 1
            return i * 4
        x0_relocs = [r for r in d['code']['relocations'] if r['kind'] == 'guest_rip_move' and r.get('register') == 0]
        link_relocs = [r for r in x0_relocs if (w[after_move(w, r['offset']) // 4] & 0xffe0001f) == 0xd4000001]
        cold_relocs = [r for r in x0_relocs if r not in link_relocs]
        disp_relocs = [r for r in d['code']['relocations'] if r['kind'] == 'dispatch_branch']
        self.assertEqual(len(link_relocs), 8, f'expected exactly 8 svc #LINK relocs, got {link_relocs}')
        self.assertEqual(len(cold_relocs), 2, f'expected 2 cold literal exit relocs, got {cold_relocs}')
        self.assertEqual(len(disp_relocs), 1, f'expected 1 shared dispatch_branch for >8 cold exits, got {disp_relocs}')
        linked_targets = {int(r['guest_rip'], 16) for r in link_relocs}
        self.assertEqual(linked_targets, {0x102000 + idx * 0x1000 for idx in range(8)},
                         f'priority ranking must give 8 link slots to tier 1+2 exits, not CALL/cut; got {linked_targets}')
        self.assertEqual({int(r['guest_rip'], 16) for r in cold_relocs}, {0x10a000, cut_rip})
        # Verify the cold CALL (0x10a000) and cut exit (cut_rip) both branch to shared dispatch_branch!
        disp_off = disp_relocs[0]['offset']
        b_to_disp = [
            i * 4 for i, ins in enumerate(w)
            if i * 4 != disp_off and (ins & 0xfc000000) == 0x14000000
            and i * 4 + ((((ins << 6) & 0xffffffff) - (1 << 32 if ins & 0x02000000 else 0)) >> 6) * 4 == disp_off
        ]
        self.assertEqual(len(b_to_disp), 2, f'expected 2 cold literal exits branching to shared dispatch, got {b_to_disp}')

        # 2. 9 CALL exits + 1 cut exit: all 8 link slots go to CALLs (`fexc_region_link_targets` empty,
        #    `fexc_region_limit_links` MUST still route the 9th CALL and the cut exit via shared dispatch!).
        page2 = bytearray(b'\x90' * 4096)
        p = 0x00
        # Loop header 0x00: cmp rax, k; je call_k (k=1..9); sub rcx, 1; jne 0x00; lock add [rdi], rax
        call_offs = [0x90 + i * 8 for i in range(9)]
        for idx in range(9):
            c = bytes([0x48, 0x83, 0xf8, idx + 1]) + jcc32(0x84, base + p + 4, base + call_offs[idx])
            page2[p:p + len(c)] = c; p += len(c)
        c = bytes.fromhex('4883e901') + b'\x75' + bytes([(0 - (p + 6)) & 0xff])
        page2[p:p + len(c)] = c; p += len(c)
        page2[p:p + 5] = bytes.fromhex('f048f71fc3')  # cut at lock neg
        for idx, co in enumerate(call_offs):
            page2[co:co + 5] = call32(base + co, 0x102000 + idx * 0x100)
        d2, rc2, obj2 = run_region_bytes(bytes(page2), base)
        self.assertEqual(rc2, 0, d2)
        self.assertIsNotNone(obj2)
        w2 = words_in(d2['code']['hex'], d2['code']['layout']['code_region_end'])
        x0_relocs2 = [r for r in d2['code']['relocations'] if r['kind'] == 'guest_rip_move' and r.get('register') == 0]
        link_relocs2 = [r for r in x0_relocs2 if (w2[after_move(w2, r['offset']) // 4] & 0xffe0001f) == 0xd4000001]
        disp_relocs2 = [r for r in d2['code']['relocations'] if r['kind'] == 'dispatch_branch']
        self.assertEqual(len(link_relocs2), 8)
        self.assertEqual(len(x0_relocs2), 10)
        self.assertEqual(len(disp_relocs2), 1)

    def test_region_plain_rmw_allowed_and_lock_neg_still_cut(self):
        # Plain non-LOCK memory RMWs (`add [rdi], rax; inc dword [rsi]; xor [rdx], rbx`) stay inside the region,
        # while a non-root `lock neg qword [rdi]` is cleanly cut to an external literal exit.
        # 0x00: add [rdi], rax (48 01 07)
        # 0x03: inc dword [rsi] (ff 06)
        # 0x05: xor [rdx], rbx (48 31 1a)
        # 0x08: test r8, r8 (4d 85 c0)
        # 0x0b: je 0x13 (74 06) -> non-root lock neg
        # 0x0d: sub rcx, 1 (48 83 e9 01)
        # 0x11: jne 0x00 (75 ed)
        # 0x13: lock neg qword [rdi] (f0 48 f7 1f) -> cut!
        # 0x17: ret (c3)
        code = bytes.fromhex('480107ff0648311a4d85c074064883e90175edf048f71fc3')
        d, rc, obj = run_region_bytes(code, 0x100000)
        self.assertEqual(rc, 0, d)
        self.assertIsNotNone(obj)
        goffs = {i['offset'] for i in d['guest']['instructions']}
        self.assertTrue({0x00, 0x03, 0x05}.issubset(goffs), f'plain RMWs must stay inside region; got {goffs}')
        self.assertNotIn(0x13, goffs, 'non-root lock neg must be cut')
        # Verify the cut target 0x100013 appears as an external literal exit.
        link_targets = {int(r['guest_rip'], 16) for r in d['code']['relocations'] if r['kind'] == 'guest_rip_move' and r.get('register') == 0}
        self.assertIn(0x100013, link_targets)

    def test_region_div64_lse_atomics_and_general_reg_align(self):
        # 1. 64-bit `div rcx` and `idiv rcx` loops compile cleanly as Variant C regions.
        #    0x00: mov rax, rbx (48 89 d8); xor edx, edx (31 d2); div rcx (48 f7 f1);
        #          test rdx, rdx (48 85 d2); je 0x14 (74 08); add rcx, 1 (48 83 c1 01); jmp 0x00 (eb ec);
        #    0x14: ret (c3)
        div_loop = bytes.fromhex('4889d831d248f7f14885d274064883c101ebedc3')
        d_div, rc_div, obj_div = run_region_bytes(div_loop, 0x100000, '--push-run')
        self.assertEqual((rc_div, d_div.get('status')), (0, 'ok'), d_div)
        self.assertIsNotNone(obj_div)
        self.assertIn(0x05, {i['offset'] for i in d_div['guest']['instructions']})
        self.assertTrue(any(s['kind'] == 'divide' and s['guest_offset'] == 0x05 for s in d_div['sites']), d_div['sites'])

        #    0x00: mov rax, rbx (48 89 d8); cqo (48 99); idiv rcx (48 f7 f9);
        #          test rdx, rdx (48 85 d2); je 0x14 (74 06); add rcx, 1 (48 83 c1 01); jmp 0x00 (eb ed);
        #    0x14: ret (c3)
        idiv_loop = bytes.fromhex('4889d8489948f7f94885d274064883c101ebedc3')
        d_idiv, rc_idiv, obj_idiv = run_region_bytes(idiv_loop, 0x100000, '--push-run')
        self.assertEqual((rc_idiv, d_idiv.get('status')), (0, 'ok'), d_idiv)
        self.assertIsNotNone(obj_idiv)
        self.assertIn(0x05, {i['offset'] for i in d_idiv['guest']['instructions']})
        self.assertTrue(any(s['kind'] == 'divide' and s['guest_offset'] == 0x05 for s in d_idiv['sites']), d_idiv['sites'])

        # 2. LSE atomics (`lock add qword [rdi], rax`, `xchg [rdi], rax`, `lock cmpxchg [rdi], rdx`) stay inside Variant C regions.
        #    0x00: lock add [rdi], rax (f0 48 01 07)
        #    0x04: xchg [rdi], rax     (48 87 07)
        #    0x07: lock cmpxchg [rdi], rdx (f0 48 0f b1 17)
        #    0x0c: sub rcx, 1          (48 83 e9 01)
        #    0x10: jne 0x00            (75 ee)
        #    0x12: ret                 (c3)
        atomic_loop = bytes.fromhex('f0480107488707f0480fb1174883e90175eec3')
        d_at, rc_at, obj_at = run_region_bytes(atomic_loop, 0x100000, '--push-run')
        self.assertEqual((rc_at, d_at.get('status')), (0, 'ok'), d_at)
        self.assertIsNotNone(obj_at)
        at_goffs = {i['offset'] for i in d_at['guest']['instructions']}
        self.assertTrue({0x00, 0x04, 0x07}.issubset(at_goffs), f'LSE atomics must stay inside region; got {at_goffs}')

        # 3. General-register multi-store loop (`mov [r9], rdx; mov [r9+8], rdx; mov [r9+16], rdx; add r9, 24; sub rcx, 1; jne 0; ret`)
        #    emits 1 same-page range check (`add x0, x13, #23; eor x0, x0, x13; tbnz w0, #12` -> STACK stub with imm=24)
        #    instead of 3 SPLIT checks (0 stack_traps even on unaligned pointers!).
        #    0x00: mov [r9], rdx     (49 89 11)
        #    0x03: mov [r9+8], rdx   (49 89 51 08)
        #    0x07: mov [r9+16], rdx  (49 89 51 10)
        #    0x0b: add r9, 24        (49 83 c1 18)
        #    0x0f: sub rcx, 1        (48 83 e9 01)
        #    0x13: jne 0x00          (75 eb)
        #    0x15: ret               (c3)
        store_loop = bytes.fromhex('49891149895108498951104983c1184883e90175ebc3')
        d_st, rc_st, obj_st = run_region_bytes(store_loop, 0x100000, '--push-run')
        self.assertEqual((rc_st, d_st.get('status')), (0, 'ok'), d_st)
        self.assertIsNotNone(obj_st)
        stack_sites = [s for s in d_st['sites'] if s['kind'] == 'stack']
        split_sites = [s for s in d_st['sites'] if s['kind'] == 'split']
        self.assertEqual(len(stack_sites), 1, f'expected 1 same-page range check on r9, got {stack_sites}')
        self.assertEqual((stack_sites[0]['base_reg'], stack_sites[0]['imm']), (13, 24), stack_sites[0])
        self.assertEqual(split_sites, [], f'expected 0 SPLIT checks after r9 range coalescing, got {split_sites}')
        # Verify 2-insn EL0 cold alignment filter (`and x0, x13, #7; cbz x0, resume`) immediately before `brk #10`.
        w_st = words_in(d_st['code']['hex'], d_st['code']['layout']['code_region_end'])
        brk_idx = stack_sites[0]['native_offset'] // 4
        self.assertEqual(w_st[brk_idx - 2], 0x92400800 | (13 << 5), 'expected cold `and x0, x13, #7`')
        self.assertEqual(w_st[brk_idx - 1] & 0xff00001f, 0xb4000000, 'expected cold `cbz x0, resume`')

        # 4. End-to-end Variant C `lock cmpxchg16b` (`caspal`) + RDX range check:
        #    the 2 stores before `cmpxchg16b` coalesce into 1 range check (`imm=16`), then `caspal` kills
        #    `FexcPageSpan[5]` (RDX) so the single store after `cmpxchg16b` gets its own `SPLIT` check!
        #    0x00: mov [rdx], rsi          (48 89 32)
        #    0x03: mov [rdx+8], rsi        (48 89 72 08)
        #    0x07: lock cmpxchg16b [rdi]   (f0 48 0f c7 0f)
        #    0x0c: mov [rdx], rsi          (48 89 32)
        #    0x0f: sub rcx, 1              (48 83 e9 01)
        #    0x13: jne 0x00                (75 eb)
        #    0x15: ret                     (c3)
        casp_loop = bytes.fromhex('48893248897208f0480fc70f4889324883e90175ebc3')
        d_cp, rc_cp, obj_cp = run_region_bytes(casp_loop, 0x100000, '--push-run')
        self.assertEqual((rc_cp, d_cp.get('status')), (0, 'ok'), d_cp)
        self.assertIsNotNone(obj_cp)
        cp_stacks = [s for s in d_cp['sites'] if s['kind'] == 'stack']
        cp_splits = [s for s in d_cp['sites'] if s['kind'] == 'split']
        self.assertEqual(len(cp_stacks), 1, f'expected 1 range check before cmpxchg16b; got {cp_stacks}')
        self.assertEqual((cp_stacks[0]['base_reg'], cp_stacks[0]['imm']), (5, 16), cp_stacks[0])
        self.assertEqual(len(cp_splits), 1, f'cmpxchg16b must kill RDX range span, requiring SPLIT after; got {cp_splits}')

        # 5. Single-store non-RSP region loop stays SPLIT (range coalescing requires >=2 stores on the same base).
        #    0x00: mov [r9], rdx (49 89 11); add r9, 8 (49 83 c1 08); sub rcx, 1 (48 83 e9 01); jne 0 (75 f3); ret (c3)
        one_store_loop = bytes.fromhex('4989114983c1084883e90175f3c3')
        d_one, rc_one, obj_one = run_region_bytes(one_store_loop, 0x100000, '--push-run')
        self.assertEqual((rc_one, d_one.get('status')), (0, 'ok'), d_one)
        self.assertIsNotNone(obj_one)
        self.assertEqual([s for s in d_one['sites'] if s['kind'] == 'stack'], [])
        self.assertEqual(len([s for s in d_one['sites'] if s['kind'] == 'split']), 1)

    def test_region_non_root_evex_cuts(self):
        # Loop with both branch-to-EVEX (0x14) and fallthrough-to-EVEX (0x1a): both must cleanly cut to external exits.
        # 0x00: add rax, 1 (48 83 c0 01)
        # 0x04: test rdi, rdi (48 85 ff)
        # 0x07: je 0x14 (74 0b) -> branch-to-EVEX
        # 0x09: sub rcx, 1 (48 83 e9 01)
        # 0x0d: jne 0x00 (75 f1)
        # 0x0f: add rdx, 1 (48 83 c2 01) -> falls through into EVEX at 0x13? Put EVEX at 0x13 & 0x1a.
        # Let's keep exact offsets:
        # 0x00: 48 83 c0 01       add rax, 1
        # 0x04: 48 85 ff          test rdi, rdi
        # 0x07: 74 11             je 0x1a (branch-to-EVEX)
        # 0x09: 48 83 e9 01       sub rcx, 1
        # 0x0d: 75 f1             jne 0x00
        # 0x0f: 48 83 c2 01       add rdx, 1 (falls through into EVEX at 0x13!)
        # 0x13: 62 f1 7c 48 58 c1 vaddps zmm0, zmm0, zmm1 (6 B, end 0x19)
        # 0x19: c3                ret
        # 0x1a: 62 f1 7c 48 58 c2 vaddps zmm0, zmm0, zmm2 (6 B)
        # 0x20: c3                ret
        code = bytes.fromhex('4883c0014885ff74114883e90175f14883c201' + '62f17c4858c1c3' + '62f17c4858c2c3')
        d, rc, obj = run_region_bytes(code, 0x100000)
        self.assertEqual(rc, 0, d)
        self.assertIsNotNone(obj)
        goffs = {i['offset'] for i in d['guest']['instructions']}
        self.assertIn(0x0f, goffs)
        self.assertNotIn(0x13, goffs)
        self.assertNotIn(0x1a, goffs)
        link_targets = {int(r['guest_rip'], 16) for r in d['code']['relocations'] if r['kind'] == 'guest_rip_move' and r.get('register') == 0}
        self.assertEqual(link_targets, {0x100013, 0x10001a})

    def test_region_irreducible_multi_entry_loop(self):
        # Classic 2-entry irreducible cycle (previously declined as `irreducible_cfg`):
        # 0x00: 85 ff        test edi, edi
        # 0x02: 74 08        je 0x0c (entry 2 of cycle!)
        # 0x04: 48 83 c0 01  add rax, 1 (entry 1 of cycle!)
        # 0x08: 48 83 e9 01  sub rcx, 1
        # 0x0c: 48 83 c3 01  add rbx, 1 (entry 2 of cycle!)
        # 0x10: 48 85 c9     test rcx, rcx
        # 0x13: 75 ef        jne 0x04
        # 0x15: c3           ret
        code = bytes.fromhex('85ff74084883c0014883e9014883c3014885c975efc3')
        d, rc, obj = run_region_bytes(code, 0x100000)
        self.assertEqual(rc, 0, d)
        self.assertIsNotNone(obj)
        self.assertGreaterEqual(len(d['region']['stops']), 1)
        self.assertLessEqual(d['region']['max_words_to_stop'], 256)
        # Also test the original two-entry cycle with zero exit: `85ff74064883c001eb044883c301ebfa`
        code2 = bytes.fromhex('85ff74064883c001eb044883c301ebfa')
        d2, rc2, obj2 = run_region_bytes(code2, 0x100000)
        self.assertEqual(rc2, 0, d2)
        self.assertIsNotNone(obj2)
        self.assertGreaterEqual(len(d2['region']['stops']), 1)
        self.assertLessEqual(d2['region']['max_words_to_stop'], 256)

    def test_same_page_exit_flag_lookahead(self):
        # Same-page cross-block flag lookahead drops dead flags at external literal exits while preserving
        # all 6 architectural flags before faulting memory ops, flag readers, off-window exits, and step units.
        def compile_slice1(hexs, *extra):
            d, rc = run(hexs, 0x100000, 64, '--profile', 'slice1', *extra)
            self.assertEqual(rc, 0, d)
            end = d['code']['layout']['code_region_end']
            return words_in(d['code']['hex'], end)

        # add rax, rcx; jmp +0 -> xor eax, eax (dead flags) vs mov rdx, [rdi] (faulting load) vs end-of-window
        w_dead = compile_slice1('4801c8eb0031c0')
        w_fault = compile_slice1('4801c8eb00488b17')
        w_end = compile_slice1('4801c8eb00')
        w_adc = compile_slice1('4801c8eb004811da')
        self.assertEqual(w_fault, w_end, 'faulting memory load target must preserve identical full flags')
        self.assertLess(len(w_dead), len(w_fault), 'dead-flag target should drop flag computation')
        self.assertLess(len(w_adc), len(w_fault), 'adc target keeps CF/cfinv but drops PF/AF')
        self.assertIn(0xd500401f, w_adc, 'adc target must preserve cfinv for CF')
        self.assertNotIn(0xd500401f, w_dead, 'dead-flag target must drop cfinv')

        # Step unit (--max-insts 1), capped blocks (--max-insts 2), and --no-flag-lookahead must keep full flags.
        w_step = compile_slice1('4801c831c0', '--max-insts', '1')
        self.assertIn(0xd500401f, w_step)
        w_cap2 = compile_slice1('4801c8eb0031c0', '--max-insts', '2')
        self.assertEqual(w_cap2, w_end, '--max-insts > 0 must disable cross-block flag lookahead')
        w_no_la = compile_slice1('4801c8eb0031c0', '--no-flag-lookahead')
        self.assertEqual(w_no_la, w_end, '--no-flag-lookahead must disable cross-block flag lookahead')

        # 8/16-bit rotate with zero effective count leaves CF/OF unchanged before faulting load!
        # stc; jmp +0 -> rol al, 8; mov rdx, [rdi]  vs  rcl al, 9; mov rdx, [rdi]  vs  end-of-window
        w_stc_end = compile_slice1('f9eb00')
        w_stc_rol8 = compile_slice1('f9eb00c0c008488b17')
        w_stc_rcl9 = compile_slice1('f9eb00c0d009488b17')
        w_stc_rol16 = compile_slice1('f9eb0066c1c010488b17')
        w_stc_rcr17 = compile_slice1('f9eb0066c1d811488b17')
        w_stc_rol1 = compile_slice1('f9eb00d0c0488b17')
        self.assertEqual(w_stc_rol8, w_stc_end, 'rol al, 8 has zero effective count: CF must stay live!')
        self.assertEqual(w_stc_rcl9, w_stc_end, 'rcl al, 9 has zero effective count: CF must stay live!')
        self.assertEqual(w_stc_rol16, w_stc_end, 'rol ax, 16 has zero effective count: CF must stay live!')
        self.assertEqual(w_stc_rcr17, w_stc_end, 'rcr ax, 17 has zero effective count: CF must stay live!')
        self.assertLess(len(w_stc_rol1), len(w_stc_end), 'rol al, 1 writes CF so stc before jmp is dead')

        # test eax, eax; jz +2; xor ecx, ecx; xor eax, eax -> folds to single cbz w4!
        w_cbz = compile_slice1('85c0740231c931c0')
        self.assertTrue(any((ins & 0x7f00001f) == 0x34000004 for ins in w_cbz),
                        f'expected folded cbz w4 when both exits kill flags: {[hex(x) for x in w_cbz]}')
        # Faulting fallthrough prevents cbz fold and matches off-window codegen.
        w_nocbz = compile_slice1('85c07403488b1731c0')
        w_test_end = compile_slice1('85c07403')
        self.assertEqual(w_nocbz, w_test_end)


if __name__ == '__main__':
    unittest.main()
