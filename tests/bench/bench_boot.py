"""What the drivers of the guest benchmarks share: the boot of the bench initramfs (tools/bench/run.py), its vCPUs and the check of a
script's exit status."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import dataclasses
import types

from testkit import driver as drivers, settings
from testkit.driver import Check, Driver, Group


def vcpus(given: int | None) -> str:
    """The guest's vCPUs: the case's, else `--set machine.vcpus=N`, else 1."""
    if given is not None: return str(given)
    return str(next((s.value for s in settings.RUN.sets if s.key == 'machine.vcpus'), 1))


def exit_check(ctx, name: str, rc: int) -> None:
    """A script's exit status as a check."""
    why = 'contended: another VM ran during the measurement' if rc == 3 else f'exit {rc}: see the log and the records in {ctx.out}'
    ctx.check(Check(name) if not rc else Check(name, 'fail', [why]))


class Boot(Driver):
    """tools/bench/run.py: one boot of the bench initramfs."""
    @dataclasses.dataclass
    class Params:
        bench: str
        emu: str = 'natemu'             # natemu, qemu-multi, qemu-single, qemu-multi-max
        vcpus: int | None = None        # None: vcpus() above
        ram: int = 2048                 # MiB
        cap: float = 600                # seconds for the whole boot
        append: str = ''                # more kernel command-line words
        mitigations: str = 'off'
        perf_log: bool = False
        sample_us: int | None = None

    def groups(self, ctx, case):
        return [Group(case.name)]

    def run(self, ctx, case, group):
        exit_check(ctx, case.name, self.boot(ctx, case))

    def record(self, case) -> str:
        """The name of the boot's record and files."""
        return case.name.removeprefix('guest-').removesuffix('-qemu')

    def boot(self, ctx, case) -> int:
        from bench import run as logic      # tools/bench/run.py
        p = case.params
        a = types.SimpleNamespace(**dataclasses.asdict(p), out=str(ctx.out), jobs=None,
                                  name=self.record(case),
                                  kernel=str(ctx.need('debian-kernel')), initrd=str(ctx.need('bench-image')),
                                  launch=None, natemu=None, natemu_set=[], sample_no_objects=False,
                                  qemu='/opt/homebrew/bin/qemu-system-x86_64')
        a.vcpus = vcpus(p.vcpus)
        if p.emu == 'natemu':
            ctx.need('natemu')
            a.launch, a.natemu = str(ctx.launch_file), str(drivers.natemu().stub)
        return logic.boot(a)
