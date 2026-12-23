"""What a case uses (testkit.uses): names are checked at collection, tools before anything starts, builds are prepared and
handed to the script; and the builds themselves (testkit.artifacts), with cargo replaced."""
import pathlib
import sys
import types

import pytest

from testkit import artifacts, family, inputs, paths, resources, uses
from testkit.harness import Requirement
from testkit.prepare import BuildFailure

TOML = '''[family]
name = "t"
[[suite]]
name = "s"
kind = "judged"
harness = "h.py:H"
uses = {suite}
[suite.cases.a]
uses = {case}
[suite.cases.b]
'''
HARNESS = '''
import os, pathlib
from testkit.harness import CaseResult, Requirement
class H:
    def cases(self, fam, suite): return list(suite.extra['cases'])
    def requirements(self, fam, suite, variant): return [Requirement('stub', 'made')]
    def resolve(self, req): return []
    def run(self, batch, config):
        with open(os.environ['STARTED'], 'a') as f: f.write(''.join(i.case for i in batch))
        return {i.nodeid: CaseResult('passed', category=os.environ.get('CATEGORY')) for i in batch}
'''


def make(pytester, suite='[]', case='[]'):
    d = pytester.path / 'tests' / 't'; d.mkdir(parents=True)
    (d / 'family.toml').write_text(TOML.format(suite=suite, case=case)); (d / 'h.py').write_text(HARNESS)
    return d


@pytest.fixture
def run(pytester, monkeypatch, tmp_path):
    monkeypatch.setenv('NATEMU_TEST_CORES', '4,0'); monkeypatch.setenv('NATEMU_TEST_WINDOW', '600,0')
    (tmp_path / 'run').mkdir()
    monkeypatch.setenv('TESTKIT_RUN_DIR', str(tmp_path / 'run')); monkeypatch.setenv('STARTED', str(tmp_path / 'started'))

    def go(*args, path='/usr/bin:/bin:/usr/sbin:/sbin'):        # no Homebrew: no nasm
        monkeypatch.setenv('PATH', path)
        r = pytester.runpytest_subprocess('-p', 'testkit.plugin', *args, 'tests')
        f = tmp_path / 'started'
        return r.ret, r.stdout.str() + r.stderr.str(), f.read_text() if f.exists() else ''
    return go


def test_a_missing_tool_stops_the_run_before_anything_starts(pytester, run):
    make(pytester, case='["nasm"]')
    ret, out, started = run()
    assert ret == 1 and started == '', out
    assert 'nasm: no nasm on PATH' in out and 'brew install nasm' in out and 'needed by 1 case(s): s/a' in out, out
    ret, out, started = run('-k', 's/b')        # a selection that does not need it runs
    assert ret == 0 and started == 'b', out


def test_a_cached_result_does_not_hide_a_missing_tool(pytester, run, monkeypatch):
    monkeypatch.setenv('CATEGORY', 'reused')
    make(pytester, suite='["nasm"]')
    for args in ((), ('--gate',), ('--testkit-prepare-only',)):
        ret, out, started = run(*args)
        assert ret == 1 and started == '' and 'needed by 2 case(s): s/a, s/b' in out, out


def test_a_present_tool_changes_nothing(pytester, run, tmp_path):
    make(pytester, suite='["nasm"]')
    fake = tmp_path / 'bin'; fake.mkdir()
    for n in ('nasm', 'ndisasm'): (fake / n).write_text('#!/bin/sh\n'); (fake / n).chmod(0o755)
    ret, out, started = run(path=f'{fake}:/usr/bin:/bin:/usr/sbin:/sbin')
    assert ret == 0 and sorted(started) == ['a', 'b'], out


def test_an_unknown_name_is_a_collection_error(pytester, run):
    make(pytester, case='["nasn"]')
    ret, out, started = run()
    assert ret != 0 and started == '' and "t: s/a: uses 'nasn': no such tool" in out, out


def _item(names, reqs=()):
    suite = family.Suite('s', 'judged', 'x', uses=list(names), extra={'cases': {'c': {}}})
    h = types.SimpleNamespace(requirements=lambda *a: list(reqs), resolve=None)
    return types.SimpleNamespace(fam=types.SimpleNamespace(name='f'), suite=suite, case='c', variant=family.Variant(()), harness=h, nodeid='f::s/c')


def test_one_message_lists_every_missing_tool_also_those_that_make_a_build(monkeypatch):
    monkeypatch.setattr(uses, 'tools', lambda: {
        'here': {'brew': 'h', 'programs': ['sh']}, 'gone': {'brew': 'g', 'programs': ['no-such-program']},
        'lib': {'install': 'see its page', 'files': [['/nonexistent/a', '/nonexistent/b']], 'used_by': ['natemu', 'campaign-image']},
        'unneeded': {'brew': 'u', 'programs': ['no-such-program'], 'used_by': ['fexc']}})
    text = uses.missing_tools([_item(['here', 'gone']), _item(['natemu'])])
    assert 'gone: no no-such-program on PATH' in text and 'lib: no /nonexistent/a or /nonexistent/b' in text
    assert 'brew install g' in text and 'see its page' in text and 'unneeded' not in text and 'here:' not in text
    assert 'lib:' in uses.missing_tools([_item([], [Requirement('campaign-image', 'ltp')])])        # by a requirement's kind too
    assert uses.missing_tools([_item(['here'])]) is None


