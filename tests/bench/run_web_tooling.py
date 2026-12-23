#!/usr/bin/env python3
"""web-tooling-profile (debug tier): the V8 team's Web Tooling Benchmark on Node.js under natemu with the profiling
resident, reporting where the time goes (docs/dev/testing.md, "The debug tier").

Driver: run_web_tooling:WebTooling (tests/bench/family.toml). Parameters: emu natemu|qemu, perf_log, sample_us (0: no
sampler), runs, mitigations off|on, vcpus, ram (GiB), cap (seconds for the boot).

The guest is the Debian 6.12.107 kernel the other guest benchmarks boot and an initramfs: the input web-tooling-inputs
(tools/bench/web-tooling: Debian 13's Node.js 20 and the benchmark v0.5.3's bundle /wtb/cli.js) with this script's init
(GUEST) and a preload that prints Node's peak RSS appended (testkit/guest_boot.py). The init runs `node
/wtb/cli.js`: all 18 tools (acorn to uglify-js), each for the benchmark's own number of runs, then the geometric mean,
in about 7.5 minutes on natemu. The bundle is built for the browser, so the CLI's `--only` does nothing (its
process.argv is empty): every boot runs every tool.

natemu: 4 vCPUs, 4 GiB, its translation cache off; with --perf-log (the case passes it, with the `perf` resident named in the
launch) its timing log is OUT/web-tooling.perf. One boot. OUT/result.json holds each tool's runs/s and the geometric
mean as the benchmark prints them, Node's peak RSS and, from the timing log, perf_log.perf_summary(): the resident's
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
import re
import stat
import time
from pathlib import Path

from testkit import guest_boot
from testkit import guest_userland as tgu
import dataclasses, types
from testkit import driver as drivers
from testkit.driver import Check, Driver, Group
from io_common import digest, write_json
from perf_log import perf_lines, perf_summary
from sample_symbols import elf_image
import perf_log  # noqa: E402
import web_tooling_output  # noqa: E402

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
# The console lines a sampled boot's markers stamp (testkit.guest_boot.Stamper): the report's phases and the kernel's _text.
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
    ns, the timing log's clock) into `path` as `NS TAB LINE`; fed as guest_boot.Stamper."""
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


def run_windows(runs: list, stamps: Path, perf: Path, end_ns: int) -> None:
    """Adds to each run its window from the stamped lines (a run ends where the next begins, the last at WTB-END, or at
    `end_ns` when the boot was stopped first): wall seconds, the buckets' seconds and entries and the snapc counters in
    it; and the same per tool (`windows`: from the line before the tool's to its own; the stamps are 0.25 s coarse)."""
    window = perf_log.perf_windows(perf)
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


