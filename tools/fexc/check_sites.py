#!/usr/bin/env python3
"""S1a check: fexc's access sites against the fixture programs and against the emitted code.

usage: check_sites.py [--known-ok] [--slice1] [FEXC_BINARY]      (default $FEXC, else the series20 build)

--slice1 compiles with `--profile slice1` (S1c): hardware TSO (plain ldr/str), exits through the dispatcher gate, block
cutting (no fixture instruction is cut since S3e admitted memory xchg, a `swap` site); the exit
literals (8-byte guest RIPs inside the code region) are not instructions and are masked from the disassembly.

For each program in fixtures/slice1/programs.json (compiled at its rip, 64-bit):
  1. EXPECTED vs SITES: the memory accesses the generator's `asm` implies (one per explicit memory operand,
     two for a read-modify-write, plus the implicit stack access of push/pop) must equal the exported sites per
     guest instruction (kind class and width). A fused push/pop pair counts for both of its guest instructions.
     `lea` has no access. Intent/rmw/segment must agree too.
  2. CODE vs SITES: disassembling the emitted code with `xcrun objdump`, every load/store whose base is not
     x28/sp (PC-relative literal loads have no base and are skipped) must be a site, and every site must sit on
     such an instruction of the matching width, base register and direction.
  3. the dense (default) and --sparse-pc tables give identical code bytes (sparse sites are unreliable: an instruction
     without a GuestOpcode is attributed to the previous one); the binary `--object` file agrees with the JSON.
Mismatches are reported, never skipped, in two kinds. `ERROR` is always a failure, including narrowed BT operands.
  ELIMINATED  a cmp/test/bt memory read whose flags are overwritten later has no native access at all (flag elimination
              deletes the flag computation, then dead-code elimination deletes the load): its fault is lost. Belongs to
              the precision work (S1b); fails unless --known-ok is given.
Exit status 1 if any ERROR, or any ELIMINATED without --known-ok.
"""
import json
import os
import re
import struct
import subprocess
import sys
import tempfile
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]


def fixture_programs():
    """The programs of fixtures/slice1/programs.json (git-ignored, built on demand: tools/reference/build_slice1.py)."""
    path = REPO / 'fixtures/slice1/programs.json'
    if not path.exists():
        subprocess.run([sys.executable, '-B', str(REPO / 'tools/reference/build_slice1.py'), '--programs-only'], check=True)
    return json.loads(path.read_text())['programs']
sys.path.insert(0, str(Path(__file__).resolve().parents[1])); from raw_root import RAW_ROOT  # noqa: E402
FEXC = os.environ.get('FEXC', str(RAW_ROOT / 'fexc-native-20261026-01/series20/obj/fexc'))
KNOWN_OK = False
PROFILE = []   # extra fexc arguments for every compile: ['--profile', 'slice1'] under --slice1

WIDTH = {'byte': 1, 'word': 2, 'dword': 4, 'qword': 8}
RMW_DST = {'add', 'adc', 'sub', 'sbb', 'and', 'or', 'xor', 'inc', 'dec', 'neg', 'not', 'shl', 'shr', 'sar', 'sal', 'rol',
           'ror', 'rcl', 'rcr', 'bts', 'btr', 'btc', 'shld', 'shrd', 'cmpxchg', 'xadd'}   # I1: shld/shrd, cmpxchg/xadd without LOCK
LOAD_DST = {'cmp', 'test', 'bt'}
LOAD_ONLY_1OP = {'mul', 'imul', 'div', 'idiv'}
WORD_REGS = {'ax', 'cx', 'dx', 'bx', 'sp', 'bp', 'si', 'di'} | {f'r{i}w' for i in range(8, 16)}
STUBS = ('guard', 'split', 'divide', 'align', 'stack', 'fldcw', 'x87tag', 'x87guess', 'segment', 'ldmxcsr', 'cr8', 'maskmov')   # slice1 check stubs (brk words after the body), not accesses: verify_precision.py checks them


GATHER = re.compile(r'v(?:p)?gather(d|q)(d|q|ps|pd)')
MASKMOV = re.compile(r'v(?:p)?maskmov(ps|pd|d|q)')   # (index size, element: d/ps 4 bytes, q/pd 8)
STRING = re.compile(r'(?:(?:rep|repe|repne)\s+)?(movs|stos|lods|scas|cmps)([bwdq]?)\b(.*)')
# I2: one element's accesses (movs: [RSI] then [RDI]; cmps: [RDI] then [RSI]).
STRING_ACCESSES = {'movs': ['load', 'store'], 'stos': ['store'], 'lods': ['load'], 'scas': ['load'], 'cmps': ['load', 'load']}


