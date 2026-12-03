#!/usr/bin/env python3
"""A paired per-suite comparison of two sets of Speedometer 3.1 runs (docs/dev/testing.md, "Comparing Speedometer runs").

    tests/bench/speedometer_ab.py --base RUN [RUN ...] --change RUN [RUN ...]
        [--case CASE] [--iterations all|skip-first|first] [--flag-spread PCT] [--boot-resamples N] [--json OUT]

Each RUN is a framework run folder (`.natemu/runs/<id>`: its one `bench/<machine>/<case>/`, or the case named by --case) or a
case folder itself, of a Firefox case (`speedometer-*`, run_speedometer.py) or a Chromium one (`desktop-kde-browser*`,
run_desktop.py). Both sides must be one browser and one machine (AGENTS.md, "Benchmark numbers": exit 2 otherwise). Any
number of runs a side; every boot of every run counts (a warm case's untimed fill boot never does), each with its
iterations. A boot's values come from what the runner recorded (bench.jsonl, result.json) and, for older runs and the
Chromium ones, from the page's results line on the console (`SP /done {...}` in boot-N.serial).

Per suite and side it takes the geometric mean of the suite's time over all boots and iterations, and prints the change of
the change side against the base side. The headline is the paired change over the suites: the mean of the suites' log
ratios, as a percentage, with a 95% confidence interval (Student's t over the suites) and a second one from a bootstrap of
the runs' boots and their iterations (iteration 1 kept, iterations 2.. resampled, the same way for every suite, so the suites' shared noise stays shared).
`beyond noise` means the t interval excludes 0; the bootstrap's interval is printed beside it, and a verdict whose two
disagree says so. Also printed: the suites faster and slower, the Speedometer score of each side (the mean of the
selected iterations' scores), and the same paired change for iteration 1 alone (the cold costs: JIT warm-up, first
translations) and for iterations 2.. alone. A suite whose observations spread more than --flag-spread percent (the log
standard deviation of its iterations 2.., on either side; 15 by default) is marked `!`: its change counts but is noisy.

--iterations: `all` (default), `skip-first` (iteration 1 left out of everything), or `first` (only iteration 1)."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import argparse
import json
import math
import random
import re
from pathlib import Path

# Two-sided 95% critical values of Student's t by degrees of freedom (1..30, then a few larger ones, then the normal).
T95 = {1: 12.706, 2: 4.303, 3: 3.182, 4: 2.776, 5: 2.571, 6: 2.447, 7: 2.365, 8: 2.306, 9: 2.262, 10: 2.228, 11: 2.201,
       12: 2.179, 13: 2.160, 14: 2.145, 15: 2.131, 16: 2.120, 17: 2.110, 18: 2.101, 19: 2.093, 20: 2.086, 21: 2.080,
       22: 2.074, 23: 2.069, 24: 2.064, 25: 2.060, 26: 2.056, 27: 2.052, 28: 2.048, 29: 2.045, 30: 2.042, 40: 2.021,
       60: 2.000, 120: 1.980}


class Refused(Exception):
    pass


def t95(df: int) -> float:
    if df in T95: return T95[df]
    if df > 120: return 1.960
    lo = max(k for k in T95 if k < df); hi = min(k for k in T95 if k > df)
    return T95[lo] + (T95[hi] - T95[lo]) * (1 / df - 1 / lo) / (1 / hi - 1 / lo)


# ---- reading the runs ------------------------------------------------------------------------------------------

def parse_json_line(text: str, tag: str):
    """The JSON object of the last console line `SP <tag> {...}` in `text` (None when there is none or it is unreadable).
    The console may end lines with CR, carry stray bytes before the tag, and be cut off: the object is decoded from its
    first brace, so what follows it is ignored."""
    found = None
    for m in re.finditer(rf'SP {re.escape(tag)} (\{{)', text):
        try: d, _ = json.JSONDecoder().raw_decode(text, m.start(1))
        except ValueError: continue
        if isinstance(d, dict): found = d
    return found


def boot_from_done(done: dict | None) -> dict | None:
    """One boot's numbers from the page's /done object: {suites: {name: [per-iteration ms]}, scores: [per-iteration]}."""
    if not done or done.get('error') or not isinstance(done.get('suites'), dict): return None
    suites = {n: [float(v) for v in s['values']] for n, s in done['suites'].items()
              if isinstance(s, dict) and isinstance(s.get('values'), list) and s['values']}
    scores = [float(v) for v in done.get('perIteration') or []]
    return {'suites': suites, 'scores': scores, 'ua': done.get('ua')} if suites else None


def boot_from_record(r: dict) -> dict | None:
    """One boot from a bench.jsonl line (Firefox, run_speedometer.py) or a desktop result.json boot (`speedometer`)."""
    sp = r.get('speedometer') if 'speedometer' in r else r
    vals = sp.get('suite_values') or sp.get('suites_iterations') or {}
    if isinstance(vals, dict) and not vals and isinstance(sp.get('suites'), dict) and all(isinstance(v, dict) for v in sp['suites'].values()):
        vals = {n: v.get('values') for n, v in sp['suites'].items()}
    suites = {n: [float(x) for x in v] for n, v in vals.items() if isinstance(v, list) and v}
    return {'suites': suites, 'scores': [float(x) for x in sp.get('per_iteration') or []], 'ua': sp.get('ua')} if suites else None


def case_dirs(run: Path, case: str | None) -> list[Path]:
    run = Path(run)
    if (run / 'bench.jsonl').exists() or list(run.glob('boot-*.serial')): return [run]
    found = sorted(d for d in run.glob('bench/*/*') if d.is_dir() and (list(d.glob('boot-*.serial')) or (d / 'bench.jsonl').exists()))
    if case: found = [d for d in found if d.name == case]
    names = sorted({d.name for d in found})
    if not found: raise Refused(f'{run}: no Speedometer case folder (bench/<machine>/<case>/ with boot-N.serial)')
    if len(names) > 1: raise Refused(f'{run}: several cases ({", ".join(names)}): pick one with --case')
    return found


def load_run(run: Path, case: str | None = None) -> dict:
    """{'path', 'case', 'machine', 'boots': [boot...], 'skipped': [why...]} for one run folder."""
    boots, skipped = [], []
    ds = case_dirs(run, case)
    d = ds[0]
    machine = d.parent.name if d.parent.parent.name == 'bench' else None
    recs = {}
    if (d / 'bench.jsonl').exists():
        for line in (d / 'bench.jsonl').read_text(errors='replace').splitlines():
            try: r = json.loads(line)
            except ValueError: continue
            if 'boot' in r: recs[r['boot']] = r
    if (d / 'result.json').exists():
        try: res = json.loads((d / 'result.json').read_text(errors='replace'))
        except ValueError: res = {}
        for r in res.get('boots', []) if isinstance(res.get('boots'), list) else []:
            if isinstance(r, dict) and 'boot' in r: recs.setdefault(r['boot'], r)
    serials = {int(m.group(1)): p for p in d.glob('boot-*.serial') if (m := re.fullmatch(r'boot-(\d+)\.serial', p.name))}
    for i in sorted(set(recs) | set(serials)):
        r = recs.get(i, {})
        if i == 0 or r.get('fill'): continue                      # the warm cases' untimed fill boot
        if r.get('problems'): skipped.append(f'boot {i}: {"; ".join(r["problems"])[:80]}'); continue
        b = boot_from_record(r) if r else None
        if (b is None or not b['suites']) and i in serials:
            b = boot_from_done(parse_json_line(serials[i].read_text(errors='replace'), '/done'))
        if b is None: skipped.append(f'boot {i}: no per-suite values'); continue
        b['boot'] = i
        boots.append(b)
    if not boots: raise Refused(f'{run}: no boot with per-suite values ({"; ".join(skipped)})')
    return {'path': str(run), 'case': d.name, 'machine': machine, 'boots': boots, 'skipped': skipped}


def browser(b: dict) -> str | None:
    ua = b.get('ua') or ''
    return 'firefox' if 'Firefox/' in ua else 'chromium' if 'Chrome/' in ua else None


def load_side(runs: list, case: str | None) -> dict:
    rs = [load_run(Path(r), case) for r in runs]
    browsers = {browser(b) for r in rs for b in r['boots']} - {None}
    machines = {r['machine'] for r in rs} - {None}
    cases = {r['case'] for r in rs}
    if len(browsers) > 1: raise Refused(f'a side mixes browsers ({", ".join(sorted(browsers))})')
    if len(machines) > 1: raise Refused(f'a side mixes machines ({", ".join(sorted(machines))})')
    return {'runs': rs, 'browser': next(iter(browsers), None), 'machine': next(iter(machines), None), 'cases': sorted(cases),
            'boots': [b for r in rs for b in r['boots']]}


# ---- statistics ------------------------------------------------------------------------------------------------

def select(values: list, mode: str) -> list:
    return values[:1] if mode == 'first' else values[1:] if mode == 'skip-first' else values


def gm(xs) -> float:
    xs = list(xs)
    return math.exp(sum(math.log(x) for x in xs) / len(xs))


def sd(xs) -> float:
    xs = list(xs)
    if len(xs) < 2: return 0.0
    m = sum(xs) / len(xs)
    return math.sqrt(sum((x - m) ** 2 for x in xs) / (len(xs) - 1))


def pooled(side: dict, suite: str, mode: str) -> list:
    return [x for b in side['boots'] for x in select(b['suites'].get(suite, []), mode)]


def spread(side: dict, suite: str) -> float:
    """The log standard deviation, in percent, of the suite's iterations 2.. (each boot's values, pooled after removing the
    boots' own geometric mean so that a boot-to-boot offset counts too: it is the pooled observations' spread)."""
    xs = [math.log(x) for b in side['boots'] for x in b['suites'].get(suite, [])[1:]]
    return 100 * sd(xs)


def paired(ratios: list) -> dict:
    """The mean of the log ratios as a percentage change with Student's t 95% interval over the suites."""
    n = len(ratios)
    m = sum(ratios) / n
    half = t95(n - 1) * sd(ratios) / math.sqrt(n) if n > 1 else float('nan')
    pct = lambda x: 100 * (math.exp(x) - 1)
    return {'n': n, 'change_pct': pct(m), 'lo_pct': pct(m - half), 'hi_pct': pct(m + half)}


