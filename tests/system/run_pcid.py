#!/usr/bin/env python3
"""PCID stage 1's K1 cases (docs/restructure/pcid-design.md section 5, its rules in section 3.1, its cases in 3.2):
PCID and INVPCID presented exactly, and nothing kept across a CR3 load, so every case must hold whatever a load keeps.

    tests/system/run_pcid.py --fexc FEXC --out DIR --case CASE [--variant V] [--cpus 1 2] [--blocks 0 1]
        [--strict-counters] [--mutate --expect-fail]

Each vCPU runs a small bare-metal program (K1's program driver, `run-program`; run_u4.py's layout: its code, IDT, GDT and
stacks) with its own page tables: two roots P and Q, which map the same linear pages, V (code: `mov eax, imm; ret`) and D
(data), to frames of their own (PCIDs 1 and 2), and share one global kernel-half page G (CR4.PGE) and the identity map
of the program. #UD, #SS, #GP and #PF are caught: the handler records the vector, the error code (and CR2) and resumes at
the address the probe put in r10. Every check counts in r8; a failed one in r9, the first in r14 (its tag) and r15 (the
value seen). The verdict is the guest's oracle: every vCPU at its end with r9 = 0 and r8 its checks. Where the SDM lets a
TLB keep an entry (a load with bit 63 set, INVPCID type 3 for a global page) either frame passes; where it requires an
invalidation (SDM Vol.3A 5.10.4.1) only the new one.

Cases:
- `pcid-arch` (one vCPU): the architectural rules with no reference but the SDM's (QEMU's TCG has no PCID): CPUID.1:ECX
  bit 17 and CPUID.(7,0):EBX bit 10; MOV to CR3 with bit 63 or a bit above MAXPHYADDR (#GP, CR3 unchanged), its read-back
  (bit 63 never stored, bits 11:0 kept: PWT/PCD or the PCID); MOV to CR4 setting PCIDE with CR3[11:0] not 0 (#GP, CR4
  unchanged) and clearing it with any; INVPCID's faults: LOCK and the register form (#UD), the type (the whole register,
  > 3), reserved descriptor bits (every type), a non-zero PCID with PCIDE = 0 (types 0 and 1 only), a non-canonical
  address (type 0 only), a non-canonical operand through DS (#GP(0)) and through RBP (SS: #SS(0)), a descriptor crossing
  into an absent page (#PF, CR2 that page); the fields types 2 and 3 (PCID) and 1 to 3 (address) ignore. `user`: at CPL 3
  MOV to and from CR3 and CR4 and INVPCID are #GP(0), INVPCID through a non-canonical RBP too (the CPL is checked before
  the operand). `interp-pg`, `interp-cr3`, `interp-nolma`: the boot-time interpreter (compatibility mode at CPL 0, and
  protected mode without paging): clearing CR0.PG with PCIDE = 1, setting PCIDE with CR3[11:0] not 0, and setting it
  with IA-32e mode inactive are #GP(0), the interpreter's typed stop at that instruction.
- `pcid-flush`: K rounds of loads of P and Q, with and without bit 63, and P's PTEs for V and D changed between them: after
  a load without bit 63 the new frame; after one with bit 63 P's old or new frame, never Q's. `base` at CPL 0; `user`
  with V and D used at CPL 3 (the loads through INT 0x81), so through the user space and its L1 tables.
- `pcid-invpcid`: each type on V, D and G: type 0 (the current PCID's address) and 1 (the current PCID, and another one
  before a load of it with bit 63) make the new frame required; type 3 leaves G's old frame allowed, type 2 does not;
  INVLPG ends a global page's old frame.
- `pcid-pcide`: D and G changed under P (PCID 1) with no invalidation, then PCIDE cleared: both new (SDM: every entry of
  every PCID goes, global ones too); set again with CR3[11:0] = 0 (no invalidation required: either).
- `pcid-controls`: CR0.WP, EFER.NXE and CR4.SMEP changed under P with no CR3 load, and under Q before a load of P with
  bit 63: the rights are walked again (a supervisor write to a read-only page, a read of a page with XD set and NXE
  clear, a CPL-0 fetch from a user page), not the old ones. natemu's policy, stricter than the SDM's minimum (which asks
  for an invalidation only at SMEP 0 to 1, of the current PCID: Vol.3A 5.10.4.1): its shadows bake these rights in, so
  every change of them drops everything (pcid-design.md 3.1, "everything dropped"), and stage 2 keeps that rule for
  every slot. Not a reference for hardware. `stack` changes the interrupt gate, CS descriptor and IST in place,
  remaps the pushed frame before IRETQ, then checks writes to the new read-only stack as WP changes.

`--mutate` is the negative control (the family's `-mutated` entries): each case's program expects one wrong value (P's
new frame where Q's is due, no fault where one is due, the interpreter's stop at the next instruction), so its oracle
must fail. The architectural mutations, residents broken on purpose, are tests/system/run_pcid_mutations.py's.

Counters (`--strict-counters`): each vCPU's `stats.k1.pcid` (crates/host K1Pcid): its CR3 loads by form and INVPCIDs by
type, what each case makes. Writes DIR/pcid.json and DIR/results.json; exit status 1 on any failure."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
from testkit import program_harness  # noqa: E402
from testkit import launch  # noqa: E402
import argparse, json, os

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path[:0] = [str(ROOT / 'tools'), str(ROOT / 'tools' / 'reference'), str(ROOT / 'tools' / 'bench' / 'smp')]
import run_slice1_vm as vm, run_slice3_vm as s3, smp, programs as P  # noqa: E402
from models import segment_model as sm  # noqa: E402
import testkit.results as tkr  # noqa: E402
import run_u4 as U  # noqa: E402

# ---- Layout (run_u4.py's for the program, IDT, GDT, TSS and stacks; below 4 MiB, identity-mapped) ----------------------
CODE, AREA, IDT, IDTR, GDT, TSS, RSP0, USTACK, STACK = U.CODE, U.AREA, U.IDT, U.IDTR, U.GDT, U.TSS, U.RSP0, U.USTACK, U.STACK
FV, FE, FC = (lambda v: AREA(v) + 0x9000), (lambda v: AREA(v) + 0x9008), (lambda v: AREA(v) + 0x9010)   # fault vector, error, CR2
DESC = lambda v: AREA(v) + 0x9100              # INVPCID descriptors (16 bytes each, from here)
FARP = lambda v: AREA(v) + 0x9200              # far pointers (m16:32)
TB = lambda v: 0x340000 + 0x10000 * v          # vCPU v's tables: P's PML4, PDPT, PD, PT; Q's; the shared high PDPT, PD, PT
FR = lambda v, k: 0x380000 + 0x10000 * v + 0x1000 * k  # vCPU v's frames (12; two vCPUs at most below the stacks)
LOW_PDPT = U.TABLES + 0x1000                   # run_u4's identity map (0x100000-0x3fffff), shared by every root
NONLEAF, LEAF, GLOBAL = 0x27, 0x67, 0x100      # P RW US A; P RW US A D; G
XD = 1 << 63
LOW = 0x80_0000_0000                           # PML4[1]: each root's own pages
V, D, NOTP, CROSS = LOW + 0x1000, LOW + 0x2000, LOW + 0x7000, LOW + 0x6000   # code, data; an absent page and the one before
R, X, UC = LOW + 0x3000, LOW + 0x4000, LOW + 0x5000   # pcid-controls: read-only, XD, a user code page
HIGH = 0xffff_ff80_0000_0000                   # PML4[511]: shared
G = HIGH + 0x3000                              # the global page
NOFLUSH = 1 << 63
PCIDE, PGE, SMEP, WP, NXE = 1 << 17, 1 << 7, 1 << 20, 1 << 16, 1 << 11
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


# ---- Guest snippets: each check counts in r8; a failure counts in r9, the first is r14 (tag) and r15 (eax) -----------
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


def mov(reg, value):
    return f'    mov {reg}, {value & (1 << 64) - 1:#x}\n'


def set_cr3(value):
    return mov('rax', value) + '    mov cr3, rax\n'


def cr4_or(bits):
    return '    mov rax, cr4\n' + mov('rcx', bits) + '    or rax, rcx\n    mov cr4, rax\n'


def cr4_clear(bits):
    return '    mov rax, cr4\n' + mov('rcx', ~bits) + '    and rax, rcx\n    mov cr4, rax\n'


def desc(v, k, pcid, address):
    """(memory item, address) of INVPCID descriptor k."""
    at = DESC(v) + 16 * k
    return (at, pcid.to_bytes(8, 'little') + (address & (1 << 64) - 1).to_bytes(8, 'little')), at


def invpcid(kind, at, reg='rdi'):
    return mov('rax', kind) + mov(reg, at) + f'    invpcid rax, [{reg}]\n'


def pte(table, index, value):
    return mov('rax', value) + f'    mov [{table + 8 * index:#x}], rax\n'


def call_v(addr=V):
    return mov('rdx', addr + 0x100) + '    call rdx\n'


def read(addr):
    return mov('rdx', addr + 0x100) + '    mov eax, [rdx]\n'


# ---- Cases: each returns a list of runs {tag, bodies, memory, judge, counters, end} ------------------------------------
def judge_of(checks):
    def judge(g):
        out = []
        for v, c in enumerate(checks):
            if g[v]['r9'] or g[v]['r8'] != c.count:
                first = c.tags.get(g[v]['r14'], '?')
                out.append(f"cpu{v}: {g[v]['r9']} of {g[v]['r8']} checks failed (want 0 of {c.count}); first: "
                           f"#{g[v]['r14']} {first} (eax {g[v]['r15']:#x})")
        return out
    return judge


def arch(n, variant, mutate):
    if variant.startswith('interp'):
        return interp(variant, mutate)
    v = 0
    mem, p4, q4, p1, q1, h1 = roots(v)
    c = Checks(v, mutate)
    items = [desc(v, k, pcid, a) for k, (pcid, a) in enumerate([
        (0, 0), (5, 0), (0x1000, 0), (0, 1 << 63), (0x123, 1 << 63), (5, D)])]
    mem += [m for m, _ in items]
    d = [at for _, at in items]
    gp, ud, ss, pf = 13, 6, 12, 14
    if variant == 'user':
        t = ''
        t += c.fault('    mov rax, cr3\n', gp, 'MOV from CR3 at CPL 3', error=0)
        t += c.fault(set_cr3(p4), gp, 'MOV to CR3 at CPL 3', error=0)
        t += c.fault('    mov rax, cr4\n', gp, 'MOV from CR4 at CPL 3', error=0)
        t += c.fault('    xor eax, eax\n    mov cr4, rax\n', gp, 'MOV to CR4 at CPL 3', error=0)
        t += c.fault(invpcid(2, d[0]), gp, 'INVPCID at CPL 3', error=0)
        t += c.fault(mov('rax', 2) + mov('rbp', 1 << 63) + '    invpcid rax, [rbp]\n', gp,
                     'INVPCID at CPL 3 through a non-canonical RBP: #GP (the CPL first), not #SS', error=0)
        t += c.fault(invpcid(9, d[0]), gp, 'INVPCID type 9 at CPL 3', error=0)
        body = U.to_user(v, 'pcid_user') + 'pcid_user:\n' + t + '    int 0x80\n'
        return [dict(tag=variant, bodies=[program(v, p4, body)], memory=mem, judge=judge_of([c]), counters=[])]
    t = ''
    # CPUID: PCID and INVPCID presented.
    t += c.value('    mov eax, 1\n    cpuid\n    mov eax, ecx\n    shr eax, 17\n    and eax, 1\n', [1], 'CPUID.1:ECX.PCID')
    t += c.value('    mov eax, 7\n    xor ecx, ecx\n    cpuid\n    mov eax, ebx\n    shr eax, 10\n    and eax, 1\n', [1],
                 'CPUID.(7,0):EBX.INVPCID')
    rd3, rd4 = '    mov rax, cr3\n', '    mov rax, cr4\n'
    # PCIDE = 0: bit 63 and bits above MAXPHYADDR reserved; bits 11:0 kept (PWT/PCD and ignored ones).
    t += c.fault(set_cr3(p4 | NOFLUSH), gp, 'MOV CR3 bit 63 with PCIDE = 0', error=0)
    t += c.fault(set_cr3(p4 | 1 << 40), gp, 'MOV CR3 bit 40 with PCIDE = 0', error=0)
    t += c.value(rd3, [p4], 'CR3 unchanged after the #GPs')
    t += set_cr3(p4 | 0x18) + c.value(rd3, [p4 | 0x18], 'CR3 keeps PWT/PCD with PCIDE = 0')
    # PCIDE set with CR3[11:0] not 0: #GP, CR4 unchanged.
    t += '    mov rbx, cr4\n'
    t += c.fault(cr4_or(PCIDE), gp, 'PCIDE 0 to 1 with CR3[11:0] = 0x18', error=0)
    t += c.value(rd4 + '    xor rax, rbx\n', [0], 'CR4 unchanged after that #GP')
    t += set_cr3(p4) + c.fault(cr4_or(PCIDE), None, 'PCIDE 0 to 1 with CR3[11:0] = 0')
    t += c.value(rd4 + '    shr rax, 17\n    and eax, 1\n', [1], 'CR4.PCIDE reads 1')
    # PCIDE = 1: bit 63 is the no-flush bit and is never stored; bits 11:0 the PCID; bits 62:40 reserved.
    t += set_cr3(p4 | 5 | NOFLUSH) + c.value(rd3, [p4 | 5], 'CR3 after a load with bit 63: no bit 63, PCID 5')
    t += set_cr3(p4 | 0xabc) + c.value(rd3, [p4 | 0xabc], 'CR3 with PCID 0xabc')
    t += c.fault(set_cr3(p4 | 1 << 62 | NOFLUSH), gp, 'MOV CR3 bit 62 with PCIDE = 1', error=0)
    t += c.fault(set_cr3(p4 | 1 << 40), gp, 'MOV CR3 bit 40 with PCIDE = 1', error=0)
    t += c.value(rd3, [p4 | 0xabc], 'CR3 unchanged after the #GPs (PCIDE = 1)')
    # INVPCID with PCIDE = 1: the types, the descriptor's reserved bits, its ignored fields; LOCK and the register form.
    t += c.fault(invpcid(4, d[0]), gp, 'INVPCID type 4', error=0)
    t += c.fault(invpcid(1 << 32, d[0]), gp, 'INVPCID type 1 << 32 (the whole register)', error=0)
    t += c.fault(invpcid(1, d[2]), gp, 'INVPCID type 1, descriptor bit 12', error=0)
    t += c.fault(invpcid(2, d[2]), gp, 'INVPCID type 2, descriptor bit 12', error=0)
    t += c.fault(invpcid(3, d[2]), gp, 'INVPCID type 3, descriptor bit 12', error=0)
    t += c.fault(invpcid(0, d[3]), gp, 'INVPCID type 0, a non-canonical address', error=0)
    t += c.fault(invpcid(1, d[3]), None, 'INVPCID type 1 ignores the address')
    t += c.fault(invpcid(2, d[4]), None, 'INVPCID type 2 ignores PCID and address')
    t += c.fault(invpcid(3, d[4]), None, 'INVPCID type 3 ignores PCID and address')
    t += c.fault(invpcid(0, d[5]), None, 'INVPCID type 0, PCID 5 (PCIDE = 1)')
    t += c.fault(invpcid(1, d[1]), None, 'INVPCID type 1, PCID 5 (PCIDE = 1)')
    t += c.fault(mov('rax', 2) + mov('rdi', d[0]) + '    db 0xf0, 0x66, 0x0f, 0x38, 0x82, 0x07\n', ud, 'LOCK INVPCID')
    t += c.fault(mov('rax', 2) + '    db 0x66, 0x0f, 0x38, 0x82, 0xc7\n', ud, 'INVPCID with a register operand')
    t += c.fault(mov('rax', 2) + mov('rdi', 1 << 63) + '    invpcid rax, [rdi]\n', gp, 'INVPCID, a non-canonical [rdi]', error=0)
    t += c.fault(mov('rax', 2) + mov('rbp', 1 << 63) + '    invpcid rax, [rbp]\n', ss, 'INVPCID, a non-canonical [rbp]', error=0)
    t += c.fault(invpcid(2, CROSS + 0xff8), pf, 'INVPCID, a descriptor crossing into an absent page', error=0, cr2=NOTP)
    # Clearing PCIDE with CR3[11:0] not 0 is allowed; setting it then is not.
    t += c.fault(cr4_clear(PCIDE), None, 'PCIDE 1 to 0 with CR3[11:0] = 0xabc')
    t += c.value(rd4 + '    shr rax, 17\n    and eax, 1\n', [0], 'CR4.PCIDE reads 0')
    t += c.value(rd3, [p4 | 0xabc], 'CR3 keeps its bits 11:0 when PCIDE goes')
    t += c.fault(cr4_or(PCIDE), gp, 'PCIDE 0 to 1 with CR3[11:0] = 0xabc', error=0)
    # INVPCID with PCIDE = 0: a non-zero PCID is #GP for types 0 and 1 only.
    t += c.fault(invpcid(0, d[5]), gp, 'INVPCID type 0, PCID 5, PCIDE = 0', error=0)
    t += c.fault(invpcid(1, d[1]), gp, 'INVPCID type 1, PCID 5, PCIDE = 0', error=0)
    t += c.fault(invpcid(2, d[1]), None, 'INVPCID type 2, PCID 5, PCIDE = 0')
    t += c.fault(invpcid(3, d[1]), None, 'INVPCID type 3, PCID 5, PCIDE = 0')
    t += c.fault(invpcid(1, d[0]), None, 'INVPCID type 1, PCID 0, PCIDE = 0')
    t += c.fault(invpcid(0, d[0]), None, 'INVPCID type 0, PCID 0, address 0, PCIDE = 0')
    t += set_cr3(p4)
    counters = [('k1', 'pcid.invpcid', '>=', 9), ('k1', 'pcid.loads.held', '<=', 0), ('k1', 'pcid.loads.cold', '>=', 1)]
    return [dict(tag=variant, bodies=[program(v, p4, t)], memory=mem, judge=judge_of([c]), counters=counters)]


def interp(variant, mutate):
    """The boot-time interpreter's rules, each run ending in its typed stop (#GP(0) at the instruction `pcid_fault`)."""
    v = 0
    mem, p4, q4, p1, q1, h1 = roots(v)
    mem.append((FARP(v), (0).to_bytes(4, 'little') + (0x40).to_bytes(2, 'little')))   # offset patched below
    pre = set_cr3(p4) + (cr4_or(PCIDE) if variant == 'interp-pg' else '')
    compat = {'interp-pg': '    mov eax, cr0\n    and eax, 0x7fffffff\npcid_fault:\n    mov cr0, eax\n',
              'interp-cr3': f'    mov eax, {p4 | 8:#x}\n    mov cr3, eax\n    mov eax, cr4\n    or eax, {PCIDE:#x}\npcid_fault:\n    mov cr4, eax\n',
              'interp-nolma': (f'    mov eax, cr0\n    and eax, 0x7fffffff\n    mov cr0, eax\n    mov eax, cr4\n    or eax, {PCIDE:#x}\n'
                               'pcid_fault:\n    mov cr4, eax\n')}[variant]
    if mutate:   # the negative control: the stop expected one instruction later
        compat = compat.replace('pcid_fault:\n', '') + 'pcid_fault:\n'
    body = pre + f'    jmp far dword [{FARP(v):#x}]\n    bits 32\npcid_compat:\n{compat}    ud2\n    bits 64\n'
    code = program(v, p4, body)
    # The far pointer's offset: pcid_compat's address, found by assembling the program again with a marker.
    marker = program(v, p4, body.replace('pcid_compat:\n', 'pcid_compat:\n    db 0xf1, 0xf1, 0xf1, 0xf1\n'))
    compat_at = CODE(v) + marker.index(b'\xf1\xf1\xf1\xf1')
    fault_at = CODE(v) + program(v, p4, body.replace('pcid_fault:\n', 'pcid_fault:\n    db 0xf1, 0xf1, 0xf1, 0xf1\n')).index(b'\xf1\xf1\xf1\xf1')
    if mutate:
        fault_at = -1
    mem[-1] = (FARP(v), compat_at.to_bytes(4, 'little') + (0x40).to_bytes(2, 'little'))
    return [dict(tag=variant, bodies=[code], memory=mem, judge=None, counters=[], end=('interp', 13, fault_at))]


