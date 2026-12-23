"""run_io_campaign.py as a driver: prepare, then run, of run_serial_stress.py or run_io_soak.py, called in this process."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import importlib
import traceback
from dataclasses import dataclass

import run_io_campaign as logic
import io_common
from testkit import artifacts
from testkit.inputs import writable_clone
from testkit.driver import Check, Driver, Group


class IoCampaign(Driver):
    @dataclass
    class Params:
        case: str                   # of CASES

    def groups(self, ctx, case):
        yield Group(case.params.case)

    def run(self, ctx, case, group):
        which, out = case.params.case, ctx.out
        root = ctx.need('input-root')
        steps = importlib.import_module('run_io_soak' if which == 'soak' else 'run_serial_stress')
        natemu = artifacts.natemu()
        launch = out / 'vm-launch.toml'
        case.launch.set('engine.fexc', str(ctx.need('fexc'))).set('engine.runtime', str(natemu.runtime)).save(launch)
        prepare, run, src, clone = logic.plan(which, root, launch, natemu.stub, out)
        if clone is not None:
            writable_clone(src, clone)
            # run_io_soak binds the binaries it runs to a build manifest: {'artifacts': {path: sha256}}
            io_common.write_json(out / 'build-manifest.json', {'artifacts': {str(p.resolve()): io_common.digest(p.resolve())
                                                                             for p in (natemu.stub, natemu.runtime, ctx.need('fexc'))}})
        status, step_failed = 0, None
        for name, step in (('prepare', prepare), ('run', run)):
            try: status = getattr(steps, name)(step) or 0
            except (Exception, SystemExit): traceback.print_exc(); status = 1
            if status: step_failed = name; break
        found = logic.problems(which, out, status) if step_failed != 'prepare' else [f'prepare exit status {status}']
        ctx.check(Check(group.name, 'fail' if found else 'match', found))
