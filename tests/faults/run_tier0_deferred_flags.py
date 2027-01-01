#!/usr/bin/env python3
"""End-to-end HVF fault-injection regression tests for Tier-0 deferred PF/AF and FullTest recovery.

Exercises real `#PF`, split-store `#PF`, hardware watchpoint `#DB`, and `TF` single-step `#DB`
inside EL1 Tier-0 blocks where `PF`/`AF` (or all 6 flags via `cbz` `FullTest`/`FullZero`) are
deferred across faulting `Site`s, asserting exact 6-bit architectural `RFLAGS` delivered on the
x86-64 IDT exception frame and verified Tier-0 compilation (never compiled by `fexc`).
"""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402
from testkit import program_harness  # noqa: E402
from testkit.launch import sets  # noqa: E402
from testkit.driver import Check, Driver, Group, build  # noqa: E402
import struct
import types

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path[:0] = [str(ROOT / 'tools'), str(ROOT / 'tools' / 'reference'), str(ROOT / 'tools' / 'bench' / 'smp')]
import programs as P, smp  # noqa: E402

CODE = 0x110000
FN_ADDR = 0x120000
PF_ADDR = 0x121000
DB_ADDR = 0x122000
DATA0, DATA1 = 0x200000, 0x201000
TABLES = 0x300000
LOG = 0x320000
STACK_TOP = 0x341000
IDT, IDTR = 0x350000, 0x351000

NONLEAF, LEAF_RW, LEAF_RO = 0x27, 0x67, 0x65
ARITH_MASK = 0x8d5  # CF(0) PF(2) AF(4) ZF(6) SF(7) OF(11)


def _parity(byte):
    return int(bin(byte & 0xff).count('1') % 2 == 0)


def _szp64(v):
    v &= 0xffff_ffff_ffff_ffff
    return (64 if v == 0 else 0) | (128 if (v >> 63) else 0) | (4 * _parity(v))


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
    return cf | pf | af | zf | sf | of


def _flags32_sub(a, b):
    a, b = a & 0xffffffff, b & 0xffffffff
    r = (a - b) & 0xffffffff
    cf = 1 if a < b else 0
    pf = 4 * _parity(r)
    af = 16 if ((a ^ b ^ r) & 0x10) else 0
    zf = 64 if r == 0 else 0
    sf = 128 if (r & 0x8000_0000) else 0
    of = 0x800 if (((a ^ b) & (a ^ r)) & 0x8000_0000) else 0
    return cf | pf | af | zf | sf | of


def _qwords(entries):
    return b''.join(entries.get(k, 0).to_bytes(8, 'little') for k in range(512))


def _page_tables(p1_pte):
    pt_lo = {k: (k << 12) | LEAF_RW for k in range(256, 512)}
    pt_hi = {k: (0x200000 + (k << 12)) | LEAF_RW for k in range(512)}
    pt_hi[1] = DATA1 | p1_pte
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
    data, at, rips = stream.read_bytes() if stream.exists() else b'', 0, set()
    while at < len(data):
        size, n = struct.unpack_from('<II', data, at)
        args = data[at + 8:at + 8 + n].split(b'\0')
        rips.add(int(args[args.index(b'--rip') + 1], 16))
        at += 4 + size
    return rips


