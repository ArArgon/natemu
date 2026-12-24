"""Drivers through the real run loop: no check can vanish (design, section 4), with a fake driver
(fixtures/drivefam/fake.py) and workers of their own."""
import json
import shutil
import subprocess
import sys
import time

import pytest

from testkit import checks, driver, family, groups
from testkit.driver import Check
from testkit.tests.test_runloop import _gone_within, env  # noqa: F401  (env: the fixture)

F = 'tests/drivefam/family.toml::'


@pytest.fixture
def fake(pytester, env, family_dir, monkeypatch):  # noqa: F811
    """go(plan, *pytest arguments, lock={(case, variant): names}, toml=[(old, new)]) -> (outcomes by short id, result)."""
    folder = family_dir('drivefam')
    plan = env / 'plan.json'
    (env / 'run').mkdir()
    monkeypatch.setenv('FAKE_PLAN', str(plan))

    def go(cases, *args, lock=None, toml=()):
        plan.write_text(json.dumps(cases))
        f = folder / 'family.toml'
        for a, b in toml: assert a in f.read_text(); f.write_text(f.read_text().replace(a, b, 1))
        groups.write_lock(folder, lock if lock is not None else
                          {(f's/{c}', ''): [n for g, d in gs.items() for n in d.get('checks') or [g]] for c, gs in cases.items()})
        r = pytester.runpytest_subprocess('-p', 'testkit.plugin', *(args or ('-k', ' or '.join(cases))), 'tests/drivefam')
        run = env / 'run'
        got = {n.removeprefix(F): c for n, c in checks.load(run).items()} if (run / 'checks.jsonl').exists() else {}
        return got, r
    go.log = lambda: (env / 'plan.json.log').read_text().splitlines()
    go.folder, go.run, go.plan = folder, env / 'run', plan
    return go


def outcomes(got): return {n: c['outcome'] for n, c in got.items()}


GOOD = {'g1': {'checks': ['a', 'b'], 'do': ['a', 'b']}, 'g2': {}, 'g3': {}}


def test_every_locked_check_is_a_result_and_a_passed_group_leaves_nothing(fake):
    got, r = fake({'good': GOOD})
    assert r.ret == 0 and '4 passed' in r.stdout.str(), r.stdout.str()
    assert outcomes(got) == {f's/good::{n}': 'passed' for n in ('a', 'b', 'g2', 'g3')}
    assert not list((fake.run / 'out' / 'drivefam-s-good').glob('*')) and not (fake.run / 'groups').exists()


def test_an_exclusive_case_is_one_unit(fake):
    """Every window drains the machine first: smp/smp, cut by `batch`, waited for 283 of them."""
    units = lambda: json.loads((fake.run / 'timings.json').read_text())['units']
    fake({'good': GOOD})
    assert len(units()) == 2                                    # batch = 2 of its 3 groups
    got, r = fake({'good': GOOD}, toml=[('driver = "fake:Fake"\n', 'driver = "fake:Fake"\nneeds = { exclusive = true, why = "a test" }\n')])
    assert r.ret == 0 and set(outcomes(got).values()) == {'passed'} and len(got) == 4, r.stdout.str()
    assert len(units()) == 1


def test_a_benchmarks_files_stay_where_the_other_benchmarks_are(fake):
    from testkit import host
    got, r = fake({'good': GOOD}, toml=[('driver = "fake:Fake"\nbatch', 'driver = "fake:Fake"\nkind = "bench"\nbatch')])
    assert r.ret == 0, r.stdout.str()
    assert {p.name for p in (fake.run / 'bench' / host.detect().machine_id / 'good').iterdir()} == {'g1', 'g2', 'g3'}


@pytest.mark.parametrize('check, load, valid', [('g1', '{}', True), ('fail g1', '{}', False), ('g1', '{"cc": 90.0}', False), ('g1', 'null', False)])
def test_a_number_is_valid_only_from_a_passed_benchmark_on_a_machine_seen_idle(fake, check, load, valid):
    got, _ = fake({'good': {'g1': {'do': [f'load {load}', 'number m', check]}}}, toml=[('driver = "fake:Fake"\nbatch', 'driver = "fake:Fake"\nkind = "bench"\nbatch')])
    line = json.loads((fake.run / 'metrics.jsonl').read_text().splitlines()[-1])
    assert (line['value'], line['valid']) == (1.5, valid)
    said = {'{"cc": 90.0}': 'not idle: cc (90%)', 'null': 'nobody watched'}.get(load)
    assert (said is None) == ('recorded as invalid' not in got['s/good::g1']['message']) and (said or '') in got['s/good::g1']['message']


