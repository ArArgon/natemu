#!/usr/bin/env python3
"""Directed Tier-0 runtime tests:

- `on` / `off`: baseline EL1 Tier-0-only compilation vs `fexc`-only fallback.
- `handoff`: straight-line blocks with an instruction only `fexc` compiles (FP, DIV) go to it whole: exact results,
  entered at the top and at the FP instruction, and no Tier-0 block for the integer prefix.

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


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('--fexc', type=pathlib.Path, required=True)
    ap.add_argument('--out', type=pathlib.Path, required=True)
    ap.add_argument('--launch', type=pathlib.Path, required=True)
    ap.add_argument('--mode', choices=('on', 'off', 'handoff'), required=True)
    a = ap.parse_args()
    a.out.mkdir(parents=True, exist_ok=True)
    host, release_rt = program_harness.release_build()
    lf = LaunchFile.load(a.launch)
    rt = lf.get('engine.runtime')
    runtime = pathlib.Path(rt) if rt else release_rt

    if a.mode in ('on', 'off'):
        text, end_rip = _build_program()
    else:
        text, end_rip = _build_handoff_program()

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
            if a.mode in ('on', 'off'):
                want_rax = (64 * 65 // 2) + 0x1234
                if g['rax'] != want_rax or g['rbx'] != 64:
                    problems.append(f"wrong result: rax={g['rax']:#x} (want {want_rax:#x}), rbx={g['rbx']} (want 64)")
                if a.mode == 'off':
                    if t0 is not None:
                        problems.append(f'tier0={t0}, want omitted when debug.translation.tier0 = false')
                else:
                    if not t0 or t0.get('blocks_compiled', 0) < 1 or t0.get('blocks_cross_page', 0) < 1:
                        problems.append(f'tier0={t0}, want blocks_compiled >= 1 and blocks_cross_page >= 1')
            else:
                want = {'rbx': 5050, 'r10': sum(9 * i // 7 for i in range(1, 51)), 'r11': sum(9 * i % 7 for i in range(1, 51)),
                        'r12': 10, 'r13': 5056}
                wrong = {r: (g[r], v) for r, v in want.items() if g[r] != v}
                if wrong:
                    problems.append(f'wrong results (got, want): {wrong}')
                # Tier-0 compiles the two setup blocks; a third would be the integer prefix of `fp`, `quot` or `top`.
                if not t0 or t0['blocks_compiled'] != 2 or t0['stop_index'].get('0f_2a') != 3 or t0['stop_index'].get('f7') != 1:
                    problems.append(f'tier0={t0}, want blocks_compiled 2 and the stops 0f_2a 3 (fp, top, mid), f7 1 (quot)')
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
