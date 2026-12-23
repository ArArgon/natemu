"""testkit.settings: the layers of a natemu's settings, --set, and what a run says it ran with."""
import json
import pathlib
import sys
import tomllib
from types import SimpleNamespace as NS

import pytest

from testkit import cli, family, launch, launchfile, program_harness, settings
from testkit.harness import campaign, driver as drivers, programs
from testkit.launchfile import LaunchFile

CC = {'engine.compile_cache': '{compile_cache}'}


@pytest.fixture
def run(monkeypatch):
    """Sets this process's run: run('KEY=V', ...)."""
    def make(*sets):
        monkeypatch.setattr(settings, 'RUN', settings.Run(tuple(map(settings.parse_set, sets))))
    make()
    return make


def _case(suite=None, own=None, variant=(), placement=None, defaults=None, **kw):
    return settings.for_case(NS(launch=suite or {}), {'launch': own or {}}, family.Variant(tuple(variant)), placement or {}, defaults, **kw)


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
                        old = {'engine.compile_cache': '/cc', **({'engine.fp': v.get('engine.fp')} if v.get('engine.fp') else {}), **hidden}
                        now = h.settings('/cc', v, place).resolve('x')
                        assert launch.sets(settings.flat(now.table)) == launch.sets(old), (fam.name, s.name, v.id)
                        assert not s.launch and h.launch_error(fam, s, 'x', v, place) is None
                        seen['program'] += 1; continue
                    if isinstance(h, campaign.Campaign):
                        old = dict(hidden, **({'engine.fp': v.get('engine.fp')} if v.get('engine.fp') else {}),
                                   **({'debug.translation.check_reuse': True} if s.extra.get('check_reuse') else {}))
                        got, owner = h.settings(s, v, place)
                        a, b = (campaign.launch('i', s.name, 'p', int(v.get('machine.vcpus', 4)), 's', 'k', (), x).table for x in (old, got))
                        assert settings.Case.of(b, owner).resolve('x').table == a, (fam.name, s.name, v.id)
                        assert not s.launch and h.launch_error(fam, s, 'part-0', v, place) is None
                        seen['campaign'] += 1; continue
                    for name, spec in s.extra.get('cases', {}).items():
                        where = f'{fam.name}/{s.name}/{name}[{v.id}]'
                        old, defaults = _before(s, spec, hidden), {}
                        if s.kind == 'bench' and old:
                            defaults = drivers.defaults(s)
                            for key in drivers.PLATFORM_KEYS:                   # was: `--set` words, unless the table says otherwise
                                if LaunchFile(old).get(key) is None: LaunchFile(old).set(key, False)
                            seen['bench'] += 1
                        now = settings.for_case(s, spec, v, hidden, defaults)
                        assert (now and now.resolve('x').table) == old, where
                        if hasattr(h, 'launch_error'): assert h.launch_error(fam, s, name, v, place) is None, where
                        seen['table' if old else 'none'] += 1
    assert seen['table'] > 300 and seen['bench'] > 50 and seen['program'] > 20 and seen['campaign'] > 15 and seen['none'], seen


# --- the layers ---

def test_each_layer_wins_over_the_one_before(run):
    run('debug.pcid.slots=6', 'machine.ram=4G')
    c = _case({'machine': {'ram': '1G', 'vcpus': 1}, 'debug': {'pcid': {'slots': 1}}}, {'machine': {'vcpus': 2}, 'debug': {'pcid': {'slots': 2}}},
              defaults={'machine': {'pvpanic': False}})
    r = c.resolve('vm', launch.sets({'debug.run.watchdog': 5, 'debug.pcid.slots': 3}))
    assert settings.flat(r.table) == {**CC, 'machine.pvpanic': False, 'machine.ram': '4G', 'machine.vcpus': 2, 'debug.pcid.slots': 6}
    assert r.words == ['--set', 'debug.run.watchdog=5']
    assert r.owner == {'engine.compile_cache': 'framework', 'machine.pvpanic': 'framework', 'machine.ram': '--set', 'machine.vcpus': 'case',
                       'debug.pcid.slots': '--set'}
    assert r.beaten == {'machine.ram': ['1G', 'suite'], 'debug.pcid.slots': ['3', 'vm']}


