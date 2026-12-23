"""The expected final state of the I5b `images` programs (tests/system/run_i5b.py), written from the programs and the SDM's
save-area layouts (Vol.1 10.5.1 FXSAVE area, 13.4 XSAVE area, 13.7-13.8 XSAVE/XRSTOR standard form; Vol.2 FXSAVE,
FXRSTOR, XSAVE, XSAVEOPT, XRSTOR, FNSTENV, XGETBV, XSETBV, CPUID 0DH): an x87 unit (physical registers, TOP, tags), MXCSR
and 16 XMM/YMM registers run through each program's lines. Values the runner masks (FOP, FIP, FDP and their selectors,
ST slots' reserved bytes, the MXCSR QEMU leaves for RFBM = AVX alone) are compared by neither side.
`expected(prog, mask)` -> the state smp.parse_dump gives, with the masked bytes zero (the runner's view). Equal to QEMU
11.1.2's answers (tests/system/test_i5b_expected.py, tools/reference/crosscheck/i5b.json). `expected(prog, mask,
'masked-x87-de')`: the state fast mode gives on a Mac without AFP (tests/lib/fp_deviations.py), where an FLD of a denormal
m64 sets no DE; `deviation(prog, mask)` names that class for a program whose expected state it changes.
`after(case, before, data)`: the state after the last instruction of a `faults` case that runs without a fault.
XSAVEC and the compacted XRSTOR (Vol.1 13.10, 13.8.2) are used there only: QEMU 11.1.2 has neither."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import pathlib, re, struct, sys

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path[:0] = [str(ROOT / 'tools'), str(ROOT / 'tools' / 'reference'), str(ROOT / 'tools' / 'bench' / 'smp')]
import expect, smp  # noqa: E402

CODE, D, SIZE, STACK = 0x110000, 0x200000, 0x4000, 0x3e1800
M = (1 << 64) - 1
MXCSR_MASK = 0xffff           # the profile's (DAZ supported)
START_CR4 = 0x20              # the stub's: PAE
CPUID_D = lambda xcr0: (7, 832 if xcr0 & 4 else 576, 832, 0)       # leaf 0DH.0: supported XCR0, size for XCR0, maximum size


def fxm(off, x87=True):
    """The bytes of a legacy region at `off` QEMU and natemu legitimately differ in: FOP, FIP, FCS, FDP, FDS (QEMU tracks
    them; natemu stores 0, I6 deviation 8) and each ST slot's reserved bytes 10..15 (QEMU leaves them, natemu writes 0)."""
    return [(off + 6, 18)] + [(off + 32 + 16 * k + 10, 6) for k in range(8)] if x87 else []


def f80(d):
    """A double's exact 80-bit form: (significand with its integer bit, sign and exponent)."""
    bits = struct.unpack('<Q', struct.pack('<d', d))[0]
    sign, exp, frac = bits >> 63, bits >> 52 & 0x7ff, bits & ((1 << 52) - 1)
    if exp == 0 and frac == 0: return 0, sign << 15
    if exp == 0x7ff: return (1 << 63) | frac << 11, sign << 15 | 0x7fff
    if exp == 0:                                                     # a denormal: normalized in the wider exponent range
        shift = 53 - frac.bit_length()
        return frac << (11 + shift), sign << 15 | (1 - 1023 - shift + 16383)
    return (1 << 63) | frac << 11, sign << 15 | (exp - 1023 + 16383)


def tag_of(m, se):
    """FNSTENV's tag of a non-empty register: 0 valid, 1 zero, 2 special (NaN, infinity, denormal, unsupported)."""
    exp = se & 0x7fff
    if exp == 0: return 1 if m == 0 else 2
    if exp == 0x7fff or not m >> 63: return 2
    return 0


