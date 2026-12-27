# /// script
# requires-python = ">=3.11"
# dependencies = [
#     "textual==3.1.0",
# ]
# ///
"""Textual guided setup UI for tools/workspace (collects choices and writes JSON)."""
from __future__ import annotations

import argparse
import json
from pathlib import Path
import sys
from typing import List, Optional, Tuple

from rich.text import Text
from textual.app import App, ComposeResult
from textual.containers import Grid, Horizontal, Vertical, VerticalScroll
from textual import widgets
from textual.widgets import Button, Header, Input, Label, RadioButton, RadioSet, Select, Static

TOOLS_DIR = Path(__file__).resolve().parent
if str(TOOLS_DIR) not in sys.path:
    sys.path.insert(0, str(TOOLS_DIR))

import setup_lib

BUS_OPTIONS_KERNEL: List[Tuple[str, str]] = [
    ("virtio (fast)", "virtio"),
    ("virtio without PCI (for tests)", "mmio"),
    ("SATA (as in a PC)", "sata"),
]
BUS_OPTIONS_UEFI: List[Tuple[str, str]] = [
    ("virtio (fast; the system needs a driver for it)", "virtio"),
    ("SATA (as in a PC; needs no extra driver)", "sata"),
]
FORMAT_OPTIONS_DEBIAN: List[Tuple[str, str]] = [
    ("raw: a copy of Debian's disk that shares its space", "raw"),
    ("qcow2: a file with only what changes", "qcow2"),
]
FORMAT_OPTIONS_ISO: List[Tuple[str, str]] = [
    ("qcow2: the file grows as the disk fills", "qcow2"),
    ("raw: also takes only what is used, on a Mac disk", "raw"),
]
DISK_MODE_OPTIONS: List[Tuple[str, str]] = [
    ("Use the file itself: the VM changes it", "use"),
    ("Leave the file as it is, keep changes in the VM's folder", "overlay"),
    ("Copy the file into the VM's folder", "copy"),
]
COMPRESSION_OPTIONS: List[Tuple[str, str]] = [
    ("None (copied at once, takes no extra room at first)", "none"),
    ("zstd (smaller; faster to read than zlib)", "zstd"),
    ("zlib (smaller; for older tools)", "zlib"),
]
ISO_MEDIA_OPTIONS: List[Tuple[str, str]] = [
    ("As a CD", "cdrom"),
    ("As a disk (if the installer does not find the CD)", "disk"),
]
DISPLAY_OPTIONS: List[Tuple[str, str]] = [
    ("A window you can resize (virtio-gpu)", "virtio-gpu"),
    ("A window of 1024x768 (bochs; if the other stays black)", "bochs"),
    ("None: text in the terminal", "none"),
]
SYSTEM_OPTIONS: List[Tuple[str, str]] = [("Linux", "linux"), ("Windows 10 or 11", "windows"), ("Windows 7, 64-bit", "windows7")]
OFFERED = {name: route for name, route in setup_lib.ROUTES.items() if route.offered}
THREE_D_OPTIONS = [("None", setup_lib.NO_ROUTE),
                   *(({"kosmickrisp": "Linux, KosmicKrisp", "moltenvk": "Linux, MoltenVK (fewer features)"}[name], name) for name in setup_lib.linux_drivers()),
                   *(({"dxmt": "Windows, DXMT (Direct3D 10 and 11)", "d3dmetal": "Windows, D3DMetal (Direct3D 9 to 12)"}[name], name) for name in OFFERED)]
FILES = {"files.virtio_iso": "virtio-win.iso", "files.microsoft_wdk": "Microsoft WDK", "files.microsoft_sdk": "Microsoft SDK",
         "files.apple_toolkit": "Game Porting Toolkit"}
ASKED = {"files.virtio_iso": "virtio-win.iso, as downloaded", "files.microsoft_wdk": "the .nupkg file, as downloaded", "files.microsoft_sdk": "the .nupkg file, as downloaded",
         "files.apple_toolkit": "Game_Porting_Toolkit_3.0.dmg, as downloaded"}
FP_OPTIONS: List[Tuple[str, str]] = [
    ("Fast", "fast"),
    ("Exact (slower; if a program gets wrong numbers)", "accurate"),
]
KEYS = "Tab next field | Space tick, open a list | Page Up/Down scroll | Esc cancel"


class Checkbox(widgets.Checkbox):
    """Textual draws the X in both states and changes only its colour, which reads as ticked."""
    @property
    def BUTTON_INNER(self) -> str:
        return "X" if self.value else " "


class Body(VerticalScroll):
    """Not a stop for Tab: the first field has the keys at once."""
    can_focus = False


