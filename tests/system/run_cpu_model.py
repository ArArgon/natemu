#!/usr/bin/env python3
"""The presented CPU's machine-check architecture and the MSRs Windows reads without a fault handler, checked inside a guest
against values written from the SDM (tools/models/cpu_profile.json sources.WIN, December 2, 2026), not read from the profile:
a profile entry changed back would fail here.

    tests/system/run_cpu_model.py --launch LAUNCH --fexc FEXC --out DIR [--blocks 0 1] [--mutate --expect-fail]

One vCPU at CPL 0 in 64-bit mode runs a small bare-metal program (run_pcid.py's layout and check snippets: every check
counts in r8, a failed one in r9, the first in r14 (its tag) and r15 (its value's low half); #GP is caught and recorded).
The verdict is the guest's oracle: r9 = 0 and r8 its number of checks. Checked:
- CPUID.1:EDX MCE (bit 7) and MCA (bit 14) set, and every bit of Windows' KiInitializeProcessor mask 789F3FDH (bugcheck 0x5D
  UNSUPPORTED_PROCESSOR without one); CPUID.(7,0):EBX TSC_ADJUST (bit 1) clear; MOV to CR4 setting MCE (bit 6) succeeds
  and reads back (SDM Vol.3 2.5).
- IA32_FEATURE_CONTROL (3AH) reads 1 (Lock set, VMX/SMX/SGX/LMCE enables clear: the virtual firmware's value, as the program
  driver starts every vCPU) and WRMSR of it is #GP(0) for 1, 5 and 0, leaving it 1 (SDM Vol.4 Table 2-2 3AH: a locked
  register). Its power-on value 0 and the unlocked writes are crates/abi cpu.rs's unit test's (a firmware boot).
- IA32_TSC_ADJUST (3BH) reads 0 at reset; a write reads back; SDM Vol.3 17.17.3: TSC - TSC_ADJUST runs on unchanged (within
  60 s at the profile's 1 GHz) across a write of TSC_ADJUST (the TSC moves by the same amount) and a write of the TSC (10H;
  TSC_ADJUST moves), and the TSC after writing it is that value (within 60 s); then, from a non-zero value, a write of 0
  reads 0 with the relation kept.
- IA32_MCG_CAP (179H) reads 0 (no bank, no optional register, SDM Vol.3 15.3.1.1) and WRMSR is #GP(0) (RO).
- IA32_MCG_STATUS (17AH) reads 0; WRMSR of 0 and of 7 (RIPV, EIPV, MCIP) succeeds and reads back; LMCE_S (bit 3, reserved
  without MCG_LMCE_P) and bit 63 are #GP(0) and leave 7 (SDM Vol.3 15.3.1.2); 7 cleared to 0 reads 0.
- What MCG_CAP = 0 leaves absent, RDMSR #GP(0): IA32_MCG_CTL (17BH, MCG_CTL_P clear), IA32_MC0_CTL2 (280H, no CMCI),
  IA32_MC0_CTL (400H) and IA32_MC28_MISC (473H, no bank), IA32_MCG_EXT_CTL (4D0H, MCG_LMCE_P clear).

`--mutate` is the negative control (the family's `-mutated` entry): the program's first check expects a wrong value, and
the control passes only when every check ran and that one alone failed. Writes DIR/cpu-model.json and DIR/results.json; exit status 1 on any failure."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
from testkit import program_harness  # noqa: E402
import argparse, json

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path[:0] = [str(ROOT / 'tools'), str(ROOT / 'tools' / 'reference'), str(ROOT / 'tools' / 'bench' / 'smp')]
import run_slice1_vm as vm  # noqa: E402
import testkit.results as tkr  # noqa: E402
import run_pcid as K  # noqa: E402

GP = 13
WINDOWS_EDX = 0x789F3FD                 # KiInitializeProcessor's CPUID.1:EDX mask (APIC, bit 9, is set while APIC_BASE.EN = 1)
WITHIN = 60 * 1_000_000_000             # 60 s at the profile's TSC rate (CPUID.15H: 1 GHz)
ADJUST, TSC_TO = 1 << 40, 1 << 50       # a TSC_ADJUST write (about 18 minutes of TSC), then a TSC write


FAULTED = 0xfa17_fa17_fa17_fa17          # what `rd` leaves when the RDMSR faulted (no check wants it)


def rd(index):
    """RDMSR `index` into rax (EDX:EAX); FAULTED if it raised #GP (the handler resumes at r10), so a check of the value fails
    instead of the program looping back to an earlier resume point."""
    l = K.U.lab('m')
    return (f'    lea r10, [rel {l}_gp]\n    mov ecx, {index:#x}\n    rdmsr\n    shl rdx, 32\n    or rax, rdx\n    jmp {l}_done\n'
            f'{l}_gp:\n    mov rax, {FAULTED:#x}\n{l}_done:\n')


def wr(index, value):
    """WRMSR; a #GP resumes after it (r10). Inside `Checks.fault`, which sets r10 itself, use `wrmsr_only`."""
    l = K.U.lab('m')
    return f'    lea r10, [rel {l}]\n' + wrmsr_only(index, value) + f'{l}:\n'


