#!/usr/bin/env python3
"""web-tooling-profile (debug tier): the V8 team's Web Tooling Benchmark on Node.js under natemu with the profiling
resident, reporting where the time goes (docs/dev/testing.md, "The debug tier").

    tests/bench/run_web_tooling.py run --emu natemu --kernel BZIMAGE --inputs WEB_TOOLING_INPUTS --out DIR
        --launch LAUNCH --natemu NATEMU [--perf-log] [--sample-us N] [--vcpus 4] [--ram 4] [--cap 1500]
        [--natemu-set KEY=VALUE ...] [--runs N] [--mitigations off|on]

The guest is the Debian 6.12.107 kernel the other guest benchmarks boot and an initramfs: the input web-tooling-inputs
(tools/bench/web-tooling: Debian 13's Node.js 20 and the benchmark v0.5.3's bundle /wtb/cli.js) with this script's init
(GUEST) and a preload that prints Node's peak RSS appended (tests/bench/guest_userland.py). The init runs `node
/wtb/cli.js`: all 18 tools (acorn to uglify-js), each for the benchmark's own number of runs, then the geometric mean,
in about 7.5 minutes on natemu. The bundle is built for the browser, so the CLI's `--only` does nothing (its
process.argv is empty): every boot runs every tool.

natemu: 4 vCPUs, 4 GiB, its translation cache off; with --perf-log (the case passes it, with the `perf` resident named in the
launch) its timing log is OUT/web-tooling.perf. One boot. OUT/result.json holds each tool's runs/s and the geometric
mean as the benchmark prints them, Node's peak RSS and, from the timing log, guest_userland.perf_summary(): the resident's
buckets as shares of the vCPUs' busy time, host.translate and the state and K1 counters (shadow resets, evictions, page
faults, CR3 loads, INVLPGs). OUT/report.md says the same as text. A profile, not a timing: the runs/s are those of a
`perf` build and never go on the benchmarks page.

--sample-us N (web-tooling-sample, the `perf` and `profile` resident named in the launch; implies --perf-log): natemu's EL0
sampler every N us into OUT/NAME.samples and OUT/NAME.objects, the console's WTB-BEGIN, WTB-END and WTB-KTEXT lines
stamped on arrival in OUT/NAME.markers.tsv (as NATEMU-BENCH-START, -END, -KTEXT: the report's boot, run1 and after phases
and the kernel's _text), and the userland's ELF files as OUT/userland.cpio, for tests/bench/sample_report.py, which the
case runs around this script (its --image).
--runs N (web-tooling-rerun; implies --perf-log): the benchmark N times in ONE Node process, as clicking the browser
page's start button again does: the init patches the bundle's last line (`suite.run();`) so the suite runs again when
it completes (RERUN_SED), and each run prints `RUN-BEGIN n` first. The runner stamps those lines on arrival
(OUT/NAME.runs.tsv) and splits the timing log's 5 ms `snap` and `snapc` lines at them: per run its wall seconds, each
tool's runs/s and the geometric mean, the resident's buckets and their entries, CR3 loads, flushes, INVLPGs and page
faults (result.json `runs`, and the report). A boot that hits the cap still reports the runs it has. --mitigations on:
the guest kernel's speculation mitigations at their defaults (a desktop's; with --natemu-set
engine.speculation_barriers=true the owner's desktop configuration, as speedometer-desktop-profile).
Exit 0 when every tool ran and the timing log (if asked for) has its vCPU lines; 3 when another VM ran during the
boot (contended); 1 otherwise."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import argparse
import re
import signal
import stat
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import guest_userland as gu
from testkit import guest_userland as tgu
from io_common import digest, write_json
# The 18 tools of v0.5.3, in the order the benchmark runs them.
TOOLS = ['acorn', 'babel', 'babel-minify', 'babylon', 'buble', 'chai', 'coffeescript', 'espree', 'esprima', 'jshint',
         'lebab', 'postcss', 'prepack', 'prettier', 'source-map', 'terser', 'typescript', 'uglify-js']
INIT = 'wtb-init'



def cmdline(mitigations: str = 'off') -> str:
    return f'console=ttyS0 {"mitigations=off " if mitigations == "off" else ""}nokaslr rdinit=/{INIT}'


GUEST = r'''#!/bin/sh
# wtb-init: the Web Tooling Benchmark on Node.js, then power off. Markers "WTB..." on the console.
B=/bin/busybox
$B mount -t proc proc /proc; $B mount -t sysfs sys /sys; $B mount -t devtmpfs dev /dev; $B mount -t tmpfs tmp /tmp
export HOME=/root PATH=/usr/sbin:/usr/bin:/sbin:/bin
echo "WTB-KTEXT $($B grep ' _text$' /proc/kallsyms | $B cut -d' ' -f1)"
echo "WTB-BEGIN cpus=$(nproc) node=$(node --version) $(grep MemTotal /proc/meminfo | tr -s ' ')"
CLI=/wtb/cli.js
if [ -f /wtb/rerun.sed ]; then $B sed -f /wtb/rerun.sed $CLI > /tmp/cli.js; CLI=/tmp/cli.js; fi
{ node -r /wtb/rss.js $CLI; echo "rc=$?"; } 2>&1 | $B sed 's/^/WTB /'
echo "WTB-END uptime=$(cut -d' ' -f1 /proc/uptime)"
$B sync; $B poweroff -f
'''
# The console lines a sampled boot's markers stamp (guest_userland.Stamper): the report's phases and the kernel's _text.
MARKS = [(r'^WTB-KTEXT ([0-9a-f]+)', r'NATEMU-BENCH-KTEXT \1'), (r'^WTB-BEGIN ', 'NATEMU-BENCH-START'), (r'^WTB-END ', 'NATEMU-BENCH-END')]
RSS = b'// Preloaded with node -r: the peak resident set at exit.\nprocess.on("exit", () => console.log(`WTB-MAXRSS ${Math.round(process.resourceUsage().maxRSS / 1024)} MiB`));\n'


# --runs N: the bundle's last statement, `suite.run();` on a line of its own, becomes N runs of the same suite object.
RERUN_SED = ('s|^suite\\.run();$|let wtbRun = 1; suite.on("complete", () => { if (wtbRun < %d) setTimeout(() => '
             '{ console.log(`RUN-BEGIN ${++wtbRun}`); suite.run(); }, 0); }); console.log("RUN-BEGIN 1"); suite.run();|\n')


def tail(runs: int = 1) -> bytes:
    return tgu.tail_cpio([(INIT, stat.S_IFREG | 0o755, GUEST.encode()), ('wtb/rss.js', stat.S_IFREG | 0o644, RSS)] +
                        ([('wtb/rerun.sed', stat.S_IFREG | 0o644, (RERUN_SED % runs).encode())] if runs > 1 else []))


def parse(serial: str) -> dict:
    """The boot's results from its console: each tool's runs/s, the geometric mean, Node's peak RSS, the exit status."""
    tools = {m.group(1): float(m.group(2)) for m in re.finditer(r'^WTB +([\w-]+): +([0-9.]+) runs/s', serial, re.M)}
    gm = re.search(r'^WTB Geometric mean: +([0-9.]+) runs/s', serial, re.M)
    rss = re.search(r'^WTB WTB-MAXRSS (\d+) MiB', serial, re.M)
    rc = re.search(r'^WTB rc=(\d+)', serial, re.M)
    begin = re.search(r'^WTB-BEGIN cpus=(\d+) node=(\S+)', serial, re.M)
    end = re.search(r'^WTB-END uptime=([0-9.]+)', serial, re.M)
    return {'tools': tools, 'geomean': float(gm.group(1)) if gm else None, 'max_rss_mib': int(rss.group(1)) if rss else None,
            'rc': int(rc.group(1)) if rc else None, 'cpus': int(begin.group(1)) if begin else None,
            'node': begin.group(2) if begin else None, 'uptime': float(end.group(1)) if end else None}


