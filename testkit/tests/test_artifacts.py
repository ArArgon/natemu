import pathlib
import subprocess

import pytest

from testkit import artifacts, paths


def test_source_key_changes_with_uncommitted_edit(tmp_path, monkeypatch):
    g = lambda *a: subprocess.run(['git', '-C', str(tmp_path), *a], check=True, capture_output=True)
    g('init', '-q'); (tmp_path / 'src').mkdir(); (tmp_path / 'src' / 'a.rs').write_text('fn a() {}\n')
    g('add', '.'); g('-c', 'user.email=t@t', '-c', 'user.name=t', 'commit', '-qm', 'x')
    monkeypatch.setattr(paths, 'repo_root', lambda: tmp_path)
    k0 = artifacts.source_key(['src'])
    assert artifacts.source_key(['src']) == k0
    (tmp_path / 'src' / 'a.rs').write_text('fn a() { 1; }\n')
    k1 = artifacts.source_key(['src'])
    assert k1 != k0
    (tmp_path / 'src' / 'new.rs').write_text('')
    assert artifacts.source_key(['src']) not in (k0, k1)
    assert artifacts.source_key(['other']) != k0


@pytest.mark.slow
def test_natemu_layout():
    n = artifacts.natemu()
    for p in (n.host, n.stub, n.runtime):
        assert p.is_file(), p
    for p in (n.host, n.stub):
        assert subprocess.run(['codesign', '-d', p], capture_output=True).returncode == 0


@pytest.mark.slow
def test_qemu_user_pinned():
    assert artifacts.qemu_user().name == 'qemu-x86_64-static'


@pytest.mark.slow
def test_nextest_runs():
    out = subprocess.run([artifacts.nextest(), 'nextest', '--version'], capture_output=True, text=True)
    assert out.returncode == 0 and '0.9.150' in out.stdout


@pytest.mark.slow
def test_qemu_system_pinned():
    b = artifacts.qemu_system()
    out = subprocess.run([b / 'qemu-system-x86_64', '--version'], capture_output=True, text=True)
    assert out.returncode == 0 and 'version 11.1.2' in out.stdout, out.stdout
    assert (b / 'qemu-img').is_file()
    share = b.parent / 'share' / 'qemu'
    assert (share / 'bios-256k.bin').is_file()
    # QEMU looks for its firmware there even though the entry was moved into place after `make install` (relocatable)
    dirs = subprocess.run([b / 'qemu-system-x86_64', '-L', 'help'], capture_output=True, text=True).stdout
    assert share.resolve() in {pathlib.Path(l.strip()).resolve() for l in dirs.splitlines() if l.strip()}, dirs


def _repo_with_same_tree_twice(tmp_path):
    """A repository with three commits: A, B (no change: the same tree as A) and C (a changed file)."""
    g = lambda *a: subprocess.run(['git', '-C', str(tmp_path), '-c', 'user.email=t@t', '-c', 'user.name=t', *a],
                                  check=True, capture_output=True, text=True).stdout.strip()
    g('init', '-q'); (tmp_path / 'crates').mkdir(); (tmp_path / 'crates' / 'a.rs').write_text('fn a() {}\n')
    g('add', '.'); g('commit', '-qm', 'A'); a = g('rev-parse', 'HEAD')
    g('commit', '-q', '--allow-empty', '-m', 'B'); b = g('rev-parse', 'HEAD')
    (tmp_path / 'crates' / 'a.rs').write_text('fn a() { 1; }\n'); g('commit', '-qam', 'C'); c = g('rev-parse', 'HEAD')
    return a, b, c


