"""The judge of the RCP/RSQRT fixed results, given altered results (no VM)."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import json, pathlib, sys, types, unittest

sys.path[:0] = [str(pathlib.Path(__file__).resolve().parent)]
import run_approx_special as a  # noqa: E402
from testkit.driver import Group  # noqa: E402


class JudgeTests(unittest.TestCase):
    def test_self_check(self):
        a.self_check()

    def test_a_check_is_reported_only_when_judged_and_changed_upper_lanes_fail(self):
        form, kind, table = 'rcpss', 'rcp', a.RCP
        _, lanes = a.program(form, table)
        names = a.checks_of(form, table, lanes)

        def judged(upper=a.FILL, lanes=lanes):
            out = b''.join(w.to_bytes(4, 'little') for _ in lanes for w in (0, upper, a.FILL, a.FILL))
            vm = {'stop': 'reached', 'afp': True, 'fp': 'fast', 'memory': [{'addr': hex(a.OUT), 'data': out.hex()}]}
            r = types.SimpleNamespace(status=0, stdout=json.dumps(vm), stderr='')
            return {c.name: c.outcome for c in a.ApproxSpecial().judge(None, None, Group(form, tuple(names), data=(kind, table, lanes)), {form: r})}
        upper = [n for n in names if n.endswith('/upper')]
        good, bad, cut = judged(), judged(upper=0), judged(lanes=lanes[1:])
        self.assertEqual(sorted(good), sorted(names))
        self.assertEqual({good[n] for n in upper}, {'match'})
        self.assertEqual({bad[n] for n in upper}, {'fail'})
        self.assertEqual(set(names) - set(cut), {names[0], names[0] + '/upper'})        # (missing: the framework fails them)


if __name__ == '__main__': unittest.main()
