"""speedometer_ab: reading the runs (Chromium's console excerpt, Firefox's records, warm fills, problem boots), the page's
/steps and per-suite values in the two runners, and the paired per-suite statistics on synthetic runs with a known effect."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import json, math, shutil, tempfile, unittest
sys.path.insert(0, str(pathlib.Path(__file__).parent))
import speedometer_ab as ab
import run_desktop as rd
import run_speedometer as sp
import speedometer_output  # noqa: E402

HERE = pathlib.Path(__file__).parent
EXCERPT = (HERE / 'speedometer_ab_chromium.serial').read_text(errors='replace')   # trimmed from a real desktop-kde-browser boot-1.serial
SUITES = sp.SUITES
FF = 'Mozilla/5.0 (X11; Linux x86_64; rv:140.0) Gecko/20100101 Firefox/140.0'
CH = 'Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/150.0.0.0 Safari/537.36'


def boot(factor=1.0, ua=FF, iters=5, first=3.0, jitter=0.0, boot_no=1):
    """A boot: suite i takes 100+10i ms (iteration 1 `first` times as long), times `factor`, alternating ±jitter by suite."""
    suites = {}
    for i, n in enumerate(SUITES):
        base = (100 + 10 * i) * factor * math.exp(jitter * (1 if i % 2 else -1))
        suites[n] = [base * (first if k == 0 else 1.0) for k in range(iters)]
    return {'boot': boot_no, 'suites': suites, 'scores': [1000 / (sum(v[k] for v in suites.values()) / len(suites)) for k in range(iters)], 'ua': ua}


def side(boots, machine='M', ua=FF, runs=1):
    for b in boots: b['ua'] = ua
    return {'runs': [{'path': f'/r/{k}', 'case': 'c', 'machine': machine, 'boots': boots, 'skipped': []} for k in range(runs)],
            'browser': 'firefox' if ua == FF else 'chromium', 'machine': machine, 'cases': ['c'], 'boots': boots * runs}


class Reading(unittest.TestCase):
    def test_the_chromium_results_line_in_a_console_excerpt_gives_every_suites_iterations(self):
        d = speedometer_output.parse_json_line(EXCERPT, '/done')
        b = ab.boot_from_done(d)
        self.assertEqual(sorted(b['suites']), sorted(SUITES))
        self.assertEqual([round(x, 1) for x in b['suites']['TodoMVC-JavaScript-ES5']], [864.4, 188.1, 211.1, 247.9, 200.2])
        self.assertEqual(len(b['scores']), 5)
        self.assertAlmostEqual(sum(b['scores']) / 5, 4.895850755587919)
        self.assertIn('Chrome/', b['ua'])

    def test_a_cut_off_or_failed_results_line_is_not_a_boot(self):
        cut = EXCERPT[:EXCERPT.index('SP /done') + 500]
        self.assertIsNone(speedometer_output.parse_json_line(cut, '/done'))
        self.assertIsNone(ab.boot_from_done(speedometer_output.parse_json_line('SP /done {"error":"boom"}\n', '/done')))
        self.assertIsNone(ab.boot_from_done(None))

    def test_garbage_before_the_tag_and_a_second_line_are_fine_the_last_one_counts(self):
        text = 'xx\x00\r\nSP /done {"suites":{"a":{"mean":1,"values":[1,2]}}}\r\nnoise SP /done {"suites":{"a":{"mean":3,"values":[3,4]}}} trailing\r\n'
        self.assertEqual(ab.boot_from_done(speedometer_output.parse_json_line(text, '/done'))['suites'], {'a': [3.0, 4.0]})

    def test_desktop_runner_keeps_the_suites_iterations_and_steps_and_the_report_has_a_table(self):
        lines = EXCERPT.replace('\r', '').splitlines() + ['SP /steps {"steps":{"TodoMVC-Vue/Adding":{"parent":"TodoMVC-Vue","mean":3.5,"values":[1,2,3.5]}}}']
        r = rd.sp_results(lines)
        self.assertEqual(len(r['suites']), 20)
        self.assertEqual(len(r['suites']['TodoMVC-Vue']['values']), 5)
        self.assertEqual(r['steps']['TodoMVC-Vue/Adding']['parent'], 'TodoMVC-Vue')
        md = rd.speedometer_suite_lines(r)
        self.assertIn('| TodoMVC-JavaScript-ES5 | 342.3 | 864, 188, 211, 248, 200 |', md)
        self.assertEqual(rd.speedometer_suite_lines(None), [])
        self.assertIsNone(rd.sp_results(lines[:2] + ['SP /done {"score":3.1}'])['suites'])

    def test_firefox_runner_keeps_every_boots_iterations_in_the_summary(self):
        from test_run_speedometer import console
        text = console(score=2.0).replace('SP /done', 'SP /steps {"steps":{"s/t":{"parent":"s","mean":1,"values":[1]}}}\nSP /done')
        boots = [sp.parse(text), sp.parse(console(score=3.0))]
        self.assertEqual(boots[0]['steps'], {'s/t': {'parent': 's', 'mean': 1, 'values': [1]}})
        self.assertIsNone(boots[1]['steps'])
        s = sp.summary(boots)
        self.assertEqual(s['iteration_scores'], [[2.0] * 5, [3.0] * 5])
        self.assertEqual(s['suite_iterations']['Perf-Dashboard'], [[119] * 5, [119] * 5])
        self.assertEqual(s['steps'][0]['s/t']['values'], [1])


class FusedLines(unittest.TestCase):
    """A real Firefox boot (speedometer-natemu, 20261201-204337-f389) whose long /steps line lost its newline on the console,
    so `SP /done` follows the steps' closing braces on the same line: both runners still read the results."""
    TEXT = (HERE / 'speedometer_ab_firefox_fused.serial').read_text(errors='replace')

    def test_firefox_runner_finds_done_and_steps_on_one_line(self):
        r = sp.parse(self.TEXT)
        self.assertTrue(r['done'] and r['error'] is None)
        self.assertAlmostEqual(r['score'], 3.8393507232623008)
        self.assertEqual(len(r['suites']), 20)
        self.assertEqual(len(r['per_iteration']), 5)
        self.assertIn('TodoMVC-JavaScript-ES5/Adding100Items', r['steps'])
        self.assertEqual(sp.problems(r, 5, 4), [])

    def test_desktop_runner_finds_them_too_and_ab_reads_the_boot(self):
        r = rd.sp_results(self.TEXT.splitlines())
        self.assertEqual((len(r['suites']), len(r['per_iteration'])), (20, 5))
        self.assertTrue(r['steps'])
        self.assertEqual(len(ab.boot_from_done(speedometer_output.parse_json_line(self.TEXT, '/done'))['suites']), 20)

    def test_the_guest_server_starts_every_line_on_a_new_line(self):
        self.assertIn("print(f'\\nSP {self.path}", (HERE / 'speedometer' / 'serve.py').read_text())


