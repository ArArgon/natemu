"""Timing regressions for the real benchmark CLI loop, without a VM or wall-clock sleeps."""
import contextlib
import importlib.util
import io
import json
import sys
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from testkit import boot_timing  # noqa: E402
from testkit.launchfile import LaunchFile  # noqa: E402

spec = importlib.util.spec_from_file_location('bench_run', Path(__file__).parent / 'bench/run.py')
bench = importlib.util.module_from_spec(spec)
spec.loader.exec_module(bench)

START = 'NATEMU-BENCH-START bench=locks jobs=1 cpus=1\n'
COLD_END = 'NATEMU-BENCH-END bench=locks jobs=1 rc=0 guest_s=0.1\nNATEMU-BENCH-VERIFY ok\n'
START2 = 'NATEMU-BENCH-START2 bench=locks jobs=1 cpus=1\n'
WARM_END = 'NATEMU-BENCH-END2 bench=locks jobs=1 rc=0 guest_s=0.1\nNATEMU-BENCH-VERIFY2 ok\n'


class TimingTests(unittest.TestCase):
    def run_boot(self, steps, query_delay=0, query_data="", extra=()):
        serial_path = []
        self.launches = []
        clock = [100.0]
        queries = []

        def foreign(_):
            if not queries:
                clock[0] += query_delay
                with serial_path[0].open('a') as f: f.write(query_data)
            queries.append(clock[0])
            return set()

        launches = self.launches

        class Process:
            pid = 123
            returncode = None

            def __init__(self, cmd, **kw):
                self.args = cmd
                lf = LaunchFile.load(cmd[cmd.index('--config') + 1])
                launches.append((lf, cmd))
                self.serial = Path(lf.get('serial.output'))
                serial_path.append(self.serial)
                self.steps = iter(steps)
                kw['stdout'].close(); kw['stderr'].close()

            def poll(self):
                if self.returncode is None:
                    rc, data, delay = next(self.steps)
                    clock[0] += delay
                    with self.serial.open('a') as f: f.write(data)
                    self.returncode = rc
                return self.returncode

        with tempfile.TemporaryDirectory() as tmp:
            launch = LaunchFile({'engine': {'fexc': 'unused', 'compile_cache': 'off'}}).save(Path(tmp) / 'case-launch.toml')
            argv = ['run.py', '--out', tmp, '--name', 'test', '--emu', 'natemu', '--vcpus', '1',
                    '--bench', 'locks', '--kernel', 'unused', '--initrd', 'unused', '--launch', str(launch), *extra]
            with patch.object(bench.sys, 'argv', argv), patch.object(bench.subprocess, 'Popen', Process), \
                 patch.object(boot_timing, 'foreign', foreign), patch.object(bench.time, 'monotonic', lambda: clock[0]), \
                 patch.object(bench.time, 'sleep', lambda t: clock.__setitem__(0, clock[0] + t)), \
                 contextlib.redirect_stdout(io.StringIO()):
                with self.assertRaises(SystemExit) as exited: bench.main()
            self.assertEqual(exited.exception.code, 0)
            return json.loads((Path(tmp) / 'bench.jsonl').read_text()), queries

    def test_process_query_delay_is_not_used_as_marker_time(self):
        rec, queries = self.run_boot([(None, '', 0), (None, COLD_END + START2, 0), (0, WARM_END, 0.1)], query_delay=2, query_data=START)
        self.assertEqual(rec['wall_s'], 0.05)   # old pre-query timestamp inflated this to 2.05 seconds
        start = rec['timing']['markers']['START']
        self.assertGreaterEqual(start['read_start_s'], queries[0])
        self.assertGreaterEqual(start['upper_s'], start['read_start_s'])
        self.assertEqual(start['lower_s'], 100)
        self.assertGreater(rec['wall_bounds_s'][1], 2)   # process-query uncertainty remains visible

    def test_partial_marker_and_phase_wait_for_newline(self):
        rec, _ = self.run_boot([(None, START[:-1], 0),
                               (None, '\nNATEMU-BENCH-PHASE bench=locks jobs=1 name=work rc=0 guest_s=0.1', 0),
                               (0, '\n' + COLD_END + START2 + WARM_END, 0.3)])
        self.assertAlmostEqual(rec['timing']['markers']['START']['upper_s'], 100.1)
        self.assertAlmostEqual(rec['timing']['phases'][0]['upper_s'], 100.4)
        self.assertEqual(rec['phases'][0]['wall_s'], 0.3)
        self.assertEqual(rec['phases'][0]['name'], 'work')
        self.assertIsNotNone(rec['phases'][0]['wall_bounds_s'])

    def test_exit_drain_populates_both_runs(self):
        rec, queries = self.run_boot([(0, START + COLD_END + START2 + WARM_END, 0.2)])
        self.assertFalse(queries)
        self.assertTrue(rec['reached'] and rec['verified'])
        self.assertEqual((rec['wall_s'], rec['wall2_s']), (0.0, 0.0))
        self.assertEqual(set(rec['timing']['markers']), {'START', 'END', 'START2', 'END2'})
        self.assertLess(rec['wall_bounds_s'][0], 0)   # same-read markers have overlapping uncertainty intervals
        self.assertGreater(rec['wall_bounds_s'][1], 0)

    def test_natemu_starts_from_the_launch_with_this_boots_settings(self):
        self.run_boot([(0, START + COLD_END + START2 + WARM_END, 0.2)], extra=['--perf-log', '--natemu-set', 'machine.ps2=false'])
        (lf, cmd), = self.launches
        self.assertEqual((lf.get('boot.kernel.image'), lf.get('boot.kernel.initrd'), lf.get('machine.vcpus'), lf.get('machine.ram'),
                          lf.get('engine.compile_cache'), lf.get('debug.run.counters')), ('unused', 'unused', 1, '2048M', 'off', True))
        self.assertIn('bench=locks jobs=1', lf.get('boot.kernel.cmdline'))
        self.assertTrue(lf.get('debug.run.perf_log').endswith('test.perf'))
        self.assertEqual(cmd[-2:], ['--set', 'machine.ps2=false'])
        self.assertIsNone(lf.get('debug.profile.name'))

    def test_fp_trap_counts_are_summed_and_split(self):
        h = [0] * 32; h[1] = 3; h[8 + 5] = 2
        line = f'natemu-fp-traps vcpu 0 traps 5 steps 5 hist {h}\n'
        r = bench.fp_traps(line + line)
        self.assertEqual((r['traps'], r['steps']), (10, 10))
        self.assertEqual(r['by'], {'ufe': {'mul': 6}, 'ioe': {'fcmp': 4}, 'other': {}, 'check': {}})
        self.assertIsNone(bench.fp_traps('natemu: nothing\n'))


if __name__ == '__main__':
    unittest.main()
