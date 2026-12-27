"""One check per case of the unmasked floating-point exceptions (I5c). The cases and the judge are run_i5c.py's, whose docstring
explains them."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import functools
import json
from dataclasses import dataclass

from run_i5c import cases, description, dev, judge, ref
from testkit import program_harness
from testkit.driver import Check, Driver, Group, Run


class I5c(Driver):
    """One check per case, each case its own program in a natemu-host of its own."""
    @dataclass
    class Params:
        max_block: int = 0                      # instructions per block; 0: no cap

    @functools.cache
    def cases(self):
        return {c['name']: c for c in cases()}

    def groups(self, ctx, case):
        other = 'fast' if case.launch.get('engine.fp') == 'accurate' else 'accurate'
        for name in self.cases():
            if not name.endswith(f'-{other}'): yield Group(name)      # (a case of one floating-point mode only)

    def run(self, ctx, case, group):
        c, mb = self.cases()[group.name], case.params.max_block
        code, labels = ref.assemble('\n'.join(f'{l}\nl{i}:' for i, l in enumerate(c['lines'])), labels=True)
        offsets = [0] + [labels[f'l{i}'] for i in range(len(c['lines']) - 1)]
        run = ctx.program(Run(c['name'], description(c, code), ((str(mb),) if mb else ()) + tuple(program_harness.CODE_SHAPE)))
        if run.status != 0: problems, kind = [f'driver: {run.stderr.strip()[-300:]}'], 'fail'
        else:
            vm = run.report
            print(f"afp/fp as reported: {(vm.get('afp'), vm.get('fp'))}")
            problems, kind = judge(c, vm, offsets)
        tag = (c['mx'] and c['mx']['tag']) or (c.get('value') or {}).get('tag') or (c['xdev'] and c['xdev'][0])
        if problems: print('FAIL', c['name'], '; '.join(problems)[:400])
        dev.write_results(ctx.out / 'results.json', [{'name': c['name'], 'ok': not problems, 'outcome': kind, 'tag': tag, 'problems': problems}])
        for e in json.loads((ctx.out / 'results.json').read_text())['results']: ctx.check(Check(e['name'], e['outcome'], e['diffs']))
