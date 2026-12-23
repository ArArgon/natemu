import os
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
    from testkit import uses
    fam, suites = _bench_family()
    boots = {n for c in suites['bench-run'].extra['cases'] for n in uses.declared(suites['bench-run'], c)}
    assert 'bench-image' in boots and not {'io5-inputs', 'paper-inputs'} & boots
    paper = {n for c in suites['paper'].extra['cases'] for n in uses.declared(suites['paper'], c)}      # for the same reason
    assert {'io5-inputs', 'paper-inputs'} <= paper and 'bench-image' not in paper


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



def test_only_a_case_that_times_nothing_here_is_not_exclusive():
    """Every benchmark takes the machine alone, except the references whose VM runs on another machine, the censuses (counts)
    and the readings of a firmware boot's log."""
    from testkit.family import harness_for
    fam, suites = _bench_family()
    needs = {c: harness_for(fam, s).case_needs(fam, s, c) for s in suites.values() if s.kind == 'bench' for c in s.extra['cases']}
    shared = {c for c, n in needs.items() if not n.exclusive}
    elsewhere = {'io5-solo32-reference', 'guest-switch-reference', 'glmark2-kvm', 'glmark2-kvm-sse41', 'speedometer-kvm', 'desktop-kde-kvm'}
    assert {c for c in shared if not c.endswith('-census') and not c.startswith('fw-boot-analyze-')} == elsewhere
    assert all(needs[c].cores == 1 for c in elsewhere)
    assert elsewhere <= {c for s in suites.values() for c, x in s.extra['cases'].items() if x.get('seed_only')}


def test_a_case_may_set_its_own_timeout():
    """io5-solo32-qemu has a time of its own beside the io5 suite's 7200 s: the run loop asks the harness for the case's."""
    from testkit.family import harness_for
    fam, suites = _bench_family()
    h = harness_for(fam, suites['io5'])
    assert h.case_timeout(fam, suites['io5'], 'io5-solo32-qemu') == 3900
    assert h.case_timeout(fam, suites['io5'], 'io5-solo') == suites['io5'].timeout == 7200


def test_platform_off_is_a_text_check_of_the_build_source_tree(tmp_path):
    """Platform-devices plan, Task 5: the three switches for a source tree whose crates/cli/src/config.rs names
    `machine.ps2`, none for one without (an older build refuses an unknown --set key); the worktree for this checkout's
    build, a commit for TESTKIT_BENCH_AT and a case's baseline."""
    from testkit.harness import driver
    three = ['machine.pvpanic', 'machine.smbios', 'machine.ps2']
    cfg = tmp_path / 'tree' / 'crates/cli/src/config.rs'
    assert driver.platform_off(root=tmp_path / 'tree') == []                     # no config.rs at all
    cfg.parent.mkdir(parents=True); cfg.write_text('const KEYS: &[&str] = &["machine.vcpus", "machine.ram"];\n')
    assert driver.platform_off(root=tmp_path / 'tree') == []
    cfg.write_text('const KEYS: &[&str] = &["machine.vcpus", "machine.pvpanic", "machine.smbios", "machine.ps2"];\n')
    assert driver.platform_off(root=tmp_path / 'tree') == three
    repo = tmp_path / 'repo'; f = repo / 'crates/cli/src/config.rs'; f.parent.mkdir(parents=True)
    git = lambda *a: subprocess.run(['git', '-C', str(repo), *a], check=True, capture_output=True, text=True).stdout.strip()
    git('init', '-q'); (repo / 'README').write_text('x')
    commit = lambda m: (git('add', '-A'), git('-c', 'user.name=t', '-c', 'user.email=t@t', 'commit', '-q', '-m', m), git('rev-parse', 'HEAD'))[-1]
    old = commit('no config.rs')
    f.write_text('"machine.vcpus"\n'); without = commit('config.rs without the key')
    f.write_text('"machine.vcpus"\n"machine.pvpanic"\n"machine.smbios"\n"machine.ps2"\n'); keyed = commit('the keys')
    f.write_text('"machine.vcpus"\n')                                            # the worktree differs from HEAD
    assert [driver.platform_off(r, repo) for r in (old, without, keyed)] == [[], [], three]
    assert driver.platform_off(None, repo) == []
    # This repository: the checkout has the keys; older commits (ecec5d77, this plan's base) do not.
    assert driver.platform_off() == three
    assert driver.platform_off('ecec5d77') == [] and driver.platform_off('6dfd0634') == []


def test_platform_off_is_per_key(tmp_path):
    """Review of Task 5: a tree with only some of the keys (this branch's own commits before the 8042: pvpanic from
    5fa3b5d1, SMBIOS from 796f9d7a, each on by default) gets those devices switched off, and only those."""
    from testkit.harness import driver
    cfg = tmp_path / 'crates/cli/src/config.rs'; cfg.parent.mkdir(parents=True)
    cfg.write_text('"machine.vcpus",\n"machine.pvpanic",\n')
    assert driver.platform_off(root=tmp_path) == ['machine.pvpanic']
    cfg.write_text('"machine.vcpus",\n"machine.pvpanic",\n"machine.smbios",\n')
    assert driver.platform_off(root=tmp_path) == ['machine.pvpanic', 'machine.smbios']
    cfg.write_text('"machine.smbios", "machine.ps2"\n')
    assert driver.platform_off(root=tmp_path) == ['machine.smbios', 'machine.ps2']
    # This branch's history: Task 1 (pvpanic), Task 3 (and SMBIOS), Task 4 (and the 8042).
    assert driver.platform_off('5fa3b5d1') == ['machine.pvpanic']
    assert driver.platform_off('831593ad') == ['machine.pvpanic', 'machine.smbios']
    assert driver.platform_off('bbfed815') == list(driver.PLATFORM_KEYS)


