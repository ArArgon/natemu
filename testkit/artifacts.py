"""Built and fetched tools the harnesses need, each a cache entry keyed by what it is built from (spec R8.3): natemu's
binaries (signed), the fexc compiler at the FEX pin, cargo-nextest and the QEMU reference binary."""
import contextlib
import dataclasses
import hashlib
import os
import pathlib
import shutil
import subprocess
import sys

from testkit import cache, paths, resources
from testkit.prepare import BuildFailure

CARGO = ['cargo', '+1.97.0', 'build', '--offline', '--locked', '--release']
NATEMU_SOURCES = ['crates', 'Cargo.toml', 'Cargo.lock', 'rust-toolchain.toml', '.cargo']


def _git(*a, check=True) -> str:
    return subprocess.run(['git', '-C', str(paths.repo_root()), *a], capture_output=True, text=True, check=check).stdout


def source_key(rel_paths: list[str], *extra: str) -> str:
    """Identity of the worktree's sources under `rel_paths`: the index's blob hashes plus the bytes of every file that
    differs from HEAD or is untracked there, so uncommitted edits make a new key."""
    root = paths.repo_root()
    parts = [_git('ls-files', '-s', '--', *rel_paths)]
    changed = set(_git('diff', '--name-only', 'HEAD', '--', *rel_paths).split()) | \
        set(_git('ls-files', '--others', '--exclude-standard', '--', *rel_paths).split())
    for f in sorted(changed):
        p = root / f
        parts.append(f)
        parts.append(p.read_bytes() if p.is_file() else b'<deleted>')
    return cache.key(*parts, *extra)


@dataclasses.dataclass(frozen=True)
class Natemu:
    entry: pathlib.Path
    key: str

    @property
    def host(self): return self.entry / 'release/natemu-host'

    @property
    def stub(self): return self.entry / 'release/natemu'

    @property
    def runtime(self): return self.entry / 'aarch64-unknown-none/release/natemu-runtime'


def _run(cmd, **kw):
    """A build step. A tool that cannot be started, a timeout and a failure are all BuildFailures naming the command,
    raised `from None`: the OSError's or TimeoutExpired's traceback would list subprocess's arguments, the environment
    (tokens) among them."""
    try:
        r = subprocess.run(cmd, capture_output=True, text=True, **kw)
    except OSError as e:
        raise BuildFailure(' '.join(map(str, cmd[:6])), f'could not start: {e.strerror or e}') from None
    except subprocess.TimeoutExpired as e:
        raise BuildFailure(' '.join(map(str, cmd[:6])), f'timed out after {e.timeout:g} s') from None
    if r.returncode != 0:
        raise BuildFailure(' '.join(map(str, cmd[:6])), (r.stderr or r.stdout)[-1500:])
    return r


def _pinned(name: str):
    """What preparation resolved for this run (TESTKIT_ARTIFACTS), so every worker of a run uses the same binaries even
    if the worktree changes while it runs."""
    import json
    return json.loads(os.environ.get('TESTKIT_ARTIFACTS', '{}')).get(name)


def pin_for_run(name: str, value) -> None:
    import json
    d = json.loads(os.environ.get('TESTKIT_ARTIFACTS', '{}'))
    d[name] = value
    os.environ['TESTKIT_ARTIFACTS'] = json.dumps(d)


NATEMU_BINARIES = ('release/natemu-host', 'release/natemu', 'aarch64-unknown-none/release/natemu-runtime')


def _cargo_build(src: pathlib.Path, target: pathlib.Path) -> None:
    """The release host, the stub and the resident of the sources in `src`, into the cargo target folder `target`."""
    env = dict(os.environ, CARGO_TARGET_DIR=str(target))
    _run(['cargo', '+1.97.0', 'fetch', '--locked'], cwd=src, env=env)      # a new machine, or new dependencies (R1.3)
    _run(CARGO + ['-p', 'natemu-host'], cwd=src, env=env)
    _run(CARGO + ['-p', 'natemu-cli', '--bin', 'natemu'], cwd=src, env=env)
    _run(CARGO + ['-p', 'natemu-runtime', '--target', 'aarch64-unknown-none'], cwd=src, env=env)


def _install(src: pathlib.Path, target: pathlib.Path, out: pathlib.Path) -> None:
    """The three binaries cloned from `target` into `out`, laid out like a target folder; the host's two signed with the
    entitlements of the sources they were built from."""
    for rel in NATEMU_BINARIES:
        (out / rel).parent.mkdir(parents=True, exist_ok=True)
        cache.clone(target / rel, out / rel)
    for rel in ('release/natemu-host', 'release/natemu'):
        _run(['codesign', '--force', '--sign', '-', '--entitlements', src / 'crates/host/entitlements.plist', out / rel])


def natemu() -> Natemu:
    """The release host, the `natemu` stub and the resident, built in the worktree's target/ and copied, signed, into
    an entry laid out like a cargo target folder."""
    if p := _pinned('natemu'): return Natemu(pathlib.Path(p['entry']), p['key'])
    k = source_key(NATEMU_SOURCES, 'natemu-v1')
    root = paths.repo_root()

    def build(out: pathlib.Path):
        with _worktree_target() as target:
            _cargo_build(root, target)
            if source_key(NATEMU_SOURCES, 'natemu-v1') != k:
                raise BuildFailure('natemu', 'the sources changed while building; run again')
            _install(root, target, out)

    n = Natemu(cache.get_or_build('natemu', k, build), k)
    pin_for_run('natemu', {'entry': str(n.entry), 'key': k})
    return n


# The residents built with special features: name -> cargo features. A case names the one it needs in `uses`
# (testkit.uses) and passes it on as `{runtime_*}`. Measurement and checking builds, never timing ones.
#   perf-runtime        accounts its time by bucket and its system instructions by kind (crates/runtime/src/perf.rs)
#   profile-runtime     `perf` and the EL0 sampler (docs/dev/el0-sampler.md), run with `--profile NAME`; its buckets are
#                       reported but decide nothing (the unperturbed `-profile` cases' do)
#   pcid-runtime        `pcid-study`, which implies `perf` (crates/runtime/src/study.rs): models the TLB a PCID guest would
#                       keep across CR3 loads and counts the shadow misses that were refills
#   page-study-runtime  the page-currency record's counters
#   link-check-runtime  checks the linker's invariants at every kill's drain and halts on a broken one
RUNTIME_FEATURES = {'perf-runtime': 'perf', 'profile-runtime': 'perf,profile', 'pcid-runtime': 'pcid-study',
                    'page-study-runtime': 'page-study', 'link-check-runtime': 'link-check'}
