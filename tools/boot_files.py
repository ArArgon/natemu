#!/usr/bin/env python3
"""Copy the kernel and initramfs out of a raw GPT disk image (for natemu's direct kernel boot) and print the root= option.

    python3 tools/boot_files.py DISK [OUTDIR]

Finds the partition whose /boot holds a vmlinuz-VERSION (the newest when several), writes OUTDIR/vmlinuz and
OUTDIR/initrd.img (OUTDIR defaults to DISK's directory) and prints `root=PARTUUID=...` for that partition. Assumes /boot
lives on the root filesystem, as in Debian's cloud images. Reads ext2/3/4 with Homebrew e2fsprogs' debugfs.
"""
from __future__ import annotations

import os
import pathlib
import re
import shutil
import struct
import subprocess
import sys
import uuid

DEBUGFS = '/opt/homebrew/opt/e2fsprogs/sbin/debugfs'
SECTOR = 512


def find_debugfs():
    # type: () -> str | None
    """Locate e2fsprogs debugfs across PATH, standard Homebrew prefixes, and `brew --prefix e2fsprogs`."""
    candidates = [
        shutil.which('debugfs'),
        '/opt/homebrew/opt/e2fsprogs/sbin/debugfs',
        '/usr/local/opt/e2fsprogs/sbin/debugfs',
    ]
    for cand in candidates:
        if cand and os.path.isfile(cand) and os.access(cand, os.X_OK):
            return cand
    brew = shutil.which('brew')
    if brew:
        try:
            r = subprocess.run(
                [brew, '--prefix', 'e2fsprogs'],
                capture_output=True, text=True, timeout=3, check=False,
            )
            if r.returncode == 0 and r.stdout.strip():
                cand = os.path.join(r.stdout.strip(), 'sbin', 'debugfs')
                if os.path.isfile(cand) and os.access(cand, os.X_OK):
                    return cand
        except (OSError, subprocess.SubprocessError):
            pass
    return None


def partitions(head):
    """(byte offset, PARTUUID) of each GPT entry in HEAD, the disk's first 34 sectors."""
    if head[SECTOR:SECTOR + 8] != b'EFI PART':
        raise ValueError('no GPT header at LBA 1')
    table, count, size = struct.unpack_from('<QII', head, SECTOR + 72)
    out = []
    for i in range(count):
        entry = head[table * SECTOR + i * size:][:size]
        if len(entry) < 40 or entry[:16] == bytes(16):
            continue
        out.append((struct.unpack_from('<Q', entry, 32)[0] * SECTOR, str(uuid.UUID(bytes_le=entry[16:32]))))
    return out


def _quote_debugfs_arg(value):
    text = str(value).replace('"', '\\"')
    return f'"{text}"'


def debugfs(disk, offset, request, exe=None):
    exe = exe or find_debugfs() or DEBUGFS
    return subprocess.run(
        [exe, '-R', request, f'{disk}?offset={offset}'],
        capture_output=True, text=True,
    ).stdout


def version_key(v):
    return [int(p) if p.isdigit() else p for p in re.split(r'(\d+)', v)]


def extract_boot_files(disk, outdir=None):
    exe = find_debugfs()
    if not exe:
        raise RuntimeError('e2fsprogs debugfs not found; install it with: brew install e2fsprogs')
    disk = pathlib.Path(disk).resolve()
    outdir = pathlib.Path(outdir or disk.parent).resolve()
    outdir.mkdir(parents=True, exist_ok=True)
    with open(disk, 'rb') as f:
        head = f.read(34 * SECTOR)
    for offset, partuuid in partitions(head):
        versions = re.findall(r'\bvmlinuz-(\S+)', debugfs(disk, offset, 'ls /boot', exe=exe))
        if not versions:
            continue
        v = max(versions, key=version_key)
        for name in ('vmlinuz', 'initrd.img'):
            dest = outdir / name
            if dest.exists():
                dest.unlink()
            req = f'dump {_quote_debugfs_arg(f"/boot/{name}-{v}")} {_quote_debugfs_arg(dest)}'
            debugfs(disk, offset, req, exe=exe)
            if not dest.is_file() or not dest.stat().st_size:
                raise RuntimeError(f'could not copy /boot/{name}-{v}')
        return f'root=PARTUUID={partuuid}'
    raise RuntimeError(f'no partition of {disk} has /boot/vmlinuz-*')


def main(disk, outdir=None):
    try:
        print(extract_boot_files(disk, outdir))
    except (RuntimeError, ValueError, OSError) as exc:
        sys.exit(str(exc))


if __name__ == '__main__':
    if len(sys.argv) not in (2, 3):
        sys.exit(__doc__.strip().splitlines()[2].strip())
    main(*sys.argv[1:])