@pytest.mark.parametrize('word, ret', [('machine.vcpus=4', 0), ('machine.ram=4G', 1)])
def test_a_qemu_benchmarks_vcpus_are_its_own_parameter(fake, word, ret):
    got, r = fake({'good': {'g': {'do': ['number m', 'g']}}}, '-k', 'good', '--set', word,
                  toml=[('driver = "fake:Fake"\nbatch', 'driver = "fake:Fake"\nkind = "bench"\nbatch')])
    assert r.ret == ret, r.stdout.str()
    if ret: assert 'starts no natemu from a launch' in got['s/good::g']['message']
    else: assert 'asked' not in json.loads((fake.run / 'metrics.jsonl').read_text())['settings']


def test_only_a_benchmark_measures_another_revision(monkeypatch, tmp_path):
    from testkit.harness import driver as harness
    N = lambda at: driver.artifacts.Natemu(tmp_path / at, 'k')
    monkeypatch.setattr(driver.artifacts, 'natemu', lambda: N('here')); monkeypatch.setattr(driver.artifacts, 'natemu_at', N)
    monkeypatch.setattr(driver.artifacts, 'runtime_at', lambda rev, kind: tmp_path / f'{kind}-{rev}')
    monkeypatch.setenv('TESTKIT_BENCH_AT', 'REV'); driver._need.cache_clear()
    assert driver.build('natemu')[0].is_relative_to(tmp_path / 'REV') and driver.build('perf-runtime')[1] == tmp_path / 'perf-runtime-REV'
    driver._need.cache_clear()
    monkeypatch.setattr(harness, 'answers_env', lambda *a: {'NATEMU_ANSWERS': 'locked'})
    suite = lambda kind: family.Suite('s', kind, 'driver', extra={'cases': {'c': {}}})
    assert ['TESTKIT_BENCH_AT' in harness.environment(None, suite(k), 'c', tmp_path) for k in ('bench', 'judged')] == [True, False]
    needs = lambda **spec: harness.HARNESS.case_needs(None, family.Suite('s', 'bench', 'driver', extra={'cases': {'c': spec}}), 'c')
    assert needs().exclusive and not needs(needs={'cores': 1}).exclusive


# --- the table of section 4, one row each ---

def test_locked_but_not_reported_is_missing(fake):
    got, r = fake({'bad': {'g': {'checks': ['a', 'b'], 'do': ['a']}}})
    assert r.ret == 1 and outcomes(got) == {'s/bad::a': 'passed', 's/bad::b': 'missing'}, r.stdout.str()


def test_reported_but_not_locked_is_unlocked(fake):
    got, r = fake({'bad': {'g': {'checks': ['a'], 'do': ['a', 'new']}, 'h': {'do': ['h', 'a2']}, 'a2': {}}})
    assert r.ret == 1 and outcomes(got)['s/bad::new'] == 'unlocked', r.stdout.str()
    assert outcomes(got)['s/bad::a2'] == 'unlocked'                     # another group's check: not this one's to report


def test_reported_twice_is_a_duplicate(fake):
    got, r = fake({'bad': {'g': {'do': ['g', 'g']}}})
    assert r.ret == 1 and outcomes(got) == {'s/bad::g': 'duplicate'} and 'match, match' in got['s/bad::g']['message']


def test_an_unsupported_check_is_listed_with_its_reason(fake):
    got, r = fake({'good': {'g': {'do': ['unsupported g']}}})
    assert r.ret == 0 and outcomes(got) == {'s/good::g': 'unsupported'} and 'unsupported (1): no shell' in r.stdout.str(), r.stdout.str()


def test_diffs_without_an_outcome_are_no_pass(fake):
    got, r = fake({'bad': {'g': {'do': ['diffs g']}}})
    assert r.ret == 1 and outcomes(got) == {'s/bad::g': 'missing', 's/bad::g(error)': 'failed'}, r.stdout.str()


