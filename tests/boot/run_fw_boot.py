#!/usr/bin/env python3
"""A distribution's own UEFI boot through OVMF, on COM1 (milestone P-B of docs/restructure/ovmf-plan.md; unknown U10).

    tests/boot/run_fw_boot.py --image cloud|installer|fedora [--mode checks|login] --backend qemu --out DIR
    tests/boot/run_fw_boot.py --image cloud|installer|fedora [--mode checks|login] --backend natemu --fexc FEXC --stub NATEMU
                              --runtime RUNTIME [--vcpus N] [--reboot] --out DIR

The firmware is OVMF.fd, variables in RAM (tests/boot/built_inputs.py): QEMU's the stock build (NATEMU_INPUT_OVMF), natemu's
the build with natemu's APIC rate (NATEMU_INPUT_OVMF_24MHZ, the image natemu is tested with). The disk is a virtio-blk
disk, the only boot device (no CD-ROM device: natemu has none), with 2 GiB and no network:
- cloud: a copy of the Debian 13 nocloud image (NATEMU_INPUT_DEBIAN_CLOUD, the io5 inputs' folder; its ESP holds shim and GRUB at
  \\EFI\\BOOT\\BOOTX64.EFI). Pass: GRUB writes its menu or its "Loading Linux" lines on COM1, the kernel starts, and the guest
  checks (GUEST_SCRIPT: the SMBIOS vendor, the ACPI tables, nproc, /dev/vda, the root file system, the RSDP line in dmesg, and on
  natemu the FADT's access sizes, FADT_GAS) give the machine's values. `--mode checks` (the default) writes CHECK_FILES into
  the copy: GRUB boots at once and systemd starts only a unit that runs the checks from the mounted root, writes them on COM1
  and powers off; on natemu that power-off (S5 through the FADT's PM1a_CNT) must end the run (judge_power_off). `--mode login` boots the image
  as it is to the login prompt (`login: `, the marker tests/io/run_io5.py waits for) and types the checks at the root shell.
  The image's first boot would stop at systemd-firstboot's questions, so in both modes its four answers are first written
  into /etc/credstore of the copy, as tools/bench/fwboot.py does.
- installer: the Debian 13.7.0 netinst ISO (NATEMU_INPUT_DEBIAN_NETINST) as a READ-ONLY disk (GRUB's menu comes from the hybrid
  image's EFI partition). The run picks the installer's own stock entry, as a user at a serial terminal would: Down to "Install" (the
  text installer), `e`, three Downs to the entry's `linux` line, Ctrl-E, ` console=ttyS0,115200n8 loglevel=7` appended (the entry has
  no serial console and `quiet`), Ctrl-X. It answers the first three dialogs (Enter), switches the installer's terminal to its shell
  (Ctrl-A 2) and reads the installer's own syslog. Pass: GRUB, the kernel's first line, and the installer's log saying cdrom-detect
  mounted an iso9660 medium and read its .disk/info (`Detected CD 'Debian GNU/Linux 13.7.0 ...'`, --expect-media). Its "no media"
  dialogs fail. A kernel-only transcript fails. --no-iso (qemu) starts without the ISO and --expect-media 13.8.0 expects a wrong
  release: the demonstrations that the verdict can fail.
- fedora: the Fedora 45 Server DVD (NATEMU_INPUT_FEDORA_SERVER), same disk arrangement; see drive_fedora.
Backends: qemu, the pinned QEMU 11.1.2 (NATEMU_QEMU_SYSTEM) under TCG, machine `pc`, -bios OVMF.fd, the control for what a real
firmware does on the same inputs; natemu, the UEFI boot (`[boot.uefi]`, a config file written to DIR) with the same disk
as a virtio-PCI disk.
`--reboot` (cloud, natemu, login mode; stage 3 of the plan): after the guest checks the guest writes a file, syncs and runs `reboot`.
natemu must start the machine again in the same process (its default in a UEFI boot), the firmware, GRUB and Linux come up a
second time to the login prompt, the file is still on the disk, and `poweroff` there ends natemu with status 0.
Writes DIR/results.json (one result per run), DIR/serial.log (COM1 as the guest wrote it), DIR/transcript.txt (what the run
sent and when), DIR/media.txt (the installer's, below)."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import argparse, json, os, pty, re, select, subprocess, time

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / 'tools' / 'bench'))
import fwboot  # noqa: E402  (seed_first_boot: the image's first boot, answered as tools/bench/fwboot.py does)
RAM_MIB = 2048
ANSI = re.compile(r'\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b[()][A-B0-2]|\x1b[=>78cM]')
# GRUB's own words on a serial line: its menu header, its prompt, the lines it prints before it starts the kernel.
FIRMWARE_RE = r'BdsDxe: (?:loading|starting) Boot'      # OVMF's boot manager on COM1 (its SEC/PEI/DXE debug lines go to port 402H, not here)
GRUB_RE = r'GRUB\s+version|Loading Linux |Loading initial ramdisk|grub> '
KERNEL_RE = r'Linux version \d'
LOGIN_RE = r'login: '
# The installer's first words (debian-installer's newt screens and its initramfs's own lines).
# U10: what the installer says about its media. Found: it scanned them ("Scanning installation media", /cdrom) and loaded its
# components from them (the QEMU control's words). Missing: its error dialogs for no media (cdrom-detect's templates).
MEDIA_FOUND = r'Scanning installation media|Loading additional components|Configuring apt-cdrom-setup'
MEDIA_MISSING = r"couldn't be mounted|No installation media|CD-ROM was not|not in the drive|Load CD-ROM drivers|Manually select CD-ROM"


def plain(raw: bytes) -> str:
    return ANSI.sub('', raw.decode(errors='replace').replace('\r', ''))


GUEST_SCRIPT = ('echo FWCHK vendor=$(cat /sys/class/dmi/id/sys_vendor); echo FWCHK bios=$(cat /sys/class/dmi/id/bios_vendor); '
                'echo FWCHK tables=$(ls /sys/firmware/acpi/tables | tr "\\n" ","); echo FWCHK nproc=$(nproc); '
                'echo FWCHK disk=$(test -b /dev/vda && echo up || echo missing); echo FWCHK acpi=$(dmesg | grep -c "ACPI: RSDP"); '
                'echo FWCHK root=$(findmnt -n -o SOURCE /); '
                'echo FWCHK gas=$(for o in 151 175 211; do od -An -tu1 -j$o -N1 /sys/firmware/acpi/tables/FACP; done | tr -s " \\n" ","); '
                'echo FWCHK-END-$((40+2))')
# The Access Size bytes of the FADT's X_PM1a_EVT_BLK, X_PM1a_CNT_BLK and X_PM_TMR_BLK (offsets 148, 172 and 208, each GAS's byte
# 3; ACPI 6.5 5.2.3.2: 2 word, 3 dword) as Linux exposes the table, by backend: natemu's firmware-boot FADT (crates/host
# boot/acpi.rs `fadt`), whose undefined (0) access sizes Windows' HAL refused with bugcheck 0x5C. QEMU's `pc` machine builds a
# revision-1 FADT, which has no X_ registers: not judged.
FADT_GAS = {'natemu': ',2,2,3,'}
RESULT_RE = r'FWCHK-END-42'
PANIC_RE = r'Kernel panic - not syncing[^\n]*'      # the kernel gave up: no wait for a line that cannot come
VENDOR = {'qemu': 'QEMU', 'natemu': 'natemu'}          # SMBIOS system manufacturer: QEMU's own; natemu's (crates/host/src/boot/smbios.rs)


def guest_fields(text: str) -> dict:
    """The fields `GUEST_SCRIPT` printed (the command line's echo has `$(` in it and never matches)."""
    return {m[1]: m[2].strip() for m in re.finditer(r'^FWCHK (\w+)=([^$\n]*)$', text, re.M)}


def judge_guest(f: dict, vendor: str, vcpus: int, gas: str = None) -> list:
    """U9: natemu's (or QEMU's) tables reached Linux through the firmware: the SMBIOS system vendor is the machine's (the BIOS
    vendor is OVMF's own, EDK II, whatever the machine), the ACPI tables FACP, APIC and DSDT are exposed, every CPU is online, the
    virtio disk is up; with `gas`, the FADT's three access sizes are those (FADT_GAS)."""
    d = []
    if not f: return ['the guest checks printed nothing (no root shell?)']
    if f.get('vendor') != vendor: d.append(f"sys_vendor {f.get('vendor')!r}, want {vendor!r}")
    have = set(filter(None, f.get('tables', '').split(',')))
    if missing := {'FACP', 'APIC', 'DSDT'} - have: d.append(f'/sys/firmware/acpi/tables lacks {sorted(missing)} (has {sorted(have)})')
    if f.get('nproc') != str(vcpus): d.append(f"nproc {f.get('nproc')!r}, want {vcpus}")
    if f.get('disk') != 'up': d.append('/dev/vda is not a block device')
    if not f.get('acpi', '0').isdigit() or int(f['acpi']) < 1: d.append('the kernel log has no ACPI RSDP line')
    if not f.get('root', '').startswith('/dev/vda'): d.append(f"the root file system is {f.get('root')!r}, want a partition of /dev/vda")
    if gas is not None and f.get('gas') != gas: d.append(f"FADT access sizes {f.get('gas')!r}, want {gas!r} (X_PM1a_EVT, X_PM1a_CNT, X_PM_TMR)")
    return d


def judge(image: str, text: str, login: str = LOGIN_RE, mode: str = 'login') -> list:
    """Differences between COM1's text and the pass (empty: pass): GRUB before the kernel, the kernel before the login prompt
    (cloud, --mode login), before the checks' result line (cloud, --mode checks), or the installer's first kernel line."""
    d = []
    if not re.search(FIRMWARE_RE, text): d.append(f'no boot manager line on COM1 ({FIRMWARE_RE!r})')
    grub, kernel = (re.search(p, text) for p in (GRUB_RE, KERNEL_RE))
    if not grub: d.append('no GRUB output on COM1 (GNU GRUB version, Loading Linux, Loading initial ramdisk, grub> )')
    if not kernel: d.append(f'no kernel line on COM1 ({KERNEL_RE!r})')
    elif grub and kernel.start() < grub.start(): d.append('the kernel started before any GRUB output')
    if image != 'cloud' and (panic := re.search(PANIC_RE, text)): d.append(f'the kernel panicked: {panic[0][:200]!r}')
    if image == 'cloud':
        after = text[kernel.end():] if kernel else ''
        if (panic := re.search(PANIC_RE, after)): d.append(f'the kernel panicked: {panic[0][:200]!r}')
        if mode == 'checks':
            if not re.search(RESULT_RE, after): d.append(f"no result line of the guest checks' unit on COM1 after the kernel ({RESULT_RE!r})")
        elif not re.search(login, after): d.append(f'no login prompt on COM1 after the kernel ({login!r})')
    return d


# --mode checks: what is written into the clone (never the cached image) so that the boot ends at the guest checks. The
# image's own GRUB entry, kernel, initramfs and root file system stay as they are; four things change:
# - /boot/grub/custom.cfg sets GRUB's timeout to 0 (the image's grub.cfg sources it after its own `set timeout=5`, in
#   41_custom): GRUB boots its default entry at once, printing its "Loading Linux" lines but no menu;
# - /etc/systemd/system/default.target is a target of its own that wants only CHECK_UNIT: systemd, started from the
#   mounted root by the initramfs, starts that unit and its implicit dependencies and nothing else (no sysinit.target,
#   so no udev trigger, AppArmor, firstboot, getty, timers: nothing of a normal boot runs to compete with it);
# - CHECK_UNIT runs GUEST_SCRIPT (the same checks the login mode types at the root shell; their prerequisites, sysfs, proc,
#   devtmpfs and the mounted root, are there before PID 1 starts units), writes its lines on ttyS0 in one write and powers
#   the machine off (SuccessAction=poweroff-force: no orderly stop of a normal boot's units, there are none);
# - /etc/machine-id holds an id instead of the image's "uninitialized": systemd sees no first boot, so it neither applies
#   every unit's preset (which fails anyway on the root still mounted read-only, after seconds of work) nor makes an id.
CHECK_UNIT = 'natemu-fwcheck.service'
CHECK_FILES = {
    '/boot/grub/custom.cfg': 'set timeout=0\n',
    '/etc/machine-id': '6e6174656d752d66772d636865636b73\n',
    '/etc/natemu-fwcheck.sh': f'#!/bin/sh\n{{ {GUEST_SCRIPT}; }} > /run/natemu-fwcheck.out 2>&1\ncat /run/natemu-fwcheck.out > /dev/ttyS0\n',
    f'/etc/systemd/system/{CHECK_UNIT}': ('[Unit]\nDescription=natemu firmware-boot guest checks\nDefaultDependencies=no\n'
                                          'SuccessAction=poweroff-force\nFailureAction=poweroff-force\n\n'
                                          '[Service]\nType=oneshot\nExecStart=/bin/sh /etc/natemu-fwcheck.sh\n'
                                          'StandardOutput=null\nStandardError=null\n'),
    '/etc/systemd/system/default.target': (f'[Unit]\nDescription=natemu firmware-boot checks only\nRequires={CHECK_UNIT}\n'
                                           f'After={CHECK_UNIT}\nAllowIsolate=yes\n'),
}


def seed_checks(disk: pathlib.Path, work: pathlib.Path) -> None:
    """Write CHECK_FILES into the root file system of the clone `disk` with debugfs, as fwboot.seed_first_boot does."""
    script, local = [], []
    for i, (path, body) in enumerate(CHECK_FILES.items()):
        f = work / f'seed-{i}'; f.write_text(body); local.append(f)
        script += [f'rm {path}', f'write {f} {path}', f'sif {path} mode 0100644', f'sif {path} uid 0', f'sif {path} gid 0']
    target = f'{disk}?offset={fwboot.ROOT_OFFSET}'
    r = subprocess.run([str(fwboot.E2 / 'debugfs'), '-w', '-f', '-', target], input='\n'.join(script) + '\n', capture_output=True, text=True)
    for f in local: f.unlink(missing_ok=True)
    for path, body in CHECK_FILES.items():      # read back: debugfs reports a failed write only in its own words
        got = subprocess.run([str(fwboot.E2 / 'debugfs'), '-R', f'cat {path}', target], capture_output=True, text=True).stdout
        if got != body: raise SystemExit(f'debugfs could not write {path} into {disk}: {r.stderr[-300:]} {r.stdout[-300:]}')


def checks_unit_run(s: 'Session', end: float) -> None:
    """--mode checks: the result line of CHECK_UNIT after the kernel's, then the machine's power-off (recorded, not judged)."""
    if not s.expect(f'{RESULT_RE}|{PANIC_RE}', max(1, end - time.time())): s.mark('no result line'); return
    if re.search(PANIC_RE, s.text()): s.mark('kernel panic: no result line to wait for'); return
    s.mark('result line seen')
    stop = time.time() + 30
    while s.p.poll() is None and time.time() < stop: s.pump(0.5)
    s.mark(f'after the result line: the VM {"still runs" if s.p.poll() is None else f"exited with status {s.p.returncode}"}')


class Session:
    """A VM on a pty: COM1 is the pty. `expect` waits for a pattern in the (escape-stripped) text after the last match."""

    def __init__(self, cmd, work: pathlib.Path, env=None, cwd=None):
        self.work, self.raw, self.pos, self.t0 = work, b'', 0, time.time()
        master, slave = pty.openpty()
        self.master = master
        self.log = open(work / 'serial.log', 'wb')
        self.sent = open(work / 'transcript.txt', 'w')
        self.err = open(work / 'stderr.log', 'wb')
        self.p = subprocess.Popen([str(c) for c in cmd], stdin=slave, stdout=slave, stderr=self.err, start_new_session=True, env=env, cwd=cwd)
        os.close(slave)

    def text(self) -> str:
        return plain(self.raw)

    def pump(self, seconds: float = 1.0) -> bool:
        """Read what COM1 has written (up to `seconds`); False when the VM's output has ended."""
        if not select.select([self.master], [], [], seconds)[0]: return True
        try: data = os.read(self.master, 65536)
        except OSError: return False
        if not data: return False
        self.raw += data; self.log.write(data); self.log.flush()
        return True

    def expect(self, pattern: str, timeout: float) -> bool:
        """Wait for `pattern` after the last match of `expect`; the position moves past it."""
        end = time.time() + timeout
        while True:
            m = re.search(pattern, self.text()[self.pos:])
            if m:
                self.pos += m.end()
                return True
            if time.time() > end or self.p.poll() is not None and not self.pump(0.2): return False
            self.pump(1.0)

    def send(self, text: str, pause: float = 0.3, key: float = 0.03):
        """Keys as a person types them, one at a time `key` seconds apart (GRUB's serial line has no flow control); `key`
        0 writes the text at once (Linux's tty: both UARTs take host input only as fast as their FIFO empties)."""
        self.sent.write(f'{time.time() - self.t0:8.1f}s send {text!r}\n'); self.sent.flush()
        if not key: os.write(self.master, text.encode()); self.pump(0.0)
        for ch in text if key else '':
            os.write(self.master, ch.encode())
            time.sleep(key)
            self.pump(0.0)
        time.sleep(pause)

    def settle(self, seconds: float):
        end = time.time() + seconds
        while time.time() < end and (self.p.poll() is None or self.pump(0.2)): self.pump(1.0)

    def mark(self, what: str):
        self.sent.write(f'{time.time() - self.t0:8.1f}s {what}\n'); self.sent.flush()

    def close(self):
        self.killed = self.p.poll() is None
        if self.killed:
            import io_common
            io_common.stop_group(self.p)
        for _ in range(20):
            if not self.pump(0.1): break
        os.close(self.master)
        for f in (self.log, self.sent, self.err): f.close()
        return self.p.returncode


def guest_checks(s: Session) -> None:
    """Log in as root (the password is the credential fwboot.seed_first_boot wrote) and run GUEST_SCRIPT."""
    s.send('root\r', 0, key=0)              # each send is followed by a wait for its answer: no pause of its own
    if not s.expect(r'Password: ', 60): s.mark('no Password: prompt'); return
    s.send(fwboot.CREDENTIALS['passwd.plaintext-password.root'] + '\r', 0, key=0)
    if not s.expect(r'[#$] $', 120): s.mark('no shell prompt'); return
    s.send(GUEST_SCRIPT + '\r', 0, key=0)
    s.expect(r'FWCHK-END-42', 120)
    s.mark('guest checks done')


def qemu_cmd(args, ovmf: pathlib.Path, disk: pathlib.Path, readonly: bool) -> list:
    q = os.environ.get('NATEMU_QEMU_SYSTEM')
    if not q: raise SystemExit('NATEMU_QEMU_SYSTEM is not set: the framework gives the pinned QEMU build')
    return [q, '-accel', 'tcg,thread=multi', '-cpu', 'max,-pcid,-smap', '-smp', str(args.vcpus), '-m', str(RAM_MIB), '-machine', 'pc',
            '-display', 'none', '-nodefaults', '-monitor', 'none', '-serial', 'stdio', '-no-reboot', '-bios', str(ovmf),
            *([] if args.no_iso else ['-drive', f'file={disk},format=raw,if=none,id=d,cache=writeback,aio=threads' + (',readonly=on,file.locking=off' if readonly else ''),   # a shared ISO: other runs hold it open too
            '-device', 'virtio-blk-pci,drive=d'])]


def natemu_cmd(args, ovmf: pathlib.Path, disk: pathlib.Path, readonly: bool, work: pathlib.Path) -> list:
    """natemu's firmware boot: a configuration file (docs/configuration.md) with the firmware, the disk as virtio-PCI and COM1 on
    the terminal."""
    cache = os.environ.get('NATEMU_COMPILE_CACHE')
    cfg = [f'[machine]\nram = "{RAM_MIB}M"\nvcpus = {args.vcpus}\ntransport = {{ disk = "pci" }}\n',
           '[serial]\noutput = "stdout"\nstdin = true\n',
           f'[engine]\nfexc = "{args.fexc}"\nruntime = "{args.runtime}"\n' + (f'compile_cache = "{cache}"\n' if cache else ''),
           f'[boot.uefi]\nimage = "{ovmf}"\n',
           f'[[disk]]\nid = "root"\npath = "{disk}"\n' + ('readonly = true\n' if readonly else '')]
    (work / 'natemu.toml').write_text('\n'.join(cfg))
    return [args.stub, '--config', work / 'natemu.toml']


REBOOT_MARK = 'kept-across-the-restart'
RESTARTING = 'natemu: the guest reset the machine: starting it again (1)'


def reboot_and_check(s: Session, args, end: float) -> None:
    """`--reboot`: a file onto the disk, `reboot`, the second boot to its login prompt, the file read back, `poweroff`."""
    s.send(f'echo {REBOOT_MARK} > /root/reboot-mark; sync; echo FWCHK wrote=$(cat /root/reboot-mark); reboot\r', 0, key=0)
    s.mark('reboot sent')
    if not s.expect(KERNEL_RE, max(1, end - time.time())): s.mark('no second kernel line'); return
    s.mark('second kernel line seen')
    if not s.expect(args.login_marker, max(1, end - time.time())): s.mark('no second login prompt'); return
    s.send('root\r', 0, key=0)
    if not s.expect(r'Password: ', 60): s.mark('no Password: prompt after the reboot'); return
    s.send(fwboot.CREDENTIALS['passwd.plaintext-password.root'] + '\r', 0, key=0)
    if not s.expect(r'[#$] $', 120): s.mark('no shell prompt after the reboot'); return
    s.send('echo FWCHK again=$(cat /root/reboot-mark); echo FWCHK-AGAIN-$((40+2)); poweroff\r', 0, key=0)
    s.expect(r'FWCHK-AGAIN-42', 120)
    end = time.time() + 120
    while s.p.poll() is None and time.time() < end: s.pump(1.0)       # the power-off ends natemu by itself
    s.mark(f'after poweroff: natemu {"still runs" if s.p.poll() is None else f"exited {s.p.returncode}"}')


def judge_power_off(rc, killed: bool, stderr: str) -> list:
    """--mode checks on natemu: after the result line the unit powers the machine off (poweroff-force: S5 through the FADT's
    PM1a_CNT); natemu must end by itself with that power-off, its `Power(1)` stop and status 0 (crates/cli: POWEROFF), not
    be stopped by the runner 30 s on."""
    if killed: return ['natemu still ran 30 s after the checks (no S5 power-off through PM1a_CNT; stopped by the runner)']
    if rc != 0 or 'natemu: Power(1)' not in stderr: return [f'natemu ended with status {rc}, not by the guest\'s power-off (no `natemu: Power(1)`)']
    return []


def judge_reboot(text: str, fields: dict, rc, killed: bool, stderr: str) -> list:
    """`--reboot`'s differences from the pass: one restart said on standard error, two boots on COM1, the file written before
    the reboot read after it, and natemu's own exit with status 0 at the power-off."""
    d = []
    if stderr.count(RESTARTING) != 1: d.append(f'natemu did not say once that it starts the machine again ({RESTARTING!r})')
    if (n := len(re.findall(KERNEL_RE, text))) != 2: d.append(f'{n} kernel lines on COM1, expected 2: one per start')
    if (fields.get('wrote'), fields.get('again')) != (REBOOT_MARK, REBOOT_MARK):
        d.append(f"the file written before the reboot: wrote {fields.get('wrote')!r}, read after the restart {fields.get('again')!r}")
    if killed or rc != 0: d.append(f'natemu after `poweroff`: {"still running (stopped by the runner)" if killed else f"exit status {rc}"}, expected status 0')
    return d


CTRL_X, CTRL_E, DOWN, UP = '\x18', '\x05', '\x1b[B', '\x1b[A'


def drive_installer(s: Session, args) -> None:
    """GRUB's menu on COM1, then the installer's own stock entry, edited for a serial console: Down to "Install" (the text
    installer; the first entry is "Graphical install"), `e` for GRUB's editor, three Downs to the entry's `linux` line (the editor shows `setparams`, an empty line, `set background_color`, `linux`), Ctrl-E (end of
    line) and the console and log level appended, Ctrl-X to boot it. Nothing is typed into GRUB's command line."""
    if not s.expect(r'GRUB\s+version', args.grub_timeout): return
    s.mark('GRUB menu seen')
    s.send(DOWN, 0.5); s.send('e', 1.5)
    if not s.expect(r'set background_color=black', 30): s.mark('no entry editor after e'); return
    s.send(DOWN * 3, 0.5); s.send(CTRL_E, 0.5); s.send(' console=ttyS0,115200n8 loglevel=7', 1.0)
    if not s.expect(r'vmlinuz[^\n]*loglevel=7', 10): s.mark('the appended console is not on the linux line'); s.send('\x1b'); return
    s.send(CTRL_X, 0.5)


# What the installer's own log says about the media it mounted: cdrom-detect's "CD-ROM mount succeeded" and the name it read from the
# ISO's .disk/info ("Detected CD '<.disk/info>'"). The installer's second screen window is a shell; the run greps syslog there and
# prefixes the lines, so the typed command (which has no such prefix followed by those words) never matches.
MEDIA_CMD = ("grep -o 'CD-ROM mount succeeded: device=[^ ]* fstype=[a-z0-9]*' /var/log/syslog | sed 's/^/MOUNT-OK: /'; "
             "grep -o \"Detected CD 'Debian GNU/Linux [0-9.]*\" /var/log/syslog | sed 's/^/INFO-READ: /'; echo MEDIA-END-$((40+2))")


def read_media_evidence(s: Session, args, seconds: float = 300) -> None:
    """Switch the installer's terminal to its shell (Ctrl-A 2, Enter) and print the media lines of its syslog, again every 10 s
    until both lines are there or `seconds` pass (the installer mounts its media some time after its first dialogs)."""
    # natemu's serial input has QEMU's multiplexer escapes: one Ctrl-A is taken (Ctrl-A x cancels), Ctrl-A Ctrl-A passes one on
    s.send('\x01' * (2 if args.backend == 'natemu' else 1), 0.3); s.send('2', 2.0); s.send('\r', 2.0)
    end = time.time() + seconds
    while True:
        start = len(s.text())
        s.send(MEDIA_CMD + '\r', 1.0)
        s.expect(r'MEDIA-END-42', 30)
        if len(re.findall(r'^(?:MOUNT-OK|INFO-READ): ', s.text()[start:], re.M)) >= 2 or time.time() > end or s.p.poll() is not None: break
        s.settle(10)
    s.mark('media evidence read')


def judge_media(text: str, expect_media: str) -> list:
    """Debian: the installer mounted the ISO (cdrom-detect's success line) and read its .disk/info (the media name it logged is the
    expected release); its error dialogs for missing media fail the case."""
    d = []
    if not re.search(r'^MOUNT-OK: CD-ROM mount succeeded: device=\S+ fstype=iso9660', text, re.M): d.append('the installer did not log a successful mount of the ISO (cdrom-detect)')
    if not re.search(rf"^INFO-READ: Detected CD 'Debian GNU/Linux {re.escape(expect_media)}", text, re.M): d.append(f"the installer did not log the media name read from .disk/info ('Debian GNU/Linux {expect_media}')")
    if m := re.findall(MEDIA_MISSING, text): d.append(f'the installer reports missing media: {sorted(set(m))}')
    return d


def drive_fedora(s: Session, args, end: float) -> None:
    """GRUB's menu on COM1, then Fedora's own first entry "Install Fedora 45" (the menu's default is the second, "Test this media"):
    Up, `e`, two Downs to the entry's `linux` line (the editor shows `setparams`, an empty line, `linux`), Ctrl-E, ` console=ttyS0,115200n8
    loglevel=7 inst.text` appended (Anaconda's text interface on the console; under QEMU also `no_timer_check`: on the M3 Fedora's 7.2 kernel panicked with "IO-APIC + timer doesn't work" under TCG without it), Ctrl-X. Then waits for Anaconda's hub on the console."""
    if not s.expect(r'GRUB\s+version', args.grub_timeout): return
    s.mark('GRUB menu seen')
    s.send(UP, 0.5); s.send('e', 1.5)
    if not s.expect(r'inst\.stage2=', 30): s.mark('no entry editor after e'); return
    s.send(DOWN * 2, 0.5); s.send(CTRL_E, 0.5); s.send(' console=ttyS0,115200n8 loglevel=7' + (' no_timer_check' if args.backend == 'qemu' else '') + ' inst.text', 1.0)
    if not s.expect(r'vmlinuz[^\n]*inst\.text', 10): s.mark('the appended console is not on the linux line'); s.send('\x1b'); return
    s.send(CTRL_X, 0.5)
    if s.expect(KERNEL_RE, max(1, end - time.time())): s.mark('kernel line seen')
    if not s.expect(FEDORA_HUB, max(1, end - time.time())): return
    s.mark('anaconda hub seen')
    # the hub shows "(Setting up installation source...)" until Anaconda has looked at its media; 'r' redraws it
    stop = time.time() + args.settle_hub
    while time.time() < stop and s.p.poll() is None:
        s.settle(20); s.send('r\r', 1.0)
        if re.search(r'\[x\] Installation source', s.text()[-3000:]): break
    s.settle(5)


# Anaconda's text hub lists its spokes with their state once the source is set up ("Installation source" with "(Auto-detected source)").
FEDORA_HUB = r'Installation [Ss]ource'


def judge_fedora(text: str, want: str) -> list:
    d = []
    # the hub's item 3, set up (`[x]`), with its state on the next line: with no network, the only source Anaconda can auto-detect is the media
    if not re.search(rf'\[x\] Installation source[^\n]*\n[^\n]*\({re.escape(want)}\)', text): d.append(f"Anaconda's hub does not show item 3 (Installation source) set up as '({want})'")
    if m := re.findall(r'dracut-initqueue timeout|does not exist|Dropping to debug shell|No installation source|failed to mount', text): d.append(f'the installer reports a missing source: {sorted(set(m))}')
    return d


TITLE = re.compile(r'\[!!?\] ([^\n]{3,60}?)\s*(?:\(0t|$|\x1b)', re.M)


def answer_dialogs(s: Session, seconds: float, limit: int = 8) -> list:
    """Answer debian-installer's first dialogs (language, location, keyboard: each Enter takes the default) as a person at the
    serial terminal would, until a dialog that is none of those appears, or `seconds` pass. Returns the titles seen, in order.
    A dialog is answered once (the screen is redrawn many times)."""
    seen, end = [], time.time() + seconds
    while time.time() < end and len(seen) < limit and s.p.poll() is None:
        s.pump(1.0)
        tail = re.sub(r'\(0|\(B', '', s.text()[-4000:])
        t = re.findall(r'\[!+\] (.+?)\s+t?q{2,}', tail)
        title = t[-1].strip() if t else None
        if not title or (seen and seen[-1] == title): continue
        seen.append(title); s.mark(f'dialog {title!r}')
        if not re.search(r'language|location|keyboard|keymap|country', title, re.I): break
        time.sleep(1.0); s.send('\r', 1.0)
    return seen


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('--image', choices=('cloud', 'installer', 'fedora'), required=True)
    ap.add_argument('--backend', choices=('qemu', 'natemu'), required=True)
    ap.add_argument('--vcpus', type=int, default=1)
    ap.add_argument('--fexc'); ap.add_argument('--stub'); ap.add_argument('--runtime')
    ap.add_argument('--mode', choices=('checks', 'login'),
                    help='cloud: checks (the default), the clone boots straight to the guest checks and powers off (CHECK_FILES); '
                         'login (the default with --reboot, which needs it), the image\'s normal boot to its login prompt, the '
                         'checks typed at the root shell')
    ap.add_argument('--login-marker', default=LOGIN_RE, help='the regular expression of the login prompt (cloud)')
    ap.add_argument('--expect-vendor', help='cloud: the SMBIOS system vendor the guest must read [default: the backend\'s: QEMU, natemu]')
    ap.add_argument('--expect-media', default=None, help='installer (default 13.7.0) or fedora (default "Auto-detected source"): the release the installer must log from the ISO\'s .disk/info (a wrong value shows the check fails)')
    ap.add_argument('--settle-hub', type=int, default=600, help='fedora: seconds the run waits, after the hub appears, for the installation source to be set up')
    ap.add_argument('--no-iso', action='store_true', help='qemu, installer: start without the ISO (shows the check fails)')
    ap.add_argument('--timeout', type=int, default=420, help='seconds for the whole run')
    ap.add_argument('--grub-timeout', type=int, default=420, help='installer: seconds to GRUB\'s menu')
    ap.add_argument('--settle', type=int, default=300, help='installer: seconds the run goes on after the kernel\'s first line')
    ap.add_argument('--reboot', action='store_true', help='cloud, natemu: reboot the guest and check the second boot (see the module doc)')
    ap.add_argument('--out', type=pathlib.Path, required=True)
    args = ap.parse_args()
    if args.reboot and (args.image, args.backend) != ('cloud', 'natemu'): raise SystemExit('--reboot goes with --image cloud --backend natemu')
    if args.reboot and args.mode == 'checks': raise SystemExit('--reboot logs in on both boots: --mode login')
    args.mode = args.mode or ('login' if args.reboot else 'checks')
    if args.backend == 'natemu' and not (args.fexc and args.stub and args.runtime): raise SystemExit('--backend natemu needs --fexc, --stub and --runtime')
    work = args.out; work.mkdir(parents=True, exist_ok=True)
    ovmf = pathlib.Path(os.environ['NATEMU_INPUT_OVMF_24MHZ' if args.backend == 'natemu' else 'NATEMU_INPUT_OVMF']) / 'OVMF.fd'
    if args.image == 'cloud':
        import io_common
        disk = work / 'disk.raw'
        io_common.clone(pathlib.Path(os.environ['NATEMU_INPUT_DEBIAN_CLOUD']) / 'disk.raw', disk)
        disk.chmod(0o644)
        fwboot.seed_first_boot(disk, work)      # systemd-firstboot's four answers into /etc/credstore, untimed: else no login prompt
        if args.mode == 'checks': seed_checks(disk, work)
    elif args.image == 'fedora':
        disk = pathlib.Path(os.environ['NATEMU_INPUT_FEDORA_SERVER']) / 'server-dvd.iso'
    else:
        disk = pathlib.Path(os.environ['NATEMU_INPUT_DEBIAN_NETINST']) / 'netinst.iso'
    readonly = args.image != 'cloud'
    cmd = qemu_cmd(args, ovmf, disk, readonly) if args.backend == 'qemu' else natemu_cmd(args, ovmf, disk, readonly, work)
    (work / 'command.txt').write_text(' '.join(str(c) for c in cmd) + '\n')
    print('run:', ' '.join(str(c) for c in cmd), flush=True)
    env = {k: v for k, v in os.environ.items() if k != 'NATEMU_COMPILE_CACHE'}      # the config file carries it
    s = Session(cmd, work, env=env)
    dialogs = []
    end = time.time() + args.timeout
    try:
        if args.image == 'cloud':
            if s.expect(KERNEL_RE, args.timeout):
                s.mark('kernel line seen')
                if args.mode == 'checks': checks_unit_run(s, end)
                else:
                    got = s.expect(f'(?:{args.login_marker})|{PANIC_RE}', max(1, end - time.time()))
                    got = got and not re.search(PANIC_RE, s.text())
                    s.mark('login wait ended' + ('' if got else ' (no login prompt, or a kernel panic)'))
                    if got: guest_checks(s)
                    if got and args.reboot: reboot_and_check(s, args, end)
        elif args.image == 'fedora':
            drive_fedora(s, args, end)
        else:
            drive_installer(s, args)
            if s.expect(KERNEL_RE, max(1, end - time.time())):
                s.mark('kernel line seen')
                dialogs = answer_dialogs(s, min(args.settle, max(1, end - time.time())))
                read_media_evidence(s, args)
    finally:
        rc = s.close()
    text = s.text()
    diffs = judge(args.image, text, args.login_marker, args.mode)
    if args.image == 'installer': diffs += judge_media(text, args.expect_media or '13.7.0')
    if args.image == 'fedora': diffs += judge_fedora(text, args.expect_media or 'Auto-detected source')
    if args.image == 'cloud':
        f = guest_fields(text); (work / 'guest.json').write_text(json.dumps(f, indent=1) + '\n'); print('guest:', f, flush=True)
        if not any(w in ''.join(diffs) for w in ('login prompt', 'result line')):
            diffs += judge_guest(f, args.expect_vendor or VENDOR[args.backend], args.vcpus, FADT_GAS.get(args.backend))
        if args.reboot: diffs += judge_reboot(text, f, rc, s.killed, (work / 'stderr.log').read_text(errors='replace'))
        if args.mode == 'checks' and args.backend == 'natemu' and re.search(RESULT_RE, text):
            diffs += judge_power_off(rc, s.killed, (work / 'stderr.log').read_text(errors='replace'))
    lines = [l for l in (work / 'stderr.log').read_text(errors='replace').splitlines() if l.strip() and 'is deprecated' not in l]
    powered_off = args.image == 'cloud' and args.mode == 'checks' and re.search(RESULT_RE, text)   # the unit's own end
    if diffs and not s.killed and not powered_off:       # the VM ended by itself: its own words come first (natemu's refusal, QEMU's error)
        diffs.insert(0, f'the VM exited with status {rc}: ' + ' | '.join(lines[-4:])[:700])
    elif diffs and lines: diffs.append('stderr: ' + ' | '.join(lines[-4:])[:400])
    if args.image == 'fedora': (work / 'media.txt').write_text('\n'.join(l for l in text.splitlines() if l.strip())[-8000:] + '\n')
    if args.image == 'installer':
        (work / 'dialogs.txt').write_text('\n'.join(dialogs) + '\n')
        found, missing = (re.findall(p, text) for p in (MEDIA_FOUND, MEDIA_MISSING))
        tail = '\n'.join(l for l in text.splitlines() if l.strip())[-6000:]
        (work / 'media.txt').write_text(f'media-found-words: {sorted(set(found))}\nmedia-missing-words: {sorted(set(missing))}\n--- COM1 tail\n{tail}\n')
        print(f'installer media: found-words {sorted(set(found))} missing-words {sorted(set(missing))}', flush=True)
    name = f'fw-{ {"cloud": "debian", "installer": "installer", "fedora": "installer-fedora"}[args.image] }{"-reboot" if args.reboot else ""}-{args.backend}' + (f'-{args.vcpus}' if args.image == 'cloud' else '')
    print(f"{name}: {'pass' if not diffs else 'FAIL ' + '; '.join(diffs)}", flush=True)
    (work / 'results.json').write_text(json.dumps({'results': [{'name': name, 'outcome': 'fail' if diffs else 'match', 'diffs': diffs}]}, indent=1) + '\n')
    return 1 if diffs else 0


if __name__ == '__main__':
    testenv.require_framework(__file__)
    sys.exit(main())