def flush(n, variant, mutate):
    K = 60
    user = variant == 'user'
    mem, bodies, checks = [], [], []
    for v in range(n):
        m, p4, q4, p1, q1, h1 = roots(v)
        mem += m
        c = Checks(v, mutate, mutate_at=3)
        if user:
            load = lambda value: mov('rax', value) + f'    int {VEC_SVC:#x}\n'
        else:
            load = set_cr3
        both = lambda fc, fd, what: (c.value(call_v() + '    mov eax, eax\n', [VAL(v, k) for k in fc], f'V: {what}')
                                     + c.value(read(D) + '    mov eax, eax\n', [VAL(v, k) for k in fd], f'D: {what}'))
        l = U.lab('r')
        r = (f'    mov r12d, 1\n{l}:\n'
             + load(p4 | 1) + both([FAC], [FAD], "P's frame after a flushing load of P")
             + load(q4 | 2) + both([FBC], [FBD], "Q's frame after a flushing load of Q")
             + load(p4 | 1 | NOFLUSH) + both([FAC], [FAD], "P's frame after a no-flush load of P (never Q's)")
             + pte(p1, 1, FR(v, FA2C) | LEAF) + pte(p1, 2, FR(v, FA2D) | LEAF)
             + load(p4 | 1) + both([FA2C], [FA2D], "P's new frame after its PTEs changed and a flushing load")
             + load(q4 | 2 | NOFLUSH) + both([FBC], [FBD], "Q's frame after a no-flush load of Q (never P's)")
             + load(p4 | 1 | NOFLUSH) + both([FA2C], [FA2D], "P's new frame after a no-flush load of P")
             + pte(p1, 1, FR(v, FAC) | LEAF) + pte(p1, 2, FR(v, FAD) | LEAF)
             + load(q4 | 2 | NOFLUSH) + load(p4 | 1 | NOFLUSH)
             + both([FAC, FA2C], [FAD, FA2D], "P's old or new frame after PTE changes and no-flush loads")
             + load(p4 | 1) + both([FAC], [FAD], "P's new frame after a flushing load")
             + f'    inc r12d\n    cmp r12d, {K + 1}\n    jne {l}\n')
        body = cr4_or(PCIDE)
        if user:
            body += U.to_user(v, 'pcid_user') + 'pcid_user:\n' + r + '    int 0x80\n'
        else:
            body += r
        # Each check of the round's text runs K times.
        c.count *= K
        checks.append(c)
        bodies.append(program(v, p4, body, svc='    mov cr3, rax\n' if user else ''))
    # (A round's flushing loads of P follow P's no-flush ones, so all but its first are of CR3's value: `same`.)
    counters = [('k1', 'pcid.loads.held', '>=', 5 * K * n), ('k1', 'pcid.loads.flush', '>=', K * n), ('k1', 'pcid.loads.same', '>=', 2 * K * n),
                ('k1', 'pcid.loads.cold', '<=', 0), ('k1', 'pcid.distinct', '>=', 2 * n)]
    return [dict(tag=variant, bodies=bodies, memory=mem, judge=judge_of(checks), counters=counters)]


def invpcid_case(n, variant, mutate):
    K = 40
    mem, bodies, checks = [], [], []
    for v in range(n):
        m, p4, q4, p1, q1, h1 = roots(v)
        items = [desc(v, k, pcid, a) for k, (pcid, a) in enumerate([(1, D), (1, V), (1, 0), (2, 0), (1, G), (0, 0)])]
        m += [x for x, _ in items]
        dD, dV, d1, d2, dG, d0 = (at for _, at in items)
        mem += m
        c = Checks(v, mutate)
        vd = lambda fc, fd, what: (c.value(call_v() + '    mov eax, eax\n', [VAL(v, k) for k in fc], f'V: {what}')
                                   + c.value(read(D) + '    mov eax, eax\n', [VAL(v, k) for k in fd], f'D: {what}'))
        g = lambda fs, what: c.value(read(G) + '    mov eax, eax\n', [VAL(v, k) for k in fs], f'G: {what}')
        to = lambda cf, df: pte(p1, 1, FR(v, cf) | LEAF) + pte(p1, 2, FR(v, df) | LEAF)
        gto = lambda f: pte(h1, 3, FR(v, f) | 0x63 | GLOBAL)
        l = U.lab('i')
        r = (f'    mov r12d, 1\n{l}:\n'
             + set_cr3(p4 | 1) + vd([FAC], [FAD], 'after a flushing load') + g([FG1], 'after a flushing load')
             # Type 0, the current PCID: the page's new frame.
             + to(FA2C, FA2D) + invpcid(0, dD) + invpcid(0, dV) + vd([FA2C], [FA2D], 'new frame after INVPCID type 0 (P, page)')
             # Type 1, the current PCID.
             + to(FAC, FAD) + invpcid(1, d1) + vd([FAC], [FAD], 'new frame after INVPCID type 1 (P, current)')
             # Type 1, another PCID, before a no-flush load of it.
             + set_cr3(q4 | 2) + vd([FBC], [FBD], "Q's frame")
             + to(FA2C, FA2D) + invpcid(1, d1) + set_cr3(p4 | 1 | NOFLUSH)
             + vd([FA2C], [FA2D], 'new frame after INVPCID type 1 (P) under Q and a no-flush load of P')
             # Type 0 naming PCID 1 under Q, before a no-flush load of P (stage 2: P's slot is dropped).
             + set_cr3(q4 | 2 | NOFLUSH) + pte(p1, 2, FR(v, FAD) | LEAF) + invpcid(0, dD) + set_cr3(p4 | 1 | NOFLUSH)
             + c.value(read(D) + '    mov eax, eax\n', [VAL(v, FAD)], 'D: new frame after INVPCID type 0 (P) under Q and a no-flush load of P')
             # Type 3 under Q, before a no-flush load of P.
             + set_cr3(q4 | 2 | NOFLUSH) + to(FA2C, FA2D) + invpcid(3, d0) + set_cr3(p4 | 1 | NOFLUSH)
             + vd([FA2C], [FA2D], 'new frame after INVPCID type 3 under Q and a no-flush load of P')
             # Type 3: non-global entries of every PCID; G's old frame stays allowed.
             + to(FAC, FAD) + gto(FG2) + invpcid(3, d0) + vd([FAC], [FAD], 'new frame after INVPCID type 3')
             + g([FG1, FG2], 'old or new after INVPCID type 3 (global)')
             # Type 2: every entry, global ones too.
             + invpcid(2, d0) + g([FG2], 'new frame after INVPCID type 2')
             # Type 0 on a global page: global entries are not its; INVLPG's are.
             + gto(FG1) + invpcid(0, dG) + g([FG1, FG2], 'old or new after INVPCID type 0 (global page)')
             + mov('rax', G) + '    invlpg [rax]\n' + g([FG1], 'new frame after INVLPG (global page)')
             + f'    inc r12d\n    cmp r12d, {K + 1}\n    jne {l}\n')
        c.count *= K
        checks.append(c)
        bodies.append(program(v, p4, cr4_or(PCIDE | PGE) + r))
    counters = [('k1', 'pcid.invpcid', '>=', 9 * K * n)]
    return [dict(tag=variant, bodies=bodies, memory=mem, judge=judge_of(checks), counters=counters)]


def pcide(n, variant, mutate):
    K = 40
    mem, bodies, checks = [], [], []
    for v in range(n):
        m, p4, q4, p1, q1, h1 = roots(v)
        mem += m
        c = Checks(v, mutate)
        dg = lambda fd, fg, what: (c.value(read(D) + '    mov eax, eax\n', [VAL(v, k) for k in fd], f'D: {what}')
                                   + c.value(read(G) + '    mov eax, eax\n', [VAL(v, k) for k in fg], f'G: {what}'))
        to = lambda fd, fg: pte(p1, 2, FR(v, fd) | LEAF) + pte(h1, 3, FR(v, fg) | 0x63 | GLOBAL)
        qd = lambda fd, what: c.value(read(D) + '    mov eax, eax\n', [VAL(v, k) for k in fd], f'D: {what}')
        l = U.lab('e')
        r = (f'    mov r12d, 1\n{l}:\n'
             + set_cr3(p4) + cr4_or(PCIDE) + set_cr3(p4 | 1) + dg([FAD], [FG1], 'under PCID 1')
             + set_cr3(q4 | 2) + qd([FBD], 'under PCID 2')
             + set_cr3(p4 | 1 | NOFLUSH) + dg([FAD], [FG1], 'under PCID 1 after Q')
             + to(FA2D, FG2) + pte(q1, 2, FR(v, FA2D) | LEAF) + cr4_clear(PCIDE) + dg([FA2D], [FG2], 'new frames after PCIDE 1 to 0')
             + set_cr3(p4) + to(FAD, FG1) + cr4_or(PCIDE) + dg([FAD, FA2D], [FG1, FG2], 'old or new after PCIDE 0 to 1')
             # PCID 1's entries all went at PCIDE 1 to 0 and it was not current since: a no-flush load of it walks.
             + set_cr3(p4 | 1 | NOFLUSH) + dg([FAD], [FG1, FG2], 'PCID 1 after PCIDE 1 to 0 and 0 to 1: nothing of before')
             # So did PCID 2's, which was not current at the change (a waiting slot).
             + set_cr3(q4 | 2 | NOFLUSH) + qd([FA2D], 'PCID 2 after PCIDE 1 to 0 and 0 to 1: nothing of before')
             + pte(q1, 2, FR(v, FBD) | LEAF) + set_cr3(p4 | 1)
             + invpcid_all(v) + dg([FAD], [FG1], 'new frames after INVPCID type 2') + cr4_clear(PCIDE)
             + f'    inc r12d\n    cmp r12d, {K + 1}\n    jne {l}\n')
        c.count *= K
        checks.append(c)
        mem.append(desc(v, 0, 0, 0)[0])
        bodies.append(program(v, p4, cr4_or(PGE) + r))
    counters = [('k1', 'global_flushes', '>=', 3 * K * n)]
    return [dict(tag=variant, bodies=bodies, memory=mem, judge=judge_of(checks), counters=counters)]


def invpcid_all(v):
    return invpcid(2, desc(v, 0, 0, 0)[1])


