#!/usr/bin/env python3
"""Directed Tier-0 and Tier-0 promotion runtime tests:

- `on` / `off`: baseline EL1 Tier-0-only compilation vs `fexc`-only fallback.
- `handoff`: straight-line blocks with an instruction only `fexc` compiles (FP, DIV) go to it whole: exact results,
  entered at the top and at the FP instruction, and no Tier-0 block for the integer prefix.
- `slot`: Tier-0 `SLOTTED` placement (`promotion = "slot"`) with `check_block_at` and `check_links`.
- `forced-identical` / `forced-fexc`: deterministic `promotion_force_rip` replacement, verifying exact
  architectural results, `installed >= 1`, `placed_detached >= 1`, `detached_samples >= 1`,
  `check_block_at`, and `check_links`.
- `sampled-identical` / `sampled-fexc`: 500 Hz sampled promotion verifying replacement execution.
- `iret-rf`: IRET restoring `RFLAGS.RF` into a `SLOTTED` (and `SLOTTED | PIC`) block along both
  `sys_commit` continuation paths (`l1_current` hit and L1 miss -> L2 refill).

Writes DIR/tier0.json and DIR/results.json; exit status 1 on any failure.
"""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
from testkit import program_harness  # noqa: E402
from testkit.launchfile import LaunchFile  # noqa: E402
import testkit.results as tkr  # noqa: E402
import argparse, json

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path[:0] = [str(ROOT / 'tools'), str(ROOT / 'tools' / 'reference'), str(ROOT / 'tools' / 'bench' / 'smp')]
import programs as P, run_slice3_vm as s3, smp  # noqa: E402

CODE = 0x110000
CROSS_PAGE = 0x111ffe  # 5-byte `add eax, 0x1234` crosses into 0x112000 -> Tier-0 declines, FEX compiles
STACK_TOP = 0x121000
FORCE_LOOP_RIP = 0x110040


def _xor_to(n):
    return (n, 1, n + 1, 0)[n & 3]


def _build_program():
    # Page-crossing helper at 0x111ffe: `add eax, 0x1234; ret`
    cross_bytes = P.asm(f"""org {CROSS_PAGE:#x}
    add eax, 0x1234
    ret
""")
    # Main integer loop + xor-zero ZF check + call into cross-page FEX fallback
    main_bytes = P.asm(f"""org {CODE:#x}
    mov rsp, {STACK_TOP:#x}
    mov rcx, 64
    xor rax, rax
    jnz .fail
    xor rbx, rbx
.loop:
    add rax, rcx
    inc rbx
    dec rcx
    jnz .loop
    mov rdx, {CROSS_PAGE:#x}
    call rdx
    jmp .done
.fail:
    mov rax, 0xdead
.done:
""")
    end_rip = CODE + len(main_bytes)
    lines = [
        'identity',
        f'body {CODE:#x} {main_bytes.hex()}',
        f'body {CROSS_PAGE:#x} {cross_bytes.hex()}',
        f'region {STACK_TOP - 0x1000:#x} 0x1000',
        'cpu',
        f'rip {CODE:#x}',
        'rflags 0x2',
        'cpl 0',
        'if 0',
        'gpr ' + ' '.join(hex(STACK_TOP) if r == 'rsp' else '0x0' for r in P.REGS),
    ]
    return '\n'.join(lines) + '\n', end_rip


def _build_handoff_program():
    # Each `jmp` starts a block; `fp`, `mid` and `quot` have integer instructions, then one Tier-0 does not translate.
    main_bytes = P.asm(f"""org {CODE:#x}
    mov rax, cr4
    or rax, 0x200
    mov cr4, rax
    mov rcx, 100
    xorps xmm0, xmm0
    jmp .fp
.fp:
    mov rax, rcx
    add rbx, rax
    cvtsi2sd xmm1, rax
    addsd xmm0, xmm1
    dec rcx
    jnz .fp
    mov rsi, 50
    jmp .quot
.quot:
    lea rax, [rsi + rsi*8]
    xor edx, edx
    mov r9d, 7
    div r9
    add r10, rax
    add r11, rdx
    dec rsi
    jnz .quot
    mov r8, 3
    jmp .mid
.top:
    add r12, 5
    mov rax, r8
.mid:
    cvtsi2sd xmm1, r8
    addsd xmm0, xmm1
    dec r8
    jnz .top
    cvttsd2si r13, xmm0
""")
    end_rip = CODE + len(main_bytes)
    lines = [
        'identity',
        f'body {CODE:#x} {main_bytes.hex()}',
        'cpu',
        f'rip {CODE:#x}',
        'rflags 0x2',
        'cpl 0',
        'if 0',
        'gpr ' + ' '.join('0x0' for _ in P.REGS),
    ]
    return '\n'.join(lines) + '\n', end_rip


