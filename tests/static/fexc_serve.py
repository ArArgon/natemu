"""fexc --serve against the one-shot CLI: byte-identical object and JSON. The requests and the comparisons are
tools/fexc/test_serve.py's, whose docstring explains them."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import types

sys.path.insert(0, str(testenv.ROOT / 'tools' / 'fexc'))
import test_serve as serve
from testkit.driver import Check, Driver, Group


class FexcServe(Driver):
    def groups(self, ctx, case):
        yield Group('serve', checks=('replies equal the CLI', 'server without report', 'accurate mode sequence'))

    def run(self, ctx, case, group):
        fexc = str(ctx.need('fexc'))
        bad, bad_lean = serve.compare(types.SimpleNamespace(fexc=fexc, mode='reuse', cli=None, corpus=[]))
        moded = serve.modes(fexc, 'reuse')
        for name, n in zip(group.checks, (bad, bad_lean, moded)):
            ctx.check(Check(name, 'fail' if n else 'match', [f'{n} differences (the log names them)'] if n else ()))
