"""fexc --serve --channel from the server's side. The client and the checks are tools/fexc/test_channel.py's, whose docstring
explains them."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)

sys.path.insert(0, str(testenv.ROOT / 'tools' / 'fexc'))
import test_channel as channel
from testkit.driver import Check, Driver, Group

# test_channel.checks' calls, in its order (a check's message holds what it saw, so it is its note, not its name).
NAMES = ('reuse: replies equal the pipe', 'reuse: an empty request ends the server',
         'fork: replies equal the pipe', 'fork: an empty request ends the server',
         'a reply over the cap is an error reply', 'a reply under the cap goes out whole', "stdin's EOF ends a sleeping server",
         'a request over the request area ends the server',
         'refused: channel without a number', 'refused: channel x', 'refused: channel -1', 'refused: channel 99',
         'refused: reply cap without a channel',
         'refused: a mapping too small', 'refused: a mapping without the magic')


class FexcChannel(Driver):
    def groups(self, ctx, case):
        yield Group('channel', checks=NAMES)

    def run(self, ctx, case, group):
        names = iter(NAMES)

        def check(ok, what):
            ctx.check(Check(next(names), 'match' if ok else 'fail', () if ok else [what], what if ok else ''))
        channel.checks(str(ctx.need('fexc')), check)
