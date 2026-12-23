"""Benchmark numbers: how a benchmark records one, and `natemu-test bench report` / `bench compare`.

A benchmark script calls `record(out, ...)` with the folder the framework gave it. The framework completes each line
(check, commit, inputs, valid, run) with `collect` and appends it to `<run>/metrics.jsonl`; the machine and its conditions are
written once, to `<run>/machine.json`. Both files are copied to the machine's state folder (`STORE/<run id>/`), which the
commands read: run folders are pruned, records are not.

Rules of the two commands: numbers of two machines are never compared; a value with a note (capped, missing) or an invalid
one gets no percentage and no speed-up; numbers of a run with `--set` (an experiment: `asked`) are compared only by
run id, never taken as a commit's; noise is the spread of at least three runs of one commit, and without it no
conclusion is drawn.
"""
import json
import pathlib
import shutil
import statistics
import subprocess
import time

from testkit import artifacts, host, paths

NOISE_RUNS = 3
# What natemu and fexc are built from: a change to any of these that is not committed makes the measured commit `<sha>+dirty`.
SOURCES = (*artifacts.NATEMU_SOURCES, 'third_party')
GUEST = ('vcpus', 'ram_mib', 'cmdline')     # settings a speed-up over the control needs equal, beside the inputs


def record(out, metric: str, value, unit: str, better: str, *, settings: dict, labels: dict | None = None,
           note: str = '', check: str | None = None) -> None:
    """One number of the benchmark running in the folder `out`. `better` is `lower` or `higher`; `settings` are the
    guest's (GUEST); `value` is None when it is missing, and `note` then says why, as it does for a capped value. `check`: the
    id of the check it belongs to, where that is not the whole folder's."""
    assert better in ('lower', 'higher'), better
    assert set(settings) >= set(GUEST), settings
    assert value is not None or note, f'{metric}: a missing value needs a note'
    line = dict(metric=metric, value=value, unit=unit, better=better, labels=labels or {}, note=note, settings=settings,
                **({'check': check} if check else {}))
    with open(pathlib.Path(out) / 'metrics.jsonl', 'a') as f: f.write(json.dumps(line) + '\n')


# --- the framework's side ---

def store() -> pathlib.Path:
    return paths.state_dir() / 'metrics'


def measured_commit(rev: str | None = None, root: pathlib.Path | None = None) -> str:
    def git(*a): return subprocess.run(['git', '-C', str(root or paths.repo_root()), *a], capture_output=True,
                                       text=True, check=True).stdout.strip()
    if rev: return git('rev-parse', f'{rev}^{{commit}}')
    return git('rev-parse', 'HEAD') + ('+dirty' if git('status', '--porcelain', '--', *SOURCES) else '')


def _conditions() -> dict:
    def out(*cmd):
        try: return subprocess.run(cmd, capture_output=True, text=True).stdout.strip()
        except OSError: return ''
    return dict(power=(out('pmset', '-g', 'batt').splitlines() or [''])[0], load=out('sysctl', '-n', 'vm.loadavg'))


def collect(run_dir: pathlib.Path, case_dir: pathlib.Path, *, check: str, commit: str, inputs: dict, launch, valid: bool,
            asked=(), root: pathlib.Path | None = None) -> int:
    """Complete the lines the case in `case_dir` recorded and add them to the run and the store; their number. `asked`: the
    settings `--set` gave the run."""
    src = case_dir / 'metrics.jsonl'
    if not src.exists(): return 0
    machine = run_dir / 'machine.json'
    if not machine.exists():
        h = host.detect()
        machine.write_text(json.dumps(dict(run=run_dir.name, time=time.time(), conditions=_conditions(), machine=dict(
            id=h.machine_id, chip=h.chip, p_cores=h.p_cores, e_cores=h.e_cores, os_build=h.os_build))) + '\n')
    n = 0
    with open(run_dir / 'metrics.jsonl', 'a') as f:
        for text in src.read_text().splitlines():
            x = json.loads(text)
            x['settings'] = dict(x['settings'], launch=launch, **({'asked': list(asked)} if asked else {}))
            f.write(json.dumps({'check': check, 'commit': commit, 'inputs': inputs, 'run': run_dir.name, 'valid': valid, **x}) + '\n')
            n += 1
    dest = (root or store()) / run_dir.name
    dest.mkdir(parents=True, exist_ok=True)
    for f in (machine, run_dir / 'metrics.jsonl'): shutil.copyfile(f, dest / f.name)
    return n


