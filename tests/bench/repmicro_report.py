#!/usr/bin/env python3
"""REP MOVS copies in the guest (docs/restructure/bulk-rep-plan.md section 8, the bulk REP plan's kill-test; bench case
guest-repmicro).

Driver: repmicro_report:Repmicro (tests/bench/family.toml). It boots the bench image's repmicro programs (tools/bench/run.py --bench repmicro, 1 vCPU: the 64-bit build's rows,
then the -m32 build's, twice in the boot), then reports. `report` reads DIR/repmicro.serial (the programs'
NATEMU-REPMICRO lines: per row ns per copy, the median, least and most of three rounds of about 50 ms) and
DIR/bench.jsonl (run.py's record: the image's check of every row's destination checksum against a byte-by-byte copy's,
pinned at build time), and writes DIR/repmicro.report.json. The judge: both runs verified and every row in both, with
the checksum of the pinned set. A row's value is run 2's median (run 1 translates the code first)."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import json, re, subprocess
import dataclasses, types
from bench_boot import exit_check
from testkit import driver as drivers
from testkit.driver import Check, Driver, Group

ROOT = pathlib.Path(__file__).resolve().parents[2]
NAME = 'repmicro'
LINE = re.compile(r'NATEMU-REPMICRO run=(\d+) bits=(\d+) row=(\S+) bytes=(\d+) iters=(\d+) ns_med=([\d.]+) ns_min=([\d.]+) '
                  r'ns_max=([\d.]+) sum=([0-9a-f]+)')
HOT = ('movsb-16', 'movsb-64', 'movsb-128', 'movsb-512', 'movsb-4096', 'movsb-65536',
       'movsq-64', 'movsq-100', 'movsq-128', 'movsq-512', 'movsq-4096')
ROWS64 = HOT + ('movsb-1', 'movsb-3', 'movsb-7', 'movsb-15', 'movsq-8', 'movsq-4096-src4', 'movsb-4096-overlap8',
                'movsq-4096-src808')
ROWS32 = ('movsd-4', 'movsd-8', 'movsd-12', 'movsd-4096', 'movsd-4096-off4')
KILL = {'movsb-4096': 4.0, 'movsq-4096': 1.2}       # the least speedup that keeps the change


def parse_serial(text: str) -> dict:
    """{run: {row: {...}}} from the programs' lines."""
    runs = {}
    for line in text.replace('\r', '').splitlines():
        m = LINE.search(line)
        if not m: continue
        run, bits, row, nbytes, iters, med, lo, hi, s = m.groups()
        runs.setdefault(int(run), {})[row] = dict(bits=int(bits), bytes=int(nbytes), iters=int(iters), ns_med=float(med),
                                                  ns_min=float(lo), ns_max=float(hi), sum=s)
    return runs


def report(d: pathlib.Path) -> int:
    serial = d / f'{NAME}.serial'
    runs = parse_serial(serial.read_text(errors='replace')) if serial.exists() else {}
    jl = d / 'bench.jsonl'
    record = json.loads([l for l in jl.read_text().splitlines() if l.strip()][-1]) if jl.exists() else None
    problems = []
    if record is None: problems.append('no run.py record (bench.jsonl)')
    elif not record.get('verified'):
        problems.append('run.py: not verified (the image checks every row\'s checksum against a byte-by-byte copy\'s)')
    for run in (1, 2):
        missing = [r for r in ROWS64 + ROWS32 if r not in runs.get(run, {})]
        if missing: problems.append(f'run {run}: rows missing: {", ".join(missing)}')
    sums = {r: {runs[k][r]['sum'] for k in runs if r in runs[k]} for r in ROWS64 + ROWS32}
    for r, s in sums.items():
        if len(s) > 1: problems.append(f'{r}: checksums differ between runs {sorted(s)}')
    rows = {r: runs.get(2, {}).get(r, {}).get('ns_med') for r in ROWS64 + ROWS32}
    out = dict(case='guest-repmicro', rows=rows, runs=runs, problems=problems, verified=bool(record and record.get('verified')))
    (d / f'{NAME}.report.json').write_text(json.dumps(out, indent=1) + '\n')
    for r in ROWS64 + ROWS32: print(f'{r:24} {rows[r] if rows[r] is not None else "-":>12} ns')
    print('\n'.join(f'PROBLEM: {p}' for p in problems) or 'judge: ok', f'\nreport: {d / (NAME + ".report.json")}')
    return 1 if problems else 0


def boot_and_report(a) -> int:
    """run.py's boot with the options of `a`, then the report and its judge."""
    cmd = [sys.executable, str(ROOT / 'tools/bench/run.py'), '--out', a.out, '--name', NAME, '--emu', 'natemu', '--vcpus', '1',
           '--bench', 'repmicro', '--kernel', a.kernel, '--initrd', a.initrd, '--launch', a.launch, '--natemu', a.natemu,
           '--cap', a.cap, *(['--append', a.append] if a.append else []),
           *(w for kv in a.natemu_set for w in ('--natemu-set', kv))]
    print(' '.join(cmd), flush=True)
    rc = subprocess.run(cmd).returncode
    if rc not in (0, 1): return rc                # 3: contended
    return report(pathlib.Path(a.out)) or rc


class Repmicro(Driver):
    @dataclasses.dataclass
    class Params:
        cap: int = 900
        append: str = ''                # more kernel command-line words (passed to run.py)

    def groups(self, ctx, case):
        return [Group(case.name)]

    def run(self, ctx, case, group):
        ctx.need('natemu')
        a = types.SimpleNamespace(out=str(ctx.out), kernel=str(ctx.need('debian-kernel')), initrd=str(ctx.need('bench-image')),
                                  launch=str(ctx.launch_file), natemu=str(drivers.natemu().stub), cap=str(case.params.cap),
                                  append=case.params.append, natemu_set=[])
        rc = boot_and_report(a)
        f = ctx.out / f'{NAME}.report.json'
        problems = json.loads(f.read_text())['problems'] if f.exists() else []
        if problems: ctx.check(Check(case.name, 'fail', problems))
        else: exit_check(ctx, case.name, rc)
