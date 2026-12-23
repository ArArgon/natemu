"""Mapped device memory, the resident side: one check per program and block size. The programs and what each must show are
run_mapped.py's, whose docstring explains them."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
from dataclasses import dataclass

import run_mapped as logic
from testkit import program_harness
from testkit.driver import Check, Driver, Group, Run


class Mapped(Driver):
    @dataclass
    class Params:
        part: str                               # a key of run_mapped.CASES

    def groups(self, ctx, case):
        for index, (name, text, extra, check, *hooks) in enumerate(logic.CASES[case.params.part]()):
            for block in logic.BLOCKS:
                options = (*program_harness.frame_alias_args(), *program_harness.CODE_SHAPE, *([block] if block else []), *extra)
                run = lambda label, t: Run(label, t, options, build='hooks' if hooks else 'natemu', deadline=300)
                runs = tuple(run(target, t) for target, t in text.items()) if isinstance(text, dict) else (run('program', text),)
                yield Group(f'{name}/block-{block}', runs=runs, data=(index, block, isinstance(text, dict)))

    def judge(self, ctx, case, group, results):
        index, block, variants = group.data
        check = logic.CASES[case.params.part]()[index][3]       # a function of the case: made again, not stored with the group
        if variants:  # variants of one program, judged together
            outs, problems = {}, []
            for target, r in results.items():
                outs[target], p = logic.outcome(r.status, r.report, r.stderr)
                problems += p
            problems = problems or check(outs)
        else:
            r = results['program']
            o, problems = logic.outcome(r.status, r.report, r.stderr)
            problems = problems or (check(o, block) if getattr(check, '_takes_block', False) else check(o))
        yield Check(group.name, 'fail' if problems else 'match', problems)