# --- reading ---

def load(root: pathlib.Path | None = None) -> list[dict]:
    """Every stored line, each with its run's `machine` and `time`."""
    rows = []
    for d in sorted((root or store()).glob('*')):
        try:
            run = json.loads((d / 'machine.json').read_text())
            lines = (d / 'metrics.jsonl').read_text().splitlines()
        except OSError:
            continue
        rows += [dict(json.loads(l), machine=run['machine'], time=run['time']) for l in lines]
    return rows


def _key(r):
    return (r['check'], r['metric'], json.dumps(r['labels'], sort_keys=True), r['settings']['vcpus'])


def _same(r):
    """What two values must share to be one measurement repeated (or compared across commits)."""
    return json.dumps([r['inputs'], r['settings']], sort_keys=True)


def _value(rows):
    """The median over runs of each run's median; None without a number."""
    runs = {}
    for r in rows:
        if r['value'] is not None: runs.setdefault(r['run'], []).append(r['value'])
    return (statistics.median(map(statistics.median, runs.values())), len(runs)) if runs else (None, 0)


def noise(rows, like: dict):
    """(spread in percent of the median, number of runs) of the newest commit with at least NOISE_RUNS valid runs of the
    measurement `like` on its machine; (None, 0) when no commit has that many."""
    commits = {}
    for r in rows:
        if (r['valid'] and not r['note'] and r['value'] is not None and not r['commit'].endswith('+dirty')
                and r['machine']['id'] == like['machine']['id'] and _key(r) == _key(like) and _same(r) == _same(like)):
            commits.setdefault(r['commit'], []).append(r)
    for _, mine in sorted(commits.items(), key=lambda c: -max(r['time'] for r in c[1])):
        runs = {}
        for r in mine: runs.setdefault(r['run'], []).append(r['value'])
        values = [statistics.median(v) for v in runs.values()]
        if len(values) >= NOISE_RUNS and statistics.median(values):
            return 100 * (max(values) - min(values)) / abs(statistics.median(values)), len(values)
    return None, 0


def _groups(rows):
    """_key -> the rows of its newest measurement (valid ones when it has any: an invalid one is never a baseline)."""
    out = {}
    for r in rows: out.setdefault(_key(r), []).append(r)
    for k, mine in out.items():
        mine = [r for r in mine if r['valid']] or mine
        newest = max(mine, key=lambda r: r['time'])
        out[k] = [r for r in mine if _same(r) == _same(newest)]
    return out


def _machine_names(ids, rows):
    chips = {r['machine']['id']: r['machine']['chip'] for r in rows}
    return ', '.join(f'{chips[i]} ({i[:8]})' for i in sorted(ids))


def _pick_machine(ids, rows, here: str, what: str) -> str:
    if here in ids: return here
    if len(ids) == 1: return next(iter(ids))
    raise SystemExit(f'bench: {what}: records of {_machine_names(ids, rows)}; numbers are never compared across machines')


def compare(rows, base: str, tip: str, here: str, resolve=lambda s: s) -> list[dict]:
    """One entry per metric recorded at `base` or `tip`, each a run id or a commit (`resolve` turns a revision into one)."""
    def side(spec):
        mine = [r for r in rows if r['run'] == spec]
        if not mine:
            commit = resolve(spec)
            mine = [r for r in rows if r['commit'] == commit and not r['settings'].get('asked')]
        if not mine: raise SystemExit(f'bench compare: no records of {spec}')
        return mine
    a, b = side(base), side(tip)
    ma, mb = ({r['machine']['id'] for r in s} for s in (a, b))
    common = ma & mb
    if not common:
        raise SystemExit(f'bench compare: {base} was measured on {_machine_names(ma, rows)}, {tip} on '
                         f'{_machine_names(mb, rows)}: numbers are never compared across machines')
    machine = _pick_machine(common, rows, here, f'{base} and {tip}')
    ga, gb = (_groups([r for r in s if r['machine']['id'] == machine]) for s in (a, b))
    out = []
    for k in sorted(set(ga) | set(gb)):
        old_rows, new_rows = ga.get(k, []), gb.get(k, [])
        like = (new_rows or old_rows)[0]
        (old, old_runs), (new, new_runs) = _value(old_rows), _value(new_rows)
        notes = sorted({r['note'] for r in old_rows + new_rows if r['note']})
        if old is None or new is None: notes.append('missing in ' + ('base' if old is None else 'tip'))
        elif _same(old_rows[0]) != _same(new_rows[0]): notes.append('inputs or settings differ')
        if any(not r['valid'] for r in old_rows + new_rows): notes.append('invalid')
        percent = None if notes or not old else 100 * (new - old) / abs(old)
        spread, n = noise(rows, like)
        if percent is None: verdict = 'not comparable'
        elif spread is None: verdict = 'no noise known'
        elif abs(percent) <= spread: verdict = 'within noise'
        else: verdict = 'better' if (percent < 0) == (like['better'] == 'lower') else 'worse'
        out.append(dict(check=k[0], metric=k[1], labels=like['labels'], vcpus=k[3], unit=like['unit'], old=old, new=new,
                        old_runs=old_runs, new_runs=new_runs, percent=percent, noise=spread, noise_runs=n,
                        verdict=verdict, note='; '.join(notes), machine=like['machine']['chip']))
    return out


