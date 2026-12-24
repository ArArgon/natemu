"""testkit.settings: the layers of a natemu's settings, and `run --set`: what it changes and what refuses it."""
import json
import os
import pathlib
import subprocess
import sys
import tomllib
from types import SimpleNamespace as NS

import pytest

from testkit import __main__, cli, family, launch, launchfile, program_harness, settings, uses
from testkit.harness import campaign, driver as driver_harness, programs
from testkit.launchfile import LaunchFile


@pytest.fixture
def run():
    """Sets this process's `--set`: run('KEY=V', ...)."""
    before = settings.RUN
    def make(*sets): settings.use(tuple(map(settings.parse_set, sets)))
    make()
    yield make
    settings.use(before)


def _case(suite=None, own=None, variant=(), placement=None, defaults=None):
    """(table, fixed keys) of a case, rendered."""
    v = family.Variant(tuple(variant))
    table, fixed = settings.for_case(NS(launch=suite or {}), {'launch': own or {}}, v, placement or {}, defaults)
    return launchfile.render(table, {'compile_cache': '/cc'}, launchfile.matrix_values(v)), fixed


# --- the launches of today's tests ---

def _before(suite, spec, placement):
    """The launch table as testkit built it before testkit.settings (launchfile.case_launch at 6d80edfb)."""
    own = spec.get('launch') or {}
    if not suite.launch and not own: return None
    table = launchfile.merge(launchfile.merge({'engine': {'compile_cache': '{compile_cache}'}}, suite.launch), own)
    return launchfile.merge(table, launchfile._nest(placement))


def test_every_case_launches_natemu_with_the_settings_it_had(run, monkeypatch):
    """Over every family.toml, every variant, on a Mac with AFP (hidden where a variant asks) and one without: the resolved
    settings are those the harness passed before testkit.settings."""
    monkeypatch.setattr(campaign.artifacts, 'natemu', lambda: NS(runtime='rt'))
    monkeypatch.setattr(campaign.artifacts, 'fexc', lambda: 'fexc')
    seen = {'table': 0, 'none': 0, 'bench': 0, 'program': 0, 'campaign': 0}
    for fam in family.families():
        for s in fam.suites:
            h = family.harness_for(fam, s)
            for v in family.expand(s):
                for afp in (True, False):
                    place = family.placement(v, NS(features={'afp': afp}))
                    hidden = place.natemu_settings()
                    if not place.runnable: continue
                    if isinstance(h, programs.Programs):
                        old = {**({'engine.fp': v.get('engine.fp')} if v.get('engine.fp') else {}), **hidden}
                        now, _ = h.settings(v, place)
                        assert launch.sets(settings.flat(now)) == launch.sets(old), (fam.name, s.name, v.id)
                        assert not s.launch and h.launch_error(fam, s, 'x', v, place) is None
                        seen['program'] += 1; continue
                    if isinstance(h, campaign.Campaign):
                        old = dict(hidden, **({'engine.fp': v.get('engine.fp')} if v.get('engine.fp') else {}),
                                   **({'debug.translation.tier0': v.get('debug.translation.tier0')} if v.get('debug.translation.tier0') is not None else {}),
                                   **({'debug.translation.check_reuse': True} if s.extra.get('check_reuse') else {}))
                        got, _ = h.settings(s, v, place)
                        a, b = (campaign.launch('i', s.name, 'p', int(v.get('machine.vcpus', 4)), 's', 'k', (), x).table for x in (old, got))
                        assert b == a, (fam.name, s.name, v.id)
                        assert not s.launch and h.launch_error(fam, s, 'part-0', v, place) is None
                        seen['campaign'] += 1; continue
                    for name, spec in s.extra.get('cases', {}).items():
                        where = f'{fam.name}/{s.name}/{name}[{v.id}]'
                        old, defaults = _before(s, spec, hidden), {}
                        if s.kind == 'bench' and old:
                            defaults = driver_harness.defaults(s)
                            for key in driver_harness.PLATFORM_KEYS:                   # was: `--set` words, unless the table says otherwise
                                if LaunchFile(old).get(key) is None: LaunchFile(old).set(key, False)
                            seen['bench'] += 1
                        now = settings.for_case(s, spec, v, hidden, defaults)
                        assert (now and now[0]) == old, where
                        if hasattr(h, 'launch_error'): assert h.launch_error(fam, s, name, v, place) is None, where
                        seen['table' if old else 'none'] += 1
    assert seen['table'] > 300 and seen['bench'] > 50 and seen['program'] > 20 and seen['campaign'] > 15 and seen['none'], seen


