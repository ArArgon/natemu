"""The fio tests' inputs checked against their pins: the block test's root tree and Debian's fio with its ELF closure."""
import hashlib
import io
import json
import lzma
import os
import stat
import subprocess
import tarfile
from pathlib import Path, PurePosixPath
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E402,F401
from debian_kernel import KERNEL_SHA
from io_common import digest

INDEX_SHA = '7778d3e3f303b7ddb8ce0fe7c8d57473a076c6bf2e8f241f75421d2396352498'
FIO_SHA = '92a0d1b5336c17e34d07e911a814fd6d0921a574a27bb210600f770ce575208c'
PROFILES = ('fsync-4k-q1', 'mixed-4k-q1', 'mixed-4k-q16', 'precondition', 'rand-read-4k-q1',
            'rand-read-4k-q16', 'seq-read-128k-q16', 'seq-write-128k-q16', 'verify-read', 'verify-write', 'warm-read')


def guest(root, name):
    """Resolve a guest symlink without ever following an absolute link on the host."""
    pending, parts, links = list(PurePosixPath(name).parts), [], 0
    while pending:
        part = pending.pop(0)
        if part in ('/', '.', ''): continue
        if part == '..':
            if parts: parts.pop()
            continue
        p = root.joinpath(*parts, part)
        if p.is_symlink():
            links += 1
            if links > 64: raise ValueError(f'guest symlink loop: {name}')
            target = os.readlink(p)
            if target.startswith('/'): parts = []
            pending = list(PurePosixPath(target).parts) + pending
        else: parts.append(part)
    return root.joinpath(*parts)


def tree_manifest(root):
    result = {}
    for p in sorted(root.rglob('*')):
        mode = p.lstat().st_mode
        result[str(p.relative_to(root))] = {'mode': oct(mode), **(
            {'link': os.readlink(p)} if p.is_symlink() else
            {'sha256': digest(p)} if stat.S_ISREG(mode) else {})}
    return result


def manifest_matches(actual, expected, *, exact_keys=True):
    """Compare tree manifests while allowing testkit's read-only cache sealing (0o222 stripped)."""
    if set(actual) != set(expected):
        return False
    for name, act in actual.items():
        exp = expected[name]
        if exact_keys and set(act) != set(exp):
            return False
        for k, v in act.items():
            if k not in exp:
                return False
            if k == 'mode':
                act_m, exp_m = int(v, 8), int(exp[k], 8)
                # Allow testkit read-only cache sealing (0o222 stripped) and macOS/BSD stripping
                # setuid/setgid (0o6000) when cloning into a foreign-group directory such as /tmp.
                if act_m & ~exp_m != 0 or (exp_m & ~act_m) & ~0o6222 != 0:
                    return False
            elif exp[k] != v:
                return False
    return True


def restore_manifest_modes(root, expected):
    """Restore pinned file modes after cloning a read-only sealed cache tree."""
    for rel, entry in sorted(expected.items()):
        p = root / rel
        if not p.is_symlink():
            want_mode = stat.S_IMODE(int(entry['mode'], 8))
            if stat.S_IMODE(p.lstat().st_mode) != want_mode:
                p.chmod(want_mode)


def verify_inputs(args):
    prep, old = args.fio_prep, args.block_inputs
    pin = json.loads((old / 'inputs.json').read_text())
    for name, sha in pin['outputs'].items():
        if digest(old / name) != sha: raise ValueError(f'block input changed: {name}')
    if digest(old / 'linux') != KERNEL_SHA: raise ValueError('kernel pin')
    actual = tree_manifest(old / 'rootfs')
    if not manifest_matches(actual, pin['rootfs'], exact_keys=False): raise ValueError('block root tree changed')
    for line in (prep / 'preparation-files.sha256').read_text().splitlines():
        sha, name = line.split('  ', 1)
        rel = PurePosixPath(name)
        if rel.is_absolute() or '..' in rel.parts or digest(prep / name) != sha: raise ValueError(f'preparation hash: {name}')
    index = prep / 'metadata/Packages.trixie.xz'
    if digest(index) != INDEX_SHA: raise ValueError('signed index pin')
    packages = json.loads((prep / 'packages.json').read_text())
    index_by_file = {}
    for record in lzma.decompress(index.read_bytes()).decode().split('\n\n'):
        fields = dict(line.split(': ', 1) for line in record.splitlines() if line and not line[0].isspace() and ': ' in line)
        if 'Filename' in fields: index_by_file[fields['Filename']] = fields
    expected, links = {}, []
    for package in packages:
        fields = index_by_file[package['filename']]
        for k, field in [('sha256', 'SHA256'), ('package', 'Package'), ('version', 'Version')]:
            if package[k] != fields[field]: raise ValueError(f'package differs from signed index: {package["package"]}')
        deb = prep / 'packages' / Path(package['filename']).name
        if digest(deb) != package['sha256'] or deb.stat().st_size != int(fields['Size']): raise ValueError(f'package changed: {deb}')
        if package['package'] == 'fio' and (package['version'] != '3.39-1' or package['sha256'] != FIO_SHA): raise ValueError('fio pin')
        names = subprocess.check_output(['ar', 't', str(deb)], text=True, timeout=30).splitlines()
        data = subprocess.check_output(['ar', 'p', str(deb), next(x for x in names if x.startswith('data.tar'))], timeout=30)
        with tarfile.open(fileobj=io.BytesIO(data)) as archive:
            for member in archive:
                rel = PurePosixPath(member.name)
                if rel.is_absolute() or '..' in rel.parts: raise ValueError('package path')
                name = str(rel)
                if member.isfile(): expected[name] = {'sha256': hashlib.sha256(archive.extractfile(member).read()).hexdigest()}
                elif member.issym() or member.islnk(): links.append((name, member.linkname, member.islnk()))
                elif not member.isdir(): raise ValueError('package special file')
    for name, target, hard in links:
        expected[name] = expected[str(PurePosixPath(target))].copy() if hard else {'link': target}
    expected.update({'lib': {'link': 'usr/lib'}, 'lib64': {'link': 'usr/lib64'}})
    staged = tree_manifest(prep / 'rootfs')
    if {n for n, e in staged.items() if 'link' in e or 'sha256' in e} != set(expected): raise ValueError('extra/missing package files')
    for name, e in expected.items():
        if any(staged[name].get(k) != v for k, v in e.items()): raise ValueError(f'package extraction changed: {name}')
    elf = json.loads((prep / 'elf-closure.json').read_text())
    if elf['missing'] or elf['entry'] != '/usr/bin/fio': raise ValueError('incomplete ELF closure')
    root = prep / 'rootfs'
    for name, obj in elf['objects'].items():
        p = guest(root, name)
        if digest(p) != obj['sha256']: raise ValueError(f'ELF object changed: {name}')
        for target in list(obj['needed'].values()) + ([obj['interpreter']] if obj['interpreter'] else []):
            key = '/' + str(guest(root, target).relative_to(root))
            if key not in elf['objects']: raise ValueError(f'ELF target missing: {target}')
    profiles = sorted(p.stem for p in (prep / 'profiles').glob('*.fio'))
    if profiles != list(PROFILES): raise ValueError('profile set changed')
    result = {'packages': len(packages), 'package_files': len(expected), 'elf_objects': len(elf['objects']),
              'profiles': profiles, 'block_inputs_sha256': digest(old / 'inputs.json'), 'package_manifest_sha256': digest(prep / 'packages.json')}
    print(json.dumps(result), flush=True)
    return pin, result
