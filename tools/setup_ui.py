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
from typing import List, Optional

from rich.text import Text
from textual.app import App, ComposeResult
from textual.containers import Grid, Horizontal, Vertical, VerticalScroll
from textual import widgets
from textual.widgets import Button, Header, Input, Label, Static

TOOLS_DIR = Path(__file__).resolve().parent
if str(TOOLS_DIR) not in sys.path:
    sys.path.insert(0, str(TOOLS_DIR))

import setup_lib

OFFERED = {name: route for name, route in setup_lib.ROUTES.items() if route.offered}
FILES = {"files.virtio_iso": "virtio-win.iso", "files.microsoft_wdk": "Microsoft WDK", "files.microsoft_sdk": "Microsoft SDK",
         "files.apple_toolkit": "Game Porting Toolkit", "files.venera": "Venera installer"}
ASKED = {"files.virtio_iso": "virtio-win.iso, as downloaded", "files.microsoft_wdk": "the .nupkg file, as downloaded", "files.microsoft_sdk": "the .nupkg file, as downloaded",
         "files.apple_toolkit": "Game_Porting_Toolkit_3.0.dmg, as downloaded", "files.venera": "the .exe file, as downloaded"}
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
    #group-windows, #group-direct3d, #group-driver, #group-d3dmetal, #group-venera {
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
        self.title = {"init": "natemu: Workspace Setup", "config": "natemu: Workspace Settings"}[mode]
        self.mode = mode
        self.initial_workspace = workspace
        self.result_file = result_file
        self.settings = setup_lib.read_settings(workspace)
        self.settings_chosen = False     # the user changed an answer, so another folder does not
        self.windows_items: list = []
        self.risky: Optional[str] = None     # the toolkit version that the tick at #set-risk is for
        self.prereqs = self._check()
        self.answers = self.settings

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
        self.query_one("#group-venera").display = "venera" in routes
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
        elif found.missing("graphics", "windows", "driver", *setup_lib.ROUTES):
            lines += [[], [("You can go on: a part is left out until what is marked ✗ is there.", "yellow")]]
        box = self.query_one("#prereq", Static)
        box.update(Text("\n").join(Text.assemble(*line) for line in lines))
        box.set_class(not found.ok(), "bad")

    def _compose_windows(self) -> ComposeResult:
        def file(key: str) -> ComposeResult:
            name = key.replace(".", "-")
            with Horizontal(classes="file"):
                yield Label(FILES[key], classes="field-label")
                yield Input(value=self.settings[key], placeholder=f"path of {ASKED[key]}; optional", id=name, classes="field-input")
            yield Static("", id=f"state-{name}", classes="file-state", markup=False)

        yield Label("Windows", classes="section-title section")
        yield Checkbox("Enable Windows guests", value=self.settings["windows.enabled"], id="set-windows")
        with Vertical(id="group-windows"):
            yield from file("files.virtio_iso")
            yield Static("Direct3D requires 3D graphics.", id="no-direct3d", classes="hint")
            with Vertical(id="group-direct3d"):
                yield Label("Direct3D backends", classes="group-title")
                yield Static(setup_lib.ROUTES_NOTE, classes="hint")
                with Grid(id="routes"):
                    for text in ("Backend", "Direct3D versions", "Required files"):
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
                    yield Checkbox("Use unsupported version at my own risk", value=False, id="set-risk")
                with Vertical(id="group-venera"):
                    yield from file("files.venera")

    def compose(self) -> ComposeResult:
        yield Header(show_clock=False)
        with Body(id="body"):
            if self.mode == "init":
                yield Label("Workspace folder", classes="section-title section")
                yield Static("Location of the natemu build and virtual machines.", classes="hint")
                yield Input(value=str(self.initial_workspace), id="ws-input")
                yield Static("", id="ws-state", classes="hint", markup=False)
            yield Label("3D graphics", classes="section-title section")
            yield Static("GPU acceleration for guests. Adds several minutes to the build.", classes="hint")
            yield Checkbox("Enable 3D graphics", value=self.settings["graphics.enabled"], id="set-3d")
            yield from self._compose_windows()
            yield Label("Requirements", classes="section-title section")
            yield Static("", id="prereq", markup=False)

        with Vertical(id="bottom-bar"):
            yield Static("", id="error", markup=False)
            with Horizontal(id="actions"):
                yield Button("Cancel", id="btn-cancel")
                yield Button("Check again", id="btn-check")
                yield Button({"init": "Build", "config": "Save"}[self.mode], variant="primary", id="btn-ok")
            yield Static(KEYS, id="keys", markup=False)

    def on_mount(self) -> None:
        self._show_prereqs()
        if self.mode == "init":
            self._show_folder(str(self.initial_workspace))

    def on_input_changed(self, event: Input.Changed) -> None:
        """A file's path is checked as it is typed. Another folder may be a workspace already: the page then shows its settings."""
        name = event.input.id or ""
        if name.startswith("files-"):
            self.settings_chosen |= event.value != self.settings[name.replace("-", ".")]     # (not when the page puts the known one in)
            self._show_prereqs()
            return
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
        self.settings_chosen = True
        self._show_prereqs()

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
                      and self.answers[i.setting] not in ("", self.settings[i.setting])), None)
        if wrong:
            err.update(f"{wrong.detail}\nCorrect the path, or leave it empty for now.")
            return
        self.result_file.write_text(json.dumps({"workspace": str(ws), "settings": self.answers}), encoding="utf-8")
        self.exit(0, return_code=0)


def main() -> int:
    parser = argparse.ArgumentParser(description="Guided Textual UI for tools/workspace.")
    parser.add_argument("mode", choices=("init", "config"))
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
