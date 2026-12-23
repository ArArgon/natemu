"""tools/bench/fwboot.py: the console events of a firmware boot and the two emulators' command lines."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import argparse, contextlib, io, shutil, tempfile, unittest
from unittest import mock
import tomli_w
sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tools' / 'bench'))
import fwboot

LOG = ('BdsDxe: loading Boot0001 "UEFI Misc Device" from PciRoot(0x0)/Pci(0x3,0x0)\r\nBdsDxe: starting Boot0001\r\n'
       'GNU GRUB  version 2.12\r\nLoading Linux 6.12.107+deb13-amd64 ...\r\n[    0.000000] Linux version 6.12.107+deb13-amd64\r\n'
       '[    1.2] Run /init as init process\r\nDebian GNU/Linux 13 debian ttyS0\r\n\r\ndebian login: ')


class Events(unittest.TestCase):
    def test_every_line_found_in_order(self):
        f = fwboot.events(LOG)
        self.assertEqual(list(f), ['bds', 'grub', 'loading_linux', 'kernel', 'init', 'login'])
        self.assertEqual(sorted(f.values()), list(f.values()))

    def test_a_missing_line_does_not_hide_the_later_ones(self):
        f = fwboot.events(LOG.replace('GNU GRUB', 'GRUB'))
        self.assertNotIn('grub', f); self.assertIn('login', f)

    def test_a_later_line_never_precedes_an_earlier_one(self):
        # the word "login: " in the firmware's output before the kernel's line cannot count as the login prompt
        f = fwboot.events('BdsDxe: loading Boot0001 login: x\r\n[ 0.0] Linux version 6.12\r\n')
        self.assertEqual(list(f), ['bds', 'kernel'])

    def test_nothing_before_the_firmware_prints(self):
        self.assertEqual(fwboot.events(''), {})


class Commands(unittest.TestCase):
    LAUNCH = {'machine': {'ram': '2048M', 'transport': {'disk': 'pci'}}, 'boot': {'firmware': {'image': '/fw/OVMF.fd'}},
              'disk': [{'id': 'root', 'path': '/placeholder'}], 'engine': {'compile_cache': 'off', 'fexc': '/f', 'runtime': '/r'}}

    def args(self, **kw):
        d = pathlib.Path(tempfile.mkdtemp()); self.addCleanup(shutil.rmtree, d)
        (d / 'launch.toml').write_text(tomli_w.dumps(self.LAUNCH))
        return argparse.Namespace(qemu='/q', ram=None, launch=str(d / 'launch.toml'), **kw)

    def test_qemu_boots_the_image_as_a_rom_with_only_the_serial_console(self):
        c = fwboot.qemu_command(self.args(), '/fw/OVMF.fd', '/d.raw', '/s.log', 4)
        self.assertEqual(c[c.index('-bios') + 1], '/fw/OVMF.fd')
        self.assertEqual(c[c.index('-smp') + 1], '4')
        self.assertEqual(c[c.index('-m') + 1], '2048')
        self.assertEqual(c[c.index('-serial') + 1], 'file:/s.log')
        self.assertIn('-nodefaults', c); self.assertNotIn('-kernel', c); self.assertNotIn('-debugcon', c)

    def test_natemu_boots_the_launch_files_firmware_with_a_pci_disk_and_no_debug_console(self):
        lf = fwboot.natemu_launch(self.args(), '/fw/OVMF.fd', '/d.raw', '/s.log', 1, None)
        self.assertEqual(lf.get('boot.firmware.image'), '/fw/OVMF.fd')
        self.assertEqual(lf.get('machine.transport.disk'), 'pci')
        self.assertEqual(lf.get('disk.root.path'), '/d.raw'); self.assertEqual(lf.get('serial.output'), '/s.log')
        self.assertEqual(lf.get('machine.vcpus'), 1); self.assertEqual(lf.get('machine.ram'), '2048M')
        self.assertEqual(lf.get('engine.compile_cache'), 'off')
        self.assertIsNone(lf.get('boot.kernel.image')); self.assertIsNone(lf.get('debug.io.debugcon'))

    def test_a_warm_boot_names_its_cache_directory_and_a_debug_boot_its_console_file(self):
        lf = fwboot.natemu_launch(self.args(), '/fw', '/d', '/s', 4, '/cache', '/dbg')
        self.assertEqual(lf.get('engine.compile_cache'), '/cache'); self.assertEqual(lf.get('debug.io.debugcon'), '/dbg')


class Fill(unittest.TestCase):
    def main(self, filled):
        d = tempfile.mkdtemp(); self.addCleanup(shutil.rmtree, d)
        boots = []

        def one_boot(a, emu, fw, n, tag, cache, timed):
            boots.append(tag)
            return dict(emu=emu, arch='x86_64', vcpus=n, phase=tag, reached=filled or timed, contended=[], times={})
        a = argparse.Namespace(out=d, emu='natemu', launch='/l', disk='/d', vcpus='1', firmware='/fw', phases='warm', reps=1, until='login')
        with mock.patch.object(fwboot, 'one_boot', one_boot), contextlib.redirect_stdout(io.StringIO()), \
                self.assertRaises(SystemExit) as e:
            fwboot.campaign(a)
        return e.exception.code, boots

    def test_a_fill_that_did_not_boot_stops_before_the_timed_boot(self):
        code, boots = self.main(filled=False)
        self.assertEqual(boots, ['fill'])
        self.assertIn('no warm boot is timed', code)
        self.assertEqual(self.main(filled=True), (0, ['fill', 'warm']))


if __name__ == '__main__':
    unittest.main()
