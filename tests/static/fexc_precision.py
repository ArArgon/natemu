"""The slice-1 precision guarantee on the code fexc emits: one check per program. The corpora and the judge are
tools/fexc/verify_precision.py's, whose docstring explains them."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
from collections import Counter
from dataclasses import dataclass

sys.path.insert(0, str(testenv.ROOT / 'tools' / 'fexc'))
import verify_precision as logic  # noqa: E402
from testkit.driver import Check, Driver, Group  # noqa: E402
import fexc_compile  # noqa: E402


class FexcPrecision(Driver):
    @dataclass
    class Params:
        bits32: bool = False

    def groups(self, ctx, case):
        for label, progs in logic.corpora32() if case.params.bits32 else logic.corpora():
            progs = logic.programs(progs)
            names = Counter(p['name'] for p in progs)
            yield Group(f'{label}(NO_CODE)', data=(label, list(names)))
            for p in progs:     # a name that several programs have gets the program's bytes
                yield Group(f'{label}/{p["name"]}' + (f' {p["code"]}' if names[p['name']] > 1 else ''), data=(label, p))

    def run(self, ctx, case, group):
        logic.FEXC = str(ctx.need('fexc'))
        fexc_compile.BITS[:] = ['--bitness', '32', '--push-run'] if case.params.bits32 else []   # (the stack check runs as the host asks for them: M2 task 4)
        label, of = group.data
        problems = logic.unlisted(label, of) if isinstance(of, list) else logic.check(label, of, ctx.out)
        ctx.check(Check(group.name, 'fail' if problems else 'match', problems))
