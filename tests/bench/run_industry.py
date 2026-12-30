#!/usr/bin/env python3
"""Industry-standard Linux CPU benchmarks under natemu (docs/dev/benchmarks.md):
- `run_industry:SevenZip`    — 7-Zip 26.06 (`7zz b -mmt1` and `-mmt4`), pinned tarball (`sevenzip-inputs`).
- `run_industry:LinuxKbuild` — Linux 6.12.123 `defconfig` + `make -jN bzImage`, pinned tarball (`linux-kbuild-inputs`).
- `run_industry:Blender`     — Blender 5.3.0 OpenData CPU (`monster`, `junkshop`, `classroom`), pinned CLI (`blender-inputs`).

All cases boot the stock Debian 13 cloud image (`io5-inputs`) with `mitigations=off` and `compile_cache = "off"`.
`LinuxKbuild` and `Blender` run an untimed `prep` boot first (apt dependencies / tarball unpack / scene download onto
the cloned work disk) before the timed benchmark boot so network/apt setup is excluded from timings.

Results: OUT/result.json and OUT/bench.jsonl. Exit 0 on pass, 3 when another VM ran during the timed boot, 1 otherwise."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import dataclasses
import json
import re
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

BENCH_CMDLINE = f'{CMDLINE} mitigations=off'

SEVENZIP_VERSION = '26.06'
SEVENZIP_TARBALL_SHA = '2b539cf067b2ad48e1baa5093dbaa8818b73542d1222a0ffde9dc5f2922ea62e'
KBUILD_VERSION = '6.12.123'
KBUILD_TARBALL_SHA = '392e4f76ff9c70efabf4dc6d35ed340934b8b8c58e1c02fe8e19c53d842d37d5'
BLENDER_CLI_VERSION = '3.3.0'
BLENDER_CLI_TARBALL_SHA = 'a15e062179e7bf5cd20d58081f3c84cf87d56df3f596ffb0a11383638139324a'
BLENDER_VERSION = '5.3.0'


def markers(work: Path, phase: str) -> list[tuple[float, list[str]]]:
    """[(host seconds, marker words)] from launch's markers-PHASE.tsv."""
    f = work / f'markers-{phase}.tsv'
    if not f.exists():
        return []
    rows = [l.split('\t', 1) for l in f.read_text().splitlines() if '\t' in l]
    return [(int(ns) / 1e9, text.split()[1:]) for ns, text in rows]


def natemu_launch(args, root_disk: Path, work_disk: Path, phase: str, disk_id: str = 'work') -> LaunchFile:
    lf = (LaunchFile.load(args.launch)
          .set('boot.kernel.image', str(args.inputs / 'vmlinuz'))
          .set('boot.kernel.initrd', str(args.inputs / 'initrd.img'))
          .set('boot.kernel.cmdline', BENCH_CMDLINE)
          .set('machine.ram', f'{args.ram}G')
          .set('machine.vcpus', int(args.vcpus))
          .set('disk.root.path', str(root_disk))
          .set(f'disk.{disk_id}.path', str(work_disk)))
    if getattr(args, 'perf_log', False):
        lf.set('debug.run.perf_log', str(args.out / f'perf-{phase}.log'))
    return lf


def _read_serial(out: Path, phase: str) -> str:
    f = out / f'serial-{phase}.log'
    return f.read_bytes().decode(errors='replace').replace('\r', '') if f.exists() else ''


def _verify_io5(inputs_dir: Path) -> dict:
    recorded = json.loads((inputs_dir / 'inputs.json').read_text())
    for name in ('disk.raw', 'vmlinuz', 'initrd.img'):
        assert digest(inputs_dir / name) == recorded[name], name
    return recorded


# --- 7-Zip 26.06 ---

