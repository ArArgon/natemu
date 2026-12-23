#!/usr/bin/env python3
"""RCPPS/RCPSS/RSQRTPS/RSQRTSS and their VEX forms on the inputs whose result the Intel SDM fixes, with the expected
bits written here (no reference machine). One natemu `run-program` per instruction form (each also with one register as
source and destination, `FORM-same`); each input is a check.

The SDM (RCPPS, RSQRTPS): a 0.0 source gives infinity of its sign; a denormal source is treated as 0.0; RSQRT of a
negative value (not -0.0) gives the floating-point indefinite (0xffc00000); an SNaN source gives the quieted NaN, a
QNaN source itself; RCP flushes tiny results to 0.0 of the source's sign. A source up to 1.11111111110100000000000b *
2^125 never gives a tiny RCP result, one from 1.00000000000110000000001b * 2^126 always does (the SDM prints the two
directions reversed; this is the arithmetic reading). Other results are approximations: |relative error| <= 1.5 *
2^-12, checked as such. The approximation instructions set no MXCSR flags and ignore its rounding control.
In fast mode without FEAT_AFP one result differs, as documented (tests/lib/fp_deviations.py, `nan-results`): RSQRT of a
negative value gives the positive NaN 0x7fc00000; that value and no other passes there.
"""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
from testkit import program_harness  # noqa: E402
import json
import pathlib
import sys
from fractions import Fraction as Fr
from testkit.driver import Check, Driver, Group, Run

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import ref  # noqa: E402
import fp_deviations as dev  # noqa: E402
import program_judge  # noqa: E402

INF, NINF, INDEFINITE = 0x7f800000, 0xff800000, 0xffc00000
# The one documented difference here (fp_deviations `nan-results`, fast mode without AFP): RSQRT's default NaN has the
# other sign. Propagated NaNs are x86's.
POSITIVE_NAN = 0x7fc00000
BOUND = Fr(3, 2) / 2 ** 12
NO_TINY_BELOW = Fr(int('1' + '11111111110100000000000', 2), 2 ** 23) * 2 ** 125
TINY_FROM = Fr(int('100000000000110000000001', 2), 2 ** 23) * 2 ** 126

# (source bits, expected): an int is the exact result; 'approx' a result within the bound; 'approx-or-zero' RCP's
# implementation-defined tiny band (0.0 of the source's sign, or a result within the bound).
RCP = [
    (0x00000000, INF), (0x80000000, NINF),                          # 0.0: infinity of its sign
    (0x00000001, INF), (0x807fffff, NINF), (0x00400000, INF),       # denormals count as 0.0
    (0x7f800000, 0x00000000), (0xff800000, 0x80000000),             # 1/inf = 0
    (0x7fc00000, 0x7fc00000), (0xffc12345, 0xffc12345),             # QNaN: itself
    (0x7fa00000, 0x7fe00000), (0xff800001, 0xffc00001),             # SNaN: quieted
    (0x7f7fffff, 0x00000000), (0xff7fffff, 0x80000000),             # largest finite: tiny, flushed
    (0x7f000000, 0x00000000), (0x7e801000, 0x00000000),             # 2^127; just above the band: flushed
    (0x7e800000, 'approx-or-zero'), (0xfe800000, 'approx-or-zero'),  # 2^126: the band
    (0x7e000000, 'approx'), (0x00800000, 'approx'),                 # 2^125: never tiny; smallest normal: 2^126
    (0x3f800000, 'approx'), (0x40400000, 'approx'), (0xc0a00000, 'approx'), (0x3dcccccd, 'approx'),
]
RSQRT = [
    (0x00000000, INF), (0x80000000, NINF),                          # 0.0: infinity of its sign
    (0x00000001, INF), (0x80000001, NINF), (0x007fffff, INF),       # denormals count as 0.0
    (0x7f800000, 0x00000000), (0xff800000, INDEFINITE),             # +inf: 0; -inf: negative
    (0xbf800000, INDEFINITE), (0xff7fffff, INDEFINITE),             # negative normals
    (0x7fc00000, 0x7fc00000), (0x7fa00000, 0x7fe00000),             # QNaN itself; SNaN quieted
    (0x3f800000, 'approx'), (0x40800000, 'approx'), (0x40000000, 'approx'),
    (0x00800000, 'approx'), (0x7f7fffff, 'approx'), (0x3c23d70a, 'approx'),
]


def value(b: int) -> Fr:
    e, m = b >> 23 & 0xff, b & 0x7fffff
    v = Fr(m, 2 ** 23) * Fr(2) ** -126 if e == 0 else (1 + Fr(m, 2 ** 23)) * Fr(2) ** (e - 127)
    return -v if b >> 31 else v


