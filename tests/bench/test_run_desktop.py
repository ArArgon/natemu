"""run_desktop's analysis on a made-up boot: the driver's windows, the guest-to-host clock, the guest's counters, the
translation requests begun in a window (first-seen code), the frames, the processes' CPU time, the sampler's markers
and the harness appended to the initramfs."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import io, json, shutil, tempfile, tomllib, types, unittest
sys.path.insert(0, str(pathlib.Path(__file__).parent))
import run_desktop as rd
import sample_symbols

OFF = 5_000_000_000            # host ns at guest uptime 0


SIX = rd.PHASES[:6]      # the phases full_console() writes; webtooling has its own tests (WebTooling)


def stamps(lines, late=0.01):
    """(host ns, text) as the runner stamps the driver's lines: each arrives `late` s after its t=."""
    out = []
    for text in lines:
        t = rd.uptime(text)
        out.append((OFF + int((t + late) * 1e9) if t is not None else OFF + int(10.5e9), text))
    return out


def stat(label, t, user, idle, pgfault, rsect, ioms):
    return (f'DE-STAT {label} user={user} nice=0 system=10 idle={idle} iowait=5 irq=0 softirq=0 steal=0 pgfault={pgfault} '
            f'pgmajfault=3 rd=10 rsect={rsect} rms=40 wr=1 wsect=8 wms=1 ioms={ioms} memavail=100 t={t}')


CONSOLE = ['DE-DRIVER phases=,idle,ui,apps, t=10.0', 'DE-KTEXT ffffffff81000000', 'DE-SESSION t=20.0 rt=1.0',
           'DE-SHELL-MAPPED at=50.0 t=50.3', 'DE-KWIN-SCRIPT loaded t=50.4', 'DE-IDLE-READY quiet=ok t=63.0',
           'DE-BEGIN idle t=64.0', stat('idle-begin', 64.0, 100, 1000, 1000, 0, 0), stat('idle-end', 84.0, 300, 8000, 1100, 0, 0), 'DE-END idle t=84.0',
           'DE-PS-BEGIN idle t=84.1', 'DE-PS 100 kwin_wayland cpu=150 minflt=10 majflt=0 rss=1', 'DE-PS 200 plasmashell cpu=60 minflt=5 majflt=0 rss=1',
           'DE-PS-END idle t=84.2',
           'DE-BEGIN app-konsole-1 t=90.0', stat('app-konsole-1-begin', 90.0, 300, 8000, 1100, 1000, 10),
           'DE-MAPPED app-konsole-1 at=95.5 started=90.1 pid=300 t=95.9', stat('app-konsole-1-mapped', 96.0, 600, 8100, 9100, 9192, 400),
           stat('app-konsole-1-settled', 99.0, 700, 8800, 9300, 9192, 410), 'DE-SETTLED app-konsole-1 quiet=ok t=99.0', 'DE-END app-konsole-1 t=99.0',
           'DE-PS-BEGIN apps t=100.0', 'DE-PS 100 kwin_wayland cpu=250 minflt=12 majflt=0 rss=1', 'DE-PS 300 konsole cpu=90 minflt=900 majflt=40 rss=1',
           'DE-PS-END apps t=100.1', 'DE-END-ALL t=101.0']


class Windows(unittest.TestCase):
    def setUp(self):
        self.lines = rd.guest_lines(stamps(CONSOLE))
        self.wins, self.first = rd.windows(self.lines)
        self.by = {w['name']: w for w in self.wins}

    def test_the_windows_and_their_spans(self):
        self.assertEqual(set(self.by), {'idle', 'app-konsole-1', 'app-konsole-1:start', 'app-konsole-1:settle',
                                        'session:shell', 'session:idle-ready'})
        s = self.by['app-konsole-1:start']
        self.assertEqual((s['t0'], s['t1'], s['pid']), (90.1, 95.5, '300'))      # from the command to KWin's own time of the window
        self.assertEqual((self.by['app-konsole-1:settle']['t0'], self.by['app-konsole-1:settle']['t1']), (95.5, 99.0))
        self.assertEqual((self.by['session:shell']['t0'], self.by['session:shell']['t1']), (20.0, 50.0))
        self.assertEqual(self.by['session:idle-ready']['t1'], 60.0)               # the 3 quiet seconds before the line

    def test_a_timed_out_start_has_no_window(self):
        lines = rd.guest_lines(stamps(['DE-BEGIN app-x-1 t=1.0', 'DE-MAPPED app-x-1 timeout started=1.0 t=241.0', 'DE-END app-x-1 t=250.0']))
        names = {w['name'] for w in rd.windows(lines)[0]}
        self.assertEqual(names, {'app-x-1'})

    def test_a_click_start_is_timed_from_the_enter_key_with_its_marks(self):
        lines = rd.guest_lines(stamps(['DE-INPUT key MetaLeft t=9.0', 'DE-BEGIN click-konsole-1 t=10.0', 'DE-INPUT key Enter t=10.1',
                                       'DE-MAPPED click-konsole-1 at=14.0 started=10.4 pid=7 t=14.3', 'DE-SETTLED click-konsole-1 quiet=ok t=16.0',
                                       'DE-END click-konsole-1 t=16.0',
                                       'DE-CLICKMARKS click-konsole-1 dbus=11.5 unit=12.0 exec=12.25 at=14.0 unitline=app-x t=16.5']))
        by = {w['name']: (w['kind'], w['t0'], w['t1']) for w in rd.windows(lines)[0]}
        self.assertEqual(by['click-konsole-1:start'], ('start', 10.1, 14.0))
        self.assertEqual(by['click-konsole-1:click-to-dbus'], ('mark', 10.1, 11.5))
        self.assertEqual(by['click-konsole-1:dbus-to-unit'], ('mark', 11.5, 12.0))
        self.assertEqual(by['click-konsole-1:exec-to-at'], ('mark', 12.25, 14.0))
        self.assertEqual(by['click-konsole-1:click-to-exec'], ('mark', 10.1, 12.25))
        self.assertEqual(by['click-konsole-1'][0], 'click')

    def test_the_guest_counters_over_a_window(self):
        g = rd.guest_delta(rd.stats_lines(self.lines), self.by['app-konsole-1:start'])
        self.assertEqual((g['user_s'], g['pgfault'], g['disk_read_mib'], g['disk_busy_ms']), (3.0, 8000, 4.0, 390))
        self.assertEqual(rd.guest_delta(rd.stats_lines(self.lines), self.by['idle'])['cpu_busy_s'], 2.0)

    def test_the_clock_maps_uptime_to_the_host_by_the_earliest_arrival(self):
        c = rd.Clock(rd.guest_lines(stamps(CONSOLE, late=0.01) + [(OFF + int(70.5e9), 'DE-X t=70.0')]))   # one line 0.5 s late
        self.assertAlmostEqual(c.ns(64.0), OFF + int(64.01e9), delta=10)
        self.assertIsNone(rd.Clock([]).ns(1.0))

    def test_cpu_time_by_process_between_ps_blocks(self):
        p = rd.ps_phases(rd.ps_blocks(self.lines))
        self.assertEqual(p[0]['cpu_s'], {'kwin_wayland': 1.5, 'plasmashell': 0.6})
        self.assertEqual(p[1]['cpu_s'], {'kwin_wayland': 1.0, 'konsole': 0.9})       # plasmashell had no time since


