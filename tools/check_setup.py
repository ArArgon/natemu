#!/usr/bin/env python3
"""Read-only local prerequisite check; run with python3 -B tools/check_setup.py [--tests].

Exit 0: checked local prerequisites present. Exit 1: missing/unsupported or
unverifiable prerequisite. Neither status establishes compilation, VM admission,
FEX integration or runtime conformance. No installs, builds or VM runs.
"""
from __future__ import annotations

import argparse
from dataclasses import dataclass, field
import os
from pathlib import Path
import platform
import shutil
import subprocess
import time
from typing import List, Optional, Sequence, Tuple

try:
    import boot_files
except ImportError:
    from tools import boot_files


REPO = Path(__file__).resolve().parents[1]
TARGETS = ("aarch64-apple-darwin", "aarch64-unknown-none")
COMMAND_TIMEOUT = 3.0
QUERY_BUDGET = 20.0
MIN_MACOS = 15  # hv_gic_create, which natemu needs, arrived in macOS 15


@dataclass
class CheckItem:
    label: str
    ok: bool
    detail: str
    group: str = "build"      # "build", "guided", or "tests"
    brew_pkg: Optional[str] = None
    hint: Optional[str] = None


@dataclass
class CheckResult:
    items: List[CheckItem] = field(default_factory=list)
    missing_build: List[str] = field(default_factory=list)
    missing_guided: List[str] = field(default_factory=list)
    missing_tests: List[str] = field(default_factory=list)
    brew_pkgs: List[str] = field(default_factory=list)
    hints: List[str] = field(default_factory=list)

    @property
    def failed(self) -> List[str]:
        return self.missing_build + self.missing_guided + self.missing_tests

    def build_ok(self) -> bool:
        return not self.missing_build

    def ok(self, include_tests: bool = False) -> bool:
        if self.missing_build or self.missing_guided:
            return False
        if include_tests and self.missing_tests:
            return False
        return True

    def fix_commands(self, include_tests: bool = False) -> List[str]:
        cmds: List[str] = []
        seen_hints = set()
        pkgs: List[str] = []
        for item in self.items:
            if item.ok:
                continue
            if item.group == "tests" and not include_tests:
                continue
            if item.hint and item.hint not in seen_hints:
                seen_hints.add(item.hint)
                cmds.append(item.hint)
            if item.brew_pkg and item.brew_pkg not in pkgs:
                pkgs.append(item.brew_pkg)
        if pkgs:
            cmds.append("brew install " + " ".join(pkgs))
        return cmds


def query(argv: Sequence[str], deadline: float) -> Tuple[Optional[str], Optional[str]]:
    """Bound read-only queries and disable rustup's implicit toolchain install."""
    timeout = min(COMMAND_TIMEOUT, deadline - time.monotonic())
    if timeout <= 0:
        return None, "query budget exhausted"
    env = dict(os.environ, RUSTUP_AUTO_INSTALL="0")
    try:
        result = subprocess.run(
            argv, cwd=REPO, env=env, stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            text=True, timeout=timeout,
        )
    except subprocess.TimeoutExpired:
        return None, "query timed out"
    except OSError as error:
        return None, str(error)
    if result.returncode:
        return None, "exit {}: {}".format(
            result.returncode, result.stderr.strip()[:300] or "no diagnostic")
    return result.stdout.strip(), None


def macos_supported(version: str) -> bool:
    """True for a macOS version string (\"26.1\") at or above MIN_MACOS."""
    major = version.split(".")[0]
    return major.isdigit() and int(major) >= MIN_MACOS


def installed_targets(output: str) -> set:
    # `--installed` returns bare triples; also accept rustup's annotated listing.
    return {
        line.split()[0] for line in output.splitlines()
        if line.strip() and (
            len(line.split()) == 1 or line.strip().endswith("(installed)"))
    }


