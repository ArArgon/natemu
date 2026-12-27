#!/usr/bin/env python3
"""X3 checks: the local APIC, its timer and IPIs (boot-features plan, X3; programs in tools/bench/smp/apic.py).

    tools/natemu-test run tests/system -k x3          (a case's `params.only` names its mode)

- `qemu` (the name kept from when pinned QEMU ran these programs too; natemu only now): natemu at block sizes default
  and 1: register write/read-backs (xAPIC MMIO and x2APIC), priority/TPR/EOI order with nested interrupts and self IPIs
  (both modes), CR8 as TPR[7:4], the x2APIC fault rules, x2APIC IPIs at 2-4 CPUs (fixed physical, all-but-self, NMI,
  logical cluster, peer to CPU 0), each judged by the SDM model below (`model_problems`: the read-back values, the
  delivery log (each delivery's vector, marker, PPR, ISR, IRR, TPR and frame RIP), the #GP cases, the counts). (QEMU 11.1.2, once compared with natemu here, departs from the SDM on 20
  of the x2APIC fault cases: RDMSR of write-only registers, WRMSR to read-only ones, reserved bits, TSC-deadline.)
- `ipi`: xAPIC MMIO IPIs (Linux's path; QEMU's BSP cannot use xAPIC with peers) at 2 and 4 CPUs: physical, logical flat,
  all-including-self, NMI, lowest priority; counts exact (judged by the model).
- `timers`: one-shot, periodic (two dividers), masked, and HLT-woken timers in both modes, judged from the TSC and the
  run's CNTFRQ by the exact model (QEMU's TCG timer runs at another rate and its own pace: no reference): every
  current-count sample equals the model's count at some V between the RDTSCs around it, no delivery before its expiry,
  lateness bounded, one-shot exactly once, masked never.
- `stress`: random IPIs among 4 (and 2) CPUs plus a periodic timer on each, nested handlers: every IPI counted exactly
  once (sent = received per flow), priority respected at every handler entry, timer deliveries never more than expiries.
- `halt`: HLT across peers: an IPI ring at 2 and 4 CPUs, each CPU halting until its next receipt; every CPU must reach
  its end (the driver must never end a vCPU a peer can still wake).
- `shared-flush-private`: a halted peer and, at four vCPUs, a completed device read and a posted compile held across
  the leader's 2 MiB capacity fills. The test driver releases the peers only after observing at least two new flushes.
- `cost` (not in the default set): microseconds per iteration of an xAPIC EOI, TPR write and register read, an x2APIC
  EOI and TPR WRMSR, and a NOP loop, as K2's slope method.
- `cases`: natemu-only driver cases (SDM): xAPIC widths and alignment, a disabled APIC's page, re-enable resets,
  relocation (to a device page: works; onto RAM: typed stop), INIT/start-up selecting no CPU (no effect) and INIT to self
  (the reset state, at the interpreter's entry), SMI (a typed stop), illegal vectors
  and the ESR, a software-disabled APIC, unimplemented xAPIC registers.
"""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
from testkit import launch  # noqa: E402
import json, pathlib, sys
from fractions import Fraction

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path[:0] = [str(ROOT / 'tools'), str(ROOT / 'tools' / 'reference'), str(ROOT / 'tools' / 'bench' / 'smp')]
import testkit.results as tkr  # noqa: E402
import ref, smp, apic, events  # noqa: E402
from testkit.program_harness import driver  # noqa: E402
from vcpu_checks import per_vcpu_checks  # noqa: E402
from natemu_smp import body_end  # noqa: E402
import types  # noqa: E402
from dataclasses import dataclass  # noqa: E402
from testkit import driver as drivers  # noqa: E402
import asmcache  # noqa: E402
from vcpu_run import natemu_memory
asmcache.install(ref)      # clang runs once per distinct text (tests/lib/asmcache.py)

R = Fraction(125, 3)              # TSC ticks per crystal tick (CPUID.15H: 1 GHz / 24 MHz)
LATE_TSC = 2_000_000              # 2 ms: the bound on a timer interrupt's lateness (doorbell + stop + HLT wake)

def run_natemu(a, prog, work, limit, timeout=300):
    text = events.description(prog, [[] for _ in range(prog['ncpu'])])
    rc, out, err = driver(a.host, a.runtime, a.fexc, text, work, [limit] if limit else [], timeout=timeout, launch=a.launch)
    if rc:
        return None, [f'driver exit {rc}: {err.strip()[-400:]}']
    problems = []
    for v, c in enumerate(out['cpus']):
        end = body_end(prog, smp.num(prog['cpus'][v]['rip']))
        if c['stop'] != 'reached' or smp.num(c['rip']) != end:
            problems.append(f"cpu{v} stopped {c['stop']} {c['reason']} at {c['rip']} (end {end:#x})")
        problems += [f'cpu{v} ' + d for d in per_vcpu_checks(c)]
    return out, problems


def logs(prog, mem):
    return [apic.log(mem.bytes(apic.LOG(i), apic.LOG_BYTES)) for i in range(prog['ncpu'])]


# ---- the SDM model's expectations for the `qemu` programs ---------------------------------------------------------
def isr_set(*v): return sum(1 << (x - 64) for x in v)


# apic-prio's deliveries in order (SDM Vol.3 11.8.3.1, 11.8.4): (vector, marker R12, ISR, IRR (requested, not yet
# accepted), TPR, the label of the instruction the frame returns to). Pending interrupts are taken by class above PPR's:
# after STI's one-instruction shadow (the NOP), right after the IRETQ that ends a handler, and at the boundary after the
# TPR write, self IPI or EOI that unmasks them.
PRIO = [(0x71, 2, (0x71,), (0x41, 0x51, 0x61), 0x50, 'p_m3'), (0x61, 2, (0x61,), (0x41, 0x51), 0x50, 'p_m3'),
        (0x51, 3, (0x51,), (0x41,), 0x40, 'p_m4'), (0x41, 4, (0x41,), (), 0, 'p_m5'), (0x42, 5, (0x42,), (), 0, 'p_m6'),
        (0x62, 5, (0x42, 0x62), (0x52,), 0, 'p_c42'), (0x52, 5, (0x42, 0x52), (), 0, 'p_c42'), (0x43, 7, (0x43,), (), 0, 'p_c7'),
        (0x63, 7, (0x43, 0x63), (), 0, 'p_c43')]
# apic-cr8's one delivery: 55H when MOV CR8 lowers TPR to 40H, at the boundary after it (11.8.6).
CR8 = [(0x55, 2, (0x55,), (), 0x40, 'c_m3')]
REG_NAMES = {getattr(apic, k): k for k in ('ID', 'VER', 'TPR', 'PPR', 'LDR', 'DFR', 'SVR', 'ESR', 'ICR2', 'LVT_TIMER', 'LVT_THERMAL',
                                           'LVT_PMC', 'LVT_LINT0', 'LVT_LINT1', 'LVT_ERROR', 'INIT_COUNT', 'CUR_COUNT', 'DCR')} | \
    {getattr(apic, k) + j: f'{k}+{j}' for k in ('ISR', 'TMR', 'IRR') for j in (1, 2)}
# apic-regs-x/x2's read-backs (SDM Vol.3 11.4-11.6, 11.12): ID 0 (CPU 0); VER 50014H (the profile's: version 14H, six LVT
# entries); TPR as written; PPR = TPR with nothing in service (11.8.3.1); LDR bits 31:24 only (xAPIC; x2APIC: cluster 0,
# bit 0 for ID 0, read-only); DFR bits 27:0 read 1s; SVR, the LVTs (timer mode in bits 18:17), ICR high, DCR as written;
# initial and current count 0 (no timer started); ISR, TMR, IRR, ESR 0.
_LVT = [0x13f, 0x1ff, 0x20045, 0x10045, 0x10233, 0x10444, 0x1a755, 0x10400, 0x10066]
REGS_WANT = {'apic-regs-x': [0, 0x50014, 0x5a, 0x5a, 0, 0x12000000, 0x0fffffff, 0xffffffff, 0x01000000] + _LVT + [0x03000000, 0xb, 0x9, 0, 0] + [0] * 5,
             'apic-regs-x2': [0, 0x50014, 0x5a, 0x5a, 0, 1] + _LVT + [0xb, 0x9, 0, 0] + [0] * 5}