# --- the layers ---

def test_each_layer_wins_over_the_one_before(run):
    """framework < suite < case < what the driver sets for a VM (on the launch, or as words) < --set."""
    run('debug.pcid.slots=6', 'machine.ram=4G', 'debug.run.inspect=on')
    table, _ = _case({'machine': {'ram': '1G', 'vcpus': 1}, 'debug': {'pcid': {'slots': 1}}}, {'machine': {'vcpus': 2, 'pvpanic': True}},
                     defaults={'machine': {'pvpanic': False, 'ps2': False}})
    LaunchFile(table).set('machine.ram', '2G').set('machine.smbios', True).set('debug.run.inspect', False)
    words = settings.apply(table, launch.sets({'debug.run.watchdog': 5, 'debug.pcid.slots': 3}))
    assert settings.flat(table) == {'engine.compile_cache': '/cc', 'machine.pvpanic': True, 'machine.ps2': False, 'machine.smbios': True,
                                    'machine.ram': '4G', 'machine.vcpus': 2, 'debug.pcid.slots': 6, 'debug.run.inspect': True}
    assert words == ['--set', 'debug.run.watchdog=5']


def test_the_variant_and_the_placement_are_fixed(run):
    def why(suite, **kw): return settings.error(*_case(suite, **kw))
    fp = dict(suite={'engine': {'fp': '{fp}'}}, variant=[('engine.fp', 'accurate')])
    run('engine.fp=fast'); assert why(**fp) == '--set engine.fp=fast: engine.fp = accurate is fixed by the variant'
    run('engine.fp=accurate'); assert why(**fp) is None
    hidden = dict(suite={'machine': {'vcpus': 1}}, placement={'debug.translation.hide_features': ['afp']})
    for a in ('debug.translation.hide_features=sha', 'debug.translation=1'):        # the key itself, the table it is in
        run(a); assert 'fixed by the placement' in why(**hidden)
    run('debug.translation.hide_features=afp', 'machine.vcpus=2'); assert why(**hidden) is None


def test_a_campaigns_and_a_program_suites_variant_is_fixed_too(run):
    hidden = family.Placement(True, (('debug.translation.hide_features', ('afp',)),))
    for h, v in ((campaign.HARNESS, (('machine.vcpus', 4), ('engine.fp', 'fast'))), (programs.HARNESS, (('engine.fp', 'fast'),))):
        why = lambda *sets: run(*sets) or h.launch_error(None, NS(name='s', extra={}), 'part-0', family.Variant(v), hidden)
        for key, _ in v: assert 'is fixed by the variant' in why(f'{key}={dict(v, **{"machine.vcpus": 2, "engine.fp": "accurate"})[key]}')
        assert 'is fixed by the placement' in why('debug.translation.hide_features=sha')
        assert why(*(f'{k}={x}' for k, x in v), 'debug.translation.hide_features=afp', 'debug.pcid.slots=2') is None


def test_a_set_for_a_device_waits_for_the_driver_to_add_it(run):
    run('disk.root.bus=sata')
    table, fixed = _case({'machine': {'vcpus': 1}})
    assert settings.error(table, fixed, final=False) is None and 'disk' not in table        # the case's launch file: not there yet
    with pytest.raises(settings.SettingsError, match='no such device'): settings.apply(table)
    table['disk'] = [{'id': 'root', 'path': '/a'}]
    settings.apply(table)
    assert table['disk'] == [{'id': 'root', 'path': '/a', 'bus': 'sata'}]


