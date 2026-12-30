#!/usr/bin/env python3
"""geekbench-*: Geekbench 7.1.2 and 6.7.3 CPU (single-core and multi-core) under natemu or QEMU, from pinned inputs
(docs/dev/benchmarks.md).

Driver: run_geekbench:Geekbench (tests/bench/family.toml). Parameters: emu natemu|qemu, version 7.1.2|6.7.3,
binary geekbench_avx2|geekbench_x86_64, vcpus, ram (GiB), boots, cap, perf_log.

The guest is the stock Debian 13 cloud image IO5 boots (input io5-inputs: disk.raw, vmlinuz, initrd.img) booted with
`mitigations=off` on both emulators (matching the other guest benchmarks), plus a second read-only virtio-blk disk
(`gb7.ext4` or `gb6.ext4`, built from the pinned Linux tarball) mounted at `/mnt` by label `gb7` or `gb6`. Each boot
masks apt timers, runs `/mnt/<binary> --cpu` (requiring outbound user-mode networking for Geekbench's result upload),
parses the printed Single-Core and Multi-Core scores and result URL, and powers off.

Results: OUT/result.json and OUT/bench.jsonl (one summary line). Exit 0 when every boot finished and parsed both
scores; 3 when another VM ran during a boot (contended: not comparable); 1 otherwise."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import dataclasses
import json
import re
import statistics
import types
from pathlib import Path

from io_common import digest, write_json
from testkit import driver as drivers, inputs as tinputs
from testkit.cache import clone
from testkit.cloud_image import CMDLINE, launch
from testkit.contention import others
from testkit.driver import Check, Driver, Group
from testkit.guest_files import serve_files
from testkit.launch import Natemu, stop_group
from testkit.launchfile import LaunchFile
from testkit.qemu_machine import QCPU, QEMU, QMACHINE

GB_VERSION = '7.1.2'
GB_TARBALL_SHA = '95bf6b6daaa69114fec0f512220e2465600151bd75af799a6548dcf427247c5f'  # = tests/resources.toml geekbench-tarball
GB6_VERSION = '6.7.3'
GB6_TARBALL_SHA = '9b50bfa3e99007f3ebb1fa3e58732204b88834f24af528ab69c363052b5f4b52'  # = tests/resources.toml geekbench6-tarball
GB_CMDLINE = f'{CMDLINE} mitigations=off'

VERSIONS = {
    GB_VERSION: {
        'input': 'geekbench-inputs', 'label': 'gb7', 'disk_id': 'gb7', 'image': 'gb7.ext4',
        'sha256': GB_TARBALL_SHA, 'url_ver': 'v7',
    },
    GB6_VERSION: {
        'input': 'geekbench6-inputs', 'label': 'gb6', 'disk_id': 'gb6', 'image': 'gb6.ext4',
        'sha256': GB6_TARBALL_SHA, 'url_ver': 'v6',
    },
}


def guest_script(version: str = GB_VERSION, binary: str = 'geekbench_avx2') -> str:
    spec = VERSIONS[version]
    label, url_ver = spec['label'], spec['url_ver']
    return rf'''#!/bin/bash
# geekbench.sh PHASE HOST: markers "GEEKBENCH ..." on the console; output in /root/gb/run.log.
P=$1 H=$2 L=/root/gb; mkdir -p $L /mnt
say() {{ echo "GEEKBENCH $*"; }}
say begin $P cpus=$(nproc) mem_mib=$(awk '/MemTotal/{{print int($2/1024)}}' /proc/meminfo) kernel=$(uname -r) ver={version} bin={binary}
say system $(systemctl is-system-running --wait)
systemctl mask --now apt-daily.timer apt-daily-upgrade.timer apt-daily.service apt-daily-upgrade.service >/dev/null 2>&1 || true
systemctl disable --now systemd-timesyncd.service >/dev/null 2>&1 || true
if ! mount -o ro LABEL={label} /mnt; then
  say mount-fail
  exit 1
fi
say start
( cd /mnt && ./{binary} --cpu ) 2>&1 | tee $L/run.log
rc=${{PIPESTATUS[0]}}
say exit $rc
single=$(awk '/Single-Core Score/{{print $NF; exit}}' $L/run.log)
multi=$(awk '/Multi-Core Score/{{print $NF; exit}}' $L/run.log)
url=$(grep -Eo 'https://browser\.geekbench\.com/{url_ver}/cpu/[0-9]+' $L/run.log | head -1)
say score single=${{single:-none}} multi=${{multi:-none}} url=${{url:-none}}
if [ "$rc" = 0 ] && [[ "$single" =~ ^[0-9]+$ ]] && [[ "$multi" =~ ^[0-9]+$ ]]; then
  say bench-ok
fi
umount /mnt >/dev/null 2>&1 || true
'''


def natemu_launch(args, disk: Path, gb_disk: Path, phase: str) -> LaunchFile:
    """The case's launch file with this boot's kernel, initramfs, command line, RAM, vCPUs, root clone and gb disk."""
    disk_id = VERSIONS[getattr(args, 'version', GB_VERSION)]['disk_id']
    lf = (LaunchFile.load(args.launch)
          .set('boot.kernel.image', str(args.inputs / 'vmlinuz'))
          .set('boot.kernel.initrd', str(args.inputs / 'initrd.img'))
          .set('boot.kernel.cmdline', GB_CMDLINE)
          .set('machine.ram', f'{args.ram}G')
          .set('machine.vcpus', int(args.vcpus))
          .set('disk.root.path', str(disk))
          .set(f'disk.{disk_id}.path', str(gb_disk)))
    if args.perf_log:
        lf.set('debug.run.perf_log', str(args.out / f'perf-{phase}.log'))
    return lf


def phase_command(args, disk: Path, gb_disk: Path, phase: str):
    """Build the emulator command for one boot: a `Natemu` launch or a QEMU argv list."""
    if args.emu == 'natemu':
        return Natemu(args.natemu, natemu_launch(args, disk, gb_disk, phase), args.out / phase,
                      [w for kv in getattr(args, 'natemu_set', []) for w in ('--set', kv)])
    return [args.qemu, '-nodefaults', '-machine', f'{QMACHINE},hpet=off,i8042=off,vmport=off',
            '-accel', 'tcg,thread=multi', '-cpu', QCPU, '-m', str(args.ram * 1024), '-smp', str(args.vcpus),
            '-kernel', str(args.inputs / 'vmlinuz'), '-initrd', str(args.inputs / 'initrd.img'),
            '-append', GB_CMDLINE, '-display', 'none', '-monitor', 'none', '-serial', 'stdio', '-no-reboot',
            '-drive', f'file={disk},format=raw,if=none,id=d0,cache=writeback,aio=threads',
            '-device', 'virtio-blk-pci,drive=d0,num-queues=1',
            '-drive', f'file={gb_disk},format=raw,readonly=on,if=none,id=d1,cache=writeback,aio=threads',
            '-device', 'virtio-blk-pci,drive=d1,num-queues=1',
            '-netdev', 'user,id=n', '-device', 'virtio-net-pci,netdev=n', '-device', 'virtio-rng-pci']


def markers(work: Path, phase: str) -> list[tuple[float, list[str]]]:
    """[(host seconds, marker words)] from launch's markers-PHASE.tsv."""
    f = work / f'markers-{phase}.tsv'
    if not f.exists():
        return []
    rows = [l.split('\t', 1) for l in f.read_text().splitlines() if '\t' in l]
    return [(int(ns) / 1e9, text.split()[1:]) for ns, text in rows]


