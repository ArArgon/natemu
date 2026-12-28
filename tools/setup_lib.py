"""Core workspace, build, update, and VM creation helpers for tools/workspace (Python 3.9+, stdlib only)."""
from __future__ import annotations

import atexit
import contextlib
import filecmp
import hashlib
import json
import os
from pathlib import Path
import plistlib
import re
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import textwrap
from typing import Any, Callable, Dict, Iterator, List, NamedTuple, Optional, Sequence, Tuple, Union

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
DISPLAY_DEVICES = ("none", "virtio-gpu", "bochs")
AUDIO_DEVICES = ("none", "hda")
DISK_BUSES_KERNEL = ("virtio", "mmio", "sata")
DISK_BUSES_UEFI = ("virtio", "sata")
DISK_FORMATS = ("qcow2", "raw")
DISK_IMPORT_MODES = ("use", "overlay", "copy")
COMPRESSIONS = ("none", "zstd", "zlib")     # of a copied disk
ISO_MEDIA_KINDS = ("cdrom", "disk")
FP_MODES = ("fast", "accurate")
_FORWARD_RE = re.compile(r"^(?:(tcp|udp):)?([0-9]+):([0-9]+)$")

NO_ROUTE = "none"

# What `config` asks and sets, kept in workspace.toml: [graphics] enabled is "graphics.enabled". Each with its value when the file has none,
# which also says what kind of value it is, and what it is for.
SETTINGS: Dict[str, Tuple[Any, str]] = {
    "graphics.enabled": (False, "3D graphics: guests draw on the Mac's GPU"),
    "graphics.windows": ([], "what draws Direct3D for Windows guests, one or more: dxmt, d3dmetal, venera; empty for none"),
    "graphics.unsupported_toolkit": ("", "the version of Apple's toolkit that you use at your own risk, such as 4.0 beta 4"),
    "windows.enabled": (False, "Windows guests: check for what they need"),
    "files.apple_toolkit": ("", "Apple's Game Porting Toolkit: its disk image as downloaded, or a D3DMetal.framework folder"),
    "files.virtio_iso": ("", "virtio-win.iso, the drivers for Windows guests"),
    "files.microsoft_wdk": ("", "Microsoft's package Microsoft.Windows.WDK.x64, a .nupkg file"),
    "files.microsoft_sdk": ("", "Microsoft's package Microsoft.Windows.SDK.CPP, a .nupkg file"),
    "files.venera": ("", "Venera's released installer, an .exe file"),
}
# The workspace's own copies of the files that those settings name (take_in), so that the downloads can go.
SUPPLIED = "resources/supplied"
KEPT = {"files.apple_toolkit": "D3DMetal.framework", "files.virtio_iso": "virtio-win.iso",
        "files.microsoft_wdk": "Microsoft.Windows.WDK.x64.nupkg", "files.microsoft_sdk": "Microsoft.Windows.SDK.CPP.nupkg",
        "files.venera": "venera-setup.exe"}


class Route(NamedTuple):
    """A way to draw Direct3D for Windows guests, as the pages show it."""
    title: str
    direct3d: str
    you_supply: str
    offered: bool     # the one place that turns a route on in the pages and the settings, once its parts can be built


ROUTES = {
    "dxmt": Route("DXMT", "10 and 11. Direct3D 9 programs stop working in that Windows, even without 3D", "Microsoft's two packages", True),
    "d3dmetal": Route("D3DMetal", "10, 11 and 12. 9 works but is slow", "Microsoft's two packages, Apple's toolkit 3.0, Rosetta", True),
    "venera": Route("Venera", "9, 10, 11 and 12, in Windows 10 only", "Microsoft's two packages, Venera's installer", True),
}
TRUST_NOTE = ("Use Direct3D only with a Windows and programs you trust: a hostile program could take over the program that draws on this Mac, "
              "which runs as you.")
ROUTES_NOTE = ("3D in Windows is experimental. Its driver is not signed by Microsoft, so Windows has to run in test-signing "
               "mode, which lowers the security of that Windows. " + TRUST_NOTE)


class Part(NamedTuple):
    """Something `build` makes for the settings and makes again when what it is made from has changed."""
    title: str
    path: str       # under lib/
    groups: Tuple[str, ...]     # what it needs, as groups of the check


PARTS = {
    "renderer": Part("3D graphics", "renderer", ("graphics",)),
    "dxmt": Part("Direct3D with DXMT", "renderer/neptune/dxmt", ("dxmt",)),
    "d3dmetal": Part("Direct3D with D3DMetal", "renderer/neptune/d3dmetal", ("d3dmetal",)),
    "driver": Part("3D driver disc for Windows", "windows/natemu-neptune.iso", ("driver",)),
    "venera": Part("Venera's 3D driver disc for Windows", "windows/natemu-venera.iso", ("driver", "venera")),
}
DISCS = ("driver", "venera")     # the parts that are discs. Windows has the driver of one: Neptune's, or Venera's, which draws through Venus


def disc_of(route: str) -> str:
    """The disc with the driver that Windows needs for this route."""
    return "venera" if route == "venera" else "driver"


# Run by the test framework's Python, which has the renderer's recipe and the one list of what each part is made from.
FRAMEWORK = """
import pathlib, sys
from testkit import artifacts, prepare, resources
what, kind, *toolkit = sys.argv[1:]
try:
    if what == 'build': print(artifacts.resolve(kind)[0])
    else: print(artifacts.renderer_key(kind) if kind.startswith('renderer') else artifacts.windows_3d_key(kind, *map(pathlib.Path, toolkit)))
except (prepare.BuildFailure, resources.Unpreparable) as e: sys.exit(str(e))
"""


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


_STRING = r'"(?:[^"\\]|\\.)*"|\'[^\']*\''
_ESCAPES = {"b": "\b", "t": "\t", "n": "\n", "f": "\f", "r": "\r", '"': '"', "\\": "\\"}


def _parse_scalar_or_list(raw: str) -> Any:
    val = raw.strip()
    if val in ("true", "false"):
        return val == "true"
    if re.fullmatch(_STRING, val):
        if val[0] == "'":
            return val[1:-1]
        return re.sub(r"\\(?:u([0-9A-Fa-f]{4})|U([0-9A-Fa-f]{8})|(.))",
                      lambda m: _ESCAPES[m[3]] if m[3] else chr(int(m[1] or m[2], 16)), val[1:-1])
    if re.fullmatch(r"[+-]?\d+", val):
        return int(val)
    if val.startswith("[") and val.endswith("]"):
        item = rf"(?:{_STRING}|[^,\"'])+"
        items = re.findall(item, val[1:-1])
        if re.sub(item, "", val[1:-1]).strip(","):
            raise ValueError(val)
        return [_parse_scalar_or_list(item) for item in items if item.strip()]
    raise ValueError(val)


def _keys(dotted: str) -> List[str]:
    keys = [k.strip() for k in dotted.split(".")]
    if not all(re.fullmatch(r"[A-Za-z0-9_-]+", k) for k in keys):
        raise ValueError(dotted)
    return keys


def load_toml(text: str) -> Dict[str, Any]:
    if sys.version_info >= (3, 11):
        import tomllib
        return tomllib.loads(text)
    root: Dict[str, Any] = {}
    header: List[str] = []
    seen, opened = set(), set()     # full names: the tables and keys set, and the tables that headers name

    def table(keys: List[str]) -> Dict[str, Any]:
        cur = root
        for key in keys:
            cur = cur.setdefault(key, {})
            if not isinstance(cur, dict):
                raise ValueError(key)
        return cur

    for n, raw_line in enumerate(text.split("\n"), 1):
        line = _strip_comment(raw_line).strip()
        if not line:
            continue
        try:
            if line.startswith("[") and line.endswith("]"):
                header = _keys(line[1:-1])
                full = tuple(header)
                table(header)
                opened.update(full[:i] for i in range(1, len(full) + 1))
            else:
                k, _, v = line.partition("=")
                *parents, name = _keys(k)
                full = (*header, *parents, name)
                made = {full[:i] for i in range(len(header) + 1, len(full))}     # a.b = 1 makes a, which then has no [a]
                if made & opened or name in table(header + parents):
                    raise ValueError(k)
                table(header + parents)[name] = _parse_scalar_or_list(v)
                seen |= made
            if full in seen:
                raise ValueError(line)
            seen.add(full)
        except (ValueError, KeyError):     # never guess: the file is changed by what this says
            raise ValueError(f"line {n}: {line}: Python before 3.11 reads only simple settings here") from None
    return root


def _load_file(path: Path) -> Dict[str, Any]:
    """The file's settings; none when there is no file."""
    try:
        return load_toml(path.read_text(encoding="utf-8")) if path.is_file() else {}
    except ValueError as exc:
        raise SetupError(f"{path}: {exc}") from None


def format_toml_value(value: Any) -> str:
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, int):
        return str(value)
    if isinstance(value, str):
        return json.dumps(value, ensure_ascii=False)
    if isinstance(value, list):
        return "[" + ", ".join(format_toml_value(v) for v in value) + "]"
    raise SetupError(f"unsupported TOML value: {value!r}")


def edited_toml(path: Path, changes: Dict[str, Any]) -> str:
    """The file's text with each "table.key" set, or taken out for None. Every other line stays as it is, comments too."""
    want = _load_file(path)
    lines = path.read_text(encoding="utf-8").rstrip("\n").split("\n") if path.is_file() else []
    lines = [] if lines == [""] else lines
    for dotted, value in changes.items():
        table, name = dotted.split(".")
        if value is not None:
            want[table] = {**(want[table] if isinstance(want.get(table), dict) else {}), name: value}
        elif isinstance(want.get(table), dict):
            want[table].pop(name, None)
        header, end, found = None, 0, None     # the table's line, the line after its last key, the key's line
        current = ""
        for n, line in enumerate(lines):
            code = _strip_comment(line).strip()
            head = re.fullmatch(r"\[\s*([^=]*?)\s*\]", code)
            if head:
                current = head[1]
                if current == table:
                    header, end = n, n + 1
                continue
            key = "".join(code.partition("=")[0].split())
            if current == table and code:
                end = n + 1
            if key == (name if current == table else dotted if not current else None):
                found = n
        if found is not None and value is None:
            del lines[found]
        elif found is not None:
            code = _strip_comment(lines[found])
            lines[found] = f"{code.partition('=')[0].rstrip()} = {format_toml_value(value)}{code[len(code.rstrip()):]}{lines[found][len(code):]}"
        elif value is not None:
            new = f"{name} = {format_toml_value(value)}"
            if header is not None:
                lines.insert(end, new)
            else:
                lines += [*([""] if lines else []), f"[{table}]", new]
    text = "\n".join(lines) + "\n"
    try:
        safe = load_toml(text) == want
    except ValueError:
        safe = False
    if not safe:     # a form the lines above do not know, such as graphics = { enabled = true }
        raise SetupError(f"{path}: cannot change {', '.join(changes)} without harm to the rest of the file. "
                         "Write each setting on a line of its own under its [table], then run this again.")
    return text


