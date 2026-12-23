#!/usr/bin/env python3
"""M1 checks: guest RAM of a run-time size, its top, the hole above it, placement across 0xA0000 (boot-features plan, M1).

    tools/natemu-test run tests/system -k m1       (driver `run_m1:M1`)

- `top`: at 4 MiB, 2 GiB and 3 GiB, every table and data page placed in RAM's last MiB (`--place`): a store and a load
  there complete and CR3 (read at CPL 0) lies in that MiB.
- `hole`: the first page above RAM (R, the start of the map's reserved range to 4 GiB) is a device page: an access
  there stops `unsupported_mmio` with status `unassigned` under `--strict-unassigned`, and reads all-ones, counted, without
  it (L3's rule, `hole-rule`); an `mmio` item on RAM's last page is refused by the driver.
- `legacy-around`: placing from 0x9e000 puts the tables at 0x9e000, 0x9f000, then above the legacy hole (CR3 = 0x9e000;
  the run completes).
- `legacy-*` (L3 + M1's patch: 0xA0000-0xFFFFF is not RAM): an unassigned page there reads all-ones (counted), a test
  device registers there, and an identity page there is refused by the driver.
- `xmc-high`: cross-modifying and self-modifying code in a code page near the top of RAM (`--place R - 1 MiB`, R =
  the launch's machine.ram, default 2 GiB: 0x7ff00000; the code page's mask word and its invalidation-record summary bits are the
  highest ones for that RAM). vCPU 1 rewrites the immediate
  of X (`mov esi, 1` -> 2) after a delay, then sets a flag; vCPU 0 runs X in a loop until it sees the flag, executes
  CPUID (serializing) and runs X once more: RSI must be 2. Alone: vCPU 0 runs X, rewrites it and runs it again: RSI 2.
  Block sizes default and 1.
- `high-ram` (the shadow-cost fix's arithmetic IPA, docs/work/shadow-fault-cost.md): at R = 3 GiB + 4 MiB, an
  identity space with words preloaded at 3 GiB - 4 KiB (low RAM's last page), 4 GiB (high RAM's first) and 4 GiB + 4 MiB -
  4 KiB (its last): each read back, then a store and a load at each. A shadow onto the wrong frame reads another word. Run
  as natemu runs by default and with `debug.memory.ram_ipa = "check"` (every arithmetic IPA also made by AT, a mismatch stops
  `ram_ipa`); when the launch sets `debug.memory.ram_ipa` already (the `m1-ram-ipa-off` case: every IPA by AT), once with it.

The case's parameter `only`: only the checks whose names start with one of these; one that selects no check fails."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
from testkit.driver import Check, Driver, Group, build  # noqa: E402
from testkit.launchfile import write  # noqa: E402
from dataclasses import dataclass, field  # noqa: E402
from testkit import launch, program_harness  # noqa: E402
import json, pathlib, sys, types

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path[:0] = [str(ROOT / 'tools'), str(ROOT / 'tools' / 'reference')]
import ref, asmcache  # noqa: E402
asmcache.install(ref)      # clang runs once per distinct text (tests/lib/asmcache.py)

MIB, GIB = 1 << 20, 1 << 30
CODE, X, FLAG, PEER = 0x100000, 0x100800, 0x300000, 0x101000


def gprs(values):
    g = [0] * 16
    for r, v in values.items(): g[r] = v
    return 'gpr ' + ' '.join(f'{v:#x}' for v in g)


def run(a, name, text, extra=(), sets=None, ram=None):
    """One run-program: `extra` its own options, `sets` ({key: value}) and `ram` (machine.ram) over the case's launch."""
    if a.only and not any(name.startswith(o) for o in a.only):
        return {'stop': 'skipped', 'reason': 'skipped'}  # (`--only`: no VM; `main` leaves the case out)
    settings = {**(sets or {}), **({'machine.ram': hex(ram)} if ram is not None else {})}
    r = program_harness.run_program(a, text, a.out / name, [hex(e) if isinstance(e, int) else e for e in extra], launch.sets(settings), timeout=600)
    return r.report if r.returncode == 0 else {'stop': 'driver', 'reason': r.stderr.strip().splitlines()[-1] if r.stderr.strip() else ''}


def first(out):
    return out['cpus'][0] if 'cpus' in out else out


def unassigned(out):
    c = first(out)
    return (c['stop'], c['reason'].split()[0], c.get('mmio', {}).get('status')) == ('resident', 'unsupported_mmio', 'unassigned')


