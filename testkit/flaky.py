"""The one rerun a case may get, and what it may excuse (docs/dev/testing.md, Flaky tests).

A rerun is for a check that ran and failed: never for a lost or doubled check, an error or a crash. The case allows it with
`rerun = "<reason and the work that tracks it>"`. A check that failed and then passed is `flaky`: reported, both outputs kept, not a failure of the run. A check that failed twice failed."""
import dataclasses

from testkit.harness import SubResult


@dataclasses.dataclass
class Attempt:
    ok: bool                        # it passed as a whole (exit status, judge)
    note: str                       # how it ended
    checks: list | None = None      # [SubResult]; None: it reported none
    error: str = ''                 # why it did not end by its checks' verdicts (a crash, a traceback)


def excusable(a: Attempt) -> str:
    """'' when the attempt failed only through checks that ran and failed, else what else is wrong with it."""
    if a.error: return a.error
    if not a.checks: return 'no per-case results'
    names = [c.name for c in a.checks]
    if twice := sorted({n for n in names if names.count(n) > 1}): return f'reported twice: {", ".join(twice[:5])}'
    if not any(c.outcome == 'failed' for c in a.checks): return 'it failed, but none of its checks did'
    return ''


def merge(first: Attempt, second: Attempt) -> list[SubResult]:
    """The checks of both attempts, each once. A check only one attempt reported is `missing`."""
    one, two = ({c.name: c for c in a.checks or ()} for a in (first, second))
    out = []
    for name in dict.fromkeys([*one, *two]):
        a, b = one.get(name), two.get(name)
        if not (a and b):
            c = SubResult(name, 'failed', f'reported only by the {"first attempt" if a else "rerun"}: {(a or b).outcome}'
                          + (f': {(a or b).longrepr}' if (a or b).longrepr else ''), category='missing')
        elif a.outcome != 'failed': c = b
        elif b.outcome == 'passed': c = SubResult(name, 'passed', a.longrepr, category='flaky')
        else:           # each line once, unlabelled: a known bug's message must match them all (testkit/known_bugs.py)
            c = SubResult(name, 'failed', '\n'.join(dict.fromkeys(f'{a.longrepr}\n{b.longrepr}'.splitlines())))
        out.append(dataclasses.replace(c, record={**c.record, 'attempts': 2}))
    return out