@pytest.mark.parametrize('lock,says', [(['a', 'gone'], 'gone'), (['a'], 'b'), (None, 'lock missing')])
def test_groups_and_the_lock_differ_nothing_of_the_case_runs(fake, lock, says):
    got, r = fake({'bad': {'a': {}, 'b': {}}}, lock={('s/bad', ''): lock} if lock else {})
    assert r.ret == 1 and set(outcomes(got).values()) == {'stale-lock'}, r.stdout.str()
    assert says in next(iter(got.values()))['message'] and not any(l.startswith('run') for l in (fake.log() if lock else []))


@pytest.mark.parametrize('gone', [('s/gone', ''), ('v/two', 'level=3')])
def test_a_locked_case_or_variant_that_is_gone_fails_the_run(fake, gone):
    got, r = fake({'good': {'g': {}}}, lock={('s/good', ''): ['g'], gone: ['x']})
    assert r.ret != 0 and gone[0] in r.stdout.str() and 'no such case' in r.stdout.str() and not got


def test_no_check_at_all_fails(fake):
    got, r = fake({'bad': {}}, lock={('s/bad', ''): ['a']})
    assert r.ret == 1 and outcomes(got) == {'s/bad::(error)': 'failed', 's/bad::a': 'missing'}
    assert '`groups` made nothing' in got['s/bad::(error)']['message']


def test_a_selection_that_matches_nothing_fails(fake):
    got, r = fake({'good': GOOD}, '-k', 'nosuch')
    assert r.ret != 0 and not got


def test_diff_says_what_live_answers_say_and_changes_no_verdict(fake):
    plan = {'bad': {'g': {'checks': ['a', 'b'], 'do': ['hashed a rax: 1 != 2', 'hashed b']}, 'h': {'do': ['fail h']}}}
    got, r = fake(plan)
    assert outcomes(got) == {'s/bad::a': 'failed', 's/bad::b': 'failed', 's/bad::h': 'failed'} and 'live' not in got['s/bad::a']['message']
    shutil.rmtree(fake.run)
    got, r = fake(plan, '--diff', '-k', 'bad')
    assert r.ret == 1 and outcomes(got) == {'s/bad::a': 'failed', 's/bad::b': 'failed', 's/bad::h': 'failed'}, r.stdout.str()
    assert 'live QEMU answers: rax: 1 != 2' in got['s/bad::a']['message'] and 'it passes. Either the locked answer is stale' in got['s/bad::b']['message']
    assert '--diff' not in got['s/bad::h']['message']


@pytest.mark.parametrize('word,says', [('machine.vcpus=2', 'starts no natemu from a launch'), ('param.nonsense=1', 'no parameter nonsense')])
def test_a_set_that_reaches_nothing_fails_the_check(fake, word, says):
    got, r = fake({'good': {'g': {}}}, '-k', 'good', '--set', word)
    assert r.ret == 1 and 'passed' not in outcomes(got).values() and says in ' '.join(c['message'] for c in got.values()), r.stdout.str()


@pytest.mark.parametrize('do,says', [('raise oops', 'RuntimeError: oops'), ('exit 0', 'SystemExit'), ('cleanup', 'ZeroDivisionError')])
def test_an_exception_is_one_more_failing_item(fake, do, says):
    got, r = fake({'bad': {'g': {'checks': ['a', 'b'], 'do': ['a', do, 'b']}, 'h': {}}})
    b = 'passed' if do == 'cleanup' else 'missing'
    assert r.ret == 1 and outcomes(got) == {'s/bad::a': 'passed', 's/bad::b': b, 's/bad::g(error)': 'failed', 's/bad::h': 'passed'}
    assert says in got['s/bad::g(error)']['message']


@pytest.mark.parametrize('how,says', [('raise', 'no groups today'), ('exit', 'coverage differs'), ('die', 'status -9'), ('natemu', 'same answer on every Mac')])
def test_an_exception_in_groups_fails_the_case(fake, how, says):
    got, r = fake({'bad': {'a': {}, how: {}}, 'good': GOOD}, lock={('s/bad', ''): ['a'], ('s/good', ''): ['a', 'b', 'g2', 'g3']})
    assert r.ret == 1 and outcomes(got)['s/bad::(error)'] == 'failed' and outcomes(got)['s/bad::a'] == 'missing', r.stdout.str()
    assert says in got['s/bad::(error)']['message'] and outcomes(got)['s/good::a'] == 'passed'


