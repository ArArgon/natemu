// Offsets come from repr(C) NativeFrame through global_asm const operands.
.section .text.boot,"ax"
.global _start
_start:
    msr daifset, #15
    msr ttbr0_el1, x0
    // Separate upper root; legacy profiles keep TTBR1 disabled in TCR.
    add x9, x0, #{upper_root_pages}, lsl #12
    msr ttbr1_el1, x9
    msr tcr_el1, x1
    msr mair_el1, x2
    isb
    mrs x9, sctlr_el1
    orr x9, x9, #1
    orr x9, x9, #4
    orr x9, x9, #0x1000
    msr sctlr_el1, x9
    isb
    ldr x9, =private_start
    br x9
private_start:
    // Remove the temporary low alias before guest addresses are admitted.
    ldr x9, ={identity_table}
    mrs x10, ttbr0_el1
    ubfx x10, x10, #30, #9
    str xzr, [x9, x10, lsl #3]
    dsb ishst
    tlbi vmalle1
    dsb ish
    isb
    // A literal: the text block is beyond `adr`'s 1 MiB from the boot page.
    ldr x9, =vectors
    msr vbar_el1, x9
    ldr x9, ={shared_address}
    msr tpidr_el1, x9
    ldr x9, ={exception_stack_top}
    mov sp, x9
    ldr x9, ={stack_top}
    msr sp_el0, x9
    msr spsel, #0
    bl runtime_main
    b .
.ltorg

.section .text,"ax"
.macro save_native
    sub sp, sp, #{frame_size}
    stp x0, x1, [sp, #0]
    stp x2, x3, [sp, #16]
    stp x4, x5, [sp, #32]
    stp x6, x7, [sp, #48]
    stp x8, x9, [sp, #64]
    stp x10, x11, [sp, #80]
    stp x12, x13, [sp, #96]
    stp x14, x15, [sp, #112]
    stp x16, x17, [sp, #128]
    stp x18, x19, [sp, #144]
    stp x20, x21, [sp, #160]
    stp x22, x23, [sp, #176]
    stp x24, x25, [sp, #192]
    stp x26, x27, [sp, #208]
    stp x28, x29, [sp, #224]
    str x30, [sp, #240]
    stp q0, q1, [sp, #({q_offset}+0)]
    stp q2, q3, [sp, #({q_offset}+32)]
    stp q4, q5, [sp, #({q_offset}+64)]
    stp q6, q7, [sp, #({q_offset}+96)]
    stp q8, q9, [sp, #({q_offset}+128)]
    stp q10, q11, [sp, #({q_offset}+160)]
    stp q12, q13, [sp, #({q_offset}+192)]
    stp q14, q15, [sp, #({q_offset}+224)]
    stp q16, q17, [sp, #({q_offset}+256)]
    stp q18, q19, [sp, #({q_offset}+288)]
    stp q20, q21, [sp, #({q_offset}+320)]
    stp q22, q23, [sp, #({q_offset}+352)]
    stp q24, q25, [sp, #({q_offset}+384)]
    stp q26, q27, [sp, #({q_offset}+416)]
    stp q28, q29, [sp, #({q_offset}+448)]
    stp q30, q31, [sp, #({q_offset}+480)]
    mrs x9, fpcr
    str x9, [sp, #{fpcr_offset}]
    // The resident never runs under the guest's FPCR (I5a: rounding, flush and any trap enables are generated code's).
    msr fpcr, xzr
    mrs x9, fpsr
    str x9, [sp, #{fpsr_offset}]
    str xzr, [sp, #{reserved_offset}]
    // X2: alignment checking (SCTLR_EL1.A, set only while generated code runs under x86 alignment checking: CR0.AM,
    // RFLAGS.AC, CPL 3) is off before the resident runs any code of its own. The saves above are aligned.
    mrs x9, sctlr_el1
    tbz x9, #1, 1f
    bic x9, x9, #2
    msr sctlr_el1, x9
    isb
1:
.endm

exception_capture:
    save_native
    mrs x9, sp_el0
    str x9, [sp, #{sp_offset}]
    mrs x9, spsr_el1
    and x9, x9, #0xf0000000
    str x9, [sp, #{nzcv_offset}]
    // Trip-cost plan step 1.2: ESR, FAR and ELR read once, for `finish` (they cannot change before `returned`: interrupts
    // are masked and a nested fault halts). Not SPSR: `fp_cancel` may rewrite it (`returned` reads its own).
    mrs x2, esr_el1
    mrs x3, far_el1
    mrs x4, elr_el1
    mov x0, sp
    mov x1, #1
    bl finish
    b .

// Generated code runs at EL0: its exceptions arrive in the lower-EL AArch64 group, synchronous (`svc`, `brk`, aborts,
// traps) at +0x400 and IRQ (the doorbell, `irq_gate`) at +0x480. Every other vector is the resident's own fault (it runs
// at EL1 with IRQs masked): it reaches the capture gate too, and `returned` halts on its SPSR (not EL0t).
.balign 2048
vectors:
    b exception_capture
    .balign 128
    b exception_capture
    .balign 128
    b exception_capture
    .balign 128
    b exception_capture
    .balign 128
    b exception_capture
    .balign 128
    b exception_capture
    .balign 128
    b exception_capture
    .balign 128
    b exception_capture
    .balign 128
    b fast_sync_gate
    .balign 128
    b irq_gate
    .balign 128
    b exception_capture
    .balign 128
    b exception_capture
    .balign 128
    b exception_capture
    .balign 128
    b exception_capture
    .balign 128
    b exception_capture
    .balign 128
    b exception_capture
    .balign 128

// The IRQ gate: a doorbell interrupted generated code at EL0 (the resident runs with interrupts masked); ELR_EL1 is
// the next instruction, SPSR_EL1 its PSTATE.
.global irq_gate
irq_gate:
    save_native
    mrs x9, sp_el0
    str x9, [sp, #{sp_offset}]
    mrs x9, spsr_el1
    and x9, x9, #0xf0000000
    str x9, [sp, #{nzcv_offset}]
    // Trip-cost plan step 1.2: ESR, FAR and ELR read once, for `finish` (they cannot change before `returned`: interrupts
    // are masked and a nested fault halts). Not SPSR: `fp_cancel` may rewrite it (`returned` reads its own).
    mrs x2, esr_el1
    mrs x3, far_el1
    mrs x4, elr_el1
    mov x0, sp
    mov x1, #3
    bl finish
    b .

// Loads native flags (SPSR_EL1 = BLOCK_SPSR | NZCV, x26 = PF, x27 = AF) from \rflags, clobbering \t0 and \t1.
.macro load_native_flags rflags, t0, t1
    mov \t0, #{block_spsr}
    ubfx \t1, \rflags, #7, #1
    orr \t0, \t0, \t1, lsl #31
    ubfx \t1, \rflags, #6, #1
    orr \t0, \t0, \t1, lsl #30
    and \t1, \rflags, #1
    eor \t1, \t1, #1
    orr \t0, \t0, \t1, lsl #29
    ubfx \t1, \rflags, #11, #1
    orr \t0, \t0, \t1, lsl #28
    msr spsr_el1, \t0
    ubfx x26, \rflags, #2, #1
    eor x26, x26, #1
    and x27, \rflags, #16
    eor x27, x27, x26
.endm

// Pure-integer EL0 synchronous fast gate for SYSCALL and 64-bit SYSRET (`svc #LINK` only).
// Spills 8 non-SRA scratch GPRs (64 B), touches zero SIMD/FP registers or FPCR/FPSR,
// and falls back untouched to `exception_capture` on any miss or edge case.
.global fast_sync_gate
fast_sync_gate:
    sub sp, sp, #64
    stp x1, x2, [sp, #0]
    stp x3, x18, [sp, #16]
    stp x20, x21, [sp, #32]
    stp x22, x23, [sp, #48]

    // 1. Require AArch64 SVC #LINK: ESR_EL1 == (0x15 << 26) | (1 << 25) | svc::LINK.
    mrs x2, esr_el1
    mov w3, #0x56000000
    add w3, w3, #{svc_link}
    cmp x2, x3
    b.ne .Lfast_bail

    // 2. Require FastSyscall armed.
    ldr x1, ={fast_sys_addr}
    ldr x2, [x1, #{fs_armed}]
    cbz x2, .Lfast_bail

    // 3. Require x0 != stop_at.
    ldr x2, [x1, #{fs_stop_at}]
    cmp x0, x2
    b.eq .Lfast_bail

    // 4. Require no pending GIC IRQ (ISR_EL1.I == 0).
    mrs x2, isr_el1
    tbnz x2, #7, .Lfast_bail

    // 5. Require no pending local invalidation or VM-wide store barrier.
    ldr x2, [x1, #{fs_pending_ptr}]
    ldar x3, [x2]
    cbnz x3, .Lfast_bail
    ldr x2, [x1, #{fs_barrier_req_ptr}]
    ldar x3, [x2]
    ldr x2, ={barrier_epoch_addr}
    ldr x2, [x2]
    cmp x3, x2
    b.ne .Lfast_bail

    // 6. Require no pending I/O window request.
    ldr x2, [x1, #{fs_io_req_ptr}]
    ldar x3, [x2]
    ldr x2, [x1, #{fs_io_ack_ptr}]
    ldar x2, [x2]
    cmp x3, x2
    b.hi .Lfast_bail

    // 7. Require LAPIC + Hyper-V STIMER deadline not due and backlog == 0.
    ldr x20, ={lapic_va}
    ldr x2, [x20, #{lapic_backlog}]
    cbnz x2, .Lfast_bail
    ldr x3, [x1, #{fs_deadline}]
    cmn x3, #1
    b.eq 1f
    mrs x2, cntvct_el0
    cmp x2, x3
    b.hs .Lfast_bail
1:
    // 8. Require all Events words (pending, vectors[0..4], lint0) == 0.
    ldr x20, [x1, #{fs_events_ptr}]
    add x2, x20, #{events_pending}
    ldar x3, [x2]
    ldp x2, x21, [x20, #{events_vectors}]
    orr x3, x3, x2
    orr x3, x3, x21
    ldp x2, x21, [x20, #({events_vectors} + 16)]
    orr x3, x3, x2
    orr x3, x3, x21
    ldr x2, [x20, #{events_lint0}]
    orr x3, x3, x2
    cbnz x3, .Lfast_bail

    // 9. Dispatch on CPL: 3 -> SYSCALL, 0 -> SYSRET.
    ldr x18, ={state_va}
    ldr x20, ={frame_va}
    mrs x21, elr_el1
    ldr x2, [x18, #{cpu_cpl}]
    cbz x2, .Lfast_sysret
    cmp x2, #3
    b.ne .Lfast_bail

    // === FAST SYSCALL (CPL 3 -> CPL 0) ===
    ldr x22, [x1, #{fs_lstar_entry}]
    cbz x22, .Lfast_bail
    ldr x23, [x1, #{fs_l1_table_cpl0}]
    cmn x23, #1
    b.eq .Lfast_bail

    // Direct-mapped (elr, rip) check in syscall_sites[(elr >> 2) & 15].
    ubfx x2, x21, #2, #4
    add x3, x1, #{fs_syscall_sites}
    add x3, x3, x2, lsl #4
    ldp x2, x3, [x3]
    cmp x2, x21
    b.ne .Lfast_bail
    cmp x3, x0
    b.ne .Lfast_bail

    // Reconstruct old_rflags from s.cpu.rflags, SPSR_EL1 (NZCV, C=!CF), x26 (PF), x27 (AF), FRAME_VA[DF].
    mrs x21, spsr_el1
    ldr x2, [x18, #{cpu_rflags}]
    movz w3, #0x0cd5
    movk w3, #0x1, lsl #16
    bic x2, x2, x3
    ldrsb w3, [x20, #{frame_df}]
    tbz w3, #31, 2f
    orr x2, x2, #0x400
2:
    ubfx x3, x21, #29, #1
    eor x3, x3, #1
    orr x2, x2, x3
    ubfx x3, x21, #30, #1
    orr x2, x2, x3, lsl #6
    ubfx x3, x21, #31, #1
    orr x2, x2, x3, lsl #7
    ubfx x3, x21, #28, #1
    orr x2, x2, x3, lsl #11
    eor x3, x27, x26
    and x3, x3, #16
    orr x2, x2, x3
    and w3, w26, #0xff
    eor w3, w3, w3, lsr #4
    eor w3, w3, w3, lsr #2
    eor w3, w3, w3, lsr #1
    mvn w3, w3
    and w3, w3, #1
    orr x2, x2, x3, lsl #2

    // new_rflags = (old_rflags & !fmask) | 2; bail before mutation if TF is set.
    ldr x3, [x1, #{fs_fmask}]
    bic x3, x2, x3
    orr x3, x3, #2
    tbnz x3, #8, .Lfast_bail

    // Commit SYSCALL state: RCX (x7) = rip + 2, R11 (x15) = old_rflags.
    add x7, x0, #2
    mov x15, x2
    str x3, [x18, #{cpu_rflags}]
    str xzr, [x18, #{cpu_cpl}]
    ldr x2, [x1, #{fs_cs_cpl0_lo}]
    stp x2, xzr, [x18, #{cpu_seg_cs}]
    ldr x2, [x1, #{fs_ss_cpl0_lo}]
    stp x2, xzr, [x18, #{cpu_seg_ss}]

    // Write FRAME_VA flag bytes and CPL-0 mirrors.
    strb wzr, [x20, #({frame_flags} + 8)]
    ubfx x2, x3, #9, #1
    strb w2, [x20, #({frame_flags} + 9)]
    tst x3, #0x400
    mov w2, #1
    csinv w2, w2, wzr, eq
    strb w2, [x20, #({frame_flags} + 10)]
    ubfx x2, x3, #12, #2
    strb w2, [x20, #({frame_flags} + 12)]
    ubfx x2, x3, #14, #1
    strb w2, [x20, #({frame_flags} + 14)]
    strb wzr, [x20, #({frame_flags} + 16)]
    strb wzr, [x20, #({frame_flags} + 17)]
    ubfx x2, x3, #18, #1
    strb w2, [x20, #({frame_flags} + 18)]
    ubfx x2, x3, #19, #1
    strb w2, [x20, #({frame_flags} + 19)]
    ubfx x2, x3, #20, #1
    strb w2, [x20, #({frame_flags} + 20)]
    ubfx x2, x3, #21, #1
    strb w2, [x20, #({frame_flags} + 21)]
    strb wzr, [x20, #({frame_flags} + 22)]
    strb wzr, [x20, #{frame_irr_any}]
    strb wzr, [x20, #{frame_watch_armed}]

    ldr x2, [x18, #{cpu_fs_base}]
    str x2, [x20, #{frame_fs_base}]
    ldr x2, [x18, #{cpu_gs_base}]
    str x2, [x20, #{frame_gs_base}]
    ldr x21, ={msrs_va}
    ldr x2, [x21, #{msr_kernel_gs_base_off}]
    str x2, [x20, #{frame_kernel_gs_base}]
    ldr x2, [x18, #{cpu_cr2}]
    str x2, [x20, #{frame_cr2}]
    ldrb w2, [x18, #{cpu_cr8}]
    strb w2, [x20, #{frame_cr8}]
    ldp x2, x21, [x1, #{fs_verw_gdt_base}]
    str x2, [x20, #{frame_verw_gdt_base}]
    str x21, [x20, #{frame_verw_gdt_limit}]

    load_native_flags x3, x2, x21

    ldr x2, ={control_l1_table_addr}
    str x23, [x2]
    ldr x2, [x1, #{fs_syscall_hits}]
    add x2, x2, #1
    str x2, [x1, #{fs_syscall_hits}]
    ldr x2, [x18, #{state_systems}]
    add x2, x2, #1
    str x2, [x18, #{state_systems}]
    ldr x2, [x18, #{state_blocks}]
    add x2, x2, #1
    str x2, [x18, #{state_blocks}]

    // CPL 3 -> CPL 0: EPD1=1, isb, TTBR1=UPPER_ROOT, TTBR0=sup|asid, isb, EPD1=0 (eret syncs TCR_EL1).
    ldp x2, x3, [x1, #{fs_ttbr0_cpl0}]
    ldp x20, x21, [x1, #{fs_tcr_epd1_off}]
    msr tcr_el1, x21
    isb
    msr ttbr1_el1, x3
    msr ttbr0_el1, x2
    isb
    msr tcr_el1, x20

    ldr x0, [x1, #{fs_lstar}]
    msr elr_el1, x22
    b .Lfast_eret

.Lfast_sysret:
    // === FAST 64-BIT SYSRET (CPL 0 -> CPL 3) ===
    ldr x22, [x1, #{fs_dl1_cpl3}]
    cbz x22, .Lfast_bail
    ldr x23, [x1, #{fs_l1_table_cpl3}]
    cmn x23, #1
    b.eq .Lfast_bail

    // Direct-mapped (elr, rip) check in sysret_sites[(elr >> 2) & 3].
    ubfx x2, x21, #2, #2
    add x3, x1, #{fs_sysret_sites}
    add x3, x3, x2, lsl #4
    ldp x2, x3, [x3]
    cmp x2, x21
    b.ne .Lfast_bail
    cmp x3, x0
    b.ne .Lfast_bail

    // Bail if an unbound x87 64-bit integer needs binding on SYSRET.
    ldr x2, [x20, #{frame_x87_int_kept_rip}]
    cmn x2, #1
    b.eq .Lfast_bail

    // Validate next_rip = RCX (x7): canonical and != stop_at.
    sbfx x2, x7, #0, #48
    cmp x2, x7
    b.ne .Lfast_bail
    ldr x2, [x1, #{fs_stop_at}]
    cmp x7, x2
    b.eq .Lfast_bail

    // new_rflags = (R11 (x15) & 0x3c_7fd7) | 2; bail on TF=1 or (CR0.AM && AC).
    movz w3, #0x7fd7
    movk w3, #0x003c, lsl #16
    and x3, x15, x3
    orr x3, x3, #2
    tbnz x3, #8, .Lfast_bail
    tbz x3, #18, 3f
    ldr x2, [x1, #{fs_cr0_am}]
    cbnz x2, .Lfast_bail
3:
    // Probe 2-way CPL-3 DL1 at x22 for next_rip = x7.
    eor x2, x7, x7, lsr #15
    eor x2, x2, x7, lsr #30
    bfi x22, x2, #5, #15
    ldp x2, x21, [x22, #0]
    cmp x2, x7
    b.eq 4f
    ldp x2, x21, [x22, #16]
    cmp x2, x7
    b.ne .Lfast_bail
4:
    ldr x2, [x1, #{fs_dispatch_miss_va}]
    cmp x21, x2
    b.eq .Lfast_bail

    // Commit SYSRET state: bank CPL-0 GS_BASE, KERNEL_GS_BASE, CR8, then zero CPL-0 secrets.
    ldr x2, [x20, #{frame_gs_base}]
    str x2, [x18, #{cpu_gs_base}]
    ldr x2, [x20, #{frame_kernel_gs_base}]
    ldr x22, ={msrs_va}
    str x2, [x22, #{msr_kernel_gs_base_off}]
    ldrb w2, [x20, #{frame_cr8}]
    str x2, [x18, #{cpu_cr8}]
    str xzr, [x20, #{frame_kernel_gs_base}]
    str xzr, [x20, #{frame_cr2}]
    strb wzr, [x20, #{frame_cr8}]
    str xzr, [x20, #{frame_verw_gdt_base}]
    str xzr, [x20, #{frame_verw_gdt_limit}]

    str x3, [x18, #{cpu_rflags}]
    mov x2, #3
    str x2, [x18, #{cpu_cpl}]
    ldr x2, [x1, #{fs_cs_cpl3_lo}]
    stp x2, xzr, [x18, #{cpu_seg_cs}]
    ldr x2, [x1, #{fs_ss_cpl3_lo}]
    stp x2, xzr, [x18, #{cpu_seg_ss}]

    strb wzr, [x20, #({frame_flags} + 8)]
    ubfx x2, x3, #9, #1
    strb w2, [x20, #({frame_flags} + 9)]
    tst x3, #0x400
    mov w2, #1
    csinv w2, w2, wzr, eq
    strb w2, [x20, #({frame_flags} + 10)]
    ubfx x2, x3, #12, #2
    strb w2, [x20, #({frame_flags} + 12)]
    ubfx x2, x3, #14, #1
    strb w2, [x20, #({frame_flags} + 14)]
    strb wzr, [x20, #({frame_flags} + 16)]
    strb wzr, [x20, #({frame_flags} + 17)]
    ubfx x2, x3, #18, #1
    strb w2, [x20, #({frame_flags} + 18)]
    ubfx x2, x3, #19, #1
    strb w2, [x20, #({frame_flags} + 19)]
    ubfx x2, x3, #20, #1
    strb w2, [x20, #({frame_flags} + 20)]
    ubfx x2, x3, #21, #1
    strb w2, [x20, #({frame_flags} + 21)]
    strb wzr, [x20, #({frame_flags} + 22)]
    strb wzr, [x20, #{frame_irr_any}]
    strb wzr, [x20, #{frame_watch_armed}]

    load_native_flags x3, x2, x22

    ldr x2, ={control_l1_table_addr}
    str x23, [x2]
    ldr x2, [x1, #{fs_sysret_hits}]
    add x2, x2, #1
    str x2, [x1, #{fs_sysret_hits}]
    ldr x2, [x18, #{state_systems}]
    add x2, x2, #1
    str x2, [x18, #{state_systems}]
    ldr x2, [x18, #{state_blocks}]
    add x2, x2, #1
    str x2, [x18, #{state_blocks}]

    // CPL 0 -> CPL 3: EPD1=1, isb, TTBR1=USER_UPPER_ROOT, TTBR0=user64|asid, isb, EPD1=0 (eret syncs TCR_EL1).
    ldp x2, x3, [x1, #{fs_ttbr0_cpl3}]
    ldp x20, x22, [x1, #{fs_tcr_epd1_off}]
    msr tcr_el1, x22
    isb
    msr ttbr1_el1, x3
    msr ttbr0_el1, x2
    isb
    msr tcr_el1, x20

    mov x0, x7
    msr elr_el1, x21

.Lfast_eret:
    ldr x2, ={synced_ptr}
    ldr x2, [x2]
    cbz x2, 5f
    mrs x3, cntvct_el0
    str x3, [x2]
5:
    ldp x22, x23, [sp, #48]
    ldp x20, x21, [sp, #32]
    ldp x3, x18, [sp, #16]
    ldp x1, x2, [sp, #0]
    add sp, sp, #64
    eret

.Lfast_bail:
    ldp x22, x23, [sp, #48]
    ldp x20, x21, [sp, #32]
    ldp x3, x18, [sp, #16]
    ldp x1, x2, [sp, #0]
    add sp, sp, #64
    b exception_capture
.ltorg

// Resumes EL0 from the frame at x0 (x1 = ELR, x2 = SPSR, x3 = alignment checking). The frame is read from, never written to,
// and it may be the gate's own frame on the exception stack (`miss_fast`, which serves a dispatcher miss from the frame the
// gate saved, and `resume` for a division or a helper, trip-cost step 2; `resume`'s other callers and `enter` use
// `Shared::captured` and `Shared::initial`). The stack layout is therefore a contract:
// SP is reset to the exception stack's top below, above the frame, and NOTHING between that reset and the `eret` may push or
// call (a push would silently overwrite the frame's `sp` and `nzcv` fields, which are loaded after it: no fault would say so).
.global resume_exception
resume_exception:
    // x3 != 0: generated code runs under x86 alignment checking (X2, #AC): every misaligned data access at EL0 takes an
    // alignment fault (SCTLR_EL1.A). Every load below is aligned.
    cbz x3, 1f
    mrs x9, sctlr_el1
    orr x9, x9, #2
    msr sctlr_el1, x9
    isb
1:
    msr elr_el1, x1
    msr spsr_el1, x2
.if {profile}
    // EL0 sampler: when generated code was last resumed (`natemu_abi::sample::Head::resume_time`): a bell rung before it
    // was pending while the vCPU was outside generated code (`bell::sample`). Scratch registers only (x9 and x10 are loaded
    // from the frame below), and before `mov sp`, as the contract above asks.
    mrs x10, cntvct_el0
    ldr x9, ={resume_time}
    str x10, [x9]
.endif
    // U3, U6 (shared-code plan section 4): `synced[v]`, the counter at a moment this vCPU was in its resident: read
    // here, before the `eret`, as `cache::synced_enter` reads it at the entry. A plain store with no barrier: a
    // linker that misses it reads the entry's counter and only defers (`cache::synced_of`). Except after all ones
    // (the vCPU was away during this stay, or this is its start): a linker that still read all ones after the `eret`
    // could link into code synchronized after it, so that one store is completed (`dsb ish`) first. Scratch
    // registers only (x9-x11 are loaded from the frame below; the flags are SPSR's to restore), before `mov sp`.
    ldr x9, ={synced_ptr}
    ldr x9, [x9]
    cbz x9, 2f
    ldr x11, [x9]
    mrs x10, cntvct_el0
    str x10, [x9]
    cmn x11, #1
    b.ne 2f
    dsb ish
2:
    mov x16, x0
    ldr x9, [x16, #{sp_offset}]
    msr sp_el0, x9
    ldr x9, ={exception_stack_top}
    mov sp, x9
    ldr x9, [x16, #{fpcr_offset}]
    msr fpcr, x9
    ldr x9, [x16, #{fpsr_offset}]
    msr fpsr, x9
    ldp q0, q1, [x16, #({q_offset}+0)]
    ldp q2, q3, [x16, #({q_offset}+32)]
    ldp q4, q5, [x16, #({q_offset}+64)]
    ldp q6, q7, [x16, #({q_offset}+96)]
    ldp q8, q9, [x16, #({q_offset}+128)]
    ldp q10, q11, [x16, #({q_offset}+160)]
    ldp q12, q13, [x16, #({q_offset}+192)]
    ldp q14, q15, [x16, #({q_offset}+224)]
    ldp q16, q17, [x16, #({q_offset}+256)]
    ldp q18, q19, [x16, #({q_offset}+288)]
    ldp q20, q21, [x16, #({q_offset}+320)]
    ldp q22, q23, [x16, #({q_offset}+352)]
    ldp q24, q25, [x16, #({q_offset}+384)]
    ldp q26, q27, [x16, #({q_offset}+416)]
    ldp q28, q29, [x16, #({q_offset}+448)]
    ldp q30, q31, [x16, #({q_offset}+480)]
    ldp x0, x1, [x16, #0]
    ldp x2, x3, [x16, #16]
    ldp x4, x5, [x16, #32]
    ldp x6, x7, [x16, #48]
    ldp x8, x9, [x16, #64]
    ldp x10, x11, [x16, #80]
    ldp x12, x13, [x16, #96]
    ldp x14, x15, [x16, #112]
    ldr x17, [x16, #136]
    ldp x18, x19, [x16, #144]
    ldp x20, x21, [x16, #160]
    ldp x22, x23, [x16, #176]
    ldp x24, x25, [x16, #192]
    ldp x26, x27, [x16, #208]
    ldp x28, x29, [x16, #224]
    ldr x30, [x16, #240]
    ldr x16, [x16, #128]
    eret


// Allocated roots can include x16 and the frame below SP. Use the exception
// stack for capture so return does not overwrite still-live recovery spills.
.global enter_allocated
enter_allocated:
    msr spsel, #1
    b resume_exception

// The dispatcher, copied by the resident into the code area (`cache::DISPATCH`) so that computed exits reach it with
// one `b`; it runs from there, never here. Its first two words, the hash of the L1 set index (`cache::l1_set_of`: RIP
// bits 14:0 folded with 29:15 and 44:30; `cache::L1_HASH_WORDS`), are the form the bound dispatcher slots copy
// (`cache::write_slot`: each probes its context's data table, `cache::DL1`, inserting the set into the table's base);
// entered itself, it falls through to the `svc #MISS` (`cache::DISPATCH_MISS`, the last word), which enters the resident
// with x0 = the next guest RIP. Uses only x0-x2 (FEX's temporaries at a block boundary) and keeps NZCV: no flag-setting
// instruction.
.global dispatch_template
.global dispatch_template_end
dispatch_template:
    eor x1, x0, x0, lsr #15
    eor x1, x1, x0, lsr #30
    nop
    nop
    svc #{svc_miss}
dispatch_template_end:
