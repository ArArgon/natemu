#!/usr/bin/env python3
"""End-to-end correctness checks for SSE_PE_SET (`--pe-set`, `Cpu::code_context` bit 37):
- Starting at MXCSR = 0x1f80 (PE=0): VRCP*/VRSQRT* keep PE=0, exact VROUND* keeps PE=0, inexact VROUND* sets PE=1.
- After resident exit (CPUID -> SSE_PE_SET=1):
  - VROUNDPS/PD/SS/SD in all 4 explicit rounding modes (0=nearest, 1=floor, 2=ceil, 3=trunc) produce exact bits,
    preserve upper lanes for scalar forms, and still raise MXCSR.IE and quiet SNaNs.
  - VRCPPS/VRSQRTPS/VRCPSS/VRSQRTSS produce SDM-exact results and zero spurious MXCSR flags (IE/DE/ZE/OE/UE stay 0,
    PE stays 1) across:
    - all-safe normal inputs (fast path), including exact exponent boundaries (2^-126, (2-2^-23)*2^125, FLT_MAX),
    - cold inputs (slow path: +-0, +-denorm, negative, 2^126, 2^127, FLT_MAX, +-Inf, QNaN, SNaN),
    - mixed 3-safe + 1-cold vectors,
    - same-register (Dst == Src) forms.
- Inline LDMXCSR clearing PE (0x1f80) traps and transitions back to SSE_PE_SET=0:
  - Immediate VRCPPS/VRSQRTPS on inexact normal inputs leaves PE=0 (proves slow path re-engaged).
  - Immediate explicit-mode VROUNDPS on fractional 1.5 sets PE=1 (proves frintx re-engaged).
"""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
from testkit import program_harness  # noqa: E402
import json
import struct
from fractions import Fraction as Fr
from testkit.driver import Check, Driver, Group, Run

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import ref  # noqa: E402
import fp_deviations as dev  # noqa: E402
import program_judge  # noqa: E402

INF, NINF, INDEFINITE, POSITIVE_NAN = 0x7f800000, 0xff800000, 0xffc00000, 0x7fc00000
BOUND = Fr(3, 2) / 2 ** 12


def _f32_value(b: int) -> Fr:
    e, m = b >> 23 & 0xff, b & 0x7fffff
    v = Fr(m, 2 ** 23) * Fr(2) ** -126 if e == 0 else (1 + Fr(m, 2 ** 23)) * Fr(2) ** (e - 127)
    return -v if b >> 31 else v


def _approx_judge(kind: str, x: int, want, got: int, report: dict) -> tuple[str, str | None]:
    if isinstance(want, int):
        why = None if got == want else f'{got:#010x}, the SDM gives {want:#010x}'
    elif want == 'approx-or-zero' and got == (x >> 31) << 31:
        why = None
    elif got >> 23 & 0xff in (0, 0xff) or (kind == 'rcp' and got >> 31 != x >> 31) or (kind == 'rsqrt' and got >> 31):
        why = f'{got:#010x} is not within 1.5 * 2^-12 of the true value'
    else:
        q = abs(_f32_value(got)) * abs(_f32_value(x)) if kind == 'rcp' else _f32_value(got) ** 2 * _f32_value(x)
        ok = ((1 - BOUND) <= q <= (1 + BOUND)) if kind == 'rcp' else ((1 - BOUND) ** 2 <= q <= (1 + BOUND) ** 2)
        why = None if ok else f'{got:#010x} is not within 1.5 * 2^-12 of the true value'
    if want != INDEFINITE:
        return ('fail' if why else 'ok'), why
    out, note = dev.verdict('nan-results', report, got, INDEFINITE, POSITIVE_NAN)
    if out == 'ok':
        return out, None
    if out == 'deviated':
        return out, f'{why} (documented deviation nan-results: fast mode, no AFP)'
    return out, f'{why}; {note}' if note else why

IN = 0x200000
OUT = 0x201000
MX = 0x202000
FILL = 0x5a5a5a5a
FILL64 = 0x5a5a5a5a5a5a5a5a
MXCSR_CLEAN = 0x1f80
MXCSR_PE = 0x1fa0
MXCSR_PE_IE = 0x1fa1

# Float32 bit patterns
F32_ZERO, F32_NZERO = 0x00000000, 0x80000000
F32_DENORM, F32_NDENORM = 0x00000001, 0x807fffff
F32_MIN_NORM, F32_NMIN_NORM = 0x00800000, 0x80800000          # +-2^-126 (exp=1, safe)
F32_EXP252_MAX, F32_NEXP252_MAX = 0x7e7fffff, 0xfe7fffff      # +-(2-2^-23)*2^125 (exp=252, safe for RCP)
F32_2P126, F32_2P127 = 0x7e800000, 0x7f000000                 # 2^126 (exp=253, cold for RCP), 2^127 (exp=254)
F32_MAX, F32_NMAX = 0x7f7fffff, 0xff7fffff                    # +-FLT_MAX (exp=254, safe for +RSQRT, cold for RCP)
F32_INF, F32_NINF = 0x7f800000, 0xff800000
F32_QNAN, F32_SNAN, F32_SNAN_Q = 0x7fc12345, 0x7fa00000, 0x7fe00000
F32_ONE, F32_MONE = 0x3f800000, 0xbf800000
F32_THREE, F32_FIVE, F32_SEVEN, F32_NINE = 0x40400000, 0x40a00000, 0x40e00000, 0x41100000
F32_1P5, F32_M1P5, F32_2P5, F32_M2P5 = 0x3fc00000, 0xbfc00000, 0x40200000, 0xc0200000
F32_2P0, F32_M2P0, F32_3P0, F32_M3P0 = 0x40000000, 0xc0000000, 0x40400000, 0xc0400000
F32_4P0 = 0x40800000

F64_1P5, F64_M1P5 = 0x3ff8000000000000, 0xbff8000000000000
F64_2P0, F64_M2P0, F64_1P0, F64_M1P0 = 0x4000000000000000, 0xc000000000000000, 0x3ff0000000000000, 0xbff0000000000000
F64_SNAN, F64_SNAN_Q = 0x7ff4000000000000, 0x7ffc000000000000


