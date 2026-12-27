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

from textual.app import App, ComposeResult
from textual.containers import Horizontal, Vertical, VerticalScroll
from textual.widgets import Button, Checkbox, Footer, Header, Input, Label, RadioButton, RadioSet, Select, Static

TOOLS_DIR = Path(__file__).resolve().parent
if str(TOOLS_DIR) not in sys.path:
    sys.path.insert(0, str(TOOLS_DIR))

import setup_lib

BUS_OPTIONS_KERNEL: List[Tuple[str, str]] = [
    ("Virtio-PCI (default)", "virtio"),
    ("Virtio-MMIO (direct kernel only)", "mmio"),
    ("SATA / AHCI", "sata"),
]
BUS_OPTIONS_UEFI: List[Tuple[str, str]] = [
    ("Virtio-PCI (fast, Linux)", "virtio"),
    ("SATA / AHCI (Windows / universal)", "sata"),
]
FORMAT_OPTIONS_DEBIAN: List[Tuple[str, str]] = [
    ("raw (APFS clone, resizable)", "raw"),
    ("qcow2 (thin overlay on base)", "qcow2"),
]
FORMAT_OPTIONS_ISO: List[Tuple[str, str]] = [
    ("qcow2 (thin-provisioned)", "qcow2"),
    ("raw (sparse)", "raw"),
]
DISK_MODE_OPTIONS: List[Tuple[str, str]] = [
    ("Use in place (no copy)", "use"),
    ("Thin qcow2 overlay (keep original untouched)", "overlay"),
    ("Copy into VM folder", "copy"),
]
ISO_MEDIA_OPTIONS: List[Tuple[str, str]] = [
    ("SATA CD-ROM (recommended, Linux & Windows)", "cdrom"),
    ("Virtio read-only disk (Linux)", "disk"),
]
DISPLAY_OPTIONS: List[Tuple[str, str]] = [
    ("Virtio-GPU (resizable window)", "virtio-gpu"),
    ("Bochs (fixed 1024x768)", "bochs"),
    ("None (headless serial)", "none"),
]
FP_OPTIONS: List[Tuple[str, str]] = [
    ("Fast (default)", "fast"),
    ("Accurate (strict x87/SSE)", "accurate"),
]