RUNTIME = 'aarch64-unknown-none/release/natemu-runtime'


@contextlib.contextmanager
def _worktree_target(suffix: str = ''):
    """A private cargo target folder of this worktree for one kind of build, locked while in use: never the worktree's
    target/, which old runners and other runs execute from. Its file `checkout` names the worktree and its modification
    time is its last use, for clean.drop_build_folders."""
    root = str(paths.repo_root())
    target = paths.cache_root() / 'build-tmp' / ('target-' + hashlib.sha256(root.encode()).hexdigest()[:12] + suffix)
    with cache.build_folder_lock(target):
        target.mkdir(parents=True, exist_ok=True)
        (target / 'checkout').write_text(root)
        os.utime(target)
        yield target


def _feature_build(name: str, cargo_args: list[list], install) -> pathlib.Path:
    """The cache entry of the worktree's sources built by `cargo build ARGS` for each of `cargo_args`; `install(target,
    out)` copies the results."""
    key = lambda: source_key(NATEMU_SOURCES, f'natemu-{name}-v1')
    k = key()

    def build(out: pathlib.Path):
        root = paths.repo_root()
        with _worktree_target('-' + name.removesuffix('-runtime')) as target:
            env = dict(os.environ, CARGO_TARGET_DIR=str(target))
            _run(['cargo', '+1.97.0', 'fetch', '--locked'], cwd=root, env=env)
            for args in cargo_args: _run(CARGO + args, cwd=root, env=env)
            if key() != k: raise BuildFailure(name, 'the sources changed while building; run again')
            install(target, out)
    return cache.get_or_build(f'natemu-{name}', k, build)


def feature_runtime(name: str) -> pathlib.Path:
    """The resident of this worktree built with RUNTIME_FEATURES[name]."""
    if p := _pinned(name): return pathlib.Path(p)
    f = _feature_build(name, [['-p', 'natemu-runtime', '--target', 'aarch64-unknown-none', '--features', RUNTIME_FEATURES[name]]],
                       lambda target, out: cache.clone(target / RUNTIME, out / 'natemu-runtime')) / 'natemu-runtime'
    pin_for_run(name, str(f))
    return f


def perf_runtime() -> pathlib.Path: return feature_runtime('perf-runtime')
def profile_runtime() -> pathlib.Path: return feature_runtime('profile-runtime')
def pcid_runtime() -> pathlib.Path: return feature_runtime('pcid-runtime')


def hooks() -> Natemu:
    """natemu-host (signed) and the resident built with `io-test-hooks`, the hooks that hold a vCPU at a chosen point; no stub."""
    if p := _pinned('hooks'): return Natemu(pathlib.Path(p['entry']), p['key'])

    def install(target, out):
        for rel in ('release/natemu-host', RUNTIME):
            (out / rel).parent.mkdir(parents=True, exist_ok=True)
            cache.clone(target / rel, out / rel)
        _sign(out / 'release/natemu-host')
    e = _feature_build('hooks', [['-p', 'natemu-host', '--features', 'io-test-hooks'],
                                 ['-p', 'natemu-runtime', '--target', 'aarch64-unknown-none', '--features', 'io-test-hooks']], install)
    pin_for_run('hooks', {'entry': str(e), 'key': e.name})
    return Natemu(e, e.name)


def _sign(binary: pathlib.Path) -> None:
    """Signs `binary` with this worktree's natemu entitlements (Apple's hypervisor refuses an unsigned program)."""
    _run(['codesign', '--force', '--sign', '-', '--entitlements', paths.repo_root() / 'crates/host/entitlements.plist', binary])


def patched_runtime(edits: list[tuple[str, str, str]]) -> pathlib.Path:
    """The release resident of the worktree's sources with `edits` made: (file, old, new), each `old` found exactly once.
    For the scripts that break natemu on purpose. The checkout is never written: a copy in the cache is, which holds one
    incremental cargo target folder. An edit that does not apply, or does not compile, is a BuildFailure."""
    root = paths.repo_root()
    files = {f: (root / f).read_bytes() for f in _git('ls-files', '--cached', '--others', '--exclude-standard', '--', *NATEMU_SOURCES).splitlines()
             if (root / f).is_file()}
    for path, old, new in edits:
        if files.get(path, b'').count(old.encode()) != 1:
            raise BuildFailure('patch', 'pattern not found or not unique (the source changed: update this table): ' + path)
        files[path] = files[path].replace(old.encode(), new.encode())

    def build(out: pathlib.Path):
        with _worktree_target('-patched') as work:
            src = work / 'src'
            for f in [p for p in src.rglob('*') if p.is_file() and p.relative_to(src).as_posix() not in files]: f.unlink()
            for rel, data in files.items():             # only what differs is written: cargo goes by modification times
                f = src / rel
                if f.is_file() and f.read_bytes() == data: continue
                f.parent.mkdir(parents=True, exist_ok=True); f.write_bytes(data)
            env = dict(os.environ, CARGO_TARGET_DIR=str(work / 'target'))
            _run(['cargo', '+1.97.0', 'fetch', '--locked'], cwd=src, env=env)
            _run(CARGO + ['-p', 'natemu-runtime', '--target', 'aarch64-unknown-none'], cwd=src, env=env)
            cache.clone(work / 'target' / RUNTIME, out / 'natemu-runtime')
    k = cache.key('natemu-patched-v1', *(x for f in sorted(files) for x in (f, files[f])))
    return cache.get_or_build('natemu-patched-runtime', k, build) / 'natemu-runtime'


def _c_program(name: str, source: str, flags: list[str], sign: bool = False) -> pathlib.Path:
    """A host program compiled from one C file of the repository, keyed by the file, the flags and the entitlements."""
    if p := _pinned(name): return pathlib.Path(p)
    src = paths.repo_root() / source

    def build(out: pathlib.Path):
        _run(['xcrun', 'clang', '-O2', '-Wall', '-Werror', src, *flags, '-o', out / name])
        if sign: _sign(out / name)
    k = cache.key('c-program-v1', src, *flags, *([paths.repo_root() / 'crates/host/entitlements.plist'] if sign else []))
    f = cache.get_or_build(name, k, build) / name
    pin_for_run(name, str(f))
    return f


def hvf_asid() -> pathlib.Path:
    """The direct Hypervisor.framework probe (tests/system/hvf_asid.c), signed."""
    return _c_program('hvf-asid', 'tests/system/hvf_asid.c', ['-framework', 'Hypervisor'], sign=True)


def slice3_hot() -> pathlib.Path:
    """The slice-3 hot loop on the host (tests/lib/slice3_hot.c), which computes that loop's expected registers."""
    return _c_program('slice3-hot', 'tests/lib/slice3_hot.c', [])


