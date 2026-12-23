#!/usr/bin/env python3
"""What sampling costs (the EL0 sampler's overhead case, docs/dev/el0-sampler.md chunk 0): bench boots
(tools/bench/run.py) of the resident built with its `perf` and `profile` features, sampling off and on (`--sample-us N`),
alternating (off then on in odd rounds, on then off in even ones), each configuration once per round, on this machine.

Driver: run_sampler_cost:SamplerCost (tests/bench/family.toml): parameters sample_us, rounds, configs, no_objects.

Both modes write the timing log (--perf-log), so they differ only in sampling. Per configuration and per run of the boot
(run 1 cold, run 2 warm), it compares the medians over rounds of the wall time (run.py's host-timed START to END) and of
the guest bucket's share of the vCPUs' busy time in that run (the resident's buckets from the timing log's 5 ms snapshots,
between the run's markers). Accepted when every wall time differs by no more than the rounds' spread (the larger of the two
modes' max - min) plus 2% of the off median, and every guest share by no more than 2 points (sampling costs build 1-2 points at any rate, docs/dev/el0-sampler.md chunk 0). Writes DIR/result.json and
DIR/summary.md, and each sampling boot's report (tests/bench/sample_report.py: the measured samples per second)."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import json
import statistics
import subprocess

import perf_log
from sampler_profile import report_one
import dataclasses
import types
from testkit import driver as drivers
from testkit.driver import Check, Driver, Group

ROOT = pathlib.Path(__file__).resolve().parents[2]
WALL_SLACK = 0.02     # of the off median, beyond the rounds' spread
SHARE_POINTS = 2.0


def boot(a, d, bench, vcpus, sample):
    """One run.py boot into folder d: (exit status, its bench.jsonl record or None)."""
    cmd = [sys.executable, str(ROOT / 'tools/bench/run.py'), '--out', str(d), '--name', bench, '--emu', 'natemu', '--vcpus', str(vcpus),
           '--bench', bench, '--kernel', a.kernel, '--initrd', a.initrd, '--launch', a.launch, '--natemu', a.natemu,
           '--perf-log', *(['--sample-us', str(a.sample_us)] if sample else []),
           *(['--sample-no-objects'] if sample and a.no_objects else []),
           *(w for kv in a.natemu_set for w in ('--natemu-set', kv))]
    print(' '.join(cmd), flush=True)
    code = subprocess.run(cmd, cwd=ROOT).returncode
    f = d / 'bench.jsonl'
    rec = json.loads(f.read_text().splitlines()[-1]) if f.exists() and f.read_text().strip() else None
    return code, rec


def guest_shares(d, bench, names):
    """{run1, run2: the guest bucket's share of busy time in that run, in %}, from the timing log and the markers."""
    perf, markers = d / f'{bench}.perf', d / f'{bench}.markers.tsv'
    if not perf.exists() or not markers.exists(): return {}
    snap = perf_log.snaps(perf)
    out = {}
    for n, t0, t1 in perf_log.marker_windows(perf_log.read_markers(markers), 0):
        if n in ('run1', 'run2'):
            b = perf_log.buckets_between(snap, t0, t1, names)
            busy = b and sum(b.values()) - b.get('halted', 0)
            if busy: out[n] = round(100 * b.get('guest', 0) / busy, 2)
    return out


def compare(rows):
    """Per (config, run): wall and guest-share verdicts."""
    out, ok = {}, True
    for cfg in dict.fromkeys(r['config'] for r in rows):
        for run, wall in (('run1', 'wall_s'), ('run2', 'wall2_s')):
            vals = {m: [r[wall] for r in rows if r['config'] == cfg and r['mode'] == m] for m in ('off', 'on')}
            shares = {m: [r['guest_share'].get(run) for r in rows if r['config'] == cfg and r['mode'] == m] for m in ('off', 'on')}
            e = dict(wall_off=vals['off'], wall_on=vals['on'], share_off=shares['off'], share_on=shares['on'])
            if any(v is None for m in vals for v in vals[m]) or not all(vals.values()) or len(vals['off']) != len(vals['on']):
                e.update(accepted=False, why='a wall time is missing')
            elif any(v is None for m in shares for v in shares[m]):
                e.update(accepted=False, why='a guest share is missing')
            else:
                mo, mn = statistics.median(vals['off']), statistics.median(vals['on'])
                spread = max(max(v) - min(v) for v in vals.values())
                bound = spread + WALL_SLACK * mo
                so, sn = statistics.median(shares['off']), statistics.median(shares['on'])
                e.update(wall_median_off=mo, wall_median_on=mn, wall_diff=round(mn - mo, 3), wall_diff_pct=round(100 * (mn - mo) / mo, 2),
                         spread=round(spread, 3), wall_bound=round(bound, 3), share_median_off=so, share_median_on=sn,
                         share_diff=round(sn - so, 2))
                why = [f'wall differs by {abs(mn - mo):.3f} s > {bound:.3f} s (spread + 2%)'] if abs(mn - mo) > bound else []
                why += [f'guest share differs by {abs(sn - so):.2f} points > {SHARE_POINTS}'] if abs(sn - so) > SHARE_POINTS else []
                e.update(accepted=not why, why='; '.join(why))
            ok &= e['accepted']
            out[f'{cfg}/{run}'] = e
    return ok, out


def summary(res):
    lines = [f'# Sampling cost: every {res["sample_us"]} us, {res["rounds"]} rounds, alternating', '',
             '| config/run | wall off (s) | wall on (s) | diff % | spread (s) | bound (s) | guest % off | guest % on | diff (points) | rate on (/s per vCPU) | verdict |',
             '| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |']
    for k, e in res['compare'].items():
        cfg = k.split('/')[0]
        rates = [x for r in res['boots'] if r['config'] == cfg and r['mode'] == 'on' for x in r.get('samples_per_s', [])]
        rate = f'{statistics.median(rates):.0f}' if rates else ''
        lines.append(f'| {k} | {e.get("wall_median_off", "")} | {e.get("wall_median_on", "")} | {e.get("wall_diff_pct", "")} | '
                     f'{e.get("spread", "")} | {e.get("wall_bound", "")} | {e.get("share_median_off", "")} | {e.get("share_median_on", "")} | '
                     f'{e.get("share_diff", "")} | {rate} | {"accepted" if e["accepted"] else "NOT accepted: " + e["why"]} |')
    lines += ['', 'Medians over the rounds; a profile build (perf and profile features) in both modes.', '']
    return '\n'.join(lines)


def measure(a) -> dict:
    """The rounds with the options of `a`; writes a.out/result.json and summary.md and returns the result."""
    out = pathlib.Path(a.out); out.mkdir(parents=True, exist_ok=True)
    configs = parse_configs(a.configs)
    names = perf_log.bucket_names()
    rows, failed, contended = [], [], False
    for k in range(1, a.rounds + 1):
        for bench, vcpus in configs:
            for mode in (('off', 'on') if k % 2 else ('on', 'off')):
                cfg = f'{bench}-{vcpus}'
                d = out / f'{cfg}-{mode}-r{k}'
                code, rec = boot(a, d, bench, vcpus, mode == 'on')
                contended |= code == 3
                if code not in (0, 3) or rec is None or not rec.get('verified'):
                    failed.append(f'{d.name}: exit {code}')
                row = dict(config=cfg, mode=mode, round=k, exit=code, wall_s=rec and rec.get('wall_s'), wall2_s=rec and rec.get('wall2_s'),
                           guest_share=guest_shares(d, bench, names))
                if mode == 'on':
                    problems = report_one(d / bench, d / f'{bench}.markers.tsv', d / f'{bench}.perf')
                    if problems: failed += [f'{d.name}: {p}' for p in problems]
                    rep = d / f'{bench}.report.json'
                    if rep.exists():
                        row['samples_per_s'] = list(json.loads(rep.read_text())['phases'][0]['samples_per_s'].values())
                rows.append(row)
                print(json.dumps(row), flush=True)
    ok, cmp = compare(rows)
    res = dict(sample_us=a.sample_us, rounds=a.rounds, configs=a.configs, boots=rows, compare=cmp, failed=failed,
               contended=contended, accepted=ok and not failed)
    (out / 'result.json').write_text(json.dumps(res, indent=1) + '\n')
    (out / 'summary.md').write_text(summary(res))
    print(summary(res))
    for f in failed: print('failed:', f)
    return res


def parse_configs(text):
    return [(c.split(':')[0], int(c.split(':')[1])) for c in text.split(',')]


class SamplerCost(Driver):
    @dataclasses.dataclass
    class Params:
        sample_us: int = 250
        rounds: int = 3
        configs: str = 'build:1,hackbench:1,build:4'
        no_objects: bool = False        # sampling runs write no NAME.objects (what writing it costs)

    def groups(self, ctx, case):
        names = [f'{b}-{v}/{run}' for b, v in parse_configs(case.params.configs) for run in ('run1', 'run2')]
        return [Group(case.name, checks=('boots', *names))]

    def run(self, ctx, case, group):
        ctx.need('natemu')
        p = case.params
        a = types.SimpleNamespace(out=str(ctx.out), kernel=str(ctx.need('debian-kernel')), initrd=str(ctx.need('bench-image')),
                                  launch=str(ctx.launch_file), natemu=str(drivers.natemu().stub), sample_us=p.sample_us,
                                  rounds=p.rounds, configs=p.configs, natemu_set=[], no_objects=p.no_objects)
        res = measure(a)
        bad = res['failed'] + (['contended: another VM ran during a boot'] if res['contended'] else [])
        ctx.check(Check('boots', 'fail' if bad else 'match', bad))
        for name in group.checks[1:]:
            e = res['compare'].get(name)
            why = ['not compared'] if e is None else [] if e['accepted'] else [e['why']]
            ctx.check(Check(name, 'fail' if why else 'match', why))
