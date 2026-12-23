#!/usr/bin/env python3
"""run_u4.py: a counter the report lacks fails, it is not skipped (run_pcid.py uses these checks too); every case has a negative
control that a suite runs and that changes its program."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import tomllib, unittest

import run_pcid, run_u4 as U  # noqa: E402
from testkit.driver import Case  # noqa: E402
import k1_counters  # noqa: E402
import multi_vcpu_program  # noqa: E402

FAMILY = pathlib.Path(__file__).with_name('family.toml')


def report(*k1s):
    return {'cpus': [{'stats': {'flushes': 1, 'k1': k1}} for k1 in k1s]}


class Counters(unittest.TestCase):
    def one(self, out, *check):
        (verdict,) = k1_counters.counter_checks(out, [check], 0).values()
        return verdict

    def test_a_group_left_out_while_zero_counts_as_zero(self):
        for name in ('page.hits', 'fast_miss.taken', 'pcid.switch.restored'):
            self.assertEqual(self.one(report({}), 'k1', name, '>=', 1), 'fail: 0')
            self.assertEqual(self.one(report({}), 'k1', name, '<=', 0), 'pass')
        # (One vCPU that has it does not hide one that does not.)
        self.assertEqual(self.one(report({'page': {'hits': 3}}, {}), 'k1', 'page.hits', '>=', 4), 'fail: 3')
        self.assertEqual(self.one(report({'page': {'hits': 3}}, {}), 'k1', 'page.hits', '>=', 3), 'pass')

    def test_any_other_absent_counter_fails(self):
        full = {'page': {'hits': 3}, 'unified': {'kills': 2}}
        for where, name in (('k1', 'page.renamed'), ('k1', 'barrier_requests'), ('unified', 'renamed'), ('unified', 'kills+renamed'), ('stats', 'renamed')):
            for op, bound in (('>=', 0), ('<=', 10)):
                self.assertEqual(self.one(report(full), where, name, op, bound), 'fail: counter absent', (where, name))
        self.assertEqual(self.one(report(full), 'unified', 'kills', '<=', ('unified', 'renamed', 8)), 'fail: counter absent')
        self.assertEqual(self.one({'cpus': [{'stats': {}}]}, 'k1', 'page.hits', '<=', 0), 'fail: counter absent')
        self.assertEqual(self.one(report(full), 'unified', 'kills', '>=', 2), 'pass')


class Selection(unittest.TestCase):
    def groups(self, driver=U.U4, **params):
        return list(driver().groups(None, Case('x', '', driver.Params(**params), None)))

    def test_an_empty_selection_fails(self):
        for mutate in (False, True):        # (the framework refuses a case whose `groups` made nothing)
            self.assertEqual(self.groups(case='stop-at-fast', cpus=[1], mutate=mutate), [])
            self.assertEqual(len(self.groups(case='stop-at-fast', cpus=[2], blocks=[0], mutate=mutate)), len(U.CASES['stop-at-fast']))
        self.assertTrue(self.groups(run_pcid.Pcid, case='pcid-flush', blocks=[0]))

    def test_an_unknown_variant_is_refused(self):
        with self.assertRaises(ValueError): self.groups(case='xas-link', variant='nosuch')
        self.assertTrue(self.groups(case='xas-link', variant='user', cpus=[1]))
        with self.assertRaises(ValueError): self.groups(run_pcid.Pcid, case='pcid-flush', variant='nosuch')
        self.assertTrue(self.groups(run_pcid.Pcid, case='pcid-flush', variant='user', cpus=[1]))


class NegativeControls(unittest.TestCase):
    def controls(self):
        """{case: [(its suite entry, its variants, its vCPU counts)]} of the u4 entries run with `mutate`."""
        out = {}
        for suite in tomllib.loads(FAMILY.read_text())['suite']:
            if suite.get('driver') != 'run_u4:U4': continue
            for name, c in suite['cases'].items():
                p = U.U4.Params(**c['params'])
                if p.mutate: out.setdefault(p.case, []).append((name, [p.variant] if p.variant else U.CASES[p.case], p.cpus))
        return out

    def test_every_case_has_one(self):
        self.assertEqual(sorted(U.CASES), sorted(self.controls()))

    def test_each_changes_what_runs(self):
        for case, entries in self.controls().items():
            for name, variants, cpus in entries:
                for variant in variants:
                    for n in cpus:
                        with self.subTest(entry=name, variant=variant, cpus=n):
                            built = []
                            for mutate in (False, True):
                                multi_vcpu_program._lab[0] = 0   # (the labels' numbers are in the text)
                                runs = U.BUILD[case](n, variant, mutate)
                                built.append([(r['bodies'], r['funcs'], r.get('tails'), r.get('memory'), r.get('cr3')) for r in runs])
                            self.assertTrue(built[1], 'nothing runs')
                            self.assertFalse(built[0] == built[1], 'the same program as without `mutate`')

    def test_stop_at_fast_ends_behind_its_payload(self):
        for variant in U.CASES['stop-at-fast']:
            (r,), (m,) = U.stop_at_fast(2, variant, False), U.stop_at_fast(2, variant, True)
            end = lambda r: multi_vcpu_program.CODE(0) + len(U.program(0, 0, r['bodies'][0], None, r['tails'][0]))
            at, code = r['memory'][-1]
            self.assertEqual((at, code[-1:]), (end(r), b'\xc3'))
            self.assertEqual(m['memory'][-1], (end(m), b'\xc3'))
            self.assertGreaterEqual(end(m), at + len(code) - 1)
            self.assertEqual(r['judge']([{'r15': 0}, {}]), [])
            self.assertTrue(r['judge']([{'r15': 1}, {}]))


if __name__ == '__main__':
    unittest.main()
