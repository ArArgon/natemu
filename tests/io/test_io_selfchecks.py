"""The other I/O scripts' self-checks (no VM): each judge must accept its synthetic pass and reject its mutations."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import contextlib
import importlib
import io
import unittest

# The io-selfcheck suite and test_io_coverage.py run the rest.
SCRIPTS = ('run_io_quiet', 'run_io_soak', 'run_net_linux', 'run_serial_stress')


class SelfChecks(unittest.TestCase):
    def test_self_checks(self):
        for name in SCRIPTS:
            with self.subTest(name), contextlib.redirect_stdout(io.StringIO()): importlib.import_module(name).self_check()


if __name__ == '__main__': unittest.main()
