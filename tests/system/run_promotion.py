#!/usr/bin/env python3
"""Directed promotion hardening tests (SMP PIC aliasing & races, PIC stops, private exclusions,
negative budget/limits, L1/indirect bypass + same-page relink, and ordinary/`profile`/`pcid-study`
runtime compatibility).

Writes DIR/promotion.json and DIR/results.json; exit status 1 on any failure.
"""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
from testkit import launch as tk_launch, program_harness  # noqa: E402
from testkit.launchfile import LaunchFile  # noqa: E402
import testkit.results as tkr  # noqa: E402
import argparse, json, struct

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path[:0] = [str(ROOT / 'tools'), str(ROOT / 'tools' / 'reference'), str(ROOT / 'tools' / 'bench' / 'smp')]
import programs as P, run_slice3_vm as s3, smp  # noqa: E402

CODE = 0x110000
FORCE_LOOP_RIP = 0x110040
STACK_TOP = 0x121000
SYNC_BASE = 0x280000


def _runtime(a):
    host, release_rt = program_harness.release_build()
    lf = LaunchFile.load(a.launch)
    rt = lf.get('engine.runtime')
    return host, pathlib.Path(rt) if rt else release_rt, lf


def _xor_to(n):
    return (n, 1, n + 1, 0)[n & 3]


def _sum_from(start, end):
    return end * (end + 1) // 2 - (start - 1) * start // 2


def _make_barrier(cpu_idx, n_cpus, slot_off):
    addr = SYNC_BASE + slot_off
    inc = f'    lock inc qword [{addr:#x}]\n'
    wait = f'.b_{slot_off}_{cpu_idx}:\n    pause\n    cmp qword [{addr:#x}], {n_cpus}\n    jb .b_{slot_off}_{cpu_idx}\n'
    return inc + wait


def _sys_tables_all(n, overrides, hi_base=0x1_0000_0000, hi_overrides=None):
    mem = []
    hi_overrides = hi_overrides or {}
    for i in range(n):
        mem += P.sys_tables(i, 0, n, overrides)
        if hi_overrides:
            # Map `[0x1_0000_0000, 0x1_0020_0000)` (4 GiB+) via PDPT[4] using free tables at +0x5000 (PD) and +0x6000 (PT).
            t = P.SYS_T(i, 0)
            pd_hi = t + 0x5000
            pt_hi = t + 0x6000
            pdpt_off = ((hi_base >> 30) & 511) * 8
            pd_off = ((hi_base >> 21) & 511) * 8
            nonleaf = P.P | P.RW | P.US | P.A
            pt_bytes = b''.join(hi_overrides.get(hi_base + 0x1000 * j, 0).to_bytes(8, 'little') for j in range(512)).hex()
            mem += [
                {'addr': f'{t + 0x1000 + pdpt_off:#x}', 'data': (pd_hi | nonleaf).to_bytes(8, 'little').hex(), 'capture': False},
                {'addr': f'{pd_hi + pd_off:#x}', 'data': (pt_hi | nonleaf).to_bytes(8, 'little').hex(), 'capture': False},
                {'addr': f'{pt_hi:#x}', 'data': pt_bytes, 'capture': False},
            ]
    return mem


def _machine_desc(bodies, mem, cpus):
    """64-bit long-mode `machine` description (stop_at == u64::MAX, fences empty) ending at HLT."""
    lines = ['machine']
    for b in bodies:
        lines.append(f"memory {smp.num(b['addr']):#x} {b['code']}")
    for r in mem:
        lines.append(f"memory {smp.num(r['addr']):#x} {smp.region_bytes(r).hex()}")
    for c in cpus:
        gprs = ' '.join(f"{smp.num(v):#x}" for v in c['gpr'])
        lines += [
            'cpu',
            f"rip {smp.num(c['rip']):#x}",
            f"rflags {smp.num(c.get('rflags', '0x2')):#x}",
            f"cpl {c.get('cpl', 0)}",
            'cr0 0x80010011',
            f"cr3 {c['cr3']:#x}",
            'cr4 0x20',
            'efer 0xd00',
            'seg cs 0x8 0 0xffffffff 0xa09b',
            'seg ds 0x10 0 0xffffffff 0xc093',
            'seg es 0x10 0 0xffffffff 0xc093',
            'seg ss 0x10 0 0xffffffff 0xc093',
            'seg fs 0 0 0 0',
            'seg gs 0 0 0 0',
            'gdtr 0 0xffff',
            'idtr 0 0xffff',
            f'gpr {gprs}',
        ]
    return '\n'.join(lines) + '\n'


def _run_smp_pic_alias(a, host, runtime):
    """2 vCPUs promote shared PIC page via VA1/VA2, add VA3, verify local+guarded+resident entries."""
    pic_pa = 0x2a0000
    va1, va2, va3 = 0x1_0000_1000, 0x1_0000_2000, 0x1_0000_3000
    caller_pa = 0x2b0000
    va_caller = 0x1_0000_4000

    pic_bytes = P.asm(f"""org {pic_pa:#x}
    lea rax, [rel .pic_tag]
    jmp .loop_entry
    times 0x40 - ($ - $$) nop
.pic_tag:
    dq 0x123456789abcdef0
.loop_entry:
    inc r8
    add r9, r8
    test r8d, 0x3fff
    jnz .loop_entry
    jmp r14
""")
    caller_bytes = P.asm(f"""org {va_caller:#x}
    inc r10
    jmp {va3:#x}
""")

    bodies = [
        {'addr': f'{pic_pa:#x}', 'code': pic_bytes.hex()},
        {'addr': f'{caller_pa:#x}', 'code': caller_bytes.hex()},
    ]
    cpus = []
    halt_rips = []
    for i in range(2):
        va_own = va1 if i == 0 else va2
        code_va = P.SYS_CODE(i)
        asm_text = (
            '    rdtsc\n    shl rdx, 32\n    or rax, rdx\n    mov r15, rax\n'
            '    mov r8, 0x3fff\n    xor r9, r9\n    xor r10d, r10d\n'
            + _make_barrier(i, 2, 0)
            + f'.p1_{i}:\n    lea r14, [rel .p1_ret_{i}]\n    mov rax, {va_own:#x}\n    jmp rax\n.p1_ret_{i}:\n'
            '    mov r13, rax\n'
            '    rdtsc\n    shl rdx, 32\n    or rax, rdx\n    sub rax, r15\n'
            f'    cmp rax, 80000000\n    jb .p1_{i}\n'
            + _make_barrier(i, 2, 0x80)
        )
        if i == 0:
            asm_text += (
                '    mov rax, 0xdeadbeef\n    cpuid\n'
                f'    lea r14, [rel .va3_res_{i}]\n    mov rsi, {va3:#x}\n    jmp rsi\n.va3_res_{i}:\n'
                '    mov r11, rax\n'
                f'    lea r14, [rel .g1_{i}]\n    mov rax, {va_caller:#x}\n    jmp rax\n.g1_{i}:\n'
                f'    lea r14, [rel .g2_{i}]\n    mov rax, {va_caller:#x}\n    jmp rax\n.g2_{i}:\n'
                '    mov r12, rax\n'
            )
        else:
            asm_text += (
                f'    lea r14, [rel .p2_{i}]\n    mov rsi, {va2:#x}\n    jmp rsi\n.p2_{i}:\n'
                '    mov r13, rax\n    mov r11, rax\n    mov r12, rax\n'
            )
        asm_text += '    cli\n    hlt\n'
        code_bytes = P.asm(f'org {code_va:#x}\n' + asm_text)
        bodies.append({'addr': f'{code_va:#x}', 'code': code_bytes.hex()})
        c = P.cpu(i, code_va)
        c['cpl'] = 0
        c['rflags'] = '0x2'
        c['cr3'] = P.SYS_T(i, 0)
        cpus.append(c)
        halt_rips.append(code_va + len(code_bytes))

    overrides = {va1: pic_pa | P.LEAF, va2: pic_pa | P.LEAF, va3: pic_pa | P.LEAF, va_caller: caller_pa | P.LEAF}
    mem = _sys_tables_all(2, {}, hi_overrides=overrides) + [dict(P.zero(SYNC_BASE, 0x1000), capture=False)]
    rc, out, err = s3.driver(host, runtime, a.fexc, _machine_desc(bodies, mem, cpus), a.out / 'smp-pic-alias',
                             ['--compile-deadline-ms', '30000'], timeout=60, shape=False, launch=a.launch)
    problems = []
    if rc != 0 or not out:
        return [f'smp-pic-alias exit {rc}: {err.strip()[-500:]}']
    cs = out['cpus']
    installed, placed, detached, pic_shares, pic_instances, pic_ineligible = 0, 0, 0, 0, 0, 0
    for i, c in enumerate(cs):
        if c['stop'] != 'resident' or 'halted' not in c.get('reason', '') or smp.num(c['rip']) != halt_rips[i]:
            problems.append(f"cpu {i} stopped {c['stop']} {c['reason']} at {c['rip']} (want halted at {halt_rips[i]:#x})")
            continue
        if c.get('links_check') != 'ok':
            problems.append(f"cpu {i} links_check={c.get('links_check')}")
        k1 = c['stats']['k1']
        if k1.get('block_at_oracle_mismatches', 0) != 0:
            problems.append(f"cpu {i} block_at mismatches: {k1.get('block_at_oracle_mismatches')}")
        g = {r: smp.num(c['gpr'][idx]) for idx, r in enumerate(P.REGS)}
        n = g['r8']
        want_r9 = _sum_from(0x4000, n)
        if g['r9'] != want_r9:
            problems.append(f"cpu {i} loop sum mismatch: r8={n:#x} r9={g['r9']:#x} want {want_r9:#x}")
        if i == 0:
            if g['r13'] != va1 + 0x40 or g['r11'] != va3 + 0x40 or g['r12'] != va3 + 0x40 or g['r10'] != 2:
                problems.append(f"cpu 0 alias RIP-rel mismatch: r13={g['r13']:#x} r11={g['r11']:#x} r12={g['r12']:#x} r10={g['r10']}")
        else:
            if g['r13'] != va2 + 0x40:
                problems.append(f"cpu 1 alias RIP-rel mismatch: r13={g['r13']:#x} want {va2 + 0x40:#x}")
        promo = k1.get('promotion') or {}
        pic = k1.get('pic') or []
        pic_shares += pic[25] if len(pic) > 25 else 0
        pic_instances += pic[26] if len(pic) > 26 else 0
        installed += promo.get('installed', 0)
        placed += promo.get('placed_detached', 0)
        detached += promo.get('detached_samples', 0)
        pic_ineligible += promo.get('pic_ineligible', 0)
    if installed < 1 or placed < 1 or detached < 1 or pic_shares < 1 or pic_instances < 1 or pic_ineligible != 0:
        promos = [c['stats']['k1'].get('promotion') for c in cs]
        pics = [(c['stats']['k1'].get('pic') or [])[25:29] for c in cs]
        problems.append(f'smp-pic-alias promo counts unexpected: installed={installed} placed={placed} detached={detached} shares={pic_shares} inst={pic_instances} inelig={pic_ineligible} promos={promos} pics={pics}')
    if 'check_links ok' not in err:
        problems.append('missing check_links ok on stderr')
    return problems


def _run_smp_pic_write_and_remap(a, host, runtime):
    """Two-vCPU code write race through alias + private remap of one alias while peer survives."""
    problems = []
    # 1. Code write race through alias (`PHYS_W = 0x2a4000`, VA1=0x2a5000, VA2=0x2a6000)
    phys_w, va1, va2 = 0x2a4000, 0x2a5000, 0x2a6000
    w_bytes = P.asm(f"""org {phys_w:#x}
    mov eax, 0x1111
    inc r8
    test r8d, 0xff
    jnz {phys_w:#x}
    jmp r14
""")
    bodies = [{'addr': f'{phys_w:#x}', 'code': w_bytes.hex()}]
    cpus, end_rips = [], []
    for i in range(2):
        va_own = va1 if i == 0 else va2
        code_va = P.SYS_CODE(i)
        save = P.SYS_D(i) + P.SAVE
        text = (
            f'    mov rax, cr3\n    mov [{save:#x}], rax\n    mov rax, {P.SYS_T(i, 0):#x}\n    mov cr3, rax\n'
            '    rdtsc\n    shl rdx, 32\n    or rax, rdx\n    mov r15, rax\n'
            '    mov r8, 0xff\n'
            + _make_barrier(i, 2, 0)
            + f'.w1_{i}:\n    lea r14, [rel .w1_ret_{i}]\n    mov rax, {va_own:#x}\n    jmp rax\n.w1_ret_{i}:\n'
            '    mov r12, rax\n    rdtsc\n    shl rdx, 32\n    or rax, rdx\n    sub rax, r15\n'
            f'    cmp rax, 30000000\n    jb .w1_{i}\n'
            + _make_barrier(i, 2, 0x80)
        )
        if i == 1:
            text += f'    mov dword [{phys_w + 1:#x}], 0x2222\n'
        text += (
            _make_barrier(i, 2, 0x100)
            + '    cpuid\n'
            + f'    lea r14, [rel .w2_ret_{i}]\n    mov rax, {va_own:#x}\n    jmp rax\n.w2_ret_{i}:\n'
            '    mov r13, rax\n'
            f'    mov rax, [{save:#x}]\n    mov cr3, rax\n    cmp r11, r11\n'
        )
        cb = P.asm(f'org {code_va:#x}\n' + text)
        bodies.append({'addr': f'{code_va:#x}', 'code': cb.hex()})
        c = P.cpu(i, code_va)
        c['cpl'], c['rflags'] = 0, '0x2'
        cpus.append(c)
        end_rips.append(code_va + len(cb))
    mem = _sys_tables_all(2, {va1: phys_w | P.LEAF, va2: phys_w | P.LEAF}) + [
        dict(P.zero(SYNC_BASE, 0x1000), capture=False),
        dict(P.zero(P.SYS_D(0) + P.SAVE, 8), capture=False),
        dict(P.zero(P.SYS_D(1) + P.SAVE, 8), capture=False),
    ]
    prog = {'system': True, 'ncpu': 2, 'bodies': bodies, 'cpus': cpus, 'memory': mem, 'params': {}}
    rc, out, err = s3.driver(host, runtime, a.fexc, s3.smp_description(prog), a.out / 'smp-pic-write',
                             ['--compile-deadline-ms', '30000'], timeout=60, shape=False, launch=a.launch)
    if rc != 0 or not out:
        problems.append(f'smp-pic-write exit {rc}: {err.strip()[-500:]}')
    else:
        inst = 0
        for i, c in enumerate(out['cpus']):
            if c['stop'] != 'reached' or smp.num(c['rip']) != end_rips[i]:
                problems.append(f"write cpu {i} stopped {c['stop']} {c['reason']}")
            else:
                g = {r: smp.num(c['gpr'][idx]) for idx, r in enumerate(P.REGS)}
                if g['r12'] != 0x1111 or g['r13'] != 0x2222:
                    problems.append(f"write cpu {i} before/after={g['r12']:#x}/{g['r13']:#x}, want 0x1111/0x2222")
                inst += (c['stats']['k1'].get('promotion') or {}).get('installed', 0)
            if c.get('links_check') != 'ok':
                problems.append(f"write cpu {i} links_check={c.get('links_check')}")
        if inst < 1:
            problems.append(f'smp-pic-write expected installed >= 1, got {inst}')

    # 2. Private remap of VA1 (`phys_a` 0x1111 -> `phys_b` 0x3333) while VA2 stays on `phys_a` (0x1111)
    phys_a, phys_b = 0x2a4000, 0x2a7000
    a_bytes = P.asm(f"""org {phys_a:#x}
    mov eax, 0x1111
    inc r8
    test r8d, 0xff
    jnz {phys_a:#x}
    jmp r14
""")
    b_bytes = P.asm(f"""org {phys_b:#x}
    mov eax, 0x3333
    jmp r14
""")
    bodies = [{'addr': f'{phys_a:#x}', 'code': a_bytes.hex()}, {'addr': f'{phys_b:#x}', 'code': b_bytes.hex()}]
    cpus, end_rips = [], []
    for i in range(2):
        va_own = va1 if i == 0 else va2
        code_va = P.SYS_CODE(i)
        save = P.SYS_D(i) + P.SAVE
        text = (
            f'    mov rax, cr3\n    mov [{save:#x}], rax\n    mov rax, {P.SYS_T(i, 0):#x}\n    mov cr3, rax\n'
            '    rdtsc\n    shl rdx, 32\n    or rax, rdx\n    mov r15, rax\n'
            '    mov r8, 0xff\n'
            + _make_barrier(i, 2, 0)
            + f'.rm1_{i}:\n    lea r14, [rel .rm1_ret_{i}]\n    mov rax, {va_own:#x}\n    jmp rax\n.rm1_ret_{i}:\n'
            '    mov r12, rax\n    rdtsc\n    shl rdx, 32\n    or rax, rdx\n    sub rax, r15\n'
            f'    cmp rax, 30000000\n    jb .rm1_{i}\n'
            + _make_barrier(i, 2, 0x80)
        )
        if i == 0:
            pte_va1 = P.sys_leaf(0, 0, va1)
            text += (
                f'    mov rax, {phys_b | P.LEAF:#x}\n    mov [{pte_va1:#x}], rax\n'
                f'    mov rax, {va1:#x}\n    invlpg [rax]\n'
            )
        text += (
            _make_barrier(i, 2, 0x100)
            + f'    lea r14, [rel .rm2_ret_{i}]\n    mov rax, {va_own:#x}\n    jmp rax\n.rm2_ret_{i}:\n'
            '    mov r13, rax\n'
            f'    mov rax, [{save:#x}]\n    mov cr3, rax\n    cmp r11, r11\n'
        )
        cb = P.asm(f'org {code_va:#x}\n' + text)
        bodies.append({'addr': f'{code_va:#x}', 'code': cb.hex()})
        c = P.cpu(i, code_va)
        c['cpl'], c['rflags'] = 0, '0x2'
        cpus.append(c)
        end_rips.append(code_va + len(cb))
    mem = _sys_tables_all(2, {va1: phys_a | P.LEAF, va2: phys_a | P.LEAF}) + [
        dict(P.zero(SYNC_BASE, 0x1000), capture=False),
        dict(P.zero(P.SYS_D(0) + P.SAVE, 8), capture=False),
        dict(P.zero(P.SYS_D(1) + P.SAVE, 8), capture=False),
    ]
    prog = {'system': True, 'ncpu': 2, 'bodies': bodies, 'cpus': cpus, 'memory': mem, 'params': {}}
    rc, out, err = s3.driver(host, runtime, a.fexc, s3.smp_description(prog), a.out / 'smp-pic-remap',
                             ['--compile-deadline-ms', '30000'], timeout=60, shape=False, launch=a.launch)
    if rc != 0 or not out:
        problems.append(f'smp-pic-remap exit {rc}: {err.strip()[-500:]}')
    else:
        inst = 0
        for i, c in enumerate(out['cpus']):
            if c['stop'] != 'reached' or smp.num(c['rip']) != end_rips[i]:
                problems.append(f"remap cpu {i} stopped {c['stop']} {c['reason']}")
            else:
                g = {r: smp.num(c['gpr'][idx]) for idx, r in enumerate(P.REGS)}
                want_after = 0x3333 if i == 0 else 0x1111
                if g['r12'] != 0x1111 or g['r13'] != want_after:
                    problems.append(f"remap cpu {i} before/after={g['r12']:#x}/{g['r13']:#x}, want 0x1111/{want_after:#x}")
                inst += (c['stats']['k1'].get('promotion') or {}).get('installed', 0)
            if c.get('links_check') != 'ok':
                problems.append(f"remap cpu {i} links_check={c.get('links_check')}")
        if inst < 1:
            problems.append(f'smp-pic-remap expected installed >= 1, got {inst}')
    return problems


