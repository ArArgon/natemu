"""Unit tests for the Windows side of tools/workspace: settings, the check, the parts for Direct3D and Windows VMs."""
from __future__ import annotations

import contextlib
import hashlib
import io
import os
from pathlib import Path
import plistlib
import pty
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from types import SimpleNamespace
from unittest.mock import patch

import check_setup
import setup_lib
from test_workspace import setup_page, workspace

# Stand-ins for tools/renderer/dxmt.sh and d3dmetal.sh and tools/windows-driver/build.py: the same arguments, and the finished part put in place last.
FOLDER = '#!/bin/sh\nset -eu\n[ ! -e "$(dirname "$0")/fail" ] || { echo "it broke" >&2; exit 1; }\n' \
         'rm -rf "$2"; mkdir -p "$2"; echo "$3" > "$2/made-with"; [ ! -d "$3/Resources" ] || cp -R "$3" "$2/D3DMetal.framework"\n'
DISC = 'import pathlib, sys, time\nhere = pathlib.Path(__file__).parent\nif (here / "fail").exists(): sys.exit("it broke")\n' \
       'wdk, sdk, out = map(pathlib.Path, sys.argv[1:])\nout.parent.mkdir(parents=True, exist_ok=True)\n' \
       'out.write_text(f"{(here / \'driver\').read_text()}, written at {time.time_ns()}")\n'     # as hdiutil: never the same bytes twice
BOTH = {"graphics.enabled": True, "windows.enabled": True, "graphics.windows": ["dxmt", "d3dmetal"]}


class WindowsTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name).resolve()
        self.repo, self.ws = self.tmp / "repo", self.tmp / "ws"
        for folder in ("tools/renderer", "tools/windows-driver"):
            (self.repo / folder).mkdir(parents=True)
        for name in ("dxmt.sh", "d3dmetal.sh"):
            (self.repo / "tools/renderer" / name).write_text(FOLDER)
        (self.repo / "tools/windows-driver/build.py").write_text(DISC)
        (self.repo / "tools/windows-driver/driver").write_text("driver 1")
        self.wdk, self.sdk = self.file("wdk.nupkg", b"wdk"), self.file("sdk.nupkg", b"sdk")
        (self.repo / "tools/windows-driver/pins.toml").write_text("".join(
            f'[packages.{f.stem}]\nname = "Microsoft.{f.stem}"\nversion = "1.2"\nsha512 = "{hashlib.sha512(f.read_bytes()).hexdigest()}"\n' for f in (self.wdk, self.sdk)))
        self.iso = self.file("virtio-win.iso", bytes(0x8001) + b"CD001" + bytes(34) + b"virtio-win-0.1.285" + bytes(40))
        setup_lib.init_workspace(self.repo, self.ws)
        self.kept = self.ws / "resources/supplied"
        (self.ws / "resources/OVMF.fd").write_bytes(b"ovmf")
        self.query = check_setup.query
        which = shutil.which      # a compiler this Mac has on PATH is not the test's
        p = patch.object(shutil, "which", lambda name, *a, **k: None if name in ("clang-cl", "lld-link") else which(name, *a, **k))
        p.start()
        self.addCleanup(p.stop)
        self.macos, self.brew, self.unsigned = "26.1", {"llvm@15", "llvm", "lld"}, []
        for target, name, new in ((setup_lib, "REPO", self.repo), (check_setup, "macos_version", lambda: self.macos),
                                  (check_setup, "homebrew", lambda f: Path("/brew", f) if f in self.brew else None),
                                  (check_setup, "query", lambda cmd, _: (None, "exit 1: no") if cmd[0] in self.unsigned else ("", None))):
            p = patch.object(target, name, new)
            p.start()
            self.addCleanup(p.stop)

    def file(self, name, data):
        (self.tmp / name).write_bytes(data)
        return self.tmp / name

    def toolkit(self, version):
        folder = self.tmp / f"toolkit {version}" / "D3DMetal.framework"
        if folder.parent.exists():     # made before, and maybe changed since
            return folder
        (folder / "Resources").mkdir(parents=True)
        (folder / "D3DMetal").write_bytes(b"code")
        (folder / "Resources/Info.plist").write_bytes(plistlib.dumps({"CFBundleShortVersionString": version}))
        return folder

    def settings(self, **files):
        known = {"virtio_iso": self.iso, "microsoft_wdk": self.wdk, "microsoft_sdk": self.sdk, "apple_toolkit": self.toolkit("3.0"), **files}
        return {**BOTH, **{f"files.{k}": str(v) for k, v in known.items()}}

    def image(self, name, *contents, licence=False):
        """A disk image with these files and folders, and with a licence in RTF alone, as Apple's."""
        with tempfile.TemporaryDirectory() as tmp:
            for i in contents:
                subprocess.run(["ditto", str(i), str(Path(tmp, "in/redist/lib", i.name) if i.is_dir() else Path(tmp, "in", i.name))], check=True)
            quiet = {"check": True, "stdout": subprocess.DEVNULL, "stderr": subprocess.DEVNULL}
            made = self.tmp / name
            subprocess.run(["hdiutil", "makehybrid", "-hfs", "-o", f"{tmp}/plain.dmg", f"{tmp}/in"], **quiet)
            subprocess.run(["hdiutil", "convert", f"{tmp}/plain.dmg", "-ov", "-format", "UDZO", "-o", str(made)], **quiet)     # faster than create
            if licence:
                part = lambda data: [{"Attributes": "0x0000", "Data": data, "ID": "5000", "Name": "English"}]
                names = b"".join(bytes([len(s)]) + s for s in (b"English", b"Agree", b"Disagree", b"Print", b"Save", b"Agree?"))
                Path(tmp, "licence").write_bytes(plistlib.dumps({"LPic": part(bytes([0, 0, 0, 1] + [0] * 6)), "STR#": part(b"\0\6" + names),
                                                                 "RTF ": part(rb"{\rtf1\ansi A LICENCE OF THIS TEST}")}))
                subprocess.run(["hdiutil", "udifrez", "-xml", f"{tmp}/licence", "", str(made)], **quiet)
        return made

    def take_in(self, *answers, terminal=True, **files):
        """take_in with these files given: the questions it asked, and what it printed."""
        setup_lib.write_settings(self.ws, {f"files.{k}": str(v) for k, v in files.items()})
        asked, left, out = [], list(answers), io.StringIO()

        def ask(question):
            asked.append(question)
            answer = left.pop(0)
            if isinstance(answer, BaseException):
                raise answer
            return answer
        with patch.object(setup_lib, "in_terminal", return_value=terminal), contextlib.redirect_stdout(out), \
             patch.object(tempfile, "tempdir", str(self.tmp)), patch.dict(os.environ, {"PAGER": f"tee -a {self.tmp}/shown"}):
            setup_lib.take_in(self.repo, self.ws, ask)
        self.assertEqual(left, [], "every answer was asked for")
        self.closed()
        return asked, out.getvalue()

    def closed(self):
        self.assertNotIn(str(self.tmp), subprocess.run(["hdiutil", "info"], capture_output=True, text=True).stdout, "an image is still open")
        self.assertEqual(list(self.tmp.glob("natemu-image-*")), [])

    def given(self, name):
        return setup_lib.read_settings(self.ws)[f"files.{name}"]

    def run_tool(self, *argv, answer=None):
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err), patch.object(workspace, "_ask", return_value=answer):
            return workspace.main(list(argv)), out.getvalue(), err.getvalue()

    def items(self, **changes):
        settings = {**setup_lib.read_settings(self.ws), **self.settings(), **{k.replace("__", "."): v for k, v in changes.items()}}
        return {i.label: i for i in setup_lib.check_windows(self.repo, settings)}

    # ---- settings

    def test_settings_by_key_are_checked_saved_and_shown(self):
        rc, out, _ = self.run_tool("config", "graphics.windows=d3dmetal,dxmt")
        self.assertEqual(rc, 0)
        self.assertEqual({k: v for k, v in setup_lib.read_settings(self.ws).items() if v}, BOTH, "a route turns on what it needs")
        for key in BOTH:
            self.assertIn(f"{key} = ", out)
        shown = self.run_tool("config", "--show")[1].splitlines()[1:]
        self.assertEqual([line.split(" = ")[0] for line in shown], list(setup_lib.SETTINGS))
        self.assertTrue(all("     # " in line for line in shown))
        for bad, says in (("graphics.windows=venera", "venera cannot be built yet"), ("graphics.windows=dxvk", "a list of dxmt, d3dmetal"),
                          ("windows.enabled=1", "true or false"), (f"files.virtio_iso={self.wdk}", "not an ISO file"), ("files.virtio_iso=/no/x.iso", "no such file"),
                          (f"files.microsoft_wdk={self.sdk}", "not version 1.2 of Microsoft.wdk"), (f"files.apple_toolkit={self.tmp}", "not Apple's")):
            before = (self.ws / "workspace.toml").read_text()
            rc, _, err = self.run_tool("config", bad)
            self.assertEqual((rc, says in err, (self.ws / "workspace.toml").read_text()), (1, True, before), (bad, err))
        self.assertEqual(self.run_tool("config", f"files.virtio_iso={self.iso}", f"files.apple_toolkit={self.toolkit('3.0').parent}")[0], 0)
        self.assertTrue((self.kept / "D3DMetal.framework/D3DMetal").is_file(), "the folder around it does too")
        self.assertEqual(self.run_tool("config", "files.virtio_iso=", "graphics.windows=")[0], 0)
        self.assertNotIn("virtio_iso", (self.ws / "workspace.toml").read_text())
        self.assertEqual(setup_lib.read_settings(self.ws)["graphics.windows"], [])
        self.assertIn("nothing changed", self.run_tool("config", "graphics.windows=")[1])

    def test_a_plain_workspace_gets_no_lines_about_windows(self):
        setup_lib.write_settings(self.ws, {**{k: v for k, (v, _) in setup_lib.SETTINGS.items()}, "graphics.enabled": True})
        self.assertEqual(setup_lib.load_toml((self.ws / "workspace.toml").read_text()), {"workspace": {"version": 1}, "graphics": {"enabled": True}})

    # ---- the check

    def test_check_lists_what_each_answer_needs(self):
        groups = lambda **kw: [i.group for i in self.items(**kw).values()]
        self.assertEqual(groups(windows__enabled=False), [])
        self.assertEqual(groups(graphics__enabled=False), ["windows"], "no Direct3D without 3D")
        self.assertEqual(groups(graphics__windows=["dxmt"]), ["windows"] + ["driver"] * 4 + ["dxmt"])
        self.assertEqual(groups(graphics__windows=["d3dmetal"]), ["windows"] + ["driver"] * 4 + ["d3dmetal"] * 2)
        self.assertTrue(all(i.ok and not i.warn for i in self.items().values()))
        self.brew.clear()
        self.unsigned = ["arch"]
        missing = [i.label for i in self.items().values() if not i.ok]
        self.assertEqual(missing, ["llvm", "lld", "llvm@15", "Rosetta"])
        res = check_setup.CheckResult(list(self.items(files__virtio_iso="", files__microsoft_wdk="").values()))
        lines = check_setup.text([*res.lines(), *res.fixes()])
        for text in ("Windows has no network", check_setup.VIRTIO_WIN, "https://www.nuget.org/packages/Microsoft.wdk/1.2", "brew install llvm lld llvm@15\n",
                     "softwareupdate --install-rosetta", "config files.virtio_iso=PATH files.microsoft_wdk=PATH"):
            self.assertIn(text, lines)
        self.macos = "15.7"
        self.assertEqual([i.group for i in setup_lib.check_windows(self.repo, {**setup_lib.read_settings(self.ws), **self.settings()}) if i.label == "macOS 26"][-1:], ["d3dmetal"])

    def test_a_path_may_be_dragged_in(self):
        file = self.file("a b.nupkg", b"x").resolve()
        for text in (str(file), f" {file} ", str(file).replace(" ", "\\ "), f"'{file}'", f'"{file}"'):
            self.assertEqual(setup_lib.user_file("files.microsoft_wdk", text), str(file), text)
        odd = self.file("it's.nupkg", b"x").resolve()
        self.assertEqual(setup_lib.user_file("files.microsoft_wdk", str(odd)), str(odd), "a name with a quote in it")
        self.assertTrue(setup_lib.user_file("files.microsoft_wdk", f"'{file}").endswith("a b.nupkg"), "half typed")

    def test_the_wrong_file_is_told_apart(self):
        other = self.file("other.iso", bytes(0x8001) + b"CD001" + bytes(34) + b"WINDOWS" + bytes(40))
        self.assertIn("not virtio-win's", self.items(files__virtio_iso=str(other))["virtio drivers (virtio-win.iso)"].detail)
        self.assertIn("or damaged", self.items(files__microsoft_wdk=str(self.sdk))["Microsoft's WDK package"].detail)
        self.wdk.write_bytes(b"wdk, cut")
        self.assertFalse(self.items()["Microsoft's WDK package"].ok, "the file changed at the same path")
        header = bytes(0x8001) + b"CD001" + bytes(34) + b"virtio-win-0.1.285".ljust(40, b"\0") + (20).to_bytes(4, "little")
        for size, good in ((20 * 2048, True), (20 * 2048 - 1, False)):
            iso = self.file("download.iso", header.ljust(size, b"\0"))
            self.assertEqual(self.items(files__virtio_iso=str(iso))["virtio drivers (virtio-win.iso)"].ok, good, size)
        self.assertIn("not all of it", self.run_tool("config", f"files.virtio_iso={iso}")[2])

    @unittest.skipIf(os.geteuid() == 0, "root reads everything")
    def test_a_file_that_cannot_be_read_is_a_cross(self):
        toolkit, closed = self.toolkit("3.0"), self.tmp / "closed"
        closed.mkdir()
        hidden = closed / "virtio-win.iso"
        hidden.write_bytes(self.iso.read_bytes())
        for path in (self.iso, self.wdk, toolkit / "Resources/Info.plist", closed):
            path.chmod(0)
            self.addCleanup(path.chmod, 0o700)
        items = self.items()
        for label, path in (("virtio drivers (virtio-win.iso)", self.iso), ("Microsoft's WDK package", self.wdk), ("Apple's Game Porting Toolkit", toolkit)):
            self.assertEqual((items[label].ok, items[label].detail), (False, f"{path}: cannot be read: Permission denied"))
        for key, path in (("virtio_iso", self.iso), ("virtio_iso", hidden), ("apple_toolkit", toolkit), ("apple_toolkit", closed)):
            rc, _, err = self.run_tool("config", f"files.{key}={path}")
            self.assertEqual((rc, "cannot be read: Permission denied" in err), (1, True), (path, err))

    def test_the_versions_of_apples_toolkit(self):
        def state(version, yes=""):
            i = self.items(files__apple_toolkit=str(self.toolkit(version)), graphics__unsupported_toolkit=yes)["Apple's Game Porting Toolkit"]
            return i.ok, i.warn, i.confirm, i.detail
        self.assertEqual(state("2.1")[:3], (False, False, None))
        self.assertIn("too old", state("2.1")[3])
        for good in ("3.0", "3.1", "3.0b2"):
            self.assertEqual(state(good)[:3], (True, False, None), good)
        self.assertEqual(state("4.0b4"), (False, False, "4.0 beta 4",
                                          "natemu is tested with 3.0. 4.0 beta 4 is not supported and will have rendering issues and crashes."))
        self.assertIn("4.0 is not supported and may have", state("4.0")[3])
        self.assertEqual(state("4.0b4", "4.0 beta 4")[:3], (True, True, None))
        self.assertEqual(state("4.0b5", "4.0 beta 4")[:3], (False, False, "4.0 beta 5"), "the yes is for that version only")
        self.unsigned = ["codesign"]
        self.assertIn("not as Apple signed it", state("3.0")[3])

    def test_an_unsupported_toolkit_waits_for_a_yes(self):
        beta = str(self.toolkit("4.0b4"))
        rc, out, _ = self.run_tool("config", f"files.apple_toolkit={beta}")
        self.assertEqual((rc, "config graphics.unsupported_toolkit='4.0 beta 4'" in out), (0, True), out)
        self.assertEqual(setup_lib.read_settings(self.ws)["graphics.unsupported_toolkit"], "")
        setup_lib.write_settings(self.ws, self.settings(apple_toolkit=beta))
        for answer, used in ((None, beta), (False, ""), (True, str(self.kept / "D3DMetal.framework"))):
            asked, _ = self.take_in(answer, apple_toolkit=beta)
            self.assertTrue(asked[0].endswith("rendering issues and crashes. Proceed at your own risk?"))
            self.assertEqual((self.given("apple_toolkit"), self.items(files__apple_toolkit=used)["Apple's Game Porting Toolkit"].ok), (used, answer is True))
        self.assertEqual(self.take_in(), ([], ""), "asked once")

    # ---- the parts

    def build(self, keys, chk=None):
        """build_parts with these keys from the framework: the problem, which parts were built, and what was printed."""
        def framework(repo, what, kind, *toolkit):
            asked.append((what, kind, *toolkit))
            if what == "build":
                (made := self.tmp / "cache" / keys["renderer"]).mkdir(parents=True, exist_ok=True)
                (made / "pins").write_text(keys["renderer"])
                return str(made)
            return keys["renderer"] if kind.startswith("renderer") else keys[kind]
        asked, built, out = [], [], io.StringIO()
        run, make = setup_lib._run_script, setup_lib.build_renderer
        with patch.object(setup_lib, "_framework", framework), contextlib.redirect_stdout(out), \
             patch.object(setup_lib, "build_renderer", lambda *a: (built.append("renderer"), make(*a))), \
             patch.object(setup_lib, "_run_script", lambda repo, name, cmd: (built.append(name), run(repo, name, cmd))):
            chk = chk or check_setup.CheckResult(setup_lib.check_windows(self.repo, setup_lib.read_settings(self.ws)))
            problem = setup_lib.build_parts(self.repo, self.ws, chk)
        self.asked = asked
        return problem, built, out.getvalue()

    def test_parts_are_built_once_and_again_only_for_their_own_key(self):
        setup_lib.write_settings(self.ws, self.settings())
        lib, keys = self.ws / "lib", {"renderer": "r1", "dxmt": "x1 llvm@15=15.0.7", "d3dmetal": "m1", "driver": "d1 llvm=22.1 lld=22.1"}
        every = ["renderer", "dxmt", "d3dmetal", "driver"]
        self.assertEqual(self.build(keys)[:2], (None, every))
        self.assertEqual((lib / "renderer/neptune/dxmt/made-with").read_text(), "/brew/llvm@15\n")
        self.assertTrue((lib / "renderer/neptune/d3dmetal/D3DMetal.framework/D3DMetal").is_file())
        self.assertTrue((lib / "windows/natemu-neptune.iso").read_text().startswith("driver 1,"))
        self.assertEqual(self.build(keys)[:2], (None, []))
        for name in every:
            keys[name] = keys[name].replace("1 ", "2 ") if " " in keys[name] else keys[name] + "x"
            self.assertEqual(self.build(keys)[:2], (None, [name]), "and a new renderer keeps the parts in its folder")
        keys["dxmt"] = keys["dxmt"].replace("15.0.7", "15.0.8")
        self.assertEqual(self.build(keys)[1], ["dxmt"], "another LLVM")
        keys["dxmt"], keys["driver"] = keys["dxmt"].replace("15.0.8", "-"), keys["driver"].replace("=22.1", "=-")
        for file in (self.wdk, self.sdk):
            file.unlink()
        self.brew.clear()
        self.assertEqual(self.build(keys)[:2], (None, []), "finished parts need neither the tools nor Microsoft's packages")
        (lib / "renderer/neptune/dxmt/made-with").write_text("damaged")
        problem, built, _ = self.build(keys)
        self.assertEqual(built, [])
        self.assertRegex(problem, "Direct3D with DXMT: not built: something it needs is missing. The one from before stays(.|\n)*brew install llvm@15")

    def test_the_check_asks_for_nothing_that_only_finished_parts_needed(self):
        setup_lib.write_settings(self.ws, self.settings())
        keys = {"renderer": "r", "dxmt": "x llvm@15=15.0.7", "d3dmetal": "m", "driver": "d llvm=22.1 lld=22.1"}
        self.build(keys)
        setup_lib.write_settings(self.ws, {"files.microsoft_wdk": "", "files.microsoft_sdk": ""})
        self.brew.clear()

        def missing():
            plain = check_setup.CheckResult()
            with patch.object(setup_lib, "_framework", lambda repo, what, kind, *a: keys[kind]), patch.object(check_setup, "check_all", lambda *a, **k: plain):
                return [i.label for i in setup_lib.check(self.repo, self.ws).missing()]
        self.assertEqual(missing(), [])
        self.unsigned = ["arch"]
        self.assertEqual(missing(), ["Rosetta"], "D3DMetal does not run without it")
        self.unsigned = []
        keys["driver"] = "d2 llvm=- lld=-"
        self.assertEqual(missing(), ["llvm", "lld", "Microsoft's WDK package", "Microsoft's SDK package"], "a new version needs all of it again")

    # ---- the files, into the workspace

    def test_the_downloads_may_go_once_the_workspace_has_them(self):
        setup_lib.write_settings(self.ws, self.settings())
        vm = self.vm("before", "--os", "windows")[0]
        _, out = self.take_in()
        self.assertIn(f"These VMs still use {self.iso}. Keep it, or write the new path in:\n  {self.ws}/vms/before/vm.toml\n", out)
        self.assertEqual((self.ws / "vms/before/vm.toml").read_text(), vm)
        self.assertIn(f"natemu does not need {self.wdk} any more", out)
        with patch.object(setup_lib, "_clone_raw_disk", side_effect=AssertionError("copied again")):
            self.assertEqual(self.take_in(), ([], ""))
            self.take_in(virtio_iso=self.iso, microsoft_wdk=self.wdk)
        for file in (self.iso, self.wdk, self.sdk):
            file.unlink()
        shutil.rmtree(self.toolkit("3.0").parent)
        self.assertNotIn(str(self.tmp), (self.ws / "workspace.toml").read_text())
        self.ws = setup_lib.switch_workspace(self.repo, str(self.ws.rename(self.tmp / "moved")))
        state = lambda: {i.label: i.ok and not i.warn for i in setup_lib.check_windows(self.repo, setup_lib.read_settings(self.ws))}
        self.assertTrue(all(state().values()), state())
        _, cfg, _ = self.vm("after", "--os", "windows")
        path = {d["id"]: d["path"] for d in cfg["disk"]}["drivers"]
        self.assertEqual(path, "../../resources/supplied/virtio-win.iso")
        self.assertTrue((self.ws / "vms/after" / path).is_file())
        self.assertEqual(self.run_tool("config", "files.virtio_iso=")[0], 0)
        self.assertFalse(state()["virtio drivers (virtio-win.iso)"], "forgotten")

    def test_a_stopped_copy_is_no_copy_and_a_new_file_replaces_the_old(self):
        def stopped(src, dst):
            dst.write_bytes(b"half")
            raise KeyboardInterrupt
        with patch.object(setup_lib, "_clone_raw_disk", stopped), self.assertRaises(KeyboardInterrupt):
            self.take_in(virtio_iso=self.iso)
        self.assertEqual((list(self.kept.iterdir()), self.given("virtio_iso")), ([], str(self.iso)))
        self.take_in()
        new = self.file("new.iso", self.iso.read_bytes() + b"new")
        self.take_in(virtio_iso=new)
        self.assertEqual((self.kept / "virtio-win.iso").read_bytes(), new.read_bytes())
        self.assertEqual([p.name for p in self.kept.iterdir()], ["virtio-win.iso"])

    def test_apples_disk_image_is_opened_and_closed_and_only_the_framework_kept(self):
        inner = self.image("Evaluation environment for Windows games 3.0.dmg", self.toolkit("3.0"), licence=True)
        outer = self.image("Game_Porting_Toolkit_3.0.dmg", inner, self.wdk, self.image("Another.dmg", self.wdk))
        setup_lib.init_workspace(self.repo, self.tmp / "remembered")
        asked, out = self.take_in(terminal=False, apple_toolkit=outer)
        self.assertEqual((asked, self.given("apple_toolkit"), self.kept.exists()), ([], str(outer), False))
        self.assertIn(f"Run in a terminal: tools/workspace --path {self.ws} build", out)
        self.assertFalse(self.items(files__apple_toolkit=str(outer))["Apple's Game Porting Toolkit"].ok)

        asked, out = self.take_in(False)
        self.assertEqual((asked, self.given("apple_toolkit"), self.kept.exists()), (["Do you agree to this licence?"], "", False))
        self.assertIn("A LICENCE OF THIS TEST", (self.tmp / "shown").read_text(), "shown before the question")
        self.assertRegex(out, f"You did not agree to the licence of Evaluation.*Direct3D with D3DMetal is left out(.|\n)*config files.apple_toolkit={outer}")
        with self.assertRaises(KeyboardInterrupt):
            self.take_in(KeyboardInterrupt(), apple_toolkit=outer)
        self.closed()

        self.take_in(True)
        kept = self.kept / "D3DMetal.framework"
        self.assertEqual((self.given("apple_toolkit"), check_setup.toolkit_version(kept)), (str(kept), "3.0"))
        self.assertEqual({p.name for p in self.kept.iterdir()}, {kept.name, f"{kept.name}.from"})
        self.assertEqual(self.take_in(apple_toolkit=outer)[0], [], "the same image is not opened again")
        self.assertEqual(self.given("apple_toolkit"), str(kept))

    def test_the_version_in_an_image_is_asked_about_before_it_replaces_the_old(self):
        self.take_in(apple_toolkit=self.toolkit("3.0"))
        kept, beta = self.kept / "D3DMetal.framework", self.image("3.0.dmg", self.toolkit("4.0b4"))
        for answer, version in ((False, "3.0"), (True, "4.0 beta 4")):
            asked, _ = self.take_in(answer, apple_toolkit=beta)
            self.assertIn("4.0 beta 4 is not supported and will have", asked[0])
            self.assertEqual((check_setup.toolkit_version(kept), self.given("apple_toolkit")), (version, str(kept)))
        self.assertEqual(setup_lib.read_settings(self.ws)["graphics.unsupported_toolkit"], "4.0 beta 4")

    def test_what_is_not_apples_is_refused(self):
        self.take_in(apple_toolkit=self.toolkit("3.0"))
        images = {"not as Apple signed it": self.image("unsigned.dmg", self.toolkit("3.1")), "too old": self.image("old.dmg", self.toolkit("2.1")),
                  "no D3DMetal.framework in empty.dmg": self.image("empty.dmg", self.wdk)}
        with patch.object(check_setup, "query", self.query):
            for says, image in images.items():
                out = self.take_in(apple_toolkit=image)[1]
                self.assertRegex(out, f"{says}(.|\n)*The one that the workspace has stays.\nTo give another file: .* config files.apple_toolkit=PATH")
                self.assertEqual((check_setup.toolkit_version(self.kept / "D3DMetal.framework"), self.given("apple_toolkit")), ("3.0", str(self.kept / "D3DMetal.framework")))
        shutil.rmtree(self.kept)
        self.assertIn("is left out", self.take_in(apple_toolkit=images["no D3DMetal.framework in empty.dmg"])[1])
        self.assertEqual((self.given("apple_toolkit"), self.take_in()), ("", ([], "")), "not opened at every build")
        half = self.file("half.dmg", images["too old"].read_bytes()[:-9])
        self.assertIn("not a disk image, or not all of it", self.run_tool("config", f"files.apple_toolkit={half}")[2])

    def test_an_image_that_the_user_has_open_stays_open(self):
        image, folder = self.image("open.dmg", self.toolkit("3.0"), licence=True), self.tmp / "opened"
        subprocess.run(["hdiutil", "attach", str(image), "-readonly", "-nobrowse", "-mountpoint", str(folder)], check=True, capture_output=True)
        try:
            with patch.object(self, "closed"):
                for answer in (False, True):
                    self.assertEqual(self.take_in(answer, apple_toolkit=image)[0], ["Do you agree to this licence?"], "hdiutil opened it without a word")
                    self.assertEqual((os.path.ismount(folder), self.kept.exists()), (True, answer))
        finally:
            subprocess.run(["hdiutil", "detach", str(folder)], check=True, capture_output=True)
        self.assertEqual(check_setup.toolkit_version(self.kept / "D3DMetal.framework"), "3.0")

    def test_a_copy_that_is_not_whole_is_not_kept(self):
        def sealed(cmd, _):
            return (None, "a sealed resource is missing") if cmd[0] == "codesign" and not Path(cmd[-1], "big").exists() else ("", None)
        old, new = self.toolkit("3.0"), self.toolkit("3.1")
        for folder in (old, new):
            (folder / "big").touch()
        image, kept = self.image("new.dmg", new), self.kept / "D3DMetal.framework"
        full = self.tmp / "full"
        full.mkdir()
        (full / "ditto").write_text('#!/bin/sh\n/usr/bin/ditto "$1" "$2"; rm "$2/big"\necho "No space left on device" >&2\n')     # and exit 0, as the real one
        (full / "ditto").chmod(0o755)
        with patch.object(check_setup, "query", sealed):
            self.take_in(apple_toolkit=old)
            with patch.dict(os.environ, {"PATH": f"{full}:{os.environ['PATH']}"}):
                out = self.take_in(apple_toolkit=image)[1]
            self.assertIn("could not be copied into the workspace", out)
            self.assertNotIn("any more", out)
            self.assertEqual((check_setup.toolkit_version(kept), self.given("apple_toolkit"), [p.name for p in self.kept.iterdir()]), ("3.0", str(image), [kept.name]))
            self.take_in()
            self.assertEqual((check_setup.toolkit_version(kept), self.given("apple_toolkit")), ("3.1", str(kept)))
            (kept / "big").unlink()
            self.take_in(apple_toolkit=image)
            self.assertTrue((kept / "big").exists(), "a damaged copy is made again from the same image")

    def test_a_closed_terminal_leaves_no_image_open(self):
        inner = self.image("Evaluation environment.dmg", self.toolkit("3.0"), licence=True)
        setup_lib.write_settings(self.ws, {"files.apple_toolkit": str(self.image("outer.dmg", inner))})
        tool = [sys.executable, str(Path(workspace.__file__)), "--path", str(self.ws), "build"]
        env = {**os.environ, "PAGER": "cat", "TMPDIR": str(self.tmp)}

        def at_the_question(fd):
            said = b""
            while b"[y/N]" not in said:
                said += os.read(fd, 4096)
        for shell in ("zsh", "bash"):
            pid, fd = pty.fork()
            if not pid:
                os.execvpe(shell, [shell, "-f" if shell == "zsh" else "--norc", "-i"], env)
            os.write(fd, f"{shlex.join(tool)}\n".encode())
            at_the_question(fd)
            os.close(fd)
            os.waitpid(pid, 0)
            self.closes()
        master, slave = pty.openpty()
        with subprocess.Popen(tool, stdin=slave, stdout=slave, stderr=slave, env=env, start_new_session=True) as p:
            at_the_question(master)
            p.send_signal(signal.SIGHUP)
            time.sleep(0.05)
            p.send_signal(signal.SIGHUP)
            self.assertEqual(p.wait(30), 128 + signal.SIGHUP)
        os.close(master)
        os.close(slave)
        self.closed()

    def closes(self):
        """The tool ends on its own, and then nothing is open."""
        for _ in range(200):
            if subprocess.run(["pgrep", "-f", str(self.ws)], stdout=subprocess.DEVNULL).returncode:
                break
            time.sleep(0.1)
        self.closed()

    def test_a_workspace_from_before_keeps_the_toolkit_it_was_built_with(self):
        given = self.toolkit("3.0")
        setup_lib.write_settings(self.ws, self.settings())
        keys = {"renderer": "r", "dxmt": "x", "d3dmetal": "m", "driver": "d"}
        self.build(keys)
        shutil.rmtree(given.parent)
        out = self.take_in(False, apple_toolkit=self.image("new.dmg", self.toolkit("3.1"), licence=True))[1]
        self.assertIn("The one that the workspace has stays.", out)
        for value in (str(given), ""):
            setup_lib.write_settings(self.ws, {"files.apple_toolkit": value})
            self.assertEqual(self.given("apple_toolkit"), str(self.ws / "lib/renderer/neptune/d3dmetal/D3DMetal.framework"))
            self.assertEqual(self.build(keys)[:2], (None, []))
            self.take_in()
            self.assertEqual(self.given("apple_toolkit"), str(self.kept / "D3DMetal.framework"))
            shutil.rmtree(self.kept)
        self.take_in()
        self.run_tool("config", "files.apple_toolkit=")
        self.assertEqual(self.given("apple_toolkit"), "", "an emptied field is not filled again")
        for path in ("/typo/D3DMetal.framework", given):
            rc, _, err = self.run_tool("config", f"files.apple_toolkit={path}")
            self.assertEqual((rc, "no such file or folder" in err), (1, True), err)

    def test_a_failed_part_keeps_the_old_one_and_the_others_go_on(self):
        setup_lib.write_settings(self.ws, self.settings())
        keys = {"renderer": "r", "dxmt": "x", "d3dmetal": "m", "driver": "d"}
        self.build(keys)
        for folder in ("renderer", "windows-driver"):
            (self.repo / "tools" / folder / "fail").touch()
        keys = {k: v + "2" for k, v in keys.items()}
        problem, built, out = self.build(keys)
        self.assertEqual(built, ["renderer", "dxmt", "d3dmetal", "driver"])
        self.assertEqual(problem.count("The one from before stays"), 3)
        self.assertIn("it broke", out)
        self.assertTrue((self.ws / "lib/windows/natemu-neptune.iso").read_text().startswith("driver 1,"))
        self.assertTrue((self.ws / "lib/renderer/neptune/dxmt/made-with").is_file())
        for folder in ("renderer", "windows-driver"):
            (self.repo / "tools" / folder / "fail").unlink()
        self.assertEqual(self.build(keys)[:2], (None, ["dxmt", "d3dmetal", "driver"]), "tried again; the renderer has no script here")

    def test_direct3d_waits_for_the_renderer(self):
        setup_lib.write_settings(self.ws, self.settings())
        with patch.object(setup_lib.shutil, "copytree", side_effect=setup_lib.SetupError("no")):
            problem, built, _ = self.build({"renderer": "r", "dxmt": "x", "d3dmetal": "m", "driver": "d"})
        self.assertEqual(built, ["renderer", "driver"])
        self.assertEqual(problem.count("the 3D graphics it belongs to are not built"), 2)

    def test_a_new_disc_names_the_vms_that_need_it(self):
        setup_lib.write_settings(self.ws, self.settings())
        for name, text in {"has-disc": 'path = "../../lib/windows/natemu-neptune.iso"', "no-disc": "[display.acceleration.neptune]\nenabled = true",
                           "linux": "[display.acceleration.venus]\nenabled = true", "off": "[display.acceleration.neptune]\nenabled = false",
                           "taken-out": '# path = "../../lib/windows/natemu-neptune.iso"'}.items():
            (self.ws / "vms" / name).mkdir()
            (self.ws / "vms" / name / "vm.toml").write_text(text)
        keys = {"renderer": "r", "dxmt": "x", "d3dmetal": "m", "driver": "d llvm=22.1 lld=22.1 revision=8"}
        other = f"do not have its disc:\n  {self.ws}/vms/no-disc/vm.toml\nAdd these lines to each file:\n  [[disk]]\n"
        out = self.build(keys)[2]
        self.assertIn("is ready, and these VMs have its disc: has-disc\n", out)
        self.assertIn(other, out)
        disc = self.ws / "lib/windows/natemu-neptune.iso"
        before = disc.read_text()
        disc.write_text("damaged")
        problem, built, out = self.build(keys)
        self.assertEqual((problem, built, disc.read_text() == before), (None, ["driver"], False))
        self.assertNotIn("VMs", out, "other bytes, but the same driver")
        keys["driver"] = keys["driver"].replace("llvm=22.1", "llvm=22.2")
        problem, built, out = self.build(keys)
        self.assertEqual((problem, built), (None, ["driver"]))
        self.assertNotIn("VMs", out, "another compiler, but the same revision: Windows keeps the driver it has")
        keys["driver"] = "d2 llvm=22.2 lld=22.1 revision=9"
        out = self.build(keys)[2]
        self.assertRegex(out, "has changed, and these VMs have its disc: has-disc\n.*run install.cmd on the disc NATEMU3D in Windows again")
        self.assertIn(other, out)

    def test_a_vm_made_before_the_parts_gets_3d_from_the_build(self):
        setup_lib.write_settings(self.ws, self.settings(microsoft_wdk=""))
        file, keys = self.ws / "vms/w/vm.toml", {"renderer": "r", "dxmt": "x", "d3dmetal": "m", "driver": "d"}
        self.vm("w", "--os", "windows")
        self.assertNotIn(str(file), self.build(keys)[2], "the disc is still missing")
        setup_lib.write_settings(self.ws, self.settings())
        before = file.read_text().replace("cpus = 4", "cpus = 3     # mine")
        file.write_text(before)
        self.assertIn("now turned on in the VMs that waited for it: w\n", self.build(keys)[2])
        after = file.read_text()
        import tomllib
        table = tomllib.loads(after)
        self.assertEqual(table["display"]["acceleration"]["neptune"], {"enabled": True, "backend": "dxmt"})
        self.assertIn("natemu3d", [d["id"] for d in table["disk"]])
        self.assertIn("cpus = 3     # mine", after)
        changed = set(before.splitlines()) - set(after.splitlines())
        self.assertTrue(all(line.startswith(("# ", "enabled = false")) for line in changed), changed)
        self.assertNotIn("VMs", self.build(keys)[2], "said once")

    def test_linux_3d_names_the_macs_driver(self):
        setup_lib.write_settings(self.ws, self.settings())
        self.assertEqual(self.vm("m", "--3d=moltenvk")[1]["display"]["acceleration"], {"venus": {"enabled": True, "backend": "moltenvk"}})
        with patch.object(check_setup, "macos_version", return_value="26.1"):
            self.assertEqual(self.vm("k", "--3d=kosmickrisp")[1]["display"]["acceleration"], {"venus": {"enabled": True}})
        with patch.object(check_setup, "macos_version", return_value="15.7"):
            self.assertEqual(setup_lib.linux_drivers(), ["moltenvk"])
            with self.assertRaisesRegex(setup_lib.SetupError, "macOS 26"):
                setup_lib.venus("kosmickrisp")

    def test_init_says_which_parts_are_left_out(self):
        setup_lib.write_settings(self.ws, self.settings(virtio_iso="", microsoft_wdk=""))
        self.brew.discard("llvm@15")
        chk = check_setup.CheckResult(setup_lib.check_windows(self.repo, setup_lib.read_settings(self.ws)))
        text = "\n".join(setup_lib.summary(self.ws, chk))
        for line in ("3D graphics: yes, built after", "Direct3D with DXMT: yes, but not built for now; missing: llvm@15\n", "Direct3D with D3DMetal: yes, built after",
                     "3D driver disc for Windows: yes, but not built for now; missing: Microsoft's WDK package", "Windows guests: yes, but without a network for now"):
            self.assertIn(line, text)

    # ---- VMs

    def vm(self, name, *options):
        """The vm.toml that `vm iso` makes, as text and as natemu reads it, and what the command printed."""
        import tomllib
        installer = self.file("installer.iso", b"iso")
        rc, out, err = self.run_tool("vm", "iso", name, "--iso", str(installer), "--disk-format", "raw", "--no-viewer", *options)
        self.assertEqual(rc, 0, err)
        text = (self.ws / "vms" / name / "vm.toml").read_text()
        return text, tomllib.loads(text), out

    def test_a_windows_vm_gets_its_disk_discs_and_direct3d(self):
        setup_lib.write_settings(self.ws, self.settings())
        for made in ("renderer/neptune/dxmt", "windows"):
            (self.ws / "lib" / made).mkdir(parents=True)
        (self.ws / "lib/windows/natemu-neptune.iso").write_text("disc")
        _, cfg, out = self.vm("w1", "--os", "windows")
        disks = {d["id"]: d for d in cfg["disk"]}
        self.assertEqual(disks["root"]["bus"], "sata")
        self.assertEqual((self.ws / "vms/w1/disk.raw").stat().st_size, 64 << 30)
        self.assertEqual(list(disks), ["iso", "drivers", "natemu3d", "root"])
        self.assertEqual(disks["drivers"]["path"], str(self.iso))
        self.assertTrue((self.ws / "vms/w1" / disks["natemu3d"]["path"]).is_file())
        self.assertEqual((disks["natemu3d"]["media"], disks["natemu3d"]["readonly"]), ("cdrom", True))
        self.assertEqual(cfg["display"], {"device": "virtio-gpu", "acceleration": {"neptune": {"enabled": True, "backend": "dxmt"}}})
        self.assertTrue(cfg["machine"]["tablet"])
        self.assertNotIn("hyperv", cfg["machine"])
        for text in ("virtio-win-guest-tools.exe", "install.cmd", "Direct3D 9 programs do not work", "test-signing", setup_lib.TRUST_NOTE):
            self.assertIn(text, out)
        _, cfg, out = self.vm("w2", "--os", "windows", "--direct3d", "d3dmetal", "--driver-iso", "none", "--no-3d-disc", "--disk-size", "80G", "--disk-bus", "virtio")
        self.assertEqual([d["id"] for d in cfg["disk"]], ["iso", "root"])
        self.assertEqual(cfg["display"]["acceleration"]["neptune"], {"enabled": False, "backend": "d3dmetal"}, "not built: the VM starts all the same")
        self.assertIn("this VM starts without 3D. Run tools/workspace build, which then turns it on", out)
        _, cfg, out = self.vm("w3", "--os", "windows", "--direct3d", "none")
        self.assertNotIn(setup_lib.TRUST_NOTE, out)
        self.assertNotIn("acceleration", cfg["display"])
        _, cfg, _ = self.vm("w4", "--os", "windows", "--display", "bochs")
        self.assertNotIn("acceleration", cfg["display"])
        disk = self.file("old.raw", b"disk")
        self.assertEqual(self.run_tool("vm", "disk", "w5", "--disk", str(disk), "--os", "windows")[0], 0)

    def test_a_disc_that_is_not_built_is_left_out_with_the_lines_to_add(self):
        import tomllib
        setup_lib.write_settings(self.ws, self.settings())
        text, cfg, _ = self.vm("w", "--os", "windows")
        self.assertNotIn("natemu3d", [d["id"] for d in cfg["disk"]])
        later = tomllib.loads("\n".join(line[2:] if line.startswith(("# [[", "# id", "# path", "# media", "# readonly")) else line for line in text.splitlines()))
        self.assertIn("natemu3d", [d["id"] for d in later["disk"]])

    def test_without_direct3d_the_driver_disc_stays_away(self):
        setup_lib.write_settings(self.ws, self.settings())
        (self.ws / "lib/windows").mkdir(parents=True)
        (self.ws / "lib/windows/natemu-neptune.iso").write_text("disc")
        for n, options in enumerate((["--direct3d", "none"], ["--display", "bochs"], ["--no-display"])):
            text, _, out = self.vm(f"w{n}", "--os", "windows", *options)
            self.assertNotIn("natemu3d", text, options)
            self.assertNotIn("NATEMU3D", out, options)
        _, cfg, out = self.vm("asked", "--os", "windows", "--direct3d", "none", "--3d-disc")
        self.assertIn("natemu3d", [d["id"] for d in cfg["disk"]])
        self.assertNotIn("install.cmd", out)
        setup_lib.write_settings(self.ws, {"graphics.windows": []})
        (self.ws / "lib/windows/natemu-neptune.iso").unlink()
        text, _, out = self.vm("x", "--os", "windows", "--3d-disc")
        self.assertIn(setup_lib.DISC_WAITS, text)
        self.assertIn("config graphics.windows=dxmt", out)

    def test_a_windows_vm_without_the_virtio_drivers_says_so(self):
        for n, (path, why) in enumerate((("", "is not chosen"), (str(self.tmp / "moved.iso"), "moved.iso: no such file"), (str(self.wdk), "not an ISO file"))):
            setup_lib.write_settings(self.ws, {"files.virtio_iso": path})
            _, cfg, out = self.vm(f"w{n}", "--os", "windows")
            self.assertEqual([d["id"] for d in cfg["disk"]], ["iso", "root"])
            for text in ("This Windows will have no network: ", why, check_setup.VIRTIO_WIN, "config files.virtio_iso=PATH", 'id = "drivers"'):
                self.assertIn(text, out)
        for n, options in enumerate((["--os", "windows", "--driver-iso", "none"], ["--os", "windows", "--no-net"], ["--os", "windows", "--driver-iso", str(self.iso)], [])):
            self.assertNotIn("no network", self.vm(f"quiet{n}", *options)[2], options)

    # ---- the pages

    def test_a_yes_on_the_page_is_for_one_version_of_the_toolkit(self):
        setup_lib.write_settings(self.ws, {**self.settings(), "graphics.windows": ["d3dmetal"]})
        app, boxes = setup_page("config", self.ws)

        def choose(version):
            boxes["#files-apple_toolkit"].value = value = str(self.toolkit(version))
            app.on_input_changed(SimpleNamespace(input=SimpleNamespace(id="files-apple_toolkit"), value=value))
            return boxes["#set-risk"].value, app.answers["graphics.unsupported_toolkit"]
        self.assertEqual(choose("4.0b4"), (False, ""))
        boxes["#set-risk"].value = True
        app.on_checkbox_changed(SimpleNamespace(checkbox=boxes["#set-risk"], value=True))
        self.assertEqual(app.answers["graphics.unsupported_toolkit"], "4.0 beta 4")
        choose("3.0")
        self.assertEqual(choose("5.0"), (False, ""))

    def test_the_page_takes_a_disk_image_and_shows_what_the_workspace_has(self):
        self.take_in(virtio_iso=self.iso)
        self.iso.unlink()
        image = self.image("Game_Porting_Toolkit_3.0.dmg", self.wdk)
        setup_lib.write_settings(self.ws, BOTH)
        app, boxes = setup_page("config", self.ws)
        boxes["#files-apple_toolkit"].value = str(image)
        app.on_input_changed(SimpleNamespace(input=SimpleNamespace(id="files-apple_toolkit"), value=str(image)))
        items = {i.setting: i for i in app.windows_items if i.setting}
        self.assertTrue(items["files.apple_toolkit"].ok and items["files.apple_toolkit"].warn, "it does not hold the page up")
        self.assertEqual(app.answers["files.apple_toolkit"], str(image))
        self.assertTrue(items["files.virtio_iso"].ok)

    def test_the_page_saves_routes_only_when_it_asked(self):
        for name, value in (("#set-windows", True), ("#set-3d", True)):
            app, boxes = setup_page("config", self.ws)
            boxes[name].value = value
            app.on_checkbox_changed(SimpleNamespace(checkbox=boxes[name], value=value))
            self.assertEqual(app.answers["graphics.windows"], [], name)
        setup_lib.write_settings(self.ws, {"windows.enabled": True})
        app, boxes = setup_page("config", self.ws)
        boxes["#set-3d"].value = True
        app.on_checkbox_changed(SimpleNamespace(checkbox=boxes["#set-3d"], value=True))
        self.assertEqual(app.answers["graphics.windows"], ["dxmt"], "asked now, with DXMT ticked")

    def page(self, system="windows", three_d="none"):
        app, boxes = setup_page("vm", self.ws)
        app.selected_kind = "iso"
        for name, value in (("system", system), ("3d", three_d), ("net", True), ("driver-iso", ""), ("name", "linux"), ("disk-size", "20G")):
            boxes[f"#vm-{name}"] = SimpleNamespace(id=f"vm-{name}", value=value, display=None)

        def pick(box, value):
            boxes[box].value = value
            app.on_select_changed(SimpleNamespace(select=boxes[box], value=value))
        return app, boxes, pick

    def test_the_vm_page_says_which_drivers_are_missing(self):
        setup_lib.write_settings(self.ws, self.settings())
        app, boxes, pick = self.page()
        app._sync_visibility()
        self.assertFalse(boxes["#no-network"].display)
        self.iso.unlink()
        app._sync_visibility()
        self.assertTrue(boxes["#no-network"].display)
        self.assertIn(f"no network: {self.iso}: no such file", boxes["#no-network"].update.call_args[0][0])
        boxes["#vm-driver-iso"].value = "/some.iso"
        app.on_input_changed(SimpleNamespace(input=SimpleNamespace(id="vm-driver-iso"), value="/some.iso"))
        self.assertFalse(boxes["#no-network"].display)

    def test_a_windows_7_vm_gets_what_it_needs_to_start_and_direct3d(self):
        setup_lib.write_settings(self.ws, self.settings())
        for made in ("renderer/neptune/dxmt", "windows"):
            (self.ws / "lib" / made).mkdir(parents=True)
        (self.ws / "lib/windows/natemu-neptune.iso").write_text("disc")
        disk = self.file("old.raw", b"disk")
        rc, printed, err = self.run_tool("vm", "disk", "d", "--disk", str(disk), "--os", "windows7")
        self.assertEqual(rc, 0, err)
        import tomllib
        existing = tomllib.loads((self.ws / "vms/d/vm.toml").read_text())
        _, installed, out = self.vm("i", "--os", "windows7")
        self.assertEqual((self.ws / "vms/i/disk.raw").stat().st_size, 64 << 30)
        for cfg, ids, text in ((existing, ["drivers", "natemu3d", "root"], printed), (installed, ["iso", "drivers", "natemu3d", "root"], out)):
            self.assertEqual([d["id"] for d in cfg["disk"]], ids)
            self.assertEqual((cfg["disk"][-1]["bus"], cfg["boot"]["uefi"]["legacy_video"], cfg["machine"]["hyperv"]), ("sata", True, False))
            self.assertEqual(cfg["display"]["acceleration"], {"neptune": {"enabled": True, "backend": "dxmt"}})
            self.assertIn("install.cmd", text)
        self.assertNotIn("legacy_video", self.vm("w", "--os", "windows")[1]["boot"]["uefi"])

    def test_a_template_fills_in_the_fields_and_hides_none(self):
        setup_lib.write_settings(self.ws, self.settings())
        app, boxes, pick = self.page()
        shown = None
        for system, filled in (("windows", ("windows", "sata", "64G", True, False, str(self.iso), "dxmt")), ("windows7", ("windows7", "sata", "64G", False, True, str(self.iso), "dxmt")),
                               ("linux", ("linux", "virtio", "20G", True, False, "", "none"))):
            pick("#vm-system", system)
            self.assertEqual(tuple(boxes["#vm-" + n].value for n in ("name", "disk-bus", "disk-size", "hyperv", "legacy-video", "driver-iso", "3d")), filled)
            rows = {name: box.display for name, box in boxes.items() if name.startswith("#row-") and isinstance(box.display, bool)}
            self.assertEqual(rows, shown or rows, "the same rows for every template")
            shown = rows
        self.assertTrue(rows["#row-iso-media"])

    def test_the_vm_page_always_has_3d_and_says_what_the_workspace_lacks(self):
        off = {"graphics.enabled": False, "windows.enabled": False}
        for settings, chosen, text in ((self.settings(), "dxmt", "install.cmd"), (self.settings(), "moltenvk", "graphics.md"), (off, "none", ""),
                                       (off, "dxmt", "config graphics.windows=dxmt"), (off, "moltenvk", "config graphics.enabled=true")):
            for system in setup_lib.SYSTEMS:
                with self.subTest(system=system, chosen=chosen, text=text):
                    setup_lib.write_settings(self.ws, settings)
                    app, boxes, pick = self.page(system)
                    boxes["#vm-display"] = SimpleNamespace(id="vm-display", value="none")
                    pick("#vm-3d", chosen)
                    self.assertEqual(boxes["#vm-display"].value, "none" if chosen == "none" else "virtio-gpu", "3D needs this display")
                    self.assertEqual(boxes["#no-3d"].display, bool(text))
                    self.assertIn(text, app._no_3d())
                    pick("#vm-display", "bochs")
                    self.assertEqual(boxes["#vm-3d"].value, "none", "another display has no 3D")

    def test_linux_vms_stay_as_they_were(self):
        setup_lib.write_settings(self.ws, self.settings())
        _, cfg, _ = self.vm("l", "--3d")
        self.assertEqual([d["id"] for d in cfg["disk"]], ["iso", "root"])
        self.assertNotIn("bus", cfg["disk"][1])
        self.assertEqual((self.ws / "vms/l/disk.raw").stat().st_size, 20 << 30)
        self.assertEqual(cfg["display"]["acceleration"], {"venus": {"enabled": True}})

    def test_what_the_user_sets_wins_over_the_template(self):
        setup_lib.write_settings(self.ws, {**BOTH, "graphics.windows": ["dxmt"]})
        _, cfg, out = self.vm("a", "--os", "windows7", "--direct3d", "dxmt", "--hyperv", "--no-legacy-video", "--disk-bus", "virtio", "--driver-iso", "none")
        self.assertEqual(cfg["display"]["acceleration"]["neptune"]["backend"], "dxmt")
        self.assertNotIn("hyperv", cfg["machine"])
        self.assertNotIn("legacy_video", cfg["boot"]["uefi"])
        self.assertEqual(self.vm("b", "--direct3d", "dxmt", "--legacy-video")[1]["boot"]["uefi"]["legacy_video"], True)
        self.assertEqual(self.vm("c", "--os", "windows", "--3d")[1]["display"]["acceleration"], {"venus": {"enabled": True}})
        text, _, out = self.vm("d", "--os", "windows", "--direct3d", "d3dmetal")      # not chosen in this workspace: the VM waits for it
        self.assertIn(setup_lib.ROUTE_WAITS, text)
        self.assertIn("config graphics.windows=dxmt,d3dmetal", out)
        installer = str(self.file("installer.iso", b"iso"))
        for options, says in ((["--direct3d", "dxmt", "--display", "bochs"], "virtio-gpu"), (["--direct3d", "dxmt", "--3d"], "one kind of 3D")):
            rc, _, err = self.run_tool("vm", "iso", "x", "--iso", installer, "--disk-format", "raw", *options)
            self.assertEqual((rc, says in err, (self.ws / "vms/x").exists()), (1, True, False), (options, err))

if __name__ == "__main__":
    unittest.main()
