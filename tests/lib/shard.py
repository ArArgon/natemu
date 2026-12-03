"""`--shard I/N` for runners whose cases are independent: shard I of N (1-based) takes every Nth item. The union of the N
shards is the unsplit run (the suite's sharded steps rely on it). One-off checks: probes runs them on the last shard, k1 runs its step-count checks on shard 1.

`sample`: the framework's smoke sample (testkit.sample). A case that runs only as a smoke case gets NATEMU_TEST_SAMPLE=K,
and `take` and `sample` then keep K of their items, spread evenly over the list; otherwise every item."""
import os, sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
def parse(s):
    i, n = map(int, s.split('/'))
    assert 1 <= i <= n, f'--shard {s}: want I/N with 1 <= I <= N'
    return i, n


def add(ap):
    ap.add_argument('--shard', type=parse, default=(1, 1), metavar='I/N', help='run only shard I of N of the independent cases (1-based)')


def sampling() -> int:
    """The smoke sample's size, 0 when the whole list runs."""
    return int(os.environ.get('NATEMU_TEST_SAMPLE') or 0)


def sample(items):
    items, k = list(items), sampling()
    if k <= 0 or len(items) <= k: return items
    return [items[i * len(items) // k] for i in range(k)]


def take(items, spec, whole=False):
    """Shard I's items, a smoke sample of them unless `whole` (a check over the shard itself, before sampling it)."""
    mine = items[spec[0] - 1::spec[1]]
    return mine if whole else sample(mine)


def last(spec): return spec[0] == spec[1]      # the shard that also runs the one-off checks