def _run_smp_flush(a, host, runtime):
    """2 vCPUs promote PIC code while exceeding small store L2/region limits to force flushes."""
    phys = 0x2a0000
    va1, va2 = 0x2a1000, 0x2a2000
    pic_bytes = P.asm(f"""org {phys:#x}
    inc r8
    add r9, r8
    test r8d, 0x3ff
    jnz {phys:#x}
    jmp r14
""")
    bodies = [{'addr': f'{phys:#x}', 'code': pic_bytes.hex()}]
    # 24 small cold blocks in 0x2b0000..0x2b0600 to exceed l2_limit = 16 and trigger store flushes!
    colds = [0x2b0000 + 0x40 * k for k in range(24)]
    for k, ca in enumerate(colds):
        bodies.append(P.body(ca, f'add r11, {k + 1}\njmp r14'))
    cpus, end_rips = [], []
    for i in range(2):
        va_own = va1 if i == 0 else va2
        code_va = P.SYS_CODE(i)
        save = P.SYS_D(i) + P.SAVE
        cold_seq = ''.join(f'    lea r14, [rel .cold_{i}_{k}]\n    jmp {ca:#x}\n.cold_{i}_{k}:\n' for k, ca in enumerate(colds))
        text = (
            f'    mov rax, cr3\n    mov [{save:#x}], rax\n    mov rax, {P.SYS_T(i, 0):#x}\n    mov cr3, rax\n'
            '    rdtsc\n    shl rdx, 32\n    or rax, rdx\n    mov r15, rax\n'
            '    mov r8, 0x3ff\n    xor r9, r9\n    xor r11, r11\n'
            + _make_barrier(i, 2, 0)
            + f'.fl_{i}:\n    lea r14, [rel .fl_ret_{i}]\n    mov rax, {va_own:#x}\n    jmp rax\n.fl_ret_{i}:\n'
            '    rdtsc\n    shl rdx, 32\n    or rax, rdx\n    sub rax, r15\n'
            f'    cmp rax, 30000000\n    jb .fl_{i}\n'
            + cold_seq
            + f'    lea r14, [rel .fl_post_{i}]\n    mov rax, {va_own:#x}\n    jmp rax\n.fl_post_{i}:\n'
            + f'    mov rax, [{save:#x}]\n    mov cr3, rax\n    cmp r11, r11\n'
        )
        cb = P.asm(f'org {code_va:#x}\n' + text)
        bodies.append({'addr': f'{code_va:#x}', 'code': cb.hex()})
        c = P.cpu(i, code_va)
        c['cpl'], c['rflags'] = 0, '0x2'
        cpus.append(c)
        end_rips.append(code_va + len(cb))
    mem = _sys_tables_all(2, {va1: phys | P.LEAF, va2: phys | P.LEAF}) + [
        dict(P.zero(SYNC_BASE, 0x1000), capture=False),
        dict(P.zero(P.SYS_D(0) + P.SAVE, 8), capture=False),
        dict(P.zero(P.SYS_D(1) + P.SAVE, 8), capture=False),
    ]
    prog = {'system': True, 'ncpu': 2, 'bodies': bodies, 'cpus': cpus, 'memory': mem, 'params': {}}
    rc, out, err = s3.driver(host, runtime, a.fexc, s3.smp_description(prog), a.out / 'smp-flush',
                             ['--compile-deadline-ms', '30000'], timeout=60, shape=False, launch=a.launch)
    if rc != 0 or not out:
        return [f'smp-flush exit {rc}: {err.strip()[-500:]}']
    problems = []
    flushes, store_flushes, installed = 0, 0, 0
    for i, c in enumerate(out['cpus']):
        if c['stop'] != 'reached' or smp.num(c['rip']) != end_rips[i]:
            problems.append(f"flush cpu {i} stopped {c['stop']} {c['reason']} native={c.get('native')}")
        else:
            g = {r: smp.num(c['gpr'][idx]) for idx, r in enumerate(P.REGS)}
            want_r9 = _sum_from(0x400, g['r8'])
            if g['r9'] != want_r9 or g['r11'] != 24 * 25 // 2:
                problems.append(f"flush cpu {i} mismatch r9={g['r9']}/{want_r9} r11={g['r11']}")
            k1 = c['stats']['k1']
            flushes += k1.get('flushes', 0)
            promo = k1.get('promotion') or {}
            store_flushes += promo.get('store_flushes', 0)
            installed += promo.get('installed', 0)
        if c.get('links_check') != 'ok':
            problems.append(f"flush cpu {i} links_check={c.get('links_check')}")
    if flushes < 1 or store_flushes < 1 or installed < 1:
        problems.append(f'smp-flush counts too low: flushes={flushes} store_flushes={store_flushes} installed={installed}')
    return problems


def _run_pic_stops(a, host, runtime):
    """Stops on two non-reference PIC aliases (`pic_test = body`, post-NOP/slot, detached) via kicks."""
    phys = 0x2a0000
    va1, va2, va3 = 0x1_0000_1000, 0x1_0000_2000, 0x1_0000_3000
    pic_full = P.asm(f"""org {phys:#x}
    lea rax, [rel .pic_tag]
    mov ecx, 0x200
.lp:
    inc r8
    add r9, r8
    dec ecx
    jnz .lp
    jmp r14
    times 0x80 - ($ - $$) nop
.pic_tag:
    dq 0xfeedfacecafe0001
""")
    code_va = P.SYS_CODE(0)
    text = (
        '    rdtsc\n    shl rdx, 32\n    or rax, rdx\n    mov r15, rax\n'
        '    mov r8, 0x3ff\n    xor r9, r9\n    xor ebp, ebp\n'
        f'    lea r14, [rel .seed_ret]\n    mov rax, {va1:#x}\n    jmp rax\n.seed_ret:\n'
        f'.ps:\n    lea r14, [rel .ps_ret]\n    xor ebp, 1\n    jz .odd\n'
        f'    mov rax, {va2:#x}\n    jmp rax\n'
        f'.odd:\n    lea rax, [rel .do_va3]\n    jmp rax\n'
        f'.do_va3:\n    mov rax, {va3:#x}\n    jmp rax\n'
        '.ps_ret:\n    test ebp, 1\n    jz .was_va3\n    mov r12, rax\n    jmp .chk\n'
        '.was_va3:\n    mov r13, rax\n'
        '.chk:\n    rdtsc\n    shl rdx, 32\n    or rax, rdx\n    sub rax, r15\n'
        '    cmp rax, 60000000\n    jb .ps\n'
        '    cli\n    hlt\n'
    )
    cb = P.asm(f'org {code_va:#x}\n' + text)
    mem = _sys_tables_all(1, {}, hi_overrides={va1: phys | P.LEAF, va2: phys | P.LEAF, va3: phys | P.LEAF})
    c0 = {**P.cpu(0, code_va), 'cpl': 0, 'rflags': '0x2', 'cr3': P.SYS_T(0, 0)}
    desc = _machine_desc([{'addr': f'{phys:#x}', 'code': pic_full.hex()}, {'addr': f'{code_va:#x}', 'code': cb.hex()}], mem, [c0])
    rc, out, err = s3.driver(host, runtime, a.fexc, desc, a.out / 'pic-stops',
                             ['--compile-deadline-ms', '30000', '--kick-vcpu', '0', '--kicks', '128', '--kick-every-us', '100'],
                             timeout=60, shape=False, launch=a.launch)
    if rc != 0 or not out:
        return [f'pic-stops exit {rc}: {err.strip()[-500:]}']
    c = out['cpus'][0]
    problems = []
    if c['stop'] != 'resident' or 'halted' not in c.get('reason', '') or smp.num(c['rip']) != code_va + len(cb):
        problems.append(f"pic-stops stopped {c['stop']} {c['reason']} at {c['rip']}")
    else:
        g = {r: smp.num(c['gpr'][idx]) for idx, r in enumerate(P.REGS)}
        if g['r12'] != va2 + 0x80 or g['r13'] != va3 + 0x80 or g['r9'] != _sum_from(0x400, g['r8']):
            problems.append(f"pic-stops mismatch r12={g['r12']:#x} r13={g['r13']:#x} r9={g['r9']}")
        k1 = c['stats']['k1']
        pic = k1.get('pic') or []
        promo = k1.get('promotion') or {}
        if len(pic) <= 26 or pic[23] < 1 or pic[24] != 0 or pic[25] < 1 or pic[26] < 1:
            problems.append(f"pic entry/svc/share={pic[21:29] if len(pic) > 28 else pic}, want pic[23] >= 1, pic[24] == 0, pic[25] >= 1, pic[26] >= 1")
        if promo.get('installed', 0) < 1 or promo.get('detached_samples', 0) < 1:
            problems.append(f"pic-stops expected installed >= 1 and detached_samples >= 1: {promo} pic={pic[21:29] if len(pic) > 28 else pic}")
        if c.get('links_check') != 'ok' or k1.get('block_at_oracle_mismatches', 0) != 0:
            problems.append(f"links_check={c.get('links_check')} mismatches={k1.get('block_at_oracle_mismatches')}")
    return problems


def _run_private_exclude(a, host, runtime):
    """SMC (`STEP`) + non-Tier0 loop under promotion_threshold = 1 must produce nominated == 0."""
    # `pushfq; pop rax` at entry and right after `mov byte` causes Tier-0 to decline cleanly (`fexc`
    # non-slotted blocks), while `mov byte` mutates the loop body (`mov cl, 0` immediate -> `STEP` block).
    # Run enough iterations (~200ms+) so promotion bells ring while executing `STEP`/`fexc` blocks.
    p1 = 0x110000
    smc_at = 0x112000
    prefix = P.asm(f"""org {p1:#x}
    pushfq
    pop rax
    mov rsp, {STACK_TOP:#x}
    xor r8d, r8d
    xor r9d, r9d
    jmp {smc_at:#x}
""")
    assert p1 + len(prefix) <= smc_at
    # Offsets from smc_at: `pushfq` (1) + `pop rax` (1) + `inc r8` (3) + `mov cl, 0` (2, imm at smc_at + 6)
    smc_body = P.asm(f"""org {smc_at:#x}
    pushfq
    pop rax
    inc r8
    mov cl, 0
    inc r9
    mov byte [{smc_at + 6:#x}], r8b
    pushfq
    pop rax
    cmp r9, 30000
    jb {smc_at:#x}
""")
    full = prefix + b'\x90' * (smc_at - p1 - len(prefix)) + smc_body
    lines = [
        'identity',
        f'body {p1:#x} {full.hex()}',
        'region 0x112000 0x1000',
        f'region {STACK_TOP - 0x1000:#x} 0x1000',
        'cpu',
        f'rip {p1:#x}',
        'rflags 0x2',
        'cpl 0',
        'if 0',
        'gpr ' + ' '.join(hex(STACK_TOP) if r == 'rsp' else '0x0' for r in P.REGS),
    ]
    end_rip = p1 + len(full)
    rc, out, err = s3.driver(host, runtime, a.fexc, '\n'.join(lines) + '\n', a.out / 'private-exclude',
                             ['--compile-deadline-ms', '30000'], timeout=60, shape=True, launch=a.launch)
    if rc != 0 or not out:
        return [f'private-exclude exit {rc}: {err.strip()[-500:]}']
    c = out['cpus'][0]
    problems = []
    if c['stop'] != 'reached' or smp.num(c['rip']) != end_rip:
        problems.append(f"private-exclude stopped {c['stop']} {c['reason']}")
    else:
        g = {r: smp.num(c['gpr'][idx]) for idx, r in enumerate(P.REGS)}
        if g['r8'] != 30000 or g['r9'] != 30000:
            problems.append(f"smc count mismatch r8={g['r8']} r9={g['r9']}")
        if c['stats'].get('steps', 0) < 1000:
            problems.append(f"expected STEP executions >= 1000, got steps={c['stats'].get('steps')}")
        promo = c['stats']['k1'].get('promotion') or {}
        if promo.get('nominated', 0) != 0 or promo.get('installed', 0) != 0:
            problems.append(f"private STEP/fexc loop nominated or installed promotion: {promo} tier0={c['stats']['k1'].get('tier0')} rips={c.get('block_rips')}")
        if c.get('links_check') != 'ok':
            problems.append(f"links_check={c.get('links_check')}")
    return problems