def rep_string(b):
    """Whether the instruction bytes `b` are a REP/REPE/REPNE string instruction: legacy prefixes including F2/F3, at most
    one REX, then a4-a7/aa-af as the last byte (the same rule as crates/host/src/admission.rs `rep_string`)."""
    i = next((k for k, x in enumerate(b) if x not in (0xf0, 0xf2, 0xf3, 0x66, 0x67, 0x26, 0x2e, 0x36, 0x3e, 0x64, 0x65)), None)
    if i is None or not any(x in (0xf2, 0xf3) for x in b[:i]): return False
    o = i + 1 if 0x40 <= b[i] <= 0x4f else i
    return o + 1 == len(b) and (0xa4 <= b[o] <= 0xa7 or 0xaa <= b[o] <= 0xaf)


def blocks(p):
    """I2: a REP string instruction ends its block, so a program with one is checked as one sub-program per block: the
    bytes and `asm`/`insns` from each block's start through its REP (the last one through the end)."""
    import ref   # tools/reference (on the path of the callers that pass programs with `asm`)
    asm = [l for l in p['asm'] if not l.endswith(':')]   # (the flow corpora list their label lines `L1:`, `Lend:` in `asm` too; `insns` has none)
    cuts = [i + 1 for i, a in enumerate(asm) if re.match(r'(rep|repe|repne)\s|lock neg\s', a)]   # (I3: LOCK NEG ends its block too)
    # I5a: LDMXCSR/STMXCSR are system instructions (a block ends before one; the resident executes it): skipped.
    system = {i for i, a in enumerate(asm) if re.match(r'(ld|st)mxcsr\s', a)}
    if not cuts and not system: return [p]
    cuts = sorted(set(cuts) | system | {i + 1 for i in system})
    sizes = [len(ref.assemble(a)) for a in asm]
    out, start = [], 0
    for c in cuts + [len(asm)]:
        if start in system: start += 1
        if c <= start: continue
        lo, hi = sum(sizes[:start]), sum(sizes[:c])
        q = dict(p, name=f"{p['name']}@{start}", code=p['code'][2 * lo:2 * hi], rip=hex(int(p['rip'], 16) + lo), asm=asm[start:c])
        if 'insns' in p: q['insns'] = p['insns'][start:c]
        out.append(q); start = c
    return out


