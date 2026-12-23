#!/usr/bin/env python3
"""The fio matrix's guest: a stock Debian root with fio on a 2 GiB ext4 image, which the soak and the serial stress boot
(testkit/inputs.py runs `prepare`; no VM is started from this script).

The guest pins its single virtio IRQ to CPU 0 and runs every fio job on CPUs 1..n-1 (with 2 vCPUs all jobs, including
the four of rand-read-4k-4jobs-q16, share CPU 1; with 1 vCPU nothing is pinned): left free, Linux sometimes put fio on the
IRQ's vCPU and rates fell by half (docs/restructure/io-benchmarks.md). With `--transport pci` the disk's queue vectors are
kernel-managed and refuse affinity writes, so nothing is pinned: the guest reads the queue vector's effective_affinity_list,
records that CPU as the interrupt vCPU and keeps fio off it."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import argparse
import json
import os
from pathlib import Path
import re
import shutil

import debian_kernel, fio_inputs, io_common, watched_launch
from io_common import PCI_PROBE, checked, digest, patch, write_json
from testkit.cache import clone
DISK_BYTES, FILE_BYTES = 2 << 30, 256 << 20
FILES = tuple(f'/bench/data-{i}.bin' for i in range(4))
TIMED = ('seq-read-4k-q16', 'seq-read-128k-q16', 'seq-write-128k-q16',
         'rand-read-4k-q1', 'rand-read-4k-q16', 'rand-read-4k-q64',
         'rand-read-4k-4jobs-q16', 'mixed-4k-q16')
WORKLOADS = TIMED + ('fsync-4k-q1',)
PROFILES = ('precondition',) + WORKLOADS + ('verify-all',)
SOURCES = (Path(__file__), *map(Path, (fio_inputs.__file__, watched_launch.__file__, debian_kernel.__file__, io_common.__file__)))


def jobs(profile):
    """Explicit per-job options avoid global inheritance ambiguity in fio JSON."""
    count = 4 if profile in ('precondition', 'verify-all', 'rand-read-4k-4jobs-q16') else 1
    result = []
    for i in range(count):
        name = profile + (f'-{i}' if count == 4 else '')
        o = dict(filename=FILES[i], size='256m', rw='read', bs='4k', ioengine='io_uring',
                 iodepth='16', direct='1', numjobs='1', verify='crc32c', verify_interval='4k',
                 verify_fatal='1', randrepeat='1', randseed=str(20261108 + i), allow_file_create='0')
        if profile == 'precondition':
            o.update(rw='write', allow_file_create='1', do_verify='1', end_fsync='1', stonewall='1')
        elif profile == 'verify-all':
            o.update(stonewall='1')
        elif profile == 'fsync-4k-q1':
            o.update(rw='write', iodepth='1', number_ios='64', do_verify='0', fsync='1', end_fsync='1')
        else:
            o.update(time_based='1', runtime='5', do_verify='0')
            if '128k' in profile: o['bs'] = '128k'
            if profile.startswith('seq-write'): o.update(rw='write', end_fsync='1')
            if profile.startswith('rand-read'): o['rw'] = 'randread'
            if profile.endswith('-q1'): o['iodepth'] = '1'
            if profile.endswith('-q64'): o['iodepth'] = '64'
            if profile.startswith('mixed'): o.update(rw='randrw', rwmixread='70', end_fsync='1', serialize_overlap='1')
        result.append((name, o))
    return result


def profile_text(profile):
    return '\n'.join('[' + n + ']\n' + ''.join(f'{k}={v}\n' for k, v in o.items()) for n, o in jobs(profile))


INIT = r'''#!/bin/sh
export PATH=/usr/bin:/bin HOME=/tmp
exec </dev/console >/dev/console 2>&1
export_logs() {
  for f in /tmp/matrix/*; do
    test -f "$f" || continue
    name=$(basename "$f")
    echo "IO-MATRIX-LOG-BEGIN $name"
    cat "$f"
    echo
    echo "IO-MATRIX-LOG-END $name"
  done
}
# BusyBox stty restores attributes with TCSADRAIN, including when unchanged.
drain_console() { console_mode=$(/bin/busybox stty -F /dev/console -g) && /bin/busybox stty -F /dev/console "$console_mode"; }
fail() { echo "IO-MATRIX-FAIL $*"; export_logs; dmesg; drain_console || true; poweroff -f; while :; do sleep 1; done; }
mark() { read up rest < /proc/uptime; echo "IO-MATRIX-MARK name=$1 uptime=$up"; }
mount -t tmpfs tmpfs /tmp || fail tmpfs
mkdir /tmp/matrix || fail logs
phase=
for item in $(cat /proc/cmdline); do case "$item" in io_phase=*) phase=${item#*=};; esac; done
case "$phase" in write) mode=rw;; verify) mode=ro;; *) fail phase;; esac
echo "IO-MATRIX-BEGIN phase=$phase cpus=$(nproc) kernel=$(uname -r)"
rootinfo=$(awk '$2 == "/" {print $1, $3, $4}' /proc/mounts)
case "$rootinfo" in "/dev/vda ext4 $mode,"*) ;; *) fail "root=$rootinfo";; esac
echo "IO-MATRIX-ROOT $rootinfo"
mark mounted-root
fiopin=
irq=$(awk '/virtio/ {sub(":", "", $1); print $1; exit}' /proc/interrupts)
test -n "$irq" || fail virtio-irq
if test "$(nproc)" -gt 1; then
  fiopin="/bin/busybox taskset -c 1-$(($(nproc) - 1))"
  echo 1 > /proc/irq/$irq/smp_affinity || fail irq-affinity
fi
echo "IO-MATRIX-PIN irq=$irq irq_affinity=$(cat /proc/irq/$irq/smp_affinity_list) fio=${fiopin:-none}"
test "$(cat /sys/block/vda/size)" = 4194304 || fail capacity
test "$(cat /sys/block/vda/queue/logical_block_size)" = 512 || fail sector
test "$(basename "$(readlink -f /sys/block/vda/device/driver)")" = virtio_blk || fail driver
echo IO-MATRIX-DEVICE driver=virtio_blk sectors=4194304 logical=512
for f in max_sectors_kb max_segments max_segment_size write_cache; do echo "IO-MATRIX-QUEUE $f=$(cat /sys/block/vda/queue/$f)"; done
sha256sum -c /fio/inputs.sha256 || fail input-hash
sha256sum -c /fixtures/source.sha256 || fail fixture-input
/usr/bin/fio --version >/tmp/matrix/version.txt 2>/tmp/matrix/version.stderr
rc=$?; echo "IO-MATRIX-EXIT version $rc"; test "$rc" = 0 || fail version
for p in /fio/profiles/*.fio; do
  name=$(basename "$p" .fio)
  /usr/bin/fio --parse-only "$p" >"/tmp/matrix/parse-$name.stdout" 2>"/tmp/matrix/parse-$name.stderr"
  rc=$?; echo "IO-MATRIX-PARSE $name $rc"; test "$rc" = 0 || fail "parse-$name"
done
run_job() {
  name=$1
  mark "job-$name-begin"
  $fiopin /usr/bin/fio "/fio/profiles/$name.fio" --output-format=json --output="/tmp/matrix/$name.json" >"/tmp/matrix/$name.stdout" 2>"/tmp/matrix/$name.stderr"
  rc=$?; echo "IO-MATRIX-EXIT $name $rc"; test "$rc" = 0 || fail "$name"
  mark "job-$name-end"
}
if test "$phase" = write; then
  test ! -e /persist/receipt || fail reused-image
  mark filesystem-begin
  mkdir -p /persist/tree || fail mkdir
  dd if=/fixtures/payload.bin of=/persist/tree/staged.bin bs=4096 conv=fsync 2>/tmp/matrix/fs.log || fail create
  dd if=/fixtures/patch.bin of=/persist/tree/staged.bin bs=4096 seek=123 conv=notrunc,fsync 2>>/tmp/matrix/fs.log || fail overwrite
  cp /persist/tree/staged.bin /persist/tree/copied.bin || fail copy
  cmp /persist/tree/staged.bin /persist/tree/copied.bin || fail compare
  mv /persist/tree/copied.bin /persist/final.bin || fail rename
  rm /persist/tree/staged.bin || fail unlink
  printf 'persisted-v1\n' > /persist/receipt || fail receipt
  mark filesystem-end
  run_job precondition
  for name in @WORKLOADS@; do run_job "$name"; done
fi
sha256sum -c /fixtures/expected.sha256 || fail ordinary-persistence
test ! -e /persist/tree/staged.bin || fail unlinked-file-returned
test ! -e /persist/tree/copied.bin || fail renamed-source-returned
test "$(cat /persist/receipt)" = persisted-v1 || fail receipt-readback
echo IO-MATRIX-ORDINARY-PASS
run_job verify-all
for i in 0 1 2 3; do
  f=/bench/data-$i.bin
  n=$(wc -c < "$f"); test "$n" = 268435456 || fail "file-size-$i"
  hash=$(sha256sum "$f"); hash=${hash%% *}
  echo "IO-MATRIX-DATA file=$i bytes=$n sha256=$hash"
done
sync || fail sync
mount -o remount,ro / || fail remount-ro
rootinfo=$(awk '$2 == "/" {print $1, $3, $4}' /proc/mounts)
case "$rootinfo" in "/dev/vda ext4 ro,"*) ;; *) fail final-root;; esac
echo IO-MATRIX-ROOT-READONLY
export_logs
cat /proc/interrupts
dmesg
echo "IO-MATRIX-PASS phase=$phase"
drain_console || fail console-drain
poweroff -f
fail poweroff-returned
'''.replace('@WORKLOADS@', ' '.join(WORKLOADS))
OLD_PIN = r'''irq=$(awk '/virtio/ {sub(":", "", $1); print $1; exit}' /proc/interrupts)
test -n "$irq" || fail virtio-irq
if test "$(nproc)" -gt 1; then
  fiopin="/bin/busybox taskset -c 1-$(($(nproc) - 1))"
  echo 1 > /proc/irq/$irq/smp_affinity || fail irq-affinity
fi
echo "IO-MATRIX-PIN irq=$irq irq_affinity=$(cat /proc/irq/$irq/smp_affinity_list) fio=${fiopin:-none}"
'''
NEW_PIN = r'''# The disk's first queue vector (virtio-blk names it virtioN-req.0): its queue vectors are kernel-managed and refuse affinity
# writes, so read the CPU the kernel chose and keep fio on every other CPU.
irq=$(awk '/PCI-MSIX.*virtio[0-9]+-req/ {sub(":", "", $1); print $1; exit}' /proc/interrupts)
test -n "$irq" || fail virtio-irq
if test "$(nproc)" -gt 1; then
  eff=$(cat /proc/irq/$irq/effective_affinity_list) || fail irq-effective-affinity
  list= c=0
  while test $c -lt $(nproc); do test $c = "$eff" || list="$list,$c"; c=$((c+1)); done
  fiopin="/bin/busybox taskset -c ${list#,}"
fi
pci_probe
echo "IO-MATRIX-PIN irq=$irq irq_affinity=$(cat /proc/irq/$irq/effective_affinity_list) fio=${fiopin:-none}"
'''
# --transport pci: see the module docstring. INIT, the default, is unchanged.
INIT_PCI = patch(INIT, [
    ('mark() { read up rest < /proc/uptime; echo "IO-MATRIX-MARK name=$1 uptime=$up"; }\n',
     'mark() { read up rest < /proc/uptime; echo "IO-MATRIX-MARK name=$1 uptime=$up"; }\n' + PCI_PROBE.replace('@P@', 'IO-MATRIX')),
    (OLD_PIN, NEW_PIN)])


def prepare(args):
    pin, verified = fio_inputs.verify_inputs(args)
    args.out.mkdir(parents=True, exist_ok=False)
    root = args.out / 'rootfs'
    clone(args.block_inputs / 'rootfs', root)
    fio_inputs.restore_manifest_modes(root, pin['rootfs'])
    shutil.copytree(args.fio_prep / 'rootfs', root, symlinks=True, dirs_exist_ok=True)
    if digest(root / 'bin/busybox') != pin['rootfs']['bin/busybox']['sha256']: raise ValueError('BusyBox overwritten')
    (root / 'sbin/init').write_text(INIT_PCI if args.transport == 'pci' else INIT); (root / 'sbin/init').chmod(0o755)
    (root / 'bench').mkdir(); (root / 'fio/profiles').mkdir(parents=True)
    for name in PROFILES: (root / 'fio/profiles' / (name + '.fio')).write_text(profile_text(name))
    elf = json.loads((args.fio_prep / 'elf-closure.json').read_text())
    hashes = {name: obj['sha256'] for name, obj in elf['objects'].items()}
    hashes.update({'/fio/profiles/' + p.name: digest(p) for p in (root / 'fio/profiles').glob('*.fio')})
    hashes['/sbin/init'] = digest(root / 'sbin/init')
    (root / 'fio/inputs.sha256').write_text(''.join(f'{h}  {n}\n' for n, h in sorted(hashes.items())))
    for name in ('linux', 'bootstrap.cpio', 'mke2fs.conf'): clone(args.block_inputs / name, args.out / name)
    tools = pin['tools']
    for info in tools.values():
        if digest(info['path']) != info['sha256']: raise ValueError('native tool changed')
    image = args.out / 'root.raw'
    with image.open('xb') as f: f.truncate(DISK_BYTES)
    env = dict(os.environ, MKE2FS_CONFIG=str((args.out / 'mke2fs.conf').resolve()))
    checked([tools['mke2fs']['path'], '-F', '-t', 'ext4', '-b', '4096', '-L', 'IOMATRIX',
             '-U', '673af719-2222-4444-8888-12453af21738', '-E', 'root_owner=0:0', '-d', root, image], args.out / 'mke2fs.log', env)
    edits = ''.join(f'set_inode_field /{p.relative_to(root)} {field} 0\n' for p in sorted(root.rglob('*')) for field in ('uid', 'gid'))
    (args.out / 'ownership.debugfs').write_text(edits)
    checked([tools['debugfs']['path'], '-w', '-f', args.out / 'ownership.debugfs', image], args.out / 'ownership.log')
    checked([tools['e2fsck']['path'], '-fn', image], args.out / 'initial-fsck.log')
    checked([tools['debugfs']['path'], '-R', 'stats', image], args.out / 'filesystem-stats.log')
    free = int(re.search(r'^Free blocks:\s+(\d+)', (args.out / 'filesystem-stats.log').read_text(), re.M)[1]) * 4096
    if free < 4 * FILE_BYTES + (128 << 20): raise ValueError('insufficient disk space for corpus and reserve')
    oracle = args.out / 'oracle'; oracle.mkdir()
    for p in SOURCES: shutil.copyfile(p, oracle / p.name)
    write_json(args.out / 'inputs.json', {'purpose': 'ordinary ext4 disk use and bounded fio matrix',
        'verified_inputs': verified, 'block_inputs': str(args.block_inputs.resolve()), 'fio_preparation': str(args.fio_prep.resolve()),
        'disk_bytes': DISK_BYTES, 'file_bytes': FILE_BYTES, 'files': FILES, 'free_bytes': free, 'tools': tools,
        'producer': {p.name: digest(p) for p in SOURCES}, 'rootfs': fio_inputs.tree_manifest(root),
        'profiles': {name: dict(jobs(name)) for name in PROFILES},
        'outputs': {name: digest(args.out / name) for name in ('linux', 'bootstrap.cpio', 'root.raw', 'mke2fs.conf', 'rootfs/sbin/init')}})


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    prep = parser.add_subparsers(dest='command', required=True).add_parser('prepare')
    for name in ('fio-prep', 'block-inputs', 'out'): prep.add_argument('--' + name, type=Path, required=True)
    prep.add_argument('--transport', choices=('mmio', 'pci'), default='mmio', help='pci: an image whose init has the PCI probe')
    args = parser.parse_args()
    for k, v in vars(args).items():
        if isinstance(v, Path): setattr(args, k, v.resolve())
    prepare(args)
    return 0


if __name__ == '__main__':
    testenv.require_framework(__file__)
    raise SystemExit(main())