def test_natemu_at_keys_by_tree(tmp_path, monkeypatch):
    """Two revisions with the same tree are one baseline build; a changed tree is another (build steps stubbed)."""
    repo = tmp_path / 'repo'; repo.mkdir()
    a, b, c = _repo_with_same_tree_twice(repo)
    monkeypatch.setattr(paths, 'repo_root', lambda: repo)
    monkeypatch.delenv('TESTKIT_ARTIFACTS', raising=False)
    keys = []
    def get_or_build(kind, k, build, **kw):
        keys.append((kind, k)); return tmp_path / 'entry' / k
    monkeypatch.setattr(artifacts.cache, 'get_or_build', get_or_build)
    monkeypatch.setattr(artifacts, 'pin_for_run', lambda *a: None)
    na, nb, nc = artifacts.natemu_at(a), artifacts.natemu_at(b[:8]), artifacts.natemu_at(c)
    assert keys[0] == keys[1] and keys[0][0] == 'natemu-at'
    assert keys[2] != keys[0]
    assert na == nb and isinstance(na, artifacts.Natemu) and na.stub == na.entry / 'release/natemu'
    assert nc.key != na.key


def test_natemu_at_builds_from_the_archive(tmp_path, monkeypatch):
    """The build runs cargo in a scratch folder holding `git archive REV` (never the worktree), installs the binaries
    in the target-folder layout, signs the two host binaries and removes the scratch folder."""
    repo = tmp_path / 'repo'; repo.mkdir()
    a, b, c = _repo_with_same_tree_twice(repo)
    (repo / 'crates' / 'a.rs').write_text('uncommitted\n')
    monkeypatch.setattr(paths, 'repo_root', lambda: repo)
    monkeypatch.setattr(paths, 'cache_root', lambda: tmp_path / 'cache')
    monkeypatch.delenv('TESTKIT_ARTIFACTS', raising=False)
    calls = []
    def run(cmd, **kw):
        cmd = [str(x) for x in cmd]; calls.append((cmd, kw.get('cwd')))
        if cmd[0] == 'cargo':
            assert pathlib.Path(kw['cwd'], 'crates/a.rs').read_text() == 'fn a() {}\n'      # A's content, not the worktree's
            t = pathlib.Path(kw['env']['CARGO_TARGET_DIR'])
            for rel in artifacts.NATEMU_BINARIES:
                (t / rel).parent.mkdir(parents=True, exist_ok=True); (t / rel).write_text(rel)
    monkeypatch.setattr(artifacts, '_run', run)
    n = artifacts.natemu_at(a)
    assert n.stub.read_text() == 'release/natemu' and n.runtime.is_file() and n.host.is_file()
    cargo = [c for c in calls if c[0][0] == 'cargo']
    assert cargo and all(pathlib.Path(cwd) != repo for _, cwd in cargo)
    signed = [c[0][-1] for c in calls if c[0][0] == 'codesign']
    assert sorted(pathlib.Path(s).name for s in signed) == ['natemu', 'natemu-host']
    assert not any((tmp_path / 'cache' / 'build-tmp').glob('natemu-at-*'))
    assert artifacts.natemu_at(b) == n            # pinned for the run: the same build without rebuilding


def test_runtime_at_builds_the_profiling_resident_of_the_revision(tmp_path, monkeypatch):
    """runtime_at: the `perf` or `perf,profile` resident from `git archive REV` (never the worktree), keyed by the tree and
    the features (the same tree is one build, another kind another), the scratch folder removed."""
    repo = tmp_path / 'repo'; repo.mkdir()
    a, b, c = _repo_with_same_tree_twice(repo)
    (repo / 'crates' / 'a.rs').write_text('uncommitted\n')
    monkeypatch.setattr(paths, 'repo_root', lambda: repo)
    monkeypatch.setattr(paths, 'cache_root', lambda: tmp_path / 'cache')
    monkeypatch.delenv('TESTKIT_ARTIFACTS', raising=False)
    monkeypatch.setattr(artifacts, 'pin_for_run', lambda *x: None)
    calls, built = [], {}
    def run(cmd, **kw):
        cmd = [str(x) for x in cmd]; calls.append(cmd)
        if 'build' in cmd:
            assert pathlib.Path(kw['cwd'], 'crates/a.rs').read_text() != 'uncommitted\n'      # the commit's, not the worktree's
            t = pathlib.Path(kw['env']['CARGO_TARGET_DIR']) / 'aarch64-unknown-none/release/natemu-runtime'
            t.parent.mkdir(parents=True, exist_ok=True); t.write_text(cmd[cmd.index('--features') + 1])
    def get_or_build(kind, k, build, **kw):
        if (kind, k) not in built:
            out = tmp_path / 'entry' / k; out.mkdir(parents=True); build(out); built[(kind, k)] = out
        return built[(kind, k)]
    monkeypatch.setattr(artifacts, '_run', run)
    monkeypatch.setattr(artifacts.cache, 'get_or_build', get_or_build)
    perf_a, perf_b = artifacts.runtime_at(a, 'perf-runtime'), artifacts.runtime_at(b, 'perf-runtime')
    prof = artifacts.runtime_at(a, 'profile-runtime')
    assert perf_a == perf_b and perf_a.read_text() == 'perf' and prof.read_text() == 'perf,profile' and prof != perf_a
    assert artifacts.runtime_at(c, 'perf-runtime') != perf_a
    assert len([c for c in calls if 'build' in c]) == 3
    assert not any((tmp_path / 'cache' / 'build-tmp').glob('*-at-*'))
    with pytest.raises(artifacts.BuildFailure, match='no such revision'):
        artifacts.runtime_at('0' * 40, 'perf-runtime')


