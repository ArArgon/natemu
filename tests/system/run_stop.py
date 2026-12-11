#!/usr/bin/env python3
"""Stops by the private tail (docs/restructure/shared-code-plan.md section 5 and chunk 3, the `shared-stop` case): the K1
programs (tests/system/run_k1.py, natemu only) under the resident's stop tests (`debug.translation.stop_at`,
`cache::Control::stop_test`). At every block entry from the resident, generated code runs 1 to 48 instructions by software
step (one more each round) and then takes a doorbell exactly as an IRQ there: in a block (its hot copy or its code), at a
probing split stub, in a shared probe (the probe's return moved into the tail), in the dispatcher, at
a block's first word or an exit word. From a tail on, every word is stepped and checked to be the tail's (or a probe's
returning into it) until the stop is taken: a stop lost (a stop word missing, a return not moved) halts `bad_stop`. On odd
rounds a second doorbell a few steps later finds the vCPU in the tail already (merged, nothing built); every eighth round
the block is killed just before (`cache::invalidate` of its page: a peer's write as its drain sees it), so a stop is
taken in a dead block; and once in eight rounds the stop is left wanted outside a tail (as the PIC study's `svc` test leaves
it), so a resume mid-block builds the tail. Each stop's RIP and state are the exit's, so every program must give exactly its
values (k1_expected, the QEMU-decided states), at block sizes default and 1 and at 2 and 4 vCPUs.

- `tail`: every stop by the tail. Required over the runs (`natemu_abi::execution::cache::tail` counters): tails built (at
  a doorbell and at a resume), stops at a tail's stop word, doorbells in the tail, tails of dead blocks, of blocks with a REP string's self-exit, a
  probing split stub and a link linked in its `svc` word (L-s), probe returns moved, stops at an exit word; no tail refused
  and no fallback step.
- `step`: every tail refused, so each stop is the fallback's: a software step from the doorbell's word to the block's next
  exit (or its entry into the resident). Required: refusals, fallback steps, stops at an exit word, no tail built.
- `flush`: stop at a site in a relocated PIC instance, flush on the first tail abort and check the exact recovered RIP
  before re-fetching the guest instruction. The separate shared-stop-flush case selects the two fault programs.
- `rep-entry`: take a real doorbell at the full entry of a shared block starting with REP.
- `r3-probe` (D8): region-3 crossing store under `tail`, asserting probe return moved into region-3 tail and exact store.
- `d6-shadow` (D6): shadowed non-REP PIC entry at two RIP aliases across `full_entry`/`STORE_BASE`/`entry`, plus
  `first_test_fires` (`X87GUESS`) under `MOV SS` / `STI` shadow with pending guest interrupt delivery.
- `d5-guard` (D5): cross-page guarded link stop clearing stale `RF` (`completed` on `in_guard`), plus second real IRQ
  in `DISPATCH` after a `STEP` IRQ set `stop_wanted` (`stops + merged == irqs`).

    tests/system/run_stop.py --fexc FEXC --out DIR [--cpus 2 4] [--modes tail,step] [--programs a,b]

Run by tools/natemu-test (tests/system/family.toml), which holds the VM lock; exit 1 on any failure."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
from testkit import program_harness  # noqa: E402
import testkit.results as tkr  # noqa: E402
from testkit.launch import sets as launch_sets  # noqa: E402
from testkit.launchfile import LaunchFile  # noqa: E402
import argparse, json, os, subprocess

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path[:0] = [str(ROOT / 'tools'), str(ROOT / 'tools' / 'reference'), str(ROOT / 'tools' / 'bench' / 'smp')]
import run_k1 as K, run_slice1_vm as vm, run_slice3_vm as s3, smp, programs as P, compat  # noqa: E402

# `natemu_abi::execution::cache::tail` and `natemu_abi::pic::count`.
BUILT, AT_RESUME, PROBE, DEAD, REP, RUN, SVC_LINKED, SPLIT, STOPS, IN_TAIL, REFUSED, AT_EXIT, TEST, STEPS, FLUSH_AT_ABORT, REP_SCHEDULE, FP_RERUN, REP_LAST, X87_GUESS = range(19)
NAMES = ('built', 'at_resume', 'probe', 'dead', 'rep', 'run', 'svc_linked', 'split', 'stops', 'in_tail', 'refused', 'at_exit',
         'test', 'steps', 'flush_at_abort', 'rep_schedule', 'fp_rerun', 'rep_last', 'x87_guess')
ENTRY_STOPS = 21
# Probing split stubs (probe-*), REP strings (pic-rep*), links in `svc` words and checked links (pic-*), links kept and
# cut across TLB events and writes (the rest).
PROGRAMS = 'probe-copy,probe-share,pic-rep,pic-repexit,pic-two,pic-twosrc,pic-xm,pic-write,pic-xwrite,cr3-link,remap-link,local-write,kill-out'
# (counter, at least) per mode; (counter, at most).
LEAST = {
    'tail': [(BUILT, 1), (AT_RESUME, 1), (STOPS, 1), (IN_TAIL, 1), (DEAD, 1), (REP, 1), (SPLIT, 1), (SVC_LINKED, 1), (PROBE, 1), (AT_EXIT, 1), (TEST, 1)],
    'flush': [(FLUSH_AT_ABORT, 1)],
    'rep-entry': [(REP_SCHEDULE, 1)],
    'step': [(REFUSED, 1), (STEPS, 1), (AT_EXIT, 1), (TEST, 1)],
}
MOST = {'rep-entry': [(REFUSED, 0)], 'flush': [(REFUSED, 0)], 'tail': [(REFUSED, 0), (STEPS, 0)], 'step': [(BUILT, 0), (STOPS, 0)]}


def _install_idt(d, vector, label, idt_off=K.IDT):
    gate = d + idt_off + 16 * vector
    return (f'    lea rax, [rel {label}]\n    mov [{gate:#x}], ax\n    mov word [{gate + 2:#x}], 8\n'
            f'    mov word [{gate + 4:#x}], 0x8e00\n    shr rax, 16\n    mov [{gate + 6:#x}], ax\n'
            f'    shr rax, 16\n    mov [{gate + 8:#x}], eax\n'
            f'    mov word [{d + idt_off + 0x800:#x}], 0xfff\n    mov rax, {d + idt_off:#x}\n'
            f'    mov [{d + idt_off + 0x802:#x}], rax\n    lidt [{d + idt_off + 0x800:#x}]\n')


def _call_reg(tag, addr):
    return f'    lea r13, [rel .c_{tag}]\n    mov rax, {addr:#x}\n    jmp rax\n.c_{tag}:\n'


def _mem_map(cpu):
    return {smp.num(m['addr']): bytes.fromhex(m['data']) for m in cpu.get('memory', [])}


def _high_alias_tables(i, mapping):
    """Map `K.RV1` / `K.RV3` (`K.HIGH + ...`) in CPU `i`'s table 0 using spare table pages +0x5000..+0x7000."""
    base = P.SYS_T(i, 0)
    nonleaf = P.P | P.RW | P.US | P.A
    ix = lambda va, lvl: (va >> (12 + 9 * lvl)) & 511
    pt = {ix(va, 0): phys | P.LEAF for va, phys in mapping.items()}
    slices = [
        (base + 8 * ix(K.HIGH, 3), [base + 0x5000 | nonleaf]),
        (base + 0x5000 + 8 * ix(K.HIGH, 2), [base + 0x6000 | nonleaf]),
        (base + 0x6000 + 8 * ix(K.HIGH, 1), [base + 0x7000 | nonleaf]),
    ]
    slices += [(base + 0x7000 + 8 * k, [v]) for k, v in pt.items()]
    return [{'addr': f'0x{a:x}', 'data': b''.join(e.to_bytes(8, 'little') for e in es).hex(), 'capture': False}
            for a, es in slices]


def _run_driver(host, runtime, fexc, prog, out_dir, extra=(), sets=None, timeout=180, shape=True, launch=None):
    """One run-program of a program description: `sets` ({key: value}) over the case's launch file `launch`."""
    sets = sets or {}
    rc, out, err = s3.driver(host, runtime, fexc, s3.smp_description(prog), out_dir, list(extra), timeout=timeout,
                             sets=launch_sets(sets), shape=shape, launch=launch)
    problems = []
    if rc != 0 or not out:
        return None, [f'driver exit {rc}: {err[-400:]}']
    cpus = out.get('cpus') or [out]
    for v, c in enumerate(cpus):
        end = s3.body_end(prog, smp.num(prog['cpus'][v]['rip']))
        if c['stop'] != 'reached' or smp.num(c['rip']) != end:
            problems.append(f"cpu{v} stopped {c['stop']} {c['reason']} at {c['rip']} (end {end:#x})")
        if sets.get('debug.translation.check_block_at') or (launch and LaunchFile.load(launch).get('debug.translation.check_block_at')):
            k1 = c['stats']['k1']
            if k1.get('block_at_oracle_checks', 0) < 1:
                problems.append(f"cpu{v}: block_at_oracle_checks={k1.get('block_at_oracle_checks', 0)}, want >= 1")
            if k1.get('block_at_oracle_mismatches', 0) != 0:
                problems.append(f"cpu{v}: block_at_oracle_mismatches={k1.get('block_at_oracle_mismatches', 0)}, want 0")
        problems += [f'cpu{v}: {p}' for p in s3.per_vcpu_checks(c)]
    return cpus, problems