def sevenzip_script(threads: int = 4) -> str:
    return rf'''#!/bin/bash
set -u
P=$1 H=$2
say() {{ echo "SEVENZIP $*"; }}
say begin $P cpus=$(nproc) mem_mib=$(awk '/MemTotal/{{print int($2/1024)}}' /proc/meminfo) kernel=$(uname -r)
say system $(systemctl is-system-running --wait)
systemctl mask --now apt-daily.timer apt-daily-upgrade.timer apt-daily.service apt-daily-upgrade.service >/dev/null 2>&1 || true
systemctl disable --now systemd-timesyncd.service >/dev/null 2>&1 || true
mkdir -p /mnt/work
if ! mount -o ro LABEL=sevenzip /mnt/work; then
  say mount-fail
  exit 1
fi
sync; echo 3 > /proc/sys/vm/drop_caches || true
say 7z-1t-start
echo "=== 7Z-1T-BEGIN ==="
/mnt/work/7zz b -mmt1
rc1=$?
echo "=== 7Z-1T-END ==="
say 7z-1t-exit $rc1
say 7z-mt-start
echo "=== 7Z-MT-BEGIN ==="
/mnt/work/7zz b -mmt{threads}
rcm=$?
echo "=== 7Z-MT-END ==="
say 7z-mt-exit $rcm
umount /mnt/work >/dev/null 2>&1 || true
if [ "$rc1" = 0 ] && [ "$rcm" = 0 ]; then
  say bench-ok
fi
'''


def parse_7z_block(text: str) -> dict:
    d: dict = {}
    avr = re.search(r'Avr:\s+(\d+)\s+(\d+)\s+(\d+)\s*\|\s*(\d+)\s+(\d+)\s+(\d+)', text)
    if avr:
        d.update(
            comp_usage_pct=int(avr.group(1)), comp_kibs=int(avr.group(2)), comp_mips=int(avr.group(3)),
            decomp_usage_pct=int(avr.group(4)), decomp_kibs=int(avr.group(5)), decomp_mips=int(avr.group(6)),
        )
    m_tot = re.search(r'^Tot:\s*(.+)$', text, re.M)
    if m_tot:
        nums = [int(x) for x in re.findall(r'\d+', m_tot.group(1))]
        if len(nums) >= 3:
            d.update(tot_usage_pct=nums[0], tot_ru_mips=nums[1], tot_mips=nums[2])
        elif nums:
            d['tot_mips'] = nums[-1]
    return d


def parse_sevenzip_boot(rows: list[tuple[float, list[str]]], serial_text: str) -> dict:
    m1 = re.search(r'=== 7Z-1T-BEGIN ===\n(.*?)\n=== 7Z-1T-END ===', serial_text, re.S)
    mm = re.search(r'=== 7Z-MT-BEGIN ===\n(.*?)\n=== 7Z-MT-END ===', serial_text, re.S)
    t1_s = next((t for t, w in rows if w == ['7z-1t-start']), None)
    t1_e = next((t for t, w in rows if w[:1] == ['7z-1t-exit']), None)
    tm_s = next((t for t, w in rows if w == ['7z-mt-start']), None)
    tm_e = next((t for t, w in rows if w[:1] == ['7z-mt-exit']), None)
    p1 = parse_7z_block(m1.group(1).strip()) if m1 else {}
    pm = parse_7z_block(mm.group(1).strip()) if mm else {}
    p1['wall_s'] = round(t1_e - t1_s, 2) if (t1_s is not None and t1_e is not None) else None
    pm['wall_s'] = round(tm_e - tm_s, 2) if (tm_s is not None and tm_e is not None) else None
    return {'mmt1': p1, 'mmt_multi': pm}


