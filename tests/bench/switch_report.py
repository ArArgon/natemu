"""Measure one syscall or one token hop. See docs/dev/benchmarks.md, Context switches."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402
import bisect
import json
import re
import subprocess

from testkit import guest_boot  # noqa: E402
from testkit import metrics
from perf_log import bucket_names, buckets_between, counts_between, snapc, snaps
import dataclasses
import types
from bench_boot import exit_check, vcpus
from testkit import driver as drivers
from testkit.driver import Driver, Group

ROWS = ('getpid0', 'pipe1', 'thread2', 'process2', 'process4', 'process8', 'process16', 'process64')
EXITS = ('link', 'miss', 'division', 'helper', 'stop', 'irq', 'abort')


def rows(text, pti, cpus):
    if re.findall(r'NATEMU-BENCH-SWITCH pti=(\d+)', text) != [str(int(pti))]:
        raise ValueError('unexpected guest PTI state')
    runs = []
    last = -1
    for suffix in ('', '2'):
        start = f'NATEMU-BENCH-START{suffix} bench=switch jobs={cpus} cpus={cpus}'
        end = f'NATEMU-BENCH-END{suffix} bench=switch jobs={cpus} rc=0 '
        verify = f'NATEMU-BENCH-VERIFY{suffix} ok'
        if (any(text.count(key) != 1 for key in (start, end, verify))
                or f'NATEMU-BENCH-VERIFY{suffix} FAIL' in text
                or not last < text.index(start) < text.index(end) < text.index(verify)):
            raise ValueError(f'incomplete or failed pass {suffix or 1}')
        last = text.index(verify)
        body = text.split(start)[1].split(end)[0]
        found = re.findall(r'NATEMU-BENCH-OUTPUT switch (\w+) (\d+) (\d+) (\d+)', body)
        if tuple(x[0] for x in found) != ROWS:
            raise ValueError('missing or out-of-order switch rows')
        run = {}
        for name, ops, ns, switches in found:
            ops, ns, switches = int(ops), int(ns), int(switches)
            expected = (32768 if pti else 524288) if name == 'getpid0' else (16384 if pti else 65536)
            if ops != expected or not ns or (name.startswith(('process', 'thread')) and not switches):
                raise ValueError(f'invalid {name} loop')
            run[name] = dict(ops=ops, ns=ns, switches=switches, ns_per_op=ns / ops, switches_per_op=switches / ops)
        runs.append(run)
    return runs


def profile(out, runs, cpus):
    perf = out / 'switch.perf'
    names, times, counts = bucket_names(), snaps(perf), snapc(perf)
    marks = re.findall(r'^(\d+)\s+NATEMU-BENCH-SWITCH (begin|end) (\w+)',
                       (out / 'switch.markers.tsv').read_text(), re.M)
    if [(kind, name) for _, kind, name in marks] != [(k, n) for r in runs for n in r for k in ('begin', 'end')]:
        raise ValueError('missing or misordered timing markers')
    if not times or not counts or any(len(v) != cpus * len(names) for _, v in times) or any(
            len(v) != cpus * (4 + len(names)) for _, v in counts):
        raise ValueError('incomplete perf snapshots')
    clocks = [[t for t, _ in stream] for stream in (times, counts)]
    for run in runs:
        for name, row in run.items():
            # The console is polled every 50 ms. Sample inside each 120 ms idle margin.
            t0, t1 = int(marks.pop(0)[0]) + 25000000, int(marks.pop(0)[0]) - 80000000
            if not 40000000 < t1 - t0 - row['ns'] < 230000000:
                raise ValueError(f'{name}: host window disagrees with guest clock')
            for clock in clocks:
                for t in (t0, t1):
                    i = bisect.bisect_right(clock, t) - 1
                    if i < 0 or t - clock[i] > 20000000:
                        raise ValueError(f'{name}: stale snapshot')
            secs = buckets_between(times, t0, t1, names)
            counters, entries = counts_between(counts, t0, t1, len(names))
            hits = dict(zip(names, entries))
            busy = sum(secs.values()) - secs['halted']
            if abs(sum(secs.values()) / cpus - (t1 - t0) / 1e9) > 0.025:
                raise ValueError(f'{name}: incomplete bucket time')
            if busy <= 0 or not hits['guest'] or min(*entries, *counters.values(), *secs.values()) < 0:
                raise ValueError(f'{name}: invalid perf deltas')
            row.update(seconds=secs, busy_s=busy, counts=counters, entries=hits,
                       exits_per_op=sum(hits[k] for k in EXITS) / row['ops'])


def record_metrics(out, runs, settings):
    """One number per loop, the mean of the two passes, as the context switch table of docs/dev/microbenchmarks.md shows it."""
    for name in ROWS:
        us = sum(run[name]['ns_per_op'] for run in runs) / len(runs) / 1000
        metrics.record(out, name, us, 'us', 'lower', settings=settings)


def measure(a, rest):
    """One boot with the options of `a` (`rest`: run.py's further words): its rows checked, a.out/switch.json and the metrics
    written; run.py's exit status when that is not 0."""
    pti = 'pti=on' if a.pti else 'pti=off'
    if a.emu == 'kvm':
        if rest or a.perf_log: raise SystemExit('unexpected reference arguments')
        a.ram, a.cap = 2, 600
        cmd = f'console=ttyS0 earlyprintk=serial nokaslr bench=switch jobs={a.vcpus} {pti}'
        boot, = guest_boot.boots_kvm(a, a.initrd, [cmd], 'switch')
        text = boot.pop('text')
        if boot['exit'] != 0 or boot['capped']: raise SystemExit(str(boot))
    else:
        rc = subprocess.call([sys.executable, 'tools/bench/run.py', '--name', 'switch', '--bench', 'switch',
                              '--out', a.out, '--kernel', a.kernel, '--initrd', a.initrd, '--vcpus', str(a.vcpus),
                              '--emu', a.emu, '--mitigations', 'on', '--append', pti,
                              *(['--perf-log'] if a.perf_log else []), *rest])
        if rc: return rc
        text = (a.out / 'switch.serial').read_text(errors='replace')
        boot = json.loads((a.out / 'bench.jsonl').read_text().splitlines()[-1])
        if boot['rc'] or boot['capped'] or not boot['verified']: raise SystemExit('incomplete boot')
    runs = rows(text, a.pti, a.vcpus)
    if a.perf_log: profile(a.out, runs, a.vcpus)
    record = dict(emu=a.emu, pti=a.pti, vcpus=a.vcpus, profile=a.perf_log, runs=runs, reference=boot.get('reference'))
    (a.out / 'switch.json').write_text(json.dumps(record, indent=1) + '\n')
    # A profiled boot is not a timing; the KVM reference runs on another machine than the one a record names.
    if not a.perf_log and a.emu != 'kvm':
        record_metrics(a.out, runs, {k: boot[k] for k in metrics.GUEST})
    for run in runs:
        print('ns/op', ' '.join(f'{k}={v["ns_per_op"]:.1f}' for k, v in run.items()))


class Switch(Driver):
    @dataclasses.dataclass
    class Params:
        emu: str = 'natemu'             # natemu, qemu-multi, kvm
        pti: bool = False
        perf_log: bool = False
        vcpus: int | None = None

    def groups(self, ctx, case):
        return [Group(case.name)]

    def run(self, ctx, case, group):
        p = case.params
        a = types.SimpleNamespace(out=ctx.out, kernel=ctx.need('debian-kernel'), initrd=ctx.need('bench-image'),
                                  vcpus=int(vcpus(p.vcpus)), emu=p.emu, pti=p.pti, perf_log=p.perf_log)
        rest = []
        if p.emu == 'natemu':
            ctx.need('natemu')
            rest = ['--launch', ctx.launch_file, '--natemu', drivers.natemu().stub]
        if p.emu == 'qemu-multi': rest = ['--qemu', ctx.need('qemu-system') / 'qemu-system-x86_64']
        exit_check(ctx, case.name, measure(a, rest))
