"""The io family's judges, against results altered by hand (no VM)."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import json
import tempfile
import unittest

import judges

# The errors a real corrupted run reported (lifecycle-corrupt-control, abridged).
CAUGHT = ['commit count', 'CPU0 assertions/frame', 'all generations guest-verified', 'CPU0 report whole RAM oracle']


class MustFail(unittest.TestCase):
    def judged(self, result):
        with tempfile.TemporaryDirectory() as d:
            if result is not None: (pathlib.Path(d) / 'result.json').write_text(json.dumps(result))
            return judges.must_fail(d)[0]

    def test_the_corruption_being_caught_passes(self):
        self.assertTrue(self.judged({'pass': False, 'errors': CAUGHT}))

    def test_anything_else_fails(self):
        for result in (None, {'pass': True, 'errors': []}, {'pass': False, 'errors': ['process status/timeout']},
                       {'pass': False, 'errors': ['commit count']},
                       *({'pass': False, 'errors': [e for e in CAUGHT if e != gone]} for gone in judges.CAUGHT),
                       *({'pass': False, 'errors': CAUGHT + [e]} for e in ('process status/timeout', 'clean teardown', 'invalid report: x'))):
            with self.subTest(result=result): self.assertFalse(self.judged(result))


if __name__ == '__main__': unittest.main()
