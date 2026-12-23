import unittest
import sys

from testkit import paths
from testkit.harness import units

LIBTEST = '\n'.join([
    '{"type":"suite","event":"started","test_count":3}',
    '{"type":"test","event":"ok","name":"natemu-abi::natemu_abi$clock::tests::monotonic","exec_time":0.01}',
    '{"type":"test","event":"failed","name":"natemu-abi::natemu_abi$x::y","stdout":"boom"}',
    '{"type":"test","event":"ignored","name":"natemu-abi::natemu_abi$x::z"}',
    'not json'])


def test_nextest_libtest_json_parse():
    subs = units.parse_libtest_json(LIBTEST)
    assert [(s.name, s.outcome) for s in subs] == [('natemu-abi::natemu_abi::clock::tests::monotonic', 'passed'),
                                                  ('natemu-abi::natemu_abi::x::y', 'failed'),
                                                  ('natemu-abi::natemu_abi::x::z', 'skipped')]
    assert subs[1].longrepr == 'boom'


def test_python_cases_match_unittest_discover():
    tools = str(paths.repo_root() / 'tools')
    sys.path.insert(0, tools)
    try:
        suite = unittest.TestLoader().discover(tools, 'test_*.py')
    finally:
        sys.path.remove(tools)

    def walk(s):
        for t in s:
            yield from walk(t) if isinstance(t, unittest.TestSuite) else [t]
    mods = {type(t).__module__ for t in walk(suite)}
    found = units.python_test_files()
    files = {f.removeprefix('tools/').removesuffix('.py').replace('/', '.') for f in found if f.startswith('tools/')}
    assert files == mods
    root = paths.repo_root()        # next to the scripts they test (tests/README.md), and the framework's own
    beside = {f for f in found if not f.startswith('tools/')}
    assert beside == {
        p.relative_to(root).as_posix() for g in ('tests/*/test_*.py', 'testkit/tests/test_*.py') for p in root.glob(g)}
    assert beside


def test_nextest_rest_of_is_the_complement_of_the_named_filters():
    import pytest
    from types import SimpleNamespace as NS
    a = NS(name='a', params={'tool': 'nextest', 'filter': 'package(x)'})
    b = NS(name='b', params={'tool': 'nextest', 'filter': 'test(/y/)'})
    rest = NS(name='rest', params={'tool': 'nextest', 'rest_of': ['a', 'b']})
    fam = NS(name='f', suites=[a, b, rest])
    assert units.Units.nextest_filter(fam, a) == ['-E', '(package(x))']
    assert units.Units.nextest_filter(fam, rest) == ['-E', 'not (package(x)) & not (test(/y/))']
    assert units.Units.nextest_filter(fam, NS(name='p', params={'tool': 'nextest'})) == []
    with pytest.raises(ValueError, match='rest_of names'):
        units.Units.nextest_filter(fam, NS(name='r', params={'rest_of': ['nope']}))
    with pytest.raises(ValueError, match='widen'):
        units.Units.nextest_filter(fam, NS(name='r', params={'filter': 'x', 'args': ['-E', 'y']}))


def test_the_unit_familys_rust_suites_are_consistent():
    from testkit import family
    f = family.load(paths.repo_root() / 'tests' / 'unit' / 'family.toml')
    for s in f.suites:
        if s.params.get('tool') == 'nextest': units.Units().cases(f, s)



def test_nextest_suites_build_in_preparation_and_skip_cargo_when_the_stamp_is_current(tmp_path, monkeypatch):
    """The test binaries are a requirement of every nextest suite (built under preparation's claim, never in rust-timed's
    exclusive window); with the stamp current nothing runs, and a stale stamp while peeking asks for the claim."""
    import pytest
    from types import SimpleNamespace as NS
    from testkit import artifacts, cache
    reqs = units.HARNESS.requirements(None, NS(params={'tool': 'nextest'}), None)
    assert units.NEXTEST_BUILD in reqs
    assert units.NEXTEST_BUILD not in units.HARNESS.requirements(None, NS(params={'tool': 'pytest'}), None)
    monkeypatch.setenv('CARGO_TARGET_DIR', str(tmp_path))
    monkeypatch.setattr(artifacts, 'source_key', lambda *a: 'key-1')
    ran = []
    monkeypatch.setattr(units.subprocess, 'run', lambda *a, **k: ran.append(a) or NS(returncode=0, stdout='', stderr=''))
    monkeypatch.setattr(artifacts, 'nextest', lambda: tmp_path / 'cargo-nextest')
    with cache.peek(), pytest.raises(cache.Miss):
        units.nextest_build()
    assert not ran
    assert units.nextest_build() == [] and len(ran) == 1 and '--no-run' in ran[0][0]
    assert (tmp_path / 'debug' / '.testkit-nextest-build').read_text() == 'key-1'
    with cache.peek():
        assert units.nextest_build() == []
    assert len(ran) == 1
