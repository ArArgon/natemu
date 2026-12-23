"""Stock-Linux block coverage: one check per case of run_io_coverage.py, whose docstring explains them and whose functions boot the
guests and judge the console, natemu's end and the disks."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
from dataclasses import dataclass, field
from types import SimpleNamespace

import run_io_coverage as logic
from testkit.driver import Check, Driver, Group


class IoCoverage(Driver):
    @dataclass
    class Params:
        cases: list = field(default_factory=lambda: [*logic.CASES, *logic.CONTROLS])

    def groups(self, ctx, case):
        # The kernel, the initramfs and the base images, made once for all the case's groups; each group clones its disk.
        transport, prepared = case.launch.get('machine.transport.disk'), ctx.out / 'prepared'
        made = logic.prepare(prepared, logic.INPUTS.resolve(strict=True), transport,
                             logic.KERNEL_DEB if {'readonly', 'sata', 'cdrom'} & set(case.params.cases) else None)
        for name in case.params.cases:
            yield Group(name, data={'prepared': prepared, 'e2fsck': pathlib.Path(made['e2fsck']), 'transport': transport})

    def run(self, ctx, case, group):
        row = logic.case_row(logic.run_case(SimpleNamespace(out=ctx.out, launch=case.launch, natemu=ctx.natemu, **group.data), group.name))
        ctx.check(Check(row['name'], row['outcome'], row['diffs']))
