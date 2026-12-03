"""Synthetic behavior checks: python3 -B -m unittest discover -s tools."""

import subprocess
import sys
import time
import unittest
from unittest.mock import patch

import check_setup


class SetupChecks(unittest.TestCase):
    def test_macos_version_gate(self):
        for version in ("15.0", "15.6.1", "26", "26.1"):
            self.assertTrue(check_setup.macos_supported(version), version)
        for version in ("14.7", "", "x"):
            self.assertFalse(check_setup.macos_supported(version), version)

    def test_target_status_parsing(self):
        self.assertEqual(check_setup.installed_targets(
            "aarch64-apple-darwin\naarch64-unknown-none (installed)\n"
            "x86_64-unknown-linux-gnu (available)\n\n"), set(check_setup.TARGETS))
        self.assertEqual(check_setup.installed_targets(""), set())

    def test_missing_command_and_failed_query(self):
        with patch.object(check_setup.subprocess, "run", side_effect=FileNotFoundError("missing")):
            output, error = check_setup.query(["missing"], time.monotonic() + 1)
        self.assertIsNone(output)
        self.assertIn("missing", error)
        with patch.object(check_setup.subprocess, "run", return_value=
                          subprocess.CompletedProcess(["tool"], 7, "", "unavailable")):
            output, error = check_setup.query(["tool"], time.monotonic() + 1)
        self.assertIsNone(output)
        self.assertIn("exit 7", error)

    def test_timeout_and_total_budget(self):
        output, error = check_setup.query(
            [sys.executable, "-B", "-c", "import time; time.sleep(2)"], time.monotonic() + 0.05)
        self.assertIsNone(output)
        self.assertEqual(error, "query timed out")
        with patch.object(check_setup.subprocess, "run") as run:
            output, error = check_setup.query(["unused"], time.monotonic() - 1)
        run.assert_not_called()
        self.assertIsNone(output)


if __name__ == "__main__":
    unittest.main()
