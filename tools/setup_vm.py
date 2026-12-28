# /// script
# requires-python = ">=3.11"
# dependencies = [
#     "textual==3.1.0",
# ]
# ///
"""The VM window of `tools/workspace vm`: a VM's devices on the left, every setting of the chosen one on the right. For a new VM and for one that is there.
What the settings are and how they are saved: vm_file.py."""
from __future__ import annotations

import argparse
import json
from pathlib import Path
import shlex
import subprocess
import sys
from typing import Any, Iterable, List, Optional

TOOLS_DIR = Path(__file__).resolve().parent
if str(TOOLS_DIR) not in sys.path:
    sys.path.insert(0, str(TOOLS_DIR))

from textual import on, widgets
from textual.app import App, ComposeResult
from textual.containers import Horizontal, Vertical, VerticalScroll
from textual.screen import ModalScreen
from textual.widgets import Button, DirectoryTree, Header, Input, Label, OptionList, Select, Static
from textual.widgets.option_list import Option

import setup_lib
from vm_file import ADDED, DEVICES, DISCS, MANY, NEW, TEMPLATES, Device, Setting, Vm


class Checkbox(widgets.Checkbox):
    """Textual draws the X in both states and changes only its colour, which reads as ticked."""
    @property
    def BUTTON_INNER(self) -> str:
        return "X" if self.value else " "


class Panel(VerticalScroll):
    can_focus = False       # its fields are the stops for Tab


class Choose(ModalScreen):
    """A list to choose from; None for Esc."""
    BINDINGS = [("escape", "dismiss(None)", "Cancel")]

    def __init__(self, title: str, options: List[Optional[Option]]) -> None:
        super().__init__()
        self.title_, self.options = title, options

    def compose(self) -> ComposeResult:
        with Vertical(classes="dialog"):
            yield Label(self.title_, classes="heading")
            yield OptionList(*self.options)
            yield Static("Enter select | Esc cancel", classes="hint")

    def on_option_list_option_selected(self, event: OptionList.OptionSelected) -> None:
        self.dismiss(event.option.id)


class AskName(ModalScreen):
    BINDINGS = [("escape", "dismiss(None)", "Cancel")]

    def compose(self) -> ComposeResult:
        with Vertical(classes="dialog"):
            yield Label("Name", classes="heading")
            yield Input("my-vm")
            yield Static("Enter create | Esc cancel", classes="hint")

    def on_input_submitted(self, event: Input.Submitted) -> None:
        self.dismiss(event.value)


class Files(DirectoryTree):
    def __init__(self, folder: Path, endings: List[str]) -> None:
        super().__init__(folder)
        self.endings = endings

    def filter_paths(self, paths: Iterable[Path]) -> Iterable[Path]:
        for path in paths:
            try:
                if not path.name.startswith(".") and (path.is_dir() or not self.endings or path.suffix.lower() in self.endings):
                    yield path
            except OSError:
                continue


class ChooseFile(ModalScreen):
    BINDINGS = [("escape", "dismiss(None)", "Cancel")]

    def __init__(self, title: str, folder: Path, endings: List[str]) -> None:
        super().__init__()
        self.title_, self.folder, self.endings = title, folder, endings

    def compose(self) -> ComposeResult:
        with Vertical(classes="dialog tall"):
            yield Label(self.title_, classes="heading")
            with Horizontal(classes="row"):
                yield Label("Folder")
                yield Input(str(self.folder), id="folder")
                yield Button("Up", id="up")
            yield Files(self.folder, self.endings)
            yield Static(f"{' '.join(self.endings) or 'All files'} | Enter select | Esc cancel", classes="hint")

    def on_mount(self) -> None:
        self.query_one(Files).focus()

    def go(self, folder: Path) -> None:
        if folder.is_dir():
            self.query_one(Files).path = folder
            self.query_one("#folder", Input).value = str(folder)
            self.query_one(Files).focus()

    def on_input_submitted(self, event: Input.Submitted) -> None:
        self.go(Path(event.value).expanduser())

    def on_button_pressed(self, event: Button.Pressed) -> None:
        event.stop()
        self.go(Path(self.query_one(Files).path).parent)

    def on_directory_tree_file_selected(self, event: DirectoryTree.FileSelected) -> None:
        self.dismiss(str(event.path))


