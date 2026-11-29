#!/usr/bin/env python3
"""M3 checks: guest accesses to device pages (guest-physical pages that are not RAM) complete exactly once, with x86
semantics, through the host's device registry (boot-features plan, M3).

    tests/system/run_m3.py --fexc FEXC --out DIR [--programs 60] [--seed S] [--kicks 1000]
        [--iterations 20000] [--cpus 1 2 3 4] [--xmc-iterations N] [--xmc-peer N] [--only corpus,faults,refusals,unassigned,kicks,contain,xmc,boundary]

Every description maps linear page 0x200000 to guest-physical 0xfeb00000 (`mmio` item), where the driver registers its
test device (`crates/driver/src/drivers/test_devices.rs` TestDevice: a counter register at 0xf00 whose every read counts, a sequence
register at 0xf08 whose n-th write by a vCPU must carry n, a last 8 bytes that refuse every access, plain memory elsewhere;
every access counted and logged). Needs fexc series23-m3 (completion records on load/store sites).

- `corpus`: seeded straight-line MOV-family programs (MOV loads and stores of 1/2/4/8 bytes incl. AH..BH and REX byte
  registers, MOV of an immediate, MOVZX, MOVSX, MOVSXD, moffs, absolute, RIP-relative, base+index*scale+disp, FS/GS) on
  the device page. The device's access log (offset, size, direction, value, in order: each instruction exactly once),
  the registers, RIP and the page's final bytes against `tools/models/mmio_model.py` (independent author: a RAM-like
  device must give RAM's results), RFLAGS unchanged (no MOV-family instruction writes a flag). Also 6 fixed encodings
  (REX before 66, which the model refuses: judged by the SDM's registers, Vol.2 2.2.1; 66 before REX.W, BPL/CH stores,
  imm16, a 16-bit moffs). Block sizes default and 1, CPL 3 and 0. (Pinned QEMU, once compared here, keeps REX.W in
  `48 66 8b 03` and loads 8 bytes.)
- `faults`: the guest tables' faults come before the device (#PF not present / user-supervisor / read-only / reserved bit /
  an upper level not present / the second page of a crossing access, #GP and #SS non-canonical, #AC under alignment
  checking), each delivered with its vector, error code and CR2 at the instruction, the device untouched; the passing
  cases (a read-only page read, CPL 0 on a supervisor page, aligned under AC) complete once. ADD, LOCK ADD and XCHG on a
  read-only device page give #PF(7) before their refusal. Identical loads and stores back to back in one block each reach
  the device. CLFLUSH of a device page completes without a device access. Judged by the SDM (natemu only: QEMU's Linux-user mode has no device pages).
- `refusals`: every form the device path does not complete stops `unsupported_mmio` with its reason, RIP at the
  instruction and the device untouched: read-modify-write, compare, BT, CMPXCHG, SETcc, PUSH/POP, MOVNTI, string, SSE,
  LOCK and XCHG (`atomic`), a load or store crossing between RAM and the device page either way (`crossing`), a page no device claims
  (`unassigned`, under `--strict-unassigned` since L3), an access the device refuses (`device`).
- `unassigned` (L3, the owner's rule of October 29 and its amendment): on a page no device claims, a read shadows the
  page read-only onto the shared all-ones page (one fill, counted as the page's read), so every read form runs natively:
  MOV forms all-ones at their width (x86's merge and extension), CMP, PUSH m, a load crossing into RAM; MOV stores are
  ignored, each counted; RMW and POP m (`form`), LOCK and XCHG (`atomic`), a store crossing (`crossing`) and a system
  instruction's own access (LGDT: `system`) keep their typed refusals, uncounted; `--strict-unassigned` turns a load or
  store into the `unassigned` stop (counted).
- `kicks`: 1-4 vCPUs loop `iterations` times over a counter read (each vCPU checks the values it gets increase) and a
  sequence write (n-th write carries n) while host kickers stop each vCPU at random times (`--kicks` per vCPU): every vCPU
  reaches its end, the device saw exactly `iterations` reads and writes from each (no access dropped or repeated by a
  stop), no order error, no non-increasing counter value, kick accounting exact. Block sizes default and 1.
- `contain`: a device reply with an unknown status (`--tamper mmio`) halts `bad_reply` with nothing committed (RIP and RAX
  at the instruction).
- `xmc`: cross-modifying code at a device access (see `xmc`): old or new instruction, never a stop, exactly one access per
  round.

Writes DIR/m3.json; exit status 1 on any failure."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import argparse, concurrent.futures as cf, json, os, pathlib, random, subprocess, sys, types

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / 'tools')); sys.path.insert(0, str(ROOT / 'tools' / 'reference')); sys.path.insert(0, str(ROOT / 'tools' / 'models'))
import case_results, ref, run_slice1_vm as vm  # noqa: E402
from run_slice3_vm import kick_checks  # noqa: E402

CODE, DEV, GPA, PREV, NEXT = 0x100000, 0x200000, 0xfeb0_0000, 0x1ff000, 0x201000
M64 = 2**64 - 1
FLAGS = 0x8d5                                        # CF PF AF ZF SF OF
REGS = ['rax', 'rcx', 'rdx', 'rbx', 'rsp', 'rbp', 'rsi', 'rdi'] + [f'r{i}' for i in range(8, 16)]
R32 = ['eax', 'ecx', 'edx', 'ebx', 'esp', 'ebp', 'esi', 'edi'] + [f'r{i}d' for i in range(8, 16)]
R16 = ['ax', 'cx', 'dx', 'bx', 'sp', 'bp', 'si', 'di'] + [f'r{i}w' for i in range(8, 16)]
R8 = ['al', 'cl', 'dl', 'bl', 'spl', 'bpl', 'sil', 'dil'] + [f'r{i}b' for i in range(8, 16)]
HIGH = ['ah', 'ch', 'dh', 'bh']
SIZE = {1: 'byte', 2: 'word', 4: 'dword', 8: 'qword'}
NAMES = {1: R8, 2: R16, 4: R32, 8: REGS}
BASE, INDEX, FS_PTR, GS_PTR = 3, 6, 12, 13          # rbx = DEV, rsi = small index, r12/r13 = DEV - FS/GS base
DATA_REGS = [0, 1, 2, 5, 7, 8, 9, 10, 11, 14, 15]   # never an address register or rsp


def driver(host, runtime, fexc, text, work, extra=(), env=None):
    work.mkdir(parents=True, exist_ok=True)
    (work / 'program.txt').write_text(text)
    run = subprocess.run([host, runtime, 'run-program', fexc, work / 'program.txt', work, *vm.CODE_SHAPE, *map(str, extra)],
                         capture_output=True, text=True, timeout=600, env=env)
    return run.returncode, (json.loads(run.stdout) if run.returncode == 0 else None), run.stderr[-4000:]


def _parse_kv_json(err, prefix):
    for line in reversed(err.splitlines()):
        if line.startswith(prefix):
            return json.loads(line[len(prefix):])
    return None


def _hooks(a):
    if not hasattr(a, 'hooks_host'):
        sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
        from run_k1 import hooks_build
        ns = types.SimpleNamespace(hooks_host=None, hooks_runtime=None)
        a.hooks_host, a.hooks_runtime = hooks_build(ns)
    return a.hooks_host, a.hooks_runtime


def mmio_lines(data=None):
    return f'mmio {DEV:#x} {GPA:#x}\n' + (f'memory {DEV:#x} {data.hex()}\n' if data is not None else '')


# ---- corpus ---------------------------------------------------------------------------------------------------------
class Gen:
    def __init__(self, rng, fs, gs):
        self.rng, self.fs, self.gs, self.code, self.insns, self.lines = rng, fs, gs, b'', [], []

    def operand(self, w, high=False):
        """A memory operand of width `w` on the device page (offsets below 0x800: away from the device registers)."""
        r = self.rng
        off = r.randrange(0, 0x800 - w)
        forms = [(f'[rbx + {off}]', None)] + [(f'[rbx + rsi*{s} + {off - 3 * s}]', s) for s in (1, 2, 4, 8)]
        forms += [(f'[{DEV + off}]', None), ('rip', off)] + ([] if high else [(f'fs:[r12 + {off}]', None), (f'gs:[r13 + {off}]', None)])
        text, extra = r.choice(forms)
        return text, off, extra

    def add(self, text, ann):
        self.code += ref.assemble(text); self.insns.append(ann); self.lines.append(text)

    def mem(self, w, high=False):
        text, off, extra = self.operand(w, high)
        if text != 'rip':
            return f'{SIZE[w]} ptr {text}'
        return ('rip', off)

    def emit(self, template, w, ann, high=False):
        """`template` holds `{m}` for the memory operand; a RIP-relative one is placed from the instruction's length."""
        m = self.mem(w, high)  # (AH..BH cannot take r12/r13's REX)
        if isinstance(m, str):
            return self.add(template.format(m=m), ann)
        at = CODE + len(self.code)
        probe = ref.assemble(template.format(m=f'{SIZE[w]} ptr [rip + 0x1000]'))
        disp = DEV + m[1] - (at + len(probe))
        self.add(template.format(m=f'{SIZE[w]} ptr [rip + {disp}]'), ann)

    def one(self):
        r = self.rng
        kind = r.choice(['load', 'load', 'store', 'store', 'imm', 'movzx', 'movsx', 'movsxd', 'moffs'])
        d = r.choice(DATA_REGS)
        if kind == 'load':
            w = r.choice([1, 2, 4, 8])
            reg = r.choice(HIGH[:3]) if w == 1 and r.random() < 0.3 else NAMES[w][d]   # (not BH: RBX is the base)
            self.emit(f'mov {reg}, {{m}}', w, {'op': 'mov', 'width': 8 * w}, reg in HIGH)
        elif kind == 'store':
            w = r.choice([1, 2, 4, 8])
            reg = r.choice(HIGH) if w == 1 and r.random() < 0.3 else NAMES[w][d]
            self.emit(f'mov {{m}}, {reg}', w, {'op': 'mov', 'width': 8 * w}, reg in HIGH)
        elif kind == 'imm':
            w = r.choice([1, 2, 4, 8])
            imm = r.randrange(-(1 << min(31, 8 * w - 1)), 1 << min(31, 8 * w - 1))
            self.emit(f'mov {{m}}, {imm}', w, {'op': 'mov', 'width': 8 * w})
        elif kind in ('movzx', 'movsx'):
            w, dest = r.choice([(1, 2), (1, 4), (1, 8), (2, 4), (2, 8)])
            self.emit(f'{kind} {NAMES[dest][d]}, {{m}}', w, {'op': kind, 'width': 8 * dest})
        elif kind == 'movsxd':
            self.emit(f'movsxd {REGS[d]}, {{m}}', 4, {'op': 'movsx', 'width': 64})
        else:
            w = r.choice([1, 2, 4, 8]); off = r.randrange(0, 0x800 - w)
            acc = {1: 'al', 2: 'ax', 4: 'eax', 8: 'rax'}[w]
            text = f'movabs {acc}, {SIZE[w]} ptr [{DEV + off}]' if r.random() < 0.5 else f'movabs {SIZE[w]} ptr [{DEV + off}], {acc}'
            self.add(text, {'op': 'mov', 'width': 8 * w})


