#!/usr/bin/env python3
"""Builds the disc with natemu's Windows 3D driver, for Neptune or for Venera, on a Mac.

  build.py [--work DIR] [--venera SETUP.exe] WDK.nupkg SDK.nupkg OUT.iso

WDK.nupkg and SDK.nupkg are Microsoft's packages, downloaded by the user; pins.toml names them. DIR keeps the sources and the unpacked
packages for the next build. SETUP.exe is the installer Venera released, also downloaded by the user: the disc then carries its driver.
Needs LLVM's clang-cl and lld-link, on PATH or Homebrew's llvm and lld, and git. OUT.iso is replaced only by a finished build.
Nothing of Microsoft's goes on the disc. What each part is made from: docs/design/windows-3d-driver.md.
"""
import argparse, concurrent.futures, datetime, hashlib, os, re, shutil, subprocess, sys, tempfile, zipfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
KIT = '10.0.26100.0'
KERNEL_LIBS = ['ntoskrnl', 'hal', 'wmilib', 'displib']
START_LIBS = {False: 'bufferoverflowfastfailk', True: 'BufferOverflowK'}      # by windows7: the first leaves setting the stack cookie to Windows 8's loader and stops Windows 7
UNPACK = {'wdk': [f'c/Include/{KIT}/{d}/' for d in ('km', 'shared', 'um')] + [f'c/Lib/{KIT}/km/x64/{n}.lib' for n in (*KERNEL_LIBS, *START_LIBS.values())],
          'sdk': [f'c/Include/{KIT}/{d}/' for d in ('ucrt', 'shared', 'um')]}
# the display driver of virtio-win's disc has the same rank as ours, and Windows then takes the newer date; this is the newest one seen
VIRTIO_WIN_DATE = datetime.date(2026, 7, 22)
WINDOWS_10 = ['-DWINVER=0x0A00', '-D_WIN32_WINNT=0x0A00']


def stop(text):
    sys.exit(f'windows-driver: {text}')


def run(*cmd, **kw):
    r = subprocess.run([str(c) for c in cmd], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, errors='replace', **kw)
    if r.returncode:
        errors = [l for l in r.stdout.splitlines() if 'error' in l] or r.stdout.splitlines()
        stop(f'{Path(cmd[0]).name} failed ({r.returncode}):\n  ' + ' '.join(str(c) for c in cmd)[-300:] + '\n' + '\n'.join(errors[:20]))
    return r.stdout


def tool(formula, name):
    if p := shutil.which(name): return Path(p)
    for prefix in ('/opt/homebrew', '/usr/local'):      # Homebrew keeps llvm off PATH
        if (p := Path(prefix, 'opt', formula, 'bin', name)).exists(): return p
    stop(f'{name} is missing. Install it with: brew install {formula}')


def unpack(pins, files, work):
    """The parts of Microsoft's packages the build reads, in work/kits."""
    kits = work / 'kits'
    want = '\n'.join([*(p['sha512'] for p in pins['packages'].values()), repr(UNPACK)])
    for key, file in files.items():
        p = pins['packages'][key]
        where = f'Download version {p["version"]} from https://www.nuget.org/packages/{p["name"]}/{p["version"]} ("Download package").'
        if not file.is_file(): stop(f'{file}: no such file. It should be Microsoft\'s package {p["name"]}. {where}')
        with open(file, 'rb') as f:
            if hashlib.file_digest(f, 'sha512').hexdigest() != p['sha512']:
                stop(f'{file} is not {p["name"]} {p["version"]}, or the download is damaged. {where}')
    if (kits / 'done').is_file() and (kits / 'done').read_text() == want: return kits
    shutil.rmtree(kits, ignore_errors=True)
    for key, file in files.items():
        with zipfile.ZipFile(file) as z:
            names = [n for n in z.namelist() if any(n.lower().startswith(p.lower()) for p in UNPACK[key])]
            for p in UNPACK[key]:
                if not any(n.lower().startswith(p.lower()) for n in names): stop(f'{file} has no {p}, which the driver needs')
            z.extractall(kits / key, names)
    if not (kits / 'WDK').is_dir(): stop(f'{work} is on a disk that tells upper and lower case apart; Microsoft\'s headers need one that does not. Give another --work folder')
    (kits / 'done').write_text(want)
    return kits


