"""Guest programs with page-table roots of their own per vCPU and process, the checks they count, their runs and their check."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E402,F401
ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path[:0] = [str(ROOT / 'tools'), str(ROOT / 'tools' / 'reference'), str(ROOT / 'tools' / 'bench' / 'smp')]
import functools
import programs as P
import k1_counters
import multi_vcpu_program as U
import smp
import vcpu_checks
from models import segment_model as sm
from testkit.driver import Check, Group, Run

CODE, AREA, IDT, IDTR, GDT, TSS, RSP0, USTACK, STACK = U.CODE, U.AREA, U.IDT, U.IDTR, U.GDT, U.TSS, U.RSP0, U.USTACK, U.STACK
FV, FE, FC = (lambda v: AREA(v) + 0x9000), (lambda v: AREA(v) + 0x9008), (lambda v: AREA(v) + 0x9010)   # fault vector, error, CR2


TB = lambda v: 0x340000 + 0x10000 * v          # vCPU v's tables: P's PML4, PDPT, PD, PT; Q's; the shared high PDPT, PD, PT
FR = lambda v, k: 0x380000 + 0x10000 * v + 0x1000 * k  # vCPU v's frames (12; two vCPUs at most below the stacks)
LOW_PDPT = U.TABLES + 0x1000                   # run_u4's identity map (0x100000-0x3fffff), shared by every root
NONLEAF, LEAF, GLOBAL = 0x27, 0x67, 0x100      # P RW US A; P RW US A D; G
XD = 1 << 63


H_UD, H_SS, H_GP, H_PF, H_SVC = 0x3600, 0x3640, 0x3680, 0x36c0, 0x3740
VEC_SVC = 0x81
# Frames: code A, A2, B (`mov eax, value; ret` at +0x100), data A, A2, B (the value at +0x100), G1, G2 (G's), R, X, U, cross.
FAC, FA2C, FBC, FAD, FA2D, FBD, FG1, FG2, FRO, FXD, FUC, FCR = range(12)
VAL = lambda v, k: 0x10000 * (v + 1) + 0x100 + k
GPR = U.GPR


def qwords(d):
    return U.qwords(d)


def roots(v, supervisor=False):
    """(memory, P's root, Q's root, P's PT, Q's PT, the shared high PT): P and Q map V, D (and the pcid-controls pages) to
    their own frames; G (global) is the shared high table's; PML4[0] is the identity map of every program (run_u4.py's,
    whose 4 KiB pages are user pages; `supervisor`: a copy of it whose 4 KiB pages, the program's code, are supervisor
    pages, so a CPL 0 fetch from them passes SMEP)."""
    b = TB(v)
    p4, p3, p2, p1, q4, q3, q2, q1, h3, h2, h1, s3, s2, s1 = (b + 0x1000 * k for k in range(14))
    low = LOW_PDPT
    extra = []
    if supervisor:
        low = s3
        extra = [(s3, qwords({0: s2 | NONLEAF})), (s2, qwords({0: s1 | NONLEAF, 1: 0x200000 | 0xE7})),
                 (s1, qwords({k: (k << 12) | 0x63 for k in range(256, 512)}))]
    own = lambda c, d: {1: FR(v, c) | LEAF, 2: FR(v, d) | LEAF, 3: FR(v, FRO) | 0x65, 4: FR(v, FXD) | LEAF | XD,
                        5: FR(v, FUC) | LEAF, 6: FR(v, FCR) | LEAF}
    mem = extra + [(p4, qwords({0: low | NONLEAF, 1: p3 | NONLEAF, 511: h3 | NONLEAF})), (p3, qwords({0: p2 | NONLEAF})),
           (p2, qwords({0: p1 | NONLEAF})), (p1, qwords(own(FAC, FAD))),
           (q4, qwords({0: low | NONLEAF, 1: q3 | NONLEAF, 511: h3 | NONLEAF})), (q3, qwords({0: q2 | NONLEAF})),
           (q2, qwords({0: q1 | NONLEAF})), (q1, qwords(own(FBC, FBD))),
           (h3, qwords({0: h2 | NONLEAF})), (h2, qwords({0: h1 | NONLEAF})), (h1, qwords({3: FR(v, FG1) | 0x63 | GLOBAL}))]
    return mem, p4, q4, p1, q1, h1


def frames(v):
    """(addr, bytes) of vCPU v's frames: code frames return their value, data frames hold it at +0x100."""
    out = []
    for k in range(12):
        t = bytearray(b'\x90' * 0x200)
        if k in (FAC, FA2C, FBC, FUC):
            t[0x100:0x106] = b'\xb8' + VAL(v, k).to_bytes(4, 'little') + b'\xc3'
        else:
            t[0x100:0x104] = VAL(v, k).to_bytes(4, 'little')
        out.append((FR(v, k), bytes(t)))
    return out


