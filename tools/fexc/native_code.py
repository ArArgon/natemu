"""Reads the AArch64 code fexc emits: disassembly, each word's memory access, and which registers and flags it writes."""
import functools
import re
import subprocess
import tempfile
from pathlib import Path


def x87_slot(dis, off):
    """I6: the access at `off` is an x87 stack slot in the guest-state page: `add x0, x28, xI, lsl #4` right before it."""
    return re.fullmatch(r'add x0, x28, x\d+, lsl #4', dis.get(off - 4, '')) is not None and '[x0, #0x420]' in dis[off]


def native_access(w):
    """Width of a load/store mnemonic line, (direction, width, base, index, imm, writeback) or None."""
    m = re.match(r'(\w+)\s+(.*)$', w)
    if not m or not m.group(1).startswith(('ld', 'st', 'swp', 'cas')) or '[' not in m.group(2):
        return None
    mn, ops = m.group(1), m.group(2)
    base = re.search(r'\[(x\d+|sp)', ops).group(1)
    size = 1 if mn.endswith('b') else 2 if mn.endswith('h') else 4 if ops.startswith('w') else 8
    if mn.startswith('swp'):        # swpal{b,h} Rs, Rt, [Rn]: a memory xchg
        return ('swap', size, base, None, 0, 'none')
    if mn.startswith(('ldadd', 'ldclr', 'ldeor', 'ldset', 'cas')):   # I3: LOCK atomics (casp: both elements)
        return ('atomic', 2 * size if mn.startswith('casp') else size, base, None, 0, 'none')
    regs = re.findall(r'\b([wxbhsdq])(?:\d+|zr)\b', ops.split('[')[0])
    if mn.endswith('b') and mn != 'ldaddb':
        width = 1
    elif mn.endswith('h'):
        width = 2
    elif mn in ('ldrsw', 'ldursw'):
        width = 4
    else:
        width = {'w': 4, 'x': 8, 'b': 1, 'h': 2, 's': 4, 'd': 8, 'q': 16}[regs[0]]
    if mn in ('ldp', 'stp'):
        width *= 2
    idx = re.search(r'\[x\d+, (x\d+)', ops)
    imm = re.search(r'#(-?(?:0x)?[0-9a-f]+)', ops.split('[')[1])
    wb = 'pre' if ops.rstrip().endswith('!') else 'post' if re.search(r'\],\s*#', ops) else 'none'
    return ('load' if mn.startswith('ld') else 'store', width, base, int(idx.group(1)[1:]) if idx else None,
            int(imm.group(1), 0) if imm else 0, wb)


