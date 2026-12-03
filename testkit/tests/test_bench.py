import os
import pathlib
import stat
import subprocess

import pytest

from testkit import artifacts
from testkit.prepare import BuildFailure


def test_builder_setting(monkeypatch, tmp_path):
    monkeypatch.delenv('NATEMU_BENCH_BUILDER', raising=False)
    monkeypatch.setattr(artifacts, 'local_config', lambda: {})
    assert artifacts.bench_builder() == 'local'
    monkeypatch.setattr(artifacts, 'local_config', lambda: {'bench': {'builder': 'ssh:me@box'}})
    assert artifacts.bench_builder() == 'ssh:me@box'
    monkeypatch.setenv('NATEMU_BENCH_BUILDER', 'local')
    assert artifacts.bench_builder() == 'local'
    monkeypatch.setenv('NATEMU_BENCH_BUILDER', 'docker')
    with pytest.raises(BuildFailure):
        artifacts.bench_builder()


def _bench_family():
    from testkit import family, paths
    fam = family.load(paths.repo_root() / 'tests' / 'bench' / 'family.toml')
    return fam, {s.name: s for s in fam.suites}


def test_suites_require_only_their_builds_and_inputs():
    """The bench suite prepares the guest image and not IO5's or Paper's inputs; guest-paper's suite those and no guest image
    (preparing a bench run of one guest benchmark must not fetch another's inputs)."""
    from testkit.harness import Requirement
    from testkit.harness.bench import HARNESS
    fam, suites = _bench_family()
    other = HARNESS.requirements(fam, suites['bench'], None)
    assert Requirement('artifact', 'bench-image') in other
    assert not {Requirement('input', 'io5-inputs'), Requirement('input', 'paper-inputs')} & set(other)
    paper = set(HARNESS.requirements(fam, suites['paper'], None))           # guest-paper: its own suite, for the same reason
    assert {Requirement('input', 'io5-inputs'), Requirement('input', 'paper-inputs')} <= paper
    assert Requirement('artifact', 'bench-image') not in paper


def test_ssh_builder_runs_recipe_and_cleans_up(tmp_path):
    """A stand-in ssh/scp that runs commands locally: the recipe is copied, build.sh runs, outputs come back, and the
    remote temporary folder is removed."""
    remote = tmp_path / 'remote'; remote.mkdir()
    log = tmp_path / 'ssh.log'
    fake_ssh = tmp_path / 'ssh'
    fake_ssh.write_text(f'#!/bin/sh\n# skip -o OPT pairs and the host\nwhile [ "$1" = -o ]; do shift 2; done; shift\n'
                        f'echo "$@" >> {log}\nexport TMPDIR={remote}\nexport HOME={remote}\nexec sh -c "$*"\n')
    fake_scp = tmp_path / 'scp'
    fake_scp.write_text('#!/bin/sh\nwhile [ "$1" = -q ] || [ "$1" = -o ]; do [ "$1" = -o ] && shift; shift; done\n'
                        'cp "${1#*:}" "$2"\n')
    for f in (fake_ssh, fake_scp): f.chmod(f.stat().st_mode | stat.S_IEXEC)
    recipe = tmp_path / 'recipe' / 'scripts'; recipe.mkdir(parents=True)
    (recipe / 'build.sh').write_text('mkdir -p "$1/out"; echo cpio > "$1/out/bench.cpio"; echo exp > "$1/out/expected.txt"\n')
    out = tmp_path / 'out'; out.mkdir()
    artifacts._build_bench_ssh(recipe.parent, out, 'me@box', ssh=str(fake_ssh), scp=str(fake_scp))
    assert (out / 'bench.cpio').read_text() == 'cpio\n' and (out / 'expected.txt').read_text() == 'exp\n'
    assert list(remote.iterdir()) == []                         # nothing left on the builder
    assert 'rm -rf' in log.read_text()



def test_clean_removes_old_resume_folders(monkeypatch, tmp_path):
    import time
    from testkit import clean, paths
    monkeypatch.setenv('NATEMU_TEST_CACHE', str(tmp_path / 'cache'))
    base = paths.state_dir() / 'bench-resume' / 'm1-perf'
    old, new = base / 'a', base / 'b'
    for f in (old, new): f.mkdir(parents=True); (f / 'runs.jsonl').write_text('x')
    os.utime(old, (time.time() - 20 * 86400,) * 2)
    assert clean.resume_folders(14 * 86400) == [old]
    assert sorted(clean.resume_folders(None)) == [old, new]