def parse_boot(rows: list[tuple[float, list[str]]], serial_text: str) -> dict:
    """Extract Single-Core, Multi-Core, result URL, exit code and host wall time from one boot's markers and serial."""
    t_start = t_exit = None
    gb_exit = None
    single = multi = url = None
    for t, w in rows:
        if w == ['start'] and t_start is None:
            t_start = t
        elif w[:1] == ['exit'] and len(w) > 1 and t_exit is None:
            t_exit = t
            if re.fullmatch(r'-?\d+', w[1]):
                gb_exit = int(w[1])
        elif w[:1] == ['score']:
            kv = dict(tok.split('=', 1) for tok in w[1:] if '=' in tok)
            if kv.get('single', '').isdigit():
                single = int(kv['single'])
            if kv.get('multi', '').isdigit():
                multi = int(kv['multi'])
            if kv.get('url', '').startswith('https://'):
                url = kv['url']
    if single is None:
        m = re.search(r'Single-Core Score\s+(\d+)', serial_text)
        if m:
            single = int(m.group(1))
    if multi is None:
        m = re.search(r'Multi-Core Score\s+(\d+)', serial_text)
        if m:
            multi = int(m.group(1))
    if url is None:
        m = re.search(r'https://browser\.geekbench\.com/v[67]/cpu/\d+', serial_text)
        if m:
            url = m.group(0)
    wall = round(t_exit - t_start, 2) if (t_start is not None and t_exit is not None) else None
    return {'single_core': single, 'multi_core': multi, 'url': url, 'gb_exit': gb_exit, 'wall_s': wall}


