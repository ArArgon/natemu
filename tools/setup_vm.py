# /// script
# requires-python = ">=3.11"
# dependencies = [
#     "textual==3.1.0",
# ]
# ///
"""DRAFT of the VM window: a VM's hardware on the left, every setting of the chosen part on the right. The data are samples and nothing is written.

    uv run --script tools/setup_vm.py new | existing

SETTINGS is the whole of the panels: a new natemu setting is one new line in it. A test can hold it to natemu's own list: read KEYS (and the braces
of DEVICE_KEYS) out of crates/launch/src/config.rs with a regular expression, and compare with the keys here that do not start with "new.";
[[rng]], [[console]] and the ids are not in that list (--set does not take them), so the test names those few itself."""
from __future__ import annotations

from pathlib import Path
import sys
from typing import Any, Dict, List, NamedTuple, Optional, Tuple

from textual import on, widgets
from textual.app import App, ComposeResult
from textual.containers import Horizontal, Vertical, VerticalScroll
from textual.screen import ModalScreen
from textual.widgets import Button, Header, Input, Label, OptionList, Select, Static
from textual.widgets.option_list import Option


class Setting(NamedTuple):
    device: str         # one of DEVICES; "disk cd" is in both panels
    key: str            # as in vm.toml; "new." for what is no key there, "" for a heading, a note or a button
    label: str
    line: str
    kind: str = "text"      # text, bool, choice, heading, note, or button:DISC
    default: Any = ""       # what natemu does without the key; for a text it is shown greyed
    options: Tuple[Tuple[str, str], ...] = ()


S = Setting
ATTACH = (("PCI", "pci"), ("Memory-mapped (mmio)", "mmio"))
SLOT = "Memory-mapped is only for a Linux kernel started directly."
DEVICES = {"system": "System", "boot": "Boot", "disk": "Hard disk", "cd": "CD", "nic": "Network", "display": "Display", "3d": "3D graphics", "sound": "Sound",
           "input": "Input", "serial": "Serial, consoles", "rng": "Random numbers", "control": "Control"}
MANY = ("disk", "cd")
ADDED = (*MANY, "nic", "rng")     # what Add and Remove take; natemu has one network card and one source of random numbers at most

