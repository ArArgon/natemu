"""run_s4a.py's driver (the parts and their rows are explained there)."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import types
from dataclasses import dataclass

from run_s4a import case_away_link_check, case_block_at_oracle, case_flush_store
from testkit.driver import Check, Driver, Group, build


# The rows each part reports.
CHECKS = {
    'block-at-oracle': ('block-at-oracle/k1-store-oracle', 'block-at-oracle/stop-store-oracle'),
    'flush-store': tuple(f'flush-store/{n}' for n in (
        'code-exhaust-n2', 'code-exhaust-n4', 'record-exhaust-n2', 'l2-limit-exhaust-n2', 'hlt-epochs-n4', 'cold-ap-epochs',
        'init-repark', 'active-peers', 'deferred-device', 'page-catchup', 'mmio-ones-page-race', 'store-epoch-rollover',
        'stop-test-flush', 'store-test-reclaim', 'store-gen-rolled-dma', 'linker-pages-race', 'store-contended-retry',
        'store-fallback-step', 'store-lost-epoch', 'too-big-bad-reply')),
    'away-link-check': ('away-link-check',),
}
CASES = {
    'block-at-oracle': case_block_at_oracle,
    'flush-store': case_flush_store,
    'away-link-check': case_away_link_check,
}


class S4a(Driver):
    @dataclass
    class Params:
        only: str                       # of CASES, comma-separated

    def groups(self, ctx, case):
        for name in case.params.only.split(','):
            yield Group(name, checks=CHECKS[name], data=name)

    def run(self, ctx, case, group):
        host, runtime = build('natemu')
        a = types.SimpleNamespace(fexc=str(ctx.need('fexc')), out=ctx.out, launch=ctx.launch_file, build=build, hooks_host=None, hooks_runtime=None)
        if 'hooks' in ctx.uses: a.hooks_host, a.hooks_runtime = build('hooks')
        rows, _ = CASES[group.data](a, host, runtime)
        for row in rows:
            name = row['name'] if row['name'] == group.data else f"{group.data}/{row['name']}"
            ctx.check(Check(name, 'match' if row['ok'] else 'fail', row['problems']))