def run_sevenzip(args) -> int:
    args.out.mkdir(parents=True, exist_ok=True)
    recorded = _verify_io5(args.inputs)
    sz_rec = json.loads((args.work_inputs / 'inputs.json').read_text())
    sz_disk = args.work_inputs / '7zip.ext4'
    assert sz_rec['tarball_sha256'] == SEVENZIP_TARBALL_SHA, 'sevenzip tarball pin'
    assert digest(sz_disk) == sz_rec['7zip.ext4'], '7zip.ext4'

    serve = args.out / 'serve'
    serve.mkdir(exist_ok=True)
    (serve / 'sevenzip.sh').write_text(sevenzip_script(args.vcpus))
    server, host = serve_files(serve)

    disk = args.out / 'disk.raw'
    phase = 'bench-1'
    try:
        disk.unlink(missing_ok=True)
        clone(args.inputs / 'disk.raw', disk)
        before = others()
        cmd = Natemu(args.natemu, natemu_launch(args, disk, sz_disk, phase), args.out / phase)
        code, timed_out, seconds = launch(cmd, args.out, phase, host, args.cap, script='sevenzip')
        rows = markers(args.out, phase)
        words = [w for _, w in rows]
        parsed = parse_sevenzip_boot(rows, _read_serial(args.out, phase))
        cont = before + others()
        ok = (['bench-ok'] in words and code == 0 and not timed_out
              and parsed['mmt1'].get('tot_mips') is not None
              and parsed['mmt_multi'].get('tot_mips') is not None)
        res = {
            'name': '7zip', 'version': SEVENZIP_VERSION, 'vcpus': args.vcpus, 'ram_gib': args.ram,
            'inputs': recorded, 'work_inputs': sz_rec, 'natemu': digest(args.natemu),
            'command': cmd.argv, 'exit': code, 'timed_out': timed_out, 'seconds': seconds,
            'contended': cont, 'pass': ok, **parsed,
        }
        write_json(args.out / 'result.json', res)
        summary = {
            'name': '7zip', 'version': SEVENZIP_VERSION, 'vcpus': args.vcpus,
            'mips_1t': parsed['mmt1'].get('tot_mips'), 'mips_mt': parsed['mmt_multi'].get('tot_mips'),
            'pass': ok,
        }
        (args.out / 'bench.jsonl').write_text(json.dumps(summary) + '\n')
        if ok and cont:
            return 3
        return 0 if ok else 1
    finally:
        stop_group(server)
        disk.unlink(missing_ok=True)


# --- Linux 6.12.123 kernel compile ---

def kbuild_prep_script() -> str:
    return rf'''#!/bin/bash
set -euo pipefail
P=$1 H=$2
say() {{ echo "KBUILD $*"; }}
say prep-begin cpus=$(nproc) mem_mib=$(awk '/MemTotal/{{print int($2/1024)}}' /proc/meminfo) kernel=$(uname -r)
say system $(systemctl is-system-running --wait)
mkdir -p /mnt/work
mount LABEL=kbuild /mnt/work
export DEBIAN_FRONTEND=noninteractive
say apt-install
apt-get update -qq
apt-get install -y -qq --no-install-recommends build-essential bc bison flex libssl-dev libelf-dev kmod cpio xz-utils
say gcc-version "$(gcc --version | head -n 1)"
say unpack-kernel
cd /mnt/work
rm -rf linux-{KBUILD_VERSION}
tar -xf linux-{KBUILD_VERSION}.tar.xz
rm -f linux-{KBUILD_VERSION}.tar.xz
sync
cd /
umount /mnt/work
say prep-ok
'''


