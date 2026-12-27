#!/usr/bin/env python3
"""Data moved through the x87 registers arrives unchanged, in fast mode too, whose registers hold doubles: 64-bit integers
loaded with FILD and stored with FISTP or FISTTP, 80-bit values loaded and stored with FLD and FSTP m80, in every order, with
exchanges, duplicates, branches and state saves between. The `trap` patterns load an integer and then put an
equal double in the same register another way: the store must give that double, not the integer that was there. The `result`
patterns compute with a loaded integer: the store must give the result, in fast mode the one doubles have."""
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

SRC, DST, SAVE = 0x200000, 0x201000, 0x202000       # tables of 16-byte items; FXSAVE and FNSAVE images
M = 1 << 64
INTEGERS = [0, 1, M - 1, 2**53 - 1, 2**53, 2**53 + 1, M - 2**53 - 1, 2**62 + 1, 2**63 - 1, 2**63, 2**63 + 1, 2**63 - 513, 2**63 - 512,
            0x123456789abcdef1, 0x3ff0000000000001, 0xbff0000000000001, 0x7ff8000000000001, 0xfff0dead0000beef]
r = random.Random(8087)
INTEGERS += [r.getrandbits(64) for _ in range(14)]
REGISTERS = [(1 << 63 | 1, 0x3fff), (0xc90fdaa22168c235, 0x4000), (0xc90fdaa22168c235, 0xc000), (M - 1, 0x7ffe), (M - 1, 0xfffe), (1 << 63, 1),
             (1, 0), (1 << 62 | 5, 0x8000), (0, 0), (0, 0x8000), (1 << 63, 0x7fff), (1 << 63, 0xffff), (3 << 62 | 0x1234567, 0x7fff),
             (3 << 62 | 1, 0xffff), (1 << 63 | 0x400, 0x3c00), (1 << 63 | 0x7ff, 0x43fe)]
REGISTERS += [(r.getrandbits(64) | 1 << 63, r.randrange(1, 0x7fff) | r.getrandbits(1) << 15) for _ in range(16)]
src = lambda i: f'[{SRC + 16 * i}]'
dst = lambda i: f'[{DST + 16 * i}]'


def pattern(name, load, store, pop='fstp st(0)'):
    """The code that copies items 0..7 by the pattern `name`, `load`/`store` making the instruction for an address."""
    L, S = (lambda i: load(src(i))), (lambda i: store(dst(i)))
    each = lambda f: [x for i in range(8) for x in f(i)]
    if name == 'pair': return each(lambda i: [L(i), S(i)])
    if name == 'apart': return each(lambda i: [L(i), 'add ebx, 3', 'mov ecx, ebx', S(i)])
    if name == 'bulk-2': return [x for i in range(0, 8, 2) for x in (L(i), L(i + 1), S(i + 1), S(i))]
    if name == 'bulk-8': return [L(i) for i in range(8)] + [S(i) for i in reversed(range(8))]
    if name == 'exchange': return [x for i in range(0, 8, 2) for x in (L(i), L(i + 1), 'fxch st(1)', S(i), S(i + 1))]
    if name == 'exchange-far': return [L(i) for i in range(8)] + ['fxch st(5)', 'fxch st(2)', 'fxch st(5)', 'fxch st(2)', 'fxch st(5)', 'fxch st(2)'] + [S(i) for i in reversed(range(8))]
    if name == 'duplicate': return each(lambda i: [L(i), 'fld st(0)', S(i), pop])
    if name == 'duplicate-kept': return each(lambda i: [L(i), 'fld st(0)', pop, S(i)])
    if name == 'move': return each(lambda i: ['fldz', L(i), 'fstp st(1)', S(i)])
    if name == 'conditional-move': return each(lambda i: [L(i), 'fldz', 'cmp eax, eax', 'fcmove st(0), st(1)', S(i), pop])
    if name == 'branch': return each(lambda i: [L(i), f'jmp 7f', '7:', S(i)])
    if name == 'bulk-branch': return [L(i) for i in range(8)] + ['jmp 7f', '7:'] + [S(i) for i in reversed(range(8))]
    if name == 'beside-arithmetic': return each(lambda i: ['fld1', 'fld1', L(i), 'fxch st(1)', 'fadd st(0), st(2)', 'fxch st(1)', S(i), pop, pop])
    if name == 'duplicate-bulk':
        # (four values twice, saved and restored; one set is stored and four more loaded while the other set lives)
        down = lambda *r: [S(i) for i in reversed(range(*r))]
        return [L(i) for i in range(4)] + ['fld st(3)'] * 4 + [f'fxsave [{SAVE}]', 'fninit', f'fxrstor [{SAVE}]'] + down(4) + [L(i) for i in range(4, 8)] + down(4, 8) + down(4)
    if name == 'fxsave': return [L(i) for i in range(8)] + [f'fxsave [{SAVE}]', 'fninit', f'fxrstor [{SAVE}]'] + [S(i) for i in reversed(range(8))]
    if name == 'fnsave': return [L(i) for i in range(8)] + [f'fnsave [{SAVE}]', f'frstor [{SAVE}]'] + [S(i) for i in reversed(range(8))]
    if name == 'environment': return each(lambda i: [L(i), f'fnstenv [{SAVE}]', f'fldenv [{SAVE}]', S(i)])
    if name == 'rounding-changed': return each(lambda i: [L(i), f'fldcw word ptr [{SAVE + 0x800 + 2 * (i % 4)}]', S(i)])
    raise KeyError(name)


