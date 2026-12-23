"""MXCSR.DE per SSE form (I5a). The cases and the judging rule are run_i5a_de.py's, whose docstring explains them."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import json
import struct
from dataclasses import dataclass

import program_judge
from run_i5a_de import D, FORMS, cases, dev, mx_of, ref, vec
from testkit import program_harness
from testkit.driver import Check, Driver, Group, Run


class I5aDe(Driver):
    """One natemu-host run holds every case: one group, one check per case."""
    @dataclass
    class Params:
        max_block: int = 0                      # instructions per block; 0: no cap

    def groups(self, ctx, case):
        yield Group('i5a-de', checks=tuple(c[0] for c in cases()))

    def failed(self, ctx, group, why):
        """The run gave nothing to judge: every case fails."""
        for name in group.checks: ctx.check(Check(name, 'fail', [why]))

    def run(self, ctx, case, group):
        cs = cases()
        mem, lines = bytearray(0x40 * len(cs) + 0x40), []
        for i, (name, text, x, y, mx, _, _) in enumerate(cs):
            base = 0x40 * i
            mem[base:base + 16], mem[base + 16:base + 32] = vec(32 if len(x) == 4 else 64, x), vec(32 if len(y) == 4 else 64, y)
            struct.pack_into('<I', mem, base + 32, mx)
            for tag, at in (('@mid', 40), ('@tmp', 48), ('@y1', 24), ('@mx', 32)): text = text.replace(tag, str(D + base + at))
            lines += [f'ldmxcsr dword ptr [{D + base + 32}]', f'movdqu xmm1, xmmword ptr [{D + base}]',
                      f'movdqu xmm2, xmmword ptr [{D + base + 16}]'] + text.split('\n') + [f'stmxcsr dword ptr [{D + base + 36}]']
        code = ref.assemble('\n'.join(lines + ['hlt']))
        desc = f"rip 0x100000\nrflags 0x2\ngpr {' '.join(['0x0'] * 4 + ['0x301000'] + ['0x0'] * 11)}\ncode {code.hex()}\nmemory {D:#x} {mem.hex()}\nsse 1\n"
        mb = case.params.max_block
        run = ctx.program(Run('i5a-de', desc, ((str(mb),) if mb else ()) + tuple(program_harness.CODE_SHAPE)))
        if run.status != 0: return self.failed(ctx, group, f'driver: {run.stderr[-500:]}')
        d = run.report; got = bytes.fromhex(d['memory'][0]['data'])
        if not program_judge.at_hlt(d, 0x100000 + len(code) - 1): return self.failed(ctx, group, f"stopped {d['stop']} {d['reason']} at {d['rip']}")
        counts, results = dev.Counts(), []
        for i, (name, text, x, y, mx, de, mid) in enumerate(cs):
            out = struct.unpack_from('<I', got, 0x40 * i + 36)[0]
            m = mx_of(mx, de)
            kind, why = dev.mxcsr_verdict(m, d, (mx & ~2) | out & 2)      # DE only
            counts.add(kind, m['tag'])
            results.append({'case': name, 'mxcsr_in': hex(mx), 'mxcsr_out': hex(out), 'de_expected': de, 'tag': m['tag'], 'outcome': kind, 'ok': kind != 'fail'})
            if kind == 'fail': print('MISMATCH', name, f'MXCSR {out:#x}, DE expected {de}' + (f': {why}' if why else ''))
            if mid is not None:   # the STMXCSR in the middle of a sequence (expected DE clear: no deviation applies)
                got_mid = struct.unpack_from('<I', got, 0x40 * i + 40)[0]
                kind, why = dev.mxcsr_verdict(mx_of(mx, mid), d, (mx & ~2) | got_mid & 2)
                counts.add(kind, None)
                if kind == 'fail': print('MISMATCH', name, '(STMXCSR in the middle)', f'MXCSR {got_mid:#x}, DE expected {mid}' + (f': {why}' if why else ''))
                bad_mid = kind == 'fail'
                results[-1]['mid_ok'] = not bad_mid
        dev.write_results(ctx.out / 'results.json', results)
        print(f"afp {d.get('afp')}, fp {d.get('fp')}: " + counts.line().replace('cases,', f'cases ({len(FORMS)} forms),', 1))
        for e in json.loads((ctx.out / 'results.json').read_text())['results']: ctx.check(Check(e['name'], e['outcome'], e['diffs']))
