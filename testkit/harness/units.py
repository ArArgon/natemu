"""Unit suites (spec R3.8, R6.3a): Rust tests through cargo-nextest and the Python tool tests, each test reported as its
own result under the suite's item.

    [[suite]] harness = "units"  params = { tool = "nextest", fexc = true }
    [[suite]] harness = "units"  params = { tool = "nextest", filter = "package(x) | test(/y/)" }      # those tests only
    [[suite]] harness = "units"  params = { tool = "nextest", rest_of = ["SUITE", ...] }   # every test their filters leave
    [[suite]] harness = "units"  params = { tool = "nextest", env = { VARIABLE = "BUILD" }, args = [...] }   # a build's path
    [[suite]] harness = "units"  params = { tool = "pytest", include = [...], exclude = [...] }

A nextest suite runs as many test threads as it claims cores. `filter` and `rest_of` split one test list into suites
that run side by side (the slow disk tests on two cores, the rest on four) without a test falling between them: the rest
is computed from the other suites' own filters.

The Rust test binaries are built in preparation (`nextest_build`), not by the first suite to start: that was rust-timed,
whose exclusive window then held the machine for the whole debug build (66 s in the Dec 2 gate) to run one 0.04 s test.
"""
import fnmatch
import json
import os
import pathlib
import subprocess
import sys
import tempfile
import time
import xml.etree.ElementTree as ET

from testkit import artifacts, cache, paths, resources
from testkit.harness import CaseResult, Requirement, SubResult
from testkit.prepare import BuildFailure

NEXTEST_BUILD = Requirement('nextest-build', 'workspace')
CARGO_NEXTEST = ['cargo', '+1.97.0', 'nextest', 'run', '--offline', '--locked']


def _target_dir() -> pathlib.Path:
    return pathlib.Path(os.environ.get('CARGO_TARGET_DIR', paths.repo_root() / 'target'))


def nextest_build() -> list:
    """Every Rust test binary of the workspace, built into the worktree's target/ as the suites build them (`cargo
    nextest run --no-run`), under preparation's shared claim. A stamp holding the sources' key skips cargo (and the
    claim) when nothing changed since; a suite still rebuilds whatever changed after it, as before."""
    k = artifacts.source_key(artifacts.NATEMU_SOURCES, 'nextest-build-v1')
    stamp = _target_dir() / 'debug' / '.testkit-nextest-build'
    if stamp.is_file() and stamp.read_text() == k: return []
    if cache._peeking: raise cache.Miss('nextest-build')
    env = dict(os.environ, PATH=f'{artifacts.nextest().parent}:{os.environ.get("PATH", "")}')
    r = subprocess.run([*CARGO_NEXTEST, '--no-run'], cwd=paths.repo_root(), env=env, capture_output=True, text=True)
    if r.returncode != 0: raise BuildFailure('cargo nextest run --no-run', (r.stderr or r.stdout)[-1500:])
    stamp.parent.mkdir(parents=True, exist_ok=True)
    stamp.write_text(k)
    return []


def python_test_files() -> list[str]:
    """The Python unit tests: what `unittest discover -s tools -p 'test_*.py'` loads (tools/ itself, and packages below
    it), the test_*.py files of tests/lib and of the family folders, next to the scripts they test, and the framework's own."""
    root = paths.repo_root()
    tools = root / 'tools'
    out = [p for p in tools.glob('test_*.py')]

    def walk(d):
        for sub in sorted(x for x in d.iterdir() if x.is_dir() and (x / '__init__.py').exists()):
            out.extend(sub.glob('test_*.py')); walk(sub)
    walk(tools)
    out += (root / 'tests').glob('*/test_*.py')
    out += (root / 'testkit' / 'tests').glob('test_*.py')
    return sorted(str(p.relative_to(root)) for p in out)


def _tail(text: str) -> str:
    """The end of a failure's text; a cut is said, so that a known bug's message never stands for lines nobody sees."""
    return text if len(text) <= 4000 else f'[{len(text) - 4000} characters cut]\n{text[-4000:]}'


def parse_libtest_json(text: str) -> list[SubResult]:
    subs = []
    for line in text.splitlines():
        try: e = json.loads(line)
        except ValueError: continue
        if e.get('type') != 'test' or e.get('event') not in ('ok', 'failed', 'ignored'): continue
        outcome = {'ok': 'passed', 'failed': 'failed', 'ignored': 'skipped'}[e['event']]
        name = e['name'].replace('$', '::')
        subs.append(SubResult(name, outcome, _tail(e.get('stdout') or '') if outcome == 'failed' else '',
                              float(e.get('exec_time') or 0)))
    return subs


def parse_junit(path: pathlib.Path) -> list[SubResult]:
    subs = []
    for tc in ET.parse(path).iter('testcase'):
        name = f"{tc.get('classname')}::{tc.get('name')}"
        bad = tc.find('failure') if tc.find('failure') is not None else tc.find('error')
        outcome = 'failed' if bad is not None else 'skipped' if tc.find('skipped') is not None else 'passed'
        text = (bad.get('message', '') + '\n' + (bad.text or '')) if bad is not None else ''
        subs.append(SubResult(name, outcome, _tail(text), float(tc.get('time') or 0), own=tc.find('error') is not None))
    return subs


