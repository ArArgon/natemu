//! Backward 6-bit flag liveness (`CF, PF, AF, ZF, SF, OF`) over a decoded Tier-0 block.

use super::DecodedInsn;
use super::decode::Insn;

pub const F_CF: u8 = 1 << 0;
pub const F_PF: u8 = 1 << 1;
pub const F_AF: u8 = 1 << 2;
pub const F_ZF: u8 = 1 << 3;
pub const F_SF: u8 = 1 << 4;
pub const F_OF: u8 = 1 << 5;
pub const F_NZCV: u8 = F_CF | F_ZF | F_SF | F_OF;
pub const F_ALL: u8 = F_CF | F_PF | F_AF | F_ZF | F_SF | F_OF;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FlagInfo {
    /// Flags live immediately *after* this instruction completes.
    pub live_out: u8,
}

impl FlagInfo {
    #[inline(always)]
    pub const fn need_cf(self) -> bool {
        self.live_out & F_CF != 0
    }
    #[inline(always)]
    pub const fn need_pf(self) -> bool {
        self.live_out & F_PF != 0
    }
    #[inline(always)]
    pub const fn need_af(self) -> bool {
        self.live_out & F_AF != 0
    }
    #[inline(always)]
    pub const fn need_pf_or_af(self) -> bool {
        self.live_out & (F_PF | F_AF) != 0
    }
    #[inline(always)]
    pub const fn need_nzcv(self) -> bool {
        self.live_out & F_NZCV != 0
    }
}

/// Condition code (`cc & 15`) flag dependencies.
#[inline(always)]
pub const fn cond_reads(cc: u8) -> u8 {
    match (cc >> 1) & 7 {
        0 => F_OF,
        1 => F_CF,
        2 => F_ZF,
        3 => F_CF | F_ZF,
        4 => F_SF,
        5 => F_PF,
        6 => F_SF | F_OF,
        _ => F_ZF | F_SF | F_OF,
    }
}

/// Whether `i` emits a `Site` (memory access, `#DE`, or guarded branch) where `BankSite::bank`
/// can inspect all 6 architectural flags as they stood at instruction start.
#[inline(always)]
pub const fn is_site_barrier(i: &Insn) -> bool {
    (i.mem() && !matches!(i.op, 0x8d | 0x10d | 0x118..=0x11f))
        || matches!(
            i.op,
            0x50..=0x5f
                | 0x68
                | 0x6a
                | 0x8f
                | 0x9c
                | 0xa0..=0xa7
                | 0xaa..=0xaf
                | 0xc2
                | 0xc3
                | 0xc9
                | 0xd7
                | 0xe8
        )
        || (matches!(i.op, 0xf6 | 0xf7) && i.group() >= 6)
        || (i.op == 0xff && i.group() == 6)
}

/// Whether `i` is a control-flow exit (`Jcc`, `LOOPcc`, `JECXZ`/`JRCXZ`, `JMP`, `CALL`, `RET`) whose
/// taken/exit path requires all 6 architectural flags to be valid.
#[inline(always)]
pub const fn is_exit_barrier(i: &Insn) -> bool {
    matches!(
        i.op,
        0x70..=0x7f | 0x180..=0x18f | 0xc2 | 0xc3 | 0xe0..=0xe3 | 0xe8 | 0xe9 | 0xeb
    ) || (i.op == 0xff && matches!(i.group(), 2 | 4))
}