class State:
    def __init__(self, d, masked_x87_de=False):
        self.masked_x87_de = masked_x87_de                             # fp_deviations `masked-x87-de`: no DE from a memory operand
        self.mem = bytearray(d)
        self.g = {r: 0 for r in smp.REGS}; self.g.update(rdi=D, rsp=STACK)
        self.flags, self.cr4, self.xcr0 = 0x2, START_CR4, 1
        self.fcw, self.fsw, self.top = 0x37f, 0, 0
        self.r = [(0, 0)] * 8                                          # physical registers (power-up +0.0)
        self.full = [False] * 8                                        # physical registers in use
        self.mxcsr, self.xmm, self.ymmh = 0x1f80, [bytes(16)] * 16, [bytes(16)] * 16

    # memory at [rdi + disp]
    def addr(self, text):
        m = re.search(r'\[rdi(?: \+ (0x[0-9a-f]+|\d+))?\]', text)
        return int(m.group(1) or '0', 0)
    def get(self, o, n): return bytes(self.mem[o:o + n])
    def put(self, o, b): self.mem[o:o + len(b)] = b

    def setr(self, r, v, logic=False):
        r32 = {'eax': 'rax', 'ebx': 'rbx', 'ecx': 'rcx', 'edx': 'rdx'}
        if r in r32: self.g[r32[r]] = v & 0xffffffff
        else: self.g[r] = v & M

    def logic_flags(self, v, bits):
        self.flags = 0x2 | (0x40 if v == 0 else 0) | (0x80 if v >> (bits - 1) & 1 else 0) | (0x4 if bin(v & 0xff).count('1') % 2 == 0 else 0)

    # x87
    def fsw_word(self): return self.fsw & ~0x3800 | self.top << 11
    def abridged(self): return sum(1 << p for p in range(8) if self.full[p])
    def push(self, v):
        self.top = (self.top - 1) % 8; self.r[self.top] = v; self.full[self.top] = True

    def legacy_x87(self, o):
        self.put(o, struct.pack('<HHB', self.fcw, self.fsw_word(), self.abridged()) + b'\0')
        for k in range(8):
            m, se = self.r[(self.top + k) % 8]
            self.put(o + 32 + 16 * k, struct.pack('<QH', m, se))

    def load_x87(self, o):
        self.fcw, fsw, tags = struct.unpack('<HHB', self.get(o, 5))
        self.top, self.fsw = fsw >> 11 & 7, fsw
        self.full = [bool(tags >> p & 1) for p in range(8)]
        for k in range(8):
            self.r[(self.top + k) % 8] = struct.unpack('<QH', self.get(o + 32 + 16 * k, 10))

    def init_x87(self):
        self.fcw, self.fsw, self.top, self.full, self.r = 0x37f, 0, 0, [False] * 8, [(0, 0)] * 8

    def mxcsr_out(self, o): self.put(o + 24, struct.pack('<II', self.mxcsr, MXCSR_MASK))
    def xmm_out(self, o):
        for k in range(16): self.put(o + 160 + 16 * k, self.xmm[k])
    def xmm_in(self, o): self.xmm = [self.get(o + 160 + 16 * k, 16) for k in range(16)]

    def run(self, line):
        op, _, rest = line.partition(' ')
        a = [x.strip() for x in rest.split(',')] if rest else []
        if line == 'mov rax, cr4': self.g['rax'] = self.cr4
        elif line == 'mov cr4, rax': self.cr4 = self.g['rax']
        elif op == 'or':
            v = self.g[a[0]] | int(a[1], 0); self.g[a[0]] = v; self.logic_flags(v, 64)
        elif op == 'and':
            v = self.g['rcx'] & 0xffffffff & int(a[1], 0); self.setr(a[0], v); self.logic_flags(v, 32)
        elif op == 'xor' and a[0] == a[1]:
            self.setr(a[0], 0); self.logic_flags(0, 32)
        elif op == 'mov' and a[0] in ('eax', 'ebx', 'ecx', 'edx', 'rcx', 'rax') and not a[1].startswith('dword'):
            self.setr(a[0], int(a[1], 0) & (M if a[0].startswith('r') else 0xffffffff))
        elif op == 'mov' and a[0].startswith('dword ptr'):
            self.put(self.addr(a[0]), struct.pack('<I', self.g['r' + a[1][1:]] & 0xffffffff))
        elif op == 'mov' and a[1].startswith('dword ptr'):
            self.setr(a[0], struct.unpack('<I', self.get(self.addr(a[1]), 4))[0])
        elif op == 'xsetbv': self.xcr0 = self.g['rax'] & 0xffffffff | (self.g['rdx'] & 0xffffffff) << 32
        elif op == 'xgetbv': self.setr('eax', self.xcr0); self.setr('edx', self.xcr0 >> 32)    # ECX = 0 (its upper half ignored)
        elif op == 'cpuid':
            if self.g['rax'] & 0xffffffff == 0xd:
                for r, v in zip(('eax', 'ebx', 'ecx', 'edx'), CPUID_D(self.xcr0)): self.setr(r, v)
            else:     # leaf 1: only ECX's XSAVE, OSXSAVE (CR4.OSXSAVE) and AVX bits are kept by the program
                self.setr('ecx', 1 << 26 | (1 << 27 if self.cr4 >> 18 & 1 else 0) | 1 << 28)
                self.setr('eax', 0); self.setr('ebx', 0); self.setr('edx', 0)
        elif op == 'fninit': self.fcw, self.fsw, self.top, self.full = 0x37f, 0, 0, [False] * 8
        elif op == 'fldcw': self.fcw = struct.unpack('<H', self.get(self.addr(a[0]), 2))[0]
        elif op == 'fld':
            d = struct.unpack('<d', self.get(self.addr(a[0]), 8))[0]
            bits = struct.unpack('<Q', struct.pack('<d', d))[0]
            if bits >> 52 & 0x7ff == 0 and bits & ((1 << 52) - 1) and not self.masked_x87_de: self.fsw |= 0x2   # #D: a denormal source (masked: DE)
            self.push(f80(d))
        elif op == 'fld1': self.push((1 << 63, 0x3fff))
        elif op == 'ldmxcsr': self.mxcsr = struct.unpack('<I', self.get(self.addr(a[0]), 4))[0]
        elif op == 'stmxcsr': self.put(self.addr(a[0]), struct.pack('<I', self.mxcsr))
        elif op == 'movdqu':
            if not a[0].startswith('xmmword'): self.xmm[int(a[0][3:])] = self.get(self.addr(a[1]), 16)
            else: self.put(self.addr(a[0]), self.xmm[int(a[1][3:])])
        elif op == 'pxor': self.xmm[int(a[0][3:])] = bytes(16)                          # (same register: zero; legacy SSE keeps YMM_H)
        elif op == 'pcmpeqd': self.xmm[int(a[0][3:])] = b'\xff' * 16
        elif op in ('fxsave', 'fxsave64'):
            o = self.addr(a[0]); self.legacy_x87(o); self.mxcsr_out(o); self.xmm_out(o)
        elif op in ('fxrstor', 'fxrstor64'):
            o = self.addr(a[0]); self.load_x87(o); self.mxcsr = struct.unpack('<I', self.get(o + 24, 4))[0]; self.xmm_in(o)
        elif op == 'fnstenv':
            o = self.addr(a[0])
            tags = sum((tag_of(*self.r[p]) if self.full[p] else 3) << 2 * p for p in range(8))
            self.put(o, struct.pack('<III', self.fcw, self.fsw_word(), tags))           # (bits 31:16 reserved: written 0)
            self.fcw |= 0x3f                                                             # then every exception masked
        elif op in ('xsave', 'xsave64', 'xsaveopt', 'xsaveopt64'):
            o = self.addr(a[0]); rfbm = (self.g['rax'] & 0xffffffff | (self.g['rdx'] & 0xffffffff) << 32) & self.xcr0
            if rfbm & 1: self.legacy_x87(o)
            if rfbm & 6: self.mxcsr_out(o)
            if rfbm & 2: self.xmm_out(o)
            if rfbm & 4:
                for k in range(16): self.put(o + 576 + 16 * k, self.ymmh[k])
            bv = struct.unpack('<Q', self.get(o + 512, 8))[0]
            self.put(o + 512, struct.pack('<Q', bv | rfbm))                              # XINUSE: every component in use
        elif op == 'xsavec':     # RFBM & XINUSE, each component's exact initial state not in use (natemu's choice, xsave.rs)
            o = self.addr(a[0]); rfbm = self.g['rax'] & 7 & self.xcr0
            init = [self.fcw == 0x37f and not self.fsw_word() and not any(self.full) and not any(m for m, _ in self.r),
                    self.mxcsr == 0x1f80 and not any(map(any, self.xmm)), not any(map(any, self.ymmh))]
            bv = sum(1 << k for k in range(3) if rfbm >> k & 1 and not init[k])
            if bv & 1: self.legacy_x87(o)
            if bv & 2: self.mxcsr_out(o); self.xmm_out(o)
            if bv & 4:
                for k in range(16): self.put(o + 576 + 16 * k, self.ymmh[k])
            self.put(o + 512, struct.pack('<QQ', bv, 1 << 63 | rfbm))
        elif op == 'xrstor' and self.get(self.addr(a[0]) + 527, 1)[0] & 0x80:       # XCOMP_BV[63]: the compacted form
            o = self.addr(a[0]); rfbm = self.g['rax'] & 7 & self.xcr0
            bv, comp = struct.unpack('<QQ', self.get(o + 512, 16))
            bv &= comp
            if rfbm & 1: self.load_x87(o) if bv & 1 else self.init_x87()
            if rfbm & 2:
                self.mxcsr = struct.unpack('<I', self.get(o + 24, 4))[0] if bv & 2 else 0x1f80
                if bv & 2: self.xmm_in(o)
                else: self.xmm = [bytes(16)] * 16
            if rfbm & 4: self.ymmh = [self.get(o + 576 + 16 * k, 16) if bv & 4 else bytes(16) for k in range(16)]
        elif op == 'xrstor':
            o = self.addr(a[0]); rfbm = (self.g['rax'] & 0xffffffff | (self.g['rdx'] & 0xffffffff) << 32) & self.xcr0
            bv = struct.unpack('<Q', self.get(o + 512, 8))[0]
            if rfbm & 1: self.load_x87(o) if bv & 1 else self.init_x87()
            if rfbm & 6: self.mxcsr = struct.unpack('<I', self.get(o + 24, 4))[0]
            if rfbm & 2:
                if bv & 2: self.xmm_in(o)
                else: self.xmm = [bytes(16)] * 16
            if rfbm & 4: self.ymmh = [self.get(o + 576 + 16 * k, 16) if bv & 4 else bytes(16) for k in range(16)]
        else:
            raise ValueError(f'not interpreted: {line}')