def expected(asm):
    """[(class, width)] for one `asm` line, class in load/store/push/pop; None if the form is not understood."""
    if 'xmm' not in asm and (x := STRING.fullmatch(asm.strip())):   # (I5a: movsd/cmpsd with xmm operands are SSE)
        w = {'b': 1, 'w': 2, 'd': 4, 'q': 8}.get(x[2]) or WIDTH[re.search(r'(byte|word|dword|qword) ptr', x[3])[1]]
        return [(k, w) for k in STRING_ACCESSES[x[1]]]
    locked = asm.startswith('lock ')
    mn, _, rest = asm[5 if locked else 0:].partition(' ')
    # Gather plan (docs/restructure/gather-fast-path-plan.md): an AVX2 gather compiled inline (`--bulk`, 64-bit, no 0x67/FS/GS)
    # has one element load per element of its form, lowest first, each the element's width (FexcGatherLoad's `ldr s|d`): the
    # loads an all-active mask makes, every one a site whatever the mask holds at run time (a masked-off element skips its
    # site's word, no access: verify_precision's P5 exception). n = the form's bytes / the wider of element and index.
    if (g := GATHER.fullmatch(mn)):
        ew, iw = (8 if g[2] in ('q', 'pd') else 4), (8 if g[1] == 'q' else 4)
        return [('load', ew)] * ((32 if 'ymm' in rest else 16) // max(ew, iw))
    if (mm := MASKMOV.fullmatch(mn)):
        ew = 8 if mm[1] in ('pd', 'q') else 4
        n = (32 if 'ymm' in rest else 16) // ew
        first_op = rest.split(',', 1)[0]
        return [('store' if '[' in first_op else 'load', ew)] * n
    ops = [o.strip() for o in rest.split(',')] if rest else []
    mem = [i for i, o in enumerate(ops) if '[' in o]
    ptr = lambda o: dict(WIDTH, xmmword=16, ymmword=32)[o.split(' ptr')[0].split()[-1]]
    # I3: a LOCK read-modify-write is one operand-width atomic site; LOCK NEG loads, then
    # compare-and-swaps (patch 0016); cmpxchg8b/16b are one caspal, locked or not.
    if mn in ('cmpxchg8b', 'cmpxchg16b'):
        return [('atomic', ptr(ops[0]))]
    if locked and mn != 'xchg':
        w = ptr(ops[0])
        return [('load', w), ('atomic', w)] if mn == 'neg' else [('atomic', w)]
    if mn == 'push':
        if mem:
            return [('load', ptr(ops[0])), ('push', ptr(ops[0]))]
        return [('push', 2 if ops[0] in WORD_REGS else 8)]
    if mn in ('pushfq', 'enter'):     # I1 (enter: nesting level 0, one push of RBP)
        return [('push', 8)]
    if mn == 'leave':                # I1: a plain load of [RBP] (slice1), then RSP and RBP
        return [('load', 8)]
    if mn.startswith('prefetch'):    # a hint: no access
        return []
    if mn == 'pop':
        if mem:
            return [('pop', ptr(ops[0])), ('store', ptr(ops[0]))]
        return [('pop', 2 if ops[0] in WORD_REGS else 8)]
    # Flow corpora (gen_slice2): a direct call pushes its return address, a ret loads it from the stack, a jmp/call through
    # memory loads its qword target (and the call pushes).
    if mn == 'call':
        return [('load', 8), ('push', 8)] if mem else [('push', 8)]
    if mn == 'ret':
        return [('load', 8)]
    if mn == 'jmp' and mem:
        return [('load', 8)]
    if not mem or mn == 'lea':
        return []
    assert len(mem) == 1, asm
    i, w = mem[0], ptr(ops[mem[0]])
    if mn == 'xchg':
        return [('swap', w)]
    # I5a: an SSE form (an xmm operand, or crc32) loads its memory operand, or stores it when it is the destination; FEX
    # reads only the low 8 bytes of the 16-byte source of the unpack-low forms and pmovsx/zx's narrower operand as given.
    # I8: the VEX forms likewise (ymm operands too; VPTEST/VTESTPS/VTESTPD and VCOMISS & co. only read).
    if 'xmm' in rest or 'ymm' in rest or mn == 'crc32':
        if i == 0 and mn.removeprefix('v') not in ('ptest', 'testps', 'testpd', 'comiss', 'ucomiss', 'comisd', 'ucomisd', 'crc32'):
            return [('store', w)]
        return [('load', w)]
    # I6: an x87 memory form loads its operand, but the stores (FST/FSTP/FIST/FISTP/FISTTP, FNSTSW/FNSTCW m16).
    if mn.startswith('f'):
        return [('store' if mn in ('fst', 'fstp', 'fist', 'fistp', 'fisttp', 'fnstsw', 'fnstcw') else 'load', w)]
    if i > 0:
        return [('load', w)]
    if mn in ('mov', 'movabs', 'movnti') or mn.startswith('set'):
        return [('store', w)]
    if mn in RMW_DST:
        return [('load', w), ('store', w)]
    if mn in LOAD_DST or mn in LOAD_ONLY_1OP:
        return [('load', w)]
    return None


def x87_slot(dis, off):
    """I6: the access at `off` is an x87 stack slot in the guest-state page: `add x0, x28, xI, lsl #4` right before it."""
    return re.fullmatch(r'add x0, x28, x\d+, lsl #4', dis.get(off - 4, '')) is not None and '[x0, #0x420]' in dis[off]


def site_classes(sites):
    """guest_offset -> sorted [(class, width)], splitting fused pairs between their two guest instructions."""
    out = {}
    for s in sites:
        k, w = s['kind'], s['width']
        if k in STUBS:
            continue
        if k in ('push_pair', 'pop_pair'):
            for g in (s['guest_offset'], s['guest_offset2']):
                out.setdefault(g, []).append((k[:-5], w // 2))
        elif k in ('load', 'store', 'push', 'pop'):
            out.setdefault(s['guest_offset'], []).append((k, w))
        elif k in ('load_pair', 'store_pair') and w in (16, 32):   # I5a: MOVAPS m128's X-register pair; I8: a 32-byte Q pair
            out.setdefault(s['guest_offset'], []).append((k[:-5], w))
        else:
            out.setdefault(s['guest_offset'], []).append((k, w))
    return {g: sorted(v) for g, v in out.items()}


def native_access(w):
    """Width of a load/store mnemonic line, (direction, width, base, index, imm, writeback) or None."""
    m = re.match(r'(\w+)\s+(.*)$', w)
    if not m or not m.group(1).startswith(('ld', 'st', 'swp', 'cas')) or '[' not in m.group(2):
        return None
    mn, ops = m.group(1), m.group(2)
    base = re.search(r'\[(x\d+|sp)', ops).group(1)
    size = 1 if mn.endswith('b') else 2 if mn.endswith('h') else 4 if ops.startswith('w') else 8
    if mn.startswith('swp'):        # swpal{b,h} Rs, Rt, [Rn]: a memory xchg
        return ('swap', size, base, None, 0, 'none')
    if mn.startswith(('ldadd', 'ldclr', 'ldeor', 'ldset', 'cas')):   # I3: LOCK atomics (casp: both elements)
        return ('atomic', 2 * size if mn.startswith('casp') else size, base, None, 0, 'none')
    regs = re.findall(r'\b([wxbhsdq])(?:\d+|zr)\b', ops.split('[')[0])
    if mn.endswith('b') and mn != 'ldaddb':
        width = 1
    elif mn.endswith('h'):
        width = 2
    elif mn in ('ldrsw', 'ldursw'):
        width = 4
    else:
        width = {'w': 4, 'x': 8, 'b': 1, 'h': 2, 's': 4, 'd': 8, 'q': 16}[regs[0]]
    if mn in ('ldp', 'stp'):
        width *= 2
    idx = re.search(r'\[x\d+, (x\d+)', ops)
    imm = re.search(r'#(-?(?:0x)?[0-9a-f]+)', ops.split('[')[1])
    wb = 'pre' if ops.rstrip().endswith('!') else 'post' if re.search(r'\],\s*#', ops) else 'none'
    return ('load' if mn.startswith('ld') else 'store', width, base, int(idx.group(1)[1:]) if idx else None,
            int(imm.group(1), 0) if imm else 0, wb)


def disassemble(code, end, tmp, literals=()):
    """{offset: text}; `literals` = (offset, size) data words inside the code region, emitted as .long and not disassembled."""
    data = {o + k for o, n in literals for k in range(0, n, 4)}
    asm = ['.text', '.globl _block', '_block:'] + ['.long 0x%08x' % int.from_bytes(code[o:o + 4], 'little') for o in range(0, end, 4)]
    (tmp / 'b.s').write_text('\n'.join(asm) + '\n')
    subprocess.run(['clang', '-c', '-arch', 'arm64', str(tmp / 'b.s'), '-o', str(tmp / 'b.o')], check=True)
    dis = subprocess.run(['xcrun', 'objdump', '-d', '--no-show-raw-insn', str(tmp / 'b.o')], capture_output=True, text=True, check=True).stdout
    return {int(m.group(1), 16): re.sub(r'\s*[;<].*$', '', m.group(2)).replace('\t', ' ')
            for m in re.finditer(r'^\s*([0-9a-f]+):\s+(.*)$', dis, re.M) if int(m.group(1), 16) not in data}


def run(hexs, rip, tmp, *extra):
    r = subprocess.run([FEXC, *PROFILE, '--hex', hexs, '--rip', rip, '--bitness', '64', *extra], capture_output=True, text=True, timeout=120)
    assert r.returncode in (0, 1) and r.stdout, r.stderr   # 1 = no code (the first instruction is cut)
    return json.loads(r.stdout)


def read_object(path):
    f = Path(path).read_bytes()
    h = struct.unpack_from('<8sIIIIQ14I20sBBBBQBBHI', f, 0)
    assert h[0] == b'NFXOBJ\0\x01' and h[1] in (6, 8) and h[2] == 128 and h[3] == len(f)   # 6 (32-bit code 8): no PC table, the PC entries are FEX's RIP stream; SETTING_REGION carries RegionStop table
    (_, _, _, _, bitness, rip, gbytes, ginsns, coff, csize, body, marker, region_end, spill, soff, scount, stop_off, stop_count, roff, rcount,
     sra, nsra, profile, end_reason, settings, fbits, fcount, dcache, span_lo, pre_nzcv) = h
    if settings & 16:
        assert stop_count > 0 and stop_off >= 128 and stop_off + 8 * stop_count <= len(f)
        stops = [struct.unpack_from('<II', f, stop_off + 8 * i) for i in range(stop_count)]
    else:
        assert (stop_off, stop_count, span_lo) == (0, 0, 0)
        stops = []
    sites = [struct.unpack_from('<IIIIi20B', f, soff + 40 * i) for i in range(scount)]
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    from replay import rip_entries
    code = f[coff:coff + csize]
    n, at = struct.unpack_from('<II', code, region_end + 24)
    pcs, end = rip_entries(code, region_end + at, n)
    assert pcs is not None, 'RIP entries past the code'
    return dict(code=code, sites=sites, body=body, spill=spill, rip=rip, bitness=bitness, nsra=nsra, pcs=pcs, relocs=rcount,
                gbytes=gbytes, ginsns=ginsns, profile=profile, end_reason=end_reason, settings=settings, fbits=fbits, fcount=fcount,
                dcache=dcache, span_lo=span_lo, stops=stops, pre_nzcv=pre_nzcv, version=h[1])


END_REASONS = ['', 'end_of_input', 'block_ending_instruction', 'max_instructions', 'fex_instruction_limit', 'system_instruction',
               'unsupported_form', 'dispatch_failure', 'invalid_instruction', 'partial_decode', 'not_executable', 'bad_relocation',
               'unimplemented_instruction', 'instruction_too_long']


def object_vs_json(o, d):
    """Mismatches between the binary object header and the JSON (profile, settings, end reason, feature profile, counts)."""
    out = []
    st, g = d['settings'], d['guest']
    want = [('profile', 1 if st['profile'] == 'slice1' else 0), ('settings', st['tso'] + 2 * st['multiblock'] + 4 * st['dense_pc_table'] + 8 * st['end_marker']),
            ('end_reason', END_REASONS.index(g['end']['reason']) if g['end']['reason'] in END_REASONS else 255),
            ('ginsns', g['instructions_translated']), ('gbytes', g['bytes_translated']),
            ('fbits', sum(1 << i for i, v in enumerate(d['features']['host_features'].values()) if v)),
            ('fcount', len(d['features']['host_features'])), ('dcache', d['features']['dcache_line_log2']),
            ('pre_nzcv', d['state_abi']['state_offsets'].get('natemu_pre_nzcv_register', 0xFFFFFFFF)),
            ('pcs', [(e['native_offset'], e['guest_offset']) for e in d['pc_table']['entries']]), ('relocs', len(d['code']['relocations']))]
    for k, v in want:
        if o[k] != v:
            out.append(f'object {k}={o[k]} but JSON says {v}')
    return out


def first_cut(asm):
    """Index of the first fixture instruction slice1 must cut, else None. Taken from the generator's `asm`, never from
    fexc. None since S3e: memory xchg, the only fixture form slice1 cut, is admitted."""
    return None


def asm0_cut(p):
    return first_cut(p['asm']) == 0


def segment_check_start(site, code):
    """M2 checkpoint C: the operand check of a 'segment' site (fexc shim FexcSegmentBase), recognized exactly: the native
    offset of its first word, or None. Only its one load of the read-only record is a non-guest transfer."""
    if site['kind'] != 'segment' or site['segment'] not in ('fs', 'gs') or site.get('access_native_offset') is None:
        return None
    sub = site['access_native_offset']
    start = sub - 32
    if start < site['insn_native_offset'] or sub + 16 > len(code) or site['imm'] != sub + 12:
        return None
    record = 0xf9401821 if site['segment'] == 'fs' else 0xf9402821
    words = (0x926bab81, 0xd3557782, 0x91000442, 0xd349fc42, 0x91480021, 0xcb025821, record, 0xd360fc22,
             0xd1000042 | site['width'] << 10, 0xcb204042 | site['base_reg'] << 16)
    test, move = struct.unpack_from('<2I', code, sub + 8)
    if struct.unpack_from('<10I', code, start) != words or test & 0xfff8001f != 0xb7f80002 or move & ~31 != 0x2a0103e0:
        return None
    return start


def code_vs_sites(sites, dis, code):
    """Messages for every disagreement between the sites and the disassembly `dis` ({offset: text}): a native load/store with a
    base other than x28/sp that is no site, a site not on a load/store, and a site whose width, base, operand form, writeback or
    transfer registers differ from the instruction. Independent of the guest program (needs no `asm`)."""
    out = []
    by_off = {s['native_offset']: s for s in sites if s['kind'] not in STUBS}
    tag_reads = {start + 24 for site in sites if (start := segment_check_start(site, code)) is not None}
    native = {}
    for off, text in dis.items():
        a = native_access(text)
        # (`staddb wzr, [xN]`: a split stub's probe of a page, no access of its own: verify_precision.py checks where they are.)
        if a and off not in tag_reads and a[2] not in ('x28', 'sp') and not x87_slot(dis, off) and not text.startswith('staddb wzr,'):
            native[off] = a
    for off in sorted(set(native) | set(by_off)):
        a, s = native.get(off), by_off.get(off)
        if a and not s:
            out.append(f'native +{off} "{dis[off]}" is a load/store with a non-frame base but no site')
        elif s and not a:
            out.append(f'site at +{off} ({s["ir_op"]}) is not on a load/store: "{dis.get(off)}"')
        else:
            dirn = 'load' if s['kind'] in ('load', 'pop', 'load_pair', 'pop_pair') else s['kind'] if s['kind'] in ('swap', 'atomic') else 'store'
            if (a[0], a[1], a[2]) != (dirn, s['width'], f'x{s["base_reg"]}'):
                out.append(f'site +{off} ({s["kind"]} w{s["width"]} base x{s["base_reg"]}) vs "{dis[off]}"')
            if a[3] != s['index_reg'] or a[5] != s['writeback'] or (a[5] == 'none' and a[3] is None and a[4] != s['imm']):
                out.append(f'site +{off} operand form (index {s["index_reg"]} imm {s["imm"]} wb {s["writeback"]}) vs "{dis[off]}"')
            elif a[5] == 'pre' and not (a[4] == s['imm'] == s['writeback_delta']) or a[5] == 'post' and not (a[4] == s['writeback_delta'] and s['imm'] == 0):
                out.append(f'site +{off} writeback (imm {s["imm"]} delta {s["writeback_delta"]}) vs "{dis[off]}"')
            regs = [31 if r.endswith('zr') else int(r[1:]) for r in re.findall(r'\b([wxbhsdq](?:\d+|zr))\b', dis[off].split(' ', 1)[1].split('[')[0])]
            if s['kind'] in ('swap', 'atomic'): regs = regs[::-1]   # swpal/ld<op>al/casal Rs, Rt; the record is [Rt, Rs]
            if s['kind'] == 'atomic' and len(regs) == 4: regs = [regs[1], regs[3]]   # caspal Rs, Rs+1, Rt, Rt+1: the even ones
            if regs != s['data_regs']:
                out.append(f'site +{off} data registers {s["data_regs"]} vs "{dis[off]}"')
    return out


def check_program(p, tmp):
    problems = []
    d = run(p['code'], p['rip'], tmp, '--object', str(tmp / 'o.bin'), *p.get('extra', ()))   # (`extra`: e.g. the gathers' --bulk)
    if d['status'] == 'no_code':   # slice1: the program starts with a cut instruction
        g = d['guest']
        ok = PROFILE and g['instructions_translated'] == 0 and g['end']['reason'] == 'unsupported_form' and g['end']['rip'] == p['rip'] \
            and asm0_cut(p)
        return ([] if ok else [('ERROR', f"no code: {d.get('error')} {d.get('guest')}")]), 0
    sites = d['sites']
    insts = [i for i in d['guest']['instructions'] if i['translated']]
    asm = [l for l in p['asm'] if not l.endswith(':')]   # the flow corpora's `asm` lists label lines (`L1:`, `Lend:`) too
    want_end = 'end_of_input'
    if PROFILE:
        cut = first_cut(asm)
        if cut is not None:
            asm, want_end = asm[:cut], 'unsupported_form'
    if asm and re.match(r'(rep|repe|repne)\s|lock neg\s', asm[-1]): want_end = 'block_ending_instruction'   # I2/I3: a REP or LOCK NEG ends its block
    branch = re.compile(r'(j\w+|loop\w*|call|ret)\b')
    reason = d['guest']['end']['reason']
    if PROFILE and 0 < len(insts) < len(asm) and reason == 'block_ending_instruction' and branch.match(asm[len(insts) - 1]):
        # A flow program (gen_slice2): the unit ends at a branch it translated. Check it, then the rest as the next unit(s).
        lo = sum(i['size'] for i in insts)
        head = dict(p, asm=asm[:len(insts)], code=p['code'][:2 * lo])
        tail = dict(p, name=f"{p['name']}/{len(insts)}", asm=asm[len(insts):], code=p['code'][2 * lo:], rip=hex(int(p['rip'], 16) + lo))
        (a, x), (b, y) = check_program(head, tmp), check_program(tail, tmp)
        return a + b, x + y
    if branch.match(asm[-1]) if asm else False:
        want_end = reason if reason in (want_end, 'block_ending_instruction') else want_end   # a unit may end at its branch
    if len(insts) != len(asm) or d['guest']['end']['reason'] != want_end:
        return [('ERROR', f"translated {len(insts)} of {len(asm)} instructions, end={d['guest']['end']['reason']} (want {want_end})")], 0
    if want_end == 'unsupported_form' and int(d['guest']['end']['rip'], 16) != int(p['rip'], 16) + sum(i['size'] for i in insts):
        return [('ERROR', 'cut RIP is not the end of the last translated instruction')], 0
    offs = [i['offset'] for i in insts]

    # 1. expected vs sites
    exp = {}
    for off, a in zip(offs, asm):
        e = expected(a)
        if e is None:
            problems.append(('ERROR', f'unclassified fixture instruction: {a}'))
            continue
        if e:
            exp[off] = sorted(e)
    got = site_classes(sites)
    asm_at = {o: a for o, a in zip(offs, asm)}
    for off in sorted(set(exp) | set(got)):
        if exp.get(off) == got.get(off):
            continue
        a = asm_at.get(off, '?')
        mn = a.removeprefix('lock ').split()[0]
        msg = f'guest +{off} "{a}": expected {exp.get(off)} sites {got.get(off)}'
        if got.get(off) is None and mn in LOAD_DST:
            problems.append(('ELIMINATED', msg))
        else:
            problems.append(('ERROR', msg))
    for s in sites:
        a = asm_at.get(s['guest_offset'], '?')
        mn = a.removeprefix('lock ').split()[0]
        if s['kind'] in STUBS:
            continue
        if s['kind'] == 'load' and s['rmw'] == 'load' and s['intent'] != 'write':
            problems.append(('ERROR', f'rmw load without write intent at {s["native_offset"]}'))
        is_rmw = mn in RMW_DST and '[' in a.partition(',')[0] or (a.startswith('lock neg') and s['kind'] == 'load')
        if s['kind'] in ('load', 'store') and (s['rmw'] != 'none') != is_rmw:
            problems.append(('ERROR', f'guest +{s["guest_offset"]} "{a}": rmw={s["rmw"]} but fixture rmw={is_rmw}'))
        if s['kind'] == 'load' and s['rmw'] == 'none' and s['intent'] != 'read':
            problems.append(('ERROR', f'plain load with write intent at {s["native_offset"]}'))
        if s['kind'] in ('store', 'push', 'push_pair') and s['intent'] != 'write':
            problems.append(('ERROR', f'store without write intent at {s["native_offset"]}'))
        # I7: an FS/GS-overridden operand is FS/GS (#GP), whatever its base; the implicit stack accesses stay SS. An explicit
        # operand is SS with an RSP/RBP base (CS/DS/ES/SS prefixes are ignored: owner decision of November 3).
        seg = re.search(r'\b([cdefgs]s):\[', a)
        seg = seg and seg[1]
        ss = s['kind'] in ('push', 'pop', 'push_pair', 'pop_pair') or \
            bool((seg not in ('fs', 'gs') and re.search(r'\[(rsp|rbp)\b', a)) and s['kind'] in ('load', 'store', 'swap', 'atomic', 'load_pair', 'store_pair')) or \
            (mn in ('leave', 'ret') and s['kind'] == 'load')
        # M2 checkpoint C: in 32-bit code an FS or GS operand's sites say so.
        if s['segment'] in ('fs', 'gs') and (ss or seg != s['segment']):
            problems.append(('ERROR', f'guest +{s["guest_offset"]} "{a}": segment {s["segment"]}'))
        if s['segment'] not in ('fs', 'gs') and (s['segment'] == 'ss') != ss:
            problems.append(('ERROR', f'guest +{s["guest_offset"]} "{a}": segment {s["segment"]}'))
        if not s['located']:
            problems.append(('ERROR', f'site at {s["native_offset"]} ({s["ir_op"]}) not located in its emitted range'))

    # 2. code vs sites
    code = bytes.fromhex(d['code']['hex'])
    end = d['code']['layout']['code_region_end']
    lits = [(r['offset'], r['size']) for r in d['code']['relocations'] if r['size']]
    dis = disassemble(code, end, tmp, lits)
    problems += [('ERROR', m) for m in code_vs_sites(sites, dis, code)]

    # 3. dense vs sparse, and the binary object vs JSON
    if not PROFILE:   # slice1 refuses --sparse-pc
        sp = run(p['code'], p['rip'], tmp, '--sparse-pc')
        if sp['code']['hex'][:2 * end] != d['code']['hex'][:2 * end]:
            problems.append(('ERROR', 'sparse and dense PC tables give different code bytes'))
    o = read_object(tmp / 'o.bin')
    # M2 task 4: the object's site table also holds the x87 maps (kind 24, at an instruction's native offset + 1): compared
    # with the JSON's `x87_maps`, then set aside.
    maps = [r for r in o['sites'] if r[5] == 24]
    avx_maps = [r for r in o['sites'] if r[5] == 29]
    o['sites'] = [r for r in o['sites'] if r[5] not in (24, 29)]
    want = [(m['insn_native_offset'] | 1, m['guest_offset'], m['top'] | m['tags'] << 8, m['insn_native_offset'], int.from_bytes(bytes(m['regs'][:4]), 'little', signed=True),
             24, *m['regs'][4:]) for m in d.get('x87_maps', [])]
    if [(r[0], r[1], r[2], r[3], r[4], r[5], r[10], r[11], r[12], r[13]) for r in maps] != want:
        problems.append(('ERROR', 'object x87 maps disagree with the JSON'))
    want_avx = [(m['insn_native_offset'] | 2, m['guest_offset'], int.from_bytes(bytes(m['regs'][:4]), 'little'), m['insn_native_offset'],
                 int.from_bytes(bytes(m['regs'][4:8]), 'little', signed=True), 29, *m['regs'][8:]) for m in d.get('avx_high_maps', [])]
    if [(r[0], r[1], r[2], r[3], r[4], r[5], r[6], r[7], r[8], r[9], r[10], r[11], r[12], r[13]) for r in avx_maps] != want_avx:
        problems.append(('ERROR', 'object avx_high maps disagree with the JSON'))
    if o['code'] != code or o['spill'] != d['code']['layout']['spill_bytes'] or len(o['sites']) != len(sites) or o['rip'] != int(p['rip'], 16):
        problems.append(('ERROR', 'object header/code disagrees with the JSON'))
    kinds = ['load', 'store', 'load_pair', 'store_pair', 'push', 'pop', 'guard', 'split', 'push_pair', 'pop_pair', 'other', 'divide', 'swap', 'atomic', 'align',
             'simd', 'x87', 'pending', 'fma', 'denorm', 'stack', 'fldcw', 'x87tag', 'x87guess', 'x87map', 'segment', 'ldmxcsr', 'cr8', 'maskmov', 'avxhighmap']
    for rec, s in zip(o['sites'], sites):
        if (rec[0], rec[1], kinds[rec[5]], rec[6]) != (s['native_offset'], s['guest_offset'], s['kind'], s['width']):
            problems.append(('ERROR', f'object site {rec[:4]} disagrees with JSON {s["native_offset"]}'))
        if s['kind'] == 'segment' and (rec[7], rec[9], rec[10]) != (int(s['intent'] == 'write'), {'fs': 4, 'gs': 5}.get(s['segment']), s['base_reg']):
            problems.append(('ERROR', f'object site at {s["native_offset"]}: segment operand differs from JSON'))
        if rec[24] != int(s['located']) or rec[4] != s['imm']:
            problems.append(('ERROR', f'object site at {s["native_offset"]}: located/imm disagree with JSON'))
        link = s.get('access_native_offset') if s['kind'] in STUBS else s.get('mmio', s['guest_offset2'])   # a stub's guest_offset2 is
        # its access; a load/store site's is its M3 completion record when it has one
        if rec[2] != (0xFFFFFFFF if link is None else link):
            problems.append(('ERROR', f'object site at {s["native_offset"]}: guest_offset2/access_native_offset disagree with JSON'))
    problems += [('ERROR', m) for m in object_vs_json(o, d)]
    return problems, len(sites)


def main():
    global FEXC, KNOWN_OK, PROFILE
    args = [a for a in sys.argv[1:] if not a.startswith('--')]
    KNOWN_OK = '--known-ok' in sys.argv
    PROFILE = ['--profile', 'slice1'] if '--slice1' in sys.argv else []
    if args:
        FEXC = args[0]
    programs = fixture_programs()
    bad = 0
    count = {'ERROR': 0, 'ELIMINATED': 0}
    total = 0
    with tempfile.TemporaryDirectory() as t:
        tmp = Path(t)
        for p in programs:
            problems, n = check_program(p, tmp)
            total += n
            for kind, msg in problems:
                count[kind] += 1
                print(f"{kind:10} {p['name']}: {msg}")
            bad += any(k == 'ERROR' or (k == 'ELIMINATED' and not KNOWN_OK) for k, _ in problems)
    print(f'{len(programs)} programs, {total} sites; {count["ERROR"]} errors, {count["ELIMINATED"]} eliminated loads; '
          f'{len(programs) - bad} programs pass')
    return 1 if bad else 0


if __name__ == '__main__':
    sys.exit(main())
