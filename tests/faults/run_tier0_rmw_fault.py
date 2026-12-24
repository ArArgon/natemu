#!/usr/bin/env python3
"""Directed regression test for Tier-0 second-page RMW #PF fault recovery with live arithmetic flags.

Covers alias write, split-store (`add`, `xadd`, `cmpxchg`), and split-lock (`lock add`, `lock xadd`, `lock cmpxchg`)
crossing `0x200ffe..0x201002` (or VA alias `0x240ffe..0x241002`) with page 1 read-only or unmapped and all 6 live
arithmetic flags right after `add` (`cf_inv = false`) and `sub` (`cf_inv = true`). The RMW's block ends at a `jmp` with
those flags live; `pushfq` reads them in the next block. The requests `fexc` got (`debug.translation.record_requests`)
show which compiler made each.

One check per matrix row (the driver Tier0RmwFault below, testkit/driver.py).
"""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
from testkit import program_harness  # noqa: E402
from testkit.launch import sets  # noqa: E402
import struct

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path[:0] = [str(ROOT / 'tools'), str(ROOT / 'tools' / 'reference'), str(ROOT / 'tools' / 'bench' / 'smp')]
import programs as P, smp  # noqa: E402
import types
import functools
from testkit.driver import Check, Driver, Group, build

CODE = 0x110000
FN_ADDR = 0x120000
FLAGS_ADDR = FN_ADDR + 0x40     # the block after the RMW's: saves the flags
PF_ADDR = 0x121000
DATA0, DATA1 = 0x200000, 0x201000
ALIAS_RW_RO0 = 0x240000         # maps DATA0 writable (0x67), +0x1000 maps DATA1 RO/unmapped
OBS_ALIAS0 = 0x250000           # permanently writable alias to inspect DATA0/DATA1 at #PF before remap
TABLES = 0x300000               # +0x0 PML4, +0x1000 PDPT, +0x2000 PD, +0x3000 PT_LO, +0x4000 PT_HI
LOG = 0x320000                  # #PF capture buffer
STACK_TOP = 0x341000
IDT, IDTR = 0x350000, 0x351000

NONLEAF, LEAF_RW, LEAF_RO = 0x27, 0x67, 0x65
ARITH_MASK = 0x8d5              # CF(0) PF(2) AF(4) ZF(6) SF(7) OF(11)


def _parity(byte):
    return int(bin(byte & 0xff).count('1') % 2 == 0)


def _flags32_add(a, b):
    a, b = a & 0xffffffff, b & 0xffffffff
    s = a + b
    r = s & 0xffffffff
    cf = 1 if s >> 32 else 0
    pf = 4 * _parity(r)
    af = 16 if ((a ^ b ^ r) & 0x10) else 0
    zf = 64 if r == 0 else 0
    sf = 128 if (r & 0x8000_0000) else 0
    of = 0x800 if (((a ^ r) & (b ^ r)) & 0x8000_0000) else 0
    return r, cf | pf | af | zf | sf | of


def _flags32_sub(a, b):
    a, b = a & 0xffffffff, b & 0xffffffff
    d = a - b
    r = d & 0xffffffff
    cf = 1 if a < b else 0
    pf = 4 * _parity(r)
    af = 16 if ((a ^ b ^ r) & 0x10) else 0
    zf = 64 if r == 0 else 0
    sf = 128 if (r & 0x8000_0000) else 0
    of = 0x800 if (((a ^ b) & (a ^ r)) & 0x8000_0000) else 0
    return r, cf | pf | af | zf | sf | of


def _qwords(entries):
    return b''.join(entries.get(k, 0).to_bytes(8, 'little') for k in range(512))