def gdt_tss(v):
    """vCPU v's GDT (0x08 code64, 0x10 data, 0x18 data DPL 3, 0x20 code64 DPL 3, 0x28 code32 DPL 3, 0x30 its TSS, 0x40
    code32 DPL 0) and TSS (RSP0), and the CPL 0 text loading them."""
    gdt = {0x08: sm.code(), 0x10: sm.data(), 0x18: sm.data(3), 0x20: sm.code(3), 0x28: sm.code(3, l=0, d=1),
           0x40: sm.code(0, l=0, d=1)}
    image = bytearray(0x48)
    for sel, raw in gdt.items():
        image[sel:sel + 8] = raw.to_bytes(8, 'little')
    image[0x30:0x40] = sm.system_descriptor(TSS(v), 0x67, 9)
    tss = bytearray(0x68)
    tss[4:12] = RSP0(v).to_bytes(8, 'little')
    mem = [(GDT(v), bytes(image)), (GDT(v) + 0x100, (0x47).to_bytes(2, 'little') + GDT(v).to_bytes(8, 'little')),
           (TSS(v), bytes(tss)), (RSP0(v) - 0x1000, bytes(0x1000)), (USTACK(v) - 0x1000, bytes(0x1000))]
    return mem, f'    lgdt [{GDT(v) + 0x100:#x}]\n    mov eax, 0x30\n    ltr ax\n'


def program(v, cr3, body, svc=''):
    """vCPU v's code: its root, IDT, GDT and TSS, stack, `body`, then its end; the fault handlers and the INT 0x81 service
    (`svc`, the caller's text, ended here by IRETQ) at fixed offsets before the end."""
    def handler(vector, error, cr2=False):
        text = f'    mov qword [{FV(v):#x}], {vector}\n'
        text += f'    pop qword [{FE(v):#x}]\n' if error else f'    mov qword [{FE(v):#x}], 0\n'
        if cr2:
            text += f'    push rax\n    mov rax, cr2\n    mov [{FC(v):#x}], rax\n    pop rax\n'
        return text + '    mov [rsp], r10\n    iretq\n'
    _, load = gdt_tss(v)
    text = f"""org {CODE(v):#x}
    mov rax, {cr3:#x}
    mov cr3, rax
    lidt [{IDTR(v):#x}]
    mov rsp, {STACK(v):#x}
{load}    xor r8d, r8d
    xor r9d, r9d
    xor r14d, r14d
    xor r15d, r15d
pcid_main:
{body}
    jmp pcid_end
    times {H_UD:#x} - ($ - $$) int3
{handler(6, False)}    times {H_SS:#x} - ($ - $$) int3
{handler(12, True)}    times {H_GP:#x} - ($ - $$) int3
{handler(13, True)}    times {H_PF:#x} - ($ - $$) int3
{handler(14, True, True)}    times {H_SVC:#x} - ($ - $$) int3
{svc}    iretq
    times {U.H_EXIT:#x} - ($ - $$) int3
    add rsp, 40
    jmp pcid_end
    times {U.H_END:#x} - ($ - $$) int3
pcid_end:
    nop
"""
    return P.asm(text)


def idt(v):
    gates = {6: H_UD, 12: H_SS, 13: H_GP, 14: H_PF, VEC_SVC: H_SVC, 0x80: U.H_EXIT}
    table = b''.join(U.gate(CODE(v) + gates[k], 3) if k in gates else bytes(16) for k in range(256))
    return [(IDT(v), table), (IDTR(v), (0xfff).to_bytes(2, 'little') + IDT(v).to_bytes(8, 'little'))]