def _build_promo_program(ticks):
    prefix = P.asm(f"""org {CODE:#x}
    mov rsp, {STACK_TOP:#x}
    rdtsc
    shl rdx, 32
    or rax, rdx
    mov r13, rax
    mov r8, 0xffff
    xor r9, r9
    xor r10, r10
    xor r12d, r12d
    jmp {FORCE_LOOP_RIP:#x}
""")
    cpuid_off = FORCE_LOOP_RIP - CODE - 2
    assert len(prefix) <= cpuid_off, len(prefix)
    head = prefix + b'\x90' * (cpuid_off - len(prefix)) + b'\x0f\xa2'
    loop_bytes = P.asm(f"""org {FORCE_LOOP_RIP:#x}
.loop_top:
    inc r8
    add r9, r8
    xor r10, r8
    test r8d, 0xffff
    jnz .loop_top
    test r12d, r12d
    jnz .check_tsc
    mov r12d, 1
    rdtsc
    shl rdx, 32
    or rax, rdx
    mov r13, rax
    jmp {FORCE_LOOP_RIP - 2:#x}
.check_tsc:
    cmp r8, 50000000
    jb .loop_top
    rdtsc
    shl rdx, 32
    or rax, rdx
    sub rax, r13
    cmp rax, {ticks}
    jae .done
    cmp r8, 1000000000
    jb .loop_top
.done:
""")
    full = head + loop_bytes
    end_rip = CODE + len(full)
    lines = [
        'identity',
        f'body {CODE:#x} {full.hex()}',
        f'region {STACK_TOP - 0x1000:#x} 0x1000',
        'cpu',
        f'rip {CODE:#x}',
        'rflags 0x2',
        'cpl 0',
        'if 0',
        'gpr ' + ' '.join(hex(STACK_TOP) if r == 'rsp' else '0x0' for r in P.REGS),
    ]
    return '\n'.join(lines) + '\n', end_rip


