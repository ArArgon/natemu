"""Multi-CPU QEMU system-mode reference: image builder, runner, dump parser, comparer. See README.md; run_smp.py has the
commands."""
import functools, os, pathlib, shutil, subprocess, sys, time

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE)); sys.path.insert(0, str(HERE.parent)); sys.path.insert(0, str(HERE.parent.parent))
sys.path.insert(0, str(HERE.parent.parent / 'reference'))
import answers  # noqa: E402  (tools/reference/answers.py: NATEMU_ANSWERS live | seed | locked)
# NATEMU_QEMU_SYSTEM: a qemu-system-x86_64 to use instead (testkit's pinned build, testkit.artifacts.qemu_system).
QEMU = os.environ.get('NATEMU_QEMU_SYSTEM') or shutil.which('qemu-system-x86_64') or '/opt/homebrew/bin/qemu-system-x86_64'
CFG, RESULT, CAPTURE, LOW, HIGH = 0x106000, 0x107000, 0x100800, 0x110000, 0x400000
FLAG_MASK = 0x8d5
# `system` programs (CPL0 bodies with system instructions) run on natemu's CPU model: QEMU's max CPU without PCID and
# SMAP (CR4.PCIDE and CR4.SMAP are reserved then), and dump a fault record per CPU (40 bytes at slot + 0xa0).
SYSTEM_CPU = 'max,-pcid,-smap'
FAULT = 0xa0
M64 = (1 << 64) - 1
REGS = ('rax', 'rcx', 'rdx', 'rbx', 'rsp', 'rbp', 'rsi', 'rdi', 'r8', 'r9', 'r10', 'r11', 'r12', 'r13', 'r14', 'r15')


def num(x): return int(x, 0) if isinstance(x, str) else x

@functools.cache
def lcg_bytes(size, seed):
    x, out = seed, bytearray()
    for _ in range(size):
        x = (x * 6364136223846793005 + 1442695040888963407) & M64
        out.append(x >> 56)
    return bytes(out)

def region_bytes(r):
    """Initial contents of a memory region: inline hex `data`, or `size` + `fill` zero|lcg(seed)."""
    if 'data' in r: return bytes.fromhex(r['data'])
    return bytes(r['size']) if r['fill'] == 'zero' else lcg_bytes(r['size'], r['seed'])

def regions(prog): return [(num(r['addr']), len(region_bytes(r)), r.get('capture', True), r) for r in prog['memory']]


_stub = []

def build_stub(workdir):
    if not _stub:       # once per process
        workdir.mkdir(parents=True, exist_ok=True); out = workdir / 'stub_smp.bin'
        subprocess.run(['nasm', '-f', 'bin', str(HERE / 'stub_smp.asm'), '-o', str(out)], check=True)
        stub = out.read_bytes(); assert len(stub) == LOW - 0x100000 and stub[0x6000:0x6008] == b'SMPCFG01'
        _stub.append(stub)
    return _stub[0]