def description(n, bodies, memory):
    lines = ['identity'] + [f'body {CODE(v):#x} {bodies[v].hex()}' for v in range(n)]
    items = U.tables(1)[0] + list(memory) + [x for v in range(n) for x in idt(v) + gdt_tss(v)[0] + frames(v)]
    items += [(FV(v), bytes(0x100)) for v in range(n)]
    lines += [f'memory {a:#x} {b.hex()}' for a, b in items]
    lines += [f'region {STACK(v) - 0x1000:#x} 0x1000' for v in range(n)] + [f'region {U.SHARED:#x} 0x1000']
    for v in range(n):
        lines += ['cpu', f'rip {CODE(v):#x}', 'rflags 0x2', 'cpl 0', 'if 0',
                  'gpr ' + ' '.join(hex(STACK(v)) if r == 'rsp' else '0x0' for r in GPR)]
    return '\n'.join(lines) + '\n', [CODE(v) + len(bodies[v]) for v in range(n)]


class Checks:
    """A program's checks: `tags` describes each by its number (r14 of the first failure)."""
    def __init__(self, v, mutate=False, mutate_at=None):
        self.v, self.tags, self.count, self.mutate, self.mutate_at = v, {}, 0, mutate, mutate_at

    def _tag(self, what):
        self.count += 1
        self.tags[self.count] = what
        return self.count

    def _wrong(self, tag):
        # The negative control: the one check `mutate_at` names (the first by default) expects a wrong answer.
        return self.mutate and tag == (self.mutate_at or 1)

    def _verdict(self, tag, ok_jumps):
        l = U.lab('k')
        return (ok_jumps.format(ok=f'{l}_ok') + '    inc r9\n' + U.FIRST.format(l=f'{l}_ok', tag=tag) + f'{l}_ok:\n')

    def value(self, code, wants, what):
        """`code` leaves a value in rax: it must be one of `wants` (64-bit compares)."""
        tag = self._tag(what)
        if self._wrong(tag):
            wants = [w ^ 0x5a5a for w in wants]
        jumps = ''.join(f'    mov rcx, {w & (1 << 64) - 1:#x}\n    cmp rax, rcx\n    je {{ok}}\n' for w in wants)
        return code + '    inc r8\n' + self._verdict(tag, jumps)

    def fault(self, code, vector, what, error=None, cr2=None, pop=0):
        """`code` must raise `vector` (None: nothing) with `error` (and CR2 `cr2`); r10 is its resume point. `pop`: bytes
        the fault left on the stack (a CALL whose target's fetch faulted)."""
        tag = self._tag(what)
        if self._wrong(tag):
            vector = None if vector is not None else 13
        l = U.lab('f')
        want = -1 if vector is None else vector
        text = (f'    mov qword [{FV(self.v):#x}], -1\n    lea r10, [rel {l}_r]\n{code}    jmp {l}_n\n{l}_r:\n'
                + (f'    add rsp, {pop}\n' if pop else '') + f'{l}_n:\n    inc r8\n    mov rax, [{FV(self.v):#x}]\n')
        jumps = f'    cmp rax, {want}\n    jne {l}_bad\n'
        if error is not None and vector is not None:
            jumps += f'    cmp qword [{FE(self.v):#x}], {error}\n    jne {l}_bad\n'
        if cr2 is not None and vector is not None:
            jumps += f'    mov rcx, {cr2:#x}\n    cmp [{FC(self.v):#x}], rcx\n    jne {l}_bad\n'
        return text + self._verdict(tag, jumps + '    jmp {ok}\n' + f'{l}_bad:\n')


def oracle_of(checks, g):
    out = []
    for v, c in enumerate(checks):
        if g[v]['r9'] or g[v]['r8'] != c.count:
            first = c.tags.get(g[v]['r14'], '?')
            out.append(f"cpu{v}: {g[v]['r9']} of {g[v]['r8']} checks failed (want 0 of {c.count}); first: "
                       f"#{g[v]['r14']} {first} (eax {g[v]['r15']:#x})")
    return out


