"""The boot family's runner harness for suites whose cases read an input built in the amd64 builder container: the
real-code suites of the boot-time interpreter (kvm-unit-tests and OVMF; docs/restructure/real-code-suites.md).

    [[suite]] harness = "built_inputs.py:Runner"  inputs = ["kvm-unit-tests"]     (names of BUILDERS below)

Exactly testkit's runner harness (testkit/harness/runner.py) plus, per name in the suite's `inputs`, a requirement
prepared before any case starts (built once per machine from the recipe and the pinned downloads, then taken from the
cache; on the x86 builder when the machine has one, as testkit.inputs builds stress-ng) and, at run time, its folder in
the case's environment as NATEMU_INPUT_<NAME> (upper case, '-' as '_'). Each folder holds the built files and
provenance.json: `upstream`, what it is built from (each download's name and pinned sha256, the recipe folder's sha256,
the builder image), which keys the cases' answers, and `built` and `builder`, what came out and where (recorded, never
required: docs/testing.md, "Where amd64 inputs are built").

Loaded by testkit into its own process (testkit.family.harness_for), never run."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import hashlib
import inspect
import json
import os
import shutil

from testkit import artifacts, cache, inputs, paths, resources
from testkit.harness import Requirement, runner

KIND = 'built-input'


def _sha(p: pathlib.Path) -> str:
    return hashlib.sha256(p.read_bytes()).hexdigest()


def build(name: str, recipe: pathlib.Path, sources: dict, outputs: list, out: pathlib.Path, timeout: int, memory: str):
    """recipe/container.sh in the builder container (testkit.inputs._in_container), with each source (download name ->
    file name) in /work; `outputs` and build.log moved to `out`, and provenance.json written there."""
    work = out / 'work'; work.mkdir()
    for res, fname in sources.items(): cache.clone(resources.fetch(res), work / fname)
    inputs._in_container(name, recipe, work, timeout=timeout, memory=memory)
    for f in [*outputs, 'build.log']:
        if not (work / f).is_file(): raise inputs.BuildFailure(name, f'the recipe wrote no {f}')
        os.replace(work / f, out / f)
    (out / 'provenance.json').write_text(json.dumps(provenance(name, recipe, sources, {f: _sha(out / f) for f in outputs}),
                                                    indent=1, sort_keys=True) + '\n')
    shutil.rmtree(work)


def provenance(name: str, recipe: pathlib.Path, sources: dict, built: dict) -> dict:
    return {'name': name,
            'upstream': {'sources': {res: resources.declarations()[res]['sha256'] for res in sorted(sources)},
                         'recipe_sha256': inputs.recipe_sha256(recipe), 'image': artifacts.BENCH_BUILDER},
            'built': built, 'builder': artifacts.build_env_described()}


KUT_SOURCES = {'kvm-unit-tests-src': 'src.tar.gz'}
KUT_OUTPUTS = ['dummy.flat', 'smptest.flat']


def _kut_recipe(out: pathlib.Path, ins: list) -> None:
    build('kvm-unit-tests', ins[0], KUT_SOURCES, KUT_OUTPUTS, out, timeout=1800, memory='4g')


def kvm_unit_tests() -> pathlib.Path:
    """kvm-unit-tests a2891d95's x86/dummy.flat and x86/smptest.flat (tools/boot/kvm-unit-tests), with provenance.json."""
    recipe = paths.repo_root() / 'tools' / 'boot' / 'kvm-unit-tests'
    srcs = [str(resources.fetch(r)) for r in sorted(KUT_SOURCES)]     # paths: keyed by their pins
    return resources.derived('boot-kvm-unit-tests', _kut_recipe,
                             [recipe, artifacts.build_env(), inspect.getsource(build) + inspect.getsource(provenance), *srcs])


OVMF_SOURCES = {'edk2-src': 'edk2.tar.gz', 'edk2-openssl-src': 'openssl.tar.gz', 'edk2-brotli-src': 'brotli.tar.gz',
                'edk2-mipisyst-src': 'mipisyst.tar.gz', 'edk2-mbedtls-src': 'mbedtls.tar.gz', 'edk2-libspdm-src': 'libspdm.tar.gz'}
OVMF_OUTPUTS = ['OVMF.fd', 'OVMF_CODE.fd', 'OVMF_VARS.fd', 'SECFV.Fv.map', 'ResetVector.bin', 'report.txt']


def _ovmf_recipe(out: pathlib.Path, ins: list) -> None:
    build('ovmf', ins[0], OVMF_SOURCES, OVMF_OUTPUTS, out, timeout=5400, memory='8g')


def ovmf() -> pathlib.Path:
    """edk2-stable202608's OvmfPkgX64 (DEBUG, GCC, no SMM, no Secure Boot; tools/boot/ovmf), with provenance.json."""
    recipe = paths.repo_root() / 'tools' / 'boot' / 'ovmf'
    srcs = [str(resources.fetch(r)) for r in sorted(OVMF_SOURCES)]
    return resources.derived('boot-ovmf', _ovmf_recipe,
                             [recipe, artifacts.build_env(), inspect.getsource(build) + inspect.getsource(provenance), *srcs])