def apic_regs_labels(name):
    """apic-regs-x/x2's read-backs by name, in order (`apic.regs_reads`)."""
    return [REG_NAMES[r] + ('' if v is None else f'={v:#x}') for r, v in apic.regs_reads(name.rsplit('-', 1)[1])]


def deliveries(entries, want, labels):
    """Problems of a log (apic.log entries) against `want` (PRIO's form); `labels` CPU 0's from apic.build."""
    got = [(e[0], e[6], e[2], e[3], e[4], e[5], e[1]) for e in entries]
    model = [(v, r12, v & 0xf0, isr_set(*isr), isr_set(*irr), tpr, labels[at]) for v, r12, isr, irr, tpr, at in want]
    if got == model: return []
    return [f'delivery (vector, marker, PPR, ISR, IRR, TPR, RIP) {[tuple(map(hex, g)) for g in got]} != model {[tuple(map(hex, w)) for w in model]}']


def model_problems(prog, mem, labels=None):
    """`labels`: CPU 0's (apic.build's), for the programs whose deliveries name the instruction they return to."""
    name, n, out = prog['name'].split('@')[0], prog['ncpu'], []
    entries = logs(prog, mem)
    if name in REGS_WANT:
        want = REGS_WANT[name]
        got = [mem.read(apic.DATA(0) + 8 * k) for k in range(len(want))]
        bad = [(apic_regs_labels(name)[k], hex(g), hex(w)) for k, (g, w) in enumerate(zip(got, want)) if g != w]
        if bad: out.append(f'read-backs (register, got, model): {bad}')
    elif name.startswith('apic-prio'):
        out += deliveries(entries[0], PRIO, labels)
        d = [mem.read(apic.DATA(0) + 8 * k) for k in range(5)]
        # End: PPR 0, ISR clear; in 0x43 after the nested 0x63's two EOIs: clear; in 0x63: 0x43 (ISR+2 holds 64..95).
        if d != [0, 0, 0, 1 << 3, 1 << 3]: out.append(f'DATA {list(map(hex, d))} != model [0, 0, 0, 0x8, 0x8]')
    elif name == 'apic-cr8':
        out += deliveries(entries[0], CR8, labels)
        d = [mem.read(apic.DATA(0) + 8 * k) for k in range(4)]
        if d != [0x50, 7, 0x7f, 0]: out.append(f'DATA {list(map(hex, d))} != model [0x50, 0x7, 0x7f, 0x0]')
    elif name == 'apic-faults':
        got = sorted(e[6] for e in entries[0] if e[0] == 13)
        want = [k + 1 for k, (_, gp) in enumerate(apic.FAULT_CASES) if gp]
        if got != want:
            out.append(f'#GP at cases {sorted(set(got) ^ set(want))} differ from the SDM model ({[apic.FAULT_CASES[c - 1][0].split()[-1] for c in sorted(set(got) ^ set(want))]})')
    elif name.startswith('apic-ipi'):
        want = apic.expected_counts(name, n) if name == 'apic-ipi-x2' else apic.expected_counts_x(n)
        for i in range(n):
            got = {v: mem.read(apic.COUNTS(i) + 8 * v) for v in range(256) if mem.read(apic.COUNTS(i) + 8 * v)}
            if got != want[i]: out.append(f'cpu{i} counts {got} != model {want[i]}')
    return out


def qemu_programs():
    programs = [apic.regs_program('x'), apic.regs_program('x2'), apic.prio_program('x'), apic.prio_program('x2'), apic.prio_program('x2', indirect=True), apic.cr8_program(),
                apic.faults_program()] + [apic.ipi_program(n) for n in (2, 3, 4)]
    return programs


def cmd_qemu(a, report):
    failures = []
    programs = qemu_programs()
    for prog, labels in programs:
        label = prog['name']
        entry = {'name': label, 'runs': []}
        for limit in (None, 1):
            out, problems = run_natemu(a, prog, a.out / 'work' / f"{label}-{limit or 'd'}", limit)
            if out is not None:
                problems += model_problems(prog, natemu_memory(out), labels[0])
            entry['runs'].append({'max_block': limit, 'problems': problems})
            failures += [f'{label} (max-block {limit}): {p}' for p in problems]
        print(f"{label}: {'FAIL' if any(r['problems'] for r in entry['runs']) else 'ok'}", *[p for r in entry['runs'] for p in r['problems']][:6], sep='\n  ', flush=True)
        report.append(entry)
    return failures


def cmd_ipi(a, report):
    failures = []
    for n in (2, 4):
        prog, _ = apic.ipi_x_program(n)
        for limit in (None, 1):
            out, problems = run_natemu(a, prog, a.out / 'work' / f"{prog['name']}-{limit or 'd'}", limit)
            if out is not None:
                problems += model_problems(prog, natemu_memory(out))
            report.append({'name': prog['name'], 'max_block': limit, 'problems': problems})
            failures += [f"{prog['name']} (max-block {limit}): {p}" for p in problems]
            print(f"{prog['name']} max-block {limit}: {'FAIL' if problems else 'ok'}", *problems[:6], sep='\n  ', flush=True)
    return failures


