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
        self.assertEqual(error, check_setup.NO_ANSWER)
        with patch.object(check_setup.subprocess, "run") as run:
            output, error = check_setup.query(["unused"], time.monotonic() - 1)
        run.assert_not_called()
        self.assertIsNone(output)

    def test_the_list_is_by_purpose_and_the_ways_to_fix_come_together_after_it(self):
        item, rustup = check_setup.CheckItem, ("rustup", "https://rustup.rs")
        res = check_setup.CheckResult(items=[
            item("nasm", False, "not found", group="tests", brew_pkg="nasm"),
            item("clang", True, "/usr/bin/clang", command="xcode-select --install"),
            item("git", True, "/usr/bin/git"),
            item("cargo", False, "not found", download=rustup),
            item("rustup", False, "not found", download=rustup),
            item("pkg-config", False, "not found", brew_pkg="pkgconf"),
            item("qemu-img", True, "not found; only qcow2 needs it", group="vms", brew_pkg="qemu", warn=True),
            item("firmware", True, "not found", group="vms", brew_pkg="nasm", warn=True),
            item("disc", False, "not chosen", group="windows", download=("d.iso", "https://d"), setting="files.d"),
        ])
        RULE = "─" * 64
        with patch.object(check_setup.shutil, "which", return_value="/brew"):
            self.assertEqual(check_setup.text(res.lines(short=True) + res.fixes()).splitlines(), [
                "For natemu", "  [✗] cargo is missing", "  [✗] rustup is missing", "  [✗] pkg-config is missing", "  [✓] clang, git", RULE,
                "For some VMs", "  [!] qemu-img is missing: only qcow2 needs it", "  [!] firmware is missing", RULE,
                "For Windows guests", "  [✗] disc: not chosen", RULE,
                "For natemu's own tests", "  [✗] nasm is missing", "", "═" * 64,
                "Run:", "  brew install nasm pkgconf qemu", RULE,
                "Download:", "  rustup", "    https://rustup.rs", "  d.iso", "    https://d", RULE,
                "Then say where they are:", "  tools/workspace config files.d=PATH"])
            self.assertIn("  [✓] clang: /usr/bin/clang", check_setup.text(res.lines()))
            self.assertNotIn("config", check_setup.text(res.fixes(page=True)), "the page has a field for the path")
            self.assertEqual(check_setup.CheckResult([res.items[1]]).fixes(), [])
        with patch.object(check_setup.shutil, "which", return_value=None):
            self.assertIn("https://brew.sh", check_setup.text(res.fixes()))
        self.assertFalse(res.build_ok())
        self.assertTrue(set(style for line in res.lines() + res.fixes() for _, style in line) <= {"", *check_setup.ANSI})

    def test_check_all_includes_tests_only_when_requested(self):
        with patch.object(check_setup.shutil, "which", return_value=None), \
             patch.object(check_setup.boot_files, "find_debugfs", return_value=None), \
             patch.object(check_setup.Path, "is_file", return_value=False), \
             patch.object(check_setup.Path, "is_dir", return_value=False):
            core = check_setup.check_all(include_tests=False)
            with_tests = check_setup.check_all(include_tests=True)
        labels_core = {i.label for i in core.items}
        labels_tests = {i.label for i in with_tests.items}
        self.assertIn("cmake", labels_core)
        self.assertIn("libslirp", labels_core)
        self.assertIn("uv (guided UI)", labels_core)
        self.assertNotIn("nasm", labels_core)
        self.assertIn("nasm", labels_tests)
        self.assertIn("container (Apple)", labels_tests)
        self.assertIn("zstd", labels_tests)
        self.assertTrue({"iasl", "dtc"} <= labels_tests)

    def items(self, answer, tests=False, debugfs="/d"):
        """The list on a Mac that has every program, whose commands answer as `answer` says."""
        with patch.object(check_setup.shutil, "which", side_effect=lambda name: f"/bin/{name}"), \
             patch.object(check_setup.boot_files, "find_debugfs", return_value=debugfs), \
             patch.object(check_setup, "macos_version", return_value="26.1"), \
             patch.object(check_setup.Path, "is_file", return_value=False), \
             patch.object(check_setup.Path, "is_dir", return_value=False), \
             patch.object(check_setup, "query", side_effect=lambda argv, _: answer(argv)):
            res = check_setup.check_all(tests, graphics=True)
        return res, {i.label: i for i in res.items}

    def test_a_rust_that_the_build_fetches_does_not_stop_it(self):
        def no_toolchain(argv):
            return (None, "exit 1: error: override toolchain '1.2.3' is not installed") if "active-toolchain" in argv else ("x", None)

        def no_target(argv):
            return ("aarch64-apple-darwin", None) if "target" in argv else ("1.2.3 (default)", None)

        for answer, label in ((no_toolchain, "Rust version"), (no_target, "Rust for aarch64-unknown-none")):
            item = self.items(answer)[1][label]
            self.assertEqual((item.ok, item.warn, item.detail), (True, True, "not here yet; the build fetches it"))

    def test_no_answer_in_time_is_a_warning_not_a_miss(self):
        res, items = self.items(lambda argv: (None, check_setup.NO_ANSWER), tests=True)
        self.assertEqual([i.label for i in res.missing()], [])
        for label in ("C compiler", "macOS SDK", "macOS SDK version", "Rust version", "libslirp", "python3 (>= 3.11)", "container (Apple)", "glib"):
            self.assertEqual(check_setup.text(items[label].lines()), f"  [!] {label}: {check_setup.NO_ANSWER}")
        res, items = self.items(lambda argv: (None, "exit 1: no"))
        self.assertFalse(items["macOS SDK"].ok, "a definite miss")

    def test_debugfs_is_for_a_debian_vm_and_the_tests_not_the_build(self):
        for tests, state in ((False, ("vms", True, True)), (True, ("tests", False, True))):
            item = self.items(lambda argv: ("x", None), tests, debugfs=None)[1]["e2fsprogs (debugfs)"]
            self.assertEqual((item.group, item.ok, item.warn), state)


if __name__ == "__main__":
    unittest.main()
