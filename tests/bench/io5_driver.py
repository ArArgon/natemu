"""tests/io/run_io5.py's boots as a driver (suite io5): the checks `use` and `verify` are its two boots' problems; a sampled case
has `samples` too, tests/bench/sample_report.py's report of both boots."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import json
from dataclasses import dataclass

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'io'))
import run_io5  # noqa: E402
import sample_report  # noqa: E402

from testkit import driver as drivers, inputs  # noqa: E402
from testkit.driver import Check, Driver, Group  # noqa: E402


class Io5(Driver):
    @dataclass
    class Params:
        backend: str = 'natemu'             # natemu | qemu | kvm
        vcpus: int = 4                      # qemu, kvm (natemu: the launch's)
        ram: int = 8                        # GiB, as vcpus
        limit: int = 7200                   # seconds of the use boot
        mitigations_off: bool = False
        solo_build: bool = False
        i386: bool = False
        perf_log: bool = False
        sample: bool = False                # sample every vCPU every sample_us, and report
        sample_us: int = 250
        window: float = 10

    def groups(self, ctx, case):
        yield Group('io5', checks=('use', 'verify', *(['samples'] if case.params.sample else [])))

    def run(self, ctx, case, group):
        p = case.params
        folder = ctx.out / 'inputs-src' / 'io5-inputs'      # run_io5 clones disk.raw keeping its mode: a writable clone
        folder.parent.mkdir(parents=True, exist_ok=True)
        inputs.writable_clone(ctx.need('io5-inputs'), folder)
        out = ctx.out / 'io5'
        natemu = p.backend == 'natemu'
        args = run_io5.options(backend=p.backend, inputs=folder, out=out, vcpus=p.vcpus, ram=p.ram, limit=p.limit,
                               natemu=drivers.natemu().stub if natemu else None, launch=ctx.launch_file if natemu else None,
                               mitigations_off=p.mitigations_off, solo_build=p.solo_build, i386=p.i386, perf_log=p.perf_log,
                               sample_us=p.sample_us if p.sample else None, lock=ctx.out / 'vm.lock')
        run_io5.run(args)
        phases = json.loads((out / 'result.json').read_text())['phases']
        for name in ('use', 'verify'):
            problems = phases[name]['problems'] if name in phases else ['the boot did not run']
            ctx.check(Check(name, 'fail' if problems else 'match', problems))
        if p.sample:
            profiles = [{'name': str(out / f'sample-{x}'), 'markers': str(out / f'markers-{x}.tsv'), 'perf': str(out / f'perf-{x}.log')}
                        for x in ('use', 'verify')]
            problems = sample_report.reports(profiles, [], p.window, str(ctx.need('kernel-symbols')), None, str(folder / 'vmlinuz'))
            ctx.check(Check('samples', 'fail' if problems else 'match', problems))