def run_r3_probe(a, host, runtime):
    """D8: region-3 crossing store under `tail`, asserting region-3 probe return into region-3 tail."""
    d = P.SYS_D(0)
    owner = d + K.GS + 0x600
    start = P.SYS_CODE(0)
    n_iters = 64
    body = (f'    lea r13, [rel .filled]\n    mov rax, {K.HIGH:#x}\n    jmp rax\n.filled:\n'
            f'    xor ebp, ebp\n    mov r14d, {n_iters}\n.r3l:\n'
            f'    xor eax, eax\n    cpuid\n'
            f'{_call_reg("p3", owner)}'
            f'    dec r14d\n    jnz .r3l\n')
    p3 = P.asm(f'org {owner:#x}\ninc ebp\nmov rax, {K.RG_VALUE:#x}\nadd rax, rbp\nmov rdi, {d + K.RG_STORE:#x}\nmov [rdi], rax\njmp r13')
    prog = {
        'format': 'natemu-smp-v1', 'name': 'r3-probe', 'ncpu': 1, 'system': True, 'params': {},
        'bodies': [P.body(start, P.sys_text(0, body))],
        'cpus': [dict(P.cpu(0, start), cpl=0)],
        'memory': P.sys_tables(0, 0, 1, {}) + K.regions_filler_memory(0) + [
            P.zero(d + 0x5000, 0x2000), dict(P.zero(d + P.SAVE, 8), capture=False),
            {'addr': f'0x{owner:x}', 'data': p3.hex(), 'capture': False},
        ],
    }
    sets = {'debug.translation.guards': True, 'debug.translation.pic': 'off', 'debug.translation.fast_miss': True, 'debug.store.region_bytes': K.REGION4_CAP, 'debug.translation.stop_at': 'tail'}
    cpus, problems = _run_driver(host, runtime, a.fexc, prog, a.out / 'r3-probe', extra=K.REGIONS4_CODE, sets={**sets, **K.REGIONS4_SETS}, launch=a.launch)
    summary = {}
    if cpus:
        c = cpus[0]
        k1 = c['stats']['k1']
        tails = k1['tail']
        summary = {'regions': k1['regions'], 'tails': tails}
        if k1['regions'][:2] != [4, 3]:
            problems.append(f"regions={k1['regions']}, want [4, 3, ...]")
        p3_stubs = [p for p in (k1.get('region_evidence') or {}).get('probing_stubs', []) if p['block_rip'] == owner]
        if not p3_stubs or any(
            p['stub_region'] != 3
            or p['probe_target_offset'] // K.REGION_BYTES != 3
            or not (K.PROBES <= p['probe_target_offset'] % K.REGION_BYTES < K.PROBES + K.PROBES_BYTES)
            for p in p3_stubs
        ):
            problems.append(f"P3 probing_stubs={p3_stubs}")
        for idx, label in ((PROBE, 'probe'), (SPLIT, 'split'), (STOPS, 'stops')):
            if tails[idx] < 1:
                problems.append(f'tail[{label}]={tails[idx]}, want >= 1')
        for idx, label in ((REFUSED, 'refused'), (STEPS, 'steps')):
            if tails[idx] != 0:
                problems.append(f'tail[{label}]={tails[idx]}, want 0')
        prs = k1.get('probe_return_sample', [0] * 7)
        elr, to, tail_va, tail_end, first_pc, stop_pc, sample_rip = prs
        # (U1: the probes and tails are the store's region 3 head, which runs at the store's code alias, 8 GiB above
        # the private row's.)
        code_va = K.CODE_VA + (8 << 30) if k1['store'][0] >= 1 else K.CODE_VA
        r3_probes = code_va + 3 * K.REGION_BYTES + K.PROBES
        r3_tail = r3_probes + K.PROBES_BYTES
        cont = p3_stubs[0]['continuation_offset'] if p3_stubs else 0
        if (
            not (r3_probes <= elr < r3_tail)
            or sample_rip != owner
            or tail_va != r3_tail
            or cont == 0
            or first_pc != tail_va + cont
            or not (first_pc <= stop_pc < tail_end)
        ):
            problems.append(f'probe_return_sample={[hex(x) for x in prs]} cont={cont:#x}, want r3 P3 probe/tail continuation & stop')
        rbp = smp.num(c['gpr'][P.REGS.index('rbp')])
        if rbp != n_iters:
            problems.append(f'rbp={rbp}, want {n_iters}')
        mm = _mem_map(c)
        got_bytes = mm.get(d + 0x5000, b'')[0xffc:0x1004]
        want_bytes = (K.RG_VALUE + n_iters).to_bytes(8, 'little')
        if got_bytes != want_bytes:
            problems.append(f'memory[d+0x5ffc]={got_bytes.hex()}, want {want_bytes.hex()}')
    print(f"r3-probe: {'FAIL ' + '; '.join(problems) if problems else 'ok'} {summary}", flush=True)
    return problems


