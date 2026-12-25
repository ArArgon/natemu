#!/usr/bin/env python3
"""M3 checks: guest accesses to device pages (guest-physical pages that are not RAM) complete exactly once, with x86
semantics, through the host's device registry (boot-features plan, M3).

    tools/natemu-test run tests/system -k m3       (driver `run_m3:M3`; parameters only, programs, seed, parallel, kicks,
        iterations, cpus, xmc_iterations, xmc_peer)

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
  instruction and the device untouched: read-modify-write, compare, BT, CMPXCHG, SETcc, PUSH/POP, MOVNTI, SSE,
  LOCK and XCHG (`atomic`), a load or store crossing between RAM and the device page either way (`crossing`), a page no device claims
  (`unassigned`, under `--strict-unassigned` since L3), an access the device refuses (`device`).
- `strings`: string ops (`MOVS`, `STOS`, `LODS`, `CMPS`, `SCAS`, with and without `REP`/`REPE`/`REPNE`, widths 1/2/4/8,
  `DF=0/1`, bulk `FexcRepMovs`/`FexcRepStos`, `0x67`, `FS:`/`GS:`, zero-count `REP`, `#PF`/`#GP`/`#AC`/`CROSSING` before
  side effects, unassigned reads/writes, SMC destination, `DR0` watchpoints, compat-32 `SS:`/`ES:` with null `DS`, and the
  Windows `pci.sys` MSI-X `rep movsd` pattern).
- `unassigned` (L3, the owner's rule of October 29 and its amendment): on a page no device claims, a read shadows the
  page read-only onto the shared all-ones page (one fill, counted as the page's read), so every read form runs natively:
  MOV forms all-ones at their width (x86's merge and extension), CMP, PUSH m, a load crossing into RAM; MOV stores are
  ignored, each counted; RMW and POP m (`form`), LOCK and XCHG (`atomic`), a store crossing (`crossing`) and a system
  instruction's own access (LGDT: `system`) keep their typed refusals, uncounted; `--strict-unassigned` turns a load or
  store into the `unassigned` stop (counted).
- `kicks`: 1-4 vCPUs loop `iterations` times over a counter read (each vCPU checks the values it gets increase) and a
  sequence write (n-th write carries n) while host kickers stop each vCPU at random times (`--kicks` per vCPU), then halt
  until every kicker is done: every vCPU ends halted, the device saw exactly `iterations` reads and writes from each (no
  access dropped or repeated by a stop), no order error, no non-increasing counter value, kick accounting exact. Block
  sizes default and 1.
- `contain`: a device reply with an unknown status (`--tamper mmio`) halts `bad_reply` with nothing committed (RIP and RAX
  at the instruction).
- `xmc`: cross-modifying code at a device access (see `xmc`): old or new instruction, never a stop, exactly one access per
  round; a combination in which vCPU 0 never met the rewrite, in `TRIES` runs, fails.
- `boundary`: an interrupt pending with IF = 0 that a POPF or STI written by a peer makes eligible (see `boundary`): delivered
  at the model's boundary; a combination that delivers none in `TRIES` runs fails.
"""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
from testkit import launch, program_harness  # noqa: E402
import concurrent.futures as cf, contextlib, dataclasses, functools, io, json, pathlib, random, sys, types

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / 'tools')); sys.path.insert(0, str(ROOT / 'tools' / 'reference')); sys.path.insert(0, str(ROOT / 'tools' / 'models'))
import testkit.results as tkr  # noqa: E402
from testkit.driver import Check, Driver, Group, build  # noqa: E402
from dataclasses import dataclass, field  # noqa: E402
import ref, program_judge  # noqa: E402
from vcpu_checks import kick_checks  # noqa: E402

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


DRY = 'dry'                                          # as `launch`: no VM (`M3.groups` wants the names)


def driver(host, runtime, fexc, text, work, extra=(), sets=(), launch=None, timeout=600):
    if launch == DRY: return 0, None, 'dry'
    work.mkdir(parents=True, exist_ok=True)
    (work / 'program.txt').write_text(text)
    run = program_harness.execute(program_harness.command(host, runtime, fexc, work / 'program.txt', work, launch, sets,
                                                          [*program_harness.CODE_SHAPE, *extra]), timeout)
    return run.returncode, run.report, run.stderr[-4000:]


def _parse_kv_json(err, prefix):
    for line in reversed(err.splitlines()):
        if line.startswith(prefix):
            return json.loads(line[len(prefix):])
    return None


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


@functools.cache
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
    progs = getattr(a, 'corpus', None) or corpus_programs(a.programs, a.seed)
    failures = []
    def one(job):
        p, block, cpl = job
        text = program_judge.description(dict(p, memory=[]) | ({'cpl': cpl})) + mmio_lines(bytes.fromhex(p['memory'][0]['data']))
        rc, out, err = driver(host, runtime, a.fexc, text, a.out / 'corpus' / f"{p['name']}-{block}-{cpl}", [block] if block else [], launch=a.launch)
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
    return sum(sum(d['reads']) + sum(d['writes']) for d in out.get('devices', ()))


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
            if (out['stop'], out['reason'].split()[0] if out['reason'] else '') != ('resident', 'unsupported_mmio'):
                p.append(f"stop {out['stop']} {out['reason']}")
            if out['mmio']['status'] != why: p.append(f"status {out['mmio']['status']} != {why}")
            if int(out['rip'], 0) != CODE: p.append(f"rip {out['rip']}")
            if touched(out): p.append('device touched')
            return p
        return check
    forms = [('crossing-load', 'mov rax, qword ptr [rbx - 4]', 'crossing'), ('crossing-store', 'mov qword ptr [rbx - 4], rax', 'crossing'),
             ('crossing-store2', 'mov word ptr [rbx - 1], ax', 'crossing'),
             ('crossing-out-load', 'mov rax, qword ptr [rbx + 0xffc]', 'crossing'), ('crossing-out-store', 'mov dword ptr [rbx + 0xffe], eax', 'crossing'),
             ('crossing-add', 'add qword ptr [rbx + 0xffc], rax', 'crossing')]
    for name, text, why in forms:
        extra = f'region {NEXT if "-out-" in name or name == "crossing-add" else PREV:#x} 0x1000\n' if name.startswith('crossing') else ''
        cases.append((f'refuse-{name}', f'rip {CODE:#x}\nrflags 0\n{regs()}\ncode {asm(text).hex()}\n{mmio_lines(bytes(16))}{extra}region 0x3e0000 0x10000\n', refused(why)))
    # Genuinely unsupported MMIO forms (packed SIMD ALU, x87) still stop with `form` before touching the device.
    cases.append(('refuse-paddb', f'rip {CODE:#x}\nrflags 0\nsse 1\n{regs()}\ncode {asm("paddb xmm0, xmmword ptr [rbx]").hex()}\n{mmio_lines(bytes(16))}', refused('form')))
    cases.append(('refuse-x87-fld', f'rip {CODE:#x}\nrflags 0\n{regs()}\ncode {asm("fld qword ptr [rbx + 8]").hex()}\n{mmio_lines(bytes(16))}', refused('form')))
    def unassigned(out):
        p = []
        if (out['stop'], out['reason'].split()[0] if out['reason'] else '') != ('resident', 'unsupported_mmio'):
            p.append(f"stop {out['stop']} {out['reason']}")
        if out['mmio']['status'] != 'unassigned' or int(out['rip'], 0) != CODE: p.append(f"{out['mmio']} rip {out['rip']}")
        return p
    cases.append(('refuse-device', f'rip {CODE:#x}\nrflags 0\n{regs()}\ncode {asm("mov eax, dword ptr [rbx + 0xffc]").hex()}\n{mmio_lines(bytes(16))}',
                  lambda out: refused('device')(out)))
    # L3: an unassigned page stops only under the strict switch (the unassigned rule is `unassigned_cases`).
    cases.append(('refuse-unassigned', f'rip {CODE:#x}\nrflags 0\n{regs()}\ncode {asm("mov eax, dword ptr [rbx + 8]").hex()}\n'
                  f'mmio {DEV:#x} {GPA:#x} unassigned\nmmio 0x210000 {GPA + 0x10000:#x}\n', unassigned, ['--strict-unassigned']))
    return cases


