#!/usr/bin/env python3
"""QEMU's answers for the K1 programs that run_k1.py judges by a static expectation (tests/system/k1_expected.py).

The driver K1Reference: one check per program and CPU count. Seeding only (`seed_only` cases `k1-qemu-reference-<program>`; TESTKIT_SEED_ANSWERS=1, so NATEMU_ANSWERS=seed): each
program at each CPU count runs on the pinned QEMU (smp.run_image), exactly the image tests/system/test_k1_expected.py
builds, and its answer is recorded under the key that test looks up. The answer is also compared with the static
expectation: a difference fails the case, since it would be a real difference between the expectation and QEMU.
Then `natemu-test lock tests/system --from-run RUN1 RUN2` and `crosscheck.py take tests/system k1 --from-run RUN1 RUN2`
(docs/dev/testing.md, "Seeding and locks"). Without seeding the script refuses: no ordinary run starts QEMU."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import sys
from dataclasses import dataclass, field

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path[:0] = [str(ROOT / 'tools'), str(ROOT / 'tools' / 'reference'), str(ROOT / 'tools' / 'bench' / 'smp')]
from testkit.driver import Check, Driver, Group  # noqa: E402
import smp  # noqa: E402
import k1_expected as E, k1_programs  # noqa: E402


def program_of(name, n, k):
    """The program the unit test and run_k1 build for `name` (`adv-` + name: an adversarial one) at n CPUs."""
    return k1_programs.adv_program(name[4:], n) if name.startswith('adv-') else k1_programs.program(name, n, k)


def select(programs, k=50):
    """The K1 programs to seed: all of k1_expected.names(), or the named ones (an unknown name is an error)."""
    names = E.names(k)
    if not programs: return names
    unknown = [p for p in programs if p not in names]
    if unknown: raise SystemExit(f'not a statically expected K1 program: {", ".join(unknown)} (k1_expected.names())')
    return [x for x in names if x in programs]


def seed_one(name, n, k, stub, work):
    """Run `name` at n CPUs on QEMU, record the answer, compare with the expectation: the list of problems."""
    prog = program_of(name, n, k)
    img = smp.build_image(prog, stub)
    rc, err, dump, _ = smp.run_image(prog, img, work)
    if rc != 0 and not dump: return [f'QEMU exit {rc}, no dump: {err.strip()[-200:]}']
    try: ref = smp.parse_dump(prog, dump)
    except ValueError as e: return [f'QEMU exit {rc}: {e}']
    return smp.compare(prog, E.expected(name, n, k, prog), ref)    # seed mode: records the answer (answers.system_compare)


def require_seeding():
    import answers
    if answers.mode() != 'seed':
        sys.exit('run_k1_reference.py records QEMU answers: run it seeding (TESTKIT_SEED_ANSWERS=1 tools/natemu-test run -k k1-qemu-reference)')


class K1Reference(Driver):
    @dataclass
    class Params:
        programs: list | None = None            # only these programs; None: all of them
        cpus: list = field(default_factory=lambda: [1, 2, 3, 4])
        k: int = 50

    def groups(self, ctx, case):
        p = case.params
        for name in select(p.programs, p.k):
            for n in p.cpus: yield Group(f'{name}@{n}', data=(name, n))

    def run(self, ctx, case, group):
        require_seeding()
        name, n = group.data
        problems = seed_one(name, n, case.params.k, smp.build_stub(ctx.out / 'stub'), ctx.out / 'qemu')
        ctx.check(Check(group.name, 'fail' if problems else 'match', problems, 'differs from the expectation' if problems else 'recorded, equal to the expectation'))
