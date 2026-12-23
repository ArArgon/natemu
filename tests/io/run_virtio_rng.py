#!/usr/bin/env python3
"""Prepare the stock Linux virtio-MMIO entropy guest (BusyBox and Debian modules in a small deterministic initramfs).

The inputs feed run_virtio_block.py's and
run_io_matrix.py's prepare; no suite runs a VM from this script.
"""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import argparse
import gzip
import hashlib
import importlib.util
import io
import json
import lzma
from pathlib import Path
import stat
import subprocess
import tarfile
from io_common import digest, ROOT
from debian_kernel import KERNEL_SHA, KVER
MODULES = ('kernel/drivers/virtio/virtio_mmio.ko', 'kernel/drivers/char/hw_random/virtio-rng.ko')

INIT = r'''#!/bin/sh
export PATH=/bin
# poweroff -f does not wait for queued console output; BusyBox stty restores attributes with TCSADRAIN.
drain_console() { console_mode=$(/bin/busybox stty -F /dev/console -g) && /bin/busybox stty -F /dev/console "$console_mode"; }
fail() { echo "VIRTIO-RNG-FAIL $*"; dmesg; drain_console || true; poweroff -f; while :; do sleep 1; done; }
mount -t proc proc /proc || fail proc
mount -t sysfs sysfs /sys || fail sysfs
mount -t devtmpfs devtmpfs /dev || fail devtmpfs
exec </dev/console >/dev/console 2>&1
echo "VIRTIO-RNG-BEGIN cpus=$(nproc) kernel=$(uname -r)"
test "$(uname -r)" = '6.12.107+deb13-amd64' || fail kernel
modprobe virtio_mmio || fail modprobe-mmio
modprobe virtio_rng || fail modprobe-rng
acpi=
for d in /sys/bus/acpi/devices/LNRO0005:*; do
  test -e "$d/hid" || continue
  test "$(cat "$d/hid")" = LNRO0005 || fail hid
  test "$(cat "$d/uid")" = 2 || fail uid
  test -z "$acpi" || fail multiple-acpi-devices
  acpi=$d
done
test -n "$acpi" || fail no-acpi-device
echo "VIRTIO-RNG-ACPI hid=$(cat "$acpi/hid") uid=$(cat "$acpi/uid")"
grep -E 'f0002000-f0002fff' /proc/iomem || fail mmio-resource
echo VIRTIO-RNG-RESOURCE base=f0002000 end=f0002fff
find_rng() {
  virtio=
  for d in /sys/bus/virtio/devices/*; do
    test -e "$d/device" || continue
    test "$(cat "$d/device")" = 0x0004 || continue
    test "$(basename "$(readlink -f "$d/driver")")" = virtio_rng || fail rng-driver
    test -z "$virtio" || fail multiple-rngs
    virtio=$d
  done
  test -n "$virtio" || fail no-rng
  current=$(cat /sys/class/misc/hw_random/rng_current)
  case "$current" in virtio_rng.*) ;; *) fail "current=$current";; esac
  test -c /dev/hwrng || fail no-hwrng
  echo "VIRTIO-RNG-DRIVER device=$(basename "$virtio") current=$current"
}
read_rng() {
  dd if=/dev/hwrng of="/tmp/$1" bs=4096 count=1 iflag=fullblock 2>/tmp/dd.log || fail "read-$1"
  test "$(wc -c < "/tmp/$1")" -eq 4096 || fail "short-$1"
  if cmp -s "/tmp/$1" /tmp/zero; then fail "zero-$1"; fi
  hash=$(sha256sum "/tmp/$1"); hash=${hash%% *}
  echo "VIRTIO-RNG-DATA name=$1 bytes=4096 sha256=$hash"
}
dd if=/dev/zero of=/tmp/zero bs=4096 count=1 2>/dev/null || fail zero-fixture
find_rng
platform=$(dirname "$(readlink -f "$virtio")")
driver=$(readlink -f "$platform/driver")
name=$(basename "$platform")
test "$(basename "$driver")" = virtio-mmio || fail platform-driver
read_rng before-a
read_rng before-b
echo "$name" > "$driver/unbind" || fail unbind
test ! -e "$platform/driver" || fail still-bound
echo "VIRTIO-RNG-UNBOUND device=$name"
echo "$name" > "$driver/bind" || fail rebind
find_rng
echo "VIRTIO-RNG-REBOUND device=$name"
read_rng after-a
read_rng after-b
for a in before-a before-b after-a after-b; do
  for b in before-a before-b after-a after-b; do
    test "$a" = "$b" && continue
    if cmp -s "/tmp/$a" "/tmp/$b"; then fail "duplicate-$a-$b"; fi
  done
done
echo VIRTIO-RNG-INTERRUPTS-BEGIN
cat /proc/interrupts
echo VIRTIO-RNG-INTERRUPTS-END
echo VIRTIO-RNG-DMESG-BEGIN
dmesg
echo VIRTIO-RNG-DMESG-END
echo VIRTIO-RNG-PASS
sync
drain_console || fail console-drain
poweroff -f
fail poweroff-returned
'''


