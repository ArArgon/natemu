"""The low memory of a machine as the EFI shell prints it (`dmem`, `memmap`), and what the interrupt 10h handler in it answers: run_fw_shell.py's
checks of the legacy video helper (crates/host/src/boot/legacy_video.c). `call` executes the handler's 16-bit code here, as Windows 7 does in the
emulator of its hal.dll: natemu itself never runs it (docs/design/interpreter.md lists the 16-bit instructions natemu has; INT and IRET are not among them)."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import re
import struct

ROM = 0xC0000
MODE = 0xF1                                     # the one mode the handler offers
DMEM = re.compile(r'^\s*([0-9A-F]{8,16}): ((?:[0-9A-F]{2}[ -]+){1,16})', re.M)
MEMMAP = re.compile(r'^(\w+)\s+([0-9A-F]{16})-([0-9A-F]{16})\s+[0-9A-F]{16}\s+[0-9A-F]{16}', re.M)
COMMANDS = {f'dmem {ROM:X} 400': DMEM, 'dmem 0 80': DMEM, 'memmap': MEMMAP}     # typed in the shell, and what an answer has


def memory(text: str) -> dict:
    """{address: byte} of every dump `dmem` printed."""
    return {int(at, 16) + i: int(b, 16) for at, row in DMEM.findall(text) for i, b in enumerate(re.findall('[0-9A-F]{2}', row))}


def call(mem: dict, ax: int, bx: int = 0, cx: int = 0) -> tuple:
    """INT 10h with ES:DI = 2000:0000: the registers after it, and the bytes the handler stored at ES:DI. Any instruction but those a handler
    this small needs is an error."""
    buffer = 0x20000
    mem = dict(mem)
    r = [ax, cx, 0, bx, 0x1000, 0, 0x1234, 0]   # AX CX DX BX SP BP SI DI
    ip, cs = struct.unpack('<HH', bytes(mem[0x40 + i] for i in range(4)))
    ds, stack, zero, carry = 0x3000, [], False, False

    def compare(a: int, b: int):
        nonlocal zero, carry
        zero, carry = a == b, a < b
    for _ in range(1000):
        def code(n: int, signed: bool = False) -> int:
            nonlocal ip
            at, ip = ip, ip + n
            return int.from_bytes(bytes(mem[cs * 16 + at + i] for i in range(n)), 'little', signed=signed)
        op = code(1)
        if op == 0xCF:                          # iret, with nothing of the handler's left on the stack
            assert not stack, f'iret with {len(stack)} words on the stack'
            assert ds == 0x3000, 'DS is not restored'
            return dict(zip(('ax', 'cx', 'dx', 'bx', 'sp', 'bp', 'si', 'di'), r)), bytes(mem.get(buffer + i, 0) for i in range(256))
        if op == 0x3D: compare(r[0], code(2))
        elif op == 0x3C: compare(r[0] & 0xFF, code(1))
        elif op == 0x84 and code(1) == 0xE4: compare(r[0] >> 8, 0)
        elif op in (0x74, 0x75, 0x76, 0xEB):
            to = code(1, signed=True)
            if {0x74: zero, 0x75: not zero, 0x76: zero or carry, 0xEB: True}[op]: ip += to
        elif 0xB8 <= op <= 0xBF: r[op - 0xB8] = code(2)
        elif op == 0xB0: r[0] = r[0] & 0xFF00 | code(1)
        elif 0x50 <= op <= 0x57: stack.append(r[op - 0x50])
        elif 0x58 <= op <= 0x5F: r[op - 0x58] = stack.pop()
        elif op in (0x0E, 0x1E): stack.append(cs if op == 0x0E else ds)
        elif op == 0x1F: ds = stack.pop()
        elif op == 0x31 and code(1) == 0xF6: r[6] = 0
        elif op == 0x81:
            what, value = code(1), code(2)
            if what & 0xF8 == 0xE0: r[what & 7] &= value
            elif what & 0xF8 == 0xF8: compare(r[what & 7], value)
            else: raise ValueError(f'81 {what:02X} at {cs:X}:{ip:X}')
        elif op == 0xFC: pass
        elif op == 0xF3 and code(1) == 0xA5:    # rep movsw
            for i in range(2 * r[1]): mem[buffer + r[7] + i] = mem[ds * 16 + r[6] + i]
            r[6], r[7], r[1] = r[6] + 2 * r[1], r[7] + 2 * r[1], 0
        else: raise ValueError(f'instruction {op:02X} at {cs:X}:{ip - 1:X}')
    raise ValueError('the handler does not return')


def far(mem: dict, block: bytes, at: int) -> int:
    off, seg = struct.unpack_from('<HH', block, at)
    return seg * 16 + off


def differences(text: str, legacy_video: bool, display: int | None) -> list:
    """What the three commands' answers in `text` show that they should not: with the helper, its handler, the vector, the handler's answers for
    the display's frame buffer at `display`, and page 0 taken; without it, none of that."""
    mem = memory(text)
    ranges = [(kind, int(a, 16), int(b, 16) + 1) for kind, a, b in MEMMAP.findall(text)]
    if not {*range(ROM, ROM + 0x400), *range(0x80)} <= mem.keys(): return ['`dmem` did not show C0000H-C03FFH and 0-7FH']
    first = next((r for r in ranges if r[1] == 0), None)
    if not first: return [f'`memmap` lists nothing at address 0: {ranges[:3]}']
    vector = struct.unpack('<HH', bytes(mem[0x40 + i] for i in range(4)))
    sign = bytes(mem[ROM + i] for i in range(4))
    if not legacy_video:
        return [f'without the helper: {what}' for what, there in (
            (f'interrupt 10h leads to {vector[1]:X}:{vector[0]:X}', vector[1] == ROM >> 4), (f'{sign} at C0000H', sign == b'VESA'),
            (f'page 0 is taken: {first}', first[0] != 'Available')) if there]
    d = []
    if first != ('BS_Code', 0, 0x1000): d.append(f'the memory map starts with {first}, not with page 0 taken')
    if not any(r[1] == 0x1000 for r in ranges): d.append('the memory map lists nothing after page 0')
    if vector[1] != ROM >> 4: return [*d, f'interrupt 10h leads to {vector[1]:X}:{vector[0]:X}, not into C0000H']
    try:
        r, info = call(mem, 0x4F00)
        modes = far(mem, info, 0x0E)
        listed = [mem[modes + i] | mem[modes + i + 1] << 8 for i in (0, 2)]
        if (r['ax'], info[:4], listed) != (0x004F, b'VESA', [MODE, 0xFFFF]): d.append(f"function 4F00H: AX {r['ax']:04X}, {info[:4]}, modes {listed}")
        r, info = call(mem, 0x4F01, cx=0x4000 | MODE)
        shape = struct.unpack_from('<HHH', info, 0x10) + (info[0x19], struct.unpack_from('<I', info, 0x28)[0])
        if (r['ax'], shape) != (0x004F, (4096, 1024, 768, 32, display)):
            d.append(f"function 4F01H: AX {r['ax']:04X}, pitch, width, height, bits and address {shape}; the display is at {display}")
        for what, args, want in (('4F01H for another mode', (0x4F01, 0, 0x112), 0x014F), ('4F02H', (0x4F02, 0x4000 | MODE), 0x004F),
                                 ('4F02H for another mode', (0x4F02, 0x112), 0x014F), ('an unknown function', (0x4F10,), 0x014F)):
            r, _ = call(mem, *args)
            kept = tuple(r[k] for k in ('bx', 'cx', 'sp', 'si', 'di')) == ((args + (0, 0))[1], (args + (0, 0))[2], 0x1000, 0x1234, 0)
            if r['ax'] != want or not kept: d.append(f'{what}: {r}, expected AX {want:04X} and the rest as it was')
        if (r := call(mem, 0x4F03)[0])['ax'] != 0x004F or r['bx'] != 0x4000 | MODE: d.append(f'function 4F03H: {r}')
    except (AssertionError, KeyError, IndexError, ValueError) as e: d.append(f'the handler: {type(e).__name__}: {e}')
    return d
