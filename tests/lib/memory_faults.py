"""The memory accesses of one 64-bit instruction line and the fault each meets: `events`, the page-table walker `Machine`
and `first_fault` (SDM vol. 3 ch. 4 and 6), and reading a reference result's state."""
import re
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E402,F401
import answers
import gen_slice1 as gen
import ref

M64, PAGE = 2**64 - 1, 4096
SIZES = {'byte': 1, 'word': 2, 'dword': 4, 'qword': 8, 'xmmword': 16}
STACK_BASES = {'rsp', 'rbp'}

def canonical(a): return a >> 47 in (0, 0x1ffff)

def split_operands(text):
    rest = text.split(None, 1)[1] if len(text.split(None, 1)) > 1 else ''
    ops, depth, cur = [], 0, ''
    for c in rest:
        depth += (c == '[') - (c == ']')
        if c == ',' and depth == 0: ops.append(cur.strip()); cur = ''
        else: cur += c
    return [o for o in ops + [cur.strip()] if o]

MEM = re.compile(r'(?:(byte|word|dword|qword|xmmword) ptr )?(?:([cdefgs]s):)?\[(.*)\]')

def address(expr, regs, next_rip):
    """Intel address expression `base + index*scale + disp` (64-bit registers, rip) -> (address, base register)."""
    total, base = 0, None
    for sign, term in re.findall(r'([+-]?)\s*([^+-]+)', expr.replace(' ', '')):
        if '*' in term: r, s = term.split('*'); v = regs[r] * int(s)
        elif term == 'rip': v = next_rip
        elif term in ref.R64: v = regs[term]; base = base or term
        else: v = int(term, 0)
        total += -v if sign == '-' else v
    return total & M64, base

class Unsupported(Exception): pass

def reg_value(name, regs):
    """Value of a 64/32/16/8-bit register name (incl. ah..bh) from the 64-bit registers."""
    if name in ref.HI: return (regs[ref.R64[ref.HI.index(name)]] >> 8) & 0xff
    for names in (ref.R64, ref.R32, ref.R16, ref.R8):
        if name in names: return regs[ref.R64[names.index(name)]] & ((1 << ref.WIDTH[name]) - 1)
    raise Unsupported(name)

def divide_error(signed, w, divisor, rax, rdx):
    """x86 #DE of a w-byte div (unsigned) / idiv (signed): zero divisor or a quotient outside the destination."""
    bits = 8 * w; mask = (1 << bits) - 1
    n = rax & 0xffff if w == 1 else (rdx & mask) << bits | rax & mask
    d = divisor & mask
    if d == 0: return True
    if not signed: return n // d > mask
    n -= (n >> (2 * bits - 1)) << (2 * bits); d -= (d >> (bits - 1)) << bits
    q = abs(n) // abs(d) * (1 if (n < 0) == (d < 0) else -1)
    return not -(1 << (bits - 1)) <= q < 1 << (bits - 1)

STRING = re.compile(r'(?:(rep|repe|repne)\s+)?(movs|stos|lods|scas|cmps)([bwdq]?)\b(.*)')

def string_events(text, regs):
    """I2: the accesses of ONE element of a string instruction at the registers `regs` (the element they point at), or None
    if `text` is no string instruction. In architectural order: movs reads [RSI] then writes [RDI], cmps reads [RDI] then
    [RSI] (QEMU's and fexc's order; the SDM gives none); the DS:RSI source adds an FS/GS base (`regs['fs']`/`regs['gs']`),
    ES:RDI takes no override; a REP form with RCX = 0 accesses nothing. Never a stack reference (#GP(0) when non-canonical)."""
    x = STRING.fullmatch(text.strip())
    if not x: return None
    rep, op, suffix, rest = x.groups()
    w = {'b': 1, 'w': 2, 'd': 4, 'q': 8}.get(suffix) or SIZES[re.search(r'(byte|word|dword|qword) ptr', rest)[1]]
    if rep and regs['rcx'] == 0: return []
    seg = re.search(r'([fg]s):\[rsi\]', rest)
    src, dst = (regs['rsi'] + (regs.get(seg[1], 0) if seg else 0)) & M64, regs['rdi']
    order = {'movs': [(src, False), (dst, True)], 'stos': [(dst, True)], 'lods': [(src, False)], 'scas': [(dst, False)],
             'cmps': [(dst, False), (src, False)]}[op]
    return [('access', a, w, write, False) for a, write in order]

