"""<run>/checks.jsonl and `natemu-test compare`; the outcomes as a run shows them, through workers and the controller."""
import json

import pytest

from testkit import checks
from testkit.tests.test_runloop import env  # noqa: F401  (the fixture)

F = 'tests/sleepfam/family.toml::'


def test_a_run_shows_and_records_every_outcome(pytester, env):  # noqa: F811
    r = pytester.runpytest_subprocess('-p', 'testkit.plugin', '-k', 'outcomes or die', 'tests')
    out = r.stdout.str()
    got = checks.load(env / 'run')
    assert {n.removeprefix(F): c['outcome'] for n, c in got.items()} == {
        'outcomes/flaky': 'flaky', 'outcomes/flaky::c': 'flaky', 'outcomes/flaky::d': 'passed',
        'outcomes/known': 'known-bug', 'outcomes/known::c': 'known-bug', 'outcomes/good': 'passed',
        'outcomes/new': 'failed', 'outcomes/new::c': 'failed',             # a new line in the known check's failure
        'die/c0': 'failed', 'die/c1': 'failed'}, out                       # a dead worker, though a known bug names its cases
    assert r.ret == 1 and '4 failed' in out and '2 flaky' in out
    first = out.split('= testkit =')[1].splitlines()[1]
    assert first.startswith('flaky (1):'), out                             # shown first, with both attempts
    assert 'first attempt: exit 1; log A' in out and 'rerun: exit 0; log B' in out
    flaky = got[F + 'outcomes/flaky::c']
    assert flaky['attempts'] == 2 and flaky['message'] == 'bang' and got[F + 'outcomes/good']['attempts'] == 1
    assert 'boom' in got[F + 'outcomes/known::c']['message']


@pytest.mark.parametrize('gate', [(), ('--gate',)])
def test_a_flaky_result_does_not_fail_the_run_or_the_gate(pytester, env, gate):  # noqa: F811
    r = pytester.runpytest_subprocess('-p', 'testkit.plugin', '-k', 'outcomes and (flaky or good)', *gate, 'tests')
    assert r.ret == 0 and '2 flaky' in r.stdout.str(), r.stdout.str()
    assert json.loads((env / 'run' / 'coverage.json').read_text())['items'][F + 'outcomes/flaky'] == 'flaky'


def rec(name, outcome='passed', seconds=1.0, **kw):
    return {'id': name, 'outcome': outcome, 'seconds': seconds, 'attempts': 1, 'message': kw.pop('message', ''), **kw}


def run(tmp_path, name, recs, machine='m1'):
    d = tmp_path / name; d.mkdir()
    for r in recs: checks.append(d, r)
    (d / 'run.json').write_text(json.dumps({'machine': machine, 'chip': 'Apple M9', 'commit': 'c' * 40}))
    return str(d)


def test_compare_names_lost_gained_and_changed(tmp_path, capsys):
    a = run(tmp_path, 'a', [rec(F + 's/a', seconds=4.0), rec(F + 's/a::x'), rec(F + 's/b', seconds=2.0), rec(F + 's/r', 'reused', 9.0)])
    b = run(tmp_path, 'b', [rec(F + 's/a', seconds=5.0), rec(F + 's/a::y'), rec(F + 's/b', 'failed', 3.0, message='rbx=1'), rec(F + 's/r', 'passed', 9.0)])
    assert checks.main([a, b, '--json']) == 1
    r = json.loads(capsys.readouterr().out)
    assert r['lost'] == [F + 's/a::x'] and r['gained'] == [F + 's/a::y']
    assert {'id': F + 's/b', 'old': 'passed', 'new': 'failed', 'message': 'rbx=1'} in r['changed']
    assert r['seconds'] == {'sleepfam': {'cases': 2, 'old': 6.0, 'new': 8.0}}          # not the reused one, nor parts of a case
    assert checks.main([a, b]) == 1
    text = capsys.readouterr().out
    assert 'passed -> failed: ' + F + 's/b' in text and 'NOT FINISHED' in text
    assert checks.main([a, a]) == 0 and 'the same checks' in capsys.readouterr().out


def test_times_of_two_machines_are_not_compared(tmp_path, capsys):
    a, b = (run(tmp_path, m, [rec(F + 's/a')], machine=m) for m in ('m1', 'm2'))
    assert checks.main([a, b, '--json']) == 0 and json.loads(capsys.readouterr().out)['seconds'] is None


def test_a_doubled_name_keeps_its_failure_and_a_cut_line_is_skipped(tmp_path):
    a = run(tmp_path, 'a', [rec(F + 's/a', 'failed'), rec(F + 's/a')])
    with open(tmp_path / 'a' / checks.FILE, 'a') as f: f.write('{"id": "tests/x')
    assert {n: c['outcome'] for n, c in checks.load(tmp_path / 'a').items()} == {F + 's/a': 'failed'}, a


def test_compare_needs_two_runs_with_records(tmp_path, capsys):
    assert checks.main(['x']) == 2
    with pytest.raises(SystemExit, match='no checks.jsonl'): checks.main([str(tmp_path), str(tmp_path)])


def test_another_runs_flaky_result_covers_its_test(tmp_path, monkeypatch):
    from types import SimpleNamespace as NS
    from testkit import plugin
    (tmp_path / 'coverage.json').write_text(json.dumps({'commit': plugin._commit(), 'items': {'a': 'flaky', 'c': 'failed'}}))
    assert plugin.covered_elsewhere(NS(config=NS(getoption=lambda k: [str(tmp_path)]))) == {'a'}
    monkeypatch.setenv('TESTKIT_RUN_DIR', str(tmp_path))
    plugin.write_coverage(NS(config=NS(getoption=lambda k: True, pluginmanager=NS(get_plugin=lambda n: NS(outcome={'a': 'flaky', 'b': 'flaky'})))), 0)
    assert json.loads((tmp_path / 'coverage.json').read_text())['items'] == {'a': 'flaky', 'b': 'flaky'}


def test_compare_times_a_drivers_checks_which_have_no_case_of_their_own(tmp_path, capsys):
    a, b = (run(tmp_path, n, [rec(F + 'd/c::x[v=1]', seconds=t), rec(F + 'd/c::y[v=1]', seconds=1.0)]) for n, t in (('a', 4.0), ('b', 5.0)))
    assert checks.main([a, b, '--json']) == 0
    assert json.loads(capsys.readouterr().out)['seconds'] == {'sleepfam': {'cases': 2, 'old': 5.0, 'new': 6.0}}
