#!/usr/bin/env python3
"""Live copy-window development checks, using the production run-program coordinator.

Run from the retained source used to build HOST/RUNTIME. No builds or automatic retries.
Three VMs (N=1,2,4), at most 120 seconds each. These are exploratory checks, not performance evidence.
HLT/AP, high RAM, device reset/IRQ and compiler-timeout cases are outside this first slice.
io_windows.py is its driver (tests/io/family.toml, suite io-windows).
"""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import json
import pathlib
import sys

from io_common import ROOT
sys.path.insert(0, str(ROOT / 'tools' / 'reference'))
import ref  # noqa: E402
from window_program import BASE, CODE, FUNCTION, STACK, cache_preservation_errors


def fixture(n, work):
    memory = bytearray(0x308)
    memory[0x3c:0x44] = b'\x55' * 8
    lines = ['identity', f'body {FUNCTION:#x} b801000000c3',
             f'memory {BASE:#x} {memory.hex()}']
    for v in range(n):
        assembly = f'''mov rdi, {BASE:#x}
again:
    lock not qword ptr [rdi + 0x3c]
    inc qword ptr [rdi + {0x100 + 8 * v:#x}]
    mov rax, {FUNCTION:#x}
    call rax
    mov qword ptr [rdi + {0x200 + 8 * v:#x}], rax
    cmp byte ptr [rdi], 0
    je again
    nop
'''
        (work / f'cpu-{v}.asm').write_text('.intel_syntax noprefix\n' + assembly)
        code = ref.assemble(assembly)
        lines += [f'body {CODE + v * 0x1000:#x} {code.hex()}', f'region {STACK + v * 0x1000:#x} 0x1000']
    for v in range(n):
        regs = [0] * 16
        regs[4] = STACK + v * 0x1000 + 0xff0
        lines += ['cpu', f'rip {CODE + v * 0x1000:#x}', 'gpr ' + ' '.join(hex(r) for r in regs),
                  'cpl 0', 'rflags 0x2', 'if 0']
    (work / 'program.txt').write_text('\n'.join(lines) + '\n')


def judge_run(n, preserve_code, returncode, timed_out, stderr, stdout):
    errors = []
    if timed_out or returncode != 0: errors.append('VM did not exit successfully')
    expected = f'teardown: vcpus {n} joined {n} destroyed {n} vm_destroy 0 children none'
    if expected not in stderr.splitlines(): errors.append('missing clean teardown')
    try:
        report = json.loads(stdout)
        cpus, io = report['cpus'], report['io_windows']
        if preserve_code: errors.extend(cache_preservation_errors(cpus, ordinary_writes=True))
        if len(cpus) != n: errors.append('wrong participant count')
        for v, cpu in enumerate(cpus):
            if cpu['stop'] != 'reached': errors.append(f'CPU {v} did not reach fixture end')
            if cpu['stats']['splits'] <= 0: errors.append(f'CPU {v} did not exercise split accesses')
        if io['snapshots'] != 64 or io['windows'] < 68: errors.append('insufficient live windows')
        if not io['ordered_overlap'] or io['code_observed'] != 2: errors.append('overlap or code patch failed')
        before, after = io['progress_before'], io['progress_after']
        if len(before) != n or len(after) != n or any(b <= a for a, b in zip(before, after)):
            errors.append('missing per-CPU progress')
    except (ValueError, KeyError, TypeError) as error:
        errors.append(f'invalid driver report: {error}')
    return errors