def _build_iret_rf_program():
    d = P.SYS_D(0)
    save = d + P.SAVE
    t_abs = 0x290000
    c1 = P.l1_alias(t_abs, 0x298000)
    c2 = P.l1_alias(t_abs, 0x2a0000)
    c3 = P.l1_alias(t_abs, 0x2a8000)
    pic_pa = 0x2b0000
    va1, va2 = 0x2001000, 0x2002000
    vc1 = P.l1_alias(va2, 0x200a000)
    vc2 = P.l1_alias(va2, 0x2012000)
    vc3 = P.l1_alias(va2, 0x201a000)
    code_va = P.SYS_CODE(0)

    def call_ret(target, idx):
        return (f'    lea r14, [rel .ret_{idx}]\n'
                f'    mov rax, {target:#x}\n'
                f'    jmp rax\n'
                f'.ret_{idx}:\n')

    def iret_rf(target, idx):
        return (f'    lea r14, [rel .iret_{idx}]\n'
                '    mov ax, ss\n'
                '    movzx eax, ax\n'
                '    push rax\n'
                '    lea rax, [rsp + 8]\n'
                '    push rax\n'
                '    pushfq\n'
                '    or qword [rsp], 0x10000\n'
                '    mov ax, cs\n'
                '    movzx eax, ax\n'
                '    push rax\n'
                f'    mov rax, {target:#x}\n'
                '    push rax\n'
                '    iretq\n'
                f'.iret_{idx}:\n'
                '    pushfq\n'
                '    pop rax\n'
                '    bt eax, 16\n'
                '    adc r13d, 0\n')

    main_asm = (
        f'    mov rax, cr3\n    mov [{save:#x}], rax\n    mov rax, {P.SYS_T(0, 0):#x}\n    mov cr3, rax\n'
        '    xor r11d, r11d\n    xor r12d, r12d\n    xor r13d, r13d\n'
        '    mov ebp, 2\n.pass_loop:\n'
        + call_ret(t_abs, 0)
        + iret_rf(t_abs, 1)
        + call_ret(c1, 2) + call_ret(c2, 3) + call_ret(c3, 4)
        + iret_rf(t_abs, 5)
        + call_ret(va1, 6) + call_ret(va2, 7)
        + iret_rf(va2, 8)
        + call_ret(vc1, 9) + call_ret(vc2, 10) + call_ret(vc3, 11)
        + iret_rf(va2, 12)
        + '    dec ebp\n    jnz .pass_loop\n'
        + f'    mov rax, [{save:#x}]\n    mov cr3, rax\n    cmp r11, r11\n'
    )
    main_bytes = P.asm(f'org {code_va:#x}\n' + main_asm)
    bodies = [
        {'addr': f'{code_va:#x}', 'code': main_bytes.hex()},
        P.body(t_abs, 'inc r12\ninc r12\njmp r14'),
        P.body(pic_pa, 'add r12, 10\njmp r14'),
    ] + [P.body(addr, 'inc r11\njmp r14') for addr in (c1, c2, c3, vc1, vc2, vc3)]
    pt_hi = P.SYS_T(0, 0) + 0x5000
    hi_entries = {((va - 0x2000000) >> 12): pic_pa | P.LEAF for va in (va1, va2)}
    for addr in (vc1, vc2, vc3):
        page = addr & ~0xfff
        hi_entries[(page - 0x2000000) >> 12] = page | P.LEAF
    hi_pt = b''.join(hi_entries.get(i, 0).to_bytes(8, 'little') for i in range(512)).hex()
    pd_ent = (pt_hi | P.P | P.RW | P.US | P.A).to_bytes(8, 'little').hex()
    mem = P.sys_tables(0, 0, 1, {}) + [
        {'addr': f'{P.SYS_T(0, 0) + 0x2000 + 16 * 8:#x}', 'data': pd_ent, 'capture': False},
        {'addr': f'{pt_hi:#x}', 'data': hi_pt, 'capture': False},
        dict(P.zero(save, 8), capture=False),
    ]
    prog = {'system': True, 'ncpu': 1, 'bodies': bodies, 'cpus': [P.cpu(0, code_va)], 'memory': mem, 'params': {}}
    prog['cpus'][0]['cpl'] = 0
    prog['cpus'][0]['rflags'] = '0x2'
    return s3.smp_description(prog), code_va + len(main_bytes)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('--fexc', type=pathlib.Path, required=True)
    ap.add_argument('--out', type=pathlib.Path, required=True)
    ap.add_argument('--launch', type=pathlib.Path, required=True)
    ap.add_argument(
        '--mode',
        choices=('on', 'off', 'handoff', 'slot', 'forced-identical', 'forced-fexc', 'sampled-identical', 'sampled-fexc', 'iret-rf'),
        required=True,
    )
    a = ap.parse_args()
    a.out.mkdir(parents=True, exist_ok=True)
    host, release_rt = program_harness.release_build()
    lf = LaunchFile.load(a.launch)
    rt = lf.get('engine.runtime')
    runtime = pathlib.Path(rt) if rt else release_rt

    if a.mode in ('on', 'off', 'slot'):
        text, end_rip = _build_program()
    elif a.mode == 'handoff':
        text, end_rip = _build_handoff_program()
    elif a.mode in ('forced-identical', 'forced-fexc'):
        text, end_rip = _build_promo_program(150_000_000)
    elif a.mode in ('sampled-identical', 'sampled-fexc'):
        text, end_rip = _build_promo_program(300_000_000)
    else:
        text, end_rip = _build_iret_rf_program()

    work = a.out / 'work' / a.mode
    rc, out, err = s3.driver(host, runtime, a.fexc, text, work, ['--compile-deadline-ms', '30000'],
                             timeout=60, shape=True, launch=a.launch)
    problems = []
    if rc != 0 or not out:
        problems.append(f'driver exit {rc}: {err.strip()[-600:]}')
    else:
        c = (out.get('cpus') or [out])[0]
        if c['stop'] != 'reached' or smp.num(c['rip']) != end_rip:
            problems.append(f"stopped {c['stop']} {c['reason']} at {c['rip']} (want {end_rip:#x})")
        else:
            g = {r: smp.num(c['gpr'][idx]) for idx, r in enumerate(P.REGS)}
            k1 = c['stats']['k1']
            t0 = k1.get('tier0')
            promo = k1.get('promotion') or {}
            if a.mode in ('on', 'off', 'slot'):
                want_rax = (64 * 65 // 2) + 0x1234
                if g['rax'] != want_rax or g['rbx'] != 64:
                    problems.append(f"wrong result: rax={g['rax']:#x} (want {want_rax:#x}), rbx={g['rbx']} (want 64)")
                if a.mode == 'off':
                    if t0 is not None:
                        problems.append(f'tier0={t0}, want omitted when debug.translation.tier0 = false')
                else:
                    if not t0 or t0.get('blocks_compiled', 0) < 1 or t0.get('blocks_cross_page', 0) < 1:
                        problems.append(f'tier0={t0}, want blocks_compiled >= 1 and blocks_cross_page >= 1')
                    if a.mode == 'slot':
                        if promo.get('installed', 0) != 0 or promo.get('placed_detached', 0) != 0:
                            problems.append(f'slot mode must not place/install detached: {promo}')
                        if k1.get('block_at_oracle_checks', 0) < 1 or k1.get('block_at_oracle_mismatches', 0) != 0:
                            problems.append(f"block_at checks={k1.get('block_at_oracle_checks')} mismatches={k1.get('block_at_oracle_mismatches')}")
                        if c.get('links_check') != 'ok' or 'check_links ok' not in err:
                            problems.append(f"links_check={c.get('links_check')} check_links_in_err={'check_links ok' in err}")
            elif a.mode == 'handoff':
                want = {'rbx': 5050, 'r10': sum(9 * i // 7 for i in range(1, 51)), 'r11': sum(9 * i % 7 for i in range(1, 51)),
                        'r12': 10, 'r13': 5056}
                wrong = {r: (g[r], v) for r, v in want.items() if g[r] != v}
                if wrong:
                    problems.append(f'wrong results (got, want): {wrong}')
                # Tier-0 compiles the two setup blocks; a third would be the integer prefix of `fp`, `quot` or `top`.
                if not t0 or t0['blocks_compiled'] != 2 or t0['stop_index'].get('0f_2a') != 3 or t0['stop_index'].get('f7') != 1:
                    problems.append(f'tier0={t0}, want blocks_compiled 2 and the stops 0f_2a 3 (fp, top, mid), f7 1 (quot)')
            elif a.mode in ('forced-identical', 'forced-fexc', 'sampled-identical', 'sampled-fexc'):
                n = g['r8']
                if n < 0x10000:
                    problems.append(f'unexpected r8={n:#x}')
                else:
                    want_r9 = n * (n + 1) // 2 - (0xffff * 0x10000 // 2)
                    want_r10 = _xor_to(n) ^ _xor_to(0xffff)
                    if g['r9'] != want_r9 or g['r10'] != want_r10:
                        problems.append(f"loop checksum mismatch: r8={n:#x} r9={g['r9']:#x}/{want_r9:#x} r10={g['r10']:#x}/{want_r10:#x}")
                if promo.get('installed', 0) < 1 or promo.get('placed_detached', 0) < 1:
                    problems.append(f'expected installed >= 1 and placed_detached >= 1, got {promo}')
                if promo.get('detached_samples', 0) < 1:
                    problems.append(f'expected detached_samples >= 1 proving detached execution, got {promo}')
                if a.mode.startswith('forced') and promo.get('forced_nominations', 0) < 1:
                    problems.append(f'expected forced_nominations >= 1, got {promo}')
                if a.mode.startswith('sampled') and promo.get('nominated', 0) < 1:
                    problems.append(f'expected nominated >= 1, got {promo}')
                if k1.get('block_at_oracle_checks', 0) < 1 or k1.get('block_at_oracle_mismatches', 0) != 0:
                    problems.append(f"block_at checks={k1.get('block_at_oracle_checks')} mismatches={k1.get('block_at_oracle_mismatches')}")
                if c.get('links_check') != 'ok' or 'check_links ok' not in err:
                    problems.append(f"links_check={c.get('links_check')} check_links_in_err={'check_links ok' in err}")
            else:
                if g['r12'] != 92 or g['r11'] != 12 or g['r13'] != 0:
                    problems.append(f"iret-rf mismatch: r12={g['r12']} (want 92), r11={g['r11']} (want 12), rf_seen={g['r13']} (want 0)")
                pic = k1.get('pic') or []
                if len(pic) <= 25 or pic[25] < 1:
                    problems.append(f'expected PIC shares >= 1 across VA1/VA2, got pic[25:27]={pic[25:27]}')
                declined_after = k1.get('systems', {}).get('declined', {}).get('after', 0)
                if rt and declined_after < 4:
                    problems.append(f"expected systems.declined.after >= 4 (L1 hit + L2 refill x abs + PIC), got {declined_after}")
                if k1.get('block_at_oracle_checks', 0) < 1 or k1.get('block_at_oracle_mismatches', 0) != 0:
                    problems.append(f"block_at checks={k1.get('block_at_oracle_checks')} mismatches={k1.get('block_at_oracle_mismatches')}")
                if c.get('links_check') != 'ok' or 'check_links ok' not in err:
                    problems.append(f"links_check={c.get('links_check')} check_links_in_err={'check_links ok' in err}")
    tag = f'tier0-{a.mode}'
    print(f"{tag}: {'ok' if not problems else problems}", flush=True)
    report = [{'name': tag, 'problems': problems}]
    failures = [f'{tag}: {p}' for p in problems]
    (a.out / 'tier0.json').write_text(json.dumps({'report': report}, indent=1) + '\n')
    tkr.from_report(report, failures).write(a.out / 'results.json')
    return int(bool(failures))


if __name__ == '__main__':
    testenv.require_framework(__file__)
    sys.exit(main())