def rdmsr_only(index):
    return f'    mov ecx, {index:#x}\n    rdmsr\n'


def wrmsr_only(index, value):
    return f'    mov ecx, {index:#x}\n    mov eax, {value & 0xffffffff:#x}\n    mov edx, {value >> 32:#x}\n    wrmsr\n'


RDTSC = '    rdtsc\n    shl rdx, 32\n    or rax, rdx\n'
def unadjusted():
    """TSC - TSC_ADJUST into rax (rbx a scratch register)."""
    return RDTSC + '    mov rbx, rax\n' + rd(0x3b) + '    sub rbx, rax\n    mov rax, rbx\n'


def below(bound):
    """rax = 1 if rax (unsigned) < `bound`, else 0."""
    return f'    mov rcx, {bound:#x}\n    cmp rax, rcx\n    setb al\n    movzx eax, al\n'


def bit(n):
    return f'    shr eax, {n}\n    and eax, 1\n'


def body(c):
    t = ''
    # CPUID
    leaf1 = '    mov eax, 1\n    xor ecx, ecx\n    cpuid\n    mov eax, edx\n'
    t += c.value(leaf1 + bit(7), [1], 'CPUID.1:EDX.MCE')
    t += c.value(leaf1 + bit(14), [1], 'CPUID.1:EDX.MCA')
    t += c.value(leaf1 + f'    and eax, {WINDOWS_EDX:#x}\n', [WINDOWS_EDX], "CPUID.1:EDX has Windows' mask 789F3FDH")
    t += c.value('    mov eax, 7\n    xor ecx, ecx\n    cpuid\n    mov eax, ebx\n' + bit(1), [0], 'CPUID.(7,0):EBX.TSC_ADJUST clear')
    t += c.fault('    mov rax, cr4\n    mov r13, rax\n    or rax, 0x40\n    mov cr4, rax\n', None, 'MOV CR4 setting MCE')
    t += c.value('    mov rax, cr4\n    and eax, 0x40\n', [0x40], 'CR4.MCE reads back') + '    mov cr4, r13\n'
    # IA32_FEATURE_CONTROL: locked, nothing enabled; a write is #GP(0) and changes nothing.
    t += c.fault(rdmsr_only(0x3a), None, 'RDMSR 3AH (IA32_FEATURE_CONTROL)')
    t += c.value(rd(0x3a), [1], 'IA32_FEATURE_CONTROL = 1 (locked)')
    for v in (1, 5, 0):
        t += c.fault(wrmsr_only(0x3a, v), GP, f'WRMSR 3AH <- {v}: #GP(0) (locked)', error=0)
    t += c.value(rd(0x3a), [1], 'IA32_FEATURE_CONTROL still 1')
    # IA32_TSC_ADJUST: 0 at reset; SDM 17.17.3 couples it to the TSC both ways.
    t += c.fault(rdmsr_only(0x3b), None, 'RDMSR 3BH (IA32_TSC_ADJUST)')
    t += c.value(rd(0x3b), [0], 'IA32_TSC_ADJUST = 0 at reset')
    t += unadjusted() + '    mov r12, rax\n'                                     # TSC - TSC_ADJUST before any write
    t += c.fault(wrmsr_only(0x3b, ADJUST), None, f'WRMSR 3BH <- {ADJUST:#x}')
    t += c.value(rd(0x3b), [ADJUST], 'IA32_TSC_ADJUST reads the value written')
    t += c.value(unadjusted() + '    sub rax, r12\n' + below(WITHIN), [1], 'a TSC_ADJUST write moves the TSC by as much')
    t += c.fault(wrmsr_only(0x10, TSC_TO), None, f'WRMSR 10H (TSC) <- {TSC_TO:#x}')
    t += c.value(RDTSC + f'    mov rcx, {TSC_TO:#x}\n    sub rax, rcx\n' + below(WITHIN), [1], 'the TSC reads the value written')
    t += c.value(unadjusted() + '    sub rax, r12\n' + below(WITHIN), [1], 'a TSC write moves IA32_TSC_ADJUST by as much')
    t += c.value(rd(0x3b) + '    test rax, rax\n    setnz al\n    movzx eax, al\n', [1], 'IA32_TSC_ADJUST not 0 before the clear')
    t += c.fault(wrmsr_only(0x3b, 0), None, 'WRMSR 3BH <- 0')
    t += c.value(rd(0x3b), [0], 'IA32_TSC_ADJUST reads 0 after the clear')
    t += c.value(unadjusted() + '    sub rax, r12\n' + below(WITHIN), [1], 'TSC - TSC_ADJUST unchanged after TSC_ADJUST <- 0')
    # IA32_MCG_CAP: no bank, read-only.
    t += c.fault(rdmsr_only(0x179), None, 'RDMSR 179H (IA32_MCG_CAP)')
    t += c.value(rd(0x179), [0], 'IA32_MCG_CAP = 0')
    t += c.fault(wrmsr_only(0x179, 0), GP, 'WRMSR 179H: #GP(0) (read-only)', error=0)
    # IA32_MCG_STATUS: 0; bits 2:0 writable, the rest reserved.
    t += c.fault(rdmsr_only(0x17a), None, 'RDMSR 17AH (IA32_MCG_STATUS)')
    t += c.value(rd(0x17a), [0], 'IA32_MCG_STATUS = 0')
    for v in (0, 7):
        t += c.fault(wrmsr_only(0x17a, v), None, f'WRMSR 17AH <- {v}')
        t += c.value(rd(0x17a), [v], f'IA32_MCG_STATUS reads {v}')
    for v in (8, 1 << 63):
        t += c.fault(wrmsr_only(0x17a, v), GP, f'WRMSR 17AH <- {v:#x}: #GP(0) (reserved)', error=0)
    t += c.value(rd(0x17a), [7], 'IA32_MCG_STATUS unchanged by the refused writes')
    t += c.fault(wrmsr_only(0x17a, 0), None, 'WRMSR 17AH <- 0 (7 to 0)')
    t += c.value(rd(0x17a), [0], 'IA32_MCG_STATUS reads 0 after the clear')
    # Absent with MCG_CAP = 0.
    for index, name in ((0x17b, 'IA32_MCG_CTL'), (0x280, 'IA32_MC0_CTL2'), (0x400, 'IA32_MC0_CTL'), (0x473, 'IA32_MC28_MISC'),
                        (0x4d0, 'IA32_MCG_EXT_CTL')):
        t += c.fault(rdmsr_only(index), GP, f'RDMSR {index:#x} ({name}): #GP(0), absent', error=0)
    return t


