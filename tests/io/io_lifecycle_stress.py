"""run_io_lifecycle_stress.py as a driver: one VM of 64 reset or disable generations; its fixture, judge and self-check are
that script's."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
from dataclasses import dataclass

import run_io_lifecycle_stress as logic
import judges
from testkit.driver import Check, Driver, Group, Run


class IoLifecycleStress(Driver):
    @dataclass
    class Params:
        case: str = 'reset'         # reset or disable
        corrupt_cycle: int = 0      # negative control: corrupt one completion; passes only when the oracle catches it
        self_check: bool = False    # assembly and the oracle's negative controls, no VM

    def groups(self, ctx, case):
        p = case.params
        yield Group('self-check' if p.self_check else 'corruption-caught' if p.corrupt_cycle else 'result')

    def run(self, ctx, case, group):
        p = case.params
        if p.self_check: logic.self_check(); ctx.check(Check(group.name)); return
        work = ctx.out / 'fixture'; work.mkdir(); meta = logic.fixture(p.case, work, p.corrupt_cycle)
        r = ctx.program(Run(group.name, (work / 'program.txt').read_text(),
                            ['--code-shape', '--io-disk', work / 'disk.raw', '--io-script', meta['mode']],
                            deadline=120, timed=True))
        timeout = r.status == 'timeout'
        errors = logic.judge_run(meta, work, r.status, timeout, r.stderr, r.stdout)
        if p.corrupt_cycle:     # judges.must_fail reads the run's record
            logic.save(ctx.out / 'result.json', {'pass': not errors, 'errors': errors})
            ok, why = judges.must_fail(ctx.out)
            ctx.check(Check(group.name, 'match' if ok else 'fail', [] if ok else [why]))
        else: ctx.check(Check(group.name, 'fail' if errors else 'match', errors))