def corpus_programs(n, seed):
    rng, out = random.Random(seed), []
    for i in range(n):
        fs = rng.choice([0, rng.randrange(0x1000_0000, 0x7fff_0000_0000), 0xffff_8000_0000_0000 + rng.randrange(0, 1 << 40)])
        gs = rng.choice([0, rng.randrange(0x1000_0000, 0x7fff_0000_0000)])
        g = Gen(rng, fs, gs)
        for _ in range(rng.randrange(8, 16)):
            g.one()
        gpr = [rng.randrange(0, 2**64) for _ in range(16)]
        gpr[BASE], gpr[INDEX], gpr[4] = DEV, 3, 0x7f0000
        gpr[FS_PTR], gpr[GS_PTR] = (DEV - fs) & M64, (DEV - gs) & M64
        data = bytes(rng.randrange(256) for _ in range(0x800))
        out.append({'name': f'm3-{i}', 'code': g.code.hex(), 'rip': hex(CODE), 'gpr': [hex(x) for x in gpr], 'rflags': hex(rng.choice([0, 0x8d5])),
                    'memory': [{'addr': hex(DEV), 'data': data.hex()}], 'insns': g.insns, 'fsbase': hex(fs), 'gsbase': hex(gs), 'asm': g.lines})
    # Fixed encodings whose prefixes a decoder can get wrong: REX before 66 (REX ignored: a 16-bit MOV), 66 before REX.W,
    # REX and legacy byte registers, a 16-bit immediate, a 16-bit moffs. Each at [rbx] = DEV + 0x10.
    for name, code, width in (('rex-before-66', '48668b03', 16), ('66-rex-w-imm', '6648c70378563412', 64), ('bpl-store', '40882b', 8),
                              ('ch-store', '882b', 8), ('imm16', '66c7037856', 16), ('moffs16', '66a11002200000000000', 16)):
        gpr = [0x1111_1111_1111_1111 * (i + 1) & M64 for i in range(16)]
        gpr[BASE], gpr[4] = DEV + 0x10, 0x7f0000
        # SDM Vol.2 2.2.1: a REX prefix not immediately before the opcode is ignored (`48 66 8b 03` is MOV AX, [RBX]: the
        # device bytes 10H, 11H into AX, the rest of RAX kept).
        sdm = {'sdm_rax': gpr[0] & ~0xffff | 0x1110, 'sdm_width': 2} if name == 'rex-before-66' else {}
        out.append(sdm | {'name': f'm3-{name}', 'code': code, 'rip': hex(CODE), 'gpr': [hex(x) for x in gpr], 'rflags': '0x0',
                    'memory': [{'addr': hex(DEV), 'data': (bytes(range(256)) * 8).hex()}], 'insns': [{'op': 'mov', 'width': width}],
                    'fsbase': '0x0', 'gsbase': '0x0', 'asm': [code]})
    return out


def corpus(a, host, runtime, report):
    import mmio_model
    progs = corpus_programs(a.programs, a.seed)
    failures = []
    def one(job):
        p, block, cpl = job
        text = vm.description(dict(p, memory=[]) | ({'cpl': cpl})) + mmio_lines(bytes.fromhex(p['memory'][0]['data']))
        rc, out, err = driver(host, runtime, a.fexc, text, a.out / 'corpus' / f"{p['name']}-{block}-{cpl}", [block] if block else [])
        if out is None: return [f'driver {rc}: {err}']
        diffs = [] if out['stop'] == 'reached' else [f"stopped {out['stop']} {out['reason']}"]
        got = [int(x, 0) for x in out['gpr']]
        # No MOV-family instruction writes a flag: the status flags are the program's own.
        if int(out['rflags'], 0) & FLAGS != int(p['rflags'], 0) & FLAGS: diffs.append(f"rflags {out['rflags']} != {p['rflags']} (status flags kept)")
        gpr = [int(x, 0) for x in p['gpr']]
        log = [(e[1], e[2], e[3], int(e[4], 0)) for e in out['devices'][0]['log']]
        try:
            model = mmio_model.run(bytes.fromhex(p['code']), CODE, gpr, int(p['fsbase'], 0), int(p['gsbase'], 0), DEV,
                                   bytes.fromhex(p['memory'][0]['data']) + bytes(0x800))
        except ValueError:      # the model refuses a prefix after REX (its documented choice): the SDM's result, one 2-byte load
            want = dict(enumerate(gpr)) | {0: p['sdm_rax']}
            diffs += [f'{REGS[k]} {got[k]:#x} != SDM {v:#x}' for k, v in want.items() if got[k] != v]
            if int(out['rip'], 0) != CODE + len(bytes.fromhex(p['code'])): diffs.append(f"rip {out['rip']} != the instruction's end")
            if out['memory'][0]['data'] != p['memory'][0]['data']: diffs.append('device bytes changed by a load')
            one = (0x10, p['sdm_width'], 0, p['sdm_rax'] & 0xffff)
            ok = log == [one] and out['mmio']['completed'] == 1
            return diffs + ([] if ok else [f'device log {log} != [{one}] (SDM)'])
        if log != [tuple(x) for x in model['accesses']]: diffs.append(f"device log {log} != model {model['accesses']}")
        if model['gpr'] != got: diffs.append(f"model registers differ: {[(REGS[k], hex(g), hex(w)) for k, (g, w) in enumerate(zip(got, model['gpr'])) if g != w]}")
        if model['rip'] != int(out['rip'], 0): diffs.append(f"rip {out['rip']} != model {model['rip']:#x}")
        if model['device_bytes'][:0x800].hex() != out['memory'][0]['data']: diffs.append('model device bytes differ')
        if out['mmio']['completed'] != len(model['accesses']): diffs.append(f"completed {out['mmio']['completed']} != {len(model['accesses'])}")
        return diffs
    jobs = [(p, b, c) for p in progs for b in (None, 1) for c in (3, 0)]
    with cf.ThreadPoolExecutor(a.parallel) as pool:
        for (p, b, c), diffs in zip(jobs, pool.map(one, jobs)):
            if diffs: failures.append(f"{p['name']} block={b} cpl={c}: {'; '.join(diffs)[:600]}")
    report['corpus'] = {'names': [(f"{p['name']} block={b} cpl={c}", f"{p['name']} block={b} cpl={c}: ") for p, b, c in jobs], 'programs': len(progs), 'runs': len(jobs), 'accesses': sum(len(p['insns']) for p in progs), 'failures': failures}
    return failures


# ---- faults, refusals, CLFLUSH ---------------------------------------------------------------------------------------
def regs(**kw):
    g = [0] * 16; g[BASE], g[4] = DEV, 0x3e8000
    for k, v in kw.items(): g[REGS.index(k)] = v & M64
    return 'gpr ' + ' '.join(hex(x) for x in g)


def touched(out):
    d = out['devices'][0]
    return sum(d['reads']) + sum(d['writes'])


def fault_cases():
    """(name, description, check(out) -> problems). Faults: vector, CR2, error at the instruction, device untouched."""
    asm, cases = ref.assemble, []
    def delivered(vec, cr2, err, at=CODE):
        def check(out):
            p = []
            if out['stop'] != 'guest_fault': p.append(f"stop {out['stop']} {out['reason']}")
            elif [int(x, 0) for x in out['fault']] != [vec, cr2, err, at]: p.append(f"fault {out['fault']} != {[vec, cr2, err, at]}")
            if touched(out): p.append('device touched')
            return p
        return check
    def completed(n, **want):
        def check(out):
            p = [] if out['stop'] == 'reached' else [f"stop {out['stop']} {out['reason']}"]
            if touched(out) != n or out['mmio']['completed'] != n: p.append(f"device accesses {touched(out)}, completed {out['mmio']['completed']} != {n}")
            for k, v in want.items():
                if int(out['gpr'][REGS.index(k)], 0) != v: p.append(f"{k} {out['gpr'][REGS.index(k)]} != {v:#x}")
            return p
        return check
    def case(name, text, check, extra='', cpl=3, gpr=None, rflags=0):
        code = asm(text)
        cases.append((f'fault-{name}', f'rip {CODE:#x}\nrflags {rflags:#x}\ncpl {cpl}\n{gpr or regs()}\ncode {code.hex()}\n{mmio_lines(bytes(16))}{extra}', check))
    load, store = 'mov eax, dword ptr [rbx + 8]', 'mov dword ptr [rbx + 8], eax'
    case('np-load', load, delivered(14, DEV + 8, 4), f'unmap {DEV:#x}\n')
    case('np-store', store, delivered(14, DEV + 8, 6), f'unmap {DEV:#x}\n')
    case('np-load-cpl0', load, delivered(14, DEV + 8, 0), f'unmap {DEV:#x}\n', cpl=0)
    case('supervisor-load', load, delivered(14, DEV + 8, 5), f'entry {DEV:#x} 1 clear 4\n')
    case('supervisor-store', store, delivered(14, DEV + 8, 7), f'entry {DEV:#x} 1 clear 4\n')
    case('supervisor-cpl0', load + '\nmov ecx, 1', completed(1, rcx=1), f'entry {DEV:#x} 1 clear 4\n', cpl=0)
    case('readonly-store', store, delivered(14, DEV + 8, 7), f'readonly {DEV:#x}\n')
    case('readonly-store-cpl0-wp', store, delivered(14, DEV + 8, 3), f'readonly {DEV:#x}\n', cpl=0)
    case('readonly-load', load + '\nmov ecx, 1', completed(1, rcx=1), f'readonly {DEV:#x}\n')
    case('reserved-bit', load, delivered(14, DEV + 8, 0xd), f'entry {DEV:#x} 1 set 0x8000000000000\n')
    case('pde-not-present', load, delivered(14, DEV + 8, 4), f'entry {DEV:#x} 2 clear 1\n')
    case('noncanonical', 'mov eax, dword ptr [rcx]', delivered(13, 0, 0), gpr=regs(rcx=0x8000_0000_0000_0000))
    case('noncanonical-stack', 'mov eax, dword ptr [rbp + 8]', delivered(12, 0, 0), gpr=regs(rbp=0x8000_0000_0000_0000))
    # A crossing access whose second page is not mapped: #PF there (both pages walked before any device access).
    case('crossing-np', 'mov rax, qword ptr [rbx + 0xffc]', delivered(14, NEXT, 4))
    case('clflush', 'clflush byte ptr [rbx + 8]\nmov ecx, 1', completed(0, rcx=1))
    # Priority before refusal: RMW, LOCK and XCHG forms (refused on device pages) on a read-only page are #PF(7) first.
    for name, text in (('add', 'add dword ptr [rbx + 8], eax'), ('lock-add', 'lock add dword ptr [rbx + 8], eax'), ('xchg', 'xchg dword ptr [rbx + 8], eax')):
        case(f'readonly-{name}', text, delivered(14, DEV + 8, 7), f'readonly {DEV:#x}\n')
    # Identical device accesses back to back in one block: none merged or dropped (counter 0 then 1; sequence 0 then 1).
    def twice(out):
        p = completed(4, rax=0, rcx=1)(out)
        d = out['devices'][0]
        if d['order_errors'] or [e[:4] for e in d['log']] != [[0, 0xf00, 4, 0], [0, 0xf00, 4, 0], [0, 0xf08, 8, 1], [0, 0xf08, 8, 1]]:
            p.append(f"log {d['log']} order errors {d['order_errors']}")
        return p
    case('back-to-back', 'mov eax, dword ptr [rbx + 0xf00]\nmov ecx, dword ptr [rbx + 0xf00]\n'
         'mov qword ptr [rbx + 0xf08], 0\nmov qword ptr [rbx + 0xf08], 1', twice)
    case('clflush-np', 'clflush byte ptr [rbx + 8]', delivered(14, DEV + 8, 4), f'unmap {DEV:#x}\n')
    # #AC (X2): CR0.AM at CPL 0, RFLAGS.AC, then CPL 3: misaligned #AC(0) before the device; aligned completes.
    head = asm('mov rax, cr0\nbts rax, 18\nmov cr0, rax\nxor eax, eax')
    for name, text, check in (('ac-misaligned', 'mov ecx, dword ptr [rbx + 2]', delivered(17, 0, 0, CODE + len(head) + 1)),
                              ('ac-aligned', 'mov ecx, dword ptr [rbx + 4]\nmov edx, 1', completed(1, rdx=1))):
        code = head + b'\x90' + asm(text)
        cases.append((f'fault-{name}', f'rip {CODE:#x}\nrflags 0x40000\ncpl 0\nswitch {CODE + len(head):#x} 3\n{regs()}\ncode {code.hex()}\n{mmio_lines(bytes(16))}', check))
    return cases


