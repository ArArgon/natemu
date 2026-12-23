"""loop_compare on stored M4 runs (loop_compare_fixtures.json: the result.json / bench.jsonl fields it reads, trimmed from
`main`'s baselines 20261130-014520-72d5, 20261127-152634-3439, 20261127-153100-7c60 and the S4a store-off run
20261129-191345-8b76): the rows, buckets and counters it prints, the marks beyond twice the noise, the unified counters,
and its refusals (other machines, other vCPUs, nothing in common)."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import contextlib, copy, io, json, re, shutil, tempfile, unittest
sys.path.insert(0, str(pathlib.Path(__file__).parent))
import loop_compare as lc

FIX = json.loads((pathlib.Path(__file__).with_name('loop_compare_fixtures.json')).read_text())
M = FIX['machine']
MAIN_DESKTOP, STORE_OFF, MAIN_4, MAIN_1 = '20261130-014520-72d5', '20261129-191345-8b76', '20261127-152634-3439', '20261127-153100-7c60'


class Runs(unittest.TestCase):
    def setUp(self):
        self.d = pathlib.Path(tempfile.mkdtemp()); self.addCleanup(shutil.rmtree, self.d, True)

    def lay(self, rid, machine=M, edit=None, name=None):
        """The fixture run `rid` as the framework leaves it: run.json, result.json, bench/<machine>/<case>/..."""
        run = copy.deepcopy(FIX['runs'][rid])
        if edit: edit(run)
        root = self.d / (name or rid)
        root.mkdir()
        (root / 'run.json').write_text(json.dumps(run['run.json']))
        (root / 'result.json').write_text(json.dumps(run['result.json']))
        for case, files in run['cases'].items():
            c = root / 'bench' / machine / case
            c.mkdir(parents=True)
            for f, v in files.items(): (c / f).write_text(json.dumps(v) + '\n')
        return root

    def rows(self, out):
        """{metric: (baseline, prototype, diff, mark)} of the printed table lines."""
        got = {}
        for l in out:
            m = re.match(r'  (\S.{0,31}?)\s{2,}(\S+)\s+(\S+)\s+(\S+)\s+(?:\S+%\s+)?(\S+)\s*(\*\* \w+)?$', l)
            if m: got[m[1].strip()] = (m[2], m[3], m[4], m[6] or '')
        return got

    def test_a_drivers_files_are_in_its_groups_folder(self):
        old, new = self.lay(STORE_OFF), self.lay(STORE_OFF, name='new')
        for c in (new / 'bench' / M).iterdir():
            files = list(c.iterdir()); (g := c / c.name).mkdir()
            for f in files: f.rename(g / f.name)
        strip = lambda out: [l for l in out if '~/' not in l]
        self.assertEqual(strip(lc.compare(new, old)), strip(lc.compare(old, old)))

    def test_the_desktop_rows_buckets_and_marks(self):
        out = lc.compare(self.lay(STORE_OFF), self.lay(MAIN_DESKTOP))
        self.assertTrue(out[0].startswith(f'prototype {STORE_OFF} (~/natemu-p2-store'), out[0])
        self.assertIn(f'desktop-kde-browser-profile, 4 vCPUs, machine {M}', out)
        r = self.rows(out)
        self.assertEqual(r['boot 1 s'], ('291.22', '420.52', '+129.30', '** worse'))
        self.assertEqual(r['app-chromium-1:start'], ('8.137', '8.786', '+0.649', ''))        # within twice ±0.6
        self.assertEqual(r['app-firefox-1:start'][3], '** worse')
        self.assertEqual(r['session:idle-ready'][:2], ('27.510', '34.610'))
        self.assertEqual(r['Speedometer'], ('3.00', '1.39', '-1.61', '** worse'))           # lower is worse
        self.assertEqual(r['relink'], ('8.57', '0.00', '-8.57', '** better'))
        self.assertEqual(r['enter'][3], '')                                                # +0.86 within twice ±2
        self.assertEqual(r['guest'], ('171.36', '231.55', '+60.19', '** worse'))
        self.assertEqual(r['k1.tlb_us'][:2], ('4,408,003', '10,718,874'))
        self.assertEqual(r['k1.tlb_us'][3], '')                                            # counters: never marked
        self.assertIn(' unified counters over boot 1 (summed over vCPUs): neither run reports them', out)

    def test_guest_marks_use_the_noise_and_no_noise_marks_nothing(self):
        # hackbench at 4 vCPUs against itself with pass 1 slower by 0.25 s (> twice ±0.11) and pass 2 by 0.2 (< twice ±0.13)
        def slower(run):
            h = run['cases']['guest-hackbench']['bench.jsonl']; h['wall_s'] += 0.25; h['wall2_s'] += 0.2
        out = lc.compare(self.lay(MAIN_4, edit=slower, name='proto'), self.lay(MAIN_4), only=['guest-hackbench'])
        r = self.rows(out)
        self.assertEqual(r['pass 1 s'], ('3.100', '3.350', '+0.250', '** worse'))
        self.assertEqual(r['pass 2 s'][3], '')
        # guest-build at 4 vCPUs has no repeat: nothing marked, and it says so
        def much(run): run['cases']['guest-build']['bench.jsonl']['total_s'] += 5
        out = lc.compare(self.lay(MAIN_4, edit=much, name='proto2'), self.lay(MAIN_4, name='base2'), only=['guest-build'])
        self.assertIn(' no repeated run at 4 vCPUs: noise unknown, nothing marked', out)
        self.assertEqual(self.rows(out)['total s'][3], '')
        self.assertEqual(self.rows(out)['cold_exits'][:2], ('45', '45'))

    def test_unified_counters_beside_the_buckets_and_absence_on_one_side(self):
        u = {'adoptions': 1200, 'kills': 30, 'kill_kicks': 90, 'resets': {'code': 2, 'l2': 0},
             'transfers': {'checked': [10, 40], 'local': [0, 0]}}
        def with_unified(run): run['cases']['desktop-kde-browser-profile']['result.json']['boots'][0]['perf']['unified'] = u
        out = lc.compare(self.lay(STORE_OFF, edit=with_unified), self.lay(MAIN_DESKTOP))
        i = next(i for i, l in enumerate(out) if l.startswith(' unified counters'))
        self.assertIn('the baseline reports none', out[i])
        r = self.rows(out[i:])
        self.assertEqual(r['adoptions'], ('-', '1,200', '-', ''))
        self.assertEqual(r['transfers.checked.user'][1], '40')
        self.assertIn('  zero on both sides: resets.l2, transfers.local.sup, transfers.local.user', out)
        # both sides: a difference
        out = lc.compare(self.lay(STORE_OFF, edit=with_unified, name='p'), self.lay(STORE_OFF, edit=with_unified, name='b'))
        self.assertEqual(self.rows(out)['kills'], ('30', '30', '+0', ''))

    def test_refuses_other_machines_vcpus_and_nothing_in_common(self):
        with self.assertRaisesRegex(lc.Refused, 'different machines'):
            lc.compare(self.lay(STORE_OFF, machine='OTHER-MAC'), self.lay(MAIN_DESKTOP))
        with self.assertRaisesRegex(lc.Refused, '4 vCPUs in the baseline, 1 in the prototype'):
            lc.compare(self.lay(MAIN_1), self.lay(MAIN_4), only=['guest-build'])
        with self.assertRaisesRegex(lc.Refused, 'no case to compare'):
            lc.compare(self.lay(MAIN_DESKTOP, name='a'), self.lay(MAIN_4, name='b'))
        with self.assertRaisesRegex(lc.Refused, 'not in both runs: guest-locks'):
            lc.compare(self.lay(MAIN_1, name='c'), self.lay(MAIN_4, name='d'), only=['guest-locks'])
        def phases(run): run['cases']['desktop-kde-browser-profile']['result.json']['phases'] = ['idle']
        with self.assertRaisesRegex(lc.Refused, 'other options'):
            lc.compare(self.lay(STORE_OFF, edit=phases, name='e'), self.lay(MAIN_DESKTOP, name='f'))

    def test_main_exits_2_on_a_refusal(self):
        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            self.assertEqual(lc.main([str(self.lay(STORE_OFF, machine='OTHER-MAC')), str(self.lay(MAIN_DESKTOP))]), 2)
        self.assertIn('different machines', err.getvalue())


if __name__ == '__main__':
    unittest.main()
