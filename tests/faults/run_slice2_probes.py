#!/usr/bin/env python3
"""Loop probes for the slice-2 code cache (S2b): looping programs run in the VM against pinned QEMU, with the cache's counters.

Each probe is a structured program: plain instructions, counted loops (`mov r32, N; L: body; dec r32; jnz L`, nestable) and
leaf calls (`call F` ... `F: body; ret`). Two forms are generated mechanically from the same structure:

* the looping form, assembled by clang and run in the VM (`natemu-host RUNTIME run-program`);
* its unrolling, a straight-line program with the same effects on GPRs, flags and memory: each loop becomes its trip count
  of copies of `body; dec r32` (`jnz` writes no state), each `call F` becomes `push RETURN` (the looping form's return
  address), F's body, and `lea rsp, [rsp + 8]` (`ret` writes no flags). tests/faults/slice2_expected.py interprets it (its
  instructions' SDM semantics; equal to pinned QEMU's run of it, which decided these before).

The VM's final GPRs, masked RFLAGS and memory must equal the interpreted state, and it must stop at the looping form's end. Counters:
without a flush (only the one requested when the driver writes guest RAM), host translation requests must equal the
distinct block RIPs (every block is compiled once and then found in the VM); the smallest store (one region,
one chunk of code and of records, 64 lookup slots) must flush repeatedly and still match; a cache smaller than that is refused. Linking (S2c): a
hot loop at N and 2N iterations makes the same resident entries, and a forged literal exit (its RIP move no longer
builds its link point's target) is refused at the reply (`bad_reply`, E2; the linker's own check stays behind it); every run self-checks its link points (the driver). A non-terminating loop must be stopped by the watchdog. Run-time tamper checks
(driver `--tamper`, `--tamper-after`): a link point reported outside its block is refused (`bad_reply`); a corrupted linked
word (a trampoline's or an `svc` word's link made `b .+4`) is refused by the host's self-check after the run
(`links_check`), as is a split block's probing stub's `adr`, re-pointed at its hot copy, aimed one word further
(split-check plan step A; the same loop untampered passes the check). Self-modifying code (S2e): stores into the running block (next instruction, an already executed one in a
loop, page-crossing), into another block's page, data on a loop's own code page, and FEX's upstream SelfModifyingCode tests
must reach their end with QEMU's state (QEMU runs the self-modifying program itself). Nothing is keyed by probe name."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import json, pathlib, random, subprocess, sys

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / 'tools')); sys.path.insert(0, str(ROOT / 'tools' / 'reference'))
import ref, answers  # noqa: E402
from loop_programs import CODE, DATA, STACK, build


def alu_body(seed, n):
    """`n` straight-line ALU instructions on scratch registers (never rcx/rsp/rsi), deterministic per seed."""
    rng, regs, out = random.Random(seed), ['rax', 'rdx', 'rbx', 'rdi', 'r8', 'r9', 'r10', 'r11'], []
    for _ in range(n):
        a, b = rng.choice(regs), rng.choice(regs)
        out.append(rng.choice([f'add {a}, {b}', f'xor {a}, {b}', f'sub {a}, {rng.randrange(1, 1 << 20)}',
                               f'imul {a}, {b}', f'rol {a}, {rng.randrange(1, 63)}', f'lea {a}, [{a} + {b}*2 + 7]']))
    return out


def add_chain(count, trips, rax=0, step=977, load=None):
    """`count` distinct `add rax, imm32` (immediates `step` apart; with `step=0` all equal; with `load`, `count` equal
    `add rax, [rsi]` of the qword 0x10000 at address `load`) in a counted loop of `trips` (straight-line for
    `trips=None`), and the state they leave, derived from x86 semantics (ADD, DEC; SDM vol. 2) because the QEMU
    reference cannot run programs this long: (looping program description, expected result in ref.py's format, end RIP)."""
    step = 0 if load else step
    imms = [0x10000 + step * i for i in range(count)]
    same = 'add rax, [rsi]' if load else 'add rax, 0x10000'
    lines = [f'.rept {count}', same, '.endr'] if step == 0 else [f'add rax, {v:#x}' for v in imms]
    lines = [f'mov ecx, {trips}', '1:'] + lines + ['dec ecx', 'jnz 1b'] if trips else lines
    code = ref.assemble('\n'.join(lines))
    gpr, mask = gprs(rax=rax), 2**64 - 1
    for _ in range(trips or 1):
        for v in imms:
            a = gpr[0]; r = (a + v) & mask; gpr[0] = r
            cf, af, of = a + v > mask, ((a ^ v ^ r) >> 4) & 1, ((~(a ^ v) & (a ^ r)) >> 63) & 1
    zf, sf, pf = r == 0, r >> 63, bin(r & 0xff).count('1') % 2 == 0
    if trips:     # the last `dec ecx` (1 -> 0) sets ZF PF, clears SF OF AF; CF stays the last add's
        gpr[1], zf, sf, pf, af, of = 0, 1, 0, 1, 0, 0
    rflags = 0x202 | cf | pf << 2 | af << 4 | zf << 6 | sf << 7 | of << 11
    regs, memory = (gprs(rax=rax, rsi=load), [{'addr': load, 'data': (0x10000).to_bytes(8, 'little').hex()}]) if load else (gprs(rax=rax), [])
    if load:
        gpr[ref.REGS.index('rsi')] = load
    program = {'name': f"adds-{count}x{trips}{'-load' if load else ''}", 'code': code.hex(), 'rip': CODE, 'gpr': regs, 'rflags': 0, 'memory': memory}
    result = {'qemu': {'gpr': [hex(v) for v in gpr], 'rflags': hex(rflags), 'rip': hex(CODE + len(code)), 'memory': memory},
              'rflags_compare_mask': hex(0x8d5)}
    return program, result, CODE + len(code)


def gprs(**values):
    g = [0x1111 * (i + 1) for i in range(16)]
    for name, v in values.items(): g[ref.REGS.index(name)] = v
    return g


ZERO = '00' * 64
PROBES = [
    # A counted loop whose body is one block at the default size (its back edge targets its own entry).
    {'name': 'counted', 'gpr': gprs(), 'memory': [],
     'main': [('loop', 'ecx', 40, ['add rax, rcx', 'xor rdx, rax', 'imul rbx, rdx'])]},
    # Two-block loop body (an unconditional jump splits it).
    {'name': 'split-body', 'gpr': gprs(), 'memory': [],
     'main': [('loop', 'ecx', 25, ['add rax, rcx', ('gap', 0), 'xor rdx, rax', 'rol rdx, 5'])]},
    # Nested loops storing to memory (load-add-store).
    {'name': 'nested-memory', 'gpr': gprs(rsi=DATA), 'memory': [{'addr': DATA, 'data': ZERO}],
     'main': [('loop', 'ecx', 6, [('loop', 'edx', 8, ['add qword ptr [rsi + rdx*8 - 8], rcx', 'add rax, rdx'])])]},
    # call/ret in a loop: a leaf function, then a second call site of it.
    {'name': 'call-loop', 'gpr': gprs(rsp=STACK + 0x800), 'memory': [{'addr': STACK, 'data': '00' * 0x1000}],
     'functions': {'f': ['add rax, rcx', 'xor rbx, rax'], 'g': ['imul rdx, rbx', 'sub rdx, 3']},
     'main': [('loop', 'ecx', 30, [('call', 'f'), 'add rdi, 1', ('call', 'g'), ('call', 'f')])]},
    # A misaligned stack pointer (RSP = 4 mod 8): each run's stack alignment check (fexc --push-run) fires and the push runs alone
    # in a step block, until the vCPU's code is requested without the check (`Cpu::stack_traps`, STACK_TRAP_LIMIT = 16 firings):
    # the steps stay bounded (`steps_max`) instead of one per iteration, and the result is QEMU's.
    {'name': 'misaligned-stack', 'gpr': gprs(rsp=STACK + 0x804), 'memory': [{'addr': STACK, 'data': '00' * 0x1000}], 'steps_max': 40,
     'main': [('loop', 'ecx', 100, ['push rax', 'push rbx', 'add rbx, rcx', 'pop rdx', 'pop rsi'])]},
    # Two blocks 4 KiB apart share an L1 slot: every dispatch between them is an L1 miss found in L2
    # (`add` 3 bytes and a 5-byte `jmp` precede the gap).
    {'name': 'l1-conflict', 'gpr': gprs(), 'memory': [],
     'main': [('loop', 'ecx', 20, ['add rax, rcx', ('gap', 4096 - 8), 'xor rdx, rax'])]},
    # A long loop body: at one instruction per block it overflows a small code cache every iteration. (The unrolled
    # reference stays within 1 KiB: QEMU's `in_asm` log shows an instruction crossing a 1 KiB boundary as bytes,
    # which ref.py's disassembly cross-check refuses.)
    {'name': 'long-body', 'gpr': gprs(), 'memory': [], 'main': [('loop', 'ecx', 3, alu_body(7, 70))]},
]
import os
# FEX's upstream ASM tests: NATEMU_FEX_ASM (the framework's copy at the FEX pin, testkit.artifacts.fex_asm), else the submodule
FEX_SMC = pathlib.Path(os.environ.get('NATEMU_FEX_ASM') or ROOT / 'third_party' / 'FEX' / 'unittests' / 'ASM') / 'SelfModifyingCode'
# Self-modifying programs (assembly, extra memory regions). Expected values come only from QEMU; the comments say what
# the SDM rule ("Handling Self- and Cross-Modifying Code") makes them compute.
SMC = [
    # A data store to the running block's own page (no translated byte changes).
    ('smc-own-page', 'mov dword ptr [rip + 0x7fa], eax', [{'addr': CODE + 0x800, 'data': '00' * 0x10}]),
    # A store into the next instruction of the running block: its new immediate (5) is executed.
    ('smc-next-insn', 'mov byte ptr [rip + 1f + 3], 5\n1: add rax, 1\nadd rbx, rax', []),
    # A page-crossing store (8 bytes over CODE + 0x1000) into the running block's next two instructions.
    ('smc-split-next', 'movabs rdx, 0x20c0834810c08348\njmp 1f\n.org 0xff5, 0xcc\n1: mov qword ptr [rip + 2f], rdx\n'
                       '2: add rax, 1\nadd rax, 2\nadd rbx, rax', []),
    # A store into another block (a function on the next page), which then runs retranslated: adds 0x11, 3, 2.
    ('smc-other-page', 'mov ecx, 3\n1: call f\nmov byte ptr [rip + f + 3], cl\ndec ecx\njnz 1b\njmp 2f\n'
                       '.org 0x1000, 0xcc\nf: add rax, 0x11\nret\n2:', [{'addr': STACK, 'data': '00' * 0x1000}]),
    # A page-crossing store from a block on a third page into a function spanning CODE + 0x1000: adds 3, then 0x30.
    ('smc-split-other', 'mov ecx, 2\nmovabs rdx, 0x20c0834810c08348\n1: call f\njmp far\nback: dec ecx\njnz 1b\njmp 2f\n'
                        '.org 0xffc, 0xcc\nf: add rax, 1\nadd rax, 2\nret\n.org 0x2100, 0xcc\nfar: mov qword ptr [rip + f], rdx\n'
                        'jmp back\n2:', [{'addr': STACK, 'data': '00' * 0x1000}]),
    # A store into an already executed instruction of the running loop body: the next iteration adds 4, 3, 2 (after 1).
    ('smc-earlier-loop', 'mov ecx, 4\n1: add rax, 1\nmov byte ptr [rip + 1b + 3], cl\ndec ecx\njnz 1b', []),
    # Code rewritten every iteration, each time just before it runs: rax = (rax + ecx) * 3 for ecx = 5..1.
    ('smc-patch-loop', 'mov ecx, 5\n1: mov byte ptr [rip + 2f + 3], cl\n2: add rax, 0x7f\nimul rax, rax, 3\ndec ecx\njnz 1b', []),
    # Data on the loop's own code page, written every iteration (the known cliff: a step and a recompile each time).
    ('smc-data-loop', f'mov esi, {CODE + 0x800:#x}\nmov ecx, 50\n1: add qword ptr [rsi], rcx\nadd rax, rcx\ndec ecx\njnz 1b',
     [{'addr': CODE + 0x800, 'data': '00' * 8}]),
    # A byte of the running loop body incremented by itself four times, then read back as data (movzx).
    ('smc-self-inc', 'mov ecx, 4\n1: add byte ptr [rip + 1b + 6], 1\ndec ecx\njnz 1b\nmovzx eax, byte ptr [rip + 1b + 6]', []),
    # A function straddling CODE + 0x1000 (its `add rax, 1` on the second page), patched from a third page on each call.
    ('smc-span-other-p2', 'mov ecx, 3\n1: call g\njmp far\nback: dec ecx\njnz 1b\njmp 2f\n.org 0xff8, 0xcc\n'
                          'g: nop\nnop\nnop\nnop\nnop\nnop\nnop\nnop\nadd rax, 1\nret\n.org 0x2100, 0xcc\n'
                          'far: mov byte ptr [rip + g + 11], cl\njmp back\n2:', [{'addr': STACK, 'data': '00' * 0x1000}]),
    # A memory XCHG (S3e, `swpal`) into the next instruction (its immediate becomes 5, al gets the old 1), and one rewriting
    # the loop's next instruction every iteration, as smc-patch-loop.
    ('smc-xchg-next', 'mov eax, 5\nxchg byte ptr [rip + 1f + 3], al\n1: add rax, 1\nadd rbx, rax', []),
    ('smc-xchg-loop', 'mov ecx, 5\n1: mov edx, ecx\nxchg byte ptr [rip + 2f + 3], dl\n2: add rax, 0x7f\nimul rax, rax, 3\n'
                      'add rbx, rdx\ndec ecx\njnz 1b', []),
]
# Every SMC probe ends by copying its own final bytes (the code as it stands then) into this region, which is compared.
CODE_COPY = 0x180000


def writable_code(program):
    """Memory regions holding the program's own code bytes on each code page no region of the program touches: they make
    those pages writable in the VM (the driver maps a page with a region writable, and executable if code is on it)."""
    rip, code = ref.num(program['rip']), bytes.fromhex(program['code'])
    touched = {a >> 12 for m in program['memory'] for a in range(ref.num(m['addr']), ref.num(m['addr']) + len(m['data']) // 2)}
    pages = sorted({a >> 12 for a in range(rip, rip + len(code))} - touched)
    spans = [(max(rip, p << 12), min(rip + len(code), (p + 1) << 12)) for p in pages]
    return [{'addr': s, 'data': code[s - rip:e - rip].hex()} for s, e in spans]


def smc_programs():
    """[(VM program, QEMU reference program, FEX's expected GPRs)]: the SMC probes above and FEX's upstream
    SelfModifyingCode tests (assembled with nasm at 0x10000; their final `hlt` dropped, so they end where their bytes do;
    stack at 0xe0001000 as FEX's DifferentBlock sets it)."""
    out = []
    def add(name, code, rip, memory, gpr, expected):
        program = {'name': name, 'code': code.hex(), 'rip': rip, 'gpr': gpr, 'rflags': 0, 'memory': memory}
        out.append((program, {**program, 'insns': [{'op': 'mov', 'width': 64}]}, expected))
    for name, text, memory in SMC:
        # r8..r12 are scratch (equal in both runs); `loop` and `lea` leave the flags alone.
        size = (len(ref.assemble(text)) + 7) // 8 * 8
        tail = (f'\nmov r12, rcx\nlea r8, [rip + Lcode]\nmov r9, {CODE_COPY:#x}\nmov ecx, {size // 8}\n'
                'Lcopy: mov r10, qword ptr [r8]\nmov qword ptr [r9], r10\nlea r8, [r8 + 8]\nlea r9, [r9 + 8]\nloop Lcopy\nmov rcx, r12')
        add(name, ref.assemble('Lcode:\n' + text + tail), CODE, memory + [{'addr': CODE_COPY, 'data': '00' * size}],
            gprs(rsp=STACK + 0x800), {})
    tests = sorted(FEX_SMC.glob('*.asm'))
    if not tests: sys.exit(f'no FEX SelfModifyingCode tests under {FEX_SMC} (an uninitialised third_party/FEX? set NATEMU_FEX_ASM)')
    for test in tests:
        source = test.read_text()
        config = json.loads(source.split('%ifdef CONFIG', 1)[1].split('%endif', 1)[0])
        with __import__('tempfile').TemporaryDirectory() as d:
            src, binary = pathlib.Path(d, 'a.asm'), pathlib.Path(d, 'a.bin')
            src.write_text('BITS 64\norg 0x10000\n' + source)
            subprocess.run(['nasm', '-f', 'bin', '-o', binary, src], check=True)
            code = binary.read_bytes()
        assert code[-1] == 0xf4, f'{test.name} does not end with hlt'
        expected = {r.lower(): int(v, 0) for r, v in config['RegData'].items()}
        add('fex-smc-' + test.stem, code[:-1], 0x10000, [{'addr': 0xe0000f00, 'data': '00' * 0x100}], [0] * 16, expected)
    return out


# (probe, extra run-program arguments, expect repeated flushes: True, none: False, either: None)
RUNS = [(p['name'], args, False) for p in PROBES for args in ([], ['1'], ['2'])]
REGION_HEAD = 2 << 20   # natemu_abi::execution::cache::REGION_HEAD: a store region's head alias, before its code
# The smallest store (one region, one chunk of code, one of records, 64 lookup slots): the test hooks' limits.
SMALLEST_STORE = {'machine.shared_code_mib': 126}
SMALLEST_SETS = {'debug.store.region_chunks': 1, 'debug.store.record_limit': 262144, 'debug.store.l2_limit': 64}
