#!/usr/bin/env python3
"""Stock Linux installed ext4-root and persistence checks: the guest's inputs.

prepare uses unchanged Debian modules/BusyBox and native e2fsprogs, without mounting the image on the host. The
inputs feed run_io_matrix.py and run_io_coverage.py. No VM is started from this script.
"""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import argparse
import hashlib
import importlib.util
import io
import json
import lzma
import os
from pathlib import Path
import re
import shutil
import stat
import struct
import subprocess
import sys
import tarfile

from debian_kernel import KERNEL_DEB_SHA, KERNEL_SHA, KVER
from io_common import PCI_PROBE, ROOT, checked, digest, patch, write_json
from testkit.cache import clone
DISK_BYTES = 512 << 20
PAYLOAD_BYTES = 4 << 20
MODULE_NAMES = ('virtio_mmio', 'virtio_blk', 'virtio-rng', 'crc32c_generic', 'crc16', 'mbcache', 'jbd2', 'ext4')
APPLETS = ('sh', 'mount', 'umount', 'switch_root', 'nproc', 'uname', 'modprobe', 'cat', 'grep', 'awk',
           'basename', 'readlink', 'dd', 'wc', 'cmp', 'sha256sum', 'dmesg', 'sync', 'poweroff', 'sleep',
           'mkdir', 'cp', 'mv', 'rm', 'stty', 'taskset', 'chmod', 'touch')
EXEC_ROUNDS, EXEC_WAVES, EXEC_PAGES = 8, 3, 64

BOOT_INIT = r'''#!/bin/sh
export PATH=/bin
fail() { echo "VIRTIO-BLOCK-FAIL bootstrap-$*"; dmesg; poweroff -f; while :; do sleep 1; done; }
mount -t proc proc /proc || fail proc
mount -t sysfs sysfs /sys || fail sysfs
mount -t devtmpfs devtmpfs /dev || fail devtmpfs
exec </dev/console >/dev/console 2>&1
phase= rng=0 rootdev=
for item in $(cat /proc/cmdline); do
  case "$item" in io_phase=*) phase=${item#*=};; io_rng=*) rng=${item#*=};; root=*) rootdev=${item#*=};; esac
done
case "$phase" in write) mode=rw;; verify) mode=ro;; *) fail phase;; esac
test "$rootdev" = /dev/vda || fail root-device
for module in virtio_mmio virtio_blk crc32c_generic ext4; do modprobe "$module" || fail "module-$module"; done
if test "$rng" = 1; then modprobe virtio_rng || fail module-rng; fi
test -b "$rootdev" || fail no-vda
mount -t ext4 -o "$mode" "$rootdev" /newroot || fail mount-root
test -x /newroot/sbin/init || fail no-installed-init
for fs in proc sys dev; do mount --move "/$fs" "/newroot/$fs" || fail "move-$fs"; done
exec switch_root /newroot /sbin/init
fail switch-root-returned
'''