class Requests(unittest.TestCase):
    def test_requests_begun_in_a_window_with_their_sources_and_first_seen_code(self):
        d = pathlib.Path(tempfile.mkdtemp()); self.addCleanup(shutil.rmtree, d, True)
        def line(began, src, h, fexc_ns):
            s = {'m': (1, 0, 0), 'd': (0, 1, 0), 'f': (0, 0, 1)}[src]
            parts = [10, 20, 30, fexc_ns, 0, 40, 0, 50, 60]
            return ' '.join(map(str, [0, 'abc000', '401000', '1000', 'B', *s, 64, h, *parts, sum(parts), 0, '3', 0, 'ffffffffffffffff',
                                      began, 0, 64, 0, '-']))
        (d / 'boot-1.perf.v0').write_text('\n'.join([line(100, 'f', 'aa', 1000), line(200, 'm', 'aa', 0), line(300, 'f', 'bb', 2_000_000),
                                                     line(400, 'd', 'cc', 0)]) + '\n')
        (d / 'boot-1.perf.v1').write_text(line(250, 'f', 'dd', 3_000_000) + '\n' + 'garbage\n')
        r = rd.Requests(d / 'boot-1.perf')
        w = r.between(150, 401)
        self.assertEqual((w['count'], w['answers'], w['first_seen']), (4, {'memory': 1, 'disk': 1, 'fexc': 2, 'none': 0}, 3))
        self.assertEqual(w['parts_s'], {'fexc': 0.005})
        self.assertEqual(r.between(0, 150)['count'], 1)


class Frames(unittest.TestCase):
    def test_flips_in_a_window(self):
        ev = [(t, {'enabled': True, 'offset': t}) for t in (0, 16_000_000, 32_000_000, 132_000_000)] + [(200_000_000, {'enabled': False})]
        f = rd.frames(ev, 0, 1_000_000_000)
        self.assertEqual((f['count'], f['per_s'], f['gap_ms_median'], f['gap_ms_max']), (4, 4.0, 16.0, 100.0))
        self.assertEqual(rd.frames(ev, 500_000_000, 1_000_000_000)['count'], 0)


class Switches(unittest.TestCase):
    NAMES = ['guest', 'halted', 'tlb', 'link']

    def test_stretches_class_each_interval_by_its_busy_vcpus(self):
        # two vCPUs, 4 buckets each; 10 ms intervals (u = 1 ms): one busy, two busy, none busy
        ms, u = 10_000_000, 1_000_000
        sl = [(0, [0] * 8),
              (ms, [6 * u, 0, 4 * u, 0, 0, 10 * u, 0, 0]),                     # vCPU 0 busy (guest + tlb), vCPU 1 halted
              (2 * ms, [14 * u, 0, 6 * u, 0, 10 * u, 10 * u, 0, 0]),            # both busy
              (3 * ms, [14 * u, 10 * u, 6 * u, 0, 10 * u, 20 * u, 0, 0])]       # both halted
        st = rd.stretches(sl, 0, 3 * ms, self.NAMES)
        self.assertEqual((st['one']['wall_s'], st['many']['wall_s'], st['idle']['wall_s']), (0.01, 0.01, 0.01))
        self.assertEqual((st['one']['busy_s'], st['one']['switch_s']['tlb'], st['one']['switch_share']), (0.01, 0.004, 0.4))
        self.assertEqual(st['many']['switch_share'], 0.1)

    def test_counters_between_two_snapc_lines(self):
        per = len(rd.SNAP_COUNTERS) + 2
        sc = [(0, [0] * per * 2), (100, [5, 0, 0, 1, 7, 8] + [1, 0, 0, 2, 0, 0]), (200, [9, 0, 0, 1, 7, 8] * 2)]
        c, entries = rd.counts_between(sc, 0, 100, 2)
        self.assertEqual((c['cr3_loads'], c['page_faults'], entries), (6, 3, [7, 8]))
        c, _ = rd.counts_between(sc, 100, 200, 2)
        self.assertEqual(c['cr3_loads'], 12)
        self.assertIsNone(rd.counts_between(sc, 150, 160, 2))


