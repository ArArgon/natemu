"""What natemu needs on this Mac: the list that `tools/workspace check` prints (Python 3.9+, stdlib only).

Reads only: it installs, builds and starts nothing."""
from __future__ import annotations

from dataclasses import dataclass, field
import functools
import hashlib
import os
from pathlib import Path
import platform
import plistlib
import re
import shutil
import stat
import subprocess
import time
from typing import Any, Callable, Dict, List, Optional, Sequence, Tuple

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
GROUPS = {"build": "natemu", "guided": "Guided setup pages", "vms": "Virtual machines", "graphics": "3D graphics", "windows": "Windows",
          "driver": "3D driver for Windows", "dxmt": "Direct3D with DXMT", "d3dmetal": "Direct3D with D3DMetal", "tests": "Tests"}
VIRTIO_WIN = "https://fedorapeople.org/groups/virt/virtio-win/direct-downloads/stable-virtio/virtio-win.iso"
APPLE_TOOLKIT = "https://developer.apple.com/games/game-porting-toolkit/"


@dataclass
class CheckItem:
    label: str
    ok: bool
    detail: str
    group: str = "build"      # a key of GROUPS
    brew_pkg: Optional[str] = None
    hint: Optional[str] = None
    warn: bool = False        # with ok: works, or is needed only sometimes; the detail says what to know
    setting: Optional[str] = None     # the setting that holds the file's path
    confirm: Optional[str] = None     # a version of Apple's toolkit that waits for the user's yes
    always: bool = False      # needed to run a part too, not only to build it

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


# ---- Windows guests: the files the user supplies and the tools the parts are built with -----------

def homebrew(formula: str) -> Optional[Path]:
    """Where Homebrew has the formula, such as llvm@15."""
    return next((p for p in (Path(prefix, "opt", formula) for prefix in ("/opt/homebrew", "/usr/local")) if p.is_dir()), None)


@functools.lru_cache(maxsize=None)
def _sha512(path: str, size: int, mtime_ns: int) -> str:
    h = hashlib.sha512()
    with open(path, "rb") as f:
        for block in iter(lambda: f.read(1 << 20), b""):
            h.update(block)
    return h.hexdigest()


def toolkit_version(framework: Path) -> Optional[str]:
    """The version of a D3DMetal.framework in words, "3.0" or "4.0 beta 4"; None when it is not one."""
    try:
        with open(framework / "Resources" / "Info.plist", "rb") as f:
            text = str(plistlib.load(f)["CFBundleShortVersionString"])
    except (OSError, KeyError, TypeError, ValueError, plistlib.InvalidFileException):
        return None
    if not os.path.isfile(framework / "D3DMetal") or not re.match(r"\d+\.", text):
        return None
    return re.sub(r"b(\d+)$", r" beta \1", text)


def toolkit_warning(version: str) -> str:
    fails = "will" if version == "4.0 beta 4" else "may"     # the one that was tried
    return f"natemu is tested with 3.0. {version} is not supported and {fails} have rendering issues and crashes."


def _file_item(label: str, group: str, setting: str, path: str, why: str, link: str, problem: Callable[[Path], Optional[str]]) -> CheckItem:
    """A file the user downloads. `why`: what to say when none is chosen; problem(path): what is wrong with it, or None."""
    try:
        wrong = why if not path else problem(Path(path)) if stat.S_ISREG(os.stat(path).st_mode) else f"{path}: not a file"
    except (FileNotFoundError, NotADirectoryError, ValueError):
        wrong = f"{path}: no such file"
    except OSError as exc:     # macOS may also keep a terminal out of the Downloads folder
        wrong = f"{path}: cannot be read: {exc.strerror}"
    return CheckItem(label, not wrong, wrong or path, group, hint=f"Download {link}\n      then: tools/workspace config {setting}=PATH", setting=setting)


def _not_virtio_win(path: Path) -> Optional[str]:
    with open(path, "rb") as f:
        f.seek(0x8000)
        volume = f.read(84)
    size = int.from_bytes(volume[80:84], "little") * 2048     # what the disc says it holds
    if volume[1:6] != b"CD001" or path.stat().st_size < size:
        return f"{path}: not an ISO file, or not all of it"
    return None if volume[40:72].lower().startswith(b"virtio-win") else f"{path}: an ISO, but not virtio-win's"


def virtio_item(path: str) -> CheckItem:
    """The disc with the drivers for Windows; "" when the user has not chosen one."""
    return _file_item("virtio drivers (virtio-win.iso)", "windows", "files.virtio_iso", path,
                      "not chosen; without them Windows has no network, because natemu's only network card is a virtio one", VIRTIO_WIN, _not_virtio_win)


