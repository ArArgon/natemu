#!/usr/bin/env python3
"""Directed regression tests for EL1 Tier-0 promotion, forwarding, and doorbell behavior.

Modes (`--only`):
- `cross-page`: Two vCPUs sharing `gpa0` (`HI + 0x1ffb..0x2000`) with differing page-1 mappings (`XT(0)` vs `XT(1)`)
  across `TIER0 -> 2-page TIER1` promotion (`pic = off/on`, `tier0_wait = false/true`, `CPL = 0/3`). Guards `same_pages`
  in `crates/runtime/src/cache.rs` so a 1-page Tier-0 never forwards directly into a 2-page Tier-1 body.

Writes DIR/tier0.json and DIR/results.json; exit status 1 on any failure.
"""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
from testkit import launch, program_harness  # noqa: E402
import testkit.results as tkr  # noqa: E402
import argparse, json

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path[:0] = [
    str(pathlib.Path(__file__).resolve().parent),
    str(ROOT / 'tools'),
    str(ROOT / 'tools' / 'reference'),
    str(ROOT / 'tools' / 'bench' / 'smp'),
]
import run_k1, run_slice3_vm as s3, run_u4 as u4, smp  # noqa: E402


def _tier0_sum(out, key):
    cpus = out.get('cpus') or [out]
    return sum(c.get('stats', {}).get('k1', {}).get('tier0', {}).get(key, 0) for c in cpus)


def run_cross_page(a, host, runtime):
    """Two vCPUs sharing gpa0 (`HI + 0x1ffb`) with differing page-1 frames (`XT(0)` vs `XT(1)`)."""
    n = 2
    warm, iters = 2, 16384
    target_va = u4.HI + 0x1ffb
    # Shared page 0 (`XS`, offset 0xffb..0x1000): `add r8d, 1` (4B) + opcode `0xb8` (1B of `mov eax, imm32`).
    page0 = bytearray(b'\x90' * 0x1000)
    page0[0xffb:0x1000] = b'\x41\x83\xc0\x01\xb8'
    funcs = [(u4.XS, bytes(page0))]
    for v in range(n):
        page1 = bytearray(b'\x90' * 0x1000)
        page1[0x000:0x005] = (0x5000 + v).to_bytes(4, 'little') + b'\xc3'
        funcs.append((u4.XT(v), bytes(page1)))

    matrix = [
        ('cpl0-pic-off-nowait', 0, 'off', False),
        ('cpl0-pic-all-wait', 0, 'all', True),
        ('cpl3-pic-off-wait', 3, 'off', True),
        ('cpl3-pic-user64-nowait', 3, 'user64', False),
    ]
    report, failures = [], []
    for tag, cpl, pic_mode, wait_mode in matrix:
        mem, cr3 = u4.tables(n, lambda v: {1: u4.XS, 2: u4.XT(v)})
        loops = []
        for v in range(n):
            want = 0x5000 + v
            lbl_w = u4.lab('xw')
            lbl_loop = u4.lab('xl')
            lbl_ok = u4.lab('xo')
            lbl_skip = u4.lab('xs')
            # Periodically trip EL1 via `cpuid` so async completions drain mid-loop when `tier0_wait = false`.
            drain_el1 = (
                f'    test r11d, 0x7ff\n    jnz {lbl_skip}\n    xor eax, eax\n    cpuid\n{lbl_skip}:\n'
                if not wait_mode else ''
            )
            body_text = (
                '    xor r8d, r8d\n    xor r9d, r9d\n    xor r10d, r10d\n'
                f'    mov r11d, {warm}\n{lbl_w}_lp:\n'
                f'    mov rdx, {target_va:#x}\n    call rdx\n'
                f'    cmp eax, {want:#x}\n    je {lbl_w}_ok\n    inc r9\n{lbl_w}_ok:\n'
                f'    dec r11d\n    jnz {lbl_w}_lp\n'
                f'    mov qword [{u4.READY + 8 * v:#x}], 1\n'
                + ''.join(u4.wait_eq(u4.READY + 8 * j, 1) for j in range(n))
                + f'    mov r11d, {iters}\n{lbl_loop}:\n'
                f'    mov rdx, {target_va:#x}\n    call rdx\n'
                f'    inc r10\n    cmp eax, {want:#x}\n    je {lbl_ok}\n    inc r9\n{lbl_ok}:\n'
                + drain_el1
                + f'    dec r11d\n    jnz {lbl_loop}\n'
            )
            if cpl == 3:
                umem, ucode = u4.user_body(v, body_text)
                mem += umem
                loops.append(ucode)
            else:
                loops.append(body_text)

        bodies = [u4.program(v, cr3[v], loops[v]) for v in range(n)]
        text, ends = u4.description(n, bodies, cr3, mem, funcs)
        work = a.out / 'work' / f'cross-page-{tag}'
        sets = launch.sets({
            'debug.translation.pic': pic_mode,
            'debug.translation.tier0_wait': wait_mode,
            'debug.translation.check_links': True,
        })
        rc, out, err = s3.driver(host, runtime, a.fexc, text, work, ['--compile-deadline-ms', '30000'],
                                 timeout=120, sets=sets, shape=True, launch=a.launch)
        problems = []
        if rc != 0 or not out:
            problems.append(f'driver exit {rc}: {err.strip()[-600:]}')
        else:
            cpus = out.get('cpus') or [out]
            for v, c in enumerate(cpus):
                if c['stop'] != 'reached' or smp.num(c['rip']) != ends[v]:
                    problems.append(f"cpu{v} stopped {c['stop']} {c['reason']} at {c['rip']} (end {ends[v]:#x})")
                problems += [f'cpu{v} {p}' for p in s3.per_vcpu_checks(c) if 'host requests' not in p]
            ok_chk, bad_chk = err.count('check_links ok'), err.count('check_links FAILED')
            if bad_chk or ok_chk != n:
                problems.append(f'check_links: {ok_chk} of {n} vCPUs ok, {bad_chk} failed')
            if not problems:
                for v, c in enumerate(cpus):
                    g = u4.gprs(c)
                    if g['r8'] != warm + iters or g['r10'] != iters or g['r9'] != 0:
                        problems.append(
                            f"cpu{v}: r8={g['r8']} (want {warm + iters}), r10={g['r10']} (want {iters}), "
                            f"r9={g['r9']} (cross-CR3 page-1 misexecution)"
                        )
            compiled = _tier0_sum(out, 'blocks_compiled')
            installed = _tier0_sum(out, 'promotes_installed')
            if compiled < 1:
                problems.append(f'tier0.blocks_compiled={compiled}, want >= 1')
            if installed < 1:
                problems.append(f'tier0.promotes_installed={installed}, want >= 1')
        name = f'cross-page/{tag}'
        print(f"{name}: {'ok' if not problems else problems}", flush=True)
        report.append({'name': name, 'problems': problems})
        failures += [f'{name}: {p}' for p in problems]
    return report, failures


