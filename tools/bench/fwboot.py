#!/usr/bin/env python3
"""Firmware boots of the Debian cloud image through OVMF timed to three console lines, natemu or QEMU (docs/restructure/ovmf-plan.md,
P8; the pattern and the polling are tools/bench/boot.py's).

    python3 tools/bench/fwboot.py --out DIR --emu natemu|qemu --firmware OVMF.fd --disk DISK.raw --vcpus 1,4
        [--phases cold,warm] [--reps N] [--cap SECONDS] [--ram 2048]
        [--arch x86_64|arm64] [--qemu QEMU] [--launch LAUNCH.toml] [--natemu STUB] [--natemu-set KEY=VALUE ...]

One boot: the firmware image (the framework's `ovmf` input, OVMF.fd) from the reset vector, the disk an APFS clone of DISK made
for this boot and removed after it (the image in the cache is never written), COM1 into DIR/<name>.serial, polled every 50 ms
from process start, then SIGINT at the last line. The times, seconds from process start to the first appearance of
  firmware   the firmware's boot manager picking the disk: "BdsDxe: loading Boot" (BdsDxe prints it on the console, COM1 here: the
             only console, no display) -- see MARKERS; GRUB's "GNU GRUB" is recorded beside it
  kernel     Linux's first line, "Linux version" (earlyprintk on the image's command line puts it on COM1 before the console is up)
  login      the getty's "login: " prompt
and every other line of EVENTS, as a timeline of where the time goes. The debug console (port 402H) is never on: OVMF's debug log
is not part of what is timed (except with --debug-log, an attribution aid, never in a timed comparison: OVMF's DEBUG log on
port 402H, natemu's `debug.io.debugcon` or QEMU's isa-debugcon there, each byte an exit, every line stamped on the host as it
arrives: DIR/<name>.debug and DIR/<name>.debug.tsv, seconds from process start and the line, polled every 10 ms; the
record's `debug` the largest gaps between lines and each DXE driver's time from its load to the next one's). --until EVENT
stops a boot at that EVENT instead of the login prompt (an attribution run that needs only the firmware). --analyze (attribution
too) adds a unit to the clone (ANALYZE_UNIT) that waits for the boot's end and prints systemd-analyze's time, blame and
critical chain and the boot's warnings between the lines NATEMU-ANALYZE-BEGIN and -END on ttyS0; the boot then runs to the
END line, and every COM1 line is stamped on the host as it arrives (DIR/<name>.serial.tsv). COM1 is the only console on both sides (QEMU: -nodefaults, no display; natemu: no display device),
no network, no entropy device, one virtio-blk disk on PCI. The image's first boot would stop at systemd-firstboot's questions
("Please configure your system!"): the four answers run_io5.py gives on the command line are written into /etc/credstore of each boot's
clone first (seed_first_boot), the same on both sides.
natemu: the stub started from `--launch` (the case's launch file: engine.fexc, engine.runtime, engine.compile_cache, the
firmware boot's fixed settings) with boot.firmware.image, the disk clone, the vCPUs and COM1 set on it; --phases cold (the
launch's cache, "off" in the cases: nothing persisted, nothing reused) and warm (a cache directory in DIR filled by one
untimed boot of the same workload, then the timed boot reuses it); --natemu-set KEY=VALUE as boot.py. natemu's own files
are in DIR/<name>/ (launch.toml, stdout.log, stderr.log). QEMU (the pinned 11.1.2, `-accel tcg,thread=multi`, machine `pc` as boot.py's board, the stock image as the BIOS ROM
exactly as natemu maps it, variables in RAM on both): no translation cache survives a process, so there is one phase, `cold`.
--arch arm64 (--emu qemu only) is the reference of case fw-boot-qemu-arm64-hvf: the Debian 13 arm64 image of the same build, QEMU's `virt`
machine with `-accel hvf -cpu host` (the guest runs natively on the Mac: its kernel and userland are not x86 code, so only
the firmware phase compares with the x86-64 cases), edk2's ArmVirtQemu (QEMU 11.1.2's bundled edk2-aarch64-code.fd, pflash
with a blank variable store), the PL011 as the only console, the same markers and credentials (the arm64 image's root
partition is at the same offset). Exit 0 every boot reached login, 1 one did not (the record says where each stopped, and for a process that exited, its status
and the end of its stderr), 3 all reached but a foreign VM process ran (`contended`). Appends one JSON line per boot to
DIR/fwboot.jsonl and writes DIR/fwboot.json (the table). Run it under the VM lock with no other VM running.
"""
import argparse, json, os, pathlib, re, shutil, signal, subprocess, sys, time

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
sys.path.insert(0, str(HERE.parent.parent))
import boot  # noqa: E402  (foreign(), QCPU: the plain-kernel boot's helpers)
from testkit.launch import Natemu  # noqa: E402  (natemu starts only through testkit.launch)
from testkit.launchfile import LaunchFile  # noqa: E402