def _has_libslirp(pkg_config: Optional[str], deadline: float) -> Tuple[bool, str]:
    if pkg_config:
        out, err = query([pkg_config, "--variable=libdir", "slirp"], deadline)
        if out and err is None and (Path(out) / "libslirp.dylib").is_file():
            return True, str(Path(out) / "libslirp.dylib")
    for prefix in ("/opt/homebrew/opt/libslirp/lib", "/usr/local/opt/libslirp/lib"):
        dylib = Path(prefix) / "libslirp.dylib"
        if dylib.is_file():
            return True, str(dylib)
    return False, "libslirp.dylib not found (pkg-config or Homebrew)"


def _has_pkg_or_brew_dir(
    pkg_config: Optional[str], pkg_name: str, formula: str, deadline: float
) -> Tuple[bool, str]:
    if pkg_config:
        out, err = query([pkg_config, "--modversion", pkg_name], deadline)
        if out and err is None:
            return True, f"{pkg_name} {out}"
    for prefix in (f"/opt/homebrew/opt/{formula}/lib", f"/usr/local/opt/{formula}/lib"):
        if Path(prefix).is_dir():
            return True, prefix
    return False, f"{formula} not found"


def _python311_ok(deadline: float) -> Tuple[bool, str]:
    exe = shutil.which("python3")
    if not exe:
        return False, "python3 not on PATH"
    out, err = query(
        [exe, "-B", "-c", "import sys; print(f'{sys.version_info[0]}.{sys.version_info[1]}.{sys.version_info[2]}')"],
        deadline,
    )
    if not out or err is not None:
        return False, err or "python3 version check failed"
    parts = [int(p) for p in out.split(".")[:2] if p.isdigit()]
    if len(parts) == 2 and tuple(parts) >= (3, 11):
        return True, f"{exe} ({out})"
    return False, f"{exe} ({out}); needs Python 3.11 or later"


