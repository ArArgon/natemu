"""<run>/checks.jsonl: one line per result, written by the controller when the result arrives, for every harness, so a run that
is still going or was stopped can be read too. `natemu-test compare OLD NEW` compares two runs over it.

    {"id": "tests/smp/family.toml::smp/kicks::adversarial", "outcome": "flaky", "seconds": null, "attempts": 2, "message": "..."}

`outcome` is passed, failed, skipped or a category of testkit/report.py; `seconds` is null where the harness has no time for a
part of a case; `settings` says what `--set`
did; a harness adds fields through its result's `record` (testkit/harness).
The machine and the commit are the run's, once, in run.json."""
import json
import pathlib

from testkit import report as reports

FILE = 'checks.jsonl'
MESSAGE = 4000
GOOD = ('passed', 'reused', 'measured')         # results that need no message in a comparison


def line(rep) -> dict:
    props = dict(rep.user_properties)
    why = rep.longrepr[2] if isinstance(rep.longrepr, tuple) else str(rep.longrepr) if rep.longrepr else props.get('testkit-note', '')
    notes = [v for k, v in rep.user_properties if k == 'testkit-settings']         # what --set did (testkit.settings)
    if 'testkit-failure' in props: why += f'\n{props["testkit-failure"]}'          # a known bug's own text
    return {'id': rep.nodeid, 'outcome': reports.category(rep) or rep.outcome, 'seconds': round(rep.duration, 3) or None,
            'attempts': 1, **({'settings': notes} if notes else {}), **props.get('testkit-record', {}),
            'message': why[:MESSAGE]}


def append(rundir: pathlib.Path, rec: dict) -> None:
    rundir.mkdir(parents=True, exist_ok=True)
    with open(rundir / FILE, 'a') as f: f.write(json.dumps(rec) + '\n')


def load(rundir: pathlib.Path) -> dict:
    """{id: line}. An id reported again (a clean-up that failed after its test passed, a doubled name) keeps its failure."""
    out = {}
    for l in (rundir / FILE).read_text().splitlines():
        try: r = json.loads(l)
        except ValueError: continue             # the line being written
        if r['id'] in out and out[r['id']]['outcome'] in reports.GATE_FAILS: continue
        out[r['id']] = r
    return out


def _run(arg: str) -> tuple[pathlib.Path, dict, dict]:
    from testkit import runs
    d = pathlib.Path(arg) if (pathlib.Path(arg) / FILE).is_file() else runs._find(arg)
    if d is None or not (d / FILE).is_file(): raise SystemExit(f'natemu-test compare: no {FILE} for {arg} (a run id or a run folder)')
    try: info = json.loads((d / 'run.json').read_text())
    except (OSError, ValueError): info = {}
    return d, info, load(d)


def compare(old: tuple, new: tuple) -> dict:
    """What the two runs' checks say: lost, gained, changed verdicts, and seconds per family where one machine ran both."""
    (_, i0, a), (_, i1, b) = old, new
    text = lambda r: '' if r['outcome'] in GOOD else r.get('message', '')
    out = {'checks': [len(a), len(b)], 'lost': sorted(a.keys() - b.keys()), 'gained': sorted(b.keys() - a.keys()),
           'changed': [{'id': n, 'old': a[n]['outcome'], 'new': b[n]['outcome'], 'message': text(b[n]) or text(a[n])}
                       for n in sorted(a.keys() & b.keys()) if a[n]['outcome'] != b[n]['outcome']]}
    if not i0.get('machine') or i0.get('machine') != i1.get('machine'): return {**out, 'seconds': None}
    fams = {}
    for n in a.keys() & b.keys():           # whole cases that ran in both, each the same amount of work
        x, y = a[n], b[n]
        parts = n.split('::')               # a driver's checks have no whole case beside them
        if (len(parts) > 2 and '::'.join(parts[:2]) in a) or not (x['seconds'] and y['seconds']) or 'reused' in (x['outcome'], y['outcome']) or \
                x['attempts'] != y['attempts']: continue
        t = fams.setdefault(n.split('::')[0].removeprefix('tests/').removesuffix('/family.toml'), [0, 0.0, 0.0])
        t[0] += 1; t[1] += x['seconds']; t[2] += y['seconds']
    return {**out, 'seconds': {f: {'cases': n, 'old': round(s, 1), 'new': round(t, 1)} for f, (n, s, t) in sorted(fams.items())}}


def main(args: list[str]) -> int:
    """`compare OLD NEW [--json]`: exit status 0 when both runs report the same checks with the same verdicts, else 1."""
    names = [a for a in args if a != '--json']
    if len(names) != 2: print('natemu-test compare OLD NEW [--json]     (run ids or run folders)'); return 2
    old, new = map(_run, names)
    r = compare(old, new)
    if '--json' in args: print(json.dumps(r, indent=1))
    else:
        for tag, (d, info, _), n in zip(('old', 'new'), (old, new), r['checks']):
            print(f'{tag}: {n} checks, {info.get("chip", "machine unknown")}, commit {info.get("commit", "unknown")[:12]}, {d}'
                  + ('' if (d / 'result.json').exists() else '  (NOT FINISHED: what it lacks may still come)'))
        for what in ('lost', 'gained'):
            if r[what]: print(f'{what} ({len(r[what])}):', *r[what], sep='\n    ')
        if r['changed']: print(f'changed ({len(r["changed"])}):')
        for c in r['changed']:
            print(f'    {c["old"]} -> {c["new"]}: {c["id"]}' + ''.join(f'\n        {l}' for l in c['message'].splitlines()[:3]))
        if not (r['lost'] or r['gained'] or r['changed']): print('the same checks with the same verdicts')
        if r['seconds'] is None: print('time: not compared (two machines, or an unknown one)')
        for f, t in (r['seconds'] or {}).items():
            print(f'time {f:14} {t["old"]:9.1f} s -> {t["new"]:9.1f} s  ({t["cases"]} cases that ran in both)')
    return 1 if r['lost'] or r['gained'] or r['changed'] else 0