# The console lines of a firmware boot of the cloud image, in the order they appear (name, regex, searched in the serial text).
# The first three after `firmware` are the headline times.
EVENTS = (
    ('bds', r'BdsDxe: (?:loading|starting) Boot'),      # OVMF's boot manager, from its console output (PlatformBootManagerLib connects COM1)
    ('grub', r'GNU GRUB'),                              # GRUB's menu or its prompt on the serial terminal
    ('loading_linux', r'Loading Linux'),                # GRUB, after its menu
    ('kernel', r'Linux version \d'),                    # the kernel's first printk
    ('init', r'Run /init as init process'),             # the initramfs's /init: the kernel is up
    ('systemd', r'Welcome to \x1b?\S*Debian|systemd\[1\]: systemd \d+'),
    ('login', r'login: '),
)
HEADLINE = {'firmware': 'bds', 'kernel': 'kernel', 'login': 'login'}
FW_MARKER = 'bds'
GUEST_LAST = 'login'
RAM_MB = 2048


def qemu_command(a, fw, disk, serial, n, debug=None):
    dbg = ['-debugcon', f'file:{debug}', '-global', 'isa-debugcon.iobase=0x402'] if debug else []
    return [a.qemu, *dbg, '-nodefaults', '-machine', f'pc,hpet=off,i8042={"on" if getattr(a, "qemu_i8042", False) else "off"},vmport=off', '-accel', 'tcg,thread=multi', '-cpu', boot.QCPU,
            '-m', str(a.ram or RAM_MB), '-smp', str(n), '-bios', str(fw),
            '-drive', f'file={disk},format=raw,if=none,id=d,cache=writeback,aio=threads', '-device', 'virtio-blk-pci,drive=d' + (',disable-legacy=on' if getattr(a, 'qemu_modern', False) else ''),
            '-display', 'none', '-monitor', 'none', '-serial', f'file:{serial}', '-no-reboot']


def qemu_arm64_command(a, fw, disk, serial, n):
    """The reference boot of the arm64 guest: QEMU's `virt` machine on the Hypervisor framework (the guest's instructions run on
    the host's cores, no translation), edk2's ArmVirtQemu as the pflash code image (read-only) with a blank variable store, the
    same disk on virtio-blk (PCIe), COM1's counterpart (the PL011) as the only console."""
    vars_ = pathlib.Path(a.out) / f'arm64-{n}cpu.vars'
    with open(vars_, 'wb') as f: f.truncate(64 * 1024 * 1024)             # the code image's size: a blank store (all zero)
    return [a.qemu, '-nodefaults', '-machine', 'virt', '-accel', 'hvf', '-cpu', 'host', '-m', str(a.ram or RAM_MB), '-smp', str(n),
            '-drive', f'if=pflash,format=raw,unit=0,readonly=on,file={fw}', '-drive', f'if=pflash,format=raw,unit=1,file={vars_}',
            '-drive', f'file={disk},format=raw,if=none,id=d,cache=writeback,aio=threads', '-device', 'virtio-blk-pci,drive=d',
            '-display', 'none', '-monitor', 'none', '-serial', f'file:{serial}', '-no-reboot']


def natemu_launch(a, fw, disk, serial, n, cache, debug=None) -> LaunchFile:
    """The case's launch file (RAM, the PCI root disk's place and the fixed settings are its) with this boot's settings: the
    firmware image, the vCPUs, the disk clone, COM1, a warm boot's cache folder and, with --debug-log, the debug console's
    file."""
    lf = LaunchFile.load(a.launch).set('boot.firmware.image', str(fw)).set('machine.vcpus', int(n)) \
        .set('disk.root.path', str(disk)).set('serial.output', str(serial))
    if a.ram: lf.set('machine.ram', f'{a.ram}M')
    if cache: lf.set('engine.compile_cache', str(cache))
    if debug: lf.set('debug.io.debugcon', str(debug))
    return lf