class SetupApp(App):
    CSS = """
    Screen {
        align: center top;
    }
    #body {
        width: 90;
        max-width: 96%;
        height: 1fr;
        padding: 1 2;
    }
    #vm-fields, #vm-advanced, #group-uefi {
        height: auto;
    }
    .section-title {
        text-style: bold;
        margin-top: 1;
        margin-bottom: 0;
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
    .half {
        width: 1fr;
        margin-right: 1;
    }
    .checks {
        width: 1fr;
        height: auto;
    }
    #bottom-bar {
        width: 90;
        max-width: 96%;
        height: auto;
        padding: 0 2 1 2;
    }
    #error {
        color: $error;
        height: auto;
    }
    #actions {
        margin-top: 1;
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
        self.mode = mode
        self.initial_workspace = workspace
        self.result_file = result_file
        self.graphics = setup_lib.read_settings(workspace)["graphics.enabled"]
        self.graphics_chosen = False     # the user changed the box, so another folder does not
        self.prereqs = self._check() if mode != "vm" else None
        self.has_qemu_img = bool(setup_lib.find_qemu_img())
        self.selected_kind = "skip" if self.mode == "config" else "debian"
        self._syncing = False

    def _check(self):
        """What this Mac has and lacks, with 3D's needs in it, so that ticking 3D shows them at once."""
        return setup_lib.check(setup_lib.REPO, self.initial_workspace, graphics=True)

    def _show_prereqs(self) -> None:
        box, graphics = self.query_one("#prereq", Static), self.query_one("#set-3d", Checkbox).value
        groups = ("build", "guided", "vms", *(["graphics"] if graphics else []))
        lines = self.prereqs.lines(*groups, found=False)
        if not self.prereqs.build_ok():
            lines.append("natemu cannot be built without what is marked ✗ under natemu.")
        elif graphics and self.prereqs.missing("graphics"):
            lines.append("You can go on: 3D graphics is left out until what is marked ✗ is there.")
        box.update("\n".join(["Nothing was found missing." if not self.prereqs.missing(*groups) else "Something is missing:", *lines]))
        box.set_class(bool(self.prereqs.missing(*groups)), "bad")

    def compose(self) -> ComposeResult:
        title = {"init": "natemu Guided Setup", "config": "natemu Settings", "vm": "natemu New VM"}[self.mode]
        yield Header(show_clock=False)
        with VerticalScroll(id="body"):
            yield Static(title, classes="section-title")
            if self.mode == "init":
                yield Label("Workspace directory", classes="section-title")
                yield Static("Holds built binaries (bin/, lib/), shared images (resources/), and VMs (vms/).", classes="hint")
                yield Input(value=str(self.initial_workspace), id="ws-input")
            if self.mode != "vm":
                yield Label("3D graphics", classes="section-title")
                yield Static("Programs in Linux guests draw on the Mac's GPU. Building its part takes several minutes more.", classes="hint")
                yield Checkbox("I want 3D graphics", value=self.graphics, id="set-3d")
                yield Label("What this Mac has", classes="section-title")
                yield Static("", id="prereq", markup=False)

            yield Label("VM type", id="kind-label", classes="section-title")
            with RadioSet(id="kind-select"):
                yield RadioButton("Debian 13 cloud image (direct Linux boot)", value=True, id="kind-debian")
                yield RadioButton("Install from an ISO (UEFI — Linux or Windows)", id="kind-iso")
                yield RadioButton("Boot an existing disk image (UEFI)", id="kind-disk")
                yield RadioButton("Template vm.toml (no download)", id="kind-template")
                if self.mode == "init":
                    yield RadioButton("Skip VM creation (build workspace binaries only)", id="kind-skip")

            with Vertical(id="vm-fields"):
                with Horizontal(classes="row"):
                    yield Label("VM name", classes="field-label")
                    yield Input(value="debian", id="vm-name", classes="field-input")

                with Vertical(id="vm-advanced"):
                    yield Label("Compute & storage", classes="group-title")
                    with Horizontal(classes="row", id="row-compute"):
                        yield Label("RAM / vCPUs", classes="field-label")
                        yield Input(value="4G", placeholder="4G", id="vm-ram", classes="half")
                        yield Input(value="4", placeholder="4", id="vm-vcpus", classes="half")
                    with Horizontal(classes="row", id="row-fp"):
                        yield Label("Floating point", classes="field-label")
                        yield Select(FP_OPTIONS, value="fast", allow_blank=False, id="vm-fp", classes="field-input")
                    with Horizontal(classes="row", id="row-hyperv"):
                        yield Label("Hyper-V", classes="field-label")
                        yield Checkbox("Enlightenments (uncheck for Windows 7 UEFI)", value=True, id="vm-hyperv")
                    with Horizontal(classes="row", id="row-existing-disk"):
                        yield Label("Existing disk", classes="field-label")
                        yield Input(value="", placeholder="/path/to/disk.qcow2 or disk.raw", id="vm-existing-disk", classes="field-input")
                    with Horizontal(classes="row", id="row-disk-mode"):
                        yield Label("Disk mode", classes="field-label")
                        yield Select(DISK_MODE_OPTIONS, value="use", allow_blank=False, id="vm-disk-mode", classes="field-input")
                    with Horizontal(classes="row", id="row-disk-format"):
                        yield Label("Disk format", classes="field-label")
                        yield Select(FORMAT_OPTIONS_DEBIAN, value="raw", allow_blank=False, id="vm-disk-format", classes="field-input")
                    with Horizontal(classes="row", id="row-disk-size"):
                        yield Label("Disk size", classes="field-label")
                        yield Input(value="16G", placeholder="16G", id="vm-disk-size", classes="field-input")
                    with Horizontal(classes="row", id="row-disk-bus"):
                        yield Label("Storage controller", classes="field-label")
                        yield Select(BUS_OPTIONS_KERNEL, value="virtio", allow_blank=False, id="vm-disk-bus", classes="field-input")
                    with Horizontal(classes="row", id="row-snapshot"):
                        yield Label("Snapshot mode", classes="field-label")
                        yield Checkbox("Throwaway disk (discard guest writes on exit)", value=False, id="vm-snapshot")

                    with Vertical(id="group-uefi"):
                        yield Label("Installation media & UEFI", classes="group-title")
                        with Horizontal(classes="row", id="row-iso"):
                            yield Label("Installer ISO", classes="field-label")
                            yield Input(value="", placeholder="/path/to/installer.iso", id="vm-iso", classes="field-input")
                        with Horizontal(classes="row", id="row-iso-media"):
                            yield Label("ISO attachment", classes="field-label")
                            yield Select(ISO_MEDIA_OPTIONS, value="cdrom", allow_blank=False, id="vm-iso-media", classes="field-input")
                        with Horizontal(classes="row", id="row-driver-iso"):
                            yield Label("Driver ISO (opt.)", classes="field-label")
                            yield Input(value="", placeholder="optional, e.g. /path/to/virtio-win.iso", id="vm-driver-iso", classes="field-input")
                        with Horizontal(classes="row", id="row-uefi"):
                            yield Label("UEFI firmware", classes="field-label")
                            yield Input(value="", placeholder="auto-detect (OVMF.fd or QEMU)", id="vm-uefi", classes="field-input")

                    yield Label("Display, viewer & audio", classes="group-title")
                    with Horizontal(classes="row", id="row-display"):
                        yield Label("Display", classes="field-label")
                        yield Select(DISPLAY_OPTIONS, value="none", allow_blank=False, id="vm-display", classes="field-input")
                    with Horizontal(classes="row", id="row-3d"):
                        yield Label("3D graphics", classes="field-label")
                        yield Checkbox("Linux guests only; needs a few steps in the guest", value=False, id="vm-3d")
                    with Horizontal(classes="row", id="row-desktop-opts"):
                        yield Label("Desktop devices", classes="field-label")
                        with Vertical(classes="checks"):
                            yield Checkbox("Auto-launch viewer / control socket (vm.sock)", value=False, id="vm-viewer")
                            yield Checkbox("Virtio tablet (seamless pointer, no mouse capture)", value=False, id="vm-tablet")
                            yield Checkbox("HD Audio (stereo sound via viewer)", value=False, id="vm-audio")

                    yield Label("Network", classes="group-title")
                    with Horizontal(classes="row", id="row-net"):
                        yield Label("Networking", classes="field-label")
                        yield Checkbox("Enable user-mode NAT network", value=True, id="vm-net")
                    with Horizontal(classes="row", id="row-forwards"):
                        yield Label("Port forwards", classes="field-label")
                        yield Input(value="2222:22", placeholder="e.g. 2222:22, 8080:80 (blank for none)", id="vm-forwards", classes="field-input")

        with Vertical(id="bottom-bar"):
            yield Static("", id="error")
            with Horizontal(id="actions"):
                yield Button("Cancel", id="btn-cancel")
                if self.mode != "vm":
                    yield Button("Check again", id="btn-check")
                yield Button({"init": "Start", "config": "Save", "vm": "Create VM"}[self.mode], variant="primary", id="btn-ok")
        yield Footer()

    def on_mount(self) -> None:
        if self.mode != "vm":
            self._show_prereqs()
        if self.mode == "config":
            self.query_one("#kind-label").display = self.query_one("#kind-select").display = False
        self._sync_visibility()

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

            default_names = ("debian", "linux", "imported", "my-vm", "")
            if kind == "debian":
                if name_in.value in default_names:
                    name_in.value = "debian"
                if disk_in.value in ("20G", ""):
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
        finally:
            self._syncing = False

        self._sync_visibility()

    def on_select_changed(self, event: Select.Changed) -> None:
        if self._syncing:
            return
        sid = event.select.id
        if sid == "vm-display":
            self._apply_display_defaults(str(event.value))
            self._sync_visibility()
        elif sid == "vm-disk-format":
            self._sync_visibility()

    def on_input_changed(self, event: Input.Changed) -> None:
        """Another folder may be a workspace already: the 3D box shows that one's setting."""
        if event.input.id != "ws-input" or self.graphics_chosen:
            return
        try:
            graphics = setup_lib.read_settings(Path(event.value).expanduser())["graphics.enabled"]
        except (RuntimeError, OSError, ValueError):     # half a path, or a broken file, which _submit reports
            return
        with self.prevent(Checkbox.Changed):
            self.query_one("#set-3d", Checkbox).value = graphics
        self._show_prereqs()
        self._sync_visibility()

    def on_checkbox_changed(self, event: Checkbox.Changed) -> None:
        if self._syncing:
            return
        if event.checkbox.id == "set-3d":
            self.graphics_chosen = True
            self._show_prereqs()
            self._sync_visibility()
        elif event.checkbox.id == "vm-net":
            self._sync_visibility()

    def _vm_can_have_3d(self) -> bool:
        """In init only with 3D in the workspace: its part is then built with the rest, and nothing is asked after the build."""
        return self.query_one("#vm-display", Select).value == "virtio-gpu" and (self.mode != "init" or self.query_one("#set-3d", Checkbox).value)

    def _sync_visibility(self) -> None:
        kind = self.selected_kind
        is_full = kind in ("debian", "iso", "disk")
        net_on = self.query_one("#vm-net", Checkbox).value

        self.query_one("#vm-fields").display = kind != "skip"
        self.query_one("#vm-advanced").display = is_full
        self.query_one("#row-existing-disk").display = kind == "disk"
        self.query_one("#row-disk-mode").display = kind == "disk"
        self.query_one("#row-disk-format").display = kind in ("debian", "iso")
        self.query_one("#row-disk-size").display = kind in ("debian", "iso")
        self.query_one("#group-uefi").display = kind in ("iso", "disk")
        self.query_one("#row-iso").display = kind == "iso"
        self.query_one("#row-iso-media").display = kind == "iso"
        self.query_one("#row-forwards").display = is_full and net_on
        self.query_one("#row-3d").display = self._vm_can_have_3d()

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
            ws = (
                Path(self.query_one("#ws-input", Input).value).expanduser().resolve()
                if self.mode == "init"
                else self.initial_workspace
            )
            setup_lib.read_settings(ws)
        except (RuntimeError, OSError, ValueError) as exc:
            err.update(str(exc))
            return
        kind = self.selected_kind
        vm_payload: dict = {"kind": kind}

        try:
            if kind != "skip":
                name = setup_lib.validate_vm_name(self.query_one("#vm-name", Input).value)
                vm_dir = ws / "vms" / name
                vm_toml = vm_dir / "vm.toml"
                if vm_toml.exists():
                    raise setup_lib.SetupError(f"VM {name!r} already exists: {vm_toml}")
                vm_payload["name"] = name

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
                    "three_d": self._vm_can_have_3d() and self.query_one("#vm-3d", Checkbox).value,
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
                driver_raw = self.query_one("#vm-driver-iso", Input).value.strip()
                driver_iso: Optional[str] = None
                if driver_raw:
                    drv_path = Path(driver_raw).expanduser().resolve()
                    if not drv_path.is_file():
                        raise setup_lib.SetupError(f"Driver ISO file not found: {drv_path}")
                    driver_iso = str(drv_path)
                vm_payload.update({
                    "uefi": uefi_raw,
                    "driver_iso": driver_iso,
                })

            if kind == "iso":
                iso_raw = self.query_one("#vm-iso", Input).value.strip()
                if not iso_raw:
                    raise setup_lib.SetupError("Installer ISO path is required.")
                iso_path = Path(iso_raw).expanduser().resolve()
                if not iso_path.is_file():
                    raise setup_lib.SetupError(f"ISO file not found: {iso_path}")
                iso_media = setup_lib.normalize_iso_media(str(self.query_one("#vm-iso-media", Select).value))
                vm_payload.update({
                    "iso": str(iso_path),
                    "iso_media": iso_media,
                })

            if kind == "disk":
                disk_raw = self.query_one("#vm-existing-disk", Input).value.strip()
                if not disk_raw:
                    raise setup_lib.SetupError("Existing disk image path is required.")
                disk_path = Path(disk_raw).expanduser().resolve()
                if not disk_path.is_file():
                    raise setup_lib.SetupError(f"Disk image not found: {disk_path}")
                disk_mode = setup_lib.normalize_disk_import_mode(str(self.query_one("#vm-disk-mode", Select).value))
                vm_payload.update({
                    "disk": str(disk_path),
                    "disk_mode": disk_mode,
                })
        except setup_lib.SetupError as exc:
            err.update(str(exc))
            return

        payload = {"workspace": str(ws), "vm": vm_payload}
        if self.mode != "vm":
            payload["settings"] = {"graphics.enabled": self.query_one("#set-3d", Checkbox).value}
        self.result_file.write_text(json.dumps(payload), encoding="utf-8")
        self.exit(0, return_code=0)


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