SETTINGS = [
    S("system", "machine.ram", "Memory", "Such as 4G or 512M.", default="2G"),
    S("system", "machine.vcpus", "Processors", "How many the VM has.", default="1"),
    S("system", "machine.on_reset", "On a restart", "What happens when the VM restarts itself.", "choice", "restart", (("Start it again", "restart"), ("End natemu", "exit"))),
    S("system", "engine.fp", "Floating point", "Exact is slower. Use it when a program computes wrong numbers.", "choice", "fast", (("Fast", "fast"), ("Exact", "accurate"))),
    S("system", "machine.hyperv", "Hyper-V", "Tells the system it runs in a VM, in the way Windows and Linux know.", "bool", True),
    S("system", "machine.host_info", "Show the Mac's chip", "The VM sees the name, speed and caches of this Mac's processor.", "bool", True),
    S("system", "engine.compile_cache", "Compile cache", "Folder that keeps translated code, so later starts are faster; off for none.", default="your user cache folder"),
    S("system", "engine.compile_cache_mb", "Cache limit, MiB", "The oldest code goes when the folder gets this full.", default="as much as the VM's memory"),
    S("system", "", "Rarely changed", "", "heading"),
    S("system", "machine.smbios", "Machine description", "Tables that give the VM a maker and a model name.", "bool", True),
    S("system", "machine.pvpanic", "Stop on a crash", "Ends the run when the VM's kernel crashes.", "bool", True),
    S("system", "machine.mailbox", "Processor mailbox", "How the other processors are started; off does it as an old PC does.", "bool", True),
    S("system", "engine.speculation_barriers", "Speculation barriers", "On this lets Linux leave out its slow Meltdown fix.", "choice", "", (("Automatic", ""), ("On", "true"), ("Off", "false"))),
    S("system", "machine.shared_code_mib", "Code memory, MiB", "Room for translated code, for all processors together.", default="an eighth of the memory"),
    S("system", "machine.shadow_pool_pages", "Page-table pages", "The most each processor may use to map the VM's memory.", default="16384"),
    S("system", "engine.fexc", "Translator file", "natemu's own part.", default="the workspace's"),
    S("system", "engine.runtime", "Runtime file", "natemu's own part.", default="the workspace's"),
    S("system", "engine.renderer", "3D part, folder", "natemu's own part, used with 3D graphics.", default="the workspace's"),

    S("boot", "new.boot", "The VM starts with", "Only the matching part below is used.", "choice", "uefi",
      (("UEFI, as a PC does", "uefi"), ("A Linux kernel file", "kernel"), ("Another firmware file", "firmware"))),
    S("boot", "", "UEFI", "", "heading"),
    S("boot", "boot.uefi.image", "UEFI file", "An OVMF.fd file.", default="found by the tool"),
    S("boot", "boot.uefi.nvram", "Variables file", "Keeps the boot order and the like from one start to the next.", default="none: forgotten at every stop"),
    S("boot", "boot.uefi.legacy_video", "Legacy video", "Old-style video BIOS under UEFI.", "bool", False),
    S("boot", "boot.uefi.code", "or: code file", "For an OVMF that comes in two files. Leave the UEFI file empty then.", default="not used"),
    S("boot", "boot.uefi.vars", "and variables", "The second of the two files.", default="not used"),
    S("boot", "", "A Linux kernel file", "", "heading"),
    S("boot", "boot.kernel.image", "Kernel", "The kernel file (vmlinuz).", default="not used"),
    S("boot", "boot.kernel.initrd", "initrd", "Its start-up file system.", default="none"),
    S("boot", "boot.kernel.cmdline", "Command line", "What the kernel is told, such as root=/dev/vda1.", default="empty"),
    S("boot", "", "Another firmware file", "", "heading"),
    S("boot", "boot.firmware.image", "Firmware file", "Started in place of UEFI.", default="not used"),
    S("boot", "boot.firmware.start", "Starts", "", "choice", "reset", (("As a PC at power-on", "reset"), ("In flat 32-bit mode", "flat32"))),

    S("disk", "disk.path", "File", "Leave it empty for a new disk. Remove takes a disk out of the VM; its file stays.", default="a new file"),
    S("disk", "new.size", "Size of a new disk", "Such as 64G. The file grows as the disk fills.", default="20G"),
    S("disk", "new.format", "Format of a new disk", "", "choice", "qcow2", (("qcow2", "qcow2"), ("raw", "raw"))),
    S("disk", "disk.bus", "Connected by", "virtio is faster and needs a driver in the VM; SATA works as in a PC.", "choice", "virtio", (("virtio", "virtio"), ("SATA", "sata"))),
    S("disk", "disk.snapshot", "Throwaway", "Forgets all changes to this disk when the VM stops.", "bool", False),
    S("cd", "disk.path", "File", "An .iso file. Once a system is installed, take its installer's CD out with Remove; the file stays.", default="no file chosen"),
    S("disk cd", "", "Rarely changed", "", "heading"),
    S("disk", "disk.readonly", "Read only", "The VM cannot write to it.", "bool", False),
    S("disk", "disk.backing", "Based on", "The disk file that this qcow2 file holds only the changes to.", default="none"),
    S("disk", "machine.transport.disk", "virtio disks on", f"One choice for all disks. {SLOT}", "choice", "pci", ATTACH),
    S("disk cd", "disk.media", "Seen as", "", "choice", "disk", (("A hard disk", "disk"), ("A CD", "cdrom"))),
    S("disk cd", "disk.id", "Name in vm.toml", "", default="set by the tool"),

    S("nic", "nic.forward", "Ports, Mac:VM", "How the Mac reaches the VM. 2222:22 is for ssh -p 2222 NAME@127.0.0.1.", default="none; such as 2222:22, 8080:80"),
    S("nic", "nic.host_loopback", "Reach the Mac", "The VM reaches programs that listen on the Mac's 127.0.0.1, as 10.0.2.2.", "bool", False),
    S("nic", "", "Attach driver CD", "virtio-win.iso: a system without a virtio network driver, such as Windows, gets it from this CD.", "button:virtio"),
    S("nic", "", "Rarely changed", "", "heading"),
    S("nic", "machine.transport.nic", "Attached to", SLOT, "choice", "pci", ATTACH),
    S("nic", "nic.id", "Name in vm.toml", "", default="set by the tool"),

    S("display", "display.device", "Screen", "3D graphics needs virtio-gpu. None leaves the text console.", "choice", "none",
      (("virtio-gpu: any size", "virtio-gpu"), ("bochs: one size", "bochs"), ("None", "none"))),
    S("display", "new.window", "Open the window", "Shows the screen in a window when the VM starts. It needs the socket under Control.", "bool", True),
    S("display", "display.width", "Width", "The size the VM is told to prefer.", default="1024"),
    S("display", "display.height", "Height", "", default="768"),
    S("display", "", "Rarely changed", "", "heading"),
    S("display", "display.max_width", "Largest width", "The most the window can ask for (virtio-gpu).", default="3840"),
    S("display", "display.max_height", "Largest height", "", default="2160"),
    S("display", "display.vram_mib", "Video memory, MiB", "4, 8, 16, 32, 64, 128 or 256.", default="64 with virtio-gpu, else 32"),

    S("3d", "display.acceleration.venus.enabled", "Vulkan (Venus)", "Used by Mesa's driver, which Linux systems have, and by Venera (not on natemu's driver CD yet).", "bool", False),
    S("3d", "display.acceleration.venus.backend", "  drawn by", "On the Mac. KosmicKrisp needs macOS 26; MoltenVK has fewer features.", "choice", "auto",
      (("Automatic", "auto"), ("KosmicKrisp", "kosmickrisp"), ("MoltenVK", "moltenvk"))),
    S("3d", "display.acceleration.neptune.enabled", "Direct3D (Neptune)", "Used by natemu's Windows driver, which is on the driver CD. Only with programs you trust.", "bool", False),
    S("3d", "display.acceleration.neptune.backend", "  drawn by", "On the Mac. DXMT: Direct3D 10 and 11. D3DMetal: 10 to 12, and 9 slowly; it needs Rosetta and Apple's toolkit.", "choice", "dxmt",
      (("DXMT", "dxmt"), ("D3DMetal", "d3dmetal"))),
    S("3d", "", "Attach driver CD", "natemu's Direct3D driver. In the VM, open this CD and run install.cmd.", "button:3d"),

    S("sound", "audio.device", "Sound card", "You hear it through the VM's window.", "choice", "none", (("HD Audio", "hda"), ("None", "none"))),
    S("input", "machine.tablet", "Tablet", "The mouse moves in and out of the VM's window freely.", "bool", False),
    S("input", "machine.ps2", "PS/2", "A PC's keyboard and mouse.", "bool", True),
    S("serial", "serial.stdin", "Type into it", "Your terminal's keys go to the VM's serial port. Ctrl-A x stops the VM.", "bool", False),
    S("serial", "serial.output", "Output goes to", "A file for what the serial port prints.", default="the terminal"),
    S("serial", "", "Extra console (Linux: /dev/hvc0)", "", "heading"),
    S("serial", "console.id", "Name", "Give it a name to have one.", default="none"),
    S("serial", "console.output", "Output goes to", "A file; what the VM writes is added to its end.", default="none"),
    S("serial", "console.socket", "Socket", "A program that connects to it talks to this console.", default="none"),
    S("serial", "machine.transport.console", "Attached to", SLOT, "choice", "pci", ATTACH),
    S("rng", "rng.id", "Name in vm.toml", "The VM gets good random numbers from the Mac.", default="rng0"),
    S("rng", "machine.transport.rng", "Attached to", SLOT, "choice", "pci", ATTACH),
    S("control", "control.socket", "Socket", "The VM's window and other programs reach the VM through this file.", default="none: the VM has no window"),
]
TEMPLATES = {"Linux": {"new.size": "20G", "disk.bus": "virtio", "machine.hyperv": True, "boot.uefi.legacy_video": False},
             "Windows 10 or 11": {"new.size": "64G", "disk.bus": "sata", "machine.hyperv": True, "boot.uefi.legacy_video": False},
             "Windows 7, 64-bit": {"new.size": "64G", "disk.bus": "sata", "machine.hyperv": False, "boot.uefi.legacy_video": True}}
