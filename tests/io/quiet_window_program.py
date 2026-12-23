"""The quiet-window program: guest code, page table and data the copy window rewrites while every vCPU runs."""
import json
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E402,F401
import ref

A, B = 0x1122334455667788, 0x8877665544332211
BASE, FUNCTION, PTE = 0x200000, 0x110000, 0x503000
MARKER = 0x7175696574000000


def word(b, i, n): b[i:i + 8] = n.to_bytes(8, 'little')


def fixture(work):
    pml4, pdpt, pd, pt, apic = [bytearray(4096) for _ in range(5)]
    word(pml4, 0, 0x501003); word(pdpt, 0, 0x502003); word(pdpt, 3 * 8, 0x504003)
    word(pd, 0, PTE | 3); word(pd, 8, 0x200083); word(pd, 16, 0x400083)
    for i in range(512): word(pt, i * 8, i * 4096 | 3)
    word(pt, 0, 0x1000000 | 0x103)  # Global data route, independent of patched code page.
    word(apic, ((0xfee00000 >> 21) & 511) * 8, 0xfee00083)
    idt = bytearray(4096); target = 0x120000
    word(idt, 0x40 * 16, (target & 0xffff) | 8 << 16 | 0x8e << 40 | (target >> 16 & 0xffff) << 48)
    word(idt, 0x40 * 16 + 8, target >> 32)
    memories = [(BASE, bytes(64)), (0x400000, idt), (0x401000, (4095).to_bytes(2, 'little') + (0x400000).to_bytes(8, 'little')),
                (0x500000, pml4), (0x501000, pdpt), (0x502000, pd), (PTE, pt), (0x504000, apic),
                (0x1000000, A.to_bytes(8, 'little')), (0x1010000, B.to_bytes(8, 'little'))]
    handler = '''push rax
inc r10
mov eax, 0xfee000b0
mov dword ptr [rax], 0
pop rax
iretq
'''
    (work / 'handler.asm').write_text('.intel_syntax noprefix\n' + handler)
    lines = ['identity', f'body {FUNCTION:#x} b801000000c3', f'body {target:#x} {ref.assemble(handler).hex()}',
             'mmio 0xfee00000 0xfee00000 unassigned']
    lines += [f'memory {at:#x} {bytes(data).hex()}' for at, data in memories]
    ends = []
    for v in range(2):
        assembly = f'''mov rsp, {0x300ff0 + v * 0x1000:#x}
mov rdi, {BASE + v * 32:#x}
lidt [0x401000]
mov rax, cr4
or eax, 0x80
mov cr4, rax
mov eax, 0x500000
mov cr3, rax
xor eax, eax
mov r14, [rax]
mov eax, {FUNCTION:#x}
call rax
mov r12, rax
mov r15, {MARKER + v:#x}
mov [rdi], r14
mov [rdi + 8], r12
mov [rdi + 16], r15
sti
hlt
xor eax, eax
invlpg [rax]
mov r13, [rax]
mov eax, {FUNCTION:#x}
call rax
mov r11, rax
nop
'''
        (work / f'cpu-{v}.asm').write_text('.intel_syntax noprefix\n' + assembly)
        code = ref.assemble(assembly); start = 0x100000 + v * 0x1000; ends.append(start + len(code))
        lines += [f'body {start:#x} {code.hex()}', f'region {0x300000 + v * 0x1000:#x} 0x1000']
    for v in range(2): lines += ['cpu', f'rip {0x100000 + v * 0x1000:#x}', 'cpl 0', 'rflags 0x2', 'if 0', 'svr 0x1ff']
    (work / 'program.txt').write_text('\n'.join(lines) + '\n')
    config = {'cpus': 2, 'ram': 0x4000000, 'global_va': 0, 'old_physical': 0x1000000, 'new_physical': 0x1010000,
              'pte': PTE, 'cached_function': FUNCTION, 'warm_proof': BASE, 'ends': ends, 'wake_vector': 0x40}
    (work / 'fixture.json').write_text(json.dumps(config, indent=2) + '\n'); return config