def refusal_cases():
    asm, cases = ref.assemble, []
    def refused(why):
        def check(out):
            p = []
            if (out['stop'], out['reason'].split()[0]) != ('resident', 'unsupported_mmio'): p.append(f"stop {out['stop']} {out['reason']}")
            if out['mmio']['status'] != why: p.append(f"status {out['mmio']['status']} != {why}")
            if int(out['rip'], 0) != CODE: p.append(f"rip {out['rip']}")
            if touched(out): p.append('device touched')
            return p
        return check
    forms = [('add', 'add dword ptr [rbx + 8], eax', 'form'), ('cmp', 'cmp eax, dword ptr [rbx + 8]', 'form'),
             ('test', 'test byte ptr [rbx + 8], 1', 'form'), ('inc', 'inc qword ptr [rbx + 8]', 'form'),
             ('bt', 'bt dword ptr [rbx + 8], ecx', 'form'), ('bts', 'bts dword ptr [rbx + 8], 3', 'form'),
             ('cmpxchg', 'cmpxchg dword ptr [rbx + 8], ecx', 'form'), ('setcc', 'sete byte ptr [rbx + 8]', 'form'),
             ('push', 'push qword ptr [rbx + 8]', 'form'), ('pop', 'pop qword ptr [rbx + 8]', 'form'),
             ('movnti', 'movnti dword ptr [rbx + 8], eax', 'form'), ('call', 'call qword ptr [rbx + 8]', 'form'),
             ('movsb', 'lea rsi, [rbx + 8]\nlea rdi, [rsp - 64]', None), ('lodsd', 'lea rsi, [rbx + 8]', None),
             ('lock-add', 'lock add dword ptr [rbx + 8], eax', 'atomic'), ('lock-xadd', 'lock xadd qword ptr [rbx + 8], rcx', 'atomic'),
             ('xchg', 'xchg dword ptr [rbx + 8], eax', 'atomic'), ('lock-cmpxchg', 'lock cmpxchg dword ptr [rbx + 8], ecx', 'atomic'),
             ('crossing-load', 'mov rax, qword ptr [rbx - 4]', 'crossing'), ('crossing-store', 'mov qword ptr [rbx - 4], rax', 'crossing'),
             ('crossing-store2', 'mov word ptr [rbx - 1], ax', 'crossing'),
             ('crossing-out-load', 'mov rax, qword ptr [rbx + 0xffc]', 'crossing'), ('crossing-out-store', 'mov dword ptr [rbx + 0xffe], eax', 'crossing')]
    for name, text, why in forms:
        extra = f'region {NEXT if "-out-" in name else PREV:#x} 0x1000\n' if name.startswith('crossing') else ''
        if why is None:     # string forms: the set-up runs first, then the string instruction is the one refused
            setup = asm(text)
            body = setup + asm('movsb' if name == 'movsb' else 'lodsd')
            code_at = CODE + len(setup)
            def check(out, code_at=code_at):
                p = refused('form')(dict(out, rip=hex(CODE)))
                if int(out['rip'], 0) != code_at: p.append(f"rip {out['rip']} != {code_at:#x}")
                return p
            cases.append((f'refuse-{name}', f'rip {CODE:#x}\nrflags 0\n{regs()}\ncode {body.hex()}\n{mmio_lines(bytes(16))}region 0x3e0000 0x10000\n', check))
            continue
        cases.append((f'refuse-{name}', f'rip {CODE:#x}\nrflags 0\n{regs()}\ncode {asm(text).hex()}\n{mmio_lines(bytes(16))}{extra}region 0x3e0000 0x10000\n', refused(why)))
    for name, text in (('movups', 'movups xmm0, xmmword ptr [rbx]'), ('movq', 'movq xmm0, qword ptr [rbx + 8]'), ('movd-store', 'movd dword ptr [rbx + 8], xmm1')):
        cases.append((f'refuse-{name}', f'rip {CODE:#x}\nrflags 0\nsse 1\n{regs()}\ncode {asm(text).hex()}\n{mmio_lines(bytes(16))}', refused('form')))
    def unassigned(out):
        p = []
        if (out['stop'], out['reason'].split()[0]) != ('resident', 'unsupported_mmio'): p.append(f"stop {out['stop']} {out['reason']}")
        if out['mmio']['status'] != 'unassigned' or int(out['rip'], 0) != CODE: p.append(f"{out['mmio']} rip {out['rip']}")
        return p
    cases.append(('refuse-device', f'rip {CODE:#x}\nrflags 0\n{regs()}\ncode {asm("mov eax, dword ptr [rbx + 0xffc]").hex()}\n{mmio_lines(bytes(16))}',
                  lambda out: refused('device')(out)))
    # L3: an unassigned page stops only under the strict switch (the unassigned rule is `unassigned_cases`).
    cases.append(('refuse-unassigned', f'rip {CODE:#x}\nrflags 0\n{regs()}\ncode {asm("mov eax, dword ptr [rbx + 8]").hex()}\n'
                  f'mmio {DEV:#x} {GPA:#x} unassigned\nmmio 0x210000 {GPA + 0x10000:#x}\n', unassigned, ['--strict-unassigned']))
    return cases


def unassigned_cases():
    """L3, the owner's unassigned rule on a page no device claims: every MOV form with a completion record reads all-ones at
    its width (merged as x86 merges: 8/16-bit keep the rest, 32-bit zero-extends, MOVZX/MOVSX/MOVSXD extend) and has its
    stores ignored, each access counted for the page; every other form keeps its typed refusal (M3's: `form`, `atomic`,
    `site`, `crossing`, `system`), the page untouched."""
    asm, cases = ref.assemble, []
    page = f'mmio {DEV:#x} {GPA:#x} unassigned\n'
    movs = [('mov al, byte ptr [rbx + 8]', 'rax', 0x1111_1111_1111_11ff), ('mov cx, word ptr [rbx + 8]', 'rcx', 0x2222_2222_2222_ffff),
            ('mov edx, dword ptr [rbx + 8]', 'rdx', 0xffff_ffff), ('mov rbp, qword ptr [rbx + 8]', 'rbp', M64),
            ('movzx r8d, byte ptr [rbx + 8]', 'r8', 0xff), ('movsx r9, word ptr [rbx + 8]', 'r9', M64),
            ('movsxd r10, dword ptr [rbx + 8]', 'r10', M64), ('mov ah, byte ptr [rbx + 9]', 'rax', 0x1111_1111_1111_ffff),
            ('movzx r14, word ptr [rbx + 0xffe]', 'r14', 0xffff),
            ('mov dword ptr [rbx + 8], 0x12345678', None, None), ('mov qword ptr [rbx + 16], r15', None, None),
            ('mov byte ptr [rbx + 24], ah', None, None), ('mov r11, qword ptr [rbx + 8]', 'r11', M64),
            (f'movabs eax, dword ptr [{DEV + 8:#x}]', 'rax', 0xffff_ffff)]
    want = {r: v for _, r, v in movs if r}
    # Reads are counted per shadow fill (one: the page's all-ones shadow serves every later read), writes per access.
    reads, writes = 1, sum(1 for _, r, _ in movs if not r)
    def rule(out):
        p = [] if out['stop'] == 'reached' else [f"stop {out['stop']} {out['reason']}"]
        p += [f"{k} {out['gpr'][REGS.index(k)]} != {v:#x}" for k, v in want.items() if int(out['gpr'][REGS.index(k)], 0) != v]
        if out.get('unassigned_pages') != [{'page': f'{GPA:#x}', 'reads': reads, 'writes': writes}]: p.append(f"counts {out.get('unassigned_pages')}")
        return p
    init = regs(rax=0x1111_1111_1111_1111, rcx=0x2222_2222_2222_2222, rdx=0x3333_3333_3333_3333, rbp=5, r15=7)
    cases.append(('rule-movs', f'rip {CODE:#x}\nrflags 0\n{init}\ncode {asm(chr(10).join(t for t, _, _ in movs)).hex()}\n{page}', rule))
    def stop(status, counted=None):
        def check(out):
            p = []
            if (out['stop'], out['reason'].split()[0], out.get('mmio', {}).get('status')) != ('resident', 'unsupported_mmio', status):
                p.append(f"stop {out['stop']} {out['reason']} {out.get('mmio')}")
            if int(out['rip'], 0) != CODE: p.append(f"rip {out['rip']}")
            if out.get('unassigned_pages') != counted: p.append(f"counted {out.get('unassigned_pages')} != {counted}")
            return p
        return check
    # Every other read form runs natively on the all-ones shadow (CMP, PUSH m, a load crossing into RAM: all-ones, then RAM).
    reads_text = 'cmp eax, dword ptr [rbx + 8]\nsete cl\npush qword ptr [rbx + 8]\npop rdx\nmov rsi, qword ptr [rbx + 0xffc]'
    def native(out):
        p = [] if out['stop'] == 'reached' else [f"stop {out['stop']} {out['reason']}"]
        g = {r: int(out['gpr'][REGS.index(r)], 0) for r in ('rcx', 'rdx', 'rsi')}
        if g != {'rcx': 1, 'rdx': M64, 'rsi': 0xffff_ffff}: p.append(f'{g}')
        if out.get('unassigned_pages') != [{'page': f'{GPA:#x}', 'reads': 1, 'writes': 0}]: p.append(f"counts {out.get('unassigned_pages')}")
        return p
    cases.append(('rule-reads', f'rip {CODE:#x}\nrflags 0\n{regs(rax=0xffff_ffff)}\ncode {asm(reads_text).hex()}\n{page}region {NEXT:#x} 0x1000\nregion 0x3e0000 0x10000\n', native))
    for name, text, why in (('add', 'add dword ptr [rbx + 8], eax', 'form'), ('pop', 'pop qword ptr [rbx + 8]', 'form'),
                            ('lock-add', 'lock add dword ptr [rbx + 8], eax', 'atomic'),
                            ('xchg', 'xchg dword ptr [rbx + 8], eax', 'atomic'), ('crossing', 'mov qword ptr [rbx + 0xffc], rax', 'crossing'),
                            ('lgdt', 'lgdt [rbx + 8]', 'system')):
        cpl = 0 if name == 'lgdt' else 3
        cases.append((f'rule-refuse-{name}', f'rip {CODE:#x}\nrflags 0\ncpl {cpl}\n{regs()}\ncode {asm(text).hex()}\n{page}region {NEXT:#x} 0x1000\nregion 0x3e0000 0x10000\n', stop(why)))
    cases.append(('strict-load', f'rip {CODE:#x}\nrflags 0\n{regs()}\ncode {asm("mov eax, dword ptr [rbx + 8]").hex()}\n{page}', stop('unassigned', [{'page': f'{GPA:#x}', 'reads': 1, 'writes': 0}]), ['--strict-unassigned']))
    cases.append(('strict-store', f'rip {CODE:#x}\nrflags 0\n{regs()}\ncode {asm("mov dword ptr [rbx + 8], eax").hex()}\n{page}', stop('unassigned', [{'page': f'{GPA:#x}', 'reads': 0, 'writes': 1}]), ['--strict-unassigned']))
    return cases


def run_cases(a, host, runtime, cases, report, key):
    failures, rows = [], []
    def one(job):
        (name, text, check, *extra), block = job
        rc, out, err = driver(host, runtime, a.fexc, text, a.out / key / f'{name}-{block}', ([block] if block else []) + list(*extra))
        return (name, block, [f'driver {rc}: {err}'] if out is None else check(out))
    jobs = [(c, b) for c in cases for b in (None, 1)]
    with cf.ThreadPoolExecutor(a.parallel) as pool:
        for name, block, problems in pool.map(one, jobs):
            rows.append({'name': name, 'block': block, 'problems': problems})
            if problems: failures.append(f'{name} block={block}: {"; ".join(problems)}')
    report[key] = {'names': [(f"{r['name']} block={r['block']}", f"{r['name']} block={r['block']}: ") for r in rows], 'cases': len(cases), 'runs': len(jobs), 'failures': failures}
    return failures


# ---- kicks (exactly once under random stops, 1-4 vCPUs) ----------------------------------------------------------------
def kick_program(n, iterations):
    """Each vCPU: rcx iterations of a counter read (r10 counts values not above the previous one) and a sequence write
    of its iteration number (r9)."""
    body = ref.assemble(f'''
        mov r11, -1
    1:  mov eax, dword ptr [rbx + {0xf00}]
        lea r12, [r11 + 1]
        cmp rax, r12
        jae 2f
        inc r10
    2:  mov r11, rax
        mov qword ptr [rbx + {0xf08}], r9
        inc r9
        dec rcx
        jnz 1b
        cmp r11, r11''')
    text = f'body {CODE:#x} {body.hex()}\n{mmio_lines()}'
    for v in range(n):
        text += f'cpu\nrip {CODE:#x}\nrflags 0\n{regs(rcx=iterations)}\n'
    return text


def kicks(a, host, runtime, report):
    failures, runs = [], []
    for n in a.cpus:
        for block in (None, 1):
            extra = [x for v in range(n) for x in ('--kick-vcpu', v)] + ['--kicks', a.kicks] + ([block] if block else [])
            rc, out, err = driver(host, runtime, a.fexc, kick_program(n, a.iterations), a.out / 'kicks' / f'{n}-{block}', extra)
            problems = []
            if out is None: problems.append(f'driver {rc}: {err}')
            else:
                dev = out['devices'][0]
                for v, c in enumerate(out['cpus']):
                    if c['stop'] != 'reached': problems.append(f"cpu{v} stop {c['stop']} {c['reason']}")
                    g = [int(x, 0) for x in c['gpr']]
                    if g[9] != a.iterations or g[10] != 0: problems.append(f'cpu{v} r9 {g[9]} r10 {g[10]}')
                    if dev['reads'][v] != a.iterations or dev['writes'][v] != a.iterations or c['mmio']['completed'] != 2 * a.iterations:
                        problems.append(f"cpu{v} device reads {dev['reads'][v]} writes {dev['writes'][v]} completed {c['mmio']['completed']} != {a.iterations}")
                    problems += [f'cpu{v} {p}' for p in kick_checks(c, a.kicks)]
                if dev['order_errors']: problems.append(f"{dev['order_errors']} order errors")
                stops = [c['kicks']['stops'] for c in out['cpus']]
                runs.append({'cpus': n, 'block': block, 'stops': stops})
            if problems: failures.append(f'kicks n={n} block={block}: {"; ".join(problems)[:800]}')
    report['kicks'] = {'runs': runs, 'iterations': a.iterations, 'kicks': a.kicks, 'failures': failures}
    return failures


