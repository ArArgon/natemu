"""Unit tests for tools/setup_lib.py, tools/natemu-setup, and tools/natemu_run.py."""
from __future__ import annotations

import importlib.machinery
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import natemu_run
import setup_lib


def _load_natemu_setup():
    path = setup_lib.REPO / "tools" / "natemu-setup"
    loader = importlib.machinery.SourceFileLoader("natemu_setup_cli", str(path))
    spec = importlib.util.spec_from_loader(loader.name, loader)
    mod = importlib.util.module_from_spec(spec)
    loader.exec_module(mod)
    return mod


natemu_setup = _load_natemu_setup()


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
            self.assertIn("--workspace", note)

            ws_saved.rmdir()
            with self.assertRaisesRegex(setup_lib.SetupError, "does not exist"):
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

    def test_find_and_stage_ovmf_precedence_and_guards(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            ws = root / "ws"
            res = ws / "resources"
            res.mkdir(parents=True)
            cache = root / "testkit-cache"
            qemu_share = root / "qemu-share"
            qemu_share.mkdir()
            (qemu_share / "edk2-x86_64-code.fd").write_bytes(b"qcode")
            (qemu_share / "edk2-i386-vars.fd").write_bytes(b"qvars")

            # 1. Fallback to QEMU pair when nothing else exists.
            with patch.dict(os.environ, {"NATEMU_TEST_CACHE": str(cache)}), \
                 patch.object(setup_lib, "_qemu_share_dirs", return_value=[qemu_share]):
                found = setup_lib.find_ovmf(ws)
                self.assertEqual(found["kind"], "pair")
                self.assertIn("42x", found["note"])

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
                staged = setup_lib.stage_ovmf(ws, found)
                self.assertEqual(staged["image"], "../../resources/OVMF.fd")
                self.assertEqual((res / "OVMF.fd").stat().st_mode & 0o777, 0o644)

            # 3. Staging resources/OVMF.fd again avoids SameFileError.
            found_ws = setup_lib.find_ovmf(ws)
            self.assertEqual(found_ws["image"], (res / "OVMF.fd").resolve())
            staged_again = setup_lib.stage_ovmf(ws, found_ws)
            self.assertEqual(staged_again["image"], "../../resources/OVMF.fd")

            # 4. Secure Boot OVMF rejected.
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

    def test_create_iso_vm_and_sun_path_and_template(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            ws = root / "ws"
            (ws / "resources").mkdir(parents=True)
            (ws / "vms").mkdir(parents=True)
            (ws / "resources" / "OVMF.fd").write_bytes(b"ovmf")
            iso = root / "installer.iso"
            iso.write_bytes(b"iso")

            vm_toml = setup_lib.create_iso_vm(ws, "fed", str(iso), disk_size="12M", display=True)
            self.assertEqual((vm_toml.parent / "disk.raw").stat().st_size, 12 * 1024 * 1024)
            text = vm_toml.read_text(encoding="utf-8")
            self.assertIn('image = "../../resources/OVMF.fd"', text)
            self.assertIn('nvram = "nvram.bin"', text)
            self.assertIn('device = "bochs"', text)
            self.assertIn('socket = "vm.sock"', text)
            self.assertIn("readonly = true", text)

            with self.assertRaisesRegex(setup_lib.SetupError, "already exists"):
                setup_lib.create_iso_vm(ws, "fed", str(iso))

            long_ws = root / ("very-long-workspace-segment-" * 4)
            (long_ws / "resources").mkdir(parents=True)
            (long_ws / "vms").mkdir(parents=True)
            (long_ws / "resources" / "OVMF.fd").write_bytes(b"ovmf")
            with self.assertRaisesRegex(setup_lib.SetupError, "103"):
                setup_lib.create_iso_vm(long_ws, "myvm", str(iso), display=True)

            tpl = setup_lib.create_template_vm(ws, "tpl")
            self.assertTrue(tpl.is_file())
            self.assertNotIn("[engine]", tpl.read_text(encoding="utf-8"))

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

    def test_cli_parser_subcommands(self):
        p = natemu_setup.build_parser()
        a = p.parse_args(["--workspace", "/tmp/w", "vm", "iso", "fed", "--iso", "f.iso", "--disk-size", "30G", "--no-display"])
        self.assertEqual(a.workspace, "/tmp/w")
        self.assertEqual(a.vm_kind, "iso")
        self.assertEqual(a.disk_size, "30G")
        self.assertTrue(a.no_display)

        b = p.parse_args(["update", "--rev", "main", "--debug"])
        self.assertEqual((b.command, b.rev, b.debug), ("update", "main", True))

        c = p.parse_args(["init", "/tmp/w", "--no-guide"])
        self.assertEqual((c.command, c.path, c.no_guide), ("init", "/tmp/w", True))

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

            fake_check = type("Check", (), {"build_ok": lambda self: True})()
            with patch.object(setup_lib.check_setup, "check_all", return_value=fake_check), \
                 patch.object(setup_lib, "_run"), \
                 patch.object(setup_lib, "_codesign_natemu"):
                with self.assertRaisesRegex(setup_lib.SetupError, "libfexc\\.dylib"):
                    setup_lib.build_and_install(repo, ws, update_manifest=False)

                (fexc_obj / "libfexc.dylib").write_bytes(b"libfexc")
                setup_lib.build_and_install(repo, ws, update_manifest=False)

            self.assertEqual((ws / "lib" / "fexc").read_bytes(), b"fexc")
            self.assertEqual((ws / "lib" / "libfexc.dylib").read_bytes(), b"libfexc")
            self.assertEqual((ws / "lib" / "natemu-runtime").read_bytes(), b"runtime")


if __name__ == "__main__":
    unittest.main()
