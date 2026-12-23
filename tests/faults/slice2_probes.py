"""Loop probes and self-modifying code for the slice-2 code cache (S2b, S2c, S2e). The programs are run_slice2_probes.py's,
whose docstring explains them."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import functools

import program_judge
from run_slice2_probes import (CODE, DATA, PROBES, REGION_HEAD, RUNS, SMALLEST_SETS, SMALLEST_STORE, add_chain, answers, build, gprs,
                               ref, smc_programs, writable_code)
from testkit import program_harness
from testkit.driver import Check, Driver, Group, Run


class Slice2Probes(Driver):
    """One check per program and argument set; the runs at N and 2N iterations and their comparison are one group."""
    @functools.cache
    def smc(self, ctx):
        """[(VM program, QEMU reference program, FEX's expected GPRs, QEMU's result)]"""
        from raw_root import RAW_ROOT      # (NATEMU_RAW_ROOT, else the framework's input root)
        qemu = RAW_ROOT / 'reference-slice1-20261026-01' / 'pin' / 'qemu-x86_64-static'
        smc = smc_programs()
        saved = ref.check_annotations
        ref.check_annotations = lambda p, log: []
        try:
            smc_results, _ = ref.run_programs([r for _, r, _ in smc], ctx.out / 'ref-smc', qemu)
        finally:
            ref.check_annotations = saved
        return [(*s, r) for s, r in zip(smc, smc_results)]

    def groups(self, ctx, case):
        def one(label, *data): return Group(label, data=data)
        for name, args, flushes in RUNS:
            yield one(' '.join([name, *args]), 'probe', name, args, flushes)
        # Derived from semantics (see add_chain): the store at its smallest flushes repeatedly and still matches; a
        # straight-line program of 33,000 blocks reaches its end although its host work (one compile per block) far exceeds
        # the watchdog, which bounds guest time between host exits only. (Since U1 `--code-cache` only sets the least code
        # the VM's one store holds, a whole region at least: the smallest store is one region, one chunk of its code, one of
        # its records and 64 lookup slots, the test hooks' limits, as `run_u4.py`'s `one-region`.)
        for (count, trips), args, flushes in [((1200, 3), ['1'], True), ((1200, 3), ['2'], True),
                                             ((33000, None), ['1'], False)]:
            yield one(' '.join([f'adds-{count}x{trips}', *args]), 'chain', count, trips, args, flushes)
        # Perf chunk 6: more blocks than one span of the store holds: two trips, so the second finds the blocks placed after
        # the last flush and asks again for the others. Since U1 the VM has one store, of whole regions, and the span that
        # fills is chosen by the test hooks' limits on the default store (two regions), the others left as they are:
        # 400,000 one-instruction ADDs against 8 MiB of code (debug.store.code_limit, about 100,000 blocks of 80 bytes);
        # 600,000 `add rax, [rsi]` in blocks of three (200,000 blocks, three access sites each, 280 bytes of record: 160
        # plus 40 per site) against 16 MiB of records (debug.store.record_limit, about 60,000). Each fills at least three
        # times over the two trips. Equal bytes, so the host reuses one compile per page offset: the case is about
        # placement. Both flush when full and still match.
        for count, block, load, full in [(400_000, '1', None, 0), (600_000, '3', 0x1000_0000, 1)]:
            yield one(f"adds-{count}x2{'-load' if load else ''} {block}", 'big', count, block, load, full)
        yield one('tiny-cache', 'tiny')
        for args in [[], ['1'], ['2']]:
            names = [' '.join([f'adds-3x{trips}', *args]) for trips in (10**6, 2 * 10**6)] + [' '.join(['hot-loop-entries', *args])]
            yield Group(names[-1], checks=tuple(names), data=('hot', args))
        yield one('forged-exit', 'forged')
        yield one('tamper-offset', 'tamper-offset')
        yield one('tamper-after-word', 'tamper-word', 'word')
        for kind, tampered in (('probe-adr', True), (None, False)):
            yield one(f"tamper-after-{kind or 'none'}-cross", 'cross', kind, tampered)
        yield one('untampered', 'untampered')
        yield one('spin', 'spin')
        for program, reference, expected_gpr, result in self.smc(ctx):
            for args in ([], ['1'], ['2']):
                yield one(' '.join([program['name'], *args]), 'smc', program, expected_gpr, result, args)

    def report(self, ctx, name, diffs):
        ctx.check(Check(name, 'fail' if diffs else 'match', diffs))

    def run(self, ctx, case, group):
        def run(name, program, args, settings=None):
            r = ctx.program(Run(name, program_judge.description(program), (*args, *program_harness.CODE_SHAPE), dict(settings or {})))
            return (r.report if r.status == 0 else None), r.stderr.strip()[-300:]

        getattr(self, '_' + group.data[0].replace('-', '_'))(ctx, run, group.name, *group.data[1:])

    def _probe(self, ctx, run, label, name, args, flushes):
        # The loop probes' expected states: their unrolled form interpreted (tests/faults/slice2_expected.py; RIP is not compared
        # here: the VM stops at the looping form's `end`).
        import slice2_expected
        built = {name: build(next(p for p in PROBES if p['name'] == name))}
        expected = {name: slice2_expected.expected(next(p for p in PROBES if p['name'] == name))}
        program, _, end = built[name]
        state, err = run(name, program, args)
        entry = {'name': name, 'args': args, 'stderr': err}
        if state is None:
            diffs = [f'host error: {err}']
        else:
            s = state['stats']
            diffs = ref.compare(expected[name], [ref.num(v) for v in state['gpr']], ref.num(state['rflags']), 0, state['memory'])
            if state['stop'] != 'reached' or ref.num(state['rip']) != end:
                diffs.insert(0, f"stopped {state['stop']} {state['reason']} at {state['rip']}, end {end:#x}")
            if flushes and s['flushes'] < 3:
                diffs.append(f"expected repeated flushes, got {s['flushes']}")
            steps_max = next(p for p in PROBES if p['name'] == name).get('steps_max')
            if steps_max is not None:    # the code context changes once (blocks are requested again under it): no request-count check
                if s['steps'] > steps_max:
                    diffs.append(f"{s['steps']} steps, at most {steps_max}")
            elif flushes is False and (s['flushes'] != 1 or s['host_requests'] != s['distinct'] or s['requests'] != s['host_requests']):
                diffs.append(f"requests {s['requests']}/{s['host_requests']} vs distinct blocks {s['distinct']}, flushes {s['flushes']}")
            entry['stats'] = s
        entry['diffs'] = diffs
        print(f"{name} {' '.join(args)}: {'fail' if diffs else 'match'} {entry.get('stats', {})} {'; '.join(diffs)[:300]}")
        self.report(ctx, label, diffs)

    def _chain(self, ctx, run, label, count, trips, args, flushes):
        program, result, end = add_chain(count, trips)
        state, err = run(program['name'], program, args, {**SMALLEST_STORE, **SMALLEST_SETS} if flushes else {'debug.run.watchdog': 2})
        diffs = [f'host error: {err}'] if state is None else ref.compare(result, [ref.num(v) for v in state['gpr']],
                 ref.num(state['rflags']), ref.num(state['rip']), state['memory'])
        if state is not None:
            if state['stop'] != 'reached' or ref.num(state['rip']) != end: diffs.insert(0, f"stopped {state['stop']} at {state['rip']}")
            if flushes and state['stats']['flushes'] < 3: diffs.append(f"expected repeated flushes, got {state['stats']['flushes']}")
            if flushes and not state['stats']['stale_links']: diffs.append('expected a flush during a link target request (stale_links)')
        print(f"{program['name']} {' '.join(args)}: {'fail' if diffs else 'match'} {state and state['stats']} {'; '.join(diffs)[:300]}")
        self.report(ctx, label, diffs)

    def _big(self, ctx, run, label, count, block, load, full):
        program, result, end = add_chain(count, 2, step=0, load=load)
        args = [block]
        limit, span_limit = {0: ('debug.store.code_limit', 8 << 20), 1: ('debug.store.record_limit', 16 << 20)}[full]
        state, err = run(program['name'], program, args, {limit: span_limit, 'debug.run.watchdog': 60})
        diffs = [f'host error: {err}'] if state is None else ref.compare(result, [ref.num(v) for v in state['gpr']],
                 ref.num(state['rflags']), ref.num(state['rip']), state['memory'])
        if state is not None:
            st, filled = state['stats'], state['stats']['k1']['full']
            if state['stop'] != 'reached' or ref.num(state['rip']) != end: diffs.insert(0, f"stopped {state['stop']} at {state['rip']}")
            if st['flushes'] < 3 or not filled[full] or any(filled[k] for k in range(3) if k != full) or st['requests'] <= st['distinct']:
                diffs.append(f"expected flushes at a full {['code span', 'records span', 'index'][full]}: flushes {st['flushes']}, full {filled}, requests {st['requests']} for {st['distinct']} blocks")
            # The code span filled to its limit, within its last chunk (256 KiB: a placement that does not fit the
            # chunk's rest claims the next, which the limit refuses; `peak[0]` is a row offset: the region's head alias,
            # 2 MiB, comes first). The report has no peak of the store's records.
            if full == 0 and not span_limit - (256 << 10) <= st['k1']['peak'][0] - REGION_HEAD <= span_limit:
                diffs.append(f"expected the code span filled to its limit {span_limit}, peak {st['k1']['peak'][0] - REGION_HEAD}")
        print(f"{program['name']} {' '.join(args)}: {'fail' if diffs else 'match'} {state and {k: state['stats'][k] for k in ('requests', 'distinct', 'flushes')}} "
              f"{state and state['stats']['k1']['full']} {'; '.join(diffs)[:300]}")
        self.report(ctx, label, diffs)

    def _tiny(self, ctx, run, label):
        # A code cache smaller than the largest block is refused at setup.
        program, _, _ = add_chain(1, None)
        state, err = run('tiny-cache', program, ['--code-cache', '1'])
        ok = state is None and 'must hold the largest block' in err
        print(f"tiny-cache --code-cache 1: {'match' if ok else 'fail'} {err}")
        self.report(ctx, label, [] if ok else ['check failed (see the log)'])

    def _hot(self, ctx, run, label, args):
        # Linking (S2c): once a hot loop's edges are linked it runs without entering the resident, so N and 2N iterations
        # (N = 10^6) make the same number of resident entries (`blocks`) and linker entries. Dispatcher hits are not counted
        # (generated code writes no emulator data), so the loop's blocks must have no computed exit (`dispatch_exits` 0): with
        # equal resident and linker entries at N and 2N, every edge the loop repeats is then a direct branch.
        counts = []
        for trips in (10**6, 2 * 10**6):
            program, result, end = add_chain(3, trips)
            state, err = run(f'hot-{trips}', program, args)
            diffs = [f'host error: {err}'] if state is None else ref.compare(result, [ref.num(v) for v in state['gpr']],
                     ref.num(state['rflags']), ref.num(state['rip']), state['memory'])
            if state is not None:
                if state['stop'] != 'reached': diffs.insert(0, f"stopped {state['stop']} at {state['rip']}")
                st = state['stats']
                counts.append((st['blocks'], st['linker'], st['linked']))
                if st['dispatch_exits']:
                    diffs.append(f"{st['dispatch_exits']} computed exits: the loop could run through the dispatcher uncounted")
            print(f"{program['name']} {' '.join(args)}: {'fail' if diffs else 'match'} {state and state['stats']} {'; '.join(diffs)[:300]}")
            self.report(ctx, ' '.join([program['name'], *args]), diffs)
        ok = len(counts) == 2 and counts[0] == counts[1] and counts[0][2] > 0
        print(f"hot loop {' '.join(args)}: {'match' if ok else 'fail'} (resident entries, linker entries, linked) at N, 2N: {counts}")
        self.report(ctx, label, [] if ok else ['check failed (see the log)'])

    def _forged(self, ctx, run, label):
        # A literal exit whose RIP is none of its block's link targets (admission refuses this; the driver forges it after
        # admission) is refused at the reply, before the block is placed: its move must build its link point's target.
        program, _, _ = build(next(p for p in PROBES if p['name'] == 'split-body'))
        state, err = run('forged-exit', program, ['--forge-exit'])
        ok = state is not None and state['stop'] == 'resident' and state['reason'].startswith('bad_reply') and state['stats']['links'] == 0
        print(f"forged-exit: {'match' if ok else 'fail'} {state and state['stop']} {state and state['reason']}")
        self.report(ctx, label, [] if ok else ['check failed (see the log)'])

    def _tamper_offset(self, ctx, run, label):
        # Run-time tampering (driver options): what admission and the resident never produce must be caught. A host-supplied
        # link point outside its block is refused at placement; a corrupted linked word is refused by the host's self-check
        # after a run. (U3 undoes no link before a flush, so nothing reads a linked word back at run time: the per-vCPU
        # design's "corrupted before a flush, the unlink halts" has no successor, and the driver has no `--tamper word`.)
        flush_args = ['1', '--code-cache', '32768']
        program = add_chain(600, 3)[0]
        state, err = run('tamper-offset', program, flush_args + ['--tamper', 'offset'])
        ok = state is not None and state['tampered'] and state['stop'] == 'resident' and state['reason'].startswith('bad_reply')
        print(f"tamper offset: {'match' if ok else 'fail'} {state and state['stop']} {state and state['reason']} {err}")
        self.report(ctx, label, [] if ok else ['check failed (see the log)'])

    def _tamper_word(self, ctx, run, label, kind):
        small, _, _ = add_chain(3, 40)
        state, err = run(f'tamper-after-{kind}', small, ['--tamper-after', kind])
        ok = state is not None and state['tampered'] and state['stop'] == 'reached' and state['links_check'] != 'ok'
        print(f"tamper {kind} after the run: {'match' if ok else 'fail'} host self-check: {state and state['links_check']} {err}")
        self.report(ctx, label, [] if ok else ['check failed (see the log)'])

    def _cross(self, ctx, run, label, kind, tampered):
        # Split-check plan step A: a split block's probing stub, whose `adr` the resident re-points at the block's hot copy
        # (the loop's crossing store), aimed one word further after the run: the host's audit refuses it; untampered it
        # accepts the re-pointed word.
        cross = {'name': 'cross-loop', 'code': ref.assemble(f'mov rsi, {DATA + 0xffc:#x}\nmov ecx, 200\n1: mov [rsi], rax\n'
                                                              'add rax, 3\ndec ecx\njnz 1b').hex(),
                 'rip': CODE, 'gpr': gprs(), 'rflags': 0, 'memory': [{'addr': hex(DATA), 'data': '00' * 0x2000}]}
        state, err = run(f"cross-loop-{kind or 'untampered'}", cross, ['--tamper-after', kind] if kind else [])
        ok = state is not None and state['stop'] == 'reached' and state['tampered'] == tampered and (state['links_check'] != 'ok') == tampered
        print(f"tamper {kind} after a crossing loop: {'match' if ok else 'fail'} host self-check: {state and state['links_check']} {err}")
        self.report(ctx, label, [] if ok else ['check failed (see the log)'])

    def _untampered(self, ctx, run, label):
        state, err = run('untampered', add_chain(3, 40)[0], [])
        ok = state is not None and state['links_check'] == 'ok' and not state['tampered']
        print(f"untampered: {'match' if ok else 'fail'} {state and state['links_check']}")
        self.report(ctx, label, [] if ok else ['check failed (see the log)'])

    def _spin(self, ctx, run, label):
        # The watchdog stops a loop that never ends (no host exit after its first block; linked, it never leaves the code).
        spin = {'name': 'spin', 'code': ref.assemble('1: inc rax\njmp 1b').hex(), 'rip': CODE, 'gpr': gprs(), 'rflags': 0, 'memory': []}
        state, err = run('spin', spin, [], {'debug.run.watchdog': 0.3})
        # (One linker trip links the loop and it never exits again. U3 counts the words it patched: an exit with a
        # trampoline gets both its trampoline and its `svc` word, so `linked` is 1 or 2.)
        ok = state is not None and state['stop'] == 'watchdog' and state['stats']['linker'] == 1 and 1 <= state['stats']['linked'] <= 2
        print(f"spin (watchdog 0.3 s): {'match' if ok else 'fail'} {state and state['stop']} {state and state['stats']}")
        self.report(ctx, label, [] if ok else ['check failed (see the log)'])

    def _smc(self, ctx, run, label, program, expected_gpr, result, args):
        # Self-modifying code (S2e). Each program runs in the VM with its code pages writable (regions over the code holding
        # the same bytes, not compared: `writable_code`) and under pinned QEMU as is (its code is writable there): QEMU translates the
        # rewritten bytes, so ref.py's check that it translated exactly the supplied bytes cannot hold and is skipped for
        # these programs. Their last flag writers define all six arithmetic flags (or none is written), so all are compared.
        end = ref.num(program['rip']) + len(program['code']) // 2
        cover = writable_code(program)
        state, err = run(program['name'], {**program, 'memory': cover + program['memory']}, args)
        diffs = [f'host error: {err}'] if state is None else ref.compare(result, [ref.num(v) for v in state['gpr']],
                 ref.num(state['rflags']), ref.num(state['rip']), state['memory'][len(cover):])
        if state is not None and (state['stop'] != 'reached' or ref.num(state['rip']) != end):
            diffs.insert(0, f"stopped {state['stop']} {state['reason']} at {state['rip']}, end {end:#x}")
        # FEX's expected registers (RegData): a second reference.
        diffs += answers.derive(result, 'fex/' + ','.join(f'{r}={v:#x}' for r, v in sorted(expected_gpr.items())), lambda result: [
            f'{r}: FEX expects {v:#x}, qemu {result["qemu"]["gpr"][ref.REGS.index(r)]}'
            for r, v in expected_gpr.items() if ref.num(result['qemu']['gpr'][ref.REGS.index(r)]) != v])
        print(f"{program['name']} {' '.join(args)}: {'fail' if diffs else 'match'} {state and state['stats']} {'; '.join(diffs)[:300]}")
        self.report(ctx, label, diffs)
