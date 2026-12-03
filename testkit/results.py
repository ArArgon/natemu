"""The one results file a case writes for the framework: {"results": [{"name", "outcome", "diffs"}]}.

    r = Results()                          # name: the entry a loose error belongs to (default "result")
    r.need(cond, "what must hold")         # records a diff when cond is false; returns cond
    r.add("case-a", "match")               # outcomes: match, fail, unsupported, excluded, deviated
    r.write(out / "results.json")          # loose errors become one failing entry; `r.ok` says whether all passed

Also here: the forbidden kernel lines every Linux case refuses (`forbidden_lines`), the judge self-check (`self_check`), and
the builders the older report shapes use (`from_failures`, `from_report`, `from_groups`, `from_rows`)."""
import json
import pathlib

OUTCOMES = ('match', 'fail', 'unsupported', 'excluded', 'deviated')
FORBIDDEN = ('BUG:', 'Oops:', 'Kernel panic', 'Call Trace:')
FORBIDDEN_RE = '|'.join(FORBIDDEN)         # for a judge's own regex: r'SOME-FAIL|' + FORBIDDEN_RE


class Results:
    def __init__(self, name: str = 'result', errors: list | None = None):
        """`errors`: an existing list the collector appends to (a judge that also returns its list)."""
        self.name = name
        self.rows: list[dict] = []
        self.errors: list[str] = errors if errors is not None else []

    def add(self, name: str, outcome: str, diffs=(), **extra):
        """One entry; `extra` are record fields a tool may read besides the three (the VM's final state, say)."""
        assert outcome in OUTCOMES, outcome
        self.rows.append({'name': name, 'outcome': outcome, 'diffs': [str(d) for d in diffs], **extra})
        return self

    def need(self, cond, what: str) -> bool:
        """Record `what` as a diff unless `cond` holds."""
        if not cond: self.errors.append(what)
        return bool(cond)

    def entries(self) -> list[dict]:
        rows = list(self.rows)
        if self.errors or not rows:
            rows.append({'name': self.name, 'outcome': 'fail' if self.errors else 'match', 'diffs': list(self.errors)})
        return rows

    @property
    def ok(self) -> bool:
        return not self.errors and all(r['outcome'] != 'fail' for r in self.rows)

    def write(self, path) -> None:
        pathlib.Path(path).write_text(json.dumps({'results': self.entries()}, indent=1) + '\n')


def forbidden_lines(serial: str) -> list[str]:
    """The lines of a guest's console that carry a kernel BUG, Oops, panic or call trace."""
    return [l for l in serial.splitlines() if any(f in l for f in FORBIDDEN)]


def self_check(judge, golden: str, mutate) -> None:
    """A judge that cannot fail proves nothing: it must accept `golden` and reject mutate(golden) (an AssertionError otherwise).
    `judge(text)` returns a truthy value or an (ok, why) pair for a pass."""
    def passes(text):
        v = judge(text)
        return bool(v[0] if isinstance(v, tuple) else v)
    assert passes(golden), 'the judge rejects the golden output'
    assert not passes(mutate(golden)), 'the judge accepts a mutated golden output: it cannot fail'


# --- builders for runners that keep their own report shapes ---

def _unique(name, taken):
    k = taken.get(name, 0)
    taken[name] = k + 1
    return name if not k else f'{name}#{k + 1}'


def from_entries(entries) -> Results:
    """Entries already {name, outcome, diffs, ...extra fields}: the extra fields stay in the file."""
    r = Results()
    for e in entries:
        r.add(e['name'], e['outcome'], e.get('diffs') or (), **{k: v for k, v in e.items() if k not in ('name', 'outcome', 'diffs')})
    return r


def from_errors(errors, name: str = 'result') -> Results:
    """A whole-run judgement: `errors` empty is one `match` entry, else one `fail` entry carrying them."""
    r = Results(name)
    r.errors.extend(str(e) for e in errors)
    return r


def from_rows(rows) -> Results:
    """Rows {name|case, ok?, problems?, outcome?}: ok defaults true; a row with problems fails."""
    r = Results()
    for x in rows:
        diffs = [str(p) for p in (x.get('problems') or x.get('diffs') or x.get('errors') or [])]
        oc = x.get('outcome') or ('fail' if (x.get('ok') is False or diffs) else 'match')
        if oc == 'ok': oc = 'match'
        r.add(str(x.get('name') or x['case']), oc, diffs)
    return r