def interrupt_stack(n, mutate):
    """INT 0x81 switches to IST1. #PF uses the original stack, so a denied push can report its error and CR2."""
    mem, bodies, checks = [], [], []
    for v in range(n):
        m, p4, q4, p1, q1, _ = roots(v)
        mem += m
        c = Checks(v, mutate)
        checks.append(c)
        ist, access = TSS(v) + 0x24, GDT(v) + 8 + 5
        # Pick a stack page distinct from the IDT, GDT and TSS in the resident's translation cache.
        page, slot = CROSS, p1 + 6 * 8
        a, b = FR(v, FCR), FR(v, FA2D)
        top = lambda offset: mov('rax', page + offset) + f'    mov [{ist:#x}], rax\n'
        interrupt = f'    int {VEC_SVC:#x}\n'
        # The handler returns its stack address. With edx set, switch to the other frame before IRETQ.
        svc = f'''    mov rax, rsp
    test edx, edx
    jz .ret
    mov [{slot:#x}], rdx
    invlpg [rsp]
.ret:
'''
        body = (f'    mov qword [{slot:#x}], {a | 3:#x}\n' + top(0x200) + '    invlpg [rax]\n    xor edx, edx\n'
                + interrupt
                + f'    mov byte [{IDT(v) + 16 * VEC_SVC + 4:#x}], 1\n    and byte [{access:#x}], -2\n'
                + c.value(interrupt, [page + 0x200 - 40], 'edited gate selects IST1')
                + c.value(f'    movzx eax, byte [{access:#x}]\n', [0x9b], 'CS accessed bit set again')
                + c.value(f'    mov rax, [{slot:#x}]\n', [a | 0x63], 'frame push sets A and D')
                + top(0x100) + c.value(interrupt, [page + 0x100 - 40], 'new IST1 in the same TSS'))
        # Same IDTR, different mappings. P selects IST1, Q keeps the ordinary stack.
        # Slot 3 avoids collisions with the GDT, TSS and both stacks.
        other = FR(v, FAD)
        entry = VEC_SVC * 16
        d, at = desc(v, 0, 1, R)
        mem.append(d)
        body += (pte(p1, 3, IDT(v) | LEAF) + pte(q1, 3, other | LEAF)
                 + ''.join(f'    mov rax, [{IDT(v) + entry + k:#x}]\n    mov [{other + entry + k:#x}], rax\n' for k in (0, 8))
                 + f'    mov byte [{other + entry + 4:#x}], 0\n'
                 + mov('rax', R) + f'    mov [{IDTR(v) + 2:#x}], rax\n    lidt [{IDTR(v):#x}]\n'
                 + cr4_or(PCIDE) + c.value(interrupt, [page + 0x100 - 40], 'IDT under P')
                 + set_cr3(q4 | 1 | NOFLUSH) + c.value(interrupt, [STACK(v) - 40], 'IDT under Q after NOFLUSH')
                 + pte(q1, 3, IDT(v) | LEAF) + invpcid(0, at)
                 + c.value(interrupt, [page + 0x100 - 40], 'remapped IDT after INVPCID')
                 + set_cr3(p4 | NOFLUSH))
        # B's prebuilt frame skips the XOR. A's freshly pushed one would execute it.
        off = 0x100 - 40
        body += (f'    mov qword [{b + off:#x}], resumed\n'
                 + ''.join(f'    mov qword [{b + off + 8 * k:#x}], {x:#x}\n' for k, x in enumerate((8, 2, STACK(v), 16), 1))
                 + mov('edx', b | 1)
                 + c.value(interrupt + '    xor eax, eax\nresumed:\n', [page + off], 'IRETQ after stack INVLPG')
                 + c.value(f'    mov rax, [{slot:#x}]\n', [b | 0x21], 'IRETQ sets A but not D')
                 + '    xor edx, edx\n'
                 + c.fault(interrupt, 14, 'IRETQ read does not grant a push', error=3, cr2=page + off)
                 + '    mov rax, cr0\n    btr rax, 16\n    mov cr0, rax\n'
                 + c.value(interrupt, [page + off], 'read-only stack with WP clear')
                 + c.value(f'    mov rax, [{slot:#x}]\n', [b | 0x61], 'WP override still sets D')
                 + '    mov rax, cr0\n    bts rax, 16\n    mov cr0, rax\n'
                 + c.fault(interrupt, 14, 'WP set again after successful push', error=3, cr2=page + off))
        bodies.append(program(v, p4, body, svc))
    return [dict(tag='stack', bodies=bodies, memory=mem, judge=judge_of(checks), counters=[])]


def controls(n, variant, mutate):
    if variant == 'stack':
        return interrupt_stack(n, mutate)
    K = 30
    mem, bodies, checks = [], [], []
    for v in range(n):
        m, p4, q4, p1, q1, h1 = roots(v, supervisor=True)
        mem += m
        c = Checks(v, mutate)
        write_r = mov('rdx', R + 0x100) + '    mov dword [rdx], 0x77\n'
        efer = lambda op: (f'    mov ecx, 0xc0000080\n    rdmsr\n    '
                           + (f'or eax, {NXE:#x}' if op == 'or' else f'and eax, {~NXE & 0xffff_ffff:#x}') + '\n    wrmsr\n')
        cr0 = lambda op, bits: '    mov rax, cr0\n' + mov('rcx', bits) + f'    {op} rax, rcx\n    mov cr0, rax\n'
        smep_call = mov('rdx', UC + 0x100) + '    call rdx\n'
        # (#PF error codes: 3 a supervisor write to a present page; 9 a read meeting a reserved bit; 0x11 a supervisor
        # fetch from a present page.)
        l = U.lab('c')
        r = (f'    mov r12d, 1\n{l}:\n'
             + set_cr3(p4 | 1)
             # CR0.WP under P, no load between.
             + cr0('and', ~WP & (1 << 64) - 1) + c.fault(write_r, None, 'a supervisor write to a read-only page, WP = 0')
             + cr0('or', WP) + c.fault(write_r, 14, 'the same write after WP 0 to 1 (no CR3 load)', error=3, cr2=R + 0x100)
             # ... and changed under Q, before a no-flush load of P.
             + cr0('and', ~WP & (1 << 64) - 1) + c.fault(write_r, None, 'the write with WP = 0 again')
             + set_cr3(q4 | 2) + cr0('or', WP) + set_cr3(p4 | 1 | NOFLUSH)
             + c.fault(write_r, 14, 'the write after WP 0 to 1 under Q and a no-flush load of P', error=3, cr2=R + 0x100)
             + cr0('and', ~WP & (1 << 64) - 1)
             # EFER.NXE: with it, a page with XD set is readable; without it, XD is a reserved bit.
             + efer('or') + c.fault(read(X), None, 'a read of an XD page, NXE = 1')
             + efer('and') + c.fault(read(X), 14, 'the read after NXE 1 to 0 (no CR3 load)', error=9, cr2=X + 0x100)
             + efer('or') + c.fault(read(X), None, 'the read with NXE = 1 again')
             + set_cr3(q4 | 2) + efer('and') + set_cr3(p4 | 1 | NOFLUSH)
             + c.fault(read(X), 14, 'the read after NXE 1 to 0 under Q and a no-flush load of P', error=9, cr2=X + 0x100)
             + efer('or')
             # CR4.SMEP: a CPL 0 fetch from a user page.
             + c.fault(smep_call, None, 'a CPL 0 call into a user page, SMEP = 0', pop=8)
             + cr4_or(SMEP) + c.fault(smep_call, 14, 'the call after SMEP 0 to 1 (no CR3 load)', error=0x11, cr2=UC + 0x100, pop=8)
             + cr4_clear(SMEP) + c.fault(smep_call, None, 'the call with SMEP = 0 again', pop=8)
             + set_cr3(q4 | 2) + cr4_or(SMEP) + set_cr3(p4 | 1 | NOFLUSH)
             + c.fault(smep_call, 14, 'the call after SMEP 0 to 1 under Q and a no-flush load of P', error=0x11, cr2=UC + 0x100, pop=8)
             + cr4_clear(SMEP)
             + f'    inc r12d\n    cmp r12d, {K + 1}\n    jne {l}\n')
        c.count *= K
        checks.append(c)
        bodies.append(program(v, p4, cr4_or(PCIDE) + r))
    counters = [('k1', 'global_flushes', '>=', 9 * K * n)]
    return [dict(tag=variant, bodies=bodies, memory=mem, judge=judge_of(checks), counters=counters)]


# ---- Stage 2's cases: entries kept per PCID (docs/restructure/pcid-design.md section 3.2) ------------------------------
TBM = lambda v: 0x200000 + 0x40000 * v          # pcid-recycle: vCPU v's N roots (4 pages each), then 2 frames a PCID
FS = 0x3B8000                                   # pcid-smc: the frame both its addresses reach (code `mov eax, imm; ret`)
GK = HIGH + 0x5000                              # pcid-smc `kept`: FS's global kernel alias
NG = HIGH + 0x4000                              # pcid-nonglobal-kept: a non-global kernel-half page
LG = LOW + 0x8000                               # pcid-global `low`: a global lower-half page
LOWL = LOW + (1 << 30)                          # pcid-recycle `pool`: 2 MiB guest leaves, all onto 0x200000
MARK, MARK_AT = 0x6d61726b, 0x2f0000            # their value, at 0x2f0000 (offset 0xf0000 of every one)


def roots_many(v, n, large=False):
    """(memory, [(root, PT, frames A and B)] for PCIDs 1..n): each its own PML4, PDPT, PD and PT, D onto frame A;
    PML4[0] the identity map. `large`: PDPT[1] links one PD of 2 MiB leaves onto 0x200000 (LOWL's 1 GiB)."""
    mem, out = [], []
    base = TBM(v)
    pd_large = base + 0x1000 * (4 * n)
    if large:
        mem.append((pd_large, qwords({k: 0x200000 | 0xE7 for k in range(512)})))
    for i in range(n):
        r4, r3, r2, r1 = (base + 0x1000 * (4 * i + k) for k in range(4))
        fa, fb = base + 0x1000 * (4 * n + 1 + 2 * i), base + 0x1000 * (4 * n + 2 + 2 * i)
        mem += [(r4, qwords({0: LOW_PDPT | NONLEAF, 1: r3 | NONLEAF})),
                (r3, qwords({0: r2 | NONLEAF, **({1: pd_large | NONLEAF} if large else {})})),
                (r2, qwords({0: r1 | NONLEAF})), (r1, qwords({2: fa | LEAF}))]
        for f in (fa, fb):
            mem.append((f, bytes(0x100) + f.to_bytes(4, 'little') + bytes(0xefc)))
        out.append((r4, r1, fa, fb))
    assert base + 0x1000 * (4 * n + 1 + 2 * n) <= TBM(v + 1)
    return mem, out


def recycle(n, variant, mutate):
    """K + 2 PCIDs (K = 8 slots): a hot set of three cycled, then all ten; every third load remaps its PCID's D to
    its other frame and loads without bit 63, the others with it. Each load must read its own current frame (the
    flushing load ended the old one), never another PCID's: recycled slots start empty. `pool`: a pool of 704 pages
    (sub-pools of 66) and every load also reads 70 of its PCID's 2 MiB guest leaves: slots fill and empty themselves."""
    N, R = 10, 6 if variant == 'pool' else 12
    mem, bodies, checks = [], [], []
    for v in range(n):
        m, spaces = roots_many(v, N, large=variant == 'pool')
        mem += m
        c = Checks(v, mutate)
        current = [s[2] for s in spaces]
        text, step = '', 0
        for r in range(R):
            for i in [0, 1, 2, 0, 1, 2, 0, 1, 2] + list(range(N)):
                r4, r1, fa, fb = spaces[i]
                step += 1
                if step % 3 == 0:
                    current[i] = fb if current[i] == fa else fa
                    text += pte(r1, 2, current[i] | LEAF) + set_cr3(r4 | (i + 1))
                else:
                    text += set_cr3(r4 | (i + 1) | NOFLUSH)
                text += c.value(read(D) + '    mov eax, eax\n', [current[i]], f'PCID {i + 1}: its own current frame')
                if variant == 'pool':
                    l = U.lab('p')
                    text += (f'    mov rdx, {LOWL + 0xf0000:#x}\n    mov ecx, 70\n{l}:\n    cmp dword [rdx], {MARK:#x}\n'
                             f'    je {l}_ok\n    inc r9\n{l}_ok:\n    add rdx, 0x200000\n    dec ecx\n    jnz {l}\n')
        checks.append(c)
        bodies.append(program(v, spaces[0][0], cr4_or(PCIDE) + text))
    if variant == 'pool':
        mem.append((MARK_AT, MARK.to_bytes(4, 'little')))
    counters = [('k1', 'pcid.switch.restored', '>=', 2 * R * n), ('k1', 'pcid.switch.evicted', '>=', R * n)]
    sets = {'machine.shadow_pool_pages': 704} if variant == 'pool' else {}
    if variant == 'pool':
        counters = [('k1', 'pcid.switch.capacity', '>=', 1)]   # a full sub-pool empties its own slot
    return [dict(tag=variant, bodies=bodies, memory=mem, judge=judge_of(checks), counters=counters, sets=sets)]


def root_swap(n, variant, mutate):
    """PCID 1 loaded with Q's root and bit 63 set: P's old frame or Q's (entries belong to the PCID); after a flushing
    load, Q's; back on P's root with bit 63, either; flushing, P's."""
    K = 40
    mem, bodies, checks = [], [], []
    for v in range(n):
        m, p4, q4, p1, q1, h1 = roots(v)
        mem += m
        c = Checks(v, mutate)
        d = lambda fs, what: c.value(read(D) + '    mov eax, eax\n', [VAL(v, k) for k in fs], f'D: {what}')
        l = U.lab('w')
        r = (f'    mov r12d, 1\n{l}:\n'
             + set_cr3(p4 | 1) + d([FAD], "P's root, flushed")
             + set_cr3(q4 | 1 | NOFLUSH) + d([FAD, FBD], "Q's root, PCID 1 kept: P's or Q's")
             + set_cr3(q4 | 1) + d([FBD], "Q's root, flushed")
             + set_cr3(p4 | 1 | NOFLUSH) + d([FAD, FBD], "P's root, PCID 1 kept: either")
             + f'    inc r12d\n    cmp r12d, {K + 1}\n    jne {l}\n')
        c.count *= K
        checks.append(c)
        bodies.append(program(v, p4, cr4_or(PCIDE) + r))
    counters = [('k1', 'pcid.switch.kept', '>=', 2 * K * n)]
    return [dict(tag=variant, bodies=bodies, memory=mem, judge=judge_of(checks), counters=counters)]


def global_pages(n, variant, mutate):
    """A global page read under P, its PTE changed and INVLPG under Q, then a no-flush load of P: the new frame (INVLPG
    reaches a global entry under every PCID). `high`: the kernel half's (G in the shared high table); `low`: a
    lower-half supervisor page with G in P's own table (a global translation in a slot: design 2.7's filter). `pf`:
    `low` with the PTE changed under Q and no INVLPG, but a read of the page under Q (which maps nothing there) faults:
    the #PF invalidates the global translation under every PCID (SDM Vol.3A 4.10.4.1), so P's no-flush load finds the
    new frame."""
    K = 40
    mem, bodies, checks = [], [], []
    for v in range(n):
        m, p4, q4, p1, q1, h1 = roots(v)
        if variant in ('low', 'pf'):
            m = [(a, b) if a != p1 else (a, qwords({1: FR(v, FAC) | LEAF, 2: FR(v, FAD) | LEAF, 8: FR(v, FG1) | 0x163}))
                 for a, b in m]
            table, index, addr = p1, 8, LG
        else:
            table, index, addr = h1, 3, G
        mem += m
        c = Checks(v, mutate)
        g = lambda fs, what: c.value(read(addr) + '    mov eax, eax\n', [VAL(v, k) for k in fs], what)
        leaf = lambda f: pte(table, index, FR(v, f) | 0x163)
        l = U.lab('o')
        if variant == 'pf':
            r = (f'    mov r12d, 1\n{l}:\n'
                 + set_cr3(p4 | 1) + g([FG1], 'under P')
                 + set_cr3(q4 | 2 | NOFLUSH) + leaf(FG2) + c.fault(read(addr), 14, '#PF at the page under Q', error=0)
                 + set_cr3(p4 | 1 | NOFLUSH) + g([FG2], 'new frame under P after a #PF under Q')
                 + leaf(FG1) + mov('rax', addr) + '    invlpg [rax]\n'
                 + f'    inc r12d\n    cmp r12d, {K + 1}\n    jne {l}\n')
            c.count *= K
            checks.append(c)
            bodies.append(program(v, p4, cr4_or(PCIDE | PGE) + r))
            continue
        r = (f'    mov r12d, 1\n{l}:\n'
             + set_cr3(p4 | 1) + g([FG1], 'under P')
             + set_cr3(q4 | 2 | NOFLUSH) + (g([FG1], 'under Q') if variant == 'high' else '')
             + leaf(FG2) + mov('rax', addr) + '    invlpg [rax]\n'
             + set_cr3(p4 | 1 | NOFLUSH) + g([FG2], 'new frame under P after INVLPG under Q')
             + leaf(FG1) + mov('rax', addr) + '    invlpg [rax]\n' + g([FG1], 'new frame after INVLPG under P')
             + f'    inc r12d\n    cmp r12d, {K + 1}\n    jne {l}\n')
        c.count *= K
        checks.append(c)
        bodies.append(program(v, p4, cr4_or(PCIDE | PGE) + r))
    counters = ([('k1', 'pcid.switch.drop_global', '>=', K * n)] if variant in ('low', 'pf')
                else [('k1', 'pcid.switch.restored', '>=', 0)])
    return [dict(tag=variant, bodies=bodies, memory=mem, judge=judge_of(checks), counters=counters)]


