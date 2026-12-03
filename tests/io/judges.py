"""Judges for the io family's runner cases (`judge = "judges:NAME"`): called with the case's output folder."""
import json
import pathlib


def must_fail(out):
    """A negative control: the run was given a deliberate corruption, so its results.json must hold a failing entry with at
    least one diff. A passing corrupted run means the check cannot see corruption (the harness also calls this on
    exit 0, `judge_on_zero`)."""
    try:
        rows = json.loads((pathlib.Path(out) / 'results.json').read_text())['results']
    except (OSError, ValueError, KeyError):
        rows = []
    if any(r.get('outcome') == 'fail' and r.get('diffs') for r in rows):
        return True, 'negative control failed as required'
    return False, 'the corrupted run passed: the check cannot see corruption'