def vcpu_line(v, unified=None, at_top=False):
    """A timing log's `vcpu` line as the host writes it (crates/host/src/perf.rs), with K1's `unified` object."""
    rec = {'vcpu': v, 'cpu_ns': 1_000_000_000, 'resident': {'buckets': {'guest': [600_000_000, 10], 'pool': [400_000_000, 5],
                                                                       'halted': [2_000_000_000, 3]}},
           'k1': {'cr3_loads': 7, 'page_faults': 11}}
    if unified is not None: (rec if at_top else rec['k1'])['unified'] = unified
    return 'vcpu ' + json.dumps(rec)


class Unified(unittest.TestCase):
    U0 = {'adoptions': 3, 'kills': 2, 'kill_kicks': 6, 'resets': {'code': 1, 'l2': 0, 'peer': 0},
          'l1_emptied': {'cr3': 10, 'kill': 4}, 'transfers': {'local': [5, 6], 'checked': [1, 0]}, 'link_trips': 9}
    U1 = {'adoptions': 4, 'kills': 0, 'kill_kicks': 0, 'resets': {'code': 0, 'l2': 2, 'peer': 1},
          'l1_emptied': {'cr3': 1, 'kill': 0}, 'transfers': {'local': [1, 2], 'checked': [0, 3]}, 'link_trips': 1,
          'guard_misses': 8}

    def test_the_counters_are_summed_over_the_vcpus_beside_the_buckets(self):
        d = pathlib.Path(tempfile.mkdtemp()); self.addCleanup(shutil.rmtree, d, True)
        perf = d / 'boot-1.perf'
        perf.write_text('\n'.join(['mark start 0', 'snap 1 2 3', vcpu_line(0, self.U0), vcpu_line(1, self.U1, at_top=True)]) + '\n')
        s = rd.perf_summary(perf)
        self.assertEqual(s['buckets']['guest']['ns'], 1_200_000_000)            # gu.perf_summary's, unchanged
        u = s['unified']
        self.assertEqual((u['adoptions'], u['kills'], u['kill_kicks'], u['link_trips']), (7, 2, 6, 10))
        self.assertEqual(u['resets'], {'code': 1, 'l2': 2, 'peer': 1})
        self.assertEqual(u['l1_emptied'], {'cr3': 11, 'kill': 4})
        self.assertEqual(u['transfers'], {'local': [6, 8], 'checked': [1, 3]})
        self.assertEqual(u['guard_misses'], 8)                                    # on one vCPU only: its value, not an error
        line = rd.unified_lines(u)[0]
        self.assertIn('adoptions 7', line); self.assertIn('transfers.checked.user 3', line); self.assertIn('resets.l2 2', line)
        self.assertNotIn('resets.peer 0', line)

    def test_a_build_without_them_has_no_unified_object(self):
        d = pathlib.Path(tempfile.mkdtemp()); self.addCleanup(shutil.rmtree, d, True)
        perf = d / 'boot-1.perf'
        perf.write_text(vcpu_line(0) + '\n' + vcpu_line(1) + '\n')
        s = rd.perf_summary(perf)
        self.assertEqual(s['vcpus'], 2)
        self.assertNotIn('unified', s)
        self.assertEqual(rd.unified_lines(None), [])
        self.assertIsNone(rd.unified_summary(''))
        self.assertEqual(rd.unified_summary('vcpu {cut short\n' + vcpu_line(0, {'kills': 2})), {'kills': 2})
        perf.write_text('')
        self.assertIsNone(rd.perf_summary(perf))

    def test_missing_and_odd_fields_are_absent_not_errors(self):
        u = rd.unified_summary('\n'.join([vcpu_line(0, {'kills': 1, 'flag': True, 'none': None, 'transfers': {'local': [1]}}),
                                          vcpu_line(1, {'transfers': {'local': [1, 2], 'guarded': [0, 4]}})]))
        self.assertEqual(u, {'kills': 1, 'transfers': {'local': [2, 2], 'guarded': [0, 4]}})

    def test_the_report_has_the_unified_line(self):
        res = {'name': 'd', 'emu': 'natemu', 'vcpus': 4, 'ram_gib': 8, 'phases': ['idle'], 'compile_cache': 'off',
               'boots': [{'boot': 1, 'seconds': 1.0, 'analysis': {}, 'perf': {'unified': {'adoptions': 5}}}]}
        self.assertIn('unified: adoptions 5', rd.report_md(res))


class Markers(unittest.TestCase):
    def test_the_sampler_markers_name_each_window(self):
        d = pathlib.Path(tempfile.mkdtemp()); self.addCleanup(shutil.rmtree, d, True)
        b = {'stamps': stamps(CONSOLE), 'display': []}
        a = rd.analyse_boot(b, None)
        rd.markers_for_sampler(d / 'm.tsv', b, a)
        texts = [l.split('\t')[1] for l in (d / 'm.tsv').read_text().splitlines()]
        self.assertEqual(texts[:2], ['NATEMU-BENCH-KTEXT ffffffff81000000', 'NATEMU-BENCH-START'])
        self.assertEqual(texts[-1], 'NATEMU-BENCH-END')
        self.assertIn('NATEMU-BENCH-PHASE name=session/idle-ready', texts)
        self.assertIn('NATEMU-BENCH-PHASE name=app-konsole-1/start', texts)
        self.assertLess(texts.index('NATEMU-BENCH-PHASE name=idle'), texts.index('NATEMU-BENCH-PHASE name=app-konsole-1/start'))