def events(text):
    """{name: character offset of its first appearance} for the EVENTS in `text`, each only after the one before it that was
    found (a repeat or an earlier echo of the same words cannot move a later line before an earlier one)."""
    found, pos = {}, 0
    for name, rx in EVENTS:
        m = re.compile(rx).search(text, pos)
        if m: found[name] = m.start(); pos = m.start()
    return found


def clone_disk(src, dest):
    dest.unlink(missing_ok=True)
    if subprocess.run(['cp', '-c', str(src), str(dest)], capture_output=True).returncode != 0: shutil.copyfile(src, dest)
    dest.chmod(0o644)                    # the cache's image is read-only; the guest writes its clone


E2 = pathlib.Path('/opt/homebrew/opt/e2fsprogs/sbin')           # the framework's declared e2fsprogs (testkit.inputs.e2fsprogs)
ROOT_OFFSET = 262144 * 512                                       # partition 1 of the image's GPT (tests/io/run_io5.py)
# What systemd-firstboot would ask on the console ("Please configure your system! -- Press any key"), answered as run_io5.py
# answers it (there on the kernel command line) but as files in /etc/credstore, which the firmware boot's GRUB command line
# cannot carry: the same four credentials, written into this boot's clone before it starts (untimed).
CREDENTIALS = {'firstboot.locale': 'C.UTF-8', 'firstboot.timezone': 'UTC', 'firstboot.keymap': 'us', 'passwd.plaintext-password.root': 'natemu'}


ANALYZE_SCRIPT = r'''#!/bin/sh
# natemu fwboot.py --analyze: the boot's own account of its time, on the serial console once it has finished. Written to a
# file first and copied to ttyS0 after the serial getty has started (its hangup of the line would cut a longer write).
systemctl is-system-running --wait >/dev/null 2>&1
f=/run/natemu-analyze.txt
{
echo NATEMU-ANALYZE-BEGIN
cat /proc/uptime
cat /proc/cmdline
grep . /sys/devices/system/cpu/vulnerabilities/*
dmesg | grep -i -E 'spectre|mds|retbleed|srso|gds|rfds|bhi|its|vmscape|mmio stale|tsx|l1tf|meltdown|isolation|ibrs|ibpb|verw|call depth'
systemd-analyze time
systemd-analyze blame --no-pager | head -n 60
systemd-analyze critical-chain --no-pager
echo NATEMU-ANALYZE-WARNINGS
journalctl -b -o short-monotonic --no-pager -p warning | tail -n 80
echo NATEMU-ANALYZE-END
} >$f 2>&1
sleep 3
cat $f >/dev/ttyS0
'''
ANALYZE_UNIT = '''[Unit]
Description=natemu boot analysis (fwboot.py --analyze)
After=multi-user.target getty.target serial-getty@ttyS0.service

[Service]
Type=simple
ExecStart=/usr/local/sbin/natemu-analyze

[Install]
WantedBy=multi-user.target
'''
ANALYZE_END = 'NATEMU-ANALYZE-END'


def seed_analyze(disk, work):
    """Write the analysis unit and its script into the clone `disk` (never the cached image), enabled for multi-user.target."""
    sf, uf = work / 'natemu-analyze', work / 'natemu-analyze.service'
    sf.write_text(ANALYZE_SCRIPT); uf.write_text(ANALYZE_UNIT)
    unit = '/etc/systemd/system/natemu-analyze.service'
    script = [f'write {sf} /usr/local/sbin/natemu-analyze', 'sif /usr/local/sbin/natemu-analyze mode 0100755',
              f'write {uf} {unit}', f'sif {unit} mode 0100644', 'mkdir /etc/systemd/system/multi-user.target.wants',
              f'symlink /etc/systemd/system/multi-user.target.wants/natemu-analyze.service {unit}']
    r = subprocess.run([str(E2 / 'debugfs'), '-w', '-f', '-', f'{disk}?offset={ROOT_OFFSET}'], input='\n'.join(script) + '\n',
                       capture_output=True, text=True)
    sf.unlink(missing_ok=True); uf.unlink(missing_ok=True)
    check = subprocess.run([str(E2 / 'debugfs'), '-R', 'ls -l /etc/systemd/system/multi-user.target.wants', f'{disk}?offset={ROOT_OFFSET}'],
                           capture_output=True, text=True).stdout
    if 'natemu-analyze.service' not in check: raise SystemExit(f'debugfs could not seed the analysis unit in {disk}: {r.stderr[-300:]}')


