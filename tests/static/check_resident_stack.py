#!/usr/bin/env python3
"""Resident stack bound (contract 62) and ERET-path audit (what contract 61 still covers) of the runtime binary.

    python3 tests/static/check_resident_stack.py [--profile] [RUNTIME]

--profile: RUNTIME is the EL0 sampler's resident (`--features perf,profile`), whose resume_exception also stores CNTVCT to
Head::resume_time before `mov sp` (refused in any other build).

RUNTIME defaults to target/aarch64-unknown-none/release/natemu-runtime (build it first). Disassembles it with
`objdump -d -C` and fails (exit 1) on any violation of:

Stack. Every resident entry starts on a known stack. The gates (exception vectors, which take generated code's `svc`
entries too, and the IRQ gate) start on SP_EL1 at EXCEPTION_STACK_TOP: the only way back to generated code,
`resume_exception`, resets SP_EL1 to that top before its ERET (checked below), and generated code runs at EL0 (on
SP_EL0, pointing at an EL1-only page: it never uses SP). The boot path (`_start`) runs at EL1t on SP_EL0 from STACK_TOP
until its first block entry. The dispatcher (`dispatch_template`, copied into the code area and run there by generated
code at EL0) has a budget of 0 bytes: it may not touch SP at all,
nor load a literal (its miss is an `svc`). A function's frame is the sum of every SP decrement
in it (`sub sp, sp, #N` with or without `lsl #12`, pre-indexed `[sp, #-N]!`), whether or not one path takes them all; its depth is its frame plus
its deepest callee (`bl`, or a branch to another function's start: a tail call, counted at the full frame). Refused:
recursion, an indirect call or branch in reachable code not listed in INDIRECT, an SP write that is neither a constant
adjustment nor a declared stack switch (STACK_SWITCHES, literal source checked), a branch into the middle of another
function. The gate bound must fit the exception stack's reservation with a headroom of 25% or 4 KiB, whichever is larger (`headroom`). One nested gate entry (a fault inside the
resident; the resident runs with interrupts masked, so no IRQ enters it) ends in a halt before any other work:
`returned` sees an SPSR from EL1 and halts (`resident_fault` → `unknown_abort`). That halting path is declared in NESTED from
the source (which calls each function makes before it halts), not derived from the binary; the checker only confirms
the declared calls exist and sums their depths. The gate bound plus that path must fit too, and the boot path its reservation, with the same headroom.

ERET path. The only ERET is resume_exception's last instruction, restoring every GPR, Q register, FPCR, FPSR and SP_EL0
from the frame at the NativeFrame offsets (x16, the base, last) with ELR/SPSR from x1/x2 and SP_EL1 reset to its top,
after U6's `synced` stamp (CNTVCT stored through `Control::synced_ptr`, in the vCPU's lookup area, in x9-x11 only, and
completed by `dsb ish` when the word held all ones; both skips land on `mov x16, x0`);
only ERET_CALLERS branch to it (or to enter_allocated). Each gate saves the full native state in that layout before any
scratch use and calls `finish` with its kind; the vectors are 16 branches at 128-byte spacing, the tenth (lower EL
AArch64, IRQ: generated code runs at EL0) to the IRQ gate, the others to the capture gate (lower EL synchronous: generated
code's entries; the rest: the resident's own faults, which `returned` halts on).

Stack tops and reservations are read from the abi and host sources, so a layout change cannot pass silently."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import bisect, pathlib, re, subprocess, sys

ROOT = pathlib.Path(__file__).resolve().parents[2]
DEFAULT = ROOT / 'target/aarch64-unknown-none/release/natemu-runtime'

GATES = ('vectors',)
SAVES = {'exception_capture': 1, 'irq_gate': 3}  # gate -> `finish` kind
NO_STACK = ('dispatch_template',)                 # run by generated code (EL0) with a 0-byte budget
BOOT = '_start'
# Indirect branches allowed in reachable code: (function, instruction) -> functions it reaches.
INDIRECT = {('_start', 'br x9'): ['private_start'],      # boot: to the linked address of the next label
            ('natemu_abi::fptrap::exec', 'blr x8'): []}  # AFP accurate chunk 6b: into a slot of the FP instruction table (`insn; ret`: a leaf)
# Stack switches: function -> {(instruction, literal source)}. `msr spsel, #1` selects SP_EL1, at its top whenever
# generated code runs.
STACK_SWITCHES = {'private_start': {('mov sp, x9', 'EXCEPTION_STACK_TOP'), ('msr spsel, #0x0', None)},
                  'resume_exception': {('mov sp, x9', 'EXCEPTION_STACK_TOP')},
                  'enter_allocated': {('msr spsel, #0x1', None)}}
R = 'natemu_runtime::execution::'
# A spurious IRQ or sample returns through resume_interrupted. An ordinary doorbell resumes from the captured
# frame in its resume closure; a fallback or scheduled test step uses step_from_frame.
ERET_CALLERS = {'enter_allocated', R + 'try_enter', R + 'resume', R + 'resume_interrupted',
                R + 'doorbell::{closure#2}', R + 'step_from_frame', R + 'miss_fast', R + 'guard_miss_fast',
                R + 'link_fast', R + 'sys_fast', R + 'promote_fast'}
# A nested gate entry's path to its halt: the gate's chain, then the calls its last function makes before halting.
NESTED = {'exception_capture': (['finish', R + 'returned', R + 'resident_fault'], [R + 'load', R + 'halt'])}
# Declared shared bodies: a branch from the function into the target's body past its prologue, after an identical
# prologue of its own: counts the target's depth without its frame.
SHARED_BODIES = set()
PROFILE_RESUME_TIME = ['mrs x10, cntvct_el0', 'ldr x9, LIT', 'str x10, [x9]']
# U6 (docs/restructure/u6-guard.md section 5): `synced[v]` stamped with CNTVCT before the ERET, through the pointer at
# `Control::synced_ptr` (0: not yet set, skipped); a word that held all ones is completed by `dsb ish`. x9-x11 and NZCV only.
SYNCED_STAMP = ['ldr x9, LIT', 'ldr x9, [x9]', 'cbz x9, SKIP', 'ldr x11, [x9]', 'mrs x10, cntvct_el0', 'str x10, [x9]',
                'cmn x11, #0x1', 'b.ne SKIP', 'dsb ish']
CALL_LIKE = re.compile(r'^(bl|b|b\.\w+|cbn?z|tbn?z)$')


def headroom(reserve):
    """The margin a stack bound must keep: 25% of its reserve or 4 KiB, whichever is larger (state records grow, and every
    frame copying one grows with them)."""
    return max(reserve // 4, 4096)


def constants(root=ROOT):
    """{STACK_TOP, EXCEPTION_STACK_TOP} addresses, and the exception and boot stack reservations, from the abi and host
    sources."""
    num = lambda s: int(s.replace('_', ''), 0)
    lib = (root / 'crates/abi/src/lib.rs').read_text()
    private = num(re.search(r'pub const PRIVATE: u64 = (0x[0-9a-f_]+);', lib)[1])
    tops = {n: private + num(re.search(rf'pub const {n}: u64 = PRIVATE \+ (0x[0-9a-f_]+);', lib)[1])
            for n in ('STACK_TOP', 'EXCEPTION_STACK_TOP')}
    abi = (root / 'crates/abi/src/execution.rs').read_text()
    host = (root / 'crates/host/src/execution.rs').read_text()
    # Whitespace-tolerant: rustfmt may split a call over several lines.
    exc = re.search(r'own\(\s*\(EXCEPTION_STACK_TOP - PRIVATE\) as usize - (0x[0-9a-f_]+),\s*(0x[0-9a-f_]+),?\s*\)', host)
    boot = re.search(r'own\(\s*\(STACK_TOP - PRIVATE\) as usize - exec::STACK_BYTES,\s*exec::STACK_BYTES,?\s*\)', host)
    stack = re.search(r'pub const STACK_BYTES: usize = (0x[0-9a-f_]+);', abi)
    if not (exc and boot and stack and exc[1] == exc[2]):
        raise SystemExit('stack reservations not found in the host/abi sources: update check_resident_stack.py')
    # The EL0 sampler's Head::resume_time (profile builds): the lookup area (LOOKUP_VA to the next area's VA) and the
    # field's offset in the head (its u64 fields in order).
    vas = {m[1]: private + num(m[2]) for m in re.finditer(r'pub const (\w+_VA): u64 = PRIVATE \+ (0x[0-9a-f_]+);', abi)}
    head = re.search(r'pub struct Head \{(.*?)\n\}', (root / 'crates/abi/src/sample.rs').read_text(), re.S)
    fields = re.findall(r'pub (\w+): u64,', head[1]) if head else []
    if 'LOOKUP_VA' not in vas or 'resume_time' not in fields or len(fields) != len(re.findall(r'pub \w+: ', head[1])):
        raise SystemExit('the lookup area or Head::resume_time not found in the abi sources: update check_resident_stack.py')
    lo = vas['LOOKUP_VA']
    tops['LOOKUP'] = (lo, min(v for v in vas.values() if v > lo))
    tops['HEAD_RESUME_TIME'] = 8 * fields.index('resume_time')
    return tops, num(exc[1]), num(stack[1])


def parse(text):
    """Functions (name -> [(address, normalized instruction)]) and literal words (address -> 32-bit value) of an
    `objdump -d -C --no-show-raw-insn` listing; names drop LLVM's ` (.llvm.N)` suffix."""
    funcs, words, current = {}, {}, None
    for line in text.splitlines():
        if m := re.match(r'^([0-9a-f]+) <(.+)>:$', line):
            # Two codegen units may each keep a copy of one function (one of them with the suffix): later copies of a
            # name are keyed `name #2`, ... so each is analysed at its own address.
            name, k = re.sub(r' \(\.llvm\.\d+\)$', '', m[2]), 1
            while funcs.get(key := name if k == 1 else f'{name} #{k}'):
                k += 1
            current = funcs.setdefault(key, [])
        elif m := re.match(r'^\s*([0-9a-f]+):\s+(?:[0-9a-f]{2} ){4}\s*\.word\s+(0x[0-9a-f]+)', line):
            words[int(m[1], 16)] = int(m[2], 16)
        elif (m := re.match(r'^\s*([0-9a-f]+):\s+(\S+)(?:\s+([^/]*?))?\s*(?://.*)?$', line)) and current is not None:
            current.append((int(m[1], 16), f'{m[2].lower()} {(m[3] or "").lower()}'.strip()))
    return funcs, words