def test_without_a_set_nothing_is_touched(run):
    c = _case({'machine': {'vcpus': 1}})
    r = c.resolve('vm', ['--set', 'machine.vcpus=2'])
    assert r.table == c.base and r.words == ['--set', 'machine.vcpus=2'] and not c.changed


def test_the_variant_and_the_placement_are_fixed(run):
    fp = [('engine.fp', 'accurate')]
    run('engine.fp=fast')
    c = _case({'engine': {'fp': '{fp}'}}, variant=fp)
    assert settings.error(c, family.Variant(tuple(fp))) == '--set engine.fp=fast: engine.fp = accurate is fixed by the variant'
    run('engine.fp=accurate')
    assert settings.error(_case({'engine': {'fp': '{fp}'}}, variant=fp), family.Variant(tuple(fp))) is None
    run('debug.translation.hide_features=sha')
    c = _case({'machine': {'vcpus': 1}}, placement={'debug.translation.hide_features': ['afp']})
    assert 'fixed by the placement' in settings.error(c)


def test_a_device_the_script_adds_is_met_at_the_vm(run):
    run('disk.root.bus=sata')
    c = _case({'machine': {'vcpus': 1}})
    assert 'disk' not in c.resolve().table                      # the case's launch file: not there yet
    with pytest.raises(settings.SettingsError, match='no such device'): c.resolve('vm')
    run('disk.root.bus=sata', 'disk.root.path=/b')
    r = _case({'disk': [{'id': 'root', 'path': '/a'}]}).resolve('vm')
    assert r.table['disk'] == [{'id': 'root', 'path': '/b', 'bus': 'sata'}] and r.beaten == {'disk.root.path': ['/a', 'suite']}


def test_parse_set():
    p = settings.parse_set
    assert p('machine.ram=2G').value == '2G' and p('debug.pcid.slots=2').value == 2 and p('machine.ps2=false').value is False
    s = p('boot.kernel.cmdline=a=b c:d')
    assert (s.key, s.value) == ('boot.kernel.cmdline', 'a=b c:d')
    for bad in ('machine.ram', 'ram=2', '=x', 'vm:machine.vcpus=1', 'boot.kernel.cmdline+=x'):
        with pytest.raises(settings.SettingsError): p(bad)


def test_params(run):
    run('param.sample_us=100')
    assert settings.params({'sample_us': '250'}) == {'sample_us': '100'}
    with pytest.raises(settings.SettingsError, match='no parameter sample_us'): settings.params({'part_args': None})
    assert not _case({'machine': {'vcpus': 1}}).changed         # a parameter is no setting of natemu


# --- what a script sets itself ---

def test_a_script_needs_to_know_nothing(run, tmp_path):
    """The framework writes the launch file; the script loads, edits and saves it, and starts VMs from both."""
    run('machine.vcpus=4', 'debug.pcid.slots=1')
    log = tmp_path / 'settings.jsonl'
    f = _case({'machine': {'vcpus': 1}, 'engine': {'compile_cache': 'off'}}, case='t', log=log).save(tmp_path / 'launch.toml')
    assert tomllib.loads(f.read_text())['machine'] == {'vcpus': 4}
    lf = LaunchFile.load(f).set('machine.vcpus', 2).set('boot.kernel.cmdline', 'x')
    g = lf.save(tmp_path / 'two.toml')
    assert LaunchFile.load(g).get('machine.vcpus') == 4 and LaunchFile.load(g).get('boot.kernel.cmdline') == 'x'
    cmd = program_harness.command('host', 'rt', 'fexc', 'p', tmp_path / 'b', g, launch.sets({'debug.pool.enabled': True}), ['1'])
    assert cmd[:2] == ['host', '--config'] and cmd[3:5] == ['--set', 'debug.pool.enabled=true'] and cmd[-1] == '1'
    t = tomllib.loads(pathlib.Path(cmd[2]).read_text())
    assert t['machine'] == {'vcpus': 4} and t['debug'] == {'pcid': {'slots': 1}} and t['boot']['kernel']['cmdline'] == 'x'
    rec, = settings.records(log, 't')
    assert rec['vm'] == 'b'
    assert rec['beaten'] == {'machine.vcpus': ['2', 'vm']}
    assert rec['settings'] == {'boot.kernel.cmdline': ['x', 'vm'], 'machine.vcpus': ['4', '--set'], 'debug.pcid.slots': ['1', '--set'],
                               'debug.pool.enabled': ['true', 'vm']}