class Harness(unittest.TestCase):
    def test_the_cases_launch_wins_over_the_harnesss_set_for_the_same_key(self):
        import tempfile, tomli_w, types
        d = pathlib.Path(tempfile.mkdtemp()); self.addCleanup(shutil.rmtree, d, True)
        (d / 'launch.toml').write_text(tomli_w.dumps({'machine': {'ps2': True}}))
        sets = rd.natemu_sets(types.SimpleNamespace(launch=d / 'launch.toml', natemu_set=['machine.pvpanic=false', 'machine.ps2=false']))
        self.assertEqual(sets, ['machine.pvpanic=false'])

    def test_a_boot_is_the_launch_with_this_boots_settings(self):
        import tempfile, tomli_w, types
        d = pathlib.Path(tempfile.mkdtemp()); self.addCleanup(shutil.rmtree, d, True)
        (d / 'launch.toml').write_text(tomli_w.dumps({'engine': {'fexc': 'f', 'runtime': 'r', 'compile_cache': 'off', 'speculation_barriers': True},
                                                      'disk': [{'id': 'root', 'path': 'x'}]}))
        a = types.SimpleNamespace(launch=d / 'launch.toml', natemu='n', kernel='k', vcpus=4, ram=8, natemu_set=[], phases=['idle'], sp_iterations=5,
                                  guest_perf=False, emu='natemu', norandmaps=False, compile_cache_mb=None)
        lf = rd.natemu_command(a, 'i', 'disk', d / 'boot-1.serial', 'sock', None, None, None).launch
        self.assertEqual((lf.get('disk.root.path'), lf.get('control.socket'), lf.get('display.width'), lf.get('display.device'),
                          lf.get('engine.compile_cache'), lf.get('engine.speculation_barriers')), ('disk', 'sock', 1920, 'bochs', 'off', True))
        self.assertEqual(rd.natemu_command(a, 'i', 'disk', d / 'boot-1.serial', 'sock', None, '/c', ('o/x', 250)).launch.get('engine.compile_cache'), '/c')

    def test_the_appended_cpio_holds_the_harness_and_speedometers_files(self):
        data = rd.tail()
        names = sample_symbols.cpio_files(data)
        for n in ('de-harness/driver.sh', 'de-harness/setup.sh', 'de-harness/session.sh', 'de-harness/serve.py', 'de-harness/hook.js',
                  'de-harness/de-gpu.js', 'de-harness/kwin-demarker/contents/code/main.js', 'de-harness/home-config/kwinrc'):
            self.assertIn(n, names)


def full_console(phases=SIX, v2=True):
    lines = [
        f'DE-DRIVER {"v=2 " if v2 else ""}phases=,{",".join(phases)}, t=10.0',
        'DE-KTEXT ffffffff81000000',
        'DE-SESSION t=20.0 rt=1.0',
        'DE-SHELL-MAPPED at=50.0 t=50.3',
        'DE-KWIN-SCRIPT loaded t=50.4',
        'DE-IDLE-READY quiet=ok t=63.0',
    ]
    t = 64.0
    if 'idle' in phases:
        lines += [f'DE-BEGIN idle t={t}', stat('idle-begin', t, 100, 1000, 1000, 0, 0),
                  stat('idle-end', t + 20, 300, 8000, 1100, 0, 0), f'DE-END idle t={t + 20}']
        t += 22.0
    if 'ui' in phases:
        for name in ('launcher-open', 'launcher-close', 'overview-open', 'overview-close', 'desktop-next', 'desktop-prev'):
            lines += [f'DE-BEGIN ui-{name} t={t}', f'DE-END ui-{name} quiet=ok t={t + 1.0}']
            if v2 and name == 'overview-open':
                lines.append(f'DE-UI-EFFECT ui-{name} before_ov=0 after_ov=1 effect=ok t={t + 1.1}')
            elif v2 and name == 'overview-close':
                lines.append(f'DE-UI-EFFECT ui-{name} before_ov=1 after_ov=0 effect=ok t={t + 1.1}')
            elif v2 and name == 'desktop-next':
                lines.append(f'DE-UI-EFFECT ui-{name} before_desk=1 after_desk=2 before_deskid=d1 after_deskid=d2 effect=ok t={t + 1.1}')
            elif v2 and name == 'desktop-prev':
                lines.append(f'DE-UI-EFFECT ui-{name} before_desk=2 after_desk=1 before_deskid=d2 after_deskid=d1 effect=ok t={t + 1.1}')
            t += 2.0
    if 'apps' in phases:
        for app, pid in (('konsole-1', 301), ('konsole-2', 302), ('dolphin-1', 401), ('dolphin-2', 402)):
            lines += [f'DE-BEGIN app-{app} t={t}', f'DE-MAPPED app-{app} at={t + 1.0} started={t + 0.1} pid={pid} t={t + 1.2}',
                      f'DE-SETTLED app-{app} quiet=ok t={t + 3.0}', f'DE-END app-{app} t={t + 3.1}']
            t += 4.0
        effects = {
            'window-place': 'before_win=w2 after_win=w2 before_cls=dolphin after_cls=dolphin before_pid=402 after_pid=402 before_normal=1 after_normal=1 before_geom=200,200,1000,700 after_geom=80,60,900,600 effect=ok',
            'window-move': 'before_win=w2 after_win=w2 before_normal=1 after_normal=1 before_geom=80,60,900,600 after_geom=560,300,900,600 effect=ok',
            'window-grow': 'before_win=w2 after_win=w2 before_normal=1 after_normal=1 before_geom=560,300,900,600 after_geom=560,300,1260,840 effect=ok',
            'window-maximize': 'before_win=w2 after_win=w2 before_normal=1 after_normal=1 before_geom=560,300,1260,840 after_geom=0,0,1920,1036 before_max=0 after_max=3 effect=ok',
            'window-restore': 'before_win=w2 after_win=w2 before_normal=1 after_normal=1 before_geom=0,0,1920,1036 after_geom=560,300,1260,840 before_max=3 after_max=0 effect=ok',
            'window-switch': 'before_win=w2 after_win=w2 before_cls=dolphin after_cls=dolphin before_pid=402 after_pid=402 before_normal=1 after_normal=1 switches=4 distinct=2 seq=w1,w2,w1,w2 other_pid=302 expected_other_pid=302 other_cls=konsole effect=ok',
        }
        for name, extra in effects.items():
            lines += [f'DE-BEGIN ui-{name} t={t}', f'DE-END ui-{name} quiet=ok t={t + 1.0}']
            if v2: lines.append(f'DE-UI-EFFECT ui-{name} {extra} t={t + 1.1}')
            t += 2.0
    if 'click' in phases:
        for app, pid in (('konsole-1', 501), ('konsole-2', 502), ('dolphin-1', 601), ('dolphin-2', 602)):
            lines += [f'DE-BEGIN click-{app} t={t}', f'DE-INPUT key Enter t={t + 0.1}',
                      f'DE-MAPPED click-{app} at={t + 1.0} started={t + 0.2} pid={pid} t={t + 1.2}',
                      f'DE-SETTLED click-{app} quiet=ok t={t + 3.0}', f'DE-END click-{app} t={t + 3.1}']
            t += 4.0
    if 'browsers' in phases:
        for app, pid in (('chromium-1', 701), ('chromium-2', 702), ('firefox-1', 801), ('firefox-2', 802)):
            lines += [f'DE-BEGIN app-{app} t={t}', f'DE-MAPPED app-{app} at={t + 2.0} started={t + 0.1} pid={pid} t={t + 2.2}',
                      f'DE-SETTLED app-{app} quiet=ok t={t + 5.0}', f'DE-END app-{app} t={t + 5.1}']
            t += 6.0
    if 'speedometer' in phases:
        lines += [f'DE-BEGIN app-chromium-3 t={t}', f'DE-MAPPED app-chromium-3 at={t + 2.0} started={t + 0.1} pid=901 t={t + 2.2}',
                  f'DE-SETTLED app-chromium-3 quiet=timeout t={t + 92.0}', f'DE-END app-chromium-3 t={t + 92.5}',
                  'SP /done {"score":3.14,"scoreText":"3.14"}']
        t += 95.0
    lines.append(f'DE-END-ALL t={t}')
    return lines


