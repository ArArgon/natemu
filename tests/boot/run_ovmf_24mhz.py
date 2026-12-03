#!/usr/bin/env python3
"""The OVMF build with PcdFSBClock=24000000 (NATEMU_INPUT_OVMF_24MHZ, tests/boot/built_inputs.py:ovmf_24mhz) against the
stock one (NATEMU_INPUT_OVMF): the `--pcd` override of the DSC's fixed-at-build value took (U1 of docs/restructure/
ovmf-plan.md).

    tests/boot/run_ovmf_24mhz.py --out DIR

Pass: both are built from the same pinned sources (their recipes differ: the wrapper over the stock script); the PCD
report of each (report.txt) gives PcdFSBClock as 1000000000 (stock) and 24000000 (new), and the new build's generated
AutoGen.h files (recorded in its build.log) define it as 24000000; both images are 4 MiB and the new one differs from the stock one; both SECFV maps name SecMain. Writes
DIR/results.json."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import testkit.results as tkr  # noqa: E402
import argparse, json, os, re


def report_values(text: str) -> set:
    """The values the PCD report (report.txt, `-Y PCD`) gives PcdFSBClock: `*B PcdFSBClock : FIXED (UINT32) = 0x16E3600 (24000000)`."""
    return {int(m.group(1)) for m in re.finditer(r'PcdFSBClock\s*:\s*FIXED\s*\(UINT32\)\s*=\s*0x[0-9A-Fa-f]+ \((\d+)\)', text)}


def autogen_values(log: str) -> set:
    """The values the generated AutoGen.h files give it (the 24mhz recipe's build.log: `_PCD_VALUE_PcdFSBClock 24000000U`)."""
    part = log.split('PcdFSBClock in the generated AutoGen.h files:', 1)[-1].split('PcdFSBClock in report.txt:')[0]
    return {int(m.group(1)) for m in re.finditer(r'_PCD_VALUE_PcdFSBClock\s+(\d+)', part)}


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('--out', type=__import__('pathlib').Path, required=True)
    a = ap.parse_args()
    import pathlib
    a.out.mkdir(parents=True, exist_ok=True)
    stock, new = (pathlib.Path(os.environ[v]) for v in ('NATEMU_INPUT_OVMF', 'NATEMU_INPUT_OVMF_24MHZ'))
    diffs = []
    ps, pn = (json.loads((d / 'provenance.json').read_text()) for d in (stock, new))
    if pn['upstream']['sources'] != ps['upstream']['sources']: diffs.append('the two inputs are built from different sources')
    if pn['upstream']['recipe_sha256'] == ps['upstream']['recipe_sha256']: diffs.append('the two inputs have the same recipe')
    for label, d, want in (('stock', stock, {1000000000}), ('24mhz', new, {24000000})):
        got = report_values((d / 'report.txt').read_text(errors='replace'))
        print(f'{label}: PcdFSBClock in the PCD report = {sorted(got)}', flush=True)
        if got != want: diffs.append(f'{label}: PcdFSBClock is {sorted(got)} in the PCD report, want {sorted(want)}')
        if label == '24mhz':
            got = autogen_values((d / 'build.log').read_text(errors='replace'))
            print(f'{label}: PcdFSBClock in AutoGen.h = {sorted(got)}', flush=True)
            if got != want: diffs.append(f'{label}: PcdFSBClock is {sorted(got)} in the generated AutoGen.h files, want {sorted(want)}')
        img = (d / 'OVMF.fd').read_bytes()
        if len(img) != 4 << 20: diffs.append(f'{label}: OVMF.fd is {len(img)} bytes, want 4 MiB')
        if not re.search(r'^\S*SecMain\b|SecMain', (d / 'SECFV.Fv.map').read_text(errors='replace')): diffs.append(f'{label}: no SecMain in SECFV.Fv.map')
    if (stock / 'OVMF.fd').read_bytes() == (new / 'OVMF.fd').read_bytes(): diffs.append('the two images are identical')
    print('pass' if not diffs else 'FAIL ' + '; '.join(diffs), flush=True)
    tkr.from_entries([{'name': 'pcd-override', 'outcome': 'fail' if diffs else 'match', 'diffs': diffs}]).write(a.out / 'results.json')
    return 1 if diffs else 0


if __name__ == '__main__':
    testenv.require_framework(__file__)
    sys.exit(main())
