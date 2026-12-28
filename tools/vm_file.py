"""A VM's vm.toml as a list of devices with settings, for the VM window (setup_vm.py): reading it, and saving only what changed in it. Python 3.11 or later."""
from __future__ import annotations

import contextlib
import copy
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import tomllib
from typing import Any, Dict, Iterator, List, NamedTuple, Optional, Tuple

import setup_lib
from setup_lib import SetupError

# ---- What there is to set ------------------------------------------------------------------------


class Setting(NamedTuple):
    device: str         # one of DEVICES; "disk cd" is in both panels
    key: str            # as in vm.toml; "new." for what is no key there; "" for a heading or a button
    label: str          # labels and options are the terms VM software uses, never sentences
    kind: str = "text"      # text, int, ports, file, bool, choice, heading, or button:DISC
    default: Any = ""       # bool, choice: what natemu does without the key; the others: shown greyed
    options: Tuple[Tuple[str, str], ...] = ()
    hint: str = ""
    when: Tuple[Tuple[str, Tuple[str, ...]], ...] = ()     # shown only while these keys have one of these values


S = Setting
TRANSPORT = (("PCI", "pci"), ("MMIO", "mmio"))
DEVICES = {"system": "System", "boot": "Boot", "disk": "Hard disk", "cd": "CD/DVD", "nic": "Network adapter", "display": "Display", "3d": "3D graphics", "sound": "Sound card",
           "input": "Input", "serial": "Serial, consoles", "rng": "Entropy (RNG)", "control": "Control"}
MANY = ("disk", "cd")
ADDED = (*MANY, "nic", "rng")     # what Add and Remove take; natemu has one network adapter and one RNG at most
LISTS = {"disk": "disk", "cd": "disk", "nic": "nic", "rng": "rng", "serial": "console"}     # a device's [[list]] in vm.toml
UEFI, KERNEL, FIRMWARE = ((("new.boot", (m,)),) for m in ("uefi", "kernel", "firmware"))
IMAGE, FILE = (("new.source", ("new", "debian")),), (("new.source", ("", "file")),)