def _jmp_rel32(src, dst):
    return b'\xe9' + (dst - (src + 5)).to_bytes(4, 'little', signed=True)


def run_doorbell(a, _host, _runtime):
    """Real KICK_SGI doorbell coverage at every Tier-0 entry, prologue, bypass, relink_stub, and svc #PROMOTE word."""
    a.hooks_host = getattr(a, 'hooks_host', None)
    a.hooks_runtime = getattr(a, 'hooks_runtime', None)
    h_host, h_rt = run_k1.hooks_build(a)

    owner = 0x150000
    owner_cross = 0x150ffb
    # Keep `caller` and `gate` on `owner`'s page (`Form::Local` direct EL0 links, never checked traps)
    caller = 0x150100
    gate = 0x150200
    filler_base = 0x160000
    filler_stride = 0x400
    filler_count = 200

    # `0x14f000..0x151000`: `[0x14fff]` holds `sti` (0xfb) before `owner` (`0x150000`), and `0x150ffb..0x151005` crosses page.
    page_owner_base = bytearray(b'\x90' * 0x2000)
    page_owner_base[0x0fff] = 0xfb
    page_owner_base[0x1000:0x1005] = b'\x41\x83\xc0\x01\xc3'
    page_owner_base[0x1ffb:0x2000] = b'\x41\x83\xc0\x01\xb8'
    page_cross1 = bytearray(b'\x90' * 0x1000)
    page_cross1[0x000:0x005] = b'\x00\x50\x00\x00\xc3'
    filler_one = (b'\x66\x0f\xc8' + b'\x83\xc2\x01' * 120 + b'\xc3').ljust(filler_stride, b'\x90')
    filler_bytes = filler_one * filler_count

    base_sets = {
        'debug.translation.guards': True,
        'debug.translation.pic': 'off',
        'debug.translation.fast_miss': False,
        'debug.pcid.low_cr3': 'off',
    }

    def run_sub(tag, target, trigger, spec, warm_iters, shadowed, cross=False, far=False):
        page_owner = bytearray(page_owner_base)
        # Keep `caller` in FEX Tier-1 (`bswap ax` is unsupported in Tier-0) so it never re-promotes at iter 16
        # and stays directly linked (`Form::Local`) to `tier0(target)`'s ENTRY_OFFSET (`b_body` / `b relink_stub`).
        page_owner[0x1100:0x1108] = b'\x66\x0f\xc8' + _jmp_rel32(caller + 3, target)
        page_owner[0x1200:0x1205] = _jmp_rel32(gate, caller)
        funcs = [(owner - 0x1000, bytes(page_owner)), (owner_cross + 5, bytes(page_cross1))]
        if far:
            funcs.append((filler_base, filler_bytes))
        mem, cr3 = u4.tables(1)

        if shadowed:
            lbl_sw = u4.lab('sw')
            lbl_ret = u4.lab('sr')
            body_text = (
                '    cli\n    xor r8d, r8d\n'
                + (f'    mov ecx, {warm_iters}\n{lbl_sw}:\n'
                   f'    mov rax, {caller:#x}\n    call rax\n    dec ecx\n    jnz {lbl_sw}\n'
                   if warm_iters else '')
                + f'    lea rcx, [rel {lbl_ret}]\n    push rcx\n'
                + f'    mov rax, {owner - 1:#x}\n    jmp rax\n{lbl_ret}:\n    cli\n'
            )
        else:
            lbl_w = u4.lab('dw')
            lbl_f = u4.lab('df')
            pre_calls = warm_iters if not far else 2
            post_calls = 0 if not far else warm_iters - pre_calls
            warm_call = caller if (cross or far) else target
            parts = ['    cli\n    xor r8d, r8d\n']
            if pre_calls:
                parts.append(
                    f'    mov r12d, {pre_calls}\n{lbl_w}:\n'
                    f'    mov rax, {warm_call:#x}\n    call rax\n    dec r12d\n    jnz {lbl_w}\n'
                )
            if far:
                parts.append(
                    f'    mov rbx, {filler_base:#x}\n    mov r12d, {filler_count}\n{lbl_f}:\n'
                    f'    mov rax, rbx\n    call rax\n    add rbx, {filler_stride:#x}\n'
                    f'    dec r12d\n    jnz {lbl_f}\n'
                )
                if post_calls:
                    lbl_w2 = u4.lab('dw2')
                    parts.append(
                        f'    mov r12d, {post_calls}\n{lbl_w2}:\n'
                        f'    mov rax, {warm_call:#x}\n    call rax\n    dec r12d\n    jnz {lbl_w2}\n'
                    )
            lbl_end = u4.lab('de')
            parts.append(f'    lea rcx, [rel {lbl_end}]\n    push rcx\n    mov rax, {gate if (cross or far) else trigger:#x}\n    jmp rax\n{lbl_end}:\n')
            body_text = ''.join(parts)

        trig = owner - 1 if shadowed else (gate if (cross or far) else trigger)
        run_sets = dict(base_sets)
        run_sets['debug.translation.guard_stop'] = f'{target:x},{trig:x},5,{spec:x}'
        if cross or far:
            run_sets['debug.translation.tier0_wait'] = True
        if far:
            run_sets['machine.shared_code_mib'] = 630
            run_sets['debug.store.region_chunks'] = 1
            run_sets['debug.store.region_bytes'] = 131072
        bodies = [u4.program(0, cr3[0], body_text)]
        text, ends = u4.description(1, bodies, cr3, mem, funcs)
        work = a.out / 'work' / f'doorbell-{tag}'
        rc, out, err = s3.driver(h_host, h_rt, a.fexc, text, work, ['--compile-deadline-ms', '30000'],
                                 timeout=120, sets=launch.sets(run_sets), shape=True, launch=a.launch)
        problems = []
        if rc != 0 or not out:
            problems.append(f'driver exit {rc}: {err.strip()[-600:]}')
            return problems
        got = out['cpus'][0]
        gk1 = got['stats']['k1']
        t0 = gk1.get('tier0', {})
        if gk1.get('guard_stop_break', [0, 0, 0]) != [0, 0, 0]:
            problems.append(f"guard_stop_break={gk1.get('guard_stop_break')}")
        if shadowed:
            if got['stop'] != 'reached' or smp.num(got['rip']) != ends[0]:
                problems.append(f"shadowed stop={got['stop']} reason={got['reason']} rip={got['rip']}")
            if got['kicks']['stops_entry'] != 0:
                problems.append(f"shadowed stops_entry={got['kicks']['stops_entry']}, want 0")
            if smp.num(got['gpr'][8]) != warm_iters + 1:
                problems.append(f"shadowed r8={got['gpr'][8]}, want {warm_iters + 1}")
        else:
            intid, wanted, elr = map(smp.num, got['native'])
            if got['stop'] != 'resident' or not got['reason'].startswith('guard_test '):
                problems.append(f"stop={got['stop']} reason={got['reason']} native={got['native']}")
            else:
                if intid != 1 or wanted == 0 or elr != wanted or got['kicks']['stops_entry'] < 1:
                    problems.append(f"SGI mismatch native={got['native']} kicks={got['kicks']}")
                if smp.num(got['rip']) != target:
                    problems.append(f"rip={got['rip']}, want {target:#x}")
            if (cross or far) and t0.get('promotes_forwarded_relink', 0) < 1:
                problems.append(f'tier0={t0}, want promotes_forwarded_relink >= 1')
            if far and t0.get('promotes_forwarded_direct', 0) != 0:
                problems.append(f'tier0={t0}, want promotes_forwarded_direct == 0 (Case 1b)')
        return problems

    cases = [
        ('nop', owner, caller, 0x0, 1, False, False, False),
        *((f'prologue-w{k}', owner, caller, k, 1, False, False, False) for k in range(1, 7)),
        ('body-entry', owner, caller, 0x7, 1, False, False, False),
        ('svc-promote', owner, caller, 0x20, 15, False, False, False),
        ('b-body', owner_cross, gate, 0x8, 16, False, True, False),
        ('b-relink-stub', owner, gate, 0x8, 16, False, False, True),
        *((f'relink-stub-w{k}', owner, gate, 0x10 + k, 16, False, False, True) for k in range(4)),
        ('sti-shadow-nop', owner, owner, 0x0, 1, True, False, False),
        ('sti-shadow-prologue', owner, owner, 0x3, 1, True, False, False),
        ('sti-shadow-promote', owner, owner, 0x20, 15, True, False, False),
    ]
    report, failures = [], []
    for spec_args in cases:
        tag = spec_args[0]
        problems = run_sub(*spec_args)
        name = f'doorbell/{tag}'
        print(f"{name}: {'ok' if not problems else problems}", flush=True)
        report.append({'name': name, 'problems': problems})
        failures += [f'{name}: {p}' for p in problems]
    return report, failures


