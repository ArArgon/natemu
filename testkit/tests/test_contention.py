import subprocess
import time

from testkit import contention


def test_busy_foreign_process_is_seen_and_own_group_is_not():
    p = subprocess.Popen(['python3', '-c', 'while True: pass'], start_new_session=True)
    try:
        seen = lambda: any(pid == p.pid for pid, _, _ in contention.sample(root=1 << 30))     # not ours: seen
        end = time.monotonic() + 60                 # ps's %cpu rises slowly, and more slowly on a busy machine
        while not seen(): assert time.monotonic() < end; time.sleep(0.5)
        assert not any(pid == p.pid for pid, _, _ in contention.sample())           # our child: part of the run
    finally:
        p.kill(); p.wait()


def test_the_controller_tells_the_worker_from_the_start(tmp_path, monkeypatch):
    """A benchmark shorter than the 5 s between two samples was never watched, and its numbers always counted as undisturbed."""
    from types import SimpleNamespace as N
    from testkit import runloop
    monkeypatch.setenv(contention.SEEN_ENV, str(tmp_path / '3.foreign'))
    assert contention.seen() is None
    now = []
    monkeypatch.setattr(contention, 'sample', lambda root=None: now)
    u = runloop.Unit(3, [], None, {}, 9); u.grant = N(core_class='X')
    c = N(dir=tmp_path)
    runloop.Controller.watch(c, u)
    assert contention.seen() == {}
    now, u.sampled = [(1, 80.0, 'cc')], 0.0
    monkeypatch.setattr(contention, 'sample', lambda root=None: now)
    runloop.Controller.watch(c, u)
    assert contention.seen() == {'cc': 80.0}


def test_summary_orders_by_peak():
    assert contention.summary({'a': 30.0, 'b': 90.0}) == 'b (90%), a (30%)'