SECRET = 's3cr3t-token-value'


def test_a_missing_build_tool_is_a_build_failure_without_the_environment(tmp_path):
    """Review: an OSError (tool missing) or a timeout escaped _run(cmd, env=...) and preparation as a pytest
    INTERNALERROR, whose traceback lists each frame's arguments: the environment, tokens included."""
    from testkit.prepare import BuildFailure
    env = dict(__import__('os').environ, TESTKIT_SECRET=SECRET)
    with pytest.raises(BuildFailure) as e:
        artifacts._run([str(tmp_path / 'no-such-tool'), 'build'], env=env)
    assert 'no-such-tool' in str(e.value) and SECRET not in str(e.value)
    assert e.value.__suppress_context__ and e.value.__cause__ is None
    with pytest.raises(BuildFailure) as e:
        artifacts._run(['sleep', '5'], env=env, timeout=0.2)
    assert 'sleep' in str(e.value) and 'timed out' in str(e.value) and SECRET not in str(e.value)


def test_preparation_turns_any_error_into_a_build_failure(monkeypatch, tmp_path):
    import os, subprocess
    from types import SimpleNamespace
    from testkit import prepare
    from testkit.harness import Requirement
    monkeypatch.setenv('NATEMU_TEST_CACHE', str(tmp_path / 'cache'))

    class H:
        def requirements(self, fam, suite, variant): return [Requirement('artifact', 'x')]
        def resolve(self, req):
            subprocess.run(['true'], env=dict(os.environ, TESTKIT_SECRET=SECRET), check=True, cwd=tmp_path / 'missing')
    item = SimpleNamespace(harness=H(), fam=None, suite=SimpleNamespace(uses=(), extra={}), case='c', variant=None, nodeid='n')
    config = SimpleNamespace(pluginmanager=SimpleNamespace(get_plugin=lambda n: None), rootpath=tmp_path)
    monkeypatch.setattr('testkit.runloop.run_dir', lambda c: tmp_path / 'run')
    failed = prepare.prepare([item], SimpleNamespace(), config)
    cat, why = failed['n']
    assert cat == 'build-failure' and 'FileNotFoundError' in why and SECRET not in why, why


