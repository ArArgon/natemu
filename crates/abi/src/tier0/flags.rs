//! Boundary flag semantics ([`LazyFlags`]) and FEX boundary flag convention (`NZCV` with `C = !CF`, `x26` PF, `x27` AF).
//!
//! # FEX's form ([`fex_flags`], [`from_fex`])
//!
//! At a block boundary FEX keeps the arithmetic flags in three places (`docs/design/arm64-execution-abi.md`,
//! `crate::execution::native_flags` and `guest_flags`, which `bank` in `crates/runtime/src/execution.rs` reads at every
//! exit):
//!
//! - **NZCV** (PSTATE layout, bits 31..28): N = SF, Z = ZF, C = **not** CF (the block-boundary convention: `bank` reads
//!   exits with `cf_inverted`), V = OF.
//! - **PF register** (x26): PF is the even parity of `(pf & 0xff) ^ 1`; 0 for PF = 1, 1 for PF = 0.
//! - **AF register** (x27): AF is bit 4 of `af ^ pf`; `AF << 4 ^ pf`.
//!
//! This is exactly `crate::execution::native_flags`, whose inverse `guest_flags(.., cf_inverted = true)` [`from_fex`]
//! applies at entry.
use super::{FlagState, LazyFlags};

pub const CF: u64 = 1;
pub const PF: u64 = 1 << 2;
pub const AF: u64 = 1 << 4;
pub const ZF: u64 = 1 << 6;
pub const SF: u64 = 1 << 7;
pub const DF: u64 = 1 << 10;
pub const OF: u64 = 1 << 11;
/// CF PF AF ZF SF OF.
pub const ARITHMETIC: u64 = 0x8d5;

/// [`LazyFlags::op`].
pub mod op {
    pub const RAW: u8 = 0;
    pub const ADD: u8 = 1;
    pub const SUB: u8 = 2;
    pub const LOGIC: u8 = 3;
    pub const INC: u8 = 4;
    pub const DEC: u8 = 5;
    /// FEX's form as block entry sees it ([`super::from_fex`]): `result` NZCV, `src` the PF register, `dst` the AF
    /// register.
    pub const FEX: u8 = 6;
}

#[inline(always)]
pub const fn mask(size: u8) -> u64 {
    match size {
        1 => 0xff,
        2 => 0xffff,
        4 => 0xffff_ffff,
        _ => u64::MAX,
    }
}
#[inline(always)]
pub const fn sign(size: u8) -> u64 {
    match size {
        1 => 0x80,
        2 => 0x8000,
        4 => 0x8000_0000,
        _ => 1 << 63,
    }
}
/// `v` (of `size` bytes) sign-extended to 64 bits.
#[inline(always)]
pub const fn sext(v: u64, size: u8) -> u64 {
    match size {
        1 => v as i8 as i64 as u64,
        2 => v as i16 as i64 as u64,
        4 => v as i32 as i64 as u64,
        _ => v,
    }
}
/// ZF, SF and PF of a `size`-byte result.
pub fn szp(r: u64, size: u8) -> u64 {
    let r = r & mask(size);
    let mut f = 0;
    if r == 0 {
        f |= ZF;
    }
    if r & sign(size) != 0 {
        f |= SF;
    }
    if (r as u8).count_ones() & 1 == 0 {
        f |= PF;
    }
    f
}
/// A record of a lazily evaluated operation.
#[inline(always)]
pub const fn lazy(op: u8, size: u8, dst: u64, src: u64, result: u64, cf_in: bool) -> LazyFlags {
    let m = mask(size);
    LazyFlags {
        op,
        size,
        cf_in: cf_in as u8,
        _pad: [0; 5],
        result: result & m,
        src: src & m,
        dst: dst & m,
    }
}
/// A record holding computed flags.
#[inline(always)]
pub const fn raw(flags: u64) -> LazyFlags {
    LazyFlags {
        op: op::RAW,
        size: 8,
        cf_in: 0,
        _pad: [0; 5],
        result: flags & ARITHMETIC,
        src: 0,
        dst: 0,
    }
}
/// The arithmetic flags (RFLAGS bits [`ARITHMETIC`]) the record stands for.
pub fn arithmetic(f: &LazyFlags) -> u64 {
    let size = f.size;
    let m = mask(size);
    let top = sign(size);
    let (a, b, r) = (f.dst & m, f.src & m, f.result & m);
    let bit = |v: u64, flag: u64| if v & top != 0 { flag } else { 0 };
    match f.op {
        op::ADD | op::INC => {
            let cf = if f.op == op::INC {
                (f.cf_in & 1) as u64
            } else {
                bit((a & b) | ((a | b) & !r), CF)
            };
            cf | bit((a ^ r) & (b ^ r), OF) | (a ^ b ^ r) & AF | szp(r, size)
        }
        op::SUB | op::DEC => {
            let cf = if f.op == op::DEC {
                (f.cf_in & 1) as u64
            } else {
                bit((!a & b) | ((!a | b) & r), CF)
            };
            cf | bit((a ^ b) & (a ^ r), OF) | (a ^ b ^ r) & AF | szp(r, size)
        }
        op::LOGIC => szp(r, size),
        op::FEX => crate::execution::guest_flags(0, f.result, f.src, f.dst, true) & ARITHMETIC,
        _ => f.result & ARITHMETIC,
    }
}
/// CF alone (ADC, SBB, INC, DEC and the bit tests read it).
#[inline(always)]
pub fn carry(f: &LazyFlags) -> bool {
    let m = mask(f.size);
    let (a, b, r) = (f.dst & m, f.src & m, f.result & m);
    let top = sign(f.size);
    match f.op {
        op::ADD => ((a & b) | ((a | b) & !r)) & top != 0,
        op::SUB => ((!a & b) | ((!a | b) & r)) & top != 0,
        op::INC | op::DEC => f.cf_in & 1 != 0,
        op::LOGIC => false,
        op::FEX => f.result >> 29 & 1 == 0,
        _ => f.result & CF != 0,
    }
}
/// Condition `cc` (tttn: Jcc, SETcc, CMOVcc) on arithmetic flags `f`.
pub fn condition(cc: u8, f: u64) -> bool {
    let set = |flag: u64| f & flag != 0;
    let lt = set(SF) != set(OF);
    let base = match (cc >> 1) & 7 {
        0 => set(OF),
        1 => set(CF),
        2 => set(ZF),
        3 => set(CF) || set(ZF),
        4 => set(SF),
        5 => set(PF),
        6 => lt,
        _ => set(ZF) || lt,
    };
    base != (cc & 1 != 0)
}

