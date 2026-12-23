"""repmicro_report on synthetic serial output and reports: parsing, the judge and the kill-test's verdicts."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import json, shutil, tempfile, unittest
sys.path.insert(0, str(pathlib.Path(__file__).parent))
import repmicro_report as rr

ALL = rr.ROWS64 + rr.ROWS32


def serial(runs=(1, 2), skip=(), ns=lambda r: 100.0, sums=lambda run, r: 'ab' * 8):
    out = ['NATEMU-BENCH-START bench=repmicro']
    for run in runs:
        for r in ALL:
            if (run, r) in skip: continue
            bits = 32 if r in rr.ROWS32 else 64
            out.append(f'NATEMU-REPMICRO run={run} bits={bits} row={r} bytes=64 iters=1000 ns_med={ns(r):.2f} '
                       f'ns_min={ns(r) - 1:.2f} ns_max={ns(r) + 1:.2f} sum={sums(run, r)}')
    return '\n'.join(out) + '\n'


def rep(values):
    return {'rows': {r: values.get(r, 10.0) for r in ALL}}


class Report(unittest.TestCase):
    def setUp(self):
        self.d = pathlib.Path(tempfile.mkdtemp()); self.addCleanup(shutil.rmtree, self.d, True)

    def write(self, text, verified=True):
        (self.d / 'repmicro.serial').write_text(text)
        (self.d / 'bench.jsonl').write_text(json.dumps({'verified': verified}) + '\n')

    def test_a_good_run_reports_run_2s_medians(self):
        self.write(serial(ns=lambda r: 50.0 if r == 'movsb-4096' else 7.0))
        self.assertEqual(rr.report(self.d), 0)
        r = json.loads((self.d / 'repmicro.report.json').read_text())
        self.assertEqual(r['rows']['movsb-4096'], 50.0); self.assertEqual(r['rows']['movsd-4'], 7.0)
        self.assertEqual(r['problems'], [])

    def test_missing_rows_unverified_runs_and_differing_checksums_fail(self):
        self.write(serial(skip={(2, 'movsd-12')}))
        self.assertEqual(rr.report(self.d), 1)
        self.assertIn('run 2: rows missing: movsd-12', json.loads((self.d / 'repmicro.report.json').read_text())['problems'])
        self.write(serial(), verified=False)
        self.assertEqual(rr.report(self.d), 1)
        self.write(serial(sums=lambda run, r: ('cd' if run == 2 and r == 'movsq-8' else 'ab') * 8))
        self.assertEqual(rr.report(self.d), 1)
        self.assertTrue(any('movsq-8: checksums differ' in p
                            for p in json.loads((self.d / 'repmicro.report.json').read_text())['problems']))


if __name__ == '__main__':
    unittest.main()