def test_a_benchmark_gets_the_switches_under_its_launch(monkeypatch):
    """The platform devices are off under a benchmark's launch table and in no other test's; for an older build (a
    TESTKIT_BENCH_AT round at the platform devices' base) nothing is set."""
    from testkit.harness import driver
    _, suites = _bench_family()
    off = {'machine': {'pvpanic': False, 'smbios': False, 'ps2': False}}
    monkeypatch.delenv('TESTKIT_BENCH_AT', raising=False)
    for s in suites.values(): assert driver.defaults(s) == (off if s.kind == 'bench' else {}), s.name
    monkeypatch.setenv('TESTKIT_BENCH_AT', '6dfd0634')
    for s in suites.values(): assert driver.defaults(s) == {}, s.name


def test_the_guest_userland_benchmarks_get_their_userland_and_the_pinned_qemu():
    """Each case names its suite's userland, each QEMU case the pinned qemu-system."""
    from testkit import uses
    _, suites = _bench_family()
    for name in ('glmark2', 'speedometer'):
        for c, spec in suites[name].extra['cases'].items():
            have = uses.declared(suites[name], c)
            assert f'{name}-inputs' in have and ('qemu-system' in have) == (spec['params']['emu'].startswith('qemu')), c


def test_the_debug_profiles_get_their_userlands_and_resident():
    """The debug suite (tier debug) runs the Web Tooling and Speedometer profiles with the `perf` resident and the timing log."""
    from testkit import uses
    _, suites = _bench_family()
    debug = suites['debug']
    assert debug.extra['tier'] == 'debug'
    assert set(debug.extra['cases']) == {'web-tooling-profile', 'speedometer-profile', 'speedometer-profile-warm',
                                         'speedometer-desktop-profile', 'web-tooling-sample', 'speedometer-sample',
                                         'web-tooling-rerun', 'speedometer-pcid-study', 'speedometer-profile-fa-off'}
    for name, spec in debug.extra['cases'].items():
        have, p, resident = uses.declared(debug, name), spec['params'], spec['launch']['engine']['runtime']
        assert ('web-tooling-inputs' if name.startswith('web') else 'speedometer-inputs') in have, name
        if name.endswith('-sample'):        # the EL0 sampler, then sample_report.py's report
            assert p['sample_us'] and resident == '{runtime_profile}' and {'profile-runtime', 'kernel-symbols'} <= set(have), name
        else:       # the resident is the launch's; `runs` implies the timing log
            assert (p.get('perf_log') or p.get('runs')) and resident in ('{runtime_perf}', '{runtime_pcid}'), name
            assert {'{runtime_perf}': 'perf-runtime', '{runtime_pcid}': 'pcid-runtime'}[resident] in have, name
    # Only the -warm cases keep a compile cache; every other case runs with the runner's default, off.
    both = {c: spec for s in (suites['speedometer'], debug) for c, spec in s.extra['cases'].items()}
    assert {c for c, x in both.items() if x['params'].get('compile_cache') == 'warm'} == {'speedometer-natemu-warm', 'speedometer-profile-warm'}
    # Only the desktop profile and the web-tooling rerun (as the owner's desktop boots) run with the guest's mitigations on
    # and natemu's speculation barriers; speedometer-natemu-pti has the mitigations on (pti=on) without the barriers.
    assert {c for c, x in both.items() if x['params'].get('mitigations') not in (None, 'off')} == \
        {'speedometer-desktop-profile', 'web-tooling-rerun', 'speedometer-natemu-pti'}
    assert {c for c, x in both.items() if x.get('launch', {}).get('engine', {}).get('speculation_barriers')} == \
        {'speedometer-desktop-profile', 'web-tooling-rerun'}


def test_bench_launch_needs_a_build_with_crates_launch(tmp_path, monkeypatch):
    """A bench case with a launch table in a TESTKIT_BENCH_AT round at a revision before crates/launch/ is a collection
    error: that build cannot read the format."""
    from testkit import family, paths
    from testkit.harness.driver import HARNESS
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
driver = "x:X"
[suite.cases.launch]
launch = {{ machine = {{ vcpus = 1 }} }}
''')
    fam = family.load(d / 'family.toml'); s = fam.suite('s')
    place, v = family.Placement(True), family.Variant(())
    monkeypatch.delenv('TESTKIT_BENCH_AT', raising=False)
    assert HARNESS.launch_error(fam, s, 'launch', v, place) is None
    monkeypatch.setenv('TESTKIT_BENCH_AT', old)                       # a baseline round at a revision before crates/launch
    assert 'a build before crates/launch cannot read this launch format' in HARNESS.launch_error(fam, s, 'launch', v, place)
    monkeypatch.setenv('TESTKIT_BENCH_AT', new)
    assert HARNESS.launch_error(fam, s, 'launch', v, place) is None