def run(args) -> int:
    version = getattr(args, 'version', GB_VERSION)
    binary = getattr(args, 'binary', 'geekbench_avx2')
    spec = VERSIONS[version]
    args.out.mkdir(parents=True, exist_ok=True)
    recorded = json.loads((args.inputs / 'inputs.json').read_text())
    for name in ('disk.raw', 'vmlinuz', 'initrd.img'):
        assert digest(args.inputs / name) == recorded[name], name
    gb_recorded = json.loads((args.geekbench_inputs / 'inputs.json').read_text())
    gb_disk = args.geekbench_inputs / spec['image']
    assert gb_recorded['tarball_sha256'] == spec['sha256'], f'geekbench {version} tarball pin'
    assert digest(gb_disk) == gb_recorded[spec['image']], spec['image']

    serve = args.out / 'serve'
    serve.mkdir(exist_ok=True)
    (serve / 'geekbench.sh').write_text(guest_script(version, binary))
    server, host = serve_files(serve)

    result = {
        'name': 'geekbench', 'version': version, 'binary': binary, 'emu': args.emu,
        'vcpus': args.vcpus, 'ram_gib': args.ram, 'boots': args.boots,
        'inputs': recorded, 'geekbench_inputs': gb_recorded,
        'natemu': digest(args.natemu) if args.emu == 'natemu' else None,
        'command': [], 'phases': {},
    }
    contended = []
    phases = [f'bench-{b}' for b in range(1, args.boots + 1)]
    disk = args.out / 'disk.raw'
    try:
        for phase in phases:
            disk.unlink(missing_ok=True)
            clone(args.inputs / 'disk.raw', disk)
            print(f'{phase}: launching ({args.emu}, GB {version}, {binary})', flush=True)
            before = others()
            cmd = phase_command(args, disk, gb_disk, phase)
            if not result['command']:
                result['command'] = cmd.argv if isinstance(cmd, Natemu) else [str(c) for c in cmd]
            code, timed_out, seconds = launch(cmd, args.out, phase, host, args.cap, script='geekbench')
            rows = markers(args.out, phase)
            words = [w for _, w in rows]
            serial_f = args.out / f'serial-{phase}.log'
            serial_text = serial_f.read_bytes().decode(errors='replace').replace('\r', '') if serial_f.exists() else ''
            parsed = parse_boot(rows, serial_text)
            cont = before + others()
            contended += cont
            ok = (['bench-ok'] in words and code == 0 and not timed_out
                  and parsed['gb_exit'] == 0
                  and parsed['single_core'] is not None and parsed['multi_core'] is not None)
            r = {'exit': code, 'timed_out': timed_out, 'seconds': seconds,
                 **parsed, 'contended': cont, 'ok': ok}
            result['phases'][phase] = r
            print(f'{phase}: exit {code} in {seconds}s, ok {ok}, SC={parsed["single_core"]}, MC={parsed["multi_core"]}, '
                  f'wall={parsed["wall_s"]}s, url={parsed["url"]}', flush=True)
            if not ok:
                break
    finally:
        stop_group(server)
        disk.unlink(missing_ok=True)

    boots = [result['phases'][p] for p in phases if p in result['phases']]
    result['pass'] = len(boots) == args.boots and all(b['ok'] for b in boots)
    if result['pass']:
        result['single_core'] = int(round(statistics.median(b['single_core'] for b in boots)))
        result['multi_core'] = int(round(statistics.median(b['multi_core'] for b in boots)))
        result['wall_s'] = round(statistics.median(b['wall_s'] for b in boots if b['wall_s'] is not None), 2)
        result['urls'] = [b['url'] for b in boots if b['url']]
    write_json(args.out / 'result.json', result)
    summary = {k: result.get(k) for k in ('name', 'version', 'binary', 'emu', 'vcpus', 'ram_gib',
                                          'single_core', 'multi_core', 'wall_s', 'urls', 'pass')}
    (args.out / 'bench.jsonl').write_text(json.dumps(summary) + '\n')
    print('PASS' if result['pass'] else 'FAIL', args.out, flush=True)
    if result['pass'] and contended:
        return 3
    return 0 if result['pass'] else 1


class Geekbench(Driver):
    @dataclasses.dataclass
    class Params:
        emu: str
        version: str = GB_VERSION
        binary: str = 'geekbench_avx2'
        vcpus: int = 4
        ram: int = 8                    # GiB
        boots: int = 1
        cap: int = 1800                 # seconds per boot
        perf_log: bool = False

    def groups(self, ctx, case):
        return [Group(case.name)]

    def run(self, ctx, case, group):
        disks = ctx.out / 'inputs-src'      # writable: every boot writes a clone of disk.raw, which keeps its mode
        tinputs.writable_clone(ctx.need('io5-inputs'), disks)
        spec = VERSIONS[case.params.version]
        args = types.SimpleNamespace(**dataclasses.asdict(case.params), inputs=disks,
                                     geekbench_inputs=ctx.need(spec['input']),
                                     out=ctx.out, launch=None, natemu=None, natemu_set=[], qemu=QEMU)
        if args.emu == 'natemu':
            ctx.need('natemu')
            args.launch, args.natemu = ctx.launch_file, drivers.natemu().stub
        if args.emu == 'qemu':
            args.qemu = ctx.need('qemu-system') / 'qemu-system-x86_64'
        rc = run(args)
        why = 'contended: another VM ran during the measurement' if rc == 3 else f'exit {rc}: see the log and result.json in {ctx.out}'
        ctx.check(Check(case.name) if rc == 0 else Check(case.name, 'fail', [why]))
