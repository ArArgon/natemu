#!/usr/bin/env python3
"""Mixed resident vector loads and split atomics on adjacent pages, three vCPUs.

Writers flip all bits of unaligned qwords. Each
aligned eight-byte piece read by the crossing vector may see either generation,
but must never see a partially updated subset of the locked qword's bytes.
The vector covers the first writer's qword; a dword load beside it reads the
second's. The reader counts how often each changed between two of its loads:
every change is a flip that ran in between, so a run whose vCPUs did not
overlap fails instead of passing without a race.
"""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import pathlib
import sys
ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path[:0] = [str(ROOT / 'tools'), str(ROOT / 'tools/reference')]
import ref
from testkit import program_harness  # noqa: E402
from testkit.driver import Check, Driver, Group, Run
import asmcache  # noqa: E402
asmcache.install(ref)      # clang runs once per distinct text (tests/lib/asmcache.py)

DATA, FLAG, LOOPS = 0x200000, 0x203000, 20000
MIN_CHANGES = LOOPS // 100      # per writer; a writer that ran before or after the reader gives at most 1


def program():
    bodies, cpus = [], []
    for cpu in range(3):
        start = 0x110000 + 0x1000 * cpu
        if cpu < 2:
            operand = DATA + (0xfee if cpu == 0 else 0x100c)
            text = f'''lock or dword ptr [{FLAG:#x}], {1 << cpu}
wait: cmp dword ptr [{FLAG:#x}], 7
jne wait
mov ecx, {LOOPS * 2}
loop: lock xor qword ptr [{operand:#x}], -1
inc r13
loop loop
nop
'''
            code = ref.assemble(text)
            setup = ''
        else:
            text = f'''mov rax, cr0
bts rax, 18
mov cr0, rax
switch:
nop
lock or dword ptr [{FLAG:#x}], 4
wait: cmp dword ptr [{FLAG:#x}], 7
jne wait
mov ecx, {LOOPS}
loop:
vmovdqu ymm0, [{DATA + 0xfe8:#x}]
vmovq rax, xmm0
shr rax, 48
cmp eax, 0
je low_ok
cmp eax, 65535
jne bad
low_ok:
cmp eax, ebx
je low_same
inc r14
mov ebx, eax
low_same:
vpextrq rax, xmm0, 1
shl rax, 16
cmp rax, 0
je high_ok
cmp rax, -65536
jne bad
high_ok:
mov eax, dword ptr [{DATA + 0x1010:#x}]
cmp eax, 0
je second_ok
cmp eax, -1
jne bad
second_ok:
cmp eax, edx
je second_same
inc r15
mov edx, eax
second_same:
inc r13
loop loop
jmp done
bad:
mov r12d, 1
done:
nop
'''
            code, labels = ref.assemble(text, labels=True)
            setup = f'switch {start + labels["switch"]:#x} 3\nrflags 0x40002\nsse 1\nxcr0 7\n'
        bodies.append(f'body {start:#x} {code.hex()}')
        cpus.append(f'cpu\nrip {start:#x}\ncpl 0\nif 0\n{setup}')
    return '\n'.join([*bodies, f'memory {DATA:#x} ' + bytes(0x4000).hex(), *cpus]) + '\n'


def check(output):
    """The differences of one run's report."""
    errors, cpus = [], output['cpus']
    for i, c in enumerate(cpus):
        if c['stop'] != 'reached': errors.append(f'cpu{i} stop {c["stop"]}')
        if int(c['gpr'][12], 0): errors.append(f'cpu{i} saw partial locked value')
        want = LOOPS * 2 if i < 2 else LOOPS
        if int(c['gpr'][13], 0) != want: errors.append(f'cpu{i} incomplete iterations')
        if c['stats']['splits'] != want: errors.append(f'cpu{i} did not use resident completion for every access')
    for i, n in enumerate(changes(output)):
        if n < MIN_CHANGES: errors.append(f'cpu2 saw cpu{i} change its value {n} times (at least {MIN_CHANGES}): they did not overlap')
    image = bytes.fromhex(next(m['data'] for m in cpus[0]['memory'] if int(m['addr'], 0) == DATA))
    for offset in (0xfee, 0x100c):
        if image[offset:offset + 8] != bytes(8): errors.append(f'final counter {offset:x} not zero')
    return errors


def changes(output): return [int(output['cpus'][2]['gpr'][r], 0) for r in (14, 15)]


class VectorSplitSmp(Driver):
    def groups(self, ctx, case):
        for block in (None, 1):
            name = f'block-{block}'
            yield Group(name, runs=(Run(name, program(), (*program_harness.CODE_SHAPE, *([block] if block else [])), deadline=30),))

    def judge(self, ctx, case, group, results):
        r = results[group.name]
        errors = check(r.report) if r.report else [f'no output: {r.status} {r.stderr[-300:]}']
        note = f"completions {[c['stats']['splits'] for c in r.report['cpus']]}, changes {changes(r.report)}" if r.report else ''
        yield Check(group.name, 'fail' if errors else 'match', errors, note)
