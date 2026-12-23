"""What a Linux guest booted through the firmware reports of its machine (SMBIOS, ACPI, CPUs, disk), and the judge of it."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import re

from testkit.cloud_image import CREDENTIALS
from testkit.pty_session import Session


def guest_script(dev: str = 'vda') -> str:
    """Shell snippet that prints guest system, ACPI, CPU, block-device, and rootfs facts."""
    return (
        'echo FWCHK vendor=$(cat /sys/class/dmi/id/sys_vendor); echo FWCHK bios=$(cat /sys/class/dmi/id/bios_vendor); '
        'echo FWCHK tables=$(ls /sys/firmware/acpi/tables | tr "\\n" ","); echo FWCHK nproc=$(nproc); '
        f'echo FWCHK disk=$(test -b /dev/{dev} && echo up || echo missing); echo FWCHK acpi=$(dmesg | grep -c "ACPI: RSDP"); '
        'echo FWCHK root=$(findmnt -n -o SOURCE /); '
        'echo FWCHK gas=$(for o in 151 175 211; do od -An -tu1 -j$o -N1 /sys/firmware/acpi/tables/FACP; done | tr -s " \\n" ","); '
        'echo FWCHK-END-$((40+2))'
    )


GUEST_SCRIPT = guest_script()
# The Access Size bytes of the FADT's X_PM1a_EVT_BLK, X_PM1a_CNT_BLK and X_PM_TMR_BLK (offsets 148, 172 and 208, each GAS's byte
# 3; ACPI 6.5 5.2.3.2: 2 word, 3 dword) as Linux exposes the table, by backend: natemu's firmware-boot FADT (crates/host
# boot/acpi.rs `fadt`), whose undefined (0) access sizes Windows' HAL refused with bugcheck 0x5C. QEMU's `pc` machine builds a
# revision-1 FADT, which has no X_ registers: not judged.
FADT_GAS = {'natemu': ',2,2,3,'}

VENDOR = {'qemu': 'QEMU', 'natemu': 'natemu'}          # SMBIOS system manufacturer: QEMU's own; natemu's (crates/host/src/boot/smbios.rs)


def guest_fields(text: str) -> dict:
    """The fields `GUEST_SCRIPT` printed (the command line's echo has `$(` in it and never matches)."""
    return {m[1]: m[2].strip() for m in re.finditer(r'^FWCHK (\w+)=([^$\n]*)$', text, re.M)}


def judge_guest(f: dict, vendor: str, vcpus: int, gas: str = None, expect_dev: str = 'vda') -> list:
    """U9: natemu's (or QEMU's) tables reached Linux through the firmware: the SMBIOS system vendor is the machine's (the BIOS
    vendor is OVMF's own, EDK II, whatever the machine), the ACPI tables FACP, APIC and DSDT are exposed, every CPU is online, the
    `/dev/<expect_dev>` disk is up; with `gas`, the FADT's three access sizes are those (FADT_GAS)."""
    d = []
    if not f: return ['the guest checks printed nothing (no root shell?)']
    if f.get('vendor') != vendor: d.append(f"sys_vendor {f.get('vendor')!r}, want {vendor!r}")
    have = set(filter(None, f.get('tables', '').split(',')))
    if missing := {'FACP', 'APIC', 'DSDT'} - have: d.append(f'/sys/firmware/acpi/tables lacks {sorted(missing)} (has {sorted(have)})')
    if f.get('nproc') != str(vcpus): d.append(f"nproc {f.get('nproc')!r}, want {vcpus}")
    if f.get('disk') != 'up': d.append(f'/dev/{expect_dev} is not a block device')
    if not f.get('acpi', '0').isdigit() or int(f['acpi']) < 1: d.append('the kernel log has no ACPI RSDP line')
    if not f.get('root', '').startswith(f'/dev/{expect_dev}'): d.append(f"the root file system is {f.get('root')!r}, want a partition of /dev/{expect_dev}")
    if gas is not None and f.get('gas') != gas: d.append(f"FADT access sizes {f.get('gas')!r}, want {gas!r} (X_PM1a_EVT, X_PM1a_CNT, X_PM_TMR)")
    return d


def guest_checks(s: Session, expect_dev: str = 'vda') -> None:
    """Log in as root (the password is the credential testkit.cloud_image.seed_first_boot wrote) and run guest_script(expect_dev)."""
    s.send('root\r', 0, key=0)              # each send is followed by a wait for its answer: no pause of its own
    if not s.expect(r'Password: ', 60): s.mark('no Password: prompt'); return
    s.send(CREDENTIALS['passwd.plaintext-password.root'] + '\r', 0, key=0)
    if not s.expect(r'[#$] $', 120): s.mark('no shell prompt'); return
    s.send(guest_script(expect_dev) + '\r', 0, key=0)
    s.expect(r'FWCHK-END-42', 120)
    s.mark('guest checks done')