SETTINGS = [
    S("system", "machine.ram", "Memory", default="2G"),
    S("system", "machine.vcpus", "vCPUs", "int", "1"),
    S("system", "engine.fp", "Floating point", "choice", "fast", (("Fast", "fast"), ("Accurate (slower)", "accurate"))),
    S("system", "machine.hyperv", "Hyper-V features", "bool", True),
    S("system", "machine.rtc", "Hardware clock", "choice", "utc", (("UTC", "utc"), ("Local time", "localtime"))),
    S("system", "machine.host_info", "Host CPU model", "bool", True),
    S("system", "machine.on_reset", "On guest reset", "choice", "", (("Default", ""), ("Restart", "restart"), ("Power off", "exit"))),
    S("system", "", "Advanced", "heading"),
    S("system", "machine.smbios", "SMBIOS tables", "bool", True),
    S("system", "machine.pvpanic", "Panic device", "bool", True),
    S("system", "machine.mailbox", "ACPI wakeup mailbox", "bool", True),
    S("system", "engine.speculation_barriers", "Speculation barriers", "choice", "", (("Default", ""), ("On", "true"), ("Off", "false"))),
    S("system", "machine.shared_code_mib", "Code memory (MiB)", "int", "automatic"),
    S("system", "machine.shadow_pool_pages", "Shadow page tables", "int", "16384", hint="Pages per vCPU"),
    S("system", "engine.compile_cache", "Compile cache", default="default folder; off to disable"),
    S("system", "engine.compile_cache_mb", "Cache limit (MiB)", "int", "automatic"),
    S("system", "engine.fexc", "Compiler (fexc)", "file", "workspace build"),
    S("system", "engine.runtime", "Runtime", "file", "workspace build"),
    S("system", "engine.renderer", "Renderer folder", default="workspace build"),

    S("boot", "new.boot", "Boot method", "choice", "uefi", (("UEFI", "uefi"), ("Linux kernel", "kernel"), ("Custom firmware", "firmware"))),
    S("boot", "new.firmware", "UEFI firmware", "choice", "auto", (("Automatic", "auto"), ("Single file (OVMF.fd)", "image"), ("Code + variables", "pair")), when=UEFI),
    S("boot", "boot.uefi.image", "Firmware file", "file", "OVMF.fd", ((".fd", ""),), when=(*UEFI, ("new.firmware", ("image",)))),
    S("boot", "boot.uefi.code", "Code file", "file", "OVMF_CODE.fd", ((".fd", ""),), when=(*UEFI, ("new.firmware", ("pair",)))),
    S("boot", "boot.uefi.vars", "Variables file", "file", "OVMF_VARS.fd", ((".fd", ""),), when=(*UEFI, ("new.firmware", ("pair",)))),
    S("boot", "boot.uefi.nvram", "NVRAM file", default="none (volatile)", when=UEFI),
    S("boot", "boot.uefi.legacy_video", "Legacy video", "bool", False, when=UEFI),
    S("boot", "boot.kernel.image", "Kernel", "file", "vmlinuz", when=KERNEL),
    S("boot", "boot.kernel.initrd", "Initrd", "file", "none", when=KERNEL),
    S("boot", "boot.kernel.cmdline", "Command line", default="none", when=KERNEL),
    S("boot", "boot.firmware.image", "Firmware file", "file", "", when=FIRMWARE),
    S("boot", "boot.firmware.start", "Start mode", "choice", "reset", (("Reset vector", "reset"), ("Flat 32-bit", "flat32")), when=FIRMWARE),

    S("disk", "new.source", "Source", "choice", "", (("New disk", "new"), ("Existing image", "file")), when=(("new.source", ("new", "file")),)),
    S("disk", "new.size", "Size", default="20G", when=IMAGE),
    S("disk", "new.format", "Format", "choice", "qcow2", (("qcow2", "qcow2"), ("raw", "raw")), when=IMAGE),
    S("disk", "disk.path", "Disk image", "file", "", ((".qcow2 .raw .img .iso", ""),), when=FILE),
    S("disk", "new.mode", "Import mode", "choice", "use", (("Use in place", "use"), ("Linked clone (overlay)", "overlay"), ("Full clone", "copy")), when=(("new.source", ("file",)),)),
    S("disk", "new.compress", "Compression", "choice", "none", (("None", "none"), ("zstd", "zstd"), ("zlib", "zlib")), when=(("new.source", ("file",)), ("new.mode", ("copy",)))),
    S("disk", "disk.bus", "Bus", "choice", "virtio", (("virtio", "virtio"), ("SATA", "sata"))),
    S("disk", "disk.snapshot", "Nonpersistent", "bool", False, hint="Discard changes on power off"),
    S("cd", "disk.path", "ISO image", "file", "", ((".iso", ""),)),
    S("disk cd", "", "Advanced", "heading"),
    S("disk", "disk.readonly", "Read-only", "bool", False),
    S("disk", "disk.backing", "Backing file", "file", "none", ((".qcow2 .raw .img", ""),), when=(*FILE, ("new.mode", ("use",)))),
    S("disk", "machine.transport.disk", "virtio transport", "choice", "pci", TRANSPORT, "All disks"),
    S("disk cd", "disk.id", "ID"),

    S("nic", "nic.forward", "Port forwarding", "ports", "none; for example 2222:22, 8080:80", hint="Host port:guest port"),
    S("nic", "nic.host_loopback", "Host loopback access", "bool", False, hint="Mac's 127.0.0.1 as 10.0.2.2"),
    S("nic", "", "Attach driver CD", "button:virtio", hint="virtio-win.iso"),
    S("nic", "", "Advanced", "heading"),
    S("nic", "machine.transport.nic", "virtio transport", "choice", "pci", TRANSPORT),
    S("nic", "nic.id", "ID"),

    S("display", "display.device", "Display adapter", "choice", "none", (("virtio-gpu (resizable)", "virtio-gpu"), ("bochs", "bochs"), ("None (serial console)", "none"))),
    S("display", "display.width", "Width", "int", "1024"),
    S("display", "display.height", "Height", "int", "768"),
    S("display", "", "Advanced", "heading"),
    S("display", "display.max_width", "Maximum width", "int", "3840"),
    S("display", "display.max_height", "Maximum height", "int", "2160"),
    S("display", "display.vram_mib", "Video memory (MiB)", "int", "automatic"),

    S("3d", "display.acceleration.venus.enabled", "Vulkan (Venus)", "bool", False),
    S("3d", "display.acceleration.venus.backend", "Vulkan backend", "choice", "auto", (("Automatic", "auto"), ("KosmicKrisp", "kosmickrisp"), ("MoltenVK", "moltenvk"))),
    S("3d", "display.acceleration.neptune.enabled", "Direct3D (Neptune)", "bool", False, hint="Trusted guests only"),
    S("3d", "display.acceleration.neptune.backend", "Direct3D backend", "choice", "dxmt", (("DXMT (Direct3D 10-11)", "dxmt"), ("D3DMetal (Direct3D 9-12)", "d3dmetal"))),
    S("3d", "", "Attach driver CD", "button:3d", hint="Windows guest: run install.cmd"),
    S("3d", "", "Attach driver CD", "button:venera", hint="Windows 10: Direct3D 9-12 on Vulkan"),

    S("sound", "audio.device", "Sound card", "choice", "none", (("Intel HD Audio", "hda"), ("None", "none"))),
    S("input", "machine.tablet", "Tablet", "bool", False, hint="Absolute pointer, no capture"),
    S("input", "machine.ps2", "PS/2", "bool", True, hint="Keyboard and mouse"),
    S("serial", "serial.stdin", "Terminal input", "bool", False, hint="Ctrl-A x: power off"),
    S("serial", "serial.output", "Output file", default="terminal"),
    S("serial", "", "Virtio console (hvc0)", "heading"),
    S("serial", "console.id", "ID", default="none"),
    S("serial", "console.output", "Output file", default="none"),
    S("serial", "console.socket", "Socket", default="none"),
    S("serial", "machine.transport.console", "virtio transport", "choice", "pci", TRANSPORT),
    S("rng", "rng.id", "ID"),
    S("rng", "machine.transport.rng", "virtio transport", "choice", "pci", TRANSPORT),
    S("control", "control.socket", "Control socket", default="none", hint="Required for the viewer window"),
]
BY_KEY = {s.key: s for s in SETTINGS if s.key}


NOTES = (*setup_lib.DISC_NOTES.values(), "# The installer's disc. ")     # (that one has been worded otherwise)


# ---- vm.toml, line by line -----------------------------------------------------------------------


class Literal(str):
    """A value as it is written in the file, with its comment."""


def _written(value: Any) -> str:
    if isinstance(value, Literal):
        return str(value)
    if isinstance(value, dict):
        return "{ " + ", ".join(f"{k} = {_written(v)}" for k, v in value.items()) + " }"
    return setup_lib.format_toml_value(value)


def _path_of(name: str) -> Tuple[str, ...]:
    """a."b c".d as its parts."""
    path, at = [], tomllib.loads(f"{name} = 0")
    while isinstance(at, dict):
        (part, at), = at.items()
        path.append(part)
    return tuple(path)


class Key(NamedTuple):
    path: Tuple[str, ...]
    start: int
    end: int            # the line after it
    value: Any


class Table:
    def __init__(self, name: Tuple[str, ...], header: int, index: Optional[int]) -> None:
        self.name, self.header, self.index, self.keys = name, header, index, []     # index: in its [[list]], None for a [table]

    @property
    def end(self) -> int:
        return self.keys[-1].end if self.keys else self.header + 1


