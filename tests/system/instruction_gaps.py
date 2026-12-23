"""COR-02/03/05/06 probes: one check per form, privilege level and block size, against the run of its prefix alone. The forms
and their expected states are run_instruction_gaps.py's, whose docstring explains them."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
from dataclasses import dataclass

import run_instruction_gaps as logic
from testkit.driver import Check, Driver, Group, Run


class InstructionGaps(Driver):
    @dataclass
    class Params:
        max_block: int | None = None            # None: both the default block size and 1

    def groups(self, ctx, case):
        blocks = [case.params.max_block] if case.params.max_block is not None else [None, 1]
        shared = {}      # (prefix-only description, block) -> the cases that share its run: one group, named like the first
        for c in logic.cases():
            for cpl in c.get('cpls', (0, 3)):
                for block in blocks:
                    name = f'{c["name"]}-cpl{cpl}-block{block}'
                    shared.setdefault((logic.description(c, cpl, True), block), []).append((name, c, cpl))
        for (prefix, block), cells in shared.items():
            options = ('--code-shape', '--guest-state-alias', hex(logic.ALIAS), *([block] if block else []))
            run = lambda name, text: Run(name, text, options, {'debug.run.watchdog': 5}, deadline=30)
            yield Group(cells[0][0], checks=tuple(n for n, _, _ in cells),
                        runs=(run('prefix', prefix), *(run(n, logic.description(c, cpl)) for n, c, cpl in cells)), data=cells)

    def judge(self, ctx, case, group, results):
        r0 = results['prefix']
        before = r0.report if r0.status == 0 else None
        for name, c, cpl in group.data:
            r = results[name]
            got = r.report if r.status == 0 else None
            errors = [f'prefix/probe error {r0.status}/{r.status}'] if not before or before['stop'] != 'reached' or not got else logic.judge(c, cpl, before, got)
            yield Check(name, 'fail' if errors else 'match', errors, c.get('oracle_basis', 'documented instruction contract'))
