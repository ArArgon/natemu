#!/usr/bin/env python3
"""U5's comparison of a prototype run with a baseline run (docs/restructure/kde-desktop-plan.md U5, "The loop, as run").

    tests/bench/loop_compare.py PROTOTYPE_RUN BASELINE_RUN [--case CASE ...]

Each RUN is a framework run folder (`.natemu/runs/<id>`, or its path on another Mac's disk copied whole). It reads only
what the framework wrote there: `run.json` (the selection and checkout), `result.json` (the run's exit) and each case's
folder `bench/<machine id>/<case>/` (`result.json` of the desktop case, `bench.jsonl` of a guest benchmark). Every case
present in both runs is compared, or only those --case names (its files are in its one group's folder, or in the case's own in older runs):

- `desktop-kde-browser-profile` (and its other `run_desktop.py` cases): boot 1's seconds, the cold rows
  (`session:shell`, `session:idle-ready`, the browsers' first and second starts), Speedometer, each bucket's vCPU-seconds
  over the boot (`perf`), `cpu_ns`, the K1 counters, and the unified store's counters (`perf.unified`, run_desktop.py);
- `guest-build`, `guest-hackbench`, `guest-locks`: pass 1, pass 2 and the total (`wall_s`, `wall2_s`, `total_s`), and
  their counters (cold exits, stack checks, FP traps; `unified` when the record has it).

Each line gives the baseline, the prototype, the difference and the case's known noise on the Mac mini M4 (NOISE, from
docs/dev/u-baselines.md section 1: the spread of repeated runs of one build). A difference beyond twice the noise
is marked `**`, with `worse` or `better`; counters have no known noise and are never marked. It refuses (exit 2) to
compare a case measured on different machines (the machine id in the bench path: AGENTS.md, "Benchmark numbers") or
with different vCPUs or phases. A field one side lacks prints as `-`."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import argparse
import datetime
import json
from pathlib import Path

DESKTOP_ROWS = ('session:shell', 'session:idle-ready', 'app-chromium-1:start', 'app-chromium-2:start',
                'app-firefox-1:start', 'app-firefox-2:start')
GUEST_CASES = ('guest-build', 'guest-hackbench', 'guest-locks')
GUEST_TIMES = (('pass 1 s', 'wall_s'), ('pass 2 s', 'wall2_s'), ('total s', 'total_s'))

# The M4's known noise (u-baselines.md section 1), by case, then (vCPUs, metric): None where no repeat exists.
DESKTOP_NOISE = {'boot 1 s': 2.5,                    # 1.5-2.5 s between identical builds: the larger
                 'session:shell': 2.0, 'session:idle-ready': 2.0,   # the session's rows: about ±2 s
                 'cold row': 0.6,                    # app-*:start
                 'Speedometer': 0.13,                # 0.07-0.13: the larger
                 'bucket': 2.0, 'guest': 4.0}        # a bucket's vCPU-seconds; `guest` ±4
GUEST_NOISE = {
    # 1 vCPU: passes within 0.07 s, totals 16.767 / 16.800 s (20261129-202344-3e5c / -202402-5bb6). No repeat at 4.
    'guest-build': {1: {'wall_s': 0.07, 'wall2_s': 0.07, 'total_s': 0.07}},
    # 4 vCPUs (20261127-152634-3439 / -153225-307f): pass 1 3.100 / 3.208, pass 2 3.587 / 3.457; the totals (8.876 /
    # 8.868) agree closer than either pass by chance, so a total's noise is the larger pass's.
    'guest-hackbench': {4: {'wall_s': 0.11, 'wall2_s': 0.13, 'total_s': 0.13}},
    # 4 vCPUs (-152634-3439 / -152815-e04a): pass 1 5.545 / 6.026, pass 2 5.841 / 5.497, totals 13.581 / 13.746.
    'guest-locks': {4: {'wall_s': 0.48, 'wall2_s': 0.34, 'total_s': 0.48}},
}


class Refused(Exception):
    pass


def cases_of(run: Path) -> dict:
    """{case: (machine id, case folder)} of a run's bench output."""
    out = {}
    for m in sorted((run / 'bench').glob('*')):
        if not m.is_dir(): continue
        for c in sorted(m.iterdir()):
            if c.is_dir():
                if c.name in out: raise Refused(f'{run}: case {c.name} on two machines ({out[c.name][0]}, {m.name})')
                own = [d for d in (c, *sorted(c.iterdir())) if (d / 'result.json').exists() or (d / 'bench.jsonl').exists()]
                out[c.name] = (m.name, own[0] if own else c)
    return out


def run_info(run: Path) -> str:
    def load(name):
        try: return json.loads((run / name).read_text())
        except (OSError, ValueError): return {}
    r, res = load('run.json'), load('result.json')
    when = datetime.datetime.fromtimestamp(r['started']).strftime('%Y-%m-%d %H:%M') if r.get('started') else '?'
    return f'{r.get("id", run.name)} ({r.get("worktree", "?")}, {when}, exit {res.get("exit", "?")})'


