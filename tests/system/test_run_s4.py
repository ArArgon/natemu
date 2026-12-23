#!/usr/bin/env python3
"""s4_debug.py reports only the cases that ran. run_s4.py's fp-trap cases: under a launch that asks for accurate FP without AFP, a run in which the word did not trap, took the
other path or was in another mode fails."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import contextlib, io, tempfile, tomllib, types, unittest
from unittest import mock

import run_s4 as M, s4_debug as D  # noqa: E402
from testkit.driver import Group  # noqa: E402
from testkit.launchfile import LaunchFile  # noqa: E402

TABLE, STEP = 'fp-trap-in-step-block-with-watchpoint', 'fp-trap-step-fallback-with-watchpoint'


class Reported(unittest.TestCase):
    def outcomes(self, part, run, checks, data=None):
        """{check: outcome} of the group `part` when `run(report)` gives its failure lines."""
        got = {}
        ctx = types.SimpleNamespace(out=None, launch_file=None, need=lambda name: None, check=lambda c: got.update({c.name: c.outcome}))
        fake = lambda a, report: run(report)
        with mock.patch.object(D, 'build', lambda name: (None, None)), mock.patch.dict(D.PARTS, {part: fake}), mock.patch.object(D, 'programs', fake):
            D.S4().run(ctx, types.SimpleNamespace(params=D.S4.Params()), Group(part, checks=checks, data=(part, data)))
        return got

    def test_a_case_that_did_not_run_is_not_reported(self):
        for part, names in D.CHECKS.items():
            checks = tuple(f'cases/{n}/block-{b}' for n, b in names)
            def run(report, rows=names):
                report['cases'] = {'rows': [{'case': n, 'block': b} for n, b in rows]}
                return []
            self.assertEqual(self.outcomes(part, run, checks), dict.fromkeys(checks, 'match'))
            self.assertEqual(self.outcomes(part, lambda r: run(r, names[1:]), checks), dict.fromkeys(checks[1:], 'match'))
            renamed = self.outcomes(part, lambda r: run(r, [('new', None), *names[1:]]), checks)
            self.assertEqual(renamed, dict.fromkeys([*checks[1:], 'cases/new/block-None'], 'match'))       # (an unknown name: the framework fails it)

    def test_a_program_without_a_row_fails_by_its_failure_line_or_is_missing(self):
        checks = ('programs/p/block-None', 'programs/p/block-1')
        def run(report, blocks, failures):
            report['programs'] = {'rows': [{'program': 'p', 'block': b} for b in blocks]}
            return failures
        self.assertEqual(self.outcomes('programs', lambda r: run(r, [], ['p quiet twin: driver 1']), checks, 'p'), dict.fromkeys(checks, 'fail'))
        self.assertEqual(self.outcomes('programs', lambda r: run(r, [None], ['p block=1: driver 1']), checks, 'p'), {checks[0]: 'match', checks[1]: 'fail'})
        self.assertEqual(self.outcomes('programs', lambda r: run(r, [None], []), checks, 'p'), {checks[0]: 'match'})


class FpTraps(unittest.TestCase):
    def test_what_each_case_needs(self):
        def problem(name, traps, steps, asked=True, fp='accurate', afp=False):
            return M.fp_problem(name, {'fp': fp, 'afp': afp, 'stats': {'fp_traps': traps, 'fp_steps': steps}}, asked)
        self.assertIsNone(problem(TABLE, 1, 0))
        self.assertIsNone(problem(STEP, 1, 1))
        self.assertIn('fp_traps 0', problem(TABLE, 0, 0))      # (operands that do not trap)
        self.assertIn('fp_traps 0', problem(STEP, 0, 0))
        self.assertIn('fp_steps 1', problem(TABLE, 1, 1))
        self.assertIn('fp_steps 0', problem(STEP, 1, 0))
        for fp, afp in (('fast', False), ('accurate', True), (None, None)):
            self.assertIn('the launch asks', problem(TABLE, 1, 0, fp=fp, afp=afp))
            self.assertIsNone(problem(TABLE, 0, 0, asked=False, fp=fp, afp=afp))   # (case `s4`: a plain TF case)

    def failures(self, launch):
        """The fp-trap rows that fail when every run is a plain TF one: the right #DB, no trap, FP fast."""
        with tempfile.TemporaryDirectory() as d:
            a = types.SimpleNamespace(host='', runtime='', fexc='', out=pathlib.Path(d), launch=pathlib.Path(d) / 'launch.toml')
            file = LaunchFile()
            for k, v in launch.items(): file = file.set(k, v)
            file.save(a.launch)
            def driver(host, runtime, fexc, text, *_, **__):
                code = bytes.fromhex(next(l for l in text.splitlines() if l.startswith(('code', 'body'))).split()[-1])
                return 0, {'stop': 'guest_fault', 'reason': '', 'fault': ['1', '0', '0', hex(0x100000 + len(code) - 1)], 'fp': 'fast', 'afp': False,
                           'cpus': [{'stop': 'x', 'stats': {}}]}, ''
            with mock.patch.object(M.program_harness, 'driver', driver), contextlib.redirect_stdout(io.StringIO()):
                return [f for f in M.cases(a, {}) if 'fp-trap' in f]

    def test_the_suite_case_asks_for_the_trap(self):
        family = tomllib.loads(pathlib.Path(__file__).with_name('family.toml').read_text())
        case = next(s for s in family['suite'] if s['name'] == 's4')['cases']['s4-fp-accurate']
        launch = {'engine.fp': case['launch']['engine']['fp'],
                  'debug.translation.hide_features': case['launch']['debug']['translation']['hide_features']}
        self.assertEqual(len(self.failures(launch)), 4)   # (two cases, two block sizes)
        self.assertEqual(self.failures({}), [])


if __name__ == '__main__':
    unittest.main()
