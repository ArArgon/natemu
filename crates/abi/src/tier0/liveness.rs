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

/// Whether `i` emits a `Site` (memory access, `#DE`, string helper, or guarded branch) where `BankSite::bank`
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
            let count = if i.op >= 0xd0 {
                1
            } else {
                let mask = if i.w() && (i.op & 1 != 0) { 63 } else { 31 };
                (i.imm as u32) & mask
            };
            if count == 0 {
                (0, 0)
            } else if i.group() < 2 {
                (0, F_CF | F_OF) // ROL, ROR
            } else if i.group() < 4 {
                (F_CF, F_CF | F_OF) // RCL, RCR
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

/// Runs backward 6-bit flag liveness over `insns` into `out[..insns.len()]`.
/// Every `Site`-emitting instruction, flag reader, and block exit (including `Jcc` taken paths
/// and fall-through end) acts as a barrier where all 6 flags are live.
pub fn analyze(insns: &[Insn], out: &mut [FlagInfo]) {
    // SAFETY: `FlagInfo` and `MaybeUninit<FlagInfo>` share identical layout and every `out[..insns.len()]` is written.
    let uninit = unsafe { core::slice::from_raw_parts_mut(out.as_mut_ptr().cast::<MaybeUninit<FlagInfo>>(), out.len()) };
    analyze_with(insns, |i| i, uninit);
}

/// Same backward pass directly over decoded block entries (`DecodedInsn`), avoiding a copy.
pub fn analyze_block(insns: &[DecodedInsn], out: &mut [FlagInfo]) {
    // SAFETY: `FlagInfo` and `MaybeUninit<FlagInfo>` share identical layout and every `out[..insns.len()]` is written.
    let uninit = unsafe { core::slice::from_raw_parts_mut(out.as_mut_ptr().cast::<MaybeUninit<FlagInfo>>(), out.len()) };
    analyze_with(insns, |d| &d.insn, uninit);
}

/// Backward 6-bit flag liveness directly into uninitialized caller storage (`out[..insns.len()]`).
pub fn analyze_decoded_into(insns: &[DecodedInsn], out: &mut [MaybeUninit<FlagInfo>]) {
    analyze_with(insns, |d| &d.insn, out);
}

#[inline(always)]
fn analyze_with<T>(items: &[T], get: fn(&T) -> &Insn, out: &mut [MaybeUninit<FlagInfo>]) {
    debug_assert!(out.len() >= items.len());
    let mut live = F_ALL;
    let mut idx = items.len();
    while idx > 0 {
        idx -= 1;
        let insn = get(&items[idx]);
        out[idx].write(FlagInfo { live_out: live });
        if is_site_barrier(insn) || is_exit_barrier(insn) {
            live = F_ALL;
        } else {
            let (reads, writes) = flag_effect(insn);
            live = (live & !writes) | reads;
        }
    }
}
