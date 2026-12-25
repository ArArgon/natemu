"""Runs: foreground (`run`) or detached (`submit`), each with a folder under the worktree's .natemu/runs/ (spec R7.4),
registered machine-wide so `status` can show every run's place in the queue (R7.3)."""
import json
import os
import pathlib
import shutil
import subprocess
import sys
import time
import uuid

from testkit import cache, paths, timings

KEEP_RUNS = 20


def new_id() -> str:
    return time.strftime('%Y%m%d-%H%M%S') + '-' + uuid.uuid4().hex[:4]


def _registry() -> pathlib.Path:
    d = paths.state_dir() / 'runs'; d.mkdir(parents=True, exist_ok=True)
    return d


def prune(runs: pathlib.Path) -> None:
    """Keep the newest runs and any run with a `keep` file (R8.5)."""
    if not runs.exists(): return
    ds = sorted((d for d in runs.iterdir() if d.is_dir()), key=lambda d: d.name, reverse=True)
    for d in ds[KEEP_RUNS:]:
        if not (d / 'keep').exists(): shutil.rmtree(d, ignore_errors=True)


def run(args: list[str], run_id: str | None = None) -> int:
    import pytest
    rid = run_id or new_id()
    root = paths.repo_root()
    d = paths.runs_dir(root) / rid
    d.mkdir(parents=True, exist_ok=True)
    (d / 'run.json').write_text(json.dumps({'id': rid, 'pid': os.getpid(), 'args': args, 'worktree': str(root),
                                            'started': time.time()}))
    (_registry() / f'{rid}.json').write_text(json.dumps({'dir': str(d), 'pid': os.getpid()}))
    cache.register_worktree(root)
    prune(paths.runs_dir(root))
    os.environ['TESTKIT_RUN_DIR'] = str(d)
    argv = ['-c', str(root / 'pytest.ini'), '--rootdir', str(root), f'--junitxml={d / "junit.xml"}', *args]
    try:
        code = int(pytest.main(argv))
    finally:
        t = time.time()
        cleanup(rid, root)
        timings.update(d, pytest_end=t, cleanup=[t, time.time()], finished=time.time())
    (d / 'result.json').write_text(json.dumps({'exit': code, 'finished': time.time()}))
    return code


def cleanup(rid: str, worktree: pathlib.Path) -> None:
    """Record what this run used as the worktree's roots, release its lease, and clean the cache to its cap (R8.4)."""
    lease = paths.state_dir() / 'leases' / f'{rid}.json'
    used = json.loads(lease.read_text())['paths'] if lease.exists() else []
    u = paths.state_dir() / 'used'; u.mkdir(parents=True, exist_ok=True)
    import hashlib
    (u / hashlib.sha256(str(worktree).encode()).hexdigest()[:16]).write_text(json.dumps({'worktree': str(worktree), 'paths': used}))
    cache.release(rid)
    roots = set()
    for f in u.glob('*'):
        rec = json.loads(f.read_text())
        if pathlib.Path(rec['worktree']).exists(): roots |= {pathlib.Path(p) for p in rec['paths']}
        else: f.unlink(missing_ok=True)
    cache.gc(cache.cap_bytes(), roots)
    from testkit import clean
    clean.drop_build_folders()


def submit(args: list[str]) -> str:
    rid = new_id()
    d = paths.runs_dir() / rid; d.mkdir(parents=True, exist_ok=True)
    log = open(d / 'run.log', 'wb')
    subprocess.Popen([sys.executable, '-m', 'testkit', 'run', '--run-id', rid, *args], cwd=paths.repo_root(),
                     stdout=log, stderr=subprocess.STDOUT, start_new_session=True, env=dict(os.environ))
    return rid


def _find(rid: str) -> pathlib.Path | None:
    f = _registry() / f'{rid}.json'
    if f.exists(): return pathlib.Path(json.loads(f.read_text())['dir'])
    d = paths.runs_dir() / rid
    return d if d.exists() else None


def _running(pid: int, recorded: float) -> bool:
    """The process that recorded itself at `recorded` still runs. A live pid alone does not say so: pids are reused, and
    runs killed weeks ago were listed as active. A reuser started after the record was written."""
    r = subprocess.run(['ps', '-o', 'lstart=', '-p', str(pid)], capture_output=True, text=True, env=dict(os.environ, LC_ALL='C'))
    if not r.stdout.strip(): return False
    return time.mktime(time.strptime(r.stdout.strip(), '%a %b %d %H:%M:%S %Y')) <= recorded + 1


def _json(f: pathlib.Path) -> dict:
    try: return json.loads(f.read_text())
    except (OSError, ValueError): return {}


def _counts(p: dict) -> str:
    return f'{p["passed"]} passed and {p["failed"]} failed of {p["total"]} tests' if p else 'no progress recorded (not started, or an older checkout)'


