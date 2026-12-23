"""natemu's timing log (`debug.run.perf_log`) read back: the vCPUs' totals at exit, and the seconds and entries of each of the
resident's buckets between two moments of a boot.

The log's `vcpu` lines are each vCPU's totals at exit. perf_summary() sums them over the vCPUs: `cpu_ns` (the
vCPU threads' busy time; the resident's buckets other than `halted` add up to it), each resident bucket's time as a
share of it (`guest`: translated guest code; `shadow`: building shadow page tables; `abort`: stage-2 and shadow aborts;
`host`: exits to the host, split by what the vCPU thread did on the host meanwhile (`host_split`: its parts other than
`run`, hv_vcpu_run itself: `translate` serving compile requests, `log` writing the timing log, `exit`, `signal`, `port`,
`step` and the rest, and what no part accounts for, the world switches); `link`, `system`, `tlb` (CR3 loads and other TLB flushes), ...), the host's translation time
(`host.translate`: ns and count, with its request parts (`fexc`, `admit`, `lookup`, `disk_get`, ...) and the answers by
source: memory, the persistent compile cache on disk, fexc), and the state and K1 counters
that show how the shadow tables fare (state.evictions, state.shadow_resets, k1.page_faults, k1.cr3_loads,
k1.invlpgs and the rest of COUNTERS). Its `snap` and `snapc` lines are the buckets' ticks and the counters every 5 ms."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import bisect
import json
import re
from pathlib import Path

ROOT = pathlib.Path(__file__).resolve().parents[2]


# The counters perf_summary() reports, summed over vCPUs: (section, key) of a `vcpu` line.
COUNTERS = [('state', 'evictions'), ('state', 'shadow_resets'), ('state', 'compiles'), ('state', 'disk_hits'),
            ('state', 'systems'),
            ('k1', 'page_faults'), ('k1', 'cr3_loads'), ('k1', 'global_flushes'), ('k1', 'kept_resets'), ('k1', 'invlpgs'),
            ('k1', 'killed'), ('k1', 'tlb_us'), ('k1', 'page_fault_us'), ('k1', 'invlpg_us')]

PCID_FORMS = ('held', 'cold', 'flush', 'same')
# docs/restructure/pcid-design.md section 1.1: `shadow` + `abort` per demand install on the Speedometer profile (rented M4,
# an experiment); the stage 1 gate prices installs at it. Each run's own price (its buckets over its installs) is beside it.
PCID_INSTALL_US = 1.39


def pcid_summary(vcpus: list, buckets: dict) -> dict | None:
    """PCID stage 1's counters (each vCPU's `k1.pcid`, crates/host K1Pcid) summed over the vCPUs, with what the gate of
    docs/restructure/pcid-design.md section 5 reads: h, the share of CR3 loads with bit 63 set to a PCID made current since
    its last invalidation (`held`), and the demand installs after those loads in vCPU-s, at PCID_INSTALL_US each and at this
    run's own `shadow` + `abort` per install. None when no vCPU reports them (a resident before stage 1)."""
    p = [v['k1']['pcid'] for v in vcpus if v.get('k1', {}).get('pcid')]
    if not p: return None
    loads = {f: sum(x['loads'].get(f, 0) for x in p) for f in PCID_FORMS}
    installs = {f: sum(x['installs'].get(f, 0) for x in p) for f in ('before',) + PCID_FORMS}
    total_loads, total_installs = sum(loads.values()), sum(installs.values())
    sa = sum(buckets.get(k, [0, 0])[0] for k in ('shadow', 'abort'))
    per_install_ns = sa / total_installs if total_installs else None
    held, noflush = installs['held'], installs['held'] + installs['cold']
    switch = {}
    for x in p:
        for k, n in (x.get('switch') or {}).items(): switch[k] = switch.get(k, 0) + n
    return {'loads': loads, 'installs': installs, 'invpcid': [sum(x['invpcid'][k] for x in p) for k in range(4)],
            'distinct': [x['distinct'] for x in p], 'slots': [x.get('slots') for x in p], 'switch': switch,
            'aborts_per_load': round(buckets.get('abort', [0, 0])[1] / total_loads, 1) if total_loads else None,
            'installs_per_load': round(total_installs / total_loads, 1) if total_loads else None,
            'h': round(loads['held'] / total_loads, 4) if total_loads else None,
            'noflush_share': round((loads['held'] + loads['cold']) / total_loads, 4) if total_loads else None,
            'shadow_abort_ns_per_install': round(per_install_ns) if per_install_ns else None,
            'held_install_s': {'at_1.39_us': round(held * PCID_INSTALL_US / 1e6, 3),
                               'at_this_run': round(held * per_install_ns / 1e9, 3) if per_install_ns else None},
            'noflush_install_s': {'at_1.39_us': round(noflush * PCID_INSTALL_US / 1e6, 3),
                                  'at_this_run': round(noflush * per_install_ns / 1e9, 3) if per_install_ns else None}}


