#!/usr/bin/env python3
"""Directed in-VM regression test for direct-to-SRA 4 KiB page-crossing load #PF recovery.

Verifies that plain single-register 32/64/128-bit loads compiled by `fexc` directly into guest static registers
(`mov rax, [rsi]`, `mov eax, [rsi]`, `movups xmm0, [rsi]`, `movsd xmm0, [rsi]`, `mov rax, [rax]`) preserve both the
destination guest register (including upper 32 bits on 32-bit `mov eax`) and the base register on a 4 KiB
page-crossing `#PF`, and complete with the exact loaded value after remapping the second page and `iretq`. `pop rbx`
(a post-indexed load through a temporary, then a move into RBX) preserves RBX and RSP the same way.

One check per load (the driver FexcLoadSraFault below, testkit/driver.py).
"""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / "tests" / "lib")); import testenv  # noqa: E401,E402 (tests/README.md)
from testkit import program_harness  # noqa: E402
from testkit.launch import sets  # noqa: E402
import json, tempfile

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path[:0] = [str(ROOT / "tools"), str(ROOT / "tools" / "reference"), str(ROOT / "tools" / "fexc"), str(ROOT / "tools" / "bench" / "smp")]
import programs as P, ref, smp, native_code  # noqa: E402
import types
from testkit.driver import Check, Driver, Group, build
import asmcache  # noqa: E402
asmcache.install(ref)      # clang runs once per distinct text (tests/lib/asmcache.py)

CODE = 0x110000
FN_ADDR = 0x120000
DONE_ADDR = 0x120100
PF_ADDR = 0x121000
DATA0, DATA1 = 0x200000, 0x201000
TABLES = 0x300000       # +0x0 PML4, +0x1000 PDPT, +0x2000 PD, +0x3000 PT_LO, +0x4000 PT_HI
LOG = 0x320000          # #PF capture + post-recovery XMM capture buffer
STACK_TOP = 0x341000
IDT, IDTR = 0x350000, 0x351000

NONLEAF, LEAF_RW = 0x27, 0x67
CANARY64 = 0xdead_beef_cafe_babe
CANARY128 = (0x0123_4567_89ab_cdef, 0xfedc_ba98_7654_3210)
WANT64 = 0x1122_3344_5566_7788
WANT32 = 0xaabb_ccdd
WANT128 = (0x1020_3040_5060_7080, 0x90a0_b0c0_d0e0_f001)


def _qwords(entries):
    return b"".join(entries.get(k, 0).to_bytes(8, "little") for k in range(512))


def _page_tables():
    pt_lo = {k: (k << 12) | LEAF_RW for k in range(256, 512)}          # 0x100000..0x1fffff
    pt_hi = {k: (0x200000 + (k << 12)) | LEAF_RW for k in range(512)}  # 0x200000..0x3fffff
    pt_hi[1] = 0                                                       # 0x201000 unmapped initially
    return [
        (TABLES, _qwords({0: (TABLES + 0x1000) | NONLEAF})),
        (TABLES + 0x1000, _qwords({0: (TABLES + 0x2000) | NONLEAF})),
        (TABLES + 0x2000, _qwords({0: (TABLES + 0x3000) | NONLEAF, 1: (TABLES + 0x4000) | NONLEAF})),
        (TABLES + 0x3000, _qwords(pt_lo)),
        (TABLES + 0x4000, _qwords(pt_hi)),
    ]


def _gate(addr):
    lo = addr & 0xffff | 0x08 << 16 | 0x8e << 40 | (addr >> 16 & 0xffff) << 48
    return lo.to_bytes(8, "little") + (addr >> 32).to_bytes(8, "little")


# (name, instruction, its bytes, the data address, the prefix of the load fexc must have compiled)
CASES = [
    ("mov-rax-cross", "mov rax, qword ptr [rsi]", "488b06", 0x200ffc, "ldr x4, "),
    ("mov-eax-cross", "mov eax, dword ptr [rsi]", "8b06", 0x200ffe, "ldr w4, "),
    ("movups-xmm0-cross", "movups xmm0, xmmword ptr [rsi]", "0f1006", 0x200ff8, "ldr q16, "),
    ("mov-rax-self-cross", "mov rax, qword ptr [rax]", "488b00", 0x200ffc, "ldr x4, "),
    ("movsd-xmm0-cross", "movsd xmm0, qword ptr [rsi]", "f20f1006", 0x200ffc, "ldr d16, "),
    ("pop-rbx-cross", "pop rbx", "5b", 0x200ffc, "ldr x20, [x8], #0x8"),
]