def build_program() -> tuple[dict, list[tuple]]:
    """Build one straight-line program exercising all SSE_PE_SET phases; returns (program_desc, check_specs)."""
    data = bytearray()
    asm = []
    checks = []  # list of tuples describing each check
    out_off = 0
    mx_off = 0

    def add_vec32(vals):
        off = len(data)
        data.extend(b''.join(v.to_bytes(4, 'little') for v in vals))
        return IN + off

    def add_vec64(vals):
        off = len(data)
        data.extend(b''.join(v.to_bytes(8, 'little') for v in vals))
        return IN + off

    def add_u32(val):
        off = len(data)
        data.extend(val.to_bytes(4, 'little'))
        return IN + off

    def store_mxcsr(name, want):
        nonlocal mx_off
        asm.append(f'stmxcsr dword ptr [{MX + mx_off}]')
        checks.append(('mxcsr', name, mx_off, want))
        mx_off += 4

    def store_vec(name, kind, inputs, scalar=False, exact=None):
        nonlocal out_off
        asm.append(f'movdqu xmmword ptr [{OUT + out_off}], xmm1')
        checks.append((kind, name, out_off, inputs, scalar, exact))
        out_off += 16

    v_fill32 = add_vec32([FILL] * 4)
    v_fill64 = add_vec64([FILL64, FILL64])
    v_inexact = add_vec32([F32_THREE, F32_FIVE, F32_SEVEN, F32_NINE])
    v_exact_int = add_vec32([F32_ONE, F32_2P0, F32_M3P0, F32_4P0])
    v_frac = add_vec32([F32_1P5, F32_M1P5, F32_2P5, F32_M2P5])
    v_snan32 = add_vec32([F32_SNAN, F32_ONE, F32_2P0, F32_3P0])
    v_frac64 = add_vec64([F64_1P5, F64_M1P5])
    v_snan64 = add_vec64([F64_SNAN, F64_1P0])
    m_clean = add_u32(MXCSR_CLEAN)
    m_pe = add_u32(MXCSR_PE)

    # --- Phase 1: SSE_PE_SET = 0 (PE clear) ---
    asm += [
        f'ldmxcsr dword ptr [{m_clean}]',
        f'movdqu xmm0, xmmword ptr [{v_inexact}]',
        'vrcpps xmm1, xmm0',
        'vrsqrtps xmm2, xmm0',
        f'movdqu xmm3, xmmword ptr [{v_fill32}]',
        'vrcpss xmm1, xmm3, xmm0',
        'vrsqrtss xmm2, xmm3, xmm0',
    ]
    store_mxcsr('phase1/quiet-keeps-pe-clear', MXCSR_CLEAN)

    asm += [
        f'movdqu xmm0, xmmword ptr [{v_exact_int}]',
        'vroundps xmm1, xmm0, 1',
    ]
    store_mxcsr('phase1/round-exact-keeps-pe-clear', MXCSR_CLEAN)

    asm += [
        f'movdqu xmm0, xmmword ptr [{v_frac}]',
        'vroundps xmm1, xmm0, 1',
    ]
    store_mxcsr('phase1/round-inexact-sets-pe', MXCSR_PE)

    # --- Phase 2: Resident exit -> SSE_PE_SET = 1 ---
    asm += [
        'xor eax, eax',
        'cpuid',
    ]

    # 2a. Explicit-mode VROUNDPS (all 4 modes: 0=nearest-even, 1=floor, 2=ceil, 3=trunc)
    round_cases = [
        (0, 'nearest', [F32_2P0, F32_M2P0, F32_2P0, F32_M2P0]),
        (1, 'floor',   [F32_ONE, F32_M2P0, F32_2P0, F32_M3P0]),
        (2, 'ceil',    [F32_2P0, F32_M1P0 if False else F32_MONE, F32_3P0, F32_M2P0]),
        (3, 'trunc',   [F32_ONE, F32_MONE, F32_2P0, F32_M2P0]),
    ]
    asm.append(f'movdqu xmm0, xmmword ptr [{v_frac}]')
    for imm, label, want in round_cases:
        asm.append(f'vroundps xmm1, xmm0, {imm}')
        store_vec(f'phase2/vroundps-{label}', 'exact32', None, False, want)

    # Scalar VROUNDSS (floor) preserves upper lanes
    asm += [
        f'movdqu xmm2, xmmword ptr [{v_fill32}]',
        'vroundss xmm1, xmm2, xmm0, 1',
    ]
    store_vec('phase2/vroundss-floor', 'exact32', None, False, [F32_ONE, FILL, FILL, FILL])

    # VROUNDPD & VROUNDSD (floor, ceil)
    asm.append(f'movdqu xmm0, xmmword ptr [{v_frac64}]')
    asm.append('vroundpd xmm1, xmm0, 1')
    store_vec('phase2/vroundpd-floor', 'exact64', None, False, [F64_1P0, F64_M2P0])
    asm.append('vroundpd xmm1, xmm0, 2')
    store_vec('phase2/vroundpd-ceil', 'exact64', None, False, [F64_2P0, F64_M1P0])
    asm += [
        f'movdqu xmm2, xmmword ptr [{v_fill64}]',
        'vroundsd xmm1, xmm2, xmm0, 1',
    ]
    store_vec('phase2/vroundsd-floor', 'exact64', None, False, [F64_1P0, FILL64])
    store_mxcsr('phase2/round-normal-mxcsr', MXCSR_PE)

    # SNaN under SSE_PE_SET=1 must still quiet NaN and raise MXCSR.IE!
    asm += [
        f'movdqu xmm0, xmmword ptr [{v_snan32}]',
        'vroundps xmm1, xmm0, 1',
    ]
    store_vec('phase2/vroundps-snan', 'exact32', None, False, [F32_SNAN_Q, F32_ONE, F32_2P0, F32_3P0])
    store_mxcsr('phase2/vroundps-snan-raises-ie', MXCSR_PE_IE)

    # Inline LDMXCSR keeping PE=1 clears IE and stays in SSE_PE_SET=1
    asm += [
        f'ldmxcsr dword ptr [{m_pe}]',
        f'movdqu xmm0, xmmword ptr [{v_snan64}]',
        'vroundpd xmm1, xmm0, 2',
    ]
    store_vec('phase2/vroundpd-snan', 'exact64', None, False, [F64_SNAN_Q, F64_1P0])
    store_mxcsr('phase2/vroundpd-snan-raises-ie', MXCSR_PE_IE)
    asm.append(f'ldmxcsr dword ptr [{m_pe}]')

    # 2b. VRCPPS & VRSQRTPS under SSE_PE_SET=1: safe fast-path, boundary, mixed, cold, same-reg
    rcp_vecs = [
        ('rcp-safe-bounds', [F32_MIN_NORM, F32_NMIN_NORM, F32_EXP252_MAX, F32_NEXP252_MAX],
         ['approx', 'approx', 'approx', 'approx']),
        ('rcp-mixed-zero', [F32_ONE, F32_THREE, F32_NZERO, F32_ZERO],
         ['approx', 'approx', NINF, INF]),
        ('rcp-all-zero', [F32_ZERO, F32_NZERO, F32_ZERO, F32_NZERO],
         [INF, NINF, INF, NINF]),
        ('rcp-mixed-exp253', [F32_THREE, F32_2P126, F32_FIVE, F32_SEVEN],
         ['approx', 'approx-or-zero', 'approx', 'approx']),
        ('rcp-mixed-denorm', [F32_THREE, F32_DENORM, F32_FIVE, F32_NDENORM],
         ['approx', INF, 'approx', NINF]),
        ('rcp-cold-zero-inf-nan', [F32_ZERO, F32_NZERO, F32_INF, F32_SNAN],
         [INF, NINF, F32_ZERO, F32_SNAN_Q]),
        ('rcp-cold-huge-qnan', [F32_2P127, F32_MAX, F32_NMAX, F32_QNAN],
         [F32_ZERO, F32_ZERO, F32_NZERO, F32_QNAN]),
    ]
    for label, vals, wants in rcp_vecs:
        addr = add_vec32(vals)
        asm += [f'movdqu xmm0, xmmword ptr [{addr}]', 'vrcpps xmm1, xmm0']
        store_vec(f'phase2/{label}', 'rcp', list(zip(vals, wants)))
        # Same-register Dst == Src
        asm += [f'movdqu xmm1, xmmword ptr [{addr}]', 'vrcpps xmm1, xmm1']
        store_vec(f'phase2/{label}-same', 'rcp', list(zip(vals, wants)))

    rsqrt_vecs = [
        ('rsqrt-safe-bounds', [F32_MIN_NORM, F32_MAX, F32_ONE, F32_THREE],
         ['approx', 'approx', 'approx', 'approx']),
        ('rsqrt-mixed-pzero', [F32_ONE, F32_4P0, F32_THREE, F32_ZERO],
         ['approx', 'approx', 'approx', INF]),
        ('rsqrt-mixed-nzero', [F32_ONE, F32_4P0, F32_ZERO, F32_NZERO],
         ['approx', 'approx', INF, NINF]),
        ('rsqrt-mixed-neg', [F32_THREE, F32_MONE, F32_FIVE, F32_SEVEN],
         ['approx', INDEFINITE, 'approx', 'approx']),
        ('rsqrt-cold-zero-denorm', [F32_ZERO, F32_NZERO, F32_DENORM, F32_NDENORM],
         [INF, NINF, INF, NINF]),
        ('rsqrt-cold-inf-nan', [F32_INF, F32_NINF, F32_QNAN, F32_SNAN],
         [F32_ZERO, INDEFINITE, F32_QNAN, F32_SNAN_Q]),
    ]
    for label, vals, wants in rsqrt_vecs:
        addr = add_vec32(vals)
        asm += [f'movdqu xmm0, xmmword ptr [{addr}]', 'vrsqrtps xmm1, xmm0']
        store_vec(f'phase2/{label}', 'rsqrt', list(zip(vals, wants)))
        asm += [f'movdqu xmm1, xmmword ptr [{addr}]', 'vrsqrtps xmm1, xmm1']
        store_vec(f'phase2/{label}-same', 'rsqrt', list(zip(vals, wants)))

    # Scalar VRCPSS / VRSQRTSS (safe + cold, distinct + same-reg) preserving upper lanes
    for label, form, kind, val, want in [
        ('rcpss-safe', 'vrcpss', 'rcp', F32_EXP252_MAX, 'approx'),
        ('rcpss-cold-denorm', 'vrcpss', 'rcp', F32_NDENORM, NINF),
        ('rcpss-cold-huge', 'vrcpss', 'rcp', F32_MAX, F32_ZERO),
        ('rsqrtss-safe', 'vrsqrtss', 'rsqrt', F32_MAX, 'approx'),
        ('rsqrtss-cold-neg', 'vrsqrtss', 'rsqrt', F32_MONE, INDEFINITE),
        ('rsqrtss-cold-denorm', 'vrsqrtss', 'rsqrt', F32_DENORM, INF),
    ]:
        addr = add_vec32([val, F32_ONE, F32_ONE, F32_ONE])
        asm += [
            f'movdqu xmm0, xmmword ptr [{addr}]',
            f'movdqu xmm2, xmmword ptr [{v_fill32}]',
            f'{form} xmm1, xmm2, xmm0',
        ]
        store_vec(f'phase2/{label}', kind, [(val, want)], scalar=True)
        asm += [
            f'movdqu xmm1, xmmword ptr [{v_fill32}]',
            'insertps xmm1, xmm0, 0',
            f'{form} xmm1, xmm1, xmm1',
        ]
        store_vec(f'phase2/{label}-same', kind, [(val, want)], scalar=True)

    # All of Phase 2b must have raised ZERO flags other than pre-existing PE!
    store_mxcsr('phase2/quiet-no-spurious-flags', MXCSR_PE)

    # --- Phase 3: Inline LDMXCSR clearing PE -> must trap and transition back to SSE_PE_SET = 0! ---
    asm += [
        f'ldmxcsr dword ptr [{m_clean}]',
        f'movdqu xmm0, xmmword ptr [{v_inexact}]',
        'vrcpps xmm1, xmm0',
        'vrsqrtps xmm2, xmm0',
    ]
    store_mxcsr('phase3/post-clear-quiet-keeps-pe-clear', MXCSR_CLEAN)

    asm += [
        f'movdqu xmm0, xmmword ptr [{v_frac}]',
        'vroundps xmm1, xmm0, 1',
    ]
    store_mxcsr('phase3/post-clear-round-sets-pe', MXCSR_PE)

    code = ref.assemble('\n'.join(asm)).hex()
    memory = [
        {'addr': hex(IN), 'data': bytes(data).ljust(0x1000, b'\0').hex()},
        {'addr': hex(OUT), 'data': bytes(out_off).ljust(0x1000, b'\0').hex()},
        {'addr': hex(MX), 'data': bytes(mx_off).ljust(0x1000, b'\0').hex()},
    ]
    p = {
        'name': 'pe-set-transitions',
        'code': code,
        'rip': '0x100000',
        'gpr': ['0x0'] * 16,
        'rflags': '0x2',
        'memory': memory,
        'insns': [{'op': a.split()[0], 'sse': True} for a in asm],
        'sse': True,
        'avx': True,
    }
    return p, checks


