"""The M2 programs compared with QEMU (run_m2.py describes them): PAT, MTRR and uncached accesses."""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E402,F401
ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path[:0] = [str(ROOT / 'tools'), str(ROOT / 'tools' / 'reference'), str(ROOT / 'tools' / 'bench' / 'smp')]
import programs as P
from models import cpu_profile

UC, WC, WT, WP, WB, UCM = 0, 1, 4, 5, 6, 7


PAT_RESET, PAT_LINUX = 0x0007_0406_0007_0406, 0x0407_0506_0007_0106   # Table 14-12; K mm/pat/memtype.c:344


# The firmware's MTRR state for the VM's guest RAM (the launch's machine.ram; `set_ram`, from main, follows it; default 2 GiB).
FIRMWARE = cpu_profile.load().mtrr_state(2 << 30)


def bits(index, large=False):
    """PWT (3), PCD (4) and PAT (7 in a PTE, 12 in a 2 MiB PDE) selecting PAT entry `index`."""
    return (index & 1) << 3 | (index >> 1 & 1) << 4 | (index >> 2) << (12 if large else 7)


def wrmsr(index, value): return P.msr_write(index, f'{value:#x}')


T = lambda i, k: P.SYS_D(i) + 0x8000 + 0x1000 * k       # CPU i's eight test pages (identity-mapped frames)
ALIAS = 0x40_0000                                       # linear 2 MiB region of table A's PD entry 2 -> frame 0x200000
MTRR_RANGES = [(0x208, UC), (0x20a, WC), (0x20c, WT), (0x20e, WP)]   # variable ranges 4..7 over pages 0..3
MTRR_MASK = 0xff_fffc_f800                              # 4 KiB, bits 17:16 ignored (every CPU's page k), V


def access(a, tag):
    """Data accesses of every kind at linear `a`, then a call to the code at a + 0xf00 (`add r11, k; jmp r13`)."""
    return (f'    mov rbx, {a:#x}\n    mov rax, [rbx]\n    add r8, rax\n    mov [rbx + 8], r8\n    lock xadd [rbx + 16], r8\n'
            f'    xchg [rbx + 24], r9\n    add r9, r8\n    movnti [rbx + 32], r9\n    sfence\n    clflush [rbx + 40]\n    clflushopt [rbx + 41]\n    clwb [rbx + 42]\n'
            f'    lea rdi, [rbx + 0x40]\n    mov ecx, 32\n    mov eax, 0x5a\n    rep stosb\n    lea rsi, [rbx + 0x38]\n    lodsq\n'
            f'    add r10, rax\n    mfence\n    add r10, [rbx + 0x800]\n    inc qword [rbx + 0x808]\n'
            f'    lea r13, [rel .r{tag}]\n    mov rax, {a + 0xf00:#x}\n    jmp rax\n.r{tag}:\n')


def pat_body(i):
    ta, out = P.SYS_T(i, 0), wrmsr(0x277, PAT_LINUX)
    out += ''.join(access(T(i, k), f'a{k}') for k in range(8))
    # PWT|PCD in the PML4E, PDPTE and PDE above the pages and in CR3: the walk reads the tables with those types; the
    # pages keep their own.
    out += (f'    or qword [{ta:#x}], 0x18\n    or qword [{ta + 0x1000:#x}], 0x18\n    or qword [{ta + 0x2008:#x}], 0x18\n'
            f'    mov rax, {ta | 0x18:#x}\n    mov cr3, rax\n')
    out += ''.join(access(T(i, k), f'b{k}') for k in range(8))
    for k in range(8):      # the same frames through a 2 MiB leaf with PAT index k (PDE 2 of table A)
        alias = ALIAS + T(i, k) - 0x20_0000
        out += f'    mov rax, {0x20_00e3 | bits(k, True):#x}\n    mov [{ta + 0x2010:#x}], rax\n    mov rax, {alias:#x}\n    invlpg [rax]\n'
        out += access(alias, f'c{k}')
    return out


def mtrr_body(i):
    cr0 = lambda op: f'    mov rax, cr0\n    {op} rax, 30\n    mov cr0, rax\n'
    reload = '    mov rax, cr3\n    mov cr3, rax\n'
    out = cr0('bts') + '    wbinvd\n' + reload + wrmsr(0x2ff, 0)
    for k, (base, t) in enumerate(MTRR_RANGES):
        out += wrmsr(base, T(0, k) | t) + wrmsr(base + 1, MTRR_MASK)
    out += wrmsr(0x2ff, 0xc00) + '    wbinvd\n' + reload + cr0('btr')
    out += ''.join(access(T(i, k), f'a{k}') for k in range(8))
    out += P.msr_read(0x20a, 'r12') + P.msr_read(0x20b, 'r14') + P.msr_read(0x2ff, 'r15')
    out += wrmsr(0x2ff, 0)                               # MTRRs disabled: all of memory UC
    out += ''.join(access(T(i, k), f'b{k}') for k in range(8))
    out += wrmsr(0x2ff, FIRMWARE[0x2ff]) + ''.join(wrmsr(b, 0) + wrmsr(b + 1, 0) for b, _ in MTRR_RANGES)
    return out


