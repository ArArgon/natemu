#!/usr/bin/env python3
"""U4's new K1 cases: the concurrency gaps of the unified code store (docs/restructure/kde-desktop-plan.md, U4 "New K1
cases"; what each attacks: docs/restructure/shared-code-plan.md sections 4, 6, 6a and 9).

    tests/system/run_u4.py --fexc FEXC --out DIR --case CASE [--variant V] [--cpus 1 2 4] [--blocks 0 1]
        [--strict-counters] [--mutate]

Every case is a small bare-metal CPL 0 program per vCPU (K1's program driver, `run-program`), run at each `--cpus` count
and each block size limit of `--blocks` (0: the default). Each vCPU first loads its own page tables (identity 4 KiB pages
for 0x100000-0x1fffff, where all code lives; one identity 2 MiB page for 0x200000-0x3fffff, the data), its IDT (#DB
counts and records its RIP and resumes with RF; vector 0x50, the IPI, is counted; vector 0x80 ends compat32 code) and
x2APIC. The verdict is the guest-visible oracle only: values, checksums, #DB taken, every vCPU at its end within the
run's timeout (forward progress). A run's results are in its registers.

Cases (vCPU 0 is the writer or coordinator; the others are readers):
- `xsmc-storm`: the writer cycles the immediate of F (`mov eax, imm32; ret`) through 1..K, calling F after each store
  (same-CPU self-modifying code: exactly the value just stored); readers call F in a loop: the value never goes backwards
  and never exceeds the immediate read as data right after; after the writer's IPI handshake (SDM 9.1.3's protocol)
  each reader's next call returns K. Variants by the way into F or the write: `direct` (a cross-page direct call),
  `in-page` (through S on F's page: a local link), `checked` (through A on another page, `jmp F`; absolute code at CPL 0:
  a checked link), `guarded` (the same with the readers at CPL 3: guard A, which needs user code on non-global leaves), `computed`
  (`call rax`), `crossing` (the immediate on the second page of a block crossing pages), `ram-alias` (the immediate
  written by an 8-byte store crossing the page end: the resident's split store through the RAM alias, `rechecked`),
  `dma` (the host rewrites it, windowless DMA: `--s3b-test store-dma`, io-test-hooks build; values 1, 0x100, 0x200)
  and `one-region` (a store of one region capped at one chunk of code, one of records and 64 lookup slots, which the
  dead copies fill: reclamation all the time; K = 1500).
- `herd`: all vCPUs released at once into the same never-seen chain of 512 tiny functions (`rol; add; jmp`), the
  checksum exact, six rounds, the store flushed between them (vCPU 0 arms and disarms DR7).
- `link-peer`: S (`inc r8; test r14, r14; jnz T; ret`, T on S's page). The readers loop S without taking the exit while
  vCPU 0 places T and links S to it; then the readers take the exit M times: exact counts.
- `spec-mix`: every vCPU runs the same compat32 function SF (`fld st0; fadd st0, st2; fistp; add esi; ret`) at CPL 3 with
  a different x87 stack depth (2 or 3: another x87 guess, D11): each vCPU's sum is its own reference.
- `bp-adopt`: vCPU 0 places A (`add r8, 1; jmp B`) and B and links A to B, and keeps calling A; vCPU 1 arms DR0 at
  B's second instruction and calls A: #DB there each time, at that RIP; disarmed, none. Nobody else takes a #DB.
- `guard-xkill`: readers call A on page PA (`jmp B`, B on page PB, absolute code) while the writer stores into PB, a data
  word each round and B's immediate every eighth: the storm's oracle. `base` at CPL 0 (checked links); `user` with the
  readers at CPL 3 (guarded links, and guard misses into the killed B); `wrap` as `user` with B's page preset to
  generation 0xFFFC before anyone executes from it (`--s3b-test gen-preset`, io-test-hooks build): its low 16 bits wrap
  at the fourth kill. `pic` (U6) as `user` with A's and B's frames mapped at two more places and the readers calling A
  at those two in turn: the second place makes position-independent translations of A and B, A's link to B is a
  guarded one into B's translation (its stub takes the page from x0), and the kills leave dead stubs of both kinds.
  `far` (U6) as `user` in a store of four regions that take one chunk of code each (`debug.store.region_chunks`), and
  under `debug.translation.guard_far_test`, which takes every dead stub's live successor as out of `b` reach (the store's own
  placement does so only when a copy lands two regions on, which depends on which vCPU places it): each dead stub is
  then made checked, its miss's last word `b` its context's dispatcher slot in its own region's head, and passes
  through it no longer trap. Strict: `guard_checked` >= 1, `guard_forwards` <= 0, `forward_none.far` at most 4 a
  vCPU (a stub's first misses, before it is made checked; without it every call through the dead stub is one) and
  `guard_miss_dead` at most 4 per kill and vCPU; `debug.translation.check_links` set, every vCPU's `check_links` must pass (the host accepts the checked word only at a
  dead stub, to its own context's slot). `far-pic` the same over `pic`'s layout (the position-independent stub's
  miss word, +52); `far-global` at CPL 0 with A's and B's frames at upper-half addresses through global leaves (CR4.PGE
  set), so A's link to B is guarded by the global-page code TLB and the dead stubs are global ones.
- `xas-link`: every vCPU has its own CR3; S (`jmp T`, T on the next page) maps the same frame in every space, T's page
  another frame per vCPU (`mov eax, 0x5000 + v; ret`): each vCPU calls S K times and gets its own T every time. `base`
  at CPL 0 (checked links), `user` at CPL 3 (guarded).

- `spin-link` (U6): the other vCPUs spin in one linked block with interrupts off (`inc; cmp [flag], 0; je`): they never
  pass their residents. vCPU 0 then runs code nobody has run (`call F; dec; jnz`, F on another page) M times: exact
  count. Its links are into code newer than the spinners' last entry, so they wait for the spinners (`synced` against
  `stamp`); a spinner that has stayed in generated code too long is kicked through its resident, and the links are
  made: `link_trips` stays far below M (without the kick every iteration is a linker trip), `synced_kicks` >= 1.
- `gtlb` (U6, the global-page code TLB): S (`jmp T`, T on the next page) and T (`mov eax, imm; ret`) at upper-half
  addresses through global leaves, every vCPU with its own tables (S's frame the same everywhere), at CPL 0: S's link
  to T is guarded by the global-page code TLB. vCPU 0 maps T's page to frame A and frame B in turn, K times, and
  after each change drops the old translation, by INVLPG one round and by clearing and setting CR4.PGE the next
  (SDM Vol.3 4.10.4.1), then calls S twice: T's value must be the new frame's both times (a global-page entry that
  outlived the flush would enter the old frame's T). The other vCPUs, whose T stays frame A's, call S M times, loading
  CR3 before each call: frame A's value every time, whatever vCPU 0 does to its own TLB (no shared word moves for one
  vCPU's TLB event), and nearly every call through the stub (global-page entries survive CR3 loads: bounded guard
  misses). `base`: 4 KiB global leaves. `large`: S and T under one 2 MiB global leaf; vCPU 0 swaps the leaf for a
  page table whose only difference is T's page, and back. Leaving the leaf, its INVLPG names the region's first page,
  not T's (it drops the large translation: every slot the leaf filled); leaving the table, T's own page.

- `l1-direct` (U6, docs/restructure/u6-locks.md: L1 entries that enter a user guarded block's body in a low-CR3
  period): every vCPU at CPL 3 with its own tables calls T and W (`mov eax, imm; ret`, user pages, one frame each)
  through computed calls, so through its L1. Each of K rounds it maps T's page to the other of two frames by a store
  into its page table and drops the old translation at CPL 0 (INT 0x81: INVLPG and a CR3 load in turn), and stores the
  round into W's immediate (a kill of W's frame); T must return the new frame's value and W the round, twice each. An
  entry that outlived the INVLPG, the CR3 load or the kill would run the old code. `base`: `debug.pcid.low_cr3 = "always"`
  (every such fill enters the body; strict on `l1_direct_fills` and on the entries emptied by each event); `off`:
  `debug.pcid.low_cr3 = "off"` (the stubs; no such fill); `rate`: the vCPU's own rule: a period begins after its warm-up's
  CR3 loads and a second without one (strict on `low_cr3_entries`), and the rounds' loads end it.

- `sys-drop` (U7, docs/restructure/u7-compat.md: the decode cache of `sys_fast` and the fast miss path, whose
  entries INVLPG and #PF empty by region): every vCPU at CPL 3 with its own tables calls T (`jmp $+2; int N; ret`,
  a user page) at its first byte, so the INT is a literal exit's target (`sys_fast`), and at the INT itself, so it is
  a computed exit's (the fast miss path), twice each. The page's two frames differ in N alone (0x82, 0x83: handlers
  that load eax with their own value). Each of K rounds maps the page to the other frame and drops the old
  translation at CPL 0 (INT 0x81: INVLPG and a CR3 load in turn). A decode that outlived either would run the old
  frame's INT. `off`: under `debug.pcid.low_cr3 = "off"`, the same oracle.
- `alias-chain` (U7, docs/restructure/u7-io5.md: the shared L2's probe chains): one function's frame mapped at 200
  linear pages in every vCPU's tables (what a frame of libc is to the processes that exec it). Each of 30 rounds a
  vCPU loads CR3 (its L1 empties) and calls the function at every one of them through a computed call: its value each
  time. Every call is then a lookup in the shared L2, and the counters say what a lookup reads: its own record
  (`l2_read.lookup` against `l2_finds.lookup`), not every alias of the frame; a publication reads no alias; and the
  aliases are copies of a template (`reuse.copies`), found without a probe chain of them.

- `cr3-list` (U7, docs/restructure/u7-cr3.md: a global L1 entry is not on the list a CR3 load walks): every vCPU at
  CPL 0 with its own tables calls T (`mov eax, imm; ret`, an upper-half page) through computed calls, so through its
  L1, and each of K rounds takes T's page through five steps by stores into its page table: (a) frame A through a
  non-global leaf, INVLPG; (b) the same frame through a global leaf, INVLPG (the L1 slot, on the list since (a), now
  holds a global entry); (c) a CR3 load (the entry stays, SDM Vol.3 4.10.4.1, and its slot leaves the list); (d) frame B
  through a non-global leaf, INVLPG (the global entry, no longer listed, is found by its linear chain; the slot's new
  entry must be listed again); (e) frame A, non-global, and a CR3 load alone. T must return the mapped frame's value
  after every step: an entry of (d) that the list had lost would outlive (e)'s CR3 load and run frame B's T.

- `flush-stubs` (a full flush keeps the L1 entries that enter guard stubs): every vCPU at CPL 3 with its own tables calls
  T (`mov eax, imm; ret`, a user page) through a computed call, so through its L1. Each of K rounds it maps T's page to
  frame A, to frame B or to nothing, by a store into its page table and no INVLPG, and asks for one full flush (INT 0x81:
  CR4.PGE toggled, INVPCID type 2, a Hyper-V flush of every address space, an MTRR rewritten: natemu flushes there,
  the SDM does not ask it), every pair of the two in turn; T must then return the mapped frame's value, or fault, twice.
  `base`: absolute code; `pic`: position-independent translations (both frames run at two other places first). Strict: a
  guard miss a round, so the call after the flush went through the L1 entry the flush kept. Each also runs on the
  `link-check` resident. A resident whose `tlb(true)` leaves the code TLB as it was must fail it.

Counters (separate from the verdict): the U2/U3 counters (each vCPU's `stats.k1.unified`, summed: `adoptions`,
`lost_cases`, `refusals`, `refusals_debug`, `kills`, `drains`, `links_local`, `links_guarded`, `links_checked`,
`guard_miss_dead`, `gen16_wraps`, `resets.*`, ...) and a few older ones (`k1.barrier_requests`, `stats.flushes`). A check
whose object or field is absent is skipped ("counter absent"); `--strict-counters` (every family entry) makes a failed
one fail the case. The D11 and debug refusals are checked at the default block size only (a one-instruction block has
no guess test and no later instruction). `link-peer` reports `link_trips` and `links_deferred_synced` as metrics.

`--mutate` is the negative control: each case's program is changed so that its oracle must fail (a stale value written
last, a wrong chain constant, one of `alias-chain`'s pages on another frame, T counting twice, SF reading another stack register, DR7 written disabled, B's last
immediate stale, every vCPU's T on vCPU 0's frame, vCPU 0 never dropping T's old translation, `l1-direct`'s, `sys-drop`'s and
`flush-stubs`' vCPUs never dropping theirs, `cr3-list`'s never loading CR3 in step (e)); the run must then end
red. `--expect-fail` (with `--mutate`: the family's negative-control entries) passes exactly when every run's oracle
found a problem and no run failed any other way.

Writes DIR/u4.json and DIR/results.json; exit status 1 on any failure."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
from testkit import program_harness  # noqa: E402
from testkit import launch  # noqa: E402
import argparse, json, os, types

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path[:0] = [str(ROOT / 'tools'), str(ROOT / 'tools' / 'reference'), str(ROOT / 'tools' / 'bench' / 'smp')]
import run_slice1_vm as vm, run_slice3_vm as s3, smp, programs as P  # noqa: E402
from models import segment_model as sm  # noqa: E402
import testkit.results as tkr  # noqa: E402
from run_k1 import hooks_build, link_check_runtime  # noqa: E402

# ---- Layout (all below 4 MiB, guest-physical = linear except the `xas-link` high pages) ----------------------------
CODE = lambda v: 0x110000 + 0x4000 * v        # vCPU v's program (handlers at fixed offsets, its end last)
H_IPI, H_DB, H_EXIT, H_END = 0x3800, 0x3880, 0x3900, 0x3980
H_SVC, VEC_SVC = 0x3700, 0x81                  # a case's own CPL 0 service for its CPL 3 code (`svc`: INT 0x81)
AREA = lambda v: 0x300000 + 0x10000 * v       # +0 IDT, +0x1000 IDTR, +0x2000 counts by vector (+0x800 the last #DB RIP),
IDT, IDTR, CNT = (lambda v: AREA(v)), (lambda v: AREA(v) + 0x1000), (lambda v: AREA(v) + 0x2000)
GDT, TSS, RSP0 = (lambda v: AREA(v) + 0x3000), (lambda v: AREA(v) + 0x4000), (lambda v: AREA(v) + 0x6000)
USTACK, VALS, RES = (lambda v: AREA(v) + 0x8000), (lambda v: AREA(v) + 0x9000), (lambda v: AREA(v) + 0x9100)
STACK = lambda v: 0x3A1000 + 0x1000 * v       # top of vCPU v's stack (its page below)
SHARED = 0x3D0000                              # flags: READY + 8v, DONE + 8v, SIG, GO, ...
READY, DONE, SIG, GO, LINKED, ARR = SHARED, SHARED + 0x100, SHARED + 0x200, SHARED + 0x208, SHARED + 0x210, SHARED + 0x218
TABLES = 0x3C0000                              # PML4, PDPT, PD, PT (low)
HIGH_TABLES = 0x390000                         # xas-link: vCPU v's PML4, PDPT, PD, PT at + 0x4000 v
NONLEAF, LEAF4K, LEAF2M = 0x27, 0x67, 0xE7
FP = 0x140000                                  # the storm's function page(s)
PA, PB = 0x150000, 0x151000                    # guard-xkill: A, B's page
BA = 0x158000                                  # bp-adopt
CH, NF = 0x160000, 512                         # herd's chain
LP = 0x168000                                  # link-peer
XS, XT = 0x170000, (lambda v: 0x171000 + 0x1000 * v)   # xas-link frames
HI = 0x80_0000_0000                            # xas-link: S at HI + 0x1100 (frame XS), T at HI + 0x2100 (frame XT(v))
SF, UCODE = 0x17F000, (lambda v: 0x180000 + 0x1000 * v)  # spec-mix
VEC_IPI = 0x50
GPR = ('rax', 'rcx', 'rdx', 'rbx', 'rsp', 'rbp', 'rsi', 'rdi', 'r8', 'r9', 'r10', 'r11', 'r12', 'r13', 'r14', 'r15')

CASES = {'xsmc-storm': ('direct', 'in-page', 'checked', 'guarded', 'computed', 'crossing', 'ram-alias', 'dma', 'one-region'),
         'herd': ('base',), 'link-peer': ('base',), 'link-fast': ('base', 'pic'), 'link-moved': ('base',), 'stop-at-fast': ('sys-cpuid', 'nop-cpuid', 'miss-ind', 'guard-miss'), 'spec-mix': ('base',), 'bp-adopt': ('base',),
         'guard-xkill': ('base', 'user', 'wrap', 'pic', 'far', 'far-pic', 'far-global'), 'xas-link': ('base', 'user'), 'gtlb': ('base', 'large'), 'spin-link': ('base',),
         'l1-direct': ('base', 'off', 'rate'), 'sys-drop': ('base',), 'cr3-list': ('base',), 'alias-chain': ('base',),
         'global-dirty': ('base',), 'flush-stubs': ('base', 'pic'), 'frame-sys': ('base', 'barriers'),
         'ldmxcsr-fast': ('base', 'no-afp', 'accurate', 'trap32', 'watch')}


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


def program(v, cr3, body, svc=None, tail='    nop\n'):
    """vCPU v's code: tables, IDT, stack, x2APIC, `body`, then its end; the handlers at fixed offsets before the end.
    `svc`: the text of the case's INT 0x81 handler (it may use rax), ended here by IRETQ."""
    cnt = CNT(v)
    service = f'    times {H_SVC:#x} - ($ - $$) int3\n{svc}    iretq\n' if svc is not None else ''
    text = f"""org {CODE(v):#x}
    mov rax, {cr3:#x}
    mov cr3, rax
    lidt [{IDTR(v):#x}]
    mov rsp, {STACK(v):#x}
    mov ecx, 0x1b
    rdmsr
    or eax, 0xc00
    wrmsr
    mov ecx, 0x80f
    mov eax, 0x1ff
    xor edx, edx
    wrmsr
u4_main:
{body}
    jmp u4_end
{service}    times {H_IPI:#x} - ($ - $$) int3
    push rax
    push rcx
    push rdx
    inc qword [{cnt + 8 * VEC_IPI:#x}]
    mov ecx, 0x80b
    xor eax, eax
    xor edx, edx
    wrmsr
    pop rdx
    pop rcx
    pop rax
    iretq
    times {H_DB:#x} - ($ - $$) int3
    push rax
    inc qword [{cnt + 8:#x}]
    mov rax, [rsp+8]
    mov [{cnt + 0x800:#x}], rax
    or qword [rsp+24], 0x10000
    pop rax
    iretq
    times {H_EXIT:#x} - ($ - $$) int3
    add rsp, 40
    jmp u4_end
    times {H_END:#x} - ($ - $$) int3
u4_end:
{tail}"""
    return P.asm(text)


def idt(v, svc=False, more=None):
    """`more`: a case's own DPL 3 gates, {vector: offset in the vCPU's program} (handlers placed in its `svc` text)."""
    gates = {1: gate(CODE(v) + H_DB), VEC_IPI: gate(CODE(v) + H_IPI), 0x80: gate(CODE(v) + H_EXIT, 3)}
    if svc:
        gates[VEC_SVC] = gate(CODE(v) + H_SVC, 3)
    for vector, offset in (more or {}).items():
        gates[vector] = gate(CODE(v) + offset, 3)
    table = b''.join(gates.get(k, bytes(16)) for k in range(256))
    return [(IDT(v), table), (IDTR(v), (0xfff).to_bytes(2, 'little') + IDT(v).to_bytes(8, 'little'))]


def description(n, bodies, cr3, memory=(), funcs=(), svc=False, gates=None):
    """The driver's text: identity space, the programs, functions (`funcs`: (addr, bytes)), memory; one `cpu` per vCPU."""
    lines = ['identity'] + [f'body {CODE(v):#x} {bodies[v].hex()}' for v in range(n)]
    lines += [f'body {a:#x} {b.hex()}' for a, b in funcs]
    items = list(memory) + [x for v in range(n) for x in idt(v, svc, gates)]
    lines += [f'memory {a:#x} {b.hex()}' for a, b in items]
    lines += [f'region {CNT(v):#x} 0x1000' for v in range(n)] + [f'region {STACK(v) - 0x1000:#x} 0x1000' for v in range(n)]
    lines.append(f'region {SHARED:#x} 0x1000')
    for v in range(n):
        lines += ['cpu', f'rip {CODE(v):#x}', 'rflags 0x2', 'cpl 0', 'if 0', 'gpr ' + ' '.join(hex(STACK(v)) if r == 'rsp' else '0x0' for r in GPR)]
    return '\n'.join(lines) + '\n', [CODE(v) + len(bodies[v]) for v in range(n)]


