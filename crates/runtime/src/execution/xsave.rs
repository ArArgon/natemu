//! FXSAVE/FXRSTOR, XSAVE/XRSTOR, XSAVEOPT, XSAVEC and XGETBV/XSETBV (I5b; SDM Vol.1 10.5 and 13, Vol.2 each instruction), as
//! the profile advertises them (CPU 16): XSAVE with XCR0 ⊆ x87 | SSE | AVX (CPUID.0DH.0:EAX = 7); since November 3 XSAVEOPT and
//! the compaction extensions (CPUID.0DH.1:EAX = 3: XSAVEC, the compacted form of XRSTOR); no XGETBV with ECX = 1, XSAVES or
//! XRSTORS (#UD by the host's decode). XSAVEOPT is XSAVE's transaction (the host decodes it so): XINUSE and XMODIFIED are all
//! ones (a processor that does not implement the init and modified optimizations "implicitly maintains" them so, Vol.1 13.6,
//! 13.8.3), so it saves every component of RFBM and sets those XSTATE_BV bits, exactly XSAVE (MXCSR with RFBM[1] or RFBM[2]
//! for both, 13.9). XSAVEC (13.10) applies real XINUSE init-state checks: `save = RFBM & XINUSE`, storing only active
//! component bytes (MXCSR/MXCSR_MASK only for `save[1]`, AVX at 576 for `save[2]`, CPUID.0DH.2:ECX[1] = 0),
//! XSTATE_BV := `save` and XCOMP_BV := 2^63 | RFBM, and no other header byte; it does not read XSTATE_BV. The images:
//! - legacy region (FXSAVE's 512 bytes, XSAVE's first 512): FCW, FSW, the abridged tag byte (byte 5 0), FOP/FIP/FCS/FDP/FDS 0
//!   (not modelled, plan I6 deviation 8: so FXSAVE and REX.W's FXSAVE64 store the same bytes), MXCSR, MXCSR_MASK FFFFH,
//!   ST0..ST7 as 80-bit values widened exactly from the doubles at 32 + 16i (bytes 10..15 of each slot 0), XMM0..15 at 160;
//!   bytes 416..511 are never written (464..511 are software's, SDM; 416..463 reserved, as QEMU);
//! - XSAVE header at 512 (XSTATE_BV, XCOMP_BV) and YMM_Hi128 at 576 (CPUID.0DH.2: 256 bytes), kept in the guest-state page
//!   where FEX keeps it ([`frame::AVX_HIGH`]): zero until an XRSTOR loads it, since no AVX form runs yet (I8).
//!
//! Choices the SDM leaves open: misalignment (16 bytes FX*, 64 bytes X*) is #GP(0), never #AC ("in all implementations
//! where #AC is not signaled, a #GP is signaled in its place"), checked before the operand's canonical form and its walk;
//! FXSAVE/FXRSTOR save and restore XMM and MXCSR whatever CR4.OSFXSR ("may not ... implementation dependent"; QEMU skips
//! them); for XSAVE and XSAVEOPT, XINUSE is all ones (a processor may track any component as in use), so they set
//! XSTATE_BV[i] for every i in RFBM, while XSAVEC checks each component's exact initial configuration (Vol.1 13.6, 13.10).
//! Gating: FX* #NM with CR0.TS or CR0.EM; X* and XGETBV/XSETBV #UD without CR4.OSXSAVE, then X* #NM with CR0.TS
//! (QEMU 11.1.2 raises no #NM for them). Every transaction is precise: all bytes it reads are read and every page it writes is walked
//! for write before any state or memory changes (a #PF or #GP leaves both as they were). I5c: an FCW or MXCSR with masks
//! clear re-keys the code (`Cpu::code_context`); FXRSTOR/XRSTOR, like FXSAVE/XSAVE, ignore a pending x87 exception (SDM
//! Vol.3 event 16), and an unmasked flag they load is pending for the next waiting x87 instruction.
use super::segments::{Exception, address, linear, operand_range, span::Span};
use super::*;

use natemu_abi::x87::{f80_int, from_f80, int_f80, to_f80};

const NM: Exception = [7, 0, 0];
/// The legacy region bytes the processor writes, the XSAVE header and the AVX component (offset and size, CPUID.0DH.2).
const LEGACY: usize = 416;
const HEADER: usize = 512;
const AVX: usize = 576;
const AREA: usize = AVX + 256;
const COMPACTED: u64 = 1 << 63;
/// CPUID.(EAX=0DH,ECX=1):EAX.XSAVEC[1] of the generated profile: the compacted form of XRSTOR is #GP(0) without it.
const XSAVEC: bool = {
    let (mut k, mut on) = (0, false);
    while k < cpu_profile::CPUID.len() {
        let (leaf, sub, regs) = cpu_profile::CPUID[k];
        on |= leaf == 0xd && sub == 1 && regs[0] & 2 != 0;
        k += 1;
    }
    on
};

