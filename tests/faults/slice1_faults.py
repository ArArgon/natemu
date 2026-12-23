"""Precise guest faults against QEMU prefix runs (slice 1, S1e; I7): one check per program and page or table mutation. The cases,
their expected faults and the judge are tests/lib/fault_cases.py and fault_judge.py; run_slice1_faults.py explains them."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import functools
import json
from dataclasses import dataclass

import fault_cases, fault_judge
from testkit import program_harness
from testkit.driver import Check, Driver, Group, Run


class Slice1Faults(Driver):
    @dataclass
    class Params:
        corpus: str                             # an input with programs.json
        probes: bool = True                     # the built-in probes too
        max_block: int = 0                      # instructions per block; 0: no cap
        guest_state_alias: str | None = None    # run-program's --guest-state-alias
        access_slices: int = 1                  # in every Nth case, each access-form program must fault at its own access

    @functools.cache
    def cases(self, ctx, corpus, probes, slices):       # the same for every max_block
        programs = json.loads((ctx.need(corpus) / 'programs.json').read_text())['programs']
        cases = fault_cases.expectations(programs, fault_cases.probes() if probes else [], ctx.out / 'ref')
        for i in range(slices): fault_cases.access_cells(cases[i::slices])
        return cases

    def groups(self, ctx, case):
        p = case.params
        options = (*(['--guest-state-alias', p.guest_state_alias] if p.guest_state_alias else []),
                   *([str(p.max_block)] if p.max_block else []), *program_harness.CODE_SHAPE)
        for c in self.cases(ctx, p.corpus, p.probes, p.access_slices):
            yield Group(c[0], runs=(Run(c[0], fault_judge.case_description(c), options),), data=c)

    def judge(self, ctx, case, group, results):
        r = results[group.name]
        if r.status != 0: yield Check(group.name, 'fail', ['host error']); return
        e = fault_judge.evaluate(group.data, r.report)
        yield Check(group.name, e['outcome'], e['diffs'])