def test_a_run_without_options_gives_the_script_the_same_files(run, tmp_path):
    f = _case({'machine': {'vcpus': 1}}, case='t', log=tmp_path / 'l').save(tmp_path / 'launch.toml')
    words = launch.sets({'debug.pcid.slots': 2})
    assert program_harness.command('h', 'r', 'f', 'p', tmp_path / 'w', f, words) == \
        ['h', '--config', str(f), *words, 'r', 'run-program', 'f', 'p', str(tmp_path / 'w')]
    rec, = settings.records(tmp_path / 'l', 't')
    assert rec['settings'] == {'debug.pcid.slots': ['2', 'vm']} and 'asked' not in rec


# --- what natemu says ---

SAID = 'natemu-settings: {"debug.translation.promotion":false,"debug.run.watchdog":5.0,"debug.translation.hide_features":["afp","sha"]}\n'


def test_compare_with_what_natemu_runs():
    now = settings.effective('x\n' + SAID + 'natemu: Power(1)\n')
    asked = {'debug.translation.promotion': True, 'debug.run.watchdog': 5, 'debug.translation.hide_features': ['afp', 'sha'], 'machine.ram': '2G',
             'debug.pcid.slots': 2, 'machine.vcpus': 4}
    assert settings.compare(asked, now, ['machine.vcpus']) == ({'debug.translation.promotion': 'false', 'machine.vcpus': 'no use of it'},
                                                              ['debug.pcid.slots'])
    assert settings.compare({'debug.pcid.slots': 2}, settings.effective(''), []) == ({}, ['debug.pcid.slots'])
    assert settings.unused('natemu-host run-program: not used here: disk.root, machine.vcpus\n') == ['disk.root', 'machine.vcpus']


def test_a_verdict_needs_what_was_asked_in_effect(run, tmp_path):
    log = tmp_path / 'l'

    def one(case, said, **kw):
        c = _case({'machine': {'vcpus': 1}}, case=case, log=log, **kw)
        _, rec = c.start('vm'); c.confirm(rec, said)
        return settings.verdict(log, case)
    run('debug.translation.promotion=true')
    assert one('a', SAID)[0] == ['--set debug.translation.promotion=true is not in effect in vm: natemu has false']
    assert one('b', SAID.replace('false', 'true')) == ([], [])
    assert one('c', '') == (['--set debug.translation.promotion is not confirmed in vm: natemu did not say what it runs with'], [])
    unseen = "no natemu was seen to start from the case's launch: settings not confirmed"
    assert settings.verdict(log, 'none') == ([f'--set debug.translation.promotion=true: {unseen}'], [])
    run('machine.vcpus=2')
    assert settings.verdict(log, 'none')[0] and settings.verdict(log, 'none', given={'machine.vcpus'}) == ([], [])
    _case({'machine': {'vcpus': 1}}, case='killed', log=log).start('vm')        # nobody read what this one printed
    assert settings.verdict(log, 'killed')[0] == ['--set machine.vcpus is not confirmed in vm: natemu did not say what it runs with']
    run('param.sample_us=9')
    assert settings.verdict(log, 'none') == ([], [])        # refused before the case starts where it is no parameter of it


# --- whole runs ---