def split_runs(serial: str) -> list:
    """--runs: the console cut at its `WTB RUN-BEGIN n` lines: per run its tools' runs/s and geometric mean."""
    parts = re.split(r'^WTB RUN-BEGIN (\d+)\s*$', serial, flags=re.M)
    out = []
    for n, text in zip(parts[1::2], parts[2::2]):
        r = parse(text)
        out.append({'run': int(n), 'tools': r['tools'], 'geomean': r['geomean']})
    return out


class LineStamper:
    """--runs: every console line that begins a run, ends a tool or ends the boot, stamped on arrival (CLOCK_UPTIME_RAW
    ns, the timing log's clock) into `path` as `NS TAB LINE`; fed as gu.Stamper."""
    RX = re.compile(r'^WTB (RUN-BEGIN \d+\s*$| *[\w-]+: +[0-9.]+ runs/s)|^WTB-END ')

    def __init__(self, path: Path):
        self.f, self.lines = open(path, 'w'), 0

    def feed(self, text: str, ns: int | None = None):
        lines = text[:text.rfind('\n') + 1].splitlines()
        ns = time.clock_gettime_ns(time.CLOCK_UPTIME_RAW) if ns is None else ns
        for line in lines[self.lines:]:
            if self.RX.search(line): self.f.write(f'{ns}\t{line.strip()}\n')
        self.lines = len(lines); self.f.flush()

    def close(self): self.f.close()


