"""Core workspace, build, update, and VM creation helpers for tools/natemu-setup (Python 3.9+, stdlib only)."""
from __future__ import annotations

import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
from typing import Any, Dict, List, Optional, Tuple

try:
    import boot_files
    import check_setup
except ImportError:
    from tools import boot_files, check_setup


REPO = Path(__file__).resolve().parents[1]
WORKSPACE_SUBDIRS = ("bin", "lib", "resources", "vms")
DEFAULT_WORKSPACE = Path.home() / "natemu-workspace"
DEBIAN_URL = "https://cloud.debian.org/images/cloud/trixie/latest/debian-13-nocloud-amd64.tar.xz"
DEBIAN_BASE_NAME = "debian-13-nocloud-amd64.raw"
MAX_SUN_PATH_BYTES = 103
_VALID_VM_NAME = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]*$")


class SetupError(RuntimeError):
    pass


# ---- Python 3.9-compatible TOML helpers ----------------------------------------------------------

def _strip_comment(line: str) -> str:
    in_quote: Optional[str] = None
    escaped = False
    for i, ch in enumerate(line):
        if escaped:
            escaped = False
            continue
        if in_quote == '"' and ch == '\\':
            escaped = True
            continue
        if ch in ('"', "'"):
            if in_quote is None:
                in_quote = ch
            elif in_quote == ch:
                in_quote = None
        elif ch == '#' and in_quote is None:
            return line[:i]
    return line


def _parse_scalar_or_list(raw: str) -> Any:
    val = raw.strip()
    if val in ("true", "false"):
        return val == "true"
    if val.startswith('"') and val.endswith('"'):
        return bytes(val[1:-1], "utf-8").decode("unicode_escape")
    if val.startswith("'") and val.endswith("'"):
        return val[1:-1]
    if re.fullmatch(r"-?\d+", val):
        return int(val)
    if val.startswith("[") and val.endswith("]"):
        inner = val[1:-1].strip()
        if not inner:
            return []
        return [_parse_scalar_or_list(part) for part in inner.split(",")]
    return val


def load_toml(text: str) -> Dict[str, Any]:
    if sys.version_info >= (3, 11):
        import tomllib
        return tomllib.loads(text)
    root: Dict[str, Any] = {}
    cur: Dict[str, Any] = root
    for raw_line in text.splitlines():
        line = _strip_comment(raw_line).strip()
        if not line:
            continue
        if line.startswith("[") and line.endswith("]") and not line.startswith("[["):
            cur = root
            for part in line[1:-1].strip().split("."):
                part = part.strip()
                nxt = cur.get(part)
                if not isinstance(nxt, dict):
                    nxt = {}
                    cur[part] = nxt
                cur = nxt
            continue
        if "=" in line:
            k, v = line.split("=", 1)
            cur[k.strip()] = _parse_scalar_or_list(v)
    return root


def format_toml_value(value: Any) -> str:
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, int):
        return str(value)
    if isinstance(value, str):
        return json.dumps(value)
    if isinstance(value, list):
        return "[" + ", ".join(format_toml_value(v) for v in value) + "]"
    raise SetupError(f"unsupported TOML value: {value!r}")


def dump_simple_toml(data: Dict[str, Any]) -> str:
    lines: List[str] = []

    def emit_table(prefix: str, tbl: Dict[str, Any]) -> None:
        scalars = [(k, v) for k, v in tbl.items() if not isinstance(v, dict)]
        subtables = [(k, v) for k, v in tbl.items() if isinstance(v, dict)]
        if prefix and scalars:
            if lines:
                lines.append("")
            lines.append(f"[{prefix}]")
        for k, v in scalars:
            lines.append(f"{k} = {format_toml_value(v)}")
        for k, v in subtables:
            sub = f"{prefix}.{k}" if prefix else k
            emit_table(sub, v)

    emit_table("", data)
    text = "\n".join(lines) + ("\n" if lines else "")
    if sys.version_info >= (3, 11):
        import tomllib
        tomllib.loads(text)
    return text