# ---- Guest snippets ---------------------------------------------------------------------------------------------
_lab = [0]


def lab(stem):
    _lab[0] += 1
    return f'.{stem}{_lab[0]}'


def wait_eq(addr, value):
    l = lab('w')
    return f'{l}:\n    pause\n    cmp qword [{addr:#x}], {value}\n    jne {l}\n'


def wait_nonzero(addr):
    l = lab('w')
    return f'{l}:\n    pause\n    cmp qword [{addr:#x}], 0\n    je {l}\n'


def wait_go(k):
    """Waits for the host's GO = k after its DMA write, then serializes (CPUID): SDM 9.1.3's protocol for the processor
    that executes modified code (a flag, then a serializing instruction)."""
    return wait_eq(GO, k) + '    xor eax, eax\n    cpuid\n'


def ipi_handshake(n):
    """SDM 9.1.3's protocol after a code write: an IPI to every reader, then wait until each has taken it."""
    return ''.join(f'    mov ecx, 0x830\n    mov eax, {VEC_IPI}\n    mov edx, {j}\n    wrmsr\n' + wait_nonzero(CNT(j) + 8 * VEC_IPI)
                   for j in range(1, n))


def reader(v, call, imm):
    """Calls F until the IPI arrives: r8 calls, r9 values that went backwards, r10 values above the immediate read as data
    after the call; then one more call, its value in r13."""
    l0, l1, l2 = lab('r'), lab('r'), lab('r')
    return f"""    sti
    xor ebx, ebx
    xor r8d, r8d
    xor r9d, r9d
    xor r10d, r10d
{l0}:
{call}
    inc r8
    cmp eax, ebx
    jae {l1}
    inc r9
{l1}:
    mov ebx, eax
    mov edx, [{imm:#x}]
    cmp eax, edx
    jbe {l2}
    inc r10
{l2}:
    mov qword [{READY + 8 * v:#x}], 1
    cmp qword [{CNT(v) + 8 * VEC_IPI:#x}], 0
    je {l0}
    cli
{call}
    mov r13d, eax
    mov qword [{DONE + 8 * v:#x}], 1
"""


FIRST = '    test r14, r14\n    jnz {l}\n    mov r14d, {tag}\n    mov r15d, eax\n'   # the first mismatch: where (r14), what (r15)


def check(want, tag):
    """eax must be `want`; else r9 counts it (and r14, r15 record the first: `tag`, eax)."""
    l = lab('c')
    return f'    cmp eax, {want}\n    je {l}\n    inc r9\n' + FIRST.format(l=l, tag=tag) + f'{l}:\n'


def wait_readers(n, flag=READY):
    return ''.join(wait_eq(flag + 8 * j, 1) for j in range(1, n))


def gprs(c):
    return {r: smp.num(x) for r, x in zip(GPR, c['gpr'])}


def user_mode(v):
    """(memory, CPL 0 text loading them): vCPU v's GDT (0x08 code64, 0x10 data, 0x18 data DPL 3, 0x20 code64 DPL 3, 0x28
    code32 DPL 3, 0x30 its TSS) and TSS (RSP0: interrupts from CPL 3 run there), and both stacks' pages."""
    gdt = {0x08: sm.code(), 0x10: sm.data(), 0x18: sm.data(3), 0x20: sm.code(3), 0x28: sm.code(3, l=0, d=1)}
    image = bytearray(0x40)
    for sel, raw in gdt.items():
        image[sel:sel + 8] = raw.to_bytes(8, 'little')
    image[0x30:0x40] = sm.system_descriptor(TSS(v), 0x67, 9)
    tss = bytearray(0x68)
    tss[4:12] = RSP0(v).to_bytes(8, 'little')
    mem = [(GDT(v), bytes(image)), (GDT(v) + 0x100, (0x3f).to_bytes(2, 'little') + GDT(v).to_bytes(8, 'little')),
           (TSS(v), bytes(tss)), (RSP0(v) - 0x1000, bytes(0x1000)), (USTACK(v) - 0x1000, bytes(0x1000))]
    return mem, f'    lgdt [{GDT(v) + 0x100:#x}]\n    mov eax, 0x30\n    ltr ax\n'


def to_user(v, target, cs=0x23, rflags=0x3202):
    """IRETQ to `target` at CPL 3 (64-bit by default; RFLAGS IF = 1, IOPL = 3: the readers' STI and CLI run there)."""
    return (f'    push 0x1b\n    mov rax, {USTACK(v):#x}\n    push rax\n    push {rflags:#x}\n    push {cs:#x}\n    mov rax, {target}\n'
            '    push rax\n    iretq\n')


def user_body(v, text):
    """`text` run at CPL 3 in vCPU v's own code page (user, non-global like every page here), ended by INT 0x80."""
    mem, setup = user_mode(v)
    return mem, setup + to_user(v, 'u4_user') + 'u4_user:\n' + text + '    int 0x80\n'


# ---- Cases: each returns a list of runs {tag, text, ends, extra, sets, hooks, shape, s3b, judge, counters} -------------
def storm(n, variant, mutate):
    K = 400
    F, IMM = FP + 0x203, FP + 0x204
    funcs, extra, sets, shape, s3b = [], [], {}, True, None
    page = bytearray(b'\x90' * 0x1000)
    if variant == 'crossing':
        F, IMM = FP + 0xfff, FP + 0x1000
    elif variant == 'ram-alias':
        F, IMM = FP + 0xffb, FP + 0xffc
    page2 = bytearray(b'\x90' * 0x1000)
    fn = b'\xb8' + (1 if variant == 'dma' else 0).to_bytes(4, 'little') + b'\xc3'
    for k, byte in enumerate(fn):
        at = F + k
        (page if at < FP + 0x1000 else page2)[at & 0xfff] = byte
    call = f'    call {F:#x}'
    if variant == 'in-page':
        s = FP + 0x100
        page[0x100:0x105] = b'\xe9' + (F - (s + 5)).to_bytes(4, 'little', signed=True)
        call = f'    call {s:#x}'
    elif variant in ('checked', 'guarded'):
        funcs.append((PA, b'\xe9' + (F - (PA + 5)).to_bytes(4, 'little', signed=True)))
        call = f'    call {PA:#x}'
        sets['debug.translation.pic'], shape = 'off', False
    elif variant == 'computed':
        call = f'    mov eax, {F:#x}\n    call rax'
    elif variant == 'one-region':
        sets['machine.shared_code_mib'] = 126
        # (One chunk of code and one of records, the least the store takes, and 64 lookup slots: the kills' dead copies
        # fill them; more writes, so that one vCPU alone fills the records.)
        sets.update({'debug.store.region_chunks': 1, 'debug.store.record_limit': 262144, 'debug.store.l2_limit': 64})
        K = 1500
    funcs += [(FP, bytes(page))] + ([(FP + 0x1000, bytes(page2))] if variant in ('crossing', 'ram-alias') else [])
    if variant == 'ram-alias':
        write = lambda reg: f'    mov rax, 0x909090c300000000\n    or rax, {reg}\n    mov [{IMM:#x}], rax\n'
    else:
        write = lambda reg: f'    mov [{IMM:#x}], {reg}d\n'
    if variant == 'dma':
        I1, I2 = 0x100, 0x200
        final = I2
        s3b = f'store-dma,{SIG:x},{GO:x},{IMM:x},{I1:x},{IMM:x},{I2 if not mutate else I1 - 1:x}'
        w = (wait_readers(n) + f'    xor r9d, r9d\n{call}\n' + check(1, 0x10001) + f'    mov qword [{SIG:#x}], 1\n' + wait_go(1)
             + f'{call}\n' + check(I1, 0x10002) + f'    mov qword [{SIG:#x}], 2\n' + wait_go(2) + f'{call}\n' + check(I2, 0x10003))
    else:
        final = K
        lw = lab('w')
        w = (wait_readers(n) + f'    xor r9d, r9d\n    mov r8d, 1\n{lw}:\n' + write('r8') + f'{call}\n' + f'    cmp eax, r8d\n    je {lw}_ok\n'
             f'    inc r9\n' + FIRST.format(l=f'{lw}_ok', tag='r8d') + f'{lw}_ok:\n    inc r8d\n    cmp r8d, {K + 1}\n    jne {lw}\n')
        if mutate:   # a stale value written last
            w += f'    mov r11d, {K - 1}\n' + write('r11')
    w += ipi_handshake(n) + f'{call}\n    mov r13d, eax\n' + wait_readers(n, DONE) + (f'    mov qword [{SIG:#x}], 3\n' if variant == 'dma' else '')
    mem = []
    if variant == 'guarded':    # readers at CPL 3: guard A's links (user context, non-global leaves)
        users = [user_body(v, reader(v, call, IMM)) for v in range(1, n)]
        mem = [x for m, _ in users for x in m]
        bodies = [w] + [b for _, b in users]
    else:
        bodies = [w] + [reader(v, call, IMM) for v in range(1, n)]

    def judge(g):
        p = []
        if g[0]['r9']:
            p.append(f"writer: {g[0]['r9']} calls right after its own store returned another value (first at {g[0]['r14']:#x}: {g[0]['r15']:#x})")
        if g[0]['r13'] != final:
            p.append(f"writer: final value {g[0]['r13']:#x}, want {final:#x}")
        for v in range(1, n):
            if g[v]['r9'] or g[v]['r10']:
                p.append(f"cpu{v}: {g[v]['r9']} values went backwards, {g[v]['r10']} above the stored immediate ({g[v]['r8']} calls)")
            if g[v]['r13'] != final:
                p.append(f"cpu{v}: value after the IPI handshake {g[v]['r13']:#x}, want {final:#x}")
            if g[v]['r8'] < 1:
                p.append(f'cpu{v}: no call made')
        return p
    if variant == 'dma':   # (the host's DMA bumps the generation: a vCPU's `kills` count only its own; the posts are drained)
        counters = [('unified', 'drains', '>=', 1)]
    else:
        counters = [('unified', 'kills', '>=', 1)]
        counters += [('unified', 'kill_kicks', '>=', 1), ('unified', 'drains', '>=', 1)] if n > 1 else []
    if variant == 'checked':   # (CPL 0: no guarded link anywhere; the writer's own are checked too)
        counters += [('unified', 'links_checked', '>=', 1), ('unified', 'links_guarded', '<=', 0)]
    if variant == 'guarded' and n > 1:
        counters += [('unified', 'links_guarded', '>=', 1), ('unified', 'guard_miss_dead', '>=', 1)]
    if variant == 'in-page':
        counters += [('unified', 'links_local', '>=', 1)]
    if variant == 'one-region':
        # (Whichever span fills first: at one vCPU the records do.)
        counters += [('stats', 'flushes', '>=', n + 1), ('unified', 'resets.code+resets.records+resets.l2', '>=', 1)]
        counters += [('k1', 'barrier_requests', '>=', 1)] if n > 1 else []
    return [dict(tag=variant, bodies=bodies, funcs=funcs, memory=mem, extra=extra, sets=sets, shape=shape, s3b=s3b, judge=judge,
                 counters=counters)]