def _page_tables(fault_mode):
    p1_pte = LEAF_RO if fault_mode == 'ro' else 0
    pt_lo = {k: (k << 12) | LEAF_RW for k in range(256, 512)}          # 0x100000..0x1fffff
    pt_hi = {k: (0x200000 + (k << 12)) | LEAF_RW for k in range(512)}  # 0x200000..0x3fffff
    pt_hi[1] = DATA1 | p1_pte                                          # 0x201000 (RO or unmapped)
    pt_hi[0x40] = DATA0 | LEAF_RW                                      # 0x240000 -> DATA0 writable alias
    pt_hi[0x41] = DATA1 | p1_pte                                       # 0x241000 -> DATA1 RO/unmapped alias
    pt_hi[0x50] = DATA0 | LEAF_RW                                      # 0x250000 -> DATA0 permanent RW observer
    pt_hi[0x51] = DATA1 | LEAF_RW                                      # 0x251000 -> DATA1 permanent RW observer
    return [
        (TABLES, _qwords({0: (TABLES + 0x1000) | NONLEAF})),
        (TABLES + 0x1000, _qwords({0: (TABLES + 0x2000) | NONLEAF})),
        (TABLES + 0x2000, _qwords({0: (TABLES + 0x3000) | NONLEAF, 1: (TABLES + 0x4000) | NONLEAF})),
        (TABLES + 0x3000, _qwords(pt_lo)),
        (TABLES + 0x4000, _qwords(pt_hi)),
    ]


def _gate(addr):
    lo = addr & 0xffff | 0x08 << 16 | 0x8e << 40 | (addr >> 16 & 0xffff) << 48
    return lo.to_bytes(8, 'little') + (addr >> 32).to_bytes(8, 'little')


def _requested_rips(stream):
    """The RIPs of the requests in a `debug.translation.record_requests` stream: per request u32 length, u32 length of the
    NUL-terminated arguments, the arguments, the guest bytes."""
    data, at, rips = stream.read_bytes() if stream.exists() else b'', 0, set()
    while at < len(data):
        size, n = struct.unpack_from('<II', data, at)
        args = data[at + 8:at + 8 + n].split(b'\0')
        rips.add(int(args[args.index(b'--rip') + 1], 16))
        at += 4 + size
    return rips


def _expected_rmw(op, init_val, operand, eax_in):
    if op in ('add', 'lock-add'):
        mem_out, post_flags = _flags32_add(init_val, operand)
        return mem_out, post_flags, eax_in, operand
    if op in ('xadd', 'lock-xadd'):
        mem_out, post_flags = _flags32_add(init_val, operand)
        return mem_out, post_flags, eax_in, init_val
    if op in ('cmpxchg', 'lock-cmpxchg'):
        _, post_flags = _flags32_sub(eax_in, init_val)
        if eax_in == init_val:
            return operand, post_flags, init_val, operand
        return init_val, post_flags, init_val, operand
    raise ValueError(op)


def _result_problems(op, init_val, operand, eax_in, g):
    """What is wrong with the registers, memory and flags the recovered RMW left (`g`: the final general registers, the
    observer's copies of EAX, the flags and the memory already in r8..r11). ECX is XADD's loaded value; ADD and CMPXCHG
    leave it as it was."""
    want_mem, want_post_flags, want_eax, want_ecx = _expected_rmw(op, init_val, operand, eax_in)
    problems = []
    if g['r8'] != want_eax or g['r10'] != want_mem or g['r11'] != want_mem:
        problems.append(
            f"post-recovery mismatch: eax={g['r8']:#x} (want {want_eax:#x}) "
            f"obs={g['r10']:#x} alias={g['r11']:#x} (want {want_mem:#x})"
        )
    if g['rcx'] != want_ecx:
        problems.append(f"post-recovery rcx={g['rcx']:#x}, want {want_ecx:#x}")
    if (g['r9'] & ARITH_MASK) != want_post_flags:
        problems.append(f"post-recovery RFLAGS={g['r9'] & ARITH_MASK:#x}, want {want_post_flags:#x}")
    return problems


