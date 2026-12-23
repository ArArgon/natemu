"""The precise-fault cases: the built-in probes, the paging programs and every page or table mutation of a program, each with
its expected fault and state from QEMU prefix runs (`expectations`)."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E402,F401
import answers
import gen_slice1 as gen
import gen_i1
import ref
from fault_judge import ATOMIC, REFUSED
from memory_faults import (HIGH, LARGE, M64, P, PAGE, PS, RW, US, Unsupported, XD, assemble_all, bases, describe,
                           divide_error, first_fault, layout, offsets, pages, reference_events)
from raw_root import RAW_ROOT

# Built-in probes: (name, registers, lines, index of the faulting line, mutations).
D, S = gen.DATA, gen.STACK
PRIVATE = 0x0000_8000_4000_0000
SCR, SLOT = 0x400000, 1 << 39        # the access-form programs' store base (a page of its own); one PML4 entry's span
NONCANONICAL = [PRIVATE, PRIVATE + 0x23000 + 2920, 0x0000_8000_0000_0000, 0x8000_0000_0000_0000, 0xffff_7fff_ffff_f000,
                0x1234_5678_9abc_def0]
PRELUDE = ['add rcx, rdx', 'mov qword ptr [rdi], rcx', 'sub rdx, 3']                       # flags and a store that stand
AFTER = ['mov qword ptr [rdi + 8], rax', 'inc rdx']                                        # must not run
DATA_FORMS = [('load', 'rbx', 'mov rax, qword ptr [rbx + 8]'), ('store', 'rbx', 'mov dword ptr [rbx], ecx'),
              ('rmw', 'rbx', 'add qword ptr [rbx], 1'), ('read-index', 'rsi', 'cmp word ptr [rsi + r8*2], 5'),
              ('push-mem', 'rbx', 'push qword ptr [rbx]'), ('rbp-load', 'rbp', 'mov rax, qword ptr [rbp + 16]'),
              ('rsp-store', 'rsp', 'mov qword ptr [rsp + 8], rax'), ('push', 'rsp', 'push rax'), ('pop', 'rsp', 'pop rcx'),
              ('rmw-byte', 'rbp', 'not byte ptr [rbp]'), ('ret', 'rsp', 'ret'),
              ('xchg', 'rbx', 'xchg qword ptr [rbx], rax'), ('xchg-byte', 'rbp', 'xchg cl, byte ptr [rbp + 3]'),
              # I1 memory forms: RMW (shld/shrd, cmpxchg and xadd without LOCK), loads (popcnt/tzcnt, BMI), a store (movnti),
              # stack forms (pushf, enter, leave) and a prefetch hint (never faults)
              ('shld', 'rbx', 'shld qword ptr [rbx], rcx, 5'), ('shld-zero', 'rbx', 'shld qword ptr [rbx], rcx, 64'), ('shrd', 'rsi', 'shrd dword ptr [rsi + r8*2], ecx, 31'),
              ('cmpxchg', 'rbx', 'cmpxchg dword ptr [rbx], ecx'), ('xadd', 'rbp', 'xadd qword ptr [rbp + 8], rcx'),
              ('popcnt', 'rsi', 'popcnt rax, qword ptr [rsi + r8*2]'), ('tzcnt', 'rbx', 'tzcnt eax, dword ptr [rbx + 4]'),
              ('andn', 'rbx', 'andn rax, rcx, qword ptr [rbx]'), ('shrx', 'rbp', 'shrx eax, dword ptr [rbp + 4], ecx'),
              ('movnti', 'rbx', 'movnti qword ptr [rbx], rcx'), ('pushf', 'rsp', 'pushfq'), ('enter', 'rsp', 'enter 16, 0'),
              ('leave', 'rbp', 'leave'), ('prefetch', 'rbx', 'prefetcht0 byte ptr [rbx]'),
              # I3 LOCK forms: one atomic each (write intent, nothing written at an abort; a failing CMPXCHG compare still
              # faults as a write, SDM: the destination always receives a write cycle), LOCK NEG a load then a compare-and-swap,
              # LOCK BTS FEX's byte. CMPXCHG8B/16B are probes (PAIR_PROBES): the pinned QEMU's full runs keep stale flags there.
              ('lock-add', 'rbx', 'lock add qword ptr [rbx], rcx'), ('lock-adc-byte', 'rbp', 'lock adc byte ptr [rbp + 3], cl'),
              ('lock-xadd', 'rbp', 'lock xadd dword ptr [rbp + 8], ecx'), ('lock-cmpxchg', 'rbx', 'lock cmpxchg qword ptr [rbx], rcx'),
              ('lock-neg', 'rsi', 'lock neg word ptr [rsi + r8*2]'), ('lock-not', 'rbp', 'lock not byte ptr [rbp]'),
              ('lock-bts', 'rbx', 'lock bts qword ptr [rbx], 5'), ('lock-dec', 'rbx', 'lock dec dword ptr [rbx + 4]'),
              ('lock-xchg', 'rbx', 'lock xchg qword ptr [rbx], rax')]
# Mnemonics that access memory without a bracketed operand (the stack forms).
IMPLICIT_ACCESS = ('push', 'pop', 'call', 'ret', 'pushfq', 'enter', 'leave')
# Forms that never fault (a prefetch hint): their probes expect the QEMU full run.
NOFAULT = {'prefetch': {'nofault': True}}
REGS = {'rax': 0x1122334455667788, 'rcx': 0x7fffffffffffffff, 'rdx': 5, 'rbx': D + 0x100, 'rsi': D + 0x200, 'rdi': D + 0x300,
        'rbp': D + 0x400, 'rsp': S + 0x1000, 'r8': 3}
SS_SPAN = [(0x8000_0000_0004, 'push', 'push rax'), (0xffff_8000_0000_0004, 'push', 'push rax'), (0x8000_0000_0004, 'pop', 'pop rcx'),
           (0x7fff_ffff_fffc, 'pop', 'pop rcx'), (0xffff_7fff_ffff_fffc, 'pop', 'pop rcx')]
# E3 (no address guard): every class of the former private window and both holes, each a hardware fault at the access
# site that must give #GP(0), or #SS(0) for a stack access, with the exact state. (name, page; abi `PRIVATE` layout.)
# For the next re-seed of this family's QEMU answers (a new page is a new program): since M2 Part 2 the resident's text is a
# 2 MiB block at PRIVATE + 0x20_0000 (abi `resident::TEXT_OFFSET`), so `text` below probes an unmapped window page; move it
# there then (as `guest-ram` and `global`, which lag the alias at PRIVATE + 2 GiB and the global area at PRIVATE + 1 GiB).
# Likewise `pool` and `pool-high`: since November 25 the shadow pool is 64 MiB at PRIVATE + 0x40_0000 (abi
# `shadow::POOL_OFFSET`, 2 MiB blocks), and its former window pages are unmapped.
WINDOW = [('tables', PRIVATE + 0x1_0000), ('shared', PRIVATE + 0x2_0000), ('state', PRIVATE + 0x2_2000), ('frame', PRIVATE + 0x2_3000),
          ('stack', PRIVATE + 0x5_3000), ('exception-stack', PRIVATE + 0x6_3000), ('staging', PRIVATE + 0x7_0000),
          ('text', PRIVATE + 0xa_0000), ('pool', PRIVATE + 0xe_0000), ('guest-ram', PRIVATE + 0x4000_0000 + D), ('ram-tables', PRIVATE + 0x2_5000), ('pool-high', PRIVATE + 0x1f_f000),
          # G1: the guest-state page's former EL0 alias (unmapped since the alias left the window) and its tables' pages.
          ('old-guest-state', PRIVATE + 0x2_4000), ('guest-state-tables', PRIVATE + 0x2_8000),
          ('code', PRIVATE + 0x1003_1000), ('dispatch', PRIVATE + 0x1001_0000), ('code-write', PRIVATE + 0x2003_1000),
          ('meta', PRIVATE + 0x3000_0000), ('lookup', PRIVATE + 0x3800_0000), ('global', PRIVATE + 0x3c00_0000),
          ('low-hole', 0x0000_ffff_ffff_e000), ('low-hole-kernel', 0x0000_8880_1234_5000),
          ('high-hole', 0xffff_0000_0000_0000), ('high-hole-mid', 0xffff_4000_0000_0000), ('poison', 0xdead_0000_0000_0000)]
# Forms besides DATA_FORMS (address offset from the page): a page-crossing store and push (split stubs), a call's push.
WINDOW_FORMS = [('split-store', 'rbx', 0, 'mov qword ptr [rbx + 0xffc], rax'), ('push-split', 'rsp', 0x1004, 'push rax'),
                ('call', 'rsp', 0x800, 'call rdx')]
# Both canonical straddles: the first byte canonical and the last not, and the reverse; (form, base, address offset, line).
STRADDLES = [0x0000_7fff_ffff_fffc, 0xffff_7fff_ffff_fffc]
STRADDLE_FORMS = [('load', 'rbx', 0, 'mov rax, qword ptr [rbx]'), ('store', 'rbx', 0, 'mov qword ptr [rbx], rax'),
                  ('rmw', 'rbx', 0, 'add qword ptr [rbx], 1'), ('read-index', 'rsi', -3, 'cmp word ptr [rsi + r8*2], 5'),
                  ('xchg', 'rbx', 0, 'xchg qword ptr [rbx], rax'), ('rbp-load', 'rbp', 0, 'mov rax, qword ptr [rbp]'),
                  ('rsp-store', 'rsp', 0, 'mov qword ptr [rsp], rax'), ('push', 'rsp', 8, 'push rax'), ('pop', 'rsp', 0, 'pop rcx'),
                  ('ret', 'rsp', 0, 'ret'), ('call', 'rsp', 8, 'call rdx'), ('push-mem', 'rbx', 0, 'push qword ptr [rbx]'),
                  ('lock-add', 'rbx', 0, 'lock add qword ptr [rbx], rcx'), ('lock-cmpxchg16b', 'rbx', 0, 'lock cmpxchg16b xmmword ptr [rbx]')]

# G1: the guest-state page's EL0 alias (abi GUEST_STATE_VA), outside the window in the upper half's x86 non-canonical
# range: guest accesses must #GP before reading or changing the frame. The generated address guard excludes the
# mapped page; adjacent and straddling probes check the surrounding hole. The window's former alias
# (PRIVATE + 0x24000) is a WINDOW class above.
# The suite selects a distant frame alias, so these historical-address probes test an unmapped hole.
# run_frame_randomization.py separately requires the remaining selected-page deviation.
GUEST_STATE = 0xffff_4000_0000_1000
GUEST_STATE_EDGES = [GUEST_STATE - 4, GUEST_STATE + 0xffc, GUEST_STATE + 0x1000]
GUEST_STATE_FORMS = [('load', 'mov rax, qword ptr [rbx]'), ('store', 'mov qword ptr [rbx], rax'), ('rmw', 'add qword ptr [rbx], 1')]

def guest_state_probes():
    out = [('window-guest-state', REGS, PRELUDE + [f'movabs rbx, {GUEST_STATE}', 'mov rax, qword ptr [rbx]',
                                                    'movzx ecx, byte ptr [rbx + 0x3f9]'], len(PRELUDE) + 1,
            {}),
           ('window-guest-state-store', REGS, PRELUDE + [f'movabs rbx, {GUEST_STATE}', 'mov qword ptr [rbx + 8], rdx',
                                                          'mov rcx, qword ptr [rbx + 8]', 'mov qword ptr [rbx + 8], 0'], len(PRELUDE) + 1,
            {})]
    for a in GUEST_STATE_EDGES:
        for name, line in GUEST_STATE_FORMS:
            out.append((f'guest-state-edge-{a:#x}-{name}', REGS, PRELUDE + [f'movabs rbx, {a}', line] + AFTER, len(PRELUDE) + 1, {}))
    return out

def window_probes():
    out = guest_state_probes()
    for cls, page in WINDOW:
        for name, base, line in DATA_FORMS:
            out.append((f'window-{cls}-{name}', REGS, PRELUDE + [f'movabs {base}, {page + 0x800}', line] + AFTER, len(PRELUDE) + 1, NOFAULT.get(name, {})))
    for cls, page in WINDOW + [(f'{a:#x}', a & ~(PAGE - 1)) for a in NONCANONICAL]:
        for name, base, off, line in WINDOW_FORMS:
            out.append((f'window-{cls}-{name}', REGS, PRELUDE + [f'movabs {base}, {page + off}', line] + AFTER, len(PRELUDE) + 1, {}))
    for a in STRADDLES:
        for name, base, off, line in STRADDLE_FORMS:
            out.append((f'straddle-{a:#x}-{name}', REGS, PRELUDE + [f'movabs {base}, {(a + off) & M64}', line] + AFTER, len(PRELUDE) + 1, {}))
    # RIP-relative (a guest-RIP move, no stub but a page-crossing store's `b split`): code at the top of the lower half
    # addressing the low hole, and straddling into it.
    for name, line in [('load', 'mov rax, qword ptr [rip + {d}]'), ('store', 'mov qword ptr [rip + {d}], rax'),
                       ('rmw', 'add qword ptr [rip + {d}], 1'), ('xchg', 'xchg qword ptr [rip + {d}], rax')]:
        for where, target in [('hole', RIP_TOP + 0x1_0000), ('straddle', 0x8000_0000_0000 - 4)]:
            lines = PRELUDE + [line.format(d=0x1000)] + AFTER
            d = target - (RIP_TOP + offsets(lines)[1][len(PRELUDE) + 1])
            lines[len(PRELUDE)] = line.format(d=hex(d))
            out.append((f'rip-{where}-{name}', REGS, lines, len(PRELUDE), {'rip': RIP_TOP}))
    return out
RIP_TOP = 0x7fff_ffff_e000          # the RIP-relative probes' code page (the last two of the lower half)

def probes(window=True):
    out = window_probes() if window else []
    for name, base, line in DATA_FORMS:
        for a in NONCANONICAL:
            out.append((f'noncanonical-{name}-{a:#x}', REGS, PRELUDE + [f'movabs {base}, {a}', line] + AFTER, len(PRELUDE) + 1, NOFAULT.get(name, {})))
    # Canonical start, non-canonical end: a page-crossing store (split stub) and load (abort in the gap).
    for name, line in [('store', 'mov qword ptr [rbx], rax'), ('load', 'mov rax, qword ptr [rbx]'), ('rmw', 'add dword ptr [rbx + 2], ecx')]:
        out.append((f'noncanonical-end-{name}', REGS, PRELUDE + ['movabs rbx, 0x7ffffffffffc', line] + AFTER, len(PRELUDE) + 1, {}))
    # Stack accesses across the canonical gap are #SS(0), whichever end is non-canonical: a push below the end of the lower
    # half and above the start of the upper half, a pop starting in the gap or at the last bytes before it.
    for a, name, line in SS_SPAN:
        out.append((f'noncanonical-ss-span-{name}-{a:#x}', REGS, PRELUDE + [f'movabs rsp, {a}', line] + AFTER, len(PRELUDE) + 1, {}))
    # A memory XCHG whose operand crosses 16 bytes (inside a line, across a line, across a page) is a split lock: since the
    # no-stop change it runs (the resident's split lock), the QEMU full run the reference (it stopped `unsupported_atomic`).
    for name, line in [('16', 'xchg qword ptr [rbx + 0xc], rax'), ('line', 'xchg dword ptr [rbx + 0x3e], ecx'),
                       ('page', 'xchg qword ptr [rbx + 0xefc], rax'), ('16-word', 'xchg word ptr [rbp + 0xf], dx')]:
        out.append((f'xchg-crossing-{name}', REGS, PRELUDE + [line] + AFTER, len(PRELUDE), {'nofault': True}))
    # I3: every LOCK form crossing 16 bytes and CMPXCHG8B, locked or not (one caspal either way): split locks, run since the
    # no-stop change, the QEMU full run the reference (they stopped `unsupported_atomic`, owner decision of the boot phase).
    for name, line in [('add-16', 'lock add qword ptr [rbx + 0xc], rcx'), ('xadd-line', 'lock xadd dword ptr [rbx + 0x3e], ecx'),
                       ('cmpxchg-page', 'lock cmpxchg qword ptr [rbx + 0xefc], rcx'), ('neg-16', 'lock neg word ptr [rbp + 0xf]'),
                       ('inc-16', 'lock inc dword ptr [rsi + 0xe]'), ('sbb-16', 'lock sbb qword ptr [rbx + 0x9], rax'),
                       ('cmpxchg8b-16', 'lock cmpxchg8b qword ptr [rbx + 0xc]'), ('cmpxchg8b-unlocked-line', 'cmpxchg8b qword ptr [rbx + 0x3c]')]:
        # CMPXCHG8B: the pinned QEMU's full run keeps stale flags (PAIR_PROBES), so only ZF, the one it changes (SDM), is
        # compared there; natemu's flags are the SDM's at aligned and split operands (the November 6 cx8flags probe).
        out.append((f'lock-crossing-{name}', REGS, PRELUDE + [line] + AFTER, len(PRELUDE), {'nofault': True, **({'zf_only': True} if 'cmpxchg8b' in name else {})}))
    # I3: CMPXCHG8B/16B faults (prefix-state references only: see DATA_FORMS), CMPXCHG16B's alignment #GP(0) before its page
    # walk, LOCK on forms that are not lockable (#UD; a register destination, a non-lockable opcode, a system instruction).
    for name, line, mut in [('cmpxchg16b-unmapped', 'lock cmpxchg16b xmmword ptr [rbx]', {'unmap': [D]}),
                            ('cmpxchg16b-readonly', 'lock cmpxchg16b xmmword ptr [rbx]', {'readonly': [D]}),
                            ('cmpxchg16b-unlocked-readonly', 'cmpxchg16b xmmword ptr [rbx + 0x10]', {'readonly': [D]}),
                            ('cmpxchg8b-unmapped', 'cmpxchg8b qword ptr [rbp + 8]', {'unmap': [D]}),
                            ('cmpxchg8b-readonly', 'lock cmpxchg8b qword ptr [rbx + 4]', {'readonly': [D]}),
                            ('cmpxchg16b-misaligned-8', 'lock cmpxchg16b xmmword ptr [rbx + 8]', {}),
                            ('cmpxchg16b-misaligned-unmapped', 'lock cmpxchg16b xmmword ptr [rbx + 1]', {'unmap': [D]}),
                            ('cmpxchg16b-unlocked-misaligned', 'cmpxchg16b xmmword ptr [rsi + 4]', {}),
                            ('neg-unmapped', 'lock neg qword ptr [rbx]', {'unmap': [D]}),
                            ('cmpxchg-readonly-unequal', 'lock cmpxchg dword ptr [rbx], ecx', {'readonly': [D]}),
                            ('ud-mov', 'lock mov qword ptr [rbx], rax', {}), ('ud-register', 'lock add rax, rcx', {}),
                            ('ud-cmp', 'lock cmp qword ptr [rbx], 1', {}), ('ud-bt', 'lock bt qword ptr [rbx], 1', {}),
                            ('ud-xchg-register', 'lock xchg rax, rcx', {}), ('ud-nop', 'lock nop', {}), ('ud-hlt', 'lock hlt', {}),
                            ('ud-cpuid', 'lock cpuid', {}), ('ud-inc-register', 'lock inc rax', {})]:
        out.append((f'lock-{name}', dict(REGS, rdi=S + 0x300), PRELUDE + [line] + AFTER, len(PRELUDE), mut))   # (the prelude's store off D)
    # Page order of a crossing access (first page tested first, also when its first byte is near the page end).
    out.append(('crossing-first-page-readonly', dict(REGS, rbx=D, rdi=S + 0x300), PRELUDE + ['mov qword ptr [rbx + 0xffc], rax'] + AFTER, len(PRELUDE),
                {'readonly': [D], 'unmap': [D + 0x1000]}))
    out.append(('crossing-first-page-unmapped', dict(REGS, rsp=S + 0xfff), PRELUDE + ['mov rax, qword ptr [rsp + 0x1000]'] + AFTER,
                len(PRELUDE), {'unmap': [S + 0x1000]}))
    for a in [0x8000_0000_0000_0000, 0x0000_8000_0000_0000, PRIVATE]:
        for name, setup, line in [('ret', ['push rax'], 'ret'), ('jmp-reg', [], 'jmp rax'), ('call-reg', [], 'call rax'),
                                  ('jmp-mem', ['mov qword ptr [rbx], rax'], 'jmp qword ptr [rbx]'),
                                  ('call-mem', ['mov qword ptr [rbx], rax'], 'call qword ptr [rbx]')]:
            lines = PRELUDE + [f'movabs rax, {a}'] + setup + [line] + AFTER
            out.append((f'branch-{name}-{a:#x}', REGS, lines, len(lines) - len(AFTER) - 1, {}))
    # Fetch: code from the end of a page into a not-present page, at and across the boundary.
    for name, pad in [('at-boundary', 0), ('straddling', 2)]:      # the first three lines take 11 bytes
        lines = ['add rcx, rdx', 'mov qword ptr [rdi], rcx', 'mov eax, 0x11223344'] + AFTER
        out.append((f'fetch-{name}', REGS, lines, None, {'unmap': [0x101000], 'rip': 0x101000 - 11 - pad}))
        # Falling through (or straddling) the end of the lower canonical half: #GP at the next fetch.
        out.append((f'fetch-noncanonical-{name}', REGS, lines, None, {'rip': 0x8000_0000_0000 - 11 - pad}))
    return out + division_probes() + segment_probes() + null_segment_probes() + straddle_probes()

# An instruction straddling a page end (fexc series28): (its bytes in the first page, a line before it, the instruction,
# natemu refuses the form (1; 2: before its fetch completes), program keys). The bytes before the page end cover every
# prefix whose substituted zero bytes FEX decodes as invalid (0f, 0f 3a, 0f 0f, 0f c7, 66 0f, f3 0f, c4, c4 e2, c5, 90 0f),
# others that stop mid-field, VEX/EVEX and multi-prefix forms. The Debian kernel's: jne rel32 with 0f the page's last byte.
SSE, SSSE3, POPCNT = {'sse': 1}, {'sse': 1, 'cpu': 'qemu64,+ssse3'}, {'cpu': gen_i1.CPU}
JNE = {'insn': {'op': 'jcc', 'cc': 'ne'}}
def sse(op, keys): return dict(keys, insn={'op': op, 'sse': True})
STRADDLE_FETCH = [
    ('0f', [], '{disp32} jne {next}', 0, JNE), ('0f85', [], '{disp32} jne {next}', 0, JNE), ('0f8500', [], '{disp32} jne {next}', 0, JNE),
    ('0f', ['nop'], '{disp32} jne {next}', 0, JNE), ('0f3a', [], 'palignr mm0, mm1, 8', 0, sse('palignr', SSSE3)),
    ('660f3a', [], 'palignr xmm0, xmm1, 8', 0, sse('palignr', SSSE3)), ('0f0f', [], 'pfadd mm0, mm1', 0, sse('pfadd', {'expect': (6, 0, 0)})),
    ('0fc7', [], 'cmpxchg8b qword ptr [rbx]', 0, {}), ('660f', [], 'movdqa xmm0, xmm1', 0, sse('movdqa', SSE)),
    ('f30f', [], 'popcnt eax, ecx', 0, POPCNT), ('c4', [], 'andn eax, ecx, eax', 0, POPCNT), ('c4e2', [], 'andn eax, ecx, eax', 0, POPCNT),
    # I8: AVX forms, here without CR4.OSXSAVE (QEMU's qemu64: no AVX): #UD at the instruction once it is fetched.
    ('c4e27d', [], 'vbroadcastss ymm0, xmm0', 0, sse('vbroadcastss', {'expect': (6, 0, 0)})),
    ('c5', [], 'vzeroupper', 0, sse('vzeroupper', {'expect': (6, 0, 0)})), ('c5f8', [], 'vzeroupper', 0, sse('vzeroupper', {'expect': (6, 0, 0)})),
    ('0fae', [], 'mfence', 0, sse('mfence', {})), ('0f38', [], 'movbe eax, dword ptr [rbx]', 0, sse('movbe', {'cpu': 'qemu64,+movbe'})),
    ('660f38', [], 'pshufb xmm0, xmm1', 0, sse('pshufb', SSSE3)), ('66', [], 'add ax, cx', 0, {}), ('48', [], 'add rax, rcx', 0, {}),
    ('8f', [], 'pop qword ptr [rbx]', 0, {}), ('e8', [], 'call {next}', 0, {}), ('66f30f', [], 'popcnt ax, cx', 0, POPCNT),
    ('f048', [], 'lock add qword ptr [rbx], rcx', 0, {}), ('3e488b', [], 'mov rax, qword ptr ds:[rbx]', 0, {}),
    ('0f01', [], 'xgetbv', 0, sse('xgetbv', {'expect': (6, 0, 0)})),       # without CR4.OSXSAVE (QEMU's qemu64: no XSAVE): #UD
    # I10: 3DNow! and EVEX are not advertised: #UD once fetched (fexc waits for EVEX's prefix, opcode and ModRM, so the absent
    # page is #PF first, as for every other form).
    ('62', [], 'vaddps zmm0, zmm0, zmm0', 0, sse('vaddps', {'expect': (6, 0, 0)}))]

def straddle_probes():
    """Each STRADDLE_FETCH instruction with its first bytes the last of page 0x100000: with the next page present it
    runs as one instruction (the QEMU full run; a refused form stops `unsupported_form` at its RIP); with it not present,
    #PF at 0x101000 with RIP at the instruction (SDM: the fetch fault comes before its decode), whatever the bytes before
    the page end decode to (I10: EVEX and 3DNow! included, #UD once fetched)."""
    out = []
    for head, lead, line, refused, keys in STRADDLE_FETCH:
        k = len(PRELUDE) + len(lead)
        lines = PRELUDE + lead + [line.replace('{next}', f'e{k}')] + AFTER
        code, offs = offsets(lines)
        assert code[offs[k]:].startswith(bytes.fromhex(head)), (head, line)
        name, rip = '-'.join(lead + [head]), 0x101000 - offs[k] - len(head) // 2
        # Annotations gen_i1 cannot derive (QEMU checks the mnemonic; `sse`: no flag written, the first three letters).
        insns = {len(PRELUDE) + i: {'op': l, 'sse': True} for i, l in enumerate(lead)} | ({k: keys['insn']} if 'insn' in keys else {})
        keys = dict({m: v for m, v in keys.items() if m != 'insn'}, rip=rip, insns=insns, straddle=True)
        present = {'refused': True} if refused else {} if 'expect' in keys else {'nofault': True}
        out.append((f'straddle-{name}-present', REGS, lines, k, dict(keys, **present)))
        absent = dict({m: v for m, v in keys.items() if m != 'expect'}, unmap=[0x101000], **({'refused': True} if refused == 2 else {}))
        out.append((f'straddle-{name}-absent', REGS, lines, k if refused == 2 else None, absent))
        if head == '0f' and not lead:       # the next page present but not executable at CPL 3: XD, or supervisor
            for what, edit in (('xd', (0x101000, None, XD, 0)), ('supervisor', (0x101000, None, 0, US))):
                out.append((f'straddle-0f-{what}', REGS, lines, None, dict(keys, entry=[edit])))
    return out + long_probes()

# Over-long instructions (fexc series28): 66 prefixes on `mov qword ptr [rbx + r8*4 + 0x100], 0` (12 bytes), and a 3DNow!
# form whose suffix opcode would be its 17th byte. (name, prefixes, bytes in the first page or None (one page), the next
# page present, the expectation: None runs, else the fault).
LONG_MOV = '4ac7848300010000' + '00000000'
GP0, PF_NEXT = (13, 0, 0), 'fetch'
LONG_FORMS = [('15', '66' * 3 + LONG_MOV, None, True, None), ('16', '66' * 4 + LONG_MOV, None, True, GP0),
              ('17', '66' * 5 + LONG_MOV, None, True, GP0), ('3dnow-17', '66' * 8 + '0f0f8488000000009e', None, True, GP0),
              ('16-split10-present', '66' * 4 + LONG_MOV, 10, True, GP0), ('16-split10-absent', '66' * 4 + LONG_MOV, 10, False, PF_NEXT),
              ('16-split15-present', '66' * 4 + LONG_MOV, 15, True, GP0),
              ('16-split15-absent', '66' * 4 + LONG_MOV, 15, False, GP0),       # natemu policy (Machine.fetch): not #PF
              ('15-prefixes', '66' * 15 + '90', None, True, GP0), ('16-readbyte', '66' * 14 + '0f8500000000', None, True, GP0)]

def long_probes():
    """An instruction longer than 15 bytes is #GP(0) at it (SDM Vol.3 Interrupt 13 (#GP), "Exceeding the instruction
    length limit of 15 bytes"), after a fetch fault within its first 15 bytes (Vol.3 Table 7-2) and, by natemu policy
    (`Machine.fetch`), with no fetch of its 16th: all bytes present (a field past byte 15, 15 prefixes, a 16th opcode byte), split at byte
    10 or 15 of a page end with the next page present or not. The 15-byte form runs (QEMU full run)."""
    out = []
    for name, code, head, present, want in LONG_FORMS:
        k = len(PRELUDE)
        lines = PRELUDE + ['.byte ' + ', '.join(f'{b:#x}' for b in bytes.fromhex(code))] + AFTER
        rip = 0x101000 - offsets(lines)[1][k] - head if head else gen.CODE
        keys = {'rip': rip, 'straddle': True, 'insns': {k: {'op': 'mov', 'width': 64}}} | ({} if present else {'unmap': [0x101000]})
        keys |= {'nofault': True} if want is None else {'expect': want} if want != PF_NEXT else {}
        out.append((f'long-{name}', REGS, lines, k, keys))
    return out

# I7: FS/GS-overridden accesses. For each (segment, base) and form, the pointer register is set so that base + EA (mod 2^64)
# is the target: a not-present page (#PF, CR2 = base + EA), the second page of a crossing access (#PF at that page), a
# non-canonical address and a canonical straddle (#GP(0) even with an RSP/RBP base: the reference is FS/GS, not SS).
SEGMENT_BASES = [('fs', 0x7ffe_0000_1000), ('gs', 0xffff_8000_dead_0000), ('fs', 0xffff_ffff_ffff_f000)]
SEGMENT_FORMS = [   # (name, pointer register, displacement + index part of the EA, line with {s} for the segment), 8-byte unless noted
    ('load', 'rbx', 8, 'mov rax, qword ptr {s}:[rbx + 8]'), ('store', 'rbx', 0, 'mov qword ptr {s}:[rbx], rcx'),
    ('rmw', 'rbx', 0, 'add qword ptr {s}:[rbx], 1'), ('read-index', 'rsi', 6, 'cmp qword ptr {s}:[rsi + r8*2], 5'),
    ('push-mem', 'rbx', 0, 'push qword ptr {s}:[rbx]'), ('pop-mem', 'rbx', 0, 'pop qword ptr {s}:[rbx]'),
    ('rbp-load', 'rbp', 16, 'mov rax, qword ptr {s}:[rbp + 16]'), ('rsp-store', 'rsp', 8, 'mov qword ptr {s}:[rsp + 8], rax'),
    ('rbp-rmw', 'rbp', 0, 'xor qword ptr {s}:[rbp], rax'), ('xchg', 'rbx', 0, 'xchg qword ptr {s}:[rbx], rax'),
    ('cmpxchg', 'rbx', 0, 'cmpxchg qword ptr {s}:[rbx], rcx'), ('xadd', 'rbx', 0, 'xadd qword ptr {s}:[rbx], rcx'),
    ('shld', 'rbx', 0, 'shld qword ptr {s}:[rbx], rcx, 5'), ('movnti', 'rbx', 0, 'movnti qword ptr {s}:[rbx], rcx'),
    ('jmp-mem', 'rbx', 0, 'jmp qword ptr {s}:[rbx]'), ('call-mem', 'rbx', 0, 'call qword ptr {s}:[rbx]'),
    ('moffs', None, 0, 'movabs rax, qword ptr {s}:[{off:#x}]')]
SEGMENT_TARGETS = [('pf', D + 0x1010, {'unmap': [D + 0x1000]}), ('pf-crossing', D + 0xffc, {'unmap': [D + 0x1000]}),
                   ('noncanonical', 0x0000_8000_0000_0010, {}), ('straddle', 0x7fff_ffff_fffc, {}), ('window', PRIVATE + 0x1_0800, {})]

def segment_probes():
    out = []
    for seg, base in SEGMENT_BASES:
        for name, reg, ea, line in SEGMENT_FORMS:
            for tname, target, mut in SEGMENT_TARGETS:
                if tname == 'pf-crossing' and name in ('xchg', 'jmp-mem', 'call-mem'): continue    # split lock / no data write
                text = line.format(s=seg, off=(target - base) & M64)
                regs = dict(REGS, **({reg: (target - base - ea) & M64} if reg else {}))
                if name == 'cmpxchg': regs['rax'] = 0         # either outcome writes the destination
                out.append((f'segment-{seg}-{base:#x}-{name}-{tname}', regs, PRELUDE + [text] + AFTER, len(PRELUDE),
                            dict(mut, **{f'{seg}base': base})))
        # An indirect branch through an FS/GS operand to a non-canonical target: #GP(0) at the branch (before a call's push).
        for name in ('jmp', 'call'):
            regs = dict(REGS, rbx=(D + 0x40 - base) & M64, rax=0x8000_0000_0000_0000)
            lines = PRELUDE + [f'mov qword ptr {seg}:[rbx], rax', f'{name} qword ptr {seg}:[rbx]'] + AFTER
            out.append((f'segment-{seg}-{base:#x}-{name}-target', regs, lines, len(PRELUDE) + 1, {f'{seg}base': base}))
    return out

# CS/DS/ES/SS prefixes on the other class's operands (64-bit mode adds no base; ignored, owner decision of November 3, as on
# the reference AMD machine: hwcheck-20261103-01/probe-output.txt lines 273-280, hwcheck-20261103-02/probe2-output.txt lines
# 11-36): an RSP/RBP-based operand stays SS-class (#SS(0) when non-canonical), any other DS-class (#GP(0)). Every target of
# SEGMENT_TARGETS but `pf-crossing` for the locked forms (covered by the dedicated split-lock probes).
NULL_SEGMENT_FORMS = [(s, *f) for s in ('ds', 'es', 'cs') for f in [
    ('rbp-load', 'rbp', 16, 'mov rax, qword ptr {s}:[rbp + 16]'), ('rsp-store', 'rsp', 8, 'mov qword ptr {s}:[rsp + 8], rax'),
    ('rbp-rmw', 'rbp', 0, 'xor qword ptr {s}:[rbp], rax'), ('rbp-lock', 'rbp', 0, 'lock add qword ptr {s}:[rbp], rax'),
    ('rbp-bts', 'rbp', 0, 'bts qword ptr {s}:[rbp], 5'), ('rsp-xchg', 'rsp', 0, 'xchg qword ptr {s}:[rsp], rax')]] + \
    [('ss', *f) for f in [
    ('load', 'rbx', 8, 'mov rax, qword ptr {s}:[rbx + 8]'), ('store', 'rbx', 0, 'mov qword ptr {s}:[rbx], rcx'),
    ('rmw', 'rbx', 0, 'add qword ptr {s}:[rbx], 1'), ('lock', 'rbx', 0, 'lock add qword ptr {s}:[rbx], rcx'),
    ('btr', 'rsi', 6, 'btr qword ptr {s}:[rsi + r8*2], 5'), ('xchg', 'rbx', 0, 'xchg qword ptr {s}:[rbx], rax')]]

def null_segment_probes():
    out = []
    for seg, name, reg, ea, line in NULL_SEGMENT_FORMS:
        for tname, target, mut in SEGMENT_TARGETS:
            if tname == 'pf-crossing' and name.endswith(('lock', 'xchg')): continue    # dedicated split-lock probes
            regs = dict(REGS, **{reg: (target - ea) & M64})
            out.append((f'null-segment-{seg}-{name}-{tname}', regs, PRELUDE + [line.format(s=seg)] + AFTER, len(PRELUDE), mut))
    return out

DIVISOR = {1: 'r9b', 2: 'r9w', 4: 'r9d', 8: 'r9'}
SIZE = {1: 'byte', 2: 'word', 4: 'dword', 8: 'qword'}
def division_probes():
    """#DE cases: (rax, rdx, divisor) per width and signedness, register and memory divisors. Values outside an operand's
    width are garbage the division must ignore. A `cmp` right before the division defines all six flags (CF set, so FEX
    holds it inverted), which the #DE state must keep."""
    out = []
    def probe(name, setup, line, mut=None):
        lines = PRELUDE + setup + ['cmp r13, r14', line] + AFTER
        out.append((name, REGS, lines, len(lines) - len(AFTER) - 1, mut or {}))
    M = 2**64 - 1
    cases = {   # name -> {width: (rax, rdx, divisor) for div, idiv}
        'zero': {w: ((0x1234_5678_9abc_def0, 0x77, 0x5500_0000_0000_0000 if w < 8 else 0),) * 2 for w in (1, 2, 4, 8)},
        'overflow': {1: ((0x0505, 0, 5), (0xff80, 0, M)), 2: ((0x1111, 5, 5), (0x8000, 0xffff, M)),
                     4: ((0, 0xffff_ffff_0000_0007, 7), (0x8000_0000, 0xffff_ffff, M)), 8: ((0, 5, 5), (2**63, M, M))},
        'overflow-positive': {1: ((0x0100, 0, 0x3301), (0x0100, 0, 1)), 2: ((0, 0xffff, 0xffff), (0, 1, 1)),
                              4: ((1, 0xffff_ffff, 0xffff_ffff), (0, 1, 1)), 8: ((0, M, 7), (0, 1, 1))},
        'overflow-negative': {1: ((0xfe7f, 0, 0x7f), (0xfe7f, 0, 2)), 2: ((0x7fff, 0xffff, 0x7fff), (0, 0xfffe, 2)),
                              4: ((0x7fff_ffff, 0x8000_0000, 0x7fff_ffff), (0, 0xffff_fffe, 2)), 8: ((1, 2**63, 2**63), (0, M - 1, 2))},
    }
    for case, by_width in cases.items():
        for w, pair in by_width.items():
            for m, (rax, rdx, d) in zip(('div', 'idiv'), pair):
                assert divide_error(m == 'idiv', w, d, rax, rdx), (case, m, w)
                setup = [f'movabs rax, {rax:#x}', f'movabs rdx, {rdx:#x}', f'movabs r9, {d:#x}']
                probe(f'divide-{case}-{m}{8 * w}', setup, f'{m} {DIVISOR[w]}')
                probe(f'divide-{case}-{m}{8 * w}-mem', setup + ['mov qword ptr [rsi + 8], r9'], f'{m} {SIZE[w]} ptr [rsi + 8]')
    # A not-present divisor page faults before #DE (the byte at D + 0x1000 is zero); mapped, it is a zero divisor.
    for m in ('div', 'idiv'):
        setup = [f'movabs rbx, {D + 0x1000:#x}', 'movabs rax, 0x1234']
        probe(f'divide-{m}-unmapped-zero-divisor', setup, f'{m} byte ptr [rbx]', {'unmap': [D + 0x1000]})
        probe(f'divide-{m}-mapped-zero-divisor', setup, f'{m} byte ptr [rbx]')
        probe(f'divide-{m}-crossing-unmapped', [f'movabs rbx, {D + 0xffe:#x}'], f'{m} dword ptr [rbx]', {'unmap': [D + 0x1000]})
        probe(f'divide-{m}-rsp-unmapped', [f'movabs rsp, {S + 0x1000:#x}'], f'{m} qword ptr [rsp]', {'unmap': [S + 0x1000]})
    # 64-bit divisions whose dividend needs 128 bits (FEX's helper call), each stored, then one that faults through the
    # helper: inputs from a fixed seed (no expected values here: QEMU's prefix run is the reference).
    import random
    rng = random.Random(1027)
    for m, signed in (('div', False), ('idiv', True)):
        edges = [(0, 1, 2), (M, 2**63 - 1, 2**63), (0, M - 1, M)] if not signed else \
                [(0, M, 2), (2**63, 0, M), (0, 2**62, 2**63), (5, M, 3), (1, M, 3)]
        assert not any(divide_error(signed, 8, d, rax, rdx) for rax, rdx, d in edges)
        while len(edges) < 24:
            rax, d = rng.getrandbits(64), rng.getrandbits(rng.choice([8, 33, 63, 64])) | 1
            rdx = rng.getrandbits(64) if signed else rng.randrange(1, max(2, d))
            if signed and rng.random() < 0.5: rdx = M if rax >> 63 else 0     # FEX's inline path, mixed in
            if (rdx != 0 or signed) and not divide_error(signed, 8, d, rax, rdx): edges.append((rax, rdx, d))
        last = (3, 7, 7) if not signed else (0, 1, 1)     # high >= divisor; 2^64 / 1
        assert divide_error(signed, 8, last[2], last[0], last[1])
        for n in range(0, len(edges), 8):    # short programs: QEMU's in_asm log of a long translation block is unreliable
            setup = []
            for k, (rax, rdx, d) in enumerate(edges[n:n + 8]):
                setup += [f'movabs rax, {rax:#x}', f'movabs rdx, {rdx:#x}', f'movabs rcx, {d:#x}', f'{m} rcx',
                          f'mov qword ptr [rdi + {0x10 + 16 * k:#x}], rax', f'mov qword ptr [rdi + {0x18 + 16 * k:#x}], rdx']
            setup += [f'movabs rax, {last[0]:#x}', f'movabs rdx, {last[1]:#x}', f'movabs rcx, {last[2]:#x}']
            probe(f'divide-128-{m}-{n // 8}', setup, f'{m} rcx')
    return out

def probe_program(name, regs, lines, rip):
    gpr = [regs.get(r, 0x0101010101010101 * (i + 1)) for i, r in enumerate(ref.REGS)]
    code, _ = offsets(lines)
    mem = [{'addr': hex(D), 'data': bytes((i * 37) & 0xff for i in range(0x2000)).hex()},
           {'addr': hex(S), 'data': bytes((i * 11) & 0xff for i in range(0x2000)).hex()}]
    return {'name': name, 'code': code.hex(), 'rip': hex(rip), 'gpr': [hex(g) for g in gpr], 'rflags': '0x1', 'memory': mem,
            'insns': [gen_i1.annotate(l) for l in lines], 'asm': lines} | ({'cpu': gen_i1.cpu(lines)} if gen_i1.cpu(lines) else {})

# Paging cells (generated on every program, see `variants`): controls, then (mutation, entry level, 2 MiB leaf) on a
# data page an access touches or on the code page. `supervisor` in the controls: the code pages' leaves are supervisor.
CONTROLS = [('cpl3', {}), ('cpl0', {'cpl': 0}), ('cpl0-wp0', {'cpl': 0, 'wp': 0}), ('cpl0-smep', {'cpl': 0, 'smep': 1}),
            ('cpl0-smep-sup', {'cpl': 0, 'smep': 1, 'supervisor': 1}), ('cpl3-nxe0', {'nxe': 0})]
DATA_KINDS, CODE_KINDS = ('unmap', 'readonly', 'supervisor', 'reserved', 'np-garbage'), ('noexec', 'supervisor', 'unmap', 'reserved')

def mutation(kind, level, large):
    """(set, clear) bits of a cell's mutation of the entry at `level` (2 with `large`: the 2 MiB leaf)."""
    reserved = PS if level >= 3 else 1 << 13 if large and level == 2 else 1 << 51
    return {'unmap': (0, P), 'readonly': (0, RW), 'supervisor': (0, US), 'noexec': (XD, 0), 'reserved': (reserved, 0),
            'np-garbage': (M64 & ~P, P)}[kind]

def variants(kinds):
    return [(c, k, level, large) for c in CONTROLS for k in kinds for large in (False, True)
            for level in ((2, 3, 4) if large else (1, 2, 3, 4))]
DATA_VARIANTS, CODE_VARIANTS = variants(DATA_KINDS), variants(CODE_KINDS)
LEAF_VARIANTS = [v for v in DATA_VARIANTS if v[2] == 1 and not v[3]]
UPPER_VARIANTS = [v for v in DATA_VARIANTS if v not in LEAF_VARIANTS]

# M2: every paging cell also gives its page memory-type bits, from one rotation over the leaf's PAT index (PWT, PCD and
# PAT: bit 7 of a PTE, bit 12 of a 2 MiB leaf; Table 14-11) crossed with PWT/PCD patterns of the PML4E, PDPTE and PDE
# above it (each bit pair at each level). They change no fault and no value (UC pages' accesses run their instruction
# alone; the driver's PAT is the reset one, its MTRRs the firmware's); before M2 the resident halted on any of them.
PWT, PCD = 1 << 3, 1 << 4
UPPER_TYPES = [(0, 0, 0), (PWT, PCD, PWT | PCD), (PCD, PWT | PCD, PWT), (PWT | PCD, PWT, PCD)]
MEMTYPES = [(k, u) for u in range(len(UPPER_TYPES)) for k in range(8)]

def cell(variant, page, code_pages, memtype=(0, 0)):
    """(label, mutations) of a paging cell on `page`, with the memory-type bits `memtype` (PAT index, upper pattern) in
    its walk, set before the cell's own mutation."""
    (cname, controls), kind, level, large = variant
    mut = {k: v for k, v in controls.items() if k != 'supervisor'}
    region = page & ~(LARGE - 1)
    if large: mut['large'] = [region]
    sup = [(pg, None, 0, US) for pg in sorted(code_pages)] if controls.get('supervisor') else []
    index, upper = memtype
    pat = (index & 1) * PWT | (index >> 1 & 1) * PCD | (index >> 2) << (12 if large else 7)
    types = [(page, lv, b, 0) for lv, b in zip((4, 3, 2), UPPER_TYPES[upper]) if b and not (large and lv == 2)]
    types += [(page, 2 if large else 1, pat, 0)] if pat else []
    mut['entry'] = sup + types + [(page, level, *mutation(kind, level, large))]
    return f"{cname}-{kind}@{level}{'L' if large else ''}-{page:#x}-pat{index}u{upper}", mut

# Base programs for the paging cells besides the corpus: the data access forms (no fault unmutated), and accesses
# crossing the data page boundary. Position independent (no rip-relative operand): they also run in the upper half.
CROSSING = [('crossing-store', 'mov qword ptr [rbx + 0xefc], rax'), ('crossing-load', 'mov rax, qword ptr [rbp + 0xbfd]'),
            ('crossing-rmw', 'add dword ptr [rsi + 0xdfe], ecx')]
POINTERS = ('rbx', 'rsi', 'rdi', 'rbp', 'rsp')
PLACEMENTS = [('low', (SLOT, 0, 2 * SLOT)), ('high', (HIGH, HIGH + SLOT, HIGH + 2 * SLOT)), ('high-code', (HIGH, 0, 2 * SLOT))]
def paging_programs():
    """The access-form programs. `rdi` (the prelude's and the tail's stores) points into `SCR`, a page of its own, so
    the page under test is never the prelude's; `ret` returns to the instruction after it through a code pointer in the
    stack (`codeptr`: moved with the code); `leave` loads a data pointer and `enter` pushes one (`dataptr`: moved with
    the data). `access`: the index of the instruction under test."""
    out = []
    for name, line in [(n, l) for n, _, l in DATA_FORMS if n not in NOFAULT] + CROSSING:
        lines = PRELUDE + [line] + AFTER
        p = probe_program(f'paging-{name}', dict(REGS, rdi=SCR + 0x300), lines, gen.CODE)
        p['memory'].append({'addr': hex(SCR), 'data': bytes(0x1000).hex()})
        p.update(relocatable=True, scratch=SCR, access=len(PRELUDE))
        if line == 'ret':
            target = gen.CODE + offsets(lines)[1][len(PRELUDE) + 1]
            data = bytearray(bytes.fromhex(p['memory'][1]['data'])); data[0x1000:0x1008] = target.to_bytes(8, 'little')
            p['memory'][1]['data'] = data.hex(); p['codeptr'] = [S + 0x1000]
        if line == 'leave':     # leave loads RBP from [RBP]: a data pointer there (`dataptr`: moved with the data)
            data = bytearray(bytes.fromhex(p['memory'][0]['data'])); data[0x400:0x408] = (D + 0x400).to_bytes(8, 'little')
            p['memory'][0]['data'] = data.hex(); p['dataptr'] = [D + 0x400]
        if line.startswith('enter'):    # enter pushes RBP (a data pointer) to RSP - 8: that slot moves with the data
            p['dataptr'] = [REGS['rsp'] - 8]
        out.append(p)
    return out

def relocate(p, results, mine, code, data, scr):
    """The program and its QEMU results moved: the code and the code pointers in memory by `code`, the pointer registers
    and the data/stack regions by `data`, the `scratch` region (and `rdi`) by `scr`. Pointer registers must stay in
    their regions."""
    regions = [(D, S + 0x2000, data), (SCR, SCR + 0x1000, scr)]
    def delta(v):
        for lo, hi, d in regions:
            if lo <= v <= hi: return d
        raise Unsupported(f'{v:#x} left the moved regions')
    def moved(gpr):
        out = list(gpr)
        for i, r in enumerate(ref.REGS):
            if r in POINTERS: out[i] = ref.hx((ref.num(out[i]) + delta(ref.num(out[i]))) & M64)
        return out
    def mem(ms):
        out = []
        for m in ms:
            a, bytes_ = ref.num(m['addr']), bytearray.fromhex(m['data'])
            for at, by in [(at, code) for at in p.get('codeptr', [])] + [(at, delta(at)) for at in p.get('dataptr', [])]:
                if a <= at < a + len(bytes_):
                    bytes_[at - a:at - a + 8] = ((int.from_bytes(bytes_[at - a:at - a + 8], 'little') + by) & M64).to_bytes(8, 'little')
            out.append(dict(m, addr=hex(a + delta(a)), data=bytes_.hex()))
        return out
    q = dict(p, rip=hex(ref.num(p['rip']) + code), gpr=moved(p['gpr']), memory=mem(p['memory']), scratch=p['scratch'] + scr)
    rs = list(results)       # only this program's results (`mine`) move: views of QEMU's answers (tools/reference/answers.py)
    for i in mine:
        rs[i] = answers.view(results[i], f'relocated/{code:#x}/{data:#x}/{scr:#x}', lambda r: dict(
            r, qemu=dict(r['qemu'], rip=ref.hx(ref.num(r['qemu']['rip']) + code), gpr=moved(r['qemu']['gpr']), memory=mem(r['qemu']['memory']))))
    return q, rs

def run_case(p, offs, evs, read, mut):
    """Runs the program's instructions in order on the case's `Machine`: (fault or None, instruction index, fetch fault?,
    expected A/D per page: {va: (accessed or None (either), dirty)})."""
    m, rip = layout(p, mut), ref.num(p['rip'])
    fault, i, fetched = None, len(offs) - 1, False
    for k in range(len(offs) - 1):
        fault = m.fetch(rip + offs[k], offs[k + 1] - offs[k])
        if fault: i, fetched = k, True; break
        fault = first_fault(evs.get(k, []), m) if k in evs else None
        if fault: i = k; break
    code = set(pages(rip, offs[-1]))
    data = {pg for x in p['memory'] for pg in pages(ref.num(x['addr']), len(x['data']) // 2)}
    code_leaves = {m.leaf(pg) for pg in code}
    def bit(leaf, walked, mask): return leaf in walked or bool(m.e.get(leaf, 0) & mask)    # or set by an edit
    # Code leaves the fetches did not reach may be prefetched (A either way); data leaves are exact.
    ad = {pg: ((True if bit(leaf, m.a, 32) else None) if leaf in code_leaves else bit(leaf, m.a, 32), bit(leaf, m.d, 64))
          for pg in code | data for leaf in [m.leaf(pg)]}
    if fetched and fault[0] == 14: ad[fault[1] & ~(PAGE - 1)] = (False, False)
    return fault, i, fetched, ad

# The only programs the corpus is allowed to leave out, as (name, placement, reason): gen_i7's prefix-rule edges are raw
# `.byte` lines, whose accesses the model cannot read.
BYTE_LINES = 'raw .byte lines'
UNMODELLED = {('i7-edge-prefix-null', 'low', BYTE_LINES), ('i7-edge-prefix-fsgs', 'low', BYTE_LINES)}

def check_skips(names, skips, cells):
    """Stops the run when the programs left out (`skips`: (name, placement, reason)) differ from `UNMODELLED` over the
    input's program `names`, or a paging cell was dropped (`cells`): coverage must not shrink behind a printed line."""
    want = {u for u in UNMODELLED if u[0] in names}
    got = set(skips)
    if got != want or cells:
        raise SystemExit(f'coverage differs from the expected: newly skipped {sorted(got - want)}, no longer skipped '
                         f'{sorted(want - got)}, {len(cells)} paging cells without a QEMU prefix {cells[:5]}')

def expectations(programs, probe_specs, work, paging=True):
    import slice1_expected
    """Every case: (name, program, mutations, expected (vector, cr2, error) or None (runs to its end), offset of the
    faulting instruction (or the end), QEMU result there, kind, expected A/D). One QEMU batch: the prefix state at every
    instruction with a data access, the full run of every program, and the prefix at each probe."""
    jobs, plan = [], []     # plan: (program, offsets, {instruction: job index}, full-run job, corpus?)
    skips = []              # (program, placement, reason): checked against UNMODELLED
    every, probe_specs = programs + (paging_programs() if paging else []), list(probe_specs)
    assemble_all([p['asm'] for p in every if p.get('asm')] + [lines for _, _, lines, *_ in probe_specs])
    for p in every:
        if not p.get('asm'): skips.append((p['name'], '-', 'no asm')); continue
        code, offs = offsets(p['asm'])
        if code.hex() != p['code']: skips.append((p['name'], '-', 'asm does not assemble to the code')); continue
        at = {}
        for i, line in enumerate(p['asm']):
            if '[' in line or line.split()[0] in IMPLICIT_ACCESS: at[i] = len(jobs); jobs.append(dict(p, prefix=offs[i]))
        plan.append((p, offs, at, len(jobs), not p.get('relocatable')))
        jobs.append(dict(p))
    probing = []
    for name, regs, lines, k, mut in probe_specs:
        rip = mut.get('rip', gen.CODE)
        p, (_, offs) = probe_program(name, regs, lines, rip), offsets(lines)
        p.update({b: hex(mut[b]) for b in ('fsbase', 'gsbase') if b in mut})      # I7: the segment bases
        p.update({b: mut[b] for b in ('cpu', 'sse') if b in mut})                  # QEMU's CPU model, CR4.OSFXSR
        for i, ann in mut.get('insns', {}).items(): p['insns'][i] = ann           # annotations gen_i1 cannot derive
        mut = {m: v for m, v in mut.items() if m not in ('fsbase', 'gsbase', 'cpu', 'sse', 'insns')}
        if k is None:       # fetch probe: the first instruction with a byte in a not-present page
            k = next(i for i in range(len(lines)) if layout(p, mut).fetch(rip + offs[i], offs[i + 1] - offs[i]))
        probing.append((p, offs, k, {m: v for m, v in mut.items() if m != 'rip'}, len(jobs)))
        # Outside QEMU's program window the (position-independent) code runs at the same page offset in it.
        here = rip if rip + offs[-1] <= 0x3_0000_0000 else gen.CODE + (rip & (PAGE - 1))
        jobs.append(dict(p, rip=hex(here)) if mut.get('nofault') else dict(p, prefix=offs[k], rip=hex(here)))
    results, _ = ref.run_programs(jobs, work, ref_qemu())
    cases, counters, skipped = [], {}, []
    def take(key, items, n):
        """The next `n` of `items`, cycling (one rotation per program kind and target, so every cell recurs)."""
        c = counters.get(key, 0); counters[key] = c + n
        return [items[(c + j) % len(items)] for j in range(n)]
    for p, offs, at, full, corpus in plan:
        mine = [*at.values(), full]
        placements = [('low', (p, results))] if corpus else [(w, relocate(p, results, mine, *d)) for w, d in PLACEMENTS]
        for where, (q, rs) in placements:
            rip = ref.num(q['rip'])
            if not corpus:      # the access-form programs' states: written from the program (tests/lib/slice1_expected.py)
                rs = list(rs)
                for i, j in [*at.items(), (len(q['asm']), full)]:
                    st_ = slice1_expected.program_state(q, i, rip + offs[i])
                    if st_ is not None: rs[j] = st_
            # A corpus program with raw `.byte` lines (e.g. gen_i7's prefix-rule edges): the model cannot read their accesses.
            if any(l.startswith('.byte') for l in q['asm']): skips.append((q['name'], where, BYTE_LINES)); continue
            try: evs = {i: reference_events(rs[j], q['asm'][i], bases(q), rip + offs[i + 1]) for i, j in at.items()}
            except Unsupported as e: skips.append((q['name'], where, str(e))); continue
            def case(name, mut):
                f, i, fetched, ad = run_case(q, offs, evs, None, mut)
                if not f: r = rs[full]
                elif i in at: r = rs[at[i]]
                elif i == 0: r = initial_result(q)
                else: skipped.append(f"{q['name']}@{where}/{name}"); return     # no QEMU prefix there (a fetch fault mid-program)
                kind = describe(q['asm'][i], [] if fetched else evs.get(i, []), f, fetched) if f else 'runs to its end'
                cases.append((f"{q['name']}@{where}/{name}", q, mut, f, offs[i], r, kind, ad))
            code_pages = set(pages(rip, offs[-1]))
            touched = sorted({pg for es in evs.values() for e in es if e[0] == 'access'
                              for pg in (e[1] & ~(PAGE - 1), (e[1] + e[2] - 1) & ~(PAGE - 1))} - code_pages - {q.get('scratch')})
            if corpus:          # the slice-1 page mutations: leaf P or R/W of each touched page, user mode
                for page in touched:
                    for mode in ('unmap', 'readonly'):
                        mut = {mode: [page]}
                        f, i, fetched, ad = run_case(q, offs, evs, None, mut)
                        if f: cases.append((f"{q['name']}@{where}/{mode}-{page:#x}", q, mut, f, offs[i], rs[at[i]], describe(q['asm'][i], evs[i], f), ad))
            if not paging: continue
            n = 2 if corpus else 6
            for page in touched:
                if page in data_pages(q):     # the access forms: every control x mutation of the leaf, then a rotation of the rest
                    for v in ([] if corpus else LEAF_VARIANTS) + take(('data', corpus, where), DATA_VARIANTS if corpus else UPPER_VARIANTS, n):
                        case(*cell(v, page, code_pages, take('memtype', MEMTYPES, 1)[0]))
            for v in take(('code', corpus, where), CODE_VARIANTS, n + 1): case(*cell(v, min(code_pages), code_pages, take('memtype', MEMTYPES, 1)[0]))
    for p, offs, k, mut, j in probing:
        rip, r = ref.num(p['rip']), results[j]
        at_rip = lambda r, a: dict(r, qemu=dict(r['qemu'], rip=ref.hx(a)))      # QEMU ran it at `here`: the case's RIP
        # The prefix state: written from the probe where its prefix is a known prelude (tests/lib/slice1_expected.py), else
        # QEMU's answer at the case's RIP.
        r = None if mut.get('nofault') else slice1_expected.prefix(p, p['asm'], k, rip + offs[k])
        if r is None: r = answers.view(results[j], f'rip/{rip + offs[k]:#x}', lambda r: at_rip(r, rip + offs[k]))
        m = layout(p, mut)
        fetched = m.fetch(rip + offs[k], offs[k + 1] - offs[k])
        try: evs = reference_events(r, p['asm'][k], bases(p), rip + offs[k + 1])
        except Unsupported:     # a straddling branch: its fetch fault or the QEMU full run is the reference
            if not mut.get('straddle'): raise
            evs = []
        if mut.get('atomic') or mut.get('refused'):
            cases.append((p['name'], p, mut, None, offs[k], r, ATOMIC if mut.get('atomic') else REFUSED, None)); continue
        if mut.get('nofault'):      # the full run: the program reaches its end
            if first_fault(evs, m): raise ValueError(f"{p['name']}: a no-fault probe faults in the model")
            r = answers.view(results[j], f'rip/{rip + offs[-1]:#x}', lambda r: at_rip(r, rip + offs[-1]))
            if mut.get('zf_only'): r = answers.view(r, 'mask/0x40', lambda r: dict(r, rflags_compare_mask=ref.hx(0x40)))
            cases.append((p['name'], p, {}, None, offs[-1], r, 'runs to its end', None)); continue
        f = fetched or mut.get('expect') or first_fault(evs, m)
        if not f: raise ValueError(f"{p['name']}: the probe does not fault")
        cases.append((p['name'], p, mut, f, offs[k], r, describe(p['asm'][k], [] if fetched else evs, f, bool(fetched)), None))
    check_skips({p['name'] for p in every}, skips, skipped)
    return cases

def access_cells(cases):
    """{access-form program: number of cells faulting at its own access instruction (not at a fetch)}; every program
    needs at least one."""
    out = {p['name']: 0 for p in paging_programs()}
    access = {p['name']: offsets(p['asm'])[1][p['access']] for p in paging_programs()}
    for c in cases:
        n = c[1]['name']
        if n in out and c[3] and c[4] == access[n] and 'fetch' not in c[6]: out[n] += 1
    missing = [n for n, k in out.items() if not k]
    if missing: raise SystemExit(f'access-form programs that never fault at their own access: {missing}')
    return out

def data_pages(p): return {pg for m in p['memory'] for pg in pages(ref.num(m['addr']), len(m['data']) // 2)}

def initial_result(p):
    """The program's initial state as a reference result (a fetch fault at its first instruction)."""
    return {'name': p['name'], 'qemu': {'gpr': p['gpr'], 'rip': p['rip'], 'rflags': p['rflags'], 'memory': p['memory']},
            'rflags_compare_mask': ref.hx(ref.flags.ARITH)}

def ref_qemu():
    import os
    raw = RAW_ROOT
    return raw / 'reference-slice1-20261026-01' / 'pin' / 'qemu-x86_64-static'