def suite_ratios(base: dict, change: dict, suites: list, mode: str) -> list:
    return [math.log(gm(pooled(change, s, mode)) / gm(pooled(base, s, mode))) for s in suites]


def bootstrap(base: dict, change: dict, suites: list, mode: str, resamples: int, seed: int = 20261201) -> dict | None:
    """95% percentile interval of the paired change from resampling each side's boots and, within a boot, its iterations
    (the same iteration indices for every suite)."""
    rng = random.Random(seed)

    def draw(side):
        out = []
        for _ in side['boots']:
            b = rng.choice(side['boots'])
            n = max((len(v) for v in b['suites'].values()), default=0)
            # iteration 1 carries the cold costs and is not exchangeable with the others: it stays, the rest are resampled
            idx = ([0] + [rng.randrange(1, n) for _ in range(n - 1)]) if n > 2 else [rng.randrange(n) for _ in range(n)]
            out.append({s: [v[k] for k in idx if k < len(v)] for s, v in b['suites'].items()})
        return out

    def level(drawn, s):
        xs = [math.log(x) for b in drawn for x in select(b.get(s, []), mode)]
        return sum(xs) / len(xs) if xs else None

    means = []
    for _ in range(resamples):
        db, dc = draw(base), draw(change)
        d = [level(dc, s) - level(db, s) for s in suites if level(dc, s) is not None and level(db, s) is not None]
        if d: means.append(sum(d) / len(d))
    if len(means) < 20: return None
    means.sort()
    pct = lambda x: 100 * (math.exp(x) - 1)
    return {'lo_pct': pct(means[int(0.025 * len(means))]), 'hi_pct': pct(means[min(len(means) - 1, int(0.975 * len(means)))])}


