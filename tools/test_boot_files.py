"""tools/boot_files.py: GPT entries give each partition's byte offset and mixed-endian PARTUUID; empty entries are skipped."""
import pathlib
import struct
import tempfile
import unittest
import uuid
from unittest.mock import patch

import boot_files


class Partitions(unittest.TestCase):
    def test_entries(self):
        head = bytearray(34 * 512)
        head[512:520] = b'EFI PART'
        struct.pack_into('<QII', head, 512 + 72, 2, 128, 128)
        part = uuid.UUID('19943023-2413-48ef-ae3d-c0972ee1b031')
        entry = 2 * 512 + 128          # the second entry; the first stays empty
        head[entry:entry + 16] = b'\x01' * 16
        head[entry + 16:entry + 32] = part.bytes_le
        struct.pack_into('<Q', head, entry + 32, 262144)
        self.assertEqual(boot_files.partitions(bytes(head)), [(262144 * 512, str(part))])

    def test_no_gpt(self):
        with self.assertRaises(ValueError):
            boot_files.partitions(bytes(34 * 512))

    def test_find_debugfs_prefers_path_then_brew_prefix(self):
        with patch.object(boot_files.shutil, 'which', side_effect=lambda name: '/bin/debugfs' if name == 'debugfs' else None):
            with patch.object(boot_files.os.path, 'isfile', return_value=True), \
                 patch.object(boot_files.os, 'access', return_value=True):
                self.assertEqual(boot_files.find_debugfs(), '/bin/debugfs')

        with tempfile.TemporaryDirectory() as tmp:
            sbin = pathlib.Path(tmp) / 'sbin'
            sbin.mkdir()
            exe = sbin / 'debugfs'
            exe.write_text('#!/bin/sh\n')
            exe.chmod(0o755)
            with patch.object(boot_files.shutil, 'which', side_effect=lambda name: '/usr/bin/brew' if name == 'brew' else None):
                with patch.object(boot_files.os.path, 'isfile', side_effect=lambda p: p == str(exe)), \
                     patch.object(boot_files.os, 'access', side_effect=lambda p, m: p == str(exe)), \
                     patch.object(boot_files.subprocess, 'run') as run:
                    run.return_value = boot_files.subprocess.CompletedProcess(['brew'], 0, f'{tmp}\n', '')
                    self.assertEqual(boot_files.find_debugfs(), str(exe))

    def test_extract_boot_files_missing_debugfs(self):
        with patch.object(boot_files, 'find_debugfs', return_value=None):
            with self.assertRaisesRegex(RuntimeError, 'brew install e2fsprogs'):
                boot_files.extract_boot_files('disk.raw')


if __name__ == '__main__':
    unittest.main()