def test_only_a_remote_case_is_not_exclusive():
    """Every benchmark takes the machine alone, except a case marked `remote` (its VM runs on another machine and nothing
    is timed here): io5-solo32-reference and the glmark2, Speedometer and desktop KVM references, and only they."""
    from testkit.harness.bench import HARNESS
    fam, suites = _bench_family()
    shared = {c for s in suites.values() for c in s.extra['cases'] if not HARNESS.case_needs(fam, s, c).exclusive}
    assert shared == {'io5-solo32-reference', 'glmark2-kvm', 'glmark2-kvm-sse41', 'speedometer-kvm', 'desktop-kde-kvm'}
    assert HARNESS.case_needs(fam, suites['io5'], 'io5-solo32-reference').cores == 1
    assert HARNESS.case_needs(fam, suites['glmark2'], 'glmark2-kvm').cores == 1


def test_a_case_may_set_its_own_timeout():
    """io5-solo32-qemu runs longer than the io5 suite's 7200 s: the run loop asks the harness for the case's own timeout."""
    from testkit.harness.bench import HARNESS
    fam, suites = _bench_family()
    assert HARNESS.case_timeout(fam, suites['io5'], 'io5-solo32-qemu') == 3900
    assert HARNESS.case_timeout(fam, suites['io5'], 'io5-solo') is None


def test_platform_off_is_a_text_check_of_the_build_source_tree(tmp_path):
    """Platform-devices plan, Task 5: the three switches for a source tree whose crates/cli/src/config.rs names
    `machine.ps2`, none for one without (an older build refuses an unknown --set key); the worktree for this checkout's
    build, a commit for TESTKIT_BENCH_AT and a case's baseline."""
    from testkit.harness import bench
    three = ['machine.pvpanic=false', 'machine.smbios=false', 'machine.ps2=false']
    cfg = tmp_path / 'tree' / 'crates/cli/src/config.rs'
    assert bench.platform_off(root=tmp_path / 'tree') == []                     # no config.rs at all
    cfg.parent.mkdir(parents=True); cfg.write_text('const KEYS: &[&str] = &["machine.vcpus", "machine.ram"];\n')
    assert bench.platform_off(root=tmp_path / 'tree') == []
    cfg.write_text('const KEYS: &[&str] = &["machine.vcpus", "machine.pvpanic", "machine.smbios", "machine.ps2"];\n')
    assert bench.platform_off(root=tmp_path / 'tree') == three
    repo = tmp_path / 'repo'; f = repo / 'crates/cli/src/config.rs'; f.parent.mkdir(parents=True)
    git = lambda *a: subprocess.run(['git', '-C', str(repo), *a], check=True, capture_output=True, text=True).stdout.strip()
    git('init', '-q'); (repo / 'README').write_text('x')
    commit = lambda m: (git('add', '-A'), git('-c', 'user.name=t', '-c', 'user.email=t@t', 'commit', '-q', '-m', m), git('rev-parse', 'HEAD'))[-1]
    old = commit('no config.rs')
    f.write_text('"machine.vcpus"\n'); without = commit('config.rs without the key')
    f.write_text('"machine.vcpus"\n"machine.pvpanic"\n"machine.smbios"\n"machine.ps2"\n'); keyed = commit('the keys')
    f.write_text('"machine.vcpus"\n')                                            # the worktree differs from HEAD
    assert [bench.platform_off(r, repo) for r in (old, without, keyed)] == [[], [], three]
    assert bench.platform_off(None, repo) == []
    # This repository: the checkout has the keys; older commits (ecec5d77, this plan's base) do not.
    assert bench.platform_off() == three
    assert bench.platform_off('ecec5d77') == [] and bench.platform_off('6dfd0634') == []


def test_platform_off_is_per_key(tmp_path):
    """Review of Task 5: a tree with only some of the keys (this branch's own commits before the 8042: pvpanic from
    5fa3b5d1, SMBIOS from 796f9d7a, each on by default) gets those devices switched off, and only those."""
    from testkit.harness import bench
    cfg = tmp_path / 'crates/cli/src/config.rs'; cfg.parent.mkdir(parents=True)
    cfg.write_text('"machine.vcpus",\n"machine.pvpanic",\n')
    assert bench.platform_off(root=tmp_path) == ['machine.pvpanic=false']
    cfg.write_text('"machine.vcpus",\n"machine.pvpanic",\n"machine.smbios",\n')
    assert bench.platform_off(root=tmp_path) == ['machine.pvpanic=false', 'machine.smbios=false']
    cfg.write_text('"machine.smbios", "machine.ps2"\n')
    assert bench.platform_off(root=tmp_path) == ['machine.smbios=false', 'machine.ps2=false']
    # This branch's history: Task 1 (pvpanic), Task 3 (and SMBIOS), Task 4 (and the 8042).
    assert bench.platform_off('5fa3b5d1') == ['machine.pvpanic=false']
    assert bench.platform_off('831593ad') == ['machine.pvpanic=false', 'machine.smbios=false']
    assert bench.platform_off('bbfed815') == list(bench.PLATFORM_OFF)