def nonglobal_kept(n, variant, mutate):
    """A non-global kernel-half page, onto frame X1 in P's tables and X2 in Q's (their own high tables): under Q, X2,
    never P's X1 (the kept half's non-global shadows go at every switch); back under P with bit 63, X1. `many`: under
    Q, 100 more non-global kernel-half pages read (>64, <= default LIST_MAX=416), verifying slots stay alive with zero
    full resets. `reset`: under Q, 70 more non-global kernel-half pages read with `debug.pcid.list_max = 64` (more than
    the cap, so the next load resets every shadow); then under P with bit 63 (the reset load) D read, and under Q with
    bit 63 D must be Q's frame: the reset gave the current slot to P's PCID, so Q's load finds no slot of its own."""
    K = 10 if variant == 'many' else 40
    extra_pages = 100 if variant == 'many' else 70 if variant == 'reset' else 0
    mem, bodies, checks = [], [], []
    for v in range(n):
        m, p4, q4, p1, q1, h1 = roots(v)
        b = TB(v)
        g3, g2, g1 = b + 0xb000, b + 0xc000, b + 0xd000      # Q's own high tables (P's: the shared ones, NG added)
        m = [(a, qwords({0: LOW_PDPT | NONLEAF, 1: q4 + 0x1000 | NONLEAF, 511: g3 | NONLEAF})) if a == q4 else
             (a, qwords({3: FR(v, FG1) | 0x163 | GLOBAL, 4: FR(v, FRO) | 0x63})) if a == h1 else (a, bb) for a, bb in m]
        many = {i: FR(v, FXD) | 0x63 for i in range(5, 5 + extra_pages)} if extra_pages else {}
        m += [(g3, qwords({0: g2 | NONLEAF})), (g2, qwords({0: g1 | NONLEAF})), (g1, qwords({4: FR(v, FXD) | 0x63, **many}))]
        mem += m
        c = Checks(v, mutate)
        x = lambda f, what: c.value(read(NG) + '    mov eax, eax\n', [VAL(v, f)], what)
        l = U.lab('n')
        if variant in ('reset', 'many'):
            d = lambda f, what: c.value(read(D) + '    mov eax, eax\n', [VAL(v, f)], what)
            r = (f'    mov r12d, 1\n{l}:\n'
                 + set_cr3(p4 | 1 | NOFLUSH) + d(FAD, "P's D after the load")
                 + (x(FRO, "P's NG") if variant == 'many' else '')
                 + set_cr3(q4 | 2 | NOFLUSH) + d(FBD, "Q's D, never P's")
                 + (x(FXD, "Q's NG") if variant == 'many' else '')
                 + mov('rsi', NG + 0x1100) + f'    mov ecx, {extra_pages}\n{l}_t:\n    mov eax, [rsi]\n    add rsi, 0x1000\n'
                 + f'    dec ecx\n    jnz {l}_t\n'
                 + f'    inc r12d\n    cmp r12d, {K + 1}\n    jne {l}\n')
        else:
            r = (f'    mov r12d, 1\n{l}:\n'
                 + set_cr3(p4 | 1 | NOFLUSH) + x(FRO, "P's frame")
                 + set_cr3(q4 | 2 | NOFLUSH) + x(FXD, "Q's frame, never P's")
                 + f'    inc r12d\n    cmp r12d, {K + 1}\n    jne {l}\n')
        c.count *= K
        checks.append(c)
        bodies.append(program(v, p4, cr4_or(PCIDE | PGE) + r))
    if variant == 'reset':
        counters = [('k1', 'pcid.switch.reset', '>=', (K - 1) * n)]
        sets = {'debug.pcid.list_max': 64}
    elif variant == 'many':
        counters = [('k1', 'pcid.switch.reset', '==', 0), ('k1', 'pcid.switch.restored', '>=', K * n)]
        sets = {}
    else:
        counters = [('k1', 'pcid.switch.restored', '>=', K * n)]
        sets = {}
    return [dict(tag=variant, bodies=bodies, memory=mem, judge=judge_of(checks), counters=counters, sets=sets)]