/// Returns `(reads, writes)` bitmasks over `F_*` for `i`'s flag effect.
#[inline(always)]
pub const fn flag_effect(i: &Insn) -> (u8, u8) {
    match i.op {
        0x00..=0x3f => match (i.op >> 3) & 7 {
            2 | 3 => (F_CF, F_ALL), // ADC, SBB
            _ => (0, F_ALL),        // ADD, OR, AND, SUB, XOR, CMP
        },
        0x40..=0x4f => (0, F_PF | F_AF | F_ZF | F_SF | F_OF), // 32-bit INC, DEC preserve CF
        0x69 | 0x6b | 0x1af => (0, F_ALL), // IMUL 2/3-op
        0x70..=0x7f | 0x180..=0x18f => (cond_reads(i.op as u8 & 15), 0),
        0x80 | 0x81 | 0x83 => match i.group() {
            2 | 3 => (F_CF, F_ALL),
            _ => (0, F_ALL),
        },
        0x84 | 0x85 | 0xa8 | 0xa9 => (0, F_ALL), // TEST
        0x9c => (F_ALL, 0),                      // PUSHF
        0x9e => (0, F_CF | F_PF | F_AF | F_ZF | F_SF), // SAHF preserves OF
        0x9f => (F_CF | F_PF | F_AF | F_ZF | F_SF, 0), // LAHF
        0xa6 | 0xa7 | 0xae | 0xaf => (0, 0),     // CMPS/SCAS (site barrier; REP count may be 0)
        0xc0 | 0xc1 | 0xd0 | 0xd1 => {
            let is_byte = i.op & 1 == 0;
            let is_w64 = !is_byte && i.w();
            let is_w16 = !is_byte && !is_w64 && i.opsize;
            let count = if i.op >= 0xd0 {
                1
            } else {
                let mask = if is_w64 { 63 } else { 31 };
                (i.imm as u32) & mask
            };
            if count == 0 {
                (0, 0)
            } else if i.group() < 2 {
                // ROL, ROR: 8/16-bit zero effective count leaves CF/OF unchanged; OF is undefined for count > 1.
                let eff = if is_byte { count % 8 } else if is_w16 { count % 16 } else { count };
                if eff == 0 {
                    (0, 0)
                } else if count == 1 {
                    (0, F_CF | F_OF)
                } else {
                    (0, F_CF)
                }
            } else if i.group() < 4 {
                // RCL, RCR: 8/16-bit zero effective count (% 9 / % 17) leaves CF/OF unchanged; OF is undefined for count > 1.
                let eff = if is_byte { count % 9 } else if is_w16 { count % 17 } else { count };
                if eff == 0 {
                    (0, 0)
                } else if count == 1 {
                    (F_CF, F_CF | F_OF)
                } else {
                    (F_CF, F_CF)
                }
            } else {
                (0, F_ALL) // SHL, SHR, SAR
            }
        }
        // Dynamic CL shifts/rotates keep flags unchanged when CL & mask == 0; RCL/RCR read CF.
        0xd2 | 0xd3 => {
            if matches!(i.group(), 2 | 3) {
                (F_CF, 0)
            } else {
                (0, 0)
            }
        }
        0xe0 | 0xe1 => (F_ZF, 0), // LOOPNE, LOOPE
        0xf5 => (0, 0),           // CMC: preserves liveness (toggles CF if live)
        0xf8 | 0xf9 => (0, F_CF), // CLC, STC
        0xf6 | 0xf7 => match i.group() {
            0 | 1 | 3 | 4 | 5 => (0, F_ALL), // TEST (/0, /1), NEG, MUL, IMUL
            _ => (0, 0),                     // NOT, DIV, IDIV (preserve flags on non-fault)
        },
        0xfe | 0xff if i.group() < 2 => (0, F_PF | F_AF | F_ZF | F_SF | F_OF), // INC, DEC preserve CF
        0x140..=0x14f | 0x190..=0x19f => (cond_reads(i.op as u8 & 15), 0), // CMOVcc, SETcc
        0x1a3 | 0x1ab | 0x1b3 | 0x1bb | 0x1ba => (0, F_CF), // BT, BTS, BTR, BTC
        0x1a4 | 0x1ac => {
            let mask = if i.w() { 63 } else { 31 };
            if (i.imm as u32) & mask == 0 { (0, 0) } else { (0, F_ALL) }
        }
        0x1a5 | 0x1ad => (0, 0), // SHLD/SHRD by CL (count may be 0)
        0x1b0 | 0x1b1 | 0x1c0 | 0x1c1 => (0, F_ALL), // CMPXCHG, XADD
        0x1b8 => (0, F_ALL), // POPCNT
        0x1bc | 0x1bd => {
            if i.rep == 0xf3 {
                (0, F_ALL) // TZCNT, LZCNT
            } else {
                (0, F_ZF) // BSF, BSR
            }
        }
        0x1c7 => (0, F_ZF), // CMPXCHG8B/16B writes ZF only
        _ => (0, 0),
    }
}

use core::mem::MaybeUninit;

/// Maximum instructions scanned ahead on the same 4 KiB page during cross-block flag lookahead.
pub const LOOKAHEAD_MAX_INSNS: usize = 16;

