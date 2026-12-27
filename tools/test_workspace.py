"""Unit tests for tools/setup_lib.py, tools/workspace, its old name tools/natemu-setup, and tools/natemu_run.py."""
from __future__ import annotations

import importlib.machinery
import argparse
import contextlib
import importlib.util
import io
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import MagicMock, patch

import check_setup
import natemu_run
import setup_lib


def _load_script(name):
    path = setup_lib.REPO / "tools" / name
    loader = importlib.machinery.SourceFileLoader(name.replace("-", "_") + "_cli", str(path))
    spec = importlib.util.spec_from_loader(loader.name, loader)
    mod = importlib.util.module_from_spec(spec)
    loader.exec_module(mod)
    return mod


workspace, natemu_setup = _load_script("workspace"), _load_script("natemu-setup")


def setup_page(mode, folder):
    """The guided page's own code for this workspace, and its fields by name, with stand-ins for textual, which the test framework does not have."""
    class App:
        def prevent(self, *_):
            return contextlib.nullcontext()

    stubs = {name: MagicMock() for name in ("rich", "rich.text", "textual", "textual.app", "textual.containers", "textual.widgets")}
    stubs["textual.app"].App = App
    stubs["textual"].widgets.Checkbox = type("Checkbox", (), {"Changed": None})     # the page makes its own kind of these two
    stubs["textual.containers"].VerticalScroll = type("VerticalScroll", (), {})
    with patch.dict(sys.modules, stubs):
        import setup_ui
    sys.modules.pop("setup_ui", None)
    with patch.object(setup_lib, "check", return_value=check_setup.CheckResult()):
        app = setup_ui.SetupApp(mode, Path(folder), Path(folder) / "result")
    app._syncing, app.OFFERED, boxes = False, setup_ui.OFFERED, {}
    app.query_one = lambda name, *_: boxes.setdefault(name, MagicMock())
    ticks = {"set-3d": app.settings["graphics.enabled"], "set-windows": app.settings["windows.enabled"], "set-risk": False,
             **{f"route-{name}": name in app._routes_for(app.settings) for name in app.OFFERED}}
    for name, value in ticks.items():
        boxes["#" + name] = SimpleNamespace(id=name, value=value)
    for key in setup_ui.FILES:
        boxes["#" + key.replace(".", "-")] = SimpleNamespace(value=app.settings[key])
    boxes["#vm-display"] = SimpleNamespace(value="virtio-gpu")
    return app, boxes