def kbuild_bench_script(jobs: int = 4) -> str:
    return rf'''#!/bin/bash
set -u
P=$1 H=$2
say() {{ echo "KBUILD $*"; }}
say begin $P cpus=$(nproc) mem_mib=$(awk '/MemTotal/{{print int($2/1024)}}' /proc/meminfo) kernel=$(uname -r)
say system $(systemctl is-system-running --wait)
systemctl mask --now apt-daily.timer apt-daily-upgrade.timer apt-daily.service apt-daily-upgrade.service >/dev/null 2>&1 || true
systemctl disable --now systemd-timesyncd.service >/dev/null 2>&1 || true
mkdir -p /mnt/work
if ! mount LABEL=kbuild /mnt/work; then
  say mount-fail
  exit 1
fi
cd /mnt/work/linux-{KBUILD_VERSION}
say gcc "$(gcc --version | head -n 1)"
say defconfig-start
make defconfig >/root/defconfig.log 2>&1
rc_cfg=$?
say defconfig-exit $rc_cfg
if [ "$rc_cfg" != 0 ]; then
  tail -n 30 /root/defconfig.log
  cd /; umount /mnt/work || true
  exit 1
fi
sync; echo 3 > /proc/sys/vm/drop_caches || true
say kbuild-start
t0=$(date +%s.%N)
make -j{jobs} bzImage >/root/kbuild.log 2>&1
rc=$?
t1=$(date +%s.%N)
guest_s=$(awk -v a="$t0" -v b="$t1" 'BEGIN{{printf "%.2f", b-a}}')
say kbuild-exit $rc guest_s=$guest_s
if [ "$rc" != 0 ]; then
  tail -n 60 /root/kbuild.log
else
  sha=$(sha256sum arch/x86/boot/bzImage | awk '{{print $1}}')
  sz=$(stat -c%s arch/x86/boot/bzImage)
  say bzimage bytes=$sz sha256=$sha
  say bench-ok
fi
sync
cd /
umount /mnt/work >/dev/null 2>&1 || true
'''


def parse_kbuild_boot(rows: list[tuple[float, list[str]]]) -> dict:
    tc_s = next((t for t, w in rows if w == ['defconfig-start']), None)
    tc_e = next((t for t, w in rows if w[:1] == ['defconfig-exit']), None)
    tk_s = next((t for t, w in rows if w == ['kbuild-start']), None)
    tk_e = next((t for t, w in rows if w[:1] == ['kbuild-exit']), None)
    gcc_ver = next((' '.join(w[1:]) for _, w in rows if w[:1] == ['gcc']), None)
    kbuild_rc = guest_s = None
    for _, w in rows:
        if w[:1] == ['kbuild-exit']:
            if len(w) > 1 and re.fullmatch(r'-?\d+', w[1]):
                kbuild_rc = int(w[1])
            for tok in w[2:]:
                if tok.startswith('guest_s='):
                    guest_s = float(tok.split('=', 1)[1])
    bz = {}
    for _, w in rows:
        if w[:1] == ['bzimage']:
            for tok in w[1:]:
                if '=' in tok:
                    k, v = tok.split('=', 1)
                    bz[k] = int(v) if v.isdigit() else v
    return {
        'gcc': gcc_ver,
        'defconfig_wall_s': round(tc_e - tc_s, 2) if (tc_s is not None and tc_e is not None) else None,
        'kbuild_wall_s': round(tk_e - tk_s, 2) if (tk_s is not None and tk_e is not None) else None,
        'kbuild_guest_s': guest_s,
        'kbuild_rc': kbuild_rc,
        'bzimage': bz,
    }