def controls(root: pathlib.Path | None = None) -> dict:
    """check -> the check of its control: a case's `control = "<case>"` in family.toml (same suite, same variant)."""
    import tomllib
    out = {}
    base = root or paths.repo_root()
    for f in sorted(base.glob('tests/*/family.toml')):
        for s in tomllib.loads(f.read_text()).get('suite', []):
            for case, spec in s.get('cases', {}).items():
                if isinstance(spec, dict) and 'control' in spec:
                    prefix = f'{f.relative_to(base)}::{s["name"]}/'
                    out[prefix + case] = prefix + spec['control']
    return out


def _case_id(check: str) -> str:
    """The case of a check: a driver's checks are FAMILY::SUITE/CASE::CHECK, any other case is its own check."""
    return '::'.join(check.split('::')[:2])


def _case(check: str) -> str:
    """What the tables call a check: its case, with the check's own name where it has another."""
    case, name = _case_id(check).split('/')[-1], check.split('::')[2:]
    return case if not name or '::'.join(name) == case else f'{case}::{"::".join(name)}'


def report(rows, here: str, control_of: dict, cases=()) -> list[dict]:
    """The latest valid numbers of this machine, each beside its control's and with the speed-up over it."""
    ids = {r['machine']['id'] for r in rows}
    if not ids: return []
    machine = _pick_machine(ids, rows, here, 'report')
    rows = [r for r in rows if r['machine']['id'] == machine and not r['settings'].get('asked')]
    groups = _groups([r for r in rows if r['valid']])
    # a control is shown beside its case, not as a line of its own, unless it is asked for by name
    hidden = {control_of[c] for key in groups if (c := _case_id(key[0])) in control_of}
    out = []
    for k, mine in sorted(groups.items()):
        check = k[0]
        if cases and not any(c in _case(check) for c in cases): continue
        if not cases and _case_id(check) in hidden: continue
        newest = max(mine, key=lambda r: r['time'])
        mine = [r for r in mine if r['commit'] == newest['commit']]
        value, runs = _value(mine)
        notes = sorted({r['note'] for r in mine if r['note']})
        spread, n = noise(rows, newest)
        e = dict(check=check, metric=k[1], labels=newest['labels'], vcpus=k[3], unit=newest['unit'], value=value,
                 runs=runs, note='; '.join(notes), commit=newest['commit'], date=_date(newest['time']),
                 machine=newest['machine']['chip'], noise=spread, noise_runs=n, control=None)
        # the control's check of the same name, else its only one (named like its case)
        controls = {g[0]: rs for g, rs in groups.items() if g[1:] == k[1:] and _case_id(g[0]) == control_of.get(_case_id(check))}
        other = controls.get('::'.join([control_of.get(_case_id(check), ''), *check.split('::')[2:]])) or \
            (next(iter(controls.values())) if len(controls) == 1 else None)
        if other:
            c = max(other, key=lambda r: r['time'])
            cv, _ = _value(other)
            comparable = c['inputs'] == newest['inputs'] and all(c['settings'][s] == newest['settings'][s] for s in GUEST)
            cnote = '; '.join(sorted({r['note'] for r in other if r['note']}))
            speedup = None
            if comparable and not notes and not cnote and value and cv:
                speedup = cv / value if newest['better'] == 'lower' else value / cv
            e['control'] = dict(check=c['check'], value=cv, date=_date(c['time']), note=cnote, comparable=comparable,
                                speedup=speedup)
        out.append(e)
    return out


# --- printing ---

def _date(t):
    return time.strftime('%Y-%m-%d', time.localtime(t))


