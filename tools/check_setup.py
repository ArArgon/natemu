"""What natemu needs on this Mac: the list that `tools/workspace check` prints (Python 3.9+, stdlib only).

Reads only: it installs, builds and starts nothing."""
from __future__ import annotations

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
NO_ANSWER = "could not check: no answer in time"
MIN_MACOS = 15  # hv_gic_create, which natemu needs, arrived in macOS 15
GROUPS = {"build": "natemu", "guided": "Guided setup pages", "vms": "Virtual machines", "graphics": "3D graphics", "tests": "Tests"}


@dataclass
class CheckItem:
    label: str
    ok: bool
    detail: str
    group: str = "build"      # a key of GROUPS
    brew_pkg: Optional[str] = None
    hint: Optional[str] = None
    warn: bool = False        # with ok: works, or is needed only sometimes; the detail says what to know

    def lines(self) -> List[str]:
        """The line of the list, with the way to fix it below when there is something to fix."""
        out = [f"  {'!' if self.ok and self.warn else '✓' if self.ok else '✗'} {self.label}: {self.detail}"]
        fix = self.hint or (f"brew install {self.brew_pkg}" if self.brew_pkg else None)
        if fix and (self.warn or not self.ok):
            out.append(f"      {fix}")
        return out


@dataclass
class CheckResult:
    items: List[CheckItem] = field(default_factory=list)

    def missing(self, *groups: str) -> List[CheckItem]:
        """What is not there, of these groups or of all."""
        return [i for i in self.items if not i.ok and (not groups or i.group in groups)]

    def build_ok(self) -> bool:
        return not self.missing("build")

    def ok(self) -> bool:
        return not self.missing()

    def lines(self, *groups: str, found: bool = True) -> List[str]:
        """The list, by group: these groups or all, and without `found` only what is missing or has a warning."""
        out: List[str] = []
        for group, title in GROUPS.items():
            items = [i for i in self.items if i.group == group and (found or i.warn or not i.ok)]
            if items and (not groups or group in groups):
                out += [title, *(line for i in items for line in i.lines())]
        return out

    def fix_commands(self, include_tests: bool = False) -> List[str]:
        cmds: List[str] = []
        pkgs: List[str] = []
        for item in self.missing():
            if item.group == "tests" and not include_tests:
                continue
            if item.hint and item.hint not in cmds:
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
        return None, NO_ANSWER
    env = dict(os.environ, RUSTUP_AUTO_INSTALL="0")
    try:
        result = subprocess.run(
            argv, cwd=REPO, env=env, stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            text=True, timeout=timeout,
        )
    except subprocess.TimeoutExpired:
        return None, NO_ANSWER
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
    missing = "not found"
    if pkg_config:
        out, err = query([pkg_config, "--variable=libdir", "slirp"], deadline)
        if out and err is None and (Path(out) / "libslirp.dylib").is_file():
            return True, str(Path(out) / "libslirp.dylib")
        missing = err if err == NO_ANSWER else missing
    for prefix in ("/opt/homebrew/opt/libslirp/lib", "/usr/local/opt/libslirp/lib"):
        dylib = Path(prefix) / "libslirp.dylib"
        if dylib.is_file():
            return True, str(dylib)
    return False, missing


def _has_pkg_or_brew_dir(
    pkg_config: Optional[str], pkg_name: str, formula: str, deadline: float
) -> Tuple[bool, str]:
    missing = "not found"
    if pkg_config:
        out, err = query([pkg_config, "--modversion", pkg_name], deadline)
        if out and err is None:
            return True, f"{pkg_name} {out}"
        missing = err if err == NO_ANSWER else missing
    for prefix in (f"/opt/homebrew/opt/{formula}/lib", f"/usr/local/opt/{formula}/lib"):
        if Path(prefix).is_dir():
            return True, prefix
    return False, missing


def _python311_ok(deadline: float) -> Tuple[bool, str]:
    exe = shutil.which("python3")
    if not exe:
        return False, "not found"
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


def macos_version() -> str:
    """macOS's version, "26.1". platform.mac_ver() names an older one to a Python that was built before macOS 26."""
    r = subprocess.run(["sysctl", "-n", "kern.osproductversion"], capture_output=True, text=True)
    return r.stdout.strip() if r.returncode == 0 else platform.mac_ver()[0]