def test_a_key_under_a_single_value_is_refused(run):
    run('machine.ram.size=1')
    assert 'already a single value' in settings.error(*_case({'machine': {'ram': '1G'}}))


def test_parse_set():
    p = settings.parse_set
    assert p('machine.ram=2G').value == '2G' and p('debug.pcid.slots=2').value == 2 and p('machine.ps2=false').value is False
    s = p('boot.kernel.cmdline=a=b c:d')
    assert (s.key, s.value) == ('boot.kernel.cmdline', 'a=b c:d')
    for bad in ('machine.ram', 'ram=2', '=x', 'vm:machine.vcpus=1', 'boot.kernel.cmdline+=x'):
        with pytest.raises(settings.SettingsError): p(bad)


def test_a_key_given_twice_is_refused(run):
    with pytest.raises(settings.SettingsError, match='gives machine.ram twice'): settings.configure(['machine.ram=1G', 'machine.ram=2G'])


def test_params(run):
    run('param.sample_us=100')
    assert settings.params({'sample_us': '250'}) == {'sample_us': '100'}
    with pytest.raises(settings.SettingsError, match='no parameter sample_us'): settings.params({'part_args': None})
    table, _ = _case({'machine': {'vcpus': 1}})
    settings.apply(table)
    assert 'param' not in table                                 # a parameter is no setting of natemu


# --- where a natemu starts ---

def test_set_wins_at_every_start(run, tmp_path):
    """A driver changed its launch file, then starts natemu-host (run-program, boot-linux) and natemu, here and from another process."""
    run('machine.vcpus=4', 'debug.pcid.slots=1')
    f = LaunchFile({'machine': {'vcpus': 1}, 'engine': {'compile_cache': 'off'}}).set('boot.kernel.cmdline', 'x').save(tmp_path / 'two.toml')
    want, run_words = ({'machine': {'vcpus': 4}, 'debug': {'pcid': {'slots': 1}}, 'engine': {'compile_cache': 'off'}, 'boot': {'kernel': {'cmdline': 'x'}}},
                       ['--set', 'machine.vcpus=4', '--set', 'debug.pcid.slots=1'])
    cmd = program_harness.command('host', 'rt', 'fexc', 'p', tmp_path / 'b', f, launch.sets({'debug.pool.enabled': True, 'debug.pcid.slots': 3}), ['1'])
    assert cmd[:10] == ['host', '--config', str(f), '--set', 'debug.pool.enabled=true', *run_words, 'rt'] and cmd[-1] == '1'
    fake = tmp_path / 'fake'
    fake.write_text(f'#!{sys.executable}\nimport sys; print(" ".join(sys.argv))\n'); fake.chmod(0o755)
    assert program_harness.boot_linux(fake, 'rt', f).stdout.split()[1:] == ['--config', str(f), *run_words, 'rt', 'boot-linux']
    code = 'import pathlib, sys\nfrom testkit.launch import Natemu\nwith Natemu(sys.argv[1], pathlib.Path(sys.argv[2]), sys.argv[3]) as vm: vm.wait(20)'
    with launch.Natemu(fake, f, tmp_path / 'here') as vm: vm.wait(20)
    subprocess.run([sys.executable, '-c', code, fake, f, tmp_path / 'there'], check=True, cwd=pathlib.Path(settings.__file__).parents[1])
    for d in ('here', 'there'):
        got = tomllib.loads((tmp_path / d / 'launch.toml').read_text())
        assert got.pop('serial') and got == want


def test_values_reach_natemu_host_as_its_set_takes_them(run):
    run('debug.translation.tier0=off', 'debug.translation.hide_features=["afp", "sha"]', 'machine.ram=0x100000', 'param.x=1')
    assert settings.over()[1::2] == ['debug.translation.tier0=off', 'debug.translation.hide_features=afp,sha', 'machine.ram=1048576']


