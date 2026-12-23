"""Page faults inside loops against QEMU's signal context (S2d, I2). The cases, their references and the judge are
run_slice2_faults.py's, whose docstring explains them."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import functools
import json
from dataclasses import dataclass

import program_judge
from run_slice2_faults import answers, cases, compare_fault, expected_fault, gen, ref, reference
from testkit import program_harness
from testkit.driver import Check, Driver, Group, Run


class Slice2Faults(Driver):
    """One check per program and page mutation, at one block size per case."""
    @dataclass
    class Params:
        size: str = 'default'                   # instructions per block, or `default`: no cap
        corpus: str = ''                        # an input with programs.json; '': the generated corpus and its strides
        seed: int = 20261027
        count: int = 64

    @functools.cache
    def cases(self, ctx, corpus, seed, count):          # the same for every size
        programs = json.loads((ctx.need(corpus) / 'programs.json').read_text())['programs'] if corpus else \
            gen.corpus(seed, count) + gen.stride_corpus(seed)
        plan = cases(programs)
        jobs = [dict(p, name=name, faults={'protect': [{'addr': pg, 'mode': mode} for mode, pg in muts]}) for name, p, muts in plan]
        results = reference(jobs, ctx.out / 'ref')
        faulted = sum(1 for _, f in results if f['fault'])
        print(f'{len(plan)} cases ({len(programs)} programs); QEMU faulted in {faulted}, ran to the end in {len(plan) - faulted}', flush=True)
        return list(zip(plan, results))

    def groups(self, ctx, case):
        p = case.params
        for (name, program, muts), (want, info) in self.cases(ctx, p.corpus, p.seed, p.count):
            options = (*([] if p.size == 'default' else [p.size]), *program_harness.CODE_SHAPE)
            text = program_judge.description(program) + ''.join(f'{mode} {pg:#x}\n' for mode, pg in muts)
            yield Group(name, runs=(Run(name, text, options),), data=(name, program, muts, want, info))

    def judge(self, ctx, case, group, results):
        name, p, muts, want, info = group.data
        size, run = case.params.size, results[group.name]
        entry = {'case': name, 'size': size, 'qemu_fault': info['fault'], 'qemu_executed': info['executed_insns'], 'returncode': run.status, 'stderr': run.stderr[-500:]}
        if run.status != 0:
            entry['outcome'], diffs = 'fail', ['host error']
        else:
            out = run.report
            entry['vm'] = {k: out[k] for k in ('stop', 'reason', 'rip', 'rflags', 'gpr', 'fault', 'stats', 'frame_intact')}
            limit = program_judge.declared_limit(out)
            if limit:
                entry['outcome'], diffs = 'fail', [f'refused: {limit}']       # natemu runs every one of these programs
            else:
                if info['fault']:
                    expected, policy_diffs = answers.derive(want, f'expected_fault/{muts}', lambda w: expected_fault(p, muts, w))
                    # The same locked answer is reused across block sizes. Keep this run's diagnostics local.
                    diffs = list(policy_diffs)
                    if expected: diffs += compare_fault(expected, out, int(p.get('cpl', 3)))
                else:
                    diffs = [] if out['stop'] == 'reached' else [f"QEMU ran to the end; VM stopped {out['stop']} {out['reason']} at {out['rip']}"]
                diffs += ref.compare(want, [ref.num(v) for v in out['gpr']], ref.num(out['rflags']), ref.num(out['rip']), out['memory'])
                if not out['frame_intact']: diffs.append('FEX frame changed')
                entry['outcome'] = 'fail' if diffs else 'match'
        entry['diffs'] = diffs
        if entry['outcome'] != 'match':
            print(f"[{size}] {name}: {entry['outcome']} qemu={info['fault']} {'; '.join(diffs)[:300]} {entry['stderr'].strip()[-200:]}", flush=True)
        yield Check(name, entry['outcome'], entry['diffs'])