def fetch(name, src, work):
    """The pinned commit of one of our forks, in work/src; git checks it against its hash."""
    d = work / 'src' / name
    git = ['git', '-c', 'advice.detachedHead=false', '-C', d]
    if not (d / '.git').is_dir(): run('git', 'init', '-q', d)
    if subprocess.run(['git', '-C', d, 'cat-file', '-e', src['commit'] + '^{commit}'], capture_output=True).returncode:
        r = subprocess.run([*git, 'fetch', '-q', '--depth', '1', '--filter=blob:none', src['url'], src['commit']], capture_output=True, text=True)
        if r.returncode: stop(f'cannot fetch {src["url"]} at {src["commit"]}. Is the Mac online?\n{r.stderr.strip()}')
        run(*git, 'config', 'remote.origin.url', src['url'])        # where a checkout of a few folders fetches its files from
        run(*git, 'config', 'remote.origin.promisor', 'true')
    if 'paths' in src: run(*git, 'sparse-checkout', 'set', '--cone', *src['paths'])
    run(*git, 'checkout', '-q', '--force', src['commit'])
    run(*git, 'clean', '-qfdx')
    return d


class Build:
    def __init__(self, pins, kits, src, tmp):
        self.kits, self.src, self.tmp = kits, src, tmp
        self.version = f'100.7.{pins["revision"]}.1' if src else pins['venera']['version']
        self.commits = {n: s['commit'][:10] for n, s in pins['sources'].items()}
        self.cl = tool('llvm', 'clang-cl')
        self.rc, self.dlltool, self.nm = (self.cl.with_name(n) for n in ('llvm-rc', 'llvm-dlltool', 'llvm-nm'))      # one LLVM's
        self.link = tool('lld', 'lld-link')
        self.sys_include = lambda kit, *dirs: [a for d in dirs for a in ('-imsvc', kits / kit / 'c/Include' / KIT / d)]
        # user-mode parts: ours in place of Visual Studio's headers, then Microsoft's C, driver interface and Windows headers
        self.user = ['/nologo', '/O2', '/MD', '/Zl', '/GS-', '/Gy', '/Gw', '/W0', '/Zc:tlsGuards-', *WINDOWS_10, '-DNDEBUG', '-imsvc', HERE / 'include',
                     *self.sys_include('sdk', 'ucrt'), *self.sys_include('wdk', 'um', 'shared'), *self.sys_include('sdk', 'um', 'shared')]
        self.link_flags = ['/nologo', '/Brepro', '/release', '/incremental:no', '/opt:ref', '/opt:icf']
        self.pool = concurrent.futures.ThreadPoolExecutor(os.cpu_count())

    def compile(self, name, arch, sources, flags, cwd):
        """One object for each source; paths inside the objects stay relative to cwd."""
        out = self.tmp / name
        out.mkdir()
        jobs = [self.pool.submit(run, self.cl, f'--target={arch}-pc-windows-msvc', *flags, '-c', f'-Fo{out / (Path(s).stem + ".obj")}', '--', s, cwd=cwd) for s in sources]
        for j in jobs: j.result()
        if len(objects := sorted(out.glob('*.obj'))) != len(sources): stop(f'{name}: two sources have the same name')
        return objects

    def resource(self, name, file, text, subtype):
        """A version resource. Windows starts the display driver only if the version in it is the INF's."""
        rc = self.tmp / f'{name}.rc'
        comma = self.version.replace('.', ',')
        rc.write_text(f'''1 VERSIONINFO FILEVERSION {comma} PRODUCTVERSION {comma} FILEFLAGSMASK 0x3f FILEOS 0x40004 FILETYPE {3 if subtype else 1} FILESUBTYPE {subtype}
{{ BLOCK "StringFileInfo" {{ BLOCK "040904b0" {{ VALUE "FileDescription", "{text}" VALUE "FileVersion", "{self.version}"
VALUE "OriginalFilename", "{file}" VALUE "ProductName", "natemu" VALUE "ProductVersion", "{self.version}" }} }}
BLOCK "VarFileInfo" {{ VALUE "Translation", 0x409, 1200 }} }}\n''')
        run(self.rc, '/nologo', '/no-preprocess', '/fo', rc.with_suffix('.res'), rc)
        return rc.with_suffix('.res')

    def import_libs(self, name, arch, objects):
        """Import libraries for what these objects ask of Windows. 32-bit names carry the size of their arguments, which only the objects know."""
        x86 = arch == 'i686'
        wanted = {}
        for s in run(self.nm, '--undefined-only', '--format=just-symbols', *objects).split():
            s = s.removeprefix('__imp_')
            if x86: s = s.removeprefix('_')
            wanted[s.split('@')[0]] = s
        libs = []
        for line in (HERE / 'imports.txt').read_text().splitlines():
            if line.startswith('#'): continue
            dll, names = line.split(': ')
            if not (names := [wanted[n] for n in names.split() if n in wanted]): continue
            d = self.tmp / f'{name}-{dll}.def'
            d.write_text(f'LIBRARY {dll}.dll\nEXPORTS\n' + '\n'.join(names) + '\n')
            run(self.dlltool, '-m', 'i386' if x86 else 'i386:x86-64', *(['-k'] if x86 else []), '-d', d, '-l', d.with_suffix('.lib'))
            libs.append(d.with_suffix('.lib'))
        return libs

    def kernel_driver(self, out, windows7=False):
        s = self.src['windows7' if windows7 else 'viogpu-wddm']
        top = 'viogpu/' if windows7 else ''
        names = [f'{top}common/{n}.cpp' for n in ('edid', 'viogpu_idr', 'viogpu_pci', 'viogpu_pnp_fixup', 'viogpu_queue', 'baseobj', 'bitops') if not (windows7 and n == 'viogpu_pnp_fixup')]
        names += sorted(str(p.relative_to(s)) for p in (s / top / 'viogpu3d').glob('*.cpp'))
        names += [f'VirtIO/{n}.c' for n in ('VirtIOPCICommon', 'VirtIOPCILegacy', 'VirtIOPCIModern', 'VirtIORing-Packed', 'VirtIORing') if not (windows7 and n == 'VirtIOPCILegacy')]
        name = 'kernel7' if windows7 else 'kernel'
        traces = self.tmp / f'{name}-traces'         # what Microsoft's trace tool would write; the driver logs without it
        traces.mkdir()
        for n in names: (traces / f'{Path(n).stem}.tmh').touch()
        target = ['-DWINVER=0x0601', '-D_WIN32_WINNT=0x0601', '-DNTDDI_VERSION=0x06010000', '-DDXGKDDI_INTERFACE_VERSION=0x2005', '-DVIOGPU_WDDM2=0', '-DDBG=1'] if windows7 else [*WINDOWS_10, '-DNTDDI_VERSION=0x0A000008']
        flags = ['/nologo', '-kernel', '/GS-', '/Gy', '/O2', '/W0', '-Zc:wchar_t-', '-Wno-error=incompatible-function-pointer-types', *target,
                 '-D_WIN64', '-D_AMD64_', '-DAMD64', '-D_KERNEL_MODE', '-DWINNT=1', '-DDEPRECATE_DDK_FUNCTIONS=1', '-DVIOGPU_3D=1',
                 '-DWPP_INIT_TRACING(a,b)=((void)(a),(void)(b))', '-DWPP_CLEANUP(a)=((void)(a))', f'-I{traces}', f'-I{top}common', f'-I{top}shared', '-IVirtIO', f'-I{top}viogpu3d',
                 *self.sys_include('wdk', 'km/crt', 'km', 'shared'), *self.sys_include('sdk', 'shared', 'um')]
        objects = self.compile(name, 'x86_64', [*names, HERE / 'portio.c'], flags, s)
        run(self.link, *self.link_flags, '/driver', f'/subsystem:native,{"6.01" if windows7 else "10.0"}', '/entry:GsDriverEntry', '/nodefaultlib', '/merge:_TEXT=.text', '/merge:_PAGE=PAGE', '/tsaware:no',
            '/section:INIT,erd', '/section:.text,erp', '/section:.rdata,rp', '/section:.data,rwp', '/section:.pdata,rp', f'/out:{out}',
            self.resource(name, 'viogpu3d.sys', 'VirtIO GPU 3D kernel driver, changed for natemu', 4), *objects,
            *(self.kits / 'wdk/c/Lib' / KIT / 'km/x64' / f'{n}.lib' for n in (START_LIBS[windows7], *KERNEL_LIBS)))

    def direct3d_driver(self, arch, out):
        s, n = self.src['mesa'], self.src['mesa'] / 'src/virtio/neptune'
        sources = [p for p in n.glob('*.c') if 'wine' not in p.name] + [*(n / 'neptune-protocol').glob('*.c'), *(n / 'triton').glob('*.c')]
        sources = sorted(str(p.relative_to(s)) for p in sources)
        sources += [f'src/util/{x}.c' for x in ('os_time', 'os_misc', 'u_debug', 'futex', 'hash_table', 'ralloc', 'umd_glue')] + ['src/c11/impl/time.c', 'src/c11/impl/threads_win32.c']
        self.mesa_sources = sources
        flags = [*self.user, '/std:c11', '-DCOBJMACROS', '-DWIDL_EXPLICIT_AGGREGATE_RETURNS', '-DNTDDI_VERSION=0x0A000010', '-DHAVE_STRUCT_TIMESPEC', '-D_USE_MATH_DEFINES',
                 '-DWIN32_LEAN_AND_MEAN', '-D_CRT_SECURE_NO_WARNINGS', '-Dstrdup=_strdup', '-Dstricmp=_stricmp', '-D_interlockedexchange64=_InterlockedExchange64', '-D_interlockedexchangeadd64=_InterlockedExchangeAdd64',
                 '-Isrc/virtio/neptune', '-Isrc/virtio/neptune/triton', '-Isrc', '-Iinclude', '-Isrc/virtio']
        name = 'umd-' + arch
        objects = self.compile(name, arch, sources, flags, s)
        # the interface identifiers that Microsoft's dxguid.lib would hold
        found = set(re.findall(r'^_?IID_(I\w+)', run(self.nm, '--undefined-only', '--format=just-symbols', *objects), re.M))
        ids = self.tmp / f'{name}-ids.cpp'
        ids.write_text('#include <d3d11_4.h>\n#include <d3d12.h>\n#include <dxgi1_6.h>\n' + ''.join(f'extern "C" const GUID IID_{i} = __uuidof({i});\n' for i in sorted(found)))
        objects += self.compile(name + '-extra', arch, [ids, HERE / 'runtime.cpp'], [*self.user, '-DNTDDI_VERSION=0x0A000010'], s)
        # d3d10umddi.h defines the same constants in every file that includes it: the first of each is taken, as in Mesa's own build
        run(self.link, *self.link_flags, '/dll', '/nodefaultlib', '/force:multiple', '/entry:start', f'/def:{n / "triton/neptune_umd.def"}', '/noimplib', f'/out:{out}',
            self.resource(name, 'neptune_umd.dll', 'Neptune Direct3D user-mode driver, changed for natemu', 4), *objects, *self.import_libs(name, arch, objects))

    def windows7_direct3d(self, arch, umd, out, stand_in):
        """Windows 7's pair: the Direct3D driver as built, with the two DLL names it asks for calls that Windows 7 lacks changed to npt7.dll, and that stand-in."""
        d = umd.read_bytes()
        for old in (b'api-ms-win-core-synch-l1-2-0.dll\0', b'GDI32.dll\0'):
            if d.count(old) != 1: stop(f'{umd.name} names {old[:-1].decode()} {d.count(old)} times: change windows7_direct3d() in {Path(__file__).name} with it')
            d = d.replace(old, b'npt7.dll'.ljust(len(old), b'\0'))
        out.write_bytes(d)
        s, name = self.src['windows7'], 'npt7-' + arch
        objects = self.compile(name, arch, ['npt7/npt7.c'], self.user, s)
        run(self.link, *self.link_flags, '/dll', '/nodefaultlib', '/entry:DllMain', f'/def:{s / "npt7/npt7.def"}', '/noimplib', f'/out:{stand_in}',
            self.resource(name, 'npt7.dll', 'Neptune on Windows 7, for natemu', 4), *objects, *self.import_libs(name, arch, objects))

    def venera12(self, arch, out):
        """What Venera's Direct3D 12 driver lacks for Windows 10, in a DLL before it."""
        name = 'venera12-' + arch
        objects = self.compile(name, arch, [HERE / 'venera12.cpp', HERE / 'runtime.cpp'], [*self.user, '-DNTDDI_VERSION=0x0A000010'], HERE)
        exports = self.tmp / f'{name}.def'
        exports.write_text('EXPORTS\nOpenAdapter12\n')
        run(self.link, *self.link_flags, '/dll', '/nodefaultlib', '/entry:start', f'/def:{exports}', '/noimplib', f'/out:{out}',
            self.resource(name, out.name, 'Venera\'s Direct3D 12 driver for Windows 10, by natemu', 4), *objects, *self.import_libs(name, arch, objects))

    def helper(self, folder, out, source='viogpu-wddm', top=''):
        s = self.src[source]
        sources = sorted(str(p.relative_to(s)) for p in (s / top / folder).glob('*.cpp') if p.name != 'pch.cpp') + [f'{top}shared/log.cpp', f'{top}shared/pipe.cpp']
        flags = [*self.user, '/GR-', '-DINITGUID', '-DUNICODE', '-D_UNICODE', '-DNTDDI_VERSION=0x0A000008', '-D__FUNCTIONW__=L__FUNCTION__', '-DPROGRAM', f'-I{top}{folder}', f'-I{top}shared', f'-I{top}common']
        name = f'{folder}-{source}'
        objects = self.compile(name, 'x86_64', [*sources, HERE / 'runtime.cpp'], flags, s)
        run(self.link, *self.link_flags, '/nodefaultlib', '/subsystem:console', '/entry:start', f'/out:{out}',
            self.resource(name, out.name, 'VirtIO GPU window size helper, built for natemu', 0), *objects, *self.import_libs(name, 'x86_64', objects))

    def licenses(self, out):
        """The terms of what is on the disc: the licence texts, and the copyright notices of the Mesa files that were compiled."""
        out.mkdir()
        w, m = self.src['viogpu-wddm'], self.src['mesa']
        for d in ('.', 'VirtIO', 'viogpusc', 'viogpuap'): shutil.copyfile(w / d / 'LICENSE', out / ('viogpu-wddm' + f'-{d}' * (d != '.') + '.txt'))
        for f, to in {'LICENSE.venera': 'venera', 'LICENSE': 'viogpu', 'VirtIO/LICENSE': 'VirtIO', 'viogpu/viogpusc/LICENSE': 'viogpusc', 'viogpu/viogpuap/LICENSE': 'viogpuap'}.items():
            shutil.copyfile(self.src['windows7'] / f, out / f'windows7-{to}.txt')
        for n in ('MIT', 'Apache-2.0', 'BSL-1.0'): shutil.copyfile(m / 'licenses' / n, out / f'mesa-{n}.txt')
        heads = (re.search(r'/\*.*?\*/', (m / s).read_text(errors='replace'), re.S) for s in self.mesa_sources)
        notices = sorted({re.sub(r' \*\n \* Generated by.*', ' */', h[0], flags=re.S) for h in heads if h and re.search('copyright', h[0], re.I)})     # one for all generated files
        (out / 'mesa-notices.txt').write_text('\n\n'.join(notices) + '\n')

    def inf(self, out, date):
        """The fork's template without two things. Its Vulkan driver: Neptune does not use it. And two settings for the whole of Windows,
        TdrDebugMode=1 (never reset a graphics chip that hangs) and EnablePreemption=0: from 2023, before the driver could do either."""
        t = (self.src['viogpu-wddm'] / 'viogpu3d/viogpu3d.inx').read_text().replace('\r', '')
        umd32 = 'neptune_umd_x86.dll'
        for old, new in {
                ';INX_COPYRIGHT_1\n;INX_COPYRIGHT_2\n': ';Copyright (c) 2019-2025 Red Hat Inc.; changed for natemu\n',
                'INX_REVISION_KMD': self.commits['viogpu-wddm'], 'INX_REVISION_UMD': self.commits['mesa'],
                'DriverVer= 09/05/2018, 1.01.01.0002': f'DriverVer = {date:%m/%d/%Y},{self.version}',
                'NT$ARCH$': 'NTamd64.10.0...16299',
                'INX_WOW_SRCDISK': f'{umd32} = 1,,', 'INX_WOW_COPY': f'{umd32},,,0',
                'INX_WOW_UMDNAME': 'HKR,, UserModeDriverNameWow,       %REG_MULTI_SZ%, "<>"' + f',%13%\\{umd32}' * 3,
                'Red Hat VirtIO GPU 3D controller': 'VirtIO GPU 3D (natemu, Neptune)', '"Red Hat, Inc."': '"natemu"'}.items():
            if old not in t: stop(f'viogpu3d.inx of the pinned viogpu-wddm has no {old!r} any more: change inf() in {Path(__file__).name} with it')
            t = t.replace(old, new)
        t = ''.join(l for l in t.splitlines(True) if not re.search(r'INX_|vulkan_virtio|virtio_icd|VulkanDriverName|TdrDebugMode|EnablePreemption', l))
        out.write_bytes(t.replace('\n', '\r\n').encode('ascii'))


    def windows7(self, out, driver, date):
        out.mkdir(parents=True)
        self.kernel_driver(out / 'viogpu3d.sys', windows7=True)
        for arch, x in ('x86_64', ''), ('i686', '_x86'): self.windows7_direct3d(arch, driver / f'neptune_umd{x}.dll', out / f'npt7umd{x}.dll', out / f'npt7{x}.dll')
        self.helper('viogpusc', out / 'vgpusrv.exe', 'windows7', 'viogpu/')
        self.helper('viogpuap', out / 'viogpuap.exe', 'windows7', 'viogpu/')
        t = (HERE / 'windows7/viogpu3d.inf').read_text().replace('INX_VERSION', f'{date:%m/%d/%Y},{self.version}')
        t = t.replace('INX_REVISION_KMD', self.commits['windows7']).replace('INX_REVISION_UMD', self.commits['mesa'])
        (out / 'viogpu3d.inf').write_bytes(t.replace('\n', '\r\n').encode('ascii'))


