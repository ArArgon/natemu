"""A program that takes a fault on a guest state page's linear alias, and the judge of the state it leaves."""
import struct
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E402,F401
ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path[:0] = [str(ROOT / 'tools'), str(ROOT / 'tools' / 'reference'), str(ROOT / 'tools' / 'bench' / 'smp')]
import ref

CODE, DATA, HIGH = 0x100000, 0x200000, 0xffff800000200000
FRAME, MASK = 0xffff400000001000, (1 << 64) - 1


VALUE = 0x123456789abcdef0
PREFIX = f'fninit\nfld qword ptr [{DATA + 0x180:#x}]\nvmovdqu ymm1, [{DATA + 0x100:#x}]\n'
STATE = ('gpr', 'rflags', 'xmm', 'ymmh', 'mxcsr', 'x87', 'memory')


def description(c, cpl, prefix_only=False):
    regs = [0x1122334455667788, 0xaa, 0x5566778899aabbcc, VALUE, DATA + 0x1f00, DATA,
            DATA + 0x100, DATA, *range(8, 16)]
    for r, value in c['regs'].items():
        regs[r] = value
    raw = bytearray(0x2000)
    raw[:8] = VALUE.to_bytes(8, 'little')
    raw[0x100:0x120] = bytes(range(32))
    raw[0x180:0x188] = struct.pack('<d', 1e300)  # a faulting f32 store must not publish overflow/inexact
    head = ref.assemble(PREFIX)
    code = head + (b'' if prefix_only else ref.assemble(c['insn']))
    lines = [f'rip {CODE:#x}', f'cpl {cpl}', f'rflags {c.get("flags", 0xad7):#x}', 'sse 1', 'xcr0 7', 'ne 1',
             'gpr ' + ' '.join(hex(r) for r in regs), f'code {code.hex()}', f'memory {DATA:#x} {raw.hex()}']
    lines += [f'memory {a:#x} {b.hex()}' for a, b in c.get('memory', [])]
    lines += c.get('setup', [])
    return '\n'.join(lines) + '\n', CODE + len(head), CODE + len(code)


def memory(got, address, size):
    for m in got['memory']:
        start = ref.num(m['addr'])
        data = bytes.fromhex(m['data'])
        if start <= address and address + size <= start + len(data):
            return data[address - start:address - start + size]
    raise ValueError(f'missing output memory at {address:#x}')


def judge(c, before, got, fault_rip, end):
    errors = []
    if c['fault'] is not None:
        want = [c['fault'], 0, 0, fault_rip]
        if got['stop'] != 'guest_fault' or list(map(ref.num, got.get('fault', []))) != want:
            errors.append(f'fault {got["stop"]} {got.get("fault")}, expected {want}')
    elif got['stop'] != 'reached' or ref.num(got['rip']) != end:
        errors.append(f'completion {got["stop"]} at {got["rip"]}, expected {end:#x}')
    if not got.get('frame_intact', False):
        errors.append('frame sentinel changed')
    if c['fault'] is not None or c.get('unchanged'):
        errors += [f'{key} changed' for key in STATE if got.get(key) != before.get(key)]
    else:
        # All successful controls are moves/REP moves or state reads: only the
        # explicitly named destination registers/bytes may change, never flags.
        errors += [f'{key} changed' for key in STATE if key not in ('gpr', 'memory') and got.get(key) != before.get(key)]
        regs = list(map(ref.num, before['gpr']))
        for r, value in c.get('wantregs', {}).items():
            regs[r] = value
        if list(map(ref.num, got['gpr'])) != regs:
            errors.append('unexpected register effect')
        changes = [(a, v.to_bytes(n, 'little')) for a, n, v in c.get('wantmem', [])] + c.get('wantbytes', [])
        expected = [dict(m) for m in before['memory']]
        for address, value in changes:
            for m in expected:
                base = ref.num(m['addr'])
                raw = bytearray.fromhex(m['data'])
                if base <= address and address + len(value) <= base + len(raw):
                    raw[address - base:address - base + len(value)] = value
                    m['data'] = raw.hex()
                    break
            else:
                errors.append(f'expected destination {address:#x} is not captured')
        if got['memory'] != expected:
            errors.append('unexpected memory effect')
    for r, value in c.get('wantregs', {}).items():
        if ref.num(got['gpr'][r]) != value:
            errors.append(f'register {ref.REGS[r]} != {value:#x}')
    for address, size, value in c.get('wantmem', []):
        if memory(got, address, size) != value.to_bytes(size, 'little'):
            errors.append(f'memory {address:#x} != {value:#x}')
    for address, value in c.get('wantbytes', []):
        if memory(got, address, len(value)) != value:
            errors.append(f'memory {address:#x} differs')
    return errors