def natemu_at(rev: str) -> Natemu:
    """natemu as committed at `rev` (an older build to compare with: the M1 performance check's baseline). The same three
    binaries as natemu(), built by the same cargo commands and toolchain pin and signed the same way, from `git archive
    REV` in a scratch folder, so the worktree is never touched. Keyed by the commit's tree (which holds the sources,
    rust-toolchain.toml and .cargo that natemu()'s key covers), so revisions with the same tree share one build. The FEX
    submodule is not needed: natemu's crates do not read third_party/."""
    r = subprocess.run(['git', '-C', str(paths.repo_root()), 'rev-parse', '--verify', '--quiet', f'{rev}^{{tree}}'],
                       capture_output=True, text=True)
    if r.returncode: raise BuildFailure(f'natemu@{rev}', 'no such revision in this repository')
    tree = r.stdout.strip()
    if p := _pinned(f'natemu-at:{tree}'): return Natemu(pathlib.Path(p['entry']), p['key'])
    k = cache.key('natemu-at-v1', tree, *CARGO)
    root = paths.repo_root()

    def build(out: pathlib.Path):
        scratch = paths.cache_root() / 'build-tmp' / f'natemu-at-{tree[:12]}-{os.getpid()}'
        shutil.rmtree(scratch, ignore_errors=True); (scratch / 'src').mkdir(parents=True)
        try:
            arc = subprocess.run(['git', '-C', str(root), 'archive', '--format=tar', tree], capture_output=True)
            if arc.returncode: raise BuildFailure(f'natemu@{rev}', arc.stderr.decode(errors='replace')[-800:])
            subprocess.run(['tar', '-x', '-C', str(scratch / 'src')], input=arc.stdout, check=True)
            _cargo_build(scratch / 'src', scratch / 'target')
            _install(scratch / 'src', scratch / 'target', out)
            (out / 'source.txt').write_text(f'git archive of {rev} (tree {tree})\n')
        finally:
            shutil.rmtree(scratch, ignore_errors=True)

    n = Natemu(cache.get_or_build('natemu-at', k, build), k)
    pin_for_run(f'natemu-at:{tree}', {'entry': str(n.entry), 'key': k})
    return n


def runtime_at(rev: str, kind: str) -> pathlib.Path:
    """perf_runtime() or profile_runtime() (`kind` 'perf-runtime' or 'profile-runtime') as committed at `rev`, built as
    natemu_at() builds its binaries, from `git archive REV` in a scratch folder: a TESTKIT_BENCH_AT round's profile and
    sampling cases run a resident of the same revision as its host. Keyed by the commit's tree and the features."""
    features = RUNTIME_FEATURES[kind]
    r = subprocess.run(['git', '-C', str(paths.repo_root()), 'rev-parse', '--verify', '--quiet', f'{rev}^{{tree}}'],
                       capture_output=True, text=True)
    if r.returncode: raise BuildFailure(f'{kind}@{rev}', 'no such revision in this repository')
    tree = r.stdout.strip()
    if p := _pinned(f'{kind}-at:{tree}'): return pathlib.Path(p)
    k = cache.key('natemu-runtime-at-v1', tree, features, *CARGO)
    root = paths.repo_root()
    rel = 'aarch64-unknown-none/release/natemu-runtime'

    def build(out: pathlib.Path):
        scratch = paths.cache_root() / 'build-tmp' / f'{kind}-at-{tree[:12]}-{os.getpid()}'
        shutil.rmtree(scratch, ignore_errors=True); (scratch / 'src').mkdir(parents=True)
        try:
            arc = subprocess.run(['git', '-C', str(root), 'archive', '--format=tar', tree], capture_output=True)
            if arc.returncode: raise BuildFailure(f'{kind}@{rev}', arc.stderr.decode(errors='replace')[-800:])
            subprocess.run(['tar', '-x', '-C', str(scratch / 'src')], input=arc.stdout, check=True)
            env = dict(os.environ, CARGO_TARGET_DIR=str(scratch / 'target'))
            _run(['cargo', '+1.97.0', 'fetch', '--locked'], cwd=scratch / 'src', env=env)
            _run(CARGO + ['-p', 'natemu-runtime', '--target', 'aarch64-unknown-none', '--features', features], cwd=scratch / 'src', env=env)
            cache.clone(scratch / 'target' / rel, out / 'natemu-runtime')
            (out / 'source.txt').write_text(f'git archive of {rev} (tree {tree}), features {features}\n')
        finally:
            shutil.rmtree(scratch, ignore_errors=True)

    f = cache.get_or_build(f'natemu-{kind}-at', k, build) / 'natemu-runtime'
    pin_for_run(f'{kind}-at:{tree}', str(f))
    return f


def fexc() -> pathlib.Path:
    """The fexc compiler at the committed FEX pin, built by tools/fexc/build.sh in a scratch folder; only the binary is
    kept."""
    if p := _pinned('fexc'): return pathlib.Path(p)
    pin = _git('rev-parse', 'HEAD:third_party/FEX').strip()
    k = source_key(['tools/fexc'], 'fexc', pin)
    root = paths.repo_root()

    def build(out: pathlib.Path):
        scratch = paths.cache_root() / 'build-tmp' / f'fexc-{k[:16]}-{os.getpid()}'
        shutil.rmtree(scratch, ignore_errors=True); scratch.parent.mkdir(parents=True, exist_ok=True)
        try:
            _run(['sh', root / 'tools/fexc/build.sh', scratch], cwd=root)
            cache.clone(scratch / 'obj/fexc', out / 'fexc')
            dylib = scratch / 'obj/libfexc.dylib'
            if dylib.is_file():
                cache.clone(dylib, out / 'libfexc.dylib')
        finally:
            shutil.rmtree(scratch, ignore_errors=True)
            subprocess.run(['git', '-C', str(root / 'third_party/FEX'), 'worktree', 'prune'], capture_output=True)

    f = cache.get_or_build('fexc', k, build) / 'fexc'
    pin_for_run('fexc', str(f))
    return f


