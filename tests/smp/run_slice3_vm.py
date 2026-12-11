#!/usr/bin/env python3
"""N vCPUs on the general execution path (slice 3, S3a): several programs at once in one VM, one per vCPU.

    tests/smp/run_slice3_vm.py --fexc FEXC --out DIR corpora [--cpus 2 3 4] [--max-block N]
        [--parallel P] [--seed S] [--flow PROGRAMS.json EXPECTED.json] [--no-faults]
    tests/smp/run_slice3_vm.py --fexc FEXC --out DIR smp [--cpus 2 3 4] [--programs a,b] [--reps R]
        [--parallel P] [--max-block N] [--qemu]
    tests/smp/run_slice3_vm.py --fexc FEXC --out DIR litmus [--cpus 2 3 4] [--families sb,mp]
        [--variants aligned,unaligned,split] [--k K] [--runs R] [--parallel P] [--control drop-fence]
    tests/smp/run_slice3_vm.py --fexc FEXC --out DIR limits
    tests/smp/run_slice3_vm.py --fexc FEXC --out DIR kicks [--cpus 1 2 4] [--kicks M] [--iterations I]
        [--parallel P] [--reps R]
    tests/smp/run_slice3_vm.py --fexc FEXC --out DIR system [--programs SUBSTR,...]
    tests/smp/run_slice3_vm.py --fexc FEXC --out DIR compat [--programs SUBSTR,...]
    tests/smp/run_slice3_vm.py --fexc FEXC --out DIR coherence [--programs SUBSTR,...] [--reps R]
        [--parallel P]
    tests/smp/run_slice3_vm.py --fexc FEXC --out DIR sharedpt [--programs SUBSTR,...] [--reps R]
        [--cpus 2 4] [--parallel P]
    tests/smp/run_slice3_vm.py --fexc FEXC --out DIR privilege
    tests/smp/run_slice3_vm.py --fexc FEXC --out DIR contain [--cpus-contain 1 2 3 4] [--watchdog-ms MS] [--compile-deadline-ms MS]
        [--spin-iterations I] [--no-progress] [--reps R] [--kill-reps R]

`corpora`: the single-vCPU corpora — the slice-1 fixtures, the control-flow corpus (default: the S2d run's
programs and QEMU results under NATEMU_RAW_ROOT/s2d/corpus) and the slice-1 fault cases (QEMU prefix references, as
tests/faults/run_slice1_faults.py, its paging cells included except those with a 2 MiB page: guest RAM holds one 2 MiB
frame per run) — are shuffled (seed) and grouped N at a time; each group runs as one multi-vCPU
description (driver `cpu` sections), every program in its own address space (own tables, disjoint guest-physical
pages) and the same linear addresses, all vCPUs concurrently. Each vCPU's final state is judged by its corpus's own
evaluator against its own single-program reference. Also per vCPU: EnTSO read back, the FEX frame intact, and, when
the cache neither flushed (beyond the driver's initial one) nor invalidated, host requests = distinct block RIPs.
`--parallel P` runs P groups (processes, each a VM) at once: with P * N above the core count the vCPU threads are
oversubscribed and migrate between cores.

`smp`: the deterministic programs of tools/bench/smp (natemu-smp-v1: the bytes QEMU system mode ran) at N vCPUs over one
shared address space, judged against tools/bench/smp/model_smp.py with smp.compare, and with `--qemu` also against a
pinned QEMU system-mode run of the same program (`-accel tcg,thread=multi`). Every vCPU must reach its end.

`litmus` (S3e, ordering on the general path): generated litmus programs (tools/bench/smp/programs.py `litmus_family`:
sb, sb-mfence, sb-xchg, mp, lb, wrc, iriw, 2+2W and XCHG chains, each generalised to N participants) at N vCPUs with
their locations aligned, unaligned inside a 16-byte block, or (`split`, `split-hi`) each crossing a page (every store to it
takes the split-store service; exchanged locations stay aligned; the changing byte is on the first page for `split`, on the
second for `split-hi`, so both halves of a split store are observed), R runs of K iterations per cell. Every iteration's outcome
must be in tools/models/ordering_model.py's allowed set for that program (the model enumerates it; nothing is written per
test), and an XCHG chain's outcome must also be one linear order of the exchanges (`check_xchg_chain`). I3 adds the
LOCKed read-modify-write families (`RMW_FAMILIES`): sb with one LOCKed RMW of each Arm atomic word FEX emits between the
store and the load (xadd, and, xor, or, cmpxchg, cmpxchg8b, cmpxchg16b, neg, and failing cmpxchg/cmpxchg8b), the RMW chains
`xadd` (a counter) and `cas` (one winner), and `cas-read`/`cas8b-read` (a failing LOCK CMPXCHG as SB's observing read),
judged by the model's `rmw` operation; RMW locations never split (a LOCKed access crossing 16 bytes stops). Every vCPU
reaches its end having done all K iterations. `--control drop-fence` runs sb-mfence without its MFENCEs, judged
against sb-mfence's allowed set: it must show the forbidden SB outcome (the harness can see a violation); `--control
drop-lock` (I3) likewise runs sb-xadd and the xadd counter chain (or `--families`) with their LOCK prefixes removed (plain
read-modify-writes); its run diffs and
trial counts are judged as in a normal run; aligned and unaligned only (`--variants` with a split variant is refused: a split
store completes in the resident with `dsb ish`, so SB cannot relax there).

`kicks` (S3b, E1b, precise stop): (1) a hot linked loop (no exit once linked) on each of N vCPUs (own registers, shared
code page), every vCPU kicked M times (default 10,000) by its own host kicker thread (its GIC SPI doorbell), R runs of
it, P at once (P * N above the core count: oversubscribed); (1b) adversarial: the same at N vCPUs with kicks at random
times (0..`--jitter-us` after each stop) into `adversarial_program` (computed jumps through the dispatcher and L1 every
round, a division `svc` resumed mid-block, self-modifying stores single-stepped, peers rung by SGI), (1c, I2) the same
kicks into `rep_program` (long REP STOSQ/MOVSQ both directions, REPE CMPSB, REPNE SCASB: stops between elements at the
REP's own exit, resumed there), and over all its
runs stops must have been taken at every place (block entry, dispatcher, L1, an exit, resident entry, in the step
block, kept across a mid-block resume; at a resident entry only with N > 1: peers' SGIs); (2) a peer's resident kick: vCPU 1 writes data on vCPU 0's
code page while vCPU 0 spins in its hot loop, so vCPU 1's resident posts the page to vCPU 0 and rings its SGI; (3)
forged stops: the stop word over vCPU V's first block entry (outside the tail: a stop nobody asked for) must halt V
(bad_stop) and cancel the others, each vCPU's loop on its own code page; on one shared page, where the first copy placed
of the loop is the one every vCPU runs, V's forged copy, if it won, halts with bad_stop every vCPU that enters it. Programs are natemu-smp-v1; the reference
is the final state written from the program (tests/lib/slice3_expected.py, equal to the pinned QEMU system mode's answers),
compared with smp.compare. Per vCPU: reached its end, the per-vCPU checks and the doorbell accounting (`kick_checks`: host kicks
acknowledged + still pending = issued, none lost or doubled, kicks finding it in the host included; stops + doorbells
merged into a stop already wanted = doorbells; stops = the sum by place; (hot loop) all M kicks issued
while it ran, none merged). The resident validates every stop's place (a block's first word, the dispatcher or L1, an
exit word of its tail, or a resident entry at a block boundary; anything else halts bad_stop); the final state is compared with
that reference. Latency (ring -> the resident's stop, per vCPU, one clock) and the mean acknowledge cost are reported. `corpora
--kicks M` also kicks every vCPU M times (mostly while it is in the host or the resident) and adds the same checks.

`system` (S3c1, long-mode system instructions as resident transactions): see cmd_system. Each system program of
tools/bench/smp/system.json runs at block sizes default and 1 against QEMU system mode (smp.SYSTEM_CPU), except the PTE
change without INVLPG (coherence_model) and the fault cases (tests/lib/system_fault_model.py at QEMU's state just before
the instruction and the controls the case declares; modes_model where it covers them; QEMU's own outcome is reported
and must agree where it raises an exception, but for QEMU_DIFFERS); refused forms stop `unsupported_system`; a tampered system reply stops `bad_reply`. The presented CPU (S1,
tools/models/cpu_profile.py as the judge, QEMU's CPU being another): CPUID leaf by leaf, MSR reset values, MISC_ENABLE,
the UCODE_REV latch, TSC/RDTSC/RDTSCP and CR4.PSE/TSD at 1, 2 and 4 vCPUs (`profile_program`), and CPUID/RDTSC at CPL3,
RDTSC/RDTSCP #GP at CPL3 with CR4.TSD (SDM Vol.2 RDTSC). S2a: CR0/CR4 bits, CR2, CR8, DR0..DR7 read-backs and the
kernel head's EFER/CR0 sequence against QEMU; CR8/DR/RDPMC fault cases; a breakpoint-enabling DR7 refused; CR0.AM with
RFLAGS.AC at CPL3 refused (`unsupported_mode`, no #AC).

`coherence` (S3d, cross-vCPU code coherence): the programs of tools/bench/smp/coherence.json (`programs.coherence_all`:
code written at run time by one CPU and run by others — fresh code on a new page and on a page used for data before, a
function patched in rounds and run after a CR3 load, every CPU patching in turn, data stored on a peer's running code
page, a page rewritten (with its own bytes) on every fetch, CPUs translating pages the others write, CPUs ending while a
peer translates a page they held writable; at 3 and 4 vCPUs a function called in a loop until a patch shows while peers
store data on its page) at 2 and 4 vCPUs, each run R times at block sizes default and 1 and compared
with the final state written from the program (tests/lib/slice3_expected.py: code kept coherent with stores; equal to pinned
QEMU system mode's answers), plus the
per-vCPU and kick accounting checks. Every vCPU must reach its end (a `bad_link` or any other halt fails). The runs'
steps, stale links, invalidations, stops and shootdowns are reported.

`sharedpt` (S3f, shared guest page-table coherence): see cmd_sharedpt and tools/bench/smp/sharedpt.py: A/D races on one PTE
from N vCPUs while one clears A/D and INVLPGs, remap with per-vCPU INVLPG, 2 MiB <-> 4 KiB changes, aliases across vCPUs,
contended A/D walks (data, fetch, both) that must never halt; at 2 and 4 vCPUs (default), block sizes default and 1.

`limits`: 65 vCPUs are refused (above the 64-bit peer-mask limit) (0 cannot be written: a description without `cpu` lines is one vCPU; the host's
`prepare` refuses 0 in its unit test); a forged literal exit (its RIP move altered after admission) on vCPU V of 4 (V = 0..3; the others spin in a linked
loop) halts V with bad_reply (the resident decodes each link point's move at the reply), cancels and joins the others, and the VM is destroyed (the driver reports only then).

`contain` (S3h, containment and progress; runs one at a time, each a fresh process; admission's code-shape debug check
off, as by default: containment must hold with object validation alone, E3). Every failing run must exit as stated,
end within its bound (10 s; watchdog runs: the watchdog + 5 s) and print the driver's teardown line with every vCPU joined
and destroyed, the VM destroyed (status 0) and no child process left (no compile server alive or unreaped); each is
followed at once by a fresh process running fixture programs on as many vCPUs, which must match QEMU. (1, 4) Every
run-time tamper of the driver (forged literal exit, link-point offset, next-page reply given twice, system decode, a
computed exit naming the block entry, a link point's target changed alone, the
stop word at a block entry, access sites off the instruction grid or of
the wrong kind; and, generated code running at EL0, system instructions and accesses to the private window forged over a
block's entry: EL0_FORGED) on each vCPU v at N = 1..4, the others in linked loops: v halts with
its defence's stop (bad_link, bad_reply, bad_stop, unknown_abort, site_mismatch, trapped, private_access) with its FEX frame intact and its banked
state at a block boundary the run reached (the system, site and site-kind tampers: the unchanged start state, rip
0x100000 and every GPR 0), the others are cancelled, exit 0. A run that outlives its bound by 5 s is killed and fails.
(2) A peer that never answers a
shootdown (`--ignore-kicks` on vCPU k = 1..3 of 4: its doorbells are disabled and its own watchdog is off, so it never
stops or drains, while a host kicker rings it every millisecond, unheard: its kicks issued, its doorbell pending, no IRQ
taken): vCPU 0, waiting in the resident for k's shadow reset, is stopped by its
watchdog, reported `resident` with k's `SHADOWS` request still pending; k is cancelled; an untampered control matches its
expected state (tests/lib/slice3_expected.py)
with a shootdown. (3) vCPU k's compile server (k = 1..3 of 4) killed before its 51st request: exit 1 within 2 s, stderr
names the vCPU, the server and its signal (`--kill-reps R`: each case R times, a stress check); the same server stopped
instead (SIGSTOP: alive, never answering): the request deadline
(`--compile-deadline-ms`, 2 s here, driver default 30 s) kills it, exit 1, stderr names the vCPU, the server and
"no reply within". (5) A guest loop that never ends on vCPU v of 4 is stopped by the watchdog (`guest`)
while the others reach their ends and match; a guest that legitimately spins past a tight budget is a `guest` watchdog
stop, and reaches its end under the default budget: the watchdog bounds every span inside the VM without a host exit, so
budget and location (guest code or resident) are what separate the two, not the stop kind. Progress: the coherence
programs with sustained cross-vCPU code writes (`mutual`, `data`, `rewrite`, `stale`) and CPUs ending while a peer
translates their page (`finish`, `finish-late`), as `coherence` (expected states, block sizes default and 1).

`privilege` (U1, x86 privilege in shadows: one shadow space per CPL class): see cmd_privilege.

`--launch FILE` is the case's launch (tests/smp/family.toml `{launch}`): natemu-host reads its settings from it, and a
mode's run-time settings go on top as `--set`. Writes DIR/<mode>.json; exit status 1 on any failure."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import testkit.results as tkr  # noqa: E402
import argparse, collections, concurrent.futures as cf, json, os, pathlib, random, re, subprocess, sys
from raw_root import RAW_ROOT

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / 'tools')); sys.path.insert(0, str(ROOT / 'tools' / 'reference'))
sys.path.insert(0, str(ROOT / 'tools' / 'bench' / 'smp'))
import ref, run_slice1_vm as vm, run_slice1_faults as faults, smp, model_smp, programs  # noqa: E402
import qemucache, answers  # noqa: E402
from testkit import launch as tklaunch, program_harness  # noqa: E402
qemucache.install(smp)      # reference runs of an unchanged image are served from disk (tests/lib/qemucache.py); k1 and pic import this too


def driver(host, runtime, fexc, text, work, extra=(), timeout=None, shape=True, launch=None, sets=()):
    """Runs one description; (returncode, stdout JSON or None, stderr). A run still going after `timeout` seconds is
    killed: returncode 'timeout'. `launch`: the case's launch file (`--launch {launch}`), `sets` (`testkit.launch.sets`)
    over it. `shape` False: without `--code-shape` (admission's code-shape check), as production runs."""
    work.mkdir(parents=True, exist_ok=True)
    (work / 'program.txt').write_text(text)
    run = program_harness.execute(program_harness.command(host, runtime, fexc, work / 'program.txt', work, launch, sets,
                                                          [*vm.frame_alias_args(), *(CODE_SHAPE if shape else []), *extra]), timeout)
    return run.returncode, run.report, run.stderr[-1800:] if run.returncode == 'timeout' else run.stderr[-2000:]


def write_results(out, entries):
    """The per-case report the test framework reads (`results.json` in the output folder): entries (name, diffs) in order;
    an empty diffs list is a match. Written beside the mode's own file; the mode's checks and exit status are unchanged."""
    cases = {}
    for name, diffs in entries: cases.setdefault(name, []).extend(diffs)
    tkr.from_entries([{'name': n, 'outcome': 'fail' if d else 'match', 'diffs': [str(x) for x in d]}
                                                              for n, d in cases.items()]).write(out / 'results.json')


def write_failure_results(out, names, failures):
    """write_results for a mode that reports a flat failure list: every failure reads "CASE: difference" (CASE may end in
    " (max-block 1)", folded into the case); `names`, the cases that ran in order, are a match unless they have failures.
    A failure whose case is not in `names` makes its own case (the mode's checks and exit status are unchanged)."""
    entries = [(n, []) for n in names]
    for f in failures:
        key = re.sub(r' \(max-block 1\)$', '', f.split(': ', 1)[0]) if ': ' in f else 'run'
        entries.append((key, [f.split(': ', 1)[-1]]))
    write_results(out, entries)


def report_names(report):
    """The case names of a mode's report (a list of entries, or lists of entries by group): their `name` or `label`, with
    `rep` and `max_block` where they tell runs of one program apart."""
    names = []
    for e in (x for v in (report.values() if isinstance(report, dict) else [report]) for x in v):
        n = e.get('label') or e.get('name')
        if n: names.append(n + (f" rep{e['rep']}" if 'rep' in e else ''))
    return names


def kick_checks(out, kicks=None):
    """Doorbell accounting of one vCPU's output (`kicks`: every kick must have been issued)."""
    k, problems = out.get('kicks'), []
    if k is None: return ['no kick report']
    spi = k['irqs'] - k['irq_sgis']
    # Every host kick is acknowledged once or still pending at the end (none lost or doubled).
    if spi + k['pending'] != k['issued']: problems.append(f"host doorbells {spi} + pending {k['pending']} != issued {k['issued']}")
    # Every doorbell stopped the vCPU once, or merged into the stop it wanted already.
    if k['stops'] + k['merged'] != k['irqs']: problems.append(f"stops {k['stops']} + merged {k['merged']} != doorbells {k['irqs']}")
    places = k['stops_entry'] + k['stops_dispatch'] + k['stops_l1'] + k['stops_exit'] + k['stops_resident']
    if places != k['stops']: problems.append(f"stops by place {places} != stops {k['stops']}")
    if out['stats']['stops'] != k['stops']: problems.append(f"resident stops {out['stats']['stops']} != {k['stops']}")
    # A merge is a failure only when the host kicker is the vCPU's only kick source (`kicks` given): it waits for each
    # stop before the next kick, while a peer's resident kick may legitimately land on a stop already wanted.
    if kicks is not None and k['merged']: problems.append(f"{k['merged']} doorbells merged")
    if kicks is not None and k['issued'] != kicks: problems.append(f"{k['issued']} of {kicks} kicks issued before the end")
    return problems


def places(ks):
    """Stops by place, summed over kick reports."""
    return {p: sum(k[f'stops_{p}'] for k in ks) for p in ('entry', 'dispatch', 'l1', 'exit', 'resident')}


def per_vcpu_checks(out, extra_contexts=0):
    """Checks every vCPU's output must pass whatever it ran."""
    problems = []
    if not out.get('tso'): problems.append('EnTSO not read back')
    if not out.get('frame_intact'): problems.append('FEX frame changed')
    st = out['stats']
    # (K1: a RIP whose linear page maps other bytes now, `remapped`, is translated again from those.)
    if st['flushes'] == 1 and st['invalidations'] == 0 and st['steps'] == 0:
        if st.get('distinct_mappings') is not None:
            k1 = st.get('k1', {})
            ordinary = st.get('ordinary_requests')
            if ordinary is not None:
                checks = k1.get('reuse', {}).get('checks', 0)
                if ordinary != st['distinct_mappings'] or st['requests'] > st['distinct_mappings']:
                    problems.append(f"ordinary host requests {ordinary} != {st['distinct_mappings']} distinct (rip, context, frames) mappings")
                if st['host_requests'] < ordinary or st['host_requests'] > ordinary + checks:
                    problems.append(f"total host requests {st['host_requests']} outside [{ordinary}, {ordinary + checks}]")
            else:
                checks = k1.get('reuse', {}).get('checks', 0) if k1.get('global_flushes', 0) else 0
                if not (st['distinct_mappings'] <= st['host_requests'] <= st['distinct_mappings'] + checks) or st['requests'] > st['distinct_mappings']:
                    problems.append(f"host requests {st['host_requests']} != {st['distinct_mappings']} distinct (rip, context, frames) mappings")
        elif not st.get('k1', {}).get('remapped') and st['host_requests'] != st['distinct'] + extra_contexts:
            problems.append(f"host requests {st['host_requests']} != {st['distinct']} distinct RIPs + {extra_contexts} additional code contexts")
    return problems


def slice1_corpus(out):
    """The first-slice programs and QEMU's results by name. The corpus is generated, not committed (fixtures/slice1/.gitignore;
    the seeded generator makes the same bytes as the committed seed's output; inputs only), and QEMU's results come from
    ref.run_programs (NATEMU_ANSWERS seed records them, locked returns them from the lock without starting QEMU)."""
    corpus = out / 'slice1-programs.json'
    if not corpus.exists():
        out.mkdir(parents=True, exist_ok=True)
        subprocess.run([sys.executable, str(ROOT / 'tools/reference/gen_slice1.py'), '-o', str(corpus)], check=True, capture_output=True)
    programs = json.loads(corpus.read_text())['programs']
    results, _ = ref.run_programs(programs, out / 'ref-slice1', faults.ref_qemu())
    return programs, {p['name']: r for p, r in zip(programs, results)}


def corpus_items(a):
    """[(name, single description, evaluate(out) -> (outcome, diffs))]."""
    items = []
    fixtures, expected = slice1_corpus(a.out)
    for p in fixtures:
        items.append(('fixture/' + p['name'], vm.description(p), lambda out, p=p: vm.evaluate(p, expected[p['name']], out)))
    if a.flow:
        programs = json.loads(a.flow[0].read_text())['programs']
        results = {r['name']: r for r in json.loads(a.flow[1].read_text())['results']}
        for p in programs:
            items.append(('flow/' + p['name'], vm.description(p), lambda out, p=p: vm.evaluate(p, results[p['name']], out)))
    if not a.no_faults:
        for case in faults.expectations(fixtures, faults.probes(), a.out / 'ref'):
            if case[2].get('large'): continue       # guest RAM holds one 2 MiB frame per run, not one per vCPU
            def judge(out, case=case):
                e = faults.evaluate(case, out)
                return e['outcome'], e['diffs']
            items.append((f'fault/{case[0]}', faults.case_description(case), judge))
    return items


def run_groups(a, host, runtime, groups, judge_group, sets=()):
    """Runs every (label, text, extra) group (work directory: label), `a.parallel` at a time; judge_group(index, rc,
    out, err) -> entries."""
    entries = []
    with cf.ThreadPoolExecutor(a.parallel) as pool:
        futures = [
            pool.submit(
                driver, host, runtime, a.fexc, text, a.out / 'work' / label, extra,
                launch=a.launch, sets=sets(label) if callable(sets) else sets,
            )
            for i, (label, text, extra) in enumerate(groups)
        ]
        for i, f in enumerate(futures):
            rc, out, err = f.result()
            entries += judge_group(i, rc, out, err)
    return entries


def cmd_corpora(a, host, runtime):
    items = corpus_items(a)
    print(f'{len(items)} programs', flush=True)
    results, failed = [], 0
    for n in a.cpus:
        order = items[:]
        random.Random(a.seed + n).shuffle(order)
        order += order[:(-len(order)) % n]          # the last group is filled from the start
        groups = [order[i:i + n] for i in range(0, len(order), n)]
        limit = [a.max_block] if a.max_block else []
        if a.kicks: limit += [x for v in range(n) for x in ('--kick-vcpu', v)] + ['--kicks', a.kicks]
        texts = [(f'n{n}g{i}', ''.join('cpu\n' + text for _, text, _ in g), limit) for i, g in enumerate(groups)]

        def judge(i, rc, out, err, groups=groups, n=n):
            entries = []
            for v, (name, _, evaluate) in enumerate(groups[i]):
                e = {'n': n, 'group': i, 'vcpu': v, 'name': name}
                if rc or len(out['cpus']) != n:
                    e.update(outcome='fail', diffs=[f'driver exit {rc}: {err.strip()[-300:]}'])
                else:
                    cpu = out['cpus'][v]
                    outcome, diffs = evaluate(cpu)
                    diffs = list(diffs) + per_vcpu_checks(cpu) + (kick_checks(cpu) if a.kicks else [])
                    if outcome == 'match' and diffs: outcome = 'fail'
                    e.update(outcome=outcome, diffs=diffs, stop=cpu['stop'], stats=cpu['stats'], kicks=cpu.get('kicks'))
                entries.append(e)
            return entries
        entries = run_groups(a, host, runtime, texts, judge)
        counts = collections.Counter(e['outcome'] for e in entries)
        for e in entries:
            if e['outcome'] == 'fail': print(f"N={n} g{e['group']} vcpu{e['vcpu']} {e['name']}: {'; '.join(e['diffs'])[:300]}", flush=True)
        print(f'N={n}: {len(groups)} runs, {dict(counts)}', flush=True)
        if a.kicks:
            ks = [e['kicks'] for e in entries if e.get('kicks')]
            print(f"N={n} kicks: issued {sum(k['issued'] for k in ks)}, in host {sum(k['in_host'] for k in ks)}, "
                  f"stops {sum(k['stops'] for k in ks)} {places(ks)}, pending at end {sum(k['pending'] for k in ks)}", flush=True)
        failed += counts['fail']
        results += entries
    (a.out / 'corpora.json').write_text(json.dumps({'results': results}, indent=1, default=str) + '\n')
    # per-case report: one case per program and vCPU count (an unsupported program, a declared limit, is not a failure)
    tkr.from_entries([
        {'name': f"N={e['n']} {e['name']}", 'outcome': e['outcome'], 'diffs': [str(x) for x in e['diffs']]} for e in results]).write(a.out / 'results.json')
    return failed


def smp_description(prog):
    """natemu-smp-v1 -> driver description: the bodies and memory form the shared space, one `cpu` section per CPU. A
    `system` program's space is identity-mapped (its bodies build page tables from physical addresses)."""
    lines = ['identity'] if prog.get('system') else []
    if prog.get('firmware'):
        lines.append('firmware ' + prog['firmware'])
    lines += [f"body {smp.num(b['addr']):#x} {b['code']}" for b in prog['bodies']]
    lines += [f"memory {smp.num(r['addr']):#x} {smp.region_bytes(r).hex()}" for r in prog['memory']]
    for c in prog['cpus']:
        lines += ['cpu', f"rip {smp.num(c['rip']):#x}", f"rflags {smp.num(c['rflags']):#x}", f"cpl {c.get('cpl', 3)}",
                  'gpr ' + ' '.join(f'{smp.num(v):#x}' for v in c['gpr'])] + (['sse 1'] if prog.get('sse') else [])
        # (natemu only: the one-byte `nop` at ADDR runs as a CPL change to CPL, `ProgramHook`'s `switches`)
        lines += [f'switch {smp.num(at):#x} {cpl}' for at, cpl in c.get('switches', [])]
        lines += [f"{'qpost' if c.get('quiet') else 'post'} {smp.num(at):#x} {vec}" for at, vec in c.get('posts', [])]
    return '\n'.join(lines) + '\n'


def body_end(prog, rip):
    return next(smp.num(b['addr']) + len(b['code']) // 2 for b in prog['bodies']
                if smp.num(b['addr']) <= rip < smp.num(b['addr']) + len(b['code']) // 2)


def cmd_smp(a, host, runtime):
    programs = [p for p in json.loads((ROOT / 'tools/bench/smp/programs.json').read_text())
                if p['ncpu'] in a.cpus and (not a.programs or p['name'].split('@')[0] in a.programs)]
    groups = [(f"{p['name']}-{r}", smp_description(p), [a.max_block] if a.max_block else []) for p in programs for r in range(a.reps)]
    order = [p for p in programs for _ in range(a.reps)]
    qemu = {p['name']: qemu_reference(p, a.out / 'qemu' / p['name']) for p in programs} if a.qemu else {}

    def judge(i, rc, out, err):
        prog = order[i]
        e = {'name': prog['name'], 'rep': i}
        if rc:
            return [{**e, 'outcome': 'fail', 'diffs': [f'driver exit {rc}: {err.strip()[-300:]}']}]
        cpus = out['cpus']
        diffs = []
        for v, (c, cpu) in enumerate(zip(prog['cpus'], cpus)):
            end = body_end(prog, smp.num(c['rip']))
            if cpu['stop'] != 'reached' or smp.num(cpu['rip']) != end:
                diffs.append(f"cpu{v} stopped {cpu['stop']} {cpu['reason']} at {cpu['rip']} (end {end:#x})")
            diffs += [f'cpu{v} ' + d for d in per_vcpu_checks(cpu)]
        captured = [r for r in prog['memory'] if r.get('capture', True)]
        memory = {smp.num(m['addr']): bytes.fromhex(m['data']) for m in cpus[0]['memory']}
        got = {'cpus': [{'gpr': [smp.num(x) for x in cpu['gpr']], 'rflags': smp.num(cpu['rflags'])} for cpu in cpus],
               'memory': [{'addr': smp.num(r['addr']), 'data': memory[smp.num(r['addr'])]} for r in captured]}
        diffs += smp.compare(prog, got, model_smp.expected(prog))
        if prog['name'] in qemu: diffs += ['qemu: ' + d for d in smp.compare(prog, got, qemu[prog['name']])]
        outcome = 'fail' if diffs else 'match'
        stats = [{k: cpu['stats'][k] for k in ('blocks', 'requests', 'links', 'retries', 'linked', 'link_points')} for cpu in cpus]
        return [{**e, 'outcome': outcome, 'diffs': diffs, 'stats': stats}]
    # `neg-race` / `neg-private` assert runtime `svc #LINK` counts on `LOCK NEG` lost-race exits; disable `prelink_placed`
    # via `check_reuse` for those two programs so unvisited CAS-loss self-exits are not pre-linked on placement.
    neg_sets = lambda label: tklaunch.sets({'debug.translation.check_reuse': True}) if label.startswith(('neg-race@', 'neg-private@')) else ()
    entries = run_groups(
        a, host, runtime, groups, judge, sets=neg_sets,
    )
    # The lost race below needs the CPUs' NEG loops to overlap; a host that deschedules all but one for the loop's few ms
    # misses it (3 of about 2,400 neg-race runs to Nov 17, all beside other heavy host work). A run without it repeats neg-race@N, up to
    # four more runs, each judged as above, before the check counts it.
    # (U3: the CPUs share one store, so each exit is linked once, by whichever CPU takes it first: a run's links are the
    # sum over its CPUs, where the per-vCPU design compared the CPU that linked most.)
    def linked(name):
        return [sum(s['linked'] for s in e['stats']) for e in entries if e['name'] == name and e.get('stats')]
    def raced(n):
        race, free = linked(f'neg-race@{n}'), linked(f'neg-private@{n}')
        return not (race and free) or max(race) > max(free)
    for n in a.cpus:
        for retry in range(4):
            if raced(n): break
            order = [next(p for p in programs if p['name'] == f'neg-race@{n}')]
            entries += run_groups(a, host, runtime, [(f'neg-race@{n}-retry{retry}', smp_description(order[0]),
                                                      [a.max_block] if a.max_block else [])], judge,
                                  sets=tklaunch.sets({'debug.translation.check_reuse': True}))
    by = collections.defaultdict(collections.Counter)
    for e in entries: by[e['name']][e['outcome']] += 1
    for name, c in by.items(): print(f'{name}: {dict(c)}', flush=True)
    for e in entries:
        if e['outcome'] != 'match': print(f"{e['name']} rep{e['rep']} {e['outcome']}: {'; '.join(e['diffs'])[:400]}")
    # I3: LOCK NEG's lost-race exit to its own RIP must have run: under the race some CPU linked an exit that no CPU of the
    # race-free loop ever takes (the same code; its other exits are taken in both).
    lost, entries_lost = 0, []
    for n in a.cpus:
        race, free = linked(f'neg-race@{n}'), linked(f'neg-private@{n}')
        if race and free:
            print(f"neg-race@{n}: linked words per run {sorted(set(race))}, race-free {sorted(set(free))}", flush=True)
            if max(race) <= max(free): lost += 1; print(f'neg-race@{n}: no CPU took the lost-race self-exit')
            if max(race) <= max(free): entries_lost.append((f'neg-race@{n}', ['no CPU took the lost-race self-exit']))
    write_results(a.out, [(e['name'], e['diffs']) for e in entries] + entries_lost)
    (a.out / 'smp.json').write_text(json.dumps({'results': entries}, indent=1) + '\n')
    return sum(c['fail'] for c in by.values()) + lost


def cmd_litmus(a, host, runtime):
    from models import ordering_model as model
    control = a.control in ('drop-fence', 'drop-lock')
    # drop-lock (I3): the LOCKed RMW families without their LOCK prefix (plain read-modify-writes: no barrier, not atomic).
    families = (a.families or ['sb-xadd', 'xadd']) if a.control == 'drop-lock' else ['sb-mfence'] if control else a.families or list(programs.FAMILIES)
    # The control refuses the split variants: a split store completes in the resident with `dsb ish`, so SB cannot relax there.
    if control and a.variants and any(v.startswith('split') for v in a.variants):
        sys.exit(f'--control {a.control} cannot run split variants: a split store completes with dsb ish, so SB cannot relax there')
    variants = a.variants or [v for v in programs.VARIANTS if not (control and v.startswith('split'))]
    cells = [(f, n, v) for f in families for n in a.cpus for v in variants
             if programs.litmus_family(f, n) and not (f in ('xchg', 'xadd', 'cas', 'cas-read', 'cas8b-read') and v.startswith('split'))]   # (no plain location to split)
    failures, report = [], []
    cell_results = []
    for f, n, v in cells:
        cell_start = len(failures)
        test = programs.litmus_family(f, n)
        prog = programs.family_program(test, v, a.k, fences=not control)
        allowed = model.enumerate_outcomes(test).outcomes
        groups = [(f"{prog['name']}-{r}", smp_description(prog), []) for r in range(a.runs)]

        def judge(i, rc, out, err, prog=prog, test=test):
            if rc: return [{'diffs': [f'driver exit {rc}: {err.strip()[-300:]}']}]
            diffs = [f"cpu{v} stopped {c['stop']} {c['reason']} at {c['rip']}" for v, c in enumerate(out['cpus'])
                     if c['stop'] != 'reached' or smp.num(c['rip']) != body_end(prog, smp.num(prog['cpus'][v]['rip']))]
            diffs += [f'cpu{v} ' + d for v, c in enumerate(out['cpus']) for d in per_vcpu_checks(c)]
            got = {'memory': [{'addr': smp.num(m['addr']), 'data': bytes.fromhex(m['data'])} for m in out['cpus'][0]['memory']]}
            try: outcomes = programs.litmus_outcomes(prog, test, got, a.k, prog['params']['stride'], programs.FAMILY_RES)
            except AssertionError as e: return [{'diffs': diffs + [str(e)]}]
            return [{'diffs': diffs, 'hist': collections.Counter(outcomes)}]
        entries = run_groups(a, host, runtime, groups, judge)
        hist = collections.Counter()
        for e in entries: hist.update(e.get('hist', {}))
        forbidden = {o: c for o, c in hist.items() if o not in allowed}
        unchained = []
        if f == 'xchg':       # each outcome: returned tokens and the final word form one exchange order
            for o in hist:
                try: model.check_xchg_chain({i: i + 1 for i in range(n)}, dict(enumerate(o[:n])), o[n])
                except ValueError as e: unchained.append((o, str(e)))
        label = f'{f}@{n} {v}' + ((' without LOCK' if a.control == 'drop-lock' else ' without MFENCE') if control else '')
        trials = sum(hist.values())
        print(f"{label}: {trials} trials, {len(hist)} distinct outcomes ({len(allowed)} allowed), forbidden {sum(forbidden.values())} "
              f"{dict(sorted(forbidden.items()))}; histogram {dict(sorted(hist.items()))}", flush=True)
        bad = [e['diffs'] for e in entries if e['diffs']]
        # Run diffs (a vCPU not reaching its end, a driver error) and the trial count are judged in control mode too: a
        # control that lost trials or vCPUs would show its outcome for the wrong reason.
        if bad: failures.append(f'{label}: {bad[0][:3]}')
        if trials != a.k * a.runs: failures.append(f'{label}: {trials} of {a.k * a.runs} trials')
        if control:
            if not forbidden: failures.append(f'{label}: control shows no forbidden outcome')
        else:
            if forbidden: failures.append(f'{label}: forbidden {forbidden}')
            if unchained: failures.append(f'{label}: not linearizable {unchained[:3]}')
        cell_results.append((label, failures[cell_start:]))
        report.append({'family': f, 'n': n, 'variant': v, 'control': control, 'trials': trials,
                       'histogram': {str(o): c for o, c in sorted(hist.items())}, 'allowed': len(allowed),
                       'forbidden': {str(o): c for o, c in forbidden.items()}, 'run_diffs': bad})
    for x in failures: print(x)
    write_results(a.out, cell_results)
    (a.out / (f'litmus-{a.control}.json' if control else 'litmus.json')).write_text(json.dumps({'report': report, 'failures': failures}, indent=1) + '\n')
    return len(failures)


def cmd_limits(a, host, runtime):
    failures, report = [], {}
    loop = 'body 0x100000 ebfe\n'                  # jmp $: a linked loop with no exit
    over_capacity = loop + ''.join('cpu\nrip 0x100000\n' for _ in range(65))
    cases = []
    rc, out, err = driver(host, runtime, a.fexc, over_capacity, a.out / 'work' / 'over-capacity', launch=a.launch)
    report['over_capacity'] = {'returncode': rc, 'stderr': err.strip()}
    if rc == 0 or '65 vCPUs' not in err: failures.append(f'65 vCPUs not refused: {rc} {err.strip()[-200:]}')
    cases.append(('over-capacity', failures[:]))
    # The first-slice corpus is generated, not committed (fixtures/slice1/.gitignore): where this checkout has none, the
    # seeded generator makes it (the same bytes as the committed seed's output; inputs only, no QEMU).
    corpus = ROOT / 'fixtures/slice1/programs.json'
    if not corpus.exists():
        corpus = a.out / 'slice1-programs.json'
        subprocess.run([sys.executable, str(ROOT / 'tools/reference/gen_slice1.py'), '-o', str(corpus)], check=True, capture_output=True)
    straight = vm.description(json.loads(corpus.read_text())['programs'][0])
    for v in range(4):
        text = ''.join('cpu\n' + (straight if w == v else 'rip 0x100000\nbody 0x100000 ebfe\n') for w in range(4))
        rc, out, err = driver(host, runtime, a.fexc, text, a.out / 'work' / f'forge{v}', ['--forge-exit', '--tamper-vcpu', v], launch=a.launch)
        stops = [(c['stop'], c['reason']) for c in out['cpus']] if out else None
        report[f'forge{v}'] = {'returncode': rc, 'stops': stops, 'stderr': err.strip()[-300:]}
        want = [('resident', 'bad_reply status=1 detail=2') if w == v else ('cancelled', '') for w in range(4)]
        before = len(failures)
        if rc or stops != want: failures.append(f'forged exit on vCPU {v}: {rc} {stops} {err.strip()[-200:]}')
        cases.append((f'forge{v}', failures[before:]))
    for f in failures: print(f)
    print(json.dumps(report, indent=1))
    write_results(a.out, cases)
    (a.out / 'limits.json').write_text(json.dumps({'report': report, 'failures': failures}, indent=1) + '\n')
    return len(failures)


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


def qemu_reference(prog, work, hang_ok=False):
    """The program's final state under pinned QEMU system mode (smp.parse_dump form). `hang_ok`: a timeout (RuntimeError
    here) is an answer the caller expects (tools/reference/answers.py records it)."""
    rc, err, dump, _ = smp.run_image(prog, smp.build_image(prog, smp.build_stub(work)), work, 'multi', timeout=600, hang_ok=hang_ok)
    if rc != 1: raise RuntimeError(f'QEMU {prog["name"]}: {rc} {err}')
    return smp.parse_dump(prog, dump)


def expected_state(prog):
    """The final state of a `kicks`, `coherence` or `contain` program, written from the program (tests/lib/slice3_expected.py;
    QEMU system mode's answers, which decided these before, are equal to it)."""
    import slice3_expected
    return slice3_expected.expected(prog)


def qemu_view(want, label, change):
    """QEMU's answer `want` (smp.parse_dump's shape) changed by `change` (which edits a copy in place) before it is compared:
    an answers.view (tools/reference/answers.py) under `label`; in live mode just the changed copy."""
    def apply(w):
        w = {**w, 'cpus': [dict(c) for c in w['cpus']], 'memory': [dict(m) for m in w['memory']]}
        change(w)
        return w
    return answers.view(want, label, apply)


def tupled(f): return tuple(f) if isinstance(f, list) else f


def judge_smp(prog, want, out, kicks, view=None):
    """Differences of a natemu run of `prog` from QEMU's `want`; `kicks[v]`: kicks vCPU v must have been issued (None:
    no count required). `view`: (label, change) applied to both states before they are compared (fields not compared)."""
    diffs = []
    cpus = out['cpus']
    for v, (c, cpu) in enumerate(zip(prog['cpus'], cpus)):
        end = body_end(prog, smp.num(c['rip']))
        if cpu['stop'] != 'reached' or smp.num(cpu['rip']) != end:
            diffs.append(f"cpu{v} stopped {cpu['stop']} {cpu['reason']} at {cpu['rip']} (end {end:#x})")
        diffs += [f'cpu{v} ' + d for d in per_vcpu_checks(cpu) + kick_checks(cpu, kicks[v])]
    memory = {smp.num(m['addr']): bytes.fromhex(m['data']) for m in cpus[0]['memory']}
    got = {'cpus': [{'gpr': [smp.num(x) for x in cpu['gpr']], 'rflags': smp.num(cpu['rflags'])} for cpu in cpus],
           'memory': [{'addr': smp.num(r['addr']), 'data': memory[smp.num(r['addr'])]} for r in prog['memory'] if r.get('capture', True)]}
    if view:
        label, change = view
        got, want = qemu_view(got, label, change), qemu_view(want, label, change)
    return diffs + smp.compare(prog, got, want)


def cmd_kicks(a, host, runtime):
    failures, report = [], {'hot': [], 'adversarial': [], 'peer': [], 'forge': []}
    for n in a.cpus:
        prog = hot_program(n, a.iterations)
        want = expected_state(prog)
        extra = [x for v in range(n) for x in ('--kick-vcpu', v)] + ['--kicks', a.kicks]
        groups = [(f"{prog['name']}-{r}", smp_description(prog), extra) for r in range(a.reps)]

        def judge(i, rc, out, err, prog=prog, want=want, n=n):
            e = {'name': prog['name'], 'rep': i}
            if rc: return [{**e, 'diffs': [f'driver exit {rc}: {err.strip()[-300:]}']}]
            return [{**e, 'diffs': judge_smp(prog, want, out, [a.kicks] * n), 'kicks': [c['kicks'] for c in out['cpus']],
                     'stats': [{k: c['stats'][k] for k in ('blocks', 'requests', 'stops', 'linker')} for c in out['cpus']]}]
        entries = run_groups(a, host, runtime, groups, judge)
        for e in entries:
            ks = e.get('kicks', [])
            lat = [k['latency_ns'] for k in ks]
            print(f"{e['name']} rep{e['rep']}: {'ok' if not e['diffs'] else 'FAIL ' + '; '.join(e['diffs'])[:400]}; "
                  f"issued {[k['issued'] for k in ks]} in_host {[k['in_host'] for k in ks]} stops {[k['stops'] for k in ks]} {places(ks)}; "
                  f"ack ns {[k['ack_ns_mean'] for k in ks]}; ring ns {[k['ring_ns_mean'] for k in ks]}; "
                  f"latency p50/p99/p999/max us {[(l['p50'] / 1e3, l['p99'] / 1e3, l['p999'] / 1e3, l['max'] / 1e3) for l in lat]}", flush=True)
            failures += [f"{e['name']} rep{e['rep']}: {d}" for d in e['diffs']]
        report['hot'] += entries
    # I2: kicks into long REP strings (rep_program): every stop lands between elements and the run must still match QEMU.
    report['rep'] = []
    for n in a.cpus:
        prog = rep_program(n, a.rep_iterations)
        want = expected_state(prog)
        extra = [x for v in range(n) for x in ('--kick-vcpu', v)] + ['--kicks', a.kicks]
        groups = [(f"{prog['name']}-{r}", smp_description(prog), extra) for r in range(a.reps)]

        def judge(i, rc, out, err, prog=prog, want=want, n=n):
            e = {'name': prog['name'], 'rep': i}
            if rc: return [{**e, 'diffs': [f'driver exit {rc}: {err.strip()[-300:]}']}]
            return [{**e, 'diffs': judge_smp(prog, want, out, [a.kicks] * n), 'kicks': [c['kicks'] for c in out['cpus']],
                     'stats': [{k: c['stats'][k] for k in ('blocks', 'requests', 'stops', 'linker')} for c in out['cpus']]}]
        for e in run_groups(a, host, runtime, groups, judge):
            ks = e.get('kicks', [])
            print(f"{e['name']} rep{e['rep']}: {'ok' if not e['diffs'] else 'FAIL ' + '; '.join(e['diffs'])[:400]}; "
                  f"issued {[k['issued'] for k in ks]} stops {[k['stops'] for k in ks]} {places(ks)}", flush=True)
            failures += [f"{e['name']} rep{e['rep']}: {d}" for d in e['diffs']]
            report['rep'].append(e)
    # Adversarial: kicks at random times (0..J us after each stop) into a program that keeps every vCPU moving through
    # blocks, the dispatcher, L1, mid-block resident entries and the step block, with peers' SGIs from its code writes.
    # Every run matches QEMU with the doorbell accounting; over all runs every place must have taken stops.
    seen = collections.Counter()
    for n in a.cpus:
        prog = adversarial_program(n, a.adversarial_iterations)
        want = expected_state(prog)
        extra = [x for v in range(n) for x in ('--kick-vcpu', v)] + ['--kicks', a.kicks, '--kick-jitter-us', a.jitter_us]
        groups = [(f"{prog['name']}-{r}", smp_description(prog), extra) for r in range(a.reps)]

        def judge(i, rc, out, err, prog=prog, want=want, n=n):
            e = {'name': prog['name'], 'rep': i}
            if rc: return [{**e, 'diffs': [f'driver exit {rc}: {err.strip()[-300:]}']}]
            # Peers' SGIs may merge into a stop a host kick armed: no merge count is required.
            diffs = judge_smp(prog, want, out, [None] * n)
            diffs += [f'cpu{v} {c["kicks"]["issued"]} of {a.kicks} kicks issued' for v, c in enumerate(out['cpus']) if c['kicks']['issued'] != a.kicks]
            return [{**e, 'diffs': diffs, 'kicks': [c['kicks'] for c in out['cpus']], 'steps': [c['stats']['steps'] for c in out['cpus']]}]
        for e in run_groups(a, host, runtime, groups, judge):
            ks = e.get('kicks', [])
            seen.update(places(ks))
            seen.update({k: sum(x[k] for x in ks) for k in ('irqs_step', 'rearms', 'irq_sgis', 'merged')})
            print(f"{e['name']} rep{e['rep']}: {'ok' if not e['diffs'] else 'FAIL ' + '; '.join(e['diffs'])[:400]}; "
                  f"stops {[k['stops'] for k in ks]} {places(ks)}; in step {[k['irqs_step'] for k in ks]}, "
                  f"re-armed {[k['rearms'] for k in ks]}, SGIs {[k['irq_sgis'] for k in ks]}, merged {[k['merged'] for k in ks]}, "
                  f"steps {e.get('steps')}; ack ns {[k['ack_ns_mean'] for k in ks]}", flush=True)
            failures += [f"{e['name']} rep{e['rep']}: {d}" for d in e['diffs']]
            report['adversarial'].append(e)
    # A resident-entry stop needs a doorbell pending when the vCPU enters the resident: peers' SGIs (N > 1).
    # (The resident has no L1 code: its slots probe the data tables, so a stop during that probe lands in the dispatcher
    # slot, counted under `dispatch`.)
    wanted = ('entry', 'dispatch', 'exit', 'irqs_step', 'rearms') + (('resident',) if max(a.cpus) > 1 else ())
    missing = [p for p in wanted if not seen[p]]
    print(f'adversarial places: {dict(seen)}', flush=True)
    if missing: failures.append(f'adversarial: no stop at {missing}')
    # A peer's resident kick: no host kicker; vCPU 0 must take at least one stop and drop its blocks from the page.
    prog = peer_program(a.iterations)
    want = expected_state(prog)
    for r in range(a.reps):
        rc, out, err = driver(host, runtime, a.fexc, smp_description(prog), a.out / 'work' / f'peer-{r}', launch=a.launch)
        diffs = [f'driver exit {rc}: {err.strip()[-300:]}'] if rc else judge_smp(prog, want, out, [None, None])
        if not rc:
            k0, st0 = out['cpus'][0]['kicks'], out['cpus'][0]['stats']
            if k0['irq_sgis'] < 1 or k0['stops'] < 1 or st0['requests'] < 3:
                diffs.append(f'vCPU 0 not stopped by the peer, or its loop not translated again: {k0} {st0}')
        report['peer'].append({'rep': r, 'diffs': diffs, 'kicks': out and [c['kicks'] for c in out['cpus']],
                               'stats': out and [c['stats'] for c in out['cpus']]})
        print(f"peer-kick rep{r}: {'ok' if not diffs else 'FAIL ' + '; '.join(diffs)[:400]}; "
              f"vCPU 0 kicks {out and {k: out['cpus'][0]['kicks'][k] for k in ('irq_sgis', 'stops', 'merged', 'sgi_ns_mean')}}, "
              f"vCPU 1 SGIs sent {out and out['cpus'][1]['kicks']['sgis_sent']}, "
              f"requests {out and out['cpus'][0]['stats']['requests']}", flush=True)
        failures += [f'peer rep{r}: {d}' for d in diffs]
    # Forged stops on each vCPU V of 4 (the stop word over the entry of V's first block, outside the tail). The driver
    # forges V's own copy, when its compile reply is staged; in the unified store every vCPU runs the copy placed first
    # for a block, and a later copy of the same block is left dead (`lost_cases`).
    # - `stop`: each vCPU's loop on its own code page, so V's first block is V's alone: V halts with bad_stop, the others
    #   are cancelled.
    # - `stop-shared`: one code page. All four compile the loop at once and the first copy placed wins (a race). If V's
    #   forged copy won (V lost no placement), every vCPU that entered it halts with bad_stop and the rest are cancelled;
    #   none reaches its end. If it lost, nobody ran it: every vCPU reaches its end with the right result.
    bad = ('resident', 'bad_stop status=1 detail=11')
    for kind, prog in (('stop', hot_program(4, a.iterations, private=True)), ('stop-shared', hot_program(4, a.iterations))):
        want = expected_state(prog)
        for v in range(4):
            rc, out, err = driver(host, runtime, a.fexc, smp_description(prog), a.out / 'work' / f'forge-{kind}{v}',
                                  ['--kick-vcpu', v, '--kicks', 1, '--forge-stop', '--tamper-vcpu', v], launch=a.launch)
            stops = [(c['stop'], c['reason']) for c in out['cpus']] if out else None
            lost = [c['stats']['k1']['unified']['lost_cases'] for c in out['cpus']] if out else None
            won = None
            if rc or not out['cpus'][v]['tampered']:
                diffs = [f'driver exit {rc}' if rc else f'vCPU {v} not tampered']
            elif kind == 'stop':
                diffs = [] if stops == [bad if w == v else ('cancelled', '') for w in range(4)] else [f'stops {stops}']
            elif won := lost[v] == 0:
                diffs = [] if bad in stops and set(stops) <= {bad, ('cancelled', '')} else [f'V\'s copy won: stops {stops}']
            else:
                diffs = judge_smp(prog, want, out, [None] * 4)
            report['forge'].append({'kind': kind, 'vcpu': v, 'returncode': rc, 'stops': stops, 'lost_cases': lost, 'won': won,
                                    'native': out and out['cpus'][v]['native']})
            print(f'forged {kind} on vCPU {v}: {"ok" if not diffs else "FAIL " + "; ".join(diffs)[:300]} {stops}; '
                  f'lost placements {lost}' + ('' if won is None else f", V's copy {'won' if won else 'lost'}"), flush=True)
            if diffs: failures.append(f'forged {kind} on vCPU {v}: {"; ".join(diffs)} {err.strip()[-200:]}')
    write_failure_results(a.out, [f"{e['name']} rep{e['rep']}" for k in ('hot', 'rep', 'adversarial') for e in report[k]]
                          + [f"peer rep{e['rep']}" for e in report['peer']] + [f"forged {e['kind']} on vCPU {e['vcpu']}" for e in report['forge']], failures)
    (a.out / 'kicks.json').write_text(json.dumps({'report': report, 'failures': failures}, indent=1, default=str) + '\n')
    return len(failures)


def vm_fault(cpu):
    """natemu's guest exception as smp.parse_dump reports QEMU's: (vector, error, RIP, CR2), or None."""
    if cpu['stop'] != 'guest_fault': return None
    vector, cr2, error, rip = (smp.num(x) for x in cpu['fault'])
    return vector, error, rip, cr2 if vector == 14 else 0


def qemu_fault(f):
    """QEMU's fault record, with one declared correction: pinned QEMU reports a reserved-bit #PF (RSVD) with P = 0; the
    SDM (vol. 3 §4.7: the entry is present) and coherence_model.walk (`fault(9)`) have P = 1."""
    return f and (f[0], f[1] | 1 if f[0] == 14 and f[1] & 8 else f[1], *f[2:])


def vm_state(prog, out):
    """natemu's run in smp.parse_dump's shape."""
    memory = {smp.num(m['addr']): bytes.fromhex(m['data']) for m in out['cpus'][0]['memory']}
    return {'cpus': [{'gpr': [smp.num(x) for x in c['gpr']], 'rflags': smp.num(c['rflags']), 'fault': vm_fault(c)} for c in out['cpus']],
            'memory': [{'addr': smp.num(r['addr']), 'data': memory[smp.num(r['addr'])]} for r in prog['memory'] if r.get('capture', True)]}


def either_check(prog, out):
    """The PTE change without INVLPG (`sys-pte-no-invlpg`): each CPU's second read of V (r8) and V's final PTE in table A
    must be one of coherence_model's permitted histories (cached translation, or a fresh walk) after its first read."""
    import programs
    from models import coherence_model as cm
    problems = []
    memory = {smp.num(r['addr']): smp.region_bytes(r) for r in prog['memory']}
    for i, cpu in enumerate(out['cpus']):
        ta, d = programs.SYS_T(i, 0), programs.SYS_D(i)
        tables = {}
        for a, data in memory.items():
            if ta <= a < ta + 0x5000: tables.update({a + k: int.from_bytes(data[k:k + 8], 'little') for k in range(0, len(data), 8)})
        ctx = cm.Context('four', ta, cpl=0, wp=True, nxe=True)
        first = cm.walk(tables, ctx, d + programs.V, 'read')
        cache = cm.Cache(); cache.remember(ctx, first)
        leaf = programs.sys_leaf(i, 0, d + programs.V)
        changed = dict(first.tables); changed[leaf] = (d + programs.F2) | 7
        permitted = cm.access_outcomes(changed, ctx, d + programs.V, 'read', cache)
        got = {smp.num(m['addr']): bytes.fromhex(m['data']) for m in cpu['memory']}
        frames = {memory[d + f][:8]: d + f for f in (programs.F1, programs.F2)}
        frame = frames.get(smp.num(cpu['gpr'][8]).to_bytes(8, 'little'))
        start = max(a for a in got if a <= leaf)
        pte = int.from_bytes(got[start][leaf - start:leaf - start + 8], 'little')
        observed = [r for r in permitted if r.route and r.route.gpa & ~4095 == frame and r.tables[leaf] == pte]
        try:
            cm.check_observation(observed[0] if observed else None, permitted)
            cpu['either'] = observed[0].policy
        except ValueError as e:
            problems.append(f'cpu{i}: read {cpu["gpr"][8]} (frame {frame and hex(frame)}), PTE {pte:#x}: {e}')
    return problems


def unsupported_cases():
    """Instructions the resident refuses (`unsupported_system`), each alone at CPL0 after a flag-setting prefix."""
    # (CR3 with PWT/PCD left this list in M2: the walker accepts them, tests/system/run_m2.py.)
    cases = {# A DR7 that enables an I/O breakpoint (R/W 10: L0, G3) without CR4.DE, which the SDM leaves undefined (S4).
             'dr7-l0': 'mov eax, 0x20401\nmov dr7, rax', 'dr7-g3': 'mov eax, 0x20000480\nmov dr7, rax',
             # IA32_APIC_BASE moved onto guest RAM (a valid value): the resident cannot overlay RAM with the xAPIC page (X3;
             # a move to a device page works, tests/system/run_x3.py `relocate-device`).
             'wrmsr-apic-base-onto-ram': 'mov ecx, 0x1b\nmov eax, 0x200800\nxor edx, edx\nwrmsr'}
    return {k: ref.assemble('mov rbx, 1\n' + v).hex() for k, v in cases.items()}


# Resident behaviour that disagrees with the CPU 16/17 profile (tools/models/cpu_profile.json, via tests/lib/system_fault_model.py):
# the case runs and its mismatch is printed as GAP, not counted as a failure. A listed case that starts to pass is a failure,
# so the entry must be deleted when the resident is fixed. Empty since S1.
SYSTEM_GAPS = {}
# The cases whose expected QEMU answer is a timeout (QEMU never finishes the guest): their hang may be remembered by tests/lib/qemucache.py
# (after two fresh timeouts); no other timeout is ever stored. The eight system programs whose full runs the November 11 run's log
# shows as `QEMU full run: hang`, and seg-iret-null-ss-rpl@1 (QEMU_DIFFERS below says so).
QEMU_HANGS = {'sysfault-cr4-reserved-15@1', 'sysfault-cr4-reserved-32@1', 'sysfault-cr4-smap@1', 'sysfault-cr4-vmxe@1',
              'sysfault-cr4-smxe@1', 'sysfault-cr0-pg-clear@1', 'sysfault-cr3-reserved-63@1', 'sysfault-cr3-reserved-40@1',
              'seg-iret-null-ss-rpl@1'}
# Fault cases where pinned QEMU raises another exception than the SDM and the profile (system_fault_model) give: the
# model judges; QEMU's answer is recorded, not compared.
QEMU_DIFFERS = {'sysfault-rdpmc@1': 'QEMU raises #UD for RDPMC at CPL 0 (unimplemented); with no counters (CPUID.0AH = 0) every ECX is an invalid counter: #GP(0)',
                # S2b (segment_model): QEMU's choices where the SDM (or the model's recorded choice) differs.
                'seg-ss-null-rpl1@1': 'QEMU loads a null SS with RPL != CPL at CPL 0; SDM MOV 64-bit mode exceptions: #GP(0)',
                'seg-ltr-null@1': 'QEMU loads a null TR; SDM LTR: #GP(0) for a null selector',
                'seg-call-far-noncanonical@1': 'QEMU commits the call and faults at the fetch of the non-canonical RIP; SDM CALL: #GP(0) at the CALL',
                'seg-lret-noncanonical@1': 'QEMU commits the return and faults at the fetch of the non-canonical RIP; SDM RET: #GP(0) at the RET',
                'seg-iret-null-ss-rpl@1': 'QEMU accepts the null SS with RPL != the new CPL and does not reach the end (timeout); SDM IRET 64-bit mode exceptions: #GP(0) (segment_model B6)',
                # S3 (syscall_model): the profile's CPU (Intel, CPU 16) where pinned QEMU's -cpu max or its helpers differ.
                'sc-sysret-noncanonical@1': "QEMU commits SYSRET and faults at the fetch of the non-canonical RIP (AMD's behaviour); Intel SDM SYSRET: #GP(0) at CPL 0 before the switch (syscall_model C4)",
                'sc-wrfsbase-noncanonical@1': 'QEMU loads a non-canonical FS base; SDM WRFSBASE: #GP(0)',
                'sc-wrgsbase-noncanonical-cpl3@1': "QEMU loads a non-canonical GS base and its stub's fault handler, which uses GS, does not finish; SDM WRGSBASE: #GP(0)",
                'sc-rdseed@1': 'QEMU -cpu max implements RDSEED; the profile does not advertise it (CPUID.7.0:EBX.RDSEED = 0): #UD',
                'sc-rdpid-cpl3@1': 'QEMU -cpu max implements RDPID; the profile does not advertise it (CPUID.7.0:ECX.RDPID = 0): #UD',
                'sc-clflushopt-noncanonical@1': 'QEMU makes no access for CLFLUSHOPT; SDM CLFLUSHOPT (faults of a byte load): #GP(0) for a non-canonical address',
                'sc-clflushopt-supervisor-cpl3@1': 'QEMU makes no access for CLFLUSHOPT; SDM CLFLUSHOPT: #PF(5) for a CPL 3 byte load of a supervisor page',
                'sc-clwb-noncanonical-rbp@1': 'QEMU makes no access for CLWB; SDM CLWB: #SS(0) for a non-canonical address through RBP',
                'sc-clwb-supervisor-cpl3@1': 'QEMU makes no access for CLWB; SDM CLWB: #PF(5) for a CPL 3 byte load of a supervisor page',
                'sc-wbinvd-cpl3@1': 'QEMU executes WBINVD at CPL 3; SDM WBINVD: #GP(0) if CPL > 0',
                'sc-invd-cpl3@1': 'QEMU executes INVD at CPL 3; SDM INVD: #GP(0) if CPL > 0',
                'sc-clflush-noncanonical@1': 'QEMU makes no access for CLFLUSH; SDM CLFLUSH (faults of a byte load): #GP(0) for a non-canonical address',
                'sc-clflush-noncanonical-rbp@1': 'QEMU makes no access for CLFLUSH; SDM CLFLUSH: #SS(0) for a non-canonical address through RBP',
                'sc-clflush-supervisor-cpl3@1': 'QEMU makes no access for CLFLUSH; SDM CLFLUSH: #PF(5) for a CPL 3 byte load of a supervisor page',
                'seg-iret-compat-rip@1': 'QEMU loads a return address above 4 GiB into 32-bit code and faults at the fetch; SDM IRET: #GP(0) for a return instruction pointer outside the code segment limit',
                # M2 task 3a (compat.py, 32-bit code): QEMU checks neither a null segment nor a segment limit on an access.
                'c32-fs-null@1': 'QEMU reads through the null FS at base 0 (a #PF there); SDM Vol.3 3.4.4: #GP(0) for an access through a null segment outside 64-bit mode',
                'c32-gs-null@1': 'QEMU accesses memory through the null GS at base 0 (a #PF there); SDM: #GP(0)',
                'c32-gs-null-string@1': 'QEMU reads the string source through the null GS at base 0; SDM: #GP(0)',
                'c32-ds-null@1': 'QEMU reads through the null DS at base 0 (a #PF there); SDM: #GP(0)',
                'c32-es-null@1': 'QEMU stores the string element through the null ES at base 0 (a #PF there); SDM: #GP(0)',
                # (An access across 4 GiB with a limit of FFFFFFFFH may fault or not, SDM Vol.3 5.3, segment_model B10: natemu
                # and the reference AMD machine raise #GP(0)/#SS(0); QEMU makes it, and its page fault on what it reaches
                # here is not an outcome the model lists.)
                'c32-limit@1': 'QEMU checks no segment limit: it makes the load, which page-faults on what lies past 4 GiB here (nothing is mapped there); the model permits #GP(0) or the completed access',
                'c32-limit-ss@1': 'QEMU checks no segment limit: it makes the store, which page-faults past 4 GiB here; the model permits #SS(0) or the completed access',
                'c32-limit-fetch@1': 'QEMU checks no segment limit: its fetch page-faults past 4 GiB here; the model permits #GP(0) or the instruction fetched wrapped',
                # M2 task 3b: the same for the resident's forms.
                'c32-fldcw-fs-null@1': 'QEMU reads the FLDCW operand through the null FS at base 0 (a #PF there); SDM Vol.3 3.4.4: #GP(0)',
                'c32-movsreg-gs-null@1': 'QEMU stores the selector through the null GS at base 0 (a #PF there); SDM: #GP(0)',
                'c32-lds-fs-null@1': 'QEMU reads the far pointer through the null FS at base 0 (a #PF there); SDM: #GP(0)',
                'c32-fldcw-limit@1': 'QEMU checks no segment limit: it makes the load, which page-faults past 4 GiB here; the model permits #GP(0) or the completed access',
                'c32-fxsave-limit@1': 'QEMU checks no segment limit: it makes the stores, which page-fault past 4 GiB here; the model permits #GP(0) or the completed access',
                'c32-popfd-limit@1': 'QEMU checks no segment limit: it makes the pop, which page-faults past 4 GiB here; the model permits #SS(0) or the completed access',
                'c32-pop-ds-limit@1': 'QEMU checks no segment limit: it makes the pop, which page-faults past 4 GiB here; the model permits #SS(0) or the completed access'}


# ---- S1: the presented CPU, judged by tools/models/cpu_profile.py (QEMU presents its own CPU) --------------------------------
TSC_WRITE = 1 << 48


def profile_program(n, ram=2 << 30):
    """natemu-smp-v1 program (identity, CPL0) whose CPU i stores, at RES(i): its MSRs after reset (but EFER, set by the
    driver, and TSC), the CPUID matrix of gen_cpu_profile_rs.leaves, CPUID with MISC_ENABLE bit 22 set, MISC_ENABLE and
    UCODE_REV after writes, CPUID.1 reloading the UCODE_REV latch, IA32_APIC_BASE after a same-value write and after
    toggling its BSP flag (bit 8, R/W), TSC/RDTSC/RDTSCP and TSC_AUX, and CR4 after setting PSE and TSD. Cross-vCPU TSC
    order: CPU 0 reads its TSC and then sets a flag; every other CPU waits for the flag and then reads its own, which must
    not be smaller. Returns (program, judge): judge([bytes of RES(i)]) lists the differences from the model."""
    from models import cpu_profile as cp, gen_cpu_profile_rs as gen
    P = cp.load()
    readable = [m for m in sorted(P._msr) if P.msr(m)['access'] in ('rw', 'ro') and m not in (0x10, 0xc0000080)]
    matrix = gen.leaves(P)
    limited = [0, 1, 2, 3, 4, 0x15, 0x16, 0x40000000, 0x80000000, 0x80000008, 0x80000009]
    res = lambda i: programs.SYS_D(i) + 0x8000
    bodies, cpus, memory, layouts, flag = [], [], [], [], [None]
    for i in range(n):
        out, lay, at = [], [], [0]
        def slot(kind, info, size):
            lay.append((kind, info, at[0])); at[0] += size; return res(i) + at[0] - size
        def rd(index, kind, info=None):
            o = slot(kind, index if info is None else info, 8)
            out.append(f'mov ecx, {index:#x}\nrdmsr\nmov [{o:#x}], eax\nmov [{o + 4:#x}], edx')
        def wr(index, value):
            out.append(f'mov ecx, {index:#x}\nmov eax, {value & 0xffffffff:#x}\nmov edx, {value >> 32:#x}\nwrmsr')
        def cpuid(leaf, sub, kind):
            o = slot(kind, (leaf, sub), 16)
            out.append(f'mov eax, {leaf:#x}\nmov ecx, {sub:#x}\ncpuid\n' + '\n'.join(f'mov [{o + 4 * k:#x}], {r}' for k, r in enumerate(('eax', 'ebx', 'ecx', 'edx'))))
        for m in readable: rd(m, 'reset')
        for leaf, sub in matrix: cpuid(leaf, sub, 'cpuid')
        wr(0x1a0, 0x401801)
        for leaf in limited: cpuid(leaf, 0, 'cpuid-limited')
        rd(0x1a0, 'misc', 0x401801)
        for v in (0x1801, 0x1, 0x80, 0x800, 0x401881, 0x1801):
            wr(0x1a0, v); rd(0x1a0, 'misc', v)
        wr(0x8b, 0x1234 << 32); rd(0x8b, 'value', 0x1234 << 32)
        out.append('mov eax, 1\nxor ecx, ecx\ncpuid'); rd(0x8b, 'value', 0)
        apic = 0xfee00900 if i == 0 else 0xfee00800
        out.append('mov ecx, 0x1b\nrdmsr\nwrmsr'); rd(0x1b, 'value', apic)
        wr(0x1b, apic ^ 0x100); rd(0x1b, 'value', apic ^ 0x100); wr(0x1b, apic)
        # Cross-vCPU order (before any TSC write): CPU 0's RDTSC, then its flag; the others' RDTSC after seeing the flag.
        x = slot('order', 0, 8)
        if i == 0:
            flag[0] = slot('flag', 0, 8)
            out.append(f'rdtsc\nmov [{x:#x}], eax\nmov [{x + 4:#x}], edx\nmov dword [{flag[0]:#x}], 1')
        else:
            out.append(f'.wait:\npause\ncmp dword [{flag[0]:#x}], 1\njne .wait\nrdtsc\nmov [{x:#x}], eax\nmov [{x + 4:#x}], edx')
        # TSC: RDTSC <= RDMSR TSC <= RDTSCP (ECX = TSC_AUX = 0, then 0x55 + i); after a TSC write W: W <= RDMSR <= RDTSC.
        t = [slot('tsc', k, 8) for k in range(6)]
        aux = [slot('aux', k, 4) for k in range(2)]
        out.append(f'rdtsc\nmov [{t[0]:#x}], eax\nmov [{t[0] + 4:#x}], edx')
        out.append(f'mov ecx, 0x10\nrdmsr\nmov [{t[1]:#x}], eax\nmov [{t[1] + 4:#x}], edx')
        out.append(f'rdtscp\nmov [{t[2]:#x}], eax\nmov [{t[2] + 4:#x}], edx\nmov [{aux[0]:#x}], ecx')
        wr(0xc0000103, 0x55 + i)
        out.append(f'rdtscp\nmov [{t[3]:#x}], eax\nmov [{t[3] + 4:#x}], edx\nmov [{aux[1]:#x}], ecx')
        wr(0x10, TSC_WRITE)
        out.append(f'mov ecx, 0x10\nrdmsr\nmov [{t[4]:#x}], eax\nmov [{t[4] + 4:#x}], edx')
        out.append(f'rdtsc\nmov [{t[5]:#x}], eax\nmov [{t[5] + 4:#x}], edx')
        c4 = [slot('cr4', k, 8) for k in range(2)]
        out.append(f'mov rax, cr4\nmov [{c4[0]:#x}], rax\nmov rbx, rax\nor rax, 0x14\nmov cr4, rax\nrdtsc\nmov rax, cr4\nmov [{c4[1]:#x}], rax\nmov cr4, rbx')
        out.append('cmp r11, r11')
        layouts.append(lay)
        code = programs.BODY0 + 0x2000 * i
        bodies.append(programs.body(code, '\n'.join(out)))
        assert len(bodies[-1]['code']) // 2 < 0x2000
        cpus.append(dict(programs.cpu(i, code), cpl=0))
        memory.append(programs.zero(res(i), at[0]))
    prog = {'format': 'natemu-smp-v1', 'name': f'profile@{n}', 'ncpu': n, 'system': True, 'bodies': bodies, 'cpus': cpus, 'memory': memory}
    # The firmware's MTRRs follow the VM's guest RAM (the launch's machine.ram; default 2 GiB).
    # The program driver starts every vCPU with the virtual firmware's MSRs (`cpu::reset_msrs`): its MTRRs, and the other
    # registers it leaves (`firmware` values: IA32_FEATURE_CONTROL locked).
    reset = {**{m: cp._i(P.msr(m)['reset']) for m in readable}, **P.mtrr_state(min(ram, 3 << 30)), **P.firmware_values()}
    # IA32_ARCH_CAPABILITIES: RDCL_NO is advertised only with the speculation-barrier switch on (and host FEAT_CSV3); the
    # program driver runs it off (PCID plan P1, "Measured (P1)"), so RDCL_NO is 0 here whatever the host.
    reset[0x10a] = P.arch_capabilities(False)

    def judge(datas):
        order = [int.from_bytes(d[o:o + 8], 'little') for d, lay in zip(datas, layouts) for kind, _, o in lay if kind == 'order']
        diffs = [f'cpu{i} TSC {t:#x} read after CPU 0 read {order[0]:#x}' for i, t in enumerate(order) if t < order[0]]
        if order[0] > 60 * cp.load().d['identity']['tsc_hz']: diffs.append(f'CPU 0 TSC {order[0]:#x}: not near 0 after VM creation')
        return diffs + [d for i, data in enumerate(datas) for d in judge_one(i, data)]

    def judge_one(i, data):
        diffs, u64 = [], lambda o: int.from_bytes(data[o:o + 8], 'little')
        tsc, aux, cr4 = {}, {}, {}
        for kind, info, o in layouts[i]:
            if kind == 'reset':
                want = reset[info] if not (info == 0x1b and i == 0) else cp._i(P.msr(0x1b)['reset_bsp'])
                got = u64(o)
            elif kind in ('cpuid', 'cpuid-limited'):
                want = P.cpuid(*info, n=n, vcpu=i, misc_enable=0x401801 if kind == 'cpuid-limited' else 0x1801)
                got = tuple(int.from_bytes(data[o + 4 * k:o + 4 * k + 4], 'little') for k in range(4))
            elif kind == 'misc':
                want, got = P.misc_enable_after_write(info), u64(o)
            elif kind == 'value':
                want, got = info, u64(o)
            elif kind in ('order', 'flag'):
                continue
            else:
                {'tsc': tsc, 'aux': aux, 'cr4': cr4}[kind][info] = u64(o) if kind != 'aux' else int.from_bytes(data[o:o + 4], 'little')
                continue
            if got != want: diffs.append(f'cpu{i} {kind} {info if not isinstance(info, int) else hex(info)}: {got if isinstance(got, tuple) else hex(got)} != {want if isinstance(want, tuple) else hex(want)}')
        if not tsc[0] <= tsc[1] <= tsc[2] <= tsc[3]: diffs.append(f'cpu{i} TSC not monotonic: {[hex(tsc[k]) for k in range(4)]}')
        if not TSC_WRITE <= tsc[4] <= tsc[5] < TSC_WRITE + 100 * cp.load().d['identity']['tsc_hz']:
            diffs.append(f'cpu{i} TSC after writing {TSC_WRITE:#x}: {tsc[4]:#x}, {tsc[5]:#x}')
        if (aux[0], aux[1]) != (0, 0x55 + i): diffs.append(f'cpu{i} RDTSCP ECX {aux[0]:#x}, {aux[1]:#x} (want 0, {0x55 + i:#x})')
        if cr4[1] != cr4[0] | 0x14: diffs.append(f'cpu{i} CR4 with PSE and TSD {cr4[1]:#x} (from {cr4[0]:#x})')
        return diffs
    return prog, judge


def hv_time_program():
    """Hyper-V TLFS enlightenments check (2 vCPUs, identity, CPL0): partition-wide MSRs, hypercall stub without VMCALL,
    reference TSC page vs TIME_REF_COUNT monotonicity, code-cache invalidation on hypercall page write, #GP checks,
    long spin wait, TLB flush hypercalls, STIMER0 direct mode, HvCallSendIpi, and VP_ASSIST_PAGE Lazy EOI."""
    res, hc, tsc_page, idt = 0x220000, 0x221000, 0x222000, 0x223000
    vp_assist, flush_in, idt1 = 0x224000, 0x225000, 0x226000
    flag = res + 0x100
    hc_call_pre, hc_guest_zero, hc_call_zero, hc_after = res + 0x00, res + 0x08, res + 0x10, res + 0x18
    hc_res, rc_rcx, rc_rdx, rc_r8, hc_after_zero = res + 0x20, res + 0x28, res + 0x30, res + 0x38, res + 0x40
    c0_vp, c0_tfrq, c0_afrq, c0_gp = res + 0x48, res + 0x50, res + 0x58, res + 0x60
    c0_seq, c0_scale, c0_off = res + 0x68, res + 0x70, res + 0x78
    c0_t0, c0_ref, c0_t1 = res + 0x80, res + 0x88, res + 0x90
    c1_vp, c1_gid, c1_rtsc, c1_seq = res + 0xa0, res + 0xa8, res + 0xb0, res + 0xb8
    c1_t0, c1_ref, c1_t1 = res + 0xc0, res + 0xc8, res + 0xd0
    hc_spin, hc_flush_space, hc_flush_list = res + 0xd8, res + 0xe0, res + 0xe8
    hc_ipi1, hc_ipi2, stimer_hits = res + 0xf0, res + 0xf8, res + 0x108
    v50_assist, v50_hits, v40_hits = res + 0x110, res + 0x118, res + 0x120
    hc_flush_scoped_space, hc_flush_scoped_list, hc_flush_ext_list = res + 0x128, res + 0x130, res + 0x138

    def rdmsr(idx): return f'mov ecx, {idx:#x}\nrdmsr\nshl rdx, 32\nor rax, rdx'
    def wrmsr(idx, val): return f'mov ecx, {idx:#x}\nmov rax, {val:#x}\nmov rdx, rax\nshr rdx, 32\nwrmsr'
    def rdtsc_to(dst): return f'rdtsc\nshl rdx, 32\nor rax, rdx\nmov [{dst:#x}], rax'
    def set_idt(table, vec, label):
        return f"""lea rax, [rel {label}]
    mov rbx, {table + vec * 16:#x}
    mov word [rbx], ax
    mov word [rbx+2], 0x08
    mov word [rbx+4], 0x8e00
    shr rax, 16
    mov word [rbx+6], ax
    shr rax, 16
    mov dword [rbx+8], eax"""

    cpu0 = f"""
    {set_idt(idt, 13, 'gp_handler')}
    {set_idt(idt, 0x60, 'stimer_handler')}
    mov word [{idt + 0x900:#x}], 0xfff
    mov qword [{idt + 0x902:#x}], {idt:#x}
    lidt [{idt + 0x900:#x}]
    {rdmsr(0x40000002)}
    mov [{c0_vp:#x}], rax
    {rdmsr(0x40000022)}
    mov [{c0_tfrq:#x}], rax
    {rdmsr(0x40000023)}
    mov [{c0_afrq:#x}], rax
    mov dword [{hc:#x}], 0x000077b8
    mov word [{hc + 4:#x}], 0xc300
    mov rax, {hc:#x}
    call rax
    mov [{hc_call_pre:#x}], rax
    {wrmsr(0x40000001, hc | 1)}
    {rdmsr(0x40000001)}
    mov [{hc_guest_zero:#x}], rax
    mov rax, {hc:#x}
    call rax
    mov [{hc_call_zero:#x}], rax
    {wrmsr(0x40000000, 0x0100000000000000)}
    {wrmsr(0x40000001, hc | 1)}
    {rdmsr(0x40000001)}
    mov [{hc_after:#x}], rax
    mov rcx, 0x11112222
    mov rdx, 0x33334444
    mov r8, 0x55556666
    mov rax, {hc:#x}
    call rax
    mov [{hc_res:#x}], rax
    mov [{rc_rcx:#x}], rcx
    mov [{rc_rdx:#x}], rdx
    mov [{rc_r8:#x}], r8
    {wrmsr(0x40000021, tsc_page | 1)}
    mov eax, [{tsc_page:#x}]
    mov [{c0_seq:#x}], rax
    mov rax, [{tsc_page + 8:#x}]
    mov [{c0_scale:#x}], rax
    mov rax, [{tsc_page + 16:#x}]
    mov [{c0_off:#x}], rax
    {rdtsc_to(c0_t0)}
    {rdmsr(0x40000020)}
    mov [{c0_ref:#x}], rax
    {rdtsc_to(c0_t1)}
    {wrmsr(0x40000000, 0)}
    {rdmsr(0x40000001)}
    mov [{hc_after_zero:#x}], rax
    xor r14d, r14d
    {wrmsr(0x40000002, 0)}
    {wrmsr(0x40000020, 0)}
    {wrmsr(0x40000022, 0)}
    {wrmsr(0x40000023, 0)}
    {wrmsr(0x40000001, 0x800000000001)}
    {rdmsr(0x400000ff)}
    mov [{c0_gp:#x}], r14
    {wrmsr(0x40000000, 0x0200000000000000)}
    mov qword [{flag:#x}], 1
    {wrmsr(0x40000001, hc | 1)}
    mov ecx, 0x1b
    rdmsr
    or eax, 0xc00
    wrmsr
    {wrmsr(0x80f, 0x1ff)}
    {wrmsr(0x808, 0)}
    sti
    {wrmsr(0x400000b0, (1 << 12) | (0x60 << 4) | (1 << 3))}
    {wrmsr(0x400000b1, 1)}
.wait_stimer:
    pause
    cmp qword [{stimer_hits:#x}], 1
    jb .wait_stimer
    {wrmsr(0x400000b0, 0)}
    cli
    mov rcx, 0x10008
    mov rdx, 100
    mov rax, {hc:#x}
    call rax
    mov [{hc_spin:#x}], rax
    mov qword [{flush_in:#x}], 0
    mov qword [{flush_in + 8:#x}], 7
    mov qword [{flush_in + 16:#x}], 3
    mov qword [{flush_in + 24:#x}], {res:#x}
    mov rcx, 0x0002
    mov rdx, {flush_in:#x}
    mov rax, {hc:#x}
    call rax
    mov [{hc_flush_space:#x}], rax
    mov rcx, {((1 << 32) | 0x0003):#x}
    mov rdx, {flush_in:#x}
    mov rax, {hc:#x}
    call rax
    mov [{hc_flush_list:#x}], rax
    mov rax, cr3
    mov [{flush_in:#x}], rax
    mov qword [{flush_in + 8:#x}], 4
    mov qword [{flush_in + 16:#x}], 3
    mov qword [{flush_in + 24:#x}], {res:#x}
    mov qword [{flush_in + 32:#x}], {tsc_page:#x}
    mov qword [{flush_in + 40:#x}], {idt:#x}
    mov rcx, 0x0002
    mov rdx, {flush_in:#x}
    mov rax, {hc:#x}
    call rax
    mov [{hc_flush_scoped_space:#x}], rax
    mov rcx, {((3 << 32) | 0x0003):#x}
    mov rdx, {flush_in:#x}
    mov rax, {hc:#x}
    call rax
    mov [{hc_flush_scoped_list:#x}], rax
    mov qword [{flush_in + 8:#x}], 12
    mov rcx, {((2 << 32) | 0x0003):#x}
    mov rdx, {flush_in:#x}
    mov rax, {hc:#x}
    call rax
    mov [{hc_flush_ext_list:#x}], rax
.wait_c1_ready:
    pause
    cmp qword [{flag:#x}], 2
    jb .wait_c1_ready
    mov rcx, 0x1000b
    mov rdx, 0x50
    mov r8, 2
    mov rax, {hc:#x}
    call rax
    mov [{hc_ipi1:#x}], rax
.wait_v50:
    pause
    cmp qword [{flag:#x}], 3
    jb .wait_v50
    mov rcx, 0x1000b
    mov rdx, 0x40
    mov r8, 2
    mov rax, {hc:#x}
    call rax
    mov [{hc_ipi2:#x}], rax
.wait_v40:
    pause
    cmp qword [{flag:#x}], 4
    jb .wait_v40
    jmp done
gp_handler:
    inc r14
    add qword [rsp+8], 2
    add rsp, 8
    iretq
stimer_handler:
    push rax
    push rcx
    push rdx
    inc qword [{stimer_hits:#x}]
    {wrmsr(0x80b, 0)}
    pop rdx
    pop rcx
    pop rax
    iretq
done:
    cmp r11, r11
"""
    cpu1 = f"""
.wait:
    pause
    cmp qword [{flag:#x}], 1
    jb .wait
    {rdmsr(0x40000002)}
    mov [{c1_vp:#x}], rax
    {rdmsr(0x40000000)}
    mov [{c1_gid:#x}], rax
    {rdmsr(0x40000021)}
    mov [{c1_rtsc:#x}], rax
    mov eax, [{tsc_page:#x}]
    mov [{c1_seq:#x}], rax
    {rdtsc_to(c1_t0)}
    {rdmsr(0x40000020)}
    mov [{c1_ref:#x}], rax
    {rdtsc_to(c1_t1)}
    {set_idt(idt1, 0x50, 'v50_handler')}
    {set_idt(idt1, 0x40, 'v40_handler')}
    mov word [{idt1 + 0x900:#x}], 0xfff
    mov qword [{idt1 + 0x902:#x}], {idt1:#x}
    lidt [{idt1 + 0x900:#x}]
    mov ecx, 0x1b
    rdmsr
    or eax, 0xc00
    wrmsr
    {wrmsr(0x80f, 0x1ff)}
    {wrmsr(0x808, 0)}
    {wrmsr(0x40000073, vp_assist | 1)}
    sti
    mov qword [{flag:#x}], 2
.wait_done:
    pause
    cmp qword [{flag:#x}], 4
    jb .wait_done
    cli
    jmp c1_done
v50_handler:
    push rax
    inc qword [{v50_hits:#x}]
    mov eax, [{vp_assist:#x}]
    mov [{v50_assist:#x}], rax
    lock and dword [{vp_assist:#x}], -2
    mov qword [{flag:#x}], 3
    pop rax
    iretq
v40_handler:
    push rax
    push rcx
    push rdx
    inc qword [{v40_hits:#x}]
    {wrmsr(0x80b, 0)}
    mov qword [{flag:#x}], 4
    pop rdx
    pop rcx
    pop rax
    iretq
c1_done:
    cmp r11, r11
"""
    c0_rip, c1_rip = programs.BODY0, programs.BODY0 + 0x2000
    prog = {
        'format': 'natemu-smp-v1',
        'name': 'hv_time@2',
        'ncpu': 2,
        'system': True,
        'bodies': [programs.body(c0_rip, cpu0), programs.body(c1_rip, cpu1), programs.body(hc, 'mov eax, 0x77\nret')],
        'cpus': [dict(programs.cpu(0, c0_rip), cpl=0), dict(programs.cpu(1, c1_rip), cpl=0)],
        'memory': [programs.zero(res, 0x8000), programs.zero(0x3e0000, 0x6000)],
    }

    def ref_time(tsc):
        return (tsc * 0x028f_5c28_f5c2_8f5d) >> 64

    def judge(data):
        u64 = lambda addr: int.from_bytes(data[addr - res:addr - res + 8], 'little')
        want = [
            ('cpu0 VP_INDEX', c0_vp, 0),
            ('cpu0 TSC_FREQUENCY', c0_tfrq, 1_000_000_000),
            ('cpu0 APIC_FREQUENCY', c0_afrq, 24_000_000),
            ('pre-enable hypercall', hc_call_pre, 0x77),
            ('HYPERCALL with GUEST_OS_ID=0 clears bit 0', hc_guest_zero, hc),
            ('hypercall page preserved when GUEST_OS_ID=0', hc_call_zero, 0x77),
            ('HYPERCALL enabled', hc_after, hc | 1),
            ('hypercall stub return', hc_res, 2),
            ('hypercall preserves rcx', rc_rcx, 0x11112222),
            ('hypercall preserves rdx', rc_rdx, 0x33334444),
            ('hypercall preserves r8', rc_r8, 0x55556666),
            ('GUEST_OS_ID=0 disables HYPERCALL bit 0', hc_after_zero, hc),
            ('#GP count', c0_gp, 6),
            ('TSC page sequence', c0_seq, 2),
            ('TSC page scale', c0_scale, 0x028f_5c28_f5c2_8f5d),
            ('TSC page offset', c0_off, 0),
            ('cpu1 VP_INDEX', c1_vp, 1),
            ('cpu1 GUEST_OS_ID', c1_gid, 0x0200000000000000),
            ('cpu1 REFERENCE_TSC', c1_rtsc, tsc_page | 1),
            ('cpu1 TSC page sequence', c1_seq, 2),
            ('HvCallNotifyLongSpinWait', hc_spin, 0),
            ('HvCallFlushVirtualAddressSpace', hc_flush_space, 0),
            ('HvCallFlushVirtualAddressList', hc_flush_list, 1 << 32),
            ('HvCallFlushVirtualAddressSpace scoped', hc_flush_scoped_space, 0),
            ('HvCallFlushVirtualAddressList scoped multi', hc_flush_scoped_list, 3 << 32),
            ('HvCallFlushVirtualAddressList extended', hc_flush_ext_list, 2 << 32),
            ('HvCallSendIpi 0x50', hc_ipi1, 0),
            ('HvCallSendIpi 0x40', hc_ipi2, 0),
            ('STIMER0 direct mode hits', stimer_hits, 1),
            ('v50 observed apic_assist bit 0', v50_assist, 1),
            ('v50 handler hits', v50_hits, 1),
            ('v40 handler hits after Lazy EOI', v40_hits, 1),
        ]
        diffs = [f'{label}: {u64(addr):#x} != {exp:#x}' for label, addr, exp in want if u64(addr) != exp]
        for label, a0, ar, a1 in (('cpu0 ref_time', c0_t0, c0_ref, c0_t1), ('cpu1 ref_time', c1_t0, c1_ref, c1_t1)):
            r0, rm, r1 = ref_time(u64(a0)), u64(ar), ref_time(u64(a1))
            if not (r0 <= rm <= r1):
                diffs.append(f'{label}: ref(t0)={r0:#x}, msr={rm:#x}, ref(t1)={r1:#x}')
        return diffs

    return prog, judge


DLV_EVENTS = [3, 0x21, 3, 6, 14, 14, 13, 0]      # programs.DLV_BODY's events, in order


def delivery_log_problems(prog, state):
    """X1a: each CPU's log of `dlv-handlers` (programs.DLV_BODY) in `state` (smp.parse_dump's shape) against
    delivery_model: the vectors in order, and each frame (RIP, CS, RFLAGS under the logged mask, RSP, SS), error code and
    frame address as the model delivers that event at the logged RIP (less the INT's length), RSP and RFLAGS."""
    import delivery_check
    memory = {r['addr']: bytes(r['data']) for r in state['memory']}
    problems = []
    for i, at in enumerate(prog['params']['delivery']):
        log = next(data[at - a:] for a, data in memory.items() if a <= at < a + len(data))
        entries = [[int.from_bytes(log[k + 8 * j:k + 8 * j + 8], 'little') for j in range(9)] for k in range(0, 0x50 * len(DLV_EVENTS), 0x50)]
        if [e[0] for e in entries] != DLV_EVENTS:
            problems.append(f'cpu{i} vectors {[hex(e[0]) for e in entries]} != {[hex(v) for v in DLV_EVENTS]}'); continue
        for k, (vector, error, rip, cs, rflags, rsp, ss, base, cr2) in enumerate(entries):
            length = {3: 1, 0x21: 2}.get(vector)
            frame, slot = delivery_check.model_frame(vector, error, cr2, rip - (length or 0), rsp, rflags, length)
            frame[2] &= 0x10cd5
            if [rip, cs, rflags, rsp, ss, error if vector in (13, 14) else 0] != frame or base != slot:
                problems.append(f'cpu{i} event {k} (vector {vector:#x}): logged {[hex(x) for x in (rip, cs, rflags, rsp, ss, error, base)]}, '
                                f'model {[hex(x) for x in frame + [slot]]}')
    return problems


# ---- X1a: faults during delivery, #DF and shutdown, gate checks (delivery_model only: QEMU resets on a triple fault) --------
DLV_CODE, DLV_IDT, DLV_PTR, DLV_BAD_STACK = 0x40_0000, 0x60_0000, 0x60_1000, 0x7f_0000
DLV_ABSENT = 0x7e_0000                            # a page no description maps (X1c)
DLV_GDT, DLV_TSS = 0x60_2000, 0x60_3000          # a case's own GDT and TSS (`own`), loaded at CPL 0 before its IDT


def delivery_cases():
    """[name, cpl, code text, {vector: (type, dpl, present, ist[, CS selector])}, rsp, own]: a CPL 0 or 3 program in the
    driver's space that loads its own IDT (at CPL 0), whose gates lead to the driver's logging handlers (the last delivery
    ends the run and is reported), then raises one event; with `own` = (TSS limit, IST1, extra GDT entries {selector:
    descriptor}) it first loads its own GDT (0x08 code64 DPL 0, 0x10 data and 0x28 code32 as the driver's, the TSS at 0x30,
    the extras from 0x40)
    and TR. Gates not listed are zero (#GP for their type)."""
    import models.delivery_model as dm
    ok, ist1 = (0xE, 0, True, 0), (0xE, 0, True, 1)
    return [
        # #UD (benign) whose frame push faults: the #PF is delivered serially; its push faults: #DF on IST 1.
        ('ud-pf-df', 0, 'ud2', {6: ok, 14: ok, 8: ist1}, DLV_BAD_STACK, None),
        # The same with #DF on the bad stack too: a fault while delivering #DF, shutdown.
        ('ud-pf-df-shutdown', 0, 'ud2', {6: ok, 14: ok, 8: ok}, DLV_BAD_STACK, None),
        # #GP (contributory) whose push faults (#PF, page after contributory: serial), then #PF's push: #DF.
        ('gp-pf-df', 0, 'mov rax, 0x8000000000000000\nmov rbx, [rax]', {13: ok, 14: ok, 8: ist1}, DLV_BAD_STACK, None),
        # #GP's gate not present: #NP(13 * 8 + 2 + EXT), contributory after contributory: #DF.
        ('gp-np-df', 0, 'mov rax, 0x8000000000000000\nmov rbx, [rax]', {13: (0xE, 0, False, 0), 8: ist1}, 0x50_0800, None),
        # Gate checks of a software interrupt (EXT = 0): a task gate, a gate not present, a DPL 0 gate from CPL 3, a trap
        # gate (IF kept), a 16-bit interrupt gate (#GP(0), A11), INT3 through a DPL 3 gate from CPL 3.
        ('int-task-gate', 0, 'int 0x40', {0x40: (0x5, 0, True, 0), 13: ist1}, 0x50_0800, None),
        ('int-not-present', 0, 'int 0x41', {0x41: (0xE, 0, False, 0), 11: ist1}, 0x50_0800, None),
        ('int-dpl-cpl3', 3, 'int 0x42', {0x42: (0xE, 0, True, 0), 13: ist1}, 0x50_0800, None),
        ('int-trap-gate', 0, 'int 0x43', {0x43: (0xF, 0, True, 0)}, 0x50_0808, None),
        ('int-16bit-gate', 0, 'int 0x40', {0x40: (0x6, 0, True, 0), 13: ist1}, 0x50_0800, None),
        ('int3-dpl3-cpl3', 3, 'int3', {3: (0xE, 3, True, 1)}, 0x50_0800, None),
        ('into-ud', 0, '.byte 0xce', {6: ist1}, 0x50_0800, None),
        # rdmsr_safe's probe (`K kernel/cpu/intel.c:528`): MSR_PLATFORM_INFO is not in the profile, #GP(0) (QEMU reads 0).
        ('rdmsr-safe-platform-info', 0, 'mov ecx, 0xce\nrdmsr', {13: ist1}, 0x50_0800, None),
        # CPL 3 -> 0 through a gate without IST: the stack is the TSS's RSP0.
        ('ud-cpl3-rsp0', 3, 'ud2', {6: ok}, 0x50_0800, None),
        # The target CS: a 32-bit code segment (#GP(vector * 8 + 2 + EXT), A11), not present (#NP(sel + EXT)).
        ('ud-cs-32bit', 0, 'ud2', {6: (0xE, 0, True, 0, 0x28), 13: ist1}, 0x50_0800, None),
        ('ud-cs-not-present', 0, 'ud2', {6: (0xE, 0, True, 0, 0x40), 11: (0xE, 0, True, 0)}, 0x50_0800,
         (0x67, DLV_BAD_STACK, {0x40: dm.segment(0, present=False)})),
        # The stack from the TSS: IST1 beyond the TSS limit (#TS(TR + EXT)), a non-canonical IST1 (#SS(EXT)).
        ('ud-ist-ts', 0, 'ud2', {6: ist1, 10: ok}, 0x50_0800, (0x23, 0x50_0800, {})),
        ('ud-ist-noncanonical', 0, 'ud2', {6: ist1, 12: ok}, 0x50_0800, (0x67, 0x8000_0000_0000_0000, {})),
        # A frame straddling two pages, the lower (second written) not present: #PF there (CR2 judged), on IST 1.
        ('ud-frame-straddle', 0, 'ud2', {6: ok, 14: ist1}, 0x50_0020, None),
    ] + double_fault_cases()


def double_fault_cases():
    """X1c: SDM Vol.3 Table 7-4 classes x Table 7-5 outcomes, as (name, cpl, text, gates, rsp, own, opts) for
    `delivery_cases`. A fault detected while delivering is always contributory (#GP, #NP, #TS, #SS from the gate, the
    target CS or the TSS) or a #PF (IDT, GDT, TSS or frame on a page not present); each row (benign: #UD, #NM, INT n, INT1,
    NMI, INTR; contributory: #DE, #GP, #NP, #TS, #SS; page: #PF; #DF) meets each of them once. `opts`: 'event' (the
    model's event when the text's last instruction is not it), 'hook' ('nmi' or a vector: the driver posts it at the
    text's first `nop`, taken at the boundary after it, the last line), 'idt' ((base, limit) of the loaded IDT), 'svr'.
    `own` may add the TSS's RSP0 and its base (a page not present: LTR reads only the descriptor). Only the last
    delivery is visible (vector, frame, handler RSP, CR2), so where the second fault's own gate could deliver it, that
    gate is live: serial handling instead of #DF (or #DF instead of serial) ends at another handler."""
    ok, ist1 = (0xE, 0, True, 0), (0xE, 0, True, 1)
    task, absent = (0x5, 0, True, 0), (0xE, 0, False, 0)
    gp, pf, de = 'mov rax, 0x8000000000000000\nmov rbx, [rax]', f'mov rbx, [{DLV_ABSENT:#x}]', 'div rcx'                     # RCX = 0 from the start (no flag change before it)
    short, noncanonical = (0x23, 0x50_0800, {}), (0x67, 0x8000_0000_0000_0000, {})
    pf_event = {'kind': 'exception', 'vector': 14, 'error': 0, 'cr2': DLV_ABSENT}
    de_event = {'kind': 'exception', 'vector': 0}
    nm, nm_event = 'mov rax, cr0\nlea rax, [rax + 8]\nmov cr0, rax\nfninit', {'kind': 'exception', 'vector': 7}   # CR0.TS (LEA: no flag change)
    hook = 'nop\nnop'
    return [
        # Contributory first: a contributory fault while delivering it is #DF; a #PF is delivered serially.
        ('de-gp-df', 0, de, {0: task, 13: ok, 8: ist1}, 0x50_0800, None, {'event': de_event}),
        ('de-pf-pf-df', 0, de, {0: ok, 14: ok, 8: ist1}, DLV_BAD_STACK, None, {'event': de_event}),
        # Contributory then page, serial, seen alone: the #PF on IST 1 (a good stack) is delivered; #DF instead would take
        # gate 8 on the bad stack and end in a shutdown.
        ('de-pf', 0, de, {0: ok, 14: ist1, 8: ok}, DLV_BAD_STACK, None, {'event': de_event}),
        ('gp-pf', 0, gp, {13: ok, 14: ist1, 8: ok}, DLV_BAD_STACK, None),
        ('gp-gp-df', 0, gp, {13: task, 8: ist1}, 0x50_0800, None),
        ('gp-ts-df', 0, gp, {13: ist1, 10: ok, 8: ok}, 0x50_0800, short),
        ('gp-ss-df', 0, gp, {13: ist1, 12: ok, 8: ok}, 0x50_0800, noncanonical),
        ('int-np-gp-df', 0, 'int 0x41', {0x41: absent, 11: task, 13: ok, 8: ist1}, 0x50_0800, None),
        ('ud-ts-ts-df', 0, 'ud2', {6: ist1, 10: ist1, 8: ok}, 0x50_0800, short),
        ('ud-ss-ss-df', 0, 'ud2', {6: ist1, 12: ist1, 8: ok}, 0x50_0800, noncanonical),
        # Page fault first: a contributory fault or a #PF while delivering it is #DF.
        ('pf-gp-df', 0, pf, {14: task, 13: ok, 8: ist1}, 0x50_0800, None, {'event': pf_event}),
        ('pf-np-df', 0, pf, {14: absent, 11: ok, 8: ist1}, 0x50_0800, None, {'event': pf_event}),
        ('pf-ts-df', 0, pf, {14: ist1, 10: ok, 8: ok}, 0x50_0800, short, {'event': pf_event}),
        ('pf-ss-df', 0, pf, {14: ist1, 12: ok, 8: ok}, 0x50_0800, noncanonical, {'event': pf_event}),
        ('pf-pf-df', 0, pf, {14: ok, 8: ist1}, DLV_BAD_STACK, None, {'event': pf_event}),
        # #DF first: a contributory fault or a #PF while delivering it is a shutdown (triple fault).
        ('df-gp-shutdown', 0, gp, {13: absent, 8: task}, 0x50_0800, None),
        ('df-np-shutdown', 0, gp, {13: task, 8: absent}, 0x50_0800, None),
        ('df-ts-shutdown', 0, gp, {13: absent, 8: ist1}, 0x50_0800, short),
        ('df-ss-shutdown', 0, gp, {13: absent, 8: ist1}, 0x50_0800, noncanonical),
        ('df-pf-shutdown', 0, de, {0: ok, 14: ok, 8: ok}, DLV_BAD_STACK, None, {'event': de_event}),
        # Benign first (INT1, NMI, INTR, #NM; #UD and INT n above): delivered serially.
        ('int1-gp', 0, '.byte 0xf1', {1: task, 13: ist1}, 0x50_0800, None, {'event': {'kind': 'int1', 'length': 1}}),
        ('nmi-gp', 0, hook, {2: task, 13: ist1}, 0x50_0800, None, {'hook': 'nmi', 'event': {'kind': 'nmi'}}),
        ('intr-np', 0, hook, {0x30: absent, 11: ist1}, 0x50_0800, None,
         {'hook': 0x30, 'event': {'kind': 'intr', 'vector': 0x30}, 'svr': 0x1ff}),
        ('nmi-pf-pf-df', 0, hook, {2: ok, 14: ok, 8: ist1}, DLV_BAD_STACK, None, {'hook': 'nmi', 'event': {'kind': 'nmi'}}),
        ('nm-gp', 0, nm, {7: task, 13: ist1}, 0x50_0800, None, {'event': nm_event}),
        ('nm-pf-pf-df', 0, nm, {7: ok, 14: ok, 8: ist1}, DLV_BAD_STACK, None, {'event': nm_event}),
        # The IDT, GDT and TSS themselves: an IDT limit below every gate (#UD -> #GP -> #DF -> shutdown), an IDT on a page
        # not present (#PF at each gate read), a TSS on a page not present (the IST read faults), a gate's CS beyond the
        # GDT limit (#GP(selector + EXT)), RSP0 on a page not present from CPL 3 (the frame's push faults at CPL 0:
        # #PF(W), CR2 its slot; the #PF's own push faults: #DF on IST 1, frame of the CPL 3 context).
        ('idt-limit-shutdown', 0, 'ud2', {6: ok, 13: ok, 8: ist1}, 0x50_0800, None, {'idt': (DLV_IDT, 0x5f)}),
        ('idt-absent-shutdown', 0, 'ud2', {}, 0x50_0800, None, {'idt': (DLV_ABSENT, 0xfff)}),
        ('tss-absent-pf', 0, 'ud2', {6: ist1, 14: ok}, 0x50_0800, (0x67, 0x50_0800, {}, 0x50_0800, DLV_ABSENT)),
        ('gdt-limit-gp', 0, 'ud2', {6: (0xE, 0, True, 0, 0x80), 13: ist1}, 0x50_0800, (0x67, 0x50_0800, {})),
        ('cpl3-rsp0-pf-pf-df', 3, 'ud2', {6: ok, 14: ok, 8: ist1}, 0x50_0800, (0x67, 0x50_0800, {}, DLV_BAD_STACK)),
        # RSP0 from CPL 3 non-canonical (#SS(EXT), on IST 1), and beyond the TSS limit (#TS(TR + EXT)) for every gate, #DF's
        # included: #UD -> #TS -> #TS -> #DF -> #TS, a shutdown.
        ('cpl3-rsp0-ss', 3, 'ud2', {6: ok, 12: ist1}, 0x50_0800, (0x67, 0x50_0800, {}, 0x8000_0000_0000_0000)),
        ('cpl3-rsp0-ts-shutdown', 3, 'ud2', {6: ok, 10: ok, 8: ok}, 0x50_0800, (0x0a, 0x50_0800, {})),
    ]


def delivery_own(own):
    """A case's own GDT image and TSS image (`delivery_cases`): own = (TSS limit, IST1, extra GDT entries[, RSP0[, TSS
    base]])."""
    import models.delivery_model as dm
    limit, ist1, extra = own[:3]
    rsp0, tss = (tuple(own[3:]) + (0x50_0800, DLV_TSS)[len(own) - 3:])[:2]
    entries = {0x08: dm.segment(0), 0x10: dm.segment(0, code=False), 0x28: dm.segment(0, l=0, d=1), **extra}
    gdt = bytearray(0x48)                         # the TSS's 16 bytes at 0x30, extras from 0x40
    for sel, d in entries.items():
        gdt[sel:sel + 8] = d.to_bytes(8, 'little')
    gdt[0x30:0x40] = (limit | (tss & 0xff_ffff) << 16 | 0x89 << 40 | (tss >> 24 & 0xff) << 56).to_bytes(8, 'little') + (tss >> 32).to_bytes(8, 'little')
    return bytes(gdt), dm.tss(rsp=(rsp0, 0, 0), ist=(ist1,) + (0,) * 6), tss


def delivery_description(cpl, text, gates, rsp, own, opts={}):
    import delivery_check as dc
    idt = bytearray(16 * 0x44)
    for v, g in gates.items():
        gtype, dpl, present, ist = g[:4]
        idt[16 * v:16 * v + 16] = dm_gate(dc.LOG_BASE + 0x2000 + 16 * v, gtype, dpl, present, ist, g[4] if len(g) > 4 else 0x08)
    idt_base, idt_limit = opts.get('idt', (DLV_IDT, len(idt) - 1))
    ptr = idt_limit.to_bytes(2, 'little') + idt_base.to_bytes(8, 'little')
    setup = f'lgdt [{DLV_PTR + 0x10:#x}]\nmov ax, 0x30\nltr ax\n' if own else ''
    head = ref.assemble(setup + f'lidt [{DLV_PTR:#x}]') + (b'\x90' if cpl == 3 else b'')   # CPL 3: a switch (a nop) after it
    code = head + ref.assemble(text)
    gpr = ['0'] * 16
    gpr[4] = f'{rsp:#x}'
    lines = [f'rip {DLV_CODE:#x}', 'cpl 0', 'gpr ' + ' '.join(gpr), f'code {code.hex()}', f'memory {DLV_IDT:#x} {bytes(idt).hex()}',
             f'memory {DLV_PTR:#x} {(ptr + bytes(6) + (0x47).to_bytes(2, "little") + DLV_GDT.to_bytes(8, "little")).hex()}',
             'region 0x500000 0x1000']
    if own:
        gdt, tss, _ = delivery_own(own)
        lines += [f'memory {DLV_GDT:#x} {gdt.hex()}', f'memory {DLV_TSS:#x} {tss.hex()}']
    if cpl == 3:
        lines.append(f'switch {DLV_CODE + len(head) - 1:#x} 3')
    at = DLV_CODE + len(code) - len(ref.assemble(text.split('\n')[-1]))
    if 'hook' in opts:                            # posted at the text's first nop (at - 1), taken at `at`
        lines.append(f'nmi {at - 1:#x}' if opts['hook'] == 'nmi' else f"post {at - 1:#x} {opts['hook']:#x}")
    if 'svr' in opts:
        lines.append(f"svr {opts['svr']:#x}")
    return '\n'.join(lines) + '\n', at, idt


def dm_gate(offset, gtype, dpl, present, ist, selector=0x08):
    from models import delivery_model as dm
    return dm.gate(offset, selector, dpl=dpl, gtype=gtype, ist=ist, present=present)


def cmd_delivery(a, host, runtime):
    """X1a: nested faults, #DF and shutdown, gate, CS and TSS-stack checks, natemu against delivery_model (events, the
    delivered frame on the handler's stack, its RSP and CPL, CR2 (the model's, or any it permits), or the shutdown record),
    at block sizes default and 1."""
    import delivery_check as dc
    from models import delivery_model as dm
    failures, report = [], []
    for name, cpl, text, gates, rsp, own, *more in delivery_cases():
        opts = more[0] if more else {}
        desc, at, idt = delivery_description(cpl, text, gates, rsp, own, opts)
        s = dc._state(dc.LOG_BASE, 0, cpl, at, rsp, 0x202)
        s['idtr'] = opts.get('idt', (DLV_IDT, len(idt) - 1))
        s['memory'][DLV_IDT >> 12] = dm.page(); dm.place(s['memory'], DLV_IDT, bytes(idt))
        s['memory'][0x500] = dm.page(user=True)
        if own:
            gdt, tss, tss_base = delivery_own(own)
            for addr, data in ((DLV_GDT, gdt), (DLV_TSS, tss)):
                s['memory'][addr >> 12] = dm.page(); dm.place(s['memory'], addr, data)
            s['gdtr'], s['tr'] = (DLV_GDT, 0x47), (0x30, tss_base, own[0])
        insn = ref.assemble(text.split('\n')[-1])
        event = opts.get('event') or {'int3': {'kind': 'int3', 'length': 1}, '.byte 0xce': {'kind': 'into', 'length': 1}, 'ud2': {'kind': 'exception', 'vector': 6}}.get(
            text, {'kind': 'int', 'vector': insn[1], 'length': 2} if insn[0] == 0xcd else {'kind': 'exception', 'vector': 13, 'error': 0})
        want = dm.deliver(s, event)
        cr2s = want['undefined']['state'].get('cr2', {want['state']['cr2']})
        for limit in ([], [1]):
            rc, out, err = driver(host, runtime, a.fexc, desc, a.out / 'work' / f"{name}{'-1' if limit else ''}", limit, launch=a.launch)
            diffs = [f'driver exit {rc}: {err.strip()[-300:]}'] if rc else []
            if not rc and want['outcome'] == 'shutdown':
                v, e = want['events'][-1]
                f = [int(x, 16) for x in out['fault']]
                if out['stop'] != 'shutdown' or [f[0], f[2], f[3]] != [v, e, at] or f[1] not in cr2s:
                    diffs.append(f"want shutdown {want['events']} CR2 in {sorted(map(hex, cr2s))}, got {out['stop']} {out['fault']}")
            elif not rc:
                n, (v, e) = want['state'], want['events'][-1]
                frame = [dm.qword(n['memory'], n['rsp'] + 8 * k) for k in range(6 if e is not None else 5)]
                frame = frame[1:] + frame[:1] if e is not None else frame + [0]
                d = out.get('delivered') or {}
                got = [int(x, 16) for x in d.get('frame', [])]
                if out['stop'] != 'guest_fault' or d.get('vector') != v or got != frame or int(d['handler_rsp'], 16) != n['rsp'] \
                        or d['cpl'] != n['cpl'] or int(d['cr2'], 16) not in cr2s:
                    diffs.append(f"want {want['events']} frame {[hex(x) for x in frame]} at {n['rsp']:#x} CR2 in {sorted(map(hex, cr2s))}, got {out['stop']} {d}")
            failures += [f"{name}{' (max-block 1)' if limit else ''}: {x}" for x in diffs]
        report.append({'name': name, 'model': want['outcome'], 'events': want['events']})
        print(f"{name}: {'FAIL' if any(f.startswith(name + ':') or f.startswith(name + ' (') for f in failures) else 'ok'} {want['outcome']} {want['events']}", flush=True)
    for f in failures: print(f)
    write_results(a.out, [(r['name'], [f for f in failures if f.startswith(r['name'] + ':') or f.startswith(r['name'] + ' (')]) for r in report])
    (a.out / 'delivery.json').write_text(json.dumps({'report': report, 'failures': failures}, indent=1, default=str) + '\n')
    return len(failures)


def cpl3_cases():
    """(name, description, check(out) -> problems): CPUID and RDTSC/RDTSCP run at CPL3; with CR4.TSD both are #GP(0) at
    CPL3 (SDM Vol.2 RDTSC, RDTSCP); CR0.AM with RFLAGS.AC at CPL3 gives #AC(0) on a misaligned load (X2). One vCPU, the driver's user space; the CPL
    drops through a `switch` nop."""
    from models import cpu_profile as cp
    want = cp.load().cpuid(1)
    cpuid = 'mov eax, 1\nmov ecx, 7\ncpuid\nrdtsc\nmov r8, rax\nrdtscp\nmov r9, rcx\ncmp r11, r11'

    def ran(out):
        g = [smp.num(x) for x in out['gpr']]
        return [] if out['stop'] == 'reached' and g[3] == want[1] and g[9] == 0 else [f"{out['stop']} {out['reason']} rbx {g[3]:#x} r9 {g[9]:#x}"]
    cases = [('cpl3-cpuid-rdtsc', f"cpl 3\nrip 0x110000\ncode {ref.assemble(cpuid).hex()}\n", ran)]
    for name, insn in (('rdtsc', 'rdtsc'), ('rdtscp', 'rdtscp')):
        head = ref.assemble('mov rax, cr4\nbts rax, 2\nmov cr4, rax')
        code = head + b'\x90' + ref.assemble(insn)
        at = 0x110000 + len(head) + 1

        def gp(out, at=at):
            f = out.get('fault')
            return [] if out['stop'] == 'guest_fault' and [smp.num(x) for x in f] == [13, 0, 0, at] else [f"{out['stop']} {out['reason']} {f}"]
        cases.append((f'tsd-cpl3-{name}', f"cpl 0\nrip 0x110000\nswitch {0x110000 + len(head):#x} 3\ncode {code.hex()}\n", gp))
    # Alignment checking (CR0.AM, RFLAGS.AC, CPL 3): a misaligned access is #AC(0) (X2; before it, entering the state was
    # refused); AM and AC at CPL 0, or AM without AC at CPL 3, run.
    head = ref.assemble('mov rax, cr0\nbts rax, 18\nmov cr0, rax\nmov rbx, 1')
    tail = ref.assemble('mov rcx, [rip+1]\ncmp r11, r11')                # a misaligned load (no #AC without AC)
    code, at = head + b'\x90' + tail, 0x110000 + len(head)

    # X2 builds #AC: the misaligned load at CPL 3 is #AC(0) (the state before it: RBX = 1).
    def refused(out):
        f = out.get('fault')
        return [] if out['stop'] == 'guest_fault' and [smp.num(x) for x in f] == [17, 0, 0, at + 1] and smp.num(out['gpr'][3]) == 1 \
            else [f"{out['stop']} {out['reason']} at {out['rip']} {f}"]

    def runs(out):
        return [] if out['stop'] == 'reached' else [f"{out['stop']} {out['reason']} at {out['rip']}"]
    for name, rflags, check in (('am-ac-cpl3', 0x40000, refused), ('am-cpl3', 0, runs)):
        cases.append((name, f"cpl 0\nrflags {rflags:#x}\nrip 0x110000\nswitch {at:#x} 3\ncode {code.hex()}\n", check))
    return cases


# ---- X2: events (interrupt eligibility, shadows, POPF, IRETQ, HLT, NMI) ---------------------------------------------------
QEMU_EVENTS_RF = ('QEMU pushes RF = 1 in the frame of every external interrupt and NMI; the SDM (and delivery_model) push '
                  'the current RF (1 only between REP iterations): QEMU frames are judged without RF')
# Event programs whose QEMU log departs from delivery_model (natemu is judged by the model alone; QEMU must still depart).
QEMU_EVENTS_DIFFER = {'ev-movss-db-nops': 'QEMU takes the data breakpoint of a MOV SS load right after the MOV SS; SDM Vol.3 7.8.3, '
                                          '18.3.1.2: the shadow holds it until after the next instruction'}


def event_logs(prog, cpus_memory):
    """Per CPU, its log entries (from each CPU's captured memory {addr: bytes})."""
    import events
    return [events.log(m[events.LOG(i)]) for i, m in enumerate(cpus_memory)]


def x2_cases():
    """natemu-only X2 cases (name, description, check(out) -> problems), judged by the SDM rules the delivery and system
    models state: one vCPU on the driver's logging IDT (a delivered exception ends the run with its record)."""
    def fault(vector, at):
        def check(out):
            f = out.get('fault')
            return [] if out['stop'] == 'guest_fault' and [smp.num(x) for x in f] == [vector, 0, 0, at] else [f"{out['stop']} {out['reason']} {f}"]
        return check

    def reached(**want):
        def check(out):
            g = {r: smp.num(out['gpr'][smp.REGS.index(r)]) for r in want}
            ok = out['stop'] == 'reached' and g == want
            return [] if ok else [f"{out['stop']} {out['reason']} at {out['rip']} {({k: hex(v) for k, v in g.items()})}"]
        return check

    def halted(at):
        def check(out):
            ok = out['stop'] == 'resident' and out['reason'].startswith('halted') and smp.num(out['rip']) == at
            return [] if ok else [f"{out['stop']} {out['reason']} at {out['rip']} (want halted at {at:#x})"]
        return check

    def refused(reason):
        def check(out):
            return [] if out['stop'] == 'resident' and out['reason'].startswith(reason) else [f"{out['stop']} {out['reason']} at {out['rip']}"]
        return check
    cases, base = [], 0x110000
    stack = 'region 0x200000 0x1000\ngpr ' + ' '.join(['0'] * 4 + ['0x201000'] + ['0'] * 11) + '\n'
    # CLI/STI at CPL 3 with IOPL < 3: #GP(0) (no VME/PVI); with IOPL = 3 they run; HLT at CPL 3: #GP(0).
    for insn in ('cli', 'sti', 'hlt'):
        for iopl in (0, 3):
            code = ref.assemble(f'nop\n{insn}\nmov rbx, 1\ncmp r11, r11')
            check = reached(rbx=1) if iopl == 3 and insn != 'hlt' else fault(13, base + 1)
            cases.append((f'x2-{insn}-cpl3-iopl{iopl}', f'cpl 3\nrflags {iopl << 12:#x}\nrip {base:#x}\ncode {code.hex()}\n', check))
    # POPF at CPL 3, IOPL 0: IF and IOPL unchanged, the other flags written (AC, ID, DF, arithmetic); at IOPL 3, IF written.
    popf = 'push {v:#x}\npopfq\npushfq\npop rbx\ncmp r11, r11'
    for iopl, v, want in ((0, 0x243cd5 & ~0x200, 0x240cd7 | 0x200), (0, 0x3000, 0x202), (3, 0x3000, 0x3002)):
        code = ref.assemble(popf.format(v=v))
        cases.append((f'x2-popf-cpl3-iopl{iopl}-{v:#x}', f'cpl 3\nrflags {iopl << 12:#x}\nrip {base:#x}\n{stack}code {code.hex()}\n', reached(rbx=want)))
    # POPF at CPL 0 writes IOPL and IF; RF, VM, VIF, VIP stay; a 16-bit POPF writes only bits 15:0.
    for v, size, want in ((0x1f3eff, 8, 0x43ed7), (0x1f3eff, 2, 0x3ed7)):
        # push imm32 (sign-extended) + popfq, or push imm16 (66 68 iw) + popfw (66 9d)
        pop = b'\x68' + v.to_bytes(4, 'little') + b'\x9d' if size == 8 else b'\x66\x68' + (v & 0xffff).to_bytes(2, 'little') + b'\x66\x9d'
        code = pop + ref.assemble('pushfq\npop rbx\ncli\ncmp r11, r11')
        cases.append((f'x2-popf{size * 8}-cpl0', f'cpl 0\nrip {base:#x}\n{stack}code {code.hex()}\n', reached(rbx=want)))
    # POPF setting TF (S4): the trap follows the next instruction (#DB, RIP after the NOP). LOCK CLI: #UD.
    popf_tf = ref.assemble('push 0x102\npopfq\nnop\nnop')
    cases.append(('x2-popf-tf', f'cpl 0\nrip {base:#x}\n{stack}code {popf_tf.hex()}\n', fault(1, base + 7)))
    # Perf chunk 15: at CPL 0, PUSHFQ reads the IF an inline CLI or STI just wrote (one block).
    flags = ref.assemble('nop\ncli\npushfq\npop rbx\nnop\nsti\npushfq\npop rcx\ncli\ncmp r11, r11')
    cases.append(('x2-cli-sti-pushf-cpl0', f'cpl 0\nrflags 0x202\nrip {base:#x}\n{stack}code {flags.hex()}\n', reached(rbx=0x2, rcx=0x202)))
    # This historical fixed address is noncanonical and unmapped with the suite's distant alias override.
    # It must #GP before changing IF; run_frame_randomization.py separately tests the selected-page hole.
    va = 0xffff_4000_0000_13f9
    user, lab = ref.assemble(f'nop\nu: nop\nmov rax, {va:#x}\nalias: mov byte ptr [rax], 0\nxor eax, eax\ncpuid\npushfq\npop rbx\nh: nop\nnop\ncmp r11, r11', labels=True)

    def alias_gp(out):
        problems = fault(13, base + lab['alias'])(out)
        if not out.get('frame_intact'): problems.append('FEX frame changed')
        g = [smp.num(x) for x in out['gpr']]
        if (g[0], g[1], g[2], g[3], smp.num(out['rflags'])) != (va, 0, 0, 0, 0x202):
            problems.append(f"alias store changed state: GPR {g} RFLAGS {out['rflags']}")
        return problems
    cases.append(('x2-cpl3-if-byte', f"cpl 0\nrflags 0x202\nrip {base:#x}\nswitch {base + lab['u']:#x} 3\n{stack}svr 0x1ff\npost {base + lab['h']:#x} 0x40\n"
                  f"code {user.hex()}\n", alias_gp))
    lock_cli = bytes([0x90, 0xf0, 0xfa]) + ref.assemble('cmp r11, r11')
    cases.append(('x2-lock-cli', f'cpl 0\nrip {base:#x}\ncode {lock_cli.hex()}\n', fault(6, base + 1)))
    # HLT with no event that can wake it: IF = 0 and an interrupt pending (masked, model A10), or nothing pending. The
    # driver ends the run (`halted`) with RIP after the HLT.
    for name, text in (('masked', 'cli\nnop\nhlt\nnop'), ('idle', 'cli\nhlt\nnop')):
        code = ref.assemble(text + '\ncmp r11, r11')
        at = base + len(ref.assemble(text.rsplit('\n', 1)[0]))
        post = f'svr 0x1ff\npost {base + 1:#x} 0x40\n' if name == 'masked' else ''  # X3: an enabled APIC, so IF alone masks it
        cases.append((f'x2-hlt-{name}', f'cpl 0\nrip {base:#x}\n{post}code {code.hex()}\n', halted(at)))
    # Inline MOV CR8 (read/write, #GP on >=16, TPR unmasking a posted LAPIC interrupt via brk #16).
    cr8_rw = ('mov eax, 5\nmov cr8, rax\nmov r8, cr8\nmov r9d, 0xf\nmov cr8, r9\n'
              'mov rcx, cr8\nxor eax, eax\nmov cr8, rax\nmov rdx, cr8\ncmp r11, r11')
    cases.append(('x2-cr8-inline', f'cpl 0\nrip {base:#x}\ncode {ref.assemble(cr8_rw).hex()}\n', reached(r8=5, rcx=0xf, rdx=0)))
    cr8_gp, clab = ref.assemble('mov eax, 16\ngp: mov cr8, rax\ncmp r11, r11', labels=True)
    cases.append(('x2-cr8-gp', f'cpl 0\nrip {base:#x}\ncode {cr8_gp.hex()}\n', fault(13, base + clab['gp'])))
    cr8_unmask, ulab = ref.assemble(
        'mov eax, 5\nmov cr8, rax\nhook: nop\nmov eax, 4\nmov cr8, rax\n'
        'mov eax, 3\nmov cr8, rax\nafter: nop\ncmp r11, r11', labels=True)
    cases.append(('x2-cr8-unmask', f"cpl 0\nrflags 0x202\nrip {base:#x}\nsvr 0x1ff\npost {base + ulab['hook']:#x} 0x40\n"
                  f"code {cr8_unmask.hex()}\n", fault(0x40, base + ulab['after'])))
    cr8_if0, ilab = ref.assemble(
        'mov eax, 5\nmov cr8, rax\nhook: nop\nmov eax, 3\nmov cr8, rax\nmov rbx, cr8\ncmp r11, r11', labels=True)
    cases.append(('x2-cr8-unmask-if0', f"cpl 0\nif 0\nrip {base:#x}\nsvr 0x1ff\npost {base + ilab['hook']:#x} 0x40\n"
                  f"code {cr8_if0.hex()}\n", reached(rbx=3)))
    # Inline (V)LDMXCSR: sticky-flag changes inline, control-bit change via brk #15, reserved bit -> #GP(0).
    mx_vals = b''.join(v.to_bytes(4, 'little') for v in (0x1f85, 0x1f80, 0x5f80, 0x11f80)).hex()
    ldmx_code = ('mov ebx, 0x200000\nldmxcsr [rbx]\nstmxcsr [rbx+16]\nvldmxcsr [rbx+4]\nvstmxcsr [rbx+20]\n'
                 'ldmxcsr [rbx+8]\nvstmxcsr [rbx+24]\nmov eax, [rbx+16]\nmov ecx, [rbx+20]\nmov edx, [rbx+24]\ncmp r11, r11')
    cases.append(('x2-ldmxcsr-inline', f'cpl 0\nsse 1\nxcr0 7\nmxcsr 0x1f80\nrip {base:#x}\n'
                  f'region 0x200000 0x1000\nmemory 0x200000 {mx_vals}\ncode {ref.assemble(ldmx_code).hex()}\n',
                  reached(rax=0x1f85, rcx=0x1f80, rdx=0x5f80)))
    ldmx_gp, mlab = ref.assemble('mov ebx, 0x200000\ngp: ldmxcsr [rbx+12]\ncmp r11, r11', labels=True)
    cases.append(('x2-ldmxcsr-gp', f'cpl 0\nsse 1\nxcr0 7\nmxcsr 0x1f80\nrip {base:#x}\n'
                  f'region 0x200000 0x1000\nmemory 0x200000 {mx_vals}\ncode {ldmx_gp.hex()}\n',
                  fault(13, base + mlab['gp'])))
    cases += ac_cases(fault, reached, refused)
    return cases


def ac_cases(fault, reached, refused):
    """#AC (X2): CR0.AM set at CPL 0, RFLAGS.AC from the start, then a `switch` to CPL 3 and one access. Judged by the SDM
    (Vol.3 7.15 #AC, Table 7-7: a fault, error code 0, nothing written; only CPL 3 data accesses; the canonical check
    first). QEMU does not implement alignment checking, so it is no reference here. Where the SDM gives no order between #AC
    and #PF (a misaligned access to a page not present), natemu gives #AC (the access is checked before any walk)."""
    base, cases = 0x110000, []
    head = ref.assemble('mov rax, cr0\nbts rax, 18\nmov cr0, rax\nxor eax, eax')
    at = base + len(head) + 1
    regs = lambda rsp: 'gpr ' + ' '.join(['0', '0', '0', '0x200000', f'{rsp:#x}'] + ['0'] * 11)
    region = 'region 0x200000 0x2000\n'

    def case(name, body, check, rflags=0x40000, rsp=0x201800, am=True, extra=''):
        h = head if am else ref.assemble('xor eax, eax')
        code = h + b'\x90' + body + ref.assemble('cmp r11, r11')
        cases.append((f'x2-ac-{name}', f'cpl 0\nrflags {rflags:#x}\nrip {base:#x}\nswitch {base + len(h):#x} 3\n{region}{regs(rsp)}\n{extra}code {code.hex()}\n',
                      check))
    asm = ref.assemble
    for name, text in (('load8', 'mov rcx, [rbx+1]'), ('load4', 'mov ecx, [rbx+2]'), ('load2', 'mov cx, [rbx+3]'),
                       ('store8', 'mov [rbx+4], rbx'), ('store2', 'mov [rbx+1], bx'), ('rmw4', 'add [rbx+1], ecx'),
                       ('lock-xadd8', 'lock xadd [rbx+0xc], rcx'), ('xchg4', 'xchg [rbx+0xe], ecx'),
                       ('movsq', 'lea rsi, [rbx+0x100]\nlea rdi, [rbx+0x203]\nmov ecx, 4\nrep movsq'),
                       ('cross-page-store8', 'mov [rbx+0xffd], rbx'), ('cross-page-load4', 'mov ecx, [rbx+0x1ffe]'),
                       ('movsd8', 'movq xmm0, [rbx+4]'), ('movups4', 'movups xmm0, [rbx+4]')):
        insn = asm(text)
        last = len(asm(text.rsplit('\n', 1)[0])) if '\n' in text else 0
        case(name, insn, fault(17, at + last), extra='sse 1\n' if 'xmm' in text else '')
    # The canonical check first (#GP(0)); a page not present (natemu: #AC first); a push at a misaligned RSP; POPF (the
    # resident's explicit CPL 3 access) at a misaligned RSP.
    case('noncanonical', asm('mov rcx, 0x8000000000000001\nmov rdx, [rcx]'), fault(13, at + 10))
    case('not-present', asm('mov rcx, [rbx+0x3001]'), fault(17, at))
    case('push', asm('push rbx'), fault(17, at), rsp=0x201801)
    case('popf', asm('popfq'), fault(17, at), rsp=0x201804)
    # No #AC: aligned, bytes, AC cleared by POPF at CPL 3 (AC is writable there), AM clear, CPL 0 (no switch effect needed:
    # the access before the switch), an 8-byte aligned 16-byte MOVUPS (the SDM permits no #AC there: resident completion).
    case('aligned', asm('mov rcx, [rbx+8]\nmov [rbx+16], ecx\nmov dx, [rbx+2]\nmov al, [rbx+1]\nmov ebx, 1'), reached(rbx=1))
    case('popf-clears-ac', asm('push 0x202\npopfq\nmov rcx, [rbx+1]\nmov ebx, 1'), reached(rbx=1))
    case('am-clear', asm('mov rcx, [rbx+1]\nmov ebx, 1'), reached(rbx=1), am=False)
    case('movups8', asm('movups xmm0, [rbx+8]'), reached(), extra='sse 1\n')
    # BT/BTS/BTR/BTC on memory (fexc cuts them under alignment checking: FEX touches one byte): #AC(0) when the operand is
    # misaligned at its size (with a register bit offset, the unit it selects has EA's alignment), else they run (results
    # checked), with LOCK too; AM clear: no #AC.
    for name, text in (('bt4-odd', 'bt dword ptr [rbx+1], ecx'), ('bt2-odd', 'bt word ptr [rbx+1], cx'),
                       ('bts8-imm-4', 'bts qword ptr [rbx+4], 5'), ('btc4-reg-far', 'mov ecx, 0x1000\nbtc dword ptr [rbx+2], ecx'),
                       ('lock-btr4-odd', 'lock btr dword ptr [rbx+3], ecx')):
        last = len(asm(text.rsplit('\n', 1)[0])) if '\n' in text else 0
        case(name, asm(text), fault(17, at + last))
    bts = 'mov dword ptr [rbx+8], 0\nmov ecx, 37\nbts dword ptr [rbx+4], ecx\nlock btc word ptr [rbx+8], 6\nbt qword ptr [rbx+8], 7\nsetnc dl\nmov eax, [rbx+8]'
    case('bt-aligned', asm(bts + '\nmov ebx, 1'), reached(rax=0x60, rdx=1, rbx=1))
    case('bt-odd-am-clear', asm('bt dword ptr [rbx+1], ecx\nmov ebx, 1'), reached(rbx=1), am=False)
    # A null DS override (3e) on the BT form: decoded as without it (64-bit mode), misaligned #AC, aligned runs.
    case('bt-ds-odd', bytes.fromhex('3e0fa34b01'), fault(17, at))
    case('bt-ds-aligned', bytes.fromhex('3e0fa34b04') + asm('mov ebx, 1'), reached(rbx=1))
    # SYSRET (S3) returning to CPL 3 with AC from R11 and CR0.AM: it completes, and the next misaligned access is #AC(0).
    sysret, labels = asm('mov rax, cr0\nbts rax, 18\nmov cr0, rax\nmov ecx, 0xc0000080\nrdmsr\nor eax, 1\nwrmsr\n'
                         'mov ecx, 0xc0000081\nxor eax, eax\nmov edx, 0x00100000\nwrmsr\nlea rcx, [rip + user]\n'
                         'mov r11d, 0x40202\nsysretq\nuser:\nmov rdx, [rbx+1]\ncmp r11, r11', labels=True)
    cases.append(('x2-ac-after-sysret', f'cpl 0\nrip {base:#x}\n{region}{regs(0x201800)}\ncode {sysret.hex()}\n',
                  fault(17, base + labels['user'])))
    cpl0 = head + asm('mov rcx, [rbx+1]\nmov ebx, 1\ncmp r11, r11')
    cases.append(('x2-ac-cpl0', f'cpl 0\nrflags 0x40000\nrip {base:#x}\n{region}{regs(0x201800)}\ncode {cpl0.hex()}\n', reached(rbx=1)))
    return cases


def cmd_events(a, host, runtime):
    """X2: the event programs (tools/bench/smp/events.py) on QEMU and natemu at 1, 2 and 4 vCPUs and block sizes default
    and 1, every logged delivery judged by delivery_model; natemu-only cases (faults, refusals, HLT without a wake);
    stress: events posted at random times into the stress loop and the HLT loop at 1-4 vCPUs."""
    import events
    stub = smp.build_stub(a.out / 'qemu-build')
    failures, report = [], []
    names = [k for k in events.PROGRAMS if not a.programs or any(p in k for p in a.programs)]
    for name in names:
        for n in (1, 2, 4):
            prog = events.make(name, n)
            label = f'{name}@{n}'
            rc, err, dump, _ = smp.run_image(prog['qemu'], smp.build_image(prog['qemu'], stub), a.out / 'qemu' / label, 'multi', timeout=60)
            want = smp.parse_dump(prog['qemu'], dump) if rc == 1 else None
            entry = {'name': label, 'runs': []}
            if want is None:
                failures.append(f'{label}: QEMU run failed ({rc} {err})')
            else:
                qlogs = lambda w: [[(e[0], e[1], e[2], e[3] & ~events.RF, *e[4:]) for e in events.log(m['data'])] for m in w['memory'][:n]]
                entry['qemu'] = answers.derive(want, 'events.judge', lambda w: events.judge(prog, qlogs(w)))
                if name in QEMU_EVENTS_DIFFER:
                    entry['qemu_differs'], entry['qemu'] = (entry['qemu'], []) if entry['qemu'] else (None, [f'listed in QEMU_EVENTS_DIFFER but QEMU agrees'])
                failures += [f'{label}: QEMU vs delivery_model: {d}' for d in entry['qemu']]
            for limit in ([], [1]):
                text = events.description(prog['natemu'], prog['hooks'])
                rc, out, err = driver(host, runtime, a.fexc, text, a.out / 'work' / f"{label}{'-1' if limit else ''}", limit, launch=a.launch)
                if rc:
                    diffs = [f'driver exit {rc}: {err.strip()[-300:]}']
                else:
                    diffs = []
                    for v, c in enumerate(out['cpus']):
                        end = body_end(prog['natemu'], smp.num(prog['natemu']['cpus'][v]['rip']))
                        if c['stop'] != 'reached' or smp.num(c['rip']) != end:
                            diffs.append(f"cpu{v} stopped {c['stop']} {c['reason']} at {c['rip']} (end {end:#x})")
                        diffs += [f'cpu{v} ' + d for d in per_vcpu_checks(c)]
                    mems = [{smp.num(m['addr']): bytes.fromhex(m['data']) for m in c['memory']} for c in out['cpus']]
                    diffs += events.judge(prog, event_logs(prog, [mems[0]] * n))
                    if want is not None:
                        got = {'cpus': [{'gpr': [smp.num(x) for x in c['gpr']], 'rflags': smp.num(c['rflags']), 'fault': None} for c in out['cpus']], 'memory': []}
                        diffs += smp.compare(prog['qemu'], got, answers.view(want, 'registers', lambda w: {'cpus': w['cpus'], 'memory': []}))
                entry['runs'].append({'max_block': limit[0] if limit else None, 'diffs': diffs})
                failures += [f"{label}{' (max-block 1)' if limit else ''}: {d}" for d in diffs]
            bad = any(r['diffs'] for r in entry['runs']) or entry.get('qemu')
            print(f"{label}: {'FAIL' if bad else 'ok'}", *[d for r in entry['runs'] for d in r['diffs']][:6], sep='\n  ', flush=True)
            report.append(entry)
    for name, text, check in ([] if a.programs else x2_cases()):
        for limit in ([], [1]):
            rc, out, err = driver(host, runtime, a.fexc, text, a.out / 'work' / f"{name}{'-1' if limit else ''}", limit, timeout=60, launch=a.launch)
            problems = check(out) if rc == 0 else [f'driver exit {rc}: {err.strip()[-300:]}']
            print(f"{name}{' (max-block 1)' if limit else ''}: {'ok' if not problems else 'FAIL'} {problems}", flush=True)
            report.append({'name': name, 'max_block': limit, 'problems': problems})
            failures += [f'{name}: {p}' for p in problems]
    if not a.programs or 'stress' in a.programs:
        failures += events_stress(a, host, runtime, stub, report)
    print(QEMU_EVENTS_RF, *[f'{k}: {v}' for k, v in QEMU_EVENTS_DIFFER.items()], sep='\n')
    for f in failures: print(f)
    write_failure_results(a.out, report_names(report), failures)
    (a.out / 'events.json').write_text(json.dumps({'report': report, 'failures': failures, 'qemu_differs': [QEMU_EVENTS_RF, QEMU_EVENTS_DIFFER]}, indent=1, default=str) + '\n')
    return len(failures)


def events_stress(a, host, runtime, stub, report):
    """Random-time events (the driver's kickers post 0x40, 0x41, 0x50 or an NMI before each doorbell) into the stress loop
    (REP strings, shadows) and the HLT loop, at 1, 2 and 4 vCPUs and block sizes default and 1: every logged delivery
    judged (events.stress_check: all of them, and no event a shadow held taken late); the stress loop's registers and data equal QEMU's run without events; the HLT loop ends
    (all its HLTs woken) or is ended halted by the driver after the kicks (RIP after a HLT)."""
    import events
    failures = []
    kicks = a.kicks or 2000
    for name, iterations in (('stress', 400), ('window', 2_000_000), ('hlt', kicks // 2)):
        for n in (1, 2, 4):
            prog = events.stress(name, n, iterations)
            label = f'ev-{name}@{n}'
            want = None
            if name != 'hlt':
                rc, err, dump, _ = smp.run_image(prog['qemu'], smp.build_image(prog['qemu'], stub), a.out / 'qemu' / label, 'multi', timeout=120)
                want = smp.parse_dump(prog['qemu'], dump) if rc == 1 else None
                if want is None: failures.append(f'{label}: QEMU run failed ({rc} {err})')
            for limit in ([], [1]):
                extra = limit + [x for v in range(n) for x in ('--kick-vcpu', v)] + ['--kicks', kicks, '--kick-jitter-us', 30,
                                                                                     '--kick-events', '0x40,0x41,0x50,nmi']
                text = events.description(prog['natemu'], prog['hooks'])
                rc, out, err = driver(host, runtime, a.fexc, text, a.out / 'work' / f"{label}{'-1' if limit else ''}", extra, timeout=600, launch=a.launch)
                diffs, delivered, coverage = [], [], collections.Counter()
                if rc:
                    diffs.append(f'driver exit {rc}: {err.strip()[-300:]}')
                else:
                    labels = prog['labels']
                    for v, c in enumerate(out['cpus']):
                        end = body_end(prog['natemu'], smp.num(prog['natemu']['cpus'][v]['rip']))
                        stopped_ok = c['stop'] == 'reached' and smp.num(c['rip']) == end
                        if name == 'hlt' and c['stop'] == 'resident' and c['reason'].startswith('halted'):
                            stopped_ok = smp.num(c['rip']) == labels[v]['after_hlt']
                        if not stopped_ok: diffs.append(f"cpu{v} stopped {c['stop']} {c['reason']} at {c['rip']}")
                        diffs += [f'cpu{v} ' + d for d in per_vcpu_checks(c) + kick_checks(c)]
                        mem = {smp.num(m['addr']): bytes.fromhex(m['data']) for m in out['cpus'][0]['memory']}
                        entries = events.log(mem[events.STRESS_LOG_AT(v)])
                        count = int.from_bytes(mem[events.EV(v) + 0x1000][0x20:0x28], 'little')
                        delivered.append(count)
                        for k in ('interrupts', 'nmis', 'halts', 'shadow_steps'): coverage[k] += c['stats'][k]
                        if c['stats']['interrupts'] + c['stats']['nmis'] != count:
                            diffs.append(f"cpu{v}: the resident delivered {c['stats']['interrupts']} + {c['stats']['nmis']}, the handlers logged {count}")
                        diffs += events.stress_check(prog, v, entries, count, coverage, c['stats']['shadow_steps'])
                        if count > kicks: diffs.append(f'cpu{v}: {count} deliveries for {kicks} events posted')
                    if want is not None:
                        got = vm_state(prog['natemu'], out)
                        keep = lambda st: {'cpus': st['cpus'], 'memory': [m for m in st['memory'] if any(m['addr'] == events.DATA(i) for i in range(n))]}
                        for c in got['cpus']: c['fault'] = None
                        diffs += smp.compare(prog['qemu'], keep(got), answers.view(want, 'data-regions', keep))
                print(f"{label}{' (max-block 1)' if limit else ''}: {'ok' if not diffs else 'FAIL'} delivered {delivered}, "
                      f"judged: {dict(coverage)}",
                      *diffs[:8], sep='\n  ', flush=True)
                report.append({'name': label, 'max_block': limit, 'delivered': delivered, 'coverage': coverage, 'diffs': diffs})
                failures += [f'{label}: {d}' for d in diffs]
    return failures


def segment_runs(a, host, runtime, qemu, report, failures, progs=None):
    """S2b (tools/bench/smp/segments.py): descriptor tables, segment loads and far transfers at block sizes default and 1.
    Positive programs (1, 2 and 4 vCPUs) and fault cases against QEMU system mode (registers, captured memory, fault);
    every fault case's outcome (fault (vector, error, RIP, CR2) or completion) must be one segment_model permits, for
    natemu and for QEMU (unless listed in QEMU_DIFFERS); registers and memory are compared where both took the same one.
    Refused cases (compatibility-mode CS, call gate) stop `unsupported_code_mode`/`unsupported_system` at the
    instruction; QEMU is not run for them. The LTR race (natemu only) runs 10 times per block size: exactly one vCPU
    loads TR, every other takes #GP(0x70) at its LTR."""
    import segments
    for prog in progs if progs is not None else segments.programs():
        name, model = prog['name'], prog['params'].get('model')
        if a.programs and not any(n in name for n in a.programs):
            continue
        entry = {'name': name, 'runs': []}
        if 'race' in prog['params']:
            for limit in ([], [1]):
                for rep in range(10):
                    rc, out, err = driver(host, runtime, a.fexc, smp_description(prog), a.out / 'work' / f"{name}{'-1' if limit else ''}", limit, launch=a.launch)
                    stops = out and [(c['stop'], vm_fault(c)) for c in out['cpus']]
                    won = out and sum(s == 'reached' for s, _ in stops)
                    lost = out and sum(f == (13, 0x70, at, 0) for (_, f), at in zip(stops, prog['params']['race']))
                    ok = rc == 0 and won == 1 and won + lost == prog['ncpu']
                    entry['runs'].append({'max_block': limit[0] if limit else None, 'ok': ok, 'stops': stops})
                    if not ok: failures.append(f"{name}{' (max-block 1)' if limit else ''} rep {rep}: {rc} {stops} {err.strip()[-200:]}")
            print(f"{name}: {'ok' if all(r['ok'] for r in entry['runs']) else 'FAIL'} ({len(entry['runs'])} runs, one LTR each)", flush=True)
            report.append(entry)
            continue
        if model and model['outcome'] == 'refused':
            want_stop = prog['params'].get('stop') or ('unsupported_code_mode' if model['reason'].startswith('compatibility') else 'unsupported_system')
            for limit in ([], [1]):
                rc, out, err = driver(host, runtime, a.fexc, smp_description(prog), a.out / 'work' / f"{name}{'-1' if limit else ''}", limit, launch=a.launch)
                cpu = out and out['cpus'][0]
                ok = rc == 0 and cpu['stop'] == 'resident' and cpu['reason'].startswith(want_stop) and smp.num(cpu['rip']) == model['at']
                entry['runs'].append({'max_block': limit[0] if limit else None, 'ok': ok})
                if not ok: failures.append(f"{name}{' (max-block 1)' if limit else ''}: want {want_stop} at {model['at']:#x}, got {rc} {cpu and (cpu['stop'], cpu['reason'], cpu['rip'])} {err.strip()[-200:]}")
            print(f"{name}: {'ok' if all(r['ok'] for r in entry['runs']) else 'FAIL'} (refused: {model['reason']})", flush=True)
            report.append(entry)
            continue
        if model and model.get('deviation'):
            # natemu's recorded deviation (compatibility-mode code at CPL 3, owner decision of November 6): the model's #GP at
            # its RIP (the instruction, or a SYSRET's target), RSP as the model leaves it; QEMU runs the code, so it is not run.
            want_fault = (model['fault'][0], model['fault'][1], model['at'], 0)
            for limit in ([], [1]):
                rc, out, err = driver(host, runtime, a.fexc, smp_description(prog), a.out / 'work' / f"{name}{'-1' if limit else ''}", limit, launch=a.launch)
                cpu = out and out['cpus'][0]
                got = cpu and (vm_fault(cpu), smp.num(cpu['gpr'][4]))
                ok = rc == 0 and got == (want_fault, model['rsp'])
                entry['runs'].append({'max_block': limit[0] if limit else None, 'ok': ok, 'got': str(got)})
                if not ok: failures.append(f"{name}{' (max-block 1)' if limit else ''}: want {want_fault} rsp {model['rsp']:#x}, got {rc} {got} "
                                           f"{cpu and (cpu['stop'], cpu['reason'])} {err.strip()[-200:]}")
            print(f"{name}: {'ok' if all(r['ok'] for r in entry['runs']) else 'FAIL'} (deviation: {want_fault})", flush=True)
            report.append(entry)
            continue
        want, rc = qemu(prog, name, timeout=30 if name in QEMU_DIFFERS else 120, hang_ok=name in QEMU_HANGS and not prog['params'].get('sdm_bytes'))      # (a served hang has no memory to read)
        if want is None and not (model and name in QEMU_DIFFERS): failures.append(f'{name}: QEMU run failed ({rc})'); continue
        # A listed case QEMU does not finish (it takes another path) is judged by segment_model alone.
        want = want or {'cpus': [{'fault': f'QEMU: {rc}'}], 'memory': []}
        def corrected(w):
            for c in w['cpus']: c['fault'] = qemu_fault(c['fault']) if not isinstance(c['fault'], str) else c['fault']
        want = qemu_view(want, 'qemu_fault', corrected)
        # Bytes where QEMU leaves what the SDM changes (an accessed bit set by a CS load): QEMU must differ there, and the
        # SDM's value is compared instead.
        sdm = prog['params'].get('sdm_bytes', {})
        def region_of(w, addr): return next(r for r in w['memory'] if r['addr'] <= smp.num(addr) < r['addr'] + len(r['data']))
        if sdm:
            label = ','.join(f'{k}={v}' for k, v in sorted(sdm.items()))
            failures += [f'{name}: QEMU writes the SDM value at {addr}: drop sdm_bytes' for addr in answers.derive(want, 'sdm_bytes/' + label, lambda w: [
                addr for addr, value in sdm.items() if region_of(w, addr)['data'][smp.num(addr) - region_of(w, addr)['addr']] == value])]
            def sdm_values(w):
                for addr, value in sdm.items():
                    region = region_of(w, addr); at = smp.num(addr) - region['addr']
                    region['data'] = region['data'][:at] + bytes([value]) + region['data'][at + 1:]
            want = qemu_view(want, 'sdm_bytes/' + label, sdm_values)
        faults = [tupled(f) for f in answers.derive(want, 'faults', lambda w: [c['fault'] for c in w['cpus']])]
        permitted = None
        if model:
            # segment_model's permitted outcomes as faults in smp's shape (None: the instruction completes).
            fault = lambda f: f and (f[0], f[1], model['at'], f[2] if f[0] == 14 else 0)
            permitted = {fault(f) for _, f in model['permitted']}
            entry['qemu'] = qf = faults[0]
            if qf not in permitted:
                if name in QEMU_DIFFERS: entry['qemu_differs'] = QEMU_DIFFERS[name]
                else: failures.append(f"{name}: QEMU {qf}, segment_model permits {sorted(permitted, key=str)}")
            elif name in QEMU_DIFFERS: failures.append(f'{name}: listed in QEMU_DIFFERS but QEMU is permitted')
        # (`whole_blocks`: a program about something natemu does within one block, as the FILD m64, FISTP m64 pair, which one
        # instruction per block does not keep exact: the recorded x87-in-doubles deviation.)
        for limit in ([],) if prog['params'].get('whole_blocks') else ([], [1]):
            rc, out, err = driver(host, runtime, a.fexc, smp_description(prog), a.out / 'work' / f"{name}{'-1' if limit else ''}", limit, launch=a.launch)
            if rc:
                diffs = [f'driver exit {rc}: {err.strip()[-300:]}']
            else:
                diffs = []
                for v_, (c, cpu) in enumerate(zip(prog['cpus'], out['cpus'])):
                    end = body_end(prog, smp.num(c['rip']))
                    done = faults[v_] is None if permitted is None else vm_fault(cpu) is None
                    if done and (cpu['stop'] != 'reached' or smp.num(cpu['rip']) != end):
                        diffs.append(f"cpu{v_} stopped {cpu['stop']} {cpu['reason']} at {cpu['rip']} (end {end:#x})")
                    if program_harness.setting(a, 'debug.translation.stop_at') == 'x87' and not limit:
                        # Only a doorbell at a split x87 run end can build a tail in this mode.
                        tails = cpu['stats']['k1']['tail']
                        if not tails[5] or not tails[8] or tails[10]:
                            diffs.append(f'x87 run-end tails {tails[5]}, tail stops {tails[8]}, refusals {tails[10]}')
                    extra_contexts = prog['params'].get('extra_contexts', (0, 0))[bool(limit)]
                    diffs += [f'cpu{v_} ' + d for d in per_vcpu_checks(cpu, extra_contexts)]
                got = vm_state(prog, out)
                g = got['cpus'][0]['fault']
                if permitted is not None and g not in permitted:
                    diffs.append(f"fault {g} not permitted by segment_model {sorted(permitted, key=str)}")
                if permitted is None or g == faults[0]:
                    diffs += smp.compare(prog, got, want)
                # S3: result bytes the model gives (syscalls.py's LAR/LSL/VERR/VERW tables): one of the permitted images.
                if prog['params'].get('model_memory'):
                    captured = {smp.num(m['addr']): bytes.fromhex(m['data']) for m in out['cpus'][0]['memory']}
                    for addr, images in prog['params']['model_memory'].items():
                        at = smp.num(addr)
                        start = max(x for x in captured if x <= at)
                        image = captured[start][at - start:at - start + 16].hex()
                        if image not in images:
                            diffs.append(f'{addr}: {image} not permitted by syscall_model {images}')
            entry['runs'].append({'max_block': limit[0] if limit else None, 'diffs': diffs})
            failures.extend(f"{name}{' (max-block 1)' if limit else ''}: {d}" for d in diffs)
        bad = any(r['diffs'] for r in entry['runs'])
        print(f"{name}: {'FAIL' if bad else 'ok'}" + (f"; model {model['fault']}" + (f" (permits {len(permitted)})" if len(permitted) > 1 else '') if model else '')
              + (f"; QEMU differs: {entry['qemu']}" if 'qemu_differs' in entry else ''), flush=True)
        report.append(entry)


def system_qemu(a):
    """QEMU system mode's answer for a `system` program: (its parsed dump or None, the exit status)."""
    stub = smp.build_stub(a.out / 'qemu-build')

    def qemu(prog, label, timeout=120, hang_ok=False):      # hang_ok: a timeout is this case's expected answer
        rc, err, dump, _ = smp.run_image(prog, smp.build_image(prog, stub), a.out / 'qemu' / label, 'multi', timeout=timeout, hang_ok=hang_ok)
        return (smp.parse_dump(prog, dump) if rc == 1 else None), rc
    return qemu


def cmd_compat(a, host, runtime):
    """M2 task 3a (tools/bench/smp/compat.py): 32-bit code at CPL 3 under a 64-bit kernel body, judged as S2b's programs
    are (`segment_runs`): the positive programs against QEMU system mode run as an Intel processor (IRETQ into 32-bit
    code and the 64 -> 32 -> 64 round trip of R8..R15 and XMM8..15, exact page faults, SYSENTER/SYSRETL and INT 0x80,
    addresses that wrap at 4 GiB, a null DS and ES never used), single instructions against segment_model and
    syscall_model (SYSCALL's #UD, a null FS, GS, DS or ES, the 4 GiB limit, natemu's deviation for a segment it does not run)."""
    import compat
    report, failures = [], []
    segment_runs(a, host, runtime, system_qemu(a), report, failures, compat.programs())
    for f in failures: print(f)
    write_failure_results(a.out, report_names(report), failures)
    (a.out / 'compat.json').write_text(json.dumps({'report': report, 'failures': failures}, indent=1, default=str) + '\n')
    return len(failures)


def cmd_compat_limits(a, host, runtime):
    """Limit faults pinned QEMU omits: compare the exact saved frame, vector progress, CR2 and operand bytes."""
    if a.mode == 'compat-smp-limits':
        from compat_smp_limits import cases
    else:
        from compat_limits import cases
    report, failures = [], []
    for prog, expected in cases():
        name = prog['name']
        if a.programs and not any(n in name for n in a.programs):
            continue
        for limit in ([],) if prog.get('whole_blocks') else ([], [1]):
            label = f'{name}/{limit[0] if limit else "default"}'
            extra = limit + (['--strict-unassigned'] if prog.get('strict_unassigned') else [])
            if 'frame_alias' in prog:
                extra += ['--guest-state-alias', hex(prog['frame_alias'])]
            rc, out, err = driver(host, runtime, a.fexc, smp_description(prog), a.out / 'work' / label, extra,
                                  shape=not prog.get('production_admission'), launch=a.launch)
            diffs = []
            if rc:
                diffs.append(f'driver {rc}: {err}')
            else:
                for i, initial in enumerate(prog['cpus']):
                    cpu = out['cpus'][i]
                    if (refusal := prog.get('limit_refusal')):
                        why, rip = refusal
                        got = cpu['stop'], cpu['reason'].split()[0], smp.num(cpu['rip']), cpu['mmio']['status']
                        if got != ('resident', 'unsupported_mmio', rip, why):
                            diffs.append(f'expected {why} at {rip:#x}, got {got}')
                    elif cpu['stop'] != 'reached' or smp.num(cpu['rip']) != body_end(prog, smp.num(initial['rip'])):
                        diffs.append(f'cpu{i} stopped {cpu["stop"]}/{cpu["reason"]} at {cpu["rip"]}')
                    if 'segment_views' in prog:
                        tags = cpu.get('compat_segment_records')
                        if tags is None or [smp.num(v) for v in tags] != prog['segment_views'][i]:
                            diffs.append(f"cpu{i} segment tags {tags}, expected {prog['segment_views'][i]}")
                    # M2 checkpoint C: how many operand checks the resident decided (0: every check passed inline).
                    if 'segment_checks' in prog and cpu.get('segment_checks') != prog['segment_checks'][i]:
                        diffs.append(f"cpu{i} resident operand checks {cpu.get('segment_checks')}, expected {prog['segment_checks'][i]}")
                    if 'frame_alias' in prog and smp.num(cpu['guest_state_alias']) != prog['frame_alias']:
                        diffs.append(f"cpu{i} unexpected frame alias {cpu['guest_state_alias']}")
                    # A program whose point needs its instructions in one unit (a register's upper half, cut at every entry):
                    # the whole-block run asks for exactly this many translations; a unit cut in two asks for one more.
                    if 'requests' in prog and not limit and cpu['stats']['requests'] != prog['requests']:
                        diffs.append(f"cpu{i} asked for {cpu['stats']['requests']} translations, expected {prog['requests']}")
                    # Least `natemu_abi::pic::count` counters (`pic_min`: instances, checked links).
                    for k, least in prog.get('pic_min', []):
                        if cpu['stats']['k1']['pic'][k] < least:
                            diffs.append(f"cpu{i} pic counter {k} = {cpu['stats']['k1']['pic'][k]}, at least {least}")
                # U3: the vCPUs share one store, so an exit is linked once, by whichever vCPU takes it first, and its
                # peers run that link: the run as a whole must have installed some (no longer each vCPU).
                if (prog['ncpu'] > 1 or prog.get('require_link')) and not limit and not sum(c['stats']['linked'] for c in out['cpus']):
                    diffs.append('no vCPU installed a link in the default run')
                if 'unassigned_fills' in prog:
                    counts = {smp.num(e['page']): (e['reads'], e['writes']) for e in out.get('unassigned_pages', [])}
                    if counts != prog['unassigned_fills']:
                        diffs.append(f"unassigned reads/writes {counts}, expected {prog['unassigned_fills']}")
                captured = {smp.num(m['addr']): bytes.fromhex(m['data']) for m in out['cpus'][0]['memory']}
                for addr, want in expected.items():
                    got = next((data[addr - base:addr - base + len(want)] for base, data in captured.items()
                                if base <= addr and addr + len(want) <= base + len(data)), b'')
                    if got != want:
                        diffs.append(f'{addr:#x}: expected {want.hex()}, got {got.hex()}')
            failures.extend(f'{label}: {diff}' for diff in diffs)
            report.append({'name': label, 'diffs': diffs})
            print(f'{label}: {"FAIL" if diffs else "ok"}' + (' ' + ', '.join(diffs) if diffs else ''), flush=True)
    write_failure_results(a.out, report_names(report), failures)
    return len(failures)


def cmd_system(a, host, runtime):
    """S3c1: system programs (tools/bench/smp/system.json) against QEMU system mode; fault cases against
    tests/lib/system_fault_model.py at the state QEMU reaches just before the instruction (and modes_model where it covers
    them); the PTE change without INVLPG against coherence_model; refusals of unimplemented forms."""
    import system_fault_model as sfm
    from models import modes_model as modes
    programs = [p for p in json.loads((ROOT / 'tools/bench/smp/system.json').read_text()) if not a.programs or any(n in p['name'] for n in a.programs)]
    report, failures, gaps = [], [], []
    qemu = system_qemu(a)
    for prog in programs:
        name, fault_at = prog['name'], prog['params'].get('fault_at')
        entry = {'name': name, 'runs': []}
        if fault_at:
            # QEMU's state just before the instruction under test: the body cut there.
            pre = json.loads(json.dumps(prog)); at = smp.num(fault_at); b = pre['bodies'][0]
            b['code'] = b['code'][:2 * (at - smp.num(b['addr']))]
            want, rc = qemu(pre, name + '-prefix')
            if want is None: failures.append(f'{name}: QEMU prefix run failed ({rc})'); continue
            code = bytes.fromhex(prog['bodies'][0]['code'])[at - smp.num(prog['bodies'][0]['addr']):]
            c = prog['cpus'][0]
            # The model is given the start-up controls (CR0, CR4, EFER, DR7) and those the case declares (params.controls):
            # the prefix must not have written others (MOV to CR 0f 22, WRMSR 0f 30, MOV to DR 0f 23).
            declared = prog['params'].get('controls', {})
            prefix = bytes.fromhex(prog['bodies'][0]['code'])[:at - smp.num(prog['bodies'][0]['addr'])]
            assert (b'\x0f\x22' not in prefix or 'cr4' in declared) and b'\x0f\x30' not in prefix \
                and (b'\x0f\x23' not in prefix or 'dr7' in declared), f'{name}: the prefix changes controls'
            ctl = {'cr0': 0x80010011, 'cr4': 0x20, 'efer': 0xd00, 'dr7': 0x400, **declared}
            # (the model's fault at QEMU's prefix state: a value derived from QEMU's answer, answers.derive)
            vector = answers.derive(want, f"system_fault_model/{code.hex()}/{c.get('cpl', 3)}/{answers.digest(answers.canon(ctl))[:16]}",
                                    lambda w: sfm.fault(code, w['cpus'][0]['gpr'], c.get('cpl', 3), ctl['cr0'], ctl['cr4'], ctl['efer'], ctl['dr7']))
            if vector is None: failures.append(f'{name}: the model expects no fault'); continue
            fault = (*vector, at, 0)
            want = qemu_view(want, f'fault/{list(fault)}', lambda w: w['cpus'][0].__setitem__('fault', fault))
            full, rc = qemu(prog, name, timeout=10, hang_ok=name in QEMU_HANGS)
            entry['qemu'] = 'hang' if rc == 'timeout' else (full and answers.derive(full, 'cpu0-fault', lambda f: f['cpus'][0]['fault'] and list(f['cpus'][0]['fault']))) or 'no fault'
            # Where QEMU does raise an exception, it is the model's.
            if isinstance(entry['qemu'], list) and tuple(entry['qemu']) != fault:
                if name in QEMU_DIFFERS: entry['qemu_differs'] = QEMU_DIFFERS[name]
                else: failures.append(f"{name}: QEMU raises {entry['qemu']}, the model {fault}")
            elif name in QEMU_DIFFERS: failures.append(f'{name}: listed in QEMU_DIFFERS but QEMU agrees ({entry["qemu"]})')
        else:
            want, rc = qemu(prog, name)
            if want is None: failures.append(f'{name}: QEMU run failed ({rc})'); continue
            def corrected(w):
                for c in w['cpus']: c['fault'] = qemu_fault(c['fault'])
            want = qemu_view(want, 'qemu_fault', corrected)
            # X1a: QEMU's frames are a reference only where they agree with delivery_model (the plan's fault references).
            if prog['params'].get('delivery'):
                failures += [f'{name}: QEMU vs delivery_model: {d}' for d in answers.derive(want, 'delivery_model', lambda w: delivery_log_problems(prog, w))]
        faults = [tupled(f) for f in answers.derive(want, 'faults', lambda w: [c['fault'] for c in w['cpus']])]
        # (profile, EDX): profile 22's first WRMSR writes a legal EAX, so with EDX = 1 only EDX is reserved.
        model_profile, edx = {'sysfault-efer-lme-clear@1': (25, 0), 'sysfault-cr4-pae-clear@1': (27, 0),
                              'sysfault-cr0-pg-clear@1': (28, 0), 'sysfault-efer-reserved-1@1': (29, 0),
                              'sysfault-efer-reserved-edx@1': (22, 1)}.get(name, (None, 0))
        if model_profile:
            last = modes.model(model_profile, 0, modes.data(model_profile, [0] * 0x400), edx)['records'][-1]
            entry['modes_model'] = (model_profile, last['vector'])
            if last['vector'] != faults[0][0]:
                failures.append(f"{name}: modes_model profile {model_profile} gives vector {last['vector']}")
        # (`whole_blocks`: a program about something natemu does within one block, as the FILD m64, FISTP m64 pair, which one
        # instruction per block does not keep exact: the recorded x87-in-doubles deviation.)
        for limit in ([],) if prog['params'].get('whole_blocks') else ([], [1]):
            rc, out, err = driver(host, runtime, a.fexc, smp_description(prog), a.out / 'work' / f"{name}{'-1' if limit else ''}", limit, launch=a.launch)
            if rc:
                diffs = [f'driver exit {rc}: {err.strip()[-300:]}']
            else:
                diffs = []
                for v, (c, cpu) in enumerate(zip(prog['cpus'], out['cpus'])):
                    end = body_end(prog, smp.num(c['rip']))
                    if faults[v] is None and (cpu['stop'] != 'reached' or smp.num(cpu['rip']) != end):
                        diffs.append(f"cpu{v} stopped {cpu['stop']} {cpu['reason']} at {cpu['rip']} (end {end:#x})")
                    diffs += [f'cpu{v} ' + d for d in per_vcpu_checks(cpu)]
                if prog['params'].get('either'):
                    diffs += either_check(prog, out)
                    entry['either'] = [c.get('either') for c in out['cpus']]
                else:
                    diffs += smp.compare(prog, vm_state(prog, out), want)
                if prog['params'].get('delivery'):
                    diffs += delivery_log_problems(prog, vm_state(prog, out))
            entry['runs'].append({'max_block': limit[0] if limit else None, 'diffs': diffs,
                                  'systems': out and [c['stats']['systems'] for c in out['cpus']]})
            (gaps if name in SYSTEM_GAPS else failures).extend([f"{name}{' (max-block 1)' if limit else ''}: {d}" for d in diffs])
        bad = any(r['diffs'] for r in entry['runs'])
        if name in SYSTEM_GAPS and not bad: failures.append(f'{name}: listed in SYSTEM_GAPS but passes')
        print(f"{name}: {('GAP' if name in SYSTEM_GAPS else 'FAIL') if bad else 'ok'}"
              + (f"; QEMU full run: {entry['qemu']}" if 'qemu' in entry else '') + (f"; modes model {entry['modes_model']}" if 'modes_model' in entry else '')
              + (f"; history {entry['either']}" if 'either' in entry else ''), flush=True)
        report.append(entry)
    segment_runs(a, host, runtime, qemu, report, failures)
    import syscalls
    segment_runs(a, host, runtime, qemu, report, failures, syscalls.programs())
    # Refusals: the vCPU stops `unsupported_system` at the instruction, after the prefix.
    for name, code in ([] if a.programs else unsupported_cases().items()):
        text = f'cpl 0\nrip 0x110000\ncode {code}\n'
        rc, out, err = driver(host, runtime, a.fexc, text, a.out / 'work' / f'unsupported-{name}', launch=a.launch)
        ok = rc == 0 and out['stop'] == 'resident' and out['reason'].startswith('unsupported_system') and smp.num(out['gpr'][3]) == 1
        print(f'unsupported {name}: {"ok" if ok else ("GAP" if f"unsupported {name}" in SYSTEM_GAPS else "FAIL")} {out and (out["stop"], out["reason"], out["rip"])}', flush=True)
        report.append({'name': f'unsupported-{name}', 'ok': ok})
        if f'unsupported {name}' in SYSTEM_GAPS:
            (gaps if not ok else failures).append(f'unsupported {name}: ' + (f'{rc} {out and out["stop"]} {out and out["reason"]}' if not ok else 'listed in SYSTEM_GAPS but passes'))
        elif not ok: failures.append(f'unsupported {name}: {rc} {out and out["reason"]} {err.strip()[-200:]}')
    # S1: the presented CPU against cpu_profile.py.
    for n in ([] if a.programs else (1, 2, 4)):
        prog, judge = profile_program(n, program_harness.ram_bytes(a))
        rc, out, err = driver(host, runtime, a.fexc, smp_description(prog), a.out / 'work' / f'profile{n}', launch=a.launch)
        if rc:
            diffs = [f'driver exit {rc}: {err.strip()[-300:]}']
        else:
            memory = {smp.num(m['addr']): bytes.fromhex(m['data']) for m in out['cpus'][0]['memory']}
            diffs = [f"cpu{v} stopped {c['stop']} {c['reason']} at {c['rip']}" for v, c in enumerate(out['cpus'])
                     if c['stop'] != 'reached' or smp.num(c['rip']) != body_end(prog, smp.num(prog['cpus'][v]['rip']))]
            diffs += judge([memory[smp.num(prog['memory'][v]['addr'])] for v in range(n)])
        print(f"profile@{n}: {'ok' if not diffs else 'FAIL'}", *diffs[:10], sep='\n  ', flush=True)
        report.append({'name': f'profile@{n}', 'diffs': diffs})
        failures += [f'profile@{n}: {d}' for d in diffs]
    if not a.programs:
        prog, judge = hv_time_program()
        rc, out, err = driver(host, runtime, a.fexc, smp_description(prog), a.out / 'work' / 'hv-time', launch=a.launch)
        if rc:
            diffs = [f'driver exit {rc}: {err.strip()[-300:]}']
        else:
            diffs = [f"cpu{v} stopped {c['stop']} {c['reason']} at {c['rip']}" for v, c in enumerate(out['cpus'])
                     if c['stop'] != 'reached' or smp.num(c['rip']) != body_end(prog, smp.num(prog['cpus'][v]['rip']))]
            if not diffs:
                memory = {smp.num(m['addr']): bytes.fromhex(m['data']) for m in out['cpus'][0]['memory']}
                res_addr = smp.num(prog['memory'][0]['addr'])
                diffs = judge(memory[res_addr])
        print(f"hv_time@2: {'ok' if not diffs else 'FAIL'}", *diffs[:10], sep='\n  ', flush=True)
        report.append({'name': 'hv_time@2', 'diffs': diffs})
        failures += [f'hv_time@2: {d}' for d in diffs]
    for name, text, check in ([] if a.programs else cpl3_cases()):
        rc, out, err = driver(host, runtime, a.fexc, text, a.out / 'work' / name, launch=a.launch)
        problems = check(out) if rc == 0 else [f'driver exit {rc}: {err.strip()[-300:]}']
        print(f"{name}: {'ok' if not problems else 'FAIL'} {problems}", flush=True)
        report.append({'name': name, 'problems': problems})
        failures += [f'{name}: {p}' for p in problems]
    # A malformed system reply (driver `--tamper system`: length 16) is refused before anything of it runs.
    if not a.programs:
        prog = next(p for p in programs if p['name'] == 'sys-cr3-switch@1')
        rc, out, err = driver(host, runtime, a.fexc, smp_description(prog), a.out / 'work' / 'tamper-system', ['--tamper', 'system'], launch=a.launch)
        stops = out and [(c['stop'], c['reason'], c['tampered'], c['stats']['systems']) for c in out['cpus']]
        ok = rc == 0 and stops == [('resident', 'bad_reply status=1 detail=2', True, 0)]
        print(f'tampered system reply: {"ok" if ok else "FAIL"} {stops}', flush=True)
        report.append({'name': 'tamper-system', 'ok': ok, 'stops': stops})
        if not ok: failures.append(f'tampered system reply: {rc} {stops} {err.strip()[-200:]}')
    for g in gaps: print('GAP', g, '--', SYSTEM_GAPS[g.split(':')[0].replace(' (max-block 1)', '')])
    for f in failures: print(f)
    write_failure_results(a.out, report_names(report), failures)
    (a.out / 'system.json').write_text(json.dumps({'report': report, 'failures': failures, 'gaps': gaps}, indent=1, default=str) + '\n')
    return len(failures)


def cmd_coherence(a, host, runtime):
    failures, report = coherence_runs(a, host, runtime, a.programs)
    for f in failures: print(f)
    write_failure_results(a.out, report_names(report), failures)
    (a.out / 'coherence.json').write_text(json.dumps({'report': report, 'failures': failures}, indent=1, default=str) + '\n')
    return len(failures)


def coherence_runs(a, host, runtime, names):
    """The coherence.json programs whose names contain one of `names` (all if None), as cmd_coherence: (failures, report)."""
    programs = [p for p in json.loads((ROOT / 'tools/bench/smp/coherence.json').read_text()) if not names or any(n in p['name'] for n in names)]
    failures, report = [], []
    for prog in programs:
        want = expected_state(prog)
        n = prog['ncpu']
        for limit in ([], [1]):
            groups = [(f"{prog['name']}{'-1' if limit else ''}-{r}", smp_description(prog), limit) for r in range(a.reps)]

            def judge(i, rc, out, err, prog=prog, want=want, n=n):
                if rc: return [{'rep': i, 'diffs': [f'driver exit {rc}: {err.strip()[-300:]}']}]
                stats = {k: sum(c['stats'][k] for c in out['cpus']) for k in ('steps', 'stale_links', 'invalidations', 'stops', 'shootdowns', 'requests')}
                stats['stops_by_place'] = places([c['kicks'] for c in out['cpus']])
                return [{'rep': i, 'diffs': judge_smp(prog, want, out, [None] * n), 'stats': stats}]
            entries = run_groups(a, host, runtime, groups, judge)
            totals = collections.Counter()
            for e in entries: totals.update(e.get('stats', {}))
            bad = [e for e in entries if e['diffs']]
            label = f"{prog['name']}{' (max-block 1)' if limit else ''}"
            print(f"{label}: {len(entries) - len(bad)}/{len(entries)} match; {dict(totals)}", flush=True)
            failures += [f"{label} rep{e['rep']}: {'; '.join(e['diffs'])[:400]}" for e in bad]
            report.append({'name': prog['name'], 'max_block': limit[0] if limit else None, 'runs': len(entries), 'match': len(entries) - len(bad),
                           'totals': dict(totals), 'entries': entries})
    return failures, report


def cmd_sharedpt(a, host, runtime):
    """S3f: tools/bench/smp/sharedpt.py programs (several CPUs on one set of page tables). Each program runs R times at block
    sizes default and 1. Every CPU must reach its end (no halt, no watchdog); the final memory (captured regions: the PTE
    bytes, the data pages, the flags) equals pinned QEMU system mode's (registers hold schedule-dependent counters and are
    not compared); the CPUs' logged observations and the PTE bytes are judged by sharedpt.judge against
    tools/models/coherence_model.py. Reports how often each history was seen."""
    import sharedpt
    failures, report = [], []
    stub = smp.build_stub(a.out / 'qemu-build')
    for prog in sharedpt.generate(a.programs, a.cpus):
        name = prog['name']
        for attempt in range(5):
            rc, err, dump, _ = smp.run_image(prog, smp.build_image(prog, stub), a.out / 'qemu' / name, 'multi', timeout=120)
            if rc != 'timeout': break
            print(f'{name}: QEMU run {attempt + 1} timed out', flush=True)
        if rc != 1: raise RuntimeError(f'QEMU {name}: {rc} {err}')
        want = smp.parse_dump(prog, dump)
        for limit in ([], [1]):
            groups = [(f"{name}{'-1' if limit else ''}-{r}", smp_description(prog), limit) for r in range(a.reps)]

            def judge(i, rc, out, err, prog=prog, want=want):
                if rc: return [{'diffs': [f'driver exit {rc}: {err.strip()[-300:]}']}]
                diffs = []
                for v, cpu in enumerate(out['cpus']):
                    end = body_end(prog, smp.num(prog['cpus'][v]['rip']))
                    if cpu['stop'] != 'reached' or smp.num(cpu['rip']) != end:
                        diffs.append(f"cpu{v} stopped {cpu['stop']} {cpu['reason']} at {cpu['rip']} (end {end:#x})")
                    diffs += [f'cpu{v} ' + d for d in per_vcpu_checks(cpu)]
                got = {'cpus': [], 'memory': vm_state(prog, out)['memory']}      # registers are not compared
                diffs += ['qemu: ' + d for d in smp.compare(prog, got, answers.view(want, 'memory', lambda w: {'cpus': [], 'memory': w['memory']}))]
                try:
                    found, hist = sharedpt.judge(prog, out)
                except (KeyError, ValueError) as e:
                    found, hist = [f'judge: {e!r}'], collections.Counter()
                stats = {k: sum(c['stats'][k] for c in out['cpus']) for k in ('steps', 'invalidations', 'retries', 'requests', 'systems')}
                return [{'diffs': diffs + ['model: ' + d for d in found], 'hist': hist, 'stats': stats}]
            entries = run_groups(a, host, runtime, groups, judge)
            hist, totals = collections.Counter(), collections.Counter()
            for e in entries: hist.update(e.get('hist', {})); totals.update(e.get('stats', {}))
            bad = [e for e in entries if e['diffs']]
            label = f"{name}{' (max-block 1)' if limit else ''}"
            print(f'{label}: {len(entries) - len(bad)}/{len(entries)} runs ok; {dict(totals)}', flush=True)
            for k, c in sorted(hist.items()): print(f'    {c:8d}  {k}', flush=True)
            failures += [f"{label} rep{i}: {'; '.join(e['diffs'])[:600]}" for i, e in enumerate(entries) if e['diffs']]
            report.append({'name': name, 'max_block': limit[0] if limit else None, 'runs': len(entries), 'ok': len(entries) - len(bad),
                           'stats': dict(totals), 'histories': dict(sorted(hist.items())), 'diffs': [e['diffs'] for e in bad][:3]})
    for f in failures: print(f)
    write_failure_results(a.out, report_names(report), failures)
    (a.out / 'sharedpt.json').write_text(json.dumps({'report': report, 'failures': failures}, indent=1, default=str) + '\n')
    return len(failures)


# ---- privilege (U1): one shadow space per x86 privilege class --------------------------------------------------------
# CPU i: code at PRIV_CODE(i), two pages (the first supervisor, the second user), its own tables A/B (programs.sys_tables,
# identity, loaded by the program's first instruction at CPL0) and data pages at programs.SYS_D(i). The CPL changes only at
# the driver's `switch` items (no x86 instruction changes it yet): the first at the supervisor page's last byte, so the
# CPL3 part runs from the user page.
PRIV_CODE = lambda i: 0x110000 + 0x2000 * i
PRIV_PAGES = {'S': (0x0000, False, True), 'SR': (0x1000, False, False), 'UW': (0x2000, True, True), 'UR': (0x3000, True, False)}
PRIV_V, PRIV_F1, PRIV_F2 = 0x4000, 0x5000, 0x6000
PTE_FLAGS = 0x61                                       # P | A | D; | RW (2) | US (4) per page


def priv_word(i, page, k):
    """The initial qword k of CPU i's data page at offset `page`."""
    return 0x1111_0000_0000 * (page // 0x1000 + 1) + 0x100 * i + k


def priv_cpu(i, n, text, wp=1):
    """CPU i's code (`text`: labels sw3/sw0... are switch points, `swN_<cpl>` naming the CPL) and memory."""
    d, user = programs.SYS_D(i), programs.LEAF
    over = {}
    for j in range(n):
        over[PRIV_CODE(j)] = PRIV_CODE(j) | PTE_FLAGS | 2           # supervisor code page
        over[PRIV_CODE(j) + 0x1000] = PRIV_CODE(j) + 0x1000 | user  # user code page
    for name, (o, u, w) in PRIV_PAGES.items():
        over[d + o] = d + o | PTE_FLAGS | 2 * w | 4 * u
    over_b = dict(over)
    over[d + PRIV_V], over_b[d + PRIV_V] = d + PRIV_F1 | user, d + PRIV_F2 | user
    tables = programs.sys_tables(i, 0, n, over) + programs.sys_tables(i, 1, n, over_b)
    memory = [(smp.num(t['addr']), bytes.fromhex(t['data'])) for t in tables]
    memory += [(d + o, b''.join(priv_word(i, o, k).to_bytes(8, 'little') for k in range(4)))
               for o in [o for o, _, _ in PRIV_PAGES.values()] + [PRIV_F1, PRIV_F2]]
    fields = {f'{k}': d + o for k, (o, _, _) in PRIV_PAGES.items()} | dict(V=d + PRIV_V, ta=programs.SYS_T(i, 0), tb=programs.SYS_T(i, 1),
                                                                         la=programs.sys_leaf(i, 0, d + PRIV_V), F2=d + PRIV_F2)
    code, labels = ref.assemble(text.format(**fields), labels=True)
    switches = [(PRIV_CODE(i) + off, int(name.rsplit('_', 1)[1])) for name, off in labels.items() if name.startswith('sw')]
    # Control writes (MOV to CR): each resets the shadows once, but a CR3 load keeps the supervisor space's upper half
    # while it holds global shadows only (perf chunk 14; here it holds none) and counts in k1.kept_resets instead.
    controls, cr3s = len(re.findall(r'\bmov cr\d', text)), len(re.findall(r'\bmov cr3', text))
    return {'addr': PRIV_CODE(i), 'code': code, 'controls': controls, 'cr3s': cr3s,
            'labels': {k: PRIV_CODE(i) + v for k, v in labels.items()},
            'memory': memory, 'switches': switches, 'wp': wp, 'fields': fields}


def priv_description(cpus):
    lines = ['identity'] + [f"body {c['addr']:#x} {c['code'].hex()}" for c in cpus]
    lines += [f'memory {a:#x} {b.hex()}' for c in cpus for a, b in c['memory']]
    for c in cpus:
        lines += ['cpu', f"rip {c['addr']:#x}", 'cpl 0', f"wp {c['wp']}"] + [f'switch {r:#x} {p}' for r, p in c['switches']]
    return '\n'.join(lines) + '\n'


PRIV_HEAD = 'mov rax, {ta}\nmov cr3, rax\n'
# G1: the guest-state page's EL0 alias (abi execution::GUEST_STATE_VA) and its former address (PRIVATE + 0x24000).
G1_PAGE, G1_OLD = 0xffff_4000_0000_1000, 0x0000_8000_4002_4000
PRIV_TO_USER = 'jmp sw_3\n.org 0xfff, 0xcc\nsw_3: nop\n'   # the switch is the supervisor page's last byte


def priv_access(reg, page, write, offset):
    return f'mov qword ptr [{{{page}}}+{offset}], 0x5a' if write else f'mov {reg}, qword ptr [{{{page}}}+{offset}]'


def priv_pf(cpl, user, rw, write, wp):
    """#PF error code of a data access to a present page (SDM vol. 3 §4.6: U/S, R/W, CR0.WP; SMAP is not advertised),
    or None: CPL3 needs U/S = 1 and, to write, R/W = 1; CPL0 writes need R/W = 1 only with WP = 1."""
    if cpl == 3 and (not user or (write and not rw)): return 1 | 2 * write | 4
    if cpl == 0 and write and not rw and wp: return 1 | 2
    return None


def priv_matrix():
    """(name, case) for each prime/probe pair: the page is accessed at one CPL (allowed there, so shadowed in that CPL's
    space), the CPL changes, and the same page is accessed at the other CPL; the probe's outcome must be a fresh check at
    the new CPL (never the shadow's)."""
    cases = []
    for page, (_, user, rw) in PRIV_PAGES.items():
        for p in (0, 3):
            for a in (0, 1):
                for b in (0, 1):
                    for wp in (0, 1):
                        if priv_pf(p, user, rw, a, wp) is not None: continue
                        prime, probe = priv_access('rbx', page, a, 8), 'probe: ' + priv_access('r8', page, b, 16 if b else 24)
                        text = PRIV_HEAD + (prime + '\n' + PRIV_TO_USER + probe if p == 0 else
                                            PRIV_TO_USER + prime + '\nsw_0: nop\n' + probe) + '\nmov r9, 1\n'
                        cases.append((f"{page}-{'rw'[a]}{p}-{'rw'[b]}{3 - p}-wp{wp}",
                                      dict(text=text, wp=wp, error=priv_pf(3 - p, user, rw, b, wp), page=page, prime=a, probe=b)))
    return cases


def priv_expect(c, case):
    """Expected (fault or None, {register: value}) of a matrix case on CPU c."""
    o = PRIV_PAGES[case['page']][0]
    if case['error'] is not None:
        return (14, case['error'], c['labels']['probe'], c['fields'][case['page']] + 16 if case['probe'] else c['fields'][case['page']] + 24), {}
    regs = {9: 1}
    if not case['prime']: regs[3] = priv_word(c['i'], o, 1)
    if not case['probe']: regs[8] = priv_word(c['i'], o, 3)
    return None, regs


def priv_programs(i):
    """Named programs beyond the matrix: {name: (text, wp, expect(c) -> (fault, regs))}."""
    f1, f2 = (lambda c: priv_word(c['i'], PRIV_F1, 0)), (lambda c: priv_word(c['i'], PRIV_F2, 0))
    remap = lambda change: (PRIV_HEAD + 'mov rbx, qword ptr [{V}]\n' + PRIV_TO_USER + 'mov r8, qword ptr [{V}]\nsw1_0: nop\n'
                            + change + 'mov r9, qword ptr [{V}]\nsw2_3: nop\nmov r10, qword ptr [{V}]\n')
    both = lambda c: (None, {3: f1(c), 8: f1(c), 9: f2(c), 10: f2(c)})
    smep = (PRIV_HEAD + 'mov rax, cr4\nbts rax, 20\nmov cr4, rax\nmov rbx, qword ptr [{UW}]\n' + PRIV_TO_USER
            + 'mov r8, qword ptr [{UW}]\nsw_0: nop\nafter: mov r9, 1\n')
    # These historical addresses are noncanonical and unmapped with the suite's distant alias override.
    # The selected-page hole is tested in run_frame_randomization.py. Here the first access must #GP(0),
    # preserving the source value and leaving later loads/stores unexecuted.
    old = lambda tail: lambda c: ((13, 0, c['labels'][tail], 0), {})
    new = lambda c: ((13, 0, c['labels']['alias'], 0), {0: G1_PAGE, 1: 0x1234, 8: 0, 9: 0})
    old_access = 'tail: mov rbx, qword ptr [rax]\n'
    new_access = 'mov rcx, 0x1234\nalias: mov qword ptr [rax+8], rcx\nmov r8, qword ptr [rax+8]\nmov qword ptr [rax+8], 0\nmov r9, 1\n'
    guest_state = {
        'gs-old0': (PRIV_HEAD + f'mov rax, {G1_OLD:#x}\n' + old_access, 1, old('tail')),
        'gs-old3': (PRIV_HEAD + PRIV_TO_USER + f'mov rax, {G1_OLD:#x}\n' + old_access, 1, old('tail')),
        'gs-new0': (PRIV_HEAD + f'mov rax, {G1_PAGE:#x}\n' + new_access, 1, new),
        'gs-new3': (PRIV_HEAD + PRIV_TO_USER + f'mov rax, {G1_PAGE:#x}\n' + new_access, 1, new),
    }
    return guest_state | {
        # INVLPG at CPL0 drops V's shadow from both spaces: each CPL reads the new frame.
        'invlpg': (remap('mov qword ptr [{la}], {F2}+0x67\nmov rax, {V}\ninvlpg [rax]\n'), 1, both),
        # A CR3 load (table B maps V to F2) drops both spaces.
        'cr3': (remap('mov rax, {tb}\nmov cr3, rax\n'), 1, both),
        # SMEP: a CPL0 read of a user page is allowed; back at CPL0 on the user code page, the fetch faults (#PF 0x11).
        'smep': (smep, 1, lambda c: ((14, 0x11, c['labels']['after'], c['labels']['after']), {3: priv_word(c['i'], 0x2000, 0)})),
    }


def priv_loop(iterations):
    """Accesses at CPL0 (supervisor page, user page) and CPL3 (user pages) in a loop of 2 switches per round."""
    text = (PRIV_HEAD + f'mov rcx, {iterations}\nxor r12, r12\nxor r13, r13\nloop0:\nmov rax, qword ptr [{{S}}]\nadd r12, rax\n'
            'mov qword ptr [{S}+8], rcx\nmov rax, qword ptr [{UW}]\nadd r12, rax\n' + PRIV_TO_USER
            + 'mov rax, qword ptr [{UW}]\nadd r13, rax\nmov qword ptr [{UW}+8], rcx\nmov rax, qword ptr [{UR}]\nadd r13, rax\n'
            'sw_0: nop\ndec rcx\njnz loop0\n')
    def expect(c):
        w = lambda o: priv_word(c['i'], o, 0)
        m = (1 << 64) - 1
        return None, {1: 0, 12: iterations * (w(0) + w(0x2000)) & m, 13: iterations * (w(0x2000) + w(0x3000)) & m}
    return text, expect


def cmd_privilege(a, host, runtime):
    """U1: x86 privilege in the shadows. (1) The fault matrix: every page kind (supervisor/user, writable/read-only) accessed
    at one CPL and then the other (WP 0 and 1), each case alone (1 vCPU) and four at once (4 vCPUs, one case each); the
    probe's #PF or success is the SDM rule at the new CPL (`priv_pf`), never the first access's shadow. (2) INVLPG and a CR3
    load drop both spaces (each CPL reads the new frame); SMEP still faults a CPL0 fetch from the user page after a CPL3
    phase. (3) A loop of 2 CPL changes per round: the same shadow resets (the CR3 load, kept, and the final halt) and
    retries at 10 and 1,000 rounds: no flush per change. Block sizes default and 1; every run also passes the per-vCPU
    checks."""
    failures, report = [], []
    named = priv_programs(0)
    loops = {f'loop{n}': (*priv_loop(n), n) for n in (10, 1000)}

    def run(label, cpus, expects, limit, extra_checks=None):
        rc, out, err = driver(host, runtime, a.fexc, priv_description(cpus), a.out / 'work' / f"{label}{'-1' if limit else ''}", limit, launch=a.launch)
        diffs = [] if rc == 0 else [f'driver exit {rc}: {err.strip()[-300:]}']
        for v, (c, (fault, regs)) in enumerate(zip(cpus, expects)):
            if rc: break
            cpu = out['cpus'][v] if 'cpus' in out else out
            got = vm_fault(cpu)
            if fault is not None and got != fault: diffs.append(f'cpu{v} fault {got} != {fault} ({cpu["stop"]} {cpu["reason"]})')
            if fault is None and (cpu['stop'] != 'reached' or smp.num(cpu['rip']) != c['addr'] + len(c['code'])):
                diffs.append(f"cpu{v} stopped {cpu['stop']} {cpu['reason']} at {cpu['rip']}")
            for r, want in regs.items():
                if smp.num(cpu['gpr'][r]) != want: diffs.append(f"cpu{v} gpr{r} {cpu['gpr'][r]} != {want:#x}")
            # Every switch reached is one system transaction; resets: the controls written but CR3 (CR4) and the final
            # halt; each CR3 load a kept reset (its upper half holds no shadow; the lower half and the user space go).
            resets, kept = c['controls'] - c['cr3s'] + 1, c['cr3s']
            if cpu['stats']['shadow_resets'] != resets:
                diffs.append(f"cpu{v} shadow resets {cpu['stats']['shadow_resets']} != {resets}")
            if cpu['stats']['k1'].get('kept_resets') != kept:
                diffs.append(f"cpu{v} kept resets {cpu['stats']['k1'].get('kept_resets')} != {kept}")
            diffs += [f'cpu{v} ' + d for d in per_vcpu_checks(cpu)]
            if extra_checks: diffs += extra_checks(v, cpu)
        stats = out and [{k: (c['stats'] if 'cpus' in out else out['stats'])[k] for k in ('systems', 'retries', 'shadow_resets', 'flushes')}
                         for c in (out['cpus'] if 'cpus' in out else [out])]
        report.append({'name': label, 'max_block': limit[0] if limit else None, 'diffs': diffs, 'stats': stats})
        failures.extend(f"{label}{' (max-block 1)' if limit else ''}: {d}" for d in diffs)
        return out
    matrix = priv_matrix()
    for limit in ([], [1]):
        bad = len(failures)
        for name, case in matrix:
            c = dict(priv_cpu(0, 1, case['text'], case['wp']), i=0)
            run(f'matrix-{name}', [c], [priv_expect(c, case)], limit)
        for g in range(0, len(matrix), 4):
            group = matrix[g:g + 4]
            cpus = [dict(priv_cpu(i, len(group), case['text'], case['wp']), i=i) for i, (_, case) in enumerate(group)]
            run(f'matrix4-{g // 4}', cpus, [priv_expect(c, case) for c, (_, case) in zip(cpus, group)], limit)
        print(f"matrix ({len(matrix)} cases, 1 and 4 vCPUs){' max-block 1' if limit else ''}: {'ok' if len(failures) == bad else 'FAIL'}", flush=True)
        for name, (text, wp, expect) in named.items():
            for n in (1, 4):
                bad = len(failures)
                cpus = [dict(priv_cpu(i, n, text, wp), i=i) for i in range(n)]
                check = (lambda v, cpu: [] if smp.num(cpu['rflags']) == 0x202 else [f"cpu{v} alias store changed RFLAGS {cpu['rflags']}"]) if name.startswith('gs-new') else None
                run(f'{name}{n}', cpus, [expect(c) for c in cpus], limit, check)
                print(f"{name} at {n} vCPU(s){' max-block 1' if limit else ''}: {'ok' if len(failures) == bad else 'FAIL'}", flush=True)
        seen = {}
        for name, (text, expect, rounds) in loops.items():
            for n in (1, 4):
                bad = len(failures)
                cpus = [dict(priv_cpu(i, n, text), i=i) for i in range(n)]
                # 2 switches per round plus the CR3 load.
                check = lambda v, cpu, rounds=rounds: [] if cpu['stats']['systems'] == 2 * rounds + 1 else [f"systems {cpu['stats']['systems']} != {2 * rounds + 1}"]
                out = run(f'{name}-{n}', cpus, [expect(c) for c in cpus], limit, check)
                seen[name, n] = out and [c['stats']['retries'] for c in (out['cpus'] if 'cpus' in out else [out])]
                print(f"{name} at {n} vCPU(s){' max-block 1' if limit else ''}: {'ok' if len(failures) == bad else 'FAIL'} retries {seen[name, n]}", flush=True)
        # Shadow work does not grow with the number of CPL changes.
        for n in (1, 4):
            if seen.get(('loop10', n)) != seen.get(('loop1000', n)):
                failures.append(f"retries at 10 and 1000 rounds differ ({n} vCPUs{', max-block 1' if limit else ''}): {seen.get(('loop10', n))} {seen.get(('loop1000', n))}")
    for f in failures: print(f)
    write_results(a.out, [(r['name'] + (' (max-block 1)' if r['max_block'] else ''), r['diffs']) for r in report]
                  + [('loop-retries', [f for f in failures if f.startswith('retries at 10 and 1000')])])
    (a.out / 'privilege.json').write_text(json.dumps({'report': report, 'failures': failures}, indent=1, default=str) + '\n')
    return len(failures)


# ---- contain (S3h): containment and progress --------------------------------------------------------------------------
# The driver's code-shape option (admission's debug check), on for every mode but `contain` (main clears it there).
CODE_SHAPE = vm.CODE_SHAPE
LOOP = 'rip 0x100000\nbody 0x100000 ebfe\n'          # jmp $: a linked loop with no exit, in its own space
TEARDOWN = 'teardown: vcpus {n} joined {n} destroyed {n} vm_destroy 0 children none'
KILL_BOUND = 2                                        # seconds a compile-server-kill run may take (normally ~0.05)
SLACK = 5                                             # seconds a contain run may outlive its bound before it is killed


def chain_section(count=600, trips=3):
    """`count` distinct ADDs in a counted loop: at block size 1 with a small code cache it fills the cache (flushes, with
    links) and makes many compile requests."""
    code = ref.assemble('\n'.join([f'mov ecx, {trips}', '1:'] + [f'add rax, {0x10000 + 977 * i:#x}' for i in range(count)] + ['dec ecx', 'jnz 1b']))
    return f'rip 0x100000\ncode {code.hex()}\n'


def tamper_kinds(fixture):
    """Every run-time tamper of the driver: (name, driver options for the tampered vCPU, its section, its expected halt).
    `--tamper-after` is not here: it corrupts after every vCPU stopped (the host self-check, run_slice2_probes.py), and
    so is a corrupted linked word since U3 (nothing reads one back before a flush: `--tamper-after word` there)."""
    system = 'rip 0x100000\ncpl 0\ncode ' + ref.assemble('mov rax, cr0\nnop').hex() + '\n'
    load = 'rip 0x100000\ncode ' + ref.assemble('mov rax, qword ptr [0x200000]\nnop').hex() + '\nmemory 0x200000 0102030405060708\n'
    return [('forge-exit', ['--forge-exit'], fixture, 'bad_reply'),
            ('offset', ['--tamper', 'offset'], fixture, 'bad_reply'),
            ('next-page', ['--tamper', 'next-page'], fixture, 'bad_reply'),
            ('system', ['--tamper', 'system'], system, 'bad_reply'),
            ('site', ['--tamper', 'site'], load, 'unknown_abort'),
            ('site-kind', ['--tamper', 'site-kind'], load, 'site_mismatch'),
            ('dispatch', ['--tamper', 'dispatch'], fixture, 'bad_reply'),
            ('target', ['--tamper', 'target'], fixture, 'bad_reply'),
            # Not LOOP: its entry word is its exit's link point, which the reply check refuses (bad_reply) once forged.
            ('forge-stop', ['--kicks', 1, '--forge-stop'], fixture, 'bad_stop'),
            # EL0 isolation by hardware (E2, E3): words forged over the first block's entry after admission. With the
            # code-shape check off (contain's setting) admission's object validation alone would still refuse most of
            # them (x28 operands, branches, svc); the system words that name no x25/x28 it would admit as unknown words,
            # which the hardware traps. Either way the defence measured here is the hardware's.
            *[(f'el0-{name}', ['--forge-entry', words], fixture, stop) for name, words, stop in EL0_FORGED]]


# Forged block entries (name, A64 words, expected halt): system instructions trap at EL0 (ESR classes 0x00, 0x01,
# 0x18); loads, stores and branches into the private window (the EL1-only frame alias and the former guest-state alias
# by movz/movk; `adr` names the execute-only code area) or into the guest-state alias's slot (G1: `sub x0, x28, #0x1000`
# names the unmapped page below the alias; a branch to x28 is a fetch from the alias, EL0 data, never executable) abort
# there.
EL0_FORGED = [('msr-daifset', 'd50342df', 'trapped'), ('msr-ttbr0', 'd5182000', 'trapped'),
              ('mrs-sctlr', 'd5381000', 'trapped'), ('mrs-ctr', 'd53b0020', 'trapped'), ('tlbi', 'd508871f', 'trapped'),
              ('dc-civac', 'd50b7e20', 'trapped'), ('ic-ivau', 'd50b7520', 'trapped'), ('eret', 'd69f03e0', 'trapped'),
              ('wfi', 'd503207f', 'trapped'), ('hvc', 'd4000002', 'trapped'),
              # The debug channel (MDSCR_EL1.TDCC), counters and timers (CNTKCTL_EL1: only EL0VCTEN since perf chunk 15, so
              # the physical count and both timers trap; the virtual count is EL0-readable, the inline RDTSC's), DC ZVA
              # (SCTLR_EL1.DZE).
              ('mrs-mdccsr', 'd5330100', 'trapped'), ('msr-dbgdtrtx', 'd5130500', 'trapped'), ('mrs-dbgdtrrx', 'd5330500', 'trapped'),
              ('mrs-cntpct', 'd53be020', 'trapped'), ('msr-cntv-ctl', 'd51be320', 'trapped'), ('mrs-cntv-cval', 'd53be340', 'trapped'),
              ('msr-cntp-ctl', 'd51be220', 'trapped'), ('msr-cntkctl', 'd518e100', 'trapped'), ('dc-zva', 'd50b743c', 'trapped'), ('mrs-pmccntr', 'd53b9d00', 'trapped'),
              # A literal exit to a RIP none of the block's link points targets: the linker's own check.
              ('link-forged', 'd2824680,d4000021', 'bad_link'),
              # x28 is the guest-state page's EL0 alias (G1: EL0 may read and write it, abi GUEST_STATE_VA, outside the
              # window); its EL1-only alias (abi FRAME_VA = PRIVATE + 0x23000) and the former EL0 alias (PRIVATE + 0x24000,
              # now unmapped) stay unreachable, and so does the rest of the alias's slot.
              ('load-frame', 'd2860000,f2a80040,f2d00000,f940001f', 'private_access'),
              ('store-frame', 'd2860000,f2a80040,f2d00000,f900001c', 'private_access'),
              ('branch-frame', 'd2860000,f2a80040,f2d00000,d61f0000', 'private_access'),
              ('load-old-alias', 'd2880000,f2a80040,f2d00000,f940001f', 'private_access'),
              ('store-old-alias', 'd2880000,f2a80040,f2d00000,f900001c', 'private_access'),
              ('load-slot', 'd1400780,f940001f', 'private_access'), ('store-slot', 'd1400780,f900001c', 'private_access'),
              ('branch-alias', 'd61f0380', 'private_access'), ('read-code', '10000000,f9400000', 'private_access'),
              # M1: the guest-RAM alias (abi GUEST_RAM_VA = PRIVATE + 1 GiB, x0 by movz/movk) is EL1-only too.
              ('load-ram-alias', 'd2b00000,f2d00000,f940001f', 'private_access'),
              ('store-ram-alias', 'd2b00000,f2d00000,f900001f', 'private_access')]


# Tampers whose section is a single instruction at 0x100000 with all GPRs 0: the vCPU halted before its first
# instruction ran.
AT_START = ('site', 'site-kind', 'system')


def halted_state(name, section, cpu):
    """The tampered vCPU's banked state (contracts 56, 58: a defence halts before any effect, nothing fabricated): the
    FEX frame intact; for AT_START tampers the start state (rip 0x100000, every GPR 0), for the others a block boundary
    the run reached: the entry of a block it translated, or the section's end (a forged exit is refused at the reply of
    the forged block, banked at its entry)."""
    problems = [] if cpu['frame_intact'] else ['FEX frame changed']
    rip = smp.num(cpu['rip'])
    if name == 'el0-link-forged':  # the linker banks the exit's state, the forged RIP (0x1234) included, and halts
        return problems + ([] if rip == 0x1234 else [f"banked rip {cpu['rip']}, want the forged 0x1234"])
    end = 0x100000 + len(re.search(r'(?:code|body 0x100000) ([0-9a-f]+)', section).group(1)) // 2
    if name in AT_START:
        if rip != 0x100000 or any(smp.num(g) for g in cpu['gpr']):
            problems.append(f"banked rip {cpu['rip']} gpr {cpu['gpr']}, want rip 0x100000 and every GPR 0")
    elif rip not in {smp.num(r) for r in cpu['block_rips']} | {end}:
        problems.append(f"banked rip {cpu['rip']} is no block boundary of the run ({len(cpu['block_rips'])} blocks, end {end:#x})")
    return problems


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


def spin_program(iterations):
    """vCPU 0 waits in a linked loop for a flag vCPU 1 raises after `iterations` rounds of a delay loop (no exits in
    either): a guest that legitimately spins for as long as the delay takes."""
    t0 = programs.cc_wait(programs.CC_GEN, 1, 'w')
    t1 = f'    mov rcx, {iterations}\n.x: dec rcx\n    jnz .x\n    mov qword [0x{programs.CC_GEN:x}], 1\n'
    return programs.cc_program('spin', 2, [t0, t1], [])


def cmd_contain(a, host, runtime):
    """See the module docstring (`contain`)."""
    import time
    fixtures, expected = slice1_corpus(a.out)
    fixture = vm.description(fixtures[0])
    report, failures, fresh_runs = {k: [] for k in ('tamper', 'unacked', 'compiler', 'stall', 'spin', 'legit', 'fresh')}, [], [0]
    wd = a.watchdog_ms

    def run(label, text, extra, bound, sets=()):
        """One process, killed if it outlives its bound by SLACK seconds (a hang is then a diff, not a stuck harness)."""
        t = time.monotonic()
        rc, out, err = driver(host, runtime, a.fexc, text, a.out / 'work' / label, extra, timeout=bound + SLACK, launch=a.launch, sets=sets)
        return rc, out, err, time.monotonic() - t

    def teardown(n, err):
        return [] if TEARDOWN.format(n=n) in err else [f'no clean teardown line: {err.strip()[-300:]}']

    def fresh(n, after):
        """A fresh process right after a failure: n fixture programs (rotated) on n vCPUs, each must match QEMU."""
        i = fresh_runs[0]; fresh_runs[0] += 1
        ps = [fixtures[(i * 4 + v) % len(fixtures)] for v in range(n)]
        rc, out, err, secs = run(f'fresh-{after}', ''.join('cpu\n' + vm.description(p) for p in ps), [], 10)
        diffs = [f'driver exit {rc}: {err.strip()[-300:]}'] if rc else []
        for v, p in enumerate(ps if not rc else []):
            outcome, d = vm.evaluate(p, expected[p['name']], out['cpus'][v])
            if outcome != 'match' or per_vcpu_checks(out['cpus'][v]): diffs.append(f"cpu{v} {p['name']}: {outcome} {d} {per_vcpu_checks(out['cpus'][v])}")
        diffs += teardown(n, err)
        report['fresh'].append({'after': after, 'n': n, 'programs': [p['name'] for p in ps], 'diffs': diffs, 'seconds': round(secs, 2)})
        return [f'fresh after {after}: {d}' for d in diffs]

    def judge(n, rc, out, err, secs, want, bound):
        """want[v] = (stop, reason prefix); the run must exit 0, tear down cleanly and end within `bound` seconds."""
        diffs = [f'driver exit {rc}: {err.strip()[-300:]}'] if rc else []
        stops = [(c['stop'], c['reason']) for c in out['cpus']] if out else None
        if out and not all(s == w[0] and r.startswith(w[1]) for (s, r), w in zip(stops, want)): diffs.append(f'stops {stops}, want {want}')
        diffs += teardown(n, err)
        if secs > bound: diffs.append(f'took {secs:.1f} s (bound {bound} s)')
        return stops, diffs

    # 1 and 4: every tamper on every vCPU at N = 1..4 (the others in linked loops); the tampered vCPU halts, the others are
    # cancelled, all joined, the VM destroyed; then a fresh process.
    for name, extra, section, reason in tamper_kinds(fixture):
        for n in a.cpus_contain:
            for v in range(n):
                text = ''.join('cpu\n' + (section if w == v else LOOP) for w in range(n))
                kick = ['--kick-vcpu', v] if name == 'forge-stop' else []
                label = f'{name}-n{n}-v{v}'
                rc, out, err, secs = run(label, text, extra + kick + ['--tamper-vcpu', v], 10)
                want = [('resident', reason) if w == v else ('cancelled', '') for w in range(n)]
                stops, diffs = judge(n, rc, out, err, secs, want, 10)
                if out and name != 'forge-exit' and not out['cpus'][v]['tampered']: diffs.append('not tampered')
                if out: diffs += halted_state(name, section, out['cpus'][v])
                diffs += fresh(n, label)
                report['tamper'].append({'label': label, 'stops': stops, 'seconds': round(secs, 2), 'diffs': diffs})
                print(f"{label}: {'ok' if not diffs else 'FAIL ' + '; '.join(diffs)[:300]} ({secs:.2f} s)", flush=True)
                failures += [f'{label}: {d}' for d in diffs]

    # 2: a peer that never answers a shootdown: its doorbells are disabled, so it never stops or drains, and its own
    # watchdog is off (a live peer); a host kicker rings it every millisecond, unheard. Control: the same untampered.
    for k in (1, 2, 3):
        prog = unacked_program(4, k)
        kicks = ['--kick-vcpu', k, '--kicks', 100_000, '--kick-every-us', 1000, *program_harness.watchdog_ms(wd)]
        if k == 1:
            want = expected_state(prog)
            rc, out, err, secs = run('unacked-control', smp_description(prog), kicks, wd / 1000 + 5)
            diffs = [f'driver exit {rc}: {err.strip()[-300:]}'] if rc else judge_smp(prog, want, out, [None] * 4)
            if out and out['cpus'][0]['stats']['shootdowns'] < 1: diffs.append('vCPU 0 shot nothing down')
            diffs += teardown(4, err)
            report['unacked'].append({'label': 'control', 'diffs': diffs, 'shootdowns': out and out['cpus'][0]['stats']['shootdowns']})
            print(f"unacked control: {'ok' if not diffs else 'FAIL ' + '; '.join(diffs)[:300]}", flush=True)
            failures += [f'unacked control: {d}' for d in diffs]
        label = f'unacked-v{k}'
        rc, out, err, secs = run(label, smp_description(prog), kicks + ['--ignore-kicks', '--tamper-vcpu', k], wd / 1000 + 5)
        want = [('watchdog', 'resident pc=') if w == 0 else ('cancelled', '') if w == k else ('reached', '') for w in range(4)]
        stops, diffs = judge(4, rc, out, err, secs, want, wd / 1000 + 5)
        if stops and f'shadows_asked=[{k}]' not in stops[0][1]: diffs.append(f'vCPU {k} not named as the peer asked')
        # Its doorbell was rung, stayed pending (disabled) and never interrupted it.
        kk = out and out['cpus'][k]['kicks']
        if kk and not (kk['issued'] >= 1 and kk['pending'] and kk['irqs'] == 0): diffs.append(f'vCPU {k} kicks {kk}')
        diffs += fresh(4, label)
        report['unacked'].append({'label': label, 'stops': stops, 'seconds': round(secs, 2), 'diffs': diffs})
        print(f"{label}: {'ok' if not diffs else 'FAIL ' + '; '.join(diffs)[:300]} {stops and stops[0]} ({secs:.2f} s)", flush=True)
        failures += [f'{label}: {d}' for d in diffs]

    # 3: vCPU k's compile server dies mid-run (killed before its 51st request): the run fails at once (KILL_BOUND, far
    # below the peers' watchdogs) naming the cause; `--kill-reps R` repeats each case (a fresh process after the first only).
    # `chain_section()` uses 1-exec cold blocks specifically to hit 50+ FEX requests, so Tier-0 must stay off here.
    fex_only = tklaunch.sets({'debug.translation.tier0_k': 0})
    for k, rep in ((k, rep) for k in (1, 2, 3) for rep in range(a.kill_reps)):
        label = f'compiler-v{k}' + (f'-r{rep}' if rep else '')
        text = ''.join('cpu\n' + (chain_section() if w == k else LOOP) for w in range(4))
        rc, out, err, secs = run(label, text, ['1', '--kill-compiler', 50, '--tamper-vcpu', k], 10, sets=fex_only)
        diffs = [] if rc == 1 and out is None else [f'driver exit {rc}, want 1']
        if f'owner {k}: fexc --serve (pid' not in err or 'signal: 9' not in err: diffs.append(f'cause not named: {err.strip()[-300:]}')
        diffs += teardown(4, err) + ([f'took {secs:.1f} s (bound {KILL_BOUND} s)'] if secs > KILL_BOUND else [])
        diffs += fresh(4, label) if not rep else []
        if rep and not diffs: continue
        report['compiler'].append({'label': label, 'stderr': err.strip()[-600:], 'seconds': round(secs, 2), 'diffs': diffs})
        print(f"{label}: {'ok' if not diffs else 'FAIL ' + '; '.join(diffs)[:300]} ({secs:.2f} s)", flush=True)
        failures += [f'{label}: {d}' for d in diffs]

    # 3: vCPU k's compile server stops answering (SIGSTOP before its 51st request): the request's deadline kills it and the
    # run fails the same way, naming the vCPU, the server and the deadline.
    cd = a.compile_deadline_ms
    for k in (1, 2, 3):
        label = f'stall-v{k}'
        text = ''.join('cpu\n' + (chain_section() if w == k else LOOP) for w in range(4))
        rc, out, err, secs = run(label, text, ['1', '--stall-compiler', 50, '--tamper-vcpu', k, '--compile-deadline-ms', cd], cd / 1000 + 5, sets=fex_only)
        diffs = [] if rc == 1 and out is None else [f'driver exit {rc}, want 1']
        if f'owner {k}: fexc --serve (pid' not in err or f'no reply within {cd / 1000:g}s' not in err or 'signal: 9' not in err:
            diffs.append(f'cause not named: {err.strip()[-300:]}')
        diffs += teardown(4, err) + ([f'took {secs:.1f} s'] if secs > cd / 1000 + 5 else [])
        diffs += fresh(4, label)
        report['stall'].append({'label': label, 'stderr': err.strip()[-600:], 'seconds': round(secs, 2), 'diffs': diffs})
        print(f"{label}: {'ok' if not diffs else 'FAIL ' + '; '.join(diffs)[:300]} ({secs:.2f} s)", flush=True)
        failures += [f'{label}: {d}' for d in diffs]

    # 5: the watchdog contains a guest loop that never ends (vCPU v; the others run fixtures to their ends).
    for v in range(4):
        label = f'spin-v{v}'
        ps = [fixtures[(v + w) % len(fixtures)] for w in range(4)]
        text = ''.join('cpu\n' + (LOOP if w == v else vm.description(ps[w])) for w in range(4))
        rc, out, err, secs = run(label, text, program_harness.watchdog_ms(wd), wd / 1000 + 5)
        want = [('watchdog', 'guest pc=') if w == v else ('reached', '') for w in range(4)]
        stops, diffs = judge(4, rc, out, err, secs, want, wd / 1000 + 5)
        for w in range(4 if out else 0):
            if w != v and vm.evaluate(ps[w], expected[ps[w]['name']], out['cpus'][w])[0] != 'match': diffs.append(f'cpu{w} does not match')
        diffs += fresh(4, label)
        report['spin'].append({'label': label, 'stops': stops, 'seconds': round(secs, 2), 'diffs': diffs})
        print(f"{label}: {'ok' if not diffs else 'FAIL ' + '; '.join(diffs)[:300]} ({secs:.2f} s)", flush=True)
        failures += [f'{label}: {d}' for d in diffs]

    # A guest that legitimately spins (and computes) longer than a tight budget: the watchdog reports a guest stop; with
    # the default budget the same program reaches its end on both vCPUs.
    prog = spin_program(a.spin_iterations)
    for budget, ok_stop in ((300, 'watchdog'), (10_000, 'reached')):
        rc, out, err, secs = run(f'legit-{budget}', smp_description(prog), program_harness.watchdog_ms(budget), budget / 1000 + 5)
        stops = [(c['stop'], c['reason']) for c in out['cpus']] if out else None
        diffs = [f'driver exit {rc}: {err.strip()[-300:]}'] if rc else []
        if ok_stop == 'reached' and stops != [('reached', '')] * 2: diffs.append(f'stops {stops}')
        if ok_stop == 'watchdog' and not (stops and any(s == 'watchdog' and r.startswith('guest pc=') for s, r in stops)
                                          and all(s in ('watchdog', 'cancelled') for s, _ in stops)):
            diffs.append(f'stops {stops}')
        diffs += teardown(2, err)
        report['legit'].append({'budget_ms': budget, 'stops': stops, 'seconds': round(secs, 2), 'diffs': diffs})
        print(f"legit spin, watchdog {budget} ms: {'ok' if not diffs else 'FAIL ' + '; '.join(diffs)[:300]} {stops} ({secs:.2f} s)", flush=True)
        failures += [f'legit spin {budget} ms: {d}' for d in diffs]

    # 5: progress under sustained cross-vCPU code writes and while a peer misses on a finishing vCPU's page (coherence).
    if not a.no_progress:
        bad, report['progress'] = coherence_runs(a, host, runtime, ['mutual', 'data', 'rewrite', 'stale', 'finish'])
        failures += bad
    for f in failures: print(f)
    print(f"fresh-process controls: {len(report['fresh'])}, failing {sum(bool(r['diffs']) for r in report['fresh'])}")
    write_failure_results(a.out, report_names(report), failures)
    (a.out / 'contain.json').write_text(json.dumps({'report': report, 'failures': failures}, indent=1, default=str) + '\n')
    return len(failures)


def cmd_tier0_wait_flush(a, host, runtime):
    """Store flush reclamation while vCPU 0 stops in svc #PROMOTE / tier0_wait."""
    sync = 0x120000
    t0_base, t0_count, t0_insns, t0_rounds = 0x140000, 64, 48, 17
    l2_base, l2_count = 0x160000, 128
    code0, code1 = 0x100000, 0x110000
    t0_body = (b'\x41\x83\xc0\x01' * t0_insns + b'\xc3' + b'\x90' * 256)[:256] * t0_count
    l2_body = (b'\x49\xff\xc7\xc3' + b'\x90' * 12) * l2_count
    c0 = ref.assemble(
        f'1: pause\n'
        f'cmp qword ptr [{sync:#x}], 1\n'
        f'jne 1b\n'
        f'xor r8d, r8d\n'
        f'mov rbx, {t0_base:#x}\n'
        f'mov r12d, {t0_count}\n'
        f'2: mov r13d, {t0_rounds}\n'
        f'3: mov rax, rbx\n'
        f'call rax\n'
        f'dec r13d\n'
        f'jnz 3b\n'
        f'add rbx, 0x100\n'
        f'dec r12d\n'
        f'jnz 2b\n'
        f'mov qword ptr [{sync + 8:#x}], 1\n'
    )
    c1 = ref.assemble(
        f'xor r15d, r15d\n'
        f'mov qword ptr [{sync:#x}], 1\n'
        f'1: mov rbx, {l2_base:#x}\n'
        f'mov ecx, {l2_count}\n'
        f'2: mov rax, rbx\n'
        f'call rax\n'
        f'add rbx, 16\n'
        f'dec ecx\n'
        f'jnz 2b\n'
        f'cmp qword ptr [{sync + 8:#x}], 1\n'
        f'jne 1b\n'
    )
    text = (
        f'identity\n'
        f'region {sync:#x} 0x2000\n'
        f'body {code0:#x} {c0.hex()}\n'
        f'body {code1:#x} {c1.hex()}\n'
        f'body {t0_base:#x} {t0_body.hex()}\n'
        f'body {l2_base:#x} {l2_body.hex()}\n'
        f'cpu\nrip {code0:#x}\ncpl 0\nrflags 0x2\nif 0\n'
        f'gpr 0 0 0 0 {sync + 0x1000:#x} 0 0 0 0 0 0 0 0 0 0 0\n'
        f'cpu\nrip {code1:#x}\ncpl 0\nrflags 0x2\nif 0\n'
        f'gpr 0 0 0 0 {sync + 0x1800:#x} 0 0 0 0 0 0 0 0 0 0 0\n'
    )
    ends = [code0 + len(c0), code1 + len(c1)]
    sets = tklaunch.sets({
        'machine.shared_code_mib': 126,
        'debug.store.region_chunks': 4,
        'debug.store.record_limit': 524288,
        'debug.store.l2_limit': 64,
        'debug.translation.check_links': True,
    })
    work = a.out / 'work' / 'tier0-wait-flush'
    rc, out, err = driver(
        host, runtime, a.fexc, text, work, ['--compile-deadline-ms', '30000'],
        timeout=20, launch=a.launch, sets=sets,
    )
    problems = []
    if rc != 0 or not out:
        problems.append(f'driver exit {rc}: {err.strip()[-600:]}')
    else:
        cpus = out.get('cpus') or [out]
        for v, c in enumerate(cpus):
            if c['stop'] != 'reached' or smp.num(c['rip']) != ends[v]:
                problems.append(f"cpu{v} stopped {c['stop']} {c['reason']} at {c['rip']} (end {ends[v]:#x})")
            problems += [f'cpu{v} {p}' for p in per_vcpu_checks(c) if 'host requests' not in p]
        ok_chk, bad_chk = err.count('check_links ok'), err.count('check_links FAILED')
        if bad_chk or ok_chk != 2:
            problems.append(f'check_links: {ok_chk} of 2 vCPUs ok, {bad_chk} failed')
        r8 = smp.num(cpus[0]['gpr'][8])
        r15 = smp.num(cpus[1]['gpr'][15])
        want_r8 = t0_count * t0_rounds * t0_insns
        if r8 != want_r8:
            problems.append(f'cpu0 r8={r8}, want {want_r8}')
        if r15 < l2_count:
            problems.append(f'cpu1 r15={r15}, want >= {l2_count}')
        flushes = sum(c['stats']['flushes'] for c in cpus)
        l2_resets = sum(c['stats']['k1']['unified']['resets']['l2'] for c in cpus)
        compiled = sum(c['stats']['k1']['tier0']['blocks_compiled'] for c in cpus)
        triggered = sum(c['stats']['k1']['tier0']['promotes_triggered'] for c in cpus)
        dropped = sum(c['stats']['k1']['tier0']['promotes_dropped'] for c in cpus)
        installed = sum(c['stats']['k1']['tier0']['promotes_installed'] for c in cpus)
        if flushes < 2 or l2_resets < 1:
            problems.append(f'flushes={flushes} l2_resets={l2_resets}, want >= 2 and >= 1')
        if compiled < 1 or triggered < 1 or dropped < 1 or installed < 1:
            problems.append(f'tier0 compiled={compiled} triggered={triggered} dropped={dropped} installed={installed}, want >= 1 each')
        print(
            f"tier0-wait-flush: {'ok' if not problems else 'FAIL ' + '; '.join(problems)} "
            f"(flushes={flushes} l2_resets={l2_resets} compiled={compiled} triggered={triggered} dropped={dropped} installed={installed})",
            flush=True,
        )
    write_results(a.out, [('tier0-wait-flush', problems)])
    (a.out / 'tier0_wait_flush.json').write_text(json.dumps({'problems': problems}, indent=1) + '\n')
    return len(problems)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('mode', choices=['corpora', 'smp', 'litmus', 'limits', 'kicks', 'system', 'compat', 'compat-limits', 'compat-smp-limits', 'coherence', 'sharedpt', 'contain', 'privilege', 'delivery', 'events', 'tier0-wait-flush'])
    ap.add_argument('--fexc', type=pathlib.Path, required=True)
    ap.add_argument('--out', type=pathlib.Path, required=True)
    ap.add_argument('--launch', type=pathlib.Path, help="the case's launch file (the framework's `{launch}`)")
    ap.add_argument('--cpus', type=int, nargs='+', default=[2, 3, 4])
    ap.add_argument('--max-block', type=int)
    ap.add_argument('--parallel', type=int, default=1)
    ap.add_argument('--seed', type=int, default=20261027)
    raw = RAW_ROOT
    flow = [raw / 's2d/corpus/programs.json', raw / 's2d/corpus/expected.json']
    ap.add_argument('--flow', type=pathlib.Path, nargs=2, default=flow if all(f.exists() for f in flow) else None)
    ap.add_argument('--no-faults', action='store_true')
    ap.add_argument('--qemu', action='store_true', help='smp: also compare with a pinned QEMU system-mode run')
    ap.add_argument('--families', type=lambda s: s.split(','))
    ap.add_argument('--variants', type=lambda s: s.split(','))
    ap.add_argument('--k', type=int, default=25_000, help='litmus: iterations per run')
    ap.add_argument('--runs', type=int, default=4, help='litmus: runs per cell')
    ap.add_argument('--control', choices=['drop-fence', 'drop-lock'])
    ap.add_argument('--programs', type=lambda s: s.split(','))
    ap.add_argument('--reps', type=int, default=1)
    ap.add_argument('--kicks', type=int, help='kicks per vCPU (kicks: default 10000; corpora: off unless given)')
    ap.add_argument('--iterations', type=int, default=400_000_000, help='hot-loop iterations per vCPU (kicks)')
    ap.add_argument('--rep-iterations', type=int, default=3000, help='REP-string rounds per vCPU (kicks, I2)')
    ap.add_argument('--adversarial-iterations', type=int, default=2_000_000, help='adversarial rounds per vCPU (kicks)')
    ap.add_argument('--jitter-us', type=int, default=40, help='adversarial kicks: random extra delay 0..J us after each stop')
    ap.add_argument('--cpus-contain', type=int, nargs='+', default=[1, 2, 3, 4], help='contain: N for the tamper matrix')
    ap.add_argument('--watchdog-ms', type=int, default=1000, help='contain: the watchdog of the runs that must hit it')
    ap.add_argument('--compile-deadline-ms', type=int, default=2000, help='contain: the compile deadline of the stalled-server runs')
    ap.add_argument('--spin-iterations', type=int, default=1_500_000_000, help='contain: the legitimate spin delay loop')
    ap.add_argument('--no-progress', action='store_true', help='contain: skip the coherence progress programs')
    ap.add_argument('--kill-reps', type=int, default=1, help='contain: runs of each compile-server-kill case (stress)')
    a = ap.parse_args()
    if a.mode == 'sharedpt' and '--cpus' not in sys.argv: a.cpus = [2, 4]
    a.out.mkdir(parents=True, exist_ok=True)
    host, runtime = program_harness.release_build()
    if a.mode == 'contain':
        global CODE_SHAPE
        CODE_SHAPE = []   # containment holds with object validation alone (the host's default)
    if a.mode == 'kicks' and a.kicks is None: a.kicks = 10_000
    failed = {'corpora': cmd_corpora, 'smp': cmd_smp, 'litmus': cmd_litmus, 'limits': cmd_limits, 'kicks': cmd_kicks, 'system': cmd_system, 'compat': cmd_compat, 'compat-limits': cmd_compat_limits, 'compat-smp-limits': cmd_compat_limits, 'coherence': cmd_coherence, 'sharedpt': cmd_sharedpt, 'contain': cmd_contain, 'privilege': cmd_privilege, 'delivery': cmd_delivery, 'events': cmd_events, 'tier0-wait-flush': cmd_tier0_wait_flush}[a.mode](a, host, runtime)
    print('failures:', failed)
    sys.exit(1 if failed else 0)


if __name__ == '__main__':
    testenv.require_framework(__file__)
    main()