def within(kind: str, x: int, v: int) -> bool:
    if v >> 23 & 0xff in (0, 0xff) or (kind == 'rcp' and v >> 31 != x >> 31) or (kind == 'rsqrt' and v >> 31):
        return False
    q = abs(value(v)) * abs(value(x)) if kind == 'rcp' else value(v) ** 2 * value(x)
    return ((1 - BOUND) <= q <= (1 + BOUND)) if kind == 'rcp' else ((1 - BOUND) ** 2 <= q <= (1 + BOUND) ** 2)


def check(kind: str, x: int, want, got: int) -> str | None:
    if isinstance(want, int):
        return None if got == want else f'{got:#010x}, the SDM gives {want:#010x}'
    if want == 'approx-or-zero' and got == (x >> 31) << 31: return None
    return None if within(kind, x, got) else f'{got:#010x} is not within 1.5 * 2^-12 of the true value'


IN, OUT, SCALAR_DEST = 0x200000, 0x200400, 0x200800
FILL = 0x5a5a5a5a      # the upper lanes a scalar form keeps


def judge(kind: str, x: int, want, got: int, report: dict) -> tuple[str, str | None]:
    """('ok' | 'deviated' | 'fail', problem or None) for the result `got` of source `x` in the run `report`."""
    why = check(kind, x, want, got)
    if want != INDEFINITE:
        return ('fail' if why else 'ok'), why
    out, note = dev.verdict('nan-results', report, got, INDEFINITE, POSITIVE_NAN)
    if out == 'ok': return out, None
    if out == 'deviated': return out, f'{why} (documented deviation nan-results: fast mode, no AFP)'
    return out, f'{why}; {note}' if note else why


def program(name: str, table) -> tuple[dict, list]:
    """A straight-line program applying the form `name` to every source of `table` (four lanes per packed operation, one per
    scalar), storing each result at OUT + 16 * i; also returns, per store, which inputs its lanes hold. A name ending in
    `-same` uses one register as source and destination (natemu's code differs: the source dies in the instruction)."""
    form, same = name.removesuffix('-same'), name.endswith('-same')
    srcs = [x for x, _ in table]
    asm, lanes = [], []
    scalar = form.endswith('ss')
    groups = [[x] for x in srcs] if scalar else [srcs[i:i + 4] for i in range(0, len(srcs), 4)]
    data_in = bytearray()
    for g in groups:
        data_in += b''.join(x.to_bytes(4, 'little') for x in (g + [0x3f800000] * 4)[:4])     # pad lanes: 1.0
    for i, g in enumerate(groups):
        src, dst = IN + 16 * i, OUT + 16 * i
        asm.append(f'movdqu xmm0, xmmword ptr [{src}]')
        if same:
            if scalar:   # lane 0 the source, the upper lanes FILL
                asm += [f'movdqu xmm1, xmmword ptr [{SCALAR_DEST}]', 'insertps xmm1, xmm0, 0']
                asm.append(f'{form} xmm1, xmm1, xmm1' if form.startswith('v') else f'{form} xmm1, xmm1')
            else:
                asm += [f'{form} xmm0, xmm0', 'movdqa xmm1, xmm0']
        elif scalar:
            asm.append(f'movdqu xmm1, xmmword ptr [{SCALAR_DEST}]')
            # the upper lanes come from the destination (SSE) or the first source (VEX): both are xmm1 here
            asm.append(f'{form} xmm1, xmm1, xmm0' if form.startswith('v') else f'{form} xmm1, xmm0')
        else:
            asm.append(f'{form} xmm1, xmm0')
        asm.append(f'movdqu xmmword ptr [{dst}], xmm1')
        lanes.append(g)
    code = ref.assemble('\n'.join(asm)).hex()
    memory = [{'addr': hex(IN), 'data': bytes(data_in).ljust(0x400, b'\0').hex()},
              {'addr': hex(OUT), 'data': bytes(16 * len(groups)).hex()},
              {'addr': hex(SCALAR_DEST), 'data': (FILL.to_bytes(4, 'little') * 4).hex()}]
    p = {'name': f'approx-special-{name}', 'code': code, 'rip': '0x100000', 'gpr': ['0x0'] * 16, 'rflags': '0x2',
         'memory': memory, 'insns': [{'op': a.split()[0], 'sse': True} for a in asm], 'sse': True,
         'avx': form.startswith('v')}
    return p, lanes


