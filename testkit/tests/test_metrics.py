"""testkit.metrics: what a benchmark records, and the rules of `bench report` and `bench compare`."""
import json

import pytest

from testkit import metrics, paths

SETTINGS = dict(vcpus=1, ram_mib=2048, cmdline='bench=switch pti=off')
CHECK = 'tests/bench/family.toml::bench-run/guest-switch'
CONTROL = CHECK + '-qemu'


def row(value, commit='a', run='r1', machine='M1', check=CHECK, note='', valid=True, time=1.0, inputs=None, **settings):
    return dict(check=check, metric='getpid0', value=value, unit='us', better='lower', labels={}, note=note,
                settings=dict(SETTINGS, **settings), commit=commit, inputs=inputs or {'kernel': 'k'}, run=run, valid=valid,
                time=time, machine=dict(id=machine, chip='chip-' + machine))


def three(commit, values, t=1.0, **kw):
    return [row(v, commit, f'{commit}{i}', time=t + i, **kw) for i, v in enumerate(values)]


def one(rows, base='a', tip='b', here='M1'):
    out = metrics.compare(rows, base, tip, here)
    assert len(out) == 1
    return out[0]


def test_record_and_collect_complete_a_line(tmp_path, monkeypatch):
    case, run = tmp_path / 'case', tmp_path / '20261222-000000-abcd'
    case.mkdir(); run.mkdir()
    metrics.record(case, 'getpid0', 0.4, 'us', 'lower', settings=SETTINGS)
    for _ in range(2):            # a second case of the same run writes the machine no second time
        assert metrics.collect(run, case, check=CHECK, commit='abc', inputs={'kernel': 'k'}, launch=None, valid=True,
                               root=tmp_path / 'store') == 1
        first = (run / 'machine.json').read_text()
    assert (run / 'machine.json').read_text() == first
    assert set(json.loads(first)) == {'run', 'time', 'conditions', 'machine'}
    stored = metrics.load(tmp_path / 'store')
    assert len(stored) == 2 and stored[0]['run'] == run.name and stored[0]['machine']['id']
    assert set(json.loads((run / 'metrics.jsonl').read_text().splitlines()[0])) == {
        'check', 'metric', 'value', 'unit', 'better', 'labels', 'note', 'commit', 'inputs', 'settings', 'run', 'valid'}


def test_a_missing_value_needs_a_note(tmp_path):
    with pytest.raises(AssertionError):
        metrics.record(tmp_path, 'x', None, 's', 'lower', settings=SETTINGS)


def test_a_run_with_other_settings_stands_only_for_itself():
    rows = [row(1.0, 'a', 'x'), row(9.0, 'a', 'exp', time=5, asked=['--set=debug.translation.promotion=true']), row(1.2, 'b', 'y')]
    assert [e['value'] for e in metrics.report(rows[:2], 'M1', {})] == [1.0]
    assert one(rows)['old'] == 1.0
    e = one(rows, base='x', tip='exp')
    assert e['new'] == 9.0 and e['note'] == 'inputs or settings differ'


def test_compare_needs_three_runs_for_noise():
    two = [row(1.0, 'a', 'x'), row(1.1, 'a', 'y'), row(2.0, 'b', 'z')]
    e = one(two)
    assert e['noise'] is None and e['verdict'] == 'no noise known' and e['percent'] == pytest.approx(100 * (2.0 - 1.05) / 1.05)
    e = one(three('a', [1.0, 1.05, 1.1]) + [row(1.08, 'b', 'z', time=9)])
    assert e['noise_runs'] == 3 and e['noise'] == pytest.approx(100 * 0.1 / 1.05) and e['verdict'] == 'within noise'
    assert one(three('a', [1.0, 1.05, 1.1]) + [row(2.0, 'b', 'z', time=9)])['verdict'] == 'worse'
    assert one(three('a', [1.0, 1.05, 1.1]) + [row(0.5, 'b', 'z', time=9)])['verdict'] == 'better'


def test_compare_refuses_two_machines():
    with pytest.raises(SystemExit, match='never compared across machines'):
        metrics.compare([row(1, 'a'), row(1, 'b', 'z', machine='M2')], 'a', 'b', 'M1')
    with pytest.raises(SystemExit, match='never compared across machines'):
        metrics.compare([row(1, 'a'), row(1, 'b', 'z', machine='M2')], 'r1', 'z', 'M1')       # run ids too
    with pytest.raises(SystemExit, match='never compared across machines'):
        metrics.report([row(1, machine='M2'), row(1, run='z', machine='M3')], 'M1', {})


