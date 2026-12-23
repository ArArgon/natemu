"""The desktop profile (suite `desktop`): one check per boot, and one for the EL0 sampler's report. What the cases do, and the
analysis and judge, are run_desktop.py's, whose docstring explains them; the sampler's report is sample_report.py's."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import contextlib
import io
from dataclasses import dataclass
from types import SimpleNamespace

import run_desktop as logic
import sample_report
from testkit.artifacts import RUNTIME
from testkit.driver import Check, Driver, Group


class Desktop(Driver):
    @dataclass
    class Params:
        phases: list                        # of run_desktop.PHASES
        emu: str = 'natemu'                 # or kvm: on the x86 machine
        cap: float = 2400                   # seconds per boot
        wtb_cap: int = 1500                 # webtooling: seconds (guest) before the phase ends, finished or not
        perf_log: bool = False              # the timing log, with the `perf` resident
        sample_us: int = 0                  # the EL0 sampler's interval, with the `profile` resident; 0: not sampled
        guest_perf: bool = False            # the guest's perf over the phases after idle
        norandmaps: bool = False            # an experiment: the guest's user address-space randomization off
        compile_cache: str = 'off'          # or warm: filled by a boot of its own, boot-0
        compile_cache_mb: int | None = None     # warm: the cache's cap in MiB (natemu's default without)

    def groups(self, ctx, case):
        p = case.params
        if bad := [x for x in p.phases if x not in logic.PHASES]: raise ValueError(f'unknown phases {bad}: {logic.PHASES}')
        yield Group('boots', (*(['boot-0'] if p.compile_cache == 'warm' else []), 'boot-1', *(['sample-report'] if p.sample_us else [])))

    def run(self, ctx, case, group):
        p, kernel = case.params, ctx.need('debian-kernel')
        args = SimpleNamespace(**vars(p), name=case.name, out=ctx.out, kernel=kernel, inputs=ctx.need('desktop-inputs'), launch=case.launch,
                               boots=1, vcpus=4, ram=8, sp_iterations=5, wtb_runs=2,
                               web_tooling_inputs=ctx.need('web-tooling-inputs') if 'webtooling' in p.phases else None)
        args.perf_log = p.perf_log or bool(p.sample_us)
        if p.emu == 'natemu':
            build = ctx.need('natemu')
            args.natemu = build / 'release/natemu'
            runtime = ctx.need('profile-runtime') if p.sample_us else ctx.need('perf-runtime') if p.perf_log else build / RUNTIME
            case.launch.set('engine.fexc', str(ctx.need('fexc'))).set('engine.runtime', str(runtime))
        for b in logic.run(ctx, args)['boots']:
            bad = [*b['problems'], *([f'contended: another VM ran during the measurement: {b["contended"]}'] if b['contended'] else [])]
            ctx.check(Check(f'boot-{b["boot"]}', 'fail' if bad else 'match', bad))
        if p.sample_us: ctx.check(self.sample_report(ctx, case.name, kernel))

    def sample_report(self, ctx, name, kernel):
        said = io.StringIO()
        with contextlib.redirect_stdout(said):
            code = sample_report.main(['--profile', f'{ctx.out}/{name}', '--markers', f'{ctx.out}/{name}.markers.tsv', '--perf', f'{ctx.out}/boot-1.perf',
                                       '--kernel-symbols', str(ctx.need('kernel-symbols')), '--boots', str(kernel), '--image', f'{ctx.out}/userland.cpio'])
        (ctx.out / 'sample-report.txt').write_text(said.getvalue())
        return Check('sample-report', 'fail' if code else 'match', [x for x in said.getvalue().splitlines() if x.startswith('problem: ')] if code else [])