def contain(a, host, runtime, report):
    code = ref.assemble('mov eax, dword ptr [rbx + 8]\nmov ecx, 1')
    rc, out, err = driver(host, runtime, a.fexc, f'rip {CODE:#x}\nrflags 0\n{regs(rax=0x1234)}\ncode {code.hex()}\n{mmio_lines(bytes(16))}', a.out / 'contain', ['--tamper', 'mmio'])
    problems = []
    if out is None: problems.append(f'driver {rc}: {err}')
    else:
        if (out['stop'], out['reason'].split()[0], out['tampered']) != ('resident', 'bad_reply', True): problems.append(f"stop {out['stop']} {out['reason']} tampered {out['tampered']}")
        if int(out['rip'], 0) != CODE or int(out['gpr'][0], 0) != 0x1234 or out['mmio']['completed'] != 0: problems.append(f"committed: rip {out['rip']} rax {out['gpr'][0]} {out['mmio']}")
    report['contain'] = {'failures': problems}
    return [f'contain: {p}' for p in problems]


def flush_return(a, host, runtime, report):
    """Rewrite the first counter read while the only vCPU is stopped in the host. A classification
    retries the changed instruction. A committed read finishes once, using its original destination."""
    names, failures = [], []
    for phase, claimed, shadow in [('page', True, False), ('page', False, False),
                                   ('page', True, True), ('device', True, False)]:
        prefix = ref.assemble('mov dr0, rax\nadd rdx, 3\nmov eax, 0x12345678'
                              + ('\nmov ecx, ss\nmov ss, ecx' if shadow else ''))
        target = CODE + len(prefix)
        code = prefix + ref.assemble('mov eax, [rbx]\nmov r14d, [rbx]\ninc r9')
        text = (f'identity\nrip {CODE:#x}\ncpl 0\nrflags 0\n{regs(rax=target, rbx=GPA + 0xf00, rdx=13, r9=0)}'
                f'\ncode {code.hex()}\nmmio {GPA:#x} {GPA:#x} unassigned\n')
        for block in (None, 1):
            name = f"{phase}-{'claimed' if claimed else 'unassigned'}{'-mov-ss' if shadow else ''}-{'one' if block else 'default'}"
            names.append((name, name))
            extra = ['--rewrite-mmio', phase] + (['--device-at', hex(GPA)] if claimed else []) + ([block] if block else [])
            rc, out, err = driver(host, runtime, a.fexc, text, a.out / name, extra)
            if rc or not out:
                failures.append(f'{name}: driver {rc}: {err}')
                continue
            reads = [(e[1], e[2], e[3], int(e[4], 0)) for d in out.get('devices', []) for e in d['log']]
            gpr = [int(x, 0) for x in out['gpr']]
            got = (out['stop'], int(out['rip'], 0), out['tampered'], gpr[0], gpr[2], gpr[9], gpr[14],
                   out.get('mmio', {}).get('completed', 0), reads)
            completed = (2 if phase == 'device' else 1) if claimed else 0
            second = (1 if phase == 'device' else 0) if claimed else 0xffffffff
            want = ('reached', CODE + len(code), True, 0 if phase == 'device' else 16, 16, 1, second,
                    completed, [(0xf00, 4, 0, i) for i in range(completed)])
            if got != want:
                failures.append(f'{name}: observed {got}, expected {want}')
    # A watched RAM access earlier in the same instruction (`cmpsb` reading `[rdi]` before `[rsi]`)
    # must not leave stale provisional watchpoint hits when the classification flush discards and steps it.
    prefix = ref.assemble('mov dr0, rax\nmovzx ecx, byte ptr [rdi]\nmov dr1, rdi\nmov ecx, 0x300004\nmov dr7, rcx\nmov eax, 0x12345678')
    target = CODE + len(prefix)
    code = prefix + bytes.fromhex('a690') + ref.assemble('inc r9')
    text = (f'identity\nrip {CODE:#x}\ncpl 0\nrflags 0\n{regs(rax=target, rdi=0x240000, rsi=GPA + 0xf00, rdx=16, r9=0)}'
            f'\ncode {code.hex()}\nmemory 0x240000 01\nmmio {GPA:#x} {GPA:#x} unassigned\n')
    for block in (None, 1):
        name = f"page-cmpsb-watch-{'one' if block else 'default'}"
        names.append((name, name))
        extra = ['--rewrite-mmio', 'page'] + ([block] if block else [])
        rc, out, err = driver(host, runtime, a.fexc, text, a.out / name, extra)
        if rc or not out:
            failures.append(f'{name}: driver {rc}: {err}')
            continue
        gpr = [int(x, 0) for x in out['gpr']]
        got = (out['stop'], int(out['rip'], 0), out['tampered'], gpr[0], gpr[9])
        want = ('reached', CODE + len(code), True, 16, 1)
        if got != want:
            failures.append(f'{name}: observed {got}, expected {want}')

    # S3b 2-vCPU Case A: away vCPU 1 held on non-claimed ReplyKind::Page while the faulting load itself is patched in RAM & vCPU 0 fills cache.
    chain, jumps = 0x180000, b'\x74\x00' * 81_920 + bytes.fromhex('49ffc7c3')
    sig, go = 0x3d1000, 0x3d1008
    c0 = ref.assemble(
        f'1: pause\ncmp qword ptr [{go:#x}], 1\njne 1b\n'
        f'mov eax, {chain:#x}\ncall rax\nmov eax, {chain:#x}\ncall rax\n'
        f'mov qword ptr [{go:#x}], 2\n'
    )
    c1_pre = ref.assemble(f'mov r14d, 0xdeadbeef\nmov qword ptr [{sig:#x}], 1\n')
    target = (CODE + 0x2000) + len(c1_pre)
    # `mov r14d, dword ptr [rbx]; nop; nop; nop` (6 bytes) -> patched in RAM while held to `mov r14d, 0x13572468`.
    c1_load = bytes.fromhex('448b33909090')
    c1 = c1_pre + c1_load + ref.assemble('mov r15d, r14d\n')
    text = (
        f'identity\nregion 0x3d0000 0x4000\n'
        f'body {CODE:#x} {c0.hex()}\nbody {CODE + 0x2000:#x} {c1.hex()}\nbody {chain:#x} {jumps.hex()}\n'
        f'mmio {GPA:#x} {GPA:#x} unassigned\n'
        f'cpu\nrip {CODE:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{regs(rsp=0x3d3800)}\n'
        f'cpu\nrip {CODE + 0x2000:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{regs(rsp=0x3d3000, rbx=GPA + 0xf00)}\n'
    )
    names.append(('page-catchup', 'page-catchup'))
    rc, out, err = driver(host, runtime, a.fexc, text, a.out / 'page-catchup',
                          ['--code-cache', str(2 << 20), '--s3b-test', f'page-catchup,{sig:x},{go:x},{target:x}'],
                          env={**os.environ, 'NATEMU_STORE_CODE_LIMIT': '524288'})
    if rc or not out or len(out.get('cpus', [])) != 2:
        failures.append(f'page-catchup: driver {rc}: {err}')
    else:
        s3b = _parse_kv_json(err, 's3b: ')
        cpus = out['cpus']
        g1 = [int(x, 0) for x in cpus[1]['gpr']]
        if any(c['stop'] != 'reached' for c in cpus):
            failures.append(f"page-catchup: stops {[(c['stop'], c['reason']) for c in cpus]}")
        elif (g1[14], g1[15]) != (0x13572468, 0x13572468):
            failures.append(f'page-catchup: cpu1 executed stale load, gpr={(hex(g1[14]), hex(g1[15]))}')
        elif not s3b or s3b.get('gen_at_hold') != s3b.get('bjoins_before'):
            failures.append(f'page-catchup: barrier_leave_host mutated generation: {s3b}')
        elif (
            cpus[0]['stats']['k1']['barrier_requests'] < 1
            or cpus[1]['stats']['k1']['barrier_joins'] <= s3b['bjoins_before']
        ):
            failures.append(
                f"page-catchup: barrier counts req={cpus[0]['stats']['k1']['barrier_requests']} "
                f"join={cpus[1]['stats']['k1']['barrier_joins']} before={s3b['bjoins_before']}"
            )

    # S3b 2-vCPU Case B: deferred TestDevice MMIO polling with Header invariant, barrier release & PAGE_BLOCKS death.
    hooks_host, hooks_runtime = _hooks(a)
    d_sig, d_go, d_cmd, d_code = 0x3d1000, 0x3d1008, 0x3d1010, 0x120000
    dc0 = ref.assemble(
        f'1: pause\ncmp qword ptr [{d_cmd:#x}], 1\njne 1b\n'
        f'mov eax, {chain:#x}\ncall rax\nmov eax, {chain:#x}\ncall rax\n'
        f'mov qword ptr [{d_cmd:#x}], 2\n'
        f'2: pause\ncmp qword ptr [{d_cmd:#x}], 3\njne 2b\n'
        f'mov dword ptr [{d_code + 1:#x}], 0x22222222\n'
        f'mov qword ptr [{d_cmd:#x}], 4\n'
    )
    dc1 = ref.assemble(
        f'mov eax, {d_code:#x}\ncall rax\nmov r12d, eax\n'
        f'mov qword ptr [{d_sig:#x}], 1\n'
        f'1: pause\ncmp qword ptr [{d_go:#x}], 1\njne 1b\n'
        f'mov eax, dword ptr [rbx]\nmov r13d, eax\n'
        f'mov eax, {d_code:#x}\ncall rax\nmov r14d, eax\n'
    )
    dtext = (
        f'identity\nregion 0x3d0000 0x4000\nregion {d_code:#x} 0x1000\n'
        f'memory {d_code:#x} b811111111c3\n'
        f'body {CODE:#x} {dc0.hex()}\nbody {CODE + 0x2000:#x} {dc1.hex()}\nbody {chain:#x} {jumps.hex()}\n'
        f'mmio {GPA:#x} {GPA:#x} unassigned\n'
        f'cpu\nrip {CODE:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{regs(rsp=0x3d3800)}\n'
        f'cpu\nrip {CODE + 0x2000:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{regs(rsp=0x3d3000, rbx=GPA + 0xf00)}\n'
    )
    names.append(('deferred-device', 'deferred-device'))
    rc, out, err = driver(hooks_host, hooks_runtime, a.fexc, dtext, a.out / 'deferred-device',
                          ['--code-cache', str(2 << 20), '--device-at', hex(GPA),
                           '--s3b-test', f'deferred-device,{d_sig:x},{d_go:x},{d_cmd:x},{d_code:x}'],
                          env={**os.environ, 'NATEMU_STORE_CODE_LIMIT': '524288'})
    if rc or not out or len(out.get('cpus', [])) != 2:
        failures.append(f'deferred-device: driver {rc}: {err}')
    else:
        s3b = _parse_kv_json(err, 's3b: ')
        cpus = out['cpus']
        g1 = [int(x, 0) for x in cpus[1]['gpr']]
        if not s3b or s3b.get('header_accesses_delta') != 0:
            failures.append(f'deferred-device: bad s3b report {s3b}')
        elif any(c['stop'] != 'reached' for c in cpus):
            failures.append(f"deferred-device: stops {[(c['stop'], c['reason']) for c in cpus]}")
        elif out['devices'][0]['reads'][1] != 1:
            failures.append(f"deferred-device: cpu1 reads={out['devices'][0]['reads'][1]} != 1")
        elif (g1[12], g1[13], g1[14]) != (0x11111111, 0, 0x22222222):
            failures.append(f'deferred-device: cpu1 gpr {(hex(g1[12]), hex(g1[13]), hex(g1[14]))}')
        elif cpus[1]['stats']['k1']['barrier_joins'] <= s3b['bjoins_before']:
            failures.append(f"deferred-device: cpu1 barrier_joins={cpus[1]['stats']['k1']['barrier_joins']} <= before={s3b['bjoins_before']}")

    # Finding 1: mixed RAM + unassigned (native mmio::ones and 32-bit interpret::Mem::check).
    # Test A/B/C native + Test D 32-bit compatibility mode via lgdt + retfq + jmp 0x10:done64.
    gdt_addr, gdtr_addr, stack32 = 0x240400, 0x240420, 0x240800
    gdt_bytes = b''.join(g.to_bytes(8, 'little') for g in (0, 0x00cf9b000000ffff, 0x00af9b000000ffff, 0x00cf93000000ffff))
    gdtr_bytes = (len(gdt_bytes) - 1).to_bytes(2, 'little') + gdt_addr.to_bytes(8, 'little')
    m_pre = ref.assemble(
        f'mov esi, 0x240f00\nmov edi, 0x241800\ncmpsd\npushfq\npop r8\n'
        f'mov esi, 0x241800\nmov edi, 0x240f00\ncmpsd\npushfq\npop r9\n'
        f'mov eax, dword ptr [0x240ffe]\n'
        f'mov rsp, {stack32:#x}\nlgdt [{gdtr_addr:#x}]\n'
        f'push 0x08\nlea rcx, [rip + 3]\npush rcx\nretfq\n'
    )
    c32_off = CODE + len(m_pre)
    # 32-bit code (matches offsets cleanly):
    # a1 fe 0f 24 00 (mov eax, [0x240ffe] crossing RAM+unassigned -> 0xffff1234), 89 c3 (mov ebx, eax),
    # 8b 15 00 18 24 00 (mov edx, [0x241800] unassigned -> 0xffffffff),
    # 03 1d 00 38 24 00 (add ebx, [0x243800] unassigned 2 -> 0xffff1233),
    # 89 c1 (mov ecx, eax -> 0xffff1234),
    # ea <done64:u32> 10 00 (jmp 0x10:done64)
    c32_body = bytes.fromhex(
        'a1fe0f2400' '89c3'
        '8b1500182400'
        '031d00382400'
        '89c1'
    )
    done64 = c32_off + len(c32_body) + 7
    c32 = c32_body + b'\xea' + done64.to_bytes(4, 'little') + (0x10).to_bytes(2, 'little')
    m_code = m_pre + c32
    m_text = (
        f'rip {CODE:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{regs(rsp=stack32)}\nregion 0x240000 0x1000\n'
        f'memory {gdt_addr:#x} {gdt_bytes.hex()}\nmemory {gdtr_addr:#x} {gdtr_bytes.hex()}\n'
        f'memory 0x240f00 ffffffff\nmemory 0x240ffe 3412\n'
        f'mmio 0x241000 0xfeb01000 unassigned\n'
        f'mmio 0x243000 0xfeb03000 unassigned\n'
        f'code {m_code.hex()}\n'
    )
    names.append(('mixed-ram-unassigned', 'mixed-ram-unassigned'))
    rc, out, err = driver(host, runtime, a.fexc, m_text, a.out / 'mixed-ram-unassigned')
    if rc or not out:
        failures.append(f'mixed-ram-unassigned: driver {rc}: {err}')
    else:
        g = [int(x, 0) for x in out['gpr']]
        if out['stop'] != 'reached' or (g[8] & 0x40) == 0 or (g[9] & 0x40) == 0:
            failures.append(f'mixed-ram-unassigned native failed: stop={out["stop"]} {out.get("reason")} rip={out.get("rip")} r8={hex(g[8])} r9={hex(g[9])}')
        elif g[1] != 0xffff1234 or g[2] != 0xffffffff or g[3] != 0xffff1233:
            failures.append(f'mixed-ram-unassigned interp failed: rcx={hex(g[1])} rdx={hex(g[2])} rbx={hex(g[3])}')

    # Part B: 2-vCPU warm all-ones + cold unassigned crossing with peer SHADOWS shootdown during classification, plus cold RAM/unassigned crossing.
    rp_sig1, rp_go0, rp_done1 = 0x3d1000, 0x3d1008, 0x3d1010
    rp_u0, rp_u1 = 0xfeb01000, 0xfeb02000
    rp_ram, rp_hole = 0x9f000, 0xa0000
    rp_c0 = ref.assemble(
        f'1: pause\ncmp qword ptr [{rp_go0:#x}], 1\njne 1b\n'
        f'mov rax, 0x1122334455667788\nlock xadd qword ptr [0x3d2ffc], rax\n'
        f'2: pause\ncmp qword ptr [{rp_go0:#x}], 2\njne 2b\n'
        f'lock xadd qword ptr [0x3d2ffc], rax\n'
    )
    rp_c1 = ref.assemble(
        f'mov rbx, {rp_u0:#x}\n'
        'mov eax, dword ptr [rbx]\n'
        f'mov qword ptr [{rp_sig1:#x}], 1\n'
        f'10: pause\ncmp qword ptr [{rp_done1:#x}], 1\njne 10b\n'
        'mov r12d, dword ptr [rbx + 0xffe]\n'
        f'mov qword ptr [{rp_sig1:#x}], 2\n'
        f'1: pause\ncmp qword ptr [{rp_done1:#x}], 2\njne 1b\n'
        f'mov r13d, dword ptr [{rp_ram + 0xffe:#x}]\n'
        f'2: pause\ncmp qword ptr [{rp_done1:#x}], 3\njne 2b\n'
    )
    rp_text = (
        f'identity\nregion 0x3d0000 0x4000\nregion {rp_ram:#x} 0x1000\nmemory {rp_ram + 0xffe:#x} 3412\n'
        f'mmio {rp_u0:#x} {rp_u0:#x} unassigned\nmmio {rp_u1:#x} {rp_u1:#x} unassigned\nmmio {rp_hole:#x} {rp_hole:#x} unassigned\n'
        f'body {CODE:#x} {rp_c0.hex()}\nbody {CODE + 0x2000:#x} {rp_c1.hex()}\n'
        f'cpu\nrip {CODE:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{regs(rsp=0x3d3800)}\n'
        f'cpu\nrip {CODE + 0x2000:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{regs(rsp=0x3d1800)}\n'
    )
    names.append(('readable-pages-retry', 'readable-pages-retry'))
    rc, out, err = driver(hooks_host, hooks_runtime, a.fexc, rp_text, a.out / 'readable-pages-retry',
                          ['--s3b-test', f'readable-pages-retry,{rp_sig1:x},{rp_go0:x},{rp_done1:x}'])
    if rc or not out or len(out.get('cpus', [])) != 2:
        failures.append(f'readable-pages-retry: driver {rc}: {err}')
    else:
        s3b = _parse_kv_json(err, 's3b: ')
        cpus = out['cpus']
        g1 = [int(x, 0) for x in cpus[1]['gpr']]
        if not s3b or s3b.get('page_holds') != 3:
            failures.append(f'readable-pages-retry: bad s3b {s3b}')
        elif any(c['stop'] != 'reached' for c in cpus):
            failures.append(f"readable-pages-retry: stops {[(c['stop'], c['reason']) for c in cpus]}")
        elif (g1[12], g1[13]) != (0xffffffff, 0xffff1234):
            failures.append(f'readable-pages-retry: gpr {(hex(g1[12]), hex(g1[13]))}')

    # Finding 2: INS split-lock exclusion across ReplyKind::Port return.
    ins_go0, ins_buf, ins_split = 0x3d1000, 0x240800, 0x240ffc
    ic0 = ref.assemble(
        f'1: pause\ncmp qword ptr [{ins_go0:#x}], 1\njne 1b\n'
        f'mov rax, 0x1122334455667788\nlock xadd qword ptr [{ins_split:#x}], rax\n'
    )
    ic1 = ref.assemble(f'mov dx, 0x220\nmov rdi, {ins_buf:#x}\ninsd\nmov eax, dword ptr [{ins_buf:#x}]\n')
    ins_text = (
        f'identity\nregion 0x3d0000 0x4000\nregion 0x240000 0x2000\n'
        f'body {CODE:#x} {ic0.hex()}\nbody {CODE + 0x2000:#x} {ic1.hex()}\n'
        f'cpu\nrip {CODE:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{regs(rsp=0x3d3800)}\n'
        f'cpu\nrip {CODE + 0x2000:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{regs(rsp=0x3d3000)}\n'
    )
    names.append(('ins-split', 'ins-split'))
    rc, out, err = driver(hooks_host, hooks_runtime, a.fexc, ins_text, a.out / 'ins-split',
                          ['--s3b-test', f'ins-split,{ins_go0:x},{ins_buf:x}'])
    if rc or not out or len(out.get('cpus', [])) != 2:
        failures.append(f'ins-split: driver {rc}: {err}')
    else:
        cpus = out['cpus']
        if any(c['stop'] != 'reached' for c in cpus):
            failures.append(f"ins-split: stops {[(c['stop'], c['reason']) for c in cpus]}")
        elif int(cpus[1]['gpr'][0], 0) != 0x55667788:
            failures.append(f"ins-split: cpu1 eax={cpus[1]['gpr'][0]} != 0x55667788")

    # Part C: 2-vCPU RET_FAR with RAM l0 + unassigned l1 while peer holds split lock over l0's RAM page.
    rf_go0, rf_slot = 0x11000, 0x9fffe
    rf_c0 = ref.assemble(
        'mov ecx, 0x1b\nrdmsr\nor eax, 0xc00\nwrmsr\n'
        'mov ecx, 0x80f\nmov eax, 0x1ff\nxor edx, edx\nwrmsr\n'
        'mov ecx, 0x830\nmov eax, 0x4602\nmov edx, 1\nwrmsr\n'
        f'1: pause\ncmp qword ptr [{rf_go0:#x}], 1\njne 1b\n'
        f'mov rax, 0x1122334455667788\nlock xadd qword ptr [0x9effc], rax\n'
    )
    # 16-bit real-mode AP starting at 0x0200:0x0000 (0x2000): mov ax, 0x9f00; mov ss, ax; mov sp, 0x0ffe; retf
    rf_c1 = bytes.fromhex('b8009f8ed0bcfe0fcb')
    rf_text = (
        f'identity\nregion 0x10000 0x4000\nregion 0x9e000 0x2000\nregion 0x100000 0x1000\nregion 0x2000 0x1000\n'
        f'mmio 0xa0000 0xa0000 unassigned\n'
        f'memory {rf_slot:#x} 0000\n'
        f'memory 0x2000 {rf_c1.hex()}\n'
        f'memory 0x100000 66b8eeee0000f4\n'
        f'memory 0x100007 66b842420000f4\n'
        f'body 0x20000 {rf_c0.hex()}\n'
        f'cpu\nrip 0x20000\ncpl 0\nnxe 0\nrflags 0\nif 0\n{regs(rsp=0x13800)}\n'
        f'cpu\nwait-for-sipi\n'
    )
    names.append(('retfar-split', 'retfar-split'))
    rc, out, err = driver(hooks_host, hooks_runtime, a.fexc, rf_text, a.out / 'retfar-split',
                          ['--s3b-test', f'retfar-split,{rf_go0:x},{rf_slot:x}'])
    if rc or not out or len(out.get('cpus', [])) != 2:
        failures.append(f'retfar-split: driver {rc}: {err}')
    else:
        cpus = out['cpus']
        if cpus[0]['stop'] != 'reached':
            failures.append(f"retfar-split: cpu0 stop {cpus[0]['stop']} {cpus[0]['reason']}")
        elif cpus[1]['stop'] != 'resident' or not cpus[1]['reason'].startswith('halted'):
            failures.append(f"retfar-split: cpu1 stop {cpus[1]['stop']} {cpus[1]['reason']}")
        elif int(cpus[1]['gpr'][0], 0) != 0x4242:
            failures.append(f"retfar-split: cpu1 observed torn/stale retf target eax={cpus[1]['gpr'][0]} != 0x4242")

    # Finding 3: Contended wait_mailbox mark() uses GLOBAL_VA only (0 Header accesses).
    mb_sig0, mb_go0, mb_gpa, mb_flag, mb_wake = 0x3d1000, 0x3d1008, 0x3e0000, 0x3d1020, 0x140000
    mb_c0 = ref.assemble(
        f'xor r8d, r8d\n'
        f'jmp after_ipi\n'
        f'after_ipi:\n'
        f'3: pause\n'
        f'cmp qword ptr [{mb_sig0:#x}], 4\n'
        f'je done_spin\n'
        f'test r8d, r8d\n'
        f'jnz 3b\n'
        f'done_spin:\n'
        f'test r8d, r8d\n'
        f'jz ready\n'
        f'mov qword ptr [{mb_sig0:#x}], 3\n'
        f'2: pause\ncmp qword ptr [{mb_go0:#x}], 1\njne 2b\n'
        f'mov qword ptr [{mb_gpa + 8:#x}], {mb_wake:#x}\n'
        f'mov rax, 0x100000001\nmov qword ptr [{mb_gpa:#x}], rax\n'
        'mov ecx, 0x830\nmov eax, 0x40\nmov edx, 1\nwrmsr\n'
        f'jmp done\n'
        f'ready:\n'
        f'mov r8d, 1\n'
        'mov ecx, 0x1b\nrdmsr\nor eax, 0xc00\nwrmsr\n'
        'mov ecx, 0x80f\nmov eax, 0x1ff\nxor edx, edx\nwrmsr\n'
        f'mov qword ptr [{mb_sig0:#x}], 1\n'
        f'1: pause\ncmp qword ptr [{mb_sig0:#x}], 2\njne 1b\n'
        f'mov qword ptr [{mb_gpa + 0x20:#x}], 0x11\n'
        f'jmp after_ipi\n'
        f'done:\n'
    )
    mb_c1 = ref.assemble(f'mov qword ptr [{mb_flag:#x}], 0x12345678\n')
    mb_text = (
        f'identity\nregion 0x3d0000 0x4000\nregion {mb_gpa:#x} 0x1000\n'
        f'body {CODE:#x} {mb_c0.hex()}\nbody {mb_wake:#x} {mb_c1.hex()}\n'
        f'cpu\nrip {CODE:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{regs(rsp=0x3d3800)}\n'
        f'cpu\nrip {mb_wake:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{regs(rsp=0x3d3000)}\nmailbox {mb_gpa:#x}\n'
    )
    names.append(('mailbox-contended', 'mailbox-contended'))
    rc, out, err = driver(hooks_host, hooks_runtime, a.fexc, mb_text, a.out / 'mailbox-contended',
                          ['--s3b-test', f'mailbox-contended,{mb_sig0:x},{mb_go0:x},{mb_gpa:x}'])
    if rc or not out or len(out.get('cpus', [])) != 2:
        failures.append(f'mailbox-contended: driver {rc}: {err}')
    else:
        s3b = _parse_kv_json(err, 's3b: ')
        if (
            not s3b
            or s3b.get('header_accesses_delta') != 0
            or s3b.get('writers_served_delta', 0) < 1
            or s3b.get('mark_away_waits_delta', 0) < 1
        ):
            failures.append(f'mailbox-contended: bad s3b {s3b}')
        elif any(c['stop'] != 'reached' for c in out['cpus']):
            failures.append(f"mailbox-contended: stops {[(c['stop'], c['reason']) for c in out['cpus']]}")

    # Finding 4: deterministic same drop-slot/same-page reuse across leave/return + >128 drop-slot exhaustion rounds.
    ds_base, ds_count, ds_sig, ds_go, ds_done = 0x400000, 160, 0x3d1000, 0x3d1008, 0x3d1010
    ds_target, ds_u1, ds_u2 = 0x240000, 0xfeb01000, 0xfeb02000
    ds_s0, ds_g0, ds_s1, ds_g1, ds_done0 = 0x3d1018, 0x3d1020, 0x3d1028, 0x3d1030, 0x3d1038
    ds_c0 = ref.assemble(
        f'mov dword ptr [{ds_target + 1:#x}], 1\n'
        f'mov qword ptr [{ds_s0:#x}], 1\n'
        f'10: pause\ncmp qword ptr [{ds_g0:#x}], 1\njne 10b\n'
        f'mov rax, {ds_u1:#x}\n'
        'mov r14d, dword ptr [rax]\n'
        f'13: pause\ncmp qword ptr [{ds_g0:#x}], 11\njne 13b\n'
        f'mov dword ptr [{ds_target + 1:#x}], 10\n'
        f'mov qword ptr [{ds_s0:#x}], 2\n'
        f'11: pause\ncmp qword ptr [{ds_g0:#x}], 2\njne 11b\n'
        f'mov rax, {ds_u2:#x}\n'
        'mov r15d, dword ptr [rax]\n'
        f'12: pause\ncmp qword ptr [{ds_done0:#x}], 1\njne 12b\n'
        f'xor r8d, r8d\nmov rbx, {ds_base:#x}\nmov ecx, {ds_count}\n'
        '1: mov rax, rbx\ncall rax\nadd r8, rax\nadd rbx, 0x1000\ndec ecx\njnz 1b\n'
        f'mov qword ptr [{ds_sig:#x}], 1\n'
        f'2: pause\ncmp qword ptr [{ds_go:#x}], 1\njne 2b\n'
        f'xor r8d, r8d\nmov rbx, {ds_base:#x}\nmov ecx, {ds_count}\n'
        '3: mov rax, rbx\ncall rax\nadd r8, rax\nadd rbx, 0x1000\ndec ecx\njnz 3b\n'
        f'mov r12, r8\nmov qword ptr [{ds_sig:#x}], 2\n'
        f'4: pause\ncmp qword ptr [{ds_go:#x}], 2\njne 4b\n'
        f'xor r8d, r8d\nmov rbx, {ds_base:#x}\nmov ecx, {ds_count}\n'
        '5: mov rax, rbx\ncall rax\nadd r8, rax\nadd rbx, 0x1000\ndec ecx\njnz 5b\n'
        f'mov r13, r8\nmov qword ptr [{ds_done:#x}], 1\n'
    )
    ds_c1 = ref.assemble(
        f'10: pause\ncmp qword ptr [{ds_g1:#x}], 1\njne 10b\n'
        f'mov eax, {ds_target:#x}\ncall rax\nmov r12d, eax\n'
        f'mov qword ptr [{ds_s1:#x}], 1\n'
        f'11: pause\ncmp qword ptr [{ds_g1:#x}], 2\njne 11b\n'
        f'mov dword ptr [{ds_target + 1:#x}], 2\n'
        f'mov eax, {ds_target:#x}\ncall rax\nmov r13d, eax\n'
        f'mov qword ptr [{ds_s1:#x}], 2\n'
        f'1: pause\ncmp qword ptr [{ds_sig:#x}], 1\njne 1b\n'
        f'mov rbx, {ds_base:#x}\nmov ecx, {ds_count}\n'
        '2: mov dword ptr [rbx + 1], 2\nadd rbx, 0x1000\ndec ecx\njnz 2b\n'
        f'mov qword ptr [{ds_go:#x}], 1\n'
        f'3: pause\ncmp qword ptr [{ds_sig:#x}], 2\njne 3b\n'
        f'mov rbx, {ds_base:#x}\nmov ecx, {ds_count}\n'
        '4: mov dword ptr [rbx + 1], 3\nadd rbx, 0x1000\ndec ecx\njnz 4b\n'
        f'mov qword ptr [{ds_go:#x}], 2\n'
    )
    ds_pages = ''.join(f'memory {ds_base + 0x1000 * i:#x} b801000000c3\n' for i in range(ds_count))
    ds_text = (
        f'identity\nregion 0x3d0000 0x4000\nregion {ds_target:#x} 0x1000\nregion {ds_base:#x} {ds_count * 0x1000:#x}\n'
        f'mmio {ds_u1:#x} {ds_u1:#x} unassigned\nmmio {ds_u2:#x} {ds_u2:#x} unassigned\n'
        f'memory {ds_target:#x} b801000000c3\n{ds_pages}'
        f'body {CODE:#x} {ds_c0.hex()}\nbody {CODE + 0x2000:#x} {ds_c1.hex()}\n'
        f'cpu\nrip {CODE:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{regs(rsp=0x3d3800)}\n'
        f'cpu\nrip {CODE + 0x2000:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{regs(rsp=0x3d3000)}\n'
    )
    names.append(('drop-slot-reuse', 'drop-slot-reuse'))
    rc, out, err = driver(hooks_host, hooks_runtime, a.fexc, ds_text, a.out / 'drop-slot-reuse',
                          ['--s3b-test', f'drop-slot-reuse,{ds_s0:x},{ds_g0:x},{ds_s1:x},{ds_g1:x},{ds_target:x},{ds_done0:x}'])
    if rc or not out or len(out.get('cpus', [])) != 2:
        failures.append(f'drop-slot-reuse: driver {rc}: {err}')
    else:
        s3b = _parse_kv_json(err, 's3b: ')
        cpus = out['cpus']
        g0 = [int(x, 0) for x in cpus[0]['gpr']]
        g1 = [int(x, 0) for x in cpus[1]['gpr']]
        if not s3b or s3b.get('rounds') != 2:
            failures.append(f'drop-slot-reuse: bad s3b {s3b}')
        elif any(c['stop'] != 'reached' for c in cpus) or (g0[12], g0[13]) != (320, 480) or (g1[12], g1[13]) != (1, 2):
            failures.append(f"drop-slot-reuse: stops {[(c['stop'], c['reason']) for c in cpus]} g0={(g0[12], g0[13])} g1={(g1[12], g1[13])}")

    # Finding 6: PAGE_BLOCKS heads cleared cleanly across cache::reset() before two distinct frames reuse the same block_id.
    pb_a, pb_b, pb_sig, pb_go, pb_ptr = 0x500000, 0x501000, 0x3d1000, 0x3d1008, 0x3d1010
    pb_c0 = ref.assemble(
        f'0: pause\ncmp qword ptr [{pb_go:#x}], 10\njne 0b\n'
        'xor r8d, r8d\njmp lp\n'
        f'lp: mov rax, qword ptr [{pb_ptr:#x}]\ncall rax\n'
        'cmp r8d, 0\njne second\n'
        'mov r12d, eax\n'
        f'mov qword ptr [{pb_sig:#x}], 1\n'
        f'1: pause\ncmp qword ptr [{pb_go:#x}], 2\njne 1b\n'
        'mov r8d, 1\njmp lp\n'
        'second: mov r13d, eax\n'
        f'mov qword ptr [{pb_sig:#x}], 3\n'
        f'3: pause\ncmp qword ptr [{pb_go:#x}], 3\njne 3b\n'
        f'mov eax, {pb_b:#x}\ncall rax\nmov r14d, eax\n'
        f'mov qword ptr [{pb_sig:#x}], 4\n'
        f'4: pause\ncmp qword ptr [{pb_go:#x}], 4\njne 4b\n'
        f'mov eax, {pb_b:#x}\ncall rax\nmov r15d, eax\n'
    )
    pb_c1 = ref.assemble(
        f'mov eax, {chain:#x}\ncall rax\nmov eax, {chain:#x}\ncall rax\n'
        f'mov qword ptr [{pb_go:#x}], 10\n'
        f'10: pause\ncmp qword ptr [{pb_go:#x}], 1\njne 10b\n'
        f'mov eax, {chain:#x}\ncall rax\nmov eax, {chain:#x}\ncall rax\n'
        f'mov qword ptr [{pb_sig:#x}], 2\n'
        f'1: pause\ncmp qword ptr [{pb_sig:#x}], 3\njne 1b\n'
        f'mov dword ptr [{pb_a + 1:#x}], 0x99\n'
        f'2: pause\ncmp qword ptr [{pb_sig:#x}], 4\njne 2b\n'
        f'mov dword ptr [{pb_b + 1:#x}], 0x33\nmov qword ptr [{pb_go:#x}], 4\n'
    )
    pb_text = (
        f'identity\nregion 0x3d0000 0x4000\nregion {pb_a:#x} 0x2000\n'
        f'memory {pb_ptr:#x} {pb_a.to_bytes(8, "little").hex()}\n'
        f'memory {pb_a:#x} b811000000c3\nmemory {pb_b:#x} b822000000c3\n'
        f'body {CODE:#x} {pb_c0.hex()}\nbody {CODE + 0x2000:#x} {pb_c1.hex()}\nbody {chain:#x} {jumps.hex()}\n'
        f'cpu\nrip {CODE:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{regs(rsp=0x3d3800)}\n'
        f'cpu\nrip {CODE + 0x2000:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{regs(rsp=0x3d3000)}\n'
    )
    names.append(('page-blocks-reuse', 'page-blocks-reuse'))
    rc, out, err = driver(hooks_host, hooks_runtime, a.fexc, pb_text, a.out / 'page-blocks-reuse',
                          ['--code-cache', str(2 << 20), '--s3b-test', f'page-blocks-reuse,{pb_sig:x},{pb_go:x},{pb_a:x},{pb_b:x},{pb_ptr:x}'],
                          env={**os.environ, 'NATEMU_STORE_CODE_LIMIT': '524288'})
    if rc or not out or len(out.get('cpus', [])) != 2:
        failures.append(f'page-blocks-reuse: driver {rc}: {err}')
    else:
        s3b = _parse_kv_json(err, 's3b: ')
        cpus = out['cpus']
        g0 = [int(x, 0) for x in cpus[0]['gpr']]
        if not s3b or s3b.get('head_a_after_reset') != 0 or s3b.get('id_a') != s3b.get('id_b'):
            failures.append(f'page-blocks-reuse: bad s3b {s3b}')
        elif any(c['stop'] != 'reached' for c in cpus) or (g0[12], g0[13], g0[14], g0[15]) != (0x11, 0x22, 0x22, 0x33):
            failures.append(f"page-blocks-reuse: stops {[(c['stop'], c['reason']) for c in cpus]} g0={(g0[12], g0[13], g0[14], g0[15])}")
        elif cpus[1]['stats']['k1']['capacity_flushes'] < 2 or cpus[0]['stats']['k1']['barrier_joins'] < 2:
            failures.append(f"page-blocks-reuse: cpu1 cap={cpus[1]['stats']['k1']['capacity_flushes']} cpu0 joins={cpus[0]['stats']['k1']['barrier_joins']}")

    # P1 #2: 2-vCPU interpreted MAPPED + unassigned (ram_n == 0) with forced SHADOWS reset during mmio::unassigned.
    mu_sig1, mu_go0 = 0x3d1000, 0x3d1008
    mu_r0, mu_len, mu_ctl, mu_r_new = 0xd000_0000, 0x20_0000, 0xd020_1000, 0xd040_0000
    mu_unassigned = mu_r0 + mu_len
    mu_gdt, mu_gdtr, mu_stack32 = 0x240400, 0x240420, 0x240800
    mu_gdt_bytes = b''.join(g.to_bytes(8, 'little') for g in (0, 0x00cf9b000000ffff, 0x00af9b000000ffff, 0x00cf93000000ffff))
    mu_gdtr_bytes = (len(mu_gdt_bytes) - 1).to_bytes(2, 'little') + mu_gdt.to_bytes(8, 'little')
    mu_c0 = ref.assemble(
        f'mov eax, {mu_unassigned - 4:#x}\nmov dword ptr [rax], 0x11223344\n'
        f'mov qword ptr [{mu_sig1:#x}], 1\n'
        f'1: pause\ncmp qword ptr [{mu_go0:#x}], 1\njne 1b\n'
        f'mov rax, 0x1122334455667788\nlock xadd qword ptr [0x3d2ffc], rax\n'
        f'2: pause\ncmp qword ptr [{mu_go0:#x}], 2\njne 2b\n'
        f'mov edx, {mu_ctl:#x}\nmov eax, {mu_r_new:#x}\nmov qword ptr [rdx], rax\n'
    )
    mu_pre = ref.assemble(
        f'1: pause\ncmp qword ptr [{mu_sig1:#x}], 1\njne 1b\n'
        f'mov rsp, {mu_stack32:#x}\nlgdt [{mu_gdtr:#x}]\n'
        f'push 0x08\nlea rcx, [rip + 3]\npush rcx\nretfq\n'
    )
    mu_c32_body = bytes.fromhex('a1') + (mu_unassigned - 2).to_bytes(4, 'little') + bytes.fromhex('f4')
    mu_c1 = mu_pre + mu_c32_body
    mu_text = (
        f'identity\nregion 0x3d0000 0x4000\nregion 0x240000 0x1000\n'
        f'memory {mu_gdt:#x} {mu_gdt_bytes.hex()}\nmemory {mu_gdtr:#x} {mu_gdtr_bytes.hex()}\n'
        f'mmio {mu_unassigned - 0x1000:#x} {mu_unassigned - 0x1000:#x} unassigned\n'
        f'mmio {mu_unassigned:#x} {mu_unassigned:#x} unassigned\n'
        f'mmio {mu_ctl:#x} {mu_ctl:#x} unassigned\n'
        f'body {CODE:#x} {mu_c0.hex()}\nbody {CODE + 0x2000:#x} {mu_c1.hex()}\n'
        f'cpu\nrip {CODE:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{regs(rsp=0x3d3800)}\n'
        f'cpu\nrip {CODE + 0x2000:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{regs(rsp=mu_stack32)}\n'
    )
    names.append(('mapped-unassigned-reset', 'mapped-unassigned-reset'))
    rc, out, err = driver(hooks_host, hooks_runtime, a.fexc, mu_text, a.out / 'mapped-unassigned-reset',
                          ['--mapped-at', f'{mu_r0:#x},{mu_len:#x}', '--mapped-control-at', f'{mu_ctl:#x}',
                           '--s3b-test', f'mapped-unassigned-reset,{mu_go0:x}'])
    if rc or not out or len(out.get('cpus', [])) != 2:
        failures.append(f'mapped-unassigned-reset: driver {rc}: {err}')
    else:
        s3b = _parse_kv_json(err, 's3b: ')
        cpus = out['cpus']
        if (
            not s3b
            or s3b.get('page_holds') != 1
            or s3b.get('resets_after_page', 0) <= s3b.get('resets_before', 0)
            or s3b.get('resets_after_remap', 0) <= s3b.get('resets_after_page', 0)
        ):
            failures.append(f'mapped-unassigned-reset: bad s3b {s3b}')
        elif cpus[0]['stop'] != 'reached':
            failures.append(f"mapped-unassigned-reset: cpu0 stop {cpus[0]['stop']} {cpus[0]['reason']}")
        elif cpus[1]['stop'] != 'resident' or not cpus[1]['reason'].startswith('halted'):
            failures.append(f"mapped-unassigned-reset: cpu1 stop {cpus[1]['stop']} {cpus[1]['reason']}")
        elif int(cpus[1]['gpr'][0], 0) != 0xffff1122:
            failures.append(f"mapped-unassigned-reset: cpu1 eax={cpus[1]['gpr'][0]} != 0xffff1122")

    # P1 #3: 2-vCPU REQUEST_STEP / SPLIT_SEQ retry across TRANSLATE_HVC when peer executes a split lock.
    ss_sig0, ss_go0, ss_target = 0x3d1000, 0x3d1008, 0x240fec
    ss_idt, ss_idtr, ss_db = 0x242000, 0x242100, 0x242200
    ss_gate = (
        (ss_db & 0xffff).to_bytes(2, 'little')
        + (0x08).to_bytes(2, 'little')
        + b'\x00\x8e'
        + ((ss_db >> 16) & 0xffff).to_bytes(2, 'little')
        + (ss_db >> 32).to_bytes(4, 'little')
        + b'\x00\x00\x00\x00'
    )
    ss_idtr_bytes = (31).to_bytes(2, 'little') + ss_idt.to_bytes(8, 'little')
    ss_c0 = ref.assemble(
        f'1: pause\ncmp qword ptr [{ss_go0:#x}], 1\njne 1b\n'
        f'mov rax, 0x0000001111111100\nlock xadd qword ptr [{ss_target:#x}], rax\n'
        f'mov qword ptr [{ss_sig0:#x}], 1\n'
    )
    ss_c1 = ref.assemble(
        f'lidt [{ss_idtr:#x}]\n'
        f'push 0x102\npopfq\n'
        f'mov eax, {ss_target:#x}\njmp rax\n'
    )
    ss_db_code = ref.assemble(
        f'cmp qword ptr [rsp], {ss_target + 5:#x}\n'
        f'je 1f\n'
        f'iretq\n'
        f'1: hlt\n'
    )
    ss_text = (
        f'identity\nregion 0x3d0000 0x4000\nregion 0x240000 0x3000\n'
        f'memory {ss_target:#x} b811111111909090\n'
        f'memory {ss_idt + 16:#x} {ss_gate.hex()}\nmemory {ss_idtr:#x} {ss_idtr_bytes.hex()}\n'
        f'memory {ss_db:#x} {ss_db_code.hex()}\n'
        f'body {CODE:#x} {ss_c0.hex()}\nbody {CODE + 0x2000:#x} {ss_c1.hex()}\n'
        f'cpu\nrip {CODE:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{regs(rsp=0x3d3800)}\n'
        f'cpu\nrip {CODE + 0x2000:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{regs(rsp=0x3d3000)}\n'
    )
    names.append(('step-split', 'step-split'))
    rc, out, err = driver(hooks_host, hooks_runtime, a.fexc, ss_text, a.out / 'step-split',
                          ['--s3b-test', f'step-split,{ss_sig0:x},{ss_go0:x},{ss_target:x}'])
    if rc or not out or len(out.get('cpus', [])) != 2:
        failures.append(f'step-split: driver {rc}: {err}')
    else:
        s3b = _parse_kv_json(err, 's3b: ')
        cpus = out['cpus']
        if not s3b or s3b.get('split_seq_delta', 0) < 1 or s3b.get('translation_holds', 0) < 2:
            failures.append(f'step-split: bad s3b {s3b}')
        elif cpus[0]['stop'] != 'reached':
            failures.append(f"step-split: cpu0 stop {cpus[0]['stop']} {cpus[0]['reason']}")
        elif cpus[1]['stop'] != 'resident' or not cpus[1]['reason'].startswith('halted'):
            failures.append(f"step-split: cpu1 stop {cpus[1]['stop']} {cpus[1]['reason']}")
        elif int(cpus[1]['gpr'][0], 0) != 0x22222222:
            failures.append(f"step-split: cpu1 executed stale/torn eax={cpus[1]['gpr'][0]} != 0x22222222")

    report['flush-return'] = {'names': names, 'failures': failures}
    return failures