def literal(words, insns, i):
    """The 64-bit literal the `ldr x9, ADDR` just before instruction i loads (None without one)."""
    m = re.match(r'ldr x9, 0x([0-9a-f]+) <', insns[i - 1][1]) if i else None
    return m and words.get(int(m[1], 16), 0) | words.get(int(m[1], 16) + 4, 0) << 32


def analyse(funcs, words, tops):
    """Per function: (frame bytes, callees, problems found in it)."""
    starts = sorted((insns[0][0], name) for name, insns in funcs.items() if insns)
    def owner(address):
        i = bisect.bisect_right([a for a, _ in starts], address) - 1
        return starts[i] if i >= 0 else (None, None)
    info = {}
    for name, insns in funcs.items():
        frame, callees, problems = 0, set(), []
        for i, (addr, ins) in enumerate(insns):
            op, _, rest = ins.partition(' ')
            at = f'{name}+{addr - insns[0][0]:#x}'
            if m := re.search(r'\[sp, #-(0x[0-9a-f]+)\]!', ins):
                frame += int(m[1], 16)
            elif m := re.fullmatch(r'sub sp, sp, #(0x[0-9a-f]+)(, lsl #12)?', ins):
                frame += int(m[1], 16) << (12 if m[2] else 0)                # a frame of 4 KiB or more takes two (and a probe)
            elif re.fullmatch(r'add sp, (sp|x29), #0x[0-9a-f]+(, lsl #12)?', ins):
                pass                                                     # a release
            elif re.match(r'(sp|wsp)\b', rest) and not op.startswith(('st', 'ld', 'cmp', 'cmn')) \
                    or op == 'msr' and rest.startswith('spsel'):
                lit = literal(words, insns, i) if op == 'mov' else None
                source = next((n for n, v in tops.items() if v == lit), None)
                if (ins, source) not in STACK_SWITCHES.get(name, ()):
                    problems.append(f'{at}: stack write `{ins}` is not a declared switch')
            if op in ('blr', 'br'):
                if (name, ins) in INDIRECT:
                    callees.update(INDIRECT[name, ins])
                else:
                    problems.append(f'{at}: unaccounted indirect branch `{ins}`')
            elif CALL_LIKE.match(op) and (m := re.search(r'0x([0-9a-f]+) <', rest)):
                start, target = owner(int(m[1], 16))
                if target == name:
                    if op == 'bl':
                        callees.add(target)
                elif start == int(m[1], 16):
                    callees.add(target)
                elif (v := re.fullmatch(r'__CortexA53843419_([0-9A-Fa-f]+)', name)) and int(m[1], 16) == int(v[1], 16) + 4 \
                        and owner(int(v[1], 16))[1] == target \
                        and any(a == int(v[1], 16) and re.fullmatch(rf'b 0x{insns[0][0]:x} <.*>', i) for a, i in funcs[target]):
                    pass                    # lld's erratum-843419 veneer resumes after the instruction it displaced, in the
                                            # function whose `b` at that address enters it
                elif (name, target) in SHARED_BODIES:
                    callees.add((target, 'body'))
                else:
                    problems.append(f'{at}: branch into the middle of {target}')
        info[name] = (frame, callees, problems)
    return info