OVMF_24MHZ_OUTPUTS = ['OVMF.fd', 'SECFV.Fv.map', 'report.txt']


def _ovmf_24mhz_recipe(out: pathlib.Path, ins: list) -> None:
    """The wrapper (tools/boot/ovmf-24mhz) over the stock folder's script, staged as one recipe folder in `out`."""
    stage = out / 'recipe'; stage.mkdir()
    shutil.copy2(paths.repo_root() / 'tools' / 'boot' / 'ovmf' / 'container.sh', stage / 'stock.sh')
    shutil.copy2(paths.repo_root() / 'tools' / 'boot' / 'ovmf' / 'debs.sha256', stage / 'debs.sha256')
    shutil.copy2(paths.repo_root() / 'tools' / 'boot' / 'ovmf-24mhz' / 'container.sh', stage / 'container.sh')
    build('ovmf-24mhz', stage, OVMF_SOURCES, OVMF_24MHZ_OUTPUTS, out, timeout=5400, memory='8g')
    shutil.rmtree(stage)


def ovmf_24mhz() -> pathlib.Path:
    """The same OVMF with PcdFSBClock=24000000, natemu's 24 MHz APIC crystal (tools/boot/ovmf-24mhz over tools/boot/ovmf),
    with provenance.json (its recipe is the staged wrapper folder, which differs from the stock recipe's)."""
    base = paths.repo_root() / 'tools' / 'boot'
    srcs = [str(resources.fetch(r)) for r in sorted(OVMF_SOURCES)]
    return resources.derived('boot-ovmf-24mhz', _ovmf_24mhz_recipe,
                             [base / 'ovmf', base / 'ovmf-24mhz', artifacts.build_env(),
                              inspect.getsource(build) + inspect.getsource(provenance), *srcs])


def _provenance(out: pathlib.Path, resource: str) -> None:
    (out / 'provenance.json').write_text(json.dumps(
        {'upstream': {'sources': {resource: resources.declarations()[resource]['sha256']}}}, indent=1) + '\n')


def debian_cloud() -> pathlib.Path:
    """The Debian 13 nocloud image's folder (disk.raw: its GPT ESP holds shim and GRUB at \\EFI\\BOOT; vmlinuz, initrd.img),
    the io5 inputs' entry itself (testkit.inputs.io5_inputs): one copy of the image per machine. The cases clone disk.raw and
    never write it."""
    return inputs.io5_inputs()


def _debian_netinst_recipe(out: pathlib.Path, ins: list) -> None:
    cache.clone(pathlib.Path(ins[0]), out / 'netinst.iso')
    _provenance(out, 'debian-netinst-iso')


def debian_netinst() -> pathlib.Path:
    """The Debian 13.7.0 netinst ISO (resource debian-netinst-iso) as netinst.iso: a read-only disk for the cases."""
    return resources.derived('boot-debian-netinst', _debian_netinst_recipe, [str(resources.fetch('debian-netinst-iso'))])


ARM64_IMAGE_SHA512 = ('49603bded47cb52f9d11a19116b2ed23f698c756664f6cd840f93b70ef7444dccb31e2993ebf45d5f1d38be143c9636536e9e6886cb0a57631a293ac688b2351')


def _debian_cloud_arm64_recipe(out: pathlib.Path, ins: list) -> None:
    """disk.raw of the pinned arm64 nocloud tarball (the file's sha512 is the build's SHA512SUMS entry, checked)."""
    import subprocess
    tar = pathlib.Path(ins[0])
    if hashlib.sha512(tar.read_bytes()).hexdigest() != ARM64_IMAGE_SHA512:
        raise inputs.BuildFailure('debian-cloud-arm64', 'the tarball does not match the build\'s SHA512SUMS entry')
    subprocess.run(['tar', '-xf', str(tar), '-C', str(out), 'disk.raw'], check=True)
    _provenance(out, 'debian-cloud-nocloud-arm64')


def debian_cloud_arm64() -> pathlib.Path:
    """The Debian 13 nocloud arm64 image's folder: disk.raw (GPT: p1 root at sector 262144 as the amd64 image, p15 the ESP
    with GRUB at \\EFI\\BOOT\\BOOTAA64.EFI) and provenance.json. The cases clone disk.raw and never write it."""
    return resources.derived('boot-debian-cloud-arm64', _debian_cloud_arm64_recipe,
                             [str(resources.fetch('debian-cloud-nocloud-arm64'))])


