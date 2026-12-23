"""The runs of a multi-vCPU program under natemu until each vCPU reaches its end, and the guest memory it reports."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E402,F401
ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path[:0] = [str(ROOT / 'tools'), str(ROOT / 'tools' / 'reference'), str(ROOT / 'tools' / 'bench' / 'smp')]
import smp
import events
from natemu_smp import body_end
from testkit import program_harness
from testkit.driver import Run
from vcpu_checks import per_vcpu_checks


class Memory:
    """A run's captured regions, read by address."""
    def __init__(self, regions):
        self.regions = regions

    def read(self, at, size=8):
        for base, data in self.regions.items():
            if base <= at and at + size <= base + len(data):
                return int.from_bytes(data[at - base:at - base + size], 'little')
        raise KeyError(hex(at))

    def bytes(self, at, size):
        for base, data in self.regions.items():
            if base <= at and at + size <= base + len(data):
                return data[at - base:at - base + size]
        raise KeyError(hex(at))


def natemu_memory(out):
    return Memory({smp.num(m['addr']): bytes.fromhex(m['data']) for m in out['cpus'][0]['memory']})


MODES = (None, 1)                                 # block sizes: the default and 1


def described(prog, name, extra=(), timeout=300, sets=None):
    """The Run of `prog`; `extra`: run-program's options."""
    return Run(name, events.description(prog, [[] for _ in range(prog['ncpu'])]), (*program_harness.CODE_SHAPE, *extra), sets or {}, deadline=timeout)


def programs(ctx, runs):
    """ctx.programs with one retry on a concurrent hv_vm_create (0xfae94007)."""
    results = ctx.programs(runs)
    return results | ctx.programs([r for r in runs if results[r.name].status != 0 and 'fae94007' in results[r.name].stderr])


def ended(prog, r, reached=True):
    """(natemu's report or None, the problems) of the Result `r` of `prog`."""
    rc, out, err = r.status, r.report, r.stderr
    if rc:
        return None, [f'driver exit {rc}: {err.strip()[-400:]}']
    problems = []
    for v, c in enumerate(out['cpus']):
        end = body_end(prog, smp.num(prog['cpus'][v]['rip']))
        if reached and (c['stop'] != 'reached' or smp.num(c['rip']) != end):
            problems.append(f"cpu{v} stopped {c['stop']} {c['reason']} at {c['rip']} (end {end:#x})")
        problems += [f'cpu{v} ' + d for d in per_vcpu_checks(c)] if reached else []
    return out, problems