def depth(info, entry):
    """(deepest stack bytes from `entry`, the path as [(function, frame)], problems: recursion, unknown callees and
    every reachable function's own problems)."""
    memo, problems, active = {}, [], []
    def walk(f):
        if isinstance(f, tuple):                                    # a shared body: the target without its frame
            d, path = walk(f[0])
            return d - info[f[0]][0], path[1:]
        if f in active:
            problems.append('recursion: ' + ' -> '.join(map(short, active[active.index(f):] + [f])))
            return 0, []
        if f not in info:
            problems.append(f'unknown function {f}')
            return 0, []
        if f not in memo:
            frame, callees, own = info[f]
            problems.extend(own)
            active.append(f)
            best = max((walk(c) for c in sorted(callees, key=str)), default=(0, []), key=lambda r: r[0])
            active.pop()
            memo[f] = frame + best[0], [(f, frame)] + best[1]
        return memo[f]
    d, path = walk(entry)
    return d, path, sorted(set(problems))


def short(name):
    """The last two path segments of a demangled name, generics dropped."""
    s = name
    while (t := re.sub(r'<[^<>]*>', '', s)) != s:
        s = t
    return '::'.join([x for x in s.split('::') if x][-2:]) or name


def render(path):
    return ' -> '.join(f'{short(f)} {frame}' for f, frame in path)