def _matrix():
    """(the instruction of each op, the rows)"""
    rmw_asm = {
        'add': 'add dword [rdi], ecx',
        'xadd': 'xadd dword [rdi], ecx',
        'cmpxchg': 'cmpxchg dword [rdi], ecx',
        'lock-add': 'lock add dword [rdi], ecx',
        'lock-xadd': 'lock xadd dword [rdi], ecx',
        'lock-cmpxchg': 'lock cmpxchg dword [rdi], ecx',
    }
    flag_cases = [
        ('add-c1', 'add r10d, r11d', 0x8000_0008, 0x8000_0009, _flags32_add(0x8000_0008, 0x8000_0009)[1]),
        ('add-c0', 'add r10d, r11d', 0x7fff_ffff, 0x0000_0002, _flags32_add(0x7fff_ffff, 0x0000_0002)[1]),
        ('sub-c1', 'sub r10d, r11d', 0x7fff_ff01, 0x8000_0002, _flags32_sub(0x7fff_ff01, 0x8000_0002)[1]),
        ('sub-c0', 'sub r10d, r11d', 0x8000_0000, 0x0000_0001, _flags32_sub(0x8000_0000, 0x0000_0001)[1]),
    ]
    # Test every op across (ro, unmap), (direct VA 0x200ffe vs alias VA 0x240ffe), and both cf_inv polarities.
    matrix = []
    for op in ('add', 'xadd', 'cmpxchg', 'lock-add', 'lock-xadd', 'lock-cmpxchg'):
        for flag_tag, pre_insn, lhs, rhs, pre_flags in flag_cases:
            if op in ('add', 'lock-add') and flag_tag in ('add-c1', 'sub-c1'):
                matrix.append((op, 'ro', DATA0 + 0xffe, flag_tag, pre_insn, lhs, rhs, pre_flags))
                matrix.append((op, 'unmap', DATA0 + 0xffe, flag_tag, pre_insn, lhs, rhs, pre_flags))
            elif op in ('xadd', 'lock-xadd') and flag_tag in ('add-c0', 'sub-c1', 'sub-c0'):
                matrix.append((op, 'ro', DATA0 + 0xffe, flag_tag, pre_insn, lhs, rhs, pre_flags))
                if flag_tag == 'sub-c1':
                    matrix.append((op, 'ro', ALIAS_RW_RO0 + 0xffe, flag_tag, pre_insn, lhs, rhs, pre_flags))
            elif op in ('cmpxchg', 'lock-cmpxchg') and flag_tag in ('add-c1', 'sub-c1', 'sub-c0'):
                matrix.append((op, 'ro', DATA0 + 0xffe, flag_tag, pre_insn, lhs, rhs, pre_flags))
                if flag_tag == 'sub-c0':
                    matrix.append((op, 'unmap', ALIAS_RW_RO0 + 0xffe, flag_tag, pre_insn, lhs, rhs, pre_flags))
    return rmw_asm, matrix


def _tag(op, fault_mode, target_ptr, flag_tag):
    return f"tier0/{op}/{'alias-' if target_ptr >= ALIAS_RW_RO0 else 'dir-'}{fault_mode}/{flag_tag}"


