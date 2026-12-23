"""K1: the code cache across CR3 loads, INVLPG and control changes. The programs, their runs and what each must show are
run_k1.py's, whose docstring explains them; here are only the checks' names and the way a run starts."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import types
from dataclasses import dataclass, field

import run_k1 as logic
from testkit import program_harness
from testkit.driver import Check, Driver, Group, Run

ALONE = {'arena-full': ('arena-full',), 'regions-irq': ('regions-irq',),
         'pcid-study': tuple(f'pcid-study/{x}' for x in ('cr3-link', 'invlpg-page', 'cr3-invlpg-excl', 'l1-triple'))}
runs_as = lambda extra, check=True: (' (max-block 1)' if extra else '') + ('' if check else ' (no check)')      # as run_k1.py's failures say it


def checks(part, n=1, name=None, mode=None, _=None):
    """The checks of one of run_k1.parts: one per entry of its report, named as `label` names it."""
    at = f'k1-{name}@{n}'
    if part is logic.program_runs: return [at + runs_as(*v) for v in logic.variants_of(name)]
    if part is logic.adv_runs: return [f'adv-{name}@{n}' + runs_as(extra) for extra in logic.adv_extras(name)]
    if part is logic.fill_runs: return [f'k1-{x}@1-fa{m}' for x in logic.fill_names(n) for m in logic.fill_modes(x)]
    if part is logic.round_counts: return []
    return [at + {logic.l1_counts: ' counts', logic.page_counts: '-page', logic.diff_counts: '-diff', logic.page_mode_run: f'-{mode}'}[part]]


def label(entry):
    return entry['name'] + runs_as(entry.get('max_block'), entry.get('check', True)) + (' counts' if 'counts' in entry else '')


def across(part, args):
    """The check of what a part says beyond its runs' entries, if it does."""
    return 'counts' if part is logic.round_counts else 'fa-fill-counts retries' if (part, *args) == (logic.fill_runs, ['fa-fill-counts']) else None


class K1(Driver):
    @dataclass
    class Params:
        cpus: list = field(default_factory=lambda: [1])
        programs: list | None = None    # only these programs (and no counts over the rounds)
        store_test: bool = False        # the store's test hook, with a store of two regions
        alone: str | None = None        # one of ALONE instead
        timeout: int = 1500             # seconds a run may take before it is killed as hung

    def options(self, case, start=None):
        p = case.params
        return types.SimpleNamespace(cpus=p.cpus, programs=p.programs, store_test=p.store_test, k=50, page_currency='on', launch=case.launch, start=start)

    def groups(self, ctx, case):
        if alone := case.params.alone: yield Group(alone, ALONE[alone]); return
        a = self.options(case)
        if nothing := logic.selects_nothing(a): raise ValueError(f'no program {", ".join(nothing)} at {a.cpus} vCPUs')
        for part, args in logic.parts(a):
            names, more = checks(part, *args), across(part, args)
            yield Group(names[0] if names else more, (*names, *([more] if more else [])), data=(part.__name__, args))

    def run(self, ctx, case, group):
        def start(build, text, name, options, sets, shape):
            r = ctx.program(Run(name, text, (*program_harness.frame_alias_args(), *(program_harness.CODE_SHAPE if shape else []), *options), sets, build, case.params.timeout))
            return r.status, r.report, r.stderr[-1800 if r.status == 'timeout' else -2000:]
        a = self.options(case, start)
        if case.params.alone: found = dict(getattr(logic, group.name.replace('-', '_'))(a))
        else:
            (part, args), report, found = group.data, [], {}
            failures = getattr(logic, part)(a, *args, report)
            for e in report: found.setdefault(label(e), []).extend(e['problems'])      # (a late `low-cr3` ran again: one check)
            rest = failures[sum(len(e['problems']) for e in report):]
            if (more := across(getattr(logic, part), args)) or rest: found[more or 'failures'] = rest
        for name, problems in found.items(): ctx.check(Check(name, 'fail' if problems else 'match', problems))
