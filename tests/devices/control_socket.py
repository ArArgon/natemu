"""natemu's control socket, driven from the host and observed by stock Linux drivers in the guest: one VM and one check per case.
The cases, the guest's init, what each one sends and the judges are run_control.py's, whose docstring explains them."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import json
from dataclasses import dataclass

import run_control as logic
from device_guest import device_vm
from testkit import control_vm
from testkit.driver import Check, Driver, Group


class ControlSocket(Driver):
    @dataclass
    class Params:
        case: str                               # of run_control.py's CASES

    def groups(self, ctx, case):
        yield Group(case.params.case)

    def run(self, ctx, case, group):
        r = control_vm.attend(device_vm(ctx, case, 'control-inputs', 'control.cpio'), group.name, logic.CASES, 'control_case')
        (ctx.out / 'control.json').write_text(json.dumps(r.control))        # what the driver got, for a failure's reader
        errors = logic.CASES[group.name].judge(r)
        ctx.check(Check(group.name, 'fail' if errors else 'match', errors))


class SelfCheck(Driver):
    """No VM: a failed assertion is the group's error."""
    def groups(self, ctx, case):
        yield Group('self-check')

    def run(self, ctx, case, group):
        logic.self_check()
        ctx.check(Check(group.name))
