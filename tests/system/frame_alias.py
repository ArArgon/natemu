"""Guest memory must not access the generated-code state alias: one check per form and privilege level, against the run of
its prefix alone. The forms and their expected states are run_frame_alias.py's, whose docstring explains them."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
from dataclasses import dataclass

import run_frame_alias as logic
from testkit.driver import Check, Driver, Group, Run
import frame_alias_program  # noqa: E402


class FrameAlias(Driver):
    @dataclass
    class Params:
        max_block: int | None = None            # None: the default block size
        guest_state_alias: str | None = None    # run-program's --guest-state-alias

    def groups(self, ctx, case):
        p = case.params
        options = ('--code-shape', *([str(p.max_block)] if p.max_block else []),
                   *(['--guest-state-alias', hex(int(p.guest_state_alias, 0))] if p.guest_state_alias is not None else []))
        shared = {}     # prefix-only description -> the cases that share its run: one group, named like the first
        for c in logic.cases():
            for cpl in (0, 3):
                shared.setdefault(frame_alias_program.description(c, cpl, True)[0], []).append((f'{c["name"]}-cpl{cpl}', c, cpl))
        run = lambda name, text: Run(name, text, options, {'debug.run.watchdog': 5}, deadline=30)
        for prefix, cells in shared.items():
            yield Group(cells[0][0], checks=tuple(n for n, _, _ in cells),
                        runs=(run('prefix', prefix), *(run(n, frame_alias_program.description(c, cpl)[0]) for n, c, cpl in cells)), data=cells)

    def judge(self, ctx, case, group, results):
        r0 = results['prefix']
        before = r0.report if r0.status == 0 else None
        for name, c, cpl in group.data:
            r = results[name]
            got = r.report if r.status == 0 else None
            _, at, end = frame_alias_program.description(c, cpl)
            errors = ([f'prefix failed: {r0.status}'] if not before or before['stop'] != 'reached' else
                      [f'probe failed: {r.status}'] if not got else frame_alias_program.judge(c, before, got, at, end))
            yield Check(name, 'fail' if errors else 'match', errors)
