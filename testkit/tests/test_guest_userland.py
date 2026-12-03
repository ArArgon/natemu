"""testkit.guest_userland: the appended cpio's listing and the initramfs it ends."""
import hashlib
import json
import stat
import subprocess

import pytest

from testkit import guest_userland as gu


def _listing(data: bytes) -> list[str]:
    return subprocess.run(['cpio', '-t'], input=data, capture_output=True, check=True).stdout.decode().split()


def test_the_tail_lists_the_base_then_the_files():
    tail = gu.tail_cpio([('init', stat.S_IFREG | 0o755, b'#!/bin/sh\n'), *gu.dirs('harness')])
    assert _listing(tail) == ['dev', 'dev/console', 'proc', 'sys', 'tmp', 'etc/hosts', 'init', 'harness']
    assert _listing(gu.cpio(gu.dirs('a', 'a/b'))) == ['a', 'a/b']


def test_make_initrd_checks_the_userland_and_pads_before_the_tail(tmp_path):
    inputs = tmp_path / 'in'; inputs.mkdir()
    (inputs / 'userland.cpio.zst').write_bytes(b'12345')
    sha = hashlib.sha256(b'12345').hexdigest()
    (inputs / 'provenance.json').write_text(json.dumps({'userland_sha256': sha, 'builder': 'b'}))
    (inputs / 'versions.txt').write_text('pkg 1\n')
    rec = gu.make_initrd(inputs, tmp_path / 'initrd.img', b'TAIL')
    assert (tmp_path / 'initrd.img').read_bytes() == b'12345\0\0\0TAIL'
    assert rec == {'userland_sha256': sha, 'builder': 'b', 'versions': ['pkg 1']}
    (inputs / 'provenance.json').write_text(json.dumps({'userland_sha256': '0' * 64}))
    with pytest.raises(SystemExit): gu.make_initrd(inputs, tmp_path / 'initrd.img', b'')