class Units:
    def cases(self, fam, suite):
        if suite.params.get('tool') == 'nextest':
            self.nextest_filter(fam, suite)          # a misconfigured filter fails collection, not the run
            return ['all']
        inc, exc = suite.params.get('include'), suite.params.get('exclude', [])
        files = python_test_files()
        if inc: files = [f for f in files if any(fnmatch.fnmatch(f, g) for g in inc)]
        return [f for f in files if not any(fnmatch.fnmatch(f, g) for g in exc)]

    def requirements(self, fam, suite, variant):
        need = [Requirement('artifact', 'qemu-system')]
        need += [Requirement('artifact', 'nextest'), NEXTEST_BUILD] if suite.params.get('tool') == 'nextest' else []
        need += [Requirement('artifact', 'natemu'), Requirement('resource', 'debian-netboot-linux')] if suite.params.get('natemu') else []
        return need + ([Requirement('artifact', 'fexc')] if suite.params.get('fexc') else [])

    def resolve(self, req):
        if req.kind == 'resource': return [resources.fetch(req.name)]
        if req == NEXTEST_BUILD: return nextest_build()
        return artifacts.resolve(req.name)

    def run(self, batch, config):
        return {it.nodeid: (self.nextest(it) if it.suite.params.get('tool') == 'nextest' else self.pytest_file(it)) for it in batch}

    def _env(self, it):
        qbin = artifacts.qemu_system()                 # the pinned qemu-img first on PATH
        env = dict(os.environ, NATEMU_REQUIRE_QEMU_IMG='1', NATEMU_QEMU_IMG=str(qbin / 'qemu-img'),
                   PATH=f'{qbin}:{os.environ.get("PATH", "")}')
        if it.suite.params.get('fexc'): env['FEXC'] = str(artifacts.fexc())
        for name, build in it.suite.params.get('env', {}).items(): env[name] = str(artifacts.resolve(build)[0])
        return env

    @staticmethod
    def nextest_filter(fam, suite) -> list[str]:
        """The `-E` argument of a nextest suite's `filter` or `rest_of` (nextest ORs several -E, so this is one). A
        mistake in them is a configuration error, raised when the family is collected (`cases`)."""
        p = suite.params
        parts = [f'({p["filter"]})'] if p.get('filter') else []
        for n in p.get('rest_of', []):
            other = next((s for s in fam.suites if s.name == n), None)
            if other is None or not other.params.get('filter'):
                raise ValueError(f'{fam.name}/{suite.name}: rest_of names {n!r}, which is not a suite of this family with a filter')
            parts.append(f'not ({other.params["filter"]})')
        if parts and '-E' in p.get('args', []):
            raise ValueError(f'{fam.name}/{suite.name}: -E in args beside filter/rest_of would widen the filter (nextest ORs them)')
        return ['-E', ' & '.join(parts)] if parts else []

    def nextest(self, it) -> CaseResult:
        env = self._env(it)
        env['PATH'] = f'{artifacts.nextest().parent}:{env["PATH"]}'
        env['NEXTEST_EXPERIMENTAL_LIBTEST_JSON'] = '1'
        cores = it.suite.needs.cores
        threads = ['--test-threads', str(cores)] if isinstance(cores, int) else []     # "all": nextest's default
        r = subprocess.run([*CARGO_NEXTEST, '--no-fail-fast',
                            '--message-format', 'libtest-json', *threads, *self.nextest_filter(it.fam, it.suite),
                            *it.suite.params.get('args', [])],
                           cwd=paths.repo_root(), env=env, capture_output=True, text=True)
        subs = parse_libtest_json(r.stdout)
        if not subs:
            return CaseResult('failed', f'nextest ran no tests (exit {r.returncode}):\n{r.stderr[-3000:]}')
        bad = [s.name for s in subs if s.outcome == 'failed']
        if bad:     # 100: nextest's status for "tests failed"; any other says that more went wrong
            return CaseResult('failed', f'{len(bad)} failed (nextest exit {r.returncode}): ' + ', '.join(bad[:10]), sub=subs,
                              own=r.returncode != 100)
        if r.returncode != 0: return CaseResult('failed', f'nextest exit {r.returncode}:\n{r.stderr[-3000:]}', sub=subs)
        return CaseResult('passed', sub=subs)

    def pytest_file(self, it) -> CaseResult:
        with tempfile.TemporaryDirectory() as d:
            xml = pathlib.Path(d) / 'j.xml'
            r = subprocess.run([sys.executable, '-m', 'pytest', '-c', '/dev/null', '-p', 'no:cacheprovider', '-q',
                                '--rootdir', str(paths.repo_root()), f'--junitxml={xml}', it.case],
                               cwd=paths.repo_root(), env=self._env(it), capture_output=True, text=True)
            subs = parse_junit(xml) if xml.exists() else []
        if not subs:
            return CaseResult('failed', f'pytest ran nothing (exit {r.returncode}):\n{(r.stdout + r.stderr)[-3000:]}')
        bad = [s.name for s in subs if s.outcome == 'failed']
        return CaseResult('failed' if bad or r.returncode not in (0, 5) else 'passed',
                          f'{len(bad)} failed: ' + ', '.join(bad[:10]) if bad else '', sub=subs,
                          own=r.returncode not in (0, 1, 5))    # 1: tests failed; others: interrupted, internal error


HARNESS = Units()
