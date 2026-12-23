"""Guest programs (natemu-smp-v1, tools/bench/smp/README.md) whose vCPUs are stopped while they run, by a host kicker or a peer:
the hot loop, the REP strings, the adversarial loop, a peer's store to a running vCPU's code page, and a shootdown a peer
never answers. Their final states are in tests/lib/slice3_expected.py."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path[:0] = [str(ROOT / 'tools'), str(ROOT / 'tools' / 'reference'), str(ROOT / 'tools' / 'bench' / 'smp')]
import asmcache, programs, ref  # noqa: E402
asmcache.install(ref)      # clang runs once per distinct text (tests/lib/asmcache.py)


HOT = ref.assemble('1: add rax, rcx\nxor rdx, rax\nrol rdx, 7\ndec rcx\njnz 1b').hex()


def stack(v):
    """vCPU v's RSP: the reference's capture sequence uses the stack (as tools/bench/smp's programs)."""
    return f'{0x3e1800 + 0x2000 * v:#x}'


def hot_program(n, iterations, private=False):
    """N vCPUs, each in the hot loop on its own registers (shared code page, no memory). `private`: each vCPU's copy of
    the loop on its own code page (0x110000 + 0x1000 * v), so its blocks are its own in the unified code store."""
    at = lambda v: 0x110000 + 0x1000 * v * private
    cpus = [{'rip': f'{at(v):#x}', 'rflags': 0,
             'gpr': [f'{0x9e3779b97f4a7c15 * (v + 1) & (2**64 - 1):#x}', f'{iterations + 7 * v:#x}', '0x0', '0x0', stack(v)] + ['0x0'] * 11}
            for v in range(n)]
    bodies = [{'addr': f'{at(v):#x}', 'code': HOT} for v in range(n if private else 1)]
    return {'name': f'hot@{n}' + '-private' * private, 'ncpu': n, 'bodies': bodies, 'cpus': cpus,
            'memory': [{'addr': '0x120000', 'size': 64, 'fill': 'zero'}], 'params': {}, 'format': 'natemu-smp-v1'}


REP_BUF, REP_STRIDE, REP_QWORDS = 0x130000, 0x20000, 0x1000     # per vCPU: two 32 KiB halves and a sentinel page above
REP_LOOP = ref.assemble(
    '1: mov rdi, rbx\nmov ecx, 0x1000\nmov rax, r8\nrep stosq\n'              # fill the low half with r8
    'mov rsi, rbx\nlea rdi, [rbx + 0x8000]\nmov ecx, 0x1000\nrep movsq\n'     # copy it up
    'lea rsi, [rbx + 0x7ff8]\nlea rdi, [rbx + 0xfff8]\nmov ecx, 0x1000\nstd\nrep movsq\ncld\n'   # and down again
    'lea rsi, [rbx + 1]\nmov rdi, rbx\nmov ecx, 0xfff\nrepe cmpsb\nadd r9, rcx\n'   # equal bytes: REPE runs to the end
    'lea rdi, [rbx + 0x8000]\nmov ecx, 0x8000\nmov al, 0x5a\nrepne scasb\nadd r10, rcx\n'
    'mov rdx, 0x0101010101010101\nadd r8, rdx\ndec r12\njnz 1b').hex()


def rep_program(n, iterations):
    """I2: N vCPUs, each `iterations` rounds of 32 KiB REP STOSQ, REP MOVSQ up and (DF = 1) down, REPE CMPSB and REPNE
    SCASB over its own buffer (rbx); nearly all its time is inside REP strings, so kicks stop it between elements (the
    REP's own exit) and it must resume there: final registers, buffers and the sentinel page above them equal QEMU's."""
    cpus = [{'rip': '0x110000', 'rflags': 0,
             'gpr': [f'{x:#x}' for x in (0, 0, 0, REP_BUF + REP_STRIDE * v, int(stack(v), 16), 0, 0, 0, 0x1111111111111111 * (v + 1), 0, 0, 0,
                                          iterations + v)] + ['0x0'] * 3} for v in range(n)]
    return {'name': f'rep@{n}', 'ncpu': n, 'bodies': [{'addr': '0x110000', 'code': REP_LOOP}], 'cpus': cpus, 'params': {},
            'format': 'natemu-smp-v1', 'memory': [{'addr': f'{REP_BUF + REP_STRIDE * v:#x}', 'size': 0x11000, 'fill': 'lcg', 'seed': v + 1}
                                                   for v in range(n)]}


def peer_program(iterations):
    """vCPU 0: set the flag at 0x120000, then the hot loop (its first block, flag store to jnz, is placed before the
    store runs, so the code page is marked before the flag is seen). vCPU 1 (own code page): wait for the flag, then
    spin 2 * 10^6 iterations (vCPU 0 is then in its hot loop) and store rcx to 0x110800 (data on vCPU 0's code page) 64
    times: the first store posts the page to vCPU 0 and kicks it, which drops its running loop block and translates it
    again."""
    cpu0 = ref.assemble('mov byte ptr [0x120000], 1').hex() + HOT
    cpu1 = ref.assemble('1: cmp byte ptr [0x120000], 0\nje 1b\nmov ecx, 2000000\n3: dec ecx\njnz 3b\n'
                        'mov ecx, 64\n2: mov [0x110800], rcx\ndec rcx\njnz 2b').hex()
    gpr = lambda *v: [f'{x:#x}' for x in v] + ['0x0'] * (16 - len(v))
    return {'name': 'peer-kick@2', 'ncpu': 2, 'params': {}, 'format': 'natemu-smp-v1',
            'bodies': [{'addr': '0x110000', 'code': cpu0}, {'addr': '0x111000', 'code': cpu1}],
            'cpus': [{'rip': '0x110000', 'rflags': 0, 'gpr': gpr(0x1234567, iterations, 0, 0, 0x3e1800)},
                     {'rip': '0x111000', 'rflags': 0, 'gpr': gpr(0, 0, 0, 0, 0x3e3800)}],
            'memory': [{'addr': '0x120000', 'size': 64, 'fill': 'zero'}, {'addr': '0x110800', 'size': 8, 'fill': 'zero'}]}


def adversarial_program(n, iterations):
    """N vCPUs on one shared code page, own registers. Each round: a computed jump into a function and a computed jump
    back (the dispatcher and L1 every time), a 128/64 division (`svc`, resumed mid-block), and every 1,024th round a
    store of the same byte over the next instruction (self-modifying code: the store is single-stepped, the page's blocks
    are invalidated, and the peers holding them are posted and rung). The rounds' results stay in r8-r10."""
    code = ref.assemble(
        '1: lea r13, [rip + 3f]\nlea rax, [rip + 5f]\njmp rax\n'
        '3: mov rdx, 1\nmov rax, rcx\ndiv rbx\nadd r8, rax\nadd r9, rdx\n'
        'test ecx, 0x3ff\njnz 4f\nmov byte ptr [rip + 2f], 0x90\n2: nop\n'
        '4: dec rcx\njnz 1b\njmp 6f\n'
        '5: add r10, rcx\nrol r10, 3\njmp r13\n6:').hex()
    gpr = lambda v: [f'{x:#x}' for x in (0, iterations + 13 * v, 0, 3, int(stack(v), 16), 0, 0, 0, 7 * v, 0, v)] + ['0x0'] * 5
    return {'name': f'adversarial@{n}', 'ncpu': n, 'params': {}, 'format': 'natemu-smp-v1',
            'bodies': [{'addr': '0x110000', 'code': code}], 'cpus': [{'rip': '0x110000', 'rflags': 0, 'gpr': gpr(v)} for v in range(n)],
            # Data on the code page makes it writable (the self-modifying store).
            'memory': [{'addr': '0x110800', 'size': 8, 'fill': 'zero'}]}


def unacked_program(n, k):
    """vCPU k stores to a data word on page 12 (a writable shadow of it), raises GEN and waits for DONE in a linked loop;
    vCPU 0 waits for GEN, delays (vCPU k is then in its linked loop), calls the function on page 12 (its miss marks the
    page and must wait for vCPU k's shadow reset) and raises DONE; the others end at once."""
    P, done = programs.CC_PAGE(12), programs.CC_DONE
    t0 = programs.cc_wait(programs.CC_GEN, 1, 'g') + '    mov ecx, 5000000\n.x: dec ecx\n    jnz .x\n'
    t0 += programs.cc_call(P + programs.CC_FN, 'b') + f'    mov qword [0x{done:x}], 1\n'
    texts = [t0] + [f'    mov [0x{P + 0x800:x}], rbx\n    mov qword [0x{programs.CC_GEN:x}], 1\n' + programs.cc_wait(done, 1, 'd')
                    if i == k else '' for i in range(1, n)]
    return programs.cc_program(f'unacked{k}', n, texts, [(12, bytes(programs.CC_FN - 0x10) + programs.cc_function(1))],
                               regs=lambda i: {'rbx': 0x3333 * (i + 1)})