def perf_windows(perf: Path | None):
    """window(t0, t1) over a timing log's 5 ms `snap` and `snapc` lines (host ns): wall seconds and, with a log, the
    buckets' seconds summed over the vCPUs (`busy_s` all but halted), their entries and the snapc counters."""
    from run_desktop import snaps, snapc, counts_between, bucket_names
    from sample_report import buckets_between
    names, sl, sc = (bucket_names(), snaps(perf), snapc(perf)) if perf else ([], [], [])

    def window(t0, t1):
        w = {'wall_s': round((t1 - t0) / 1e9, 2)}
        b = buckets_between(sl, t0, t1, names) if sl else None
        c = counts_between(sc, t0, t1, len(names)) if sc else None
        if b:
            w['busy_s'] = round(sum(v for k, v in b.items() if k != 'halted'), 2)
            w['buckets_s'] = {k: round(v, 3) for k, v in sorted(b.items(), key=lambda kv: -kv[1]) if v >= 0.0005}
        if c: w['counters'] = c[0]; w['entries'] = {k: n for k, n in zip(names, c[1]) if n}
        return w
    return window


def run_windows(runs: list, stamps: Path, perf: Path, end_ns: int) -> None:
    """Adds to each run its window from the stamped lines (a run ends where the next begins, the last at WTB-END, or at
    `end_ns` when the boot was stopped first): wall seconds, the buckets' seconds and entries and the snapc counters in
    it; and the same per tool (`windows`: from the line before the tool's to its own; the stamps are 0.25 s coarse)."""
    window = perf_windows(perf)
    events = [(int(ns), text) for ns, text in (l.split('\t') for l in stamps.read_text().splitlines())]
    by_run = {r['run']: r for r in runs}
    cur, last = None, None
    for k, (ns, text) in enumerate(events):
        if m := re.match(r'WTB RUN-BEGIN (\d+)', text):
            if cur: cur.update(window(cur.pop('t0'), ns), complete=True)
            cur = by_run.get(int(m[1]))
            if cur is not None: cur['t0'] = ns; cur['windows'] = {}
        elif text.startswith('WTB-END'):
            if cur: cur.update(window(cur.pop('t0'), ns), complete=True); cur = None
        elif cur is not None and (m := re.match(r'WTB +([\w-]+):', text)):
            cur['windows'][m[1]] = window(last, ns)
        last = ns
    if cur: cur.update(window(cur.pop('t0'), end_ns), complete=False)


def runs_lines(runs: list) -> list:
    out = []
    for r in runs:
        out.append(f'run {r["run"]}: geometric mean {r.get("geomean")} runs/s, {len(r["tools"])} tools, wall {r.get("wall_s")} s'
                   f'{"" if r.get("complete", True) else " (not finished)"}, busy {r.get("busy_s")} s')
        for k, v in (r.get('buckets_s') or {}).items():
            if v >= 0.005 * (r.get('busy_s') or 1) or k == 'halted':
                out.append(f'    {k:12} {v:9.2f} s  {r.get("entries", {}).get(k, 0):>13,} entries')
        if r.get('counters'): out.append('    ' + ', '.join(f'{k} {v:,}' for k, v in r['counters'].items()))
    if len(runs) > 1:
        out.append('  tool           ' + '  '.join(f'run {r["run"]:>2}' for r in runs) + '   last/first')
        for t in TOOLS:
            v = [r['tools'].get(t) for r in runs]
            ratio = f'{v[-1] / v[0]:.2f}' if v[0] and v[-1] else '-'
            out.append(f'  {t:13} ' + '  '.join(f'{x if x is not None else "-":>6}' for x in v) + f'   {ratio}')
        # each tool's window per run: wall, then the buckets of at least 3% of its busy time, with their entries
        for t in TOOLS:
            for r in runs:
                w = (r.get('windows') or {}).get(t)
                if not w: continue
                busy = w.get('busy_s') or 1
                it = f', iterations {w["iterations"]} at {w["iter_s_median"]} s (median)' if w.get('iterations') else ''
                out.append(f'  {t} run {r["run"]}{"" if w.get("complete", True) else " (not finished)"}: wall {w["wall_s"]} s{it}, busy {w.get("busy_s")} s: ' + ', '.join(
                    f'{k} {v:.1f} s/{w.get("entries", {}).get(k, 0):,}' for k, v in (w.get('buckets_s') or {}).items() if k != 'halted' and v >= 0.03 * busy) +
                    '; ' + ', '.join(f'{k} {v:,}' for k, v in (w.get('counters') or {}).items()))
    return out