def nested(info, gate):
    """(bytes, problems) of a nested entry through `gate` to its halt (NESTED)."""
    chain, before_halt = NESTED[gate]
    problems, total, prev = [], info[gate][0] if gate in info else 0, gate
    for f in chain:
        if f not in info or f not in info[prev][1]:
            return 0, [f'nested path: {short(prev)} does not call {short(f)}']
        total, prev = total + info[f][0], f
    worst = 0
    for f in before_halt:
        if f not in info[prev][1]:
            return 0, [f'nested path: {short(prev)} does not call {short(f)}']
        d, _, p = depth(info, f)
        worst, problems = max(worst, d), problems + p
    return total + worst, problems


def skip_targets(name, body, lands):
    """Each conditional skip in `body` ([(address, instruction)]) branches exactly to the instruction `lands` names for its
    normalized form (`cbz x3, SKIP` -> the first such instruction after it): the one right after what it skips. The
    sequence checks see a skip's target only as SKIP, which would accept any."""
    problems, insns = [], [i for _, i in body]
    for k, (addr, ins) in enumerate(body):
        m = re.match(r'(cbz|tbz|b\.ne) .*?0x([0-9a-f]+) <', ins)
        if not m: continue
        form = re.sub(r' 0x[0-9a-f]+ <.*>$', ' SKIP', ins)
        if form not in lands or lands[form] not in insns[k:]:
            problems.append(f'{name}+{addr - body[0][0]:#x}: undeclared conditional skip `{ins}`'); continue
        want = body[insns.index(lands[form], k)][0]
        if int(m[2], 16) != want:
            problems.append(f'{name}+{addr - body[0][0]:#x}: `{form}` branches to {int(m[2], 16):#x}, not {want:#x} (right after what it skips)')
    return problems


