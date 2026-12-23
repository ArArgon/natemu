#!/usr/bin/env python3
"""L2 checks: the ACPI tables the loader writes (boot-features plan L2), judged by `tools/models/acpi_model.py`.

For N = 1..4 runs `natemu-host --config LAUNCH unused boot-linux --load-only --dump` (the launch: the kernel image and
`machine.ram` 0x8000000, set by family.toml, and `machine.vcpus` N), checks
the dump (table validity, AML decode, MADT/CPUID/mailbox/e820/device agreement) and writes l2.json plus the DSDT
listing dsdt-nN.dsl; then again with `machine.mailbox = false` (`nN-no-mailbox`: the MADT without the wakeup structure, M2
Part 2), again with the board's optional platform devices (`nN-devices`: `DEVICES`, the platform-devices plan; the
DSDT then lists the pvpanic device and the 8042's keyboard and mouse, and the FADT has the 8042 bit; the SMBIOS tables,
which must leave the ACPI tables as they are, are in the dump too), and with a `[[rng]]` device, `machine.transport` all PCI and `debug.io.pci_testdev`
(`nN-pci`: a PCI bus with the entropy device at 00:03.0 and the test function at 00:01.0-1, so `\\_SB.PCI0` with its
`_PRT` entry and the I/O window in its `_CRS`). Prints one pass/fail line per N."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
from testkit import program_harness  # noqa: E402
import json, pathlib, sys
from testkit.driver import Check, Driver, Group, build
from testkit.launchfile import LaunchFile

ROOT = pathlib.Path(__file__).resolve().parents[2]
from raw_root import RAW_ROOT  # noqa: E402
sys.path.insert(0, str(ROOT / 'tools'))
from models import acpi_model  # noqa: E402

RAW = RAW_ROOT / 'kernel-census-20261028-01/dl'
# The launch keys for the board's optional platform devices (all off by default), for the `nN-devices` dumps.
DEVICES = {'machine.pvpanic': True, 'machine.smbios': True, 'machine.ps2': True}
# The PCI dumps: the entropy device on PCI (slot 3, INTx line 18) and the test function at the lowest free slot (1).
PCI = {'rng': [{'id': 'rng0'}], 'machine.transport': dict.fromkeys(('disk', 'nic', 'rng', 'console'), 'pci'), 'debug.io.pci_testdev': True}
PCI_EXPECT = dict(io_window=True, prt=[(3, 18)])
# Each dump: its name's suffix, the launch keys it sets (`rng`: the [[rng]] table), and what the model expects.
VARIANTS = [('', {}, dict()),
            ('-no-mailbox', {'machine.mailbox': False}, dict(mailbox=False)),
            ('-devices', DEVICES, dict(pvpanic=True, ps2=True)),
            ('-pci', PCI, dict(pci=PCI_EXPECT))]


def one(host, launch_file, kernel, out, suffix, flags, expect, n):
    """One dump and its judgement."""
    name = f'n{n}{suffix}'
    dump = out / f'{name}.dump'
    lf = LaunchFile.load(launch_file).set('boot.kernel.image', str(kernel)).set('machine.vcpus', n)
    for k, v in flags.items():
        if k == 'rng': lf.table['rng'] = v
        else: lf.set(k, v)
    launch = lf.save(out / f'{name}.launch.toml')
    r = program_harness.boot_linux(host, 'unused', launch, ['--load-only', '--dump', dump], 300)
    if r is not None and r.returncode:
        res = dict(violations=[f'DRIVER: exit {r.returncode}: {r.stderr.strip()[-400:]}'], not_fixed=[], info={})
    else:
        res = acpi_model.check(dump.read_bytes(), n, **expect)
        (out / f'dsdt-{name}.dsl').write_text(res.pop('listing') + '\n')
    dump.unlink(missing_ok=True)
    bad = res['violations']
    flags = sum(x['judgement'].startswith('FLAG') for x in res['not_fixed'])
    print(f'{name}: {"FAIL" if bad else "pass"} ({len(bad)} violations, {flags} flagged unfixed values)')
    for v in bad:
        print('  ', v)
    return res


class L2(Driver):
    def groups(self, ctx, case):
        for n, suffix in [(n, v[0]) for v in VARIANTS for n in range(1, 5)]:
            yield Group(f'n{n}{suffix}', data=(suffix, n))

    def run(self, ctx, case, group):
        suffix, n = group.data
        flags, expect = next(v[1:] for v in VARIANTS if v[0] == suffix)
        res = one(build('natemu')[0], ctx.launch_file, RAW / 'linux', ctx.out, suffix, flags, expect, n)
        (ctx.out / 'l2.json').write_text(json.dumps({group.name: res}, indent=1, default=str))
        ctx.check(Check(group.name, 'fail' if res['violations'] else 'match', list(map(str, res['violations']))))