/// Exact x87 init-state check (SDM Vol.1 13.6): FCW 037FH, FSW 0, abridged FTW 0, all 8 physical MM registers exact 0u64.
pub(super) fn x87_in_init(fcw: u64) -> bool {
    fcw == FCW_INIT
        && x87::abridged() == 0
        && x87::fsw(fcw) == 0
        && (0..8).all(|r| x87::mm(r) == 0)
}

/// Exact AVX upper-half init-state check: all 16 YMM_Hi128 slots (32 qwords in `FRAME_VA + AVX_HIGH`) are zero.
pub(super) fn avx_in_init() -> bool {
    let mut acc = 0u64;
    for q in 0..32usize {
        acc |= ymm_hi(q);
    }
    acc == 0
}

/// Exact SSE init-state check on banked `Cpu` state: MXCSR 1F80H and all 16 XMM registers zero.
fn cpu_sse_in_init(c: &Cpu) -> bool {
    c.mxcsr == MXCSR_RESET && c.xmm.iter().all(|x| (x[0] | x[1]) == 0)
}

/// Whether all 16 live XMM registers in `frame_ptr` (`q[16..32]`) are zero.
unsafe fn frame_xmm_all_zero(frame_ptr: *const NativeFrame) -> bool {
    let mut acc = 0u128;
    for r in 0..16usize {
        acc |= u128::from_ne_bytes(unsafe { (*frame_ptr).q[XMM_VREG + r] });
    }
    acc == 0
}