def check_row(a, host, runtime, rmw_asm, row):
    """The problems of one row of the matrix."""
    op, fault_mode, target_ptr, flag_tag, pre_insn, lhs, rhs, pre_flags = row
    init_val = 0x1234_5678
    operand = 0x0102_0304
    eax_in = init_val
    pte_p1 = TABLES + 0x4000 + 8
    pte_a1 = TABLES + 0x4000 + 0x41 * 8

    is_alias = target_ptr >= ALIAS_RW_RO0
    tag = _tag(op, fault_mode, target_ptr, flag_tag)
    fault_va = (ALIAS_RW_RO0 if is_alias else DATA0) + 0x1000
    want_err = 3 if fault_mode == 'ro' else 2
    pte_unfixed = DATA1 | (LEAF_RO if fault_mode == 'ro' else 0)

    fn_bytes = P.asm(
        f'org {FN_ADDR:#x}\n'
        f'    {pre_insn}\n'
        f'rmw_at:\n'
        f'    {rmw_asm[op]}\n'
        f'    jmp {FLAGS_ADDR:#x}\n'
    )
    assert len(fn_bytes) <= FLAGS_ADDR - FN_ADDR
    fn_bytes = fn_bytes.ljust(FLAGS_ADDR - FN_ADDR, b'\xcc') + P.asm(f'org {FLAGS_ADDR:#x}\n    pushfq\n    pop rbx\n    ret\n')
    rmw_rip = FN_ADDR + len(P.asm(f'org {FN_ADDR:#x}\n    {pre_insn}\n'))

    main_src = f"""org {CODE:#x}
    mov rax, {TABLES:#x}
    mov cr3, rax
    lidt [{IDTR:#x}]
    mov rsp, {STACK_TOP:#x}
    mov dword [{OBS_ALIAS0 + 0xffe:#x}], {init_val:#x}
    mov qword [{LOG:#x}], 0
    mov qword [{LOG + 0x08:#x}], 0
    mov qword [{LOG + 0x10:#x}], 0
    mov qword [{LOG + 0x18:#x}], 0
    mov qword [{LOG + 0x20:#x}], 0
    mov qword [{LOG + 0x28:#x}], 0
    mov qword [{pte_p1:#x}], {pte_unfixed:#x}
    mov qword [{pte_a1:#x}], {pte_unfixed:#x}
    mov rax, {DATA1:#x}
    invlpg [rax]
    mov rax, {ALIAS_RW_RO0 + 0x1000:#x}
    invlpg [rax]
    mov dword [{OBS_ALIAS0 + 0xffe:#x}], {init_val:#x}
    mov r10d, {lhs:#x}
    mov r11d, {rhs:#x}
    mov eax, {eax_in:#x}
    mov ecx, {operand:#x}
    mov rdi, {target_ptr:#x}
    mov rdx, {FN_ADDR:#x}
    call rdx
    mov r8d, eax
    mov r9, rbx
    mov r10d, dword [{OBS_ALIAS0 + 0xffe:#x}]
    mov r11d, dword [{target_ptr:#x}]
"""
    main_bytes = P.asm(main_src)
    pf_bytes = P.asm(f"""org {PF_ADDR:#x}
    push rax
    inc qword [{LOG:#x}]
    mov rax, cr2
    mov qword [{LOG + 0x08:#x}], rax
    invlpg [rax]
    mov rax, [rsp + 8]
    mov qword [{LOG + 0x10:#x}], rax
    mov rax, [rsp + 16]
    mov qword [{LOG + 0x18:#x}], rax
    mov rax, [rsp + 32]
    mov qword [{LOG + 0x20:#x}], rax
    mov eax, dword [{OBS_ALIAS0 + 0xffe:#x}]
    mov qword [{LOG + 0x28:#x}], rax
    mov qword [{pte_p1:#x}], {DATA1 | LEAF_RW:#x}
    mov qword [{pte_a1:#x}], {DATA1 | LEAF_RW:#x}
    pop rax
    add rsp, 8
    iretq
""")
    end_rip = CODE + len(main_bytes)

    idt_bytes = b''.join(_gate(PF_ADDR) if k == 14 else bytes(16) for k in range(256))
    data0_page = bytearray(0x1000)
    data1_page = bytearray(0x1000)
    data0_page[0xffe:0x1000] = init_val.to_bytes(4, 'little')[:2]
    data1_page[0x000:0x002] = init_val.to_bytes(4, 'little')[2:]
    mem = _page_tables(fault_mode) + [
        (DATA0, bytes(data0_page)),
        (DATA1, bytes(data1_page)),
        (IDT, idt_bytes),
        (IDTR, (0xfff).to_bytes(2, 'little') + IDT.to_bytes(8, 'little')),
        (LOG, bytes(0x1000)),
    ]
    lines = [
        'identity',
        f'body {CODE:#x} {main_bytes.hex()}',
        f'body {FN_ADDR:#x} {fn_bytes.hex()}',
        f'body {PF_ADDR:#x} {pf_bytes.hex()}',
    ] + [f'memory {a:#x} {b.hex()}' for a, b in mem] + [
        f'region {STACK_TOP - 0x1000:#x} 0x1000',
        'cpu',
        f'rip {CODE:#x}',
        'rflags 0x2',
        'cpl 0',
        'if 0',
        'gpr ' + ' '.join(hex(STACK_TOP) if r == 'rsp' else '0x0' for r in P.REGS),
    ]
    text = '\n'.join(lines) + '\n'
    work = a.out / 'work' / tag.replace('/', '-')
    work.mkdir(parents=True, exist_ok=True)
    stream = (work / 'requests.stream').resolve()
    stream.unlink(missing_ok=True)
    rc, out, err = program_harness.driver(host, runtime, a.fexc, text, work, ['--compile-deadline-ms', '30000'], timeout=60, shape=True,
                             launch=a.launch, sets=sets({'debug.translation.record_requests': stream}))
    problems = []
    if rc != 0 or not out:
        problems.append(f'driver exit {rc}: {err.strip()[-600:]}')
    else:
        c = (out.get('cpus') or [out])[0]
        if c['stop'] != 'reached' or smp.num(c['rip']) != end_rip:
            t0 = c.get('stats', {}).get('k1', {}).get('tier0', {})
            problems.append(f"stopped {c['stop']} {c['reason']} at {c['rip']} (want {end_rip:#x}) tier0={t0}")
        if not problems:
            g = {r: smp.num(c['gpr'][idx]) for idx, r in enumerate(P.REGS)}
            log_bytes = next(smp.region_bytes(r) for r in c['memory'] if smp.num(r['addr']) == LOG)
            pf_cnt, pf_cr2, pf_err, pf_rip, pf_rf, pf_pre_mem = (
                int.from_bytes(log_bytes[i * 8:(i + 1) * 8], 'little') for i in range(6)
            )
            if pf_cnt != 1 or pf_cr2 != fault_va or pf_err != want_err or pf_rip != rmw_rip:
                problems.append(
                    f'#PF mismatch: cnt={pf_cnt} (want 1) cr2={pf_cr2:#x} (want {fault_va:#x}) '
                    f'err={pf_err} (want {want_err}) rip={pf_rip:#x} (want {rmw_rip:#x})'
                )
            if pf_pre_mem != init_val:
                problems.append(f'pre-#PF partial store leak: [0x200ffe]={pf_pre_mem:#x}, want {init_val:#x}')
            if (pf_rf & ARITH_MASK) != pre_flags:
                problems.append(
                    f'pre-#PF RFLAGS={pf_rf & ARITH_MASK:#x}, want {pre_flags:#x} (cf_inv polarity bug?)'
                )
            problems += _result_problems(op, init_val, operand, eax_in, g)
            t0 = c['stats']['k1'].get('tier0', {})
            asked = _requested_rips(stream)
            # Tier-0 makes all 8 non-system blocks (the RMW's and `pushfq`'s among them), and fexc never sees the RMW
            # block; system instructions (`mov cr3`, `lidt`, `invlpg`, `iretq`) still appear in `asked` to show that
            # the request stream records.
            if FN_ADDR in asked or not asked or t0.get('blocks_compiled') != 8 or c['stats']['steps'] != 0:
                problems.append(f"the RMW block {FN_ADDR:#x} is not Tier-0's: asked of fexc {sorted(map(hex, asked))}, "
                                f"steps={c['stats']['steps']}, tier0={t0} (want 8 blocks compiled)")
    return problems


@functools.cache
def _by_name():
    rmw_asm, matrix = _matrix()
    rows = {_tag(*r[:4]): r for r in matrix}
    assert len(rows) == len(matrix)
    return rmw_asm, rows


class Tier0RmwFault(Driver):
    def groups(self, ctx, case):
        for name in _by_name()[1]: yield Group(name)

    def run(self, ctx, case, group):
        rmw_asm, rows = _by_name()
        a = types.SimpleNamespace(fexc=ctx.need('fexc'), out=ctx.out, launch=ctx.launch_file)
        host, runtime = build('natemu')
        problems = check_row(a, host, runtime, rmw_asm, rows[group.name])
        ctx.check(Check(group.name, 'fail' if problems else 'match', [str(p) for p in problems]))
