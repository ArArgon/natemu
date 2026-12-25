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
        p = natemu_setup.build_parser()
        a = p.parse_args([
            "--workspace", "/tmp/w", "vm", "iso", "win",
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
        self.assertTrue(d.hyperv)
        self.assertTrue(d.snapshot)
        self.assertTrue(d.no_net)

        self.assertFalse(d.three_d)
        self.assertTrue(p.parse_args(["vm", "disk", "imp", "--disk", "a", "--3d"]).three_d)
        for three_d, device, want in ((True, "virtio-gpu", {"enabled": True}), (False, "virtio-gpu", None)):
            lines = []
            setup_lib._append_common_sections(lines, net=False, forwards=[], display_dev=device, three_d=three_d, audio_dev="hda", control_socket=True)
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

    def test_renderer_goes_by_macos_replaces_the_old_one_and_follows_the_pins(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo, ws, made = Path(tmp) / "repo", Path(tmp) / "ws", Path(tmp) / "cache"
            (repo / setup_lib.RENDERER_PINS).parent.mkdir(parents=True)
            (repo / setup_lib.RENDERER_PINS).write_text("mesa 1\n")
            (made / "lib").mkdir(parents=True)
            (made / "pins").write_text("mesa 1\n")
            (made / "pins").chmod(0o444)
            (made / "lib").chmod(0o555)
            asked = []

            def run(cmd, **_):
                if cmd[0] == "sysctl":
                    return subprocess.CompletedProcess(cmd, 0, macos + "\n")
                asked.append(cmd[-1])
                return subprocess.CompletedProcess(cmd, status, f"{made}\n")

            status = 0
            with patch.object(setup_lib.subprocess, "run", run):
                for macos in ("15.7.2", "26.0"):
                    setup_lib.build_renderer(repo, ws)
                    self.assertFalse((ws / "lib/renderer/stale").exists())
                    (ws / "lib/renderer/stale").write_text("")
                self.assertEqual(asked, ["renderer-moltenvk", "renderer"])
                self.assertTrue(setup_lib.renderer_is_current(repo, ws))
                (repo / setup_lib.RENDERER_PINS).write_text("mesa 2\n")
                self.assertFalse(setup_lib.renderer_is_current(repo, ws))
                status = 1
                with self.assertRaisesRegex(setup_lib.SetupError, "not built"):
                    setup_lib.build_renderer(repo, ws)
                status, rename = 0, Path.rename

                def stop(path, target):
                    if Path(target).name == "renderer" and "old" not in path.name:
                        raise KeyboardInterrupt
                    return rename(path, target)

                with patch.object(Path, "rename", stop), self.assertRaises(KeyboardInterrupt):
                    setup_lib.build_renderer(repo, ws)
            self.assertTrue((ws / "lib/renderer/stale").is_file(), "a failed or stopped build leaves the old one")
            self.assertEqual([p.name for p in (ws / "lib").iterdir()], ["renderer"])
            (made / "lib").chmod(0o755)


if __name__ == "__main__":
    unittest.main()