def emulated_cases():
    """Unified iced-x86 + EL1 MMIO executor cases: 64-bit & compat-32 ALU/RMW, shifts, bit ops (incl. FEX byte-narrowed
    BT*), atomics (XCHG, LOCK ADD/XADD/CMPXCHG), CMOVcc/SETcc/BSF/BSR/IMUL/MOVBE/MOVNTI, PUSH/POP/CALL/JMP, and
    SSE/AVX moves (incl. aligned #GP(0))."""
    asm, cases = ref.assemble, []
    stack = 0x3e4000
    def ok(n, **want):
        def check(out):
            p = [] if out['stop'] == 'reached' else [f"stop {out['stop']} {out['reason']}"]
            if n is not None and (out.get('mmio', {}).get('completed', 0) != n or touched(out) != n):
                p.append(f"mmio completed={out.get('mmio')} touched={touched(out)} != {n}")
            for k, v in want.items():
                if k == 'rflags':
                    got = int(out['rflags'], 0) & FLAGS
                    if got != (v & FLAGS): p.append(f"rflags {got:#x} != {v & FLAGS:#x}")
                else:
                    got = int(out['gpr'][REGS.index(k)], 0)
                    if got != (v & M64): p.append(f"{k} {got:#x} != {v & M64:#x}")
            return p
        return check
    def dev_check(init_bytes, text, init_regs, n, want_regs=None, want_mem=None, extra='', sse=False):
        want_regs = want_regs or {}
        def check(out):
            p = ok(n, **want_regs)(out)
            if want_mem is not None:
                got = bytes.fromhex(out['memory'][0]['data'])
                for off, exp in want_mem.items():
                    if got[off:off + len(exp)] != exp:
                        p.append(f"dev[{off:#x}] {got[off:off+len(exp)].hex()} != {exp.hex()}")
            return p
        sse_line = 'sse 1\n' if sse else ''
        return (f'rip {CODE:#x}\nrflags 0\n{sse_line}{init_regs}\ncode {asm(text).hex()}\n'
                f'{mmio_lines(init_bytes)}region 0x3e0000 0x10000\n{extra}', check)

    # 1. Windows 7 HAL IOAPIC `or dword ptr [rbx + 0x10], 0x100ff` (repeated in loop to exercise EL1 decode cache).
    init = bytearray(32)
    init[0x10:0x14] = (0x0000_2000).to_bytes(4, 'little')
    cases.append(('emu-win7-hal-or', *dev_check(
        bytes(init),
        'mov ecx, 3\n1: or dword ptr [rbx + 0x10], 0x100ff\ndec ecx\njnz 1b\nmov eax, dword ptr [rbx + 0x10]',
        regs(), 7, want_regs={'rax': 0x0001_20ff, 'rcx': 0},
        want_mem={0x10: (0x0001_20ff).to_bytes(4, 'little')})))

    # 2. Binary ALU RMW + loads + CMP + TEST + INC/DEC CF preservation + NOT/NEG.
    init = bytearray(32)
    init[0:4] = (0x10).to_bytes(4, 'little')
    init[8:16] = (0x0000_0000_ffff_ffff).to_bytes(8, 'little')
    cases.append(('emu-alu-rmw-flags', *dev_check(
        bytes(init),
        'add dword ptr [rbx], eax\ncmp eax, dword ptr [rbx]\nsetb r8b\n'
        'test byte ptr [rbx], 0x15\nsetnz r9b\n'
        'stc\ninc qword ptr [rbx + 8]\nsetc r10b\n'
        'not dword ptr [rbx]\nneg dword ptr [rbx]\n'
        'mov edx, dword ptr [rbx]\nmov rsi, qword ptr [rbx + 8]',
        regs(rax=5, r8=0, r9=0, r10=0), 12,
        want_regs={'r8': 1, 'r9': 1, 'r10': 1, 'rdx': 0x16, 'rsi': 0x1_0000_0000})))

    # 3. Bit ops: BT/BTS/BTR/BTC (imm8 and reg with negative signed word offset).
    init = bytearray(32)
    init[8:12] = (0x0000_0008).to_bytes(4, 'little')
    init[4:8] = (0x0000_0000).to_bytes(4, 'little')
    cases.append(('emu-bit-ops', *dev_check(
        bytes(init),
        'bt dword ptr [rbx + 8], 3\nsetc r8b\n'
        'bts dword ptr [rbx + 8], 5\nsetc r9b\n'
        'btr dword ptr [rbx + 8], 3\nsetc r10b\n'
        'mov ecx, -31\nbts dword ptr [rbx + 8], ecx\n'  # bit -31 => word -1 (rbx+4), bit 1 (0x2)
        'mov eax, dword ptr [rbx + 8]\nmov edx, dword ptr [rbx + 4]',
        regs(r8=0, r9=0, r10=0), 9,
        want_regs={'r8': 1, 'r9': 0, 'r10': 1, 'rax': 0x20, 'rdx': 0x2})))

    # 4. Shifts & rotates (SHL, SHR, SAR, ROL, ROR, SHLD).
    init = bytearray(32)
    init[0:4] = (0x8000_0001).to_bytes(4, 'little')
    cases.append(('emu-shifts', *dev_check(
        bytes(init),
        'rol dword ptr [rbx], 1\nsetc r8b\n'       # 0x80000001 rol 1 -> 0x00000003, CF=1
        'shl dword ptr [rbx], 2\n'                 # -> 0x0000000c
        'shr dword ptr [rbx], 1\n'                 # -> 0x00000006
        'mov eax, dword ptr [rbx]',
        regs(r8=0), 7, want_regs={'r8': 1, 'rax': 6})))

    # 5. Atomics & exchanges: XCHG, LOCK ADD, LOCK XADD, CMPXCHG (match + mismatch), LOCK CMPXCHG.
    init = bytearray(32)
    init[0:4] = (100).to_bytes(4, 'little')
    init[8:16] = (0x10).to_bytes(8, 'little')
    cases.append(('emu-atomics', *dev_check(
        bytes(init),
        'xchg dword ptr [rbx], eax\n'              # mem=7, eax=100
        'lock add dword ptr [rbx], 3\n'            # mem=10
        'lock xadd qword ptr [rbx + 8], rcx\n'     # rcx=0x10, mem8=0x15
        'mov eax, 99\ncmpxchg dword ptr [rbx], edx\nsetz r8b\n'     # mismatch: eax=10, mem=10, ZF=0
        'lock cmpxchg dword ptr [rbx], edx\nsetz r9b\n'             # match: mem=42, ZF=1
        'mov esi, dword ptr [rbx]\nmov rdi, qword ptr [rbx + 8]',
        regs(rax=7, rcx=5, rdx=42, r8=0, r9=0), 12,
        want_regs={'rax': 10, 'rcx': 0x10, 'r8': 0, 'r9': 1, 'rsi': 42, 'rdi': 0x15})))

    # 6. SETcc, CMOVcc (32-bit zero-extend even when false!), BSF/BSR, IMUL, MOVBE, MOVNTI.
    init = bytearray(32)
    init[0:4] = (0x1234_5678).to_bytes(4, 'little')
    init[8:12] = (0x0000_0080).to_bytes(4, 'little')
    cases.append(('emu-misc-scalar', *dev_check(
        bytes(init),
        'xor eax, eax\nsete byte ptr [rbx + 16]\n'
        'mov r8, 0xdeadbeef00000001\ncmovnz r8d, dword ptr [rbx]\n'  # cond false: r8 zero-extended to 1
        'cmovz r9d, dword ptr [rbx]\n'                                # cond true: r9 = 0x12345678
        'bsf r10d, dword ptr [rbx + 8]\n'                             # bit 7
        'movbe r11d, dword ptr [rbx]\n'                               # 0x78563412
        'movnti dword ptr [rbx + 20], r11d\n'
        'mov al, byte ptr [rbx + 16]\nmov edx, dword ptr [rbx + 20]',
        regs(r9=0, r10=0, r11=0), 8,
        want_regs={'rax': 1, 'r8': 1, 'r9': 0x1234_5678, 'r10': 7, 'r11': 0x7856_3412, 'rdx': 0x7856_3412})))

    # 7. PUSH m, POP m, CALL m (near indirect through MMIO to RAM target!).
    callee = 0x140000
    callee_code = asm('mov r12d, 0x55\nret')
    init = bytearray(32)
    init[0:8] = (0x1122334455667788).to_bytes(8, 'little')
    init[16:24] = callee.to_bytes(8, 'little')
    cases.append(('emu-push-pop-call', *dev_check(
        bytes(init),
        'push qword ptr [rbx]\npop qword ptr [rbx + 8]\n'
        'call qword ptr [rbx + 16]\nmov r13, qword ptr [rbx + 8]',
        regs(rsp=stack, r12=0, r13=0), 4,
        want_regs={'r12': 0x55, 'r13': 0x1122334455667788, 'rsp': stack},
        extra=f'body {callee:#x} {callee_code.hex()}\nentry {callee:#x} 1 set 2\n')))

    # 8. SSE moves: MOVUPS, MOVQ, MOVD load/store + MOVAPS misaligned #GP(0) before touching device.
    init = bytearray(32)
    init[0:16] = (0x0102030405060708).to_bytes(8, 'little') + (0x1112131415161718).to_bytes(8, 'little')
    cases.append(('emu-sse-moves', *dev_check(
        bytes(init),
        'movups xmm0, xmmword ptr [rbx]\nmovups xmmword ptr [rbx + 16], xmm0\n'
        'movq xmm1, qword ptr [rbx + 24]\nmovd dword ptr [rbx + 8], xmm1\n'
        'mov rax, qword ptr [rbx + 16]\nmov edx, dword ptr [rbx + 8]',
        regs(), None, want_regs={'rax': 0x0102030405060708, 'rdx': 0x15161718}, sse=True)))
    cases.append(('emu-sse-movaps-gp',
        f'rip {CODE:#x}\nrflags 0\nsse 1\n{regs()}\ncode {asm("movaps xmm0, xmmword ptr [rbx + 4]").hex()}\n{mmio_lines(bytes(32))}',
        lambda out: ([] if out['stop'] == 'guest_fault' and out.get('delivered', {}).get('vector') == 13 and not touched(out)
                     else [f"stop {out['stop']} {out.get('delivered')} touched={touched(out)}"])))

    # 9. Compat-32 MMIO (`or dword ptr [ebx + 0x10], 0x100ff`, `xchg`, `bts` in 32-bit mode at CPL 3!).
    c32_gdt, c32_gdtr, c32_rsp = 0x3e5000, 0x3e5040, 0x3e8000
    c32_gdt_bytes = b''.join(g.to_bytes(8, 'little') for g in (0, 0x00af9b000000ffff, 0x00cf93000000ffff, 0x00cffb000000ffff, 0x00cff3000000ffff))
    c32_gdtr_bytes = (len(c32_gdt_bytes) - 1).to_bytes(2, 'little') + c32_gdt.to_bytes(8, 'little')
    c32_tables = f'memory {c32_gdt:#x} {c32_gdt_bytes.hex()}\nmemory {c32_gdtr:#x} {c32_gdtr_bytes.hex()}\n'
    c32_enter = asm(
        f'lgdt [{c32_gdtr:#x}]\nmov eax, 0x23\nmov ds, ax\nmov es, ax\n'
        f'push 0x23\nmov r10, {c32_rsp:#x}\npush r10\npush 2\npush 0x1b\nlea r10, [rip + 1f]\npush r10\n'
        f'mov rbx, {DEV:#x}\nmov rax, 0x77\niretq\n1:'
    )
    # 32-bit code:
    # 81 4b 10 ff 00 01 00 : or dword [ebx + 0x10], 0x100ff
    # 87 43 10             : xchg dword [ebx + 0x10], eax  (eax = 0x120ff, mem = 0x77)
    # 0f ba 6b 10 08       : bts dword [ebx + 0x10], 8     (mem = 0x177)
    # 8b 53 10             : mov edx, dword [ebx + 0x10]   (edx = 0x177)
    c32_body = bytes.fromhex('814b10ff000100' '874310' '0fba6b1008' '8b5310')
    init = bytearray(32)
    init[0x10:0x14] = (0x0000_2000).to_bytes(4, 'little')
    cases.append(('emu-compat32-rmw',
        f'rip {CODE:#x}\nrflags 0\ncpl 0\n{regs(rsp=0x3e9000)}\ncode {(c32_enter + c32_body).hex()}\n'
        f'{mmio_lines(bytes(init))}region 0x3e0000 0x10000\n{c32_tables}',
        ok(7, rax=0x0001_20ff, rdx=0x177)))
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
    # Emulated RMW/atomic/pop forms on unassigned pages read all-ones and drop writes cleanly.
    rmw_text = 'add dword ptr [rbx + 8], eax\nlock add dword ptr [rbx + 8], eax\nxchg dword ptr [rbx + 8], ecx\npop qword ptr [rbx + 8]'
    def unassigned_rmw(out):
        p = [] if out['stop'] == 'reached' else [f"stop {out['stop']} {out['reason']}"]
        if int(out['gpr'][REGS.index('rcx')], 0) != 0xffff_ffff:
            p.append(f"rcx {out['gpr'][REGS.index('rcx')]} != 0xffffffff")
        if out.get('unassigned_pages') != [{'page': f'{GPA:#x}', 'reads': 3, 'writes': 4}]:
            p.append(f"counts {out.get('unassigned_pages')}")
        return p
    cases.append(('rule-rmw-unassigned', f'rip {CODE:#x}\nrflags 0\n{regs(rax=1, rcx=5)}\ncode {asm(rmw_text).hex()}\n{page}region 0x3e0000 0x10000\n', unassigned_rmw))
    for name, text, why in (('crossing', 'mov qword ptr [rbx + 0xffc], rax', 'crossing'),
                            ('lgdt', 'lgdt [rbx + 8]', 'system')):
        cpl = 0 if name == 'lgdt' else 3
        cases.append((f'rule-refuse-{name}', f'rip {CODE:#x}\nrflags 0\ncpl {cpl}\n{regs()}\ncode {asm(text).hex()}\n{page}region {NEXT:#x} 0x1000\nregion 0x3e0000 0x10000\n', stop(why)))
    cases.append(('strict-load', f'rip {CODE:#x}\nrflags 0\n{regs()}\ncode {asm("mov eax, dword ptr [rbx + 8]").hex()}\n{page}', stop('unassigned', [{'page': f'{GPA:#x}', 'reads': 1, 'writes': 0}]), ['--strict-unassigned']))
    cases.append(('strict-store', f'rip {CODE:#x}\nrflags 0\n{regs()}\ncode {asm("mov dword ptr [rbx + 8], eax").hex()}\n{page}', stop('unassigned', [{'page': f'{GPA:#x}', 'reads': 0, 'writes': 1}]), ['--strict-unassigned']))
    return cases