# UC forms (owner decision, November 2: uncached RAM keeps x86 strong ordering): every access form on UC pages, under the
# reset PAT: page 0 UC (index 3), 1 WB, 2 UC (the stack), 3 UC- (index 2, UC with a WB MTRR), so 0|1 and 1|2 are WB/UC
# boundaries in both orders.
UC_PAGES = {0: 3, 1: 0, 2: 3, 3: 2}


def uc_body(i):
    u0, w1, u2, m3 = (T(i, k) for k in range(4))
    return f"""    mov rax, cr4
    or rax, 0x40600
    mov cr4, rax
    xor ecx, ecx
    xor edx, edx
    mov eax, 7
    xsetbv
    mov rbx, {u0:#x}
    mov rbp, {w1:#x}
    mov r12, {u2:#x}
    mov r15, {m3:#x}
    mov al, [rbx]
    mov [rbx+1], al
    mov ax, [rbx+2]
    mov [rbx+4], ax
    mov eax, [rbx+8]
    mov [rbx+12], eax
    mov rax, [rbx+16]
    mov [rbx+24], rax
    mov byte [rbx+0x20], 0x7f
    mov qword [rbx+0x28], -5
    movzx ecx, byte [rbx+5]
    movsx rdx, word [rbx+6]
    lea r8, [rcx+rdx]
    mov r10, [r15+8]
    mov [r15+16], r8
    add [rbx+0x30], r8
    inc dword [rbx+0x38]
    not qword [rbx+0x40]
    shl qword [rbx+0x48], 3
    xor [rbx+0x50], r8d
    neg byte [rbx+0x58]
    bts qword [rbx+0x60], 5
    btr dword [rbx+0x68], 3
    setc byte [rbx+0x6c]
    cmovnz r9, [rbx+0x70]
    cmp qword [rbx+0x78], 7
    adc r9, [rbx+0x80]
    lock add [rbx+0x88], r8
    lock xadd [rbx+0x90], r9
    mov eax, [rbx+0x98]
    lock cmpxchg [rbx+0x98], r8d
    xchg [rbx+0xa0], r10
    lock inc qword [rbx+0xa8]
    lock bts qword [rbx+0xb8], 7
    mov rdi, rbx
    mov eax, [rdi+0xc0]
    mov edx, [rdi+0xc4]
    mov ebx, 0x11
    mov ecx, 0x22
    lock cmpxchg8b [rdi+0xc0]
    mov rax, [rdi+0xd0]
    mov rdx, [rdi+0xd8]
    mov rbx, 0x33
    mov rcx, 0x44
    lock cmpxchg16b [rdi+0xd0]
    mov rbx, rdi
    cld
    lea rsi, [rbp+0x100]
    lea rdi, [rbx+0x200]
    mov ecx, 24
    rep movsb
    lea rsi, [rbx+0x100]
    lea rdi, [rbp+0x200]
    mov ecx, 3
    rep movsq
    lea rsi, [rbx+0x300]
    lodsq
    add r8, rax
    lea rdi, [r12+0x300]
    stosq
    mov ecx, 4
    rep stosq
    lea rsi, [rbx+0x340]
    lea rdi, [r12+0x340]
    mov ecx, 8
    repe cmpsb
    lea rdi, [rbx+0x380]
    xor eax, eax
    mov ecx, 16
    repne scasb
    add r9, rcx
    movups xmm0, [rbx+0x400]
    movaps [rbx+0x410], xmm0
    paddd xmm0, [rbx+0x420]
    movdqu [rbx+0x430], xmm0
    movq xmm1, [rbx+0x440]
    movd [rbx+0x448], xmm1
    vmovups ymm2, [rbx+0x480]
    vpaddd ymm2, ymm2, [rbx+0x4a0]
    vmovdqu [rbx+0x4c0], ymm2
    mov rax, 0x400921fb54442d18
    mov [rbx+0x500], rax
    fninit
    fld qword [rbx+0x500]
    fild dword [rbx+0x508]
    fstp qword [rbx+0x510]
    fstp tword [rbx+0x530]
    fld tword [rbx+0x530]
    fistp qword [rbx+0x518]
    fnstsw [rbx+0x540]
    mov r14, rsp
    lea rsp, [r12+0x800]
    push r8
    push qword [rbx+0x18]
    pop qword [rbx+0x600]
    pop rcx
    add r9, rcx
    call .f
    jmp .g
.f:
    add r9, 3
    ret
.g:
    mov rsp, r14
    mov rax, [rbx+0xffc]
    add r8, rax
    mov rax, [rbp+0xffd]
    add r8, rax
    mov [rbx+0xffa], r8
    mov [rbp+0xffb], r9
    movups xmm3, [rbp+0xff8]
    movups [rbx+0xff4], xmm3
    vmovups ymm4, [rbx+0xfe8]
    vmovups [rbp+0xff0], ymm4
    movnti [rbx+0x700], r8
    sfence
    clflush [rbx+0x708]
    clflushopt [rbx+0x709]
    clwb [rbx+0x70a]
    mfence
    lea r13, [rel .r]
    mov rax, {u0 + 0xf00:#x}
    jmp rax
.r:
"""


PROGRAMS = {'pat': (pat_body, lambda i: {T(i, k): T(i, k) | P.LEAF | bits(k) for k in range(8)}),
            'mtrr': (mtrr_body, lambda i: {}),
            'uc': (uc_body, lambda i: {T(i, k): T(i, k) | P.LEAF | bits(x) for k, x in UC_PAGES.items()})}