def mutated_judge(c):
    """The negative control's oracle: every check ran and exactly the mutated one (the first) failed. Its finding is that
    failure (non-empty: `--expect-fail` passes); any other outcome (a check not reached, another failing) is no finding, so
    the control fails."""
    def judge(g):
        r = g[0]
        if (r['r8'], r['r9'], r['r14']) == (c.count, 1, 1):
            return [f'cpu0: the mutated check alone failed (1 of {c.count}: #1 {c.tags[1]})']
        print(f"mutated control: {r['r9']} of {r['r8']} checks failed (want 1 of {c.count}), first #{r['r14']} "
              f"{c.tags.get(r['r14'], '?')}", flush=True)
        return []
    return judge


def build(mutate):
    v = 0
    mem, p4, *_ = K.roots(v)
    c = K.Checks(v, mutate)
    judge = mutated_judge(c) if mutate else K.judge_of([c])
    return [dict(tag='msrs', bodies=[K.program(v, p4, body(c))], memory=mem, judge=judge, counters=[])]


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('--fexc', type=pathlib.Path, required=True)
    ap.add_argument('--out', type=pathlib.Path, required=True)
    ap.add_argument('--launch', type=pathlib.Path, required=True, help="the case's launch file (the framework's `{launch}`)")
    ap.add_argument('--blocks', type=int, nargs='+', default=[0, 1], help='block size limits (0: the default)')
    ap.add_argument('--mutate', action='store_true', help='the negative control: the oracle must fail')
    ap.add_argument('--expect-fail', action='store_true', help="with --mutate: pass exactly when every run's oracle failed and nothing else did")
    ap.add_argument('--timeout', type=int, default=300)
    ap.add_argument('--host', type=pathlib.Path)
    ap.add_argument('--runtime', type=pathlib.Path)
    a = ap.parse_args()
    a.out.mkdir(parents=True, exist_ok=True)
    a.slots, a.strict_counters = 8, False          # run_pcid.run_one's settings: its default slots, no counters here
    if not (a.host and a.runtime):
        a.host, a.runtime = program_harness.release_build()
    report = [K.run_one(a, 'cpu-model', 1, block, r) for block in a.blocks for r in build(a.mutate)]
    failures = [f"{e['name']}: {p}" for e in report for p in e['problems']]
    if a.expect_fail:
        for e in report:
            other = [p for p in e['problems'] if p not in e['oracle']]
            e['problems'] = ['the oracle found nothing'] if not e['oracle'] and not other else [f'not the oracle: {p}' for p in other]
        failures = [f"{e['name']}: {p}" for e in report for p in e['problems']]
    (a.out / 'cpu-model.json').write_text(json.dumps({'mutate': a.mutate, 'report': report}, indent=1) + '\n')
    tkr.from_report(report, failures).write(a.out / 'results.json')
    return int(bool(failures))


if __name__ == '__main__':
    testenv.require_framework(__file__)
    sys.exit(main())