def string_cases():
    """String MMIO cases: Windows pci.sys MSI-X `rep movsd`, all 5 ops across widths 1/2/4/8 and DF=0/1, bulk
    FexcRepMovs/FexcRepStos on MMIO, 0x67, FS/GS, RCX=0, preflight #PF/#GP/#AC/CROSSING before side effects,
    unassigned reads/writes, SMC destination, DR0 mid-REP watchpoints, and compat-32 SS:/ES: with null DS."""
    asm, cases = ref.assemble, []
    stack = 0x3e4000
    dev_init = bytes(range(1, 33)) + bytes(0xf00 - 32)
    def ok(n, **want):
        def check(out):
            p = [] if out['stop'] == 'reached' else [f"stop {out['stop']} {out['reason']}"]
            if out.get('mmio', {}).get('completed', 0) != n or touched(out) != n:
                p.append(f"mmio completed={out.get('mmio')} touched={touched(out)} != {n}")
            for k, v in want.items():
                if k == 'rflags':
                    got = int(out['rflags'], 0) & FLAGS
                    if got != (v & FLAGS): p.append(f"rflags {got:#x} != {v & FLAGS:#x}")
                else:
                    got = int(out['gpr'][REGS.index(k)], 0)
                    if got != (v & M64): p.append(f"{k} {got:#x} != {v & M64:#x}")
            return p
        return check
    def faulted(vec, cr2, err, at=CODE, dev_touches=0, **want_gpr):
        def check(out):
            p = []
            if out['stop'] != 'guest_fault': p.append(f"stop {out['stop']} {out['reason']}")
            elif [int(x, 0) for x in out['fault']] != [vec, cr2, err, at]:
                p.append(f"fault {out['fault']} != {[vec, cr2, err, at]}")
            if touched(out) != dev_touches or out.get('mmio', {}).get('completed', 0) != dev_touches:
                p.append(f"device touched={touched(out)} completed={out.get('mmio')}")
            for k, v in want_gpr.items():
                got = int(out['gpr'][REGS.index(k)], 0)
                if got != (v & M64): p.append(f"{k} {got:#x} != {v & M64:#x}")
            return p
        return check
    def refused_str(why, at=CODE, dev_touches=0):
        def check(out):
            p = []
            if (out['stop'], out['reason'].split()[0]) != ('resident', 'unsupported_mmio'):
                p.append(f"stop {out['stop']} {out['reason']}")
            if out.get('mmio', {}).get('status') != why or int(out['rip'], 0) != at:
                p.append(f"mmio={out.get('mmio')} rip={out['rip']} != {at:#x}")
            if touched(out) != dev_touches:
                p.append(f"device touched={touched(out)} != {dev_touches}")
            return p
        return check
    def add(name, body, init_regs, extra_lines='', extra_args=(), check=None, cpl=3, rflags=0, mem=None):
        code = asm(body) if isinstance(body, str) else body
        cases.append((name, f'rip {CODE:#x}\nrflags {rflags:#x}\ncpl {cpl}\n{init_regs}\ncode {code.hex()}\n'
                      f'{mmio_lines(dev_init if mem is None else mem)}region 0x3e0000 0x10000\n{extra_lines}', check, extra_args))

    # 1. Windows pci.sys MSI-X entry read (`rep movsd`, rcx=4, page-aligned DEV -> stack) and reverse write (`stack -> DEV`).
    msix_entry = bytes.fromhex('0c10e0fe' '00000000' '41000000' '00000000')
    def check_msix_read(out):
        p = ok(4, rcx=0, rsi=DEV + 16, rdi=stack + 16,
               r8=int.from_bytes(msix_entry[:8], 'little'),
               r9=int.from_bytes(msix_entry[8:], 'little'))(out)
        log = [e[:4] for e in out['devices'][0]['log']]
        want = [[0, 4 * i, 4, 0] for i in range(4)]
        if log != want: p.append(f'log {log} != {want}')
        return p
    add('msix-rep-movsd-read', f'rep movsd\nmov r8, qword ptr [{stack:#x}]\nmov r9, qword ptr [{stack + 8:#x}]',
        regs(rcx=4, rsi=DEV, rdi=stack), mem=msix_entry + bytes(16), check=check_msix_read)
    def check_msix_write(out):
        p = ok(4, rcx=0, rsi=stack + 16, rdi=DEV + 16)(out)
        log = [[e[0], e[1], e[2], e[3], int(e[4], 0)] for e in out['devices'][0]['log']]
        want = [[0, 4 * i, 4, 1, int.from_bytes(msix_entry[4 * i:4 * (i + 1)], 'little')] for i in range(4)]
        if log != want: p.append(f'log {log} != {want}')
        return p
    add('msix-rep-movsd-write', 'rep movsd', regs(rcx=4, rsi=stack, rdi=DEV),
        extra_lines=f'memory {stack:#x} {msix_entry.hex()}\n', mem=bytes(32), check=check_msix_write)

    # 2. Widths 1, 2, 4, 8 and DF=0 / DF=1 across MOVS, STOS, LODS, CMPS, SCAS.
    for w, insn in ((1, 'b'), (2, 'w'), (4, 'd'), (8, 'q')):
        # LODS merge behavior + DF=0 and DF=1 counter stepping.
        val = int.from_bytes(dev_init[8:8 + w], 'little')
        base_rax = 0x1122_3344_5566_7788
        want_rax = {1: (base_rax & ~0xff) | val, 2: (base_rax & ~0xffff) | val, 4: val, 8: val}[w]
        add(f'lods{insn}-df0', f'lods{insn}', regs(rax=base_rax, rsi=DEV + 8),
            check=ok(1, rax=want_rax, rsi=DEV + 8 + w))
        add(f'lods{insn}-df1', f'lods{insn}', regs(rax=base_rax, rsi=DEV + 8), rflags=0x400,
            check=ok(1, rax=want_rax, rsi=DEV + 8 - w))
        # STOS single + MMIO->MMIO MOVS.
        add(f'stos{insn}', f'stos{insn}', regs(rax=0xa1b2_c3d4_e5f6_0708, rdi=DEV + 16),
            check=ok(1, rdi=DEV + 16 + w))
        add(f'movs{insn}-mmio-mmio', f'movs{insn}', regs(rsi=DEV, rdi=DEV + 16),
            check=ok(2, rsi=DEV + w, rdi=DEV + 16 + w))

    # TestDevice counter (0xf00) and sequence (0xf08) registers via LODSD / REP STOSQ.
    add('lods-counter', 'lodsd\nsub rsi, 4\nlodsd\nsub rsi, 4\nlodsd', regs(rsi=DEV + 0xf00),
        check=ok(3, rax=2, rsi=DEV + 0xf04))
    add('stos-seq', 'xor eax, eax\nstosq\ninc eax\nstosq', regs(rdi=DEV + 0xf08),
        check=lambda out: ok(2, rax=1, rdi=DEV + 0xf18)(out) + ([f"order_errors {out['devices'][0]['order_errors']}"] if out['devices'][0]['order_errors'] else []))

    # REPE / REPNE CMPS and SCAS (widths 1 and 8, stopping early with exact CF/PF/AF/ZF/SF/OF).
    cmps_ram = b'\x01\x02\x03\x99'
    add('repe-cmpsb', 'repe cmpsb', regs(rcx=5, rsi=DEV, rdi=stack),
        extra_lines=f'memory {stack:#x} {cmps_ram.hex()}\n',
        check=ok(4, rcx=1, rsi=DEV + 4, rdi=stack + 4, rflags=0x11))   # 4 - 0x99: CF|AF
    add('repne-cmpsq', 'repne cmpsq', regs(rcx=3, rsi=DEV, rdi=stack),
        extra_lines=f'memory {stack:#x} {dev_init[8:16].hex()}{dev_init[8:16].hex()}\n',
        check=ok(2, rcx=1, rsi=DEV + 16, rdi=stack + 16, rflags=0x44)) # match on iter 2: ZF|PF
    add('repe-cmpsb-mmio-mmio', 'repe cmpsb', regs(rcx=5, rsi=DEV, rdi=DEV + 16),
        mem=bytes([1, 2, 3]) + bytes(13) + bytes([1, 2, 9]) + bytes(13),
        check=ok(6, rcx=2, rsi=DEV + 3, rdi=DEV + 19, rflags=0x95))    # 3 - 9 = 0xfa: CF|PF|AF|SF
    add('repe-scasb', 'repe scasb', regs(rax=0x01, rcx=4, rdi=DEV),
        check=ok(2, rcx=2, rdi=DEV + 2, rflags=0x95)) # al(1) - [DEV+1](2) = -1: CF|AF|SF
    add('repne-scasq', 'repne scasq', regs(rax=int.from_bytes(dev_init[16:24], 'little'), rcx=4, rdi=DEV),
        check=ok(3, rcx=1, rdi=DEV + 24, rflags=0x44)) # match at offset 16 (3rd qword): ZF|PF

    # 3. Bulk REP on MMIO (`FexcRepMovs` / `FexcRepStos` sites hit device at element width, never 16/32 bytes).
    for name, body, rcx, w, dir_w in (
        ('bulk-movsb', 'rep movsb', 32, 1, 0),
        ('bulk-movsq', 'rep movsq', 8, 8, 0),
        ('bulk-stosb', 'rep stosb', 64, 1, 1),
        ('bulk-stosq', 'rep stosq', 16, 8, 1),
    ):
        def check_bulk(out, rcx=rcx, w=w, dir_w=dir_w):
            p = ok(rcx, rcx=0)(out)
            log = out['devices'][0]['log']
            if [e[1:4] for e in log] != [[i * w, w, dir_w] for i in range(rcx)]:
                p.append(f'bad bulk element log len={len(log)} sample={log[:4]}')
            return p
        add(name, body, regs(rax=0x5a5a_5a5a_5a5a_5a5a, rcx=rcx, rsi=DEV if dir_w == 0 else stack, rdi=DEV if dir_w == 1 else stack),
            extra_lines=f'memory {stack:#x} {(bytes(range(64))).hex()}\n' if dir_w == 0 else '', mem=bytes(256), check=check_bulk)

    # 4. 0x67 addr32, FS:/GS: source overrides, DF=1 on MOVS/STOS/CMPS/SCAS, and RCX = 0 (incl. 0x67 upper-half ignored).
    add('addr32-rep-movsd', bytes.fromhex('67f3a5'),
        regs(rcx=0xdead_0000_0002, rsi=0xbeef_0000_0000 | DEV, rdi=0xcafe_0000_0000 | stack),
        check=ok(2, rcx=0, rsi=DEV + 8, rdi=stack + 8))
    add('addr32-rcx-hi-zero', bytes.fromhex('67f3a5'),
        regs(rcx=0x1_0000_0000, rsi=DEV, rdi=stack),
        check=ok(0, rcx=0x1_0000_0000, rsi=DEV, rdi=stack))
    add('df1-movsd-stosd-cmpsb-scasb',
        'movsd\nstosd\nrepe scasb\ncmpsb',
        regs(rax=0x09, rcx=2, rsi=DEV + 8, rdi=DEV + 12), rflags=0x400,
        mem=bytes([1, 2, 3, 4, 9, 9, 9, 9, 0xaa, 0xbb, 0xcc, 0xdd]) + bytes(16),
        check=ok(7, rcx=0, rsi=DEV + 3, rdi=DEV + 1))
    add('fs-gs-lodsd-movsd', 'fs lodsd\nmov r8d, eax\ngs movsd',
        regs(rsi=0x100, rdi=stack),
        extra_lines=f'fsbase {DEV - 0x100:#x}\ngsbase {DEV - 0xf8:#x}\n',
        check=ok(2, r8=int.from_bytes(dev_init[:4], 'little'), rsi=0x108, rdi=stack + 4))
    add('rep-rcx0', 'rep movsd\nrep stosq\nrep cmpsb\nrep scasd',
        regs(rcx=0, rsi=DEV, rdi=DEV), check=ok(0, rcx=0, rsi=DEV, rdi=DEV))

    # MixedRead (RAM + unassigned crossing `lodsd` / `repe cmpsd`) and Mapped device memory (`--mapped-at`).
    mix_un, mix_gpa, mix_ram = 0x210000, 0xfeb1_0000, 0x20f000
    cases.append(('mixed-read-lodsd-cmpsd', f'rip {CODE:#x}\nrflags 0\ncpl 3\n{regs(rcx=1, rsi=mix_un - 2, rdi=stack)}\n'
                  f'code {asm(f"lodsd{chr(10)}mov r8d, eax{chr(10)}sub rsi, 4{chr(10)}repe cmpsd").hex()}\n'
                  f'region 0x3e0000 0x10000\nregion {mix_ram:#x} 0x1000\nmemory {mix_ram + 0xffe:#x} aabb\n'
                  f'memory {stack:#x} aabbffff\nmmio {mix_un:#x} {mix_gpa:#x} unassigned\n',
                  lambda out: ok(0, r8=0xffffbbaa, rcx=0, rsi=mix_un + 2, rdi=stack + 4, rflags=0x44)(out)
                      + ([f"unassigned {out.get('unassigned_pages')}"] if out.get('unassigned_pages') != [{'page': f'{mix_gpa:#x}', 'reads': 1, 'writes': 0}] else []), ()))
    m_va, m_gpa = 0x220000, 0xd000_0000
    m_code = asm(
        f'rep movsd\nmov esi, {m_va:#x}\nmov edi, {stack + 0x10:#x}\nmov ecx, 2\nrep movsd\n'
        f'mov esi, {DEV:#x}\nmov edi, {m_va:#x}\nmov ecx, 2\nrepe cmpsd\n'
        f'mov r8, qword ptr [{stack + 0x10:#x}]'
    )
    cases.append(('mapped-rep-movsd-cmpsd', f'rip {CODE:#x}\nrflags 0\ncpl 3\n{regs(rcx=2, rsi=DEV, rdi=m_va)}\n'
                  f'code {m_code.hex()}\n{mmio_lines(dev_init)}region 0x3e0000 0x10000\n'
                  f'mmio {m_va:#x} {m_gpa:#x} unassigned\n',
                  ok(4, rcx=0, r8=int.from_bytes(dev_init[:8], 'little'), rflags=0x44), ['--mapped-at', f'{m_gpa:#x},0x200000']))

    # 5. Faults and refusals BEFORE device side effects, plus unassigned writes & SMC & AC & DR0 watchpoint.
    add('preflight-pf-dest', 'movsd', regs(rsi=DEV, rdi=0x500000), check=faulted(14, 0x500000, 6))
    add('preflight-gp-dest', 'movsd', regs(rsi=DEV, rdi=0x8000_0000_0000_0000), check=faulted(13, 0, 0))
    add('preflight-crossing-dest', 'movsd', regs(rsi=DEV, rdi=DEV - 2),
        extra_lines=f'region {PREV:#x} 0x1000\n', check=refused_str('crossing'))
    add('crossing-lodsd', 'lodsd', regs(rsi=DEV - 2),
        extra_lines=f'region {PREV:#x} 0x1000\n', check=refused_str('crossing'))
    add('crossing-stosd', 'stosd', regs(rdi=DEV + 0xffe),
        extra_lines=f'region {NEXT:#x} 0x1000\n', check=refused_str('crossing'))
    add('refuse-tail-movsd', 'movsd', regs(rsi=DEV + 0xff8, rdi=stack), check=refused_str('device'))

    # Unassigned stores counted as writes (reads stays 0), and strict unassigned stops cleanly.
    add('unassigned-stosd', 'rep stosd', regs(rax=0x12345678, rcx=3, rdi=0x210000),
        extra_lines='mmio 0x210000 0xfeb10000 unassigned\n',
        check=lambda out: ([f"stop {out['stop']} {out['reason']}"] if out['stop'] != 'reached' else [])
            + ([f"unassigned {out.get('unassigned_pages')}"] if out.get('unassigned_pages') != [{'page': '0xfeb10000', 'reads': 0, 'writes': 3}] else []))
    add('strict-unassigned-stosd', 'stosd', regs(rdi=0x210000),
        extra_lines='mmio 0x210000 0xfeb10000 unassigned\n', extra_args=['--strict-unassigned'],
        check=lambda out: ([] if (out['stop'], out['reason'].split()[0], out.get('mmio', {}).get('status')) == ('resident', 'unsupported_mmio', 'unassigned') and out.get('unassigned_pages') == [{'page': '0xfeb10000', 'reads': 0, 'writes': 1}] else [f"{out['stop']} {out['reason']} {out.get('mmio')} {out.get('unassigned_pages')}"]))

    # SMC: MOVSD reads `mov r8d, 42; nop; ret` from MMIO over already-executed code, then calls it.
    smc_fn = 0x140000
    smc_old = asm('mov r8d, 7\nret')
    smc_new = asm('mov r8d, 42\nret').ljust(8, b'\x90')
    add('smc-movsd', f'mov eax, {smc_fn:#x}\ncall rax\nmov r9d, r8d\nmov rcx, 2\nrep movsd\nmov eax, {smc_fn:#x}\ncall rax',
        regs(rsi=DEV, rdi=smc_fn), extra_lines=f'body {smc_fn:#x} {smc_old.hex()}\nentry {smc_fn:#x} 1 set 2\n', mem=smc_new,
        check=lambda out: ok(2, r8=42, r9=7, rcx=0)(out))

    # #AC under alignment checking + DR0 watchpoint mid-REP (`rep movsd` traps after 2nd iteration at DEV+4).
    ac_head = asm('mov rax, cr0\nbts rax, 18\nmov cr0, rax\nxor eax, eax')
    ac_code = ac_head + b'\x90' + asm('rep movsd')
    cases.append(('string-ac-misaligned', f'rip {CODE:#x}\nrflags 0x40000\ncpl 0\nswitch {CODE + len(ac_head):#x} 3\n'
                  f'{regs(rcx=2, rsi=DEV + 2, rdi=stack)}\ncode {ac_code.hex()}\n{mmio_lines(dev_init)}region 0x3e0000 0x10000\n',
                  faulted(17, 0, 0, CODE + len(ac_head) + 1), ()))
    dr_pre = asm('mov dr0, r8\nmov dr7, r9')
    dr_body = dr_pre + asm('rep movsd\nnop')
    cases.append(('string-watch-mid-rep', f'rip {CODE:#x}\nrflags 0\ncpl 0\n{regs(rcx=4, rsi=DEV, rdi=stack, r8=DEV + 4, r9=0x30001)}\n'
                  f'code {dr_body.hex()}\n{mmio_lines(dev_init)}region 0x3e0000 0x10000\n',
                  faulted(1, 0, 0, CODE + len(dr_pre), dev_touches=2, rcx=2, rsi=DEV + 8, rdi=stack + 8), ()))

    # 6. Compat-32 string MMIO at CPL 3: flat `rep stosd`/`rep movsd`, `ss: movsd` & `es: lodsd` with null DS,
    # and `ss: cmpsd` crossing 4 GiB (#SS(0) before touching device). Entered from CPL 0 via GDT + IRETQ.
    c32_gdt, c32_gdtr, c32_rsp = 0x3e5000, 0x3e5040, 0x3e8000
    c32_gdt_bytes = b''.join(g.to_bytes(8, 'little') for g in (0, 0x00af9b000000ffff, 0x00cf93000000ffff, 0x00cffb000000ffff, 0x00cff3000000ffff))
    c32_gdtr_bytes = (len(c32_gdt_bytes) - 1).to_bytes(2, 'little') + c32_gdt.to_bytes(8, 'little')
    c32_tables = f'memory {c32_gdt:#x} {c32_gdt_bytes.hex()}\nmemory {c32_gdtr:#x} {c32_gdtr_bytes.hex()}\n'
    def enter32(ds_sel, rax=0, rcx=0, rsi=0, rdi=0):
        return asm(
            f'lgdt [{c32_gdtr:#x}]\nmov eax, 0x23\nmov es, ax\nmov eax, {ds_sel:#x}\nmov ds, ax\n'
            f'push 0x23\nmov r10, {c32_rsp:#x}\npush r10\npush 2\npush 0x1b\nlea r10, [rip + 1f]\npush r10\n'
            f'mov rax, {rax:#x}\nmov rcx, {rcx:#x}\nmov rsi, {rsi:#x}\nmov rdi, {rdi:#x}\niretq\n1:'
        )
    c32_flat_pre = enter32(0x23, rax=0x11223344, rcx=2, rsi=DEV, rdi=DEV)
    c32_flat = c32_flat_pre + bytes.fromhex('f3ab') + b'\xbe' + DEV.to_bytes(4, 'little') + b'\xbf' + stack.to_bytes(4, 'little') + bytes.fromhex('b902000000f3a5')
    cases.append(('compat32-rep-stosd-movsd', f'rip {CODE:#x}\nrflags 0\ncpl 0\n'
                  f'{regs(rsp=0x3e9000)}\ncode {c32_flat.hex()}\n'
                  f'{mmio_lines(dev_init)}region 0x3e0000 0x10000\n{c32_tables}',
                  ok(4, rcx=0, rsi=DEV + 8, rdi=stack + 8), ()))
    # Note `36 a5` (`ss: movsd`, stack -> DEV+16), `be (DEV+4)` (`mov esi, DEV+4`), `26 ad` (`es: lodsd`), with DS null!
    c32_ss_es_pre = enter32(0, rsi=stack, rdi=DEV + 16)
    c32_ss_es = c32_ss_es_pre + bytes.fromhex('36a5') + b'\xbe' + (DEV + 4).to_bytes(4, 'little') + bytes.fromhex('26ad')
    cases.append(('compat32-ss-es-null-ds', f'rip {CODE:#x}\nrflags 0\ncpl 0\n'
                  f'{regs(rsp=0x3e9000)}\ncode {c32_ss_es.hex()}\n'
                  f'{mmio_lines(dev_init)}region 0x3e0000 0x10000\n{c32_tables}memory {stack:#x} efbeadde\n',
                  ok(2, rax=int.from_bytes(dev_init[4:8], 'little'), rsi=DEV + 8, rdi=DEV + 20), ()))
    # Compat-32 `ss: cmpsd` (`36 a7`) with ESI = 0xffff_fffe (4 GiB wrap on source under SS) and EDI = DEV (readable): #SS(0) before device!
    c32_wrap_pre = enter32(0, rsi=0xffff_fffe, rdi=DEV)
    c32_wrap = c32_wrap_pre + bytes.fromhex('36a7')
    cases.append(('compat32-ss-cmpsd-wrap-ss0', f'rip {CODE:#x}\nrflags 0\ncpl 0\n'
                  f'{regs(rsp=0x3e9000)}\ncode {c32_wrap.hex()}\n{mmio_lines(dev_init)}region 0x3e0000 0x10000\n{c32_tables}',
                  faulted(12, 0, 0, at=CODE + len(c32_wrap_pre), dev_touches=0), ()))
    return cases


