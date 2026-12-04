# /// script
# requires-python = ">=3.11"
# dependencies = [
#     "textual==3.1.0",
# ]
# ///
"""Textual guided setup UI for tools/natemu-setup (collects choices and writes JSON)."""
from __future__ import annotations

import argparse
import json
from pathlib import Path
import sys
from typing import Optional

from textual.app import App, ComposeResult
from textual.containers import Horizontal, Vertical, VerticalScroll
from textual.widgets import Button, Checkbox, Footer, Header, Input, Label, RadioButton, RadioSet, Static

TOOLS_DIR = Path(__file__).resolve().parent
if str(TOOLS_DIR) not in sys.path:
    sys.path.insert(0, str(TOOLS_DIR))

import check_setup
import setup_lib


class SetupApp(App):
    CSS = """
    Screen {
        align: center top;
    }
    #body {
        width: 84;
        max-width: 96%;
        padding: 1 2;
    }
    .section-title {
        text-style: bold;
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
        width: 20;
        padding-top: 1;
    }
    .field-input {
        width: 1fr;
    }
    .half {
        width: 1fr;
        margin-right: 1;
    }
    #error {
        color: $error;
        margin-top: 1;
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

    BINDINGS = [("escape", "cancel", "Cancel")]

    def __init__(self, mode: str, workspace: Path, result_file: Path) -> None:
        super().__init__()
        self.mode = mode
        self.initial_workspace = workspace
        self.result_file = result_file
        self.prereqs = check_setup.check_all(include_tests=False, quiet=True)
        self.selected_kind = "debian"

    def compose(self) -> ComposeResult:
        title = "natemu Guided Setup" if self.mode == "init" else "natemu New VM"
        yield Header(show_clock=False)
        with VerticalScroll(id="body"):
            yield Static(title, classes="section-title")
            if self.prereqs.build_ok():
                yield Static("Prerequisites: all build tools found.", id="prereq")
            else:
                fixes = "  |  ".join(self.prereqs.fix_commands(include_tests=False))
                yield Static(
                    "Missing build prerequisites: "
                    + ", ".join(self.prereqs.missing_build)
                    + (f"\nRun first: {fixes}" if fixes else ""),
                    id="prereq",
                    classes="bad",
                )

            if self.mode == "init":
                yield Label("Workspace directory", classes="section-title")
                yield Static("Holds built binaries (bin/, lib/), shared images (resources/), and VMs (vms/).", classes="hint")
                yield Input(value=str(self.initial_workspace), id="ws-input")

            yield Label("VM configuration", classes="section-title")
            with RadioSet(id="kind-select"):
                yield RadioButton("Debian 13 cloud image (APFS clone + interactive first boot)", value=True, id="kind-debian")
                yield RadioButton("Install from an ISO (UEFI)", id="kind-iso")
                yield RadioButton("Template vm.toml (no download)", id="kind-template")
                if self.mode == "init":
                    yield RadioButton("Skip VM creation (build workspace binaries only)", id="kind-skip")

            with Vertical(id="vm-fields"):
                with Horizontal(classes="row"):
                    yield Label("VM name", classes="field-label")
                    yield Input(value="debian", id="vm-name", classes="field-input")
                with Horizontal(classes="row", id="row-compute"):
                    yield Label("RAM / vCPUs", classes="field-label")
                    yield Input(value="4G", placeholder="4G", id="vm-ram", classes="half")
                    yield Input(value="4", placeholder="4", id="vm-vcpus", classes="half")
                with Horizontal(classes="row", id="row-disk"):
                    yield Label("Disk size", classes="field-label")
                    yield Input(value="16G", placeholder="16G (sparse)", id="vm-disk-size", classes="field-input")
                with Horizontal(classes="row", id="row-ssh"):
                    yield Label("SSH host port", classes="field-label")
                    yield Input(value="2222", placeholder="2222 (blank for none)", id="vm-ssh-port", classes="field-input")
                with Horizontal(classes="row", id="row-iso"):
                    yield Label("Installer ISO", classes="field-label")
                    yield Input(value="", placeholder="/path/to/installer.iso", id="vm-iso", classes="field-input")
                with Horizontal(classes="row", id="row-uefi"):
                    yield Label("UEFI firmware", classes="field-label")
                    yield Input(value="", placeholder="auto-detect (OVMF.fd or QEMU)", id="vm-uefi", classes="field-input")
                with Horizontal(classes="row", id="row-display"):
                    yield Label("Display window", classes="field-label")
                    yield Checkbox("Enable Bochs display + natemu-viewer", value=True, id="vm-display")

            yield Static("", id="error")
            with Horizontal(id="actions"):
                yield Button("Cancel", id="btn-cancel")
                yield Button("Start" if self.mode == "init" else "Create VM", variant="primary", id="btn-ok")
        yield Footer()

    def on_mount(self) -> None:
        self._sync_visibility()

    def on_radio_set_changed(self, event: RadioSet.Changed) -> None:
        rid = event.pressed.id or ""
        kind = rid.removeprefix("kind-")
        prev = self.selected_kind
        self.selected_kind = kind

        name_in = self.query_one("#vm-name", Input)
        disk_in = self.query_one("#vm-disk-size", Input)
        ssh_in = self.query_one("#vm-ssh-port", Input)
        if kind == "debian":
            if name_in.value in ("linux", "my-vm", ""):
                name_in.value = "debian"
            if disk_in.value in ("20G", ""):
                disk_in.value = "16G"
            if not ssh_in.value and prev != "debian":
                ssh_in.value = "2222"
        elif kind == "iso":
            if name_in.value in ("debian", "my-vm", ""):
                name_in.value = "linux"
            if disk_in.value in ("16G", ""):
                disk_in.value = "20G"
            if ssh_in.value == "2222" and prev == "debian":
                ssh_in.value = ""
        elif kind == "template":
            if name_in.value in ("debian", "linux", ""):
                name_in.value = "my-vm"

        self._sync_visibility()

    def _sync_visibility(self) -> None:
        kind = self.selected_kind
        self.query_one("#vm-fields").display = kind != "skip"
        self.query_one("#row-compute").display = kind in ("debian", "iso")
        self.query_one("#row-disk").display = kind in ("debian", "iso")
        self.query_one("#row-ssh").display = kind in ("debian", "iso")
        self.query_one("#row-iso").display = kind == "iso"
        self.query_one("#row-uefi").display = kind == "iso"
        self.query_one("#row-display").display = kind == "iso"

    def action_cancel(self) -> None:
        self.exit(130, return_code=130)

    def on_button_pressed(self, event: Button.Pressed) -> None:
        if event.button.id == "btn-cancel":
            self.exit(130, return_code=130)
            return
        if event.button.id == "btn-ok":
            self._submit()

    def _submit(self) -> None:
        err = self.query_one("#error", Static)
        if self.mode == "init" and not self.prereqs.build_ok():
            err.update("Missing build prerequisites above. Exit and install them first.")
            return

        ws = (
            Path(self.query_one("#ws-input", Input).value).expanduser().resolve()
            if self.mode == "init"
            else self.initial_workspace
        )
        kind = self.selected_kind
        vm_payload: dict = {"kind": kind}

        try:
            if kind != "skip":
                name = setup_lib.validate_vm_name(self.query_one("#vm-name", Input).value)
                vm_toml = ws / "vms" / name / "vm.toml"
                if vm_toml.exists():
                    raise setup_lib.SetupError(f"VM {name!r} already exists: {vm_toml}")
                vm_payload["name"] = name

            if kind in ("debian", "iso"):
                ram = self.query_one("#vm-ram", Input).value.strip() or "4G"
                setup_lib.parse_size(ram)
                vcpus_raw = self.query_one("#vm-vcpus", Input).value.strip() or "4"
                if not vcpus_raw.isdigit() or int(vcpus_raw) <= 0:
                    raise setup_lib.SetupError(f"invalid vCPUs count: {vcpus_raw!r}")
                disk_size = self.query_one("#vm-disk-size", Input).value.strip() or (
                    "16G" if kind == "debian" else "20G"
                )
                setup_lib.parse_size(disk_size)
                ssh_raw = self.query_one("#vm-ssh-port", Input).value.strip()
                ssh_port: Optional[int] = None
                if ssh_raw:
                    if not ssh_raw.isdigit() or not (1 <= int(ssh_raw) <= 65535):
                        raise setup_lib.SetupError(f"invalid SSH port: {ssh_raw!r}")
                    ssh_port = int(ssh_raw)
                vm_payload.update({
                    "ram": ram,
                    "vcpus": int(vcpus_raw),
                    "disk_size": disk_size,
                    "ssh_port": ssh_port,
                })

            if kind == "iso":
                iso_raw = self.query_one("#vm-iso", Input).value.strip()
                if not iso_raw:
                    raise setup_lib.SetupError("ISO file path is required.")
                iso_path = Path(iso_raw).expanduser().resolve()
                if not iso_path.is_file():
                    raise setup_lib.SetupError(f"ISO file not found: {iso_path}")
                uefi_raw = self.query_one("#vm-uefi", Input).value.strip() or None
                setup_lib.find_ovmf(ws, uefi_raw)
                vm_payload.update({
                    "iso": str(iso_path),
                    "uefi": uefi_raw,
                    "display": self.query_one("#vm-display", Checkbox).value,
                })
        except setup_lib.SetupError as exc:
            err.update(str(exc))
            return

        payload = {"workspace": str(ws), "vm": vm_payload}
        self.result_file.write_text(json.dumps(payload), encoding="utf-8")
        self.exit(0, return_code=0)


def main() -> int:
    parser = argparse.ArgumentParser(description="Guided Textual UI for natemu-setup.")
    parser.add_argument("mode", choices=("init", "vm"))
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