def check(folder, version):
    """Refuses a package that Windows would install and then not start."""
    if not (m := re.search(rb'DriverVer = [\d/]+,([\d.]+)', (folder / 'viogpu3d.inf').read_bytes())): stop('viogpu3d.inf has no version')
    wide = lambda s: s.encode('utf-16le')
    if m[1].decode() != version or wide('FileVersion') + b'\0' * 2 not in (d := (folder / 'viogpu3d.sys').read_bytes()) or wide(version + '\0') not in d:
        stop(f'viogpu3d.sys and viogpu3d.inf do not both carry version {version}; Windows would leave the device off')


def check_paths(folder, private):
    """Refuses files that name a folder of this Mac."""
    for f in folder.iterdir():
        for p in private:
            if p.encode() in (d := f.read_bytes()) or p.encode('utf-16le') in d: stop(f'{f.name} contains the path {p}')


def venera_package(pin, setup):
    """The driver package inside the installer Venera released: a Windows image (WIM), which Windows unpacks."""
    where = f'Download it from {pin["url"]}'
    if not setup.is_file(): stop(f'{setup}: no such file. It should be Venera\'s installer, version {pin["version"]}. {where}')
    data = setup.read_bytes()
    if hashlib.sha256(data).hexdigest() != pin['sha256']: stop(f'{setup} is not Venera\'s installer, version {pin["version"]}, or the download is damaged. {where}')
    offset, size = pin['package']
    return data[offset:offset + size]


