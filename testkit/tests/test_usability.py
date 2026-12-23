"""`status` names what runs and how far it is; a selection that matches nothing is refused before a run exists."""
import json
import os
import subprocess
import sys
import time

from testkit import paths, precheck, runs
from testkit.sched.policy import Request
from testkit.sched.pool import Pool

FAM = 'testkit/tests/fixtures/sleepfam/family.toml'


def natemu_test(*args):
    root = str(paths.repo_root())
    return subprocess.run([sys.executable, '-m', 'testkit', *args], capture_output=True, text=True, cwd=root,
                          env=dict(os.environ, PYTHONPATH=root))


def test_a_selection_that_matches_nothing_is_refused_before_a_run_exists():
    before = set(paths.runs_dir().glob('*'))
    for args, hint in ((['-k', 'sharde', FAM], 'closest: shared'),
                       ([f'{FAM}::sleepfam/sharde'], '::'),
                       (['testkit/tests/fixtures/sleepfan'], 'testkit/tests/fixtures/sleepfam'),
                       (['--tier', 'bench', '-k', 'shared', FAM], 'match outside this tier')):
        for command in ('submit', 'run'):
            r = natemu_test(command, *args)
            assert r.returncode == 4 and not r.stdout.strip(), (args, r.stdout, r.stderr)
            assert 'nothing was queued or built' in r.stderr and hint in r.stderr, (args, r.stderr)
            made = [f for d in set(paths.runs_dir().glob('*')) - before for f in d.glob('run.json') if json.loads(f.read_text())['args'] == args]
            assert not made, made           # (other runs of this checkout may start meanwhile)
    assert not precheck.refused(['-k', 'shared', str(paths.repo_root() / FAM)])


def test_help_shows_natemus_options_before_pytests():
    for args in (['run', '--help'], ['submit', '-h'], ['--help']):
        out = natemu_test(*args).stdout
        assert 0 < out.index('--gate') < out.index("pytest's options pass through"), out
    assert '--testkit-worker' not in out


def test_status_names_the_test_and_forgets_dead_runs(monkeypatch, tmp_path):
    monkeypatch.setenv('NATEMU_TEST_CORES', '4,0')
    now = time.time()

    def record(rid, recorded):
        d = tmp_path / rid; d.mkdir()
        (d / 'run.json').write_text(json.dumps({'pid': os.getpid(), 'started': recorded, 'worktree': '/x/tree'}))
        f = runs._registry() / f'{rid}.json'
        f.write_text(json.dumps({'dir': str(d), 'pid': os.getpid()}))
        os.utime(f, (recorded, recorded))
        return d

    # a live pid that is not the recording process (reused): a run killed weeks ago
    record('old-run', now - 30 * 86400)
    d = record('new-run', now)
    pool = Pool()
    req = Request(id='new-run:a', owner_pid=os.getpid(), cores=1, exclusive=False, perf=False, priority=1, asked=now,
                  expected=600.0, label='fam/suite', worktree='tree', run='new-run')
    pool.submit(req)
    assert pool.poll(req.id)
    (d / 'progress.json').write_text(json.dumps({'total': 9, 'passed': 4, 'failed': 1, 'units': {
        req.id: {'test': 'tests/fam/family.toml::suite/case', 'items': 1, 'done': 0}}}))
    out = runs.status(None)
    assert 'old-run' not in out, out
    assert 'tests/fam/family.toml::suite/case' in out and '4 passed and 1 failed of 9 tests' in out, out
    assert 'ends in 10 min' in out or 'ends in 9 min' in out, out
    assert 'ended without a result' in runs.describe('old-run')