def held_exit_race(a, report):
    """3-vCPU held-exit + split-owner indirect race (SPLIT_BEFORE_ASK -> away exit -> leader barrier -> release)."""
    hooks_host, hooks_runtime = _hooks(a)
    chain, jumps = 0x180000, b'\x74\x00' * 81_920 + bytes.fromhex('49ffc7c3')
    sig1, go0, go1, go2, done1, target_page = 0x3d1000, 0x3d1008, 0x3d1010, 0x3d1018, 0x3d1020, 0x240000
    c0 = ref.assemble(f'1: pause\ncmp qword ptr [{go0:#x}], 1\njne 1b\nmov rax, 0x1122334455667788\nlock xadd qword ptr [{target_page + 0xffc:#x}], rax\n')
    c1 = ref.assemble(f'mov qword ptr [{sig1:#x}], 1\n1: mov qword ptr [{target_page:#x}], 0x11\npause\ncmp qword ptr [{go1:#x}], 1\njne 1b\nmov eax, dword ptr [rbx]\n2: pause\ncmp qword ptr [{done1:#x}], 1\njne 2b\n')
    c2 = ref.assemble(f'1: pause\ncmp qword ptr [{go2:#x}], 1\njne 1b\nmov eax, {chain:#x}\ncall rax\nmov eax, {chain:#x}\ncall rax\n')
    text = (
        f'identity\nregion 0x3d0000 0x4000\nregion {target_page:#x} 0x2000\n'
        f'mmio {GPA:#x} {GPA:#x} unassigned\n'
        f'body {CODE:#x} {c0.hex()}\nbody {CODE + 0x2000:#x} {c1.hex()}\nbody {CODE + 0x4000:#x} {c2.hex()}\nbody {chain:#x} {jumps.hex()}\n'
        f'cpu\nrip {CODE:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{regs(rsp=0x3d3800)}\n'
        f'cpu\nrip {CODE + 0x2000:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{regs(rsp=0x3d3400, rbx=GPA + 0xf00)}\n'
        f'cpu\nrip {CODE + 0x4000:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{regs(rsp=0x3d3000)}\n'
    )
    rc, out, err = driver(hooks_host, hooks_runtime, a.fexc, text, a.out / 'held-exit-race',
                          ['--code-cache', str(2 << 20), '--compile-deadline-ms', '30000', '--watchdog-ms', '30000',
                           '--s3b-test', f'held-exit-race,{sig1:x},{go0:x},{go1:x},{go2:x},{done1:x},{target_page:x}'],
                          env={**os.environ, 'NATEMU_STORE_CODE_LIMIT': '2097152'})
    failures = []
    if rc or not out or len(out.get('cpus', [])) != 3:
        failures.append(f'held-exit-race: driver {rc}: {err}')
    else:
        s3b = _parse_kv_json(err, 's3b: ')
        if not s3b or s3b.get('resets1_after', 0) <= s3b.get('resets1_before', 0):
            failures.append(f'held-exit-race: vCPU 1 did not run reset_shadows on return: {s3b}')
        elif any(c['stop'] != 'reached' for c in out['cpus']):
            failures.append(f"held-exit-race: stops {[(c['stop'], c['reason']) for c in out['cpus']]}")
    report['held-exit-race'] = {'names': [('held-exit-race', 'held-exit-race')], 'failures': failures}
    return failures


