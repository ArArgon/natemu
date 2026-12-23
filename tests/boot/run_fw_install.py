#!/usr/bin/env python3
"""An installer run to its end under QEMU with the stock OVMF as ROM, then a fresh boot of the installed disk (OVMF plan stage 5,
experiment S5a: is persistent variable storage needed for M3's exit?).

The driver FwInstall; a case's `params` say the distribution, the backend and the rest (family.toml).

`--backend natemu` (plan stage 4, D1) runs both launches under natemu's UEFI boot instead (the 24 MHz image,
NATEMU_INPUT_OVMF_24MHZ, the case's launch file with `machine.on_reset = "exit"` as QEMU's `-no-reboot`) with one variables
file for the VM (`[boot.uefi] nvram`, DIR/vm.nvram): natemu creates it at the installation's start and saves the firmware's
variables into it when the installer's reboot ends the run, so the boot entry the installer wrote is there at the second
launch, which must boot the installed system by it (case fw-install-debian-noremovable-natemu: no removable-media loader).
`--guest-checks` then logs in at that login prompt as root and checks the machine as the fw-debian cases do
(firmware_guest.GUEST_SCRIPT: SMBIOS vendor, nproc, root on /dev/vda, ...): result `<case>/guest`. `--net` gives the VM a NIC
(natemu's slirp NAT, QEMU's user network) and answers that install from the distribution's own mirrors: a network install,
not reproducible (the mirrors change); its cases are labelled so.

The reference only: the pinned QEMU 11.1.2 (NATEMU_QEMU_SYSTEM) under TCG, machine `pc`, `-bios OVMF.fd` (NATEMU_INPUT_OVMF):
the image is ROM, so OVMF keeps its variables in RAM and loses them at power-off (finding U13), exactly natemu's situation.
2 GiB, no network device, COM1 the console, `-no-reboot` (the installer's reboot ends QEMU).

1. Install. The ISO is a READ-ONLY virtio-blk disk (no CD-ROM device: natemu has none; `--iso-device cdrom` puts it on an IDE
   CD-ROM instead, only to document a difference), then a fresh empty sparse target disk (10 GiB raw, virtio-blk), then a small
   read-only seed disk with the answers (below). The run types the installer's kernel line at GRUB's command line, as
   fw-installer-qemu does, with a serial console, and waits until QEMU ends by itself (the installer's reboot).
   - debian (13.7.0 netinst, NATEMU_INPUT_DEBIAN_NETINST): the answers are a preseed file (`preseed()`), offline from the ISO
     alone (no network, no mirror, no tasks). The seed disk is a raw newc cpio holding /preseed.cfg, which GRUB loads as a
     second initrd by block list (`initrd /install.amd/initrd.gz (hdN)0+K`): debian-installer reads /preseed.cfg from its
     initrd at start. No file system, no tool.
2. The ESP the installer wrote, listed from the target disk (GPT or MBR, then FAT12/16/32, read here): DIR/esp.txt.
3. A SECOND launch with the target disk alone and new (empty) RAM variables: does OVMF boot the installed system (its
   removable-media path \\EFI\\BOOT\\BOOTX64.EFI, the only one a firmware without the installer's boot entry tries) to a
   login prompt on COM1? If not, the run records the boot manager's words: this OVMF says "No bootable option or device was
   found" and, after a key, lists its Boot Manager Menu (recorded). Should it end in its shell instead, the run starts the
   distribution's own loader from the shell (`FS0:\\EFI\\<dir>\\shimx64.efi`) as a diagnostic.

Results (DIR/results.json): `<case>/install` (the installer ended by itself after its last step), `<case>/fresh-boot` (the
installed disk reached a login prompt with no variables: the answer S5a asks, judged against `--expect-fresh-boot`;
`no-login` needs the firmware's own "no bootable option" or its shell, not merely the lack of a login), and,
when the shell came up, `<case>/shell-launch` (recorded, not judged). DIR/summary.json has the answers and times; each launch's
COM1 log and what the run typed are in DIR/install/ and DIR/boot/ (serial.log, transcript.txt). At the end, pass or fail, the
run's temporaries are deleted (owner): the target disk, the seed disk and its answers file, natemu's variables file; only logs,
COM1 and results stay. --keep-disk, or a framework run that keeps outputs (TESTKIT_KEEP_OUTPUTS=1), keeps them."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import json, os, re, struct, time, uuid
import copy, dataclasses, types
from dataclasses import dataclass

from testkit.launchfile import LaunchFile
from firmware_guest import FADT_GAS, VENDOR, guest_checks, guest_fields, judge_guest
from testkit.cloud_image import CREDENTIALS
from testkit.pty_session import NatemuCmd, Session, cmd_text, plain
from testkit import artifacts
from testkit.driver import Check, Driver, Group, build

RAM_MIB = 2048
TARGET_BYTES = 10 << 30
ROOT_PASSWORD = CREDENTIALS['passwd.plaintext-password.root']


# --- the answers -------------------------------------------------------------------------------------------------------

def preseed(removable: bool | None = None, net: bool = False) -> str:
    """Debian 13's installer, offline from the netinst ISO: no network, no mirror, no tasks, the whole target disk (vdb) in
    one ext4 partition plus the ESP and swap (partman's `atomic` recipe), GRUB as the installer installs it by default
    (`grub-installer/force-efi-extra-removable` is set only by `removable`: S5a asks what the default does).
    `net`: the network install instead (DHCP on the VM's NIC, Debian's own mirror deb.debian.org with its security and
    updates services, the `standard` task and the upgrades the mirror has): what a user with a network gets. Not
    reproducible: the mirror changes."""
    if net:
        network = ['d-i netcfg/enable boolean true', 'd-i netcfg/choose_interface select auto', 'd-i netcfg/dhcp_timeout string 60']
        mirror = ['d-i mirror/country string manual', 'd-i mirror/http/hostname string deb.debian.org',
                  'd-i mirror/http/directory string /debian', 'd-i mirror/http/proxy string', 'd-i apt-setup/use_mirror boolean true',
                  'd-i apt-setup/services-select multiselect security, updates']
        tasks = ['tasksel tasksel/first multiselect standard', 'd-i pkgsel/run_tasksel boolean true', 'd-i pkgsel/upgrade select safe-upgrade']
    else:
        network = ['d-i netcfg/enable boolean false']
        mirror = ['d-i apt-setup/use_mirror boolean false', 'd-i apt-setup/no_mirror boolean true', 'd-i apt-setup/services-select multiselect']
        tasks = ['tasksel tasksel/first multiselect', 'd-i pkgsel/run_tasksel boolean false', 'd-i pkgsel/upgrade select none']
    return '\n'.join([
        'd-i debian-installer/locale string en_US.UTF-8',
        'd-i debian-installer/language string en',
        'd-i debian-installer/country string US',
        'd-i keyboard-configuration/xkb-keymap select us',
        *network,
        'd-i netcfg/hostname string s5a',
        'd-i netcfg/get_hostname string s5a',
        'd-i netcfg/get_domain string',
        'd-i hw-detect/load_firmware boolean false',
        'd-i passwd/root-login boolean true',
        f'd-i passwd/root-password password {ROOT_PASSWORD}',
        f'd-i passwd/root-password-again password {ROOT_PASSWORD}',
        'd-i passwd/make-user boolean false',
        'd-i user-setup/allow-password-weak boolean true',
        'd-i clock-setup/utc boolean true',
        'd-i time/zone string UTC',
        'd-i clock-setup/ntp boolean false',
        'd-i partman-auto/disk string /dev/vdb',
        'd-i partman-auto/method string regular',
        'd-i partman-auto/choose_recipe select atomic',
        'd-i partman-partitioning/confirm_write_new_label boolean true',
        'd-i partman-partitioning/choose_label select gpt',
        'd-i partman-partitioning/default_label string gpt',
        'd-i partman/choose_partition select finish',
        'd-i partman/confirm boolean true',
        'd-i partman/confirm_nooverwrite boolean true',
        'd-i partman-efi/non_efi_system boolean true',
        'd-i partman-lvm/device_remove_lvm boolean true',
        'd-i partman-md/device_remove_md boolean true',
        *mirror,
        'd-i apt-setup/cdrom/set-first boolean false',
        'd-i apt-setup/cdrom/set-next boolean false',
        'd-i apt-setup/cdrom/set-failed boolean false',
        'd-i apt-setup/non-free-firmware boolean false',
        'd-i apt-setup/disable-cdrom-entries boolean true',
        'd-i base-installer/kernel/image string linux-image-amd64',
        *tasks,
        'd-i pkgsel/update-policy select none',
        'd-i pkgsel/updatedb boolean false',
        'popularity-contest popularity-contest/participate boolean false',
        'd-i grub-installer/only_debian boolean true',
        'd-i grub-installer/with_other_os boolean false',
        *([f'd-i grub-installer/force-efi-extra-removable boolean {str(removable).lower()}'] if removable is not None else []),
        'd-i grub-installer/bootdev string /dev/vdb',      # `default` is the first disk, the read-only ISO: grub-install fails there
        'd-i cdrom-detect/eject boolean false',
        'd-i finish-install/reboot_in_progress note',
        ''])


def newc(files: dict) -> bytes:
    """A newc ("070701") cpio archive of regular files {name: bytes}, as the kernel's initramfs unpacker reads it."""
    out, ino = bytearray(), 1
    for name, data, mode in [*((n, d, 0o100644) for n, d in files.items()), ('TRAILER!!!', b'', 0)]:
        nb = name.encode() + b'\0'
        hdr = '070701' + ''.join(f'{v:08x}' for v in (ino, mode, 0, 0, 1, 0, len(data), 0, 0, 0, 0, len(nb), 0))
        out += hdr.encode() + nb; out += b'\0' * (-len(out) % 4)
        out += data; out += b'\0' * (-len(out) % 4)
        ino += 1
    return bytes(out)


def fat12_image(label: str, files: dict) -> bytes:
    """A 1,440 KiB FAT12 volume (the 3.5-inch floppy's layout) labelled `label`, with the files {name: bytes} in its root folder,
    each under its long (VFAT) name: what blkid and Linux's vfat read (Anaconda's OEMDRV)."""
    bps, total, rsvd, nfats, fatsz, rootent = 512, 2880, 1, 2, 9, 224
    img = bytearray(total * bps)
    img[0:11] = b'\xeb\x3c\x90MSWIN4.1'
    struct.pack_into('<HBHBHHBHHHII', img, 11, bps, 1, rsvd, nfats, rootent, total, 0xF0, fatsz, 18, 2, 0, 0)
    img[38], img[39:43], img[43:54], img[54:62], img[510:512] = 0x29, b'S5a\0', label.upper().ljust(11)[:11].encode(), b'FAT12   ', b'\x55\xaa'
    fat, root, data_sec, nxt = {0: 0xFF0, 1: 0xFFF}, bytearray(), rsvd + nfats * fatsz + rootent * 32 // bps, 2
    root += label.upper().ljust(11)[:11].encode() + bytes([0x08]) + bytes(20)
    for i, (name, data) in enumerate(files.items()):
        short = f'FILE{i:04d}   '.encode()
        ck = 0
        for c in short: ck = (((ck & 1) << 7) + (ck >> 1) + c) & 0xFF
        u = name.encode('utf-16-le') + b'\0\0'
        u += b'\xff' * (-len(u) % 26)
        parts = [u[k:k + 26] for k in range(0, len(u), 26)]
        for seq in range(len(parts), 0, -1):
            c = parts[seq - 1]
            root += bytes([seq | (0x40 if seq == len(parts) else 0)]) + c[0:10] + bytes([0x0F, 0, ck]) + c[10:22] + b'\0\0' + c[22:26]
        n = max(1, -(-len(data) // bps))
        root += short + bytes([0x20]) + bytes(14) + struct.pack('<HI', nxt if data else 0, len(data))
        if data:
            for k in range(n): fat[nxt + k] = nxt + k + 1 if k < n - 1 else 0xFFF
            off = (data_sec + nxt - 2) * bps; img[off:off + len(data)] = data
            nxt += n
    if len(root) > rootent * 32 or (data_sec + nxt - 2) > total: raise ValueError('the seed files do not fit a 1,440 KiB FAT12 volume')
    table = bytearray(fatsz * bps)
    for c, v in fat.items():
        o = c + c // 2
        w = int.from_bytes(table[o:o + 2], 'little')
        w = (w & 0x000F) | (v << 4) if c & 1 else (w & 0xF000) | v
        table[o:o + 2] = w.to_bytes(2, 'little')
    for k in range(nfats): img[(rsvd + k * fatsz) * bps:(rsvd + (k + 1) * fatsz) * bps] = table
    r0 = (rsvd + nfats * fatsz) * bps; img[r0:r0 + len(root)] = root
    return bytes(img)


# --- the ESP, read from the target disk ----------------------------------------------------------------------------------

ESP_GUID = uuid.UUID('C12A7328-F81F-11D2-BA4B-00A0C93EC93B').bytes_le


def _u16(b, o): return int.from_bytes(b[o:o + 2], 'little')
def _u32(b, o): return int.from_bytes(b[o:o + 4], 'little')


def esp_offset(f) -> int:
    """The ESP's byte offset: the GPT entry of type C12A7328-... or the MBR entry of type EFH."""
    f.seek(512); hdr = f.read(92)
    if hdr[:8] == b'EFI PART':
        lba, n, size = int.from_bytes(hdr[72:80], 'little'), _u32(hdr, 80), _u32(hdr, 84)
        f.seek(lba * 512); raw = f.read(n * size)
        for i in range(n):
            e = raw[i * size:(i + 1) * size]
            if e[:16] == ESP_GUID: return int.from_bytes(e[32:40], 'little') * 512
        raise ValueError('the GPT has no EFI system partition')
    f.seek(0); mbr = f.read(512)
    if mbr[510:512] != b'\x55\xaa': raise ValueError('no GPT and no MBR on the disk (nothing was installed?)')
    for i in range(4):
        p = mbr[446 + 16 * i:462 + 16 * i]
        if p[4] == 0xEF: return _u32(p, 8) * 512
    raise ValueError('the MBR has no EFI system partition (type EFH)')


class Fat:
    """A read-only FAT12/16/32 volume at byte offset `off` of the open file `f`."""

    def __init__(self, f, off: int):
        self.f, self.off = f, off
        f.seek(off); b = f.read(512)
        self.bps, self.spc, rsvd, nfats, rootent = _u16(b, 11), b[13], _u16(b, 14), b[16], _u16(b, 17)
        total, fatsz = _u16(b, 19) or _u32(b, 32), _u16(b, 22) or _u32(b, 36)
        if not self.bps or not self.spc or not fatsz: raise ValueError('the ESP has no FAT boot sector')
        self.root_sec, rootsecs = rsvd + nfats * fatsz, (rootent * 32 + self.bps - 1) // self.bps
        self.data_sec = self.root_sec + rootsecs
        clusters = (total - self.data_sec) // self.spc
        self.bits = 12 if clusters < 4085 else 16 if clusters < 65525 else 32
        self.root_clus, self.rootsecs = (_u32(b, 44) if self.bits == 32 else None), rootsecs
        f.seek(off + rsvd * self.bps); self.fat = f.read(fatsz * self.bps)

    def _next(self, c: int) -> int | None:
        if self.bits == 12:
            v = _u16(self.fat, c + c // 2); v = v >> 4 if c & 1 else v & 0xFFF
            return None if v >= 0xFF8 or v < 2 else v
        if self.bits == 16:
            v = _u16(self.fat, 2 * c); return None if v >= 0xFFF8 or v < 2 else v
        v = _u32(self.fat, 4 * c) & 0x0FFFFFFF; return None if v >= 0x0FFFFFF8 or v < 2 else v

    def _chain(self, c: int) -> bytes:
        out, n = bytearray(), 0
        while c is not None and n < len(self.fat):
            self.f.seek(self.off + (self.data_sec + (c - 2) * self.spc) * self.bps); out += self.f.read(self.spc * self.bps)
            c, n = self._next(c), n + 1
        return bytes(out)

    def _entries(self, data: bytes):
        lfn = []
        for i in range(0, len(data) - 31, 32):
            e = data[i:i + 32]
            if e[0] == 0: return
            if e[0] == 0xE5: lfn = []; continue
            if e[11] == 0x0F:
                part = (e[1:11] + e[14:26] + e[28:32]).decode('utf-16-le', 'replace').split('\x00')[0].replace('￿', '')
                lfn = [part] if e[0] & 0x40 else lfn + [part]     # the last part comes first, ordinal 40H set
                continue
            if e[11] & 0x08: lfn = []; continue          # the volume label
            base, ext = e[0:8].decode('ascii', 'replace').rstrip(), e[8:11].decode('ascii', 'replace').rstrip()
            if e[12] & 0x08: base = base.lower()
            if e[12] & 0x10: ext = ext.lower()
            name = ''.join(reversed(lfn)) if lfn else base + ('.' + ext if ext else '')
            lfn = []
            if name in ('.', '..'): continue
            yield name, bool(e[11] & 0x10), (_u16(e, 20) << 16) | _u16(e, 26), _u32(e, 28)

    def walk(self, data: bytes | None = None, prefix: str = '', depth: int = 0):
        if data is None:
            if self.root_clus is not None: data = self._chain(self.root_clus)
            else: self.f.seek(self.off + self.root_sec * self.bps); data = self.f.read(self.rootsecs * self.bps)
        for name, is_dir, clus, size in self._entries(data):
            path = prefix + '\\' + name
            if is_dir:
                yield path + '\\', None
                if depth < 8 and clus >= 2: yield from self.walk(self._chain(clus), path, depth + 1)
            else: yield path, size


def list_esp(disk: pathlib.Path) -> list:
    """[(path, size or None for a folder)] of the ESP on `disk`."""
    with open(disk, 'rb') as f:
        return list(Fat(f, esp_offset(f)).walk())


# --- the distributions ---------------------------------------------------------------------------------------------------

class Debian:
    name, iso_env, iso_file = 'debian', 'NATEMU_INPUT_DEBIAN_NETINST', 'netinst.iso'
    loader_dir, entry = 'debian', 'debian'          # the ESP folder; the boot entry's description (grub-install's --bootloader-id)

    def seed(self, work: pathlib.Path) -> pathlib.Path:
        (work / 'preseed.cfg').write_text(preseed(self.removable, self.net))
        data = newc({'preseed.cfg': (work / 'preseed.cfg').read_bytes()})
        data += b'\0' * (-len(data) % 512)
        p = work / 'seed.cpio'; p.write_bytes(data)
        return p

    def drive(self, s, seed: pathlib.Path, timeout: float) -> list:
        """GRUB's command line (its menu has no serial console): find the seed disk (the one whose first sector reads as a
        newc header), then the installer's kernel with a serial console (and the same console for the installed system, after
        `---`) and the preseed cpio as a second initrd."""
        if (e := grub_prompt(s, timeout)): return e
        dev = None
        for d in ('hd2', 'hd1', 'hd3', 'hd0'):
            s.send(f'cat ({d})0+1\r', 1.0)
            if not s.expect(r'grub> ', 30): return [f'no grub> prompt after cat ({d})0+1']
            if '070701' in s.text()[-3000:].split(f'cat ({d})0+1')[-1]: dev = d; break
        if not dev: return ['GRUB finds no disk whose first sector is the seed cpio (hd0-hd3)']
        s.mark(f'seed disk is ({dev})')
        sectors = seed.stat().st_size // 512
        return grub_boot(s, 'linux /install.amd/vmlinuz console=ttyS0,115200n8 priority=critical --- console=ttyS0,115200n8',
                         f'initrd /install.amd/initrd.gz ({dev})0+{sectors}')

    # The installer's last steps (its progress screens' titles) and the kernel's reboot line.
    finished_re = r'Finishing the installation'
    reboot_re = r'reboot: Restarting system|reboot: Power down'


def grub_prompt(s, timeout: float) -> list:
    """The ISO's GRUB menu on COM1 (through OVMF's console), then its command line (`c`)."""
    if not s.expect(r'GRUB\s+version', timeout): return ['no GRUB menu on COM1']      # Debian: "GNU GRUB  version"; Fedora: "GRUB version"
    s.mark('GRUB menu seen'); s.send('c', 1.5)
    if not s.expect(r'grub> ', 30): return ['no grub> prompt after c']
    return []


def grub_boot(s, linux: str, initrd: str) -> list:
    """At GRUB's prompt: the kernel line, the initrd line (loading takes a while under TCG), `boot`."""
    for line, wait in ((linux, 60), (initrd, 240)):
        s.send(line + '\r', 0.5)
        if not s.expect(r'grub> ', wait): return [f'no grub> prompt after {line!r}']
    s.send('boot\r', 0.5)
    return []


def iso_label(iso: pathlib.Path) -> str:
    """The ISO 9660 volume identifier (the primary volume descriptor at 8000H, bytes 40-71)."""
    with open(iso, 'rb') as f:
        f.seek(0x8000); pvd = f.read(72)
    if pvd[1:6] != b'CD001': raise ValueError(f'{iso} has no ISO 9660 primary volume descriptor')
    return pvd[40:72].decode('ascii').strip()


def kickstart(net: bool = False) -> str:
    """Fedora Server's kickstart (Anaconda), offline from the DVD (the repository on the ISO disk, `inst.repo`): command-line
    mode (it stops on a missing answer instead of asking), the 10 GiB disk alone (found by its size in %pre: the ISO and seed
    disks are not touched), automatic plain partitions, @core only, root's password, the boot loader as Anaconda installs it.
    `net`: the packages from Fedora's mirrors instead (the release and updates repositories by mirror list, DHCP on the VM's
    NIC; stage 2 still from the DVD): a network install. Not reproducible: the mirrors change."""
    rel = 'https://mirrors.fedoraproject.org/mirrorlist?arch=x86_64&repo='
    return '\n'.join([
        'cmdline',
        *([f'url --mirrorlist="{rel}fedora-45"', f'repo --name=updates --mirrorlist="{rel}updates-released-f45"'] if net else []),
        'lang en_US.UTF-8',
        'keyboard us',
        'timezone UTC --utc',
        f'rootpw --plaintext {ROOT_PASSWORD}',
        'network --hostname=s5a' + (' --bootproto=dhcp --activate' if net else ''),
        'firstboot --disable',
        'skipx',
        '%include /tmp/s5a-disk.ks',
        'zerombr',
        'clearpart --all --initlabel',
        'autopart --type=plain --nohome',
        'bootloader --append="console=ttyS0,115200n8"',
        'reboot',
        '%pre',
        f'for d in /sys/block/vd*; do [ "$(cat $d/size)" = "{TARGET_BYTES // 512}" ] && echo "ignoredisk --only-use=${{d##*/}}" > /tmp/s5a-disk.ks; done',
        '%end',
        '%packages',
        '@core',
        '%end',
        ''])


class Fedora:
    name, iso_env, iso_file = 'fedora', 'NATEMU_INPUT_FEDORA_SERVER', 'server-dvd.iso'
    loader_dir, entry = 'fedora', 'Fedora'          # the ESP folder; the boot entry Anaconda writes (efibootmgr --label Fedora)
    finished_re = r'(?i:installation complete|Installing boot ?loader|Performing post-installation setup tasks)'
    reboot_re = r'reboot: Restarting system|reboot: Power down'

    def seed(self, work: pathlib.Path) -> pathlib.Path:
        """The kickstart on a FAT volume labelled OEMDRV (also named by inst.ks)."""
        (work / 'ks.cfg').write_text(kickstart(self.net))
        p = work / 'seed.img'; p.write_bytes(fat12_image('OEMDRV', {'ks.cfg': kickstart(self.net).encode()}))
        return p

    def drive(self, s, seed: pathlib.Path, timeout: float) -> list:
        """Anaconda's kernel with the DVD's repository on the ISO disk (by its volume label), the kickstart from OEMDRV, a
        serial console."""
        if (e := grub_prompt(s, timeout)): return e
        label = iso_label(self.iso).replace(' ', '\\x20')
        src = f'inst.stage2=hd:LABEL={label} ip=dhcp' if self.net else f'inst.repo=hd:LABEL={label}'
        return grub_boot(s, f'linux /images/pxeboot/vmlinuz {src} inst.ks=hd:LABEL=OEMDRV:/ks.cfg '
                            'console=ttyS0,115200n8 inst.notmux',
                         'initrd /images/pxeboot/initrd.img')


DISTROS = {'debian': Debian, 'fedora': Fedora}


# --- the runs ------------------------------------------------------------------------------------------------------------

def qemu(args, ovmf: pathlib.Path, disks: list) -> list:
    """disks: [(path, readonly, kind)], kind 'virtio' or 'cdrom' (an IDE CD-ROM, only for --iso-device cdrom)."""
    q = os.environ.get('NATEMU_QEMU_SYSTEM')
    if not q: raise SystemExit('NATEMU_QEMU_SYSTEM is not set: the framework gives the pinned QEMU build')
    cmd = [q, '-accel', 'tcg,thread=multi', '-cpu', 'max,-pcid,-smap', '-smp', str(args.vcpus), '-m', str(RAM_MIB), '-machine', 'pc',
           '-display', 'none', '-nodefaults', '-monitor', 'none', '-serial', 'stdio', '-no-reboot', '-bios', str(ovmf)]
    for i, (path, ro, kind) in enumerate(disks):
        if kind == 'cdrom':
            cmd += ['-drive', f'file={path},format=raw,if=none,id=d{i},media=cdrom,readonly=on', '-device', f'ide-cd,drive=d{i}']
        else:
            cmd += ['-drive', f'file={path},format=raw,if=none,id=d{i},cache=writeback,aio=threads' + (',readonly=on' if ro else ''),
                    '-device', f'virtio-blk-pci,drive=d{i}']
    if args.net: cmd += ['-netdev', 'user,id=n0', '-device', 'virtio-net-pci,netdev=n0']
    return cmd


def natemu(args, ovmf: pathlib.Path, disks: list, work: pathlib.Path, tag: str) -> NatemuCmd:
    """natemu's UEFI boot of `disks` (virtio-PCI or SATA CD-ROM, in order) with the VM's variables file: the case's launch
    (a reset ends the run there: `machine.on_reset = "exit"`) with the firmware, the vCPUs, the disks and, with --net, the NIC."""
    lf = LaunchFile.load(args.launch).set('boot.uefi.image', str(ovmf)).set('boot.uefi.nvram', str(work / 'vm.nvram')).set('machine.vcpus', args.vcpus)
    lf.table['disk'] = []
    for i, (path, ro, kind) in enumerate(disks):
        if kind == 'cdrom':
            lf.table['disk'].append({'id': f'd{i}', 'path': str(path), 'media': 'cdrom'})
        elif kind == 'virtio':
            lf.table['disk'].append({'id': f'd{i}', 'path': str(path), **({'readonly': True} if ro else {})})
        else:
            raise SystemExit(f'unknown disk kind {kind!r}')
    if args.net: lf.table['nic'] = [{'id': 'net0'}]                # slirp: the host's network, NAT
    return NatemuCmd(args.stub, lf)


def vm(args, ovmf: pathlib.Path, disks: list, work: pathlib.Path, tag: str) -> list:
    return natemu(args, ovmf, disks, work, tag) if args.backend == 'natemu' else qemu(args, ovmf, disks)


def launch(cmd, work: pathlib.Path, tag: str):
    (work / f'{tag}.command.txt').write_text(cmd_text(cmd) + '\n')
    print(f'{tag}:', cmd_text(cmd), flush=True)
    sub = work / tag; sub.mkdir(exist_ok=True)
    return Session(cmd, sub)


DIALOG_STALL = 180        # seconds a critical dialog ([!!]: an answer the preseed did not give, a failed step) may stand silent


def wait_exit(s, cap: float, stall: float) -> str:
    """Pump COM1 until QEMU ends by itself ('exited'), `cap` seconds pass ('cap') or COM1 is silent for `stall` ('stall'), or
    for DIALOG_STALL with a critical dialog on the screen ('dialog')."""
    end, last, n = time.time() + cap, time.time(), len(s.raw)
    while time.time() < end:
        if s.p.poll() is not None:
            while s.pump(0.2): pass
            return 'exited'
        s.pump(2.0)
        if len(s.raw) != n: n, last = len(s.raw), time.time()
        elif time.time() - last > DIALOG_STALL and '[!!]' in s.text()[-3000:]: return 'dialog'
        elif time.time() - last > stall: return 'stall'
    return 'cap'


TITLE = re.compile(r'\[!+\] ([^\n]+?)\s+t?q{2,}|^ *[┌]┤ \[!+\] (.+?) ├', re.M)


def dialog_titles(text: str) -> list:
    """debian-installer's dialog titles ("[!] Partition disks"), in order, each once in a row."""
    out = []
    for m in TITLE.finditer(re.sub(r'\(0|\(B', '', text)):
        t = (m[1] or m[2] or '').strip()
        if t and (not out or out[-1] != t): out.append(t)
    return out


def tail(text: str, n: int = 4000) -> str:
    return '\n'.join(l for l in text.splitlines() if l.strip())[-n:]


def install(args, d, ovmf, iso, target, seed, work) -> dict:
    disks = [(iso, True, args.iso_device), (target, False, 'virtio'), (seed, True, 'virtio')]
    s = launch(vm(args, ovmf, disks, work, 'install'), work, 'install')
    t0 = time.time()
    try:
        diffs = d.drive(s, seed, args.grub_timeout)
        how = wait_exit(s, args.install_cap, args.stall) if not diffs else 'drive'
    finally:
        rc = s.close()
    secs = time.time() - t0
    text = s.text()
    titles = dialog_titles(text)
    (work / 'install.dialogs.txt').write_text('\n'.join(titles) + '\n')
    if not diffs:
        if how != 'exited': diffs.append(f'the installer did not end by itself ({how} after {secs:.0f} s); last dialog {titles[-1:]!r}')
        if not re.search(d.finished_re, text): diffs.append(f'COM1 never showed the installer\'s last step ({d.finished_re!r})')
        if not re.search(d.reboot_re, text): diffs.append(f'no reboot line from the kernel at the end ({d.reboot_re!r})')
    (work / 'install.tail.txt').write_text(tail(text) + '\n')
    if args.backend == 'natemu' and not diffs:
        err = (work / 'install' / 'stderr.log').read_text(errors='replace')
        # the installer's reboot is a guest reset, which ends the run (on_reset = exit): status 2 and natemu's Power(2)
        if rc != 2 or 'natemu: Power(2)' not in err:
            diffs.append(f'the installation did not end by the guest\'s reset: status {rc}, ' + ' | '.join(err.splitlines()[-3:])[:300])
        if 'natemu: UEFI variables saved to' not in err:
            diffs.append('natemu did not save the variables when the installer\'s reboot ended the run: '
                         + ' | '.join(l for l in err.splitlines() if 'UEFI variables' in l)[:300])
    return {'diffs': diffs, 'seconds': round(secs), 'end': how, 'rc': rc, 'dialogs': titles[-12:]}


NO_BOOT_RE = r'BdsDxe: No bootable option or device was found'     # this OVMF build does not fall to its shell by itself
# The installed system's getty on COM1 ("s5a login: "). Its kernel boots `quiet` (Debian's default), so there may be no
# "Linux version" line before it; the hostname is the one the answers set, so the installer's own screens never match.
LOGIN_RE = r'\bs5a(?:\.\S+)? login: '
BOOT_LINE = r'BdsDxe: (?:loading|starting|failed)[^\n]*'
# Operating system commands (ESC ] ... BEL or ST):Fedora 45's systemd marks each shell command with one (OSC 3008) on
# the line of the command's first output, which testkit.pty_session.plain() leaves in place.
OSC = re.compile(rb'\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)')


def answer_ok(reached: str, expect: str) -> bool:
    """Is the fresh boot's end the answer `expect`? `login`: a login prompt. `no-login`: the firmware said it has nothing to
    boot (its words, or its shell); a VM that ended ('exited') or said nothing in time ('cap') answers neither."""
    return reached == 'login' if expect == 'login' else reached in ('no bootable option', 'shell')


def fresh_boot(args, d, ovmf, target, work, esp: list) -> dict:
    """The target disk alone, new RAM variables (natemu: the VM's variables file): the firmware's boot lines, a login prompt (booted) or the shell (not)."""
    s = launch(vm(args, ovmf, [(target, False, 'virtio')], work, 'boot'), work, 'boot')
    t0, out = time.time(), {}
    try:
        got = None
        end = time.time() + args.boot_cap
        while time.time() < end and s.p.poll() is None:
            s.pump(1.0)
            t = s.text()
            if re.search(LOGIN_RE, t):
                got = 'login'
                if args.guest_checks:
                    s.pos, k = len(t), len(s.raw); guest_checks(s)
                    out['guest'] = guest_fields(plain(OSC.sub(b'', s.raw[k:])))
                break
            if re.search(r'Shell> ', t): got = 'shell'; break
            if re.search(NO_BOOT_RE, t): got = 'no bootable option'; break
        out['reached'] = got or ('exited' if s.p.poll() is not None else 'cap')
        out['seconds'] = round(time.time() - t0)
        if got == 'no bootable option':
            # OVMF waits for a key, then shows its Boot Manager Menu: what it would offer a user at the console.
            k0 = len(s.text()); s.send('\r', 1.0); s.settle(15)
            seen = re.findall(r'(?:UEFI|EFI) [A-Za-z][\w ()-]{2,60}', s.text()[k0:])
            out['boot_manager'] = sorted(set(x.strip() for x in seen), key=seen.index)[:12]
        if got == 'shell':
            loaders = [p for p, sz in esp if sz and re.fullmatch(rf'\\EFI\\{d.loader_dir}\\(shim|grub)x64\.efi', p, re.I)]
            loaders.sort(key=lambda p: 'shim' not in p.lower())
            out['shell_tried'] = loaders[:1]
            if loaders:
                time.sleep(2.0); s.send('map -r\r', 3.0); s.expect(r'Shell> ', 30)
                s.send('FS0:\r', 2.0); s.expect(r'FS0:\\> ', 30)
                s.send(loaders[0] + '\r', 1.0)
                k0 = len(s.text())
                end = time.time() + args.boot_cap
                while time.time() < end and s.p.poll() is None:
                    s.pump(1.0)
                    if re.search(LOGIN_RE, s.text()[k0:]): out['shell_launch'] = 'login'; break
                else: out['shell_launch'] = 'no login prompt'
                out.setdefault('shell_launch', 'no login prompt')
    finally:
        s.close()
    text = s.text()
    out['firmware_lines'] = sorted(set(re.findall(BOOT_LINE, text)), key=text.find)[:12]
    (work / 'boot.tail.txt').write_text(tail(text) + '\n')
    return out


def case_name(args) -> str:
    return f'fw-install-{args.distro}' + ('-noremovable' if args.removable == 'no' else '') + ('-net' if args.net else '') + f'-{args.backend}' + ('-cdrom' if args.iso_device == 'cdrom' else '')


class FwInstall(Driver):
    @dataclass
    class Params:
        distro: str                             # debian or fedora
        backend: str = 'qemu'                   # qemu or natemu
        vcpus: int = 2
        iso_device: str = 'virtio'              # virtio or cdrom
        expect_fresh_boot: str = 'login'        # the answer the fresh boot (no variables) must give: login or no-login
        grub_timeout: int = 600                 # seconds to the ISO's GRUB menu
        install_cap: int = 6000                 # seconds the installation may take
        stall: int = 1200                       # seconds of COM1 silence that end the installation as stuck
        boot_cap: int = 600                     # seconds to a login prompt or the shell on the fresh boot
        removable: str = 'default'              # debian: default, yes or no (the EFI removable media path)
        guest_checks: bool = False              # at the fresh boot's login prompt, log in as root and check the machine
        net: bool = False                       # a NIC on the host's network and the distribution's own mirror
        keep_disk: bool = False                 # keep the target disk, the seed disk and the variables file

    def groups(self, ctx, case):
        name = case_name(case.params)
        checks = ('install', 'fresh-boot', *(('guest',) if case.params.guest_checks else ()), 'shell-launch')
        yield Group(name, tuple(f'{name}/{c}' for c in checks))

    def run(self, ctx, case, group):
        args = types.SimpleNamespace(**dataclasses.asdict(case.params))
        work = ctx.out / 'vm'; work.mkdir(parents=True, exist_ok=True)
        args.launch = args.stub = None
        if args.backend == 'natemu':
            args.stub = artifacts.natemu().stub
            lf = copy.deepcopy(case.launch).set('engine.fexc', str(ctx.need('fexc'))).set('engine.runtime', str(build('natemu')[1]))
            args.launch = lf.save(ctx.out / 'natemu-launch.toml')
        d = DISTROS[args.distro]()
        d.removable = {'default': None, 'yes': True, 'no': False}[args.removable]
        d.net = args.net
        ovmf = ctx.need('ovmf-24mhz' if args.backend == 'natemu' else 'ovmf') / 'OVMF.fd'
        media = {'debian': 'debian-netinst', 'fedora': 'fedora-server'}[args.distro]
        os.environ[d.iso_env] = str(ctx.need(media))
        (work / 'vm.nvram').unlink(missing_ok=True)          # natemu's: a new VM, created from the image's variables
        iso = d.iso = pathlib.Path(os.environ[d.iso_env]) / d.iso_file
        target = work / 'target.raw'
        target.unlink(missing_ok=True)
        with open(target, 'wb') as f: f.truncate(TARGET_BYTES)        # sparse: no block is written until the installer writes
        seed = d.seed(work)
        case = case_name(args)
        results, summary = [], {'case': case, 'iso': str(iso), 'iso_device': args.iso_device, 'vcpus': args.vcpus, 'ram_mib': RAM_MIB}
        try:
            inst = install(args, d, ovmf, iso, target, seed, work)
            summary['install'] = {k: v for k, v in inst.items() if k != 'diffs'}
            results.append({'name': f'{case}/install', 'outcome': 'fail' if inst['diffs'] else 'match', 'diffs': inst['diffs']})
            try: esp = list_esp(target)
            except (ValueError, OSError) as e: esp, summary['esp_error'] = [], str(e)
            (work / 'esp.txt').write_text(''.join(f'{p}\t{"" if sz is None else sz}\n' for p, sz in esp))
            summary['esp'] = [p for p, sz in esp if sz is not None and p.lower().endswith(('.efi', '.csv'))]
            print('ESP:', summary['esp'] or summary.get('esp_error'), flush=True)
            if not inst['diffs']:
                boot = fresh_boot(args, d, ovmf, target, work, esp)
                summary['fresh_boot'] = boot
                what = 'with the variables the installation left' if args.backend == 'natemu' else 'with no variables'
                diffs = [] if answer_ok(boot['reached'], args.expect_fresh_boot) else [
                    f"fresh boot {what}: {boot['reached']} (want {args.expect_fresh_boot}); firmware: {' | '.join(boot['firmware_lines'])[:500]}"]
                # natemu: the boot manager started exactly the installer's own entry (its description, e.g. "debian" or "Fedora",
                # with its loader under \\EFI\\<loader_dir>), first and alone; when the installer was told not to write the
                # removable-media path, the disk must not have that loader to fall back to.
                ok = boot['reached'] == 'login'
                if args.backend == 'natemu' and ok:
                    starts = [l for l in boot['firmware_lines'] if l.startswith('BdsDxe: starting ')]
                    if len(starts) != 1 or not re.match(rf'BdsDxe: starting Boot[0-9A-F]{{4}} "{d.entry}" from .*\\EFI\\{d.loader_dir}\\', starts[0], re.I):
                        diffs.append(f"the fresh boot did not start the installer's entry \"{d.entry}\" alone: {boot['firmware_lines']}")
                    if args.removable == 'no' and any(p.upper() == '\\EFI\\BOOT\\BOOTX64.EFI' for p, _ in esp):
                        diffs.append('the ESP has the removable-media loader \\EFI\\BOOT\\BOOTX64.EFI: the fresh boot does not show the entry was needed')
                results.append({'name': f'{case}/fresh-boot', 'outcome': 'fail' if diffs else 'match', 'diffs': diffs})
                if args.guest_checks and ok:
                    g = judge_guest(boot.get('guest', {}), VENDOR[args.backend], args.vcpus, FADT_GAS.get(args.backend))
                    results.append({'name': f'{case}/guest', 'outcome': 'fail' if g else 'match', 'diffs': g})
                if 'shell_launch' in boot:
                    results.append({'name': f'{case}/shell-launch', 'outcome': 'match' if boot['shell_launch'] == 'login' else 'fail',
                                    'diffs': [] if boot['shell_launch'] == 'login' else [f"{boot['shell_tried']} from the shell: {boot['shell_launch']}"]})
        finally:
            if not (args.keep_disk or os.environ.get('TESTKIT_KEEP_OUTPUTS') == '1'):
                for f in (target, seed, work / 'preseed.cfg', work / 'ks.cfg', work / 'vm.nvram'): f.unlink(missing_ok=True)
        (work / 'summary.json').write_text(json.dumps(summary, indent=1) + '\n')
        print('summary:', json.dumps(summary), flush=True)
        for r in results: ctx.check(Check(r['name'], r['outcome'], r['diffs']))
        if f'{case}/shell-launch' not in [r['name'] for r in results]:      # recorded only when the firmware ended in its shell
            ctx.check(Check(f'{case}/shell-launch', 'unsupported', note='the firmware\'s shell did not come up'))
