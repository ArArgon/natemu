"""The replay gate: the compile requests of one recorded boot, answered by two compilers, every reply identical. The recording
and the comparison are tools/fexc/replay.py's, whose docstring explains them."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import copy
import types
from dataclasses import dataclass

sys.path.insert(0, str(testenv.ROOT / 'tools' / 'fexc'))
import replay
from testkit.driver import Check, Driver, Group, build


class FexcReplay(Driver):
    @dataclass
    class Params:
        order: bool = False     # the new compiler against itself (one answering the 32-bit requests too), not against the base's

    def groups(self, ctx, case):
        yield Group('replies')

    def run(self, ctx, case, group):
        fexc = str(ctx.need('fexc'))
        old = fexc if case.params.order else str(ctx.need('fexc-base'))
        ctx.need('natemu')
        raw = ctx.need('input-root') / 'kernel-census-20261028-01' / 'dl'
        launch = copy.deepcopy(case.launch)
        launch.set('boot.kernel.image', str(raw / 'linux')).set('boot.kernel.initrd', str(raw / 'initrd.gz'))
        launch.set('engine.fexc', fexc).set('engine.runtime', str(build('natemu')[1]))
        a = types.SimpleNamespace(fexc=fexc, old=old, old32=fexc if case.params.order else None, out=ctx.out, launch=launch,
                                  natemu=ctx.natemu, timeout=600, program32=str(testenv.ROOT / 'tests' / 'boot' / 'i386_static.asm'))
        bad = replay.compare(a, replay.record(a))
        ctx.check(Check(group.name, 'fail' if bad else 'match',
                        ['the replies differ, or the stream lacks requests (the log says which)'] if bad else ()))
