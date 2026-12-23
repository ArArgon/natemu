"""The judge and the serial text handling of tests/boot/run_fw_boot.py (cases fw-debian-*, fw-installer-*)."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)

import run_fw_boot as fw
from firmware_guest import FADT_GAS, GUEST_SCRIPT, guest_fields, judge_guest
from testkit.pty_session import plain

GOOD = ('BdsDxe: loading Boot0001 "UEFI Misc Device"\r\n\x1b[2J\x1b[01;00H  GNU GRUB  version 2.12-9\r\n'
        'Loading Linux 6.12.107+deb13-amd64 ...\r\nLoading initial ramdisk ...\r\n'
        '[    0.000000] Linux version 6.12.107+deb13-amd64 (debian)\r\n'
        'debian login: ')


def test_escapes_and_carriage_returns_are_dropped():
    assert plain(b'\x1b[1;1H\x1b[0mGNU GRUB\x1b[K  version\r\n') == 'GNU GRUB  version\n'


def test_a_good_cloud_boot_passes():
    assert fw.judge('cloud', plain(GOOD.encode())) == []


def test_each_missing_piece_fails_the_cloud_boot():
    text = plain(GOOD.encode())
    assert any('GRUB' in d for d in fw.judge('cloud', text.replace('GNU GRUB  version', 'x').replace('Loading', 'x')))
    assert any('kernel' in d for d in fw.judge('cloud', text.replace('Linux version', 'x')))
    assert any('login' in d for d in fw.judge('cloud', text.replace('login: ', 'x')))
    assert any('boot manager' in d for d in fw.judge('cloud', text.replace('BdsDxe: loading Boot', 'x')))
    assert any('login' in d for d in fw.judge('cloud', text, login='no such marker'))
    assert any('login' in d for d in fw.judge('cloud', 'login: ' + text.replace('login: ', '')))   # a login before the kernel is not one


def test_the_kernel_before_grub_fails():
    assert any('before any GRUB' in d for d in fw.judge('cloud', 'BdsDxe: loading Boot0001\n[ 0.0] Linux version 6.12\nGNU GRUB  version 2\nlogin: '))


def test_the_installer_needs_no_login():
    text = plain(GOOD.encode()).replace('login: ', '')
    assert fw.judge('installer', text) == []
    assert fw.judge('installer', text.replace('Linux version', 'x')) != []


GUEST = ('echo FWCHK vendor=$(cat /sys/class/dmi/id/sys_vendor)\r\n'      # the command line's echo
         'FWCHK vendor=natemu\r\nFWCHK bios=EDK II\r\nFWCHK tables=APIC,DSDT,FACP,FACS,\r\nFWCHK nproc=4\r\n'
         'FWCHK disk=up\r\nFWCHK acpi=1\r\nFWCHK root=/dev/vda1\r\nFWCHK gas=,2,2,3,\r\nFWCHK-END-42\r\n')


def test_the_guest_checks_pass_and_each_wrong_value_fails():
    f = guest_fields(plain(GUEST.encode()))
    assert f['vendor'] == 'natemu' and f['tables'] == 'APIC,DSDT,FACP,FACS,'
    assert judge_guest(f, 'natemu', 4) == []
    assert any('sys_vendor' in d for d in judge_guest(f, 'QEMU', 4))
    assert any('nproc' in d for d in judge_guest(f, 'natemu', 2))
    assert any('lacks' in d for d in judge_guest(dict(f, tables='FACP,DSDT,'), 'natemu', 4))
    assert any('vda' in d for d in judge_guest(dict(f, disk='missing'), 'natemu', 4))
    assert any('ACPI' in d for d in judge_guest(dict(f, acpi='0'), 'natemu', 4))
    assert any('root file system' in d for d in judge_guest(dict(f, root='/dev/sda1'), 'natemu', 4))
    assert any('root file system' in d for d in judge_guest({k: v for k, v in f.items() if k != 'root'}, 'natemu', 4))
    assert judge_guest({}, 'natemu', 4)
    assert judge_guest(f, 'natemu', 4, FADT_GAS['natemu']) == []
    for wrong in (',0,0,0,', ',2,2,2,', ''):        # the FADT before December 2, one size wrong, a table with no X_ registers
        assert any('FADT access sizes' in d for d in judge_guest(dict(f, gas=wrong), 'natemu', 4, FADT_GAS['natemu']))
    f_sata = dict(f, root='/dev/sda1')
    assert judge_guest(f_sata, 'natemu', 4, expect_dev='sda') == []
    assert any('sda' in d for d in judge_guest(dict(f_sata, disk='missing'), 'natemu', 4, expect_dev='sda'))
    assert any('root file system' in d for d in judge_guest(dict(f_sata, root='/dev/vda1'), 'natemu', 4, expect_dev='sda'))


REBOOT = ('[    0.000000] Linux version 6.12 (a)\nlogin: \n[    0.000000] Linux version 6.12 (a)\nlogin: \n')
RESTARTED = 'natemu: cpu: x\n' + fw.RESTARTING + '\nnatemu: Power(1)\n'


def test_a_reboot_passes_and_each_missing_piece_fails():
    f = {'wrote': fw.REBOOT_MARK, 'again': fw.REBOOT_MARK}
    assert fw.judge_reboot(REBOOT, f, 0, False, RESTARTED) == []
    assert any('starts the machine again' in d for d in fw.judge_reboot(REBOOT, f, 0, False, 'natemu: Power(1)\n'))
    assert any('starts the machine again' in d for d in fw.judge_reboot(REBOOT, f, 0, False, RESTARTED + fw.RESTARTING + '\n'))
    assert any('1 kernel lines' in d for d in fw.judge_reboot(REBOOT.split('login', 1)[0], f, 0, False, RESTARTED))
    assert any('read after the restart None' in d for d in fw.judge_reboot(REBOOT, {'wrote': fw.REBOOT_MARK}, 0, False, RESTARTED))
    assert any('read after' in d for d in fw.judge_reboot(REBOOT, dict(f, again='cat: /root/reboot-mark: No such file'), 0, False, RESTARTED))
    assert any('exit status 2' in d for d in fw.judge_reboot(REBOOT, f, 2, False, RESTARTED))
    assert any('still running' in d for d in fw.judge_reboot(REBOOT, f, None, True, RESTARTED))


CHECKS = GOOD.replace('debian login: ', 'FWCHK vendor=natemu\r\nFWCHK-END-42\r\n')


def test_the_checks_mode_needs_the_result_line_after_the_kernel_not_a_login():
    text = plain(CHECKS.encode())
    assert fw.judge('cloud', text, mode='checks') == []
    assert any('login' in d for d in fw.judge('cloud', text))                       # the login mode still wants its prompt
    assert any('result line' in d for d in fw.judge('cloud', text.replace('FWCHK-END-42', 'x'), mode='checks'))
    assert any('result line' in d for d in fw.judge('cloud', 'FWCHK-END-42\n' + text.replace('FWCHK-END-42', ''), mode='checks'))
    assert any('result line' in d for d in fw.judge('cloud', plain(GOOD.encode()), mode='checks'))   # a login prompt is not one
    panic = text.replace('FWCHK vendor', '[ 0.03] Kernel panic - not syncing: IO-APIC + timer doesn\'t work!\nFWCHK vendor')
    assert any('panicked' in d and 'IO-APIC' in d for d in fw.judge('cloud', panic, mode='checks'))
    assert any('panicked' in d for d in fw.judge('cloud', plain(GOOD.encode()).replace('login', 'Kernel panic - not syncing: x\nlogin')))


def test_the_seeded_unit_runs_the_same_checks_and_powers_off():
    script, unit, target = (fw.CHECK_FILES[k] for k in ('/etc/natemu-fwcheck.sh', f'/etc/systemd/system/{fw.CHECK_UNIT}',
                                                         '/etc/systemd/system/default.target'))
    assert GUEST_SCRIPT in script and '/dev/ttyS0' in script
    assert 'DefaultDependencies=no' in unit and 'SuccessAction=poweroff-force' in unit and 'FailureAction=poweroff-force' in unit
    assert f'Requires={fw.CHECK_UNIT}' in target
    assert fw.CHECK_FILES['/boot/grub/custom.cfg'] == 'set timeout=0\n'


def test_the_checks_must_end_by_the_guests_power_off():
    assert fw.judge_power_off(0, False, 'natemu: cpu: x\nnatemu: Power(1)\n') == []
    assert any('30 s' in d for d in fw.judge_power_off(None, True, ''))
    assert fw.judge_power_off(2, False, 'natemu: Power(2)\n')
    assert fw.judge_power_off(0, False, 'natemu: cpu: x\n')



def test_the_vars_entry_is_the_esps_partition_and_the_loader(tmp_path):
    """--vars: the Boot0042 option names the GPT's EFI system partition (number, start, size, signature) and the loader."""
    import struct, uuid
    disk = tmp_path / 'disk.raw'
    esp, sig = uuid.UUID('c12a7328-f81f-11d2-ba4b-00a0c93ec93b').bytes_le, bytes(range(16))
    header = b'EFI PART' + bytes(64) + struct.pack('<QII', 2, 4, 128)
    entries = bytes(128) * 2 + esp + sig + struct.pack('<QQ', 2048, 262143) + bytes(128 - 48) + bytes(128)
    disk.write_bytes(bytes(512) + header.ljust(512, b'\0') + entries)
    opt = fw.vars_load_option(disk)
    attrs, length = struct.unpack_from('<IH', opt)
    desc = 'natemu-vars\0'.encode('utf-16-le')
    assert attrs == 1 and opt[6:6 + len(desc)] == desc and len(opt) == 6 + len(desc) + length
    path = opt[6 + len(desc):]
    assert struct.unpack_from('<BBHIQQ', path) == (4, 1, 42, 3, 2048, 260096) and path[24:40] == sig and path[40:42] == b'\2\2'
    assert path[42:46] == struct.pack('<BBH', 4, 4, 4 + 2 * 24) and path[46:-4].decode('utf-16-le') == '\\EFI\\debian\\shimx64.efi\0'
    assert path[-4:] == b'\x7f\xff\x04\x00'


