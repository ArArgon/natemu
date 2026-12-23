"""The profiling boots of the guest benchmarks (docs/dev/el0-sampler.md): tools/bench/run.py's boot, then the report of what it left."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import coldtrip_report
import sample_report
from bench_boot import Boot, exit_check
from testkit.driver import Check


class Sample(Boot):
    """A sampled boot and sample_report.py's report of it, whose problems fail the case as a boot that is not verified does."""
    def run(self, ctx, case, group):
        rc, name = self.boot(ctx, case), ctx.out / self.record(case)
        problems = [] if rc == 3 else sample_report.reports([dict(name=str(name), markers=f'{name}.markers.tsv', perf=f'{name}.perf')], [], 1.0,
                                                            ctx.need('kernel-symbols'), ctx.need('bench-image'), ctx.need('debian-kernel'))
        if problems and not rc: ctx.check(Check(case.name, 'fail', problems))
        else: exit_check(ctx, case.name, rc)


class Coldtrip(Boot):
    """The boot of the image's coldtrip program and coldtrip_report.py's judgement of it."""
    def record(self, case) -> str:
        return coldtrip_report.NAME

    def run(self, ctx, case, group):
        rc = self.boot(ctx, case)
        exit_check(ctx, case.name, rc if rc not in (0, 1) else coldtrip_report.report(ctx.out) or rc)