#[inline(always)]
const fn wrap_rip(addr: u64, bits32: bool) -> u64 {
    if bits32 { addr & 0xffff_ffff } else { addr }
}

#[inline(always)]
const fn branch_target(block_rip: u64, dec: &DecodedInsn, bits32: bool) -> u64 {
    let next = wrap_rip(
        block_rip
            .wrapping_add(dec.guest_offset as u64)
            .wrapping_add(dec.insn.len as u64),
        bits32,
    );
    wrap_rip(next.wrapping_add(dec.insn.imm), bits32)
}

/// Scans up to [`LOOKAHEAD_MAX_INSNS`] instructions starting at `start_off` within a single-page slice `page`
/// (never crossing past `page.len().min(4096)`) and returns the bitmask of flags (`F_*`) that may be read
/// or exposed by a fault/exit before being overwritten.
///
/// Exact fault precision: any faulting/site-barrier instruction (memory op, stack op, div, string, etc.),
/// `LOCK`, SSE instruction (may `#NM`/`#UD`), unsupported/system/decode-error instruction, or non-JMP exit
/// stops immediately and preserves all unwritten flags (`F_ALL & !written`).
pub fn lookahead_flags(page: &[u8], start_off: usize, bits32: bool) -> u8 {
    let limit = page.len().min(4096);
    if start_off >= limit {
        return F_ALL;
    }
    let mut off = start_off;
    let mut read_before_write: u8 = 0;
    let mut written: u8 = 0;
    let mut insn = DecodedInsn::EMPTY.insn;

    for _ in 0..LOOKAHEAD_MAX_INSNS {
        if off >= limit {
            return read_before_write | (F_ALL & !written);
        }
        let rem = &page[off..limit];
        if super::decode::decode_in_page_into_mode(rem, off as u64, bits32, &mut insn).is_err() {
            return read_before_write | (F_ALL & !written);
        }
        if insn.lock
            || !super::is_supported_mode(&insn, bits32)
            || super::is_sse(&insn)
            || is_site_barrier(&insn)
        {
            return read_before_write | (F_ALL & !written);
        }
        if matches!(insn.op, 0xeb | 0xe9) && !insn.opsize {
            let next_off = off + usize::from(insn.len);
            let target_signed = (next_off as i64).wrapping_add(insn.imm as i64);
            if target_signed >= 0 && (target_signed as usize) < limit {
                off = target_signed as usize;
                continue;
            }
            return read_before_write | (F_ALL & !written);
        }
        let (reads, writes) = flag_effect(&insn);
        read_before_write |= reads & !written;
        written |= writes;
        if written == F_ALL {
            return read_before_write;
        }
        if is_exit_barrier(&insn) {
            return read_before_write | (F_ALL & !written);
        }
        off += usize::from(insn.len);
    }

    read_before_write | (F_ALL & !written)
}

/// Runs backward 6-bit flag liveness over `insns` into `out[..insns.len()]`.
/// Every `Site`-emitting instruction, flag reader, and block exit (including `Jcc` taken paths
/// and fall-through end) acts as a barrier where all 6 flags are live.
pub fn analyze(insns: &[Insn], out: &mut [FlagInfo]) {
    // SAFETY: `FlagInfo` and `MaybeUninit<FlagInfo>` share identical layout and every `out[..insns.len()]` is written.
    let uninit = unsafe { core::slice::from_raw_parts_mut(out.as_mut_ptr().cast::<MaybeUninit<FlagInfo>>(), out.len()) };
    analyze_with_exit(insns, |i| i, F_ALL, uninit);
}

/// Same backward pass directly over decoded block entries (`DecodedInsn`), avoiding a copy.
pub fn analyze_block(insns: &[DecodedInsn], out: &mut [FlagInfo]) {
    // SAFETY: `FlagInfo` and `MaybeUninit<FlagInfo>` share identical layout and every `out[..insns.len()]` is written.
    let uninit = unsafe { core::slice::from_raw_parts_mut(out.as_mut_ptr().cast::<MaybeUninit<FlagInfo>>(), out.len()) };
    analyze_with_exit(insns, |d| &d.insn, F_ALL, uninit);
}