def problems(r: dict, vcpus: int) -> list:
    out = []
    if r['uptime'] is None: out.append('no WTB-END line')
    missing = [t for t in TOOLS if t not in r['tools']]
    if missing: out.append(f'tools missing: {", ".join(missing)}')
    if extra := sorted(set(r['tools']) - set(TOOLS)): out.append(f'unknown tools: {", ".join(extra)}')
    if r['geomean'] is None: out.append('no geometric mean')
    if r['rc'] != 0: out.append(f'node exit status {r["rc"]}')
    if r['cpus'] != vcpus: out.append(f'guest saw {r["cpus"]} CPUs, not {vcpus}')
    return out


def report(result: dict) -> str:
    emu = (f'natemu {result["natemu"][:16]}, runtime {result["runtime"][:16]}'
           if result['emu'] == 'natemu' else f'qemu {result["qemu"][:16]}')
    lines = [f'# {result["name"]}', '', f'{emu}, '
             f'{result["vcpus"]} vCPUs, {result["ram_gib"]} GiB, boot {result["seconds"]} s', '',
             '| tool | runs/s |', '| --- | ---: |']
    lines += [f'| {t} | {result["tools"].get(t)} |' for t in TOOLS]
    lines += [f'| **geometric mean** | **{result["geomean"]}** |', '', f'Node peak RSS {result["max_rss_mib"]} MiB.', '']
    if result.get('perf'): lines += ['```', *gu.perf_lines(result['perf']), '```', '']
    if result.get('runs'): lines += ['```', *runs_lines(result['runs']), '```', '']
    return '\n'.join(lines)


