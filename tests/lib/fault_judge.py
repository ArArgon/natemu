"""Judges one precise-fault case (fault_cases.expectations): the driver description it runs and natemu's final state against
its expected fault, registers, memory and leaf A/D bits."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E402,F401
import delivery_check
import program_judge
import ref
from memory_faults import layout


def case_description(case):
    """The driver description of a fault case (`expectations`): its program, controls and table mutations (an
    `entry` edit's level resolved: a leaf is the PTE, or the PDE of a 2 MiB page)."""
    _, p, mut = case[:3]
    m = layout(p, mut)
    out = program_judge.description(p) + ''.join(f'{k} {page:#x}\n' for k in ('unmap', 'readonly') for page in mut.get(k, []))
    out += ''.join(f'{k} {mut[k]}\n' for k in ('cpl', 'wp', 'smep', 'nxe') if k in mut)
    out += ''.join(f'large {r:#x}\n' for r in mut.get('large', []))
    for va, level, set_, clear in mut.get('entry', []):
        level = level or m.leaf(va)[0]
        out += (f'entry {va:#x} {level} set {set_:#x}\n' if set_ else '') + (f'entry {va:#x} {level} clear {clear:#x}\n' if clear else '')
    return out

ATOMIC = 'unsupported_atomic'      # a probe's kind: the VM stops so at the instruction, before any effect
REFUSED = 'unsupported_form'       # the same for a form fexc refuses (straddle probes), an `unsupported` outcome

def evaluate(case, out):
    """{'expected_fault', 'vm', 'outcome', 'diffs'} of the VM's final state `out` (driver JSON) for a fault case (or
    one expected to run to its end), with its leaf A/D bits."""
    _, p, _, f, off, prefix, _, ad = case
    rip = ref.num(p['rip']) + off
    want = [*f, rip] if f else [0, 0, 0, 0]
    entry = {'expected_fault': [hex(x) for x in want], 'vm': {k: out[k] for k in ('stop', 'reason', 'rip', 'fault', 'native', 'stats', 'frame_intact')}}
    if case[6] in (ATOMIC, REFUSED):
        # Data and registers are those of the QEMU prefix. The leaf A/D bits are NOT checked here: the swap's write-intent
        # walk may already have set A (and D) before the alignment fault stopped it.
        # A refused form: since the no-stop change #UD at the instruction (a REFUSED decode), not a stop.
        if case[6] == REFUSED:
            ok = out['stop'] == 'guest_fault' and ref.num(out['fault'][0]) == 6 and out['stats']['decodes'].get(f'{0x7b:#x}')
            diffs = [] if ok else [f"stopped {out['stop']} {out['reason']} {out['fault']} at {out['rip']}, not the REFUSED #UD"]
        else:
            diffs = [] if (out['stop'], out['reason'].split(' ')[0]) == ('resident', case[6]) else [f"stopped {out['stop']} {out['reason']} at {out['rip']}, not {case[6]}"]
        diffs += ref.compare(prefix, [ref.num(v) for v in out['gpr']], ref.num(out['rflags']), ref.num(out['rip']), out['memory'])
        if not out['frame_intact']: diffs.append('FEX frame changed')
        return {**entry, 'outcome': 'fail' if diffs else 'match' if case[6] == ATOMIC else 'unsupported', 'diffs': diffs}
    limit_hit = program_judge.declared_limit(out)
    if limit_hit and ref.num(out['rip']) < rip:
        # No case here expects a refusal: one that stopped before its instruction has not been checked.
        return {**entry, 'outcome': 'fail', 'diffs': [f"stopped at {out['rip']} before the instruction under test: {limit_hit}"]}
    stop = 'guest_fault' if f else 'reached'
    diffs = [] if out['stop'] == stop else [f"stopped {out['stop']} {out['reason']} at {out['rip']}"]
    got = [ref.num(x) for x in out['fault']]
    if got != want: diffs.append(f'fault {[hex(x) for x in got]} != expected {[hex(x) for x in want]}')
    # X1a: the fault is delivered through the driver's logging IDT; its frame, handler RSP and CPL are delivery_model's.
    if f and out['stop'] == 'guest_fault':
        diffs += delivery_check.problems(out, f[0], f[2], f[1], int(case[2].get('cpl', p.get('cpl', 3))))
    diffs += ref.compare(prefix, [ref.num(v) for v in out['gpr']], ref.num(out['rflags']), ref.num(out['rip']), out['memory'])
    for x in out['pages']:
        a, d = (ad or {}).get(ref.num(x['va']), (None, None))
        if (a is not None and x['accessed'] != a) or (d is not None and x['dirty'] != d):
            diffs.append(f"{x['va']}: A/D {int(x['accessed'])}{int(x['dirty'])}, expected {'?' if a is None else int(a)}{int(d)}")
    if not out['frame_intact']: diffs.append('FEX frame changed')
    if f and off == 0 and case[6].split()[1:2] == ['fetch'] and out['stats']['compiles']:     # fetch checked before compiling
        diffs.append(f"{out['stats']['compiles']} compiles before the first instruction's fetch fault")
    return {**entry, 'outcome': 'fail' if diffs else 'match', 'diffs': diffs}