def run_cases(a, host, runtime, cases, report, key):
    failures, rows = [], []
    def one(job):
        (name, text, check, *extra), block = job
        rc, out, err = driver(host, runtime, a.fexc, text, a.out / key / f'{name}-{block}', ([block] if block else []) + list(*extra), launch=a.launch)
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
    """Each vCPU, at CPL 3: rcx iterations of a counter read (r10 counts values not above the previous one) and a sequence
    write of its iteration number (r9); then a SYSCALL to a HLT. A halted vCPU still takes kicks,
    and the driver ends it once every kicker is done, so no kick is cut off however late a busy Mac runs the kickers."""
    wrmsr = lambda index, value: f'mov ecx, {index:#x}\nmov eax, {value & 0xffffffff:#x}\nmov edx, {value >> 32:#x}\nwrmsr\n'
    halt = CODE + 0x1000
    # EFER.SCE, STAR, LSTAR
    start = ref.assemble('mov ecx, 0xc0000080\nrdmsr\nor eax, 1\nwrmsr\n' + wrmsr(0xc0000081, 0x23 << 48 | 0x10 << 32)
                         + wrmsr(0xc0000082, halt) + f'mov ecx, {iterations}')
    body = start + ref.assemble(f'''
        nop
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
        syscall''')
    text = f'body {CODE:#x} {body.hex()}\nbody {halt:#x} f4\n{mmio_lines()}'
    for v in range(n):
        text += f'cpu\nrip {CODE:#x}\nrflags 0\ncpl 0\nswitch {CODE + len(start):#x} 3\n{regs()}\n'
    return text