def _function(name, asm_insn):
    """The code that runs the instruction under test, and that instruction's address. `pop rbx` must read the data, not
    the caller's return address: RSP is the data address again for it, and back below the return address for `ret`."""
    if name != "pop-rbx-cross":
        return ref.assemble(f"{asm_insn}; ret"), FN_ADDR
    lead = ref.assemble("add rsp, 8")
    return lead + ref.assemble(f"{asm_insn}; mov r12, rsp; sub rsp, 16; ret"), FN_ADDR + len(lead)


def _problems(name, addr, fault_at, log, g):
    """What is wrong with the #PF handler's record (`log`, the LOG page) and the final general registers `g`."""
    problems = []
    q = lambda off: int.from_bytes(log[off:off + 8], "little")
    pf_cnt, pf_rax, pf_rbx, pf_rsi, pf_rsp, pf_rip, pf_cr2, pf_err = (q(i * 8) for i in range(8))
    pf_xmm0 = (q(0x40), q(0x48))
    post_xmm0 = (q(0x80), q(0x88))
    if pf_cnt != 1 or pf_rip != fault_at or pf_cr2 != DATA1 or pf_err != 0:
        problems.append(f"#PF meta mismatch: cnt={pf_cnt} rip={pf_rip:#x} cr2={pf_cr2:#x} err={pf_err}")
    if name == "mov-rax-cross":
        if pf_rax != CANARY64 or pf_rsi != addr:
            problems.append(f"pre-#PF clobbered: rax={pf_rax:#x} rsi={pf_rsi:#x}")
        if g["rax"] != WANT64:
            problems.append("post-recovery rax=%#x want %#x" % (g["rax"], WANT64))
    elif name == "mov-eax-cross":
        if pf_rax != CANARY64 or pf_rsi != addr:
            problems.append(f"pre-#PF clobbered (upper 32b zeroed?): rax={pf_rax:#x} rsi={pf_rsi:#x}")
        if g["rax"] != WANT32:
            problems.append("post-recovery rax=%#x want %#x" % (g["rax"], WANT32))
    elif name == "movups-xmm0-cross":
        if pf_xmm0 != CANARY128 or pf_rsi != addr:
            problems.append(f"pre-#PF xmm0 clobbered: {tuple(map(hex, pf_xmm0))} rsi={pf_rsi:#x}")
        if post_xmm0 != WANT128:
            problems.append(f"post-recovery xmm0={tuple(map(hex, post_xmm0))} want {tuple(map(hex, WANT128))}")
    elif name == "mov-rax-self-cross":
        if pf_rax != addr:
            problems.append(f"pre-#PF self-base clobbered: rax={pf_rax:#x} want {addr:#x}")
        if g["rax"] != WANT64:
            problems.append("post-recovery rax=%#x want %#x" % (g["rax"], WANT64))
    elif name == "movsd-xmm0-cross":
        if pf_xmm0 != CANARY128 or pf_rsi != addr:
            problems.append(f"pre-#PF movsd xmm0 clobbered: {tuple(map(hex, pf_xmm0))} rsi={pf_rsi:#x}")
        if post_xmm0 != (WANT64, 0):
            problems.append(f"post-recovery movsd xmm0={tuple(map(hex, post_xmm0))} want ({WANT64:#x}, 0x0)")
    elif name == "pop-rbx-cross":
        if pf_rbx != CANARY64 or pf_rsp != addr:
            problems.append(f"pre-#PF clobbered: rbx={pf_rbx:#x} rsp={pf_rsp:#x} want rsp {addr:#x}")
        if g["rbx"] != WANT64 or g["r12"] != addr + 8:
            problems.append(f"post-recovery rbx={g['rbx']:#x} (want {WANT64:#x}) rsp after pop {g['r12']:#x} (want {addr + 8:#x})")
    else:
        problems.append(f"no judge for {name}")
    return problems