def eret_problems(funcs, words, tops, profile=False):
    """The ERET path, the gates' save sequences and the vectors, instruction by instruction. `profile`: the EL0 sampler's
    resident, whose resume-time store is allowed (and required to store to `Head::resume_time`)."""
    problems = []
    erets = [(n, a) for n, insns in funcs.items() for a, i in insns if i == 'eret']
    body = funcs.get('resume_exception', [])
    if len(erets) != 1 or not body or erets[0] != ('resume_exception', body[-1][0]):
        problems.append(f'ERET sites {[(short(n), hex(a)) for n, a in erets]}: want only resume_exception\'s last')
    o = lambda n: f'#{n:#x}'
    # X2: first, x3 != 0 sets SCTLR_EL1.A (x86 alignment checking for the code entered).
    want = (['cbz x3, SKIP', 'mrs x9, sctlr_el1', 'orr x9, x9, #0x2', 'msr sctlr_el1, x9', 'isb',
             'msr elr_el1, x1', 'msr spsr_el1, x2'] + SYNCED_STAMP + ['mov x16, x0', 'ldr x9, [x16, #0xf8]', 'msr sp_el0, x9',
             'ldr x9, LIT', 'mov sp, x9', 'ldr x9, [x16, #0x308]', 'msr fpcr, x9', 'ldr x9, [x16, #0x310]',
             'msr fpsr, x9'] + [f'ldp q{2 * i}, q{2 * i + 1}, [x16, {o(256 + 32 * i)}]' for i in range(16)] +
            [f'ldp x{r}, x{r + 1}, [x16{", " + o(8 * r) if r else ""}]' for r in range(0, 16, 2)] + ['ldr x17, [x16, #0x88]'] +
            [f'ldp x{r}, x{r + 1}, [x16, {o(8 * r)}]' for r in range(18, 30, 2)] +
            ['ldr x30, [x16, #0xf0]', 'ldr x16, [x16, #0x80]', 'eret'])    # (trip-cost plan step 1.1: pairs, x16 the base last)
    skip = lambda n, i: re.sub(rf' 0x[0-9a-f]+ <{n}\+0x[0-9a-f]+>$', ' SKIP', i) if re.match(r'(cbz|tbz|b\.ne) ', i) else i
    got = [skip('resume_exception', re.sub(r'^ldr x9, 0x[0-9a-f]+ <.*', 'ldr x9, LIT', i)) for _, i in body]
    # The EL0 sampler's resident (`profile` feature): CNTVCT stored to `Head::resume_time` after the SPSR, before `mov sp`,
    # in x9 and x10 only (both loaded from the frame below). Only this exact store is allowed there, only in a `profile`
    # build (--profile), and only to Head::resume_time: in the vCPU's lookup area, at its offset in the study part's
    # first page (the study part is page-aligned; its exact offset is a chain of struct sizes the sources do not spell).
    synced_literal, sp_literal = 8, 11 + len(SYNCED_STAMP)
    if profile:
        if got[7:10] != PROFILE_RESUME_TIME:
            problems.append(f'resume_exception: no resume-time store after the SPSR ({got[7:10]}), want {PROFILE_RESUME_TIME}')
        else:
            at, (lo, hi), off = literal(words, body, 9), tops['LOOKUP'], tops['HEAD_RESUME_TIME']
            if at is None or not lo <= at < hi or (at - lo) % 4096 != off:
                problems.append(f'resume_exception: the resume-time store goes to {at and hex(at)}, not Head::resume_time '
                                f'(lookup area {lo:#x}-{hi:#x}, page offset {off:#x})')
            got = got[:7] + got[10:]; body = body[:7] + body[10:]
    if got != want:
        diff = next((f'#{k}: `{g}`, want `{w}`' for k, (g, w) in enumerate(zip(got, want)) if g != w),
                    f'{len(got)} instructions, want {len(want)}')
        problems.append(f'resume_exception restore sequence differs: {diff}')
    else:
        # X2's alignment skip lands on the ELR write, right after the SCTLR_EL1.A set it skips.
        problems += skip_targets('resume_exception', body, {'cbz x3, SKIP': 'msr elr_el1, x1', 'cbz x9, SKIP': 'mov x16, x0',
                                                            'b.ne SKIP': 'mov x16, x0'})
        at, (lo, hi) = literal(words, body, synced_literal), tops['LOOKUP']
        if at is None or not lo <= at < hi or at % 8:
            problems.append(f'resume_exception: the synced stamp\'s pointer is read from {at and hex(at)}, not Control::synced_ptr '
                            f'(lookup area {lo:#x}-{hi:#x})')
        if literal(words, body, sp_literal) != tops['EXCEPTION_STACK_TOP']:
            problems.append('resume_exception does not reset SP_EL1 to EXCEPTION_STACK_TOP')
    callers = {n for n, insns in funcs.items() for _, i in insns
               if re.match(r'bl? 0x[0-9a-f]+ <(resume_exception|enter_allocated)>$', i)} - {'resume_exception'}
    if callers != ERET_CALLERS:
        problems.append(f'branches to the ERET path from {sorted(map(short, callers))}, '
                        f'want {sorted(map(short, ERET_CALLERS))}')
    saves = ([f'stp x{2 * i}, x{2 * i + 1}, [sp{", " + o(16 * i) if i else ""}]' for i in range(15)] +
             ['str x30, [sp, #0xf0]'] + [f'stp q{2 * i}, q{2 * i + 1}, [sp, {o(256 + 32 * i)}]' for i in range(16)] +
             ['mrs x9, fpcr', 'str x9, [sp, #0x308]', 'msr fpcr, xzr', 'mrs x9, fpsr', 'str x9, [sp, #0x310]', 'str xzr, [sp, #0x318]'] +  # (I5a: FPCR cleared)
             ['mrs x9, sctlr_el1', 'tbz w9, #0x1, SKIP', 'and x9, x9, #0xfffffffffffffffd', 'msr sctlr_el1, x9', 'isb'])  # (X2: SCTLR_EL1.A off)
    for gate, kind in SAVES.items():
        # Both gates are exception entries (on SP_EL1): NZCV from SPSR.
        flags = ['mrs x9, spsr_el1', 'and x9, x9, #0xf0000000']
        want = (['sub sp, sp, #0x320'] + saves + ['mrs x9, sp_el0', 'str x9, [sp, #0xf8]'] + flags +
                ['str x9, [sp, #0x300]', 'mrs x2, esr_el1', 'mrs x3, far_el1', 'mrs x4, elr_el1',   # (step 1.2: for `finish`)
                 'mov x0, sp', f'mov x1, #{kind:#x}', 'bl FINISH', 'b SELF'])
        got = [re.sub(r'^bl 0x[0-9a-f]+ <finish>$', 'bl FINISH',
                      re.sub(rf'^b 0x[0-9a-f]+ <{gate}\+0x[0-9a-f]+>$', 'b SELF', skip(gate, i))) for _, i in funcs.get(gate, [])]
        if got[:len(want)] != want or any(i != 'nop' for i in got[len(want):]):
            problems.append(f'{gate} save sequence differs from the declared gate shape')
        else:
            # X2's skip lands on the SP_EL0 save, right after the SCTLR_EL1.A clear it skips.
            problems += skip_targets(gate, funcs[gate], {'tbz w9, #0x1, SKIP': 'mrs x9, sp_el0'})
    vec = funcs.get('vectors', [])
    branches = [(a - vec[0][0], i) for a, i in vec if i != 'nop'] if vec else []
    target = lambda k: 'irq_gate' if k == 9 else 'exception_capture'
    if [a for a, _ in branches] != [128 * k for k in range(16)] or \
            any(not re.fullmatch(rf'b 0x[0-9a-f]+ <{target(k)}>', i) for k, (_, i) in enumerate(branches)):
        problems.append('vectors are not 16 branches at 128-byte spacing, the tenth (lower EL IRQ) to irq_gate, the others to exception_capture')
    return problems