def fexc_at(rev: str) -> pathlib.Path:
    """fexc as committed at `rev` (the replay check's old compiler, tools/fexc/replay.py): built by this checkout's build.sh
    from that revision's FEX pin and a `git archive` of its tools/fexc; keyed by both, so revisions that share them share
    one build."""
    root = paths.repo_root()
    ids = [subprocess.run(['git', '-C', str(root), 'rev-parse', '--verify', '--quiet', f'{rev}:{p}'], capture_output=True, text=True)
           for p in ('tools/fexc', 'third_party/FEX')]
    if any(r.returncode for r in ids): raise BuildFailure(f'fexc@{rev}', 'no such revision, or no compiler in it')
    tree, pin = (r.stdout.strip() for r in ids)

    def build(out: pathlib.Path):
        scratch = paths.cache_root() / 'build-tmp' / f'fexc-at-{tree[:12]}-{os.getpid()}'
        shutil.rmtree(scratch, ignore_errors=True); (scratch / 'tools').mkdir(parents=True)
        try:
            arc = subprocess.run(['git', '-C', str(root), 'archive', '--format=tar', tree], capture_output=True, check=True)
            subprocess.run(['tar', '-x', '-C', str(scratch / 'tools')], input=arc.stdout, check=True)
            _run(['sh', root / 'tools/fexc/build.sh', scratch / 'build'], cwd=root,
                 env=dict(os.environ, FEXC_PIN=pin, FEXC_TOOLS=str(scratch / 'tools')))
            cache.clone(scratch / 'build/obj/fexc', out / 'fexc')
        finally:
            shutil.rmtree(scratch, ignore_errors=True)
            subprocess.run(['git', '-C', str(root / 'third_party/FEX'), 'worktree', 'prune'], capture_output=True)

    # (this checkout's build.sh builds it, so it is part of the key)
    return cache.get_or_build('fexc-at', cache.key('fexc-at-v1', tree, pin, (root / 'tools/fexc/build.sh').read_bytes()), build) / 'fexc'


def base_rev() -> str:
    """The commit this checkout's work started from: its merge base with `main` (HEAD itself on main)."""
    r = subprocess.run(['git', '-C', str(paths.repo_root()), 'merge-base', 'HEAD', 'main'], capture_output=True, text=True)
    if r.returncode: raise BuildFailure('base revision', 'no merge base with main: ' + r.stderr.strip()[-300:])
    return r.stdout.strip()


def fexc_base() -> pathlib.Path:
    """fexc as this checkout's base commit has it (base_rev): the replay check's old compiler."""
    if p := _pinned('fexc-base'): return pathlib.Path(p)
    f = fexc_at(base_rev())
    pin_for_run('fexc-base', str(f))
    return f


def pinned_source(name: str) -> tuple[str, str]:
    """(URL, commit) of third_party/NAME: its URL in .gitmodules and the commit its entry names in HEAD. For the renderer's
    two forks nothing is checked out there (`update = none`): what builds them fetches that one commit."""
    return _git('config', '-f', '.gitmodules', f'submodule.third_party/{name}.url').strip(), _git('rev-parse', f'HEAD:third_party/{name}').strip()


def _compilers_and_sdk() -> list[str]:
    return [_run([c, '--version']).stdout.splitlines()[0] for c in ('cc', 'clang')] + \
        [_run(['xcrun', '--sdk', 'macosx', f'--show-sdk-{w}']).stdout.strip() for w in ('version', 'build-version')]      # meson takes clang for Objective-C


def homebrew_version(formula: str, program: str = '') -> str:
    """The version Homebrew has installed, with its own revision, or the folder `program` on PATH is from; `-` for none."""
    if exe := shutil.which(program): return pathlib.Path(exe).resolve().parent.parent.name
    links = (pathlib.Path(root, 'opt', formula) for root in ('/opt/homebrew', '/usr/local'))
    return next((p.resolve().name for p in links if p.is_dir()), '-')


RENDERER_PINS = 'crates/host/src/display/renderer.pins'


def _pins(file: str, *names: str) -> list[str]:
    """Only these lines of a pins file: another part's new version is no change to this one."""
    return [l for l in (paths.repo_root() / file).read_text().splitlines() if l.split(' ')[0] in names]


def _part_key(scripts: list[str], *extra: str) -> str:
    """The key of a part of the 3D renderer that these scripts of tools/renderer build."""
    return source_key([f'tools/renderer/{f}' for f in (*scripts, 'common.sh', 'requirements.lock')], *_compilers_and_sdk(), *extra)


def _virglrenderer_key(macos: str) -> str:
    return _part_key(['build.sh', 'virglrenderer.sh'], macos, *_pins(RENDERER_PINS, 'virglrenderer', 'libepoxy'))


def _kosmickrisp_key() -> str:
    from testkit import inputs
    return _part_key(['kosmickrisp.sh'], *_pins(RENDERER_PINS, 'mesa', 'vulkan-headers', 'vulkan-loader'), inputs.mesa_opencl_key())


def windows_3d_key(part: str, toolkit: pathlib.Path | None = None) -> str:
    """The key of what draws Direct3D for Windows guests: `dxmt`, `d3dmetal` (with Apple's framework from the user, `toolkit`) or a disc, `driver`
    (Neptune's) or `venera`. The one list of what each is built from, as renderer_key is; tools/workspace builds them. After the key come Homebrew's tools as NAME=VERSION, with
    `-` for one that is not installed: a finished part does not need it any more. A disc's ends with the revision of its driver, for
    Venera's its date: Windows takes no other change."""
    brew = lambda *formulas: [f'{f}={homebrew_version(f)}' for f in formulas]
    if part in ('driver', 'venera'):          # the files the user supplies are in it by their hashes, which its pins.toml has
        revision = _pins('tools/windows-driver/pins.toml', 'revision' if part == 'driver' else 'date')[-1].split()[2].strip('"')
        return ' '.join([source_key(['tools/windows-driver'], part), f'llvm={homebrew_version("llvm", "clang-cl")}', f'lld={homebrew_version("lld", "lld-link")}', f'revision={revision}'])
    if part == 'dxmt':
        return ' '.join([_part_key(['dxmt.sh'], *_pins('tools/renderer/neptune.pins', 'dxmt')), *brew('llvm@15')])
    files = [f'{p.relative_to(toolkit)} {hashlib.sha256(p.read_bytes()).hexdigest()}' for p in sorted(toolkit.rglob('*')) if p.is_file() and not p.is_symlink()]
    # (Half of its render server is the renderer's own, and the Intel half has the same source and recipe.)
    return _part_key(['d3dmetal.sh'], *_pins('tools/renderer/neptune.pins', 'd3dmetal-native'), _virglrenderer_key('26.0'), *files)


def renderer_key(kind: str) -> str:
    """The key of `renderer` or `renderer-moltenvk`: the keys of the parts it is put together from. This is the one list of that: tools/workspace compares
    the key with the one it noted beside a workspace's renderer and asks for the renderer again when they differ. Only a part whose own key changed is
    then compiled; the others come from the cache."""
    parts = [_virglrenderer_key('26.0'), _kosmickrisp_key()] if kind == 'renderer' else [_virglrenderer_key('15.0')]
    return cache.key(kind, *parts, paths.repo_root() / RENDERER_PINS, resources.declarations()['moltenvk']['sha256'])


