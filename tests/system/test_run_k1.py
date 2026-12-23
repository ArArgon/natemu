#!/usr/bin/env python3
"""run_k1.py's judges on made-up reports: the low-CR3 periods, the timed end of `low-cr3`, and what a list of programs selects."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import tempfile, tomllib, types, unittest
from unittest import mock

import run_k1 as K, k1_programs  # noqa: E402

REGS = K.P.REGS


def cpu(name, entries=0, rbx=1, guard_misses=2):
    """A vCPU's report after `name`, right in everything but what the arguments change."""
    allowed = k1_programs.EITHER[name](0, 50) if callable(k1_programs.EITHER[name]) else k1_programs.EITHER[name]
    gpr = {r: min(ok) for r, ok in allowed.items()} | {'rbx': rbx}
    k1 = {'store': [1, 0, 0, 0], 'fkeys': {'ctlb_fills': 1, 'guard_misses': guard_misses},
          'unified': {'links_checked': 1, 'links_guarded': 1, 'low_cr3_entries': entries}}
    if entries is None: del k1['unified']['low_cr3_entries']
    return {'gpr': [hex(gpr.get(r, 0)) for r in REGS], 'stats': {'k1': k1}}


def main(name, *runs, cpus=1):
    """run_k1.whole on the programs `name` at `cpus` vCPUs, `runs` the reports of its runs in order (the last one repeated):
    (failures, report, runs made)."""
    made = []
    def run(a, prog, extra, **_):
        made.append((prog['name'], extra))
        return {'cpus': [runs[min(len(made), len(runs)) - 1]]}, []
    with tempfile.TemporaryDirectory() as d, mock.patch.object(K, 'run', run):
        doc = K.whole(types.SimpleNamespace(fexc='x', out=pathlib.Path(d), launch=None, cpus=[cpus], programs=name.split(','), build=None))
    return doc['failures'], doc['report'], len(made)


class LowCr3(unittest.TestCase):
    def test_low_cr3_needs_a_period(self):
        self.assertEqual(main('low-cr3', cpu('low-cr3', entries=1))[0], [])
        for entries, text in ((0, 'no low-CR3 period began'), (None, 'no unified.low_cr3_entries')):
            failures, *_ = main('low-cr3', cpu('low-cr3', entries=entries))
            self.assertEqual(len(failures), 2)   # (its two runs without the reuse check)
            self.assertIn(text, failures[0])

    def test_guard_programs_need_none(self):
        self.assertEqual(main('guard-cr3', cpu('guard-cr3'))[0], [])
        failures, *_ = main('guard-cr3', cpu('guard-cr3', entries=1))
        self.assertEqual(len(failures), 2)
        self.assertIn('1 low-CR3 periods, want none', failures[0])

    def test_a_late_end_is_reported_and_run_again(self):
        good, late = cpu('low-cr3', entries=1), cpu('low-cr3', entries=1, rbx=0)
        failures, report, runs = main('low-cr3', good, good, late, good)
        self.assertEqual((failures, runs), ([], 5))      # (four runs, and the late one again)
        self.assertEqual([r.get('late') for r in report], [None, None, [0], None, None])
        failures, report, runs = main('low-cr3', late)
        self.assertEqual(runs, 2 + 2 * K.LATE_TRIES)
        self.assertTrue(all('came late' in f for f in failures) and len(failures) == 2, failures)

    def test_a_late_run_that_also_fails_stays_failed(self):
        good = cpu('low-cr3', entries=1)
        failures, *_ = main('low-cr3', good, good, cpu('low-cr3', entries=0, rbx=0), good)
        self.assertEqual(len(failures), 1)


class FillRetries(unittest.TestCase):
    def test_retries_that_were_not_compared_fail(self):
        def failures(lost):
            def run(a, prog, extra, tag, **_):
                if (prog['name'].split('@')[0], tag) == lost: return None, ['no report']
                window = K.FILL_COUNT_DIFF[tag.removeprefix('-fa')] if prog['name'].startswith('k1-fa-fill-counts@') else 0
                return {'cpus': [{'gpr': ['0x0'] * 16, 'stop': 'reached', 'stats': {'retries': 5 + window, 'k1': {}}}]}, []
            with mock.patch.object(K, 'run', run), mock.patch('builtins.print'):
                return [f for f in K.fill_runs(None, ['fa-fill-counts'], []) if 'retries' in f]
        self.assertEqual(failures(None), [])
        self.assertEqual(failures(('k1-fa-fill-counts-1', '-fa16')), ['fa-fill-counts (fault-around 16): retries not compared: 6, None'])


class Selection(unittest.TestCase):
    def test_a_name_that_selects_nothing_is_refused(self):
        for name, cpus in (('nosuch', 1), ('low-cr3,nosuch', 1), ('fa-fill-nosuch', 1), ('regions-guard', 2), ('fa-fill', 2), ('store-pic', 1)):
            with self.assertRaisesRegex(ValueError, 'no such program'): main(name, cpu('low-cr3', entries=1), cpus=cpus)

    def test_every_suite_case_selects_what_it_names(self):
        known = {x for x in k1_programs.bodies(50)} | set(k1_programs.adv_setup(0))
        root = pathlib.Path(__file__).resolve().parents[1]
        import run_stop
        named = [run_stop.PROGRAMS]
        for f in root.glob('*/family.toml'):
            for suite in tomllib.loads(f.read_text())['suite']:
                for c in suite.get('cases', {}).values():
                    if suite.get('driver') == 'stop:Stop' and 'programs' in c['params']: named.append(c['params']['programs'])
                    if suite.get('driver') == 'k1:K1' and (names := c['params'].get('programs')): named.append(','.join(names))
                    if suite.get('driver') == 'pic_entries:Pic' and c['params'].get('programs'): named.append(c['params']['programs'])
        self.assertGreater(len(named), 5)
        for names in named:
            self.assertEqual([x for x in names.split(',') if x not in known and not K.fill_names([x])], [])


if __name__ == '__main__':
    unittest.main()