def flat(d, prefix='') -> dict:
    """Nested counters as `name.key` (and `name.key.sup` / `.user` for the [supervisor, user] pairs of `transfers`)."""
    out = {}
    for k, v in (d or {}).items():
        name = f'{prefix}{k}'
        if isinstance(v, dict): out.update(flat(v, name + '.'))
        elif isinstance(v, list):
            sides = ('sup', 'user') if len(v) == 2 else range(len(v))
            out.update({f'{name}.{s}': x for s, x in zip(sides, v) if isinstance(x, (int, float))})
        elif isinstance(v, (int, float)) and not isinstance(v, bool): out[name] = v
    return out


def desktop(case: Path) -> dict:
    r = json.loads((case / 'result.json').read_text())
    b = next((b for b in r.get('boots', []) if b.get('boot') == 1), None)
    if b is None: raise Refused(f'{case}: no boot 1')
    wins = {w['name']: w for w in (b.get('analysis') or {}).get('windows', [])}
    perf = b.get('perf') or {}
    buckets = {k: v['ns'] / 1e9 for k, v in (perf.get('buckets') or {}).items()}
    return {'vcpus': r.get('vcpus'), 'options': {'phases': r.get('phases'), 'compile_cache': r.get('compile_cache')},
            'build': {'natemu': (r.get('natemu') or '')[:12], 'runtime': (r.get('runtime') or '')[:12]},
            'pass': r.get('pass'), 'problems': b.get('problems') or [],
            'boot': b.get('seconds'), 'rows': {n: wins[n]['seconds'] for n in DESKTOP_ROWS if n in wins},
            'speedometer': (b.get('speedometer') or {}).get('score'),
            'buckets': buckets, 'cpu_ns': perf['cpu_ns'] / 1e9 if 'cpu_ns' in perf else None,
            'halted': perf['halted_ns'] / 1e9 if 'halted_ns' in perf else None,
            'counters': perf.get('counters') or {}, 'unified': flat(perf.get('unified')) if 'unified' in perf else None}


def guest(case: Path) -> dict:
    lines = [l for l in (case / 'bench.jsonl').read_text().splitlines() if l.strip()]
    if not lines: raise Refused(f'{case}: bench.jsonl is empty')
    r = json.loads(lines[-1])
    sc, fp = r.get('system_counts') or {}, r.get('fp_traps') or {}
    counters = {k: v for k, v in (('cold_exits', sc.get('cold_exits')), ('stack', sc.get('stack')),
                                  ('fp_traps', fp.get('traps')), ('fp_steps', fp.get('steps'))) if v is not None}
    return {'vcpus': r.get('vcpus'), 'options': {'bench': r.get('bench'), 'jobs': r.get('jobs')},
            'ok': bool(r.get('reached') and r.get('verified') and r.get('rc') == 0), 'contended': r.get('contended') or [],
            'times': {k: r.get(k) for _, k in GUEST_TIMES}, 'counters': counters,
            'unified': flat(r['unified']) if isinstance(r.get('unified'), dict) else None}


def fmt(v, digits):
    if v is None: return '-'
    if isinstance(v, float) and not v.is_integer() or digits: return f'{v:,.{digits}f}'
    return f'{int(v):,}'


def line(name, base, proto, noise, digits=2, higher_better=False) -> str:
    """One row: baseline, prototype, difference (and percent), noise, and the mark beyond twice the noise."""
    diff = proto - base if base is not None and proto is not None else None
    pct = f'{100 * diff / base:+.1f}%' if diff is not None and base else ''
    mark = ''
    if diff is not None and noise is not None and abs(diff) > 2 * noise:
        mark = '** ' + ('better' if (diff > 0) == higher_better else 'worse')
    d = '-' if diff is None else ('+' if diff >= 0 else '') + fmt(diff, digits)
    n = '-' if noise is None else f'±{noise:g}'
    return f'  {name:32} {fmt(base, digits):>14} {fmt(proto, digits):>14} {d:>13} {pct:>8} {n:>7}  {mark}'.rstrip()


HEAD = f'  {"":32} {"baseline":>14} {"prototype":>14} {"diff":>13} {"":>8} {"noise":>7}'


def counter_lines(title, base: dict | None, proto: dict | None) -> list:
    if base is None and proto is None: return [f' {title}: neither run reports them']
    out = [f' {title} (no known noise; not marked)' + ('' if base is not None else ': the baseline reports none')
           + ('' if proto is not None else ': the prototype reports none')]
    b, p = base or {}, proto or {}
    for k in sorted(set(b) | set(p), key=lambda k: (-(max(b.get(k, 0), p.get(k, 0))), k)):
        if not b.get(k) and not p.get(k): continue
        out.append(line(k, b.get(k) if base is not None else None, p.get(k) if proto is not None else None, None, 0))
    zero = sorted(k for k in set(b) | set(p) if not b.get(k) and not p.get(k))
    if zero: out.append(f'  zero on both sides: {", ".join(zero)}')
    return out


def check_same(case, b, p):
    if b['vcpus'] != p['vcpus']: raise Refused(f'{case}: {b["vcpus"]} vCPUs in the baseline, {p["vcpus"]} in the prototype')
    if b['options'] != p['options']: raise Refused(f'{case}: other options ({b["options"]} against {p["options"]})')