def run_d6_shadow(a, host, runtime):
    """D6: shadowed non-REP PIC entry at two RIP aliases plus `first_test_fires` (`X87GUESS`) under shadow."""
    d = P.SYS_D(0)
    start = P.SYS_CODE(0)
    frame = d + 0x1000
    log_buf = d + 0x4000
    log_cnt = d + 0x3ff8
    n_rounds = 192
    # Protected non-REP PIC block (>50 native words so step_left=1..48 never reaches the caller block's entry).
    pic_insns = 'inc r8\nlea rax, [rel $$]\nadd r9, rax\n' + 'add r10, 1\n' * 20 + 'jmp r13'
    pic_bytes = P.asm(pic_insns)
    frame_img = bytearray(0x400)
    frame_img[0:2] = b'\x8e\xd6'                   # mov ss, si (always SYSTEM -> sets mov_ss=1)
    frame_img[2] = 0xfb                            # sti (inside mov_ss shadow -> always system(STI), sets sti_shadow=1)
    frame_img[3:3 + len(pic_bytes)] = pic_bytes
    frame_img[0x200:0x202] = b'\x8e\xd6'           # mov ss, si (2 bytes)
    frame_img[0x202:0x202 + len(pic_bytes)] = pic_bytes

    pic_body = (_install_idt(d, 0x45, '.h_irq')
                + '    cli\n'
                + '    mov ecx, 0x1b\n    rdmsr\n    or eax, 0xc00\n    wrmsr\n'
                + '    mov ecx, 0x80f\n    mov eax, 0x1ff\n    xor edx, edx\n    wrmsr\n'
                + f'    xor r8d, r8d\n    xor r9d, r9d\n    xor r10d, r10d\n    mov ecx, {n_rounds}\n.loop:\n'
                + '    mov rax, cr3\n    mov cr3, rax\n'
                + '    cli\n    mov si, ss\n' + _call_reg('s1', K.RV1)
                + '    cli\n    mov si, ss\n' + _call_reg('s2', K.RV3)
                + '    mov si, ss\n' + _call_reg('m1', K.RV1 + 0x200)
                + '    mov si, ss\n' + _call_reg('m2', K.RV3 + 0x200)
                + '    dec ecx\n    jnz .loop\n    cli\n    jmp .done\n'
                + f'.h_irq:\n    push rax\n    push rdx\n    push rcx\n'
                + f'    mov rcx, [{log_cnt:#x}]\n    cmp rcx, 250\n    jae .skip_log\n'
                + f'    mov rax, [rsp + 24]\n    mov [{log_buf:#x} + rcx * 8], rax\n'
                + f'    inc qword [{log_cnt:#x}]\n.skip_log:\n'
                + '    mov ecx, 0x80b\n    xor eax, eax\n    xor edx, edx\n    wrmsr\n'
                + '    pop rcx\n    pop rdx\n    pop rax\n    iretq\n.done:\n')
    pic_prog = {
        'format': 'natemu-smp-v1', 'name': 'd6-pic-shadow', 'ncpu': 1, 'system': True, 'params': {},
        'bodies': [P.body(start, P.sys_text(0, pic_body))],
        'cpus': [dict(P.cpu(0, start), cpl=0, svr=0x1ff)],
        'memory': P.sys_tables(0, 0, 1, {}) + _high_alias_tables(0, {K.RV1: frame, K.RV3: frame}) + [
            P.zero(d + 0x3000, 0x2000), dict(P.zero(d + P.SAVE, 8), capture=False),
            {'addr': f'0x{frame:x}', 'data': bytes(frame_img).hex(), 'capture': False},
        ],
    }
    failures = []
    want_r8 = 4 * n_rounds
    want_r9 = n_rounds * ((K.RV1 + 3) + (K.RV3 + 3) + (K.RV1 + 0x202) + (K.RV3 + 0x202))
    want_r10 = 4 * n_rounds * 20
    inc_len = len(P.asm('inc r8'))
    forbidden_entries = {K.RV1 + 3, K.RV3 + 3, K.RV1 + 0x202, K.RV3 + 0x202}

    for mode, stop_mode, idxs, extra in (
        ('and', None, (0,), ()),
        ('str', None, (1,), ()),
        ('body', None, (2,), ()),
        ('and', 'tail', (2,), ('--kick-vcpu', '0', '--kick-events', '0x45', '--kicks', '2000', '--kick-every-us', '1')),
    ):
        tag = f"pic-{mode}{'-tail-irq' if stop_mode else ''}"
        sets = {'debug.translation.pic_test': mode, **({'debug.translation.stop_at': stop_mode} if stop_mode else {})}
        cpus, problems = _run_driver(host, runtime, a.fexc, pic_prog, a.out / 'd6' / tag, extra=extra, sets=sets, launch=a.launch)
        if cpus:
            c = cpus[0]
            k1 = c['stats']['k1']
            g = {r: smp.num(c['gpr'][P.REGS.index(r)]) for r in ('r8', 'r9', 'r10')}
            if g['r8'] != want_r8 or g['r9'] != want_r9 or g['r10'] != want_r10:
                problems.append(f"gprs {g}, want r8={want_r8} r9={want_r9:#x} r10={want_r10}")
            if c['kicks']['stops_entry'] != 0:
                problems.append(f"stops_entry={c['kicks']['stops_entry']} kicks={c['kicks']} tail={k1['tail']} pic={k1['pic'][20:28]}, want 0 across shadowed PIC entries")
            for idx in idxs:
                if k1['pic'][ENTRY_STOPS + idx] < 1:
                    problems.append(f"pic[ENTRY_STOPS+{idx}]={k1['pic'][ENTRY_STOPS + idx]} (pic={k1['pic'][20:28]}, tail={k1['tail']}), want >= 1")
            if k1['tail'][STOPS] < 1 or k1['tail'][REFUSED] != 0:
                problems.append(f"tail stops={k1['tail'][STOPS]} refused={k1['tail'][REFUSED]} (tail={k1['tail']})")
            if extra:
                mm = _mem_map(c)
                buf = mm[d + 0x3000]
                cnt = int.from_bytes(buf[0xff8:0x1000], 'little')
                rips = [int.from_bytes(buf[0x1000 + 8 * k:0x1000 + 8 * (k + 1)], 'little') for k in range(min(cnt, 250))]
                bad_rips = [hex(r) for r in rips if r in forbidden_entries]
                if bad_rips:
                    problems.append(f"interrupt delivered at shadowed PIC entry RIPs {bad_rips[:4]}")
                rv1_ok = any(K.RV1 + 3 + inc_len <= r < K.RV1 + 0x200 or K.RV1 + 0x202 + inc_len <= r < K.RV1 + 0x400 for r in rips)
                rv3_ok = any(K.RV3 + 3 + inc_len <= r < K.RV3 + 0x200 or K.RV3 + 0x202 + inc_len <= r < K.RV3 + 0x400 for r in rips)
                if cnt < 1 or not (rv1_ok and rv3_ok):
                    problems.append(f"want IRQ delivery at both alias successor ranges, got cnt={cnt} rv1={rv1_ok} rv3={rv3_ok} sample={[hex(r) for r in rips[:8]]}")
        print(f"d6/{tag}: {'FAIL ' + '; '.join(problems) if problems else 'ok'}", flush=True)
        failures += [f'{tag}: {p}' for p in problems]

    # Sub-case 2: `first_test_fires` (32-bit `X87GUESS`) under MOV SS / STI shadow.
    x87_target, x87_t2 = compat.U + 0x200, compat.U + 0x300
    x87_log = d + 0x5000
    x87_cnt, x87_buf = x87_log + 0xff8, x87_log + 0x1000
    x87_user = (f'    fninit\n    fld1\n    fld1\n    mov ebp, .w1\n    jmp .t1\n.w1:\n'
                f'    fninit\n    fld1\n    fld1\n    mov ebp, .w2\n    jmp .t2\n.w2:\n'
                f'    mov ecx, {n_rounds}\n    xor edi, edi\n.xloop:\n'
                f'    fninit\n    fld1\n    fld1\n    fld1\n    cli\n    mov ebp, .x1\n    jmp .sti_t1\n.x1:\n'
                f'    fninit\n    fld1\n    fld1\n    fld1\n    mov si, ss\n    mov ebp, .x2\n    jmp .movss_t2\n.x2:\n'
                f'    dec ecx\n    jnz .xloop\n    cli\n    int 0x80\n'
                f'    times 0x1ff - ($ - $$) nop\n.sti_t1:\n    sti\n.t1:\n    fadd st0, st1\n    fstp st0\n    inc edi\n    jmp ebp\n'
                f'    times 0x2fe - ($ - $$) nop\n.movss_t2:\n    mov ss, si\n.t2:\n    fadd st0, st1\n    fstp st0\n    inc edi\n    jmp ebp\n')
    x87_body = (compat.gate(0x45, '.v69')
                + '    cli\n    mov ecx, 0x1b\n    rdmsr\n    or eax, 0xc00\n    wrmsr\n'
                + '    mov ecx, 0x80f\n    mov eax, 0x1ff\n    xor edx, edx\n    wrmsr\n'
                + compat.ENTER(flags=0x3002)
                + compat.handlers()
                + '    jmp .x87_end\n.v69:\n    push rax\n    push rcx\n    push rdx\n'
                + f'    mov rcx, [{x87_cnt:#x}]\n    cmp rcx, 250\n    jae .v69_skip\n'
                + f'    mov rax, [rsp + 24]\n    mov [{x87_buf:#x} + rcx * 8], rax\n'
                + f'    inc qword [{x87_cnt:#x}]\n.v69_skip:\n'
                + '    mov ecx, 0x80b\n    xor eax, eax\n    xor edx, edx\n    wrmsr\n'
                + '    pop rdx\n    pop rcx\n    pop rax\n    iretq\n.x87_end:\n')
    x87_prog = compat.program('d6-first-test-fires', x87_body, x87_user,
                              [P.zero(x87_log, 0x2000), dict(P.zero(d + P.SAVE, 8), capture=False)], log=0x1000)
    extra_irq = ('--kick-vcpu', '0', '--kick-events', '0x45', '--kicks', '2000', '--kick-every-us', '1')
    cpus, problems = _run_driver(host, runtime, a.fexc, x87_prog, a.out / 'd6' / 'first-test-fires',
                                 extra=extra_irq, sets={'debug.translation.pic': 'off'}, launch=a.launch)
    if cpus:
        c = cpus[0]
        rdi = smp.num(c['gpr'][P.REGS.index('rdi')])
        if rdi != 2 * n_rounds:
            problems.append(f'rdi={rdi}, want {2 * n_rounds}')
        if c['stats']['invalidations'] != 0:
            problems.append(f"invalidations={c['stats']['invalidations']}, want 0 (first_test_fires should step instead of x87_guess_miss)")
        mm = _mem_map(c)
        buf = mm[x87_log]
        cnt = int.from_bytes(buf[0xff8:0x1000], 'little')
        rips = [int.from_bytes(buf[0x1000 + 8 * k:0x1000 + 8 * (k + 1)], 'little') for k in range(min(cnt, 250))]
        bad_rips = [hex(r) for r in rips if r in (x87_target, x87_t2)]
        if bad_rips:
            problems.append(f"interrupt delivered at shadowed x87 entry RIPs {bad_rips[:4]}")
        fadd_len = len(P.asm('fadd st0, st1'))
        succ_ok = any(x87_target + fadd_len <= r < x87_target + 0x20 or x87_t2 + fadd_len <= r < x87_t2 + 0x20 for r in rips)
        if cnt < 1 or not succ_ok:
            problems.append(f"want IRQ delivery at x87 successor RIP, got cnt={cnt} sample={[hex(r) for r in rips[:8]]}")
    print(f"d6/first-test-fires: {'FAIL ' + '; '.join(problems) if problems else 'ok'}", flush=True)
    failures += [f'first-test-fires: {p}' for p in problems]

    # Sub-case 3: refused tail (`step_stop`) must publish `post_pending` so inline `STI; NOP; CLI` sees an IRQ held mid-block.
    # Enter `.sl` with `IF = 1` (`enter()` clears `EVENT_PENDING`), then in one straight-line block run `cli`, signal CPU 1
    # to fire a 0x45 SGI during 24 straight-line `lock add`s (`IF = 0`), entering `step_stop` under `fp-step` before `sti; nop; .after_nop: cli`.
    s0, s1 = P.SYS_CODE(0), P.SYS_CODE(1)
    d0, d1 = P.SYS_D(0), P.SYS_D(1)
    req_f, dummy_f, done_f = d + 0x5800, d + 0x5808, d + 0x5810
    n_sti = 12   # (copies: what one page of code holds)
    sti_c0 = (_install_idt(d0, 0x45, '.h_sti')
              + '    lea r8, [rel .an0]\n    lea r9, [rel .an1]\n'
              + '    cli\n    mov ecx, 0x1b\n    rdmsr\n    or eax, 0xc00\n    wrmsr\n'
              + '    mov ecx, 0x80f\n    mov eax, 0x1ff\n    xor edx, edx\n    wrmsr\n'
              # (Each round's `.sl` must be entered from the resident, where `fp-step` makes the stop pending. One
              # `.sl` in a loop was, only while its `jmp .sl` stayed unlinked, which before U6 it did because CPU 1,
              # spinning in linked code, held every link of CPU 0 back. So the rounds are copies, each run once: a
              # block nobody has run is compiled and entered by the resident whatever is linked.)
              + ''.join('    sti\n    nop\n' + f'    jmp .sl{k}\n.sl{k}:\n    cli\n'
                        # (CPU 1 has taken the request, and is about to send, before the stepped stretch starts:
                        # the wait loop ends the block, and the stretch is a new block the resident enters.)
                        + f'    mov qword [{req_f:#x}], 1\n.w{k}:\n    cmp qword [{req_f:#x}], 0\n    jne .w{k}\n'
                        + (f'    lock add qword [{dummy_f:#x}], 1\n' * 24)
                        + f'    sti\n    nop\n.an{k}:\n    cli\n' for k in range(n_sti))
              + f'    mov qword [{done_f:#x}], 1\n    jmp .sd\n'
              + '.h_sti:\n    push rax\n    push rcx\n    push rdx\n'
              + f'    mov rcx, [{log_cnt:#x}]\n    cmp rcx, 250\n    jae .sskip\n'
              + f'    mov rax, [rsp + 24]\n    mov [{log_buf:#x} + rcx * 8], rax\n'
              + f'    inc qword [{log_cnt:#x}]\n.sskip:\n'
              + '    mov ecx, 0x80b\n    xor eax, eax\n    xor edx, edx\n    wrmsr\n'
              + '    pop rdx\n    pop rcx\n    pop rax\n    iretq\n.sd:\n')
    sti_c1 = ('    mov ecx, 0x1b\n    rdmsr\n    or eax, 0xc00\n    wrmsr\n'
              '    mov ecx, 0x80f\n    mov eax, 0x1ff\n    xor edx, edx\n    wrmsr\n'
              f'.s1loop:\n    cmp qword [{done_f:#x}], 0\n    jne .s1done\n'
              f'    cmp qword [{req_f:#x}], 0\n    je .s1loop\n'
              f'    mov qword [{req_f:#x}], 0\n'
              '    mov ecx, 0x830\n    mov eax, 0x45\n    xor edx, edx\n    wrmsr\n'
              '    jmp .s1loop\n.s1done:\n')
    sti_prog = {
        'format': 'natemu-smp-v1', 'name': 'd6-step-sti-pending', 'ncpu': 2, 'system': True, 'params': {},
        'bodies': [P.body(s0, P.sys_text(0, sti_c0)), P.body(s1, P.sys_text(1, sti_c1))],
        'cpus': [dict(P.cpu(0, s0), cpl=0, svr=0x1ff), dict(P.cpu(1, s1), cpl=0, **{'if': 0})],
        'memory': P.sys_tables(0, 0, 2, {}) + P.sys_tables(1, 0, 2, {}) + [
            P.zero(d0 + 0x3000, 0x2000), P.zero(req_f, 0x100),
            dict(P.zero(d0 + P.SAVE, 8), capture=False), dict(P.zero(d1 + P.SAVE, 8), capture=False),
        ],
    }
    cpus, problems = _run_driver(host, runtime, a.fexc, sti_prog, a.out / 'd6' / 'step-sti-pending',
                                 sets={'debug.translation.pic': 'off', 'debug.translation.stop_at': 'fp-step'}, launch=a.launch)
    if cpus:
        c = cpus[0]
        if c['stats']['k1']['tail'][STEPS] < 1:
            problems.append(f"tail[STEPS]={c['stats']['k1']['tail'][STEPS]}, want >= 1")
        after_nop_rip = smp.num(c['gpr'][P.REGS.index('r8')])
        # (The same place in every copy: `.an0` + k copies' length.)
        copy = smp.num(c['gpr'][P.REGS.index('r9')]) - after_nop_rip
        after_nops = {after_nop_rip + k * copy for k in range(n_sti)}
        buf = _mem_map(c)[d + 0x3000]
        cnt = int.from_bytes(buf[0xff8:0x1000], 'little')
        rips = [int.from_bytes(buf[0x1000 + 8 * k:0x1000 + 8 * (k + 1)], 'little') for k in range(min(cnt, 250))]
        if not after_nops & set(rips):
            problems.append(f'want pending IRQ delivered at an .after_nop ({after_nop_rip:#x} + k * {copy:#x}), got {[hex(r) for r in rips[:8]]}')
    print(f"d6/step-sti-pending: {'FAIL ' + '; '.join(problems) if problems else 'ok'}", flush=True)
    failures += [f'step-sti-pending: {p}' for p in problems]

    # Sub-case 4: doorbell in a 32-bit `X87GUESS` block builds a relocated tail, then `X87GUESS` traps inside the tail
    # (`x87_guess_miss` must retire `tail_origin` rather than calling `discard_id` on `TAIL_RECORD`).
    # `debug.translation.stop_at = "tail-x87"` steps into the relocated tail without `% 8 == 0` random invalidations so `x87_guess_miss`
    # accounts for `invalidations == 1` deterministically with `tails[DEAD] == 0`.
    xg_rounds = 2
    xg_blk = compat.U
    xg_warmed = xg_blk + 0x100
    xg_user = (
        '    add eax, 1\n' * 18
        + '    fadd st0, st1\n    fstp st0\n    inc edi\n    jmp ebp\n'
        + '    times 0x100 - ($ - $$) nop\n.xg_warmed:\n'
        + '    mov ecx, ' + str(xg_rounds) + '\n'
        + '    xor edi, edi\n.xg_loop:\n'
        + '    jmp .xg_warmed2\n'
        + '    times 0x140 - ($ - $$) nop\n.xg_warmed2:\n'
        + '    fninit\n    fld1\n    fld1\n    fld1\n    mov ebp, .xg_next\n'
        + f'    jmp {xg_blk:#x}\n.xg_next:\n'
        + '    add eax, 1\n' * 16
        + '    dec ecx\n    jnz .xg_loop\n'
        + '    cli\n    int 0x80\n'
    )
    xg_v128 = P.SYS_CODE(0) + 2
    xg_gate = (
        (xg_v128 & 0xffff).to_bytes(2, 'little')
        + (0x08).to_bytes(2, 'little')
        + (0xee00).to_bytes(2, 'little')
        + ((xg_v128 >> 16) & 0xffff).to_bytes(2, 'little')
        + ((xg_v128 >> 32) & 0xffffffff).to_bytes(4, 'little')
        + (0).to_bytes(4, 'little')
    )
    xg_idtr = (0x80 * 16 + 15).to_bytes(2, 'little') + compat.IDT.to_bytes(8, 'little')
    xg_body = (
        'bits 64\n    jmp short .xg_start\n    jmp short .v128\n.xg_start:\n'
        f'    mov rax, {P.SYS_T(0, 0):#x}\n    mov cr3, rax\n'
        + '    mov rax, cr4\n    bts rax, 9\n    mov cr4, rax\n'
        f'    lgdt [{compat.F["p"]:#x}]\n    mov eax, 0x70\n    ltr ax\n    lidt [{compat.IDTR:#x}]\n'
        + '    fninit\n    fld1\n    fld1\n'
        + compat.ENTER(f'    mov ebp, {xg_warmed:#x}\n', flags=0x3002)
        + '.v128:\n    add rsp, 40\n'
    )
    xg_mem = compat.S.memory(0, 1, gdt=compat.gdt()) + [
        {'addr': f'0x{compat.U:x}', 'data': compat.user32(xg_user).hex()},
        dict(P.zero(compat.IDT, 0x810), capture=False),
        {'addr': f'0x{compat.IDT + 16 * 0x80:x}', 'data': xg_gate.hex(), 'capture': False},
        {'addr': f'0x{compat.IDTR:x}', 'data': xg_idtr.hex(), 'capture': False},
    ]
    xg_prog = {
        'format': 'natemu-smp-v1', 'name': 'd6-tail-x87-guess', 'ncpu': 1, 'system': True, 'cpu': compat.CPU,
        'bodies': [P.body(P.SYS_CODE(0), xg_body)],
        'cpus': [dict(P.cpu(0, P.SYS_CODE(0)), cpl=0)],
        'memory': xg_mem, 'params': {},
    }
    cpus, problems = _run_driver(host, runtime, a.fexc, xg_prog, a.out / 'd6' / 'tail-x87-guess',
                                 sets={'debug.translation.pic': 'off', 'debug.translation.stop_at': 'tail-x87'}, launch=a.launch)
    if cpus:
        c = cpus[0]
        rdi = smp.num(c['gpr'][P.REGS.index('rdi')])
        tails = c['stats']['k1']['tail']
        if rdi != xg_rounds:
            problems.append(f'rdi={rdi}, want {xg_rounds}')
        if tails[X87_GUESS] != 1:
            problems.append(f'tail[X87_GUESS]={tails[X87_GUESS]}, want 1')
        if c['stats']['invalidations'] != 1:
            problems.append(f"invalidations={c['stats']['invalidations']}, want 1 (x87_guess_miss in relocated tail)")
        if tails[DEAD] != 0:
            problems.append(f'tail[DEAD]={tails[DEAD]}, want 0')
        if tails[BUILT] < 1 or tails[REFUSED] != 0:
            problems.append(f'tail built={tails[BUILT]} refused={tails[REFUSED]}, want >= 1 and 0')
    print(f"d6/tail-x87-guess: {'FAIL ' + '; '.join(problems) if problems else 'ok'}", flush=True)
    failures += [f'tail-x87-guess: {p}' for p in problems]
    return failures


