"""run_io_stress.py as a driver: one VM; its fixture, judges and self-check are that script's."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
from dataclasses import dataclass

import run_io_stress as logic
from testkit.driver import Check, Driver, Group, Run


class IoStress(Driver):
    @dataclass
    class Params:
        cpus: int = 2
        forced: bool = False        # the io-test-hooks host and resident
        cycles: int = 0             # 0: 64 forced, else 512
        seed: int = 0x15a4e35
        self_check: bool = False    # assembly and the oracles' negative controls, no VM

    def groups(self, ctx, case):
        yield Group('self-check' if case.params.self_check else 'result')

    def run(self, ctx, case, group):
        p = case.params
        if p.self_check: logic.self_check(); ctx.check(Check(group.name)); return
        cycles = p.cycles or (64 if p.forced else 512)
        work = ctx.out / 'fixture'; work.mkdir(); c = logic.fixture(work, p.cpus, cycles, p.seed, p.forced)
        options = ['--io-stress', '--io-stress-cycles', cycles, '--io-stress-seed', p.seed, '--code-shape']
        if p.forced: options += ['--io-stress-forced']
        r = ctx.program(Run(group.name, (work / 'program.txt').read_text(), options, sets={'machine.ram': hex(c['ram'])},
                            build='hooks' if p.forced else 'natemu', deadline=120, timed=True))
        timeout = r.status == 'timeout'
        errors = logic.judge_run(c, p.cpus, r.status, timeout, r.stderr, r.stdout)
        ctx.check(Check(group.name, 'fail' if errors else 'match', errors))