def append_kernel_args(disk, work, args):
    """Append `args` to every `linux` line of /boot/grub/grub.cfg in the clone `disk` (the image's GRUB reads it there)."""
    cfg = work / 'grub.cfg'
    cfg.unlink(missing_ok=True)
    subprocess.run([str(E2 / 'debugfs'), '-R', f'dump /boot/grub/grub.cfg {cfg}', f'{disk}?offset={ROOT_OFFSET}'], capture_output=True)
    text = cfg.read_text()
    new, n = re.subn(r'^(\s*linux\s+\S+.*)$', lambda m: m.group(1) + ' ' + args, text, flags=re.M)
    if not n: raise SystemExit(f'no linux line in {disk}:/boot/grub/grub.cfg')
    cfg.write_text(new)
    r = subprocess.run([str(E2 / 'debugfs'), '-w', '-f', '-', f'{disk}?offset={ROOT_OFFSET}'],
                       input=f'rm /boot/grub/grub.cfg\nwrite {cfg} /boot/grub/grub.cfg\nsif /boot/grub/grub.cfg mode 0100444\n', capture_output=True, text=True)
    cfg.unlink(missing_ok=True)
    check = work / 'grub.check'
    subprocess.run([str(E2 / 'debugfs'), '-R', f'dump /boot/grub/grub.cfg {check}', f'{disk}?offset={ROOT_OFFSET}'], capture_output=True)
    ok = check.is_file() and args in check.read_text(); check.unlink(missing_ok=True)
    if not ok: raise SystemExit(f'debugfs could not rewrite grub.cfg in {disk}: {r.stderr[-300:]}')


def seed_first_boot(disk, work):
    """Write CREDENTIALS into the root file system of the clone `disk` (never the cached image)."""
    script = ['mkdir /etc/credstore', 'sif /etc/credstore mode 040700']      # the image has the (empty) directory: mkdir then says so
    for k, v in CREDENTIALS.items():
        f = work / f'cred-{k}'; f.write_text(v)
        script += [f'write {f} /etc/credstore/{k}', f'sif /etc/credstore/{k} mode 0100600']
    r = subprocess.run([str(E2 / 'debugfs'), '-w', '-f', '-', f'{disk}?offset={ROOT_OFFSET}'], input='\n'.join(script) + '\n',
                       capture_output=True, text=True)
    for k in CREDENTIALS: (work / f'cred-{k}').unlink(missing_ok=True)
    check = subprocess.run([str(E2 / 'debugfs'), '-R', 'ls -l /etc/credstore', f'{disk}?offset={ROOT_OFFSET}'], capture_output=True, text=True).stdout
    if not all(k in check for k in CREDENTIALS): raise SystemExit(f'debugfs could not seed /etc/credstore in {disk}: {r.stderr[-300:]} {r.stdout[-300:]}')


DRIVER = re.compile(r'Loading (?:driver|PEIM) at 0x[0-9A-Fa-f]+ EntryPoint=0x[0-9A-Fa-f]+ (\S+)')


class DebugLog:
    """The debug console's file read as it grows: each complete line with the host time it was first seen."""
    def __init__(self, path):
        self.path, self.pos, self.part, self.lines = path, 0, b'', []

    def poll(self, now):
        try:
            with open(self.path, 'rb') as f: f.seek(self.pos); data = f.read()
        except FileNotFoundError: return
        self.pos += len(data)
        *done, self.part = (self.part + data).split(b'\n')
        for l in done: self.lines.append((now, l.decode(errors='replace').rstrip('\r')))

    def write(self, out):
        out.write_text(''.join(f'{t:.3f}\t{l}\n' for t, l in self.lines))

    def summary(self, top=30):
        """The `top` largest gaps between consecutive lines (the line before it is what ran) and each driver's time from its
        load to the next load."""
        L = self.lines
        gaps = sorted(((L[i + 1][0] - L[i][0], L[i][0], L[i][1], L[i + 1][1]) for i in range(len(L) - 1)), reverse=True)[:top]
        loads = [(t, m.group(1)) for t, l in L if (m := DRIVER.search(l))]
        drivers = sorted(((loads[i + 1][0] - loads[i][0], loads[i][1], loads[i][0]) for i in range(len(loads) - 1)), reverse=True)[:top]
        return dict(lines=len(L), first=L[0][0] if L else None, last=L[-1][0] if L else None,
                    gaps=[dict(gap=round(g, 3), at=round(t, 3), before=b[:160], after=n[:160]) for g, t, b, n in gaps],
                    drivers=[dict(time=round(g, 3), driver=d, at=round(t, 3)) for g, d, t in drivers],
                    last_load=dict(driver=loads[-1][1], at=round(loads[-1][0], 3)) if loads else None)