def run_d5_guard(a, host, runtime):
    """D5: cross-page guarded link stop clearing stale RF, plus second IRQ in DISPATCH after STEP / wanted stop."""
    failures = []
    # Sub-case 1: 2 vCPUs; CPL-3 IRET (IF=1, IOPL=3, RF=1) -> P (page 1, cross-page link) -> owner (page 2, non-global GUARDED).
    # Warm P -> owner before CPU 1 sends 0x45 SGIs; `.h_rf` verifies `RF == 0` on stops delivered at `owner`.
    d0, d1 = P.SYS_D(0), P.SYS_D(1)
    s0, s1 = P.SYS_CODE(0), P.SYS_CODE(1)
    p_addr, owner = d0 + 0x5100, d0 + 0x6000
    sw_enter, sw_exit = d0 + K.STUB['enter'], d0 + K.STUB['exit']
    u_entry = d0 + K.STUB['user']
    sync_page = d0 + 0x7800
    done_flag, ready_flag = sync_page, sync_page + 8
    owner_hits, bad_rf, c0_go = sync_page + 16, sync_page + 24, sync_page + 32
    n_iters, max_iters, want_hits = 256, 65536, 4
    c0_guard = ('    cli\n' + _install_idt(d0, 0x45, '.h_rf')
                + '    mov ecx, 0x1b\n    rdmsr\n    or eax, 0xc00\n    wrmsr\n'
                + '    mov ecx, 0x80f\n    mov eax, 0x1ff\n    xor edx, edx\n    wrmsr\n'
                + '    pushfq\n    or qword [rsp], 0x3000\n    and qword [rsp], ~0x200\n    popfq\n'
                + f'    lea r12, [rel .back_cpl0]\n    mov rax, {sw_enter:#x}\n    jmp rax\n.back_cpl0:\n'
                + f'    mov qword [{done_flag:#x}], 1\n    jmp .gdone\n'
                + '.h_rf:\n    push rax\n    mov rax, [rsp + 8]\n'
                + f'    cmp rax, {owner:#x}\n    jne .hr_skip\n'
                + f'    inc qword [{owner_hits:#x}]\n'
                + '    test qword [rsp + 24], 0x10000\n    jz .hr_skip\n'
                + f'    inc qword [{bad_rf:#x}]\n.hr_skip:\n'
                + '    push rcx\n    push rdx\n    mov ecx, 0x80b\n    xor eax, eax\n    xor edx, edx\n    wrmsr\n'
                + '    pop rdx\n    pop rcx\n    pop rax\n    iretq\n.gdone:\n')
    u_body = (f'{_call_reg("warm", owner)}'
              + '    mov ecx, 16\n.wpl:\n' + _call_reg('wp', p_addr) + '    dec ecx\n    jnz .wpl\n'
              + f'    mov qword [{c0_go:#x}], 1\n'
              + f'.wg:\n    cmp qword [{ready_flag:#x}], 0\n    je .wg\n'
              + '    xor r8d, r8d\n    xor r9d, r9d\n    xor r10d, r10d\n'
              + '.gloop:\n'
              + '    lea r13, [rel .gret]\n'
              + '    mov rbx, rsp\n    xor eax, eax\n    mov ax, ss\n    push rax\n    push rbx\n'
              + '    pushfq\n    or qword [rsp], 0x13200\n'
              + '    xor eax, eax\n    mov ax, cs\n    push rax\n'
              + f'    mov rax, {p_addr:#x}\n    push rax\n    iretq\n.gret:\n'
              + '    cli\n    inc r10\n'
              + f'    cmp r10, {max_iters}\n    jae .gdone_u\n'
              + f'    cmp r10, {n_iters}\n    jb .gloop\n'
              + f'    cmp qword [{owner_hits:#x}], {want_hits}\n    jb .gloop\n'
              + '.gdone_u:\n'
              + f'    mov rax, {sw_exit:#x}\n    jmp rax\n')
    c1_sgi = ('    mov ecx, 0x1b\n    rdmsr\n    or eax, 0xc00\n    wrmsr\n'
              '    mov ecx, 0x80f\n    mov eax, 0x1ff\n    xor edx, edx\n    wrmsr\n'
              f'.wc0:\n    cmp qword [{c0_go:#x}], 0\n    je .wc0\n'
              f'    mov qword [{ready_flag:#x}], 1\n'
              f'.ploop:\n    cmp qword [{done_flag:#x}], 0\n    jne .pdone\n'
              '    mov ecx, 0x830\n    mov eax, 0x45\n    xor edx, edx\n    wrmsr\n'
              '    mov esi, 200\n.dly:\n    dec esi\n    jnz .dly\n    jmp .ploop\n.pdone:\n')
    sw_enter_bytes = P.asm(f'org {sw_enter:#x}\nnop\nmov rax, {u_entry:#x}\njmp rax')
    sw_exit_bytes = P.asm('nop\njmp r12')
    p_bytes = P.asm(f'org {p_addr:#x}\ninc r9\njmp {owner:#x}')
    owner_bytes = P.asm('inc r8\njmp r13')
    guard_prog = {
        'format': 'natemu-smp-v1', 'name': 'd5-guard-rf', 'ncpu': 2, 'system': True, 'params': {},
        'bodies': [P.body(s0, P.sys_text(0, c0_guard)), P.body(s1, P.sys_text(1, c1_sgi))],
        'cpus': [dict(P.cpu(0, s0), cpl=0, switches=[(sw_enter, 3), (sw_exit, 0)], **{'if': 0}),
                 dict(P.cpu(1, s1), cpl=0, **{'if': 0})],
        'memory': P.sys_tables(0, 0, 2, {}) + P.sys_tables(1, 0, 2, {}) + [
            P.zero(d0 + 0x3000, 0x1000), P.zero(sync_page, 0x800),
            dict(P.zero(d0 + P.SAVE, 8), capture=False), dict(P.zero(d1 + P.SAVE, 8), capture=False),
            {'addr': f'0x{sw_enter:x}', 'data': sw_enter_bytes.hex(), 'capture': False},
            {'addr': f'0x{sw_exit:x}', 'data': sw_exit_bytes.hex(), 'capture': False},
            {'addr': f'0x{u_entry:x}', 'data': P.asm(f'org {u_entry:#x}\n' + u_body).hex(), 'capture': False},
            {'addr': f'0x{p_addr:x}', 'data': p_bytes.hex(), 'capture': False},
            {'addr': f'0x{owner:x}', 'data': owner_bytes.hex(), 'capture': False},
        ],
    }
    sets = {'debug.translation.guards': True, 'debug.translation.pic': 'off', 'debug.translation.fast_miss': False, 'debug.pcid.low_cr3': 'off', 'debug.translation.stop_at': 'tail'}
    cpus, problems = _run_driver(host, runtime, a.fexc, guard_prog, a.out / 'd5' / 'guard-rf', sets=sets, shape=False, launch=a.launch)
    if cpus:
        c = cpus[0]
        k1 = c['stats']['k1']
        fk = k1.get('fkeys', {})
        r8, r9, r10 = (smp.num(c['gpr'][P.REGS.index(reg)]) for reg in ('r8', 'r9', 'r10'))
        if not (r8 == r10 and r9 == r10 and n_iters <= r10 <= max_iters):
            problems.append(f'r8={r8} r9={r9} r10={r10}, want equal in [{n_iters}, {max_iters}]')
        if k1.get('store', [0])[0] < 1:
            problems.append(f"store={k1.get('store')}, want at least one store region")
        if fk.get('links_guarded', 0) != 0:
            problems.append(f'fkeys={fk}, want links_guarded == 0')
        if c['kicks']['stops_entry'] < 1:
            problems.append(f"stops_entry={c['kicks']['stops_entry']}, want >= 1 (in_guard doorbell)")
        sp = _mem_map(c)[sync_page]
        oh = int.from_bytes(sp[16:24], 'little')
        brf = int.from_bytes(sp[24:32], 'little')
        if oh < want_hits or brf != 0:
            problems.append(f'owner_hits={oh} bad_rf={brf}, want >= {want_hits} and 0 (completed() clears RF)')
    a.hooks_host = getattr(a, 'hooks_host', None)
    a.hooks_runtime = getattr(a, 'hooks_runtime', None)
    h_host, h_rt = K.hooks_build(a)
    stub_u_body = (f'{_call_reg("warm", owner)}'
                   + '    mov ecx, 16\n.wpl:\n' + _call_reg('wp', p_addr) + '    dec ecx\n    jnz .wpl\n'
                   + '    xor r8d, r8d\n    xor r9d, r9d\n'
                   + '    lea r13, [rel .gret]\n'
                   + '    mov rbx, rsp\n    xor eax, eax\n    mov ax, ss\n    push rax\n    push rbx\n'
                   + '    pushfq\n    or qword [rsp], 0x13200\n'
                   + '    xor eax, eax\n    mov ax, cs\n    push rax\n'
                   + f'    mov rax, {p_addr:#x}\n    push rax\n    iretq\n.gret:\n'
                   + f'    mov rax, {sw_exit:#x}\n    jmp rax\n')
    stub_prog = {
        'format': 'natemu-smp-v1', 'name': 'd5-guard-rf-stub', 'ncpu': 1, 'system': True, 'params': {},
        'bodies': [P.body(s0, P.sys_text(0, '    cli\n' + '    pushfq\n    or qword [rsp], 0x3000\n    and qword [rsp], ~0x200\n    popfq\n'
                                        + f'    lea r12, [rel .back_cpl0]\n    mov rax, {sw_enter:#x}\n    jmp rax\n.back_cpl0:\n'))],
        'cpus': [dict(P.cpu(0, s0), cpl=0, switches=[(sw_enter, 3), (sw_exit, 0)], **{'if': 0})],
        'memory': P.sys_tables(0, 0, 1, {}) + [
            P.zero(d0 + 0x3000, 0x1000), P.zero(sync_page, 0x800),
            dict(P.zero(d0 + P.SAVE, 8), capture=False),
            {'addr': f'0x{sw_enter:x}', 'data': sw_enter_bytes.hex(), 'capture': False},
            {'addr': f'0x{sw_exit:x}', 'data': sw_exit_bytes.hex(), 'capture': False},
            {'addr': f'0x{u_entry:x}', 'data': P.asm(f'org {u_entry:#x}\n' + stub_u_body).hex(), 'capture': False},
            {'addr': f'0x{p_addr:x}', 'data': p_bytes.hex(), 'capture': False},
            {'addr': f'0x{owner:x}', 'data': owner_bytes.hex(), 'capture': False},
        ],
    }
    # Fixed 16-iter `.wpl` warmup must pre-link `p_addr -> owner_guard` synchronously before `iretq`; async Tier-0 promotion
    # on iter 16 leaves `tier1(p_addr)` unlinked so `linker()` enters `owner` via `block_entry`, bypassing its armed guard stub.
    stub_env = {'debug.translation.tier0_k': 0, 'debug.translation.guards': True, 'debug.translation.pic': 'off', 'debug.translation.fast_miss': False, 'debug.pcid.low_cr3': 'off', 'debug.translation.guard_stop': f'{owner:x},{p_addr:x},4,0'}
    rc, out, err = s3.driver(h_host, h_rt, a.fexc, s3.smp_description(stub_prog), a.out / 'd5' / 'guard-rf-stub',
                             timeout=300, sets=launch_sets(stub_env), shape=False, launch=a.launch)
    if rc != 0 or not out:
        problems.append(f'guard-rf-stub exit {rc}: {err}')
    else:
        got = out['cpus'][0]
        intid, wanted, elr = map(smp.num, got['native'])
        gk1 = got['stats']['k1']
        gfk = gk1.get('fkeys', {})
        if got['stop'] != 'resident' or not got['reason'].startswith('guard_test '):
            problems.append(f"guard-rf-stub {got['stop']} {got['reason']} native={got['native']}")
        else:
            if intid != 1 or wanted == 0 or elr != wanted or got['kicks']['stops_entry'] < 1:
                problems.append(f"guard-rf-stub SGI mismatch: native={got['native']} kicks={got['kicks']}")
            if smp.num(got['rip']) != owner or (smp.num(got['rflags']) & 0x10000) != 0:
                problems.append(f"guard-rf-stub rip={got['rip']} rflags={got['rflags']}, want owner {owner:#x} and RF==0")
            # The SGI at the guard's breakpoint (elr == wanted, above) shows the checked exit reached the intended guard.
            if gk1.get('store', [0])[0] < 1 or gfk.get('links_guarded', 0) != 0:
                problems.append(f'guard-rf-stub store={gk1.get("store")} fkeys={gfk}')
            if gk1.get('guard_stop_break', [0, 0, 0]) != [0, 0, 0]:
                problems.append(f"guard-rf-stub guard_stop_break={gk1.get('guard_stop_break')}")
    print(f"d5/guard-rf: {'FAIL ' + '; '.join(problems) if problems else 'ok'}", flush=True)
    failures += [f'guard-rf: {p}' for p in problems]

    # Sub-case 2: 2 vCPUs; CPU 0 runs a TF=1 STEP loop, a DISPATCH indirect-jump loop of short blocks, then one of long
    # blocks, with IF = 0; CPU 1 sends it SGI IPIs. A vector already pending in the IRR merges into it, with no doorbell
    # (U7: CPU 1's back-to-back IPIs of one vector stopped CPU 0 at every step block entry, faster than it stepped one, a
    # livelock), so every IPI has a vector not sent before: while CPU 0 steps, bursts of 4 back to back (0x20-0x5f); in
    # the short-block loop one IPI_GAP rounds after another (0x60-0x9f), each landing where CPU 0 runs, mostly the
    # dispatcher; in the long-block loop pairs back to back (0xa0-0xff): the first mostly lands inside a block (a stop
    # wanted, served at its tail's exit) and the second, one SGI send later, while CPU 0 serves it, and is taken at the
    # `eret` into the tail (the merges). CPU 0 publishes its phase at `phase` and runs each loop on until CPU 1 has sent
    # `want[phase]` groups there (`sent[phase]`; bounded).
    sync_page = d0 + 0x5000
    done_flag = sync_page
    ready_flag = sync_page + 8
    phase = sync_page + 16
    sent = {k: sync_page + 16 + 8 * k for k in (1, 2, 3)}
    group = {1: (0x20, 0x60, 4), 2: (0x60, 0xa0, 1), 3: (0xa0, 0x100, 2)}  # (first vector, end, IPIs a group)
    want, IPI_GAP = {1: 8, 2: 64, 3: 48}, 20000
    more = lambda k, reg, label, rounds: (f'    cmp qword [{sent[k]:#x}], {want[k]}\n    jae {label}\n    inc {reg}\n'
                                          f'    cmp {reg}, {rounds}\n    jae {label}\n')
    dloop = lambda n, body, rounds, reg: (
        f'    mov qword [{phase:#x}], {n}\n'
        f'    lea rax, [rel .a{n}]\n    lea rbx, [rel .b{n}]\n    mov ecx, 20000\n.l{n}:\n    xchg rax, rbx\n    jmp rax\n'
        f'.a{n}:\n{body}    dec ecx\n    jnz .l{n}\n    jmp .c{n}\n.b{n}:\n{body}    dec ecx\n    jnz .l{n}\n'
        f'.c{n}:\n' + more(n, reg, f'.e{n}', rounds) + f'    mov ecx, 1000\n    jmp .l{n}\n.e{n}:\n')
    c0_body = ('    cli\n' + _install_idt(d0, 1, '.h_db')
               + '    mov ecx, 0x1b\n    rdmsr\n    or eax, 0xc00\n    wrmsr\n'
               + '    mov ecx, 0x80f\n    mov eax, 0x1ff\n    xor edx, edx\n    wrmsr\n'
               + f'.wready:\n    cmp qword [{ready_flag:#x}], 0\n    je .wready\n'
               + f'    mov qword [{phase:#x}], 1\n    xor r9d, r9d\n    xor r10d, r10d\n    xor r12d, r12d\n'
               + '    pushfq\n    or qword [rsp], 0x100\n    popfq\n'
               + '    lea rbx, [rel .t]\n    mov ecx, 400\n.sloop:\n    jmp rbx\n.t:\n    dec ecx\n    jnz .sloop\n'
               + more(1, 'r9', '.sdone', 200) + '    mov ecx, 100\n    jmp .sloop\n.sdone:\n'
               + '    pushfq\n    and qword [rsp], ~0x100\n    popfq\n'
               + dloop(2, '    inc r8\n', 40000, 'r10') + dloop(3, '    inc r8\n' * 16, 40000, 'r12')
               + f'    mov qword [{done_flag:#x}], 1\n    jmp .fin\n.h_db:\n    iretq\n.fin:\n')
    c1_body = ('    mov ecx, 0x1b\n    rdmsr\n    or eax, 0xc00\n    wrmsr\n'
               '    mov ecx, 0x80f\n    mov eax, 0x1ff\n    xor edx, edx\n    wrmsr\n'
               f'    mov qword [{ready_flag:#x}], 1\n'
               '    mov edi, 0x20\n    mov r11d, 0x60\n    mov r13d, 0xa0\n'
               f'.ploop:\n    cmp qword [{done_flag:#x}], 0\n    jne .pdone\n'
               f'    mov rax, [{phase:#x}]\n    cmp rax, 1\n    je .p1\n    cmp rax, 2\n    je .p2\n    cmp rax, 3\n    je .p3\n'
               '    jmp .ploop\n')
    for k, reg in ((1, 'edi'), (2, 'r11d'), (3, 'r13d')):
        _, end, n = group[k]
        c1_body += (f'.p{k}:\n    cmp {reg}, {end:#x}\n    jae .ploop\n'
                    + f'    mov ecx, 0x830\n    mov eax, {reg}\n    xor edx, edx\n    wrmsr\n    inc {reg}\n' * n
                    + f'    lock inc qword [{sent[k]:#x}]\n    jmp .gap\n')
    c1_body += f'.gap:\n    mov esi, {IPI_GAP}\n.gl:\n    dec esi\n    jnz .gl\n    jmp .ploop\n.pdone:\n'
    merge_prog = {
        'format': 'natemu-smp-v1', 'name': 'd5-step-dispatch-merge', 'ncpu': 2, 'system': True, 'params': {},
        'bodies': [P.body(s0, P.sys_text(0, c0_body)), P.body(s1, P.sys_text(1, c1_body))],
        'cpus': [dict(P.cpu(0, s0), cpl=0, **{'if': 0}), dict(P.cpu(1, s1), cpl=0, **{'if': 0})],
        'memory': P.sys_tables(0, 0, 2, {}) + P.sys_tables(1, 0, 2, {}) + [
            P.zero(d0 + 0x3000, 0x1000), P.zero(sync_page, 0x1000),
            dict(P.zero(d0 + P.SAVE, 8), capture=False), dict(P.zero(d1 + P.SAVE, 8), capture=False),
        ],
    }
    # A merge needs CPU 1's second IPI to come while CPU 0 still serves the first (3 to 4 us): a race the program sets up
    # some hundred times a run, at normal load won 36 to 40 times. At load 14-16 (U7, M2 Max: a send 4.4 us against 1.5,
    # its thread on a slow core or off one) a run won none of them. The race is run again, up to MERGE_RUNS runs, until a
    # run takes all three kinds; every run must end exactly and account for every IRQ (`stops + merged == irqs`).
    MERGE_RUNS = 4
    for attempt in range(MERGE_RUNS):
        cpus, problems = _run_driver(host, runtime, a.fexc, merge_prog, a.out / 'd5' / f'step-dispatch-merge-{attempt}',
                                     extra=('--kick-vcpu', '0', '--kicks', '100', '--kick-every-us', '0'),
                                     sets={'debug.translation.pic': 'off'}, launch=a.launch)
        if not cpus:
            break
        k0 = cpus[0]['kicks']
        sp = _mem_map(cpus[0]).get(sync_page, bytes(64))
        sent_n = [int.from_bytes(sp[16 + 8 * k:24 + 8 * k], 'little') for k in (1, 2, 3)]
        past = [smp.num(cpus[0]['gpr'][P.REGS.index(r)]) for r in ('r9', 'r10', 'r12')]
        if k0['stops'] + k0['merged'] != k0['irqs']:
            problems.append(f"stops {k0['stops']} + merged {k0['merged']} != irqs {k0['irqs']}")
        if problems:
            break
        if k0['irqs_step'] >= 1 and k0['merged'] >= 1 and k0['stops_dispatch'] >= 1:
            break
        got = {x: k0[x] for x in ('irqs_step', 'merged', 'stops_dispatch', 'stops', 'irqs', 'irq_sgis')}
        miss = (f"want irqs_step/merged/stops_dispatch >= 1, got {got} (groups sent {sent_n}, rounds past each loop's "
                f"first {past}; kicks {[x['kicks'] for x in cpus]})")
        print(f'd5/step-dispatch-merge: run {attempt + 1} of {MERGE_RUNS}: {miss}', flush=True)
        if attempt == MERGE_RUNS - 1:
            problems.append(f'in {MERGE_RUNS} runs: {miss}')
    print(f"d5/step-dispatch-merge: {'FAIL ' + '; '.join(problems) if problems else 'ok'}", flush=True)
    failures += [f'step-dispatch-merge: {p}' for p in problems]

    # Sub-case 3: 2 vCPUs; CPU 0 enters DISPATCH with stop_wanted = 1 (`STOP_TEST=fp-step`) while CPU 1 sends 0x45 SGI -> `at_once` merges.
    # CPU 1 waits IPI_GAP rounds between IPIs: more than CPU 0's stop and return (3 to 4 us), so its SGIs land where CPU 0
    # runs. 400 rounds apart (about 0.2 us, less than one SGI's 1.4 us) each came while CPU 0 was still serving the last:
    # taken at the first word after every `eret` (stops_entry = irqs), never in the dispatcher (U7).
    # CPU 0's loop runs on (1000 rounds at a time, 40M at most) until CPU 1 has sent `dm_sgis` IPIs since it began (CPU 1
    # counts them at `sent`): a loop of fixed length ended before CPU 1's thread sent one on a loaded machine (U7).
    # CPU 0 has IF = 0, so a vector sent stays pending and a second one merges into it without a doorbell: CPU 1 sends
    # vectors 0x20 up, one not sent before each time (224 at most, the loop waits for 64), from CPU 0's `go` on.
    sent, go, dm_sgis, IPI_GAP = sync_page + 16, sync_page + 24, 64, 20000
    d0_body = ('    cli\n    mov ecx, 0x1b\n    rdmsr\n    or eax, 0xc00\n    wrmsr\n'
               '    mov ecx, 0x80f\n    mov eax, 0x1ff\n    xor edx, edx\n    wrmsr\n'
               f'.wd:\n    cmp qword [{ready_flag:#x}], 0\n    je .wd\n'
               f'    mov rsi, [{sent:#x}]\n    add rsi, {dm_sgis}\n    xor r9d, r9d\n    mov qword [{go:#x}], 1\n'
               '    lea rax, [rel .d2a]\n    lea rbx, [rel .d2b]\n    mov ecx, 40000\n.dm:\n    xchg rax, rbx\n    jmp rax\n'
               '.d2a:\n    dec ecx\n    jnz .dm\n    jmp .dmc\n.d2b:\n    dec ecx\n    jnz .dm\n'
               f'.dmc:\n    cmp [{sent:#x}], rsi\n    jae .dmd\n    inc r9\n    cmp r9, 40000\n    jae .dmd\n    mov ecx, 1000\n    jmp .dm\n.dmd:\n'
               f'    mov qword [{done_flag:#x}], 1\n')
    c1_dm = ('    mov ecx, 0x1b\n    rdmsr\n    or eax, 0xc00\n    wrmsr\n'
             '    mov ecx, 0x80f\n    mov eax, 0x1ff\n    xor edx, edx\n    wrmsr\n'
             f'    mov qword [{ready_flag:#x}], 1\n'
             f'.wg:\n    cmp qword [{go:#x}], 0\n    je .wg\n    mov edi, 0x20\n'
             f'.pl:\n    cmp qword [{done_flag:#x}], 0\n    jne .pd\n'
             '    cmp edi, 0x100\n    jae .pl\n'
             '    mov ecx, 0x830\n    mov eax, edi\n    xor edx, edx\n    wrmsr\n    inc edi\n'
             f'    lock inc qword [{sent:#x}]\n'
             f'    mov esi, {IPI_GAP}\n.dl:\n    dec esi\n    jnz .dl\n    jmp .pl\n.pd:\n')
    dm_prog = {
        'format': 'natemu-smp-v1', 'name': 'd5-dispatch-merge', 'ncpu': 2, 'system': True, 'params': {},
        'bodies': [P.body(s0, P.sys_text(0, d0_body)), P.body(s1, P.sys_text(1, c1_dm))],
        'cpus': [dict(P.cpu(0, s0), cpl=0, **{'if': 0}), dict(P.cpu(1, s1), cpl=0, **{'if': 0})],
        'memory': P.sys_tables(0, 0, 2, {}) + P.sys_tables(1, 0, 2, {}) + [
            P.zero(sync_page, 0x1000),
            dict(P.zero(d0 + P.SAVE, 8), capture=False), dict(P.zero(d1 + P.SAVE, 8), capture=False),
        ],
    }
    cpus, problems = _run_driver(host, runtime, a.fexc, dm_prog, a.out / 'd5' / 'dispatch-merge',
                                 sets={'debug.translation.pic': 'off', 'debug.translation.stop_at': 'fp-step'}, launch=a.launch)
    if cpus:
        c = cpus[0]
        if c['stats']['k1'].get('dispatch_merged', 0) < 1 or c['kicks']['stops_dispatch'] < 1:
            problems.append(f"dispatch_merged={c['stats']['k1'].get('dispatch_merged', 0)} stops_dispatch={c['kicks']['stops_dispatch']}, want >= 1 "
                            f"(rounds past 40000: {smp.num(c['gpr'][P.REGS.index('r9')])}; kicks {[x['kicks'] for x in cpus]})")
    print(f"d5/dispatch-merge: {'FAIL ' + '; '.join(problems) if problems else 'ok'}", flush=True)
    failures += [f'dispatch-merge: {p}' for p in problems]

    # Sub-case 4: IRET (RF=1) into a warmed non-REP self-linked loop (`sloop: inc r8; dec r11; jnz sloop`) must clear RF on re-entry.
    guard_sync = d0 + 0x7800
    g_done, g_ready, g_go = guard_sync, guard_sync + 8, guard_sync + 32
    sloop_addr = d0 + 0x5200
    self_hits, self_bad_rf = guard_sync + 40, guard_sync + 48
    c0_self = ('    cli\n' + _install_idt(d0, 0x45, '.h_srf')
               + '    mov ecx, 0x1b\n    rdmsr\n    or eax, 0xc00\n    wrmsr\n'
               + '    mov ecx, 0x80f\n    mov eax, 0x1ff\n    xor edx, edx\n    wrmsr\n'
               + '    pushfq\n    or qword [rsp], 0x3000\n    and qword [rsp], ~0x200\n    popfq\n'
               + f'    lea r12, [rel .sback]\n    mov rax, {sw_enter:#x}\n    jmp rax\n.sback:\n'
               + f'    mov qword [{g_done:#x}], 1\n    jmp .sd\n'
               + '.h_srf:\n    push rax\n    mov rax, [rsp + 8]\n'
               + f'    cmp rax, {sloop_addr:#x}\n    jne .hs_skip\n'
               + '    test r8, r8\n    jz .hs_skip\n'
               + f'    inc qword [{self_hits:#x}]\n'
               + '    test qword [rsp + 24], 0x10000\n    jz .hs_skip\n'
               + f'    inc qword [{self_bad_rf:#x}]\n.hs_skip:\n'
               + '    push rcx\n    push rdx\n    mov ecx, 0x80b\n    xor eax, eax\n    xor edx, edx\n    wrmsr\n'
               + '    pop rdx\n    pop rcx\n    pop rax\n    iretq\n.sd:\n')
    u_self = ('    mov r11d, 16\n    lea r13, [rel .warmed]\n'
              + f'    mov rax, {sloop_addr:#x}\n    jmp rax\n.warmed:\n'
              + f'    mov qword [{g_go:#x}], 1\n'
              + f'.ws:\n    cmp qword [{g_ready:#x}], 0\n    je .ws\n'
              + '    mov ecx, 256\n.srfloop:\n'
              + '    xor r8d, r8d\n    mov r11d, 16384\n    lea r13, [rel .sret]\n'
              + '    mov rbx, rsp\n    xor eax, eax\n    mov ax, ss\n    push rax\n    push rbx\n'
              + '    pushfq\n    or qword [rsp], 0x13200\n'
              + '    xor eax, eax\n    mov ax, cs\n    push rax\n'
              + f'    mov rax, {sloop_addr:#x}\n    push rax\n    iretq\n.sret:\n'
              + '    cli\n    dec ecx\n    jnz .srfloop\n'
              + f'    mov rax, {sw_exit:#x}\n    jmp rax\n')
    sloop_bytes = P.asm(f'org {sloop_addr:#x}\n.sloop:\n    inc r8\n    dec r11d\n    jnz .sloop\n    jmp r13')
    c1_self = c1_sgi.replace('mov esi, 200', 'mov esi, 20000')
    self_prog = {
        'format': 'natemu-smp-v1', 'name': 'd5-self-link-rf', 'ncpu': 2, 'system': True, 'params': {},
        'bodies': [P.body(s0, P.sys_text(0, c0_self)), P.body(s1, P.sys_text(1, c1_self))],
        'cpus': [dict(P.cpu(0, s0), cpl=0, switches=[(sw_enter, 3), (sw_exit, 0)], **{'if': 0}),
                 dict(P.cpu(1, s1), cpl=0, **{'if': 0})],
        'memory': P.sys_tables(0, 0, 2, {}) + P.sys_tables(1, 0, 2, {}) + [
            P.zero(d0 + 0x3000, 0x1000), P.zero(guard_sync, 0x800),
            dict(P.zero(d0 + P.SAVE, 8), capture=False), dict(P.zero(d1 + P.SAVE, 8), capture=False),
            {'addr': f'0x{sw_enter:x}', 'data': sw_enter_bytes.hex(), 'capture': False},
            {'addr': f'0x{sw_exit:x}', 'data': sw_exit_bytes.hex(), 'capture': False},
            {'addr': f'0x{u_entry:x}', 'data': P.asm(f'org {u_entry:#x}\n' + u_self).hex(), 'capture': False},
            {'addr': f'0x{sloop_addr:x}', 'data': sloop_bytes.hex(), 'capture': False},
        ],
    }
    cpus, problems = _run_driver(host, runtime, a.fexc, self_prog, a.out / 'd5' / 'self-link-rf',
                                 sets={'debug.translation.pic': 'off'}, shape=False, launch=a.launch)
    if cpus:
        if cpus[0]['kicks']['stops_entry'] < 1:
            problems.append(f"stops_entry={cpus[0]['kicks']['stops_entry']}, want >= 1")
        sp = _mem_map(cpus[0])[guard_sync]
        sh, sbrf = int.from_bytes(sp[40:48], 'little'), int.from_bytes(sp[48:56], 'little')
        if sh < 1 or sbrf != 0:
            problems.append(f'self_hits={sh} self_bad_rf={sbrf}, want >= 1 and 0 (self-link RF cleared)')
    print(f"d5/self-link-rf: {'FAIL ' + '; '.join(problems) if problems else 'ok'}", flush=True)
    failures += [f'self-link-rf: {p}' for p in problems]

    # Sub-case 5: `resume_interrupted` with `stop_wanted = 1` at guard stub and in `DISPATCH` via spurious INTID (io-test-hooks).
    # CPU 0 runs on until an IRQ was taken at `owner` (after sp_min_iters rounds). One comes there only while CPU 1's
    # IPIs keep one pending as CPU 0 re-enters through the guard (normally 9,000 in 20,000 rounds); a loop of fixed length
    # (500,000 rounds) ended at load 14-16 with CPU 1 descheduled, its 14,669 ICR writes 224 doorbells, none at `owner`
    # (U7, M2 Max). So the loop's bound is CPU 1's writes (it counts them at `sp_sent`), sp_max_sent of them: 3 times a
    # normal run's whole count; sp_max_iters only bounds a CPU 1 that never runs.
    sp_min_iters, sp_max_iters, sp_max_sent = 20000, 50_000_000, 2_000_000
    sp_sent = guard_sync + 64
    sp_p_bytes = P.asm(f'org {p_addr:#x}\njmp {owner:#x}')
    sp_u_body = (f'{_call_reg("warm", owner)}'
                 + '    mov ecx, 16\n.wpl:\n' + _call_reg('wp', p_addr) + '    dec ecx\n    jnz .wpl\n'
                 + f'    mov qword [{g_go:#x}], 1\n'
                 + f'.wg:\n    cmp qword [{g_ready:#x}], 0\n    je .wg\n'
                 + '    xor r8d, r8d\n'
                 + '    lea r13, [rel .sp_one]\n'
                 + '    mov rbx, rsp\n    xor eax, eax\n    mov ax, ss\n    push rax\n    push rbx\n'
                 + '    pushfq\n    or qword [rsp], 0x13200\n'
                 + '    xor eax, eax\n    mov ax, cs\n    push rax\n'
                 + f'    mov rax, {p_addr:#x}\n    push rax\n    iretq\n.sp_one:\n'
                 + '    xor ecx, ecx\n.sploop:\n' + _call_reg('sp', p_addr)
                 + '    inc ecx\n'
                 + f'    cmp ecx, {sp_min_iters}\n    jb .sploop\n'
                 + f'    cmp qword [{owner_hits:#x}], 1\n    jae .spdone\n'
                 + f'    cmp qword [{sp_sent:#x}], {sp_max_sent}\n    jae .spdone\n'
                 + f'    cmp ecx, {sp_max_iters}\n    jb .sploop\n'
                 + '.spdone:\n'
                 + '    cli\n'
                 + f'    mov rax, {sw_exit:#x}\n    jmp rax\n')
    sp_c1 = ('    mov ecx, 0x1b\n    rdmsr\n    or eax, 0xc00\n    wrmsr\n'
             '    mov ecx, 0x80f\n    mov eax, 0x1ff\n    xor edx, edx\n    wrmsr\n'
             f'.wc0:\n    cmp qword [{g_go:#x}], 0\n    je .wc0\n'
             f'    mov qword [{g_ready:#x}], 1\n'
             f'.ploop:\n    cmp qword [{g_done:#x}], 0\n    jne .pdone\n'
             '    mov ecx, 0x830\n    mov eax, 0x45\n    xor edx, edx\n    wrmsr\n'
             f'    inc qword [{sp_sent:#x}]\n    jmp .ploop\n.pdone:\n')
    sp_guard_prog = {
        'format': 'natemu-smp-v1', 'name': 'd5-spurious-guard', 'ncpu': 2, 'system': True, 'params': {},
        'bodies': [P.body(s0, P.sys_text(0, c0_guard)), P.body(s1, P.sys_text(1, sp_c1))],
        'cpus': [dict(P.cpu(0, s0), cpl=0, switches=[(sw_enter, 3), (sw_exit, 0)], **{'if': 0}),
                 dict(P.cpu(1, s1), cpl=0, **{'if': 0})],
        'memory': P.sys_tables(0, 0, 2, {}) + P.sys_tables(1, 0, 2, {}) + [
            P.zero(d0 + 0x3000, 0x1000), P.zero(guard_sync, 0x800),
            dict(P.zero(d0 + P.SAVE, 8), capture=False), dict(P.zero(d1 + P.SAVE, 8), capture=False),
            {'addr': f'0x{sw_enter:x}', 'data': sw_enter_bytes.hex(), 'capture': False},
            {'addr': f'0x{sw_exit:x}', 'data': sw_exit_bytes.hex(), 'capture': False},
            {'addr': f'0x{u_entry:x}', 'data': P.asm(f'org {u_entry:#x}\n' + sp_u_body).hex(), 'capture': False},
            {'addr': f'0x{p_addr:x}', 'data': sp_p_bytes.hex(), 'capture': False},
            {'addr': f'0x{owner:x}', 'data': owner_bytes.hex(), 'capture': False},
        ],
    }
    sp_env = {'debug.translation.guards': True, 'debug.translation.pic': 'off', 'debug.translation.fast_miss': False, 'debug.pcid.low_cr3': 'off', 'debug.translation.stop_at': 'spurious'}
    cpus, problems = _run_driver(h_host, h_rt, a.fexc, sp_guard_prog, a.out / 'd5' / 'spurious-guard', sets=sp_env, shape=False, launch=a.launch)
    if cpus:
        k0 = cpus[0]['kicks']
        sp = _mem_map(cpus[0])[guard_sync]
        oh, brf = int.from_bytes(sp[16:24], 'little'), int.from_bytes(sp[24:32], 'little')
        if k0['irqs'] != 0 or k0['merged'] != 0 or k0['stops_entry'] < 1 or oh < 1 or brf != 0:
            problems.append(f"spurious guard: irqs={k0['irqs']} merged={k0['merged']} stops_entry={k0['stops_entry']} oh={oh} brf={brf} "
                            f"(CPU 1's ICR writes {int.from_bytes(sp[64:72], 'little')}) "
                            f"(kicks {[c['kicks'] for c in cpus]})")
    cpus2, p2 = _run_driver(h_host, h_rt, a.fexc, dm_prog, a.out / 'd5' / 'spurious-dispatch', sets={'debug.translation.pic': 'off', 'debug.translation.stop_at': 'spurious'}, launch=a.launch)
    problems += p2
    if cpus2:
        k0 = cpus2[0]['kicks']
        if k0['irqs'] != 0 or k0['merged'] != 0 or k0['stops_dispatch'] < 1:
            u0 = cpus2[0]['stats']['k1'].get('unified', {})
            problems.append(f"spurious dispatch: irqs={k0['irqs']} merged={k0['merged']} stops_dispatch={k0['stops_dispatch']} "
                            f"(kicks {[c['kicks'] for c in cpus2]}; cpu0 links {cpus2[0]['stats'].get('links')} "
                            f"{ {x: u0.get(x) for x in ('links_local', 'links_guarded', 'links_checked', 'links_checked_by', 'transfers', 'links_deferred_synced', 'l1_direct_fills', 'low_cr3_entries', 'synced_kicks')} } "
                            f"tail {cpus2[0]['stats']['k1'].get('tail')} dispatch_misses {cpus2[0]['stats']['k1'].get('dispatch_misses')} fkeys {cpus2[0]['stats']['k1'].get('fkeys')})")
    print(f"d5/spurious-resume: {'FAIL ' + '; '.join(problems) if problems else 'ok'}", flush=True)
    failures += [f'spurious-resume: {p}' for p in problems]
    return failures