def from_failures(cases, failures) -> Results:
    """cases [(name, prefix)]: the failure lines beginning with a case's prefix are its diffs; the rest become `other`."""
    r, taken, claimed = Results(), {}, set()
    for name, prefix in cases:
        mine = [i for i, f in enumerate(failures) if f.startswith(prefix)]
        claimed.update(mine)
        r.add(_unique(name, taken), 'fail' if mine else 'match', [failures[i] for i in mine])
    rest = [f for i, f in enumerate(failures) if i not in claimed]
    if rest: r.add('other', 'fail', rest)
    return r


def program_cases(mode, report):
    """x1/x3/x4 report entries: {'name', 'runs': [{'max_block', 'problems'}]} (the line `<name>: ...` is the QEMU answer's own
    check) or flat {'name', 'max_block'?, 'problems'}; failure lines `<name> (max-block L): p`, or `<name>: p` (x4, QEMU)."""
    cases = []
    for e in report:
        n = e['name']
        if 'runs' in e:
            if mode == 'qemu': cases.append((f'{mode}/{n}/qemu', f'{n}: '))
            cases += [(f"{mode}/{n}/max-block-{r['max_block']}", f"{n} (max-block {r['max_block']}): ") for r in e['runs']]
        elif 'max_block' in e: cases.append((f"{mode}/{n}/max-block-{e['max_block']}", f"{n} (max-block {e['max_block']}): "))
        else: cases.append((f'{mode}/{n}', f'{n}: '))
    return cases


def _entries(node, path):
    if isinstance(node, dict):
        if 'problems' in node or 'runs' in node:
            name = '/'.join(path + [str(node['name'])]) if 'name' in node else '/'.join(path + [f"block={node.get('block')}"])
            for r in node.get('runs') or []:
                yield from _entries(r, [name])
            if node.get('problems') or not node.get('runs'):
                yield name, node.get('problems') or []
        else:
            for k, v in node.items():
                if isinstance(v, (list, dict)): yield from _entries(v, path + [k])
    elif isinstance(node, list):
        for v in node: yield from _entries(v, path)


def from_report(report, failures) -> Results:
    """From a report (a list of entries or a dict of such lists, an entry having `problems` and maybe `runs` with their own):
    one case per entry. Failures the report does not show become an entry of their own."""
    rows = {}
    for name, problems in _entries(report, []):
        n, k = name, 1
        while n in rows:
            k += 1
            n = f'{name}#{k}'
        rows[n] = [str(p) for p in problems]
    if failures and not any(rows.values()):
        rows['failures'] = [str(f) for f in failures]
    r = Results()
    for n, d in rows.items(): r.add(n, 'fail' if d else 'match', d)
    return r


def from_groups(report) -> Results:
    """The group reports of run_k2 and run_nostop: {group: {failures, runs: [{case|mode, vcpus?, block?, ok?, problems?,
    excluded?}]}}; a group without runs is one entry named after it. It restates what the runner judged and adds no check;
    a run carrying `excluded` (a documented deviation excluded by name) is `excluded`; failure lines no run explains are one
    failing entry `<group>`."""
    r, taken = Results(), {}
    for group, g in report.items():
        failures = list(g.get('failures') or [])
        runs = g.get('runs')
        if not runs:
            r.add(group, 'fail' if failures else 'match', failures)
            continue
        failed = 0
        for x in runs:
            case = str(x.get('case') or x.get('mode') or '')
            own = [f for f in failures if f.startswith(f'{group} {case}') and f"block={x.get('block')}" in f] if 'ok' not in x else []
            bad = x.get('ok') is False or bool(x.get('problems')) or bool(own)
            failed += bad
            parts = [case or 'run']
            if x.get('vcpus') is not None and f"vcpus={x['vcpus']}" not in parts[0]: parts.append(f"v{x['vcpus']}")
            if 'block' in x and f"-{x['block']}" not in parts[0]: parts.append(f"b{x['block']}")
            name = _unique(f"{group}/{'-'.join(parts)}", taken)
            if bad: r.add(name, 'fail', [str(p) for p in (x.get('problems') or own or [x])])
            elif x.get('excluded'): r.add(name, 'excluded', [f"excluded by name: {', '.join(sorted(x['excluded']))}"])
            else: r.add(name, 'match')
        if failures and not failed: r.add(group, 'fail', failures)
    return r
