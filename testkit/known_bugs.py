"""Known natemu bugs (owner, November 18): a test that catches one keeps running and reporting, but never blocks a run
or the gate, so bug fixes are never a dependency of test or feature work.

    tests/<family>/known-bugs.toml
    [bug.<id>]
    note = "what is wrong, and where it is recorded"
    cases = ["<suite>/<case>[*]", ...]          # patterns over the node id after `family.toml::` (sub-results included):
                                                # `*` and `?` are wildcards, everything else literal (brackets too)
    message = "REGEX"                           # what the bug's failure says: every line of the failure (blank ones
                                                # aside) must match the whole expression (alternatives with `|`)

A failing test that a glob and the message match is reported as `known-bug` (grouped by bug; the failure's first line is
kept in junit.xml), not as a failure. Another failure of the same test stays a failure. Only a check that ran and failed is
excused: never a missing check, an error (an exception, a crash, a failure outside the checks) or a dead worker.
A matching test that passes is reported as `known-bug-passed`: the bug looks fixed, remove its entry. Neither is in
report.GATE_FAILS. A glob that matches nothing collected is not an error (the variant may not run on this machine).
"""
import functools
import pathlib
import re
import tomllib

FILE = 'known-bugs.toml'


def _pattern(g: str) -> re.Pattern:
    return re.compile(''.join('.*' if c == '*' else '.' if c == '?' else re.escape(c) for c in g) + r'\Z')


@functools.lru_cache(maxsize=None)
def _bugs(family_dir: str) -> tuple:
    f = pathlib.Path(family_dir) / FILE
    if not f.exists(): return ()
    d = tomllib.loads(f.read_text()).get('bug', {})
    for bid, b in d.items():
        if not b.get('message'): raise ValueError(f'{f}: bug.{bid} needs message = "REGEX", what its failure says')
    return tuple((bid, b['note'], tuple(_pattern(g) for g in b['cases']), re.compile(b['message'])) for bid, b in d.items())


def check(family_dir: pathlib.Path) -> None:
    """Raises on an entry that cannot be used: asked at collection, so a bad entry stops the run before it starts."""
    _bugs(str(family_dir))


def says_only(message: re.Pattern, failure: str) -> bool:
    lines = [l.strip() for l in failure.splitlines() if l.strip()]
    return bool(lines) and all(message.fullmatch(l) for l in lines)


def match(nodeid: str, root: pathlib.Path) -> tuple[str, str, re.Pattern] | None:
    """(bug id, note, message) for a node id one of its family's known bugs covers."""
    path, sep, rest = nodeid.partition('::')
    if not sep or not path.endswith('family.toml'): return None
    for bid, note, globs, message in _bugs(str(root / pathlib.Path(path).parent)):
        if any(g.match(rest) for g in globs): return bid, note, message
    return None


class Tracker:
    """Adjusts reports as the run shows them: a known bug's failure becomes `known-bug`, its pass `known-bug-passed`. A
    case's sub-results are reported before the case, so a case that failed only because known bugs among its
    sub-results failed (a runner's exit status) is `known-bug` too; one real sub-result failure keeps it failed."""
    def __init__(self, root: pathlib.Path):
        self.root = root
        self.subs = {}          # parent node id -> [known-bug failures, real failures]

    def adjust(self, rep):
        if rep.when != 'call' and not (rep.when == 'setup' and rep.failed): return rep
        parts = rep.nodeid.split('::')
        parent = '::'.join(parts[:2]) if len(parts) >= 3 else None     # family file and case: a sub-result's name may
                                                                        # hold `::` itself (a cargo test's path)
        m = match(rep.nodeid, self.root)
        props = dict(rep.user_properties)
        if rep.failed:
            # An error is no check's verdict: a harness marks it `own` (a campaign part without CT-END, a crashed script)
            # or gives a category (missing); an exception's report is a traceback object, not a string.
            error = rep.when != 'call' or props.get('testkit-own-failure') or props.get('testkit') or \
                not isinstance(rep.longrepr, str)
            if error or (m and not says_only(m[2], rep.longrepr)): m = None
            if not error and m is None and parent is None and self.subs.get(rep.nodeid, [0, 0])[0] and \
                    not self.subs[rep.nodeid][1]:
                m = ('known-bugs-only', 'every failed sub-result of this case is a known bug', None)
        if m is not None and not rep.skipped and props.get('testkit') != 'flaky':       # flaky: it failed once, so not fixed
            bid, note, _ = m
            if rep.failed:
                first = str(rep.longrepr).strip().splitlines()
                rep.outcome = 'skipped'
                rep.longrepr = (str(rep.location[0]), rep.location[1] or 0, f'{bid}: {note}')      # one summary line per bug
                rep.user_properties.append(('testkit', 'known-bug'))
                rep.user_properties.append(('testkit-failure', (first[0] if first else '')[:240]))  # kept in junit.xml
                if parent: self.subs.setdefault(parent, [0, 0])[0] += 1
                return rep
            rep.user_properties.append(('testkit', 'known-bug-passed'))
            rep.user_properties.append(('testkit-note', f'{bid} looks fixed: remove it from {FILE}'))
            return rep
        if rep.failed and parent: self.subs.setdefault(parent, [0, 0])[1] += 1
        return rep