def run_kbuild(args) -> int:
    args.out.mkdir(parents=True, exist_ok=True)
    recorded = _verify_io5(args.inputs)
    kb_rec = json.loads((args.work_inputs / 'inputs.json').read_text())
    kb_src = args.work_inputs / 'kbuild.ext4'
    assert kb_rec['tarball_sha256'] == KBUILD_TARBALL_SHA, 'linux-kbuild tarball pin'
    assert digest(kb_src) == kb_rec['kbuild.ext4'], 'kbuild.ext4'

    root_disk = args.out / 'kbuild-root.raw'
    work_disk = args.out / 'kbuild.ext4'
    root_disk.unlink(missing_ok=True)
    work_disk.unlink(missing_ok=True)
    clone(args.inputs / 'disk.raw', root_disk)
    clone(kb_src, work_disk)

    serve = args.out / 'serve'
    serve.mkdir(exist_ok=True)
    server, host = serve_files(serve)
    try:
        (serve / 'kbuild.sh').write_text(kbuild_prep_script())
        prep_cmd = Natemu(args.natemu, natemu_launch(args, root_disk, work_disk, 'prep'), args.out / 'prep')
        p_code, p_to, p_sec = launch(prep_cmd, args.out, 'prep', host, args.cap, script='kbuild')
        p_ok = ['prep-ok'] in [w for _, w in markers(args.out, 'prep')] and p_code == 0 and not p_to
        if not p_ok:
            write_json(args.out / 'result.json', {'name': 'linux-kbuild', 'prep_exit': p_code, 'prep_timed_out': p_to, 'pass': False})
            return 1

        (serve / 'kbuild.sh').write_text(kbuild_bench_script(args.vcpus))
        before = others()
        cmd = Natemu(args.natemu, natemu_launch(args, root_disk, work_disk, 'bench-1'), args.out / 'bench-1')
        code, timed_out, seconds = launch(cmd, args.out, 'bench-1', host, args.cap, script='kbuild')
        rows = markers(args.out, 'bench-1')
        words = [w for _, w in rows]
        parsed = parse_kbuild_boot(rows)
        cont = before + others()
        ok = (['bench-ok'] in words and code == 0 and not timed_out
              and parsed['kbuild_rc'] == 0 and parsed['kbuild_wall_s'] is not None)
        res = {
            'name': 'linux-kbuild', 'version': KBUILD_VERSION, 'vcpus': args.vcpus, 'ram_gib': args.ram,
            'inputs': recorded, 'work_inputs': kb_rec, 'natemu': digest(args.natemu),
            'command': cmd.argv, 'prep_seconds': p_sec, 'exit': code, 'timed_out': timed_out,
            'seconds': seconds, 'contended': cont, 'pass': ok, **parsed,
        }
        write_json(args.out / 'result.json', res)
        summary = {'name': 'linux-kbuild', 'version': KBUILD_VERSION, 'vcpus': args.vcpus,
                   'kbuild_wall_s': parsed['kbuild_wall_s'], 'pass': ok}
        (args.out / 'bench.jsonl').write_text(json.dumps(summary) + '\n')
        if ok and cont:
            return 3
        return 0 if ok else 1
    finally:
        stop_group(server)
        root_disk.unlink(missing_ok=True)
        work_disk.unlink(missing_ok=True)


# --- Blender 5.3.0 OpenData CPU ---

def blender_prep_script(version: str = BLENDER_VERSION) -> str:
    return rf'''#!/bin/bash
set -u
P=$1 H=$2
say() {{ echo "BLENDER $*"; }}
say prep-begin cpus=$(nproc) mem_mib=$(awk '/MemTotal/{{print int($2/1024)}}' /proc/meminfo) kernel=$(uname -r) version={version}
say system $(systemctl is-system-running --wait)
mkdir -p /mnt/blender
if ! mount LABEL=blender /mnt/blender; then
  say mount-fail
  exit 1
fi
export XDG_CACHE_HOME=/mnt/blender/cache
mkdir -p "$XDG_CACHE_HOME"
CLI=/mnt/blender/benchmark-launcher-cli
chmod +x "$CLI"
say download-blender
if ! "$CLI" blender download "{version}"; then
  say download-blender-fail
  exit 1
fi
say download-scenes
for attempt in 1 2 3 4; do
  if "$CLI" scenes download --blender-version "{version}" monster junkshop classroom; then
    break
  fi
  say download-scenes-retry $attempt
  sleep 2
  if [ "$attempt" = 4 ]; then
    say download-scenes-fail
    exit 1
  fi
done
BLENDER_BIN=$(find "$XDG_CACHE_HOME" -type f -name blender | head -1)
if [ -n "$BLENDER_BIN" ] && ldd "$BLENDER_BIN" | grep -q "not found"; then
  say apt-install
  export DEBIAN_FRONTEND=noninteractive
  apt-get update -qq
  apt-get install -y -qq --no-install-recommends libx11-6 libxxf86vm1 libxfixes3 libxi6 libxkbcommon0 libsm6 libice6 libxrender1 libgl1 libglu1-mesa libegl1 libgomp1 libwayland-client0 libwayland-egl1 libwayland-cursor0
fi
"$CLI" devices --blender-version "{version}"
rc=$?
say devices-rc $rc
sync
umount /mnt/blender >/dev/null 2>&1 || true
if [ "$rc" = 0 ]; then
  say prep-ok
fi
'''