def _renderer_part(name: str, k: str, script: str, *args) -> pathlib.Path:
    def build(out: pathlib.Path):
        print(f'testkit: building {name}', file=sys.stderr, flush=True)
        scratch = paths.cache_root() / 'build-tmp' / f'{name}-{k[:16]}-{os.getpid()}'
        shutil.rmtree(scratch, ignore_errors=True)
        try: _run(['sh', paths.repo_root() / 'tools/renderer' / script, scratch, out, *args])
        finally: shutil.rmtree(scratch, ignore_errors=True)
    return cache.get_or_build(name, k, build)


def _renderer(kind: str) -> pathlib.Path:
    if p := _pinned(kind): return pathlib.Path(p)

    def build(out: pathlib.Path):
        from testkit import inputs
        moltenvk, macos = _moltenvk(), '26.0' if kind == 'renderer' else '15.0'
        parts = [_renderer_part('virglrenderer', _virglrenderer_key(macos), 'build.sh', macos)]
        if kind == 'renderer': parts.append(_renderer_part('kosmickrisp', _kosmickrisp_key(), 'kosmickrisp.sh', inputs.mesa_opencl()))
        for p in parts: shutil.copytree(p, out, dirs_exist_ok=True)
        shutil.copy(paths.repo_root() / RENDERER_PINS, out / 'pins')
        (d := out / 'drivers' / 'moltenvk').mkdir(parents=True)
        shutil.copy(moltenvk, d / 'libvulkan.dylib')
        (d / 'icd.json').write_text('{"file_format_version": "1.0.1", "ICD": {"library_path": "./libvulkan.dylib", "api_version": "1.4.0", "is_portability_driver": true}}\n')

    e = cache.get_or_build(kind, renderer_key(kind), build)
    pin_for_run(kind, str(e))
    return e


def renderer() -> pathlib.Path:
    """The 3D renderer's folder (`engine.renderer`) with both drivers, KosmicKrisp and MoltenVK's release. tools/renderer's build.sh and
    kosmickrisp.sh build it from the pinned forks and Mesa's shader library from the amd64 builder (testkit.inputs.mesa_opencl, whose key has Mesa's commit)."""
    return _renderer('renderer')


def _moltenvk() -> pathlib.Path:
    pins = (paths.repo_root() / RENDERER_PINS).read_text()
    if not any(f'moltenvk {u.split("/")[-2].removeprefix("v")}\n' in pins for u in resources.declarations()['moltenvk']['urls']):
        raise BuildFailure('moltenvk', 'renderer.pins has another release of MoltenVK than tests/resources.toml: change both together')
    return resources.fetch('moltenvk')


def renderer_moltenvk() -> pathlib.Path:
    """The same renderer with MoltenVK's release as its only driver: what a Mac before macOS 26 can build and run."""
    return _renderer('renderer-moltenvk')


def nextest() -> pathlib.Path:
    return resources.fetch('cargo-nextest')


def qemu_user() -> pathlib.Path:
    p = resources.fetch('qemu-user-static')
    sys.path.insert(0, str(paths.repo_root() / 'tools' / 'reference'))
    import ref
    if hashlib.sha256(p.read_bytes()).hexdigest() != ref.PINS['qemu-x86_64-static']:
        raise BuildFailure('qemu-user-static', 'extracted qemu-x86_64-static does not match ref.PINS')
    return p


# QEMU system mode as the runners use it: TCG only, headless (-nographic / -display none), the pc machine with its
# default VGA (pixman), user networking (slirp) and qemu-img. --without-default-features keeps optional libraries that
# happen to be installed out of the build, so every Mac builds the same feature set; --disable-download keeps meson to
# the subprojects shipped in the tarball.
QEMU_CONFIGURE = ['--target-list=x86_64-softmmu', '--without-default-features', '--enable-tools', '--enable-pixman',
                  '--enable-slirp', '--enable-zstd', '--disable-docs', '--disable-gtk', '--disable-sdl', '--disable-cocoa',
                  '--disable-download']
QEMU_BUILD_DEPS = ['glib', 'pixman', 'pkgconf', 'ninja', 'libslirp', 'zstd']     # Homebrew's, not pinned
QEMU_WHEELS = ['setuptools-wheel', 'wheel-wheel']        # resources configure's build venv needs (tests/resources.toml)


def qemu_system() -> pathlib.Path:
    """The bin folder of QEMU 11.1.2 built from the pinned release tarball (resource qemu-src): qemu-system-x86_64 and
    qemu-img, with the firmware in <entry>/share/qemu (where QEMU and tests/lib/qemucache.py look for it). Built in a scratch
    folder, installed into the entry; Homebrew's libraries are the build dependencies, their versions in build-info.txt."""
    import inspect
    if p := _pinned('qemu-system'): return pathlib.Path(p)
    decls = resources.declarations()
    for r in ('qemu-src', *QEMU_WHEELS):
        if r not in decls: raise resources.Unpreparable(r, 'not declared in tests/resources.toml')
    decl = decls['qemu-src']
    k = cache.key('qemu-system', *(decls[r]['sha256'] for r in ('qemu-src', *QEMU_WHEELS)), *QEMU_CONFIGURE,
                  inspect.getsource(qemu_system))

    def build(out: pathlib.Path):
        brew = shutil.which('brew') or '/opt/homebrew/bin/brew'
        if not os.access(brew, os.X_OK):
            raise BuildFailure('qemu-system', 'needs Homebrew for its build dependencies: brew install ' + ' '.join(QEMU_BUILD_DEPS))
        prefix = subprocess.run([brew, '--prefix'], capture_output=True, text=True, check=True).stdout.strip()
        versions = subprocess.run([brew, 'list', '--versions', *QEMU_BUILD_DEPS], capture_output=True, text=True).stdout
        missing = [d for d in QEMU_BUILD_DEPS if not any(l.split()[:1] == [d] for l in versions.splitlines())]
        if missing:
            raise BuildFailure('qemu-system', 'missing Homebrew build dependencies: brew install ' + ' '.join(missing))
        tarball, wheels = resources.fetch('qemu-src'), [resources.fetch(r) for r in QEMU_WHEELS]
        scratch = paths.cache_root() / 'build-tmp' / f'qemu-{k[:16]}-{os.getpid()}'
        shutil.rmtree(scratch, ignore_errors=True); scratch.mkdir(parents=True)
        env = dict(os.environ, PATH=f'{prefix}/bin:/usr/bin:/bin:/usr/sbin:/sbin')
        try:
            _run(['tar', '-xf', tarball, '-C', scratch])
            src = next(scratch.glob('qemu-*'))
            for w in wheels: shutil.copy(w, src / 'python' / 'wheels' / w.name)
            (src / 'build').mkdir(exist_ok=True)
            _run([src / 'configure', f'--prefix={out}', *QEMU_CONFIGURE], cwd=src / 'build', env=env)
            _run(['make', f'-j{os.cpu_count() or 4}'], cwd=src / 'build', env=env)
            _run(['make', 'install'], cwd=src / 'build', env=env)
            cc = subprocess.run(['cc', '--version'], capture_output=True, text=True, env=env).stdout.splitlines()[:1]
            py = subprocess.run(['python3', '--version'], capture_output=True, text=True, env=env).stdout.strip()
            (out / 'build-info.txt').write_text(
                f'source: {decl["urls"][0]} sha256 {decl["sha256"]}\nconfigure: {" ".join(QEMU_CONFIGURE)}\n'
                f'compiler: {" ".join(cc)}\npython: {py}\nhomebrew ({prefix}, not pinned):\n{versions}')
        finally:
            shutil.rmtree(scratch, ignore_errors=True)
        for exe in ('qemu-system-x86_64', 'qemu-img'):
            if not (out / 'bin' / exe).is_file(): raise BuildFailure('qemu-system', f'make install left no bin/{exe}')

    b = cache.get_or_build('qemu-system', k, build) / 'bin'
    pin_for_run('qemu-system', str(b))
    return b