def test_only_cases_that_start_the_natemu_cli_get_the_switches():
    """Which bench cases get `--natemu-set` (the CLI: run.py and boot.py with --emu natemu, run_io5.py with --backend
    natemu, run_paper.py, and the coldtrip, repmicro and sampler-cost runners, which pass them on to run.py) and which
    nothing (natemu-host, QEMU, the x86 machine); for an older build (a TESTKIT_BENCH_AT round at this plan's base) none
    at all."""
    from testkit.harness import bench
    _, suites = _bench_family()
    switches = [w for kv in bench.PLATFORM_OFF for w in ('--natemu-set', kv)]
    cli, other = set(), set()
    for s in suites.values():
        for name, spec in s.extra['cases'].items():
            a = spec['argv']
            starts_cli = (any(a[i:i + 2] in (['--emu', 'natemu'], ['--backend', 'natemu']) for i in range(len(a)))
                          or any(x.endswith(('run_paper.py', 'coldtrip_report.py', 'repmicro_report.py', 'run_sampler_cost.py')) for x in a))
            got = bench._platform_args(spec, None)
            (cli if starts_cli else other).add(name)
            assert got == (switches if starts_cli else []), (name, got)
            assert bench._platform_args(spec, '6dfd0634') == [], name
            assert not starts_cli or '{host}' not in ' '.join(a), name
    assert {'boot-natemu', 'guest-zstd', 'guest-paper', 'io5-solo'} <= cli
    assert {'micro-natemu', 'compat-tls-natemu', 'mixed-far-natemu', 'guest-zstd-qemu', 'io5-solo32-reference'} <= other
    assert not cli & other


def test_glmark2_cases_get_their_userland_and_the_pinned_qemu():
    """The glmark2 suite's cases name {glmark2_inputs}; its QEMU cases the pinned qemu-system."""
    from testkit.harness import Requirement
    from testkit.harness.bench import HARNESS
    fam, suites = _bench_family()
    reqs = HARNESS.requirements(fam, suites['glmark2'], None)
    assert Requirement('input', 'glmark2-inputs') in reqs and Requirement('artifact', 'qemu-system') in reqs


def test_speedometer_and_the_debug_profiles_get_their_userlands_and_resident():
    """The speedometer suite's cases name {speedometer_inputs} and its QEMU case the pinned qemu-system; the debug suite
    (tier debug) runs the Web Tooling and Speedometer profiles with the `perf` resident and the timing log."""
    from testkit.harness import Requirement
    from testkit.harness.bench import HARNESS
    fam, suites = _bench_family()
    reqs = HARNESS.requirements(fam, suites['speedometer'], None)
    assert Requirement('input', 'speedometer-inputs') in reqs and Requirement('artifact', 'qemu-system') in reqs
    debug = suites['debug']
    assert debug.extra['tier'] == 'debug'
    assert set(debug.extra['cases']) == {'web-tooling-profile', 'speedometer-profile', 'speedometer-profile-warm',
                                         'speedometer-desktop-profile', 'web-tooling-sample', 'speedometer-sample',
                                         'web-tooling-rerun', 'speedometer-pcid-study', 'speedometer-profile-fa-off'}
    reqs = HARNESS.requirements(fam, debug, None)
    assert {Requirement('input', 'web-tooling-inputs'), Requirement('input', 'speedometer-inputs'),
            Requirement('artifact', 'perf-runtime')} <= set(reqs)
    assert {Requirement('artifact', 'profile-runtime'), Requirement('input', 'kernel-symbols')} <= set(reqs)
    for name, spec in debug.extra['cases'].items():
        if name.endswith('-sample'):        # the EL0 sampler, reported by sample_report.py around the runner
            a = spec['argv']
            assert a[:2] == ['python3', 'tests/bench/sample_report.py'] and '{sample_us}' in a, name
            assert spec['launch']['engine']['runtime'] == '{runtime_profile}', name
            assert a[a.index('--image') + 1] == '{out}/userland.cpio' and a[a.index('--profile') + 1] == '{out}/' + name, name
        else:       # the resident is the launch's; --runs implies --perf-log
            assert spec['launch']['engine']['runtime'] in ('{runtime_perf}', '{runtime_pcid}'), name
            assert '--perf-log' in spec['argv'] or '--runs' in spec['argv'], name
    # Only the -warm cases keep a compile cache; every other case runs with the runner's default, off.
    warm = {c for s in (suites['speedometer'], debug) for c, spec in s.extra['cases'].items()
            if '--compile-cache' in spec['argv'] and spec['argv'][spec['argv'].index('--compile-cache') + 1] == 'warm'}
    assert warm == {'speedometer-natemu-warm', 'speedometer-profile-warm'}
    # Only the desktop profile and the web-tooling rerun (as the owner's desktop boots) run with the guest's mitigations on
    # and natemu's speculation barriers; speedometer-natemu-pti has the mitigations on (pti=on) without the barriers.
    def opt(spec, flag): a = spec['argv']; return a[a.index(flag) + 1] if flag in a else None
    on = {c for s in (suites['speedometer'], debug) for c, spec in s.extra['cases'].items() if opt(spec, '--mitigations') not in (None, 'off')}
    assert on == {'speedometer-desktop-profile', 'web-tooling-rerun', 'speedometer-natemu-pti'}
    barriers = {c for s in (suites['speedometer'], debug) for c, spec in s.extra['cases'].items()
                if spec.get('launch', {}).get('engine', {}).get('speculation_barriers')}
    assert barriers == {'speedometer-desktop-profile', 'web-tooling-rerun'}