def _atomic_write_text(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(prefix=f".{path.name}.", dir=str(path.parent))
    tmp = Path(tmp_name)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            f.write(text)
        if path.exists():
            shutil.copymode(path, tmp)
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


def normalize_display(value: Any, *, default: str = "none") -> str:
    if value is None:
        return default
    if isinstance(value, bool):
        return "virtio-gpu" if value else "none"
    text = str(value).strip().lower()
    if text not in DISPLAY_DEVICES:
        raise SetupError(f"invalid display device {value!r}; expected one of: {', '.join(DISPLAY_DEVICES)}")
    return text


def normalize_audio(value: Any, *, default: str = "none") -> str:
    if value is None:
        return default
    if isinstance(value, bool):
        return "hda" if value else "none"
    text = str(value).strip().lower()
    if text not in AUDIO_DEVICES:
        raise SetupError(f"invalid audio device {value!r}; expected one of: {', '.join(AUDIO_DEVICES)}")
    return text


def normalize_disk_bus(value: Optional[str], *, uefi: bool) -> str:
    text = (value or "virtio").strip().lower()
    if text in ("virtio-pci", "pci"):
        text = "virtio"
    elif text == "virtio-mmio":
        text = "mmio"
    if uefi and text == "mmio":
        raise SetupError(
            "UEFI boots do not support virtio-mmio (OVMF discovers PCI devices only); choose 'virtio' or 'sata'."
        )
    allowed = DISK_BUSES_UEFI if uefi else DISK_BUSES_KERNEL
    if text not in allowed:
        raise SetupError(f"invalid disk bus {value!r}; expected one of: {', '.join(allowed)}")
    return text


def normalize_disk_format(value: Optional[str], *, default: str) -> str:
    text = (value or default).strip().lower()
    if text not in DISK_FORMATS:
        raise SetupError(f"invalid disk format {value!r}; expected one of: {', '.join(DISK_FORMATS)}")
    return text


def normalize_iso_media(value: Optional[str]) -> str:
    text = (value or "cdrom").strip().lower()
    if text not in ISO_MEDIA_KINDS:
        raise SetupError(f"invalid ISO media {value!r}; expected one of: {', '.join(ISO_MEDIA_KINDS)}")
    return text


def normalize_fp(value: Optional[str]) -> str:
    text = (value or "fast").strip().lower()
    if text not in FP_MODES:
        raise SetupError(f"invalid floating-point mode {value!r}; expected one of: {', '.join(FP_MODES)}")
    return text


def normalize_disk_import_mode(value: Optional[str]) -> str:
    text = (value or "use").strip().lower()
    if text not in DISK_IMPORT_MODES:
        raise SetupError(f"invalid disk mode {value!r}; expected one of: {', '.join(DISK_IMPORT_MODES)}")
    return text


def parse_forwards(
    forwards: Optional[Sequence[str]] = None,
    *,
    ssh_port: Optional[int] = None,
) -> List[str]:
    items: List[str] = []
    if ssh_port is not None:
        if not (1 <= int(ssh_port) <= 65535):
            raise SetupError(f"invalid SSH port: {ssh_port!r} (expected 1-65535)")
        items.append(f"{int(ssh_port)}:22")
    if forwards:
        for entry in forwards:
            for part in str(entry).split(","):
                spec = part.strip()
                if not spec:
                    continue
                if spec.isdigit():
                    port = int(spec)
                    if not (1 <= port <= 65535):
                        raise SetupError(f"invalid port forward {spec!r}: port must be 1-65535")
                    spec = f"{port}:22"
                else:
                    m = _FORWARD_RE.fullmatch(spec)
                    if not m:
                        raise SetupError(
                            f"invalid port forward {spec!r}; expected [tcp|udp:]HOST_PORT:GUEST_PORT (e.g. 2222:22)"
                        )
                    hp, gp = int(m.group(2)), int(m.group(3))
                    if not (1 <= hp <= 65535 and 1 <= gp <= 65535):
                        raise SetupError(f"invalid port forward {spec!r}: ports must be 1-65535")
                if spec not in items:
                    items.append(spec)
    return items


def find_qemu_img() -> Optional[str]:
    return shutil.which("qemu-img")


def create_qcow2_image(
    path: Path,
    size: int,
    *,
    backing: Optional[str] = None,
    backing_format: Optional[str] = None,
) -> None:
    """Create a thin-provisioned qcow2 v3 image (compat=1.1, 64 KiB clusters) via qemu-img."""
    if size <= 0 or size % 512 != 0:
        raise SetupError(f"qcow2 virtual size must be a positive multiple of 512 bytes: {size}")
    qemu_img = find_qemu_img()
    if not qemu_img:
        raise SetupError(
            "Creating a qcow2 image requires qemu-img (brew install qemu), "
            "or choose raw disk format (--disk-format raw)."
        )
    path.parent.mkdir(parents=True, exist_ok=True)
    cmd = [qemu_img, "create", "-q", "-f", "qcow2", "-o", "compat=1.1,cluster_size=65536"]
    if backing is not None:
        cmd.extend(["-b", backing])
        if backing_format is not None:
            cmd.extend(["-F", backing_format])
    cmd.extend([str(path), str(size)])
    _run(cmd)
    os.chmod(path, 0o644)


def compress_disk(src: Path, dst: Path, kind: str) -> None:
    """A compressed qcow2 copy of a disk in any format qemu-img reads. natemu reads such an image, and stores what the guest writes uncompressed."""
    qemu_img = find_qemu_img()
    if not qemu_img:
        raise SetupError("A compressed copy needs qemu-img: brew install qemu")
    print(f"Copying and compressing {src} ({kind}) ...", flush=True)
    try:
        _run([qemu_img, "convert", "-p", "-c", "-W", "-m", "8", "-O", "qcow2", "-o", f"compat=1.1,cluster_size=65536,compression_type={kind}", str(src), str(dst)])
    except BaseException:     # Ctrl-C too: half a disk is of no use
        dst.unlink(missing_ok=True)
        raise
    os.chmod(dst, 0o644)
    print(f"{dst.name}: {dst.stat().st_blocks * 512 / 1e9:.1f} GB on this Mac, from {src.stat().st_blocks * 512 / 1e9:.1f} GB")


# ---- Workspace config & manifest -----------------------------------------------------------------

def repo_config_path(repo: Path) -> Path:
    return repo / ".natemu" / "config.toml"


def read_saved_workspace(repo: Path) -> Optional[Path]:
    data = _load_file(repo_config_path(repo))
    ws = data.get("build", {}).get("workspace") if isinstance(data.get("build"), dict) else None
    if not ws:
        return None
    return Path(str(ws)).expanduser()


def save_workspace(repo: Path, workspace: Path) -> None:
    cfg = repo_config_path(repo)
    _atomic_write_text(cfg, edited_toml(cfg, {"build.workspace": str(workspace)}))


def resolve_workspace(
    repo: Path,
    cli_workspace: Optional[str] = None,
    *,
    allow_repo_fallback: bool = False,
) -> Tuple[Path, str]:
    if cli_workspace:
        return Path(cli_workspace).expanduser().resolve(), "from --path"
    saved = read_saved_workspace(repo)
    if saved is not None:
        if not saved.is_dir():
            raise SetupError(
                f"The remembered workspace is not there: {saved}\n"
                f"Make it again with: tools/workspace init {shlex.quote(str(saved))}\n"
                "or switch to another with: tools/workspace path DIR"
            )
        return saved.resolve(), "from .natemu/config.toml"
    if allow_repo_fallback:
        return (repo / "build").resolve(), "repo build/ (no workspace configured)"
    raise SetupError(
        "No workspace configured. Run 'tools/workspace init PATH' or pass --path PATH."
    )


def new_workspace_folder(text: str) -> Path:
    """The full path of the folder a user names for a workspace; SetupError when natemu cannot make or fill it."""
    if not text.strip():
        raise SetupError("Give a folder for the workspace, such as ~/natemu-workspace.")
    ws = Path(user_file("", text))
    there = next(p for p in (ws, *ws.parents) if p.exists())
    if not there.is_dir() or not os.access(there, os.W_OK):
        raise SetupError(f"natemu cannot use {ws}: {there} is {'not writable for you' if there.is_dir() else 'a file'}. Choose another folder.")
    return ws


def init_workspace(repo: Path, workspace: Path) -> Path:
    ws = new_workspace_folder(shlex.quote(str(workspace)))
    for sub in WORKSPACE_SUBDIRS:
        (ws / sub).mkdir(parents=True, exist_ok=True)
    manifest = ws / "workspace.toml"
    if not manifest.is_file():
        _atomic_write_text(manifest, edited_toml(manifest, {"workspace.version": 1}))
    save_workspace(repo, ws)
    return ws


def require_workspace(ws: Path) -> Path:
    if not (ws / "workspace.toml").is_file():
        raise SetupError(f"{ws} is not a workspace. Make one there with: tools/workspace init {shlex.quote(str(ws))}")
    return ws


def switch_workspace(repo: Path, folder: str) -> Path:
    ws = require_workspace(Path(folder).expanduser().resolve())
    save_workspace(repo, ws)
    return ws


def command(repo: Path, workspace: Path, rest: str) -> str:
    """The command line that does `rest` for this workspace: with --path unless it is the remembered one."""
    saved = read_saved_workspace(repo)
    path = "" if saved and saved.resolve() == workspace.resolve() else f"--path {shlex.quote(str(workspace))} "
    return f"tools/workspace {path}{rest}"


def _for_workspace(workspace: Optional[Path], items: List[check_setup.CheckItem]) -> List[check_setup.CheckItem]:
    """The items, with the commands in their hints as `command` writes them for this workspace."""
    for item in items:
        if workspace and item.hint:
            item.hint = item.hint.replace("tools/workspace ", command(REPO, workspace, ""))
    return items


def _checked(key: str, value: Any) -> Any:
    """The setting's value, or an error that says what it can be."""
    default = SETTINGS[key][0]
    if isinstance(default, bool) and not isinstance(value, bool):
        raise SetupError(f"{key} is true or false: {key}=true")
    if isinstance(default, str) and not isinstance(value, str):
        raise SetupError(f"{key} is a text in quotes, not {value!r}")
    if isinstance(default, list):
        offered = [name for name, route in ROUTES.items() if route.offered]
        if not isinstance(value, list) or any(v not in offered for v in value):
            later = "".join(f"; {v} cannot be built yet" for v in value if v in ROUTES and v not in offered) if isinstance(value, list) else ""
            raise SetupError(f"{key} is a list of {', '.join(offered)}{later}: {key}={','.join(offered)}")
        return [name for name in offered if name in value]
    return value


def read_settings(workspace: Path) -> Dict[str, Any]:
    """Every setting of SETTINGS. A workspace from before there were settings has 3D on if it has a 3D renderer."""
    manifest = workspace / "workspace.toml"
    data, out = _load_file(manifest), {}
    for key, (default, _) in SETTINGS.items():
        table, name = key.split(".")
        if not isinstance(data.get(table, {}), dict):
            raise SetupError(f"{manifest}: {table} is a table: [{table}], then {name} = ...")
        try:
            out[key] = _checked(key, data.get(table, {}).get(name, default))
        except SetupError as exc:
            raise SetupError(f"{manifest}: {exc}") from None
        if key == "graphics.enabled" and name not in data.get(table, {}):
            out[key] = (workspace / "lib" / "renderer").is_dir()
        if key.startswith("files.") and out[key]:
            out[key] = str(workspace.resolve() / out[key])
    built = workspace.resolve() / "lib" / PARTS["d3dmetal"].path / "D3DMetal.framework"     # in a workspace from before take_in, the only copy
    if not os.path.exists(out["files.apple_toolkit"]) and built.is_dir() and not (workspace / SUPPLIED / built.name).exists():
        out["files.apple_toolkit"] = str(built)
    return out


def user_file(key: str, text: str) -> str:
    """The full path of a file or folder the user names, or "" for none."""
    if not text.strip():
        return ""
    path = Path(text.strip()).expanduser().resolve()
    if not path.exists():     # dragged into the terminal, or copied from one: a\\ b or 'a b'
        try:
            pieces = shlex.split(text)
        except ValueError:     # one quote so far
            pieces = []
        if len(pieces) == 1:
            path = Path(pieces[0]).expanduser().resolve()
    inside = path / "D3DMetal.framework"     # the folder that holds it, as Apple's disk image shows it
    return str(inside if key == "files.apple_toolkit" and os.path.isdir(inside) else path)


def parse_settings(texts: Sequence[str]) -> Dict[str, Any]:
    """The settings of KEY=VALUE arguments. A route for Direct3D also turns on what it needs, unless that is given too."""
    out: Dict[str, Any] = {}
    for text in texts:
        key, eq, value = (part.strip() for part in text.partition("="))
        if key not in SETTINGS:
            raise SetupError(f"no setting {key!r}; there is: {', '.join(SETTINGS)}")
        default = SETTINGS[key][0]
        if not eq:
            raise SetupError(f"give {key} a value: {key}=VALUE")
        if isinstance(default, bool):
            out[key] = _checked(key, {"true": True, "false": False}.get(value))
        elif isinstance(default, list):
            out[key] = _checked(key, [v for v in re.split(r"[\s,\[\]\"']+", value) if v])
        else:
            out[key] = user_file(key, value) if key.startswith("files.") else value
    if out.get("graphics.windows"):
        out = {"graphics.enabled": True, "windows.enabled": True, **out}
    return out


def write_settings(workspace: Path, settings: Dict[str, Any]) -> Dict[str, Any]:
    """Save these, and return those that changed. The file gets no line for a setting that was never given; an empty text takes its line out."""
    manifest = workspace / "workspace.toml"
    before, data = read_settings(workspace), _load_file(manifest)
    given = lambda key: key.split(".")[1] in data.get(key.split(".")[0], {})
    inside = f"{workspace.resolve()}/"     # a file in the workspace is named from there, so that the folder can move
    lines = {k: None if v == "" else v[len(inside):] if k.startswith("files.") and v.startswith(inside) else v for k, v in settings.items() if given(k) or v != SETTINGS[k][0] or v != before[k]}
    _atomic_write_text(manifest, edited_toml(manifest, lines))
    return {k: v for k, v in settings.items() if v != before[k]}


def direct3d_routes(settings: Dict[str, Any]) -> List[str]:
    """The routes the settings ask for: none without 3D or without Windows."""
    return settings["graphics.windows"] if settings["graphics.enabled"] and settings["windows.enabled"] else []


def first_route(settings: Dict[str, Any], system: str) -> str:
    """What a new Windows VM draws Direct3D with. Venera's driver is for Windows 10."""
    return next((r for r in direct3d_routes(settings) if r != "venera" or system != "windows7"), NO_ROUTE)


def _manifest_with(workspace: Path, *, profile: str, commit: str) -> str:
    return edited_toml(workspace / "workspace.toml", {
        "workspace.version": 1, "workspace.repo": None,     # keep the workspace independent of any checkout
        "build.profile": profile, "build.commit": commit,
    })


def write_workspace_manifest(workspace: Path, *, profile: str, commit: str) -> None:
    _atomic_write_text(workspace / "workspace.toml", _manifest_with(workspace, profile=profile, commit=commit))


# ---- Build & update ------------------------------------------------------------------------------

def in_terminal() -> bool:
    return sys.stdin.isatty() and sys.stdout.isatty()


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


def check_windows(repo: Path, settings: Dict[str, Any]) -> List[check_setup.CheckItem]:
    """What these settings need for Windows guests."""
    if not settings["windows.enabled"]:
        return []
    pins = _load_file(repo / "tools" / "windows-driver" / "pins.toml")
    return check_setup.check_windows(settings, pins, direct3d_routes(settings), check_setup.macos_version())


def check_files(repo: Path, settings: Dict[str, Any]) -> List[check_setup.CheckItem]:
    """Every file that the settings name, also one that nothing they turn on needs."""
    everything = {**settings, "graphics.enabled": True, "windows.enabled": True, "graphics.windows": list(ROUTES)}
    return [i for i in check_windows(repo, everything) if i.setting and settings[i.setting]]


def check(repo: Path, workspace: Optional[Path], settings: Optional[Dict[str, Any]] = None, *, tests: bool = False) -> check_setup.CheckResult:
    """What this Mac has and lacks for the workspace's settings, with those of `settings` instead of its own."""
    wanted = read_settings(workspace) if workspace else {key: default for key, (default, _) in SETTINGS.items()}
    wanted.update(settings or {})
    res = check_setup.check_all(tests, graphics=wanted["graphics.enabled"], container=_builds_linux_here(repo))
    res.items += _for_workspace(workspace, check_windows(repo, wanted))
    for name in chosen_parts(wanted) if workspace else []:
        lacking = [i for i in _missing_for(res, name) if not (i.always or i.confirm)]
        if lacking and not any(i.label.startswith("python3") for i in lacking) and part_is_current(repo, workspace, name):
            for item in lacking:
                item.ok, item.detail = True, f"not needed now: {PARTS[name].title} is built and up to date"
    firmware = check_setup.CheckItem("UEFI firmware", True, "not found; only VMs that start through UEFI need it, such as one installed from an ISO",
                                     group="vms", brew_pkg="qemu", warn=True)
    try:
        found = find_ovmf(workspace or repo / "build")
        firmware.detail, firmware.brew_pkg, firmware.warn = str(found.get("image") or found.get("code")), None, False
        if found["note"]:
            firmware.warn = True
            firmware.detail += ": works, but its timed waits take about 42 times as long, so press Enter at its menus"
            firmware.hint = "One without that: docs/guide/uefi-and-installers.md"
    except SetupError:
        pass
    res.items.append(firmware)
    return res


# ---- The files the user gives, into the workspace ------------------------------------------------

Ask = Callable[[str], Optional[bool]]     # a question whose answer is no unless the user says yes; None when nobody can answer


class Refused(SetupError):
    """A toolkit that is not used, however often it is tried: it is the wrong one."""


class Declined(Refused):
    """The user said no to a licence, or to a version that natemu does not support."""


def take_in(repo: Path, workspace: Path, ask: Ask) -> None:
    """Copy the files that the settings name into the workspace and name the copies there. It comes before a build, because Apple's disk image has
    questions for the user. A file that is not there or not the right one is left to the check, which says so."""
    settings = read_settings(workspace)
    for item in _for_workspace(workspace, check_files(repo, settings)):
        key, given, kept = item.setting, Path(settings[item.setting]), workspace.resolve() / SUPPLIED / KEPT[item.setting]
        if not (item.ok or item.image or item.confirm):
            continue
        if item.image and not in_terminal():
            print(check_setup.text(item.lines()))
            continue
        try:
            if key == "files.apple_toolkit":
                done = _take_toolkit(workspace, given, kept, ask)
            else:
                done = given == kept or _take_file(given, kept)
        except Refused as exc:
            write_settings(workspace, {key: str(kept) if kept.exists() else ""})
            has = read_settings(workspace)[key]     # with the one that a workspace from before take_in was built with
            again, file = ("be asked again", shlex.quote(str(given))) if isinstance(exc, Declined) else ("give another file", "PATH")
            print(f"{exc} This toolkit is not used." + (" The one that the workspace has stays." if has else " Direct3D with D3DMetal is left out, and the rest goes on.")
                  + f"\nTo {again}: {command(repo, workspace, f'config {key}={file}')}")
            continue
        except (SetupError, OSError) as exc:
            print(f"{given} could not be copied into the workspace: {exc}")
            continue
        if done and given != kept:
            write_settings(workspace, {key: str(kept)})
            users = [str(f) for f in sorted((workspace / "vms").glob("*/vm.toml")) if json.dumps(str(given)) in f.read_text(encoding="utf-8", errors="replace")]
            print(f"The workspace has its own copy now: {kept}")
            if users:
                print("\n  ".join([f"These VMs still use {given}. Keep it, or write the new path in:", *users]))
            elif workspace.resolve() not in given.parents:
                print(f"natemu does not need {given} any more.")


def _take_file(given: Path, kept: Path) -> bool:
    if not (kept.is_file() and filecmp.cmp(given, kept)):
        kept.parent.mkdir(parents=True, exist_ok=True)
        new = kept.with_name(f".{kept.name}.new")     # a copy that was stopped is never taken for a good one
        new.unlink(missing_ok=True)
        try:
            _clone_raw_disk(given, new)
            os.replace(new, kept)
        finally:
            new.unlink(missing_ok=True)
    return True


def _take_toolkit(workspace: Path, given: Path, kept: Path, ask: Ask) -> bool:
    """D3DMetal.framework alone, from Apple's disk image or a folder. False when a question has nobody to answer it."""
    note = kept.with_name(f"{kept.name}.from")     # which disk image it came from, so that the same one is not opened again
    image = _sha256(given)
    look = lambda folder, name="": check_setup.toolkit_item(str(folder), read_settings(workspace)["graphics.unsupported_toolkit"], name)
    if image and note.is_file() and note.read_text(encoding="utf-8") == image and look(kept).ok:
        return True
    with _toolkit_in(given, ask) if image else contextlib.nullcontext(given) as framework:
        item = look(framework, str(given))
        if item.confirm:
            yes = ask(f"{item.detail} Proceed at your own risk?")
            if yes is None:
                print(check_setup.text(_for_workspace(workspace, [item])[0].lines()))
                return False
            if not yes:
                raise Declined(f"You chose not to go on with {item.confirm}.")
            write_settings(workspace, {"graphics.unsupported_toolkit": item.confirm})
        elif not item.ok:
            raise Refused(f"{item.detail}.")
        if framework == kept:
            return True
        kept.parent.mkdir(parents=True, exist_ok=True)
        new, old = kept.with_name(f".{kept.name}.new"), kept.with_name(f".{kept.name}.old")
        try:
            for left in (new, old):
                shutil.rmtree(left, ignore_errors=True)
            _run(["ditto", str(framework), str(new)])
            if not look(new).ok:     # ditto says that the disk is full, and still ends with 0
                raise SetupError("the copy is not whole. Is the disk full?")
            note.unlink(missing_ok=True)
            if kept.exists():
                kept.rename(old)
            new.rename(kept)
            if image:
                _atomic_write_text(note, image)
        finally:
            if old.exists() and not kept.exists():
                old.rename(kept)     # stopped between the two renames
            for left in (new, old):
                shutil.rmtree(left, ignore_errors=True)
    return True


@contextlib.contextmanager
def _toolkit_in(image: Path, ask: Ask, nested: bool = True) -> Iterator[Path]:
    """D3DMetal.framework in Apple's disk image, or in the image inside that one, for as long as the images are open."""
    with _opened(image, ask) as folder:
        found = next((Path(top, name) for top, names, _ in os.walk(folder) for name in names if name == "D3DMetal.framework"), None)
        inner = sorted(folder.glob("*.dmg"), key=lambda p: (not p.name.startswith("Evaluation environment"), p.name)) if nested else []
        if found:
            yield found
        elif inner:
            with _toolkit_in(inner[0], ask, nested=False) as framework:
                yield framework
        else:
            raise Refused(f"There is no D3DMetal.framework in {image.name}.")


def _where_open(image: Path) -> Optional[Tuple[str, str]]:
    """The device and the folder of a disk image that is open; the folder is "" when it shows none."""
    r = subprocess.run(["hdiutil", "info", "-plist"], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
    for one in plistlib.loads(r.stdout)["images"] if r.returncode == 0 else []:
        if os.path.realpath(one.get("image-path", "")) == os.path.realpath(image) and one.get("system-entities"):
            return min((e["dev-entry"] for e in one["system-entities"]), key=lambda d: (len(d), d)), next((e["mount-point"] for e in one["system-entities"] if e.get("mount-point")), "")
    return None


@contextlib.contextmanager
def _opened(image: Path, ask: Ask) -> Iterator[Path]:
    """What is in a disk image, as a folder: read-only, not shown in the Finder, and closed at the end whatever happens. One that the user has open is used
    as it is and stays open; its licence is asked about all the same, because hdiutil may have opened it without a word."""
    licence = _agree(image, ask)
    there = _where_open(image)
    if there and there[1]:
        yield Path(there[1])
        return
    print(f"Opening {image.name} ...", flush=True)
    folder = Path(tempfile.mkdtemp(prefix="natemu-image-")).resolve()

    def close() -> None:
        before = {s: signal.signal(s, signal.SIG_IGN) for s in (signal.SIGINT, signal.SIGHUP, signal.SIGTERM)}     # a second one must not leave it open
        try:
            left = _where_open(image)
            if left and subprocess.run(["hdiutil", "detach", left[0]], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode:
                subprocess.run(["hdiutil", "detach", "-force", left[0]], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            with contextlib.suppress(OSError):
                folder.rmdir()
        finally:
            for s, handler in before.items():
                signal.signal(s, handler)
    atexit.register(close)     # a signal that comes while the `with` ends can skip the `finally` below
    try:
        # With a licence hdiutil gets the terminal, because it may ask as well. (No checksums: what counts is Apple's signature on the framework.)
        r = subprocess.run(["hdiutil", "attach", str(image), "-readonly", "-nobrowse", "-noautoopen", "-noverify", "-mountpoint", str(folder)],
                           stdin=None if licence else subprocess.DEVNULL, stdout=None if licence else subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
        if "attach canceled" in r.stderr:
            raise Declined(f"You did not agree to the licence of {image.name}.")
        if r.returncode or not os.path.ismount(folder):
            raise SetupError(f"{image.name} cannot be opened: {(r.stderr.strip().splitlines() or ['no reason given'])[-1]}")
        yield folder
    finally:
        close()
        atexit.unregister(close)


def _agree(image: Path, ask: Ask) -> bool:
    """Whether the image has a licence. hdiutil shows one in plain text and asks. One in RTF alone, such as Apple's, it passes over without a word
    (macOS 27.3), so that one is shown and asked about here; and an image whose licence cannot be shown is not opened."""
    with open(image, "rb") as f:
        f.seek(-512, os.SEEK_END)
        end = f.read(512)
        f.seek(int.from_bytes(end[216:224], "big"))
        try:
            parts = plistlib.loads(f.read(int.from_bytes(end[224:232], "big")))["resource-fork"]
        except (ValueError, KeyError, plistlib.InvalidFileException):
            raise Refused(f"{image.name}: cannot tell whether it has a licence.") from None
    if "TEXT" in parts or not {"LPic", "RTF "} & set(parts):
        return "TEXT" in parts
    texts = [subprocess.run(["textutil", "-stdin", "-stdout", "-format", "rtf", "-convert", "txt", "-encoding", "UTF-8"], input=p["Data"], stdout=subprocess.PIPE).stdout.decode()
             for p in parts.get("RTF ", [])]
    if not texts or not all(t.strip() for t in texts):
        raise Refused(f"{image.name} has a licence that cannot be shown here. Open it in the Finder, and give the D3DMetal.framework folder that is in it.")
    print(f"{image.name} comes with a licence. Read it (space: the next page, q: the end), then say whether you agree.", flush=True)
    text = "\n".join(textwrap.fill(line, 78) for t in texts for line in t.splitlines()) + "\n"
    if subprocess.run("${PAGER:-more}", shell=True, input=text, text=True).returncode:
        print(text)
    if ask("Do you agree to this licence?") is not True:
        raise Declined(f"You did not agree to the licence of {image.name}.")
    return True


def _builds_linux_here(repo: Path) -> bool:
    """Whether the Linux build steps run in this Mac's `container`, not on another machine (testkit.artifacts.container_builder)."""
    builder = os.environ.get("NATEMU_CONTAINER_BUILDER")
    for cfg in (repo_config_path(repo), _testkit_cache_root() / "config.toml"):
        builder = builder or _load_file(cfg).get("build", {}).get("builder")
    return (builder or "local") == "local"


def build(repo: Path, workspace: Path, *, debug: bool = False, is_workspace: bool = True, source_note: str = "",
          new: bool = False) -> Optional[str]:
    """Check, then build natemu and what the workspace's settings ask for. Returns why a chosen part is not there, None when all is; without
    natemu itself it raises. `is_workspace`: False for a build into the checkout, which has no settings and gets natemu alone.
    `new`: init's build, which starts with a summary."""
    if is_workspace:
        _manifest_with(workspace, profile="", commit="")     # a file it cannot change stops it now, not after the build
    chk = check(repo, workspace if is_workspace else None)
    if chk.missing(*(g for g in check_setup.GROUPS if g not in ("guided", "vms", "tests"))):
        print(check_setup.text([*chk.lines(short=True), *chk.fixes()]))
    if not chk.build_ok():
        raise SetupError("Something natemu needs is missing (marked ✗ above, under natemu). Install it, then run this again.")
    if new:
        print("\n".join(summary(workspace, chk)))
    build_and_install(repo, workspace, debug=debug, update_manifest=is_workspace, source_note=source_note)
    return build_parts(repo, workspace, chk) if is_workspace else None


def chosen_parts(settings: Dict[str, Any]) -> List[str]:
    """The names in PARTS of what the settings ask for, in the order they are built."""
    routes = direct3d_routes(settings)
    wanted = {*routes, *(["renderer"] if settings["graphics.enabled"] else []), *(disc_of(r) for r in routes)}
    return [name for name in PARTS if name in wanted]


def _missing_for(chk: check_setup.CheckResult, name: str) -> List[check_setup.CheckItem]:
    """What the part needs and this Mac lacks. Python 3.11 is listed once, under 3D graphics, and every part needs it."""
    return [i for i in chk.missing() if i.group in PARTS[name].groups or i.label.startswith("python3")]


def summary(workspace: Path, chk: check_setup.CheckResult) -> List[str]:
    """What init does once its questions are answered."""
    settings = read_settings(workspace)
    chosen = chosen_parts(settings)
    lines = ["", "What happens now:", f"  Workspace: {workspace}", "  natemu: is built"]
    for name in ["renderer", *(n for n in chosen if n != "renderer")]:
        missing = ", ".join(i.label for i in _missing_for(chk, name))
        lines.append(f"  {PARTS[name].title}: " + ("no" if name not in chosen else f"yes, but not built for now; missing: {missing}" if missing
                                                 else "yes, built after natemu unless it is up to date"))
    if settings["windows.enabled"]:
        missing = ", ".join(i.label for i in chk.missing("windows"))
        lines.append("  Windows guests: yes" + (f", but without a network for now; missing: {missing}" if missing else ""))
    return [*lines, ""]


def build_and_install(
    repo: Path,
    workspace: Path,
    *,
    debug: bool = False,
    update_manifest: bool = True,
    source_note: str = "",
) -> None:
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


def _renderer_kind() -> str:
    """With KosmicKrisp and MoltenVK's release from macOS 26 on; before it with MoltenVK alone, which needs no Linux container."""
    return "renderer" if int(check_setup.macos_version().split(".")[0]) >= 26 else "renderer-moltenvk"


def _framework(repo: Path, *args: str) -> Optional[str]:
    """FRAMEWORK's answer; None when it failed, with the reason on standard error."""
    r = subprocess.run([str(repo / "tools" / "natemu-test"), "--python", "-c", FRAMEWORK, *args],
                       cwd=str(repo), stdout=subprocess.PIPE, text=True)
    return r.stdout.splitlines()[-1] if r.returncode == 0 else None


def _part_key(repo: Path, workspace: Path, name: str) -> Optional[str]:
    """What the part would be made from now, as the test framework sums it up."""
    kind = _renderer_kind() if name == "renderer" else name
    toolkit = [read_settings(workspace)["files.apple_toolkit"]] if name == "d3dmetal" else []
    return _framework(repo, "key", kind, *toolkit) if all(toolkit) else None


def _sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest() if path.is_file() else ""


def _fingerprint(path: Path) -> Path:
    """Where a part, a folder or one file, has its key, then each file's hash and name."""
    return path / "fingerprint" if path.is_dir() else path.with_name(path.name + ".fingerprint")


def _disc_revision(workspace: Path, part: str) -> str:
    """The revision of the driver on the disc, the end of its key; "" without a disc. Windows takes a driver only for a new revision: one that another
    version of the compiler made is the same to it."""
    disc = workspace / "lib" / PARTS[part].path
    fingerprint = _fingerprint(disc)
    key = fingerprint.read_text(encoding="utf-8").partition("\n")[0] if fingerprint.is_file() else ""
    return "" if not disc.is_file() else key.rpartition(" revision=")[2] if " revision=" in key else "unknown"


def _write_fingerprint(path: Path, key: str) -> None:
    files = sorted(p for p in path.rglob("*") if p.is_file() and p != _fingerprint(path)) if path.is_dir() else [path]
    base = path if path.is_dir() else path.parent
    lines = [key, *(f"{_sha256(p)} {p.relative_to(base).as_posix()}" for p in files)]
    _atomic_write_text(_fingerprint(path), "\n".join(lines) + "\n")


def part_is_current(repo: Path, workspace: Path, name: str) -> bool:
    """Whether the workspace's part is whole and made from what a build would use now."""
    path = workspace / "lib" / PARTS[name].path
    fingerprint = _fingerprint(path)
    if not fingerprint.is_file():
        return False
    try:
        key, *files = fingerprint.read_text(encoding="utf-8").splitlines()
        whole = all(_sha256(fingerprint.parent / name) == sha for sha, name in (f.split(" ", 1) for f in files))
    except ValueError:     # the fingerprint itself is damaged
        return False
    now = (whole and _part_key(repo, workspace, name) or "").split()
    return len(now) == len(key.split()) and all(new == old or new.endswith("=-") for new, old in zip(now, key.split()))     # "=-": a tool taken away since


def build_parts(repo: Path, workspace: Path, chk: check_setup.CheckResult) -> Optional[str]:
    """Build each chosen part that is not current. Returns which were not built and why; the old ones then stay."""
    problems: List[str] = []
    lacking: List[check_setup.CheckItem] = []
    settings, discs = read_settings(workspace), {part: _disc_revision(workspace, part) for part in DISCS}
    for name in chosen_parts(settings):
        part, missing = PARTS[name], _missing_for(chk, name)
        path = workspace / "lib" / part.path
        if not any(i.label.startswith("python3") for i in missing) and part_is_current(repo, workspace, name):
            print(f"{part.title}: up to date")
            continue
        try:
            if missing:
                raise SetupError("something it needs is missing")
            if name in ROUTES and name not in DISCS and not (workspace / "lib" / PARTS["renderer"].path).is_dir():
                raise SetupError("the 3D graphics it belongs to are not built")
            if name == "renderer":
                build_renderer(repo, workspace)
            else:
                (build_driver_disc if name in DISCS else build_direct3d)(repo, workspace, name)
        except SetupError as exc:
            problems.append(f"{part.title}: not built: {exc}." + ("" if not path.exists() else " The one from before stays." if name in DISCS else
                                                                      " The one from before stays, but natemu may refuse it."))
            lacking += [i for i in missing if i not in lacking]
    if direct3d_routes(settings):
        for disc, before in discs.items():
            _tell_windows_vms(workspace, disc, before)
    if not problems:
        return None
    left = check_setup.CheckResult(lacking)
    listed = "\n\n" + check_setup.text([*left.lines(), *left.fixes()]) + "\n" if lacking else ""
    return "natemu is ready, but not everything the settings ask for:\n" + "\n".join(problems) + listed + f"\nThen run: {command(repo, workspace, 'build')}"


def build_renderer(repo: Path, workspace: Path) -> None:
    """The 3D renderer (`display.acceleration`), built by the test framework's recipe and copied to lib/renderer, which natemu-run passes on."""
    driver = "KosmicKrisp" if _renderer_kind() == "renderer" else "MoltenVK"
    print(f"==> Building the 3D part with {driver} for macOS {check_setup.macos_version()} (what changed in it; KosmicKrisp alone takes several minutes, nearly silent)", flush=True)
    made = _framework(repo, "build", _renderer_kind())
    if made is None:
        raise SetupError("the reason is above")
    lib_dir = workspace / "lib"
    lib_dir.mkdir(parents=True, exist_ok=True)
    renderer, staged, old = lib_dir / "renderer", lib_dir / f".renderer.{os.getpid()}", lib_dir / f".renderer-old.{os.getpid()}"
    try:
        shutil.copytree(made, staged)
        for p in (staged, *staged.rglob("*")):
            p.chmod(p.stat().st_mode | 0o200)     # the framework's cache is read-only
        _write_fingerprint(staged, Path(made).name)     # the cache names an entry by its key
        if renderer.exists():
            renderer.rename(old)
        staged.rename(renderer)
    finally:
        if old.exists() and not renderer.exists():
            old.rename(renderer)     # stopped between the two renames
        elif (old / "neptune").exists():
            (old / "neptune").rename(renderer / "neptune")     # the Direct3D parts, which are built on their own
        shutil.rmtree(staged, ignore_errors=True)
        shutil.rmtree(old, ignore_errors=True)
    print(f"Ready: {renderer}. Turn 3D on in a VM: docs/guide/graphics.md")


def _run_script(repo: Path, name: str, cmd: Sequence[str]) -> None:
    """A part's own script, which puts the finished part in place at its very end. What it prints goes to a log."""
    log = repo / "build" / f"{name}.log"
    log.parent.mkdir(exist_ok=True)
    print(f"==> Building {PARTS[name].title} (minutes; the log is {log})", flush=True)
    with open(log, "wb") as f:
        r = subprocess.run([str(c) for c in cmd], cwd=repo, stdout=f, stderr=subprocess.STDOUT)
    if r.returncode != 0:
        print("\n".join(log.read_text(encoding="utf-8", errors="replace").splitlines()[-20:]))
        raise SetupError(f"the reason is above, and all of it in {log}")


def build_direct3d(repo: Path, workspace: Path, route: str) -> None:
    """What Neptune draws with, `dxmt` or `d3dmetal`, in the renderer's folder."""
    out, key = workspace / "lib" / PARTS[route].path, _part_key(repo, workspace, route)     # the key first: a change during the build counts
    if key is None:
        raise SetupError("the reason is above")
    source = check_setup.homebrew("llvm@15") if route == "dxmt" else read_settings(workspace)["files.apple_toolkit"]
    with tempfile.TemporaryDirectory(prefix=f"natemu-{route}-") as work:
        _run_script(repo, route, ["sh", repo / "tools" / "renderer" / f"{route}.sh", work, out, source])
    _write_fingerprint(out, key)
    print(f"Ready: {out}")


def build_driver_disc(repo: Path, workspace: Path, part: str) -> None:
    """The disc with the driver that Windows needs, at a fixed path, so that the VMs that have it see a new one at their next start."""
    disc, key, settings = workspace / "lib" / PARTS[part].path, _part_key(repo, workspace, part), read_settings(workspace)
    if key is None:
        raise SetupError("the reason is above")
    _run_script(repo, part, ["python3", repo / "tools" / "windows-driver" / "build.py", *(["--venera", settings["files.venera"]] if part == "venera" else []),
                             settings["files.microsoft_wdk"], settings["files.microsoft_sdk"], disc])
    _write_fingerprint(disc, key)
    print(f"Ready: {disc}")


def _cdrom(name: str, path: str) -> List[str]:
    """The lines of vm.toml for a CD-ROM."""
    return ["[[disk]]", f'id = "{name}"', f"path = {json.dumps(path)}", 'media = "cdrom"', "readonly = true"]


def from_vm(workspace: Path, path: Path) -> str:
    """The path as a VM's file names it: from the VM's folder when it is in the workspace."""
    path = path.resolve()
    return f"../../{path.relative_to(workspace.resolve())}" if workspace.resolve() in path.parents else str(path)


DISC_PATHS = {part: f"../../lib/{PARTS[part].path}" for part in DISCS}     # from a VM's folder
DISC_LINES = {part: _cdrom("natemu3d", path) for part, path in DISC_PATHS.items()}
DISC_NOTES = {     # the line above each disc
    "iso": "# The installer's disc. Once the system is installed, you can remove this block; some systems start the installer again while it is here.",
    "virtio": "# Optional driver ISO (remove once guest drivers are installed).",
    "3d": "# The 3D driver for Windows. Leave it here: tools/workspace build puts new versions on it.",
}
# What windows_parts writes for a part that is not built yet, and _tell_windows_vms looks for once it is.
DISC_WAITS = "# It is not built yet. Once it is, take the # off these lines:"
ROUTE_WAITS = "enabled = false     # not built yet"


def _tell_windows_vms(workspace: Path, part: str, disc_before: str) -> None:
    """After a build: turns on, in the VMs that were made before it, the lines windows_parts wrote for a part that is there now, and nothing else in
    those files; and with a new driver, whose revision is not `disc_before`, says which VMs need it installed. For one of DISCS."""
    lib = workspace / "lib"
    disc, disc_lines = _disc_revision(workspace, part), DISC_LINES[part]
    have, without, waiting = [], [], []
    for file in sorted((workspace / "vms").glob("*/vm.toml")):
        text = file.read_text(encoding="utf-8", errors="surrogateescape")
        has_disc = re.search(rf"^[ \t]*path\b.*{re.escape(Path(PARTS[part].path).name)}", text, re.M)
        disc_waits = not has_disc and DISC_WAITS in text and f"\n# {disc_lines[2]}" in text
        route = re.search(rf'^{ROUTE_WAITS}.*\nbackend = "(dxmt|d3dmetal)"', text, re.M) if part == "driver" else None
        if (disc_waits or route) and (disc or not disc_waits) and (not route or (lib / PARTS[route[1]].path).is_dir()):
            ready = text.replace("\n".join([DISC_WAITS, *(f"# {line}" for line in disc_lines)]), "\n".join(disc_lines))
            ready = re.sub(rf"^{ROUTE_WAITS}.*$", "enabled = true", ready, flags=re.M)
            file.write_text(ready, encoding="utf-8", errors="surrogateescape")
            waiting.append(file.parent.name)
        elif has_disc:
            have.append(file.parent.name)
        elif part == "driver" and not disc_waits and re.search(r"^[ \t]*\[display\.acceleration\.neptune\][^\[]*^[ \t]*enabled\s*=\s*true", text, re.M):
            without.append(f"  {file}")
    install, driver = "run install.cmd on the disc NATEMU3D in Windows", "Venera's 3D driver for Windows" if part == "venera" else "The 3D driver for Windows"
    if disc and disc != disc_before:
        what, again = ("has changed", " again") if disc_before else ("is ready", "")
        if have:
            print(f"{driver} {what}, and these VMs have its disc: {', '.join(have)}\n"
                  f"Start each of them and {install}{again}. A VM that runs now sees the new disc at its next start.")
        if without:
            print("\n".join([f"{driver} {what}. These VMs draw Direct3D through natemu, but do not have its disc:", *without,
                             "Add these lines to each file:", *(f"  {line}" for line in disc_lines), f"Then start the VM and {install}{again}."]))
    if waiting:
        print(f"3D for Windows is ready and now turned on in the VMs that waited for it: {', '.join(waiting)}\n"
              f"It works from a VM's next start. If the driver is not in its Windows yet, copy the VM's disk first and {install}.")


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

    setup_script, path_option = repo / "tools" / "workspace", "--path"
    if not setup_script.is_file():     # a revision from before the tool's new name
        setup_script, path_option = repo / "tools" / "natemu-setup", "--workspace"
    if not setup_script.is_file():
        raise SetupError(f"Checked-out revision {rev or 'HEAD'} has no tools/workspace.")

    argv = [sys.executable, str(setup_script)]
    if workspace:
        argv.extend([path_option, workspace])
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
    """The data folders of the QEMU this Mac has, which QEMU itself tells; its usual places are tried when it is not on PATH."""
    qemu = shutil.which("qemu-system-x86_64") or next((p for p in ("/opt/homebrew/bin/qemu-system-x86_64", "/usr/local/bin/qemu-system-x86_64", "/opt/local/bin/qemu-system-x86_64") if os.access(p, os.X_OK)), None)
    if not qemu:
        return []
    try:
        told = subprocess.run([qemu, "-L", "help"], capture_output=True, text=True, timeout=20)
    except (OSError, subprocess.TimeoutExpired):
        return []
    return [Path(line.strip()) for line in told.stdout.splitlines() if line.startswith("/")]


OVMF_VARS_SHA256 = "5d2ac383371b408398accee7ec27c8c09ea5b74a0de0ceea6513388b15be5d1e"
EMPTY_VARS_SIZE = 0x84000
QEMU_CODE, QEMU_VARS = "edk2-x86_64-code.fd", "edk2-i386-vars.fd"     # the names in a workspace's resources/


def empty_variables() -> bytes:
    """The variables file of a 4 MiB OVMF with no variable set, byte for byte edk2's OVMF_VARS.fd and QEMU's edk2-i386-vars.fd:
    a firmware volume's header, an empty variable store, and the header of the area that makes writes safe."""
    out = bytearray(b"\xff" * EMPTY_VARS_SIZE)
    out[:0x64] = bytes(16) + bytes.fromhex(
        "8d2bf1ff96768b4ca9852747075b4f50" "0040080000000000" "5f465648" "fffe0400" "4800afb800000002" "8400000000100000" "0000000000000000"
        "782cf3aa7b949a43a1802e144ec37792" "b8ff0300" "5afe0000" "00000000")
    out[0x41000:0x41020] = bytes.fromhex("2b29589e687c7d49a0ce6500fd9f1b95" "2caf2c64" "feffffff" "e00f000000000000")
    if hashlib.sha256(out).hexdigest() != OVMF_VARS_SHA256:
        raise SetupError("the empty UEFI variables file came out wrong; this is a defect in tools/setup_lib.py")
    return bytes(out)


def _firmware_file(text: str, what: str) -> Path:
    path = Path(user_file("", text)).resolve()
    if not path.is_file():
        raise SetupError(f"{what} not found: {path}")
    if "secure-code" in path.name:
        raise SetupError(f"Secure Boot OVMF is not supported by natemu: {path}")
    return path


def _qemu_firmware(share: Path) -> Iterator[Tuple[Path, Path]]:
    """The (code, variables) files that the installed QEMU itself names for a PC's UEFI without Secure Boot. A file it names may be missing."""
    for description in sorted((share / "firmware").glob("*.json")):
        try:
            told = json.loads(description.read_text(encoding="utf-8"))
            if ("uefi" in told["interface-types"] and any(t["architecture"] == "x86_64" for t in told["targets"])
                    and not {"secure-boot", "requires-smm"} & set(told["features"])):
                files = told["mapping"]
                yield Path(files["executable"]["filename"]), Path(files["nvram-template"]["filename"])
        except (OSError, ValueError, KeyError, TypeError):     # another kind of firmware, or not one we can read
            continue


def find_ovmf(workspace: Path, explicit: Union[str, Sequence[str], None] = None) -> Dict[str, Any]:
    """The UEFI firmware: `explicit` (a file, "CODE,VARS" or [CODE, VARS]), or what the workspace or this Mac has. An image, or a (code, vars) pair."""
    if explicit:
        parts = [explicit] if isinstance(explicit, str) and Path(explicit).expanduser().is_file() else explicit.split(",") if isinstance(explicit, str) else list(explicit)
        if len(parts) == 1:
            return {"kind": "image", "image": _firmware_file(parts[0], "UEFI firmware file"), "note": None, "given": True}
        if len(parts) == 2 and all(part.strip() for part in parts):
            return {"kind": "pair", "code": _firmware_file(parts[0], "UEFI code file"), "vars": _firmware_file(parts[1], "UEFI variables file"), "note": None, "given": True}
        raise SetupError(f"invalid UEFI firmware {explicit!r}: give FILE or CODE,VARS")

    ws_ovmf = workspace / "resources" / "OVMF.fd"
    if ws_ovmf.is_file():
        return {"kind": "image", "image": ws_ovmf.resolve(), "note": None}

    ws_code = workspace / "resources" / QEMU_CODE
    ws_vars = workspace / "resources" / QEMU_VARS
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
        for code, vars_f in _qemu_firmware(share):
            if code.is_file() and (vars_f.is_file() or code.stat().st_size + EMPTY_VARS_SIZE == 4 << 20):
                return {
                    "kind": "pair",
                    "code": code.resolve(),
                    "vars": vars_f.resolve() if vars_f.is_file() else None,     # None: stage_ovmf writes an empty one
                    "note": "Using QEMU's OVMF (1 GHz timer): press Enter at menus instead of waiting (~42x slower timers).",
                }

    raise SetupError(
        f"No OVMF UEFI firmware found. Looked in: {', '.join(str(p) for p in [workspace / 'resources', *_qemu_share_dirs()])}\n"
        "Options:\n"
        "  1. Pass --uefi PATH (OVMF.fd or CODE,VARS), or copy OVMF.fd into resources/OVMF.fd\n"
        "  2. Install QEMU for its OVMF files: brew install qemu\n"
        "  3. Build 24 MHz OVMF per docs/guide/uefi-and-installers.md"
    )


def stage_ovmf(workspace: Path, ovmf: Dict[str, Any], vm_dir: Path) -> Dict[str, Any]:
    """Copy the firmware into the workspace, as paths from the VM's folder. What was found goes to resources/, which VMs share; what the user gave
    for this VM goes into its own folder, so that it does not replace the others' firmware."""
    folder, prefix = (vm_dir, "") if ovmf.get("given") else (workspace / "resources", "../../resources/")
    folder.mkdir(parents=True, exist_ok=True)

    def copy_in(src: Optional[Path], name: str) -> str:
        dst = folder / name
        if src is None:
            dst.write_bytes(empty_variables())
        elif not (dst.exists() and dst.resolve() == src.resolve()):
            _atomic_copy(src, dst, 0o644)
        return prefix + dst.name

    if ovmf["kind"] == "image":
        return {"kind": "image", "image": copy_in(ovmf["image"], "OVMF.fd"), "note": ovmf.get("note")}
    return {
        "kind": "pair",
        "code": copy_in(ovmf["code"], "OVMF_CODE.fd" if ovmf.get("given") else QEMU_CODE),
        "vars": copy_in(ovmf["vars"], "OVMF_VARS.fd" if ovmf.get("given") else QEMU_VARS),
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


def validate_control_socket_path(vm_dir: Path) -> None:
    sock = (vm_dir / "vm.sock").resolve()
    sock_len = len(str(sock).encode("utf-8"))
    if sock_len > MAX_SUN_PATH_BYTES:
        raise SetupError(
            f"control socket path is {sock_len} bytes (macOS limit is {MAX_SUN_PATH_BYTES}): {sock}\n"
            "Choose a shorter workspace path or VM name, or disable the viewer/control socket."
        )


def check_three_d(three_d: Any, display_dev: str) -> None:
    if three_d and display_dev != "virtio-gpu":
        raise SetupError("3D graphics needs the virtio-gpu display")


LINUX_3D = {"kosmickrisp": "KosmicKrisp", "moltenvk": "MoltenVK"}     # the Mac's Vulkan drivers


def linux_drivers() -> List[str]:
    """The ones this macOS can run, the better one first."""
    return [name for name in LINUX_3D if name != "kosmickrisp" or int(check_setup.macos_version().split(".")[0] or 0) >= 26]


def venus(driver: Any, what: str = "Vulkan, and OpenGL on top of it, for Linux guests") -> List[str]:
    """The lines of vm.toml for Vulkan. `driver`: True for natemu's own choice, or one of LINUX_3D."""
    if isinstance(driver, str) and driver not in linux_drivers():
        raise SetupError(f"{LINUX_3D[driver]} needs macOS 26 or later: use moltenvk")
    return ["", f"[display.acceleration.venus]     # {what}", "enabled = true",
            *(['backend = "moltenvk"'] if driver == "moltenvk" else [])]


class WindowsParts(NamedTuple):
    """What a Windows VM gets beyond a Linux one; a Linux VM has the empty one."""
    acceleration: List[str] = []     # lines of vm.toml
    discs: List[str] = []            # lines of vm.toml
    next_steps: List[str] = []       # what to tell the user


def windows_parts(workspace: Path, *, route: Optional[str], display_dev: str, driver_disc: Optional[bool], virtio_iso: bool) -> WindowsParts:
    """`route`: a Direct3D route, "none", or None for the first one the settings have. `driver_disc`: None for a VM that has a route. A part that
    is not built yet is written so that the VM starts without it; the build that makes it turns it on (_tell_windows_vms)."""
    routes = direct3d_routes(read_settings(workspace))
    if route not in (None, NO_ROUTE):
        check_three_d(True, display_dev)
    elif route is None:
        route = routes[0] if routes and display_dev == "virtio-gpu" else NO_ROUTE
    part = disc_of(route if route != NO_ROUTE else routes[0] if routes else "dxmt")
    there = (workspace / "lib" / PARTS[part].path).is_file()
    wanted = [*routes, *([route] if route != NO_ROUTE and route not in routes else [])] or ["dxmt"]
    choose = "" if wanted == routes else f"{command(REPO, workspace, 'config graphics.windows=' + ','.join(wanted))}\nand "
    build_first = f"{choose}{command(REPO, workspace, 'build')}, which then turns it on in this VM."
    acceleration, discs, notes, steps = [], [], [], []
    if virtio_iso:
        steps.append("  Run virtio-win-guest-tools.exe on the virtio-win disc. It brings the drivers for the network and the pointer.")
    if route == "venera":     # Vulkan as for Linux, whose part tools/workspace offers to build
        acceleration = venus(True, f"Vulkan, which Venera's driver on the disc {Path(PARTS[part].path).name} draws Direct3D with")
        notes.append(TRUST_NOTE)
    elif route != NO_ROUTE:
        built = (workspace / "lib" / PARTS[route].path).is_dir()
        acceleration = ["", "[display.acceleration.neptune]     # Direct3D for Windows, with the driver on the disc natemu-neptune.iso",
                        "enabled = true" if built else f"{ROUTE_WAITS}: true once tools/workspace build has made it",
                        f'backend = "{route}"' + (f"     # or: {', '.join(others)}" if (others := [r for r in routes if r != route and disc_of(r) == part]) else "")]
        notes.append(TRUST_NOTE)
        if not built:
            notes.append(f"{PARTS[route].title} is not built yet, so this VM starts without 3D. Run {build_first}")
        if route == "dxmt":
            steps.append("  With DXMT, Direct3D 9 programs do not work in this Windows once the 3D driver is installed.")
    if driver_disc if driver_disc is not None else route != NO_ROUTE:
        discs = ["", DISC_NOTES["3d"],
                 *(DISC_LINES[part] if there else [DISC_WAITS, *(f"# {line}" for line in DISC_LINES[part])])]
        if not there:
            notes.append(f"The disc with natemu's 3D driver for Windows is not built yet. Run {build_first}")
        elif route != NO_ROUTE:
            steps.append("  For 3D, copy the VM's disk first, then run install.cmd on the disc NATEMU3D: of the two files that the\n"
                         "  Explorer calls install, the one of type Windows Command Script. It asks, turns on test-signing mode, which lowers\n"
                         "  the security of this Windows, and restarts Windows twice.")
        else:
            notes.append("This VM has the disc with the 3D driver, but no Direct3D, so installing that driver brings it nothing.")
    return WindowsParts(acceleration, discs, [*notes, *(["In Windows, once it is installed:", *steps] if steps else [])])


def _append_common_sections(
    lines: List[str],
    *,
    net: bool,
    forwards: List[str],
    display_dev: str,
    acceleration: Sequence[str],
    audio_dev: str,
    control_socket: bool,
) -> None:
    if net:
        lines.extend(["", "[[nic]]", 'id = "net0"'])
        if forwards:
            lines.append(f"forward = {format_toml_value(forwards)}")
    lines.extend(["", "[[rng]]", 'id = "rng0"'])
    if display_dev == "virtio-gpu":
        lines.extend(["", "[display]", 'device = "virtio-gpu"', *acceleration])
    elif display_dev == "bochs":
        lines.extend(["", "[display]", 'device = "bochs"', "width = 1024", "height = 768"])
    if audio_dev == "hda":
        lines.extend(["", "[audio]", 'device = "hda"'])
    if control_socket:
        lines.extend(["", "[control]", 'socket = "vm.sock"'])
    lines.append("")


def create_debian_vm(
    workspace: Path,
    name: str = "debian",
    *,
    ram: str = "4G",
    vcpus: int = 4,
    disk_size: str = "16G",
    disk_bus: str = "virtio",
    disk_format: str = "raw",
    snapshot: bool = False,
    ssh_port: Optional[int] = 2222,
    forwards: Optional[Sequence[str]] = None,
    net: bool = True,
    display: Any = "none",
    three_d: Any = False,
    tablet: Optional[bool] = None,
    audio: Any = None,
    control_socket: Optional[bool] = None,
    fp: str = "fast",
    hyperv: Optional[bool] = None,
) -> Path:
    hyperv = hyperv is not False
    if not boot_files.find_debugfs():
        raise SetupError("e2fsprogs debugfs not found; install it with: brew install e2fsprogs")
    parse_size(ram)
    if vcpus <= 0:
        raise SetupError(f"vcpus must be positive: {vcpus}")
    bus = normalize_disk_bus(disk_bus, uefi=False)
    fmt = normalize_disk_format(disk_format, default="raw")
    display_dev = normalize_display(display, default="none")
    check_three_d(three_d, display_dev)
    use_tablet = (display_dev != "none") if tablet is None else bool(tablet)
    audio_dev = normalize_audio(audio, default=("hda" if display_dev != "none" else "none"))
    use_control = (display_dev != "none") if control_socket is None else bool(control_socket)
    fp_mode = normalize_fp(fp)
    fwd_list = parse_forwards(forwards) if forwards is not None else parse_forwards(ssh_port=ssh_port)
    target_bytes = parse_size(disk_size)

    clean, vm_dir = _prepare_vm_dir(workspace, name)
    if use_control:
        validate_control_socket_path(vm_dir)

    base = ensure_debian_base(workspace)
    base_bytes = base.stat().st_size
    if target_bytes < base_bytes:
        raise SetupError(
            f"--disk-size {disk_size} ({target_bytes} bytes) is smaller than the Debian base image "
            f"({base_bytes // (1024 ** 3)}G / {base_bytes} bytes)"
        )

    backing_rel = f"../../resources/{DEBIAN_BASE_NAME}"
    try:
        if fmt == "raw":
            vm_disk = vm_dir / "disk.raw"
            cow = _clone_raw_disk(base, vm_disk)
            if not cow:
                print("Note: volume does not support APFS clones; copied disk.raw.")
            if target_bytes > base_bytes:
                os.truncate(vm_disk, target_bytes)
            root_opt = boot_files.extract_boot_files(vm_disk, vm_dir)
        else:
            if target_bytes > base_bytes:
                create_qcow2_image(
                    vm_dir / "disk.qcow2",
                    target_bytes,
                    backing=backing_rel,
                    backing_format="raw",
                )
            root_opt = boot_files.extract_boot_files(base, vm_dir)
    except BaseException as exc:
        if isinstance(exc, SetupError):
            raise
        raise SetupError(f"failed to prepare Debian VM disk: {exc}") from exc

    lines = [
        f"# {clean}: Debian 13 (direct kernel boot). Relative paths resolve from this file's folder.",
        "",
        "[machine]",
        f"ram = {json.dumps(ram)}",
        f"vcpus = {vcpus}",
    ]
    if bus == "mmio":
        lines.append('transport = { disk = "mmio", nic = "mmio", rng = "mmio" }')
    if use_tablet:
        lines.append("tablet = true")
    if not hyperv:
        lines.append("hyperv = false")
    if fp_mode == "accurate":
        lines.extend(["", "[engine]", 'fp = "accurate"'])

    console_args = "console=tty0 console=ttyS0 consoleblank=0" if display_dev != "none" else "console=ttyS0 consoleblank=0"
    lines.extend([
        "",
        "[serial]",
        "stdin = true                 # interactive terminal console (Ctrl-A x stops natemu)",
        "",
        "[boot.kernel]",
        'image = "vmlinuz"',
        'initrd = "initrd.img"',
        f'cmdline = {json.dumps(f"{root_opt} ro {console_args}")}',
        "",
        "[[disk]]",
        'id = "root"',
    ])
    if bus == "sata":
        lines.append('bus = "sata"')
    if fmt == "qcow2":
        lines.extend([
            'path = "disk.qcow2"',
            f'backing = {json.dumps(f"../../resources/{DEBIAN_BASE_NAME}")}',
        ])
    else:
        lines.append('path = "disk.raw"')
    if snapshot:
        lines.append("snapshot = true")

    _append_common_sections(
        lines,
        net=net,
        forwards=fwd_list,
        display_dev=display_dev,
        acceleration=venus(three_d) if three_d else [],
        audio_dev=audio_dev,
        control_socket=use_control,
    )

    vm_toml = vm_dir / "vm.toml"
    _atomic_write_text(vm_toml, "\n".join(lines))

    print(f"\nCreated Debian VM {clean!r} at {vm_dir}")
    print(f"Start it with:\n  {shlex.quote(str(workspace / 'bin' / 'natemu-run'))} {clean}")
    if display_dev != "none" and use_control:
        print(f"  (add --no-viewer to run without opening natemu-viewer)")
    print("First boot runs Debian's interactive setup wizard (locale, timezone, root password).")
    if target_bytes > base_bytes:
        dev = "/dev/sda" if bus == "sata" else "/dev/vda"
        print(
            "Inside the guest, run once to grow the root partition to the new disk size:\n"
            f"  apt update && apt install -y cloud-guest-utils && growpart {dev} 1 && resize2fs {dev}1"
        )
    return vm_toml


def _write_uefi_vm(
    workspace: Path,
    clean: str,
    vm_dir: Path,
    *,
    header_comment: str,
    ram: str,
    vcpus: int,
    ovmf: Dict[str, Any],
    root_path: str,
    root_bus: str,
    root_backing: Optional[str],
    snapshot: bool,
    iso: Optional[Path],
    iso_media: str,
    driver_iso: Optional[Path],
    discs: Sequence[str],
    net: bool,
    forwards: List[str],
    display_dev: str,
    acceleration: Sequence[str],
    use_tablet: bool,
    audio_dev: str,
    use_control: bool,
    fp_mode: str,
    hyperv: bool = True,
    legacy_video: bool = False,
    rtc: str = "utc",
) -> Path:
    lines = [
        f"# {clean}: {header_comment}. Relative paths resolve from this file's folder.",
        "",
        "[machine]",
        f"ram = {json.dumps(ram)}",
        f"vcpus = {vcpus}",
    ]
    if use_tablet:
        lines.append("tablet = true")
    if not hyperv:
        lines.append("hyperv = false")
    if rtc != "utc":
        lines.append(f"rtc = {json.dumps(rtc)}            # Windows reads the hardware clock as local time")
    if fp_mode == "accurate":
        lines.extend(["", "[engine]", 'fp = "accurate"'])

    lines.extend([
        "",
        "[serial]",
        "stdin = true",
        "",
        "[boot.uefi]",
    ])
    if ovmf["kind"] == "image":
        lines.append(f'image = {json.dumps(ovmf["image"])}')
    else:
        lines.append(f'code = {json.dumps(ovmf["code"])}')
        lines.append(f'vars = {json.dumps(ovmf["vars"])}')
    lines.append('nvram = "nvram.bin"')
    if legacy_video:
        lines.append("legacy_video = true           # the old video BIOS call, which Windows 7 needs")

    if iso is not None:
        lines.extend([
            "",
            DISC_NOTES["iso"],
            "[[disk]]",
            'id = "iso"',
            f"path = {json.dumps(str(iso))}",
        ])
        if iso_media == "cdrom":
            lines.append('media = "cdrom"')
        lines.append("readonly = true")

    if driver_iso is not None:
        lines.extend([
            "",
            DISC_NOTES["virtio"],
            *_cdrom("drivers", from_vm(workspace, driver_iso)),
        ])

    lines.extend([*discs, "", "[[disk]]", 'id = "root"'])
    if root_bus == "sata":
        lines.append('bus = "sata"')
    lines.append(f"path = {json.dumps(root_path)}")
    if root_backing is not None:
        lines.append(f"backing = {json.dumps(root_backing)}")
    if snapshot:
        lines.append("snapshot = true")

    _append_common_sections(
        lines,
        net=net,
        forwards=forwards,
        display_dev=display_dev,
        acceleration=acceleration,
        audio_dev=audio_dev,
        control_socket=use_control,
    )

    vm_toml = vm_dir / "vm.toml"
    _atomic_write_text(vm_toml, "\n".join(lines))
    return vm_toml


class Preset(NamedTuple):
    """What choosing a system fills in. Nothing else looks at the system: whatever the user sets instead wins."""
    disk_size: str = "20G"
    disk_bus: str = "virtio"
    hyperv: bool = True
    legacy_video: bool = False
    virtio_disc: bool = False
    direct3d: bool = False     # the first route the workspace has
    rtc: str = "utc"


PRESETS = {"linux": Preset(), "windows": Preset("64G", "sata", virtio_disc=True, direct3d=True, rtc="localtime"),
           "windows7": Preset("64G", "sata", hyperv=False, legacy_video=True, virtio_disc=True, direct3d=True, rtc="localtime")}


SYSTEMS = tuple(PRESETS)


def preset(system: str) -> Preset:
    if system not in PRESETS:
        raise SetupError(f"invalid system {system!r}; expected one of: {', '.join(PRESETS)}")
    return PRESETS[system]


def _guest_extras(workspace: Path, system: str, *, three_d: Any, direct3d: Optional[str], display_dev: str, driver_disc: Optional[bool], virtio_iso: bool) -> WindowsParts:
    """3D and the driver discs, with what to do in the guest."""
    check_three_d(three_d, display_dev)
    if three_d and direct3d not in (None, NO_ROUTE):
        raise SetupError("a VM has one kind of 3D: --3d for Linux, or --direct3d for Windows")
    if direct3d is None and (three_d or not preset(system).direct3d):
        direct3d = NO_ROUTE
    if system == "windows7" and direct3d == "venera":
        raise SetupError("Venera's driver is for Windows 10")
    if system == "windows7" and direct3d is None and display_dev == "virtio-gpu":
        direct3d = first_route(read_settings(workspace), system)
    extra = windows_parts(workspace, route=direct3d, display_dev=display_dev, driver_disc=driver_disc, virtio_iso=virtio_iso and system == "windows")
    notes = extra.next_steps
    if system == "windows7":
        notes = [*(["The drivers for Windows 7 are in the folders called w7 on the virtio-win disc."] if virtio_iso else []), *notes]
    return extra._replace(acceleration=venus(three_d) if three_d else extra.acceleration, next_steps=notes)


def no_network(virtio_iso: str) -> Optional[str]:
    """Why a Windows VM would have no network with this virtio-win.iso from the settings; None when it is good."""
    item = check_setup.virtio_item(virtio_iso)
    why = item.detail if virtio_iso else "virtio-win.iso, the disc with its drivers, is not chosen"
    return None if item.ok else f"This Windows will have no network: {why}.\nDownload {check_setup.VIRTIO_WIN}"


def _driver_iso(workspace: Path, given: Optional[str], windows: bool, net: bool) -> Tuple[Optional[Path], List[str]]:
    """The second CD-ROM, and what to tell the user when a Windows VM goes without: the one given, none for "none"; for Windows without an answer
    virtio-win's from the settings, when it is good."""
    if given == "none" or not given and not windows:
        return None, []
    if not given:
        known = read_settings(workspace)["files.virtio_iso"]
        why = no_network(known)
        if why is None:
            return Path(known), []
        return None, [why, f"then: {command(REPO, workspace, 'config files.virtio_iso=PATH')}", "and give this VM the disc with these lines in its vm.toml:",
                      *(f"  {line}" for line in _cdrom("drivers", "PATH"))] if net else []
    iso = Path(given).expanduser().resolve()
    if not iso.is_file():
        raise SetupError(f"Driver ISO file not found: {iso}")
    return iso, []


def installer_notes(system: str, *, net: bool, drivers: bool) -> List[str]:
    """What to know while a system is installed from its ISO."""
    out = []
    if preset(system).virtio_disc:
        out.append('Press a key when the screen says "Press any key to boot from CD or DVD": that is about 2 seconds after the start, for 3 seconds.\n'
                   'If it says "Start PXE" instead, press Ctrl-A, then x in the terminal and start the VM again.')
    if system == "windows":
        if net:
            out.append('Windows asks for a network before it has the driver for one: choose "I don\'t have internet", then "Continue with limited setup".')
        out.append("Windows then starts from its disk, also with the ISO still attached. Without the ISO file the CD drive is empty.")
    elif preset(system).virtio_disc:
        out.append('Once Windows is installed, remove the [[disk]] id = "iso" block from vm.toml' + (', and id = "drivers" after its drivers are in.' if drivers else "."))
    else:
        out.append("During installation: install the bootloader onto the target disk (not the read-only ISO),\n"
                   'then remove the [[disk]] id = "iso"' + (' (and id = "drivers")' if drivers else "") + " block from vm.toml when finished.")
    return out


def create_iso_vm(
    workspace: Path,
    name: str,
    iso_path: str,
    *,
    ram: str = "4G",
    vcpus: int = 4,
    disk_size: Optional[str] = None,
    disk_bus: Optional[str] = None,
    disk_format: Optional[str] = None,
    iso_media: str = "cdrom",
    driver_iso: Optional[str] = None,
    snapshot: bool = False,
    uefi: Union[str, Sequence[str], None] = None,
    display: Any = "virtio-gpu",
    three_d: Any = False,
    tablet: Optional[bool] = None,
    audio: Any = None,
    control_socket: Optional[bool] = None,
    net: bool = True,
    ssh_port: Optional[int] = None,
    forwards: Optional[Sequence[str]] = None,
    fp: str = "fast",
    hyperv: Optional[bool] = None,
    legacy_video: Optional[bool] = None,
    system: str = "linux",
    direct3d: Optional[str] = None,
    driver_disc: Optional[bool] = None,
) -> Path:
    parse_size(ram)
    display_dev = normalize_display(display, default="virtio-gpu")
    filled = preset(system)
    target_bytes = parse_size(disk_size or filled.disk_size)
    if vcpus <= 0:
        raise SetupError(f"vcpus must be positive: {vcpus}")
    bus = normalize_disk_bus(disk_bus or filled.disk_bus, uefi=True)
    default_fmt = "qcow2" if find_qemu_img() else "raw"
    fmt = normalize_disk_format(disk_format, default=default_fmt)
    if fmt == "qcow2" and not find_qemu_img():
        raise SetupError(
            "Creating a standalone qcow2 image requires qemu-img (brew install qemu), "
            "or choose raw disk format (--disk-format raw)."
        )
    media = normalize_iso_media(iso_media)
    check_three_d(three_d, display_dev)
    use_tablet = (display_dev != "none") if tablet is None else bool(tablet)
    audio_dev = normalize_audio(audio, default=("hda" if display_dev != "none" else "none"))
    use_control = (display_dev != "none") if control_socket is None else bool(control_socket)
    fp_mode = normalize_fp(fp)
    fwd_list = parse_forwards(forwards) if forwards is not None else parse_forwards(ssh_port=ssh_port)

    iso = Path(iso_path).expanduser().resolve()
    if not iso.is_file():
        raise SetupError(f"ISO file not found: {iso}")
    drv, no_drivers = _driver_iso(workspace, driver_iso, filled.virtio_disc, net)
    extra = _guest_extras(workspace, system, three_d=three_d, direct3d=direct3d, display_dev=display_dev, driver_disc=driver_disc, virtio_iso=bool(drv))

    clean, vm_dir = _prepare_vm_dir(workspace, name)
    if use_control:
        validate_control_socket_path(vm_dir)

    ovmf = stage_ovmf(workspace, find_ovmf(workspace, uefi), vm_dir)
    if fmt == "qcow2":
        root_name = "disk.qcow2"
        create_qcow2_image(vm_dir / root_name, target_bytes)
    else:
        root_name = "disk.raw"
        with open(vm_dir / root_name, "wb") as f:
            f.truncate(target_bytes)

    vm_toml = _write_uefi_vm(
        workspace,
        clean,
        vm_dir,
        header_comment="UEFI ISO installation",
        ram=ram,
        vcpus=vcpus,
        ovmf=ovmf,
        root_path=root_name,
        root_bus=bus,
        root_backing=None,
        snapshot=snapshot,
        iso=iso,
        iso_media=media,
        driver_iso=drv,
        discs=extra.discs,
        net=net,
        forwards=fwd_list,
        display_dev=display_dev,
        acceleration=extra.acceleration,
        use_tablet=use_tablet,
        audio_dev=audio_dev,
        use_control=use_control,
        fp_mode=fp_mode,
        hyperv=filled.hyperv if hyperv is None else hyperv,
        legacy_video=filled.legacy_video if legacy_video is None else legacy_video,
        rtc=filled.rtc,
    )

    print(f"\nCreated ISO VM {clean!r} at {vm_dir}")
    if ovmf.get("note"):
        print(f"Note: {ovmf['note']}")
    print(f"Start it with:\n  {shlex.quote(str(workspace / 'bin' / 'natemu-run'))} {clean}")
    if display_dev != "none" and use_control:
        print("  (add --no-viewer to run without opening natemu-viewer)")
    print("\n".join(installer_notes(system, net=net, drivers=drv is not None)))
    if no_drivers or extra.next_steps:
        print("\n".join([*no_drivers, *extra.next_steps]))
    return vm_toml


def create_disk_vm(
    workspace: Path,
    name: str,
    disk_path: str,
    *,
    ram: str = "4G",
    vcpus: int = 4,
    disk_bus: Optional[str] = None,
    disk_mode: str = "use",
    compress: str = "none",
    driver_iso: Optional[str] = None,
    snapshot: bool = False,
    uefi: Union[str, Sequence[str], None] = None,
    display: Any = "virtio-gpu",
    three_d: Any = False,
    tablet: Optional[bool] = None,
    audio: Any = None,
    control_socket: Optional[bool] = None,
    net: bool = True,
    ssh_port: Optional[int] = None,
    forwards: Optional[Sequence[str]] = None,
    fp: str = "fast",
    hyperv: Optional[bool] = None,
    legacy_video: Optional[bool] = None,
    system: str = "linux",
    direct3d: Optional[str] = None,
    driver_disc: Optional[bool] = None,
) -> Path:
    parse_size(ram)
    if vcpus <= 0:
        raise SetupError(f"vcpus must be positive: {vcpus}")
    display_dev = normalize_display(display, default="virtio-gpu")
    filled = preset(system)
    bus = normalize_disk_bus(disk_bus or filled.disk_bus, uefi=True)
    mode = normalize_disk_import_mode(disk_mode)
    if compress not in COMPRESSIONS:
        raise SetupError(f"invalid compression {compress!r}; expected one of: {', '.join(COMPRESSIONS)}")
    if compress != "none" and mode != "copy":
        raise SetupError("only a copy of the disk can be compressed: --disk-mode copy")
    if compress != "none" and not find_qemu_img():
        raise SetupError("A compressed copy needs qemu-img: brew install qemu")
    check_three_d(three_d, display_dev)
    use_tablet = (display_dev != "none") if tablet is None else bool(tablet)
    audio_dev = normalize_audio(audio, default=("hda" if display_dev != "none" else "none"))
    use_control = (display_dev != "none") if control_socket is None else bool(control_socket)
    fp_mode = normalize_fp(fp)
    fwd_list = parse_forwards(forwards) if forwards is not None else parse_forwards(ssh_port=ssh_port)

    src_disk = Path(disk_path).expanduser().resolve()
    if not src_disk.is_file():
        raise SetupError(f"Disk image not found: {src_disk}")
    drv, no_drivers = _driver_iso(workspace, driver_iso, filled.virtio_disc, net)
    extra = _guest_extras(workspace, system, three_d=three_d, direct3d=direct3d, display_dev=display_dev, driver_disc=driver_disc, virtio_iso=bool(drv))

    clean, vm_dir = _prepare_vm_dir(workspace, name)
    if use_control:
        validate_control_socket_path(vm_dir)

    ovmf = stage_ovmf(workspace, find_ovmf(workspace, uefi), vm_dir)
    root_backing: Optional[str] = None
    if mode == "use":
        root_ref = str(src_disk)
    elif mode == "overlay":
        root_ref = "disk.qcow2"
        root_backing = str(src_disk)
    elif compress != "none":
        root_ref = "disk.qcow2"
        compress_disk(src_disk, vm_dir / root_ref, compress)
    else:
        ext = src_disk.suffix.lower() if src_disk.suffix.lower() in (".qcow2", ".raw", ".img") else ".raw"
        root_ref = f"disk{ext}"
        cow = _clone_raw_disk(src_disk, vm_dir / root_ref)
        if not cow:
            print(f"Note: volume does not support APFS clones; copied {root_ref}.")

    vm_toml = _write_uefi_vm(
        workspace,
        clean,
        vm_dir,
        header_comment="UEFI existing disk",
        ram=ram,
        vcpus=vcpus,
        ovmf=ovmf,
        root_path=root_ref,
        root_bus=bus,
        root_backing=root_backing,
        snapshot=snapshot,
        iso=None,
        iso_media="cdrom",
        driver_iso=drv,
        discs=extra.discs,
        net=net,
        forwards=fwd_list,
        display_dev=display_dev,
        acceleration=extra.acceleration,
        use_tablet=use_tablet,
        audio_dev=audio_dev,
        use_control=use_control,
        fp_mode=fp_mode,
        hyperv=filled.hyperv if hyperv is None else hyperv,
        legacy_video=filled.legacy_video if legacy_video is None else legacy_video,
        rtc=filled.rtc,
    )

    print(f"\nCreated UEFI disk VM {clean!r} at {vm_dir}")
    if ovmf.get("note"):
        print(f"Note: {ovmf['note']}")
    print(f"Start it with:\n  {shlex.quote(str(workspace / 'bin' / 'natemu-run'))} {clean}")
    if display_dev != "none" and use_control:
        print("  (add --no-viewer to run without opening natemu-viewer)")
    if no_drivers or extra.next_steps:
        print("\n".join([*no_drivers, *extra.next_steps]))
    return vm_toml


def create_template_vm(workspace: Path, name: str = "my-vm") -> Path:
    clean, vm_dir = _prepare_vm_dir(workspace, name)
    template = f"""# {clean}: starter natemu VM configuration. Relative paths resolve from this file's folder.
# See docs/guide/configuration.md for every option.

[machine]
ram = "4G"
vcpus = 4
# tablet = true                                                # virtio absolute pointer (no mouse capture)
# hyperv = false                                               # disable Hyper-V enlightenments
# rtc = "localtime"                                            # hardware clock in local time, for Windows (default: "utc")
# transport = {{ disk = "mmio", nic = "mmio", rng = "mmio" }}    # kernel boot only; UEFI uses PCI

# [engine]
# fp = "accurate"                                              # strict x87/SSE floating point (default: "fast")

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
# legacy_video = true                                          # the old video BIOS call: for Windows 7, which also needs hyperv = false under [machine]

# Optional installer / driver CD-ROMs (ATAPI over SATA; works for Linux and Windows):
# [[disk]]
# id = "iso"
# path = "/path/to/installer.iso"
# media = "cdrom"
# readonly = true
#
# [[disk]]
# id = "drivers"
# path = "/path/to/virtio-win.iso"
# media = "cdrom"
# readonly = true

[[disk]]
id = "root"
# bus = "sata"               # AHCI SATA (default is "virtio")
path = "disk.raw"            # raw or thin-provisioned disk.qcow2
# backing = "base.raw"       # auto-create a qcow2 overlay over this read-only base
# snapshot = true            # discard all disk writes when the VM exits

[[nic]]
id = "net0"
forward = ["2222:22"]

[[rng]]
id = "rng0"

# Optional graphical display, sound, and viewer control socket:
# [display]
# device = "virtio-gpu"      # resizable display, or "bochs" for fixed resolution
#
# [display.acceleration.venus]     # 3D for Linux guests, with virtio-gpu; first: tools/workspace config graphics.enabled=true
# enabled = true
#
# [audio]
# device = "hda"             # Intel HD Audio stereo output (played by natemu-viewer)
#
# [control]
# socket = "vm.sock"         # enables natemu-viewer auto-launch and control API
"""
    vm_toml = vm_dir / "vm.toml"
    _atomic_write_text(vm_toml, template)
    print(f"\nCreated template VM config at {vm_toml}")
    print(f"Edit {vm_toml}, then run:\n  {shlex.quote(str(workspace / 'bin' / 'natemu-run'))} {clean}")
    return vm_toml
