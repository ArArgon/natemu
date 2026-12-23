#!/usr/bin/env python3
"""Page faults inside loops in the VM against a signal-based QEMU reference (slice 2, S2d).

Cases are program x mutation, never written per program. Programs: the control-flow corpus (tools/reference/gen_slice2.py)
and its stride programs, whose memory access crosses a page boundary at iteration k (also past the end of the stack
region, a fault without any mutation). Mutations: for each data page the program's regions cover, `unmap` (clear P) and
`readonly` (clear R/W), and none. The reference is a pinned-QEMU run of the same bytes with the same page made absent
(`munmap`) or read-only (`mprotect`) under a SIGSEGV handler (tools/reference/ref.py "fault mode"): QEMU raises its
precise fault inside the iteration, and the handler stores the context it delivers (GPRs, RIP, EFLAGS, error code, fault
address) and the memory, so the expected precise state comes from QEMU, not from prefix runs. Where the mutated page is
not touched (or not written) QEMU runs to the end, and so must the VM.

The VM must stop with a guest fault at QEMU's RIP, with GPRs, masked RFLAGS and memory equal to QEMU's (the state the
signal delivers) and the FEX frame intact, and the exception record natemu's policy gives (tests/faults/run_slice1_faults.py: the
instruction QEMU faulted on, its registers and memory, the mutated page layout): vector 14, CR2 = the first byte of the
faulting access in the faulting page (one byte for a bt-family memory form; a split access reports the next page's start), error
code U | W (write intent, also the load of a read-modify-write) | P (page present). QEMU's report is cross-checked against
the policy: its fault address is in the same page, its error code claims a write only for a write intent. (QEMU reports a
read-modify-write's load as a read and a never-mapped page as a protection fault, so its error code is not the reference.)"""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import pathlib, shutil, sys
from raw_root import RAW_ROOT

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / 'tools')); sys.path.insert(0, str(ROOT / 'tools' / 'reference'))
import ref, answers, gen_slice2 as gen, delivery_check, memory_faults  # noqa: E402

PAGE = 4096
PAGES = [gen.DATA, gen.DATA + PAGE, gen.STACK, gen.STACK + PAGE]


def qemu_path():
    raw = RAW_ROOT
    return raw / 'reference-slice1-20261026-01' / 'pin' / 'qemu-x86_64-static'