def _forced_loop_desc():
    prefix = P.asm(f"""org {CODE:#x}
    mov rsp, {STACK_TOP:#x}
    rdtsc
    shl rdx, 32
    or rax, rdx
    mov r13, rax
    mov r8, 0xffff
    xor r9, r9
    xor r12d, r12d
    jmp {FORCE_LOOP_RIP:#x}
""")
    cpuid_off = FORCE_LOOP_RIP - CODE - 2
    assert len(prefix) <= cpuid_off
    head = prefix + b'\x90' * (cpuid_off - len(prefix)) + b'\x0f\xa2'
    loop_bytes = P.asm(f"""org {FORCE_LOOP_RIP:#x}
.lt:
    inc r8
    add r9, r8
    test r8d, 0xffff
    jnz .lt
    test r12d, r12d
    jnz .ct
    mov r12d, 1
    jmp {FORCE_LOOP_RIP - 2:#x}
.ct:
    rdtsc
    shl rdx, 32
    or rax, rdx
    sub rax, r13
    cmp rax, 960000
    jae .done
    cmp r8, 200000000
    jb .lt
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


def _run_neg_budget(a, host, runtime):
    text, end_rip = _forced_loop_desc()
    rc, out, err = s3.driver(host, runtime, a.fexc, text, a.out / 'neg-budget',
                             ['--compile-deadline-ms', '30000'], timeout=60, shape=True, launch=a.launch)
    if rc != 0 or not out:
        return [f'neg-budget exit {rc}: {err.strip()[-500:]}']
    c = out['cpus'][0]
    problems = []
    if c['stop'] != 'reached' or smp.num(c['rip']) != end_rip:
        problems.append(f"neg-budget stopped {c['stop']} {c['reason']}")
    else:
        g = {r: smp.num(c['gpr'][idx]) for idx, r in enumerate(P.REGS)}
        if g['r9'] != _sum_from(0x10000, g['r8']):
            problems.append(f"neg-budget checksum r8={g['r8']} r9={g['r9']}")
        promo = c['stats']['k1'].get('promotion') or {}
        if promo.get('budget_refused', 0) < 1 or promo.get('installed', 0) != 0:
            problems.append(f'expected budget_refused >= 1 and installed == 0: {promo}')
        if c.get('links_check') != 'ok':
            problems.append(f"links_check={c.get('links_check')}")
    return problems


def _run_neg_limits(a, host, runtime):
    """Peer stop_at (`0x110203`) inside forced block (`0x110200`) refuses wider replacement cleanly."""
    # Shared identity space: vCPU 0 enters wait_body (`0x110180`, after find() publishes stop_at = 0x110203),
    # sets `[SYNC_BASE] = 1`, and waits for vCPU 1's `[SYNC_BASE + 8] = 1` (with an rdtsc safety bound) before
    # jumping to `0x110203`. vCPU 1 spins on `[SYNC_BASE] == 1` before running `0x110200` and taking its single
    # `cpuid` exit (`0x1101fe`) into `service_promotion(0x110200)`, guaranteeing limit visibility.
    limit_base = 0x110180
    limit_end = 0x110203
    loop_rip = 0x110200
    cpuid_rip = loop_rip - 2
    v1_code = 0x111000
    v1_stack = STACK_TOP + 0x1000

    wait_body = P.asm(f"""org {limit_base:#x}
    mov dword [{SYNC_BASE:#x}], 1
    rdtsc
    shl rdx, 32
    or rax, rdx
    mov r13, rax
.w:
    cmp dword [{SYNC_BASE + 8:#x}], 1
    je .exit
    pause
    rdtsc
    shl rdx, 32
    or rax, rdx
    sub rax, r13
    cmp rax, 240000000
    jb .w
.exit:
    jmp {limit_end:#x}
""")
    assert len(wait_body) <= cpuid_rip - limit_base

    v1_head = P.asm(f"""org {v1_code:#x}
    mov rsp, {v1_stack:#x}
    mov r8, 0xffff
    xor r9, r9
    xor r12d, r12d
.wait_v0:
    pause
    cmp dword [{SYNC_BASE:#x}], 1
    jb .wait_v0
    rdtsc
    shl rdx, 32
    or rax, rdx
    mov r13, rax
    jmp {loop_rip:#x}
""")
    v1_finish = v1_code + len(v1_head)
    v1_tail = P.asm(f"""org {v1_finish:#x}
    mov dword [{SYNC_BASE + 8:#x}], 1
""")
    v1_body = v1_head + v1_tail
    end1 = v1_code + len(v1_body)

    loop_bytes = P.asm(f"""org {loop_rip:#x}
.lt:
    inc r8
    add r9, r8
    test r8d, 0xffff
    jnz .lt
    test r12d, r12d
    jnz .ct
    mov r12d, 1
    jmp {cpuid_rip:#x}
.ct:
    rdtsc
    shl rdx, 32
    or rax, rdx
    sub rax, r13
    cmp rax, 960000
    jae .done
    cmp r8, 200000000
    jb .lt
.done:
    jmp {v1_finish:#x}
""")
    assert loop_bytes[:3] == b'\x49\xff\xc0', f"expected `inc r8` (3 bytes) at {loop_rip:#x}, got {loop_bytes[:3].hex()}"
    wait_full = wait_body + b'\x90' * (cpuid_rip - limit_base - len(wait_body)) + b'\x0f\xa2' + loop_bytes[:3]
    assert len(wait_full) == limit_end - limit_base

    gprs0 = ' '.join(hex(STACK_TOP) if r == 'rsp' else '0x0' for r in P.REGS)
    gprs1 = ' '.join(hex(v1_stack) if r == 'rsp' else '0x0' for r in P.REGS)
    text = '\n'.join([
        'identity',
        f'region {SYNC_BASE:#x} 0x1000',
        f'region {STACK_TOP - 0x1000:#x} 0x2000',
        f'body {limit_base:#x} {wait_full.hex()}',
        f'body {limit_end:#x} {loop_bytes[3:].hex()}',
        f'body {v1_code:#x} {v1_body.hex()}',
        'cpu',
        f'rip {limit_base:#x}',
        'rflags 0x2',
        'cpl 0',
        'if 0',
        f'gpr {gprs0}',
        'cpu',
        f'rip {v1_code:#x}',
        'rflags 0x2',
        'cpl 0',
        'if 0',
        f'gpr {gprs1}',
    ]) + '\n'
    rc, out, err = s3.driver(host, runtime, a.fexc, text, a.out / 'neg-limits',
                             ['--compile-deadline-ms', '30000'], timeout=60, shape=False, launch=a.launch)
    if rc != 0 or not out:
        return [f'neg-limits exit {rc}: {err.strip()[-500:]}']
    cs = out['cpus']
    problems = []
    if cs[0]['stop'] != 'reached' or smp.num(cs[0]['rip']) != limit_end:
        problems.append(f"neg-limits cpu 0 stopped {cs[0]['stop']} {cs[0]['reason']} at {cs[0]['rip']} (want {limit_end:#x})")
    c1 = cs[1]
    if c1['stop'] != 'reached' or smp.num(c1['rip']) != end1:
        problems.append(f"neg-limits cpu 1 stopped {c1['stop']} {c1['reason']} at {c1['rip']} (want {end1:#x})")
    else:
        g = {r: smp.num(c1['gpr'][idx]) for idx, r in enumerate(P.REGS)}
        if g['r9'] != _sum_from(0x10000, g['r8']):
            problems.append(f"neg-limits cpu 1 r9={g['r9']} r8={g['r8']}")
        promo = c1['stats']['k1'].get('promotion') or {}
        if promo.get('installed', 0) != 0 or promo.get('placement_excluded', 0) < 1:
            problems.append(f'expected installed == 0 and placement_excluded >= 1: {promo}')
        if c1.get('links_check') != 'ok' or cs[0].get('links_check') != 'ok':
            problems.append(f"links_check=({cs[0].get('links_check')}, {c1.get('links_check')})")
    return problems


def _run_runtime_variant(a, host, runtime, lf):
    """Verifies `profile` or `pcid-study` runtime builds execute promotion on/off cleanly."""
    prefix = P.asm(f"""org {CODE:#x}
    mov rsp, {STACK_TOP:#x}
    rdtsc
    shl rdx, 32
    or rax, rdx
    mov r13, rax
    mov r8, 0xffff
    xor r9, r9
    jmp {FORCE_LOOP_RIP:#x}
""")
    assert len(prefix) <= FORCE_LOOP_RIP - CODE
    head = prefix + b'\x90' * (FORCE_LOOP_RIP - CODE - len(prefix))
    loop_bytes = P.asm(f"""org {FORCE_LOOP_RIP:#x}
.lt:
    inc r8
    add r9, r8
    test r8d, 0xffff
    jnz .lt
    cmp r8, 50000000
    jb .lt
    rdtsc
    shl rdx, 32
    or rax, rdx
    sub rax, r13
    cmp rax, 120000000
    jae .done
    cmp r8, 1000000000
    jb .lt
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
    rc, out, err = s3.driver(host, runtime, a.fexc, '\n'.join(lines) + '\n', a.out / f'rt-{a.case}',
                             ['--compile-deadline-ms', '30000'], timeout=60, shape=True, launch=a.launch)
    if rc != 0 or not out:
        return [f'{a.case} exit {rc}: {err.strip()[-500:]}']
    c = out['cpus'][0]
    problems = []
    if c['stop'] != 'reached' or smp.num(c['rip']) != end_rip:
        problems.append(f"{a.case} stopped {c['stop']} {c['reason']}")
    else:
        g = {r: smp.num(c['gpr'][idx]) for idx, r in enumerate(P.REGS)}
        if g['r9'] != _sum_from(0x10000, g['r8']):
            problems.append(f"{a.case} checksum r8={g['r8']} r9={g['r9']}")
        promo = c['stats']['k1'].get('promotion') or {}
        want_on = lf.get('debug.translation.promotion') in ('identical', 'fexc')
        if want_on and (promo.get('installed', 0) < 1 or promo.get('detached_samples', 0) < 1):
            problems.append(f'{a.case} expected installed >= 1 and detached_samples >= 1: {promo}')
        if not want_on and promo:
            problems.append(f'{a.case} expected empty promotion stats when off: {promo}')
        if c.get('links_check') != 'ok':
            problems.append(f"links_check={c.get('links_check')}")
    return problems


def _run_l1_relink(a, host, runtime):
    """Indirect `call rbx`/`jmp rbx` L1 bypass + same-page `A_detached -> B_slotted` relink to `B_detached`."""
    prog = P.asm(f"""org {CODE:#x}
    mov rsp, {STACK_TOP:#x}
    xor r8d, r8d
    xor r9d, r9d
    xor r10d, r10d
    xor r11d, r11d
    xor r12d, r12d

    ; Seed B_slotted once before Phase 1 so A_detached links `A_detached -> B_slotted` first.
    mov rbx, .loop_b
    call rbx

    ; Phase 1 (~80 ms): A runs 16384 iters per outer call while B runs 1 iter; A promotes first
    ; (`A_detached`), executes via `call rbx` L1 bypass, and links `A_detached -> B_slotted`.
    mov rbx, .loop_a
    rdtsc
    shl rdx, 32
    or rax, rdx
    mov r13, rax
.p1:
    call rbx
    cmp r8, 5000000
    jb .p1
    rdtsc
    shl rdx, 32
    or rax, rdx
    sub rax, r13
    cmp rax, 80000000
    jb .p1

    ; Phase 2 (~80 ms): B runs 16384 iters per outer call; B promotes second (`B_detached`),
    ; triggering `relink_promo_chunk_local` upgrading `A_detached -> B_detached`, plus `call rbx` L1 dispatch.
    mov r12d, 0x3fff
    mov rbx, .loop_b
    rdtsc
    shl rdx, 32
    or rax, rdx
    mov r13, rax
.p2:
    call rbx
    cmp r10, 5000000
    jb .p2
    rdtsc
    shl rdx, 32
    or rax, rdx
    sub rax, r13
    cmp rax, 80000000
    jb .p2

    ; Phase 3: execute `A -> B` through the upgraded `A_detached -> B_detached` local link
    ; via both `call rbx` and `jmp rbx` indirect dispatch.
    mov r12d, 0xff
    mov rbx, .loop_a
    mov ecx, 16
.p3:
    call rbx
    dec ecx
    jnz .p3
    lea rax, [rel .after_jmp]
    push rax
    jmp rbx
.after_jmp:
    jmp .done

.loop_a:
    inc r8
    add r9, r8
    test r8d, 0x3fff
    jnz .loop_a
.loop_b:
    inc r10
    add r11, r10
    test r10d, r12d
    jnz .loop_b
    ret
.done:
""")
    assert len(prog) <= 0x1000, f'expected single-page program, got {len(prog)} bytes'
    end_rip = CODE + len(prog)
    lines = [
        'identity',
        f'body {CODE:#x} {prog.hex()}',
        f'region {STACK_TOP - 0x1000:#x} 0x1000',
        'cpu',
        f'rip {CODE:#x}',
        'rflags 0x2',
        'cpl 0',
        'if 0',
        'gpr ' + ' '.join(hex(STACK_TOP) if r == 'rsp' else '0x0' for r in P.REGS),
    ]
    rc, out, err = s3.driver(host, runtime, a.fexc, '\n'.join(lines) + '\n', a.out / 'l1-relink',
                             ['--compile-deadline-ms', '30000'], timeout=60, shape=True, launch=a.launch)
    if rc != 0 or not out:
        return [f'l1-relink exit {rc}: {err.strip()[-500:]}']
    c = out['cpus'][0]
    problems = []
    if c['stop'] != 'reached' or smp.num(c['rip']) != end_rip:
        problems.append(f"l1-relink stopped {c['stop']} {c['reason']} at {c['rip']} (want {end_rip:#x})")
        return problems
    g = {r: smp.num(c['gpr'][idx]) for idx, r in enumerate(P.REGS)}
    if g['r8'] < 5_000_000 or (g['r8'] & 0x3fff) != 0 or g['r9'] != _sum_from(1, g['r8']):
        problems.append(f"l1-relink loop A mismatch r8={g['r8']:#x} r9={g['r9']:#x} want {_sum_from(1, g['r8']):#x}")
    if g['r10'] < 5_000_000 or (g['r10'] & 0xff) != 0 or g['r11'] != _sum_from(1, g['r10']):
        problems.append(f"l1-relink loop B mismatch r10={g['r10']:#x} r11={g['r11']:#x} want {_sum_from(1, g['r10']):#x}")
    if g['rcx'] != 0:
        problems.append(f"l1-relink Phase 3 rcx={g['rcx']} (want 0)")
    k1 = c['stats']['k1']
    promo = k1.get('promotion') or {}
    if promo.get('installed', 0) < 2 or promo.get('placed_detached', 0) < 2 or promo.get('detached_samples', 0) < 1:
        problems.append(f"l1-relink expected installed >= 2, placed_detached >= 2, detached_samples >= 1: {promo}")
    if k1.get('block_at_oracle_mismatches', 0) != 0:
        problems.append(f"l1-relink block_at_oracle_mismatches={k1.get('block_at_oracle_mismatches')}")
    if c.get('links_check') != 'ok' or 'check_links ok' not in err:
        problems.append(f"l1-relink links_check={c.get('links_check')} stderr_ok={'check_links ok' in err}")
    return problems


def _run_hot_page_loop(a, host, runtime):
    """Tight Tier-0 loop on one 4 KiB page (never hitting find_from on its own) hits bounded fallback stop
    and promotes to fexc without detached blocks."""
    iters = 80_000_000
    prog = P.asm(f"""org {CODE:#x}
    mov rsp, {STACK_TOP:#x}
    mov r8, 0xffff
    xor r9, r9
    mov rcx, {iters}
    jmp .inner
.inner:
    inc r8
    add r9, r8
    dec rcx
    jnz .inner
.after:
    cpuid
.done:
""")
    assert len(prog) <= 0x1000, f'expected single-page program, got {len(prog)} bytes'
    end_rip = CODE + len(prog)
    lines = [
        'identity',
        f'body {CODE:#x} {prog.hex()}',
        f'region {STACK_TOP - 0x1000:#x} 0x1000',
        'cpu',
        f'rip {CODE:#x}',
        'rflags 0x2',
        'cpl 0',
        'if 0',
        'gpr ' + ' '.join(hex(STACK_TOP) if r == 'rsp' else '0x0' for r in P.REGS),
    ]
    rc, out, err = s3.driver(host, runtime, a.fexc, '\n'.join(lines) + '\n', a.out / 'hot-page-loop',
                             ['--compile-deadline-ms', '30000'], timeout=60, shape=True, launch=a.launch)
    if rc != 0 or not out:
        return [f'hot-page-loop exit {rc}: {err.strip()[-500:]}']
    c = out['cpus'][0]
    problems = []
    if c['stop'] != 'reached' or smp.num(c['rip']) != end_rip:
        problems.append(f"hot-page-loop stopped {c['stop']} {c['reason']} at {c['rip']} (want {end_rip:#x})")
        return problems
    g = {r: smp.num(c['gpr'][idx]) for idx, r in enumerate(P.REGS)}
    want_r8 = 0xffff + iters
    if g['r8'] != want_r8 or g['r9'] != _sum_from(0x10000, want_r8):
        problems.append(f"hot-page-loop checksum mismatch r8={g['r8']:#x} r9={g['r9']:#x} want r8={want_r8:#x} r9={_sum_from(0x10000, want_r8):#x}")
    k1 = c['stats']['k1']
    promo = k1.get('promotion') or {}
    tier0 = k1.get('tier0') or {}
    if tier0.get('blocks_compiled', 0) < 1:
        problems.append(f"hot-page-loop expected tier0.blocks_compiled >= 1: {tier0}")
    if promo.get('warm_pages', 0) < 1:
        problems.append(f"hot-page-loop expected warm_pages >= 1: {promo}")
    if promo.get('fallback_stops', 0) < 1:
        problems.append(f"hot-page-loop expected fallback_stops >= 1 (bounded fallback stop): {promo}")
    if promo.get('turnover_attempts', 0) < 1 or promo.get('turnover_committed', 0) < 1:
        problems.append(f"hot-page-loop expected turnover_attempts >= 1 and turnover_committed >= 1: {promo}")
    if promo.get('installed', 0) != 0 or promo.get('placed_detached', 0) != 0 or k1.get('detached_blocks', 0) != 0:
        problems.append(f"hot-page-loop must emit zero detached/slotted blocks: promo={promo} detached={k1.get('detached_blocks')}")
    if c['stats'].get('compiles', 0) < 2:
        problems.append(f"hot-page-loop expected fexc compile of hot loop after turnover (compiles >= 2): stats={c['stats']}")
    if k1.get('block_at_oracle_mismatches', 0) != 0:
        problems.append(f"hot-page-loop block_at_oracle_mismatches={k1.get('block_at_oracle_mismatches')}")
    if c.get('links_check') != 'ok' or 'check_links ok' not in err:
        problems.append(f"hot-page-loop links_check={c.get('links_check')} stderr_ok={'check_links ok' in err}")
    promo_lines = [json.loads(line.split(' ', 3)[3]) for line in err.splitlines() if line.startswith('natemu-promotion vcpu ')]
    if not promo_lines or promo_lines[0].get('turnover_committed', 0) < 1 or promo_lines[0].get('fallback_stops', 0) < 1:
        problems.append(f"hot-page-loop expected natemu-promotion stderr line with turnover_committed & fallback_stops >= 1: {promo_lines}")
    return problems


def _run_hot_page_smp_smc(a, host, runtime):
    """2-vCPU SMP hot-page turnover racing with concurrent SMC (`cache::written`) on the same 4 KiB page."""
    smc_page = 0x2a0000
    smc_data = smc_page + 0xf00

    # Shared hot code page: tight Tier-0 loop adding `imm32` (at `.patch_imm`) into r9 for rcx iterations.
    smc_bytes = P.asm(f"""org {smc_page:#x}
.loop_fn:
    mov eax, 1
.inner:
    add r9, rax
    dec rcx
    jnz .inner
    jmp r14
""")
    # `mov eax, imm32` is `b8 <imm32>` at offset 0 -> immediate sits at smc_page + 1.
    assert smc_bytes[0] == 0xb8 and int.from_bytes(smc_bytes[1:5], 'little') == 1
    patch_imm_addr = smc_page + 1

    bodies = [{'addr': f'{smc_page:#x}', 'code': smc_bytes.hex()}]
    cpus = []
    halt_rips = []
    for i in range(2):
        code_va = P.SYS_CODE(i)
        if i == 0:
            asm_text = (
                '    xor r8d, r8d\n    xor r9d, r9d\n    xor r10d, r10d\n    xor r11d, r11d\n'
                + _make_barrier(i, 2, 0)
                # Phase 1 (~40 ms): both vCPUs run tight Tier-0 loop on smc_page -> triggers hot-page turnover.
                + '    rdtsc\n    shl rdx, 32\n    or rax, rdx\n    mov r15, rax\n'
                + '.p1_0:\n    mov rcx, 0x100000\n    add r8, rcx\n'
                + f'    lea r14, [rel .p1_ret_0]\n    mov rsi, {smc_page:#x}\n    jmp rsi\n.p1_ret_0:\n'
                + '    rdtsc\n    shl rdx, 32\n    or rax, rdx\n    sub rax, r15\n'
                + '    cmp rax, 40000000\n    jb .p1_0\n'
                + _make_barrier(i, 2, 0x40)
                # Phase 2 (~60 ms): vCPU 0 runs hot loop on smc_page while vCPU 1 hammers smc_page+0xf00 with SMC writes.
                + '    rdtsc\n    shl rdx, 32\n    or rax, rdx\n    mov r15, rax\n'
                + '.p2_0:\n    mov rcx, 0x80000\n    add r8, rcx\n'
                + f'    lea r14, [rel .p2_ret_0]\n    mov rsi, {smc_page:#x}\n    jmp rsi\n.p2_ret_0:\n'
                + '    rdtsc\n    shl rdx, 32\n    or rax, rdx\n    sub rax, r15\n'
                + '    cmp rax, 60000000\n    jb .p2_0\n'
                + f'    mov qword [{SYNC_BASE + 0x100:#x}], 1\n'
                + _make_barrier(i, 2, 0x80)
                # Wait for vCPU 1 to patch imm32 from 1 -> 7.
                + _make_barrier(i, 2, 0xc0)
                # Phase 3: verify newly patched code bytes (imm32 = 7) execute cleanly.
                + '    mov r10, r9\n    xor r9d, r9d\n    mov rcx, 200000\n'
                + f'    lea r14, [rel .p3_ret_0]\n    mov rsi, {smc_page:#x}\n    jmp rsi\n.p3_ret_0:\n'
                + '    mov r11, r9\n    cli\n    hlt\n'
            )
        else:
            asm_text = (
                '    xor r8d, r8d\n    xor r9d, r9d\n    xor r10d, r10d\n    xor r11d, r11d\n'
                + _make_barrier(i, 2, 0)
                # Phase 1 (~40 ms): also run smc_page tightly to exercise SMP turnover + peer kick.
                + '    rdtsc\n    shl rdx, 32\n    or rax, rdx\n    mov r15, rax\n'
                + '.p1_1:\n    mov rcx, 0x100000\n    add r8, rcx\n'
                + f'    lea r14, [rel .p1_ret_1]\n    mov rsi, {smc_page:#x}\n    jmp rsi\n.p1_ret_1:\n'
                + '    rdtsc\n    shl rdx, 32\n    or rax, rdx\n    sub rax, r15\n'
                + '    cmp rax, 40000000\n    jb .p1_1\n'
                + _make_barrier(i, 2, 0x40)
                # Phase 2: repeatedly write smc_data (same 4 KiB page!) while vCPU 0 runs smc_page.
                + '.p2_1:\n'
                + f'    inc qword [{smc_data:#x}]\n'
                + '    mov ecx, 0x4000\n.delay_1:\n    pause\n    dec ecx\n    jnz .delay_1\n'
                + f'    cmp qword [{SYNC_BASE + 0x100:#x}], 0\n    je .p2_1\n'
                + _make_barrier(i, 2, 0x80)
                # Patch immediate in smc_page from 1 -> 7.
                + f'    mov dword [{patch_imm_addr:#x}], 7\n'
                + _make_barrier(i, 2, 0xc0)
                # Phase 3: verify vCPU 1 also sees imm32 = 7.
                + '    mov r10, r9\n    xor r9d, r9d\n    mov rcx, 200000\n'
                + f'    lea r14, [rel .p3_ret_1]\n    mov rsi, {smc_page:#x}\n    jmp rsi\n.p3_ret_1:\n'
                + '    mov r11, r9\n    cli\n    hlt\n'
            )
        code_bytes = P.asm(f'org {code_va:#x}\n' + asm_text)
        bodies.append({'addr': f'{code_va:#x}', 'code': code_bytes.hex()})
        c = P.cpu(i, code_va)
        c['cpl'] = 0
        c['rflags'] = '0x2'
        c['cr3'] = P.SYS_T(i, 0)
        cpus.append(c)
        halt_rips.append(code_va + len(code_bytes))

    mem = _sys_tables_all(2, {}) + [dict(P.zero(SYNC_BASE, 0x1000), capture=False)]
    rc, out, err = s3.driver(host, runtime, a.fexc, _machine_desc(bodies, mem, cpus), a.out / 'hot-page-smp-smc',
                             ['--compile-deadline-ms', '30000'], timeout=60, shape=False, launch=a.launch)
    if rc != 0 or not out:
        return [f'hot-page-smp-smc exit {rc}: {err.strip()[-500:]}']
    problems = []
    warm_total, committed_total, detached_total = 0, 0, 0
    for i, c in enumerate(out['cpus']):
        if c['stop'] != 'resident' or 'halted' not in c.get('reason', '') or smp.num(c['rip']) != halt_rips[i]:
            problems.append(f"cpu {i} stopped {c['stop']} {c['reason']} at {c['rip']} (want halted at {halt_rips[i]:#x})")
            continue
        if c.get('links_check') != 'ok':
            problems.append(f"cpu {i} links_check={c.get('links_check')}")
        g = {r: smp.num(c['gpr'][idx]) for idx, r in enumerate(P.REGS)}
        if g['r10'] != g['r8']:
            problems.append(f"cpu {i} Phase 1+2 sum mismatch: r8={g['r8']:#x} r10={g['r10']:#x}")
        if g['r11'] != 200_000 * 7:
            problems.append(f"cpu {i} Phase 3 post-SMC sum mismatch: r11={g['r11']} want {200_000 * 7}")
        k1 = c['stats']['k1']
        promo = k1.get('promotion') or {}
        warm_total += promo.get('warm_pages', 0)
        committed_total += promo.get('turnover_committed', 0)
        detached_total += promo.get('placed_detached', 0) + promo.get('installed', 0) + k1.get('detached_blocks', 0)
    if warm_total < 1 or committed_total < 1:
        problems.append(f"hot-page-smp-smc expected warm_pages >= 1 and turnover_committed >= 1: warm={warm_total} committed={committed_total}")
    if detached_total != 0:
        problems.append(f"hot-page-smp-smc must emit zero detached/slotted blocks: detached_total={detached_total}")
    return problems


def _run_hot_page_pic_forward(a, host, runtime):
    """CPL-3 shared PIC | TIER0 pages with guarded direct links undergo hot-page turnover to fexc:
    - Phase 1 (Part B): fresh fexc replaces dead PIC stub directly via immediate PIC promotion (`guard_forwards >= 1`).
    - Phase 2 (Part A): dead PIC stub hitting an existing ABS fexc block converts via `check_stub` (`guard_checked >= 1`).
    Both phases execute tens of thousands of cross-page calls while keeping `guard_miss_dead` and `forward_none.other` tiny."""
    # Physical pages for CPL-3 shared PIC targets, callers, and CPL-0 tables (all inside sys_tables'
    # identity-mapped `0x280000..0x2c0000` window).
    gdt_pa, tss_pa, idt_pa, kstack_pa, khalt_pa = 0x280000, 0x281000, 0x282000, 0x283000, 0x284000
    pic_pa_b, pic_pa_a = 0x2a0000, 0x2a1000
    caller_pa_b, caller_pa_a = 0x2a2000, 0x2a3000
    user_code_pa = 0x2a4000
    ustack_pa = 0x2a5000

    # Aliased user VAs (`>= 0x1_0000_0000`, non-global `P.LEAF`).
    va_b1, va_b2 = 0x1_0000_1000, 0x1_0000_2000
    va_a1, va_a2 = 0x1_0000_3000, 0x1_0000_4000
    va_caller_b, va_caller_a = 0x1_0000_5000, 0x1_0000_6000
    va_user = 0x1_0000_7000
    va_ustack = 0x1_0000_9000  # top of user stack page at 0x1_0000_8000

    # Target B (Part B): Tier-0-covered PIC function with inner loop + RIP-relative address check.
    pic_b_bytes = P.asm(f"""org {pic_pa_b:#x}
    lea rax, [rel .tag_b]
.inner_b:
    inc r8
    add r9, r8
    dec ecx
    jnz .inner_b
    jmp r14
    times 0x40 - ($ - $$) nop
.tag_b:
    dq 0x1122334455667788
""")
    # Target A (Part A): identical structure using r10/r11.
    # +32 MiB RIP-relative offset: Tier-0 emits wide 4-word PIC (< 2 GiB), while post-turnover
    # fexc exceeds 3-word pic::REACH (16 MiB) and places ABS, exercising dead PIC -> ABS check_stub.
    pic_a_bytes = P.asm(f"""org {pic_pa_a:#x}
    lea rax, [rel $ + 0x2000000]
.inner_a:
    inc r10
    add r11, r10
    dec ecx
    jnz .inner_a
    jmp r14
    times 0x40 - ($ - $$) nop
.tag_a:
    dq 0x8877665544332211
""")
    # Cross-page callers that establish `Form::Guarded` direct links to `va_b1` and `va_a1` PIC guard stubs.
    caller_b_bytes = P.asm(f"""org {va_caller_b:#x}
    jmp {va_b1:#x}
""")
    caller_a_bytes = P.asm(f"""org {va_caller_a:#x}
    jmp {va_a1:#x}
""")
    # CPL-0 int 0x80 handler: halts cleanly at known `halt_rip`.
    khalt_bytes = P.asm(f"""org {khalt_pa:#x}
    cli
    hlt
""")
    halt_rip = khalt_pa + len(khalt_bytes)

    # User-mode CPL-3 driver body at `va_user`:
    user_bytes = P.asm(f"""org {va_user:#x}
    xor r8d, r8d
    xor r9d, r9d
    xor r10d, r10d
    xor r11d, r11d

    ; Seed PIC | TIER0 for Target B: run `va_b2` first (creates ABS template), then `va_b1`
    ; (reuses template -> promotes to `TRANSLATION | PIC | TIER0`), so `va_b1` runs via the PIC guard stub.
    mov ecx, 1
    lea r14, [rel .sb2]
    mov rsi, {va_b2:#x}
    jmp rsi
.sb2:
    mov r13, rax
    mov ecx, 1
    lea r14, [rel .sb1]
    mov rsi, {va_b1:#x}
    jmp rsi
.sb1:
    mov r12, rax

    ; Phase 1 (Part B): 25,000 cross-page calls through `va_caller_b -> va_b1` (guarded PIC stub).
    ; Each call runs 1,024 iterations (~25.6M iters total, ~30-50 ms -> triggers hot-page turnover!).
    ; After turnover, the very next call via `va_caller_b` misses dead PIC stub -> Part B promotes fresh
    ; fexc directly to PIC -> `forward()` patches `dead_pic_stub -> new_pic_stub` (`guard_forwards >= 1`).
    mov ebx, 25000
.p1_loop:
    mov ecx, 1024
    lea r14, [rel .p1_ret]
    mov rsi, {va_caller_b:#x}
    jmp rsi
.p1_ret:
    dec ebx
    jnz .p1_loop

    ; Seed PIC | TIER0 for Target A: `va_a2` first (ABS template), then `va_a1` (promotes to `TRANSLATION | PIC | TIER0`),
    ; then link `va_caller_a -> va_a1` guarded PIC stub.
    mov ecx, 1
    lea r14, [rel .sa2]
    mov rsi, {va_a2:#x}
    jmp rsi
.sa2:
    mov ecx, 1
    lea r14, [rel .sa1]
    mov rsi, {va_a1:#x}
    jmp rsi
.sa1:
    mov ecx, 1
    lea r14, [rel .sa_link]
    mov rsi, {va_caller_a:#x}
    jmp rsi
.sa_link:

    ; Phase 2a: call `va_a1` via indirect jump (NOT `va_caller_a`!) across 25,000 calls so `pic_pa_a`
    ; hits hot-page turnover AND `va_a1 + 0` is subsequently compiled as an ABS (non-PIC) `fexc` block
    ; while `guard_dead_stub == 0`.
    mov ebx, 25000
.p2a_loop:
    mov ecx, 1024
    lea r14, [rel .p2a_ret]
    mov rsi, {va_a1:#x}
    jmp rsi
.p2a_ret:
    dec ebx
    jnz .p2a_loop

    ; Phase 2b (Part A): 20,000 cross-page calls through `va_caller_a -> dead_pic_stub_a`.
    ; Call #1 hits L2 ABS `fexc` -> `forward()` sees PIC != ABS -> Part A converts `dead_pic_stub_a`
    ; via `check_stub` (`guard_checked >= 1`), so calls #2..20,000 never trap again!
    mov ebx, 20000
.p2_loop:
    mov ecx, 1
    lea r14, [rel .p2_ret]
    mov rsi, {va_caller_a:#x}
    jmp rsi
.p2_ret:
    dec ebx
    jnz .p2_loop

    int 0x80
""")

    # GDT: 0x08 code64 DPL 0, 0x10 data DPL 0, 0x18 data DPL 3, 0x20 code64 DPL 3, 0x30 64-bit TSS.
    gdt = bytearray(0x40)
    for sel, raw in {
        0x08: 0x00af_9a00_0000_ffff,
        0x10: 0x00cf_9200_0000_ffff,
        0x18: 0x00cf_f200_0000_ffff,
        0x20: 0x00af_fa00_0000_ffff,
    }.items():
        gdt[sel:sel + 8] = raw.to_bytes(8, 'little')
    tss_lo = (
        0x67
        | ((tss_pa & 0xff_ffff) << 16)
        | (0x89 << 40)
        | (((tss_pa >> 24) & 0xff) << 56)
    )
    gdt[0x30:0x40] = tss_lo.to_bytes(8, 'little') + (tss_pa >> 32).to_bytes(8, 'little')
    gdtr_mem = (0x3f).to_bytes(2, 'little') + gdt_pa.to_bytes(8, 'little')

    tss = bytearray(0x68)
    tss[4:12] = (kstack_pa + 0x1000).to_bytes(8, 'little')

    # IDT: vector 0x80 (interrupt gate, DPL 3, CS = 0x08 -> khalt_pa).
    idt = bytearray(0x1000)
    gate = (
        (khalt_pa & 0xffff)
        | (0x08 << 16)
        | (0xee00 << 32)  # P=1, DPL=3, type=0xe (64-bit interrupt gate)
        | (((khalt_pa >> 16) & 0xffff) << 48)
    ).to_bytes(8, 'little') + (khalt_pa >> 32).to_bytes(8, 'little')
    idt[0x80 * 16:0x80 * 16 + 16] = gate
    idtr_mem = (0xfff).to_bytes(2, 'little') + idt_pa.to_bytes(8, 'little')

    # CPL-0 bootstrap enters CPL-3 at `va_user` via `iretq`.
    boot_va = P.SYS_CODE(0)
    boot_bytes = P.asm(f"""org {boot_va:#x}
    mov rsp, {kstack_pa + 0x1000:#x}
    lgdt [{gdt_pa + 0x100:#x}]
    lidt [{gdt_pa + 0x120:#x}]
    mov eax, 0x30
    ltr ax
    push 0x1b
    mov rax, {va_ustack:#x}
    push rax
    push 0x2
    push 0x23
    mov rax, {va_user:#x}
    push rax
    iretq
""")

    bodies = [
        {'addr': f'{boot_va:#x}', 'code': boot_bytes.hex()},
        {'addr': f'{pic_pa_b:#x}', 'code': pic_b_bytes.hex()},
        {'addr': f'{pic_pa_a:#x}', 'code': pic_a_bytes.hex()},
        {'addr': f'{caller_pa_b:#x}', 'code': caller_b_bytes.hex()},
        {'addr': f'{caller_pa_a:#x}', 'code': caller_a_bytes.hex()},
        {'addr': f'{user_code_pa:#x}', 'code': user_bytes.hex()},
        {'addr': f'{khalt_pa:#x}', 'code': khalt_bytes.hex()},
    ]
    hi_overrides = {
        va_b1: pic_pa_b | P.LEAF,
        va_b2: pic_pa_b | P.LEAF,
        va_a1: pic_pa_a | P.LEAF,
        va_a2: pic_pa_a | P.LEAF,
        va_caller_b: caller_pa_b | P.LEAF,
        va_caller_a: caller_pa_a | P.LEAF,
        va_user: user_code_pa | P.LEAF,
        va_ustack - 0x1000: ustack_pa | P.LEAF,
    }
    mem = _sys_tables_all(1, {}, hi_overrides=hi_overrides) + [
        {'addr': f'{gdt_pa:#x}', 'data': bytes(gdt).hex(), 'capture': False},
        {'addr': f'{gdt_pa + 0x100:#x}', 'data': gdtr_mem.hex(), 'capture': False},
        {'addr': f'{gdt_pa + 0x120:#x}', 'data': idtr_mem.hex(), 'capture': False},
        {'addr': f'{tss_pa:#x}', 'data': bytes(tss).hex(), 'capture': False},
        {'addr': f'{idt_pa:#x}', 'data': bytes(idt).hex(), 'capture': False},
        dict(P.zero(kstack_pa, 0x1000), capture=False),
        dict(P.zero(ustack_pa, 0x1000), capture=False),
    ]
    c = P.cpu(0, boot_va)
    c['cpl'] = 0
    c['rflags'] = '0x2'
    c['cr3'] = P.SYS_T(0, 0)

    rc, out, err = s3.driver(host, runtime, a.fexc, _machine_desc(bodies, mem, [c]), a.out / 'hot-page-pic-forward',
                             ['--compile-deadline-ms', '30000'], timeout=60, shape=False, launch=a.launch)
    if rc != 0 or not out:
        return [f'hot-page-pic-forward exit {rc}: {err.strip()[-500:]}']
    cpu = out['cpus'][0]
    problems = []
    if cpu['stop'] != 'resident' or 'halted' not in cpu.get('reason', '') or smp.num(cpu['rip']) != halt_rip:
        return [f"hot-page-pic-forward stopped {cpu['stop']} {cpu['reason']} at {cpu['rip']} (want halted at {halt_rip:#x})"]
    if cpu.get('links_check') != 'ok':
        problems.append(f"hot-page-pic-forward links_check={cpu.get('links_check')}")
    g = {r: smp.num(cpu['gpr'][idx]) for idx, r in enumerate(P.REGS)}
    want_r8 = 2 + 25_000 * 1024
    want_r10 = 3 + 25_000 * 1024 + 20_000
    if g['r8'] != want_r8 or g['r9'] != _sum_from(1, want_r8):
        problems.append(f"Phase 1 (Part B) mismatch: r8={g['r8']} (want {want_r8}) r9={g['r9']} (want {_sum_from(1, want_r8)})")
    if g['r10'] != want_r10 or g['r11'] != _sum_from(1, want_r10):
        problems.append(f"Phase 2 (Part A) mismatch: r10={g['r10']} (want {want_r10}) r11={g['r11']} (want {_sum_from(1, want_r10)})")
    if g['r12'] != va_b1 + 0x40 or g['r13'] != va_b2 + 0x40:
        problems.append(f"PIC RIP-rel mismatch: r12={g['r12']:#x} (want {va_b1 + 0x40:#x}) r13={g['r13']:#x} (want {va_b2 + 0x40:#x})")
    k1 = cpu['stats']['k1']
    promo = k1.get('promotion') or {}
    uni = k1.get('unified') or {}
    fn = uni.get('forward_none') or {}
    if promo.get('warm_pages', 0) < 2 or promo.get('turnover_committed', 0) < 2:
        problems.append(f"expected warm_pages >= 2 and turnover_committed >= 2: {promo}")
    if promo.get('placed_detached', 0) != 0 or promo.get('installed', 0) != 0 or k1.get('detached_blocks', 0) != 0:
        problems.append(f"expected zero detached blocks: promo={promo} detached={k1.get('detached_blocks')}")
    if uni.get('links_guarded_pic', 0) < 2:
        problems.append(f"expected links_guarded_pic >= 2: unified={uni}")
    if uni.get('guard_forwards', 0) < 1:
        problems.append(f"Part B expected guard_forwards >= 1 (immediate PIC promotion): unified={uni}")
    if uni.get('guard_checked', 0) < 1:
        problems.append(f"Part A expected guard_checked >= 1 (dead PIC -> ABS check_stub fallback): unified={uni}")
    if uni.get('guard_miss_dead', 0) > 64:
        problems.append(f"dead guard stub trap storm: guard_miss_dead={uni.get('guard_miss_dead')} (want <= 64): unified={uni}")
    if fn.get('other', 0) > 64:
        problems.append(f"forward_none.other exploded: {fn.get('other')} (want <= 64): unified={uni}")
    return problems


def _make_gdt64(gdt_pa):
    """Returns (gdt_bytes, gdtr_bytes) with 64-bit kernel CS=0x08 and DS/SS=0x10."""
    gdt = (
        (0).to_bytes(8, 'little')
        + (0x00af9a000000ffff).to_bytes(8, 'little')  # 0x08: 64-bit kernel code
        + (0x00cf92000000ffff).to_bytes(8, 'little')  # 0x10: 64-bit kernel data
    )
    gdtr = (len(gdt) - 1).to_bytes(2, 'little') + gdt_pa.to_bytes(8, 'little')
    return gdt, gdtr


def _make_idt_gate64(handler_va, cs=0x08, attr=0x8e00):
    """Encodes a 16-byte 64-bit IDT interrupt gate descriptor."""
    lo = (
        (handler_va & 0xffff)
        | (cs << 16)
        | (attr << 32)
        | (((handler_va >> 16) & 0xffff) << 48)
    )
    hi = handler_va >> 32
    return lo.to_bytes(8, 'little') + hi.to_bytes(8, 'little')


def _parse_region_lines(err):
    """Parses `natemu-region vcpu <v> compiles <c> declined <d> admission_failures <f>` lines from stderr."""
    out = []
    for line in err.splitlines():
        if line.startswith('natemu-region vcpu '):
            parts = line.split()
            if len(parts) >= 9:
                out.append({
                    'vcpu': int(parts[2]),
                    'compiles': int(parts[4]),
                    'declined': int(parts[6]),
                    'admission_failures': int(parts[8]),
                })
    return out


def _run_region_hot_page_qual(a, host, runtime):
    """Hot integer diamond-loop on one 4 KiB page under `promotion = hot-page`, `multiblock = true`:
    verifies Tier-0 -> Warm -> single turnover -> REGION (zero double-turnover, zero re-turnover),
    compiles >= 1 Variant C region, and produces exact checksum."""
    iters = 40_000_000
    prog = P.asm(f"""org {CODE:#x}
    mov rsp, {STACK_TOP:#x}
    xor r8d, r8d
    xor r9d, r9d
    mov rcx, {iters}
    jmp .loop
.loop:
    inc r8
    test r8b, 1
    jz .even
    add r9, r8
    jmp .next
.even:
    lea rax, [r8 + r8]
    add r9, rax
.next:
    dec rcx
    jnz .loop
    ; B1 closure: call a bottom-tested loop on the already-promoted hot page whose entry `A` is a bare
    ; `jmp .bt_hdr` (0 hoisted constants, 0 body words) falling straight into `.bt_hdr`.
    xor r10d, r10d
    mov rcx, 100
    call .bt_entry
    jmp .done
.bt_entry:
    jmp .bt_hdr
.bt_body:
    inc r10
.bt_hdr:
    dec rcx
    jnz .bt_body
    ret
.done:
    cpuid
""")
    assert len(prog) <= 0x1000
    end_rip = CODE + len(prog)
    lines = [
        'identity',
        f'body {CODE:#x} {prog.hex()}',
        f'region {STACK_TOP - 0x1000:#x} 0x1000',
        'cpu',
        f'rip {CODE:#x}',
        'rflags 0x2',
        'cpl 0',
        'if 0',
        'gpr ' + ' '.join(hex(STACK_TOP) if r == 'rsp' else '0x0' for r in P.REGS),
    ]
    rc, out, err = s3.driver(host, runtime, a.fexc, '\n'.join(lines) + '\n', a.out / 'region-hot-page-qual',
                             ['--compile-deadline-ms', '30000'], timeout=60, shape=True, launch=a.launch)
    if rc != 0 or not out:
        return [f'region-hot-page-qual exit {rc}: {err.strip()[-500:]}']
    c = out['cpus'][0]
    problems = []
    if c['stop'] != 'reached' or smp.num(c['rip']) != end_rip:
        return [f"region-hot-page-qual stopped {c['stop']} {c['reason']} at {c['rip']} (want {end_rip:#x})"]
    g = {r: smp.num(c['gpr'][idx]) for idx, r in enumerate(P.REGS)}
    want_r9 = (iters // 2) ** 2 + iters * (iters // 2 + 1)
    if g['r8'] != iters or g['r9'] != want_r9 or g['r10'] != 99:
        problems.append(
            f"checksum mismatch r8={g['r8']:#x} r9={g['r9']:#x} r10={g['r10']} want r8={iters:#x} r9={want_r9:#x} r10=99"
        )
    stats = c['stats']
    k1 = stats['k1']
    promo = k1.get('promotion') or {}
    tier0 = k1.get('tier0') or {}
    if tier0.get('blocks_compiled', 0) < 1:
        problems.append(f"expected tier0.blocks_compiled >= 1: {tier0}")
    if promo.get('warm_pages', 0) < 1 or promo.get('fallback_stops', 0) < 1:
        problems.append(f"expected warm_pages >= 1 and fallback_stops >= 1: {promo}")
    if promo.get('turnover_attempts', 0) != 1 or promo.get('turnover_committed', 0) != 1:
        problems.append(f"expected exactly 1 turnover (zero double-turnover / zero re-turnover): {promo}")
    if stats.get('region_compiles', 0) < 2 or stats.get('region_admission_failures', 0) != 0:
        problems.append(f"expected region_compiles >= 2 and region_admission_failures == 0: stats={stats}")
    if k1.get('region_blocks', 0) < 2:
        problems.append(f"expected k1.region_blocks >= 2: k1={k1}")
    reg_lines = _parse_region_lines(err)
    if not reg_lines or reg_lines[0]['compiles'] < 1 or reg_lines[0]['admission_failures'] != 0:
        problems.append(f"expected natemu-region stderr line with compiles >= 1: {reg_lines}")
    if k1.get('detached_blocks', 0) != 0 or k1.get('block_at_oracle_mismatches', 0) != 0:
        problems.append(f"detached={k1.get('detached_blocks')} oracle_mismatches={k1.get('block_at_oracle_mismatches')}")
    if c.get('links_check') != 'ok' or 'check_links ok' not in err:
        problems.append(f"links_check={c.get('links_check')} stderr_ok={'check_links ok' in err}")
    return problems


def _run_region_loop_stop_fault(a, host, runtime):
    """Single-page `H < A` backward-header loop under `multiblock = true`: exercises doorbell preemption stop at
    `RegionStop`, mid-region `#PF` page-base recovery (`(rip & !0xfff) + site.guest_offset`), and SMC
    invalidation on the same 4 KiB page."""
    hot_pa = 0x2a0000
    data_pa = 0x2b0000
    idt_pa = 0x2b1000
    pf_pa = 0x2b2000
    state_pa = 0x2b3000
    kstack_pa = 0x2b4000
    idtr_pa = 0x2b5000
    gdt_pa = 0x2b6000
    gdtr_pa = 0x2b6100
    unmapped_va = 0x5000_0000

    hot_bytes = P.asm(f"""org {hot_pa:#x}
    times 0x10 nop
.hdr:
    inc r8
    mov eax, 1
    add r9, rax
    cmp rcx, 1000
    jne .no_fault
    mov rdx, [rsi]
    add r10, rdx
.no_fault:
    dec rcx
    jnz .hdr
    jmp r14
    times 0x60 - ($ - $$) nop
.entry:
    jmp .hdr
""")
    assert len(hot_bytes) <= 0x1000
    # Locate exact offsets of `mov eax, 1` (SMC target) and `mov rdx, [rsi]` (mid-region #PF site).
    assert hot_bytes.count(b'\xb8\x01\x00\x00\x00') == 1
    smc_imm_addr = hot_pa + hot_bytes.index(b'\xb8\x01\x00\x00\x00') + 1
    assert hot_bytes.count(b'\x48\x8b\x16') == 1
    fault_rip = hot_pa + hot_bytes.index(b'\x48\x8b\x16')
    entry_rip = hot_pa + 0x60
    assert fault_rip < entry_rip, f"expected fault_rip {fault_rip:#x} < entry_rip {entry_rip:#x} (H < A)"

    # #PF handler (vector 14, pushes error code at [rsp], RIP at [rsp+8]).
    pf_bytes = P.asm(f"""org {pf_pa:#x}
    push rax
    mov rax, [rsp + 16]
    mov [{state_pa:#x}], rax
    mov rax, cr2
    mov [{state_pa + 8:#x}], rax
    mov [{state_pa + 16:#x}], r8
    inc qword [{state_pa + 24:#x}]
    mov rsi, {data_pa:#x}
    pop rax
    add rsp, 8
    iretq
""")
    idt = bytearray(0x1000)
    idt[14 * 16:14 * 16 + 16] = _make_idt_gate64(pf_pa)
    idtr_mem = (0xfff).to_bytes(2, 'little') + idt_pa.to_bytes(8, 'little')
    gdt_mem, gdtr_mem = _make_gdt64(gdt_pa)

    p1_iters = 40_000_000
    p2_iters = 10_000
    p3_iters = 1_000
    code_va = P.SYS_CODE(0)
    main_bytes = P.asm(f"""org {code_va:#x}
    mov rsp, {kstack_pa + 0x1000:#x}
    lgdt [{gdtr_pa:#x}]
    lidt [{idtr_pa:#x}]
    xor r8d, r8d
    xor r9d, r9d
    xor r10d, r10d
    ; Phase 1: qualify hot_pa as H < A REGION and run under host doorbells (preemption stops at RegionStop).
    mov rsi, {data_pa:#x}
    mov rcx, {p1_iters}
    lea r14, [rel .p2]
    mov rax, {entry_rip:#x}
    jmp rax
.p2:
    ; Phase 2: trigger mid-region #PF at fault_rip (< entry_rip) when rcx == 1000.
    mov rsi, {unmapped_va:#x}
    mov rcx, {p2_iters}
    lea r14, [rel .p3]
    mov rax, {entry_rip:#x}
    jmp rax
.p3:
    ; Phase 3: SMC write to hot_pa (`mov eax, 1` -> `mov eax, 7`) invalidates the REGION block.
    mov dword [{smc_imm_addr:#x}], 7
    mov rsi, {data_pa:#x}
    mov rcx, {p3_iters}
    lea r14, [rel .done]
    mov rax, {entry_rip:#x}
    jmp rax
.done:
    mov r11, [{state_pa:#x}]
    mov r12, [{state_pa + 8:#x}]
    mov r13, [{state_pa + 16:#x}]
    mov r15, [{state_pa + 24:#x}]
    cli
    hlt
""")
    halt_rip = code_va + len(main_bytes)
    data_init = (0x1234).to_bytes(8, 'little') + bytes(0x1000 - 8)
    bodies = [
        {'addr': f'{code_va:#x}', 'code': main_bytes.hex()},
        {'addr': f'{hot_pa:#x}', 'code': hot_bytes.hex()},
        {'addr': f'{pf_pa:#x}', 'code': pf_bytes.hex()},
    ]
    mem = _sys_tables_all(1, {}) + [
        {'addr': f'{data_pa:#x}', 'data': data_init.hex(), 'capture': False},
        {'addr': f'{idt_pa:#x}', 'data': bytes(idt).hex(), 'capture': False},
        {'addr': f'{idtr_pa:#x}', 'data': idtr_mem.hex(), 'capture': False},
        {'addr': f'{gdt_pa:#x}', 'data': gdt_mem.hex(), 'capture': False},
        {'addr': f'{gdtr_pa:#x}', 'data': gdtr_mem.hex(), 'capture': False},
        dict(P.zero(state_pa, 0x1000), capture=False),
        dict(P.zero(kstack_pa, 0x1000), capture=False),
    ]
    c0 = {**P.cpu(0, code_va), 'cpl': 0, 'rflags': '0x2', 'cr3': P.SYS_T(0, 0)}
    rc, out, err = s3.driver(
        host, runtime, a.fexc, _machine_desc(bodies, mem, [c0]), a.out / 'region-loop-stop-fault',
        ['--compile-deadline-ms', '30000', '--kick-vcpu', '0', '--kicks', '128', '--kick-every-us', '150'],
        timeout=60, shape=True, launch=a.launch,
    )
    if rc != 0 or not out:
        return [f'region-loop-stop-fault exit {rc}: {err.strip()[-500:]}']
    c = out['cpus'][0]
    problems = []
    if c['stop'] != 'resident' or 'halted' not in c.get('reason', '') or smp.num(c['rip']) != halt_rip:
        return [f"region-loop-stop-fault stopped {c['stop']} {c['reason']} at {c['rip']} (want {halt_rip:#x})"]
    g = {r: smp.num(c['gpr'][idx]) for idx, r in enumerate(P.REGS)}
    want_r8 = p1_iters + p2_iters + p3_iters
    want_r9 = p1_iters + p2_iters + 7 * p3_iters
    want_r10 = 3 * 0x1234  # rcx==1000 hits once in each of phases 1, 2 (resumed after #PF), and 3
    want_pf_r8 = p1_iters + (p2_iters - 1000) + 1
    if g['r8'] != want_r8 or g['r9'] != want_r9 or g['r10'] != want_r10:
        problems.append(
            f"loop/SMC mismatch r8={g['r8']} (want {want_r8}) r9={g['r9']} (want {want_r9}) r10={g['r10']:#x} (want {want_r10:#x})"
        )
    if g['r11'] != fault_rip or g['r12'] != unmapped_va or g['r13'] != want_pf_r8 or g['r15'] != 1:
        problems.append(
            f"#PF recovery mismatch rip={g['r11']:#x} (want {fault_rip:#x}) cr2={g['r12']:#x} (want {unmapped_va:#x}) "
            f"r8_at_pf={g['r13']} (want {want_pf_r8}) count={g['r15']} (want 1)"
        )
    stats = c['stats']
    k1 = stats['k1']
    kicks = c.get('kicks') or {}
    if stats.get('region_compiles', 0) < 1 or stats.get('region_admission_failures', 0) != 0:
        problems.append(f"expected region_compiles >= 1 and region_admission_failures == 0: stats={stats}")
    if kicks.get('stops', 0) < 1 or kicks.get('stops_exit', 0) < 1:
        problems.append(f"expected doorbell preemption stop inside REGION (stops_exit >= 1): kicks={kicks}")
    if k1.get('block_at_oracle_mismatches', 0) != 0:
        problems.append(f"oracle_mismatches={k1.get('block_at_oracle_mismatches')}")
    if c.get('links_check') != 'ok' or 'check_links ok' not in err:
        problems.append(f"links_check={c.get('links_check')} stderr_ok={'check_links ok' in err}")
    return problems


def _run_region_sse_avx(a, host, runtime):
    """Pure SSE/AVX hot page (which declines Tier-0 at its very first instruction!) qualifies via `fexc`
    samples -> `REGION`, compiles >= 1 Variant C SSE/AVX region, and produces bit-exact IEEE-754 output."""
    hot_pa = 0x2a0000
    data_pa = 0x2b0000
    out_pa = 0x2b1000
    kstack_pa = 0x2b2000

    hot_bytes = P.asm(f"""org {hot_pa:#x}
.loop:
    vaddpd ymm0, ymm0, ymm1
    test ecx, 1
    jz .skip
    vaddpd ymm2, ymm2, ymm0
.skip:
    dec rcx
    jnz .loop
    vmovupd [rdi], ymm0
    vmovupd [rdi + 32], ymm2
    jmp r14
""")
    assert len(hot_bytes) <= 0x1000

    inner_iters = 5_000_000
    rounds = 6
    code_va = P.SYS_CODE(0)
    main_bytes = P.asm(f"""org {code_va:#x}
    mov rsp, {kstack_pa + 0x1000:#x}
    ; Enable SSE + AVX (CR0.MP=1, CR0.EM=0, CR0.TS=0; CR4.OSFXSR|OSXMMEXCPT|OSXSAVE; XCR0=7).
    mov rax, cr0
    or rax, 2
    and rax, ~0xc
    mov cr0, rax
    mov rax, cr4
    or rax, 0x40600
    mov cr4, rax
    xor ecx, ecx
    mov eax, 7
    xor edx, edx
    xsetbv
    vmovupd ymm1, [{data_pa:#x}]
    mov rbx, {rounds}
    mov rdi, {out_pa:#x}
.round:
    vxorpd ymm0, ymm0, ymm0
    vxorpd ymm2, ymm2, ymm2
    mov rcx, {inner_iters}
    lea r14, [rel .after]
    mov rax, {hot_pa:#x}
    jmp rax
.after:
    dec rbx
    jnz .round
    mov r8, [{out_pa:#x}]
    mov r9, [{out_pa + 8:#x}]
    mov r10, [{out_pa + 16:#x}]
    mov r11, [{out_pa + 24:#x}]
    mov r12, [{out_pa + 32:#x}]
    mov r13, [{out_pa + 40:#x}]
    mov r14, [{out_pa + 48:#x}]
    mov r15, [{out_pa + 56:#x}]
    cli
    hlt
""")
    halt_rip = code_va + len(main_bytes)
    step_vals = (0.25, 0.5, 1.0, 2.0)
    data_init = b''.join(struct.pack('<d', v) for v in step_vals) + bytes(0x1000 - 32)
    bodies = [
        {'addr': f'{code_va:#x}', 'code': main_bytes.hex()},
        {'addr': f'{hot_pa:#x}', 'code': hot_bytes.hex()},
    ]
    mem = _sys_tables_all(1, {}) + [
        {'addr': f'{data_pa:#x}', 'data': data_init.hex(), 'capture': False},
        dict(P.zero(out_pa, 0x1000), capture=False),
        dict(P.zero(kstack_pa, 0x1000), capture=False),
    ]
    c0 = {**P.cpu(0, code_va), 'cpl': 0, 'rflags': '0x2', 'cr3': P.SYS_T(0, 0)}
    rc, out, err = s3.driver(host, runtime, a.fexc, _machine_desc(bodies, mem, [c0]), a.out / 'region-sse-avx',
                             ['--compile-deadline-ms', '30000'], timeout=60, shape=True, launch=a.launch)
    if rc != 0 or not out:
        return [f'region-sse-avx exit {rc}: {err.strip()[-500:]}']
    c = out['cpus'][0]
    problems = []
    if c['stop'] != 'resident' or 'halted' not in c.get('reason', '') or smp.num(c['rip']) != halt_rip:
        return [f"region-sse-avx stopped {c['stop']} {c['reason']} at {c['rip']} (want {halt_rip:#x})"]
    g = {r: smp.num(c['gpr'][idx]) for idx, r in enumerate(P.REGS)}
    # Even `inner_iters`: `ecx` is odd on steps k = 2, 4, ..., inner_iters (sum = (N/2)*(N/2 + 1)).
    odd_step_sum = (inner_iters // 2) * (inner_iters // 2 + 1)
    want_y0 = [struct.unpack('<Q', struct.pack('<d', inner_iters * v))[0] for v in step_vals]
    want_y2 = [struct.unpack('<Q', struct.pack('<d', odd_step_sum * v))[0] for v in step_vals]
    got_y0 = [g['r8'], g['r9'], g['r10'], g['r11']]
    got_y2 = [g['r12'], g['r13'], g['r14'], g['r15']]
    if got_y0 != want_y0 or got_y2 != want_y2:
        problems.append(f"SSE/AVX bit-exact mismatch y0={got_y0} (want {want_y0}) y2={got_y2} (want {want_y2})")
    stats = c['stats']
    k1 = stats['k1']
    promo = k1.get('promotion') or {}
    if promo.get('turnover_committed', 0) < 1:
        problems.append(f"expected pure-fexc SSE/AVX page turnover_committed >= 1: promo={promo}")
    if stats.get('region_compiles', 0) < 1 or stats.get('region_admission_failures', 0) != 0:
        problems.append(f"expected region_compiles >= 1 and region_admission_failures == 0: stats={stats}")
    if k1.get('region_blocks', 0) < 1:
        problems.append(f"expected k1.region_blocks >= 1: k1={k1}")
    if c.get('links_check') != 'ok' or 'check_links ok' not in err:
        problems.append(f"links_check={c.get('links_check')} stderr_ok={'check_links ok' in err}")

    # Regression for pinned avx_high + RFLAGS.RF entry shadow (`try_step_region_entry_shadow` at `stops[0]`):
    # enter `hot_pa` via `iretq` with `RFLAGS.RF = 1` under `stop_at = "tail"` so doorbells interrupt the loop
    # at `stops[0]` on iteration N >= 1 while `rf_entry_pc` is active; upper 128-bit lanes of ymm0/ymm2 must survive.
    gdt_pa = 0x2b3000
    gdtr_pa = 0x2b4000
    gdt_mem, gdtr_mem = _make_gdt64(gdt_pa)
    rf_iters = 50_000
    rf_rounds = 4
    rf_main = P.asm(f"""org {code_va:#x}
    mov rsp, {kstack_pa + 0x1000:#x}
    lgdt [{gdtr_pa:#x}]
    mov rax, cr0
    or rax, 2
    and rax, ~0xc
    mov cr0, rax
    mov rax, cr4
    or rax, 0x40600
    mov cr4, rax
    xor ecx, ecx
    mov eax, 7
    xor edx, edx
    xsetbv
    vmovupd ymm1, [{data_pa:#x}]
    mov rbx, {rf_rounds}
    mov rdi, {out_pa:#x}
.round:
    vxorpd ymm0, ymm0, ymm0
    vxorpd ymm2, ymm2, ymm2
    mov rcx, {rf_iters}
    lea r14, [rel .after]
    mov rdx, rsp
    push 0x10
    push rdx
    push 0x10002
    push 0x08
    mov rax, {hot_pa:#x}
    push rax
    iretq
.after:
    dec rbx
    jnz .round
    mov r8, [{out_pa:#x}]
    mov r9, [{out_pa + 8:#x}]
    mov r10, [{out_pa + 16:#x}]
    mov r11, [{out_pa + 24:#x}]
    mov r12, [{out_pa + 32:#x}]
    mov r13, [{out_pa + 40:#x}]
    mov r14, [{out_pa + 48:#x}]
    mov r15, [{out_pa + 56:#x}]
    cli
    hlt
""")
    rf_halt_rip = code_va + len(rf_main)
    rf_bodies = [
        {'addr': f'{code_va:#x}', 'code': rf_main.hex()},
        {'addr': f'{hot_pa:#x}', 'code': hot_bytes.hex()},
    ]
    rf_mem = _sys_tables_all(1, {}) + [
        {'addr': f'{data_pa:#x}', 'data': data_init.hex(), 'capture': False},
        {'addr': f'{gdt_pa:#x}', 'data': gdt_mem.hex(), 'capture': False},
        {'addr': f'{gdtr_pa:#x}', 'data': gdtr_mem.hex(), 'capture': False},
        dict(P.zero(out_pa, 0x1000), capture=False),
        dict(P.zero(kstack_pa, 0x1000), capture=False),
    ]
    rf_sets = tk_launch.sets({
        'debug.translation.stop_at': 'tail',
        'debug.translation.promotion_interval_us': 500,
        'debug.translation.promotion_warm_threshold': 1,
        'debug.translation.promotion_hot_threshold': 1,
        'debug.translation.promotion_region_threshold': 1,
    })
    rc2, out2, err2 = s3.driver(
        host, runtime, a.fexc, _machine_desc(rf_bodies, rf_mem, [c0]), a.out / 'region-sse-avx-rf-tail',
        ['--compile-deadline-ms', '30000'], timeout=60, shape=True, launch=a.launch, sets=rf_sets,
    )
    if rc2 != 0 or not out2:
        problems.append(f'region-sse-avx-rf-tail exit {rc2}: {err2.strip()[-500:]}')
    else:
        c2 = out2['cpus'][0]
        if c2['stop'] != 'resident' or 'halted' not in c2.get('reason', '') or smp.num(c2['rip']) != rf_halt_rip:
            problems.append(f"region-sse-avx-rf-tail stopped {c2['stop']} {c2['reason']} at {c2['rip']} (want {rf_halt_rip:#x})")
        else:
            g2 = {r: smp.num(c2['gpr'][idx]) for idx, r in enumerate(P.REGS)}
            rf_odd_sum = (rf_iters // 2) * (rf_iters // 2 + 1)
            want2_y0 = [struct.unpack('<Q', struct.pack('<d', rf_iters * v))[0] for v in step_vals]
            want2_y2 = [struct.unpack('<Q', struct.pack('<d', rf_odd_sum * v))[0] for v in step_vals]
            got2_y0 = [g2['r8'], g2['r9'], g2['r10'], g2['r11']]
            got2_y2 = [g2['r12'], g2['r13'], g2['r14'], g2['r15']]
            if got2_y0 != want2_y0 or got2_y2 != want2_y2:
                problems.append(
                    f"region-sse-avx-rf-tail pinned avx_high mismatch y0={got2_y0} (want {want2_y0}) "
                    f"y2={got2_y2} (want {want2_y2})"
                )
            st2 = c2['stats']
            if st2.get('region_compiles', 0) < 1 or st2.get('region_admission_failures', 0) != 0:
                problems.append(f"region-sse-avx-rf-tail expected region_compiles >= 1: stats={st2}")
    return problems


def _run_region_rf_breakpoint(a, host, runtime):
    """Hardware `DR0` execution breakpoint & `RFLAGS.RF` inside a `REGION` (both at `lo < entry` and at
    `entry`), verifying exact hit counts, exact recorded RIPs, and no mis-owned `RF`."""
    hot_pa = 0x2a0000
    idt_pa = 0x2b1000
    db_pa = 0x2b2000
    state_pa = 0x2b3000
    kstack_pa = 0x2b4000
    idtr_pa = 0x2b5000
    gdt_pa = 0x2b6000
    gdtr_pa = 0x2b6100

    hot_bytes = P.asm(f"""org {hot_pa:#x}
    times 0x10 nop
.hdr:
    inc r8
    add r9, r8
    dec rcx
    jnz .hdr
    jmp r14
    times 0x60 - ($ - $$) nop
.entry:
    jmp .hdr
""")
    assert len(hot_bytes) <= 0x1000
    hdr_rip = hot_pa + 0x10
    entry_rip = hot_pa + 0x60

    # #DB handler (vector 1, no error code: [rsp]=RIP, [rsp+8]=CS, [rsp+16]=RFLAGS).
    # Records each hit's RIP into state_pa[8 + count*8], increments state_pa[0], sets RF=1 in stacked RFLAGS.
    db_bytes = P.asm(f"""org {db_pa:#x}
    push rax
    push rbx
    mov rbx, [{state_pa:#x}]
    mov rax, [rsp + 16]
    mov [{state_pa + 8:#x} + rbx*8], rax
    inc rbx
    mov [{state_pa:#x}], rbx
    or qword [rsp + 32], 0x10000
    xor eax, eax
    mov dr6, rax
    pop rbx
    pop rax
    iretq
""")
    idt = bytearray(0x1000)
    idt[1 * 16:1 * 16 + 16] = _make_idt_gate64(db_pa)
    idtr_mem = (0xfff).to_bytes(2, 'little') + idt_pa.to_bytes(8, 'little')
    gdt_mem, gdtr_mem = _make_gdt64(gdt_pa)

    p1_iters = 30_000_000
    code_va = P.SYS_CODE(0)
    main_bytes = P.asm(f"""org {code_va:#x}
    mov rsp, {kstack_pa + 0x1000:#x}
    lgdt [{gdtr_pa:#x}]
    lidt [{idtr_pa:#x}]
    xor r8d, r8d
    xor r9d, r9d
    ; Phase 1: qualify hot_pa as H < A REGION with no breakpoints armed.
    mov rcx, {p1_iters}
    lea r14, [rel .p2]
    mov rax, {entry_rip:#x}
    jmp rax
.p2:
    ; Phase 2: arm DR0 at H < A (hdr_rip), run 5 iterations -> must hit #DB exactly 5 times.
    mov rax, {hdr_rip:#x}
    mov dr0, rax
    mov eax, 1
    mov dr7, rax
    mov rcx, 5
    lea r14, [rel .p2_done]
    mov rax, {entry_rip:#x}
    jmp rax
.p2_done:
    mov r10, [{state_pa:#x}]
    ; Phase 3: arm DR0 at entry A (entry_rip), enter 3 times (4 iters each) -> must hit #DB 3 more times.
    mov rax, {entry_rip:#x}
    mov dr0, rax
    mov rbx, 3
.p3_loop:
    mov rcx, 4
    lea r14, [rel .p3_next]
    mov rax, {entry_rip:#x}
    jmp rax
.p3_next:
    dec rbx
    jnz .p3_loop
    mov r11, [{state_pa:#x}]
    ; Phase 4: disarm DR7 and run 10 more iterations -> #DB count must remain 8.
    xor eax, eax
    mov dr7, rax
    mov rcx, 10
    lea r14, [rel .done]
    mov rax, {entry_rip:#x}
    jmp rax
.done:
    mov r12, [{state_pa:#x}]
    mov r13, [{state_pa + 8:#x}]
    mov r15, [{state_pa + 8 + 7 * 8:#x}]
    cli
    hlt
""")
    halt_rip = code_va + len(main_bytes)
    bodies = [
        {'addr': f'{code_va:#x}', 'code': main_bytes.hex()},
        {'addr': f'{hot_pa:#x}', 'code': hot_bytes.hex()},
        {'addr': f'{db_pa:#x}', 'code': db_bytes.hex()},
    ]
    mem = _sys_tables_all(1, {}) + [
        {'addr': f'{idt_pa:#x}', 'data': bytes(idt).hex(), 'capture': False},
        {'addr': f'{idtr_pa:#x}', 'data': idtr_mem.hex(), 'capture': False},
        {'addr': f'{gdt_pa:#x}', 'data': gdt_mem.hex(), 'capture': False},
        {'addr': f'{gdtr_pa:#x}', 'data': gdtr_mem.hex(), 'capture': False},
        dict(P.zero(state_pa, 0x1000), capture=False),
        dict(P.zero(kstack_pa, 0x1000), capture=False),
    ]
    c0 = {**P.cpu(0, code_va), 'cpl': 0, 'rflags': '0x2', 'cr3': P.SYS_T(0, 0)}
    rc, out, err = s3.driver(host, runtime, a.fexc, _machine_desc(bodies, mem, [c0]), a.out / 'region-rf-breakpoint',
                             ['--compile-deadline-ms', '30000'], timeout=60, shape=True, launch=a.launch)
    if rc != 0 or not out:
        return [f'region-rf-breakpoint exit {rc}: {err.strip()[-500:]}']
    c = out['cpus'][0]
    problems = []
    if c['stop'] != 'resident' or 'halted' not in c.get('reason', '') or smp.num(c['rip']) != halt_rip:
        return [f"region-rf-breakpoint stopped {c['stop']} {c['reason']} at {c['rip']} (want {halt_rip:#x})"]
    g = {r: smp.num(c['gpr'][idx]) for idx, r in enumerate(P.REGS)}
    want_r8 = p1_iters + 5 + 3 * 4 + 10
    want_r9 = _sum_from(1, want_r8)
    if g['r8'] != want_r8 or g['r9'] != want_r9:
        problems.append(f"checksum mismatch r8={g['r8']} (want {want_r8}) r9={g['r9']} (want {want_r9})")
    if (g['r10'], g['r11'], g['r12']) != (5, 8, 8):
        problems.append(f"#DB hit counts mismatch p2={g['r10']} p3={g['r11']} p4={g['r12']} (want 5, 8, 8)")
    if g['r13'] != hdr_rip or g['r15'] != entry_rip:
        problems.append(f"#DB RIPs mismatch first={g['r13']:#x} (want {hdr_rip:#x}) last={g['r15']:#x} (want {entry_rip:#x})")
    stats = c['stats']
    if stats.get('region_compiles', 0) < 1 or stats.get('region_admission_failures', 0) != 0:
        problems.append(f"expected region_compiles >= 1 and region_admission_failures == 0: stats={stats}")
    if c.get('links_check') != 'ok' or 'check_links ok' not in err:
        problems.append(f"links_check={c.get('links_check')} stderr_ok={'check_links ok' in err}")
    return problems


def _run_region_b1_exits_and_rmw(a, host, runtime):
    """Track B1 end-to-end VM test (Part 1):
    - `>4` external literal exits (4 hot `svc #LINK` + 2 cold `dispatch_exit` + doorbell preemption),
    - Plain non-LOCK memory RMW (`add qword [rsi], rax`) hitting RO `#PF` with live incoming `CF=1` (`NZCV_SAVED`
      verified via stacked RFLAGS in `#PF` handler) AND 4 KiB page-crossing `SPLIT` RMW carrying `CF=1` into `adc`."""
    hot_exits_pa = 0x2a0000
    hot_rmw_pa = 0x2a1000
    stubs_pa = 0x2a4000
    idt_pa = 0x2b1000
    pf_pa = 0x2b2000
    state_pa = 0x2b3000
    kstack_pa = 0x2b4000
    idtr_pa = 0x2b5000
    gdt_pa = 0x2b6000
    gdtr_pa = 0x2b6100
    rw_pa = 0x2b7000
    split_pa = 0x2b8000  # 2 contiguous pages: 0x2b8000 + 0x2b9000
    ro_va = 0x1_0000_1000

    # 6 external stub targets at stubs_pa + i*0x40
    tags = (1, 10, 100, 1000, 10000, 100000)
    stubs_buf = bytearray(b'\x90' * (6 * 0x40))
    for i, tag in enumerate(tags):
        sb = P.asm(f"""org {stubs_pa + i * 0x40:#x}
    add r10, {tag}
    jmp r14
""")
        assert len(sb) <= 0x40
        stubs_buf[i * 0x40:i * 0x40 + len(sb)] = sb

    hot_exits_bytes = P.asm(f"""org {hot_exits_pa:#x}
.loop:
    inc r8
    cmp rcx, 1
    jne .next
    cmp rbx, 1
    je {stubs_pa + 0x00:#x}
    cmp rbx, 2
    je {stubs_pa + 0x40:#x}
    cmp rbx, 3
    je {stubs_pa + 0x80:#x}
    cmp rbx, 4
    je {stubs_pa + 0xc0:#x}
    cmp rbx, 5
    je {stubs_pa + 0x100:#x}
    cmp rbx, 6
    je {stubs_pa + 0x140:#x}
.next:
    dec rcx
    jnz .loop
    jmp r14
""")
    assert len(hot_exits_bytes) <= 0x1000

    hot_rmw_bytes = P.asm(f"""org {hot_rmw_pa:#x}
.loop:
    cmp rdx, 1
    add qword [rsi], rax
    adc r11, 0
    dec rcx
    jnz .loop
    jmp r14
""")
    assert len(hot_rmw_bytes) <= 0x1000
    assert hot_rmw_bytes.count(b'\x48\x01\x06') == 1
    rmw_rip = hot_rmw_pa + hot_rmw_bytes.index(b'\x48\x01\x06')

    # #PF handler (vector 14: [rsp]=err, [rsp+8]=RIP, [rsp+16]=CS, [rsp+24]=RFLAGS).
    # Records RIP, CR2, stacked RFLAGS.CF (bit 0), count, then switches RSI to writable `rw_pa` and resumes.
    pf_bytes = P.asm(f"""org {pf_pa:#x}
    push rax
    mov rax, [rsp + 16]
    mov [{state_pa:#x}], rax
    mov rax, cr2
    mov [{state_pa + 8:#x}], rax
    mov rax, [rsp + 32]
    and eax, 1
    mov [{state_pa + 16:#x}], rax
    inc qword [{state_pa + 24:#x}]
    mov rsi, {rw_pa:#x}
    pop rax
    add rsp, 8
    iretq
""")
    idt = bytearray(0x1000)
    idt[14 * 16:14 * 16 + 16] = _make_idt_gate64(pf_pa)
    idtr_mem = (0xfff).to_bytes(2, 'little') + idt_pa.to_bytes(8, 'little')
    gdt_mem, gdtr_mem = _make_gdt64(gdt_pa)

    p1_iters = 25_000_000
    rmw_qual_iters = 15_000_000
    code_va = P.SYS_CODE(0)
    main_bytes = P.asm(f"""org {code_va:#x}
    mov rsp, {kstack_pa + 0x1000:#x}
    lgdt [{gdtr_pa:#x}]
    lidt [{idtr_pa:#x}]
    xor r8d, r8d
    xor r10d, r10d
    xor r11d, r11d

    ; Part A1: qualify hot_exits_pa (>4 literal exits) under host doorbells.
    xor ebx, ebx
    mov rcx, {p1_iters}
    lea r14, [rel .a2]
    mov rax, {hot_exits_pa:#x}
    jmp rax
.a2:
    ; Part A2: exercise all 6 external literal exits (4 hot svc #LINK + 2 cold dispatch_exit).
    mov rbx, 1
.a2_loop:
    mov rcx, 10
    lea r14, [rel .a2_next]
    mov rax, {hot_exits_pa:#x}
    jmp rax
.a2_next:
    inc rbx
    cmp rbx, 6
    jbe .a2_loop

    ; Part B1: qualify hot_rmw_pa (plain non-LOCK RMW) on writable rw_pa.
    xor edx, edx
    mov eax, 1
    mov rsi, {rw_pa:#x}
    mov rcx, {rmw_qual_iters}
    lea r14, [rel .b2]
    mov rbp, {hot_rmw_pa:#x}
    jmp rbp
.b2:
    ; Part B2: RO #PF on `add [rsi], rax` with live incoming CF=1 (`cmp rdx, 1`, rdx=0).
    xor edx, edx
    mov eax, 1
    mov rsi, {ro_va:#x}
    mov rcx, 5
    lea r14, [rel .b3]
    mov rbp, {hot_rmw_pa:#x}
    jmp rbp
.b3:
    ; Part B3: 4 KiB page-crossing SPLIT RMW at split_pa + 0xffc (starts at -2, adds 1 four times -> wraps to 2, CF=1 once).
    xor edx, edx
    mov eax, 1
    mov rsi, {split_pa + 0xffc:#x}
    mov rcx, 4
    lea r14, [rel .done]
    mov rbp, {hot_rmw_pa:#x}
    jmp rbp
.done:
    mov r9, [{rw_pa:#x}]
    mov r12, [{split_pa + 0xffc:#x}]
    mov r13, [{state_pa:#x}]
    mov r14, [{state_pa + 8:#x}]
    mov r15, [{state_pa + 16:#x}]
    mov rbx, [{state_pa + 24:#x}]
    cli
    hlt
""")
    halt_rip = code_va + len(main_bytes)
    split_init = bytearray(0x2000)
    split_init[0xffc:0x1004] = (0xffff_ffff_ffff_fffe).to_bytes(8, 'little')
    ro_leaf = rw_pa | (P.LEAF & ~P.RW)
    bodies = [
        {'addr': f'{code_va:#x}', 'code': main_bytes.hex()},
        {'addr': f'{hot_exits_pa:#x}', 'code': hot_exits_bytes.hex()},
        {'addr': f'{hot_rmw_pa:#x}', 'code': hot_rmw_bytes.hex()},
        {'addr': f'{stubs_pa:#x}', 'code': bytes(stubs_buf).hex()},
        {'addr': f'{pf_pa:#x}', 'code': pf_bytes.hex()},
    ]
    mem = _sys_tables_all(1, {}, hi_overrides={ro_va: ro_leaf}) + [
        {'addr': f'{idt_pa:#x}', 'data': bytes(idt).hex(), 'capture': False},
        {'addr': f'{idtr_pa:#x}', 'data': idtr_mem.hex(), 'capture': False},
        {'addr': f'{gdt_pa:#x}', 'data': gdt_mem.hex(), 'capture': False},
        {'addr': f'{gdtr_pa:#x}', 'data': gdtr_mem.hex(), 'capture': False},
        {'addr': f'{split_pa:#x}', 'data': bytes(split_init).hex(), 'capture': False},
        dict(P.zero(rw_pa, 0x1000), capture=False),
        dict(P.zero(state_pa, 0x1000), capture=False),
        dict(P.zero(kstack_pa, 0x1000), capture=False),
    ]
    c0 = {**P.cpu(0, code_va), 'cpl': 0, 'rflags': '0x2', 'cr3': P.SYS_T(0, 0)}
    rc, out, err = s3.driver(
        host, runtime, a.fexc, _machine_desc(bodies, mem, [c0]), a.out / 'region-b1-exits-and-rmw',
        ['--compile-deadline-ms', '30000', '--kick-vcpu', '0', '--kicks', '128', '--kick-every-us', '150'],
        timeout=60, shape=True, launch=a.launch,
    )
    if rc != 0 or not out:
        return [f'region-b1-exits-and-rmw exit {rc}: {err.strip()[-500:]}']
    c = out['cpus'][0]
    problems = []
    if c['stop'] != 'resident' or 'halted' not in c.get('reason', '') or smp.num(c['rip']) != halt_rip:
        return [f"region-b1-exits-and-rmw stopped {c['stop']} {c['reason']} at {c['rip']} (want {halt_rip:#x})"]
    g = {r: smp.num(c['gpr'][idx]) for idx, r in enumerate(P.REGS)}
    want_r8 = p1_iters + 6 * 10
    want_r10 = sum(tags)
    want_r9 = rmw_qual_iters + 5
    if g['r8'] != want_r8 or g['r10'] != want_r10:
        problems.append(f">4 exits mismatch r8={g['r8']} (want {want_r8}) r10={g['r10']} (want {want_r10})")
    if g['r9'] != want_r9 or g['r12'] != 2 or g['r11'] != 1:
        problems.append(f"RMW/SPLIT mismatch rw={g['r9']} (want {want_r9}) split={g['r12']:#x} (want 2) carry_cnt={g['r11']} (want 1)")
    if g['r13'] != rmw_rip or g['r14'] != ro_va or g['r15'] != 1 or g['rbx'] != 1:
        problems.append(
            f"RMW RO #PF mismatch rip={g['r13']:#x} (want {rmw_rip:#x}) cr2={g['r14']:#x} (want {ro_va:#x}) "
            f"saved_cf={g['r15']} (want 1) pf_cnt={g['rbx']} (want 1)"
        )
    stats = c['stats']
    k1 = stats['k1']
    kicks = c.get('kicks') or {}
    if stats.get('region_compiles', 0) < 2 or stats.get('region_admission_failures', 0) != 0:
        problems.append(f"expected region_compiles >= 2 and region_admission_failures == 0: stats={stats}")
    if kicks.get('stops', 0) < 1 or kicks.get('stops_exit', 0) < 1:
        problems.append(f"expected doorbell preemption stop inside REGION (stops_exit >= 1): kicks={kicks}")
    if k1.get('block_at_oracle_mismatches', 0) != 0:
        problems.append(f"oracle_mismatches={k1.get('block_at_oracle_mismatches')}")
    if c.get('links_check') != 'ok' or 'check_links ok' not in err:
        problems.append(f"links_check={c.get('links_check')} stderr_ok={'check_links ok' in err}")
    return problems


def _run_region_b1_irred_and_split(a, host, runtime):
    """Track B1 end-to-end VM test (Part 2):
    - Irreducible 2-entry loop entered through BOTH cycle headers,
    - Oversized single-block loop (>256 native words, 3x inline `pcmpistri`) split mid-block with doorbell preemption."""
    hot_irred_pa = 0x2a2000
    hot_split_pa = 0x2a3000
    data_pa = 0x2b0000
    kstack_pa = 0x2b4000

    hot_irred_bytes = P.asm(f"""org {hot_irred_pa:#x}
    test edi, 1
    jnz .b2
.b1:
    inc r8
    add r9, 3
    dec rcx
    jz .done
.b2:
    inc r8
    add r9, 5
    dec rcx
    jnz .b1
.done:
    jmp r14
""")
    assert len(hot_irred_bytes) <= 0x1000

    hot_split_bytes = P.asm(f"""org {hot_split_pa:#x}
.loop:
    pcmpistri xmm0, xmm1, 0
    add r10, rcx
    pcmpistri xmm0, xmm1, 0
    add r10, rcx
    pcmpistri xmm0, xmm1, 0
    add r10, rcx
    dec rbx
    jnz .loop
    jmp r14
""")
    assert len(hot_split_bytes) <= 0x1000

    irred_p1 = 20_000_000
    irred_p2 = 10_001
    split_iters = 200_000
    code_va = P.SYS_CODE(0)
    main_bytes = P.asm(f"""org {code_va:#x}
    mov rsp, {kstack_pa + 0x1000:#x}
    ; Enable SSE (CR0.MP=1, EM=0, TS=0; CR4.OSFXSR|OSXMMEXCPT).
    mov rax, cr0
    or rax, 2
    and rax, ~0xc
    mov cr0, rax
    mov rax, cr4
    or rax, 0x600
    mov cr4, rax
    xor r8d, r8d
    xor r9d, r9d
    xor r10d, r10d

    ; Part A: irreducible 2-entry loop entered via .b1 (edi=0), then via .b2 (edi=1).
    xor edi, edi
    mov rcx, {irred_p1}
    lea r14, [rel .a2]
    mov rax, {hot_irred_pa:#x}
    jmp rax
.a2:
    mov edi, 1
    mov rcx, {irred_p2}
    lea r14, [rel .b1]
    mov rax, {hot_irred_pa:#x}
    jmp rax
.b1:
    ; Part B: >256w single-block loop split mid-block (`pcmpistri xmm0, xmm1, 0` returns ecx=6 each time).
    movdqu xmm0, [{data_pa:#x}]
    movdqu xmm1, [{data_pa + 16:#x}]
    mov rbx, {split_iters}
    lea r14, [rel .done]
    mov rax, {hot_split_pa:#x}
    jmp rax
.done:
    cli
    hlt
""")
    halt_rip = code_va + len(main_bytes)
    # xmm0 = "B\0..." (matches byte 'B'); xmm1 = "AAAAAAB\0..." ('B' at index 6 -> pcmpistri imm8=0 sets rcx=6).
    data_init = b'B\x00' + b'\x00' * 14 + b'AAAAAAB\x00' + b'\x00' * 8 + bytes(0x1000 - 32)
    bodies = [
        {'addr': f'{code_va:#x}', 'code': main_bytes.hex()},
        {'addr': f'{hot_irred_pa:#x}', 'code': hot_irred_bytes.hex()},
        {'addr': f'{hot_split_pa:#x}', 'code': hot_split_bytes.hex()},
    ]
    mem = _sys_tables_all(1, {}) + [
        {'addr': f'{data_pa:#x}', 'data': data_init.hex(), 'capture': False},
        dict(P.zero(kstack_pa, 0x1000), capture=False),
    ]
    c0 = {**P.cpu(0, code_va), 'cpl': 0, 'rflags': '0x2', 'cr3': P.SYS_T(0, 0)}
    rc, out, err = s3.driver(
        host, runtime, a.fexc, _machine_desc(bodies, mem, [c0]), a.out / 'region-b1-irred-and-split',
        ['--compile-deadline-ms', '30000', '--kick-vcpu', '0', '--kicks', '128', '--kick-every-us', '150'],
        timeout=60, shape=True, launch=a.launch,
    )
    if rc != 0 or not out:
        return [f'region-b1-irred-and-split exit {rc}: {err.strip()[-500:]}']
    c = out['cpus'][0]
    problems = []
    if c['stop'] != 'resident' or 'halted' not in c.get('reason', '') or smp.num(c['rip']) != halt_rip:
        return [f"region-b1-irred-and-split stopped {c['stop']} {c['reason']} at {c['rip']} (want {halt_rip:#x})"]
    g = {r: smp.num(c['gpr'][idx]) for idx, r in enumerate(P.REGS)}
    want_r8 = irred_p1 + irred_p2
    want_r9 = (irred_p1 // 2) * (3 + 5) + ((irred_p2 + 1) // 2) * 5 + (irred_p2 // 2) * 3
    want_r10 = split_iters * 3 * 6
    if g['r8'] != want_r8 or g['r9'] != want_r9:
        problems.append(f"irreducible loop mismatch r8={g['r8']} (want {want_r8}) r9={g['r9']} (want {want_r9})")
    if g['r10'] != want_r10:
        problems.append(f"mid-block split pcmpistri mismatch r10={g['r10']} (want {want_r10})")
    stats = c['stats']
    k1 = stats['k1']
    if stats.get('region_compiles', 0) < 2 or stats.get('region_admission_failures', 0) != 0:
        problems.append(f"expected region_compiles >= 2 and region_admission_failures == 0: stats={stats}")
    if k1.get('block_at_oracle_mismatches', 0) != 0:
        problems.append(f"oracle_mismatches={k1.get('block_at_oracle_mismatches')}")
    if c.get('links_check') != 'ok' or 'check_links ok' not in err:
        problems.append(f"links_check={c.get('links_check')} stderr_ok={'check_links ok' in err}")
    return problems


def _run_region_rf_sti_shadow(a, host, runtime):
    """Fix 1 + [B-RF-STEP]/[B-SHADOW-RESUME] regression test:
    - Phase 1: qualify `loop_rip` (`hot_pa + 1`) as a loop-header `REGION` (`stops[0]` at `PrivateAOffset`).
    - Phase 2: `#PF -> IRETQ (RFLAGS.RF=1, DR7=0)` returning directly to `loop_rip` WITH concurrent async x2APIC IPIs
      from CPU 1 (`IF=1`, `[rw_pa]=0` set in `#PF` before `IRETQ`): must NOT trigger a `REQUEST_STEP` storm, must
      confirm `#PF` frame has `RF=1`, must clear `RF` on exit (`INT 0x41`), and must NEVER deliver an IRQ at `loop_rip`
      before guest instruction 0 (`mov [rsi], r8`) executes.
    - Phase 3: `STI` (`hot_pa`, falling straight into `loop_rip` with `sti_shadow=1`) under concurrent async x2APIC
      IPIs from CPU 1 + pending self-IPIs: must NOT trigger a `REQUEST_STEP` storm and must NEVER deliver an IRQ at
      `loop_rip` before guest instruction 0 executes.
    - Also runs two stop-test sub-cases (`debug.translation.stop_at = "spurious"` and `"tail"`) directly exercising
      `resume_interrupted` (`[B-SHADOW-RESUME]`) and `step_taken` (`[B-RF-STEP]`)."""
    hot_pa = 0x2a0000
    idt_pa = 0x2b1000
    pf_pa = 0x2b2000
    trap_pa = 0x2b2400
    irq_pa = 0x2b2800
    state_pa = 0x2b3000  # +0: pf_count, +8: rf_leaked, +16: irq_count, +24: bad_shadow, +32: pf_had_rf, +40: phase (2=RF, 3=STI), +48: bad_rf_clear
    sync_pa = 0x2b3800   # +0: phase flag (0=wait, 1=send IPIs, 2=stop), +8: cpu1 done
    kstack0_pa = 0x2b4000
    kstack1_pa = 0x2b5000
    idtr_pa = 0x2b6000
    gdt_pa = 0x2b7000
    gdtr_pa = 0x2b7100
    rw_pa = 0x2b8000
    ro_va = 0x1_0000_1000

    hot_bytes = P.asm(f"""org {hot_pa:#x}
.sti_enter:
    sti
.loop:
    mov [rsi], r8
    inc r8
    dec rcx
    jnz .loop
    jmp r14
""")
    assert len(hot_bytes) <= 0x1000 and hot_bytes[0] == 0xfb
    loop_rip = hot_pa + 1

    # #PF handler (vector 14: [rsp]=err, [rsp+8]=RIP, [rsp+16]=CS, [rsp+24]=RFLAGS).
    # Verifies RF=1 is set in stacked RFLAGS, clears [rw_pa] to detect any premature IRQ delivery before insn 0
    # executes on IRETQ(RF=1), switches RSI to writable rw_pa, and IRETQs directly back to loop_rip.
    pf_bytes = P.asm(f"""org {pf_pa:#x}
    push rax
    inc qword [{state_pa:#x}]
    mov rax, [rsp + 32]
    test eax, 0x10000
    jz .no_rf
    inc qword [{state_pa + 32:#x}]
.no_rf:
    mov qword [{rw_pa:#x}], 0
    mov rsi, {rw_pa:#x}
    pop rax
    add rsp, 8
    iretq
""")
    # INT 0x41 trap handler: verifies RFLAGS.RF is clear on exit from the REGION.
    trap_bytes = P.asm(f"""org {trap_pa:#x}
    push rax
    mov rax, [rsp + 24]
    test eax, 0x10000
    jz .clean
    inc qword [{state_pa + 8:#x}]
.clean:
    pop rax
    iretq
""")
    # Vector 0x50 IRQ handler:
    # - In Phase 3 (STI shadow): RIP == loop_rip with [rw_pa] == 0 is an STI shadow violation (`bad_shadow += 1`).
    # - In Phase 2 (IRETQ RF=1): RIP == loop_rip with [rw_pa] == 0 is legal only with stacked RFLAGS.RF=1 preserved
    #   (never prematurely cleared at stops[0]: if RF==0, `bad_rf_clear += 1`).
    irq_bytes = P.asm(f"""org {irq_pa:#x}
    push rax
    push rcx
    push rdx
    inc qword [{state_pa + 16:#x}]
    mov rax, [rsp + 24]
    cmp rax, {loop_rip:#x}
    jne .ok
    cmp qword [{rw_pa:#x}], 0
    jne .ok
    cmp qword [{state_pa + 40:#x}], 3
    je .sti_viol
    cmp qword [{state_pa + 40:#x}], 2
    jne .ok
    mov rax, [rsp + 40]
    test eax, 0x10000
    jnz .ok
    inc qword [{state_pa + 48:#x}]
    jmp .ok
.sti_viol:
    inc qword [{state_pa + 24:#x}]
.ok:
    mov ecx, 0x80b
    xor eax, eax
    xor edx, edx
    wrmsr
    pop rdx
    pop rcx
    pop rax
    iretq
""")

    idt = bytearray(0x1000)
    idt[14 * 16:14 * 16 + 16] = _make_idt_gate64(pf_pa)
    idt[0x41 * 16:0x41 * 16 + 16] = _make_idt_gate64(trap_pa)
    idt[0x50 * 16:0x50 * 16 + 16] = _make_idt_gate64(irq_pa)
    idtr_mem = (0xfff).to_bytes(2, 'little') + idt_pa.to_bytes(8, 'little')
    gdt_mem, gdtr_mem = _make_gdt64(gdt_pa)
    ro_leaf = rw_pa | (P.LEAF & ~P.RW)

    def _run_one(tag, p1_iters, p2_rounds, p2_inner, p3_rounds, p3_inner, p3b_rounds, p3b_inner,
                 extra_sets=None, max_steps=None):
        code0_va = P.SYS_CODE(0)
        main0_bytes = P.asm(f"""org {code0_va:#x}
    mov rsp, {kstack0_pa + 0x1000:#x}
    lgdt [{gdtr_pa:#x}]
    lidt [{idtr_pa:#x}]
    ; Enable x2APIC on BSP (APIC ID 0).
    mov ecx, 0x1b
    mov eax, 0xfee00d00
    xor edx, edx
    wrmsr
    mov ecx, 0x80f
    mov eax, 0x1ff
    xor edx, edx
    wrmsr
    cli
    mov r8, 1

    ; Phase 1: qualify loop_rip (hot_pa + 1) as a loop-header REGION.
    mov rsi, {rw_pa:#x}
    mov rcx, {p1_iters}
    lea r14, [rel .p2]
    mov rbp, {loop_rip:#x}
    jmp rbp
.p2:
    ; Phase 2: #PF -> IRETQ (RF=1, DR7=0) landing directly on loop_rip with concurrent async IPIs from CPU 1.
    mov qword [{state_pa + 40:#x}], 2
    mov qword [{sync_pa:#x}], 1
    sti
    mov rbx, {p2_rounds}
.p2_loop:
    mov qword [{rw_pa:#x}], 1
    mov rsi, {ro_va:#x}
    mov rcx, {p2_inner}
    lea r14, [rel .p2_after]
    mov rbp, {loop_rip:#x}
    jmp rbp
.p2_after:
    int 0x41
    dec rbx
    jnz .p2_loop

    ; Phase 3a: STI -> loop_rip under concurrent async IPIs from CPU 1.
    cli
    mov qword [{state_pa + 40:#x}], 3
    mov rbx, {p3_rounds}
.p3_loop:
    cli
    mov qword [{rw_pa:#x}], 0
    mov rsi, {rw_pa:#x}
    mov rcx, {p3_inner}
    lea r14, [rel .p3_after]
    mov rbp, {hot_pa:#x}
    jmp rbp
.p3_after:
    dec rbx
    jnz .p3_loop
    cli
    mov qword [{sync_pa:#x}], 2
.wait_c1:
    cmp qword [{sync_pa + 8:#x}], 1
    jne .wait_c1

    ; Phase 3b: STI -> loop_rip with an already-pending self-IPI vector 0x50.
    mov rbx, {p3b_rounds}
.p3b_loop:
    cli
    mov ecx, 0x830
    mov eax, 0x00040050
    xor edx, edx
    wrmsr
    mov qword [{rw_pa:#x}], 0
    mov rsi, {rw_pa:#x}
    mov rcx, {p3b_inner}
    lea r14, [rel .p3b_after]
    mov rbp, {hot_pa:#x}
    jmp rbp
.p3b_after:
    dec rbx
    jnz .p3b_loop

    cli
    mov r9,  [{state_pa:#x}]
    mov r10, [{state_pa + 8:#x}]
    mov r11, [{state_pa + 16:#x}]
    mov r12, [{state_pa + 24:#x}]
    mov r13, [{state_pa + 32:#x}]
    mov r15, [{state_pa + 48:#x}]
    hlt
""")
        halt0_rip = code0_va + len(main0_bytes)

        code1_va = P.SYS_CODE(1)
        main1_bytes = P.asm(f"""org {code1_va:#x}
    mov rsp, {kstack1_pa + 0x1000:#x}
    cli
    mov ecx, 0x1b
    mov eax, 0xfee00c00
    xor edx, edx
    wrmsr
    mov ecx, 0x80f
    mov eax, 0x1ff
    xor edx, edx
    wrmsr
.wait_start:
    mov rax, [{sync_pa:#x}]
    test rax, rax
    jz .wait_start
.send_loop:
    cmp qword [{sync_pa:#x}], 2
    je .done
    mov ecx, 0x830
    mov eax, 0x50
    xor edx, edx
    wrmsr
    mov ecx, 250
.spin:
    dec ecx
    jnz .spin
    jmp .send_loop
.done:
    mov qword [{sync_pa + 8:#x}], 1
    hlt
""")
        halt1_rip = code1_va + len(main1_bytes)

        bodies = [
            {'addr': f'{code0_va:#x}', 'code': main0_bytes.hex()},
            {'addr': f'{code1_va:#x}', 'code': main1_bytes.hex()},
            {'addr': f'{hot_pa:#x}', 'code': hot_bytes.hex()},
            {'addr': f'{pf_pa:#x}', 'code': pf_bytes.hex()},
            {'addr': f'{trap_pa:#x}', 'code': trap_bytes.hex()},
            {'addr': f'{irq_pa:#x}', 'code': irq_bytes.hex()},
        ]
        mem = _sys_tables_all(2, {}, hi_overrides={ro_va: ro_leaf}) + [
            {'addr': f'{idt_pa:#x}', 'data': bytes(idt).hex(), 'capture': False},
            {'addr': f'{idtr_pa:#x}', 'data': idtr_mem.hex(), 'capture': False},
            {'addr': f'{gdt_pa:#x}', 'data': gdt_mem.hex(), 'capture': False},
            {'addr': f'{gdtr_pa:#x}', 'data': gdtr_mem.hex(), 'capture': False},
            dict(P.zero(rw_pa, 0x1000), capture=False),
            dict(P.zero(state_pa, 0x1000), capture=False),
            dict(P.zero(kstack0_pa, 0x1000), capture=False),
            dict(P.zero(kstack1_pa, 0x1000), capture=False),
        ]
        c0 = {**P.cpu(0, code0_va), 'cpl': 0, 'rflags': '0x2', 'cr3': P.SYS_T(0, 0)}
        c1 = {**P.cpu(1, code1_va), 'cpl': 0, 'rflags': '0x2', 'cr3': P.SYS_T(1, 0)}
        sets = tk_launch.sets(extra_sets) if extra_sets else ()
        rc, out, err = s3.driver(
            host, runtime, a.fexc, _machine_desc(bodies, mem, [c0, c1]), a.out / tag,
            ['--compile-deadline-ms', '30000'], timeout=90, shape=True, launch=a.launch, sets=sets,
        )
        if rc != 0 or not out:
            return [f'{tag} exit {rc}: {err.strip()[-500:]}']
        c = out['cpus'][0]
        c1_out = out['cpus'][1]
        probs = []
        if c['stop'] != 'resident' or 'halted' not in c.get('reason', '') or smp.num(c['rip']) != halt0_rip:
            return [f"{tag} cpu0 stopped {c['stop']} {c['reason']} at {c['rip']} (want {halt0_rip:#x})"]
        if c1_out['stop'] != 'resident' or 'halted' not in c1_out.get('reason', '') or smp.num(c1_out['rip']) != halt1_rip:
            return [f"{tag} cpu1 stopped {c1_out['stop']} {c1_out['reason']} at {c1_out['rip']} (want {halt1_rip:#x})"]
        g = {r: smp.num(c['gpr'][idx]) for idx, r in enumerate(P.REGS)}
        want_r8 = 1 + p1_iters + p2_rounds * p2_inner + p3_rounds * p3_inner + p3b_rounds * p3b_inner
        if g['r8'] != want_r8:
            probs.append(f"{tag}: r8 mismatch {g['r8']} (want {want_r8})")
        if g['r9'] != p2_rounds or g['r13'] != p2_rounds:
            probs.append(f"{tag}: #PF/RF mismatch pf_count={g['r9']} pf_had_rf={g['r13']} (want {p2_rounds})")
        if g['r10'] != 0:
            probs.append(f"{tag}: RFLAGS.RF leaked after REGION exit: rf_leaked={g['r10']}")
        if g['r11'] < p3b_rounds:
            probs.append(f"{tag}: expected irq_count >= {p3b_rounds}, got {g['r11']}")
        if g['r12'] != 0:
            probs.append(f"{tag}: STI shadow violated (IRQ delivered at loop_rip before insn 0): bad_shadow={g['r12']}")
        if g['r15'] != 0:
            probs.append(f"{tag}: RFLAGS.RF prematurely cleared at loop_rip before insn 0: bad_rf_clear={g['r15']}")
        stats = c['stats']
        if stats.get('region_compiles', 0) < 1 or stats.get('region_admission_failures', 0) != 0:
            probs.append(f"{tag}: expected region_compiles >= 1 and region_admission_failures == 0: stats={stats}")
        if max_steps is not None and stats.get('steps', 0) >= max_steps:
            probs.append(f"{tag}: REQUEST_STEP storm regressed: steps={stats.get('steps')} (want < {max_steps})")
        k1 = stats['k1']
        if k1.get('block_at_oracle_mismatches', 0) != 0:
            probs.append(f"{tag}: oracle_mismatches={k1.get('block_at_oracle_mismatches')}")
        if c.get('links_check') != 'ok' or 'check_links ok' not in err:
            probs.append(f"{tag}: links_check={c.get('links_check')} stderr_ok={'check_links ok' in err}")
        return probs

    problems = []
    # Main run: 500x IRETQ(RF=1, DR7=0) + 500x STI onto loop_rip under concurrent async IPIs.
    # Before Fix 1, this forced >= 1000 REQUEST_STEP exits; after Fix 1, steps stays well below 250.
    problems += _run_one('region-rf-sti-shadow', 25_000_000, 500, 4, 500, 400, 20, 4, max_steps=250)
    # Stop-test sub-runs exercising [B-SHADOW-RESUME] (STOP_TEST_SPURIOUS) and [B-RF-STEP] (STOP_TEST_TAIL).
    fast_promo = {
        'debug.translation.promotion_interval_us': 500,
        'debug.translation.promotion_warm_threshold': 1,
        'debug.translation.promotion_hot_threshold': 1,
        'debug.translation.promotion_region_threshold': 1,
    }
    problems += _run_one('region-rf-sti-spurious', 2_000_000, 30, 4, 30, 40, 10, 4,
                         extra_sets={**fast_promo, 'debug.translation.stop_at': 'spurious'})
    problems += _run_one('region-rf-sti-tail', 50_000, 20, 4, 20, 20, 10, 4,
                         extra_sets={**fast_promo, 'debug.translation.stop_at': 'tail'})
    return problems


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('--fexc', type=pathlib.Path, required=True)
    ap.add_argument('--out', type=pathlib.Path, required=True)
    ap.add_argument('--launch', type=pathlib.Path, required=True)
    ap.add_argument('--case', choices=('smp-pic', 'smp-flush', 'pic-stops', 'private-exclude',
                                       'neg-budget', 'neg-limits', 'l1-relink', 'profile-rt', 'pcid-on', 'pcid-off',
                                       'hot-page-loop', 'hot-page-smp-smc', 'hot-page-pic-forward',
                                       'region-hot-page-qual', 'region-loop-stop-fault',
                                       'region-sse-avx', 'region-rf-breakpoint',
                                       'region-b1-exits-and-rmw', 'region-b1-irred-and-split',
                                       'region-rf-sti-shadow'), required=True)
    a = ap.parse_args()
    a.out.mkdir(parents=True, exist_ok=True)
    host, runtime, lf = _runtime(a)
    if a.case == 'smp-pic':
        problems = _run_smp_pic_alias(a, host, runtime) + _run_smp_pic_write_and_remap(a, host, runtime)
    elif a.case == 'smp-flush':
        problems = _run_smp_flush(a, host, runtime)
    elif a.case == 'pic-stops':
        problems = _run_pic_stops(a, host, runtime)
    elif a.case == 'private-exclude':
        problems = _run_private_exclude(a, host, runtime)
    elif a.case == 'neg-budget':
        problems = _run_neg_budget(a, host, runtime)
    elif a.case == 'neg-limits':
        problems = _run_neg_limits(a, host, runtime)
    elif a.case == 'l1-relink':
        problems = _run_l1_relink(a, host, runtime)
    elif a.case == 'hot-page-loop':
        problems = _run_hot_page_loop(a, host, runtime)
    elif a.case == 'hot-page-smp-smc':
        problems = _run_hot_page_smp_smc(a, host, runtime)
    elif a.case == 'hot-page-pic-forward':
        problems = _run_hot_page_pic_forward(a, host, runtime)
    elif a.case == 'region-hot-page-qual':
        problems = _run_region_hot_page_qual(a, host, runtime)
    elif a.case == 'region-loop-stop-fault':
        problems = _run_region_loop_stop_fault(a, host, runtime)
    elif a.case == 'region-sse-avx':
        problems = _run_region_sse_avx(a, host, runtime)
    elif a.case == 'region-rf-breakpoint':
        problems = _run_region_rf_breakpoint(a, host, runtime)
    elif a.case == 'region-b1-exits-and-rmw':
        problems = _run_region_b1_exits_and_rmw(a, host, runtime)
    elif a.case == 'region-b1-irred-and-split':
        problems = _run_region_b1_irred_and_split(a, host, runtime)
    elif a.case == 'region-rf-sti-shadow':
        problems = _run_region_rf_sti_shadow(a, host, runtime)
    else:
        problems = _run_runtime_variant(a, host, runtime, lf)
    print(f"promotion-{a.case}: {'ok' if not problems else problems}", flush=True)
    report = [{'name': f'promotion-{a.case}', 'problems': problems}]
    failures = [f'promotion-{a.case}: {p}' for p in problems]
    (a.out / 'promotion.json').write_text(json.dumps({'report': report}, indent=1) + '\n')
    tkr.from_report(report, failures).write(a.out / 'results.json')
    return int(bool(failures))


if __name__ == '__main__':
    testenv.require_framework(__file__)
    sys.exit(main())