def chain(mutate):
    imm = [(k * 2654435761 + 12345) & 0x7fffffff for k in range(NF)]
    code, acc = bytearray(), 0
    for k in range(NF):
        tail = b'\xc3' + b'\x90' * 4 if k == NF - 1 else b'\xe9' + (16 - 16).to_bytes(4, 'little', signed=True)
        code += b'\x49\xc1\xc0\x03' + b'\x49\x81\xc0' + (imm[k] + (1 if mutate and k == NF // 2 else 0)).to_bytes(4, 'little') + tail
        acc = (((acc << 3) | (acc >> 61)) & (2**64 - 1)) + imm[k] & (2**64 - 1)
    return bytes(code), acc


def herd(n, variant, mutate):
    R = 6
    code, exp = chain(mutate)
    run = f'    xor r8d, r8d\n    call {CH:#x}\n    mov rax, {exp:#x}\n    cmp r8, rax\n    je .ok_%d\n    inc r9\n.ok_%d:\n    lock inc qword [{ARR:#x}]\n'
    lr = lab('round')
    w = (f'    xor r9d, r9d\n    mov r12d, 1\n{lr}:\n    mov [{GO:#x}], r12\n' + run % (0, 0)
         + f'    mov rax, r12\n    imul rax, rax, {n}\n{lr}_a:\n    pause\n    cmp [{ARR:#x}], rax\n    jne {lr}_a\n'
         + f'    mov rax, r12\n    shl rax, 8\n    add rax, 0x1f0000\n    mov dr0, rax\n    mov eax, 0x401\n    mov dr7, rax\n    xor eax, eax\n    mov dr7, rax\n'
         + f'    inc r12\n    cmp r12, {R + 1}\n    jne {lr}\n')
    o = (f'    xor r9d, r9d\n    mov r12d, 1\n{lr}_o:\n{lr}_g:\n    pause\n    cmp [{GO:#x}], r12\n    jne {lr}_g\n' + run % (1, 1)
         + f'    inc r12\n    cmp r12, {R + 1}\n    jne {lr}_o\n')

    def judge(g):
        p = []
        for v in range(n):
            if g[v]['r9'] or g[v]['r8'] != exp or g[v]['r12'] != R + 1:
                p.append(f"cpu{v}: {g[v]['r9']} rounds with a wrong checksum (last {g[v]['r8']:#x}, want {exp:#x}), rounds {g[v]['r12'] - 1} of {R}")
        return p
    counters = [('stats', 'flushes', '>=', R), ('unified', 'resets.breakpoint', '>=', R)] + ([('unified', 'adoptions', '>=', 1), ('unified', 'lost_cases', '>=', 1)] if n > 1 else [])
    return [dict(tag='base', bodies=[w] + [o] * (n - 1), funcs=[(CH, code)], judge=judge, counters=counters)]


def link_peer(n, variant, mutate):
    M, L0 = 20000, 64
    s = b'\x49\xff\xc0' + b'\x4d\x85\xf6' + b'\x0f\x85' + (0x80 - 12).to_bytes(4, 'little') + b'\xc3'
    t = b'\x49\xff\xc1' + (b'\x49\xff\xc1' if mutate else b'') + b'\xc3'
    page = bytearray(b'\x90' * 0x100)
    page[:len(s)], page[0x80:0x80 + len(t)] = s, t
    l = lab('l')
    phase2 = f'    mov r12, r8\n    mov r14d, 1\n    mov ecx, {M}\n{l}_q:\n    call {LP:#x}\n    dec ecx\n    jnz {l}_q\n'
    if n == 1:
        w = f'    xor r14d, r14d\n    mov ecx, 8\n{l}_p:\n    call {LP:#x}\n    dec ecx\n    jnz {l}_p\n' + phase2
    else:
        w = wait_readers(n) + f'    mov r14d, 1\n    mov ecx, {L0}\n{l}_p:\n    call {LP:#x}\n    dec ecx\n    jnz {l}_p\n    mov qword [{LINKED:#x}], 1\n'
    peer = lambda v: (f'    xor r14d, r14d\n{l}_{v}:\n    call {LP:#x}\n    mov qword [{READY + 8 * v:#x}], 1\n    cmp qword [{LINKED:#x}], 1\n'
                      f'    jne {l}_{v}\n' + phase2)

    def judge(g):
        p = []
        if n == 1:
            want = {0: (M, M)}
        else:
            want = {0: (L0, L0)}
            want.update({v: (M, M) for v in range(1, n)})
        for v, (r9, d8) in want.items():
            got = (g[v]['r9'], g[v]['r8'] - g[v]['r12'] if (n == 1 or v) else g[v]['r8'])
            if got != (r9, d8) or (v and g[v]['r12'] < 1):
                p.append(f"cpu{v}: T ran {got[0]} times and S {got[1]} with the exit taken, want {r9} and {d8} (S before: {g[v]['r12']})")
        return p
    # (Trips are reported, not bounded: a reader spinning in generated code stays behind T's stamp until its next timer
    # interrupt, so links into fresh blocks wait (design hypothesis C).)
    counters = [('unified', 'links_local', '>=', 1)]
    return [dict(tag='base', bodies=[w] + [peer(v) for v in range(1, n)], funcs=[(LP, bytes(page))], judge=judge, counters=counters,
                 metrics=[('unified', 'link_trips'), ('unified', 'links_deferred_synced')])]


def spec_values(v):
    return [3 + v, 10 + 5 * v, 100 + 7 * v][:2 + v % 2]


def spec_mix(n, variant, mutate):
    K = 2000
    sf = P.asm(f'org {SF:#x}\nbits 32\n    fld st0\n    fadd st0, st{1 if mutate else 2}\n    fistp dword [ebx]\n    add esi, [ebx]\n    ret')
    mem, bodies, funcs = [], [], [(SF, sf)]
    for v in range(n):
        umem, setup = user_mode(v)
        mem += umem
        vals = spec_values(v)
        mem.append((VALS(v), b''.join(x.to_bytes(4, 'little') for x in vals)))
        user = P.asm(f'org {UCODE(v):#x}\nbits 32\n    mov ebx, {RES(v):#x}\n    xor esi, esi\n    mov ecx, {K}\n.l:\n    call {SF:#x}\n'
                     '    dec ecx\n    jnz .l\n    int 0x80')
        funcs.append((UCODE(v), user))
        bodies.append(setup + '    fninit\n'
                      + ''.join(f'    fild dword [{VALS(v) + 4 * k:#x}]\n' for k in range(len(vals)))
                      + f'    mov eax, 0x1b\n    mov ds, eax\n    mov es, eax\n    xor eax, eax\n    mov fs, eax\n    mov gs, eax\n'
                      + to_user(v, hex(UCODE(v)), cs=0x2b, rflags=2))

    def judge(g):
        p = []
        for v in range(n):
            vals = spec_values(v)
            want = K * (vals[-1] + vals[-2]) & 0xffffffff
            if g[v]['rsi'] != want or g[v]['rcx'] != 0:
                p.append(f"cpu{v} (x87 depth {len(vals)}): sum {g[v]['rsi']}, want {want} (ecx {g[v]['rcx']})")
        return p
    # (D11 refusals need a guess test: a one-instruction block has none.)
    counters = [('unified', 'refusals', '>=', 1, 'default-block')] if n > 1 else []
    return [dict(tag='base', bodies=bodies, funcs=funcs, memory=mem, judge=judge, counters=counters)]


def bp_adopt(n, variant, mutate):
    K1, PRE = 50, 64
    a = b'\x49\x83\xc0\x01' + b'\xe9' + (0x40 - 9).to_bytes(4, 'little')
    b = b'\x49\x83\xc1\x01' + b'\x49\x83\xc2\x01' + b'\x49\x83\xc4\x01' + b'\xc3'
    page = bytearray(b'\x90' * 0x100)
    page[:len(a)], page[0x40:0x40 + len(b)] = a, b
    bp = BA + 0x44
    l = lab('b')
    loop = lambda count, t: f'    mov ecx, {count}\n{t}:\n    call {BA:#x}\n    dec ecx\n    jnz {t}\n'
    armed = (f'    mov rax, {bp:#x}\n    mov dr0, rax\n    mov eax, {0x400 if mutate else 0x401:#x}\n    mov dr7, rax\n' + loop(K1, f'{l}_a')
             + f'    xor eax, eax\n    mov dr7, rax\n' + loop(K1, f'{l}_d'))
    fin = f'    mov r14, [{{cnt}}]\n    mov r15, [{{cnt}} + 0x7f8]\n'
    if n == 1:
        bodies = [loop(PRE, f'{l}_p') + armed + fin.format(cnt=CNT(0) + 8)]
    else:
        spin = lambda v: (f'{l}_s{v}:\n    call {BA:#x}\n    cmp qword [{DONE + 8:#x}], 1\n    jne {l}_s{v}\n')
        bodies = [loop(PRE, f'{l}_p') + f'    mov qword [{LINKED:#x}], 1\n' + spin(0) + fin.format(cnt=CNT(0) + 8),
                  wait_eq(LINKED, 1) + armed + f'    mov qword [{DONE + 8:#x}], 1\n' + fin.format(cnt=CNT(1) + 8)]
        bodies += [wait_eq(LINKED, 1) + spin(v) + fin.format(cnt=CNT(v) + 8) for v in range(2, n)]

    def judge(g):
        p = []
        for v in range(n):
            x = g[v]
            if not (x['r8'] == x['r9'] == x['r10'] == x['r12']):
                p.append(f"cpu{v}: A/B counts {x['r8']}, {x['r9']}, {x['r10']}, {x['r12']} differ")
            if v == (0 if n == 1 else 1):
                want = 2 * K1 + (PRE if n == 1 else 0)
                if x['r14'] != K1 or x['r15'] != bp or x['r8'] != want:
                    p.append(f"cpu{v} (armed): #DB {x['r14']} times, last at {x['r15']:#x}, A ran {x['r8']}; want {K1} at {bp:#x}, {want}")
            elif x['r14']:
                p.append(f"cpu{v} (not armed): took #DB {x['r14']} times")
        return p
    # (A one-instruction block has no later instruction to hold the breakpoint: nothing to refuse.)
    counters = [('unified', 'refusals_debug', '>=', 1, 'default-block')] if n > 1 else []
    return [dict(tag='base', bodies=bodies, funcs=[(BA, bytes(page))], judge=judge, counters=counters)]


def guard_xkill(n, variant, mutate):
    far = variant.startswith('far')
    W = 3200 if variant == 'far' else 400   # (`far`: enough kills that B's copies fill several regions' chunks)
    B, IMMB, DATAB = PB + 0x203, PB + 0x204, PB + 0x800
    page = bytearray(b'\x90' * 0x1000)
    page[0x203:0x209] = b'\xb8' + bytes(4) + b'\xc3'
    funcs = [(PA, b'\xe9' + (B - (PA + 5)).to_bytes(4, 'little', signed=True)), (PB, bytes(page))]
    if variant in ('pic', 'far-pic'):   # (`cmp eax, eax; je B`: a conditional jump ends A's block at every block size)
        funcs[0] = (PA, b'\x39\xc0\x0f\x84' + (B - (PA + 8)).to_bytes(4, 'little', signed=True))
    call = f'    call {PA:#x}'
    pge = ''
    if variant == 'far-global':   # (A at KHI + 0x1000, B at KHI + 0x2000: the jump between them is unchanged; rsi, as the
        # writer's edx holds the value it wants)
        call, pge = f'    mov rsi, {KHI + 0x1000:#x}\n    call rsi', '    mov rax, cr4\n    or rax, 0x80\n    mov cr4, rax\n'
    lw = lab('g')
    loop = (f'    mov r8d, 1\n{lw}:\n    mov [{DATAB:#x}], r8d\n    mov edx, r8d\n    shr edx, 3\n    test r8d, 7\n    jnz {lw}_n\n'
            f'    mov [{IMMB:#x}], edx\n{lw}_n:\n{call}\n    cmp eax, edx\n    je {lw}_ok\n    inc r9\n' + FIRST.format(l=f'{lw}_ok', tag='r8d') + f'{lw}_ok:\n    inc r8d\n'
            f'    cmp r8d, {W + 1}\n    jne {lw}\n')
    final, s3b = W >> 3, None
    stale = f'    mov dword [{IMMB:#x}], {final - 1}\n' if mutate else ''
    w = pge + '    xor r9d, r9d\n'
    if variant == 'wrap':
        # B's page preset to generation 0xFFFC before anyone executes from it (the hook refuses a page with a code mark):
        # its low 16 bits wrap at the fourth kill, under live guarded links.
        s3b = f'gen-preset,{SIG:x},{GO:x},{IMMB:x},fffc'
        w += f'    mov qword [{SIG:#x}], 1\n' + wait_eq(GO, 1)
    w += wait_readers(n) + loop + stale
    w += ipi_handshake(n) + f'{call}\n    mov r13d, eax\n' + wait_readers(n, DONE) + (f'    mov qword [{SIG:#x}], 2\n' if variant == 'wrap' else '')
    gate_go = wait_eq(GO, 1) if variant == 'wrap' else ''
    cr3 = None
    if variant == 'base':
        readers, mem = [gate_go + reader(v, call, IMMB) for v in range(1, n)], []
    elif variant in ('pic', 'far-pic'):
        # A and B at HI and at HI + 0x10000 too (every vCPU's tables alike): the readers call A there, one place and
        # the other in turn (r8 counts their calls).
        mem, cr3 = tables(n, lambda v: {0: PA, 1: PB, 16: PA, 17: PB})
        alias = f'    mov rdx, {HI:#x}\n    mov rax, r8\n    and eax, 1\n    shl rax, 16\n    add rdx, rax\n    call rdx'
        users = [user_body(v, reader(v, alias, IMMB)) for v in range(1, n)]
        readers, mem = [b for _, b in users], mem + [x for m, _ in users for x in m]
    elif variant == 'far-global':
        # Every vCPU its own PML4: the low tables, and PML4[511] -> PDPT -> PD -> a table of two 4 KiB global leaves
        # (page 1: A's frame, page 2: B's).
        mem, cr3 = tables(n)[0][:3], []
        for v in range(n):
            b = HIGH_TABLES + 0x4000 * v
            mem += [(b, qwords({0: (TABLES + 0x1000) | NONLEAF, 511: (b + 0x1000) | NONLEAF})), (b + 0x1000, qwords({0: (b + 0x2000) | NONLEAF})),
                    (b + 0x2000, qwords({0: (b + 0x3000) | NONLEAF})), (b + 0x3000, qwords({1: PA | LEAF4K | GLOBAL, 2: PB | LEAF4K | GLOBAL}))]
            cr3.append(b)
        readers = [pge + reader(v, call, IMMB) for v in range(1, n)]
    else:   # readers at CPL 3: guard A's links (user context, non-global leaves)
        users = [user_body(v, gate_go + reader(v, call, IMMB)) for v in range(1, n)]
        readers, mem = [b for _, b in users], [x for m, _ in users for x in m]

    def judge(g):
        p = []
        if g[0]['r9']:
            p.append(f"writer: {g[0]['r9']} calls after its own stores returned another value (first at {g[0]['r14']:#x}: {g[0]['r15']:#x})")
        for v in range(n):
            if g[v]['r13'] != final:
                p.append(f"cpu{v}: value after the handshake {g[v]['r13']:#x}, want {final:#x}")
        for v in range(1, n):
            if g[v]['r9'] or g[v]['r10'] or g[v]['r8'] < 1:
                p.append(f"cpu{v}: {g[v]['r9']} values went backwards, {g[v]['r10']} above the stored immediate ({g[v]['r8']} calls)")
        return p
    if variant == 'base':   # (CPL 0: no guarded link anywhere)
        counters = [('unified', 'links_checked', '>=', 1), ('unified', 'links_guarded', '<=', 0)]
    elif variant in ('pic', 'far-pic'):
        # (At the default block size a kill a round leaves the one link little time: counted at block size 1.)
        counters = [('unified', 'links_guarded_pic', '>=', 1, 'block-1'), ('unified', 'guard_miss_dead', '>=', 1)] if n > 1 else []
    elif variant == 'far-global':
        counters = [('unified', 'links_guarded_sup', '>=', 1), ('unified', 'guard_misses_global', '>=', 1)] if n > 1 else []
    else:
        counters = [('unified', 'links_guarded', '>=', 1), ('unified', 'guard_miss_dead', '>=', 1)] if n > 1 else []
    if variant == 'wrap':
        counters += [('unified', 'gen16_wraps', '>=', 1), ('unified', 'resets.wrap', '>=', 1)]
    metrics = [('unified', 'links_guarded_pic'), ('unified', 'guard_misses_pic'), ('unified', 'guard_forwards')] if variant == 'pic' else []
    if far and n > 1:
        # (Every dead stub made checked, none forwarded. A link's dead stub reaches the forward once a vCPU or so, then
        # sends its passes to the slot: `forward_none.far` a few per vCPU, not one per call through it; and the dead
        # misses, which include the stubs that peers' L1 entries enter until a kill's kick lands, a few per kill and
        # vCPU.)
        counters += [('unified', 'guard_checked', '>=', 1), ('unified', 'guard_forwards', '<=', 0),
                     ('unified', 'forward_none.far', '<=', 4 * n), ('unified', 'guard_miss_dead', '<=', ('unified', 'kills', 4 * n))]
    metrics += [('unified', 'guard_forwards'), ('unified', 'forward_none.far'), ('unified', 'guard_checked'), ('unified', 'guard_miss_dead'),
                ('unified', 'kills')] if far else []
    run = dict(tag=variant, metrics=metrics, bodies=[w] + readers, funcs=funcs, memory=mem, sets={'debug.translation.pic': 'off'}, shape=False, s3b=s3b,
               judge=judge, counters=counters)
    if variant == 'far':   # (four regions of 126 MiB, one 256 KiB chunk of code each)
        run.update(sets={'debug.translation.pic': 'off', 'machine.shared_code_mib': 504, 'debug.store.region_chunks': 1})
    if variant in ('pic', 'far-pic'):   # (position-independent translations on: the default)
        run.update(cr3=cr3, sets={})
    if variant == 'far-global':
        run.update(cr3=cr3)
    if far:   # (the test hook; the host's self-check of every stub after the run)
        run.update(sets=dict(run['sets'], **{'debug.translation.guard_far_test': True, 'debug.translation.check_links': True}), check_links=True)
    return [run]


def xas_link(n, variant, mutate):
    K = 20000
    s = bytearray(b'\x90' * 0x200)
    s[0x100:0x105] = b'\xe9' + (0x1000 - 5).to_bytes(4, 'little')
    funcs = [(XS, bytes(s))]
    for v in range(n):
        t = bytearray(b'\x90' * 0x200)
        t[0x100:0x106] = b'\xb8' + (0x5000 + v).to_bytes(4, 'little') + b'\xc3'
        funcs.append((XT(v), bytes(t)))
    mem, cr3 = tables(n, lambda v: {1: XS, 2: XT(0 if mutate else v)})
    l = lab('x')
    loops = [f'    mov qword [{READY + 8 * v:#x}], 1\n' + ''.join(wait_eq(READY + 8 * j, 1) for j in range(n))
             + f'    xor r8d, r8d\n    xor r9d, r9d\n    mov ecx, {K}\n{l}:\n    mov rdx, {HI + 0x1100:#x}\n    call rdx\n    inc r8\n'
             f'    cmp eax, {0x5000 + v:#x}\n    je {l}_ok\n    inc r9\n{l}_ok:\n    dec ecx\n    jnz {l}\n' for v in range(n)]
    if variant == 'user':   # every vCPU at CPL 3: S's link to T is guarded (T's page is user and non-global)
        users = [user_body(v, loops[v]) for v in range(n)]
        bodies, mem = [b for _, b in users], mem + [x for m, _ in users for x in m]
    else:
        bodies = loops

    def judge(g):
        return [f"cpu{v}: {g[v]['r9']} of {g[v]['r8']} calls ran another vCPU's T (want 0 of {K})"
                for v in range(n) if g[v]['r9'] or g[v]['r8'] != K]
    counters = ([('unified', 'links_guarded', '>=', 1)] if variant == 'user'
                else [('unified', 'links_checked', '>=', 1), ('unified', 'links_guarded', '<=', 0)])
    return [dict(tag=variant, bodies=bodies, funcs=funcs, memory=mem, cr3=cr3, sets={'debug.translation.pic': 'off'}, shape=False,
                 judge=judge, counters=counters)]


KHI = 0xffff_ff80_0000_0000                    # gtlb: PML4 entry 511; +0x1100 S, +0x2100 T (4 KiB), +0x200000 the 2 MiB leaf
GLOBAL = 0x100
GT2 = lambda v: 0x388000 + 0x1000 * v          # gtlb `large`: vCPU v's page table in the leaf's place


def gtlb(n, variant, mutate):
    K, M = 300, 20000
    VA, VB = 0x5000, 0x5001
    large = variant == 'large'
    s = bytearray(b'\x90' * 0x200)
    s[0x100:0x105] = b'\xe9' + (0x1000 - 5).to_bytes(4, 'little')
    funcs = [(XS, bytes(s))]
    for k, value in enumerate((VA, VB)):
        t = bytearray(b'\x90' * 0x200)
        t[0x100:0x106] = b'\xb8' + value.to_bytes(4, 'little') + b'\xc3'
        funcs.append((XT(k), bytes(t)))
    # Every vCPU its own tables: PML4[511] -> PDPT[0] -> PD: [0] a table of 4 KiB global leaves (page 1: S's frame,
    # page 2: T's, frame A), [1] one 2 MiB global leaf over guest-physical 0 (S and T at their frames' own offsets).
    pdpt_low = TABLES + 0x1000
    mem, cr3 = tables(n)[0][:3], []
    for v in range(n):
        b = HIGH_TABLES + 0x4000 * v
        mem += [(b, qwords({0: pdpt_low | NONLEAF, 511: (b + 0x1000) | NONLEAF})), (b + 0x1000, qwords({0: (b + 0x2000) | NONLEAF})),
                (b + 0x2000, qwords({0: (b + 0x3000) | NONLEAF, 1: LEAF2M | GLOBAL})),
                (b + 0x3000, qwords({1: XS | LEAF4K | GLOBAL, 2: XT(0) | LEAF4K | GLOBAL})),
                (GT2(v), qwords({k: (XT(1) if k == XT(0) >> 12 else k << 12) | LEAF4K | GLOBAL for k in range(512)}))]
        cr3.append(b)
    if large:
        S, T, drop = KHI + 0x200000 + XS + 0x100, KHI + 0x200000 + XT(0) + 0x100, KHI + 0x200000
        entry, to_a, to_b = HIGH_TABLES + 0x2000 + 8, LEAF2M | GLOBAL, GT2(0) | NONLEAF
    else:
        S, T, drop = KHI + 0x1100, KHI + 0x2100, KHI + 0x2100
        entry, to_a, to_b = HIGH_TABLES + 0x3000 + 16, XT(0) | LEAF4K | GLOBAL, XT(1) | LEAF4K | GLOBAL
    pge = '    mov rax, cr4\n    or rax, 0x80\n    mov cr4, rax\n'
    ready = lambda v: f'    mov qword [{READY + 8 * v:#x}], 1\n' + ''.join(wait_eq(READY + 8 * j, 1) for j in range(n))
    call = f'    mov rdx, {S:#x}\n    call rdx\n'
    l = lab('t')
    checked = lambda k: f'{call}    inc r8\n    cmp eax, ebx\n    je {l}_ok{k}\n    inc r9\n' + FIRST.format(l=f'{l}_ok{k}', tag='r12d') + f'{l}_ok{k}:\n'
    # vCPU 0: round r12 = 1..K: T's page to frame B (odd) or A (even); the old translation dropped by INVLPG (bit 1 of
    # the round set) or by CR4.PGE off and on; then two calls, both the new frame's value.
    # (`large`: the translation in use is the leaf's on odd rounds, dropped by INVLPG of any of its pages, here its
    # first; on even rounds it is the 4 KiB one of T's page under the table, which only INVLPG of that page drops.)
    flush = (f'    test r12d, 2\n    jz {l}_pge\n    mov rax, {drop:#x}\n    test r12d, 1\n    jnz {l}_i\n    mov rax, {T:#x}\n{l}_i:\n'
             f'    invlpg [rax]\n    jmp {l}_f\n{l}_pge:\n'
             f'    mov rax, cr4\n    and rax, -129\n    mov cr4, rax\n    or rax, 0x80\n    mov cr4, rax\n{l}_f:\n')
    toggler = (pge + ready(0) + f'    xor r8d, r8d\n    xor r9d, r9d\n    mov r12d, 1\n{l}:\n'
               f'    mov rax, {to_a:#x}\n    mov ebx, {VA:#x}\n    test r12d, 1\n    jz {l}_a\n    mov rax, {to_b:#x}\n    mov ebx, {VB:#x}\n{l}_a:\n'
               f'    mov [{entry:#x}], rax\n' + ('' if mutate else flush) + checked(1) + checked(2)
               + f'    inc r12d\n    cmp r12d, {K + 1}\n    jne {l}\n')
    lr = lab('t')
    runners = [pge + ready(v) + f'    xor r8d, r8d\n    xor r9d, r9d\n    mov ecx, {M}\n{lr}:\n    mov rax, cr3\n    mov cr3, rax\n{call}    inc r8\n'
               f'    cmp eax, {VA:#x}\n    je {lr}_ok\n    inc r9\n{lr}_ok:\n    dec ecx\n    jnz {lr}\n' for v in range(1, n)]

    def judge(g):
        p = []
        if g[0]['r9'] or g[0]['r8'] != 2 * K:
            p.append(f"cpu0: {g[0]['r9']} of {g[0]['r8']} calls ran T of the frame its page no longer maps "
                     f"(want 0 of {2 * K}; first in round {g[0]['r14']}: {g[0]['r15']:#x})")
        p += [f"cpu{v}: {g[v]['r9']} of {g[v]['r8']} calls did not run its own T (want 0 of {M})"
              for v in range(1, n) if g[v]['r9'] or g[v]['r8'] != M]
        return p
    # (The misses: vCPU 0's, a few a round; the runners' stubs pass across their CR3 loads.)
    counters = [('unified', 'links_guarded_sup', '>=', 1), ('unified', 'gtlb_fills', '>=', 1), ('unified', 'gtlb_invalidated', '>=', 1),
                ('unified', 'gtlb_clears', '>=', 1), ('unified', 'guard_misses_global', '>=', 1),
                ('unified', 'guard_misses_global', '<=', 8 * K + 400)]
    sets = {'debug.translation.pic': 'off'}
    return [dict(tag=variant, bodies=[toggler] + runners, funcs=funcs, memory=mem, cr3=cr3, sets=sets, shape=False,
                 judge=judge, counters=counters)]


def global_dirty(n, variant, mutate):
    """Track 1 (`link-check`): exercises private dirty-group bitmaps in `clear_l1`/`gtlb_clear` and `global_epoch`-tagged
    `LIN_GLOBAL` chains across `CR4.PGE` 1->0->1 toggles (with intermediate PTE swaps between off and on), `INVPCID` type 2,
    `INVLPG`, multi-page global L1/GTLB fills, clean dormant L1 tables, and `CR3` reloads on peer vCPUs."""
    K, M = 24, 400
    VA, VB = 0x5100, 0x5200
    DA, DB = 0x11112222, 0x33334444
    GF_BASE, GD_A, GD_B = 0x190000, 0x380000, 0x381000
    G_S, G_T0, G_T1 = GF_BASE + 0x1000, GF_BASE + 0x2000, GF_BASE + 0x3000
    HELP_IDXS = [4 + 2 * j for j in range(16)]
    INV_IDX, DATA_IDX = 40, 42
    s_bytes = bytearray(b'\x90' * 0x200)
    s_bytes[0x100:0x105] = b'\xe9' + (0x1000 - 5).to_bytes(4, 'little')
    funcs = [(G_S, bytes(s_bytes))]
    for frame, val in ((G_T0, VA), (G_T1, VB)):
        b = bytearray(b'\x90' * 0x200)
        b[0x100:0x106] = b'\xb8' + val.to_bytes(4, 'little') + b'\xc3'
        funcs.append((frame, bytes(b)))
    for k in range(16):
        b = bytearray(b'\x90' * 0x200)
        b[0x100:0x106] = b'\xb8' + (0x7000 + k).to_bytes(4, 'little') + b'\xc3'
        funcs.append((GF_BASE + (4 + k) * 0x1000, bytes(b)))
    inv_frame = GF_BASE + 20 * 0x1000
    b_inv = bytearray(b'\x90' * 0x200)
    b_inv[0x100:0x106] = b'\xb8' + (0x7777).to_bytes(4, 'little') + b'\xc3'
    funcs.append((inv_frame, bytes(b_inv)))

    pdpt_low = TABLES + 0x1000
    mem, cr3 = tables(n)[0][:3], []
    mem += [
        (GD_A, (DA).to_bytes(4, 'little') + bytes(12)),
        (GD_B, (DB).to_bytes(4, 'little') + bytes(12)),
    ]
    for v in range(n):
        b = HIGH_TABLES + 0x4000 * v
        pt = {2: G_S | LEAF4K | GLOBAL, 3: G_T0 | LEAF4K | GLOBAL, INV_IDX: inv_frame | LEAF4K | GLOBAL,
              DATA_IDX: GD_A | LEAF4K | GLOBAL}
        for j, idx in enumerate(HELP_IDXS):
            pt[idx] = (GF_BASE + (4 + j) * 0x1000) | LEAF4K | GLOBAL
        mem += [
            (b, qwords({0: pdpt_low | NONLEAF, 511: (b + 0x1000) | NONLEAF})),
            (b + 0x1000, qwords({0: (b + 0x2000) | NONLEAF})),
            (b + 0x2000, qwords({0: (b + 0x3000) | NONLEAF})),
            (b + 0x3000, qwords(pt)),
        ]
        cr3.append(b)

    S_VA = KHI + 0x2100
    GD_VA = KHI + DATA_IDX * 0x1000
    INV_VA = KHI + INV_IDX * 0x1000
    pte_t = HIGH_TABLES + 0x3000 + 8 * 3
    pte_d = HIGH_TABLES + 0x3000 + 8 * DATA_IDX
    l = lab('gd')
    pge_on = '    mov rax, cr4\n    or rax, 0x80\n    mov cr4, rax\n'
    pge_off = '    mov rax, cr4\n    and rax, -129\n    mov cr4, rax\n'
    ready = lambda v: f'    mov qword [{READY + 8 * v:#x}], 1\n' + ''.join(wait_eq(READY + 8 * j, 1) for j in range(n))
    help_calls = ''.join(f'    mov rdx, {KHI + idx * 0x1000 + 0x100:#x}\n    call rdx\n' for idx in HELP_IDXS[:6])

    toggler = (
        pge_on + ready(0)
        + '    xor r8d, r8d\n    xor r9d, r9d\n    mov qword [rsp - 16], 0\n    mov qword [rsp - 8], 0\n'
        + f'    mov r12d, 1\n{l}:\n'
        + f'    mov rdx, {S_VA:#x}\n    call rdx\n'
        + help_calls
        + f'    mov rax, {GD_VA:#x}\n    mov eax, [rax]\n'
        + f'    test r12d, 1\n    jz {l}_even\n'
        + f'    mov r10, {G_T1 | LEAF4K | GLOBAL:#x}\n    mov ebx, {VB:#x}\n'
        + f'    mov r11, {GD_B | LEAF4K | GLOBAL:#x}\n    mov ecx, {DB:#x}\n'
        + f'    mov rsi, {G_T0 | LEAF4K | GLOBAL:#x}\n    mov rdi, {GD_A | LEAF4K | GLOBAL:#x}\n'
        + f'    jmp {l}_set\n{l}_even:\n'
        + f'    mov r10, {G_T0 | LEAF4K | GLOBAL:#x}\n    mov ebx, {VA:#x}\n'
        + f'    mov r11, {GD_A | LEAF4K | GLOBAL:#x}\n    mov ecx, {DA:#x}\n'
        + f'    mov rsi, {G_T1 | LEAF4K | GLOBAL:#x}\n    mov rdi, {GD_B | LEAF4K | GLOBAL:#x}\n'
        + f'{l}_set:\n'
        + (
            '' if mutate else (
                f'    mov [{pte_t:#x}], rsi\n    mov [{pte_d:#x}], rdi\n'
                + pge_off
                + f'    mov rdx, {S_VA:#x}\n    call rdx\n'
                + f'    mov rax, {GD_VA:#x}\n    mov eax, [rax]\n'
                + f'    mov [{pte_t:#x}], r10\n    mov [{pte_d:#x}], r11\n'
                + pge_on
                + f'    test r12d, 3\n    jnz {l}_invlpg\n'
                + '    mov rax, cr4\n    or rax, 0x20000\n    mov cr4, rax\n'
                + '    mov eax, 2\n    db 0x66, 0x0f, 0x38, 0x82, 0x44, 0x24, 0xf0\n'
                + '    mov rax, cr4\n    and rax, -0x20001\n    mov cr4, rax\n'
                + f'{l}_invlpg:\n'
                + f'    mov rax, {INV_VA:#x}\n    invlpg [rax]\n'
                + f'    mov rdx, {INV_VA + 0x100:#x}\n    call rdx\n'
            )
        )
        + f'    mov rdx, {S_VA:#x}\n    call rdx\n    inc r8\n'
        + '    cmp eax, ebx\n    je ' + f'{l}_c1\n    inc r9\n{l}_c1:\n'
        + f'    mov rdx, {S_VA:#x}\n    call rdx\n    inc r8\n'
        + '    cmp eax, ebx\n    je ' + f'{l}_c2\n    inc r9\n{l}_c2:\n'
        + f'    mov rax, {GD_VA:#x}\n    mov eax, [rax]\n    inc r8\n'
        + '    cmp eax, ecx\n    je ' + f'{l}_d1\n    inc r9\n{l}_d1:\n'
        + f'    inc r12d\n    cmp r12d, {K + 1}\n    jne {l}\n'
    )
    lr = lab('gdr')
    runners = [
        pge_on + ready(v)
        + f'    xor r8d, r8d\n    xor r9d, r9d\n    mov ecx, {M}\n{lr}:\n'
        + f'    mov rax, cr3\n    mov cr3, rax\n'
        + f'    mov rdx, {S_VA:#x}\n    call rdx\n    inc r8\n'
        + f'    cmp eax, {VA:#x}\n    je {lr}_ok\n    inc r9\n{lr}_ok:\n    dec ecx\n    jnz {lr}\n'
        for v in range(1, n)
    ]

    def judge(g):
        p = []
        if g[0]['r9'] or g[0]['r8'] != 3 * K:
            p.append(f"cpu0: {g[0]['r9']} mismatches in {g[0]['r8']} checks (want 0 of {3 * K})")
        for v in range(1, n):
            if g[v]['r9'] or g[v]['r8'] != M:
                p.append(f"cpu{v}: {g[v]['r9']} mismatches in {g[v]['r8']} calls (want 0 of {M})")
        return p

    return [dict(tag=variant, bodies=[toggler] + runners, funcs=funcs, memory=mem, cr3=cr3,
                 sets={'debug.translation.pic': 'off'}, shape=False, link_check_runtime=True,
                 judge=judge, counters=[])]


def frame_sys(n, variant, mutate):
    """Track 2 (`try_frame_sys` expansion): proves in-frame commit on warm 64-bit loops and verifies CR2/CR8/(V)LDMXCSR/
    MOV_FROM_SREG edge cases, Compat32 boundaries, `#UD`, and `NOP_RUN` chaining. Warm FS/GS base
    accesses, XSAVEC/XRSTOR and CR3 writes must also stay below the full-linker limits."""
    M = 200
    V55, V56, V70 = 0x55, 0x56, 0x70
    P_MAP, P_UNMAP = 0x220000, 0x221000
    pml4, pdpt, pd, pt = TABLES, TABLES + 0x1000, TABLES + 0x2000, TABLES + 0x3000
    pt_cross = 0x3C4000
    pt_entries = {k: (k << 12) | LEAF4K for k in range(256, 512)}
    pt2_entries = {k: ((0x200000 + (k << 12)) | LEAF4K) for k in range(512) if 0x200000 + (k << 12) != P_UNMAP}
    mem = [
        (pml4, qwords({0: pdpt | NONLEAF})),
        (pdpt, qwords({0: pd | NONLEAF})),
        (pd, qwords({0: pt | NONLEAF, 1: pt_cross | NONLEAF})),
        (pt, qwords(pt_entries)),
        (pt_cross, qwords(pt2_entries)),
        (VALS(0), (0x1f80).to_bytes(4, 'little') + (0x1fc0).to_bytes(4, 'little')
                  + (0x1f80).to_bytes(4, 'little') + bytes(20)
                  + (0x11f80).to_bytes(4, 'little') + (0x1d80).to_bytes(4, 'little') + bytes(0xd8)),
        (P_MAP + 0xffc, b'\x00\x00\x80\x1f'),
    ]
    cr3 = [pml4]

    d = VALS(0)
    cnt = CNT(0)
    umem, usetup = user_mode(0)
    mem += umem

    GF_CR2, GF_CTX, EXT = 0x195000, 0x196000, 0x198000
    cr2_target, ctx_target = GF_CR2 + 0x100, GF_CTX + 0x100
    cr2_code = bytearray(b'\x90' * 0x200)
    cr2_code[0x100:0x104] = b'\x0f\x20\xd3\xc3'  # prefix-free `mov rbx, cr2; ret`
    ctx_code = bytearray(b'\x90' * 0x200)
    ctx_tail = P.asm('    stmxcsr [rax]\n    ret\n')
    ctx_code[0x100:0x100 + len(ctx_tail)] = ctx_tail

    l = lab('fs')
    MX_DEF, MX_GS, MX_TMP, MX_BAD, MX_ZM = d, d + 8, d + 16, d + 32, d + 36
    F_GP, F_UD, F_PF, F_AC = d + 0x80, d + 0x88, d + 0x90, d + 0x98
    I55_RIP, I70_SUB = d + 0x40, d + 0x48
    MSR_KERNEL_GS = 0xc0000102

    _fail_bit = [0]
    def fail_tag(tag_name):
        bit = _fail_bit[0]
        _fail_bit[0] += 1
        return f'    bts qword [{d + 0xe0:#x}], {bit}\n    inc r9\n'

    def skip_op(insn, r='r11d'):
        t = lab('sk')
        return f'    mov {r}, {t}_end - {t}_at\n{t}_at:\n{insn}\n{t}_end:\n    xor {r}, {r}\n'

    setup = (
        '    xor r8d, r8d\n    xor r9d, r9d\n'
        + f'    mov qword [{d + 0xe0:#x}], 0\n'
        '    mov rax, cr4\n    or rax, 0x50200\n    mov cr4, rax\n'
        '    xor ecx, ecx\n    xgetbv\n    or eax, 7\n    xor ecx, ecx\n    xsetbv\n'
        f'    mov ecx, {MSR_KERNEL_GS:#x}\n    mov eax, {MX_GS:#x}\n    xor edx, edx\n    wrmsr\n'
        f'    mov rax, cr0\n    mov [{d + 0xc0:#x}], rax\n'
        f'    mov rax, cr3\n    mov [{d + 0xc8:#x}], rax\n'
        f'    mov rax, cr4\n    mov [{d + 0xd0:#x}], rax\n'
        f'    mov eax, [rel {l}_mx_daz]\n'
        '    mov r14d, 2\n    mov r15d, 5\n'
    )

    def chk(cond_ok, name):
        t = lab('ck')
        return f'    {cond_ok} {t}\n' + fail_tag(name) + f'{t}:\n'

    warm_loop = (
        f'    mov r12d, {M}\n    mov rbp, {d:#x}\n    mov esi, {d:#x}\n{l}_loop:\n'
        + ('    mov cr8, r14\n    mov rax, cr8\n    cmp rax, 2\n' if not mutate
           else '    mov cr8, r15\n    mov rax, cr8\n    cmp rax, 2\n')
        + chk('je', 'w_cr8')
        + f'    mov rax, cr0\n    cmp rax, [{d + 0xc0:#x}]\n' + chk('je', 'w_cr0')
        + f'    mov rax, cr3\n    cmp rax, [{d + 0xc8:#x}]\n' + chk('je', 'w_cr3')
        + f'    mov rax, cr4\n    cmp rax, [{d + 0xd0:#x}]\n' + chk('je', 'w_cr4')
        + '    mov cr8, r15\n    mov cr8, r14\n'
        + f'    ldmxcsr [rbp + 4]\n    stmxcsr [rbp + 16]\n    cmp dword [rbp + 16], 0x1fc0\n' + chk('je', 'w_mx1')
        + f'    ldmxcsr [rel {l}_mx_daz]\n    stmxcsr [rbp + 16]\n    cmp dword [rbp + 16], 0x1fc0\n' + chk('je', 'w_mx2')
        + f'    vldmxcsr [esi]\n    stmxcsr [rbp + 16]\n    cmp dword [rbp + 16], 0x1f80\n' + chk('je', 'w_mx3')
        + f'    swapgs\n    ldmxcsr [gs:0]\n    stmxcsr [rbp + 16]\n    cmp dword [rbp + 16], 0x1f80\n' + chk('je', 'w_mx4')
        + '    swapgs\n'
        + f'    mov rbx, 0xdeadbeef12340000\n    mov bx, ds\n    mov rcx, 0xdeadbeef12340010\n    cmp rbx, rcx\n' + chk('je', 'w_s1')
        + f'    mov eax, fs\n    test eax, eax\n' + chk('jz', 'w_s2')
        + f'    xor ecx, ecx\n    mov rcx, gs\n    test rcx, rcx\n' + chk('jz', 'w_s3')
        + f'    mov eax, {d:#x}\n    wrfsbase rax\n    rdfsbase rcx\n    cmp rcx, rax\n' + chk('je', 'w_fs')
        + '    cmp dword [fs:0], 0x1f80\n' + chk('je', 'w_fs_mem')
        + '    wrgsbase eax\n    swapgs\n    rdgsbase rbx\n'
        + f'    cmp rbx, {MX_GS:#x}\n' + chk('je', 'w_gs_swap')
        + '    swapgs\n    rdgsbase ebx\n    cmp rbx, rax\n' + chk('je', 'w_gs')
        + '    movd xmm0, r12d\n    mov eax, 7\n    xor edx, edx\n    xsavec [0x230000]\n'
        + '    pxor xmm0, xmm0\n    xrstor [0x230000]\n    movd ecx, xmm0\n    cmp ecx, r12d\n' + chk('je', 'w_xstate')
        + f'    mov rax, [{d + 0xc8:#x}]\n    mov cr3, rax\n'
        + f'    inc r8\n    dec r12d\n    jnz {l}_loop\n'
        + '    xor eax, eax\n    mov cr8, rax\n'
        + f'    jmp {l}_after_mx_const\n{l}_mx_daz: dd 0x1fc0\n{l}_after_mx_const:\n'
    )

    edge_cr2 = (
        f'    mov dword [{d + 0xd8:#x}], 2\n{l}_cr2_loop:\n'
        + '    mov rax, 0x12345678abcd0042\n    mov cr2, rax\n'
        f'    xor ebx, ebx\n    mov rdx, {cr2_target:#x}\n    call rdx\n'
        f'    mov rcx, 0x12345678abcd0042\n    cmp rbx, rcx\n' + chk('je', 'cr2')
        + f'    dec dword [{d + 0xd8:#x}]\n    jnz {l}_cr2_loop\n'
    )

    sti_blk = f'{l}_sti_target:\n    sti\n    nop\n    cli\n    jmp {l}_sti_done\n'
    sti2_blk = f'{l}_sti2_target:\n    sti\n    nop\n    cli\n    jmp {l}_sti2_done\n'
    sti3_blk = f'{l}_sti3_target:\n    sti\n    nop\n    cli\n    jmp {l}_sti3_done\n'
    edge_cr8_irqs = (
        f'    mov dword [{d + 0xd8:#x}], 2\n{l}_irq_loop:\n'
        f'    cli\n    mov qword [{cnt + 8 * V55:#x}], 0\n    mov qword [{cnt + 8 * V56:#x}], 0\n'
        f'    mov qword [{I55_RIP:#x}], 0\n    mov qword [{I70_SUB:#x}], 0\n'
        f'    xor eax, eax\n    mov cr8, rax\n'
        f'    mov eax, 8\n    mov cr8, rax\n'
        f'    mov ecx, 0x830\n    mov eax, {V55:#x}\n    xor edx, edx\n    wrmsr\n'
        f'    sti\n    nop\n    cmp qword [{cnt + 8 * V55:#x}], 0\n' + chk('je', 'irq_a0')
        + f'    mov eax, 2\n    mov cr8, rax\n{l}_after_cr8:\n    nop\n    cli\n'
        + f'    cmp qword [{cnt + 8 * V55:#x}], 1\n' + chk('je', 'irq_a1')
        + f'    mov rax, {l}_after_cr8\n    cmp [{I55_RIP:#x}], rax\n' + chk('je', 'irq_arip')
        + f'    mov eax, 8\n    mov cr8, rax\n'
        f'    mov ecx, 0x830\n    mov eax, {V55:#x}\n    xor edx, edx\n    wrmsr\n'
        f'    cmp qword [{cnt + 8 * V55:#x}], 1\n' + chk('je', 'irq_b0')
        + f'    mov eax, 2\n    mov cr8, rax\n    jmp {l}_sti_target\n{sti_blk}{l}_sti_done:\n'
        f'    cmp qword [{cnt + 8 * V55:#x}], 2\n' + chk('je', 'irq_b1')
        + f'    mov eax, 2\n    mov cr8, rax\n'
        f'    mov ecx, 0x830\n    mov eax, {V56:#x}\n    xor edx, edx\n    wrmsr\n'
        f'    mov eax, 8\n    mov cr8, rax\n    jmp {l}_sti2_target\n{sti2_blk}{l}_sti2_done:\n'
        f'    cmp qword [{cnt + 8 * V56:#x}], 0\n' + chk('je', 'irq_c0')
        + f'    mov eax, 2\n    mov cr8, rax\n    sti\n    nop\n    cli\n'
        f'    cmp qword [{cnt + 8 * V56:#x}], 1\n' + chk('je', 'irq_c1')
        + f'    mov ecx, 0x808\n    mov eax, 0x5f\n    xor edx, edx\n    wrmsr\n'
        f'    mov ecx, 0x830\n    mov eax, {V55:#x}\n    xor edx, edx\n    wrmsr\n'
        f'    mov eax, 5\n    mov cr8, rax\n    jmp {l}_sti3_target\n{sti3_blk}{l}_sti3_done:\n'
        f'    cmp qword [{cnt + 8 * V55:#x}], 2\n' + chk('je', 'irq_d0')
        + f'    mov eax, 2\n    mov cr8, rax\n    sti\n    nop\n    cli\n'
        f'    cmp qword [{cnt + 8 * V55:#x}], 3\n' + chk('je', 'irq_d1')
        + f'    mov qword [{I70_SUB:#x}], 0\n'
        f'    mov eax, 4\n    mov cr8, rax\n'
        f'    mov ecx, 0x830\n    mov eax, {V70:#x}\n    xor edx, edx\n    wrmsr\n'
        f'    sti\n    nop\n    cli\n'
        f'    cmp qword [{I70_SUB:#x}], 1\n' + chk('je', 'irq_e0')
        + f'    cmp qword [{cnt + 8 * V55:#x}], 4\n' + chk('je', 'irq_e1')
        + f'    mov eax, 4\n    mov cr8, rax\n    mov ecx, 0x808\n    rdmsr\n'
        f'    cmp eax, 0x40\n' + chk('je', 'tpr_ok')
        + f'    dec dword [{d + 0xd8:#x}]\n    jnz {l}_irq_loop\n'
        + '    xor eax, eax\n    mov cr8, rax\n'
        + '    mov eax, 16\n'
        + skip_op('    mov cr8, rax')
        + f'    cmp qword [{F_GP:#x}], 1\n' + chk('je', 'cr8_gp')
    )

    edge_mxcsr = (
        f'    ldmxcsr [{MX_DEF:#x}]\n'
        + skip_op(f'    ldmxcsr [{MX_BAD:#x}]')
        + f'    cmp qword [{F_GP:#x}], 2\n' + chk('je', 'mx_gp1')
        + f'    stmxcsr [{MX_TMP:#x}]\n    cmp dword [{MX_TMP:#x}], 0x1f80\n' + chk('je', 'mx_gp2')
        + f'    mov dword [{d + 0xd8:#x}], 2\n{l}_mx_loop:\n'
        + f'    fninit\n    fld1\n    fldz\n    fdivp st1, st0\n'
        f'    ldmxcsr [{MX_DEF:#x}]\n    xor eax, eax\n    fstsw ax\n    test eax, 4\n' + chk('jnz', 'x87_ze')
        + f'    fninit\n'
        f'    mov eax, 0x3f800000\n    movd xmm0, eax\n    xorps xmm1, xmm1\n    divss xmm0, xmm1\n'
        f'    ldmxcsr [{MX_ZM:#x}]\n    mov rax, {MX_TMP:#x}\n    mov rdx, {ctx_target:#x}\n    call rdx\n'
        f'    ldmxcsr [{MX_DEF:#x}]\n'
        f'    cmp dword [{MX_TMP:#x}], 0x1d80\n' + chk('je', 'ctx_ok')
        + f'    dec dword [{d + 0xd8:#x}]\n    jnz {l}_mx_loop\n'
        + skip_op(f'    ldmxcsr [{P_MAP + 0xffe:#x}]')
        + f'    cmp qword [{F_PF:#x}], 1\n' + chk('je', 'pf1')
        + f'    cmp qword [{F_GP:#x}], 2\n' + chk('je', 'pf2')
        + skip_op(f'    ldmxcsr [{P_UNMAP:#x}]')
        + f'    cmp qword [{F_PF:#x}], 2\n' + chk('je', 'pf3')
        + skip_op('    db 0x8c, 0xf0')
        + f'    cmp qword [{F_UD:#x}], 1\n' + chk('je', 'ud_ok')
        + f'    mov dword [{d + 0xd8:#x}], 2\n{l}_ncr3_loop:\n'
        + f'    xor eax, eax\n    nop\n    nop\n    mov rax, cr3\n'
        f'    cmp rax, [{d + 0xc8:#x}]\n' + chk('je', 'nop_cr3')
        + f'    dec dword [{d + 0xd8:#x}]\n    jnz {l}_ncr3_loop\n'
    )

    cpl3_and_compat = (
        '    mov rax, cr0\n    or rax, 0x40000\n    mov cr0, rax\n'
        + usetup
        + to_user(0, f'{l}_u64', cs=0x23, rflags=0x43202)
        + f'{l}_u64:\n'
        + skip_op(f'    ldmxcsr [{MX_DEF + 1:#x}]')
        + '    int 0x82\n'
        + f'    mov esi, {USTACK(0) - 0x40:#x}\n'
        + to_user(0, f'{l}_u32', cs=0x2b, rflags=0x3202)
        + f'{l}_u32:\n'
        + '    db 0xb8, 0x00, 0x00, 0x34, 0x12\n'
        + '    db 0x66, 0x8c, 0xe0\n'
        + '    db 0x3d, 0x00, 0x00, 0x34, 0x12\n'
        + chk('je', 'c32')
        + '    db 0x31, 0xc0\n'
        + '    db 0x8e, 0xd8\n'
        + '    db 0xbb, 0x03, 0x00, 0x00, 0x00\n'
        + '    db 0x0f, 0xae, 0x16\n'
        + '    db 0x31, 0xdb\n'
        + '    db 0xcd, 0x80\n'
    )

    body = setup + warm_loop + edge_cr2 + edge_cr8_irqs + edge_mxcsr + cpl3_and_compat
    tail = (
        f'    mov rax, [{F_AC:#x}]\n    cmp rax, 1\n' + chk('je', 't_ac')
        + f'    mov rax, [{F_GP:#x}]\n    cmp rax, 3\n' + chk('je', 't_gp')
        + f'    mov rax, [{F_PF:#x}]\n    cmp rax, 2\n' + chk('je', 't_pf')
        + f'    mov rax, [{F_UD:#x}]\n    cmp rax, 1\n' + chk('je', 't_ud')
        + f'    mov r10, [{F_AC:#x}]\n    mov r11, [{F_GP:#x}]\n'
        + f'    mov r12, [{F_PF:#x}]\n    mov r13, [{F_UD:#x}]\n'
        + f'    mov r14, [{d + 0xe8:#x}]\n    mov r15, [{d + 0xe0:#x}]\n'
        + '    nop\n'
    )

    ext_src = f"""org {EXT:#x}
    times 0x000 - ($ - $$) int3
    test r11, r11
    jnz .gp64
    test rbx, rbx
    jz .bad_gp
    inc qword [{F_GP:#x}]
    add qword [rsp + 8], rbx
    xor ebx, ebx
    add rsp, 8
    iretq
.gp64:
    inc qword [{F_GP:#x}]
    add qword [rsp + 8], r11
    xor r11d, r11d
    add rsp, 8
    iretq
    times 0x080 - ($ - $$) int3
    test r11, r11
    jz .bad_ud
    inc qword [{F_UD:#x}]
    add qword [rsp], r11
    xor r11d, r11d
    iretq
    times 0x100 - ($ - $$) int3
    test r11, r11
    jz .bad_pf
    inc qword [{F_PF:#x}]
    add qword [rsp + 8], r11
    xor r11d, r11d
    add rsp, 8
    iretq
    times 0x180 - ($ - $$) int3
    test r11, r11
    jz .bad_ac
    inc qword [{F_AC:#x}]
    add qword [rsp + 8], r11
    xor r11d, r11d
    add rsp, 8
    iretq
    times 0x200 - ($ - $$) int3
    push rax
    push rcx
    push rdx
    inc qword [{cnt + 8 * V55:#x}]
    mov rax, [rsp + 24]
    mov [{I55_RIP:#x}], rax
    mov ecx, 0x80b
    xor eax, eax
    xor edx, edx
    wrmsr
    pop rdx
    pop rcx
    pop rax
    iretq
    times 0x280 - ($ - $$) int3
    push rax
    push rcx
    push rdx
    inc qword [{cnt + 8 * V56:#x}]
    mov ecx, 0x80b
    xor eax, eax
    xor edx, edx
    wrmsr
    pop rdx
    pop rcx
    pop rax
    iretq
    times 0x300 - ($ - $$) int3
    push rax
    push rcx
    push rdx
    inc qword [{cnt + 8 * V70:#x}]
    mov eax, 8
    mov cr8, rax
    mov ecx, 0x830
    mov eax, {V55:#x}
    xor edx, edx
    wrmsr
    mov eax, 2
    mov cr8, rax
    sti
    nop
    cli
    cmp qword [{cnt + 8 * V55:#x}], 3
    jne .v70_skip
    mov qword [{I70_SUB:#x}], 1
.v70_skip:
    mov ecx, 0x80b
    xor eax, eax
    xor edx, edx
    wrmsr
    pop rdx
    pop rcx
    pop rax
    iretq
    times 0x380 - ($ - $$) int3
    mov qword [rsp + 8], 0x08
    and qword [rsp + 16], -0x40001
    mov qword [rsp + 24], {STACK(0):#x}
    mov qword [rsp + 32], 0x10
    iretq
.bad_gp:
    mov rax, [rsp + 8]
    mov qword [{d + 0xe8:#x}], 13
    jmp .bad_common
.bad_ud:
    mov rax, [rsp]
    mov qword [{d + 0xe8:#x}], 6
    jmp .bad_common
.bad_pf:
    mov rax, [rsp + 8]
    mov qword [{d + 0xe8:#x}], 14
    jmp .bad_common
.bad_ac:
    mov rax, [rsp + 8]
    mov qword [{d + 0xe8:#x}], 17
.bad_common:
    shl qword [{d + 0xe8:#x}], 48
    or qword [{d + 0xe8:#x}], rax
    inc r9
    mov rax, {CODE(0) + H_END:#x}
    jmp rax
"""
    funcs = [(GF_CR2, bytes(cr2_code)), (GF_CTX, bytes(ctx_code)), (EXT, P.asm(ext_src))]
    off = EXT - CODE(0)
    gates = {13: off + 0x000, 6: off + 0x080, 14: off + 0x100, 17: off + 0x180,
             V55: off + 0x200, V56: off + 0x280, V70: off + 0x300, 0x82: off + 0x380}

    def judge(g):
        x = g[0]
        if x['r8'] != M or x['r9'] != 0:
            return [f"cpu0: iters {x['r8']} (want {M}), mismatches {x['r9']}, fail_mask {x['r15']:#x}, bad {x['r14']:#x}, counts {(x['r10'], x['r11'], x['r12'], x['r13'])}"]
        return []

    counters = [
        ('unified', 'link_none.moved', '<=', 120, 'default-block'),
        ('unified', 'link_trips', '<=', 220, 'default-block'),
    ]
    sets = {'debug.translation.pic': 'off'}
    if variant == 'barriers':
        sets['engine.speculation_barriers'] = True
    return [dict(tag=variant, bodies=[body], tails=[tail], funcs=funcs, memory=mem, cr3=cr3,
                 sets=sets, shape=False, gates=gates, judge=judge, counters=counters,
                 metrics=[('unified', 'link_trips'), ('unified', 'link_none.moved'), ('unified', 'sys_current_misses')])]


def ldmxcsr_fast(n, variant, mutate):
    """Resident inline (V)LDMXCSR fast path: verifies immediate FP control/rounding/DAZ/FTZ changes, sticky flag
    discard, context-change paths (#XM unmask, no-AFP DAZ/FTZ, accurate mode, 32-bit --fp-trap-flags), reserved-bit
    #GP(0) at exact RIP, block-entry RFLAGS.RF clearing/preservation, and [m32] data watchpoints, all with steps == 0
    (except the intentional watchpoint step)."""
    d = VALS(0)
    M = 200
    EXT = 0x199000
    l = lab('lm')

    # Data slots in VALS(0) (user-accessible identity 2 MiB page).
    MX_DEF   = d + 0x00   # 0x1f80 (RN, all masked, no DAZ/FTZ)
    MX_FTZ   = d + 0x04   # 0x9fc0 (FTZ | DAZ | RN, all masked)
    MX_UP    = d + 0x08   # 0x5f80 (RC=+inf, all masked, no DAZ/FTZ)
    MX_ZM    = d + 0x0c   # 0x1d80 (unmask ZE: bit 9 clear)
    MX_BAD1  = d + 0x10   # 0x0001_1f80 (reserved bit 16 set -> #GP(0))
    MX_BAD2  = d + 0x14   # 0x8000_1f80 (reserved bit 31 set -> #GP(0))
    MX_TMP   = d + 0x18   # STMXCSR scratch
    F_ONE    = d + 0x20   # 1.0f  (0x3f80_0000)
    F_ZERO   = d + 0x24   # 0.0f  (0x0000_0000)
    F_DEN    = d + 0x28   # 1.4e-45f denormal (0x0000_0001)
    F_MINN   = d + 0x2c   # 2^-126 min normal (0x0080_0000)
    F_HALF   = d + 0x30   # 0.5f  (0x3f00_0000)
    F_EPS    = d + 0x34   # 2^-24 (0x3380_0000): 1.0f + 2^-24 = 0x3f800000 (RN) / 0x3f800001 (+inf)
    MX_WPOK  = d + 0x38   # 0x9fc0 (4-byte aligned watchpoint target)
    MX_WPBAD = d + 0x3c   # 0x0001_1f80 (4-byte aligned watchpoint target, reserved bit)

    F_GP     = d + 0x80
    F_XM     = d + 0x88
    F_DB     = d + 0x90
    GP_ERR   = d + 0x98
    GP_RIP   = d + 0xa0
    GP_RFL   = d + 0xa8
    XM_RIP   = d + 0xb0
    DB_RIP   = d + 0xb8
    DB_DR6   = d + 0xc0
    FAIL_MSK = d + 0xc8
    FAIL_CNT = d + 0xd0
    ITER_CNT = d + 0xd8

    init_words = [
        0x1f80, 0x9fc0, 0x5f80, 0x1d80, 0x00011f80, 0x80001f80, 0, 0,
        0x3f800000, 0x00000000, 0x00000001, 0x00800000, 0x3f000000, 0x33800000, 0x9fc0, 0x00011f80,
    ]
    mem = [(d, b''.join(w.to_bytes(4, 'little') for w in init_words) + bytes(0xc0))]

    _fail_bit = [0]
    def chk(cond_ok):
        bit = _fail_bit[0]
        _fail_bit[0] += 1
        t = lab('ck')
        return f'    {cond_ok} {t}\n    bts qword [{FAIL_MSK:#x}], {bit}\n    inc qword [{FAIL_CNT:#x}]\n{t}:\n'

    def chk32(cond_ok):
        bit = _fail_bit[0]
        _fail_bit[0] += 1
        t = lab('ck')
        return f'    {cond_ok} {t}\n    or dword [{FAIL_MSK:#x}], {1 << bit:#x}\n    inc dword [{FAIL_CNT:#x}]\n{t}:\n'

    def skip64(insn):
        t = lab('sk')
        return f'    mov r11d, {t}_end - {t}_at\n{t}_at:\n{insn}\n{t}_end:\n    xor r11d, r11d\n', f'{t}_at'

    # Shared exception handlers at EXT:
    # +0x000: #GP(13)  +0x080: #XM(19)  +0x100: #DB(1)
    ext_src = f"""org {EXT:#x}
    times 0x000 - ($ - $$) int3
    push rax
    mov rax, [rsp + 8]
    mov [{GP_ERR:#x}], rax
    mov rax, [rsp + 16]
    mov [{GP_RIP:#x}], rax
    mov rax, [rsp + 32]
    mov [{GP_RFL:#x}], rax
    and qword [rsp + 32], ~0x10000
    inc qword [{F_GP:#x}]
    test r11, r11
    jnz .gp64
    test rbx, rbx
    jz .gp_hang
    add [rsp + 16], rbx
    xor ebx, ebx
    jmp .gp_ret
.gp64:
    add [rsp + 16], r11
    xor r11d, r11d
.gp_ret:
    pop rax
    add rsp, 8
    iretq
.gp_hang:
    int3
    times 0x080 - ($ - $$) int3
    push rax
    mov rax, [rsp + 8]
    mov [{XM_RIP:#x}], rax
    inc qword [{F_XM:#x}]
    add [rsp + 8], r11
    xor r11d, r11d
    pop rax
    iretq
    times 0x100 - ($ - $$) int3
    push rax
    mov rax, [rsp + 8]
    mov [{DB_RIP:#x}], rax
    mov rax, dr6
    mov [{DB_DR6:#x}], rax
    xor eax, eax
    mov dr6, rax
    or qword [rsp + 24], 0x10000
    inc qword [{F_DB:#x}]
    pop rax
    iretq
"""
    funcs = [(EXT, P.asm(ext_src))]
    off = EXT - CODE(0)
    gates = {13: off + 0x000, 19: off + 0x080, 1: off + 0x100}

    sse_enable = (
        '    mov rax, cr0\n    and rax, ~0xc\n    mov cr0, rax\n'
        '    mov rax, cr4\n    or rax, 0x40600\n    mov cr4, rax\n'
        '    xor ecx, ecx\n    xgetbv\n    or eax, 7\n    xor ecx, ecx\n    xsetbv\n'
        '    xor r11d, r11d\n    xor ebx, ebx\n'
    )

    if variant == 'trap32':
        umem, usetup = user_mode(0)
        mem += umem
        u_src = (
            f'org {UCODE(0):#x}\nbits 32\n'
            f'    mov ecx, {M}\n'
            f'{l}_u32:\n'
            # 1. Sticky flag raised via trap, cleared via inline LDMXCSR, then raised again (proves trap re-armed).
            f'    ldmxcsr [{MX_DEF:#x}]\n'
            f'    movss xmm0, [{F_ONE:#x}]\n    divss xmm0, [{F_ZERO:#x}]\n'
            f'    stmxcsr [{MX_TMP:#x}]\n    cmp dword [{MX_TMP:#x}], 0x1f84\n' + chk32('je')
            + f'    ldmxcsr [{MX_DEF:#x}]\n'
            f'    stmxcsr [{MX_TMP:#x}]\n    cmp dword [{MX_TMP:#x}], 0x1f80\n' + chk32('je')
            + f'    movss xmm0, [{F_ONE:#x}]\n    divss xmm0, [{F_ZERO:#x}]\n'
            f'    stmxcsr [{MX_TMP:#x}]\n    cmp dword [{MX_TMP:#x}], 0x1f84\n' + chk32('je')
            # 2. Control change (RC=+inf) inside trap_flags_mode: discards ZE, changes rounding immediately, still traps PE/ZE.
            + f'    ldmxcsr [{MX_UP:#x}]\n'
            f'    stmxcsr [{MX_TMP:#x}]\n    cmp dword [{MX_TMP:#x}], 0x5f80\n' + chk32('je')
            + f'    movss xmm0, [{F_ONE:#x}]\n    addss xmm0, [{F_EPS:#x}]\n    movd eax, xmm0\n'
            f'    cmp eax, {0x3f800000 if mutate else 0x3f800001:#x}\n' + chk32('je')
            + f'    movss xmm0, [{F_ONE:#x}]\n    divss xmm0, [{F_ZERO:#x}]\n'
            f'    stmxcsr [{MX_TMP:#x}]\n    cmp dword [{MX_TMP:#x}], 0x5fa4\n' + chk32('je')
            # 3. DAZ+FTZ exit from trap_flags_mode (context + trap-mode change), then re-entry into trap_flags_mode.
            + f'    ldmxcsr [{MX_FTZ:#x}]\n'
            f'    stmxcsr [{MX_TMP:#x}]\n    cmp dword [{MX_TMP:#x}], 0x9fc0\n' + chk32('je')
            + f'    movss xmm0, [{F_DEN:#x}]\n    addss xmm0, [{F_ZERO:#x}]\n    movd eax, xmm0\n'
            f'    test eax, eax\n' + chk32('jz')
            + f'    ldmxcsr [{MX_DEF:#x}]\n'
            f'    stmxcsr [{MX_TMP:#x}]\n    cmp dword [{MX_TMP:#x}], 0x1f80\n' + chk32('je')
            + f'    movss xmm0, [{F_DEN:#x}]\n    addss xmm0, [{F_ZERO:#x}]\n    movd eax, xmm0\n'
            f'    cmp eax, 1\n' + chk32('je')
            + f'    movss xmm0, [{F_ONE:#x}]\n    addss xmm0, [{F_EPS:#x}]\n    movd eax, xmm0\n'
            f'    cmp eax, 0x3f800000\n' + chk32('je')
            + f'    inc dword [{ITER_CNT:#x}]\n    dec ecx\n    jnz {l}_u32\n'
            # 4. Reserved-bit #GP(0) in 32-bit mode leaves MXCSR (0x1fa0 with PE from addss) unchanged.
            + f'    mov ebx, {l}_gp32_end - {l}_gp32\n'
            f'{l}_gp32:\n    ldmxcsr [{MX_BAD1:#x}]\n{l}_gp32_end:\n    xor ebx, ebx\n'
            f'    cmp dword [{F_GP:#x}], 1\n' + chk32('je')
            + f'    cmp dword [{GP_ERR:#x}], 0\n' + chk32('je')
            + f'    cmp dword [{GP_RIP:#x}], {l}_gp32\n' + chk32('je')
            + f'    stmxcsr [{MX_TMP:#x}]\n    cmp dword [{MX_TMP:#x}], 0x1fa0\n' + chk32('je')
            + '    int 0x80\n'
        )
        funcs.append((UCODE(0), P.asm(u_src)))
        body = (
            sse_enable + usetup
            + '    mov eax, 0x1b\n    mov ds, eax\n    mov es, eax\n    xor eax, eax\n    mov fs, eax\n    mov gs, eax\n'
            + to_user(0, f'{UCODE(0):#x}', cs=0x2b, rflags=0x3202)
        )
        tail = f'    mov r8, [{ITER_CNT:#x}]\n    mov r9, [{FAIL_CNT:#x}]\n    mov r15, [{FAIL_MSK:#x}]\n'
        sets = {'debug.translation.hide_features': ['afp']}
        counters = [
            ('stats', 'steps', '<=', 0, 'default-block'),
            ('k1', 'uncached.steps', '<=', 0, 'default-block'),
        ]
    elif variant == 'watch':
        sk_bad, bad_lbl = skip64(f'    ldmxcsr [{MX_WPBAD:#x}]')
        def iret_rf(target_lbl):
            return (
                '    push 0x10\n    mov rax, rsp\n    add rax, 8\n    push rax\n'
                f'    push 0x10002\n    push 0x08\n    lea rax, [rel {target_lbl}]\n    push rax\n    iretq\n'
            )
        body = (
            sse_enable
            + f'    ldmxcsr [{MX_DEF:#x}]\n'
            # 1. Valid watched [m32]: #DB fires after LDMXCSR with DR6.B0=1 and MXCSR updated to 0x9fc0.
            + f'    xor eax, eax\n    mov dr6, rax\n'
            f'    mov rax, {MX_WPOK:#x}\n    mov dr0, rax\n'
            f'    mov eax, 0x000f0401\n    mov dr7, rax\n'
            f'    ldmxcsr [{MX_WPOK:#x}]\n{l}_after_wp:\n'
            f'    xor eax, eax\n    mov dr7, rax\n'
            f'    cmp qword [{F_DB:#x}], {2 if mutate else 1}\n' + chk('je')
            + f'    test qword [{DB_DR6:#x}], 1\n' + chk('jnz')
            + f'    lea rax, [rel {l}_after_wp]\n    cmp [{DB_RIP:#x}], rax\n' + chk('je')
            + f'    stmxcsr [{MX_TMP:#x}]\n    cmp dword [{MX_TMP:#x}], 0x9fc0\n' + chk('je')
            # 2. Reserved-bit watched [m32]: #GP(0) fires at LDMXCSR, #DB MUST NOT fire.
            + f'    xor eax, eax\n    mov dr6, rax\n    mov qword [{DB_DR6:#x}], 0\n'
            f'    mov rax, {MX_WPBAD:#x}\n    mov dr0, rax\n'
            f'    mov eax, 0x000f0401\n    mov dr7, rax\n'
            + sk_bad
            + f'    xor eax, eax\n    mov dr7, rax\n'
            f'    cmp qword [{F_GP:#x}], 1\n' + chk('je')
            + f'    cmp qword [{GP_ERR:#x}], 0\n' + chk('je')
            + f'    lea rax, [rel {bad_lbl}]\n    cmp [{GP_RIP:#x}], rax\n' + chk('je')
            + f'    cmp qword [{F_DB:#x}], 1\n' + chk('je')
            + f'    mov rax, dr6\n    test eax, 1\n' + chk('jz')
            + f'    stmxcsr [{MX_TMP:#x}]\n    cmp dword [{MX_TMP:#x}], 0x9fc0\n' + chk('je')
            # 3a. Block-entry RFLAGS.RF=1 cleared by same-context inline LDMXCSR -> DR0 exec bp fires on next insn.
            + f'    ldmxcsr [{MX_DEF:#x}]\n'
            f'    xor eax, eax\n    mov dr6, rax\n'
            f'    lea rax, [rel {l}_rf1_next]\n    mov dr0, rax\n'
            f'    mov eax, 0x401\n    mov dr7, rax\n'
            + iret_rf(f'{l}_rf1_start')
            + f'{l}_rf1_start:\n    ldmxcsr [{MX_UP:#x}]\n{l}_rf1_next:\n    nop\n'
            f'    xor eax, eax\n    mov dr7, rax\n'
            f'    cmp qword [{F_DB:#x}], 2\n' + chk('je')
            + f'    lea rax, [rel {l}_rf1_next]\n    cmp [{DB_RIP:#x}], rax\n' + chk('je')
            + f'    stmxcsr [{MX_TMP:#x}]\n    cmp dword [{MX_TMP:#x}], 0x5f80\n' + chk('je')
            # 3b. Block-entry RFLAGS.RF=1 suppresses DR0 exec bp on the entry LDMXCSR itself.
            + f'    xor eax, eax\n    mov dr6, rax\n'
            f'    lea rax, [rel {l}_rf2_start]\n    mov dr0, rax\n'
            f'    mov eax, 0x401\n    mov dr7, rax\n'
            + iret_rf(f'{l}_rf2_start')
            + f'{l}_rf2_start:\n    ldmxcsr [{MX_DEF:#x}]\n    nop\n'
            f'    xor eax, eax\n    mov dr7, rax\n'
            f'    cmp qword [{F_DB:#x}], 2\n' + chk('je')
            + f'    stmxcsr [{MX_TMP:#x}]\n    cmp dword [{MX_TMP:#x}], 0x1f80\n' + chk('je')
            # 3c. Block-entry RFLAGS.RF=1 cleared by context-changing inline LDMXCSR -> DR0 exec bp fires on next insn.
            + f'    xor eax, eax\n    mov dr6, rax\n'
            f'    lea rax, [rel {l}_rf3_next]\n    mov dr0, rax\n'
            f'    mov eax, 0x401\n    mov dr7, rax\n'
            + iret_rf(f'{l}_rf3_start')
            + f'{l}_rf3_start:\n    ldmxcsr [{MX_ZM:#x}]\n{l}_rf3_next:\n    nop\n'
            f'    xor eax, eax\n    mov dr7, rax\n'
            f'    cmp qword [{F_DB:#x}], 3\n' + chk('je')
            + f'    lea rax, [rel {l}_rf3_next]\n    cmp [{DB_RIP:#x}], rax\n' + chk('je')
            + f'    stmxcsr [{MX_TMP:#x}]\n    cmp dword [{MX_TMP:#x}], 0x1d80\n' + chk('je')
            + f'    ldmxcsr [{MX_DEF:#x}]\n'
            f'    mov qword [{ITER_CNT:#x}], {M}\n'
        )
        tail = f'    mov r8, [{ITER_CNT:#x}]\n    mov r9, [{FAIL_CNT:#x}]\n    mov r15, [{FAIL_MSK:#x}]\n'
        sets = {}
        counters = []
    else:
        sk_xm, xm_lbl = skip64(f'    divss xmm0, [{F_ZERO:#x}]')
        sk_gp1, gp1_lbl = skip64(f'    ldmxcsr [{MX_BAD1:#x}]')
        sk_gp2, gp2_lbl = skip64(f'    vldmxcsr [{MX_BAD2:#x}]')
        body = (
            sse_enable
            # 1. Tight loop toggling 0x1f80 <-> 0x9fc0 <-> 0x5f80 via LDMXCSR and VLDMXCSR.
            + f'    mov r12d, {M}\n{l}_loop:\n'
            # Raise sticky ZE before LDMXCSR 0x9fc0.
            + f'    movss xmm0, [{F_ONE:#x}]\n    divss xmm0, [{F_ZERO:#x}]\n'
            f'    ldmxcsr [{MX_FTZ:#x}]\n'
            f'    stmxcsr [{MX_TMP:#x}]\n    cmp dword [{MX_TMP:#x}], 0x9fc0\n' + chk('je')
            + f'    movss xmm0, [{F_DEN:#x}]\n    addss xmm0, [{F_ZERO:#x}]\n    movd eax, xmm0\n'
            f'    cmp eax, {1 if mutate else 0}\n' + chk('je')
            + f'    movss xmm0, [{F_MINN:#x}]\n    mulss xmm0, [{F_HALF:#x}]\n    movd eax, xmm0\n'
            f'    test eax, eax\n' + chk('jz')
            # Raise sticky ZE before VLDMXCSR 0x5f80 (+inf).
            + f'    movss xmm0, [{F_ONE:#x}]\n    divss xmm0, [{F_ZERO:#x}]\n'
            f'    vldmxcsr [{MX_UP:#x}]\n'
            f'    stmxcsr [{MX_TMP:#x}]\n    cmp dword [{MX_TMP:#x}], 0x5f80\n' + chk('je')
            + f'    movss xmm0, [{F_ONE:#x}]\n    addss xmm0, [{F_EPS:#x}]\n    movd eax, xmm0\n'
            f'    cmp eax, 0x3f800001\n' + chk('je')
            + f'    movss xmm0, [{F_DEN:#x}]\n    addss xmm0, [{F_ZERO:#x}]\n    movd eax, xmm0\n'
            f'    cmp eax, 1\n' + chk('je')
            # Raise sticky ZE before LDMXCSR 0x1f80 (RN, no DAZ/FTZ).
            + f'    movss xmm0, [{F_ONE:#x}]\n    divss xmm0, [{F_ZERO:#x}]\n'
            f'    ldmxcsr [{MX_DEF:#x}]\n'
            f'    stmxcsr [{MX_TMP:#x}]\n    cmp dword [{MX_TMP:#x}], 0x1f80\n' + chk('je')
            + f'    movss xmm0, [{F_ONE:#x}]\n    addss xmm0, [{F_EPS:#x}]\n    movd eax, xmm0\n'
            f'    cmp eax, 0x3f800000\n' + chk('je')
            + f'    movss xmm0, [{F_DEN:#x}]\n    addss xmm0, [{F_ZERO:#x}]\n    movd eax, xmm0\n'
            f'    cmp eax, 1\n' + chk('je')
            + f'    inc qword [{ITER_CNT:#x}]\n    dec r12d\n    jnz {l}_loop\n'
            # 2. Context-change path: unmask ZE (#XM), take #XM, re-mask ZE via VLDMXCSR.
            + f'    ldmxcsr [{MX_ZM:#x}]\n'
            f'    movss xmm0, [{F_ONE:#x}]\n' + sk_xm
            + f'    cmp qword [{F_XM:#x}], 1\n' + chk('je')
            + f'    lea rax, [rel {xm_lbl}]\n    cmp [{XM_RIP:#x}], rax\n' + chk('je')
            + f'    stmxcsr [{MX_TMP:#x}]\n    cmp dword [{MX_TMP:#x}], 0x1d84\n' + chk('je')
            + f'    vldmxcsr [{MX_DEF:#x}]\n'
            f'    movss xmm0, [{F_ONE:#x}]\n    divss xmm0, [{F_ZERO:#x}]\n'
            f'    cmp qword [{F_XM:#x}], 1\n' + chk('je')
            + f'    stmxcsr [{MX_TMP:#x}]\n    cmp dword [{MX_TMP:#x}], 0x1f84\n' + chk('je')
            + f'    ldmxcsr [{MX_DEF:#x}]\n'
            # 3. Reserved-bit #GP(0) at exact RIP for both LDMXCSR and VLDMXCSR.
            + sk_gp1
            + f'    cmp qword [{F_GP:#x}], 1\n' + chk('je')
            + f'    cmp qword [{GP_ERR:#x}], 0\n' + chk('je')
            + f'    lea rax, [rel {gp1_lbl}]\n    cmp [{GP_RIP:#x}], rax\n' + chk('je')
            + f'    stmxcsr [{MX_TMP:#x}]\n    cmp dword [{MX_TMP:#x}], 0x1f80\n' + chk('je')
            + sk_gp2
            + f'    cmp qword [{F_GP:#x}], 2\n' + chk('je')
            + f'    cmp qword [{GP_ERR:#x}], 0\n' + chk('je')
            + f'    lea rax, [rel {gp2_lbl}]\n    cmp [{GP_RIP:#x}], rax\n' + chk('je')
            + f'    stmxcsr [{MX_TMP:#x}]\n    cmp dword [{MX_TMP:#x}], 0x1f80\n' + chk('je')
        )
        tail = f'    mov r8, [{ITER_CNT:#x}]\n    mov r9, [{FAIL_CNT:#x}]\n    mov r15, [{FAIL_MSK:#x}]\n'
        sets = {}
        if variant == 'no-afp':
            sets['debug.translation.hide_features'] = ['afp']
        elif variant == 'accurate':
            sets['debug.translation.hide_features'] = ['afp']
            sets['engine.fp'] = 'accurate'
        counters = [
            ('stats', 'steps', '<=', 0, 'default-block'),
            ('k1', 'uncached.steps', '<=', 0, 'default-block'),
        ]

    def judge(g):
        x = g[0]
        if x['r8'] != M or x['r9'] != 0:
            return [f"cpu0 ({variant}): iters {x['r8']} (want {M}), fails {x['r9']}, fail_mask {x['r15']:#x}"]
        return []

    return [dict(tag=variant, bodies=[body], tails=[tail], funcs=funcs, memory=mem,
                 sets=sets, shape=True, gates=gates, judge=judge, counters=counters,
                 metrics=[('stats', 'steps'), ('k1', 'uncached.steps')])]


def spin_link(n, variant, mutate):
    M = 200000
    F = LP + 0x800
    funcs = [(LP, bytes(0x800) + (b'\x49\x83\xc0\x02\xc3' if mutate else b'\x49\xff\xc0\xc3'))]   # inc r8 (add r8, 2); ret
    ls, lw, lc = lab('s'), lab('s'), lab('s')
    # The spinners: ready, then one block that loops on itself until vCPU 0's flag (IF = 0, no timer: no resident trip).
    spin = lambda v: f'    mov qword [{READY + 8 * v:#x}], 1\n{ls}:\n    inc rax\n    cmp qword [{SIG:#x}], 0\n    je {ls}\n'
    # vCPU 0: the spinners are in their loops (a delay of its own after their READY: their blocks are linked by then),
    # then the fresh code.
    body0 = (wait_readers(n) + f'    mov ecx, 3000000\n{lw}:\n    dec ecx\n    jnz {lw}\n'
             f'    xor r8d, r8d\n    mov ecx, {M}\n    jmp {lc}\n    align 64\n{lc}:\n    mov rdx, {F:#x}\n    call rdx\n    dec ecx\n    jnz {lc}\n'
             f'    mov qword [{SIG:#x}], 1\n')

    def judge(g):
        return [f"cpu0: F ran {g[0]['r8']} times, want {M}"] if g[0]['r8'] != M else []
    counters = [('unified', 'link_trips', '<=', M // 10)] + ([('unified', 'synced_kicks', '>=', 1)] if n > 1 else [])
    return [dict(tag=variant, bodies=[body0] + [spin(v) for v in range(1, n)], funcs=funcs, memory=[], sets={'debug.translation.pic': 'off'},
                 shape=False, judge=judge, counters=counters, metrics=[('unified', 'link_trips'), ('unified', 'links_deferred_synced'),
                                                                        ('unified', 'synced_kicks')])]


def l1_direct(n, variant, mutate):
    K = 300
    T, W = HI + 0x2100, HI + 0x3100
    FA, FB, FW = (lambda v: XT(3 * v)), (lambda v: XT(3 * v + 1)), (lambda v: XT(3 * v + 2))
    VA, VB = (lambda v: 0x5000 + 2 * v), (lambda v: 0x5001 + 2 * v)
    funcs = []
    for v in range(n):
        for frame, value in ((FA(v), VA(v)), (FB(v), VB(v)), (FW(v), 0)):
            t = bytearray(b'\x90' * 0x200)
            t[0x100:0x106] = b'\xb8' + value.to_bytes(4, 'little') + b'\xc3'
            funcs.append((frame, bytes(t)))
    mem, cr3 = tables(n, lambda v: {2: FA(v), 3: FW(v)})
    bodies = []
    for v in range(n):
        entry = HIGH_TABLES + 0x4000 * v + 0x3000 + 16
        l = lab('d')
        called = lambda f, want, k: (f'    mov rdx, {f:#x}\n    call rdx\n    inc r8\n    cmp eax, {want}\n    je {l}_ok{k}\n    inc r9\n'
                                     + FIRST.format(l=f'{l}_ok{k}', tag='r12d') + f'{l}_ok{k}:\n')
        # Round r12 = 1..K, all at CPL 3 but the service: T's page to frame B (odd) or A (even), by a store into its own
        # page table (user-writable here); the old translation dropped at CPL 0 (INT 0x81: INVLPG when bit 1 of the
        # round is set, a CR3 load otherwise); W's immediate stored through its own page (a kill of its frame). Then T
        # and W twice each through computed calls: the new frame's value, and the round.
        text = (f'    xor r8d, r8d\n    xor r9d, r9d\n    mov r12d, 1\n{l}:\n'
                f'    mov rax, {FA(v) | LEAF4K:#x}\n    mov ebx, {VA(v):#x}\n    test r12d, 1\n    jz {l}_a\n'
                f'    mov rax, {FB(v) | LEAF4K:#x}\n    mov ebx, {VB(v):#x}\n{l}_a:\n    mov [{entry:#x}], rax\n'
                + ('' if mutate else f'    int {VEC_SVC:#x}\n') + f'    mov rdx, {W + 1:#x}\n    mov [rdx], r12d\n'
                + called(T, 'ebx', 1) + called(T, 'ebx', 2) + called(W, 'r12d', 3) + called(W, 'r12d', 4)
                + f'    inc r12d\n    cmp r12d, {K + 1}\n    jne {l}\n')
        umem, body = user_body(v, text)
        mem += umem
        # (`rate`: the vCPU's own rule decides. Its warm-up's 8 CR3 loads, then 2^32 turns of an empty loop with none
        # (a second or more on any host: the rule asks for 0.4 s), so the first fill after it begins a low-CR3 period;
        # the rounds' own CR3 loads, one every other round, end it again.)
        lb = lab('d')
        warm = ('    mov rax, cr3\n    mov cr3, rax\n' * 8 + f'    mov rcx, {1 << 32:#x}\n{lb}:\n    dec rcx\n    jnz {lb}\n') if variant == 'rate' else ''
        bodies.append(warm + body)
    ls = lab('d')
    svc = (f'    test r12d, 2\n    jz {ls}\n    mov rax, {T:#x}\n    invlpg [rax]\n    iretq\n{ls}:\n'
           '    mov rax, cr3\n    mov cr3, rax\n')

    def judge(g):
        return [f"cpu{v}: {g[v]['r9']} of {g[v]['r8']} calls ran a translation its vCPU had dropped or a killed block "
                f"(want 0 of {4 * K}; first in round {g[v]['r14']}: {g[v]['r15']:#x})"
                for v in range(n) if g[v]['r9'] or g[v]['r8'] != 4 * K]
    counters = {'base': [('unified', 'l1_direct_fills', '>=', K), ('unified', 'l1_emptied.invlpg', '>=', K // 4),
                         ('unified', 'l1_emptied.cr3', '>=', K // 4), ('unified', 'l1_emptied.kill', '>=', K // 2)],
                'off': [('unified', 'l1_direct_fills', '<=', 0)],
                'rate': [('unified', 'low_cr3_entries', '>=', n), ('unified', 'l1_direct_fills', '>=', n)]}[variant]
    sets = {'debug.translation.pic': 'off'} | {'base': {'debug.pcid.low_cr3': 'always'}, 'off': {'debug.pcid.low_cr3': 'off'}, 'rate': {}}[variant]
    return [dict(tag=variant, bodies=bodies, funcs=funcs, memory=mem, cr3=cr3, sets=sets, shape=False, svc=svc, judge=judge,
                 counters=counters, metrics=[('unified', 'l1_direct_fills'), ('unified', 'low_cr3_entries'), ('unified', 'guard_misses')])]


def flush_stubs(n, variant, mutate):
    K = 240
    T, H_PF = HI + 0x2100, H_SVC + 0x80
    FA, FB = (lambda v: XT(2 * v)), (lambda v: XT(2 * v + 1))
    VA, VB, VF = 0x5a00, 0x5b00, 0xfa17          # T's value in frame A, in frame B, and its fault's
    HC_PAGE, HV_IN = SHARED + 0x1000, lambda v: AREA(v) + 0xA000
    funcs = [(f(v), b'\x90' * 0x100 + b'\xb8' + value.to_bytes(4, 'little') + b'\xc3')
             for v in range(n) for f, value in ((FA, VA), (FB, VB))]
    places = {16: FA, 32: FA, 48: FB, 64: FB} if variant == 'pic' else {}
    mem, cr3 = tables(n, lambda v: {2: FA(v), **{k: f(v) for k, f in places.items()}})
    mem.append((HC_PAGE, bytes(0x1000)))
    wrmsr = lambda msr, value: f'    mov ecx, {msr:#x}\n    mov eax, {value & 0xffff_ffff:#x}\n    mov edx, {value >> 32:#x}\n    wrmsr\n'
    bodies = []
    for v in range(n):
        # The hypercall's input: any address space, HV_FLUSH_ALL_VIRTUAL_ADDRESS_SPACES, this vCPU.
        mem.append((HV_IN(v), b''.join(x.to_bytes(8, 'little') for x in (0, 2, 1 << v))))
        entry = HIGH_TABLES + 0x4000 * v + 0x3000 + 16
        l = lab('s')
        called = lambda k: (f'    mov rdx, {T:#x}\n    call rdx\n    inc r8\n    cmp eax, ebx\n    je {l}_ok{k}\n    inc r9\n'
                            + FIRST.format(l=f'{l}_ok{k}', tag='r12d') + f'{l}_ok{k}:\n')
        # Round r12 = 1..K: the page by r12 mod 3 (r13), the flush by r12 mod 4 (the service).
        text = (''.join(f'    mov rdx, {HI + k * 0x1000 + 0x100:#x}\n    call rdx\n' for k in places)
                + f'    xor r8d, r8d\n    xor r9d, r9d\n    xor r13d, r13d\n    mov r12d, 1\n{l}:\n'
                f'    inc r13d\n    cmp r13d, 3\n    jb {l}_m\n    xor r13d, r13d\n{l}_m:\n'
                f'    mov rax, {FA(v) | LEAF4K:#x}\n    mov ebx, {VA:#x}\n    cmp r13d, 1\n    jb {l}_s\n'
                f'    mov rax, {FB(v) | LEAF4K:#x}\n    mov ebx, {VB:#x}\n    je {l}_s\n'
                f'    xor eax, eax\n    mov ebx, {VF:#x}\n{l}_s:\n    mov [{entry:#x}], rax\n'
                + ('' if mutate else f'    mov edi, {HV_IN(v):#x}\n    int {VEC_SVC:#x}\n') + called(1) + called(2)
                + f'    inc r12d\n    cmp r12d, {K + 1}\n    jne {l}\n')
        umem, body = user_body(v, text)
        mem += umem
        # vCPU 0 sets up the hypercall page all share.
        hv = wrmsr(0x40000000, 1 << 56) + wrmsr(0x40000001, HC_PAGE | 1) + f'    mov qword [{READY:#x}], 1\n'
        bodies.append((hv if v == 0 else wait_eq(READY, 1)) + body)
    ls = lab('s')
    svc = (f'    mov eax, r12d\n    and eax, 3\n    jz {ls}_hv\n    cmp eax, 2\n    jb {ls}_pge\n    je {ls}_inv\n'
           '    mov ecx, 0x2ff\n    rdmsr\n    wrmsr\n    iretq\n'
           f'{ls}_hv:\n    mov ecx, 2\n    mov rdx, rdi\n    mov eax, {HC_PAGE:#x}\n    call rax\n    iretq\n'
           f'{ls}_pge:\n' + '    mov rax, cr4\n    xor rax, 0x80\n    mov cr4, rax\n' * 2 + '    iretq\n'
           f'{ls}_inv:\n    push 0\n    push 0\n    mov eax, 2\n    invpcid rax, [rsp]\n    add rsp, 16\n    iretq\n'
           # The #PF of the call into the absent page: the call returns VF to its caller.
           f'    times {H_PF:#x} - ($ - $$) int3\n    add rsp, 8\n    push rbx\n    mov rbx, [rsp + 32]\n    mov rax, [rbx]\n'
           f'    mov [rsp + 8], rax\n    add qword [rsp + 32], 8\n    pop rbx\n    mov eax, {VF:#x}\n')

    def judge(g):
        return [f"cpu{v}: {g[v]['r9']} of {g[v]['r8']} calls after a full flush ran what the page mapped before it "
                f"(want 0 of {2 * K}; first in round {g[v]['r14']}: {g[v]['r15']:#x})"
                for v in range(n) if g[v]['r9'] or g[v]['r8'] != 2 * K]
    misses = 'guard_misses_pic' if variant == 'pic' else 'guard_misses'
    # (`low_cr3` off: a low-CR3 period would enter the bodies.)
    run = dict(tag=variant, bodies=bodies, funcs=funcs, memory=mem, cr3=cr3, shape=False, svc=svc, gates={14: H_PF}, judge=judge,
               sets={'debug.pcid.low_cr3': 'off', 'debug.translation.pic': 'user' if variant == 'pic' else 'off'},
               counters=[('unified', misses, '>=', K * n)], metrics=[('unified', 'guard_misses'), ('unified', 'guard_misses_pic')])
    return [run, dict(run, tag=f'{variant}-link-check', link_check_runtime=True)]


def sys_drop(n, variant, mutate):
    K = 300
    T = HI + 0x2100
    FA, FB = (lambda v: XT(2 * v)), (lambda v: XT(2 * v + 1))
    VA, VB = 0x5a00, 0x5b00
    H82, H83 = H_SVC + 0x40, H_SVC + 0x60          # the two INTs' handlers, in the service's text
    funcs = []
    for v in range(n):
        for frame, vector in ((FA(v), 0x82), (FB(v), 0x83)):
            t = bytearray(b'\x90' * 0x200)
            t[0x100:0x105] = b'\xeb\x00\xcd' + bytes([vector]) + b'\xc3'     # jmp $+2; int N; ret
            funcs.append((frame, bytes(t)))
    mem, cr3 = tables(n, lambda v: {2: FA(v)})
    bodies = []
    for v in range(n):
        entry = HIGH_TABLES + 0x4000 * v + 0x3000 + 16
        l = lab('y')
        called = lambda f, k: (f'    mov rdx, {f:#x}\n    mov eax, 0x1111\n    call rdx\n    inc r8\n    cmp eax, ebx\n    je {l}_ok{k}\n    inc r9\n'
                               + FIRST.format(l=f'{l}_ok{k}', tag='r12d') + f'{l}_ok{k}:\n')
        # Round r12 = 1..K at CPL 3: the page to frame B (odd) or A (even) by a store into its own page table, the old
        # translation dropped at CPL 0 (INT 0x81: INVLPG when bit 1 of the round is set, a CR3 load otherwise). Then the
        # INT as a literal exit's target (T: the JMP's block exits to it) and as a computed one's (T + 2), twice each:
        # the second of each pair finds the decode the first one left.
        text = (f'    xor r8d, r8d\n    xor r9d, r9d\n    mov r12d, 1\n{l}:\n'
                f'    mov rax, {FA(v) | LEAF4K:#x}\n    mov ebx, {VA:#x}\n    test r12d, 1\n    jz {l}_a\n'
                f'    mov rax, {FB(v) | LEAF4K:#x}\n    mov ebx, {VB:#x}\n{l}_a:\n    mov [{entry:#x}], rax\n'
                + ('' if mutate else f'    int {VEC_SVC:#x}\n')
                + called(T, 1) + called(T + 2, 2) + called(T, 3) + called(T + 2, 4)
                + f'    inc r12d\n    cmp r12d, {K + 1}\n    jne {l}\n')
        umem, body = user_body(v, text)
        mem += umem
        bodies.append(body)
    ls = lab('y')
    svc = (f'    test r12d, 2\n    jz {ls}\n    mov rax, {T:#x}\n    invlpg [rax]\n    iretq\n{ls}:\n'
           '    mov rax, cr3\n    mov cr3, rax\n    iretq\n'
           f'    times {H82:#x} - ($ - $$) int3\n    mov eax, {VA:#x}\n    iretq\n'
           f'    times {H83:#x} - ($ - $$) int3\n    mov eax, {VB:#x}\n')

    def judge(g):
        return [f"cpu{v}: {g[v]['r9']} of {g[v]['r8']} calls ran an INT whose translation its vCPU had dropped "
                f"(want 0 of {4 * K}; first in round {g[v]['r14']}: {g[v]['r15']:#x})"
                for v in range(n) if g[v]['r9'] or g[v]['r8'] != 4 * K]
    # (Strict: the cache is in use. A round makes 10 trips to a system decode (4 INTs and the service's, their 5
    # IRETQs); with no entry kept every one would miss.)
    counters = [('unified', 'sys_current_misses', '<=', 8 * K * n)]
    return [dict(tag=variant, bodies=bodies, funcs=funcs, memory=mem, cr3=cr3, sets={'debug.translation.pic': 'off'}, shape=False, svc=svc,
                 gates={0x82: H82, 0x83: H83}, judge=judge, counters=counters, metrics=[('unified', 'sys_current_misses')])]


def cr3_list(n, variant, mutate):
    K = 300
    T = KHI + 0x2100
    FA, FB = (lambda v: XT(2 * v)), (lambda v: XT(2 * v + 1))
    VA, VB = (lambda v: 0x6000 + 2 * v), (lambda v: 0x6001 + 2 * v)
    funcs = []
    for v in range(n):
        for frame, value in ((FA(v), VA(v)), (FB(v), VB(v))):
            t = bytearray(b'\x90' * 0x200)
            t[0x100:0x106] = b'\xb8' + value.to_bytes(4, 'little') + b'\xc3'
            funcs.append((frame, bytes(t)))
    # Every vCPU its own tables, as `gtlb`'s: PML4[511] -> PDPT[0] -> PD[0] -> a table whose page 2 is T's.
    pdpt_low = TABLES + 0x1000
    mem, cr3, bodies = tables(n)[0][:3], [], []
    for v in range(n):
        b = HIGH_TABLES + 0x4000 * v
        mem += [(b, qwords({0: pdpt_low | NONLEAF, 511: (b + 0x1000) | NONLEAF})), (b + 0x1000, qwords({0: (b + 0x2000) | NONLEAF})),
                (b + 0x2000, qwords({0: (b + 0x3000) | NONLEAF})), (b + 0x3000, qwords({2: FA(v) | LEAF4K}))]
        cr3.append(b)
        entry = b + 0x3000 + 16
        l = lab('g')
        k = [0]

        def called(want, times=2):
            text = ''
            for _ in range(times):
                k[0] += 1
                text += (f'    mov rdx, {T:#x}\n    call rdx\n    inc r8\n    cmp eax, {want:#x}\n    je {l}_ok{k[0]}\n    inc r9\n'
                         + FIRST.format(l=f'{l}_ok{k[0]}', tag=f'r12d') + f'{l}_ok{k[0]}:\n')
            return text
        leaf = lambda pte: f'    mov rax, {pte:#x}\n    mov [{entry:#x}], rax\n'
        invlpg = f'    mov rax, {T:#x}\n    invlpg [rax]\n'
        load = '    mov rax, cr3\n    mov cr3, rax\n'
        text = ('    mov rax, cr4\n    or rax, 0x80\n    mov cr4, rax\n'
                f'    xor r8d, r8d\n    xor r9d, r9d\n    mov r12d, 1\n{l}:\n'
                + leaf(FA(v) | LEAF4K) + invlpg + called(VA(v))                    # (a)
                + leaf(FA(v) | LEAF4K | GLOBAL) + invlpg + called(VA(v))           # (b)
                + load + called(VA(v))                                             # (c)
                + leaf(FB(v) | LEAF4K) + invlpg + called(VB(v))                    # (d)
                + leaf(FA(v) | LEAF4K) + ('' if mutate else load) + called(VA(v))  # (e)
                + f'    inc r12d\n    cmp r12d, {K + 1}\n    jne {l}\n')
        bodies.append(text)

    def judge(g):
        return [f"cpu{v}: {g[v]['r9']} of {g[v]['r8']} calls ran T of a frame its page no longer maps "
                f"(want 0 of {10 * K}; first in round {g[v]['r14']}: {g[v]['r15']:#x})"
                for v in range(n) if g[v]['r9'] or g[v]['r8'] != 10 * K]
    # (Strict: T's entry is an L1 body entry that each event empties: (e)'s CR3 load one a round, the INVLPGs three,
    # but the first round's first, which finds none. Guards are off so upper-half non-global T takes the body-entry
    # L1_LISTED/L1_GLOBAL path under test.)
    counters = [('unified', 'l1_emptied.cr3', '>=', K * n), ('unified', 'l1_emptied.invlpg', '>=', (3 * K - 1) * n)]
    return [dict(tag=variant, bodies=bodies, funcs=funcs, memory=mem, cr3=cr3,
                 sets={'debug.translation.pic': 'off', 'debug.translation.guards': False}, shape=False,
                 judge=judge, counters=counters, metrics=[('unified', 'l1_emptied.cr3'), ('unified', 'l1_emptied.invlpg')])]


AF, AF2 = 0x17D000, 0x17E000                   # alias-chain: the function's frame, and the mutation's


def alias_chain(n, variant, mutate):
    N, R, VALUE = 200, 30, 0x5a5a
    funcs = []
    for frame, value in ((AF, VALUE), (AF2, VALUE + 1)):
        t = bytearray(b'\x90' * 0x200)
        t[0x100:0x106] = b'\xb8' + value.to_bytes(4, 'little') + b'\xc3'
        funcs.append((frame, bytes(t)))
    # (The mutation: one of the N pages maps another frame, whose function returns another value.)
    mem, cr3 = tables(n, lambda v: {k: AF2 if mutate and k == N // 2 else AF for k in range(1, N + 1)})
    l = lab('a')
    body = (f'    xor r8d, r8d\n    xor r9d, r9d\n    mov r12d, {R}\n{l}:\n    mov rax, cr3\n    mov cr3, rax\n'
            f'    mov rbx, {HI + 0x1100:#x}\n    mov r13d, {N}\n{l}_n:\n    call rbx\n    inc r8\n    cmp eax, {VALUE:#x}\n'
            f'    je {l}_ok\n    inc r9\n{l}_ok:\n    add rbx, 0x1000\n    dec r13d\n    jnz {l}_n\n    dec r12d\n    jnz {l}\n')

    def judge(g):
        return [f"cpu{v}: {g[v]['r9']} of {g[v]['r8']} calls returned another value (want 0 of {R * N})"
                for v in range(n) if g[v]['r9'] or g[v]['r8'] != R * N]
    # Every round's CR3 load empties the vCPU's L1, so each call is a lookup in the shared L2: about n * R * N of
    # them (twice that at one instruction a block), each reading its own record. With every alias in one probe chain
    # a lookup reads N / 2 of them. And the aliases are copies of a template (the vCPU's hint), not compiled again.
    counters = [('unified', 'l2_finds.lookup', '>=', n * R * N // 2), ('unified', 'l2_read.lookup', '<=', 4 * n * R * N),
                ('unified', 'l2_read.publish', '<=', 8 * n * N), ('k1', 'reuse.copies', '>=', N // 2)]
    return [dict(tag=variant, bodies=[body] * n, funcs=funcs, memory=mem, cr3=cr3, sets={'debug.translation.pic': 'off'}, shape=False,
                 judge=judge, counters=counters,
                 metrics=[('unified', 'l2_finds.lookup'), ('unified', 'l2_read.lookup'), ('unified', 'l2_finds.publish'),
                          ('unified', 'l2_read.publish'), ('unified', 'l2_finds.template'), ('unified', 'l2_read.template'),
                          ('k1', 'reuse.copies'), ('unified', 'adoptions')])]


def link_fast(n, variant, mutate):
    M, K2, K3 = 100, 30, 16
    pic = variant == 'pic'
    LA = lambda v: 0x188000 + 0x2000 * v
    LB = lambda v: LA(v) + 0x1000
    t_local = lambda v: (HI + 0x20000 + 0x1000 * v + 0x100) if pic else (LA(v) + 0x100)
    s_caller = lambda v: (HI + 0x20000 + 0x1000 * v + 0x400) if pic else (LA(v) + 0x400)
    t_cold = lambda v: LA(v) + 0x800
    s_cold = lambda v: LA(v) + 0xa00
    s_cold2 = lambda v: LA(v) + 0xc00
    t_guard_va = lambda v: (HI + 0x1000 * v + 0x100) if pic else (LB(v) + 0x100)
    t_guard_alias = lambda v: (HI + 0x10000 + 0x1000 * v + 0x100) if pic else (LB(v) + 0x100)
    t_guard_smc = lambda v: LB(v) + 0x100
    t_cold2 = lambda v: LB(v) + 0x800
    c0_addr = lambda v: P.l1_alias(t_cold2(v), (0x1a0000 + 0x8000 * v) | (LB(v) & 0x7000))
    c1_addr = lambda v: P.l1_alias(t_cold2(v), (0x1c0000 + 0x8000 * v) | (LB(v) & 0x7000))
    funcs = []
    mem, cr3 = tables(n, lambda v: {v: LB(v), 16 + v: LB(v), 32 + v: LA(v)}) if pic else ([], None)
    bodies = []
    for v in range(n):
        la = bytearray(b'\x90' * 0x1000)
        tl = P.asm('inc r8\nret')
        sc = P.asm(f'org {s_caller(v):#x}\ncall {t_local(v):#x}\ncall {t_guard_va(v):#x}\nret')
        tc = P.asm('inc r10\nret')
        sc1 = P.asm(f'org {s_cold(v):#x}\ncmp rbx, 1\nje {t_cold(v):#x}\nret')
        sc2 = P.asm(f'org {s_cold2(v):#x}\ncmp rbx, 1\nje {t_cold2(v):#x}\nret')
        la[0x100:0x100 + len(tl)] = tl
        la[0x400:0x400 + len(sc)] = sc
        la[0x800:0x800 + len(tc)] = tc
        la[0xa00:0xa00 + len(sc1)] = sc1
        la[0xc00:0xc00 + len(sc2)] = sc2
        lb = bytearray(b'\x90' * 0x1000)
        tg = P.asm('inc r9\nnop\nret')
        tc2 = P.asm('inc r10\nret')
        lb[0x100:0x100 + len(tg)] = tg
        lb[0x800:0x800 + len(tc2)] = tc2
        funcs += [(LA(v), bytes(la)), (LB(v), bytes(lb)), (c0_addr(v), b'\xc3'), (c1_addr(v), b'\xc3')]
        cnt = CNT(v)
        l = lab('lf')
        loop = lambda count, target, tag: f'    mov ecx, {count}\n{tag}:\n    mov rdx, {target:#x}\n    call rdx\n    dec ecx\n    jnz {tag}\n'
        smc = b'\x49\x83\xc1\x03\xc3'  # add r9, 3; ret (exact 5 bytes over inc r9; nop; ret)
        smc_val = int.from_bytes(smc, 'little')
        text = (f'    xor r8d, r8d\n    xor r9d, r9d\n    xor r10d, r10d\n'
                f'    mov rax, {t_local(v):#x}\n    call rax\n'
                f'    mov rax, {t_guard_alias(v):#x}\n    call rax\n'
                + loop(M, s_caller(v), f'{l}_pre')
                + f'    xor ebx, ebx\n    mov rax, {s_cold(v):#x}\n    call rax\n    mov rax, {s_cold2(v):#x}\n    call rax\n'
                + f'    mov rax, {t_cold(v):#x}\n    call rax\n    mov rax, {t_cold2(v):#x}\n    call rax\n'
                + f'    mov rax, {c0_addr(v):#x}\n    call rax\n    mov rax, {c1_addr(v):#x}\n    call rax\n'
                + f'    mov ebx, 1\n    mov r12d, 5\n{l}_c:\n    call {s_cold(v):#x}\n    call {s_cold2(v):#x}\n    dec r12d\n    jnz {l}_c\n'
                + f'    mov dword [{t_guard_smc(v):#x}], {smc_val & 0xffff_ffff:#x}\n    mov byte [{t_guard_smc(v) + 4:#x}], {smc_val >> 32:#x}\n'
                + loop(K2, s_caller(v), f'{l}_smc')
                + f'    mov rax, {t_local(v):#x}\n    mov ecx, {0 if mutate else 1}\n    int {VEC_SVC:#x}\n'
                + loop(K3, s_caller(v), f'{l}_db')
                + f'    xor eax, eax\n    xor ecx, ecx\n    int {VEC_SVC:#x}\n'
                + loop(K3, s_caller(v), f'{l}_after')
                + f'    mov r14, [{cnt + 8:#x}]\n    mov r15, [{cnt + 0x800:#x}]\n')
        umem, body = user_body(v, text)
        mem += umem
        bodies.append(body)

    def judge(g):
        p = []
        want_r8 = 1 + M + K2 + 2 * K3
        want_r9 = 1 + M + 3 * (K2 + 2 * K3)
        want_r10 = 12
        for v in range(n):
            x = g[v]
            if (x['r8'], x['r9'], x['r10']) != (want_r8, want_r9, want_r10):
                p.append(f"cpu{v}: counts {(x['r8'], x['r9'], x['r10'])}, want {(want_r8, want_r9, want_r10)}")
            if (x['r14'], x['r15']) != (K3, t_local(v)):
                p.append(f"cpu{v}: #DB count {x['r14']} at {x['r15']:#x}, want {K3} at {t_local(v):#x}")
        return p

    counters = [('unified', 'links_local', '>=', n, 'default-block'),
                ('unified', 'links_guarded', '>=', n, 'default-block')]
    if pic:
        counters.append(('unified', 'links_guarded_pic', '>=', 1, 'default-block'))
    sets = {'debug.translation.pic': 'user' if pic else 'off', 'debug.translation.check_links': True}
    run = dict(tag=variant, bodies=bodies, funcs=funcs, memory=mem, sets=sets, shape=False, check_links=True,
               svc='    mov dr0, rax\n    mov dr7, rcx\n', judge=judge, counters=counters,
               metrics=[('unified', 'link_trips'), ('unified', 'links_local'), ('unified', 'links_guarded'),
                        ('unified', 'links_guarded_pic')])
    if cr3 is not None:
        run['cr3'] = cr3
    return [run]


def link_moved(n, variant, mutate):
    """CPL-3 RDTSC (inline when CR4.TSD=0, #GP(0) when CR4.TSD=1), NOP_RUN+RDTSCP/CPUID/XGETBV, and rep_exit(RCX=0):
    warm iterations must neither trigger linker trips (`link_trips`) nor leave `link_none.moved`."""
    M = 200
    H_GP = H_SVC + 0x40
    funcs, mem, bodies = [], [], []
    # Keep a dedicated CPL-3 page per vCPU with the loop body; VALS(v)/RES(v) hold scratch string/cpuid data.
    for v in range(n):
        cnt = CNT(v)
        src = RES(v) + 0x10
        dst = VALS(v) + 0x10
        scas_buf = RES(v)
        cpuid_ebx_save = VALS(v) + 0x80
        xcr0_save = VALS(v) + 0x88
        mem += [
            (VALS(v), bytes(0x200)),
            (scas_buf, b'abc\x00' + bytes(12) + (0x11223344).to_bytes(4, 'little') + (0x55667788).to_bytes(4, 'little')
             + (0x99aabbcc).to_bytes(4, 'little')),
        ]
        l = lab('lm')
        setup_user_regs = (
            # Record reference CPUID(0).EBX and XGETBV(0) at CPL 3 before the loop.
            f'    xor eax, eax\n    cpuid\n    mov [{cpuid_ebx_save:#x}], ebx\n'
            f'    xor ecx, ecx\n    xgetbv\n    shl rdx, 32\n    or rax, rdx\n    mov [{xcr0_save:#x}], rax\n'
            f'    xor r8d, r8d\n    xor r9d, r9d\n    xor r15d, r15d\n'
            f'    mov r12d, {M}\n'
        )
        loop_body = (
            f'{l}_loop:\n'
            # 1) Inline CPL-3 RDTSC (CR4.TSD=0): monotonic 64-bit TSC.
            f'    rdtsc\n    shl rdx, 32\n    or rax, rdx\n    cmp rax, r15\n    jae {l}_tsc_ok\n    inc r9\n{l}_tsc_ok:\n    mov r15, rax\n'
            # 2) NOP_RUN chaining into RDTSCP: monotonic >= RDTSC, ECX == 0.
            f'    nop\n    nop\n    rdtscp\n    shl rdx, 32\n    or rax, rdx\n    cmp rax, r15\n    jae {l}_tscp_ok\n    inc r9\n{l}_tscp_ok:\n    mov r15, rax\n    test ecx, ecx\n    jz {l}_aux_ok\n    inc r9\n{l}_aux_ok:\n'
            # 3) NOP_RUN chaining into CPUID(0).
            f'    nop\n    nop\n    xor eax, eax\n    cpuid\n    cmp ebx, [{cpuid_ebx_save:#x}]\n    je {l}_cpuid_ok\n    inc r9\n{l}_cpuid_ok:\n'
            # 4) XGETBV(0) matching saved XCR0 (bit 0 set).
            f'    xor ecx, ecx\n    xgetbv\n    shl rdx, 32\n    or rax, rdx\n    cmp rax, [{xcr0_save:#x}]\n    je {l}_xget_ok\n    inc r9\n{l}_xget_ok:\n'
            f'    test eax, 1\n    jnz {l}_xcr0_ok\n    inc r9\n{l}_xcr0_ok:\n'
            # 5) Non-bulk REPNE SCASB finishing at RCX=0 (rep_exit).
            f'    cld\n    mov ecx, 4\n    mov rdi, {scas_buf:#x}\n    xor eax, eax\n    repne scasb\n'
            f'    test rcx, rcx\n    jz {l}_scas_rcx\n    inc r9\n{l}_scas_rcx:\n'
            f'    cmp rdi, {scas_buf + 4:#x}\n    je {l}_scas_rdi\n    inc r9\n{l}_scas_rdi:\n'
            # 6) 32-bit REP MOVSD (non-bulk) finishing at RCX=0, plus zero-count REP MOVSD.
            f'    mov ecx, 3\n    mov rsi, {src:#x}\n    mov rdi, {dst:#x}\n    rep movsd\n'
            f'    test rcx, rcx\n    jz {l}_movs_rcx\n    inc r9\n{l}_movs_rcx:\n'
            f'    cmp dword [{dst + 8:#x}], 0x99aabbcc\n    je {l}_movs_val\n    inc r9\n{l}_movs_val:\n'
            f'    xor ecx, ecx\n    rep movsd\n'
            f'    cmp rdi, {dst + 12:#x}\n    je {l}_movs0_ok\n    inc r9\n{l}_movs0_ok:\n'
            f'    inc r8\n    dec r12d\n    jnz {l}_loop\n'
        )
        tsd_gate = (
            # Toggle CR4.TSD=1 (unless mutate skips it -> wrong #GP count) and verify CPL-3 RDTSC/RDTSCP #GP(0), then clear CR4.TSD=0.
            f'    xor r13d, r13d\n    xor r14d, r14d\n'
            + ('' if mutate else f'    mov eax, 1\n    int {VEC_SVC:#x}\n')
            + f'    mov r11d, 2\n    rdtsc\n    xor r11d, r11d\n'
            + f'    mov r11d, 3\n    rdtscp\n    xor r11d, r11d\n'
            + f'    mov eax, 2\n    int {VEC_SVC:#x}\n'
            + f'    rdtsc\n    shl rdx, 32\n    or rax, rdx\n    cmp rax, r15\n    jae {l}_post_tsc\n    inc r9\n{l}_post_tsc:\n    mov r15, rax\n'
            + f'    rdtscp\n    shl rdx, 32\n    or rax, rdx\n    cmp rax, r15\n    jae {l}_post_tscp\n    inc r9\n{l}_post_tscp:\n'
            # XGETBV(ECX=1) must #GP(0).
            + f'    mov r11d, 3\n    mov ecx, 1\n    xgetbv\n    xor r11d, r11d\n'
            + f'    mov r10, r14\n    mov r11, r13\n'
        )
        umem, ubody = user_body(v, setup_user_regs + loop_body + tsd_gate)
        mem += umem
        # Enable CR4.OSXSAVE (1 << 18) and ensure CR4.TSD (1 << 2) is clear at CPL 0 before entering CPL 3.
        pre = '    mov rax, cr4\n    or rax, 0x40000\n    and rax, -5\n    mov cr4, rax\n'
        bodies.append(pre + ubody)

    svc = (
        f'    cmp eax, 1\n    jne .lm_clr\n    mov rax, cr4\n    or rax, 4\n    mov cr4, rax\n    iretq\n'
        f'.lm_clr:\n    mov rax, cr4\n    and rax, -5\n    mov cr4, rax\n    iretq\n'
        f'    times {H_GP:#x} - ($ - $$) int3\n'
        f'    test r11, r11\n    jz .lm_gp_bad\n    cmp qword [rsp], 0\n    jne .lm_gp_bad\n'
        f'    inc r14\n    add qword [rsp + 8], r11\n    xor r11d, r11d\n    add rsp, 8\n    iretq\n'
        f'.lm_gp_bad:\n    mov r13, [rsp + 8]\n    jmp u4_end\n'
    )

    def judge(g):
        p = []
        for v in range(n):
            x = g[v]
            if x['r8'] != M or x['r9'] != 0:
                p.append(f"cpu{v}: iters {x['r8']} (want {M}), mismatches {x['r9']}")
            if x['r10'] != 3 or x['r11'] != 0:
                p.append(f"cpu{v}: #GP count {x['r10']} (want 3), unexpected #GP RIP {x['r11']:#x}")
        return p

    counters = [
        ('unified', 'link_none.moved', '<=', 30 * n),
        ('unified', 'link_trips', '<=', 100 * n, 'default-block'),
    ]
    return [dict(tag=variant, bodies=bodies, funcs=funcs, memory=mem, sets={'debug.translation.pic': 'off'}, shape=False,
                 svc=svc, gates={13: H_GP}, judge=judge, counters=counters,
                 metrics=[('unified', 'link_trips'), ('unified', 'link_none.moved'), ('unified', 'sys_current_misses')])]


def stop_at_fast(n, variant, mutate):
    """Verify fast dispatch paths (sys_fast, try_frame_sys NOP_RUN, miss_fast, non-PIC guard_miss_fast) honor vCPU0
    s.stop_at even when vCPU1 has already warmed the target RIP into the shared cache."""
    if n < 2:
        return []
    tail0 = {'sys-cpuid': '    cpuid\n', 'nop-cpuid': '    nop\n    nop\n', 'miss-ind': '    nop\n', 'guard-miss': '    nop\n'}[variant]
    x_addr = CODE(0) + H_END + {'sys-cpuid': 2, 'nop-cpuid': 2, 'miss-ind': 1, 'guard-miss': 1}[variant]
    # Payload placed right at x_addr (= stop_at of vCPU0): marks r15d=1 before returning; must NOT run on vCPU0.
    cpuid_prefix = '    xor eax, eax\n    cpuid\n' if variant in ('sys-cpuid', 'nop-cpuid') else ''
    x_bytes = P.asm(f"org {x_addr:#x}\n{cpuid_prefix}    mov r15d, 1\n    ret\n")

    def judge(g):
        if g[0]['r15'] != 0:
            return [f"cpu0 executed past stop_at: r15={g[0]['r15']}"]
        return []

    if variant == 'guard-miss':
        mem, cr3 = tables(n, high=lambda v: {})
        # PA holds a cross-page direct `jmp x_addr` stub: guarded link under CPL 3.
        funcs = [(PA, P.asm(f"org {PA:#x}\n    jmp {x_addr:#x}\n"))]
        umem0, body0 = user_body(0, wait_nonzero(READY) + f'    xor r15d, r15d\n    call {PA:#x}\n')
        umem1, body1 = user_body(1, f'    call {PA:#x}\n    call {PA:#x}\n    xor r15d, r15d\n    mov qword [{READY:#x}], 1\n')
        mem += umem0 + umem1 + [(x_addr, x_bytes)]
        bodies = [body0, body1] + ['' for _ in range(2, n)]
        return [dict(tag=variant, cr3=cr3, bodies=bodies, tails=[tail0] + ['    nop\n'] * (n - 1), funcs=funcs,
                     memory=mem, sets={'debug.translation.pic': 'off'}, shape=False, judge=judge, counters=[])]

    b0_jump = {
        'sys-cpuid': '    xor r15d, r15d\n    xor eax, eax\n    jmp u4_end\n',
        'nop-cpuid': '    xor r15d, r15d\n    xor eax, eax\n    cpuid\n    jmp u4_end\n',
        'miss-ind': f'    xor r15d, r15d\n    mov rax, {x_addr:#x}\n    jmp rax\n',
    }[variant]
    b0 = wait_nonzero(READY) + b0_jump
    b1 = (
        f'    mov rax, {x_addr:#x}\n'
        f'    call rax\n'
        f'    xor r15d, r15d\n'
        f'    mov qword [{READY:#x}], 1\n'
    )
    bodies = [b0, b1] + ['' for _ in range(2, n)]
    return [dict(tag=variant, bodies=bodies, tails=[tail0] + ['    nop\n'] * (n - 1), funcs=[],
                 memory=[(x_addr, x_bytes)], sets={'debug.translation.pic': 'off'}, shape=False,
                 judge=judge, counters=[])]


BUILD = {'flush-stubs': flush_stubs, 'alias-chain': alias_chain, 'cr3-list': cr3_list, 'sys-drop': sys_drop, 'l1-direct': l1_direct, 'spin-link': spin_link, 'gtlb': gtlb, 'xsmc-storm': storm, 'herd': herd, 'link-peer': link_peer, 'link-fast': link_fast, 'link-moved': link_moved, 'stop-at-fast': stop_at_fast, 'spec-mix': spec_mix, 'bp-adopt': bp_adopt,
         'guard-xkill': guard_xkill, 'xas-link': xas_link, 'global-dirty': global_dirty, 'frame-sys': frame_sys, 'ldmxcsr-fast': ldmxcsr_fast}


# ---- Running and judging ------------------------------------------------------------------------------------------
def field(obj, name):
    """A dotted name inside nested objects (`resets.breakpoint`), or a sum of such (`resets.code+resets.l2`); a list
    ([supervisor, user]) counts as its sum. None when any part is absent."""
    if '+' in name:
        parts = [field(obj, x) for x in name.split('+')]
        return None if None in parts else sum(parts)
    for part in name.split('.'):
        obj = obj.get(part) if isinstance(obj, dict) else None
    return sum(obj) if isinstance(obj, list) else obj if isinstance(obj, int) else None


def counter_value(out, cpus, where, name):
    """Summed over vCPUs; None when absent. `unified`: the run's object, or each vCPU's (`stats.k1.unified` on u23)."""
    if where == 'unified':
        if isinstance(out.get('unified'), dict):
            return field(out['unified'], name)
        found = [c['stats'].get('unified') or c['stats'].get('k1', {}).get('unified') for c in cpus]
        found = [f for f in found if isinstance(f, dict)]
        if not found or any(field(f, name) is None for f in found):
            return None
        return sum(field(f, name) for f in found)
    vals = [field(c['stats'] if where == 'stats' else c['stats'].get('k1', {}), name) for c in cpus]
    return None if None in vals else sum(vals)


def counter_checks(out, checks, block):
    """Each check (where, name, op, bound[, 'default-block' | 'block-1']); the last forms only at the default block
    size, or only at block size 1."""
    cpus = out.get('cpus') or [out]
    res = {}
    for where, name, op, bound, *only in checks:
        if only and (block if only[0] == 'default-block' else not block):
            continue
        got = counter_value(out, cpus, where, name)
        if isinstance(bound, tuple):   # (another counter times a factor)
            bw, bn, factor = bound
            other = counter_value(out, cpus, bw, bn)
            key = f'{where}.{name} {op} {factor} * {bw}.{bn}'
            bound = None if other is None else factor * other
        else:
            key = f'{where}.{name} {op} {bound}'
        if got is None or bound is None:
            res[key] = 'skip: counter absent'
        else:
            ok = got >= bound if op == '>=' else got <= bound
            res[key] = 'pass' if ok else f'fail: {got}'
    return res


def run_one(a, case, n, block, r):
    mem, cr3 = (r['memory'], r['cr3']) if 'cr3' in r else tables(n)
    mem = mem + ([] if 'cr3' in r else r.get('memory', []))
    tails = r.get('tails') or ['    nop\n'] * n
    bodies = [program(v, cr3[v], body, r.get('svc'), tails[v]) for v, body in enumerate(r['bodies'])]
    text, ends = description(n, bodies, cr3, mem, r['funcs'], svc='svc' in r, gates=r.get('gates'))
    name = f"{case}-{r['tag']}/n{n}/b{block}"
    work = a.out / 'work' / name.replace('/', '-')
    extra = list(r.get('extra', [])) + ['--compile-deadline-ms', '30000']
    host, runtime = (a.host, a.runtime)
    if r.get('s3b'):
        host, runtime = hooks_build(a)
        extra += ['--s3b-test', r['s3b']]
    elif r.get('link_check_runtime'):
        runtime = link_check_runtime(a)
    rc, out, err = s3.driver(host, runtime, a.fexc, text, work, extra + ([str(block)] if block else []), timeout=a.timeout,
                             sets=launch.sets(r.get('sets', {})), shape=r.get('shape', True), launch=a.launch)
    problems, counters, metrics, oracle = [], {}, {}, []
    if rc != 0 or not out:
        problems.append(f'driver exit {rc}: {err.strip()[-600:]}')
    else:
        cpus = out.get('cpus') or [out]
        for v, c in enumerate(cpus):
            if c['stop'] != 'reached' or smp.num(c['rip']) != ends[v]:
                problems.append(f"cpu{v} stopped {c['stop']} {c['reason']} at {c['rip']} (end {ends[v]:#x})")
            problems += [f'cpu{v} {p}' for p in s3.per_vcpu_checks(c) if 'host requests' not in p]
        if r.get('check_links'):   # (`debug.translation.check_links`: the host's self-check, one line a vCPU)
            ok, failed = err.count('check_links ok'), err.count('check_links FAILED')
            if failed or ok != len(cpus):
                problems.append(f'check_links: {ok} of {len(cpus)} vCPUs ok, {failed} failed')
        if not problems:
            oracle = r['judge']([gprs(c) for c in cpus])
            problems += oracle
        counters = counter_checks(out, r['counters'], block)
        cpus_ = out.get('cpus') or [out]
        metrics = {f'{w}.{m}': counter_value(out, cpus_, w, m) for w, m in r.get('metrics', [])}
        if a.strict_counters:
            problems += [f'counter {k}: {v}' for k, v in counters.items() if v.startswith('fail')]
    print(f"{name}: {'ok' if not problems else problems} counters {counters}" + (f' metrics {metrics}' if metrics else ''), flush=True)
    return {'name': name, 'problems': problems, 'counters': counters, 'metrics': metrics, 'oracle': oracle}


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('--fexc', type=pathlib.Path, required=True)
    ap.add_argument('--out', type=pathlib.Path, required=True)
    ap.add_argument('--launch', type=pathlib.Path, help="the case's launch file (the framework's `{launch}`)")
    ap.add_argument('--case', required=True, choices=sorted(CASES))
    ap.add_argument('--variant', help='one variant (default: all of the case\'s)')
    ap.add_argument('--cpus', type=int, nargs='+', default=[1, 2, 4])
    ap.add_argument('--blocks', type=int, nargs='+', default=[0, 1], help='block size limits (0: the default)')
    ap.add_argument('--strict-counters', action='store_true', help='a failed counter check fails the case')
    ap.add_argument('--mutate', action='store_true', help='the negative control: the oracle must fail')
    ap.add_argument('--expect-fail', action='store_true', help='with --mutate: pass exactly when every run\'s oracle failed and nothing else did')
    ap.add_argument('--timeout', type=int, default=300)
    ap.add_argument('--host', type=pathlib.Path)
    ap.add_argument('--runtime', type=pathlib.Path)
    a = ap.parse_args()
    a.out.mkdir(parents=True, exist_ok=True)
    if not (a.host and a.runtime):
        a.host, a.runtime = program_harness.release_build()
    a.hooks_host = a.hooks_runtime = None
    variants = [a.variant] if a.variant else CASES[a.case]
    report = []
    for variant in variants:
        for n in a.cpus:
            for block in a.blocks:
                for r in BUILD[a.case](n, variant, a.mutate):
                    report.append(run_one(a, a.case, n, block, r))
    failures = [f"{e['name']}: {p}" for e in report for p in e['problems']]
    if a.expect_fail:
        # The negative control: each run passes when the oracle found a problem and nothing else did (its findings are
        # kept as `oracle`; what the framework judges, `problems`, is then empty).
        for e in report:
            other = [p for p in e['problems'] if p not in e['oracle']]
            e['problems'] = ['the oracle found nothing'] if not e['oracle'] and not other else [f'not the oracle: {p}' for p in other]
        failures = [f"{e['name']}: {p}" for e in report for p in e['problems']]
    (a.out / 'u4.json').write_text(json.dumps({'case': a.case, 'mutate': a.mutate, 'report': report}, indent=1) + '\n')
    tkr.from_report(report, failures).write(a.out / 'results.json')
    return int(bool(failures))


if __name__ == '__main__':
    testenv.require_framework(__file__)
    sys.exit(main())
