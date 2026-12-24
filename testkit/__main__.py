"""natemu-test: run, submit and inspect test runs, lock answers, prepare and clean the cache.

    tools/natemu-test run [--tier smoke|affected|gate|campaign|bench|debug] [--gate] [pytest args]
    tools/natemu-test submit [same as run]     start a detached run, print its id
    tools/natemu-test status [RUN]             the queue and each run's progress, or one run
    tools/natemu-test wait RUN                 wait for a run, exit with its status
    tools/natemu-test lock FAMILY_DIR          list drivers' checks (checks.lock); build inputs, seed answers (tests.lock)
    tools/natemu-test check-lock [FAMILY_DIR]  stale or suspicious lock entries
    tools/natemu-test prepare [selection]      build and fetch what a selection needs, run nothing
    tools/natemu-test gc [--dry-run]           clean the cache down to its cap
    tools/natemu-test clean [--dry-run] [--all-worktrees]  delete finished runs and leftovers, cache down to its cap
    tools/natemu-test purge [--dry-run]        clean, and empty the cache of everything no running run uses
    tools/natemu-test times [RUN] [--detail]   where a run's time went, by phase (default: this worktree's latest)
    tools/natemu-test compare OLD NEW [--json] checks lost, gained or with another verdict; time per family on one machine
    tools/natemu-test replay [CHECKOUT ...]    recorded runs through the scheduling rules: their waits, nothing run
    tools/natemu-test bench report [CASES]     the latest benchmark numbers beside their controls
    tools/natemu-test bench compare BASE TIP   two commits' or runs' numbers, one machine
    tools/natemu-test xref FAMILY_DIR... -o F  where QEMU and the x86 machine differ on the program corpora
    tools/natemu-test -m pytest ...            plain pytest (the framework's own tests)
"""
import argparse
import os
import sys

COMMANDS = {
    'run': 'run tests in the foreground',
    'submit': 'start a detached run and print its id',
    'status': "show the machine's queue, or one run",
    'wait': 'wait for a run and exit with its status',
    'lock': 'write checks.lock and tests.lock',
    'check-lock': 'report stale or suspicious lock entries',
    'prepare': 'build and fetch what a selection needs without running it',
    'gc': 'clean the cache down to its size cap',
    'clean': "delete this worktree's finished runs and leftover temporary folders",
    'purge': 'clean, and empty the cache of everything no running run uses',
    'times': "show where a run's time went, by phase",
    'compare': 'compare the checks of two runs',
    'replay': 'replay recorded runs through the scheduling rules',
    'bench': 'report and compare stored benchmark numbers',
    'xref': 'compare QEMU with the x86 machine over the program corpora',
}


def main(argv: list[str]) -> int:
    os.environ.setdefault('NATEMU_TESTKIT', '1')   # what tests/lib/testenv.py's guard looks for in everything started from here
    from testkit import settings
    settings.use(())                            # a run's `--set` is its own: none comes from the caller's environment
    if argv[:2] == ['-m', 'pytest']:
        import pytest
        return pytest.main(argv[2:])
    if argv and argv[0] in COMMANDS:            # everything after the command goes to it (pytest options included)
        from testkit import cli
        return cli.dispatch(argv[0], argv[1:])
    from testkit import precheck
    ap = argparse.ArgumentParser(prog='natemu-test', description=__doc__, epilog=precheck.options_help(),
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest='command', required=True)
    for name, help_ in COMMANDS.items():
        p = sub.add_parser(name, help=help_)
        p.add_argument('args', nargs=argparse.REMAINDER)
    a = ap.parse_args(argv)
    from testkit import cli
    return cli.dispatch(a.command, a.args)


if __name__ == '__main__':
    sys.exit(main(sys.argv[1:]))