def test_a_bench_at_round_runs_the_profiling_residents_of_its_revision(monkeypatch, tmp_path):
    """TESTKIT_BENCH_AT: {runtime_perf} and {runtime_profile} are the revision's residents (artifacts.runtime_at), as
    its host and fexc; without it, this checkout's."""
    from types import SimpleNamespace
    from testkit.harness import bench
    from testkit import resources
    monkeypatch.setattr(artifacts, 'perf_runtime', lambda: tmp_path / 'perf-here')
    monkeypatch.setattr(artifacts, 'profile_runtime', lambda: tmp_path / 'profile-here')
    monkeypatch.setattr(artifacts, 'runtime_at', lambda rev, kind: tmp_path / f'{kind}-at-{rev}')
    monkeypatch.setattr(resources, 'fetch', lambda name: tmp_path / name)
    n = SimpleNamespace(stub='n', runtime='r', host='h', entry='e')
    spec = {'argv': ['x', '{runtime_perf}', '{runtime_profile}']}
    here = bench.HARNESS._values(spec, tmp_path, n, 'f')
    at = bench.HARNESS._values(spec, tmp_path, n, 'f', rev='0c962ff4')
    assert (here['runtime_perf'], here['runtime_profile']) == (tmp_path / 'perf-here', tmp_path / 'profile-here')
    assert (at['runtime_perf'], at['runtime_profile']) == (tmp_path / 'perf-runtime-at-0c962ff4', tmp_path / 'profile-runtime-at-0c962ff4')


def test_bench_launch_needs_a_build_with_crates_launch(tmp_path, monkeypatch):
    """A bench case with a launch table in a TESTKIT_BENCH_AT round at a revision before crates/launch/ is a collection
    error: that build cannot read the format. Without a launch table the old build runs as before."""
    from testkit import family, paths
    from testkit.harness import bench
    repo = tmp_path / 'repo'; repo.mkdir()
    git = lambda *a: subprocess.run(['git', '-C', str(repo), *a], check=True, capture_output=True, text=True).stdout.strip()
    git('init', '-q'); (repo / 'README').write_text('x')
    commit = lambda m: (git('add', '-A'), git('-c', 'user.name=t', '-c', 'user.email=t@t', 'commit', '-q', '-m', m), git('rev-parse', 'HEAD'))[-1]
    old = commit('before crates/launch')
    (repo / 'crates/launch').mkdir(parents=True); (repo / 'crates/launch/Cargo.toml').write_text('[package]\n')
    new = commit('crates/launch')
    monkeypatch.setattr(paths, 'repo_root', lambda: repo)
    d = tmp_path / 'tests' / 'b'; d.mkdir(parents=True)
    (d / 'family.toml').write_text(f'''[family]
name = "b"
[[suite]]
name = "s"
kind = "bench"
harness = "bench"
[suite.cases.launch]
argv = ["python3", "x.py", "--launch", "{{launch}}"]
launch = {{ machine = {{ vcpus = 1 }} }}
[suite.cases.plain]
argv = ["python3", "x.py"]
''')
    fam = family.load(d / 'family.toml'); s = fam.suite('s')
    place, v = family.Placement(True), family.Variant(())
    monkeypatch.delenv(bench.AT_ENV, raising=False)
    assert bench.HARNESS.launch_error(fam, s, 'launch', v, place) is None
    monkeypatch.setenv(bench.AT_ENV, old)                       # a baseline round at a revision before crates/launch
    assert 'a build before crates/launch cannot read this launch format' in bench.HARNESS.launch_error(fam, s, 'launch', v, place)
    assert bench.HARNESS.launch_error(fam, s, 'plain', v, place) is None
    monkeypatch.setenv(bench.AT_ENV, new)
    assert bench.HARNESS.launch_error(fam, s, 'launch', v, place) is None