@functools.cache
def _object(size):
    """An arm64 object file whose code is `size` bytes, as the bytes before and after them, and objdump's path: made once per process,
    since starting clang (and xcrun, which finds both) costs many times what a disassembly does."""
    clang, objdump = (subprocess.run(['xcrun', '-f', t], capture_output=True, text=True, check=True).stdout.strip() for t in ('clang', 'objdump'))
    with tempfile.TemporaryDirectory() as t:
        (Path(t) / 'b.s').write_text(f'.text\n.globl _block\n_block:\n.fill {size // 4}, 4, 0xd503201f\n')
        subprocess.run([clang, '-c', '-arch', 'arm64', f'{t}/b.s', '-o', f'{t}/b.o'], check=True)
        head, code, tail = (Path(t) / 'b.o').read_bytes().partition(bytes.fromhex('1f2003d5') * (size // 4))
    assert code, 'the object does not hold its code as written'
    return head, tail, objdump


@functools.lru_cache(maxsize=1024)    # (the judges of one program each ask for the same code, and tests share forms)
def _listing(code):
    size = max(4096, 1 << (len(code) - 1).bit_length())
    head, tail, objdump = _object(size)
    return subprocess.run([objdump, '-d', '--no-show-raw-insn', f'--stop-address={len(code)}', '-'], input=head + code.ljust(size, b'\0') + tail,
                          capture_output=True, check=True).stdout.decode()


def disassemble(code, end, _tmp, literals=()):
    """{offset: text}; `literals` = (offset, size) data words inside the code region, left out. (`_tmp`, the caller's folder, is no longer needed.)"""
    data = {o + k for o, n in literals for k in range(0, n, 4)}
    return {int(m.group(1), 16): re.sub(r'\s*[;<].*$', '', m.group(2)).replace('\t', ' ')
            for m in re.finditer(r'^\s*([0-9a-f]+):\s+(.*)$', _listing(bytes(code[:end])), re.M) if int(m.group(1), 16) not in data}


NZCV_WRITERS = {'adds', 'adcs', 'subs', 'sbcs', 'ands', 'bics', 'negs', 'ngcs', 'cmp', 'cmn', 'tst', 'ccmp', 'ccmn', 'fcmp',
                'fcmpe', 'fccmp', 'fccmpe', 'setf8', 'setf16', 'rmif', 'cfinv', 'axflag', 'xaflag'}
NO_DEST = {'cmp', 'cmn', 'tst', 'ccmp', 'ccmn', 'fcmp', 'fcmpe', 'fccmp', 'fccmpe', 'setf8', 'setf16', 'rmif', 'cfinv', 'axflag',
           'xaflag', 'msr', 'b', 'br', 'ret', 'cbz', 'cbnz', 'tbz', 'tbnz', 'nop', 'dmb', 'dsb', 'isb', 'brk', 'udf', 'hint', 'prfm'}
PAIR_LOADS = {'ldp', 'ldnp', 'ldpsw', 'ldxp', 'ldaxp'}
SIMD_TO_GPR = {'umov', 'smov', 'fcvtzs', 'fcvtzu', 'fcvtns', 'fcvtnu', 'fcvtms', 'fcvtmu', 'fcvtps', 'fcvtpu', 'fcvtas', 'fcvtau', 'fjcvtzs'}   # I5a
DATA = {'mov', 'movk', 'movz', 'movn', 'add', 'sub', 'and', 'orr', 'eor', 'bic', 'orn', 'eon', 'lsl', 'lsr', 'asr', 'ror', 'lslv',
        'lsrv', 'asrv', 'rorv', 'mul', 'madd', 'msub', 'mneg', 'smulh', 'umulh', 'smull', 'umull', 'smaddl', 'umaddl', 'sdiv', 'udiv',
        'csel', 'csinc', 'csinv', 'csneg', 'cset', 'csetm', 'cinc', 'cinv', 'cneg', 'sxtb', 'sxth', 'sxtw', 'uxtb', 'uxth', 'ubfx',
        'sbfx', 'ubfiz', 'sbfiz', 'bfi', 'bfxil', 'bfc', 'bfm', 'ubfm', 'sbfm', 'extr', 'rev', 'rev16', 'rev32', 'rbit', 'clz', 'cls',
        'adc', 'sbc', 'neg', 'ngc', 'mvn', 'mrs', 'adr', 'adrp', 'bl', 'blr', 'cnt', 'fmov', 'uaddlv', 'svc'} | NZCV_WRITERS | PAIR_LOADS


def reg(tok):
    """('x', n) for a general register, ('v', n) for a SIMD/FP register, None for zr/sp/anything else."""
    tok = tok.strip().split('.')[0]
    if m := re.fullmatch(r'[wx](\d+)', tok):
        return ('x', int(m[1]))
    if m := re.fullmatch(r'[bhsdqv](\d+)', tok):
        return ('v', int(m[1]))
    return None


def effects(text):
    """(mnemonic, written registers, writes NZCV, native access or None) of one disassembled instruction."""
    mn, _, ops = text.partition(' ')
    pre = ops.split('[')[0]
    toks = [t for t in pre.split(',') if t.strip()]
    acc = native_access(text)
    dests = set()
    if acc and acc[0] in ('swap', 'atomic'):   # swp/ld<op>: Rt receives the old value; cas: Rs; casp: Rs, Rs+1 (I3)
        dests |= {reg(toks[1])} if not mn.startswith('cas') else {reg(toks[0])} | ({reg(toks[1])} if mn.startswith('casp') else set())
    elif mn.startswith('st') and acc:
        if mn.startswith(('stxr', 'stlxr', 'stxp', 'stlxp')):
            dests.add(reg(toks[0]))
    elif mn in PAIR_LOADS:
        dests |= {reg(toks[0]), reg(toks[1])}
    elif mn in ('bl', 'blr'):
        dests.add(('x', 30))
    elif mn == 'svc':   # a division's (svc #3/#4): the resident changes x0-x2; I6b's helpers' (#5/#6) at most x0; a literal exit's never returns
        dests |= {('x', 0), ('x', 1), ('x', 2)}
    elif mn not in NO_DEST and not mn.startswith('b.') and toks:
        dests.add(reg(toks[0]))
    if acc and acc[5] != 'none':
        dests.add(reg(acc[2]))
    nzcv = mn in NZCV_WRITERS or (mn == 'msr' and 'nzcv' in ops.lower())
    # I5a: a SIMD&FP data-processing word (its destination a vector register; FP to integer conversions and moves to a
    # general register write that one) is known: its first operand is its destination.
    simd = bool(toks) and not acc and ((reg(toks[0]) or ('', 0))[0] == 'v' or mn.split('.')[0] in SIMD_TO_GPR or
                                       mn.startswith('mov.'))   # (`mov.d xN, vM[i]`: UMOV's alias)
    known = mn in DATA or mn in NO_DEST or mn.startswith('b.') or bool(acc) or simd
    return mn, {d for d in dests if d}, nzcv, acc, known


# M2 checkpoint C: 32-bit code keeps the upper half of EAX..EDI's registers (x4..x11) zero, but for the two exceptions the
# resident's address repair and the stack writeback make (docs/restructure/m2-checkpoint-c-plan.md, "Folded displacements
# behind a 4 GiB translation root": the 4 GiB roots make an upper half harmless to addressing; this keeps new ones from
# arising, which the scan cannot prove of a repaired one).
GUEST32 = range(4, 12)
BRANCHES = ('b', 'cbz', 'cbnz', 'tbz', 'tbnz')


def rebased(dis, lo, hi, base):
    """The words of `dis` in [lo, hi) with offsets, and branch targets, relative to `base` (units disassembled back to back)."""
    is_branch = lambda t: t.partition(' ')[0] in BRANCHES or t.startswith('b.')
    move = lambda t: t.rsplit(' ', 1)[0] + f' {int(t.rsplit(" ", 1)[1], 16) - base:#x}' if is_branch(t) else t
    return {o - base: move(t) for o, t in dis.items() if lo <= o < hi}


def upper_half_writes(dis):
    """The native words of one unit of 32-bit code ({offset: text}) that may leave a new nonzero upper half in x4..x11, as
    (offset, text, why). A register is `narrow` when its last write is known to leave bits 63:32 zero: a 32-bit (w)
    write, or one of the 64-bit forms below whose sources are narrow. Everything else is wide: a temporary nothing here
    wrote, an unrecognised 64-bit write, a general register a SIMD or system word fills. x4..x11 themselves count as
    narrow sources (their upper halves are what is being kept zero) and every write of one must be narrow or leave bits
    63:32 as they were (an 8/16-bit insert, a low MOVK, the writeback of a load or store: PUSH and POP, also through a
    copy of ESP). A wide value may pass through one only between words that neither access memory nor leave the path
    (MULX: `mul x4, x0, x1; lsr x4, x4, #32`): it is reported at the first such word, or at the unit's end.
    Control flow: a forward branch carries the narrow set to its target, where the sets of all arrivals intersect; the
    word after an unconditional branch starts from its arrivals alone; a backward branch's target starts from nothing."""
    order = sorted(dis)
    target = lambda t: int(t.rsplit(' ', 1)[1], 16)
    is_branch = lambda mn: mn in BRANCHES or mn.startswith('b.')
    branch_srcs = {}
    for o in order:
        mn = dis[o].partition(' ')[0]
        if is_branch(mn):
            branch_srcs.setdefault(target(dis[o]), []).append(o)

    def is_range_filter_return(o):
        tx = dis[o]
        if not tx.startswith('cbz x0, '):
            return False
        T = target(tx)
        if T > o or dis.get(o + 4) != 'brk #0xa':
            return False
        if not re.fullmatch(r'and x0, x\d+, #0x[37]', dis.get(o - 4, '')):
            return False
        before = dis.get(o - 8, '').partition(' ')[0]
        if before and before not in ('b', 'br', 'ret', 'brk', 'svc', 'udf'):
            return False
        srcs = branch_srcs.get(o - 4, [])
        return bool(srcs) and all(s < T for s in srcs) and not branch_srcs.get(o) and not branch_srcs.get(o + 4)

    back = {
        target(dis[o])
        for o in order
        if is_branch(dis[o].partition(' ')[0]) and target(dis[o]) <= o and not is_range_filter_return(o)
    }
    narrow, pending, dead, found, dirty = set(), {}, False, [], {}
    ok = lambda r: r is None or (r[1] not in dirty if r[1] in GUEST32 else r[1] in narrow)      # (None: xzr/wzr)
    num = lambda t: int(t.strip().lstrip('#'), 0)
    for o in order:
        text = dis[o]
        if o in pending:
            arrived = pending.pop(o)
            narrow = arrived if dead else narrow & arrived
        elif dead:
            narrow = set()
        dead = False
        if o in back:
            narrow = set()
        mn, dests, _, acc, known = effects(text)
        known = known or mn.startswith('crc32')
        if dirty and (acc or is_branch(mn) or mn in ('br', 'ret', 'bl', 'blr', 'svc', 'brk')):
            found += [(at, t, 'a 64-bit write of a 32-bit guest register') for at, t in dirty.values()]
            dirty = {}
        if is_branch(mn):
            if target(text) > o:
                pending[target(text)] = pending.get(target(text), narrow) & narrow
            dead = mn == 'b'
            continue
        if mn in ('br', 'ret'):
            dead = True
            continue
        if not known:
            found.append((o, text, 'a word the scan does not know'))
            continue
        toks = [t.strip() for t in text.partition(' ')[2].split('[')[0].split(',') if t.strip()]
        for kind, n in dests:
            if kind != 'x':
                continue
            keep = False   # (the register keeps the upper half it had)
            if acc and acc[5] != 'none' and reg(acc[2]) == ('x', n):
                keep = fine = True                     # writeback: PUSH and POP, on ESP's register or a copy of it
            elif acc or mn in PAIR_LOADS:
                fine = any(t.startswith('w') and reg(t) == ('x', n) for t in toks)    # the transfer register's own width
            elif toks[0].startswith('w'):
                fine = True
            elif mn == 'mov':
                fine = ok(reg(toks[1])) and toks[1] != 'sp' if not toks[1].startswith('#') else 0 <= num(toks[1]) < 1 << 32
            elif mn == 'movk':
                keep = fine = len(toks) == 2 or num(toks[2].replace('lsl', '')) < 32
            elif mn in ('bfxil', 'bfi', 'bfc'):
                keep = fine = (num(toks[-1]) if mn == 'bfxil' else num(toks[-2]) + num(toks[-1])) <= 32
            elif mn == 'lsr' and toks[2].startswith('#'):
                fine = num(toks[2]) >= 32 or ok(reg(toks[1]))
            elif mn == 'ubfx':
                fine = num(toks[3]) <= 32 or ok(reg(toks[1]))
            elif mn == 'and' and len(toks) == 3:
                fine = ok(reg(toks[1])) or (ok(reg(toks[2])) if not toks[2].startswith('#') else num(toks[2]) < 1 << 32)
            elif mn in ('orr', 'eor') and len(toks) == 3 and not toks[2].startswith('#'):
                fine = ok(reg(toks[1])) and ok(reg(toks[2]))
            elif mn == 'csel':
                fine = ok(reg(toks[1])) and ok(reg(toks[2]))
            else:
                fine = False
            if n in GUEST32:
                if not fine:
                    dirty[n] = (o, text)
                elif not keep:
                    dirty.pop(n, None)
            elif fine and not keep:
                narrow.add(n)
            elif not fine:
                narrow.discard(n)
    return found + [(at, t, 'a 64-bit write of a 32-bit guest register') for at, t in dirty.values()]


def writes(text):
    return effects(text)[1]