def test_a_harness_error_is_reported_without_frame_arguments(pytester):
    """A harness exception raised under a frame that holds the environment (subprocess.run(..., env=...)) is reported
    without each frame's arguments, so the environment stays out of the report and the JUnit file. (The secret comes
    first: a frame argument's repr is cut in the middle.)"""
    d = pytester.path / 'tests' / 'leak'; d.mkdir(parents=True)
    (d / 'family.toml').write_text('[family]\nname = "leak"\n[[suite]]\nname = "s"\nkind = "judged"\n'
                                   'harness = "harness.py:H"\n')
    (d / 'harness.py').write_text(
        'import os, subprocess\n'
        'class H:\n'
        '    def cases(self, fam, suite): return ["c"]\n'
        '    def run(self, batch, config):\n'
        f'        subprocess.run(["/no/such/tool"], env={{"TESTKIT_SECRET": "{SECRET[:4]}" + "{SECRET[4:]}", **os.environ}})\n')
    r = pytester.runpytest_subprocess('-p', 'testkit.plugin', '--testkit-inprocess', f'--junitxml={pytester.path / "j.xml"}',
                                      'tests')
    out = r.stdout.str() + r.stderr.str()
    assert r.ret == 1 and 'FileNotFoundError' in out, out
    assert SECRET not in out and SECRET not in (pytester.path / 'j.xml').read_text()



def test_a_renderer_is_built_again_exactly_when_something_it_is_made_from_changed(tmp_path, monkeypatch):
    """tools/workspace builds a workspace's renderer again when this key changes."""
    files = {'tools/renderer/build.sh': 'a', 'tools/renderer/requirements.lock': 'a', 'tools/renderer/opencl/container.sh': 'a',
             'crates/host/src/display/renderer.pins': 'mesa a\n', 'README.md': 'a',
             '.gitmodules': '[submodule "third_party/mesa"]\n\tpath = third_party/mesa\n\turl = https://example.org/mesa\n',
             'tests/resources.toml': '[resource.moltenvk]\nurls = ["https://example.org/v1/a.tar"]\nsha256 = "a"\n'}
    for f, text in files.items(): (tmp_path / f).parent.mkdir(parents=True, exist_ok=True); (tmp_path / f).write_text(text)
    g = lambda *a: subprocess.run(['git', '-C', str(tmp_path), *a], check=True, capture_output=True)

    def mesa(commit):
        g('update-index', '--add', '--cacheinfo', f'160000,{commit * 40},third_party/mesa')
        g('-c', 'user.email=t@t', '-c', 'user.name=t', 'commit', '-qm', 'x')
    g('init', '-q'); g('add', '.'); mesa('1')
    monkeypatch.setattr(paths, 'repo_root', lambda: tmp_path)
    monkeypatch.delenv('NATEMU_CONTAINER_BUILDER', raising=False)
    said, run = {'cc': 'clang 1\nTarget: t', 'clang': 'clang 1', '--show-sdk-version': '26.0', '--show-sdk-build-version': 'A1'}, artifacts._run
    tool = lambda cmd: said.get(cmd[0]) or said.get(cmd[-1])
    monkeypatch.setattr(artifacts, '_run', lambda cmd, **kw: subprocess.CompletedProcess(cmd, 0, t, '') if (t := tool(cmd)) else run(cmd, **kw))
    BOTH, NEW = {'renderer', 'renderer-moltenvk'}, {'renderer'}
    keys = lambda: {k: artifacts.renderer_key(k) for k in BOTH}
    before = keys()
    assert len(set(before.values())) == 2

    def rebuilt():
        nonlocal before
        old, before = before, keys()
        assert keys() == before
        return {k for k in BOTH if old[k] != before[k]}
    for f, kinds in {'tools/renderer/build.sh': BOTH, 'tools/renderer/requirements.lock': BOTH, 'crates/host/src/display/renderer.pins': BOTH,
                     'tools/renderer/opencl/container.sh': NEW, 'README.md': set()}.items():
        (tmp_path / f).write_text('b\n')
        assert rebuilt() == kinds, f
    (tmp_path / 'tests/resources.toml').write_text(files['tests/resources.toml'].replace('"a"', '"b"'))
    assert rebuilt() == BOTH, "MoltenVK's release"
    mesa('2')
    assert rebuilt() == NEW, "Mesa's commit"
    for name, value in (('cc', 'clang 2\nTarget: t'), ('clang', 'clang 2'), ('--show-sdk-version', '26.1'), ('--show-sdk-build-version', 'A2')):
        said[name] = value
        assert rebuilt() == BOTH, name
    said['cc'] = 'clang 2\nTarget: another macOS'
    assert rebuilt() == set(), 'only the compiler\'s own version counts'