def run_k1_mode(a, mode):
    out = a.out / mode
    env = dict(os.environ, NATEMU_K1_SUBRUN='1')
    stop = LaunchFile.load(a.launch).set('debug.translation.stop_at', mode).save(a.out / f'launch-{mode}.toml')
    rc = subprocess.run([sys.executable, str(ROOT / 'tests/system/run_k1.py'), '--fexc', a.fexc, '--out', str(out),
                         '--launch', str(stop), '--cpus', *a.cpus, '--programs', a.programs],
                        env=env, stdout=open(a.out / f'{mode}.log', 'w'), stderr=subprocess.STDOUT).returncode
    k1 = out / 'k1.json'
    report = json.loads(k1.read_text())['report'] if k1.exists() else []
    tails = [s['k1']['tail'] for r in report for s in r.get('stats') or [] if s and 'k1' in s]
    total = [sum(t[i] for t in tails) for i in range(len(NAMES))]
    problems = [f"{r['name']}{' (max-block 1)' if r['max_block'] else ''}: {p}" for r in report for p in r['problems']]
    bad = []
    if rc != 0 or problems or not report:
        bad.append(f'run_k1 exit {rc}, {len(report)} runs, {len(problems)} problems (first: {problems[:3]})')
    bad += [f'tail counter {NAMES[k]} {total[k]}, want at least {m}' for k, m in LEAST[mode] if total[k] < m]
    bad += [f'tail counter {NAMES[k]} {total[k]}, want at most {m}' for k, m in MOST[mode] if total[k] > m]
    print(f"{mode}: {'FAIL ' + '; '.join(bad) if bad else 'ok'} ({len(report)} runs; "
          f"{', '.join(f'{n} {v}' for n, v in zip(NAMES, total))})", flush=True)
    return bad


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--fexc', required=True)
    ap.add_argument('--out', type=pathlib.Path, required=True)
    ap.add_argument('--launch', type=pathlib.Path, help="the case's launch file (the framework's `{launch}`)")
    ap.add_argument('--cpus', nargs='+', default=['2', '4'])
    ap.add_argument('--modes', default='tail,step')
    ap.add_argument('--programs', default=PROGRAMS, help="run_k1.py's --programs")
    a = ap.parse_args()
    a.out.mkdir(parents=True, exist_ok=True)
    direct = {'r3-probe': run_r3_probe, 'd6-shadow': run_d6_shadow, 'd5-guard': run_d5_guard}
    built = None
    failed, results = [], []
    for mode in a.modes.split(','):
        if mode in direct:
            if built is None:
                built = program_harness.release_build()
            bad = direct[mode](a, *built)
        else:
            bad = run_k1_mode(a, mode)
        failed += [mode] * bool(bad)
        results.append((mode, bad))
    tkr.from_entries([{'name': m, 'outcome': 'fail' if b else 'match', 'diffs': b} for m, b in results]).write(a.out / 'results.json')
    return int(bool(failed))


if __name__ == '__main__':
    testenv.require_framework(__file__)
    sys.exit(main())
