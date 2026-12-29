//! SSE state the resident owns (I5a): XMM0..XMM15 and MXCSR in the bank ([`Cpu::xmm`], [`Cpu::mxcsr`]), moved into and out of
//! FEX's static vector registers v16..v31 and FPCR/FPSR at every block entry and resident entry; LDMXCSR/STMXCSR as
//! transactions; the gating of every SSE form (SDM Vol.2 2.5, exception classes 1-5 and 7: #UD with CR0.EM or without
//! CR4.OSFXSR, then #NM with CR0.TS). Translated SSE forms are gated at translation time (the host's `--sse-gated` cut, which
//! arrives here as [`system::SSE_GATED`]): the gating bits are part of `Cpu::code_context`, so a block is never found
//! under other controls than it was made under (K1: control changes keep the code). Obligation on every path that changes
//! CR0.EM, CR0.TS or CR4.OSFXSR (MOV CR0/CR4 today; INIT/SIPI, CLTS, LMSW and task switches if ever added, host edits of
//! the bank): the next lookup must use the new context (it is computed from the bank at every lookup), or flush. Every MXCSR exception
//! flag, DE included, comes from FPSR (`mxcsr_flags`: IDC is DE unless DAZ). Unmasked SIMD exceptions (I5c): blocks made
//! under an MXCSR with a mask clear (part of `Cpu::code_context`) check each floating-point instruction's flags before it
//! commits anything; a hit reaches [`exception`] (#XM, or #UD without OSXMMEXCPT), a pass moves its flags into the SIMD flag
//! byte (banked here). FP trap enables (AFP accurate plan chunks 3 and 4): IOE always and UFE wherever FZ = 0, in accurate mode without AFP ([`fpcr_run`]), handled by `fp`;
//! otherwise FPCR is built from MXCSR without them.
use super::segments::{Exception, address, linear};
use super::*;

const NM: Exception = [7, 0, 0];

/// The XMM registers generated code holds: all 16, or XMM0..XMM7 in 32-bit code (M2 task 3a: v24..v31 are its
/// compiler's scratch registers, entered zero and never banked).
pub(super) fn held(c: &Cpu) -> usize {
    if c.code_mode() == Some(CodeMode::Bits64) { 16 } else { 8 }
}
/// XMM and MXCSR into the frame generated code is entered with: v16..v31, FPCR from MXCSR, FPSR clear.
pub(super) fn fill(f: &mut NativeFrame, c: &Cpu, is_step: bool) {
    let held = held(c);
    each_register(|i| {
        let x = c.xmm[i];
        f.q[XMM_VREG + i] = if i < held { (u128::from(x[0]) | u128::from(x[1]) << 64).to_le_bytes() } else { [0; 16] };
    });
    if !is_step && trap_flags_mode(c) {
        // SAFETY: the frame page is mapped EL1 read/write at FRAME_VA; x87 flag/shadow fields lie inside it.
        unsafe {
            let x87_exc = u64::from((FRAME_VA as *const u32).byte_add(frame::X87_EXCEPTIONS as usize).read_volatile());
            let x87_ie = u64::from((FRAME_VA as *const u8).add(frame::X87_IE as usize).read_volatile()) & 1;
            let x87_pe = (u64::from((FRAME_VA as *const u8).add(frame::X87_PE as usize).read_volatile()) & 1) << 4;
            let x87_set = (x87_exc | x87_ie | x87_pe) & 0x1f;
            let x87_fpcr = x87_fpcr_trap(c.fcw, x87_set);
            let sse_fpcr = sse_fpcr_trap(c.mxcsr);
            (FRAME_VA as *mut u32).byte_add(frame::X87_FPCR_TARGET as usize).write_volatile(x87_fpcr);
            (FRAME_VA as *mut u32).byte_add(frame::CUR_FPCR as usize).write_volatile(sse_fpcr);
            (FRAME_VA as *mut u32).byte_add(frame::SSE_FPCR_TARGET as usize).write_volatile(sse_fpcr);
            f.fpcr = u64::from(sse_fpcr);
        }
    } else {
        f.fpcr = fpcr_run(c.mxcsr, c.no_afp != 0, c.accurate_fp);
    }
    f.fpsr = 0;
}
/// XMM from v16..v31 and the exception flags FPSR accumulated since the entry into the bank, with (I5c) those checked
/// instructions moved into the SIMD flag byte.
pub(super) fn bank(c: &mut Cpu, f: &NativeFrame, fp_trap_flags: bool) {
    let held = held(c);
    each_register(|i| {
        if i < held {
            let v = u128::from_le_bytes(f.q[XMM_VREG + i]);
            c.xmm[i] = [v as u64, (v >> 64) as u64];
        }
    });
    // SAFETY: the frame page is mapped EL1 read/write at FRAME_VA; the field lies inside it.
    let before = c.mxcsr;
    let mxcsr = unsafe { (FRAME_VA as *const u32).byte_add(frame::MXCSR as usize).read_volatile() };
    if fp_trap_flags {
        c.mxcsr = (c.mxcsr & !0x3f) | u64::from(mxcsr & 0x3f);
        if c.mxcsr != before {
            crate::cache::control().fast_sys.armed = 0;
        }
        return;
    }
    // M2 task 4: inside an x87 run ([`frame::X87_RUN`]) FPSR holds the run's x87 flags, which go into the x87 exception
    // word here ([`super::x87::fold_run`]); MXCSR's flags up to the run are in the SIMD flag byte.
    let run = unsafe { (FRAME_VA as *const u8).add(frame::X87_RUN as usize).read_volatile() } != 0;
    if run {
        super::x87::fold_run(f.fpsr);
    }
    c.mxcsr = (c.mxcsr & !0x3f)
        | u64::from(mxcsr & 0x3f)
        | mxcsr_flags(if run { 0 } else { f.fpsr } | checked(), c.mxcsr, c.no_afp != 0);
    if c.mxcsr != before {
        crate::cache::control().fast_sys.armed = 0;
    }
}
/// I5c: the SIMD flag byte (FPSR order): the flags of the instructions checked for unmasked SIMD exceptions since the entry.
fn checked() -> u64 {
    // SAFETY: the frame page is mapped EL1 read/write at FRAME_VA; the byte lies inside it.
    unsafe {
        u64::from(
            (FRAME_VA as *const u8)
                .add(frame::SIMD_FLAGS as usize)
                .read_volatile(),
        )
    }
}