def describe(rid: str) -> str:
    d = _find(rid)
    if d is None: return f'{rid}: no such run'
    res, rec, progress = d / 'result.json', _json(d / 'run.json'), _json(d / 'progress.json')
    if res.exists(): state = f'finished, exit status {json.loads(res.read_text())["exit"]}'
    elif rec and _running(rec['pid'], rec['started']): state = 'running'
    elif rec: state = 'ended without a result (killed?)'
    else: state = 'starting'
    if progress: state += '; ' + _counts(progress)
    tail = ''
    if (d / 'run.log').exists():
        lines = (d / 'run.log').read_text(errors='replace').splitlines()
        tail = '\n'.join('    ' + l for l in lines[-5:])
    return f'{rid}: {state} ({d})' + ('\n' + tail if tail else '')


def _left(req, cfg, grant=None, now=0.0) -> float | None:
    """Seconds of the unit's recorded duration still to go (all of it while it waits; negative once it is overdue)."""
    if req.expected is None: return None
    if grant is None: return req.expected
    return grant.start + req.expected * (cfg.e_slowdown if grant.core_class == 'E' else 1.0) - now


def _expected_end(held, waiting, cfg, now) -> str:
    """When a run's claimed work is done if nothing else ran here: its exclusive units one after another, the others
    spread over the performance cores, and never sooner than its longest unit. Other runs only make it later."""
    units = [(g.request, _left(g.request, cfg, g, now)) for g in held] + [(r, _left(r, cfg)) for r in waiting]
    if not units: return 'no unit queued (preparing or finishing)'
    known = [(r, max(0.0, s)) for r, s in units if s is not None]
    unknown = len(units) - len(known)
    over = sum(s is not None and s < 0 for _, s in units)
    if not known: return f'end unknown: no recorded duration for its {unknown} unit(s)'
    total = sum(s for r, s in known if r.exclusive) + sum(s * r.cores for r, s in known if not r.exclusive) / cfg.p_cores
    end = max(total, max(s for _, s in known))
    if not end: return f'end unknown: its {over} unit(s) are over their recorded time'
    note = ((f', not counting {unknown} unit(s) never timed here' if unknown else '')
            + (f'; {over} unit(s) are over their recorded time, what they still need is not counted' if over else ''))
    return f'ends in {timings.fmt(end)} at the soonest (about {time.strftime("%H:%M", time.localtime(now + end))}){note}'


def _current(unit: dict) -> str:
    if not unit.get('test'): return 'starting its worker'
    if unit['items'] == 1: return unit['test']
    if not unit['done']: return f'{unit["test"]} and {unit["items"] - 1} more, run as one batch'
    return f'{unit["test"]} ({unit["done"]} of {unit["items"]} done)'


def active_runs() -> list[tuple[str, pathlib.Path]]:
    """(id, folder) of the runs whose process still runs, from every worktree."""
    out = []
    for f in sorted(_registry().glob('*.json')):
        rec = _json(f)
        if not rec: continue
        d = pathlib.Path(rec['dir'])
        if d.exists() and not (d / 'result.json').exists() and _running(rec['pid'], f.stat().st_mtime):
            out.append((f.stem, d))
    return out


def status(rid: str | None) -> str:
    if rid: return describe(rid)
    from testkit.sched.policy import run_of
    from testkit.sched.pool import Pool
    p = Pool()
    st = p.snapshot()
    now = time.time()
    active = active_runs()
    progress = {r: _json(d / 'progress.json') for r, d in active}
    slow = f' ({p.cfg.e_slowdown:.1f}x as slow)' if p.cfg.e_cores else ''
    out = [f'machine: {p.cfg.p_cores} performance + {p.cfg.e_cores} efficiency cores{slow}; window budget {p.cfg.window_budget:.0f} s']
    for g in st.held:
        r = g.request
        left = _left(r, p.cfg, g, now)
        eta = '' if left is None else f', ~{timings.fmt(left)} left' if left >= 0 else f', {timings.fmt(-left)} over its recorded time'
        out.append(f'  running  {r.label:40} {g.core_class}{r.cores:<2} {r.worktree:20} {now - g.start:6.0f} s{eta}')
        if unit := progress.get(run_of(r), {}).get('units', {}).get(r.id):
            out.append(f'             {_current(unit)}')
    for r in sorted(st.waiting, key=lambda r: (-r.priority, r.asked)):
        out.append(f'  waiting  {r.label:40} {"X " if r.exclusive else str(r.cores) + " "} {r.worktree:20} {p.waiting_reason(r.id, st)}')
    out.append('runs:' if active else 'runs: none active')
    for r, d in active:
        rec = _json(d / 'run.json')
        end = _expected_end([g for g in st.held if run_of(g.request) == r], [w for w in st.waiting if run_of(w) == r], p.cfg, now)
        out.append(f'  {r}  {pathlib.Path(rec.get("worktree", "?")).name}: {_counts(progress[r])}; {end}')
    return '\n'.join(out)


def wait(rid: str) -> int:
    d = _find(rid)
    if d is None: print(f'{rid}: no such run'); return 2
    while not (d / 'result.json').exists():
        if (rec := _json(d / 'run.json')) and not _running(rec['pid'], rec['started']) and not (d / 'result.json').exists():
            print(f'{rid}: ended without a result'); return 3
        time.sleep(1)
    print(describe(rid))
    return json.loads((d / 'result.json').read_text())['exit']