DEFAULTS = {s.key: s.default for s in SETTINGS if s.key}


class Device:
    shared: Dict[str, Any] = {}     # machine.transport.*: one value for every device of a kind

    def __init__(self, kind: str, values: Optional[Dict[str, Any]] = None, disc: str = "") -> None:
        self.kind, self.values, self.disc = kind, values or {}, disc     # disc: which driver CD it is
        self.touched: set = set()       # what the user set, which a template leaves alone

    def settings(self) -> List[Setting]:
        known = [s for s in SETTINGS if self.kind in s.device.split()]
        if self.kind == "disk" and self.values.get("disk.path"):     # it is there already
            known = [s for s in known if s.key not in ("new.size", "new.format")]
        other = [S(self.kind, key, key, "") for key in self.values if key not in {s.key for s in known}]
        return known + ([S(self.kind, "", "Also in vm.toml", "", "heading")] + other if other else [])

    def store(self, key: str) -> Dict[str, Any]:
        return self.shared if key.startswith("machine.transport") else self.values

    def get(self, key: str) -> Any:
        return self.store(key).get(key, DEFAULTS.get(key, ""))

    def summary(self) -> str:
        get, name = self.get, lambda key: Path(str(self.values.get(key) or "")).name
        if self.kind == "system":
            return f"{get('machine.ram')}, {get('machine.vcpus')} processors"
        if self.kind == "boot":
            return {"uefi": "UEFI", "kernel": "Linux kernel", "firmware": "a firmware file"}[get("new.boot")] + (", legacy video" if get("boot.uefi.legacy_video") else "")
        if self.kind == "disk":
            return name("disk.path") or f"new, {get('new.size')}"
        if self.kind == "cd":
            return "natemu's 3D driver" if self.disc == "3d" else name("disk.path") or "no file chosen"
        if self.kind == "nic":
            return f"ports {self.values['nic.forward']}" if self.values.get("nic.forward") else "no ports"
        if self.kind == "3d":
            return ", ".join(t for t, key in (("Vulkan", "venus"), ("Direct3D", "neptune")) if get(f"display.acceleration.{key}.enabled")) or "off"
        if self.kind == "input":
            return ", ".join(t for t, key in (("tablet", "tablet"), ("PS/2", "ps2")) if get(f"machine.{key}")) or "none"
        if self.kind == "serial":
            return ("this terminal" if not self.values.get("serial.output") else name("serial.output")) + (", 1 console" if self.values.get("console.id") else "")
        return {"display": get("display.device"), "sound": {"hda": "HD Audio", "none": "none"}[get("audio.device")], "rng": "on",
                "control": name("control.socket") or "none"}[self.kind]