def test_natemu_test_takes_no_set_from_its_environment(run, monkeypatch):
    """`lock` would write the checks of a case with that setting."""
    run('param.level=2')
    monkeypatch.setattr(cli, 'dispatch', lambda command, args: (settings.RUN, os.environ[settings.PASSED_ON]))
    assert __main__.main(['lock', 'tests/fp']) == ((), '[]')


def test_a_run_without_set_starts_from_the_files_as_they_are(run, tmp_path):
    f = LaunchFile({'machine': {'vcpus': 1}}).save(tmp_path / 'launch.toml')
    words = launch.sets({'debug.pcid.slots': 2})
    assert program_harness.command('h', 'r', 'f', 'p', tmp_path / 'w', f, words) == \
        ['h', '--config', str(f), *words, 'r', 'run-program', 'f', 'p', str(tmp_path / 'w')]


# --- whole runs ---

HARNESS = '''
import pathlib
from testkit import launchfile, runloop, settings
from testkit.harness import CaseResult
from testkit.launch import Natemu

class Fake:
    """One case that boots a stand-in natemu and tells which vCPUs its launch file had."""
    def cases(self, fam, suite): return ["plain"]
    def launch_error(self, fam, suite, case, variant, place):
        try: settings.params({})
        except settings.SettingsError as e: return str(e)
        return launchfile.collection_error(suite, {}, variant, {}, set())
    def run(self, batch, config):
        out = {}
        for it in batch:
            d = runloop.run_dir(config) / it.case
            table, _ = settings.for_case(it.suite, {}, it.variant, {})
            f = launchfile.write(launchfile.render(table, {"compile_cache": "off"}, {}), d / "launch.toml")
            with Natemu(pathlib.Path(__file__).parent / "natemu", f, d / "boot-1") as vm: vm.wait(20)
            out[it.nodeid] = CaseResult("passed" if vm.exit_status == 0 else "failed", vm.stderr())
        return out
'''


@pytest.fixture
def fam(pytester, monkeypatch, tmp_path):
    d = pytester.path / 'tests' / 'f'; d.mkdir(parents=True)
    (d / 'family.toml').write_text('[family]\nname = "f"\n[[suite]]\nname = "s"\nkind = "judged"\nharness = "h.py:Fake"\nbatch = 8\n'
                                   '[suite.launch]\nmachine = { vcpus = 1 }\n')
    (d / 'h.py').write_text(HARNESS)
    (d / 'natemu').write_text('#!/bin/sh\nexit 0\n'); (d / 'natemu').chmod(0o755)
    monkeypatch.setenv('NATEMU_TEST_CORES', '4,0'); monkeypatch.setenv('NATEMU_TEST_WINDOW', '600,0')

    def go(*a):
        go.n += 1
        monkeypatch.setenv('TESTKIT_RUN_DIR', str(tmp_path / f'run-{go.n}'))
        return pytester.runpytest_subprocess('-p', 'testkit.plugin', *a, 'tests')
    go.n = 0
    return go


def test_a_run_with_set_is_an_experiment(fam, tmp_path):
    r = fam('--set', 'machine.vcpus=2'); out = r.stdout.str()
    assert r.ret == 0 and 'an experiment, not as shipped: --set=machine.vcpus=2' in out, out
    vm = lambda n: tomllib.loads((tmp_path / f'run-{n}/plain/boot-1/launch.toml').read_text())['machine']
    asked = lambda n: json.loads((tmp_path / f'run-{n}/coverage.json').read_text())['settings']
    assert vm(1) == {'vcpus': 2} and asked(1) == ['--set=machine.vcpus=2']
    assert fam().ret == 0 and vm(2) == {'vcpus': 1} and asked(2) == []


