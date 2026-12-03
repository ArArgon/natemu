#!/usr/bin/env python3
"""L2 checks: the ACPI tables the loader writes (boot-features plan L2), judged by `tools/models/acpi_model.py`.

    python3 tests/boot/run_l2.py --out DIR --launch LAUNCH [--host HOST] [--kernel BZIMAGE] [--dumps DIR]

For N = 1..4 runs `natemu-host --config LAUNCH unused boot-linux --load-only --dump` (the launch: the kernel image and
`machine.ram` 0x8000000, set by family.toml, and `machine.vcpus` N), checks
the dump (table validity, AML decode, MADT/CPUID/mailbox/e820/device agreement) and writes DIR/l2.json plus the DSDT
listing DIR/dsdt-nN.dsl; then again with `machine.mailbox = false` (`nN-no-mailbox`: the MADT without the wakeup structure, M2
Part 2), again with the board's optional platform devices (`nN-devices`: `DEVICES`, the platform-devices plan; the
DSDT then lists the pvpanic device and the 8042's keyboard and mouse, and the FADT has the 8042 bit; the SMBIOS tables,
which must leave the ACPI tables as they are, are in the dump too), and with a `[[rng]]` device, `machine.transport` all PCI and `debug.io.pci_testdev`
(`nN-pci`: a PCI bus with the entropy device at 00:03.0 and the test function at 00:01.0-1, so `\\_SB.PCI0` with its
`_PRT` entry and the I/O window in its `_CRS`). `--dumps DIR` judges existing nN.dump (and nN-no-mailbox.dump,
nN-devices.dump, nN-pci.dump) files instead of running the driver.
Prints one pass/fail line per N; exit status 1 on any failure."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import testkit.results as tkr  # noqa: E402
import argparse, json, pathlib, subprocess, sys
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


def main():
    a = argparse.ArgumentParser()
    a.add_argument('--out', required=True, type=pathlib.Path)
    a.add_argument('--launch', required=True, type=pathlib.Path)
    a.add_argument('--host', type=pathlib.Path)
    a.add_argument('--kernel', type=pathlib.Path, default=RAW / 'linux')
    a.add_argument('--dumps', type=pathlib.Path)
    o = a.parse_args()
    o.out.mkdir(parents=True, exist_ok=True)
    if not o.dumps and not o.host:
        subprocess.run(['cargo', '+1.97.0', 'build', '--offline', '--locked', '--release', '-p', 'natemu-host'],
                       cwd=ROOT, check=True)
    host = o.host or ROOT / 'target/release/natemu-host'
    report, fail = {}, False
    for (suffix, flags, expect), n in [(v, n) for v in VARIANTS for n in range(1, 5)]:
        name = f'n{n}{suffix}'
        if o.dumps:
            dump = o.dumps / f'{name}.dump'
            r = None
        else:
            dump = o.out / f'{name}.dump'
            lf = LaunchFile.load(o.launch).set('boot.kernel.image', str(o.kernel)).set('machine.vcpus', n)
            for k, v in flags.items():
                if k == 'rng': lf.table['rng'] = v
                else: lf.set(k, v)
            launch = lf.save(o.out / f'{name}.launch.toml')
            r = subprocess.run([host, '--config', launch, 'unused', 'boot-linux', '--load-only', '--dump', dump],
                               capture_output=True, text=True, timeout=300)
        if r is not None and r.returncode:
            res = dict(violations=[f'DRIVER: exit {r.returncode}: {r.stderr.strip()[-400:]}'], not_fixed=[], info={})
        else:
            res = acpi_model.check(dump.read_bytes(), n, **expect)
            (o.out / f'dsdt-{name}.dsl').write_text(res.pop('listing') + '\n')
        if not o.dumps:
            dump.unlink(missing_ok=True)
        report[name] = res
        bad = res['violations']
        fail |= bool(bad)
        flags = sum(x['judgement'].startswith('FLAG') for x in res['not_fixed'])
        print(f'{name}: {"FAIL" if bad else "pass"} ({len(bad)} violations, {flags} flagged unfixed values)')
        for v in bad:
            print('  ', v)
    (o.out / 'l2.json').write_text(json.dumps(report, indent=1, default=str))
    tkr.from_entries([   # per-case rows for the framework
        {'name': k, 'outcome': 'fail' if r['violations'] else 'match', 'diffs': list(map(str, r['violations']))}
        for k, r in report.items()]).write(o.out / 'results.json')
    sys.exit(1 if fail else 0)


if __name__ == '__main__':
    testenv.require_framework(__file__)
    main()