HARNESS = '''
import pathlib, sys
from testkit import launchfile, settings
from testkit.harness import CaseResult
from testkit.launch import Natemu

class Fake:
    """Each case boots a stand-in natemu that says what it runs with; `capped` turns promotion off by itself."""
    def cases(self, fam, suite): return ["plain", "capped"]
    def launch_error(self, fam, suite, case, variant, place):
        try: settings.params({})
        except settings.SettingsError as e: return str(e)
        return launchfile.collection_error(suite, {}, variant, {}, set())
    def run(self, batch, config):
        from testkit import runloop
        out = {}
        for it in batch:
            d = runloop.run_dir(config) / it.case
            c = settings.for_case(it.suite, {}, it.variant, {}, case=it.nodeid, log=runloop.run_dir(config) / "settings.jsonl")
            f = c.render({"compile_cache": "off"}, {}).save(d / "launch.toml")
            lf = launchfile.LaunchFile.load(f).set("debug.run.inspect", it.case == "capped")
            with Natemu(pathlib.Path(__file__).parent / "natemu", lf, d / "boot-1") as vm: vm.wait(20)
            out[it.nodeid] = CaseResult("passed" if vm.exit_status == 0 else "failed", vm.stderr())
        return out
'''
NATEMU = '''#!{python}
import json, sys, tomllib
t = tomllib.loads(open(sys.argv[2]).read())
g = lambda d, p="": {{k: v for a, b in d.items() for k, v in (g(b, p + a + ".") if isinstance(b, dict) else {{p + a: b}}).items()}}
now = {{k: v for k, v in g(t).items() if k.startswith("debug.")}}
if now.pop("debug.run.inspect"): now["debug.translation.promotion"] = False
print("natemu-settings: " + json.dumps(now), file=sys.stderr)
'''


@pytest.fixture
def fam(pytester, monkeypatch, tmp_path):
    d = pytester.path / 'tests' / 'f'; d.mkdir(parents=True)
    (d / 'family.toml').write_text('[family]\nname = "f"\n[[suite]]\nname = "s"\nkind = "judged"\nharness = "h.py:Fake"\nbatch = 8\n'
                                   '[suite.launch]\nmachine = { vcpus = 1 }\n')
    (d / 'h.py').write_text(HARNESS)
    (d / 'natemu').write_text(NATEMU.format(python=sys.executable)); (d / 'natemu').chmod(0o755)
    monkeypatch.setenv('NATEMU_TEST_CORES', '4,0'); monkeypatch.setenv('NATEMU_TEST_WINDOW', '600,0')

    def go(*a):
        go.n += 1
        monkeypatch.setenv('TESTKIT_RUN_DIR', str(tmp_path / f'run-{go.n}'))
        return pytester.runpytest_subprocess('-p', 'testkit.plugin', *a, 'tests')
    go.n = 0
    return go


def test_a_run_with_set(fam, tmp_path):
    r = fam('--set', 'debug.translation.promotion=true'); out = r.stdout.str()
    assert r.ret == 1 and '1 passed' in out and '1 failed' in out, out
    assert '--set debug.translation.promotion=true is not in effect in boot-1: natemu has false' in out
    assert json.loads((tmp_path / 'run-1' / 'coverage.json').read_text())['settings'] == ['--set=debug.translation.promotion=true']


def test_a_set_the_case_ignores_fails_it(fam, pytester):
    r = fam('--set', 'param.nonsense=1'); out = r.stdout.str()
    assert r.ret == 1 and 'passed' not in out.splitlines()[-1] and 'has no parameter nonsense' in out, out
    h = pytester.path / 'tests/f/h.py'
    h.write_text(h.read_text().replace('def launch_error', 'def no_launch_error'))
    for a in ('param.nonsense=1', 'machine.vcpus=2'):
        r = fam('--set', a); out = r.stdout.str()
        assert r.ret == 1 and f'--set {a}: this test has no launch and no parameters' in out, out
    assert fam().ret == 0


def test_every_script_case_refuses_a_parameter_it_does_not_have(run):
    run('param.nonsense=1')
    seen = 0
    for fam in family.families():
        for s in fam.suites:
            h = family.harness_for(fam, s)
            if not hasattr(h, 'launch_error') or s.driver: continue          # a driver's: test_driver.py
            for v in family.expand(s):
                place = family.placement(v, NS(features={'afp': True}))
                for c in h.cases(fam, s)[:1]:
                    assert 'no parameter nonsense' in (h.launch_error(fam, s, c, v, place) or ''), (fam.name, s.name, v.id); seen += 1
    assert seen > 50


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
    key = lambda: programs.Programs._reuse_key(NS(key='k'), {}, it, launch.sets(settings.flat(programs.HARNESS.settings('/cc').resolve('c').table)))
    plain = key()
    run('debug.pcid.slots=2')
    assert key() != plain