ROOT_INIT = r'''#!/bin/sh
export PATH=/bin
# poweroff -f does not wait for queued console output; BusyBox stty restores attributes with TCSADRAIN.
drain_console() { console_mode=$(stty -F /dev/console -g) && stty -F /dev/console "$console_mode"; }
fail() { echo "VIRTIO-BLOCK-FAIL $*"; dmesg; drain_console || true; poweroff -f; while :; do sleep 1; done; }
exec </dev/console >/dev/console 2>&1
mount -t tmpfs tmpfs /tmp || fail tmpfs
phase= rng=0 exec_mode=0
for item in $(cat /proc/cmdline); do case "$item" in io_phase=*) phase=${item#*=};; io_rng=*) rng=${item#*=};; io_exec=*) exec_mode=${item#*=};; esac; done
echo "VIRTIO-BLOCK-BEGIN phase=$phase cpus=$(nproc) kernel=$(uname -r)"
test "$(uname -r)" = '6.12.107+deb13-amd64' || fail kernel
case "$phase" in write) mode=rw;; verify) mode=ro;; *) fail phase;; esac
rootinfo=$(awk '$2 == "/" {print $1, $3, $4}' /proc/mounts)
case "$rootinfo" in "/dev/vda ext4 $mode,"*) ;; *) fail "root=$rootinfo";; esac
echo "VIRTIO-BLOCK-ROOT device=/dev/vda fs=ext4 mode=$mode"
test "$(cat /sys/block/vda/size)" = 1048576 || fail capacity
test "$(cat /sys/block/vda/queue/logical_block_size)" = 512 || fail sector
test "$(basename "$(readlink -f /sys/block/vda/device/driver)")" = virtio_blk || fail driver
test "$(cat /sys/block/vda/device/device)" = 0x0002 || fail device-id
echo VIRTIO-BLOCK-DEVICE driver=virtio_blk sectors=1048576 logical=512
acpi=
for d in /sys/bus/acpi/devices/LNRO0005:*; do
  test -e "$d/uid" || continue
  test "$(cat "$d/uid")" = 0 || continue
  test "$(cat "$d/hid")" = LNRO0005 || fail acpi-hid
  test -z "$acpi" || fail multiple-block-resources
  acpi=$d
done
test -n "$acpi" || fail acpi-block
grep -E 'f0000000-f0000fff' /proc/iomem || fail mmio-resource
echo VIRTIO-BLOCK-ACPI hid=LNRO0005 uid=0 base=f0000000 end=f0000fff
sha256sum -c /fixtures/source.sha256 || fail source-hash
if test "$phase" = write; then
  test ! -e /persist/receipt || fail reused-write-image
  mkdir -p /persist/tree || fail mkdir
  dd if=/fixtures/payload.bin of=/persist/tree/staged.bin bs=4096 conv=fsync 2>/tmp/dd.log || fail write
  dd if=/fixtures/patch.bin of=/persist/tree/staged.bin bs=4096 seek=123 conv=notrunc,fsync 2>>/tmp/dd.log || fail overwrite
  mv /persist/tree/staged.bin /persist/final.bin || fail rename
  cp /persist/final.bin /persist/tree/disposable.bin || fail copy
  cmp /persist/final.bin /persist/tree/disposable.bin || fail compare
  rm /persist/tree/disposable.bin || fail unlink
  printf 'persisted-v1\n' > /persist/receipt || fail receipt
  sync || fail sync
fi
sha256sum -c /fixtures/expected.sha256 || fail persisted-hash
test "$(wc -c < /persist/final.bin)" -eq 4194304 || fail short-file
test "$(cat /persist/receipt)" = persisted-v1 || fail receipt-readback
test ! -e /persist/tree/disposable.bin || fail deleted-file-returned
hash=$(sha256sum /persist/final.bin); hash=${hash%% *}
echo "VIRTIO-BLOCK-DATA phase=$phase bytes=4194304 sha256=$hash"
if test "$rng" = 1; then
  dd if=/dev/hwrng of=/tmp/entropy bs=1024 count=1 iflag=fullblock 2>/tmp/rng.log || fail rng-read
  test "$(wc -c < /tmp/entropy)" -eq 1024 || fail rng-short
  dd if=/dev/zero of=/tmp/zero bs=1024 count=1 2>/dev/null || fail zero
  if cmp -s /tmp/entropy /tmp/zero; then fail rng-zero; fi
  hash=$(sha256sum /tmp/entropy); hash=${hash%% *}
  echo "VIRTIO-BLOCK-RNG bytes=1024 sha256=$hash"
fi
# io_exec=1: run disk-loaded code while every device is busy. Programs on the virtio disk run on
# every CPU at once after the page cache is dropped (so their code pages come back through
# completions into recycled frames), and are overwritten in place by the other program between
# rounds; meanwhile two CPU burners, an RNG reader and a block copy/verify loop keep running.
run_wave() {
  want=$1 pids= c=0
  echo 3 > /proc/sys/vm/drop_caches || fail drop-caches
  while test $c -lt $cpus; do taskset -c $c /persist/prog > /tmp/exec.$c & pids="$pids $!"; c=$((c+1)); done
  wait $pids || fail exec-status
  c=0
  while test $c -lt $cpus; do test "$(cat /tmp/exec.$c)" = "$want" || fail "exec-output-cpu$c-$(cat /tmp/exec.$c)"; c=$((c+1)); done
}
if test "$exec_mode" = 1; then
  cpus=$(nproc)
  if test "$phase" = write; then
    burn() { while test ! -e /tmp/stop; do :; done; }
    burn & loaders=$!
    burn & loaders="$loaders $!"
    ( n=0; while test ! -e /tmp/stop; do
        dd if=/dev/hwrng of=/tmp/rng.bin bs=4096 count=4 iflag=fullblock 2>/dev/null || { echo read > /tmp/rng.fail; break; }
        test "$(wc -c < /tmp/rng.bin)" -eq 16384 || { echo short > /tmp/rng.fail; break; }
        n=$((n+1)); echo $n > /tmp/rng.count; done ) & loaders="$loaders $!"
    ( n=0; while test ! -e /tmp/stop; do
        cp /fixtures/payload.bin /persist/load.bin && sync && echo 3 > /proc/sys/vm/drop_caches &&
          sha256sum -c /fixtures/load.sha256 > /dev/null || { echo copy > /tmp/block.fail; break; }
        n=$((n+1)); echo $n > /tmp/block.count; done; rm -f /persist/load.bin ) & loaders="$loaders $!"
    r=0
    while test $r -lt 8; do
      case $((r % 2)) in 0) v=a want=EXEC-A-OK;; *) v=b want=EXEC-B-OK;; esac
      cp /fixtures/prog-$v /persist/prog || fail exec-copy
      chmod 755 /persist/prog && sync || fail exec-sync
      k=0
      while test $k -lt 3; do run_wave $want; k=$((k+1)); done
      r=$((r+1))
    done
    touch /tmp/stop; wait $loaders
    test ! -e /tmp/rng.fail || fail "exec-load-rng-$(cat /tmp/rng.fail)"
    test ! -e /tmp/block.fail || fail "exec-load-block-$(cat /tmp/block.fail)"
    sync
    echo "VIRTIO-BLOCK-EXEC phase=write rounds=$r waves=3 cpus=$cpus last=$want rng=$(cat /tmp/rng.count) block=$(cat /tmp/block.count)"
  else
    run_wave EXEC-B-OK
    echo "VIRTIO-BLOCK-EXEC phase=verify cpus=$cpus last=EXEC-B-OK"
  fi
fi
echo VIRTIO-BLOCK-INTERRUPTS-BEGIN
cat /proc/interrupts
echo VIRTIO-BLOCK-INTERRUPTS-END
sync
mount -o remount,ro / || fail remount-ro
rootinfo=$(awk '$2 == "/" {print $1, $3, $4}' /proc/mounts)
case "$rootinfo" in "/dev/vda ext4 ro,"*) ;; *) fail "shutdown-root=$rootinfo";; esac
echo VIRTIO-BLOCK-ROOT-READONLY
echo VIRTIO-BLOCK-DMESG-BEGIN
dmesg
echo VIRTIO-BLOCK-DMESG-END
echo "VIRTIO-BLOCK-PASS phase=$phase"
drain_console || fail console-drain
poweroff -f
fail poweroff-returned
'''
ACPI_CHECK = r'''acpi=
for d in /sys/bus/acpi/devices/LNRO0005:*; do
  test -e "$d/uid" || continue
  test "$(cat "$d/uid")" = 0 || continue
  test "$(cat "$d/hid")" = LNRO0005 || fail acpi-hid
  test -z "$acpi" || fail multiple-block-resources
  acpi=$d
done
test -n "$acpi" || fail acpi-block
grep -E 'f0000000-f0000fff' /proc/iomem || fail mmio-resource
echo VIRTIO-BLOCK-ACPI hid=LNRO0005 uid=0 base=f0000000 end=f0000fff
'''
# --transport pci: no ACPI block resource (the disk is a PCI function: the probe replaces that check), and the PCI probe before the
# interrupt listing. ROOT_INIT, the default, is unchanged.
ROOT_INIT_PCI = patch(ROOT_INIT, [
    ('phase= rng=0 exec_mode=0\n', PCI_PROBE.replace('@P@', 'VIRTIO-BLOCK') + 'phase= rng=0 exec_mode=0\n'),
    (ACPI_CHECK, ''),
    ('echo VIRTIO-BLOCK-INTERRUPTS-BEGIN\n', 'pci_probe\necho VIRTIO-BLOCK-INTERRUPTS-BEGIN\n')])