/// Condition `cc` on the record itself: [`condition`] of [`arithmetic`], computing only the flags `cc` reads.
#[inline(always)]
pub fn cond(cc: u8, f: &LazyFlags) -> bool {
    if f.op == op::RAW || f.op > op::DEC {
        return condition(cc, arithmetic(f));
    }
    let (m, top) = (mask(f.size), sign(f.size));
    let (a, b, r) = (f.dst & m, f.src & m, f.result & m);
    let (zf, sf) = (r == 0, r & top != 0);
    let of = || match f.op {
        op::ADD | op::INC => (a ^ r) & (b ^ r) & top != 0,
        op::SUB | op::DEC => (a ^ b) & (a ^ r) & top != 0,
        _ => false,
    };
    let base = match (cc >> 1) & 7 {
        0 => of(),
        1 => carry(f),
        2 => zf,
        3 => carry(f) || zf,
        4 => sf,
        5 => (r as u8).count_ones() & 1 == 0,
        6 => sf != of(),
        _ => zf || sf != of(),
    };
    base != (cc & 1 != 0)
}

/// The materialized RFLAGS: `rflags_other`'s bits with the arithmetic flags from the record (bit 1 always set).
pub fn rflags(s: &FlagState) -> u64 {
    s.rflags_other & !ARITHMETIC | arithmetic(&s.flags) | 2
}
/// FEX's form (the module documentation): (NZCV with C = !CF, PF register, AF register).
pub fn fex_flags(s: &FlagState) -> (u32, u64, u64) {
    if s.flags.op == op::FEX {
        return (s.flags.result as u32, s.flags.src, s.flags.dst);
    }
    let (nzcv, pf, af) = crate::execution::native_flags(arithmetic(&s.flags));
    (nzcv as u32, pf, af)
}
/// Loads FEX's form (C = !CF) into the record ([`op::FEX`]) and sets `rflags_other`.
pub fn from_fex(s: &mut FlagState, nzcv: u32, pf: u64, af: u64, rflags_other: u64) {
    s.flags = LazyFlags { op: op::FEX, size: 8, cf_in: 0, _pad: [0; 5], result: u64::from(nzcv), src: pf, dst: af };
    s.rflags_other = rflags_other;
}