def run_guard_forward(a, host, runtime):
    """Tier-1 guarded stub -> Tier-0 R0 Half-0 guard forward must never branch directly across BARRIER_TIER0 Flip 2."""
    caller_va = 0x150000
    target_va = 0x152000
    filler_base = 0x200000
    filler_stride = 0x100
    filler_count = 3200

    # `caller`: `bswap ax` keeps it in Tier-1 (`R1`), then direct `jmp target_va` (`Form::Guarded` -> `target.stub`).
    caller_code = b'\x66\x0f\xc8' + _jmp_rel32(caller_va + 3, target_va)
    # Initial `target`: `bswap ax; mov eax, 0x1111; ret` -> placed in Tier-1 (`R1`).
    target_code = b'\x66\x0f\xc8\xb8\x11\x11\x00\x00\xc3'
    # Filler blocks without `bswap ax` -> placed in Tier-0 (`R0`), filling Half 0 then Half 1 to trigger Flip 2.
    filler_one = (b'\x83\xc2\x01' * 75 + b'\xc3').ljust(filler_stride, b'\x90')
    filler_bytes = filler_one * filler_count

    mem, cr3 = u4.tables(1)
    funcs = [
        (caller_va, caller_code),
        (target_va, target_code),
        (filler_base, filler_bytes),
    ]
    lbl_warm = u4.lab('gfw')
    lbl_fill = u4.lab('gff')
    body_text = (
        '    cli\n    xor r8d, r8d\n    xor r9d, r9d\n    xor edx, edx\n'
        f'    mov ecx, 20\n{lbl_warm}:\n'
        f'    mov rax, {caller_va:#x}\n    call rax\n    dec ecx\n    jnz {lbl_warm}\n'
        # Rewrite `target` to `mov eax, 0x2222; ret` (Tier-0 eligible, invalidating `target` in `R1`).
        '    mov rax, 0x9090c300002222b8\n'
        f'    mov qword [{target_va:#x}], rax\n'
        f'    mov rax, {caller_va:#x}\n    call rax\n'
        '    mov r8d, eax\n'
        f'    mov rbx, {filler_base:#x}\n    mov ecx, {filler_count}\n{lbl_fill}:\n'
        f'    mov rax, rbx\n    call rax\n    add rbx, {filler_stride:#x}\n'
        f'    dec ecx\n    jnz {lbl_fill}\n'
        f'    mov rax, {caller_va:#x}\n    call rax\n'
        '    mov r9d, eax\n'
    )
    umem, ucode = u4.user_body(0, body_text)
    mem += umem
    bodies = [u4.program(0, cr3[0], ucode)]
    text, ends = u4.description(1, bodies, cr3, mem, funcs)
    sets = launch.sets({
        'debug.translation.guards': True,
        'debug.translation.pic': 'off',
        'debug.translation.fast_miss': False,
        'debug.translation.tier0_wait': True,
        'debug.translation.check_links': True,
        'machine.shared_code_mib': 256,
        'debug.store.region_chunks': 4,
    })
    work = a.out / 'work' / 'guard-forward'
    rc, out, err = s3.driver(
        host, runtime, a.fexc, text, work, ['--compile-deadline-ms', '30000'],
        timeout=120, sets=sets, shape=True, launch=a.launch,
    )
    problems = []
    if rc != 0 or not out:
        problems.append(f'driver exit {rc}: {err.strip()[-600:]}')
    else:
        c = out['cpus'][0]
        if c['stop'] != 'reached' or smp.num(c['rip']) != ends[0]:
            problems.append(f"stopped {c['stop']} {c['reason']} at {c['rip']} (end {ends[0]:#x})")
        problems += [f'cpu0 {p}' for p in s3.per_vcpu_checks(c) if 'host requests' not in p]
        ok_chk, bad_chk = err.count('check_links ok'), err.count('check_links FAILED')
        if bad_chk or ok_chk != 1:
            problems.append(f'check_links: {ok_chk} of 1 vCPUs ok, {bad_chk} failed ({err.strip()[-400:]})')
        g = u4.gprs(c)
        if g['r8'] != 0x2222 or g['r9'] != 0x2222:
            problems.append(f"r8={g['r8']:#x} r9={g['r9']:#x}, want 0x2222/0x2222")
        t0 = c.get('stats', {}).get('k1', {}).get('tier0', {})
        u = c.get('stats', {}).get('k1', {}).get('unified', {})
        resets = u.get('resets', {})
        store_capacity_resets = sum(resets.get(k, 0) for k in ('code', 'records', 'l2', 'wrap'))
        if t0.get('blocks_full', 0) < 2 or store_capacity_resets != 0:
            problems.append(
                f"blocks_full={t0.get('blocks_full', 0)} store_resets={resets}, want >= 2 and no code/records/l2/wrap flush"
            )
        if u.get('guard_checked', 0) < 1 or u.get('forward_none', {}).get('far', 0) < 1:
            problems.append(
                f"guard_checked={u.get('guard_checked', 0)} forward_none={u.get('forward_none')}, "
                "want >= 1 checked fallback instead of Tier-1 -> Tier-0 direct guard forward"
            )
    name = 'guard-forward'
    print(f"{name}: {'ok' if not problems else problems}", flush=True)
    return [{'name': name, 'problems': problems}], [f'{name}: {p}' for p in problems]


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('--fexc', type=pathlib.Path, required=True)
    ap.add_argument('--out', type=pathlib.Path, required=True)
    ap.add_argument('--launch', type=pathlib.Path, required=True)
    ap.add_argument('--only', choices=['cross-page', 'doorbell', 'guard-forward'], default='cross-page')
    a = ap.parse_args()
    a.out.mkdir(parents=True, exist_ok=True)
    host, runtime = program_harness.release_build()
    report, failures = {'cross-page': run_cross_page, 'doorbell': run_doorbell, 'guard-forward': run_guard_forward}[a.only](a, host, runtime)
    (a.out / 'tier0.json').write_text(json.dumps({'only': a.only, 'report': report}, indent=1) + '\n')
    tkr.from_report(report, failures).write(a.out / 'results.json')
    return int(bool(failures))


if __name__ == '__main__':
    testenv.require_framework(__file__)
    sys.exit(main())