QEMU_PLUGINS_CONFIGURE = [*QEMU_CONFIGURE, '--enable-plugins']    # plugins need glib's gmodule (Homebrew's glib has it)


def _qemu_tree_build(label: str, k: str, configure: list, out: pathlib.Path) -> None:
    """QEMU from the pinned tarball (resource qemu-src), configured with `configure`, built and installed into `out`, as
    qemu_system builds it (the same Homebrew dependencies, wheels and build-info.txt). qemu_system keeps its own copy of
    these steps: its cache key includes its source, so moving them here would rebuild the control group."""
    decl = resources.declarations()['qemu-src']
    brew = shutil.which('brew') or '/opt/homebrew/bin/brew'
    if not os.access(brew, os.X_OK):
        raise BuildFailure(label, 'needs Homebrew for its build dependencies: brew install ' + ' '.join(QEMU_BUILD_DEPS))
    prefix = subprocess.run([brew, '--prefix'], capture_output=True, text=True, check=True).stdout.strip()
    versions = subprocess.run([brew, 'list', '--versions', *QEMU_BUILD_DEPS], capture_output=True, text=True).stdout
    missing = [d for d in QEMU_BUILD_DEPS if not any(l.split()[:1] == [d] for l in versions.splitlines())]
    if missing:
        raise BuildFailure(label, 'missing Homebrew build dependencies: brew install ' + ' '.join(missing))
    tarball, wheels = resources.fetch('qemu-src'), [resources.fetch(r) for r in QEMU_WHEELS]
    scratch = paths.cache_root() / 'build-tmp' / f'{label}-{k[:16]}-{os.getpid()}'
    shutil.rmtree(scratch, ignore_errors=True); scratch.mkdir(parents=True)
    env = dict(os.environ, PATH=f'{prefix}/bin:/usr/bin:/bin:/usr/sbin:/sbin')
    try:
        _run(['tar', '-xf', tarball, '-C', scratch])
        src = next(scratch.glob('qemu-*'))
        for w in wheels: shutil.copy(w, src / 'python' / 'wheels' / w.name)
        (src / 'build').mkdir(exist_ok=True)
        _run([src / 'configure', f'--prefix={out}', *configure], cwd=src / 'build', env=env)
        _run(['make', f'-j{os.cpu_count() or 4}'], cwd=src / 'build', env=env)
        _run(['make', 'install'], cwd=src / 'build', env=env)
        cc = subprocess.run(['cc', '--version'], capture_output=True, text=True, env=env).stdout.splitlines()[:1]
        py = subprocess.run(['python3', '--version'], capture_output=True, text=True, env=env).stdout.strip()
        (out / 'build-info.txt').write_text(
            f'source: {decl["urls"][0]} sha256 {decl["sha256"]}\nconfigure: {" ".join(configure)}\n'
            f'compiler: {" ".join(cc)}\npython: {py}\nhomebrew ({prefix}, not pinned):\n{versions}')
    finally:
        shutil.rmtree(scratch, ignore_errors=True)
    for exe in ('qemu-system-x86_64', 'qemu-img'):
        if not (out / 'bin' / exe).is_file(): raise BuildFailure(label, f'make install left no bin/{exe}')


def qemu_plugins() -> pathlib.Path:
    """The entry of QEMU 11.1.2 built like qemu_system (the same pinned tarball and options) plus --enable-plugins, for
    the computed-exit census (tests/bench/plugins/indirect.c): bin/qemu-system-x86_64 and include/qemu-plugin.h, the
    header its plugins are built against. Its own cache key: the control group (qemu_system) is never this build."""
    import inspect
    if p := _pinned('qemu-plugins'): return pathlib.Path(p)
    decls = resources.declarations()
    for r in ('qemu-src', *QEMU_WHEELS):
        if r not in decls: raise resources.Unpreparable(r, 'not declared in tests/resources.toml')
    k = cache.key('qemu-plugins', *(decls[r]['sha256'] for r in ('qemu-src', *QEMU_WHEELS)), *QEMU_PLUGINS_CONFIGURE,
                  inspect.getsource(qemu_plugins), inspect.getsource(_qemu_tree_build))

    def build(out: pathlib.Path):
        _qemu_tree_build('qemu-plugins', k, QEMU_PLUGINS_CONFIGURE, out)
        if not (out / 'include' / 'qemu-plugin.h').is_file(): raise BuildFailure('qemu-plugins', 'no include/qemu-plugin.h')

    e = cache.get_or_build('qemu-plugins', k, build)
    pin_for_run('qemu-plugins', str(e))
    return e


CENSUS_PLUGIN = 'tests/bench/plugins/indirect.c'


