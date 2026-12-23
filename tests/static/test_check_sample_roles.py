"""Every idiom of check_sample_roles.py has a reviewed role sequence for a Mac with AFP and one without."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import pathlib
import sys
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[1] / 'bench'))
sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[1] / 'lib'))
sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import check_sample_roles as c  # noqa: E402


class Want(unittest.TestCase):
    def test_no_idiom_lacks_a_sequence(self):
        for kind in ('afp', 'no_afp'):
            self.assertEqual(sorted(c.WANT[kind]), sorted(c.CORPUS), kind)


if __name__ == '__main__':
    unittest.main()