def judge_of(checks):
    return functools.partial(oracle_of, checks)         # (a group's data is pickled: no nested function)


def interp_stop(c, vector, at):
    """An interpreter's typed stop, #vector(0) at `at`: (another stop than that fault, the fault at another address), each a
    finding or None."""
    fault = [smp.num(x) for x in c.get('fault') or []]
    text = f"stopped {c['stop']} {c.get('reason')} fault {fault} at {c['rip']} (want the interpreter's #GP(0) at {at:#x})"
    if c['stop'] != 'resident' or 'interp' not in c.get('reason', '') or fault[:2] != [vector, 0]:
        return text, None
    return None, text if smp.num(c['rip']) != at else None


def group_of(case, n, block, r):
    """The one run and check of `r`, one of BUILD's; its data is what `verdict` needs."""
    text, ends = description(n, r['bodies'], r['memory'])
    name = f"{case}-{r['tag']}/n{n}/b{block}"
    # (The PCID slots, the check mode and its limits are the case's launch: tests/system/family.toml.)
    sets = {'debug.translation.pic': 'off', **r.get('sets', {})}
    extra = ['--compile-deadline-ms', '30000'] + ([str(block)] if block else [])
    return Group(name, runs=(Run(name, text, tuple(extra), sets, deadline=300),),
                 data=(case, block, {k: r.get(k) for k in ('judge', 'counters', 'end')}, ends))


def verdict(case, block, r, ends, result, mutate, strict_counters):
    """What the run's report says: {problems, counters, oracle}; the oracle's findings are problems too."""
    rc, out, err = result.status, result.report, result.stderr
    problems, counters, oracle = [], {}, []
    if rc != 0 or not out:
        problems.append(f'driver exit {rc}: {err.strip()[-600:]}')
    else:
        cpus = out.get('cpus') or [out]
        end = r.get('end')
        for v, c in enumerate(cpus):
            if end:     # an interpreter's typed stop: #GP(0) at `pcid_fault`
                other, elsewhere = interp_stop(c, end[1], end[2])
                # (The negative control moves the address alone: another stop is not what it must find.)
                (problems if mutate else oracle).extend([f'cpu{v} {other}'] if other else [])
                oracle.extend([f'cpu{v} {elsewhere}'] if elsewhere else [])
                continue
            if c['stop'] != 'reached' or smp.num(c['rip']) != ends[v]:
                problems.append(f"cpu{v} stopped {c['stop']} {c['reason']} at {c['rip']} (end {ends[v]:#x})")
            problems += [f'cpu{v} {p}' for p in vcpu_checks.per_vcpu_checks(c) if 'host requests' not in p]
        if not problems and r['judge']:
            oracle = r['judge']([U.gprs(c) for c in cpus])
        problems += oracle
        counters = k1_counters.counter_checks(out, r['counters'], block)
        if strict_counters:
            problems += [f'counter {k}: {v}' for k, v in counters.items() if v.startswith('fail')]
            if case == 'pcid-page-record' and not problems:
                for v, c in enumerate(cpus):
                    unk = c['stats']['k1'].get('fast_miss', {}).get('declined', {}).get('unknown', 0)
                    if unk != 0:
                        problems.append(f'cpu{v} fast_miss.declined.unknown={unk}, want 0')
    return {'problems': problems, 'counters': counters, 'oracle': oracle}


def check_of(group, results, mutate, strict_counters=False):
    """The group's check. `mutate`: the negative control, which passes exactly when the oracle failed and nothing else did."""
    e = verdict(*group.data, results[group.name], mutate, strict_counters)
    if mutate:
        other = [p for p in e['problems'] if p not in e['oracle']]
        note = f"found: {e['oracle']}"
        e['problems'] = ['the oracle found nothing'] if not e['oracle'] and not other else [f'not the oracle: {p}' for p in other]
    else:
        note = f"counters {e['counters']}"
    return Check(group.name, 'fail' if e['problems'] else 'match', e['problems'], note)