class Lines:
    """The file's lines, changed one key or table at a time. What it cannot place comes out wrong, which edited() finds and refuses."""

    def __init__(self, text: str) -> None:
        self.lines = text.split("\n")
        self.eol = "\r" if self.lines[0].endswith("\r") else ""

    def tables(self) -> List[Table]:
        found, count, n = [Table((), -1, None)], {}, 0
        while n < len(self.lines):
            code = setup_lib._strip_comment(self.lines[n]).strip()
            if code.startswith("["):
                many = code.startswith("[[")
                name = _path_of(code.strip("[] \t"))
                count[name] = count.get(name, -1) + 1
                found.append(Table(name, n, count[name] if many else None))
            elif code:
                end = n + 1
                while True:     # a list or a string may go on over more lines
                    try:
                        value = tomllib.loads("\n".join(self.lines[n:end]) + "\n")
                        break
                    except tomllib.TOMLDecodeError:
                        end += 1
                        if end > len(self.lines):
                            raise
                path = _path_of(code.partition("=")[0])
                for part in path:
                    value = value[part]
                found[-1].keys.append(Key(path, n, end, value))
                n = end - 1
            n += 1
        return found

    def _find(self, table: Tuple[str, ...], index: Optional[int], name: str) -> Tuple[Optional[Key], Tuple[str, ...]]:
        """The key's line, or that of the inline table it is in, with the rest of its path."""
        full = (*table, name)
        for t in self.tables():
            if t.index != index or index is not None and t.name != table:
                continue
            for key in t.keys:
                path = (*t.name, *key.path)
                if full[:len(path)] == path and (path == full or isinstance(key.value, dict)):
                    return key, full[len(path):]
        return None, ()

    def _replace(self, key: Key, value: Any) -> None:
        old = self.lines[key.start:key.end]
        if len(old) > 1 and any(setup_lib._strip_comment(line) != line for line in old):
            raise SetupError(f"line {key.start + 1}: {'.'.join(key.path)} has comments between its values: change it in the file itself")
        code = setup_lib._strip_comment(old[0])
        rest = code[len(code.rstrip()):] + old[0][len(code):] if len(old) == 1 else self.eol
        self.lines[key.start:key.end] = [f"{code.partition('=')[0].rstrip()} = {_written(value)}{rest}"]

    def set(self, table: Tuple[str, ...], index: Optional[int], name: str, value: Any) -> None:
        key, rest = self._find(table, index, name)
        if key and rest:
            whole = copy.deepcopy(key.value)
            at = whole
            for part in rest[:-1]:
                at = at.setdefault(part, {})
            at[rest[-1]] = value
            value = whole
        if key:
            return self._replace(key, value)
        line = f"{name} = {_written(value)}"
        tables = self.tables()
        there = next((t for t in tables if t.name == table and t.index == index and t.header >= 0), None)
        if there:
            self.lines.insert(there.end, line + self.eol)
        else:
            self._insert([t for t in tables if t.name[:1] == table[:1] and t.index is None], [f"[{'.'.join(table)}]", line])

    def _insert(self, after: List[Table], block: List[str]) -> None:
        """A block after the last of these tables, or at the end of the file."""
        at = after[-1].end if after else next((n + 1 for n in reversed(range(len(self.lines))) if self.lines[n].strip()), 0)
        new = [line + self.eol for line in (["", *block] if at else block)]
        self.lines[at:at] = new if at < len(self.lines) else [*new, ""]

    def remove(self, table: Tuple[str, ...], index: Optional[int], name: str) -> None:
        key, rest = self._find(table, index, name)
        if key and rest:
            whole = copy.deepcopy(key.value)
            at = whole
            for part in rest[:-1]:
                at = at.get(part, {})
            at.pop(rest[-1], None)
            self._replace(key, whole)
        elif key:
            del self.lines[key.start:key.end]

    def _cut(self, start: int, end: int) -> None:
        if end < len(self.lines) - 1 and not self.lines[end].strip() and (start == 0 or not self.lines[start - 1].strip()):
            end += 1     # one of the two empty lines around it
        del self.lines[start:end]

    def remove_table(self, name: Tuple[str, ...], index: Optional[int] = None) -> None:
        for t in reversed([t for t in self.tables() if t.header >= 0 and t.index == index and (t.name == name or index is None and t.name[:len(name)] == name)]):
            start = t.header
            if start and self.lines[start - 1].strip().startswith(NOTES):     # the tool's own words about it
                start -= 1
            self._cut(start, t.end)

    def add(self, name: str, keys: Dict[str, Any], note: str = "") -> None:
        self._insert([t for t in self.tables() if t.name == (name,)], [*([note] if note else []), f"[[{name}]]", *(f"{k} = {_written(v)}" for k, v in keys.items())])

    def text(self) -> str:
        return "\n".join(self.lines)


# ---- A VM ----------------------------------------------------------------------------------------


class Device:
    def __init__(self, kind: str, values: Optional[Dict[str, Any]] = None, *, index: Optional[int] = None, disc: str = "", filled: bool = False) -> None:
        self.kind, self.values = kind, values or {}
        self.index = index      # its place in the file's [[list]], None for one that is not in it
        self.disc = disc        # which driver CD it is: one of DISCS, "virtio" or ""
        self.filled = filled    # a template put it here
        self.touched: set = set()


def shown(value: Any) -> Any:
    """A value of the file as its field has it."""
    if isinstance(value, list):
        return ", ".join(map(str, value))
    return value if isinstance(value, (bool, str)) else str(value)