def exec_program(variant):
    """A static x86-64 ELF of EXEC_PAGES code pages: each page adds its own constant to RBX and
    jumps to the next page; the last compares the sum and writes EXEC-<V>-OK (or -BAD) to stdout.
    A stale page of the other variant (or of any old frame) changes the sum."""
    sys.path.insert(0, str(ROOT / 'tools/reference'))
    import ref
    values = [int.from_bytes(hashlib.sha256(f'natemu-exec-{variant}-{i}'.encode()).digest()[:4], 'little') & 0x7fffffff for i in range(EXEC_PAGES)]
    name = variant.upper()
    asm = ['xor ebx, ebx']
    for i, value in enumerate(values):
        asm += [f'page{i}:', f'add rbx, {value:#x}']
        if i + 1 < EXEC_PAGES: asm += [f'jmp page{i + 1}', '.p2align 12, 0xcc']
    asm += [f'mov rax, {sum(values):#x}', 'cmp rbx, rax', 'jne bad', 'lea rsi, [rip + good]', 'mov edx, 10', 'jmp out',
            'bad:', 'lea rsi, [rip + wrong]', 'mov edx, 11', 'out:', 'mov eax, 1', 'mov edi, 1', 'syscall',
            'mov eax, 60', 'xor edi, edi', 'syscall', f'good: .ascii "EXEC-{name}-OK\\n"', f'wrong: .ascii "EXEC-{name}-BAD\\n"']
    code = ref.assemble('\n'.join(asm))
    base, offset = 0x400000, 0x1000
    header = struct.pack('<4sBBBBB7xHHIQQQIHHHHHH', b'\x7fELF', 2, 1, 1, 0, 0, 2, 0x3e, 1, base + offset, 64, 0, 0, 64, 56, 1, 0, 0, 0)
    segment = struct.pack('<IIQQQQQQ', 1, 5, 0, base, base, offset + len(code), offset + len(code), 0x1000)
    return (header + segment).ljust(offset, b'\0') + code