def _pf_cases():
    return {
        'pf-test-cbz-load': dict(
            p1_pte=0,
            setup='mov rax, 0x201001\n',  # odd parity -> PF=0, ZF=0, SF=0, AF=0, CF=0, OF=0
            fn_prefix='test rax, rax\nje skip\n',
            fn_fault='mov rcx, [rax + 8]\n',
            fn_suffix='xor edx, edx\nskip:\nret\n',
            want_flags=_szp64(0x201001),
            want_cr2=0x201009,
            want_err=0,
        ),
        'pf-test-cbz-load-even': dict(
            p1_pte=0,
            setup='mov rax, 0x201003\n',  # even parity -> PF=1
            fn_prefix='test rax, rax\nje skip\n',
            fn_fault='mov rcx, [rax + 8]\n',
            fn_suffix='xor edx, edx\nskip:\nret\n',
            want_flags=_szp64(0x201003),
            want_cr2=0x20100b,
            want_err=0,
        ),
        'pf-cmp-imm-jcc-store': dict(
            p1_pte=LEAF_RO,
            setup='mov eax, 0x10\nmov ecx, 0x11223344\nmov rdi, 0x201000\n',
            fn_prefix='cmp eax, 0x15\nje skip\n',
            fn_fault='mov dword [rdi], ecx\n',
            fn_suffix='xor edx, edx\nskip:\nret\n',
            want_flags=_flags32_sub(0x10, 0x15),
            want_cr2=0x201000,
            want_err=3,
        ),
        'pf-add-reg-store': dict(
            p1_pte=LEAF_RO,
            setup='mov eax, 0x0f\nmov ebx, 0x01\nmov ecx, 0x55667788\nmov rdi, 0x201000\n',
            fn_prefix='add eax, ebx\n',
            fn_fault='mov dword [rdi], ecx\n',
            fn_suffix='xor edx, edx\nret\n',
            want_flags=_flags32_add(0x0f, 0x01),
            want_cr2=0x201000,
            want_err=3,
        ),
        'pf-sub-imm-jcc-store': dict(
            p1_pte=LEAF_RO,
            setup='mov eax, 0x10\nmov ecx, 0xaabbccdd\nmov rdi, 0x201000\n',
            fn_prefix='sub eax, 0x17\nje skip\n',
            fn_fault='mov dword [rdi], ecx\n',
            fn_suffix='xor edx, edx\nskip:\nret\n',
            want_flags=_flags32_sub(0x10, 0x17),
            want_cr2=0x201000,
            want_err=3,
        ),
        'pf-xor-zero-clobber-store': dict(
            p1_pte=LEAF_RO,
            setup='mov eax, 0xdeadbeef\nmov ecx, 0x12345678\nmov rdi, 0x201000\n',
            fn_prefix='xor eax, eax\nmov eax, 7\n',
            fn_fault='mov dword [rdi], ecx\n',
            fn_suffix='xor edx, edx\nret\n',
            want_flags=64 | 4,  # ZF | PF
            want_cr2=0x201000,
            want_err=3,
        ),
        'pf-cmp-mem-imm-jcc-store': dict(
            p1_pte=LEAF_RO,
            setup=f'mov dword [{DATA0 + 0x200:#x}], 0x10\nmov rsi, {DATA0 + 0x200:#x}\nmov ecx, 0x99887766\nmov rdi, 0x201000\n',
            fn_prefix='cmp dword [rsi], 0x15\nje skip\n',
            fn_fault='mov dword [rdi], ecx\n',
            fn_suffix='xor edx, edx\nskip:\nret\n',
            want_flags=_flags32_sub(0x10, 0x15),
            want_cr2=0x201000,
            want_err=3,
        ),
        'split-test-cbz-store': dict(
            p1_pte=LEAF_RO,
            setup=f'mov rax, 0x8000000000000001\nmov ecx, 0x13572468\nmov rdi, {DATA0 + 0xffe:#x}\n',
            fn_prefix='test rax, rax\nje skip\n',
            fn_fault='mov dword [rdi], ecx\n',
            fn_suffix='xor edx, edx\nskip:\nret\n',
            want_flags=_szp64(0x8000000000000001),
            want_cr2=0x201000,
            want_err=3,
        ),
    }


