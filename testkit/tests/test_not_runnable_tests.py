"""A case that runs some of its tests and cannot run others here (`case::test`, category not-runnable): the gate is
incomplete, and a capable machine completes it by running the case."""
import json
import re

HARNESS = '''
import os
from testkit.harness import CaseResult, SubResult


class Some:
    def cases(self, fam, suite): return ['c']
    def requirements(self, fam, suite, variant): return []
    def run(self, batch, config):
        here = os.environ.get('HAS_IT') == '1'
        sub = SubResult('t', 'passed') if here else SubResult('t', 'skipped', 'not on this Mac: x', category='not-runnable')
        return {i.nodeid: CaseResult('passed', sub=[SubResult('u', 'passed'), sub]) for i in batch}
'''


def test_a_gate_lists_a_test_no_machine_ran_and_complete_runs_its_case(pytester, monkeypatch, tmp_path):
    d = pytester.path / 'tests' / 'part'
    d.mkdir(parents=True)
    (d / 'harness.py').write_text(HARNESS)
    (d / 'family.toml').write_text('[family]\nname = "part"\n[[suite]]\nname = "s"\nkind = "judged"\nharness = "harness.py:Some"\n')
    args = ('-p', 'testkit.plugin', '--testkit-inprocess', '--gate', '--rootdir', str(pytester.path))
    run = lambda name, has, *more: (monkeypatch.setenv('HAS_IT', has), monkeypatch.setenv('TESTKIT_RUN_DIR', str(tmp_path / name)),
                                    (tmp_path / name).mkdir(), pytester.runpytest_subprocess(*args, *more, 'tests'))[-1]
    first = run('m2', '0')
    assert first.ret == 1 and 'DID NOT RUN ON THIS MACHINE' in first.stdout.str() and 's/c::t' in first.stdout.str(), first.stdout.str()
    items = json.loads((tmp_path / 'm2' / 'coverage.json').read_text())['items']
    assert sorted(v for n, v in items.items() if '::t' in n or '::u' in n) == ['not-runnable', 'passed'], items
    second = run('m4', '1', '--complete', str(tmp_path / 'm2'))
    assert second.ret == 0 and 'DID NOT RUN' not in second.stdout.str(), second.stdout.str()
    third = run('other', '0', '--with-run', str(tmp_path / 'm4'))
    assert third.ret == 0 and 'DID NOT RUN' not in third.stdout.str(), third.stdout.str()


def test_a_cases_many_results_do_not_push_the_progress_past_100_percent(pytester, monkeypatch, tmp_path):
    d = pytester.path / 'tests' / 'part'
    d.mkdir(parents=True)
    (d / 'harness.py').write_text(HARNESS)
    (d / 'family.toml').write_text('[family]\nname = "part"\n[[suite]]\nname = "s"\nkind = "judged"\nharness = "harness.py:Some"\n')
    monkeypatch.setenv('HAS_IT', '1'); monkeypatch.setenv('TESTKIT_RUN_DIR', str(tmp_path))
    r = pytester.runpytest_subprocess('-v', '-p', 'testkit.plugin', '--testkit-inprocess', '--rootdir', str(pytester.path), 'tests')
    shown = [int(p) for p in re.findall(r'\[ *(\d+)%\]', r.stdout.str())]
    assert r.ret == 0 and shown and max(shown) == 100, r.stdout.str()


def test_the_progress_counts_a_variants_report():
    """An item's id keeps `case[variant]` whole; the id its report's text is parsed into splits the variant off."""
    from types import SimpleNamespace as N

    from _pytest.nodeid import NodeId
    from testkit.plugin import Collected
    text = 'tests/faults/family.toml::slice1/i7::a@low/b[max_block=0]'
    item = N(nodeid=text, id=NodeId(path='tests/faults/family.toml', names=('slice1/i7', 'a@low/b[max_block=0]')))
    assert item.id != NodeId.parse(text)
    seen = Collected([item]); seen.add(NodeId.parse(text))
    assert len(seen) == 1
    seen.add(item.id); seen.add(NodeId.parse(text + '::sub'))
    assert len(seen) == 1
