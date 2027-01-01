"""The K1 programs (run_k1.py describes them): their code, memory, page tables and layout, and the final values a program
may leave in more than one way."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E402,F401
ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path[:0] = [str(ROOT / 'tools'), str(ROOT / 'tools' / 'reference'), str(ROOT / 'tools' / 'bench' / 'smp')]
import programs as P

F1, F2 = 0x1000, 0x2000
CODE = lambda k: P.asm(f'mov eax, {k}\njmp r13') + b'\x90' * 8


def call(tag, to='{V:#x}'):
    return f'    lea r13, [rel .c{tag}]\n    mov rax, {to}\n    jmp rax\n.c{tag}:\n'


def direct(tag):
    """A call through a direct jump (a literal exit, linked to V's block after its first run)."""
    # (The body is assembled at 0 and placed at SYS_CODE(i): `$$ + Vrel - 0x234` is V.)
    return f'    lea r13, [rel .c{tag}]\n    jmp $$+{{Vrel:#x}}-0x234\n.c{tag}:\n'


# Per CPU i (d = SYS_D(i)): `cross` runs `mov eax, imm32; jmp r13` from d + 0x3ffe, its last three immediate bytes and the
# jmp on linear d + 0x4000, which table A maps to frame XA (imm 0x100), XB (0x200) or XC (0x300); `straddle` the same at 0x1ffffe, its
# second page 0x200000 (another 2 MiB region) mapped to XA or XB; `walk` code on frame Q (linear d + 0x6000 in both
# tables) whose 8-byte immediate is table B's leaf PTE for that page (table B's page table for the region is Q itself).
XA, XB, XC, WQ = 0x5000, 0x6000, 0x8000, 0x6000
TAIL = lambda imm: bytes([imm, 0, 0]) + P.asm('jmp r13')
def walk_at(i):
    """(Q, offset of the PTE in Q, the code's linear address)."""
    q = P.SYS_D(i) + WQ
    pte = (q >> 12 & 511) * 8
    return q, pte, q + pte - 2


# The two-way L1 programs (module docstring). CPU i's blocks and frames lie in 0x2c0000 + 0x30000 i ..: above every page
# `sys_tables` gives PTEs (their PTEs are written here, into both tables), clear of the next CPU's.
L1W = lambda i: 0x2c0000 + 0x30000 * i
L1_VARIANTS = ('l1-triple-t0', 'l1-triple-t3', 'l1-global-x', 'l1-dup-x')   # measured, never run beside the others
L1_NAMES = ('l1-pair', 'l1-triple', 'l1-triple-d', 'l1-pair-invlpg', 'l1-pair-cr3', 'l1-pair-write', 'l1-global', 'l1-dup', 'l1-pic')
L1_ALL = L1_NAMES + L1_VARIANTS


def l1_pages(i):
    """CPU i's blocks A, D, B, C (linear), the frames FA.. they map (also mapped at their own addresses: the data aliases),
    second frames A2, B2 and PB (the page before B: a CPUID ends it, so its next RIP is B). B is at its page's start; A, D
    and C at the offsets of their pages that put them in B's L1 set (`P.l1_alias`: the index is hashed), and each frame
    holds its block's code at its block's offset (FA, FB, .. A2, B2 name those addresses)."""
    w = L1W(i)
    B = w + 0x10000
    A, D, C = (P.l1_alias(B, w + o) for o in (0, 0x8000, 0x20000))
    at = lambda frame, block: frame + (block & 0xfff)
    return dict(A=A, D=D, B=B, C=C, PB=w + 0xf000, FA=at(w + 0x1000, A), FD=at(w + 0x9000, D), FB=at(w + 0x11000, B),
                FC=at(w + 0x21000, C), A2=at(w + 0x2000, A), B2=at(w + 0x12000, B))


def l1_memory(name, i):
    """CPU i's PTEs (both tables, by `sys_leaf`) and frames for an L1 program: A, D, B, C map FA, FD, FB, FC (table B maps B to
    B2); the frames and PB, A2, B2 are mapped at their own addresses (the data aliases). A is global in `l1-global`."""
    if name == 'l1-pic':
        return []
    pg = l1_pages(i)
    code = lambda at, v: {'addr': f'0x{at:x}', 'data': CODE(v).hex(), 'capture': False}
    pte = lambda t, va, frame, bits=0: {'addr': f'0x{P.sys_leaf(i, t, va):x}', 'data': (frame & ~0xfff | P.LEAF | bits).to_bytes(8, 'little').hex(), 'capture': False}
    pa = lambda x: pg[x] & ~0xfff
    maps = {pa('A'): pa('FA'), pa('D'): pa('FD'), pa('B'): pa('FB'), pa('C'): pa('FC'), **{pa(x): pa(x) for x in ('FA', 'FB', 'FC', 'FD', 'PB', 'A2', 'B2')}}
    out = []
    for t in (0, 1):
        m = {**maps, **({pa('B'): pa('B2')} if t else {})}
        out += [pte(t, va, frame, 0x100 if name.startswith('l1-global') and va == pa('A') else 0) for va, frame in m.items()]
    return out + [code(pg['FA'], 1), code(pg['FB'], 2), code(pg['FC'], 3), code(pg['FD'], 4), code(pg['A2'], 0x11), code(pg['B2'], 0x22),
                  {'addr': f"0x{pg['PB'] + 0xffe:x}", 'data': '0f09' if name == 'miss-system' else '0fa2', 'capture': False}]   # (WBINVD for miss-system; CPUID ends PB -> B for l1-dup)


def l1_bodies(k, i, n):
    pg = l1_pages(i)
    A, B, C, D, PB = (pg[x] for x in ('A', 'B', 'C', 'D', 'PB'))
    tag = iter(range(10_000))
    c = lambda va, reg=None: call(f'l{next(tag)}', f'{va:#x}') + (f'    mov {reg}, rax\n' if reg else '')
    add = lambda va, reg: call(f'l{next(tag)}', f'{va:#x}') + f'    add {reg}, rax\n'
    def rounds(count, body, counter='ecx'):
        label = f'.r{next(tag)}'
        return f'    mov {counter}, {count}\n{label}:\n{body}    dec {counter}\n    jnz {label}\n'
    leaf = lambda va: P.sys_leaf(i, 0, va)
    put = lambda va, frame: f'    mov rax, {frame & ~0xfff | P.LEAF:#x}\n    mov [{leaf(va):#x}], rax\n'
    inv = lambda va: f'    mov rax, {va:#x}\n    invlpg [rax]\n'
    cr3 = lambda t: f'    mov rax, {{{t}:#x}}\n    mov cr3, rax\n'
    pge = lambda on: f'    mov rax, cr4\n    {"bts" if on else "btr"} rax, 7\n    mov cr4, rax\n'
    # (8 bytes of `mov eax, v; jmp r13`: one store rewrites a block's code.)
    rewrite = lambda frame, v: f'    mov rax, {int.from_bytes(CODE(v)[:8], "little"):#x}\n    mov [{frame:#x}], rax\n'
    def tail(m):
        return rounds(m, add(A, 'r12') + add(B, 'r14'), 'edx') if m else ''
    def triple_with_tail(m, first=False):
        # (`first`: the tail's code runs before the triples instead, so its own return labels are cold in both variants.)
        return (tail(m) if first else '') + rounds(k, add(A, 'r8') + add(B, 'r9') + add(C, 'r10')) + ('' if first else tail(m))
    def glob(with_a):
        # B (not global) into way 0, A (global) into way 1; each round a CR3 reload empties way 0 (and every return label's
        # entry: each call costs its label a miss), then A, then B. The variant calls B twice instead of A then B: the same
        # labels, and the same misses if A hits.
        return (pge(True) + c(B, 'r9') + c(A, 'r8')
                + rounds(k, cr3('ta') + (add(A, 'r10') if with_a else add(B, 'r10')) + add(B, 'r12')))
    def dup(with_a):
        # (CPUID clobbers ecx: the counter is r14d.) Each round A (way 0), B (way 1), then the CPUID at B - 2 enters B through
        # the resident, which fills its L1 entry again while B is in way 1; A runs again: it must still be in L1 (the variant
        # calls B again: a hit as well, with the same return label).
        return rounds(k, cr3('ta') + add(A, 'r8') + add(B, 'r9') + add(B - 2, 'r10') + add(A if with_a else B, 'r12'), 'r14d')
    pic = lambda: rounds(k, c(RV1) + '    mov r8, rax\n    mov r9, rsi\n' + c(RV6) + '    mov r10, rax\n    mov r12, rsi\n')
    return {
        'l1-pair': rounds(k, add(A, 'r8') + add(B, 'r9')) + rounds(k, add(A, 'r10') + add(D, 'r12')),
        'l1-triple': triple_with_tail(1),
        'l1-triple-t0': triple_with_tail(1, first=True),
        'l1-triple-t3': triple_with_tail(3),
        'l1-triple-d': rounds(k, add(A, 'r8') + add(B, 'r9') + add(D, 'r10')),
        # A in way 0, B in way 1: B remapped (INVLPG) and run; A run; then A remapped (the way-0 block) and run, B again.
        'l1-pair-invlpg': (c(A, 'r8') + c(B, 'r9') + put(B, pg['B2']) + inv(B) + c(B, 'r10') + c(A, 'r12')
                           + put(A, pg['A2']) + inv(A) + c(A, 'r14') + c(B, 'r15')),
        'l1-pair-cr3': (c(A, 'r8') + c(B, 'r9') + cr3('tb') + c(A, 'r10') + c(B, 'r12') + cr3('ta') + c(B, 'r14') + c(A, 'r15')),
        # B's frame rewritten (B in way 1), then A's (way 0); C then replaces A in way 0 and sets the set's next-victim bit
        # (the bit is in way 0's owner word): C's frame rewritten: its slot must go, whatever the word holds.
        'l1-pair-write': (c(A, 'r8') + c(B, 'r9') + rewrite(pg['FB'], 0x22) + c(B, 'r10') + rewrite(pg['FA'], 0x11) + c(A, 'r12')
                          + c(C, 'r14') + rewrite(pg['FC'], 0x33) + c(C, 'r15')),
        'l1-global': glob(True),
        'l1-global-x': glob(False),
        'l1-dup': dup(True),
        'l1-dup-x': dup(False),
        'l1-pic': pic(),
    }


def bodies(k, i=0, n=1):
    d = P.SYS_D(i)
    leaf = lambda va: P.sys_leaf(i, 0, va)
    put = lambda va, frame: f'    mov rax, {frame | P.LEAF:#x}\n    mov [{leaf(va):#x}], rax\n'
    inv = lambda va: f'    mov rax, {va:#x}\n    invlpg [rax]\n'
    q, _, wcode = walk_at(i)
    pte = lambda f: f'    mov rax, {{d:#x}}+{f:#x}|{P.LEAF:#x}\n    mov [{{la:#x}}], rax\n'
    pte_g = lambda f: f'    mov rax, {{d:#x}}+{f:#x}|{P.LEAF | 0x100:#x}\n    mov [{{la:#x}}], rax\n'
    invlpg = '    mov rax, {V:#x}\n    invlpg [rax]\n'
    # I10: INVLPG with 0x67: EAX's upper half garbage (a 64-bit address would be non-canonical and invalidate nothing)
    invlpg32 = '    mov rax, 0xdeadbeef00000000+{V:#x}\n    invlpg [eax]\n'
    cr3 = lambda t: f'    mov rax, {{{t}:#x}}\n    mov cr3, rax\n'
    pge = lambda on: f'    mov rax, cr4\n    {"bts" if on else "btr"} rax, 7\n    mov cr4, rax\n'
    code3 = int.from_bytes(CODE(3)[:8], 'little')
    return {
        'remap-invlpg': call(0) + '    mov r8, rax\n' + pte(F2) + invlpg + call(1) + '    mov r9, rax\n' + pte(F1) + invlpg + call(2) + '    mov r10, rax\n',
        'remap-invlpg-a32': call(0) + '    mov r8, rax\n' + pte(F2) + invlpg32 + call(1) + '    mov r9, rax\n' + pte(F1) + invlpg32 + call(2) + '    mov r10, rax\n',
        'remap-cr3': call(0) + '    mov r8, rax\n' + pte(F2) + cr3('ta') + call(1) + '    mov r9, rax\n' + pte(F1) + cr3('ta') + call(2) + '    mov r10, rax\n',
        'cr3-switch': f'    mov ecx, {k}\n.l:\n' + cr3('ta') + call(0) + '    add r8, rax\n' + cr3('tb') + call(1) + '    add r9, rax\n    dec ecx\n    jnz .l\n',
        'dormant-write': (call(0) + '    mov r8, rax\n' + cr3('tb') + call(1) + '    mov r9, rax\n' + cr3('ta')
                          + f'    mov rax, {code3:#x}\n    mov [{{F2:#x}}], rax\n' + cr3('tb') + call(2) + '    mov r10, rax\n'
                          + cr3('ta') + call(3) + '    mov r12, rax\n'),
        # The same through linked direct jumps (three rounds each side, so the link exists before the change).
        'remap-link': (f'    mov ecx, 3\n.a:\n' + direct(0) + '    add r8, rax\n    dec ecx\n    jnz .a\n' + pte(F2) + invlpg
                       + f'    mov ecx, 3\n.b:\n' + direct(1) + '    add r9, rax\n    dec ecx\n    jnz .b\n'),
        'cr3-link': (f'    mov ecx, {k}\n.l:\n' + cr3('ta') + direct(0) + '    add r8, rax\n' + cr3('tb') + direct(1)
                     + '    add r9, rax\n    dec ecx\n    jnz .l\n'),
        # An instruction crossing into a remapped page: INVLPG of its second page alone; then a third frame and a CR3
        # reload (both blocks have the right first page: only the second page's walk tells them apart).
        'cross': (call(0, f'{d + 0x3ffe:#x}') + '    mov r8, rax\n' + put(d + 0x4000, d + XB) + inv(d + 0x4000) + call(1, f'{d + 0x3ffe:#x}')
                  + '    mov r9, rax\n' + put(d + 0x4000, d + XC) + cr3('ta') + call(2, f'{d + 0x3ffe:#x}') + '    mov r10, rax\n'),
        # The same across a 2 MiB boundary: an INVLPG in the second region must find the block that starts in the first.
        'straddle': call(0, '0x1ffffe') + '    mov r8, rax\n' + put(0x200000, d + XB) + inv(0x200000) + call(1, '0x1ffffe') + '    mov r9, rax\n',
        'no-invlpg': call(0) + '    mov r8, rax\n' + pte(F2) + call(1) + '    mov r9, rax\n' + invlpg + call(2) + '    mov r10, rax\n',
        'global': (pge(True) + call(0) + '    mov r8, rax\n' + cr3('ta') + call(1) + '    mov rbx, rax\n' + cr3('tb') + call(2) + '    mov r9, rax\n'
                   + cr3('tb') + call(3) + '    mov r10, rax\n' + pge(False) + pge(True) + call(4) + '    mov r12, rax\n'
                   + cr3('ta') + call(5) + '    mov rsi, rax\n' + pte_g(F2) + cr3('ta') + call(6) + '    mov rdi, rax\n'
                   + invlpg + call(7) + '    mov rbp, rax\n'),
        # The revalidation walk under table B writes the A bit of a PTE on the block's own frame: the block dies in its
        # own lookup, and the bytes run are the new ones (the walk precedes the fetch).
        'walk': (call(0, f'{wcode:#x}') + '    mov r8, rax\n' + cr3('tb') + call(1, f'{wcode:#x}') + '    mov r9, rax\n'
                 + cr3('ta') + call(2, f'{wcode:#x}') + '    mov r10, rax\n'),
        # V made not present without INVLPG; a load from it faults (no data shadow: V was only fetched), the handler maps
        # it to F2 (no INVLPG) and returns: the #PF invalidated V's translations (SDM Vol.3 4.10.4.1), so V runs F2's bytes.
        'pf-remap': (f'    lea rax, [rel .h]\n    mov [{d + IDT + 0xe0:#x}], ax\n    mov word [{d + IDT + 0xe2:#x}], 8\n'
                     f'    mov word [{d + IDT + 0xe4:#x}], 0x8e00\n    shr rax, 16\n    mov [{d + IDT + 0xe6:#x}], ax\n    shr rax, 16\n'
                     f'    mov [{d + IDT + 0xe8:#x}], eax\n    mov word [{d + IDT + 0x800:#x}], 0xfff\n    mov rax, {d + IDT:#x}\n'
                     f'    mov [{d + IDT + 0x802:#x}], rax\n    lidt [{d + IDT + 0x800:#x}]\n    xor r14d, r14d\n'
                     + call(0) + '    mov r8, rax\n' + f'    mov rax, {(d + F1) | P.LEAF & ~1:#x}\n    mov [{leaf(d):#x}], rax\n'
                     + f'    mov rbx, [{d:#x}]\n' + call(1) + '    mov r9, rax\n    jmp .end\n'
                     + f'.h:\n    mov rax, {(d + F2) | P.LEAF:#x}\n    mov [{leaf(d):#x}], rax\n    inc r14\n    add rsp, 8\n    iretq\n.end:\n'),
        # Code contexts (perf chunk 5): one block at linear d + CX (`addss` of an inexact sum, then `mov eax, 1`) called
        # through the dispatcher under six contexts, K rounds of A, C, A, C (two tables kept, switched between), B, then D,
        # E, F (more contexts than L1 tables: tables evicted and reused). A (MXCSR 0x1f80) runs; C (PM clear) #XM; B (CR0.TS)
        # #NM; D, E, F (UM, ZM, DM clear: nothing raised) run. A block entered under another context than its own shows as
        # a wrong count (r8 runs, r14 #NM, r15 #XM). Then V's block, kept in A's table, is made stale under C (`ctx_kept`).
        'contexts': (ctx_idt(d) + f'    mov rax, cr4\n    or rax, 0x600\n    mov cr4, rax\n    xor r8d, r8d\n    xor r14d, r14d\n    xor r15d, r15d\n'
                     f'    xor r11d, r11d\n    mov eax, 0x3f800000\n    movd xmm0, eax\n    mov eax, 0x0da24260\n    movd xmm1, eax\n    mov ecx, {k}\n.l:\n'
                     + ''.join(ctx_call(j, d, m) for j, m in enumerate((0, 1, 0, 1)))
                     + '    mov rax, cr0\n    bts rax, 3\n    mov cr0, rax\n' + ctx_call(4, d, None) + '    clts\n'
                     + ''.join(ctx_call(5 + j, d, j + 2) for j in range(3)) + '    dec ecx\n    jnz .l\n'
                     + ctx_call(8, d, 0) + ctx_kept(i) + '    jmp .end\n' + CTX_HANDLERS + '.end:\n'),
        **links_bodies(k, i, n),
        **reuse_bodies(i, n),
        **l1_bodies(k, i, n),
        **page_bodies(i),
        **pool_bodies(i, n),
        **chunk_bodies(k, i, n),
        'regions': regions_body(i),
        'store-pic': store_pic_body(i),
        'regions-guard': regions_guard_body(k, i),
        # Perf chunk 12: four rounds, each arming a new instruction breakpoint at an address never run (the DR7 write
        # flushes the cache: blocks are numbered from 0 again) and then making three linked calls to V; odd rounds first
        # run CLI, a kept record with a number and no code, so every block after it has the same code address as in the
        # round before but another number: the linker's hint by code word ([`block_at`]) then names a block that no longer
        # holds that word and must not be used.
        'hint-reset': ('    mov ecx, 4\n.l:\n    mov rax, {d:#x}+0x7f00\n    add rax, rcx\n    mov dr0, rax\n    mov eax, 1\n    mov dr7, rax\n'
                       '    test ecx, 1\n    jz .e\n    cli\n.e:\n    mov edx, 3\n.a:\n' + direct(0) + '    add r8, rax\n    dec edx\n    jnz .a\n'
                       '    dec ecx\n    jnz .l\n    xor eax, eax\n    mov dr7, rax\n'),
    }


def links_bodies(k, i, n):
    """Perf chunk 8's programs (module docstring)."""
    d = P.SYS_D(i)
    leaf = lambda va: P.sys_leaf(i, 0, va)
    put = lambda va, frame: f'    mov rax, {frame | P.LEAF:#x}\n    mov [{leaf(va):#x}], rax\n'
    put_g = lambda va, frame: f'    mov rax, {frame | P.LEAF | G:#x}\n    mov [{leaf(va):#x}], rax\n'
    inv = lambda va: f'    mov rax, {va:#x}\n    invlpg [rax]\n'
    cr3 = '    mov rax, {ta:#x}\n    mov cr3, rax\n'
    pge = lambda on: f'    mov rax, cr4\n    {"bts" if on else "btr"} rax, 7\n    mov cr4, rax\n'
    to = lambda off: f'    lea r13, [rel .c{{tag}}]\n    jmp $$+{{{{Vrel:#x}}}}-0x234+{off:#x}\n.c{{tag}}:\n'
    jump = lambda tag, off: to(off).format(tag=tag)
    rounds = lambda tag, off, reg: ''.join(jump(f'{tag}{r}', off) + f'    add {reg}, rax\n' for r in range(3))
    loop = lambda tag, reg: f'    mov ecx, 3\n.{tag}:\n    call .sub\n    add {reg}, rax\n    dec ecx\n    jnz .{tag}\n'
    pde = lambda frame, j=0, present=1: f'    mov rax, {frame | 0x80 | P.LEAF & ~(1 - present):#x}\n    mov [{P.SYS_T(i, 0) + 0x2000 + 8 * ((LP >> 21) + j):#x}], rax\n'
    put_raw = lambda va, pte: f'    mov rax, {pte:#x}\n    mov [{leaf(va):#x}], rax\n'
    def relist(at, stale, invlpg, np, load, fix, mid, pre=''):
        # (r8: the first run; r12: the run revalidating it while it is still on its chains (no second push); r10: the run after the
        # INVLPG (relisted); r9: after the #PF; r14: the #PFs.)
        c = lambda tag: call(tag, f'{at:#x}')
        return (pre + adv_idt(d) + c('q0') + '    mov r8, rax\n' + stale + c('qa') + '    mov r12, rax\n' + stale + invlpg + c('q1') + '    mov r10, rax\n'
                + mid + np + f'    mov rbx, [{load:#x}]\n' + c('q2') + '    mov r9, rax\n    jmp .end\n'
                + '.h:\n' + fix + '    inc r14\n    add rsp, 8\n    iretq\n.end:\n')
    j = (i + 1) % n
    hand = lambda at: (f'    mov qword [{FLAGS + 8 * i:#x}], 1\n.h1:\n    pause\n    cmp qword [{FLAGS + 8 * j:#x}], 1\n    jne .h1\n'
            f'    mov byte [{P.SYS_D(j) + F1 + at:#x}], 3\n    mov qword [{FLAGS + 0x40 + 8 * j:#x}], 1\n'
            f'.h2:\n    pause\n    cmp qword [{FLAGS + 0x40 + 8 * i:#x}], 1\n    jne .h2\n    xor eax, eax\n    cpuid\n'
            '    xor ebx, ebx\n    xor ecx, ecx\n    xor edx, edx\n')
    return {
        'place-global': (pge(True) + call('g0') + '    mov r8, rax\n' + put_g(d, d + F2) + cr3 + call('g1') + '    mov r9, rax\n'
                         + inv(d) + call('g2') + '    mov r10, rax\n'
                         + call('g3', f'{d + 0x3ffe:#x}') + '    mov r12, rax\n' + put(d + 0x4000, d + XB) + cr3
                         + call('g4', f'{d + 0x3ffe:#x}') + '    mov rsi, rax\n'
                         + pge(False) + put_g(d, d + F3) + inv(d) + call('g5') + '    mov rdi, rax\n' + put_g(d, d + F1) + cr3
                         + call('g6') + '    mov rbp, rax\n'),
        # One jump site (`.sub`), so the second loop takes the link kept from the first.
        'invlpg-page': ('    jmp .over\n.sub:\n' + to(NP).format(tag='s') + '    ret\n.over:\n' + loop('p0', 'r8') + put(d + NP, d + NP2) + inv(d)
                        + loop('p1', 'r9') + inv(d + NP) + call('p2', f'{d + NP:#x}') + '    mov r10, rax\n'),
        'invlpg-large': (call('l0', f'{LP + LX:#x}') + '    mov r8, rax\n' + pde(LF2) + inv(LP + 0x5000) + f'    mov rbx, [{LP + LX + 0x800:#x}]\n' + call('l1', f'{LP + LX:#x}')
                         + '    mov r9, rax\n' + pde(LF1) + inv(LP + 0x1ff000) + call('l2', f'{LP + LX:#x}') + '    mov r10, rax\n'),
        # Perf chunk 19 (the large-region test made exact). A load from another 4 KiB page of the 2 MiB code page, its PDE
        # made not present with no INVLPG, faults; the handler maps LF2 (no INVLPG): the #PF took the large page's entries.
        'pf-large': (adv_idt(d) + call('f0', f'{LP + LX:#x}') + '    mov r8, rax\n' + pde(LF2, present=0)
                     + f'    mov rbx, [{LP + 0x5000:#x}]\n' + call('f1', f'{LP + LX:#x}') + '    mov r9, rax\n    jmp .end\n'
                     + '.h:\n' + pde(LF2) + '    inc r14\n    add rsp, 8\n    iretq\n.end:\n'),
        # LP's region shares its bit with LP + 2 GiB (1024 regions apart), whose large block is placed first: LP's own
        # large block must still be found by an INVLPG of another page of LP.
        'large-alias': (call('a0', f'{LA + LX:#x}') + '    mov r10, rax\n' + call('a1', f'{LP + LX:#x}') + '    mov r8, rax\n' + pde(LF2)
                        + inv(LP + 0x5000) + call('a2', f'{LP + LX:#x}') + '    mov r9, rax\n'),
        # LP first mapped by 4 KiB pages (a block not large), then by the large page of the same frames with a CR3 reload:
        # the block, revalidated, is large now, and an INVLPG of another page of LP must cut it.
        'large-reval': (call('r0', f'{LP + LX:#x}') + '    mov r8, rax\n' + pde(LF1) + cr3 + call('r1', f'{LP + LX:#x}') + '    mov r10, rax\n'
                        + pde(LF2) + inv(LP + 0x5000) + call('r2', f'{LP + LX:#x}') + '    mov r9, rax\n'),
        # Large blocks in m regions, exactly as many as the exact list holds and one more: an INVLPG of another page of
        # the last region cuts its block (the list's last slot, then the first region it cannot hold).
        **{f'large-{m}': (f'    xor edx, edx\n.m:\n    mov rsi, rdx\n    shl rsi, 21\n    lea rax, [rsi + {LP + LX:#x}]\n'
                          '    lea r13, [rel .cm]\n    jmp rax\n.cm:\n    add r8, rax\n    inc edx\n'
                          f'    cmp edx, {m}\n    jb .m\n' + pde(LF2, m - 1) + inv(LP + (m - 1 << 21) + 0x5000)
                          + call('m1', f'{LP + (m - 1 << 21) + LX:#x}') + '    mov r9, rax\n') for m in LM},
        'cross-link': rounds('x0', 0x3f00, 'r8') + put(d + 0x4000, d + XB) + inv(d + 0x4000) + rounds('x1', 0x3f00, 'r9'),
        # Linear chains hold only current blocks (module docstring): run, made stale, dropped by an INVLPG, relisted by a call,
        # then a #PF whose walk must find it.
        **{name: relist(at, stale, inv(page), np, page, fix, mid, pge(True) if name == 'pf-relist-global' else '')
           for name, at, stale, page, np, fix, mid in (
               ('pf-relist', d, cr3, d, put_raw(d, (d + F1) | P.LEAF & ~1), put(d, d + F2), ''),
               ('pf-relist-cross', d + 0x3ffe, cr3, d + 0x4000, put_raw(d + 0x4000, (d + XA) | P.LEAF & ~1), put(d + 0x4000, d + XB), ''),
               ('pf-relist-straddle', 0x1ffffe, cr3, 0x200000, put_raw(0x200000, (d + XA) | P.LEAF & ~1), put(0x200000, d + XB), ''),
               ('pf-relist-global', d, cr3 + pge(False) + pge(True), d, put_raw(d, (d + F1) | (P.LEAF | G) & ~1), put_g(d, d + F2), cr3),
               ('pf-relist-large', LP + LX, cr3, LP + 0x5000, pde(LF2, present=0), pde(LF2), ''))},
        'local-gpa': ('    xor r14d, r14d\n' + call('a0', f'{d + LS:#x}') + put(d, d + F2) + '    mov r14d, 1\n' + call('a1', f'{d + LS:#x}')
                      + '    mov r9, rax\n' + put(d, d + F1) + cr3 + call('a2', f'{d + LS:#x}') + '    mov r10, rax\n'),
        # One jump site (`.sub`) in every phase, so a link kept into a dead block would be taken.
        'local-write': (pge(True) + '    jmp .over\n.sub:\n' + to(LW).format(tag='s') + '    ret\n.over:\n' + loop('w0', 'r8') + inv(d)
                        + loop('w1', 'r9') + cr3 + hand(LW + 0x41) + loop('w2', 'r10')),
        # Drain fix: S (V + LW: `mov esi, 1; jmp T`) on V's page links to T on another page (three calls from one jump site);
        # the peer (the CPU's own at N = 1) rewrites S's immediate: S dies with a link out to T, which stays. The calls after
        # run S's new bytes and T again (r8 = r9 = 3, r11 = 1, r12 = 3).
        'kill-out': ('    jmp .over\n.sub:\n' + to(LW).format(tag='s') + '    ret\n.over:\n' + loop('o0', 'r8') + '    mov r11, rsi\n'
                     + hand(LW + 1) + loop('o1', 'r9') + '    mov r12, rsi\n'),
    }

G = 0x100
F3 = 0xf000                      # `place-global`: V's third frame (`mov eax, 3`)
NP, NP2 = 0xd000, 0xe000         # `invlpg-page`: N (another page of V's 2 MiB region) and its second frame
# `invlpg-large`: linear 2 MiB page LP (table A's PDE 2) maps frame LF1 or LF2 (the images end at 4 MiB); code at LP + LX
LP, LF1, LF2, LX = 0x400000, 0x200000, 0x0, 0x1f1000
LA, LM = LP + (1 << 31), (64, 65)  # perf chunk 19: `large-alias`'s second region (LP's bit); `large-64`/`-65`'s regions
                                   # from LP (64: Control::large_list's length)


LS = 0x100                       # `local-gpa`: S at V + LS (`test r14, r14; jnz T; jmp r13`), T at V + LS + 0x40
LW = 0x200                       # `local-write`: S at V + LW (`jmp T`), T at V + LW + 0x40 (`mov eax, 1; jmp r13`)
FLAGS = P.SYS_D(0) + 0xe000      # `local-write`, `kill-out`: per CPU a ready word, then (+ 0x40) a written word
RELIST = ('pf-relist', 'pf-relist-cross', 'pf-relist-straddle', 'pf-relist-global', 'pf-relist-large')
LINEAR_BUCKETS = 1 << 16          # natemu_abi::execution::cache::LINEAR_BUCKETS
lbucket = lambda page: (page * 0x9e37_79b9_7f4a_7c15 & (1 << 64) - 1) >> 64 - LINEAR_BUCKETS.bit_length() + 1   # cache.rs `lbucket`
# (`-cross` and `-straddle` test a block's second chain only if its two pages' buckets differ.)
assert all(lbucket(P.SYS_D(i) + 0x3000 >> 12) != lbucket(P.SYS_D(i) + 0x4000 >> 12) for i in range(4)) and lbucket(0x1ff) != lbucket(0x200)


def links_memory(name, i, n):
    """The memory perf chunk 8's programs add for CPU i (code shared by every CPU only from CPU 0)."""
    d = P.SYS_D(i)
    code = lambda va, text: {'addr': f'0x{va:x}', 'data': P.asm(text).hex()}
    if name == 'place-global':
        return [{'addr': f'0x{d + F3:x}', 'data': CODE(3).hex()}]
    if name == 'invlpg-page':
        return [code(d + NP, 'mov eax, 1\njmp r13'), code(d + NP2, 'mov eax, 2\njmp r13')]
    if name == 'invlpg-large':
        return ([{'addr': f'0x{P.SYS_T(i, 0) + 0x2000 + 8 * (LP >> 21):x}', 'data': (LF1 | 0x80 | P.LEAF).to_bytes(8, 'little').hex(), 'capture': False}]
                + ([code(LF1 + LX, 'mov eax, 1\njmp r13\ntimes 0x800-($-$$) nop\ndq 0x11'),
                    code(LF2 + LX, 'mov eax, 2\njmp r13\ntimes 0x800-($-$$) nop\ndq 0x22')] if i == 0 else []))
    q = lambda at, values: {'addr': f'0x{at:x}', 'data': b''.join(v.to_bytes(8, 'little') for v in values).hex(), 'capture': False}
    pd, large = P.SYS_T(i, 0) + 0x2000 + 8 * (LP >> 21), LF1 | 0x80 | P.LEAF
    if name in ('pf-large', 'pf-relist-large'):
        return links_memory('invlpg-large', i, n) + [dict(P.zero(d + IDT, 0x1000), capture=False)]
    if name == 'large-alias':
        # LA's GiB (PDPT entry 2) through a page directory of its own at table A + 0x5000.
        t = P.SYS_T(i, 0)
        return links_memory('invlpg-large', i, n) + [q(t + 0x1000 + 8 * (LA >> 30), [(t + 0x5000) | 0x27]), q(t + 0x5000 + 8 * (LA >> 21 & 511), [large])]
    if name == 'large-reval':
        # LP's page table at table A + 0x6000: LP + o -> LF1 + o.
        t = P.SYS_T(i, 0)
        return links_memory('invlpg-large', i, n)[1:] + [q(pd, [(t + 0x6000) | 0x27]), q(t + 0x6000, [(LF1 + (o << 12)) | P.LEAF for o in range(512)])]
    if name in (f'large-{m}' for m in LM):
        return links_memory('invlpg-large', i, n) + [q(pd, [large] * int(name[6:]))]
    if name == 'cross-link':
        return [{'addr': f'0x{d + 0x3f00:x}', 'data': b'\xe9\xf9\x00\x00\x00'.hex()}]
    if name == 'local-gpa':
        s = lambda k: P.asm(f'test r14, r14\njnz $$+0x40\njmp r13\ntimes 0x40-($-$$) nop\nmov eax, {k}\njmp r13')
        return [{'addr': f'0x{d + f + LS:x}', 'data': s(k).hex()} for k, f in ((1, F1), (2, F2))]
    if name == 'local-write':
        s = P.asm('jmp $$+0x40\ntimes 0x40-($-$$) nop\nmov eax, 1\njmp r13')
        return [{'addr': f'0x{d + F1 + LW:x}', 'data': s.hex()}] + ([dict(P.zero(FLAGS, 0x100), capture=False)] if i == 0 else [])
    if name == 'kill-out':
        return ([{'addr': f'0x{d + F1 + LW:x}', 'data': P.asm(f'mov esi, 1\njmp $$+{NP - LW:#x}').hex()}, code(d + NP, 'mov eax, 1\njmp r13')]
                + ([dict(P.zero(FLAGS, 0x100), capture=False)] if i == 0 else []))
    return []

# Perf chunk 10 (reuse inside the resident, natemu only): per CPU, frames RL (and RL2, RLC) and linear aliases RV1 and RV3
# in table A, RV2 in table B, all of the same page offset: a block placed at one alias is copied to another of the same
# frame, rewritten for its RIP (`lea [rel]` and `call` values), never across another frame.
RL, RL2, RLC = 0x9000, 0xa000, 0xc000
PIC_MEET = 0x287f80                # `pic-flush`'s two meeting counters, on CPU 0's data page (SYS_D(0) + 0x7f80): every CPU maps it
# The aliases lie above 4 GiB (below it FEX's guest-RIP moves are the 32-bit form, which reuse refuses), in a 2 MiB region
# HIGH each table maps through three more table pages of its own (its PML4 entry, PDPT and PD at +0x5000, +0x6000, +0x7000).
HIGH = 0x7f12_3440_0000
RV1, RV2, RV3 = HIGH + 0xb000, HIGH + 0xd000, HIGH + 0xf000
RVA = RV1 + 0x10000              # `pic-abs-alias`: a fourth alias of RL
# `l1-pic`, `miss-pic`: RV1's partners in its L1 set at RV1's page offset. The index is hashed (`P.l1_set`), and `rip ^ d`
# shares `rip`'s set when d = x | x << 15: x = 0x1000 and 0x2000 keep the page offset, in the 2 MiB regions HIGH ^ 128 MiB
# and HIGH ^ 256 MiB, whose PDEs name HIGH's page table (`reuse_memory`: RV6 and RV7 use its PTEs of pages 0xa and 0x9).
RV6 = RV1 ^ (0x1000 | 0x1000 << 15)
RV7 = RV1 ^ (0x2000 | 0x2000 << 15)
HIGH_ALIASES = (HIGH ^ 0x1000 << 15, HIGH ^ 0x2000 << 15)
assert len({P.l1_set(RV1), P.l1_set(RV6), P.l1_set(RV7)}) == 1 and all(a & 0x1fffff == 0 and a >> 30 == HIGH >> 30 for a in HIGH_ALIASES)


RX = 0xff7                       # `reuse-cross`: `lea rdx, [rel 0]` at RX, then `mov eax, imm32` across the page end
LIB = lambda k: P.asm(f'mov ebx, {k}\nlea rax, [rel $$]\ncall .n\n.n:\npop rsi\njmp r13')   # rsi = alias + 17
# PIC study stage 3 (module docstring): Y (rsi = alias + YN), X at XO, the trampoline page at RVT.
Y = lambda k: P.asm(f'mov ebx, {k}\nlea rax, [rel $$]\njmp .b\n.b:\ncall .n\n.n:\npop rsi\njmp r13')
YN = len(Y(1)) - len(P.asm('pop rsi\njmp r13'))
XO, RT, RVT = 0x800, 0xe000, HIGH + 0x11000
RVT2, RV5 = RVT + 0x4000, RV3 + 0x4000
# Z (`pic-xm`) at ZO, X2 (`jmp` Z) at X2O, W (`pic-pfault`) at WO of RL; RT + 0x200 `jmp` Z at RV1; PF_VA's PTE zero.
ZO, X2O, WO, PF_VA = 0x400, 0xc00, 0x600, HIGH + 0x1ff000
Z = P.asm('movaps xmm2, xmm0\ndivss xmm2, xmm1\nmov ebx, 5\nlea rax, [rel $$]\njmp r13')
W_HEAD = f'mov ebx, 7\nlea rax, [rel $$]\njmp .b\n.b:\nmov ecx, 1\nmov rdx, {PF_VA:#x}\n'
W = P.asm(W_HEAD + 'mov rdx, [rdx]\njmp r13')
W_FAULT = WO + len(P.asm(W_HEAD))
REPO, DST = 0x700, 0x7c00         # `pic-rep`: R at REPO of RL, its destination at d + DST
R = lambda d: P.asm(f'mov ecx, 0x40\nlea rsi, [rel $$]\nmov rdi, {d + DST:#x}\nrep movsb\nmov ebx, 9\njmp r13')
REO = 0xb00                       # `pic-repexit`: RE at REO of RL, its destination at d + 0x7d00
RE = P.asm('rep movsb\nmov ebx, 13\njmp r13')
XFLAGS = P.SYS_D(0) + 0x7800     # `pic-xwrite`: per CPU a ready word, then (+ 0x40) a written word
JMP = lambda at, to: b'\xe9' + (to - at - 5).to_bytes(4, 'little', signed=True)
PIC = ('pic-two', 'pic-fork', 'pic-invlpg', 'pic-write', 'pic-abs', 'pic-abs-alias', 'pic-pge', 'pic-gmap', 'pic-ctx', 'pic-twosrc', 'pic-cow',
       'pic-twoframe', 'pic-xm', 'pic-flush', 'pic-write2', 'pic-pfault', 'pic-xwrite', 'pic-user', 'pic-rep', 'pic-repexit', 'pic-again', 'pic-cross', 'pic-now',
       'pic-global-nonpoison', 'l1-pic', 'miss-pic', 'indirect-sites')
# Indirect sites (`indirect-sites`; it was indirect plan step 1's test, kept for its values): a library page IL (RL's frame) at RV1, RV3 and RV5 of table A and RV2 of table B,
# the trampoline page RT at RVT and RVT2. IL: a loop of 256 rounds through three jump sites (`jmp rax`) of 1, 4 and 64
# targets and three call sites (`call rax`) of as many, a position-independent table each (`movsxd; add`); each target adds
# its number + 1 to a sum and sets its bit (jumps: `jmp r11` back), then rbx = the jump sum | the call sum << 32, rdi = the
# AND of the two masks, rax = the alias; IFO: `lea rax, [rel $$]; ret`. RT + 0x300: `call` the alias's IFO (a direct call
# out of the page: from shared code a checked link that is a call), then `jmp r13`.
IFO = 0xf00
IL_SUM = 256 + 64 * 10 + 4 * (64 * 65 // 2)


def il_page():
    jt = ''.join(f'\n.t{k}:\n    add rbx, {k + 1}\n    bts rdi, {k}\n    jmp r11' for k in range(64))
    ct = ''.join(f'\n.f{k}:\n    add rsi, {k + 1}\n    bts rbp, {k}\n    ret' for k in range(64))
    site = lambda idx, table, tail: (f'    {idx}\n    movsxd rax, dword [rdx + rax * 4 + {table} - .tabs]\n    add rax, rdx\n'
                                     f'    lea rdx, [rel .tabs]\n{tail}')
    jump = lambda idx, k: site(idx, '.jt', f'    lea r11, [rel .j{k}]\n    jmp rax\n.j{k}:\n    lea rdx, [rel .tabs]\n')
    callsite = lambda idx: site(idx, '.ct', '    call rax\n    lea rdx, [rel .tabs]\n')
    idx = ('xor eax, eax', 'mov eax, ecx\n    and eax, 3', 'mov eax, ecx\n    and eax, 63')
    code = ('    xor ebx, ebx\n    xor esi, esi\n    xor edi, edi\n    xor ebp, ebp\n    xor ecx, ecx\n    lea rdx, [rel .tabs]\n.loop:\n'
            + ''.join(jump(x, k) for k, x in enumerate(idx)) + ''.join(callsite(x) for x in idx)
            + '    inc ecx\n    cmp ecx, 256\n    jne .loop\n    shl rsi, 32\n    or rbx, rsi\n    and rdi, rbp\n    lea rax, [rel $$]\n'
            '    jmp r13\n    align 4\n.tabs:\n.jt:\n' + ''.join(f'    dd .t{k} - .tabs\n' for k in range(64))
            + '.ct:\n' + ''.join(f'    dd .f{k} - .tabs\n' for k in range(64)) + jt + ct + '\n')
    page = bytearray(0x1000)
    lib = P.asm(code)
    assert len(lib) <= IFO, len(lib)
    page[:len(lib)] = lib
    f = P.asm('lea rax, [rel $$]\nret')
    page[IFO:IFO + len(f)] = f
    return page


# Split-check plan step A (module docstring): PB at offset 0 of RL; the bytes it stores (8 at d + PB_8, 16 at d + PB_16).
PROBE = ('probe-copy', 'probe-share')
PB_8, PB_16 = 0x5ffc, 0x7ff8
PB = lambda d: P.asm(f'mov ebx, 11\nlea rax, [rel $$]\nmov rdi, {d + PB_8:#x}\nmov [rdi], rax\nmovq xmm0, rax\nmovq xmm1, rbx\n'
                     f'punpcklqdq xmm0, xmm1\nmov rdi, {d + PB_16:#x}\nmovups [rdi], xmm0\njmp r13')


# Cross-vCPU reuse programs (module docstring). RLD: a frame of RL's bytes; PW, PWE: `pool-wrap`'s chain page and its end page.
POOL = ('pool-peer', 'pool-frame', 'pool-smc', 'pool-ctx', 'pool-cross', 'pool-wrap', 'pool-fence', 'pool-race')
RACE = 20000                      # `pool-race`: rounds of a write to the neighbour's page and a call of the own alias
RLD, PW, PWE = 0xd000, 0xd000, 0xe000
POOL_X = 0xffa                   # `pool-cross`: `mov rax, imm64` at POOL_X of RL (not PX: the page programs' constants), its immediate's last four bytes on RL2's (or RLC's) first
PW_BLOCKS = 1024                  # `inc ebx; jz $+2` (four bytes, two instructions, one block) per entry of the chain page


PFLAGS = P.SYS_D(0) + 0x7800     # `pool-smc`: per CPU a ready word, then (+ 0x40) a written word (as `pic-xwrite`)


def flush_text(d):
    """A DR7 write with an instruction breakpoint at an address never run, then cleared: the cache is flushed."""
    return f'    mov rax, {d + 0x7f00:#x}\n    mov dr0, rax\n    mov eax, 1\n    mov dr7, rax\n    xor eax, eax\n    mov dr7, rax\n'


def pool_bodies(i, n=1):
    d, j = P.SYS_D(i), (i + 1) % n
    cr3 = lambda t: f'    mov rax, {{{t}:#x}}\n    mov cr3, rax\n'
    save = lambda *regs: ''.join(f'    mov {r}, {s}\n' for r, s in regs)
    flush = flush_text(d)
    mx = lambda m: f'    ldmxcsr [{d + RL + 0x800 + 4 * m:#x}]\n'
    out = {
        # RV1 compiled (and published), flushed: RV2 (table B, the same offset and bytes) comes from the pool.
        'pool-peer': (call('p0', f'{RV1:#x}') + save(('r8', 'rax'), ('r9', 'rsi')) + flush + cr3('tb') + call('p1', f'{RV2:#x}')
                      + save(('r10', 'rax'), ('r12', 'rsi')) + cr3('ta')),
        # Another frame of the same bytes (the own hint is by frame): by content.
        'pool-frame': (call('f0', f'{RV1:#x}') + save(('r8', 'rax')) + call('f1', f'{RV3:#x}') + save(('r10', 'rax'), ('r12', 'rsi'))),
        # RV1, flush, RV3 from the pool (rbx 1); a peer rewrites the page (`mov ebx, 3`): the copy dies, the new bytes run; then
        # byte 4 (past the key's lead) changed on the own page, flush, RV1: found, refused for its bytes, compiled (0x1000003).
        'pool-smc': (call('s0', f'{RV1:#x}') + save(('r8', 'rbx')) + flush + call('s1', f'{RV3:#x}') + save(('r9', 'rbx'))
                     + f'    mov qword [{PFLAGS + 8 * i:#x}], 1\n.h1:\n    pause\n    cmp qword [{PFLAGS + 8 * j:#x}], 1\n    jne .h1\n'
                     f'    mov byte [{P.SYS_D(j) + RL + 1:#x}], 3\n    mov qword [{PFLAGS + 0x40 + 8 * j:#x}], 1\n'
                     f'.h2:\n    pause\n    cmp qword [{PFLAGS + 0x40 + 8 * i:#x}], 1\n    jne .h2\n    xor eax, eax\n    cpuid\n'
                     + call('s2', f'{RV3:#x}') + save(('r10', 'rbx')) + flush + f'    mov byte [{d + RL + 4:#x}], 1\n'
                     + call('s3', f'{RV1:#x}') + save(('r12', 'rbx'))),
        # `divss` by zero compiled masked, flushed, run unmasked: #XM (not the other context's entry), then masked again.
        'pool-ctx': ('    mov rax, cr4\n    or rax, 0x600\n    mov cr4, rax\n' + ctx_idt(d) + '    xor r14d, r14d\n    xor r15d, r15d\n'
                     '    mov eax, 0x3f800000\n    movd xmm0, eax\n    xorps xmm1, xmm1\n' + mx(0) + call('z0', f'{RV1 + ZO:#x}')
                     + save(('r8', 'rbx')) + flush + mx(3) + '    xor ebx, ebx\n' + call('z1', f'{RV3 + ZO:#x}')
                     + save(('r9', 'r15'), ('r10', 'rbx')) + mx(0) + call('z2', f'{RV3 + ZO:#x}') + save(('r12', 'rbx'))
                     # CR0.TS: the same bytes under another context again (SSE gated: #NM, the handler counts it in r14).
                     + '    xor r14d, r14d\n    mov rax, cr0\n    bts rax, 3\n    mov cr0, rax\n' + call('z3', f'{RV3 + ZO:#x}')
                     + save(('rdi', 'r14')) + '    clts\n' + call('z4', f'{RV3 + ZO:#x}') + save(('rbp', 'rbx'))
                     + '    jmp .end\n' + CTX_HANDLERS + '.end:\n'),
        # A block crossing into a second page (`mov rax, imm64` at POOL_X: its last four immediate bytes and the `jmp r13` on the next
        # page; it starts more than four bytes before the page's end, so its key's lead bytes are on the first page). RV1's
        # block, flush, RV2 in table A (the second frame the same): from the pool; RV2 in table B (its second frame RLC):
        # refused for its bytes, compiled.
        'pool-cross': (call('x0', f'{RV1 + POOL_X:#x}') + save(('r8', 'rax')) + flush + call('x1', f'{RV2 + POOL_X:#x}')
                       + save(('r10', 'rax')) + cr3('tb') + call('x2', f'{RV2 + POOL_X:#x}') + save(('r14', 'rax')) + cr3('ta')),
        # A chain of PW_BLOCKS blocks run three times with a flush between: a tiny ring wraps (a pool of 64 KiB against some
        # 300 KiB of entries), every CPU running the same bytes meanwhile.
        'pool-wrap': ('    jmp .over\n.run:\n    xor ebx, ebx\n    lea r13, [rel .back]\n' + f'    mov rax, {HIGH:#x}\n    jmp rax\n.back:\n    ret\n.over:\n'
                      + '    call .run\n    mov r8, rbx\n' + flush + '    call .run\n    mov r9, rbx\n' + flush + '    call .run\n    mov r10, rbx\n'),
        # RV1 compiled, flush, an instruction breakpoint on `pop rsi` (LIB + 17) of RV3 armed: not served from the pool (the
        # cache would have it as one block), the block is cut there and the #DB taken once (r14).
        'pool-fence': (ctx_idt(d, (1,)) + '    xor r14d, r14d\n' + call('b0', f'{RV1:#x}') + save(('r8', 'rax')) + flush
                       + f'    mov rax, {RV3 + 17:#x}\n    mov dr0, rax\n    mov eax, 1\n    mov dr7, rax\n' + call('b1', f'{RV3:#x}')
                       + save(('r9', 'rax'), ('r10', 'rsi'), ('r12', 'r14')) + '    xor eax, eax\n    mov dr7, rax\n'
                       + '    jmp .end\n.h1:\n    inc r14\n    or dword [rsp+16], 0x10000\n    iretq\n.end:\n'),
        # Every CPU stores 1 or 3 into byte 1 of its neighbour's frame (`mov ebx, k`) and calls its own alias, RACE times: the
        # stores kill the block, so each call asks the pool (its entries for both values), and a store lands now and then between
        # the mark of a lookup and the block's placement, which `kept` must catch (the CPUID before each call enters the resident, which takes the posted invalidations). Then the neighbour's final value 7 is stored
        # (after both are done, so the last store is not before a placement) and the own alias, with no flush, must run it.
        'pool-race': (f'    mov qword [{PFLAGS + 8 * i:#x}], 1\n' + ''.join(f'.b{k}:\n    pause\n    cmp qword [{PFLAGS + 8 * k:#x}], 1\n    jne .b{k}\n' for k in range(n))
                      + f'    mov r9d, {RACE}\n.l:\n    mov eax, r9d\n    and eax, 1\n    lea eax, [rax*2+1]\n    mov [{P.SYS_D(j) + RL + 1:#x}], al\n'
                      + '    xor eax, eax\n    cpuid\n' + call('w0', f'{RV1:#x}') + '    dec r9d\n    jnz .l\n'
                      + f'    mov qword [{PFLAGS + 0x80 + 8 * i:#x}], 1\n.r1:\n    pause\n    cmp qword [{PFLAGS + 0x80 + 8 * j:#x}], 1\n    jne .r1\n'
                      f'.r1b:\n    pause\n    cmp qword [{PFLAGS + 0x80 + 8 * ((i - 1) % n):#x}], 1\n    jne .r1b\n'
                      f'    mov byte [{P.SYS_D(j) + RL + 1:#x}], 7\n    mov qword [{PFLAGS + 0xc0 + 8 * j:#x}], 1\n'
                      f'.r2:\n    pause\n    cmp qword [{PFLAGS + 0xc0 + 8 * i:#x}], 1\n    jne .r2\n    xor eax, eax\n    cpuid\n'
                      + call('w1', f'{RV1:#x}') + save(('r8', 'rbx'))),
    }
    return out


def reuse_bodies(i, n=1):
    d = P.SYS_D(i)
    put_b = lambda va, frame: f'    mov rax, {frame | P.LEAF:#x}\n    mov [{high_leaf(i, 1, va):#x}], rax\n'
    cr3 = lambda t: f'    mov rax, {{{t}:#x}}\n    mov cr3, rax\n'
    save = lambda *regs: ''.join(f'    mov {r}, {s}\n' for r, s in regs)
    return {
        # A library frame at RV1 (A) and RV2 (B): RV2's blocks are copies of RV1's, with their own RIP's values.
        'reuse-alias': (call('r0', f'{RV1:#x}') + save(('r8', 'rax'), ('r9', 'rsi')) + cr3('tb') + call('r1', f'{RV2:#x}')
                        + save(('r10', 'rax'), ('r12', 'rsi')) + cr3('ta')),
        # The frame written after a copy (through its identity address): the copy dies with its template, and a third
        # alias placed after the write is not copied from either.
        'reuse-write': (call('w0', f'{RV1:#x}') + save(('r8', 'rbx')) + cr3('tb') + call('w1', f'{RV2:#x}') + save(('r9', 'rbx'))
                        + cr3('ta') + f'    mov byte [{d + RL + 1:#x}], 2\n' + call('w2', f'{RV3:#x}') + save(('r10', 'rbx'), ('r12', 'rax'))
                        + cr3('tb') + call('w3', f'{RV2:#x}') + save(('r14', 'rbx')) + cr3('ta')),
        # One alias remapped (B's RV2 to frame RL2, `mov ebx, 2`, with INVLPG): its block is not copied from RL's.
        'reuse-remap': (call('m0', f'{RV1:#x}') + save(('r8', 'rbx')) + cr3('tb') + call('m1', f'{RV2:#x}') + save(('r9', 'rbx'))
                        + put_b(RV2, d + RL2) + f'    mov rax, {RV2:#x}\n    invlpg [rax]\n' + call('m2', f'{RV2:#x}')
                        + save(('r10', 'rbx'), ('r12', 'rax')) + cr3('ta')),
        # A block crossing into a second page: RV1 and RV2 in A map RL then RL2 (`imm32` 0x100), RV2 in B RL then RLC
        # (0x200): A's RV2 block is a copy of RV1's, B's is not (its second frame differs).
        'reuse-cross': (call('x0', f'{RV1 + RX:#x}') + save(('r8', 'rax'), ('r9', 'rdx')) + call('x1', f'{RV2 + RX:#x}')
                        + save(('r10', 'rax'), ('r12', 'rdx')) + cr3('tb') + call('x2', f'{RV2 + RX:#x}') + save(('r14', 'rax'), ('r15', 'rdx'))
                        + cr3('ta')),
        'pic-abs-alias': (call('p5', f'{RV5:#x}') + call('p1a', f'{RV1:#x}') + call('p1b', f'{RV1:#x}') + save(('r8', 'rax'))
                          + call('p3', f'{RV3:#x}') + save(('r9', 'rax')) + call('p7', f'{RVA:#x}')),
        **pic_bodies(i, n),
        **probe_bodies(i),
    }


def probe_bodies(i):
    """Split-check plan step A's programs (module docstring)."""
    d = P.SYS_D(i)
    cr3 = lambda t: f'    mov rax, {{{t}:#x}}\n    mov cr3, rax\n'
    clear = f'    xor eax, eax\n    mov [{d + PB_8:#x}], rax\n    mov [{d + PB_16:#x}], rax\n    mov [{d + PB_16 + 8:#x}], rax\n'
    read = lambda a, b, c: f'    mov {a}, [{d + PB_8:#x}]\n    mov {b}, [{d + PB_16:#x}]\n    mov {c}, [{d + PB_16 + 8:#x}]\n'
    sse = '    mov rax, cr4\n    or rax, 0x600\n    mov cr4, rax\n'
    calls = lambda tag, to: ''.join(clear + call(f'{tag}{r}', f'{to:#x}') for r in range(3))
    return {
        'probe-copy': sse + clear + call('b0', f'{RV1:#x}') + read('r8', 'r9', 'r10') + cr3('tb') + calls('b1', RV2) + read('r12', 'r14', 'r15') + cr3('ta'),
        'probe-share': sse + clear + call('s0', f'{RV1:#x}') + read('r8', 'r9', 'r10') + calls('s1', RV3) + read('r12', 'r14', 'r15'),
    }


def pic_bodies(i, n=1):
    """PIC study stage 3's programs (module docstring)."""
    d, j = P.SYS_D(i), (i + 1) % n
    put_a = lambda va, frame, g=0: f'    mov rax, {frame | P.LEAF | g:#x}\n    mov [{high_leaf(i, 0, va):#x}], rax\n'
    cr3 = lambda t: f'    mov rax, {{{t}:#x}}\n    mov cr3, rax\n'
    save = lambda *regs: ''.join(f'    mov {r}, {s}\n' for r, s in regs)
    pge = lambda on: f'    mov rax, cr4\n    {"bts" if on else "btr"} rax, 7\n    mov cr4, rax\n'
    calls = lambda tag, to, k=3: ''.join(call(f'{tag}{r}', f'{to:#x}') for r in range(k))
    mx = lambda m: f'    ldmxcsr [{d + RT + 0x800 + 4 * m:#x}]\n'
    two = lambda t: (call(f'{t}0', f'{RV1:#x}') + calls(f'{t}1', RV3) + save(('r8', 'rax'), ('r9', 'rsi')) + calls(f'{t}2', RVT)
                     + save(('r10', 'rax')) + calls(f'{t}3', RVT + 0x100) + save(('r12', 'rax'), ('r14', 'rsi')) + calls(f'{t}4', RV1)
                     + save(('r15', 'rbx')))
    meet = lambda at, tag: f'    lock inc qword [{at:#x}]\n.{tag}:\n    cmp qword [{at:#x}], {n}\n    jb .{tag}\n'
    twosrc = lambda t, ra, rb: (call(f'{t}0', f'{RV3:#x}') + call(f'{t}1', f'{RV1:#x}') + call(f'{t}2', f'{RVT:#x}')
                                + ''.join(call(f'{t}3{r}', f'{RVT:#x}') + save((ra, 'rax')) + call(f'{t}4{r}', f'{RVT2:#x}') + save((rb, 'rax'))
                                          for r in range(3)))
    out = {
        'pic-two': two('t'),
        # (#GP and #PF resume at the call's return label: a forged slot's addresses fault.)
        'pic-again': (again_idt(d) + two('a') + two('t') + '    jmp .end\n.h13:\n.h14:\n    add rsp, 8\n    mov [rsp], r13\n    iretq\n'
                      '.end:\n'),
        'pic-fork': (call('f0', f'{RV3:#x}') + calls('f1', RV1) + save(('r8', 'rax')) + cr3('tb') + calls('f2', RV1)
                     + save(('r9', 'rax'), ('r10', 'rsi')) + cr3('ta')),
        'pic-invlpg': (call('i0', f'{RV1:#x}') + calls('i1', RV3) + save(('r8', 'rbx')) + put_a(RV3, d + RL2)
                       + f'    mov rax, {RV3:#x}\n    invlpg [rax]\n' + calls('i2', RV3) + save(('r9', 'rbx'), ('r12', 'rax'))
                       + calls('i3', RV1) + save(('r10', 'rbx'))),
        'pic-write': (call('w0', f'{RV1:#x}') + calls('w1', RV3) + calls('w2', RV1) + save(('r8', 'rbx'))
                      + f'    mov byte [{d + RL + 1:#x}], 3\n' + calls('w3', RV3) + save(('r9', 'rbx')) + calls('w4', RV1)
                      + save(('r10', 'rbx'))),
        'pic-abs': (call('a0', f'{RV3:#x}') + call('a1', f'{RV1:#x}') + calls('a2', RV1 + XO) + save(('r8', 'rax'), ('r9', 'rsi'))
                    + cr3('tb') + calls('a3', RV2 + XO) + save(('r10', 'rax'), ('r12', 'rsi')) + cr3('ta')),
        'pic-pge': (call('p0', f'{RV1:#x}') + calls('p1', RV3) + calls('p2', RVT) + pge(False) + pge(True) + calls('p3', RVT)
                    + save(('r8', 'rax'), ('r9', 'rsi')) + pge(False) + calls('p4', RVT + 0x100) + save(('r10', 'rax'))),
        'pic-gmap': (pge(True) + call('g0', f'{RV1:#x}') + calls('g1', RV3) + save(('r8', 'rax')) + put_a(RV3, d + RL, 0x100)
                     + f'    mov rax, {RV3:#x}\n    invlpg [rax]\n' + calls('g2', RV3) + save(('r9', 'rax'), ('r10', 'rsi'))
                     + pge(False)),
        'pic-ctx': ('    mov rax, cr4\n    or rax, 0x600\n    mov cr4, rax\n' + mx(0) + call('c0', f'{RV3:#x}') + call('c1', f'{RV1:#x}')
                    + calls('c2', RV1 + XO) + ''.join(mx(m) + call(f'c3{m}', f'{RV1:#x}') for m in range(1, 5)) + mx(0)
                    + calls('c4', RV1 + XO) + save(('r8', 'rax'), ('r9', 'rsi'))),
        'pic-twosrc': (call('s0', f'{RV3:#x}') + call('s1', f'{RV1:#x}') + call('s2', f'{RVT:#x}')
                       + ''.join(call(f's3{r}', f'{RVT:#x}') + save(('r8', 'rax')) + call(f's4{r}', f'{RVT2:#x}') + save(('r9', 'rax'))
                                 for r in range(3))),
        'pic-cow': (call('o0', f'{RV1:#x}') + calls('o1', RV3) + cr3('tb') + calls('o2', RV1) + save(('r8', 'rbx'), ('r9', 'rax'))
                    + cr3('ta') + call('o3', f'{RV1:#x}') + save(('r10', 'rbx')) + call('o4', f'{RV3:#x}') + save(('r12', 'rbx'))),
        'pic-twoframe': (call('s0', f'{RV3:#x}') + call('s1', f'{RV1:#x}') + call('s2', f'{RVT:#x}')
                         + ''.join(call(f's3{r}', f'{RVT:#x}') + save(('r8', 'rax'), ('r10', 'rbx')) + call(f's4{r}', f'{RVT2:#x}')
                                   + save(('r9', 'rax'), ('r12', 'rbx')) for r in range(3))),
        'pic-xm': ('    mov rax, cr4\n    or rax, 0x600\n    mov cr4, rax\n' + ctx_idt(d) + '    xor r14d, r14d\n    xor r15d, r15d\n'
                   '    mov eax, 0x3f800000\n    movd xmm0, eax\n    xorps xmm1, xmm1\n' + mx(0) + call('z0', f'{RV3 + ZO:#x}')
                   + call('z1', f'{RV1 + ZO:#x}') + calls('z2', RV1 + X2O) + call('z3', f'{RVT + 0x200:#x}') + calls('z4', RVT2 + 0x200)
                   + calls('z5', RVT + 0x200, 2) + save(('r8', 'rbx')) + ''.join(mx(m) + call(f'z6{m}', f'{RV1 + ZO:#x}') for m in range(1, 5))
                   + mx(3) + '    xor ebx, ebx\n' + call('z7', f'{RV1 + X2O:#x}') + call('z8', f'{RVT2 + 0x200:#x}') + call('z9', f'{RVT + 0x200:#x}')
                   + save(('r9', 'r15'), ('r10', 'rbx')) + mx(0) + call('za', f'{RV1 + X2O:#x}') + save(('r12', 'rbx'))
                   + call('zb', f'{RVT2 + 0x200:#x}') + save(('rdi', 'rax')) + '    jmp .end\n' + CTX_HANDLERS + '.end:\n'),
        # (U7: every CPU's DR7 writes flush the one store of all CPUs. The CPUs meet before and after them (two counters
        # on CPU 0's data page, which every CPU maps), so no CPU's flush lands in another's `twosrc`: a flush in the
        # middle of one, between its calls of RV3 and RV1, made the next placements' order and so the links' forms
        # differ, a local link becoming checked.)
        'pic-flush': (twosrc('s', 'r10', 'r12') + meet(PIC_MEET, 'm1')
                      + f'    mov rax, {d + 0x7f00:#x}\n    mov dr0, rax\n    mov eax, 1\n    mov dr7, rax\n'
                      '    xor eax, eax\n    mov dr7, rax\n' + meet(PIC_MEET + 8, 'm2') + twosrc('u', 'r8', 'r9')),
        'pic-write2': (calls('v0', RVT + 0x100, 2) + call('v1', f'{RV3:#x}') + call('v2', f'{RVT + 0x100:#x}') + save(('r8', 'rbx'))
                       + f'    mov byte [{d + RL + 1:#x}], 3\n' + call('v3', f'{RVT + 0x100:#x}') + save(('r9', 'rbx'))
                       + call('v4', f'{RV3:#x}') + save(('r10', 'rbx'))),
        'pic-pfault': (adv_idt(d) + call('q0', f'{RV1 + WO:#x}') + calls('q1', RV3 + WO) + save(('r8', 'rdi'), ('r9', 'r15'), ('r10', 'r14'))
                       + calls('q2', RV1 + WO, 2) + save(('r12', 'rdi')) + '    jmp .end\n'
                       + '.h:\n    pop r14\n    mov r15, cr2\n    mov rdi, [rsp]\n    mov [rsp], r13\n    iretq\n.end:\n'),
        'pic-xwrite': (call('x0', f'{RV1:#x}') + calls('x1', RV3) + calls('x2', RV1, 2) + save(('r8', 'rbx'))
                       + f'    mov qword [{XFLAGS + 8 * i:#x}], 1\n.h1:\n    pause\n    cmp qword [{XFLAGS + 8 * j:#x}], 1\n    jne .h1\n'
                       f'    mov byte [{P.SYS_D(j) + RL + 1:#x}], 3\n    mov qword [{XFLAGS + 0x40 + 8 * j:#x}], 1\n'
                       f'.h2:\n    pause\n    cmp qword [{XFLAGS + 0x40 + 8 * i:#x}], 1\n    jne .h2\n    xor eax, eax\n    cpuid\n'
                       + calls('x3', RV3) + save(('r9', 'rbx')) + calls('x4', RV1, 2) + save(('r10', 'rbx'))),
    }
    out['pic-rep'] = (call('e0', f'{RV1 + REPO:#x}') + calls('e1', RV3 + REPO) + save(('r8', 'rcx'), ('r9', 'rdi'), ('r10', 'rbx'))
                      + calls('e2', RV1 + REPO, 2) + save(('r12', 'rdi')))
    rep = lambda tag, va, n: (f'    mov ecx, {n}\n    mov rsi, {RV1:#x}\n    mov rdi, {d + 0x7d00:#x}\n' + call(tag, f'{va:#x}'))
    out['pic-repexit'] = (call('n0', f'{RV5 + REO + 2:#x}') + rep('n1', RV1 + REO, 0) + rep('n2', RV3 + REO, 0) + rep('n3', RV3 + REO, 0)
                          + rep('n4', RV5 + REO, 1) + save(('r8', 'rbx'), ('r9', 'rcx'), ('r10', 'rdi')) + rep('n5', RV5 + REO, 1)
                          + save(('r12', 'rdi')))
    inv = lambda va: f'    mov rax, {va:#x}\n    invlpg [rax]\n'
    leaf0 = lambda va: f'    xor eax, eax\n    mov [{high_leaf(i, 0, va):#x}], rax\n'
    out['pic-cross'] = (call('k0', f'{RV1 + RX:#x}') + save(('r8', 'rax')) + calls('k1', RV3 + RX) + save(('r9', 'rax'), ('r10', 'rdx'))
                        + put_a(RV3 + 0x1000, d + RLC) + inv(RV3 + 0x1000) + calls('k2', RV3 + RX, 2) + save(('r12', 'rax'), ('r14', 'rdx'))
                        + leaf0(RV3 + 0x1000) + inv(RV3 + 0x1000) + put_a(RV3 + 0x1000, d + RL2) + inv(RV3 + 0x1000)
                        + calls('k3', RV3 + RX, 2) + save(('r15', 'rax')) + call('k4', f'{RV1 + RX:#x}') + save(('rbx', 'rax')))
    out['pic-now'] = (call('h0', f'{RV3:#x}') + call('h1', f'{RV1 + XO:#x}') + calls('h2', RV3 + XO) + save(('r8', 'rax'), ('r9', 'rsi'))
                      + f'    mov byte [{d + RL + 1:#x}], 3\n' + call('h3', f'{RV3 + XO:#x}') + save(('r10', 'rbx'))
                      + call('h4', f'{RV1 + XO:#x}') + save(('r12', 'rbx')))
    out['pic-user'] = out['pic-two']
    out['indirect-sites'] = (call('n0', f'{RV1:#x}') + calls('n1', RV3) + save(('r8', 'rbx'), ('r9', 'rdi')) + calls('n2', RVT)
                             + calls('n3', RVT2) + save(('r10', 'rax')) + calls('n4', RVT + 0x300) + save(('r12', 'rax'))
                             + calls('n5', RVT2 + 0x300) + save(('r14', 'rax')) + cr3('tb') + calls('n6', RV2)
                             + save(('r15', 'rbx')) + '    and r9, rdi\n' + cr3('ta'))
    out['miss-pic'] = (call('p0', f'{RV1:#x}') + save(('r8', 'rax'), ('r9', 'rsi')) + call('p1', f'{RV6:#x}') + save(('r10', 'rax')) + call('p2', f'{RV7:#x}') + save(('r12', 'rax'))
                       + call('p3', f'{RV1:#x}') + call('p4', f'{RV6:#x}') + save(('r14', 'rax'), ('r15', 'rsi')))
    out['pic-global-nonpoison'] = (pge(True)
                                   + '    xor ecx, ecx\n' + call('np0', f'{RV1 + 0x400:#x}') + call('np1', f'{RV3 + 0x400:#x}')
                                   + '    xor ecx, ecx\n' + call('np2', f'{RV1 + 0x800:#x}') + call('np3', f'{RV3 + 0x800:#x}')
                                   + put_a(RV3, d + RL, 0x100)
                                   + '    mov ecx, 1\n' + call('np4', f'{RV3 + 0x400:#x}') + save(('r8', 'rax'), ('r10', 'rbx'))
                                   + put_a(RV3, d + RL, 0) + inv(RV3)
                                   + '    mov ecx, 1\n' + call('np5', f'{RV3 + 0x800:#x}') + save(('r9', 'rax'), ('r12', 'rbx'))
                                   + pge(False))
    return out


# Page-currency chunk 0 (module docstring): X, Y, Z at V + 0, 0x100, 0x200 (every frame holds `mov eax, k; jmp r13` at each: F1's
# 1, 0x11, 0x21, F2's 2, 0x12, 0x22). `page-large-edge`: linear 2 MiB page LP over guest-physical 0, X at gpa 0x30000, Y in the legacy hole.
PAGE_PROGRAMS = ('page-share', 'page-check-keep', 'page-large-edge')
PGX, PY, PZ = 0, 0x100, 0x200
PEDGE_X, PEDGE_Y = 0x30000, 0xa1000


def page_bodies(i):
    d = P.SYS_D(i)
    leaf = P.sys_leaf(i, 0, d)
    put = lambda frame, bits=P.LEAF: f'    mov rax, {frame | bits:#x}\n    mov [{leaf:#x}], rax\n'
    cr3 = lambda t: f'    mov rax, {{{t}:#x}}\n    mov cr3, rax\n'
    inv = '    mov rax, {V:#x}\n    invlpg [rax]\n'
    at = lambda off: f'{{V:#x}}+{off:#x}'
    save = lambda reg: f'    mov {reg}, rax\n'
    pde = P.SYS_T(i, 0) + 0x2000 + 8 * (LP >> 21)
    return {
        'page-share': (adv_idt(d) + '    xor edi, edi\n'
                       # (a) three epochs: A, B, A
                       + call('a0', at(PGX)) + save('r8') + call('a1', at(PY)) + save('r9')
                       + cr3('tb') + call('b0', at(PGX)) + save('r10') + call('b1', at(PY)) + save('r12')
                       + cr3('ta') + call('c0', at(PGX)) + save('r14') + call('c1', at(PY)) + save('r15')
                       # (b) a fresh epoch of A: X, then Y on the page X recorded; V -> F2 and INVLPG V: Y runs F2's bytes
                       + cr3('ta') + call('d0', at(PGX)) + call('d1', at(PY)) + put(d + F2) + inv + call('d2', at(PY)) + save('rbx')
                       # (c) V not present, a load faults, the handler maps F1 again with no INVLPG: Y runs F1's bytes
                       + cr3('ta') + call('e0', at(PY)) + put(d + F1, P.LEAF & ~1) + f'    mov rsi, [{d:#x}]\n' + call('e1', at(PY)) + save('rbp')
                       + '    jmp .end\n.h:\n' + put(d + F1) + '    inc rdi\n    add rsp, 8\n    iretq\n.end:\n'),
        # X recorded under F1, V -> F2 with no INVLPG, Y and Z placed on V (new blocks, so each walks V).
        'page-check-keep': call('k0', at(PGX)) + save('r8') + put(d + F2) + call('k1', at(PY)) + save('r9') + call('k2', at(PZ)) + save('r10'),
        # The 2 MiB leaf over gpa 0 (the legacy hole inside it), X below the hole runs, Y in the hole is not RAM.
        'page-large-edge': (f'    mov rax, {0x80 | P.LEAF:#x}\n    mov [{pde:#x}], rax\n'
                            + call('x0', f'{LP + PEDGE_X:#x}') + save('r8') + call('x1', f'{LP + PEDGE_Y:#x}') + save('r9')),
    }


def page_memory(name, i):
    """The code of `page_bodies`' programs beyond what `program` gives every CPU (the frames' code at 0 is there already)."""
    d = P.SYS_D(i)
    code = lambda at, k: {'addr': f'0x{at:x}', 'data': CODE(k).hex(), 'capture': False}
    if name == 'page-large-edge':
        return [code(PEDGE_X, 1)] if i == 0 else []
    out = [code(d + F1 + PY, 0x11), code(d + F2 + PY, 0x12), code(d + F1 + PZ, 0x21), code(d + F2 + PZ, 0x22)]
    return out + ([dict(P.zero(d + IDT, 0x1000), capture=False)] if name == 'page-share' else [])


# The registers (natemu only: after a #PF QEMU keeps V's TLB entry, so its Y in phase (c) runs F2's bytes: `pf-remap`'s reason).
PAGE_VALUES = {
    'page-share': {'r8': {1}, 'r9': {0x11}, 'r10': {2}, 'r12': {0x12}, 'r14': {1}, 'r15': {0x11}, 'rbx': {0x12}, 'rbp': {0x11}, 'rdi': {1}},
    'page-check-keep': {'r8': {1}, 'r9': {0x12}, 'r10': {0x22}},
    'page-large-edge': {'r8': {1}, 'r9': {0}},
}


# Regions (`regions`, natemu only; module docstring). The program's blocks (the 4096 of RG = 2 pages, the tail and the glue)
# take 462 KiB of code with their hot copies, 272 KiB at block size 1 (system case `k1-regions`, M3, November 26: `k1.used[0]`
# less the head with everything in region 0). The store hands code out in chunks of STORE_CHUNK, one CPU's at a time
# (`cache::claim_code_chunk`; a CPU claims its next one when a block no longer fits its own): each CPU's program, more
# than one chunk and at most two, takes exactly two whichever CPU claims first. A region's test fill of 2n - 1 whole
# chunks for n CPUs (never a part chunk: a claim cut at the cap would make the count depend on who got it) holds all
# but the last of the 2n, so the fill ends in region 1, the row's last region, where a head branch that left for a
# region above would fault, with 2n - 2 chunks to spare there. (A fill scaled by the CPUs, 192 KiB each at block size
# 1, gave 4 CPUs 3 chunks a region for their 8: a capacity flush in every run, `k1-regions@4#2`.) A change of the
# translation's size that takes a CPU's program out of (1, 2] chunks needs this again (the case then fails on
# `k1.regions` or on a flush).
FC, FE = 0x9000, 0xc000
RG = 2


REGIONS4_CODE = ['--code-cache', str(400 << 20)]
REGIONS4_SETS = {'machine.shared_code_mib': 400}  # four regions (regions 0..3)
REGION4_CAP = str(128 << 10)
RG_STORE = 0x5ffc                 # the tail's 8-byte store, across the CPU's pages d + 0x5000 | 0x6000
RG_VALUE = 0x1122334455667700


LOW_CR3 = ('low-cr3',)


CODE_VA = 0x0000_8010_4000_0000   # natemu_abi::execution::cache::CODE_VA
REGION_BYTES = 128 << 20          # natemu_abi::execution::cache::REGION_BYTES
DISPATCH = 0x10000                # natemu_abi::execution::cache::DISPATCH
DISPATCH_BYTES = 0x4000           # natemu_abi::execution::cache::DISPATCH_BYTES


PROBES = DISPATCH + DISPATCH_BYTES
PROBES_BYTES = 0x5000             # natemu_abi::execution::cache::PROBES_BYTES


def regions_body(i):
    d = P.SYS_D(i)
    return (f'    jmp .over\n.run:\n    lea r13, [rel .back]\n    mov rax, {HIGH:#x}\n    jmp rax\n.back:\n    ret\n'
            f'.again:\n    lea r13, [rel .back]\n    mov rax, {HIGH + (RG + 1) * 0x1000:#x}\n    jmp rax\n.over:\n'
            f'    xor ebx, ebx\n    mov ecx, 3\n.g0:\n    call .run\n    call .again\n    dec ecx\n    jnz .g0\n    mov r8, rbx\n    mov r9, [{d + RG_STORE:#x}]\n')


def regions_memory(i):
    d = P.SYS_D(i)
    base = P.SYS_T(i, 0)
    q = lambda at, value: {'addr': f'0x{at:x}', 'data': value.to_bytes(8, 'little').hex(), 'capture': False}
    tables = [q(base + 8 * (HIGH >> 39 & 511), (base + 0x5000) | 0x27), q(base + 0x5000 + 8 * (HIGH >> 30 & 511), (base + 0x6000) | 0x27),
              q(base + 0x6000 + 8 * (HIGH >> 21 & 511), (base + 0x7000) | 0x27)]
    ptes = ((d + FC) | P.LEAF).to_bytes(8, 'little') * RG + ((d + FE) | P.LEAF).to_bytes(8, 'little') * 2   # (the tail, and again)
    tail = P.asm(f'inc ebx\nmov rax, {RG_VALUE:#x}\nadd rax, rbx\nmov rdi, {d + RG_STORE:#x}\nmov [rdi], rax\njmp r13')
    return tables + [{'addr': f'0x{high_leaf(i, 0, HIGH):x}', 'data': ptes.hex(), 'capture': False},
                     {'addr': f'0x{d + FC:x}', 'data': (b'\x74\x00' * 2048).hex()}, {'addr': f'0x{d + FE:x}', 'data': tail.hex()}]


def store_pic_body(i):
    return (f'    lea r13, [rel .p1_rv1_ret]\n    mov rax, {RVT:#x}\n    jmp rax\n.p1_rv1_ret:\n'
            f'    add rsp, 8\n    mov r8, rax\n    lea r13, [rel .p2_rv1_ret]\n    mov rax, {RVT + 0x100:#x}\n    jmp rax\n.p2_rv1_ret:\n'
            f'    add rsp, 8\n    lea r13, [rel .p3_rv1_ret]\n    mov rax, {RVT + 0x180:#x}\n    nop\n    jmp rax\n.p3_rv1_ret:\n'
            f'    add rsp, 8\n    lea r13, [rel .p1_rv3_ret]\n    mov rax, {RVT + 0x200:#x}\n    nop\n    jmp rax\n.p1_rv3_ret:\n'
            f'    mov r12, rax\n    nop\n    lea r13, [rel .p2_rv3_ret]\n    mov rax, {RVT + 0x300:#x}\n    jmp rax\n.p2_rv3_ret:\n')


RG_FILL = 8
RG_FILL_PERF = 2.5


def regions_filler_memory(i, pages=RG_FILL):
    d = P.SYS_D(i)
    base = P.SYS_T(i, 0)
    fill_fc, fill_fe = 0x12000, 0x13000
    q = lambda at, value: {'addr': f'0x{at:x}', 'data': value.to_bytes(8, 'little').hex(), 'capture': False}
    tables = [q(base + 8 * (HIGH >> 39 & 511), (base + 0x5000) | 0x27),
              q(base + 0x5000 + 8 * (HIGH >> 30 & 511), (base + 0x6000) | 0x27),
              q(base + 0x6000 + 8 * (HIGH >> 21 & 511), (base + 0x7000) | 0x27)]
    whole = int(pages)
    half = pages > whole
    ptes = ((d + fill_fc) | P.LEAF).to_bytes(8, 'little') * whole + ((d + fill_fe) | P.LEAF).to_bytes(8, 'little')
    tail_page = (b'\x74\x00' * 1024 if half else b'') + P.asm('jmp r13')
    return tables + [{'addr': f'0x{high_leaf(i, 0, HIGH):x}', 'data': ptes.hex(), 'capture': False},
                     {'addr': f'0x{d + fill_fc:x}', 'data': (b'\x74\x00' * 2048).hex(), 'capture': False},
                     {'addr': f'0x{d + fill_fe:x}', 'data': tail_page.hex(), 'capture': False}]


def rg_collide(d):
    """`regions-guard`'s three blocks in one L1 set (the index is hashed, `P.l1_alias`): d + 0x10000 and the offsets of
    d + 0x20000 and d + 0x30000 in its set."""
    a = d + 0x10000
    return a, P.l1_alias(a, d + 0x20000), P.l1_alias(a, d + 0x30000)


def regions_guard_body(k, i):
    d = P.SYS_D(i)
    c3 = lambda tag, va: (f'    lea r12, [rel .k{tag}]\n    mov rbx, {va:#x}\n    mov r13, {d + STUB["exit"]:#x}\n'
                          f'    mov rax, {d + STUB["enter"]:#x}\n    jmp rax\n.k{tag}:\n')
    c0 = lambda tag, va: f'    lea r13, [rel .k{tag}]\n    mov rax, {va:#x}\n    jmp rax\n.k{tag}:\n'
    # 1. Warmup in region 0: warm T0 once, cycle 3 colliding L1 blocks (`rg_collide`: one set, on pages d+0x10000/+0x20000/+0x30000;
    # back to the first) for fast_miss.taken >= 1, and pre-train `.loop`.
    wa, wb, wc = rg_collide(d)
    warm = (c3('w0', d + GS3 + 0x200)
            + c0('wa0', wa) + c0('wb0', wb) + c0('wc0', wc) + c0('wa1', wa)
            + f'    mov ecx, 2\n    mov rbp, {d + GS3 + 0x100:#x}\n'
            + c3('w2', d + GS2))
    # 2. Fill regions 0..2 at CPL 0 so subsequent blocks land in region 3.
    fill = f'    lea r13, [rel .rg_filled]\n    mov rax, {HIGH:#x}\n    jmp rax\n.rg_filled:\n'
    # 3. Region 3: link G -> F1 under ta, switch to tb, run S3 -> T0 and P3 under tb (warming STUB user/exit ctlb under tb),
    #    then run g1 last so the final guard miss is G -> F1 (or G's stub) in region 3 (`guard_miss_elr` in region 3).
    guard_r3_pre = c3('g0', d + GS) + f'    mov rax, {{tb:#x}}\n    mov cr3, rax\n'
    far_edge = (f'    xor r14d, r14d\n    mov ecx, {k}\n    mov rbp, {d + GS + 0x400:#x}\n'
                + c3('s3', d + GS2))
    probe_r3 = (c3('pwarm', d + GS + 0x800)
                + '    xor ebp, ebp\n'
                + c3('p0', d + GS + 0x600) + c3('p1', d + GS + 0x600) + c3('p2', d + GS + 0x600)
                + f'    mov r9, [{d + RG_STORE:#x}]\n')
    guard_r3_miss = c3('g1', d + GS) + '    mov r10, rax\n'
    return warm + fill + guard_r3_pre + far_edge + probe_r3 + guard_r3_miss


def regions_guard_memory(i):
    d = P.SYS_D(i)
    mem = lambda at, data, **kw: dict({'addr': f'0x{at:x}', 'data': data.hex()}, **kw)
    gs_page = bytearray(0x1000)
    g_caller = P.asm(f'org {d + GS:#x}\njmp {d + PY:#x}')
    s3 = P.asm(f'org {d + GS + 0x400:#x}\ncall {d + GS3:#x}\nret')
    p3 = P.asm(f'org {d + GS + 0x600:#x}\ninc ebp\nmov rax, {RG_VALUE:#x}\nadd rax, rbp\nmov rdi, {d + RG_STORE:#x}\nmov [rdi], rax\njmp r13')
    pwarm = P.asm(f'org {d + GS + 0x800:#x}\nmov qword [{d + 0x5000:#x}], 0\nmov qword [{d + 0x6000:#x}], 0\njmp r13')
    gs_page[0:len(g_caller)] = g_caller
    gs_page[0x400:0x400 + len(s3)] = s3
    gs_page[0x600:0x600 + len(p3)] = p3
    gs_page[0x800:0x800 + len(pwarm)] = pwarm
    gs2_page = P.asm(f'org {d + GS2:#x}\n.loop:\ncall rbp\ndec ecx\njnz .loop\njmp r13')
    gs3_page = bytearray(0x1000)
    t0 = P.asm('inc r14\nret')
    t_dummy = P.asm('ret')
    t0_warm = P.asm(f'org {d + GS3 + 0x200:#x}\ncall {d + GS3:#x}\njmp r13')
    gs3_page[0:len(t0)] = t0
    gs3_page[0x100:0x100 + len(t_dummy)] = t_dummy
    gs3_page[0x200:0x200 + len(t0_warm)] = t0_warm
    w_leaf = P.asm('jmp r13')
    return regions_filler_memory(i, pages=RG_FILL_PERF) + [
        mem(d + GS, gs_page, capture=False),
        mem(d + GS2, gs2_page, capture=False),
        mem(d + GS3, gs3_page, capture=False),
        *(mem(at, w_leaf, capture=False) for at in rg_collide(d)),
        mem(d + F1 + PY, CODE(0x11), capture=False),
        mem(d + F2 + PY, CODE(0x12), capture=False),
        P.zero(d + 0x5000, 0x1000),
        P.zero(d + 0x6000, 0x1000),
    ]


def high_leaf(i, k, va):
    """Address of the PTE of `va` (in HIGH's 2 MiB) in CPU i's table k."""
    return P.SYS_T(i, k) + 0x7000 + (va >> 12 & 511) * 8


def reuse_tables(name, i):
    """Per table (A, B): the linear page -> frame offset of the reuse programs' aliases."""
    if name == 'reuse-cross':
        return {RV1: RL, RV1 + 0x1000: RL2, RV2: RL, RV2 + 0x1000: RL2}, {RV2: RL, RV2 + 0x1000: RLC}
    if name == 'pool-cross':
        return {RV1: RL, RV1 + 0x1000: RL2, RV2: RL, RV2 + 0x1000: RL2}, {RV2: RL, RV2 + 0x1000: RLC}
    if name == 'pool-frame':
        return {RV1: RL, RV3: RLD}, {}
    if name == 'pool-wrap':
        return {HIGH: PW, HIGH + 0x1000: PWE}, {}
    if name == 'pic-cross':
        return {RV1: RL, RV1 + 0x1000: RL2, RV3: RL, RV3 + 0x1000: RL2}, {}
    if name == 'dual-smc':
        return {RV1: F3, RV1 + 0x1000: XA, RV3: F3, RV3 + 0x1000: XA}, {}
    if name == 'pic-fork':
        return {RV1: RL, RV3: RL}, {RV1: RL}
    if name == 'l1-pic':
        return {RV1: RL, RV6: RL}, {}
    if name == 'miss-pic':
        return {RV1: RL, RV6: RL, RV7: RL}, {}
    if name == 'guard-fast-pic':
        return {RV1: 0x4000, RV3: 0x4000, RVT: 0xe000}, {}
    if name in ('pic-two', 'pic-pge', 'pic-write2', 'pic-user', 'pic-again', 'store-pic'):
        return {RV1: RL, RV3: RL, RVT: RT}, {}
    if name in ('pic-twosrc', 'pic-flush', 'pic-xm', 'pic-repexit'):
        return {RV1: RL, RV3: RL, RV5: RL, RVT: RT, RVT2: RT}, {}
    if name == 'pic-abs-alias':
        return {RV1: RL, RV3: RL, RV5: RL, RVA: RL, RVT: RT, RVT2: RT}, {}
    if name == 'indirect-sites':
        return {RV1: RL, RV3: RL, RV5: RL, RVT: RT, RVT2: RT}, {RV2: RL}
    if name == 'pic-twoframe':
        return {RV1: RL, RV3: RL, RV5: RL2, RVT: RT, RVT2: RT}, {}
    if name == 'pic-cow':
        return {RV1: RL, RV3: RL}, {RV1: RL2}
    return {RV1: RL, RV3: RL}, {RV2: RL}


def reuse_memory(name, i):
    d = P.SYS_D(i)
    q = lambda x: x.to_bytes(8, 'little').hex()
    entry = lambda at, value: {'addr': f'0x{at:x}', 'data': q(value), 'capture': False}
    tables = []
    for k, aliases in enumerate(reuse_tables(name, i)):
        base = P.SYS_T(i, k)
        tables += [entry(base + 8 * (HIGH >> 39 & 511), (base + 0x5000) | 0x27), entry(base + 0x5000 + 8 * (HIGH >> 30 & 511), (base + 0x6000) | 0x27),
                   entry(base + 0x6000 + 8 * (HIGH >> 21 & 511), (base + 0x7000) | 0x27)]
        if name in ('l1-pic', 'miss-pic'):   # (RV6 and RV7's regions: HIGH's page table again)
            tables += [entry(base + 0x6000 + 8 * (a >> 21 & 511), (base + 0x7000) | 0x27) for a in HIGH_ALIASES]
        tables += [entry(high_leaf(i, k, va), (d + f) | P.LEAF) for va, f in aliases.items()]
    if name == 'pool-wrap':
        return tables + [{'addr': f'0x{d + PW:x}', 'data': (b'\xff\xc3\x74\x00' * PW_BLOCKS).hex()},
                         {'addr': f'0x{d + PWE:x}', 'data': P.asm('jmp r13').hex()}]
    if name == 'pool-ctx':
        page = bytearray(0x1000)
        page[ZO:ZO + len(Z)] = Z
        page[0x800:0x800 + 4 * len(CTX_MXCSR)] = b''.join(m.to_bytes(4, 'little') for m in CTX_MXCSR)
        return tables + [dict(P.zero(d + IDT, 0x1000), capture=False), {'addr': f'0x{d + RL:x}', 'data': page.hex()}]
    if name == 'pool-fence':
        tables += [dict(P.zero(d + IDT, 0x1000), capture=False)]
    if name in ('pool-smc', 'pool-race') and i == 0:
        tables += [dict(P.zero(PFLAGS, 0x100), capture=False)]
    if name == 'pool-frame':
        tables += [{'addr': f'0x{d + RLD:x}', 'data': LIB(1).hex()}]
    if name == 'pool-cross':
        first = bytearray(0x1000)
        first[POOL_X:] = b'\x48\xb8\x00\x00\x00\x00'
        tail = lambda k: bytes([k, 0, 0, 0]) + P.asm('jmp r13')
        return tables + [{'addr': f'0x{d + RL:x}', 'data': first.hex()}, {'addr': f'0x{d + RL2:x}', 'data': tail(1).hex()},
                         {'addr': f'0x{d + RLC:x}', 'data': tail(2).hex()}]
    if name in ('reuse-cross', 'pic-cross'):
        first = bytearray(0x1000)
        first[RX:] = P.asm('lea rdx, [rel $+7]') + b'\xb8\x00'
        return tables + [{'addr': f'0x{d + RL:x}', 'data': first.hex()}, {'addr': f'0x{d + RL2:x}', 'data': TAIL(1).hex()},
                         {'addr': f'0x{d + RLC:x}', 'data': TAIL(2).hex()}]
    if name == 'dual-smc':
        first = bytearray(0x1000)
        first[RX:] = P.asm('lea rdx, [rel $+7]') + b'\xb8\x00'
        return tables + [{'addr': f'0x{d + F3:x}', 'data': first.hex()}]
    if name == 'pic-global-nonpoison':
        page = bytearray(0x1000)
        y = Y(1)
        x1 = P.asm('org 0x400\ntest ecx, ecx\njz .r\njmp 0\n.r:\nmov ebx, 9\njmp r13')
        x2 = P.asm('org 0x800\ntest ecx, ecx\njz .r\njmp 0\n.r:\nmov ebx, 10\njmp r13')
        page[:len(y)] = y
        page[0x400:0x400 + len(x1)] = x1
        page[0x800:0x800 + len(x2)] = x2
        return tables + [{'addr': f'0x{d + RL:x}', 'data': page.hex()}]
    if name == 'indirect-sites':
        tramp = bytearray(0x1000)
        tramp[:5] = JMP(RVT, RV3)
        tramp[0x300:0x305] = b'\xe8' + (RV3 + IFO - (RVT + 0x305)).to_bytes(4, 'little', signed=True)
        tramp[0x305:0x308] = P.asm('jmp r13')
        return tables + [{'addr': f'0x{d + RL:x}', 'data': il_page().hex()}, {'addr': f'0x{d + RT:x}', 'data': tramp.hex()}]
    if name == 'store-pic':
        tramp = bytearray(0x1000)
        rel_jmp = lambda op, at, to: op + (to - (RVT + at + len(op) + 4)).to_bytes(4, 'little', signed=True)
        cpuid = b'\x0f\xa2'
        tramp[0x000:0x007] = rel_jmp(cpuid + b'\xe8', 0x000, RV1)
        tramp[0x100:0x109] = rel_jmp(cpuid + cpuid + b'\xe8', 0x100, RV1)
        tramp[0x180:0x189] = rel_jmp(cpuid + cpuid + b'\xe8', 0x180, RV1)
        tramp[0x200:0x207] = rel_jmp(cpuid + b'\xe9', 0x200, RV3)
        tramp[0x300:0x309] = rel_jmp(cpuid + cpuid + b'\xe9', 0x300, RV3)
        return tables + [{'addr': f'0x{d + RL:x}', 'data': LIB(1).hex()}, {'addr': f'0x{d + RT:x}', 'data': tramp.hex()}]
    if name == 'pic-abs-alias':
        page = bytearray(0x1000)
        page[:5] = JMP(0, 0x400)
        t_bytes = b'\x48\x8d\x05\x00\x00\x00\x02' + P.asm('jmp r13')
        page[0x400:0x400 + len(t_bytes)] = t_bytes
        return tables + [{'addr': f'0x{d + RL:x}', 'data': page.hex()}]
    if name in PROBE:
        return tables + [{'addr': f'0x{d + RL:x}', 'data': PB(d).hex()}]
    if name == 'guard-fast-pic':
        tramp = bytearray(0x1000)
        tramp[:5] = JMP(RVT, RV3)
        return tables + [{'addr': f'0x{d + 0x4000:x}', 'data': Y(1).hex()}, {'addr': f'0x{d + 0xe000:x}', 'data': tramp.hex()}]
    if name in PIC:
        page = bytearray(0x1000)
        page[:len(Y(1))] = Y(1)
        page[XO:XO + 5] = JMP(XO, 0)
        page[ZO:ZO + len(Z)], page[X2O:X2O + 5], page[WO:WO + len(W)] = Z, JMP(X2O, ZO), W
        page[REPO:REPO + len(R(d))] = R(d)
        page[REO:REO + len(RE)] = RE
        tramp = bytearray(0x1000)
        tramp[:5], tramp[0x100:0x105], tramp[0x200:0x205] = JMP(RVT, RV3), JMP(RVT + 0x100, RV1), JMP(RVT + 0x200, RV1 + ZO)
        tramp[0x800:0x800 + 4 * len(CTX_MXCSR)] = b''.join(m.to_bytes(4, 'little') for m in CTX_MXCSR)
        extra = [entry(high_leaf(i, 0, PF_VA), 0)] if name == 'pic-pfault' else []
        extra += [dict(P.zero(d + IDT, 0x1000), capture=False)] if name in ('pic-pfault', 'pic-xm', 'pic-again') else []
        extra += [dict(P.zero(XFLAGS, 0x100), capture=False)] if name == 'pic-xwrite' and i == 0 else []
        return tables + extra + [{'addr': f'0x{d + RL:x}', 'data': page.hex()}, {'addr': f'0x{d + RL2:x}', 'data': Y(2).hex()},
                                 {'addr': f'0x{d + RT:x}', 'data': tramp.hex()}]
    return tables + [{'addr': f'0x{d + RL:x}', 'data': LIB(1).hex()}, {'addr': f'0x{d + RL2:x}', 'data': LIB(2).hex()}]


# Each reuse program's values and its least resident copies and refusals (a fence, another second frame, a dead template:
# `refused[0]`) per CPU.
def reuse_either(name):
    def judge(i, k):
        d = P.SYS_D(i)
        return {
            'reuse-alias': {'r8': {RV1}, 'r9': {RV1 + 17}, 'r10': {RV2}, 'r12': {RV2 + 17}},
            'reuse-write': {'r8': {1}, 'r9': {1}, 'r10': {2}, 'r12': {RV3}, 'r14': {2}},
            'reuse-remap': {'r8': {1}, 'r9': {1}, 'r10': {2}, 'r12': {RV2}},
            'reuse-cross': {'r8': {0x100}, 'r9': {RV1 + 0xffe}, 'r10': {0x100}, 'r12': {RV2 + 0xffe}, 'r14': {0x200}, 'r15': {RV2 + 0xffe}},
            'pic-two': {'r8': {RV3}, 'r9': {RV3 + YN}, 'r10': {RV3}, 'r12': {RV1}, 'r14': {RV1 + YN}, 'r15': {1}},
            'pic-fork': {'r8': {RV1}, 'r9': {RV1}, 'r10': {RV1 + YN}},
            'pic-invlpg': {'r8': {1}, 'r9': {2}, 'r12': {RV3}, 'r10': {1}},
            'pic-write': {'r8': {1}, 'r9': {3}, 'r10': {3}},
            'pic-abs': {'r8': {RV1}, 'r9': {RV1 + YN}, 'r10': {RV2}, 'r12': {RV2 + YN}},
            'pic-pge': {'r8': {RV3}, 'r9': {RV3 + YN}, 'r10': {RV1}},
            'pic-gmap': {'r8': {RV3}, 'r9': {RV3}, 'r10': {RV3 + YN}},
            'pic-ctx': {'r8': {RV1}, 'r9': {RV1 + YN}},
            'pic-twosrc': {'r8': {RV3}, 'r9': {RV5}},
            'pic-cow': {'r8': {2}, 'r9': {RV1}, 'r10': {1}, 'r12': {1}},
            'pic-twoframe': {'r8': {RV3}, 'r9': {RV5}, 'r10': {1}, 'r12': {2}},
            'pic-xm': {'r8': {5}, 'r9': {4}, 'r10': {0}, 'r12': {5}, 'rdi': {RV3 + ZO}},
            'pic-flush': {'r8': {RV3}, 'r9': {RV5}, 'r10': {RV3}, 'r12': {RV5}},
            'pic-write2': {'r8': {1}, 'r9': {3}, 'r10': {3}},
            'pic-pfault': {'r8': {RV3 + W_FAULT}, 'r9': {PF_VA}, 'r10': {0}, 'r12': {RV1 + W_FAULT}},
            'pic-xwrite': {'r8': {1}, 'r9': {3}, 'r10': {3}},
            'pic-rep': {'r8': {0}, 'r9': {d + DST + 0x40}, 'r10': {9}, 'r12': {d + DST + 0x40}},
            'pic-repexit': {'r8': {13}, 'r9': {0}, 'r10': {d + 0x7d01}, 'r12': {d + 0x7d01}},
            'pic-again': {'r8': {RV3}, 'r9': {RV3 + YN}, 'r10': {RV3}, 'r12': {RV1}, 'r14': {RV1 + YN}, 'r15': {1}},
            'pic-now': {'r8': {RV3}, 'r9': {RV3 + YN}, 'r10': {3}, 'r12': {3}},
            'pic-cross': {'r8': {0x100}, 'r9': {0x100}, 'r10': {RV3 + 0xffe}, 'r12': {0x200}, 'r14': {RV3 + 0xffe}, 'r15': {0x100},
                          'rbx': {0x100}},
            'pic-user': {'r8': {RV3}, 'r9': {RV3 + YN}, 'r10': {RV3}, 'r12': {RV1}, 'r14': {RV1 + YN}, 'r15': {1}},
            # Two instances of one translation in one L1 set: each with its own page base (rax) and return address (rsi).
            'l1-pic': {'r8': {RV1}, 'r9': {RV1 + YN}, 'r10': {RV6}, 'r12': {RV6 + YN}},
            # Every target of every site reached (the masks), each as often as its site's pattern says (the sums), in both
            # address spaces; the trampoline's jump and call reach their own aliases (RV3 from RVT, RV5 from RVT2).
            'indirect-sites': {'r8': {IL_SUM | IL_SUM << 32}, 'r9': {2 ** 64 - 1}, 'r10': {RV5}, 'r12': {RV3 + IFO}, 'r14': {RV5 + IFO},
                               'r15': {IL_SUM | IL_SUM << 32}},
            'probe-copy': {'r8': {RV1}, 'r9': {RV1}, 'r10': {11}, 'r12': {RV2}, 'r14': {RV2}, 'r15': {11}},
            'probe-share': {'r8': {RV1}, 'r9': {RV1}, 'r10': {11}, 'r12': {RV3}, 'r14': {RV3}, 'r15': {11}},
            'pool-peer': {'r8': {RV1}, 'r9': {RV1 + 17}, 'r10': {RV2}, 'r12': {RV2 + 17}},
            'pool-frame': {'r8': {RV1}, 'r10': {RV3}, 'r12': {RV3 + 17}},
            'pool-smc': {'r8': {1}, 'r9': {1}, 'r10': {3}, 'r12': {0x1000003}},
            'pool-ctx': {'r8': {5}, 'r9': {1}, 'r10': {0}, 'r12': {5}, 'rdi': {1}, 'rbp': {5}},
            'pool-cross': {'r8': {1 << 32}, 'r10': {1 << 32}, 'r14': {2 << 32}},
            'pool-wrap': {'r8': {PW_BLOCKS}, 'r9': {PW_BLOCKS}, 'r10': {PW_BLOCKS}},
            'pool-fence': {'r8': {RV1}, 'r9': {RV3}, 'r10': {RV3 + 17}, 'r12': {1}},
            'pool-race': {'r8': {7}},
            # Three aliases in one L1 set (RV1 is the absolute block, RV6 and RV7 instances of the shared translation): RV1 evicts RV6 from the
            # two ways, then RV6 is called again (a fast miss into an instance, entered at its full entry: its own page base).
            'miss-pic': {'r8': {RV1}, 'r9': {RV1 + YN}, 'r10': {RV6}, 'r12': {RV7}, 'r14': {RV6}, 'r15': {RV6 + YN}},
            'pic-global-nonpoison': {'r8': {RV3}, 'r9': {RV3}, 'r10': {1}, 'r12': {1}},
        }[name]
    return judge
# (`l1-pic` shares one translation across two aliases; it asserts no copies: it is not a reuse program.)
REUSE = {'reuse-alias': (1, 0), 'reuse-write': (1, 0), 'reuse-remap': (1, 0), 'reuse-cross': (1, 1), 'probe-copy': (1, 0), **{n: (1, 0) for n in PIC if n not in ('l1-pic', 'miss-pic', 'indirect-sites', 'pic-global-nonpoison')}}

IDT = 0x3000
CX, CD = 0x9000, 0xa000                       # `contexts`: its code page and its MXCSR values (A, C, D, E, F)
CTX_MXCSR = (0x1f80, 0x0f80, 0x1780, 0x1d80, 0x1e80)


def again_idt(d):
    """`pic-again`: an IDT at d + IDT with #GP (13, handler .h13) and #PF (14, .h14)."""
    return ctx_idt(d, (13, 14))


def ctx_idt(d, vectors=(7, 19)):
    """`contexts`: an IDT at d + IDT with #NM (7, handler .h7) and #XM (19, .h19)."""
    gate = lambda v: (f'    lea rax, [rel .h{v}]\n    mov [{d + IDT + 16 * v:#x}], ax\n    mov word [{d + IDT + 16 * v + 2:#x}], 8\n'
                      f'    mov word [{d + IDT + 16 * v + 4:#x}], 0x8e00\n    shr rax, 16\n    mov [{d + IDT + 16 * v + 6:#x}], ax\n'
                      f'    shr rax, 16\n    mov [{d + IDT + 16 * v + 8:#x}], eax\n')
    return (''.join(gate(v) for v in vectors) + f'    mov word [{d + IDT + 0x800:#x}], 0xfff\n    mov rax, {d + IDT:#x}\n    mov [{d + IDT + 0x802:#x}], rax\n'
            f'    lidt [{d + IDT + 0x800:#x}]\n')


def ctx_call(tag, d, mxcsr):
    """`contexts`: LDMXCSR of value `mxcsr` (an index into CTX_MXCSR; None: none), then the call; r8 += 1 if it ran."""
    load = '' if mxcsr is None else f'    ldmxcsr [{d + CD + 4 * mxcsr:#x}]\n'
    return load + f'    xor eax, eax\n' + call(f'x{tag}', f'{d + CX:#x}') + '    add r8, rax\n' + ctx_triple(tag)


def ctx_triple(tag):
    """`contexts` (two-way L1): Q1, Q2, Q3 (CQ1, CQ2, CQ3: one L1 set, three RIPs, so they evict each other) called in turn
    under the context just loaded: each runs its own code (r11 += 0x1 + 0x10 + 0x300 a time)."""
    return ''.join(call(f'y{tag}{j}', f'{LP + at:#x}') + '    add r11, rax\n' for j, at in enumerate((CQ1, CQ2, CQ3)))

def ctx_kept(i):
    """`contexts`, after the rounds: under C (another L1 table), V is remapped to frame W1 with INVLPG, then W1's bytes are
    rewritten, then V is remapped to W2 with a CR3 reload (no INVLPG); after each, V is called under A, whose table still
    held V's entry: it must run the new bytes (r9 = 2, r10 = 3, r12 = 4)."""
    d = P.SYS_D(i)
    V, W1, W2 = d + CX, d + CW1, d + CW2
    load = lambda m: f'    ldmxcsr [{d + CD + 4 * m:#x}]\n'
    put = lambda frame: f'    mov rax, {frame | P.LEAF:#x}\n    mov [{P.sys_leaf(i, 0, V):#x}], rax\n'
    run = lambda tag, reg: load(0) + '    xor eax, eax\n' + call(f'k{tag}', f'{V:#x}') + f'    mov {reg}, rax\n'
    # Perf chunk 19 (L1 indexed by 16 RIP bits): Q1 and Q2 (LP + CQ1 and + CQ2, one set of every table) called
    # in turn under A three times: each runs its own code (rbx = 3, rsi = 0x30); under C, LP's large page remapped to
    # LF2 with a CR3 reload (no INVLPG); Q2 called under A must run LF2's code (rdi = 0x20): the reload reaches A's entry.
    q = lambda tag, at, reg: call(f'q{tag}', f'{LP + at:#x}') + f'    add {reg}, rax\n'
    pde = f'    mov rax, {LF2 | 0x80 | P.LEAF:#x}\n    mov [{P.SYS_T(i, 0) + 0x2000 + 8 * (LP >> 21):#x}], rax\n'
    return (load(1) + put(W1) + f'    mov rax, {V:#x}\n    invlpg [rax]\n' + run(0, 'r9')
            + load(1) + f'    mov byte [{W1 + 1:#x}], 3\n' + run(1, 'r10')
            + load(1) + put(W2) + '    mov rax, cr3\n    mov cr3, rax\n' + run(2, 'r12')
            + load(0) + '    xor ebx, ebx\n    xor esi, esi\n    xor edi, edi\n    xor ebp, ebp\n'
            + ''.join(q(f'{r}a', CQ1, 'rbx') + q(f'{r}b', CQ2, 'rsi') + q(f'{r}c', CQ3, 'rbp') for r in range(3))
            + load(1) + pde + '    mov rax, cr3\n    mov cr3, rax\n' + load(0) + q('c', CQ2, 'rdi') + q('d', CQ3, 'rbp'))

CW1, CW2 = 0xb000, 0xc000                     # `contexts`: V's other frames (`mov eax, 2` and `mov eax, 4`)
# `contexts`: Q1, Q2 and Q3 in LP, on three pages at the offsets that put them in one L1 set of the two-way table (three RIPs).
CQ1 = 0x1f1000
CQ2, CQ3 = (P.l1_alias(LP + CQ1, LP + page) - LP for page in (0x1d1000, 0x1b1000))

# #NM and #XM: counted, and the call returns (r13) with RAX 0 (its `mov eax, 1` not run).
CTX_HANDLERS = '.h7:\n    inc r14\n    xor eax, eax\n    mov [rsp], r13\n    iretq\n.h19:\n    inc r15\n    xor eax, eax\n    mov [rsp], r13\n    iretq\n'


# Natemu-only programs, except `page-cross`, `miss-counts`, `miss-step` and `miss-dr7`. CPL switches by the driver's hooked nop
# (`switch ADDR CPL`): a one-byte nop at the last byte of a page changes CPL, and the next instruction, on the following page, is
# fetched at the new one. So CPU i's stub pages (d + ...): ENTER (supervisor) ends in the nop to CPL 3 and is followed by USER (user:
# `jmp rbx`); EXIT (user) ends in the nop to CPL 0 and is followed by BACK (supervisor: `jmp r12`); S is a supervisor code page. A
# CPL-3 call sets r12 = the return label, rbx = the target and r13 = EXIT's nop (the code ends `jmp r13`).
STUB = dict(enter=0x9fff, user=0xa000, exit=0xbfff, back=0xc000, S=0xd000)
STUB_PROGRAMS = ('page-user', 'page-user-invlpg', 'miss-ac', 'fa-ro', 'guard-local', 'guard-cr3', 'guard-invlpg', 'guard-flags', 'guard-hits', 'guard-kill', 'guard-fast', 'guard-fast-unmapped', 'guard-fast-nx', 'guard-fast-pic', 'low-cr3', 'regions-guard', 'dual-smc')
# Frame-keyed plan 8.2, guarded blocks (natemu only: CPL 3). GS (CPU i's page d + GS, mapped at its own address) holds CPL-3 code
# that jumps straight to V + PY, a link from another page into an absolute user block: its guard stub. Table A maps V -> F1,
# table B V -> F2 (each frame's code at PY: `mov eax, 0x11|0x12; jmp r13`, or for `guard-flags` RFLAGS' OF|SF|ZF|CF).
# - `guard-cr3`: twice under A (the link made, then a guard hit); twice under B with no INVLPG (the CR3 load emptied the code TLB:
#   the stub misses, F2's block runs; then F2's entry is in the slot and F1's stub still misses); twice under A again (F1).
# - `guard-invlpg`: under A, V remapped to F2 with INVLPG and back: the slot goes with the INVLPG, each frame's code runs.
# - `guard-flags`: `cmp ecx, edx` in GS before the jump, the flags read at the target: through the linker (CF|SF), a guard hit, a
#   guard miss after a CR3 load (B), then under B (GS still linked to F1's stub: a miss, then F2's block) ZF, and OF: the stub
#   keeps NZCV (guest flags) on both paths.
# - `guard-hits`: K calls under A: after the first, every transfer is a guard hit, so the fast and full misses stay far below K
#   (a guard that always missed would cost one each).
# - `guard-kill`: the guarded link live, F1's code rewritten (its block dies, the link into its stub is undone), then the cache
#   flushed (every link undone): each later call runs the bytes now there.
GUARD = ('guard-local', 'guard-cr3', 'guard-invlpg', 'guard-flags', 'guard-hits', 'guard-kill', 'guard-fast')


LOW_CR3 = ('low-cr3',)
GS, GS2, GS3 = 0x8000, 0xe000, 0xf000
GUARD_FLAGS = b'\x9c\x58\x25\xc1\x08\x00\x00\x41\xff\xe5'   # pushfq; pop rax; and eax, 0x8c1; jmp r13
# `fa-ro` (fault-around plan chunk 1, natemu only: QEMU cannot switch CPL): at CPL 3 (the user code on FAUC) a page NRW (R/W = 1, D = 1) read and
# written (the read installs it writable: no upgrade abort), then NRO (R/W = 0, A = 1, D = 1) read and written: #PF error 7 (present, write,
# user) at CR2 = NRO, the run's stop. A rule that ignored R/W would install NRO writable at the read and the write would succeed.
FAUC, FARW, FARO = 0xe000, 0xf000, 0x6000


CHUNK_MISS = ('miss-counts', 'miss-system', 'miss-step', 'miss-dr7', 'miss-ac', 'miss-event', 'miss-uc', 'miss-boundary',
              'miss-inplace', 'hold-io', 'hold-pending', 'hold-event', 'hold-lapic')


SIG_ACK = lambda i: (P.SYS_D(i) + 0x7040, P.SYS_D(i) + 0x7048)
UCP = 0xa000                       # `miss-uc`: the UC data page (PWT | PCD: PAT entry 3), holding A's address; UCX: `jmp [rax]`
UCX, UCX2 = 0xb000, 0xc000      # (UCX2: `mov rbx, [rax]; jmp r13`, an ordinary block's UC access after the fast misses: stepped again)


PN = 0xf000                        # `miss-event`: the stub `nop; jmp r12` whose nop posts the event (`post PN VEC`)
EVENT = 0x30
PCX = 0x8000                       # `page-cross`: P1's third frame
MIDT = 0xe000                     # the #DB programs' IDT page (QEMU-compared, so clear of every other page)
SIDT, LOGP = 0x7010, 0x7e00        # `page-user`: the logging IDT saved here; the #DB handlers' log of RIPs
PCN = 100                          # `page-counts`' most blocks (2 K at the default 50 rounds), 0x20 apart on V
LOG_END = lambda d: d + LOGP + 8 * 5


def chunk_bodies(k, i, n):
    d = P.SYS_D(i)
    leaf = lambda va, t=0: P.sys_leaf(i, t, va)
    put = lambda frame, bits=P.LEAF, t=0: f'    mov rax, {frame | bits:#x}\n    mov [{leaf(d, t):#x}], rax\n'
    cr3 = lambda t: f'    mov rax, {{{t}:#x}}\n    mov cr3, rax\n'
    inv = lambda va: f'    mov rax, {va:#x}\n    invlpg [rax]\n'
    pge = lambda on: f'    mov rax, cr4\n    {"bts" if on else "btr"} rax, 7\n    mov cr4, rax\n'
    cr4 = lambda op, bit: f'    mov rax, cr4\n    {op} rax, {bit}\n    mov cr4, rax\n'
    save = lambda reg: f'    mov {reg}, rax\n'
    c = lambda tag, va: call(tag, f'{va:#x}')
    c3 = lambda tag, va: (f'    lea r12, [rel .k{tag}]\n    mov rbx, {va:#x}\n    mov r13, {d + STUB["exit"]:#x}\n'
                          f'    mov rax, {d + STUB["enter"]:#x}\n    jmp rax\n.k{tag}:\n')
    pde = lambda value: f'    mov rax, {value:#x}\n    mov [{P.SYS_T(i, 0) + 0x2000 + 8 * (LP >> 21):#x}], rax\n'
    pg = l1_pages(i)
    A, B, C = pg['A'], pg['B'], pg['C']
    add = lambda tag, va, reg: c(tag, va) + f'    add {reg}, rax\n'
    # Vector 1's gate (#DB) at the handler `.hdb`; the log of RIPs at d + LOGP (rdi).
    db_idt = (f'    lea rax, [rel .hdb]\n    mov [{d + MIDT + 0x10:#x}], ax\n    mov word [{d + MIDT + 0x12:#x}], 8\n'
              f'    mov word [{d + MIDT + 0x14:#x}], 0x8e00\n    shr rax, 16\n    mov [{d + MIDT + 0x16:#x}], ax\n    shr rax, 16\n'
              f'    mov [{d + MIDT + 0x18:#x}], eax\n    mov word [{d + MIDT + 0x800:#x}], 0xfff\n    mov rax, {d + MIDT:#x}\n'
              f'    mov [{d + MIDT + 0x802:#x}], rax\n    lidt [{d + MIDT + 0x800:#x}]\n    mov rdi, {d + LOGP:#x}\n')
    vec_idt = lambda v, label: (f'    lea rax, [rel {label}]\n    mov [{d + MIDT + 16 * v:#x}], ax\n    mov word [{d + MIDT + 16 * v + 2:#x}], 8\n'
                                f'    mov word [{d + MIDT + 16 * v + 4:#x}], 0x8e00\n    shr rax, 16\n    mov [{d + MIDT + 16 * v + 6:#x}], ax\n    shr rax, 16\n'
                                f'    mov [{d + MIDT + 16 * v + 8:#x}], eax\n    mov word [{d + MIDT + 0x800:#x}], 0xfff\n    mov rax, {d + MIDT:#x}\n'
                                f'    mov [{d + MIDT + 0x802:#x}], rax\n    lidt [{d + MIDT + 0x800:#x}]\n')
    hdb = lambda tail: ('    jmp .end\n.hdb:\n    push rbx\n    mov rbx, [rsp+8]\n    mov [rdi], rbx\n    add rdi, 8\n' + tail
                        + '    pop rbx\n    iretq\n.end:\n')
    sig, ack = SIG_ACK(i)
    hold_zero = f'    mov qword [{sig:#x}], 0\n    mov qword [{ack:#x}], 0\n'
    hold_signal = f'    mov qword [{sig:#x}], 1\n.w:\n    cmp qword [{ack:#x}], 1\n    jne .w\n'
    hold_jump = f'    lea r13, [rel .m]\n    mov rax, {A:#x}\n    sti\n    jmp rax\n.m:\n    cli\n    jmp .end\n' + HOLD_HANDLER + '.end:\n'
    hold_apic = ('    lea rdx, [rel .h30]\n' + f'    mov rdi, {d + MIDT:#x}\n' + '    mov ecx, 256\n.f:\n    mov [rdi], dx\n    mov word [rdi+2], 8\n'
                 '    mov word [rdi+4], 0x8e00\n    mov rax, rdx\n    shr rax, 16\n    mov [rdi+6], ax\n    shr rax, 16\n    mov [rdi+8], eax\n'
                 '    mov dword [rdi+12], 0\n    add rdi, 16\n    dec ecx\n    jnz .f\n'
                 f'    mov word [{d + 0x7020:#x}], 0xfff\n    mov rax, {d + MIDT:#x}\n    mov [{d + 0x7022:#x}], rax\n    lidt [{d + 0x7020:#x}]\n'
                 '    xor r14d, r14d\n    mov ecx, 0x1b\n    mov eax, ' + hex(0xfee00d00 if i == 0 else 0xfee00c00) + '\n    xor edx, edx\n    wrmsr\n'
                 '    mov ecx, 0x80f\n    mov eax, 0x1ff\n    xor edx, edx\n    wrmsr\n')
    sidt = lambda op: f'    {op} [{d + SIDT:#x}]\n'
    return {
        # W (d + 0x3ffe: `mov eax, imm32`, its last three bytes on d + 0x4000) in A and B: A maps P1 as is and P2 to XA (imm 0x100), B
        # maps P1 to PCX (its byte 0xffe is 7) and P2 to XA too. B: X on P2 (recorded), then W: P1 is not recorded and differs.
        'page-cross': (c('x0', d + 0x3ffe) + save('r8') + cr3('tb') + c('x1', d + 0x4100) + save('r9') + c('x2', d + 0x3ffe) + save('r10')
                       + cr3('ta') + c('x3', d + 0x3ffe) + save('r12')),
        # PGE on, V global and one frame in A and B: Y found on the global record across the CR3 load; V -> F2 in B with no INVLPG and a
        # global flush: Y runs F2's bytes. PGE off, V with G set: A: Z; B (V -> F2): Z runs F2's bytes.
        'page-global': (pge(True) + cr3('ta') + c('g0', d) + save('r8') + cr3('tb') + c('g1', d + PY) + save('r9')
                        + put(d + F2, P.LEAF | G, 1) + pge(False) + pge(True) + c('g2', d + PY) + save('r10')
                        + pge(False) + cr3('ta') + c('g3', d + PZ) + save('r12') + cr3('tb') + c('g4', d + PZ) + save('r14')),
        # SMEP on throughout, one epoch. X on V runs at CPL 3 (user record); at CPL 0 a fetch of V + PY must #PF (r14 = 0x11); Z on S runs at
        # CPL 0 (supervisor record); then the logging IDT is back and a CPL-3 fetch of S must #PF: the run stops (`guest_fault`).
        'page-user': (sidt('sidt') + adv_idt(d) + cr4('bts', 20) + c3('u0', d + PGX) + save('r8') + '    xor eax, eax\n' + c('u1', d + PY)
                      + save('r9') + c('u2', d + STUB['S']) + save('r10') + '    jmp .skip\n' + TO_R13 + '.skip:\n' + sidt('lidt')
                      + c3('u3', d + STUB['S'] + PY)),
        # CPL 3: X on V runs; at CPL 0 V -> F2 and INVLPG: Y on V runs F2's bytes at CPL 3. Then V not present, a supervisor load faults, the
        # handler maps F1 again (no INVLPG): Z on V runs F1's bytes at CPL 3 (the #PF cleared the user record).
        'page-user-invlpg': (adv_idt(d) + '    xor edi, edi\n' + c3('i0', d + PGX) + save('r8') + put(d + F2) + inv(d) + c3('i1', d + PY) + save('r9')
                             + put(d + F1, P.LEAF & ~1) + f'    mov rsi, [{d:#x}]\n' + c3('i2', d + PZ) + save('r10') + '    jmp .end\n.h:\n'
                             + put(d + F1) + '    inc rdi\n    add rsp, 8\n    iretq\n.end:\n'),
        # One epoch: X on V runs (the frame marked); the frame written (X dies); Y placed on V (from the record: the mark again); written again.
        'page-mark': (c('m0', d + PGX) + save('r8') + f'    mov byte [{d + F1 + 1:#x}], 0x31\n' + c('m1', d + PY) + save('r9')
                      + f'    mov byte [{d + F1 + PY + 1:#x}], 0x41\n' + c('m2', d + PY) + save('r10')),
        # Under `--page-currency check`: LP a 2 MiB page, X runs (2 MiB record); the PDE replaced by a page table of 4 KiB pages of the same
        # frames with no INVLPG; Y placed on LP: the record (a large leaf) and the walk (a 4 KiB leaf) differ in flags: one disagreement.
        'page-size-check': (c('s0', LP + LX) + save('r8') + pde((P.SYS_T(i, 0) + 0x6000) | 0x27) + c('s1', LP + LX + 0x100) + save('r9')),
        # K blocks on V in a fresh epoch, 0x20 apart: one walk and K - 1 record hits (run at K and 2K rounds: the counts' difference).
        'page-counts': (cr3('tb') + f'    xor r8d, r8d\n    xor ecx, ecx\n.l:\n    mov rax, {d:#x}\n    mov rdx, rcx\n    shl rdx, 5\n    add rax, rdx\n'
                        f'    lea r13, [rel .cl]\n    jmp rax\n.cl:\n    add r8, rax\n    inc ecx\n    cmp ecx, {k}\n    jb .l\n' + cr3('ta')),
        'guard-local': (c3('l0', d + PY) + save('r8') + c3('l1', d + PZ) + save('r9') + c3('l2', d + GS) + save('r10')
                        + cr3('tb') + c3('l3', d + GS) + save('r14') + cr3('ta') + c3('l4', d + GS) + save('r15')
                        + c3('l5', d + PZ)),
        'guard-cr3': (c3('a0', d + GS) + save('r8') + c3('a1', d + GS) + save('r9') + cr3('tb') + c3('a2', d + GS) + save('r10')
                      + c3('a3', d + GS) + save('r14') + cr3('ta') + c3('a4', d + GS) + save('r15') + c3('a5', d + GS) + save('rsi')),
        'guard-invlpg': (c3('b0', d + GS) + save('r8') + c3('b1', d + GS) + save('r9') + put(d + F2) + inv(d) + c3('b2', d + GS)
                         + save('r10') + c3('b3', d + GS) + save('r14') + put(d + F1) + inv(d) + c3('b4', d + GS) + save('r15')),
        'guard-flags': ('    mov ecx, 1\n    mov edx, 2\n' + c3('f0', d + GS) + save('r8') + c3('f1', d + GS) + save('r9') + cr3('tb')
                        + c3('f2', d + GS) + save('r10') + '    mov ecx, 2\n' + c3('f3', d + GS) + save('r14')
                        + '    mov ecx, 0x80000000\n    mov edx, 1\n' + c3('f4', d + GS) + save('r15') + cr3('ta')),
        # Step 1d / D3: pre-PGE source `GS` (never revisited after `pge(True)`) and post-PGE source `GS2` into global `V + PY`.
        'link-two-forms': (c('t0', d + GS) + save('r8') + pge(True) + c('t1', d + GS2) + save('r9')
                           + c('t2', d + GS2) + save('r10') + pge(False)),
        'alias-remap': (cr3('ta') + c('ar0', d + GS) + c('ar1', d + GS) + save('r8')
                        + put(d + F2) + inv(d) + c('ar2', d + GS) + save('r9')
                        + put(d + F1) + inv(d) + c('ar3', d + GS) + c('ar4', d + GS) + save('r10')
                        + cr3('tb') + c('ar5', d + GS) + save('r12') + cr3('ta')),
        'guard-hits': (f'    mov r14d, {k}\n    xor r8d, r8d\n.gl:\n' + c3('h0', d + GS) + '    add r8, rax\n    dec r14\n    jnz .gl\n'),
        'guard-kill': (c3('k0', d + GS) + save('r8') + c3('k1', d + GS) + save('r9') + f'    mov byte [{d + F1 + PY + 1:#x}], 0x13\n'
                       + c3('k2', d + GS) + save('r10') + flush_text(d) + c3('k3', d + GS) + save('r14')),
        'miss-inplace': (adv_idt(d) + c('w0', A) + c('w1', B) + cr3('ta') + c('ip0', A) + save('r8')
                         + f'    mov qword [{P.sys_leaf(i, 0, B):#x}], {(pg["FB"] & ~0xfff) | (P.LEAF & ~1):#x}\n'
                         + inv(B) + c('ip1', B)
                         + f'    mov qword [{P.sys_leaf(i, 0, B):#x}], {(pg["FB"] & ~0xfff) | P.LEAF:#x}\n'
                         + '    mov r9, r14\n    mov r10, r15\n    jmp .end\n' + TO_R13 + '.end:\n'),
        'guard-fast': (c3('gf0', d + GS) + save('r8') + cr3('ta') + inv(d) + c3('gf1', d + GS) + save('r9')
                       + c3('gf2', d + GS) + save('r10') + cr3('tb') + c3('gf3', d + GS) + save('r14')
                       + cr3('ta') + f'    mov byte [{d + F1 + PY + 1:#x}], 0x15\n'
                       + c3('gf4', d + GS) + save('r15') + f'    mov byte [{d + F1 + PY + 1:#x}], 0x11\n'),
        'guard-fast-unmapped': (c3('gu0', d + GS) + put(d + F1, P.LEAF & ~1) + inv(d) + c3('gu1', d + GS)),
        'guard-fast-nx': ('    mov ecx, 0xc0000080\n    rdmsr\n    bts eax, 11\n    wrmsr\n'
                          + c3('gn0', d + GS) + put(d + F1, P.LEAF | XD) + inv(d) + c3('gn1', d + GS)),
        'guard-fast-pic': (c3('gp0', RV1) + c3('gp1', RVT) + '    mov r8, rax\n    mov r9, rbx\n'
                           + cr3('ta') + inv(RV3) + c3('gp2', RVT) + '    mov r10, rax\n    mov rbp, rbx\n'
                           + c3('gp3', RVT) + '    mov r14, rax\n    mov r15, rbx\n'),
        'low-cr3': (adv_idt(d) + c3('lc_pre', d + GS3)
                    + f'    mov ecx, 8\n.wu:\n    mov rax, {{ta:#x}}\n    mov cr3, rax\n    dec ecx\n    jnz .wu\n'
                    + '    rdtsc\n    shl rdx, 32\n    or rax, rdx\n    mov rcx, rax\n    add rcx, 420000000\n'
                    '.lw:\n    pause\n    rdtsc\n    shl rdx, 32\n    or rax, rdx\n    cmp rax, rcx\n    jb .lw\n'
                    + c3('lc0', d + GS) + save('r8') + c3('lc1', d + GS) + save('r9')
                    + c3('lc1b', d + PY)
                    + cr3('tb') + c3('lc2', d + PY) + save('r10') + c3('lc2b', d + GS) + '    add r10, rax\n'
                    + cr3('ta') + c3('lc3', d + GS) + save('rbp')
                    + c3('lc3b', d + PY) + c3('lc3c', d + PY)
                    + put(d + F2) + inv(d) + c3('lc4', d + PY) + save('r14') + c3('lc4b', d + GS) + '    add r14, rax\n'
                    + put(d + F1) + inv(d) + c3('lc5', d + GS) + save('r15')
                    + c3('lc5b', d + PY)
                    + put(d + F1, P.LEAF & ~1) + f'    mov rax, [{d:#x}]\n'
                    + c3('lcpf1', d + PY) + '    add r15, rax\n' + c3('lcpf2', d + GS) + '    add r15, rax\n'
                    + put(d + F1) + inv(d)
                    + c3('lc6', d + GS2) + save('rsi')
                    + f'    mov byte [{d + F1 + PZ + 1:#x}], 0x23\n'
                    + c3('lc7', d + GS2) + save('rdi')
                    + c3('lc7b', d + GS)
                    + f'    rdtsc\n    shl rdx, 32\n    or rax, rdx\n    mov [{d + P.SAVE + 8:#x}], rax\n'
                    + f'    mov ecx, 48\n.bu:\n    mov rax, {{ta:#x}}\n    mov cr3, rax\n    dec ecx\n    jnz .bu\n'
                    + c3('lc8', d + GS) + '    add r8, rax\n' + c3('lc9', d + GS) + '    add r9, rax\n'
                    + c3('lc10', d + GS2) + '    add rdi, rax\n' + c3('lc11', d + GS2)
                    + f'    rdtsc\n    shl rdx, 32\n    or rax, rdx\n    sub rax, [{d + P.SAVE + 8:#x}]\n'
                    + '    xor ebx, ebx\n    cmp rax, 50000000\n    jae .late\n    mov ebx, 1\n.late:\n'
                    + f'    jmp .end\n.h:\n    mov rax, {(d + F2) | P.LEAF:#x}\n    mov [{leaf(d):#x}], rax\n    add rsp, 8\n    iretq\n.end:\n'),
        # The fast miss path: K rounds of A, B, C (one L1 set of three RIPs: each call misses into a current block).
        'miss-counts': f'    mov ecx, {k}\n.r:\n' + add('a', A, 'r8') + add('b', B, 'r9') + add('c', C, 'r10') + '    dec ecx\n    jnz .r\n',
        # A WBINVD decode (CPL-0 SYSTEM kept decode, never in L1) reached by a computed jump each round: always a miss, always declined (`system`).
        'miss-system': f'    mov r14d, {k}\n.r:\n' + add('s', B - 2, 'r8') + '    dec r14d\n    jnz .r\n',
        # TF set by POPF after the warm-up: the stepped jump to the evicted A traps at A, after A's first instruction and at the return label.
        'miss-step': (db_idt + c('w0', A) + c('w1', B) + c('w2', C) + '    pushfq\n    or qword [rsp], 0x100\n    popfq\n    lea r13, [rel .m1]\n'
                      f'    mov rax, {A:#x}\n    jmp rax\n.m1:\n'
                      + hdb(f'    cmp rdi, {LOG_END(d):#x}\n    jb .k\n    and qword [rsp+24], -0x101\n.k:\n')),
        # DR0 an instruction breakpoint at A, armed throughout: each of two runs of A takes the #DB before its first instruction.
        'miss-dr7': (db_idt + f'    mov rax, {A:#x}\n    mov dr0, rax\n    mov eax, 1\n    mov dr7, rax\n' + c('d0', A) + save('r8') + c('d1', A)
                     + save('r9') + '    xor eax, eax\n    mov dr7, rax\n' + hdb('    or qword [rsp+24], 0x10000\n')),
        # An event posted with IF clear (the hooked nop), then `sti; jmp` to the evicted A: the boundary after the jump is at the miss, where
        # the interrupt is taken before A's first instruction (r14 = the handler's saved RIP = A). Declined (`event`); a fast path that
        # misses the event (or reads IF from the stale record) enters A and delivers it later.
        'miss-event': (f'    lea rdx, [rel .h30]\n    mov rdi, {d + MIDT:#x}\n    mov ecx, 256\n.f:\n    mov [rdi], dx\n    mov word [rdi+2], 8\n    mov word [rdi+4], 0x8e00\n'
                       '    mov rax, rdx\n    shr rax, 16\n    mov [rdi+6], ax\n    shr rax, 16\n    mov [rdi+8], eax\n    mov dword [rdi+12], 0\n    add rdi, 16\n'
                       f'    dec ecx\n    jnz .f\n    mov word [{d + 0x7020:#x}], 0xfff\n    mov rax, {d + MIDT:#x}\n    mov [{d + 0x7022:#x}], rax\n'
                       f'    lidt [{d + 0x7020:#x}]\n' + '    xor r14d, r14d\n    mov ecx, 0x1b\n    mov eax, ' + hex(0xfee00d00 if i == 0 else 0xfee00c00) + '\n    xor edx, edx\n    wrmsr\n    mov ecx, 0x80f\n    mov eax, 0x1ff\n    xor edx, edx\n    wrmsr\n' + c('e0', A) + c('e1', B) + c('e2', C) + '    cli\n    lea r12, [rel .p]\n'
                       f'    mov rax, {d + PN:#x}\n    jmp rax\n.p:\n    lea r13, [rel .m]\n    mov rax, {A:#x}\n    sti\n    jmp rax\n.m:\n    cli\n'
                       + '    jmp .end\n.h30:\n    push rax\n    push rcx\n    push rdx\n    mov r14, [rsp+24]\n    mov ecx, 0x80b\n    xor eax, eax\n    xor edx, edx\n    wrmsr\n    pop rdx\n    pop rcx\n    pop rax\n    iretq\n.end:\n'),
        'hold-io': hold_zero + c('h0', A) + c('h1', B) + c('h2', C) + hold_signal + c('h3', A) + save('r8'),
        'hold-pending': hold_zero + c('h0', A) + c('h1', B) + c('h2', C) + hold_signal + c('h3', A) + save('r8'),
        # IF clear and the record's IF 0 (a fresh block after CLI is entered by the resident), then an inline STI (the page's IF 1) and the
        # jump to the evicted A: the event posted at the point is taken before A's first instruction (r14 = the handler's frame RIP).
        'hold-event': hold_apic + hold_zero + c('h0', A) + c('h1', B) + c('h2', C) + '    cli\n' + c('h3', pg['D']) + hold_signal + hold_jump,
        'hold-lapic': (hold_apic + hold_zero + c('h0', A) + c('h1', B) + c('h2', C) + '    cli\n' + c('h3', pg['D'])
                       + '    mov ecx, 0x83e\n    mov eax, 0xb\n    xor edx, edx\n    wrmsr\n    mov ecx, 0x832\n    mov eax, 0x31\n    wrmsr\n'
                       '    mov ecx, 0x838\n    mov eax, 480000\n    wrmsr\n' + hold_signal + hold_jump),
        # `jmp [rax]` through a UC page (PWT | PCD) runs as a step, whose computed exit is the miss at the evicted A with the UC shadow
        # still mapped (declined: `uncached`; a fast path that took it would skip `uncached_end`'s barrier).
        'miss-uc': (c('u0', A) + c('u1', B) + c('u2', C) + f'    lea r13, [rel .uc]\n    mov rax, {d + UCP:#x}\n    mov rdx, {d + UCX:#x}\n    jmp rdx\n.uc:\n    mov r8, rax\n'
                    + c('u3', B) + c('u4', C) + f'    lea r13, [rel .uc2]\n    mov rax, {d + UCP:#x}\n    mov rdx, {d + UCX:#x}\n    jmp rdx\n.uc2:\n    mov r9, rax\n'
                    + f'    lea r13, [rel .uc3]\n    mov rax, {d + UCP:#x}\n    mov rdx, {d + UCX2:#x}\n    jmp rdx\n.uc3:\n'),
        # MOV SS then STI, each immediately before the computed exit into the evicted A.
        'miss-boundary': (c('b0', A) + c('b1', B) + c('b2', C) + f'    lea r13, [rel .b3]\n    mov rax, {A:#x}\n    mov bx, ss\n    mov ss, bx\n    jmp rax\n.b3:\n    mov r8, rax\n'
                          + c('b4', B) + c('b5', C) + f'    lea r13, [rel .b6]\n    mov rax, {A:#x}\n    sti\n    jmp rax\n.b6:\n    cli\n    mov r9, rax\n'),
        # CPL 3 with CR0.AM and RFLAGS.AC: A, B, C warm (A evicted), then A, whose first instruction is a misaligned load: #AC (the stop).
        'fa-ro': c3('r0', d + FAUC),
        'miss-ac': ('    mov rax, cr0\n    bts rax, 18\n    mov cr0, rax\n    pushfq\n    or qword [rsp], 0x40000\n    popfq\n'
                    f'    mov r15, {d + 0x7100:#x}\n' + c3('a0', A) + c3('a1', B) + c3('a2', C) + f'    mov r15, {d + 0x7101:#x}\n' + c3('a3', A)),
        'pf-global-remap': (adv_idt(d) + pge(True) + c('pg0', d) + save('r8')
                            + f'    mov rax, {(d + F1) | (P.LEAF & ~1) | G:#x}\n    mov [{leaf(d):#x}], rax\n'
                            + f'    mov rax, [{d:#x}]\n' + c('pg1', d) + save('r9')
                            + c('pg2', d + 0x3ffe) + save('r10')
                            + f'    mov rax, {(d + XA) | (P.LEAF & ~1) | G:#x}\n    mov [{leaf(d + 0x4000):#x}], rax\n'
                            + f'    mov rax, [{d + 0x4000:#x}]\n' + c('pg3', d + 0x3ffe) + save('r12')
                            + pge(False) + '    jmp .end\n.h:\n    push rax\n    push rcx\n    mov rax, cr2\n'
                            + f'    mov rcx, {d:#x}\n    cmp rax, rcx\n    jne .second\n'
                            + f'    mov rax, {(d + F2) | P.LEAF | G:#x}\n    mov [{leaf(d):#x}], rax\n    jmp .done\n.second:\n'
                            + f'    mov rax, {(d + XB) | P.LEAF | G:#x}\n    mov [{leaf(d + 0x4000):#x}], rax\n.done:\n'
                            + '    inc r14\n    pop rcx\n    pop rax\n    add rsp, 8\n    iretq\n.end:\n'),
        'pge-slot-ctx': ('    xor edx, edx\n' + c('ps0', d + GS) + save('r8')
                         + pge(True) + c('ps1', d + 0x6000)
                         + f'    mov rax, {(d + F2) | P.LEAF | G:#x}\n    mov [{leaf(d + 0x6000):#x}], rax\n'
                         + pge(False) + c('ps2', d + 0x6000) + save('r14')
                         + f'    mov rax, {(d + F1) | P.LEAF | G:#x}\n    mov [{leaf(d + 0x6000):#x}], rax\n' + inv(d + 0x6000)
                         + c('ps3', d + 0x6000)
                         + f'    mov rax, {(d + F2) | P.LEAF | G:#x}\n    mov [{leaf(d + 0x6000):#x}], rax\n'
                         + cr3('ta') + c('ps4', d + 0x6000) + save('r10')
                         + '    mov rax, cr0\n    bts rax, 3\n    mov cr0, rax\n    xor edx, edx\n' + c('ps5', d + PY) + '    clts\n'
                         + '    mov edx, 1\n' + c('ps6', d + GS) + save('r9')
                         + pge(True)
                         + f'    mov rax, {(d + F1) | P.LEAF | G:#x}\n    mov [{leaf(d + 0x6000):#x}], rax\n' + inv(d + 0x6000)
                         + c('ps7', d + 0x6000)
                         + f'    mov rax, {(d + F2) | P.LEAF | G:#x}\n    mov [{leaf(d + 0x6000):#x}], rax\n'
                         + cr3('ta') + c('ps8', d + 0x6000) + save('r12') + pge(False)),
        'dual-smc': (c('ds0', RV1 + RX) + save('r8') + c('ds1', RV3 + RX) + save('r9')
                     + f'    mov byte [{d + XA:#x}], 2\n' + c('ds2', RV3 + RX) + save('r10') + c('ds3', RV1 + RX) + save('rbp')
                     + f'    mov byte [{d + F3 + 0xfff:#x}], 5\n' + c('ds4', RV3 + RX) + save('r14') + c('ds5', RV1 + RX) + save('r15')
                     + c3('ds6', d + GS) + save('rsi') + f'    mov byte [{d + F1 + PY + 1:#x}], 0x15\n' + c3('ds7', d + GS) + save('rdi')),
        'smp-l1': {
            0: (pge(True) + c('sl0', d) + save('r8')
                + f'    mov rax, {(P.SYS_D(0) + F2) | P.LEAF | G:#x}\n    mov [{leaf(d):#x}], rax\n'
                + cr3('ta') + c('sl1', d) + save('r9') + inv(d) + c('sl2', d) + save('r10') + pge(False)),
            1: (c('sl0', d) + save('r8')
                + f'    mov rax, {(P.SYS_D(0) + F2) | P.LEAF:#x}\n    mov [{leaf(d):#x}], rax\n'
                + cr3('ta') + c('sl1', d) + save('r9')
                + f'    mov rax, {(P.SYS_D(0) + F1) | P.LEAF:#x}\n    mov [{leaf(d):#x}], rax\n'
                + inv(d) + c('sl2', d) + save('r10')),
            2: (c('sl0', LP + LX) + save('r8') + pde(LF2 | 0x80 | P.LEAF) + inv(LP + 0x5000)
                + c('sl1', LP + LX) + save('r9') + '    mov r10, r9\n'),
            3: (adv_idt(d) + '    xor r10d, r10d\n' + pge(True) + c('sl0', d) + save('r8')
                + f'    mov rax, {(P.SYS_D(0) + F1) | (P.LEAF & ~1) | G:#x}\n    mov [{leaf(d):#x}], rax\n'
                + f'    mov rax, [{d:#x}]\n' + c('sl1', d) + save('r9') + pge(False)
                + f'    jmp .end\n.h:\n    mov rax, {(P.SYS_D(0) + F2) | P.LEAF | G:#x}\n    mov [{leaf(d):#x}], rax\n'
                + '    inc r10\n    add rsp, 8\n    iretq\n.end:\n'),
        }[i % 4],
    }


HOLD_HANDLER = ('.h30:\n    push rax\n    push rcx\n    push rdx\n    mov r14, [rsp+24]\n    mov ecx, 0x80b\n    xor eax, eax\n    xor edx, edx\n    wrmsr\n'
                '    pop rdx\n    pop rcx\n    pop rax\n    iretq\n')


def chunk_memory(name, i, n):
    """The pages the chunk-1 programs add for CPU i (beyond `program`'s and `l1_memory`'s)."""
    d = P.SYS_D(i)
    mem = lambda at, data, **kw: dict({'addr': f'0x{at:x}', 'data': data.hex()}, **kw)
    code = lambda at, k: mem(at, CODE(k), capture=False)
    out = []
    if name == 'pic-flush' and i == 0:
        out += [dict(P.zero(PIC_MEET, 16), capture=False)]
    if name in ('page-global', 'page-user', 'page-user-invlpg', 'page-mark', 'low-cr3'):
        out += [code(d + F1 + PY, 0x11), code(d + F2 + PY, 0x12), code(d + F1 + PZ, 0x21), code(d + F2 + PZ, 0x22)]
    if name == 'page-cross':
        out += [mem(d + PCX + 0xffe, b'\xb8\x07', capture=False), code(d + XA + 0x100, 0x11)]
    if name == 'page-size-check':
        t = P.SYS_T(i, 0)
        out += links_memory('invlpg-large', i, n) + ([code(LF1 + LX + 0x100, 0x11)] if i == 0 else [])
        out += [mem(t + 0x6000, b''.join(((LF1 + (o << 12)) | P.LEAF).to_bytes(8, 'little') for o in range(512)), capture=False)]
    if name == 'page-counts':
        out += [mem(d + F2 + 0x20 * j, P.asm(f'mov eax, {j}\njmp r13'), capture=False) for j in range(PCN)]
    if name == 'link-two-forms':
        out += [mem(d + GS, P.asm(f'org {d + GS:#x}\njmp {d + PY:#x}'), capture=False),
                mem(d + GS2, P.asm(f'org {d + GS2:#x}\njmp {d + PY:#x}'), capture=False),
                code(d + F1 + PY, 0x11)]
    if name in GUARD or name in ('guard-fast-unmapped', 'guard-fast-nx'):
        jump = P.asm(f'org {d + GS:#x}\n' + ('cmp ecx, edx\n' if name == 'guard-flags' else '') + f'jmp {d + PY:#x}')
        out += [mem(d + GS, jump, capture=False)]
        out += ([mem(d + f + PY, GUARD_FLAGS, capture=False) for f in (F1, F2)] if name == 'guard-flags'
                else [code(d + F1 + PY, 0x11), code(d + F2 + PY, 0x12)])
        if name == 'guard-local':
            out += [mem(d + F1 + PZ, P.asm(f'org {d + PZ:#x}\njmp {d + PY:#x}'), capture=False),
                    code(d + F2 + PZ, 0x12)]
    if name == 'miss-inplace':
        out += [dict(P.zero(d + IDT, 0x1000), capture=False)]
    if name == 'alias-remap':
        out += [mem(d + F1, P.asm(f'org {d + GS:#x}\njmp {d + PY:#x}'), capture=False),
                code(d + F1 + PY, 0x11), code(d + F2 + PY, 0x12)]
    if name in LOW_CR3:
        out += [mem(d + GS, P.asm(f'org {d + GS:#x}\njmp {d + PY:#x}'), capture=False),
                mem(d + GS2, P.asm(f'org {d + GS2:#x}\njmp {d + PZ:#x}'), capture=False),
                mem(d + GS3, P.asm(f'org {d + GS3:#x}\njmp {d + PY:#x}'), capture=False),
                dict(P.zero(d + P.SAVE + 8, 8), capture=False)]
    if name in STUB_PROGRAMS:
        out += [mem(d + STUB['enter'], b'\x90', capture=False), mem(d + STUB['user'], b'\xff\xe3', capture=False), mem(d + STUB['exit'], b'\x90', capture=False),
                mem(d + STUB['back'], b'\x41\xff\xe4', capture=False), mem(d + STUB['S'], CODE(0x21), capture=False), mem(d + STUB['S'] + PY, CODE(0x22), capture=False)]
    if name in ('page-user', 'page-user-invlpg', 'low-cr3', 'smp-l1'):
        out += [dict(P.zero(d + IDT, 0x1000), capture=False)]
    if name == 'pf-global-remap':
        out += [dict(P.zero(d + IDT, 0xffe), capture=False)]
    if name == 'pge-slot-ctx':
        out += [mem(d + GS, P.asm(f'org {d + GS:#x}\njmp {d + PY:#x}'), capture=False),
                mem(d + F1 + PY, P.asm(f'org {d + PY:#x}\ntest edx, edx\njz .done\njmp {d + 0x5000:#x}\n.done:\nmov eax, 0x11\njmp r13'), capture=False),
                code(d + 0x5000, 0x22)]
    if name == 'dual-smc':
        out += [mem(d + GS, P.asm(f'org {d + GS:#x}\njmp {d + PY:#x}'), capture=False),
                code(d + F1 + PY, 0x11)]
    if name == 'smp-l1':
        out += links_memory('invlpg-large', i, n)
    if name in ('miss-step', 'miss-dr7', 'miss-event', 'hold-event', 'hold-lapic'):
        out += [dict(P.zero(d + MIDT, 0x1000), capture=False)]
    if name == 'miss-event':
        out += [mem(d + PN, b'\x90\x41\xff\xe4', capture=False)]
    if name in ('miss-step', 'miss-dr7'):
        out += [P.zero(d + LOGP, 0x40)]
    if name == 'miss-uc':
        out += [mem(d + UCX, b'\xff\x20', capture=False), mem(d + UCX2, b'\x48\x8b\x18\x41\xff\xe5', capture=False), mem(d + UCP, l1_pages(i)['A'].to_bytes(8, 'little'), capture=False)]
    if name == 'miss-ac':
        out += [mem(l1_pages(i)['FA'], P.asm('mov eax, [r15]\nmov eax, 1\njmp r13'), capture=False)]
    if name == 'fa-ro':
        out += [mem(d + FAUC, P.asm(f'mov rbx, {d + FARW:#x}\nmov rax, [rbx]\nmov [rbx], rax\nmov rbx, {d + FARO:#x}\nmov rax, [rbx]\nmov [rbx], rax\njmp r13'),
                    capture=False), dict(P.zero(d + FARW, 0x1000), capture=False), dict(P.zero(d + FARO, 0x1000), capture=False)]
    return out


def chunk_tables(name, i):
    """(table A overrides, table B overrides) of the chunk-1 programs for CPU i."""
    d = P.SYS_D(i)
    a, b = {}, {}
    if name == 'page-global':
        a[d] = b[d] = (d + F1) | P.LEAF | G
    if name == 'page-cross':
        b[d + 0x3000], b[d + 0x4000] = (d + PCX) | P.LEAF, (d + XA) | P.LEAF
    if name == 'miss-uc':
        a[d + UCP] = ((d + UCP) | P.LEAF) | 0x18
    if name in STUB_PROGRAMS:
        a.update({d + x: ((d + x) | P.LEAF) & ~US for x in (0x9000, STUB['back'], STUB['S'])})
    if name == 'alias-remap':
        a[d], a[d + GS] = (d + F1) | P.LEAF, (d + F1) | P.LEAF
        b[d], b[d + GS] = (d + F2) | P.LEAF, (d + F1) | P.LEAF
    if name == 'fa-ro':
        a[d + FARO] = ((d + FARO) | P.LEAF) & ~2
    if name == 'pf-global-remap':
        a[d] = (d + F1) | P.LEAF | G
        a[d + 0x4000] = (d + XA) | P.LEAF | G
    if name == 'pge-slot-ctx':
        a[d + 0x6000] = (d + F1) | P.LEAF | G
    if name == 'smp-l1':
        if i % 4 == 0:
            a[d] = (P.SYS_D(0) + F1) | P.LEAF | G
        elif i % 4 in (1, 3):
            a[d] = (P.SYS_D(0) + F1) | P.LEAF | (G if i % 4 == 3 else 0)
    return a, b


# Natemu-only values (QEMU cannot switch CPL, and the record's answers are natemu's): the registers each program ends with.
CHUNK_VALUES = {
    'page-global': {'r8': {1}, 'r9': {0x11}, 'r10': {0x12}, 'r12': {0x21}, 'r14': {0x22}},
    'page-user': lambda i, k: {'r8': {1}, 'r9': {P.SYS_D(i) + PY}, 'r10': {0x21}, 'r14': {0x11}},   # (r9: the faulted call leaves its target in rax)
    'page-user-invlpg': {'r8': {1}, 'r9': {0x12}, 'r10': {0x21}, 'rdi': {1}},
    'link-two-forms': {'r8': {0x11}, 'r9': {0x11}, 'r10': {0x11}},
    'alias-remap': {'r8': {0x11}, 'r9': {0x12}, 'r10': {0x11}, 'r12': {0x12}},
    'guard-local': {'r8': {0x11}, 'r9': {0x11}, 'r10': {0x11}, 'r14': {0x12}, 'r15': {0x11}},
    'guard-cr3': {'r8': {0x11}, 'r9': {0x11}, 'r10': {0x12}, 'r14': {0x12}, 'r15': {0x11}, 'rsi': {0x11}},
    'guard-invlpg': {'r8': {0x11}, 'r9': {0x11}, 'r10': {0x12}, 'r14': {0x12}, 'r15': {0x11}},
    'guard-flags': {'r8': {0x81}, 'r9': {0x81}, 'r10': {0x81}, 'r14': {0x40}, 'r15': {0x800}},
    'guard-hits': lambda i, k: {'r8': {0x11 * k}},
    'guard-kill': {'r8': {0x11}, 'r9': {0x11}, 'r10': {0x13}, 'r14': {0x13}},
    'miss-inplace': lambda i, k: {'r8': {1}, 'r9': {0x10}, 'r10': {l1_pages(i)['B']}},
    'guard-fast': {'r8': {0x11}, 'r9': {0x11}, 'r10': {0x11}, 'r14': {0x12}, 'r15': {0x15}},
    'guard-fast-unmapped': {},
    'guard-fast-nx': {},
    'guard-fast-pic': {'r8': {RV3}, 'r9': {1}, 'r10': {RV3}, 'rbp': {1}, 'r14': {RV3}, 'r15': {1}, 'rsi': {RV3 + YN}},
    'low-cr3': {'r8': {0x22}, 'r9': {0x22}, 'r10': {0x24}, 'rbp': {0x11}, 'r14': {0x24}, 'r15': {0x35}, 'rsi': {0x21}, 'rdi': {0x46}},
    'page-mark': {'r8': {1}, 'r9': {0x11}, 'r10': {0x41}},
    'page-size-check': {'r8': {1}, 'r9': {0x11}},
    'page-counts': lambda i, k: {'r8': {sum(range(k))}},
    'miss-system': lambda i, k: {'r8': {2 * k}},
    'miss-ac': {},
    'fa-ro': {},
    'hold-io': {'r8': {1}},
    'hold-pending': {'r8': {0x31}},
    'hold-event': lambda i, k: {'r14': {l1_pages(i)['A']}},
    'hold-lapic': lambda i, k: {'r14': {l1_pages(i)['A']}},
    'miss-uc': {'r8': {1}, 'r9': {1}},
    'miss-event': lambda i, k: {'r14': {l1_pages(i)['A']}},
    'pf-global-remap': {'r8': {1}, 'r9': {2}, 'r10': {0x100}, 'r12': {0x200}, 'r14': {2}},
    'pge-slot-ctx': {'r8': {0x11}, 'r9': {0x22}, 'r10': {2}, 'r12': {1}, 'r14': {2}},
    'dual-smc': {'r8': {0x100}, 'r9': {0x100}, 'r10': {0x200}, 'rbp': {0x200}, 'r14': {0x205}, 'r15': {0x205}, 'rsi': {0x11}, 'rdi': {0x15}},
    'smp-l1': lambda i, k: {0: {'r8': {1}, 'r9': {1}, 'r10': {2}}, 1: {'r8': {1}, 'r9': {2}, 'r10': {1}}, 2: {'r8': {1}, 'r9': {2}, 'r10': {2}}, 3: {'r8': {1}, 'r9': {2}, 'r10': {1}}}[i % 4],
}
# `page-check-keep` under the record: Y and Z are placed from F1's record. (`PAGE_VALUES` are the study resident's, where the walk answers.)
PAGE_VALUES_ON = {'page-check-keep': {'r8': {1}, 'r9': {0x11}, 'r10': {0x21}}}


# Natemu-only programs: (register, allowed values) per CPU; a function of the CPU for `walk`. In `global` the architecture
# allows either frame for r9 and r10 (a kept global entry, or a miss); natemu keeps the block found global (K1), so 1.
EITHER = {
    'no-invlpg': {'r8': {1}, 'r9': {1, 2}, 'r10': {2}},
    'global': {'r8': {1}, 'rbx': {1}, 'r9': {1}, 'r10': {1}, 'r12': {2}, 'rsi': {1}, 'rdi': {1, 2}, 'rbp': {2}},
    'walk': lambda i, k: {'r8': {walk_at(i)[0] | 7}, 'r9': {walk_at(i)[0] | 0x27}, 'r10': {walk_at(i)[0] | 0x27}},
    'pf-remap': {'r8': {1}, 'r14': {1}, 'r9': {2}},
    # K rounds of five runs, one #NM and two #XM, then a last run under A.
    # (Two-way L1: rbp = Q3's three runs (0x300) and its run after the remap (0x400); r11 = Q1 + Q2 + Q3 (0x311) after each of the
    # 8 K + 1 calls under a context.)
    'contexts': lambda i, k: {'r8': {5 * k + 1}, 'r14': {k}, 'r15': {2 * k}, 'r9': {2}, 'r10': {3}, 'r12': {4}, 'rbx': {3}, 'rsi': {0x30}, 'rdi': {0x20},
                              'rbp': {0xd00}, 'r11': {(8 * k + 1) * 0x311}},
    # Perf chunk 8: natemu's choice where the architecture allows either (r9 of `place-global`, `invlpg-page`, `local-gpa`).
    'place-global': {'r8': {1}, 'r9': {1}, 'r10': {2}, 'r12': {0x100}, 'rsi': {0x200}, 'rdi': {3}, 'rbp': {1}},
    'invlpg-page': {'r8': {3}, 'r9': {3}, 'r10': {2}},
    'local-gpa': {'r9': {2}, 'r10': {1}},
    'invlpg-large': {'r8': {1}, 'rbx': {0x22}, 'r9': {2}, 'r10': {1}},
    'pf-large': {'r8': {1}, 'r14': {1}, 'r9': {2}},
    **{n: {'r8': {v}, 'r12': {v}, 'r10': {v}, 'r14': {1}, 'r9': {2 * v}} for n in RELIST for v in [0x100 if n in ('pf-relist-cross', 'pf-relist-straddle') else 1]},
    'large-alias': {'r10': {1}, 'r8': {1}, 'r9': {2}},
    'large-reval': {'r8': {1}, 'r10': {1}, 'r9': {2}},
    **{f'large-{m}': {'r8': {m}, 'r9': {2}} for m in LM},
    **{name: reuse_either(name) for name in (*REUSE, 'l1-pic', 'miss-pic', 'indirect-sites', 'pic-global-nonpoison', *POOL, 'probe-share')},
    # CPUID leaves differ from QEMU's: natemu only. Per round (K rounds): A once (and again at the end unless -x), B, and the
    # CPUID's way into B (eax = 2 from B's own code).
    'l1-dup': lambda i, k: {'r8': {k}, 'r9': {2 * k}, 'r10': {2 * k}, 'r12': {k}},
    'l1-dup-x': lambda i, k: {'r8': {k}, 'r9': {2 * k}, 'r10': {2 * k}, 'r12': {2 * k}},
    'regions': {'r8': {6}, 'r9': {RG_VALUE + 6}},
    'store-pic': {'r8': {RV1}, 'r12': {RV3}},
    'pic-abs-alias': {'r8': {RV1 + 0x2000407}, 'r9': {RV3 + 0x2000407}},
    'regions-guard': lambda i, k: {'r10': {0x12}, 'r14': {k}, 'r9': {RG_VALUE + 3}},
    'hint-reset': {'r8': {12}},
    **{n: PAGE_VALUES_ON.get(n, PAGE_VALUES[n]) for n in PAGE_PROGRAMS},
    **{n: CHUNK_VALUES[n] for n in CHUNK_VALUES},
}


def program(name, n, k):
    out = {'format': 'natemu-smp-v1', 'name': f'k1-{name}@{n}', 'ncpu': n, 'system': True, 'bodies': [], 'cpus': [], 'memory': [], 'params': {}}
    for i in range(n):
        d = P.SYS_D(i)
        a = {d: (d + F1) | P.LEAF | (0x100 if name in ('global', 'place-global', 'local-write', 'page-global', 'pf-relist-global', 'link-two-forms') else 0), d + 0x4000: (d + XA) | P.LEAF}
        if name == 'place-global':
            a[d + 0x3000] = (d + 0x3000) | P.LEAF | G
        if name in ('straddle', 'pf-relist-straddle'):
            a[0x200000] = (d + XA) | P.LEAF
        b = {d: (d + F2) | P.LEAF}
        ca, cb = chunk_tables(name, i)
        a, b = {**a, **ca}, {**b, **cb}
        out['bodies'].append(P.body(P.SYS_CODE(i), P.sys_text(i, bodies(k, i, n)[name])))
        out['cpus'].append(dict(P.cpu(i, P.SYS_CODE(i)), cpl=0, **({'switches': [(d + STUB['enter'], 3), (d + STUB['exit'], 0)]} if name in STUB_PROGRAMS else {}),
                                                       **({'posts': [(d + PN, EVENT)], 'quiet': True} if name == 'miss-event' else {})))
        tb = P.sys_tables(i, 1, n, b)
        extra = []
        if name == 'walk':
            # Table B's page directory: region 0 as before, region 1 (0x200000-0x3fffff) through Q (A set: only the leaf's
            # A is clear); Q holds `mov rax, imm64` (imm64 = Q's own leaf PTE, A clear) and `jmp r13`.
            q, pte, _ = walk_at(i)
            base = P.SYS_T(i, 1)
            tb = [r for r in tb if r['addr'] != f'0x{base + 0x2000:x}']
            extra.append({'addr': f'0x{base + 0x2000:x}', 'data': b''.join((t | 0x27).to_bytes(8, 'little') for t in (base + 0x3000, q)).hex()})
            page = bytearray(0x1000)
            page[pte - 2:pte + 11] = b'\x48\xb8' + (q | 7).to_bytes(8, 'little') + P.asm('jmp r13')
            extra.append({'addr': f'0x{q:x}', 'data': page.hex()})
        else:
            extra += [{'addr': f'0x{d + x:x}', 'data': TAIL(k).hex()} for k, x in ((1, XA), (2, XB), (3, XC))]
        if name in ('straddle', 'pf-relist-straddle'):
            extra += [{'addr': f'0x{P.sys_leaf(i, 0, 0x1ff000):x}', 'data': (0x1ff000 | P.LEAF).to_bytes(8, 'little').hex(), 'capture': False}]
            extra += [{'addr': '0x1ffffe', 'data': 'b800', 'capture': False}] if i == 0 else []   # shared by every CPU
        if name == 'pf-remap':
            extra += [dict(P.zero(d + IDT, 0x1000), capture=False)]
        if name in RELIST and name != 'pf-relist-large':   # (not over `cross`'s first instruction bytes at d + 0x3ffe)
            extra += [dict(P.zero(d + IDT, 0xffe), capture=False)]
        if name == 'contexts':
            extra += [dict(P.zero(d + IDT, 0x1000), capture=False), {'addr': f'0x{d + CX:x}', 'data': P.asm('addss xmm0, xmm1\nmov eax, 1\njmp r13').hex()},
                      {'addr': f'0x{d + CD:x}', 'data': b''.join(m.to_bytes(4, 'little') for m in CTX_MXCSR).hex(), 'capture': False},
                      {'addr': f'0x{d + CW1:x}', 'data': P.asm('mov eax, 2\njmp r13').hex()}, {'addr': f'0x{d + CW2:x}', 'data': P.asm('mov eax, 4\njmp r13').hex()},
                      {'addr': f'0x{P.SYS_T(i, 0) + 0x2000 + 8 * (LP >> 21):x}', 'data': (LF1 | 0x80 | P.LEAF).to_bytes(8, 'little').hex(), 'capture': False}]
            extra += [{'addr': f'0x{f + at:x}', 'data': P.asm(f'mov eax, {k}\njmp r13').hex()}
                      for f, at, k in ((LF1, CQ1, 1), (LF1, CQ2, 0x10), (LF2, CQ2, 0x20), (LF1, CQ3, 0x300), (LF2, CQ3, 0x400))] if i == 0 else []
        out['memory'] += P.sys_tables(i, 0, n, a) + tb + [
            P.zero(d, 0x1000), {'addr': f'0x{d + F1:x}', 'data': CODE(1).hex()}, {'addr': f'0x{d + F2:x}', 'data': CODE(2).hex()},
            {'addr': f'0x{d + 0x3ffe:x}', 'data': 'b800'}, dict(P.zero(d + P.SAVE, 8), capture=False)] + (extra + links_memory(name, i, n) + (reuse_memory(name, i) if name in REUSE or name in POOL or name in ('l1-pic', 'miss-pic', 'indirect-sites', 'probe-share', 'store-pic', 'pic-abs-alias', 'pic-global-nonpoison', 'dual-smc') else [])
            + (regions_memory(i) if name == 'regions' else []) + (regions_guard_memory(i) if name == 'regions-guard' else []) + (l1_memory(name, i) if name in L1_ALL or name in CHUNK_MISS else []) + chunk_memory(name, i, n)
            + (reuse_memory(name, i) if name == 'guard-fast-pic' else [])
            + (page_memory(name, i) if name in PAGE_PROGRAMS else []))
    return out


# ---- The independent review's adversarial programs (QEMU-compared unless in ADV_EITHER) ----------------------------------

# nx-invlpg/nx-cr3: NX set by a PTE change + INVLPG / + CR3 reload: the next fetch faults (#PF 0x11, CR2 = V); smep: SMEP set
# (a global flush): a supervisor fetch from the user page faults; us-invlpg: V made user + INVLPG under SMEP faults;
# self-invlpg/self-cr3/self-pge: code that remaps its own page then invalidates (INVLPG, CR3 reload, PGE toggle): the next
# round runs from the new frame; xmc-shared: one frame at V in A and V2 in B, rewritten: both run the new bytes;
# mixed-g0/mixed-g1: an instruction crossing between a global and a non-global page: after a CR3 load, the new bytes;
# pf-fetch: a fetch #PF elsewhere on V's page, the handler remaps V without INVLPG: V then runs F2's bytes.
XD, G, US = 1 << 63, 0x100, 4


def adv_idt(d):
    return (f'    lea rax, [rel .h]\n    mov [{d + IDT + 0xe0:#x}], ax\n    mov word [{d + IDT + 0xe2:#x}], 8\n'
            f'    mov word [{d + IDT + 0xe4:#x}], 0x8e00\n    shr rax, 16\n    mov [{d + IDT + 0xe6:#x}], ax\n    shr rax, 16\n'
            f'    mov [{d + IDT + 0xe8:#x}], eax\n    mov word [{d + IDT + 0x800:#x}], 0xfff\n    mov rax, {d + IDT:#x}\n'
            f'    mov [{d + IDT + 0x802:#x}], rax\n    lidt [{d + IDT + 0x800:#x}]\n    xor r14d, r14d\n    xor r15d, r15d\n')

# #PF handler that records the error code (r14) and CR2 (r15) and resumes at r13 (the call's return label).
TO_R13 = '.h:\n    pop r14\n    mov r15, cr2\n    mov [rsp], r13\n    iretq\n'


def adv_call(tag, to):
    return f'    lea r13, [rel .c{tag}]\n    mov rax, {to:#x}\n    jmp rax\n.c{tag}:\n'


def adv_setup(i):
    """(body text, A overrides, B overrides, extra memory) per program for CPU i."""
    d = P.SYS_D(i)
    V, F1, F2 = d, d + 0x1000, d + 0x2000
    la = lambda va: P.sys_leaf(i, 0, va)
    put = lambda va, val: f'    mov rax, {val:#x}\n    mov [{la(va):#x}], rax\n'
    inv = lambda va: f'    mov rax, {va:#x}\n    invlpg [rax]\n'
    cr3 = lambda t: f'    mov rax, {P.SYS_T(i, t):#x}\n    mov cr3, rax\n'
    cr4 = lambda op, bit: f'    mov rax, cr4\n    {op} rax, {bit}\n    mov cr4, rax\n'
    end = '    jmp .end\n'
    code_mem = lambda va, data: {'addr': f'0x{va:x}', 'data': data.hex()}
    p = {}
    # NX applied by PTE change + INVLPG / + CR3 reload: the next fetch faults (#PF 0x11, CR2 = V).
    for name, flush in (('nx-invlpg', inv(V)), ('nx-cr3', cr3(0))):
        p[name] = (adv_idt(d) + adv_call(0, V) + '    mov r8, rax\n' + put(V, F1 | P.LEAF | XD) + flush + adv_call(1, V) + '    mov r9, rax\n'
                   + put(V, F1 | P.LEAF) + inv(V) + adv_call(2, V) + '    mov r10, rax\n' + end + TO_R13 + '.end:\n',
                   {V: F1 | P.LEAF}, {}, [code_mem(F1, CODE(1))])
    # SMEP on (global flush): a supervisor fetch from the user page V faults; off again: runs.
    p['smep'] = (adv_idt(d) + adv_call(0, V) + '    mov r8, rax\n' + cr4('bts', 20) + adv_call(1, V) + '    mov r9, rax\n' + cr4('btr', 20)
                 + adv_call(2, V) + '    mov r10, rax\n' + end + TO_R13 + '.end:\n', {V: F1 | P.LEAF}, {}, [code_mem(F1, CODE(1))])
    # SMEP on, V supervisor: runs; V made user + INVLPG: faults; supervisor again + INVLPG: runs.
    p['us-invlpg'] = (adv_idt(d) + cr4('bts', 20) + adv_call(0, V) + '    mov r8, rax\n' + put(V, F1 | P.LEAF) + inv(V) + adv_call(1, V)
                      + '    mov r9, rax\n' + put(V, F1 | P.LEAF & ~US) + inv(V) + adv_call(2, V) + '    mov r10, rax\n' + cr4('btr', 20)
                      + end + TO_R13 + '.end:\n', {V: F1 | P.LEAF & ~US}, {}, [code_mem(F1, CODE(1))])
    # Code that remaps its own page then INVLPGs it (or reloads CR3, or toggles PGE): the instruction after runs from the
    # new frame, round 2, after round 1 cached it from the old one.
    L, G1, G2 = d + 0x8000, d + 0x9000, d + 0xa000
    def selfcode(k, tail):
        return P.asm(f'bits 64\n{tail}\n    mov eax, {k}\n    jmp r13\n')
    inv_tail = f'    mov [{la(L):#x}], rbx\n    mov rax, {L:#x}\n    invlpg [rax]'
    p['self-invlpg'] = ('    mov rbx, %#x\n' % (G1 | P.LEAF) + adv_call(0, L) + '    mov r8, rax\n' + '    mov rbx, %#x\n' % (G2 | P.LEAF) + adv_call(1, L)
                        + '    mov r9, rax\n', {L: G1 | P.LEAF}, {}, [code_mem(G1, selfcode(1, inv_tail)), code_mem(G2, selfcode(2, inv_tail))])
    cr3_tail = '    mov rax, rbx\n    mov cr3, rax'
    p['self-cr3'] = (f'    mov rbx, {P.SYS_T(i, 0):#x}\n' + adv_call(0, L) + '    mov r8, rax\n' + f'    mov rbx, {P.SYS_T(i, 1):#x}\n' + adv_call(1, L)
                     + '    mov r9, rax\n' + f'    mov rbx, {P.SYS_T(i, 0):#x}\n' + adv_call(2, L) + '    mov r10, rax\n',
                     {L: G1 | P.LEAF}, {L: G2 | P.LEAF}, [code_mem(G1, selfcode(1, cr3_tail)), code_mem(G2, selfcode(2, cr3_tail))])
    pge_tail = f'    mov [{la(L):#x}], rbx\n    mov rax, cr4\n    btc rax, 7\n    mov cr4, rax\n    btc rax, 7\n    mov cr4, rax'
    p['self-pge'] = (cr4('bts', 7) + '    mov rbx, %#x\n' % (G1 | P.LEAF | G) + adv_call(0, L) + '    mov r8, rax\n' + cr3(0) + adv_call(1, L) + '    mov r9, rax\n'
                     + '    mov rbx, %#x\n' % (G2 | P.LEAF | G) + adv_call(2, L) + '    mov r10, rax\n' + cr4('btr', 7),
                     {L: G1 | P.LEAF | G}, {}, [code_mem(G1, selfcode(1, pge_tail)), code_mem(G2, selfcode(2, pge_tail))])
    # One frame at V in A and at V2 in B: both blocks cached, the frame rewritten through its identity alias under A, both
    # linear addresses run the new bytes.
    V2 = d + 0x8000
    code3 = int.from_bytes(CODE(3)[:8], 'little')
    p['xmc-shared'] = (adv_call(0, V) + '    mov r8, rax\n' + cr3(1) + adv_call(1, V2) + '    mov r9, rax\n' + cr3(0) + adv_call(2, V) + '    add r8, rax\n'
                       + f'    mov rax, {code3:#x}\n    mov [{F1:#x}], rax\n' + adv_call(3, V) + '    mov r10, rax\n' + cr3(1) + adv_call(4, V2)
                       + '    mov r12, rax\n' + cr3(0),
                       {V: F1 | P.LEAF}, {V2: F1 | P.LEAF}, [code_mem(F1, CODE(1))])
    # An instruction crossing from a global page into a non-global one (and the reverse): after a CR3 load to B, which maps
    # the second page elsewhere, the new bytes (the block is not global).
    S0, S1, XA, XB = d + 0xb000, d + 0xc000, d + 0xd000, d + 0xe000
    tail = lambda k: bytes([k, 0, 0]) + P.asm('jmp r13')
    for name, g0, g1 in (('mixed-g0', G, 0), ('mixed-g1', 0, G)):
        p[name] = (cr4('bts', 7) + adv_call(0, S1 - 2) + '    mov r8, rax\n' + cr3(0) + adv_call(1, S1 - 2) + '    mov r9, rax\n' + cr3(1) + adv_call(2, S1 - 2)
                   + '    mov r10, rax\n' + cr3(0) + cr4('btr', 7),
                   {S0: S0 | P.LEAF | g0, S1: XA | P.LEAF | g1}, {S0: S0 | P.LEAF | g0, S1: XB | P.LEAF | g1},
                   [code_mem(S1 - 2, b'\xb8\x00'), code_mem(XA, tail(1)), code_mem(XB, tail(2))])
    # A fetch #PF at another RIP of V's page (V's block current): the handler maps V to F2 without INVLPG and resumes; the
    # #PF invalidated V's translations, so V then runs F2's bytes.
    resume = '.h:\n    mov rax, %#x\n    mov [%#x], rax\n    inc r14\n    add rsp, 8\n    iretq\n' % (F2 | P.LEAF, la(V))
    p['pf-fetch'] = (adv_idt(d) + adv_call(0, V) + '    mov r8, rax\n' + put(V, F1 | P.LEAF & ~1) + adv_call(1, V + 0x10) + '    mov r9, rax\n'
                     + adv_call(2, V) + '    mov r10, rax\n' + end + resume + '.end:\n',
                     {V: F1 | P.LEAF}, {}, [code_mem(F1, CODE(1) * 2), code_mem(F2, CODE(2) * 2)])
    p.update(fa_setup(i))
    return p


def fa_setup(i):
    """Fault-around plan chunk 1 (writable on a read when D = 1; docs/restructure/fault-around-plan.md 3.7, section 7), CPL 0, compared with QEMU
    (the natemu counters they assert are in `STAT_EXACT` and `UC_STEPS`). N (linear d + 0x8000) maps the frame G1 or itself:
    - `fa-read-code`: N (D = 1, holding `mov eax, 1; jmp r13`) called (the frame marked), read as data (the frame holds translations: read-only,
      no writable bit, no `code_written`), a store changes the code to `mov eax, 2`, called again: 2 (QEMU's). `fa-read-code-r` stops after the
      read: the read takes no code-write path (`invalidations` and `steps` 0).
    - `fa-read-smc`: the other order. N read first (not yet translated: writable, the bit set), called (the mark resets this vCPU's shadows),
      stored into, called: 2. A read that set no bit would leave the writable shadow and call 1.
    - `fa-ad0`: N with A = D = 0 read (the walk sets A only, PTE read back), then written (a second abort: the walk sets D once; read back),
      written again (PTE unchanged): a writable read install ignoring D would leave D clear. One upgrade abort (`upgrades` 1).
    - `fa-rw`: a D = 1 page read, written, read back; and a page-crossing read and store over two D = 1 pages: no upgrade abort (`upgrades` 0).
    - `fa-ro-wp`: R (R/W = 0, A = 1, D = 1): with CR0.WP = 1 a read then a write: #PF error 3 (r8) at CR2 = R (r9); WP = 0: the read installs
      writable and the write succeeds; WP = 1 again: #PF 3 (r10). A rule that ignored R/W or WP lets the first write through.
    - `fa-wt`: N PWT (PAT entry 1 = WT), D = 1: INVLPG N, a read (read-only: not WB or WC), a store (runs alone: `uncached_steps` 1), a read back.
      A rule that ignored the memory type lets the store run natively (0)."""
    d = P.SYS_D(i)
    N, G1, M = d + 0x8000, d + 0x9000, d + 0xa000
    la = lambda va: P.sys_leaf(i, 0, va)
    inv = lambda va: f'    mov rax, {va:#x}\n    invlpg [rax]\n'
    mem = lambda at, size=0x1000: dict(P.zero(at, size))
    n1, code1 = {N: G1 | P.LEAF}, [{'addr': f'0x{G1:x}', 'data': CODE(1).hex()}]
    read_n = f'    mov r10, [{N:#x}]\n'
    smc = f'    mov byte [{N + 1:#x}], 2\n'
    probe = lambda tag, insn: f'    lea r13, [rel .t{tag}]\n    {insn}\n.t{tag}:\n'
    p = {}
    p['fa-read-code-r'] = (adv_call(0, N) + '    mov r8, rax\n' + read_n + adv_call(1, N) + '    mov r9, rax\n', n1, {}, code1)
    p['fa-read-code'] = (adv_call(0, N) + '    mov r8, rax\n' + read_n + smc + adv_call(1, N) + '    mov r9, rax\n', n1, {}, code1)
    p['fa-read-smc'] = (read_n + adv_call(0, N) + '    mov r8, rax\n' + smc + adv_call(1, N) + '    mov r9, rax\n', n1, {}, code1)
    p['fa-ad0'] = (f'    mov rbx, [{N:#x}]\n    mov r8, [{la(N):#x}]\n    mov qword [{N + 8:#x}], 0x55\n    mov r9, [{la(N):#x}]\n'
                   f'    mov qword [{N + 16:#x}], 0x66\n    mov r10, [{la(N):#x}]\n    mov r12, [{N + 8:#x}]\n',
                   {N: (G1 | P.LEAF) & ~0x60}, {}, [mem(G1)])
    p['fa-rw'] = (f'    mov rbx, [{N:#x}]\n    mov qword [{N + 8:#x}], 0x1122\n    mov r8, [{N + 8:#x}]\n    mov rax, [{N + 0xffc:#x}]\n    mov r9, rax\n'
                  f'    mov rax, 0x0123456789abcdef\n    mov [{N + 0xffc:#x}], rax\n    mov r10, [{N + 0xffc:#x}]\n    mov r12, [{N + 0x1000:#x}]\n'
                  f'    mov rbx, [{M:#x}]\n    mov [{M:#x}], rbx\n',
                  {}, {}, [mem(N, 0x3000)])
    wp = lambda on: f'    mov rax, cr0\n    {"bts" if on else "btr"} rax, 16\n    mov cr0, rax\n'
    p['fa-ro-wp'] = (adv_idt(d) + f'    mov rbx, [{N:#x}]\n' + probe(0, f'mov qword [{N + 8:#x}], 0x77') + '    mov r8, r14\n    mov r9, r15\n'
                     + '    xor r14d, r14d\n' + wp(False) + f'    mov rbx, [{N:#x}]\n' + probe(1, f'mov qword [{N + 8:#x}], 0x77') + wp(True)
                     + probe(2, f'mov qword [{N + 16:#x}], 0x88') + '    mov r10, r14\n    jmp .end\n' + TO_R13 + '.end:\n',
                     {N: (N | P.LEAF) & ~2}, {}, [mem(N)])
    p['fa-wt'] = (inv(N) + f'    mov rbx, [{N:#x}]\n    mov qword [{N + 8:#x}], 0x1234\n    mov r8, [{N + 8:#x}]\n    mov r9, rbx\n',
                  {N: (G1 | P.LEAF) | 8}, {}, [mem(G1)])
    return p

# natemu-only: allowed (r8, r9, r10, r14) tuples per CPU (a fetch #PF may or may not be taken: QEMU's TLB holds V)
# `mixed-g1` (page record, SDM Vol.3 4.10.4.1): S1 is global, so its translation survives the CR3 load to B, where it is mapped elsewhere:
# the block crossing from S0 into S1 may run the old frame (0x100, from the global record) or the new one (0x200, QEMU's).
ADV_EITHER = {'pf-fetch': {(1, 1, 1, 0), (1, 2, 2, 1)}, 'mixed-g1': {(0x100, 0x100, 0x100, 0), (0x100, 0x100, 0x200, 0)}}


def adv_program(name, n):
    out = {'format': 'natemu-smp-v1', 'name': f'adv-{name}@{n}', 'ncpu': n, 'system': True, 'bodies': [], 'cpus': [], 'memory': [], 'params': {}}
    for i in range(n):
        d = P.SYS_D(i)
        text, a, b, extra = adv_setup(i)[name]
        out['bodies'].append(P.body(P.SYS_CODE(i), P.sys_text(i, text)))
        out['cpus'].append(dict(P.cpu(i, P.SYS_CODE(i)), cpl=0))
        out['memory'] += P.sys_tables(i, 0, n, a) + P.sys_tables(i, 1, n, b) + [dict(P.zero(d + IDT, 0x1000), capture=False),
                                                                               dict(P.zero(d + P.SAVE, 8), capture=False)] + extra
    return out