@pytest.mark.parametrize('tip', [row(2.0, 'b', 'z', note='> cap'), row(None, 'b', 'z', note='capped'),
                                 row(2.0, 'b', 'z', valid=False), row(2.0, 'b', 'z', inputs={'kernel': 'other'}),
                                 row(2.0, 'b', 'z', ram_mib=4096)])
def test_no_percentage_without_a_clean_comparable_value(tip):
    e = one(three('a', [1.0, 1.0, 1.0]) + [tip])
    assert e['percent'] is None and e['verdict'] == 'not comparable' and e['note']


def test_an_invalid_run_is_no_baseline():
    e = one([row(1.0, 'a', 'x'), row(9.0, 'a', 'y', valid=False, time=2), row(1.0, 'b', 'z')])
    assert e['old'] == 1.0 and e['percent'] == 0


def test_report_puts_the_control_beside_and_refuses_an_unequal_one():
    control_of = {CHECK: CONTROL}
    qemu = row(3.0, run='q', check=CONTROL)
    e, = metrics.report([row(1.0), qemu], 'M1', control_of)
    assert e['control']['speedup'] == pytest.approx(3.0) and e['control']['value'] == 3.0
    for bad in (dict(qemu, settings=dict(SETTINGS, ram_mib=4096)), dict(qemu, inputs={'kernel': 'other'}),
                dict(qemu, note='> cap')):
        e, = metrics.report([row(1.0), bad], 'M1', control_of)
        assert e['control']['speedup'] is None
    text = metrics.format_report(metrics.report([row(1.0), qemu], 'M1', control_of), True)
    assert '| natemu 1v | control 1v | speed-up | noise |' in text and '3.0×' in text and '`guest-switch-qemu`' in text


def test_a_drivers_check_finds_its_control():
    """A driver's check is named under its case: like the case, or a benchmark of its own that the control has too."""
    a, b, other = row(1.0, check=f'{CHECK}::guest-switch'), row(3.0, run='q', check=f'{CONTROL}::guest-switch-qemu'), 'tests/x/family.toml::s'
    e, = metrics.report([a, b], 'M1', {CHECK: CONTROL})
    assert e['control']['speedup'] == pytest.approx(3.0) and '`guest-switch`' in metrics.format_report([e], True)
    rows = [row(v, check=f'{other}/{case}::{c}') for case, v in (('n', 1.0), ('q', 2.0)) for c in ('add', 'mul')]
    got = metrics.report(rows, 'M1', {f'{other}/n': f'{other}/q'})
    assert [(e['check'], e['control']['check']) for e in got] == [(f'{other}/n::{c}', f'{other}/q::{c}') for c in ('add', 'mul')]


def test_the_control_of_guest_switch_is_named_in_its_family():
    assert metrics.controls()[CHECK] == CONTROL


def test_guest_switch_records_the_mean_of_its_two_passes(tmp_path):
    paths.use_test_scripts()
    import sys
    sys.path.insert(0, str(paths.repo_root() / 'tests' / 'bench'))
    import switch_report
    runs = [{n: dict(ns_per_op=ns) for n in switch_report.ROWS} for ns in (400.0, 436.0)]
    switch_report.record_metrics(tmp_path, runs, SETTINGS)
    lines = [json.loads(l) for l in (tmp_path / 'metrics.jsonl').read_text().splitlines()]
    assert [l['metric'] for l in lines] == list(switch_report.ROWS)
    assert lines[0]['value'] == pytest.approx(0.418) and lines[0]['unit'] == 'us'


def test_a_changed_toolchain_makes_the_commit_dirty(tmp_path):
    import subprocess
    git = lambda *a: subprocess.run(['git', '-C', str(tmp_path), '-c', 'user.name=t', '-c', 'user.email=t@t', *a], check=True, capture_output=True)
    git('init', '-q'); (tmp_path / 'rust-toolchain.toml').write_text('1'); (tmp_path / 'README').write_text('1')
    git('add', '-A'); git('commit', '-qm', 'x')
    (tmp_path / 'README').write_text('2')
    assert not metrics.measured_commit(root=tmp_path).endswith('+dirty')
    (tmp_path / 'rust-toolchain.toml').write_text('2')
    assert metrics.measured_commit(root=tmp_path).endswith('+dirty')