/// Executes FXSAVE ..= XSETBV (any CPL but XSETBV's; LOCK is #UD before this). `Ok`: committed, RIP moves past it.
#[inline(never)]
pub(super) fn transaction(s: &mut State, i: System) -> Result<(), Exception> {
    let (cr0, cr4, xcr0, cpl) = (s.cpu.cr0, s.cpu.cr4, s.cpu.xcr0, s.cpu.cpl);
    let [rax, rcx, rdx] = [s.cpu.gpr[0], s.cpu.gpr[1], s.cpu.gpr[2]];
    let fx = matches!(i.kind, system::FXSAVE | system::FXRSTOR);
    if !fx && cr4 & CR4_OSXSAVE == 0 {
        return Err(UD);
    }
    if matches!(i.kind, system::FXSAVE..=system::XRSTOR | system::XSAVEC)
        && cr0 & if fx { CR0_TS | CR0_EM } else { CR0_TS } != 0
    {
        return Err(NM);
    }
    let rfbm = xcr0 & (rdx << 32 | rax & 0xffff_ffff);
    // M2 task 3b: 32-bit code has XMM0..7 (SDM Vol.1 10.5.1, 13.5.2: the XMM8..15 fields and YMM8..15's upper halves are
    // neither stored nor loaded outside 64-bit mode; the bank keeps the 64-bit side's): the SSE part ends at `xmm_end`,
    // the AVX part at `avx_end`.
    let xmms = super::sse::held(&s.cpu);
    let (xmm_end, avx_end) = (160 + 16 * xmms, AVX + 16 * xmms);
    // FX* and XSAVE check the entire architectural area, including slots this mode does not transfer.
    let operand = if fx { 512 } else if xcr0 & 4 != 0 { AREA } else { AVX };
    let nc = operand_range(&i);
    let va = if i.memory == 1 {
        let write = matches!(i.kind, system::FXSAVE | system::XSAVE | system::XSAVEC);
        let va = address(&s.cpu, &i, operand as u64, write)?;
        if va & if fx { 15 } else { 63 } != 0 {
            return Err(GP);
        }
        if xmms == 8 && nc.outside(&s.cpu, va, operand as u64) {
            return Err(nc.fault());
        }
        va
    } else {
        0
    };
    // The canonical check (#GP(0), or #SS(0) for an SS-class reference; a range wrapping past 2^64 is non-canonical) is
    // made on each range below before its walk, by `linear` and `pages`: FX* bytes 0..415, XSAVE the span from its first
    // to its last stored byte, XRSTOR first the base through the header's 64 bytes (the base checked though only the header
    // is read then), then each part it restores.
    let mut img = [0u8; AREA];
    let word = |img: &[u8], at: usize| u64::from_le_bytes(img[at..at + 8].try_into().unwrap());
    match i.kind {
        system::FXSAVE => {
            legacy(&s.cpu, &mut img);
            linear(s, va, &mut img[..xmm_end], true, false, nc)?;
        }
        system::FXRSTOR => {
            linear(s, va, &mut img[..xmm_end], false, false, nc)?;
            let mxcsr = mxcsr(&img)?;
            load_x87(s, &img);
            s.cpu.mxcsr = mxcsr;
            load_xmm(&mut s.cpu, Some(&img), xmms);
        }
        system::XSAVE | system::XSAVEC => {
            let compact = i.kind == system::XSAVEC;
            let save = if compact {
                let x87_used = rfbm & 1 != 0 && !x87_in_init(s.cpu.fcw);
                let sse_used = rfbm & 2 != 0 && !cpu_sse_in_init(&s.cpu);
                let avx_used = rfbm & 4 != 0 && !avx_in_init();
                u64::from(x87_used) | (u64::from(sse_used) << 1) | (u64::from(avx_used) << 2)
            } else {
                rfbm
            };
            let x87 = save & 1 != 0;
            let sse = save & 2 != 0;
            let mx = save & if compact { 2 } else { 6 } != 0;
            let avx = save & 4 != 0;
            let header_end = HEADER + if compact { 16 } else { 8 };
            if x87 || mx || sse {
                legacy(&s.cpu, &mut img);
            }
            if avx {
                for q in 0..2 * xmms {
                    img[AVX + 8 * q..AVX + 8 * q + 8].copy_from_slice(&ymm_hi(q).to_le_bytes());
                }
            }
            // The parts selected (for XSAVE: RFBM; for XSAVEC: RFBM & XINUSE; MXCSR/MXCSR_MASK with SSE or, for XSAVE,
            // AVX), then XSTATE_BV (and XSAVEC's XCOMP_BV).
            let parts: [(bool, usize, usize); 6] = [
                (x87, 0, 24),
                (x87, 32, 160),
                (mx, 24, 32),
                (sse, 160, xmm_end),
                (true, HEADER, header_end),
                (avx, AVX, avx_end),
            ];
            let lo = if x87 { 0 } else if mx { 24 } else { HEADER };
            let hi = if avx { avx_end } else { header_end };
            if nc.outside(&s.cpu, va, hi as u64) {
                return Err(nc.fault());
            }
            // Every page the stores reach (both ends of [lo, hi) are stored, so each page in it is) walked for write first;
            // as `linear`, nothing is written unless all of it is guest RAM (M3: a device page stops first).
            let span = Span::walk(s, va.wrapping_add(lo as u64), hi - lo, true, nc)?;
            span.check_backing(s, 0, hi - lo, false);
            let bv = if compact {
                img[HEADER + 8..HEADER + 16].copy_from_slice(&(COMPACTED | rfbm).to_le_bytes());
                save
            } else {
                span.copy_held(s, HEADER - lo, &mut img[HEADER..HEADER + 8], false);
                word(&img, HEADER) | rfbm
            };
            img[HEADER..HEADER + 8].copy_from_slice(&bv.to_le_bytes());
            for &(on, from, to) in &parts {
                if on {
                    span.copy_held(s, from - lo, &mut img[from..to], true);
                }
            }
        }
        system::XRSTOR => {
            // The header (all 64 bytes, in one page with the 64-byte alignment) is read first, but its canonical
            // check starts at the area's base: a non-canonical base is #GP/#SS before a #PF on the header's page.
            if nc.outside(&s.cpu, va, HEADER as u64 + 64) {
                return Err(nc.fault());
            }
            let header = Span::walk(s, va.wrapping_add(HEADER as u64), AVX - HEADER, false, nc)?;
            header.copy_held(s, 0, &mut img[HEADER..AVX], false);
            let (bv, comp, reserved) = (
                word(&img, HEADER),
                word(&img, HEADER + 8),
                word(&img, HEADER + 16),
            );
            let compact = comp & COMPACTED != 0;
            // Standard form (13.8.1): XSTATE_BV within XCR0, header bytes 23:8 zero (24..63 not checked). Compacted form
            // (13.8.2; #GP without XSAVEC): XCOMP_BV[62:0] within XCR0, XSTATE_BV within XCOMP_BV[62:0], bytes 63:16 zero.
            // XSTATE_BV[63] (a reserved bit; the SDM's "including bit 63" read literally lets it pass, since XCOMP_BV[63] is
            // set) is #GP(0), as on the reference AMD machine (gen_xsave.py's probe).
            if if compact {
                !XSAVEC
                    || comp & !COMPACTED & !xcr0 != 0
                    || bv & !(comp & !COMPACTED) != 0
                    || img[HEADER + 16..AVX].iter().any(|&b| b != 0)
            } else {
                bv & !xcr0 != 0 || comp != 0 || reserved != 0
            } {
                return Err(GP);
            }
            // Compacted: a component of RFBM outside XCOMP_BV is initialized (FORCE_INIT); AVX, the only extended one, is
            // at 576 when XCOMP_BV has it. MXCSR is SSE state there: loaded with it, else 1F80H when SSE is initialized
            // (RFBM[2] plays no part); the standard form loads it for RFBM[1] or RFBM[2] whatever XSTATE_BV.
            let restore = rfbm & bv & if compact { comp } else { !0 };
            let mx = if compact {
                restore & 2 != 0
            } else {
                rfbm & 6 != 0
            };
            let lo = if restore & 1 != 0 {
                0
            } else if mx {
                24
            } else {
                LEGACY
            };
            let hi = if restore & 2 != 0 {
                xmm_end
            } else if restore & 1 != 0 {
                160
            } else if mx {
                32
            } else {
                LEGACY
            };
            // The header walk set A and holds its page against split locks. If the whole image fits,
            // all reads are aligned and canonical on that page. Still read only the selected ranges, in order.
            let image = header.same_ram_page(va, avx_end);
            let mut read = |from: usize, to: usize| {
                let buf = &mut img[from..to];
                if let Some(span) = &image {
                    span.copy_held(s, from, buf, false);
                    Ok(())
                } else {
                    linear(s, va.wrapping_add(from as u64), buf, false, false, nc)
                }
            };
            if lo < hi {
                read(lo, hi)?;
            }
            if restore & 4 != 0 {
                read(AVX, avx_end)?;
            }
            let mxcsr = if mx {
                Some(mxcsr(&img)?)
            } else if compact && rfbm & 2 != 0 {
                Some(MXCSR_RESET)
            } else {
                None
            };
            if restore & 1 != 0 {
                load_x87(s, &img);
            } else if rfbm & 1 != 0 {
                x87::forget_integer();
                if !x87_in_init(s.cpu.fcw) {
                    // The x87 initial configuration (SDM Vol.1 13.6): FCW 037FH, FSW 0, every tag empty, ST0..7 zero.
                    s.cpu.fcw = FCW_INIT;
                    x87::set_fsw(0);
                    x87::set_abridged(0);
                    (0..8).for_each(|r| x87::set_mm(r, 0));
                }
            }
            if let Some(m) = mxcsr {
                s.cpu.mxcsr = m;
            }
            if rfbm & 2 != 0 {
                if restore & 2 != 0 {
                    load_xmm(&mut s.cpu, Some(&img[..]), xmms);
                } else if !s.cpu.xmm[..xmms].iter().all(|x| (x[0] | x[1]) == 0) {
                    load_xmm(&mut s.cpu, None, xmms);
                }
            }
            if rfbm & 4 != 0 {
                if restore & 4 != 0 {
                    (0..2 * xmms).for_each(|q| set_ymm_hi(q, word(&img, AVX + 8 * q)));
                } else if !avx_in_init() {
                    (0..2 * xmms).for_each(|q| set_ymm_hi(q, 0));
                }
            }
        }
        system::XGETBV => {
            // XCR0 only: ECX = 1 needs CPUID.(EAX=0DH,ECX=1):EAX.XG1, which the profile does not advertise.
            if rcx as u32 != 0 {
                return Err(GP);
            }
            (s.cpu.gpr[0], s.cpu.gpr[2]) = (xcr0 & 0xffff_ffff, xcr0 >> 32);
        }
        system::XSETBV => {
            // CPL 0; ECX = 0 (XCR0); EDX:EAX one of the profile's values (bit 0 set, bit 2 only with bit 1, no bit outside
            // CPUID.0DH.0:EDX:EAX). XCR0 gates nothing at translation time yet: AVX forms are refused (I8 keys code by it).
            let value = (rdx & 0xffff_ffff) << 32 | rax & 0xffff_ffff;
            if cpl != 0 || rcx as u32 != 0 || !cpu_profile::XCR0_VALID.contains(&value) {
                return Err(GP);
            }
            s.cpu.xcr0 = value;
        }
        _ => halt(s, stop::BAD_REPLY),
    }
    Ok(())
}