# QEMU 11.1.2 (the pinned tarball of the control group, resource qemu-src) with the Arm system emulator and the Hypervisor
# framework accelerator: the arm64 guest of fw-boot-qemu-arm64-hvf runs natively on the Apple Silicon host. The control
# group's own build (artifacts.qemu_system) has only x86_64-softmmu and stays untouched; this entry has its own cache key.
# Its share/qemu holds the release's edk2-aarch64-code.fd (edk2's ArmVirtQemu build, shipped in the tarball's pc-bios).
QEMU_ARM64_TARGETS = ['x86_64-softmmu', 'aarch64-softmmu']     # artifacts._qemu_tree_build checks for qemu-system-x86_64
QEMU_ARM64_CONFIGURE = [('--target-list=' + ','.join(QEMU_ARM64_TARGETS) if a.startswith('--target-list=') else a)
                        for a in artifacts.QEMU_CONFIGURE] + ['--enable-hvf', '--enable-fdt=system']
QEMU_ARM64_DEPS = ['dtc']      # Homebrew's libfdt (the Arm machines need it; the tarball does not ship dtc), beside artifacts.QEMU_BUILD_DEPS


def _qemu_arm64_recipe(out: pathlib.Path, ins: list) -> None:
    import shutil as _sh, subprocess
    brew = _sh.which('brew') or '/opt/homebrew/bin/brew'
    if not os.access(brew, os.X_OK) or subprocess.run([brew, '--prefix', *QEMU_ARM64_DEPS], capture_output=True).returncode:
        raise inputs.BuildFailure('qemu-arm64', 'needs Homebrew\'s ' + ' '.join(QEMU_ARM64_DEPS) + ' (libfdt) beside the QEMU build dependencies: brew install ' + ' '.join(QEMU_ARM64_DEPS))
    prefix = subprocess.run([brew, '--prefix'], capture_output=True, text=True, check=True).stdout.strip()
    # Homebrew's libraries are outside the compiler's default search path: configure's `find_library('fdt')` needs them named
    configure = QEMU_ARM64_CONFIGURE + [f'--extra-cflags=-I{prefix}/include', f'--extra-ldflags=-L{prefix}/lib']
    artifacts._qemu_tree_build('qemu-arm64', 'boot-qemu-arm64', configure, out)
    for f in ('bin/qemu-system-aarch64', 'share/qemu/edk2-aarch64-code.fd'):
        if not (out / f).is_file(): raise inputs.BuildFailure('qemu-arm64', f'make install left no {f}')


def qemu_arm64() -> pathlib.Path:
    """The entry of the Arm-capable QEMU 11.1.2 (above): bin/qemu-system-aarch64, share/qemu/edk2-aarch64-code.fd, build-info.txt."""
    decls = resources.declarations()
    srcs = [str(resources.fetch(r)) for r in ('qemu-src', *artifacts.QEMU_WHEELS)]
    return resources.derived('boot-qemu-arm64', _qemu_arm64_recipe,
                             [' '.join(QEMU_ARM64_CONFIGURE), inspect.getsource(artifacts._qemu_tree_build), *srcs])


def _iso_recipe(resource: str, fname: str):
    def recipe(out: pathlib.Path, ins: list) -> None:
        cache.clone(pathlib.Path(ins[0]), out / fname)
        _provenance(out, resource)
    return recipe


def ubuntu_server() -> pathlib.Path:
    """Ubuntu 26.04.1's live server ISO (resource ubuntu-server-iso) as live-server.iso: a read-only disk for the S5a case."""
    return resources.derived('boot-ubuntu-server', _iso_recipe('ubuntu-server-iso', 'live-server.iso'),
                             [str(resources.fetch('ubuntu-server-iso'))])


def fedora_server() -> pathlib.Path:
    """Fedora 45 Server's DVD ISO (resource fedora-server-iso) as server-dvd.iso: a read-only disk for the S5a case."""
    return resources.derived('boot-fedora-server', _iso_recipe('fedora-server-iso', 'server-dvd.iso'),
                             [str(resources.fetch('fedora-server-iso'))])


BUILDERS = {'kvm-unit-tests': kvm_unit_tests, 'ovmf': ovmf, 'ovmf-24mhz': ovmf_24mhz,
            'debian-cloud': debian_cloud, 'debian-cloud-arm64': debian_cloud_arm64, 'qemu-arm64': qemu_arm64,
            'debian-netinst': debian_netinst, 'ubuntu-server': ubuntu_server, 'fedora-server': fedora_server}


def env_name(name: str) -> str:
    return 'NATEMU_INPUT_' + name.upper().replace('-', '_')


class Runner(runner.Runner):
    def _names(self, suite) -> list:
        names = list(suite.extra.get('inputs', []))
        if bad := [n for n in names if n not in BUILDERS]:
            raise ValueError(f'suite {suite.name}: no builder for inputs {bad} (tests/boot/built_inputs.py BUILDERS)')
        return names

    def requirements(self, fam, suite, variant):
        return super().requirements(fam, suite, variant) + [Requirement(KIND, n) for n in self._names(suite)]

    def resolve(self, req):
        if req.kind == KIND: return [BUILDERS[req.name]()]
        return super().resolve(req)

    def run(self, batch, config):
        for suite in {id(it.suite): it.suite for it in batch}.values():
            for n in self._names(suite): os.environ[env_name(n)] = str(BUILDERS[n]())   # the entry this run prepared
        return super().run(batch, config)
