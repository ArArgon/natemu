#!/usr/bin/env python3
"""L4b checks: the PIT and port 61H, the RTC, the ACPI PM block (PM1, PM timer, SCI), S5 and the reset register
(boot-features plan, L4b; programs in tools/bench/smp/timers.py).

One check per program, `PART/PROGRAM`. The parts:

- `qemu` (the name kept from when pinned QEMU ran these programs too; natemu only now): natemu at block sizes default
  and 1, one CPU in x2APIC mode: the PIT (read-back status and count latches, access modes, a latch held across a second latch
  command, port 61H's gate, data, refresh toggle and OUT2, Linux's `pit_calibrate_tsc` and `quick_pit_calibrate`, IRQ0 at
  the mode 2 rate through I/O APIC pin 2, Linux's PIT-disable sequence), the RTC (70H, A-D, SET, rollover into 2000,
  UIP, binary and 12-hour formats, 37H, CMOS RAM, periodic / update-ended / alarm IRQ 8), the PM block (SCI_EN, PM1_EN
  read-back, PM1_STS write-1-to-clear, the PM timer, the PM timer's SCI on pin 9, level) and S5 (natemu stops
  `poweroff`). DATA slots 0-63 (values that do not depend on timing) are judged by the model (`timers.check_*`), and a
  slot the model does not name must be 0 (no program writes it); natemu's raw TSC/count samples by the exact model (PIT edges,
  PM ticks and TSC all from V): IRQ0 deliveries never before their edge and at most 2 ms late, `pit_calibrate_tsc`'s
  10 ms window, `quick_pit_calibrate`'s kHz within 500 ppm of 1 GHz when it succeeds, PM ticks within one of the rate.
- `halt`: the halted rule with the PIT as an asynchronous source (its busy guard while a transition is scheduled): a
  vCPU halted on a 55 ms one-shot reaches its end when pin 2 is unmasked, and is ended `halted` when it is masked.
- `stress`: IRQ 0 (~1 kHz) and IRQ 8 (1024 Hz) broadcast to every CPU at 1, 2, 4 CPUs, each HLTing until it took 200
  of each: every CPU reaches its end with both counts, and no IRQ 0 is lost once the code is warm (between a CPU's 50th
  and last deliveries as many PIT periods as deliveries, within one).
- `cases` (natemu only): S5 and the reset register as typed stops, other reset values and SLP_TYP refused or ignored,
  SCI_EN read-only, TMR_STS clear until the first toggle, a 32-bit PM1 access.
- `clocks` (natemu only): over 10 s (400 samples 25 ms apart) the PM timer, the PIT (channel 2, mode 2, unwrapped),
  the LAPIC timer's count and the RTC's seconds agree with the TSC within one tick of each (`timers.check_clocks`)."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import functools, pathlib, sys
from fractions import Fraction

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path[:0] = [str(ROOT / 'tools'), str(ROOT / 'tools' / 'reference'), str(ROOT / 'tools' / 'bench' / 'smp')]
import smp, apic, timers, ref  # noqa: E402
from testkit import program_harness  # noqa: E402
from testkit.driver import Check, Driver, Group, Run  # noqa: E402
from vcpu_run import MODES, described, ended, natemu_memory, programs  # noqa: E402
import asmcache  # noqa: E402
asmcache.install(ref)      # clang runs once per distinct text (tests/lib/asmcache.py)

CHECKS = {'l4b-pit': timers.check_pit, 'l4b-rtc': timers.check_rtc, 'l4b-pm': timers.check_pm, 'l4b-more': timers.check_more}
NAMED = {'l4b-pit': timers.PIT_WANT, 'l4b-rtc': timers.RTC_WANT, 'l4b-pm': timers.PM_WANT, 'l4b-more': timers.MORE_WANT}


# l4b-pit's k16: whether quick_pit_calibrate succeeded, which depends on timing (check_pit judges its kHz when it does).
TIMED = {'l4b-pit': {16}}


def unnamed_slots(name, mem):
    """The DATA slots below timers.RAW the model does not name: no program writes one, so each must be 0."""
    return [f'k{k}: {v:#x}, no program writes it' for k in range(timers.RAW)
            if k not in NAMED[name] and k not in TIMED.get(name, ()) and (v := mem.read(apic.DATA(0) + 8 * k))]


def check_qemu(prog, results):
    label, check = prog['name'], CHECKS[prog['name'].split('-x')[0]]
    problems = []
    summaries = {}
    for limit in MODES:
        out, p = ended(prog, results[f"{label}-{limit or 'd'}"])
        if out is not None:
            mem = natemu_memory(out)
            p2, summaries[limit or 'default'] = check(mem, True)
            p += p2
            p += unnamed_slots(label.split('-x')[0], mem)
        problems += [f'max-block {limit}: {x}' for x in p]
    return problems, summaries


def check_s5(prog, result):
    # S5 (SLP_TYP 0 with SLP_EN: a power-off, ACPI 4.7.2.6): natemu stops `poweroff` at the OUT.
    out, problems = ended(prog, result, reached=False)
    if out is not None and out['cpus'][0]['stop'] != 'poweroff':
        problems.append(f"natemu: {out['cpus'][0]['stop']} {out['cpus'][0]['reason']}")
    return problems


def check_halt(prog, result, unmasked):
    out, problems = ended(prog, result, reached=unmasked)
    if out is not None and not unmasked:
        c = out['cpus'][0]
        if not (c['stop'] == 'resident' and 'halted' in c['reason']):
            problems.append(f"cpu0 {c['stop']} {c['reason']}, expected ended halted")
    return problems


STRESS_K = 200


def check_stress(prog, result):
    n, k = prog['ncpu'], STRESS_K
    out, problems = ended(prog, result)
    counts = []
    if out is not None:
        mem = natemu_memory(out)
        for i in range(n):
            c = (mem.read(apic.DATA(i)), mem.read(apic.DATA(i) + 8))
            counts.append(c)
            if c[0] < k or c[1] < k:
                problems.append(f'cpu{i}: IRQ0, IRQ8 counts {c} < {k}')
            # IRQ 0's rising edges between the CPU's WARM-th and last deliveries (warm code): one per delivery, within
            # one for the handlers' delivery latencies; more would be merged ones (lost: with the PIT's default policy,
            # reinject, a merged one is delivered later, so the count still matches).
            span = Fraction(mem.read(apic.DATA(i) + 0x10) - mem.read(apic.DATA(i) + 0x20)) * timers.PIT_HZ / (1193 * timers.NS)
            if abs(span - (c[0] - timers.WARM)) > 1:
                problems.append(f'cpu{i}: {float(span):.2f} IRQ0 periods between its deliveries {timers.WARM} and {c[0]} (merged ones)')
    return problems, counts


BASE = 0x110000
def ow(port, v): return f'mov edx, {port:#x}\nmov eax, {v:#x}\nout dx, ax\n'
def ob(port, v): return f'mov edx, {port:#x}\nmov al, {v:#x}\nout dx, al\n'
def iw(port, reg): return f'mov edx, {port:#x}\nxor eax, eax\nin ax, dx\nmov {reg}, rax\n'


PIC_INIT = ob(0x20, 0x11) + ob(0x21, 0x20) + ob(0x21, 0x04) + ob(0x21, 0x01) + ob(0x21, 0xff)
TSC = 'rdtsc\nshl rdx, 32\nor rax, rdx\n'
FROZEN = (ob(0x43, 0x36) + 'mov edx, 0x40\nmov al, 6\nout dx, al\nmov al, 0\nout dx, al\nmov r12d, 20000\nxor r15d, r15d\nfz_trial:\n' +
          PIC_INIT + TSC + 'mov rbx, rax\nadd rbx, 100000\nfz_spin:\npause\n' + TSC + 'cmp rax, rbx\njb fz_spin\n' + ob(0x20, 0x0a) +
          'in al, dx\ntest al, 1\njnz fz_good\ninc r15d\nfz_good:\ndec r12d\njnz fz_trial\nmov rbx, r15\n')


def cases():
    """(name, asm, check(out)) of natemu-only cases."""
    def stop(kind, at_end=False):
        def check(out):
            return [] if out['stop'] == kind else [f"{out['stop']} {out['reason']} (expected {kind})"]
        return check
    def regs(**want):
        def check(out):
            g = {r: smp.num(out['gpr'][smp.REGS.index(r)]) for r in want}
            return [] if out['stop'] == 'reached' and g == want else [f"{out['stop']} {out['reason']} {({k: hex(v) for k, v in g.items()})} want {({k: hex(v) for k, v in want.items()})}"]
        return check
    def unsupported(out):
        return [] if out['stop'] == 'resident' and 'unsupported_port' in out['reason'] else [f"{out['stop']} {out['reason']} (expected unsupported_port)"]
    def committed_power(kind, asm, repeat=False):
        # S5/reset complete the triggering instruction, or exactly one REP element, before drain.
        length = len(ref.assemble(asm))
        def check(out):
            errors = stop(kind)(out)
            expected = BASE + length - (3 if repeat else 0)  # F3 66 6F: REP OUTSW
            if smp.num(out['rip']) != expected: errors.append(f"power RIP {out['rip']} != {expected:#x}")
            if repeat:
                for reg, want in [('rsi', 0x200002), ('rcx', 1)]:
                    if smp.num(out['gpr'][smp.REGS.index(reg)]) != want: errors.append(f"power {reg} did not commit one element")
            return errors
        return check
    s5 = ow(0xb004, 0x2001)
    rep_s5 = 'mov esi, 0x200000\nmov word ptr [rsi], 0x2001\nmov ecx, 2\nmov edx, 0xb004\nrep outsw\n'
    return [
        ('s5', s5, committed_power('poweroff', s5)),
        ('s5-rep-element', rep_s5, committed_power('poweroff', rep_s5, True)),
        ('s5-high-byte', ob(0xb005, 0x20), stop('poweroff')),
        ('reset', ob(0xb040, 6), stop('reset')),
        ('reset-other-values', ob(0xb040, 5) + ob(0xb040, 0) + ob(0xb040, 0xff) + 'mov edx, 0xb040\nxor eax, eax\nin al, dx\nmov rbx, rax\n', regs(rbx=0)),
        ('sleep-type-1-refused', ow(0xb004, 0x2401), unsupported),
        ('sci-en-read-only', ow(0xb004, 0x0000) + iw(0xb004, 'rbx') + ow(0xb004, 0x1c00) + iw(0xb004, 'rcx'), regs(rbx=1, rcx=0x1c01)),
        ('tmr-sts-clear-at-start', iw(0xb000, 'rbx'), regs(rbx=0)),
        ('pm1-dword', 'mov edx, 0xb000\nmov eax, 0x05210000\nout dx, eax\nxor eax, eax\nin eax, dx\nmov rbx, rax\n', regs(rbx=0x05210000)),
        ('pm-timer-write-ignored', 'mov edx, 0xb008\nin eax, dx\nmov ebx, eax\nmov eax, 0\nout dx, eax\nin eax, dx\nsub eax, ebx\nmov rcx, rax\n'
         'and ecx, 0xffffff\nxor esi, esi\ncmp ecx, 0x100000\nsetb sil\n', regs(rsi=1)),
        # The review's probe: a running PIT (mode 3, count 6: a change every 3 PIT ticks), never accessed again; in each
        # of 20,000 windows of 100 us the PIC's IRR must hold IRQ 0's rising edge (rbx = windows without one).
        ('frozen', FROZEN, regs(rbx=0)),
        ('pit-reset-idle', 'mov edx, 0x43\nmov al, 0xe2\nout dx, al\nmov edx, 0x40\nxor eax, eax\nin al, dx\nmov rbx, rax\n', regs(rbx=0x86)),
    ]


def modes67_problems(mem):
    """l4b-modes67's DATA words: IRQ 0 deliveries in modes 6 and 7, then the channel's status in each (OUT masked off by the
    program). Returns (problems, summary)."""
    got = [mem.read(apic.DATA(0) + 8 * k) for k in range(4)]
    ok = got[0] >= 15 and got[1] >= 15 and got[2:] == [0x3c, 0x3e]
    return ([] if ok else [f'mode 6, 7: deliveries {got[:2]} (>= 15 each), status {[hex(x) for x in got[2:]]} (0x3c, 0x3e)'],
            {'deliveries': got[:2]})


# PIT modes 6 and 7 against the 8254 datasheet (natemu only), and the lost-tick policies of the PIT, the RTC and
# the LAPIC timer, each run under reinject and discard.
def check_modes67(prog, result):
    out, problems = ended(prog, result)
    summary = None
    if out is not None:
        p, summary = modes67_problems(natemu_memory(out))
        problems += p
    return problems, summary


def check_policy(prog, result, source, policy):
    out, problems = ended(prog, result)
    summary = None
    if out is not None:
        mem = natemu_memory(out)
        got = mem.read(apic.DATA(0))
        total, window = (int(mem.read(apic.DATA(0) + 8 * (timers.RAW + j)) / timers.POLICY_PERIOD_NS[source]) for j in (0, 1))
        summary = {'deliveries': got, 'periods': total, 'periods_with_if': window}
        lo, hi = (total - 2, total + 1) if policy == 'reinject' else (window - 1, window + 2)
        if not lo <= got <= hi:
            problems.append(f'{got} deliveries ({total} periods, {window} with IF = 1): {policy} expects [{lo}, {hi}]')
    return problems, summary


def check_clocks(prog, result):
    out, problems = ended(prog, result)
    summary = None
    if out is not None:
        p, summary = timers.check_clocks(natemu_memory(out))
        problems += p
    return problems, summary


class L4b(Driver):
    @functools.cached_property
    def cases(self):            # the checks are closures: the judge makes them again
        return {name: (asm, check) for name, asm, check in cases()}

    def groups(self, ctx, case):
        for f in (timers.pit_program, timers.rtc_program, timers.pm_program, timers.more_program):
            prog, _ = f()
            label = prog['name']
            yield Group(f'qemu/{label}', runs=tuple(described(prog, f"{label}-{limit or 'd'}", [limit] if limit else []) for limit in MODES), data=('qemu', prog))
        prog, _ = timers.s5_program()
        yield Group(f"qemu/{prog['name']}", runs=(described(prog, prog['name']),), data=('s5', prog))
        for unmasked in (True, False):
            prog, _ = timers.halt_program(unmasked)
            yield Group(f"halt/{prog['name']}", runs=(described(prog, prog['name'], timeout=120),), data=('halt', prog, unmasked))
        for n in (1, 2, 4):
            prog, _ = timers.stress_program(n, STRESS_K)
            yield Group(f"stress/{prog['name']}", runs=(described(prog, prog['name'], timeout=300),), data=('stress', prog))
        for name, (asm, check) in self.cases.items():
            code = ref.assemble(asm + 'cmp r11, r11')
            text = f'cpl 0\nif 0\nrip {BASE:#x}\nregion 0x200000 0x1000\ncode {code.hex()}\n'
            yield Group(f'cases/{name}', runs=(Run(name, text, tuple(program_harness.CODE_SHAPE), deadline=120),), data=('cases', name))
        prog, _ = timers.modes67_program()
        yield Group(f"modes/{prog['name']}", runs=(described(prog, prog['name']),), data=('modes67', prog))
        for source in ('pit', 'rtc', 'lapic'):
            for policy in ('reinject', 'discard'):
                prog, _ = timers.policy_program(source)
                label = f"{prog['name']}-{policy}"
                yield Group(f'modes/{label}', runs=(described(prog, label, ['--lost-ticks', f'{source}={policy}']),), data=('policy', prog, source, policy))
        prog, _ = timers.clocks_program()
        yield Group(f"clocks/{prog['name']}", runs=(described(prog, prog['name'], timeout=300, sets={'debug.run.watchdog': 60}),), data=('clocks', prog))

    def run(self, ctx, case, group):
        for c in self.judge(ctx, case, group, programs(ctx, group.runs)): ctx.check(c)

    def judge(self, ctx, case, group, results):
        part, prog, *more = group.data
        r, note = results[group.runs[0].name], None
        if part == 'qemu': problems, note = check_qemu(prog, results)
        elif part == 's5': problems = check_s5(prog, r)
        elif part == 'halt': problems = check_halt(prog, r, *more)
        elif part == 'stress': problems, note = check_stress(prog, r)
        elif part == 'cases':
            rc, out, err = r.status, r.report, r.stderr
            asm, check = self.cases[prog]
            problems = [f'driver exit {rc}: {err.strip()[-300:]}'] if rc else check(out)
        elif part == 'modes67': problems, note = check_modes67(prog, r)
        elif part == 'policy': problems, note = check_policy(prog, r, *more)
        else: problems, note = check_clocks(prog, r)
        yield Check(group.name, 'fail' if problems else 'match', problems, str(note or ''))