def kicks(a, host, runtime, report):
    failures, runs, rc = [], [], 0
    for n in a.cpus:
        for block in (None, 1):
            extra = [x for v in range(n) for x in ('--kick-vcpu', v)] + ['--kicks', a.kicks] + ([block] if block else [])
            if rc == 'timeout': break          # a lost kick: its kicker waits for ever, here and in every other run
            rc, out, err = driver(host, runtime, a.fexc, kick_program(n, a.iterations), a.out / 'kicks' / f'{n}-{block}', extra, launch=a.launch, timeout=60)
            problems = []
            if out is None: problems.append(f'driver {rc}: {err}')
            else:
                dev = out['devices'][0]
                for v, c in enumerate(out['cpus']):
                    if c['stop'] != 'resident' or not c['reason'].startswith('halted '): problems.append(f"cpu{v} stop {c['stop']} {c['reason']}")
                    g = [int(x, 0) for x in c['gpr']]
                    if g[9] != a.iterations or g[10] != 0: problems.append(f'cpu{v} r9 {g[9]} r10 {g[10]}')
                    if dev['reads'][v] != a.iterations or dev['writes'][v] != a.iterations or c['mmio']['completed'] != 2 * a.iterations:
                        problems.append(f"cpu{v} device reads {dev['reads'][v]} writes {dev['writes'][v]} completed {c['mmio']['completed']} != {a.iterations}")
                    problems += [f'cpu{v} {p}' for p in kick_checks(c, a.kicks + 1)]     # and the driver's own, to end it
                if dev['order_errors']: problems.append(f"{dev['order_errors']} order errors")
                stops = [c['kicks']['stops'] for c in out['cpus']]
                runs.append({'cpus': n, 'block': block, 'stops': stops})
            if problems: failures.append(f'kicks n={n} block={block}: {"; ".join(problems)[:800]}')
    report['kicks'] = {'runs': runs, 'iterations': a.iterations, 'kicks': a.kicks, 'failures': failures}
    return failures


