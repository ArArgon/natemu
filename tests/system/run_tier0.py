#!/usr/bin/env python3
"""Deterministic verification of Tier-0 EL0 per-block execution counters and host request traces.

Cases:
- `direct-loop`: 1000-iteration linked-block loop at CPL 3 with carry flag (`adc`) and `r12`/`r13` SRA preservation.
- `computed-l1`: 500 alternating indirect calls (`jmp rdi` / `jmp r13`) hitting the 2-way L1 cache.
- `pic-shared`: CPL-3 alias pages sharing a `PIC` `TRANSLATION` (`tier0_kind == 4`, `SHARE`), verifying sum of execs.
- Entry sources (the requests' `entry` byte): the first block is asked for from EL1's own path (OTHER), the direct-loop's
  blocks from unlinked direct exits (LINK), computed-l1's indirect targets from the dispatcher's miss (MISS).
- `store-reclaim`: multi-pass sequential chain under `debug.store.code_limit = 262144` forcing multi-epoch dumps.

Writes DIR/tier0.json and DIR/results.json; exit status 1 on any failure."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402
import testkit.results as tkr  # noqa: E402
from testkit import launch, program_harness  # noqa: E402
import argparse, json, struct, sys

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path[:0] = [str(ROOT / 'tools'), str(ROOT / 'tools' / 'reference')]
import ref  # noqa: E402

CODE = 0x100000
B1, B2 = 0x102000, 0x104000
LEAF, NONLEAF = 0x67, 0x27
KIND_PLACE, KIND_COPY, KIND_POOL, KIND_SHARE = 1, 2, 3, 4
FLAG_PIC, FLAG_TRANSLATION = 512, 2048
ENTRY_OTHER, ENTRY_MISS, ENTRY_LINK, ENTRY_GUARD = 0, 1, 2, 3   # natemu_abi::execution::cache::tier0_entry


def gprs(values):
    g = [0] * 16
    for r, v in values.items():
        g[r] = v
    return 'gpr ' + ' '.join(f'{v:#x}' for v in g)


def read_blocks(path: pathlib.Path) -> list[dict]:
    raw = path.read_bytes()
    assert raw[:8] == b'T0BLK001', f'bad magic {raw[:8]!r}'
    out = []
    rec = struct.Struct('<QQQQQQQQIIIIIIIBBBBI')
    for off in range(8, len(raw), rec.size):
        (epoch, req_id, cr3, rip, ctx, gpa0, gpa1, execs,
         bid, slot, owner, flags, gbytes, cbytes, rbytes,
         kind, killed, dirty, _pad, parent_id) = rec.unpack_from(raw, off)
        out.append({
            'epoch': epoch, 'req_id': req_id, 'cr3': cr3, 'rip': rip,
            'cpl': ctx & 3, 'source_gpa0': gpa0, 'execs': execs, 'block_id': bid, 'slot': slot,
            'flags': flags, 'guest_bytes': gbytes, 'kind': kind,
            'killed': killed, 'dirty': dirty, 'parent_id': parent_id,
        })
    return out


def read_requests(path: pathlib.Path) -> list[dict]:
    raw = path.read_bytes()
    assert raw[:8] == b'T0REQ001', f'bad magic {raw[:8]!r}'
    hdr = struct.Struct('<QBBBBBBBBQQQQQQQ')
    off, out = 8, []
    while off < len(raw):
        (req_id, vcpu, cpl, src, reloc, dirty, is_blk, entry, _pad,
         cr3, rip, ctx, gpa0, gpa1, total_ns, fexc_ns) = hdr.unpack_from(raw, off)
        off += hdr.size
        blen, = struct.unpack_from('<I', raw, off)
        off += 4
        b = raw[off:off + blen]
        off += blen
        out.append({'req_id': req_id, 'vcpu': vcpu, 'cpl': cpl, 'source': src,
                    'is_block': is_blk, 'entry': entry, 'cr3': cr3, 'rip': rip, 'bytes': b})
    return out


def run_case(a, name: str, text: str, sets: dict | None = None, extra=()):
    dump = a.out / name / 'tier0_dump'
    dump.mkdir(parents=True, exist_ok=True)
    merged = {**(sets or {}), 'debug.translation.tier0_dump': str(dump)}
    r = program_harness.run_program(a, text, a.out / name, extra, launch.sets(merged), timeout=180)
    if r.returncode != 0:
        return None, [], [], f'driver exit {r.returncode}: {r.stderr.strip()[-400:]}'
    blocks = read_blocks(dump / 'blocks.bin')
    reqs = read_requests(dump / 'requests.bin')
    return r.report, blocks, reqs, None


def verify_direct_loop(a):
    asm = ref.assemble
    src = (
        'entry:\n    cmp rbx, 0\n    stc\n    je l1\n    nop\n'
        'l1:\n    adc rdx, 1\n    cmp rbx, 0\n    stc\n    je l2\n    nop\n'
        'l2:\n    adc rsi, 2\n    stc\n    dec rcx\n    jnz l1\n'
        'done:\n'
    )
    code, lab = asm(src, labels=True)
    r12v, r13v = 0x1122334455667788, 0x99aabbccddeeff01
    text = f'rip {CODE:#x}\nrflags 0x2\n{gprs({1: 1000, 12: r12v, 13: r13v})}\ncpl 3\ncode {code.hex()}\n'
    rep, blocks, reqs, err = run_case(a, 'direct-loop', text)
    if err:
        return False, err
    if rep.get('stop') != 'reached':
        return False, f'stop={rep}'
    g = [int(x, 0) for x in rep['gpr']]
    if (g[1], g[2], g[6], g[12], g[13]) != (0, 2000, 3000, r12v, r13v):
        return False, f'bad regs rcx={g[1]} rdx={g[2]} rsi={g[6]} r12={g[12]:#x} r13={g[13]:#x}'
    by_rip = {}
    for b in blocks:
        by_rip[b['rip']] = by_rip.get(b['rip'], 0) + b['execs']
    exp = {CODE + lab['entry']: 1, CODE + lab['l1']: 1000, CODE + lab['l2']: 1000}
    got = {k: by_rip.get(k, -1) for k in exp}
    if got != exp:
        return False, f'exec counts mismatch: got={got} expected={exp} reqs={len(reqs)}'
    entries = {r['rip']: r['entry'] for r in reqs if r['is_block']}
    want = {CODE + lab['entry']: ENTRY_OTHER, CODE + lab['l1']: ENTRY_LINK, CODE + lab['l2']: ENTRY_LINK}
    if {k: entries.get(k) for k in want} != want:
        return False, f'entry sources: got={ {hex(k): entries.get(k) for k in want} } expected={ {hex(k): v for k, v in want.items()} }'
    req_ids = {r['req_id'] for r in reqs}
    for k in exp:
        match = [b for b in blocks if b['rip'] == k]
        if not match or match[0]['req_id'] not in req_ids:
            return False, f'missing request join for {k:#x}'
    return True, f'counts={got} reqs={len(reqs)}'


def verify_computed_l1(a):
    asm = ref.assemble
    b1 = asm('add r8, 1\njmp r13')
    b2 = asm('add r9, 2\njmp r13')
    src = (
        f'loop:\n    lea r13, [rip + ret1]\n    mov rdi, {B1:#x}\n    jmp rdi\n'
        f'ret1:\n    lea r13, [rip + ret2]\n    mov rdi, {B2:#x}\n    jmp rdi\n'
        f'ret2:\n    dec rcx\n    jnz loop\n'
    )
    code, lab = asm(src, labels=True)
    r12v = 0xdeadbeefcafebabe
    text = (f'rip {CODE:#x}\nrflags 0x2\n{gprs({1: 500, 12: r12v})}\ncpl 3\n'
            f'code {code.hex()}\nbody {B1:#x} {b1.hex()}\nbody {B2:#x} {b2.hex()}\n')
    rep, blocks, reqs, err = run_case(a, 'computed-l1', text)
    if err:
        return False, err
    if rep.get('stop') != 'reached':
        return False, f'stop={rep}'
    g = [int(x, 0) for x in rep['gpr']]
    if (g[1], g[8], g[9], g[12]) != (0, 500, 1000, r12v):
        return False, f'bad regs rcx={g[1]} r8={g[8]} r9={g[9]} r12={g[12]:#x}'
    by_rip = {}
    for b in blocks:
        by_rip[b['rip']] = by_rip.get(b['rip'], 0) + b['execs']
    exp = {CODE + lab['loop']: 500, B1: 500, CODE + lab['ret1']: 500, B2: 500, CODE + lab['ret2']: 500}
    got = {k: by_rip.get(k, -1) for k in exp}
    if got != exp:
        return False, f'exec counts mismatch: got={got} expected={exp}'
    entries = {r['rip']: r['entry'] for r in reqs if r['is_block']}
    want = {CODE + lab['loop']: ENTRY_OTHER, B1: ENTRY_MISS, B2: ENTRY_MISS, CODE + lab['ret1']: ENTRY_MISS, CODE + lab['ret2']: ENTRY_MISS}
    if {k: entries.get(k) for k in want} != want:
        return False, f'entry sources: got={ {hex(k): entries.get(k) for k in want} } expected={ {hex(k): v for k, v in want.items()} }'
    return True, f'counts={got} reqs={len(reqs)}'


def verify_pic_shared(a):
    asm = ref.assemble
    HIGH = 0x7f12_3440_0000
    V1, V2 = HIGH + 0xb000, HIGH + 0xf000
    F_GPA, WSTACK, PML4 = 0x104000, 0x3d0000, 0x110000
    ix = lambda va, lvl: (va >> (12 + 9 * lvl)) & 511
    fn_code, fn_lab = asm('add r8, 1\ncmp r10, 0\nje inner\nnop\ninner:\nadd r9, 2\njmp r13', labels=True)
    calls = ''.join(f'lea r13, [rip + c{k}]\nmov rax, {va:#x}\njmp rax\nc{k}:\n'
                    for k, va in enumerate([V1] * 5 + [V2] * 15 + [V1] * 5))
    main_code, m_lab = asm(
        f'mov eax, {PML4:#x}\nmov cr3, rax\nsw: nop\nxor r8d, r8d\nxor r9d, r9d\nxor r10d, r10d\n{calls}',
        labels=True,
    )
    PDPT, PD, PT0, PT1, PDPTH, PDH, PTH = (PML4 + 0x1000 * k for k in range(1, 8))
    tables = {
        PML4: {0: PDPT | NONLEAF, ix(V1, 3): PDPTH | NONLEAF},
        PDPT: {0: PD | NONLEAF},
        PD: {0: PT0 | NONLEAF, 1: PT1 | NONLEAF},
        PDPTH: {ix(V1, 2): PDH | NONLEAF},
        PDH: {ix(V1, 1): PTH | NONLEAF},
        PTH: {ix(V1, 0): F_GPA | LEAF, ix(V2, 0): F_GPA | LEAF},
        PT0: {ix(v, 0): v | LEAF for v in (CODE, CODE + 0x1000)},
        PT1: {ix(v, 0): v | LEAF for v in range(0x3c0000, WSTACK, 0x1000)},
    }
    mem_items = ''.join(
        f'memory {t:#x} {b"".join(e.get(i, 0).to_bytes(8, "little") for i in range(512)).hex()}\n'
        for t, e in tables.items()
    )
    text = (f'identity\nrip {CODE:#x}\nrflags 0x2\n{gprs({4: WSTACK})}\ncpl 0\n'
            f'code {main_code.hex()}\nbody {F_GPA:#x} {fn_code.hex()}\n{mem_items}'
            f'region 0x3c0000 {WSTACK - 0x3c0000:#x}\nswitch {CODE + m_lab["sw"]:#x} 3\n')
    rep, blocks, reqs, err = run_case(a, 'pic-shared', text)
    if err:
        return False, err
    if rep.get('stop') != 'reached':
        return False, f'stop={rep}'
    g = [int(x, 0) for x in rep['gpr']]
    if (g[8], g[9]) != (25, 50):
        return False, f'bad regs r8={g[8]} r9={g[9]}'
    shares = [b for b in blocks if b['kind'] == KIND_SHARE and (b['flags'] & FLAG_PIC) and (b['flags'] & FLAG_TRANSLATION)]
    if not shares:
        return False, f'expected SHARE+PIC translation records, got kinds={set(b["kind"] for b in blocks)}'
    # Partition head vs inner: head blocks have offset 0 in page (rip & 0xfff == 0), inner have offset fn_lab['inner']
    inner_off = fn_lab['inner']
    head_execs = sum(b['execs'] for b in blocks if b['cpl'] == 3 and (b['rip'] & 0xfff) == 0 and b['rip'] >= HIGH)
    inner_execs = sum(b['execs'] for b in blocks if b['cpl'] == 3 and (b['rip'] & 0xfff) == inner_off and b['rip'] >= HIGH)
    if (head_execs, inner_execs) != (25, 25):
        return False, f'pic execs mismatch: head={head_execs} inner={inner_execs}'
    return True, f'shares={len(shares)} head_execs={head_execs} inner_execs={inner_execs}'


def verify_store_reclaim(a):
    asm = ref.assemble
    BLOCK_BASE, STRIDE, COUNT, ADDS = 0x200000, 0x180, 1000, 30
    chunk_asm = ''.join('add rax, 1\n' for _ in range(ADDS))
    body_lines = []
    block_rips = []
    for k in range(COUNT):
        va = BLOCK_BASE + k * STRIDE
        nxt = BLOCK_BASE + (k + 1) * STRIDE if k + 1 < COUNT else CODE
        if k + 1 < COUNT:
            # Conditional branch so each block ends distinctly and cannot fuse into the next.
            b = asm(f'{chunk_asm}cmp rbx, 0\nje 1f\nnop\n1:\n')
            # Append exact rel32 jmp to next block page+offset so layout stays deterministic without multi-pass linking.
            tail_va = va + len(b)
            rel = nxt - (tail_va + 5)
            b = b + b'\xe9' + rel.to_bytes(4, 'little', signed=True)
        else:
            b = asm(f'{chunk_asm}jmp r13')
        body_lines.append(f'body {va:#x} {b.hex()}')
        block_rips.append(va)
    main_code, m_lab = asm(
        f'loop:\n    lea r13, [rip + back]\n    mov rdi, {BLOCK_BASE:#x}\n    jmp rdi\n'
        f'back:\n    dec rcx\n    jnz loop\n',
        labels=True,
    )
    text = (f'rip {CODE:#x}\nrflags 0x2\n{gprs({0: 0, 1: 2, 3: 0})}\ncpl 3\n'
            f'code {main_code.hex()}\n' + '\n'.join(body_lines) + '\n')
    sets = {'debug.store.region_chunks': 1, 'debug.store.code_limit': 262144}
    rep, blocks, reqs, err = run_case(a, 'store-reclaim', text, sets=sets)
    if err:
        return False, err
    if rep.get('stop') != 'reached':
        return False, f'stop={rep}'
    g = [int(x, 0) for x in rep['gpr']]
    if (g[0], g[1]) != (2 * ADDS * COUNT, 0):
        return False, f'bad regs rax={g[0]} rcx={g[1]}'
    epochs = sorted({b['epoch'] for b in blocks})
    if len(epochs) < 2:
        return False, f'expected >=2 epochs (reclaim), got {epochs}'
    by_rip = {}
    for b in blocks:
        by_rip[b['rip']] = by_rip.get(b['rip'], 0) + b['execs']
    bad = [(va, by_rip.get(va, 0)) for va in block_rips if by_rip.get(va, 0) != 2]
    if bad:
        return False, f'reclaim exec mismatch on {len(bad)}/{COUNT} blocks, sample={bad[:5]}'
    return True, f'epochs={epochs} total_reqs={len(reqs)} blocks_seen={len(blocks)}'


def main():
    ap = program_harness.options(__doc__)
    a = ap.parse_args()
    a.host, a.runtime = program_harness.build(a)
    checks = [
        ('direct-loop', verify_direct_loop),
        ('computed-l1', verify_computed_l1),
        ('pic-shared', verify_pic_shared),
        ('store-reclaim', verify_store_reclaim),
    ]
    results, failures = [], []
    for name, fn in checks:
        if a.only and name not in a.only.split(','):
            continue
        ok, detail = fn(a)
        results.append({'case': name, 'ok': ok, 'detail': detail})
        print(f'{name}: {"ok" if ok else "FAIL"} ({detail})', flush=True)
        if not ok:
            failures.append(name)
    (a.out / 'tier0.json').write_text(json.dumps({'results': results, 'failures': failures}, indent=1) + '\n')
    tkr.from_entries([
        {'name': r['case'], 'outcome': 'match' if r['ok'] else 'fail', 'diffs': [] if r['ok'] else [r['detail']]}
        for r in results
    ]).write(a.out / 'results.json')
    return 1 if failures else 0


if __name__ == '__main__':
    testenv.require_framework(__file__)
    sys.exit(main())
