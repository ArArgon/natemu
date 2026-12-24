"""FEX's 64-bit ASM suite through natemu's program driver: one check per test; `selftest`: synthetic programs, most of which
the judge must reject. The judge is tools/fexc/upstream_tests/run_asm.py's, whose docstring explains it."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import json
import types
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass

sys.path.insert(1, str(pathlib.Path(__file__).resolve().parents[2] / 'tools' / 'fexc' / 'upstream_tests'))
import run_asm as logic
from testkit import program_harness
from testkit.driver import Check, Driver, Group, Run


class FexAsm(Driver):
    @dataclass
    class Params:
        max_block: int = 0                      # block size limit in guest instructions; 0: none
        selftest: bool = False                  # run_asm.SELFTEST's programs instead of FEX's
        bits32: bool = False                    # FEX's 32-bit ASM suite (32Bit_ASM) in compat32 mode

    def groups(self, ctx, case):
        if case.params.selftest:
            yield Group('selftest', checks=tuple(logic.SELFTEST))
            return
        src = ctx.need('fex-asm')
        if case.params.bits32:
            src32 = src.parent / '32Bit_ASM'
            for path in logic.tests32(src32):
                yield Group(str(path.relative_to(src32)))
            return
        for path in logic.tests64(src):
            yield Group(str(path.relative_to(src)))

    def run(self, ctx, case, group):
        p = case.params

        def start(name, text):
            options = (*([p.max_block] if p.max_block else []), *program_harness.CODE_SHAPE)
            r = ctx.program(Run(name, text, options, deadline=120))
            return types.SimpleNamespace(returncode=r.status, stdout=r.stdout, stderr=r.stderr)

        if p.selftest:
            src = ctx.out / 'src'
            (src / 'Includes').mkdir(parents=True)
            for n, (t, _, _) in logic.SELFTEST.items(): (src / n).write_text(t)
        elif p.bits32:
            src = ctx.need('fex-asm').parent / '32Bit_ASM'
        else:
            src = ctx.need('fex-asm')
        known, disabled = logic.lists(src)
        one = lambda path: logic.one(start, src, ctx.out, path, known, disabled, False, bits32=p.bits32)
        if p.selftest:
            with ThreadPoolExecutor(4) as ex: results = list(ex.map(one, logic.tests64(src)))
            logic.judge_selftest(results, ctx.out)
            for row in json.loads((ctx.out / 'results.json').read_text())['results']:
                ctx.check(Check(row['name'], row['outcome'], row['diffs']))
            return
        r = one(src / group.name)
        diffs = [' '.join(x for x in (r.get('reason'), r.get('detail')) if x)] if r['outcome'] != 'pass' else []
        note = ', '.join(flag for flag in ('known_failure', 'disabled') if r[flag])      # in FEX's own lists
        ctx.check(Check(group.name, logic.OUTCOME[r['outcome']], diffs, note))
