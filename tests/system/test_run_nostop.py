"""run_nostop's verdicts, given natemu's reports (no VM)."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import contextlib, io, pathlib, sys, types, unittest
from unittest import mock

sys.path[:0] = [str(pathlib.Path(__file__).resolve().parent)]
import run_nostop as R  # noqa: E402

A = types.SimpleNamespace(out=pathlib.Path('/nonexistent'))


class Cost(unittest.TestCase):
    def cost(self, report):
        """splitlock_cost with `report(tag, vcpus)` as natemu's report of each run."""
        def driver(a, text, work, extra=()):
            return 1.0, report(work.name, text.count('\ncpu\n')), 'no report'
        with mock.patch.object(R, 'driver', driver): return R.splitlock_cost(A, 0x50003e, 0x500000)

    def test_every_run_must_reach_its_end(self):
        ok = lambda tag, n: {'cpus': [{'stop': 'reached'}] * n}
        self.assertEqual(self.cost(ok), ([], {f'{k}-n{n}': 0.0 for n in (1, 4) for k in ('split', 'aligned')}))
        problems, cost = self.cost(lambda tag, n: None)
        self.assertEqual((len(problems), set(cost.values())), (8, {None}))
        stuck = lambda tag, n: {'cpus': [{'stop': 'reached'}] * (n - 1) + [{'stop': 'watchdog' if tag == 'cost-split-4-20000' else 'reached'}]}
        problems, cost = self.cost(stuck)
        self.assertEqual((problems, cost['split-n4']), (['cost-split-4-20000: cpu3 watchdog None'], None))


class Sweep(unittest.TestCase):
    def failures(self, change=lambda tag, hist, refused: (hist, refused)):
        """sweep's failures when natemu's report of each part has the recorded counts, altered by `change`."""
        def driver(a, text, work, extra=()):
            hist, refused = change(work.name, *R.SWEEP_WANT[work.name])
            data = b''.join(hist.get(v, 0).to_bytes(8, 'little') for v in range(32)).hex()
            return 1.0, {'stop': 'reached', 'memory': [{'addr': hex(R.HIST), 'data': data}], 'stats': {'decodes': {'0x7b': refused} if refused else {}}}, ''
        with mock.patch.object(R, 'driver', driver), contextlib.redirect_stdout(io.StringIO()): return R.sweep(A, {})

    def test_every_part_has_its_recorded_counts(self):
        self.assertEqual(self.failures(), [])

    def test_a_moved_count_fails(self):
        moved = lambda tag, h, r: ({**h, 6: h[6] - 1, 14: h[14] + 1}, r) if tag == 'two-1' else (h, r)     # one #UD became a completion
        self.assertEqual([f.split(':')[0] for f in self.failures(moved)], ['sweep two-1'])
        self.assertEqual([f.split(':')[0] for f in self.failures(lambda t, h, r: (h, r + (t == 'one-0')))], ['sweep one-0'])


if __name__ == '__main__':
    unittest.main()