class VmApp(App):
    """Ends with the VM to save (its `start` says whether to start it), the name of a blank vm.toml, or None."""
    ENABLE_COMMAND_PALETTE = False
    BINDINGS = [("escape", "quit", "Cancel")]
    CSS = """
    #top { height: 1; margin: 1 2; }
    #top Label { width: auto; margin-right: 1; }
    #top Select { width: 1fr; margin-right: 3; }
    #top Input { width: 1fr; }
    #middle { height: 1fr; margin: 0 2; }
    #left { width: 2fr; min-width: 34; max-width: 54; margin-right: 1; }
    #devices, #devices:focus { height: 1fr; border: none; padding: 0; text-wrap: nowrap; text-overflow: ellipsis; }
    #list-buttons { height: 1; margin-top: 1; }
    #panel { width: 3fr; border-left: solid $surface-lighten-2; padding: 0 0 0 1; }
    #title { text-style: bold; color: $accent; margin-bottom: 1; }
    .row { height: 1; margin-bottom: 1; }
    .row Label { width: 22; }
    .row .choose, .row #up { margin: 0 0 0 1; }
    .hinted { margin-bottom: 0; }
    .heading { text-style: bold; color: $accent; margin-bottom: 1; }
    .hint { color: $text-muted; }
    #panel .hint { margin: 0 0 1 23; }
    .warn { color: $warning; margin: 0 0 1 2; }
    Input, Input:focus { height: 1; border: none; padding: 0 1; width: 1fr; }
    Input:focus, Checkbox:focus { background: $primary-darken-1; }
    Select { height: 1; width: 1fr; }
    Select > SelectCurrent, Select:focus > SelectCurrent { height: 1; border: none; padding: 0 1; }
    Select:focus > SelectCurrent { background: $primary-darken-1; }
    Checkbox, Checkbox:focus { height: 1; border: none; padding: 0; }
    Button, Button:focus, Button:hover, Button.-active { height: 1; min-width: 8; border: none; margin-right: 1; }
    #bottom { height: 1; margin: 1 2 0 2; }
    #keys { width: 1fr; color: $text-muted; }
    #say { margin: 0 2; height: auto; color: $error; }
    ModalScreen { align: center middle; }
    .dialog { width: 60; height: auto; border: round $primary; padding: 0 1; background: $surface; }
    .tall { width: 90%; height: 80%; }
    .dialog OptionList { height: auto; max-height: 20; border: none; margin-bottom: 1; }
    .dialog Label { width: auto; margin-right: 1; }
    .dialog DirectoryTree { height: 1fr; }
    .dialog Input { background: $panel; margin-bottom: 1; }
    """

    def __init__(self, workspace: Path) -> None:
        super().__init__()
        self.ws, self.title = workspace, "natemu: Virtual Machines"
        self.vm: Optional[Vm] = None
        self.shown: Optional[Device] = None
        self.named = False      # the user gave the new VM a name

    def compose(self) -> ComposeResult:
        yield Header(show_clock=False)
        with Horizontal(id="top"):
            yield Label("Template")
            yield Select([(t, name) for name, t in TEMPLATES.items()], prompt="None", id="template")
            yield Label("Name")
            yield Input(id="name")
        with Horizontal(id="middle"):
            with Vertical(id="left"):
                yield OptionList(id="devices")
                with Horizontal(id="list-buttons"):
                    yield Button("Add...", id="add-device")
                    yield Button("Remove", id="remove-device")
            yield Panel(id="panel")
        yield Static("", id="say", markup=False)
        with Horizontal(id="bottom"):
            yield Static("Tab next | Space select | Esc cancel", id="keys")
            yield Button("Save", id="save")
            yield Button("Save and start", variant="primary", id="save-start")
            yield Button("Cancel", id="cancel")

    def on_mount(self) -> None:
        self.begin()

    def begin(self) -> None:
        have = sorted(p.parent.name for p in (self.ws / "vms").glob("*/vm.toml"))
        self.push_screen(Choose("Virtual machine", [*(Option(f"New: {text}", id=f"new:{kind}") for kind, text in NEW.items()), *([None] if have else []),
                                                    *(Option(name, id=f"vm:{name}") for name in have)]), self.begun)

    def begun(self, chosen: Optional[str]) -> None:
        if chosen is None:
            self.exit()
        elif chosen == "new:template":
            self.push_screen(AskName(), self.blank)
        else:
            kind, _, name = chosen.partition(":")
            try:
                self.open(Vm(self.ws, name) if kind == "new" else Vm(self.ws, "", name))
            except setup_lib.SetupError as exc:
                self.notify(str(exc), severity="error", timeout=20, markup=False)
                self.begin()

    def blank(self, name: Optional[str]) -> None:
        try:
            if name is None:
                return self.begin()
            clean = setup_lib.validate_vm_name(name)
            if (self.ws / "vms" / clean / "vm.toml").exists():
                raise setup_lib.SetupError(f"{clean} exists already")
            self.exit(clean)
        except setup_lib.SetupError as exc:
            self.notify(str(exc), severity="error", markup=False)
            self.push_screen(AskName(), self.blank)

    def open(self, vm: Vm) -> None:
        self.vm = vm
        self.title = f"natemu: {'New Virtual Machine' if vm.kind else vm.name}"
        name, template = self.query_one("#name", Input), self.query_one("#template", Select)
        name.disabled = not vm.kind
        with self.prevent(Input.Changed, Select.Changed):
            name.value = vm.name = vm.name or {"debian": "debian"}.get(vm.kind, "linux")
            if vm.kind in ("iso", "disk"):
                template.value = "linux"
            template.disabled = vm.kind == "debian"
        self.show_list(0)
        self.query_one("#devices").focus()

    # ---- the list

    def line_of(self, device: Device) -> str:
        return f" {self.vm.title(device):<18}{self.vm.summary(device)}"

    def show_list(self, at: int) -> None:
        self.query_one("#say", Static).update("")
        box = self.query_one("#devices", OptionList)
        box.clear_options()
        box.add_options([Option(self.line_of(d)) for d in self.vm.devices])
        box.highlighted = at

    def refresh_lines(self) -> None:
        self.query_one("#say", Static).update("")
        box = self.query_one("#devices", OptionList)
        for n, device in enumerate(self.vm.devices):
            box.replace_option_prompt_at_index(n, self.line_of(device))

    # ---- the panel

    @on(OptionList.OptionHighlighted, "#devices")
    async def show_panel(self, event: OptionList.OptionHighlighted) -> None:
        if event.option_index < len(self.vm.devices) and self.vm.devices[event.option_index] is not self.shown:
            await self.draw(self.vm.devices[event.option_index])

    async def draw(self, device: Device, focus: str = "") -> None:
        self.shown = device
        self.query_one("#remove-device", Button).disabled = device.kind not in ADDED
        panel, vm = self.query_one("#panel"), self.vm
        await panel.remove_children()
        made: List[Any] = [Label(vm.title(device), id="title")]
        if device.kind == "3d" and vm.get(device, "display.device") != "virtio-gpu":
            made.append(Static("Requires the virtio-gpu display adapter", classes="warn"))
        if vm.waits(device):
            made.append(Static(vm.disc_problem(device.disc), classes="warn", markup=False))
        for s in vm.shown_settings(device):
            made += self.widgets_of(device, s)
        if device.kind == "system" and vm.other():
            made += [Label("Other settings in vm.toml", classes="heading"), Static("\n".join(vm.other()), markup=False)]
        await panel.mount(*made)
        for field in panel.query("*"):
            if focus and getattr(field, "setting", (None, None))[1] and field.setting[1].key == focus:
                field.focus()
        if not focus:
            panel.scroll_home(animate=False)

    def widgets_of(self, device: Device, s: Setting) -> List[Any]:
        if s.kind == "heading":
            return [Label(s.label, classes="heading")]
        label, warn, more = s.label, "", []
        if s.kind.startswith("button:"):
            disc = s.kind.split(":")[1]
            there = next((d for d in self.vm.devices if d.disc == disc), None)
            field: Any = Button(f"Attached: {self.vm.title(there)}" if there else s.label, disabled=bool(there) or disc == "virtio" and not self.vm.disc_file(disc), id=f"attach-{disc}")
            label, warn = {"3d": "Neptune driver", "venera": "Venera driver"}.get(disc, "Driver"), self.vm.disc_problem(disc) if disc == "3d" or bool(there) == (disc == "venera") else ""
        elif s.kind == "bool":
            field = Checkbox("", value=bool(self.vm.get(device, s.key)))
        elif s.kind == "choice":
            value = self.vm.get(device, s.key)
            options = s.options if any(v == value for _, v in s.options) else (*s.options, (str(value), value))     # natemu may know more than this list
            field = Select(options, value=value, allow_blank=False)
        else:
            field = Input(str(self.vm.get(device, s.key)), placeholder="from the image" if self.vm.kind == "debian" and s.key.startswith("boot.kernel.") else str(s.default))
            field.disabled = device.disc in DISCS and s.key == "disk.path" or device.index == -1
            if s.kind == "file" and not field.disabled:
                more = [Button("Choose...", classes="choose")]
                more[0].picks = (device, s)
        if s.key.endswith("neptune.backend"):
            warn = self.vm.backend_problem()
        field.setting = (device, s)
        return [Horizontal(Label(label), field, *more, classes="row hinted" if s.hint or warn else "row"), *([Static(s.hint, classes="hint", markup=False)] if s.hint else []),
                *([Static(warn, classes="warn", markup=False)] if warn else [])]

    async def changed(self, widget: Any, value: Any) -> None:
        if not hasattr(widget, "setting") or not widget.is_attached:
            return
        device, s = widget.setting
        if device is not self.shown or value == self.vm.get(device, s.key):
            return
        self.vm.set(device, s.key, value)
        self.refresh_lines()
        if s.kind in ("choice", "bool"):     # what is shown may depend on it
            await self.draw(device, focus=s.key)

    async def on_input_changed(self, event: Input.Changed) -> None:
        if event.input.id == "name":
            self.named = True
            self.vm.name = event.value
            self.query_one("#say", Static).update("")
        else:
            await self.changed(event.input, event.value)

    async def on_checkbox_changed(self, event: widgets.Checkbox.Changed) -> None:
        await self.changed(event.checkbox, event.value)

    async def on_select_changed(self, event: Select.Changed) -> None:
        if event.select.id != "template":
            await self.changed(event.select, event.value)
        elif self.vm and event.value is not Select.BLANK and event.value != self.vm.template:
            self.vm.fill_in(event.value)
            if self.vm.kind and not self.named:
                with self.prevent(Input.Changed):
                    self.query_one("#name", Input).value = self.vm.name = event.value
            at = self.vm.devices.index(self.shown) if self.shown in self.vm.devices else 0
            self.shown = None
            self.show_list(at)

    # ---- the buttons

    async def on_button_pressed(self, event: Button.Pressed) -> None:
        name = event.button.id or ""
        if name == "cancel":
            self.exit()
        elif name.startswith("save"):
            self.save(start=name == "save-start")
        elif hasattr(event.button, "picks"):
            self.pick(*event.button.picks)
        elif name.startswith("attach-"):
            at = self.shown
            disc = name.removeprefix("attach-")
            self.vm.dropped.discard(disc)
            self.vm.insert(disc)
            self.show_list(self.vm.devices.index(at))
            await self.draw(at)
            self.query_one("#devices").focus()
        elif name == "add-device":
            there = {d.kind for d in self.vm.devices}
            self.push_screen(Choose("Add device", [Option(DEVICES[k], id=k) for k in ADDED if k in MANY or k not in there]), self.add)
        elif name == "remove-device":
            at = self.vm.devices.index(self.shown)
            self.vm.dropped.add(self.shown.disc)
            del self.vm.devices[at]
            self.show_list(min(at, len(self.vm.devices) - 1))
            self.query_one("#devices").focus()

    def add(self, kind: Optional[str]) -> None:
        if kind:
            self.show_list(self.vm.devices.index(self.vm.add(kind)))

    def pick(self, device: Device, s: Setting) -> None:
        now = str(self.vm.get(device, s.key)).strip()
        path = self.vm.folder / Path(now).expanduser() if now else Path.home()
        folder = path if path.is_dir() else path.parent if path.parent.is_dir() else Path.home()

        async def picked(file: Optional[str]) -> None:
            if file:
                self.vm.set(device, s.key, file)
                self.refresh_lines()
                await self.draw(device, focus=s.key)
        self.push_screen(ChooseFile(s.label, folder.resolve(), s.options[0][0].split() if s.options else []), picked)

    def save(self, start: bool) -> None:
        try:
            self.vm.check()
        except (setup_lib.SetupError, OSError, subprocess.SubprocessError) as exc:
            self.query_one("#say", Static).update(str(exc))
            return
        self.vm.start = start
        self.exit(self.vm)


