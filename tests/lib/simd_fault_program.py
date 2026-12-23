"""One SSE or AVX instruction run in a program of its own and judged: `case` describes it, `run` runs it, `judge` compares its
fault, registers and memory with the case's `want` and with the same program cut before the instruction."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E402,F401
import json
import fp_deviations as dev
import program_judge
import ref
from testkit import program_harness

D = 0x200000                      # data: two pages, D and D + 0x1000
CODE = 0x10000
XMM = [(0x1111111111111111 * (i + 1) & (2**64 - 1), 0x0f0e0d0c0b0a0908 + i) for i in range(16)]
GPR0 = {'rax': D + 0x100, 'rbx': D + 0x1000 - 8, 'rcx': 0x1234, 'rdx': 0xabcdef, 'rsi': D + 0x1000, 'rdi': D + 0x200}
NONCANON = 0x0000_8000_0000_0000
PRELUDE = ['mov ecx, 0x1234', 'mov edx, 0xabcdef']
AFTER = ['mov ecx, 1', 'mov edx, 2', 'hlt']


YMMH = [f'vinserti128 ymm{i}, ymm{i}, xmmword ptr [{D + 0x600 + 16 * i}], 1' for i in range(16)]


def case(name, insn, setup=(), want=None, regs=None, prelude=(), cpl=3, xcr0=7, ymmh=True, at=None, lines=None, sse=True):
    pre = (YMMH if ymmh and xcr0 == 7 else []) + list(prelude) + PRELUDE
    return {'name': name, 'pre': pre, 'lines': lines or [insn], 'setup': list(setup), 'want': want, 'regs': {**GPR0, **(regs or {})},
            'cpl': cpl, 'xcr0': xcr0, 'insn': insn, 'at': at, 'sse': sse}


def description(c, code):
    lines = [f'rip {CODE:#x}', 'rflags 0x202', 'gpr ' + ' '.join(f'{c["regs"].get(r, 0):#x}' for r in ref.REGS), f'code {code.hex()}',
             f'region {D:#x} 0x2000', f'cpl {c["cpl"]}', f'sse {int(c["sse"])}'] + ([f'xcr0 {c["xcr0"]}'] if c['xcr0'] else [])
    lines += [f'xmm {i:#x} {lo:#x} {hi:#x}' for i, (lo, hi) in enumerate(XMM)]
    lines += [f'memory {D:#x} ' + bytes(range(256)).hex() * 32]
    return '\n'.join(lines + c['setup']) + '\n'


_CODE, _CUT = {}, {}


def assemble(programs):
    """{a program's lines: (its code, each line's offset)} of these programs too, the new ones from one assembler run."""
    new = [p for p in dict.fromkeys(map(tuple, programs)) if p not in _CODE]
    if new:
        code, at = ref.assemble('\n'.join(f'p{k}_0:\n' + '\n'.join(f'{l}\np{k}_{i}:' for i, l in enumerate(p, 1)) for k, p in enumerate(new)), labels=True)
        for k, p in enumerate(new):
            offsets = [at[f'p{k}_{i}'] - at[f'p{k}_0'] for i in range(len(p) + 1)]
            _CODE[p] = code[at[f'p{k}_0']:at[f'p{k}_{len(p)}']], offsets[:-1]
    return _CODE


def assemble_cases(cases):
    """Every program `judge` runs for `cases`, assembled at once: one clang for a worker instead of one or two for a check."""
    assemble([p for c in cases for p in (c['pre'] + c['lines'] + AFTER, c['pre'] + ['hlt'])])


def run(a, host, runtime, c, lines, tag):
    """(the report, each line's offset, the error) of `lines`. The program cut before the instruction is the same for many
    cases: it runs once in a worker."""
    code, offsets = assemble([lines])[tuple(lines)]
    cut = (description(c, code), a.max_block) if lines == c['pre'] + ['hlt'] else None
    if cut in _CUT: return _CUT[cut], offsets, None
    work = a.out / 'work' / tag; work.mkdir(parents=True, exist_ok=True)
    (work / 'program.txt').write_text(description(c, code))
    r = program_harness.start(program_harness.command(host, runtime, a.fexc, work / 'program.txt', work, a.launch) + ([str(a.max_block)] if a.max_block else []) +
                              program_harness.CODE_SHAPE)
    if r.returncode: return None, offsets, r.stderr.strip()[-300:]
    vm = json.loads(r.stdout)
    if cut: _CUT[cut] = vm
    return vm, offsets, None


RESET_MXCSR = 0x1f80     # the driver's MXCSR before every program (these cases never set `mxcsr`)


def mx_of(c):
    """The structured expected MXCSR of a case that judges it (`want` = ['mxcsr', value]), else None."""
    return dev.make_mx(RESET_MXCSR, c['want'][1]) if c['want'] and c['want'][0] == 'mxcsr' else None


def judge_kind(a, host, runtime, c):
    """(problems, kind): kind is ok, deviated (as documented) or fail."""
    res = judge_state(a, host, runtime, c)
    return res if isinstance(res, tuple) else (res, 'fail' if res else 'ok')


def judge(a, host, runtime, c):
    """The problems (empty: as expected, or deviated as documented)."""
    return judge_kind(a, host, runtime, c)[0]


def judge_state(a, host, runtime, c):
    lines = c['pre'] + c['lines'] + AFTER
    vm, offsets, err = run(a, host, runtime, c, lines, c['name'])
    if vm is None: return [f'driver: {err}']
    fault_line = len(c['pre']) + (c['at'] or 0)
    rip = CODE + offsets[fault_line]
    want = c['want']
    if want is None:
        return [] if program_judge.at_hlt(vm, CODE + offsets[-1]) else [f"did not reach hlt: {vm['stop']} {vm['reason']} {vm['fault']} rip {vm['rip']}"]
    if want[0] == 'stop':
        ok = vm['stop'] == 'resident' and vm['reason'].startswith(want[1]) and int(vm['rip'], 0) == rip
        return [] if ok else [f"stop {vm['stop']} {vm['reason']} rip {vm['rip']}, want {want[1]} at {rip:#x}"]
    if want[0] == 'ones':
        n = want[1]
        got = [int(v, 0) for v in vm['xmm'][2 * n:2 * n + 2]] + ([int(v, 0) for v in vm['ymmh'][2 * n:2 * n + 2]] if 'ymm' in c['insn'] else [])
        ok = program_judge.at_hlt(vm, CODE + offsets[-1]) and all(v == 2**64 - 1 for v in got)
        return [] if ok else [f"ymm{n} {got} ({vm['stop']} {vm['reason']}), want all ones"]
    if want[0] == 'reg':
        n, vals = want[1], want[2]
        got = ([int(v, 0) for v in vm['xmm'][2 * n:2 * n + 2]] + [int(v, 0) for v in vm['ymmh'][2 * n:2 * n + 2]])[:len(vals)]
        ok = program_judge.at_hlt(vm, CODE + offsets[-1]) and got == vals
        return [] if ok else [f"ymm{n} {[hex(v) for v in got]} ({vm['stop']} {vm['reason']}), want {[hex(v) for v in vals]}"]
    if want[0] == 'mem':
        m = bytes.fromhex(vm['memory'][0]['data'])[want[1] - D:want[1] - D + len(want[2]) // 2].hex()
        ok = program_judge.at_hlt(vm, CODE + offsets[-1]) and m == want[2]
        return [] if ok else [f"memory {m} ({vm['stop']} {vm['reason']}), want {want[2]}"]
    if want[0] == 'mxcsr':
        if not program_judge.at_hlt(vm, CODE + offsets[-1]): return [f"did not reach hlt: {vm['stop']} {vm['reason']} {vm['fault']} rip {vm['rip']}"]
        kind, why = dev.mxcsr_verdict(mx_of(c), vm, int(vm['mxcsr'], 0))
        return ([why] if why else []), kind
    if want[0] == 'roundtrip':
        cut, _, err = run(a, host, runtime, c, c['pre'] + ['hlt'], c['name'] + '-cut')
        if cut is None: return [f'cut run: {err}']
        problems = [] if program_judge.at_hlt(vm, CODE + offsets[-1]) else [f"did not reach hlt: {vm['stop']} {vm['reason']} {vm['fault']}"]
        problems += [f'{k} not restored' for k in ('xmm', 'ymmh') if vm[k] != cut[k]]
        img = bytes.fromhex(vm['memory'][0]['data'])[0x800:0x800 + 832]
        q = lambda b, o: [int.from_bytes(b[o + 8 * i:o + 8 * i + 8], 'little') for i in range(32)]
        if c['lines'][0] == 'mov eax, 7' and q(img, 160) != [int(v, 0) for v in cut['xmm']]: problems.append('image XMM area')
        if q(img, 576) != [int(v, 0) for v in cut['ymmh']]: problems.append('image YMM_Hi128 area')
        if not any(q(img, 576)): problems.append('YMM_Hi128 all zero: the case tests nothing')
        return problems
    if want[0] == 'nocode':
        # A refused form (fexc's `want[1]`): since the no-stop change #UD at the instruction, a REFUSED decode, not a stop.
        ok = vm['stop'] == 'guest_fault' and int(vm['fault'][0], 0) == 6 and int(vm['rip'], 0) == rip and vm['stats']['decodes'].get(f'{0x7b:#x}')
        return [] if ok else [f"stop {vm['stop']} {vm['reason']} {vm['fault']} rip {vm['rip']}, want the REFUSED #UD ({want[1]}) at {rip:#x}"]
    problems = []
    got = [int(v, 0) for v in vm['fault']]
    if vm['stop'] != 'guest_fault' or got[:3] != want or got[3] != rip:
        problems.append(f"fault {vm['stop']} {vm['reason']} {vm['fault']} rip {vm['rip']}, want {want} at {rip:#x}")
    # The same program cut before the instruction (a hlt there): every register and the data region must be equal.
    if c['at'] is None:
        cut, _, err = run(a, host, runtime, c, c['pre'] + ['hlt'], c['name'] + '-cut')
        if cut is None: return problems + [f'cut run: {err}']
        if not program_judge.at_hlt(cut, rip): problems.append(f"cut run did not reach its hlt: {cut['stop']} {cut['reason']} {cut['rip']}")
        for k in ('gpr', 'xmm', 'ymmh', 'mxcsr'):
            if vm[k] != cut[k]: problems.append(f'{k} changed at the fault')
        if vm['memory'][0]['data'] != cut['memory'][0]['data']:
            m, m0 = vm['memory'][0]['data'], cut['memory'][0]['data']
            problems.append(f'memory written at +{next(i for i in range(len(m)) if m[i] != m0[i]) // 2:#x}')
    return problems
