#!/usr/bin/env python3
"""S4 checks: single-step (TF), INT1, instruction breakpoints and DR6/DR7 (boot-features plan, S4).

    tests/system/run_s4.py --fexc FEXC --out DIR [--only programs,cases] [--host HOST --runtime RUNTIME]

- `programs`: tools/bench/smp/debug.py's programs (TF through mixed instructions with REP strings, CPUID, CALL/RET;
  POPF and IRETQ setting and clearing TF; MOV SS; INT3, INT n and INT1 under TF and INT1 with DR6 preset; UD2, WRMSR #GP
  and a #PF under TF; instruction breakpoints at a loop head, mid-block, a kept system instruction, inside an
  instruction, after MOV SS, at a REP, with LEN 11, a single-step trap landing on one; DR6/DR7 read-back, DR4/DR5
  aliases and DR7.GD; sticky DR6; SYSRET and SYSCALL with TF) at block sizes default and 1. Each event log is judged
  against `debug.expect` and the registers a program reads its results into against `debug.expect_regs` (both written
  from the SDM). Every program but s4-dr, s4-soft, s4-sticky and s4-sysret (`debug.QUIET`) ends with the registers and
  captured memory of its quiet twin, the same instructions run once with DR7 = 0 and TF off (`debug.quiet`; the #DB
  handler changes nothing architectural but DR6 and RF; the log cursor and the frames left on dead stack excepted).
  (Pinned QEMU, once compared here, keeps DR6 bit 12 written as 1, and ends a REP OUTSB after the element
  that met an I/O breakpoint.)
- `cases`: natemu-only, judged by the SDM rules: HLT under TF (#DB with RIP after the HLT, no park; delivery_model A10),
  and the refusals of data and I/O breakpoints (`unsupported_system`), an instruction breakpoint with LEN 01.

Writes DIR/s4.json; exit status 1 on any failure."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
from testkit import program_harness  # noqa: E402
from testkit import launch  # noqa: E402
import argparse, json, os, pathlib, sys

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path[:0] = [str(ROOT / 'tools'), str(ROOT / 'tools' / 'reference'), str(ROOT / 'tools' / 'bench' / 'smp')]
import testkit.results as tkr  # noqa: E402
import ref, run_slice1_vm as vm, run_slice3_vm as s3, smp, debug  # noqa: E402


def programs(a, report):
    failures, rows = [], []
    for name in a.programs or debug.PROGRAMS:
        prog = debug.program(name)
        quiet = None
        if name in debug.QUIET:
            # the same program with debugging off (debug.quiet): its end state is what the instructions leave
            q = debug.program(name, quiet_twin=True)
            rc, out, err = s3.driver(a.host, a.runtime, a.fexc, s3.smp_description(q), a.out / 'vm' / f'{name}-quiet', [], timeout=300, launch=a.launch)
            if out is None:
                failures.append(f'{name} quiet twin: driver {rc} {err[-600:]}')
                continue
            cpu = out['cpus'][0]
            quiet = {'gpr': [smp.num(x) for x in cpu['gpr']], 'memory': {smp.num(m['addr']): bytes.fromhex(m['data']) for m in cpu['memory']}}
            end = s3.body_end(q, smp.num(q['cpus'][0]['rip']))
            bad = [f"stopped {cpu['stop']} {cpu['reason']} at {cpu['rip']} (end {end:#x})"] if cpu['stop'] != 'reached' or smp.num(cpu['rip']) != end else []
            bad += [f'#DB at {e[1]:#x}' for e in debug.log_of(q, quiet['memory']) if e[0] == 1]
            if bad:
                failures += [f'{name} quiet twin: {d}' for d in bad]
                continue
        for block in (None, 1):
            rc, out, err = s3.driver(a.host, a.runtime, a.fexc, s3.smp_description(prog), a.out / 'vm' / f'{name}-{block}', [block] if block else [], timeout=300, launch=a.launch)
            if out is None:
                failures.append(f'{name} block={block}: driver {rc} {err[-600:]}')
                continue
            cpu = out['cpus'][0]
            memory = {smp.num(m['addr']): bytes.fromhex(m['data']) for m in cpu['memory']}
            log = debug.log_of(prog, memory)
            vs_sdm = debug.judge(prog, log)
            end = s3.body_end(prog, smp.num(prog['cpus'][0]['rip']))
            if cpu['stop'] != 'reached' or smp.num(cpu['rip']) != end:
                vs_sdm.append(f"stopped {cpu['stop']} {cpu['reason']} at {cpu['rip']} (end {end:#x})")
            vs_sdm += s3.per_vcpu_checks(cpu) + debug.judge_regs(prog, [smp.num(x) for x in cpu['gpr']])
            if quiet is not None:
                vs_sdm += debug.quiet_problems(name, {'gpr': [smp.num(x) for x in cpu['gpr']], 'memory': memory}, quiet)
            st = cpu['stats']
            rows.append({'program': name, 'block': block, 'events': len(log), 'sdm': vs_sdm,
                         'log': debug.show(prog, log), 'expected': debug.show(prog, debug.expect(prog)),
                         **{k: st.get(k) for k in ('debug_steps', 'debug_traps', 'code_breaks', 'steps', 'requests', 'systems')}})
            print(f"{name:14} block={block}: {len(log)} events, SDM {'ok' if not vs_sdm else vs_sdm}", flush=True)
            failures += [f'{name} block={block} SDM: {d}' for d in vs_sdm]
    report['programs'] = {'rows': rows, 'failures': failures}
    return failures


def cases(a, report):
    """natemu-only cases through the driver's logging IDT (`guest_fault` with the delivered frame) or a refusal."""
    code = lambda text: ref.assemble(text).hex()
    base = 'rip 0x100000\nrflags 0x2\ncpl 0\nif 0\nregion 0x3e0000 0x10000\nmmio 0x210000 0xc0000000\ngpr 0 0 0 0 0x3f0000 0 0 0 0 0 0 0 0 0 0 0\n'
    # (the RIP after the last instruction but a final NOP)
    before_nop = lambda text: 0x100000 + len(ref.assemble(text)) - 1
    tf_on = 'pushfq\nor qword ptr [rsp], 0x100\npopfq\n'
    dr7 = lambda v: f'mov eax, {v:#x}\nmov dr7, rax\n'
    hlt = ref.assemble(tf_on + 'nop\n')
    rows, failures = [], []
    # name: (code, expected stop, expected fault record [vector, error, cr2, rip] or None)
    table = {
        # TF = 1 at the HLT: it completes and the trap is delivered at once (no park), RIP after the HLT, DR6.BS.
        'hlt-tf': (code(tf_on + 'hlt\nnop'), 'guest_fault', [1, 0, 0, 0x100000 + len(ref.assemble(tf_on)) + 1]),
        # An I/O breakpoint (R/W 10) without CR4.DE: undefined in the SDM, refused.
        'dr7-io-no-de': (code(dr7(0x20001)), 'unsupported_system', None),
        # A device access (M3: a test device page) meets a data breakpoint: the completion in the resident checks it
        # (write breakpoint, a 4-byte store; read/write breakpoint, a 2-byte load straddling its range): #DB after it.
        'mmio-store': (code(f'mov rax, 0x210010\nmov dr0, rax\n' + dr7(0xd0001) + 'mov dword ptr [0x210010], eax\nnop'), 'guest_fault', [1, 0, 0, before_nop('mov rax, 0x210010\nmov dr0, rax\n' + dr7(0xd0001) + 'mov dword ptr [0x210010], eax\nnop')]),
        'mmio-load': (code(f'mov rax, 0x210013\nmov dr0, rax\n' + dr7(0x30001) + 'mov ax, word ptr [0x210012]\nnop'), 'guest_fault', [1, 0, 0, before_nop('mov rax, 0x210013\nmov dr0, rax\n' + dr7(0x30001) + 'mov ax, word ptr [0x210012]\nnop')]),
        'mmio-miss': (code(f'mov rax, 0x210014\nmov dr0, rax\n' + dr7(0x30001) + 'mov ax, word ptr [0x210012]\nnop'), 'reached', None),
        # An instruction breakpoint with LEN 01 (undefined for R/W 00): matched at its address as LEN 00 (pinned QEMU's choice).
        # (lea 7 bytes, mov dr0 3, mov eax 5, mov dr7 3: RIP + 14 is the fourth NOP, at 0x100015)
        'xbp-len01': (code('lea rax, [rip + 14]\nmov dr0, rax\n' + dr7(0x40001) + 'nop\nnop\nnop\nnop\nnop\nnop\nnop\nnop'), 'guest_fault', [1, 0, 0, 0x100015]),
    }
    # AFP accurate chunk 3 (plan section 3, R4-1): an FP trap in the step block while a data watchpoint is armed. Under TF the instruction
    # runs alone (the step block); in accurate mode without AFP (`engine.fp = "accurate"` and `debug.translation.hide_features = ["afp"]`, the case's launch) the single-step #DB must
    # follow it exactly as without the trap while DR0 stays armed (on an address nothing touches); in every other mode the case is the plain
    # TF one. Two words, two paths (chunk 6b): MULSS of 3 * 2^-149 * 0.5 is a tiny, inexact result, so UFE traps and the resident performs
    # the multiply from its instruction table (no step: `fp_steps` stays 0); CVTTSS2SI of a quiet NaN is `fcvtzs`, an invalid operation that
    # IOE traps and whose class (kept) the resident re-runs under its own software step while DR0 is armed (`fp_steps` >= 1).
    fp_setup = 'mov rax, 0x3e8000\nmov dr0, rax\n' + dr7(0xd0001)
    sse = {'fp-trap-in-step-block-with-watchpoint': 'sse 1\nxmm 1 0x3 0\nxmm 2 0x3f000000 0\n',   # SSE on, xmm1 = 3 * 2^-149, xmm2 = 0.5
           'fp-trap-step-fallback-with-watchpoint': 'sse 1\nxmm 1 0x7fc00000 0\n'}               # xmm1 = a quiet NaN
    fp_tf = fp_setup + tf_on + 'mulss xmm1, xmm2\nnop'
    table['fp-trap-in-step-block-with-watchpoint'] = (code(fp_tf), 'guest_fault', [1, 0, 0, before_nop(fp_tf)])
    fp_cvt = fp_setup + tf_on + 'cvttss2si eax, xmm1\nnop'
    table['fp-trap-step-fallback-with-watchpoint'] = (code(fp_cvt), 'guest_fault', [1, 0, 0, before_nop(fp_cvt)])
    steps = {'fp-trap-in-step-block-with-watchpoint': lambda st: st.get('fp_steps', 0) == 0, 'fp-trap-step-fallback-with-watchpoint': lambda st: st.get('fp_steps', 0) >= 1}
    for name, (hexcode, stop, fault) in table.items():
        for block in (None, 1):
            rc, out, err = s3.driver(a.host, a.runtime, a.fexc, base + sse.get(name, '') + f'code {hexcode}\n', a.out / 'cases' / f'{name}-{block}', [block] if block else [], timeout=120, launch=a.launch)
            stopped = out and (out['reason'].split()[0] if out['stop'] == 'resident' else out['stop'])
            got = out and (stopped, [int(v, 0) for v in out.get('fault', [])] if out['stop'] == 'guest_fault' else None)
            ok = bool(out) and got[0] == stop and (fault is None or got[1] == fault)
            # The thing the case is for: in accurate mode without AFP the word must really have trapped, and gone the path the case names.
            if ok and name.startswith('fp-trap') and out.get('afp') is False and out.get('fp') == 'accurate':
                st = (out.get('cpus') or [out])[0].get('stats', {})
                ok = st.get('fp_traps', 0) >= 1 and steps[name](st)
                got = (got, {k: st.get(k) for k in ('fp_traps', 'fp_steps')})
            rows.append({'case': name, 'block': block, 'ok': ok, 'got': got, 'err': None if out else err[-300:]})
            print(json.dumps(rows[-1]), flush=True)
            if not ok: failures.append(f'case {name} block={block}: {rows[-1]}')
    # SMP: debug registers are each vCPU's own. vCPU 0 arms a write breakpoint on A; vCPU 1 then writes A (no #DB on vCPU 1)
    # and raises a flag; vCPU 0 writes A: #DB on vCPU 0 after its store. vCPU 1's own breakpoint (on B) never fires on 0.
    c0 = ref.assemble('mov rax, 0x200100\nmov dr0, rax\n' + dr7(0x10001) + 'mov dword ptr [0x200300], 1\n'
                      '1: cmp dword ptr [0x200200], 0\nje 1b\nmov qword ptr [0x200180], 1\nmov dword ptr [0x200100], 7\nnop')
    c1 = ref.assemble('mov rax, 0x200180\nmov dr0, rax\n' + dr7(0x10001) + '1: cmp dword ptr [0x200300], 0\nje 1b\n'
                      'mov dword ptr [0x200100], 5\nmov dword ptr [0x200200], 1\nnop')
    at0 = 0x100000 + len(c0) - 1
    text = (f'body 0x100000 {c0.hex()}\nbody 0x101000 {c1.hex()}\nregion 0x200000 0x1000\nregion 0x3e0000 0x10000\n'
            'cpu\nrip 0x100000\nrflags 0x2\ncpl 0\nif 0\ncpu\nrip 0x101000\nrflags 0x2\ncpl 0\nif 0\n')
    for block in (None, 1):
        rc, out, err = s3.driver(a.host, a.runtime, a.fexc, text, a.out / 'cases' / f'smp-{block}', [block] if block else [], timeout=120, launch=a.launch)
        cpus = out and out['cpus']
        ok = bool(cpus) and cpus[0]['stop'] == 'guest_fault' and [int(v, 0) for v in cpus[0]['fault']] == [1, 0, 0, at0] and cpus[1]['stop'] == 'reached'
        rows.append({'case': 'smp-own-registers', 'block': block, 'ok': ok, 'got': cpus and [(c['stop'], c.get('fault')) for c in cpus], 'err': None if out else err[-300:]})
        print(json.dumps(rows[-1]), flush=True)
        if not ok: failures.append(f'case smp-own-registers block={block}: {rows[-1]}')
    report['cases'] = {'rows': rows, 'failures': failures}
    return failures