/// I5c: an SSE/AVX instruction's check found an unmasked SIMD exception (its stub; SDM Vol.1 11.5.3, Vol.3 events 19 and 6):
/// the bank holds the state before the instruction, `raised` its operation's FPSR flags. MXCSR gets the flags the SDM's
/// precedence leaves ([`simd_fault_flags`]), then #XM, or #UD without CR4.OSXMMEXCPT. The destination is unchanged.
pub(super) fn exception(c: &mut Cpu, before: u64, raised: u64) -> Exception {
    c.mxcsr = before | mxcsr_flags(checked() | simd_fault_flags(raised, before), before, c.no_afp != 0);
    if c.mxcsr != before {
        crate::cache::control().fast_sys.armed = 0;
    }
    if c.cr4 & CR4_OSXMMEXCPT != 0 {
        [19, 0, 0]
    } else {
        UD
    }
}

/// #UD or #NM for an SSE instruction under `c`'s controls (#UD first: SDM Vol.2 2.5, the SIMD exception classes: CR0.EM,
/// CR4.OSFXSR, then CR0.TS).
fn gate(c: &Cpu) -> Result<(), Exception> {
    if c.cr0 & CR0_EM != 0 || c.cr4 & CR4_OSFXSR == 0 {
        return Err(UD);
    }
    if c.cr0 & CR0_TS != 0 {
        return Err(NM);
    }
    Ok(())
}

/// LDMXCSR, STMXCSR and a gated SSE instruction (any CPL; LOCK is #UD before this): the gating exception, then the m32
/// operand at the CPL (#SS(0) or #GP(0) for a non-canonical one by its class, `segments::noncanonical`; #PF), then for LDMXCSR #GP(0)
/// for a 1 in a reserved bit (31:16, MXCSR_MASK = FFFFH; SDM Vol.2 LDMXCSR). `Ok`: committed.
pub(super) fn transaction(s: &mut State, i: System) -> Result<(), Exception> {
    // I8: VLDMXCSR/VSTMXCSR are gated as VEX forms (OSXSAVE, XCR0, TS), at translation time: not by CR0.EM or CR4.OSFXSR.
    let vex = matches!(i.kind, system::VLDMXCSR | system::VSTMXCSR);
    if !vex {
        gate(&s.cpu)?;
    }
    if i.kind == system::SSE_GATED {
        // The host cut it as gated under these very controls.
        halt(s, stop::BAD_REPLY)
    }
    let load = matches!(i.kind, system::LDMXCSR | system::VLDMXCSR);
    let va = address(&s.cpu, &i, 4, !load)?;
    let noncanonical = super::segments::operand_range(&i);
    if load {
        let mut buf = [0; 4];
        linear(s, va, &mut buf, false, false, noncanonical)?;
        let value = u64::from(u32::from_le_bytes(buf));
        if value & !MXCSR_MASK != 0 {
            return Err(GP);
        }
        // I5c: new masks re-key the code (`Cpu::code_context`); a flag set with its mask clear raises nothing until an
        // instruction raises it again (SDM Vol.3 event 19).
        s.cpu.mxcsr = value;
    } else {
        let mut buf = (s.cpu.mxcsr as u32).to_le_bytes();
        linear(s, va, &mut buf, true, false, noncanonical)?;
    }
    Ok(())
}
