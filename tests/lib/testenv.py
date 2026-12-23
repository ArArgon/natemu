"""What every script under tests/ imports first: the import roots and the guard (tests/README.md).

Import roots: tests/lib, every family folder under tests/, tools and tools/reference, so a script finds the modules it
shares with other families wherever they live. A script starts with

    import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv

and a script that is a program too (a diagnostic, a measurement, an input's recipe; tests are drivers, docs/dev/testing.md)
calls `testenv.require_framework(__file__)` first thing. That refuses to run outside `tools/natemu-test` and `tools/vmlock.py`,
which queue it with the machine's other work. Importing a script (unit tests do) is never refused.
"""
import os
import pathlib
import sys

ROOT = pathlib.Path(__file__).resolve().parents[2]
TESTS = ROOT / 'tests'
ENV = 'NATEMU_TESTKIT'          # set by tools/natemu-test for everything it starts; 'manual:NAME' under tools/vmlock.py


def import_roots() -> list[pathlib.Path]:
    fams = sorted(d for d in TESTS.iterdir() if d.is_dir() and d.name != 'lib' and (d / 'family.toml').exists())
    return [TESTS / 'lib', *fams, ROOT / 'tools', ROOT / 'tools' / 'reference']


def _add_roots() -> None:
    have = set(sys.path)
    sys.path[1:1] = [str(p) for p in import_roots() if str(p) not in have]   # after the script's own folder


def require_framework(script: str) -> None:
    if os.environ.get(ENV): return
    path = pathlib.Path(script).resolve()
    if os.environ.get('NATEMU_VMLOCK_HELD'):          # tools/vmlock.py queued it; what it starts may run too
        os.environ[ENV] = f'manual:{path.stem}'
        return
    rel = path.relative_to(ROOT).as_posix()
    sys.exit(f'{rel} is no test (`tools/natemu-test run` runs those): run it under the machine\'s queue,\n'
             f'    python3 tools/vmlock.py shared python3 {rel} ...      (exclusive for a timed run)\n'
             f'(tests/README.md).')


_add_roots()