def run(args) -> int:
    if args.emu == 'natemu' and (not args.launch or not args.natemu):
        raise SystemExit('--emu natemu needs --launch and --natemu')
    if args.emu == 'qemu':
        if not args.qemu: raise SystemExit('--emu qemu needs --qemu')
        if args.perf_log or args.sample_us: raise SystemExit('--perf-log / --sample-us are natemu only')
    args.out.mkdir(parents=True, exist_ok=True)
    initrd = args.out / 'initrd.img'
    made = tgu.make_initrd(args.inputs, initrd, tail(args.runs))
    perf = args.out / f'{args.name}.perf' if args.emu == 'natemu' and (args.perf_log or args.sample_us or args.runs > 1) else None
    sample = (args.out / args.name, args.sample_us) if args.sample_us else None
    stamps = args.out / f'{args.name}.runs.tsv'
    if sample and args.runs > 1: raise SystemExit('--runs and --sample-us: one or the other')
    stamper = gu.Stamper(args.out / f'{args.name}.markers.tsv', MARKS) if sample else None
    if args.runs > 1:
        stamper = LineStamper(stamps)
    if sample: gu.elf_image(args.inputs / 'userland.cpio.zst', args.out / 'userland.cpio')
    serial = args.out / 'boot-1.serial'
    cmd = (gu.natemu_command(args, initrd, cmdline(args.mitigations), serial, perf, sample=sample)
           if args.emu == 'natemu' else gu.qemu_command(args, initrd, cmdline(args.mitigations), serial))
    try:
        b = gu.boot_local(args.out, 1, cmd, args.cap, stamper)
    finally:
        initrd.unlink(missing_ok=True)
    end_ns = time.clock_gettime_ns(time.CLOCK_UPTIME_RAW)
    text = b.pop('text')
    runs = split_runs(text) if args.runs > 1 else None
    # one run's console is the whole verdict; with --runs every run must have every tool and the last one's lines are `r`
    r = parse(text if not runs else text[:text.find('WTB RUN-BEGIN')] + text[text.rfind('WTB RUN-BEGIN'):])
    bad = problems(r, args.vcpus) + (['capped'] if b['capped'] else [])
    if runs is not None:
        if len(runs) != args.runs: bad.append(f'{len(runs)} of {args.runs} runs began')
        bad += [f'run {x["run"]}: {len(x["tools"])} of {len(TOOLS)} tools' for x in runs[:-1] if len(x['tools']) != len(TOOLS)]
        if perf and perf.exists(): run_windows(runs, stamps, perf, end_ns)
    summary = gu.perf_summary(perf.read_text(errors='replace')) if perf and perf.exists() else None
    if perf and not summary: bad.append('the timing log has no vcpu lines')
    emu_meta = ({'natemu': digest(args.natemu), 'runtime': digest(gu.runtime_of(args)), 'natemu_set': args.natemu_set}
                if args.emu == 'natemu' else {'qemu': digest(args.qemu)})
    result = {'name': args.name, 'emu': args.emu, 'vcpus': args.vcpus, 'ram_gib': args.ram, 'inputs': made,
              'kernel': digest(args.kernel), **emu_meta, 'mitigations': args.mitigations,
              **r, **b, 'problems': bad, 'pass': not bad, 'perf': summary, **({'runs': runs} if runs is not None else {})}
    write_json(args.out / 'result.json', result)
    if not bad or runs: (args.out / 'report.md').write_text(report(result))
    print(f'boot: {b["seconds"]} s, geometric mean {r["geomean"]} runs/s, Node peak RSS {r["max_rss_mib"]} MiB' +
          (f'; problems: {"; ".join(bad)}' if bad else '') + (f'; contended by {b["contended"]}' if b['contended'] else ''))
    for t in TOOLS: print(f'  {t:13} {r["tools"].get(t)} runs/s')
    for line in gu.perf_lines(summary) if perf else []: print(line)
    for line in runs_lines(runs or []): print(line)
    print('PASS' if not bad else 'FAIL', args.out, flush=True)
    if bad: return 1
    return 3 if b['contended'] else 0


def main():
    a = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = a.add_subparsers(dest='cmd', required=True)
    r = sub.add_parser('run')
    r.add_argument('--emu', choices=('natemu', 'qemu'), required=True)
    r.add_argument('--name', default='web-tooling')
    r.add_argument('--kernel', type=Path, required=True)
    r.add_argument('--inputs', type=Path, required=True, help='the web-tooling-inputs folder (testkit/inputs.py:web_tooling_inputs)')
    r.add_argument('--out', type=Path, required=True)
    r.add_argument('--perf-log', action='store_true', help="natemu's timing log, OUT/NAME.perf, summarized (the launch names a `perf` resident)")
    r.add_argument('--sample-us', type=int, help="natemu's EL0 sampler every N us (the launch names a `perf,profile` resident; implies --perf-log)")
    r.add_argument('--vcpus', type=int, default=4); r.add_argument('--ram', type=int, default=4, help='GiB')
    r.add_argument('--cap', type=float, default=1500, help='seconds for the boot')
    r.add_argument('--launch', type=Path, help="the case's launch file (the framework's {launch}: engine.fexc, engine.runtime, the compile cache)")
    r.add_argument('--natemu', type=Path)
    r.add_argument('--qemu', type=Path)
    r.add_argument('--runs', type=int, default=1, help='the benchmark N times in one Node process, split per run (implies --perf-log)')
    r.add_argument('--mitigations', choices=('off', 'on'), default='off',
                   help="the guest kernel's speculation mitigations: off (mitigations=off, the benchmarks') or on (its defaults, a desktop's)")
    r.add_argument('--natemu-set', action='append', default=[], metavar='KEY=VALUE', help='passed on as --set KEY=VALUE (the bench harness turns the platform devices off with it)')
    args = a.parse_args()
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(1))
    return run(args)


if __name__ == '__main__':
    testenv.require_framework(__file__)
    sys.exit(main())