def census_plugin() -> pathlib.Path:
    """The census plugin (CENSUS_PLUGIN) compiled against qemu_plugins()'s qemu-plugin.h and Homebrew's glib headers, as
    QEMU's own contrib plugins are built on macOS (a bundle whose QEMU symbols resolve when QEMU loads it). Keyed by the
    plugin's source, the QEMU build and this function."""
    import inspect
    if p := _pinned('census-plugin'): return pathlib.Path(p)
    q = qemu_plugins()
    src = paths.repo_root() / CENSUS_PLUGIN
    k = cache.key('census-plugin', src.read_bytes(), str(q), inspect.getsource(census_plugin))

    def build(out: pathlib.Path):
        brew = shutil.which('brew') or '/opt/homebrew/bin/brew'
        prefix = subprocess.run([brew, '--prefix'], capture_output=True, text=True, check=True).stdout.strip()
        env = dict(os.environ, PATH=f'{prefix}/bin:/usr/bin:/bin:/usr/sbin:/sbin')
        glib = _run(['pkg-config', '--cflags', 'glib-2.0'], env=env).stdout.split()
        cmd = ['cc', '-O2', '-g', '-std=gnu11', '-Wall', '-Werror', '-fPIC', '-bundle', '-Wl,-undefined,dynamic_lookup',
               f'-I{q / "include"}', *glib, '-o', str(out / 'libindirect.so'), str(src)]
        _run(cmd, env=env)
        (out / 'build-info.txt').write_text(f'source: {CENSUS_PLUGIN} sha256 {hashlib.sha256(src.read_bytes()).hexdigest()}\n'
                                            f'qemu: {q}\ncommand: {" ".join(cmd)}\n')

    f = cache.get_or_build('census-plugin', k, build) / 'libindirect.so'
    pin_for_run('census-plugin', str(f))
    return f


def compile_cache(n: Natemu) -> pathlib.Path:
    """natemu's own compile cache for this build only (spec R8.8), so builds never share or evict each other's."""
    d = paths.cache_root() / 'compile-cache' / n.key
    d.mkdir(parents=True, exist_ok=True)
    return d


# Debian 13 (trixie) 20251117, amd64 variant of the multi-platform index, run through Rosetta.
BENCH_BUILDER = 'docker.io/library/debian@sha256:8f6a88feef3ed01a300dafb87f208977f39dccda1fd120e878129463f7fa3b8f'


def local_config() -> dict:
    """This machine's settings (not committed; spec R9): config.toml in the cache folder (every checkout on the machine),
    overridden table by table by .natemu/config.toml in the worktree."""
    import tomllib
    out = {}
    for f in (paths.cache_root() / 'config.toml', paths.repo_root() / '.natemu' / 'config.toml'):
        if f.exists():
            for k, v in tomllib.loads(f.read_text()).items():
                out[k] = {**out.get(k, {}), **v} if isinstance(v, dict) and isinstance(out.get(k), dict) else v
    return out


def container_builder() -> str:
    """Where the amd64 container builds (testkit.inputs._in_container: the input recipes, the campaign images) run:
    'local' (this Mac's Apple `container`, through Rosetta) or 'ssh:user@host' (the same pinned image, BENCH_BUILDER,
    under Docker on an x86-64 Linux machine: native speed). NATEMU_CONTAINER_BUILDER, else [build] builder in the
    machine's or the worktree's config.toml."""
    b = os.environ.get('NATEMU_CONTAINER_BUILDER') or local_config().get('build', {}).get('builder', 'local')
    if b != 'local' and not b.startswith('ssh:'):
        raise BuildFailure('container-builder', f'unknown builder {b!r}: local or ssh:user@host')
    return b


def build_env_described() -> str:
    """Which machine built an entry, for its provenance: the facts, never the key (build_env). On an x86 machine, its
    address, /etc/machine-id (when it has one), kernel release and CPU model, read from it once per process."""
    b = container_builder()
    if b == 'local': return f'local: {BENCH_BUILDER} (amd64 through Rosetta)'
    f = _builder_facts(b[4:])
    facts = ([f"machine-id {f['machine-id']}"] if f['machine-id'] else []) + [f"kernel {f['kernel']}", f"CPU {f['cpu']}"]
    return f"{BENCH_BUILDER} under Docker on {b[4:]} (native): {', '.join(facts)}"


def build_env() -> str:
    """The platform part of a container-built input's key, beside its recipe and sources: what the build runs on, by
    its inputs only, as hermetic build systems key it. Its parts:
    - the pinned image, BENCH_BUILDER: the whole userland the recipes build with;
    - the platform: this Mac's builds (the amd64 image through Rosetta) are the bare image, and an x86 machine's are
      the image and 'native', so the two never stand in for each other: Rosetta presents a different CPU from any
      x86 machine's.
    Never the build machine's identity (address, CPU, kernel): an x86 builder can move by editing its ssh address and
    the cache stays valid. That holds because recipes are hermetic: they pin their target flags (no -march=native, no
    configure probe of the build machine's CPU), and the results of programs they run at build time (glibc's and
    CPython's own checks) are logged, not used. A recipe found to depend on the build machine is a recipe bug, to fix
    in the recipe. Which machine built an entry is recorded in its provenance (build_env_described)."""
    return BENCH_BUILDER if container_builder() == 'local' else f'{BENCH_BUILDER} native'


_builder_facts_read: dict[str, dict] = {}


def _builder_facts(host: str) -> dict:
    """The x86 machine `host`'s kernel release, machine-id ('' if it has none) and CPU ('vendor model'), read over ssh
    once per process. Only for provenance: an entry is built there, so the machine is reachable."""
    if host not in _builder_facts_read:
        out = _run(['ssh', '-o', 'BatchMode=yes', '-o', 'ConnectTimeout=15', host,
                    'echo "kernel: $(uname -r)"; echo "machine-id: $(cat /etc/machine-id 2>/dev/null)"; '
                    "grep -m2 -E '^(vendor_id|model name)[[:space:]]*:' /proc/cpuinfo"], timeout=60).stdout
        info = {k.strip(): v.strip() for k, _, v in (l.partition(':') for l in out.strip().splitlines())}
        if not info.get('kernel') or any(k not in info for k in ('vendor_id', 'model name')):
            raise BuildFailure('container-builder', f'cannot describe the builder from {out[-500:]!r}')
        _builder_facts_read[host] = {'kernel': info['kernel'], 'machine-id': info.get('machine-id', ''),
                                     'cpu': f"{info['vendor_id']} {info['model name']}"}
    return _builder_facts_read[host]


def bench_builder() -> str:
    """Where the benchmark programs are built: 'local' (this Mac, an amd64 container through Rosetta) or
    'ssh:user@host' (a real x86-64 Linux machine). NATEMU_BENCH_BUILDER, else [bench] builder in .natemu/config.toml.
    Unlike the container builds (build_env), what it builds is keyed by the machine's address: it is not hermetic by
    design, building on that machine's own userland, which is not pinned."""
    b = os.environ.get('NATEMU_BENCH_BUILDER') or local_config().get('bench', {}).get('builder', 'local')
    if b != 'local' and not b.startswith('ssh:'):
        raise BuildFailure('bench-image', f'unknown builder {b!r}: local or ssh:user@host')
    return b