/// Quadword `q` (0..32) of YMM_Hi128 in the guest-state page ([`frame::AVX_HIGH`]), and its write.
pub(super) fn ymm_hi(q: usize) -> u64 {
    // SAFETY: FRAME_VA maps the vCPU's frame page; AVX_HIGH + 256 lies inside it.
    unsafe {
        (FRAME_VA as *const u64)
            .byte_add(frame::AVX_HIGH as usize + 8 * (q & 31))
            .read_volatile()
    }
}
pub(super) fn set_ymm_hi(q: usize, v: u64) {
    // SAFETY: as in ymm_hi.
    unsafe {
        (FRAME_VA as *mut u64)
            .byte_add(frame::AVX_HIGH as usize + 8 * (q & 31))
            .write_volatile(v)
    }
}

/// The legacy region's first 416 bytes for `c` and the x87 state in the page.
fn legacy(c: &Cpu, img: &mut [u8]) {
    img[0..2].copy_from_slice(&(c.fcw as u16).to_le_bytes());
    img[2..4].copy_from_slice(&(x87::fsw(c.fcw) as u16).to_le_bytes());
    img[4] = x87::abridged() as u8;
    img[24..28].copy_from_slice(&(c.mxcsr as u32).to_le_bytes());
    img[28..32].copy_from_slice(&(MXCSR_MASK as u32).to_le_bytes());
    let top = x87::top();
    // M2 task 4: ST(0) standing for a kept integer is saved as that integer ([`x87::restored_integer`]).
    let kept = x87::kept_integer(c.cr3 & !(1 << 63)).filter(|&i| i != 0);
    for k in 0..8 {
        let (mant, se) = match kept {
            Some(i) if k == 0 => int_f80(i),
            _ => to_f80(x87::mm(top + k)),
        };
        let at = 32 + 16 * k as usize;
        img[at..at + 8].copy_from_slice(&mant.to_le_bytes());
        img[at + 8..at + 10].copy_from_slice(&se.to_le_bytes());
    }
    for (r, x) in c.xmm.iter().enumerate() {
        img[160 + 16 * r..168 + 16 * r].copy_from_slice(&x[0].to_le_bytes());
        img[168 + 16 * r..176 + 16 * r].copy_from_slice(&x[1].to_le_bytes());
    }
}
/// The image's MXCSR: #GP(0) for a 1 in a bit MXCSR_MASK clears.
fn mxcsr(img: &[u8]) -> Result<u64, Exception> {
    let m = u64::from(u32::from_le_bytes(img[24..28].try_into().unwrap()));
    if m & !MXCSR_MASK != 0 { Err(GP) } else { Ok(m) }
}
/// FCW, FSW, the abridged tags and ST0..7 (rounded to doubles by the new FCW.RC: the reduced-precision deviation).
fn load_x87(s: &mut State, img: &[u8]) {
    let fcw = u64::from(u16::from_le_bytes([img[0], img[1]]));
    let fsw = u64::from(u16::from_le_bytes([img[2], img[3]]));
    s.cpu.fcw = fcw;
    x87::set_fsw(fsw);
    x87::set_abridged(u64::from(img[4]));
    for k in 0..8 {
        let at = 32 + 16 * k as usize;
        let mant = u64::from_le_bytes(img[at..at + 8].try_into().unwrap());
        x87::set_mm(
            (fsw >> 11) + k,
            from_f80(
                mant,
                u16::from_le_bytes([img[at + 8], img[at + 9]]),
                fcw >> 10 & 3,
            ),
        );
    }
    // M2 task 4: ST(0) an integer that no double holds (and not empty) is kept for a FISTP m64 ([`x87::restored_integer`]).
    let st0 = f80_int(
        u64::from_le_bytes(img[32..40].try_into().unwrap()),
        u16::from_le_bytes([img[40], img[41]]),
    );
    // (Only a restore at CPL 0, the kernel's before it returns to the task: one a program makes itself has no return to
    // bind the entry to, and an interrupt's would bind it to wherever the program then is.)
    if let Some(i) = st0.filter(|_| s.cpu.cpl == 0 && img[4] >> (fsw >> 11 & 7) & 1 != 0) {
        x87::restored_integer(i);
    }
}
/// XMM0..`n` from the image, or zero (their initial configuration).
fn load_xmm(c: &mut Cpu, img: Option<&[u8]>, n: usize) {
    for (r, x) in c.xmm.iter_mut().enumerate().take(n) {
        let q =
            |at: usize| img.map_or(0, |b| u64::from_le_bytes(b[at..at + 8].try_into().unwrap()));
        *x = [q(160 + 16 * r), q(168 + 16 * r)];
    }
}