def blender_bench_script(version: str = BLENDER_VERSION) -> str:
    return rf'''#!/bin/bash
set -u
P=$1 H=$2 L=/root/blender; mkdir -p "$L" /mnt/blender
say() {{ echo "BLENDER $*"; }}
say begin $P cpus=$(nproc) mem_mib=$(awk '/MemTotal/{{print int($2/1024)}}' /proc/meminfo) kernel=$(uname -r) version={version}
say system $(systemctl is-system-running --wait)
systemctl mask --now apt-daily.timer apt-daily-upgrade.timer apt-daily.service apt-daily-upgrade.service >/dev/null 2>&1 || true
systemctl disable --now systemd-timesyncd.service >/dev/null 2>&1 || true
if ! mount LABEL=blender /mnt/blender; then
  say mount-fail
  exit 1
fi
export XDG_CACHE_HOME=/mnt/blender/cache
CLI=/mnt/blender/benchmark-launcher-cli
sync; echo 3 > /proc/sys/vm/drop_caches || true
say start
"$CLI" benchmark --blender-version "{version}" --device-type CPU monster junkshop classroom --json > "$L/result.json" 2> "$L/stderr.log"
rc=$?
say exit $rc
echo "BLENDER-JSON-BEGIN"
cat "$L/result.json"
echo "BLENDER-JSON-END"
if [ "$rc" = 0 ] && [ -s "$L/result.json" ]; then
  say bench-ok
fi
umount /mnt/blender >/dev/null 2>&1 || true
'''


def parse_blender_boot(rows: list[tuple[float, list[str]]], serial_text: str) -> dict:
    t_start = next((t for t, w in rows if w == ['start']), None)
    t_exit = next((t for t, w in rows if w[:1] == ['exit']), None)
    bl_exit = next((int(w[1]) for _, w in rows if w[:1] == ['exit'] and len(w) > 1 and re.fullmatch(r'-?\d+', w[1])), None)
    m = re.search(r'BLENDER-JSON-BEGIN\n(.*?)\nBLENDER-JSON-END', serial_text, re.S)
    scenes = {}
    if m:
        try:
            payload = json.loads(m.group(1).strip())
            if isinstance(payload, list):
                for entry in payload:
                    name = entry.get('scene', {}).get('label')
                    spm = entry.get('stats', {}).get('samples_per_minute')
                    if name and isinstance(spm, (int, float)):
                        scenes[name] = round(float(spm), 4)
        except json.JSONDecodeError:
            pass
    total = round(sum(scenes.values()), 4) if len(scenes) == 3 else None
    wall = round(t_exit - t_start, 2) if (t_start is not None and t_exit is not None) else None
    return {'bl_exit': bl_exit, 'wall_s': wall, 'scenes': scenes, 'total_samples_per_minute': total}


