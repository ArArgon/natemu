"""One boot of a guest made of a Debian userland's initramfs (testkit/guest_userland.py) on the Debian 6.12.107 kernel, its
console kept, under natemu or the pinned QEMU on this Mac or under KVM on the x86 machine; what the guest benchmarks
(tests/bench) share."""
import os
import re
import shlex
import subprocess
import time
from pathlib import Path

from testkit.artifacts import BENCH_BUILDER
from testkit.contention import others
from testkit.launch import Natemu, stop_group
from testkit.launchfile import LaunchFile
from testkit.qemu_machine import QCPU, QMACHINE


SNAPSHOT = '20261120T000000Z'    # = the recipes' SNAP (tools/bench/*/container.sh): Debian's QEMU for the kvm reference


def natemu_launch(args, initrd: Path, cmdline: str, serial: Path, perf: Path | None = None,
                  cache: Path | str | None = None, cache_mb: int | None = None, sample: tuple | None = None) -> LaunchFile:
    """The case's launch file (`args.launch`: the framework's rendered one, with engine.fexc, engine.runtime and the compile
    cache the case names, 'off' in the guest benchmarks: every boot translates from nothing) with this boot's settings: the
    kernel, `initrd`, command line, vCPUs, RAM and console file. `cache`: a persistent cache folder instead (a warm boot),
    with `cache_mb` its cap in MiB (natemu's own default without); `perf`: its timing log there; `sample` (NAME, US): the EL0
    sampler every US us into NAME.samples and NAME.objects (`debug.profile`, a resident built with `perf` and `profile`),
    as tools/bench/run.py --sample-us."""
    lf = LaunchFile.load(args.launch).set('boot.kernel.image', str(args.kernel)).set('boot.kernel.initrd', str(initrd)) \
        .set('boot.kernel.cmdline', cmdline).set('machine.vcpus', int(args.vcpus)).set('machine.ram', f'{args.ram}G') \
        .set('serial.output', str(serial))
    if cache is not None:
        lf.set('engine.compile_cache', str(cache))
        if cache_mb: lf.set('engine.compile_cache_mb', int(cache_mb))
    if perf: lf.set('debug.run.perf_log', str(perf))
    if sample: lf.set('debug.profile.name', str(sample[0])).set('debug.profile.interval_us', int(sample[1]))
    return lf


def runtime_of(args) -> Path:
    """The resident the case's launch file names (engine.runtime)."""
    return Path(LaunchFile.load(args.launch).get('engine.runtime'))


def natemu_command(args, initrd: Path, cmdline: str, serial: Path, perf: Path | None = None,
                   cache: Path | str | None = None, cache_mb: int | None = None, sample: tuple | None = None) -> Natemu:
    """natemu, not yet started, from natemu_launch's file (its own files in the folder named like the console file without
    its suffix: OUT/boot-I/launch.toml, stdout.log, stderr.log) and the case's `--natemu-set` words."""
    return Natemu(args.natemu, natemu_launch(args, initrd, cmdline, serial, perf, cache, cache_mb, sample), Path(serial).with_suffix(''),
                  [w for kv in args.natemu_set for w in ('--set', kv)])


def cache_size(d: Path) -> dict:
    """A compile-cache folder's packs: how many, and their bytes."""
    packs = list(d.glob('*.pack')) if d.is_dir() else []
    return {'packs': len(packs), 'bytes': sum(p.stat().st_size for p in packs)}


def qemu_command(args, initrd: Path, cmdline: str, serial: Path) -> list:
    """The pinned qemu-system-x86_64, TCG thread=multi, the guest benchmarks' board and CPU model."""
    return [args.qemu, '-nodefaults', '-machine', f'{QMACHINE},hpet=off,i8042=off,vmport=off', '-accel', 'tcg,thread=multi',
            '-cpu', QCPU, '-m', str(args.ram * 1024), '-smp', str(args.vcpus), '-kernel', args.kernel, '-initrd', initrd,
            '-append', cmdline, '-display', 'none', '-monitor', 'none', '-serial', f'file:{serial}', '-no-reboot']