class SetupApp(App):
    ENABLE_COMMAND_PALETTE = False
    CSS = """
    Screen {
        align: center top;
    }
    #body {
        width: 100%;
        max-width: 160;
        height: 1fr;
        padding: 0 2;
    }
    #vm-fields, #vm-advanced, #vm-main, #group-windows, #group-direct3d, #group-driver, #group-d3dmetal {
        height: auto;
    }
    .section-title {
        text-style: bold;
        margin-top: 1;
        margin-bottom: 0;
    }
    .section, .group-title {
        width: 100%;
        border-top: solid $surface-lighten-2;
    }
    .group-title {
        text-style: bold;
        color: $accent;
        margin-top: 1;
        margin-bottom: 0;
    }
    .hint {
        color: $text-muted;
        margin-bottom: 1;
    }
    #prereq {
        border: round $primary;
        padding: 0 1;
        margin-bottom: 1;
    }
    #prereq.bad {
        border: round $error;
    }
    .row {
        height: auto;
        margin-bottom: 1;
    }
    .field-label {
        width: 22;
        padding-top: 1;
    }
    .field-input {
        width: 1fr;
    }
    .file {
        height: auto;
    }
    #kind-select, #set-windows {
        margin-bottom: 1;
    }
    #routes {
        grid-size: 3;
        grid-columns: 26 3fr 2fr;
        grid-rows: auto;
        grid-gutter: 1;
        keyline: thin $surface-lighten-3;
        height: auto;
        padding: 1;
        margin-bottom: 1;
    }
    #routes Static {     /* a cell is as high as its row, or the lines between them break */
        width: 100%;
        height: 100%;
        padding: 1;
    }
    #routes Vertical {
        height: 100%;
    }
    #routes Checkbox {     /* one of textual's Statics */
        width: 100%;
        height: auto;
        padding: 0 1;
    }
    #routes .head {
        text-style: bold;
        padding: 0 1;
    }
    .file-state {
        margin: 0 0 1 22;
        height: auto;
    }
    .half {
        width: 1fr;
        margin-right: 1;
    }
    .checks {
        width: 1fr;
        height: auto;
    }
    #bottom-bar {
        width: 100%;
        max-width: 160;
        height: auto;
        padding: 0 2;
    }
    #error {
        color: $error;
        height: auto;
    }
    #keys {
        color: $text-muted;
    }
    #actions {
        height: auto;
        align: right middle;
    }
    #actions Button {
        margin-left: 1;
    }
    """

    BINDINGS = [
        ("escape", "cancel", "Cancel"),
        ("pageup", "scroll_up", "Page Up"),
        ("pagedown", "scroll_down", "Page Down"),
    ]

    def __init__(self, mode: str, workspace: Path, result_file: Path) -> None:
        super().__init__()
        self.title = {"init": "natemu: set up a workspace", "config": "natemu: settings", "vm": "natemu: a new VM"}[mode]
        self.mode = mode
        self.initial_workspace = workspace
        self.result_file = result_file
        self.settings = setup_lib.read_settings(workspace)
        self.settings_chosen = False     # the user changed an answer, so another folder does not
        self.windows_items: list = []
        self.risky: Optional[str] = None     # the toolkit version that the tick at #set-risk is for
        self.prereqs = self._check() if mode != "vm" else None
        self.has_qemu_img = bool(setup_lib.find_qemu_img())
        self.selected_kind = "debian"
        self._syncing = False
        self.answers = self.settings
        self.vm_routes = setup_lib.direct3d_routes(self.settings)

    def _check(self):
        """What this Mac has and lacks, with 3D's needs in it, so that ticking 3D shows them at once. What Windows needs: _show_prereqs."""
        return setup_lib.check(setup_lib.REPO, self.initial_workspace, {"graphics.enabled": True, "windows.enabled": False})

    def _routes_for(self, settings: dict) -> List[str]:
        """The ticks to show: DXMT for someone who was never asked, which takes both Windows and 3D."""
        return settings["graphics.windows"] or ([] if settings["windows.enabled"] and settings["graphics.enabled"] else ["dxmt"])

    def _answers(self) -> dict:
        """The settings as the page has them now."""
        ticked = lambda name: self.query_one(name, Checkbox).value
        out = {"graphics.enabled": ticked("#set-3d"), "windows.enabled": ticked("#set-windows"),
               "graphics.windows": [name for name in OFFERED if ticked(f"#route-{name}")] if ticked("#set-windows") and ticked("#set-3d") else self.settings["graphics.windows"],
               "graphics.unsupported_toolkit": self.settings["graphics.unsupported_toolkit"]}
        for key in FILES:
            try:
                out[key] = setup_lib.user_file(key, self.query_one("#" + key.replace(".", "-"), Input).value)
            except (RuntimeError, OSError, ValueError):     # half a path, such as ~na
                out[key] = self.query_one("#" + key.replace(".", "-"), Input).value
        return out

    def _show_prereqs(self) -> None:
        """Bring the whole settings part up to date with its answers: what is asked, each file's state, and what is missing."""
        answers = self._answers()
        routes, graphics, windows = setup_lib.direct3d_routes(answers), answers["graphics.enabled"], answers["windows.enabled"]
        items = setup_lib.check_windows(setup_lib.REPO, answers)
        risky = next((i.confirm for i in items if i.confirm), None)
        if risky and risky != self.risky:     # a yes is for one version only
            self.risky = risky
            with self.prevent(Checkbox.Changed):
                self.query_one("#set-risk", Checkbox).value = False
        if risky and self.query_one("#set-risk", Checkbox).value:
            answers["graphics.unsupported_toolkit"] = risky
            items = setup_lib.check_windows(setup_lib.REPO, answers)
        self.answers, self.windows_items = answers, items

        self.query_one("#group-windows").display = windows
        self.query_one("#group-direct3d").display = windows and graphics
        self.query_one("#no-direct3d").display = windows and not graphics
        self.query_one("#group-driver").display = bool(routes)
        self.query_one("#group-d3dmetal").display = "d3dmetal" in routes
        self.query_one("#set-risk").display = bool(risky)
        for item in items:
            if item.image:     # what is left to do comes after this page
                item.ok, item.warn, item.hint = True, True, None
            if item.setting:
                good = "the workspace has its own copy" if f"/{setup_lib.SUPPLIED}/" in item.detail else "the right one"
                if not answers[item.setting] and item.download:     # what to get, where the path goes
                    state = Text("Not chosen yet. Download {}:\n{}".format(*item.download), "yellow")
                else:
                    state = Text(f"✓ {good}", "green") if item.ok and not item.warn else Text(f"{'!' if item.ok else '✗'} {item.detail}", "yellow" if item.ok else "red")
                self.query_one("#state-" + item.setting.replace(".", "-"), Static).update(state)

        groups = ("build", "guided", "vms", *(["graphics"] if graphics else []))
        found = setup_lib.check_setup.CheckResult([i for i in self.prereqs.items if i.group in groups] + items)
        lines = [*found.lines(short=True), *found.fixes(page=True)]
        if not found.build_ok():
            lines += [[], [("natemu cannot be built without what is marked ✗ under natemu.", "red")]]
        elif found.missing("graphics", "windows", "driver", "dxmt", "d3dmetal"):
            lines += [[], [("You can go on: a part is left out until what is marked ✗ is there.", "yellow")]]
        box = self.query_one("#prereq", Static)
        box.update(Text("\n").join(Text.assemble(*line) for line in lines))
        box.set_class(not found.ok(), "bad")

    def _compose_windows(self) -> ComposeResult:
        def file(key: str) -> ComposeResult:
            name = key.replace(".", "-")
            with Horizontal(classes="file"):
                yield Label(FILES[key], classes="field-label")
                yield Input(value=self.settings[key], placeholder=f"path of {ASKED[key]}; may stay empty for now", id=name, classes="field-input")
            yield Static("", id=f"state-{name}", classes="file-state", markup=False)

        yield Label("Windows", classes="section-title section")
        yield Checkbox("I want to run Windows in a VM", value=self.settings["windows.enabled"], id="set-windows")
        with Vertical(id="group-windows"):
            yield from file("files.virtio_iso")
            yield Static("Windows programs can use Direct3D on the Mac's GPU too. For that, turn 3D graphics on above.", id="no-direct3d", classes="hint")
            with Vertical(id="group-direct3d"):
                yield Label("Direct3D in Windows: one or more, or none", classes="group-title")
                yield Static(setup_lib.ROUTES_NOTE, classes="hint")
                with Grid(id="routes"):
                    for text in ("Draws with", "Direct3D versions", "You supply"):
                        yield Static(text, classes="head")
                    for name, route in OFFERED.items():
                        with Vertical():
                            yield Checkbox(route.title, value=name in self._routes_for(self.settings), id=f"route-{name}")
                        yield Static(route.direct3d)
                        yield Static(route.you_supply)
                with Vertical(id="group-driver"):
                    yield from file("files.microsoft_wdk")
                    yield from file("files.microsoft_sdk")
                with Vertical(id="group-d3dmetal"):
                    yield from file("files.apple_toolkit")
                    yield Checkbox("Proceed at my own risk", value=False, id="set-risk")

    def compose(self) -> ComposeResult:
        yield Header(show_clock=False)
        with Body(id="body"):
            if self.mode == "init":
                yield Label("Workspace folder", classes="section-title section")
                yield Static("The built natemu and your VMs go in here.", classes="hint")
                yield Input(value=str(self.initial_workspace), id="ws-input")
                yield Static("", id="ws-state", classes="hint", markup=False)
            if self.mode != "vm":
                yield Label("3D graphics", classes="section-title section")
                yield Static("Programs in the VMs draw on the Mac's GPU. It adds several minutes to the build. You can turn it on later too.", classes="hint")
                yield Checkbox("I want 3D graphics", value=self.settings["graphics.enabled"], id="set-3d")
                yield from self._compose_windows()
                yield Label("What this Mac has", classes="section-title section")
                yield Static("", id="prereq", markup=False)
            else:
                yield from self._compose_vm()

        with Vertical(id="bottom-bar"):
            yield Static("", id="error", markup=False)
            with Horizontal(id="actions"):
                yield Button("Cancel", id="btn-cancel")
                if self.mode != "vm":
                    yield Button("Check again", id="btn-check")
                yield Button({"init": "Build", "config": "Save", "vm": "Create VM"}[self.mode], variant="primary", id="btn-ok")
            yield Static(KEYS, id="keys", markup=False)

    def _compose_vm(self) -> ComposeResult:
        def row(name: str, label: str) -> Horizontal:
            return Horizontal(Label(label, classes="field-label"), classes="row", id=f"row-{name}")

        yield Label("What should the VM be?", classes="section-title section")
        with RadioSet(id="kind-select"):
            yield RadioButton("Debian 13, ready to start (downloaded for you)", value=True, id="kind-debian")
            yield RadioButton("Linux or Windows, installed from an ISO file", id="kind-iso")
            yield RadioButton("A disk file that already has a system on it", id="kind-disk")
            yield RadioButton("An example vm.toml that you fill in yourself", id="kind-template")

        with Vertical(id="vm-fields"):
            with row("name", "Name"):
                yield Input(value="debian", id="vm-name", classes="field-input")
            with Vertical(id="vm-main"):
                with row("system", "Template"):
                    with Vertical(classes="checks"):
                        yield Select(SYSTEM_OPTIONS, value="linux", allow_blank=False, id="vm-system")
                        yield Static("Fills in the fields below to suit it; you can change them.", classes="hint")
                with row("iso", "Installer ISO"):
                    yield Input(value="", placeholder="path of the .iso file you downloaded", id="vm-iso", classes="field-input")
                with row("existing-disk", "Disk file"):
                    yield Input(value="", placeholder="path of a .qcow2 or raw disk file", id="vm-existing-disk", classes="field-input")
                with row("disk-mode", "How to use it"):
                    yield Select(DISK_MODE_OPTIONS, value="use", allow_blank=False, id="vm-disk-mode", classes="field-input")
                with row("compress", "Compression"):
                    with Vertical(classes="checks"):
                        yield Select(COMPRESSION_OPTIONS, value="none", allow_blank=False, id="vm-compress")
                        yield Static("The copy is made as a compressed qcow2, which takes minutes for a large disk. What the VM writes later is not compressed.", id="compress-note", classes="hint")
                with row("driver-iso", "Disc with drivers"):
                    with Vertical(classes="checks"):
                        yield Input(value="", placeholder="path of an ISO with drivers, such as virtio-win.iso; may stay empty", id="vm-driver-iso")
                        yield Static("", id="no-network", classes="hint", markup=False)
                with row("3d", "3D graphics"):
                    with Vertical(classes="checks"):
                        yield Select(THREE_D_OPTIONS, value=setup_lib.NO_ROUTE, allow_blank=False, id="vm-3d")
                        yield Static("", id="no-3d", classes="hint", markup=False)
                with row("compute", "Memory, processors"):
                    yield Input(value="4G", placeholder="4G", id="vm-ram", classes="half")
                    yield Input(value="4", placeholder="4", id="vm-vcpus", classes="half")
                with row("disk-size", "Disk size"):
                    yield Input(value="16G", placeholder="16G", id="vm-disk-size", classes="field-input")

            with Vertical(id="vm-advanced"):
                yield Label("The rest can stay as it is", classes="group-title")
                with row("display", "Screen"):
                    yield Select(DISPLAY_OPTIONS, value="none", allow_blank=False, id="vm-display", classes="field-input")
                with row("desktop-opts", "With a screen"):
                    with Vertical(classes="checks"):
                        yield Checkbox("Open the VM's window when it starts", value=False, id="vm-viewer")
                        yield Checkbox("The mouse moves in and out of the window freely", value=False, id="vm-tablet")
                        yield Checkbox("Sound", value=False, id="vm-audio")
                with row("net", "Network"):
                    yield Checkbox("The VM can reach the internet", value=True, id="vm-net")
                with row("forwards", "Ports, Mac:VM"):
                    with Vertical(classes="checks"):
                        yield Input(value="2222:22", placeholder="none; for example 2222:22, 8080:80", id="vm-forwards")
                        yield Static("How the Mac reaches the VM: 2222:22 is for ssh -p 2222 NAME@127.0.0.1", classes="hint")
                with row("snapshot", "Throwaway"):
                    yield Checkbox("Forget all changes to the disk when the VM stops", value=False, id="vm-snapshot")
                with row("disk-format", "Disk file format"):
                    yield Select(FORMAT_OPTIONS_DEBIAN, value="raw", allow_blank=False, id="vm-disk-format", classes="field-input")
                with row("disk-bus", "Disk connection"):
                    yield Select(BUS_OPTIONS_KERNEL, value="virtio", allow_blank=False, id="vm-disk-bus", classes="field-input")
                with row("iso-media", "Installer attached"):
                    yield Select(ISO_MEDIA_OPTIONS, value="cdrom", allow_blank=False, id="vm-iso-media", classes="field-input")
                with row("uefi", "Firmware (UEFI)"):
                    yield Input(value="", placeholder="found by itself; or the path of an OVMF.fd", id="vm-uefi", classes="field-input")
                with row("legacy-video", "Legacy video"):
                    yield Checkbox("Old-style video BIOS under UEFI", value=False, id="vm-legacy-video")
                with row("hyperv", "Hyper-V"):
                    yield Checkbox("Tell the system it runs in a VM", value=True, id="vm-hyperv")
                with row("fp", "Floating point"):
                    yield Select(FP_OPTIONS, value="fast", allow_blank=False, id="vm-fp", classes="field-input")

    def on_mount(self) -> None:
        if self.mode != "vm":
            self._show_prereqs()
            if self.mode == "init":
                self._show_folder(str(self.initial_workspace))
        else:
            self._sync_visibility()

    def _system(self) -> str:
        return str(self.query_one("#vm-system", Select).value) if self.selected_kind in ("iso", "disk") else "linux"

    def _virtio_iso(self) -> Tuple[str, Optional[str]]:
        """virtio-win.iso from the settings; "" when it is no good, with what to say then."""
        path = self.settings["files.virtio_iso"]
        why = setup_lib.no_network(path)
        return "" if why else path, why

    def _apply_system(self) -> None:
        """Fill in the template's fields. Nothing else on the page depends on it."""
        filled = setup_lib.preset(self._system())
        name, size = self.query_one("#vm-name", Input), self.query_one("#vm-disk-size", Input)
        self.query_one("#vm-disk-bus", Select).value = filled.disk_bus
        if name.value in setup_lib.SYSTEMS:
            name.value = self._system()
        if size.value in ("20G", "64G"):
            size.value = filled.disk_size
        drivers, known = self.query_one("#vm-driver-iso", Input), self._virtio_iso()[0]
        if drivers.value in ("", known):
            drivers.value = known if filled.virtio_disc else ""
        self.query_one("#vm-3d", Select).value = [*(self.vm_routes if filled.direct3d else []), setup_lib.NO_ROUTE][0]
        self.query_one("#vm-hyperv", Checkbox).value = filled.hyperv
        self.query_one("#vm-legacy-video", Checkbox).value = filled.legacy_video

    def _apply_display_defaults(self, display_val: str) -> None:
        graphical = display_val != "none"
        self.query_one("#vm-viewer", Checkbox).value = graphical
        self.query_one("#vm-tablet", Checkbox).value = graphical
        self.query_one("#vm-audio", Checkbox).value = graphical

    def on_radio_set_changed(self, event: RadioSet.Changed) -> None:
        rid = event.pressed.id or ""
        kind = rid.removeprefix("kind-")
        prev = self.selected_kind
        self.selected_kind = kind

        self._syncing = True
        try:
            name_in = self.query_one("#vm-name", Input)
            disk_in = self.query_one("#vm-disk-size", Input)
            fwd_in = self.query_one("#vm-forwards", Input)
            bus_sel = self.query_one("#vm-disk-bus", Select)
            fmt_sel = self.query_one("#vm-disk-format", Select)
            disp_sel = self.query_one("#vm-display", Select)

            default_names = ("debian", *setup_lib.SYSTEMS, "imported", "my-vm", "")
            if kind == "debian":
                if name_in.value in default_names:
                    name_in.value = "debian"
                if disk_in.value in ("20G", "64G", ""):
                    disk_in.value = "16G"
                if not fwd_in.value and prev != "debian":
                    fwd_in.value = "2222:22"
                bus_sel.set_options(BUS_OPTIONS_KERNEL)
                bus_sel.value = "virtio"
                fmt_sel.set_options(FORMAT_OPTIONS_DEBIAN)
                fmt_sel.value = "raw"
                disp_sel.value = "none"
                self._apply_display_defaults("none")
            elif kind == "iso":
                if name_in.value in default_names:
                    name_in.value = "linux"
                if disk_in.value in ("16G", ""):
                    disk_in.value = "20G"
                if fwd_in.value == "2222:22" and prev == "debian":
                    fwd_in.value = ""
                bus_sel.set_options(BUS_OPTIONS_UEFI)
                bus_sel.value = "virtio"
                fmt_sel.set_options(FORMAT_OPTIONS_ISO)
                fmt_sel.value = "qcow2" if self.has_qemu_img else "raw"
                disp_sel.value = "virtio-gpu"
                self._apply_display_defaults("virtio-gpu")
            elif kind == "disk":
                if name_in.value in default_names:
                    name_in.value = "imported"
                if fwd_in.value == "2222:22" and prev == "debian":
                    fwd_in.value = ""
                bus_sel.set_options(BUS_OPTIONS_UEFI)
                bus_sel.value = "virtio"
                disp_sel.value = "virtio-gpu"
                self._apply_display_defaults("virtio-gpu")
            elif kind == "template":
                if name_in.value in default_names:
                    name_in.value = "my-vm"
            if kind in ("iso", "disk"):
                self._apply_system()
        finally:
            self._syncing = False

        self._sync_visibility()

    def on_select_changed(self, event: Select.Changed) -> None:
        if self._syncing:
            return
        sid = event.select.id
        if sid == "vm-display":
            self._apply_display_defaults(str(event.value))
            if event.value != "virtio-gpu":
                self.query_one("#vm-3d", Select).value = setup_lib.NO_ROUTE
            self._sync_visibility()
        elif sid == "vm-3d":
            if event.value != setup_lib.NO_ROUTE:       # it needs this display
                self.query_one("#vm-display", Select).value = "virtio-gpu"
            self._sync_visibility()
        elif sid == "vm-system":
            self._apply_system()
            self._sync_visibility()
        elif sid in ("vm-disk-format", "vm-disk-mode", "vm-compress"):
            self._sync_visibility()

    def on_input_changed(self, event: Input.Changed) -> None:
        """A file's path is checked as it is typed. Another folder may be a workspace already: the page then shows its settings."""
        name = event.input.id or ""
        if name.startswith("files-"):
            self.settings_chosen |= event.value != self.settings[name.replace("-", ".")]     # (not when the page puts the known one in)
            self._show_prereqs()
            return
        if name == "vm-driver-iso":
            self._sync_visibility()
        if name == "ws-input":
            self._show_folder(event.value)
        if name != "ws-input" or self.settings_chosen:
            return
        try:
            settings = setup_lib.read_settings(Path(setup_lib.user_file("", event.value) or "/"))
        except (RuntimeError, OSError, ValueError):     # half a path, or a broken file, which _submit reports
            return
        self.settings = settings
        with self.prevent(Checkbox.Changed, Input.Changed):
            self.query_one("#set-3d", Checkbox).value = settings["graphics.enabled"]
            self.query_one("#set-windows", Checkbox).value = settings["windows.enabled"]
            for name in OFFERED:
                self.query_one(f"#route-{name}", Checkbox).value = name in self._routes_for(settings)
            for key in FILES:
                self.query_one("#" + key.replace(".", "-"), Input).value = settings[key]
        self._show_prereqs()

    def _show_folder(self, text: str) -> None:
        """What choosing this workspace folder means."""
        try:
            ws = setup_lib.new_workspace_folder(text)
            state = ("This is a workspace already. Its VMs and settings stay, and natemu is built into it again." if (ws / "workspace.toml").is_file() else
                     "This folder has other files in it. They stay; natemu adds its own folders beside them." if ws.is_dir() and any(ws.iterdir()) else "")
        except (RuntimeError, OSError, ValueError) as exc:
            state = str(exc)
        self.query_one("#ws-state", Static).update(state)

    def on_input_submitted(self, event: Input.Submitted) -> None:
        self.screen.focus_next()

    def on_checkbox_changed(self, event: Checkbox.Changed) -> None:
        if self._syncing:
            return
        name = event.checkbox.id or ""
        if name.startswith(("set-", "route-")):
            self.settings_chosen = True
            self._show_prereqs()
        elif name == "vm-net":
            self._sync_visibility()

    def _three_d(self) -> str:
        return str(self.query_one("#vm-3d", Select).value)

    def _no_3d(self) -> str:
        """What the 3D chosen needs from the user; empty for none."""
        chosen = self._three_d()
        if chosen == setup_lib.NO_ROUTE:
            return ""
        steps = ("Linux needs a few steps too: docs/guide/graphics.md" if chosen in setup_lib.LINUX_3D else
                 "Adds a CD with the 3D driver. Once Windows is installed, run install.cmd on it.")
        if self.settings["graphics.enabled"] if chosen in setup_lib.LINUX_3D else chosen in self.vm_routes:
            return steps
        rest = "graphics.enabled=true" if chosen in setup_lib.LINUX_3D else f"graphics.windows={','.join([*self.vm_routes, chosen])}"
        return f"{steps}\nThis workspace is not set up for 3D yet. You can create the VM now; to add 3D, run afterwards:\n" + setup_lib.command(setup_lib.REPO, self.initial_workspace, f"config {rest}")

    def _sync_visibility(self) -> None:
        kind = self.selected_kind
        is_full = kind in ("debian", "iso", "disk")
        net_on = self.query_one("#vm-net", Checkbox).value

        self.query_one("#vm-main").display = self.query_one("#vm-advanced").display = is_full
        self.query_one("#row-existing-disk").display = kind == "disk"
        self.query_one("#row-disk-mode").display = kind == "disk"
        copied = kind == "disk" and self.query_one("#vm-disk-mode", Select).value == "copy"
        self.query_one("#row-compress").display = copied
        self.query_one("#compress-note").display = copied and self.query_one("#vm-compress", Select).value != "none"
        self.query_one("#row-disk-format").display = kind in ("debian", "iso")
        self.query_one("#row-disk-size").display = kind in ("debian", "iso")
        self.query_one("#row-iso").display = kind == "iso"
        self.query_one("#row-forwards").display = is_full and net_on
        no_3d = self._no_3d()
        self.query_one("#no-3d").display = is_full and bool(no_3d)
        self.query_one("#no-3d", Static).update(no_3d)
        why = self._virtio_iso()[1]
        for name in ("system", "driver-iso", "uefi", "legacy-video"):
            self.query_one(f"#row-{name}").display = kind in ("iso", "disk")
        self.query_one("#row-iso-media").display = kind == "iso"
        note = self.query_one("#no-network", Static)
        note.display = self._system() != "linux" and net_on and bool(why) and not self.query_one("#vm-driver-iso", Input).value.strip()
        if why:
            settings = setup_lib.command(setup_lib.REPO, self.initial_workspace, "config files.virtio_iso=PATH")
            note.update(f"{why}\nThen give its path above. For every Windows VM at once: {settings}")

    def action_cancel(self) -> None:
        self.exit(130, return_code=130)

    def action_scroll_up(self) -> None:
        self.query_one("#body", VerticalScroll).scroll_page_up()

    def action_scroll_down(self) -> None:
        self.query_one("#body", VerticalScroll).scroll_page_down()

    def on_button_pressed(self, event: Button.Pressed) -> None:
        if event.button.id == "btn-cancel":
            self.exit(130, return_code=130)
            return
        if event.button.id == "btn-check":
            self.prereqs = self._check()
            self._show_prereqs()
        if event.button.id == "btn-ok":
            self._submit()

    def _submit(self) -> None:
        err = self.query_one("#error", Static)
        if self.mode == "init" and not self.prereqs.build_ok():
            err.update("natemu needs what is marked ✗ above. Install it, then choose Check again.")
            return

        try:
            ws = setup_lib.new_workspace_folder(self.query_one("#ws-input", Input).value) if self.mode == "init" else self.initial_workspace
            setup_lib.read_settings(ws)
        except (RuntimeError, OSError, ValueError) as exc:
            err.update(str(exc))
            return
        wrong = next((i for i in self.windows_items if i.setting and not i.ok and not i.confirm
                      and self.answers[i.setting] not in ("", self.settings[i.setting])), None) if self.mode != "vm" else None
        if wrong:
            err.update(f"{wrong.detail}\nCorrect the path, or leave it empty for now.")
            return
        payload = {"workspace": str(ws)}
        if self.mode == "vm":
            try:
                payload["vm"] = self._vm_answers(ws)
            except setup_lib.SetupError as exc:
                err.update(str(exc))
                return
        else:
            payload["settings"] = self.answers
        self.result_file.write_text(json.dumps(payload), encoding="utf-8")
        self.exit(0, return_code=0)

    def _file(self, field: str, what: str, optional: bool = False) -> str:
        """The full path of the file a field names; when there is none, the field gets the keys and SetupError says so."""
        given = self.query_one(field, Input)
        path = setup_lib.user_file("", given.value)
        if not path and not optional or path and not Path(path).is_file():
            given.focus()
            raise setup_lib.SetupError(f"There is no file {path}: correct the path of the {what}." if path else f"Give the path of the {what}.")
        return path

    def _vm_answers(self, ws: Path) -> dict:
        """The VM to make; SetupError says what is wrong with an answer."""
        kind = self.selected_kind
        name = setup_lib.validate_vm_name(self.query_one("#vm-name", Input).value)
        vm_toml = ws / "vms" / name / "vm.toml"
        if vm_toml.exists():
            raise setup_lib.SetupError(f"VM {name!r} already exists: {vm_toml}")
        vm_payload: dict = {"kind": kind, "name": name}

        if kind in ("debian", "iso", "disk"):
            ram = self.query_one("#vm-ram", Input).value.strip() or "4G"
            setup_lib.parse_size(ram)
            vcpus_raw = self.query_one("#vm-vcpus", Input).value.strip() or "4"
            if not vcpus_raw.isdigit() or int(vcpus_raw) <= 0:
                raise setup_lib.SetupError(f"invalid vCPUs count: {vcpus_raw!r}")

            disk_bus = setup_lib.normalize_disk_bus(
                str(self.query_one("#vm-disk-bus", Select).value),
                uefi=(kind in ("iso", "disk")),
            )
            display_dev = setup_lib.normalize_display(str(self.query_one("#vm-display", Select).value))
            use_viewer = self.query_one("#vm-viewer", Checkbox).value
            use_tablet = self.query_one("#vm-tablet", Checkbox).value
            audio_dev = "hda" if self.query_one("#vm-audio", Checkbox).value else "none"
            use_net = self.query_one("#vm-net", Checkbox).value
            fwd_raw = self.query_one("#vm-forwards", Input).value.strip() if use_net else ""
            forwards = setup_lib.parse_forwards([fwd_raw]) if fwd_raw else []
            fp_mode = setup_lib.normalize_fp(str(self.query_one("#vm-fp", Select).value))
            use_hyperv = self.query_one("#vm-hyperv", Checkbox).value
            snapshot = self.query_one("#vm-snapshot", Checkbox).value

            if use_viewer:
                setup_lib.validate_control_socket_path(ws / "vms" / vm_payload["name"])

            vm_payload.update({
                "ram": ram,
                "vcpus": int(vcpus_raw),
                "disk_bus": disk_bus,
                "snapshot": snapshot,
                "display": display_dev,
                "three_d": self._three_d() if self._three_d() in setup_lib.LINUX_3D else False,
                "control_socket": use_viewer,
                "tablet": use_tablet,
                "audio": audio_dev,
                "net": use_net,
                "forwards": forwards,
                "fp": fp_mode,
                "hyperv": use_hyperv,
            })

        if kind == "debian" and not setup_lib.boot_files.find_debugfs():
            raise setup_lib.SetupError("A Debian VM needs e2fsprogs: brew install e2fsprogs")

        if kind in ("debian", "iso"):
            disk_format = setup_lib.normalize_disk_format(
                str(self.query_one("#vm-disk-format", Select).value),
                default="raw" if kind == "debian" else ("qcow2" if self.has_qemu_img else "raw"),
            )
            disk_size = self.query_one("#vm-disk-size", Input).value.strip() or (
                "16G" if kind == "debian" else "20G"
            )
            setup_lib.parse_size(disk_size)
            vm_payload["disk_format"] = disk_format
            vm_payload["disk_size"] = disk_size
            if kind == "iso" and disk_format == "qcow2" and not self.has_qemu_img:
                raise setup_lib.SetupError(
                    "Creating a standalone qcow2 image requires qemu-img (brew install qemu), "
                    "or select raw disk format."
                )

        if kind in ("iso", "disk"):
            uefi_raw = self.query_one("#vm-uefi", Input).value.strip() or None
            setup_lib.find_ovmf(ws, uefi_raw)
            vm_payload.update({
                "uefi": uefi_raw,
                "driver_iso": self._file("#vm-driver-iso", "disc with drivers", optional=True) or "none",
                "system": self._system(),
            })
            vm_payload["direct3d"] = self._three_d() if self._three_d() in OFFERED else setup_lib.NO_ROUTE
            vm_payload["legacy_video"] = self.query_one("#vm-legacy-video", Checkbox).value

        if kind == "iso":
            iso_media = setup_lib.normalize_iso_media(str(self.query_one("#vm-iso-media", Select).value))
            vm_payload.update({
                "iso": self._file("#vm-iso", "installer ISO"),
                "iso_media": iso_media,
            })

        if kind == "disk":
            disk_mode = setup_lib.normalize_disk_import_mode(str(self.query_one("#vm-disk-mode", Select).value))
            compress = str(self.query_one("#vm-compress", Select).value) if disk_mode == "copy" else "none"
            if compress != "none" and not self.has_qemu_img:
                raise setup_lib.SetupError("A compressed copy needs qemu-img: brew install qemu")
            vm_payload.update({
                "disk": self._file("#vm-existing-disk", "disk file"),
                "disk_mode": disk_mode,
                "compress": compress,
            })
        return vm_payload


def main() -> int:
    parser = argparse.ArgumentParser(description="Guided Textual UI for tools/workspace.")
    parser.add_argument("mode", choices=("init", "config", "vm"))
    parser.add_argument("--workspace", default=str(setup_lib.DEFAULT_WORKSPACE))
    parser.add_argument("--result-file", required=True)
    args = parser.parse_args()

    app = SetupApp(args.mode, Path(args.workspace).expanduser(), Path(args.result_file))
    rc = app.run()
    if rc is None:
        return 130
    return int(rc)


if __name__ == "__main__":
    raise SystemExit(main())
