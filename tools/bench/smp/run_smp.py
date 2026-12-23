#!/usr/bin/env python3
"""The multi-CPU QEMU reference's own runs (smp.py): determinism against the model, litmus tests, controls. See README.md.

    python3 tools/bench/smp/run_smp.py build    [--k 32768]       # (re)write programs.json and litmus.json next to this file

The runs (selftest, det, litmus, mixed-cost) are cases of tests/bench (tests/bench/smp_driver.py).
"""
import argparse, collections, hashlib, json, pathlib, subprocess, sys, time

from smp import HERE, QEMU, _run_image, build_image, build_stub, compare, num, parse_dump, qemu_args, run_image


def manifest(out):
    info = lambda *c: subprocess.run(c, capture_output=True, text=True).stdout.strip()
    m = {'qemu': str(pathlib.Path(QEMU).resolve()), 'version': info(QEMU, '--version').splitlines()[0],
         'sha256': hashlib.sha256(pathlib.Path(QEMU).resolve().read_bytes()).hexdigest(), 'nasm': info('nasm', '-v'),
         'host': info('sysctl', '-n', 'machdep.cpu.brand_string'), 'os': info('sw_vers', '-productVersion'), 'ncpu': info('sysctl', '-n', 'hw.ncpu'),
         'stub_asm_sha256': hashlib.sha256((HERE / 'stub_smp.asm').read_bytes()).hexdigest(),
         'args_template': qemu_args('N', 'multi|single', 'DBG', 'IMAGE')[1:], 'time': time.strftime('%Y-%m-%dT%H:%M:%S')}
    (out / 'manifest.json').write_text(json.dumps(m, indent=1) + '\n'); return m


def load(name): return json.loads((HERE / name).read_text())


# ---- commands -------------------------------------------------------------------------------------------------------
def cmd_build(a):
    import programs
    (HERE / 'programs.json').write_text(json.dumps(programs.det_all(), indent=1) + '\n')
    (HERE / 'litmus.json').write_text(json.dumps(programs.litmus_all(a.k), indent=1) + '\n')
    (HERE / 'system.json').write_text(json.dumps(programs.system_all(), indent=1) + '\n')
    (HERE / 'coherence.json').write_text(json.dumps(programs.coherence_all(), indent=1) + '\n')