def cpio_files(data):
    at = 0
    while at < len(data):
        if data[at:at + 6] not in (b'070701', b'070702'):
            raise ValueError(f'not newc at {at}')
        fields = [int(data[at + 6 + i * 8:at + 14 + i * 8], 16) for i in range(13)]
        length, namesize = fields[6], fields[11]
        name_end = at + 110 + namesize
        if namesize < 1 or name_end > len(data) or data[name_end - 1] != 0:
            raise ValueError('invalid cpio name')
        name = data[at + 110:name_end - 1].decode()
        start = (name_end + 3) & ~3
        end = start + length
        if end > len(data): raise ValueError('truncated cpio data')
        if name == 'TRAILER!!!': return
        yield name.removeprefix('./'), fields[1], data[start:end]
        at = (end + 3) & ~3
    raise ValueError('missing cpio trailer')


def prepare(args):
    args.out.mkdir(parents=True, exist_ok=False)
    assert digest(args.kernel) == KERNEL_SHA, 'not the pinned Debian kernel'
    kernel = args.out / 'linux'
    kernel.write_bytes(args.kernel.read_bytes())
    root = args.out / 'rootfs'
    for name in ('bin', 'dev', 'proc', 'sys', 'tmp', 'lib/modules/' + KVER):
        (root / name).mkdir(parents=True, exist_ok=True)
    archive = subprocess.check_output(['ar', 'p', str(args.busybox_deb), 'data.tar.xz'], timeout=10)
    with tarfile.open(fileobj=io.BytesIO(archive)) as package:
        members = [m for m in package if m.name.removeprefix('./') in ('usr/bin/busybox', 'bin/busybox') and m.isfile()]
        assert len(members) == 1, 'one unchanged BusyBox executable required'
        busybox = package.extractfile(members[0]).read()
    assert busybox[:4] == b'\x7fELF' and int.from_bytes(busybox[18:20], 'little') == 62
    assert b'fullblock' in busybox, 'BusyBox dd needs fullblock for short hwrng reads'
    (root / 'bin/busybox').write_bytes(busybox)
    (root / 'bin/busybox').chmod(0o755)
    for applet in ('sh', 'mount', 'nproc', 'uname', 'modprobe', 'cat', 'grep', 'basename', 'dirname', 'readlink',
                   'dd', 'wc', 'cmp', 'sha256sum', 'dmesg', 'sync', 'poweroff', 'sleep'):
        (root / 'bin' / applet).symlink_to('busybox')
    wanted = {f'usr/lib/modules/{KVER}/{m}.xz': m for m in MODULES}
    extracted = {}
    for name, mode, data in cpio_files(gzip.decompress(args.installer.read_bytes())):
        if name not in wanted: continue
        assert stat.S_ISREG(mode)
        module = lzma.decompress(data)
        assert module[:4] == b'\x7fELF' and ('vermagic=' + KVER).encode() in module
        assert b'depends=\0' in module, 'unexpected loadable module dependency'
        dest = root / 'lib/modules' / KVER / wanted[name]
        dest.parent.mkdir(parents=True, exist_ok=True)
        dest.write_bytes(module)
        extracted[name] = {'compressed_sha256': hashlib.sha256(data).hexdigest(), 'module_sha256': digest(dest)}
    assert len(extracted) == len(wanted), 'required stock modules absent from installer'
    (root / 'lib/modules' / KVER / 'modules.dep').write_text(''.join(m + ':\n' for m in MODULES))
    (root / 'init').write_text(INIT)
    (root / 'init').chmod(0o755)
    spec = importlib.util.spec_from_file_location('mkcpio', ROOT / 'tools/play/mkcpio.py')
    mkcpio = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mkcpio)
    mkcpio.main(str(root), str(args.out / 'rng.cpio'))
    manifest = {'purpose': 'stock Linux virtio-rng development check', 'kernel_version': KVER,
                'sources': {str(p.resolve()): digest(p) for p in (args.kernel, args.installer, args.busybox_deb, Path(__file__), ROOT / 'tools/play/mkcpio.py')},
                'modules': extracted, 'builtin': ['CONFIG_VIRTIO=y', 'CONFIG_HW_RANDOM=y'],
                'outputs': {str(p.relative_to(args.out)): digest(p) for p in (kernel, args.out / 'rng.cpio', root / 'init', root / 'bin/busybox')}}
    (args.out / 'inputs.json').write_text(json.dumps(manifest, indent=2) + '\n')
    print(json.dumps(manifest, indent=2))


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    prep = parser.add_subparsers(dest='command', required=True).add_parser('prepare')
    for name in ('kernel', 'installer', 'busybox-deb', 'out'): prep.add_argument('--' + name, type=Path, required=True)
    return prepare(parser.parse_args())


if __name__ == '__main__':
    testenv.require_framework(__file__)
    raise SystemExit(main())
