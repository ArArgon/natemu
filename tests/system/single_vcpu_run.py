"""Runs a one-vCPU program under natemu and times it: the program's layout, its registers line and the run."""
import time
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E402,F401
ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path[:0] = [str(ROOT / 'tools'), str(ROOT / 'tools' / 'reference'), str(ROOT / 'tools' / 'bench' / 'smp')]
from testkit import launch, program_harness

CODE, DATA, STACK = 0x100000, 0x300000, 0x3f0000


def driver(a, text, work, extra=(), sets=(), watchdog=600):
    """One run-program (`watchdog` seconds, `sets` over the case's launch). K2 gives `a.start`, its own way to run one
    (run_pic.py, still a script, has none)."""
    if start := getattr(a, 'start', None): return start(text, work, extra, sets, watchdog)
    t0 = time.perf_counter()
    run = program_harness.run_program(a, text, work, [*program_harness.frame_alias_args(), *extra],
                                      [*launch.sets({'debug.run.watchdog': watchdog}), *sets], timeout=900)
    return time.perf_counter() - t0, run.report, run.stderr[-1500:]


def gprs(values):
    g = [0] * 16
    g[4] = STACK
    for r, v in values.items(): g[r] = v
    return 'gpr ' + ' '.join(f'{v:#x}' for v in g)
