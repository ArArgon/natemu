"""Synthetic behavior checks: python3 -B -m unittest discover -s tools."""

from pathlib import Path
import os
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

import check_setup


class SetupChecks(unittest.TestCase):
    def test_raw_root_defaults_to_the_frameworks_input_root(self):
        # raw_root.py's defaults are the framework's: the newest input-root entry of its cache and a folder of its state
        # folder; NATEMU_RAW_ROOT and NATEMU_STATE_ROOT win; without a prepared root the path is missing and require() says so.
        env = {k: v for k, v in os.environ.items() if k not in ("NATEMU_RAW_ROOT", "NATEMU_STATE_ROOT")}
        with tempfile.TemporaryDirectory() as directory:
            cache = Path(directory).resolve() / "cache"

            def answer(**extra):
                code = "from raw_root import RAW_ROOT, STATE_ROOT; print(RAW_ROOT); print(STATE_ROOT)"
                run = subprocess.run([sys.executable, "-B", "-c", code], cwd=check_setup.REPO / "tools",
                                     env=dict(env, NATEMU_TEST_CACHE=str(cache), **extra), capture_output=True, text=True, check=True)
                return [Path(line).resolve() for line in run.stdout.split()]
            raw, state = answer()
            self.assertEqual(state, cache / "state" / "scripts")
            self.assertFalse(raw.exists())
            prepared = cache / "input-root" / "abc"
            prepared.mkdir(parents=True)
            self.assertEqual(answer()[0], prepared)
            self.assertEqual(answer(NATEMU_RAW_ROOT=str(cache / "x"), NATEMU_STATE_ROOT=str(cache / "y")), [cache / "x", cache / "y"])

    def test_resolved_output_boundary(self):
        with tempfile.TemporaryDirectory() as directory:
            base = Path(directory).resolve()
            repo = base / "repo"
            repo.mkdir()
            (base / "alias").symlink_to(repo, target_is_directory=True)
            for root in (repo, repo / "new", base / "alias" / "new"):
                with self.assertRaises(ValueError):
                    check_setup.external_root(root, repo)
            self.assertEqual(check_setup.external_root(base / "raw", repo), base / "raw")
            self.assertEqual(check_setup.external_root(base / "repo-sibling", repo),
                             base / "repo-sibling")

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