def contain(a, host, runtime, report):
    code = ref.assemble('mov eax, dword ptr [rbx + 8]\nmov ecx, 1')
    rc, out, err = driver(host, runtime, a.fexc, f'rip {CODE:#x}\nrflags 0\n{regs(rax=0x1234)}\ncode {code.hex()}\n{mmio_lines(bytes(16))}', a.out / 'contain', ['--tamper', 'mmio'], launch=a.launch)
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
            rc, out, err = driver(host, runtime, a.fexc, text, a.out / name, extra, launch=a.launch)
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
        rc, out, err = driver(host, runtime, a.fexc, text, a.out / name, extra, launch=a.launch)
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
                          sets=launch.sets({'debug.store.code_limit': 524288}), launch=a.launch)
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

    # S3b 2-vCPU Case B: deferred TestDevice MMIO polling with Header invariant, and barrier release.
    hooks_host, hooks_runtime = a.hooks_host, a.hooks_runtime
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
                          sets=launch.sets({'debug.store.code_limit': 524288}), launch=a.launch)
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
    rc, out, err = driver(host, runtime, a.fexc, m_text, a.out / 'mixed-ram-unassigned', launch=a.launch)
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
                          ['--s3b-test', f'readable-pages-retry,{rp_sig1:x},{rp_go0:x},{rp_done1:x}'], launch=a.launch)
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
                          ['--s3b-test', f'ins-split,{ins_go0:x},{ins_buf:x}'], launch=a.launch)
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
                          ['--s3b-test', f'retfar-split,{rf_go0:x},{rf_slot:x}'], launch=a.launch)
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
                          ['--s3b-test', f'mailbox-contended,{mb_sig0:x},{mb_go0:x},{mb_gpa:x}'], launch=a.launch)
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
                          ['--s3b-test', f'drop-slot-reuse,{ds_s0:x},{ds_g0:x},{ds_s1:x},{ds_g1:x},{ds_target:x},{ds_done0:x}'], launch=a.launch)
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
                           '--s3b-test', f'mapped-unassigned-reset,{mu_go0:x}'], launch=a.launch)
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
                          ['--s3b-test', f'step-split,{ss_sig0:x},{ss_go0:x},{ss_target:x}'], launch=a.launch)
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
    hooks_host, hooks_runtime = a.hooks_host, a.hooks_runtime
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
                          ['--code-cache', str(2 << 20), '--compile-deadline-ms', '30000',
                           '--s3b-test', f'held-exit-race,{sig1:x},{go0:x},{go1:x},{go2:x},{done1:x},{target_page:x}'],
                          sets=launch.sets({'debug.store.code_limit': 2097152, 'debug.run.watchdog': 30}), launch=a.launch)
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
    hooks_host, hooks_runtime = a.hooks_host, a.hooks_runtime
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
                          sets=launch.sets({'debug.store.code_limit': 2097152}), launch=a.launch)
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