def compare_desktop(case, b, p) -> list:
    check_same(case, b, p)
    N = DESKTOP_NOISE
    out = [f' builds: baseline natemu {b["build"]["natemu"]} runtime {b["build"]["runtime"]}; '
           f'prototype natemu {p["build"]["natemu"]} runtime {p["build"]["runtime"]}']
    for side, x in (('baseline', b), ('prototype', p)):
        if x['problems'] or x['pass'] is False: out.append(f' {side} did not pass: {"; ".join(x["problems"]) or "pass false"}')
    out += [HEAD, line('boot 1 s', b['boot'], p['boot'], N['boot 1 s'])]
    for n in DESKTOP_ROWS:
        out.append(line(n, b['rows'].get(n), p['rows'].get(n), N.get(n, N['cold row']), 3))
    out.append(line('Speedometer', b['speedometer'], p['speedometer'], N['Speedometer'], 2, higher_better=True))
    out.append(' buckets over boot 1, vCPU-seconds')
    bb, pb = b['buckets'], p['buckets']
    for k in sorted(set(bb) | set(pb), key=lambda k: -max(bb.get(k, 0), pb.get(k, 0))):
        if max(bb.get(k, 0), pb.get(k, 0)) < 0.005: continue
        out.append(line(k, bb.get(k, 0.0), pb.get(k, 0.0), N['guest'] if k == 'guest' else N['bucket']))
    out.append(line('all buckets', sum(bb.values()) if bb else None, sum(pb.values()) if pb else None, None))
    out.append(line('cpu_ns (vCPU-s)', b['cpu_ns'], p['cpu_ns'], None))
    out.append(line('halted (vCPU-s)', b['halted'], p['halted'], None))
    out += counter_lines('K1 counters over boot 1', b['counters'], p['counters'])
    out += counter_lines('unified counters over boot 1 (summed over vCPUs)', b['unified'], p['unified'])
    return out


def compare_guest(case, b, p) -> list:
    check_same(case, b, p)
    noise = GUEST_NOISE.get(case, {}).get(b['vcpus'], {})
    out = []
    for side, x in (('baseline', b), ('prototype', p)):
        if not x['ok']: out.append(f' {side} did not finish verified (reached, verified, rc 0)')
        if x['contended']: out.append(f' {side} was contended by {x["contended"]}')
    if not noise: out.append(f' no repeated run at {b["vcpus"]} vCPUs: noise unknown, nothing marked')
    out.append(HEAD)
    out += [line(name, b['times'].get(k), p['times'].get(k), noise.get(k), 3) for name, k in GUEST_TIMES]
    out += counter_lines('counters', b['counters'], p['counters'])
    if b['unified'] is not None or p['unified'] is not None:
        out += counter_lines('unified counters (summed over vCPUs)', b['unified'], p['unified'])
    return out


def compare(proto: Path, base: Path, only=None) -> list:
    pc, bc = cases_of(proto), cases_of(base)
    known = lambda c: c in GUEST_CASES or c.startswith('desktop-')
    common = [c for c in sorted(set(pc) & set(bc)) if known(c) and (not only or c in only)]
    if only and (miss := sorted(set(only) - set(common))):
        raise Refused(f'not in both runs: {", ".join(miss)} (prototype has {sorted(pc)}, baseline {sorted(bc)})')
    if not common: raise Refused(f'no case to compare in both runs (prototype has {sorted(pc)}, baseline {sorted(bc)})')
    for c in common:
        if pc[c][0] != bc[c][0]:
            raise Refused(f'{c}: measured on different machines (prototype {pc[c][0]}, baseline {bc[c][0]}); '
                          'numbers are compared only within one machine')
    out = [f'prototype {run_info(proto)}', f'baseline  {run_info(base)}']
    for c in common:
        m, p, b = pc[c][0], pc[c][1], bc[c][1]
        if c.startswith('desktop-'):
            pd, bd = desktop(p), desktop(b)
            body = compare_desktop(c, bd, pd)
        else:
            pd, bd = guest(p), guest(b)
            body = compare_guest(c, bd, pd)
        out += ['', f'{c}, {bd["vcpus"]} vCPUs, machine {m}'] + body
    return out


def main(argv=None) -> int:
    a = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    a.add_argument('prototype', type=Path, help='the prototype run folder (.natemu/runs/<id>)')
    a.add_argument('baseline', type=Path, help='the baseline run folder')
    a.add_argument('--case', action='append', help='compare only this case (repeatable)')
    args = a.parse_args(argv)
    try: print('\n'.join(compare(args.prototype, args.baseline, args.case)))
    except Refused as e:
        print(f'loop_compare: {e}', file=sys.stderr); return 2
    return 0


if __name__ == '__main__':
    # Read-only, but run as a program it goes through the machine's queue like the other reports (tests/README.md):
    #     python3 tools/vmlock.py shared python3 tests/bench/loop_compare.py PROTOTYPE_RUN BASELINE_RUN
    testenv.require_framework(__file__)
    sys.exit(main())
