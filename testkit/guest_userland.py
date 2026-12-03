"""The one initramfs builder of the guest benchmarks (tests/bench run_glmark2, run_web_tooling, run_speedometer,
run_desktop): a Debian userland input (a recipe under tools/bench, built by testkit/inputs.py into the cache) with a
small uncompressed newc cpio appended, the runner's init and helpers.

    tail = tail_cpio([('init', stat.S_IFREG | 0o755, script), *dirs('harness')])
    record = make_initrd(inputs, out / 'initrd.img', tail)     # the userland checked against its provenance, then tail
"""
import hashlib
import importlib.util
import json
import pathlib
import stat

from testkit import cache, paths


def _entry():
    spec = importlib.util.spec_from_file_location('mkcpio', paths.repo_root() / 'tools' / 'play' / 'mkcpio.py')
    mod = importlib.util.module_from_spec(spec); spec.loader.exec_module(mod)
    return mod.entry


def dirs(*names: str) -> list:
    """Folder entries for cpio() and tail_cpio()."""
    return [(n, stat.S_IFDIR | 0o755, b'') for n in names]


def cpio(items: list) -> bytes:
    """An uncompressed newc cpio of (path, mode, data) or (path, mode, data, (major, minor)) entries, in order, and the
    trailer."""
    import io
    entry, out = _entry(), io.BytesIO()
    for ino, item in enumerate(items, 1): entry(out, ino, *item)
    entry(out, 0, 'TRAILER!!!', 0)
    return out.getvalue()


BASE = [('dev', stat.S_IFDIR | 0o755, b''), ('dev/console', stat.S_IFCHR | 0o600, b'', (5, 1)),
        ('proc', stat.S_IFDIR | 0o555, b''), ('sys', stat.S_IFDIR | 0o555, b''), ('tmp', stat.S_IFDIR | 0o1777, b''),
        ('etc/hosts', stat.S_IFREG | 0o644, b'127.0.0.1 localhost\n')]


def tail_cpio(files: list) -> bytes:
    """cpio() of /dev, /dev/console, the folders an init mounts on (/proc, /sys, /tmp) and /etc/hosts, then `files`."""
    return cpio([*BASE, *files])


def append(src: pathlib.Path, dest: pathlib.Path, tail: bytes) -> pathlib.Path:
    """dest: an APFS clone of `src`, zero-padded to 4 bytes (the kernel reads an appended archive only from a 4-byte
    boundary), then `tail`."""
    dest = pathlib.Path(dest)
    dest.unlink(missing_ok=True)
    cache.clone(src, dest)
    with open(dest, 'ab') as f:
        f.write(b'\0' * (-dest.stat().st_size % 4)); f.write(tail)
    return dest


def make_initrd(inputs: pathlib.Path, dest: pathlib.Path, tail: bytes) -> dict:
    """dest: the input's userland.cpio.zst (its sha256 checked against the entry's provenance) with `tail` appended.
    Returns what the result records: the userland's sha256, its builder and package versions."""
    src = pathlib.Path(inputs) / 'userland.cpio.zst'
    recorded = json.loads((pathlib.Path(inputs) / 'provenance.json').read_text())
    h = hashlib.sha256()
    with open(src, 'rb') as f:
        for block in iter(lambda: f.read(1 << 20), b''): h.update(block)
    sha = h.hexdigest()
    if sha != recorded['userland_sha256']: raise SystemExit(f'{src}: sha256 {sha}, its entry recorded {recorded["userland_sha256"]}')
    append(src, dest, tail)
    versions = pathlib.Path(inputs) / 'versions.txt'
    return {'userland_sha256': sha, 'builder': recorded.get('builder'),
            'versions': versions.read_text().strip().splitlines() if versions.is_file() else None}