def test_the_vars_judge():
    """--vars: each boot's FWVAR fields against the plan, `!X` as anything but X; natemu's end and one save per stop."""
    text = plain(b'[  1.0] x\r\nFWVAR var=absent bootcurrent=0100 bootnext=absent boot0042=absent then=reboot now=step-1\r\n'
                    b'FWVAR var=step-1 bootcurrent=4200 bootnext=absent boot0042=as-written then=poweroff now=step-2\r\n')
    got = fw.vars_fields(text)
    assert got[1]['bootcurrent'] == '4200' and got[0]['now'] == 'step-1'
    _, _, _, want, rc, stop = fw.VARS_PLAN[0]
    good = ('natemu: UEFI variables: created vm.nvram from the firmware\'s\nnatemu: UEFI variables saved to vm.nvram\n'
            'natemu: UEFI variables saved to vm.nvram\nnatemu: Power(1)\n')
    assert fw.judge_vars('A', want, got, 0, False, good, rc, stop) == []
    wrong = [dict(got[0]), dict(got[1], bootcurrent='0100')]
    assert any('bootcurrent' in d for d in fw.judge_vars('A', want, wrong, 0, False, good, rc, stop))
    assert any('saves said' in d for d in fw.judge_vars('A', want, got, 0, False, good.replace('saved to', 'x', 1), rc, stop))
    assert any('status 2' in d for d in fw.judge_vars('A', want, got, 2, False, good, rc, stop))
    found = good + 'natemu: UEFI variables: no variable store in the guest\'s memory\n'
    assert any('no variable store' in d for d in fw.judge_vars('A', want, got, 0, False, found, rc, stop))
    _, _, _, want_d, rc_d, stop_d = fw.VARS_PLAN[3]
    assert any('var=' in d for d in fw.judge_vars('D', want_d, [dict(got[1], then='poweroff')], 0, False, good.split('\n', 1)[1], rc_d, stop_d))