def eval_problems(lines, phases=SIX, exit_code=0, capped=False):
    b = {'stamps': stamps(lines), 'display': [], 'lines': lines, 'exit': exit_code, 'capped': capped}
    a = rd.analyse_boot(b, None)
    a['speedometer'] = rd.sp_results(lines)
    return rd.problems(types.SimpleNamespace(phases=list(phases)), b, a)


class ProblemsAndAnalyse(unittest.TestCase):
    def test_valid_full_v2_and_legacy_boots_pass(self):
        self.assertEqual(eval_problems(full_console(SIX, v2=True)), [])
        self.assertEqual(eval_problems(full_console(('idle', 'ui', 'apps'), v2=False), phases=('idle', 'ui', 'apps')), [])

    def test_missing_rows_fail(self):
        base = full_console()
        for needle, expected in [
            ('DE-END app-dolphin-2', 'missing row: app-dolphin-2'),
            ('DE-MAPPED app-dolphin-2', 'missing row: app-dolphin-2:start'),
            ('DE-SETTLED app-konsole-1', 'missing row: app-konsole-1:settle'),
            ('DE-END ui-window-grow', 'missing row: ui-window-grow'),
            ('DE-END click-dolphin-1', 'missing row: click-dolphin-1'),
            ('DE-END app-firefox-2', 'missing row: app-firefox-2'),
            ('DE-END app-chromium-3', 'missing row: app-chromium-3'),
        ]:
            broken = [l for l in base if not l.startswith(needle)]
            probs = eval_problems(broken)
            self.assertTrue(any(expected in p for p in probs), (needle, probs))

    def test_timeouts_errors_exit_and_never_idle_fail(self):
        base = full_console()
        cases = [
            (lambda ls: [l for l in ls if not l.startswith('DE-DRIVER ')], 'missing DE-DRIVER'),
            (lambda ls: [l.replace('DE-DRIVER v=2', 'DE-DRIVER v=bad') for l in ls], 'invalid DE-DRIVER version'),
            (lambda ls: [l.replace('phases=,idle,ui,apps,click,browsers,speedometer,', 'phases=,idle,') for l in ls], 'phases mismatch'),
            (lambda ls: [l for l in ls if not l.startswith('DE-END-ALL')], 'no DE-END-ALL'),
            (lambda ls: [l.replace('DE-IDLE-READY quiet=ok', 'DE-IDLE-READY quiet=timeout') for l in ls], 'DE-IDLE-READY not quiet=ok'),
            (lambda ls: [l.replace('DE-IDLE-READY quiet=ok', 'DE-IDLE-READY') for l in ls], 'DE-IDLE-READY not quiet=ok'),
            (lambda ls: [l for l in ls if not l.startswith('DE-IDLE-READY')], 'no DE-IDLE-READY'),
            (lambda ls: [l.replace('DE-END ui-overview-open quiet=ok', 'DE-END ui-overview-open quiet=timeout') for l in ls], 'ui timeout: ui-overview-open'),
            (lambda ls: [l.replace('DE-END ui-overview-open quiet=ok', 'DE-END ui-overview-open') for l in ls], 'ui timeout: ui-overview-open'),
            (lambda ls: [l.replace('DE-SETTLED app-konsole-1 quiet=ok', 'DE-SETTLED app-konsole-1 quiet=timeout') for l in ls], 'settle timeout: app-konsole-1'),
            (lambda ls: [l.replace('DE-SETTLED app-konsole-1 quiet=ok', 'DE-SETTLED app-konsole-1') for l in ls], 'settle timeout: app-konsole-1'),
            (lambda ls: [l.replace('DE-SETTLED click-konsole-1 quiet=ok', 'DE-SETTLED click-konsole-1 quiet=timeout') for l in ls], 'settle timeout: click-konsole-1'),
            (lambda ls: [l.replace('DE-SETTLED app-chromium-1 quiet=ok', 'DE-SETTLED app-chromium-1 quiet=timeout') for l in ls], 'settle timeout: app-chromium-1'),
            (lambda ls: [l.replace('DE-KWIN-SCRIPT loaded', 'DE-KWIN-SCRIPT missing') for l in ls], 'demarker script'),
            (lambda ls: [l for l in ls if not l.startswith('DE-KWIN-SCRIPT ')], 'no DE-KWIN-SCRIPT'),
            (lambda ls: [l.replace('DE-SHELL-MAPPED at=50.0', 'DE-SHELL-MAPPED timeout') for l in ls], 'plasmashell'),
            (lambda ls: ls[:-1] + ['DE-KILLED pid=901 t=299.0', ls[-1]], 'close killed'),
            (lambda ls: ls[:-1] + ['DE-QUIET-TIMEOUT close-konsole t=299.0', ls[-1]], 'quiet timeout'),
            (lambda ls: ls[:-1] + ['DE-SP-TIMEOUT t=299.0', ls[-1]], 'DE-SP-TIMEOUT'),
            (lambda ls: ls[:-1] + ['DE-SP-NO-HOOK t=299.0', ls[-1]], 'DE-SP-NO-HOOK'),
            (lambda ls: [l for l in ls if not l.startswith('SP /done')], 'Speedometer: no score'),
        ]
        for mutate, expected in cases:
            probs = eval_problems(mutate(base))
            self.assertTrue(any(expected in p for p in probs), (expected, probs))
        self.assertIn('vm exit: 1', eval_problems(base, exit_code=1))
        self.assertIn('vm exit: None', eval_problems(base, exit_code=None))
        self.assertIn('capped', eval_problems(base, capped=True))

    def test_ui_effect_noops_fail(self):
        base = full_console(('idle', 'ui', 'apps'), v2=True)
        bad_lines = [
            ('DE-UI-EFFECT ui-overview-open ', 'DE-UI-EFFECT ui-overview-open before_ov=0 after_ov=0 effect=noop t=90.0'),
            ('DE-UI-EFFECT ui-overview-close ', 'DE-UI-EFFECT ui-overview-close before_ov=1 after_ov=1 effect=ok t=90.0'),
            ('DE-UI-EFFECT ui-desktop-next ', 'DE-UI-EFFECT ui-desktop-next before_desk=1 after_desk=1 before_deskid=d1 after_deskid=d1 effect=noop t=90.0'),
            ('DE-UI-EFFECT ui-desktop-next ', 'DE-UI-EFFECT ui-desktop-next before_desk=1 after_desk=2 before_deskid=d1 after_deskid=d1 effect=ok t=90.0'),
            ('DE-UI-EFFECT ui-window-place ', 'DE-UI-EFFECT ui-window-place before_win=w2 after_win=w2 before_normal=1 after_normal=1 before_geom=200,200,1000,700 after_geom=200,200,1000,700 effect=ok t=90.0'),
            ('DE-UI-EFFECT ui-window-move ', 'DE-UI-EFFECT ui-window-move before_win=w2 after_win=w1 before_normal=1 after_normal=1 before_geom=80,60,900,600 after_geom=560,300,900,600 effect=ok t=90.0'),
            ('DE-UI-EFFECT ui-window-move ', 'DE-UI-EFFECT ui-window-move before_win=w2 after_win=w2 before_normal=1 after_normal=1 before_geom=80,60,900,600 after_geom=104,72,900,600 effect=ok t=90.0'),
            ('DE-UI-EFFECT ui-window-grow ', 'DE-UI-EFFECT ui-window-grow before_win=w2 after_win=w2 before_normal=1 after_normal=1 before_geom=560,300,900,600 after_geom=560,300,900,600 effect=ok t=90.0'),
            ('DE-UI-EFFECT ui-window-maximize ', 'DE-UI-EFFECT ui-window-maximize before_win=w2 after_win=w2 before_normal=1 after_normal=1 before_geom=560,300,1260,840 after_geom=560,300,1261,841 before_max=0 after_max=0 effect=ok t=90.0'),
            ('DE-UI-EFFECT ui-window-restore ', 'DE-UI-EFFECT ui-window-restore before_win=w2 after_win=w2 before_normal=1 after_normal=1 before_geom=0,0,1920,1036 after_geom=560,300,1260,840 before_max=3 after_max=3 effect=ok t=90.0'),
            ('DE-UI-EFFECT ui-window-switch ', 'DE-UI-EFFECT ui-window-switch before_win=w2 after_win=w2 before_cls=dolphin after_cls=dolphin before_pid=402 after_pid=402 before_normal=1 after_normal=1 switches=0 distinct=1 seq=none other_pid=none expected_other_pid=302 effect=noop t=90.0'),
            ('DE-UI-EFFECT ui-window-switch ', 'DE-UI-EFFECT ui-window-switch before_win=w2 after_win=w2 before_cls=dolphin after_cls=dolphin before_pid=402 after_pid=402 before_normal=1 after_normal=1 switches=1 distinct=2 seq=w1 other_pid=302 expected_other_pid=302 effect=ok t=90.0'),
            ('DE-UI-EFFECT ui-window-switch ', 'DE-UI-EFFECT ui-window-switch before_win=w2 after_win=w2 before_cls=dolphin after_cls=dolphin before_pid=402 after_pid=402 before_normal=1 after_normal=1 switches=4 distinct=2 seq=w1,w1,w2,w2 other_pid=302 expected_other_pid=302 effect=ok t=90.0'),
            ('DE-UI-EFFECT ui-window-switch ', 'DE-UI-EFFECT ui-window-switch before_win=w2 after_win=w2 before_cls=dolphin after_cls=dolphin before_pid=402 after_pid=402 before_normal=1 after_normal=1 switches=4 distinct=2 seq=w1,w2,w1,w2 other_pid=999 expected_other_pid=302 effect=ok t=90.0'),
        ]
        for prefix, replacement in bad_lines:
            mutated = [replacement if l.startswith(prefix) else l for l in base]
            probs = eval_problems(mutated, phases=('idle', 'ui', 'apps'))
            self.assertTrue(any('ui no-op:' in p for p in probs), (replacement, probs))
        missing_effect = [l for l in base if not l.startswith('DE-UI-EFFECT ui-window-place ')]
        self.assertIn('ui effect missing: ui-window-place', eval_problems(missing_effect, phases=('idle', 'ui', 'apps')))
        dup_effect = [l.replace('effect=ok', 'effect=noop') if l.startswith('DE-UI-EFFECT ui-window-switch ') else l for l in base]
        dup_effect.insert(-1, 'DE-UI-EFFECT ui-window-switch before_win=w2 after_win=w2 before_cls=dolphin after_cls=dolphin before_pid=402 after_pid=402 before_normal=1 after_normal=1 switches=4 distinct=2 seq=w1,w2,w1,w2 other_pid=302 expected_other_pid=302 effect=ok t=199.0')
        self.assertIn('ui effect duplicate: ui-window-switch', eval_problems(dup_effect, phases=('idle', 'ui', 'apps')))

    def test_analyse_rejudges_stored_runs_and_preserves_contention_and_translate(self):
        d = pathlib.Path(tempfile.mkdtemp()); self.addCleanup(shutil.rmtree, d, True)
        lines = full_console(('idle', 'browsers', 'speedometer'), v2=True)
        (d / 'boot-1.markers.json').write_text(json.dumps(stamps(lines)))
        (d / 'boot-1.display.jsonl').write_text('')
        (d / 'boot-1.perf').write_text('')
        tr_idle = {'count': 1418, 'host_s': 0.5, 'parts_s': {'fexc': 0.1}, 'first_seen': 10,
                   'answers': {'memory': 1400, 'disk': 0, 'fexc': 18, 'none': 0}}
        stored = {'name': 'desktop-kde-browser', 'emu': 'natemu', 'vcpus': 4, 'ram_gib': 8,
                  'phases': ['idle', 'browsers', 'speedometer'], 'compile_cache': 'off', 'pass': False,
                  'boots': [{'boot': 1, 'seconds': 100.0, 'exit': 0, 'capped': False, 'contended': [], 'problems': ['stale'],
                             'analysis': {'requests_files': 4, 'windows': [{'name': 'idle', 'translate': tr_idle}]}}]}
        (d / 'result.json').write_text(json.dumps(stored))
        self.assertEqual(rd.analyse(types.SimpleNamespace(out=d)), 0)
        res = json.loads((d / 'result.json').read_text())
        self.assertTrue(res['pass'])
        self.assertEqual(res['boots'][0]['problems'], [])
        self.assertEqual(res['boots'][0]['speedometer']['score'], 3.14)
        self.assertEqual(res['boots'][0]['analysis']['requests_files'], 4)
        idle_w = next(w for w in res['boots'][0]['analysis']['windows'] if w['name'] == 'idle')
        self.assertEqual(idle_w['translate']['count'], 1418)

        stored['boots'][0]['contended'] = ['qemu']
        (d / 'result.json').write_text(json.dumps(stored))
        self.assertEqual(rd.analyse(types.SimpleNamespace(out=d)), 3)

        broken = [l.replace('DE-SETTLED app-chromium-1 quiet=ok', 'DE-SETTLED app-chromium-1 quiet=timeout') for l in lines]
        (d / 'boot-1.markers.json').write_text(json.dumps(stamps(broken)))
        stored['pass'] = True
        stored['boots'][0]['contended'] = []
        stored['boots'][0]['problems'] = []
        (d / 'result.json').write_text(json.dumps(stored))
        self.assertEqual(rd.analyse(types.SimpleNamespace(out=d)), 1)
        res = json.loads((d / 'result.json').read_text())
        self.assertFalse(res['pass'])
        self.assertIn('settle timeout: app-chromium-1 (quiet=timeout)', res['boots'][0]['problems'])

    def test_family_toml_has_plain_build_desktop_cases(self):
        fam = tomllib.loads((pathlib.Path(__file__).with_name('family.toml')).read_text())
        desktop = next(s for s in fam['suite'] if s['name'] == 'desktop')
        cases = desktop['cases']
        self.assertIn('desktop-kde', cases)
        self.assertIn('desktop-kde-browser', cases)
        for name, phases in (('desktop-kde', 'idle,ui,apps'), ('desktop-kde-browser', 'idle,browsers,speedometer')):
            argv = cases[name]['argv']
            self.assertEqual(cases[name]['launch']['engine']['runtime'], '{runtime}')       # the ordinary resident, not the `perf` build
            self.assertNotIn('--perf-log', argv)
            self.assertEqual(argv[argv.index('--phases') + 1], phases)