def build_image(prog, stub):
    """Flat Multiboot image: stub + bodies (each followed by `jmp capture`) + initial memory + config (cpu table, dump table)."""
    n = prog['ncpu']; assert 1 <= n <= 4 and len(prog['cpus']) == n
    img = bytearray(stub); used = []                         # image offset 0 = address 0x100000
    def put(addr, data, what):
        assert LOW <= addr and addr + len(data) <= HIGH, f'{what} outside {LOW:#x}..{HIGH:#x}'
        for a, b, w in used: assert addr + len(data) <= a or b <= addr, f'{what} overlaps {w}'
        used.append((addr, addr + len(data), what))
        off = addr - 0x100000
        if len(img) < off + len(data): img.extend(bytes(off + len(data) - len(img)))
        img[off:off + len(data)] = data
    ends = []
    for b in prog['bodies']:
        a, code = num(b['addr']), bytes.fromhex(b['code'])
        put(a, code + b'\xe9' + (CAPTURE - (a + len(code) + 5)).to_bytes(4, 'little', signed=True), 'body')
        ends.append((a, a + len(code)))
    for a, size, _, r in regions(prog):
        put(a, region_bytes(r), 'memory')                    # zero regions too: RAM beyond the image is NOT zero (QEMU/SeaBIOS leave the kernel path at 0x250000)
    def cfg(off, data): img[CFG - 0x100000 + off:CFG - 0x100000 + off + len(data)] = data
    cfg(8, n.to_bytes(8, 'little')); cfg(0x10, b'ENDDUMP!')
    for i, c in enumerate(prog['cpus']):
        g = [num(x) for x in c['gpr']]; assert len(g) == 16
        rip = num(c['rip']); assert any(a <= rip < e for a, e in ends), f'cpu {i} rip {rip:#x} not inside a body'
        assert num(c.get('rflags', 0)) & ~FLAG_MASK == 0
        assert c.get('cpl', 3) in (0, 3)
        cfg(0x800 + 0x100 * i, b''.join(x.to_bytes(8, 'little') for x in g) + rip.to_bytes(8, 'little') + num(c.get('rflags', 0)).to_bytes(8, 'little')
            + c.get('cpl', 3).to_bytes(8, 'little'))
    faults = [(RESULT + 0x100 * i + FAULT, 40) for i in range(n)] if prog.get('system') else []
    segs = [(CFG, 16)] + [(RESULT + 0x100 * i, 136) for i in range(n)] + faults + [(a, s) for a, s, cap, _ in regions(prog) if cap] + [(CFG + 0x10, 8)]
    assert len(segs) < 64
    cfg(0x100, b''.join(a.to_bytes(8, 'little') + s.to_bytes(8, 'little') for a, s in segs))
    return bytes(img)


def qemu_args(n, mode, dbg, img, cpu='max', extra=()):
    return [QEMU, '-accel', f'tcg,thread={mode}', '-cpu', cpu, '-smp', str(n), '-m', '64', '-machine', 'pc', '-nographic', '-nodefaults',
            '-monitor', 'none', *([] if '-serial' in extra else ['-serial', 'none']), '-device', 'isa-debug-exit,iobase=0xf4,iosize=0x04', '-no-reboot',
            '-debugcon', f'file:{dbg}', '-kernel', str(img), *extra]


def default_cpu(prog): return prog.get('cpu') or (SYSTEM_CPU if prog.get('system') else 'max')   # `cpu`: the program's own model (compat.py)


def answer_key(prog, img, mode='multi', extra=(), cpu=None):
    """The machine-independent key of a run (tools/reference/answers.py): QEMU's arguments with the file paths replaced,
    the image's sha256, the system QEMU's pin name."""
    args = qemu_args(prog['ncpu'], mode, 'DBG', 'IMG', cpu or default_cpu(prog), extra)[1:]
    return answers.system_key([('file:PATH' if str(x).startswith('file:') else str(x)) for x in args], img)


def run_image(prog, img, work, mode='multi', timeout=120, extra=(), cpu=None, hang_ok=False):
    """`extra`: more QEMU arguments (L3: `-serial file:PATH` gives the machine COM1 at 3F8H, in place of `-serial none`);
    `cpu`: a QEMU CPU model other than `default_cpu(prog)` (tests/system/run_i5b.py); `hang_ok`: a timeout is the expected answer.
    NATEMU_ANSWERS seed/locked: the dump is an answers.Dump carrying the key (locked: QEMU is not run, the exit status is
    the lock's, the dump empty)."""
    if not answers.active(): return _run_image(prog, img, work, mode, timeout, extra, cpu)
    return answers.system_run(answer_key(prog, img, mode, extra, cpu), lambda: _run_image(prog, img, work, mode, timeout, extra, cpu), hang_ok)


def _run_image(prog, img, work, mode='multi', timeout=120, extra=(), cpu=None):
    work.mkdir(parents=True, exist_ok=True); p, dbg = work / 'image.bin', work / 'dbg.out'
    p.write_bytes(img); dbg.unlink(missing_ok=True); t0 = time.perf_counter()
    try:
        cpu = cpu or default_cpu(prog)
        r = subprocess.run(qemu_args(prog['ncpu'], mode, dbg, p, cpu, extra), stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, timeout=timeout)
        rc, err = r.returncode, r.stderr.decode(errors='replace')[-300:]
    except subprocess.TimeoutExpired:
        rc, err = 'timeout', ''
    return rc, err, (dbg.read_bytes() if dbg.exists() else b''), time.perf_counter() - t0