def one_boot(a, emu, fw, n, tag, cache, timed):
    """One boot to the login prompt (or the cap, or the process's end): the record."""
    out = pathlib.Path(a.out)
    name = f'{emu}-{n}cpu-{tag}'
    disk, serial = out / f'{name}.disk', out / f'{name}.serial'
    clone_disk(a.disk, disk)
    seed_first_boot(disk, out)
    if a.analyze: seed_analyze(disk, out)
    if a.kernel_args: append_kernel_args(disk, out, a.kernel_args)
    serial.unlink(missing_ok=True)
    slog = DebugLog(serial) if a.analyze else None
    debug = out / f'{name}.debug' if a.debug_log else None
    if debug: debug.unlink(missing_ok=True)
    dlog = DebugLog(debug) if debug else None
    vm = Natemu(a.natemu, natemu_launch(a, fw, disk, serial, n, cache, debug), out / name,
                [w for kv in a.natemu_set for w in ('--set', kv)]) if emu == 'natemu' else None
    if vm: stderr_path = out / name / 'stderr.log'
    else:
        stderr_path = out / f'{name}.stderr'
        cmd = [str(c) for c in (qemu_arm64_command(a, fw, disk, serial, n) if a.arch == 'arm64' else qemu_command(a, fw, disk, serial, n, debug))]
    t0 = time.monotonic()
    if vm: vm.start(); p = vm.proc; cmd = [str(c) for c in p.args]
    else: p = subprocess.Popen(cmd, stdin=subprocess.DEVNULL, stdout=open(out / f'{name}.stdout', 'w'), stderr=open(stderr_path, 'w'))
    seen, others, last, text = {}, set(), 0.0, ''
    while time.monotonic() - t0 < a.cap and p.poll() is None:
        time.sleep(0.01 if dlog else 0.05)
        now = time.monotonic() - t0
        if dlog: dlog.poll(now)
        if slog: slog.poll(now)
        if now - last >= 0.5:
            others |= boot.foreign(p.pid); last = now
        try: text = open(serial, errors='replace').read()
        except FileNotFoundError: continue
        for k in events(text):
            seen.setdefault(k, now)
        if a.until in seen and (not slog or ANALYZE_END in text): break
    exited = p.poll() is not None
    if not exited:
        if vm: vm.stop()
        else:
            p.send_signal(signal.SIGINT)
            try: p.wait(10)
            except subprocess.TimeoutExpired: p.kill(); p.wait()
    rc = p.returncode
    text = open(serial, errors='replace').read() if serial.exists() else ''
    stderr = open(stderr_path, errors='replace').read()
    disk.unlink(missing_ok=True)
    reached = a.until in seen
    (out / f'arm64-{n}cpu.vars').unlink(missing_ok=True)
    if dlog:
        dlog.poll(time.monotonic() - t0); dlog.write(out / f'{name}.debug.tsv')
    if slog:
        slog.poll(time.monotonic() - t0); slog.write(out / f'{name}.serial.tsv')
        if ANALYZE_END in text:
            b = text.rfind('NATEMU-ANALYZE-BEGIN')
            (out / f'{name}.analyze.txt').write_text(re.sub(r'\x1b\[[0-9;=?]*[A-Za-z]', '', text[b:text.find(ANALYZE_END, b) + len(ANALYZE_END)]))
    rec = dict(name=name, emu=emu, arch=a.arch, vcpus=n, phase=tag, timed=timed, reached=reached, times={k: round(v, 2) for k, v in seen.items()},
               stopped_after=None if reached else round(time.monotonic() - t0, 1), process_exited=exited and not reached,
               rc=rc, contended=sorted(others), serial_bytes=len(text.encode()), cmd=cmd, stderr=stderr[-600:],
               serial_tail=text[-300:] if not reached else '', **({'debug': dlog.summary()} if dlog else {}))
    open(out / 'fwboot.jsonl', 'a').write(json.dumps(rec) + '\n')
    if not reached:
        why = (f'the process exited with status {rc} before the login prompt' if exited else f'no login prompt within {a.cap:.0f} s')
        last_seen = max(seen, key=seen.get) if seen else 'none'
        print(f'{name}: NOT REACHED: {why}; last line seen: {last_seen}; stderr: {stderr.strip()[-400:]!r}', flush=True)
    else:
        print(f'{name}: ' + ' '.join(f'{k}={v:.1f}s' for k, v in seen.items()) + (' (untimed fill)' if not timed else ''), flush=True)
    return rec


