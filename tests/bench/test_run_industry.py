"""run_industry's score/timing parsers, launch wiring, guest script syntax and resource pins."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import json, pathlib, shutil, subprocess, sys, tempfile, tomllib, types, unittest
import tomli_w
sys.path.insert(0, str(pathlib.Path(__file__).parent))
import run_industry


class Parsers(unittest.TestCase):
    def test_parses_7zip_1t_and_4t_blocks(self):
        serial = (
            '=== 7Z-1T-BEGIN ===\n'
            'Avr:            100   6150   6408 |            100  96363   8402\n'
            'Tot:            100   7405   7405\n'
            '=== 7Z-1T-END ===\n'
            '=== 7Z-MT-BEGIN ===\n'
            'Avr:            364  31262  32838 |            399 367922  32050\n'
            'Tot:            382   8524  32444\n'
            '=== 7Z-MT-END ===\n'
        )
        rows = [(10.0, ['7z-1t-start']), (30.5, ['7z-1t-exit', '0']),
                (31.0, ['7z-mt-start']), (46.2, ['7z-mt-exit', '0'])]
        got = run_industry.parse_sevenzip_boot(rows, serial)
        self.assertEqual(got['mmt1']['tot_mips'], 7405)
        self.assertEqual(got['mmt1']['comp_kibs'], 6150)
        self.assertEqual(got['mmt1']['wall_s'], 20.5)
        self.assertEqual(got['mmt_multi']['tot_mips'], 32444)
        self.assertEqual(got['mmt_multi']['decomp_kibs'], 367922)
        self.assertEqual(got['mmt_multi']['wall_s'], 15.2)

    def test_parses_kbuild_markers(self):
        rows = [
            (1.0, ['gcc', 'gcc', '(Debian', '14.2.0-19)', '14.2.0']),
            (2.0, ['defconfig-start']),
            (8.94, ['defconfig-exit', '0']),
            (9.0, ['kbuild-start']),
            (567.08, ['kbuild-exit', '0', 'guest_s=558.06']),
            (567.5, ['bzimage', 'bytes=13760000', 'sha256=abc123']),
        ]
        got = run_industry.parse_kbuild_boot(rows)
        self.assertEqual(got['defconfig_wall_s'], 6.94)
        self.assertEqual(got['kbuild_wall_s'], 558.08)
        self.assertEqual(got['kbuild_guest_s'], 558.06)
        self.assertEqual(got['kbuild_rc'], 0)
        self.assertEqual(got['bzimage'], {'bytes': 13760000, 'sha256': 'abc123'})

    def test_parses_blender_json_block(self):
        payload = [
            {'scene': {'label': 'monster'}, 'stats': {'samples_per_minute': 25.8742}},
            {'scene': {'label': 'junkshop'}, 'stats': {'samples_per_minute': 12.1054}},
            {'scene': {'label': 'classroom'}, 'stats': {'samples_per_minute': 12.2001}},
        ]
        serial = f'noise\nBLENDER-JSON-BEGIN\n{json.dumps(payload)}\nBLENDER-JSON-END\n'
        rows = [(10.0, ['start']), (161.26, ['exit', '0'])]
        got = run_industry.parse_blender_boot(rows, serial)
        self.assertEqual(got['bl_exit'], 0)
        self.assertEqual(got['wall_s'], 151.26)
        self.assertAlmostEqual(got['total_samples_per_minute'], 50.1797, places=4)
        self.assertEqual(set(got['scenes']), {'monster', 'junkshop', 'classroom'})


class ScriptsLaunchAndPins(unittest.TestCase):
    def test_guest_scripts_are_valid_bash(self):
        scripts = [
            run_industry.sevenzip_script(4),
            run_industry.kbuild_prep_script(),
            run_industry.kbuild_bench_script(4),
            run_industry.blender_prep_script('5.3.0'),
            run_industry.blender_bench_script('5.3.0'),
        ]
        for s in scripts:
            subprocess.run(['bash', '-n'], input=s, text=True, check=True)

    def test_natemu_launch_wires_root_and_work_disks(self):
        d = pathlib.Path(tempfile.mkdtemp()); self.addCleanup(shutil.rmtree, d, True)
        (d / 'launch.toml').write_text(tomli_w.dumps({
            'engine': {'fexc': 'fexc', 'runtime': 'rt', 'compile_cache': 'off'},
            'disk': [{'id': 'root', 'path': 'x'}, {'id': 'blender', 'path': 'y'}],
        }))
        a = types.SimpleNamespace(launch=d / 'launch.toml', inputs=pathlib.Path('in'),
                                  ram=10, vcpus=4, perf_log=False, out=d)
        lf = run_industry.natemu_launch(a, pathlib.Path('r.raw'), pathlib.Path('b.ext4'), 'bench-1', disk_id='blender')
        self.assertEqual(lf.get('disk.root.path'), 'r.raw')
        self.assertEqual(lf.get('disk.blender.path'), 'b.ext4')
        self.assertEqual(lf.get('machine.ram'), '10G')
        self.assertEqual(lf.get('machine.vcpus'), 4)
        self.assertIn('mitigations=off', lf.get('boot.kernel.cmdline'))

    def test_resource_pins_match_resources_toml(self):
        res = tomllib.loads((pathlib.Path(__file__).resolve().parents[1] / 'resources.toml').read_text())['resource']
        self.assertEqual(res['sevenzip-tarball']['sha256'], run_industry.SEVENZIP_TARBALL_SHA)
        self.assertEqual(res['linux-kbuild-tarball']['sha256'], run_industry.KBUILD_TARBALL_SHA)
        self.assertEqual(res['blender-cli-tarball']['sha256'], run_industry.BLENDER_CLI_TARBALL_SHA)


if __name__ == '__main__':
    unittest.main()