def _check_direct_sra(run, fexc, insn_hex, expected_dst_prefix):
    """Verify fexc actually compiled the load directly into its destination static register."""
    out = run(fexc, "--hex", insn_hex + "c3", "--rip", hex(FN_ADDR), "--profile", "slice1", "--push-run", check=True).stdout
    d = json.loads(out)
    with tempfile.TemporaryDirectory() as td:
        dis = native_code.disassemble(
            bytes.fromhex(d["code"]["hex"]),
            d["code"]["layout"]["code_region_end"],
            pathlib.Path(td),
        )
    s0 = next(s for s in d["sites"] if s["guest_offset"] == 0 and s["kind"] in ("load", "pop"))
    text = dis[s0["native_offset"]]
    if not text.startswith(expected_dst_prefix):
        return f"expected direct-to-SRA `{expected_dst_prefix}...`, got `{text}`"
    return None


def check_load(a, host, runtime, name, asm_insn, insn_hex, addr, want_ldr):
    """The problems of one of CASES."""
    problems = []
    sra_err = _check_direct_sra(a.run, a.fexc, insn_hex, want_ldr)
    if sra_err:
        problems.append(sra_err)

    # Build main setup at CODE -> jumps to FN_ADDR -> executes faulting load -> jumps to DONE_ADDR -> hlt.
    setup = [
        "mov rax, cr0",
        "and rax, -5",          # clear CR0.EM (bit 2)
        "or rax, 2",            # set CR0.MP (bit 1)
        "mov cr0, rax",
        "mov rax, cr4",
        "or rax, 0x600",        # set CR4.OSFXSR (bit 9) | CR4.OSXMMEXCPT (bit 10)
        "mov cr4, rax",
        f"mov rax, {IDTR:#x}",
        "lidt [rax]",
        f"mov rax, {TABLES:#x}",
        "mov cr3, rax",
    ]
    if name in ("movups-xmm0-cross", "movsd-xmm0-cross"):
        setup += [
            f"mov rax, {LOG + 0x100:#x}",
            "movups xmm0, xmmword ptr [rax]",
            f"mov rsi, {addr:#x}",
        ]
    elif name == "mov-rax-self-cross":
        setup += [f"mov rax, {addr:#x}"]
    elif name == "pop-rbx-cross":
        setup += [
            f"mov rbx, {CANARY64:#x}",
            f"mov rsp, {addr:#x}",
        ]
    else:
        setup += [
            f"mov rax, {CANARY64:#x}",
            f"mov rsi, {addr:#x}",
        ]
    setup += [f"mov rdx, {FN_ADDR:#x}", "call rdx"]
    if name in ("movups-xmm0-cross", "movsd-xmm0-cross"):
        setup += [f"mov r12, {LOG + 0x80:#x}", "movups xmmword ptr [r12], xmm0"]
    main_bytes = ref.assemble("; ".join(setup))

    fn_bytes, fault_at = _function(name, asm_insn)
    end_rip = CODE + len(main_bytes)

    # #PF handler at PF_ADDR: capture pre-fault registers BEFORE clobbering any of them!
    # Save r15 first to LOG+0xf8? We never use r15 in FN_ADDR, so use r15 as LOG pointer!
    pf_insns = [
        f"mov r15, {LOG:#x}",
        "inc qword ptr [r15]",                # +0x00: pf_cnt
        "mov qword ptr [r15 + 0x08], rax",    # +0x08: pre-fault rax
        "mov qword ptr [r15 + 0x10], rbx",    # +0x10: pre-fault rbx
        "mov qword ptr [r15 + 0x18], rsi",    # +0x18: pre-fault rsi
        "mov r14, qword ptr [rsp + 0x20]",    # pushed RSP from exception frame
        "mov qword ptr [r15 + 0x20], r14",    # +0x20: pre-fault rsp
        "mov r14, qword ptr [rsp + 0x08]",    # pushed RIP from exception frame
        "mov qword ptr [r15 + 0x28], r14",    # +0x28: fault RIP
        "mov r14, cr2",
        "mov qword ptr [r15 + 0x30], r14",    # +0x30: CR2
        "mov r14, qword ptr [rsp]",           # error code
        "mov qword ptr [r15 + 0x38], r14",    # +0x38: error code
        "movups xmmword ptr [r15 + 0x40], xmm0",  # +0x40..0x4f: pre-fault xmm0
        # Map DATA1 (PT_HI[1] at TABLES + 0x4008) writable & invlpg
        f"mov r14, {TABLES + 0x4008:#x}",
        f"mov r13, {DATA1 | LEAF_RW:#x}",
        "mov qword ptr [r14], r13",
        f"mov r14, {DATA1:#x}",
        "invlpg [r14]",
        "add rsp, 8",                         # pop #PF error code
        "iretq",
    ]
    pf_bytes = ref.assemble("; ".join(pf_insns))

    idt_bytes = b"".join(_gate(PF_ADDR) if k == 14 else bytes(16) for k in range(256))
    data0 = bytearray(0x1000)
    data1 = bytearray(0x1000)
    if name == "movups-xmm0-cross":
        raw = WANT128[0].to_bytes(8, "little") + WANT128[1].to_bytes(8, "little")
        data0[0xff8:0x1000] = raw[:8]
        data1[0x000:0x008] = raw[8:]
    elif name == "mov-eax-cross":
        raw = WANT32.to_bytes(4, "little")
        data0[0xffe:0x1000] = raw[:2]
        data1[0x000:0x002] = raw[2:]
    else:
        raw = WANT64.to_bytes(8, "little")
        data0[0xffc:0x1000] = raw[:4]
        data1[0x000:0x004] = raw[4:]

    log_init = bytearray(0x1000)
    log_init[0x100:0x108] = CANARY128[0].to_bytes(8, "little")
    log_init[0x108:0x110] = CANARY128[1].to_bytes(8, "little")

    mem = _page_tables() + [
        (DATA0, bytes(data0)),
        (DATA1, bytes(data1)),
        (IDT, idt_bytes),
        (IDTR, (0xfff).to_bytes(2, "little") + IDT.to_bytes(8, "little")),
        (LOG, bytes(log_init)),
    ]
    lines = [
        "identity",
        f"body {CODE:#x} {main_bytes.hex()}",
        f"body {FN_ADDR:#x} {fn_bytes.hex()}",
        f"body {PF_ADDR:#x} {pf_bytes.hex()}",
    ] + [f"memory {a_:#x} {b_.hex()}" for a_, b_ in mem] + [
        f"region {STACK_TOP - 0x1000:#x} 0x1000",
        "cpu",
        f"rip {CODE:#x}",
        "rflags 0x2",
        "cpl 0",
        "if 0",
        "gpr " + " ".join(hex(STACK_TOP) if r == "rsp" else "0x0" for r in P.REGS),
    ]
    text = "\n".join(lines) + "\n"
    work = a.out / "work" / name
    rc, out, err = program_harness.driver(
        host, runtime, a.fexc, text, work, ["--compile-deadline-ms", "30000"],
        timeout=60, shape=True, launch=a.launch, sets=sets({}),
    )
    if rc != 0 or not out:
        problems.append(f"driver exit {rc}: {err.strip()[-600:]}")
    else:
        c = (out.get("cpus") or [out])[0]
        if c["stop"] != "reached" or smp.num(c["rip"]) != end_rip:
            problems.append("stopped %s %s at %s (want %#x)" % (c["stop"], c["reason"], c["rip"], end_rip))
        else:
            g = {r: smp.num(c["gpr"][idx]) for idx, r in enumerate(P.REGS)}
            lb = next(smp.region_bytes(r) for r in c["memory"] if smp.num(r["addr"]) == LOG)
            problems += _problems(name, addr, fault_at, lb, g)
    return problems


class FexcLoadSraFault(Driver):
    def groups(self, ctx, case):
        for c in CASES: yield Group(c[0])

    def run(self, ctx, case, group):
        a = types.SimpleNamespace(fexc=ctx.need('fexc'), out=ctx.out, launch=ctx.launch_file, run=ctx.run)
        host, runtime = build('natemu')
        problems = check_load(a, host, runtime, *next(c for c in CASES if c[0] == group.name))
        ctx.check(Check(group.name, 'fail' if problems else 'match', [str(p) for p in problems]))