TRIES = 5                  # xmc, boundary: runs of one combination before "vCPU 0 never met the rewrite" is a failure
# Loop rounds, times --xmc-iterations, of a vCPU 0 that makes no device access: it must still run when vCPU 1 has started.
LONG = 100


def until_met(tag, run):
    """A race with a peer's rewrites: `run(k)` -> (problems, met, what was seen) again until vCPU 0 met the rewrite, at most
    TRIES times; a problem ends it at once. Never meeting it is a problem: such runs check nothing."""
    for k in range(TRIES):
        problems, met, seen = run(k)
        print(f"{tag} try {k + 1}: {'FAIL' if problems else 'met' if met else 'not met'} {seen}", flush=True)
        if problems or met: return problems
    return [f'vCPU 0 never met the rewrite in {TRIES} runs (the last: {seen})']


def xmc(a, host, runtime, report):
    """Cross-modifying code at a device access (the independent review's repro): vCPU 0 loops `mov eax, [rbx + 0x10]` on the
    device page while vCPU 1 rewrites it (the same byte; load <-> store; another register; INT3 <-> the load, as Linux's
    text_poke_bp does), with no synchronisation. x86 runs the old or the new instruction: vCPU 0 must reach its end, or
    (INT3) take #BP (a trap: RIP after the INT3), never stop otherwise; every iteration makes exactly one device access (accesses =
    iterations done). Also INT3 over a plain RAM load (a step that meets a system instruction).
    A run in which vCPU 0 never met the rewrite shows nothing, so each combination runs until it did (`until_met`): its page
    was invalidated, and for `toggle` the device saw loads and stores, for `reg` RDX holds the device's value, for INT3 it
    took #BP."""
    asm, failures, runs = ref.assemble, [], []
    c0 = asm('1: mov eax, dword ptr [rbx + 0x10]\ndec rcx\njnz 1b')
    peer = {'same': 'mov byte ptr [0x100000], 0x8b', 'toggle': 'mov byte ptr [0x100000], 0x89\nmov byte ptr [0x100000], 0x8b',
            'reg': 'mov byte ptr [0x100001], 0x53\nmov byte ptr [0x100001], 0x43',
            'int3': 'mov byte ptr [0x100000], 0xcc\nmov byte ptr [0x100000], 0x8b'}
    value = 0x11223344                                    # the device's dword at 0x10, which `reg`'s new instruction loads into EDX
    for mode, ram in [(m, False) for m in peer] + [('int3', True)]:
        c1 = asm(f'1: {peer[mode]}\ndec rcx\njnz 1b')
        rounds = a.xmc_iterations * (LONG if ram else 1)
        for block in (None, 1):
            text = f'body {CODE:#x} {c0.hex()}\nbody 0x101000 {c1.hex()}\nmemory 0x100800 00\n{mmio_lines(bytes(16) + value.to_bytes(4, "little"))}'
            text += ('region 0x300000 0x1000\n' if ram else '') + f'cpu\nrip {CODE:#x}\nrflags 0\n{regs(rcx=rounds, rbx=0x300000 if ram else DEV)}\n'
            text += f'cpu\nrip 0x101000\nrflags 0\n{regs(rcx=a.xmc_peer)}\n'
            def run(k):
                rc, out, err = driver(host, runtime, a.fexc, text, a.out / 'xmc' / f'{mode}-{ram}-{block}-{k}', [block] if block else [], launch=a.launch)
                if out is None: return [f'driver {rc}: {err}'], False, None
                problems = []
                c, peer_out = out['cpus']
                left = int(c['gpr'][1], 0)
                bp = c['stop'] == 'guest_fault' and [int(x, 0) for x in c['fault']] == [3, 0, 0, CODE + 1]   # a trap: RIP after it
                if not (c['stop'] == 'reached' and left == 0) and not (mode == 'int3' and bp):
                    problems.append(f"vCPU 0 stop {c['stop']} {c['reason']} fault {c['fault']} rip {c['rip']} rcx {left}")
                if peer_out['stop'] != 'reached': problems.append(f"vCPU 1 stop {peer_out['stop']} {peer_out['reason']}")
                done = rounds - left
                seen = {'mode': mode, 'ram': ram, 'block': block, 'stop': c['stop'], 'iterations': done, 'steps': c['stats']['steps'],
                        'invalidations': c['stats']['invalidations']}
                met = seen['invalidations'] >= 1
                if not ram:
                    d = out['devices'][0]
                    reads, writes = d['reads'][0], d['writes'][0]
                    seen.update(reads=reads, writes=writes)
                    if reads + writes != done or c['mmio']['completed'] != done:
                        problems.append(f"device accesses {reads}+{writes}, completed {c['mmio']['completed']} != iterations {done}")
                    if mode == 'toggle': met = met and reads >= 1 and writes >= 1
                    elif writes: problems.append(f'{writes} device writes, but neither instruction stores')
                if mode == 'reg': met = met and int(c['gpr'][2], 0) == value
                if mode == 'int3': met = met and bp
                runs.append(seen)
                return problems, met, seen
            problems = until_met(f'xmc {mode} ram={ram} block={block}', run)
            if problems: failures.append(f"xmc {mode} ram={ram} block={block}: {'; '.join(problems)}")
    report['xmc'] = {'runs': runs, 'failures': failures}
    return failures


