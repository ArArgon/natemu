"""Groups and what each does in `run`, from the file $FAKE_PLAN: {case: {group: {"checks": [...], "do": [...]}}}."""
import json
import os
import pathlib
import signal
import time
from dataclasses import dataclass

from testkit import contention, inputs, metrics, paths
from testkit.driver import Check, Driver, Group

paths.use_test_scripts()
from answers import HASH_ONLY  # noqa: E402

inputs.root = lambda: pathlib.Path('no-input-root')        # --diff names it to QEMU's runners; a real one takes minutes
LOG = pathlib.Path(os.environ['FAKE_PLAN'] + '.log')


def log(*what):
    with open(LOG, 'a') as f: f.write(' '.join(map(str, what)) + '\n')


class Fake(Driver):
    @dataclass
    class Params:
        level: int = 0
        vcpus: int | None = None
        names: tuple = ()

    def groups(self, ctx, case):
        log('groups', case.name, case.variant, os.getpid())
        if v := case.launch.get('machine.vcpus'): log('vcpus in groups', v)
        for n in case.params.names: yield Group(n)
        plan = json.loads(pathlib.Path(os.environ['FAKE_PLAN']).read_text()).get(case.name, {})
        for name, g in plan.items():
            if name == 'natemu': ctx.natemu
            if name == 'raise': raise ValueError('no groups today')
            if name == 'exit': raise SystemExit('coverage differs')
            if name == 'die': os.kill(os.getpid(), signal.SIGKILL)
            yield Group(name, tuple(g.get('checks', ())), data=g.get('do'))

    def run(self, ctx, case, group):
        log('run', case.name, group.name, case.variant, os.getpid())
        (ctx.out / 'left').write_text(str(case.params.level))
        for do in group.data or [group.name]:
            what, _, arg = do.partition(' ')
            if what == 'raise': raise RuntimeError(arg)
            elif what == 'kill': os.kill(os.getpid(), signal.SIGKILL)
            elif what == 'exit': raise SystemExit(arg)
            elif what == 'sleep': time.sleep(float(arg))
            elif what == 'vm':
                vm = ctx.natemu().start()
                pathlib.Path(arg).write_text(str(vm.proc.pid)); vm.wait(60)
            elif what == 'vcpus': log('vcpus in run', case.launch.get('machine.vcpus')); ctx.check(Check(group.name))
            elif what == 'cleanup': ctx.close = lambda: 1 / 0
            elif what == 'hashed':          # natemu differs from a locked answer; QEMU's own says where, or agrees
                live = os.environ['NATEMU_ANSWERS'] == 'live' and 'NATEMU_ANSWERS_LOCK' not in os.environ
                name, _, truth = arg.partition(' ')
                ctx.check(Check(name, *(['fail', [truth]] if truth else []) if live else ['fail', [f'{HASH_ONLY}: key']]))
            elif what == 'load': contention.seen = lambda arg=arg: json.loads(arg)        # what the controller saw beside the unit
            elif what == 'number': metrics.record(ctx.out, arg, 1.5, 's', 'lower', settings=dict(vcpus=1, ram_mib=1, cmdline=None))
            elif what == 'unsupported': ctx.check(Check(arg, 'unsupported', note='no shell'))
            elif what == 'diffs': ctx.check(Check(arg, diffs=['boom']))
            elif what == 'fail': ctx.check(Check(arg, 'fail', ['boom']))
            elif what == 'once':            # fails the first time only
                seen = LOG.with_suffix('.once'); first = not seen.exists(); seen.touch()
                ctx.check(Check(arg, 'fail', ['first']) if first else Check(arg))
            else: ctx.check(Check(do))