def parse_dump(prog, data):
    """-> {'cpus': [{'gpr': [16 ints], 'rflags': int}], 'memory': [{'addr','data'}...captured regions in program order]}; a
    `system` program's CPUs also have 'fault': None or (vector, error code, RIP, CR2 (#PF only, else 0)). Raises ValueError.
    An answers.Dump (NATEMU_ANSWERS seed/locked) gives an answers.Ref (locked: a placeholder)."""
    if isinstance(data, answers.Dump): return answers.system_parsed(data, lambda: _parse_dump(prog, bytes(data)))
    return _parse_dump(prog, data)


def _parse_dump(prog, data):
    n = prog['ncpu']; caps = [(a, s) for a, s, c, _ in regions(prog) if c]
    system = bool(prog.get('system'))
    want = 16 + 136 * n + 40 * n * system + sum(s for _, s in caps) + 8
    if len(data) != want: raise ValueError(f'dump is {len(data)} bytes, expected {want}')
    if data[:8] != b'SMPCFG01' or int.from_bytes(data[8:16], 'little') != n or data[-8:] != b'ENDDUMP!': raise ValueError('bad dump header/footer')
    cpus, o = [], 16
    for i in range(n):
        q = [int.from_bytes(data[o + 8 * j:o + 8 * j + 8], 'little') for j in range(17)]
        cpus.append({'gpr': q[:16], 'rflags': q[16]}); o += 136
    for c in cpus if system else []:
        faulted, vector, error, rip, cr2 = (int.from_bytes(data[o + 8 * j:o + 8 * j + 8], 'little') for j in range(5)); o += 40
        c['fault'] = (vector, error, rip, cr2 if vector == 14 else 0) if faulted else None
    mem = []
    for a, s in caps: mem.append({'addr': a, 'data': data[o:o + s]}); o += s
    return {'cpus': cpus, 'memory': mem}


def compare(prog, got, want):
    """Differences (list of strings) between two parsed states; RFLAGS only under FLAG_MASK. `want` has the same shape.
    A `want` from QEMU carrying an answer key (NATEMU_ANSWERS seed/locked) is the comparison point of
    tools/reference/answers.py (locked: [] or one difference)."""
    return answers.system_compare(got, want, lambda: _compare(prog, got, want))


def _compare(prog, got, want):
    d = []
    for i, (g, w) in enumerate(zip(got['cpus'], want['cpus'])):
        for k, (x, y) in enumerate(zip(g['gpr'], w['gpr'])):
            if x != y: d.append(f'cpu{i} {REGS[k]}: {x:#x} != {y:#x}')
        if (g['rflags'] ^ w['rflags']) & FLAG_MASK: d.append(f"cpu{i} rflags: {g['rflags'] & FLAG_MASK:#x} != {w['rflags'] & FLAG_MASK:#x}")
        if g.get('fault') != w.get('fault'):
            f = lambda x: x and '(vector %d, error %#x, rip %#x, cr2 %#x)' % x
            d.append(f"cpu{i} fault: {f(g.get('fault'))} != {f(w.get('fault'))}")
    if len(got['memory']) != len(want['memory']): d.append('memory region count')
    for g, w in zip(got['memory'], want['memory']):
        if g['addr'] != w['addr'] or len(g['data']) != len(w['data']): d.append(f"region {g['addr']:#x} shape")
        elif g['data'] != w['data']:
            j = next(k for k in range(len(g['data'])) if g['data'][k] != w['data'][k])
            d.append(f"region {g['addr']:#x}: first difference at +{j:#x}: {g['data'][j]:#04x} != {w['data'][j]:#04x} ({sum(a != b for a, b in zip(g['data'], w['data']))} bytes differ)")
    return d


def qemu_reference(prog, work, hang_ok=False):
    """The program's final state under pinned QEMU system mode (smp.parse_dump form). `hang_ok`: a timeout (RuntimeError
    here) is an answer the caller expects (tools/reference/answers.py records it)."""
    rc, err, dump, _ = run_image(prog, build_image(prog, build_stub(work)), work, 'multi', timeout=600, hang_ok=hang_ok)
    if rc != 1: raise RuntimeError(f'QEMU {prog["name"]}: {rc} {err}')
    return parse_dump(prog, dump)