def boundary(a, host, runtime, report):
    """An interrupt made eligible by an instruction a peer rewrote in (so vCPU 0 meets it in a single-instruction step): vCPU 0
    runs at CPL 0 with IF = 0 and vector 0x40 pending, looping `push 0x202; X; dec rcx; jnz` while vCPU 1 toggles X between
    POP RAX and POPF (which sets IF: no shadow), or `X; dec rcx; jnz` with X toggling NOP <-> STI (a shadow: one more
    instruction). The delivery must be at the boundary tools/models/delivery_model.py `recognise` first allows after X; a run in
    which vCPU 0 never met the changed X reaches its end, and each combination runs until one is delivered (`until_met`)."""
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
                    f'cpu\nrip {CODE:#x}\nrflags 0\nif 0\ncpl 0\nsvr 0x1ff\npost {CODE:#x} 0x40\n{regs(rcx=a.xmc_iterations * LONG)}\n'
                    f'cpu\nrip 0x101000\nrflags 0\n{regs(rcx=a.xmc_peer)}\n')
            def run(k):
                rc, out, err = driver(host, runtime, a.fexc, text, a.out / 'boundary' / f'{name}-{block}-{k}', [block] if block else [], launch=a.launch)
                if out is None: return [f'driver {rc}: {err}'], False, None
                problems, c = [], out['cpus'][0]
                if c['stop'] == 'guest_fault':
                    d = c.get('delivered', {})
                    got = (d.get('vector'), int(d.get('frame', ['0'])[0], 0))
                    if got != (64, want): problems.append(f'delivered {got}, want (64, {want:#x})')
                elif c['stop'] != 'reached': problems.append(f"vCPU 0 stop {c['stop']} {c['reason']}")
                seen = {'mode': name, 'block': block, 'stop': c['stop'], 'steps': c['stats']['steps'], 'invalidations': c['stats']['invalidations']}
                runs.append(seen)
                return problems, c['stop'] == 'guest_fault', seen
            problems = until_met(f'boundary {name} block={block}', run)
            if problems: failures.append(f"boundary {name} block={block}: {'; '.join(problems)}")
    report['boundary'] = {'runs': runs, 'failures': failures}
    return failures


# The parts, in the order they run: name -> part(a, host, runtime, report).
PARTS = {'corpus': corpus,
         'faults': lambda a, host, runtime, report: run_cases(a, host, runtime, fault_cases(), report, 'faults'),
         'refusals': lambda a, host, runtime, report: run_cases(a, host, runtime, refusal_cases(), report, 'refusals'),
         'emulated': lambda a, host, runtime, report: run_cases(a, host, runtime, emulated_cases(), report, 'emulated'),
         'unassigned': lambda a, host, runtime, report: run_cases(a, host, runtime, unassigned_cases(), report, 'unassigned'),
         'strings': lambda a, host, runtime, report: run_cases(a, host, runtime, string_cases(), report, 'strings'),
         'kicks': kicks,
         'flush-return': flush_return,
         'held-exit-race': lambda a, host, runtime, report: held_exit_race(a, report),
         'midblock-shadow': lambda a, host, runtime, report: midblock_shadow(a, report),
         'contain': contain, 'xmc': xmc, 'boundary': boundary}
HOOKED = ('flush-return', 'held-exit-race', 'midblock-shadow')     # parts that run the build `hooks`


def judged(report, failures):
    """The results of the parts in `report`, given their failure lines."""
    return tkr.from_failures([(f'{k}/{n}', pre) for k, g in report.items() for n, pre in (g.get('names') or [(k, k)])], failures).rows


class M3(Driver):
    """One group per part; its checks are the part's runs."""

    @dataclass
    class Params:
        only: list = field(default_factory=lambda: ['corpus', 'faults', 'refusals', 'emulated', 'unassigned', 'strings', 'kicks', 'contain', 'xmc', 'boundary'])
        programs: int = 60
        seed: int = 20261029
        parallel: int = 4
        kicks: int = 1000
        iterations: int = 20000
        cpus: list = field(default_factory=lambda: [1, 2, 3, 4])
        xmc_iterations: int = 300_000       # xmc: device-access loop rounds of vCPU 0
        xmc_peer: int = 20_000_000          # xmc: code rewrites of vCPU 1

    def args(self, case, out, launch, fexc, hooks_host, hooks_runtime):
        return types.SimpleNamespace(**dataclasses.asdict(case.params), out=out, launch=launch, fexc=fexc,
                                     hooks_host=hooks_host, hooks_runtime=hooks_runtime)

    def groups(self, ctx, case):
        if unknown := set(case.params.only) - set(PARTS): raise ValueError(f'no part {", ".join(sorted(unknown))}')
        # `DRY`: `driver` starts no VM, and every part still names its results.
        a = self.args(case, ctx.out, DRY, None, 'dry', 'dry')
        for name, part in PARTS.items():
            if name not in case.params.only: continue
            report = {}
            with contextlib.redirect_stdout(io.StringIO()): part(a, None, None, report)
            # (the corpus: assembling it costs more than running it, and a run holds four cores)
            yield Group(name, checks=tuple(r['name'] for r in judged(report, [])), data=corpus_programs(a.programs, a.seed) if name == 'corpus' else None)

    def run(self, ctx, case, group):
        hooks = build('hooks') if group.name in HOOKED else (None, None)
        host, runtime = build('natemu')
        a = self.args(case, ctx.out, ctx.launch_file, ctx.need('fexc'), *hooks)
        a.corpus = group.data
        report = {}
        failures = PARTS[group.name](a, host, runtime, report)
        for r in judged(report, failures): ctx.check(Check(r['name'], r['outcome'], r['diffs']))