def det_one(prog, stub, work, mode, reps, log, model):
    want = model.expected(prog); digests, fails, walls = collections.Counter(), [], []
    img = build_image(prog, stub)
    for r in range(reps):
        rc, err, data, dt = run_image(prog, img, work, mode); walls.append(dt)
        try:
            got = parse_dump(prog, data); diff = compare(prog, got, want) if rc == 1 else [f'exit code {rc}: {err}']
        except ValueError as e:
            diff = [f'exit code {rc}: {e}']
        digests[hashlib.sha256(data).hexdigest()[:16]] += 1
        if diff: fails.append({'rep': r, 'diff': diff[:5]})
    return {'reps': reps, 'pass': reps - len(fails), 'distinct_dumps': len(digests), 'dump_digests': dict(digests), 'failures': fails[:3], 'wall_s_median': sorted(walls)[len(walls) // 2]}


def cmd_det(a):
    import model_smp as model
    out = pathlib.Path(a.out); out.mkdir(parents=True, exist_ok=True); manifest(out); stub = build_stub(out / 'build'); logf = open(out / 'det.log', 'a')
    def log(s): print(s, flush=True); logf.write(s + '\n'); logf.flush()
    progs = load('programs.json'); res = {}; bad = 0
    for p in progs:
        if a.programs and p['name'].split('@')[0] not in a.programs.split(','): continue
        if str(p['ncpu']) not in a.cpus.split(','): continue
        for mode in a.modes.split(','):
            r = det_one(p, stub, out / 'run', mode, a.reps, log, model); res[f"{p['name']}/{mode}"] = r
            ok = r['pass'] == r['reps'] and r['distinct_dumps'] == 1; bad += not ok
            log(f"{p['name']:24} -smp {p['ncpu']} {mode:6} model-match {r['pass']}/{r['reps']}  distinct dumps {r['distinct_dumps']}  median wall {r['wall_s_median']:.2f}s  {'OK' if ok else 'FAIL ' + json.dumps(r['failures'])}")
    (out / 'det-results.json').write_text(json.dumps(res, indent=1) + '\n')
    if bad: raise SystemExit(f'{bad} configuration(s) failed')


def cmd_selftest(a):
    import model_smp as model
    out = pathlib.Path(a.out); out.mkdir(parents=True, exist_ok=True); stub = build_stub(out / 'build'); res = {}
    prog = next(p for p in load('programs.json') if p['name'] == 'xchg-lock@2')
    img = build_image(prog, stub); rc, err, data, _ = run_image(prog, img, out / 'run', 'multi'); want = model.expected(prog); got = parse_dump(prog, data)
    res['clean'] = {'rc': rc, 'diff': compare(prog, got, want)}; assert rc == 1 and not res['clean']['diff'], res
    (out / 'xchg-lock@2.dump').write_bytes(data)
    # corrupted-dump controls: every one must be reported
    ctl = {}
    for name, mut in (('flip_gpr_bit', lambda b: b.__setitem__(16 + 8 * 3, b[16 + 8 * 3] ^ 1)),                     # cpu0 rbx bit 0
                      ('flip_cpu1_gpr', lambda b: b.__setitem__(16 + 136 + 8 * 8, b[16 + 136 + 8 * 8] ^ 0x80)),        # cpu1 r8
                      ('flip_flags', lambda b: b.__setitem__(16 + 128, b[16 + 128] ^ 0x40)),                           # cpu0 ZF
                      ('flip_counter', lambda b: b.__setitem__(16 + 272 + 0x80, b[16 + 272 + 0x80] ^ 1))):             # shared counter byte
        c = bytearray(data); mut(c)
        d = compare(prog, parse_dump(prog, bytes(c)), want); ctl[name] = d; assert d, f'control {name} was not detected'
    for name, c in (('truncated', data[:-1]), ('bad_footer', data[:-1] + b'?'), ('extra_byte', data + b'\0')):
        try: parse_dump(prog, c); raise AssertionError(f'control {name} was accepted')
        except ValueError as e: ctl[name] = str(e)
    res['controls'] = ctl
    # a CPU that produces a different answer: change a per-CPU register and expect the model to disagree
    p2 = json.loads(json.dumps(prog)); p2['cpus'][1]['gpr'][1] = hex(int(p2['cpus'][1]['gpr'][1], 0) - 1)            # one fewer iteration on cpu 1
    rc2, _, d2, _ = run_image(p2, build_image(p2, stub), out / 'run', 'multi'); res['wrong_input'] = compare(p2, parse_dump(p2, d2), want); assert res['wrong_input']
    (out / 'selftest.json').write_text(json.dumps(res, indent=1, default=str) + '\n'); print(json.dumps(res, indent=1, default=str)); print('selftest OK')


def cmd_litmus(a):
    import programs
    from models.ordering_model import enumerate_outcomes
    out = pathlib.Path(a.out); out.mkdir(parents=True, exist_ok=True); manifest(out); stub = build_stub(out / 'build'); logf = open(out / 'litmus.log', 'a')
    def log(s): print(s, flush=True); logf.write(s + '\n'); logf.flush()
    allowed_cache, res = {}, {}
    for t in programs.LITMUS_NAMES:
        if a.tests and t not in a.tests.split(','): continue
        for mode, runs, k in (('multi', a.runs, a.k), ('single', a.single_runs, a.single_k)):
            if not runs: continue
            prog, test = programs.litmus(t, k, pause=(mode == 'single'))
            allowed = allowed_cache.setdefault(t, enumerate_outcomes(test).outcomes); hist = collections.Counter(); walls = []
            img = build_image(prog, stub)
            for r in range(runs):
                rc, err, data, dt = run_image(prog, img, out / 'run', mode, timeout=300); walls.append(dt)
                if rc != 1: raise SystemExit(f'{t} {mode}: exit {rc} {err}')
                got = parse_dump(prog, data); hist.update(programs.litmus_outcomes(prog, test, got, k))
            outside = {o: c for o, c in hist.items() if o not in allowed}
            res[f'{t}/{mode}'] = {'cpus': prog['ncpu'], 'runs': runs, 'k': k, 'trials': runs * k, 'pause_in_spins': mode == 'single',
                                  'outcomes': {','.join(map(str, o)): c for o, c in sorted(hist.items())},
                                  'model_allowed': [','.join(map(str, o)) for o in sorted(allowed)], 'observed_outside_model': {','.join(map(str, o)): c for o, c in outside.items()},
                                  'model_allowed_not_observed': [','.join(map(str, o)) for o in sorted(allowed) if o not in hist], 'wall_s_median': sorted(walls)[len(walls) // 2]}
            log(f"{t:10} {mode:6} smp {prog['cpus'].__len__()} trials {runs * k:8}  observed {dict(sorted(hist.items()))}  outside-model {outside or 'none'}  unseen-allowed {res[f'{t}/{mode}']['model_allowed_not_observed']}")
    (out / 'litmus-results.json').write_text(json.dumps(res, indent=1) + '\n')
    bad = {t: r['observed_outside_model'] for t, r in res.items() if r['observed_outside_model']}
    if bad: raise SystemExit(f'outcomes outside the memory model: {bad}')
    if not res: raise SystemExit(f'no litmus test ran (--tests {a.tests})')


def cmd_mixed_cost(a):
    """Process-wall slope for four same-CPL far transfers in one 64→32→64 user iteration."""
    import statistics
    sys.path.insert(0, str(HERE.parents[2] / 'tests' / 'lib'))
    import testenv
    testenv.require_framework(__file__)
    import compat
    from natemu_smp import body_end, smp_description, vm_state
    from testkit.program_harness import driver

    out = pathlib.Path(a.out)
    stub = build_stub(out / 'build')
    levels = (a.iterations, 2 * a.iterations)
    if a.iterations <= 0 or levels[1] > 0xffffffff:
        raise ValueError('N and 2N must fit positive 32-bit loop counters')
    programs = {n: compat.mixed_roundtrip(n) for n in levels}
    inputs = {n: smp_description(p) if a.natemu else build_image(p, stub) for n, p in programs.items()}
    samples = []
    for rep in range(4):                 # Discard the first pair to warm the host.
        pair = {}
        for n in (levels if rep % 2 else reversed(levels)):
            prog, work = programs[n], out / 'work' / str(n)
            start = time.perf_counter()
            if a.natemu:
                host, runtime, fexc = a.natemu
                rc, record, err = driver(host, runtime, fexc, inputs[n], work, ['--set', 'debug.run.watchdog=120'],
                                         timeout=150, shape=False)
                if rc:
                    raise RuntimeError(f'natemu N={n}: {rc} {err}')
                cpu = record['cpus'][0]
                end = body_end(prog, num(prog['cpus'][0]['rip']))
                if cpu['stop'] != 'reached' or num(cpu['rip']) != end:
                    raise RuntimeError(f'natemu N={n}: {cpu["stop"]} {cpu["reason"]} at {cpu["rip"]}')
                state = vm_state(prog, record)
                # (The resident's counters of this run, beside the timing: what a slope is made of.)
                (out / f'stats-{n}.json').write_text(json.dumps(cpu.get('stats'), indent=1) + '\n')
            else:
                rc, err, dump, _ = _run_image(prog, inputs[n], work, 'multi', timeout=150)
                if rc != 1:
                    raise RuntimeError(f'QEMU N={n}: {rc} {err}')
                state = parse_dump(prog, dump)
            pair[n] = time.perf_counter() - start
            log = next(r['data'] for r in state['memory'] if r['addr'] == compat.LOG)
            def qword(off):
                return int.from_bytes(log[off:off + 8], 'little')
            events = [(qword(0x100 + k * 0x200), qword(0x118 + k * 0x200)) for k in range(3)]
            if state['cpus'][0]['fault'] or qword(0) != 3 or events != [(14, 0x23), (14, 0xdb), (0x80, 0x23)] or qword(0x540) != n:
                raise RuntimeError(f'bad N={n} completion: {events}, eax={qword(0x540)}, fault={state["cpus"][0]["fault"]}')
        if rep:
            samples.append(pair)
    # Differencing removes the fixed setup, two retried faults, code translation, and final capture/teardown.
    slopes = [(pair[levels[1]] - pair[levels[0]]) * 1e9 / a.iterations for pair in samples]
    if min(slopes) <= 0:
        raise RuntimeError(f'timing noise exceeded the N-to-2N work: {slopes}')
    result = dict(iterations=levels, transfers_per_iteration=4, wall_seconds=samples,
                  ns_per_iteration=slopes, median_ns_per_iteration=statistics.median(slopes))
    (out / 'mixed-cost.json').write_text(json.dumps(result, indent=2) + '\n')
    print(json.dumps(result))


def main():
    ap = argparse.ArgumentParser(description=__doc__); sub = ap.add_subparsers(dest='cmd', required=True)
    s = sub.add_parser('build'); s.add_argument('--k', type=int, default=32768); s.set_defaults(f=cmd_build)
    a = ap.parse_args(); a.f(a)

if __name__ == '__main__':
    main()