def test_a_dead_worker_loses_only_its_group_and_the_rest_runs_once_more(fake):
    got, r = fake({'bad': {'g1': {}, 'g2': {'checks': ['x', 'y'], 'do': ['x', 'kill']}, 'g3': {}, 'g4': {}}}, toml=[('batch = 2', 'batch = 4')])
    assert r.ret == 1 and outcomes(got) == {'s/bad::g1': 'passed', 's/bad::x': 'missing', 's/bad::y': 'missing', 's/bad::g2(worker)': 'failed',
                                            's/bad::g3': 'passed', 's/bad::g4': 'passed'}, r.stdout.str()
    assert 'worker died (signal 9)' in got['s/bad::g2(worker)']['message']
    runs = [l.split()[2] for l in fake.log() if l.startswith('run')]
    assert runs == ['g1', 'g2', 'g3', 'g4']                             # none twice


def test_groups_are_not_started_a_third_time(fake):
    got, r = fake({'bad': {'g1': {'do': ['kill']}, 'g2': {'do': ['kill']}, 'g3': {}}}, toml=[('batch = 2', 'batch = 4')])
    assert r.ret == 1 and outcomes(got) == {'s/bad::g1': 'missing', 's/bad::g1(worker)': 'failed', 's/bad::g2': 'missing', 's/bad::g2(worker)': 'failed',
                                            's/bad::g3': 'missing'}, r.stdout.str()


def test_a_group_over_its_time_is_a_dead_worker_and_the_time_is_each_groups_own(fake):
    slow = {'do': ['sleep 1.2']}
    got, r = fake({'bad': {**{f'g{i}': {'checks': [f'g{i}'], 'do': [*slow['do'], f'g{i}']} for i in range(3)}, 'late': {'do': ['sleep 60']}}},
                  toml=[('batch = 2', 'batch = 4\ntimeout = 3')])
    assert outcomes(got) == {'s/bad::g0': 'passed', 's/bad::g1': 'passed', 's/bad::g2': 'passed', 's/bad::late': 'missing', 's/bad::late(worker)': 'failed'}
    assert 'timed out after 3 s' in got['s/bad::late(worker)']['message']


def test_a_rerun_has_its_own_time(fake):
    got, r = fake({'bad': {'g': {'do': ['sleep 2', 'once g']}}}, toml=[*RERUN, ('batch = 2', 'batch = 2\ntimeout = 3')])
    assert r.ret == 0 and outcomes(got) == {'s/bad::g': 'flaky'}, r.stdout.str()


RERUN = [('[suite.cases.bad]', '[suite.cases.bad]\nrerun = "why (docs/x.md)"')]


def test_failed_then_passed_on_the_rerun_is_flaky_and_keeps_both_outputs(fake):
    got, r = fake({'bad': {'g': {'checks': ['a', 'b'], 'do': ['a', 'once b']}}}, toml=RERUN)
    assert r.ret == 0 and outcomes(got) == {'s/bad::a': 'passed', 's/bad::b': 'flaky'}, r.stdout.str()
    assert got['s/bad::b']['attempts'] == 2 and got['s/bad::b']['message'] == 'first'
    out = fake.run / got['s/bad::b']['out']
    assert (out / 'left').exists() and (out.with_name('g.first') / 'left').exists()


@pytest.mark.parametrize('do', [['fail a'], ['fail a', 'raise x'], ['fail a', 'a'], ['fail a', 'new']])
def test_a_rerun_excuses_only_checks_that_ran_and_failed(fake, do):
    got, r = fake({'bad': {'a': {'do': do}}}, toml=RERUN)
    assert r.ret == 1 and outcomes(got)['s/bad::a'] in ('failed', 'duplicate')
    assert len([l for l in fake.log() if l.startswith('run')]) == (2 if do == ['fail a'] else 1)


