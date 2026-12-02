"""The firmware-boot benchmarks' harness (docs/restructure/ovmf-plan.md, P8): testkit's bench harness plus one placeholder,

    {ovmf}   the framework's `ovmf` input (tests/boot/built_inputs.py: OVMF.fd and the rest, with provenance.json), prepared
             before the run starts like every other input a case names

    {ovmf_24mhz}  the framework's `ovmf-24mhz` input (the same image with PcdFSBClock=24000000, natemu's APIC rate)

so `fw-boot-qemu` and `fw-boot-natemu` boot the same stock OVMF image the boot family's `ovmf` suite builds. A case with
`shared_cores = N` (an attribution case whose numbers are the guest's own account, not the machine's wall clock) claims N
cores instead of the bench harness's exclusive window. The bench harness's
own placeholders ({io5_inputs}: the Debian cloud image's disk.raw, {qemu_system}, {natemu}, ...) work unchanged. Loaded by testkit
into its own process (testkit.family.harness_for), never run."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import importlib.util

from testkit.family import Needs
from testkit.harness import Requirement
from testkit.harness.bench import Bench, _uses

ROOT = pathlib.Path(__file__).resolve().parents[2]


def _built_inputs():
    name = 'testkit_h_bench_fw_boot_built_inputs'
    if name in sys.modules: return sys.modules[name]
    spec = importlib.util.spec_from_file_location(name, ROOT / 'tests' / 'boot' / 'built_inputs.py')
    mod = importlib.util.module_from_spec(spec)
    sys.modules[name] = mod
    spec.loader.exec_module(mod)
    return mod


# The arm64 reference case's inputs (tests/boot/built_inputs.py BUILDERS name -> the placeholders that need it): {qemu_arm64} is the
# Arm-capable QEMU 11.1.2's qemu-system-aarch64, {edk2_aarch64} its bundled edk2 firmware (ArmVirtQemu), {debian_arm64} the arm64
# image's folder (disk.raw).
ARM64 = {'qemu-arm64': ('qemu_arm64', 'edk2_aarch64'), 'debian-cloud-arm64': ('debian_arm64',)}


class FwBoot(Bench):
    def case_needs(self, fam, suite, case, variant=None):
        n = self._spec(suite, case)[2].get('shared_cores')
        return Needs(cores=int(n)) if n else super().case_needs(fam, suite, case, variant)

    def requirements(self, fam, suite, variant):
        reqs = super().requirements(fam, suite, variant)
        for spec in suite.extra.get('cases', {}).values():
            if _uses(spec, 'ovmf'): reqs.append(Requirement(_built_inputs().KIND, 'ovmf'))
            if _uses(spec, 'ovmf_24mhz'): reqs.append(Requirement(_built_inputs().KIND, 'ovmf-24mhz'))
            for name, placeholders in ARM64.items():
                if any(_uses(spec, ph) for ph in placeholders): reqs.append(Requirement(_built_inputs().KIND, name))
        return list(dict.fromkeys(reqs))

    def resolve(self, req):
        if req.kind == _built_inputs().KIND: return [_built_inputs().BUILDERS[req.name]()]
        return super().resolve(req)

    def _values(self, spec, d, *args, **kw):
        vals = super()._values(spec, d, *args, **kw)
        if _uses(spec, 'ovmf'): vals['ovmf'] = _built_inputs().ovmf()
        bi = _built_inputs()
        if _uses(spec, 'qemu_arm64'): vals['qemu_arm64'] = bi.qemu_arm64() / 'bin' / 'qemu-system-aarch64'
        if _uses(spec, 'edk2_aarch64'): vals['edk2_aarch64'] = bi.qemu_arm64() / 'share' / 'qemu' / 'edk2-aarch64-code.fd'
        if _uses(spec, 'debian_arm64'): vals['debian_arm64'] = bi.debian_cloud_arm64()
        if _uses(spec, 'ovmf_24mhz'): vals['ovmf_24mhz'] = bi.ovmf_24mhz()
        return vals