def perf_summary(text: str) -> dict | None:
    """The timing log's `vcpu` lines summed over the vCPUs (module docstring); None if it has none (no `perf` resident,
    or natemu did not exit cleanly)."""
    vcpus = [json.loads(l[5:]) for l in text.splitlines() if l.startswith('vcpu {')]
    if not vcpus: return None
    cpu = sum(v['cpu_ns'] for v in vcpus)
    buckets: dict = {}
    for v in vcpus:
        for k, (ns, n) in v.get('resident', {}).get('buckets', {}).items():
            b = buckets.setdefault(k, [0, 0]); b[0] += ns; b[1] += n
    halted = buckets.pop('halted', [0, 0])
    shares = {k: {'ns': ns, 'count': n, 'share': round(ns / cpu, 4) if cpu else None}
              for k, (ns, n) in sorted(buckets.items(), key=lambda kv: -kv[1][0])}
    host: dict = {}
    for v in vcpus:
        for k, (ns, n) in v.get('host', {}).items():
            h = host.setdefault(k, [0, 0]); h[0] += ns; h[1] += n
    counters = {f'{s}.{k}': sum(v.get(s, {}).get(k, 0) for v in vcpus) for s, k in COUNTERS}
    parts: dict = {}
    for v in vcpus:
        for k, ns in v.get('parts', {}).items(): parts[k] = parts.get(k, 0) + ns
    sources = [sum(v.get('sources', [0, 0, 0])[i] for v in vcpus) for i in range(3)]
    tlb = buckets.get('tlb', [0, 0])
    hb = buckets.get('host', [0, 0])[0]
    parts_h = {k: ns for k, (ns, _) in sorted(host.items(), key=lambda kv: -kv[1][0]) if k != 'run' and ns}
    split = {k: {'ns': ns, 'of_host': round(ns / hb, 4) if hb else None} for k, ns in parts_h.items()}
    split['unaccounted'] = {'ns': hb - sum(parts_h.values()), 'of_host': round((hb - sum(parts_h.values())) / hb, 4) if hb else None}
    loads = counters['k1.cr3_loads'] + counters['k1.global_flushes']
    study = [v['k1']['pcid_study'] for v in vcpus if v.get('k1', {}).get('pcid_study')]
    pcid = pcid_summary(vcpus, buckets)
    return {'vcpus': len(vcpus), 'cpu_ns': cpu, 'halted_ns': halted[0], 'buckets': shares,
            **({'pcid_study': [sum(c) for c in zip(*study)]} if study else {}),
            **({'pcid': pcid} if pcid else {}),
            'host': {k: {'ns': ns, 'count': n} for k, (ns, n) in host.items()}, 'host_split': split,
            'translate': {'ns': host.get('translate', [0, 0])[0], 'count': host.get('translate', [0, 0])[1],
                          'parts_ns': dict(sorted(parts.items(), key=lambda kv: -kv[1])),
                          'answers': dict(zip(('memory', 'disk', 'fexc'), sources))},
            'counters': counters,
            'cr3': {'loads': counters['k1.cr3_loads'], 'tlb_ns': tlb[0], 'tlb_share': round(tlb[0] / cpu, 4) if cpu else None,
                    'ns_per_flush': round(tlb[0] / loads) if loads else None}}