/// Backward 6-bit flag liveness directly into uninitialized caller storage (`out[..insns.len()]`).
pub fn analyze_decoded_into(insns: &[DecodedInsn], out: &mut [MaybeUninit<FlagInfo>]) {
    analyze_with_exit(insns, |d| &d.insn, F_ALL, out);
}

/// Backward 6-bit flag liveness seeded with a precomputed `exit_live` mask for the block's terminating exit.
pub fn analyze_decoded_into_with_exit(insns: &[DecodedInsn], exit_live: u8, out: &mut [MaybeUninit<FlagInfo>]) {
    analyze_with_exit(insns, |d| &d.insn, exit_live & F_ALL, out);
}

/// Backward 6-bit flag liveness using same-page lookahead (`page` covering `[page_window_off .. page_window_off + page.len())`
/// on `rip`'s 4 KiB page) for fallthrough, direct `JMP`, and conditional branch (`Jcc`/`LOOPcc`/`JRCXZ`) exits.
pub fn analyze_decoded_into_in_page(
    rip: u64,
    guest_bytes: u32,
    page: &[u8],
    page_window_off: usize,
    bits32: bool,
    is_step: bool,
    insns: &[DecodedInsn],
    out: &mut [MaybeUninit<FlagInfo>],
) {
    debug_assert!(out.len() >= insns.len());
    if is_step || insns.is_empty() {
        analyze_decoded_into(insns, out);
        return;
    }

    let page_base = rip & !0xfff;
    let page_cap = page.len().min(4096usize.saturating_sub(page_window_off));
    let page = &page[..page_cap];

    let lookahead_target = |target_rip: u64| -> u8 {
        if (target_rip & !0xfff) != page_base || (bits32 && target_rip >> 32 != 0) {
            return F_ALL;
        }
        let target_page_off = (target_rip & 0xfff) as usize;
        if target_page_off < page_window_off {
            return F_ALL;
        }
        let slice_off = target_page_off - page_window_off;
        if slice_off >= page.len() {
            return F_ALL;
        }
        lookahead_flags(page, slice_off, bits32)
    };

    let last = &insns[insns.len() - 1];
    let mut live = if matches!(last.insn.op, 0xeb | 0xe9) {
        lookahead_target(branch_target(rip, last, bits32))
    } else if super::is_block_terminator(&last.insn) {
        F_ALL
    } else {
        let end_page_off = ((rip & 0xfff) as usize) + (guest_bytes as usize);
        if end_page_off < 4096 {
            lookahead_target(page_base + end_page_off as u64)
        } else {
            F_ALL
        }
    };

    let mut idx = insns.len();
    while idx > 0 {
        idx -= 1;
        let dec = &insns[idx];
        let insn = &dec.insn;
        out[idx].write(FlagInfo { live_out: live });
        if is_site_barrier(insn) {
            live = F_ALL;
        } else if matches!(insn.op, 0xeb | 0xe9) {
            live = lookahead_target(branch_target(rip, dec, bits32));
        } else if super::is_cond_branch(insn) {
            let taken = lookahead_target(branch_target(rip, dec, bits32));
            let (reads, _) = flag_effect(insn);
            live = live | taken | reads;
        } else if is_exit_barrier(insn) {
            live = F_ALL;
        } else {
            let (reads, writes) = flag_effect(insn);
            live = (live & !writes) | reads;
        }
    }
}

#[inline(always)]
fn analyze_with_exit<T>(items: &[T], get: fn(&T) -> &Insn, exit_live: u8, out: &mut [MaybeUninit<FlagInfo>]) {
    debug_assert!(out.len() >= items.len());
    let mut live = exit_live;
    let last_idx = items.len().saturating_sub(1);
    let mut idx = items.len();
    while idx > 0 {
        idx -= 1;
        let insn = get(&items[idx]);
        out[idx].write(FlagInfo { live_out: live });
        if is_site_barrier(insn) {
            live = F_ALL;
        } else if idx == last_idx && matches!(insn.op, 0xeb | 0xe9) {
            live = exit_live;
        } else if idx == last_idx && super::is_cond_branch(insn) {
            let (reads, _) = flag_effect(insn);
            live = exit_live | reads;
        } else if is_exit_barrier(insn) {
            live = F_ALL;
        } else {
            let (reads, writes) = flag_effect(insn);
            live = (live & !writes) | reads;
        }
    }
}
