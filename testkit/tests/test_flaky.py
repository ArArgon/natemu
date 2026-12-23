"""The one rerun (testkit/flaky.py): what it may excuse and what it leaves. test_driver.py shows a run that uses it."""
import pytest

from testkit import family, flaky
from testkit.flaky import Attempt
from testkit.harness import SubResult as S
from testkit.worker import row_result


def bad(*checks, **kw): return Attempt(False, 'exit 1; log A', list(checks), **kw)
def good(*checks): return Attempt(True, 'exit 0; log B', list(checks))


A, B, NO = S('a', 'passed'), S('b', 'passed'), S('b', 'failed', 'rbx=1, want 0')


def merged(first, second): return {c.name: (c.outcome, c.category) for c in flaky.merge(first, second)}


def test_failed_then_passed_is_flaky():
    assert flaky.excusable(bad(A, NO)) == ''
    a, b = flaky.merge(bad(A, NO), good(A, B))
    assert [(c.name, c.outcome, c.category) for c in (a, b)] == [('a', 'passed', None), ('b', 'passed', 'flaky')]
    assert b.longrepr == 'rbx=1, want 0' and a.record == b.record == {'attempts': 2}


def test_failed_twice_fails_with_both_failures():
    a, b = flaky.merge(bad(A, NO), bad(A, S('b', 'failed', 'rbx=2, want 0')))
    assert b.outcome == 'failed' and b.longrepr.splitlines() == ['rbx=1, want 0', 'rbx=2, want 0']
    assert merged(bad(A, NO), bad(S('a', 'failed', 'x'), B)) == {'a': ('failed', None), 'b': ('passed', 'flaky')}    # another check failed


@pytest.mark.parametrize('first,says', [
    (bad(A, NO, error='exit -11'), 'exit -11'),                              # a crash after the results were written
    (Attempt(False, 'exit 1'), 'no per-case results'),
    (bad(A, B), 'none of its checks did'),
    (bad(A, NO, NO), 'reported twice: b')])
def test_a_rerun_is_only_for_checks_that_ran_and_failed(first, says):
    assert says in flaky.excusable(first)


def test_a_check_lost_in_one_attempt_is_missing():
    assert merged(bad(A, NO), good(A))['b'] == ('failed', 'missing')                                    # the failed check vanished
    assert merged(bad(NO), good(A, B)) == {'b': ('passed', 'flaky'), 'a': ('failed', 'missing')}        # the first attempt stopped early


def test_a_cut_message_says_so():
    assert 'characters cut' in row_result('c', 'fail', ['x' * 1999, 'new'], 'out').longrepr.splitlines()[-1]


def test_rerun_must_give_its_reason(tmp_path):
    head = '[family]\nname = "f"\n[[suite]]\nname = "s"\ndriver = "x:X"\n'
    for i, text in enumerate(('rerun = true\n[suite.cases.c]\n', '[suite.cases.c]\nrerun = true\n', '[suite.cases.c]\nrerun = " "\n')):
        p = tmp_path / str(i) / 'family.toml'; p.parent.mkdir(); p.write_text(head + text)
        with pytest.raises(family.FamilyError, match='rerun = "<the reason'): family.load(p)