def cd(name: str, path: str, disc: str = "") -> Device:
    return Device("cd", {"disk.id": name, "disk.media": "cdrom", "disk.path": path}, disc)


def sample(which: str) -> Tuple[str, str, List[Device], Dict[str, Tuple[str, str]]]:
    """Name, template, devices, and each driver disc: its file, or "" and what to do about it."""
    new = which == "new"
    devices = [Device("system", {"machine.ram": "4G", "machine.vcpus": "4", **({} if new else {"debug.pcid.slots": "8"})}),
               Device("boot", {"boot.uefi.nvram": "nvram.bin"}),
               Device("disk", {"disk.id": "root", **({} if new else {"disk.path": "disk.qcow2", "disk.bus": "sata"})}),
               cd("iso", "~/Downloads/Win10_22H2_x64.iso"), *([] if new else [cd("drivers", "../../resources/supplied/virtio-win.iso", "virtio")]),
               Device("nic", {"nic.id": "net0", **({} if new else {"nic.forward": "3389:3389"})}), Device("display", {"display.device": "virtio-gpu"}),
               Device("3d", {"display.acceleration.neptune.enabled": True} if new else {}), Device("sound", {"audio.device": "hda"}),
               Device("input", {"machine.tablet": True}), Device("serial", {"serial.stdin": True}), Device("rng", {"rng.id": "rng0"}),
               Device("control", {"control.socket": "vm.sock"})]
    if new:
        return "windows", "Windows 10 or 11", devices, {
            "3d": ("../../lib/windows/natemu-neptune.iso", ""), "virtio": ("", "virtio-win.iso is not chosen yet. Run: tools/workspace config files.virtio_iso=PATH")}
    return "win10", "", devices, {"3d": ("", "This CD is not built yet. Run: tools/workspace config graphics.windows=dxmt"), "virtio": ("../../resources/supplied/virtio-win.iso", "")}


class Checkbox(widgets.Checkbox):
    """Textual draws the X in both states and changes only its colour, which reads as ticked."""
    @property
    def BUTTON_INNER(self) -> str:
        return "X" if self.value else " "


class Panel(VerticalScroll):
    can_focus = False       # its fields are the stops for Tab


class AddDevice(ModalScreen):
    BINDINGS = [("escape", "dismiss(None)", "Cancel")]

    def __init__(self, kinds: List[str]) -> None:
        super().__init__()
        self.kinds = kinds

    def compose(self) -> ComposeResult:
        with Vertical(id="add"):
            yield Label("Add to this VM (Esc: nothing)")
            yield OptionList(*(Option(DEVICES[kind], id=kind) for kind in self.kinds))

    def on_option_list_option_selected(self, event: OptionList.OptionSelected) -> None:
        self.dismiss(event.option.id)


