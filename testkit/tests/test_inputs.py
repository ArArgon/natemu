import hashlib
import http.server
import json
import os
import struct
import subprocess
import threading

import pytest

from testkit import cache, inputs, resources
from testkit.prepare import BuildFailure


@pytest.fixture
def server():
    class H(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            self.send_response(200); self.end_headers(); self.wfile.write(b'not the pinned file\n')
        def log_message(self, *a): pass
    s = http.server.ThreadingHTTPServer(('127.0.0.1', 0), H)
    threading.Thread(target=s.serve_forever, daemon=True).start()
    yield f'http://127.0.0.1:{s.server_address[1]}'
    s.shutdown()


def test_wrong_pin_is_unpreparable(server, monkeypatch, tmp_path):
    """A download whose bytes do not match its pin stops the root with Unpreparable, and nothing is published."""
    monkeypatch.setenv('NATEMU_TEST_CACHE', str(tmp_path / 'c'))
    real = resources.declarations()
    monkeypatch.setattr(resources, 'declarations', lambda: {n: dict(d, urls=[f'{server}/{n}']) for n, d in real.items()})
    with pytest.raises(resources.Unpreparable) as e:
        inputs.root()
    assert 'pinned' in str(e.value)
    assert not (tmp_path / 'c' / 'input-root').exists()


def test_every_component_is_declared():
    names = set(resources.declarations())
    assert {'debian-netboot-linux', 'debian-netboot-initrd', 'busybox-static-deb', 'debian-kernel-deb', 'qemu-user-static'} <= names


@pytest.mark.slow
def test_root_builds_once_and_holds_exactly_the_inputs():
    try: r = inputs.root()
    except BuildFailure as e:
        if 'container system start' in str(e): pytest.skip("not checked: an input must be built and Apple's container service is not running")
        raise
    with cache.peek():          # the second build finds every component and the root itself: anything rebuilt raises Miss
        assert inputs.root() == r
    for rel in inputs.PATHS:
        assert (r / rel).exists(), rel
    stray = [p for p in r.rglob('*') if p.is_file() and not any(p.relative_to(r).as_posix().startswith(rel) for rel in inputs.PATHS)]
    assert not stray
    assert not list(r.rglob('expected.json'))           # answers come from the locks, never from the input root


# ---------------------------------------------------------------- container-built inputs (stubbed builds)
def _static_elf() -> bytes:
    """An x86-64 ELF header with one PT_LOAD and no PT_INTERP/PT_DYNAMIC (what the stress recipe checks)."""
    hdr = b'\x7fELF\x02\x01\x01' + b'\0' * 9 + struct.pack('<HHIQQQIHHHHHH', 2, 62, 1, 0, 64, 0, 0, 64, 56, 1, 0, 0, 0)
    return hdr + struct.pack('<IIQQQQQQ', 1, 5, 0, 0, 0, 120, 120, 0x1000)


def test_container_inputs_need_container(monkeypatch, tmp_path):
    """Without Apple's container the recipes stop with a BuildFailure that says what to install."""
    monkeypatch.setenv('NATEMU_TEST_CACHE', str(tmp_path / 'c'))
    monkeypatch.setattr(inputs.shutil, 'which', lambda n: None)
    for build in (inputs.fio_prep, inputs.stress_ng):
        with pytest.raises(BuildFailure) as e:
            build()
        assert 'brew install container' in str(e.value)


def test_kernel_symbols_need_a_zstd_decompressor(monkeypatch, tmp_path):
    """The kernel-symbols input (the EL0 sampler report's kernel names) stops with a BuildFailure that says what to install
    when neither Python's compression.zstd nor zstd is there; with one it writes the table."""
    import sys
    from testkit import paths
    script = paths.repo_root() / 'tests' / 'lib' / 'sample_symbols.py'
    img = bytearray(5 * 512 + 0x100) + b'\x28\xb5\x2f\xfd' + bytes(16)
    img[0x1f1] = 4
    img[0x202:0x206] = b'HdrS'      # the bzImage's setup header
    struct.pack_into('<II', img, 0x248, 0x100, 20)
    (tmp_path / 'bz').write_bytes(bytes(img))
    monkeypatch.setitem(sys.modules, 'compression', None)
    monkeypatch.setitem(sys.modules, 'compression.zstd', None)
    monkeypatch.setattr(inputs.shutil, 'which', lambda n: None)
    real = inputs.pathlib.Path.is_file
    monkeypatch.setattr(inputs.pathlib.Path, 'is_file', lambda p: False if p.name == 'zstd' else real(p))
    (tmp_path / 'out').mkdir()
    with pytest.raises(BuildFailure) as e:
        inputs._kernel_symbols_recipe(tmp_path / 'out', [tmp_path / 'bz', script])
    assert 'brew install zstd' in str(e.value) and not (tmp_path / 'out' / 'kallsyms.txt').exists()


def test_unreachable_snapshot_is_unpreparable_with_the_url(monkeypatch, tmp_path):
    monkeypatch.setattr(inputs.shutil, 'which', lambda n: '/usr/bin/true')
    url = 'http://snapshot.debian.org/archive/debian/20261108T000000Z/dists/trixie/InRelease'
    monkeypatch.setattr(inputs.subprocess, 'run',
                        lambda *a, **k: subprocess.CompletedProcess(a, 100, '', f'E: Failed to fetch {url}  Could not resolve host\n'))
    with pytest.raises(resources.Unpreparable) as e:
        inputs._in_container('fio-prep', tmp_path, tmp_path)
    assert url in str(e.value)


def test_container_build_timeout_is_a_build_failure(monkeypatch, tmp_path):
    monkeypatch.setattr(inputs.shutil, 'which', lambda n: '/usr/bin/true')
    calls = []
    def run(*a, **k):
        calls.append(a[0][:2])
        if a[0][:2] == ['container', 'run']: raise subprocess.TimeoutExpired(a[0], k['timeout'])
    monkeypatch.setattr(inputs.subprocess, 'run', run)
    with pytest.raises(BuildFailure, match='more than 3600 s'):
        inputs._in_container('stress-ng', tmp_path, tmp_path)
    assert ['container', 'kill'] in calls                 # the container is stopped, not only its client


def test_the_container_reads_a_copy_of_the_recipe_in_the_cache(monkeypatch, tmp_path):
    """macOS asks before `container` may read a clone in Documents, and the build would wait for the answer in silence."""
    recipe, work, seen = tmp_path / 'r', tmp_path / 'w', []
    recipe.mkdir(); work.mkdir(); (recipe / 'container.sh').write_text('true\n')
    monkeypatch.setattr(inputs.paths, 'cache_root', lambda: tmp_path / 'cache')
    monkeypatch.setattr(inputs.artifacts, 'container_builder', lambda: 'local')
    monkeypatch.setattr(inputs.shutil, 'which', lambda n: '/usr/bin/true')
    def run(cmd, **k):
        seen.append(mounted := inputs.pathlib.Path(next(c for c in cmd if c.endswith(':/recipe:ro')).split(':')[0]))
        assert (mounted / 'container.sh').read_text() == 'true\n'
        return subprocess.CompletedProcess(cmd, 0, '', '')
    monkeypatch.setattr(inputs.subprocess, 'run', run)
    (tmp_path / 'cache/build-tmp' / f'recipe-natemu-build-stress-ng-{inputs.os.getpid()}').mkdir(parents=True)     # a killed build's
    inputs._in_container('stress-ng', recipe, work)
    assert seen[0].is_relative_to(tmp_path / 'cache') and not seen[0].exists()


@pytest.mark.parametrize('pinned', ['a 1\n', 'a 0\n', None])
def test_only_pins_the_recipe_lacks_are_reported_as_new(monkeypatch, tmp_path, pinned):
    """A recipe copies its own pins to /work too: a build that fails after that says why, not `no pins`."""
    monkeypatch.setattr(inputs.paths, 'state_dir', lambda: tmp_path / 'state')
    monkeypatch.setattr(inputs.shutil, 'which', lambda n: '/usr/bin/true')
    monkeypatch.setattr(inputs.subprocess, 'run', lambda *a, **k: subprocess.CompletedProcess(a, 1, '', "cp: cannot create 'x': File exists\n"))
    recipe, work = tmp_path / 'r', tmp_path / 'w'
    recipe.mkdir(); work.mkdir()
    (work / 'packages.txt').write_text('a 1\n')
    if pinned: (recipe / 'packages.txt').write_text(pinned)
    with pytest.raises(BuildFailure) as e:
        inputs._in_container('desktop', recipe, work)
    if pinned == 'a 1\n': assert 'File exists' in str(e.value) and not (tmp_path / 'state').exists()
    else: assert 'no pins' in str(e.value) and (tmp_path / 'state/repin/desktop/packages.txt').read_text() == 'a 1\n'


def test_stress_ng_entry_has_binary_source_and_provenance(monkeypatch, tmp_path):
    monkeypatch.setenv('NATEMU_TEST_CACHE', str(tmp_path / 'c'))
    seen = []
    def fake(name, recipe, work, **kw):
        seen.append(recipe); (work / 'bin').mkdir(); (work / 'bin/stress-ng').write_bytes(_static_elf())
        (work / 'source.tar.xz').write_bytes(b'orig')
    monkeypatch.setattr(inputs, '_in_container', fake)
    d = inputs.stress_ng()
    prov = json.loads((d / 'provenance.json').read_text())
    assert set(prov) == {'binary_sha256', 'source_sha256', 'recipe_sha256', 'builder'}
    assert prov['binary_sha256'] == hashlib.sha256(_static_elf()).hexdigest()
    assert prov['source_sha256'] == hashlib.sha256(b'orig').hexdigest()
    assert seen[0].name == 'stress-ng' and prov['recipe_sha256'] == inputs.recipe_sha256(seen[0])
    assert inputs.artifacts.BENCH_BUILDER in prov['builder']


def test_dynamic_stress_binary_is_refused(monkeypatch, tmp_path):
    monkeypatch.setenv('NATEMU_TEST_CACHE', str(tmp_path / 'c'))
    dynamic = bytearray(_static_elf()); struct.pack_into('<I', dynamic, 64, 3)          # PT_INTERP
    def fake(name, recipe, work, **kw):
        (work / 'bin').mkdir(); (work / 'bin/stress-ng').write_bytes(bytes(dynamic)); (work / 'source.tar.xz').write_bytes(b'orig')
    monkeypatch.setattr(inputs, '_in_container', fake)
    with pytest.raises(BuildFailure, match='not fully static'):
        inputs.stress_ng()


def test_fio_prep_runs_the_closure_on_the_container_output(monkeypatch, tmp_path):
    monkeypatch.setenv('NATEMU_TEST_CACHE', str(tmp_path / 'c'))
    calls = []
    monkeypatch.setattr(inputs, '_in_container', lambda name, recipe, work, **kw: (work / 'Packages.trixie.xz').write_bytes(b'x'))
    def runner(script, *args):
        calls.append((str(script), args)); args[2].mkdir(); (args[2] / 'elf-closure.json').write_text('{}')
    monkeypatch.setattr(inputs, '_runner', runner)
    d = inputs.fio_prep()
    assert d.name == 'fio-prep' and (d / 'elf-closure.json').exists() and not (d.parent / 'work').exists()
    assert calls[0][0] == 'io/fio-prep/closure.py' and calls[0][1][1].name == 'fio-prep'


def test_writable_clone_restores_the_pinned_modes(tmp_path):
    """Cache entries are read-only; the matrix recipe hands run_io_matrix.py clones whose rootfs modes equal the pin."""
    src = tmp_path / 'src'; (src / 'rootfs/sbin').mkdir(parents=True)
    (src / 'rootfs/sbin/init').write_text('#!/bin/sh\n'); (src / 'rootfs/data').write_text('x')
    (src / 'inputs.json').write_text(json.dumps({'rootfs': {'sbin/init': {'mode': '0o100755'}, 'data': {'mode': '0o100640'}}}))
    (src / 'suid').write_text('x')
    for p in (src / 'rootfs/sbin/init', src / 'rootfs/data', src / 'inputs.json'): p.chmod(0o444)
    (src / 'suid').chmod(0o4555)                                                # a read-only setuid file (chfn in fio's root)
    inputs.writable_clone(src, tmp_path / 'dest')
    mode = lambda rel: (tmp_path / 'dest' / rel).stat().st_mode & 0o7777
    assert (mode('rootfs/sbin/init'), mode('rootfs/data'), mode('inputs.json'), mode('suid')) == (0o755, 0o640, 0o644, 0o4755)
    assert (src / 'rootfs/sbin/init').stat().st_mode & 0o777 == 0o444        # the source is untouched


def test_matrix_inputs_prepares_from_writable_clones(monkeypatch, tmp_path):
    monkeypatch.setenv('NATEMU_TEST_CACHE', str(tmp_path / 'c'))
    fio, block = tmp_path / 'fio', tmp_path / 'block'
    for d in (fio, block): d.mkdir(); (d / 'f').write_text('x'); (d / 'f').chmod(0o444)
    monkeypatch.setattr(inputs, 'fio_prep', lambda: fio); monkeypatch.setattr(inputs, 'block_inputs', lambda: block)
    calls = []
    def runner(script, *args):
        assert args[0] == 'prepare'
        a = dict(zip(args[1::2], args[2::2])); calls.append((script, a))
        assert all(os.access(a[k] / 'f', os.W_OK) for k in ('--fio-prep', '--block-inputs'))
        a['--out'].mkdir(); (a['--out'] / 'inputs.json').write_text('{}')
    monkeypatch.setattr(inputs, '_runner', runner)
    d = inputs.matrix_inputs()
    assert calls[0][0] == 'run_io_matrix.py' and d.name == 'inputs' and (d / 'inputs.json').exists()
    assert not (d.parent / 'work').exists()


def test_platform_inputs_runs_the_devices_prepare(monkeypatch, tmp_path):
    """tests/devices/run_platform.py prepare, from the netboot kernel, its package, the BusyBox package and live_map."""
    monkeypatch.setenv('NATEMU_TEST_CACHE', str(tmp_path / 'c'))
    files = {n: tmp_path / n for n in ('debian-netboot-linux', 'debian-kernel-deb', 'busybox-static-deb')}
    for f in files.values(): f.write_text(f.name)
    monkeypatch.setattr(inputs.resources, 'fetch', lambda n: files[n])
    live = tmp_path / 'live'; live.mkdir(); (live / 'live_map').write_text('live_map')
    monkeypatch.setattr(inputs, 'static_program', lambda source: {'live_map': live}[source])
    calls = []
    def runner(script, *args):
        a = dict(zip(args[1::2], args[2::2])); calls.append((script, args[0], a))
        a['--out'].mkdir(); (a['--out'] / 'inputs.json').write_text('{}')
    monkeypatch.setattr(inputs, '_runner', runner)
    d = inputs.platform_inputs()
    script, command, a = calls[0]
    assert script.as_posix().endswith('tests/devices/run_platform.py') and command == 'prepare'
    assert {k: v for k, v in a.items() if k != '--out'} == {'--kernel': str(files['debian-netboot-linux']),
                                                           '--kernel-deb': str(files['debian-kernel-deb']),
                                                           '--busybox-deb': str(files['busybox-static-deb']),
                                                           '--live-map': live / 'live_map'}
    assert d.name == 'platform' and (d / 'inputs.json').exists()


def test_console_inputs_runs_the_console_prepare(monkeypatch, tmp_path):
    """tests/devices/run_console.py prepare, from the same three downloads as the platform runner's."""
    monkeypatch.setenv('NATEMU_TEST_CACHE', str(tmp_path / 'c'))
    files = {n: tmp_path / n for n in ('debian-netboot-linux', 'debian-kernel-deb', 'busybox-static-deb')}
    for f in files.values(): f.write_text(f.name)
    monkeypatch.setattr(inputs.resources, 'fetch', lambda n: files[n])
    calls = []
    def runner(script, *args):
        a = dict(zip(args[1::2], args[2::2])); calls.append((script, args[0], a))
        a['--out'].mkdir(); (a['--out'] / 'inputs.json').write_text('{}')
    monkeypatch.setattr(inputs, '_runner', runner)
    d = inputs.console_inputs()
    script, command, a = calls[0]
    assert script.as_posix().endswith('tests/devices/run_console.py') and command == 'prepare'
    assert {k: v for k, v in a.items() if k != '--out'} == {'--kernel': str(files['debian-netboot-linux']),
                                                           '--kernel-deb': str(files['debian-kernel-deb']),
                                                           '--busybox-deb': str(files['busybox-static-deb'])}
    assert d.name == 'console' and (d / 'inputs.json').exists()


def test_control_inputs_runs_the_control_prepare(monkeypatch, tmp_path):
    """tests/devices/run_control.py prepare, from the same three downloads as the platform runner's."""
    monkeypatch.setenv('NATEMU_TEST_CACHE', str(tmp_path / 'c'))
    files = {n: tmp_path / n for n in ('debian-netboot-linux', 'debian-kernel-deb', 'busybox-static-deb')}
    for f in files.values(): f.write_text(f.name)
    monkeypatch.setattr(inputs.resources, 'fetch', lambda n: files[n])
    calls = []
    def runner(script, *args):
        a = dict(zip(args[1::2], args[2::2])); calls.append((script, args[0], a))
        a['--out'].mkdir(); (a['--out'] / 'inputs.json').write_text('{}')
    monkeypatch.setattr(inputs, '_runner', runner)
    d = inputs.control_inputs()
    script, command, a = calls[0]
    assert script.as_posix().endswith('tests/devices/run_control.py') and command == 'prepare'
    assert {k: v for k, v in a.items() if k != '--out'} == {'--kernel': str(files['debian-netboot-linux']),
                                                           '--kernel-deb': str(files['debian-kernel-deb']),
                                                           '--busybox-deb': str(files['busybox-static-deb'])}
    assert d.name == 'control' and (d / 'inputs.json').exists()


def test_new_paths_are_components(monkeypatch, tmp_path):
    stub = {n: tmp_path / n for n in ('fio_prep', 'stress_ng', 'block_inputs', 'network_rootfs', 'qemu_user', 'corpus', 'fetch',
                                      'matrix_inputs', 'platform_inputs', 'console_inputs', 'control_inputs', 'display_inputs',
                                      'audio_inputs')}
    for n in ('fio_prep', 'stress_ng', 'block_inputs', 'network_rootfs', 'matrix_inputs', 'platform_inputs', 'console_inputs',
              'control_inputs', 'display_inputs', 'audio_inputs'):
        monkeypatch.setattr(inputs, n, lambda n=n: stub[n])
    monkeypatch.setattr(inputs, 'corpus', lambda g, *a: stub['corpus'])
    monkeypatch.setattr(inputs.artifacts, 'qemu_user', lambda: stub['qemu_user'])
    monkeypatch.setattr(inputs.resources, 'fetch', lambda n: stub['fetch'])
    parts = inputs.components()
    assert set(parts) == set(inputs.PATHS)
    assert parts[inputs.FIO_PREP] == stub['fio_prep'] and parts[inputs.STRESS] == stub['stress_ng']
    assert parts[inputs.MATRIX] == stub['matrix_inputs'] and parts[inputs.PLATFORM] == stub['platform_inputs']
    assert parts[inputs.CONSOLE] == stub['console_inputs'] and parts[inputs.CONTROL] == stub['control_inputs']
    assert parts[inputs.DISPLAY] == stub['display_inputs'] and parts[inputs.AUDIO] == stub['audio_inputs']


# ---------------------------------------------------------------- IO5 inputs (stubbed prepare)
def test_io5_inputs_prepares_from_the_pinned_downloads(monkeypatch, tmp_path):
    """run_io5.py prepare runs on a folder that already holds the two pinned downloads (so it downloads nothing), and
    the entry keeps what `run` reads, not the image tarball."""
    monkeypatch.setenv('NATEMU_TEST_CACHE', str(tmp_path / 'c'))
    dl = tmp_path / 'dl'; dl.mkdir()
    files = {'debian-cloud-nocloud': dl / 'debian-13-nocloud-amd64-20260914-2601.tar.xz', 'cpython-src': dl / 'Python-3.13.18.tar.xz'}
    for f in files.values(): f.write_text(f.name); f.chmod(0o444)
    monkeypatch.setattr(inputs.resources, 'fetch', lambda n: files[n])
    monkeypatch.setattr(inputs, 'e2fsprogs', lambda: (tmp_path / 'e2fs', '1.47.3'))
    calls = []
    def runner(script, *args):
        calls.append((script, args))
        d = args[list(args).index('--inputs') + 1]
        assert {p.name for p in d.iterdir()} == {f.name for f in files.values()}       # nothing left to download
        for n in ('disk.raw', 'vmlinuz', 'initrd.img', 'inputs.json'): (d / n).write_text(n)
    monkeypatch.setattr(inputs, '_runner', runner)
    d = inputs.io5_inputs()
    assert calls[0][0] == 'run_io5.py' and calls[0][1][0] == 'prepare'
    assert {p.name for p in d.iterdir()} == {'disk.raw', 'vmlinuz', 'initrd.img', 'inputs.json', 'Python-3.13.18.tar.xz'}


def test_io5_downloads_are_the_runners_pins():
    """The resources io5_inputs fetches are the files run_io5.py names and pins (prepare checks the image's sha512)."""
    import re
    from testkit import paths
    src = (paths.repo_root() / 'tests' / 'io' / 'run_io5.py').read_text()
    val = lambda name: re.search(rf"^{name} = '([^']+)'", src, re.M)[1]
    decl = resources.declarations()
    assert decl['debian-cloud-nocloud']['urls'][0].endswith('/' + val('IMAGE') + '.tar.xz')
    assert decl['cpython-src']['urls'][0].endswith('/' + val('PYTHON'))
    assert decl['cpython-src']['sha256'] == val('PYTHON_SHA')


def test_container_builds_run_natively_on_the_x86_builder(monkeypatch, tmp_path):
    """[build] builder = "ssh:host": the same pinned image under Docker there; recipe and work folder copied in, the
    work folder copied back, the temporary folder removed through the container (its files are root's)."""
    import subprocess as sp
    from types import SimpleNamespace
    monkeypatch.setenv('NATEMU_CONTAINER_BUILDER', 'ssh:u@x86')
    recipe = tmp_path / 'recipe'; recipe.mkdir(); (recipe / 'container.sh').write_text('true')
    work = tmp_path / 'work'; work.mkdir()
    seen = []; tar_envs = []
    def run(cmd, **kw):
        seen.append(cmd)
        if cmd[:1] == ['tar'] and '-cf' in cmd: tar_envs.append(kw.get('env') or {})
        if cmd[:1] == ['tar'] and '-cf' in cmd: return SimpleNamespace(returncode=0, stdout=b'TAR', stderr=b'')
        if cmd[:1] == ['tar']: return SimpleNamespace(returncode=0, stdout=b'', stderr=b'')
        last = cmd[-1]
        if last.startswith('mktemp'): return SimpleNamespace(returncode=0, stdout='/home/u/.natemu-build-1\n', stderr='')
        if last.startswith('tar -C /home/u/.natemu-build-1/work '): return SimpleNamespace(returncode=0, stdout=b'BACK', stderr=b'')
        return SimpleNamespace(returncode=0, stdout='' if kw.get('text') else b'', stderr='' if kw.get('text') else b'')
    monkeypatch.setattr(inputs.subprocess, 'run', run)
    monkeypatch.setattr(inputs.artifacts, '_run', lambda cmd, **kw: run(cmd, text=True, **kw))
    inputs._in_container('t', recipe, work)
    remote = [c[-1] for c in seen if c[:1] == ['ssh']]
    assert any('--cpus $(n=$(nproc); echo $((n < 8 ? n : 8)))' in r for r in remote)      # fits the machine, 8 at most
    assert any(r.startswith(inputs._slot_wait() + 'docker run --rm') and inputs.artifacts.BENCH_BUILDER in r and
               '-v /home/u/.natemu-build-1/recipe:/recipe:ro' in r and 'bash /recipe/container.sh' in r for r in remote)
    assert 'flock -n 9' in inputs._slot_wait() and 'nproc' in inputs.BUILD_SLOTS   # one slot per 4 CPUs there
    assert any("tar -C /home/u/.natemu-build-1/work --exclude='._*' -cf -" in r for r in remote)  # the work folder back
    # no AppleDouble ._NAME files either way: the Mac's tar runs with COPYFILE_DISABLE, the builder's excludes them
    assert tar_envs and all(e.get('COPYFILE_DISABLE') == '1' for e in tar_envs)
    assert ['tar', '-C', str(work), '-xf', '-'] in seen
    assert remote[-1].startswith('docker run --rm -v /home/u/.natemu-build-1:/x') and 'rm -rf' in remote[-1]


def test_builder_comes_from_the_machine_config_and_keys_the_entry(monkeypatch, tmp_path):
    monkeypatch.delenv('NATEMU_CONTAINER_BUILDER', raising=False)
    monkeypatch.setenv('NATEMU_TEST_CACHE', str(tmp_path / 'cache'))
    monkeypatch.setattr(inputs.artifacts.paths, 'repo_root', lambda: tmp_path / 'wt')
    (tmp_path / 'cache').mkdir()
    assert inputs.artifacts.container_builder() == 'local'
    local = inputs.artifacts.build_env()
    (tmp_path / 'cache' / 'config.toml').write_text('[build]\nbuilder = "ssh:u@x86"\n')
    assert inputs.artifacts.container_builder() == 'ssh:u@x86'
    assert inputs.artifacts.build_env() != local and inputs.artifacts.build_env() == inputs.artifacts.BENCH_BUILDER + ' native'
    (tmp_path / 'wt' / '.natemu').mkdir(parents=True)
    (tmp_path / 'wt' / '.natemu' / 'config.toml').write_text('[build]\nbuilder = "local"\n')   # the worktree wins
    assert inputs.artifacts.container_builder() == 'local'





def _facts(kernel='7.0.0-43-generic', model='AMD Ryzen 7 8845HS w/ Radeon 780M Graphics', machine_id='0123abcd', vendor='AuthenticAMD'):
    return f'kernel: {kernel}\nmachine-id: {machine_id}\nvendor_id\t: {vendor}\nmodel name\t: {model}\n'


def test_native_builders_are_keyed_by_platform_not_host_and_provenance_records_the_host(monkeypatch, tmp_path):
    """A container-built input is keyed by its inputs: the image and the platform. Two x86 machines with another
    address, CPU and kernel give the same key, so moving the builder keeps the cache; this Mac (Rosetta) gives another.
    Provenance records the facts: address, machine-id (when there is one), kernel and CPU, read once per process."""
    from types import SimpleNamespace
    a = inputs.artifacts
    monkeypatch.setattr(a, '_builder_facts_read', {})
    hosts = {'u@a': _facts(), 'u@b': _facts(kernel='7.0.0-44-generic', model='Intel(R) Xeon(R) w5-2455X', machine_id='4567',
                       vendor='GenuineIntel'),
             'u@noid': _facts(machine_id='')}
    calls = []
    def run(cmd, **kw):
        calls.append(cmd[-2])
        return SimpleNamespace(stdout=hosts[cmd[-2]])
    monkeypatch.setattr(a, '_run', run)
    def key(b):
        monkeypatch.setenv('NATEMU_CONTAINER_BUILDER', b)
        return a.build_env()
    k = key('ssh:u@a')
    assert k == key('ssh:u@b') == a.BENCH_BUILDER + ' native' and not calls        # the key never reads the host
    assert key('local') == a.BENCH_BUILDER != k
    def described(b):
        monkeypatch.setenv('NATEMU_CONTAINER_BUILDER', b)
        return a.build_env_described()
    assert described('ssh:u@b') == (a.BENCH_BUILDER + ' under Docker on u@b (native): machine-id 4567, '
                                    'kernel 7.0.0-44-generic, CPU GenuineIntel Intel(R) Xeon(R) w5-2455X')
    assert described('ssh:u@noid').endswith('(native): kernel 7.0.0-43-generic, CPU AuthenticAMD AMD Ryzen 7 8845HS w/ Radeon 780M Graphics')
    described('ssh:u@b'); assert calls.count('u@b') == 1                           # once per process
    assert described('local').startswith('local: ')
    monkeypatch.setattr(a, '_run', lambda cmd, **kw: SimpleNamespace(stdout='kernel: 7.0\n'))
    with pytest.raises(a.BuildFailure): a._builder_facts('u@odd')                  # not facts: refused


def test_a_run_uses_the_inputs_it_prepared_even_if_the_builder_changes(monkeypatch, tmp_path):
    """The torture part of the first campaign run rebuilt its image at run time: the machine's [build] builder changed
    while the run went on, so the worker's key differed from the one prepared. In a run, derived inputs are pinned."""
    from testkit import resources
    monkeypatch.setenv('NATEMU_TEST_CACHE', str(tmp_path / 'c'))
    monkeypatch.setenv('TESTKIT_RUN_DIR', str(tmp_path / 'run'))
    monkeypatch.setenv('TESTKIT_ARTIFACTS', '{}')
    built = []
    def recipe(out, inputs): built.append(inputs[1]); (out / 'f').write_text(inputs[1])
    a = resources.derived('thing', recipe, ['x', 'builder-1'])
    b = resources.derived('thing', recipe, ['x', 'builder-2'])        # the config changed mid-run
    assert a == b and built == ['builder-1']


def test_kms_pattern_builds_in_the_container_on_the_stress_ng_pins(monkeypatch, tmp_path):
    """kms_pattern(): the container's /recipe holds exactly kms_pattern.c, its script and the stress-ng recipe's
    sysroot pins; the entry is the static x86-64 binary, its build log and provenance; a dynamic binary is refused."""
    monkeypatch.setenv('NATEMU_TEST_CACHE', str(tmp_path / 'c'))
    monkeypatch.setattr(inputs.artifacts, 'build_env', lambda: 'env')
    monkeypatch.setattr(inputs.artifacts, 'build_env_described', lambda: {'builder': 'test'})
    seen = []
    def fake(name, recipe, work, script='container.sh', pins_to=None, **kw):
        seen.append((name, sorted(p.name for p in recipe.iterdir()), script, pins_to))
        elf = bytearray(b'\x7fELF\x02\x01' + bytes(58)); struct.pack_into('<H', elf, 18, 62)
        struct.pack_into('<Q', elf, 32, 64); struct.pack_into('<HH', elf, 54, 56, 1)
        elf += struct.pack('<I', kind[0]) + bytes(52)
        (work / 'kms_pattern').write_bytes(bytes(elf)); (work / 'build.log').write_text('ok')
    kind = [1]                                  # PT_LOAD only: static
    monkeypatch.setattr(inputs, '_in_container', fake)
    d = inputs.kms_pattern()
    assert seen == [('kms-pattern', ['debs.sha256', 'kms_pattern.c', 'kms_pattern.sh', 'packages.txt'], 'kms_pattern.sh',
                     inputs._tools() / 'io' / 'stress-ng')]
    assert sorted(p.name for p in d.iterdir()) == ['build.log', 'kms_pattern', 'provenance.json']
    monkeypatch.setenv('NATEMU_TEST_CACHE', str(tmp_path / 'c2'))
    kind[0] = 3                                 # PT_INTERP: dynamic
    with pytest.raises(inputs.BuildFailure, match='not fully static'):
        inputs.kms_pattern()


def test_display_inputs_runs_the_display_prepare(monkeypatch, tmp_path):
    """tests/devices/run_display.py prepare, from kms_pattern() and the platform runner's three downloads; the input
    root holds it at devices-display/display."""
    monkeypatch.setenv('NATEMU_TEST_CACHE', str(tmp_path / 'c'))
    files = {n: tmp_path / n for n in ('debian-netboot-linux', 'debian-kernel-deb', 'busybox-static-deb')}
    for f in files.values(): f.write_text(f.name)
    (tmp_path / 'kms').mkdir(); (tmp_path / 'kms' / 'kms_pattern').write_text('elf')
    monkeypatch.setattr(inputs.resources, 'fetch', lambda n: files[n])
    monkeypatch.setattr(inputs, 'kms_pattern', lambda: tmp_path / 'kms')
    calls = []
    def runner(script, *args):
        a = dict(zip(args[1::2], args[2::2])); calls.append((script, args[0], a))
        a['--out'].mkdir(); (a['--out'] / 'inputs.json').write_text('{}')
    monkeypatch.setattr(inputs, '_runner', runner)
    d = inputs.display_inputs()
    script, command, a = calls[0]
    assert script.as_posix().endswith('tests/devices/run_display.py') and command == 'prepare'
    assert {k: v for k, v in a.items() if k != '--out'} == {'--kernel': str(files['debian-netboot-linux']),
                                                           '--kernel-deb': str(files['debian-kernel-deb']),
                                                           '--busybox-deb': str(files['busybox-static-deb']),
                                                           '--kms-pattern': tmp_path / 'kms' / 'kms_pattern'}
    assert d.name == 'display' and (d / 'inputs.json').exists()
    assert inputs.DISPLAY == 'devices-display/display' and inputs.DISPLAY in inputs.PATHS


def test_pcm_tone_builds_like_kms_pattern(monkeypatch, tmp_path):
    """static_program('pcm_tone'): the same recipe as kms_pattern, its /recipe holding pcm_tone.c instead; the entry is
    named after the source."""
    monkeypatch.setenv('NATEMU_TEST_CACHE', str(tmp_path / 'c'))
    monkeypatch.setattr(inputs.artifacts, 'build_env', lambda: 'env')
    monkeypatch.setattr(inputs.artifacts, 'build_env_described', lambda: {'builder': 'test'})
    seen = []
    def fake(name, recipe, work, script='container.sh', pins_to=None, **kw):
        seen.append((name, sorted(p.name for p in recipe.iterdir()), script))
        (work / 'pcm_tone').write_bytes(_static_elf()); (work / 'build.log').write_text('ok')
    monkeypatch.setattr(inputs, '_in_container', fake)
    d = inputs.static_program('pcm_tone')
    assert seen == [('pcm-tone', ['debs.sha256', 'kms_pattern.sh', 'packages.txt', 'pcm_tone.c'], 'kms_pattern.sh')]
    assert sorted(p.name for p in d.iterdir()) == ['build.log', 'pcm_tone', 'provenance.json']


def test_audio_inputs_runs_the_audio_prepare(monkeypatch, tmp_path):
    """tests/devices/run_audio.py prepare, from pcm_tone and the platform runner's three downloads; the input root holds
    it at devices-audio/audio."""
    monkeypatch.setenv('NATEMU_TEST_CACHE', str(tmp_path / 'c'))
    files = {n: tmp_path / n for n in ('debian-netboot-linux', 'debian-kernel-deb', 'busybox-static-deb')}
    for f in files.values(): f.write_text(f.name)
    (tmp_path / 'tone').mkdir(); (tmp_path / 'tone' / 'pcm_tone').write_text('elf')
    monkeypatch.setattr(inputs.resources, 'fetch', lambda n: files[n])
    monkeypatch.setattr(inputs, 'static_program', lambda source: tmp_path / 'tone')
    calls = []
    def runner(script, *args):
        a = dict(zip(args[1::2], args[2::2])); calls.append((script, args[0], a))
        a['--out'].mkdir(); (a['--out'] / 'inputs.json').write_text('{}')
    monkeypatch.setattr(inputs, '_runner', runner)
    d = inputs.audio_inputs()
    script, command, a = calls[0]
    assert script.as_posix().endswith('tests/devices/run_audio.py') and command == 'prepare'
    assert {k: v for k, v in a.items() if k != '--out'} == {'--kernel': str(files['debian-netboot-linux']),
                                                           '--kernel-deb': str(files['debian-kernel-deb']),
                                                           '--busybox-deb': str(files['busybox-static-deb']),
                                                           '--pcm-tone': tmp_path / 'tone' / 'pcm_tone'}
    assert d.name == 'audio' and (d / 'inputs.json').exists()
    assert inputs.AUDIO == 'devices-audio/audio' and inputs.AUDIO in inputs.PATHS


def test_glmark2_inputs_record_the_userland_and_refuse_an_unpadded_one(monkeypatch, tmp_path):
    """tools/bench/glmark2 in the amd64 builder: userland.cpio.zst (a multiple of 4 bytes, so a cpio can follow it),
    packages.txt, and provenance.json recording the archive's hash, never requiring one."""
    monkeypatch.setenv('NATEMU_TEST_CACHE', str(tmp_path / 'c'))
    seen = []
    def fake(name, recipe, work, **kw):
        seen.append((name, recipe)); (work / 'userland.cpio.zst').write_bytes(b'zstd'); (work / 'packages.txt').write_text('glmark2-x11 1\n')
    monkeypatch.setattr(inputs, '_in_container', fake)
    d = inputs.glmark2_inputs()
    prov = json.loads((d / 'provenance.json').read_text())
    assert prov['userland_sha256'] == hashlib.sha256(b'zstd').hexdigest()
    assert seen[0][0] == 'glmark2' and seen[0][1].as_posix().endswith('tools/bench/glmark2')
    assert prov['recipe_sha256'] == inputs.recipe_sha256(seen[0][1]) and inputs.artifacts.BENCH_BUILDER in prov['builder']
    monkeypatch.setenv('NATEMU_TEST_CACHE', str(tmp_path / 'c2'))
    monkeypatch.setattr(inputs, '_in_container', lambda name, recipe, work, **kw: (work / 'userland.cpio.zst').write_bytes(b'odd'))
    with pytest.raises(BuildFailure, match='4-byte-padded'):
        inputs.glmark2_inputs()
