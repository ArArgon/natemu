#!/usr/bin/env python3
"""Stops by the private tail (docs/restructure/shared-code-plan.md section 5 and chunk 3, the `shared-stop` case): the K1
programs (tests/system/run_k1.py, natemu only) under the resident's stop tests (`NATEMU_STOP_TEST`,
`cache::Control::stop_test`). At every block entry from the resident, generated code runs 1 to 48 instructions by software
step (one more each round) and then takes a doorbell exactly as an IRQ there: in a block (its hot copy or its code), at a
probing split stub, in a shared probe (the probe's return moved into the tail), in the dispatcher, at
a block's first word or an exit word. From a tail on, every word is stepped and checked to be the tail's (or a probe's
returning into it) until the stop is taken: a stop lost (a stop word missing, a return not moved) halts `bad_stop`. On odd
rounds a second doorbell a few steps later finds the vCPU in the tail already (merged, nothing built); every eighth round
the block is killed just before (`cache::invalidate` of its page: a peer's write as its drain sees it), so a stop is
taken in a dead block; and once in eight rounds the stop is left wanted outside a tail (as the PIC study's `svc` test leaves
it), so a resume mid-block builds the tail. Each stop's RIP and state are the exit's, so every program must give exactly its
values (k1_expected, the QEMU-decided states), at block sizes default and 1 and at 2 and 4 vCPUs.

- `tail`: every stop by the tail. Required over the runs (`natemu_abi::execution::cache::tail` counters): tails built (at
  a doorbell and at a resume), stops at a tail's stop word, doorbells in the tail, tails of dead blocks, of blocks with a REP string's self-exit, a
  probing split stub and a link linked in its `svc` word (L-s), probe returns moved, stops at an exit word; no tail refused
  and no fallback step.
- `step`: every tail refused, so each stop is the fallback's: a software step from the doorbell's word to the block's next
  exit (or its entry into the resident). Required: refusals, fallback steps, stops at an exit word, no tail built.
- `flush`: stop at a site in a relocated PIC instance, flush on the first tail abort and check the exact recovered RIP
  before re-fetching the guest instruction. The separate shared-stop-flush case selects the two fault programs.
- `rep-entry`: take a real doorbell at the full entry of a shared block starting with REP.

    tests/system/run_stop.py --fexc FEXC --out DIR [--cpus 2 4] [--modes tail,step] [--programs a,b]

Run by tools/natemu-test (tests/system/family.toml), which holds the VM lock; exit 1 on any failure."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import argparse, json, os, subprocess

ROOT = pathlib.Path(__file__).resolve().parents[2]
# `natemu_abi::execution::cache::tail`.
BUILT, AT_RESUME, PROBE, DEAD, REP, RUN, SVC_LINKED, SPLIT, STOPS, IN_TAIL, REFUSED, AT_EXIT, TEST, STEPS, FLUSH_AT_ABORT, REP_SCHEDULE, FP_RERUN, REP_LAST = range(18)
NAMES = ('built', 'at_resume', 'probe', 'dead', 'rep', 'run', 'svc_linked', 'split', 'stops', 'in_tail', 'refused', 'at_exit',
         'test', 'steps', 'flush_at_abort', 'rep_schedule', 'fp_rerun', 'rep_last')
# Probing split stubs (probe-*), REP strings (pic-rep*), links in `svc` words and checked links (pic-*), links kept and
# cut across TLB events and writes (the rest).
PROGRAMS = 'probe-copy,probe-share,pic-rep,pic-repexit,pic-two,pic-twosrc,pic-xm,pic-write,pic-xwrite,cr3-link,remap-link,local-write,kill-out'
# (counter, at least) per mode; (counter, at most).
LEAST = {
    'tail': [(BUILT, 1), (AT_RESUME, 1), (STOPS, 1), (IN_TAIL, 1), (DEAD, 1), (REP, 1), (SPLIT, 1), (SVC_LINKED, 1), (PROBE, 1), (AT_EXIT, 1), (TEST, 1)],
    'flush': [(FLUSH_AT_ABORT, 1)],
    'rep-entry': [(REP_SCHEDULE, 1)],
    'step': [(REFUSED, 1), (STEPS, 1), (AT_EXIT, 1), (TEST, 1)],
}
MOST = {'rep-entry': [(REFUSED, 0)], 'flush': [(REFUSED, 0)], 'tail': [(REFUSED, 0), (STEPS, 0)], 'step': [(BUILT, 0), (STOPS, 0)]}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--fexc', required=True)
    ap.add_argument('--out', type=pathlib.Path, required=True)
    ap.add_argument('--cpus', nargs='+', default=['2', '4'])
    ap.add_argument('--modes', default='tail,step')
    ap.add_argument('--programs', default=PROGRAMS, help="run_k1.py's --programs")
    a = ap.parse_args()
    a.out.mkdir(parents=True, exist_ok=True)
    failed, results = [], []
    for mode in a.modes.split(','):
        out = a.out / mode
        env = dict(os.environ, NATEMU_STOP_TEST=mode)
        rc = subprocess.run([sys.executable, str(ROOT / 'tests/system/run_k1.py'), '--fexc', a.fexc, '--out', str(out),
                             '--cpus', *a.cpus, '--programs', a.programs],
                            env=env, stdout=open(a.out / f'{mode}.log', 'w'), stderr=subprocess.STDOUT).returncode
        k1 = out / 'k1.json'
        report = json.loads(k1.read_text())['report'] if k1.exists() else []
        tails = [s['k1']['tail'] for r in report for s in r.get('stats') or [] if s and 'k1' in s]
        total = [sum(t[i] for t in tails) for i in range(len(NAMES))]
        problems = [f"{r['name']}{' (max-block 1)' if r['max_block'] else ''}: {p}" for r in report for p in r['problems']]
        bad = []
        if rc != 0 or problems or not report:
            bad.append(f'run_k1 exit {rc}, {len(report)} runs, {len(problems)} problems (first: {problems[:3]})')
        bad += [f'tail counter {NAMES[k]} {total[k]}, want at least {m}' for k, m in LEAST[mode] if total[k] < m]
        bad += [f'tail counter {NAMES[k]} {total[k]}, want at most {m}' for k, m in MOST[mode] if total[k] > m]
        print(f"{mode}: {'FAIL ' + '; '.join(bad) if bad else 'ok'} ({len(report)} runs; "
              f"{', '.join(f'{n} {v}' for n, v in zip(NAMES, total))})", flush=True)
        failed += [mode] * bool(bad)
        results.append((mode, bad))
    (a.out / 'results.json').write_text(json.dumps({'results': [{'name': m, 'outcome': 'fail' if b else 'match', 'diffs': b} for m, b in results]}) + '\n')
    return int(bool(failed))


if __name__ == '__main__':
    testenv.require_framework(__file__)
    sys.exit(main())