def check_windows(settings: Dict[str, Any], packages: Dict[str, Any], routes: Sequence[str], toolkit: Optional[Path], macos: str) -> List[CheckItem]:
    """What Windows guests and these Direct3D routes need. `packages`: Microsoft's, from the driver's pins.toml; `toolkit`: the copy the
    workspace has, to use when the settings' own is gone. A few file reads and one short command: the pages run it at every change."""
    items = [virtio_item(settings["files.virtio_iso"])]
    if not routes:
        return items

    def formula(name: str, group: str, why: str) -> None:
        found = homebrew(name)
        items.append(CheckItem(name, bool(found), str(found) if found else f"not found; {why}", group, name))

    if int(macos.split(".")[0] or 0) < 26:
        items += [CheckItem("macOS 26", False, f"this is macOS {macos}; Direct3D for Windows guests needs 26 or later", r, always=True) for r in ("driver", *routes)]
    for name in ("llvm@22", "lld@22"):
        formula(name, "driver", "it compiles the driver")
    for key, package in packages.items():
        def other(path: Path, package=package) -> Optional[str]:
            st = path.stat()
            same = _sha512(str(path), st.st_size, st.st_mtime_ns) == package["sha512"]
            return None if same else f"{path}: not version {package['version']} of {package['name']}, or damaged"
        items.append(_file_item(
            f"Microsoft's {key.upper()} package", "driver", f"files.microsoft_{key}", settings[f"files.microsoft_{key}"],
            f"not chosen; {package['name']} {package['version']}",
            f"https://www.nuget.org/packages/{package['name']}/{package['version']} (\"Download package\"; Microsoft's licence applies)", other))
    if "dxmt" in routes:
        formula("llvm@15", "dxmt", "DXMT is built with it")
    if "d3dmetal" in routes:
        items.append(_toolkit(settings, toolkit))
        rosetta = query(["arch", "-x86_64", "/usr/bin/true"], time.monotonic() + COMMAND_TIMEOUT)[1]
        items.append(CheckItem("Rosetta", rosetta in (None, NO_ANSWER), rosetta if rosetta == NO_ANSWER else "not found; D3DMetal 3.0 is Intel code" if rosetta else "installed",
                               "d3dmetal", hint="softwareupdate --install-rosetta", warn=rosetta == NO_ANSWER, always=True))
    return items


def _toolkit(settings: Dict[str, Any], copy: Optional[Path]) -> CheckItem:
    chosen = settings["files.apple_toolkit"]
    path = copy if copy and not os.path.exists(chosen) else Path(chosen) if chosen else None
    item = CheckItem("Apple's D3DMetal.framework", False, "not chosen; it is in Apple's Game Porting Toolkit, version 3.0", "d3dmetal", setting="files.apple_toolkit",
                     hint=f"Download the toolkit from {APPLE_TOOLKIT}, open it and agree to Apple's licence\n"
                          "      then: tools/workspace config files.apple_toolkit=PATH/D3DMetal.framework")
    if not path:
        return item
    version = toolkit_version(path)
    signed = version and query(["codesign", "--verify", "--strict", "-R=anchor apple", str(path)], time.monotonic() + QUERY_BUDGET)[1]
    if not version:
        item.detail = f"{path}: " + (_no_access(path / "Resources" / "Info.plist") or ("not Apple's D3DMetal.framework" if path.exists() else "no such folder"))
    elif int(version.split(".")[0]) < 3:
        item.detail = f"{path}: version {version} is too old; natemu needs 3.0 or later"
    elif signed and signed != NO_ANSWER:
        item.detail = f"{path}: not as Apple signed it; copy it again from Apple's disk image"
    elif int(version.split(".")[0]) == 3:
        item.ok, item.detail = True, f"{version}, {path}"
    elif settings["graphics.unsupported_toolkit"] == version:
        item.ok, item.warn, item.hint, item.detail = True, True, None, f"{toolkit_warning(version)} You chose to go on."
    else:
        item.confirm, item.detail = version, toolkit_warning(version)
        item.hint = f"Use 3.0, or at your own risk: tools/workspace config graphics.unsupported_toolkit='{version}'"
    if item.ok and path == copy:     # a warning, so that the page says it too
        item.detail = f"{chosen + ' is gone' if chosen else 'not chosen'}; using the copy in the workspace, {item.detail if item.warn else version}"
        item.warn, item.hint = True, None
    return item


def _no_access(path: Path) -> Optional[str]:
    """Why macOS does not let this file be read; None when that is not what is wrong with it."""
    try:
        path.open("rb").close()
    except PermissionError as exc:
        return f"cannot be read: {exc.strerror}"
    except OSError:
        pass
    return None