def main() -> int:
    parser = argparse.ArgumentParser(description="The VM window of tools/workspace vm.")
    parser.add_argument("--workspace", required=True)
    parser.add_argument("--result-file", required=True)
    args = parser.parse_args()
    ws = Path(args.workspace).expanduser()

    app = VmApp(ws)
    vm = app.run()
    if app.return_code:
        return app.return_code
    if vm is None:
        return 130
    result = {}
    try:
        if isinstance(vm, str):
            setup_lib.create_template_vm(ws, vm)
        else:
            had = vm.text
            vm.save()
            if vm.kind != "debian":     # which has said it
                print(f"\nSaved {vm.file}\nStart it with:\n  {shlex.quote(str(ws / 'bin' / 'natemu-run'))} {vm.name}")
            notes = vm.next_steps()
            if notes:
                print("\n".join(notes))
            venus = "display.acceleration.venus.enabled"
            result = {"name": vm.name, "start": vm.start, "three_d": bool(vm.values.get(venus)) and (not had or venus in vm.touched),
                      "venera": any(d.disc == "venera" for d in vm.devices)}
    except (setup_lib.SetupError, OSError) as exc:
        print(f"workspace: {exc}", file=sys.stderr)
        return 1
    Path(args.result_file).write_text(json.dumps(result), encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