def smc(n, variant, mutate):
    """Invariant 4 (design 3.1): no writable shadow of a frame a block was translated from, in any slot. Frame FS holds
    `mov eax, imm; ret`; P maps D onto it (data), Q maps V onto it (code). `base`: under P a store of the round to the
    immediate (a writable shadow in P's slot); under Q (bit 63: P's slot waits) a call of V (translates FS: the
    writable shadow must go, from the slot not current); under P again (bit 63) a store of the round + 1000, which must
    reach the translation; under Q the call returns it. `peer`: vCPU 0 stores, vCPU 1 calls (its own Q): the peer's
    request reaches vCPU 0's waiting slot. `kept`: as `peer`, the stores through FS's global kernel alias (the kept half,
    every slot's), under P and under Q. `user-upper`: as `base`, the stores to an upper-half user page X onto the frame,
    both through the kept half (at CPL 0) and through P's slot (at CPL 3): the slot's writable shadow must go too."""
    R = 60
    if variant == 'user-upper':
        return smc_user_upper(n, mutate)
    two = variant in ('peer', 'kept')
    if two and n < 2:
        return []
    mem, bodies, checks = [], [], []
    code = bytearray(b'\x90' * 0x200)
    code[0x100:0x106] = b'\xb8' + (0).to_bytes(4, 'little') + b'\xc3'
    # (`base`: each vCPU its own frame; the others share FS.)
    for v in range(1 if two else n):
        mem.append((FS + 0x1000 * v, bytes(code)))
    flag, ack = U.SHARED + 0x300, U.SHARED + 0x308
    for v in range(n):
        m, p4, q4, p1, q1, h1 = roots(v)
        fs = FS if two else FS + 0x1000 * v
        m = [(a, qwords({1: fs | LEAF, 2: FR(v, FAD) | LEAF})) if a == q1 else
             (a, qwords({1: FR(v, FAC) | LEAF, 2: fs | LEAF})) if a == p1 else
             (a, qwords({3: FR(v, FG1) | 0x163 | GLOBAL, 5: FS | 0x163 | GLOBAL})) if a == h1 else (a, b) for a, b in m]
        mem += m
        c = Checks(v, mutate)
        l = U.lab('s')
        if not two:
            text = (f'    mov r12d, 1\n{l}:\n'
                    + set_cr3(p4 | 1 | NOFLUSH) + mov('rdx', D + 0x101) + '    mov [rdx], r12d\n'
                    + set_cr3(q4 | 2 | NOFLUSH) + c.value(call_v() + '    sub eax, r12d\n', [0], 'V: the round, stored under P')
                    + set_cr3(p4 | 1 | NOFLUSH) + mov('rdx', D + 0x101) + '    lea eax, [r12d + 1000]\n    mov [rdx], eax\n'
                    + set_cr3(q4 | 2 | NOFLUSH) + c.value(call_v() + '    sub eax, r12d\n', [1000], 'V: the round + 1000, stored under P after the call')
                    + f'    inc r12d\n    cmp r12d, {R + 1}\n    jne {l}\n')
            c.count *= R
        elif v == 0:
            via = D if variant == 'peer' else GK
            text = (f'    mov r12d, 1\n{l}:\n'
                    + set_cr3(p4 | 1 | NOFLUSH) + (mov('rdx', via + 0x101) + '    mov [rdx], r12d\n')
                    + set_cr3(q4 | 2 | NOFLUSH) + ((mov('rdx', via + 0x101) + '    mov [rdx], r12d\n') if variant == 'kept' else '')
                    + f'    lea eax, [r12d * 2]\n    mov [{flag:#x}], rax\n{l}_w1:\n    pause\n    cmp [{ack:#x}], rax\n    jne {l}_w1\n'
                    + set_cr3((q4 | 2 if variant == 'kept' else p4 | 1) | NOFLUSH)
                    + mov('rdx', via + 0x101) + '    lea eax, [r12d + 1000]\n    mov [rdx], eax\n'
                    + f'    lea eax, [r12d * 2 + 1]\n    mov [{flag:#x}], rax\n{l}_w2:\n    pause\n    cmp [{ack:#x}], rax\n    jne {l}_w2\n'
                    + f'    inc r12d\n    cmp r12d, {R + 1}\n    jne {l}\n')
        else:
            text = (f'    mov r12d, 1\n' + set_cr3(q4 | 2) + f'{l}:\n'
                    + f'    lea ebx, [r12d * 2]\n{l}_w1:\n    pause\n    cmp [{flag:#x}], rbx\n    jne {l}_w1\n    xor eax, eax\n    cpuid\n'
                    + c.value(call_v() + '    sub eax, r12d\n', [0], 'V: the round, stored by vCPU 0')
                    + f'    lea eax, [r12d * 2]\n    mov [{ack:#x}], rax\n'
                    + f'    lea ebx, [r12d * 2 + 1]\n{l}_w2:\n    pause\n    cmp [{flag:#x}], rbx\n    jne {l}_w2\n    xor eax, eax\n    cpuid\n'
                    + c.value(call_v() + '    sub eax, r12d\n', [1000], 'V: the round + 1000, stored by vCPU 0 after the call')
                    + f'    lea eax, [r12d * 2 + 1]\n    mov [{ack:#x}], rax\n'
                    + f'    inc r12d\n    cmp r12d, {R + 1}\n    jne {l}\n')
            c.count *= R
        checks.append(c)
        pre = cr4_or(PCIDE | PGE) + (set_cr3(p4 | 1) if v == 0 or not two else '')
        bodies.append(program(v, p4, pre + text))
    counters = [('k1', 'pcid.switch.drop_writer', '>=', R // 2)] if variant != 'kept' else []
    return [dict(tag=variant, bodies=bodies, memory=mem, judge=judge_of(checks), counters=counters,
                 cpus=2 if two else None)]


def smp_case(n, variant, mutate):
    """Two vCPUs on one address space: both load vCPU 0's root P with PCID 1 (and each its own Q, PCID 2, mapping V
    onto the frame as code). The writer (vCPU 0, `shared`; vCPU 1, `swap`) stores the round through D under P and
    switches to Q with bit 63 (its P slot waits, holding a writable shadow of the frame); the other vCPU reads D under P
    (bit 63: its own P slot), then calls V under its Q (translating the frame: the writer's waiting slot must lose its
    writable shadow, through the peer's request); the writer stores the round + 1000 under P (bit 63), which must reach
    the translation."""
    if n < 2:
        return []
    R = 60
    flag, ack = U.SHARED + 0x300, U.SHARED + 0x308
    writer = 0 if variant == 'shared' else 1
    mem, bodies, checks = [], [], []
    code = bytearray(b'\x90' * 0x200)
    code[0x100:0x106] = b'\xb8' + (0).to_bytes(4, 'little') + b'\xc3'
    mem.append((FS, bytes(code)))
    shared_p4 = None
    for v in range(n):
        m, p4, q4, p1, q1, h1 = roots(v)
        m = [(a, qwords({1: FS | LEAF, 2: FR(v, FAD) | LEAF})) if a == q1 else
             (a, qwords({1: FR(v, FAC) | LEAF, 2: FS | LEAF})) if a == p1 else (a, b) for a, b in m]
        mem += m
        if v == 0:
            shared_p4 = p4
        c = Checks(v, mutate)
        l = U.lab('m')
        if v == writer:
            text = (f'    mov r12d, 1\n{l}:\n'
                    + set_cr3(shared_p4 | 1 | NOFLUSH) + mov('rdx', D + 0x101) + '    mov [rdx], r12d\n'
                    + set_cr3(q4 | 2 | NOFLUSH)
                    + f'    lea eax, [r12d * 2]\n    mov [{flag:#x}], rax\n{l}_w1:\n    pause\n    cmp [{ack:#x}], rax\n    jne {l}_w1\n'
                    + set_cr3(shared_p4 | 1 | NOFLUSH) + mov('rdx', D + 0x101) + '    lea eax, [r12d + 1000]\n    mov [rdx], eax\n'
                    + set_cr3(q4 | 2 | NOFLUSH)
                    + f'    lea eax, [r12d * 2 + 1]\n    mov [{flag:#x}], rax\n{l}_w2:\n    pause\n    cmp [{ack:#x}], rax\n    jne {l}_w2\n'
                    + f'    inc r12d\n    cmp r12d, {R + 1}\n    jne {l}\n')
        else:
            imm = mov('rdx', D + 0x101) + '    mov eax, [rdx]\n    sub eax, r12d\n'
            text = (f'    mov r12d, 1\n{l}:\n'
                    + f'    lea ebx, [r12d * 2]\n{l}_w1:\n    pause\n    cmp [{flag:#x}], rbx\n    jne {l}_w1\n    xor eax, eax\n    cpuid\n'
                    + set_cr3(shared_p4 | 1 | NOFLUSH) + c.value(imm, [0], 'D under P: the round')
                    + set_cr3(q4 | 2 | NOFLUSH) + c.value(call_v() + '    sub eax, r12d\n', [0], 'V under Q: the round, stored by the other vCPU')
                    + f'    lea eax, [r12d * 2]\n    mov [{ack:#x}], rax\n'
                    + f'    lea ebx, [r12d * 2 + 1]\n{l}_w2:\n    pause\n    cmp [{flag:#x}], rbx\n    jne {l}_w2\n    xor eax, eax\n    cpuid\n'
                    + c.value(call_v() + '    sub eax, r12d\n', [1000], 'V under Q: the round + 1000, stored after the call')
                    + f'    lea eax, [r12d * 2 + 1]\n    mov [{ack:#x}], rax\n'
                    + f'    inc r12d\n    cmp r12d, {R + 1}\n    jne {l}\n')
            c.count *= R
        checks.append(c)
        pre = cr4_or(PCIDE | PGE) + set_cr3(q4 | 2)
        bodies.append(program(v, p4, pre + text))
    counters = [('k1', 'pcid.switch.drop_writer', '>=', R // 2), ('k1', 'pcid.switch.restored', '>=', R)]
    return [dict(tag=variant, bodies=bodies, memory=mem, judge=judge_of(checks), counters=counters)]


D32 = 0x4000_2000                               # pcid-compat: a page below 4 GiB, each root's own
CR3TAB = lambda v: AREA(v) + 0x9300             # pcid-compat: the CR3 values its 32-bit code loads (INT 0x81, EBX)
CHK, BAD, FIRSTB = (lambda v: AREA(v) + 0x9400), (lambda v: AREA(v) + 0x9408), (lambda v: AREA(v) + 0x9410)


def compat(n, variant, mutate):
    """pcid-flush's rounds from 32-bit user code (CPL 3, a compatibility-mode segment: the compat root, which shares the
    user space's shadows below 4 GiB through its level-1 copies, saved and restored with each slot): D32 below 4 GiB maps
    a frame of P's or of Q's; the loads go through INT 0x81 (EBX indexes the CR3 values). After a load without bit 63 the
    new frame; with it P's old or new, never Q's."""
    R = 20
    mem, bodies, checks = [], [], []
    for v in range(n):
        m, p4, q4, p1, q1, h1 = roots(v)
        b = TBM(v)
        pc3, pc2, pc1, qc3, qc2, qc1 = (b + 0x1000 * k for k in range(6))
        ident_pd = U.TABLES + 0x2000
        m = [(a, qwords({0: pc3 | NONLEAF, 1: p4 + 0x1000 | NONLEAF, 511: h1 - 0x2000 | NONLEAF})) if a == p4 else
             (a, qwords({0: qc3 | NONLEAF, 1: q4 + 0x1000 | NONLEAF, 511: h1 - 0x2000 | NONLEAF})) if a == q4 else (a, bb)
             for a, bb in m]
        m += [(pc3, qwords({0: ident_pd | NONLEAF, 1: pc2 | NONLEAF})), (pc2, qwords({0: pc1 | NONLEAF})),
              (pc1, qwords({2: FR(v, FAD) | LEAF})),
              (qc3, qwords({0: ident_pd | NONLEAF, 1: qc2 | NONLEAF})), (qc2, qwords({0: qc1 | NONLEAF})),
              (qc1, qwords({2: FR(v, FBD) | LEAF}))]
        loads = [p4 | 1, q4 | 2, p4 | 1 | NOFLUSH, q4 | 2 | NOFLUSH]
        m.append((CR3TAB(v), b''.join((x & (1 << 64) - 1).to_bytes(8, 'little') for x in loads)))
        m.append((CHK(v), bytes(24)))
        mem += m
        tags, count, text = {}, 0, ''

        def check(wants, what):
            nonlocal count
            count += 1
            tags[count] = what
            l = U.lab('c')
            s = f'    mov eax, [{D32 + 0x100:#x}]\n    inc dword [{CHK(v):#x}]\n'
            s += ''.join(f'    cmp eax, {VAL(v, k):#x}\n    je {l}_ok\n' for k in ([x ^ 0 for x in wants] if not (mutate and count == 3) else []))
            return s + (f'    inc dword [{BAD(v):#x}]\n    cmp dword [{FIRSTB(v):#x}], 0\n    jne {l}_ok\n'
                        f'    mov dword [{FIRSTB(v):#x}], {count}\n{l}_ok:\n')
        load = lambda k: f'    mov ebx, {k}\n    int {VEC_SVC:#x}\n'
        leaf = lambda f: f'    mov dword [{pc1 + 16:#x}], {FR(v, f) | LEAF:#x}\n'
        for r in range(R):
            text += (load(0) + check([FAD], "P's frame, flushed") + load(1) + check([FBD], "Q's frame, flushed")
                     + load(2) + check([FAD], "P's frame, no flush (never Q's)")
                     + leaf(FA2D) + load(0) + check([FA2D], "P's new frame, flushed")
                     + load(3) + check([FBD], "Q's frame, no flush (never P's)")
                     + load(2) + check([FA2D], "P's new frame, no flush")
                     + leaf(FAD) + load(3) + load(2) + check([FAD, FA2D], "P's old or new frame, no flush")
                     + load(0) + check([FAD], "P's frame, flushed"))
        svc = (f'    mov ebx, ebx\n    cmp rbx, 99\n    je svc_end{v}\n    mov rax, [{CR3TAB(v):#x} + rbx * 8]\n    mov cr3, rax\n    iretq\n'
               f'svc_end{v}:\n    mov r8d, [{CHK(v):#x}]\n    mov r9d, [{BAD(v):#x}]\n    mov r14d, [{FIRSTB(v):#x}]\n'
               '    xor r15d, r15d\n    add rsp, 40\n    jmp pcid_end\n')
        # (Compatibility mode uses DS and ES: the DPL 3 data segment, FS and GS null.)
        segs = '    mov eax, 0x1b\n    mov ds, eax\n    mov es, eax\n    xor eax, eax\n    mov fs, eax\n    mov gs, eax\n'
        body = (cr4_or(PCIDE) + segs + U.to_user(v, 'pcid_c32', cs=0x2b) + '    bits 32\npcid_c32:\n' + text
                + load(99) + '    bits 64\n')
        bodies.append(program(v, p4, body, svc=svc))
        c = Checks(v, mutate)
        c.count, c.tags = count, tags
        checks.append(c)
    counters = [('k1', 'pcid.switch.restored', '>=', 2 * R * n)]
    return [dict(tag=variant, bodies=bodies, memory=mem, judge=judge_of(checks), counters=counters)]


CL = LOW + 0x9000                               # pcid-kill: a user code page that calls V directly (a linked transfer)
CF = lambda v: 0x3BC000 + 0x1000 * v            # pcid-kill: CL's frame (outside FR: frames() writes those last)
ZF = lambda v: 0x3BE000 + 0x1000 * v            # pcid-kill `arena`: Z's frame, 100 blocks `mov eax, k; ret` 8 bytes apart
Z, VX = LOW + 0x3000, LOW + 0x4000              # pcid-kill `arena`: Z under Q; P's writable alias of V's frame


def kill(n, variant, mutate):
    """Stage 3 (the code TLB per slot): user code (CPL 3, 64-bit) calls V, whose block is guarded, through a computed
    call and through C, a block on another page that calls V directly (a guarded link: V's stub compares the code TLB's
    entry with the page's frame and code generation). `base`: under P, the calls; under Q (bit 63: P's slot waits with its
    code TLB saved), a store into V's frame through Q's D (a kill: the frame's generation moves); under P again (bit 63:
    its code TLB restored, the entry of the old generation), both calls must return the round just stored. `global`: V's
    block placed through a non-global leaf (a user block is guarded only then), under P its leaf made global (CR4.PGE)
    and INVLPG V, so the code TLB is filled through a global translation; under Q, P's PTE for V moves to another frame
    (not global) and INVLPG V (it ends a global translation under every PCID: P's slot, its saved code TLB with it,
    goes); under P with bit 63 both calls return the new frame's value. `global-capacity`: `global` with a pool of 704
    pages and, after the global fill under P, reads of 80 2 MiB regions (one guest PT behind 80 PD entries) that fill P's
    sub-pool: its capacity empty clears its tables' global filter while the code TLB keeps V's entry, which the filter
    saved with the slot must still cover.
    `arena`: a frame arena of 64 items (debug.translation.l1_arena_cap); under Q, 100 computed calls into Z (a page of 100 blocks)
    rebuild it, which drops the chain items of P's saved entries; under P again (bit 63) a store into V's frame through
    P's alias of it (a kill under P, drained by the frame's chain), then both calls must return the round just stored:
    a saved code TLB restored after a rebuild would keep V's entry past that kill."""
    R = 40
    mem, bodies, checks = [], [], []
    for v in range(n):
        m, p4, q4, p1, q1, h1 = roots(v)
        fv = FR(v, FAC)
        g = variant in ('global', 'global-capacity')
        cap = variant == 'global-capacity'
        m = [(a, qwords({1: fv | LEAF, 2: FR(v, FAD) | LEAF, 4: fv | LEAF, 9: CF(v) | LEAF})) if a == p1 else
             (a, qwords({1: FR(v, FBC) | LEAF, 2: fv | LEAF, 3: ZF(v) | LEAF})) if a == q1 else (a, b) for a, b in m]
        mem += m
        if cap:     # P's PD entries 1-80 onto one PT (PZ) of one data page
            pz, p2 = TB(v) + 0xE000, p1 - 0x1000
            mem[:] = [(a, qwords({0: p1 | NONLEAF, **{i: pz | NONLEAF for i in range(1, 81)}})) if a == p2 else (a, b)
                      for a, b in mem]
            mem.append((pz, qwords({0: FR(v, FAD) | LEAF})))
        z_code = bytearray(b'\x90' * 0x1000)
        for k in range(100):
            z_code[8 * k:8 * k + 6] = b'\xb8' + k.to_bytes(4, 'little') + b'\xc3'
        mem.append((ZF(v), bytes(z_code)))
        c_code = bytearray(b'\x90' * 0x200)
        rel = (V + 0x100) - (CL + 0x100 + 5)
        c_code[0x100:0x106] = b'\xe8' + (rel & 0xffffffff).to_bytes(4, 'little') + b'\xc3'
        mem.append((CF(v), bytes(c_code)))
        c = Checks(v, mutate)
        load = lambda value: mov('rax', value) + '    xor ebx, ebx\n' + f'    int {VEC_SVC:#x}\n'
        inv = mov('rax', V) + '    mov ebx, 1\n' + f'    int {VEC_SVC:#x}\n'
        # The linked call first: a computed call fills the code TLB entry afresh (the dispatcher walks), which would
        # hide a stale restored entry from the linked one after it.
        calls = lambda want, what: (c.value(call_v(CL) + want, [0], f'V through C, linked: {what}')
                                    + c.value(call_v() + want, [0], f'V, computed: {what}'))
        l = U.lab('k')
        if g:
            # r13d: the value of V's frame now. `pick(pte, x)`: eax `pte(k)` for the frame now (k), ecx the other
            # frame's value (labels `x`).
            def pick(pte, x):
                return (f'    cmp r13d, {VAL(v, FAC):#x}\n    jne {l}_{x}\n    mov eax, {pte(FAC):#x}\n'
                        f'    mov ecx, {VAL(v, FA2C):#x}\n    jmp {l}_{x}e\n{l}_{x}:\n    mov eax, {pte(FA2C):#x}\n'
                        f'    mov ecx, {VAL(v, FAC):#x}\n{l}_{x}e:\n')
            here = lambda k: FR(v, k) | LEAF | GLOBAL
            other = lambda k: FR(v, FA2C if k == FAC else FAC) | LEAF
            # (V's block on its first frame placed through the non-global leaf first, so both frames' are guarded.)
            text = load(p4 | 1 | NOFLUSH) + call_v(CL) + call_v()
            text += f'    mov r12d, 1\n    mov r13d, {VAL(v, FAC):#x}\n{l}:\n'
            text += (load(p4 | 1 | NOFLUSH)
                     + pick(here, 'g') + f'    mov [{p1 + 8:#x}], rax\n' + inv
                     + calls('    sub eax, r13d\n', 'the frame mapped, its leaf global')
                     + (f'    mov esi, 1\n{l}_r:\n    mov rdx, rsi\n    shl rdx, 21\n' + mov('rcx', LOW + 0x100)
                        + f'    add rdx, rcx\n    mov eax, [rdx]\n    inc esi\n    cmp esi, 81\n    jne {l}_r\n' if cap else '')
                     + load(q4 | 2 | NOFLUSH)
                     + pick(other, 'o') + f'    mov [{p1 + 8:#x}], rax\n    mov r13d, ecx\n' + inv
                     + load(p4 | 1 | NOFLUSH) + calls('    sub eax, r13d\n', 'the new frame after INVLPG under Q')
                     + f'    inc r12d\n    cmp r12d, {R + 1}\n    jne {l}\n')
        elif variant == 'arena':
            text = (f'    mov r12d, 1\n{l}:\n'
                    + load(p4 | 1 | NOFLUSH) + call_v(CL) + call_v()
                    + load(q4 | 2 | NOFLUSH)
                    + f'    xor esi, esi\n{l}_z:\n' + mov('rdx', Z) + '    lea rdx, [rdx + rsi * 8]\n    call rdx\n'
                    + f'    inc esi\n    cmp esi, 100\n    jne {l}_z\n'
                    + load(p4 | 1 | NOFLUSH) + mov('rdx', VX + 0x101) + '    mov [rdx], r12d\n'
                    + calls('    sub eax, r12d\n', 'the round, stored under P after a rebuild under Q')
                    + f'    inc r12d\n    cmp r12d, {R + 1}\n    jne {l}\n')
        else:
            text = (f'    mov r12d, 1\n{l}:\n'
                    + load(p4 | 1 | NOFLUSH) + call_v() + call_v(CL)
                    + load(q4 | 2 | NOFLUSH) + mov('rdx', D + 0x101) + '    mov [rdx], r12d\n'
                    + load(p4 | 1 | NOFLUSH) + calls('    sub eax, r12d\n', 'the round, stored under Q')
                    + f'    inc r12d\n    cmp r12d, {R + 1}\n    jne {l}\n')
        c.count *= R
        checks.append(c)
        svc = f'    test rbx, rbx\n    jnz svc_inv{v}\n    mov cr3, rax\n    iretq\nsvc_inv{v}:\n    invlpg [rax]\n'
        body = (cr4_or(PCIDE | (PGE if g else 0)) + set_cr3(p4 | 1) + U.to_user(v, 'pcid_user') + 'pcid_user:\n'
                + text + '    int 0x80\n')
        bodies.append(program(v, p4, body, svc=svc))
    counters = {'base': [('k1', 'pcid.code.restores', '>=', R * n // 2), ('k1', 'pcid.code.entries', '>=', R * n // 2),
                         ('k1', 'pcid.code.killed', '>=', R * n // 2)],
                'global': [('k1', 'pcid.switch.drop_global', '>=', R * n)],
                'global-capacity': [('k1', 'pcid.switch.drop_global', '>=', R * n), ('k1', 'pcid.switch.capacity', '>=', R * n)],
                'arena': [('k1', 'pcid.code.stale', '>=', R * n // 2)]}[variant]
    sets = {'debug.translation.l1_arena_cap': 64} if variant == 'arena' else {'machine.shadow_pool_pages': 704} if variant == 'global-capacity' else {}
    return [dict(tag=variant, bodies=bodies, memory=mem, judge=judge_of(checks), counters=counters, sets=sets)]


def capacity(n, variant, mutate):
    """`cross`: a 704-page pool (eight sub-pools of 66 pages, 52 for tables); for k = 30 to 60, a flushing load of P,
    reads of k 2 MiB regions (P's PD entries 1-80 onto one PT, PZ), then an 8-byte read across the boundary of two
    regions not yet shadowed. One k leaves the sub-pool room for the first page's table alone: the second's install
    empties the slot (the capacity rule), the first page's new shadow with it, and the retry faults where the access
    did. That is progress (no `no_progress` stop), and the read returns the two pages' bytes."""
    K0, K1 = 30, 60
    mem, bodies, checks = [], [], []
    for v in range(n):
        m, p4, q4, p1, q1, h1 = roots(v)
        pz, p2 = TB(v) + 0xE000, p1 - 0x1000
        m = [(a, qwords({0: p1 | NONLEAF, **{i: pz | NONLEAF for i in range(1, 81)}})) if a == p2 else (a, b) for a, b in m]
        mem += m + [(pz, qwords({0: FR(v, FAD) | LEAF, 511: FR(v, FAD) | LEAF}))]
        c = Checks(v, mutate)
        l = U.lab('c')
        want = 0x90909090 << 32      # FAD's last dword (0) and its first (the frame's NOPs)
        cross = ('    lea rdx, [r13 + 2]\n    shl rdx, 21\n' + mov('rax', LOW - 4) + '    add rdx, rax\n    mov rax, [rdx]\n')
        r = (f'    mov r13d, {K0}\n{l}:\n' + set_cr3(p4 | 1)
             + f'    mov ecx, 1\n{l}_t:\n    mov rdx, rcx\n    shl rdx, 21\n' + mov('rax', LOW + 0x100)
             + f'    add rdx, rax\n    mov eax, [rdx]\n    inc ecx\n    cmp ecx, r13d\n    jbe {l}_t\n'
             + c.value(cross, [want], 'the read across two new regions')
             + f'    inc r13d\n    cmp r13d, {K1 + 1}\n    jne {l}\n')
        c.count *= K1 - K0 + 1
        checks.append(c)
        bodies.append(program(v, p4, cr4_or(PCIDE) + r))
    counters = [('k1', 'pcid.switch.capacity', '>=', n)]
    return [dict(tag=variant, bodies=bodies, memory=mem, judge=judge_of(checks), counters=counters,
                 sets={'machine.shadow_pool_pages': 704})]

XU = HIGH + 0x6000                              # pcid-smc `user-upper`: an upper-half user page onto the frame


def smc_user_upper(n, mutate):
    R = 40
    mem, bodies, checks = [], [], []
    code = bytearray(b'\x90' * 0x200)
    code[0x100:0x106] = b'\xb8' + (0).to_bytes(4, 'little') + b'\xc3'
    for v in range(n):
        fs = FS + 0x1000 * v
        mem.append((fs, bytes(code)))
        m, p4, q4, p1, q1, h1 = roots(v)
        m = [(a, qwords({1: fs | LEAF, 2: FR(v, FAD) | LEAF})) if a == q1 else
             (a, qwords({3: FR(v, FG1) | 0x163 | GLOBAL, 6: fs | LEAF})) if a == h1 else (a, b) for a, b in m]
        mem += m
        c = Checks(v, mutate)
        load = lambda value: mov('rax', value) + '    xor ebx, ebx\n' + f'    int {VEC_SVC:#x}\n'
        cpl0_store = mov('rdx', XU + 0x101) + '    mov eax, r12d\n    mov ebx, 1\n' + f'    int {VEC_SVC:#x}\n'
        cpl3_store = lambda expr: mov('rdx', XU + 0x101) + f'    lea eax, [{expr}]\n    mov [rdx], eax\n'
        l = U.lab('u')
        text = (f'    mov r12d, 1\n{l}:\n'
                + load(p4 | 1 | NOFLUSH) + cpl0_store + cpl3_store('r12d')
                + load(q4 | 2 | NOFLUSH) + c.value(call_v() + '    sub eax, r12d\n', [0], 'V: the round, stored under P')
                + load(p4 | 1 | NOFLUSH) + cpl3_store('r12d + 1000')
                + load(q4 | 2 | NOFLUSH) + c.value(call_v() + '    sub eax, r12d\n', [1000], 'V: the round + 1000, stored at CPL 3 under P')
                + f'    inc r12d\n    cmp r12d, {R + 1}\n    jne {l}\n')
        c.count *= R
        checks.append(c)
        svc = f'    test rbx, rbx\n    jnz svc_store{v}\n    mov cr3, rax\n    iretq\nsvc_store{v}:\n    mov [rdx], eax\n'
        body = cr4_or(PCIDE | PGE) + set_cr3(p4 | 1) + U.to_user(v, 'pcid_user') + 'pcid_user:\n' + text + '    int 0x80\n'
        bodies.append(program(v, p4, body, svc=svc))
    return [dict(tag='user-upper', bodies=bodies, memory=mem, judge=judge_of(checks), counters=[])]


def roots_page_record(v, n):
    """(memory, [(r4, r1)], h1, cf, cf_alt, al1, al2) inside TBM(v) for PCID `page_record` retention & invalidation."""
    base = TBM(v)
    pg = lambda k: base + 0x1000 * k
    h3, h2, h1 = pg(4 * n), pg(4 * n + 1), pg(4 * n + 2)
    cf = [pg(4 * n + 3 + k) for k in range(12)]
    ef = [pg(4 * n + 15), pg(4 * n + 16)]
    cf_alt = pg(4 * n + 17)
    assert 4 * n + 18 <= 64
    al1 = P.l1_alias(G + 0x40, HIGH + 0xb000)
    al2 = P.l1_alias(G + 0x40, HIGH + 0x13000)
    mem = [
        (h3, qwords({0: h2 | NONLEAF})),
        (h2, qwords({0: h1 | NONLEAF})),
        (h1, qwords({3: cf[10] | 0x63 | GLOBAL, 11: ef[0] | 0x63, 19: ef[1] | 0x63})),
    ]
    for k, f in enumerate([*cf, cf_alt]):
        img = bytearray(0x200)
        stub = b'\xb8' + VAL(v, k).to_bytes(4, 'little') + b'\xc3'
        for off in range(0, 0x200, 0x40):
            img[off:off + len(stub)] = stub
        mem.append((f, bytes(img)))
    for f, al in ((ef[0], al1), (ef[1], al2)):
        img = bytearray(0x200)
        off = al & 0xfff
        assert off + 6 <= len(img)
        img[off:off + 6] = b'\xb8\x01\x00\x00\x00\xc3'
        mem.append((f, bytes(img)))
    roots_out = []
    for i in range(n):
        r4, r3, r2, r1 = (pg(4 * i + k) for k in range(4))
        mem += [
            (r4, qwords({0: LOW_PDPT | NONLEAF, 1: r3 | NONLEAF, 511: h3 | NONLEAF})),
            (r3, qwords({0: r2 | NONLEAF})),
            (r2, qwords({0: r1 | NONLEAF})),
            (r1, qwords({1: cf[i] | LEAF})),
        ]
        roots_out.append((r4, r1))
    return mem, roots_out, h1, cf, cf_alt, al1, al2


def page_record_case(n, variant, mutate):
    """Per-slot `page_record` retention across NOFLUSH switches and strict invalidation on INVLPG, INVPCID, PCID
    reuse/eviction, and #PF."""
    N, R = 10, 12
    mem, bodies, checks = [], [], []
    for v in range(n):
        m, sp, h1, cf, cf_alt, al1, al2 = roots_page_record(v, N)
        items = [desc(v, k, pcid, a) for k, (pcid, a) in enumerate([(1, 0), (1, G)])]
        m += [x for x, _ in items]
        d1_all, d1_g = (at for _, at in items)
        mem += m
        c = Checks(v, mutate)
        call_at = lambda addr: mov('rdx', addr) + '    call rdx\n'
        r4_0, r1_0 = sp[0]
        r4_1, _ = sp[1]
        l = U.lab('pr')
        text = (
            set_cr3(r4_0 | 1)
            + call_at(V + 0x00)
            + f'    mov r12d, {R}\n{l}:\n'
            + set_cr3(r4_1 | 2 | NOFLUSH)
            + c.value(call_at(V + 0x00) + '    mov eax, eax\n', [VAL(v, 1)], 'PCID 2 isolated on NOFLUSH')
            + set_cr3(r4_0 | 1 | NOFLUSH)
            + c.value(call_at(V + 0x00) + '    mov eax, eax\n', [VAL(v, 0)], 'PCID 1 page_record retained on NOFLUSH')
            + f'    dec r12d\n    jnz {l}\n'
        )
        # INVLPG on retained PCID page_record.
        text += (
            c.value(call_at(V + 0x40) + '    mov eax, eax\n', [VAL(v, 0)], 'warm V+0x40 in PCID 1')
            + set_cr3(r4_1 | 2 | NOFLUSH)
            + set_cr3(r4_0 | 1 | NOFLUSH)
            + pte(r1_0, 1, cf_alt | LEAF)
            + mov('rax', V) + '    invlpg [rax]\n'
            + c.value(call_at(V + 0x40) + '    mov eax, eax\n', [VAL(v, 12)], 'INVLPG clears retained PCID 1 page_record')
            + pte(r1_0, 1, cf[0] | LEAF)
            + mov('rax', V) + '    invlpg [rax]\n'
        )
        # INVPCID type 1 (non-current PCID), type 0 (global G), type 3 (retain global, drop PCID 1), and type 2 (drop global).
        text += (
            c.value(call_at(V + 0x80) + '    mov eax, eax\n', [VAL(v, 0)], 'warm V+0x80 in PCID 1')
            + c.value(call_at(G + 0x40) + '    mov eax, eax\n', [VAL(v, 10)], 'warm global G+0x40')
            + call_at(al1) + call_at(al2)
            + set_cr3(r4_1 | 2 | NOFLUSH)
            + pte(r1_0, 1, cf_alt | LEAF)
            + invpcid(1, d1_all)
            + pte(h1, 3, cf[11] | 0x63 | GLOBAL)
            + invpcid(0, d1_g)
            + c.value(call_at(G + 0x40) + '    mov eax, eax\n', [VAL(v, 11)], 'INVPCID type 0 clears global page_record')
            + pte(h1, 3, cf[10] | 0x63 | GLOBAL) + mov('rax', G) + '    invlpg [rax]\n'
            + c.value(call_at(G + 0x40) + '    mov eax, eax\n', [VAL(v, 10)], 're-warm global G+0x40 before type 3')
            + pte(h1, 3, cf[11] | 0x63 | GLOBAL)
            + invpcid(3, d1_all)
            + c.value(call_at(G + 0x40) + '    mov eax, eax\n', [VAL(v, 10)], 'INVPCID type 3 keeps global page_record')
            + invpcid(2, d1_all)
            + c.value(call_at(G + 0x40) + '    mov eax, eax\n', [VAL(v, 11)], 'INVPCID type 2 clears global page_record')
            + set_cr3(r4_0 | 1 | NOFLUSH)
            + c.value(call_at(V + 0x80) + '    mov eax, eax\n', [VAL(v, 12)], 'INVPCID type 1 drops waiting PCID 1 page_record')
            + pte(h1, 3, cf[10] | 0x63 | GLOBAL) + mov('rax', G) + '    invlpg [rax]\n'
            + pte(r1_0, 1, cf[0] | LEAF) + mov('rax', V) + '    invlpg [rax]\n'
        )
        # PCID reuse / eviction across 10 PCIDs > K=8 slots.
        text += c.value(call_at(V + 0xc0) + '    mov eax, eax\n', [VAL(v, 0)], 'warm V+0xc0 in PCID 1 before eviction')
        for idx in range(1, N):
            r4_i, _ = sp[idx]
            text += (
                set_cr3(r4_i | (idx + 1) | NOFLUSH)
                + c.value(call_at(V + 0xc0) + '    mov eax, eax\n', [VAL(v, idx)], f'PCID {idx + 1} reuse starts clean')
            )
        # #PF invalidation on retained PCID page_record.
        text += (
            set_cr3(r4_0 | 1 | NOFLUSH)
            + c.value(call_at(V + 0x100) + '    mov eax, eax\n', [VAL(v, 0)], 'warm V+0x100 in PCID 1 before #PF')
            + set_cr3(r4_1 | 2 | NOFLUSH)
            + set_cr3(r4_0 | 1 | NOFLUSH)
            + pte(r1_0, 1, cf_alt | (LEAF & ~1))
            + c.fault(read(V - 0x100), 14, '#PF on retained V clears page_record', error=0, cr2=V)
            + pte(r1_0, 1, cf_alt | LEAF)
            + c.value(call_at(V + 0x100) + '    mov eax, eax\n', [VAL(v, 12)], 'after #PF without INVLPG runs new frame')
        )
        c.count += 2 * (R - 1)
        checks.append(c)
        bodies.append(program(v, r4_0, cr4_or(PCIDE | PGE) + text))
    counters = [
        ('k1', 'page.hits', '>=', R * n),
        ('k1', 'fast_miss.taken', '>=', R * n),
        ('k1', 'pcid.switch.evicted', '>=', 2 * n),
    ]
    return [dict(tag=variant, bodies=bodies, memory=mem, judge=judge_of(checks), counters=counters)]


def nonpcid_hv_flush(n, mutate):
    """Non-PCID (`CR4.PCIDE == 0`) Hyper-V `HvCallFlushVirtualAddressList`/`Space` with `debug.pcid.check = true`:
    1) `all_spaces` range flushes and global `HvCallFlushVirtualAddressSpace` (`ALL_PROCESSORS | ALL_SPACES`,
       `global = true`) while another root is cached in an inactive slot do NOT drop inactive slots
       (`drop_invpcid == 0`, `drop_global == 0`, `reset == 0`, `restored >= 2 * ROUNDS * n`).
    2) `all_spaces` and single-`target_pa` range/space flushes (including global space flushes) after modifying
       data, code, or lower-half global PTEs in an inactive slot never reuse stale entries on returning `MOV CR3`.
    3) Global upper-half remap while inactive + global `HvCallFlushVirtualAddressList`/`Space` exposes the new frame."""
    ROUNDS = 8
    HC_PAGE = 0x3D1000
    HV_READY = U.SHARED + 0x310
    HV_IN = lambda v: AREA(v) + 0x9300
    UNREL = HIGH + 0x20_0000  # unmapped VA in a separate 2 MiB region from V, D, and G
    LG_BUCKET_UNREL = LOW + (64 << 21) + 0x1000  # same 2 MiB hash bucket ((va >> 21) & 63) as LG
    HV_ALL_PROCS, HV_ALL_SPACES, HV_NON_GLOBAL = 1 << 0, 1 << 1, 1 << 2
    mem, bodies, checks = [(HC_PAGE, bytes(0x1000))], [], []

    def wrmsr(msr, val):
        return (f'    mov ecx, {msr:#x}\n'
                f'    mov eax, {val & 0xffff_ffff:#x}\n'
                f'    mov edx, {(val >> 32) & 0xffff_ffff:#x}\n'
                f'    wrmsr\n')

    def hv_flush_list(v, addr_space, flags, proc_mask, va):
        inp = HV_IN(v)
        return (mov('rdi', inp)
                + mov('rax', addr_space) + '    mov [rdi], rax\n'
                + mov('rax', flags) + '    mov [rdi + 8], rax\n'
                + mov('rax', proc_mask) + '    mov [rdi + 16], rax\n'
                + mov('rax', va) + '    mov [rdi + 24], rax\n'
                + mov('rcx', (1 << 32) | 0x0003)
                + mov('rdx', inp)
                + mov('rax', HC_PAGE) + '    call rax\n')

    def hv_flush_space(v, addr_space, flags, proc_mask):
        inp = HV_IN(v)
        return (mov('rdi', inp)
                + mov('rax', addr_space) + '    mov [rdi], rax\n'
                + mov('rax', flags) + '    mov [rdi + 8], rax\n'
                + mov('rax', proc_mask) + '    mov [rdi + 16], rax\n'
                + mov('rcx', 0x0002)
                + mov('rdx', inp)
                + mov('rax', HC_PAGE) + '    call rax\n')

    for v in range(n):
        m, p4, q4, p1, q1, h1 = roots(v)
        mem += m
        c = Checks(v, mutate)
        l = U.lab('hv')
        # vCPU 0 enables the shared Hyper-V hypercall page; APs wait for it.
        if v == 0:
            hv_init = (wrmsr(0x40000000, 0x0100_0000_0000_0000)
                       + wrmsr(0x40000001, HC_PAGE | 1)
                       + mov('rdi', HV_READY) + '    mov qword [rdi], 1\n')
        else:
            hv_init = (mov('rdi', HV_READY) + f'{l}_w:\n    pause\n    cmp qword [rdi], 0\n    je {l}_w\n')
        setup = (hv_init
                 + pte(p1, 8, FR(v, FG1) | 0x163)
                 + pte(q1, 8, FR(v, FG1) | 0x163)
                 + cr4_or(PGE)
                 + set_cr3(p4)
                 + read(D) + call_v(V) + read(G) + read(LG)
                 + set_cr3(q4)
                 + read(D) + call_v(V) + read(LG))
        base_checks = c.count
        loop_body = (
            # Non-global all_spaces + all_processors range flush of unrelated VA while P is cached inactive.
            c.value(hv_flush_list(v, 0, HV_ALL_PROCS | HV_ALL_SPACES | HV_NON_GLOBAL, 1 << v, UNREL),
                    [1 << 32], 'HV non-global all_spaces range flush succeeded')
            # Global range flush hitting the same 2 MiB hash bucket as LG while P is cached inactive.
            + c.value(hv_flush_list(v, 0, HV_ALL_PROCS | HV_ALL_SPACES, 1 << v, LG_BUCKET_UNREL),
                      [1 << 32], 'HV global all_spaces range flush succeeded')
            # Global space flush (global = true, ranges = None) while P is cached inactive.
            + c.value(hv_flush_space(v, 0, HV_ALL_PROCS | HV_ALL_SPACES, 1 << v),
                      [0], 'HV global space flush while P inactive succeeded')
            + set_cr3(p4)
            + c.value(read(D) + '    mov eax, eax\n', [VAL(v, FAD)], 'P restored D after HV global flushes')
            + c.value(call_v(V) + '    mov eax, eax\n', [VAL(v, FAC)], 'P restored V after HV global flushes')
            + c.value(read(LG) + '    mov eax, eax\n', [VAL(v, FG1)], 'P restored LG after HV global flushes')
            # Non-global range flush and global space flush while Q is cached inactive.
            + c.value(hv_flush_list(v, 0, HV_ALL_SPACES | HV_NON_GLOBAL, 1 << v, UNREL),
                      [1 << 32], 'HV non-global all_spaces range flush on P succeeded')
            + c.value(hv_flush_space(v, 0, HV_ALL_SPACES, 1 << v),
                      [0], 'HV global space flush while Q inactive succeeded')
            + set_cr3(q4)
            + c.value(read(D) + '    mov eax, eax\n', [VAL(v, FBD)], 'Q restored D after HV global space flush')
            + c.value(call_v(V) + '    mov eax, eax\n', [VAL(v, FBC)], 'Q restored V after HV global space flush')
            + c.value(read(LG) + '    mov eax, eax\n', [VAL(v, FG1)], 'Q restored LG after HV global space flush')
        )
        c.count += (c.count - base_checks) * (ROUNDS - 1)
        tail = (
            # 1) all_spaces non-global range flush after modifying data PTE D in inactive slot P.
            pte(p1, 2, FR(v, FA2D) | LEAF)
            + c.value(hv_flush_list(v, 0, HV_ALL_SPACES | HV_NON_GLOBAL, 1 << v, D),
                      [1 << 32], 'HV all_spaces data flush succeeded')
            + set_cr3(p4)
            + c.value(read(D) + '    mov eax, eax\n', [VAL(v, FA2D)], 'all_spaces flush sees new D frame in P')
            # 2) all_spaces global range flush after modifying code PTE V in inactive slot P.
            + set_cr3(q4)
            + pte(p1, 1, FR(v, FA2C) | LEAF)
            + c.value(hv_flush_list(v, 0, HV_ALL_SPACES, 1 << v, V),
                      [1 << 32], 'HV all_spaces code flush succeeded')
            + set_cr3(p4)
            + c.value(call_v(V) + '    mov eax, eax\n', [VAL(v, FA2C)], 'all_spaces flush sees new V code frame in P')
            # 3) single-target_pa non-global range flush after modifying data PTE D in inactive slot P.
            + set_cr3(q4)
            + pte(p1, 2, FR(v, FAD) | LEAF)
            + c.value(hv_flush_list(v, p4, HV_NON_GLOBAL, 1 << v, D),
                      [1 << 32], 'HV single-target_pa range flush succeeded')
            + set_cr3(p4)
            + c.value(read(D) + '    mov eax, eax\n', [VAL(v, FAD)], 'single-target_pa range flush sees new D frame in P')
            # 4) single-target_pa non-global space flush after modifying code PTE V in inactive slot P.
            + set_cr3(q4)
            + pte(p1, 1, FR(v, FAC) | LEAF)
            + c.value(hv_flush_space(v, p4, HV_NON_GLOBAL, 1 << v),
                      [0], 'HV single-target_pa space flush succeeded')
            + set_cr3(p4)
            + c.value(call_v(V) + '    mov eax, eax\n', [VAL(v, FAC)], 'single-target_pa space flush sees new V frame in P')
            # 5) global upper-half remap while P is inactive + global HvCallFlushVirtualAddressList(G).
            + set_cr3(q4)
            + pte(h1, 3, FR(v, FG2) | 0x63 | GLOBAL)
            + c.value(hv_flush_list(v, 0, HV_ALL_SPACES, 1 << v, G),
                      [1 << 32], 'HV global range flush on G succeeded')
            + set_cr3(p4)
            + c.value(read(G) + '    mov eax, eax\n', [VAL(v, FG2)], 'global range flush sees new G frame under P')
            # 6) global upper-half remap while P is inactive + global HvCallFlushVirtualAddressSpace (kept half cleared).
            + set_cr3(q4)
            + pte(h1, 3, FR(v, FG1) | 0x63 | GLOBAL)
            + c.value(hv_flush_space(v, 0, HV_ALL_PROCS | HV_ALL_SPACES, 1 << v),
                      [0], 'HV global space flush on G restore succeeded')
            + set_cr3(p4)
            + c.value(read(G) + '    mov eax, eax\n', [VAL(v, FG1)], 'global space flush sees restored G frame under P')
            + c.value(read(D) + '    mov eax, eax\n', [VAL(v, FAD)], 'global space flush kept unedited P D')
            # 7) global space flush after editing inactive slot P data PTE D -> validate_slot invalidates P.
            + set_cr3(q4)
            + pte(p1, 2, FR(v, FA2D) | LEAF)
            + c.value(hv_flush_space(v, 0, HV_ALL_PROCS | HV_ALL_SPACES, 1 << v),
                      [0], 'HV global space flush after P D edit succeeded')
            + set_cr3(p4)
            + c.value(read(D) + '    mov eax, eax\n', [VAL(v, FA2D)], 'global space flush sees edited D in P')
            # 8) global space flush after editing inactive slot P code PTE V -> validate_slot invalidates P.
            + set_cr3(q4)
            + pte(p1, 1, FR(v, FA2C) | LEAF)
            + c.value(hv_flush_space(v, 0, HV_ALL_PROCS | HV_ALL_SPACES, 1 << v),
                      [0], 'HV global space flush after P V edit succeeded')
            + set_cr3(p4)
            + c.value(call_v(V) + '    mov eax, eax\n', [VAL(v, FA2C)], 'global space flush sees edited V in P')
            # 9) global space flush after editing inactive slot P global lower-half LG -> validate_slot invalidates P.
            + set_cr3(q4)
            + pte(p1, 8, FR(v, FG2) | 0x163)
            + c.value(hv_flush_space(v, 0, HV_ALL_PROCS | HV_ALL_SPACES, 1 << v),
                      [0], 'HV global space flush after P LG edit succeeded')
            + set_cr3(p4)
            + c.value(read(LG) + '    mov eax, eax\n', [VAL(v, FG2)], 'global space flush sees edited LG in P')
        )
        text = setup + f'    mov r12d, {ROUNDS}\n{l}:\n' + loop_body + f'    dec r12d\n    jnz {l}\n' + tail
        checks.append(c)
        bodies.append(program(v, p4, text))
    counters = [
        ('k1', 'pcid.switch.drop_invpcid', '==', 0),
        ('k1', 'pcid.switch.drop_global', '==', 0),
        ('k1', 'pcid.switch.restored', '>=', 2 * ROUNDS * n),
        ('k1', 'pcid.switch.reset', '==', 0),
        ('k1', 'pcid.root_cache.kept', '>=', 2 * ROUNDS * n),
    ]
    return [dict(tag='hv-flush', bodies=bodies, memory=mem, judge=judge_of(checks), counters=counters,
                 sets={'debug.pcid.check': 'true'})]


def nonpcid_ng_kcode(n, mutate):
    """Non-PCID (`CR4.PCIDE == 0`) non-global upper-half supervisor code retention (`debug.pcid.check = true`):
    verifies upper-half non-global kernel code stays retained in `DL1` and per-slot `CTLB` across `P <-> Q` CR3
    switches (both indirect `DL1` calls and cross-page `Form::Guarded` links with near-zero guard misses after
    warm-up), early-boot upper-half `G = 1` code compiled while `CR4.PGE == 0` stays unguarded and incurs zero
    `guard_misses` / `drop_global` after `CR4.PGE = 1`, `PTE.G` 0->1 flips never fill `CTLB` or loop on guard miss,
    per-CR3 remaps stay isolated (away remap + CR3 reload and active remap + `INVLPG`), and unmapped Q delivers `#PF`."""
    ROUNDS = 32
    HIGH_NG = 0xffff_ff00_0000_0000  # PML4[510]: per-root non-global supervisor upper-half region
    KNG = HIGH_NG + 0x1000
    KNG2 = HIGH_NG + 0x2000
    KBOOT = HIGH + 0x1000   # early-boot global upper-half code compiled under CR4.PGE == 0
    KBOOT2 = HIGH + 0x2000  # caller on adjacent page jumping to KBOOT+0x100
    # At +0x100: `jmp <prev_page>+0x100` (rel32 = -0x1005 = 0xffffeffb), testing cross-page supervisor links.
    kng2_bytes = bytes(0x100) + b'\xe9\xfb\xef\xff\xff'
    mem, bodies, checks = [], [], []
    for v in range(n):
        b = TB(v)
        p4, ph3, ph2, ph1, q4, qh3, qh2, qh1, h3, h2, h1 = (b + 0x1000 * k for k in range(11))
        k2 = 0x3BC000 + 0x1000 * v
        kb2 = 0x3BE000 + 0x1000 * v
        sup_nl, sup_leaf = 0x23, 0x63  # P|RW|A (U=0, G=0); P|RW|A|D (U=0, G=0)
        # Both P and Q map KNG/KNG2 non-global to the same physical code frames during steady-state switching
        # (modeling Windows session-space win32k/cdd and Linux KPTI kernel text).
        mem += [
            (k2, kng2_bytes),
            (kb2, kng2_bytes),
            (p4, qwords({0: LOW_PDPT | NONLEAF, 510: ph3 | sup_nl, 511: h3 | NONLEAF})),
            (ph3, qwords({0: ph2 | sup_nl})),
            (ph2, qwords({0: ph1 | sup_nl})),
            (ph1, qwords({1: FR(v, FAC) | sup_leaf, 2: k2 | sup_leaf})),
            (q4, qwords({0: LOW_PDPT | NONLEAF, 510: qh3 | sup_nl, 511: h3 | NONLEAF})),
            (qh3, qwords({0: qh2 | sup_nl})),
            (qh2, qwords({0: qh1 | sup_nl})),
            (qh1, qwords({1: FR(v, FAC) | sup_leaf, 2: k2 | sup_leaf})),
            (h3, qwords({0: h2 | NONLEAF})),
            (h2, qwords({0: h1 | NONLEAF})),
            (h1, qwords({1: FR(v, FBC) | sup_leaf | GLOBAL, 2: kb2 | sup_leaf | GLOBAL,
                         3: FR(v, FG1) | sup_leaf | GLOBAL})),
        ]
        c = Checks(v, mutate)
        l = U.lab('ngk')
        lg = U.lab('ngg')
        setup = (
            # Compile & link KBOOT2 -> KBOOT while CR4.PGE == 0 (Windows early-boot ntoskrnl pattern).
            set_cr3(p4)
            + c.value(call_v(KBOOT2) + '    mov eax, eax\n', [VAL(v, FBC)], 'early-boot KBOOT2 under CR4.PGE == 0')
            + c.value(call_v(KBOOT2) + '    mov eax, eax\n', [VAL(v, FBC)], 'early-boot KBOOT2 linked under CR4.PGE == 0')
            # Now enable CR4.PGE = 1 and warm KNG/KNG2 in both P and Q.
            + cr4_or(PGE)
            + set_cr3(p4)
            + read(G)
            + call_v(KNG2)
            + set_cr3(q4)
            + call_v(KNG2)
        )
        base_checks = c.count
        loop_body = (
            set_cr3(p4)
            + c.value(call_v(KNG2) + '    mov eax, eax\n', [VAL(v, FAC)], 'P retains non-global upper-half code')
            + c.value(call_v(KBOOT2) + '    mov eax, eax\n', [VAL(v, FBC)], 'P runs early-boot global KBOOT2 without guard miss')
            + set_cr3(q4)
            + c.value(call_v(KNG2) + '    mov eax, eax\n', [VAL(v, FAC)], 'Q retains non-global upper-half code')
            + c.value(call_v(KBOOT2) + '    mov eax, eax\n', [VAL(v, FBC)], 'Q runs early-boot global KBOOT2 without guard miss')
        )
        c.count += (c.count - base_checks) * (ROUNDS - 1)
        tail = (
            # Away remap of KNG in P while running Q: reload P must execute new frame FA2C (no stale CTLB/DL1),
            # while Q still retains FAC cleanly at the same VA.
            pte(ph1, 1, FR(v, FA2C) | sup_leaf)
            + set_cr3(p4)
            + c.value(call_v(KNG) + '    mov eax, eax\n', [VAL(v, FA2C)], 'away remap of KNG in P executes FA2C')
            + c.value(call_v(KNG2) + '    mov eax, eax\n', [VAL(v, FA2C)], 'away remap via KNG2 link executes FA2C')
            + set_cr3(q4)
            + c.value(call_v(KNG2) + '    mov eax, eax\n', [VAL(v, FAC)], 'Q still executes FAC after P remap')
            # Active remap of KNG in P with INVLPG: must execute restored FAC.
            + set_cr3(p4)
            + pte(ph1, 1, FR(v, FAC) | sup_leaf)
            + mov('rax', KNG) + '    invlpg [rax]\n'
            + c.value(call_v(KNG) + '    mov eax, eax\n', [VAL(v, FAC)], 'active INVLPG remap of KNG executes FAC')
            # Unmap KNG in Q while P has KNG warm in CTLB/DL1: switching to Q and calling KNG must deliver #PF.
            + pte(qh1, 1, 0)
            + set_cr3(q4)
            + c.fault(call_v(KNG), 14, 'unmapped KNG in Q delivers #PF (cannot run P code)', error=0x10, cr2=KNG + 0x100, pop=8)
            # Restore KNG in Q to a distinct frame FBC and verify Q and P execute their own code cleanly.
            + pte(qh1, 1, FR(v, FBC) | sup_leaf)
            + set_cr3(q4)
            + c.value(call_v(KNG) + '    mov eax, eax\n', [VAL(v, FBC)], 'restored KNG in Q executes FBC')
            + set_cr3(p4)
            + c.value(call_v(KNG) + '    mov eax, eax\n', [VAL(v, FAC)], 'P still executes FAC after Q unmap/restore')
            # Flip PTE.G 0 -> 1 on already-compiled CTLB-guarded KNG in P: must run via DL1 L1_GLOBAL body without
            # populating CTLB or triggering repeated guard misses.
            + pte(ph1, 1, FR(v, FAC) | sup_leaf | GLOBAL)
            + mov('rax', KNG) + '    invlpg [rax]\n'
            + f'    mov r12d, 16\n{lg}:\n'
            + c.value(call_v(KNG) + '    mov eax, eax\n', [VAL(v, FAC)], 'PTE.G 0->1 flip on KNG runs cleanly without CTLB fill')
            + f'    dec r12d\n    jnz {lg}\n'
            + pte(ph1, 1, FR(v, FAC) | sup_leaf)
            + mov('rax', KNG) + '    invlpg [rax]\n'
        )
        c.count += 15  # 16 iterations of the `lg` loop (1 already counted above)
        text = setup + f'    mov r12d, {ROUNDS}\n{l}:\n' + loop_body + f'    dec r12d\n    jnz {l}\n' + tail
        checks.append(c)
        bodies.append(program(v, p4, text))
    counters = [
        ('k1', 'pcid.switch.drop_global', '==', 0),
        ('k1', 'pcid.switch.restored', '>=', 2 * ROUNDS * n),
        ('k1', 'pcid.switch.reset', '<=', 0),
        ('k1', 'pcid.root_cache.kept', '>=', 2 * ROUNDS * n),
        ('k1', 'pcid.code.entries', '>=', 4 * ROUNDS * n),
        ('unified', 'guard_misses', '<=', 12 * n),
        ('unified', 'links_guarded_sup', '>=', n, 'default-block'),
    ]
    return [dict(tag='ng-kcode', bodies=bodies, memory=mem, judge=judge_of(checks), counters=counters,
                 sets={'debug.pcid.check': 'true'})]


def nonpcid_roots(n, variant, mutate):
    """Non-PCID (`CR4.PCIDE == 0`) validated slot retention: `P <-> Q` restores slots and keeps same-CR3 reloads,
    keeps inactive slots across INVLPG/#PF on the same 2 MiB hash bucket as a global lower-half page (`drop_global == 0`)
    while catching remaps of global lower-half data/code pages via `root_cache::validate_slot`, catches away remaps,
    tolerates away A/D sets, rejects away A/D clears, latches active mixed edits on ABA, clears leaves on INVLPG,
    drops on PAT changes, and keeps Windows-style recursive PML4 self-map non-global upper-half walks isolated."""
    if variant == 'hv-flush':
        return nonpcid_hv_flush(n, mutate)
    if variant == 'ng-kcode':
        return nonpcid_ng_kcode(n, mutate)
    ROUNDS = 8
    SELF_IDX = 493
    SELF_D_PTE = (0xffff << 48) | (SELF_IDX << 39) | (((D >> 9) & 0x7_ffff_ffff) & ~7)
    LG_BUCKET_UNREL = LOW + (64 << 21) + 0x1000  # same 2 MiB hash bucket ((va >> 21) & 63) as LG
    LGC = LOW + 0x9000  # global lower-half code page (G = 1)
    mem, bodies, checks = [], [], []
    read64 = lambda addr: mov('rdx', addr) + '    mov rax, [rdx]\n'
    read32_off = lambda addr, off: mov('rdx', addr + off) + '    mov eax, [rdx]\n'
    for v in range(n):
        m, p4, q4, p1, q1, _ = roots(v)
        mem += m
        c = Checks(v, mutate)
        l = U.lab('np')
        # Set up recursive PML4[493] -> self (supervisor, RW, A=1, U=0, G=0) in both P and Q, clear D on R (p1[3]),
        # and map global lower-half data (LG, G=1 like Windows KUSER_SHARED_DATA) and code (LGC, G=1) in P and Q.
        setup = (
            pte(p4, SELF_IDX, p4 | 0x23)
            + pte(q4, SELF_IDX, q4 | 0x23)
            + pte(p1, 8, FR(v, FG1) | 0x163)
            + pte(q1, 8, FR(v, FG1) | 0x163)
            + pte(p1, 9, FR(v, FAC) | LEAF | GLOBAL)
            + pte(q1, 9, FR(v, FAC) | LEAF | GLOBAL)
            + mov('rdx', p1 + 3 * 8)
            + '    and qword [rdx], ~0x40\n'
            + cr4_or(PGE)
            + set_cr3(q4)
            + call_v(LGC)
            + set_cr3(p4)
            + read(D)
            + call_v(V)
            + read(R)
            + read(LG)
            + call_v(LGC)
        )
        base_checks = c.count
        loop_body = (
            set_cr3(q4)
            + c.value(read(D), [VAL(v, FBD)], 'Q retains D')
            + c.value(call_v(V) + '    mov eax, eax\n', [VAL(v, FBC)], 'Q retains V')
            + c.value(read(LG), [VAL(v, FG1)], 'Q retains global lower-half LG')
            + c.value(call_v(LGC) + '    mov eax, eax\n', [VAL(v, FAC)], 'Q retains global lower-half code LGC')
            + c.value(read64(SELF_D_PTE), [FR(v, FBD) | LEAF], 'self-map reads Q leaf under Q')
            # INVLPG and #PF on unrelated VA in the same 2 MiB hash bucket as LG must NOT drop inactive slot P.
            + mov('rax', LG_BUCKET_UNREL) + '    invlpg [rax]\n'
            + c.fault(read(LG_BUCKET_UNREL), 14, '#PF in LG hash bucket under Q keeps inactive P', error=0,
                      cr2=LG_BUCKET_UNREL + 0x100)
            + set_cr3(p4)
            + c.value(read(D), [VAL(v, FAD)], 'P restored D')
            + c.value(call_v(V) + '    mov eax, eax\n', [VAL(v, FAC)], 'P restored V')
            + c.value(read(LG), [VAL(v, FG1)], 'P restored global lower-half LG')
            + c.value(call_v(LGC) + '    mov eax, eax\n', [VAL(v, FAC)], 'P restored global lower-half code LGC')
            + c.value(read64(SELF_D_PTE), [FR(v, FAD) | LEAF], 'self-map reads P leaf under P (never stale)')
            + set_cr3(p4)
            + c.value(read(D), [VAL(v, FAD)], 'same-CR3 P reload kept D')
        )
        c.count += (c.count - base_checks) * (ROUNDS - 1)
        tail = (
            # Global lower-half data page LG remapped in inactive slot P + INVLPG under Q -> validate_slot catches it.
            set_cr3(q4)
            + pte(p1, 8, FR(v, FG2) | 0x163)
            + mov('rax', LG) + '    invlpg [rax]\n'
            + set_cr3(p4)
            + c.value(read(LG), [VAL(v, FG2)], 'remapped global lower-half LG seen in P after INVLPG under Q')
            # Restore LG to FG1 while P is inactive and trigger #PF on unmapped LG under Q -> P sees FG1.
            + set_cr3(q4)
            + pte(q1, 8, 0)
            + mov('rax', LG) + '    invlpg [rax]\n'
            + pte(p1, 8, FR(v, FG1) | 0x163)
            + c.fault(read(LG), 14, '#PF on unmapped LG under Q', error=0, cr2=LG + 0x100)
            + set_cr3(p4)
            + c.value(read(LG), [VAL(v, FG1)], 'remapped global lower-half LG seen in P after #PF under Q')
            # Global lower-half code page LGC remapped in inactive slot P + INVLPG under Q -> P executes FA2C.
            + set_cr3(q4)
            + pte(p1, 9, FR(v, FA2C) | LEAF | GLOBAL)
            + mov('rax', LGC) + '    invlpg [rax]\n'
            + set_cr3(p4)
            + c.value(call_v(LGC) + '    mov eax, eax\n', [VAL(v, FA2C)],
                      'remapped global lower-half code LGC seen in P after INVLPG under Q')
            + pte(p1, 9, FR(v, FAC) | LEAF | GLOBAL)
            + mov('rax', LGC) + '    invlpg [rax]\n'
            # Away remap: Q edits P's PTE -> reload P sees FA2D, then restore FAD.
            + set_cr3(q4)
            + pte(p1, 2, FR(v, FA2D) | LEAF)
            + set_cr3(p4)
            + c.value(read(D), [VAL(v, FA2D)], 'away remap seen after CR3 reload')
            + set_cr3(q4)
            + pte(p1, 2, FR(v, FAD) | LEAF)
            + set_cr3(p4)
            + c.value(read(D), [VAL(v, FAD)], 'away restore seen after CR3 reload')
            # Away A/D clear: Q clears A/D on P's PTE -> reload P re-walks and sets A.
            + set_cr3(q4)
            + mov('rdx', p1 + 2 * 8)
            + '    and qword [rdx], ~0x60\n'
            + set_cr3(p4)
            + c.value(read(D), [VAL(v, FAD)], 'away A/D clear still reads D')
            + c.value(read64(p1 + 2 * 8) + '    and eax, 0x20\n', [0x20], 'away A/D clear forced re-walk setting A')
            + pte(p1, 2, FR(v, FAD) | LEAF)
            + mov('rax', D) + '    invlpg [rax]\n'
            # Away A/D set: R had D=0 on warm; Q sets D=1 -> P restores without miss.
            + set_cr3(q4)
            + mov('rdx', p1 + 3 * 8)
            + '    or qword [rdx], 0x40\n'
            + set_cr3(p4)
            + c.value(read(R), [VAL(v, FRO)], 'away A/D set preserves slot and reads R')
            # Active edit without INVLPG + ABA (mixed): warm D->FAC (data read at +0x101), edit D->FA2C,
            # call D+0x100 (fetch sees FA2C -> latches MIXED), ABA back to FAC, reload P -> must call FAC, not stale FA2C.
            + pte(p1, 2, FR(v, FAC) | LEAF)
            + mov('rax', D) + '    invlpg [rax]\n'
            + read32_off(D, 0x101)
            + pte(p1, 2, FR(v, FA2C) | LEAF)
            + c.value(call_v(D) + '    mov eax, eax\n', [VAL(v, FA2C)], 'active edit seen on uncached fetch')
            + pte(p1, 2, FR(v, FAC) | LEAF)
            + set_cr3(p4)
            + c.value(call_v(D) + '    mov eax, eax\n', [VAL(v, FAC)], 'mixed ABA drops stale page_record/CTLB on reload')
            # Active edit WITH INVLPG: edit D->FA2D + INVLPG -> next Q->P restore keeps FA2D.
            + pte(p1, 2, FR(v, FA2D) | LEAF)
            + mov('rax', D) + '    invlpg [rax]\n'
            + read(D)
            + set_cr3(q4)
            + set_cr3(p4)
            + c.value(read(D), [VAL(v, FA2D)], 'INVLPG clears active edit so next switch sees FA2D')
            + pte(p1, 2, FR(v, FAD) | LEAF)
            + mov('rax', D) + '    invlpg [rax]\n'
            # String read on unassigned non-RAM (`install_ones`): slot becomes unretainable so away remap to RAM is seen.
            + pte(p1, 2, 0x9000_0000 | LEAF)
            + mov('rax', D) + '    invlpg [rax]\n'
            + '    cld\n' + mov('rsi', D + 0x100) + '    lodsd\n'
            + set_cr3(q4)
            + pte(p1, 2, FR(v, FAD) | LEAF)
            + set_cr3(p4)
            + c.value(read(D), [VAL(v, FAD)], 'install_ones marks slot unretainable so away remap to RAM is seen')
            # WRMSR IA32_PAT: toggle PAT4 WB<->WT -> current slot unretainable across CR3 reload.
            + '    mov ecx, 0x277\n    rdmsr\n    xor edx, 2\n    wrmsr\n'
            + set_cr3(p4)
            + c.value(read(D), [VAL(v, FAD)], 'PAT change allows clean reload')
            + '    mov ecx, 0x277\n    rdmsr\n    xor edx, 2\n    wrmsr\n'
            # CPL-3 global lower-half code page LGC (G = 1): retained in CTLB/CODE_SAVE across CR3 switches
            # and caught by root_cache::validate_slot on away remap + INVLPG under Q.
            + U.to_user(v, 'np_user') + 'np_user:\n'
            + c.value(call_v(LGC) + '    mov eax, eax\n', [VAL(v, FAC)], 'CPL 3 warms global lower-half code LGC in P')
            + '    xor edi, edi\n' + mov('rax', q4) + f'    int {VEC_SVC:#x}\n'
            + c.value(call_v(LGC) + '    mov eax, eax\n', [VAL(v, FAC)], 'CPL 3 warms global lower-half code LGC in Q')
            + '    xor edi, edi\n' + mov('rax', p4) + f'    int {VEC_SVC:#x}\n'
            + c.value(call_v(LGC) + '    mov eax, eax\n', [VAL(v, FAC)], 'CPL 3 restores global lower-half code LGC in P')
            + '    xor edi, edi\n' + mov('rax', q4) + f'    int {VEC_SVC:#x}\n'
            + pte(p1, 9, FR(v, FA2C) | LEAF | GLOBAL)
            + mov('rdi', LGC) + mov('rax', p4) + f'    int {VEC_SVC:#x}\n'
            + c.value(call_v(LGC) + '    mov eax, eax\n', [VAL(v, FA2C)],
                      'CPL 3 remapped global lower-half code LGC seen in P after INVLPG under Q')
            + '    int 0x80\n'
        )
        svc = '    test rdi, rdi\n    jz .s_cr3\n    invlpg [rdi]\n.s_cr3:\n    mov cr3, rax\n'
        text = setup + f'    mov r12d, {ROUNDS}\n{l}:\n' + loop_body + f'    dec r12d\n    jnz {l}\n' + tail
        checks.append(c)
        bodies.append(program(v, p4, text, svc=svc))
    counters = [
        ('k1', 'pcid.switch.drop_global', '==', 0),
        ('k1', 'pcid.switch.restored', '>=', ROUNDS * n),
        ('k1', 'pcid.switch.kept', '>=', ROUNDS * n),
        ('k1', 'pcid.switch.reset', '==', 0),
        ('k1', 'pcid.root_cache.kept', '>=', 2 * ROUNDS * n),
        ('k1', 'pcid.root_cache.unretainable', '>=', 2 * n),
    ]
    return [dict(tag=variant, bodies=bodies, memory=mem, judge=judge_of(checks), counters=counters,
                 sets={'debug.pcid.check': 'true'})]


CASES = {'pcid-arch': ('base', 'user', 'interp-pg', 'interp-cr3', 'interp-nolma'), 'pcid-flush': ('base', 'user'),
         'pcid-invpcid': ('base',), 'pcid-pcide': ('base',), 'pcid-controls': ('base', 'stack'),
         'pcid-recycle': ('base', 'pool'), 'pcid-root-swap': ('base',), 'pcid-global': ('high', 'low', 'pf'),
         'pcid-nonglobal-kept': ('base', 'many', 'reset'), 'pcid-smc': ('base', 'peer', 'kept', 'user-upper'),
         'pcid-smp': ('shared', 'swap'), 'pcid-compat': ('base',), 'pcid-kill': ('base', 'global', 'global-capacity', 'arena'),
         'pcid-capacity': ('cross',), 'pcid-page-record': ('base',), 'pcid-nonpcid-roots': ('base', 'hv-flush', 'ng-kcode')}
BUILD = {'pcid-arch': arch, 'pcid-flush': flush, 'pcid-invpcid': invpcid_case, 'pcid-pcide': pcide, 'pcid-controls': controls,
         'pcid-recycle': recycle, 'pcid-root-swap': root_swap, 'pcid-global': global_pages, 'pcid-nonglobal-kept': nonglobal_kept,
         'pcid-smc': smc, 'pcid-smp': smp_case, 'pcid-compat': compat, 'pcid-kill': kill, 'pcid-capacity': capacity,
         'pcid-page-record': page_record_case, 'pcid-nonpcid-roots': nonpcid_roots}


def run_one(a, case, n, block, r):
    text, ends = description(n, r['bodies'], r['memory'])
    name = f"{case}-{r['tag']}/n{n}/b{block}"
    work = a.out / 'work' / name.replace('/', '-')
    # (The PCID slots, the check mode and its limits are the case's launch: tests/system/family.toml.)
    sets = launch.sets({'debug.translation.pic': 'off', **r.get('sets', {})})
    extra = ['--compile-deadline-ms', '30000'] + ([str(block)] if block else [])
    rc, out, err = s3.driver(a.host, a.runtime, a.fexc, text, work, extra, timeout=a.timeout, sets=sets, shape=False, launch=a.launch)
    problems, counters, oracle = [], {}, []
    if rc != 0 or not out:
        problems.append(f'driver exit {rc}: {err.strip()[-600:]}')
    else:
        cpus = out.get('cpus') or [out]
        end = r.get('end')
        for v, c in enumerate(cpus):
            if end:     # an interpreter's typed stop: #GP(0) at `pcid_fault`
                fault = [smp.num(x) for x in c.get('fault', [])] if c.get('fault') else []
                got = (c['stop'], 'interp' in c.get('reason', ''), fault[:2], smp.num(c['rip']))
                if not (c['stop'] == 'resident' and got[1] and fault[:2] == [end[1], 0] and got[3] == end[2]):
                    oracle.append(f"cpu{v} stopped {c['stop']} {c.get('reason')} fault {fault} at {c['rip']} "
                                  f"(want the interpreter's #GP(0) at {end[2]:#x})")
                continue
            if c['stop'] != 'reached' or smp.num(c['rip']) != ends[v]:
                problems.append(f"cpu{v} stopped {c['stop']} {c['reason']} at {c['rip']} (end {ends[v]:#x})")
            problems += [f'cpu{v} {p}' for p in s3.per_vcpu_checks(c) if 'host requests' not in p]
        if not problems and r['judge']:
            oracle = r['judge']([U.gprs(c) for c in cpus])
        problems += oracle
        counters = U.counter_checks(out, r['counters'], block)
        if a.strict_counters:
            problems += [f'counter {k}: {v}' for k, v in counters.items() if v.startswith('fail')]
            if case == 'pcid-page-record' and not problems:
                for v, c in enumerate(cpus):
                    unk = c['stats']['k1'].get('fast_miss', {}).get('declined', {}).get('unknown', 0)
                    if unk != 0:
                        problems.append(f'cpu{v} fast_miss.declined.unknown={unk}, want 0')
    print(f"{name}: {'ok' if not problems else problems} counters {counters}", flush=True)
    return {'name': name, 'problems': problems, 'counters': counters, 'oracle': oracle}


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('--fexc', type=pathlib.Path, required=True)
    ap.add_argument('--out', type=pathlib.Path, required=True)
    ap.add_argument('--launch', type=pathlib.Path, help="the case's launch file (the framework's `{launch}`)")
    ap.add_argument('--case', required=True, choices=sorted(CASES))
    ap.add_argument('--variant', help="one variant (default: all of the case's)")
    ap.add_argument('--cpus', type=int, nargs='+', default=[1, 2])
    ap.add_argument('--blocks', type=int, nargs='+', default=[0, 1], help='block size limits (0: the default)')
    ap.add_argument('--strict-counters', action='store_true', help='a failed counter check fails the case')
    ap.add_argument('--mutate', action='store_true', help='the negative control: the oracle must fail')
    ap.add_argument('--expect-fail', action='store_true', help="with --mutate: pass exactly when every run's oracle failed and nothing else did")
    ap.add_argument('--timeout', type=int, default=300)
    ap.add_argument('--host', type=pathlib.Path)
    ap.add_argument('--runtime', type=pathlib.Path)
    a = ap.parse_args()
    a.out.mkdir(parents=True, exist_ok=True)
    if not (a.host and a.runtime):
        a.host, a.runtime = program_harness.release_build()
    report = []
    for variant in ([a.variant] if a.variant else CASES[a.case]):
        one_cpu = a.case == 'pcid-arch'
        for n in ([1] if one_cpu else a.cpus):
            for block in a.blocks:
                for r in BUILD[a.case](n, variant, a.mutate):
                    report.append(run_one(a, a.case, n, block, r))
    failures = [f"{e['name']}: {p}" for e in report for p in e['problems']]
    if a.expect_fail:
        for e in report:
            other = [p for p in e['problems'] if p not in e['oracle']]
            e['problems'] = ['the oracle found nothing'] if not e['oracle'] and not other else [f'not the oracle: {p}' for p in other]
        failures = [f"{e['name']}: {p}" for e in report for p in e['problems']]
    (a.out / 'pcid.json').write_text(json.dumps({'case': a.case, 'mutate': a.mutate, 'report': report}, indent=1) + '\n')
    tkr.from_report(report, failures).write(a.out / 'results.json')
    return int(bool(failures))


if __name__ == '__main__':
    testenv.require_framework(__file__)
    sys.exit(main())