def check_all(include_tests: bool = False, quiet: bool = False) -> CheckResult:
    res = CheckResult()
    deadline = time.monotonic() + QUERY_BUDGET

    def log(line: str) -> None:
        if not quiet:
            print(line)

    def report(
        ok: bool,
        label: str,
        detail: str,
        *,
        group: str = "build",
        brew_pkg: Optional[str] = None,
        hint: Optional[str] = None,
    ) -> None:
        log("{} {}: {}".format("OK" if ok else "MISSING", label, detail))
        res.items.append(CheckItem(label=label, ok=ok, detail=detail, group=group, brew_pkg=brew_pkg, hint=hint))
        if not ok:
            if group == "build":
                res.missing_build.append(label)
            elif group == "guided":
                res.missing_guided.append(label)
            elif group == "tests":
                res.missing_tests.append(label)
            if brew_pkg and brew_pkg not in res.brew_pkgs:
                res.brew_pkgs.append(brew_pkg)
            if hint and hint not in res.hints:
                res.hints.append(hint)

    log("Local prerequisites only; no build, VM or download is performed.")
    system, machine = platform.system(), platform.machine()
    version = platform.mac_ver()[0] if system == "Darwin" else platform.release()
    report(
        system == "Darwin" and machine == "arm64" and macos_supported(version),
        "host",
        "{} {} {}; needs Apple Silicon and macOS {} or later".format(system, version, machine, MIN_MACOS),
    )

    paths = {}
    xcode_hint = "xcode-select --install"
    rustup_hint = "Install rustup from https://rustup.rs (it auto-installs Rust 1.97.0 + targets)"
    for name in ("clang", "xcrun", "codesign", "git"):
        paths[name] = shutil.which(name)
        report(
            bool(paths[name]),
            name,
            paths[name] or "not on PATH",
            hint=xcode_hint if name in ("clang", "xcrun", "codesign") else None,
            brew_pkg="git" if name == "git" else None,
        )

    for name in ("rustc", "cargo", "rustup"):
        paths[name] = shutil.which(name)
        report(bool(paths[name]), name, paths[name] or "not on PATH", hint=rustup_hint)

    if paths["clang"]:
        output, error = query([paths["clang"], "--version"], deadline)
        report(
            bool(output) and error is None,
            "clang query",
            error or (output.splitlines()[0] if output else "empty version"),
            hint=xcode_hint,
        )
    if paths["xcrun"]:
        for option, label in (("--show-sdk-path", "selected macOS SDK"),
                              ("--show-sdk-version", "SDK version")):
            output, error = query([paths["xcrun"], "--sdk", "macosx", option], deadline)
            valid = bool(output) and error is None
            if option == "--show-sdk-path" and valid:
                valid = Path(output).is_dir()
            report(valid, label, error or output or "no selected SDK", hint=xcode_hint)
    log("INFO SDK 26.4 is the recorded reference, not an absolute version gate; "
        "SDK changes need actual build/runtime admission.")

    if paths["rustup"]:
        active, error = query([paths["rustup"], "show", "active-toolchain"], deadline)
        report(bool(active) and error is None, "active Rust toolchain",
               error or active or "none", hint=rustup_hint)
        if active and error is None:
            toolchain = active.split()[0]
            output, error = query([paths["rustup"], "target", "list", "--installed",
                                   "--toolchain", toolchain], deadline)
            report(output is not None, "Rust target query", error or "completed", hint=rustup_hint)
            present = installed_targets(output or "")
            for target in TARGETS:
                report(
                    target in present,
                    target,
                    "installed" if target in present else "not confirmed installed",
                    hint=f"rustup target add {target} --toolchain {toolchain}",
                )

    for name, brew_pkg in (("cmake", "cmake"), ("ninja", "ninja"), ("pkg-config", "pkgconf")):
        paths[name] = shutil.which(name)
        report(bool(paths[name]), name, paths[name] or "not on PATH", brew_pkg=brew_pkg)

    slirp_ok, slirp_detail = _has_libslirp(paths["pkg-config"], deadline)
    report(slirp_ok, "libslirp", slirp_detail, brew_pkg="libslirp")

    debugfs = boot_files.find_debugfs()
    report(bool(debugfs), "e2fsprogs (debugfs)", debugfs or "debugfs not found", brew_pkg="e2fsprogs")

    uv_path = shutil.which("uv")
    report(bool(uv_path), "uv (guided UI)", uv_path or "not on PATH", group="guided", brew_pkg="uv")

    if include_tests:
        py_ok, py_detail = _python311_ok(deadline)
        report(py_ok, "python3 (>= 3.11)", py_detail, group="tests", brew_pkg="python")
        nasm_path = shutil.which("nasm")
        report(bool(nasm_path), "nasm", nasm_path or "not on PATH", group="tests", brew_pkg="nasm")
        glib_ok, glib_detail = _has_pkg_or_brew_dir(paths["pkg-config"], "glib-2.0", "glib", deadline)
        report(glib_ok, "glib", glib_detail, group="tests", brew_pkg="glib")
        pixman_ok, pixman_detail = _has_pkg_or_brew_dir(paths["pkg-config"], "pixman-1", "pixman", deadline)
        report(pixman_ok, "pixman", pixman_detail, group="tests", brew_pkg="pixman")
        zstd_path = shutil.which("zstd")
        report(bool(zstd_path), "zstd", zstd_path or "not on PATH", group="tests", brew_pkg="zstd")
        container_path = shutil.which("container")
        report(bool(container_path), "container (Apple)", container_path or "not on PATH",
               group="tests", brew_pkg="container")

    log("INFO rustc/cargo checks report PATH presence only; toolchain usability "
        "and compilation remain unverified.")
    log("UNVERIFIED FEX outputs, main macOS adapter, signing/VM entitlement "
        "feasibility, compilation and runtime conformance.")
    failed = res.missing_build + res.missing_guided + (res.missing_tests if include_tests else [])
    log("RESULT {}".format(
        "local prerequisites incomplete: " + ", ".join(failed) if failed else
        "checked local prerequisites present; this is not full runtime readiness"))
    for cmd in res.fix_commands(include_tests=include_tests):
        log(f"FIX {cmd}")
    return res


def main(argv: Optional[Sequence[str]] = None) -> int:
    parser = argparse.ArgumentParser(description="Check local prerequisites for natemu.")
    parser.add_argument("--tests", action="store_true", help="also check test-suite prerequisites")
    args = parser.parse_args(argv)
    res = check_all(include_tests=args.tests, quiet=False)
    return 0 if res.ok(include_tests=args.tests) else 1


if __name__ == "__main__":
    raise SystemExit(main())