def _atomic_write_text(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(prefix=f".{path.name}.", dir=str(path.parent))
    tmp = Path(tmp_name)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            f.write(text)
        os.replace(tmp, path)
    except BaseException:
        tmp.unlink(missing_ok=True)
        raise


def _atomic_copy(src: Path, dst: Path, mode: int) -> None:
    dst.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(prefix=f".{dst.name}.", dir=str(dst.parent))
    os.close(fd)
    tmp = Path(tmp_name)
    try:
        shutil.copy2(src, tmp)
        os.chmod(tmp, mode)
        os.replace(tmp, dst)
    except BaseException:
        tmp.unlink(missing_ok=True)
        raise


# ---- Parsing & validation ------------------------------------------------------------------------

def parse_size(spec: str) -> int:
    text = spec.strip()
    m = re.fullmatch(r"([0-9]+)\s*([KkMmGgTt](?:i?[Bb])?|[Bb])?", text)
    if not m:
        raise SetupError(f"invalid size {spec!r}; expected e.g. 4G, 512M, or bytes")
    num = int(m.group(1))
    unit = (m.group(2) or "").upper()
    mult = {
        "": 1,
        "B": 1,
        "K": 1024, "KB": 1024, "KIB": 1024,
        "M": 1024 ** 2, "MB": 1024 ** 2, "MIB": 1024 ** 2,
        "G": 1024 ** 3, "GB": 1024 ** 3, "GIB": 1024 ** 3,
        "T": 1024 ** 4, "TB": 1024 ** 4, "TIB": 1024 ** 4,
    }[unit]
    total = num * mult
    if total <= 0:
        raise SetupError(f"size must be positive: {spec!r}")
    return total


def validate_vm_name(name: str) -> str:
    clean = name.strip()
    if not clean or "/" in clean or "\\" in clean or ".." in clean or not _VALID_VM_NAME.match(clean):
        raise SetupError(
            f"invalid VM name {name!r}: use letters, digits, '-', '_', '.' (must start with a letter or digit)"
        )
    return clean


# ---- Workspace config & manifest -----------------------------------------------------------------

def repo_config_path(repo: Path) -> Path:
    return repo / ".natemu" / "config.toml"


def read_saved_workspace(repo: Path) -> Optional[Path]:
    cfg = repo_config_path(repo)
    if not cfg.is_file():
        return None
    data = load_toml(cfg.read_text(encoding="utf-8"))
    ws = data.get("build", {}).get("workspace") if isinstance(data.get("build"), dict) else None
    if not ws:
        return None
    return Path(str(ws)).expanduser()


def save_workspace(repo: Path, workspace: Path) -> None:
    cfg = repo_config_path(repo)
    data: Dict[str, Any] = {}
    if cfg.is_file():
        data = load_toml(cfg.read_text(encoding="utf-8"))
    build = data.get("build")
    if not isinstance(build, dict):
        build = {}
        data["build"] = build
    build["workspace"] = str(workspace)
    _atomic_write_text(cfg, dump_simple_toml(data))


def resolve_workspace(
    repo: Path,
    cli_workspace: Optional[str] = None,
    *,
    allow_repo_fallback: bool = False,
) -> Tuple[Path, str]:
    if cli_workspace:
        return Path(cli_workspace).expanduser().resolve(), "from --workspace"
    saved = read_saved_workspace(repo)
    if saved is not None:
        if not saved.is_dir():
            raise SetupError(
                f"Configured workspace does not exist: {saved}\n"
                f"Run 'tools/natemu-setup init {saved}' or pass --workspace PATH."
            )
        return saved.resolve(), "from .natemu/config.toml"
    if allow_repo_fallback:
        return (repo / "build").resolve(), "repo build/ (no workspace configured)"
    raise SetupError(
        "No workspace configured. Run 'tools/natemu-setup init PATH' or pass --workspace PATH."
    )


def init_workspace(repo: Path, workspace: Path) -> Path:
    ws = workspace.expanduser().resolve()
    for sub in WORKSPACE_SUBDIRS:
        (ws / sub).mkdir(parents=True, exist_ok=True)
    manifest = ws / "workspace.toml"
    if not manifest.is_file():
        _atomic_write_text(manifest, dump_simple_toml({"workspace": {"version": 1}}))
    save_workspace(repo, ws)
    return ws


def write_workspace_manifest(workspace: Path, *, profile: str, commit: str) -> None:
    manifest = workspace / "workspace.toml"
    data: Dict[str, Any] = {}
    if manifest.is_file():
        data = load_toml(manifest.read_text(encoding="utf-8"))
    ws_tbl = data.get("workspace")
    if not isinstance(ws_tbl, dict):
        ws_tbl = {}
        data["workspace"] = ws_tbl
    ws_tbl["version"] = 1
    ws_tbl.pop("repo", None)  # keep workspace independent of any checkout
    bld = data.get("build")
    if not isinstance(bld, dict):
        bld = {}
        data["build"] = bld
    bld["profile"] = profile
    bld["commit"] = commit
    _atomic_write_text(manifest, dump_simple_toml(data))


# ---- Build & update ------------------------------------------------------------------------------

def _run(cmd: List[str], *, cwd: Optional[Path] = None, env: Optional[Dict[str, str]] = None) -> None:
    r = subprocess.run(cmd, cwd=cwd, env=env)
    if r.returncode != 0:
        raise SetupError(f"command failed (exit {r.returncode}): {' '.join(cmd)}")


def _git_output(repo: Path, *args: str) -> str:
    r = subprocess.run(["git", "-C", str(repo), *args], capture_output=True, text=True)
    if r.returncode != 0:
        raise SetupError(f"git {' '.join(args)} failed: {r.stderr.strip()}")
    return r.stdout.strip()


def _ncpu() -> int:
    r = subprocess.run(["sysctl", "-n", "hw.ncpu"], capture_output=True, text=True)
    if r.returncode == 0 and r.stdout.strip().isdigit():
        return max(1, int(r.stdout.strip()))
    return os.cpu_count() or 4


def _codesign_natemu(repo: Path, binary: Path) -> None:
    entitlements = repo / "crates" / "host" / "entitlements.plist"
    _run(["codesign", "--force", "--sign", "-", "--entitlements", str(entitlements), str(binary)])


def build_and_install(
    repo: Path,
    workspace: Path,
    *,
    debug: bool = False,
    update_manifest: bool = True,
    source_note: str = "",
) -> None:
    chk = check_setup.check_all(include_tests=False, quiet=True)
    if not chk.build_ok():
        fixes = "\n".join(f"  {c}" for c in chk.fix_commands(include_tests=False))
        raise SetupError(
            "Missing build prerequisites: " + ", ".join(chk.missing_build)
            + (f"\nInstall them first:\n{fixes}" if fixes else "")
        )

    profile = "debug" if debug else "release"
    note = f" ({source_note})" if source_note else ""
    print(f"==> Building natemu ({profile}) -> {workspace}{note}")

    fexc_build = repo / "build" / "fexc"
    fexc_env = dict(os.environ, FEXC_JOBS=str(_ncpu()))
    _run(["sh", str(repo / "tools" / "fexc" / "build.sh"), str(fexc_build)], cwd=repo, env=fexc_env)

    cargo_flags = ["--locked"] if debug else ["--release", "--locked"]
    _run(
        ["cargo", "build", *cargo_flags, "-p", "natemu-cli", "--bin", "natemu", "-p", "natemu-viewer", "--bin", "natemu-viewer"],
        cwd=repo,
    )
    _run(
        ["cargo", "build", *cargo_flags, "-p", "natemu-runtime", "--target", "aarch64-unknown-none"],
        cwd=repo,
    )

    target_root = repo / "target"
    built_natemu = target_root / profile / "natemu"
    built_viewer = target_root / profile / "natemu-viewer"
    built_runtime = target_root / "aarch64-unknown-none" / profile / "natemu-runtime"
    built_fexc = fexc_build / "obj" / "fexc"
    built_libfexc = fexc_build / "obj" / "libfexc.dylib"
    if not built_libfexc.is_file():
        raise SetupError(f"Expected {built_libfexc} after building fexc")
    launcher_src = repo / "tools" / "natemu_run.py"

    _codesign_natemu(repo, built_natemu)

    bin_dir = workspace / "bin"
    lib_dir = workspace / "lib"
    bin_dir.mkdir(parents=True, exist_ok=True)
    lib_dir.mkdir(parents=True, exist_ok=True)

    # Stage and sign natemu before replacing in-place so the workspace binary is always signed and valid.
    fd, tmp_name = tempfile.mkstemp(prefix=".natemu.", dir=str(bin_dir))
    os.close(fd)
    staged_natemu = Path(tmp_name)
    try:
        shutil.copy2(built_natemu, staged_natemu)
        os.chmod(staged_natemu, 0o755)
        _codesign_natemu(repo, staged_natemu)
        os.replace(staged_natemu, bin_dir / "natemu")
    except BaseException:
        staged_natemu.unlink(missing_ok=True)
        raise

    _atomic_copy(built_viewer, bin_dir / "natemu-viewer", 0o755)
    _atomic_copy(launcher_src, bin_dir / "natemu-run", 0o755)
    _atomic_copy(built_fexc, lib_dir / "fexc", 0o755)
    _atomic_copy(built_libfexc, lib_dir / "libfexc.dylib", 0o755)
    _atomic_copy(built_runtime, lib_dir / "natemu-runtime", 0o644)

    if update_manifest:
        commit = _git_output(repo, "rev-parse", "--short", "HEAD")
        write_workspace_manifest(workspace, profile=profile, commit=commit)

    print(f"Ready: {bin_dir / 'natemu'} (runtime + fexc in {lib_dir})")


def update_and_reexec(
    repo: Path,
    *,
    rev: Optional[str] = None,
    workspace: Optional[str] = None,
    debug: bool = False,
) -> None:
    dirty = _git_output(repo, "status", "--porcelain", "--untracked-files=no", "--ignore-submodules=all")
    if dirty:
        raise SetupError(
            "Working tree has uncommitted changes; commit or stash them before running update."
        )

    if rev is None:
        branch = subprocess.run(
            ["git", "-C", str(repo), "symbolic-ref", "-q", "--short", "HEAD"],
            capture_output=True, text=True,
        )
        if branch.returncode != 0:
            raise SetupError(
                "HEAD is detached; pass --rev main (or another branch/commit) or run 'git checkout main'."
            )
        print(f"==> Updating branch {branch.stdout.strip()} (git pull --ff-only)")
        _run(["git", "-C", str(repo), "pull", "--ff-only"])
    else:
        remotes = _git_output(repo, "remote").splitlines()
        if "origin" in remotes:
            print("==> Fetching origin")
            _run(["git", "-C", str(repo), "fetch", "origin", "--tags"])
        print(f"==> Checking out {rev}")
        _run(["git", "-C", str(repo), "checkout", rev])

    setup_script = repo / "tools" / "natemu-setup"
    if not setup_script.is_file():
        raise SetupError(
            f"Checked-out revision {rev or 'HEAD'} does not contain tools/natemu-setup."
        )

    argv = [sys.executable, str(setup_script)]
    if workspace:
        argv.extend(["--workspace", workspace])
    argv.append("build")
    if debug:
        argv.append("--debug")
    os.execv(sys.executable, argv)


# ---- OVMF discovery & staging --------------------------------------------------------------------

def _testkit_cache_root() -> Path:
    env = os.environ.get("NATEMU_TEST_CACHE")
    if env:
        return Path(env).expanduser()
    return Path.home() / "Library" / "Caches" / "natemu" / "testkit"


def _qemu_share_dirs() -> List[Path]:
    dirs: List[Path] = []
    brew = shutil.which("brew")
    if brew:
        r = subprocess.run([brew, "--prefix", "qemu"], capture_output=True, text=True)
        if r.returncode == 0 and r.stdout.strip():
            dirs.append(Path(r.stdout.strip()) / "share" / "qemu")
    dirs.extend([
        Path("/opt/homebrew/share/qemu"),
        Path("/usr/local/share/qemu"),
    ])
    return dirs


def find_ovmf(workspace: Path, explicit: Optional[str] = None) -> Dict[str, Any]:
    """Locate OVMF firmware as either a single image or a (code, vars) pair."""
    if explicit:
        parts = [p.strip() for p in explicit.split(",")]
        if len(parts) == 1:
            img = Path(parts[0]).expanduser().resolve()
            if not img.is_file():
                raise SetupError(f"UEFI firmware image not found: {img}")
            if "secure-code" in img.name:
                raise SetupError(f"Secure Boot OVMF is not supported by natemu: {img}")
            return {"kind": "image", "image": img, "note": None}
        if len(parts) == 2:
            code = Path(parts[0]).expanduser().resolve()
            vars_f = Path(parts[1]).expanduser().resolve()
            for label, p in (("code", code), ("vars", vars_f)):
                if not p.is_file():
                    raise SetupError(f"UEFI {label} file not found: {p}")
            if "secure-code" in code.name:
                raise SetupError(f"Secure Boot OVMF is not supported by natemu: {code}")
            return {"kind": "pair", "code": code, "vars": vars_f, "note": None}
        raise SetupError(f"invalid --uefi value {explicit!r}: pass FILE or CODE,VARS")

    ws_ovmf = workspace / "resources" / "OVMF.fd"
    if ws_ovmf.is_file():
        return {"kind": "image", "image": ws_ovmf.resolve(), "note": None}

    ws_code = workspace / "resources" / "edk2-x86_64-code.fd"
    ws_vars = workspace / "resources" / "edk2-i386-vars.fd"
    if ws_code.is_file() and ws_vars.is_file():
        return {
            "kind": "pair",
            "code": ws_code.resolve(),
            "vars": ws_vars.resolve(),
            "note": "Using QEMU's OVMF from resources/: press Enter at boot menus (timed waits take ~42x longer).",
        }

    derived = _testkit_cache_root() / "derived"
    if derived.is_dir():
        candidates: List[Tuple[float, Path]] = []
        for prov in derived.glob("*/provenance.json"):
            img = prov.parent / "OVMF.fd"
            if not img.is_file():
                continue
            try:
                meta = json.loads(prov.read_text(encoding="utf-8"))
            except (OSError, ValueError):
                continue
            if meta.get("name") == "ovmf-24mhz":
                candidates.append((img.stat().st_mtime, img))
        if candidates:
            candidates.sort(key=lambda pair: pair[0], reverse=True)
            return {"kind": "image", "image": candidates[0][1].resolve(), "note": None}

    for share in _qemu_share_dirs():
        code = share / "edk2-x86_64-code.fd"
        vars_f = share / "edk2-i386-vars.fd"
        if code.is_file() and vars_f.is_file():
            return {
                "kind": "pair",
                "code": code.resolve(),
                "vars": vars_f.resolve(),
                "note": "Using Homebrew QEMU's OVMF (1 GHz timer): press Enter at menus instead of waiting (~42x slower timers).",
            }

    raise SetupError(
        "No OVMF UEFI firmware found.\n"
        "Options:\n"
        "  1. Pass --uefi PATH (OVMF.fd or CODE,VARS), or copy OVMF.fd into resources/OVMF.fd\n"
        "  2. Install QEMU for its OVMF files: brew install qemu\n"
        "  3. Build 24 MHz OVMF per docs/guide/uefi-and-installers.md"
    )


def stage_ovmf(workspace: Path, ovmf: Dict[str, Any]) -> Dict[str, Any]:
    """Copy auto-detected OVMF files into <workspace>/resources/ so vm.toml stays self-contained."""
    res_dir = workspace / "resources"
    res_dir.mkdir(parents=True, exist_ok=True)

    def copy_into_resources(src: Path) -> str:
        dst = res_dir / src.name
        if not (dst.exists() and dst.resolve() == src.resolve()):
            _atomic_copy(src, dst, 0o644)
        return f"../../resources/{dst.name}"

    if ovmf["kind"] == "image":
        return {"kind": "image", "image": copy_into_resources(ovmf["image"]), "note": ovmf.get("note")}
    return {
        "kind": "pair",
        "code": copy_into_resources(ovmf["code"]),
        "vars": copy_into_resources(ovmf["vars"]),
        "note": ovmf.get("note"),
    }


# ---- VM creation helpers -------------------------------------------------------------------------

def _prepare_vm_dir(workspace: Path, name: str) -> Tuple[str, Path]:
    clean = validate_vm_name(name)
    vm_dir = workspace / "vms" / clean
    vm_toml = vm_dir / "vm.toml"
    if vm_toml.exists():
        raise SetupError(f"VM {clean!r} already exists: {vm_toml}")
    vm_dir.mkdir(parents=True, exist_ok=True)
    return clean, vm_dir


def ensure_debian_base(workspace: Path) -> Path:
    res_dir = workspace / "resources"
    res_dir.mkdir(parents=True, exist_ok=True)
    base = res_dir / DEBIAN_BASE_NAME
    if base.is_file():
        return base

    fd, part_name = tempfile.mkstemp(prefix=".debian-nocloud-", suffix=".tar.xz.part", dir=str(res_dir))
    os.close(fd)
    tar_part = Path(part_name)
    extract_dir = Path(tempfile.mkdtemp(prefix=".debian-unpack-", dir=str(res_dir)))
    try:
        print(f"==> Downloading {DEBIAN_URL}")
        _run(["curl", "-fL", "--progress-bar", "-o", str(tar_part), DEBIAN_URL])
        print("==> Extracting disk.raw into resources/")
        _run(["tar", "-xJf", str(tar_part), "-C", str(extract_dir), "disk.raw"])
        unpacked = extract_dir / "disk.raw"
        if not unpacked.is_file():
            raise SetupError("downloaded archive did not contain disk.raw")
        os.chmod(unpacked, 0o644)
        os.replace(unpacked, base)
    finally:
        tar_part.unlink(missing_ok=True)
        shutil.rmtree(extract_dir, ignore_errors=True)
    return base


def _clone_raw_disk(base: Path, dest: Path) -> bool:
    """APFS copy-on-write clone; falls back to shutil.copy2 on non-APFS volumes. Returns True if CoW cloned."""
    r = subprocess.run(["cp", "-c", str(base), str(dest)], capture_output=True, text=True)
    if r.returncode == 0 and dest.is_file():
        os.chmod(dest, 0o644)
        return True
    dest.unlink(missing_ok=True)
    shutil.copy2(base, dest)
    os.chmod(dest, 0o644)
    return False


def create_debian_vm(
    workspace: Path,
    name: str = "debian",
    *,
    ram: str = "4G",
    vcpus: int = 4,
    disk_size: str = "16G",
    ssh_port: Optional[int] = 2222,
) -> Path:
    if not boot_files.find_debugfs():
        raise SetupError("e2fsprogs debugfs not found; install it with: brew install e2fsprogs")
    target_bytes = parse_size(disk_size)
    parse_size(ram)
    if vcpus <= 0:
        raise SetupError(f"vcpus must be positive: {vcpus}")
    clean, vm_dir = _prepare_vm_dir(workspace, name)

    base = ensure_debian_base(workspace)
    base_bytes = base.stat().st_size
    if target_bytes < base_bytes:
        raise SetupError(
            f"--disk-size {disk_size} ({target_bytes} bytes) is smaller than the Debian base image "
            f"({base_bytes // (1024 ** 3)}G / {base_bytes} bytes)"
        )

    vm_disk = vm_dir / "disk.raw"
    try:
        cow = _clone_raw_disk(base, vm_disk)
        if not cow:
            print("Note: volume does not support APFS clones; copied disk.raw.")
        if target_bytes > base_bytes:
            os.truncate(vm_disk, target_bytes)
        root_opt = boot_files.extract_boot_files(vm_disk, vm_dir)
    except BaseException as exc:
        if isinstance(exc, SetupError):
            raise
        raise SetupError(f"failed to prepare Debian VM disk: {exc}") from exc

    lines = [
        f"# {clean}: Debian 13 (direct kernel boot). Relative paths resolve from this file's folder.",
        "",
        "[machine]",
        f'ram = {json.dumps(ram)}',
        f"vcpus = {vcpus}",
        "",
        "[serial]",
        "stdin = true                 # interactive terminal console (Ctrl-A x stops natemu)",
        "",
        "[boot.kernel]",
        'image = "vmlinuz"',
        'initrd = "initrd.img"',
        f'cmdline = {json.dumps(f"{root_opt} ro console=ttyS0 consoleblank=0")}',
        "",
        "[[disk]]",
        'id = "root"',
        'path = "disk.raw"',
    ]
    if ssh_port:
        lines.extend([
            "",
            "[[nic]]",
            'id = "net0"',
            f'forward = ["{ssh_port}:22"]',
        ])
    else:
        lines.extend(["", "[[nic]]", 'id = "net0"'])
    lines.extend(["", "[[rng]]", 'id = "rng0"', ""])

    vm_toml = vm_dir / "vm.toml"
    _atomic_write_text(vm_toml, "\n".join(lines))

    print(f"\nCreated Debian VM {clean!r} at {vm_dir}")
    print(f"Start it with:\n  {workspace / 'bin' / 'natemu-run'} {clean}")
    print("First boot runs Debian's interactive setup wizard (locale, timezone, root password).")
    if target_bytes > base_bytes:
        print(
            "Inside the guest, run once to grow the root partition to the new disk size:\n"
            "  apt update && apt install -y cloud-guest-utils && growpart /dev/vda 1 && resize2fs /dev/vda1"
        )
    return vm_toml


def create_iso_vm(
    workspace: Path,
    name: str,
    iso_path: str,
    *,
    ram: str = "4G",
    vcpus: int = 4,
    disk_size: str = "20G",
    uefi: Optional[str] = None,
    display: bool = True,
    ssh_port: Optional[int] = None,
) -> Path:
    parse_size(ram)
    target_bytes = parse_size(disk_size)
    if vcpus <= 0:
        raise SetupError(f"vcpus must be positive: {vcpus}")
    iso = Path(iso_path).expanduser().resolve()
    if not iso.is_file():
        raise SetupError(f"ISO file not found: {iso}")

    clean, vm_dir = _prepare_vm_dir(workspace, name)
    if display:
        sock = (vm_dir / "vm.sock").resolve()
        sock_len = len(str(sock).encode("utf-8"))
        if sock_len > MAX_SUN_PATH_BYTES:
            raise SetupError(
                f"control socket path is {sock_len} bytes (macOS limit is {MAX_SUN_PATH_BYTES}): {sock}\n"
                "Choose a shorter workspace path or VM name, or pass --no-display."
            )

    ovmf = stage_ovmf(workspace, find_ovmf(workspace, uefi))
    vm_disk = vm_dir / "disk.raw"
    with open(vm_disk, "wb") as f:
        f.truncate(target_bytes)

    lines = [
        f"# {clean}: UEFI ISO installation. Relative paths resolve from this file's folder.",
        "",
        "[machine]",
        f"ram = {json.dumps(ram)}",
        f"vcpus = {vcpus}",
        "",
        "[serial]",
        "stdin = true",
        "",
        "[boot.uefi]",
    ]
    if ovmf["kind"] == "image":
        lines.append(f'image = {json.dumps(ovmf["image"])}')
    else:
        lines.append(f'code = {json.dumps(ovmf["code"])}')
        lines.append(f'vars = {json.dumps(ovmf["vars"])}')
    lines.extend([
        'nvram = "nvram.bin"',
        "",
        "# Remove this ISO block once installation finishes so the VM boots from the target disk.",
        "[[disk]]",
        'id = "iso"',
        f"path = {json.dumps(str(iso))}",
        "readonly = true",
        "",
        "[[disk]]",
        'id = "root"',
        'path = "disk.raw"',
        "",
        "[[nic]]",
        'id = "net0"',
    ])
    if ssh_port:
        lines.append(f'forward = ["{ssh_port}:22"]')
    lines.extend(["", "[[rng]]", 'id = "rng0"'])
    if display:
        lines.extend([
            "",
            "[display]",
            'device = "bochs"',
            'width = 1024',
            'height = 768',
            "",
            "[control]",
            'socket = "vm.sock"',
        ])
    lines.append("")

    vm_toml = vm_dir / "vm.toml"
    _atomic_write_text(vm_toml, "\n".join(lines))

    print(f"\nCreated ISO VM {clean!r} at {vm_dir}")
    if ovmf.get("note"):
        print(f"Note: {ovmf['note']}")
    print(f"Start it with:\n  {workspace / 'bin' / 'natemu-run'} {clean}")
    print(
        "During installation: install the bootloader onto the target disk (not the read-only ISO),\n"
        "then remove the [[disk]] id = \"iso\" block from vm.toml when finished."
    )
    return vm_toml


def create_template_vm(workspace: Path, name: str = "my-vm") -> Path:
    clean, vm_dir = _prepare_vm_dir(workspace, name)
    template = f"""# {clean}: starter natemu VM configuration. Relative paths resolve from this file's folder.
# See docs/guide/configuration.md for every option.

[machine]
ram = "4G"
vcpus = 4

[serial]
stdin = true                 # terminal is COM1; Ctrl-A x stops natemu

# Direct Linux kernel boot (uncomment and point to your kernel, initrd, and disk):
[boot.kernel]
image = "vmlinuz"
initrd = "initrd.img"
cmdline = "root=/dev/vda1 ro console=ttyS0 consoleblank=0"

# Or boot through UEFI (comment out [boot.kernel] above and uncomment below):
# [boot.uefi]
# image = "../../resources/OVMF.fd"
# nvram = "nvram.bin"

[[disk]]
id = "root"
path = "disk.raw"

[[nic]]
id = "net0"
forward = ["2222:22"]

[[rng]]
id = "rng0"

# Optional graphical display (natemu-run opens natemu-viewer automatically):
# [display]
# device = "bochs"
# [control]
# socket = "vm.sock"
"""
    vm_toml = vm_dir / "vm.toml"
    _atomic_write_text(vm_toml, template)
    print(f"\nCreated template VM config at {vm_toml}")
    print(f"Edit {vm_toml}, then run:\n  {workspace / 'bin' / 'natemu-run'} {clean}")
    return vm_toml