def midblock_shadow(a, report):
    """Deterministic 3-vCPU mid-block shadow-drop schedule (peer_flush services SHADOWS inside while !b.over(e))."""
    hooks_host, hooks_runtime = _hooks(a)
    chain, jumps = 0x180000, b'\x74\x00' * 81_920 + bytes.fromhex('49ffc7c3')
    sig1, go0, go2, done = 0x3d1000, 0x3d1008, 0x3d1010, 0x3d1018
    c0 = ref.assemble(f'1: pause\ncmp qword ptr [{go0:#x}], 1\njne 1b\nmov rax, 0x1122334455667788\nlock xadd qword ptr [0x240ffc], rax\n')
    c1 = ref.assemble(f'mov qword ptr [0x240000], 0x11\nmov qword ptr [{sig1:#x}], 1\n1: pause\ncmp qword ptr [{done:#x}], 1\njne 1b\n')
    c2 = ref.assemble(f'1: pause\ncmp qword ptr [{go2:#x}], 1\njne 1b\nmov eax, {chain:#x}\ncall rax\nmov eax, {chain:#x}\ncall rax\n')
    text = (
        f'identity\nregion 0x3d0000 0x4000\nregion 0x240000 0x2000\n'
        f'body {CODE:#x} {c0.hex()}\nbody {CODE + 0x2000:#x} {c1.hex()}\nbody {CODE + 0x4000:#x} {c2.hex()}\nbody {chain:#x} {jumps.hex()}\n'
        f'cpu\nrip {CODE:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{regs(rsp=0x3d3800)}\n'
        f'cpu\nrip {CODE + 0x2000:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{regs(rsp=0x3d3400)}\n'
        f'cpu\nrip {CODE + 0x4000:#x}\ncpl 0\nnxe 0\nrflags 0\nif 0\n{regs(rsp=0x3d3000)}\n'
    )
    rc, out, err = driver(hooks_host, hooks_runtime, a.fexc, text, a.out / 'midblock-shadow',
                          ['--code-cache', str(2 << 20), '--compile-deadline-ms', '30000',
                           '--s3b-test', f'midblock-shadow,{sig1:x},{go0:x},{go2:x},{done:x}'],
                          env={**os.environ, 'NATEMU_STORE_CODE_LIMIT': '2097152'})
    failures = []
    if rc or not out or len(out.get('cpus', [])) != 3:
        failures.append(f'midblock-shadow: driver {rc}: {err}')
    else:
        s3b = _parse_kv_json(err, 's3b: ')
        if not s3b or s3b.get('resets_after', 0) <= s3b.get('resets_before', 0):
            failures.append(f'midblock-shadow: bad s3b {s3b}')
        elif any(c['stop'] != 'reached' for c in out['cpus']):
            failures.append(f"midblock-shadow: stops {[(c['stop'], c['reason']) for c in out['cpus']]}")
    report['midblock-shadow'] = {'names': [('midblock-shadow', 'midblock-shadow')], 'failures': failures}
    return failures


