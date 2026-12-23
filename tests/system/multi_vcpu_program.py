"""Guest programs for several vCPUs: each one's code, IDT, GDT, TSS and stack addresses, the shared page tables, and the
pieces of code and descriptors a program is built from."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E402,F401
ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path[:0] = [str(ROOT / 'tools'), str(ROOT / 'tools' / 'reference'), str(ROOT / 'tools' / 'bench' / 'smp')]
import smp

CODE = lambda v: 0x110000 + 0x4000 * v        # vCPU v's program (handlers at fixed offsets, its end last)
H_IPI, H_DB, H_EXIT, H_END = 0x3800, 0x3880, 0x3900, 0x3980


AREA = lambda v: 0x300000 + 0x10000 * v       # +0 IDT, +0x1000 IDTR, +0x2000 counts by vector (+0x800 the last #DB RIP),
IDT, IDTR, CNT = (lambda v: AREA(v)), (lambda v: AREA(v) + 0x1000), (lambda v: AREA(v) + 0x2000)
GDT, TSS, RSP0 = (lambda v: AREA(v) + 0x3000), (lambda v: AREA(v) + 0x4000), (lambda v: AREA(v) + 0x6000)
USTACK, VALS, RES = (lambda v: AREA(v) + 0x8000), (lambda v: AREA(v) + 0x9000), (lambda v: AREA(v) + 0x9100)
STACK = lambda v: 0x3A1000 + 0x1000 * v       # top of vCPU v's stack (its page below)
SHARED = 0x3D0000                              # flags: READY + 8v, DONE + 8v, SIG, GO, ...


TABLES = 0x3C0000                              # PML4, PDPT, PD, PT (low)
HIGH_TABLES = 0x390000                         # xas-link: vCPU v's PML4, PDPT, PD, PT at + 0x4000 v
NONLEAF, LEAF4K, LEAF2M = 0x27, 0x67, 0xE7


HI = 0x80_0000_0000                            # xas-link: S at HI + 0x1100 (frame XS), T at HI + 0x2100 (frame XT(v))


GPR = ('rax', 'rcx', 'rdx', 'rbx', 'rsp', 'rbp', 'rsi', 'rdi', 'r8', 'r9', 'r10', 'r11', 'r12', 'r13', 'r14', 'r15')


def gate(addr, dpl=0):
    lo = addr & 0xffff | 0x08 << 16 | (0x8e | dpl << 5) << 40 | (addr >> 16 & 0xffff) << 48
    return lo.to_bytes(8, 'little') + (addr >> 32).to_bytes(8, 'little')


def qwords(entries, count=512):
    return b''.join(entries.get(k, 0).to_bytes(8, 'little') for k in range(count))


def tables(n, high=None):
    """(memory items, CR3 per vCPU). `high(v)`: {page index under HI: frame} for a vCPU's own PML4."""
    pml4, pdpt, pd, pt = TABLES, TABLES + 0x1000, TABLES + 0x2000, TABLES + 0x3000
    mem = [(pdpt, qwords({0: pd | NONLEAF})), (pd, qwords({0: pt | NONLEAF, 1: 0x200000 | LEAF2M})),
           (pt, qwords({k: (k << 12) | LEAF4K for k in range(256, 512)}))]
    if not high:
        return mem + [(pml4, qwords({0: pdpt | NONLEAF}))], [pml4] * n
    cr3 = []
    for v in range(n):
        b = HIGH_TABLES + 0x4000 * v
        mem += [(b, qwords({0: pdpt | NONLEAF, (HI >> 39) & 511: (b + 0x1000) | NONLEAF})),
                (b + 0x1000, qwords({0: (b + 0x2000) | NONLEAF})), (b + 0x2000, qwords({0: (b + 0x3000) | NONLEAF})),
                (b + 0x3000, qwords({k: f | LEAF4K for k, f in high(v).items()}))]
        cr3.append(b)
    return mem, cr3


_lab = [0]


def lab(stem):
    _lab[0] += 1
    return f'.{stem}{_lab[0]}'


FIRST = '    test r14, r14\n    jnz {l}\n    mov r14d, {tag}\n    mov r15d, eax\n'   # the first mismatch: where (r14), what (r15)


def gprs(c):
    return {r: smp.num(x) for r, x in zip(GPR, c['gpr'])}


def to_user(v, target, cs=0x23, rflags=0x3202):
    """IRETQ to `target` at CPL 3 (64-bit by default; RFLAGS IF = 1, IOPL = 3: the readers' STI and CLI run there)."""
    return (f'    push 0x1b\n    mov rax, {USTACK(v):#x}\n    push rax\n    push {rflags:#x}\n    push {cs:#x}\n    mov rax, {target}\n'
            '    push rax\n    iretq\n')