def test_container_is_not_needed_when_an_x86_machine_builds(monkeypatch):
    monkeypatch.setattr(uses, 'tools', lambda: {'container': {'brew': 'container', 'programs': ['no-such-program'],
                                                             'used_by': ['input-root', 'bench-image']}})
    root, bench = _item([], [Requirement('input-root', 'root')]), _item([], [Requirement('artifact', 'bench-image')])
    monkeypatch.setattr(artifacts, 'container_builder', lambda: 'local'); monkeypatch.setattr(artifacts, 'bench_builder', lambda: 'local')
    assert uses.missing_tools([root]) and uses.missing_tools([bench])
    monkeypatch.setattr(artifacts, 'container_builder', lambda: 'ssh:u@h')
    assert uses.missing_tools([root]) is None and uses.missing_tools([bench])


def test_a_name_means_one_thing_and_used_by_names_something():
    kinds = [set(uses.tools()), set(artifacts.RESOLVERS), set(inputs.RESOLVERS), set(resources.declarations())]
    for i, a in enumerate(kinds):
        for b in kinds[i + 1:]: assert not a & b
    sys.path.insert(0, str(paths.repo_root() / 'tests' / 'boot'))
    import built_inputs
    known = set.union(*kinds) | set(built_inputs.BUILDERS) | {'campaign-image', 'nextest-build'}
    for t, d in uses.tools().items():
        assert ('brew' in d) != ('install' in d) and ('programs' in d or 'files' in d), t
        assert set(d.get('used_by', [])) <= known, (t, set(d['used_by']) - known)


# --- the builds ---

@pytest.fixture
def cargo(tmp_path, monkeypatch):
    """A repository with one source file and a cargo that copies it into the binary asked for."""
    repo = tmp_path / 'repo'; (repo / 'crates/host').mkdir(parents=True)
    (repo / 'crates/a.rs').write_text('one\n'); (repo / 'crates/b.rs').write_text('b\n'); (repo / 'crates/host/entitlements.plist').write_text('p')
    import subprocess
    g = lambda *a: subprocess.run(['git', '-C', str(repo), '-c', 'user.email=t@t', '-c', 'user.name=t', *a], check=True, capture_output=True)
    g('init', '-q'); g('add', '.'); g('commit', '-qm', 'A')
    monkeypatch.setattr(paths, 'repo_root', lambda: repo)
    monkeypatch.delenv('TESTKIT_ARTIFACTS', raising=False); monkeypatch.setenv('TESTKIT_ARTIFACTS', '{}')
    calls = []

    def run(cmd, **kw):
        cmd = [str(c) for c in cmd]; calls.append(cmd)
        if cmd[0] == 'cargo' and 'build' in cmd:
            rel = 'release/natemu-host' if 'natemu-host' in cmd else artifacts.RUNTIME
            f = pathlib.Path(kw['env']['CARGO_TARGET_DIR']) / rel
            f.parent.mkdir(parents=True, exist_ok=True)
            f.write_text((pathlib.Path(kw['cwd']) / 'crates/a.rs').read_text() + (cmd[cmd.index('--features') + 1] if '--features' in cmd else ''))
        elif cmd[0] == 'xcrun': pathlib.Path(cmd[-1]).write_text('program')
    monkeypatch.setattr(artifacts, '_run', run)
    return types.SimpleNamespace(repo=repo, calls=calls, builds=lambda: [c for c in calls if 'build' in c])


def test_each_feature_resident_is_its_own_build(cargo):
    got = {n: artifacts.resolve(n)[0].read_text() for n in artifacts.RUNTIME_FEATURES}
    assert got == {n: 'one\n' + f for n, f in artifacts.RUNTIME_FEATURES.items()}
    assert len(cargo.builds()) == len(got)
    artifacts.resolve('perf-runtime')
    assert len(cargo.builds()) == len(got)            # pinned for the run


def test_hooks_builds_a_signed_host_and_its_resident(cargo):
    n = artifacts.hooks()
    assert n.host.read_text() == n.runtime.read_text() == 'one\nio-test-hooks'
    assert [c[-1].endswith('release/natemu-host') for c in cargo.calls if c[0] == 'codesign'] == [True]
    assert artifacts.hooks() == n and len(cargo.builds()) == 2


def test_a_patched_resident_never_touches_the_checkout(cargo):
    edit = [('crates/a.rs', 'one', 'two')]
    assert artifacts.patched_runtime(edit).read_text() == 'two\n'
    assert artifacts.patched_runtime([]).read_text() == 'one\n'
    assert (cargo.repo / 'crates/a.rs').read_text() == 'one\n'
    n = len(cargo.builds()); artifacts.patched_runtime(edit); assert len(cargo.builds()) == n
    (cargo.repo / 'crates/b.rs').unlink()
    artifacts.patched_runtime([])
    copies = list((paths.cache_root() / 'build-tmp').glob('*-patched/src/crates/*.rs'))
    assert [c.name for c in copies] == ['a.rs'] and copies[0].read_text() == 'one\n'      # a deleted source leaves the copy
    for bad in ('absent', 'o'), ('crates', 'x'):
        with pytest.raises(BuildFailure, match='pattern not found'): artifacts.patched_runtime([('crates/a.rs', *bad)])