def stop_fp(a, report):
    """CVTTSS2SI of a quiet NaN requires the accurate/no-AFP handler's actual FP single-step."""
    text = ('rip 0x100000\nrflags 0x2\ncpl 0\nif 0\nsse 1\nxmm 1 0x7fc00000 0\n'
            'region 0x3e0000 0x10000\ngpr 0 0 0 0 0x3f0000 0 0 0 0 0 0 0 0 0 0 0\n')
    # Start the forced stop before FCVTZS and leave an ordinary instruction after it for the stop to rearm.
    code = ref.assemble('mov ebx, 1\n' + 'cvttss2si eax, xmm1\nadd ebx, 1\n' * 8)
    rc, out, err = s3.driver(a.host, a.runtime, a.fexc, text + f'code {code.hex()}\n', a.out / 'stop-fp', [], timeout=120, launch=a.launch)
    st = (out or {}).get('stats', {})
    tails = st.get('k1', {}).get('tail', [])
    ok = (out and out['stop'] == 'reached' and out.get('afp') is False and out.get('fp') == 'accurate'
          and int(out['gpr'][0], 0) == 0x80000000 and int(out['gpr'][3], 0) == 9 and st.get('fp_steps', 0) >= 1
          and len(tails) > 16 and tails[10] > 0 and tails[16] > 0)
    row = {'case': 'pending-stop-fp-rerun', 'block': None, 'ok': bool(ok), 'rc': rc,
           'stop': (out or {}).get('stop'), 'gpr': (out or {}).get('gpr', [])[:4],
           'fp_steps': st.get('fp_steps'), 'tails': tails, 'error': err[-400:]}
    report['cases'] = {'rows': [row]}
    print(row, flush=True)
    return [] if ok else [f'case pending-stop-fp-rerun block=None: {row}']