def xmc(a, host, runtime, report):
    """Cross-modifying code at a device access (the independent review's repro): vCPU 0 loops `mov eax, [rbx + 0x10]` on the
    device page while vCPU 1 rewrites it (the same byte; load <-> store; another register; INT3 <-> the load, as Linux's
    text_poke_bp does), with no synchronisation. x86 runs the old or the new instruction: vCPU 0 must reach its end, or
    (INT3) take #BP (a trap: RIP after the INT3), never stop otherwise; every iteration makes exactly one device access (accesses =
    iterations done). Also INT3 over a plain RAM load (a step that meets a system instruction)."""
    asm, failures, runs = ref.assemble, [], []
    c0 = asm('1: mov eax, dword ptr [rbx + 0x10]\ndec rcx\njnz 1b')
    peer = {'same': 'mov byte ptr [0x100000], 0x8b', 'toggle': 'mov byte ptr [0x100000], 0x89\nmov byte ptr [0x100000], 0x8b',
            'reg': 'mov byte ptr [0x100001], 0x53\nmov byte ptr [0x100001], 0x43',
            'int3': 'mov byte ptr [0x100000], 0xcc\nmov byte ptr [0x100000], 0x8b'}
    for mode, ram in [(m, False) for m in peer] + [('int3', True)]:
        c1 = asm(f'1: {peer[mode]}\ndec rcx\njnz 1b')
        for block in (None, 1):
            text = f'body {CODE:#x} {c0.hex()}\nbody 0x101000 {c1.hex()}\nmemory 0x100800 00\n{mmio_lines(bytes(16))}'
            text += ('region 0x300000 0x1000\n' if ram else '') + f'cpu\nrip {CODE:#x}\nrflags 0\n{regs(rcx=a.xmc_iterations, rbx=0x300000 if ram else DEV)}\n'
            text += f'cpu\nrip 0x101000\nrflags 0\n{regs(rcx=a.xmc_peer)}\n'
            rc, out, err = driver(host, runtime, a.fexc, text, a.out / 'xmc' / f'{mode}-{ram}-{block}', [block] if block else [])
            problems = []
            if out is None: problems.append(f'driver {rc}: {err}')
            else:
                c, peer_out = out['cpus']
                left = int(c['gpr'][1], 0)
                bp = c['stop'] == 'guest_fault' and [int(x, 0) for x in c['fault']] == [3, 0, 0, CODE + 1]   # a trap: RIP after it
                if not (c['stop'] == 'reached' and left == 0) and not (mode == 'int3' and bp):
                    problems.append(f"vCPU 0 stop {c['stop']} {c['reason']} fault {c['fault']} rip {c['rip']} rcx {left}")
                if peer_out['stop'] != 'reached': problems.append(f"vCPU 1 stop {peer_out['stop']} {peer_out['reason']}")
                done = a.xmc_iterations - left
                if not ram:
                    d = out['devices'][0]
                    if d['reads'][0] + d['writes'][0] != done or c['mmio']['completed'] != done:
                        problems.append(f"device accesses {d['reads'][0]}+{d['writes'][0]}, completed {c['mmio']['completed']} != iterations {done}")
                runs.append({'mode': mode, 'ram': ram, 'block': block, 'stop': c['stop'], 'iterations': done, 'steps': c['stats']['steps'],
                             'invalidations': c['stats']['invalidations']})
            if problems: failures.append(f"xmc {mode} ram={ram} block={block}: {'; '.join(problems)}")
    report['xmc'] = {'runs': runs, 'failures': failures}
    return failures