def expected(prog, mask, deviation=None):
    assert deviation in (None, 'masked-x87-de'), deviation
    d = smp.region_bytes(prog['memory'][0])
    s = State(d, masked_x87_de=deviation == 'masked-x87-de')
    for line in prog['asm']: s.run(line)
    data = bytearray(s.mem)
    for off, n, *_ in mask: data[off:off + n] = bytes(n)             # the runner's view: masked bytes zero on both sides
    regs = {r: v for r, v in s.g.items()}
    return expect.state(prog, [dict(regs, rflags=s.flags, fault=None)], [(D, bytes(data))])


def deviation(prog, mask):
    """The documented deviation of fast mode without AFP (a tests/lib/fp_deviations.py class) that changes the program's
    expected state, derived from the model and never written by hand: `masked-x87-de` where a denormal m64 operand's DE
    reaches the final state (fxsave-full-stack: the prelude's FLD of 2^-1060, then FXSAVE), else None."""
    return 'masked-x87-de' if expected(prog, mask) != expected(prog, mask, 'masked-x87-de') else None


# ---- the `faults` cases that run (no fault) ----------------------------------------------------------------------------
FLAGS = 0x8d5                                                         # CF PF AF ZF SF OF
CF_ONLY = FLAGS & ~1                                                  # the flags a BT* leaves undefined or as they were


