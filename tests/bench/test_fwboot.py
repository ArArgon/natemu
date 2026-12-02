"""tools/bench/fwboot.py: the console events of a firmware boot and the two emulators' command lines."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import argparse, sys, unittest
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
    A = argparse.Namespace(qemu='/q', ram=2048, natemu='/n', runtime='/r', fexc='/f', natemu_set=['machine.ps2=false'])

    def test_qemu_boots_the_image_as_a_rom_with_only_the_serial_console(self):
        c = fwboot.qemu_command(self.A, '/fw/OVMF.fd', '/d.raw', '/s.log', 4)
        self.assertEqual(c[c.index('-bios') + 1], '/fw/OVMF.fd')
        self.assertEqual(c[c.index('-smp') + 1], '4')
        self.assertEqual(c[c.index('-serial') + 1], 'file:/s.log')
        self.assertIn('-nodefaults', c); self.assertNotIn('-kernel', c); self.assertNotIn('-debugcon', c)

    def test_natemu_boots_firmware_with_a_pci_disk_and_no_debug_console(self):
        c = fwboot.natemu_command(self.A, '/fw/OVMF.fd', '/d.raw', '/s.log', 1, None)
        self.assertEqual(c[c.index('--firmware') + 1], '/fw/OVMF.fd')
        self.assertEqual(c[c.index('--virtio-transport') + 1], 'pci')
        self.assertEqual(c[c.index('--compile-cache') + 1], 'off')
        self.assertEqual(c[c.index('--set') + 1], 'machine.ps2=false')
        self.assertNotIn('--kernel', c); self.assertFalse([w for w in c if 'debugcon' in w])

    def test_a_warm_boot_names_its_cache_directory(self):
        c = fwboot.natemu_command(self.A, '/fw', '/d', '/s', 4, '/cache')
        self.assertEqual(c[c.index('--compile-cache') + 1], '/cache')


if __name__ == '__main__':
    unittest.main()