def score(side: dict, mode: str) -> float | None:
    xs = [x for b in side['boots'] for x in select(b['scores'], mode)]
    return sum(xs) / len(xs) if xs else None


# ---- the report ------------------------------------------------------------------------------------------------

def compare(base: dict, change: dict, mode: str = 'all', flag_spread: float = 15.0, resamples: int = 2000) -> dict:
    if base['browser'] and change['browser'] and base['browser'] != change['browser']:
        raise Refused(f'the sides ran different browsers ({base["browser"]} against {change["browser"]})')
    if base['machine'] and change['machine'] and base['machine'] != change['machine']:
        raise Refused(f'the sides ran on different machines ({base["machine"]} against {change["machine"]}): a comparison '
                      'across machines measures the machines (AGENTS.md, "Benchmark numbers")')
    names = {s for b in base['boots'] for s in b['suites']}
    suites = [s for s in dict.fromkeys(s for b in base['boots'] for s in b['suites']) if s in {s for b in change['boots'] for s in b['suites']}]
    if not suites: raise Refused('the sides have no suite in common')
    suites = [s for s in suites if pooled(base, s, mode) and pooled(change, s, mode)]
    if not suites: raise Refused(f'--iterations {mode} leaves no observations (boots with a single iteration?)')
    rows = []
    for s in suites:
        b, c = gm(pooled(base, s, mode)), gm(pooled(change, s, mode))
        sb, sc = spread(base, s), spread(change, s)
        rows.append({'suite': s, 'base_ms': b, 'change_ms': c, 'change_pct': 100 * (c / b - 1), 'spread_base_pct': sb,
                     'spread_change_pct': sc, 'noisy': max(sb, sc) > flag_spread,
                     'n_base': len(pooled(base, s, mode)), 'n_change': len(pooled(change, s, mode))})
    ratios = suite_ratios(base, change, suites, mode)
    res = {'mode': mode, 'suites': rows, 'paired': paired(ratios), 'bootstrap': bootstrap(base, change, suites, mode, resamples) if resamples else None,
           'faster': sum(r['change_pct'] < 0 for r in rows), 'slower': sum(r['change_pct'] > 0 for r in rows),
           'score_base': score(base, mode), 'score_change': score(change, mode), 'missing': sorted(names - set(suites))}
    if res['score_base'] and res['score_change']: res['score_change_pct'] = 100 * (res['score_change'] / res['score_base'] - 1)
    if mode == 'all':
        res['split'] = {}
        for k, m in (('iteration 1', 'first'), ('iterations 2..', 'skip-first')):
            try:
                ss = [s for s in suites if pooled(base, s, m) and pooled(change, s, m)]
                if ss: res['split'][k] = paired(suite_ratios(base, change, ss, m))
            except (ValueError, ZeroDivisionError): pass
    p, bt = res['paired'], res['bootstrap']
    beyond = p['n'] > 1 and (p['lo_pct'] > 0 or p['hi_pct'] < 0)
    res['beyond_noise'] = beyond
    word = 'faster' if p['change_pct'] < 0 else 'slower'
    if beyond:
        verdict = f'beyond noise: the change side is {abs(p["change_pct"]):.1f}% {word} per suite (95% CI {p["lo_pct"]:+.1f}..{p["hi_pct"]:+.1f}%)'
        if bt and not (bt['lo_pct'] > 0 or bt['hi_pct'] < 0): verdict += '; the bootstrap interval includes 0'
    else:
        verdict = f'within noise: {p["change_pct"]:+.1f}% per suite (95% CI {p["lo_pct"]:+.1f}..{p["hi_pct"]:+.1f}% includes 0)'
        if bt and (bt['lo_pct'] > 0 or bt['hi_pct'] < 0): verdict += '; the bootstrap interval excludes 0'
    res['verdict'] = verdict
    return res