def neptune(b, driver, date):
    b.kernel_driver(driver / 'viogpu3d.sys')
    b.direct3d_driver('x86_64', driver / 'neptune_umd.dll')
    b.direct3d_driver('i686', driver / 'neptune_umd_x86.dll')
    b.helper('viogpusc', driver / 'vgpusrv.exe')
    b.helper('viogpuap', driver / 'viogpuap.exe')
    b.inf(driver / 'viogpu3d.inf', date)
    b.licenses(driver.parent / 'licenses')
    seven = driver.parent / 'windows7/driver'
    b.windows7(seven, driver, date)
    for d in (driver, seven): check(d, b.version)
    return [driver, seven]


def venera(b, driver, date, package):
    (driver / 'venera.wim').write_bytes(package)
    (driver / 'DriverVer.txt').write_text(f'DriverVer = {date:%m/%d/%Y},{b.version}')       # install.ps1 puts it into the INF of the image
    b.venera12('x86_64', driver / 'natemu_d3d12.dll')
    b.venera12('i686', driver / 'natemu_d3d12_32.dll')
    return [driver]


def main():
    if sys.version_info < (3, 11): stop('needs Python 3.11 or newer')
    import tomllib
    a = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    a.add_argument('wdk', type=Path, help='Microsoft.Windows.WDK.x64, the .nupkg file')
    a.add_argument('sdk', type=Path, help='Microsoft.Windows.SDK.CPP, the .nupkg file')
    a.add_argument('out', type=Path, help='the disc image to make')
    a.add_argument('--venera', type=Path, metavar='SETUP.exe', help='make Venera\'s disc, from the installer it released')
    a.add_argument('--work', type=Path, help='a folder kept between builds (default: a new one, removed afterwards)')
    a = a.parse_args()
    pins = tomllib.loads((HERE / 'pins.toml').read_text())
    date = datetime.date.fromisoformat((pins['venera'] if a.venera else pins)['date'])
    if date <= VIRTIO_WIN_DATE: stop(f'the date in pins.toml must be after {VIRTIO_WIN_DATE}, or Windows keeps the display driver of virtio-win\'s disc')
    if not shutil.which('git'): stop('git is missing. Install Apple\'s command line tools with: xcode-select --install')
    os.environ['SOURCE_DATE_EPOCH'] = str(int(datetime.datetime(date.year, date.month, date.day, tzinfo=datetime.timezone.utc).timestamp()))    # clang's __DATE__
    with tempfile.TemporaryDirectory(prefix='windows-driver-') as tmp:
        tmp = Path(tmp).resolve()
        work = (a.work or tmp / 'work').resolve()
        work.mkdir(parents=True, exist_ok=True)
        tool('llvm', 'clang-cl'), tool('lld', 'lld-link')     # before the downloads
        package = a.venera and venera_package(pins['venera'], a.venera)
        kits = unpack(pins, {'wdk': a.wdk, 'sdk': a.sdk}, work)
        b = Build(pins, kits, {} if package else {n: fetch(n, s, work) for n, s in pins['sources'].items()}, tmp)
        driver = tmp / 'disc/driver'
        driver.mkdir(parents=True)
        for d in venera(b, driver, date, package) if package else neptune(b, driver, date): check_paths(d, {str(tmp), str(work), str(HERE), str(Path.home())})
        for f in ('install.cmd', 'install.ps1', *(() if package else ('windows7/install.ps1',))): (tmp / 'disc' / f).write_bytes((HERE / f).read_bytes().replace(b'\n', b'\r\n'))
        run('hdiutil', 'makehybrid', '-quiet', '-iso', '-joliet', '-default-volume-name', 'NATEMU3D', '-o', tmp / 'disc.iso', tmp / 'disc')
        a.out.parent.mkdir(parents=True, exist_ok=True)
        new = a.out.with_name(a.out.name + '.new')
        shutil.copyfile(tmp / 'disc.iso', new)
        os.replace(new, a.out)
    print(f'{a.out}: natemu\'s Windows 3D driver for {"Venera" if package else "Neptune"}, version {b.version}')


if __name__ == '__main__': main()