def timer_check(prog, out):
    """Problems and a summary of one timer run (see the module text)."""
    p, mem = prog['params'], natemu_memory(out)
    data, problems = apic.DATA(0), []
    N, div = p['count'], {0: 2, 1: 4, 2: 8, 3: 16, 8: 32, 9: 64, 0xa: 128, 0xb: 1}[p['dcr']]
    periodic, masked = bool(p['lvt'] & 0x20000), bool(p['lvt'] & 0x10000)
    t0, t1 = mem.read(data), mem.read(data + 8)

    def ticks(tb, ta):
        """The divided ticks the model allows between the initial-count write and a read made between TSC tb and ta."""
        lo, hi = Fraction(tb - t1) / R - 2, Fraction(ta - t0) / R + 2
        return max(0, lo // div), max(0, hi // div)
    summary = {'cntfrq': out['cpus'][0]['lapic']['cntfrq'], 'write_tsc_window': t1 - t0}
    last, bad = None, []
    for k in range(p['samples']):
        tb, c, ta = (mem.read(data + 0x100 + 24 * k + 8 * j) for j in range(3))
        emin, emax = ticks(tb, ta)
        if periodic:
            e = (N - c) % N
            first = emin + (e - emin) % N
            ok = 1 <= c <= N and first <= emax
        else:
            ok = max(0, N - emax) <= c <= max(0, N - emin)
            if last is not None and c > last: bad.append(f'sample {k}: count rose {last} -> {c}')
        if not ok: bad.append(f'sample {k}: count {c} outside the model [{emin}, {emax}] ticks (TSC {tb - t1}..{ta - t0} after the write)')
        last = c
    problems += bad[:5]
    summary['samples'] = p['samples']
    if not periodic and p['samples']:
        end_c, end_t = mem.read(data + 0x10), mem.read(data + 0x18)
        if Fraction(end_t - t0) / R > N * div + 2 and end_c != 0: problems.append(f'one-shot count {end_c} after its expiry')
    count = mem.read(apic.COUNTS(0) + 8 * apic.TIMER_V)
    ring = [mem.read(apic.RING(0) + 8 * j) for j in range(mem.read(apic.SHARED + 0x800) // 8)]
    period = N * div * R
    # Delivery j answers the earliest expiry not yet answered (`first`) and every later one already due (merged into it,
    # as the IRR merges them): never before `first` (no early delivery), and `first` waits at most the bound.
    late, early, merged, answered = [], [], 0, 0
    for j, d in enumerate(ring):
        first = answered + 1
        if d < t0 + first * period - 2 * R: early.append(j + 1)
        late.append(d - (t1 + first * period + 2 * R))
        due = int((d - t0 + 2 * R) / period) if periodic else 1
        answered = max(first, due)
        merged += answered - first
    if early: problems.append(f'deliveries {early[:5]} before their expiry')
    if masked and count: problems.append(f'masked timer delivered {count}')
    if not masked:
        want = p['deliveries'] if periodic else 1
        if count != want and not (periodic and count >= want): problems.append(f'{count} deliveries, {want} expected')
        if not periodic and count != 1: problems.append(f'one-shot delivered {count} times')
        if late and max(late) > LATE_TSC: problems.append(f'lateness {float(max(late)):.0f} TSC ticks > {LATE_TSC}')
        if len(ring) != count: problems.append(f'{len(ring)} ring entries for {count} deliveries')
    if p['hlt'] and not out['cpus'][0]['stats']['halts']: problems.append('no HLT waited')
    summary.update(deliveries=count, max_late_tsc=float(max(late)) if late else None, min_late_tsc=float(min(late)) if late else None,
                   merged=merged, halts=out['cpus'][0]['stats']['halts'])
    return problems, summary


def cmd_timers(a, report):
    failures = []
    for name in apic.TIMERS:
        for m in ('x2', 'x'):
            prog, _ = apic.timer_program(name, m)
            for limit in (None, 1):
                out, problems = run_natemu(a, prog, a.out / 'work' / f"{prog['name']}-{limit or 'd'}", limit)
                summary = None
                if out is not None:
                    p2, summary = timer_check(prog, out)
                    problems += p2
                report.append({'name': prog['name'], 'max_block': limit, 'problems': problems, 'summary': summary})
                failures += [f"{prog['name']} (max-block {limit}): {p}" for p in problems]
                print(f"{prog['name']} max-block {limit}: {'FAIL' if problems else 'ok'} {summary}", *problems[:6], sep='\n  ', flush=True)
    return failures


def stress_check(prog, out, n):
    mem, problems = natemu_memory(out), []
    flows = {}
    for s in range(n):
        for t in range(n):
            if s != t:
                sent, recv = mem.read(apic.SHARED + 0x300 + 8 * (4 * s + t)), mem.read(apic.SHARED + 0x200 + 8 * (4 * t + s))
                flows[f'{s}->{t}'] = sent
                if sent != recv: problems.append(f'flow {s}->{t}: sent {sent}, received {recv}')
                v = 0x50 + 0x10 * s + t
                if mem.read(apic.COUNTS(t) + 8 * v) != recv: problems.append(f'cpu{t} vector {v:#x}: {mem.read(apic.COUNTS(t) + 8 * v)} deliveries, {recv} counted')
    if not all(flows.values()): problems.append(f'a flow sent nothing: {flows}')
    if sum(flows.values()) != n * prog['params']['iterations']: problems.append(f"{sum(flows.values())} IPIs sent, {n * prog['params']['iterations']} expected")
    timers = []
    for i in range(n):
        viol = mem.read(apic.DATA(i) + 0x800)
        if viol: problems.append(f'cpu{i}: {viol} priority violations')
        d, elapsed = mem.read(apic.COUNTS(i) + 8 * 0x41), mem.read(apic.DATA(i) + 0x18) - mem.read(apic.DATA(i))
        most = int(Fraction(elapsed) / (prog['params']['period'] * R)) + 1
        if d > most: problems.append(f'cpu{i}: {d} timer deliveries, at most {most} expiries')
        timers.append((d, most))
    return problems, {'flows': flows, 'timer_deliveries_vs_expiries': timers,
                      'interrupts': [c['stats']['interrupts'] for c in out['cpus']], 'shadow_steps': [c['stats']['shadow_steps'] for c in out['cpus']]}


def cmd_stress(a, report):
    failures = []
    for n, m in ((4, 'x2'), (4, 'x'), (2, 'x2')):
        prog, _ = apic.stress_program(n, m, a.stress_iterations)
        for limit in (None, 1):
            out, problems = run_natemu(a, prog, a.out / 'work' / f"{prog['name']}@{n}-{limit or 'd'}", limit, timeout=900)
            summary = None
            if out is not None:
                p2, summary = stress_check(prog, out, n)
                problems += p2
            report.append({'name': prog['name'], 'max_block': limit, 'problems': problems, 'summary': summary})
            failures += [f"{prog['name']} (max-block {limit}): {p}" for p in problems]
            print(f"{prog['name']} max-block {limit}: {'FAIL' if problems else 'ok'} {summary}", *problems[:6], sep='\n  ', flush=True)
    return failures


def _parse_kv_json(err, prefix):
    for line in reversed(err.splitlines()):
        if line.startswith(prefix):
            return json.loads(line[len(prefix):])
    return None


def cmd_flush_peers(a, report):
    """Hold actual HLT, completed MMIO and posted FEX exits across two private capacity fills, plus active-peer
    participation, host_flush_window, and INIT re-park while away."""
    failures = []
    chain, compiler, device = 0x180000, 0x168000, 0xfeb00000
    # K1's branch chain. Its final increment and return must run on both passes.
    jumps = b'\x74\x00' * 81_920 + bytes.fromhex('49ffc7c3')  # inc r15; ret
    leader = f"""    mov ebx, {device:#x}
    mov rax, [rbx]
    xor r15d, r15d
    mov eax, {chain:#x}
    call rax
    mov eax, {chain:#x}
    call rax
    mov [{{data}}], r15
    mov qword [rbx+8], 1
{apic.send('x2', 0x50, 1)}"""
    halted = """    xor r15d, r15d
    call increment
    sti
    hlt
    cli
    call increment
    mov [{data}], r15
    jmp finished
increment:
    inc r15
    ret
finished:"""
    # COUNTER returns the number of earlier reads. Commit each load exactly once,
    # including the first result, delivered after the host has already acted on it.
    mmio = f"""    mov ebx, {device + 0xf00:#x}
    mov r15, 0x12345678
    mov r15, [rbx]
    mov [{{data}}], r15
    mov r14, [rbx]
    mov [{{data}}+8], r14"""
    compile_peer = f"""    xor r15d, r15d
    mov eax, {compiler:#x}
    call rax
    mov [{{data}}], r15"""
    for n in (2, 4):
        peers = [halted] if n == 2 else [halted, mmio, compile_peer]
        prog, _ = apic.build('shared-flush-private', 'x2', [leader, *peers], [0x50])
        prog['bodies'].append({'addr': hex(chain), 'code': jumps.hex()})
        if n == 4:
            prog['bodies'].append({'addr': hex(compiler), 'code': '4981c734120000c3'})  # add r15, 0x1234; ret
        text = f'mmio {device:#x} {device:#x} unassigned\n' + events.description(prog, [[] for _ in range(n)])
        for limit in (0, 1):
            name = f"{prog['name']}-{'one' if limit else 'default'}"
            options = ['--code-cache', str(2 << 20), '--device-at', hex(device), '--flush-peers',
                       '--compile-deadline-ms', '30000'] + ([limit] if limit else [])
            rc, out, err = driver(a.host, a.runtime, a.fexc, text, a.out / 'work' / name, options, timeout=240,
                                  sets=launch.sets({'debug.store.code_limit': 2097152}), launch=a.launch)
            problems = [f'driver exit {rc}: {err[-400:]}'] if rc else []
            capacity = []
            resets = []
            if rc == 0 and (not out or len(out.get('cpus', [])) != n):
                problems.append(f'expected {n} CPU reports')
            if not problems:
                cpus, mem = out['cpus'], natemu_memory(out)
                fp = _parse_kv_json(err, 'flush-peers: ')
                if fp is None:
                    problems.append('missing flush-peers stderr JSON')
                for i, c in enumerate(cpus):
                    end = body_end(prog, apic.CODE(i))
                    if c['stop'] != 'reached' or smp.num(c['rip']) != end:
                        problems.append(f"cpu{i} stopped {c['stop']} {c['reason']} at {c['rip']}, expected {end:#x}")
                    problems += [f'cpu{i} {p}' for p in per_vcpu_checks(c)]
                    k1 = c['stats']['k1']
                    count = k1['capacity_flushes']
                    capacity.append(count)
                    resets.append(k1['flushes'])
                    if i == 0 and count < 2:
                        problems.append(f'leader ran out of capacity {count} times, expected at least twice')
                    # Under the shared 2 MiB code store (8 x 256 KiB chunks), the leader can finish
                    # its jump chain with all chunks claimed; a peer waking afterwards may then trigger
                    # at most 1 boundary capacity flush when claiming its first post-barrier chunk.
                    if i and count > 1:
                        problems.append(f'cpu{i} exhausted shared capacity {count} times (at most 1 boundary flush)')
                    if k1['store'][0] < 1:
                        problems.append(f'cpu{i} store regions={k1["store"][0]} < 1')
                    if i == 0 and fp is not None:
                        if k1['barrier_requests'] < fp['baseline_barrier_requests'][0] + 2:
                            problems.append(f"leader barrier_requests {k1['barrier_requests']} did not advance >=2 from {fp['baseline_barrier_requests'][0]}")
                        if k1['barrier_joins'] < 1:
                            problems.append(f"leader barrier_joins={k1['barrier_joins']} < 1")
                        if fp['released_epoch'] < fp['baseline_req'] + 2:
                            problems.append(f"leader released_epoch={fp['released_epoch']} < baseline+2 ({fp['baseline_req'] + 2})")
                        if k1['barrier_epoch'] < fp['released_epoch']:
                            problems.append(f"leader barrier_epoch={k1['barrier_epoch']} < released_epoch={fp['released_epoch']}")
                    if i > 0 and fp is not None:
                        if k1['barrier_joins'] <= fp['baseline_barrier_joins'][i]:
                            problems.append(f"cpu{i} barrier_joins={k1['barrier_joins']} did not catch up from baseline {fp['baseline_barrier_joins'][i]}")
                        if k1['barrier_epoch'] < fp['released_epoch']:
                            problems.append(f"cpu{i} barrier_epoch={k1['barrier_epoch']} < leader released_epoch={fp['released_epoch']}")
                    if i == 1 and (not c['stats']['halts'] or mem.read(apic.COUNTS(i) + 8 * 0x50) != 1):
                        problems.append(f"cpu{i} capacity {count}, halts {c['stats']['halts']}, "
                                        f"IPIs {mem.read(apic.COUNTS(i) + 8 * 0x50)}")
                    got = mem.read(apic.DATA(i))
                    expect = [2, 2, 0, 0x1234][i]
                    if got != expect:
                        problems.append(f'cpu{i} returned value {got}, expected {expect}')
                if n == 4:
                    last = mem.read(apic.DATA(2) + 8)
                    log = [(cpu, off, width, write, smp.num(value)) for cpu, off, width, write, value
                           in out['devices'][0]['log'] if cpu == 2]
                    regs = [smp.num(cpus[2]['gpr'][i]) for i in (15, 14)]
                    if regs != [0, 1]:
                        problems.append(f'cpu2 MMIO results in r15/r14 {regs}, expected [0, 1]')
                    if last != 1 or log != [(2, 0xf00, 8, 0, 0), (2, 0xf00, 8, 0, 1)]:
                        problems.append(f'cpu2 final counter {last}, device operations {log}')
            report.append({'name': name, 'problems': problems, 'capacity_flushes': capacity, 'resets': resets})
            failures += [f'{name}: {p}' for p in problems]
            print(name, 'ok' if not problems else problems, 'capacity flushes', capacity, flush=True)

    # Active-peer participation witness across 2 leader capacity fills (3 vCPUs, io-test-hooks).
    hooks_host, hooks_runtime = a.hooks_host, a.hooks_runtime
    sig1, sig2, go2, phase, done = 0x3d0100, 0x3d0108, 0x3d0110, 0x3d0118, 0x3d0120
    t1, t2 = 0x190000, 0x191000
    c_leader = f"""    mov eax, {chain:#x}
lp1: pause
    cmp qword [{phase:#x}], 1
    jne lp1
    call rax
    mov eax, {chain:#x}
lp2: pause
    cmp qword [{phase:#x}], 2
    jne lp2
    call rax
lp3: pause
    cmp qword [{done:#x}], 1
    jne lp3"""
    c_active = f"""    mov qword [{sig1:#x}], 1
la1: pause
    cmp qword [{done:#x}], 1
    jne la1"""
    c_held = f"""    mov qword [{sig2:#x}], 1
lh1: pause
    cmp qword [{go2:#x}], 1
    jne lh1
    mov eax, {t1:#x}
    call rax
lh2: pause
    cmp qword [{go2:#x}], 2
    jne lh2
    mov eax, {t2:#x}
    call rax"""
    aprog, _ = apic.build('s3b-active-peers', 'x2', [c_leader, c_active, c_held], [])
    aprog['bodies'] += [
        {'addr': hex(chain), 'code': jumps.hex()},
        {'addr': hex(t1), 'code': 'c3'},
        {'addr': hex(t2), 'code': 'c3'},
    ]
    atext = events.description(aprog, [[], [], []])
    aopts = ['--code-cache', str(2 << 20), '--compile-deadline-ms', '30000',
             '--s3b-test', f'active-peers,{sig1:x},{sig2:x},{go2:x},{phase:x},{done:x}']
    rc, out, err = driver(hooks_host, hooks_runtime, a.fexc, atext, a.out / 'work' / 'active-peers', aopts, timeout=240,
                          sets=launch.sets({'debug.store.code_limit': 2097152}), launch=a.launch)
    problems = [f'driver exit {rc}: {err[-400:]}'] if rc else []
    if not problems:
        s3b = _parse_kv_json(err, 's3b: ')
        cpus = out['cpus']
        if not s3b or len(s3b.get('witnesses', [])) != 2 or not (s3b['witnesses'][0] < s3b['witnesses'][1]):
            problems.append(f'bad active-peers s3b report: {s3b}')
        for i, c in enumerate(cpus):
            end = body_end(aprog, apic.CODE(i))
            if c['stop'] != 'reached' or smp.num(c['rip']) != end:
                problems.append(f"cpu{i} stopped {c['stop']} {c['reason']} at {c['rip']}")
        if cpus[1]['stats']['k1']['barrier_joins'] < 2:
            problems.append(f"cpu1 barrier_joins={cpus[1]['stats']['k1']['barrier_joins']} < 2")
    report.append({'name': 'active-peers', 'problems': problems})
    failures += [f'active-peers: {p}' for p in problems]
    print('active-peers', 'ok' if not problems else problems, flush=True)

    # host_flush_window + a Hyper-V global flush posted inside it: pause inside host_flush between request & released, wake HLT peer 1 so it tries to return
    # and stays blocked in io_checkpoint until IoWindow closes, then verify tlb(true), updated PTE/code, and barrier_joins delta.
    hw_sig, hw_go = 0x3d0200, 0x3d0208
    pml4, pdpt, pd, pt = 0x500000, 0x501000, 0x502000, 0x503000
    v_data, page_a, page_b, code_b = 0x250000, 0x260000, 0x261000, 0x130000
    pte_gpa = pt + 8 * ((v_data >> 12) & 511)
    # Build 4-level page tables: 0..2 MiB 2M page, 2..4 MiB 4K PT identity except v_data -> page_a, 4..6 MiB 2M page (tables).
    pt_entries = '\n'.join(
        f'    mov qword [{pt + 8 * k:#x}], {((page_a if 0x200000 + k * 4096 == v_data else 0x200000 + k * 4096) | 0x27):#x}'
        for k in range(512)
    )
    hw_cpu0 = f"""hw0: pause
    cmp qword [{hw_go:#x}], 1
    jne hw0"""
    hw_cpu1 = f"""    mov qword [{pml4:#x}], {pdpt | 0x27:#x}
    mov qword [{pdpt:#x}], {pd | 0x27:#x}
    mov qword [{pd:#x}], 0xe7
    mov qword [{pd + 8:#x}], {pt | 0x27:#x}
    mov qword [{pd + 16:#x}], 0x4000e7
    mov qword [{pd + 24:#x}], 0x6000e7
{pt_entries}
    mov rax, {pml4:#x}
    mov cr3, rax
    mov rax, [{v_data:#x}]
    mov r12, rax
    mov eax, {code_b:#x}
    call rax
    mov r13d, eax
    mov qword [{hw_sig:#x}], 1
    sti
    hlt
    cli
    mov r14, [{v_data:#x}]
    mov eax, {code_b:#x}
    call rax"""
    hw_prog, _ = apic.build('s3b-host-flush-window', 'x2', [hw_cpu0, hw_cpu1], [0x50])
    hw_prog['bodies'].append({'addr': hex(code_b), 'code': 'b811111111c39090'})  # mov eax, 0x11111111; ret; nop; nop
    hw_mem = (f'region {pml4:#x} 0x4000\nregion 0x260000 0x2000\n'
              f'memory {page_a:#x} {0x1111222233334444.to_bytes(8, "little").hex()}\n'
              f'memory {page_b:#x} {0xaaaabbbbccccdddd.to_bytes(8, "little").hex()}\n')
    hw_text = hw_mem + events.description(hw_prog, [[], []])
    new_pte = page_b | 0x27
    new_code = int.from_bytes(bytes.fromhex('b822222222c39090'), 'little')
    hw_opts = ['--compile-deadline-ms', '30000',
               '--s3b-test', f'host-flush-window,{hw_sig:x},{hw_go:x},{pte_gpa:x},{new_pte:x},{code_b:x},{new_code:x}']
    rc, out, err = driver(hooks_host, hooks_runtime, a.fexc, hw_text, a.out / 'work' / 'host-flush-window', hw_opts, timeout=240, launch=a.launch)
    problems = [f'driver exit {rc}: {err[-400:]}'] if rc else []
    if not problems:
        s3b = _parse_kv_json(err, 's3b: ')
        cpus = out['cpus']
        if not s3b or s3b.get('req_after', 0) <= s3b.get('req_before', 0):
            problems.append(f'bad host-flush-window report: {s3b}')
        for i, c in enumerate(cpus):
            end = body_end(hw_prog, apic.CODE(i))
            if c['stop'] != 'reached' or smp.num(c['rip']) != end:
                problems.append(f"cpu{i} stopped {c['stop']} {c['reason']} at {c['rip']}")
        g1 = [smp.num(x) for x in cpus[1]['gpr']]
        if (g1[12], g1[13], g1[14], g1[0]) != (0x1111222233334444, 0x11111111, 0xaaaabbbbccccdddd, 0x22222222):
            problems.append(f'cpu1 observed {(hex(g1[12]), hex(g1[13]), hex(g1[14]), hex(g1[0]))}')
        if cpus[1]['stats']['k1']['barrier_joins'] <= s3b['bjoins_before']:
            problems.append(f"cpu1 barrier_joins={cpus[1]['stats']['k1']['barrier_joins']} <= baseline {s3b['bjoins_before']}")
    report.append({'name': 'host-flush-window', 'problems': problems})
    failures += [f'host-flush-window: {p}' for p in problems]
    print('host-flush-window', 'ok' if not problems else problems, flush=True)

    # INIT re-park while away: active AP takes INIT into startup::wait, stays away & unchanged ack across 2 barriers, wakes on SIPI.
    ir_boot, ir_sig, ir_go, ir_sipi_flag = 0x3d0300, 0x3d0308, 0x3d0310, 0x5000
    ir_bsp = f"""irb1: pause
    cmp qword [{ir_boot:#x}], 1
    jne irb1
{apic.send('x2', 0x4500, 1)}
    mov qword [{ir_sig:#x}], 1
irb2: pause
    cmp qword [{ir_go:#x}], 1
    jne irb2
    mov eax, {chain:#x}
    call rax
    mov eax, {chain:#x}
    call rax
    mov qword [{ir_go:#x}], 2
irb3: pause
    cmp qword [{ir_go:#x}], 3
    jne irb3
{apic.send('x2', 0x4640, 1)}
irb4: pause
    cmp byte [{ir_sipi_flag:#x}], 1
    jne irb4"""
    ir_ap = f"""    mov qword [{ir_boot:#x}], 1
ira1: pause
    jmp ira1"""
    ir_prog, _ = apic.build('s3b-init-repark', 'x2', [ir_bsp, ir_ap], [])
    ir_prog['bodies'].append({'addr': hex(chain), 'code': jumps.hex()})
    # Real-mode SIPI vector 0x40 (CS=0x4000, IP=0 => 0x40000): mov byte [0x5000], 1; cli; hlt
    ir_text = (f'memory 0x40000 c606005001faf4\nmemory {ir_sipi_flag:#x} 0000000000000000\n'
               + events.description(ir_prog, [[], []]))
    ir_opts = ['--code-cache', str(2 << 20), '--compile-deadline-ms', '30000',
               '--s3b-test', f'init-repark,{ir_sig:x},{ir_go:x}']
    rc, out, err = driver(a.host, a.runtime, a.fexc, ir_text, a.out / 'work' / 'init-repark', ir_opts, timeout=240,
                          sets=launch.sets({'debug.store.code_limit': 2097152}), launch=a.launch)
    problems = [f'driver exit {rc}: {err[-400:]}'] if rc else []
    if not problems:
        s3b = _parse_kv_json(err, 's3b: ')
        cpus = out['cpus']
        if not s3b or s3b.get('away_while_parked', 0) == 0:
            problems.append(f'bad init-repark s3b report: {s3b}')
        end0 = body_end(ir_prog, apic.CODE(0))
        if cpus[0]['stop'] != 'reached' or smp.num(cpus[0]['rip']) != end0:
            problems.append(f"cpu0 stopped {cpus[0]['stop']} {cpus[0]['reason']} at {cpus[0]['rip']}")
        if cpus[1]['stop'] != 'resident' or not cpus[1]['reason'].startswith('halted'):
            problems.append(f"cpu1 stopped {cpus[1]['stop']} {cpus[1]['reason']} (expected halted after SIPI)")
        if cpus[1]['stats']['k1']['barrier_joins'] < 1:
            problems.append(f"cpu1 barrier_joins={cpus[1]['stats']['k1']['barrier_joins']} < 1 after SIPI")
    report.append({'name': 'init-repark', 'problems': problems})
    failures += [f'init-repark: {p}' for p in problems]
    print('init-repark', 'ok' if not problems else problems, flush=True)
    return failures


def cmd_halt(a, report):
    """HLT across peers: the IPI ring (apic.pingpong_program) at 2 and 4 CPUs, block sizes default and 1: every CPU
    reaches its end with every receipt (the driver must never end a vCPU a peer can still wake)."""
    failures = []
    for n in (2, 4):
        prog, _ = apic.pingpong_program(n)
        for limit in (None, 1):
            out, problems = run_natemu(a, prog, a.out / 'work' / f"{prog['name']}-{limit or 'd'}", limit, timeout=600)
            if out is not None:
                mem = natemu_memory(out)
                got = [mem.read(apic.COUNTS(i) + 8 * 0x50) for i in range(n)]
                if got != [prog['params']['rounds']] * n: problems.append(f'receipts {got}')
                summary = {'halts': [c['stats']['halts'] for c in out['cpus']]}
            else:
                summary = None
            report.append({'name': prog['name'], 'max_block': limit, 'problems': problems, 'summary': summary})
            failures += [f"{prog['name']} (max-block {limit}): {p}" for p in problems]
            print(f"{prog['name']} max-block {limit}: {'FAIL' if problems else 'ok'} {summary}", *problems[:4], sep='\n  ', flush=True)
    # A vCPU woken only by its own timer (no post) is never ended: a timer vector, and an illegal timer vector whose
    # expiry raises the LVT error vector (the second review's repro); with the error entry's vector illegal too, the expiry
    # raises nothing and the HLT can never wake: the driver ends it (`halted`, RIP after the HLT).
    w = lambda msr, v: f'mov ecx, {msr:#x}\nmov eax, {v:#x}\nxor edx, edx\nwrmsr\n'
    head = 'mov ecx, 0x1b\nrdmsr\nor eax, 0xc00\nwrmsr\n' + w(0x80f, 0x1ff)
    for name, error, timer, want in (('selfwake-timer', 0x10060, 0x60, 0x60), ('selfwake-illegal-timer-via-error', 0x60, 3, 0x60),
                                     ('selfwake-none', 0x5, 3, None)):
        pre = head + w(0x837, error) + w(0x832, timer) + w(0x83e, 0xb) + w(0x838, 2_400_000)
        code = ref.assemble(pre + 'hlt\nmov ebx, 1\ncmp r11, r11')
        after = BASE + len(ref.assemble(pre + 'hlt'))
        text = f'cpl 0\nif 1\nrip {BASE:#x}\ncode {code.hex()}\n'
        for limit in (None, 1):
            rc, out, err = driver(a.host, a.runtime, a.fexc, text, a.out / 'work' / f"{name}-{limit or 'd'}", [limit] if limit else [], timeout=120, launch=a.launch)
            if rc:
                problems = [f'driver exit {rc}: {err.strip()[-300:]}']
            elif want is None:
                ok = out['stop'] == 'resident' and out['reason'].startswith('halted') and smp.num(out['rip']) == after
                problems = [] if ok else [f"{out['stop']} {out['reason']} at {out['rip']}"]
            else:
                f = [smp.num(x) for x in out.get('fault') or []]
                ok = out['stop'] == 'guest_fault' and f[:1] == [want] and f[3:] == [after]
                problems = [] if ok else [f"{out['stop']} {out['reason']} {out.get('fault')} (want vector {want:#x} at {after:#x})"]
            report.append({'name': name, 'max_block': limit, 'problems': problems})
            failures += [f'{name} (max-block {limit}): {p}' for p in problems]
            print(f"{name} max-block {limit}: {'FAIL' if problems else 'ok'}", *problems, sep='\n  ', flush=True)
    return failures


COSTS = {
    # name: (set-up, loop body); r8 counts the iterations; CPL 0, 1 vCPU, the APIC software enabled.
    'xapic-eoi': ('xor eax, eax\n', 'movabs dword ptr [0xfee000b0], eax'),
    'xapic-tpr': ('xor eax, eax\n', 'movabs dword ptr [0xfee00080], eax'),
    'xapic-read': ('', 'movabs eax, dword ptr [0xfee00030]'),
    'x2apic-eoi': ('mov ecx, 0x1b\nrdmsr\nor eax, 0xc00\nwrmsr\nmov ecx, 0x80b\nxor eax, eax\nxor edx, edx\n', 'wrmsr'),
    'x2apic-tpr': ('mov ecx, 0x1b\nrdmsr\nor eax, 0xc00\nwrmsr\nmov ecx, 0x808\nxor eax, eax\nxor edx, edx\n', 'wrmsr'),
    'nop': ('', 'nop'),
}


def cmd_cost(a, report, n=100_000, reps=3):
    """Microseconds per loop iteration of one APIC access, as the slope (t(2N) - t(N)) / N of the driver's wall time
    (start-up and translations fall into the intercept), median of `reps`; each run must reach its end."""
    import statistics, time
    failures = []
    for name, (setup, body) in COSTS.items():
        code = ref.assemble(setup + f'1: {body}\ndec r8\njnz 1b\ncmp r11, r11')
        times = {n: [], 2 * n: []}
        for rep in range(reps + 1):
            for k in (n, 2 * n):
                gpr = 'gpr ' + ' '.join(['0'] * 4 + ['0x201000'] + ['0'] * 3 + [hex(k)] + ['0'] * 7)
                text = f'cpl 0\nif 0\nsvr 0x1ff\nrip {BASE:#x}\nregion 0x200000 0x1000\n{gpr}\nmmio 0xfee00000 0xfee00000 unassigned\ncode {code.hex()}\n'
                t0 = time.perf_counter()
                rc, out, err = driver(a.host, a.runtime, a.fexc, text, a.out / 'cost' / f'{name}-{k}', [], timeout=600, sets=launch.sets({'debug.run.watchdog': 600}), launch=a.launch)
                dt = time.perf_counter() - t0
                if rc or out['stop'] != 'reached':
                    failures.append(f"cost {name} n={k}: {err[-200:] if rc else (out['stop'], out['reason'])}")
                elif rep:
                    times[k].append(dt)
        if times[n] and times[2 * n]:
            us = (statistics.median(times[2 * n]) - statistics.median(times[n])) / n * 1e6
            report.append({'name': name, 'us_per_iteration': round(us, 3)})
            print(f'{name}: {us:.3f} us per iteration', flush=True)
    return failures


# ---- natemu-only driver cases -------------------------------------------------------------------------------------
BASE = 0x110000
X2_ON = 'mov ecx, 0x1b\nrdmsr\nor eax, 0xc00\nwrmsr\n'
SVR_ON = 'mov ecx, 0x80f\nmov eax, 0x1ff\nxor edx, edx\nwrmsr\n'


def mmio_ld(off, reg='eax'): return f'movabs {reg}, dword ptr [{0xfee00000 + off:#x}]\n' if reg == 'eax' else ''
def mmio_st(off): return f'movabs dword ptr [{0xfee00000 + off:#x}], eax\n'


def cases():
    def reached(**want):
        def check(out):
            g = {r: smp.num(out['gpr'][smp.REGS.index(r)]) for r in want}
            return [] if out['stop'] == 'reached' and g == want else [f"{out['stop']} {out['reason']} at {out['rip']} {({k: hex(v) for k, v in g.items()})} want {({k: hex(v) for k, v in want.items()})}"]
        return check

    def stopped(reason, at, status=None):
        def check(out):
            ok = out['stop'] == 'resident' and out['reason'].startswith(reason) and smp.num(out['rip']) == at
            if status: ok = ok and out.get('mmio', {}).get('status') == status
            return [] if ok else [f"{out['stop']} {out['reason']} at {out['rip']} mmio {out.get('mmio')} (want {reason} {status or ''} at {at:#x})"]
        return check
    out = []
    apic_page = 'mmio 0xfee00000 0xfee00000 unassigned\n'

    def case(name, text, check, extra=apic_page, svr=None):
        code = ref.assemble(text + 'cmp r11, r11')
        out.append((name, f'cpl 0\nrip {BASE:#x}\n' + (f'svr {svr:#x}\n' if svr else '') + extra + f'code {code.hex()}\n', check))

    def at(text):
        return BASE + len(ref.assemble(text)) if text else BASE
    # xAPIC MMIO: a 32-bit read of the version, and narrower reads inside its 4 bytes (Windows compares the version's low
    # byte, `cmp byte ptr [r11 + 0x30], 0x1f`); wider or misplaced reads and narrow writes are refused (11.4.1) as the
    # device's (state at the instruction); the APIC disabled through IA32_APIC_BASE leaves the page to no device:
    # unassigned, so a read gives all-ones (L3's rule).
    case('xapic-version', mmio_ld(0x30) + 'mov ebx, eax\n', reached(rbx=0x50014))
    case('xapic-byte', 'xor eax, eax\nmovabs al, byte ptr [0xfee00030]\n', reached(rax=0x14))
    case('xapic-byte-2', 'xor eax, eax\nmovabs al, byte ptr [0xfee00032]\n', reached(rax=0x5))
    case('xapic-word', 'xor eax, eax\nmovabs ax, word ptr [0xfee00030]\n', reached(rax=0x14))
    case('xapic-word-2', 'xor eax, eax\nmovabs ax, word ptr [0xfee00032]\n', reached(rax=0x5))
    case('xapic-byte-cmp', 'mov r11d, 0xfee00000\nxor ebx, ebx\ncmp byte ptr [r11 + 0x30], 0x1f\nsetb bl\n'
         'cmp byte ptr [r11 + 0x30], 0x14\nsete bh\n', reached(rbx=0x101))
    case('xapic-byte-hole', 'nop\nmovabs al, byte ptr [0xfee00034]\n', stopped('unsupported_mmio', BASE + 1, 'device'))
    case('xapic-word-crossing', 'nop\nmovabs ax, word ptr [0xfee00033]\n', stopped('unsupported_mmio', BASE + 1, 'device'))
    case('xapic-byte-write', 'nop\nmovabs byte ptr [0xfee00080], al\n', stopped('unsupported_mmio', BASE + 1, 'device'))
    case('xapic-qword', 'nop\nmovabs rax, qword ptr [0xfee00030]\n', stopped('unsupported_mmio', BASE + 1, 'device'))
    case('xapic-misaligned', 'nop\nmovabs eax, dword ptr [0xfee00034]\n', stopped('unsupported_mmio', BASE + 1, 'device'))
    off = 'mov ecx, 0x1b\nrdmsr\nand eax, 0xfffff7ff\nwrmsr\n'
    case('xapic-disabled', off + 'movabs eax, dword ptr [0xfee00030]\n', reached(rax=0xffffffff))
    # Re-enabled after a disable: every register at reset (SVR 0xff, LVT masked, TPR 0, LDR 0, DFR all ones).
    on = 'mov ecx, 0x1b\nrdmsr\nor eax, 0x800\nwrmsr\n'
    setup = 'mov eax, 0x40\n' + mmio_st(0x80) + 'mov eax, 0x1ff\n' + mmio_st(0xf0) + 'mov eax, 0x20033\n' + mmio_st(0x320) + 'mov eax, 0x5000000\n' + mmio_st(0xd0)
    reads = mmio_ld(0xf0) + 'mov ebx, eax\n' + mmio_ld(0x320) + 'mov esi, eax\n' + mmio_ld(0x80) + 'mov edi, eax\n' + mmio_ld(0xd0) + 'mov r8d, eax\n' + mmio_ld(0xe0) + 'mov r9d, eax\nmov r10, cr8\n'
    case('xapic-reenable-resets', setup + off + on + reads, reached(rbx=0xff, rsi=0x10000, rdi=0, r8=0, r9=0xffffffff, r10=0))
    # Relocation: onto a device page the APIC answers there; onto guest RAM it stops (the resident cannot overlay RAM).
    reloc = 'mov ecx, 0x1b\nrdmsr\nmov eax, 0xfed00900\nwrmsr\nmovabs eax, dword ptr [0xfed00030]\nmov ebx, eax\n'
    case('relocate-device', reloc, reached(rbx=0x50014), extra='mmio 0xfed00000 0xfed00000 unassigned\n')
    ram = 'mov ecx, 0x1b\nrdmsr\nmov eax, 0x200900\nnop\n'
    case('relocate-ram', ram + 'wrmsr\n', stopped('unsupported_system', at(ram)))
    # INIT and start-up (M2 Part 2) to APIC ID 1, absent at one vCPU: no CPU is selected, so nothing happens and the next
    # instruction runs (they stopped `unsupported_system` before INIT and SIPI were built); a SIPI to self finds the
    # sender neither INIT-pending nor waiting (discarded); INIT to self restarts the BSP at the reset vector, where the
    # boot-time interpreter runs: its fetch at FFFF_FFF0H finds no firmware there (not guest RAM: the typed stop
    # `interp_memory`, the reset state, RIP FFF0H). SMI: a typed stop before any effect; INIT level de-assert: no effect.
    for name, low in (('init', 0x4500), ('startup', 0x4608), ('startup-self', 0x44608)):
        case(f'ipi-{name}', X2_ON + SVR_ON + f'mov ecx, 0x830\nmov eax, {low:#x}\nmov edx, 1\nwrmsr\nmov ebx, 1\n', reached(rbx=1))
    case('ipi-init-self', X2_ON + SVR_ON + 'mov ecx, 0x830\nmov eax, 0x44500\nxor edx, edx\nwrmsr\nmov ebx, 1\n',
         stopped('interp_memory', 0xfff0))
    pre = X2_ON + SVR_ON + 'mov ecx, 0x830\nmov eax, 0x4200\nmov edx, 1\n'
    case('ipi-smi', pre + 'wrmsr\n', stopped('unsupported_system', at(pre)))
    case('ipi-init-deassert', X2_ON + SVR_ON + 'mov ecx, 0x830\nmov eax, 0xc8500\nxor edx, edx\nwrmsr\nmov ebx, 1\n', reached(rbx=1))
    xpre = 'mov eax, 0x1000000\n' + mmio_st(0x310) + 'mov eax, 0x4500\n'
    case('ipi-init-xapic', xpre + mmio_st(0x300) + 'mov ebx, 1\n', reached(rbx=1), svr=0x1ff)
    # Illegal vectors (11.5.3): a fixed IPI or SELF IPI with vector 0..15 sets "send illegal vector" (bit 5) and sends
    # nothing; an LVT timer vector 3 expiring sets "receive illegal vector" (bit 6). The ESR shows them after a write.
    esr = 'mov ecx, 0x828\nxor eax, eax\nxor edx, edx\nwrmsr\nrdmsr\n'
    irr0 = 'mov ecx, 0x820\nrdmsr\nmov r9d, eax\n'
    case('esr-send-illegal', X2_ON + SVR_ON + 'mov ecx, 0x830\nmov eax, 0x5\nxor edx, edx\nwrmsr\n' + irr0 + esr + 'mov ebx, eax\n' + esr + 'mov esi, eax\n', reached(rbx=0x20, rsi=0, r9=0))
    case('esr-self-illegal', X2_ON + SVR_ON + 'mov ecx, 0x83f\nmov eax, 3\nxor edx, edx\nwrmsr\n' + esr + 'mov ebx, eax\n', reached(rbx=0x20))
    timer3 = 'mov ecx, 0x832\nmov eax, 3\nxor edx, edx\nwrmsr\nmov ecx, 0x83e\nmov eax, 0xb\nwrmsr\nmov ecx, 0x838\nmov eax, 24\nwrmsr\n'
    wait = 'mov r8d, 2000000\n1: pause\ndec r8d\njnz 1b\n'
    case('esr-timer-illegal', X2_ON + SVR_ON + timer3 + wait + esr + 'mov ebx, eax\n' + irr0, reached(rbx=0x40, r9=0))
    # The ESR is latched by a write: an error shows only after the next write.
    case('esr-latch', X2_ON + SVR_ON + 'mov ecx, 0x83f\nmov eax, 3\nxor edx, edx\nwrmsr\nmov ecx, 0x828\nrdmsr\nmov ebx, eax\n' + esr + 'mov esi, eax\n', reached(rbx=0, rsi=0x20))
    # Unimplemented xAPIC offsets: an illegal register access (bit 7), read as 0; APR/RRD read 0 without one.
    case('xapic-illegal-register', 'mov eax, 1\n' + mmio_st(0x40) + mmio_ld(0x50) + 'mov esi, eax\n' + mmio_ld(0x90) + 'mov edi, eax\n' +
         'xor eax, eax\n' + mmio_st(0x280) + mmio_ld(0x280) + 'mov ebx, eax\n', reached(rbx=0x80, rsi=0, rdi=0), svr=0x1ff)
    # Read-only xAPIC registers ignore writes (ID, version, PPR, ISR, IRR, current count).
    ro = ''.join(f'mov eax, 0xffffffff\n' + mmio_st(o) for o in (0x20, 0x30, 0xa0, 0x100, 0x200, 0x390))
    case('xapic-readonly', ro + mmio_ld(0x20) + 'mov ebx, eax\n' + mmio_ld(0x30) + 'mov esi, eax\n' + mmio_ld(0xa0) + 'mov edi, eax\n' + mmio_ld(0x100) + 'mov r8d, eax\n'
         + mmio_ld(0x200) + 'mov r9d, eax\n' + mmio_ld(0x390) + 'mov r10d, eax\n', reached(rbx=0, rsi=0x50014, rdi=0, r8=0, r9=0, r10=0), svr=0x1ff)
    # Software disabled (SVR bit 8 clear, the reset state): a self IPI is not accepted; LVT writes stay masked.
    case('svr-disabled', X2_ON + 'mov ecx, 0x83f\nmov eax, 0x40\nxor edx, edx\nwrmsr\nmov ecx, 0x822\nrdmsr\nmov ebx, eax\n'
         'mov ecx, 0x832\nmov eax, 0x40\nwrmsr\nrdmsr\nmov esi, eax\n' + SVR_ON + 'mov ecx, 0x832\nmov eax, 0x40\nwrmsr\nrdmsr\nmov edi, eax\n', reached(rbx=0, rsi=0x10040, rdi=0x40))
    # Disabling through SVR masks every LVT entry.
    case('svr-disable-masks', X2_ON + SVR_ON + 'mov ecx, 0x835\nmov eax, 0x700\nxor edx, edx\nwrmsr\nmov ecx, 0x80f\nmov eax, 0xff\nwrmsr\nmov ecx, 0x835\nrdmsr\nmov ebx, eax\n', reached(rbx=0x10700))
    # x2APIC MSRs in xAPIC mode, and xAPIC's page in x2APIC mode (no APIC there: unassigned, all-ones by L3's rule).
    case('x2-msr-in-xapic', 'nop\nmov ecx, 0x803\nrdmsr\n', lambda o: [] if o['stop'] == 'guest_fault' and [smp.num(x) for x in o['fault']] == [13, 0, 0, BASE + 6] else [f"{o['stop']} {o['reason']} {o.get('fault')}"])
    # Reuse one RDMSR for all eight empty ISR words (ECX selects, high RCX ignored)
    # and then IA32_APIC_BASE, which must have the x2APIC enable bit set.
    # Disable the APIC and revisit that decode: #GP(0) at RDMSR with both outputs untouched.
    isr = X2_ON + 'xor r8d, r8d\nmov rcx, 0x100000810\n1: mov rax, -1\nmov rdx, -1\n'
    isr_rip = at(isr)

    def isr_fault(o):
        fault = [smp.num(x) for x in o['fault']]
        regs = [smp.num(o['gpr'][i]) for i in (0, 1, 2, 8)]
        ok = (o['stop'] == 'guest_fault' and fault == [13, 0, 0, isr_rip]
              and regs == [0xffffffffffffffff, 0x100000814, 0xffffffffffffffff, 8])
        return [] if ok else [f"{o['stop']} fault {fault}, RAX RCX RDX R8 {list(map(hex, regs))}"]

    case('x2-isr-mode-change', isr + 'rdmsr\ncmp ecx, 0x1b\nje 2f\nor rax, rdx\njnz 3f\n'
         'inc r8d\ninc rcx\ncmp r8d, 8\njb 1b\nja 3f\nmov ecx, 0x1b\njmp 1b\n'
         '2: test eax, 0x400\njz 3f\nand eax, 0xfffff3ff\nwrmsr\nmov rcx, 0x100000814\njmp 1b\n3:\n', isr_fault)
    case('xapic-page-in-x2', X2_ON + 'movabs eax, dword ptr [0xfee00030]\n', reached(rax=0xffffffff))
    # Timer register writes while it counts (11.5.4): a one-shot count that reached 0 (masked) stays 0 with no expiry when
    # the LVT switches to periodic and unmasks; a divide change keeps the current count (counting on at the new rate).
    lvt = lambda v: f'mov ecx, 0x832\nmov eax, {v:#x}\nxor edx, edx\nwrmsr\n'
    start = 'mov ecx, 0x83e\nmov eax, 0xb\nxor edx, edx\nwrmsr\nmov ecx, 0x838\nmov eax, {n}\nwrmsr\n'
    ccr = 'mov ecx, 0x839\nrdmsr\n'
    case('timer-spent-oneshot-to-periodic', X2_ON + SVR_ON + lvt(0x10040) + start.format(n=24) + wait + lvt(0x20040) + wait + ccr + 'mov ebx, eax\n'
         'mov ecx, 0x822\nrdmsr\nmov esi, eax\n', reached(rbx=0, rsi=0))

    def continuous(out):
        g = lambda r: smp.num(out['gpr'][smp.REGS.index(r)])
        c1, c2, c3 = g('rbx'), g('rsi'), g('rdi')
        ok = out['stop'] == 'reached' and 23_000_000 < c2 <= c1 and c1 - c2 < 100_000 and c2 - c3 < 1000
        return [] if ok else [f"{out['stop']} {out['reason']} counts {c1}, {c2} (after /1 -> /128), {c3} (later)"]
    case('timer-divide-keeps-count', X2_ON + SVR_ON + lvt(0x10040) + start.format(n=24_000_000) + ccr + 'mov ebx, eax\n'
         'mov ecx, 0x83e\nmov eax, 0xa\nxor edx, edx\nwrmsr\n' + ccr + 'mov esi, eax\nmov r8d, 20000\n2: pause\ndec r8d\njnz 2b\n' + ccr + 'mov edi, eax\n', continuous)
    # CR8 <-> TPR across both access paths.
    case('cr8-tpr-xapic', 'mov eax, 0x9c\n' + mmio_st(0x80) + 'mov rbx, cr8\nmov eax, 3\nmov cr8, rax\n' + mmio_ld(0x80) + 'mov esi, eax\n' + mmio_ld(0xa0) + 'mov edi, eax\n',
         reached(rbx=9, rsi=0x30, rdi=0x30), svr=0x1ff)
    return out


def cmd_cases(a, report):
    failures = []
    for name, text, check in cases():
        for limit in (None, 1):
            rc, out, err = driver(a.host, a.runtime, a.fexc, text, a.out / 'work' / f"{name}-{limit or 'd'}", [limit] if limit else [], timeout=120, launch=a.launch)
            problems = check(out) if rc == 0 else [f'driver exit {rc}: {err.strip()[-300:]}']
            report.append({'name': name, 'max_block': limit, 'problems': problems})
            failures += [f'{name} (max-block {limit}): {p}' for p in problems]
            print(f"{name} max-block {limit}: {'ok' if not problems else 'FAIL'} {problems}", flush=True)
    return failures


# ---- the framework's driver (docs/dev/testing.md, "A test driver") ------------------------------------------------------
MODES = {'qemu': cmd_qemu, 'ipi': cmd_ipi, 'timers': cmd_timers, 'stress': cmd_stress, 'halt': cmd_halt,
         'shared-flush-private': cmd_flush_peers, 'cases': cmd_cases, 'cost': cmd_cost}


def check_names(mode, stress_iterations):
    """The checks of one mode: the names its `cmd_*` reports, through the same results mapping (`cost` reports no result:
    one check, its failures)."""
    if mode == 'cost': return ('cost',)
    blocks = (None, 1)
    if mode == 'shared-flush-private':
        report = [{'name': f'shared-flush-private@{n}-{limit}'} for n in (2, 4) for limit in ('default', 'one')]
        report += [{'name': n} for n in ('active-peers', 'host-flush-window', 'init-repark')]
    else:
        if mode == 'qemu': names = [prog['name'] for prog, _ in qemu_programs()]
        elif mode == 'ipi': names = [apic.ipi_x_program(n)[0]['name'] for n in (2, 4)]
        elif mode == 'timers': names = [apic.timer_program(name, m)[0]['name'] for name in apic.TIMERS for m in ('x2', 'x')]
        elif mode == 'stress': names = [apic.stress_program(n, m, stress_iterations)[0]['name'] for n, m in ((4, 'x2'), (4, 'x'), (2, 'x2'))]
        elif mode == 'halt':
            names = [apic.pingpong_program(n)[0]['name'] for n in (2, 4)] + ['selfwake-timer', 'selfwake-illegal-timer-via-error', 'selfwake-none']
        else: names = [c[0] for c in cases()]
        if mode == 'qemu': report = [{'name': n, 'runs': [{'max_block': limit} for limit in blocks]} for n in names]
        else: report = [{'name': n, 'max_block': limit} for n in names for limit in blocks]
    return tuple(r['name'] for r in tkr.from_failures(tkr.program_cases(mode, report), []).rows)


class X3(drivers.Driver):
    @dataclass
    class Params:
        only: str = 'qemu,ipi,timers,stress,halt,cases'     # the modes, each one group
        stress_iterations: int = 2000

    def groups(self, ctx, case):
        for mode in MODES:
            if mode in case.params.only.split(','): yield drivers.Group(mode, checks=check_names(mode, case.params.stress_iterations))

    def run(self, ctx, case, group):
        a = types.SimpleNamespace(out=ctx.out, fexc=ctx.need('fexc'), launch=ctx.launch_file, stress_iterations=case.params.stress_iterations)
        a.host, a.runtime = drivers.build('natemu')
        if group.name == 'shared-flush-private': a.hooks_host, a.hooks_runtime = drivers.build('hooks')
        report = []
        failures = MODES[group.name](a, report)
        if group.name == 'cost':
            ctx.check(drivers.Check('cost', 'fail' if failures else 'match', failures))
            return
        for r in tkr.from_failures(tkr.program_cases(group.name, report), failures).rows:
            ctx.check(drivers.Check(r['name'], r['outcome'], r['diffs']))