def boundary(a, host, runtime, report):
    """An interrupt made eligible by an instruction a peer rewrote in (so vCPU 0 meets it in a single-instruction step): vCPU 0
    runs at CPL 0 with IF = 0 and vector 0x40 pending, looping `push 0x202; X; dec rcx; jnz` while vCPU 1 toggles X between
    POP RAX and POPF (which sets IF: no shadow), or `X; dec rcx; jnz` with X toggling NOP <-> STI (a shadow: one more
    instruction). The delivery must be at the boundary tools/models/delivery_model.py `recognise` first allows after X; a run in
    which X never changed reaches its end (counted)."""
    import delivery_model as dm
    asm, failures, runs = ref.assemble, [], []
    state = {'rflags': 0x2, 'shadow': None, 'halted': False, 'nmi_blocked': False}
    for name, body, at_x, toggle, after in (('popf', 'push 0x202\npop rax', 5, (0x58, 0x9d), ['other', 'other', 'other']),
                                            ('sti', 'nop', 0, (0x90, 0xfb), ['sti', 'other', 'other'])):
        loop = asm(f'1: {body}\ndec rcx\njnz 1b')
        code = b'\x90' + loop                         # the hook nop at CODE posts the vector
        x = CODE + 1 + at_x
        # The boundary: after X (as POPF or STI) and each following instruction until recognise must take 'intr'.
        lengths = [1, 3, 2]                           # X, dec rcx, jnz rel8
        s1, want = dm.after_instruction(state | {'rflags': 0x2}, after[0]), x + 1
        if name == 'popf': s1['rflags'] |= dm.IF
        for k in range(1, 3):
            if dm.recognise(s1, {'intr'}) == frozenset({'intr'}): break
            s1, want = dm.after_instruction(s1, after[k]), want + lengths[k]
        peer = asm(f'1: mov byte ptr [{x}], {toggle[1]}\nmov byte ptr [{x}], {toggle[0]}\ndec rcx\njnz 1b')
        for block in (None, 1):
            text = (f'body {CODE:#x} {code.hex()}\nbody 0x101000 {peer.hex()}\nmemory 0x100800 00\nregion 0x3e0000 0x10000\n'
                    f'cpu\nrip {CODE:#x}\nrflags 0\nif 0\ncpl 0\nsvr 0x1ff\npost {CODE:#x} 0x40\n{regs(rcx=a.xmc_iterations)}\n'
                    f'cpu\nrip 0x101000\nrflags 0\n{regs(rcx=a.xmc_peer)}\n')
            rc, out, err = driver(host, runtime, a.fexc, text, a.out / 'boundary' / f'{name}-{block}', [block] if block else [])
            problems = []
            if out is None: problems.append(f'driver {rc}: {err}')
            else:
                c = out['cpus'][0]
                if c['stop'] == 'guest_fault':
                    d = c.get('delivered', {})
                    got = (d.get('vector'), int(d.get('frame', ['0'])[0], 0))
                    if got != (64, want): problems.append(f'delivered {got}, want (64, {want:#x})')
                elif c['stop'] != 'reached': problems.append(f"vCPU 0 stop {c['stop']} {c['reason']}")
                runs.append({'mode': name, 'block': block, 'stop': c['stop'], 'steps': c['stats']['steps']})
            if problems: failures.append(f"boundary {name} block={block}: {'; '.join(problems)}")
    report['boundary'] = {'runs': runs, 'failures': failures}
    return failures


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('--fexc', type=pathlib.Path, required=True)
    ap.add_argument('--out', type=pathlib.Path, required=True)
    ap.add_argument('--programs', type=int, default=60)
    ap.add_argument('--seed', type=int, default=20261029)
    ap.add_argument('--parallel', type=int, default=4)
    ap.add_argument('--kicks', type=int, default=1000)
    ap.add_argument('--iterations', type=int, default=20000)
    ap.add_argument('--cpus', type=int, nargs='+', default=[1, 2, 3, 4])
    ap.add_argument('--xmc-iterations', type=int, default=300_000, help='xmc: device-access loop rounds of vCPU 0')
    ap.add_argument('--xmc-peer', type=int, default=20_000_000, help='xmc: code rewrites of vCPU 1')
    ap.add_argument('--only', type=lambda s: s.split(','), default=['corpus', 'faults', 'refusals', 'unassigned', 'kicks', 'contain', 'xmc', 'boundary'])
    a = ap.parse_args()
    a.out.mkdir(parents=True, exist_ok=True)
    host, runtime = vm.build()
    report, failures = {}, []
    if 'corpus' in a.only: failures += corpus(a, host, runtime, report)
    if 'faults' in a.only: failures += run_cases(a, host, runtime, fault_cases(), report, 'faults')
    if 'refusals' in a.only: failures += run_cases(a, host, runtime, refusal_cases(), report, 'refusals')
    if 'unassigned' in a.only: failures += run_cases(a, host, runtime, unassigned_cases(), report, 'unassigned')
    if 'kicks' in a.only: failures += kicks(a, host, runtime, report)
    if 'flush-return' in a.only: failures += flush_return(a, host, runtime, report)
    if 'held-exit-race' in a.only: failures += held_exit_race(a, report)
    if 'midblock-shadow' in a.only: failures += midblock_shadow(a, report)
    if 'contain' in a.only: failures += contain(a, host, runtime, report)
    if 'xmc' in a.only: failures += xmc(a, host, runtime, report)
    if 'boundary' in a.only: failures += boundary(a, host, runtime, report)
    (a.out / 'm3.json').write_text(json.dumps(report, indent=1) + '\n')
    case_results.write(a.out, [(f'{k}/{n}', pre) for k, g in report.items() for n, pre in (g.get('names') or [(k, k)])], failures)
    for f in failures: print('FAIL', f)
    print({k: {kk: (len(vv) if kk == 'failures' else vv) for kk, vv in v.items() if kk not in ('runs', 'names')} for k, v in report.items()})
    sys.exit(1 if failures else 0)


if __name__ == '__main__':
    testenv.require_framework(__file__)
    main()