def main():
    ap = argparse.ArgumentParser(description=__doc__.split('\n\n')[0])
    for k in ('--out', '--emu', '--disk', '--vcpus'): ap.add_argument(k, required=True)
    ap.add_argument('--firmware', required=True)
    ap.add_argument('--arch', default='x86_64', choices=('x86_64', 'arm64'), help='arm64: QEMU only, a different guest architecture (--qemu is then qemu-system-aarch64, --firmware its edk2-aarch64-code.fd): a reference whose firmware phase alone compares')
    ap.add_argument('--phases', default='cold,warm')
    ap.add_argument('--reps', type=int, default=1)
    ap.add_argument('--cap', type=float, default=900)
    ap.add_argument('--ram', type=int, help='MiB (QEMU: the default; natemu: the launch file\'s machine.ram unless given)')
    ap.add_argument('--qemu', default='/opt/homebrew/bin/qemu-system-x86_64')
    ap.add_argument('--launch', help="natemu: the case's launch file (the framework's {launch})")
    ap.add_argument('--natemu', default=str(boot.ROOT / 'target/release/natemu'))
    ap.add_argument('--natemu-set', action='append', default=[], metavar='KEY=VALUE')
    ap.add_argument('--debug-log', action='store_true', help="OVMF's debug console on, each line stamped as it arrives (attribution only)")
    ap.add_argument('--analyze', action='store_true', help="seed a unit that prints systemd-analyze's account on ttyS0 after the boot; stamp COM1's lines (attribution only)")
    ap.add_argument('--kernel-args', help="appended to the linux lines of the clone's /boot/grub/grub.cfg (an experiment's input change)")
    ap.add_argument('--qemu-modern', action='store_true', help="QEMU's virtio-blk modern-only (disable-legacy=on), as natemu's device")
    ap.add_argument('--qemu-i8042', action='store_true', help="QEMU's machine with its 8042 (PS/2 keyboard), as natemu's board has one")
    ap.add_argument('--until', default=GUEST_LAST, choices=[e for e, _ in EVENTS], help='the console event that ends a boot')
    a = ap.parse_args()
    if a.emu not in ('natemu', 'qemu'): ap.error('--emu natemu|qemu')
    if a.arch == 'arm64' and a.emu != 'qemu': ap.error('--arch arm64 is a QEMU reference: --emu qemu')
    if a.emu == 'natemu' and not a.launch: ap.error('--emu natemu needs --launch')
    a.out = pathlib.Path(a.out); a.out.mkdir(parents=True, exist_ok=True)
    fw = pathlib.Path(a.firmware)
    phases = ['cold'] if a.emu == 'qemu' else a.phases.split(',')
    recs = []
    for n in (int(x) for x in a.vcpus.split(',')):
        for phase in phases:
            cache = None
            if phase == 'warm':
                cache = a.out / f'compile-cache-{n}'
                shutil.rmtree(cache, ignore_errors=True)
                one_boot(a, a.emu, fw, n, 'fill', cache, False)          # untimed: fills the cache with this workload
            try:
                for r in range(a.reps): recs.append(one_boot(a, a.emu, fw, n, phase if a.reps == 1 else f'{phase}{r}', cache, True))
            finally:
                if cache: shutil.rmtree(cache, ignore_errors=True)
    table = []
    for r in recs:
        row = {'emu': r['emu'], 'arch': r['arch'], 'vcpus': r['vcpus'], 'phase': r['phase'], 'reached': r['reached'], 'contended': r['contended']}
        row.update({k: r['times'].get(e) for k, e in HEADLINE.items()})
        table.append(row)
    (a.out / 'fwboot.json').write_text(json.dumps({'markers': {k: dict(EVENTS)[e] for k, e in HEADLINE.items()}, 'rows': table,
                                                    'firmware': str(fw)}, indent=1) + '\n')
    print(json.dumps(table))
    sys.exit(1 if not all(r['reached'] for r in recs) else 3 if any(r['contended'] for r in recs) else 0)


if __name__ == '__main__':
    main()
