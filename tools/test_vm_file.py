"""Unit tests for tools/vm_file.py: what the VM window writes into a vm.toml."""
from __future__ import annotations

from pathlib import Path
import re
import sys
import tempfile
import tomllib
import unittest
from unittest.mock import patch

TOOLS = Path(__file__).resolve().parent
sys.path.insert(0, str(TOOLS))

import setup_lib
import vm_file
from vm_file import Vm

HAND = """# my VM
[machine]
ram="4G"   # enough
vcpus = 4
transport = { disk = "pci", nic = "mmio" }

[debug.pcid]
slots = 8

[boot.kernel]
image = "vmlinuz"
cmdline = '''root=/dev/vda1 # not a comment
ro'''

[[disk]]    # the system
path = "disk.raw"
id = "root"

# mine
[[disk]]
id = "data"
path = "data.raw"
# snapshot = true

[[nic]]
id = "net0"
forward = [
  "2222:22",
  "tcp:8080:80",
]

[[console]]
id = "c0"
[[console]]
id = "c1"
"""


class VmFileTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.ws = Path(tmp.name).resolve() / "ws"
        for folder in ("vms/v", "resources", "lib", "bin"):
            (self.ws / folder).mkdir(parents=True)
        (self.ws / "resources/OVMF.fd").write_bytes(b"ovmf")
        self.iso = self.ws.parent / "a disc.iso"
        self.iso.write_bytes(b"iso")
        self.file = self.ws / "vms/v/vm.toml"
        self.file.write_text(HAND)
        p = patch.object(setup_lib, "find_qemu_img", return_value=None)
        p.start()
        self.addCleanup(p.stop)

    def device(self, vm, kind, n=0):
        return [d for d in vm.devices if d.kind == kind][n]

    def edited(self, *changes, text=HAND):
        """The file after these changes, each (device kind, which one, key, value)."""
        self.file.write_bytes(text.encode())
        vm = Vm(self.ws, "", "v")
        for kind, n, key, value in changes:
            vm.set(self.device(vm, kind, n), key, value)
        vm.save()
        return self.file.read_bytes().decode()

    def test_only_what_changed_is_written(self):
        self.assertEqual(self.edited(), HAND)
        self.assertEqual(self.edited(("system", 0, "machine.ram", "4G"), ("system", 0, "machine.pvpanic", True), ("nic", 0, "nic.forward", "2222:22, tcp:8080:80")), HAND)
        for change, old, new in (
                (("system", 0, "machine.ram", "8G"), 'ram="4G"   # enough', 'ram = "8G"   # enough'),
                (("system", 0, "machine.hyperv", False), "vcpus = 4\ntransport = { disk = \"pci\", nic = \"mmio\" }\n", "vcpus = 4\ntransport = { disk = \"pci\", nic = \"mmio\" }\nhyperv = false\n"),
                (("disk", 0, "machine.transport.disk", "mmio"), 'disk = "pci", nic', 'disk = "mmio", nic'),
                (("boot", 0, "boot.kernel.cmdline", "quiet"), "cmdline = '''root=/dev/vda1 # not a comment\nro'''", 'cmdline = "quiet"'),
                (("disk", 1, "disk.snapshot", True), 'path = "data.raw"\n', 'path = "data.raw"\nsnapshot = true\n'),
                (("nic", 0, "nic.forward", "2222:22"), 'forward = [\n  "2222:22",\n  "tcp:8080:80",\n]', 'forward = ["2222:22"]'),
                (("nic", 0, "nic.forward", ""), 'forward = [\n  "2222:22",\n  "tcp:8080:80",\n]\n', ""),
                (("serial", 0, "console.id", "c9"), 'id = "c0"', 'id = "c9"'),
                (("system", 0, "engine.speculation_barriers", "false"), 'id = "c1"\n', 'id = "c1"\n\n[engine]\nspeculation_barriers = false\n')):
            with self.subTest(change=change):
                self.assertEqual(self.edited(change), HAND.replace(old, new))
        crlf = HAND.replace("\n", "\r\n")
        self.assertEqual(self.edited(("system", 0, "machine.vcpus", "2"), ("system", 0, "engine.fp", "accurate"), text=crlf),
                         crlf.replace("vcpus = 4", "vcpus = 2") + '\r\n[engine]\r\nfp = "accurate"\r\n')

    def test_devices_are_added_and_removed(self):
        vm = Vm(self.ws, "", "v")
        vm.devices.remove(self.device(vm, "disk", 1))
        vm.devices.remove(self.device(vm, "nic"))
        vm.set(vm.add("cd"), "disk.path", str(self.iso))
        vm.add("rng")
        vm.save()
        text = self.file.read_text()
        self.assertEqual([d["id"] for d in tomllib.loads(text)["disk"]], ["root", "cd1"])
        self.assertNotIn("nic", tomllib.loads(text))
        self.assertEqual(tomllib.loads(text)["disk"][1], {"id": "cd1", "path": str(self.iso), "media": "cdrom", "readonly": True})
        for kept in ("[[disk]]    # the system\n", "# mine\n", "[debug.pcid]\nslots = 8\n"):
            self.assertIn(kept, text)

    def test_the_tools_words_above_a_disc_go_with_it(self):
        old = "# The installer's disc. Once the system is installed, remove this block: the VM does not start when the ISO file is gone."
        for note in (setup_lib.DISC_NOTES["iso"], old):
            text = HAND + f'\n{note}\n[[disk]]\nid = "iso"\npath = "gone.iso"\nmedia = "cdrom"\n'
            self.file.write_text(text)
            vm = Vm(self.ws, "", "v")
            vm.devices.remove(self.device(vm, "cd"))
            vm.save()
            self.assertNotIn("installer's disc", self.file.read_text())

    def test_a_file_it_cannot_change_safely_is_refused_and_stays(self):
        for text, change in (("boot = { kernel = { image = \"k\" } }\n", ("boot", 0, "new.boot", "uefi")), (HAND.replace('"2222:22",', '"2222:22",  # ssh'), ("nic", 0, "nic.forward", "1:1"))):
            with self.assertRaises(setup_lib.SetupError):
                self.edited(change, text=text)
            self.assertEqual(self.file.read_text(), text)
        for text in ("a = [", "disk = 3\n"):
            self.file.write_text(text)
            with self.assertRaisesRegex(setup_lib.SetupError, "vm.toml: "):
                Vm(self.ws, "", "v")
        self.file.write_text(HAND)
        vm = Vm(self.ws, "", "v")
        self.file.write_text(HAND + "# changed\n")
        with self.assertRaisesRegex(setup_lib.SetupError, "another program"):
            vm.save()

    def test_bad_input_names_its_field(self):
        for change, says in ((("system", 0, "machine.ram", "lots"), "^Memory: "), (("system", 0, "machine.vcpus", "four"), "^vCPUs: "), (("nic", 0, "nic.forward", "0:22"), "^Port forwarding: "),
                             (("disk", 0, "disk.path", "/no/such"), "^Hard disk 1, disk image: no such file"), (("disk", 1, "disk.id", "root"), "Two disks have the ID 'root'"),
                             (("boot", 0, "new.boot", "uefi"), None)):
            with self.subTest(change=change):
                if says:
                    with self.assertRaisesRegex(setup_lib.SetupError, says):
                        self.edited(change)
                    self.assertEqual(self.file.read_text(), HAND)
                else:
                    self.assertEqual(tomllib.loads(self.edited(change))["boot"], {"uefi": {"image": "../../resources/OVMF.fd"}})

    def new(self, kind, name, template="linux"):
        vm = Vm(self.ws, kind, name)
        vm.fill_in(template)
        return vm

    def test_a_new_vm_has_what_the_window_showed(self):
        vm = self.new("iso", "n")
        with self.assertRaisesRegex(setup_lib.SetupError, "CD/DVD: no ISO image chosen"):
            vm.save()
        self.assertFalse((self.ws / "vms/n").exists())
        vm.set(self.device(vm, "cd"), "disk.path", f"'{self.iso}'")
        mine = [self.ws.parent / "c.fd", self.ws.parent / "v.fd"]
        for key, path in zip(("code", "vars"), mine):
            path.write_bytes(path.name.encode())
            vm.set(self.device(vm, "boot"), f"boot.uefi.{key}", str(path))
        vm.set(self.device(vm, "boot"), "new.firmware", "pair")
        vm.set(self.device(vm, "disk"), "new.size", "1G")
        vm.set(self.device(vm, "control"), "control.socket", "")
        vm.save()
        cfg = tomllib.loads(vm.file.read_text())
        self.assertEqual([(d["id"], d["path"]) for d in cfg["disk"]], [("iso", str(self.iso)), ("root", "disk.raw")])
        self.assertEqual((vm.folder / "disk.raw").stat().st_size, 1 << 30)
        self.assertEqual(cfg["boot"]["uefi"], {"code": "OVMF_CODE.fd", "vars": "OVMF_VARS.fd", "nvram": "nvram.bin"})
        self.assertEqual((vm.folder / "OVMF_VARS.fd").read_bytes(), b"v.fd")
        self.assertNotIn("control", cfg)
        self.assertEqual(cfg["machine"], {"ram": "4G", "vcpus": 4, "tablet": True})
        with self.assertRaisesRegex(setup_lib.SetupError, "exists already"):
            self.new("disk", "n").save()

    def test_an_imported_disk(self):
        disk = self.ws.parent / "old.raw"
        disk.write_bytes(b"disk")
        for mode, want in (("use", {"path": str(disk)}), ("overlay", {"path": "disk.qcow2", "backing": str(disk)}), ("copy", {"path": "disk.raw"})):
            vm = self.new("disk", mode)
            vm.set(self.device(vm, "disk"), "disk.path", str(disk))
            vm.set(self.device(vm, "disk"), "new.mode", mode)
            vm.save()
            self.assertEqual(tomllib.loads(vm.file.read_text())["disk"], [{"id": "root", **want}])
        self.assertEqual((vm.folder / "disk.raw").read_bytes(), b"disk")

    def test_direct3d_waits_for_the_build_and_the_build_finds_it(self):
        setup_lib.write_settings(self.ws, {"graphics.enabled": True, "windows.enabled": True, "graphics.windows": ["dxmt"]})
        vm = self.new("iso", "w", "windows")
        self.assertEqual([d.disc for d in vm.devices if d.kind == "cd"], ["", "3d"])
        vm.set(self.device(vm, "cd"), "disk.path", str(self.iso))
        vm.save()
        waiting = vm.file.read_text()
        cfg = tomllib.loads(waiting)
        self.assertEqual(([d["id"] for d in cfg["disk"]], cfg["display"]["acceleration"]["neptune"]["enabled"]), (["iso", "root"], False))
        again = Vm(self.ws, "", "w")     # and it can be taken out again
        again.devices.remove(next(d for d in again.devices if d.disc == "3d"))
        again.save()
        self.assertNotIn("natemu3d", vm.file.read_text())
        vm.file.write_text(waiting)
        (self.ws / "lib/renderer/neptune/dxmt").mkdir(parents=True)
        (self.ws / "lib/windows").mkdir()
        (self.ws / "lib/windows/natemu-neptune.iso").write_text("disc")
        setup_lib._tell_windows_vms(self.ws, "driver", "")
        cfg = tomllib.loads(vm.file.read_text())
        self.assertEqual(([d["id"] for d in cfg["disk"]], cfg["display"]["acceleration"]["neptune"]), (["iso", "root", "natemu3d"], {"enabled": True, "backend": "dxmt"}))

    def test_venera_and_neptune_take_each_others_place(self):
        setup_lib.write_settings(self.ws, {"graphics.enabled": True, "windows.enabled": True, "graphics.windows": ["venera"]})
        for template, discs, on in (("windows", ["", "venera"], "venus"), ("windows7", [""], ""), ("linux", [""], "")):
            vm = self.new("iso", template, template)
            self.assertEqual([d.disc for d in vm.devices if d.kind == "cd"], discs, template)
            self.assertEqual([k for k in ("venus", "neptune") if vm.values[f"display.acceleration.{k}.enabled"]], [on] if on else [], template)
        vm = self.new("iso", "w", "windows")
        vm.set(self.device(vm, "cd"), "disk.path", str(self.iso))
        vm.save()
        waiting = vm.file.read_text()
        self.assertEqual(tomllib.loads(waiting)["display"]["acceleration"], {"venus": {"enabled": True}})
        self.assertEqual([d["id"] for d in tomllib.loads(waiting)["disk"]], ["iso", "root"])
        (self.ws / "lib/windows").mkdir()
        for name in ("neptune", "venera"):
            (self.ws / f"lib/windows/natemu-{name}.iso").write_text("disc")
        setup_lib._tell_windows_vms(self.ws, "driver", "")
        self.assertEqual(vm.file.read_text(), waiting, "the other disc")
        setup_lib._tell_windows_vms(self.ws, "venera", "")
        paths = lambda: [d["path"] for d in tomllib.loads(vm.file.read_text())["disk"] if d["id"] == "natemu3d"]
        self.assertEqual(paths(), ["../../lib/windows/natemu-venera.iso"])
        (self.ws / "lib" / setup_lib.PARTS["dxmt"].path).mkdir(parents=True)
        for disc, name in (("3d", "neptune"), ("venera", "venera")):
            again = Vm(self.ws, "", "w")
            again.insert(disc)
            again.save()
            self.assertEqual(paths(), [f"../../lib/windows/natemu-{name}.iso"])
            self.assertIn("install.cmd", "\n".join(again.next_steps()), disc)
            self.assertEqual(tomllib.loads(vm.file.read_text())["display"]["acceleration"].get("neptune", {}).get("enabled", False), disc == "3d", disc)

    def test_a_template_fills_in_values_and_keeps_the_users(self):
        setup_lib.write_settings(self.ws, {"graphics.enabled": True, "windows.enabled": True, "graphics.windows": ["dxmt"]})
        vm = self.new("iso", "t")
        disk, system = self.device(vm, "disk"), self.device(vm, "system")
        labels = [s.label for d in vm.devices for s in vm.shown_settings(d)]
        vm.set(disk, "new.size", "33G")
        vm.fill_in("windows7")
        self.assertEqual((vm.get(disk, "new.size"), vm.get(disk, "disk.bus"), vm.get(system, "machine.hyperv"), vm.values["boot.uefi.legacy_video"], vm.get(system, "machine.rtc")), ("33G", "sata", False, True, "localtime"))
        vm.fill_in("linux")
        self.assertEqual((vm.get(disk, "disk.bus"), vm.get(system, "machine.hyperv"), vm.get(system, "machine.rtc"), [d.disc for d in vm.devices if d.kind == "cd"]), ("virtio", True, "utc", [""]))
        self.assertEqual(labels, [s.label for d in vm.devices for s in vm.shown_settings(d)], "the same settings for every template")

    def test_the_window_has_every_setting_of_natemu(self):
        config = (TOOLS.parent / "crates/launch/src/config.rs").read_text()
        keys = re.findall(r'"([a-z_.]+)"', re.search(r"pub const KEYS: .*?\];", config, re.S)[0])
        for name, fields in re.findall(r"(\w+)\.ID\.\{([^}]*)\}", re.search(r"DEVICE_KEYS: &str = (.*)", config)[1]):
            keys += [f"{name}.{field}" for field in fields.split(",")]
        self.assertGreater(len(keys), 50)
        elsewhere = {"machine.transport",      # by its four parts
                     "disk.media"}             # by the device: a hard disk or a CD
        self.assertEqual(set(keys) - set(vm_file.BY_KEY) - elsewhere, set())


if __name__ == "__main__":
    unittest.main()