def run_blender(args) -> int:
    args.out.mkdir(parents=True, exist_ok=True)
    recorded = _verify_io5(args.inputs)
    bl_rec = json.loads((args.work_inputs / 'inputs.json').read_text())
    bl_src = args.work_inputs / 'blender.ext4'
    assert bl_rec['tarball_sha256'] == BLENDER_CLI_TARBALL_SHA, 'blender-cli tarball pin'
    assert digest(bl_src) == bl_rec['blender.ext4'], 'blender.ext4'

    root_disk = args.out / 'blender-root.raw'
    work_disk = args.out / 'blender.ext4'
    root_disk.unlink(missing_ok=True)
    work_disk.unlink(missing_ok=True)
    clone(args.inputs / 'disk.raw', root_disk)
    clone(bl_src, work_disk)

    serve = args.out / 'serve'
    serve.mkdir(exist_ok=True)
    server, host = serve_files(serve)
    try:
        (serve / 'blender.sh').write_text(blender_prep_script(args.blender_version))
        prep_cmd = Natemu(args.natemu, natemu_launch(args, root_disk, work_disk, 'prep', disk_id='blender'), args.out / 'prep')
        p_code, p_to, p_sec = launch(prep_cmd, args.out, 'prep', host, args.cap, script='blender')
        p_ok = ['prep-ok'] in [w for _, w in markers(args.out, 'prep')] and p_code == 0 and not p_to
        if not p_ok:
            write_json(args.out / 'result.json', {'name': 'blender', 'prep_exit': p_code, 'prep_timed_out': p_to, 'pass': False})
            return 1

        (serve / 'blender.sh').write_text(blender_bench_script(args.blender_version))
        before = others()
        cmd = Natemu(args.natemu, natemu_launch(args, root_disk, work_disk, 'bench-1', disk_id='blender'), args.out / 'bench-1')
        code, timed_out, seconds = launch(cmd, args.out, 'bench-1', host, args.cap, script='blender')
        rows = markers(args.out, 'bench-1')
        words = [w for _, w in rows]
        parsed = parse_blender_boot(rows, _read_serial(args.out, 'bench-1'))
        cont = before + others()
        ok = (['bench-ok'] in words and code == 0 and not timed_out
              and parsed['bl_exit'] == 0 and parsed['total_samples_per_minute'] is not None)
        res = {
            'name': 'blender', 'cli_version': BLENDER_CLI_VERSION, 'blender_version': args.blender_version,
            'vcpus': args.vcpus, 'ram_gib': args.ram, 'inputs': recorded, 'work_inputs': bl_rec,
            'natemu': digest(args.natemu), 'command': cmd.argv, 'prep_seconds': p_sec,
            'exit': code, 'timed_out': timed_out, 'seconds': seconds, 'contended': cont, 'pass': ok, **parsed,
        }
        write_json(args.out / 'result.json', res)
        summary = {'name': 'blender', 'blender_version': args.blender_version, 'vcpus': args.vcpus,
                   'total_samples_per_minute': parsed['total_samples_per_minute'], 'scenes': parsed['scenes'], 'pass': ok}
        (args.out / 'bench.jsonl').write_text(json.dumps(summary) + '\n')
        if ok and cont:
            return 3
        return 0 if ok else 1
    finally:
        stop_group(server)
        root_disk.unlink(missing_ok=True)
        work_disk.unlink(missing_ok=True)


def _dispatch(ctx, case, input_name: str, runner):
    disks = ctx.out / 'inputs-src'
    tinputs.writable_clone(ctx.need('io5-inputs'), disks)
    ctx.need('natemu')
    args = types.SimpleNamespace(
        **dataclasses.asdict(case.params), inputs=disks, work_inputs=ctx.need(input_name),
        out=ctx.out, launch=ctx.launch_file, natemu=drivers.natemu().stub,
    )
    rc = runner(args)
    why = 'contended: another VM ran during the measurement' if rc == 3 else f'exit {rc}: see the log and result.json in {ctx.out}'
    ctx.check(Check(case.name) if rc == 0 else Check(case.name, 'fail', [why]))


class SevenZip(Driver):
    @dataclasses.dataclass
    class Params:
        vcpus: int = 4
        ram: int = 8
        cap: int = 900
        perf_log: bool = False

    def groups(self, ctx, case):
        return [Group(case.name)]

    def run(self, ctx, case, group):
        _dispatch(ctx, case, 'sevenzip-inputs', run_sevenzip)


class LinuxKbuild(Driver):
    @dataclasses.dataclass
    class Params:
        vcpus: int = 4
        ram: int = 8
        cap: int = 3600
        perf_log: bool = False

    def groups(self, ctx, case):
        return [Group(case.name)]

    def run(self, ctx, case, group):
        _dispatch(ctx, case, 'linux-kbuild-inputs', run_kbuild)


class Blender(Driver):
    @dataclasses.dataclass
    class Params:
        blender_version: str = BLENDER_VERSION
        vcpus: int = 4
        ram: int = 10
        cap: int = 3600
        perf_log: bool = False

    def groups(self, ctx, case):
        return [Group(case.name)]

    def run(self, ctx, case, group):
        _dispatch(ctx, case, 'blender-inputs', run_blender)