/// Zero-copy direct-RAM in-frame 64-bit `XSAVE`/`XSAVEOPT` (`compact = false`) and `XSAVEC` (`compact = true`).
/// Returns `false` (leaving all state and memory untouched) if any guard declines to `sys_commit`.
#[inline(never)]
pub(super) unsafe fn try_frame_xsave(
    frame_ptr: *mut NativeFrame,
    s: &mut State,
    rip: u64,
    i: &System,
    compact: bool,
) -> bool {
    if s.fp_trap_flags != 0
        || i.memory == 0
        || i.prefixes & system::ADDRESS16 != 0
        || s.cpu.cr4 & CR4_OSXSAVE == 0
        || s.cpu.cr0 & CR0_TS != 0
        || cache::control().ram_ipa == 0
    {
        return false;
    }
    if unsafe { (FRAME_VA as *const u8).add(frame::X87_RUN as usize).read_volatile() } != 0 {
        return false;
    }
    let Some(va) = (unsafe { super::frame_ea(frame_ptr, s, rip, i) }) else {
        return false;
    };
    let xcr0 = s.cpu.xcr0;
    let operand = if xcr0 & 4 != 0 { AREA } else { AVX };
    let page_off = (va & 4095) as usize;
    if va & 63 != 0
        || segments::outside(&s.cpu, va, operand as u64)
        || page_off > 4096 - operand
    {
        return false;
    }
    let desc = tables::descriptor(s.cpu.cpl, va);
    if (desc & (shadow::PAGE | shadow::READ_ONLY | (7 << 2))) != shadow::PAGE {
        return false;
    }
    let ipa = desc & 0x0000_ffff_ffff_f000;
    let Some(page_pa) = ipa.checked_sub(cache::control().ram_ipa) else {
        return false;
    };
    if cache::split_held(page_pa) || cache::translated(page_pa) {
        return false;
    }
    let Some(page_ptr) = guest_ram().range(page_pa, 4096) else {
        return false;
    };
    let (rax, rdx) = unsafe { ((*frame_ptr).x[SRA[0] as usize], (*frame_ptr).x[SRA[2] as usize]) };
    let rfbm = xcr0 & ((rdx << 32) | (rax & 0xffff_ffff));
    // Live FP state from the frame and guest-state page (X87_RUN == 0 and fp_trap_flags == 0).
    let frame_fcw = unsafe {
        (FRAME_VA as *const u16)
            .byte_add(frame::X87_FCW as usize)
            .read_volatile()
    };
    let live_fcw = (s.cpu.fcw & FCW_MASKS) | (u64::from(frame_fcw) & !FCW_MASKS);
    let frame_mxcsr = unsafe {
        (FRAME_VA as *const u32)
            .byte_add(frame::MXCSR as usize)
            .read_volatile()
    };
    let simd_flags = unsafe {
        u64::from(
            (FRAME_VA as *const u8)
                .add(frame::SIMD_FLAGS as usize)
                .read_volatile(),
        )
    };
    let fpsr = unsafe { (*frame_ptr).fpsr };
    let live_mxcsr = (s.cpu.mxcsr & !0x3f)
        | u64::from(frame_mxcsr & 0x3f)
        | mxcsr_flags(fpsr | simd_flags, s.cpu.mxcsr, s.cpu.no_afp != 0);

    let save = if compact {
        let save_x87 = rfbm & 1 != 0 && !x87_in_init(live_fcw);
        let save_sse =
            rfbm & 2 != 0 && !(live_mxcsr == MXCSR_RESET && unsafe { frame_xmm_all_zero(frame_ptr) });
        let save_avx = rfbm & 4 != 0 && !avx_in_init();
        u64::from(save_x87) | (u64::from(save_sse) << 1) | (u64::from(save_avx) << 2)
    } else {
        rfbm
    };
    let save_x87 = save & 1 != 0;
    let save_sse = save & 2 != 0;
    let save_mx = save & if compact { 2 } else { 6 } != 0;
    let save_avx = save & 4 != 0;

    // SAFETY: `page_ptr..page_ptr+4096` is verified writable guest RAM and `page_off + operand <= 4096`.
    let dst = unsafe { page_ptr.add(page_off) };
    unsafe {
        if save_x87 {
            (dst as *mut u16).write_unaligned(live_fcw as u16);
            (dst.add(2) as *mut u16).write_unaligned(x87::fsw(live_fcw) as u16);
            dst.add(4).write(x87::abridged() as u8);
            core::ptr::write_bytes(dst.add(5), 0, 19);
            let top = x87::top();
            let kept = x87::kept_integer(s.cpu.cr3 & !(1 << 63)).filter(|&v| v != 0);
            for k in 0..8u64 {
                let (mant, se) = match kept {
                    Some(v) if k == 0 => int_f80(v),
                    _ => to_f80(x87::mm(top + k)),
                };
                let slot = dst.add(32 + 16 * k as usize);
                (slot as *mut u64).write_unaligned(mant);
                (slot.add(8) as *mut u16).write_unaligned(se);
                (slot.add(10) as *mut u16).write_unaligned(0);
                (slot.add(12) as *mut u32).write_unaligned(0);
            }
        }
        if save_mx {
            (dst.add(24) as *mut u32).write_unaligned(live_mxcsr as u32);
            (dst.add(28) as *mut u32).write_unaligned(MXCSR_MASK as u32);
        }
        if save_sse {
            core::ptr::copy_nonoverlapping(
                (&raw const (*frame_ptr).q[XMM_VREG]).cast::<u8>(),
                dst.add(160),
                256,
            );
        }
        if compact {
            (dst.add(HEADER) as *mut u64).write_unaligned(save);
            (dst.add(HEADER + 8) as *mut u64).write_unaligned(COMPACTED | rfbm);
        } else {
            let old_bv = (dst.add(HEADER) as *const u64).read_unaligned();
            (dst.add(HEADER) as *mut u64).write_unaligned(old_bv | rfbm);
        }
        if save_avx {
            for q in 0..32usize {
                (dst.add(AVX + 8 * q) as *mut u64).write_unaligned(ymm_hi(q));
            }
        }
    }
    cache::rechecked(page_pa);
    true
}