def describe(side: dict, label: str) -> str:
    runs = side['runs']
    its = sorted({len(v) for b in side['boots'] for v in b['suites'].values()})
    return (f'{label}: {len(runs)} run(s), {len(side["boots"])} boot(s) of {"/".join(map(str, its))} iterations'
            f' ({", ".join(f"{pathlib_name(r['path'])} [{r['case']}]" for r in runs)}); {side["browser"] or "?"}, machine {side["machine"] or "?"}')


def pathlib_name(p: str) -> str:
    return Path(p).name or p


MODES = {'all': 'all iterations', 'skip-first': 'iteration 1 left out', 'first': 'iteration 1 only'}


def report(base: dict, change: dict, res: dict, flag_spread: float = 15.0) -> list:
    out = ['# Speedometer comparison', '', describe(base, 'base'), describe(change, 'change'), f'iterations used: {MODES[res["mode"]]}', '']
    for side, label in ((base, 'base'), (change, 'change')):
        for r in side['runs']:
            for why in r['skipped']: out.append(f'note: {label} {pathlib_name(r["path"])}: {why} (left out)')
    if res['missing']: out.append(f'note: suites only on one side, left out: {", ".join(res["missing"])}')
    out += ['', '| suite | base ms | change ms | change | spread base | spread change | |', '|---|---:|---:|---:|---:|---:|---|']
    for r in res['suites']:
        out.append(f'| {r["suite"]} | {r["base_ms"]:.1f} | {r["change_ms"]:.1f} | {r["change_pct"]:+.1f}% | {r["spread_base_pct"]:.0f}% | '
                   f'{r["spread_change_pct"]:.0f}% | {"! noisy" if r["noisy"] else ""} |')
    p, bt = res['paired'], res['bootstrap']
    out += ['', f'- paired geometric-mean change over {p["n"]} suites: **{p["change_pct"]:+.2f}%**, 95% CI (t over suites) {p["lo_pct"]:+.2f}..{p["hi_pct"]:+.2f}%'
                + (f'; bootstrap over boots and iterations {bt["lo_pct"]:+.2f}..{bt["hi_pct"]:+.2f}%' if bt else '')
                + ' (negative: the change side is faster)',
            f'- suites faster / slower: {res["faster"]} / {res["slower"]} of {p["n"]}']
    if res['score_base'] is not None and res['score_change'] is not None:
        out.append(f'- Speedometer score: {res["score_base"]:.3f} -> {res["score_change"]:.3f} ({res["score_change_pct"]:+.1f}%, higher is faster)')
    for k, v in res.get('split', {}).items(): out.append(f'- {k} alone: {v["change_pct"]:+.2f}% (95% CI {v["lo_pct"]:+.2f}..{v["hi_pct"]:+.2f}%)')
    noisy = [r['suite'] for r in res['suites'] if r['noisy']]
    if noisy: out.append(f'- noisy suites (spread above {flag_spread:g}% on a side): {", ".join(noisy)}')
    out += ['', f'**Verdict: {res["verdict"]}.**']
    return out