class After(State):
    """One instruction from a given state. Its memory operand is written `[rdi + offset]`, an offset into the data region,
    whatever registers and prefixes the real instruction reaches it by."""
    undefined = 0                                                    # flags not compared
    pushed = None                                                    # the quadword a PUSH leaves at [RSP]

    def arith(self, x, y, sub=False):
        """The flags of a 64-bit ADD x + y or SUB/CMP x - y; its result."""
        r = (x - y if sub else x + y) & M
        over = (x ^ y) & (x ^ r) if sub else ~(x ^ y) & (x ^ r)
        self.flags = self.flags & ~FLAGS | (x < y if sub else x + y > M) | (bin(r & 0xff).count('1') % 2 == 0) << 2 | \
            (x ^ y ^ r) & 0x10 | (r == 0) << 6 | (r >> 63) << 7 | (over >> 63 & 1) << 11
        return r

    def q(self, o): return struct.unpack('<Q', self.get(o, 8))[0]
    def putq(self, o, v): self.put(o, struct.pack('<Q', v & M))

    def run(self, line):
        """The instructions `faults` cases use beside State's, by the SDM."""
        op, _, rest = line.removeprefix('lock ').partition(' ')
        a = [x.strip() for x in rest.split(',')] if rest else []
        at = self.addr(line) if '[rdi' in line else None
        reg = self.g.get(a[-1]) if a else None
        if op == 'mov' and a[0] == 'rax' and at is not None: self.g['rax'] = self.q(at)
        elif op == 'mov' and a[0].startswith('qword'): self.putq(at, reg)
        elif op == 'add' and at is None: self.g[a[0]] = self.arith(self.g[a[0]], reg)
        elif op == 'add': self.putq(at, self.arith(self.q(at), int(a[1], 0) if reg is None else reg))
        elif op in ('btr', 'bts'):                                   # a bit string: the bit offset reaches past the operand
            bit = int(a[1], 0) if reg is None else reg
            at += 8 * (bit >> 6); v, b = self.q(at), 1 << (bit & 63)
            self.putq(at, v | b if op == 'bts' else v & ~b)
            self.flags, self.undefined = self.flags & ~1 | (v & b != 0), CF_ONLY
        elif op == 'xlat': self.g['rax'] = self.g['rax'] & ~0xff | self.mem[at + (self.g['rax'] & 0xff)]
        elif op == 'lodsq': self.g['rax'] = self.q(at); self.g['rsi'] += 8
        elif op == 'stosq': self.putq(at, self.g['rax']); self.g['rdi'] += 8
        elif op == 'scasq': self.arith(self.g['rax'], self.q(at), sub=True); self.g['rdi'] += 8
        elif op in ('movsq', 'cmpsq'):                               # the second operand at +0x1800
            if op == 'movsq': self.putq(0x1800, self.q(at))
            else: self.arith(self.q(at), self.q(0x1800), sub=True)
            self.g['rsi'] += 8; self.g['rdi'] += 8
        elif op == 'push': self.pushed = reg if at is None else self.q(at); self.g['rsp'] -= 8
        elif op == 'pop':                                            # (its quadword is RCX's, pushed just before)
            if at is not None: self.putq(at, self.g['rcx'])
            self.g['rsp'] += 8
        elif op == 'clwb': pass
        else: super().run(line)