class VmApp(App):
    ENABLE_COMMAND_PALETTE = False
    BINDINGS = [("escape", "quit", "Cancel")]
    CSS = """
    #top { height: 1; margin: 1 2; }
    #top Label { width: auto; margin-right: 1; }
    #top Select { width: 1fr; margin-right: 3; }
    #top Input { width: 1fr; }
    #middle { height: 1fr; margin: 0 2; }
    #left { width: 2fr; min-width: 34; max-width: 50; margin-right: 1; }
    #devices, #devices:focus { height: 1fr; border: none; padding: 0; text-wrap: nowrap; text-overflow: ellipsis; }
    #list-buttons { height: 1; margin-top: 1; }
    #panel { width: 3fr; border-left: solid $surface-lighten-2; padding: 0 0 0 1; }
    #title { text-style: bold; color: $accent; margin-bottom: 1; }
    .row { height: 1; }
    .row Label { width: 22; }
    .heading { text-style: bold; color: $accent; margin: 1 0; }
    .line { color: $text-muted; margin: 0 0 1 2; }
    .warn { color: $warning; }
    Input, Input:focus { height: 1; border: none; padding: 0 1; }
    Input:focus, Checkbox:focus { background: $primary-darken-1; }
    Select { height: 1; }
    Select > SelectCurrent, Select:focus > SelectCurrent { height: 1; border: none; padding: 0 1; }
    Select:focus > SelectCurrent { background: $primary-darken-1; }
    Checkbox, Checkbox:focus { height: 1; border: none; padding: 0; }
    Button, Button:focus, Button:hover, Button.-active { height: 1; min-width: 8; border: none; margin-right: 1; }
    #bottom { height: 1; margin: 1 2 0 2; }
    #keys { width: 1fr; color: $text-muted; }
    #say { margin: 0 2; height: auto; color: $warning; }
    AddDevice { align: center middle; }
    #add { width: 40; height: auto; border: round $primary; padding: 0 1; background: $surface; }
    #add OptionList { height: auto; border: none; }
    """

    def __init__(self, which: str) -> None:
        super().__init__()
        self.name_, self.template, self.devices, self.discs = sample(which)
        self.new = which == "new"
        self.title = "natemu: a new VM" if self.new else f"natemu: settings of {self.name_}"
        self.shown: Optional[Device] = None
        if self.template:
            self.fill_in(self.template)

    def compose(self) -> ComposeResult:
        yield Header(show_clock=False)
        with Horizontal(id="top"):
            yield Label("Template")
            yield Select([(t, t) for t in TEMPLATES], prompt="fills in the list below", id="template", **({"value": self.template} if self.template else {}))
            yield Label("Name")
            yield Input(self.name_, id="name", disabled=not self.new)
        with Horizontal(id="middle"):
            with Vertical(id="left"):
                yield OptionList(id="devices")
                with Horizontal(id="list-buttons"):
                    yield Button("Add...", id="add-device")
                    yield Button("Remove", id="remove-device")
            yield Panel(id="panel")
        yield Static("", id="say", markup=False)
        with Horizontal(id="bottom"):
            yield Static("Tab next, Space tick or open", id="keys")
            yield Button("Save", id="save")
            yield Button("Save and start", variant="primary", id="save-start")
            yield Button("Cancel", id="cancel")

    def on_mount(self) -> None:
        self.show_list(0)
        self.query_one("#devices").focus()

    # ---- the list

    def title_of(self, device: Device) -> str:
        same = [d for d in self.devices if d.kind == device.kind]
        return DEVICES[device.kind] + (f" {same.index(device) + 1}" if len(same) > 1 or device.kind == "cd" else "")

    def line_of(self, device: Device) -> str:
        return f" {self.title_of(device):<17}{device.summary()}"

    def show_list(self, at: int) -> None:
        box = self.query_one("#devices", OptionList)
        box.clear_options()
        box.add_options([Option(self.line_of(d)) for d in self.devices])
        box.highlighted = at

    def refresh_lines(self) -> None:
        box = self.query_one("#devices", OptionList)
        for n, device in enumerate(self.devices):
            box.replace_option_prompt_at_index(n, self.line_of(device))

    def put(self, device: Device) -> int:
        """Into the list, in the order of DEVICES."""
        order = list(DEVICES)
        at = sum(order.index(d.kind) <= order.index(device.kind) for d in self.devices)
        self.devices.insert(at, device)
        return at

    def fill_in(self, template: str) -> None:
        for device in self.devices:
            keys = {s.key for s in device.settings()}
            device.values.update({k: v for k, v in TEMPLATES[template].items() if k in keys and k not in device.touched})

    # ---- the panel

    @on(OptionList.OptionHighlighted, "#devices")
    async def show_panel(self, event: OptionList.OptionHighlighted) -> None:
        device = self.devices[event.option_index]
        if device is not self.shown:
            await self.draw(device)

    async def draw(self, device: Device) -> None:
        self.shown = device
        self.query_one("#remove-device", Button).disabled = device.kind not in ADDED
        panel = self.query_one("#panel")
        await panel.remove_children()
        made: List[Any] = [Label(self.title_of(device), id="title")]
        screen = next(d.get("display.device") for d in self.devices if d.kind == "display")
        if device.kind == "3d" and screen != "virtio-gpu":
            made.append(Static(f"3D graphics needs the virtio-gpu screen. Under Display it is {screen} now.", classes="line warn"))
        for s in device.settings():
            made += self.widgets_of(device, s)
        await panel.mount(*made)
        panel.scroll_home(animate=False)

    def widgets_of(self, device: Device, s: Setting) -> List[Any]:
        if s.kind == "heading":
            return [Label(s.label, classes="heading")]
        value, label, warn = device.get(s.key), s.label, ""
        if s.kind.startswith("button:"):
            disc = s.kind.split(":")[1]
            file, todo = self.discs[disc]
            there = next((d for d in self.devices if d.disc == disc), None)
            field: Any = Button(f"Attached as {self.title_of(there)}" if there else s.label, disabled=bool(there) or not file, id=f"attach-{disc}")
            label, warn = "Driver", "" if there else todo
        elif s.kind == "bool":
            field = Checkbox("", value=bool(value))
        elif s.kind == "choice":
            field = Select(s.options, value=value, allow_blank=False)
        else:
            field = Input(str(device.store(s.key).get(s.key, "")), placeholder=str(s.default))
        field.setting = (device, s)
        return [Horizontal(Label(label), field, classes="row"), Static(s.line, classes="line", markup=False),
                *([Static(warn, classes="line warn", markup=False)] if warn else [])]

    def changed(self, widget: Any, value: Any) -> None:
        if not hasattr(widget, "setting"):
            return
        device, s = widget.setting
        store = device.store(s.key)
        if value == (store.get(s.key, "") if s.kind == "text" else device.get(s.key)):
            return
        if s.kind == "text" and not str(value).strip():
            store.pop(s.key, None)
        else:
            store[s.key] = value
        device.touched.add(s.key)
        self.refresh_lines()

    def on_input_changed(self, event: Input.Changed) -> None:
        self.changed(event.input, event.value)

    def on_checkbox_changed(self, event: widgets.Checkbox.Changed) -> None:
        self.changed(event.checkbox, event.value)

    async def on_select_changed(self, event: Select.Changed) -> None:
        if event.select.id != "template":
            self.changed(event.select, event.value)
        elif event.value is not Select.BLANK and event.value != self.template:
            self.template = event.value
            self.fill_in(event.value)
            self.refresh_lines()
            await self.draw(self.shown)

    # ---- the buttons

    async def on_button_pressed(self, event: Button.Pressed) -> None:
        name = event.button.id or ""
        if name == "cancel":
            self.exit()
        elif name.startswith("save"):
            self.query_one("#say", Static).update("Draft: nothing was written" + (" or started." if name == "save-start" else "."))
        elif name.startswith("attach-"):
            disc, at = name.removeprefix("attach-"), self.shown
            self.put(cd({"3d": "natemu3d", "virtio": "drivers"}[disc], self.discs[disc][0], disc))
            self.show_list(self.devices.index(at))
            await self.draw(at)
            self.query_one("#devices").focus()
        elif name == "add-device":
            there = {d.kind for d in self.devices}
            self.push_screen(AddDevice([k for k in ADDED if k in MANY or k not in there]), self.add)
        elif name == "remove-device":
            at = self.devices.index(self.shown)
            del self.devices[at]
            self.show_list(min(at, len(self.devices) - 1))
            self.query_one("#devices").focus()

    def add(self, kind: Optional[str]) -> None:
        if kind:
            self.show_list(self.put(cd("", "") if kind == "cd" else Device(kind)))


if __name__ == "__main__":
    VmApp("existing" if sys.argv[1:] == ["existing"] else "new").run()