class Loading(unittest.TestCase):
    def setUp(self):
        self.d = pathlib.Path(tempfile.mkdtemp()); self.addCleanup(shutil.rmtree, self.d, True)

    def case(self, name, files, machine='M1', case='speedometer-natemu'):
        c = self.d / name / 'bench' / machine / case
        c.mkdir(parents=True)
        for f, v in files.items(): (c / f).write_text(v if isinstance(v, str) else '\n'.join(json.dumps(x) for x in v) + '\n')
        return self.d / name

    def rec(self, b, **kw):
        return {'boot': b['boot'], 'fill': False, 'problems': [], 'ua': FF, 'per_iteration': b['scores'], 'suite_values': b['suites'], **kw}

    def test_firefox_records_skip_the_fill_and_the_boots_with_problems(self):
        bs = [boot(boot_no=i) for i in range(4)]
        run = self.case('a', {'bench.jsonl': [self.rec(bs[0], fill=True), self.rec(bs[1]), self.rec(bs[2], problems=['capped']), self.rec(bs[3])]})
        r = ab.load_run(run)
        self.assertEqual([b['boot'] for b in r['boots']], [1, 3])
        self.assertEqual(r['machine'], 'M1')
        self.assertTrue(r['skipped'][0].startswith('boot 2'))

    def test_a_console_only_chromium_run_reads_its_serial_and_the_run_folder_finds_its_case(self):
        run = self.case('c', {'boot-1.serial': EXCERPT}, case='desktop-kde-browser')
        s = ab.load_side([run], None)
        self.assertEqual((s['browser'], s['machine'], s['cases'], len(s['boots'])), ('chromium', 'M1', ['desktop-kde-browser'], 1))
        self.assertEqual(ab.load_run(run / 'bench' / 'M1' / 'desktop-kde-browser')['machine'], 'M1')

    def test_a_drivers_files_are_in_its_groups_folder(self):
        b = boot()
        run = self.case('g', {'bench.jsonl': [self.rec(b)]}, case='speedometer-natemu/speedometer-natemu')
        self.case('g', {'bench.jsonl': [self.rec(b)]}, case='speedometer-qemu/speedometer-qemu')
        for r in (ab.load_run(run, 'speedometer-natemu'), ab.load_run(run / 'bench/M1/speedometer-natemu'),
                  ab.load_run(run / 'bench/M1/speedometer-natemu/speedometer-natemu')):
            self.assertEqual((r['case'], r['machine'], len(r['boots'])), ('speedometer-natemu', 'M1', 1))
        with self.assertRaisesRegex(ab.Refused, 'several cases'): ab.load_run(run)

    def test_a_run_without_values_is_refused_and_two_cases_need_a_choice(self):
        with self.assertRaises(ab.Refused): ab.load_run(self.case('e', {'boot-1.serial': 'nothing\n'}))
        run = self.case('two', {'boot-1.serial': EXCERPT}, case='x')
        shutil.copytree(run / 'bench' / 'M1' / 'x', run / 'bench' / 'M1' / 'y')
        with self.assertRaises(ab.Refused): ab.load_run(run)
        self.assertEqual(ab.load_run(run, 'y')['case'], 'y')