def quads(report, k):
    """A report's 16 registers `xmm` or `ymmh` (two quadwords each) as bytes."""
    v = [smp.num(x) for x in report[k]]
    return [struct.pack('<2Q', *v[2 * r:2 * r + 2]) for r in range(16)]


def after(case, before, data):
    """The state after `case`'s last instruction (`case['does']` where that is written otherwise), from natemu's own state just
    before it: `before`, its report of the program cut there, and `data`, the data region then. The x87 registers, which a
    report does not give whole, come from the case's prefix (none of the lines after it touches them)."""
    s = After(case['d'])
    for line in case['prefix']: s.run(line)
    s.g = dict(zip(smp.REGS, map(smp.num, before['gpr'])))
    s.flags, s.mem, s.mxcsr = smp.num(before['rflags']), bytearray(data), smp.num(before['mxcsr'])
    s.xmm, s.ymmh = quads(before, 'xmm'), quads(before, 'ymmh')
    line = case.get('does') or case['lines'][-1]
    s.run(line)
    op, rfbm = line.split()[0], s.g['rax'] & s.xcr0
    if op.startswith('fxsave') or op.startswith('xsave') and rfbm & 1:       # natemu's zeros where it keeps no state
        for off, n in fxm(s.addr(line)): s.put(off, bytes(n))
    return s


def after_problems(case, before, data0, got, data):
    """The differences between natemu's report of the whole program (`got`, `data`) and `after`."""
    s, out = after(case, before, data0), []
    def same(what, value, want):
        if value != want: out.append(f'{what} {value} != {want}')
    for r, v in zip(smp.REGS, got['gpr']): same(r, hex(smp.num(v)), hex(s.g[r] & M))
    seen = FLAGS & ~s.undefined
    same('rflags', hex(smp.num(got['rflags']) & seen), hex(s.flags & seen))
    same('mxcsr', hex(smp.num(got['mxcsr'])), hex(s.mxcsr))
    for k, want in (('xmm', s.xmm), ('ymmh', s.ymmh)):
        for r, v in enumerate(quads(got, k)): same(f'{k}{r}', v.hex(), want[r].hex())
    if 'rstor' in (case.get('does') or case['lines'][-1]): same('fcw, top', (smp.num(got['x87']['fcw']), got['x87']['top']), (s.fcw, s.top))
    else: same('x87', got['x87'], before['x87'])
    if data != s.mem:
        j = next(k for k in range(len(data)) if data[k] != s.mem[k])
        out.append(f'memory at +{j:#x}: {data[j]:#04x} != {s.mem[j]:#04x}')
    if s.pushed is not None:
        stack = next(m for m in got['memory'] if smp.num(m['addr']) == STACK - 0x1000)['data']
        k = 2 * ((s.g['rsp'] & M) - (STACK - 0x1000))
        same('[rsp]', hex(int.from_bytes(bytes.fromhex(stack[k:k + 16]), 'little')), hex(s.pushed))
    return out