FORMS = [('rcpps', 'rcp', RCP), ('vrcpps', 'rcp', RCP), ('rcpss', 'rcp', RCP), ('vrcpss', 'rcp', RCP),
         ('rsqrtps', 'rsqrt', RSQRT), ('vrsqrtps', 'rsqrt', RSQRT), ('rsqrtss', 'rsqrt', RSQRT), ('vrsqrtss', 'rsqrt', RSQRT)]
FORMS += [(f + '-same', k, t) for f, k, t in FORMS]


def self_check() -> None:
    assert check('rcp', 0x3f800000, 'approx', 0x3f800000) is None and check('rcp', 0x3f800000, 'approx', 0x3f801000)
    assert check('rcp', 0x7e800000, 'approx-or-zero', 0) is None and check('rcp', 0x00000001, INF, 0x7f000000)
    assert check('rsqrt', 0x40800000, 'approx', 0x3f000000) is None
    m2, m4 = {'afp': False, 'fp': 'fast'}, {'afp': True, 'fp': 'fast'}
    minus_one = 0xbf800000
    assert judge('rsqrt', minus_one, INDEFINITE, POSITIVE_NAN, m2)[0] == 'deviated'
    assert all(judge('rsqrt', minus_one, INDEFINITE, got, m2)[0] == 'fail' for got in (0x7fc12345, INDEFINITE, 0x7fa00000))
    assert judge('rsqrt', minus_one, INDEFINITE, INDEFINITE, m4)[0] == 'ok' and judge('rsqrt', minus_one, INDEFINITE, POSITIVE_NAN, m4)[0] == 'fail'
    assert judge('rcp', 0x7fa00000, 0x7fe00000, 0x7fa00000, m2)[0] == 'fail'     # an SNaN left unquieted
    assert judge('rcp', 0xffc12345, 0xffc12345, 0x7fc12345, m2)[0] == 'fail'     # a propagated NaN's sign lost
    assert TINY_FROM > NO_TINY_BELOW and NO_TINY_BELOW < 2 ** 126 < TINY_FROM


def checks_of(form, table, lanes) -> list[str]:
    names = [f'{form}/{x:#010x}' for x, _ in table]
    return names + ([f'{form}/{g[0]:#010x}/upper' for g in lanes] if form.removesuffix('-same').endswith('ss') else [])


def rows(r, form, kind, table, lanes) -> list[dict]:
    """The rows of the form's one run `r`: one per source, and one for a scalar form's upper lanes; of a run that did
    not get to its end, a failed one per check."""
    want, names = dict(table), checks_of(form, table, lanes)
    if r.status != 0:
        return [{'name': n, 'ok': False, 'problems': [f'natemu-host exit {r.status}: {r.stderr[-300:]}']} for n in names]
    vm = json.loads(r.stdout)
    if vm.get('stop') != 'reached':
        return [{'name': n, 'ok': False, 'problems': [f"stopped {vm.get('stop')} {vm.get('reason')}"]} for n in names]
    out = next(bytes.fromhex(m['data']) for m in vm['memory'] if ref.num(m['addr']) == OUT)
    res = []
    for i, g in enumerate(lanes):
        words = [int.from_bytes(out[16 * i + 4 * j:16 * i + 4 * j + 4], 'little') for j in range(4)]
        for j, x in enumerate(g):
            outcome, why = judge(kind, x, want[x], words[j], vm)
            r = {'name': f'{form}/{x:#010x}', 'ok': outcome == 'ok', 'problems': [why] if why else []}
            if outcome == 'deviated': r['outcome'] = 'deviated'
            res.append(r)
        if form.removesuffix('-same').endswith('ss'):
            kept = words[1:] == [FILL] * 3
            res.append({'name': f'{form}/{g[0]:#010x}/upper', 'ok': kept,
                        'problems': [] if kept else [f'upper lanes {[hex(w) for w in words[1:]]}, the destination kept {FILL:#x}']})
    return res


class ApproxSpecial(Driver):
    """One group per instruction form: a check per source (`FORM/BITS`) and, for a scalar form, one per source for the
    upper lanes it keeps (`FORM/BITS/upper`)."""

    def groups(self, ctx, case):
        self_check()
        for form, kind, table in FORMS:
            p, lanes = program(form, table)
            yield Group(form, tuple(checks_of(form, table, lanes)), (Run(form, program_judge.description(p), tuple(program_harness.CODE_SHAPE)),), (kind, table, lanes))

    def judge(self, ctx, case, group, results):
        for r in rows(results[group.name], group.name, *group.data):
            yield Check(r['name'], r.get('outcome') or ('match' if r['ok'] else 'fail'), r['problems'])