def test_a_known_bug_excuses_a_failed_check_and_nothing_else(fake):
    (fake.folder / 'known-bugs.toml').write_text('[bug.b]\nnote = "wrong"\nmessage = "(?s).*boom.*|.*"\ncases = ["s/bad::*"]\n')
    got, r = fake({'bad': {'a': {'do': ['fail a']}, 'b': {'do': ['x']}, 'c': {'do': ['c', 'c']}, 'd': {'do': ['d', 'raise boom']}, 'e': {'do': ['kill']}}},
                  toml=[('batch = 2', 'batch = 8')])
    assert outcomes(got) == {'s/bad::a': 'known-bug', 's/bad::b': 'missing', 's/bad::x': 'unlocked', 's/bad::c': 'duplicate', 's/bad::d': 'known-bug-passed',
                             's/bad::d(error)': 'failed', 's/bad::e': 'missing', 's/bad::e(worker)': 'failed'} and r.ret == 1


def test_a_stopped_run_stops_a_drivers_vm(fake, pytester, tmp_path, monkeypatch):
    stub = tmp_path / 'build/release/natemu'; stub.parent.mkdir(parents=True)
    stub.write_text('#!/bin/sh\nexec sleep 300\n'); stub.chmod(0o755)
    monkeypatch.setenv('TESTKIT_ARTIFACTS', json.dumps({'natemu': {'entry': str(tmp_path / 'build'), 'key': 'k'}}))
    pid = tmp_path / 'pid'
    fake.plan.write_text(json.dumps({'hold': {'g': {'do': [f'vm {pid}']}}}))
    groups.write_lock(fake.folder, {('vm/hold', ''): ['g']})
    c = subprocess.Popen([sys.executable, '-m', 'pytest', '-p', 'testkit.plugin', '-p', 'no:cacheprovider', '-q', '-k', 'hold', 'tests'],
                         cwd=pytester.path, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    end = time.time() + 30
    while not (pid.exists() and pid.read_text()) and time.time() < end and c.poll() is None: time.sleep(0.1)
    assert pid.exists(), c.communicate(timeout=60)[0].decode()
    c.terminate()
    out = c.communicate(timeout=60)[0].decode()
    assert _gone_within(int(pid.read_text()), 5), out


def test_the_lock_keeps_a_case_name_with_brackets(tmp_path):
    want = {('s/boot[2]', ''): ['a'], ('s/boot', 'level=1'): ['a', 'b'], ('s/boot', 'level=2'): ['a', 'b']}
    groups.write_lock(tmp_path, want)
    assert groups.lock(tmp_path) == want


# --- selection, variants, smoke ---

TWO = {('v/two', f'level={i}'): ['a', 'b'] for i in (1, 2)}


def test_variants_have_their_own_names_and_folders_and_groups_runs_once_for_them(fake):
    got, r = fake({}, '-k', 'two', '--keep-outputs', lock=TWO)
    assert r.ret == 0 and set(got) == {f'v/two::{n}[level={i}]' for n in 'ab' for i in (1, 2)}, r.stdout.str()
    assert [(fake.run / 'out' / f'drivefam-v-two[level={i}]' / 'a' / 'left').read_text() for i in (1, 2)] == ['1', '2']
    assert len({l.split()[-1] for l in fake.log() if l.startswith('groups')}) == 1      # one process


def test_a_check_is_selected_by_its_id_and_its_whole_group_runs_and_is_reported(pytester, fake):
    fake.plan.write_text(json.dumps({'good': GOOD}))
    groups.write_lock(fake.folder, {('s/good', ''): ['a', 'b', 'g2', 'g3'], **TWO})
    r = pytester.runpytest_subprocess('-p', 'testkit.plugin', F + 's/good::a', F + 'v/two::a[level=2]')
    assert r.ret == 0 and set(outcomes(checks.load(fake.run))) == {F + n for n in ('s/good::a', 's/good::b', 'v/two::a[level=2]')}, r.stdout.str()


def test_smoke_is_named_checks_and_the_affected_tier_runs_all(fake, pytester):
    got, _ = fake({'good': {f'g{i}': {} for i in range(6)}}, '--tier', 'smoke')
    assert set(got) == {'s/good::g0', 's/good::g3'}
    names = [f'g{i}' for i in range(6)]
    from testkit import select
    from types import SimpleNamespace as NS
    it = NS(suite=NS(extra={}, kind='judged', driver='x'), get_closest_marker=lambda m: None, whole_smoke_case=True, fam=NS(name='f'))
    assert select.keep(it, 'affected', set()) and not select.keep(it, 'smoke', set()) and select.keep(it, 'gate', set()) and names


def test_set_param_reaches_groups_and_run_but_not_a_variants(fake):
    got, r = fake({'good': {'g': {}}}, '-k', 'good', '--set', 'param.level=7', '--keep-outputs')
    assert r.ret == 0 and (fake.run / 'out/drivefam-s-good/g/left').read_text() == '7', r.stdout.str()
    got, r = fake({}, '-k', 'two', '--set', 'param.level=7', lock=TWO)
    assert r.ret == 1 and 'the variant fixes it' in got['v/two::a[level=1]']['message']


def test_a_driver_reads_the_runs_set_from_its_launch(fake, monkeypatch):
    monkeypatch.setenv('TESTKIT_ARTIFACTS', json.dumps({'natemu': {'entry': str(fake.folder), 'key': 'k'}}))
    got, r = fake({'hold': {'g': {'do': ['vcpus']}}}, '-k', 'hold', '--set', 'machine.vcpus=3', lock={('vm/hold', ''): ['g']})
    assert r.ret == 0 and [l for l in fake.log() if l.startswith('vcpus')] == ['vcpus in groups 3', 'vcpus in run 3'], r.stdout.str()


# --- family.toml, the lock ---

@pytest.mark.parametrize('old,new,says', [
    ('smoke = 2', 'smokee = 2', "unknown ['smokee']"), ('batch = 2', 'argv = ["x"]', "unknown ['argv']"),
    ('"fake:Fake"', '"fake"', 'MODULE:CLASS'), ('smoke = 2', 'smoke = 0', 'smoke is'), ('smoke = 2', 'smoke = ["a"]', 'smoke is'), ('smoke = 2', 'rerun = true', 'rerun = "')])
def test_a_wrong_driver_suite_is_refused(tmp_path, old, new, says):
    text = (family.pathlib.Path(__file__).parent / 'fixtures/drivefam/family.toml').read_text()
    assert old in text
    (tmp_path / 'family.toml').write_text(text.replace(old, new, 1))
    with pytest.raises(family.FamilyError, match='.*' + family.re.escape(says)): family.load(tmp_path / 'family.toml')


def test_an_unknown_or_missing_parameter_is_refused():
    from types import SimpleNamespace as NS

    class D(driver.Driver):
        @driver.dataclass
        class Params:
            corpus: str
            n: int = 1
    of = lambda params, **matrix: driver.params(D(), NS(name='s', params={'n': 2}, extra={'cases': {'c': {'params': params}}}), 'c',
                                                family.Variant(tuple((f'param.{k}', v) for k, v in matrix.items())))
    assert of({'corpus': 'x'}) == D.Params('x', 2) and of({'corpus': 'x', 'n': 3}) == D.Params('x', 3)
    for bad, says in (({'corpus': 'x', 'm': 1}, 'no parameter m'), ({}, 'lacks corpus')):
        with pytest.raises(TypeError, match=says): of(bad)
    with pytest.raises(TypeError, match='matrix gives n too'): of({'corpus': 'x'}, n=4)


def test_the_lock_reads_back_and_shares_a_list_between_variants(tmp_path):
    lock = {('s/a', ''): ['x y', '[z]'], ('v/b', 'n=1'): ['p'], ('v/b', 'n=2'): ['p'], ('v/b', 'n=3'): ['p', 'q']}
    groups.write_lock(tmp_path, lock)
    assert groups.lock(tmp_path) == lock and (tmp_path / 'checks.lock').read_text().count('\n  p\n') == 2
    assert groups.differs(['p'], ['p']) == '' and 'q' in groups.differs(['p'], ['p', 'q']) and 'q' in groups.differs(['p', 'q'], ['p'])


@pytest.mark.parametrize('names,says', [([['a'], ['a']], 'two groups'), ([['a', 'x'], ['b', 'x']], 'two checks'), ([['a', 'x::y']], 'no name'), ([], 'nothing')])
def test_groups_with_doubled_or_unusable_names_are_refused(tmp_path, names, says):
    with pytest.raises(groups.GroupsError, match=says):
        groups._store(tmp_path / 'g', [driver.Group(n[0], tuple(n[1:])) for n in names])


def test_the_lock_command_writes_what_groups_announces(fake, capsys, monkeypatch):
    from testkit import cli
    fake.plan.write_text(json.dumps({'good': GOOD, 'bad': {'a': {}}, 'variants': {'b': {}}, 'hold': {'h': {}}}))
    monkeypatch.setenv('TESTKIT_ARTIFACTS', json.dumps({'natemu': {'entry': str(fake.folder), 'key': 'k'}}))
    assert cli.cmd_lock([str(fake.folder)]) == 0
    assert groups.lock(fake.folder) == {('s/good', ''): ['a', 'b', 'g2', 'g3'], ('s/bad', ''): ['a'], ('s/variants', ''): ['b'], ('vm/hold', ''): ['h'], **TWO}
    fake.plan.write_text(json.dumps({'good': {'a': {}}, 'bad': {'raise': {}}, 'variants': {'b': {}}}))
    before = (fake.folder / 'checks.lock').read_text()
    assert cli.cmd_lock([str(fake.folder), 's']) == 1 and (fake.folder / 'checks.lock').read_text() == before      # an error writes nothing
    assert cli.cmd_check_lock([str(fake.folder)]) == 0
    groups.write_lock(fake.folder, {('s/old', ''): ['x']})
    assert cli.cmd_check_lock([str(fake.folder)]) == 1 and 's/old: checks.lock stale' in capsys.readouterr().out


# --- ctx ---

def test_folder_names_are_apart_and_short():
    names = ['a/b', 'a+b', 'a%2Fb', '..', '.', 'x' * 300, 'x' * 299 + 'y', 'v~2', 'v']
    got = [driver.folder_name(n) for n in names]
    assert len(set(got)) == len(names) and all('/' not in g and len(g) < 200 and not g.startswith('.') for g in got)


def test_ctx_gives_only_what_the_case_uses(tmp_path):
    ctx = driver.Ctx(tmp_path, ['clang'], None, str)
    for f in (lambda: ctx.need('fexc'), lambda: ctx.run('nasm'), lambda: ctx.program(driver.Run('r', '')), lambda: ctx.natemu()):
        with pytest.raises(KeyError, match='uses'): f()
    with pytest.raises(ValueError, match='no outcome'): ctx.check(Check('a', 'passed'))
    assert [ctx._work('r').name for _ in range(3)] == ['r', 'r~2', 'r~3']


@pytest.fixture
def programs(tmp_path, monkeypatch):
    """A Ctx whose natemu-host is a script: it prints a report with its options, or does what the program says."""
    from testkit import launchfile, settings
    host = tmp_path / 'host'
    host.write_text('#!/bin/sh\nfor a; do last=$a; done\n'
                    'while [ "$1" != run-program ]; do shift; done\ncase "$(cat "$3")" in slow) exec sleep 60;; bad) echo no >&2; exit 3;; esac\n'
                    'echo "{\\"last\\": \\"$last\\"}"\n')
    host.chmod(0o755)
    monkeypatch.setattr(driver, 'build', lambda name: (host, tmp_path / f'{name}-runtime'))
    monkeypatch.setattr(driver, '_need', lambda name: tmp_path / name)

    def make(run=(), names=('natemu', 'fexc')):
        monkeypatch.setattr(settings, 'RUN', run)
        base = {'engine': {'compile_cache': 'off'}, 'machine': {'ram': '1G', 'vcpus': 2}}
        launch = launchfile.write(base, tmp_path / 'launch.toml')
        out = tmp_path / 'out'; out.mkdir()
        return driver.Ctx(out, list(names), launch, 'id-{}'.format)
    return make


def test_a_run_is_a_result_however_it_ends(programs):
    ctx = programs()
    R = driver.Run
    got = ctx.programs([R('ok', 'p', ('--code-shape', 7)), R('bad', 'bad'), R('slow', 'slow', deadline=0.3), R('ok/2', 'p')], concurrent=4)
    assert got['ok'].status == 0 and got['ok'].report == {'last': '7'} and got['ok/2'].work != got['ok'].work
    assert (got['bad'].status, got['bad'].report, got['bad'].stderr) == (3, None, 'no\n')
    assert (got['bad'].work / 'stderr.log').read_text() == 'no\n' and '"last"' in (got['ok'].work / 'stdout.log').read_text()       # for whoever explains a failure
    assert got['slow'].status == 'timeout' and got['slow'].report is None and 0.3 <= got['slow'].elapsed < 20
    with pytest.raises(ValueError, match='named twice: a'): ctx.programs([R('a', ''), R('a', '')])
    with pytest.raises(KeyError, match='hooks'): ctx.programs([R('b', '', build='hooks')])


def test_a_result_has_the_settings_its_run_really_had(programs):
    from testkit import settings
    r = programs((settings.parse_set('machine.ram=4G'),)).program(driver.Run('r', 'p', sets={'debug.run.watchdog': 5, 'machine.ram': '2G'}))
    assert (r.launch.get('machine.ram'), r.launch.get('debug.run.watchdog'), r.launch.get('machine.vcpus')) == ('4G', 5, 2)      # --set wins


def test_a_number_names_its_check_and_its_machine_settings(programs):
    ctx = programs()
    ctx.metric('boot', 1.5, 's', better='lower'); ctx.metric('rate', None, 'MB/s', check='x', better='higher', note='capped')
    a, b = map(json.loads, (ctx.out / 'metrics.jsonl').read_text().splitlines())
    assert a['settings'] == {'vcpus': 2, 'ram_mib': 1024, 'cmdline': None} and 'check' not in a and b['check'] == 'id-x'
    with pytest.raises(AssertionError): ctx.metric('m', 1, 's')                # better is never guessed


def test_a_vm_takes_input_and_is_stopped_with_its_group(tmp_path, monkeypatch):
    """A stand-in for natemu that echoes its console."""
    fake = tmp_path / 'natemu'
    fake.write_text('#!/bin/sh\nwhile read -r l; do echo "got $l" >> "$(dirname "$2")/serial.log"; done; sleep 60\n')
    fake.chmod(0o755)
    from testkit.launchfile import LaunchFile
    lf = LaunchFile({'engine': {'compile_cache': 'off'}, 'serial': {'stdin': True}})
    ctx = driver.Ctx(tmp_path / 'out', ['natemu'], None, str); (tmp_path / 'out').mkdir()
    monkeypatch.setattr(driver.artifacts, 'natemu', lambda: type('N', (), {'stub': fake}))
    with ctx.natemu(lf, 'one') as vm:
        vm.proc.stdin.write(b'a\n'); vm.proc.stdin.flush()
        assert vm.wait_for('got a', 10)
    assert vm.exit_status is not None
    left = ctx.natemu(lf, 'two').start()
    assert left.workdir != vm.workdir and 'output' not in lf.table['serial']
    ctx.close()
    assert left.exit_status is not None
    # With fexc in `uses`: the framework's compiler and resident, unless the launch names one; a path is the folder itself.
    monkeypatch.setattr(driver.artifacts, 'natemu', lambda: type('N', (), {'stub': fake, 'runtime': tmp_path / 'resident'}))
    monkeypatch.setattr(driver, '_need', lambda name: tmp_path / name)
    ctx = driver.Ctx(tmp_path / 'out', ['natemu', 'fexc'], None, str)
    lf.set('engine.runtime', 'mine')
    vm = ctx.natemu(lf, tmp_path / 'out/a/b')
    assert (vm.workdir, vm.launch.get('engine.fexc'), vm.launch.get('engine.runtime')) == (tmp_path / 'out/a/b', str(tmp_path / 'fexc'), 'mine')


def test_a_vms_files_stop_at_the_limit(tmp_path, monkeypatch):
    fake = tmp_path / 'natemu'
    fake.write_text('#!/bin/sh\ndd if=/dev/zero of="$(dirname "$2")/big" bs=1024 count=64 2>/dev/null; echo "dd $?" >&2\n')
    fake.chmod(0o755)
    from testkit.launchfile import LaunchFile
    vm = driver.VM(fake, LaunchFile({'engine': {'compile_cache': 'off'}}), tmp_path / 'w', file_limit=8192)
    with vm: assert vm.wait(20) == 0
    assert (tmp_path / 'w/big').stat().st_size == 8192 and 'dd 1' in vm.stderr()