class PeSet(Driver):
    """End-to-end SSE_PE_SET state machine, VROUND*, VRCP*/VRSQRT*, and LDMXCSR transition checks."""

    def groups(self, ctx, case):
        p, checks = build_program()
        names = [c[1] for c in checks]
        yield Group('pe-set', tuple(names),
                    (Run('pe-set', program_judge.description(p), tuple(program_harness.CODE_SHAPE)),),
                    checks)

    def judge(self, ctx, case, group, results):
        r = results['pe-set']
        checks = group.data
        if r.status != 0:
            for c in checks:
                yield Check(c[1], 'fail', [f'natemu-host exit {r.status}: {r.stderr[-300:]}'])
            return
        vm = json.loads(r.stdout)
        if vm.get('stop') != 'reached':
            for c in checks:
                yield Check(c[1], 'fail', [f"stopped {vm.get('stop')} {vm.get('reason')}"])
            return
        mem = {ref.num(m['addr']): bytes.fromhex(m['data']) for m in vm['memory']}
        out_b, mx_b = mem[OUT], mem[MX]
        for spec in checks:
            kind = spec[0]
            name = spec[1]
            if kind == 'mxcsr':
                _, _, off, want = spec
                got = int.from_bytes(mx_b[off:off + 4], 'little')
                ok = got == want
                yield Check(name, 'match' if ok else 'fail', [] if ok else [f'mxcsr {got:#x}, want {want:#x}'])
            elif kind == 'exact32':
                _, _, off, _, _, want = spec
                got = list(struct.unpack('<4I', out_b[off:off + 16]))
                ok = got == want
                yield Check(name, 'match' if ok else 'fail',
                            [] if ok else [f'got {[hex(x) for x in got]}, want {[hex(x) for x in want]}'])
            elif kind == 'exact64':
                _, _, off, _, _, want = spec
                got = list(struct.unpack('<2Q', out_b[off:off + 16]))
                ok = got == want
                yield Check(name, 'match' if ok else 'fail',
                            [] if ok else [f'got {[hex(x) for x in got]}, want {[hex(x) for x in want]}'])
            else:
                _, _, off, inputs, scalar, _ = spec
                words = list(struct.unpack('<4I', out_b[off:off + 16]))
                probs = []
                deviated = False
                for j, (x, w) in enumerate(inputs):
                    outcome, why = _approx_judge(kind, x, w, words[j], vm)
                    if outcome == 'fail':
                        probs.append(f'lane {j} ({x:#010x}): {why}')
                    elif outcome == 'deviated':
                        deviated = True
                if scalar and words[1:] != [FILL] * 3:
                    probs.append(f'upper lanes {[hex(v) for v in words[1:]]}, want {FILL:#x}')
                if probs:
                    yield Check(name, 'fail', probs)
                elif deviated:
                    yield Check(name, 'excluded', ['deviated as documented: nan-results'])
                else:
                    yield Check(name, 'match', [])
