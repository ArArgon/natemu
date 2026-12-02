#!/usr/bin/env python3
"""Firmware boots of the Debian cloud image through OVMF timed to three console lines, natemu or QEMU (docs/restructure/ovmf-plan.md,
P8; the pattern and the polling are tools/bench/boot.py's).

    python3 tools/bench/fwboot.py --out DIR --emu natemu|qemu --firmware OVMF.fd --disk DISK.raw --vcpus 1,4
        [--phases cold,warm] [--reps N] [--cap SECONDS] [--ram 2048]
        [--arch x86_64|arm64] [--qemu QEMU] [--fexc FEXC] [--natemu STUB] [--runtime FILE] [--natemu-set KEY=VALUE ...]

One boot: the firmware image (the framework's `ovmf` input, OVMF.fd) from the reset vector, the disk an APFS clone of DISK made
for this boot and removed after it (the image in the cache is never written), COM1 into DIR/<name>.serial, polled every 50 ms
from process start, then SIGINT at the last line. The times, seconds from process start to the first appearance of
  firmware   the firmware's boot manager picking the disk: "BdsDxe: loading Boot" (BdsDxe prints it on the console, COM1 here: the
             only console, no display) -- see MARKERS; GRUB's "GNU GRUB" is recorded beside it
  kernel     Linux's first line, "Linux version" (earlyprintk on the image's command line puts it on COM1 before the console is up)
  login      the getty's "login: " prompt
and every other line of EVENTS, as a timeline of where the time goes. The debug console (port 402H) is never on: OVMF's debug log
is not part of what is timed. COM1 is the only console on both sides (QEMU: -nodefaults, no display; natemu: no display device),
no network, no entropy device, one virtio-blk disk on PCI. The image's first boot would stop at systemd-firstboot's questions
("Please configure your system!"): the four answers run_io5.py gives on the command line are written into /etc/credstore of each boot's
clone first (seed_first_boot), the same on both sides.
natemu: the stub with `--firmware`; --phases cold (`--compile-cache off`: nothing persisted, nothing reused) and warm (a cache
directory in DIR filled by one untimed boot of the same workload, then the timed boot reuses it); --natemu-set KEY=VALUE as
boot.py. QEMU (the pinned 11.1.2, `-accel tcg,thread=multi`, machine `pc` as boot.py's board, the stock image as the BIOS ROM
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
import boot  # noqa: E402  (foreign(), QCPU: the plain-kernel boot's helpers)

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


def qemu_command(a, fw, disk, serial, n):
    return [a.qemu, '-nodefaults', '-machine', 'pc,hpet=off,i8042=off,vmport=off', '-accel', 'tcg,thread=multi', '-cpu', boot.QCPU,
            '-m', str(a.ram), '-smp', str(n), '-bios', str(fw),
            '-drive', f'file={disk},format=raw,if=none,id=d,cache=writeback,aio=threads', '-device', 'virtio-blk-pci,drive=d',
            '-display', 'none', '-monitor', 'none', '-serial', f'file:{serial}', '-no-reboot']


def qemu_arm64_command(a, fw, disk, serial, n):
    """The reference boot of the arm64 guest: QEMU's `virt` machine on the Hypervisor framework (the guest's instructions run on
    the host's cores, no translation), edk2's ArmVirtQemu as the pflash code image (read-only) with a blank variable store, the
    same disk on virtio-blk (PCIe), COM1's counterpart (the PL011) as the only console."""
    vars_ = pathlib.Path(a.out) / f'arm64-{n}cpu.vars'
    with open(vars_, 'wb') as f: f.truncate(64 * 1024 * 1024)             # the code image's size: a blank store (all zero)
    return [a.qemu, '-nodefaults', '-machine', 'virt', '-accel', 'hvf', '-cpu', 'host', '-m', str(a.ram), '-smp', str(n),
            '-drive', f'if=pflash,format=raw,unit=0,readonly=on,file={fw}', '-drive', f'if=pflash,format=raw,unit=1,file={vars_}',
            '-drive', f'file={disk},format=raw,if=none,id=d,cache=writeback,aio=threads', '-device', 'virtio-blk-pci,drive=d',
            '-display', 'none', '-monitor', 'none', '-serial', f'file:{serial}', '-no-reboot']