class WebTooling(unittest.TestCase):
    """The webtooling phase: the page in the harness, the hook's lines cut into runs and tools, the verdict."""

    def hook_lines(self):
        j = json.dumps
        ev = [(100, 'DE-WTB-BEGIN runs=2 cap=1500 t=90.0'), (110, 'SP /log ' + j({'wtb': 'loaded', 'runs': 2})),
              (111, 'SP /log ' + j({'wtb': 'run', 'run': 1, 'link': 'Start test'})),
              (111, 'SP /log ' + j({'wtb': 'iter', 'run': 1, 'tool': 'acorn', 'iter': 1})),
              (112, 'SP /log ' + j({'wtb': 'iter', 'run': 1, 'tool': 'acorn', 'iter': 2})),
              (113, 'SP /log ' + j({'wtb': 'tool', 'run': 1, 'tool': 'acorn', 'hz': 10.0})),
              (113, 'SP /log ' + j({'wtb': 'iter', 'run': 1, 'tool': 'babel', 'iter': 1})),
              (117, 'SP /log ' + j({'wtb': 'tool', 'run': 1, 'tool': 'babel', 'hz': 5.0})),
              (117, 'SP /log ' + j({'wtb': 'tool', 'run': 1, 'tool': 'geomean', 'hz': 7.07})),
              (118, 'SP /log ' + j({'wtb': 'run', 'run': 2, 'link': 'Test again'})),
              (118, 'SP /log ' + j({'wtb': 'iter', 'run': 2, 'tool': 'acorn', 'iter': 1})),
              (128, 'SP /log ' + j({'wtb': 'iter', 'run': 2, 'tool': 'acorn', 'iter': 2})),
              (138, 'SP /log ' + j({'wtb': 'tool', 'run': 2, 'tool': 'acorn', 'hz': 0.1})),
              (138, 'SP /log ' + j({'wtb': 'iter', 'run': 2, 'tool': 'babel', 'iter': 1})),
              (168, 'SP /log ' + j({'wtb': 'iter', 'run': 2, 'tool': 'babel', 'iter': 2}))]
        return [(s * 10**9, t) for s, t in ev]

    def test_runs_and_tools_are_cut_at_the_hooks_lines(self):
        cut = self.hook_lines() + [(200 * 10**9, 'DE-WTB-TIMEOUT t=190.0'), (200 * 10**9, 'DE-WTB-END t=190.0')]
        r = rd.wtb_results(cut, None)
        one, two = r['runs']
        self.assertEqual((one['tools'], one['geomean'], one['wall_s'], one['complete'], one['link']),
                         ({'acorn': 10.0, 'babel': 5.0}, 7.07, 7.0, True, 'Start test'))
        self.assertEqual((one['windows']['acorn']['wall_s'], one['windows']['acorn']['iter_s_median'], one['windows']['babel']['wall_s']), (2.0, 1.0, 4.0))
        # the second run: acorn finished (10 s an iteration), babel was in its second iteration when the cap came
        self.assertEqual((two['tools'], two['geomean'], two['wall_s'], two['complete'], two['link']), ({'acorn': 0.1}, None, 82.0, False, 'Test again'))
        self.assertEqual((two['windows']['acorn']['iter_s_median'], two['windows']['babel']['complete'], two['windows']['babel']['iterations'],
                          two['windows']['babel']['iter_s_median'], two['windows']['babel']['wall_s']), (10.0, False, 2, 30.0, 62.0))
        self.assertFalse(r['done'])
        from run_web_tooling import runs_lines
        text = '\n'.join(runs_lines(r['runs']))
        self.assertIn('babel run 2 (not finished): wall 62.0 s, iterations 2 at 30.0 s (median)', text)
        self.assertIn('run 2: geometric mean None runs/s, 1 tools, wall 82.0 s (not finished)', text)
        done = rd.wtb_results(self.hook_lines()[:9] + [(119 * 10**9, 'SP /done {"wtb": "done", "runs": 1}')], None)
        self.assertEqual((done['done'], done['runs'][0]['complete'], done['runs'][0]['wall_s']), (True, True, 8.0))
        self.assertIsNone(rd.wtb_results([(1, 'SP /log {"suite": "x"}')], None))

    def test_the_first_run_must_finish_and_a_cut_second_run_is_not_a_failure(self):
        lines = full_console(('idle',)) [:-1]
        t = 100.0
        lines += [f'DE-BEGIN app-chromium-4 t={t}', f'DE-MAPPED app-chromium-4 at={t + 2.0} started={t + 0.1} pid=901 t={t + 2.2}',
                  f'DE-SETTLED app-chromium-4 quiet=timeout t={t + 92.0}', f'DE-END app-chromium-4 t={t + 92.5}', f'DE-END-ALL t={t + 99}']
        lines[0] = lines[0].replace('phases=,idle,', 'phases=,idle,webtooling,')
        def verdict(hook):
            b = {'stamps': stamps(lines) + hook, 'display': [], 'lines': lines, 'exit': 0, 'capped': False}
            a = rd.analyse_boot(b, None); a['speedometer'] = None
            a['webtooling'] = rd.wtb_results(b['stamps'], None)
            return rd.problems(types.SimpleNamespace(phases=['idle', 'webtooling']), b, a)
        self.assertEqual(verdict(self.hook_lines()), [])
        self.assertEqual(verdict(self.hook_lines()[:6]), ['Web Tooling: the first run did not finish'])
        self.assertEqual(verdict([]), ['Web Tooling: the first run did not finish'])

    def test_the_page_goes_into_the_harness_with_the_hook(self):
        import tempfile
        with tempfile.TemporaryDirectory() as d:
            d = pathlib.Path(d)
            for n in rd.WTB_PAGE: (d / n).write_bytes(b'<html><head><script src="browser.js"></script></head></html>' if n == 'index.html' else n.encode())
            data = rd.tail(d)
            names = sample_symbols.cpio_files(data)
            for n in (*rd.WTB_PAGE, 'wtb-hook.js'): self.assertIn(f'de-harness/wtb/{n}', names)
            off, size = names['de-harness/wtb/index.html']
            self.assertIn(b'<script src="browser.js"></script><script src="wtb-hook.js"></script></head>', data[off:off + size])
            (d / 'index.html').write_bytes(b'<html></html>')
            with self.assertRaises(SystemExit): rd.tail(d)
        self.assertNotIn('de-harness/wtb/index.html', sample_symbols.cpio_files(rd.tail()))
        args = types.SimpleNamespace(phases=['idle', 'webtooling'], sp_iterations=5, guest_perf=False, emu='natemu', norandmaps=False, wtb_runs=2, wtb_cap=900)
        self.assertIn(' de.wtbruns=2 de.wtbcap=900', rd.cmdline(args))


if __name__ == '__main__':
    unittest.main()