def cases(programs):
    """(name, program with `faults`, [(mode, page)]) for every program and mutation."""
    out = []
    for p in programs:
        pages = [pg for pg in PAGES if any(ref.num(m['addr']) <= pg < ref.num(m['addr']) + len(m['data']) // 2 for m in p['memory'])]
        out.append((p['name'] + '/none', p, []))
        out += [(f"{p['name']}/{mode}-{pg:#x}", p, [(mode, pg)]) for pg in pages for mode in ('unmap', 'readonly')]
    return out


def accesses(text, regs, next_rip):
    """The data accesses of one instruction (tests/faults/run_slice1_faults.py `events`) plus the control transfers it does not model:
    a direct `call` pushes; other direct branches access nothing."""
    if (one := memory_faults.string_events(text, regs)) is not None: return one     # I2: the element `regs` point at
    m, ops = text.split()[0], memory_faults.split_operands(text)
    direct = bool(ops) and not (memory_faults.MEM.fullmatch(ops[0]) or ops[0] in ref.R64)
    if m == 'call' and direct: return [('access', (regs['rsp'] - 8) & memory_faults.M64, 8, True, True)]
    if direct and (m == 'jmp' or m.startswith('j') or m.startswith('loop')): return []
    return memory_faults.events(text, regs, next_rip)


def expected_fault(p, muts, want):
    """(vector, CR2, error code) natemu's policy gives for the instruction QEMU faulted on (its RIP, registers and memory at the
    fault), in the mutated page layout; consistency with what QEMU reported is returned as `problems`."""
    q = want['fault']
    rip = ref.num(want['qemu']['rip'])
    insns = [l for l in p['asm'] if not l.endswith(':')]
    i = p['offsets'].index(rip - ref.num(p['rip']))
    ends = p['offsets'][1:] + [len(p['code']) // 2]
    evs = accesses(insns[i], memory_faults.state(want) | memory_faults.bases(p), rip + ends[i] - p['offsets'][i])
    layout = memory_faults.layout(p, {mode: [pg] for mode, pg in muts})
    got = memory_faults.first_fault(evs, layout, memory_faults.reader(want))
    problems = []
    if not got: return None, [f'QEMU faulted at "{insns[i]}" but the policy sees no fault']
    vector, cr2, error = got
    # QEMU's fault address lies in the faulting page; its error code agrees where it is exact: a write only for a write
    # intent (QEMU's read-modify-write loads report a read), not present when the page is unmapped
    if ref.num(q['si_addr']) >> 12 != cr2 >> 12: problems.append(f"QEMU fault address {q['si_addr']} is not in the policy's page of {cr2:#x}")
    if q['err'] & 2 and not error & 2: problems.append(f"QEMU reports a write, policy {error:#x}")
    if not q['err'] & 4: problems.append('QEMU reports a supervisor access')
    return got, problems


def compare_fault(expected, out, cpl=3):
    """Differences between the policy's (vector, CR2, error) and the VM's stop `out`: since X1a a delivery through the
    driver's logging IDT, whose frame, handler RSP and CPL delivery_model judges (`delivery_check`)."""
    diffs = [] if out['stop'] == 'guest_fault' else [f"stopped {out['stop']} {out['reason']} at {out['rip']}"]
    vector, cr2, error, rip = (ref.num(x) for x in out['fault'])
    if (vector, cr2, error) != tuple(expected): diffs.append(f'fault {(vector, hex(cr2), hex(error))} vs expected {(expected[0], hex(expected[1]), hex(expected[2]))}')
    if out['stop'] == 'guest_fault':
        diffs += delivery_check.problems(out, expected[0], expected[2], expected[1], cpl)
    return diffs


def strings(job):
    """Indices of the job's string instructions (I2)."""
    return {i for i, l in enumerate(l for l in job['asm'] if not l.endswith(':')) if memory_faults.STRING.fullmatch(l.strip())}


def unroll(job, result):
    """Whether a faulting job's exact state comes from its unrolled path: every fault but one inside a string instruction
    (I2). QEMU translates each REP pass as its own block, so a fault at an element sees the flags the previous pass left
    in its state: the signal context (RCX/RSI/RDI and memory at the faulting element) is exact there; no straight-line
    program reproduces a REP stopped mid-way. A fault after a string instruction is unrolled with the REP once (`path`)."""
    if not result.get('fault'): return False
    return job['offsets'].index(ref.num(result['qemu']['rip']) - ref.num(job['rip'])) not in strings(job)


def path(job, ix):
    """The executed path with each run of one REP string instruction's passes as that instruction once (it runs to its end
    in the straight-line program as it did on the path)."""
    s = strings(job)
    return [i for k, i in enumerate(ix) if not (k and i == ix[k - 1] and i in s)]


def reference(jobs, work):
    """QEMU's result for each job: the fault context its SIGSEGV delivers (`fault`: CR2, error code) and the precise state at
    the fault. Phase 1 runs the job in fault mode (single-stepped, the page made absent or read-only): the faulting RIP, the
    executed path and the context. QEMU's signal context is exact for registers and memory but not always for flags a `cmp`
    left lazily computed (a faulting `setcc` store after a `cmp` reports stale AF or CF, even single-stepped), so phase 2 runs
    the straight-line program with the effects of the executed path up to the fault (gen_slice2.unrolled) to its end, where the
    capture is exact; its state is the expected one. Returns [(result, summary)]: `summary` {unroll, path_ix, fault,
    executed_insns} is derived from phase 1's answer (tools/reference/answers.py: kept in the lock's aux), the result is
    a view of the answers (phase 2's state at phase 1's RIP). (Phase 1's context against phase 2's state, QEMU against
    QEMU, was a check of QEMU and is gone: it judged nothing of natemu's.)"""
    first, second = [], []
    for i in range(0, len(jobs), 200):      # batches bound the disk the QEMU logs take
        first += ref.run_programs(jobs[i:i + 200], work, qemu_path())[0]
        shutil.rmtree(work / 'jobs', ignore_errors=True)     # (none when NATEMU_ANSWERS=locked: QEMU did not run)
    info = [answers.derive(r, 'phase1', lambda r, j=j: {'unroll': unroll(j, r), 'path_ix': r.get('path_ix'), 'fault': r.get('fault'),
                                                         'executed_insns': r.get('executed_insns')}) for j, r in zip(jobs, first)]
    exact = [dict(gen.unrolled(j, path(j, f['path_ix'])), name=j['name'] + '/path', faults={'protect': []}) for j, f in zip(jobs, info) if f['unroll']]
    for i in range(0, len(exact), 200):
        second += ref.run_programs(exact[i:i + 200], work, qemu_path())[0]
        shutil.rmtree(work / 'jobs', ignore_errors=True)
    second, results = iter(second), []
    for j, r, f in zip(jobs, first, info):
        if f['unroll']:
            t = next(second)
            r = answers.view(r, f'exact-path/{answers.key_of(t)}', lambda r, t=t: dict(
                r, qemu=dict(t['qemu'], rip=r['qemu']['rip']), rflags_compare_mask=t['rflags_compare_mask'], undefined_flags=t['undefined_flags']))
        results.append((r, f))
    return results
