#!/usr/bin/env python3
"""run_pcid.py's judges: the interpreter variants' negative control finds the moved address, and only that; no counter check
is one that cannot fail."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import types, unittest

import run_pcid as M, k1_counters, pcid_program  # noqa: E402

VARIANTS = ('interp-pg', 'interp-cr3', 'interp-nolma')


class Interpreter(unittest.TestCase):
    def run_one(self, variant, mutate, vector=13, expected_of=None, **stop):
        """The verdict on a program whose vCPU stopped with #`vector`(0) where the unmutated program expects it."""
        (r,), (good,) = M.interp(variant, mutate), M.interp(variant, False)
        cpu = {'stop': 'resident', 'reason': 'interp_fault', 'fault': [hex(vector), '0x0'], 'rip': hex(good['end'][2]), **stop}
        result = types.SimpleNamespace(status=0, report={'cpus': [cpu]}, stderr='')
        return pcid_program.verdict(*pcid_program.group_of('pcid-arch', 1, 0, expected_of or r).data, result, mutate, False)

    def test_the_right_stop_passes_and_a_wrong_one_does_not(self):
        for v in VARIANTS:
            self.assertEqual(self.run_one(v, False)['problems'], [])
            self.assertTrue(self.run_one(v, False, vector=6)['oracle'])
            self.assertTrue(self.run_one(v, False, stop='reached', reason='')['oracle'])
            self.assertTrue(self.run_one(v, False, rip='0x1')['oracle'])

    def test_the_control_expects_the_next_instruction(self):
        for v in VARIANTS:
            (good,), (moved,) = M.interp(v, False), M.interp(v, True)
            self.assertEqual(moved['bodies'], good['bodies'])               # (the same program)
            self.assertEqual(moved['end'][2] - good['end'][2], 3)           # (MOV to CR0 or CR4: three bytes)
            e = self.run_one(v, True)
            self.assertTrue(e['oracle'])
            self.assertEqual(e['problems'], e['oracle'])                     # (nothing but the oracle: the control passes)

    def test_the_control_fails_without_its_mutation_or_on_another_stop(self):
        for v in VARIANTS:
            (good,) = M.interp(v, False)
            self.assertEqual(self.run_one(v, True, expected_of=good)['oracle'], [])     # ("the oracle found nothing")
            e = self.run_one(v, True, vector=6)
            self.assertEqual((e['oracle'], len(e['problems'])), ([], 1))


class Counters(unittest.TestCase):
    def test_no_check_holds_for_every_value(self):
        for case, variants in M.CASES.items():
            for variant in variants:
                for r in M.BUILD[case](2 if case != 'pcid-arch' else 1, variant, False):
                    for where, name, op, bound, *_ in r['counters']:
                        with self.subTest(case=case, variant=variant, counter=name):
                            self.assertFalse(op == '>=' and bound == 0, 'a counter is never negative')

    def test_global_high_needs_the_slots_kept(self):
        (r,) = M.global_pages(1, 'high', False)
        def verdict(restored):
            out = {'cpus': [{'stats': {'k1': {'pcid': {'switch': {'restored': restored}}}}}]}
            return list(k1_counters.counter_checks(out, r['counters'], 0).values())
        self.assertEqual(verdict(0), ['fail: 0'])      # (one slot: every load empties it)
        self.assertEqual(verdict(39), ['fail: 39'])    # (Q's slot alone kept)
        self.assertEqual(verdict(79), ['pass'])


if __name__ == '__main__':
    unittest.main()