# I3 (SDM Vol.2 "LOCK"): the forms LOCK may prefix, each with a memory destination (xchg: either operand).
LOCKABLE = {'add', 'adc', 'and', 'btc', 'btr', 'bts', 'cmpxchg', 'cmpxchg8b', 'cmpxchg16b', 'dec', 'inc', 'neg', 'not', 'or', 'sbb',
            'sub', 'xor', 'xadd', 'xchg'}

def events(text, regs, next_rip):
    """One instruction's guest data accesses and branch-target check, in architectural order:
    ('access', address, bytes, write intent, stack segment), ('target', register value | ('mem', address)) and
    ('divide', signed, bytes, divisor value | ('mem', address), rax, rdx); I3: ('ud',) for LOCK on a form that is not
    lockable (#UD before anything), ('align',) for CMPXCHG16B on an operand not 16-byte aligned (#GP(0) before any access)."""
    if text.startswith('lock '):
        text = text[5:]
        m, ops = text.split()[0], split_operands(text)
        if m not in LOCKABLE or not any(MEM.fullmatch(o) for o in (ops if m == 'xchg' else ops[:1])): return [('ud',)]
    m, ops = text.split()[0], split_operands(text)
    if m == 'cmpxchg16b' and MEM.fullmatch(ops[0]):
        x = MEM.fullmatch(ops[0]); a, _ = address(x[3], regs, next_rip)
        if x[2] in ('fs', 'gs'): a = (a + regs.get(x[2], 0)) & M64
        if a & 15: return [('align',)]
    # I2: a single string instruction is one element; a REP form's later elements depend on the earlier ones (counted
    # per element by tests/faults/run_slice2_faults.py from QEMU's signal context), so it is never guessed here.
    if (one := string_events(text, regs)) is not None:
        if STRING.fullmatch(text.strip())[1]: raise Unsupported(text)
        return one
    def mem(op):
        # I7: an FS/GS override adds that segment's base (`regs['fs']`/`regs['gs']`, from the program) and makes the
        # reference an FS/GS one (#GP(0) when non-canonical, whatever the base register); CS/DS/ES/SS are ignored (owner
        # decision, November 3): SS-class (#SS(0)) for an RSP/RBP base.
        x = MEM.fullmatch(op)
        if not x: return None
        a, base = address(x[3], regs, next_rip)
        if x[2] in ('fs', 'gs'): return (a + regs.get(x[2], 0)) & M64, SIZES[x[1]] if x[1] else None, False
        return a, SIZES[x[1]] if x[1] else None, base in STACK_BASES
    def reg_width(op, default=8): return ref.WIDTH[op] // 8 if op in ref.WIDTH else default
    rsp = regs['rsp']
    def operand_width(op):     # push/pop operand: memory with its size (qword or word), r64/r16, or an immediate (8)
        x = mem(op)
        w = (x[1] if x else ref.WIDTH.get(op, 64) // 8 if op in ref.WIDTH else 8 if m == 'push' else None)
        if w not in (2, 8): raise Unsupported(text)
        return w
    if m == 'push' and len(ops) == 1:
        x, w = mem(ops[0]), operand_width(ops[0])
        return ([('access', x[0], w, False, x[2])] if x else []) + [('access', (rsp - w) & M64, w, True, True)]
    if m == 'pop' and len(ops) == 1:
        w, out = operand_width(ops[0]), [('access', rsp, operand_width(ops[0]), False, True)]
        if MEM.fullmatch(ops[0]):     # the destination address uses RSP after the increment
            x = MEM.fullmatch(ops[0]); a, base = address(x[3], dict(regs, rsp=(rsp + w) & M64), next_rip)
            seg = x[2] in ('fs', 'gs')
            out.append(('access', (a + regs.get(x[2], 0)) & M64 if seg else a, w, True, not seg and base in STACK_BASES))
        return out
    # I1: pushf and enter (nesting level 0) push one qword; leave reads [RBP] (a stack access; RSP and RBP change after it);
    # a prefetch hint never faults (SDM PREFETCHh: no exceptions but #UD for LOCK), whatever its address.
    if m in ('pushfq', 'enter') and (m == 'pushfq' or len(ops) == 2 and int(ops[1], 0) == 0):
        return [('access', (rsp - 8) & M64, 8, True, True)]
    if m == 'leave' and not ops: return [('access', regs['rbp'], 8, False, True)]
    if m.startswith('prefetch'): return []
    if m == 'ret' and (not ops or len(ops) == 1 and re.fullmatch(r'\d+|0x[0-9a-f]+', ops[0])):    # ret / ret imm16
        return [('access', rsp, 8, False, True), ('target', ('mem', rsp))]
    if m in ('jmp', 'call') and len(ops) == 1 and (mem(ops[0]) or ops[0] in ref.R64):
        x = mem(ops[0])
        if x and x[1] not in (None, 8): raise Unsupported(text)
        out = [('access', x[0], 8, False, x[2]), ('target', ('mem', x[0]))] if x else [('target', regs[ops[0]])]
        return out + ([('access', (rsp - 8) & M64, 8, True, True)] if m == 'call' else [])     # the push follows the check
    # Anything else that transfers control (jcc, direct jmp/call, loop, ...) is not straight-line: never guessed.
    if m in ('jmp', 'call', 'ret', 'push', 'pop', 'enter', 'pushf', 'popf', 'popfq') or m.startswith('j') or m.startswith('loop') or m in ('iret', 'iretq', 'int', 'syscall'):
        raise Unsupported(text)
    if m in ('div', 'idiv') and len(ops) == 1:      # the divisor is read, then checked
        x = mem(ops[0])
        if x and not x[1]: raise Unsupported(text)
        w = x[1] if x else reg_width(ops[0])
        return ([('access', x[0], w, False, x[2])] if x else []) + \
            [('divide', m == 'idiv', w, ('mem', x[0]) if x else reg_value(ops[0], regs), regs['rax'], regs['rdx'])]
    mems = [i for i, o in enumerate(ops) if MEM.fullmatch(o)]
    if m in ('lea', 'nop') or not mems: return []
    i = mems[0]; a, w, ss = mem(ops[i])
    w = w or reg_width(ops[1 - i] if len(ops) > 1 else '', 0)
    if not w: raise Unsupported(text)
    if m in gen.flags.BITTEST:
        # AMD APM vol.3 BT/BTC/BTR/BTS: access2/4/8 bytes for16/32/64-bit operands. An immediate offset is
        # modulo the operand width; it selects a bit inside this unit and never moves the unit's address.
        # Register offsets can select a different signed unit; that form remains outside this runner's model.
        if not re.fullmatch(r'-?\d+|0x[0-9a-f]+', ops[1]): raise Unsupported(text)
        return [('access', a, w, m != 'bt', ss)]
    # A memory destination is written (mov/setcc) or read-modify-written (write intent); cmp/test only read, and
    # so does the implicit-destination one-operand group (mul/imul/div/idiv). xchg writes its memory operand either way.
    write = (i == 0 or m == 'xchg') and m not in ('cmp', 'test', 'mul', 'imul', 'div', 'idiv')
    return [('access', a, w, write, ss)]

# The driver's guest tables (natemu-host run-program), entry bits.
P, RW, US, PS, XD = 1, 2, 4, 1 << 7, 1 << 63
RSVD = 0x000f_ff00_0000_0000        # bits 51:40: MAXPHYADDR 40 (the walker's profile)
LARGE, HIGH = 0x20_0000, 0xffff_8000_0000_0000

def entry_key(level, va): return level, (va & M64) >> (12 + 9 * (level - 1))

class Machine:
    """One case's guest tables and controls, as the driver builds them, and the expected walks.

    Tables: every entry present and user; code-page leaves read-only and executable, data-page leaves writable and,
    with NXE, not executable (a page in both: writable and executable); a `large` 2 MiB range is one PDE leaf
    (writable if a data page is in it, not executable unless a code page is); then the edits, in order: `unmap`/
    `readonly` clear P/R/W in a page's leaf, `entry` (va, level, set, clear) any entry of the walk. Controls: CPL (0|3),
    CR0.WP, CR4.SMEP, EFER.NXE (defaults 3, 1, 0, 1).

    `walk` follows SDM vol. 3 ch. 4 for 4-level paging: a non-present entry faults (P=0) whatever its other bits; a
    present entry with a reserved bit (51:40 under MAXPHYADDR 40, XD without NXE, PS in a PML4E or PDPTE: no 1 GiB
    pages, 20:13 in a 2 MiB leaf) faults with RSVD=1, P=1; access rights (4.6) from R/W and U/S of every level: CPL3
    needs U everywhere, a write needs R/W everywhere unless CPL0 with WP=0, a fetch needs XD clear everywhere (NXE) and,
    at CPL0 with SMEP, a supervisor page. Error code: P, W (write intent), U (CPL3), RSVD, I (fetch, with NXE or SMEP).
    natemu's A/D policy (the walker's, QEMU's order): a leaf gets A, and D for write intent, when its access passes;
    the accesses of an instruction and the pages of one access go in order, so an earlier page keeps A/D when a later
    one faults.

    Memory types (M2): PWT, PCD and PAT bits select a memory type and change no walk outcome or value here (UC RAM's
    accesses run their instruction alone, M2 addendum 2); the cells set them (`MEMTYPES`). Walker refusals (the resident halts instead of guessing; a
    refusal, never a wrong result): PS in a PDPTE is reserved (no 1 GiB pages: the boot-phase CPUID must report
    Page1GB=0); the A bit of a non-leaf entry is set by the walk but not compared."""
    def __init__(self, code, data, mut):
        self.cpl, self.wp, self.smep, self.nxe = (mut.get(k, d) for k, d in (('cpl', 3), ('wp', 1), ('smep', 0), ('nxe', 1)))
        self.large = {r & ~(LARGE - 1) for r in mut.get('large', [])}
        self.e, self.a, self.d = {}, set(), set()
        for pg in sorted(set(code) | set(data)):
            for level in (4, 3, 2): self.e.setdefault(entry_key(level, pg), P | RW | US)
            if pg & ~(LARGE - 1) not in self.large:
                self.e[entry_key(1, pg)] = P | US | (RW if pg in data else 0) | (XD if self.nxe and pg not in code else 0)
        for r in self.large:
            inside = [pg for pg in set(code) | set(data) if pg & ~(LARGE - 1) == r]
            self.e[entry_key(2, r)] = P | US | PS | (RW if set(inside) & set(data) else 0) \
                | (XD if self.nxe and not set(inside) & set(code) else 0)
        edits = [(pg, None, 0, P) for pg in mut.get('unmap', [])] + [(pg, None, 0, RW) for pg in mut.get('readonly', [])]
        for va, level, set_, clear in edits + list(mut.get('entry', [])):
            k = self.leaf(va) if level is None else entry_key(level, va)
            if k not in self.e: raise ValueError(f'{va:#x}: no level-{k[0]} entry to edit')
            self.e[k] = (self.e[k] | set_) & ~clear
    def leaf(self, va): return entry_key(2 if va & ~(LARGE - 1) in self.large else 1, va)
    def walk(self, va, kind):
        """(None, error code) for a #PF of a `kind` ('r', 'w' or 'x') access to `va`, else (leaf, 0) with A/D set."""
        error = (2 if kind == 'w' else 0) | (4 if self.cpl == 3 else 0) | (16 if kind == 'x' and (self.nxe or self.smep) else 0)
        rw, us, xd = True, True, False
        for level in (4, 3, 2, 1):
            e = self.e.get(entry_key(level, va), 0)
            if not e & P: return None, error
            large = level == 2 and e & PS
            if e & RSVD or (not self.nxe and e & XD) or (level >= 3 and e & PS) or (large and e & 0x1fe000):
                return None, error | 9
            rw, us, xd = rw and e & RW, us and e & US, xd or e & XD
            if level == 1 or large:
                if (self.cpl == 3 and not us) or (kind == 'w' and not rw and (self.cpl == 3 or self.wp)) \
                        or (kind == 'x' and (xd or (self.cpl == 0 and self.smep and us))):
                    return None, error | 1
                k = entry_key(level, va)
                self.a.add(k)
                if kind == 'w': self.d.add(k)
                return k, 0
    def fetch(self, start, length):
        """The exception of fetching an instruction's bytes, or None: #GP(0) at a non-canonical byte, else #PF with
        CR2 = its first byte in the faulting page, pages in address order. Only the first 15 bytes are fetched: a longer
        instruction is #GP(0) (SDM Vol.3 Interrupt 13 (#GP), "Exceeding the instruction length limit of 15 bytes"),
        after a fetch fault in its first 15 bytes (Vol.3 Table 7-2). Not fetching the 16th is natemu policy: the SDM is
        silent; Bochs does the same, QEMU fetches the next page first (#PF wins there)."""
        length = min(length, 15)
        for page in sorted({start & ~(PAGE - 1), (start + length - 1) & ~(PAGE - 1)}):
            if not canonical(max(start, page)): return (13, 0, 0)
            leaf, error = self.walk(max(start, page), 'x')
            if leaf is None: return (14, max(start, page), error)
        return None

def first_fault(evs, machine, read=None):
    """The x86 exception of one instruction's events on the `Machine`, or None (its accesses set A/D). Events from
    `reference_events` carry their divide/target verdicts (`read` unused); raw `events` read memory through `read`."""
    for e in evs:
        if e[0] in ('ud', 'align'): return (6, 0, 0) if e[0] == 'ud' else (13, 0, 0)
        if e[0] == 'divide' and len(e) == 4:      # resolved: ('divide', signed, bytes, ('de', bool) | ('unreadable', why))
            if e[3][0] == 'unreadable': raise Unsupported(e[3][1])
            if e[3][1]: return (0, 0, 0)
            continue
        if e[0] == 'target' and isinstance(e[1], tuple) and e[1][0] in ('canonical', 'unreadable'):     # resolved
            if e[1][0] == 'unreadable': raise Unsupported(e[1][1])
            if not e[1][1]: return (13, 0, 0)
            continue
        if e[0] == 'divide':
            _, signed, w, src, rax, rdx = e
            d = int.from_bytes(read(src[1], w), 'little') if isinstance(src, tuple) else src
            if divide_error(signed, w, d, rax, rdx): return (0, 0, 0)
            continue
        if e[0] == 'target':
            value = int.from_bytes(read(e[1][1], 8), 'little') if isinstance(e[1], tuple) else e[1]
            if not canonical(value): return (13, 0, 0)
            continue
        _, a, w, write, ss = e
        last = (a + w - 1) & M64
        if not (canonical(a) and canonical(last)): return (12 if ss else 13, 0, 0)
        for page in sorted({a & ~(PAGE - 1), last & ~(PAGE - 1)}, key=lambda p: (p - (a & ~(PAGE - 1))) & M64):
            leaf, error = machine.walk(max(a, page), 'w' if write else 'r')
            if leaf is None: return (14, max(a, page), error)
    return None

def pages(a, n): return range(a & ~(PAGE - 1), a + n, PAGE)

def layout(p, mutations):
    """The test driver's guest tables for program `p` (tests/lib/program_judge.py descriptions, natemu-host run-program)
    with the case's mutations and controls (`Machine`)."""
    rip = ref.num(p['rip'])
    data = {pg for m in p['memory'] for pg in pages(ref.num(m['addr']), len(m['data']) // 2)}
    return Machine(set(pages(rip, len(p['code']) // 2)), data, mutations)

def describe(line, evs, f, fetched=False):
    m = line.split()[0]
    acc = [e for e in evs if e[0] == 'access']
    if f[0] == 6: return f'#UD {line}'
    if f[0] == 13 and not evs and not fetched: return '#GP instruction too long'
    if any(e[0] == 'align' for e in evs): return f'#GP align {line}'
    if f[0] == 0: return f'#DE {m}{8 * next(e[2] for e in evs if e[0] == "divide")}' + (' mem' if acc else '')
    crossing = ' crossing' if any((a ^ (a + w - 1)) >> 12 for _, a, w, _, _ in acc) else ''
    if fetched: what = 'fetch'
    elif m in ('push', 'pop', 'ret', 'call', 'jmp'): what = m
    elif not any(e[3] for e in acc): what = 'load'
    else: what = 'store' if m in ('mov', 'movabs') or m.startswith('set') else 'rmw'
    return {14: '#PF', 13: '#GP', 12: '#SS'}[f[0]] + ' ' + what + crossing + (' (div)' if m in ('div', 'idiv') else '')

_offsets = {}

def assemble_all(programs):
    """Assembles many programs (each the `lines` of `offsets`) in one clang run: `offsets` then has their answers."""
    new = [p for p in dict.fromkeys(map(tuple, programs)) if p not in _offsets]
    if not new: return
    own = lambda n, line: re.sub(r'\be(\d+)\b', rf'p{n}e\1', line)       # the label a line names (fault_cases.STRADDLE_FETCH)
    code, at = ref.assemble('\n'.join(x for n, p in enumerate(new) for x in (f'p{n}:', *(f'{own(n, l)}\np{n}e{i}:' for i, l in enumerate(p)))), labels=True)
    for n, p in enumerate(new):
        start, *ends = at[f'p{n}'], *(at[f'p{n}e{i}'] for i in range(len(p)))
        _offsets[p] = code[start:ends[-1]], [0] + [e - start for e in ends]

def offsets(lines):
    """(code, instruction start offsets and the end) from assembling the lines."""
    if got := _offsets.get(tuple(lines)): return got[0], got[1][:]
    code, labels = ref.assemble('\n'.join(f'{l}\ne{i}:' for i, l in enumerate(lines)), labels=True)
    return code, [0] + [labels[f'e{i}'] for i in range(len(lines))]

def reader(result):
    q = result['qemu']
    regions = [(ref.num(m['addr']), bytes.fromhex(m['data'])) for m in q['memory']]
    def read(a, n):
        for base, data in regions:
            if base <= a and a + n <= base + len(data): return data[a - base:a - base + n]
        raise Unsupported(f'read of {a:#x} outside the regions')
    return read

def state(result): return dict(zip(ref.REGS, (ref.num(v) for v in result['qemu']['gpr'])))

def tuples(x): return tuple(tuples(v) for v in x) if isinstance(x, (list, tuple)) else x

def reference_events(result, text, segs, next_rip):
    """`events` of one instruction in the QEMU prefix state `result`, the memory it reads for a divisor or a branch target
    resolved there into the verdict (#DE or not, canonical or not). A value derived from QEMU's answer: with
    NATEMU_ANSWERS seed/locked it is kept in the lock's aux (tools/reference/answers.py), so locked runs need no QEMU.
    Raises Unsupported as `events` does."""
    def derive(r):
        try: evs = events(text, dict(state(r), **segs), next_rip)
        except Unsupported as e: return ['unsupported', str(e)]
        read, out = reader(r), []
        def resolved(f):
            try: return f()
            except Unsupported as e: return ('unreadable', str(e))
        for e in evs:
            if e[0] == 'divide':
                _, signed, w, src, rax, rdx = e
                d = (lambda: int.from_bytes(read(src[1], w), 'little')) if isinstance(src, tuple) else (lambda: src)
                e = ('divide', signed, w, resolved(lambda: ('de', divide_error(signed, w, d(), rax, rdx))))
            elif e[0] == 'target':
                t = e[1]
                v = (lambda: int.from_bytes(read(t[1], 8), 'little')) if isinstance(t, tuple) else (lambda: t)
                e = ('target', resolved(lambda: ('canonical', canonical(v()))))
            out.append(e)
        return ['ok', out]
    got = tuples(answers.derive(result, f'events/{next_rip:#x}/{text}', derive))
    if got[0] == 'unsupported': raise Unsupported(got[1])
    return list(got[1])
def bases(p): return {'fs': ref.num(p.get('fsbase', 0)) & M64, 'gs': ref.num(p.get('gsbase', 0)) & M64}    # I7