def _build_bench_local(recipe: pathlib.Path, out: pathlib.Path) -> None:
    _run(['container', 'run', '--rm', '--arch', 'amd64', '--cpus', '4', '--memory', '8g',
          '--volume', f'{recipe}:/recipe:ro', '--volume', f'{out}:/work', BENCH_BUILDER, 'bash', '/recipe/container.sh'],
         timeout=4 * 3600)


def _build_bench_ssh(recipe: pathlib.Path, out: pathlib.Path, hostname: str, ssh: str = 'ssh', scp: str = 'scp') -> None:
    """The recipe's own build.sh, natively on an x86-64 Linux machine (it needs apt-get, dpkg, curl, python3, binutils,
    tclsh there, as on the reference box), in a temporary folder that is removed afterwards: nothing is kept there."""
    opts = ['-o', 'BatchMode=yes']
    d = _run([ssh, *opts, hostname, 'mktemp -d "$HOME/.natemu-bench-XXXXXX"']).stdout.strip()   # on disk, not a RAM /tmp
    try:
        tar = subprocess.run(['tar', '-C', str(recipe), '-cf', '-', '.'], capture_output=True, check=True).stdout
        r = subprocess.run([ssh, *opts, hostname, f'tar -C {d} -xf -'], input=tar, capture_output=True)
        if r.returncode: raise BuildFailure('bench-image', r.stderr.decode()[-1000:])
        _run([ssh, *opts, hostname, f'bash {d}/scripts/build.sh {d}/b > {d}/build.log 2>&1 || {{ tail -40 {d}/build.log; exit 1; }}'],
             timeout=4 * 3600)
        for f in ('bench.cpio', 'expected.txt'):
            _run([scp, '-q', *opts, f'{hostname}:{d}/b/out/{f}', str(out / f)])
    finally:
        subprocess.run([ssh, *opts, hostname, f'rm -rf {d}'], capture_output=True)


def bench_image() -> pathlib.Path:
    """The benchmark initramfs (bench.cpio), built from tools/bench/image by the configured builder (spec R1.3, R14.3): an
    environment input, cached per machine, keyed by the recipe and the builder. The builder is recorded beside it."""
    if p := _pinned('bench-image'): return pathlib.Path(p)
    recipe = paths.repo_root() / 'tools' / 'bench' / 'image'
    builder = bench_builder()
    k = cache.key('bench-image', recipe, BENCH_BUILDER if builder == 'local' else builder)

    def build(out: pathlib.Path):
        if builder == 'local': _build_bench_local(recipe, out)
        else: _build_bench_ssh(recipe, out, builder[4:])
        if not (out / 'bench.cpio').exists(): raise BuildFailure('bench-image', 'no bench.cpio produced')
        (out / 'builder.txt').write_text(('local: ' + BENCH_BUILDER + ' (amd64 through Rosetta)' if builder == 'local'
                                          else builder) + '\n')

    f = cache.get_or_build('bench-image', k, build) / 'bench.cpio'
    pin_for_run('bench-image', str(f))
    return f



def fex_asm() -> pathlib.Path:
    """FEX's upstream ASM unit tests (unittests/ASM: the .asm files, Includes and the known-failure lists; beside it
    unittests/32Bit_ASM, the 32-bit suite, which a case reaches as `{fex_asm}/../32Bit_ASM`) at the committed FEX pin, extracted from the submodule's git objects, which every worktree shares through the main repository, so a
    fresh worktree's empty third_party/FEX needs no fetch. Initialises the submodule only if those objects are missing."""
    if p := _pinned('fex-asm'): return pathlib.Path(p)
    try: return _fex_asm()
    except subprocess.CalledProcessError as e:      # a build failure of the cases that need it, never of the whole run
        raise BuildFailure('fex-asm', f'{" ".join(map(str, e.cmd[:4]))}: exit {e.returncode}: '
                                      f'{(e.stderr or b"")[-800:]!r}') from None


def _fex_asm() -> pathlib.Path:
    pin = _git('rev-parse', 'HEAD:third_party/FEX').strip()
    root = paths.repo_root()

    def build(out: pathlib.Path):
        common = pathlib.Path(_git('rev-parse', '--path-format=absolute', '--git-common-dir').strip())
        gd = common / 'modules' / 'third_party' / 'FEX'
        if subprocess.run(['git', f'--git-dir={gd}', 'cat-file', '-e', f'{pin}^{{commit}}'], capture_output=True).returncode:
            _run(['git', '-C', root, 'submodule', 'update', '--init', '--depth', '1', 'third_party/FEX'], cwd=root)
            gd = pathlib.Path(subprocess.run(['git', '-C', str(root / 'third_party/FEX'), 'rev-parse', '--absolute-git-dir'],
                                             capture_output=True, text=True, check=True).stdout.strip())
        arc = subprocess.run(['git', f'--git-dir={gd}', 'archive', pin, 'unittests/ASM', 'unittests/32Bit_ASM'], capture_output=True, check=True).stdout
        subprocess.run(['tar', 'x', '-C', str(out)], input=arc, check=True)

    d = cache.get_or_build('fex-asm', hashlib.sha256(f'fex-asm+32 {pin}'.encode()).hexdigest(), build) / 'unittests' / 'ASM'
    pin_for_run('fex-asm', str(d))
    return d

RESOLVERS = {'natemu': lambda: [natemu().entry], 'fexc': lambda: [fexc()], 'nextest': lambda: [nextest()],
             'qemu-user': lambda: [qemu_user()], 'bench-image': lambda: [bench_image()],
             'qemu-system': lambda: [qemu_system()], 'fex-asm': lambda: [fex_asm()],
             'qemu-plugins': lambda: [qemu_plugins()], 'census-plugin': lambda: [census_plugin()],
             'fexc-base': lambda: [fexc_base()], 'hooks': lambda: [hooks().entry], 'hvf-asid': lambda: [hvf_asid()],
             'slice3-hot': lambda: [slice3_hot()], 'renderer': lambda: [renderer()], 'renderer-moltenvk': lambda: [renderer_moltenvk()],
             **{n: (lambda n=n: [feature_runtime(n)]) for n in RUNTIME_FEATURES}}


def resolve(name: str) -> list[pathlib.Path]:
    return RESOLVERS[name]()