def _run_pf_case(a, host, runtime, name, spec):
    pte_p1 = TABLES + 0x4000 + 8
    fn_asm = f'org {FN_ADDR:#x}\n' + spec['fn_prefix'] + spec['fn_fault'] + spec['fn_suffix']
    fn_bytes = P.asm(fn_asm)
    fault_rip = FN_ADDR + len(P.asm(f'org {FN_ADDR:#x}\n' + spec['fn_prefix'] + 'skip:\n'))

    main_bytes = P.asm(f"""org {CODE:#x}
    mov rax, {TABLES:#x}
    mov cr3, rax
    lidt [{IDTR:#x}]
    mov rsp, {STACK_TOP:#x}
    mov qword [{LOG:#x}], 0
    mov qword [{LOG + 0x08:#x}], 0
    mov qword [{LOG + 0x10:#x}], 0
    mov qword [{LOG + 0x18:#x}], 0
    mov qword [{LOG + 0x20:#x}], 0
    mov qword [{pte_p1:#x}], {DATA1 | spec['p1_pte']:#x}
    mov rax, {DATA1:#x}
    invlpg [rax]
    {spec['setup']}
    mov r10, {FN_ADDR:#x}
    call r10
""")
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
    mov qword [{pte_p1:#x}], {DATA1 | LEAF_RW:#x}
    pop rax
    add rsp, 8
    iretq
""")
    end_rip = CODE + len(main_bytes)
    idt_bytes = b''.join(_gate(PF_ADDR) if k == 14 else bytes(16) for k in range(256))
    mem = _page_tables(spec['p1_pte']) + [
        (DATA0, bytes(0x1000)),
        (DATA1, bytes(0x1000)),
        (IDT, idt_bytes),
        (IDTR, (0xfff).to_bytes(2, 'little') + IDT.to_bytes(8, 'little')),
        (LOG, bytes(0x1000)),
    ]
    text = '\n'.join([
        'identity',
        f'body {CODE:#x} {main_bytes.hex()}',
        f'body {FN_ADDR:#x} {fn_bytes.hex()}',
        f'body {PF_ADDR:#x} {pf_bytes.hex()}',
    ] + [f'memory {addr:#x} {b.hex()}' for addr, b in mem] + [
        f'region {STACK_TOP - 0x1000:#x} 0x1000',
        'cpu',
        f'rip {CODE:#x}',
        'rflags 0x2',
        'cpl 0',
        'if 0',
        'gpr ' + ' '.join(hex(STACK_TOP) if r == 'rsp' else '0x0' for r in P.REGS),
    ]) + '\n'
    work = a.out / 'work' / name
    work.mkdir(parents=True, exist_ok=True)
    stream = (work / 'requests.stream').resolve()
    stream.unlink(missing_ok=True)
    rc, out, err = program_harness.driver(
        host, runtime, a.fexc, text, work, ['--compile-deadline-ms', '30000'],
        timeout=60, shape=True, launch=a.launch,
        sets=sets({'debug.translation.record_requests': stream}),
    )
    problems = []
    if rc != 0 or not out:
        return [f'driver exit {rc}: {err.strip()[-600:]}']
    c = (out.get('cpus') or [out])[0]
    if c['stop'] != 'reached' or smp.num(c['rip']) != end_rip:
        return [f"stopped {c['stop']} {c['reason']} at {c['rip']} (want {end_rip:#x})"]
    log_bytes = next(smp.region_bytes(r) for r in c['memory'] if smp.num(r['addr']) == LOG)
    pf_cnt, pf_cr2, pf_err, pf_rip, pf_rf = (
        int.from_bytes(log_bytes[i * 8:(i + 1) * 8], 'little') for i in range(5)
    )
    if pf_cnt != 1 or pf_cr2 != spec['want_cr2'] or pf_err != spec['want_err'] or pf_rip != fault_rip:
        problems.append(
            f'#PF mismatch: cnt={pf_cnt} cr2={pf_cr2:#x} (want {spec["want_cr2"]:#x}) '
            f'err={pf_err} (want {spec["want_err"]}) rip={pf_rip:#x} (want {fault_rip:#x})'
        )
    if (pf_rf & ARITH_MASK) != spec['want_flags']:
        problems.append(f'#PF RFLAGS={pf_rf & ARITH_MASK:#x}, want {spec["want_flags"]:#x}')
    asked = _requested_rips(stream)
    if FN_ADDR in asked:
        problems.append(f'FN_ADDR {FN_ADDR:#x} was compiled by fexc instead of Tier-0: {sorted(map(hex, asked))}')
    return problems


def _run_watchpoint_case(a, host, runtime):
    """Hardware DR0 write watchpoint on a deferred AddReg store site -> watch::hit -> step_from -> #DB."""
    watch_va = DATA0 + 0x100
    want_flags = _flags32_add(0x0f, 0x01)
    fn_bytes = P.asm(f"""org {FN_ADDR:#x}
    add eax, ebx
    mov dword [rdi], ecx
    xor edx, edx
    ret
""")
    after_store_rip = FN_ADDR + len(P.asm(f'org {FN_ADDR:#x}\nadd eax, ebx\nmov dword [rdi], ecx\n'))
    main_bytes = P.asm(f"""org {CODE:#x}
    mov rax, {TABLES:#x}
    mov cr3, rax
    lidt [{IDTR:#x}]
    mov rsp, {STACK_TOP:#x}
    mov qword [{LOG:#x}], 0
    mov qword [{LOG + 0x08:#x}], 0
    mov qword [{LOG + 0x10:#x}], 0
    ; First call with DR7=0 compiles FN_ADDR as a cached Tier-0 block.
    mov eax, 0x01
    mov ebx, 0x02
    mov ecx, 0x12345678
    mov rdi, {DATA0 + 0x200:#x}
    mov r10, {FN_ADDR:#x}
    call r10
    ; Now arm hardware write watchpoint on DATA0 + 0x100 and re-enter the cached Tier-0 block.
    mov rax, {watch_va:#x}
    mov dr0, rax
    xor eax, eax
    mov dr6, rax
    mov rax, 0x000d0002
    mov dr7, rax
    mov eax, 0x0f
    mov ebx, 0x01
    mov ecx, 0xdeadbeef
    mov rdi, {watch_va:#x}
    mov r10, {FN_ADDR:#x}
    call r10
    xor eax, eax
    mov dr7, rax
""")
    db_bytes = P.asm(f"""org {DB_ADDR:#x}
    push rax
    inc qword [{LOG:#x}]
    mov rax, [rsp + 8]
    mov qword [{LOG + 0x08:#x}], rax
    mov rax, [rsp + 24]
    mov qword [{LOG + 0x10:#x}], rax
    xor eax, eax
    mov dr6, rax
    pop rax
    iretq
""")
    end_rip = CODE + len(main_bytes)
    idt_bytes = b''.join(_gate(DB_ADDR) if k == 1 else bytes(16) for k in range(256))
    mem = _page_tables(LEAF_RW) + [
        (DATA0, bytes(0x1000)),
        (DATA1, bytes(0x1000)),
        (IDT, idt_bytes),
        (IDTR, (0xfff).to_bytes(2, 'little') + IDT.to_bytes(8, 'little')),
        (LOG, bytes(0x1000)),
    ]
    text = '\n'.join([
        'identity',
        f'body {CODE:#x} {main_bytes.hex()}',
        f'body {FN_ADDR:#x} {fn_bytes.hex()}',
        f'body {DB_ADDR:#x} {db_bytes.hex()}',
    ] + [f'memory {addr:#x} {b.hex()}' for addr, b in mem] + [
        f'region {STACK_TOP - 0x1000:#x} 0x1000',
        'cpu',
        f'rip {CODE:#x}',
        'rflags 0x2',
        'cpl 0',
        'if 0',
        'gpr ' + ' '.join(hex(STACK_TOP) if r == 'rsp' else '0x0' for r in P.REGS),
    ]) + '\n'
    work = a.out / 'work' / 'watchpoint-add-reg-store'
    work.mkdir(parents=True, exist_ok=True)
    stream = (work / 'requests.stream').resolve()
    stream.unlink(missing_ok=True)
    rc, out, err = program_harness.driver(
        host, runtime, a.fexc, text, work, ['--compile-deadline-ms', '30000'],
        timeout=60, shape=True, launch=a.launch,
        sets=sets({'debug.translation.record_requests': stream}),
    )
    if rc != 0 or not out:
        return [f'driver exit {rc}: {err.strip()[-600:]}']
    c = (out.get('cpus') or [out])[0]
    if c['stop'] != 'reached' or smp.num(c['rip']) != end_rip:
        return [f"stopped {c['stop']} {c['reason']} at {c['rip']} (want {end_rip:#x})"]
    log_bytes = next(smp.region_bytes(r) for r in c['memory'] if smp.num(r['addr']) == LOG)
    db_cnt, db_rip, db_rf = (int.from_bytes(log_bytes[i * 8:(i + 1) * 8], 'little') for i in range(3))
    problems = []
    if db_cnt != 1 or db_rip != after_store_rip:
        problems.append(f'#DB mismatch: cnt={db_cnt} rip={db_rip:#x} (want {after_store_rip:#x})')
    if (db_rf & ARITH_MASK) != want_flags:
        problems.append(f'#DB watchpoint RFLAGS={db_rf & ARITH_MASK:#x}, want {want_flags:#x}')
    data0_bytes = next(smp.region_bytes(r) for r in c['memory'] if smp.num(r['addr']) == DATA0)
    wrote = int.from_bytes(data0_bytes[0x100:0x104], 'little')
    if wrote != 0xdeadbeef:
        problems.append(f'watched store value={wrote:#x}, want 0xdeadbeef')
    return problems


def _run_smc_step_from_case(a, host, runtime):
    """SMC store to own code page inside a Tier-0 block triggers `code_written` -> `step_from` -> `BankSite::bank`.

    Verifies that `step_from` banks exact deferred `AddReg` RFLAGS (`AF=1, PF=0`), steps the store
    alone, and the immediately following patched instruction (`pushfq; pop rbx`) observes those exact flags!
    """
    want_flags = _flags32_add(0x0f, 0x01)
    # FN_ADDR executes:
    #   add eax, ebx          ; deferred AddReg(RAX, RBX) (normal_live_out = 0 due to `xor edx, edx`!)
    #   mov dword [rdi], ecx  ; writes 0x9090_5b9c (`pushfq; pop rbx; nop; nop`) over the `xor edx, edx` bytes!
    #   xor edx, edx          ; overwritten by the store!
    #   nop; nop
    #   ret
    fn_bytes = P.asm(f"""org {FN_ADDR:#x}
    add eax, ebx
    mov dword [rdi], ecx
patch_at:
    xor edx, edx
    nop
    nop
    ret
""")
    patch_addr = FN_ADDR + len(P.asm(f'org {FN_ADDR:#x}\nadd eax, ebx\nmov dword [rdi], ecx\n'))
    patch_bytes = P.asm('pushfq\npop rbx\nnop\nnop\n')
    assert len(patch_bytes) == 4
    patch_u32 = int.from_bytes(patch_bytes, 'little')

    main_bytes = P.asm(f"""org {CODE:#x}
    mov rax, {TABLES:#x}
    mov cr3, rax
    lidt [{IDTR:#x}]
    mov rsp, {STACK_TOP:#x}
    mov eax, 0x0f
    mov ebx, 0x01
    mov ecx, {patch_u32:#x}
    mov rdi, {patch_addr:#x}
    mov r10, {FN_ADDR:#x}
    call r10
    mov r9, rbx
""")
    end_rip = CODE + len(main_bytes)
    mem = _page_tables(LEAF_RW) + [
        (DATA0, bytes(0x1000)),
        (DATA1, bytes(0x1000)),
        (IDT, bytes(256 * 16)),
        (IDTR, (0xfff).to_bytes(2, 'little') + IDT.to_bytes(8, 'little')),
        (LOG, bytes(0x1000)),
    ]
    text = '\n'.join([
        'identity',
        f'body {CODE:#x} {main_bytes.hex()}',
        f'body {FN_ADDR:#x} {fn_bytes.hex()}',
    ] + [f'memory {addr:#x} {b.hex()}' for addr, b in mem] + [
        f'region {STACK_TOP - 0x1000:#x} 0x1000',
        'cpu',
        f'rip {CODE:#x}',
        'rflags 0x2',
        'cpl 0',
        'if 0',
        'gpr ' + ' '.join(hex(STACK_TOP) if r == 'rsp' else '0x0' for r in P.REGS),
    ]) + '\n'
    work = a.out / 'work' / 'smc-step-from-add-reg'
    work.mkdir(parents=True, exist_ok=True)
    stream = (work / 'requests.stream').resolve()
    stream.unlink(missing_ok=True)
    rc, out, err = program_harness.driver(
        host, runtime, a.fexc, text, work, ['--compile-deadline-ms', '30000'],
        timeout=60, shape=True, launch=a.launch,
        sets=sets({'debug.translation.record_requests': stream}),
    )
    if rc != 0 or not out:
        return [f'driver exit {rc}: {err.strip()[-600:]}']
    c = (out.get('cpus') or [out])[0]
    if c['stop'] != 'reached' or smp.num(c['rip']) != end_rip:
        return [f"stopped {c['stop']} {c['reason']} at {c['rip']} (want {end_rip:#x})"]
    g = {r: smp.num(c['gpr'][idx]) for idx, r in enumerate(P.REGS)}
    problems = []
    if (g['r9'] & ARITH_MASK) != want_flags:
        problems.append(f"SMC step_from RFLAGS={g['r9'] & ARITH_MASK:#x}, want {want_flags:#x}")
    asked = _requested_rips(stream)
    if FN_ADDR in asked:
        problems.append(f'FN_ADDR {FN_ADDR:#x} was compiled by fexc instead of Tier-0: {sorted(map(hex, asked))}')
    return problems


def _run_de_case(a, host, runtime):
    """#DE divide-by-zero after deferred AddReg in a Tier-0 block delivers exact RFLAGS to IDT vector 0."""
    want_flags = _flags32_add(0x0f, 0x01)
    fn_bytes = P.asm(f"""org {FN_ADDR:#x}
    add eax, ebx
    div ecx
    xor edx, edx
    ret
""")
    div_rip = FN_ADDR + len(P.asm(f'org {FN_ADDR:#x}\nadd eax, ebx\n'))
    main_bytes = P.asm(f"""org {CODE:#x}
    mov rax, {TABLES:#x}
    mov cr3, rax
    lidt [{IDTR:#x}]
    mov rsp, {STACK_TOP:#x}
    mov qword [{LOG:#x}], 0
    mov qword [{LOG + 0x08:#x}], 0
    mov qword [{LOG + 0x10:#x}], 0
    mov eax, 0x0f
    mov ebx, 0x01
    xor ecx, ecx
    xor edx, edx
    mov r10, {FN_ADDR:#x}
    call r10
""")
    de_bytes = P.asm(f"""org {PF_ADDR:#x}
    push rax
    inc qword [{LOG:#x}]
    mov rax, [rsp + 8]
    mov qword [{LOG + 0x08:#x}], rax
    mov rax, [rsp + 24]
    mov qword [{LOG + 0x10:#x}], rax
    mov ecx, 1
    pop rax
    iretq
""")
    end_rip = CODE + len(main_bytes)
    idt_bytes = b''.join(_gate(PF_ADDR) if k == 0 else bytes(16) for k in range(256))
    mem = _page_tables(LEAF_RW) + [
        (DATA0, bytes(0x1000)),
        (DATA1, bytes(0x1000)),
        (IDT, idt_bytes),
        (IDTR, (0xfff).to_bytes(2, 'little') + IDT.to_bytes(8, 'little')),
        (LOG, bytes(0x1000)),
    ]
    text = '\n'.join([
        'identity',
        f'body {CODE:#x} {main_bytes.hex()}',
        f'body {FN_ADDR:#x} {fn_bytes.hex()}',
        f'body {PF_ADDR:#x} {de_bytes.hex()}',
    ] + [f'memory {addr:#x} {b.hex()}' for addr, b in mem] + [
        f'region {STACK_TOP - 0x1000:#x} 0x1000',
        'cpu',
        f'rip {CODE:#x}',
        'rflags 0x2',
        'cpl 0',
        'if 0',
        'gpr ' + ' '.join(hex(STACK_TOP) if r == 'rsp' else '0x0' for r in P.REGS),
    ]) + '\n'
    work = a.out / 'work' / 'de-add-reg-div'
    work.mkdir(parents=True, exist_ok=True)
    stream = (work / 'requests.stream').resolve()
    stream.unlink(missing_ok=True)
    rc, out, err = program_harness.driver(
        host, runtime, a.fexc, text, work, ['--compile-deadline-ms', '30000'],
        timeout=60, shape=True, launch=a.launch,
        sets=sets({'debug.translation.record_requests': stream}),
    )
    if rc != 0 or not out:
        return [f'driver exit {rc}: {err.strip()[-600:]}']
    c = (out.get('cpus') or [out])[0]
    if c['stop'] != 'reached' or smp.num(c['rip']) != end_rip:
        return [f"stopped {c['stop']} {c['reason']} at {c['rip']} (want {end_rip:#x})"]
    log_bytes = next(smp.region_bytes(r) for r in c['memory'] if smp.num(r['addr']) == LOG)
    de_cnt, de_rip, de_rf = (int.from_bytes(log_bytes[i * 8:(i + 1) * 8], 'little') for i in range(3))
    problems = []
    if de_cnt != 1 or de_rip != div_rip:
        problems.append(f'#DE mismatch: cnt={de_cnt} rip={de_rip:#x} (want {div_rip:#x})')
    if (de_rf & ARITH_MASK) != want_flags:
        problems.append(f'#DE RFLAGS={de_rf & ARITH_MASK:#x}, want {want_flags:#x}')
    asked = _requested_rips(stream)
    if FN_ADDR in asked:
        problems.append(f'FN_ADDR {FN_ADDR:#x} was compiled by fexc instead of Tier-0: {sorted(map(hex, asked))}')
    return problems


def _run_single_step_case(a, host, runtime):
    """TF=1 single-stepping through `test rax, rax; je skip; mov rcx, [rax+8]; xor edx, edx`."""
    ptr_val = DATA0 + 0x101  # odd parity -> PF=0
    want_test_flags = _szp64(ptr_val)
    fn_bytes = P.asm(f"""org {FN_ADDR:#x}
    test rax, rax
    je skip
    mov rcx, [rax + 8]
    xor edx, edx
skip:
    ret
""")
    rip1 = FN_ADDR + len(P.asm(f'org {FN_ADDR:#x}\ntest rax, rax\n'))
    rip2 = FN_ADDR + len(P.asm(f'org {FN_ADDR:#x}\ntest rax, rax\nje skip\nskip:\n'))
    rip3 = FN_ADDR + len(P.asm(f'org {FN_ADDR:#x}\ntest rax, rax\nje skip\nmov rcx, [rax + 8]\nskip:\n'))
    rip4 = FN_ADDR + len(P.asm(f'org {FN_ADDR:#x}\ntest rax, rax\nje skip\nmov rcx, [rax + 8]\nxor edx, edx\nskip:\n'))

    main_bytes = P.asm(f"""org {CODE:#x}
    mov rax, {TABLES:#x}
    mov cr3, rax
    lidt [{IDTR:#x}]
    mov rsp, {STACK_TOP:#x}
    mov qword [{LOG:#x}], 0
    mov rax, 0x1122334455667788
    mov qword [{ptr_val + 8:#x}], rax
    mov rax, {ptr_val:#x}
    mov r10, {FN_ADDR:#x}
    pushfq
    or qword [rsp], 0x100
    popfq
    call r10
""")
    db_bytes = P.asm(f"""org {DB_ADDR:#x}
    push rax
    push rbx
    mov rax, qword [{LOG:#x}]
    mov rbx, rax
    shl rbx, 4
    add rbx, {LOG + 16:#x}
    mov rax, [rsp + 16]
    mov qword [rbx], rax
    mov rax, [rsp + 32]
    mov qword [rbx + 8], rax
    inc qword [{LOG:#x}]
    mov rax, [rsp + 16]
    cmp rax, {rip4:#x}
    jne .keep_tf
    and qword [rsp + 32], ~0x100
.keep_tf:
    xor eax, eax
    mov dr6, rax
    pop rbx
    pop rax
    iretq
""")
    end_rip = CODE + len(main_bytes)
    idt_bytes = b''.join(_gate(DB_ADDR) if k == 1 else bytes(16) for k in range(256))
    mem = _page_tables(LEAF_RW) + [
        (DATA0, bytes(0x1000)),
        (DATA1, bytes(0x1000)),
        (IDT, idt_bytes),
        (IDTR, (0xfff).to_bytes(2, 'little') + IDT.to_bytes(8, 'little')),
        (LOG, bytes(0x1000)),
    ]
    text = '\n'.join([
        'identity',
        f'body {CODE:#x} {main_bytes.hex()}',
        f'body {FN_ADDR:#x} {fn_bytes.hex()}',
        f'body {DB_ADDR:#x} {db_bytes.hex()}',
    ] + [f'memory {addr:#x} {b.hex()}' for addr, b in mem] + [
        f'region {STACK_TOP - 0x1000:#x} 0x1000',
        'cpu',
        f'rip {CODE:#x}',
        'rflags 0x2',
        'cpl 0',
        'if 0',
        'gpr ' + ' '.join(hex(STACK_TOP) if r == 'rsp' else '0x0' for r in P.REGS),
    ]) + '\n'
    work = a.out / 'work' / 'step-tf-test-cbz-load'
    work.mkdir(parents=True, exist_ok=True)
    rc, out, err = program_harness.driver(
        host, runtime, a.fexc, text, work, ['--compile-deadline-ms', '30000'],
        timeout=60, shape=True, launch=a.launch,
    )
    if rc != 0 or not out:
        return [f'driver exit {rc}: {err.strip()[-600:]}']
    c = (out.get('cpus') or [out])[0]
    if c['stop'] != 'reached' or smp.num(c['rip']) != end_rip:
        return [f"stopped {c['stop']} {c['reason']} at {c['rip']} (want {end_rip:#x})"]
    log_bytes = next(smp.region_bytes(r) for r in c['memory'] if smp.num(r['addr']) == LOG)
    cnt = int.from_bytes(log_bytes[0:8], 'little')
    seen = {}
    for k in range(min(cnt, 32)):
        r = int.from_bytes(log_bytes[16 + k * 16:24 + k * 16], 'little')
        rf = int.from_bytes(log_bytes[24 + k * 16:32 + k * 16], 'little')
        seen[r] = rf & ARITH_MASK
    problems = []
    for target_rip, want in [(rip1, want_test_flags), (rip2, want_test_flags), (rip3, want_test_flags), (rip4, 64 | 4)]:
        if target_rip not in seen:
            problems.append(f'missing #DB at {target_rip:#x}; seen={[hex(k) for k in seen]}')
        elif seen[target_rip] != want:
            problems.append(f'#DB at {target_rip:#x}: RFLAGS={seen[target_rip]:#x}, want {want:#x}')
    g = {r: smp.num(c['gpr'][idx]) for idx, r in enumerate(P.REGS)}
    if g['rcx'] != 0x1122334455667788:
        problems.append(f"rcx={g['rcx']:#x}, want 0x1122334455667788")
    return problems


class Tier0DeferredFlagsFault(Driver):
    def groups(self, ctx, case):
        for name in _pf_cases():
            yield Group(name)
        yield Group('watchpoint-add-reg-store')
        yield Group('smc-step-from-add-reg')
        yield Group('de-add-reg-div')
        yield Group('step-tf-test-cbz-load')

    def run(self, ctx, case, group):
        a = types.SimpleNamespace(fexc=ctx.need('fexc'), out=ctx.out, launch=ctx.launch_file)
        host, runtime = build('natemu')
        if group.name == 'watchpoint-add-reg-store':
            problems = _run_watchpoint_case(a, host, runtime)
        elif group.name == 'smc-step-from-add-reg':
            problems = _run_smc_step_from_case(a, host, runtime)
        elif group.name == 'de-add-reg-div':
            problems = _run_de_case(a, host, runtime)
        elif group.name == 'step-tf-test-cbz-load':
            problems = _run_single_step_case(a, host, runtime)
        else:
            problems = _run_pf_case(a, host, runtime, group.name, _pf_cases()[group.name])
        ctx.check(Check(group.name, 'fail' if problems else 'match', [str(p) for p in problems]))