def test_each_part_for_direct3d_is_built_again_exactly_when_something_it_is_made_from_changed(tmp_path, monkeypatch):
    """tools/workspace builds DXMT, D3DMetal's part and the driver disc again when their keys change."""
    DXMT, METAL, DRIVER = 'dxmt', 'd3dmetal', 'driver'
    files = {'tools/renderer/dxmt.sh': {DXMT}, 'tools/renderer/d3dmetal.sh': {METAL}, 'tools/renderer/common.sh': {DXMT, METAL},
             'tools/renderer/requirements.lock': {DXMT, METAL}, 'tools/renderer/build.sh': {METAL}, 'tools/windows-driver/pins.toml': {DRIVER},
             'tools/windows-driver/include/new.h': {DRIVER}}
    pins = {'tools/renderer/neptune.pins': {'dxmt': {DXMT}, 'd3dmetal-native': {METAL}},
            'crates/host/src/display/renderer.pins': {'virglrenderer': {METAL}, 'libepoxy': {METAL}, 'mesa': set()}}
    for f in files: (tmp_path / f).parent.mkdir(parents=True, exist_ok=True); (tmp_path / f).write_text('a\nrevision = 1   # x\n')
    for f, names in pins.items(): (tmp_path / f).parent.mkdir(parents=True, exist_ok=True); (tmp_path / f).write_text(''.join(f'{n} a\n' for n in names))
    g = lambda *a: subprocess.run(['git', '-C', str(tmp_path), *a], check=True, capture_output=True)
    g('init', '-q'); g('add', '.'); g('-c', 'user.email=t@t', '-c', 'user.name=t', 'commit', '-qm', 'x')
    monkeypatch.setattr(paths, 'repo_root', lambda: tmp_path)
    toolkit, brew = tmp_path / 'toolkit', {'llvm@15': '1', 'llvm': '1', 'lld': '1'}
    (toolkit / 'Resources').mkdir(parents=True); (toolkit / 'Resources/Info.plist').write_text('3.0')
    monkeypatch.setattr(artifacts, 'homebrew_version', lambda f, program='': brew[f])
    said, run = {'cc': 'clang 1', 'clang': 'clang 1', '--show-sdk-version': '26.0', '--show-sdk-build-version': 'A1'}, artifacts._run
    tool = lambda cmd: said.get(cmd[0]) or said.get(cmd[-1])
    monkeypatch.setattr(artifacts, '_run', lambda cmd, **kw: subprocess.CompletedProcess(cmd, 0, t, '') if (t := tool(cmd)) else run(cmd, **kw))
    keys = lambda: {p: artifacts.windows_3d_key(p, toolkit) for p in (DXMT, METAL, DRIVER)}
    before = keys()

    def rebuilt():
        nonlocal before
        old, before = before, keys()
        return {p for p in old if old[p] != before[p]}
    assert rebuilt() == set()
    for f, parts in files.items():
        (tmp_path / f).write_text('b\nrevision = 1   # x\n')
        assert rebuilt() == parts, f
    (tmp_path / 'tools/windows-driver/pins.toml').write_text('b\nrevision = 2   # x\n')
    assert rebuilt() == {DRIVER} and before[DRIVER].endswith(' revision=2')
    for f, names in pins.items():
        for n, parts in names.items():
            (tmp_path / f).write_text((tmp_path / f).read_text().replace(f'{n} a', f'{n} b'))
            assert rebuilt() == parts, n
    for name, value in (('cc', 'clang 2'), ('--show-sdk-build-version', 'A2')):
        said[name] = value
        assert rebuilt() == {DXMT, METAL}, name
    (toolkit / 'Resources/Info.plist').write_text('3.1')
    assert rebuilt() == {METAL}, "Apple's toolkit"
    for f, part in (('llvm@15', DXMT), ('llvm', DRIVER), ('lld', DRIVER)):
        brew[f] = '2'
        assert rebuilt() == {part} and f'{f}=2' in before[part].split(), f
