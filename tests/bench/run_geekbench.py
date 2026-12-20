#!/usr/bin/env python3
"""geekbench-*: Geekbench 7.1.2 CPU (single-core and multi-core) under natemu or QEMU, from pinned inputs
(docs/dev/benchmarks.md).

    tests/bench/run_geekbench.py run --emu natemu|qemu --inputs IO5_INPUTS --geekbench-inputs GB_INPUTS --out DIR
        [--vcpus 4] [--ram 8] [--boots 1] [--cap 1800]
        [--launch LAUNCH --natemu NATEMU [--perf-log] [--natemu-set KEY=VALUE ...]]
        [--qemu QEMU_SYSTEM]

The guest is the stock Debian 13 cloud image IO5 boots (input io5-inputs: disk.raw, vmlinuz, initrd.img) booted with
`mitigations=off` on both emulators (matching the other guest benchmarks), plus a second read-only virtio-blk disk
(`gb7.ext4`, input geekbench-inputs, built from the pinned Geekbench-7.1.2-Linux.tar.gz) mounted at `/mnt` by label
`gb7`. Each boot masks apt timers, runs `/mnt/geekbench_avx2 --cpu` (requiring outbound user-mode networking for
Geekbench's result upload), parses the printed Single-Core and Multi-Core scores and result URL, and powers off.

Results: OUT/result.json and OUT/bench.jsonl (one summary line). Exit 0 when every boot finished and parsed both
scores; 3 when another VM ran during a boot (contended: not comparable); 1 otherwise."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import argparse
import json
import re
import signal
import statistics
from pathlib import Path

from io_common import digest, write_json
from testkit.cache import clone
from testkit.launch import Natemu, stop_group
from testkit.launchfile import LaunchFile
from run_io5 import CMDLINE, QCPU, QEMU, launch, others, serve_files, stderr_log

GB_VERSION = '7.1.2'
GB_TARBALL_SHA = '95bf6b6daaa69114fec0f512220e2465600151bd75af799a6548dcf427247c5f'  # = tests/resources.toml geekbench-tarball
GB_CMDLINE = f'{CMDLINE} mitigations=off'

GUEST = r'''#!/bin/bash
# geekbench.sh PHASE HOST: markers "GEEKBENCH ..." on the console; output in /root/gb/run.log.
P=$1 H=$2 L=/root/gb; mkdir -p $L /mnt
say() { echo "GEEKBENCH $*"; }
say begin $P cpus=$(nproc) mem_mib=$(awk '/MemTotal/{print int($2/1024)}' /proc/meminfo) kernel=$(uname -r)
say system $(systemctl is-system-running --wait)
systemctl mask --now apt-daily.timer apt-daily-upgrade.timer apt-daily.service apt-daily-upgrade.service >/dev/null 2>&1 || true
systemctl disable --now systemd-timesyncd.service >/dev/null 2>&1 || true
if ! mount -o ro LABEL=gb7 /mnt; then
  say mount-fail
  exit 1
fi
say start
( cd /mnt && ./geekbench_avx2 --cpu ) > $L/run.log 2>&1
rc=$?
say exit $rc
single=$(awk '/Single-Core Score/{print $NF; exit}' $L/run.log)
multi=$(awk '/Multi-Core Score/{print $NF; exit}' $L/run.log)
url=$(grep -Eo 'https://browser\.geekbench\.com/v7/cpu/[0-9]+' $L/run.log | head -1)
say score single=${single:-none} multi=${multi:-none} url=${url:-none}
sed 's/^/GBOUT /' $L/run.log
if [ "$rc" = 0 ] && [[ "$single" =~ ^[0-9]+$ ]] && [[ "$multi" =~ ^[0-9]+$ ]]; then
  say bench-ok
fi
umount /mnt >/dev/null 2>&1 || true
'''


def guest_script() -> str:
    return GUEST


def natemu_launch(args, disk: Path, gb_disk: Path, phase: str) -> LaunchFile:
    """The case's launch file with this boot's kernel, initramfs, command line, RAM, vCPUs, root clone and gb7 disk."""
    lf = (LaunchFile.load(args.launch)
          .set('boot.kernel.image', str(args.inputs / 'vmlinuz'))
          .set('boot.kernel.initrd', str(args.inputs / 'initrd.img'))
          .set('boot.kernel.cmdline', GB_CMDLINE)
          .set('machine.ram', f'{args.ram}G')
          .set('machine.vcpus', int(args.vcpus))
          .set('disk.root.path', str(disk))
          .set('disk.gb7.path', str(gb_disk)))
    if args.perf_log:
        lf.set('debug.run.perf_log', str(args.out / f'perf-{phase}.log'))
    return lf


def phase_command(args, disk: Path, gb_disk: Path, phase: str):
    """Build the emulator command for one boot: a `Natemu` launch or a QEMU argv list."""
    if args.emu == 'natemu':
        return Natemu(args.natemu, natemu_launch(args, disk, gb_disk, phase), args.out / phase,
                      [w for kv in getattr(args, 'natemu_set', []) for w in ('--set', kv)])
    return [args.qemu, '-nodefaults', '-machine', 'pc-i440fx-11.1,hpet=off,i8042=off,vmport=off',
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
    # Fallback parse directly from GBOUT lines in serial_text if marker was truncated.
    if single is None:
        m = re.search(r'Single-Core Score\s+(\d+)', serial_text)
        if m:
            single = int(m.group(1))
    if multi is None:
        m = re.search(r'Multi-Core Score\s+(\d+)', serial_text)
        if m:
            multi = int(m.group(1))
    if url is None:
        m = re.search(r'https://browser\.geekbench\.com/v7/cpu/\d+', serial_text)
        if m:
            url = m.group(0)
    wall = round(t_exit - t_start, 2) if (t_start is not None and t_exit is not None) else None
    return {'single_core': single, 'multi_core': multi, 'url': url, 'gb_exit': gb_exit, 'wall_s': wall}


def run(args) -> int:
    args.out.mkdir(parents=True, exist_ok=True)
    recorded = json.loads((args.inputs / 'inputs.json').read_text())
    for name in ('disk.raw', 'vmlinuz', 'initrd.img'):
        assert digest(args.inputs / name) == recorded[name], name
    gb_recorded = json.loads((args.geekbench_inputs / 'inputs.json').read_text())
    gb_disk = args.geekbench_inputs / 'gb7.ext4'
    assert gb_recorded['tarball_sha256'] == GB_TARBALL_SHA, 'geekbench tarball pin'
    assert digest(gb_disk) == gb_recorded['gb7.ext4'], 'gb7.ext4'

    serve = args.out / 'serve'
    serve.mkdir(exist_ok=True)
    (serve / 'geekbench.sh').write_text(guest_script())
    server, host = serve_files(serve)

    result = {
        'name': 'geekbench', 'version': GB_VERSION, 'emu': args.emu,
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
            print(f'{phase}: launching ({args.emu})', flush=True)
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
    summary = {k: result.get(k) for k in ('name', 'version', 'emu', 'vcpus', 'ram_gib',
                                          'single_core', 'multi_core', 'wall_s', 'urls', 'pass')}
    (args.out / 'bench.jsonl').write_text(json.dumps(summary) + '\n')
    print('PASS' if result['pass'] else 'FAIL', args.out, flush=True)
    if result['pass'] and contended:
        return 3
    return 0 if result['pass'] else 1


def main():
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    ap = argparse.ArgumentParser(description=__doc__.split('\n\n')[0])
    sub = ap.add_subparsers(dest='cmd', required=True)
    p = sub.add_parser('run')
    p.add_argument('--emu', choices=('natemu', 'qemu'), required=True)
    p.add_argument('--inputs', type=Path, required=True)
    p.add_argument('--geekbench-inputs', type=Path, required=True)
    p.add_argument('--out', type=Path, required=True)
    p.add_argument('--launch', type=Path)
    p.add_argument('--natemu', type=Path)
    p.add_argument('--qemu', default=QEMU)
    p.add_argument('--vcpus', type=int, default=4)
    p.add_argument('--ram', type=int, default=8)
    p.add_argument('--boots', type=int, default=1)
    p.add_argument('--cap', type=int, default=1800)
    p.add_argument('--perf-log', action='store_true')
    p.add_argument('--natemu-set', action='append', default=[], metavar='KEY=VALUE')
    args = ap.parse_args()
    if args.emu == 'natemu' and (not args.launch or not args.natemu):
        ap.error('--emu natemu requires --launch and --natemu')
    sys.exit(run(args))


if __name__ == '__main__':
    testenv.require_framework(__file__)
    main()