class Stamper:
    """Writes the console lines a sampled boot's report cuts phases at, stamped on arrival with CLOCK_UPTIME_RAW ns (the
    samples' clock), as tools/bench/run.py's NAME.markers.tsv: `NS TAB TEXT`, TEXT being `marks`' replacement for the first
    line each of its patterns matches (`(regex, text)`, `\\1` taking a group), so tests/bench/sample_report.py reads them
    as NATEMU-BENCH-START, -END and -KTEXT lines."""

    def __init__(self, path: Path, marks: list):
        self.f, self.marks, self.done, self.lines = open(path, 'w'), [(re.compile(r), t) for r, t in marks], set(), 0

    def feed(self, text: str, ns: int | None = None):
        lines = text[:text.rfind('\n') + 1].splitlines()
        ns = time.clock_gettime_ns(time.CLOCK_UPTIME_RAW) if ns is None else ns
        for line in lines[self.lines:]:
            for k, (rx, t) in enumerate(self.marks):
                if k not in self.done and (m := rx.search(line)):
                    self.done.add(k); self.f.write(f'{ns}\t{m.expand(t)}\n')
        self.lines = len(lines); self.f.flush()

    def close(self): self.f.close()


def boot_local(out: Path, i: int, cmd: 'list | Natemu', cap: float, stamper: Stamper | None = None) -> dict:
    """One boot on this Mac, its console in OUT/boot-I.serial (natemu's serial.output or the command's -serial file:), stdout
    and stderr beside it (natemu's in OUT/boot-I/): the console text, the seconds it took, whether it hit `cap`, its exit
    status and the other VMs seen while it ran (contended). `cmd`: a QEMU command line or a Natemu (started here, stopped
    at the end). `stamper`: fed the console as it arrives (a sampled boot's markers)."""
    serial = out / f'boot-{i}.serial'
    serial.unlink(missing_ok=True)
    before = others()
    t0 = time.monotonic()
    if isinstance(cmd, Natemu): cmd.start(); p = cmd.proc; command = [str(c) for c in p.args]
    else:
        command = [str(c) for c in cmd]
        p = subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=open(out / f'boot-{i}.stdout', 'wb'),
                             stderr=open(out / f'boot-{i}.stderr', 'wb'), start_new_session=True)
    seen, last, capped = set(before), 0.0, False

    def stamp():
        if stamper and serial.exists(): stamper.feed(serial.read_text(errors='replace'))
    try:
        while p.poll() is None:
            if time.monotonic() - t0 > cap: capped = True; break
            time.sleep(0.25)
            stamp()
            if time.monotonic() - last >= 0.5: seen |= set(others()); last = time.monotonic()
        stamp()
    finally:
        if isinstance(cmd, Natemu): cmd.stop()          # also one that ended by itself: it confirms its settings
        elif p.poll() is None: stop_group(p)
        if stamper: stamper.close()
    return {'text': serial.read_text(errors='replace') if serial.exists() else '', 'seconds': round(time.monotonic() - t0, 2),
            'capped': capped, 'exit': p.returncode, 'contended': sorted(seen), 'command': command}


