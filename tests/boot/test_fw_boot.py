"""The judge and the serial text handling of tests/boot/run_fw_boot.py (cases fw-debian-*, fw-installer-*)."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)

import run_fw_boot as fw

GOOD = ('BdsDxe: loading Boot0001 "UEFI Misc Device"\r\n\x1b[2J\x1b[01;00H  GNU GRUB  version 2.12-9\r\n'
        'Loading Linux 6.12.107+deb13-amd64 ...\r\nLoading initial ramdisk ...\r\n'
        '[    0.000000] Linux version 6.12.107+deb13-amd64 (debian)\r\n'
        'debian login: ')


def test_escapes_and_carriage_returns_are_dropped():
    assert fw.plain(b'\x1b[1;1H\x1b[0mGNU GRUB\x1b[K  version\r\n') == 'GNU GRUB  version\n'


def test_a_good_cloud_boot_passes():
    assert fw.judge('cloud', fw.plain(GOOD.encode())) == []


def test_each_missing_piece_fails_the_cloud_boot():
    text = fw.plain(GOOD.encode())
    assert any('GRUB' in d for d in fw.judge('cloud', text.replace('GNU GRUB  version', 'x').replace('Loading', 'x')))
    assert any('kernel' in d for d in fw.judge('cloud', text.replace('Linux version', 'x')))
    assert any('login' in d for d in fw.judge('cloud', text.replace('login: ', 'x')))
    assert any('boot manager' in d for d in fw.judge('cloud', text.replace('BdsDxe: loading Boot', 'x')))
    assert any('login' in d for d in fw.judge('cloud', text, login='no such marker'))
    assert any('login' in d for d in fw.judge('cloud', 'login: ' + text.replace('login: ', '')))   # a login before the kernel is not one


def test_the_kernel_before_grub_fails():
    assert any('before any GRUB' in d for d in fw.judge('cloud', 'BdsDxe: loading Boot0001\n[ 0.0] Linux version 6.12\nGNU GRUB  version 2\nlogin: '))


def test_the_installer_needs_no_login():
    text = fw.plain(GOOD.encode()).replace('login: ', '')
    assert fw.judge('installer', text) == []
    assert fw.judge('installer', text.replace('Linux version', 'x')) != []


GUEST = ('echo FWCHK vendor=$(cat /sys/class/dmi/id/sys_vendor)\r\n'      # the command line's echo
         'FWCHK vendor=natemu\r\nFWCHK bios=EDK II\r\nFWCHK tables=APIC,DSDT,FACP,FACS,\r\nFWCHK nproc=4\r\n'
         'FWCHK disk=up\r\nFWCHK acpi=1\r\nFWCHK root=/dev/vda1\r\nFWCHK gas=,2,2,3,\r\nFWCHK-END-42\r\n')


def test_the_guest_checks_pass_and_each_wrong_value_fails():
    f = fw.guest_fields(fw.plain(GUEST.encode()))
    assert f['vendor'] == 'natemu' and f['tables'] == 'APIC,DSDT,FACP,FACS,'
    assert fw.judge_guest(f, 'natemu', 4) == []
    assert any('sys_vendor' in d for d in fw.judge_guest(f, 'QEMU', 4))
    assert any('nproc' in d for d in fw.judge_guest(f, 'natemu', 2))
    assert any('lacks' in d for d in fw.judge_guest(dict(f, tables='FACP,DSDT,'), 'natemu', 4))
    assert any('vda' in d for d in fw.judge_guest(dict(f, disk='missing'), 'natemu', 4))
    assert any('ACPI' in d for d in fw.judge_guest(dict(f, acpi='0'), 'natemu', 4))
    assert any('root file system' in d for d in fw.judge_guest(dict(f, root='/dev/sda1'), 'natemu', 4))
    assert any('root file system' in d for d in fw.judge_guest({k: v for k, v in f.items() if k != 'root'}, 'natemu', 4))
    assert fw.judge_guest({}, 'natemu', 4)
    assert fw.judge_guest(f, 'natemu', 4, fw.FADT_GAS['natemu']) == []
    for wrong in (',0,0,0,', ',2,2,2,', ''):        # the FADT before December 2, one size wrong, a table with no X_ registers
        assert any('FADT access sizes' in d for d in fw.judge_guest(dict(f, gas=wrong), 'natemu', 4, fw.FADT_GAS['natemu']))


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
    text = fw.plain(CHECKS.encode())
    assert fw.judge('cloud', text, mode='checks') == []
    assert any('login' in d for d in fw.judge('cloud', text))                       # the login mode still wants its prompt
    assert any('result line' in d for d in fw.judge('cloud', text.replace('FWCHK-END-42', 'x'), mode='checks'))
    assert any('result line' in d for d in fw.judge('cloud', 'FWCHK-END-42\n' + text.replace('FWCHK-END-42', ''), mode='checks'))
    assert any('result line' in d for d in fw.judge('cloud', fw.plain(GOOD.encode()), mode='checks'))   # a login prompt is not one
    panic = text.replace('FWCHK vendor', '[ 0.03] Kernel panic - not syncing: IO-APIC + timer doesn\'t work!\nFWCHK vendor')
    assert any('panicked' in d and 'IO-APIC' in d for d in fw.judge('cloud', panic, mode='checks'))
    assert any('panicked' in d for d in fw.judge('cloud', fw.plain(GOOD.encode()).replace('login', 'Kernel panic - not syncing: x\nlogin')))


def test_the_seeded_unit_runs_the_same_checks_and_powers_off():
    script, unit, target = (fw.CHECK_FILES[k] for k in ('/etc/natemu-fwcheck.sh', f'/etc/systemd/system/{fw.CHECK_UNIT}',
                                                         '/etc/systemd/system/default.target'))
    assert fw.GUEST_SCRIPT in script and '/dev/ttyS0' in script
    assert 'DefaultDependencies=no' in unit and 'SuccessAction=poweroff-force' in unit and 'FailureAction=poweroff-force' in unit
    assert f'Requires={fw.CHECK_UNIT}' in target
    assert fw.CHECK_FILES['/boot/grub/custom.cfg'] == 'set timeout=0\n'


def test_the_checks_must_end_by_the_guests_power_off():
    assert fw.judge_power_off(0, False, 'natemu: cpu: x\nnatemu: Power(1)\n') == []
    assert any('30 s' in d for d in fw.judge_power_off(None, True, ''))
    assert fw.judge_power_off(2, False, 'natemu: Power(2)\n')
    assert fw.judge_power_off(0, False, 'natemu: cpu: x\n')

