"""run_io_pending_compiler.py as a driver: one VM with one compiler reply held; its fixture and judge are that script's."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import json
import struct
from dataclasses import dataclass

import run_io_pending_compiler as logic
from testkit.driver import Check, Driver, Group, Run


class IoPendingCompiler(Driver):
    @dataclass
    class Params:
        self_check: bool = False    # the judge's own controls, no VM

    def groups(self, ctx, case):
        yield Group('self-check' if case.params.self_check else 'result')

    def run(self, ctx, case, group):
        if case.params.self_check: logic.self_check(); ctx.check(Check(group.name)); return
        work = ctx.out / 'fixture'; work.mkdir(); meta = logic.fixture(work)
        r = ctx.program(Run(group.name, (work / 'program.txt').read_text(), ['--compile-deadline-ms', '10000', '--code-shape', '--io-pending'],
                            deadline=120))
        timeout = r.status == 'timeout'
        stderr = r.stderr
        try:
            state, memory, pending = logic.records(stderr)
            report = json.loads(r.stdout)
            errors = logic.judge(meta, report, state, memory, pending, stderr, r.status, timeout)
        except (ValueError, KeyError, TypeError, IndexError, struct.error) as error: errors = [f'invalid report: {error}']
        ctx.check(Check(group.name, 'fail' if errors else 'match', errors))