def cases(a):
    asm = ref.assemble
    # mov [rbx], rax; mov rcx, [rbx]; mov rax, cr3
    store = asm('mov qword ptr [rbx], rax\nmov rcx, qword ptr [rbx]\nmov rax, cr3').hex()
    load_rdx = asm('mov eax, dword ptr [rdx + 8]').hex()
    other_device = lambda gpa: f'mmio 0x210000 {gpa:#x}\n'  # noqa: E731 (a registered device, so the run reports `mmio`)
    for ram in (4 * MIB, 2 * GIB, 3 * GIB):
        top = run(a, f'top-{ram:#x}', f'rip {CODE:#x}\nrflags 0x2\n{gprs({0: 0x1234, 3: 0x300000})}\ncode {store}\ncpl 0\nregion 0x300000 0x1000\n',
                  ['--place', ram - MIB], ram=ram)
        c = first(top)
        yield f'top-{ram:#x}', c['stop'] == 'reached' and int(c['gpr'][1], 0) == 0x1234 and ram - MIB <= int(c['gpr'][0], 0) < ram, c
        text = f'rip {CODE:#x}\nrflags 0x2\n{gprs({2: 0x200000})}\ncode {load_rdx}\nmmio 0x200000 {ram:#x} unassigned\n{other_device(ram + 0x10000)}'
        hole = run(a, f'hole-{ram:#x}', text, ['--strict-unassigned'], ram=ram)
        yield f'hole-{ram:#x}', unassigned(hole), first(hole)
        # L3: without the strict switch the page at R reads all-ones (the unassigned rule), counted.
        hole = first(run(a, f'hole-rule-{ram:#x}', text, ram=ram))
        yield f'hole-rule-{ram:#x}', (hole['stop'] == 'reached' and int(hole['gpr'][0], 0) == 0xffff_ffff
                                     and hole.get('unassigned_pages') == [{'page': f'{ram:#x}', 'reads': 1, 'writes': 0}]), hole
        inside = run(a, f'inside-{ram:#x}', f'rip {CODE:#x}\nrflags 0x2\ncode 90\nmmio 0x200000 {ram - 4096:#x} unassigned\n', ram=ram)
        yield f'inside-{ram:#x}', inside['stop'] == 'driver' and 'is guest RAM' in inside['reason'], inside
    out = run(a, 'legacy-around', f'rip {CODE:#x}\nrflags 0x2\n{gprs({0: 0x1234, 3: 0x300000})}\ncode {store}\ncpl 0\nregion 0x300000 0x1000\n',
              ['--place', 0x9_e000])
    c = first(out)
    yield 'legacy-around', c['stop'] == 'reached' and int(c['gpr'][0], 0) == 0x9_e000 and int(c['gpr'][1], 0) == 0x1234, c
    # L3 + M1: the legacy hole 0xA0000-0xFFFFF is not RAM: an unassigned page there reads all-ones (counted); a test device
    # registers there; an identity page in it is refused.
    out = first(run(a, 'legacy-unassigned', f'rip {CODE:#x}\nrflags 0x2\n{gprs({2: 0x200000})}\ncode {load_rdx}\nmmio 0x200000 0xe0000 unassigned\n'))
    yield 'legacy-unassigned', (out['stop'] == 'reached' and int(out['gpr'][0], 0) == 0xffff_ffff
                                and out.get('unassigned_pages') == [{'page': '0xe0000', 'reads': 1, 'writes': 0}]), out
    out = first(run(a, 'legacy-device', f'rip {CODE:#x}\nrflags 0x2\n{gprs({2: 0x200000})}\ncode {load_rdx}\nmmio 0x200000 0xb8000\nmemory 0x200008 78563412\n'))
    yield 'legacy-device', out['stop'] == 'reached' and int(out['gpr'][0], 0) == 0x1234_5678 and out['devices'][0]['reads'] == [1], out
    out = run(a, 'legacy-identity', f'identity\nrip {CODE:#x}\nrflags 0x2\ncode 90\nmemory 0xa0000 00\n')
    yield 'legacy-identity', out['stop'] == 'driver' and 'legacy hole' in out['reason'], out
    # Cross- and self-modifying code in a code page near the top of 2 GiB.
    x = asm('mov esi, 1\njmp r13').hex()
    c0 = asm(f'start:\nlea r13, [rip + back]\nmov rax, {X:#x}\njmp rax\nback:\ncmp byte ptr [{FLAG:#x}], 1\njne start\n'
             f'xor eax, eax\ncpuid\nlea r13, [rip + done]\nmov rax, {X:#x}\njmp rax\ndone:').hex()
    c1 = asm(f'mov ecx, 200000\nw:\ndec ecx\njnz w\nmov byte ptr [{X + 1:#x}], 2\nmov byte ptr [{FLAG:#x}], 1').hex()
    alone = asm(f'lea r13, [rip + once]\nmov rax, {X:#x}\njmp rax\nonce:\nmov byte ptr [{X + 1:#x}], 2\n'
                f'lea r13, [rip + done]\nmov rax, {X:#x}\njmp rax\ndone:').hex()
    space = f'body {X:#x} {x}\nmemory 0x100f00 00\nregion {FLAG:#x} 0x1000\n'
    high = program_harness.ram_bytes(a) - MIB
    # high-ram: low RAM's last page, high RAM's first and last (R = 3 GiB + 4 MiB), read, then written and read again.
    ram = 3 * GIB + 4 * MIB
    words = {3 * GIB - 4096: 0x1111_2222_3333_4444, 4 * GIB: 0x5555_6666_7777_8888, 4 * GIB + 4 * MIB - 4096: 0x9999_aaaa_bbbb_cccc}
    probe = ''.join(f'mov rbx, {at:#x}\nmov {r}, qword ptr [rbx]\nmov qword ptr [rbx + 8], rbx\nmov {s}, qword ptr [rbx + 8]\n'
                    for (at, r, s) in zip(words, ('r8', 'r9', 'r10'), ('r11', 'r12', 'r14')))
    text = 'identity\n' + f'rip {CODE:#x}\nrflags 0x2\ncode {asm(probe).hex()}\ncpl 0\n' + ''.join(
        f'memory {at:#x} {v.to_bytes(8, "little").hex()}\n' for at, v in words.items())
    modes = [None] if program_harness.setting(a, 'debug.memory.ram_ipa') else [None, 'check']
    for mode in modes:
        name = f'high-ram{"-" + mode if mode else ""}'
        c = first(run(a, name, text, sets={'debug.memory.ram_ipa': mode} if mode else None, ram=ram))
        got = [int(c['gpr'][k], 0) for k in (8, 9, 10, 11, 12, 14)] if c.get('stop') == 'reached' else None
        yield name, got == [*words.values(), *words], c
    for block in (None, 1):
        limit = [str(block)] if block else []
        out = run(a, f'xmc-high-{block}', f'body {CODE:#x} {c0}\nbody {PEER:#x} {c1}\n{space}cpu\nrip {CODE:#x}\nrflags 0x2\ncpl 0\n'
                  f'cpu\nrip {PEER:#x}\nrflags 0x2\ncpl 0\n', [*limit, '--place', high])
        ok = 'cpus' in out and all(c['stop'] == 'reached' for c in out['cpus']) and int(out['cpus'][0]['gpr'][6], 0) == 2
        yield f'xmc-high-{block}', ok, out.get('cpus', out)
        out = run(a, f'smc-high-{block}', f'body {CODE:#x} {alone}\n{space}rip {CODE:#x}\nrflags 0x2\ncpl 0\n', [*limit, '--place', high])
        c = first(out)
        yield f'smc-high-{block}', c['stop'] == 'reached' and int(c['gpr'][6], 0) == 2, c


