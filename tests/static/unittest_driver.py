"""unittest tests as a driver's checks, one per test method (`Class.test_x`). The running and the judging of skips are
tests/lib/run_unittest.py's, whose docstring explains them."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import json
import unittest
from dataclasses import dataclass

import run_unittest
from testkit.driver import Check, Driver, Group


def _tests(suite):
    for t in suite:
        yield from _tests(t) if isinstance(t, unittest.TestSuite) else [t]


class Unittest(Driver):
    @dataclass
    class Params:
        name: str       # as `python -m unittest` takes it: module or module.Class

    def _env(self, ctx):
        if 'fexc' in ctx.uses: run_unittest.use_fexc(ctx.need('fexc'))

    def groups(self, ctx, case):
        self._env(ctx)
        name = case.params.name
        tests = _tests(unittest.defaultTestLoader.loadTestsFromNames([name]))
        yield Group(name, checks=tuple('.'.join(t.id().split('.')[-2:]) for t in tests))

    def run(self, ctx, case, group):
        self._env(ctx)
        run_unittest.run([group.name], ctx.out)
        for r in json.loads((ctx.out / 'results.json').read_text())['results']:
            ctx.check(Check(r['name'], r['outcome'], r['diffs']))