def perf_lines(s: dict | None) -> list:
    """perf_summary() as text: the buckets of at least 0.5% of cpu_ns, host.translate, the counters."""
    if not s: return ['no vcpu lines in the timing log (a `perf` resident and --perf-log?)']
    out = [f'cpu_ns {s["cpu_ns"] / 1e9:.1f} s over {s["vcpus"]} vCPUs (halted {s["halted_ns"] / 1e9:.1f} s besides)']
    for k, b in s['buckets'].items():
        if b['share'] and b['share'] >= 0.005: out.append(f'  {k:12} {100 * b["share"]:5.1f}%  {b["ns"] / 1e9:8.2f} s  {b["count"]:>12,}')
    t = s['translate']
    out.append(f'host.translate {t["ns"] / 1e9:.2f} s, {t["count"]:,} translations' +
               (f', {t["ns"] / t["count"] / 1e3:.1f} us each' if t['count'] else ''))
    if t.get('parts_ns'):
        out.append('  parts: ' + ', '.join(f'{k} {ns / 1e9:.2f} s' for k, ns in t['parts_ns'].items() if ns >= 1e7))
        out.append('  answers: ' + ', '.join(f'{k} {n:,}' for k, n in t['answers'].items()))
    if s.get('host_split') and 'host' in s['buckets']:
        out.append(f'host bucket {s["buckets"]["host"]["ns"] / 1e9:.2f} s: ' +
                   ', '.join(f'{k} {100 * (v["of_host"] or 0):.0f}%' for k, v in s['host_split'].items() if abs(v['of_host'] or 0) >= 0.005))
    c = s['cr3']
    out.append(f'CR3 loads {c["loads"]:,}: tlb bucket {c["tlb_ns"] / 1e9:.2f} s ({100 * (c["tlb_share"] or 0):.1f}% of cpu_ns)' +
               (f', {c["ns_per_flush"]:,} ns per flush' if c['ns_per_flush'] else ''))
    out += [f'  {k:20} {v:>14,}' for k, v in s['counters'].items()]
    if p := s.get('pcid'):
        out.append('PCID: loads ' + ', '.join(f'{f} {n:,}' for f, n in p['loads'].items()) + f' (h {p["h"]}); installs after them ' +
                   ', '.join(f'{f} {n:,}' for f, n in p['installs'].items()) + f'; INVPCID by type {p["invpcid"]}; distinct PCIDs {p["distinct"]}')
        out.append(f'  slots {p["slots"]}: ' + ', '.join(f'{k} {n:,}' for k, n in p['switch'].items()) +
                   f'; installs per load {p["installs_per_load"]}, aborts per load {p["aborts_per_load"]}')
        out.append(f'  installs after held no-flush loads: {p["held_install_s"]["at_1.39_us"]} vCPU-s at {PCID_INSTALL_US} us, '
                   f'{p["held_install_s"]["at_this_run"]} at this run\'s {p["shadow_abort_ns_per_install"]} ns (shadow + abort per install)')
    return out


def read_markers(path):
    """[(ns, text)] from a host-stamped markers file (NS TAB LINE)."""
    out = []
    for line in pathlib.Path(path).read_text(errors='replace').splitlines():
        ns, _, text = line.partition('\t')
        if ns.strip().isdigit(): out.append((int(ns), text.strip()))
    return out


def marker_windows(markers, end_ns):
    """Phases from the runner's markers, in ns: tools/bench/run.py's NATEMU-BENCH lines (boot, run1, run1/NAME, between, run2,
    run2/NAME, after) or run_io5.py's `IO5 step NAME STATUS SECONDS` lines (step/NAME, ending at its line)."""
    out, bench = [], {}
    phase_start = {}
    for ns, text in markers:
        if text.startswith('NATEMU-BENCH-'):
            words = text[len('NATEMU-BENCH-'):].split()
            tag = words[0] if words else ''
            run = 'run2' if tag.endswith('2') else 'run1'
            if tag in ('START', 'START2'):
                bench.setdefault(tag, ns); phase_start[run] = ns
            elif tag in ('END', 'END2'):
                bench.setdefault(tag, ns)
            elif tag in ('PHASE', 'PHASE2'):
                name = next((w[5:] for w in words if w.startswith('name=')), '?')
                if run in phase_start: out.append((f'{run}/{name}', phase_start[run], ns))
                phase_start[run] = ns
        elif text.startswith('IO5 step '):
            m = text.split()
            try: secs = float(m[4])
            except (IndexError, ValueError): continue
            out.append((f'step/{m[2]}', ns - int(secs * 1e9), ns))
    if 'START' in bench:
        out.insert(0, ('boot', 0, bench['START']))
        if 'END' in bench: out.insert(1, ('run1', bench['START'], bench['END']))
        if 'END' in bench and 'START2' in bench: out.append(('between', bench['END'], bench['START2']))
        if 'START2' in bench and 'END2' in bench: out.append(('run2', bench['START2'], bench['END2']))
        last = bench.get('END2') or bench.get('END')
        if last: out.append(('after', last, end_ns))
    return out


def snaps(perf):
    """The timing log's `snap NS v0b0 v0b1 ...` lines: [(ns, [per-vCPU-bucket ns...])]."""
    out = []
    for line in open(perf, errors='replace'):
        if line.startswith('snap '):
            w = line.split()
            out.append((int(w[1]), list(map(int, w[2:]))))
    return out


def bucket_names(root=ROOT):
    """The resident's perf bucket names, in order (natemu_abi::execution::perf::NAMES)."""
    text = (root / 'crates/abi/src/execution.rs').read_text()
    m = re.search(r'pub const NAMES: \[&str; BUCKETS\] = \[(.*?)\];', text, re.S)
    return re.findall(r'"(\w+)"', m[1])