class Statistics(unittest.TestCase):
    def test_t_critical_values(self):
        self.assertEqual(ab.t95(19), 2.093)
        self.assertTrue(2.000 < ab.t95(50) < 2.021 and ab.t95(500) == 1.96)

    def test_a_known_ten_percent_speedup_with_suite_jitter(self):
        base = side([boot(1.0, jitter=0.0)] * 3)
        change = side([boot(0.9, jitter=0.02)] * 3)
        res = ab.compare(base, change, 'all')
        self.assertAlmostEqual(res['paired']['change_pct'], -10.0, places=6)      # the jitter alternates ±, the mean log ratio is ln 0.9
        self.assertEqual((res['faster'], res['slower'], res['paired']['n']), (20, 0, 20))
        self.assertTrue(res['paired']['lo_pct'] < -10.0 < res['paired']['hi_pct'] and res['paired']['hi_pct'] < 0)
        self.assertTrue(res['beyond_noise'] and res['verdict'].startswith('beyond noise'))
        plain = ab.compare(side([boot(1.0)]), side([boot(0.9)]), 'all')                # no jitter: the score rises by 1/0.9
        self.assertAlmostEqual(plain['score_change_pct'], 100 * (1 / 0.9 - 1), places=6)
        self.assertEqual(ab.report(base, change, res)[-1][:29], '**Verdict: beyond noise: the ')

    def test_suites_that_scatter_around_no_change_are_within_noise(self):
        res = ab.compare(side([boot(1.0)]), side([boot(1.0, jitter=0.05)]), 'all')
        self.assertAlmostEqual(res['paired']['change_pct'], 0.0, places=6)
        self.assertFalse(res['beyond_noise'])
        self.assertTrue(res['paired']['lo_pct'] < 0 < res['paired']['hi_pct'] and res['verdict'].startswith('within noise'))
        self.assertEqual((res['faster'], res['slower']), (10, 10))

    def test_per_suite_geometric_mean_over_boots_and_iterations_and_iteration_one_options(self):
        # iteration 1 is 3x the others in every boot: all, skip-first and first see different numbers for the same data
        base, change = side([boot(1.0), boot(1.0)]), side([boot(1.0)])
        s = SUITES[0]
        r_all = ab.compare(base, change, 'all')['suites'][0]
        self.assertAlmostEqual(r_all['base_ms'], 100 * 3 ** (1 / 5))
        self.assertAlmostEqual(ab.compare(base, change, 'skip-first')['suites'][0]['base_ms'], 100.0)
        self.assertAlmostEqual(ab.compare(base, change, 'first')['suites'][0]['base_ms'], 300.0)
        # the cold iteration alone slower in the change: moves 'first' and the split, not 'skip-first'
        slow = boot(1.0, first=4.5)
        res = ab.compare(base, side([slow]), 'all')
        self.assertAlmostEqual(res['split']['iteration 1']['change_pct'], 50.0, places=6)
        self.assertAlmostEqual(res['split']['iterations 2..']['change_pct'], 0.0, places=6)
        self.assertAlmostEqual(ab.compare(base, side([slow]), 'skip-first')['paired']['change_pct'], 0.0, places=6)
        self.assertEqual(s, SUITES[0])

    def test_spread_flags_a_noisy_suite_and_only_that_one(self):
        noisy = boot(1.0)
        noisy['suites'][SUITES[3]] = [300, 100, 300, 100, 300]
        res = ab.compare(side([noisy]), side([boot(1.0)]), 'all', flag_spread=15)
        self.assertEqual([r['suite'] for r in res['suites'] if r['noisy']], [SUITES[3]])
        self.assertIn('! noisy', '\n'.join(ab.report(side([noisy]), side([boot(1.0)]), res)))

    def test_the_bootstrap_is_wider_when_the_boots_disagree_and_always_the_same_for_the_same_data(self):
        agree = ab.compare(side([boot(0.9)] * 4), side([boot(1.0)] * 4), 'all', resamples=300)
        offsets = [boot(f) for f in (0.7, 1.3, 0.8, 1.2)]
        scatter = ab.compare(side([boot(0.9)] * 4), side(offsets), 'all', resamples=300)
        self.assertAlmostEqual(agree['bootstrap']['hi_pct'] - agree['bootstrap']['lo_pct'], 0.0, places=6)
        self.assertGreater(scatter['bootstrap']['hi_pct'] - scatter['bootstrap']['lo_pct'], 10.0)
        self.assertEqual(scatter['bootstrap'], ab.compare(side([boot(0.9)] * 4), side(offsets), 'all', resamples=300)['bootstrap'])
        # a verdict the two intervals disagree on says so
        base = side([boot(1.0)] * 4)
        mixed = ab.compare(base, side([boot(0.97, jitter=0.002)] + [boot(1.2)] * 3), 'all', resamples=300)
        self.assertIsNotNone(mixed['bootstrap'])

    def test_the_sides_must_be_one_browser_and_one_machine(self):
        with self.assertRaises(ab.Refused): ab.compare(side([boot()], machine='A'), side([boot()], machine='B'))
        with self.assertRaises(ab.Refused): ab.compare(side([boot()]), side([boot(ua=CH)], ua=CH))
        with self.assertRaises(ab.Refused): ab.load_side([HERE], None)             # a folder with no run in it

    def test_main_writes_the_numbers(self):
        d = pathlib.Path(tempfile.mkdtemp()); self.addCleanup(shutil.rmtree, d, True)
        runs = []
        for k, f in enumerate((1.0, 0.9)):
            c = d / f'r{k}' / 'bench' / 'M' / 'speedometer-natemu'
            c.mkdir(parents=True)
            b = boot(f)
            (c / 'bench.jsonl').write_text(json.dumps({'boot': 1, 'fill': False, 'problems': [], 'ua': FF, 'per_iteration': b['scores'], 'suite_values': b['suites']}) + '\n')
            runs.append(d / f'r{k}')
        out = d / 'ab.json'
        self.assertEqual(ab.main(['--base', str(runs[0]), '--change', str(runs[1]), '--json', str(out), '--boot-resamples', '0']), 0)
        self.assertAlmostEqual(json.loads(out.read_text())['paired']['change_pct'], -10.0, places=6)
        self.assertEqual(ab.main(['--base', str(runs[0]), '--change', str(d / 'nothing')]), 2)


if __name__ == '__main__':
    unittest.main()
