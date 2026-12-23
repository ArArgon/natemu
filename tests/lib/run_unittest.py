#!/usr/bin/env python3
"""Run unittest tests as one framework case, each test method reported as its own result.

The framework runs it through tests/static/unittest_driver.py (NAME as `python -m unittest` takes it: module.Class).

unittest exits 0 when every test is skipped, so a skip is judged here: a test this Mac cannot run (its reason starts with
NOT_HERE) is `not-runnable`, which a gate lists until a Mac that can has run it; any other skip is a missing input and
fails, as does a run of no tests. Writes OUT_DIR/results.json."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import os
import unittest

sys.path.insert(0, str(testenv.ROOT))
from testkit import results  # noqa: E402

NOT_HERE = 'not on this Mac: '


class Collect(unittest.TextTestResult):
    """TextTestResult that also keeps one (outcome, diffs) per test; a failing subtest fails its test."""

    def __init__(self, *a, **kw):
        super().__init__(*a, **kw)
        self.tests = {}

    def _record(self, test, outcome, diff=None):
        row = self.tests.setdefault(test.id().split(' ')[0], ['match', []])
        if row[0] != 'fail': row[0] = outcome
        if diff: row[1].append(str(diff)[-800:])

    def addSuccess(self, test):
        super().addSuccess(test)
        self._record(test, 'match')

    def addFailure(self, test, err):
        super().addFailure(test, err)
        self._record(test, 'fail', self.failures[-1][1])

    def addError(self, test, err):
        super().addError(test, err)
        self._record(test, 'fail', self.errors[-1][1])

    def addSubTest(self, test, subtest, err):
        super().addSubTest(test, subtest, err)
        if err is not None: self._record(test, 'fail', f'{subtest.id()}: {err[1]!r}')

    def addUnexpectedSuccess(self, test):
        super().addUnexpectedSuccess(test)
        self._record(test, 'fail', 'unexpected success')

    def addSkip(self, test, reason):
        super().addSkip(test, reason)
        if reason.startswith(NOT_HERE): self._record(test, 'not-runnable', reason)
        else: self._record(test, 'fail', f'skipped, so nothing was checked: {reason}')


def use_fexc(path) -> None:
    """The compiler the test modules take, read when they are imported."""
    os.environ['FEXC'] = str(path)


def run(names, out: pathlib.Path) -> int:
    suite = unittest.defaultTestLoader.loadTestsFromNames(names)
    timed = {'durations': 0} if sys.version_info >= (3, 12) else {}
    r = unittest.TextTestRunner(resultclass=Collect, **timed).run(suite)
    res = results.Results()
    for name, (outcome, diffs) in r.tests.items():
        res.add('.'.join(name.split('.')[-2:]), outcome, diffs)
    if not r.tests: res.need(False, f'no test ran: {" ".join(names)}')
    res.write(out / 'results.json')
    # (a class or module that failed in setUp is in r.errors under its own name, so res.ok covers it)
    return 0 if res.ok and r.wasSuccessful() else 1

