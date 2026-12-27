"""What an 80-bit x87 instruction gives, computed with Python integers alone (no reference machine, no library): the
exact result, flags and C1 of the arithmetic (`arithmetic`), and the true value of the transcendental functions to about
150 bits (`true_value`), from which `error` measures a result in units in its last place. A register is (significand,
sign and exponent), as FSTP m80 stores it."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import functools
import math

IE, DE, ZE, OE, UE, PE, C0, C1, C2, C3 = 1, 2, 4, 8, 16, 32, 0x100, 0x200, 0x400, 0x4000
BIAS, INFINITY, INDEFINITE = 16383, (1 << 63, 0x7fff), (3 << 62, 0xffff)
NEAREST, DOWN, UP, ZERO = range(4)          # FCW.RC
P = 160                                     # fraction bits of the series


def number(r):
    """(negative, n, e): the finite register `r` is n * 2^e."""
    m, se = r
    return se >> 15, m, max(se & 0x7fff, 1) - BIAS - 63


def rounded(neg, n, e, sticky, rc, bits=64, emin=-16382, emax=16383, unmasked=0):
    """n * 2^e (a little more when `sticky`) rounded to `bits` bits: (n, e, flags), n = None for infinity. An
    overflow or underflow in `unmasked` gives the result with its exponent adjusted by 24576 (SDM Vol.1 8.5.4, 8.5.5)."""
    top = n.bit_length() - 1 + e
    def to(unit):
        s = unit - e
        q, rest = (n >> s, n & (1 << s) - 1) if s > 0 else (n << -s, 0)
        half = 1 << s - 1 if s > 0 else 0
        up = rc == NEAREST and s > 0 and (rest > half or rest == half and (sticky or q & 1)) or \
            (rest or sticky) and (rc == UP and not neg or rc == DOWN and neg)
        return q + bool(up), bool(rest or sticky), bool(up)
    if unmasked:
        q, inexact, up = to(top - (bits - 1))
        at = q.bit_length() - 1 + top - (bits - 1)
        for flag, by in ((OE, -24576),) * (at > emax) + ((UE, 24576),) * (at < emin):
            if unmasked & flag: return q, top - (bits - 1) + by, flag | PE * inexact | C1 * up
    unit = max(top, emin) - (bits - 1)
    assert not sticky or unit - e > 1, 'too few bits below the rounding position'
    q, inexact, up = to(unit)
    flags = PE * inexact | C1 * up
    if q and q.bit_length() - 1 + unit > emax:
        away = rc == NEAREST or rc == (DOWN if neg else UP)
        return (None if away else (1 << bits) - 1), emax - bits + 1, OE | PE | C1 * away
    if inexact and top < emin:              # tiny, judged after rounding as if the exponent had no bounds
        free = top - (bits - 1)
        if to(free)[0].bit_length() - 1 + free < emin: flags |= UE
    return q, unit, flags


def register(neg, n, e):
    if n is None: return INFINITY[0], INFINITY[1] | neg << 15
    if n == 0: return 0, neg << 15
    s = 64 - n.bit_length()
    s = min(s, e + 16382 + 63)              # a denormal keeps the smallest exponent
    n, e = (n << s, e - s) if s >= 0 else (n >> -s, e - s)
    return n, neg << 15 | (e + 63 + BIAS if n >> 63 else 0)


def memory(neg, n, e, bits, emin, emax):
    """The m32 or m64 image."""
    size, frac = {24: (32, 23), 53: (64, 52)}[bits]
    if n is None: return neg << size - 1 | (emax * 2 + 1) << frac
    if n == 0: return neg << size - 1
    s = min(bits - n.bit_length(), e - (emin - frac))
    n, e = (n << s, e - s) if s >= 0 else (n >> -s, e - s)
    return neg << size - 1 | ((e + frac + emax if n >> frac else 0) << frac) | n & (1 << frac) - 1


def nan(r): return r[1] & 0x7fff == 0x7fff and r[0] << 1 & (1 << 64) - 1 != 0


def denormal(r): return not r[1] & 0x7fff and r[0] != 0


def other(op, x, y, rc, bits=64, unmasked=0):
    """What `arithmetic` gives, for FPREM(1) (exponents less than 64 apart), FSCALE, FXTRACT, compares (flags alone) and
    integer stores (the memory image)."""
    inf, zero = (lambda r: r[1] & 0x7fff == 0x7fff), (lambda r: r[0] == 0)
    sx, m, i = number(x)
    sy, k, j = number(y)
    de = DE * (denormal(x) or op in ('fprem', 'fprem1', 'fscale', 'fcom', 'fucom') and denormal(y))
    done = lambda neg, n, e, f=0: (lambda q, e, g: (register(neg, q, e), f | g))(*(rounded(neg, n, e, 0, rc, unmasked=unmasked) if n else (0, 0, 0)))
    if op.startswith('fist'):
        size, chop = int(op[-2:]), op.startswith('fistt')
        q, inexact, up = (m << i, False, False) if i >= 0 else _to_integer(sx, m, i, ZERO if chop else rc) if m else (0, False, False)
        v = -q if sx else q
        if inf(x) or not -1 << size - 1 <= v < 1 << size - 1: return 1 << size - 1, IE
        return v & (1 << size) - 1, PE * inexact | C1 * up
    if op in ('fcom', 'fucom'):
        low = min(i, j)
        a, b = (-1) ** sx * (m << i - low), (-1) ** sy * (k << j - low)
        return None, de | (C3 if a == b else C0 if a < b else 0)
    if op.startswith('fxtract'):
        exponent = op.endswith('exponent')
        if zero(x): return ((1 << 63, 0xffff) if exponent else x), ZE
        if inf(x): return ((1 << 63, 0x7fff) if exponent else x), 0
        e = m.bit_length() - 1 + i
        return (register(int(e < 0), abs(e), 0) if exponent else (m << 64 - m.bit_length(), BIAS | sx << 15)), de
    if op == 'fscale':
        if inf(y): return (INDEFINITE, IE) if (inf(x) if sy else zero(x)) else (((0, sx << 15) if sy else (1 << 63, sx << 15 | 0x7fff)), de)
        if zero(x) or inf(x): return x, de
        n = min(k << j if j >= 0 else k >> -j, 100000)
        at = m.bit_length() - 1 + i + (-n if sy else n)
        for flag, beyond, value in ((OE, at > 16383 + 24576, (1 << 63, 0x7fff)), (UE, at < -16382 - 24576, (0, 0))):
            if beyond and unmasked & flag: return (value[0], value[1] | sx << 15), flag | PE | de
        return done(sx, m, i + (-n if sy else n), de)
    if inf(x) or zero(y): return INDEFINITE, IE
    if zero(x) or inf(y): return x, de
    low = min(i, j)
    a, b = m << i - low, k << j - low
    q, r = divmod(a, b)
    if op == 'fprem1' and (2 * r > b or 2 * r == b and q & 1): q, r, sx = q + 1, b - r, sx ^ 1
    return done(sx, r, low, de | C0 * (q >> 2 & 1) | C3 * (q >> 1 & 1) | C1 * (q & 1))


CONSTANTS = {'fldpi': lambda: (pi(200), -200), 'fldln2': lambda: (ln2(200), -200),
             'fldl2e': lambda: ((1 << 400) // ln2(200), -200), 'fldl2t': lambda: log2_10(), 'fldlg2': lambda: ((1 << 400) // log2_10()[0], -200)}


def log2_10():
    """log2(10) = 3 + 2 atanh(1/9) / ln 2, as (n, e)."""
    total, power, k = 0, (1 << 220) // 9, 0
    while power: total, power, k = total + power // (2 * k + 1), power // 81, k + 1
    return 3 * (1 << 200) + ((2 * total << 200) // (ln2(220))), -200


def arithmetic(op, x, y, rc, bits=64, unmasked=0):
    """(result, flags with C0..C3) of ST(0) = `x` op ST(1) = `y`. A store gives the memory image, a compare None."""
    if op in CONSTANTS:
        q, e, _ = rounded(0, *CONSTANTS[op](), 1, rc)
        return register(0, q, e), 0
    store, compare = op.startswith('fist') or op in ('fst64', 'fst32'), op in ('fcom', 'fucom')
    used = (x, y) if op in ('fadd', 'fsub', 'fmul', 'fdiv', 'fprem', 'fprem1', 'fscale', 'fcom', 'fucom') else (x,)
    nans = [r for r in used if nan(r)]
    if nans and not op.startswith('fist'):  # SDM Vol.1 table 4-7: a quiet NaN before a signalling one, then the larger significand
        signalling = [r for r in nans if not r[0] >> 62 & 1]
        flags = IE if signalling or op == 'fcom' else 0
        if compare: return None, flags | C0 | C2 | C3
        m, se = max([r for r in nans if r not in signalling] if len(signalling) == 1 and len(nans) == 2 else nans, key=lambda r: (r[0], -r[1]))
        m |= 1 << 62
        if op == 'fst64': return se >> 15 << 63 | 0x7ff << 52 | m >> 11 & (1 << 52) - 1, flags
        if op == 'fst32': return se >> 15 << 31 | 0xff << 23 | m >> 40 & (1 << 23) - 1, flags
        return (m, se), flags
    if nans: return 1 << int(op[-2:]) - 1, IE
    if not (op in ('fadd', 'fsub', 'fmul', 'fdiv', 'fsqrt', 'frndint') or store and op.startswith('fst')): return other(op, x, y, rc, bits, unmasked)
    inf = lambda r: r[1] & 0x7fff == 0x7fff
    zero = lambda r: r[0] == 0
    two = op in ('fadd', 'fsub', 'fmul', 'fdiv')
    if op == 'fsub': op, y = 'fadd', (y[0], y[1] ^ 0x8000)
    a, b, sx, sy = inf(x), two and inf(y), x[1] >> 15, y[1] >> 15
    de = DE * any(map(denormal, (x, y) if two else (x,)))
    if op in ('fst64', 'fst32'): de = 0
    invalid, sign = (INDEFINITE, IE), sx ^ sy
    if op == 'fadd':
        if a or b: return invalid if a and b and sx != sy else ((x if a else y), de)
        (sx, m, i), (sy, n, j) = number(x), number(y)
        low = min(i, j)
        t = (-1) ** sx * (m << i - low) + (-1) ** sy * (n << j - low)
        neg = t < 0 if t else sx if sx == sy and not (m or n) else rc == DOWN
        q, e, f = rounded(int(neg), abs(t), low, 0, rc, bits, unmasked=unmasked) if t else (0, 0, 0)
        return register(int(neg), q, e), f | de
    if op == 'fmul':
        if a or b: return invalid if zero(x) or zero(y) else ((INFINITY[0], INFINITY[1] | sign << 15), de)
        (_, m, i), (_, n, j) = number(x), number(y)
        q, e, f = rounded(sign, m * n, i + j, 0, rc, bits, unmasked=unmasked) if m * n else (0, 0, 0)
        return register(sign, q, e), f | de
    if op == 'fdiv':
        if a: return invalid if b else ((INFINITY[0], INFINITY[1] | sign << 15), de)
        if b: return (0, sign << 15), de
        if zero(y): return invalid if zero(x) else ((INFINITY[0], INFINITY[1] | sign << 15), ZE)
        (_, m, i), (_, n, j) = number(x), number(y)
        q, rest = divmod(m << 200, n)
        q, e, f = rounded(sign, q, i - j - 200, rest != 0, rc, bits, unmasked=unmasked) if m else (0, 0, 0)
        return register(sign, q, e), f | de
    if op == 'fsqrt':
        if zero(x): return x, 0
        if sx: return invalid
        if a: return x, 0
        _, m, i = number(x)
        shift = 200 + (i & 1)
        q = math.isqrt(m << shift)
        q, e, f = rounded(0, q, (i - shift) // 2, q * q != m << shift, rc, bits)
        return register(0, q, e), f | de
    if op == 'frndint':
        if a or zero(x): return x, 0
        _, m, i = number(x)
        if i >= 0: return x, de
        q, inexact, up = _to_integer(sx, m, i, rc)
        return register(sx, q, 0), PE * inexact | C1 * up | de
    form = {'fst64': (53, -1022, 1023), 'fst32': (24, -126, 127)}[op]
    if a: return memory(sx, None, 0, *form), 0
    _, m, i = number(x)
    q, e, f = rounded(sx, m, i, 0, rc, *form) if m else (0, 0, 0)
    return memory(sx, q, e, *form), f


def _to_integer(neg, n, e, rc):
    s = min(-e, n.bit_length() + 2)         # (all of it below a quarter: any such shift rounds alike)
    q, rest, half = n >> s, n & (1 << s) - 1, 1 << s - 1
    up = rc == NEAREST and (rest > half or rest == half and q & 1) or rest and rc == (DOWN if neg else UP)
    return q + bool(up), bool(rest), bool(up)


@functools.cache
def pi(bits):
    """floor(pi * 2^bits) or a few less (Machin)."""
    one = 1 << bits + 16
    def atan_inverse(n):
        total, power, k = 0, one // n, 1
        while power:
            total += power // k if k % 4 == 1 else -(power // k)
            power //= n * n
            k += 2
        return total
    return 4 * (4 * atan_inverse(5) - atan_inverse(239)) >> 16


@functools.cache
def ln2(bits):
    one, total, k = 1 << bits + 16, 0, 0
    power = one // 3                        # ln 2 = 2 atanh(1/3)
    while power:
        total += power // (2 * k + 1)
        power //= 9
        k += 1
    return 2 * total >> 16


def _scaled(n, e, extra=P + 32):
    """n * 2^e with about `extra` bits of n."""
    s = extra - n.bit_length()
    return (n << s, e - s) if s >= 0 else (n >> -s, e - s)


def _fixed(n, e):
    return n << e + P if e + P >= 0 else n >> -(e + P)


def _sin_cos(r2):
    """(sin(r) / r, cos(r)) with P fraction bits, r2 = r * r likewise."""
    s = c = 0
    for k in range(38, 0, -2):              # 38! is beyond 2^P for r <= pi / 4
        c = (1 << P) - (r2 * c >> P) // (k * (k - 1))
        s = (1 << P) - (r2 * s >> P) // (k * (k + 1))
    return s, c


def _atan(n, e):
    """atan(n * 2^e) as (n, e), n * 2^e <= 1."""
    factor, one = 1 << P, 1 << P
    n, e = _scaled(n, e)
    for _ in range(3):                      # atan(t) = 2 atan(t / (1 + sqrt(1 + t^2)))
        t = _fixed(n * factor >> P, e)
        factor = (factor << P) // (one + math.isqrt((one + (t * t >> P)) << P))
    t = _fixed(n * factor >> P, e)
    t2, s = t * t >> P, 0
    for k in range(51, 0, -2): s = one // k - (t2 * s >> P)
    return n * factor * s, e - 2 * P + 3


def _log2_ratio(n, d):
    """log2 of (d + n) / (d - n) as (n, e): the ratio within [0.7, 1.5], n of either sign."""
    neg, n = n < 0, abs(n)
    if not n: return 0, 0
    shift = P + 32 + d.bit_length() - n.bit_length()
    z, e = (n << shift) // d, -shift
    fixed = _fixed(z, e)
    z2, s = fixed * fixed >> P, 0
    for k in range(75, 0, -2): s = (1 << P) // k + (z2 * s >> P)
    v = (2 * z * s << P + 64) // ln2(P + 64)
    return -v if neg else v, e - P


def true_value(op, x, y):
    """The function of finite ST(0) = `x`, ST(1) = `y` (nonzero) as (n, e): n * 2^e, n of either sign, to about 150 bits."""
    sx, m, i = number(x)
    sy, k, j = number(y)
    sign = -1 if sx else 1
    if op in ('fsin', 'fcos', 'fptan'):
        q = 0
        n, e = m, i
        if i + m.bit_length() > -2:
            bits = 400
            half_pi = pi(bits + 64) >> 1    # of 2^-(bits + 64)
            v = m << i + bits + 64
            q = (v + (half_pi >> 1)) // half_pi
            n, e = v - q * half_pi, -(bits + 64)
        rneg, n = n < 0, abs(n)
        n, e = _scaled(n, e)
        r = _fixed(n, e)
        s, c = _sin_cos(r * r >> P)
        sin, cos = ((-1 if rneg else 1) * n * s, e - P), (c, -P)
        if op == 'fptan':
            (a, ae), (b, be) = (sin, cos) if not q & 1 else ((-cos[0], cos[1]), sin)
            return (sign if b > 0 else -sign) * ((a << 2 * P + 64) // abs(b)), ae - be - 2 * P - 64
        if op == 'fcos': q, sign = q + 1, 1
        v, e = cos if q & 1 else sin
        return sign * (-v if q & 2 else v), e
    if op == 'fpatan':                      # atan2(y, x)
        small = k << max(j - i, 0), m << max(i - j, 0)
        swap = small[0] > small[1]
        a, b = small[::-1] if swap else small
        shift = P + 32 + b.bit_length() - a.bit_length()
        n, e = _atan((a << shift) // b, -shift)
        halves = (1 if swap else 0) if not sx else (1 if swap else 2)
        less = swap if not sx else not swap
        if halves:
            v = _fixed(n, e)
            n, e = halves * (pi(P) >> 1) + (-v if less else v), -P
        return (-n if sy else n), e
    if op == 'fyl2x':
        top = m.bit_length()
        n, whole = m, i + top - 1           # x = f * 2^whole, f = n / 2^(top - 1) in [1, 2)
        d = 1 << top - 1
        if 2 * n > 3 * d: d, whole = 2 * d, whole + 1
        v, e = _log2_ratio(n - d, n + d)
        if whole: v, e = (whole << P) + (_fixed(v, e) if v >= 0 else -_fixed(-v, e)), -P
        return (-v if sy else v) * k, e + j
    if op == 'fyl2xp1':
        d = (2 << -i) + sign * m            # x / (2 + x)
        v, e = _log2_ratio(sign * m, d)
        return (-v if sy else v) * k, e + j
    assert op == 'f2xm1'
    n, e = _scaled(m * ln2(P + 64), i - P - 64)
    u = sign * _fixed(n, e)
    s = 0
    for t in range(40, 0, -1): s = (1 << P) + (u * s >> P) // t if t > 1 else s
    # s = 1 + u/2 (1 + u/3 (...)): (e^u - 1) / u
    return sign * n * s, e - P


def error(true, r):
    """How far the register `r` is from `true`, in units in the last place of a 64-bit significand at `true`."""
    n, e = true
    neg, m, j = number(r)
    v, low = -m if neg else m, min(e, j)
    unit = max(abs(n).bit_length() - 64 + e, -16445)
    far = abs((v << j - low) - (n << e - low))
    return far / 2 ** (unit - low) if unit >= low else float(far * 2 ** (low - unit))