def boots_kvm(args, initrd: Path, cmdlines: list, tag: str) -> list:
    """Every boot on the x86 machine NATEMU_X86_HOST (ssh, Docker, /dev/kvm), in one container run of the builds' pinned
    image with Debian's QEMU (at the recipes' snapshot) installed once, `-cpu` QCPU, under a lock file there
    (~/natemu-TAG-reference/.lock) so no other reference boot of this kind runs beside it. The kernel and initramfs are
    copied to a run folder there, each boot's console comes back as OUT/boot-I.serial, and the folder is removed. As
    boot_local's results, the reference's QEMU, CPU, kernel and load on the first."""
    host = os.environ.get('NATEMU_X86_HOST')
    if not host: raise SystemExit('--emu kvm needs NATEMU_X86_HOST=user@host (an x86-64 Linux machine with Docker and /dev/kvm)')
    ssh = ['ssh', '-o', 'BatchMode=yes', host]
    base = f'natemu-{tag}-reference'; run = f'{base}/run-{os.getpid()}'; name = f'natemu-{tag}-ref-{os.getpid()}'
    mark = f'{tag.upper()}-HOST'
    subprocess.run([*ssh, f'mkdir -p {run}'], check=True)
    try:
        subprocess.run(['scp', '-q', '-o', 'BatchMode=yes', str(args.kernel), str(initrd), f'{host}:{run}/'], check=True)
        qemu = [f'qemu-system-x86_64 -enable-kvm -cpu {QCPU} -nodefaults -machine pc,hpet=off,i8042=off,vmport=off '
                f'-m {args.ram * 1024} -smp {args.vcpus} -kernel /b/{args.kernel.name} -initrd /b/{initrd.name} '
                f'-append {shlex.quote(c)} -display none -monitor none -serial file:/b/boot-{i}.serial -no-reboot'
                for i, c in enumerate(cmdlines, 1)]
        loop = ' && '.join(f'echo "{mark} boot {i} start $(date +%s.%N)" && timeout {int(args.cap)} {q}; '
                           f'echo "{mark} boot {i} exit $? $(date +%s.%N)"' for i, q in enumerate(qemu, 1))
        guest = (f"rm -f /etc/apt/sources.list.d/*; echo 'deb [check-valid-until=no] http://snapshot.debian.org/archive/debian/{SNAPSHOT}/ "
                 "trixie main' > /etc/apt/sources.list; apt-get -o Acquire::Retries=5 update -qq > /dev/null 2>&1 && "
                 "apt-get -o Acquire::Retries=5 install -y -qq --no-install-recommends qemu-system-x86 > /dev/null 2>&1 && "
                 f'echo "{mark} $(qemu-system-x86_64 --version | head -1 | tr " " _) '
                 '$(grep -m1 "model name" /proc/cpuinfo | cut -d: -f2 | tr " " _) host-kernel=$(uname -r) load=$(cut -d" " -f1-3 /proc/loadavg | tr " " /)" && '
                 + loop)
        log = args.out / 'kvm.log'
        with open(log, 'wb') as f:
            subprocess.run([*ssh, f'flock $HOME/{base}/.lock docker run --rm --name {name} --device /dev/kvm -v $HOME/{run}:/b {BENCH_BUILDER} sh -c {shlex.quote(guest)}'],
                           stdout=f, stderr=subprocess.STDOUT, timeout=args.cap * len(cmdlines) + 900)
        host_lines = log.read_text(errors='replace')
        out = []
        for i in range(1, len(cmdlines) + 1):
            serial = args.out / f'boot-{i}.serial'; serial.unlink(missing_ok=True)
            subprocess.run(['scp', '-q', '-o', 'BatchMode=yes', f'{host}:{run}/boot-{i}.serial', str(serial)])
            ex = re.search(rf'{mark} boot {i} exit (\d+) ([0-9.]+)', host_lines)
            st = re.search(rf'{mark} boot {i} start ([0-9.]+)', host_lines)
            out.append({'text': serial.read_text(errors='replace') if serial.exists() else '',
                        'seconds': round(float(ex.group(2)) - float(st.group(1)), 2) if ex and st else None,
                        'capped': bool(ex and int(ex.group(1)) == 124), 'exit': int(ex.group(1)) if ex else None,
                        'contended': [], 'command': [qemu[i - 1]]})
        facts = re.search(rf'^{mark} (\S+) (\S+) host-kernel=(\S+) load=(\S+)', host_lines, re.M)
        if facts and out: out[0]['reference'] = dict(zip(('qemu', 'cpu', 'kernel', 'load'), facts.groups()))
        return out
    finally:
        subprocess.run([*ssh, f'docker rm -f {name} > /dev/null 2>&1; rm -rf {run}'], capture_output=True)
