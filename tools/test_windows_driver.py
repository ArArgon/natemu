"""tools/windows-driver/build.py: what it refuses, with a message that says what to do; the INF it makes. The build itself needs Microsoft's packages."""
import contextlib
import datetime
import hashlib
import importlib.util
import pathlib
import tempfile
import tomllib
import unittest
import zipfile

HERE = pathlib.Path(__file__).resolve().parent / 'windows-driver'
spec = importlib.util.spec_from_file_location('windows_driver_build', HERE / 'build.py')
build = importlib.util.module_from_spec(spec)
spec.loader.exec_module(build)
PINS = tomllib.loads((HERE / 'pins.toml').read_text())
VERSION = f'100.7.{PINS["revision"]}.1'


class WindowsDriver(unittest.TestCase):
    def setUp(self):
        t = tempfile.TemporaryDirectory()
        self.addCleanup(t.cleanup)
        self.tmp = pathlib.Path(t.name)

    @contextlib.contextmanager
    def stops(self, *texts):
        with self.assertRaises(SystemExit) as e: yield
        for t in texts: self.assertIn(t, str(e.exception))

    def packages(self, leave_out=''):
        """Two small zip files in place of Microsoft's, and pins with their hashes."""
        files, pins = {}, {'packages': {}}
        for key, parts in build.UNPACK.items():
            files[key] = self.tmp / f'{key}.nupkg'
            with zipfile.ZipFile(files[key], 'w') as z:
                for p in parts:
                    if p != leave_out: z.writestr(p + 'a.h' if p.endswith('/') else p, key)
                z.writestr('c/bin/unneeded.exe', 'x')
            pins['packages'][key] = {'name': key.upper(), 'version': '1', 'sha512': hashlib.sha512(files[key].read_bytes()).hexdigest()}
        return pins, files

    def test_packages(self):
        pins, files = self.packages()
        kits = build.unpack(pins, files, self.tmp / 'work')
        self.assertTrue((kits / 'wdk/c/Lib' / build.KIT / 'km/x64/ntoskrnl.lib').is_file())
        self.assertFalse((kits / 'wdk/c/bin').exists())
        files['sdk'].write_bytes(b'cut short')
        with self.stops('is not SDK 1', 'https://www.nuget.org/packages/SDK/1'): build.unpack(pins, files, self.tmp / 'work')
        files['wdk'].unlink()
        with self.stops('no such file', 'https://www.nuget.org/packages/WDK/1'): build.unpack(pins, files, self.tmp / 'work')

    def test_package_without_a_needed_part(self):
        gone = build.UNPACK['sdk'][0]
        with self.stops(gone): build.unpack(*self.packages(gone), self.tmp / 'work')

    def test_missing_compiler(self):
        with self.stops('brew install no-such-formula'): build.tool('no-such-formula', 'clang-cl')

    def package(self, sys_version=VERSION, extra=b''):
        d = self.tmp / 'driver'
        d.mkdir(exist_ok=True)
        (d / 'viogpu3d.inf').write_bytes(f'DriverVer = 12/27/2026,{VERSION}\r\n'.encode())
        (d / 'viogpu3d.sys').write_bytes('FileVersion\0\0'.encode('utf-16le') + f'{sys_version}\0'.encode('utf-16le') + extra)
        return d

    def test_check(self):
        build.check(self.package(), VERSION, {'/private/home'})
        with self.stops('do not both carry'): build.check(self.package('100.7.0.1'), VERSION, set())
        for path in (b'/private/home', '/private/home'.encode('utf-16le')):
            with self.stops('viogpu3d.sys contains the path'): build.check(self.package(extra=path), VERSION, {'/private/home'})

    def test_pins(self):
        self.assertGreater(datetime.date.fromisoformat(PINS['date']), build.VIRTIO_WIN_DATE)
        for s in PINS['sources'].values(): self.assertRegex(s['commit'], '^[0-9a-f]{40}$')
        for p in PINS['packages'].values(): self.assertRegex(p['sha512'], '^[0-9a-f]{128}$')
        self.assertIn(PINS['packages']['wdk']['version'], (HERE.parents[1] / 'docs/guide/windows-3d.md').read_text())