def _flat(data: Dict[str, Any], prefix: str = "") -> Iterator[Tuple[str, Any]]:
    for name, value in data.items():
        if isinstance(value, dict):
            yield from _flat(value, f"{prefix}{name}.")
        elif not (isinstance(value, list) and any(isinstance(v, dict) for v in value)):
            yield f"{prefix}{name}", value


DISCS = {"3d": "driver", "venera": "venera"}     # the 3D driver CDs, each with its part of the build; Windows has the driver of one
WAITING = {disc: "\n".join([setup_lib.DISC_WAITS, *(f"# {line}" for line in setup_lib.DISC_LINES[part])]) for disc, part in DISCS.items()}
NEW = {"iso": "Install from ISO", "disk": "Import disk image", "debian": "Debian 13 cloud image", "template": "Blank vm.toml"}
TEMPLATES = {"linux": "Linux", "windows": "Windows 10", "windows7": "Windows 7"}


class Vm:
    """`kind`: one of NEW for a new VM; "" for the one called `name`."""

    def __init__(self, workspace: Path, kind: str, name: str = "") -> None:
        self.ws, self.kind, self.name, self.template = workspace, kind, name, ""
        self.settings = setup_lib.read_settings(workspace)
        self.routes = setup_lib.direct3d_routes(self.settings)
        self.values: Dict[str, Any] = {}      # of the tables; those of [[lists]] are in their devices
        self.touched: set = set()
        self.dropped: set = set()             # driver CDs the user took out, which a template leaves out
        self.text = ""
        if kind:
            self.values = {"machine.ram": "4G", "machine.vcpus": "4", "serial.stdin": True}
            self.values.update({"new.boot": "kernel"} if kind == "debian" else
                               {"display.device": "virtio-gpu", "audio.device": "hda", "machine.tablet": True, "control.socket": "vm.sock", "boot.uefi.nvram": "nvram.bin"})
            disk = {"iso": {"new.source": "new", "new.format": "qcow2" if setup_lib.find_qemu_img() else "raw"}, "disk": {"new.source": "file"},
                    "debian": {"new.source": "debian", "new.size": "16G", "new.format": "raw"}}[kind]
            self.lists = [Device("disk", {"disk.id": "root", **disk}), *([Device("cd", {"disk.id": "iso"})] if kind == "iso" else []),
                          Device("nic", {"nic.id": "net0", **({"nic.forward": "2222:22"} if kind == "debian" else {})}), Device("rng", {"rng.id": "rng0"})]
            self.fill_in("linux")
        else:
            self.read()
        self.devices = [Device(k) for k in DEVICES if k not in LISTS] + self.lists
        if not any(d.kind == "serial" for d in self.devices):
            self.devices.append(Device("serial"))
        self.sort()

    @property
    def file(self) -> Path:
        return self.ws / "vms" / self.name / "vm.toml"

    @property
    def folder(self) -> Path:
        return self.file.parent.resolve()

    def at(self, path: str) -> Path:
        """The file that a path in vm.toml names; the VM's folder need not be there yet."""
        return Path(os.path.normpath(self.folder / path))

    def sort(self) -> None:
        order = list(DEVICES)
        self.devices.sort(key=lambda d: order.index(d.kind))

    def read(self) -> None:
        try:
            self.text = self.file.read_bytes().decode()
            data = tomllib.loads(self.text)
            for name in ("disk", "nic", "rng", "console"):
                if not isinstance(data.get(name, []), list) or not all(isinstance(d, dict) for d in data.get(name, [])):
                    raise ValueError(f"{name} is not written as [[{name}]]")
        except (OSError, ValueError) as exc:
            raise SetupError(f"{self.file}: {exc}") from None
        self.values = {k: shown(v) for k, v in _flat(data)}
        boot = data.get("boot", {})
        self.values["new.boot"] = next((m for m in ("uefi", "kernel", "firmware") if m in boot), "uefi")
        self.values["new.firmware"] = next((mode for key, mode in (("code", "pair"), ("image", "image")) if key in boot.get("uefi", {})), "auto")
        self.lists = []
        for kind, name in (("disk", "disk"), ("nic", "nic"), ("rng", "rng"), ("serial", "console")):
            for n, item in enumerate(data.get(name, [])):
                values = {f"{name}.{k}": shown(v) for k, v in item.items()}
                cd = kind == "disk" and item.get("media") == "cdrom"
                if kind != "serial" or n == 0:     # natemu takes more consoles; the others stay as they are
                    self.lists.append(Device("cd" if cd else kind, values, index=n, disc=self.disc_of(str(item.get("path", ""))) if cd else ""))
        self.lists += [Device("cd", {"disk.id": "natemu3d"}, index=-1, disc=disc) for disc, lines in WAITING.items() if lines in self.text]

    # ---- values

    def store(self, device: Device, key: str) -> Tuple[Dict[str, Any], set]:
        own = device.kind in LISTS and (key.split(".")[0] in (LISTS[device.kind], "new"))
        return (device.values, device.touched) if own else (self.values, self.touched)

    def get(self, device: Device, key: str) -> Any:
        s, store = BY_KEY[key], self.store(device, key)[0]
        return store.get(key, s.default if s.kind in ("bool", "choice") else "")

    def set(self, device: Device, key: str, value: Any) -> None:
        store, touched = self.store(device, key)
        store[key] = value
        touched.add(key)
        if key == "disk.path" and device.kind == "cd":
            device.disc, device.filled = self.disc_of(str(value)), False

    def shown_settings(self, device: Device) -> List[Setting]:
        return [s for s in SETTINGS if device.kind in s.device.split() and all(self.get(device, key) in values for key, values in s.when)]

    def other(self) -> List[str]:
        """What the file has that this window does not know."""
        return [f"{k} = {v}" for k, v in self.values.items() if k not in BY_KEY and k != "new.boot"]

    def title(self, device: Device) -> str:
        same = [d for d in self.devices if d.kind == device.kind]
        return DEVICES[device.kind] + (f" {same.index(device) + 1}" if len(same) > 1 else "")

    def summary(self, device: Device) -> str:
        get = lambda key: self.get(device, key)
        name = lambda key: Path(str(get(key))).name
        if device.kind == "disk":
            source = get("new.source")
            return f"New, {get('new.size') or BY_KEY['new.size'].default}" if source == "new" else f"Debian 13, {get('new.size')}" if source == "debian" else name("disk.path") or "No image"
        if device.kind == "cd":
            return ({"3d": "natemu 3D driver", "venera": "Venera 3D driver"}[device.disc] + (" (not built)" if self.waits(device) else "")) if device.disc in DISCS else name("disk.path") or "No image"
        if device.kind == "serial":
            return (name("serial.output") or "Terminal") + (", console" if get("console.id") else "")
        return {
            "system": lambda: f"{get('machine.ram') or '2G'}, {get('machine.vcpus') or '1'} vCPUs",
            "boot": lambda: dict((v, t) for t, v in BY_KEY["new.boot"].options)[get("new.boot")] + (", legacy video" if get("boot.uefi.legacy_video") and get("new.boot") == "uefi" else ""),
            "nic": lambda: f"NAT, {get('nic.forward')}" if get("nic.forward") else "NAT",
            "3d": lambda: ", ".join(t for t, key in (("Vulkan", "venus"), ("Direct3D", "neptune")) if get(f"display.acceleration.{key}.enabled")) or "Off",
            "input": lambda: ", ".join(t for t, key in (("Tablet", "tablet"), ("PS/2", "ps2")) if get(f"machine.{key}")) or "None",
            "display": lambda: {"none": "None"}.get(get("display.device"), get("display.device")),
            "sound": lambda: "HD Audio" if get("audio.device") == "hda" else "None",
            "rng": lambda: "virtio-rng", "control": lambda: name("control.socket") or "None"}[device.kind]()

    # ---- driver CDs and templates

    def disc_file(self, disc: str) -> str:
        """The driver CD as a VM's file names it; "" when there is none."""
        if disc in DISCS:
            return setup_lib.DISC_PATHS[DISCS[disc]]
        path = self.settings["files.virtio_iso"]
        return "" if setup_lib.no_network(path) else setup_lib.from_vm(self.ws, Path(path))

    def disc_of(self, path: str) -> str:
        return next((d for d in DISCS if path.endswith(Path(self.disc_file(d)).name)), "") or ("virtio" if path and path == self.disc_file("virtio") else "")

    def waits(self, device: Device) -> bool:
        """A 3D driver CD, which is not built yet: the build puts it in."""
        return device.disc in DISCS and not (self.ws / "lib" / setup_lib.PARTS[DISCS[device.disc]].path).is_file()

    def disc_problem(self, disc: str) -> str:
        """What to do about a driver CD that is not there."""
        run = lambda what: setup_lib.command(setup_lib.REPO, self.ws, what)
        if disc == "virtio":
            return "" if self.disc_file(disc) else f"No virtio-win.iso. Run: {run('config files.virtio_iso=PATH')}"
        if not self.waits(Device("cd", disc=disc)):
            return ""
        chosen = any(setup_lib.disc_of(r) == DISCS[disc] for r in self.routes)
        return f"Not built. Run: {run('build') if chosen else run('config graphics.windows=' + ','.join([*self.routes, 'venera' if disc == 'venera' else 'dxmt']))}"

    def backend_problem(self) -> str:
        route = self.values.get("display.acceleration.neptune.backend", "dxmt")
        if not self.values.get("display.acceleration.neptune.enabled") or (self.ws / "lib" / setup_lib.PARTS[route].path).is_dir():
            return ""
        what = "build" if route in self.routes else f"config graphics.windows={','.join([*self.routes, route])}"
        return f"Not built, off until then. Run: {setup_lib.command(setup_lib.REPO, self.ws, what)}"

    def attach(self, disc: str, filled: bool = False) -> Device:
        used = {d.values.get("disk.id") for d in self.disks()}
        name = "drivers" if disc == "virtio" else "natemu3d"
        device = Device("cd", {"disk.id": name if name not in used else self.free_id("cd"), "disk.path": self.disc_file(disc)}, disc=disc, filled=filled)
        return device

    def insert(self, disc: str) -> None:
        """The user attaches a driver CD. A 3D driver takes the place of the other one, and Venera's needs Vulkan and not Neptune. Going back turns Neptune on."""
        if disc in DISCS:
            back = disc != "venera" and any(d.disc == "venera" for d in self.devices)
            self.devices = [d for d in self.devices if d.disc not in DISCS]
            self.dropped |= set(DISCS) - {disc}
        if disc == "venera":
            for key, on in (("venus", True), ("neptune", False)):
                self.set(self.devices[0], f"display.acceleration.{key}.enabled", on)
        elif disc in DISCS and back:
            self.set(self.devices[0], "display.acceleration.neptune.enabled", True)
        self.devices.append(self.attach(disc))
        self.sort()

    def disks(self) -> List[Device]:
        return [d for d in getattr(self, "devices", self.lists) if d.kind in MANY]

    def free_id(self, kind: str) -> str:
        used = {d.values.get(f"{LISTS[kind]}.id") for d in self.devices}
        first = {"nic": "net0", "rng": "rng0"}.get(kind, f"{kind}1")
        return next(i for i in (first, *(f"{kind}{n}" for n in range(1, 99))) if i not in used)

    def add(self, kind: str) -> Device:
        device = Device(kind, {f"{LISTS[kind]}.id": self.free_id(kind), **({"new.source": "new", "new.format": "qcow2" if setup_lib.find_qemu_img() else "raw"} if kind == "disk" else {})})
        self.devices.append(device)
        self.sort()
        return device

    def fill_in(self, template: str) -> None:
        """A template sets values, but none that the user set."""
        filled, self.template = setup_lib.preset(template), template
        route = setup_lib.first_route(self.settings, template) if filled.direct3d else setup_lib.NO_ROUTE
        new = {"machine.hyperv": filled.hyperv, "machine.rtc": filled.rtc, "boot.uefi.legacy_video": filled.legacy_video,
               "display.acceleration.neptune.enabled": route not in (setup_lib.NO_ROUTE, "venera"),
               "display.acceleration.neptune.backend": next((r for r in self.routes if r != "venera"), "dxmt")}
        if self.kind or route == "venera":
            new["display.acceleration.venus.enabled"] = route == "venera"
        self.values.update({k: v for k, v in new.items() if k not in self.touched})
        root = next((d for d in self.disks() if d.kind == "disk"), None)
        if root and root.index is None and root.values["new.source"] != "debian":
            root.values.update({k: v for k, v in {"new.size": filled.disk_size, "disk.bus": filled.disk_bus}.items() if k not in root.touched})
        devices = getattr(self, "devices", self.lists)
        for disc, wanted in (("virtio", filled.virtio_disc and bool(self.disc_file("virtio"))), ("3d", new["display.acceleration.neptune.enabled"]), ("venera", route == "venera")):
            there = next((d for d in devices if d.disc == disc), None)
            if wanted and not there and disc not in self.dropped:
                devices.append(self.attach(disc, filled=True))
            elif there and there.filled and not wanted:
                devices.remove(there)
        if devices is not self.lists:
            self.sort()

    # ---- saving

    def _typed(self, device: Device, s: Setting, value: Any) -> Any:
        """A field's text as its value in the file; None for no key."""
        if s.kind == "bool":
            return value
        text = str(value).strip()
        if not text:
            return None
        try:
            if s.kind == "int":
                return int(text)
            if s.kind == "ports":
                return setup_lib.parse_forwards([text])
            if s.key == "machine.ram":
                setup_lib.parse_size(text)
        except ValueError:
            raise SetupError(f"{s.label.strip()}: {text!r} is not a number") from None
        except SetupError as exc:
            raise SetupError(f"{s.label.strip()}: {exc}") from None
        if s.key == "engine.speculation_barriers":
            return text == "true"
        return self._file(device, s, text) if s.kind == "file" else text

    def _file(self, device: Device, s: Setting, text: str) -> str:
        """A path as typed when it is good from the VM's folder, else in full."""
        path = setup_lib.user_file("", text)
        if os.path.isfile(self.at(text)):
            return text
        if not os.path.isfile(path):
            raise SetupError(f"{self.title(device)}, {s.label.lower()}: no such file: {text}")
        return path

    def _changes(self, device: Device, now: Dict[str, Any], prefix: str) -> Dict[str, Any]:
        """The keys to set, or to take out (None): `now` is what the file has."""
        out = {}
        store = device.values if prefix else self.values
        touched = device.touched if prefix else self.touched
        for s in self.shown_settings(device):
            if not s.key or s.key.startswith("new.") or not s.key.startswith(prefix) or not prefix and s.key.split(".")[0] in LISTS.values():
                continue
            if s.key not in store and s.key not in touched:
                continue
            key, value = s.key[len(prefix):], store.get(s.key, "")
            if key in now and shown(now[key]) == value:
                continue
            value = self._typed(device, s, value)
            if key in now and now[key] == value or key not in now and (value is None or s.kind in ("bool", "choice") and value == s.default and s.key != "display.acceleration.neptune.backend"):
                continue
            out[key] = value
        return out

    def _new_disk(self, device: Device, go: bool) -> Dict[str, Any]:
        """The file of a disk that is to be made or taken in: its path and backing keys. `go`: make it."""
        source, name = device.values["new.source"], device.values.get("disk.id", "").strip()
        title, stem = self.title(device), "disk" if name == "root" else name
        mode, compress, form = (self.get(device, f"new.{k}") for k in ("mode", "compress", "format"))
        if source == "new" or compress != "none" and mode == "copy":
            if (source == "file" or form == "qcow2") and not setup_lib.find_qemu_img():
                raise SetupError(f"{title}: qcow2 needs qemu-img: brew install qemu")
        if source == "new":
            try:
                size = setup_lib.parse_size(self.get(device, "new.size") or BY_KEY["new.size"].default)
            except SetupError as exc:
                raise SetupError(f"{title}, size: {exc}") from None
            made = f"{stem}.{form}"
        else:
            given = str(device.values.get("disk.path", "")).strip()
            if not given:
                raise SetupError(f"{title}: no disk image chosen")
            src = self.at(self._file(device, BY_KEY["disk.path"], given))
            if mode == "use":
                return {}
            made = f"{stem}.qcow2" if mode == "overlay" or compress != "none" else stem + (src.suffix.lower() if src.suffix.lower() in (".qcow2", ".raw", ".img") else ".raw")
        out = self.folder / made
        if out.exists():
            raise SetupError(f"{title}: {out} exists already. Change the disk's ID")
        if source == "file" and mode == "overlay":
            return {"path": made, "backing": str(src)}     # natemu makes the overlay at its first start
        if go and source == "new" and form == "qcow2":
            setup_lib.create_qcow2_image(out, size)
        elif go and source == "new":
            with open(out, "xb") as f:
                f.truncate(size)
        elif go:
            print(f"==> Copying {src}")
            setup_lib.compress_disk(src, out, compress) if compress != "none" else setup_lib._clone_raw_disk(src, out)
        return {"path": made}

    def _firmware(self, go: bool) -> Dict[str, Any]:
        """The [boot.uefi] keys that name the firmware, for a new VM or another choice."""
        mode, boot = self.values.get("new.firmware", "auto"), next(d for d in self.devices if d.kind == "boot")
        names = {"image": ["image"], "pair": ["code", "vars"], "auto": []}[mode]
        for name in names:
            if not str(self.values.get(f"boot.uefi.{name}", "")).strip():
                raise SetupError(f"Boot, {BY_KEY[f'boot.uefi.{name}'].label.lower()}: no file chosen")
        given = [self._file(boot, BY_KEY[f"boot.uefi.{n}"], str(self.values[f"boot.uefi.{n}"]).strip()) for n in names]
        if given and not self.kind:
            return {**dict.fromkeys(("image", "code", "vars")), **dict(zip(names, given))}
        found = setup_lib.find_ovmf(self.ws, given or None)
        put = setup_lib.stage_ovmf(self.ws, found, self.folder) if go else {k: "x" for k in ("image", "code", "vars") if k in found}
        self.firmware_note = found.get("note")
        return {k: put.get(k) for k in ("image", "code", "vars")}

    def new_text(self, go: bool = False) -> str:
        """The file with what was changed here, and every other line as it was. `go`: also make the disks and put the firmware in place."""
        lines, data = Lines(self.text), tomllib.loads(self.text)
        want = copy.deepcopy(data)
        ids = [d.values.get(f"{LISTS[d.kind]}.id", "").strip() for d in self.disks()]
        for d in self.devices:
            if d.kind in ADDED and not d.values.get(f"{LISTS[d.kind]}.id", "").strip():
                raise SetupError(f"{self.title(d)}: no ID")
        if len(set(ids)) < len(ids):
            raise SetupError(f"Two disks have the ID {next(i for i in ids if ids.count(i) > 1)!r}")

        def put(table: Tuple[str, ...], index: Optional[int], key: str, value: Any) -> None:
            *more, name = key.split(".")
            table = (*table, *more)
            at = want.setdefault(table[0], [])[index] if index is not None else want
            for part in table if index is None else more:
                at = at.setdefault(part, {}) if value is not None else at.get(part, {})
            if value is None:
                at.pop(name, None)
                lines.remove(table, index, name)
            else:
                at[name] = tomllib.loads(f"x = {_written(value)}")["x"]
                lines.set(table, index, name, value)

        # the tables
        now = dict(_flat(data))
        method = self.values.get("new.boot", "uefi")
        changes: Dict[str, Any] = {}
        for d in self.devices:
            changes.update(self._changes(d, now, ""))
        if method == "uefi" and (not now.get("boot.uefi.image") and not now.get("boot.uefi.code") or {"new.firmware", "boot.uefi.image", "boot.uefi.code", "boot.uefi.vars"} & self.touched):
            files = {f"boot.uefi.{name}": value for name, value in self._firmware(go).items()}
            changes = {**{k: v for k, v in files.items() if v != now.get(k)}, **{k: v for k, v in changes.items() if k not in files}}
        if self.kind == "debian" and not self.text:     # only to be checked: the image has its own
            changes.setdefault("boot.kernel.image", "vmlinuz")
        for other in set(data.get("boot", {})) - {method}:
            lines.remove_table(("boot", other))
            del want["boot"][other]
        neptune = "display.acceleration.neptune."
        if changes.get(neptune + "enabled") and self.backend_problem():     # the build finds these lines and turns it on
            changes[neptune + "enabled"] = Literal(f"{setup_lib.ROUTE_WAITS.removeprefix('enabled = ')}: true once tools/workspace build has made it")
            changes[neptune + "backend"] = self.get(self.devices[0], neptune + "backend")
        elif not self.values.get(neptune + "enabled") and neptune + "enabled" not in now:
            changes.pop(neptune + "backend", None)
        for key, value in sorted(changes.items(), key=lambda kv: list(BY_KEY).index(kv[0])):
            if isinstance(value, Literal):     # with its comment, and the backend on the line after it
                for old in (key, neptune + "backend"):
                    put((), None, old, None)
            put((), None, key, value)
        # the lists
        gone: List[Tuple[str, int]] = []
        for kind, name in (("disk", "disk"), ("nic", "nic"), ("rng", "rng"), ("serial", "console")):
            mine = [d for d in self.devices if LISTS.get(d.kind) == name]
            kept = {d.index for d in mine}
            gone += [(name, n) for n in range(len(data.get(name, []))) if n not in kept and not (name == "console" and n > 0)]
            for d in mine:
                if d.index is None or d.index < 0:
                    continue
                if d.kind == "serial" and not d.values.get("console.id", "").strip():
                    gone.append((name, d.index))
                    continue
                if d.kind in MANY and "disk.path" in d.touched and not str(d.values.get("disk.path", "")).strip():
                    raise SetupError(f"{self.title(d)}: no image chosen")
                for key, value in self._changes(d, data[name][d.index], f"{name}.").items():
                    put((name,), d.index, key, value)
        for name, n in sorted(gone, reverse=True):
            lines.remove_table((name,), n)
            del want[name][n]
            if not want[name]:
                del want[name]
        for disc, waiting in WAITING.items():
            if waiting in self.text and not any(d.index == -1 and d.disc == disc for d in self.devices):
                note = setup_lib.DISC_NOTES["3d"] + "\n"
                whole = lines.text()
                lines = Lines(whole.replace(note + waiting, waiting).replace("\n" + waiting + "\n", "", 1))
        for d in sorted((d for d in self.devices if d.kind in LISTS and d.index is None), key=lambda d: d.kind == "disk"):     # CDs first, as the installers were tried
            name = LISTS[d.kind]
            if d.kind == "serial" and not d.values.get("console.id", "").strip():
                if any(str(v).strip() for k, v in d.values.items() if k in ("console.output", "console.socket")):
                    raise SetupError("Serial, consoles: the virtio console has no ID")
                continue
            if self.waits(d):
                lines._insert([t for t in lines.tables() if t.name == ("disk",)], [setup_lib.DISC_NOTES["3d"], *WAITING[d.disc].split("\n")])
                continue
            made = self._new_disk(d, go) if d.kind == "disk" and d.values["new.source"] != "debian" else {"path": "disk.raw"} if d.kind == "disk" else {}
            values = self._changes(d, {}, f"{name}.")
            if d.kind == "cd":
                if "path" not in values and d.disc not in DISCS:
                    raise SetupError(f"{self.title(d)}: no ISO image chosen")
                values.update({"media": "cdrom", "readonly": True})
            values.update(made)
            values = {k: v for k, v in sorted(values.items(), key=lambda kv: kv[0] != "id") if v is not None}
            lines.add(name, values, setup_lib.DISC_NOTES.get("iso" if d.values.get("disk.id") == "iso" else "3d" if d.disc in DISCS else d.disc, "") if d.kind == "cd" else "")
            want.setdefault(name, []).append({k: tomllib.loads(f"x = {_written(v)}")["x"] for k, v in values.items()})
        text = lines.text()
        with contextlib.suppress(ValueError):
            if _full(tomllib.loads(text)) == _full(want):
                return text
        raise SetupError(f"{self.file}: this file is written in a way that cannot be changed here without harm to the rest of it. Change it in an editor")

    def check(self) -> None:
        """SetupError says what is wrong with the settings. Changes nothing."""
        if self.kind:
            self.name = setup_lib.validate_vm_name(self.name)
            if self.folder.exists() and any(self.folder.iterdir()):
                raise SetupError(f"Name: {self.folder} exists already")
            if self.values.get("control.socket") == "vm.sock":
                setup_lib.validate_control_socket_path(self.folder)
            if self.kind == "debian" and not setup_lib.boot_files.find_debugfs():
                raise SetupError("Debian needs e2fsprogs: brew install e2fsprogs")
        elif self.file.read_bytes().decode(errors="replace") != self.text:
            raise SetupError("vm.toml was changed by another program. Cancel and open the VM again")
        self.ask_natemu(self.new_text())

    def ask_natemu(self, text: str) -> None:
        """natemu reads the settings and stops at a runtime that does not exist, before it opens or makes anything."""
        natemu = self.ws / "bin" / "natemu"
        if not natemu.is_file():
            return
        with tempfile.TemporaryDirectory() as tmp:
            file, none = Path(tmp, "vm.toml"), f"{tmp}/none"
            file.write_text(text, encoding="utf-8")
            r = subprocess.run([str(natemu), "--config", str(file), "--runtime", none, "--fexc", none], capture_output=True, text=True, stdin=subprocess.DEVNULL, timeout=30)
            said = r.stderr.strip()
            if none not in said:
                raise SetupError((said.splitlines() or [f"natemu refuses this vm.toml (exit {r.returncode})"])[-1].replace(f"{tmp}/", "").removeprefix("natemu: "))

    def save(self) -> None:
        """Makes the VM, or writes the changes; what can take long says so on the terminal."""
        self.check()
        fresh = bool(self.kind) and not self.folder.exists()
        try:
            if self.kind:
                self.folder.mkdir(parents=True, exist_ok=True)
            if self.kind == "debian":
                root = next((d for d in self.devices if d.kind == "disk" and d.values["new.source"] == "debian"), None)
                if not root:
                    raise SetupError("The Debian disk is not in the list")
                setup_lib.create_debian_vm(self.ws, self.name, disk_size=self.get(root, "new.size") or "16G", disk_format=self.get(root, "new.format"),
                                           disk_bus=self.get(root, "disk.bus"), net=False,
                                           display=self.values.get("display.device", "none"), tablet=False, audio="none", control_socket=False)
                self.text = self.file.read_text(encoding="utf-8")
                data = tomllib.loads(self.text)
                for d in self.devices:     # the ones it wrote are the ones in the list
                    ids = [i["id"] for i in data.get(LISTS.get(d.kind, ""), [])]
                    d.index = 0 if d is root else ids.index(d.values["rng.id"]) if d.kind == "rng" and d.values["rng.id"] in ids else None
            elif self.kind and not self.text:
                self.text = f"# {self.name}. Relative paths resolve from this file's folder. Every setting: docs/guide/configuration.md\n"
            text = self.new_text(go=True)
            self.ask_natemu(text)
            if text != self.text or self.kind:
                setup_lib._atomic_write_text(self.file.resolve(), text)
        except BaseException:
            if fresh:
                shutil.rmtree(self.folder, ignore_errors=True)
            raise

    def next_steps(self) -> List[str]:
        """What to tell the user after save()."""
        on, disc = self.values.get("display.acceleration.neptune.enabled"), next((d.disc for d in self.devices if d.disc in DISCS and d.index is None), "")
        virtio = any(d.disc == "virtio" for d in self.devices)
        notes = [f"Note: {self.firmware_note}"] if self.kind and getattr(self, "firmware_note", None) else []
        if self.kind == "iso":
            notes += setup_lib.installer_notes(self.template, net=any(d.kind == "nic" for d in self.devices), drivers=virtio)
        if self.kind or disc or "display.acceleration.neptune.enabled" in self.touched and on:
            parts = setup_lib.windows_parts(self.ws, route="venera" if disc == "venera" else self.values.get("display.acceleration.neptune.backend", "dxmt") if on else setup_lib.NO_ROUTE,
                                            display_dev=self.values.get("display.device", "none"), driver_disc=bool(disc), virtio_iso=virtio and self.template == "windows" and bool(self.kind))
            notes += parts.next_steps
        return notes


def _full(data: Any) -> Any:
    """Without empty tables, which say nothing."""
    if isinstance(data, dict):
        return {k: v for k, v in ((k, _full(v)) for k, v in data.items()) if v != {}}
    return data