def main(argv=None) -> int:
    a = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    a.add_argument('--base', nargs='+', required=True, type=Path, metavar='RUN', help='the baseline runs')
    a.add_argument('--change', nargs='+', required=True, type=Path, metavar='RUN', help='the runs of the change')
    a.add_argument('--case', help='the case to read when a run folder holds several')
    a.add_argument('--iterations', choices=tuple(MODES), default='all')
    a.add_argument('--flag-spread', type=float, default=15.0, metavar='PCT')
    a.add_argument('--boot-resamples', type=int, default=2000, help='bootstrap resamples (0: none)')
    a.add_argument('--json', type=Path, help='also write the numbers here')
    args = a.parse_args(argv)
    try:
        base, change = load_side(args.base, args.case), load_side(args.change, args.case)
        res = compare(base, change, args.iterations, args.flag_spread, args.boot_resamples)
    except Refused as e:
        print(f'speedometer_ab: {e}', file=sys.stderr); return 2
    print('\n'.join(report(base, change, res, args.flag_spread)))
    if args.json: args.json.write_text(json.dumps(res, indent=1) + '\n')
    return 0


if __name__ == '__main__':
    # Read-only, no VM; run as a program it goes through the machine's queue like the other reports (tests/README.md):
    #     python3 tools/vmlock.py shared python3 tests/bench/speedometer_ab.py --base RUN... --change RUN...
    testenv.require_framework(__file__)
    sys.exit(main())