def problems(r: dict, vcpus: int) -> list:
    out = []
    if r['uptime'] is None: out.append('no WTB-END line')
    missing = [t for t in web_tooling_output.TOOLS if t not in r['tools']]
    if missing: out.append(f'tools missing: {", ".join(missing)}')
    if extra := sorted(set(r['tools']) - set(web_tooling_output.TOOLS)): out.append(f'unknown tools: {", ".join(extra)}')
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
    lines += [f'| {t} | {result["tools"].get(t)} |' for t in web_tooling_output.TOOLS]
    lines += [f'| **geometric mean** | **{result["geomean"]}** |', '', f'Node peak RSS {result["max_rss_mib"]} MiB.', '']
    if result.get('perf'): lines += ['```', *perf_lines(result['perf']), '```', '']
    if result.get('runs'): lines += ['```', *web_tooling_output.runs_lines(result['runs']), '```', '']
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
    stamper = guest_boot.Stamper(args.out / f'{args.name}.markers.tsv', MARKS) if sample else None
    if args.runs > 1:
        stamper = LineStamper(stamps)
    if sample: elf_image(args.inputs / 'userland.cpio.zst', args.out / 'userland.cpio')
    serial = args.out / 'boot-1.serial'
    cmd = (guest_boot.natemu_command(args, initrd, cmdline(args.mitigations), serial, perf, sample=sample)
           if args.emu == 'natemu' else guest_boot.qemu_command(args, initrd, cmdline(args.mitigations), serial))
    try:
        b = guest_boot.boot_local(args.out, 1, cmd, args.cap, stamper)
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
        bad += [f'run {x["run"]}: {len(x["tools"])} of {len(web_tooling_output.TOOLS)} tools' for x in runs[:-1] if len(x['tools']) != len(web_tooling_output.TOOLS)]
        if perf and perf.exists(): run_windows(runs, stamps, perf, end_ns)
    summary = perf_summary(perf.read_text(errors='replace')) if perf and perf.exists() else None
    if perf and not summary: bad.append('the timing log has no vcpu lines')
    emu_meta = ({'natemu': digest(args.natemu), 'runtime': digest(guest_boot.runtime_of(args)), 'natemu_set': args.natemu_set}
                if args.emu == 'natemu' else {'qemu': digest(args.qemu)})
    result = {'name': args.name, 'emu': args.emu, 'vcpus': args.vcpus, 'ram_gib': args.ram, 'inputs': made,
              'kernel': digest(args.kernel), **emu_meta, 'mitigations': args.mitigations,
              **r, **b, 'problems': bad, 'pass': not bad, 'perf': summary, **({'runs': runs} if runs is not None else {})}
    write_json(args.out / 'result.json', result)
    if not bad or runs: (args.out / 'report.md').write_text(report(result))
    print(f'boot: {b["seconds"]} s, geometric mean {r["geomean"]} runs/s, Node peak RSS {r["max_rss_mib"]} MiB' +
          (f'; problems: {"; ".join(bad)}' if bad else '') + (f'; contended by {b["contended"]}' if b['contended'] else ''))
    for t in web_tooling_output.TOOLS: print(f'  {t:13} {r["tools"].get(t)} runs/s')
    for line in perf_lines(summary) if perf else []: print(line)
    for line in web_tooling_output.runs_lines(runs or []): print(line)
    print('PASS' if not bad else 'FAIL', args.out, flush=True)
    if bad: return 1
    return 3 if b['contended'] else 0


class WebTooling(Driver):
    @dataclasses.dataclass
    class Params:
        emu: str
        perf_log: bool = False
        sample_us: int = 0              # the EL0 sampler every N us, then tests/bench/sample_report.py; 0: none
        runs: int = 1
        mitigations: str = 'off'
        vcpus: int = 4
        ram: int = 4                    # GiB
        cap: float = 1500               # seconds for the boot

    def groups(self, ctx, case):
        return [Group(case.name)]

    def run(self, ctx, case, group):
        args = types.SimpleNamespace(**dataclasses.asdict(case.params), name=case.name, kernel=ctx.need('debian-kernel'),
                                     inputs=ctx.need('web-tooling-inputs'), out=ctx.out, launch=None, natemu=None, natemu_set=[], qemu=None)
        args.sample_us = args.sample_us or None
        if args.emu == 'natemu':
            ctx.need('natemu')
            args.launch, args.natemu = ctx.launch_file, drivers.natemu().stub
        if args.emu == 'qemu': args.qemu = ctx.need('qemu-system') / 'qemu-system-x86_64'
        rc = run(args)
        why = ['contended: another VM ran during the measurement' if rc == 3 else f'exit {rc}: see the log and result.json in {ctx.out}']
        why = why if rc else []
        if args.sample_us:
            import sample_report
            if sample_report.main(['--profile', str(ctx.out / case.name), '--markers', str(ctx.out / f'{case.name}.markers.tsv'),
                                   '--perf', str(ctx.out / f'{case.name}.perf'), '--kernel-symbols', str(ctx.need('kernel-symbols')),
                                   '--boots', str(args.kernel), '--image', str(ctx.out / 'userland.cpio')]):
                why.append('sample_report found problems: see the log')
        ctx.check(Check(case.name, 'fail', why) if why else Check(case.name))