def natemu_command(a, fw, disk, serial, n, cache):
    return [a.natemu, *(['--runtime', a.runtime] if a.runtime else []), '--fexc', a.fexc, '--firmware', str(fw), '--vcpus', str(n),
            '--ram', f'{a.ram}M', '--serial', str(serial), '--disk', str(disk), '--virtio-transport', 'pci',
            '--compile-cache', str(cache) if cache else 'off', *(w for kv in a.natemu_set for w in ('--set', kv))]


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


def one_boot(a, emu, fw, n, tag, cache, timed):
    """One boot to the login prompt (or the cap, or the process's end): the record."""
    out = pathlib.Path(a.out)
    name = f'{emu}-{n}cpu-{tag}'
    disk, serial = out / f'{name}.disk', out / f'{name}.serial'
    clone_disk(a.disk, disk)
    seed_first_boot(disk, out)
    serial.unlink(missing_ok=True)
    cmd = [str(c) for c in (natemu_command(a, fw, disk, serial, n, cache) if emu == 'natemu' else qemu_arm64_command(a, fw, disk, serial, n) if a.arch == 'arm64'
                                else qemu_command(a, fw, disk, serial, n))]
    env = dict(os.environ); env.pop('NATEMU_PERF_LOG', None)
    t0 = time.monotonic()
    p = subprocess.Popen(cmd, env=env, stdin=subprocess.DEVNULL, stdout=open(out / f'{name}.stdout', 'w'), stderr=open(out / f'{name}.stderr', 'w'))
    seen, others, last, text = {}, set(), 0.0, ''
    while time.monotonic() - t0 < a.cap and p.poll() is None:
        time.sleep(0.05)
        now = time.monotonic() - t0
        if now - last >= 0.5:
            others |= boot.foreign(p.pid); last = now
        try: text = open(serial, errors='replace').read()
        except FileNotFoundError: continue
        for k in events(text):
            seen.setdefault(k, now)
        if GUEST_LAST in seen: break
    exited = p.poll() is not None
    if not exited:
        p.send_signal(signal.SIGINT)
        try: p.wait(10)
        except subprocess.TimeoutExpired: p.kill(); p.wait()
    rc = p.returncode
    text = open(serial, errors='replace').read() if serial.exists() else ''
    stderr = open(out / f'{name}.stderr', errors='replace').read()
    disk.unlink(missing_ok=True)
    reached = GUEST_LAST in seen
    (out / f'arm64-{n}cpu.vars').unlink(missing_ok=True)
    rec = dict(name=name, emu=emu, arch=a.arch, vcpus=n, phase=tag, timed=timed, reached=reached, times={k: round(v, 2) for k, v in seen.items()},
               stopped_after=None if reached else round(time.monotonic() - t0, 1), process_exited=exited and not reached,
               rc=rc, contended=sorted(others), serial_bytes=len(text.encode()), cmd=cmd, stderr=stderr[-600:],
               serial_tail=text[-300:] if not reached else '')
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
    for k in ('--out', '--emu', '--firmware', '--disk', '--vcpus'): ap.add_argument(k, required=True)
    ap.add_argument('--arch', default='x86_64', choices=('x86_64', 'arm64'), help='arm64: QEMU only, a different guest architecture (--qemu is then qemu-system-aarch64, --firmware its edk2-aarch64-code.fd): a reference whose firmware phase alone compares')
    ap.add_argument('--phases', default='cold,warm')
    ap.add_argument('--reps', type=int, default=1)
    ap.add_argument('--cap', type=float, default=900)
    ap.add_argument('--ram', type=int, default=RAM_MB, help='MiB (boot.py gives QEMU 2048 and natemu its 2 GiB default)')
    ap.add_argument('--qemu', default='/opt/homebrew/bin/qemu-system-x86_64')
    ap.add_argument('--fexc')
    ap.add_argument('--natemu', default=str(boot.ROOT / 'target/release/natemu'))
    ap.add_argument('--runtime')
    ap.add_argument('--natemu-set', action='append', default=[], metavar='KEY=VALUE')
    a = ap.parse_args()
    if a.emu not in ('natemu', 'qemu'): ap.error('--emu natemu|qemu')
    if a.arch == 'arm64' and a.emu != 'qemu': ap.error('--arch arm64 is a QEMU reference: --emu qemu')
    if a.emu == 'natemu' and not a.fexc: ap.error('--emu natemu needs --fexc')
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
