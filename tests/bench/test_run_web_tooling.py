"""run_web_tooling's console parsing and verdict, the appended cpio, and perf_log's timing-log summary."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import json, shutil, sys, unittest
sys.path.insert(0, str(pathlib.Path(__file__).parent))
import perf_log
import run_web_tooling as w
from testkit import guest_boot
import web_tooling_output  # noqa: E402


def console(tools=web_tooling_output.TOOLS, gm='2.35', rc=0, cpus=4, end=True):
    lines = [f'WTB-BEGIN cpus={cpus} node=v20.19.2 MemTotal: 4000212 kB', 'WTB Running Web Tooling Benchmark v0.5.3…',
             'WTB -------------------------------------']
    lines += [f'WTB {t:>14}: {1 + i / 10:5.2f} runs/s' for i, t in enumerate(tools)]
    lines += ['WTB -------------------------------------']
    if gm: lines.append(f'WTB Geometric mean: {gm:>5} runs/s')
    lines += ['WTB WTB-MAXRSS 696 MiB', f'WTB rc={rc}']
    if end: lines.append('WTB-END uptime=438.26')
    return '\n'.join(lines) + '\n'


class Parse(unittest.TestCase):
    def test_every_tool_the_geometric_mean_and_the_guest(self):
        r = w.parse(console())
        self.assertEqual(list(r['tools']), web_tooling_output.TOOLS)
        self.assertEqual((r['tools']['acorn'], r['tools']['uglify-js'], r['geomean']), (1.0, 2.7, 2.35))
        self.assertEqual((r['max_rss_mib'], r['rc'], r['cpus'], r['node'], r['uptime']), (696, 0, 4, 'v20.19.2', 438.26))
        self.assertEqual(w.problems(r, 4), [])

    def test_a_boot_that_did_not_finish_does_not_count(self):
        self.assertEqual(w.problems(w.parse(console(tools=web_tooling_output.TOOLS[:17], gm=None, end=False)), 4),
                         ['no WTB-END line', 'tools missing: uglify-js', 'no geometric mean'])
        self.assertEqual(w.problems(w.parse(console(rc=1)), 4), ['node exit status 1'])
        self.assertEqual(w.problems(w.parse(console(cpus=1)), 4), ['guest saw 1 CPUs, not 4'])
        self.assertEqual(w.problems(w.parse(console(tools=web_tooling_output.TOOLS + ['jquery'])), 4), ['unknown tools: jquery'])


class Rerun(unittest.TestCase):
    def test_the_console_is_cut_at_each_runs_begin_line(self):
        one = console().splitlines()
        text = '\n'.join([one[0], 'WTB RUN-BEGIN 1', *one[1:-3], 'WTB RUN-BEGIN 2', *one[1:9]]) + '\n'
        runs = w.split_runs(text)
        self.assertEqual([(r['run'], len(r['tools']), r['geomean']) for r in runs], [(1, 18, 2.35), (2, 6, None)])
        self.assertIn('lebab', runs[0]['tools']); self.assertNotIn('lebab', runs[1]['tools'])
        self.assertIn('0.00', web_tooling_output.runs_lines([{**runs[0]}, {**runs[1], 'tools': {'acorn': 0.001}}])[-18])

    def test_stamped_lines_cut_the_timing_log_per_run_and_per_tool(self):
        import tempfile
        from perf_log import bucket_names
        nb = len(bucket_names()); g = bucket_names().index('guest')
        with tempfile.TemporaryDirectory() as d:
            d = pathlib.Path(d)
            st = w.LineStamper(d / 'runs.tsv')
            text = ''
            for ns, line in ((10, 'WTB RUN-BEGIN 1'), (20, 'WTB          acorn: 15.60 runs/s'), (20, 'WTB noise'), (30, 'WTB RUN-BEGIN 2'),
                             (50, 'WTB          acorn:  4.14 runs/s'), (60, 'WTB-END uptime=1')):
                text += line + '\n'; st.feed(text, ns * 10**9)
            st.close()
            self.assertEqual(len((d / 'runs.tsv').read_text().splitlines()), 5)
            # one vCPU: `guest` holds the time so far, and its entries count 1 per second
            (d / 'perf').write_text(''.join(
                f'snap {t * 10**9} ' + ' '.join(str(t * 10**9 if x == g else 0) for x in range(nb)) + '\n' +
                f'snapc {t * 10**9} {t} 0 0 {2 * t} ' + ' '.join(str(t if x == g else 0) for x in range(nb)) + '\n' for t in range(0, 71, 5)))
            runs = w.split_runs(text)
            w.run_windows(runs, d / 'runs.tsv', d / 'perf', 70 * 10**9)
        self.assertEqual([(r['wall_s'], r['complete'], r['buckets_s'], r['counters']['cr3_loads'], r['entries']) for r in runs],
                         [(20.0, True, {'guest': 20.0}, 20, {'guest': 20}), (30.0, True, {'guest': 30.0}, 30, {'guest': 30})])
        self.assertEqual([r['windows']['acorn']['wall_s'] for r in runs], [10.0, 20.0])
        self.assertEqual(runs[1]['windows']['acorn']['counters']['page_faults'], 40)
        self.assertTrue(any(l.startswith('  acorn run 2: wall 20.0 s') for l in web_tooling_output.runs_lines(runs)))

    def test_the_bundle_runs_its_suite_again_when_it_completes(self):
        import re
        pat, rep = (w.RERUN_SED % 3).strip().split('|')[1:3]
        out = re.sub(pat.replace('()', r'\(\)'), lambda _: rep, 'x;\nsuite.run();\n', flags=re.M)   # sed's basic syntax: ( ) literal
        self.assertIn('if (wtbRun < 3)', out); self.assertEqual(out.count('suite.run();'), 2)
        self.assertIn(b'wtb/rerun.sed\0', w.tail(2)); self.assertNotIn(b'wtb/rerun.sed\0', w.tail())


def vcpu(i, cpu, shadow, abort, halted, resets, cr3, tlb):
    return 'vcpu ' + json.dumps({'vcpu': i, 'cpu_ns': cpu, 'host': {'translate': [100 * (i + 1), 2], 'run': [5, 1], 'log': [10, 1], 'port': [0, 0]},
                                 'parts': {'fexc': 600 * (i + 1), 'admit': 100}, 'sources': [1, i, 1],
                                 'resident': {'buckets': {'guest': [cpu - shadow - abort - tlb - 200, 10], 'host': [200, 2], 'shadow': [shadow, 4],
                                                          'abort': [abort, 3], 'tlb': [tlb, cr3], 'halted': [halted, 1]}},
                                 'k1': {'cr3_loads': cr3, 'global_flushes': 0, 'invlpgs': 7, 'page_faults': 9},
                                 'state': {'evictions': 5, 'shadow_resets': resets}})


class PerfSummary(unittest.TestCase):
    def test_vcpu_lines_summed_and_buckets_as_shares_of_cpu_ns(self):
        log = '\n'.join(['mark main 1', 'snap 2 0 0', vcpu(0, 1000, 250, 230, 9000, 100, 4, 20),
                         vcpu(1, 3000, 750, 690, 1000, 300, 6, 60), 'pool {"published":1}', 'mark destroyed 3']) + '\n'
        s = perf_log.perf_summary(log)
        self.assertEqual((s['vcpus'], s['cpu_ns'], s['halted_ns']), (2, 4000, 10000))
        self.assertEqual(list(s['buckets']), ['guest', 'shadow', 'abort', 'host', 'tlb'])   # largest first, no halted
        self.assertEqual((s['buckets']['shadow']['ns'], s['buckets']['shadow']['share'], s['buckets']['abort']['share']), (1000, 0.25, 0.23))
        self.assertEqual(s['translate'], {'ns': 300, 'count': 4, 'parts_ns': {'fexc': 1800, 'admit': 200},
                                          'answers': {'memory': 2, 'disk': 1, 'fexc': 2}})
        self.assertEqual({k: s['counters'][k] for k in ('state.shadow_resets', 'state.evictions', 'k1.page_faults', 'k1.cr3_loads', 'k1.invlpgs')},
                         {'state.shadow_resets': 400, 'state.evictions': 10, 'k1.page_faults': 18, 'k1.cr3_loads': 10, 'k1.invlpgs': 14})
        self.assertEqual(s['cr3'], {'loads': 10, 'tlb_ns': 80, 'tlb_share': 0.02, 'ns_per_flush': 8})
        # The host bucket (400 ns over both vCPUs) by what the vCPU thread did on the host: no `run`, no empty part.
        self.assertEqual(s['host_split'], {'translate': {'ns': 300, 'of_host': 0.75}, 'log': {'ns': 20, 'of_host': 0.05},
                                           'unaccounted': {'ns': 80, 'of_host': 0.2}})
        text = '\n'.join(perf_log.perf_lines(s))
        self.assertIn('shadow        25.0%', text)
        self.assertIn('host bucket 0.00 s: translate 75%, log 5%, unaccounted 20%', text)
        self.assertIn('CR3 loads 10', text)

    def test_a_log_without_vcpu_lines_has_no_summary(self):
        self.assertIsNone(perf_log.perf_summary('mark main 1\nsnap 2 0\n'))
        self.assertIn('no vcpu lines', perf_log.perf_lines(None)[0])


class Sampling(unittest.TestCase):
    def test_the_stamper_marks_each_pattern_once_and_waits_for_a_whole_line(self):
        import tempfile
        f = pathlib.Path(tempfile.mkdtemp()) / 'm.tsv'
        st = guest_boot.Stamper(f, w.MARKS)
        st.feed('boot\nWTB-KTEXT ffffffff81000000\nWTB-BEG', 5)
        st.feed('boot\nWTB-KTEXT ffffffff81000000\nWTB-BEGIN cpus=4\nWTB acorn: 1 runs/s\n', 7)
        st.feed('boot\nWTB-KTEXT ffffffff81000000\nWTB-BEGIN cpus=4\nWTB acorn: 1 runs/s\nWTB-END uptime=1\nWTB-END uptime=2\n', 9)
        st.close()
        self.assertEqual(f.read_text(), '5\tNATEMU-BENCH-KTEXT ffffffff81000000\n7\tNATEMU-BENCH-START\n9\tNATEMU-BENCH-END\n')
        import sample_symbols
        self.assertEqual(sample_symbols.ktext(f), (0xffffffff81000000, None))
        self.assertEqual([n for n, *_ in perf_log.marker_windows(perf_log.read_markers(f), 20)], ['boot', 'run1', 'after'])

    def test_natemu_command_samples_only_when_asked(self):
        import argparse
        import tempfile, tomli_w
        d = pathlib.Path(tempfile.mkdtemp()); self.addCleanup(shutil.rmtree, d, True)
        (d / 'launch.toml').write_text(tomli_w.dumps({'engine': {'fexc': 'f', 'runtime': 'r', 'compile_cache': 'off'}}))
        a = argparse.Namespace(natemu='n', launch=d / 'launch.toml', kernel='k', vcpus=4, ram=4, natemu_set=[])
        self.assertIsNone(guest_boot.natemu_command(a, 'i', 'c', d / 's.serial').launch.get('debug.profile.name'))
        vm = guest_boot.natemu_command(a, 'i', 'c', d / 's.serial', 'p', sample=('o/x', 250))
        self.assertEqual((vm.launch.get('debug.profile.name'), vm.launch.get('debug.profile.interval_us'), vm.launch.get('debug.run.perf_log')),
                         ('o/x', 250, 'p'))

    def test_the_elf_image_holds_the_userlands_elf_files_only(self):
        """Both decompressors: Python 3.14's compression.zstd and the zstd program (older Pythons), each given the
        recipes' zero padding; each mode runs where this machine has it."""
        import io, shutil, stat, subprocess, tempfile
        from unittest import mock
        from play.mkcpio import entry
        import sample_symbols
        raw = io.BytesIO()
        for ino, (name, data) in enumerate([('usr/bin/node', b'\x7fELF' + b'n' * 60), ('etc/passwd', b'root:x:0:0\n'),
                                            ('usr/lib/libxul.so', b'\x7fELF' + b'x' * 9)], 1):
            entry(raw, ino, name, stat.S_IFREG | 0o755, data)
        entry(raw, 0, 'TRAILER!!!', 0)
        exe = shutil.which('zstd') or next((q for q in sample_symbols.ZSTD_PATHS if pathlib.Path(q).is_file()), None)
        try:
            from compression import zstd
            packed, modes = zstd.compress(raw.getvalue()), [None]
        except ImportError:
            packed, modes = None, []
        if exe:
            modes.append(exe)
            packed = packed or subprocess.run([exe, '-cq'], input=raw.getvalue(), stdout=subprocess.PIPE, check=True).stdout
        if not modes: self.skipTest('neither compression.zstd nor the zstd program')
        for mode in modes:
            for pad in (b'', b'\0', b'\0\0', b'\0\0\0'):
                with self.subTest(mode=mode or 'compression.zstd', pad=len(pad)), \
                        mock.patch.object(sample_symbols, 'zstd_tool', lambda: mode):
                    d = pathlib.Path(tempfile.mkdtemp())
                    (d / 'userland.cpio.zst').write_bytes(packed + pad)      # padded to 4 bytes, as the recipes'
                    got = sample_symbols.elf_image(d / 'userland.cpio.zst', d / 'userland.cpio')
                    files = sample_symbols.cpio_files((d / 'userland.cpio').read_bytes())
                    self.assertEqual((got['files'], sorted(files)), (2, ['usr/bin/node', 'usr/lib/libxul.so']))
                    self.assertEqual(list(d.glob('*.cpio')), [d / 'userland.cpio'])      # the decompressed copy is gone
            with self.subTest(mode=mode or 'compression.zstd', junk=True), \
                    mock.patch.object(sample_symbols, 'zstd_tool', lambda: mode):
                d = pathlib.Path(tempfile.mkdtemp())
                (d / 'userland.cpio.zst').write_bytes(packed + b'\0x')      # not zeros after the frame: refused
                with self.assertRaises(SystemExit): sample_symbols.elf_image(d / 'userland.cpio.zst', d / 'userland.cpio')


class Tail(unittest.TestCase):
    def test_the_appended_cpio_holds_the_init_and_the_preload(self):
        t = w.tail()
        self.assertEqual(len(t) % 4, 0)
        for name in (b'dev/console', b'wtb-init', b'wtb/rss.js', b'TRAILER!!!'): self.assertIn(name + b'\0', t)
        self.assertIn(b'node -r /wtb/rss.js $CLI', t)

    def test_report_handles_non_perf_natemu_and_qemu(self):
        base = {'name': 'web-tooling-qemu', 'emu': 'qemu', 'qemu': '0123456789abcdef00', 'vcpus': 4, 'ram_gib': 4,
                'seconds': 312.5, 'tools': {t: 1.0 for t in web_tooling_output.TOOLS}, 'geomean': 1.23, 'max_rss_mib': 512, 'perf': None}
        md = w.report(base)
        self.assertIn('qemu 0123456789abcdef', md)
        self.assertIn('| **geometric mean** | **1.23** |', md)
        self.assertNotIn('no vcpu lines', md)


if __name__ == '__main__':
    unittest.main()