/// Zero-copy direct-RAM in-frame 64-bit `XRSTOR` with init-state skip.
/// Validates header, bounds, and `MXCSR_MASK` before mutating any state; returns `false` on any decline.
#[inline(never)]
pub(super) unsafe fn try_frame_xrstor(
    frame_ptr: *mut NativeFrame,
    s: &mut State,
    rip: u64,
    i: &System,
    recheck_context: &mut bool,
) -> bool {
    if s.fp_trap_flags != 0
        || i.memory == 0
        || i.prefixes & system::ADDRESS16 != 0
        || s.cpu.cr4 & CR4_OSXSAVE == 0
        || s.cpu.cr0 & CR0_TS != 0
        || cache::control().ram_ipa == 0
    {
        return false;
    }
    if unsafe { (FRAME_VA as *const u8).add(frame::X87_RUN as usize).read_volatile() } != 0 {
        return false;
    }
    let Some(va) = (unsafe { super::frame_ea(frame_ptr, s, rip, i) }) else {
        return false;
    };
    let xcr0 = s.cpu.xcr0;
    let operand = if xcr0 & 4 != 0 { AREA } else { AVX };
    let page_off = (va & 4095) as usize;
    if va & 63 != 0
        || segments::outside(&s.cpu, va, operand as u64)
        || page_off > 4096 - operand
    {
        return false;
    }
    let desc = tables::descriptor(s.cpu.cpl, va);
    if (desc & (shadow::PAGE | (7 << 2))) != shadow::PAGE {
        return false;
    }
    let ipa = desc & 0x0000_ffff_ffff_f000;
    let Some(page_pa) = ipa.checked_sub(cache::control().ram_ipa) else {
        return false;
    };
    if cache::split_held(page_pa) {
        return false;
    }
    let Some(page_ptr) = guest_ram().range(page_pa, 4096) else {
        return false;
    };
    if cache::control().speculation_barriers != 0 {
        paging::speculation_barrier();
    }
    // SAFETY: `page_ptr..page_ptr+4096` is verified readable guest RAM and `page_off + operand <= 4096`.
    let src = unsafe { page_ptr.add(page_off) };
    let (bv, comp, reserved) = unsafe {
        (
            (src.add(HEADER) as *const u64).read_unaligned(),
            (src.add(HEADER + 8) as *const u64).read_unaligned(),
            (src.add(HEADER + 16) as *const u64).read_unaligned(),
        )
    };
    let compact = comp & COMPACTED != 0;
    if compact {
        if !XSAVEC
            || comp & !COMPACTED & !xcr0 != 0
            || bv & !(comp & !COMPACTED) != 0
        {
            return false;
        }
        let mut any_res = reserved;
        for q in 3..8usize {
            any_res |= unsafe { (src.add(HEADER + 8 * q) as *const u64).read_unaligned() };
        }
        if any_res != 0 {
            return false;
        }
    } else if bv & !xcr0 != 0 || comp != 0 || reserved != 0 {
        return false;
    }

    let (rax, rdx) = unsafe { ((*frame_ptr).x[SRA[0] as usize], (*frame_ptr).x[SRA[2] as usize]) };
    let rfbm = xcr0 & ((rdx << 32) | (rax & 0xffff_ffff));
    let restore = rfbm & bv & if compact { comp } else { !0 };
    let mx = if compact {
        restore & 2 != 0
    } else {
        rfbm & 6 != 0
    };
    let new_mxcsr = if mx {
        let m = u64::from(unsafe { (src.add(24) as *const u32).read_unaligned() });
        if m & !MXCSR_MASK != 0 {
            return false;
        }
        Some(m)
    } else if compact && rfbm & 2 != 0 {
        Some(MXCSR_RESET)
    } else {
        None
    };

    // Validation complete: commit architectural state.
    let (old_fcw, old_mxcsr) = (s.cpu.fcw, s.cpu.mxcsr);
    if restore & 1 != 0 {
        let fcw = u64::from(unsafe { (src as *const u16).read_unaligned() });
        let fsw = u64::from(unsafe { (src.add(2) as *const u16).read_unaligned() });
        let ftw = unsafe { src.add(4).read() };
        s.cpu.fcw = fcw;
        unsafe {
            (FRAME_VA as *mut u16)
                .byte_add(frame::X87_FCW as usize)
                .write_volatile(fcw as u16);
        }
        x87::set_fsw(fsw);
        x87::set_abridged(u64::from(ftw));
        let rc = fcw >> 10 & 3;
        let top = fsw >> 11;
        for k in 0..8u64 {
            let slot = unsafe { src.add(32 + 16 * k as usize) };
            let mant = unsafe { (slot as *const u64).read_unaligned() };
            let se = unsafe { (slot.add(8) as *const u16).read_unaligned() };
            x87::set_mm(top + k, from_f80(mant, se, rc));
        }
        let st0 = f80_int(
            unsafe { (src.add(32) as *const u64).read_unaligned() },
            unsafe { (src.add(40) as *const u16).read_unaligned() },
        );
        if let Some(int) = st0.filter(|_| s.cpu.cpl == 0 && (ftw >> (top & 7)) & 1 != 0) {
            x87::restored_integer(int);
        }
    } else if rfbm & 1 != 0 {
        x87::forget_integer();
        let frame_fcw = unsafe {
            (FRAME_VA as *const u16)
                .byte_add(frame::X87_FCW as usize)
                .read_volatile()
        };
        let live_fcw = (s.cpu.fcw & FCW_MASKS) | (u64::from(frame_fcw) & !FCW_MASKS);
        if !x87_in_init(live_fcw) {
            s.cpu.fcw = FCW_INIT;
            unsafe {
                (FRAME_VA as *mut u16)
                    .byte_add(frame::X87_FCW as usize)
                    .write_volatile(FCW_INIT as u16);
            }
            x87::set_fsw(0);
            x87::set_abridged(0);
            for r in 0..8 {
                x87::set_mm(r, 0);
            }
        } else {
            s.cpu.fcw = FCW_INIT;
            if frame_fcw != FCW_INIT as u16 {
                unsafe {
                    (FRAME_VA as *mut u16)
                        .byte_add(frame::X87_FCW as usize)
                        .write_volatile(FCW_INIT as u16);
                }
            }
        }
    }
    if let Some(m) = new_mxcsr {
        s.cpu.mxcsr = m;
        let fpcr = fpcr_run(m, s.cpu.no_afp != 0, s.cpu.accurate_fp);
        unsafe {
            (FRAME_VA as *mut u32)
                .byte_add(frame::MXCSR as usize)
                .write_volatile(m as u32);
            (*frame_ptr).fpcr = fpcr;
            (*frame_ptr).fpsr = 0;
            (FRAME_VA as *mut u8)
                .add(frame::SIMD_FLAGS as usize)
                .write_volatile(0);
        }
    }
    if rfbm & 2 != 0 {
        if restore & 2 != 0 {
            unsafe {
                core::ptr::copy_nonoverlapping(
                    src.add(160),
                    (&raw mut (*frame_ptr).q[XMM_VREG]).cast::<u8>(),
                    256,
                );
            }
        } else if !unsafe { frame_xmm_all_zero(frame_ptr) } {
            unsafe {
                core::ptr::write_bytes(
                    (&raw mut (*frame_ptr).q[XMM_VREG]).cast::<u8>(),
                    0,
                    256,
                );
            }
        }
    }
    if rfbm & 4 != 0 {
        if restore & 4 != 0 {
            for q in 0..32usize {
                set_ymm_hi(q, unsafe { (src.add(AVX + 8 * q) as *const u64).read_unaligned() });
            }
        } else if !avx_in_init() {
            for q in 0..32usize {
                set_ymm_hi(q, 0);
            }
        }
    }
    if s.cpu.fcw != old_fcw || s.cpu.mxcsr != old_mxcsr {
        *recheck_context = true;
    }
    true
}
