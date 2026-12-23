"""FEX's 32-bit ASM suite, offline: one check per test, every reachable block compiled for 32-bit code and admitted by the
host with the code-shape check. The walk and the judge are tools/fexc/upstream_tests/run_asm.py's."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)

sys.path.insert(1, str(pathlib.Path(__file__).resolve().parents[2] / 'tools' / 'fexc' / 'upstream_tests'))
import run_asm as logic
from testkit.driver import Check, Driver, Group, build


def suite(ctx):
    return ctx.need('fex-asm').parent / '32Bit_ASM'


class FexAsm32(Driver):
    def groups(self, ctx, case):
        src = suite(ctx)
        tests = logic.tests32(src)
        if not tests: raise ValueError(f'no 32-bit ASM tests found under {src}')
        for path in tests:
            yield Group(str(path.relative_to(src)))

    def run(self, ctx, case, group):
        src = suite(ctx)
        objects = ctx.out / 'objects'
        objects.mkdir()
        results = [logic.compile32(ctx.need('fexc'), src, ctx.out, src / group.name, objects)]
        adm = logic.admit(build('natemu')[0], objects, results) if any(objects.glob('*.obj')) else None
        r, = results
        diffs = [f"{r.get('reason')} {r.get('detail', '')}"] if r['outcome'] != 'pass' else []
        if adm and adm.returncode and not diffs: diffs = [f'admit-corpus exited {adm.returncode}: {adm.stderr.strip()[-300:]}']
        ctx.check(Check(group.name, 'fail' if diffs else 'match', diffs,
                        f"{r['blocks']} blocks, {r['insns']} instructions translated, cuts {r['cuts']}"))
