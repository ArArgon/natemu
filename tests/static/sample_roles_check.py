"""The sampler report's word roles on fexc's output: one check per idiom. The corpus and the judge are check_sample_roles.py's,
whose docstring explains them."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)

import check_sample_roles as logic
from testkit.driver import Check, Driver, Group


class SampleRoles(Driver):
    def groups(self, ctx, case):
        for name in logic.CORPUS:
            yield Group(name)
        # The guest tests alone, on forms the corpus does not compile.
        yield Group('rep tests')
        yield Group('vector tests')

    def run(self, ctx, case, group):
        if group.name in ('rep tests', 'vector tests'):
            failures = logic.rep_tests() if group.name == 'rep tests' else logic.vector_tests()
            ctx.check(Check(group.name, 'fail' if failures else 'match', [f'wrong kind for the bytes {h}' for h in failures]))
            return
        fexc = str(ctx.need('fexc'))
        features = logic.feature_overrides()
        print('host features off:', ' '.join(features[1::2]) or 'none')
        afp = 'afp=0' not in features
        bad, code, roles = logic.idiom(fexc, ctx.out, group.name, afp, features)
        if bad:
            print(f'FAIL {group.name}: ' + '; '.join(bad))
            insns = code.word_insns()
            for i, (w, r) in enumerate(zip(code.words, roles)): print(f'      {4 * i:#06x} {w:08x} g={insns[i]} {r}')
        ctx.check(Check(group.name, 'fail' if bad else 'match', bad))