# An integer's register given the equal double again: (code before the store, the store's result from the double).
TRAPS = {
    'trap-reloaded': lambda i: [f'fild qword ptr {src(i)}', 'fstp st(0)', f'fld qword ptr [{SAVE + 0x900 + 8 * i}]'],
    'trap-under': lambda i: [f'fild qword ptr {src(i)}', f'fld qword ptr [{SAVE + 0x900 + 8 * i}]', 'fstp st(1)'],
    'trap-stored': lambda i: [f'fild qword ptr {src(i)}', f'fstp qword ptr [{SAVE + 0xa00}]', f'fld qword ptr [{SAVE + 0xa00}]'],
    'trap-mmx': lambda i: [f'fild qword ptr {src(i)}', f'movq mm7, qword ptr [{SAVE + 0x900 + 8 * i}]', 'emms', 'fstp st(0)', f'fld qword ptr [{SAVE + 0x900 + 8 * i}]'],
}
# What an operation makes of the loaded integer: (code between the load and the store, the exact result).
RESULTS = {
    'sum': (['fldz', 'fxch st(1)', 'fadd st(0), st(1)'], lambda v: v),
    'sum-under': (['fldz', 'faddp st(1), st(0)', 'fld st(0)'], lambda v: v),
    'difference': (['fldz', 'fxch st(1)', 'fsub st(0), st(1)'], lambda v: v),
    'product': (['fld1', 'fxch st(1)', 'fmul st(0), st(1)'], lambda v: v),
    'quotient': (['fld1', 'fxch st(1)', 'fdiv st(0), st(1)'], lambda v: v),
    'negated': (['fchs', 'fld st(0)'], lambda v: -v),
    'absolute': (['fabs', 'fld st(0)'], abs),
    'rounded': (['frndint', 'fld st(0)'], lambda v: v),
    'replaced': (['fstp st(0)', 'fld1', f'fld dword ptr [{SAVE + 0x980}]'], lambda v: 2),   # (1.5)
}
NAMES = ['pair', 'apart', 'bulk-2', 'bulk-8', 'exchange', 'exchange-far', 'duplicate', 'duplicate-kept', 'move', 'conditional-move', 'branch',
         'bulk-branch', 'beside-arithmetic', 'duplicate-bulk', 'fxsave', 'fnsave', 'environment', 'rounding-changed']
FORMS = {'fild-fistp': (lambda a: f'fild qword ptr {a}', lambda a: f'fistp qword ptr {a}'),
         'fild-fisttp': (lambda a: f'fild qword ptr {a}', lambda a: f'fisttp qword ptr {a}'),
         'm80': (lambda a: f'fld tbyte ptr {a}', lambda a: f'fstp tbyte ptr {a}')}


def signed(v): return v - M if v >> 63 else v


def stored(d):
    """What FISTP m64 stores for the integral value `d`."""
    return d % M if -2**63 <= d < 2**63 else 2**63


def expected(name, v, fast):
    """The item FISTP or FSTP stores for the loaded item `v`."""
    if name in TRAPS: return (stored(int(float(signed(v)))),)
    if '-of-' in name: return (stored((lambda x: int(float(x)) if fast else x)(RESULTS[name.split('-of-')[0]][1](signed(v)))),)
    return v if isinstance(v, tuple) else (v,)