def unmatched(only, ran):
    """The `--only` prefixes that selected none of the cases that ran: a renamed case must not pass by running nothing."""
    return [o for o in only or [] if not any(name.startswith(o) for name in ran)]


def kept(detail):
    """What a check's failure says of its run's report."""
    keep = {k: detail.get(k) for k in ('stop', 'reason', 'rip', 'mmio')} if isinstance(detail, dict) else [
        {k: c.get(k) for k in ('stop', 'reason', 'rip')} for c in detail]
    return keep


class M1(Driver):
    """One group per check (`high-ram` with `high-ram-check`): one run-program each."""

    @dataclass
    class Params:
        only: list = field(default_factory=list)        # only the checks whose names start with one of these

    def groups(self, ctx, case):
        only = case.params.only
        # `only` matches no name, so `run` starts no VM and `cases` still names every check.
        a = types.SimpleNamespace(only=['\0'], out=ctx.out, launch=write(case.launch.table, ctx.out / f'{case.name}-launch.toml'))
        names = [n for n, _, _ in cases(a) if not only or any(n.startswith(o) for o in only)]
        groups = {}
        for n in names: groups.setdefault('high-ram' if n == 'high-ram-check' else n, []).append(n)
        for name, checks in groups.items(): yield Group(name, checks=tuple(checks))
        for o in unmatched(only, names): yield Group(f'--only {o}', data='unmatched')

    def run(self, ctx, case, group):
        if group.data == 'unmatched':
            ctx.check(Check(group.name, 'fail', [json.dumps('no case has a name starting with this')])); return
        host, runtime = build('natemu')
        a = types.SimpleNamespace(only=list(group.checks), out=ctx.out, launch=ctx.launch_file, host=host, runtime=runtime,
                                  fexc=ctx.need('fexc'))
        for name, ok, detail in cases(a):
            if name in group.checks: ctx.check(Check(name, 'match' if ok else 'fail', [] if ok else [json.dumps(kept(detail))]))
