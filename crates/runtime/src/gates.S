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
    b exception_capture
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
