#!/usr/bin/env python3
"""A distribution's own UEFI boot through OVMF, on COM1 (milestone P-B of docs/restructure/ovmf-plan.md; unknown U10).

    tests/boot/run_fw_boot.py --image cloud|installer --backend qemu --out DIR
    tests/boot/run_fw_boot.py --image cloud|installer --backend natemu --fexc FEXC --stub NATEMU --runtime RUNTIME
                              [--vcpus N] [--reboot] --out DIR

The firmware is OVMF.fd, variables in RAM (tests/boot/built_inputs.py): QEMU's the stock build (NATEMU_INPUT_OVMF), natemu's
the build with natemu's APIC rate (NATEMU_INPUT_OVMF_24MHZ, the image natemu is tested with). The disk is a virtio-blk
disk, the only boot device (no CD-ROM device: natemu has none), with 2 GiB and no network:
- cloud: a copy of the Debian 13 nocloud image (NATEMU_INPUT_DEBIAN_CLOUD, the io5 inputs' folder; its ESP holds shim and GRUB at
  \\EFI\\BOOT\\BOOTX64.EFI). Pass: GRUB writes its menu or its "Loading Linux" lines on COM1, the kernel starts, and Linux
  reaches the login prompt (`login: `, the marker tests/io/run_io5.py waits for; the image's first boot would stop at
  systemd-firstboot's questions, so its four answers are first written into /etc/credstore of the copy, as tools/bench/fwboot.py does).
- installer: the Debian 13.7.0 netinst ISO (NATEMU_INPUT_DEBIAN_NETINST) as a READ-ONLY disk (GRUB's menu comes from the hybrid
  image's EFI partition). Its menu has no serial console, so the run drives GRUB as a user at a serial terminal would: `c` at the
  menu for GRUB's command line, then `linux /install.amd/vmlinuz console=ttyS0,115200n8 ---`, `initrd /install.amd/initrd.gz`
  and `boot`. Pass: GRUB's menu on COM1 and the installer kernel's first line ("Linux version"). Whether the installer then finds
  its media on that disk (U10) is recorded in DIR/media.txt, not judged: the run goes on for `--settle` seconds after the first
  kernel line and keeps what the installer printed.
Backends: qemu, the pinned QEMU 11.1.2 (NATEMU_QEMU_SYSTEM) under TCG, machine `pc`, -bios OVMF.fd, the control for what a real
firmware does on the same inputs; natemu, the UEFI boot (`[boot.uefi]`, a config file written to DIR) with the same disk
as a virtio-PCI disk.
`--reboot` (cloud, natemu; stage 3 of the plan): after the guest checks the guest writes a file, syncs and runs `reboot`.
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
GRUB_RE = r'GNU GRUB\s+version|Loading Linux |Loading initial ramdisk|grub> '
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
                'echo FWCHK-END-$((40+2))')
VENDOR = {'qemu': 'QEMU', 'natemu': 'natemu'}          # SMBIOS system manufacturer: QEMU's own; natemu's (crates/host/src/boot/smbios.rs)


def guest_fields(text: str) -> dict:
    """The fields `GUEST_SCRIPT` printed (the command line's echo has `$(` in it and never matches)."""
    return {m[1]: m[2].strip() for m in re.finditer(r'^FWCHK (\w+)=([^$\n]*)$', text, re.M)}


def judge_guest(f: dict, vendor: str, vcpus: int) -> list:
    """U9: natemu's (or QEMU's) tables reached Linux through the firmware: the SMBIOS system vendor is the machine's (the BIOS
    vendor is OVMF's own, EDK II, whatever the machine), the ACPI tables FACP, APIC and DSDT are exposed, every CPU is online, the
    virtio disk is up."""
    d = []
    if not f: return ['the guest checks printed nothing (no root shell?)']
    if f.get('vendor') != vendor: d.append(f"sys_vendor {f.get('vendor')!r}, want {vendor!r}")
    have = set(filter(None, f.get('tables', '').split(',')))
    if missing := {'FACP', 'APIC', 'DSDT'} - have: d.append(f'/sys/firmware/acpi/tables lacks {sorted(missing)} (has {sorted(have)})')
    if f.get('nproc') != str(vcpus): d.append(f"nproc {f.get('nproc')!r}, want {vcpus}")
    if f.get('disk') != 'up': d.append('/dev/vda is not a block device')
    if not f.get('acpi', '0').isdigit() or int(f['acpi']) < 1: d.append('the kernel log has no ACPI RSDP line')
    return d


def judge(image: str, text: str, login: str = LOGIN_RE) -> list:
    """Differences between COM1's text and the pass (empty: pass): GRUB before the kernel, the kernel before the login prompt
    (cloud) or the installer's first kernel line (installer)."""
    d = []
    if not re.search(FIRMWARE_RE, text): d.append(f'no boot manager line on COM1 ({FIRMWARE_RE!r})')
    grub, kernel = (re.search(p, text) for p in (GRUB_RE, KERNEL_RE))
    if not grub: d.append('no GRUB output on COM1 (GNU GRUB version, Loading Linux, Loading initial ramdisk, grub> )')
    if not kernel: d.append(f'no kernel line on COM1 ({KERNEL_RE!r})')
    elif grub and kernel.start() < grub.start(): d.append('the kernel started before any GRUB output')
    if image == 'cloud':
        m = re.search(login, text[kernel.end():] if kernel else '')
        if not m: d.append(f'no login prompt on COM1 after the kernel ({login!r})')
    return d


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

    def send(self, text: str, pause: float = 0.3):
        """Keys as a person types them, one at a time (GRUB's serial line has no flow control)."""
        self.sent.write(f'{time.time() - self.t0:8.1f}s send {text!r}\n'); self.sent.flush()
        for ch in text:
            os.write(self.master, ch.encode())
            time.sleep(0.03)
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
    s.send('root\r', 1.0)
    if not s.expect(r'Password: ', 60): s.mark('no Password: prompt'); return
    s.send(fwboot.CREDENTIALS['passwd.plaintext-password.root'] + '\r', 1.0)
    if not s.expect(r'[#$] $', 120): s.mark('no shell prompt'); return
    s.send(GUEST_SCRIPT + '\r', 0.5)
    s.expect(r'FWCHK-END-42', 120)
    s.mark('guest checks done')


def qemu_cmd(args, ovmf: pathlib.Path, disk: pathlib.Path, readonly: bool) -> list:
    q = os.environ.get('NATEMU_QEMU_SYSTEM')
    if not q: raise SystemExit('NATEMU_QEMU_SYSTEM is not set: the framework gives the pinned QEMU build')
    return [q, '-accel', 'tcg,thread=multi', '-cpu', 'max,-pcid,-smap', '-smp', str(args.vcpus), '-m', str(RAM_MIB), '-machine', 'pc',
            '-display', 'none', '-nodefaults', '-monitor', 'none', '-serial', 'stdio', '-no-reboot', '-bios', str(ovmf),
            '-drive', f'file={disk},format=raw,if=none,id=d,cache=writeback,aio=threads' + (',readonly=on' if readonly else ''),
            '-device', 'virtio-blk-pci,drive=d']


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
    s.send(f'echo {REBOOT_MARK} > /root/reboot-mark; sync; echo FWCHK wrote=$(cat /root/reboot-mark); reboot\r', 0.5)
    s.mark('reboot sent')
    if not s.expect(KERNEL_RE, max(1, end - time.time())): s.mark('no second kernel line'); return
    s.mark('second kernel line seen')
    if not s.expect(args.login_marker, max(1, end - time.time())): s.mark('no second login prompt'); return
    s.send('root\r', 1.0)
    if not s.expect(r'Password: ', 60): s.mark('no Password: prompt after the reboot'); return
    s.send(fwboot.CREDENTIALS['passwd.plaintext-password.root'] + '\r', 1.0)
    if not s.expect(r'[#$] $', 120): s.mark('no shell prompt after the reboot'); return
    s.send('echo FWCHK again=$(cat /root/reboot-mark); echo FWCHK-AGAIN-$((40+2)); poweroff\r', 0.5)
    s.expect(r'FWCHK-AGAIN-42', 120)
    end = time.time() + 120
    while s.p.poll() is None and time.time() < end: s.pump(1.0)       # the power-off ends natemu by itself
    s.mark(f'after poweroff: natemu {"still runs" if s.p.poll() is None else f"exited {s.p.returncode}"}')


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


def drive_installer(s: Session, args) -> None:
    """GRUB's menu on COM1, then its command line: the way a user starts a kernel with a serial console from the menu
    without editing an entry (the entry's own line has none)."""
    if not s.expect(r'GNU GRUB\s+version', args.grub_timeout): return
    s.mark('GRUB menu seen')
    s.send('c', 1.5)
    if not s.expect(r'grub> ', 30): s.mark('no grub> prompt after c'); return
    for line, wait in (('linux /install.amd/vmlinuz console=ttyS0,115200n8 ---', 30), ('initrd /install.amd/initrd.gz', 60)):
        s.send(line + '\r', 0.5)
        if not s.expect(r'grub> ', wait): s.mark(f'no grub> prompt after {line!r}'); return
    s.send('boot\r', 0.5)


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
    ap.add_argument('--image', choices=('cloud', 'installer'), required=True)
    ap.add_argument('--backend', choices=('qemu', 'natemu'), required=True)
    ap.add_argument('--vcpus', type=int, default=1)
    ap.add_argument('--fexc'); ap.add_argument('--stub'); ap.add_argument('--runtime')
    ap.add_argument('--login-marker', default=LOGIN_RE, help='the regular expression of the login prompt (cloud)')
    ap.add_argument('--expect-vendor', help='cloud: the SMBIOS system vendor the guest must read [default: the backend\'s: QEMU, natemu]')
    ap.add_argument('--timeout', type=int, default=420, help='seconds for the whole run')
    ap.add_argument('--grub-timeout', type=int, default=420, help='installer: seconds to GRUB\'s menu')
    ap.add_argument('--settle', type=int, default=300, help='installer: seconds the run goes on after the kernel\'s first line')
    ap.add_argument('--reboot', action='store_true', help='cloud, natemu: reboot the guest and check the second boot (see the module doc)')
    ap.add_argument('--out', type=pathlib.Path, required=True)
    args = ap.parse_args()
    if args.reboot and (args.image, args.backend) != ('cloud', 'natemu'): raise SystemExit('--reboot goes with --image cloud --backend natemu')
    if args.backend == 'natemu' and not (args.fexc and args.stub and args.runtime): raise SystemExit('--backend natemu needs --fexc, --stub and --runtime')
    work = args.out; work.mkdir(parents=True, exist_ok=True)
    ovmf = pathlib.Path(os.environ['NATEMU_INPUT_OVMF_24MHZ' if args.backend == 'natemu' else 'NATEMU_INPUT_OVMF']) / 'OVMF.fd'
    if args.image == 'cloud':
        import io_common
        disk = work / 'disk.raw'
        io_common.clone(pathlib.Path(os.environ['NATEMU_INPUT_DEBIAN_CLOUD']) / 'disk.raw', disk)
        disk.chmod(0o644)
        fwboot.seed_first_boot(disk, work)      # systemd-firstboot's four answers into /etc/credstore, untimed: else no login prompt
    else:
        disk = pathlib.Path(os.environ['NATEMU_INPUT_DEBIAN_NETINST']) / 'netinst.iso'
    readonly = args.image == 'installer'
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
                got = s.expect(args.login_marker, max(1, end - time.time()))
                s.mark('login wait ended')
                if got: guest_checks(s)
                if got and args.reboot: reboot_and_check(s, args, end)
        else:
            drive_installer(s, args)
            if s.expect(KERNEL_RE, max(1, end - time.time())):
                s.mark('kernel line seen')
                dialogs = answer_dialogs(s, min(args.settle, max(1, end - time.time())))
                s.settle(20)
    finally:
        rc = s.close()
    text = s.text()
    diffs = judge(args.image, text, args.login_marker)
    if args.image == 'cloud':
        f = guest_fields(text); (work / 'guest.json').write_text(json.dumps(f, indent=1) + '\n'); print('guest:', f, flush=True)
        if 'login' not in ''.join(diffs): diffs += judge_guest(f, args.expect_vendor or VENDOR[args.backend], args.vcpus)
        if args.reboot: diffs += judge_reboot(text, f, rc, s.killed, (work / 'stderr.log').read_text(errors='replace'))
    lines = [l for l in (work / 'stderr.log').read_text(errors='replace').splitlines() if l.strip() and 'is deprecated' not in l]
    if diffs and not s.killed:       # the VM ended by itself: its own words come first (natemu's refusal, QEMU's error)
        diffs.insert(0, f'the VM exited with status {rc}: ' + ' | '.join(lines[-4:])[:700])
    elif diffs and lines: diffs.append('stderr: ' + ' | '.join(lines[-4:])[:400])
    if args.image == 'installer':
        (work / 'dialogs.txt').write_text('\n'.join(dialogs) + '\n')
        found, missing = (re.findall(p, text) for p in (MEDIA_FOUND, MEDIA_MISSING))
        tail = '\n'.join(l for l in text.splitlines() if l.strip())[-6000:]
        (work / 'media.txt').write_text(f'media-found-words: {sorted(set(found))}\nmedia-missing-words: {sorted(set(missing))}\n--- COM1 tail\n{tail}\n')
        print(f'installer media: found-words {sorted(set(found))} missing-words {sorted(set(missing))}', flush=True)
    name = f'fw-{"debian" if args.image == "cloud" else "installer"}{"-reboot" if args.reboot else ""}-{args.backend}' + (f'-{args.vcpus}' if args.image == 'cloud' else '')
    print(f"{name}: {'pass' if not diffs else 'FAIL ' + '; '.join(diffs)}", flush=True)
    (work / 'results.json').write_text(json.dumps({'results': [{'name': name, 'outcome': 'fail' if diffs else 'match', 'diffs': diffs}]}, indent=1) + '\n')
    return 1 if diffs else 0


if __name__ == '__main__':
    testenv.require_framework(__file__)
    sys.exit(main())