def program(bits, form, name, values):
    lines = TRAPS[name] if name in TRAPS else None
    if '-of-' in name:
        between, control = RESULTS[name.split('-of-')[0]][0], 0x808 if name.endswith('unmasked') else 0x800
        later = ['jmp 7f', '7:'] if name.endswith('later') else []       # (stored by another block, which has only the register to go by)
        code = [f'fldcw word ptr [{SAVE + control}]'] + [x for i in range(8) for x in (f'fild qword ptr {src(i)}', *between, *later, f'fistp qword ptr {dst(i)}', 'fstp st(0)')]
    else:
        code = [x for i in range(8) for x in (*lines(i), f'fistp qword ptr {dst(i)}')] if lines else pattern(name, *FORMS[form])
    text = '\n'.join([f'.code{bits}', 'fninit', *code, f'fnstsw word ptr [{SAVE + 0xb00}]'])
    item = lambda v: struct.pack('<QHxxxxxx', *v) if isinstance(v, tuple) else struct.pack('<QQ', v, 0)
    save = bytearray(4096)
    struct.pack_into('<5H', save, 0x800, *(0x37f | rc << 10 for rc in range(4)), 0x377)     # (the last: overflow unmasked)
    struct.pack_into('<f', save, 0x980, 1.5)
    if not isinstance(values[0], tuple): struct.pack_into('<8d', save, 0x900, *(float(signed(v)) for v in values))
    return program_judge.description({
        'code': ref.assemble(text).hex(), 'rip': '0x100000', 'gpr': ['0x0'] * 16, 'rflags': '0x2', 'sse': True,
        'memory': [{'addr': hex(SRC), 'data': b''.join(map(item, values)).ljust(4096, b'\0').hex()},
                   {'addr': hex(DST), 'data': bytes(4096).hex()}, {'addr': hex(SAVE), 'data': bytes(save).hex()}]}) + 'compat32\n' * (bits == 32)


class X87Copies(Driver):
    """A check per form and pattern; its runs copy the values eight at a time."""

    @dataclass
    class Params:
        max_block: int          # 1: one instruction per translated block

    def groups(self, ctx, case):
        for bits, form, name in [(b, *x) for b in (32, 64) for x in [(f, n) for f in FORMS for n in NAMES] + [('fild-fistp', n) for n in (*TRAPS, *(f'{x}-of-{y}' for x in RESULTS for y in ('integer', 'integer-unmasked', 'integer-later')))]]:
            values = REGISTERS if form == 'm80' else INTEGERS
            parts = [values[i:i + 8] for i in range(0, len(values), 8)]
            yield Group(f'{form}/{name}/{bits}', (), tuple(Run(f'part-{i}', program(bits, form, name, p), (*program_harness.CODE_SHAPE, *(('1',) if case.params.max_block else ()))) for i, p in enumerate(parts)), parts)

    def judge(self, ctx, case, group, results):
        problems, (form, name, _), fast = [], group.name.split('/'), case.launch.get('engine.fp') == 'fast'
        for i, values in enumerate(group.data):
            run = results[f'part-{i}']
            vm = run.report or {}
            if run.status != 0 or vm.get('stop') != 'reached':
                problems.append(f"part {i}: natemu-host exit {run.status}, stopped {vm.get('stop')} {vm.get('reason')}: {run.stderr[-300:]}")
                continue
            page = lambda at: next(bytes.fromhex(m['data']) for m in vm['memory'] if ref.num(m['addr']) == at)
            for k, v in enumerate(values):
                got = struct.unpack_from('<QH' if isinstance(v, tuple) else '<Q', page(DST), 16 * k)
                want = expected(name, v, fast)
                if got != want: problems.append(f'{[hex(x) for x in want]} arrived as {[hex(x) for x in got]}')
            status = struct.unpack_from('<H', page(SAVE), 0xb00)[0]
            # (Fast mode: PE at the load of an integer no double holds, where hardware sets it when a value is rounded.)
            flags = status & (0x5f if fast else 0x7f)
            if name not in TRAPS and '-of-' not in name and form != 'm80' and flags: problems.append(f'part {i}: exception flags {flags:#x} from exact copies')
        yield Check(group.name, 'fail' if problems else 'match', problems[:12], f'{len(problems)} wrong' if problems else '')
