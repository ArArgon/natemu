"""Where a script run by hand finds the framework's inputs and keeps its own state.

RAW_ROOT is the input root the test framework builds in its cache (testkit.inputs.root: the downloads, corpora and
built inputs the family scripts read), found as the most recently used `input-root` entry of the cache; $NATEMU_RAW_ROOT
overrides it (the framework sets it for the scripts it starts). When the framework has not prepared one on this machine
the path does not exist and `require()` says what to run; a script that needs inputs calls it first.

STATE_ROOT is where a script keeps what it writes for reuse or coordination (the sqlite result caches, port locks, the
reference work folder): $NATEMU_STATE_ROOT, else a folder of the framework's state folder. The VM lock is not here: it
is the state folder's own `.vm.lock` (tools/vmlock.py, testkit.sched.pool)."""
import os
import pathlib
import sys

REPO = pathlib.Path(__file__).resolve().parents[1]
if str(REPO) not in sys.path:
    sys.path.insert(0, str(REPO))
from testkit import paths  # noqa: E402

PREPARE_HINT = ("the test framework has not prepared its inputs on this machine: run a case that reads them (for example "
                "`tools/natemu-test prepare tests/io`), or point NATEMU_RAW_ROOT at an input root")


def prepared_input_root():
    """The framework's most recently used input root, or None."""
    entries = paths.cache_root() / 'input-root'
    try:
        found = [d for d in entries.iterdir() if d.is_dir() and not d.name.startswith('.')]
    except OSError:
        return None
    return max(found, key=lambda d: d.stat().st_mtime) if found else None


RAW_ROOT = pathlib.Path(os.environ.get('NATEMU_RAW_ROOT') or prepared_input_root() or paths.cache_root() / 'input-root' / 'not-prepared')
STATE_ROOT = pathlib.Path(os.environ.get('NATEMU_STATE_ROOT') or paths.state_dir() / 'scripts')
try:
    STATE_ROOT.mkdir(parents=True, exist_ok=True)
except OSError:
    pass


def require():
    """Exit with a clear message when there is no input root."""
    if not RAW_ROOT.is_dir():
        sys.exit(f'raw_root: no input root at {RAW_ROOT}: {PREPARE_HINT}')


if __name__ == '__main__':
    print(RAW_ROOT if RAW_ROOT.is_dir() else f'{RAW_ROOT} (missing: {PREPARE_HINT})')