def test_a_set_the_case_would_ignore_is_refused(fam, pytester):
    r = fam('--set', 'param.nonsense=1'); out = r.stdout.str()
    assert r.ret == 1 and 'passed' not in out.splitlines()[-1] and 'has no parameter nonsense' in out, out
    h = pytester.path / 'tests/f/h.py'
    h.write_text(h.read_text().replace('def launch_error', 'def no_launch_error'))
    for a in ('param.nonsense=1', 'machine.vcpus=2'):
        r = fam('--set', a); out = r.stdout.str()
        assert r.ret == 1 and f'--set {a}: this test has no launch and no parameters' in out, out
    assert fam().ret == 0


def test_every_harness_refuses_a_set_it_cannot_apply(run):
    """Over every suite: a parameter no test has, and for a driver's case without a natemu of its own, a setting of natemu."""
    seen = {'param': 0, 'no natemu': 0}
    for fam in family.families():
        for s in fam.suites:
            h = family.harness_for(fam, s)
            if not hasattr(h, 'launch_error'): continue
            for v in family.expand(s):
                place = family.placement(v, NS(features={'afp': True}))
                for c in s.extra['cases'] if s.driver else h.cases(fam, s)[:1]:
                    why = lambda *a: run(*a) or h.launch_error(fam, s, c, v, place) or ''
                    assert 'no parameter nonsense' in why('param.nonsense=1'), (fam.name, s.name, c, v.id); seen['param'] += 1
                    if s.driver and not driver_harness.NATEMU_BUILDS & set(uses.declared(s, c)):
                        assert 'starts no natemu' in why('debug.pcid.slots=2'), (fam.name, s.name, c, v.id); seen['no natemu'] += 1
    assert seen['param'] > 300 and seen['no natemu'] > 20, seen


def test_the_gate_and_recording_refuse_a_set(fam, monkeypatch):
    a = '--set', 'machine.vcpus=2'
    r = fam('--gate', *a)
    assert r.ret == 4 and 'the gate runs every test as shipped' in r.stderr.str()
    with pytest.raises(SystemExit, match='as shipped'): cli.with_default_tier(['--gate', *a])
    with pytest.raises(SystemExit, match='recorded with the shipped'): cli.cmd_lock(['tests/fp', *a])
    monkeypatch.setenv('TESTKIT_PART_ARGS', 'stress:scale=1')           # a run that ignored it would quietly be the small one
    assert '--set param.part_args=' in fam().stderr.str()
    monkeypatch.delenv('TESTKIT_PART_ARGS')
    monkeypatch.setenv('TESTKIT_SEED_ANSWERS', '1')
    assert fam('--set', 'machine.vcpus=2').ret == 4


def test_a_run_with_other_settings_covers_nothing(tmp_path, monkeypatch):
    from testkit import plugin
    monkeypatch.setattr(plugin, '_commit', lambda: 'c')
    for name, words in (('shipped', []), ('other', ['--set=machine.vcpus=2'])):
        (tmp_path / name).mkdir()
        (tmp_path / name / 'coverage.json').write_text(json.dumps({'commit': 'c', 'settings': words, 'items': {name: 'passed'}}))
    config = NS(getoption=lambda k, *a: {'with_run': [tmp_path / 'shipped', tmp_path / 'other'], 'complete': tmp_path / 'other'}.get(k))
    assert plugin.covered_elsewhere(NS(config=config)) == {'shipped'}
    with pytest.raises(pytest.UsageError, match='not as shipped'): plugin.run_to_complete(config)


def test_the_settings_are_in_the_key_of_a_stored_result(run, monkeypatch, tmp_path):
    monkeypatch.setattr(programs.artifacts, 'fexc', lambda: tmp_path / 'fexc')
    it = NS(case='c', variant=family.Variant(()), place=family.Placement(True))

    def key():
        table, _ = programs.HARNESS.settings()
        settings.apply(table)
        return programs.Programs._reuse_key(NS(key='k'), {}, it, launch.sets(settings.flat(table)))
    plain = key()
    run('debug.pcid.slots=2')
    assert key() != plain
