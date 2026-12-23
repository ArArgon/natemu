"""run_s4.py's driver (the parts, programs and cases are explained there)."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import types
from dataclasses import dataclass

from run_s4 import FP_STEPS, cases, debug, guest_state_alias, programs, stop_fp, stop_rep
from testkit.driver import Check, Driver, Group, build


# The names of `cases`' rows (its table and the SMP one), each at block sizes default and 1.
CASE_NAMES = ('hlt-tf', 'dr7-io-no-de', 'mmio-store', 'mmio-load', 'mmio-miss', 'xbp-len01', *FP_STEPS, 'smp-own-registers')
CHECKS = {'cases': [(n, b) for n in CASE_NAMES for b in (None, 1)],
          'stop-fp': [('pending-stop-fp-rerun', None)],
          'stop-rep': [(m, b) for m in ('rep-move', 'rep-svc') for b in (None, 1)]}
PARTS = {'cases': cases, 'stop-fp': stop_fp, 'stop-rep': stop_rep}


class S4(Driver):
    @dataclass
    class Params:
        only: str = 'programs,cases'
        programs: str = ''              # of debug.PROGRAMS, comma-separated; empty: all
        guest_state_alias: str = ''     # run-program's --guest-state-alias (program_harness.frame_alias_args)

    def groups(self, ctx, case):
        p = case.params
        for part in p.only.split(','):
            if part == 'programs':
                for name in p.programs.split(',') if p.programs else debug.PROGRAMS:
                    yield Group(f'programs/{name}', checks=tuple(f'programs/{name}/block-{b}' for b in (None, 1)), data=(part, name))
            else:
                yield Group(part, checks=tuple(f'cases/{n}/block-{b}' for n, b in CHECKS[part]), data=(part, None))

    def run(self, ctx, case, group):
        part, name = group.data
        host, runtime = build('natemu')
        a = types.SimpleNamespace(host=host, runtime=runtime, fexc=ctx.need('fexc'), out=ctx.out, launch=ctx.launch_file,
                                  programs=[name])
        with guest_state_alias(case.params.guest_state_alias):
            report = {}
            failures = (programs if part == 'programs' else PARTS[part])(a, report)
        # A case is reported when its row or a failure line shows that it ran: one the part left out is missing.
        kind = 'programs' if part == 'programs' else 'cases'
        ran = [f"{kind}/{r.get('case') or r.get('program')}/block-{r['block']}" for r in report[kind]['rows']]
        claimed = set()
        for check in dict.fromkeys([*group.checks, *ran]):
            _, what, block = check.split('/')
            # (a quiet twin that failed is both block sizes' failure: neither ran or was compared)
            prefixes = ((f'{what} block={block[6:]}', f'{what} quiet twin') if part == 'programs' else
                        (f'case {what} block={block[6:]}',))
            mine = [f for f in failures if f.startswith(prefixes)]
            claimed.update(mine)
            if mine or check in ran: ctx.check(Check(check, 'fail' if mine else 'match', mine))
        if rest := [f for f in failures if f not in claimed]: ctx.check(Check(f'{group.name}/other', 'fail', rest))