def stop_rep(a, report):
    """The REP self-exit after another instruction (`mov ecx, N` then `rep lodsb`) is the production `svc #LINK`; a
    ring there (the doorbell taken exactly as an IRQ, at the `svc` or after replaying the RIP move) must bank the REP's
    boundary: between iterations with RF, or after the last element the next instruction with RCX 0 (the second REP,
    RCX 1, ends in that first pass). Later passes loop in the block starting at the REP (its body branch), so each REP
    rings once. With 1-instruction blocks every REP starts its block: no ring, the run must still end right."""
    text = ('rip 0x100000\nrflags 0x2\ncpl 0\nif 0\nregion 0x3e0000 0x10000\n'
            'gpr 0 0 0 0 0x3f0000 0 0 0 0 0 0 0 0 0 0 0\n')
    code = ref.assemble('mov esi, 0x3e0100\nmov ecx, 4\nrep lodsb\nmov ecx, 1\nrep lodsb\nnop')
    rows, failures = [], []
    for mode in ('rep-move', 'rep-svc'):
        for block in (None, 1):
            rc, out, err = s3.driver(a.host, a.runtime, a.fexc, text + f'code {code.hex()}\n',
                                     a.out / f'{mode}-{block}', [block] if block else [], timeout=120, sets=launch.sets({'debug.translation.stop_at': mode}), launch=a.launch)
            tails = (out or {}).get('stats', {}).get('k1', {}).get('tail', [])
            rings = (2, 1) if block is None else (0, 0)
            ok = (out and out['stop'] == 'reached' and int(out['gpr'][6], 0) == 0x3e0105 and int(out['gpr'][1], 0) == 0
                  and len(tails) > 17 and tails[15] == rings[0] and tails[17] == rings[1]
                  and tails[8 if mode == 'rep-move' else 11] == rings[0])
            row = {'case': mode, 'block': block, 'ok': bool(ok), 'rc': rc, 'stop': (out or {}).get('stop'),
                   'reason': (out or {}).get('reason'), 'tails': tails, 'error': err[-400:]}
            print(row, flush=True)
            rows.append(row)
            if not ok:
                failures.append(f'case {mode} block={block}: {row}')
    report['cases'] = {'rows': rows}
    return failures


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('--fexc', type=pathlib.Path, required=True)
    ap.add_argument('--out', type=pathlib.Path, required=True)
    ap.add_argument('--launch', type=pathlib.Path, help="the case's launch file (the framework's `{launch}`)")
    ap.add_argument('--only', type=lambda s: s.split(','), default=['programs', 'cases'])
    ap.add_argument('--programs', type=lambda s: s.split(','))
    ap.add_argument('--host', type=pathlib.Path)
    ap.add_argument('--runtime', type=pathlib.Path)
    a = ap.parse_args()
    a.out.mkdir(parents=True, exist_ok=True)
    if not (a.host and a.runtime): a.host, a.runtime = program_harness.release_build()
    report, failures = {}, []
    if 'programs' in a.only: failures += programs(a, report)
    if 'cases' in a.only: failures += cases(a, report)
    if 'stop-fp' in a.only: failures += stop_fp(a, report)
    if 'stop-rep' in a.only: failures += stop_rep(a, report)
    (a.out / 's4.json').write_text(json.dumps(report, indent=1, default=str) + '\n')
    tkr.from_failures([(f"programs/{r['program']}/block-{r['block']}", f"{r['program']} block={r['block']}") for r in report.get('programs', {}).get('rows', [])] +
                       [(f"cases/{r['case']}/block-{r['block']}", f"case {r['case']} block={r['block']}") for r in report.get('cases', {}).get('rows', [])], failures).write(a.out / 'results.json')
    for f in failures: print('FAIL', f)
    sys.exit(1 if failures else 0)


if __name__ == '__main__':
    testenv.require_framework(__file__)
    main()
