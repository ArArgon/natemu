"""S1c checks: profile slice1 of fexc (block cutting at an allowlist, single-gate exits, profile record).

Run: python3 -m unittest tools/fexc/test_slice1.py      (binary: $FEXC, default the series20 build)

The x86 bytes below are assembled by hand and only drive the compiler; every expectation (where the block ends, why)
comes from the instruction's architectural class, never from fexc's output. The cut position is also compared with a
second compile of just the instructions before it: the code must be identical, so nothing of the cut instruction (or
of FEX's mis-decode of it) leaks into the block.
"""
import collections
import itertools
import json
import os
import random
import re
import struct
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import native_code, fexc_compile, access_sites  # noqa: E402  (disassemble, object reader)
import scan_skips, memory_forms  # noqa: E402

sys.path.insert(0, str(Path(__file__).resolve().parents[1])); from raw_root import RAW_ROOT  # noqa: E402
FEXC = os.environ.get('FEXC', str(RAW_ROOT / 'fexc-native-20261026-01/series20/obj/fexc'))
# Tests that run the M4's code (afp=1, FPCR.AH/FIZ set) natively as their reference need a host with FEAT_AFP: without it
# the FPCR bits do nothing, so the reference itself is wrong (seen on an M2 Max: 12 such tests failed). The afp=0 code
# the M2 runs is checked by the tests without this mark.
HOST_AFP = subprocess.run(['sysctl', '-n', 'hw.optional.arm.FEAT_AFP'], capture_output=True, text=True).stdout.strip() == '1'
# ("not on this Mac: " is how tests/lib/run_unittest.py tells this from a missing input: reported not-runnable, not passed)
needs_afp_host = unittest.skipUnless(HOST_AFP, "not on this Mac: runs the M4's afp=1 code natively as the reference, and it has no FEAT_AFP")
REPO = HERE.parents[1]
RIP = 0x102000
PRE = '4801d8' + '4831c9'   # add rax, rbx ; xor rcx, rcx

# name -> hex. Architecturally: privilege/descriptor/MSR/segment/interrupt/IO/TLB/cache/flag-control, or VM-owned values.
SYSTEM = {
    'enter': 'c8080000', 'enter level 1': 'c8080001', 'enter16': '66c8080001',
    'vcvtps2ph m': 'c4e37d1d3004', 'iretw': '66cf', 'retfw': '66cb', 'call far16': '66ff18', 'jmp far16': '66ff28',
    'maskmovq': '0ff7c1',
    'o16 shrd cl': '660fadc1', 'o16 shld cl': '660fa5d3',
    'rcr qword [rax],cl': '48d318', 'rcr qword [rax],0': '48c11800', 'rcl byte [rax],cl': 'd210',
    'rcl dword [rax],cl': 'd310', 'rcr dword [rax+rcx*4+8],cl': 'd35c8808', 'rcl byte [rax],32': 'c01020', 'rcr qword [rax],64': '48c11840',
    # X1c: Reserved-NOP cells (owner decision: NOPs, the resident's RESERVED_NOP)
    '0f 0d /0 m': '0f0d00', 'prefetch /4 m': '0f1820', 'prefetch reg': '0f18c0', 'f3 prefetchnta': 'f30f1800', '0f 19 m': '0f1900',
    '66 0f 1a m (bndmov form)': '660f1a00', 'f2 0f 1b reg': 'f20f1bc0', '0f 1c reg': '0f1cc0', '66 cldemote': '660f1c00', '0f 1d m': '0f1d00',
    # I9: #UD the host decodes (MOVBE with a register operand; CET_SS not advertised); 0f 38 f6 with F2 before F3 (the host's
    # stop) or F2 last (blank)
    'movbe rax,rcx (#UD)': '480f38f0c1', 'movbe cx,ax (#UD)': '660f38f1c1', 'wrussq (#UD)': '66480f38f508', 'wrssq (#UD)': '480f38f6c1',
    'f2 f3 0f 38 f6': 'f2f30f38f6c1', 'f2 0f 38 f6': 'f20f38f6c1', 'f3 f2 0f 38 f6': 'f3f20f38f6c1',
    'mov cr0,rax': '0f22c0', 'mov cr3,rax': '0f22d8', 'mov cr4,rax': '0f22e0', 'mov cr8,rax': '440f22c0',
    'mov rax,cr0': '0f20c0', 'mov rax,cr3': '0f20d8', 'mov rax,cr4': '0f20e0', 'mov dr7,rax': '0f23f8', 'mov rax,dr0': '0f21c0',
    'lgdt [rax]': '0f0110', 'lidt [rax]': '0f0118', 'sgdt [rax]': '0f0100', 'ltr ax': '0f00d8', 'lldt ax': '0f00d0',
    'wrmsr': '0f30', 'rdmsr': '0f32', 'rdpmc': '0f33',
    'fxsave [rax] (I5b)': '0fae00',
    'mov ds,ax': '8ed8', 'mov ss,ax': '8ed0', 'mov fs,ax': '8ee0', 'mov ax,ds': '8cd8', 'push fs': '0fa0', 'pop gs': '0fa9',
    'lss eax,[rax]': '0fb200', 'lgs eax,[rax]': '0fb500',
    'int3': 'cc', 'int 0x80': 'cd80', 'iretq': '48cf', 'iretd': 'cf', 'retf': 'cb', 'jmp far [rax]': 'ff28', 'call far [rax]': 'ff18',
    'in al,0x80': 'e480', 'out 0x80,al': 'e680', 'in al,dx': 'ec', 'out dx,al': 'ee', 'insb': '6c', 'rep outsb': 'f36e',
    'hlt': 'f4', 'invlpg [rax]': '0f0138', 'invd': '0f08', 'wbinvd': '0f09', 'clflush [rax]': '0fae38', 'clts': '0f06',
    'invpcid': '660f3882' + '00',
    'syscall': '0f05', 'sysret': '480f07', 'sysenter': '0f34', 'sysexit': '0f35',
    'cli': 'fa', 'sti': 'fb', 'popfq': '9d',
    'cpuid': '0fa2', 'rdtsc': '0f31', 'rdtscp': '0f01f9', 'xgetbv': '0f01d0', 'swapgs': '0f01f8', 'clac (FEX cannot decode)': '0f01ca',
    'rdfsbase': 'f3480faec0', 'wrfsbase': 'f3480faed0', 'ud2': '0f0b',
    # S3: rdrand (/6), rdseed (/7), rdpid (f3 /7): register forms of group 9
    'rdrand': '0fc7f0', 'rdrand ax': '660fc7f0', 'rdseed': '0fc7f8', 'rdpid': 'f30fc7f8',
    # The AVX2 gathers (VEX.66.0F38 90..93, VSIB [rdi + vreg1], mask vreg2): the resident's element-by-element transaction.
    'vpgatherdd ymm': 'c4e26d90040f', 'vpgatherdq xmm': 'c4e2e990040f', 'vpgatherqd xmm': 'c4e26991040f',
    'vpgatherqq ymm': 'c4e2ed91040f', 'vgatherdps xmm': 'c4e26992040f', 'vgatherdpd ymm': 'c4e2ed92040f',
    'vgatherqps ymm index': 'c4e26d93040f', 'vgatherqpd xmm': 'c4e2e993040f',
    # No-stop change: the masked moves, the resident's (VMASKMOVPS/PD, VPMASKMOVD/Q, VMASKMOVDQU, MASKMOVDQU).
    'vmaskmovps ld': 'c4e2752c00', 'vmaskmovps st': 'c4e2752e08', 'vmaskmovdqu': 'c5f9f7ca', 'maskmovdqu': '660ff7c1',
    'vpmaskmovq ld': 'c4e2f58c00', 'vpmaskmovd st': 'c4e2758e08',
    # x87 packed BCD and 8087/287 non-waiting no-ops (resident system cuts).
    'fbld [rax]': 'df20', 'fbstp [rax]': 'df30', 'fneni': 'dbe0', 'fndisi': 'dbe1', 'fnsetpm': 'dbe4',
}

# name -> hex. Decodable instructions that are not slice-1 forms, and admitted opcodes with an excluded prefix or operand.
UNSUPPORTED = {
    'rep xchg r8,rax (not pause)': 'f34190',
    'lfence modrm e9': '0faee9',
    # I3: LOCK with a REP prefix (XACQUIRE/XRELEASE without HLE), an operand-size prefix on cmpxchg8b/16b (no SDM meaning)
    'rep lock add [rax],rcx': 'f3f0480108', 'repne lock xadd [rax],ecx': 'f2f00fc108', 'o16 cmpxchg8b': '660fc708',
    # I2: string forms outside the allowlist (REPNE only on cmps/scas, never with REP)
    'repne movsb': 'f2a4', 'repne stosq': 'f248ab', 'rep repne cmpsb': 'f3f2a6',
    'f3 66 movss': 'f3660f10c1',
    # I8: AVX forms FEX cannot do exactly (I10: the encodings x86 makes #UD are in UD)
    'o16 shld by 17': '660fa4c111',
    'movnti reg': '0fc3c1',
    'rep popcnt-like f2 0f b8': 'f20fb8c1',
    'bnd loop (BND is not a LOOP prefix)': 'f2e2fe',
}

# I10: encodings the presented CPU raises #UD for, reserved or not advertised: a system cut with `cut_ud` (the host's UD).
UD = {
    # X1c: 0f 0d with a register operand (PREFETCHW takes m8; pinned QEMU: #UD)
    'prefetchw reg': '0f0dc8', '66 0f 0d reg': '660f0dc0',
    'psllq mm /3': '0f73d801', 'psrlw mm, m (mmx shift, memory)': '0f7110', 'pi2fd (3DNow!)': '0f0fc10d',
    'vaesimc L=1 (128-bit only)': 'c4e27ddbc2', 'vpdpbusd W=1': 'c4e2f950e1', 'vgf2p8mulb (GFNI)': 'c4e279cfe1', 'vpcmpistri L=1': 'c4e37d63c112', 'vmovd L=1': 'c5fd6ec6',
    'vpermq L=0': 'c4e3f900c11b', 'vpermq W0': 'c4e37d00c11b', 'vmovaps vvvv': 'c5f428c1',
    'andn L=1': 'c4e27cf2c1', 'blsr /0': 'c4e278f3c1', 'vmovhlps L=1': 'c5fc12c1', 'f3 movbe': 'f30f38f000', 'f3 movbe store': 'f30f38f108',
    'vprotd (XOP)': '8fe878c2c005', 'pop /1 (reserved)': '8fc8', 'evex vpxord': '62f17d48efc0', 'xbegin (RTM)': 'c7f800000000',
    'xabort (RTM)': 'c6f805', 'mov /1 (reserved)': 'c708', 'xstorerng (PadLock)': '0fa7c0', 'rep xcryptecb (PadLock)': 'f30fa7c8',
    'montmul (PadLock)': 'f30fa6c0', 'incsspq': 'f3480faee8', 'incsspd': 'f30faee8', 'daa': '27', 'pusha': '60', 'aam': 'd40a',
    'group 1 82': '82c001', 'fe /2': 'fed0', 'ff /7': 'fff8', 'bt group /0': '0fba0001',
    # WAITPKG (not advertised): 66/F3/F2 0f ae /6 register (the earlier `o16 mfence`/`rep mfence` refusals are these)
    'tpause eax': '660faef0', 'umonitor rax': 'f30faef0', 'umwait ecx': 'f20faef1', 'tpause rex': '66410faef3',
}

# One instruction each, all inside the allowlist; every one must translate completely.
# I3: LOCK on a form that is not lockable is #UD whatever the instruction: a system cut (the host names it, the resident raises
# #UD), whether FEX's decoder took the instruction (cmp, bt, andn) or refused it (a register operand, mov, nop, movs).
LOCK_UD = {
    'lock xchg rax,rcx': 'f04887c1', 'lock add rax,rcx': 'f04801c8', 'lock mov [rax],rcx': 'f0488908', 'lock cmp [rax],1': 'f048833801',
    'lock bt [rax],1': 'f0480fba2001', 'lock nop': 'f090', 'lock movsb': 'f0a4', 'lock andn': 'f0c4e278f2c1', 'lock inc rax': 'f048ffc0',
    'lock adcx ecx,[rax]': 'f0660f38f608', 'lock adox rcx,[rax]': 'f0f3480f38f608', 'lock cmpxchg rcx,rdx': 'f0480fb1d1', 'lock lea rax,[rax]': 'f0488d00', 'lock movaps': 'f00f2800', 'lock endbr64': 'f0f30f1efa',
}

# I8: a 66, F2 or F3 prefix before VEX, or a REX right before it, is #UD whatever the instruction (a system cut, the host's decode).
VEX_UD = {'rex andn': '48c4e278f2c1', 'o16 andn': '66c4e278f2c1', 'o16 vzeroupper': '66c5f877', 'f3 vaddps': 'f3c5f458c2',
          'f2 vpbroadcastb': 'f2c4e27d78ff'}

ALLOWED = {
    'vinsertps m32 zeroing its element': 'c4e37921001f',

    'insertps m32 zeroing its element': '660f3a21000f',

    # No-stop change: scalar VEX forms with VEX.L = 1 (LIG), 16-bit BSWAP (FEX zeroes the low half, as the AMD machine),
    # 16-bit SHLD/SHRD by an imm8 up to 16, RCL/RCR m by a static nonzero count.
    'vaddss L=1 (LIG)': 'c5f658c2', 'vroundss L=1 (LIG)': 'c4e3750ac204', 'vfmadd231ss L=1': 'c4e275b9c2', 'vcmpss L=1': 'c5f6c2c201',
    'bswap r9w (undefined)': '66410fc9', 'bswap ax': '660fc8', 'o16 shld': '660fa4c101', 'o16 shrd by 16': '660facc110',
    'rcl dword [rax],1': 'd110', 'rcr word [rax],5': '66c11805', 'rcr [rax],imm (c1, rex.w)': '48c11805', 'rcl qword [rax],33': '48c11021',
    # X1c: the hints PREFETCHW m8 and CLDEMOTE m8 (SDM: no #UD without their CPUID bits; CLDEMOTE "treated as a NOP")
    'prefetchw [rax]': '0f0d08', 'cldemote [rax]': '0f1c00',
    # I10: 0x67 (32-bit addresses), XLAT, the CET hint space 0f 1e as NOPs (ENDBR, RDSSP)
    'mov eax,[eax] (addr32)': '678b00', 'fs addr32 mov rax,[eax]': '6467488b00', 'addr32 lodsb': '67ac', 'addr32 vmovdqu': '67c5fe6f00',
    'addr32 lea rax,[eax+ebx*4+8]': '67488d449808', 'addr32 mov eax,[eip+8]': '678b0508000000', 'addr32 movabs eax,[moffs32]': '67a144332211',
    'addr32 lock add [esi],eax': '67f00106', 'addr32 fld dword [eax]': '67d900', 'addr32 movups xmm0,[eax]': '670f1000',
    'addr32 bt [eax],5': '670fba2005', 'addr32 crc32 eax,dword [eax]': '67f20f38f100', 'addr32 mulx': '67c4e2f3f6c0',
    'xlat': 'd7', 'addr32 xlat': '67d7', 'gs xlat': '65d7', 'ds xlat': '3ed7',
    'endbr64': 'f30f1efa', 'endbr32': 'f30f1efb', 'rdsspq rax': 'f3480f1ec8', 'rdsspd eax': 'f30f1ec8', 'nop 0f 1e [rax]': '0f1e00',
    'o16 0f 1e': '660f1ec0', 'f2 0f 1e [rax+0x100]': 'f20f1e8000010000',
    # I9: MOVBE m, MMX, AES-NI/PCLMULQDQ (legacy and VEX.128), PDEP/PEXT, FFREEP
    'movbe eax,[rax]': '0f38f000', 'movbe [rax],rcx': '480f38f108', 'movbe ax,[rax]': '660f38f000', 'paddd mm0,mm1': '0ffec1',
    'paddb mm0,[rax]': '0ffc00', 'punpcklbw mm1,[rax]': '0f6008', 'movq mm0,rax': '480f6ec0', 'movd [rax],mm1': '0f7e08', 'emms': '0f77',
    'pshufw mm1,mm2,0x1b': '0f70ca1b', 'pinsrw mm1,[rax],1': '0fc40801', 'pextrw eax,mm1,2': '0fc5c102', 'psllq mm3,7': '0f73f307',
    'movntq [rax],mm1': '0fe708', 'pshufb mm0,mm1': '0f3800c1', 'palignr mm0,[rax],3': '0f3a0f0003', 'cvtpi2ps xmm1,mm2': '0f2aca',
    'cvtpd2pi mm1,[rax]': '660f2d08', 'movq2dq xmm1,mm2': 'f30fd6ca', 'movdq2q mm1,xmm2': 'f20fd6ca',
    'aesenc xmm1,xmm2': '660f38dcca', 'aesdeclast xmm1,[rax]': '660f38df08', 'aesimc': '660f38dbca', 'aeskeygenassist': '660f3adfca07',
    'pclmulqdq': '660f3a44ca11', 'vaesenc': 'c4e271dcc2', 'vaesimc': 'c4e279dbca', 'vpclmulqdq': 'c4e37144c201',
    'vaeskeygenassist': 'c4e379dfca07', 'pdep': 'c4e2fbf5c1', 'pext': 'c4e2faf5c1', 'pext ecx,edx,[rax]': 'c4e26af508', 'ffreep st1': 'dfc1',
    # VAES (CPUID.7.0:ECX[9]), VPCLMULQDQ (CPUID.7.0:ECX[10]), AVX_VNNI (CPUID.7.1:EAX[4])
    'vaesenc ymm': 'c4e275dcc2', 'vaesenclast ymm': 'c4e275ddc2', 'vaesdec ymm': 'c4e275dec2', 'vaesdeclast ymm': 'c4e275dfc2',
    'vaesenc ymm,[rax]': 'c4e275dc00', 'vpclmulqdq ymm': 'c4e37544c200', 'vpclmulqdq ymm,[rax]': 'c4e375440011',
    'vpdpbusd xmm': 'c4e27950e1', 'vpdpbusd ymm': 'c4e27d50e1', 'vpdpbusds ymm,[rax]': 'c4e27d5120',
    'vpdpwssd xmm': 'c4e27952e1', 'vpdpwssds ymm': 'c4e27d53e1',
    # ADX (November 3, CPUID.7.0:EBX.ADX[19] advertised): ADCX/ADOX r32/r64, register and memory, 0x67, a segment prefix
    'adcx eax,ecx': '660f38f6c1', 'adcx rax,rcx': '66480f38f6c1', 'adcx r9,[rax]': '664c0f38f608', 'adox edx,[rbx+8]': 'f30f38f65308',
    'adox rax,rcx': 'f3480f38f6c1', 'adox r15d,[eax] addr32': '67f3440f38f638', 'gs adcx rcx,[rax]': '6566480f38f608',
    '66 f3 adox (66 ignored)': '66f30f38f6c1', 'f3 66 adox rcx,[rax]': 'f366480f38f608',
    # SHA (November 3, CPUID.7.0:EBX.SHA[29] advertised): all seven, register and memory, REX, 0x67, a segment prefix
    'sha1nexte': '0f38c8ca', 'sha1msg1 [rax]': '0f38c908', 'sha1msg2 xmm9,xmm2': '440f38caca', 'sha256rnds2 xmm1,xmm10': '410f38cbca',
    'sha256rnds2 xmm1,[r8+rcx*8+16]': '410f38cb4cc810', 'sha256msg1 rex.w': '480f38ccca', 'sha256msg2 [eax] addr32': '670f38cd08',
    # Group 3 TEST /1 alias (F6 /1, F7 /1)
    'test /1 al, imm8': 'f6c801', 'test /1 eax, imm32': 'f7c801000000', 'test /1 [rax], imm8': 'f60801',
    'sha1rnds4 xmm1,xmm2,0': '0f3accca00', 'sha1rnds4 xmm15,[rip+8],0xff': '440f3acc3d08000000ff', 'fs sha1msg1': '640f38c908',
    # I6b: the resident's helper forms (`svc #X87`, `svc #STRING`)
    'pcmpistri xmm0,[rax],0x12': '660f3a630012', 'rex.w pcmpestri': '66480f3a61c14c', 'pcmpestrm xmm1,xmm2,0x40': '660f3a60ca40',
    'vpcmpistrm xmm1,[rax+1],0': 'c4e37962480100', 'vex.w1 vpcmpestri': 'c4e3f961ca01', 'fsin': 'd9fe', 'fcos': 'd9ff', 'fsincos': 'd9fb',
    'fptan': 'd9f2', 'fpatan': 'd9f3', 'f2xm1': 'd9f0', 'fyl2x': 'd9f1', 'fyl2xp1': 'd9f9', 'fscale': 'd9fd', 'fprem': 'd9f8',
    'fprem1': 'd9f5', 'fxtract': 'd9f4',
    # I8: AVX, AVX2, FMA, F16C (VEX)
    'vzeroupper': 'c5f877', 'vzeroall': 'c5fc77', 'vpxor': 'c5f9efc0', 'vmovd xmm7,esi': 'c5f96efe', 'vpbroadcastb ymm7,xmm7': 'c4e27d78ff',
    'vmovdqu ymm1,[rdi]': 'c5fe6f0f', 'vmovdqu [rdx],ymm1': 'c5fe7f0a', 'vmovaps ymm1,[rax]': 'c5fc2808', 'vmovdqa xmm1,[rax]': 'c5f96f08',
    'vpcmpeqb ymm0,ymm7,ymm1': 'c5c574c1', 'vpmovmskb eax,ymm0': 'c5fdd7c0', 'vfmadd231ps ymm0,ymm1,[rax]': 'c4e275b800',
    'vcvtph2ps ymm1,xmm2': 'c4e27d13ca', 'vcmpps ymm1,ymm2,[rax],30': 'c5ecc2081e', 'vpermq ymm1,ymm2,27': 'c4e3fd00ca1b',
    'vbroadcastss ymm1,[rax]': 'c4e27d1808', 'vpinsrd xmm1,xmm2,[rax],2': 'c4e369220802', 'vextracti128 [rax],ymm1,1': 'c4e37d390801',
    'fs vmovdqu ymm1,[rax]': '64c5fe6f08', 'vmovntdq [rax],ymm1': 'c5fde708',
    # I3: every lockable memory form with LOCK (one LSE atomic each), cmpxchg8b/16b with or without it
    'lock add [rax],rcx': 'f0480108', 'lock inc [rax]': 'f0ff00', 'lock cmpxchg [rax],ecx': 'f00fb108', 'lock xadd [rax],ecx': 'f00fc108',
    'lock adc [rax],cl': 'f01008', 'lock sbb word [rax],5': '66f0831805', 'lock and [rax],rcx': 'f0482108', 'lock or [rax],ecx': 'f00908',
    'lock xor byte [rax],1': 'f0803001', 'lock sub [rax],rcx': 'f0482908', 'lock dec qword [rax]': 'f048ff08', 'lock not [rax]': 'f0f710',
    'lock bts [rax],rcx': 'f0480fab08', 'lock btr [rax],5': 'f00fba3005', 'lock btc word [rax],cx': '66f00fbb08', 'lock xadd [rax],cl': 'f00fc008',
    'lock cmpxchg16b': 'f0480fc708', 'lock cmpxchg8b': 'f00fc708', 'cmpxchg16b': '480fc708', 'cmpxchg8b': '0fc708',
    'fs lock add [rax],rcx': '64f0480108', 'lock gs or [rax+8],ecx': 'f0650948 08'.replace(' ', ''),
    'nop': '90', 'nop dword [rax]': '0f1f00', 'nop word [rax+rax]': '660f1f440000', 'xchg rax,rcx': '4891', 'xchg rcx,rdx': '4887d1',
    'xchg al,ah': '86c4', 'add [rax],rcx': '480108', 'add rcx,[rax]': '480308', 'sub eax,5': '83e805', 'adc rax,rbx': '4811d8',
    'sbb rax,[rax]': '481b00', 'and al,1': '2401', 'or ax,0x1234': '660d3412', 'xor eax,eax': '31c0', 'cmp [rax],rcx': '483908',
    'test rax,rax': '4885c0', 'test [rax],al': '8400', 'test rax,imm': '48f7c001000000', 'inc dword [rax]': 'ff00', 'dec rax': '48ffc8',
    'neg rcx': '48f7d9', 'not dword [rax]': 'f710', 'mul rcx': '48f7e1', 'imul rcx': '48f7e9', 'imul rax,rcx': '480fafc1',
    'imul rax,rcx,5': '486bc105', 'imul eax,[rax],0x1234': '690034120000', 'shl rax,cl': '48d3e0', 'sar eax,3': 'c1f803',
    'rol al,1': 'd0c0', 'rcl rax,1': '48d1d0', 'ror word [rax],cl': '66d308', 'shr [rax],5': '48c12805',
    'mov eax,ecx': '89c8', 'mov rax,[rax]': '488b00', 'mov [rax],ecx': '8908', 'mov al,[rax+rcx*4+8]': '8a448808', 'mov rax,1': '48c7c001000000',
    'mov byte [rax],1': 'c60001', 'mov eax,imm': 'b801000000', 'movabs rax,imm64': '48b80102030405060708',
    'movabs al,[moffs]': '48a00102030405060708', 'movabs [moffs],rax': '48a30102030405060708', 'movzx eax,cl': '0fb6c1',
    'movzx eax,word [rax]': '0fb700', 'movsx rax,cl': '480fbec1', 'movsx eax,ax': '0fbfc0', 'movsxd rax,ecx': '4863c1',
    'lea rax,[rax+rcx*2+5]': '488d440805', 'lea rax,[rip+0]': '488d0500000000', 'sete al': '0f94c0', 'setl [rax]': '0f9c00',
    'cmove rax,rcx': '480f44c1', 'cmovg eax,[rax]': '0f4f00', 'bswap rax': '480fc8', 'bswap r9d': '410fc9', 'bsf rax,rcx': '480fbcc1',
    'bsr eax,[rax]': '0fbd00', 'bt rax,rcx': '480fa3c8', 'bts [rax],rcx': '480fab08', 'btr rax,5': '480fbaf005', 'btc [rax],5': '480fba3805',
    'div cl': 'f6f1', 'div rcx': '48f7f1', 'idiv [rcx]': '48f739', 'idiv r15d': '41f7ff', 'div byte [rax]': 'f630', 'idiv bx': '66f7fb',
    'cbw': '6698', 'cwde': '98', 'cdqe': '4898', 'cwd': '6699', 'cdq': '99', 'cqo': '4899', 'push rax': '50', 'push r9': '4151',
    'endbr64': 'f30f1efa', 'xchg [rax],ecx': '8708', 'xchg [rax],rcx': '488708', 'xchg [rax],cl': '8608', 'xchg cx,[rax]': '668708',
    'lock xchg [rax],rcx': 'f0488708', 'pause': 'f390', 'lfence': '0faee8', 'mfence': '0faef0', 'sfence': '0faef8', 'rcl rax,cl': '48d3d0', 'rcr eax,1': 'd1d8', 'rcl al,5': 'c0d005', 'pop rbx': '5b', 'push imm8': '6a01', 'push imm32': '6800010000', 'push [rax]': 'ff30', 'pop [rax]': '8f00', 'push ax': '6650',
    # I1: flag moves, pushf, small integer and BMI forms
    'cld': 'fc', 'std': 'fd', 'clc': 'f8', 'stc': 'f9', 'cmc': 'f5', 'lahf': '9f', 'sahf': '9e', 'pushfq': '9c',
    '66 rex.w shld cl': '66480fa5d3', '66 rex.w shrd cl': '66480fadd3',
    'o16 pushf': '669c', 'o16 leave': '66c9', 'leave': 'c9', 'shld': '0fa4c101', 'shrd': '0facc101', 'shld [rax],cl': '480fa508', 'shrd [rax],5': '0fac0805',
    'addr32 bt [eax],ecx': '670fa308', 'addr32 bts [eax],rcx': '67480fab08',
    'cmpxchg [rax],ecx': '0fb108', 'cmpxchg [rax],cl': '0fb008', 'cmpxchg rcx,rdx': '480fb1d1', 'xadd [rax],ecx': '0fc108', 'xadd rcx,rdx': '480fc1d1',
    'popcnt': 'f3480fb8c1', 'popcnt [rax]': 'f30fb800', 'o16 popcnt': '66f30fb8c1', 'tzcnt': 'f30fbcc1', 'lzcnt': 'f30fbdc1', 'tzcnt [rax]': 'f3480fbc00',
    'prefetcht0': '0f1808', 'prefetchnta': '0f1800', 'prefetcht1': '0f1810', 'prefetcht2': '0f1818', 'movnti [rax],rcx': '480fc308',
    'andn': 'c4e278f2c1', 'andn [rax]': 'c4e2f8f200', 'bextr': 'c4e270f7c1', 'blsr': 'c4e278f3c9', 'blsmsk': 'c4e278f3d1', 'blsi': 'c4e2f8f3d8',
    'bzhi': 'c4e270f5c1', 'mulx': 'c4e2f3f6c2', 'rorx': 'c4e3fbf0c107', 'sarx': 'c4e2faf7c1', 'shlx': 'c4e2f9f7c1', 'shrx [rax]': 'c4e2fbf700',
    # I7: FS/GS overrides on memory forms; CS/DS/ES/SS prefixes (ignored in 64-bit mode)
    'mov rax,fs:[rax]': '64488b00', 'mov rax,gs:[rax]': '65488b00', 'add gs:[rax+8],rcx': '6548014808', 'mov gs:[0x28],rax': '654889042528000000',
    'mov rax,fs:[rip+0x10]': '64488b0510000000', 'push fs:[rax]': '64ff30', 'pop gs:[rax]': '658f00', 'xchg gs:[rax],rcx': '65488708',
    'movabs rax,gs:[moffs]': '6548a10102030405060708', 'cmpxchg fs:[rax],ecx': '640fb108', 'andn rax,rcx,gs:[rax]': '65c4e2f0f200',
    'lea rax,fs:[rax+8]': '64488d4008', 'rex fs mov rax,[rax]': '4064488b00',
    'cs mov rax,[rax]': '2e488b00', 'ds mov [rax],rcx': '3e488908', 'es add [rax],ecx': '260108', 'ss mov rax,[rsp]': '36488b0424',
    'ss mov rax,[rbp+8]': '36488b4508', 'ds mov rax,[rax+rbp*2]': '3e488b0468', 'ds movabs rax,[moffs]': '3e48a10102030405060708',
    'cs push rax': '2e50', 'ds mov rax,rcx': '3e4889c8', 'cs ds mov rax,[rbx]': '2e3e488b03', 'ss ss mov rax,[rsp+8]': '3636488b442408',
    'cs nop word [rax+rax]': '662e0f1f840000000000',
    # series27: Intel's class (SDM Vol. 3A 4.5.1): SS on a DS-default operand (#SS), CS/DS/ES on an RSP/RBP one (#GP)
    'ss mov rax,[rbx]': '36488b03', 'ds mov rax,[rbp]': '3e488b4500', 'cs mov [rsp+8],rcx': '2e48894c2408',
    'ss mov rax,[rip]': '36488b0500000000', 'es push [rbp+8]': '26ff7508', 'ds btr [rbp+0x540],rdx (Linux)': '3e480fb39540050000',
    # series47-seg (owner decisions, November 3; the AMD machine): null prefixes ignored, the last FS/GS applies, FS/GS with
    # no overridable operand ignored
    'fs stosb (ES:RDI only)': '64aa', 'ss lodsb': '36ac', 'fs gs movsb': '6465a4', 'ss xlat': '36d7',
    'fs mov rax,rcx': '644889c8', 'gs push rax': '6550', 'fs leave': '64c9', 'gs pushf': '659c',
    'fs cs mov rax,[rax]': '642e488b00', 'ds gs mov rax,[rax]': '3e65488b00', 'fs gs mov rax,[rax]': '6465488b00', 'fs fs mov [rax],rcx': '6464894808',
    'ss ds mov rax,[rbx]': '363e488b03', 'ss movabs rax,[moffs]': '3648a10102030405060708',
    'fld st0 (I6, reduced precision)': 'd9c0',
    # I2: string instructions without a repeat prefix (one element)
    'movsb': 'a4', 'movsq': '48a5', 'o16 cmpsw': '66a7', 'stosq': '48ab', 'stosd': 'ab', 'lodsb': 'ac', 'scasb': 'ae', 'cmpsb': 'a6',
    'fs movsq': '6448a5', 'gs lodsd': '65ad', 'fs cmpsb': '64a6', 'ds movsb': '3ea4', 'es stosb': '26aa',
}

# I3: LOCK NEG ends its block too (one compare-and-swap per pass, exiting to its own RIP on a lost race).
LOCK_NEGS = {'lock neg [rax]': 'f0f718', 'lock neg byte [rax+8]': 'f0f65808', 'lock neg qword fs:[rax]': '64f048f718'}

# I2: REP/REPE/REPNE string instructions end their block (they exit to their own RIP until RCX is 0).
REPS = {'rep movsb': 'f3a4', 'rep movsq': 'f348a5', 'rep stosq': 'f348ab', 'rep stosb': 'f3aa', 'rep lodsw': '66f3ad', 'repe cmpsb': 'f3a6',
        'repne cmpsd': 'f2a7', 'repe scasq': 'f348af', 'repne scasb': 'f2ae', 'fs rep movsq': '64f348a5', 'gs repe cmpsb': '65f3a6',
        'addr32 rep movsb': '67f3a4', 'addr32 rep stosq': '67f348ab', 'addr32 repne scasb': '67f2ae', 'fs addr32 rep movsd': '6467f3a5',
        'gs (ignored, series47-seg) rep scasq': '65f348af'}

# (name, hex, translated-instruction count): control transfers end the block with their normal exit.
BRANCHES = {
    'jmp rel8': 'eb05', 'jmp rel32': 'e905000000', 'jne rel8': '7505', 'je rel32': '0f8405000000', 'call rel32': 'e805000000',
    'ds jne rel8 (hint, ignored)': '3e7505', 'fs jmp rel8 (ignored as by processors, R2 review)': '64eb00', 'gs jb rel8': '657205', 'fs gs jmp rel32': '6465e905000000', 'gs jmp [rax+8]': '65ff6008', 'fs call [rip+0x10]': '64ff1510000000',
    'loop rel8': 'e205', 'loope rel8': 'e105', 'loopne rel8': 'e005', 'jrcxz rel8': 'e305',
    # I10: 0x67: ECX for LOOP/JECXZ, ignored by direct branches (a relaxed `addr32 call`), the memory operand's address
    'addr32 loop': '67e205', 'jecxz': '67e305', 'addr32 call rel32': '67e805000000', 'addr32 jmp rel8': '67eb05', 'addr32 jne rel32': '670f8505000000',
    'addr32 call [eax]': '67ff10', 'addr32 jmp [eip+8]': '67ff2508000000', 'addr32 ret': '67c3',
    'o16 call rax': '66ffd0', 'o16 jmp [rax]': '66ff20', 'o16 ret': '66c3', 'o16 ret imm16': '66c21000',
    # X1c: BND (F2) on near branches, ignored without MPX (owner decision, November 2)
    'bnd ret': 'f2c3', 'bnd jmp rel8': 'f2eb05', 'bnd call rel32': 'f2e805000000', 'bnd jne rel8': 'f27505', 'bnd jmp rax': 'f2ffe0',
    # 66 on a near direct branch: ignored as on Intel, rel8/rel32 kept (patch 0029; SDM Vol.2 CALL/JMP/Jcc, Appendix A "f64")
    'o16 jmp rel32': '66e905000000', 'o16 call rel32': '66e805000000', 'o16 jne rel32': '660f8505000000', 'o16 jne rel8': '667505',
    'o16 jmp rel8': '66eb05', 'o16 loop': '66e205', 'o16 jrcxz': '66e305', 'o16 rex.w call rel32': '6648e805000000', 'fs o16 jb rel32': '64660f8205000000',
    'ret': 'c3', 'gs ret (ignored, series47-seg)': '65c3', 'rep ret': 'f3c3', 'ret 8': 'c20800', 'jmp rax': 'ffe0', 'call rax': 'ffd0', 'jmp [rax]': 'ff20', 'call [rax]': 'ff10',
}


def run(hexs, rip=RIP, *extra, profile='slice1'):
    args = [FEXC] + (['--profile', profile] if profile else []) + ['--hex', hexs, '--rip', hex(rip), *extra]
    r = subprocess.run(args, capture_output=True, text=True, timeout=120)
    return json.loads(r.stdout), r.returncode


def region(d):
    """The code region between the header and the tail (relocation slots zeroed)."""
    lay = d['code']['layout']
    return bytes.fromhex(d['code']['hex'])[lay['code_region_begin']:lay['code_region_end']]


@unittest.skipUnless(os.access(FEXC, os.X_OK), f'fexc not built: {FEXC} (set $FEXC)')
class Slice1Cutting(unittest.TestCase):
    def cut_after_two(self, name, x, reason):
        window = PRE + x + PRE   # allowed instructions on both sides: only the first two may be translated
        d, rc = run(window)
        pre_len = len(PRE) // 2
        self.assertEqual(rc, 0, name)
        g = d['guest']
        self.assertEqual((g['instructions_translated'], g['bytes_translated']), (2, pre_len), name)
        self.assertEqual(g['end']['rip'], hex(RIP + pre_len), name)
        self.assertEqual(g['end']['reason'], reason, (name, g['end']['detail']))
        self.assertFalse(g['instructions'][2]['translated'], name)
        # Identical to compiling only the two instructions before it: nothing of the cut instruction is in the block.
        ref, rc = run(PRE)
        self.assertEqual(rc, 0)
        self.assertEqual(ref['guest']['end']['reason'], 'end_of_input')
        self.assertEqual(region(d), region(ref), name)
        self.assertEqual([r['guest_rip'] for r in d['code']['relocations'] if r['kind'] == 'guest_rip_move' and r['register'] == 0],
                         [hex(RIP + pre_len)], name)
        # As the first instruction of the window: no code, same reason, at the window start.
        d, rc = run(x + PRE)
        self.assertEqual(rc, 1, name)
        self.assertEqual(d['status'], 'no_code', name)
        self.assertEqual(d['guest']['instructions_translated'], 0, name)
        self.assertEqual((d['guest']['end']['rip'], d['guest']['end']['reason']), (hex(RIP), reason), name)

    def test_system_instructions(self):
        for name, x in SYSTEM.items():
            with self.subTest(name):
                self.cut_after_two(name, x, 'system_instruction')

    def test_lock_on_forms_that_are_not_lockable_is_ud(self):
        for name, x in LOCK_UD.items():
            with self.subTest(name):
                self.cut_after_two(name, x, 'system_instruction')
                d, _ = run(x + PRE)
                self.assertIn('not lockable (#UD)', d['guest']['end']['detail'], name)

    def test_invalid_avx_encodings_are_not_gated(self):
        # I8 review: an encoding x86 makes #UD (VPGATHERDD with a register operand, VAESIMC with VEX.L = 1) is refused under
        # the AVX gating too, never a gated cut (#NM under TS would be wrong); a valid form is gated (VAESENC L=1, VPDPBUSD).
        # (I8 re-review: VPGATHERDD without a SIB byte, or with two of destination, mask and index the same register: #UD too.)
        # I10: those encodings are delivered #UD (`cut_ud`), still never gated.
        for hexs, gated in (('c4e27d90c1', False), ('c4e27ddbc2', False), ('c4e2f950e1', False), ('c4e27d9000', False), ('c4e27d90040f', False),
                            ('c4e26d900c08', False), ('c4e26d901410', False), ('c4e26d900408', True), ('c4e279dcc2', True),
                            ('c4e27ddcc2', True), ('c4e27d50e1', True)):
            with self.subTest(hexs):
                d, _ = run(hexs + '90', RIP, '--avx-gated')
                e = d['guest']['end']
                self.assertEqual((e['reason'], e.get('cut_gated', False), e.get('cut_ud', False)),
                                 ('system_instruction', True, False) if gated else ('system_instruction', False, True))

    def test_reserved_and_unadvertised_forms_are_ud(self):
        for name, x in UD.items():
            for extra in ((), ('--avx-gated',), ('--x87-gated',), ('--sse-gated',)):
                with self.subTest(name, extra=extra):
                    d, rc = run(PRE + x + PRE, RIP, *extra)
                    g = d['guest']
                    self.assertEqual((g['instructions_translated'], g['end']['reason']), (2, 'system_instruction'), name)
                    d, rc = run(x + PRE, RIP, *extra)   # at the block's RIP: no code, the cut the host answers
                    e = d['guest']['end']
                    self.assertEqual((d['status'], e['reason'], e.get('cut_ud'), e.get('cut_gated')), ('no_code', 'system_instruction', True, None), name)

    def test_ud_encodings_are_fetched_first(self):
        # I10 review: an undecoded #UD encoding cut at the end of the supplied bytes before its last byte (ModRM, SIB,
        # displacement, immediate) is partial_decode (the host fetches on: a fetch fault comes first); over 15 bytes, too long.
        for hexs, want in (('c4e27850', 'partial_decode'), ('c4e27850c0', 'system_instruction'), ('f30f38f0', 'partial_decode'),
                           ('8fe878c2c0', 'partial_decode'), ('8fe878c2c005', 'system_instruction'), ('62f17d48ef', 'partial_decode'),
                           ('62f17d48efc0', 'system_instruction'), ('2e' * 9 + '62f17d48efc0', 'system_instruction'),
                           ('2e' * 10 + '62f17d48efc0', 'instruction_too_long'), ('2e' * 9 + '8fe878c2c005', 'system_instruction'), ('2e' * 10 + '8fe878c2c005', 'instruction_too_long'),
                           ('27', 'system_instruction')):
            with self.subTest(hexs):
                d, _ = run(hexs)
                self.assertEqual(d['guest']['end']['reason'], want)

    def test_ldmxcsr_is_translated(self):
        for hexs in ('c5f8ae10', 'c4c178ae542408', '0fae10'):
            with self.subTest(hexs):
                d, _ = run(hexs + '90')
                self.assertEqual(d['guest']['instructions_translated'], 2, hexs)
                sites = [s for s in d['sites'] if s['kind'] == 'ldmxcsr']
                self.assertEqual(len(sites), 1, hexs)
                st = sites[0]
                self.assertEqual(st['width'], len(bytes.fromhex(hexs)), hexs)
                self.assertTrue(1 <= st['base_reg'] < 31 and st['base_reg'] != 28, (hexs, st))
                self.assertTrue(st['imm'] > 0 and st['imm'] % 4 == 0, (hexs, st))
                g = run(hexs + '90', RIP, '--avx-gated' if hexs[0] == 'c' else '--sse-gated')[0]
                self.assertEqual(g['guest']['end']['reason'], 'system_instruction', hexs)
                st = run(hexs + '90', RIP, '--max-insts', '1')[0]
                self.assertEqual(st['guest']['end']['reason'], 'system_instruction', hexs)
        # Perf chunk 25: VSTMXCSR and STMXCSR are translated.
        for hexs in ('c5f8ae18', 'c4c178ae5c2408', '0fae18'):
            with self.subTest(hexs):
                d, _ = run(hexs + '90')
                self.assertEqual(d['guest']['instructions_translated'], 2, hexs)

    def test_cpl0_tsc_translates_cr8_and_rdtscp(self):
        for hexs in ('440f20c0', '4c0f20c0', '450f20c0', '440f22c0', '4d0f22c1'):
            with self.subTest(hexs):
                d, rc = run(hexs + '90', RIP, '--cpl0')
                self.assertEqual((rc, d['guest']['instructions_translated']), (0, 2), hexs)
                c, _ = run(hexs + '90')
                self.assertEqual(c['guest']['end']['reason'], 'system_instruction', hexs)
        # `sti; mov cr8, rax` cuts before STI (no inline STI before MOV CR8); `nop; sti; mov cr8, rax` cuts before STI too.
        d, rc = run('fb' + '440f22c0' + '90', RIP, '--cpl0')
        self.assertEqual((rc, d['guest']['instructions_translated'], d['guest']['end']['reason']), (1, 0, 'system_instruction'))
        d, rc = run('90fb' + '440f22c0' + '90', RIP, '--cpl0')
        self.assertEqual((rc, d['guest']['instructions_translated'], d['guest']['end']['reason']), (0, 1, 'system_instruction'))
        # `sti; mov rax, cr8` translates together.
        d, rc = run('fb' + '440f20c0' + '90', RIP, '--cpl0')
        self.assertEqual((rc, d['guest']['instructions_translated']), (0, 3))
        # RDTSCP translates under --tsc; system cut without it.
        d, rc = run('0f01f990', RIP, '--tsc')
        self.assertEqual((rc, d['guest']['instructions_translated']), (0, 2))
        c, _ = run('0f01f990')
        self.assertEqual(c['guest']['end']['reason'], 'system_instruction')

    def test_prefix_before_vex_is_ud(self):
        for name, x in VEX_UD.items():
            with self.subTest(name):
                self.cut_after_two(name, x, 'system_instruction')
                d, _ = run(x + PRE)
                self.assertIn('before VEX (#UD)', d['guest']['end']['detail'], name)

    def test_lock_neg_ends_its_block(self):
        for name, x in LOCK_NEGS.items():
            with self.subTest(name):
                d, rc = run(PRE + x + PRE)
                g = d['guest']
                self.assertEqual((rc, g['instructions_translated'], g['end']['reason']), (0, 3, 'block_ending_instruction'), (name, g['end']))
                at = RIP + len(PRE) // 2
                moves = sorted(r['guest_rip'] for r in d['code']['relocations'] if r['kind'] == 'guest_rip_move' and r['register'] == 0)
                self.assertEqual(moves, sorted([hex(at), hex(at + len(x) // 2)]), name)    # its own RIP (retry) and the next
                sites = [(s['kind'], s['rmw'], s['intent']) for s in d['sites']]
                self.assertEqual(sites, [('load', 'load', 'write'), ('atomic', 'store', 'write')], name)

    def test_adx_follows_the_profile(self):
        # As SHA: the shim admits ADCX/ADOX because cpu_profile.json advertises ADX; clearing the bit needs the shim's cut back
        # (`Undefined0F38` cut every 0f 38 f6 before November 3).
        leaf = next(e for e in json.loads((REPO / 'tools/models/cpu_profile.json').read_text())['cpuid']
                    if e['leaf'] == '0x7' and e.get('subleaf') == 0)
        self.assertEqual({k: leaf['fields']['ebx']['19'][k] for k in ('name', 'state')}, {'name': 'ADX', 'state': 'advertised'})
        self.assertIn('adox rax,rcx', ALLOWED)

    def test_sha_follows_the_profile(self):
        # fexc has no profile input: the shim admits SHA because cpu_profile.json advertises it. Clearing the bit needs the
        # shim's #UD cut back (fexc_slice1.inc `Undefined0F38`, before November 3); the host's decode and `undefined` follow it.
        leaf = next(e for e in json.loads((REPO / 'tools/models/cpu_profile.json').read_text())['cpuid']
                    if e['leaf'] == '0x7' and e.get('subleaf') == 0)
        self.assertEqual({k: leaf['fields']['ebx']['29'][k] for k in ('name', 'state')}, {'name': 'SHA', 'state': 'advertised'})
        self.assertIn('sha1rnds4 xmm1,xmm2,0', ALLOWED)

    def test_32_bit_code_rows(self):
        """M2: --bitness 32. Each form after `add eax, ebx; xor ecx, ecx` and before `inc eax` (40: a REX prefix in 64-bit
        code): the resident's forms and the refused ones end the block at their RIP with nothing of them in it, the rest
        translate; direct branch targets and a pushed return address wrap at 4 GiB."""
        pre, post = '01d8' + '31c9', '40'
        run32 = lambda hexs, rip=0x8048000: run(hexs, rip, '--bitness', '32')
        ref, _ = run32(pre)
        system = {'arpl': '63c8', 'les': 'c403', 'lds': 'c503', 'bound': '6208', 'pusha': '60', 'popa': '61', 'aam': 'd40a', 'aam 0': 'd400',
                  'pop ds': '1f', 'pop es': '07', 'pop ss': '17', 'push cs': '0e', 'mov ds,ax': '8ed8', 'mov ax,es': '8cc0', 'int 0x80': 'cd80', 'into': 'ce',
                  'sysenter': '0f34', 'syscall': '0f05', 'call far m': 'ff18', 'call far ptr': '9a000000001000', 'jmp far ptr': 'ea000000001000',
                  'push fs': '0fa0', 'pop gs': '0fa9', 'lss': '0fb203', 'iret': 'cf', 'retf': 'cb', 'lock 82 cmp (#UD)': 'f0823801'}
        refused = {'a16 mov': '678b07', 'jcxz': '67e300', 'a16 movs': '67a5', 'o16 call': '66e80000', 'o16 jmp': '66e90000', 'o16 ret': '66c3',
                   'o16 jz': '667400', 'vex vvvv[3]': 'c4e23900c1'}
        for reason, forms in (('system_instruction', system), ('unsupported_form', refused)):
            for name, x in forms.items():
                with self.subTest(name):
                    d, rc = run32(pre + x + post)
                    g = d['guest']
                    self.assertEqual((rc, g['instructions_translated'], g['end']['rip'], g['end']['reason']), (0, 2, hex(0x8048004), reason), (name, g['end']))
                    self.assertEqual(region(d), region(ref), name)
                    d, rc = run32(x + post)
                    self.assertEqual((rc, d['status'], d['guest']['end']['reason']), (1, 'no_code', reason), name)
        allowed = {'inc eax': '40', 'dec edi': '4f', 'daa': '27', 'das': '2f', 'aaa': '37', 'aas': '3f', 'aad': 'd50a', 'salc': 'd6',
                   '82 add [eax],-1': '8200ff', '82 or al,1': '82c801', '82 adc [eax],1': '821001', '82 sbb [eax],1': '821801',
                   '82 and [eax],1': '822001', '82 sub [eax],1': '822801', '82 xor [eax],1': '823001', '82 cmp [eax],1': '823801',
                   'lock 82 add [eax],1': 'f0820001',
                   'mov eax,[moffs32]': 'a100100000', 'es: mov': '268b03', 'cs: mov': '2e8b03', 'ss: mov': '368b03', 'ds: mov [ebp]': '3e8b4500',
                   'gs: mov [disp32]': '65a110000000', 'movsd': 'a5', 'stosb': 'aa', 'vex c5': 'c5f877', 'vex c4': 'c4e27900c1', 'push eax': '50',
                   'pushfd': '9c', 'leave': 'c9', 'lock inc [eax]': 'f0ff00', 'fild m64': 'df28', 'cmpxchg8b': '0fc708'}
        for name, x in allowed.items():
            with self.subTest(name):
                d, rc = run32(pre + x + post)
                g = d['guest']
                self.assertEqual((rc, g['instructions_translated'], g['end']['reason']), (0, 4, 'end_of_input'), (name, g['end']))
        # The static register map of FEX's compact plan, and the base fields the segment prefixes load (es, cs, ss, ds: 976..988).
        d, _ = run32(pre + '268b032e8b03368b033e8b03')
        self.assertEqual(d['state_abi']['static_registers_gpr_order_rax_rcx_rdx_rbx_rsp_rbp_rsi_rdi_r8_to_r15_then_pf_af'], [4, 7, 5, 6, 8, 9, 10, 11, 26, 27])
        self.assertEqual(d['state_abi']['static_registers_xmm0_up'], list(range(16, 24)))
        words = [int.from_bytes(region(d)[i:i + 4], 'little') for i in range(0, len(region(d)), 4)]
        loads = [w >> 10 & 0xfff for w in words if w & 0xffc003e0 == 0xb9400380]   # ldr wT, [x28, #imm12 * 4]
        self.assertEqual([4 * o for o in loads], [976, 980, 984, 988])
        # Targets wrap: jz +2 at 0xfffffffc falls through to 0xfffffffe and jumps to 0; call +0 ending at 4 GiB pushes 0.
        d, _ = run32('7402', 0xfffffffc)
        self.assertEqual(sorted(r['guest_rip'] for r in d['code']['relocations'] if r['kind'] == 'guest_rip_move'), ['0x0', '0xfffffffe'])
        d, _ = run32('e800000000', 0xfffffffb)
        self.assertEqual({r['guest_rip'] for r in d['code']['relocations'] if r['kind'] == 'guest_rip_move'}, {'0x0'})

    def test_32_bit_null_fs_gs(self):
        """M2 task 3a: with --fs-null (--gs-null, --ds-null, --es-null) an access through FS (GS, DS, ES) in 32-bit code is a system cut, which the host
        reads at the instruction's own RIP as cut_gated "null_segment" (#GP in the resident); a prefix on an instruction that makes no access through the
        segment is not, nor the other segment's, nor anything in 64-bit code or without the argument."""
        pre, post = '01d8' + '31c9', '40'
        run32 = lambda hexs, *extra: run(hexs, 0x8048000, '--bitness', '32', *extra)
        access = {'mov r, m': '8b03', 'mov m, r': '8903', 'moffs load': 'a110000000', 'moffs store': 'a310000000', 'add m, imm': '830301',
                  'push m': 'ff33', 'pop m': '8f03', 'call m': 'ff13', 'xlat': 'd7',
                  'movzx': '0fb603', 'cmpxchg8b': '0fc70b', 'movups': '0f1003', 'fld m32': 'd903', 'lock inc': 'f0ff03', 'bt m, r': '0fa303'}
        none = {'lea': '8d03', 'mov r, r': '89c8', 'stosd': 'ab', 'scasb': 'ae', 'push r': '50', 'ret': 'c3', 'prefetcht0': '0f180b', 'nop m': '0f1f00',
                'inc r': '40'}
        for prefix, arg, other in (('64', '--fs-null', '--gs-null'), ('65', '--gs-null', '--fs-null')):
            # The based strings test null selectors themselves, in operand order and after the count check.
            for x in ('a5', 'a6', 'ad', 'f3a4', 'f3a7', 'f2a6'):
                for flags in ((), (arg,), (other,), ('--es-null',)):
                    d, rc = run32(pre + prefix + x + post, *flags)
                    end = d['guest']['end']
                    self.assertEqual((rc, d['guest']['instructions_translated'], end['rip'], end['reason'], end.get('cut_gated')),
                                     (0, 2, hex(0x8048004), 'system_instruction', None), (prefix, x, flags))
            for name, x in access.items():
                with self.subTest(name=name, prefix=prefix):
                    lock, x = ('f0', x[2:]) if x.startswith('f0') else ('', x)
                    rep, x = ('f3', x[2:]) if x.startswith('f3') else ('', x)
                    code = lock + rep + prefix + x
                    d, rc = run32(pre + code + post, arg)
                    e = d['guest']['end']
                    self.assertEqual((rc, d['guest']['instructions_translated'], e['rip'], e['reason']),
                                     (0, 2, hex(0x8048004), 'system_instruction'), (name, e))
                    d, rc = run32(code + post, arg)   # at the block's RIP: no code, the cut the host answers
                    self.assertEqual((rc, d['status'], d['guest']['end'].get('cut_gated')), (1, 'no_code', 'null_segment'), name)
                    for extra in ((), (other,)):      # not null: translated as before
                        d, rc = run32(pre + code, *extra)
                        self.assertEqual((rc, d['guest']['instructions_translated'], d['guest']['end'].get('cut_gated')), (0, 3, None), (name, extra))
            for name, x in none.items():
                with self.subTest(name=name, prefix=prefix):
                    plain, _ = run32(pre + prefix + x)
                    d, rc = run32(pre + prefix + x, arg)
                    self.assertEqual((rc, d['guest']['end'].get('cut_gated'), region(d)), (0, None, region(plain)), name)
            # 64-bit code: a null FS or GS has a base; the argument changes nothing.
            plain, _ = run(pre + prefix + '8b03')
            d, rc = run(pre + prefix + '8b03', RIP, arg)
            self.assertEqual((rc, region(d)), (0, region(plain)))
        # DS, the default segment of an access without a prefix unless its ModRM base is EBP or ESP (SS), and ES, the
        # segment of every string destination: cut at the instruction's RIP under --ds-null, --es-null, or not.
        gate = lambda x, *args: run32(x + post, *args)[0]['guest']['end'].get('cut_gated')
        ds = {'[ebx]': '8b03', 'moffs': 'a110000000', '[disp32]': '8b0d10000000', '[ebx+esi]': '8b0433', '[esi*2+disp32]': '8b047510000000',
              '[ebp+esi] base in the index': '8b042e', 'xlat': 'd7', 'movsd': 'a5', 'lodsb': 'ac', 'ds: [ebp]': '3e8b4500', 'ds: [esp]': '3e8b0424'}
        not_ds = {'[ebp]': '8b4500', '[ebp+disp32]': '8b8510000000', '[esp]': '8b0424', '[esp+4]': '8b442404', '[ebp+esi*4]': '8b44b500',
                  'es: [ebx]': '268b03', 'ss: [ebx]': '368b03', 'cs: [ebx]': '2e8b03', 'fs: [ebx]': '648b03', 'stosd': 'ab', 'scasb': 'ae',
                  'lea': '8d03', 'push eax': '50', 'push [esp]': 'ff3424', 'ret': 'c3'}
        es = {'stosd': 'ab', 'movsd': 'a5', 'scasb': 'ae', 'cmpsd': 'a7', 'rep stosb': 'f3aa', 'es: [ebx]': '268b03', 'es: [ebp]': '268b4500'}
        not_es = {'[ebx]': '8b03', 'lodsd': 'ad', 'xlat': 'd7', '[ebp]': '8b4500', 'ds: [ebx]': '3e8b03'}
        for arg, cut, kept in (('--ds-null', ds, not_ds), ('--es-null', es, not_es)):
            for name, x in cut.items():
                with self.subTest(name=name, arg=arg):
                    self.assertEqual((gate(x, arg), gate(x)), ('null_segment', None), name)
            for name, x in kept.items():
                with self.subTest(name=name, arg=arg, kept=True):
                    self.assertEqual(gate(x, arg), None, name)
        # Of several segment prefixes the last applies; an SSE form gated by CR0/CR4 keeps its #UD/#NM.
        d, _ = run32('6465' + '8b03', '--gs-null')
        self.assertEqual(d['guest']['end'].get('cut_gated'), 'null_segment')
        d, rc = run32('6564' + '8b03', '--gs-null')
        self.assertEqual((rc, d['guest']['end'].get('cut_gated')), (0, None))
        d, _ = run32('64' + '0f1003', '--fs-null', '--sse-gated')
        self.assertEqual(d['guest']['end'].get('cut_gated'), True)

    def test_unsupported_forms(self):
        for name, x in UNSUPPORTED.items():
            with self.subTest(name):
                self.cut_after_two(name, x, 'unsupported_form')

    def test_allowed_forms_translate(self):
        for name, x in ALLOWED.items():
            with self.subTest(name):
                d, rc = run(PRE + x + PRE)
                g = d['guest']
                self.assertEqual(rc, 0, name)
                self.assertEqual((g['instructions_translated'], g['end']['reason']), (5, 'end_of_input'), (name, g['end']))

    def test_shift_group_6_sal_alias(self):
        # All six shift group 2 /6 (SAL) aliases match /4 (SHL) byte-for-byte in FEXCore.
        for name, sal, shl in (
            ('c0 m8, 1', 'c03001', 'c02001'),
            ('c1 m32, 5', 'c13005', 'c12005'),
            ('d0 m8, 1', 'd030', 'd020'),
            ('d1 eax, 1', 'd1f0', 'd1e0'),
            ('d2 m8, cl', 'd230', 'd220'),
            ('d3 eax, cl', 'd3f0', 'd3e0'),
        ):
            with self.subTest(name):
                d6, rc6 = run(PRE + sal + PRE)
                d4, rc4 = run(PRE + shl + PRE)
                self.assertEqual((rc6, rc4), (0, 0), name)
                self.assertEqual(d6['guest']['instructions_translated'], 5, name)
                self.assertEqual(region(d6), region(d4), name)

    def test_rep_strings_end_their_block(self):
        for name, x in REPS.items():
            with self.subTest(name):
                d, rc = run(PRE + x + PRE)
                g = d['guest']
                self.assertEqual(rc, 0, name)
                self.assertEqual((g['instructions_translated'], g['end']['reason']), (3, 'block_ending_instruction'), (name, g['end']))
                at = RIP + len(PRE) // 2
                self.assertEqual(g['end']['rip'], hex(at + len(x) // 2), name)
                # Literal exits: the instruction's own RIP (next pass) and the next instruction's (done).
                moves = sorted(r['guest_rip'] for r in d['code']['relocations'] if r['kind'] == 'guest_rip_move' and r['register'] == 0)
                self.assertEqual(moves, sorted([hex(at), hex(at + len(x) // 2)]), name)
                kinds = [s['kind'] for s in d['sites'] if s['kind'] in ('load', 'store')]
                self.assertEqual(kinds, {'mov': ['load', 'store'], 'sto': ['store'], 'lod': ['load'], 'cmp': ['load', 'load'],
                                         'sca': ['load']}[name.split()[-1][:3]], name)
                self.assertTrue(all(s['intent'] == ('write' if s['kind'] == 'store' else 'read') and s['rmw'] == 'none'
                                    for s in d['sites'] if s['kind'] in ('load', 'store')), name)

    def test_rip_relative_after_an_immediate(self):
        # [rip + disp] is relative to the end of the instruction, immediates included (SDM vol. 2 §2.2.1.6): shld/shrd imm8
        # (the pinned QEMU 7.2 is one byte low here), rorx imm8 and add imm8, each at 0x1000 with disp 0x100.
        for name, x, n in (('shld', '4c0fa4350001000020', 9), ('shrd', '4c0fac350001000005', 9), ('rorx', 'c4e3fbf0050001000005', 10),
                           ('add', '4883050001000005', 8)):
            with self.subTest(name):
                d, rc = run(x, 0x1000)
                moves = [int(r['guest_rip'], 16) for r in d['code']['relocations'] if r['kind'] == 'guest_rip_move' and r['register'] != 0]
                self.assertIn(0x1000 + n + 0x100, moves, (name, moves))

    def test_branches_end_block_with_normal_exit(self):
        for name, x in BRANCHES.items():
            with self.subTest(name):
                d, rc = run(PRE + x + PRE)
                g = d['guest']
                self.assertEqual(rc, 0, name)
                self.assertEqual((g['instructions_translated'], g['end']['reason']), (3, 'block_ending_instruction'), (name, g['end']))
                self.assertEqual(g['end']['rip'], hex(RIP + (len(PRE) + len(x)) // 2))

    def test_extended_blocks_continue_past_conditional_branches_only(self):
        # Extended blocks (--ext-conds N): a conditional branch (jcc, loop, jrcxz) no longer ends the block; the translation goes on
        # with the fall-through instructions, the taken edge stays an exit (a literal exit to the target) and the block ends where
        # the input does. Every other branch (jmp, call, ret, indirect) still ends it. The default keeps the rule above.
        conditional = re.compile(r'\b(j(?!mp)[a-z]+|loop[a-z]*)\b')
        for name, x in BRANCHES.items():
            with self.subTest(name):
                d, rc = run(PRE + x + PRE, RIP, '--ext-conds', '4')
                g = d['guest']
                self.assertEqual(rc, 0, name)
                end = RIP + (len(PRE) * 2 + len(x)) // 2
                if conditional.search(name):
                    self.assertEqual((g['instructions_translated'], g['end']['reason']), (5, 'end_of_input'), (name, g['end']))
                    self.assertEqual(g['end']['rip'], hex(end))
                    # taken edge: every conditional here has displacement 5 from its own end; fall-through exit: the input's end
                    moves = {int(r['guest_rip'], 16) for r in d['code']['relocations'] if r['kind'] == 'guest_rip_move'}
                    self.assertEqual(moves, {end, end - len(PRE) // 2 + 5}, (name, moves))
                else:
                    self.assertEqual((g['instructions_translated'], g['end']['reason']), (3, 'block_ending_instruction'), (name, g['end']))
                    self.assertEqual(g['end']['rip'], hex(RIP + (len(PRE) + len(x)) // 2))

    def test_extended_blocks_are_limited_by_the_resident_link_points(self):
        # Five conditional branches would make five taken exits plus the final one; a block has 4 link points (crates/abi
        # MAX_LINK_POINTS), so the unit is cut after the third (3 taken exits + the fall-through exit) at --ext-conds 4,
        # and --ext-conds 2 allows two conditional branches per unit.
        unit = PRE + '7505'
        for n, branches in ((4, 3), (2, 2)):
            with self.subTest(n):
                d, rc = run(unit * 5, RIP, '--ext-conds', str(n))
                g = d['guest']
                self.assertEqual(rc, 0)
                self.assertEqual((g['instructions_translated'], g['end']['reason']), (3 * branches, 'block_ending_instruction'), g['end'])
                self.assertEqual(g['end']['rip'], hex(RIP + len(unit) // 2 * branches))

    def test_o16_call_rel32_pushes_its_own_end_and_targets_rel32(self):
        # patch 0029: 66 e8 rel32 is 6 bytes; it pushes RIP + 6 (8 bytes) and exits to RIP + 6 + rel32
        d, rc = run('66e8fb000000', 0x1000)
        self.assertEqual(rc, 0)
        self.assertEqual(d['guest']['bytes_translated'], 6)
        moves = {int(r['guest_rip'], 16) for r in d['code']['relocations'] if r['kind'] == 'guest_rip_move'}
        self.assertEqual(moves, {0x1006, 0x1006 + 0xfb}, d['code']['relocations'])
        self.assertEqual([(x['kind'], x['width']) for x in d['sites'] if x['kind'] == 'push'], [('push', 8)])

    def test_decoder_failure_on_first_instruction_gives_no_code(self):
        # not FEX's NoExec/SIGSEGV block, and never an object file
        for name, x, reason in (('lone REX', '48', 'partial_decode'), ('lone 0f', '0f', 'partial_decode'), ('0f 01 without ModRM', '0f01', 'partial_decode'),
                                ('lone 66', '66', 'partial_decode'), ('f3 48', 'f348', 'partial_decode')):
            with self.subTest(name), tempfile.TemporaryDirectory() as tmp:
                obj = Path(tmp) / 'o.bin'
                d, rc = run(x, RIP, '--object', str(obj))
                self.assertEqual((rc, d['status']), (1, 'no_code'), name)
                self.assertEqual((d['guest']['instructions_translated'], d['guest']['end']['rip'], d['guest']['end']['reason']), (0, hex(RIP), reason), name)
                self.assertNotIn('hex', d.get('code', {}))
                self.assertFalse(obj.exists(), name)

    def test_instruction_too_long(self):
        # Over 15 bytes (SDM Vol.3 Interrupt 13: #GP(0)): 15 prefixes; a 16-byte mov (its imm32 ends past byte 15); a 16th
        # opcode byte. First: no code; mid-block: the block ends before it. Its 15-byte form translates.
        mov = '4ac7848300010000' + '00000000'
        for name, x in (('15 prefixes', '66' * 15 + '90'), ('16-byte mov', '66' * 4 + mov), ('16th opcode byte', '66' * 14 + '0f8500000000')):
            with self.subTest(name):
                d, rc = run(x)
                self.assertEqual((rc, d['guest']['end']['rip'], d['guest']['end']['reason']), (1, hex(RIP), 'instruction_too_long'), name)
                d, rc = run(PRE + x)
                self.assertEqual((rc, d['guest']['instructions_translated'], d['guest']['end']['reason']), (0, 2, 'instruction_too_long'), name)
        d, rc = run('66' * 3 + mov)
        self.assertEqual((rc, d['guest']['instructions_translated']), (0, 1))

    def test_decoder_failure_mid_block_ends_the_block_without_a_signal_block(self):
        ref, _ = run(PRE)
        for name, x, reason in (('lone REX', '48', 'partial_decode'), ('lone 0f', '0f', 'partial_decode'), ('lone 66', '66', 'partial_decode')):
            with self.subTest(name), tempfile.TemporaryDirectory() as tmp:
                obj = Path(tmp) / 'o.bin'
                d, rc = run(PRE + x, RIP, '--object', str(obj))
                self.assertEqual((rc, d['guest']['instructions_translated'], d['guest']['end']['reason']), (0, 2, reason), name)
                self.assertEqual(region(d), region(ref), name)   # nothing emitted for the undecodable bytes
                check_exits(self, d, Path(tmp), name)            # in particular no SIGSEGV/SIGILL pointer loads
                self.assertTrue(obj.exists())

    def test_no_object_unless_status_ok(self):
        for profile in ('slice1', None):
            with tempfile.TemporaryDirectory() as tmp:
                obj = Path(tmp) / 'o.bin'
                d, rc = run('48', RIP, '--object', str(obj), profile=profile)
                self.assertEqual(rc, 1)
                self.assertFalse(obj.exists(), profile)

    def test_sparse_pc_refused(self):
        for args in (['--profile', 'slice1', '--sparse-pc'], ['--sparse-pc', '--profile', 'slice1']):
            r = subprocess.run([FEXC, *args, '--hex', '90', '--rip', '0x1000'], capture_output=True, text=True)
            self.assertEqual(r.returncode, 2, args)

    def test_no_skippable_site_in_any_admitted_form(self):
        # branches inside one guest instruction's native range that jump over a recorded access (rcl/rcr by a zero count
        # were such forms and are cut); and no memory form without any access
        scan_skips.FEXC = FEXC
        cut, bad, fixtures = scan_skips.scan()
        self.assertEqual(bad, {})
        self.assertGreaterEqual(fixtures, 60)
        self.assertTrue(cut and all(k == 'enter [rsp]' or (k.startswith(('rcl', 'rcr')) and '[rax]' in k) for k in cut), cut)

    def test_object_matches_json(self):
        with tempfile.TemporaryDirectory() as tmp:
            for x in (PRE + '488b00', PRE + SYSTEM['cli'], PRE + '7505'):
                obj = Path(tmp) / 'o.bin'
                d, rc = run(x, RIP, '--object', str(obj))
                self.assertEqual(rc, 0)
                o = fexc_compile.read_object(obj)
                self.assertEqual(fexc_compile.object_vs_json(o, d), [])
                self.assertEqual((o['profile'], o['settings']), (1, 4))   # slice1; only the dense PC table is on
                self.assertTrue(all(s[24] == 1 for s in o['sites']))      # located
                self.assertEqual(o['pre_nzcv'], d['state_abi']['state_offsets']['natemu_pre_nzcv_register'])   # x25
            d, _ = run(PRE + SYSTEM['cli'], RIP, '--object', str(obj))
            self.assertEqual(fexc_compile.END_REASONS[fexc_compile.read_object(obj)['end_reason']], 'system_instruction')

    # M2 checkpoint C: (hex, operand width, intent) of 32-bit forms with an FS operand, one of each class the per-opcode
    # checks left out or trapped on; the admission sweep (crates/host, every_limited_fs_form_is_checked_or_refused) has all.
    LIMITED = [('648b0f', 4, 'read'), ('64890f', 4, 'write'), ('64a114000000', 4, 'read'), ('64a214000000', 1, 'write'),
               ('64d7', 1, 'read'), ('640fb60f', 1, 'read'), ('64660fbf0f', 2, 'read'), ('64ff03', 4, 'write'),
               ('6483030a', 4, 'write'), ('64f713', 4, 'write'), ('64d123', 4, 'write'), ('64ff33', 4, 'read'),
               ('648f03', 4, 'write'), ('64ff13', 4, 'read'), ('f0640103', 4, 'write'), ('f0640fb10b', 4, 'write'),
               ('640fc103', 4, 'write'), ('640fab03', 4, 'write'), ('640fba2b07', 4, 'write'), ('640fa303', 4, 'read'),
               ('f3640f1103', 4, 'write'), ('f2640f1003', 8, 'read'), ('640f1003', 16, 'read'), ('640f2903', 16, 'write'),
               ('640f6f03', 8, 'read'), ('64d903', 4, 'read'), ('64dd1b', 8, 'write'), ('64df03', 2, 'read'),
               ('64f733', 4, 'read'), ('64c703efbeadde', 4, 'write'), ('640f9403', 1, 'write'), ('640fc70b', 8, 'write'),
               ('643903', 4, 'read'), ('64833b00', 4, 'read'), ('64c5fc1003', 32, 'read')]

    def test_limited_segment_operand_check(self):
        """--fs-limited/--gs-limited: one operand check per instruction, before every access through the segment, with the
        operand's width and intent; the base comes from the check alone (no load of fs_cached/gs_cached); the object and the
        precision checker agree with it."""
        import replay, verify_precision
        with tempfile.TemporaryDirectory() as t:
            path = Path(t) / 'o.bin'
            for form, width, intent in self.LIMITED:
                for prefix, seg, flag, cached in [('64', 'fs', '--fs-limited', 1000), ('65', 'gs', '--gs-limited', 992)]:
                    form = form.replace('64', prefix, 1)
                    for extra in [(), ('--max-insts', '1')]:
                        with self.subTest(form=form, extra=extra):
                            hexs = form if extra else '83c701' + form + '83c601'
                            data, rc = run(hexs, RIP, '--bitness', '32', flag, *extra, '--object', str(path))
                            self.assertEqual((rc, data['status']), (0, 'ok'))
                            at = 0 if extra else 3
                            self.assertTrue(data['guest']['instructions'][1 if at else 0]['translated'])
                            code = bytes.fromhex(data['code']['hex'])
                            check, = (s for s in data['sites'] if s['kind'] == 'segment')
                            self.assertEqual((check['guest_offset'], check['segment'], check['width'], check['intent']), (at, seg, width, intent))
                            start = access_sites.segment_check_start(check, code)
                            self.assertIsNotNone(start)
                            through = [s for s in data['sites'] if s['guest_offset'] == at and s['segment'] == seg and
                                       s['kind'] in ('load', 'store', 'swap', 'atomic', 'load_pair', 'store_pair')]
                            self.assertTrue(through and all(s['native_offset'] > check['imm'] for s in through))
                            # Every other site of the instruction is its stack's (push, pop, call).
                            self.assertTrue(all(s['segment'] == 'ss' and s['kind'] in ('push', 'pop')
                                                for s in data['sites'] if s['guest_offset'] == at and s['segment'] != seg and s['kind'] in
                                                ('load', 'store', 'swap', 'atomic', 'load_pair', 'store_pair', 'push', 'pop')))
                            # No load of the segment's base field anywhere in the unit.
                            load = (0xb9400380 | (cached // 4) << 10, 0xf9400380 | (cached // 8) << 10)   # ldr wN|xN, [x28, #cached]
                            end = data['code']['layout']['code_region_end']
                            self.assertFalse([o for o in range(4, end, 4) if struct.unpack_from('<I', code, o)[0] & ~31 in load])
                            obj = fexc_compile.read_object(path)
                            self.assertEqual(obj['version'], 8)
                            self.assertEqual(fexc_compile.object_vs_json(obj, data), [])
                            self.assertEqual(verify_precision.verify(data, Path(t))[0], [])
                            binary = path.read_bytes()
                            reply = struct.pack('<5I', 0, 0, len(binary), 0, 0) + binary
                            self.assertIsNone(replay.only_moves(reply, reply))

    def test_limited_segment_bits_change_nothing_else(self):
        """Without the bits no unit has a check (the code is what FEX made before the checks existed, with the base loaded from
        the guest-state page), and its FS/GS access sites carry the segment; with a bit, a unit without an operand through
        that segment is the same code; an instruction that accesses nothing (LEA, a prefetch, a hint NOP) has no check; 64-bit
        code refuses the arguments."""
        for form, _, _ in self.LIMITED:
            flat, rc = run('83c701' + form + '83c601', RIP, '--bitness', '32')
            self.assertEqual(rc, 0)
            self.assertFalse([s for s in flat['sites'] if s['kind'] == 'segment'], form)
            self.assertTrue([s for s in flat['sites'] if s['segment'] == 'fs'], form)
            other, rc = run('83c701' + form + '83c601', RIP, '--bitness', '32', '--gs-limited')
            self.assertEqual((rc, other['code']['hex'], other['sites']), (0, flat['code']['hex'], flat['sites']), form)
        for form in ['648d03', '640f1803', '640f1f03', '8b03', '648bc3']:
            d, rc = run('83c701' + form + '83c601', RIP, '--bitness', '32', '--fs-limited', '--gs-limited')
            self.assertEqual(rc, 0)
            self.assertFalse([s for s in d['sites'] if s['kind'] == 'segment' or s['segment'] in ('fs', 'gs')], form)
        r = subprocess.run([FEXC, '--profile', 'slice1', '--hex', '648b03', '--rip', hex(RIP), '--fs-limited'], capture_output=True, text=True)
        self.assertNotEqual(r.returncode, 0)
        # 64-bit code's sites keep DS for an FS/GS operand (their objects are unchanged).
        d, rc = run('648b03c3', RIP)
        self.assertEqual((rc, [s['segment'] for s in d['sites'] if s['kind'] == 'load']), (0, ['ds', 'ss']))

    def test_limited_segment_offsets(self):
        """The checked offset's register is the address every access adds the base to: one `add wA, wOffset, wBase` (or
        `add wA, wBase, wOffset`) between the check and the access, for each addressing form; BT's register index and XLAT's
        AL are in the offset; POP m's check follows its stack read."""
        for form in ['648b0d44332211', '648b0b', '648b4b10', '648b8b00100000', '648b0c9b', '648b4c9b08', '648b0c24', '648b4d00',
                     '648b4c2410', '64a144332211', '64d7', '640fab0b', '648f03', '648f0424']:
            with self.subTest(form=form):
                d, rc = run(form, RIP, '--bitness', '32', '--fs-limited', '--max-insts', '1')
                self.assertEqual(rc, 0)
                code = bytes.fromhex(d['code']['hex'])
                check, = (s for s in d['sites'] if s['kind'] == 'segment')
                access = min((s for s in d['sites'] if s['segment'] == 'fs' and s['kind'] in ('load', 'store')), key=lambda s: s['native_offset'])
                base = struct.unpack_from('<I', code, check['imm'])[0] & 31
                adds = [struct.unpack_from('<I', code, o)[0] for o in range(check['imm'] + 4, access['native_offset'], 4)]
                want = {0x0b000000 | base << 16 | check['base_reg'] << 5 | access['base_reg'], 0x0b000000 | check['base_reg'] << 16 | base << 5 | access['base_reg']}
                self.assertTrue(want & set(adds), form)
                if form.startswith('648f'):
                    pop, = (s for s in d['sites'] if s['kind'] == 'pop')
                    self.assertLess(pop['native_offset'], check['access_native_offset'] - 32)

    def test_max_instructions_still_works(self):
        d, rc = run(PRE + PRE, RIP, '--max-insts', '3')
        self.assertEqual((rc, d['guest']['instructions_translated'], d['guest']['end']['reason']), (0, 3, 'max_instructions'))

    def test_block_over_32k_after_far_branch_restart(self):
        # 1500 x `mov qword ptr [rbx+8], rax` (48 89 43 08): split checks and stubs push the block past tbnz's 32 KiB
        # range, FEX restarts with far branches; the PC table must hold one entry per instruction, in order, and the
        # checks (far form) must verify.
        import verify_precision
        d, rc = run('48894308' * 1500, RIP, '--max-insts', '1500')
        self.assertEqual((rc, d['guest']['instructions_translated']), (0, 1500))
        self.assertGreater(d['code']['layout']['code_region_end'], 32768)
        entries = d['pc_table']['entries']
        self.assertEqual([e['guest_offset'] for e in entries], [0] + [4 * k for k in range(1500)])
        # The block entry and its first instruction share native offset 4 (no stop check before it, E1b); then one
        # strictly increasing offset per instruction.
        native = [e['native_offset'] for e in entries]
        self.assertEqual(native[:2], [4, 4])
        self.assertEqual(native[1:], sorted(set(native[1:])))
        with tempfile.TemporaryDirectory() as t:
            self.assertEqual(verify_precision.verify(d, Path(t))[0], [])

    def test_window_end_inside_instruction_is_not_a_cut(self):
        # 0f 01 with its ModRM byte missing: the fetch runs out of window; the decoder's own reason is kept.
        d, rc = run(PRE + '0f01')
        self.assertEqual((rc, d['guest']['instructions_translated'], d['guest']['end']['reason']), (0, 2, 'partial_decode'))

    def test_profile_rules(self):
        # M2: 32-bit code is accepted, with the push-run stack option (task 4: 4-byte stack slots) but not with the CPL-0 options
        for flag, rc in (([], 0), (['--push-run'], 0), (['--cpl0'], 2), (['--tsc'], 2)):   # (the inline CPL-0 forms are 64-bit code's)
            r = subprocess.run([FEXC, '--profile', 'slice1', '--bitness', '32', *flag, '--hex', '90', '--rip', '0x1000'], capture_output=True, text=True)
            self.assertEqual(r.returncode, rc, flag)
        for flag in ('--multiblock', '--no-end-marker'):   # --no-end-marker is a no-op, but --multiblock must be refused
            r = subprocess.run([FEXC, '--profile', 'slice1', flag, '--hex', '90', '--rip', '0x1000'], capture_output=True, text=True)
            self.assertEqual(r.returncode, 2 if flag == '--multiblock' else 0, flag)
        r = subprocess.run([FEXC, '--profile', 'slice1', '--feature', 'flagm=0', '--hex', '90', '--rip', '0x1000'], capture_output=True, text=True)
        self.assertEqual(r.returncode, 2)

    def test_profile_recorded(self):
        d, _ = run(PRE)
        s = d['settings']
        self.assertEqual((s['profile'], s['block_cutting'], s['exits'], s['tso'], s['multiblock'], s['dense_pc_table'], s['end_marker']),
                         ('slice1', 'allowlist', 'dispatcher_gate', False, False, True, False))
        self.assertTrue(d['features']['host_features']['flagm'])
        self.assertEqual(d['features']['required_by_settings_profile'], 'flagm')
        d, _ = run(PRE, profile=None)
        s = d['settings']
        self.assertEqual((s['profile'], s['block_cutting'], s['exits'], s['tso'], s['end_marker']), ('default', 'none', 'linked', True, True))

    def test_default_profile_does_not_cut(self):
        # the same system instructions translate (or fail) as before in the default profile: no cut is ever reported
        for x in (SYSTEM['mov cr3,rax'], SYSTEM['cli'], UNSUPPORTED['repne movsb']):
            d, rc = run(PRE + x + PRE, profile=None)
            self.assertNotIn(d['guest']['end']['reason'], ('system_instruction', 'unsupported_form'))
            self.assertNotIn('cut_opcode', d['guest']['end'])


# The code touches no emulator data, and its only ways out are the resident's: a literal exit is exactly a guest-RIP move
# into x0 then `svc #1` (the resident links it), a computed one `mov x0, xR` then the placeholder `b .` at a
# dispatch_branch relocation (the resident relocates it to its dispatcher). The only other `svc`s are the 128/64
# division's (verify_precision.py P11 checks its #DE branch) and I6b's helpers' (`svc #5`, `#6`, each right after a `movz w0`);
# there is no `bl` (no stop check: E1b unlinks instead).
def literal_exits(d):
    return sorted(r['guest_rip'] for r in d['code']['relocations'] if r['kind'] == 'guest_rip_move' and r['register'] == 0)


# AFP fallback chunk 3a: the guest forms (hex, assembled from Intel syntax once) whose DAZ/FTZ code the tests below pin.
FLUSH_IN = ['shl', 'ushr', 'cmeq', 'ushr', 'bic']                       # an operand flushed to a zero of its sign (mask in VTMP1)
FLUSH_OUT = ['shl', 'ushr', 'cmeq', 'ushr', 'and', 'fmul', 'bic']       # a result flushed, UFC and IXC raised for each lane flushed
# AFP accurate plan chunk 6b: each DAZ input flush sits behind its exact screen (register copies, `mov`, left out of the lists)
SCREEN_V = ['dup', 'cmtst', 'uminv', 'fmov', 'add', 'cbz']   # a 128-bit source: all lanes' exponent fields nonzero skips the flush
SCREEN_S = ['fmov', 'and', 'cbnz']                           # a scalar source: lane 0's exponent field nonzero skips it
AFP_FP = {   # name -> hex: SSE/AVX floating-point forms of every class of FlushRuleOf (register operands, so each is one block)
    'addps': '0f58ca', 'subpd': '660f5cca', 'mulss': 'f30f59ca', 'divsd': 'f20f5eca', 'sqrtps': '0f51ca', 'minps': '0f5dca', 'maxsd': 'f20f5fca',
    'haddps': 'f20f7cca', 'addsubpd': '660fd0ca', 'dpps': '660f3a40ca ff'.replace(' ', ''), 'cmpltps': '0fc2ca01', 'cmpeqss': 'f30fc2ca00',
    'comiss': '0f2fca', 'ucomisd': '660f2eca', 'cvtps2pd': '0f5aca', 'cvtpd2ps': '660f5aca', 'cvtss2sd': 'f30f5aca', 'cvtsd2ss': 'f20f5aca',
    'cvtps2dq': '660f5bca', 'cvttsd2si': 'f2480f2cc2', 'roundps': '660f3a08ca04', 'rcpps': '0f53ca', 'rsqrtss': 'f30f52ca',
    'vfmadd231ps': 'c4e269b8cb', 'vfnmsub213sd': 'c4e2e9afcb', 'vmulps ymm': 'c5ec59cb', 'vdivpd ymm': 'c5ed5ecb', 'vcvtps2ph': 'c4e3791dd100',
    'vcvtpd2ps ymm': 'c5fd5aca', 'vcvtps2pd ymm': 'c5fc5aca', 'vhaddpd ymm': 'c5ed7ccb',
}


@unittest.skipUnless(os.access(FEXC, os.X_OK), f'fexc not built: {FEXC} (set $FEXC)')
class AfpFlush(unittest.TestCase):
    """AFP fallback chunk 3a: `--daz` and `--ftz` (the host sends them only without AFP) and their software flushes. Their semantics
    are checked by differential runs against the M4's own FIZ/FZ code on the M4 (the work's gate); these pin where the code goes."""
    AFP0 = ['--feature', 'afp=0']

    def words(self, hexs, *extra):
        d, rc = run(hexs, RIP, *extra)
        self.assertEqual(rc, 0, (hexs, extra))
        lay = d['code']['layout']
        code = bytes.fromhex(d['code']['hex'])
        lits = [(r['offset'], r['size']) for r in d['code']['relocations'] if r['kind'] == 'guest_rip_literal']
        with tempfile.TemporaryDirectory() as t:
            dis = native_code.disassemble(code, lay['code_region_end'], Path(t), lits)
        mn = [re.split(r'[. ]', x.strip())[0] for o, x in sorted(dis.items()) if o >= lay['code_region_begin']]
        self.assertEqual(lay['spill_bytes'], 0, (hexs, extra))
        return mn, region(d)

    def test_round_with_its_own_mode_does_not_switch_fpcr(self):
        # Two FPCR writes cost about 18 ns on an M4 (Java's Math.floor is ROUNDSD): the immediate's FRINT gives the value, and with
        # imm8 bit 3 clear a FRINTX beside it raises PE.
        forms = {'roundps': '660f3a08ca', 'roundpd': '660f3a09ca', 'roundss': '660f3a0aca', 'roundsd': '660f3a0bca',
                 'vroundsd': 'c4e3690bcb', 'vroundps ymm': 'c4e37d08ca'}
        for afp in ([], self.AFP0):
            for name, h in forms.items():
                for imm, op in ((0, 'frintn'), (1, 'frintm'), (2, 'frintp'), (3, 'frintz'), (4, None), (9, 'frintm'), (12, 'frinti')):
                    mn, code = self.words(f'{h}{imm:02x}', *afp)
                    n = 2 if 'ymm' in name else 1
                    want = ([op] if op else []) * n + ['frintx'] * (0 if imm & 8 else n)
                    self.assertEqual(sorted(m for m in mn if m.startswith('frint')), sorted(want), (name, imm, afp))
                    writes = [w for w, in struct.iter_unpack('<I', code) if w & ~31 == 0xd51b4400]   # msr fpcr, xT
                    self.assertEqual(writes, [], (name, imm, afp))

    def test_a_host_with_afp_ignores_both_keys(self):
        for name, h in AFP_FP.items():
            for extra in ([], ['--simd-unmasked', '0x20']):
                base = run(h, RIP, *extra)[0]
                for keys in (['--daz'], ['--ftz'], ['--daz', '--ftz']):
                    self.assertEqual(region(run(h, RIP, *extra, *keys)[0]), region(base), (name, keys, extra))

    def test_no_keys_no_change_without_afp(self):
        # (the common mode: the replay of the recorded streams with afp=0 added, against the previous compiler, pins the rest)
        for name, h in AFP_FP.items():
            if name in ('rcpps', 'rsqrtss'): continue   # their SDM fix-up (ApproxSdm) has compares of its own
            mn, _ = self.words(h, *self.AFP0)
            self.assertFalse({'cmeq'} & set(mn), name)

    def test_daz_alone_flushes_every_fp_source_first(self):
        def before(name_or_hex, op, *extra):   # the instructions before the first `op`, register copies left out
            mn, _ = self.words(AFP_FP.get(name_or_hex, name_or_hex), *self.AFP0, '--daz', *extra)
            return [m for m in mn[:mn.index(op)] if m != 'mov']
        V, S = SCREEN_V + FLUSH_IN, SCREEN_S + FLUSH_IN
        self.assertEqual(before('addps', 'fadd'), V * 2)
        self.assertEqual(before('0f58c9', 'fadd'), V)   # addps xmm1, xmm1: one value, flushed once
        self.assertEqual(before('vfmadd231ps', 'fmla')[:3 * len(V)], V * 3)
        self.assertEqual(before('minps', 'fcmgt'), V * 2)   # row 4 covers MIN/MAX: both sources, then the compare
        self.assertEqual(before('comiss', 'fcmpe'), S * 2)
        self.assertEqual(before('mulss', 'fmul')[-len(S):], S)   # a scalar source: lane 0's screen
        self.assertEqual(before('cvtps2dq', 'frint32x'), V)   # to integer: the source only (the FRINT's integral result is not flushed again)
        self.assertEqual(self.words(AFP_FP['cvtps2dq'], *self.AFP0, '--daz')[0].count('cmeq'), 1)
        self.assertEqual(before('vcvtps2ph', 'fcvtn')[-len(V):], V)   # VCVTPS2PH honours DAZ (the imm8 rounding-mode FPCR switch comes first)
        # DPPS: every FP op's inputs: both factors, the products, the first add level's sums
        mn, _ = self.words(AFP_FP['dpps'], *self.AFP0, '--daz')
        self.assertEqual(mn.count('shl'), 4, mn)
        self.assertEqual(mn.count('faddp'), 2, mn)
        # the screen's branch only skips forward over the flush's own five words, and no key but DAZ has one
        for h in ('addps', 'mulss', 'divsd'):
            self.assertNotIn('uminv', self.words(AFP_FP[h], *self.AFP0, '--ftz')[0], h)
            self.assertNotIn('uminv', self.words(AFP_FP[h], *self.AFP0)[0], h)

    def test_ftz_alone_flushes_the_results_that_x86_flushes_and_raises_ue_and_pe(self):
        def after(name, op, *extra):   # the instructions after the first `op`
            mn, _ = self.words(AFP_FP[name], *self.AFP0, '--ftz', *extra)
            return mn[mn.index(op) + 1:]
        self.assertEqual(after('addps', 'fadd')[:7], FLUSH_OUT)
        mn, _ = self.words(AFP_FP['mulss'], *self.AFP0, '--ftz')   # the scalar's result is inserted into element 0, then flushed
        self.assertEqual(mn[mn.index('shl'):][:7], FLUSH_OUT)
        self.assertLess(mn.index('fmul'), mn.index('shl'))
        self.assertEqual(after('vfmadd231ps', 'fmla')[:7], FLUSH_OUT)
        for name in ('minps', 'maxsd', 'sqrtps', 'cmpltps', 'comiss', 'cvtps2dq', 'cvttsd2si', 'roundps', 'vcvtps2ph', 'cvtss2sd'):
            self.assertNotIn('cmeq', self.words(AFP_FP[name], *self.AFP0, '--ftz')[0], name)   # no FTZ on them
        for name in ('cvtpd2ps', 'cvtsd2ss'):   # the narrowing converts to single
            self.assertEqual(self.words(AFP_FP[name], *self.AFP0, '--ftz')[0].count('fmul'), 1, name)
        for name in ('rcpps', 'rsqrtss'):   # neither flush: their SDM fix-up gives x86's result under any key (ApproxSdm)
            for keys in (['--daz'], ['--ftz'], ['--daz', '--ftz']):
                self.assertEqual(self.words(AFP_FP[name], *self.AFP0, *keys)[0], self.words(AFP_FP[name], *self.AFP0)[0], (name, keys))
        self.assertEqual(self.words(AFP_FP['dpps'], *self.AFP0, '--ftz')[0].count('fmul'), 4)   # products and both add levels

    def test_daz_and_ftz_together_use_fz_and_flush_only_what_min_max_select(self):
        for name, h in AFP_FP.items():
            both, _ = self.words(h, *self.AFP0, '--daz', '--ftz')
            plain, _ = self.words(h, *self.AFP0)
            if name in ('minps', 'maxsd'):
                core = both[:both.index('svc')]
                while core[-1] in ('mov', 'movk', 'msr'): core.pop()   # (the NZCV restore follows the flush)
                self.assertEqual(core[-5:], FLUSH_IN, name)   # the selected result, flushed with no flag
                self.assertEqual(both.count('cmeq'), 1, name)
            else:
                self.assertEqual(both, plain, name)

    def test_x87_instructions_are_left_alone(self):
        for h in ('dc00', 'd8c1', 'dec1', 'd9c0'):   # fadd qword [rax]; fadd st0, st1; faddp; fld st0
            plain, _ = self.words(h, *self.AFP0)
            for keys in (['--daz'], ['--ftz'], ['--daz', '--ftz']):
                self.assertEqual(self.words(h, *self.AFP0, *keys)[0], plain, (h, keys))

    def test_unmasked_pe_also_tests_ufc_under_effective_ftz(self):
        def mask(*extra):
            _, r = self.words('0f58ca', *extra, '--simd-unmasked', '0x20')
            m = [int.from_bytes(r[i:i + 4], 'little') for i in range(0, len(r), 4)]
            return [(w >> 5) & 0xffff for w in m if w & 0xffe0001f == 0x52800001][0]   # movz w1, #M
        self.assertEqual(mask(), 0x10)
        self.assertEqual(mask('--ftz'), 0x10)                     # a host with AFP: never
        self.assertEqual(mask(*self.AFP0), 0x10)
        self.assertEqual(mask(*self.AFP0, '--daz'), 0x10)
        self.assertEqual(mask(*self.AFP0, '--ftz'), 0x18)
        self.assertEqual(mask(*self.AFP0, '--ftz', '--daz'), 0x18)

    def lines(self, hexs, *extra):
        d, rc = run(hexs, RIP, *extra)
        self.assertEqual(rc, 0, (hexs, extra))
        lay = d['code']['layout']
        lits = [(r['offset'], r['size']) for r in d['code']['relocations'] if r['kind'] == 'guest_rip_literal']
        with tempfile.TemporaryDirectory() as t:
            dis = native_code.disassemble(bytes.fromhex(d['code']['hex']), lay['code_region_end'], Path(t), lits)
        return [x.strip() for o, x in sorted(dis.items()) if o >= lay['code_region_begin']]

    @staticmethod
    def fma_sources_are_distinct(code):
        """Value-number the vector registers through the block (a move copies a value, any other write makes a value of its
        mnemonic and the values it reads; a partial write also reads the old destination); every scalar FMA must read three
        different values, which holds for `vfmadd* xmmA, xmmB, [mem]` with A, B and the load all different. A move of the upper
        bits into a register that holds a source before the FMA reads it (the defect) makes two of the three the same value."""
        val, found = {}, 0
        def v(r): return val.get(r, ('init', r))
        for ln in code:
            m = re.match(r'([a-z0-9]+)(?:\.\w+)?\s+(.*)', ln)
            if not m: continue
            op, rest = m.groups()
            regs = re.findall(r'\b[vsdqhb](\d+)\b(?!\s*,?\s*\[x)', rest)
            ops = [x.strip() for x in re.split(r',\s*(?![^\[]*\])', rest)]
            if op in ('fmadd', 'fmsub', 'fnmadd', 'fnmsub') and re.match(r'[sd]\d+$', ops[0]):
                srcs = [v(x[1:]) for x in ops[1:4]]
                found += 1
                if len(set(srcs)) != 3: return None
                val[ops[0][1:]] = (op, *srcs)
            elif re.match(r'[vsdqhb]\d+(\[\d+\])?$', ops[0]) and op not in ('str', 'stp', 'fcmp', 'fcmpe', 'cmp'):
                d = re.match(r'[vsdqhb](\d+)', ops[0]).group(1)
                ins = [v(re.match(r'[vsdqhb](\d+)', x).group(1)) if re.match(r'[vsdqhb]\d+(\[\d+\])?$', x) else x for x in ops[1:]]
                if op in ('mov', 'orr') and len(ops) == 2 or (op == 'orr' and len(set(ops[1:])) == 1):
                    val[d] = ins[0]   # mov.16b vD, vN; orr.16b vD, vN, vN
                elif op == 'mov' and '[' in ops[0] or op in ('ins', 'bsl', 'bif', 'bit', 'fmla', 'fmls'):
                    val[d] = (op, v(d), *ins)
                else:
                    val[d] = (op, *ins)
        return found

    def test_scalar_fma_with_a_memory_operand_reads_its_sources_before_they_are_overwritten(self):
        def enc(op, w, a, b):   # VEX.128.66.0F38.Wn op /r: xmm<a>, xmm<b>, [rbx]
            return bytes([0xc4, 0xe2 if a < 8 else 0x62, w << 7 | (~b & 15) << 3 | 1, op, (a & 7) << 3 | 3]).hex()
        n = 0
        # 132/213/231 x madd/msub/nmadd/nmsub x ss/sd; the destination register is one of the operands (A) and, in the second
        # block, the instruction after overwrites A, B and the loaded value's register so that all three die with the FMA
        for base in (0x99, 0xa9, 0xb9):
            for kind in (0, 2, 4, 6):
                for w in (0, 1):
                    for a, b in ((4, 0), (0, 4), (8, 1), (2, 3)):
                        h = enc(base + kind, w, a, b)
                        xor = lambda r: bytes([0xc5, 0xf8, 0x57, 0xc0 | (r & 7) << 3 | (r & 7)]).hex()   # vxorps xmm<r>, xmm0, xmm<r>... (r < 8)
                        for tail in ('', xor(a) if a < 8 else '', xor(b) if b < 8 else ''):
                            for extra in ([], ['--ftz'], ['--daz'], ['--daz', '--ftz']):
                                code = self.lines(h + tail, *self.AFP0, *extra)
                                got = self.fma_sources_are_distinct(code)
                                self.assertTrue(got, (h, tail, extra, code))
                                n += 1
        self.assertEqual(n, 3 * 4 * 2 * 4 * 3 * 4)

    def test_the_semantic_check_sees_the_clobbered_source(self):   # the defect's emitted code (i8 random-39: vfmadd213ss xmm4, xmm0, [mem])
        bad = ['ldr s2, [x6]', 'mov.16b v2, v20', 'fmadd s0, s16, s20, s2']
        good = ['ldr s2, [x6]', 'fmadd s0, s16, s20, s2', 'mov.16b v2, v20', 'mov.s v2[0], v0[0]']
        self.assertIsNone(self.fma_sources_are_distinct(bad))
        self.assertEqual(self.fma_sources_are_distinct(good), 1)

    def test_dpps_and_dppd_step_checks_follow_their_flush(self):
        # PlaceFlushes ran first, so a step's check goes after its flush (UFC and IXC are the step's own): O(p) F(lush) C(heck) per step
        def tokens(h):
            out, it = [], iter(self.lines(h, *self.AFP0, '--ftz', '--simd-unmasked', '0x20'))
            for ln in it:
                op = re.split(r'[. ]', ln)[0]
                if op == 'shl':
                    while not ln.startswith('bic'): ln = next(it)
                    out.append('F')
                elif op == 'mrs' and 'FPSR' in ln:
                    while not ln.startswith('msr'): ln = next(it)
                    out.append('C')
                elif op in ('fmul', 'faddp'): out.append('O')
            return ''.join(out)
        self.assertEqual(tokens('660f3a40caff'), 'OFC' * 3)      # DPPS: products, first and second add level
        self.assertEqual(tokens('660f3a41caff'), 'OFC' * 2)      # DPPD: products, the add
        self.assertEqual(tokens('c4e36d40caff'), 'OFC' * 6)      # VDPPS ymm: each half in turn
        self.assertEqual(tokens('c4e36941caff'), 'OFC' * 2)   # VDPPD xmm


# AFP fallback chunk 3b (rows 7, 8, 10): the software denormal tests and the FMA sanitizing are checked by running the emitted code natively
# (tools/fexc/exec_words.c, on the M4, whose FPCR the process leaves as an M2's: no AH, FZ clear) against an oracle written from the SDM.
_NATIVE = {}


def native_process():
    """This process's exec_words, started at the first use and again after one that ended."""
    if 'exe' not in _NATIVE:
        exe = Path(tempfile.mkdtemp(prefix='exec_words')) / 'exec_words'
        subprocess.run(['clang', '-O1', '-o', str(exe), str(HERE / 'exec_words.c')], check=True, capture_output=True)
        _NATIVE['exe'] = exe
    if 'process' not in _NATIVE:
        _NATIVE['process'] = subprocess.Popen([str(_NATIVE['exe'])], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    return _NATIVE['process']


def native_run(words, x=None, v=None, buf=b'', ptrs=(), fpcr=None):
    """Runs `words` with x[i], v[i] (128-bit ints), buf (8 KiB: x28 points at it) and x<reg> = buf + offset for `ptrs`, under FPCR `fpcr`
    (default the process's: an M2's, no AH; 6 is the M4 as natemu runs it); returns (x, v, buf) after."""
    x, v = list(x or [0] * 32), list(v or [0] * 32)
    inp = struct.pack('<QI', (1 << 64) - 1 if fpcr is None else fpcr, len(words)) + struct.pack(f'<{len(words)}I', *words) + struct.pack('<I', len(ptrs))
    for reg, off in ptrs: inp += struct.pack('<II', reg, off)
    inp += struct.pack('<32Q', *x) + b''.join(int(q).to_bytes(16, 'little') for q in v) + buf.ljust(8192, b'\0')
    p = native_process()
    try:
        p.stdin.write(inp); p.stdin.flush()
        out = p.stdout.read(768 + 8192)
    except BrokenPipeError: out = b''
    if len(out) != 768 + 8192:
        del _NATIVE['process']      # (the next run starts another)
        raise RuntimeError(f'the native code ended its process (exit status {p.wait()})')
    return (list(struct.unpack_from('<32Q', out, 0)), [int.from_bytes(out[256 + 16 * i:272 + 16 * i], 'little') for i in range(32)], out[768:])


def fp_class(x, e):
    """The IEEE class of the e-byte float bits x."""
    man, ex = (23, 8) if e == 4 else (52, 11)
    exp, frac = x >> man & (1 << ex) - 1, x & (1 << man) - 1
    return dict(den=exp == 0 and frac != 0, zero=exp == 0 and frac == 0, nan=exp == (1 << ex) - 1 and frac != 0,
                inf=exp == (1 << ex) - 1 and frac == 0, snan=exp == (1 << ex) - 1 and frac != 0 and not frac >> (man - 1), neg=bool(x >> (8 * e - 1)))


# One value per class for 4- and 8-byte floats: normal, denormals (smallest, largest, negative), the smallest normal, zeros, infinities, QNaN, SNaN.
VALUES = {4: dict(one=0x3f800000, den=0x00000001, dmax=0x007fffff, dneg=0x80000001, minn=0x00800000, zero=0, nzero=0x80000000,
                  inf=0x7f800000, ninf=0xff800000, qnan=0x7fc00000, snan=0x7f800001),
          8: dict(one=0x3ff0000000000000, den=1, dmax=0x000fffffffffffff, dneg=0x8000000000000001, minn=0x0010000000000000, zero=0,
                  nzero=0x8000000000000000, inf=0x7ff0000000000000, ninf=0xfff0000000000000, qnan=0x7ff8000000000000, snan=0x7ff0000000000001)}


def de_lane(kind, ops, e):
    """x86's DE for one lane (SDM Vol.1 11.5.2, the I5a runner's rules): a denormal operand, none beside a NaN operand (IE) or, for a
    divisor of zero, ZE (the dividend), a negative square root, an inf * 0 product."""
    c = [fp_class(o, e) for o in ops]
    if any(k['nan'] for k in c): return False
    den = [k['den'] for k in c]
    if kind == 'div': return (den[0] and not c[1]['zero']) or den[1]
    if kind == 'sqrt': return den[0] and not c[0]['neg']
    if kind == 'fma' and ((c[0]['inf'] and c[1]['zero']) or (c[0]['zero'] and c[1]['inf'])): return False
    return any(den)


def ie_lane(ops, e, name, lane=0):
    """x86's IE for a fused multiply-add lane (a, b, addend; SDM Vol.1 Table 14-17): an SNaN; inf * 0 unless the addend is a NaN; an infinite
    product and addend of opposite signs (`name`: vfmadd a*b + c, vfmsub a*b - c, vfnmadd -(a*b) + c, vfnmsub -(a*b) - c)."""
    a, b, c = (fp_class(o, e) for o in ops)
    if a['snan'] or b['snan'] or c['snan']: return True
    if a['nan'] or b['nan'] or c['nan']: return False
    if (a['inf'] and b['zero']) or (a['zero'] and b['inf']): return True
    pneg = name.startswith('vfnm')
    if 'addsub' in name: cneg = lane % 2 == 0      # (vfmaddsub: a*b - c in the even lanes, + c in the odd)
    elif 'subadd' in name: cneg = lane % 2 == 1    # (vfmsubadd: the reverse)
    else: cneg = name.startswith(('vfmsub', 'vfnmsub'))
    product_inf = (a['inf'] and not b['zero']) or (b['inf'] and not a['zero'])
    return product_inf and c['inf'] and (a['neg'] ^ b['neg'] ^ pneg) != (c['neg'] ^ cneg)


def native_words(hexs, *extra):
    key = (hexs, extra)
    if key not in _NATIVE:
        d, rc = run(hexs, RIP, *extra)
        assert rc == 0, key
        lay = d['code']['layout']
        code = bytes.fromhex(d['code']['hex'])
        lits = [(r['offset'], r['size']) for r in d['code']['relocations'] if r['kind'] == 'guest_rip_literal']
        with tempfile.TemporaryDirectory() as t:
            dis = native_code.disassemble(code, lay['code_region_end'], Path(t), lits)
        b, e = lay['code_region_begin'], lay['code_region_end']
        _NATIVE[key] = (list(struct.unpack(f'<{(e - b) // 4}I', code[b:e])), [dis[o].strip() for o in range(b, e, 4)], lay['spill_bytes'])
    return _NATIVE[key]


def soft_de_words(lines):
    """The number of words of `lines` that are the software flag's `and w1, wD, #0x80`."""
    return sum(l.startswith('and w1, w') and l.endswith('#0x80') for l in lines)


# SSE/AVX forms of the rules of DeRuleOf: (name, hex, kind, element bytes, lanes examined, source registers in operand order).
DE_FORMS = [
    ('addss', 'f30f58ca', 'bin', 4, 1, (1, 2)), ('addps', '0f58ca', 'bin', 4, 4, (1, 2)), ('addsd', 'f20f58ca', 'bin', 8, 1, (1, 2)),
    ('subpd', '660f5cca', 'bin', 8, 2, (1, 2)), ('mulps', '0f59ca', 'bin', 4, 4, (1, 2)), ('mulsd', 'f20f59ca', 'bin', 8, 1, (1, 2)),
    ('divss', 'f30f5eca', 'div', 4, 1, (1, 2)), ('divps', '0f5eca', 'div', 4, 4, (1, 2)), ('divsd', 'f20f5eca', 'div', 8, 1, (1, 2)),
    ('divpd', '660f5eca', 'div', 8, 2, (1, 2)), ('minps', '0f5dca', 'bin', 4, 4, (1, 2)), ('maxss', 'f30f5fca', 'bin', 4, 1, (1, 2)),
    ('minpd', '660f5dca', 'bin', 8, 2, (1, 2)), ('sqrtps', '0f51ca', 'sqrt', 4, 4, (2,)), ('sqrtss', 'f30f51ca', 'sqrt', 4, 1, (2,)),
    ('sqrtsd', 'f20f51ca', 'sqrt', 8, 1, (2,)), ('sqrtpd', '660f51ca', 'sqrt', 8, 2, (2,)),
    ('haddps', 'f20f7cca', 'hadd', 4, 4, (1, 2)), ('hsubpd', '660f7dca', 'hadd', 8, 2, (1, 2)),
    ('addsubps', 'f20fd0ca', 'bin', 4, 4, (1, 2)), ('addsubpd', '660fd0ca', 'bin', 8, 2, (1, 2)),
    ('cmpltps', '0fc2ca01', 'bin', 4, 4, (1, 2)), ('cmpeqss', 'f30fc2ca00', 'bin', 4, 1, (1, 2)), ('cmpnlepd', '660fc2ca06', 'bin', 8, 2, (1, 2)),
    ('comiss', '0f2fca', 'bin', 4, 1, (1, 2)), ('ucomisd', '660f2eca', 'bin', 8, 1, (1, 2)),
    ('cvtps2pd', '0f5aca', 'unary', 4, 2, (2,)), ('cvtss2sd', 'f30f5aca', 'unary', 4, 1, (2,)), ('cvtpd2ps', '660f5aca', 'unary', 8, 2, (2,)),
    ('cvtsd2ss', 'f20f5aca', 'unary', 8, 1, (2,)), ('vcvtps2ph', 'c4e3791dd100', 'unary', 4, 4, (2,)), ('vcvtps2pd ymm', 'c5fc5aca', 'unary', 4, 4, (2,)),
    ('vaddps', 'c5e858cb', 'bin', 4, 4, (2, 3)), ('vdivsd', 'c5eb5ecb', 'div', 8, 1, (2, 3)),
    ('vfmadd231ps', 'c4e269b8cb', 'fma', 4, 4, (2, 3, 1)), ('vfmadd231ss', 'c4e269b9cb', 'fma', 4, 1, (2, 3, 1)),
    ('vfmadd231pd', 'c4e2e9b8cb', 'fma', 8, 2, (2, 3, 1)), ('vfmadd231sd', 'c4e2e9b9cb', 'fma', 8, 1, (2, 3, 1)),
    ('vfmsub231ps', 'c4e269bacb', 'fma', 4, 4, (2, 3, 1)), ('vfnmadd231sd', 'c4e2e9bdcb', 'fma', 8, 1, (2, 3, 1)),
    ('vfnmsub231pd', 'c4e2e9becb', 'fma', 8, 2, (2, 3, 1)),
]


@unittest.skipUnless(os.access(FEXC, os.X_OK), f'fexc not built: {FEXC} (set $FEXC)')
class AfpDenormal(unittest.TestCase):
    """AFP fallback chunk 3b: rows 7 (SIMD DE), 8 (x87 DE) and 10 (FMA IE) without AFP, keyed on the exception being unmasked. The code is
    run natively and judged by the SDM's rules (de_lane, ie_lane), the way the runners judge the M4."""
    AFP0 = ['--feature', 'afp=0']

    @staticmethod
    def pack(lanes, e): return sum(l << 8 * e * k for k, l in enumerate(lanes))

    def check_word(self, form, extra, regs):
        """Runs the form up to its first SIMD check word (the software flag in) with xmm registers `regs` {n: 128-bit value}; x0."""
        words, lines, spills = native_words(form, *self.AFP0, *extra)
        self.assertEqual(spills, 0, form)
        i = next(k for k, l in enumerate(lines) if l.startswith('mrs x0, FPSR'))
        v = [0] * 32
        for n, bits in regs.items(): v[16 + n] = bits
        if extra == ('--simd-unmasked', '0x2'):
            self.assertTrue(lines[i + 1].startswith('and w1, w') and lines[i + 1].endswith('#0x80') and lines[i + 2] == 'orr w0, w0, w1', lines[i:i + 3])
            return native_run(words[:i + 3], v=v)[0][0]
        return native_run(words[:i + 1], v=v)[0][0]

    def test_simd_denormal_flag_follows_the_sdm(self):
        cl = ['one', 'den', 'dneg', 'zero', 'inf', 'qnan', 'snan']
        n = positive = 0
        for name, form, kind, e, lanes, srcs in DE_FORMS:
            if name.startswith(('vfmsub', 'vfnm')): continue   # (their sign-dependent IE, inf - inf, is judged against the M4's hardware below)
            val, per = VALUES[e], 16 // e
            junk = [val['snan'] if k % 2 else val['den'] for k in range(per)]   # lanes the form does not examine: never looked at
            combos = itertools.product(('one', 'den', 'zero', 'inf', 'qnan', 'snan'), repeat=3) if kind == 'fma' else itertools.product(cl, repeat=len(srcs))
            for combo in combos:
                for pos in sorted({0, lanes - 1} if kind != 'hadd' else {0, 1}):   # (hadd: the pair in a, or in b)
                    ops = [[val['one']] * lanes + junk[lanes:] for _ in srcs]
                    if kind == 'hadd':
                        ops[pos][0], ops[pos][1] = val[combo[0]], val[combo[1]]
                        want = any(de_lane('bin', [ops[s][2 * k], ops[s][2 * k + 1]], e) for s in range(2) for k in range(lanes // 2))
                    else:
                        for r, c in enumerate(combo): ops[r][pos] = val[c]
                        want = any(de_lane(kind, [ops[r][k] for r in range(len(srcs))], e) for k in range(lanes))
                    got = self.check_word(form, ('--simd-unmasked', '0x2'), {s: self.pack(ops[r], e) for r, s in enumerate(srcs)}) & 0x80 != 0
                    self.assertEqual(got, want, (name, pos, combo))
                    n += 1
                    positive += want
        self.assertGreater(n, 3000)
        self.assertGreater(positive, 500)
        self.assertGreater(n - positive, 1500)

    @needs_afp_host
    def test_simd_denormal_flag_is_the_m4s_idc(self):
        """The same forms compiled for a host with AFP and run under the M4's FPCR (AH, NEP: natemu's FPCR on the M4) raise IDC in hardware:
        the software flag of the code without AFP, run under an M2's FPCR, is that bit for every operand class (the plan's M2 = M4)."""
        cl = ['one', 'den', 'dmax', 'dneg', 'minn', 'zero', 'inf', 'qnan', 'snan']
        n = diff = 0
        for name, form, kind, e, lanes, srcs in DE_FORMS:
            val, per = VALUES[e], 16 // e
            junk = [val['snan'] if k % 2 else val['den'] for k in range(per)]
            words, lines, _ = native_words(form, '--simd-unmasked', '0x2')
            hw = words[:next(k for k, l in enumerate(lines) if l.startswith('mrs x0, FPSR')) + 1]
            for combo in (itertools.product(('one', 'den', 'zero', 'inf', 'ninf', 'qnan', 'snan'), repeat=3) if kind == 'fma' else itertools.product(cl, repeat=len(srcs))):
                for pos in sorted({0, lanes - 1} if kind != 'hadd' else {0, 1}):
                    ops = [[val['one']] * lanes + junk[lanes:] for _ in srcs]
                    if kind == 'hadd': ops[pos][0], ops[pos][1] = val[combo[0]], val[combo[1]]
                    else:
                        for r, c in enumerate(combo): ops[r][pos] = val[c]
                    regs = {s: self.pack(ops[r], e) for r, s in enumerate(srcs)}
                    v = [0] * 32
                    for r, bits in regs.items(): v[16 + r] = bits
                    m4 = native_run(hw, v=v, fpcr=6)[0][0] >> 7 & 1
                    got = self.check_word(form, ('--simd-unmasked', '0x2'), regs) >> 7 & 1
                    if got != m4:
                        diff += 1
                        print('differs from the M4:', name, pos, combo, 'software', got, 'hardware', m4)
                    n += 1
        self.assertEqual(diff, 0)
        self.assertGreater(n, 5000)

    def test_simd_denormal_code_exists_only_without_afp_and_with_de_unmasked(self):
        for extra in (['--simd-unmasked', '0x2'], ['--simd-unmasked', '0x3f']):
            self.assertEqual(soft_de_words(native_words('f30f58ca', *extra)[1]), 0, extra)   # a host with AFP: IDC is the hardware's
            self.assertEqual(soft_de_words(native_words('f30f58ca', *self.AFP0, *extra)[1]), 1, extra)
        for mask in ('0x0', '0x3d', '0x1', '0x20'):   # DE masked (decision B): no software test
            lines = native_words('f30f58ca', *self.AFP0, '--simd-unmasked', mask)[1]
            self.assertEqual(soft_de_words(lines), 0, mask)
            self.assertNotIn('cmeq.4s v3, v2, #0', lines, mask)
        # common mode (nothing unmasked): the plain code, with no vector compare at all
        self.assertFalse({'fcmeq', 'cmeq'} & {re.split(r'[. ]', l)[0] for l in native_words('f30f58ca', *self.AFP0)[1]})
        for name, form, kind, e, lanes, srcs in DE_FORMS:
            self.assertEqual(soft_de_words(native_words(form, *self.AFP0, '--simd-unmasked', '0x2')[1]), 1, name)
            self.assertEqual(soft_de_words(native_words(form, '--simd-unmasked', '0x2')[1]), 0, name)

    def test_half_precision_sources_have_no_software_flag(self):
        # VCVTPH2PS (xmm, ymm, memory): x86 raises no DE for a half denormal; the code is the plain check, and runs
        for form in ('c4e27913ca', 'c4e27d13ca', 'c4e2791300'):
            for mask in ('0x2', '0x3f'):
                words, lines, spills = native_words(form, *self.AFP0, '--simd-unmasked', mask)
                self.assertEqual((soft_de_words(lines), spills), (0, 0), (form, mask))
                self.assertFalse({'fmul.h'} & {l.split()[0] for l in lines}, (form, mask))
        words, lines, _ = native_words('c4e27913ca', *self.AFP0, '--simd-unmasked', '0x2')
        i = next(k for k, l in enumerate(lines) if l.startswith('mrs x0, FPSR'))
        x, _, _ = native_run(words[:i + 1], v=[0] * 18 + [0x3c000001] + [0] * 13)
        self.assertFalse(x[0] & 0x80)

    def first_de_check(self, form, extra, v, fpcr=None, soft=True, buf=b''):
        """The index of the first check (multiply, add level 1, add level 2 ...) of the form whose check word has IDC, or None: each check is
        run alone (a hit would branch to its stub), the earlier ones having passed."""
        words, lines, _ = native_words(form, *(self.AFP0 if soft else ()), *extra)
        checks = [k for k, l in enumerate(lines) if l.startswith('mrs x0, FPSR') and not lines[k + 1].startswith('orr x0, x0, #0x80')]
        for n, i in enumerate(checks):
            end = i + 3 if lines[i + 1].startswith('and w1, w') and lines[i + 1].endswith('#0x80') else i + 1
            if native_run(words[:end], v=v, fpcr=fpcr, buf=buf)[0][0] & 0x80: return n
        return None

    @needs_afp_host
    def test_dpps_and_dppd_add_levels_flag_denormal_products_and_sums_as_the_m4_does(self):
        rnd = random.Random(7)
        tiny32, tiny64 = 0x1c800000, 0x1f70000000000000   # 2^-70 and 2^-520: their square is an exact denormal, no UE
        hits = collections.Counter()
        for name, form, e, per in (('dpps ff', '660f3a40caff', 4, 4), ('dpps 71', '660f3a40ca71', 4, 4), ('dpps f1', '660f3a40caf1', 4, 4),
                                   ('dpps 3f', '660f3a40ca3f', 4, 4), ('dppd 33', '660f3a41ca33', 8, 2), ('dppd 31', '660f3a41ca31', 8, 2),
                                   ('dppd 3f', '660f3a41ca3f', 8, 2), ('vdpps 71', 'c4e36940cb71', 4, 4), ('vdppd ff', 'c4e36941cbff', 8, 2)):
            val = VALUES[e]
            pool = [val['one'], val['one'], val['one'], tiny32 if e == 4 else tiny64, val['den'], val['zero'], val['inf'], val['qnan'], val['neg'] if 'neg' in val else val['ninf']]
            cases = [([tiny32 if e == 4 else tiny64] + [val['one']] * (per - 1), [tiny32 if e == 4 else tiny64] + [0] * (per - 1))]   # the reviewer's: product 2^-140
            if e == 4: cases.append(([0x00800001, 0x80800000, 0, 0], [0x3f800000, 0x3f800000, 0, 0]))   # normal products whose sum is an exact denormal: level 2's input
            cases += [([rnd.choice(pool) for _ in range(per)], [rnd.choice(pool) for _ in range(per)]) for _ in range(150)]
            for a, b in cases:
                v = [0] * 32
                v[17], v[18] = self.pack(a, e), self.pack(b, e)
                if form.startswith('c4'): v[17], v[18], v[19] = 0, self.pack(b, e), self.pack(a, e)   # vdpps xmm1, xmm2, xmm3: xmm2 and xmm3 are read
                m4 = self.first_de_check(form, ('--simd-unmasked', '0x2'), v, fpcr=6, soft=False)
                sw = self.first_de_check(form, ('--simd-unmasked', '0x2'), v)
                self.assertEqual(sw, m4, (name, [hex(x) for x in a], [hex(x) for x in b]))
                hits[(name, m4)] += 1
        # VDPPS ymm: the upper halves of ymm2 and ymm3 are in the guest state (0xe0, 0xf0), each half in turn through its own levels
        pool = [0x3f800000, 0x3f800000, tiny32, 1, 0, 0x7fc00000, 0x00800001, 0x80800000]
        for imm in ('ff', '71', 'f3'):
            for _ in range(120):
                lo = [[rnd.choice(pool) for _ in range(4)] for _ in range(4)]
                v = [0] * 32
                v[18], v[19] = self.pack(lo[0], 4), self.pack(lo[1], 4)
                buf = bytearray(8192)
                buf[0xe0:0x100] = struct.pack('<8I', *lo[2], *lo[3])
                form = f'c4e36d40cb{imm}'
                m4 = self.first_de_check(form, ('--simd-unmasked', '0x2'), v, fpcr=6, soft=False, buf=bytes(buf))
                self.assertEqual(self.first_de_check(form, ('--simd-unmasked', '0x2'), v, buf=bytes(buf)), m4, (imm, lo))
                hits[('vdpps ymm', m4)] += 1
        self.assertTrue(hits[('vdpps ymm', None)] and any(hits[('vdpps ymm', k)] for k in range(1, 12)), hits)
        for name in ('dpps ff', 'dppd 33'):
            self.assertTrue(all(hits[(name, k)] for k in (None, 0, 1)), (name, hits))
        self.assertTrue(hits[('dpps ff', 2)], hits)   # a denormal sum of normal products reaches the second level

    def test_dpps_flags_its_multiplies_and_checks_each_step(self):
        words, lines, spills = native_words('660f3a40caff', *self.AFP0, '--simd-unmasked', '0x2')
        self.assertEqual(spills, 0)
        self.assertEqual(soft_de_words(lines), 1)   # the multiply's check carries the flag; the add levels set IDC in FPSR themselves
        self.assertEqual(sum(l.startswith('mrs x0, FPSR') for l in lines), 5)   # three checks and two IDC updates
        for d, want in ((1, True), (0x3f800000, False)):
            v = [0] * 17 + [self.pack([d, 0x3f800000, 0x3f800000, 0x3f800000], 4), self.pack([0x3f800000] * 4, 4)] + [0] * 13
            self.assertEqual(self.first_de_check('660f3a40caff', ('--simd-unmasked', '0x2'), v) is not None, want, d)
        # a denormal in an element the mask leaves out is not examined
        v = [0] * 17 + [self.pack([0x3f800000] * 3 + [1], 4), self.pack([0x3f800000] * 4, 4)] + [0] * 13
        self.assertIsNone(self.first_de_check('660f3a40ca7f', ('--simd-unmasked', '0x2'), v))

    # row 8
    X87 = [('fld m32', 'd903', 4, 'fld'), ('fld m64', 'dd03', 8, 'fld'), ('fadd m32', 'd803', 4, 'bin'), ('fadd m64', 'dc03', 8, 'bin'),
           ('fmul m32', 'd80b', 4, 'bin'), ('fcom m64', 'dc13', 8, 'bin'), ('fcomp m32', 'd81b', 4, 'bin'), ('fsub m64', 'dc23', 8, 'bin'),
           ('fsubr m32', 'd82b', 4, 'bin'), ('fdiv m64', 'dc33', 8, 'bin'), ('fdivr m64', 'dc3b', 8, 'divr'), ('fdivr m32', 'd83b', 4, 'divr')]

    def x87_check_word(self, form, mem, e, st0, extra=('--x87-unmasked', '0x2')):
        words, lines, spills = native_words(form, *self.AFP0, *extra)
        self.assertEqual(spills, 0, form)
        i = next(k for k, l in enumerate(lines) if l == 'ldrb w0, [x28, #0x412]')
        self.assertTrue(lines[i + 1].startswith('and w1, w') and lines[i + 1].endswith('#0x80') and lines[i + 2] == 'orr w0, w0, w1', lines[i:i + 3])
        j = next(k for k in range(i, len(lines)) if lines[k] == 'and w1, w0, w1')
        buf = bytearray(8192)
        buf[0x4b2] = 0 if st0 is None else 1               # valid tags: ST0 present or the stack empty (TOP, at 0x41b, is 0)
        if st0 is not None: buf[0x420:0x428] = st0.to_bytes(8, 'little')
        buf[0x1000:0x1000 + e] = mem.to_bytes(e, 'little')
        return native_run(words[:j + 1], buf=bytes(buf), ptrs=[(6, 0x1000)])[0][0]

    def test_x87_denormal_memory_operand_follows_the_sdm(self):
        n = 0
        for name, form, e, kind in self.X87:
            for m in ('one', 'den', 'dneg', 'dmax', 'minn', 'zero', 'inf', 'qnan', 'snan'):
                for r in (['none'] if kind == 'fld' else ['one', 'zero', 'den', 'inf', 'qnan', 'snan', 'none']):
                    st0 = None if r == 'none' else VALUES[8][r]
                    c0 = fp_class(st0, 8) if st0 is not None else None
                    want = fp_class(VALUES[e][m], e)['den'] and (kind == 'fld' or (st0 is not None and not c0['nan'] and not (kind == 'divr' and c0['zero'])))
                    x0 = self.x87_check_word(form, VALUES[e][m], e, st0)
                    self.assertEqual(bool(x0 & 0x80), want, (name, m, r, hex(x0)))   # (a double denormal in a register is an 80-bit normal: ST0 den is no DE)
                    if kind != 'fld' and r == 'none': self.assertTrue(x0 >> 8 & 1, 'the stack fault is in the word')
                    n += 1
        self.assertGreater(n, 400)

    @needs_afp_host
    def test_x87_denormal_flag_is_the_m4s_idc_except_where_the_m4_deviates(self):
        """As the SIMD test: the M4's x87 code (a host with AFP) under the M4's FPCR raises IDC for the same memory operands, but where the M4
        deviates from x86 (below); a denormal double in ST0 is left out: the M4 reports DE for it (deviation 4 of the boot-features plan)."""
        n = 0
        for name, form, e, kind in self.X87:
            words, lines, _ = native_words(form, '--x87-unmasked', '0x2')
            i = next(k for k, l in enumerate(lines) if l == 'ldrb w0, [x28, #0x412]')
            j = next(k for k in range(i, len(lines)) if lines[k] == 'and w1, w0, w1')
            for m in ('one', 'den', 'dneg', 'dmax', 'minn', 'zero', 'inf', 'qnan', 'snan'):
                for r in (['none'] if kind == 'fld' else ['one', 'zero', 'inf', 'qnan', 'snan', 'none']):
                    st0 = None if r == 'none' else VALUES[8][r]
                    buf = bytearray(8192)
                    buf[0x4b2] = 0 if st0 is None else 1
                    if st0 is not None: buf[0x420:0x428] = st0.to_bytes(8, 'little')
                    buf[0x1000:0x1000 + e] = VALUES[e][m].to_bytes(e, 'little')
                    hw = native_run(words[:j + 1], buf=bytes(buf), ptrs=[(6, 0x1000)], fpcr=6)[0][0] >> 7 & 1
                    got = self.x87_check_word(form, VALUES[e][m], e, st0) >> 7 & 1
                    # (the M4's conversion of a single to a double is an op of its own, which raises IDC whatever ST0 holds: m32 arithmetic
                    # beside a NaN, or FDIVR by zero, has DE there and in no x86)
                    m4_artefact = e == 4 and kind != 'fld' and fp_class(VALUES[e][m], e)['den'] and (r in ('qnan', 'snan') or (kind == 'divr' and r == 'zero'))
                    self.assertTrue(got == hw or (m4_artefact and (got, hw) == (0, 1)), (name, m, r, got, hw))
                    n += 1
        self.assertGreater(n, 400)

    def test_x87_denormal_code_only_without_afp_and_with_de_unmasked(self):
        for name, form, e, kind in self.X87:
            for extra in (['--x87-unmasked', '0x2'], ['--x87-unmasked', '0x3f']):
                self.assertEqual(soft_de_words(native_words(form, *extra)[1]), 0, name)   # a host with AFP
                self.assertEqual(soft_de_words(native_words(form, *self.AFP0, *extra)[1]), 1, name)
            for mask in ('0x0', '0x3d', '0x1'):   # DE masked: a host with AFP has none of it; without, the flag is or-ed into the pending byte (AfpX87 judges it)
                self.assertFalse(any(l.startswith('and w') and l.endswith('#0x80') for l in native_words(form, '--x87-unmasked', mask)[1]), (name, mask))
                # (fast mode with every x87 exception masked runs x87 in runs and has no such test: the `masked-x87-de` deviation;
                # accurate mode and any unmasked exception keep the per-operation wrapper and the test)
                has = lambda *more: any(l.startswith('and w') and l.endswith('#0x80') for l in native_words(form, *self.AFP0, '--x87-unmasked', mask, *more)[1])
                self.assertEqual(has(), mask != '0x0', (name, mask))
                self.assertTrue(has('--accurate'), (name, mask))
        # not the integer forms (fiadd m32, fiadd m16, fild), the register forms: no memory operand to test
        for form in ('da03', 'de03', 'df03', 'd8c1', 'dec1', 'd9c0', 'd8d1', 'dfe9', 'd9e4'):
            self.assertEqual(soft_de_words(native_words(form, *self.AFP0, '--x87-unmasked', '0x2')[1]), 0, form)

    # row 10
    def test_fma_inf_times_zero_with_a_qnan_addend_raises_no_ie_but_the_other_cases_do(self):
        cl = ['one', 'zero', 'inf', 'ninf', 'qnan', 'snan']
        n = 0
        for name, form, kind, e, lanes, srcs in [f for f in DE_FORMS if f[2] == 'fma']:
            val, per = VALUES[e], 16 // e
            words, lines, spills = native_words(form, *self.AFP0, '--simd-unmasked', '0x1')
            self.assertEqual(spills, 0, name)
            i = next(k for k, l in enumerate(lines) if l.startswith('mrs x0, FPSR'))
            for combo in itertools.product(cl, repeat=3):
                for pos in sorted({0, lanes - 1}):
                    ops = [[val['snan']] * per for _ in range(3)]       # (lanes not examined: SNaNs, which would raise IE if looked at)
                    for r in range(3):
                        for k in range(lanes): ops[r][k] = val['one']
                        ops[r][pos] = val[combo[r]]
                    want = any(ie_lane([ops[r][k] for r in range(3)], e, name, k) for k in range(lanes))
                    v = [0] * 32
                    for r, s in enumerate(srcs): v[16 + s] = self.pack(ops[r], e)
                    x, vs, _ = native_run(words[:i + 1], v=v)
                    self.assertEqual(bool(x[0] & 1), want, (name, pos, combo))
                    n += 1
        self.assertGreater(n, 2000)

    @needs_afp_host
    def test_fma_ie_is_the_m4s_ioc(self):
        """The IE of the FMA forms without AFP (sanitized) is the M4's hardware IOC (AH = 1), for every combination of operand classes."""
        n = 0
        for name, form, kind, e, lanes, srcs in [f for f in DE_FORMS if f[2] == 'fma']:
            val, per = VALUES[e], 16 // e
            words, lines, _ = native_words(form, '--simd-unmasked', '0x1')
            hw = words[:next(k for k, l in enumerate(lines) if l.startswith('mrs x0, FPSR')) + 1]
            sw, swl, _ = native_words(form, *self.AFP0, '--simd-unmasked', '0x1')
            sw = sw[:next(k for k, l in enumerate(swl) if l.startswith('mrs x0, FPSR')) + 1]
            for combo in itertools.product(('one', 'den', 'zero', 'inf', 'ninf', 'qnan', 'snan'), repeat=3):
                for pos in sorted({0, lanes - 1}):
                    ops = [[val['snan']] * per for _ in range(3)]
                    for r in range(3):
                        for k in range(lanes): ops[r][k] = val['one']
                        ops[r][pos] = val[combo[r]]
                    v = [0] * 32
                    for r, s in enumerate(srcs): v[16 + s] = self.pack(ops[r], e)
                    a, b = native_run(hw, v=v, fpcr=6)[0][0] & 1, native_run(sw, v=v)[0][0] & 1
                    self.assertEqual((a, b), (a, a), (name, pos, combo))
                    n += 1
        self.assertGreater(n, 2000)

    def test_fma_code_only_without_afp_and_with_ie_unmasked(self):
        for name, form, kind, e, lanes, srcs in [f for f in DE_FORMS if f[2] == 'fma']:
            sanitized = lambda *extra: sum(l.startswith('fcmeq') for l in native_words(form, *extra)[1])   # the three quiet compares
            self.assertEqual(sanitized(*self.AFP0, '--simd-unmasked', '0x1'), 3, name)
            self.assertEqual(sanitized('--simd-unmasked', '0x1'), 0, name)          # a host with AFP
            for mask in ('0x0', '0x3c', '0x20'):
                self.assertEqual(sanitized(*self.AFP0, '--simd-unmasked', mask), 0, (name, mask))   # IE masked: the plain code (decision D)

    def test_fma_results_are_unchanged_by_the_sanitizing(self):
        # normal operands: a*b + c exactly (small integers), lane by lane; with a QNaN addend the result is a NaN
        f32 = lambda f: struct.unpack('<I', struct.pack('<f', f))[0]
        for name in ('vfmadd231ps', 'vfmadd231ss'):
            name, form, kind, e, lanes, srcs = next(f for f in DE_FORMS if f[0] == name)
            words, lines, _ = native_words(form, *self.AFP0, '--simd-unmasked', '0x1')
            end = next(k for k, l in enumerate(lines) if l.startswith('mov w0, #'))   # the block's exit: the destination is written by then
            qn = 0x7fc00000
            v = [0] * 32
            v[16 + srcs[0]], v[16 + srcs[1]], v[16 + srcs[2]] = self.pack([f32(2.0)] * 4, 4), self.pack([f32(3.0)] * 4, 4), self.pack([f32(1.0), qn, f32(1.0), qn], 4)
            x, vs, _ = native_run(words[:end], v=v)
            dst = [vs[17] >> 32 * k & 0xffffffff for k in range(4)]
            self.assertEqual(struct.unpack('<f', struct.pack('<I', dst[0]))[0], 7.0, name)
            self.assertFalse(x[0] & 1, name)
            if lanes == 4:
                self.assertEqual(struct.unpack('<f', struct.pack('<I', dst[2]))[0], 7.0, name)
                self.assertTrue(fp_class(dst[1], 4)['nan'] and fp_class(dst[3], 4)['nan'], name)



def check_exits(test, d, tmp, what):
    test.assertEqual({r['kind'] for r in d['code']['relocations']} - {'guest_rip_literal', 'guest_rip_move', 'dispatch_branch', 'probe_branch'}, set(), what)
    test.assertEqual(d['state_abi']['state_pointer_loads'], [], what)
    test.assertIsNone(d['code']['layout']['end_marker_offset'], what)
    code = bytes.fromhex(d['code']['hex'])
    end = d['code']['layout']['code_region_end']
    dis = native_code.disassemble(code, end, tmp)
    lines = sorted(dis.items())
    moves = {r['offset'] for r in d['code']['relocations'] if r['kind'] == 'guest_rip_move' and r['register'] == 0}
    dispatch = {r['offset'] for r in d['code']['relocations'] if r['kind'] == 'dispatch_branch'}
    exits = 0
    for i, (o, t) in enumerate(lines):
        if t == 'svc #0x1':
            exits += 1
            k = i - 1
            if lines[k][1] == 'nop' and lines[k - 1][1].startswith('movk w0'):   # 32-bit code's one move form: movz w; movk w; nop
                k -= 1
            while re.fullmatch(r'movk [wx]0, #0x[0-9a-f]+, lsl #\d+', lines[k][1]):
                k -= 1
            test.assertIn(lines[k][0], moves, (what, o))
            test.assertRegex(lines[k][1], r'^(mov [wx]0, #|orr [wx]0, [wx]zr, #)', (what, o))
        elif o in dispatch:
            exits += 1
            test.assertEqual(t, f'b {o:#x}', (what, o))
            test.assertRegex(lines[i - 1][1], r'^mov x0, x([1-9]|[12]\d|30)$', (what, o))
        else:
            test.assertIsNone(re.match(r'(blr|br|ret|bl)\s', t), (what, o, t))
            test.assertIsNone(re.match(r'svc\s', t) if t not in ('svc #0x3', 'svc #0x4', 'svc #0x5', 'svc #0x6') else None, (what, o, t))
            if t in ('svc #0x5', 'svc #0x6'):   # I6b: right after the movz of its function code or control word
                test.assertRegex(lines[i - 1][1], r'^mov w0, #0x[0-9a-f]+$', (what, o))
            # no frame or stack access but a guest-state load of the FS/GS base (I7: ldr xN, [x28, #0x3e0|#0x3e8])
            if not re.fullmatch(r'ldr x\d+, \[x28, #0x3e[08]\]', t):
                test.assertIsNone(re.search(r'\[(x28|sp)\b', t), (what, o, t))
            test.assertIsNone(re.match(r'ldr\w* \w+, 0x', t), (what, o, t))         # no literal load
            if t.lower() != 'mrs x25, nzcv':
                test.assertIsNone(re.match(r'\w+ [wx]25\b', t), (what, o, t))       # x25: only the pre-NZCV save
    test.assertTrue(exits, what)
    return exits, '\n'.join(f'{o:4x}: {t}' for o, t in lines)


# No-AFP scalar ops writing their register directly (FexcPrecision::MarkUpperZero): random straight-line sequences of scalar SSE/AVX
# ops, the values that make a register's upper bits known zero (loads, zeroing idioms, MOVQ/MOVD, copies, scalar results) and the ones
# that make them unknown (live-in registers with garbage upper bits, packed and shuffle ops, MOVSS/MOVSD/MOVLPD/MOVHPS merges, 256-bit
# ops), run natively. The oracle is the code FEX compiles for a host with AFP (its scalar ops merge in hardware: FPCR.NEP) run under the
# M4's FPCR, the code without AFP running with FPCR.AH too (else its default NaN differs, a deviation of its own). Bit for bit.
UZ_GPRS = [7, 5, 6, 8, 11, 12, 13, 14, 15, 19, 29, 26, 27]   # the static GPRs (rcx, rdx, ... PF, AF) but rax and the harness's x9 x10 x16 x17
UZ_FORMS = [
    # known zero above the element
    'movsd {d}, qword ptr [rax+{o}]', 'movss {d}, dword ptr [rax+{o}]', 'movq {d}, qword ptr [rax+{o}]', 'movd {d}, dword ptr [rax+{o}]',
    'movq {d}, rcx', 'movd {d}, ecx', 'xorps {d}, {d}', 'pxor {d}, {d}', 'vxorps {d}, {d}, {d}', 'movq {d}, {s}', 'vmovsd {d}, qword ptr [rax+{o}]',
    'vmovss {d}, dword ptr [rax+{o}]',
    # copies and merges
    'movaps {d}, {s}', 'movapd {d}, {s}', 'movsd {d}, {s}', 'movss {d}, {s}', 'vmovsd {d}, {s}, {t}', 'vmovss {d}, {s}, {t}', 'vmovaps {d}, {s}',
    'movlpd {d}, qword ptr [rax+{o}]', 'movhpd {d}, qword ptr [rax+{o}]', 'movlps {d}, qword ptr [rax+{o}]', 'movhps {d}, qword ptr [rax+{o}]',
    # scalar ops
    'addsd {d}, {s}', 'addss {d}, {s}', 'mulsd {d}, qword ptr [rax+{o}]', 'mulss {d}, {s}', 'subsd {d}, {s}', 'subss {d}, dword ptr [rax+{o}]',
    'divsd {d}, qword ptr [rax+{o}]', 'divss {d}, dword ptr [rax+{o}]', 'minsd {d}, {s}', 'maxsd {d}, qword ptr [rax+{o}]', 'minss {d}, {s}',
    'maxss {d}, {s}', 'sqrtsd {d}, qword ptr [rax+{o}]', 'sqrtss {d}, dword ptr [rax+{o}]', 'cvtss2sd {d}, {s}', 'cvtsd2ss {d}, {s}',
    'cvtss2sd {d}, dword ptr [rax+{o}]', 'cvtsi2sd {d}, rcx', 'cvtsi2ss {d}, ecx', 'cvtsi2sd {d}, dword ptr [rax+{o}]', 'cmpsd {d}, {s}, {i8}',
    'cmpss {d}, {s}, {i8}', 'roundsd {d}, {s}, {i16}', 'roundss {d}, {s}, {i16}', 'rcpss {d}, dword ptr [rax+{o}]',
    'rsqrtss {d}, dword ptr [rax+{o}]', 'vaddsd {d}, {s}, {t}', 'vmulss {d}, {s}, {t}', 'vsubsd {d}, {s}, qword ptr [rax+{o}]',
    'vdivss {d}, {s}, {t}', 'vminsd {d}, {s}, {t}', 'vmaxss {d}, {s}, {t}', 'vsqrtsd {d}, {s}, qword ptr [rax+{o}]', 'vcvtss2sd {d}, {s}, {t}',
    'vcvtsd2ss {d}, {s}, {t}', 'vcvtsi2sd {d}, {s}, rcx', 'vcvtsi2ss {d}, {s}, ecx', 'vcmpsd {d}, {s}, {t}, {i32}', 'vcmpss {d}, {s}, {t}, {i8}',
    'vroundsd {d}, {s}, {t}, {i16}', 'vfmadd231sd {d}, {s}, {t}', 'vfmadd213ss {d}, {s}, {t}', 'vfnmadd132sd {d}, {s}, {t}',
    'vfmsub231ss {d}, {s}, {t}', 'vfnmsub213sd {d}, {s}, qword ptr [rax+{o}]',
    # packed, bitwise and shuffles
    'addpd {d}, {s}', 'mulps {d}, {s}', 'unpcklpd {d}, {s}', 'unpcklps {d}, {s}', 'shufpd {d}, {s}, {i4}', 'movlhps {d}, {s}', 'movhlps {d}, {s}',
    'movups {d}, xmmword ptr [rax+{o16}]', 'pshufd {d}, {s}, {i256}', 'andpd {d}, {s}', 'xorpd {d}, {s}', 'andnpd {d}, {s}', 'orps {d}, {s}',
    'andpd {d}, xmmword ptr [rax+{o16}]', 'xorps {d}, xmmword ptr [rax+{o16}]', 'vandpd {d}, {s}, {t}', 'insertps {d}, {s}, {i256}',
    'vaddpd {D}, {S}, {T}', 'vxorpd {D}, {S}, {T}', 'vzeroupper', 'vbroadcastsd {D}, qword ptr [rax+{o}]',
    # stores
    'movsd qword ptr [rax+{o}], {s}', 'movups xmmword ptr [rax+{o16}], {s}', 'vmovups ymmword ptr [rax+{o16}], {S}',
]
UZ_SCALAR = re.compile(r'^v?(add|sub|mul|div|min|max|sqrt|cvtss2|cvtsd2|cvtsi2|cmp|round|rcp|rsqrt|fn?m(add|sub)\d+)s[sd]\b')
_UZ_ASM = {}


def x86_asm(lines):
    """The bytes of `lines` (Intel syntax), assembled by clang for x86-64."""
    key = tuple(lines)
    if key not in _UZ_ASM:
        with tempfile.TemporaryDirectory() as t:
            (Path(t) / 'a.s').write_text('.intel_syntax noprefix\n' + '\n'.join(lines) + '\n')
            subprocess.run(['clang', '-c', '-target', 'x86_64-linux-gnu', str(Path(t) / 'a.s'), '-o', str(Path(t) / 'a.o')], check=True, capture_output=True)
            f = (Path(t) / 'a.o').read_bytes()
        shoff, = struct.unpack_from('<Q', f, 0x28)
        shentsize, shnum, shstrndx = struct.unpack_from('<HHH', f, 0x3a)
        secs = [struct.unpack_from('<IIQQQQIIQQ', f, shoff + i * shentsize) for i in range(shnum)]
        names = secs[shstrndx][4]
        text = next(x for x in secs if f[names + x[0]:f.index(b'\0', names + x[0])] == b'.text')
        _UZ_ASM[key] = f[text[4]:text[4] + text[5]].hex()
    return _UZ_ASM[key]


def uz_block(fexc, hexs, *extra):
    """(words up to the block's exit `svc`, their text, spill bytes) of `hexs` compiled by `fexc`; every instruction translated."""
    r = subprocess.run([fexc, '--profile', 'slice1', '--hex', hexs, '--rip', hex(RIP), *extra], capture_output=True, text=True, timeout=120)
    d = json.loads(r.stdout)
    assert r.returncode == 0 and d['guest']['end']['reason'] == 'end_of_input', (hexs, extra, d['guest']['end'])
    lay = d['code']['layout']
    code = bytes.fromhex(d['code']['hex'])
    lits = [(x['offset'], x['size']) for x in d['code']['relocations'] if x['kind'] == 'guest_rip_literal']
    with tempfile.TemporaryDirectory() as t:
        dis = native_code.disassemble(code, lay['code_region_end'], Path(t), lits)
    b, e = lay['code_region_begin'], lay['code_region_end']
    lines = [dis[o].strip() for o in range(b, e, 4)]
    n = next(k for k, l in enumerate(lines) if l.startswith('svc'))
    words = list(struct.unpack(f'<{n}I', code[b:b + 4 * n]))
    for k, l in enumerate(lines[:n]):   # a branch to a stub (an unmasked exception's #XM, a guard) falls through: the state is compared
        m = re.match(r'(b\.\w+|cbn?z|tbn?z) .*0x([0-9a-f]+)$', l)
        if m and int(m.group(2), 16) >= b + 4 * n: words[k] = 0xd503201f
    return words, lines[:n], lay['spill_bytes']


@unittest.skipUnless(os.access(FEXC, os.X_OK), f'fexc not built: {FEXC} (set $FEXC)')
class AfpX87(unittest.TestCase):
    """x87 on a host without AFP (afp=0): the masked DE of m32/m64 memory operands and the NaN results of arithmetic.
    Accurate mode (`--accurate`: the per-operation wrapper) is exact: the M4 (FPCR 6, AFP code) is the oracle: the guest state after
    the instruction (ST registers as stored doubles, the pending flags, TOP, tags) is the same as the M2's (FPCR 0, afp=0 code), and
    FSW.DE of both is x86's rule (below). Both the M4's code and the afp=0 code fix the m32 convert's IDC (a denormal single beside
    a NaN in ST0, or FDIVR m32 over a zero ST0: the M4 hardware raises DE, x86 does not).
    Fast mode (no `--accurate`: x87 runs, as on the M4) differs from accurate mode only by its two documented deviations
    (docs/design/floating-point.md, tests/lib/fp_deviations.py): `masked-x87-de` and `x87-nan-results`."""
    D = dict(one=0x3ff0000000000000, two=0x4000000000000000, zero=0, nzero=1 << 63, inf=0x7ff0000000000000, ninf=0xfff0000000000000,
             qnan=0x7ff8000000000000, nqnan=0xfff8000000000000, qnanp=0x7ff8000000001234, snan=0x7ff0000000000001, nsnan=0xfff0000000000007,
             snanp=0x7ff4000000000000)
    M4 = {4: dict(one=0x3f800000, den=1, dmax=0x7fffff, dneg=0x80000001, zero=0, nzero=0x80000000, inf=0x7f800000, ninf=0xff800000,
                  qnan=0x7fc00000, nqnan=0xffc00000, qnanp=0x7fc01234, snan=0x7f800001, nsnan=0xff800007, snanp=0x7fa00000),
          8: dict(one=D['one'], den=1, dmax=0xfffffffffffff, dneg=(1 << 63) | 1, zero=0, nzero=1 << 63, inf=D['inf'], ninf=D['ninf'], qnan=D['qnan'],
                  nqnan=D['nqnan'], qnanp=D['qnanp'], snan=D['snan'], nsnan=D['nsnan'], snanp=D['snanp'])}
    MEM = [(n + ' m' + str(8 * e), n, h, e) for e in (4, 8) for n, h in zip(('fadd', 'fmul', 'fcom', 'fcomp', 'fsub', 'fsubr', 'fdiv', 'fdivr'),
           (['d803', 'd80b', 'd813', 'd81b', 'd823', 'd82b', 'd833', 'd83b'] if e == 4 else ['dc03', 'dc0b', 'dc13', 'dc1b', 'dc23', 'dc2b', 'dc33', 'dc3b']))] + \
          [('fld m32', 'fld', 'd903', 4), ('fld m64', 'fld', 'dd03', 8)]
    # register forms (ST0 op STi, STi op ST0, the P forms), FSQRT, FRNDINT, FCOM, FXAM-free negation/abs
    REG = ['d8c1', 'd8c9', 'd8e1', 'd8e9', 'd8f1', 'd8f9', 'dcc1', 'dcc9', 'dce1', 'dce9', 'dcf1', 'dcf9', 'dec1', 'dec9', 'dee1', 'dee9', 'def1', 'def9',
           'd9fa', 'd9fc', 'd8d1', 'd8d9', 'd9c0', 'd9e0', 'd9e1', 'dfe9']

    def run_form(self, form, afp, st0, st1, mem, e, fast=False, rc=0):
        words, lines, spills = native_words(form, *([] if afp else ['--feature', 'afp=0'] if fast else ['--feature', 'afp=0', '--accurate']))
        self.assertEqual(spills, 0, form)
        i = max(k for k, l in enumerate(lines) if l.startswith('svc'))
        while lines[i - 1].startswith(('mov w0', 'movk w0')): i -= 1
        buf = bytearray(8192)
        buf[0x4b2] = 3 if st1 is not None else 1   # tags: ST0 (and ST1) valid, TOP 0
        buf[0x4b0:0x4b2] = (rc << 10).to_bytes(2, 'little')   # FCW.RC (a run makes its FPCR from it; the wrapper runs under the caller's)
        buf[0x420:0x428] = st0.to_bytes(8, 'little')
        if st1 is not None: buf[0x430:0x438] = st1.to_bytes(8, 'little')
        if mem is not None: buf[0x1000:0x1000 + e] = mem.to_bytes(e, 'little')
        out = bytearray(native_run(words[:i], buf=bytes(buf), ptrs=[(6, 0x1000)], fpcr=(6 if afp else 0) | [0, 2, 1, 3][rc] << 22)[2][:0x500])
        out[0xb0:0xb4] = bytes(4); out[0x411] = 0; out[0x414] = 0   # an x87 run's bookkeeping (hosts with AFP only: M2 task 4)
        out[0x4b4] |= out[0x410] & 1; out[0x410] = 0   # FSW.IE is the IE byte or the word's bit 0: either may hold it
        return bytes(out)

    @needs_afp_host
    def test_memory_operands_follow_the_m4_and_x86(self):
        n = 0
        for name, op, form, e in self.MEM:
            vals = self.M4[e]
            for a, st0 in self.D.items():
                for m, mem in vals.items():
                    r0, r1 = self.run_form(form, False, st0, None, mem, e), self.run_form(form, True, st0, None, mem, e)
                    nan0 = fp_class(st0, 8)['nan']
                    zero0 = fp_class(st0, 8)['zero']
                    # x86: DE for a denormal operand, none beside a NaN in ST0 (IE), a memory dividend over a zero ST0 is ZE
                    de = fp_class(mem, e)['den'] and (op == 'fld' or not (nan0 or (op == 'fdivr' and zero0)))
                    self.assertEqual(bool(r0[0x4b4] & 0x80), de, (name, a, m))
                    self.assertEqual(bool(r1[0x4b4] & 0x80), de, (name, a, m, 'AFP'))
                    self.assertEqual(r0, r1, (name, a, m))
                    n += 1
        self.assertGreater(n, 2000)

    @needs_afp_host
    def test_register_forms_follow_the_m4(self):
        for form in self.REG:
            for (a, st0), (b, st1) in itertools.product(self.D.items(), repeat=2):
                self.assertEqual(self.run_form(form, False, st0, st1, None, 8), self.run_form(form, True, st0, st1, None, 8), (form, a, b))

    @needs_afp_host
    def test_integer_operands_follow_the_m4(self):
        for form, e in (('da03', 4), ('da0b', 4), ('da2b', 4), ('da33', 4), ('de03', 2), ('de3b', 2), ('da13', 4), ('db03', 4)):
            for a, st0 in self.D.items():
                for m in (0, 1, 5, 0x7fffffff, 0x80000000, 0xffff):
                    m &= (1 << 8 * e) - 1
                    self.assertEqual(self.run_form(form, False, st0, None, m, e), self.run_form(form, True, st0, None, m, e), (form, a, m))

    def test_invalid_operations_give_the_negative_indefinite(self):
        """x86's real indefinite is the negative QNaN (AH = 0's default is the positive one); the NaN-operand cases are judged by the M4 above.
        Fast mode gives the positive one (`x87-nan-results`)."""
        for form, st0, st1 in (('d8f1', self.D['zero'], self.D['zero']), ('d8e1', self.D['inf'], self.D['inf']), ('d8c9', self.D['inf'], self.D['zero']),
                               ('d8c1', self.D['inf'], self.D['ninf']), ('d9fa', 0xbff0000000000000, None), ('d9fa', self.D['ninf'], None)):
            for fast, want in ((False, 0xfff8000000000000), (True, 0x7ff8000000000000)):
                r = self.run_form(form, False, st0, st1, None, 8, fast)
                got = int.from_bytes(r[0x420:0x428], 'little')
                self.assertEqual(got, want, (form, fast, hex(got)))
                self.assertEqual(r[0x4b4] & 1, 1, (form, fast, 'IE'))

    def test_fast_mode_differs_from_accurate_mode_only_by_its_documented_deviations(self):
        """Every case of the three tests above, fast mode's code against accurate mode's (both afp=0, no AFP bit in FPCR), under each of the
        four rounding modes. The whole state is equal but:
        `masked-x87-de`: FSW.DE is never set by fast mode (accurate mode sets it for a denormal m32/m64 operand);
        `x87-nan-results`: where accurate mode's result is a NaN, fast mode's may be another NaN: the positive default NaN where no
        operand is a NaN (accurate: the negative one), or a signalling operand quieted where the other, quiet operand comes first
        (Arm takes a signalling NaN first; accurate mode returns that quiet operand). The signalling operand is an m64 one or sits
        in a register (seeded here; FLD m80 puts one there: run_i5c's nan-qnan-st0-snan-reg-fadd); an m32 one is quieted by its convert."""
        nan = lambda v: (v & 0x7fffffffffffffff) > 0x7ff0000000000000
        seen = {'de': 0, 'default': 0, 'choice': 0}
        def judge(what, form, st0, st1, mem, e, ops, rc):
            a, f = bytearray(self.run_form(form, False, st0, st1, mem, e, False, rc)), bytearray(self.run_form(form, False, st0, st1, mem, e, True, rc))
            if a[0x4b4] & 0x80 and not f[0x4b4] & 0x80: seen['de'] += 1
            self.assertEqual(f[0x4b4] & 0x80, 0, (what, 'fast mode sets DE'))
            a[0x4b4] &= 0x7f
            for s in range(0x420, 0x4a0, 16):
                x, y = (int.from_bytes(r[s:s + 8], 'little') for r in (a, f))
                if x == y: continue
                self.assertTrue(nan(x) and nan(y), (what, hex(x), hex(y)))
                if y == 0x7ff8000000000000 and x == 0xfff8000000000000 and not any(nan(o) for o in ops): seen['default'] += 1
                else:
                    self.assertIn(y, [o | 1 << 51 for o in ops if nan(o) and not o >> 51 & 1], (what, hex(x), hex(y)))   # a signalling operand, quieted
                    self.assertIn(x, [o for o in ops if nan(o) and o >> 51 & 1], (what, hex(x), hex(y)))                 # accurate: the quiet one
                    seen['choice'] += 1
                f[s:s + 8] = a[s:s + 8]
            self.assertEqual(a, f, what)
        # an m32 NaN as the double its convert makes: quiet, whatever it was
        wide = lambda m, e: m if e == 8 else (m & 1 << 31) << 32 | 0x7ff << 52 | 1 << 51 | (m & 0x7fffff) << 29 if m & 0x7f800000 == 0x7f800000 and m & 0x7fffff else 0
        for rc in range(4):
            for name, op, form, e in self.MEM:
                for (a, st0), (m, mem) in itertools.product(self.D.items(), self.M4[e].items()): judge((name, a, m, rc), form, st0, None, mem, e, [st0, wide(mem, e)], rc)
            for form in self.REG:
                for (a, st0), (b, st1) in itertools.product(self.D.items(), repeat=2):
                    judge((form, a, b, rc), form, st0, st1, None, 8, [st0] if form in ('d9fa', 'd9fc', 'd9c0', 'd9e0', 'd9e1') else [st0, st1], rc)
            for form, e in (('da03', 4), ('da0b', 4), ('da2b', 4), ('da33', 4), ('de03', 2), ('de3b', 2), ('da13', 4), ('db03', 4)):
                for a, st0 in self.D.items():
                    for m in (0, 1, 5, 0x7fffffff, 0x80000000, 0xffff): judge((form, a, m, rc), form, st0, None, m & ((1 << 8 * e) - 1), e, [st0], rc)
        for k, n in seen.items(): self.assertGreater(n, 400, k)


@unittest.skipUnless(os.access(FEXC, os.X_OK), f'fexc not built: {FEXC} (set $FEXC)')
class AfpAccurateDe(unittest.TestCase):
    """AFP accurate plan, chunk 2 (B): with `--accurate` and DE masked a host without AFP sets MXCSR.DE (FPSR.IDC) by software. The oracle is the
    M4: the same instruction compiled for a host with AFP and run under the M4's FPCR (AH, NEP) against the afp=0 accurate code run under an
    M2's FPCR (0), on random operands (denormal, NaN, zero, infinity, normal classes in every lane, in registers, memory and the upper halves):
    FPSR.IDC is identical, and so is every result bit outside the lanes whose M4 result is a NaN (chunk 3's, the NaN rules). $ORACLE_TRIALS
    trials per form (default 60)."""
    AFP0 = ['--feature', 'afp=0', '--accurate']
    NO_DE = ('roundps', 'rcpps', 'cvtps2dq', 'cvttsd2si', 'vcvtph2ps xmm', 'vcvtph2ps ymm', 'vcvtph2ps m')   # no software flag at all
    MEM = 0x1000
    # (name, hex, source element bytes, result lane bytes). [rbx] is x6 (the memory operand at buf + 0x1000); register forms use xmm1/2/3.
    FORMS = [(n, h, e, e) for n, h, _, e, _, _ in DE_FORMS if n not in ('vcvtps2ph', 'vcvtps2pd ymm', 'cvtps2pd', 'cvtss2sd', 'cvtpd2ps', 'cvtsd2ss')] + [
        ('cvtps2pd', '0f5aca', 4, 8), ('cvtss2sd', 'f30f5aca', 4, 8), ('cvtpd2ps', '660f5aca', 8, 4), ('cvtsd2ss', 'f20f5aca', 8, 4),
        ('vcvtps2ph xmm', 'c4e3791dd100', 4, 2), ('vcvtps2ph ymm', 'c4e37d1dd100', 4, 2),
        ('vcvtps2pd ymm', 'c5fc5aca', 4, 8), ('vcvtpd2ps xmm,ymm', 'c5fd5aca', 8, 4), ('vcvtph2ps xmm', 'c4e27913ca', 2, 4), ('vcvtph2ps ymm', 'c4e27d13ca', 2, 4),
        ('vcvtph2ps m', 'c4e279130b', 2, 4),
        # memory operands
        ('addps m', '0f580b', 4, 4), ('addss m', 'f30f580b', 4, 4), ('mulsd m', 'f20f590b', 8, 8), ('divps m', '0f5e0b', 4, 4), ('divsd m', 'f20f5e0b', 8, 8),
        ('sqrtpd m', '660f510b', 8, 8), ('sqrtss m', 'f30f510b', 4, 4), ('minps m', '0f5d0b', 4, 4), ('cmpltps m', '0fc20b01', 4, 4), ('comiss m', '0f2f0b', 4, 4),
        ('ucomisd m', '660f2e0b', 8, 8), ('cvtps2pd m', '0f5a0b', 4, 8), ('cvtss2sd m', 'f30f5a0b', 4, 8), ('cvtpd2ps m', '660f5a0b', 8, 4),
        ('haddps m', 'f20f7c0b', 4, 4), ('addsubpd m', '660fd00b', 8, 8), ('vaddps m', 'c5e8580b', 4, 4), ('vmulsd m', 'c5eb590b', 8, 8),
        ('vfmadd231ps m', 'c4e269b80b', 4, 4), ('vfmadd231sd m', 'c4e2e9b90b', 8, 8), ('vfnmsub231ss m', 'c4e269bf0b', 4, 4),
        # 256-bit
        ('vaddps ymm', 'c5ec58cb', 4, 4), ('vsubpd ymm', 'c5ed5ccb', 8, 8), ('vmulps ymm m', 'c5ec590b', 4, 4), ('vdivps ymm', 'c5ec5ecb', 4, 4),
        ('vdivpd ymm m', 'c5ed5e0b', 8, 8), ('vsqrtps ymm', 'c5fc51ca', 4, 4), ('vsqrtpd ymm', 'c5fd51ca', 8, 8), ('vminpd ymm', 'c5ed5dcb', 8, 8),
        ('vhaddps ymm', 'c5ef7ccb', 4, 4), ('vhsubpd ymm', 'c5ed7dcb', 8, 8), ('vaddsubps ymm', 'c5efd0cb', 4, 4), ('vcmpltps ymm', 'c5ecc2cb01', 4, 4),
        ('vfmadd231ps ymm', 'c4e26db8cb', 4, 4), ('vfmadd231pd ymm', 'c4e2edb8cb', 8, 8), ('vfmsub231ps ymm', 'c4e26dbacb', 4, 4),
        ('vfnmadd231pd ymm', 'c4e2edbccb', 8, 8), ('vfmaddsub231ps ymm', 'c4e26db6cb', 4, 4), ('vfmsubadd231pd xmm', 'c4e2e9b7cb', 8, 8),
        ('vfmaddsub231ps xmm', 'c4e269b6cb', 4, 4), ('vfmadd231ps ymm m', 'c4e26db80b', 4, 4),
        # scalars (VEX), SSE4.1 dot products
        ('vaddss', 'c5ea58cb', 4, 4), ('vsubsd', 'c5eb5ccb', 8, 8), ('vsqrtss', 'c5ea51cb', 4, 4), ('vminsd', 'c5eb5dcb', 8, 8), ('vcmpeqss', 'c5eac2cb00', 4, 4),
        ('vcvtss2sd', 'c5ea5acb', 4, 8), ('vcvtsd2ss', 'c5eb5acb', 8, 4), ('vcomisd', 'c5f92fca', 8, 8), ('vucomiss', 'c5f82eca', 4, 4),
        ('dpps ff', '660f3a40caff', 4, 4), ('dpps 71', '660f3a40ca71', 4, 4), ('dpps 3f', '660f3a40ca3f', 4, 4), ('dppd 33', '660f3a41ca33', 8, 8),
        ('dppd 31', '660f3a41ca31', 8, 8), ('dppd ff m', '660f3a410bff', 8, 8), ('dpps f1 m', '660f3a400bf1', 4, 4),
        ('vdpps 71', 'c4e36940cb71', 4, 4), ('vdpps ymm ff', 'c4e36d40cbff', 4, 4), ('vdpps ymm 7f m', 'c4e36d400b7f', 4, 4), ('vdppd ff', 'c4e36941cbff', 8, 8),
        # not tested by software at all: no DE (rounding, reciprocals, integer conversions)
        ('roundps', '660f3a08ca04', 4, 4), ('rcpps', '0f53ca', 4, 4), ('cvtps2dq', '660f5bca', 4, 4), ('cvttsd2si', 'f20f2cc2', 8, 8),
    ]

    @staticmethod
    def lane(rnd, e):
        v = VALUES[e]
        k = rnd.random()
        bits, man = 8 * e, 23 if e == 4 else 52
        if k < 0.30: return v[rnd.choice(('one', 'minn', 'zero', 'nzero', 'inf', 'ninf', 'qnan', 'snan'))]
        if k < 0.50: return v[rnd.choice(('den', 'dmax', 'dneg'))]
        if k < 0.65: return rnd.getrandbits(bits - 1 - man) << man   # a zero mantissa: normal powers of two, zero or infinity
        if k < 0.80: return rnd.getrandbits(man) | rnd.getrandbits(1) << (bits - 1)   # a random denormal or zero
        return rnd.getrandbits(bits)

    @staticmethod
    def normal(rnd, e):
        """A lane with a nonzero exponent field (a normal, an infinity or a NaN): the exponent screen's skip."""
        bits, man = 8 * e, 23 if e == 4 else 52
        v = rnd.getrandbits(bits)
        return v if v >> man & ((1 << bits - 1 - man) - 1) else v | 1 << man

    def make(self, rnd, e, mode=0):
        """mode 0: the classes above; 1: every lane of every register has a nonzero exponent (the screen skips); 2: as 1 but one lane of
        one of xmm1, xmm2, xmm3, the memory operand or the upper halves is a zero or a denormal (the screen falls into the exact test)."""
        per = 16 // e
        lane = (lambda: self.lane(rnd, e)) if mode == 0 else (lambda: self.normal(rnd, e))
        vec = lambda: sum(lane() << 8 * e * k for k in range(per))
        xmm, hi, mem = [vec() for _ in range(16)], [vec() for _ in range(16)], vec() | vec() << 128 | vec() << 256 | vec() << 384
        if mode == 2:
            k = rnd.randrange(per)
            put = lambda v: v & ~(((1 << 8 * e) - 1) << 8 * e * k) | VALUES[e][rnd.choice(('den', 'dmax', 'dneg', 'zero', 'nzero'))] << 8 * e * k
            where = rnd.choice(('x1', 'x2', 'x3', 'mem', 'hi'))
            if where == 'mem':
                k = rnd.randrange(64 // e)
                mem = put(mem)
            elif where == 'hi':
                n = rnd.randrange(16); hi[n] = put(hi[n])
            else:
                n = int(where[1]); xmm[n] = put(xmm[n])
        return xmm, hi, mem

    def run_one(self, form, afp, xmm, hi, mem):
        words, lines, spills = native_words(form, *([] if afp else self.AFP0))
        self.assertEqual(spills, 0, form)
        i = max(k for k, l in enumerate(lines) if l.startswith('svc'))
        while lines[i - 1].startswith(('mov w0', 'movk w0')): i -= 1
        words = [0xd51b443f] + words[:i] + [0xd53b4420]   # msr fpsr, xzr ... mrs x0, fpsr
        buf = bytearray(8192)
        for n in range(16): buf[0xc0 + 16 * n:0xd0 + 16 * n] = hi[n].to_bytes(16, 'little')
        buf[self.MEM:self.MEM + 64] = mem.to_bytes(64, 'little')
        v = [0] * 32
        for n in range(16): v[16 + n] = xmm[n]
        x, v, b = native_run(words, v=v, buf=bytes(buf), ptrs=[(6, self.MEM)], fpcr=6 if afp else 0)
        return x[0], v[16:], b

    @staticmethod
    def same_outside_nans(m4, ours, e):
        """The bytes of two equal-length results, equal except in the e-byte lanes where `m4` holds a NaN (the NaN rules are chunk 3's)."""
        for k in range(0, len(m4), e):
            a, b = m4[k:k + e], ours[k:k + e]
            if a != b and not fp_class(int.from_bytes(a, 'little'), e)['nan']: return False
        return True

    @needs_afp_host
    def test_oracle(self):
        trials = int(os.environ.get('ORACLE_TRIALS', 60))
        rnd = random.Random(2026)
        n = idc = 0
        for name, form, e, re_ in self.FORMS:
            if e == 2: e = 4   # (half-precision sources: random 4-byte lanes are random half pairs)
            for t in range(trials):
                xmm, hi, mem = self.make(rnd, e, (0, 1, 2, 2)[t % 4])
                f4, v4, b4 = self.run_one(form, True, xmm, hi, mem)
                fa, va, ba = self.run_one(form, False, xmm, hi, mem)
                ctx = (name, t, [hex(q) for q in xmm[:4]], hex(mem), 'M4 FPSR', hex(f4), 'accurate', hex(fa))
                self.assertEqual(fa & 0x80, f4 & 0x80, ctx)
                self.assertTrue(all(self.same_outside_nans(a.to_bytes(16, 'little'), b.to_bytes(16, 'little'), re_) for a, b in zip(v4, va)), ctx)
                # memory (a store form's result), the upper halves and the rest of the guest state outside the NaN lanes
                self.assertTrue(self.same_outside_nans(b4[0xc0:0x1c0], ba[0xc0:0x1c0], re_), ctx)
                self.assertTrue(self.same_outside_nans(b4[self.MEM:self.MEM + 64], ba[self.MEM:self.MEM + 64], re_), ctx)
                self.assertEqual(b4[:0xc0] + b4[0x1c0:self.MEM], ba[:0xc0] + ba[0x1c0:self.MEM], ctx)
                n += 1
                idc += bool(f4 & 0x80)
        self.assertGreater(idc, n // 10)

    # the forms whose lowering negates an operand by an internal multiply (ADDSUB, the packed VFMSUB/VFNMSUB/VFMADDSUB/VFMSUBADD)
    NEG_FORMS = ('addsubps', 'addsubpd', 'vaddsubps ymm', 'vfmsub231ps ymm', 'vfnmsub231ps', 'vfnmsub231pd', 'vfmaddsub231ps xmm', 'vfmaddsub231ps ymm',
                 'vfmsubadd231pd xmm', 'vfmsubadd231ps', 'vfmsub231ps', 'vfmsub231pd', 'vfnmsub231ps ymm', 'vfmsubadd231ps ymm')

    @needs_afp_host
    def test_nan_beside_denormal_in_one_lane(self):
        """x86 sets no DE when the other operand of the lane is a NaN: a NaN in one of xmm1..xmm3 and a denormal in another, in every lane
        (every register-role assignment), M4 against the afp=0 accurate code (the internal negation multiplies are not guest operations)."""
        extra = {'vfmsub231ps': 'c4e269bacb', 'vfmsub231pd': 'c4e2e9bacb', 'vfnmsub231ps': 'c4e269bfcb', 'vfnmsub231pd': 'c4e2e9bfcb',
                 'vfnmsub231ps ymm': 'c4e26dbfcb', 'vfmsubadd231ps': 'c4e269b7cb', 'vfmsubadd231ps ymm': 'c4e26db7cb'}
        forms = [(n, h, e) for n, h, e, _ in self.FORMS if n in self.NEG_FORMS and n not in extra]
        forms += [(n, extra[n], 8 if n.endswith('pd') else 4) for n in self.NEG_FORMS if n in extra]
        self.assertGreater(len(forms), 8)
        for name, form, e in forms:
            V = VALUES[e]
            for nan, den, other in itertools.permutations(range(3)):
                for nk, dk, ok in itertools.product(('qnan', 'snan'), ('den', 'dneg'), ('one', 'zero', 'inf')):
                    reg = [0, 0, 0]
                    for r, k in ((nan, nk), (den, dk), (other, ok)):
                        reg[r] = sum(V[k] << 8 * e * i for i in range(16 // e))
                    xmm = [0, *reg] + [0] * 12
                    hi = [0, *reg] + [0] * 12
                    f4, v4, _ = self.run_one(form, True, xmm, hi, 0)
                    fa, va, _ = self.run_one(form, False, xmm, hi, 0)
                    ctx = (name, nk, dk, ok, (nan, den, other), 'M4', hex(f4), 'accurate', hex(fa))
                    self.assertEqual(fa & 0x80, f4 & 0x80, ctx)

    def test_fast_mode_and_daz_have_no_software_flag(self):
        for name, form, e, re_ in self.FORMS:
            fast = native_words(form, '--feature', 'afp=0')[1]
            daz = native_words(form, *self.AFP0, '--daz')[1]
            unmasked = native_words(form, *self.AFP0, '--simd-unmasked', '0x2')[1]
            # (the flag is `cbz; mrs x0, fpsr; orr x0, x0, #0x80; msr FPSR, x0`: no other FPSR write is in these ops' words)
            self.assertNotIn('msr FPSR, x0', fast, name)   # fast mode: the plain code, no test
            self.assertNotIn('msr FPSR, x0', daz, name)    # DAZ: x86 sets no DE
            self.assertIn('msr FPSR, x0', native_words(form, *self.AFP0)[1], name) if name not in self.NO_DE else None
            if re.match(r'vfn?m(add|sub)', name):   # (chunk 4: an FMA has the NaN check after it, which also changes register allocation: no comparison;
                continue                 # fast mode's own code is the replay gate's and AfpAccurateFma's)
            self.assertEqual(unmasked, native_words(form, '--feature', 'afp=0', '--simd-unmasked', '0x2')[1], name)   # DE unmasked: as fast mode

def screen_branches(words, lines):
    """The indices of the DAZ screens' branches: a `cbz` / `cbnz` six words forward (over the next five) with a flush behind it."""
    mn = [re.split(r'[. \t]', l)[0] for l in lines]
    return [k for k, w in enumerate(words) if w & 0x7e000000 == 0x34000000 and w >> 5 & 0x7ffff == 6 and mn[k + 1:k + 6] == FLUSH_IN]


@unittest.skipUnless(os.access(FEXC, os.X_OK), f'fexc not built: {FEXC} (set $FEXC)')
class AfpDazScreen(unittest.TestCase):
    """AFP accurate plan, chunk 6b: row 4's DAZ input flush runs behind an exact screen (FexcFlush mode bit 2: skipped when no examined lane has
    a zero exponent field). The oracle is the same code with each screen's branch made a `nop`, so the flush always runs: every FP form of
    AfpAccurateDe (registers, memory, 256-bit, the upper halves) is run natively both ways, on operands that take the screen both ways (every
    lane normal or inf or NaN: skipped; one denormal or zero lane in any source: falls into the flush; and the random classes) under DAZ alone
    (fast and accurate) and accurate DAZ + FTZ: every result bit, the memory and FPSR are equal. $ORACLE_TRIALS trials per form (default 40)."""
    NOP, SKIP_ALWAYS = 0xd503201f, 0x14000006   # nop; b .+24 (the screen's target, whatever the operands hold)
    KEYS = (['--daz'], ['--accurate', '--daz'], ['--accurate', '--daz', '--ftz'])
    # flushes with no screen in front: the 64-bit memory operand of CVTPS2PD (chunk 6b keeps the plain flush), and DPPS's between its add
    # levels, which runs under one of DAZ and FTZ only (FexcFlushStep)
    UNSCREENED = {'cvtps2pd m': 1}
    UNSCREENED_WITHOUT_FTZ = {'dpps ff': 1, 'dpps 71': 1, 'dpps 3f': 1, 'dpps f1 m': 1, 'vdpps 71': 1, 'vdpps ymm ff': 2, 'vdpps ymm 7f m': 2}

    def words(self, form, extra):
        words, lines, spills = native_words(form, '--feature', 'afp=0', *extra)
        self.assertEqual(spills, 0, (form, extra))
        return words, lines

    def run_one(self, form, extra, xmm, hi, mem, branch=None):
        """`branch`: what each screen's branch is replaced with."""
        words, lines = self.words(form, extra)
        words = list(words)
        if branch is not None:
            for k in screen_branches(words, lines): words[k] = branch
        i = max(k for k, l in enumerate(lines) if l.startswith('svc'))
        while lines[i - 1].startswith(('mov w0', 'movk w0')): i -= 1
        words = [0xd51b443f] + words[:i] + [0xd53b4420]
        buf = bytearray(8192)
        for n in range(16): buf[0xc0 + 16 * n:0xd0 + 16 * n] = hi[n].to_bytes(16, 'little')
        buf[AfpAccurateDe.MEM:AfpAccurateDe.MEM + 64] = mem.to_bytes(64, 'little')
        v = [0] * 32
        for n in range(16): v[16 + n] = xmm[n]
        x, v, b = native_run(words, v=v, buf=bytes(buf), ptrs=[(6, AfpAccurateDe.MEM)], fpcr=0)
        return x[0], v[16:], b

    def test_the_screen_changes_no_result_and_no_flag(self):
        trials = int(os.environ.get('ORACLE_TRIALS', 40))
        rnd = random.Random(61)
        gen = AfpAccurateDe(); n = 0
        for name, form, e, _ in AfpAccurateDe.FORMS:
            if e == 2: e = 4
            for extra in self.KEYS:
                if name.startswith('vcvtph2ps'): continue   # (no FP source: no flush)
                words, lines = self.words(form, extra)
                flushes = sum([re.split(r'[. \t]', l)[0] for l in lines[k:k + 5]] == FLUSH_IN for k in range(len(lines)))
                unscreened = self.UNSCREENED if '--ftz' in extra else {**self.UNSCREENED, **self.UNSCREENED_WITHOUT_FTZ}
                self.assertEqual(flushes - len(screen_branches(words, lines)), unscreened.get(name, 0), (name, extra))
                for t in range(trials):
                    xmm, hi, mem = gen.make(rnd, e, (0, 1, 2, 2)[t % 4])
                    a = self.run_one(form, extra, xmm, hi, mem, self.NOP)
                    b = self.run_one(form, extra, xmm, hi, mem)
                    self.assertEqual(a[0], b[0], (name, extra, t, 'FPSR'))
                    self.assertEqual((a[1], a[2]), (b[1], b[2]), (name, extra, t, [hex(q) for q in xmm[:4]], hex(mem)))
                    n += 1
        self.assertGreater(n, 3000)

    def test_a_screen_that_always_skips_is_caught(self):
        """The comparison can fail: with the flush skipped on every operand, denormal sources give other results."""
        rnd = random.Random(61)
        gen = AfpAccurateDe()
        caught = 0
        for form in ('0f58ca', 'f30f59ca', '660f5eca'):   # addps, mulss, divpd
            e = 8 if form.startswith('66') else 4
            for _ in range(20):
                xmm, hi, mem = gen.make(rnd, e, 0)
                caught += self.run_one(form, ['--daz'], xmm, hi, mem, self.NOP) != self.run_one(form, ['--daz'], xmm, hi, mem, self.SKIP_ALWAYS)
        self.assertGreater(caught, 5)

    def test_keys_without_daz_and_fast_daz_ftz_have_no_screen(self):
        for name, form, e, _ in AfpAccurateDe.FORMS:
            for extra in ([], ['--accurate'], ['--ftz'], ['--accurate', '--ftz'], ['--daz', '--ftz'], ['--simd-unmasked', '0x2'], ['--accurate', '--simd-unmasked', '0x3f'],
                          ['--simd-unmasked', '0x20', '--ftz']):
                d, rc = run(form, RIP, '--feature', 'afp=0', *extra)
                self.assertEqual(rc, 0, (name, extra))
                lay, code = d['code']['layout'], bytes.fromhex(d['code']['hex'])
                words = struct.unpack(f'<{(lay["code_region_end"] - lay["code_region_begin"]) // 4}I', code[lay['code_region_begin']:lay['code_region_end']])
                if any(w & 0x7e000000 == 0x34000000 and w >> 5 & 0x7ffff == 6 for w in words):   # (disassemble only a candidate: it is slow)
                    self.assertEqual(screen_branches(*self.words(form, extra)), [], (name, extra))


@unittest.skipUnless(os.access(FEXC, os.X_OK), f'fexc not built: {FEXC} (set $FEXC)')
class AfpDazFree(unittest.TestCase):
    """AFP accurate plan, chunk 6b, the last lever: under accurate DAZ + FTZ (FZ = 0 with UFE) every tiny result traps and the resident flushes
    it, so a source that is the result of an add, subtract, multiply, divide, square root, pairwise add or FMA earlier in the block (also through
    the guest register) has no denormal and its DAZ input flush is not placed. The native oracle runs without the handler, so this pins the
    producers exactly: which ones free a source (same element size; a scalar result only for a scalar use) and which never do (moves, logic,
    shuffles, loads, conversions, MIN/MAX, the estimates, an integer or a block-entry value), and that no other key does it."""
    AFP0 = ['--feature', 'afp=0']

    def screens(self, hexs, *extra):
        d, rc = run(hexs, RIP, *self.AFP0, *extra)
        self.assertEqual(rc, 0, (hexs, extra))
        lay = d['code']['layout']
        code = bytes.fromhex(d['code']['hex'])
        lits = [(r['offset'], r['size']) for r in d['code']['relocations'] if r['kind'] == 'guest_rip_literal']
        with tempfile.TemporaryDirectory() as t:
            dis = native_code.disassemble(code, lay['code_region_end'], Path(t), lits)
        self.assertEqual(lay['spill_bytes'], 0, (hexs, extra))
        mn = [re.split(r'[. ]', x.strip())[0] for o, x in sorted(dis.items()) if o >= lay['code_region_begin']]
        return mn.count('cbnz') + mn.count('uminv')

    ACC = ['--accurate', '--daz', '--ftz']
    # producer (writes xmm0), then the consumer reading xmm0 and xmm1: x86 hex
    ADDSD, ADDPD, ADDSS, ADDPS = 'f20f58c1', '660f58c1', 'f30f58c1', '0f58c1'

    def freed(self, prod, cons, extra=ACC):   # (the default is a list: not mutated)
        """How many flushes the producer saves of the consumer's: the screens of both alone minus the screens of the pair."""
        return self.screens(prod, *extra) + self.screens(cons, *extra) - self.screens(prod + cons, *extra)

    def test_the_flushing_producers_free_their_result(self):
        cases = {   # producer: (consumer, saved)
            'mulsd': ('f20f59c2', self.ADDSD, 1), 'subsd': ('f20f5cc2', self.ADDSD, 1), 'divsd': ('f20f5ec2', self.ADDSD, 1),
            'addsd': ('f20f58c2', self.ADDSD, 1),   # (xmm0 += xmm2: a producer that reads the consumer's own xmm1 shares that source's flush too) 'sqrtsd': ('f20f51c2', self.ADDSD, 1), 'mulss': ('f30f59c2', self.ADDSS, 1),
            'mulpd': ('660f59c2', self.ADDPD, 1), 'subps': ('0f5cc2', self.ADDPS, 1), 'sqrtpd': ('660f51c2', self.ADDPD, 1),
            'divps': ('0f5ec2', self.ADDPS, 1), 'haddps': ('f20f7cc2', self.ADDPS, 1),
            'mulpd -> scalar use (element 0 of a full result)': ('660f59c2', self.ADDSD, 1),
            'vfmadd231sd': ('c4e2e9b9c2', self.ADDSD, 1), 'vfmadd231pd': ('c4e2e9b8c2', self.ADDPD, 1), 'vfmadd231ps': ('c4e269b8c2', self.ADDPS, 1),
        }
        for name, (prod, cons, saved) in cases.items():
            self.assertEqual(self.freed(prod, cons), saved, name)
            for extra in (['--daz'], ['--accurate', '--daz'], ['--daz', '--ftz']):   # no other key frees a source
                self.assertEqual(self.freed(prod, cons, extra), 0, (name, extra))

    PRODUCERS = {   # every producer the shim's skip rule trusts (FlushedResultOf), scalar, packed and fused forms
        'addsd': ADDSD, 'addpd': ADDPD, 'addss': ADDSS, 'addps': ADDPS, 'subsd': 'f20f5cc2', 'subps': '0f5cc2', 'mulsd': 'f20f59c2', 'mulss': 'f30f59c2',
        'mulpd': '660f59c2', 'mulps': '0f59c2', 'divsd': 'f20f5ec2', 'divps': '0f5ec2', 'divpd': '660f5ec2', 'sqrtsd': 'f20f51c2', 'sqrtss': 'f30f51c2',
        'sqrtps': '0f51c2', 'sqrtpd': '660f51c2', 'haddps': 'f20f7cc2', 'haddpd': '660f7cc2', 'vfmadd231sd': 'c4e2e9b9c2', 'vfmadd231ss': 'c4e269b9c2',
        'vfmadd231pd': 'c4e2e9b8c2', 'vfmadd231ps': 'c4e269b8c2', 'vfmsub231sd': 'c4e2e9bbc2', 'vfmsub231ps': 'c4e269bac2',
        'vfnmadd231sd': 'c4e2e9bdc2', 'vfnmadd231pd': 'c4e2e9bcc2', 'vfnmsub231sd': 'c4e2e9bfc2', 'vfnmsub231ps': 'c4e269bec2',
        'vaddsd (vex)': 'c5fb58c1', 'vmulps ymm': 'c5fc59c1', 'vdivpd ymm': 'c5fd5ec1', 'vsqrtps ymm': 'c5fc51c1',
    }
    NOT_ARITHMETIC = ('fmov', 'fabs', 'fneg', 'fcm', 'fcsel', 'fccmp')   # moves, sign changes and compares (the FMA's NaN check) produce no value; the rest must be Patch

    def test_every_producer_word_is_in_the_flushing_class(self):
        """The skip rule's premise (review item A2): every Arm FP computing word a producer lowers to under accurate DAZ + FTZ is one the resident's
        handler flushes (`fptrap::classify` says Patch), so a Keep-class word in a producer's lowering fails here. The classification is the Rust
        test `producer_words_are_all_in_the_flushing_class`, fed the words."""
        lines = []
        for name, h in self.PRODUCERS.items():
            d, rc = run(h, RIP, *self.AFP0, *self.ACC)
            self.assertEqual(rc, 0, name)
            lay = d['code']['layout']
            code = bytes.fromhex(d['code']['hex'])
            lits = [(r['offset'], r['size']) for r in d['code']['relocations'] if r['kind'] == 'guest_rip_literal']
            with tempfile.TemporaryDirectory() as t:
                dis = native_code.disassemble(code, lay['code_region_end'], Path(t), lits)
            got = 0
            for o in range(lay['code_region_begin'], lay['code_region_end'], 4):
                mn = re.split(r'[. ]', dis[o].strip())[0]
                if mn.startswith('f') and not mn.startswith(self.NOT_ARITHMETIC):
                    lines.append(f'{name}:{mn} {struct.unpack_from("<I", code, o)[0]:08x}')
                    got += 1
            self.assertGreater(got, 0, name)
        with tempfile.TemporaryDirectory() as t:
            f = Path(t) / 'words'
            f.write_text('\n'.join(lines) + '\n')
            r = subprocess.run(['cargo', 'test', '-q', '-p', 'natemu-abi', 'producer_words_are_all_in_the_flushing_class'], cwd=Path(__file__).resolve().parents[2],
                               env={**os.environ, 'NATEMU_PRODUCER_WORDS': str(f)}, capture_output=True, text=True)
        self.assertEqual(r.returncode, 0, r.stdout[-2000:] + r.stderr[-2000:])

    def test_everything_else_leaves_the_flush(self):
        cases = {
            'movaps': ('0f28c2', self.ADDPS), 'andps': ('0f54c2', self.ADDPS), 'andpd (scalar use)': ('660f54c2', self.ADDSD),
            'minsd': ('f20f5dc2', self.ADDSD), 'maxps': ('0f5fc2', self.ADDPS), 'rcpss': ('f30f53c2', self.ADDSS), 'rsqrtps': ('0f52c2', self.ADDPS),
            'cvtsi2sd': ('f2480f2ac0', self.ADDSD), 'cvtss2sd': ('f30f5ac2', self.ADDSD), 'cvtsd2ss': ('f20f5ac2', self.ADDSS),
            'cvtps2pd': ('0f5ac2', self.ADDPD), 'cvtdq2ps': ('0f5bc2', self.ADDPS), 'pshufd': ('660f70c200', self.ADDPD),
            'movsd xmm0, xmm2': ('f20f10c2', self.ADDSD), 'movsd xmm0, [rax]': ('f20f1000', self.ADDSD), 'movups xmm0, [rax]': ('0f1000', self.ADDPS),
            'unpcklpd': ('660f14c2', self.ADDPD), 'pxor': ('660fefc2', self.ADDPD), 'movq xmm0, rax': ('66480f6ec0', self.ADDSD),
            'vcvtps2ph': ('c4e3791dc000', self.ADDPS),
            # a producer that does not own what the consumer reads
            'mulss -> addsd (other element size)': ('f30f59c2', self.ADDSD), 'mulsd -> addpd (the upper element)': ('f20f59c2', self.ADDPD),
            'mulps -> addpd': ('0f59c2', self.ADDPD), 'mulpd -> addps': ('660f59c2', self.ADDPS),
        }
        for name, (prod, cons) in cases.items():
            self.assertEqual(self.freed(prod, cons), 0, name)

    def test_the_value_must_come_from_this_block_and_survive(self):
        mul = 'f20f59c2'
        # a value that enters the block: the consumer alone; a producer whose result was overwritten by a move from xmm3 before the use
        self.assertEqual(self.freed(mul + 'f20f10c3', self.ADDSD), 0)         # movsd xmm0, xmm3 (the product is gone)
        self.assertEqual(self.freed(mul + '660fefc0', self.ADDSD), 0)         # pxor xmm0, xmm0
        self.assertEqual(self.freed(mul + 'f20f1100', self.ADDSD), 1)         # movsd [rax], xmm0: a store, xmm0 still the product
        self.assertEqual(self.freed(mul + '0f28d0', self.ADDSD), 1)           # movaps xmm2, xmm0: a copy of it elsewhere changes nothing
        # the sign-mask and negating multiplies are not producers (the handler never flushes them): ADDSUB's result is its fadd's
        self.assertEqual(self.freed('660fd0c2', self.ADDPD), 1)


@unittest.skipUnless(os.access(FEXC, os.X_OK), f'fexc not built: {FEXC} (set $FEXC)')
class AfpAccurateFma(unittest.TestCase):
    """AFP accurate plan, chunk 4 (A): in accurate mode without AFP every FMA is followed by the NaN check `fcmge v1, vResult, #0` (a site of
    kind `fma`, the three operand registers in `imm`), and nothing else about an FMA's code changes. The resident's handler and `fptrap`'s native
    oracle are the Rust side; here the shape: the check exists exactly in accurate mode, the registers it names still hold the operands when it
    runs (the destination aliasing each source), the result is in the register it compares, the guest register is written after it, and every
    FP mnemonic FEX emits in accurate mode is one the handler's table classifies."""
    AFP0 = ['--feature', 'afp=0', '--accurate']

    @staticmethod
    def vex(opcode, w, ymm, vvvv, rm):
        """VEX.66.0F38 `opcode xmm1, xmm<vvvv>, xmm<rm>`."""
        return f"c4e2{(w << 7 | (~vvvv & 15) << 3 | ymm << 2 | 1):02x}{opcode:02x}{0xc0 | 1 << 3 | rm:02x}"

    def test_every_fma_has_one_check_in_accurate_mode_only(self):
        n = 0
        for opcode in [o + k for o in (0x98, 0x9a, 0x9c, 0x9e, 0x96, 0x97) for k in (0x00, 0x10, 0x20)]:
            for scalar in (False, True):
                if scalar and opcode & 15 >= 6 and opcode & 15 != 8 and opcode & 15 not in (10, 12, 14):
                    continue
                if scalar and opcode & 15 in (6, 7):
                    continue
                for w in (0, 1):
                    for ymm in ((0, 1) if not scalar else (0,)):
                        for vvvv, rm in ((2, 3), (1, 3), (2, 1), (1, 1), (2, 2)):
                            hexs = self.vex(opcode + scalar, w, ymm, vvvv, rm)
                            d, rc = run(hexs, RIP, *self.AFP0)
                            self.assertEqual(rc, 0, hexs)
                            sites = [x for x in d['sites'] if x['kind'] == 'fma']
                            self.assertEqual(len(sites), 2 if ymm else 1, hexs)
                            self.assertEqual(d['code']['layout']['spill_bytes'], 0, hexs)
                            fast, rc = run(hexs, RIP, '--feature', 'afp=0')
                            self.assertEqual([x for x in fast['sites'] if x['kind'] == 'fma'], [], hexs)
                            n += 1
        self.assertGreater(n, 400)

    def test_the_named_registers_hold_the_operands_at_the_check(self):
        """Run the code up to (not including) each check natively: the static registers the site names are as they were, the result register
        (the check's source) holds the FMA's result, and the guest destination is not yet written."""
        rnd = random.Random(44)
        n = 0
        for opcode in (0x98, 0xa8, 0xb8, 0x9a, 0xaa, 0xba, 0x9c, 0xac, 0xbc, 0x9e, 0xae, 0xbe, 0xb6, 0xa7, 0x99, 0xb9, 0xbf):
            for w in (0, 1):
                for vvvv, rm in ((2, 3), (1, 3), (2, 1), (1, 1), (2, 2)):
                    hexs = self.vex(opcode, w, 0, vvvv, rm)
                    d, rc = run(hexs, RIP, *self.AFP0)
                    words, lines, spills = native_words(hexs, *self.AFP0)
                    lay = d['code']['layout']
                    site = next(x for x in d['sites'] if x['kind'] == 'fma')
                    at = (site['native_offset'] - lay['code_region_begin']) // 4
                    self.assertTrue(lines[at].startswith('fcmge'), (hexs, lines[at]))
                    regs = [site['imm'] >> (5 * k) & 31 for k in range(3)]
                    v = [0] * 32
                    for r in range(16, 32): v[r] = rnd.getrandbits(128)
                    x, v2, _ = native_run(words[:at], v=v, fpcr=0)
                    for r in regs:
                        if r >= 16: self.assertEqual(v2[r], v[r], (hexs, regs, 'operand overwritten', lines[:at]))
                    res = (words[at] >> 5) & 31
                    self.assertNotIn(res, regs, (hexs, 'the result shares a register with an operand'))
                    self.assertEqual(v2[17], v[17], (hexs, 'the guest destination written before the check'))
                    n += 1
        self.assertGreater(n, 100)

    def test_every_fp_mnemonic_in_accurate_mode_is_in_the_handlers_table(self):
        known = {'fadd', 'faddp', 'fcmeq', 'fcmge', 'fcmgt', 'fcmp', 'fcmpe', 'fcvt', 'fcvtl', 'fcvtl2', 'fcvtn', 'fcvtn2', 'fcvtzs', 'fdiv',
                 'fmadd', 'fmla', 'fmls', 'fmsub', 'fmul', 'fnmadd', 'fnmsub', 'frint32x', 'frint32z', 'frintx', 'fsqrt', 'fsub',
                 # no floating-point exception: moves, selects, sign changes, integer SIMD
                 'fcsel', 'fmov', 'fneg', 'fabs'}
        seen = set()
        forms = {h for _, h, *_ in DE_FORMS} | {h for _, h, *_ in AfpAccurateDe.FORMS}
        for h in sorted(forms):
            for extra in ([], ['--daz'], ['--ftz'], ['--daz', '--ftz'], ['--simd-unmasked', '0x3f']):
                _, lines, _ = native_words(h, *self.AFP0, *extra)
                for l in lines:
                    m = re.split(r'[ .]', l)[0]
                    if m.startswith('f') and m != 'fcsel': seen.add(m)
        self.assertEqual(seen - known, set())
        self.assertGreater(len(seen), 15)


class AfpNegation(unittest.TestCase):
    """AFP fallback, the free NaN-sign fixes (afp=0, fast mode): the addend of the packed VFMSUB/VFNMSUB/VFMADDSUB/VFMSUBADD and ADDSUB's
    subtrahend are negated by `fmul` by -1.0 / (-1, 1, -1, 1) (then `fmul`'s result is added) instead of `fneg` / `fcadd`, so a NaN keeps
    its sign as on x86. Run natively on the M4: the afp=0 code under an M2's FPCR against the AFP code under the M4's (AH = 1), over every
    combination of operand classes (zeros, denormals, infinities, QNaN, negative QNaN, SNaN) in every lane position, under every DAZ/FTZ key:
    the result lanes and the FPSR's flags (IOC DZC OFC UFC IXC) are identical. Not compared, as documented fast-mode deviations of
    other causes: more than one NaN operand (FMA's NaN order), a NaN first multiplicand of VFNMSUB (its fmls is one op), inf * 0 beside a NaN (class D) and invalid operations without a NaN operand
    (the default NaN's sign). Every 13th batch, all of them with $AFP_NEG_FULL=1 (18 minutes)."""
    FPSR_MASK = 0x1f   # IOC DZC OFC UFC IXC against the M4. IDC (0x80) is left out there: AH = 1 sets it for a denormal, FIZ does not, FZ does; an M2 sets it with FZ only (DE is software)
    CLASSES = {4: dict(one=0x3f800000, den=1, dneg=0x80000001, zero=0, nzero=0x80000000, inf=0x7f800000, ninf=0xff800000, qnan=0x7fc00000,
                       nqnan=0xffc00000, snan=0x7f800001),
               8: dict(one=0x3ff0000000000000, den=1, dneg=1 << 63 | 1, zero=0, nzero=1 << 63, inf=0x7ff0000000000000, ninf=0xfff0000000000000,
                       qnan=0x7ff8000000000000, nqnan=0xfff8000000000000, snan=0x7ff0000000000001)}
    KEYS = ((), ('--daz',), ('--ftz',), ('--daz', '--ftz'))
    # the registers (v16, v17, v18) = (xmm0, xmm1, xmm2): the multiplicands and the addend by operand order; the kind names ie_lane's rules
    ORDERS = {'231': (1, 2, 0), '213': (1, 0, 2)}
    KINDS = ('vfmsub', 'vfnmsub', 'vfmaddsub', 'vfmsubadd')

    def valid(self, e, ops, name, lane, daz=False):
        """The combination is compared: at most one NaN operand, and with a NaN no inf * 0 (D); with none, no invalid operation (under DAZ a
        denormal is a zero)."""
        if daz: ops = [o & 1 << 8 * e - 1 if fp_class(o, e)['den'] else o for o in ops]
        k = [fp_class(o, e) for o in ops]
        nans = sum(x['nan'] for x in k)
        if nans > 1 or (name == 'vfnmsub' and k[0]['nan']): return False   # (the one-op fmls negates the first multiplicand: a NaN there still flips)
        if name == 'addsub':   # x -/+ y (v16, v17): inf - inf
            return nans > 0 or not (k[0]['inf'] and k[1]['inf'] and (k[0]['neg'] == k[1]['neg']) == (lane % 2 == 0))
        if nans: return not ((k[0]['inf'] and k[1]['zero']) or (k[0]['zero'] and k[1]['inf']))
        return not ie_lane(ops, e, name, lane)

    def exec(self, fexc, hexs, e, lanes, key, afp):
        """(v16's lanes, FPSR flags) of the code of `hexs` for the lanes' (v16, v17, v18) operand values."""
        ck = (fexc, hexs, afp, key)
        if ck not in _NATIVE:
            words, _, spills = uz_block(fexc, hexs, *([] if afp else ['--feature', 'afp=0', *key]))
            self.assertEqual(spills, 0, hexs)
            # (the flags are cleared first and stored last: msr fpsr, xzr ... mrs x1, fpsr; str x1, [x28, #0x1ff8])
            _NATIVE[ck] = [0xd51b443f] + words + [0xd53b4421, 0xf9000000 | 0x3ff << 10 | 28 << 5 | 1]
        w = _NATIVE[ck]
        v = [0] * 32
        for j in range(len(lanes[0])): v[16 + j] = sum(lanes[i][j] << (8 * e * i) for i in range(len(lanes)))
        daz, ftz = '--daz' in key, '--ftz' in key
        r = native_run(w, v=v, fpcr=(6 | daz | ftz << 24) if afp else (daz and ftz) << 24)
        return [r[1][16] >> (8 * e * i) & (1 << 8 * e) - 1 for i in range(len(lanes))], struct.unpack_from('<Q', r[2], 0x1ff8)[0] & 0x9f

    def batches(self, e, roles, name, nops, daz=False):
        """Batches of the compared combinations, one per lane of the register: a combination sits in lanes of the parity it is valid for."""
        n = 16 // e
        every = list(itertools.product(self.CLASSES[e].values(), repeat=nops))
        pools = [[c for c in every if self.valid(e, [c[r] for r in roles] if nops == 3 else c, name, par, daz)] for par in (0, 1)]
        # (every 13th batch unless $AFP_NEG_FULL: the full product is about 68000 native runs, 18 minutes)
        for i in range(0, max(map(len, pools)), (n + 1) // 2 * (1 if os.environ.get('AFP_NEG_FULL') else 13)):
            yield [pools[l % 2][(i + l // 2) % len(pools[l % 2])] for l in range(n)]

    def compare(self, fexc, forms):
        """[(form, key, lanes, new result, M4 result, new flags, M4 flags)] of the batches that differ, and the number compared."""
        bad, n = [], 0
        for name, e, roles, text, nops, kind in forms:
            hexs = x86_asm([text])
            for key in self.KEYS:
                for b in self.batches(e, roles, kind, nops, '--daz' in key):
                    a0, f0 = self.exec(fexc, hexs, e, b, key, False)
                    a1, f1 = self.exec(FEXC, hexs, e, b, key, True)
                    n += 1
                    f0, f1 = f0 & self.FPSR_MASK, f1 & self.FPSR_MASK
                    if (a0, f0) != (a1, f1): bad.append((name, key, [tuple(hex(x) for x in c) for c in b], [hex(x) for x in a0], [hex(x) for x in a1], f0, f1))
        return bad, n

    def forms(self):
        fma = [(f'{k}{o}{t}', 4 if t == 'ps' else 8, r, f'{k}{o}{t} xmm0, xmm1, xmm2', 3, k) for k in self.KINDS for o, r in self.ORDERS.items() for t in ('ps', 'pd')]
        add = [(f'{v}addsub{t}', 4 if t == 'ps' else 8, (0, 1), f'{v}addsub{t} xmm0, ' + ('xmm0, xmm1' if v else 'xmm1'), 2, 'addsub')
               for v in ('', 'v') for t in ('ps', 'pd')]
        return fma, add

    @needs_afp_host
    def test_negations_keep_a_nans_sign_and_every_other_result_and_flag(self):
        fma, add = self.forms()
        bad, n = self.compare(FEXC, fma + add)
        self.assertGreater(n, 500)
        self.assertEqual(bad[:3], [], f'{len(bad)} of {n} batches differ')

    SNAN, SNAN2, QNAN, NQNAN, INF = 0x7f800001, 0x7f800002, 0x7fc00000, 0xffc00000, 0x7f800000

    def lanes(self, fexc, text, ops, afp, e=4):
        return self.exec(fexc, x86_asm([text]), e, [tuple(ops)] * (16 // e), (), afp)

    @needs_afp_host
    def test_nan_corner_cases_are_pinned(self):
        """The cases the sweep above skips, each against the M4's code (the x86 result). Fast mode's documented differences: the addend of the
        packed VFMSUB/VFNMSUB and the subtracted lanes of VFMADDSUB/VFMSUBADD reach the FMA quieted (by the multiply: IE is raised for an
        SNaN), so an SNaN addend with inf * 0 gives the default NaN (x86: the SNaN, quieted) and a second NaN is chosen as Arm does; the added
        lanes of VFMADDSUB/VFMSUBADD reach it as they are (exact); ADDSUB's operand is quieted too, which makes the QNaN first operand win as in x86."""
        S, S2, Q, INF = self.SNAN, self.SNAN2, self.QNAN, self.INF
        # (v16, v17, v18) = (xmm0, xmm1, xmm2); the 231 forms add xmm0, multiplying xmm1 and xmm2
        new, m4 = self.lanes(FEXC, 'vfmsub231ps xmm0, xmm1, xmm2', (S, INF, 0), False), self.lanes(FEXC, 'vfmsub231ps xmm0, xmm1, xmm2', (S, INF, 0), True)
        self.assertEqual(m4, ([S | 1 << 22] * 4, 1))
        self.assertEqual(new, ([Q] * 4, 1))   # the default NaN: a documented difference (nan-results, fma-invalid-flag)
        # addend SNaN, a multiplicand SNaN: the SNaN multiplicand is chosen (as the M4 does)
        self.assertEqual(self.lanes(FEXC, 'vfmsub231ps xmm0, xmm1, xmm2', (S, S2, 0x3f800000), False), self.lanes(FEXC, 'vfmsub231ps xmm0, xmm1, xmm2', (S, S2, 0x3f800000), True))
        # VFMADDSUB: the added lanes keep an SNaN addend (inf * 0 + SNaN: the SNaN, quieted, as x86), the subtracted lanes give the default NaN
        new, m4 = (self.lanes(f, 'vfmaddsub231ps xmm0, xmm1, xmm2', (S, INF, 0), a)[0] for f, a in ((FEXC, False), (FEXC, True)))
        self.assertEqual(m4, [S | 1 << 22] * 4)
        self.assertEqual(sorted(new), [Q, Q, S | 1 << 22, S | 1 << 22])
        # ADDSUB: QNaN first operand, SNaN second: the QNaN, as x86
        for text in ('addsubps xmm0, xmm1', 'vaddsubps xmm0, xmm0, xmm1'):
            self.assertEqual(self.lanes(FEXC, text, (Q, S), False)[0], [Q] * 4)
            self.assertEqual(self.lanes(FEXC, text, (Q, S), True)[0], [Q] * 4)

    def test_the_changed_forms_have_their_own_lowering_without_afp(self):
        for line in ('vfmsub231ps xmm0, xmm1, xmm2', 'vfnmsub231pd xmm0, xmm1, xmm2', 'vfmaddsub231ps ymm0, ymm1, ymm2',
                     'vfmsubadd231pd xmm0, xmm1, xmm2', 'addsubps xmm0, xmm1', 'vaddsubpd ymm0, ymm1, ymm2'):
            h = x86_asm([line])
            self.assertNotEqual(uz_block(FEXC, h, '--feature', 'afp=0')[0], uz_block(FEXC, h)[0], line)


@unittest.skipUnless(os.access(FEXC, os.X_OK), f'fexc not built: {FEXC} (set $FEXC)')
class AfpUpperZero(unittest.TestCase):
    AFP0 = ('--feature', 'afp=0')

    @staticmethod
    def ins(lines):   # FEX's insert of a scalar result into the register (`mov.d v16[0], v0[0]`, `mov.s ...`)
        return sum(bool(re.match(r'mov\.[hsd] v\d+\[0\], v0\[0\]$', l)) for l in lines)

    def test_known_zero_destinations_lose_the_insert(self):
        def ins(lines, *extra): return self.ins(uz_block(FEXC, x86_asm(lines), *self.AFP0, *extra)[1])
        z = ['movsd xmm0, qword ptr [rax]']
        self.assertEqual(ins(['addsd xmm0, xmm1']), 1)   # xmm0 live in: its bits 127:64 are the guest's
        self.assertEqual(ins(z + ['cvtsd2ss xmm0, xmm1']), 1)   # bits 63:32 of the double stay
        self.assertEqual(ins(['movss xmm0, dword ptr [rax]', 'cvtsd2ss xmm0, xmm1']), 0)
        for op in ('addsd xmm0, xmm1', 'mulsd xmm0, qword ptr [rax+8]', 'sqrtsd xmm0, xmm1', 'minsd xmm0, xmm1', 'cvtss2sd xmm0, xmm1',
                   'cvtsi2sd xmm0, rcx', 'cmpsd xmm0, xmm1, 1', 'roundsd xmm0, xmm1, 4', 'vfmadd231sd xmm0, xmm1, xmm2', 'divsd xmm0, xmm0'):
            self.assertEqual(ins(z + [op]), 0, op)
            for dirty in ('movhpd xmm0, qword ptr [rax+8]', 'unpcklpd xmm0, xmm1', 'addpd xmm0, xmm1', 'shufpd xmm0, xmm1, 1', 'movaps xmm0, xmm3'):
                self.assertEqual(ins(z + [dirty, op]), 1, (dirty, op))
        self.assertEqual(ins(['xorps xmm0, xmm0', 'cvtsi2ss xmm0, ecx', 'addss xmm0, xmm1', 'cvtss2sd xmm0, xmm0', 'addsd xmm0, xmm0']), 0)
        self.assertEqual(ins(['cvtsi2ss xmm0, ecx']), 1)   # into a live-in destination
        self.assertEqual(ins(['movss xmm0, dword ptr [rax]', 'addsd xmm0, xmm1']), 0)   # (bits 63:32 of the load are zero too)
        self.assertEqual(ins(['movsd xmm0, qword ptr [rax]', 'addsd xmm0, xmm1', 'addss xmm0, xmm1']), 1)   # an sd result: bits 63:32 unknown
        self.assertEqual(ins(['movsd xmm0, qword ptr [rax]', 'movss xmm0, xmm1', 'addsd xmm0, xmm1']), 0)   # merges into a zeroed register
        self.assertEqual(ins(['movsd xmm0, qword ptr [rax]', 'movsd xmm0, xmm1', 'addsd xmm0, xmm1']), 0)
        self.assertEqual(ins(['movsd xmm0, qword ptr [rax]', 'movsd xmm0, xmm1', 'addss xmm0, xmm1']), 1)   # bits 63:32 are xmm1's
        self.assertEqual(ins(['movss xmm0, dword ptr [rax]', 'movq xmm0, xmm3', 'addss xmm0, xmm1']), 1)   # MOVQ keeps bits 63:32
        self.assertEqual(ins(['movsd xmm2, qword ptr [rax]', 'vaddsd xmm0, xmm2, xmm1', 'mulsd xmm0, xmm1']), 0)   # VEX: src1's bits
        self.assertEqual(ins(['vaddsd xmm0, xmm2, xmm1']), 1)
        self.assertEqual(ins(['movsd xmm0, qword ptr [rax]', 'cmpneqsd xmm0, xmm1']), 1)   # NEQ/UNO/ORD insert themselves
        self.assertEqual(ins(['movq xmm0, qword ptr [rax]', 'xorpd xmm0, xmmword ptr [rax+16]', 'addsd xmm0, xmm1']), 1)   # a 16-byte mask
        self.assertEqual(ins(['movq xmm0, qword ptr [rax]', 'movq xmm3, qword ptr [rax+8]', 'xorpd xmm0, xmm3', 'addsd xmm0, xmm1']), 0)
        self.assertEqual(ins(['movsd xmm0, qword ptr [rax]', 'addsd xmm0, xmm1'], '--daz', '--ftz'), 0)   # through the flushes
        self.assertEqual(self.ins(uz_block(FEXC, x86_asm(['movsd xmm0, qword ptr [rax]', 'addsd xmm0, xmm1']))[1]), 0)   # AFP: no insert at all

    @needs_afp_host
    def test_sequences_keep_every_bit(self):
        rnd = random.Random(11)
        flt = lambda: struct.unpack('<I', struct.pack('<f', rnd.choice((1, -1)) * rnd.uniform(0.5, 100)))[0]
        vec = lambda: sum(flt() << 32 * k for k in range(4))
        n = 0
        for case in range(220):
            regs = [f'xmm{k}' for k in range(6)]
            lines = []
            for _ in range(rnd.randint(3, 12)):
                f = rnd.choice(UZ_FORMS)
                d, s, t = rnd.choice(regs), rnd.choice(regs), rnd.choice(regs)
                lines.append(f.format(d=d, s=s, t=t, D=d.replace('x', 'y', 1), S=s.replace('x', 'y', 1), T=t.replace('x', 'y', 1),
                                      o=8 * rnd.randint(0, 15), o16=16 * rnd.randint(0, 7), i8=rnd.randint(0, 7), i32=rnd.randint(0, 31),
                                      i16=rnd.randint(0, 15), i4=rnd.randint(0, 3), i256=rnd.randint(0, 255)))
            hexs = x86_asm(lines)
            extra = rnd.choice(((), (), ('--daz',), ('--ftz',), ('--simd-unmasked', '0x2')))
            x = [rnd.getrandbits(64) for _ in range(32)]
            x[4], x[7] = 0, vec() & (1 << 64) - 1   # rax: the memory operands (x4 = buf + 0x1000); rcx: two floats
            v = [0] * 16 + [vec() for _ in range(16)]
            buf = bytearray(8192)
            for k in range(0x1000, 0x1100, 4): buf[k:k + 4] = struct.pack('<I', flt())
            for k in range(0x1800, 0x1a00, 4): buf[k:k + 4] = struct.pack('<I', flt())   # (the frame's upper YMM halves and around)
            words, _, spills = uz_block(FEXC, hexs, *self.AFP0, *extra)
            self.assertEqual(spills, 0, lines)
            run = lambda w, fpcr: native_run(w, x=x, v=v, buf=bytes(buf), ptrs=[(4, 0x1000)], fpcr=fpcr)
            state = lambda r: ([r[0][k] for k in UZ_GPRS], r[1][16:], r[2])
            # the AFP code ignores the keys (the M4's FPCR flushes: FIZ for DAZ, FZ for FTZ); AH for both, so their NaNs agree
            afp = 6 | ('--daz' in extra) | ('--ftz' in extra) << 24
            self.assertEqual(state(run(words, 2)), state(run(uz_block(FEXC, hexs, *extra)[0], afp)), (lines, extra))
            n += sum(bool(UZ_SCALAR.match(l)) for l in lines)
        self.assertGreater(n, 300)


@unittest.skipUnless(os.access(FEXC, os.X_OK), f'fexc not built: {FEXC} (set $FEXC)')
class AfpTiny(unittest.TestCase):
    """AFP fallback, decision C (unmasked case): without AFP and with UE unmasked the SIMD stub of a multiply, divide, FMA or narrowing
    convert names its operands' registers (crates/abi `tiny`: width = meta, imm = five bits per slot, guest_offset2 = the word after the
    check's `cbnz`); the registers hold the operands at the check, and nothing is described for a host with AFP, with UE masked or for an
    instruction with an add (whose tiny result is exact)."""
    AFP0 = ['--feature', 'afp=0']
    UE = ['--simd-unmasked', '0x10']
    MUL, DIV, FMA, CVT, E8, SC, H2, NP, NA = 1, 2, 3, 4, 8, 16, 32, 64, 128
    # name, hex, meta, guest xmm registers of the slots in order (xmm1 = v17 ...)
    FORMS = [
        ('mulss', 'f30f59ca', MUL | SC, (1, 2)), ('mulsd', 'f20f59ca', MUL | E8 | SC, (1, 2)), ('mulps', '0f59ca', MUL, (1, 2)),
        ('mulpd', '660f59ca', MUL | E8, (1, 2)), ('divss', 'f30f5eca', DIV | SC, (1, 2)), ('divpd', '660f5eca', DIV | E8, (1, 2)),
        ('vmulss', 'c5ea59cb', MUL | SC, (2, 3)), ('vdivps', 'c5e85ecb', DIV, (2, 3)),
        ('vfmadd231sd', 'c4e2e9b9cb', FMA | E8 | SC, (2, 3, 1)), ('vfmadd231ps', 'c4e269b8cb', FMA, (2, 3, 1)),
        ('vfmsub231ps', 'c4e269bacb', FMA | NA, (2, 3, 1)), ('vfnmadd231sd', 'c4e2e9bdcb', FMA | E8 | SC | NP, (2, 3, 1)),
        ('vfnmsub231pd', 'c4e2e9becb', FMA | E8 | NP | NA, (2, 3, 1)),
        ('cvtsd2ss', 'f20f5aca', CVT | E8 | SC, (2,)), ('cvtpd2ps', '660f5aca', CVT | E8, (2,)),
    ]

    def sites(self, h, *extra):
        d, rc = run(h, RIP, *extra)
        self.assertEqual(rc, 0, h)
        return [s for s in d['sites'] if s['kind'] == 'simd'], d['code']['layout']['code_region_begin']

    def test_the_site_names_the_operand_registers_and_the_word_after_the_branch(self):
        for name, h, meta, guest in self.FORMS:
            sites, begin = self.sites(h, *self.AFP0, *self.UE)
            self.assertEqual(len(sites), 1, name)
            st = sites[0]
            self.assertEqual(st['width'], meta, name)
            slots = [st['imm'] >> 5 * k & 31 for k in range(6)]
            self.assertEqual(st['imm'] >> 30, 0, name)
            words, lines, spills = native_words(h, *self.AFP0, *self.UE)
            at = (st['guest_offset2'] - begin) // 4
            self.assertTrue(lines[at - 1].startswith('cbnz w1,') and lines[at].startswith('ldrb w1,'), (name, lines[at - 1:at + 1]))
            vals = {n: 0x0123456789abcdef0011223344556677 * (n + 3) & (1 << 128) - 1 for n in range(16)}
            v = [0] * 32
            for n, bits in vals.items(): v[16 + n] = bits
            after = native_run(words[:at - 1], v=v)[1]
            for k, n in enumerate(guest):
                self.assertEqual(after[slots[k]], vals[n], (name, k, 'v%d holds xmm%d at the check' % (slots[k], n)))

    def test_256_bit_forms_have_two_halves_and_adds_have_none(self):
        sites, _ = self.sites('c5ec59cb', *self.AFP0, *self.UE)   # vmulps ymm1, ymm2, ymm3
        self.assertEqual([s['width'] for s in sites], [self.MUL | self.H2])
        sites, _ = self.sites('c4e37d19d101' if False else 'c5fd5acb', *self.AFP0, *self.UE)   # vcvtpd2ps xmm1, ymm3: not an add, a narrowing of two halves
        self.assertEqual([s['width'] for s in sites], [self.CVT | self.E8 | self.H2])
        for name, h in (('addss', 'f30f58ca'), ('addps', '0f58ca'), ('sqrtsd', 'f20f51ca'), ('cvtss2sd', 'f30f5aca'), ('haddps', 'f20f7cca'),
                        ('addsubps', 'f20fd0ca'), ('minss', 'f30f5dca'), ('vcvtps2ph', 'c4e3791dd100')):
            for st in self.sites(h, *self.AFP0, *self.UE)[0]:
                self.assertEqual((st['width'], st['imm'], st['guest_offset2']), (0, 0, None), name)

    def test_dpps_describes_its_multiplies_only(self):
        sites, _ = self.sites('660f3a40caff', *self.AFP0, *self.UE)
        described = [s['width'] for s in sites if s['width']]
        self.assertEqual(described, [self.MUL])   # (the add levels are exact: no description, the check stays as it was)

    def test_nothing_with_afp_or_ue_masked_or_the_other_masks_only(self):
        for name, h, meta, guest in self.FORMS:
            for extra in ((*self.UE,), (*self.AFP0, '--simd-unmasked', '0x20'), (*self.AFP0, '--simd-unmasked', '0x2f'), ()):
                for st in self.sites(h, *extra)[0]:
                    self.assertEqual((st['width'], st['imm'], st['guest_offset2']), (0, 0, None), (name, extra))
            # (the code of a host with AFP, and of UE masked, is the code without the FexcKeep ops: the replay streams pin it, and so
            # does this: the same words with or without the description)
        w, _, _ = native_words('f30f59ca', *self.AFP0, '--simd-unmasked', '0x10')
        self.assertGreater(len(w), 0)


@unittest.skipUnless(os.access(FEXC, os.X_OK), f'fexc not built: {FEXC} (set $FEXC)')
class Slice1Exits(unittest.TestCase):
    def test_exit_sequences(self):
        with tempfile.TemporaryDirectory() as t:
            tmp = Path(t)
            for name, x in BRANCHES.items():
                with self.subTest(name):
                    d, rc = run(PRE + x)
                    self.assertEqual(rc, 0)
                    n, _ = check_exits(self, d, tmp, name)
                    self.assertEqual(n, 2 if name in ('jne rel8', 'bnd jne rel8', 'ds jne rel8 (hint, ignored)', 'gs jb rel8', 'je rel32', 'loop rel8', 'loope rel8', 'loopne rel8', 'jrcxz rel8',
                                                     'addr32 loop', 'jecxz', 'addr32 jne rel32', 'o16 jne rel32', 'o16 jne rel8', 'o16 loop', 'o16 jrcxz',
                                                     'fs o16 jb rel32') else 1, name)   # taken and fall-through gates
            for name, x in (('fall off the window', PRE), ('cut before cr3 write', PRE + SYSTEM['mov cr3,rax'])):
                with self.subTest(name):
                    d, rc = run(x)
                    n, _ = check_exits(self, d, tmp, name)
                    self.assertEqual(n, 1)

    def test_exit_sequence_text(self):
        # the literal exit form for a conditional branch: two link points, no frame access
        d, _ = run(PRE + '7505')
        with tempfile.TemporaryDirectory() as t:
            n, text = check_exits(self, d, Path(t), 'jne')
        self.assertEqual(n, 2)
        self.assertEqual(len(re.findall(r'svc #0x1', text)), 2)
        self.assertNotIn('x28', text)
        print('\nexit sequences of "add; xor; jne +5" under slice1:\n' + text)

    def test_fixture_programs(self):
        programs = access_sites.fixture_programs()
        full = cut = 0
        with tempfile.TemporaryDirectory() as t:
            tmp = Path(t)
            for p in programs:
                with self.subTest(p['name']):
                    k = access_sites.first_cut(p['asm'])
                    d, rc = run(p['code'], int(p['rip'], 16))
                    g = d['guest']
                    if k is None:
                        full += 1
                        self.assertEqual((rc, g['instructions_translated'], g['end']['reason']), (0, len(p['asm']), 'end_of_input'))
                    else:
                        cut += 1
                        self.assertEqual(g['instructions_translated'], k)
                        self.assertEqual(g['end']['reason'], 'unsupported_form')
                        if k == 0:
                            self.assertEqual((rc, d['status']), (1, 'no_code'))
                            continue
                    check_exits(self, d, tmp, p['name'])
                    for s in d['sites']:
                        self.assertEqual(s['ordering'], 'plain', p['name'])   # hardware TSO: no ldar/stlr
        print(f'\nfixtures: {full} translate completely, {cut} are cut (unsupported_form)')
        self.assertEqual((full, cut), (64, 0))

    def test_aligned_stores_skip_split_check(self):
        cases = [
            ("movaps [rdi], xmm0", "0f2907c3", 1, 0),
            ("movdqa [rsp+16], xmm0; mov [rsp+8], rdx", "660f7f4424104889542408c3", 1, 0),
            ("vmovaps [rdi], ymm0", "c5fc2907c3", 1, 0),
            ("movaps xmm0, [rdi]; mov [rdi+8], rax", "0f280748894708c3", 1, 0),
            ("movaps xmm0, [rdi+4]; mov [rdi+8], rax", "0f28470448894708c3", 1, 1),
        ]
        for name, hx, want_align, want_split in cases:
            with self.subTest(name):
                d, rc = run(hx, RIP, "--push-run")
                self.assertEqual(rc, 0, name)
                kinds = [s["kind"] for s in d["sites"]]
                self.assertEqual(kinds.count("align"), want_align, (name, kinds))
                self.assertEqual(kinds.count("split"), want_split, (name, kinds))



@unittest.skipUnless(os.access(FEXC, os.X_OK), f'fexc not built: {FEXC} (set $FEXC)')
class Slice1X87Commit(unittest.TestCase):
    def test_the_integer_pair_is_taken_only_where_a_full_stack_leaves_the_unit(self):
        # FILD m64, FISTP m64 stores the integer read (the store's site marked for the resident). With an x87 exception
        # unmasked the FILD's stack check is inline: onto a full stack it pushes the indefinite, which the FISTP must
        # convert (the integer indefinite, IE; QEMU has no x87 stack faults to compare a VM case with), so no pair there.
        marked = lambda *extra: [s['guest_offset2'] for s in run('df2bdf7b08', RIP, *extra)[0]['sites'] if s['kind'] == 'store']
        self.assertEqual(marked(), [0xC0000001])
        self.assertEqual(marked('--x87-unmasked', '0x4'), [None])
        # (a step unit: the FISTP alone, its store not a pair's)
        self.assertEqual([s['guest_offset2'] for s in run('df7b08', RIP, '--max-insts', '1')[0]['sites'] if s['kind'] == 'store'], [None])

    def test_fault_site_allows_pending_flags_but_rejects_early_architectural_flags(self):
        import verify_precision as vp
        d, rc = run('df38')  # FISTP qword ptr [rax]: conversion precedes the faultable store.
        self.assertEqual(rc, 0)
        code = bytes.fromhex(d['code']['hex'])
        with tempfile.TemporaryDirectory() as t:
            self.assertEqual(vp.verify(d, Path(t))[0], [])
            dis = native_code.disassemble(code, d['code']['layout']['code_region_end'], Path(t))
            at = next(o for o, text in dis.items()
                      if native_code.native_access(text) == ('store', 1, 'x28', None, vp.X87_PENDING, 'none'))
            old = int.from_bytes(code[at:at + 4], 'little')
            # Change the scratch-byte store to a word store into architectural x87 exception flags.
            word = 0xb9000000 | (0x4b4 // 4) << 10 | (old & 0x3ff)
            bad = dict(d, code=dict(d['code'], hex=(code[:at] + word.to_bytes(4, 'little') + code[at + 4:]).hex()))
            self.assertTrue(any('store' in e and 'before the site' in e for e in vp.verify(bad, Path(t))[0]))


    # M2 task 4: the x87 stack pass keeps ST(i), TOP and the tags in host registers across the instructions of a block and
    # the exception flags in FPSR, and writes the guest-state page before every instruction that can fault. The check, by
    # running the code: a block is run natively up to each of its fault points (an access site; an x87 stack check's
    # branch), and the page's x87 state there (with FPSR's flags as the resident's bank takes them) must be the state
    # the instructions before it leave when each runs alone, as a one-instruction unit (--max-insts 1: no cache, the
    # masked stack fault response inline). Programs: memory and register forms mixed, pushes and pops, exchanges, a
    # store that converts first, compares, FNSTSW, integer instructions between; from an empty and from a part-filled
    # stack, with a stack underflow and an overflow (the instruction with the fault is not run: its stub is the point).
    X87_PROGRAMS = [
        ['fld qword ptr [rbx]', 'fld qword ptr [rbx+8]', 'fmul st, st(1)', 'fadd qword ptr [rbx+16]', 'fxch st(1)', 'fstp qword ptr [rbx+64]',
         'fsqrt', 'fst dword ptr [rbx+72]', 'fchs', 'fistp dword ptr [rbx+80]'],
        ['fld1', 'fldz', 'fld st(1)', 'faddp st(2), st', 'fcomip st, st(1)', 'fadd dword ptr [rbx+32]', 'fnstsw word ptr [rbx+88]',
         'fild dword ptr [rbx+40]', 'fdivrp st(1), st', 'fstp qword ptr [rbx+96]'],
        ['fld qword ptr [rbx+16]', 'add rax, 1', 'fld st(0)', 'fmul st, st(0)', 'mov rcx, [rbx]', 'fsubp st(1), st', 'fabs',
         'fcom qword ptr [rbx+8]', 'fnstsw ax', 'fstp dword ptr [rbx+104]'],
        ['fadd st, st(1)', 'fld qword ptr [rbx]', 'fxch st(2)', 'fmul qword ptr [rbx+24]', 'ffree st(1)', 'fadd st, st(1)', 'fst qword ptr [rbx+112]',
         'fstp st(1)', 'fistp qword ptr [rbx+120]'],
        ['fld qword ptr [rbx+48]', 'fld qword ptr [rbx+56]', 'fdiv st, st(1)', 'fmul dword ptr [rbx+36]', 'fstp dword ptr [rbx+128]', 'frndint',
         'fld qword ptr [rbx]', 'fucomip st, st(1)', 'fstp qword ptr [rbx+136]'],
        ['fld qword ptr [rbx]'] * 9 + ['fstp qword ptr [rbx+64]', 'fadd qword ptr [rbx+8]'],
        ['fstp qword ptr [rbx+64]', 'fld qword ptr [rbx]', 'faddp st(1), st', 'fmul qword ptr [rbx+8]', 'fstp qword ptr [rbx+72]', 'fstp qword ptr [rbx+80]',
         'fadd qword ptr [rbx]', 'fst qword ptr [rbx+88]'],
        # (the review of M2 task 4) forms beside the usual: FXAM and FTST, the top moved without a push or pop, FFREEP,
        # the deepest register read (FCMOV is not here: the runs carry no flags from one instruction to the next), and a block that ends in register-only instructions (its state at the exit is compared)
        ['fld qword ptr [rbx+8]', 'fxam', 'fnstsw word ptr [rbx+88]', 'ftst', 'fld qword ptr [rbx]', 'fincstp', 'fst qword ptr [rbx+64]', 'fdecstp',
         'fld st(7)', 'fstp qword ptr [rbx+72]', 'ffreep st(0)', 'fadd st, st(0)', 'fchs', 'fld1', 'fxch st(1)'],
        # a block with no x87 arithmetic (what 32-bit SSE code has around a call that returns a double): FLD m64 is done with
        # integer words and no x87 run; a denormal (DE), a signalling NaN (IE, quieted), ordinary values, against the
        # one-instruction units' quieting multiply
        ['fld qword ptr [rbx+24]', 'fld qword ptr [rbx+200]', 'fxch st(1)', 'fstp qword ptr [rbx+64]', 'fld qword ptr [rbx]', 'fld qword ptr [rbx+208]',
         'fstp qword ptr [rbx+72]', 'fstp qword ptr [rbx+80]', 'fstp qword ptr [rbx+88]'],
        ['fld qword ptr [rbx+40]', 'fld qword ptr [rbx+216]', 'fstp qword ptr [rbx+64]', 'fstp qword ptr [rbx+72]'],   # (infinity, -0)
        # MMX between x87 instructions: two MMX instructions in a row (the top and tags set once), EMMS, x87 again
        ['fld1', 'fld qword ptr [rbx]', 'movq mm1, qword ptr [rbx+16]', 'paddb mm1, mm1', 'movq qword ptr [rbx+64], mm1', 'emms', 'fldz',
         'fadd qword ptr [rbx+8]', 'fstp qword ptr [rbx+72]'],
    ]
    X87_MEMORY = struct.pack('<8d', 1.5, -2.25, 1e300, 1e-320, 3.0, float('inf'), 7.0, 0.1) + bytes(8)
    X87_MEMORY = X87_MEMORY[:32] + struct.pack('<ff', 1e-40, 2.5) + struct.pack('<i', -7) + X87_MEMORY[44:]
    X87_MEMORY = X87_MEMORY.ljust(200, b'\0') + struct.pack('<QQQ', 0x7ff0000000000001, 0xfff8000000001234, 1 << 63)   # an SNaN, a QNaN with a payload, -0

    @staticmethod
    def x87_state(buf, fpsr):
        """The x87 state the resident would bank: the registers, TOP, the tags, the flag bytes, and the exception word with the
        flags an open run still holds (runtime x87::fold_run), and the memory the program wrote."""
        word = int.from_bytes(buf[0x4b4:0x4b8], 'little')
        if buf[0x414]:
            word |= (buf[0x412] if buf[0x412] & 0x20 else fpsr) & 0x9f
        word |= buf[0x410] & 1   # (FSW.IE is the IE byte or the word's bit 0: either may hold it)
        flags = bytes(buf[0x410 + k] for k in (5, 6, 8, 9, 10, 11, 14))   # PE SF C0 C1 C2 TOP C3
        return [buf[0x420 + 16 * i:0x428 + 16 * i].hex() for i in range(8)], flags.hex(), buf[0x4b2], hex(word), buf[0x1000:0x1100].hex()

    def x87_run(self, d, cut, buf, ptr, patch=(), fpcr=6, maps=None, insn=None):
        """Runs the code of compile `d` up to the word at `cut` on `buf`; (buf after, FPSR). Branches to stubs fall through."""
        lay = d['code']['layout']
        code = bytes.fromhex(d['code']['hex'])
        b = lay['code_region_begin']
        words = list(struct.unpack(f'<{(cut - b) // 4}I', code[b:cut]))
        for k, w in enumerate(words):
            at = b + 4 * k
            t = at + 4 * ((w >> 5 & 0x3fff) - (1 << 14 if w >> 18 & 1 else 0)) if w & 0x7e000000 == 0x36000000 else \
                at + 4 * ((w >> 5 & 0x7ffff) - (1 << 19 if w >> 23 & 1 else 0)) if w & 0x7e000000 == 0x34000000 or w & 0xff000010 == 0x54000000 else \
                at + 4 * ((w & 0x3ffffff) - (1 << 26 if w >> 25 & 1 else 0)) if w & 0x7c000000 == 0x14000000 else None
            if t is not None and t >= cut:
                self.assertIn(t, patch, f'a branch at +{at} leaves the code before +{cut}')
                words[k] = 0xd503201f
        x, v, out = native_run(words + [0xd53b4420], buf=bytes(buf), ptrs=[(ptr, 0x1000)], fpcr=fpcr)   # mrs x0, fpsr
        out = bytearray(out)
        if maps is not None and (m := maps.get(insn)):
            # The x87 map of the instruction (the code wrote nothing of the x87 state before it): as the resident rebuilds
            # the page from it when it banks the state at one of the instruction's fault points (runtime x87::rebuild).
            for r, reg in enumerate(m['regs']):
                if reg != 255: out[0x420 + 16 * r:0x428 + 16 * r] = (v[reg] & (1 << 64) - 1).to_bytes(8, 'little')
            out[0x41b], out[0x4b2] = m['top'], m['tags']
        return out, x[0]

    @needs_afp_host
    def test_the_page_holds_the_x87_state_before_every_fault_point(self):
        # (guess: the 32-bit block also compiled for the stack top and tags it starts with, `--x87-guess`: the registers are
        # fields at fixed offsets and the tag byte a constant; its test's stub is a fault point like the others. Such a block
        # writes no x87 state before an instruction that can fault: at its fault points the state is the page's with the
        # instruction's x87 map applied, which must again be what the instructions before it leave when run alone.)
        # (afp: the code for a Mac without AFP, run here under its FPCR: the same caches, the flags copied after each op.)
        points = stubs_seen = guessed = exits = mapped = stale = 0
        # ('accurate': the same Mac's accurate mode, the per-operation wrapper; False is its fast mode, x87 runs as with AFP.)
        for bits, guess, afp in ((64, False, True), (32, False, True), (32, True, True), (64, False, False), (32, True, False),
                                 (64, False, 'accurate'), (32, True, 'accurate')):
            extra = ['--ext-conds', '4', '--push-run', '--narrow-cmp'] + (['--bitness', '32'] if bits == 32 else []) + \
                    ([] if afp is True else ['--feature', 'afp=0'] + (['--accurate'] if afp else []))
            fpcr = 6 if afp is True else 0
            for prog in self.X87_PROGRAMS:
                lines = [l.replace('rbx', 'ebx').replace('rax', 'eax').replace('rcx', 'ecx') for l in prog] if bits == 32 else prog
                each = [x86_asm((['.code32'] if bits == 32 else []) + [l]) for l in lines]
                starts = [sum(len(h) // 2 for h in each[:i]) for i in range(len(each))]
                for filled in (0, 3):
                    buf = bytearray(8192)
                    buf[0x41b] = 5 if filled else 0
                    buf[0x4b2] = sum(1 << (5 + i & 7) for i in range(filled))
                    for i in range(filled): buf[0x420 + 16 * (5 + i & 7):0x428 + 16 * (5 + i & 7)] = struct.pack('<d', 10.0 + i)
                    buf[0x1000:0x1000 + len(self.X87_MEMORY)] = self.X87_MEMORY
                    d, rc = run(''.join(each), RIP, *extra, *(['--x87-guess', hex(0x1000 | buf[0x41b] << 8 | buf[0x4b2])] if guess else []))
                    self.assertEqual((rc, d['guest']['instructions_translated'], d['code']['layout']['spill_bytes']), (0, len(each), 0), (bits, prog))
                    ptr = d['state_abi']['static_registers_gpr_order_rax_rcx_rdx_rbx_rsp_rbp_rsi_rdi_r8_to_r15_then_pf_af'][3]
                    code = bytes.fromhex(d['code']['hex'])
                    stubs = {s['native_offset'] for s in d['sites'] if s['kind'] in access_sites.STUBS}
                    self.assertEqual(any(s['kind'] == 'x87guess' for s in d['sites']), guess, (bits, prog))
                    maps = {m['insn_native_offset']: m for m in d['x87_maps']}
                    self.assertTrue(guess or not maps, (bits, prog))   # (the map needs the guess: every register's number)
                    # the state before each instruction, each one alone before it
                    before, ref, fault = [], bytearray(buf), None
                    for i, h in enumerate(each):
                        before.append(self.x87_state(ref, 0))
                        one, rc1 = run(h, RIP + starts[i], *extra, '--max-insts', '1')
                        self.assertEqual(rc1, 0, (bits, lines[i]))
                        c1 = bytes.fromhex(one['code']['hex'])
                        lay = one['code']['layout']
                        end = next(o for o in range(lay['code_region_begin'], lay['code_region_end'], 4) if int.from_bytes(c1[o:o + 4], 'little') & 0xffe0001f == 0xd4000001)
                        ref, fpsr = self.x87_run(one, end, ref, ptr, {s['native_offset'] for s in one['sites'] if s['kind'] in access_sites.STUBS}, fpcr)
                        word = int.from_bytes(ref[0x4b4:0x4b8], 'little') | ((ref[0x412] if ref[0x412] & 0x20 else fpsr) & 0x9f if ref[0x414] else 0)
                        ref[0x4b4:0x4b8] = word.to_bytes(4, 'little')   # as the resident's bank does; the next unit starts with no run open
                        ref[0x411] = ref[0x412] = ref[0x414] = 0
                        if fault is None and ref[0x416]: fault = i   # (SF: the block's code past its stub is not what runs after a stack fault)
                    for s in d['sites']:
                        i = starts.index(s['guest_offset'])
                        if fault is not None and i > fault: continue
                        cut = s['native_offset']
                        if s['kind'] in access_sites.STUBS:
                            if s['kind'] not in ('x87tag', 'x87guess'): continue   # (a split store's check: its store site is checked)
                            cut = next(o for o in range(d['code']['layout']['code_region_begin'], s['native_offset'], 4)
                                       if (w := int.from_bytes(code[o:o + 4], 'little')) & 0x7e000000 == (0x34000000 if s['kind'] == 'x87guess' else 0x36000000) and
                                       o + 4 * (w >> 5 & (0x7ffff if s['kind'] == 'x87guess' else 0x3fff)) == s['native_offset'])
                            stubs_seen += s['kind'] == 'x87tag'
                            guessed += s['kind'] == 'x87guess'
                        got, fpsr = self.x87_run(d, cut, buf, ptr, stubs, fpcr, maps, s['insn_native_offset'])
                        self.assertEqual(self.x87_state(got, fpsr), before[i], (bits, guess, afp, filled, lines[i], s['kind'], s['native_offset']))
                        if s['insn_native_offset'] in maps:
                            mapped += 1
                            raw, fpsr = self.x87_run(d, cut, buf, ptr, stubs, fpcr)   # (without the map the page alone is not the state)
                            stale += self.x87_state(raw, fpsr) != before[i]
                        points += 1
                    if fault is None:   # the block's exit (its last instructions may be register-only: nothing after them wrote the page but the exit)
                        lay = d['code']['layout']
                        end = next(o for o in range(lay['code_region_begin'], lay['code_region_end'], 4) if int.from_bytes(code[o:o + 4], 'little') & 0xffe0001f == 0xd4000001)
                        got, fpsr = self.x87_run(d, end, buf, ptr, stubs, fpcr)
                        self.assertEqual(self.x87_state(got, fpsr), self.x87_state(ref, 0), (bits, guess, afp, filled, 'exit'))
                        exits += 1
        self.assertGreater(points, 500)
        self.assertGreater(stubs_seen, 80)
        self.assertGreaterEqual(guessed, 4 * len(self.X87_PROGRAMS))
        self.assertGreater(exits, 30)
        self.assertGreater(mapped, 100)
        self.assertGreater(stale, mapped // 2)


    def test_a_restarted_compile_keeps_no_x87_map_of_the_first_attempt(self):
        # (The review of M2 task 4's map.) FEX's JIT starts a unit over when its code outgrows the buffer or a branch's
        # reach; what the x87 hooks recorded for the first attempt (the maps, the slots of a map not yet closed) must go
        # with it. 2,400 instructions restart: one map per instruction's start then, each at a PC-table entry of its
        # instruction, none twice (the compiler before the fix gave 4,798 records for 2,399 instructions).
        body = ['fld qword ptr [eax]', 'fstp qword ptr [ebx]', 'pshufb xmm1, xmmword ptr [ecx]', 'bsf edx, dword ptr [esi]'] * 600
        d, rc = run(x86_asm(['.code32'] + body), RIP, '--bitness', '32', '--ext-conds', '4', '--push-run', '--narrow-cmp', '--x87-guess', '0x1000')
        self.assertEqual((rc, d['guest']['instructions_translated'], d['code']['layout']['spill_bytes']), (0, len(body), 0))
        entries = {(e['native_offset'], e['guest_offset']) for e in d['pc_table']['entries']}
        keys = [m['insn_native_offset'] for m in d['x87_maps']]
        self.assertEqual(len(keys), len(set(keys)))
        self.assertEqual(len(keys), len(body) - 1)   # (every instruction but the first has pending x87 state before it)
        self.assertTrue(all((m['insn_native_offset'], m['guest_offset']) in entries for m in d['x87_maps']))
        self.assertTrue(all(sum(r != 255 for r in m['regs']) <= 2 for m in d['x87_maps']))   # (at most the two registers the pair of instructions wrote)

    def _disasm_trap(self, d):
        code = bytes.fromhex(d['code']['hex'])
        end = d['code']['layout']['code_region_end']
        lits = [(r['offset'], r['size']) for r in d['code']['relocations'] if r['size']]
        with tempfile.TemporaryDirectory() as t:
            return native_code.disassemble(code, end, Path(t), lits), code[:end]

    def test_no_fpsr_or_mrs_fpcr_and_shadow_words(self):
        lines = [
            'fld qword ptr [eax]',
            'fadd st, st(0)',
            'fstp dword ptr [esp]',
            'cvttsd2si ecx, qword ptr [esp]',
            'fild dword ptr [eax]',
            'fistp dword ptr [esp]',
            'fnstsw ax',
            'stmxcsr dword ptr [esp]',
        ]
        hexs = x86_asm(['.code32'] + lines)
        d, rc = run(hexs, 0x8048000, '--bitness', '32', '--feature', 'afp=0', '--fp-trap-flags', '--ext-conds', '4', '--push-run', '--narrow-cmp')
        self.assertEqual((rc, d['status'], d['guest']['instructions_translated']), (0, 'ok', len(lines)), d.get('guest'))
        dis, _ = self._disasm_trap(d)
        fpsr = [w for w in dis.values() if 'fpsr' in w.lower()]
        mrs_fpcr = [w for w in dis.values() if w.startswith('mrs ') and 'fpcr' in w.lower()]
        self.assertEqual(fpsr, [], dis)
        self.assertEqual(mrs_fpcr, [], dis)

    def test_sse_run_end_trap_ldmxcsr_and_fldcw(self):
        # Pure SSE block gets RUN_END_TRAP (6 words: strb wzr; ldp w0,w1; eor; cbz +12; msr fpcr,x1; str w1,[x28,#0x54]).
        sse_hex = x86_asm(['.code32', 'mulsd xmm0, xmm1', 'mulsd xmm0, xmm1'])
        d, rc = run(sse_hex, 0x8048000, '--bitness', '32', '--feature', 'afp=0', '--fp-trap-flags', '--narrow-cmp', '--ext-conds', '4')
        self.assertEqual(rc, 0)
        _, raw = self._disasm_trap(d)
        w = [int.from_bytes(raw[i:i + 4], 'little') for i in range(0, len(raw), 4)]
        self.assertEqual(w[1], 0x3900_0380 | ((0x3f0 + 36) << 10) | 0x400000)  # ldrb w0, [x28, #X87_RUN]
        end = 2 + (w[2] >> 5 & 0x7ffff)
        self.assertEqual(w[end:end + 6], [
            0x3910_539f,  # strb wzr, [x28, #X87_RUN]
            0x294a_8780,  # ldp w0, w1, [x28, #0x54]
            0x4a01_0000,  # eor w0, w0, w1
            0x3400_0060,  # cbz w0, +12
            0xd51b_4401,  # msr fpcr, x1
            0xb900_5781,  # str w1, [x28, #0x54]
        ])
        # fldcw updates [x28, #0x50] via bfi.
        fcw_hex = x86_asm(['.code32', 'fldcw word ptr [eax]'])
        d2, rc2 = run(fcw_hex, 0x8048000, '--bitness', '32', '--feature', 'afp=0', '--fp-trap-flags', '--narrow-cmp', '--ext-conds', '4')
        self.assertEqual(rc2, 0)
        dis2, _ = self._disasm_trap(d2)
        self.assertTrue(any('bfi' in ln for ln in dis2.values()), dis2)
        self.assertFalse(any('fpsr' in ln.lower() for ln in dis2.values()), dis2)

    def test_gate_conditions_disable_trap_flags(self):
        x87_hex = x86_asm(['.code32', 'fld qword ptr [eax]', 'fstp dword ptr [esp]', 'cvttsd2si eax, qword ptr [esp]'])
        for extra in [
            ('--bitness', '64', '--feature', 'afp=0'),
            ('--bitness', '32', '--feature', 'afp=1'),
            ('--bitness', '32', '--feature', 'afp=0', '--accurate'),
            ('--bitness', '32', '--feature', 'afp=0', '--daz'),
            ('--bitness', '32', '--feature', 'afp=0', '--ftz'),
            ('--bitness', '32', '--feature', 'afp=0', '--x87-unmasked', '1'),
            ('--bitness', '32', '--feature', 'afp=0', '--simd-unmasked', '1'),
            ('--bitness', '32', '--feature', 'afp=0', '--max-insts', '1'),
        ]:
            d, rc = run(x87_hex, 0x8048000, *extra, '--fp-trap-flags')
            self.assertEqual(rc, 0, extra)
            dis, _ = self._disasm_trap(d)
            self.assertTrue(any('fpsr' in w.lower() for w in dis.values()), (extra, dis))

    def test_trap_flags_subblock_x87_run_reset(self):
        # Bug 1 regression: closing an x87 run before an IR subblock terminator (OP_EXITFUNCTION) must not leak
        # FEXC_RUN_CLOSED into the next IR subblock of the same --ext-conds unit.
        hexs = x86_asm([
            '.code32',
            'fld1',
            'addsd xmm0, xmm1',
            'test eax, eax',
            'jz 1f',
            'mulsd xmm0, xmm1',
            '1:',
            'ret',
        ])
        d, rc = run(hexs, 0x8048000, '--bitness', '32', '--feature', 'afp=0', '--fp-trap-flags', '--ext-conds', '4', '--push-run', '--narrow-cmp')
        self.assertEqual((rc, d['status']), (0, 'ok'), d.get('guest'))
        _, raw = self._disasm_trap(d)
        words = [int.from_bytes(raw[i:i + 4], 'little') for i in range(0, len(raw), 4)]
        # Both SSE exit subblocks must emit FexcX87RunEnd: ldrb w0, [x28, #0x414] (0x3950_5380) and strb wzr, [x28, #0x414] (0x3910_539f).
        self.assertGreaterEqual(words.count(0x3950_5380), 2, [hex(w) for w in words])
        self.assertGreaterEqual(words.count(0x3910_539f), 2, [hex(w) for w in words])

    def test_vcvtps2ph_rounding_shadowed_under_trap_flags(self):
        # Bug 2 regression: PushRoundingMode / PopRoundingMode for explicit-rounding VCVTPS2PH must shadow CUR_FPCR
        # and reload SSE_FPCR_TARGET rather than reading hardware FPCR with mrs and restoring a stale FPCR.
        for form_hex in ('c4e3791dc800', 'c4e3791dc801', 'c4e3791dc802', 'c4e3791dc803', 'c4e37d1dc800'):
            with self.subTest(form_hex=form_hex):
                d, rc = run(form_hex, 0x8048000, '--bitness', '32', '--feature', 'afp=0', '--fp-trap-flags')
                self.assertEqual((rc, d['status']), (0, 'ok'), d.get('guest'))
                dis, raw = self._disasm_trap(d)
                self.assertEqual([w for w in dis.values() if w.startswith('mrs ') and 'fpcr' in w.lower()], [], dis)
                words = [int.from_bytes(raw[i:i + 4], 'little') for i in range(0, len(raw), 4)]
                # ldr w0, [x28, #0x58] = 0xb940_5b80; str w0, [x28, #0x54] = 0xb900_5780; msr fpcr, x0 = 0xd51b_4400.
                self.assertGreaterEqual(words.count(0xb940_5b80), 2, dis)
                self.assertGreaterEqual(words.count(0xb900_5780), 2, dis)
                self.assertGreaterEqual(words.count(0xd51b_4400), 2, dis)
        d64, rc64 = run('c4e3791dc800', RIP, '--bitness', '64', '--feature', 'afp=0', '--fp-trap-flags')
        self.assertEqual(rc64, 0)
        dis64, _ = self._disasm_trap(d64)
        self.assertTrue(any(w.startswith('mrs ') and 'fpcr' in w.lower() for w in dis64.values()), dis64)

    def test_pure_integer_32bit_args_read_with_trap_flags(self):
        # Bug 4 regression: pure integer 32-bit blocks must not read FP request arguments (accurate, unmasked, daz, ftz).
        code = bytes.fromhex('01d8c3')  # add eax, ebx; ret
        base_args = ['--profile', 'slice1', '--rip', '0x8048000', '--bitness', '32', '--feature', 'afp=0']
        p = subprocess.Popen([FEXC, '--serve', '--serve-mode', 'reuse'], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        try:
            def ask(args):
                a = b''.join(x.encode() + b'\0' for x in args)
                body = struct.pack('<I', len(a)) + a + code
                p.stdin.write(struct.pack('<I', len(body)) + body)
                p.stdin.flush()
                n, = struct.unpack('<I', p.stdout.read(4))
                r = p.stdout.read(n)
                return struct.unpack('<iIIII', r[:20])
            c0, _, _, _, ar0 = ask(base_args)
            c1, _, _, _, ar1 = ask(base_args + ['--fp-trap-flags'])
        finally:
            p.stdin.close()
            p.stdout.close()
            p.wait()
        self.assertEqual((c0, c1), (0, 0))
        self.assertEqual(ar1, ar0)
        self.assertEqual(ar1 & ((1 << 6) | (1 << 11) | (1 << 12)), 0, hex(ar1))


@unittest.skipUnless(os.access(FEXC, os.X_OK), f'fexc not built: {FEXC} (set $FEXC)')
class Slice1DivisionChecks(unittest.TestCase):
    def test_p11_pins_the_exact_check(self):
        # A real compile of every div/idiv form verifies; one-word mutations of its #DE checks (the extend of the
        # 32-bit high check, the bitfield of the 8-bit one, the divisor register, the 8-bit dividend copy, FEX's
        # 64-bit fast-path selector) must each be reported by P11.
        import verify_precision as vp
        p = next(p for p in vp.adversarial() if p['name'] == 'division-forms')
        d, _ = run(p['code'], int(p['rip'], 16))
        code = bytes.fromhex(d['code']['hex'])
        with tempfile.TemporaryDirectory() as t:
            self.assertEqual(vp.verify(d, Path(t))[0], [])
            dis = native_code.disassemble(code, d['code']['layout']['code_region_end'], Path(t))
            for text, change, why in (('sub x0, x0, w7, uxtw', lambda w: w & ~(7 << 13) | 1 << 13, 'exact #DE check'),   # uxth
                                      ('ubfx x0, x23, #8, #8', lambda w: w + (1 << 16) + (1 << 10), 'exact #DE check'),   # #9, #8
                                      ('sub x0, x0, w20, uxtb', lambda w: w + (1 << 16), 'operands'),                     # w21
                                      ('uxth w23, w4', lambda w: w + (2 << 5), 'copy of AX'),                             # w6
                                      ('cbz x5, ', lambda w: w + 1, 'selector'),                                          # cbz x6
                                      ('eor x0, x0, x5', lambda w: w & ~(31 << 16), 'selector')):                         # x0
                o = min(o for o, x in dis.items() if x.startswith(text))   # first occurrence
                w = change(int.from_bytes(code[o:o + 4], 'little'))
                bad = dict(d, code=dict(d['code'], hex=(code[:o] + w.to_bytes(4, 'little') + code[o + 4:]).hex()))
                problems = vp.verify(bad, Path(t))[0]
                self.assertTrue(any(why in m for m in problems), (text, problems))


@unittest.skipUnless(os.access(FEXC, os.X_OK), f'fexc not built: {FEXC} (set $FEXC)')
class Slice1SelfLoopsAndStop(unittest.TestCase):
    """S2c0: a jcc back to its own block's entry exits like any taken edge; E1b: no block has a stop check."""
    STOP = 0x94000000   # bl . (E1's stop check, gone)

    def test_self_loop_exits(self):
        body = '4883c001' + '48ffc9'   # add rax,1 ; dec rcx  (7 bytes)
        import verify_precision as vp
        with tempfile.TemporaryDirectory() as t:
            for cc in range(16):
                for name, jcc, size in (('rel8', f'{0x70 + cc:02x}f7', 2), ('rel32', f'0f{0x80 + cc:02x}f3ffffff', 6)):
                    with self.subTest(f'j{cc:x} {name}'):
                        d, rc = run(body + jcc)
                        self.assertEqual((rc, d['guest']['instructions_translated']), (0, 3))
                        n, _ = check_exits(self, d, Path(t), name)
                        self.assertEqual(n, 2)                                # taken and fall-through gates
                        lits = literal_exits(d)
                        self.assertIn(hex(RIP), lits)                         # the taken edge exits to the block's own entry
                        self.assertIn(hex(RIP + 7 + size), lits)
                        code = bytes.fromhex(d['code']['hex'])
                        end = d['code']['layout']['code_region_end']
                        lit = [(r['offset'], r['size']) for r in d['code']['relocations'] if r['size']]
                        dis = native_code.disassemble(code, end, Path(t), lit)
                        self.assertEqual(vp.entry_and_branches(d, dis, sorted(dis)), [])   # P12, P13

    def test_self_loop_exits_of_loop_and_jrcxz(self):
        body = '4883c001' + '48ffc9'
        import verify_precision as vp
        with tempfile.TemporaryDirectory() as t:
            for name, op in (('loopne', 0xe0), ('loope', 0xe1), ('loop', 0xe2), ('jrcxz', 0xe3)):
                with self.subTest(name):
                    d, rc = run(body + f'{op:02x}f7')
                    self.assertEqual((rc, d['guest']['instructions_translated']), (0, 3))
                    n, _ = check_exits(self, d, Path(t), name)
                    self.assertEqual(n, 2)
                    lits = literal_exits(d)
                    self.assertIn(hex(RIP), lits)
                    self.assertIn(hex(RIP + 9), lits)
                    code = bytes.fromhex(d['code']['hex'])
                    end = d['code']['layout']['code_region_end']
                    lit = [(r['offset'], r['size']) for r in d['code']['relocations'] if r['size']]
                    dis = native_code.disassemble(code, end, Path(t), lit)
                    self.assertEqual(vp.entry_and_branches(d, dis, sorted(dis)), [])   # P12, P13

    def test_no_block_has_a_stop_check(self):
        for name, x in list(BRANCHES.items()) + [('add', '4801d8'), ('push', '50'), ('mov [rax],rcx', '488908'), ('div', '48f7f1')]:
            with self.subTest(name):
                d, rc = run(x)
                self.assertEqual(rc, 0)
                code = bytes.fromhex(d['code']['hex'])
                self.assertEqual(d['code']['layout']['entries'][0]['body_native_offset'], 4)   # the entry is the body
                words = [int.from_bytes(code[o:o + 4], 'little') for o in range(4, d['code']['layout']['code_region_end'], 4)]
                self.assertNotIn(self.STOP, words)

    def test_p12_p13_mutations(self):
        import verify_precision as vp
        d, _ = run('4883c001' + '48ffc9' + '75f7')
        with tempfile.TemporaryDirectory() as t:
            code = bytes.fromhex(d['code']['hex'])
            end = d['code']['layout']['code_region_end']
            lit = [(r['offset'], r['size']) for r in d['code']['relocations'] if r['size']]
            dis = native_code.disassemble(code, end, Path(t), lit)
            order = sorted(dis)
            self.assertEqual(vp.entry_and_branches(d, dis, order), [])
            for what, mutate, why in (
                    ('a stop check at the entry', lambda m: m.update({4: 'bl 0x4'}), 'call, return or indirect branch'),
                    ('a bl later', lambda m: m.update({0x14: 'bl 0x4'}), 'call, return or indirect branch'),
                    ('a return', lambda m: m.update({0x14: 'ret'}), 'call, return or indirect branch'),
                    ('the old stop store', lambda m: m.update({0x14: 'str xzr, [x28, #0xec0]'}), 'emulator data'),
                    ('a frame load', lambda m: m.update({0x14: 'ldr x1, [x28, #0xb68]'}), 'emulator data'),
                    ('a stack push', lambda m: m.update({0x14: 'str x30, [sp, #-0x10]!'}), 'emulator data'),
                    ('a literal load', lambda m: m.update({0x14: 'ldr x0, 0x30'}), 'literal load'),
                    ('backward branch to the entry body', lambda m: m.update({0x28: 'b.ne 0x8'}), 'not a forward branch')):
                bad = dict(dis)
                mutate(bad)
                problems = vp.entry_and_branches(d, bad, sorted(bad))
                self.assertTrue(any(why in m for m in problems), (what, problems))


@unittest.skipUnless(os.access(FEXC, os.X_OK), f'fexc not built: {FEXC} (set $FEXC)')
class ApproxSdm(unittest.TestCase):
    """RCPPS/RCPSS/RSQRTPS/RSQRTSS and their VEX forms get the Intel SDM's fixed results (a denormal source counts as 0.0, RCP's tiny
    results are 0.0) from integer words around FEX's exact op (shim/fexc_sites.inc, FexcApproxScalar), the same with and without AFP, in
    both FP modes and under every DAZ/FTZ key. The values are tests/fp/run_approx_special.py's (also under DAZ, FTZ and every rounding
    mode); here the shape: which words go where (a source the result overwrites, a source that survives), that they are integer words
    inside the FPSR save/restore, and that only one or two of them wait for the op's result."""
    H = ['shl', 'movi', 'add', 'ushr', 'cmeq', 'ushr']                          # RCP: the source lanes whose result is 0.0 (v1)
    H_S = ['shl', 'movi', 'add', 'ushr', 'cmeq', 'movi', 'mov', 'ushr']        # (lane 0 only)
    DIES = ['movi', 'ushr', 'cmtst', 'orr', 'and']                              # a dying source's denormal lanes become zeros
    DIES_S = ['movi', 'ushr', 'cmtst', 'orr', 'movi', 'mov', 'and']
    KEPT = ['shl', 'ushr', 'cmeq', 'cmeq', 'bic', 'shl', 'mov', 'sri', 'sshr', 'bit']   # a kept source's denormal lanes: infinity
    KEPT_S = ['shl', 'ushr', 'cmeq', 'cmeq', 'bic', 'movi', 'mov', 'shl', 'mov', 'sri', 'sshr', 'bit']
    # name -> (hex, RCP, scalar, the source is the destination)
    FORMS = {
        'rcpps xmm1, xmm2': ('0f53ca', True, False, False), 'rcpps xmm0, xmm0': ('0f53c0', True, False, True),
        'rcpss xmm1, xmm2': ('f30f53ca', True, True, False), 'rcpss xmm0, xmm0': ('f30f53c0', True, True, True),
        'rsqrtps xmm1, xmm2': ('0f52ca', False, False, False), 'rsqrtps xmm0, xmm0': ('0f52c0', False, False, True),
        'rsqrtss xmm1, xmm2': ('f30f52ca', False, True, False), 'rsqrtss xmm0, xmm0': ('f30f52c0', False, True, True),
        'vrcpps xmm1, xmm2': ('c5f853ca', True, False, False), 'vrsqrtss xmm1, xmm2, xmm3': ('c5ea52cb', False, True, False),
    }

    def mnemonics(self, hexs, *extra):
        d, rc = run(hexs, RIP, *extra)
        self.assertEqual(rc, 0, (hexs, extra))
        lay = d['code']['layout']
        code = bytes.fromhex(d['code']['hex'])
        lits = [(r['offset'], r['size']) for r in d['code']['relocations'] if r['kind'] == 'guest_rip_literal']
        with tempfile.TemporaryDirectory() as t:
            dis = native_code.disassemble(code, lay['code_region_end'], Path(t), lits)
        return [re.split(r'[. ]', x.strip())[0] for o, x in sorted(dis.items()) if o >= lay['code_region_begin']]

    def expected(self, recp, scalar, dies):
        if recp:
            pre = (self.H_S + FLUSH_IN if dies else self.H_S) if scalar else ((self.DIES if dies else []) + self.H)
            post = ['bic'] + ([] if dies else self.KEPT_S if scalar else self.KEPT)
        else:
            pre = (self.DIES_S if scalar else self.DIES) if dies else []
            post = [] if dies else self.KEPT_S if scalar else self.KEPT
        op = ['fmov'] + ([] if recp else ['fsqrt']) + ['fdiv'] + (['mov'] if scalar else [])   # FEX's exact op (scalar: inserted)
        return pre, op, post

    def span_ok(self, span, recp, scalar, dies):
        pre, op, post = self.expected(recp, scalar, dies)
        if scalar and span[len(pre):len(pre) + 1] == ['mov']:   # a VEX scalar with another first source: FEX copies it first
            op = ['mov'] + op
        return span == pre + op + post

    def test_the_words_around_the_op(self):
        keys = [['--feature', 'afp=0', *k] for k in ([], ['--accurate'], ['--daz'], ['--ftz'], ['--daz', '--ftz'], ['--accurate', '--daz'])]
        for name, (h, recp, scalar, dies) in self.FORMS.items():
            pre, op, post = self.expected(recp, scalar, dies)
            for extra in [[]] + keys:
                mn = self.mnemonics(h, *extra)
                i, j = mn.index('mrs'), mn.index('msr')
                self.assertTrue(self.span_ok(mn[i + 1:j], recp, scalar, dies), (name, extra, mn[i + 1:j]))
                self.assertFalse([m for m in pre + post if m.startswith('f')], name)   # integer words: no flag, no FPCR

    def test_a_ymm_form_fixes_both_halves(self):
        mn = self.mnemonics('c5fc53ca', '--feature', 'afp=0')   # vrcpps ymm1, ymm2: AVX128 emits two 128-bit ops
        spans, at = [], 0
        while 'mrs' in mn[at:]:
            i = mn.index('mrs', at); j = mn.index('msr', i); spans.append(mn[i + 1:j]); at = j + 1
        self.assertEqual(len(spans), 2, mn)
        for sp in spans:   # (the upper half is loaded into a temporary the result reuses: the dying-source form)
            self.assertTrue(self.span_ok(sp, True, False, False) or self.span_ok(sp, True, False, True), sp)


# Gather plan (docs/restructure/gather-fast-path-plan.md): the eight AVX2 gathers at VEX.128 and VEX.256, (mnemonic, element
# bytes, index bytes, VEX.L); and their address forms (base and displacement, either or neither, an RSP or RBP base).
GATHER_FORMS = [(m, ew, iw, L) for m, ew, iw in (('vpgatherdd', 4, 4), ('vpgatherqd', 4, 8), ('vpgatherdq', 8, 4), ('vpgatherqq', 8, 8),
                                                 ('vgatherdps', 4, 4), ('vgatherqps', 4, 8), ('vgatherdpd', 8, 4), ('vgatherqpd', 8, 8))
                for L in (0, 1)]
GATHER_ADDRESSES = ['rdi + {x}*4', '{x}*8 + 0x40', '{x}*1', 'r13 + {x}*2 - 0x80', 'rsp + {x}*8 + 0x7f', 'rbp + {x}*1']
GATHER_ELEMENT = 0xC000_0002   # crates/abi code_object::GATHER_ELEMENT


def gather_asm(mn, ew, iw, L, addr='rdi + {x}*4', regs=(0, 1, 2), seg=''):
    n = (16 << L) // max(ew, iw)
    dw, xw = 'ymm' if n * ew == 32 else 'xmm', 'ymm' if n * iw == 32 else 'xmm'
    d, x, m = regs
    return f'{mn} {dw}{d}, {seg}[{addr.format(x=f"{xw}{x}")}], {dw}{m}', n


@unittest.skipUnless(os.access(FEXC, os.X_OK), f'fexc not built: {FEXC} (set $FEXC)')
class GatherInline(unittest.TestCase):
    """Gather plan 2.1-2.6: with `--bulk` every gather of 64-bit or 32-bit code with no 0x67, FS or GS is translated inside its block,
    one element load per element (FexcGatherLoad: `umov w0|x0, vM.s|d[i]; tbz w0|x0, #31|#63, +8; ldr s|d, [xA]`, the
    `ldr` a load site of the element's width into a vector register marked GATHER_ELEMENT), with no spill area; every other
    gather stays the system cut, and the #UD encodings stay #UD."""

    def words(self, d):
        code = bytes.fromhex(d['code']['hex'])
        lay = d['code']['layout']
        lits = [(r['offset'], r['size']) for r in d['code']['relocations'] if r['size']]
        with tempfile.TemporaryDirectory() as t:
            return native_code.disassemble(code, lay['code_region_end'], Path(t), lits)

    def test_every_form_inline_with_bulk(self):
        for mn, ew, iw, L in GATHER_FORMS:
            for k, addr in enumerate(GATHER_ADDRESSES):
                regs = [(0, 1, 2), (8, 15, 4), (3, 9, 14), (12, 5, 13), (7, 6, 10), (1, 2, 3)][k]
                text, n = gather_asm(mn, ew, iw, L, addr, regs)
                with self.subTest(text):
                    d, rc = run(x86_asm([text]), RIP, '--bulk')
                    self.assertEqual((rc, d['status'], d['guest']['instructions_translated'], d['guest']['end']['reason']),
                                     (0, 'ok', 1, 'end_of_input'), d.get('guest'))
                    self.assertEqual(d['code']['layout']['spill_bytes'], 0)
                    sites = d['sites']
                    self.assertEqual([(s['kind'], s['width'], s['data_class'], s['guest_offset2'], s['intent'], s['rmw'], s['imm'])
                                      for s in sites], [('load', ew, 'fpr', GATHER_ELEMENT, 'read', 'none', 0)] * n)
                    self.assertEqual({s['segment'] for s in sites}, {'ss' if addr.startswith(('rsp', 'rbp')) else 'ds'})
                    dis = self.words(d)
                    r, bit = ('x0', '0x3f') if ew == 8 else ('w0', '0x1f')
                    for s in sites:
                        o = s['native_offset']
                        self.assertRegex(dis[o - 8], rf'^mov\.{"d" if ew == 8 else "s"} {r}, v\d+\[\d\]$')
                        self.assertEqual(dis[o - 4], f'tbz {r}, #{bit}, {o + 4:#x}')
                        self.assertEqual(dis[o], f'ldr {"d" if ew == 8 else "s"}{s["data_regs"][0]}, [x{s["base_reg"]}]')
                    # Nothing else of the block reads or writes guest memory: every other access is the guest-state page's.
                    others = [o for o, w in dis.items() if (a := native_code.native_access(w)) and a[2] not in ('x28', 'sp')
                              and o not in {s['native_offset'] for s in sites}]
                    self.assertEqual(others, [], text)

    def test_a_gather_among_other_instructions(self):
        # Its element sites are its own, between the instructions around it; nothing of it is written before its last one
        # (verify_precision's P1 proves it on its corpus; here: no store to the guest-state page before the last element).
        text, n = gather_asm('vpgatherdd', 4, 4, 1)
        d, rc = run(x86_asm(['add rax, rbx', text, 'mov qword ptr [rsi], rcx']), RIP, '--bulk')
        self.assertEqual((rc, d['guest']['instructions_translated']), (0, 3))
        g = [s for s in d['sites'] if s['guest_offset2'] == GATHER_ELEMENT]
        self.assertEqual(len(g), n)
        dis = self.words(d)
        last = max(s['native_offset'] for s in g)
        start = min(s['insn_native_offset'] for s in g)
        self.assertFalse([w for o, w in dis.items() if start <= o < last and w.startswith('st')], dis)

    def test_every_form_inline_with_bulk_32bit(self):
        addrs32 = ['edi + {x}*4', '{x}*8 + 0x40', '{x}*1', 'ebp + {x}*2 - 0x80', 'esp + {x}*8 + 0x7f']
        for mn, ew, iw, L in GATHER_FORMS:
            for k, addr in enumerate(addrs32):
                regs = [(0, 1, 2), (3, 7, 4), (5, 2, 6), (1, 0, 7), (4, 6, 3)][k]
                text, n = gather_asm(mn, ew, iw, L, addr, regs)
                with self.subTest(text):
                    code = x86_asm(['.code32', text])
                    d, rc = run(code, 0x8048000, '--bitness', '32', '--bulk')
                    self.assertEqual((rc, d['status'], d['guest']['instructions_translated'], d['guest']['end']['reason']),
                                     (0, 'ok', 1, 'end_of_input'), d.get('guest'))
                    self.assertEqual(d['code']['layout']['spill_bytes'], 0)
                    sites = d['sites']
                    self.assertEqual([(s['kind'], s['width'], s['data_class'], s['guest_offset2'], s['intent'], s['rmw'], s['imm'])
                                      for s in sites], [('load', ew, 'fpr', GATHER_ELEMENT, 'read', 'none', 0)] * n)
                    self.assertEqual({s['segment'] for s in sites}, {'ss' if addr.startswith(('esp', 'ebp')) else 'ds'})
                    dis = self.words(d)
                    r, bit = ('x0', '0x3f') if ew == 8 else ('w0', '0x1f')
                    for s in sites:
                        o = s['native_offset']
                        self.assertRegex(dis[o - 8], rf'^mov\.{"d" if ew == 8 else "s"} {r}, v\d+\[\d\]$')
                        self.assertEqual(dis[o - 4], f'tbz {r}, #{bit}, {o + 4:#x}')
                        self.assertEqual(dis[o], f'ldr {"d" if ew == 8 else "s"}{s["data_regs"][0]}, [x{s["base_reg"]}]')

    def test_cut_when_the_inline_path_does_not_apply(self):
        text, _ = gather_asm('vpgatherdd', 4, 4, 1)
        x = x86_asm([text])
        cases = {'no --bulk': (x, ()), '--no-inline-gather': (x, ('--bulk', '--no-inline-gather')),
                 '--bulk --no-inline-gather order': (x, ('--no-inline-gather', '--bulk')),
                 '0x67': ('67' + x, ('--bulk',)), 'fs': ('64' + x, ('--bulk',)), 'gs': ('65' + x, ('--bulk',))}
        for name, (h, extra) in cases.items():
            with self.subTest(name):
                d, rc = run(PRE + h + PRE, RIP, *extra)
                g = d['guest']
                self.assertEqual((rc, g['instructions_translated'], g['end']['reason']), (0, 2, 'system_instruction'), (name, g['end']))
                self.assertIn('gather', g['end']['detail'], name)
                self.assertFalse([s for s in d['sites'] if s['guest_offset2'] == GATHER_ELEMENT], name)
        # The AVX gating stays a (gated) cut with --bulk; 32-bit without --bulk, with --no-inline-gather, 0x67 or FS stays cut.
        # A one-instruction block of a --bulk request is no step (review B1): inline.
        d, _ = run(x + PRE, RIP, '--bulk', '--avx-gated')
        self.assertEqual((d['guest']['instructions_translated'], d['guest']['end'].get('cut_gated', False)), (0, True), d['guest']['end'])
        d, _ = run(x + PRE, RIP, '--bulk', '--max-insts', '1')
        self.assertEqual((d['guest']['instructions_translated'], len([s for s in d['sites'] if s['guest_offset2'] == GATHER_ELEMENT])), (1, 8))
        # 32-bit inline with --bulk; cut without --bulk, with --no-inline-gather, 0x67, or FS.
        d, _ = run('01d8' + x + '01d8', 0x2000, '--bulk', '--bitness', '32')
        self.assertEqual((d['guest']['instructions_translated'], len([s for s in d['sites'] if s['guest_offset2'] == GATHER_ELEMENT])), (3, 8))
        for extra in ((), ('--bulk', '--no-inline-gather')):
            d, _ = run('01d8' + x + '01d8', 0x2000, '--bitness', '32', *extra)
            self.assertEqual((d['guest']['instructions_translated'], d['guest']['end']['reason']), (1, 'system_instruction'), extra)
        for prefix in ('67', '64'):
            d, _ = run('01d8' + prefix + x + '01d8', 0x2000, '--bulk', '--bitness', '32')
            self.assertEqual((d['guest']['instructions_translated'], d['guest']['end']['reason']), (1, 'system_instruction'), prefix)

    def test_ud_encodings_stay_ud_with_bulk(self):
        # fexc_slice1.inc's gather #UD rules come before the table: a register operand, no SIB byte, destination, index and
        # mask not all different; LOCK and a 66 before VEX are #UD too.
        for h in ('c4e27590048890', 'c4e26d900c8890', 'c4e26d90148890', 'c4e26d900090', 'c4e26d90c190'):
            with self.subTest(h):
                d, _ = run(h + PRE, RIP, '--bulk')
                e = d['guest']['end']
                self.assertEqual((d['guest']['instructions_translated'], e['reason'], e.get('cut_ud', False)), (0, 'system_instruction', True), e)
        for h in ('f0c4e26d900408', '66c4e26d900408'):
            with self.subTest(h):
                d, _ = run(PRE + h + PRE, RIP, '--bulk')
                self.assertEqual((d['guest']['instructions_translated'], d['guest']['end']['reason']), (2, 'system_instruction'))

    def test_string_mmio_records(self):
        def mmio_sites(h, *extra):
            d, rc = run(h + '90', RIP, *extra)
            self.assertEqual(rc, 0, (h, extra))
            return [s for s in d['sites'] if s['guest_offset'] == 0 and s['kind'] in ('load', 'store', 'load_pair', 'store_pair')]
        def enc(length, op, lw, rep, a32, seg):
            return length | (op << 4) | (lw << 7) | (rep << 9) | (a32 << 11) | (seg << 12) | (1 << 30)
        # 64-bit single-element & prefixed string forms across all 5 ops, widths 1/2/4/8, REP/REPE/REPNE, 0x67, FS/GS.
        for h, extra, want in [
            ('f3a5', (), enc(2, 0, 2, 1, 0, 3)),             # rep movsd
            ('67f3a5', (), enc(3, 0, 2, 1, 1, 3)),           # addr32 rep movsd
            ('6448a5', (), enc(3, 0, 3, 0, 0, 4)),           # fs movsq
            ('65f3aa', (), enc(3, 1, 0, 1, 0, 3)),           # gs rep stosb (STOS keeps DS=3)
            ('66ad', (), enc(2, 2, 1, 0, 0, 3)),             # lodsw
            ('65ac', (), enc(2, 2, 0, 0, 0, 5)),             # gs lodsb
            ('f2a6', (), enc(2, 3, 0, 2, 0, 3)),             # repne cmpsb
            ('64f348a7', (), enc(4, 3, 3, 1, 0, 4)),         # fs repe cmpsq
            ('66f2af', (), enc(3, 4, 1, 2, 0, 3)),           # repne scasw
        ]:
            sites = mmio_sites(h, *extra)
            self.assertTrue(sites and all(s.get('mmio') == want for s in sites), (h, sites))
        # Bulk REP MOVS/STOS attach the same StringCompletion to both pair and element fallback sites.
        for h, want in [('f3a4', enc(2, 0, 0, 1, 0, 3)), ('f348a5', enc(3, 0, 3, 1, 0, 3)),
                        ('f3aa', enc(2, 1, 0, 1, 0, 3)), ('f348ab', enc(3, 1, 3, 1, 0, 3))]:
            sites = mmio_sites(h, '--bulk')
            self.assertTrue(any(s['kind'] in ('load_pair', 'store_pair') for s in sites), (h, sites))
            self.assertTrue(all(s.get('mmio') == want for s in sites), (h, sites))
        # Compat-32 preserves SS/ES/CS source override (while STOS/SCAS ignore overrides and keep DS=3).
        for h, want in [('36a5', enc(2, 0, 2, 0, 0, 2)), ('26ad', enc(2, 2, 2, 0, 0, 0)),
                        ('2ea6', enc(2, 3, 0, 0, 0, 1)), ('2ea7', enc(2, 3, 2, 0, 0, 1)),
                        ('36ab', enc(2, 1, 2, 0, 0, 3))]:
            sites = mmio_sites(h, '--bitness', '32')
            self.assertTrue(sites and all(s.get('mmio') == want for s in sites), (h, sites))
        # Negative filters: F2+F3, F2 on non-compare strings, LOCK, and 0x67 in 32-bit mode emit no string completion.
        for h, extra in [('f2f3a5', ()), ('f2a5', ()), ('f2ab', ()), ('f2ad', ()), ('f0a5', ()), ('67a5', ('--bitness', '32'))]:
            d, _ = run(h + '90', RIP, *extra)
            sites = [s for s in d.get('sites', []) if s['guest_offset'] == 0 and s['kind'] in ('load', 'store', 'load_pair', 'store_pair')]
            self.assertTrue(all((s.get('mmio') or 0) >> 30 != 1 for s in sites), (h, extra, sites))

    def test_cpl0_multi_sti_cut(self):
        # Multiple STIs / VERWs in one basic block (including encrypted PatchGuard stubs decoding as 0xfb every 8 bytes)
        # must cut before the second self-exit so literal exits stay <= MAX_LINK_POINTS (4).
        for h, want_insns in [
            ('fb90fb90fb90fb90fb9090', 2),             # cuts before the second STI (sti; nop)
            ('48315108fba68589113f9965fba68590', 4),   # xor [rcx+8], rdx; sti; cmpsb; test ...; cuts before second sti
            ('900f0028fb90', 2),                       # nop; verw [rax]; sti; nop -> cuts before sti
            ('fb900f002890', 2),                       # sti; nop; verw [rax]; nop -> cuts before verw
            ('900f00280f002890', 2),                   # nop; verw [rax]; verw [rax]; nop -> cuts before second verw
            ('750290907502909075029090fb9090', None),  # 3 conditional branches + STI under --ext-conds 4
        ]:
            d, rc = run(h, RIP, '--cpl0', '--ext-conds', '4')
            self.assertEqual(rc, 0, (h, d))
            code = bytes.fromhex(d['code']['hex'])[:d['code']['layout']['code_region_end']]
            svc_link = sum(int.from_bytes(code[i:i + 4], 'little') == 0xd4000021 for i in range(0, len(code), 4))
            self.assertLessEqual(svc_link, 4, (h, svc_link, d['guest']))
            if want_insns is not None:
                self.assertEqual(d['guest']['instructions_translated'], want_insns, (h, d['guest']))




    def test_all_ones_gather_peephole(self):
        # vpcmpeqd ymm2, ymm2, ymm2; vpgatherdd ymm0, [rdi + ymm1*4], ymm2; ret
        d, rc = run("c5ed76d2c4e26d90048fc3", RIP, "--bulk", "--push-run")
        self.assertEqual(rc, 0)
        elems = [s for s in d["sites"] if s.get("guest_offset2") == GATHER_ELEMENT]
        self.assertEqual(len(elems), 8)
        dis = self.words(d)
        # No umov/tbz/bsl for the all-ones mask!
        self.assertEqual(sum(1 for t in dis.values() if t.startswith("tbz")), 0, dis)
        self.assertEqual(sum(1 for t in dis.values() if t.startswith("bsl")), 0, dis)


MASKMOV_ELEMENT = 0xC000_0003


class Slice1InlineMaskmov(unittest.TestCase):
    """Inline VMASKMOVPS/PD (2C..2F) and VPMASKMOVD/Q (8C/8E) under --bulk."""

    def words(self, d):
        with tempfile.TemporaryDirectory() as t:
            return native_code.disassemble(bytes.fromhex(d['code']['hex']), d['code']['layout']['code_region_end'],
                                           Path(t), [(r['offset'], r['size']) for r in d['code']['relocations'] if r['size']])

    def test_all_forms_inline_64_and_32(self):
        forms = [
            ('vmaskmovps', 4, False), ('vmaskmovpd', 8, False),
            ('vmaskmovps', 4, True), ('vmaskmovpd', 8, True),
            ('vpmaskmovd', 4, False), ('vpmaskmovq', 8, False),
            ('vpmaskmovd', 4, True), ('vpmaskmovq', 8, True),
        ]
        for bits32 in (False, True):
            extra = ('--bitness', '32', '--bulk') if bits32 else ('--bulk',)
            rip = 0x8048000 if bits32 else RIP
            mem = '[edi]' if bits32 else '[rdi]'
            for mn, ew, store in forms:
                for L, reg in ((0, 'xmm'), (1, 'ymm')):
                    n = (16 << L) // ew
                    text = f'{mn} {mem}, {reg}1, {reg}0' if store else f'{mn} {reg}0, {reg}1, {mem}'
                    with self.subTest((bits32, mn, L, store)):
                        code = x86_asm((['.code32'] if bits32 else []) + [text])
                        d, rc = run(code, rip, *extra)
                        self.assertEqual((rc, d['status'], d['guest']['instructions_translated']), (0, 'ok', 1), d.get('guest'))
                        elems = [s for s in d['sites'] if s['guest_offset2'] == MASKMOV_ELEMENT]
                        stubs = [s for s in d['sites'] if s['kind'] == 'maskmov']
                        self.assertEqual(len(elems), n)
                        self.assertEqual(len(stubs), 1 if store else 0)
                        want_kind = 'store' if store else 'load'
                        self.assertEqual([(s['kind'], s['width'], s['data_class'], s['imm']) for s in elems],
                                         [(want_kind, ew, 'fpr', i * ew) for i in range(n)])
                        if store:
                            dis = self.words(d)
                            self.assertEqual(dis[stubs[0]['native_offset']], 'brk #0x11')

    def test_cuts_and_ud_preserved(self):
        ld = x86_asm(['vmaskmovps ymm0, ymm1, [rdi]'])
        st = x86_asm(['vmaskmovps [rdi], ymm1, ymm0'])
        for name, h, extra in [
            ('load no --bulk', ld, ()),
            ('store no --bulk', st, ()),
            ('load --no-inline-maskmov', ld, ('--bulk', '--no-inline-maskmov')),
            ('store --no-inline-maskmov', st, ('--bulk', '--no-inline-maskmov')),
            ('0x67', '67' + st, ('--bulk',)),
            ('fs', '64' + st, ('--bulk',)),
            ('gs', '65' + st, ('--bulk',)),
            ('maskmovdqu', x86_asm(['maskmovdqu xmm0, xmm1']), ('--bulk',)),
            ('vmaskmovdqu', x86_asm(['vmaskmovdqu xmm0, xmm1']), ('--bulk',)),
            ('maskmovq', x86_asm(['maskmovq mm0, mm1']), ('--bulk',)),
        ]:
            with self.subTest(name):
                d, rc = run(PRE + h + PRE, RIP, *extra)
                g = d['guest']
                self.assertEqual((rc, g['instructions_translated'], g['end']['reason']), (0, 2, 'system_instruction'), (name, g['end']))
                self.assertFalse([s for s in d['sites'] if s['guest_offset2'] == MASKMOV_ELEMENT], name)
        # AVX gating and 32-bit null DS stay cut.
        d, _ = run(st + PRE, RIP, '--bulk', '--avx-gated')
        self.assertEqual((d['guest']['instructions_translated'], d['guest']['end'].get('cut_gated', False)), (0, True))
        # In 64-bit mode DS (0x3e) is ignored (inline); in 32-bit mode it sets FLAG_SEGMENTS (cut).
        d, rc = run(PRE + '3e' + st + PRE, RIP, '--bulk')
        self.assertEqual((rc, d['guest']['instructions_translated']), (0, 5))
        d, rc = run('01d83e' + st + '01d8', 0x2000, '--bitness', '32', '--bulk')
        self.assertEqual((rc, d['guest']['instructions_translated'], d['guest']['end']['reason']), (0, 1, 'system_instruction'))
        d, _ = run(st + '01d8', 0x2000, '--bitness', '32', '--bulk', '--ds-null')
        self.assertEqual((d['guest']['instructions_translated'], d['guest']['end']['reason'], d['guest']['end'].get('cut_gated', False)),
                         (0, 'system_instruction', False), d['guest']['end'])
        self.assertIn('masked move', d['guest']['end']['detail'])
        # #UD encodings: W=1 on 2C..2F, mod=3 register operand, LOCK/66 before VEX.
        for h in ('c4e2f12c07', 'c4e2f52e07', 'c4e2712cc0', 'c4e2758ec0'):
            d, _ = run(h + PRE, RIP, '--bulk')
            e = d['guest']['end']
            self.assertEqual((d['guest']['instructions_translated'], e['reason'], e.get('cut_ud', False)), (0, 'system_instruction', True), (h, e))


class Slice1AvxOpt(unittest.TestCase):
    """Regression and invariant checks for deferred avx_high, AVXHIGHMAP, fused vpmovmskb, and paired VSIB gather."""

    @staticmethod
    def _has_ymm0_hi_store_before(d, limit_off):
        """True if code[0..limit_off) stores to [x28, #0xc0] (avx_high[0], via str q*, stp q*, or stp x*)."""
        raw = bytes.fromhex(d['code']['hex'])
        for off in range(0, min(limit_off, len(raw) - 3), 4):
            w = int.from_bytes(raw[off:off + 4], 'little')
            # str qRt, [x28, #0xc0] (imm12=0x0c)
            if (w & 0xffc0_03e0) == 0x3d80_0380 and ((w >> 10) & 0xfff) == 0x0c:
                return True
            # stp qRt, qRt2, [x28, #0xc0] (imm7=0x0c)
            if (w & 0xffc0_03e0) == 0xad00_0380 and ((w >> 15) & 0x7f) == 0x0c:
                return True
            # stp xRt, xRt2, [x28, #0xc0] (imm7=0x18)
            if (w & 0xffc0_03e0) == 0xa900_0380 and ((w >> 15) & 0x7f) == 0x18:
                return True
        return False

    def test_dirty_avx_high_never_missing_map_on_sites(self):
        """Systematic C2 invariant: prepend `vpcmpeqd ymm0, ymm0, ymm0` before every matrix opcode + C2 regressions
        (PUSHFQ, MOV moffs, FWAIT --x87-unmasked, MOV CR8 --cpl0) and verify every instruction with a site either
        flushed avx_high[0] to [x28, #0xc0] beforehand OR emitted an AVXHIGHMAP naming ymm0.hi."""
        dirty_ymm0 = 'c5fd76c0'  # vpcmpeqd ymm0, ymm0, ymm0 (4 bytes, dirties ymm0.hi in host V-reg)
        extra_cases = [
            ('pushfq', '9c', []),
            ('mov_al_moffs', 'a00010000000000000', []),
            ('mov_rax_moffs', '48a10010000000000000', []),
            ('mov_moffs_al', 'a20010000000000000', []),
            ('mov_moffs_rax', '48a30010000000000000', []),
            ('fwait_unmasked', '9b', ['--x87-unmasked', '1']),
            ('mov_cr8_rax', '440f22c0', ['--cpl0']),
        ]
        # Check all explicit C2 regressions via run() first.
        for name, h, extra in extra_cases:
            with self.subTest(name):
                d, rc = run(dirty_ymm0 + h + '90', RIP, *extra)
                self.assertEqual((rc, d['status']), (0, 'ok'), (name, d))
                sites_at_4 = [s for s in d['sites'] if s['guest_offset'] == 4]
                self.assertTrue(sites_at_4, f'{name}: expected at least one site on second insn')
                insn_start = min(s['insn_native_offset'] for s in sites_at_4)
                flushed = self._has_ymm0_hi_store_before(d, insn_start)
                mapped = any(m['insn_native_offset'] == insn_start and m['regs'][0] != 255
                             for m in d.get('avx_high_maps', []))
                self.assertTrue(flushed or mapped,
                                f'{name}: dirty ymm0.hi neither flushed before +{insn_start} nor mapped by AVXHIGHMAP')

        # Sweep every single-instruction opcode in memory_forms.matrix() with dirty ymm0.hi.
        import verify_precision
        verify_precision.FEXC = FEXC
        bad = []
        for name, h in memory_forms.matrix().items():
            d = fexc_compile.compile_(FEXC, dirty_ymm0 + h + '90', '0x102000', ())
            if d.get('status') != 'ok':
                continue
            sites_at_4 = [s for s in d['sites'] if s['guest_offset'] == 4]
            if not sites_at_4:
                continue
            insn_start = min(s['insn_native_offset'] for s in sites_at_4)
            flushed = self._has_ymm0_hi_store_before(d, insn_start)
            mapped = any(m['insn_native_offset'] == insn_start and m['regs'][0] != 255
                         for m in d.get('avx_high_maps', []))
            if not (flushed or mapped):
                bad.append(f'{name} ({h}): neither flushed before +{insn_start} nor mapped')
        self.assertEqual(bad, [], f'unmapped dirty avx_high on faulting/stubbed instructions: {bad[:10]}')

    def test_integer_vex_no_fp_args_read_pollution(self):
        """Pure integer VEX blocks must not read simd_unmasked or accurate (cache-key pollution)."""
        code = x86_asm(['vpaddd ymm0, ymm1, ymm2', 'vpaddd ymm0, ymm0, ymm3', 'vpxor ymm1, ymm0, ymm2'])
        d, rc = run(code, RIP)
        self.assertEqual((rc, d['status']), (0, 'ok'), d)
        self.assertNotIn('simd_unmasked', d.get('args_read', []), d)
        self.assertNotIn('accurate', d.get('args_read', []), d)
        self.assertNotIn('x87_unmasked', d.get('args_read', []), d)

    def test_fused_vpmovmskb_and_paired_vsib_gather(self):
        """Fused 256-bit vpmovmskb uses a single 3-step addp tree; 64-bit paired VSIB gather uses sxtw, 32-bit does not."""
        code_msk = x86_asm(['vpcmpeqb ymm0, ymm1, ymm2', 'vpmovmskb eax, ymm0'])
        d_m, rc_m = run(code_msk, RIP)
        self.assertEqual((rc_m, d_m['status']), (0, 'ok'), d_m)
        end_m = d_m['code']['layout']['code_region_end']
        raw_m = bytes.fromhex(d_m['code']['hex'])[:end_m]
        words_m = [int.from_bytes(raw_m[i:i + 4], 'little') for i in range(0, len(raw_m), 4)]
        # Fused 256-bit vpmovmskb emits 3 `addp` words and 1 32-bit vector-to-GPR extract (`fmov wD, sN` or `umov wD, vN.s[0]`).
        addps = [w for w in words_m if (w & 0xbf20fc00) == 0x0e20bc00]
        extracts = [w for w in words_m if (w & 0xfffffc00) in (0x1e260000, 0x0e043c00)]
        self.assertEqual(len(addps), 3, f'expected 3 addp words in fused 256-bit vpmovmskb, got {len(addps)}')
        self.assertEqual(len(extracts), 1, f'expected 1 32-bit extract in fused 256-bit vpmovmskb, got {len(extracts)}')

        # 64-bit vpgatherdd ymm0, [rdi+ymm1*4], ymm2 emits FexcAddSxtw (`add xD, xN, wM, sxtw #2`); 32-bit mode does not.
        g64 = x86_asm(['vpcmpeqd ymm2, ymm2, ymm2', 'vpgatherdd ymm0, [rdi + ymm1*4], ymm2'])
        d64, rc64 = run(g64, RIP, '--bulk')
        self.assertEqual((rc64, d64['status']), (0, 'ok'), d64)
        elems64 = [s for s in d64['sites'] if s['guest_offset2'] == 0xC0000002]
        self.assertEqual(len(elems64), 8)
        end64 = d64['code']['layout']['code_region_end']
        raw64 = bytes.fromhex(d64['code']['hex'])[:end64]
        words64 = [int.from_bytes(raw64[i:i + 4], 'little') for i in range(0, len(raw64), 4)]
        # Paired VSIB: 4 even lanes use `add xD, xN, wM, sxtw #2` (4 odd lanes use `asr #30` from the same 64-bit pair).
        sxtw64 = [w for w in words64 if (w & 0xffe0fc00) == 0x8b20c800]
        self.assertEqual(len(sxtw64), 4, f'expected 4 FexcAddSxtw words (even lanes) in 64-bit vpgatherdd ymm, got {len(sxtw64)}')

        g32 = x86_asm(['.code32', 'vpcmpeqd ymm2, ymm2, ymm2', 'vpgatherdd ymm0, [edi + ymm1*4], ymm2'])
        d32, rc32 = run(g32, 0x2000, '--bitness', '32', '--bulk')
        self.assertEqual((rc32, d32['status']), (0, 'ok'), d32)
        elems32 = [s for s in d32['sites'] if s['guest_offset2'] == 0xC0000002]
        self.assertEqual(len(elems32), 8)
        end32 = d32['code']['layout']['code_region_end']
        raw32 = bytes.fromhex(d32['code']['hex'])[:end32]
        words32 = [int.from_bytes(raw32[i:i + 4], 'little') for i in range(0, len(raw32), 4)]
        sxtw32 = [w for w in words32 if (w & 0xffe0fc00) == 0x8b20c800]
        self.assertEqual(len(sxtw32), 0, f'32-bit mode must not emit FexcAddSxtw, got {len(sxtw32)}')

    def test_dead_high_avx_fp_op_preserves_fpsr(self):
        """Overwriting a 256-bit AVX FP destination before its deferred avx_high is read or flushed must
        still emit both 128-bit halves of the FP op so sticky FPSR/MXCSR flags are not lost by DCE."""
        # vdivpd ymm0, ymm1, ymm2 followed immediately by vzeroall (overwrites ymm0.hi before flush).
        code = x86_asm(['vdivpd ymm0, ymm1, ymm2', 'vzeroall'])
        d, rc = run(code, RIP)
        self.assertEqual((rc, d['status']), (0, 'ok'), d)
        end = d['code']['layout']['code_region_end']
        raw = bytes.fromhex(d['code']['hex'])[:end]
        words = [int.from_bytes(raw[i:i + 4], 'little') for i in range(0, len(raw), 4)]
        # AArch64 `fdiv vD.2d, vN.2d, vM.2d`: 0x6e60fc00 mask 0xffe0fc00
        fdivs = [w for w in words if (w & 0xffe0fc00) == 0x6e60fc00]
        self.assertEqual(len(fdivs), 2, f'expected 2 fdiv.2d words (low + dead high half), got {len(fdivs)}')

    def test_avx_high_zero_elision_ext_conds_and_vzeroupper(self):
        """Cross-block AVXHighZeroInMem elides redundant `stp xzr, xzr` across --ext-conds branches,
        skips already-zeroed VZEROUPPER stores, and re-emits when a 256-bit write dirties a register."""
        def count_avx_zero_stps(d):
            end = d['code']['layout']['code_region_end']
            raw = bytes.fromhex(d['code']['hex'])[:end]
            words = [int.from_bytes(raw[i:i + 4], 'little') for i in range(4, len(raw), 4)]
            # `stp xzr, xzr, [x28, #imm]` where imm in [0xc0, 0x1b0] (imm7 = imm/8 in 0x18..=0x36).
            stp_xzr = [w for w in words if (w & 0xffc07fff) == 0xa9007f9f and 0x18 <= ((w >> 15) & 0x7f) <= 0x36]
            # `stp q0, q0, [x28, #imm]` from ContextClear (VZEROUPPER).
            stp_q = [w for w in words if (w & 0xffc003e0) == 0xad000380 and 0x0c <= ((w >> 15) & 0x7f) <= 0x1a]
            return len(stp_xzr), len(stp_q)

        # 1. --ext-conds 4 chain writing xmm8 in 3 consecutive blocks: only block 0 emits `stp xzr, xzr, [x28, #320]`.
        chain = x86_asm([
            'vaddsd xmm8, xmm8, xmm0',
            'test rdi, rdi',
            'je Lout',
            'vmulsd xmm8, xmm8, xmm1',
            'test rsi, rsi',
            'je Lout',
            'vsubsd xmm8, xmm8, xmm2',
            'ret',
            '.space 64, 0x90',
            'Lout: ret',
        ])
        d1, rc1 = run(chain, RIP, '--ext-conds', '4')
        self.assertEqual((rc1, d1['status']), (0, 'ok'), d1)
        stp1, _ = count_avx_zero_stps(d1)
        self.assertEqual(stp1, 1, f'expected 1 stp xzr across 3-block ext-conds chain, got {stp1}')

        # 2. VZEROUPPER -> 128-bit VEX -> VZEROUPPER: second VZEROUPPER and 128-bit zero store are both elided.
        vzu = x86_asm(['vzeroupper', 'vaddsd xmm8, xmm8, xmm0', 'vzeroupper', 'ret'])
        d2, rc2 = run(vzu, RIP, '--ext-conds', '4')
        self.assertEqual((rc2, d2['status']), (0, 'ok'), d2)
        stp2, stpq2 = count_avx_zero_stps(d2)
        self.assertEqual((stp2, stpq2), (0, 8), f'expected 0 stp xzr and 8 stp q (one ContextClear), got {(stp2, stpq2)}')

        # 3. VZEROUPPER -> 256-bit write to ymm0 -> branch -> VZEROUPPER: second VZEROUPPER emits 1 stp xzr (not 8 stp q).
        vzu_dirty = x86_asm([
            'vzeroupper',
            'vpaddd ymm0, ymm1, ymm2',
            'test rdi, rdi',
            'je Lout',
            'vzeroupper',
            'ret',
            '.space 64, 0x90',
            'Lout: ret',
        ])
        d3, rc3 = run(vzu_dirty, RIP, '--ext-conds', '4')
        self.assertEqual((rc3, d3['status']), (0, 'ok'), d3)
        stp3, stpq3 = count_avx_zero_stps(d3)
        self.assertEqual((stp3, stpq3), (1, 8), f'expected 1 stp xzr (ymm0 only) + 8 stp q (first vzeroupper), got {(stp3, stpq3)}')

        # 4. 256-bit write to ymm8 between two 128-bit writes across blocks invalidates zero-mask: 2nd 128-bit write re-emits stp xzr.
        inval = x86_asm([
            'vaddsd xmm8, xmm8, xmm0',
            'test rdi, rdi',
            'je Lout',
            'vpaddd ymm8, ymm1, ymm2',
            'test rsi, rsi',
            'je Lout',
            'vsubsd xmm8, xmm8, xmm2',
            'ret',
            '.space 64, 0x90',
            'Lout: ret',
        ])
        d4, rc4 = run(inval, RIP, '--ext-conds', '4')
        self.assertEqual((rc4, d4['status']), (0, 'ok'), d4)
        stp4, _ = count_avx_zero_stps(d4)
        self.assertEqual(stp4, 2, f'256-bit write must invalidate zero-mask so block 2 re-emits stp xzr, got {stp4}')

    def test_pe_set_round_quiet_and_ldmxcsr_codegen(self):
        """--pe-set removes FPCR switches on explicit-mode ROUND*, emits fast/slow screen on RCP*/RSQRT*,
        and makes inline LDMXCSR trap on clearing bit 5 (PE) without polluting unrelated blocks."""
        def words_of(code, *extra):
            d, rc = run(code, RIP, *extra)
            self.assertEqual((rc, d['status']), (0, 'ok'), d)
            end = d['code']['layout']['code_region_end']
            raw = bytes.fromhex(d['code']['hex'])[:end]
            return [int.from_bytes(raw[i:i + 4], 'little') for i in range(0, len(raw), 4)]

        # 1. Explicit-mode VROUNDPS/VROUNDSS with PE unsuppressed: without --pe-set, emits `frintx` into v1
        #    (no FPCR switches); with --pe-set, drops the redundant `frintx` too.
        is_frintx = lambda w: (w & 0xbfbffc00) == 0x2e219800 or (w & 0xffbffc00) == 0x1e274000
        for insn in ('vroundps xmm1, xmm0, 1', 'vroundss xmm1, xmm2, xmm0, 2', 'roundpd xmm1, xmm0, 3'):
            code = x86_asm([insn])
            w_off = words_of(code)
            w_on = words_of(code, '--pe-set')
            self.assertTrue(any(is_frintx(w) for w in w_off), insn)
            self.assertFalse(any(is_frintx(w) for w in w_on), insn)
            self.assertFalse(any((w & 0xffffffe0) == 0xd51b4400 for w in w_on), insn)
            self.assertFalse(any((w & 0xffffffe0) == 0xd53b4400 for w in w_on), insn)

        # 2. VRCPPS/VRSQRTPS/VRCPSS/VRSQRTSS: --pe-set emits a tbz fast-path screen before mrs FPSR.
        for insn in ('vrcpps xmm1, xmm0', 'vrsqrtps xmm1, xmm0', 'vrcpss xmm1, xmm2, xmm0', 'vrsqrtss xmm1, xmm2, xmm0'):
            code = x86_asm([insn])
            w_off = words_of(code)
            w_on = words_of(code, '--pe-set')
            mrs_off = next(i for i, w in enumerate(w_off) if (w & 0xffffffe0) == 0xd53b4420)
            mrs_on = next(i for i, w in enumerate(w_on) if (w & 0xffffffe0) == 0xd53b4420)
            self.assertGreater(mrs_on, mrs_off, f'{insn}: expected fast path before mrs FPSR')
            # Fast path before mrs FPSR must contain tbz x0, #63 and an unconditional b over the slow path.
            self.assertTrue(any((w & 0xfff8001f) == 0xb6f80000 for w in w_on[:mrs_on]), insn)
            self.assertTrue(any((w & 0xfc000000) == 0x14000000 for w in w_on[:mrs_on]), insn)

        # 3. Inline LDMXCSR: mask changes from ~0x3f (0x121a6400) to ~0x1f (0x121b6800) under --pe-set.
        code_ld = x86_asm(['ldmxcsr dword ptr [rdi]'])
        w_ld_off = words_of(code_ld)
        w_ld_on = words_of(code_ld, '--pe-set')
        self.assertIn(0x121a6400, w_ld_off)
        self.assertIn(0x121b6800, w_ld_on)

        # 4. Unrelated integer/FP blocks produce byte-identical code with and without --pe-set.
        for insn in ('add rax, rbx', 'vaddps xmm1, xmm2, xmm3'):
            code = x86_asm([insn])
            self.assertEqual(words_of(code), words_of(code, '--pe-set'), insn)

        # 5. FEAT_RPRES: emits fast-path frecpe/frsqrte even without --pe-set, and afp=0 forces rpres off.
        with tempfile.TemporaryDirectory() as td:
            tdp = Path(td)
            for insn, want_op in [
                ('vrcpps xmm1, xmm0', 'frecpe'),
                ('vrsqrtps xmm1, xmm0', 'frsqrte'),
                ('vrcpss xmm1, xmm2, xmm0', 'frecpe'),
                ('vrsqrtss xmm1, xmm2, xmm0', 'frsqrte'),
            ]:
                code = x86_asm([insn])
                d, rc = run(code, RIP, '--feature', 'rpres=1')
                self.assertEqual((rc, d['status']), (0, 'ok'), d)
                dis = native_code.disassemble(bytes.fromhex(d['code']['hex']), d['code']['layout']['code_region_end'], tdp)
                mnems = [t.split()[0].split('.')[0] for t in dis.values()]
                self.assertIn(want_op, mnems, (insn, dis))
                # Fast path before mrs FPSR exists even without --pe-set.
                w_rpres = words_of(code, '--feature', 'rpres=1')
                mrs_i = next(i for i, w in enumerate(w_rpres) if (w & 0xffffffe0) == 0xd53b4420)
                self.assertTrue(any((w & 0xfff8001f) == 0xb6f80000 for w in w_rpres[:mrs_i]), insn)
                # Packed forms include the zero-lane patch (orr v0.4s, #0x40, lsl #24 = 0x4f027400) before mrs FPSR.
                if 'ps ' in insn:
                    self.assertIn(0x4f027400, w_rpres[:mrs_i], insn)
                # Belt-and-suspenders: afp=0 forces rpres off (no frecpe/frsqrte).
                d0, rc0 = run(code, RIP, '--feature', 'afp=0', '--feature', 'rpres=1')
                self.assertEqual((rc0, d0['status']), (0, 'ok'), d0)
                dis0 = native_code.disassemble(bytes.fromhex(d0['code']['hex']), d0['code']['layout']['code_region_end'], tdp)
                self.assertNotIn(want_op, [t.split()[0].split('.')[0] for t in dis0.values()], (insn, dis0))

    def test_aligned_mov128_direct_q_and_dedup(self):
        """16-byte aligned MOVAPS/MOVAPD/MOVDQA and VEX.128 VMOVAPS/VMOVAPD/VMOVDQA emit direct ldr/str q
        (zero GPR ldp/stp + fmov domain crossings), preserve #GP(0) alignment checks, and skip duplicate
        16-byte alignment checks off the same proven-aligned base."""
        import verify_precision as vp
        with tempfile.TemporaryDirectory() as td:
            tdp = Path(td)
            # 1. Direct ldr/str q (width=16, data_class='fpr'), zero ldp/stp/fmov, #GP(0) align stub preserved.
            for name, asm_lines in [
                ('movaps', ['movaps xmm0, [rdi]', 'movaps [rsi], xmm0', 'ret']),
                ('movapd', ['movapd xmm0, [rdi]', 'movapd [rsi], xmm0', 'ret']),
                ('movdqa', ['movdqa xmm0, [rdi]', 'movdqa [rsi], xmm0', 'ret']),
                ('vmovaps128', ['vmovaps xmm0, [rdi]', 'vmovaps [rsi], xmm0', 'ret']),
                ('vmovapd128', ['vmovapd xmm0, [rdi]', 'vmovapd [rsi], xmm0', 'ret']),
                ('vmovdqa128', ['vmovdqa xmm0, [rdi]', 'vmovdqa [rsi], xmm0', 'ret']),
            ]:
                with self.subTest(name):
                    d, rc = run(x86_asm(asm_lines), RIP, '--push-run')
                    self.assertEqual((rc, d['status']), (0, 'ok'), d)
                    self.assertEqual(vp.verify(d, tdp)[0], [], name)
                    mem_sites = [s for s in d['sites'] if s['kind'] in ('load', 'store', 'load_pair', 'store_pair') and s['width'] == 16]
                    self.assertEqual([(s['kind'], s['data_class']) for s in mem_sites], [('load', 'fpr'), ('store', 'fpr')], (name, mem_sites))
                    self.assertEqual([s['kind'] for s in d['sites']].count('align'), 2, name)
                    self.assertEqual([s['kind'] for s in d['sites']].count('split'), 0, name)
                    dis = native_code.disassemble(bytes.fromhex(d['code']['hex']), d['code']['layout']['code_region_end'], tdp)
                    mnems = [t.split()[0] for t in dis.values()]
                    self.assertNotIn('ldp', mnems, dis)
                    self.assertNotIn('stp', [t for t in dis.values() if '[x10' in t or '[x11' in t], dis)
                    self.assertNotIn('fmov', mnems, dis)

            # 2. Consecutive 16-byte aligned accesses off the same base skip duplicate ALIGN checks (and SPLIT checks).
            for name, asm_lines, want_align in [
                ('4x rbp -96,-80,-64,-48', ['movaps xmm0, [rbp-96]', 'movaps xmm1, [rbp-80]', 'movaps xmm2, [rbp-64]', 'movaps [rbp-48], xmm0', 'ret'], 1),
                ('rbp aligned + add 16', ['movaps xmm0, [rbp]', 'add rbp, 16', 'movaps [rbp], xmm0', 'ret'], 1),
                ('rbp aligned then misaligned -92', ['movaps xmm0, [rbp-96]', 'movaps xmm1, [rbp-92]', 'ret'], 2),
                ('rbp aligned + add 8 breaks 16B align', ['movaps xmm0, [rbp]', 'add rbp, 8', 'movaps xmm1, [rbp]', 'ret'], 2),
                ('4x ymm 32B aligned dedup', ['vmovaps ymm0, [rbp+64]', 'vmovaps ymm1, [rbp+96]', 'vmovaps ymm2, [rbp+128]', 'vmovaps [rbp+160], ymm0', 'ret'], 1),
                ('ymm 32B aligned + add 32', ['vmovaps ymm0, [rbp]', 'add rbp, 32', 'vmovaps [rbp], ymm0', 'ret'], 1),
                ('ymm 32B aligned + add 16 breaks 32B align', ['vmovaps ymm0, [rbp]', 'add rbp, 16', 'vmovaps ymm1, [rbp]', 'ret'], 2),
                ('16B align does not prove 32B align', ['movaps xmm0, [rbp]', 'vmovaps ymm1, [rbp+32]', 'ret'], 2),
            ]:
                with self.subTest(name):
                    d, rc = run(x86_asm(asm_lines), RIP, '--push-run')
                    self.assertEqual((rc, d['status']), (0, 'ok'), d)
                    self.assertEqual(vp.verify(d, tdp)[0], [], name)
                    kinds = [s['kind'] for s in d['sites']]
                    self.assertEqual(kinds.count('align'), want_align, (name, kinds))
                    self.assertEqual(kinds.count('split'), 0, (name, kinds))

            # 3. Native execution: aligned movaps transfers exact 128-bit values; misaligned movaps branches to brk #4.
            #    (Use rdi = x11 because exec_words.c uses x9 as its branch trampoline register.)
            d, rc = run(x86_asm(['movaps xmm0, [rdi-96]', 'movaps [rdi-48], xmm0', 'jmp .Lend', '.Lend:']), RIP, '--push-run')
            self.assertEqual((rc, d['status']), (0, 'ok'), d)
            end = d['code']['layout']['code_region_end']
            raw = bytes.fromhex(d['code']['hex'])[:end]
            base_words = [int.from_bytes(raw[i:i + 4], 'little') for i in range(4, end, 4)]
            # Patch svc #1 -> b ok_idx, brk #4 -> b fault_idx.
            def run_movaps(rdi_off):
                w = list(base_words)
                ok_idx = len(w)
                fault_idx = ok_idx + 1
                end_idx = fault_idx + 2
                w.append(0x14000000 | (end_idx - ok_idx))         # b end
                w.append(0xd2800896)                              # movz x22, #0x44
                w.append(0x14000000 | (end_idx - fault_idx - 1))  # b end
                for i, word in enumerate(w[:ok_idx]):
                    if word == 0xd4000021:                        # svc #1 -> b ok_idx
                        w[i] = 0x14000000 | (ok_idx - i)
                    elif word == 0xd4200080:                      # brk #4 -> b fault_idx
                        w[i] = 0x14000000 | (fault_idx - i)
                buf = bytearray(8192)
                payload = bytes.fromhex('0123456789abcdef1032547698badcfe')
                buf[rdi_off - 96:rdi_off - 80] = payload
                x_out, v_out, buf_out = native_run(w, ptrs=[(11, rdi_off)], buf=bytes(buf))
                return x_out[22], v_out[16], buf_out[rdi_off - 48:rdi_off - 32], payload

            fault_flag, xmm0_val, stored, payload = run_movaps(4096)  # aligned (4096 % 16 == 0)
            self.assertEqual(fault_flag, 0)
            self.assertEqual(xmm0_val, int.from_bytes(payload, 'little'))
            self.assertEqual(stored, payload)
            fault_flag_bad, _, _, _ = run_movaps(4100)                # misaligned (4100 % 16 == 4) -> #GP(0)
            self.assertEqual(fault_flag_bad, 0x44)

    def test_comiss_flag_sinking_and_branch_folding(self):
        """COMISS/UCOMISS/COMISD/UCOMISD + ja/jbe/jb/jae eliminate PF/AF/AXFLAG on the hot path
        (both via FoldBranch in regions and one-sided sinking to cold exits), while preserving exact
        branch direction and architectural RFLAGS for GT, EQ, LT, and NaN (and keeping AXFLAG for jle)."""
        import verify_precision as vp
        with tempfile.TemporaryDirectory() as td:
            tdp = Path(td)
            # 1. Code-shape check: hot path has fcmpe/fcmp + b.{gt,le,lt,ge} with ZERO cset/mov w27/axflag before branch;
            #    taken exit restores cset x26, vc; mov w27, #0; axflag before svc #1.
            for insn, jcc, want_b in [
                ('comiss xmm0, xmm1', 'ja', 'b.gt'),
                ('comiss xmm0, xmm1', 'jbe', 'b.le'),
                ('comiss xmm0, xmm1', 'jb', 'b.lt'),
                ('comiss xmm0, xmm1', 'jae', 'b.ge'),
                ('ucomiss xmm0, xmm1', 'ja', 'b.gt'),
                ('ucomiss xmm0, xmm1', 'jbe', 'b.le'),
                ('ucomisd xmm0, xmm1', 'jb', 'b.lt'),
                ('comisd xmm0, xmm1', 'jae', 'b.ge'),
            ]:
                with self.subTest((insn, jcc)):
                    asm = [insn, f'{jcc} .Ltaken', 'add eax, 1', 'jmp .Lfall', '.Ltaken:', '.Lfall:']
                    d, rc = run(x86_asm(asm), RIP, '--ext-conds', '4', '--narrow-cmp', '--push-run')
                    self.assertEqual((rc, d['status']), (0, 'ok'), d)
                    self.assertEqual(vp.verify(d, tdp)[0], [], (insn, jcc))
                    dis = native_code.disassemble(bytes.fromhex(d['code']['hex']), d['code']['layout']['code_region_end'], tdp)
                    # Offset 4 must be fcmp/fcmpe and offset 8 must be the folded branch directly!
                    self.assertTrue(dis[4].startswith(('fcmp ', 'fcmpe ')), dis)
                    self.assertTrue(dis[8].startswith(want_b + ' '), (insn, jcc, dis))
                    # Taken target must contain cset x26, vc + mov w27, #0 + axflag before svc #1.
                    taken_off = int(dis[8].split()[-1], 16)
                    self.assertEqual(dis[taken_off], 'cset x26, vc', dis)
                    self.assertEqual(dis[taken_off + 4], 'mov w27, #0x0', dis)
                    self.assertEqual(dis[taken_off + 8], 'axflag', dis)

            # 2. Negative: comiss + jle MUST keep axflag before b.le (raw Arm b.le is true on LT!).
            d_le, rc_le = run(x86_asm(['comiss xmm0, xmm1', 'jle .Ltaken', 'add eax, 1', '.Ltaken:', 'ret']),
                              RIP, '--ext-conds', '4', '--narrow-cmp', '--push-run')
            self.assertEqual((rc_le, d_le['status']), (0, 'ok'), d_le)
            self.assertEqual(vp.verify(d_le, tdp)[0], [])
            dis_le = native_code.disassemble(bytes.fromhex(d_le['code']['hex']), d_le['code']['layout']['code_region_end'], tdp)
            self.assertEqual(dis_le[12], 'axflag', dis_le)

            # 3. Negative: comiss + jbe followed by faulting load MUST keep PF/AF/AXFLAG before the branch.
            d_flt, rc_flt = run(x86_asm(['comiss xmm0, xmm1', 'jbe .Ltaken', 'mov eax, [rdi]', '.Ltaken:', 'ret']),
                                RIP, '--ext-conds', '4', '--narrow-cmp', '--push-run')
            self.assertEqual((rc_flt, d_flt['status']), (0, 'ok'), d_flt)
            self.assertEqual(vp.verify(d_flt, tdp)[0], [])
            dis_flt = native_code.disassemble(bytes.fromhex(d_flt['code']['hex']), d_flt['code']['layout']['code_region_end'], tdp)
            self.assertEqual(dis_flt[8], 'cset x26, vc', dis_flt)
            self.assertEqual(dis_flt[12], 'mov w27, #0x0', dis_flt)
            self.assertEqual(dis_flt[16], 'axflag', dis_flt)

            # 4. Variant C region diamond: FoldBranch eliminates axflag across OP_GUESTOPCODE completely.
            d_reg, rc_reg = run('0f2fc17704f30f58c20f2fc376f2c3', RIP, '--region', '--narrow-cmp', '--push-run')
            self.assertEqual((rc_reg, d_reg['status']), (0, 'ok'), d_reg)
            dis_reg = native_code.disassemble(bytes.fromhex(d_reg['code']['hex']), d_reg['code']['layout']['code_region_end'], tdp)
            fcmp_off = next(o for o, t in sorted(dis_reg.items()) if t.startswith('fcmpe '))
            self.assertTrue(dis_reg[fcmp_off + 4].startswith('b.gt '), dis_reg)

            # 5. Native execution across ALL 4 outcomes (GT, EQ, LT, NaN) for comiss/ucomiss/comisd/ucomisd x {ja,jbe,jb,jae,jle}:
            #    verifies BOTH branch direction AND exact architectural x86 RFLAGS (CF, PF, AF, ZF, SF, OF) at the taken exit!
            #    x86 COMISx RFLAGS: GT=(0,0,0,0,0,0), EQ=(0,0,0,1,0,0), LT=(1,0,0,0,0,0), UN=(1,1,0,1,0,0) for (CF,PF,AF,ZF,SF,OF).
            f32 = lambda val: int.from_bytes(struct.pack('<f', val), 'little')
            f64 = lambda val: int.from_bytes(struct.pack('<d', val), 'little')
            cases_32 = [('GT', f32(3.0), f32(1.0)), ('EQ', f32(2.0), f32(2.0)),
                        ('LT', f32(1.0), f32(3.0)), ('NaN', 0x7fc00000, f32(1.0))]
            cases_64 = [('GT', f64(3.0), f64(1.0)), ('EQ', f64(2.0), f64(2.0)),
                        ('LT', f64(1.0), f64(3.0)), ('NaN', 0x7ff8000000000000, f64(1.0))]
            want_taken = {
                'ja':  {'GT': True,  'EQ': False, 'LT': False, 'NaN': False},
                'jbe': {'GT': False, 'EQ': True,  'LT': True,  'NaN': True},
                'jb':  {'GT': False, 'EQ': False, 'LT': True,  'NaN': True},
                'jae': {'GT': True,  'EQ': True,  'LT': False, 'NaN': False},
                'jle': {'GT': False, 'EQ': True,  'LT': False, 'NaN': True},
            }
            want_flags = {  # (CF, PF, AF, ZF, SF, OF)
                'GT':  (0, 0, 0, 0, 0, 0),
                'EQ':  (0, 0, 0, 1, 0, 0),
                'LT':  (1, 0, 0, 0, 0, 0),
                'NaN': (1, 1, 0, 1, 0, 0),
            }
            for insn, outcomes in [
                ('comiss xmm0, xmm1', cases_32),
                ('ucomiss xmm0, xmm1', cases_32),
                ('comisd xmm0, xmm1', cases_64),
                ('ucomisd xmm0, xmm1', cases_64),
            ]:
                for jcc in ('ja', 'jbe', 'jb', 'jae', 'jle'):
                    asm = [insn, f'{jcc} .Ltaken', 'add eax, 1', 'jmp .Lfall', '.Ltaken:', '.Lfall:']
                    d, rc = run(x86_asm(asm), RIP, '--ext-conds', '4', '--narrow-cmp', '--push-run')
                    self.assertEqual((rc, d['status']), (0, 'ok'), d)
                    end = d['code']['layout']['code_region_end']
                    raw = bytes.fromhex(d['code']['hex'])[:end]
                    w = [int.from_bytes(raw[i:i + 4], 'little') for i in range(4, end, 4)]
                    # Find taken vs fallthrough RIPs from relocations (the taken exit has RIP == entry + bytes_translated).
                    # Patch every `svc #1` to branch to a tail that captures `mrs x22, nzcv` and returns.
                    cap_idx = len(w)
                    w.append(0xd53b4216)  # mrs x22, nzcv
                    for i in range(cap_idx):
                        if w[i] == 0xd4000021:
                            w[i] = 0x14000000 | (cap_idx - i)
                    # Determine exact fallthrough vs taken RIP:
                    # add eax, 1 sets eax = 1 on fallthrough (eax starts at 0).
                    for label, a_bits, b_bits in outcomes:
                        x_in = [0] * 32
                        x_in[26] = 0x55  # poison PF
                        x_in[27] = 0xaa  # poison AF
                        v_in = [0] * 32
                        v_in[16] = a_bits
                        v_in[17] = b_bits
                        x_out, _, _ = native_run(w, x=x_in, v=v_in)
                        taken = (x_out[4] == 0)  # eax == 0 iff branch taken (skipped `add eax, 1`)
                        self.assertEqual(taken, want_taken[jcc][label], (insn, jcc, label, x_out[0], x_out[4]))
                        if taken:
                            nzcv = x_out[22]
                            # Decode FEX canonical exit flags (cf_inverted=True):
                            cf = ((nzcv >> 29) & 1) ^ 1
                            zf = (nzcv >> 30) & 1
                            sf = (nzcv >> 31) & 1
                            of = (nzcv >> 28) & 1
                            pf = 1 if bin(x_out[26] & 0xff).count('1') % 2 == 0 else 0
                            af = ((x_out[26] ^ x_out[27]) >> 4) & 1
                            self.assertEqual((cf, pf, af, zf, sf, of), want_flags[label], (insn, jcc, label, hex(nzcv), hex(x_out[26]), hex(x_out[27])))


if __name__ == '__main__':
    unittest.main()