def check_all(include_tests: bool = False, *, graphics: bool = False, container: bool = True) -> CheckResult:
    """`graphics`: 3D is on in the settings. `container`: this Mac runs the Linux build steps itself (testkit's `[build] builder`)."""
    res = CheckResult()
    deadline = time.monotonic() + QUERY_BUDGET

    def report(ok: bool, label: str, detail: str, *, group: str = "build", brew_pkg: Optional[str] = None, hint: Optional[str] = None,
               warn: bool = False) -> None:
        if not ok and detail == NO_ANSWER:     # a busy Mac is no reason to stop a build
            ok, warn, brew_pkg, hint = True, True, None, None
        res.items.append(CheckItem(label, bool(ok), detail, group, brew_pkg, hint, warn))

    def program(name: str, brew_pkg: str, group: str, label: Optional[str] = None) -> None:
        path = shutil.which(name)
        report(bool(path), label or name, path or "not found", group=group, brew_pkg=brew_pkg)

    system, machine = platform.system(), platform.machine()
    version = macos_version() if system == "Darwin" else platform.release()
    name = "macOS" if system == "Darwin" else system
    good = system == "Darwin" and machine == "arm64" and macos_supported(version)
    report(good, "this Mac", f"{name} {version}, {machine}" + ("" if good else f"; natemu needs Apple Silicon and macOS {MIN_MACOS} or later"))

    paths = {}
    xcode_hint = "xcode-select --install"
    rustup_hint = "Install rustup from https://rustup.rs; it fetches the right Rust by itself"
    for name in ("clang", "xcrun", "codesign", "git"):
        paths[name] = shutil.which(name)
        report(bool(paths[name]), name, paths[name] or "not found", hint=None if name == "git" else xcode_hint, brew_pkg="git" if name == "git" else None)
    for name in ("rustc", "cargo", "rustup"):
        paths[name] = shutil.which(name)
        report(bool(paths[name]), name, paths[name] or "not found", hint=rustup_hint)

    if paths["clang"]:
        output, error = query([paths["clang"], "--version"], deadline)
        report(bool(output) and error is None, "C compiler", error or (output.splitlines()[0] if output else "says no version"), hint=xcode_hint)
    if paths["xcrun"]:
        for option, label in (("--show-sdk-path", "macOS SDK"), ("--show-sdk-version", "macOS SDK version")):
            output, error = query([paths["xcrun"], "--sdk", "macosx", option], deadline)
            valid = bool(output) and error is None
            if option == "--show-sdk-path" and valid:
                valid = Path(output).is_dir()
            report(valid, label, error or output or "none selected", hint=xcode_hint)

    if paths["rustup"]:
        active, error = query([paths["rustup"], "show", "active-toolchain"], deadline)
        # What rust-toolchain.toml names is no reason to stop a build: cargo then has rustup fetch it.
        fetched = "not here yet; the build fetches it"
        absent = fetched if "is not installed" in (error or "") else error or "none"
        report(True, "Rust version", active or absent, warn=not active)
        if active and error is None:
            toolchain = active.split()[0]
            output, error = query([paths["rustup"], "target", "list", "--installed", "--toolchain", toolchain], deadline)
            present = installed_targets(output or "")
            for target in TARGETS:
                report(True, f"Rust for {target}", "installed" if target in present else error or fetched, warn=target not in present)

    for name, brew_pkg in (("cmake", "cmake"), ("ninja", "ninja"), ("pkg-config", "pkgconf")):
        paths[name] = shutil.which(name)
        report(bool(paths[name]), name, paths[name] or "not found", brew_pkg=brew_pkg)
    slirp_ok, slirp_detail = _has_libslirp(paths["pkg-config"], deadline)
    report(slirp_ok, "libslirp", slirp_detail, brew_pkg="libslirp")

    program("uv", "uv", "guided", "uv (guided UI)")

    qemu_img = shutil.which("qemu-img")
    report(True, "qemu-img", qemu_img or "not found; only disks in the qcow2 format need it", group="vms", brew_pkg="qemu", warn=not qemu_img)

    debugfs = boot_files.find_debugfs()
    report(bool(debugfs) or not include_tests, "e2fsprogs (debugfs)", debugfs or "not found; only " + ("the tests and " if include_tests else "")
           + "a Debian VM made from the cloud image need" + ("" if include_tests else "s") + " it",
           group="tests" if include_tests else "vms", brew_pkg="e2fsprogs", warn=not debugfs)

    def shared(group: str) -> None:
        """What both 3D and the tests need, listed once."""
        listed = {i.label for i in res.items}
        if "python3 (>= 3.11)" not in listed:
            py_ok, py_detail = _python311_ok(deadline)
            report(py_ok, "python3 (>= 3.11)", py_detail, group=group, brew_pkg="python")
        if "container (Apple)" in listed or (group == "graphics" and int(version.split(".")[0] or 0) < 26):     # before macOS 26, 3D has no Linux step
            return
        if not container:
            report(True, "container (Apple)", "not needed: another machine does the Linux steps ([build] builder in config.toml)", group=group)
            return
        path = shutil.which("container")
        error = query([path, "system", "status"], deadline)[1] if path else None
        started = path and error is None
        if error == NO_ANSWER:
            report(False, "container (Apple)", error, group=group)
        elif path and not started:
            report(True, "container (Apple)", "installed, not started; needed only while something is built with it", group=group,
                   hint="container system start", warn=True)
        else:
            report(bool(path), "container (Apple)", path or "not found", group=group, brew_pkg="container")

    if graphics:
        shared("graphics")
    if include_tests:
        shared("tests")
        program("nasm", "nasm", "tests")
        for name, pkg in (("glib", "glib-2.0"), ("pixman", "pixman-1")):
            found, detail = _has_pkg_or_brew_dir(paths["pkg-config"], pkg, name, deadline)
            report(found, name, detail, group="tests", brew_pkg=name)
        program("zstd", "zstd", "tests")
        program("iasl", "acpica", "tests")
        program("dtc", "dtc", "tests")
    return res