def install_busybox(root, binary):
    for name in ('bin', 'sbin', 'dev', 'proc', 'sys', 'tmp'):
        (root / name).mkdir(parents=True, exist_ok=True)
    clone(binary, root / 'bin/busybox')
    (root / 'bin/busybox').chmod(0o755)
    for name in APPLETS: (root / 'bin' / name).symlink_to('busybox')


def prepare(args):
    pci = args.transport == 'pci'
    args.out.mkdir(parents=True, exist_ok=False)
    rng = json.loads((args.rng_inputs / 'inputs.json').read_text())
    for name in ('linux', 'rootfs/bin/busybox'):
        assert digest(args.rng_inputs / name) == rng['outputs'][name], name
    assert digest(args.kernel_deb) == KERNEL_DEB_SHA, 'kernel package pin mismatch'
    assert digest(args.rng_inputs / 'linux') == KERNEL_SHA
    clone(args.rng_inputs / 'linux', args.out / 'linux')
    root, boot = args.out / 'rootfs', args.out / 'bootstrap'
    for tree in (root, boot): install_busybox(tree, args.rng_inputs / 'rootfs/bin/busybox')
    (boot / 'newroot').mkdir()
    (boot / 'init').write_text(BOOT_INIT); (boot / 'init').chmod(0o755)
    (root / 'sbin/init').write_text(ROOT_INIT_PCI if pci else ROOT_INIT); (root / 'sbin/init').chmod(0o755)
    for name in ('fixtures', 'persist'): (root / name).mkdir()
    payload = b''.join(hashlib.sha256(b'natemu-block-file-v1' + i.to_bytes(8, 'little')).digest() for i in range(PAYLOAD_BYTES // 32))
    patch = b''.join(hashlib.sha256(b'natemu-block-patch-v1' + i.to_bytes(8, 'little')).digest() for i in range(8192 // 32))
    expected = payload[:123 * 4096] + patch + payload[125 * 4096:]
    source_sha, expected_sha = hashlib.sha256(payload).hexdigest(), hashlib.sha256(expected).hexdigest()
    (root / 'fixtures/payload.bin').write_bytes(payload)
    (root / 'fixtures/patch.bin').write_bytes(patch)
    (root / 'fixtures/source.sha256').write_text(source_sha + '  /fixtures/payload.bin\n')
    (root / 'fixtures/expected.sha256').write_text(expected_sha + '  /persist/final.bin\n')
    (root / 'fixtures/load.sha256').write_text(source_sha + '  /persist/load.bin\n')
    for variant in 'ab':
        (root / f'fixtures/prog-{variant}').write_bytes(exec_program(variant)); (root / f'fixtures/prog-{variant}').chmod(0o755)
    archive = subprocess.check_output(['ar', 'p', str(args.kernel_deb), 'data.tar.xz'], timeout=30)
    modules = {}
    with tarfile.open(fileobj=io.BytesIO(archive)) as package:
        for member in package:
            basename = Path(member.name).name.removesuffix('.ko.xz')
            if basename not in MODULE_NAMES or not member.name.endswith('.ko.xz'): continue
            rel = member.name.split('/' + KVER + '/', 1)[1].removesuffix('.xz')
            compressed = package.extractfile(member).read(); data = lzma.decompress(compressed)
            assert ('vermagic=' + KVER).encode() in data
            dependencies = re.search(rb'depends=([^\0]*)', data).group(1).decode()
            dest = boot / 'lib/modules' / KVER / rel
            dest.parent.mkdir(parents=True, exist_ok=True); dest.write_bytes(data)
            modules[basename.replace('-', '_')] = {'path': rel, 'sha256': digest(dest), 'depends': dependencies.split(',') if dependencies else []}
    assert len(modules) == len(MODULE_NAMES), 'missing stock kernel module'
    deps = []
    for m in modules.values(): deps.append(m['path'] + ': ' + ' '.join(modules[d]['path'] for d in m['depends']) + '\n')
    (boot / 'lib/modules' / KVER / 'modules.dep').write_text(''.join(deps))
    spec = importlib.util.spec_from_file_location('mkcpio', ROOT / 'tools/play/mkcpio.py')
    mkcpio = importlib.util.module_from_spec(spec); spec.loader.exec_module(mkcpio)
    mkcpio.main(str(boot), str(args.out / 'bootstrap.cpio'))
    image = args.out / 'root.raw'
    with image.open('xb') as f: f.truncate(DISK_BYTES)
    config = args.e2fsprogs.parent.parent / 'etc/mke2fs.conf'
    if not config.exists(): config = Path('/opt/homebrew/etc/mke2fs.conf')
    shutil.copyfile(config, args.out / 'mke2fs.conf')
    tools = {name: args.e2fsprogs / 'sbin' / name for name in ('mke2fs', 'e2fsck', 'debugfs')}
    env = dict(os.environ, MKE2FS_CONFIG=str((args.out / 'mke2fs.conf').resolve()))
    checked([tools['mke2fs'], '-F', '-t', 'ext4', '-b', '4096', '-L', 'NATEMUROOT', '-U', '673af719-2222-4444-8888-12453af21736',
             '-E', 'root_owner=0:0', '-d', root, image], args.out / 'mke2fs.log', env)
    # Files originate in an unprivileged host directory; install normal root ownership using the
    # standard image editor, without mounting or inventing an ext4 writer.
    edits = ''.join(f'set_inode_field /{p.relative_to(root)} {field} 0\n'
                    for p in sorted(root.rglob('*')) for field in ('uid', 'gid'))
    (args.out / 'ownership.debugfs').write_text(edits)
    checked([tools['debugfs'], '-w', '-f', args.out / 'ownership.debugfs', image], args.out / 'ownership.log')
    checked([tools['e2fsck'], '-fn', image], args.out / 'initial-fsck.log')
    entries = {}
    for p in sorted(root.rglob('*')):
        mode = p.lstat().st_mode
        entries[str(p.relative_to(root))] = {'mode': oct(mode), 'installed_uid': 0, 'installed_gid': 0,
                                           **({'link': os.readlink(p)} if p.is_symlink() else {'sha256': digest(p)} if stat.S_ISREG(mode) else {})}
    manifest = {'purpose': 'installed ext4-root development and persistence check; not a performance claim',
                'disk_bytes': DISK_BYTES, 'payload_bytes': PAYLOAD_BYTES, 'source_sha256': source_sha, 'persisted_sha256': expected_sha,
                'kernel_package': {'path': str(args.kernel_deb.resolve()), 'sha256': KERNEL_DEB_SHA}, 'rng_inputs': rng,
                'modules': modules, 'rootfs': entries, 'producer': {str(p.resolve()): digest(p) for p in (Path(__file__), ROOT / 'tools/play/mkcpio.py')},
                'tools': {name: {'path': str(path.resolve()), 'sha256': digest(path)} for name, path in tools.items()},
                'outputs': {name: digest(args.out / name) for name in ('linux', 'bootstrap.cpio', 'root.raw', 'rootfs/sbin/init', 'bootstrap/init', 'mke2fs.conf')}}
    write_json(args.out / 'inputs.json', manifest)
    print(json.dumps({k: manifest[k] for k in ('disk_bytes', 'source_sha256', 'persisted_sha256', 'outputs')}, indent=2))


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    prep = parser.add_subparsers(dest='command', required=True).add_parser('prepare')
    for name in ('rng-inputs', 'kernel-deb', 'e2fsprogs', 'out'): prep.add_argument('--' + name, type=Path, required=True)
    prep.add_argument('--transport', choices=('mmio', 'pci'), default='mmio', help='pci: an image whose init has the PCI probe')
    return prepare(parser.parse_args())


if __name__ == '__main__':
    testenv.require_framework(__file__)
    raise SystemExit(main())
