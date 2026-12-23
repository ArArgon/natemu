"""The initramfs of a Linux guest on the pinned Debian netboot kernel: BusyBox, the kernel package's stock modules with what
they depend on, and the test's init."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import importlib.util
import io
import json
import lzma
import re
import subprocess
import sys
import tarfile
from pathlib import Path

from debian_kernel import KERNEL_DEB_SHA, KERNEL_SHA, KVER
from io_common import ROOT, digest, write_json
from testkit.cache import clone



def busybox_applets(busybox: bytes) -> list:
    """The applet names in BusyBox's name table (what `busybox --list` prints): NUL-separated and sorted, from `[`."""
    start = busybox.find(b'[\0[[\0')
    assert start >= 0, 'no BusyBox applet name table'
    names = [n.decode() for n in busybox[start:busybox.index(b'\0\0', start)].split(b'\0')]
    assert names == sorted(names) and 'sh' in names, 'not a BusyBox applet name table'
    return names


def busybox_from(deb: Path) -> bytes:
    archive = subprocess.check_output(['ar', 'p', str(deb), 'data.tar.xz'], timeout=10)
    with tarfile.open(fileobj=io.BytesIO(archive)) as package:
        members = [m for m in package if m.name.removeprefix('./') in ('usr/bin/busybox', 'bin/busybox') and m.isfile()]
        assert len(members) == 1, 'one unchanged BusyBox executable required'
        busybox = package.extractfile(members[0]).read()
    assert busybox[:4] == b'\x7fELF' and int.from_bytes(busybox[18:20], 'little') == 62, 'not an x86-64 BusyBox'
    return busybox


def module_closure(deb: Path, names) -> dict:
    """Each module `names` lists and every module they depend on, from the kernel package: name -> (path under
    lib/modules/KVER, uncompressed .ko, its direct dependencies)."""
    archive = lzma.decompress(subprocess.check_output(['ar', 'p', str(deb), 'data.tar.xz'], timeout=60))   # plain tar: cheap to seek
    prefix = f'usr/lib/modules/{KVER}/'
    with tarfile.open(fileobj=io.BytesIO(archive), mode='r:') as package:
        index = {}
        for m in package.getmembers():
            rel = m.name.removeprefix('./')
            if m.isfile() and rel.startswith(prefix) and rel.endswith('.ko.xz'):
                index[Path(rel).name.removesuffix('.ko.xz').replace('-', '_')] = (rel.removeprefix(prefix).removesuffix('.xz'), m)
        out, todo = {}, [n.replace('-', '_') for n in names]
        while todo:
            name = todo.pop(0)
            if name in out: continue
            assert name in index, f'{name}: no such module in the kernel package (built in, or not built?)'
            rel, member = index[name]
            data = lzma.decompress(package.extractfile(member).read())
            assert data[:4] == b'\x7fELF' and ('vermagic=' + KVER).encode() in data, f'{name}: not a {KVER} module'
            found = re.search(rb'(?:^|\0)depends=([^\0]*)', data)
            assert found, f'{name}: no depends= in its modinfo'
            deps = [d.replace('-', '_') for d in found.group(1).decode().split(',') if d]
            out[name] = (rel, data, deps)
            todo += deps
    return out


def modules_dep(modules: dict) -> str:
    """modules.dep: each module's transitive dependencies, every one before all it depends on (BusyBox's modprobe loads
    them from the end). A depth-first post-order is a load order (each module after its dependencies); the line is it
    reversed, so a module two others share (drm, under ttm and drm_kms_helper) is loaded before either."""
    def chain(name):
        order = []
        def visit(m):
            for d in modules[m][2]:
                if d not in order: visit(d)
            if m not in order: order.append(m)
        visit(name)
        return order[-2::-1]
    return ''.join(f'{rel}:' + ''.join(' ' + modules[d][0] for d in chain(n)) + '\n' for n, (rel, _, _) in sorted(modules.items()))


def prepare(args, init, modules, applets, cpio, purpose, files=None):
    """The initramfs: BusyBox with `applets`, `modules` and what they need, `init`, and `files` (path in the root ->
    an executable to copy there; run_display.py's kms_pattern)."""
    files = files or {}
    args.out.mkdir(parents=True, exist_ok=True)
    assert digest(args.kernel) == KERNEL_SHA, 'not the pinned Debian kernel'
    assert digest(args.kernel_deb) == KERNEL_DEB_SHA, 'not the pinned Debian kernel package'
    clone(args.kernel, args.out / 'linux')
    root = args.out / 'rootfs'
    for name in ('bin', 'dev', 'proc', 'sys', 'tmp', 'lib/modules/' + KVER):
        (root / name).mkdir(parents=True, exist_ok=True)
    busybox = busybox_from(args.busybox_deb)
    assert not set(applets) - set(busybox_applets(busybox)), f'BusyBox lacks one of {applets}'
    (root / 'bin/busybox').write_bytes(busybox)
    (root / 'bin/busybox').chmod(0o755)
    for applet in applets: (root / 'bin' / applet).symlink_to('busybox')
    for rel, src in files.items():
        (root / rel).write_bytes(src.read_bytes())
        (root / rel).chmod(0o755)
    modules = module_closure(args.kernel_deb, modules)
    for rel, data, _ in modules.values():
        dest = root / 'lib/modules' / KVER / rel
        dest.parent.mkdir(parents=True, exist_ok=True)
        dest.write_bytes(data)
    (root / 'lib/modules' / KVER / 'modules.dep').write_text(modules_dep(modules))
    (root / 'init').write_text(init)
    (root / 'init').chmod(0o755)
    spec = importlib.util.spec_from_file_location('mkcpio', ROOT / 'tools/play/mkcpio.py')
    mkcpio = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mkcpio)
    mkcpio.main(str(root), str(args.out / cpio))
    producer = Path(sys.modules['__main__'].__file__).resolve()
    manifest = {'purpose': purpose,
                'kernel_version': KVER, 'sources': {p.name: digest(p) for p in (args.kernel, args.kernel_deb, args.busybox_deb, *files.values())},
                'producer': {str(p.relative_to(ROOT)): digest(p) for p in sorted({producer, Path(__file__).resolve(), ROOT / 'tools/play/mkcpio.py'})},
                'modules': {n: {'path': rel, 'sha256': digest(root / 'lib/modules' / KVER / rel), 'depends': deps}
                            for n, (rel, _, deps) in sorted(modules.items())},
                'outputs': {str(p.relative_to(args.out)): digest(p)
                            for p in (args.out / 'linux', args.out / cpio, root / 'init', root / 'bin/busybox', *(root / r for r in files))}}
    write_json(args.out / 'inputs.json', manifest)
    print(json.dumps(manifest, indent=2))