def buckets_between(snap_lines, t0, t1, names):
    """Seconds per bucket summed over vCPUs between the last snapshots at or before t0 and t1 (ns; before the first snapshot
    every bucket is 0), or None when no snapshot lies between them."""
    times = [t for t, _ in snap_lines]
    i, j = bisect.bisect_right(times, t0) - 1, bisect.bisect_right(times, t1) - 1
    if j < 0 or j <= i: return None
    b, n = snap_lines[j][1], len(names)
    a = snap_lines[i][1] if i >= 0 else [0] * len(b)
    return {k: sum(b[v * n + x] - a[v * n + x] for v in range(len(a) // n)) / 1e9 for x, k in enumerate(names)}


SNAP_COUNTERS = ('cr3_loads', 'global_flushes', 'invlpgs', 'page_faults')   # = host SNAP_COUNTERS


def snapc(perf):
    """The timing log's `snapc NS ...` lines (crates/host/src/execution.rs Blocks::snap_counts): [(ns, [values])]."""
    out = []
    with open(perf, errors='replace') as f:
        for line in f:
            if line.startswith('snapc '):
                w = line.split()
                out.append((int(w[1]), list(map(int, w[2:]))))
    return out


def counts_between(sc, t0, t1, nb):
    """The counters summed over vCPUs between the last snapc lines at or before t0 and t1: SNAP_COUNTERS and each
    bucket's entries (`entries`), or None."""
    times = [t for t, _ in sc]
    i, j = bisect.bisect_right(times, t0) - 1, bisect.bisect_right(times, t1) - 1
    if j < 0 or j <= i: return None
    b = sc[j][1]; a = sc[i][1] if i >= 0 else [0] * len(b)
    per = len(SNAP_COUNTERS) + nb
    n = len(b) // per
    d = [sum(b[v * per + x] - a[v * per + x] for v in range(n)) for x in range(per)]
    return dict(zip(SNAP_COUNTERS, d[:len(SNAP_COUNTERS)])), d[len(SNAP_COUNTERS):]


def _add(acc, v):
    """v added into acc: numbers summed, objects by key, lists element by element; anything else (a flag, null) left out.
    Returns the new acc (None when v adds nothing)."""
    if isinstance(v, bool) or v is None: return acc
    if isinstance(v, (int, float)): return (acc if isinstance(acc, (int, float)) else 0) + v
    if isinstance(v, dict):
        acc = acc if isinstance(acc, dict) else {}
        for k, x in v.items():
            s = _add(acc.get(k), x)
            if s is not None: acc[k] = s
        return acc
    if isinstance(v, list):
        acc = list(acc) if isinstance(acc, list) else []
        acc += [0] * (len(v) - len(acc))
        for i, x in enumerate(v):
            s = _add(acc[i], x)
            if s is not None: acc[i] = s
        return acc
    return acc


def unified_summary(text: str) -> dict | None:
    """U2/U3's counters (docs/restructure/u2-u3-impl.md section 6: `adoptions`, `kills`, `resets{cause}`,
    `transfers{form: [supervisor, user]}`, ...), the `unified` object of each `vcpu` line's `k1` (or of the line itself),
    summed over the vCPUs: numbers added, objects by key, lists element by element. A field no vCPU reports is absent;
    None when no vCPU has the object (a build before U2). The timing log has them per vCPU at the end only (the `snapc`
    lines carry the four TLB counters, not these), so they are the boot's, not a window's."""
    out = None
    for l in text.splitlines():
        if not l.startswith('vcpu {'): continue
        try: v = json.loads(l[5:])
        except ValueError: continue
        k1 = v.get('k1') if isinstance(v.get('k1'), dict) else {}
        u = k1.get('unified', v.get('unified'))
        if isinstance(u, dict): out = _add(out, u)
    return out


def unified_lines(u: dict | None) -> list:
    """unified_summary() as text: one line, the nested counters as `name.key`; zeros left out."""
    if not u: return []
    flat = []
    for k, v in u.items():
        if isinstance(v, dict):
            for kk, x in v.items():
                if isinstance(x, list): flat += [(f'{k}.{kk}.{side}', n) for side, n in zip(('sup', 'user'), x)]
                else: flat.append((f'{k}.{kk}', x))
        elif isinstance(v, list): flat += [(f'{k}.{i}', n) for i, n in enumerate(v)]
        else: flat.append((k, v))
    return ['unified: ' + (', '.join(f'{k} {v:,}' for k, v in flat if v) or 'all zero')]


def perf_windows(perf: Path | None):
    """window(t0, t1) over a timing log's 5 ms `snap` and `snapc` lines (host ns): wall seconds and, with a log, the
    buckets' seconds summed over the vCPUs (`busy_s` all but halted), their entries and the snapc counters."""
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
