import pytest
from _pytest.reports import TestReport

from testkit import known_bugs, paths

BUGS = '''[bug.b1]
note = "wrong thing"
cases = ["s/c1::sub-a", "s/c2[*]"]
message = "boom|at line \\\\d+"
'''


def rep(nodeid, outcome, longrepr='boom', props=(), when='call'):
    return TestReport(nodeid, ('tests/f/family.toml', 0, nodeid), {}, outcome, None if outcome == 'passed' else longrepr, when,
                      user_properties=props)


def tracker(tmp_path):
    (tmp_path / 'tests' / 'f').mkdir(parents=True, exist_ok=True)
    (tmp_path / 'tests' / 'f' / 'known-bugs.toml').write_text(BUGS)
    known_bugs._bugs.cache_clear()
    return known_bugs.Tracker(tmp_path)


def cat(r):
    return dict(r.user_properties).get('testkit')


def test_known_failure_is_reported_not_failed(tmp_path):
    t = tracker(tmp_path)
    r = t.adjust(rep('tests/f/family.toml::s/c2[fp=fast]', 'failed'))
    assert r.skipped and cat(r) == 'known-bug' and 'b1: wrong thing' in r.longrepr[2]
    assert dict(r.user_properties)['testkit-failure'] == 'boom'


def test_known_bug_that_passes_is_flagged(tmp_path):
    r = tracker(tmp_path).adjust(rep('tests/f/family.toml::s/c2[fp=fast]', 'passed'))
    assert r.passed and cat(r) == 'known-bug-passed'


def test_case_failing_only_through_known_sub_results_is_known(tmp_path):
    t = tracker(tmp_path)
    t.adjust(rep('tests/f/family.toml::s/c1::sub-a', 'failed'))
    t.adjust(rep('tests/f/family.toml::s/c1::sub-b', 'passed'))
    r = t.adjust(rep('tests/f/family.toml::s/c1', 'failed', 'exit 1'))
    assert r.skipped and cat(r) == 'known-bug'


def test_one_real_sub_result_failure_keeps_the_case_failed(tmp_path):
    t = tracker(tmp_path)
    t.adjust(rep('tests/f/family.toml::s/c1::sub-a', 'failed'))
    other = t.adjust(rep('tests/f/family.toml::s/c1::sub-z', 'failed'))
    assert other.failed
    r = t.adjust(rep('tests/f/family.toml::s/c1', 'failed', 'exit 1'))
    assert r.failed and cat(r) is None


def test_unrelated_failure_untouched(tmp_path):
    r = tracker(tmp_path).adjust(rep('tests/f/family.toml::s/c9', 'failed'))
    assert r.failed and cat(r) is None


def test_a_sub_result_whose_name_holds_colons_counts_for_its_case(tmp_path):
    """A cargo test's sub-result is `rust/all::crate::module::tests::name`: its case is the node id's first two parts
    (family file and case), not everything before the last `::` (run 20261119-031719-c15f: rust/all stayed failed)."""
    (tmp_path / 'tests' / 'f').mkdir(parents=True)
    (tmp_path / 'tests' / 'f' / 'known-bugs.toml').write_text(
        '[bug.b2]\nnote = "timing"\nmessage = "boom"\ncases = ["u/all::natemu::virtio::block::tests::slow"]\n')
    known_bugs._bugs.cache_clear()
    t = known_bugs.Tracker(tmp_path)
    t.adjust(rep('tests/f/family.toml::u/all::natemu::virtio::block::tests::slow', 'failed'))
    t.adjust(rep('tests/f/family.toml::u/all::natemu::virtio::block::tests::fast', 'passed'))
    r = t.adjust(rep('tests/f/family.toml::u/all', 'failed', '1 failed: natemu::virtio::block::tests::slow'))
    assert r.skipped and cat(r) == 'known-bug'
    t.adjust(rep('tests/f/family.toml::u/all::natemu::other::tests::real', 'failed'))
    assert t.adjust(rep('tests/f/family.toml::u/all', 'failed', 'exit 1')).failed       # a real one keeps it failed


C2 = 'tests/f/family.toml::s/c2[fp=fast]'
C1 = 'tests/f/family.toml::s/c1'


def test_every_line_of_the_failure_must_be_the_bugs(tmp_path):
    t = tracker(tmp_path)
    assert cat(t.adjust(rep(C2, 'failed', '\nboom\n  at line 12\n'))) == 'known-bug'
    for text in ('boom\nand rbx=1, want 0', 'bang', 'boom!', 'a boom', ''):          # a new failure of the same check
        r = t.adjust(rep(C2, 'failed', text))
        assert r.failed and cat(r) is None, text


def test_a_new_failure_of_a_known_sub_result_keeps_the_case_failed(tmp_path):
    t = tracker(tmp_path)
    assert t.adjust(rep(C1 + '::sub-a', 'failed', 'boom\nnew')).failed
    assert t.adjust(rep(C1, 'failed', 'exit 1')).failed


def test_a_missing_check_or_an_error_is_never_excused(tmp_path):
    for bad in (rep(C1 + '::sub-a', 'failed', props=[('testkit', 'missing')]),
                rep(C1 + '::sub-a', 'failed', props=[('testkit-own-failure', '1')]),
                rep(C2, 'failed', longrepr=RuntimeError('boom')), rep(C2, 'failed', when='setup')):
        assert tracker(tmp_path).adjust(bad).failed, bad
    # the check failed as known, but the case ended otherwise than by its checks (a crash after them)
    t = tracker(tmp_path)
    assert t.adjust(rep(C1 + '::sub-a', 'failed')).skipped
    assert t.adjust(rep(C1, 'failed', 'exit -11', props=[('testkit-own-failure', '1')])).failed


def test_a_flaky_check_is_not_called_fixed(tmp_path):
    assert cat(tracker(tmp_path).adjust(rep(C2, 'passed', props=[('testkit', 'flaky')]))) == 'flaky'


def test_an_entry_without_a_message_stops_the_collection(tmp_path):
    (tmp_path / known_bugs.FILE).write_text('[bug.b]\nnote = "n"\ncases = ["s/c"]\n')
    with pytest.raises(ValueError, match='needs message'): known_bugs.check(tmp_path)


def test_the_entries_match_the_failures_they_were_written_for():
    """Texts from real failures, each with a failure of the same test that is another bug."""
    root = paths.repo_root()
    kicks, block = 'tests/smp/family.toml::smp/kicks::adversarial', 'tests/unit/family.toml::rust/all::natemu::natemu::virtio::' \
        'block::tests::abandoned_blocked_worker_retains_only_owned_resources_until_it_retires'
    test = block.split('natemu::natemu::')[1]
    head = f"\nthread '{test}' (270150149) panicked at crates/host/src/virtio/block.rs:2464:14:\n"
    tail = ("\nnote: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n\nthread 'natemu-disk' (270150151) "
            "panicked at crates/host/src/virtio/block.rs:2436:53:\ncalled `Result::unwrap()` on an `Err` value: RecvError\n")
    for node, known, other in (
            (kicks, "no stop at ['rearms']", "no stop at ['dispatch']"),
            (kicks, "no stop at ['rearms', 'resident']", "no stop at ['exit', 'resident']"),
            (block, head + 'the abandoned worker did not retire within 1 s: Timeout' + tail,
             head + 'called `Result::unwrap()` on an `Err` value: Timeout' + tail)):
        assert cat(known_bugs.Tracker(root).adjust(rep(node, 'failed', known))) == 'known-bug', known
        assert known_bugs.Tracker(root).adjust(rep(node, 'failed', other)).failed, other
