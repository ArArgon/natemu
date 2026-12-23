"""The judge of the io family's negative control (io_lifecycle_stress.py): called with the case's output folder."""
import json
import pathlib

# What run_io_lifecycle_stress.py's oracle reports for a generation whose bytes the guest found corrupted ...
CAUGHT = ('CPU0 assertions/frame', 'all generations guest-verified')
# ... and what it reports when the run itself broke, which says nothing about whether corruption is seen.
BROKEN = ('process status/timeout', 'clean teardown', 'invalid report')


def must_fail(out):
    """The lifecycle stress's negative control: the run was given a deliberate corruption, so its result.json must say
    pass: false with both CAUGHT errors and no BROKEN one. A passing corrupted run means the check cannot see corruption."""
    try:
        d = json.loads((pathlib.Path(out) / 'result.json').read_text())
    except (OSError, ValueError):
        return False, 'the corrupted run left no result.json'
    if not isinstance(d, dict) or d.get('pass') is not False:
        return False, 'the corrupted run passed: the check cannot see corruption'
    errors = [str(e) for e in d.get('errors') or []]
    broken = [e for e in errors if e.startswith(BROKEN)]
    missing = [e for e in CAUGHT if e not in errors]
    if broken or missing:
        return False, f'the corrupted run failed for another reason: broken={broken} missing={missing} errors={errors}'
    return True, 'negative control failed as required'
