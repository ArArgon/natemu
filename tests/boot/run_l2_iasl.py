#!/usr/bin/env python3
"""L2 iasl check: the ACPI tables the loader writes (`crates/host/src/boot/acpi.rs`), judged by ACPICA's `iasl`
(Homebrew `acpica`, 20260408), for N = 1..4 processors: as the driver's defaults build them (`nN`), with the board's
optional platform devices (`nN-devices`: `DEVICES`, the platform-devices plan; the DSDT then lists the pvpanic device
and the 8042's keyboard and mouse, and the FADT has the 8042 bit; the SMBIOS tables, which must leave the ACPI tables as
they are, are in the dump too), and with a PCI bus (`nN-pci`, below).

    python3 tests/boot/run_l2_iasl.py --out DIR --launch LAUNCH [--host HOST] [--iasl IASL]

For each N the driver's load-only dump (`boot-linux --load-only --dump` on the launch with `machine.vcpus` N) is read; the tables are found from
`boot_params.acpi_rsdp_addr` (RSDP -> XSDT -> FADT, MADT; FADT -> FACS, DSDT) and written to DIR/nN/*.dat
(DIR/nN-devices/*.dat, DIR/nN-pci/*.dat). Then:
- `iasl -d` on the XSDT, FADT, FACS, DSDT and MADT: exit 0, no error/warning/remark in its output, and no `/****`
  diagnostic in the disassembly, with exactly one allowed exception (below);
- the DSDT recompiled from iasl's own disassembly with `-oa` (no optimisation) equals ours byte for byte, except the
  checksum (byte 9) and the compiler ID/revision (bytes 28..36);
- iasl's RSDP template (`iasl -T RSDP`) filled with our OEM ID, revision, RSDT/XSDT addresses and length, compiled,
  equals our RSDP byte for byte (iasl computes both checksums).

Then the same for each N with a `[[rng]]` device, `machine.transport` all PCI and `debug.io.pci_testdev` (`nN-pci`): a PCI bus with the entropy device and
the test function, whose `\\_SB.PCI0._CRS` must also equal, byte for byte, the template iasl compiles from its ASL
(the bus number, the CF8H ports, WordIO C000H-FFFFH and the memory window).

The MADT's multiprocessor wakeup structure is the 24-byte version-1 form of ACPI 6.6, with its ResetVector
(docs/restructure/distro-boot-design.md 2.2), which iasl 20260408 knows: the disassembly must show it as the last
subtable (type 10, length 18 hex, mailbox version 0001), with no diagnostic.

Writes DIR/l2-iasl.json; exit 1 on any failure."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import testkit.results as tkr  # noqa: E402
import argparse, json, pathlib, re, shutil, struct, subprocess, sys
from testkit.launchfile import LaunchFile

ROOT = pathlib.Path(__file__).resolve().parents[2]
from raw_root import RAW_ROOT  # noqa: E402
KERNEL = RAW_ROOT / 'kernel-census-20261028-01/dl/linux'
ZERO_PAGE = 0x10000
RNG = [{'id': 'rng0'}]
PCI = {'machine.transport': dict.fromkeys(('disk', 'nic', 'rng', 'console'), 'pci'), 'debug.io.pci_testdev': True}   # (and the [[rng]] device)
# \_SB.PCI0's resources as ACPICA compiles them (ACPI 6.5 6.4.3.5), the I/O window being the test function's, the
# 64-bit window 32-64 GiB (the case's RAM ends below 31 GiB).
PCI0_CRS_ASL = '''DefinitionBlock ("", "DSDT", 2, "NATEMU", "PCI0CRS ", 1) {
    Name (_CRS, ResourceTemplate () {
        WordBusNumber (ResourceProducer, MinFixed, MaxFixed, PosDecode, 0x0000, 0x0000, 0x0000, 0x0000, 0x0001)
        IO (Decode16, 0x0CF8, 0x0CF8, 0x01, 0x08)
        WordIO (ResourceProducer, MinFixed, MaxFixed, PosDecode, EntireRange, 0x0000, 0xC000, 0xFFFF, 0x0000, 0x4000)
        DWordMemory (ResourceProducer, PosDecode, MinFixed, MaxFixed, NonCacheable, ReadWrite, 0x00000000, 0xE0000000,
                     0xEFFFFFFF, 0x00000000, 0x10000000)
        QWordMemory (ResourceProducer, PosDecode, MinFixed, MaxFixed, Cacheable, ReadWrite, 0x0, 0x800000000,
                     0xFFFFFFFFF, 0x0, 0x800000000)
    })
}'''
# The launch keys for the board's optional platform devices (all off by default), for the `nN-devices` dumps.
DEVICES = {'machine.pvpanic': True, 'machine.smbios': True, 'machine.ps2': True}


def build():
    subprocess.run(['cargo', '+1.97.0', 'build', '--offline', '--locked', '--release', '-p', 'natemu-host'], cwd=ROOT, check=True)
    return ROOT / 'target/release/natemu-host'


def tables(dump):
    """{name: bytes} of the table graph in a loader dump (records u64 gpa, u64 length, bytes; zero elsewhere)."""
    recs, o = [], 0
    while o < len(dump):
        a, n = struct.unpack_from('<QQ', dump, o)
        recs.append((a, dump[o + 16:o + 16 + n]))
        o += 16 + n

    def rd(a, n):
        b = bytearray(n)
        for g, d in recs:
            lo, hi = max(a, g), min(a + n, g + len(d))
            if lo < hi:
                b[lo - a:hi - a] = d[lo - g:hi - g]
        return bytes(b)

    def table(a):
        return rd(a, struct.unpack_from('<I', rd(a, 8), 4)[0])
    rsdp_at = struct.unpack_from('<Q', rd(ZERO_PAGE + 0x70, 8))[0]
    out = {'rsdp': rd(rsdp_at, 36)}
    out['xsdt'] = table(struct.unpack_from('<Q', out['rsdp'], 24)[0])
    for k in range(36, len(out['xsdt']), 8):
        t = table(struct.unpack_from('<Q', out['xsdt'], k)[0])
        out[t[:4].decode().lower()] = t
    out['facs'] = rd(struct.unpack_from('<I', out['facp'], 36)[0], 64)
    out['dsdt'] = table(struct.unpack_from('<Q', out['facp'], 140)[0])
    return out


def iasl(cmd, cwd):
    r = subprocess.run(cmd, cwd=cwd, capture_output=True, text=True)
    return r.returncode, r.stdout + r.stderr


def problems_in(log):
    return [line for line in log.splitlines() if re.search(r'\b(Error|Warning|Remark)\b', line) and 'errors' not in line.lower()
            or re.search(r'Compilation complete\. [1-9]|[1-9]\d* Errors?|[1-9]\d* Warnings?', line)]


def check_n(host, tool, work, n, launch, rng=False, kernel=KERNEL, flags=None, pci=False):
    work.mkdir(parents=True, exist_ok=True)
    dump = work / 'loaded.dump'
    lf = LaunchFile.load(launch).set('boot.kernel.image', str(kernel)).set('machine.vcpus', n)
    for k, v in {**(PCI if pci else {}), **(flags or {})}.items(): lf.set(k, v)
    if pci or rng: lf.table['rng'] = RNG
    path = lf.save(work / 'launch.toml')
    subprocess.run([host, '--config', path, 'unused', 'boot-linux', '--load-only', '--dump', dump], capture_output=True,
                   check=True)
    t = tables(dump.read_bytes())
    dump.unlink()
    v = []
    for name in ('xsdt', 'facp', 'facs', 'dsdt', 'apic'):
        (work / f'{name}.dat').write_bytes(t[name])
        rc, log = iasl([tool, '-d', f'{name}.dat'], work)
        dsl = (work / f'{name}.dsl').read_text(errors='replace') if (work / f'{name}.dsl').exists() else ''
        if rc:
            v.append(f'{name}: iasl -d exit {rc}')
        v += [f'{name}: {p}' for p in problems_in(log)]
        diags = [line for line in dsl.splitlines() if line.lstrip().startswith('/****')]
        if name == 'apic':
            # The last subtable is the version-1 wakeup structure (type 10, length 18 hex), which iasl decodes whole.
            a = t['apic']
            last = a[-24:]
            ok_tail = last[0] == 0x10 and last[1] == 24 and last[2:4] == b'\1\0' \
                and re.search(r'Subtable Type : 10 \[Mutiprocessor Wakeup\]\s*\n.*Length : 18\s*\n.*Mailbox Version : 0001', dsl)
            if not ok_tail:
                v.append('apic: the version-1 wakeup structure is not the last subtable as expected')
        v += [f'{name}: {d.strip()}' for d in diags]
    # DSDT round trip: compile iasl's disassembly without optimisation, compare.
    if rng:
        # Some ACPICA builds retain resource templates as raw buffers when disassembling.
        # Independently compile the required symbolic resources and compare the device AML.
        (work / 'virtio.asl').write_text('''DefinitionBlock ("", "DSDT", 2, "NATEMU", "VIRTIO  ", 1) {
            Device (V002) {
                Name (_HID, "LNRO0005")
                Name (_UID, 2)
                Name (_CCA, One)
                Name (_CRS, ResourceTemplate () {
                    Memory32Fixed (ReadWrite, 0xF0002000, 0x1000)
                    Interrupt (ResourceConsumer, Level, ActiveHigh, Exclusive) {18}
                })
            }
        }''')
        rc, log = iasl([tool, '-oa', 'virtio.asl'], work)
        expected = work / 'virtio.aml'
        if rc or not expected.exists() or expected.read_bytes()[36:] not in t['dsdt'][36:]:
            v.append(f'virtio-rng device differs from ACPICA-compiled resources (exit {rc}): {log[-500:]}')
    if pci:
        (work / 'pci0crs.asl').write_text(PCI0_CRS_ASL)
        rc, log = iasl([tool, '-oa', 'pci0crs.asl'], work)
        expected = work / 'pci0crs.aml'
        if rc or not expected.exists():
            v.append(f'PCI0 _CRS template: compile failed (exit {rc}): {log[-500:]}')
        elif b'PCI0' not in t['dsdt'] or expected.read_bytes()[36:] not in t['dsdt'][36:]:
            v.append(f'PCI0 _CRS differs from ACPICA-compiled resources\n iasl {expected.read_bytes()[36:].hex()}')
    rc, log = iasl([tool, '-oa', '-p', 'dsdt-rt', 'dsdt.dsl'], work)
    rt = work / 'dsdt-rt.aml'
    if rc or not rt.exists():
        v.append(f'dsdt: recompile failed (exit {rc}): {log[-400:]}')
    else:
        v += [f'dsdt recompile: {p}' for p in problems_in(log)]
        mask = lambda x: x[:9] + b'\0' + x[10:28] + b'\0' * 8 + x[36:]  # noqa: E731
        if mask(rt.read_bytes()) != mask(t['dsdt']):
            v.append(f'dsdt: recompiled bytes differ\n ours {t["dsdt"][36:].hex()}\n iasl {rt.read_bytes()[36:].hex()}')
    # RSDP from iasl's template with our values.
    r = t['rsdp']
    (work / 'rsdp').mkdir(exist_ok=True)
    iasl([tool, '-T', 'RSDP'], work / 'rsdp')
    asl = (work / 'rsdp/rsdp.asl').read_text()
    for field, value in (('Oem ID', '"%s"' % r[9:15].decode()), ('Revision', '%02X' % r[15]),
                         ('RSDT Address', '%08X' % struct.unpack_from('<I', r, 16)[0]),
                         ('Length', '%08X' % struct.unpack_from('<I', r, 20)[0]),
                         ('XSDT Address', '%016X' % struct.unpack_from('<Q', r, 24)[0])):
        asl, k = re.subn(r'(\] +%s : ).*' % re.escape(field), lambda m: m.group(1) + value, asl)
        if k != 1:
            v.append(f'rsdp template: field {field} not found once')
    (work / 'rsdp/rsdp.asl').write_text(asl)
    rc, log = iasl([tool, 'rsdp.asl'], work / 'rsdp')
    aml = work / 'rsdp/rsdp.aml'
    if rc or not aml.exists():
        v.append(f'rsdp: template compile failed (exit {rc}): {log[-400:]}')
    elif aml.read_bytes() != r:
        v.append(f'rsdp: differs from iasl template\n ours {r.hex()}\n iasl {aml.read_bytes().hex()}')
    return v


def main():
    a = argparse.ArgumentParser()
    a.add_argument('--out', required=True, type=pathlib.Path)
    a.add_argument('--launch', required=True, type=pathlib.Path)
    a.add_argument('--host', type=pathlib.Path)
    a.add_argument('--iasl', default=shutil.which('iasl') or '/opt/homebrew/bin/iasl')
    a.add_argument('--rng', action='store_true', help='include and validate virtio-rng resources')
    a.add_argument('--kernel', type=pathlib.Path, default=KERNEL)
    o = a.parse_args()
    host = o.host or build()
    o.out.mkdir(parents=True, exist_ok=True)
    report = {}
    variants = [('', {}, False), ('-devices', DEVICES, False), ('-pci', [], True)]
    for (suffix, flags, pci), n in [(v, n) for v in variants for n in range(1, 5)]:
        name = f'n{n}{suffix}'
        v = check_n(host, o.iasl, o.out / name, n, o.launch, o.rng and not pci, o.kernel, flags, pci)
        report[name] = v
        print(f'{name}: {"pass" if not v else "FAIL"}')
        for x in v:
            print('  ', x)
    (o.out / 'l2-iasl.json').write_text(json.dumps(report, indent=1))
    tkr.from_entries([   # per-case rows for the framework
        {'name': name, 'outcome': 'fail' if v else 'match', 'diffs': list(map(str, v))} for name, v in report.items()]).write(o.out / 'results.json')
    sys.exit(1 if any(report.values()) else 0)


if __name__ == '__main__':
    testenv.require_framework(__file__)
    main()