def check(text, root=ROOT, profile=False):
    """(report lines, problems) for an `objdump -d -C --no-show-raw-insn` listing of the runtime."""
    tops, reserve, boot_reserve = constants(root)
    funcs, words = parse(text)
    info = analyse(funcs, words, tops)
    lines, problems, worst = [], [], 0
    for gate in GATES:
        d, path, p = depth(info, gate)
        problems, worst = problems + p, max(worst, d)
        lines.append(f'{gate}: {d} bytes: {render(path)}')
    nest = 0
    for gate in NESTED:
        d, p = nested(info, gate)
        problems, nest = problems + p, max(nest, d)
    lines.append(f'gate bound {worst} of {reserve} bytes (SP_EL1); with one nested entry to its halt {worst + nest}')
    if worst + nest > reserve - headroom(reserve):
        problems.append(f'exception stack: {worst} + nested {nest} leaves less than {headroom(reserve)} bytes of the reserve {reserve}')
    d, path, p = depth(info, BOOT)
    problems += p
    lines.append(f'boot: {d} of {boot_reserve} bytes (SP_EL0): {render(path)}')
    if d > boot_reserve - headroom(boot_reserve):
        problems.append(f'boot stack: {d} leaves less than {headroom(boot_reserve)} bytes of the reserve {boot_reserve}')
    for entry in NO_STACK:
        uses = [i for _, i in funcs.get(entry, []) if re.search(r'\bsp\b', i) or re.match(r'ldr\w* \w+, 0x', i)]
        lines.append(f'{entry}: {len(uses)} SP uses or literal loads, budget 0 (SP_EL0)')
        if uses or entry not in funcs:
            problems.append(f'{entry}: uses the stack or a literal ({uses}) or is missing; its budget is 0')
    problems += eret_problems(funcs, words, tops, profile)
    return lines, list(dict.fromkeys(problems))


def main():
    args = sys.argv[1:]
    profile = '--profile' in args            # the EL0 sampler's resident (`--features perf,profile`)
    args = [a for a in args if a != '--profile']
    runtime = pathlib.Path(args[0]) if args else DEFAULT
    text = subprocess.run(['objdump', '-d', '-C', '--no-show-raw-insn', str(runtime)], check=True,
                          capture_output=True, text=True).stdout
    lines, problems = check(text, profile=profile)
    print('\n'.join(lines + [f'FAIL {p}' for p in problems] + ['ok' if not problems else f'{len(problems)} problem(s)']))
    return 1 if problems else 0


if __name__ == '__main__':
    testenv.require_framework(__file__)
    sys.exit(main())