def _num(v):
    if v is None: return '—'
    return f'{v:.3f}' if abs(v) < 1000 else f'{v:.0f}'


def _with_note(v, note):
    return _num(v) + (f' ({note})' if note else '')


def _noise(spread, n):
    return f'{spread:.1f}% ({n} runs)' if spread is not None else '—'


def _name(e):
    extra = ', '.join(f'{k} {v}' for k, v in e['labels'].items())
    return f"`{e['metric']}`" + (f' ({extra})' if extra else '') + f", {e['unit']}"


def _table(head, body, markdown):
    if markdown:
        rows = ['| ' + ' | '.join(head) + ' |', '| --- ' * 2 + '| ---: ' * (len(head) - 2) + '|']
        return '\n'.join(rows + ['| ' + ' | '.join(r) + ' |' for r in body])
    width = [max(len(r[i]) for r in [head, *body]) for i in range(len(head))]
    return '\n'.join('  '.join(c.ljust(w) for c, w in zip(r, width)).rstrip() for r in [head, *body])


def format_report(entries, markdown: bool) -> str:
    if not entries: return 'no benchmark records on this machine'
    out = []
    for check in sorted({e['check'] for e in entries}):
        mine = [e for e in entries if e['check'] == check]
        vcpus = sorted({e['vcpus'] for e in mine})
        head = ['Case', 'Metric']
        for v in vcpus: head += [f'natemu {v}v', f'control {v}v', 'speed-up', 'noise']
        body, seen = [], {}
        for e in mine: seen.setdefault((e['metric'], json.dumps(e['labels'], sort_keys=True)), {})[e['vcpus']] = e
        for by in seen.values():                      # the order the benchmark recorded them is not kept: by name
            row = [f'`{_case(check)}`', _name(next(iter(by.values())))]
            for v in vcpus:
                e = by.get(v)
                if not e: row += ['—'] * 4; continue
                c = e['control']
                row += [_with_note(e['value'], e['note']),
                        _with_note(c['value'], c['note'] or ('' if c['comparable'] else 'not comparable')) if c else '—',
                        f"{c['speedup']:.1f}×" if c and c['speedup'] else '—', _noise(e['noise'], e['noise_runs'])]
            body.append(row)
        said = [f"`{_case(check)}`: {mine[0]['machine']}; natemu "
                + ', '.join(sorted({f"`{e['commit'][:8]}{'+dirty' if e['commit'].endswith('+dirty') else ''}` ({e['date']})" for e in mine}))]
        said += sorted({f"control `{_case(e['control']['check'])}` ({e['control']['date']})" for e in mine if e['control']})
        out.append('; '.join(said) + '.\n\n' + _table(head, body, markdown))
    return '\n\n'.join(out)


def format_compare(entries, markdown: bool) -> str:
    head = ['Case', 'Metric', 'vCPUs', 'old', 'new', 'change', 'noise', 'verdict']
    body = [[f"`{_case(e['check'])}`", _name(e), str(e['vcpus']), _num(e['old']), _num(e['new']),
             f"{e['percent']:+.1f}%" if e['percent'] is not None else '—', _noise(e['noise'], e['noise_runs']),
             e['verdict'] + (f" ({e['note']})" if e['note'] else '')] for e in entries]
    return f"{entries[0]['machine']}\n\n{_table(head, body, markdown)}" if entries else 'nothing to compare'


def main(args: list[str]) -> int:
    import argparse
    p = argparse.ArgumentParser(prog='natemu-test bench', description='Stored benchmark numbers (docs/dev/testing.md).')
    sub = p.add_subparsers(dest='what', required=True)
    r = sub.add_parser('report', help='the latest numbers beside their controls')
    r.add_argument('cases', nargs='*', help='parts of case names')
    c = sub.add_parser('compare', help='two commits or runs, per metric')
    c.add_argument('base')
    c.add_argument('tip')
    for s in (r, c):
        g = s.add_mutually_exclusive_group()
        g.add_argument('--json', action='store_true')
        g.add_argument('--markdown', action='store_true')
    a = p.parse_args(args)
    rows, here = load(), host.detect().machine_id
    if a.what == 'report': entries, fmt = report(rows, here, controls(), a.cases), format_report
    else:
        def resolve(rev):
            try: return measured_commit(rev)
            except subprocess.CalledProcessError: return rev
        entries, fmt = compare(rows, a.base, a.tip, here, resolve), format_compare
    print(json.dumps(entries, indent=1) if a.json else fmt(entries, a.markdown))
    return 0
