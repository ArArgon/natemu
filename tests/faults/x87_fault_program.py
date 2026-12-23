"""One x87 instruction run in a program of its own (its layout is simd_fault_program's): the driver description and the judge."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E402,F401
import program_judge
import ref
from simd_fault_program import AFTER, CODE, D, GPR0


def description(c, code):
    regs = dict(GPR0)
    setup = []
    for s in c['setup']:
        if s.startswith('gpr-'):
            r, v = s[4:].split(); regs[r] = int(v, 0)
        else: setup.append(s)
    lines = [f'rip {CODE:#x}', 'rflags 0x202', 'gpr ' + ' '.join(f'{regs.get(r, 0):#x}' for r in ref.REGS), f'code {code.hex()}',
             f'region {D:#x} 0x2000', f'cpl {c["cpl"]}', 'sse 1']
    lines += [f'memory {D:#x} ' + bytes(range(256)).hex() * 32]
    return '\n'.join(lines + setup) + '\n', regs


def judge(c, code, vm, offsets, regs):
    problems = []
    k = len(c['lines']) - len(AFTER) - 1
    rip = CODE + offsets[k]
    gpr = [int(v, 0) for v in vm['gpr']]
    vm['gpr'] = gpr
    mem = bytes.fromhex(vm['memory'][0]['data'])
    want = c['want']
    if want and want[0] == 'stop':
        if vm['stop'] != 'resident' or not vm['reason'].startswith(want[1]) or int(vm['rip'], 0) != rip:
            problems.append(f"stop {vm['stop']} {vm['reason']} rip {vm['rip']}, want {want[1]} at {rip:#x}")
    elif want and want[0] == 'nocode':
        # A refused form: since the no-stop change #UD at the instruction (a REFUSED decode), not a stop.
        if vm['stop'] != 'guest_fault' or int(vm['fault'][0], 0) != 6 or int(vm['rip'], 0) != rip or not vm['stats']['decodes'].get(f'{0x7b:#x}'):
            problems.append(f"stop {vm['stop']} {vm['reason']} {vm['fault']} rip {vm['rip']}, want the REFUSED #UD ({want[1]}) at {rip:#x}")
    elif want:
        _, vector, cr2, error = want
        got = [int(v, 0) for v in vm['fault']]
        if vm['stop'] != 'guest_fault' or got[:3] != [vector, cr2, error] or got[3] != rip:
            problems.append(f"fault {vm['stop']} {vm['reason']} {vm['fault']} rip {vm['rip']}, want {[vector, cr2, error]} at {rip:#x}")
        if 'mov rax, cr0' not in c['lines'] and gpr != [regs.get(r, 0) for r in ref.REGS]:
            problems.append(f'gpr {gpr}')
    elif not program_judge.at_hlt(vm, CODE + offsets[-1]):
        problems.append(f"did not reach hlt: {vm['stop']} {vm['reason']} {vm['fault']} rip {vm['rip']}")
    if c['x87']:
        x = vm['x87']
        mm = [int(v, 0) for v in x['mm']]
        state = (x['top'], int(x['ftw'], 0), {r: mm[r] for r in c['x87']['st']}, x['c'], int(x['exceptions'], 0), x['ie'] | x['pe'] | x['sf'])
        if state != (c['x87']['top'], c['x87']['ftw'], c['x87']['st'], [0, 0, 0, 0], 0, 0):
            problems.append(f'x87 state {state}')
    if c['mem_check']:
        a, n = c['mem_check']
        if mem[a - D:a - D + n] != (bytes(range(256)) * 32)[a - D:a - D + n]: problems.append(f'bytes at {a:#x} written')
    for r in c.get('check', lambda vm, mem: ())(vm, mem[0:]):
        if r is not True: problems.append(r)
    return problems
