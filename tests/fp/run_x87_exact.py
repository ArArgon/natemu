#!/usr/bin/env python3
"""x87 in accurate mode (80 bits) on random operands, against tests/fp/x87_reference.py: Python integers, no reference
machine and no stored answers. A guest loop applies one instruction to a table of register pairs and stores each result and status word.

Everything but the transcendental functions must match in every bit and exception flag, in every rounding mode, and the
arithmetic in every precision and with overflow and underflow unmasked, in 64-bit and in 32-bit code (which has sequences of its
own); C1, which natemu does not set for a result rounded up, is not compared (docs/design/floating-point.md). The transcendental functions must be within LIMIT of the true value (pi itself, not the CPU's 66-bit
pi: owner, December 26, 2026), in units in the last place; the Intel manual allows 1 and 1.5."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import pathlib
import random
import struct
import sys
from dataclasses import dataclass

from testkit import program_harness
from testkit.driver import Check, Driver, Group, Run

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import program_judge  # noqa: E402
import ref  # noqa: E402
import x87_reference as x87  # noqa: E402

LIMIT = (0.51, 1.01)            # round to nearest; the other modes
TABLE, STRIDE = 0x200000, 48    # x, y (16 bytes each), result (10), status word
# instruction -> (its text, what it leaves above the result: popped after the status word is stored)
TRUE = {'fsin': 'fsin', 'fcos': 'fcos', 'fptan': 'fptan', 'fpatan': 'fpatan', 'fyl2x': 'fyl2x', 'fyl2xp1': 'fyl2xp1', 'f2xm1': 'f2xm1'}
EXACT = {'fadd': 'fadd st(0), st(1)', 'fsub': 'fsub st(0), st(1)', 'fmul': 'fmul st(0), st(1)', 'fdiv': 'fdiv st(0), st(1)',
         'fsqrt': 'fsqrt', 'frndint': 'frndint', 'fst64': 'fst qword ptr [{at} + 32]', 'fst32': 'fst dword ptr [{at} + 32]',
         'fist16': 'fist word ptr [{at} + 32]', 'fist32': 'fist dword ptr [{at} + 32]', 'fist64': 'fld st(0)\n fistp qword ptr [{at} + 32]',
         'fistt16': 'fld st(0)\n fisttp word ptr [{at} + 32]', 'fistt32': 'fld st(0)\n fisttp dword ptr [{at} + 32]',
         'fistt64': 'fld st(0)\n fisttp qword ptr [{at} + 32]', 'fcom': 'fcom st(1)', 'fucom': 'fucom st(1)',
         'fprem': 'fprem', 'fprem1': 'fprem1', 'fscale': 'fscale', 'fxtract': 'fxtract', 'fxtract-exponent': 'fxtract\n fxch st(1)',
         **{c: c for c in x87.CONSTANTS}}
STORES = tuple(op for op in EXACT if op.startswith('fist') or op in ('fst64', 'fst32'))
UNMASKED = ('fadd', 'fsub', 'fmul', 'fdiv', 'fscale')
PRECISION = {64: 3, 53: 2, 24: 0}
MODES = ('nearest', 'down', 'up', 'zero')


def reg(r, lo, hi):
    return r.getrandbits(64) | 1 << 63, 16383 + r.randint(lo, hi) | r.getrandbits(1) << 15


def near_half_pi(r):
    """A register next to a multiple of pi/2, up to 2^63."""
    k = r.randrange(1, 1 << r.randrange(1, 63))
    v = x87.pi(200) * k
    m = (v >> v.bit_length() - 64) + r.randint(-3, 3)
    return min(max(m, 1 << 63), (1 << 64) - 1), 16383 + v.bit_length() - 202 | r.getrandbits(1) << 15


def operands(op, r, i):
    x, y, kind = reg(r, -60, 3), reg(r, -60, 60), i % 4
    if op in ('fsin', 'fcos', 'fptan'):
        x = [x, reg(r, 3, 62), near_half_pi(r), reg(r, -16000, -60)][kind]
    elif op == 'fpatan':
        x, y = (reg(r, -3, 3), reg(r, -3, 3)) if kind == 0 else (reg(r, -60, 60), y)
    elif op == 'fyl2x':
        near = 1 << 63 | r.getrandbits(63) >> r.randrange(8, 58)
        x = [reg(r, -8000, 8000), reg(r, -1, 0), (near, 16383), ((3 << 63) - 1 - near, 16382)][kind]
        x = x[0], x[1] & 0x7fff
        if x == (1 << 63, 16383): x = 1 << 63 | 1, 16383        # (log2(1) = 0 has no last place)
    elif op == 'fyl2xp1':
        x = reg(r, -60 if kind == 0 else -6, -3)
    elif op == 'f2xm1':
        x = reg(r, -60 if kind == 0 else -3, -1)
    if i % 16 == 9 and op != 'fyl2x': x = r.getrandbits(63) >> r.randrange(63) or 1, x[1] & 0x8000        # denormal
    elif op in ('fyl2x', 'fyl2xp1') and i & 4: y = 1 << 63, 16383
    if op in TRUE: return x, y
    # Arithmetic: any exponent, near each other, short numbers (exact results and ties), zeros, infinities and denormals.
    def one():
        k = r.randrange(18)
        s = r.getrandbits(1) << 15
        if k == 0: return 0, s
        if k == 1: return 1 << 63, s | 0x7fff
        if k == 2: return r.getrandbits(63) >> r.randrange(63) or 1, s
        if k == 3: return reg(r, -16382, 16383)
        if k < 9: return (1 << 63 | r.getrandbits(64) & -1 << r.randrange(64)) & (1 << 64) - 1, reg(r, -70, 70)[1]
        if k == 16: return r.getrandbits(63) | 1 << 63, s                                              # pseudo-denormal
        if k == 17: return (r.getrandbits(62) or 1) | 1 << 63 | r.getrandbits(1) << 62, s | 0x7fff      # NaN
        return reg(r, -3, 3)
    x, y = one(), one()
    if op.startswith('fist') and kind: x = x[0] | 1 << 63, reg(r, -3, int(op[-2:]) + 1)[1]
    elif op.startswith('fprem') and abs((x[1] & 0x7fff) - (y[1] & 0x7fff)) > 60 or op.startswith('fprem') and kind:
        x, y = reg(r, -30, 30), reg(r, -30, 30)
    elif op == 'fscale' and kind: y = reg(r, -2, 15)
    elif op in ('fcom', 'fucom') and kind == 0: y = x
    if op in ('fst64', 'fst32') and kind < 2:                    # around the format's ends
        lo, hi = ((-1080, -1015), (1020, 1026)) if op == 'fst64' else ((-155, -120), (124, 130))
        x = x[0] | 1 << 63, reg(r, *(lo if kind else hi))[1]
    elif op == 'frndint' and kind: x = x[0] | 1 << 63, reg(r, -3, 66)[1]
    elif op == 'fmul' and kind == 0: x, y = reg(r, -8300, -8100), reg(r, -8300, -8100)
    elif op == 'fmul' and kind == 1: x, y = reg(r, 8180, 8200), reg(r, 8180, 8200)
    elif op == 'fdiv' and kind == 0: x, y = reg(r, -8300, -8100), reg(r, 8100, 8300)
    elif op == 'fadd' and kind == 0 and x[1] & 0x7fff != 0x7fff: y = x[0] ^ r.getrandbits(3), x[1] ^ 0x8000     # cancellation
    return x, y


def table(name, count):
    """`name` is op/rounding/precision, then 32-bit for 32-bit code and unmasked for OE and UE unmasked."""
    op, mode, bits, *more = name.split('/')
    r = random.Random(name)
    return op, MODES.index(mode), int(bits), more, [operands(op, r, i) for i in range(count)]


def program(name, count):
    op, rc, bits, more, rows = table(name, count)
    store, at, control = op in STORES, 'esi' if '32-bit' in more else 'rsi', 0x27 if 'unmasked' in more else 0x3f
    text = f"""
        .code{32 if '32-bit' in more else 64}
        mov {at}, {TABLE}
        mov ecx, {count}
        mov dword ptr [{TABLE - 16}], {control | PRECISION[bits] << 8 | rc << 10}
    1:  fninit
        fldcw word ptr [{TABLE - 16}]
        fld tbyte ptr [{at} + 16]
        fld tbyte ptr [{at}]
        fnclex
        {(TRUE | EXACT)[op].format(at=at)}
        fnstsw word ptr [{at} + 42]
        fnclex
        {'fstp st(0)' if op == 'fptan' or store else ''}
        fstp tbyte ptr [{at} + {16 if store else 32}]
        add {at}, {STRIDE}
        dec ecx
        jnz 1b"""
    pack = lambda v: struct.pack('<QHxxxxxx', *v)
    data = b''.join(pack(x) + pack(y) + bytes(16) for x, y in rows)
    return program_judge.description({
        'code': ref.assemble(text).hex(), 'rip': '0x100000', 'gpr': ['0x0'] * 16, 'rflags': '0x2', 'sse': True,
        'memory': [{'addr': hex(TABLE - 4096), 'data': bytes(4096).hex()}, {'addr': hex(TABLE), 'data': data.hex()}]}) + 'compat32\n' * ('32-bit' in more)


def judge(name, count, out):
    """The problems of the run whose table reads `out` at the end, and the largest error of a transcendental function."""
    op, rc, bits, more, rows = table(name, count)
    problems, worst = [], 0.0
    for i, (x, y) in enumerate(rows):
        m, se, sw = struct.unpack_from('<QHH', out, i * STRIDE + 32)
        where = f'{op}({x[0]:#018x}:{x[1]:04x}, {y[0]:#018x}:{y[1]:04x}): {m:#018x}:{se:04x} status {sw:#06x}'
        if op in TRUE:
            e = x87.error(x87.true_value(op, x, y), (m, se)) if se & 0x7fff != 0x7fff else float('inf')
            worst = max(worst, e)
            want = x87.DE * (x87.denormal(x) or op in ('fpatan', 'fyl2x', 'fyl2xp1') and x87.denormal(y)) | x87.UE * (x87.denormal((m, se)) and not m >> 63) | x87.PE
            if op == 'fyl2x' and not x[0] & x[0] - 1: sw |= x87.PE         # (a power of two: may be exact)
            if e > LIMIT[rc != 0] or sw & 0x3f != want: problems.append(f'{where}: {e:.4f} units from the true value')
            continue
        want, flags = x87.arithmetic(op, x, y, rc, bits, x87.OE | x87.UE if 'unmasked' in more else 0)
        got = None if want is None else m if op in STORES else (m, se)
        mask = 0x3f | (x87.C0 | x87.C2 | x87.C3 if want is None or op.startswith('fprem') and not flags & x87.IE else 0)
        if got != want or (sw ^ flags) & mask:
            shown = str(want) if want is None else hex(want) if isinstance(want, int) else f'{want[0]:#018x}:{want[1]:04x}'
            problems.append(f'{where}: want {shown} flags {flags:#x}')
    return problems, worst


class X87Exact(Driver):
    @dataclass
    class Params:
        count: int              # operand pairs per check

    def groups(self, ctx, case):
        names = [f'{op}/{mode}/64' for op in (*TRUE, *EXACT) for mode in MODES]
        names += [f'{op}/{mode}/{bits}' for op in ('fadd', 'fsub', 'fmul', 'fdiv', 'fsqrt') for mode in MODES for bits in (53, 24)]
        names += [f'{op}/{mode}/64/unmasked' for op in UNMASKED for mode in MODES]
        names += [name.replace('/unmasked', '') + '/32-bit' + '/unmasked' * name.endswith('/unmasked') for name in names]
        for name in names:
            yield Group(name, (name,), (Run('run', program(name, case.params.count), tuple(program_harness.CODE_SHAPE)),))

    def judge(self, ctx, case, group, results):
        r = results['run']
        if r.status != 0 or (r.report or {}).get('stop') != 'reached':
            yield Check(group.name, 'fail', [f"natemu-host exit {r.status}, stopped {(r.report or {}).get('stop')} {(r.report or {}).get('reason')}: {r.stderr[-300:]}"])
            return
        out = next(bytes.fromhex(m['data']) for m in r.report['memory'] if ref.num(m['addr']) == TABLE)
        problems, worst = judge(group.name, case.params.count, out)
        note = f'largest error {worst:.4f} units' if worst else ''
        if problems: yield Check(group.name, 'fail', [f'{len(problems)} of {case.params.count} wrong', *problems[:5]], note)
        else: yield Check(group.name, note=note)