class SetupLibTests(unittest.TestCase):
    def test_toml_roundtrip_preserves_existing_keys_without_duplicate_headers(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            cfg_path = setup_lib.repo_config_path(repo)
            cfg_path.parent.mkdir(parents=True)
            cfg_path.write_text(
                '[build]\nbuilder = "ssh:ubuntu@x86-box"\n\n[bench]\nbuilder = "local"\n',
                encoding="utf-8",
            )
            ws = repo / "ws"
            ws.mkdir()
            setup_lib.save_workspace(repo, ws)

            written = cfg_path.read_text(encoding="utf-8")
            self.assertEqual(written.count("[build]"), 1, written)
            parsed = setup_lib.load_toml(written)
            self.assertEqual(parsed["build"]["builder"], "ssh:ubuntu@x86-box")
            self.assertEqual(parsed["build"]["workspace"], str(ws))
            self.assertEqual(parsed["bench"]["builder"], "local")
            self.assertEqual(setup_lib.read_saved_workspace(repo), ws)

    def test_python39_fallback_toml_parser_handles_nested_and_lists(self):
        text = (
            "# comment\n"
            "[build]\n"
            'builder = "ssh:u@h" # trailing\n'
            "jobs = 4\n"
            "[display]\n"
            'device = "bochs"\n'
            "[control]\n"
            'socket = "vm.sock"\n'
        )
        with patch.object(setup_lib.sys, "version_info", (3, 9, 6, "final", 0)):
            parsed = setup_lib.load_toml(text)
        self.assertEqual(parsed["build"]["builder"], "ssh:u@h")
        self.assertEqual(parsed["build"]["jobs"], 4)
        self.assertEqual(parsed["display"]["device"], "bochs")
        self.assertEqual(parsed["control"]["socket"], "vm.sock")

    def test_toml_reader_of_old_pythons_agrees_with_tomllib_or_refuses(self):
        import tomllib
        value = {"files": {"iso": "/Käse/日本 😀/a, b # c = \"d\" \\ e", "list": ["dxmt, x", "ö", "[z]"], "none": [], "on": True, "n": -4}}
        written = "[files]\n" + "".join(f"{k} = {setup_lib.format_toml_value(v)}\n" for k, v in value["files"].items())
        dotted = "a.b = 1\na.c.d = 2\n[e.f]\ng = 3\n[e]\nh . i = 4\n"
        escaped = 'a = "\\u00e9 \\U0001F600\\t" # c\nb = [ \'C:\\x, y\', "z" , ]\n[c.d]\ne = 1\n'
        with patch.object(setup_lib.sys, "version_info", (3, 9, 6, "final", 0)):
            for text in (written, escaped, dotted, "graphics.enabled = true\n[workspace]\nversion = 1\n"):
                self.assertEqual(setup_lib.load_toml(text), tomllib.loads(text))
            for text in ("a = 1.5", "a = [1,", 'a = ["x]', "a = { b = 1 }", 'a = "x" y', "[[nic]]", 'a = "\\q"', "a = [[1, 2], [3]]", "word",
                         '"a b" = 1', "'a' = 1", '["a"]', "a..b = 1", "= 1"):
                with self.assertRaisesRegex(ValueError, "line 1"):
                    setup_lib.load_toml(text)
            for text in ("a = 1\na = 2", "a = 1\na.b = 2", "a = 1\n[a]", "[a]\n[a]", "a.b = 1\n[a]", "[a.b]\n[a]\nb.c = 1"):
                with self.assertRaises(ValueError):
                    tomllib.loads(text)
                with self.assertRaisesRegex(ValueError, "line [23]"):
                    setup_lib.load_toml(text)
        self.assertEqual(tomllib.loads(written), value)
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / "workspace.toml").write_text("[graphics\n")
            with self.assertRaisesRegex(setup_lib.SetupError, "workspace.toml: "):
                setup_lib.read_settings(Path(tmp))

    def test_a_change_leaves_the_rest_of_the_file_as_it_is(self):
        import tomllib
        with tempfile.TemporaryDirectory() as tmp:
            path, change = Path(tmp) / "workspace.toml", {"graphics.enabled": True}
            for before, after in (
                ("", "[graphics]\nenabled = true\n"),
                ("# keep\n\n[workspace]\nversion = 1", "# keep\n\n[workspace]\nversion = 1\n\n[graphics]\nenabled = true\n"),
                ("[ graphics ] # a = b\nenabled=false   # why\n# end\n", "[ graphics ] # a = b\nenabled = true   # why\n# end\n"),
                ("[graphics]\nother = 'x'\n\n# of z\n[z]\nenabled = 1\n", "[graphics]\nother = 'x'\nenabled = true\n\n# of z\n[z]\nenabled = 1\n"),
                ("graphics.enabled = false\n[z]\ngraphics.enabled = 1\n", "graphics.enabled = true\n[z]\ngraphics.enabled = 1\n"),
            ):
                path.write_text(before)
                for version in ((3, 9, 6), sys.version_info):
                    with patch.object(setup_lib.sys, "version_info", version):
                        self.assertEqual(setup_lib.edited_toml(path, change), after)
                tomllib.loads(after)
            path.write_text('[notes]\nx = 1.5\n"a b" = [\n  1,\n]\n[workspace]\nrepo = "r"\n')
            setup_lib.write_workspace_manifest(Path(tmp), profile="release", commit="c")
            self.assertEqual(path.read_text(), '[notes]\nx = 1.5\n"a b" = [\n  1,\n]\n[workspace]\nversion = 1\n\n[build]\nprofile = "release"\ncommit = "c"\n')
            for unsafe in ("graphics = { enabled = false }\n", '["graphics"]\nenabled = false\n', "graphics.x = 1\n", 'a = """\n[graphics]\n"""\n'):
                path.write_text(unsafe)
                with self.assertRaisesRegex(setup_lib.SetupError, "cannot change graphics.enabled"):
                    setup_lib.write_settings(Path(tmp), change)
                self.assertEqual(path.read_text(), unsafe)
            path.write_text("build = { profile = 'x' }\n")
            with patch.object(setup_lib, "check") as check, self.assertRaisesRegex(setup_lib.SetupError, "cannot change"):
                setup_lib.build(Path(tmp), Path(tmp))
            check.assert_not_called()

    def test_settings_are_kept_shown_and_guessed_for_an_old_workspace(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo, ws = Path(tmp).resolve() / "repo", Path(tmp).resolve() / "ws"
            repo.mkdir()

            def run(*argv):
                out, err = io.StringIO(), io.StringIO()
                with patch.object(setup_lib, "REPO", repo), contextlib.redirect_stdout(out), contextlib.redirect_stderr(err), \
                     patch.object(workspace, "_ask", return_value=None):
                    return workspace.main(list(argv)), out.getvalue(), err.getvalue()

            for argv in (["config", "--show"], ["path"], ["vm", "template"]):
                self.assertEqual((run(*argv)[0], "tools/workspace init" in run(*argv)[2]), (1, True), argv)
            setup_lib.init_workspace(repo, ws)
            self.assertIn("graphics.enabled = false     # 3D", run("config", "--show")[1])
            (ws / "lib/renderer").mkdir()
            self.assertIn("graphics.enabled = true     # 3D", run("config", "--show")[1])
            rc, out, _ = run("config", "graphics.enabled=false")
            self.assertEqual((rc, "tools/workspace build\n" in out), (0, True), out)
            setup_lib.write_workspace_manifest(ws, profile="release", commit="c")
            self.assertEqual(setup_lib.read_settings(ws), {**{k: v for k, (v, _) in setup_lib.SETTINGS.items()}, "graphics.enabled": False})
            for bad in ("graphics.enabled", "graphics.enabled=yes", "graphics.x=true"):
                self.assertEqual(run("config", bad)[0], 1, bad)
            self.assertEqual(run("config")[0], 1, "the questions need a terminal")

            typo = Path(tmp).resolve() / "typo"
            with patch.object(setup_lib, "build") as build, patch.object(setup_lib, "update_and_reexec") as update, \
                 patch.object(setup_lib, "check", return_value=check_setup.CheckResult()) as check:
                for argv in (["build"], ["vm", "template"], ["check"], ["update"], ["config", "--show"]):
                    rc, _, err = run("--path", str(typo), *argv)
                    self.assertEqual((rc, "is not a workspace" in err, typo.exists()), (1, True, False), argv)
                for called in (build, update, check):
                    called.assert_not_called()
                with patch.object(setup_lib, "read_saved_workspace", return_value=typo / "a b"):
                    rc, out, _ = run("check")
                self.assertEqual(rc, 0, "the list for natemu alone")
                self.assertIn(f"tools/workspace init '{typo}/a b'", out)
                self.assertIn("natemu alone", out)
                self.assertIsNone(check.call_args[0][1])
                with self.assertRaises(SystemExit):
                    run("--path", "w", "init", "d")

            other = Path(tmp).resolve() / "other one"
            self.assertEqual(run("path", str(other))[0], 1, "only an existing workspace")
            setup_lib.init_workspace(Path(tmp) / "elsewhere", other)
            self.assertEqual(run("--path", str(other), "path")[1], f"{other}\n")
            self.assertEqual(run("path")[1], f"{ws}\n", "--path is for one command")
            self.assertIn(f"tools/workspace --path '{other}' build", run("--path", str(other), "config", "graphics.enabled=true")[1])
            self.assertEqual((run("path", str(other))[1], run("path")[1]), (f"{other}\n", f"{other}\n"))
            (other / "workspace.toml").write_text('[graphics]\nenabled = "yes"\n')
            self.assertIn("true or false", run("config", "--show")[2])

    def test_workspace_manifest_has_no_repo_key(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "repo"
            repo.mkdir()
            ws = setup_lib.init_workspace(repo, Path(tmp) / "ws")
            for sub in setup_lib.WORKSPACE_SUBDIRS:
                self.assertTrue((ws / sub).is_dir())
            setup_lib.write_workspace_manifest(ws, profile="release", commit="deadbeef")
            manifest = setup_lib.load_toml((ws / "workspace.toml").read_text(encoding="utf-8"))
            self.assertEqual(manifest["workspace"]["version"], 1)
            self.assertNotIn("repo", manifest["workspace"])
            self.assertEqual(manifest["build"]["profile"], "release")
            self.assertEqual(manifest["build"]["commit"], "deadbeef")

    def test_resolve_workspace_precedence_and_deleted_saved_error(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "repo"
            repo.mkdir()
            ws_saved = Path(tmp) / "saved-ws"
            ws_cli = Path(tmp) / "cli-ws"
            ws_saved.mkdir()
            ws_cli.mkdir()

            ws, _ = setup_lib.resolve_workspace(repo, None, allow_repo_fallback=True)
            self.assertEqual(ws, (repo / "build").resolve())
            with self.assertRaisesRegex(setup_lib.SetupError, "No workspace configured"):
                setup_lib.resolve_workspace(repo, None, allow_repo_fallback=False)

            setup_lib.save_workspace(repo, ws_saved)
            ws, note = setup_lib.resolve_workspace(repo, None)
            self.assertEqual(ws, ws_saved.resolve())
            self.assertIn(".natemu/config.toml", note)

            ws, note = setup_lib.resolve_workspace(repo, str(ws_cli))
            self.assertEqual(ws, ws_cli.resolve())
            self.assertIn("--path", note)

            ws_saved.rmdir()
            with self.assertRaisesRegex(setup_lib.SetupError, "is not there"):
                setup_lib.resolve_workspace(repo, None)

    def test_parse_size_and_vm_name(self):
        self.assertEqual(setup_lib.parse_size("4G"), 4 * 1024 ** 3)
        self.assertEqual(setup_lib.parse_size("512m"), 512 * 1024 ** 2)
        self.assertEqual(setup_lib.parse_size("16GiB"), 16 * 1024 ** 3)
        self.assertEqual(setup_lib.parse_size("4096"), 4096)
        for bad in ("0G", "-4G", "abc", "", "1.5G"):
            with self.assertRaises(setup_lib.SetupError):
                setup_lib.parse_size(bad)

        self.assertEqual(setup_lib.validate_vm_name("debian-13"), "debian-13")
        for bad in ("", "../x", "a/b", ".hidden"):
            with self.assertRaises(setup_lib.SetupError):
                setup_lib.validate_vm_name(bad)

        self.assertEqual(setup_lib.normalize_disk_bus("virtio-pci", uefi=True), "virtio")
        self.assertEqual(setup_lib.normalize_disk_bus("virtio-mmio", uefi=False), "mmio")
        self.assertEqual(setup_lib.normalize_disk_bus("sata", uefi=True), "sata")
        with self.assertRaisesRegex(setup_lib.SetupError, "UEFI"):
            setup_lib.normalize_disk_bus("mmio", uefi=True)
        self.assertEqual(setup_lib.parse_forwards(["2222:22, tcp:8080:80", "2223"]), ["2222:22", "tcp:8080:80", "2223:22"])
        with self.assertRaises(setup_lib.SetupError):
            setup_lib.parse_forwards(["bad-port"])

    def test_create_qcow2_image_uses_qemu_img_and_errors_cleanly_when_missing(self):
        with tempfile.TemporaryDirectory() as tmp:
            img = Path(tmp) / "disk.qcow2"
            with patch.object(setup_lib, "find_qemu_img", return_value=None):
                with self.assertRaisesRegex(setup_lib.SetupError, "qemu-img"):
                    setup_lib.create_qcow2_image(img, 1024 * 1024)
            with self.assertRaisesRegex(setup_lib.SetupError, "512"):
                setup_lib.create_qcow2_image(img, 500)

            real_qemu_img = setup_lib.find_qemu_img()
            if real_qemu_img:
                setup_lib.create_qcow2_image(img, 64 * 1024 * 1024)
                self.assertTrue(img.is_file())
                self.assertLess(img.stat().st_size, 1024 * 1024)  # thin-provisioned
                chk = subprocess.run([real_qemu_img, "check", "-q", str(img)], capture_output=True, text=True)
                self.assertEqual(chk.returncode, 0, chk.stderr)

    def test_find_and_stage_ovmf_precedence_and_guards(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            ws = root / "ws"
            res = ws / "resources"
            res.mkdir(parents=True)
            cache = root / "testkit-cache"
            qemu_share = root / "qemu-share"
            qemu_share.mkdir()
            (qemu_share / "firmware").mkdir()
            for name, features in (("secure", ["secure-boot"]), ("plain", [])):     # QEMU's own list, whatever its files are called
                (qemu_share / f"{name}-code").write_bytes(b"\0" * ((4 << 20) - setup_lib.EMPTY_VARS_SIZE))
                (qemu_share / "firmware" / f"{'50' if features else '60'}-{name}.json").write_text(json.dumps({
                    "interface-types": ["uefi"], "targets": [{"architecture": "x86_64"}], "features": features,
                    "mapping": {"executable": {"filename": str(qemu_share / f"{name}-code")}, "nvram-template": {"filename": str(qemu_share / "vars")}}}))

            # 1. Fallback to QEMU pair when nothing else exists.
            with patch.dict(os.environ, {"NATEMU_TEST_CACHE": str(cache)}), \
                 patch.object(setup_lib, "_qemu_share_dirs", return_value=[qemu_share]):
                found = setup_lib.find_ovmf(ws)
                self.assertEqual(found["kind"], "pair")
                self.assertIn("42x", found["note"])
                self.assertEqual((found["code"].name, found["vars"]), ("plain-code", None))
                other = root / "other"
                staged = setup_lib.stage_ovmf(other, found, other / "vms" / "v")     # the variables file QEMU names is missing: an empty one
                self.assertEqual(hashlib.sha256((other / "vms" / "v" / staged["vars"]).resolve().read_bytes()).hexdigest(), setup_lib.OVMF_VARS_SHA256)
                (qemu_share / "vars").write_bytes(b"qvars")
                self.assertEqual(setup_lib.find_ovmf(ws)["vars"].read_bytes(), b"qvars")

            # 2. Testkit ovmf-24mhz beats QEMU pair, and read-only 0444 copies as 0644.
            d1 = cache / "derived" / "abc"
            d1.mkdir(parents=True)
            (d1 / "provenance.json").write_text(json.dumps({"name": "ovmf-24mhz"}))
            ovmf_cached = d1 / "OVMF.fd"
            ovmf_cached.write_bytes(b"ovmf24")
            os.chmod(ovmf_cached, 0o444)
            with patch.dict(os.environ, {"NATEMU_TEST_CACHE": str(cache)}), \
                 patch.object(setup_lib, "_qemu_share_dirs", return_value=[qemu_share]):
                found = setup_lib.find_ovmf(ws)
                self.assertEqual(found["kind"], "image")
                self.assertEqual(found["image"], ovmf_cached.resolve())
                staged = setup_lib.stage_ovmf(ws, found, ws / "vms" / "v")
                self.assertEqual(staged["image"], "../../resources/OVMF.fd")
                self.assertEqual((res / "OVMF.fd").stat().st_mode & 0o777, 0o644)

            # 3. Staging resources/OVMF.fd again avoids SameFileError.
            found_ws = setup_lib.find_ovmf(ws)
            self.assertEqual(found_ws["image"], (res / "OVMF.fd").resolve())
            staged_again = setup_lib.stage_ovmf(ws, found_ws, ws / "vms" / "v")
            self.assertEqual(staged_again["image"], "../../resources/OVMF.fd")

            # 4. The user's own pair goes to the VM's folder; the others' firmware stays.
            mine = [root / "my,code.fd", root / "my vars.fd"]
            for path in mine:
                path.write_bytes(path.name.encode())
            staged = setup_lib.stage_ovmf(ws, setup_lib.find_ovmf(ws, [str(p) for p in mine]), ws / "vms" / "v")
            self.assertEqual([(ws / "vms" / "v" / staged[k]).read_bytes() for k in ("code", "vars")], [b"my,code.fd", b"my vars.fd"])
            self.assertEqual((res / "OVMF.fd").read_bytes(), b"ovmf24")

            # 5. Secure Boot OVMF rejected.
            sec = root / "edk2-x86_64-secure-code.fd"
            sec.write_bytes(b"sec")
            with self.assertRaisesRegex(setup_lib.SetupError, "Secure Boot"):
                setup_lib.find_ovmf(ws, str(sec))

    def test_create_debian_vm_clone_truncate_fallback_and_toml(self):
        with tempfile.TemporaryDirectory() as tmp:
            ws = Path(tmp) / "ws"
            (ws / "resources").mkdir(parents=True)
            (ws / "vms").mkdir(parents=True)
            base = ws / "resources" / setup_lib.DEBIAN_BASE_NAME
            base.write_bytes(b"\x00" * (4 * 1024 * 1024))

            def fake_extract(disk, outdir=None):
                d = Path(outdir or Path(disk).parent)
                (d / "vmlinuz").write_bytes(b"kern")
                (d / "initrd.img").write_bytes(b"initrd")
                return "root=PARTUUID=11111111-2222-3333-4444-555555555555"

            with patch.object(setup_lib.boot_files, "find_debugfs", return_value="/usr/bin/true"), \
                 patch.object(setup_lib.boot_files, "extract_boot_files", side_effect=fake_extract):
                # Reject shrink below base image size.
                with self.assertRaisesRegex(setup_lib.SetupError, "smaller than the Debian base image"):
                    setup_lib.create_debian_vm(ws, "too-small", disk_size="1M")

                # Normal create with growth + forced copy2 fallback.
                with patch.object(setup_lib.subprocess, "run",
                                  return_value=subprocess.CompletedProcess(["cp"], 1, "", "unsupported")):
                    vm_toml = setup_lib.create_debian_vm(ws, "deb1", ram="2G", vcpus=2, disk_size="8M", ssh_port=2222)

            vm_dir = vm_toml.parent
            self.assertEqual((vm_dir / "disk.raw").stat().st_size, 8 * 1024 * 1024)
            text = vm_toml.read_text(encoding="utf-8")
            self.assertNotIn("fexc", text)
            self.assertNotIn("systemd.set_credential", text)
            self.assertIn("stdin = true", text)
            self.assertIn('forward = ["2222:22"]', text)
            self.assertIn("root=PARTUUID=11111111-2222-3333-4444-555555555555 ro console=ttyS0 consoleblank=0", text)
            parsed = setup_lib.load_toml(text)
            self.assertEqual(parsed["machine"]["ram"], "2G")
            self.assertEqual(parsed["machine"]["vcpus"], 2)

    def test_create_debian_vm_mmio_sata_qcow2_desktop_options(self):
        with tempfile.TemporaryDirectory() as tmp:
            ws = Path(tmp) / "ws"
            (ws / "resources").mkdir(parents=True)
            (ws / "vms").mkdir(parents=True)
            base = ws / "resources" / setup_lib.DEBIAN_BASE_NAME
            base.write_bytes(b"\x00" * (4 * 1024 * 1024))

            def fake_extract(disk, outdir=None):
                d = Path(outdir or Path(disk).parent)
                (d / "vmlinuz").write_bytes(b"kern")
                (d / "initrd.img").write_bytes(b"initrd")
                return "root=PARTUUID=11111111-2222-3333-4444-555555555555"

            with patch.object(setup_lib.boot_files, "find_debugfs", return_value="/usr/bin/true"), \
                 patch.object(setup_lib.boot_files, "extract_boot_files", side_effect=fake_extract):
                # 1. MMIO + qcow2 overlay (grown above base size) + virtio-gpu + tablet + hda + accurate fp + multiple forwards
                with patch.object(setup_lib, "create_qcow2_image") as mock_deb_qcow:
                    toml_mmio = setup_lib.create_debian_vm(
                        ws, "deb-mmio",
                        disk_size="16M",
                        disk_bus="mmio",
                        disk_format="qcow2",
                        display="virtio-gpu",
                        forwards=["2222:22", "8080:80"],
                        fp="accurate",
                        snapshot=True,
                    )
                mock_deb_qcow.assert_called_once()
                txt = toml_mmio.read_text(encoding="utf-8")
                self.assertIn('transport = { disk = "mmio", nic = "mmio", rng = "mmio" }', txt)
                self.assertIn("tablet = true", txt)
                self.assertIn('fp = "accurate"', txt)
                self.assertIn("console=tty0 console=ttyS0", txt)
                self.assertIn('path = "disk.qcow2"', txt)
                self.assertIn(f'backing = "../../resources/{setup_lib.DEBIAN_BASE_NAME}"', txt)
                self.assertIn("snapshot = true", txt)
                self.assertIn('forward = ["2222:22", "8080:80"]', txt)
                self.assertIn('device = "virtio-gpu"', txt)
                self.assertIn('[audio]\ndevice = "hda"', txt)
                self.assertIn('[control]\nsocket = "vm.sock"', txt)
                self.assertFalse((toml_mmio.parent / "disk.raw").exists())

                # 2. SATA + Bochs display with viewer disabled + no network
                toml_sata = setup_lib.create_debian_vm(
                    ws, "deb-sata",
                    disk_size="8M",
                    disk_bus="sata",
                    display="bochs",
                    tablet=False,
                    audio="none",
                    control_socket=False,
                    net=False,
                    hyperv=False,
                )
                txt2 = toml_sata.read_text(encoding="utf-8")
                self.assertIn('bus = "sata"', txt2)
                self.assertIn('device = "bochs"', txt2)
                self.assertIn("hyperv = false", txt2)
                self.assertNotIn("hyperv = false", txt)
                self.assertNotIn("tablet = true", txt2)
                self.assertNotIn("[audio]", txt2)
                self.assertNotIn("[control]", txt2)
                self.assertNotIn("[[nic]]", txt2)

    def test_create_iso_vm_and_sun_path_and_template(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            ws = root / "ws"
            (ws / "resources").mkdir(parents=True)
            (ws / "vms").mkdir(parents=True)
            (ws / "resources" / "OVMF.fd").write_bytes(b"ovmf")
            iso = root / "installer.iso"
            iso.write_bytes(b"iso")
            drv = root / "virtio-win.iso"
            drv.write_bytes(b"drv")

            # Raw + Bochs + virtio disk ISO media
            vm_toml = setup_lib.create_iso_vm(
                ws, "fed", str(iso),
                disk_size="12M",
                disk_format="raw",
                iso_media="disk",
                display="bochs",
            )
            self.assertEqual((vm_toml.parent / "disk.raw").stat().st_size, 12 * 1024 * 1024)
            text = vm_toml.read_text(encoding="utf-8")
            self.assertIn('image = "../../resources/OVMF.fd"', text)
            self.assertIn('nvram = "nvram.bin"', text)
            self.assertIn('device = "bochs"', text)
            self.assertIn("tablet = true", text)
            self.assertIn('[audio]\ndevice = "hda"', text)
            self.assertIn('socket = "vm.sock"', text)
            self.assertIn("readonly = true", text)
            self.assertNotIn('media = "cdrom"', text)

            # Windows-style: qcow2 + SATA root + CD-ROM + driver ISO + virtio-gpu + optional viewer off
            with patch.object(setup_lib, "find_qemu_img", return_value="/usr/bin/qemu-img"), \
                 patch.object(setup_lib, "create_qcow2_image") as mock_qcow:
                win_toml = setup_lib.create_iso_vm(
                    ws, "win10", str(iso),
                    disk_size="40G",
                    disk_bus="sata",
                    disk_format="qcow2",
                    iso_media="cdrom",
                    driver_iso=str(drv),
                    display="virtio-gpu",
                    control_socket=False,
                )
            mock_qcow.assert_called_once()
            wtxt = win_toml.read_text(encoding="utf-8")
            self.assertIn('media = "cdrom"', wtxt)
            self.assertIn('id = "drivers"', wtxt)
            self.assertIn('bus = "sata"', wtxt)
            self.assertIn('path = "disk.qcow2"', wtxt)
            self.assertIn('device = "virtio-gpu"', wtxt)
            self.assertNotIn("[control]", wtxt)

            # UEFI rejects mmio
            with self.assertRaisesRegex(setup_lib.SetupError, "UEFI"):
                setup_lib.create_iso_vm(ws, "badbus", str(iso), disk_bus="mmio", disk_format="raw")

            with self.assertRaisesRegex(setup_lib.SetupError, "already exists"):
                setup_lib.create_iso_vm(ws, "fed", str(iso), disk_format="raw")

            long_ws = root / ("very-long-workspace-segment-" * 4)
            (long_ws / "resources").mkdir(parents=True)
            (long_ws / "vms").mkdir(parents=True)
            (long_ws / "resources" / "OVMF.fd").write_bytes(b"ovmf")
            with self.assertRaisesRegex(setup_lib.SetupError, "103"):
                setup_lib.create_iso_vm(long_ws, "myvm", str(iso), disk_format="raw", display=True)

            # Existing disk VM (use / overlay / copy)
            existing = root / "existing.qcow2"
            existing.write_bytes(b"QFI\xfb" + b"\x00" * 1024)
            d_use = setup_lib.create_disk_vm(ws, "imp-use", str(existing), disk_bus="sata", snapshot=True)
            self.assertIn(f'path = "{existing.resolve()}"', d_use.read_text(encoding="utf-8"))
            self.assertIn("snapshot = true", d_use.read_text(encoding="utf-8"))
            d_ov = setup_lib.create_disk_vm(ws, "imp-ov", str(existing), disk_mode="overlay", driver_iso=str(drv))
            ov_txt = d_ov.read_text(encoding="utf-8")
            self.assertIn('path = "disk.qcow2"', ov_txt)
            self.assertIn(f'backing = "{existing.resolve()}"', ov_txt)
            self.assertIn('id = "drivers"', ov_txt)
            d_cp = setup_lib.create_disk_vm(ws, "imp-cp", str(existing), disk_mode="copy", display="none")
            self.assertTrue((d_cp.parent / "disk.qcow2").is_file())
            self.assertNotIn("[display]", d_cp.read_text(encoding="utf-8"))

            tpl = setup_lib.create_template_vm(ws, "tpl")
            self.assertTrue(tpl.is_file())
            tpl_txt = tpl.read_text(encoding="utf-8")
            self.assertNotIn("\n[engine]\n", tpl_txt)
            self.assertIn('device = "virtio-gpu"', tpl_txt)
            self.assertIn('device = "hda"', tpl_txt)
            self.assertIn('media = "cdrom"', tpl_txt)
            self.assertIn('bus = "sata"', tpl_txt)

    @unittest.skipUnless(setup_lib.find_qemu_img(), "needs qemu-img")
    def test_a_copied_disk_can_be_compressed(self):
        with tempfile.TemporaryDirectory() as tmp:
            ws = setup_lib.init_workspace(Path(tmp) / "repo", Path(tmp) / "ws")
            src = Path(tmp) / "src.raw"
            src.write_bytes(b"natemu " * 600000 + bytes(8 << 20))
            os.truncate(src, 16 << 20)
            make = lambda name, **kw: setup_lib.create_disk_vm(ws, name, str(src), display="none", **kw)
            with patch.object(setup_lib, "find_ovmf", return_value={}), patch.object(setup_lib, "stage_ovmf", return_value={"kind": "image", "image": "f"}):
                for kind in ("zstd", "zlib"):
                    disk = make(kind, disk_mode="copy", compress=kind).parent / "disk.qcow2"
                    info = json.loads(subprocess.check_output(["qemu-img", "info", "--output=json", str(disk)]))
                    self.assertEqual((info["format"], info["format-specific"]["data"]["compression-type"]), ("qcow2", kind))
                    self.assertLess(disk.stat().st_size, 2 << 20)
                    subprocess.run(["qemu-img", "compare", "-q", str(src), str(disk)], check=True)
                    self.assertIn('path = "disk.qcow2"', (ws / "vms" / kind / "vm.toml").read_text())
                for options in ({"compress": "zstd"}, {"disk_mode": "copy", "compress": "lz4"}):
                    with self.assertRaises(setup_lib.SetupError):
                        make("bad", **options)
                with patch.object(setup_lib, "_run", side_effect=KeyboardInterrupt), self.assertRaises(KeyboardInterrupt):
                    make("cut", disk_mode="copy", compress="zstd")
                self.assertFalse((ws / "vms/cut/disk.qcow2").exists() or (ws / "vms/bad").exists())

    def test_update_runs_the_tool_by_the_name_the_revision_has(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            (repo / "tools").mkdir()
            with patch.object(setup_lib, "_git_output", return_value=""), patch.object(setup_lib, "_run"), \
                 patch.object(setup_lib.os, "execv") as execv:
                with self.assertRaisesRegex(setup_lib.SetupError, "has no tools/workspace"):
                    setup_lib.update_and_reexec(repo, rev="r")
                for name, option in (("natemu-setup", "--workspace"), ("workspace", "--path")):
                    (repo / "tools" / name).write_text("")
                    setup_lib.update_and_reexec(repo, rev="r", workspace="w", debug=True)
                    self.assertEqual(execv.call_args[0][1][1:], [str(repo / "tools" / name), option, "w", "build", "--debug"])

    def test_check_lists_what_the_settings_need_and_the_whole_framework_list(self):
        import tomllib
        with tempfile.TemporaryDirectory() as tmp:
            repo, ws = Path(tmp) / "repo", Path(tmp) / "ws"
            (ws / "lib").mkdir(parents=True)
            container = lambda graphics, **kw: [i.group for i in setup_lib.check(repo, ws, {} if graphics is None else {"graphics.enabled": graphics}, **kw).items
                                                if "container" in i.label]
            pair = {"kind": "pair", "code": Path("c"), "vars": Path("v"), "note": "slow"}
            with patch.dict(os.environ, {"NATEMU_TEST_CACHE": tmp}), patch.object(check_setup, "macos_version", return_value="26.1"), \
                 patch.object(setup_lib, "find_ovmf", return_value=pair), patch.object(check_setup, "query", return_value=("", None)):
                os.environ.pop("NATEMU_CONTAINER_BUILDER", None)
                self.assertEqual([container(False), container(True), container(False, tests=True), container(True, tests=True)],
                                 [[], ["graphics"], ["tests"], ["graphics"]])
                self.assertEqual(container(None), [], "3D is off in the settings")
                (ws / "lib/renderer").mkdir()
                self.assertEqual(container(None), ["graphics"], "3D is on in the settings")
                firmware = next(i for i in setup_lib.check(repo, ws).items if i.label == "UEFI firmware")
                self.assertTrue(firmware.ok and firmware.warn and "42 times" in firmware.detail)
                self.assertIn("  [!] UEFI firmware", check_setup.text(firmware.lines()))
                with patch.object(check_setup, "macos_version", return_value="15.7"):
                    self.assertEqual([container(True), container(True, tests=True)], [[], ["tests"]])
                (Path(tmp) / "config.toml").write_text('[build]\nbuilder = "ssh:u@h"\n')
                there = next(i for i in setup_lib.check(repo, ws).items if "container" in i.label)
                self.assertTrue(there.ok and there.detail.startswith("not needed"), "another machine does the Linux steps")
                (Path(tmp) / "config.toml").unlink()
                labels = " ".join(i.label for i in setup_lib.check(repo, ws, tests=True).items)
                (Path(tmp) / "config.toml").write_text("")
                for_3d = " ".join(i.label for i in setup_lib.check(repo, ws).items)
        names = {"xcode": "clang", "rust": "cargo", "pkgconf": "pkg-config"}
        for tool, decl in tomllib.loads((setup_lib.REPO / "tests/resources.toml").read_text())["tool"].items():
            self.assertIn(names.get(tool, tool), labels, "a tool of tests/resources.toml")
            if "renderer" in decl.get("used_by", []):
                self.assertIn(names.get(tool, tool), for_3d, "a tool the renderer is built with")

    def test_update_guards_dirty_tree_and_detached_head(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            with patch.object(setup_lib, "_git_output", return_value=" M README.md"):
                with self.assertRaisesRegex(setup_lib.SetupError, "uncommitted changes"):
                    setup_lib.update_and_reexec(repo)
            with patch.object(setup_lib, "_git_output", return_value=""), \
                 patch.object(setup_lib.subprocess, "run",
                              return_value=subprocess.CompletedProcess(["git"], 1, "", "")):
                with self.assertRaisesRegex(setup_lib.SetupError, "detached"):
                    setup_lib.update_and_reexec(repo)

    def test_natemu_run_parsing_and_viewer_socket(self):
        with tempfile.TemporaryDirectory() as tmp:
            ws = Path(tmp) / "ws"
            vm_a = ws / "vms" / "alpha"
            vm_b = ws / "vms" / "beta"
            vm_a.mkdir(parents=True)
            vm_b.mkdir(parents=True)
            (vm_a / "vm.toml").write_text('[display]\ndevice = "bochs"\n[control]\nsocket = "vm.sock"\n')
            (vm_b / "vm.toml").write_text('[boot.kernel]\nimage = "vmlinuz"\n')

            self.assertEqual(natemu_run.list_vms(ws), ["alpha", "beta"])
            self.assertEqual(natemu_run.resolve_vm_config(ws, "alpha"), vm_a / "vm.toml")
            self.assertEqual(natemu_run.viewer_socket_from_config(vm_a / "vm.toml"), vm_a / "vm.sock")
            self.assertIsNone(natemu_run.viewer_socket_from_config(vm_b / "vm.toml"))

            args, extra = natemu_run.parse_args(["alpha", "--no-viewer", "--", "--set", "machine.ram=8G"])
            self.assertEqual(args.vm, "alpha")
            self.assertTrue(args.no_viewer)
            self.assertEqual(extra, ["--set", "machine.ram=8G"])

    def test_natemu_run_passes_the_workspaces_files_unless_named(self):
        with tempfile.TemporaryDirectory() as tmp:
            ws = Path(tmp)
            (ws / "lib").mkdir()
            for f in ("fexc", "natemu-runtime"):
                (ws / "lib" / f).write_text("")

            def passed(cfg, *extra):
                args = natemu_run.engine_args(ws, cfg, list(extra))
                self.assertEqual(set(args[::2]) - {"--set"}, set())
                return [a.replace(f"{ws}/lib/", "") for a in args[1::2]]

            both = ["engine.fexc=fexc", "engine.runtime=natemu-runtime"]
            self.assertEqual(passed({}), both)
            (ws / "lib" / "renderer").mkdir()
            self.assertEqual(passed({"engine": {"fp": "fast"}}, "--set", "machine.ram=8G"), [*both, "engine.renderer=renderer"])
            self.assertEqual(passed({"engine": {"fexc": "mine", "renderer": "mine"}}), both[1:])
            self.assertEqual(passed({"engine": '{ fexc = "mine", renderer = "mine" }'}), both[1:])
            self.assertEqual(passed({"engine.fexc": "mine", "engine.renderer": "mine"}), both[1:])
            for extra in (["--fexc", "x"], ["--fexc=x"], ["--set", "engine.fexc=x"], ["--set=engine.fexc=x"]):
                self.assertEqual(passed({}, *extra), [both[1], "engine.renderer=renderer"], extra)

    def test_natemu_run_leaves_a_broken_file_to_natemu(self):
        with tempfile.TemporaryDirectory() as tmp:
            ws = Path(tmp)
            (ws / "bin").mkdir()
            (ws / "bin" / "natemu").write_text("#!/bin/sh\nexit 7\n")
            (ws / "bin" / "natemu").chmod(0o755)
            (ws / "vm.toml").write_text("[display\n")
            with patch.object(natemu_run, "workspace_root", return_value=ws):
                self.assertEqual(natemu_run.main([str(ws / "vm.toml")]), 7)

    def test_natemu_run_viewer_respawns_on_reset_and_stops_on_user_close(self):
        import io
        import threading

        self.assertEqual(natemu_run._should_respawn_viewer(0, "natemu-viewer: the VM stopped (reset)\n"), (True, True))
        self.assertEqual(natemu_run._should_respawn_viewer(0, ""), (False, False))
        self.assertEqual(natemu_run._should_respawn_viewer(0, "natemu-viewer: the VM stopped (poweroff)\n"), (False, False))
        self.assertEqual(
            natemu_run._should_respawn_viewer(1, "natemu-viewer: control socket vm.sock: Connection refused\n"),
            (True, False),
        )
        self.assertEqual(natemu_run._should_respawn_viewer(1, "natemu-viewer: Metal unsupported\n"), (False, False))

        with tempfile.TemporaryDirectory() as tmp:
            sock = Path(tmp) / "vm.sock"
            sock.write_bytes(b"s1")

            class FakeVm:
                def poll(self):
                    return None

            launches = []

            class FakeViewer:
                def __init__(self, rc, err):
                    self._rc = rc
                    self.stderr = io.StringIO(err)

                def poll(self):
                    return self._rc

                def wait(self, timeout=None):
                    return self._rc

            def fake_popen(cmd, **kwargs):
                idx = len(launches)
                launches.append(cmd)
                if idx == 0:
                    # Simulate guest reset: replace socket with a new inode right as viewer exits.
                    sock.unlink()
                    sock.write_bytes(b"s2")
                    return FakeViewer(0, "natemu-viewer: the VM stopped (reset)\n")
                # Second run: user closes the window cleanly -> must not respawn.
                return FakeViewer(0, "")

            stop = threading.Event()
            holder = []
            with patch.object(natemu_run.subprocess, "Popen", side_effect=fake_popen):
                natemu_run._manage_viewer(
                    Path("/bin/viewer"),
                    sock,
                    FakeVm(),
                    stop,
                    holder,
                    poll_interval=0.01,
                )
            self.assertEqual(len(launches), 2)

    def test_cli_parser_subcommands(self):
        p = workspace.build_parser()
        a = p.parse_args([
            "--path", "/tmp/w", "vm", "iso", "win",
            "--iso", "w.iso", "--driver-iso", "virtio.iso",
            "--disk-bus", "sata", "--disk-format", "qcow2",
            "--disk-size", "40G", "--display", "virtio-gpu",
            "--no-viewer", "--no-tablet", "--audio", "none",
            "--forward", "3389:3389", "--fp", "accurate", "--no-hyperv",
        ])
        self.assertEqual(a.workspace, "/tmp/w")
        self.assertEqual(a.vm_kind, "iso")
        self.assertEqual(a.driver_iso, "virtio.iso")
        self.assertEqual(a.disk_bus, "sata")
        self.assertEqual(a.disk_format, "qcow2")
        self.assertEqual(a.disk_size, "40G")
        self.assertEqual(a.display, "virtio-gpu")
        self.assertFalse(a.control_socket)
        self.assertFalse(a.tablet)
        self.assertEqual(a.audio, "none")
        self.assertEqual(a.forwards, ["3389:3389"])
        self.assertEqual(a.fp, "accurate")
        self.assertFalse(a.hyperv)

        d = p.parse_args([
            "vm", "debian", "d1", "--disk-bus", "mmio", "--disk-format", "qcow2",
            "--display", "bochs", "--tablet", "--audio", "hda", "--snapshot", "--no-net",
        ])
        self.assertEqual((d.vm_kind, d.disk_bus, d.disk_format, d.display), ("debian", "mmio", "qcow2", "bochs"))
        self.assertTrue(d.tablet)
        self.assertIsNone(d.hyperv, "the template says")
        self.assertTrue(d.snapshot)
        self.assertTrue(d.no_net)

        self.assertFalse(d.three_d)
        self.assertTrue(p.parse_args(["vm", "disk", "imp", "--disk", "a", "--3d"]).three_d)
        for lines_3d, device, want in ((setup_lib.venus(True), "virtio-gpu", {"venus": {"enabled": True}}), ([], "virtio-gpu", None)):
            lines = []
            setup_lib._append_common_sections(lines, net=False, forwards=[], display_dev=device, acceleration=lines_3d, audio_dev="hda", control_socket=True)
            made = setup_lib.load_toml("\n".join(lines))
            self.assertEqual((made["display"].get("acceleration"), made["audio"]["device"]), (want, "hda"))
        for device in ("bochs", "none"):
            with self.assertRaisesRegex(setup_lib.SetupError, "needs the virtio-gpu display"):
                setup_lib.check_three_d(True, device)

        e = p.parse_args(["vm", "disk", "imp", "--disk", "a.qcow2", "--disk-mode", "overlay", "--disk-bus", "sata"])
        self.assertEqual((e.vm_kind, e.disk, e.disk_mode, e.disk_bus), ("disk", "a.qcow2", "overlay", "sata"))

        b = p.parse_args(["update", "--rev", "main", "--debug"])
        self.assertEqual((b.command, b.rev, b.debug), ("update", "main", True))

        c = p.parse_args(["init", "/tmp/w", "--no-guide"])
        self.assertEqual((c.command, c.path, c.no_guide), ("init", "/tmp/w", True))

        for argv in (["path"], ["path", "d"], ["config", "a=b"], ["init", "d"], ["build"], ["update"], ["check"], ["vm"], ["vm", "debian"]):
            for given in (["--path", "w", *argv], [*argv, "--path", "w"]):
                self.assertEqual(p.parse_args(given).workspace, "w", given)
            self.assertNotIn("workspace", p.parse_args(argv))
        self.assertEqual(p.parse_args(["path", "d", "--path", "w"]).dir, "d")

    def test_help_describes_every_command_and_option(self):
        def walk(name, parser):
            self.assertTrue(parser.description, name)
            seen = 1
            for action in parser._actions:
                if not isinstance(action, argparse._SubParsersAction):
                    self.assertTrue(action.help, f"{name}: {action.option_strings or action.dest}")
                    continue
                self.assertEqual({a.dest for a in action._choices_actions if a.help}, set(action.choices), name)
                seen += sum(walk(f"{name} {command}", sub) for command, sub in action.choices.items())
            return seen

        self.assertEqual(walk("workspace", workspace.build_parser()), 1 + 7 + 4)

    def test_the_old_name_passes_everything_on(self):
        for old, new in (
            (["--workspace", "w", "build", "--debug"], ["--path", "w", "build", "--debug"]),
            (["vm", "debian", "--workspace=w"], ["vm", "debian", "--path=w"]),
            (["renderer"], ["config", "graphics.enabled=true", "--build"]),
            (["--workspace", "renderer", "renderer"], ["--path", "renderer", "config", "graphics.enabled=true", "--build"]),
            (["renderer", "--workspace", "w"], ["config", "graphics.enabled=true", "--build", "--path", "w"]),
            (["vm", "template", "renderer"], ["vm", "template", "renderer"]),
        ):
            self.assertEqual(natemu_setup.translate(old), new)
            workspace.build_parser().parse_args(new)
        r = subprocess.run([sys.executable, str(setup_lib.REPO / "tools" / "natemu-setup"), "build", "--help"], capture_output=True, text=True)
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("usage: tools/workspace build", r.stdout)

    def test_build_workspace_installs_and_requires_libfexc_dylib(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "repo"
            ws = root / "ws"
            fexc_obj = repo / "build" / "fexc" / "obj"
            target_rel = repo / "target" / "release"
            runtime_rel = repo / "target" / "aarch64-unknown-none" / "release"
            for d in (fexc_obj, target_rel, runtime_rel, repo / "tools"):
                d.mkdir(parents=True, exist_ok=True)
            (target_rel / "natemu").write_bytes(b"natemu")
            (target_rel / "natemu-viewer").write_bytes(b"viewer")
            (runtime_rel / "natemu-runtime").write_bytes(b"runtime")
            (repo / "tools" / "natemu_run.py").write_bytes(b"run")
            (fexc_obj / "fexc").write_bytes(b"fexc")

            with patch.object(setup_lib, "_run"), \
                 patch.object(setup_lib, "_codesign_natemu"):
                with self.assertRaisesRegex(setup_lib.SetupError, "libfexc\\.dylib"):
                    setup_lib.build_and_install(repo, ws, update_manifest=False)

                (fexc_obj / "libfexc.dylib").write_bytes(b"libfexc")
                setup_lib.build_and_install(repo, ws, update_manifest=False)

            self.assertEqual((ws / "lib" / "fexc").read_bytes(), b"fexc")
            self.assertEqual((ws / "lib" / "libfexc.dylib").read_bytes(), b"libfexc")
            self.assertEqual((ws / "lib" / "natemu-runtime").read_bytes(), b"runtime")

    def test_renderer_goes_by_macos_replaces_the_old_one_and_follows_the_key(self):
        """The key itself, one kind of dependency after the other: testkit/tests/test_artifacts.py."""
        with tempfile.TemporaryDirectory() as tmp:
            repo, ws, cache = Path(tmp) / "repo", Path(tmp) / "ws", Path(tmp) / "cache"
            setup_lib.init_workspace(repo, ws)
            setup_lib.write_settings(ws, {"graphics.enabled": True})
            key, status, macos, asked = "key1", 0, "26.0", []

            def run(cmd, **_):
                if cmd[0] == "sysctl":
                    return subprocess.CompletedProcess(cmd, 0, macos + "\n")
                what, kind = cmd[-2:]
                if what == "key":
                    return subprocess.CompletedProcess(cmd, 0, f"{kind}-{key}\n")
                asked.append(kind)
                made = cache / f"{kind}-{key}"
                if not made.exists():
                    (made / "lib").mkdir(parents=True)
                    (made / "pins").write_text(key)
                    (made / "pins").chmod(0o444)
                    (made / "lib").chmod(0o555)
                return subprocess.CompletedProcess(cmd, status, f"{made}\n")

            chk = check_setup.CheckResult([check_setup.CheckItem("clang", True, "")])

            def build():
                asked.clear()
                with contextlib.redirect_stdout(io.StringIO()):
                    return setup_lib.build(repo, ws), list(asked)

            with patch.object(setup_lib.subprocess, "run", run), patch.object(setup_lib, "check", return_value=chk), \
                 patch.object(setup_lib, "build_and_install"):
                for macos, kind in (("15.7.2", "renderer-moltenvk"), ("26.0", "renderer")):
                    self.assertEqual(build(), (None, [kind]))
                    self.assertFalse((ws / "lib/renderer/stale").exists())
                    (ws / "lib/renderer/stale").write_text("")
                    self.assertEqual(build(), (None, []), "nothing changed")
                self.assertTrue(setup_lib.part_is_current(repo, ws, "renderer"))
                for name, spoil in (("pins", lambda f: f.write_text("damaged")), ("pins", Path.unlink),
                                    *(("fingerprint", lambda f, b=b: f.write_bytes(b)) for b in (b"", b"abc\nxyz\n", b"\xff\xfe"))):
                    spoil(ws / "lib/renderer" / name)
                    self.assertEqual(build(), (None, ["renderer"]), "a damaged folder")
                (ws / "lib/renderer/fingerprint").unlink()
                self.assertEqual(build(), (None, ["renderer"]), "one from before there were fingerprints")
                (ws / "lib/renderer/stale").write_text("")

                key, status = "key2", 1
                problem, tried = build()
                self.assertEqual(tried, ["renderer"])
                self.assertRegex(problem, "3D graphics: not built: the reason is above.*The one from before stays(.|\n)*tools/workspace build")
                chk.items.append(check_setup.CheckItem("container (Apple)", False, "not found", "graphics", "container"))
                problem, tried = build()
                self.assertEqual(tried, [], "left out")
                self.assertRegex(problem, "something it needs is missing(.|\n)*brew install container")
                key = "key1"
                self.assertEqual(build(), (None, []), "a current one needs nothing more")
                key = "key2"
                chk.items.pop()
                setup_lib.write_settings(ws, {"graphics.enabled": False})
                self.assertEqual(build(), (None, []), "3D is off")
                setup_lib.write_settings(ws, {"graphics.enabled": True})
                asked.clear()
                with contextlib.redirect_stdout(io.StringIO()):
                    self.assertIsNone(setup_lib.build(repo, ws, is_workspace=False))
                self.assertEqual(asked, [], "a build into the checkout has no 3D")
                chk.items[0].ok = False
                with self.assertRaisesRegex(setup_lib.SetupError, "natemu needs is missing"):
                    build()
                chk.items[0].ok = True

                with contextlib.redirect_stderr(io.StringIO()) as err, patch.object(setup_lib, "REPO", repo), \
                     contextlib.redirect_stdout(io.StringIO()):
                    self.assertEqual(workspace.main(["build"]), 1, "a failed part ends the command with an error")
                self.assertIn("3D graphics: not built", err.getvalue())

                status, rename = 0, Path.rename

                def stop(path, target):
                    if Path(target).name == "renderer" and "old" not in path.name:
                        raise KeyboardInterrupt
                    return rename(path, target)

                with patch.object(Path, "rename", stop), self.assertRaises(KeyboardInterrupt):
                    build()
            self.assertTrue((ws / "lib/renderer/stale").is_file(), "a failed or stopped build leaves the old one")
            self.assertEqual([p.name for p in (ws / "lib").iterdir()], ["renderer"])
            for made in cache.iterdir():
                (made / "lib").chmod(0o755)

    def test_init_says_what_happens_before_the_build(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo, ws = Path(tmp).resolve() / "repo", Path(tmp).resolve() / "ws"
            choice = {"workspace": str(ws), "settings": {"graphics.enabled": True}}
            chk = check_setup.CheckResult([check_setup.CheckItem("container (Apple)", False, "not found", "graphics", "container")])
            out = io.StringIO()
            with patch.object(setup_lib, "REPO", repo), patch.object(setup_lib, "check", return_value=chk), \
                 patch.object(setup_lib, "build_and_install", side_effect=lambda *a, **k: print("BUILD")), \
                 patch.object(setup_lib, "build_parts", return_value=None), \
                 patch.object(workspace, "_run_guided_ui", return_value=choice), contextlib.redirect_stdout(out), \
                 patch.object(workspace.sys, "stdin") as stdin, patch.object(out, "isatty", return_value=True, create=True):
                stdin.isatty.return_value = True
                self.assertEqual(workspace.main(["init"]), 0)
        before, after = out.getvalue().split("BUILD")
        self.assertIn("To create a VM:\n  tools/workspace vm\n", after)
        for line in (f"Workspace: {ws}", "3D graphics: yes, but not built for now; missing: container (Apple)"):
            self.assertIn(line, before)

    def test_init_page_takes_3d_from_the_typed_workspace(self):
        with tempfile.TemporaryDirectory() as tmp:
            with_3d = Path(tmp) / "ws"
            setup_lib.init_workspace(Path(tmp), with_3d)
            setup_lib.write_settings(with_3d, {"graphics.enabled": True})

            def page():
                app, boxes = setup_page("init", Path(tmp) / "new")

                def type_folder(text):
                    app.on_input_changed(SimpleNamespace(input=SimpleNamespace(id="ws-input"), value=str(text)))
                    return boxes["#set-3d"].value
                return app, boxes, type_folder

            app, boxes, type_folder = page()
            self.assertTrue(type_folder(with_3d))
            self.assertTrue(type_folder("~no-such-user/x"), "half a path")
            self.assertFalse(type_folder(Path(tmp) / "new"))
            boxes["#set-3d"].value = False
            app.on_checkbox_changed(SimpleNamespace(checkbox=boxes["#set-3d"], value=False))
            self.assertFalse(type_folder(with_3d), "the user's own answer stays")

            app, boxes, _ = page()
            iso = Path(tmp) / "virtio-win.iso"
            iso.write_bytes(bytes(0x8001) + b"CD001" + bytes(34) + b"virtio-win-0.1" + bytes(40))
            boxes["#files-virtio_iso"].value = str(iso)

            def tick(name, value=True):
                boxes[name].value = value
                app.on_checkbox_changed(SimpleNamespace(checkbox=boxes[name], value=value))
                shown = [n for n in ("#group-windows", "#no-direct3d", "#group-direct3d", "#group-driver", "#group-d3dmetal")
                         if boxes[n].display is True]
                return shown, app.answers["graphics.windows"]

            self.assertEqual(tick("#set-windows"), (["#group-windows", "#no-direct3d"], []), "the routes were not asked about")
            shown, routes = tick("#set-3d")
            self.assertEqual((shown, routes), (["#group-windows", "#group-direct3d", "#group-driver"], ["dxmt"]))
            shown, routes = tick("#route-d3dmetal")
            self.assertEqual(("#group-d3dmetal" in shown, routes), (True, ["dxmt", "d3dmetal"]))
            self.assertEqual(set(app.OFFERED), {"dxmt", "d3dmetal"}, "only what can be built")


if __name__ == "__main__":
    unittest.main()
