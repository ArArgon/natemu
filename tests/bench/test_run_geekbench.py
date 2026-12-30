"""run_geekbench's score parsing, emulator command construction, guest script syntax and resource pin."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import pathlib, shutil, subprocess, sys, tempfile, tomllib, types, unittest
import tomli_w
sys.path.insert(0, str(pathlib.Path(__file__).parent))
import run_geekbench


class ParseBoot(unittest.TestCase):
    def test_parses_scores_url_and_wall_time_from_markers(self):
        rows = [
            (10.0, ['start']),
            (158.25, ['exit', '0']),
            (158.30, ['score', 'single=1650', 'multi=4720', 'url=https://browser.geekbench.com/v7/cpu/123456']),
            (158.35, ['bench-ok']),
        ]
        got = run_geekbench.parse_boot(rows, '')
        self.assertEqual(got, {
            'single_core': 1650, 'multi_core': 4720,
            'url': 'https://browser.geekbench.com/v7/cpu/123456',
            'gb_exit': 0, 'wall_s': 148.25,
        })

    def test_falls_back_to_serial_output_when_score_marker_absent(self):
        rows = [(5.0, ['start']), (105.5, ['exit', '0'])]
        serial = (
            'GBOUT   https://browser.geekbench.com/v7/cpu/99999\n'
            'GBOUT Single-Core Score             1501\n'
            'GBOUT Multi-Core Score              4321\n'
        )
        got = run_geekbench.parse_boot(rows, serial)
        self.assertEqual(got['single_core'], 1501)
        self.assertEqual(got['multi_core'], 4321)
        self.assertEqual(got['url'], 'https://browser.geekbench.com/v7/cpu/99999')
        self.assertEqual(got['wall_s'], 100.5)


class Commands(unittest.TestCase):
    def _args(self, emu='natemu', perf_log=False):
        d = pathlib.Path(tempfile.mkdtemp()); self.addCleanup(shutil.rmtree, d, True)
        (d / 'launch.toml').write_text(tomli_w.dumps({
            'engine': {'fexc': 'fexc', 'runtime': 'rt', 'compile_cache': 'off'},
            'disk': [{'id': 'root', 'path': 'x'}, {'id': 'gb7', 'path': 'y', 'readonly': True}],
        }))
        return types.SimpleNamespace(
            emu=emu, natemu=pathlib.Path('natemu'), qemu='/opt/homebrew/bin/qemu-system-x86_64',
            launch=d / 'launch.toml', inputs=pathlib.Path('in'), ram=8, vcpus=4,
            perf_log=perf_log, out=d, natemu_set=[],
        )

    def test_natemu_launch_wires_both_disks_and_natemu_set(self):
        a = self._args('natemu', perf_log=True)
        a.natemu_set = ['machine.ps2=false', 'machine.smbios=false']
        vm = run_geekbench.phase_command(a, pathlib.Path('root.raw'), pathlib.Path('gb7.ext4'), 'bench-1')
        self.assertEqual(vm.argv[-4:], ['--set', 'machine.ps2=false', '--set', 'machine.smbios=false'])
        lf = vm.launch
        self.assertEqual(lf.get('disk.root.path'), 'root.raw')
        self.assertEqual(lf.get('disk.gb7.path'), 'gb7.ext4')
        self.assertTrue(lf.get('disk.gb7.readonly'))
        self.assertEqual(lf.get('machine.vcpus'), 4)
        self.assertEqual(lf.get('machine.ram'), '8G')
        self.assertIn('mitigations=off', lf.get('boot.kernel.cmdline'))
        self.assertEqual(lf.get('debug.run.perf_log'), str(a.out / 'perf-bench-1.log'))

    def test_qemu_command_attaches_readonly_gb7_disk_and_mitigations_off(self):
        a = self._args('qemu')
        cmd = run_geekbench.phase_command(a, pathlib.Path('root.raw'), pathlib.Path('gb7.ext4'), 'bench-1')
        self.assertEqual(cmd[0], '/opt/homebrew/bin/qemu-system-x86_64')
        self.assertIn('file=gb7.ext4,format=raw,readonly=on,if=none,id=d1,cache=writeback,aio=threads', cmd)
        self.assertIn('mitigations=off', cmd[cmd.index('-append') + 1])


class GuestAndPins(unittest.TestCase):
    def test_guest_script_is_valid_bash(self):
        for ver in (run_geekbench.GB_VERSION, run_geekbench.GB6_VERSION):
            for binary in ('geekbench_avx2', 'geekbench_x86_64'):
                script = run_geekbench.guest_script(ver, binary)
                subprocess.run(['bash', '-n'], input=script, text=True, check=True)
                self.assertIn(f'./{binary} --cpu', script)

    def test_tarball_pin_matches_resources_toml(self):
        res = tomllib.loads((pathlib.Path(__file__).resolve().parents[1] / 'resources.toml').read_text())
        gb7 = res['resource']['geekbench-tarball']
        self.assertEqual(gb7['sha256'], run_geekbench.GB_TARBALL_SHA)
        self.assertIn(run_geekbench.GB_VERSION, gb7['urls'][0])
        gb6 = res['resource']['geekbench6-tarball']
        self.assertEqual(gb6['sha256'], run_geekbench.GB6_TARBALL_SHA)
        self.assertIn(run_geekbench.GB6_VERSION, gb6['urls'][0])

    def test_geekbench6_launch_uses_gb6_disk(self):
        d = pathlib.Path(tempfile.mkdtemp()); self.addCleanup(shutil.rmtree, d, True)
        (d / 'launch.toml').write_text(tomli_w.dumps({
            'engine': {'fexc': 'fexc', 'runtime': 'rt', 'compile_cache': 'off'},
            'disk': [{'id': 'root', 'path': 'x'}, {'id': 'gb6', 'path': 'y', 'readonly': True}],
        }))
        a = types.SimpleNamespace(
            emu='natemu', version='6.7.3', binary='geekbench_x86_64',
            natemu=pathlib.Path('natemu'), launch=d / 'launch.toml', inputs=pathlib.Path('in'),
            ram=8, vcpus=4, perf_log=False, out=d, natemu_set=[],
        )
        vm = run_geekbench.phase_command(a, pathlib.Path('root.raw'), pathlib.Path('gb6.ext4'), 'bench-1')
        self.assertEqual(vm.launch.get('disk.gb6.path'), 'gb6.ext4')


if __name__ == '__main__':
    unittest.main()
