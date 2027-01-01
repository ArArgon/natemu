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

/// Compact 16-bit per-`Site` deferred flag recovery descriptor for Tier-0 blocks.
///
/// Packed into the two unused Tier-0 `Site` bytes (`flags_written_before` = low byte,
/// `completed_effects` = high byte), adding zero metadata bytes and keeping `0` identical
/// to `fexc` sites (`Live`: all flags already materialized in `PSTATE`, `w26`, `w27`).
///
/// Encoding (`u16`):
/// - bits `0..4`: mode (`0..=15`)
/// - bits `4..8`: `reg_a` (x86 GPR `0..16`, or `0` when unused)
/// - bits `8..16`: `arg_b` (second x86 GPR `0..16`, 8-bit immediate, or sub-flags)
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DeferredFlags {
    /// All flags already live in `PSTATE`, `PF_REG` (`w26`), and `AF_REG` (`w27`).
    #[default]
    Live,
    /// Constant `PF` and `AF` (e.g. `XOR r,r`, `SUB r,r`, `AND r,0`, `TEST r,0`, `POPCNT`).
    ConstPfAf { pf: bool, af: bool },
    /// Full 6-flag zero result (`ZF=1, PF=1, SF=0, AF=0, CF=0, OF=0`, 0 GPR deps).
    FullZero,
    /// Logic/shift/mul result in `gpr[reg]`: `PF = parity(gpr[reg] as u8)`, `AF = 0`.
    LogicReg { reg: u8 },
    /// Logic/test result already in `PF_REG` (`w26`): `PF = parity(w26 as u8)`, `AF = 0`.
    LogicPfReg,
    /// `ADD` result `res = gpr[dst]`, `rhs = gpr[rhs]` (`dst != rhs`): `lhs = res - rhs`.
    AddReg { dst: u8, rhs: u8 },
    /// `ADD`/`INC` result `res = gpr[dst]`, low 8 bits of immediate `imm8`: `lhs = res - imm8`.
    AddImm { dst: u8, imm8: u8 },
    /// `ADD r, r` result `res = gpr[dst] = 2 * old`: `PF = parity(res)`, `AF = (res & 0x10) != 0`.
    AddSelf { dst: u8 },
    /// `SUB` result `res = gpr[dst]`, `rhs = gpr[rhs]` (`dst != rhs`): `lhs = res + rhs`.
    SubReg { dst: u8, rhs: u8 },
    /// `SUB`/`DEC` result `res = gpr[dst]`, low 8 bits of immediate `imm8`: `lhs = res + imm8`.
    SubImm { dst: u8, imm8: u8 },
    /// `NEG` result `res = gpr[dst] = -old`: `PF = parity(res)`, `AF = (res & 0x0f) != 0`.
    NegReg { dst: u8 },
    /// `CMP gpr[lhs], gpr[rhs]`: `res = lhs - rhs`.
    CmpReg { lhs: u8, rhs: u8 },
    /// `CMP gpr[lhs], imm`: `res = lhs - imm8`.
    CmpImm { lhs: u8, imm8: u8 },
    /// `CMP [mem], imm` with `res = w26`: `lhs = w26 + imm8`.
    CmpMemImm { imm8: u8 },
    /// `CMP [mem], gpr[rhs]` with `res = w26`: `lhs = w26 + gpr[rhs]`.
    CmpMemReg { rhs: u8 },
    /// `CMP gpr[lhs], [mem]` with `res = w26`: `rhs = gpr[lhs] - w26`.
    CmpRegMem { lhs: u8 },
    /// Full 6-flag `TEST r, r` / `CMP r, 0` (used by `cbz`/`cbnz` fusion across `Site`s).
    FullTest { reg: u8, wide: bool },
}

impl DeferredFlags {
    const M_LIVE: u16 = 0;
    const M_CONST_PF_AF: u16 = 1;
    const M_LOGIC_REG: u16 = 2;
    const M_LOGIC_PF_REG: u16 = 3;
    const M_ADD_REG: u16 = 4;
    const M_ADD_IMM: u16 = 5;
    const M_ADD_SELF: u16 = 6;
    const M_SUB_REG: u16 = 7;
    const M_SUB_IMM: u16 = 8;
    const M_NEG_REG: u16 = 9;
    const M_CMP_REG: u16 = 10;
    const M_CMP_IMM: u16 = 11;
    const M_CMP_MEM_IMM: u16 = 12;
    const M_CMP_MEM_REG: u16 = 13;
    const M_CMP_REG_MEM: u16 = 14;
    const M_FULL_TEST: u16 = 15;

    #[inline(always)]
    pub const fn is_live(self) -> bool {
        matches!(self, Self::Live)
    }

    #[inline(always)]
    pub const fn is_full(self) -> bool {
        matches!(self, Self::FullZero | Self::FullTest { .. })
    }

    /// Bitmask of x86 GPRs (`0..16`) whose current architectural value this descriptor reads.
    #[inline(always)]
    pub const fn deps_mask(self) -> u16 {
        match self {
            Self::Live
            | Self::ConstPfAf { .. }
            | Self::FullZero
            | Self::LogicPfReg
            | Self::CmpMemImm { .. } => 0,
            Self::LogicReg { reg }
            | Self::AddImm { dst: reg, .. }
            | Self::AddSelf { dst: reg }
            | Self::SubImm { dst: reg, .. }
            | Self::NegReg { dst: reg }
            | Self::CmpImm { lhs: reg, .. }
            | Self::CmpMemReg { rhs: reg }
            | Self::CmpRegMem { lhs: reg }
            | Self::FullTest { reg, .. } => 1u16 << (reg & 15),
            Self::AddReg { dst: a, rhs: b }
            | Self::SubReg { dst: a, rhs: b }
            | Self::CmpReg { lhs: a, rhs: b } => (1u16 << (a & 15)) | (1u16 << (b & 15)),
        }
    }

    #[inline(always)]
    pub const fn encode(self) -> u16 {
        match self {
            Self::Live => Self::M_LIVE,
            Self::ConstPfAf { pf, af } => {
                Self::M_CONST_PF_AF | (((pf as u16) | ((af as u16) << 1)) << 8)
            }
            Self::FullZero => Self::M_CONST_PF_AF | (4u16 << 8),
            Self::LogicReg { reg } => Self::M_LOGIC_REG | ((reg as u16 & 15) << 4),
            Self::LogicPfReg => Self::M_LOGIC_PF_REG,
            Self::AddReg { dst, rhs } => {
                Self::M_ADD_REG | ((dst as u16 & 15) << 4) | ((rhs as u16 & 15) << 8)
            }
            Self::AddImm { dst, imm8 } => {
                Self::M_ADD_IMM | ((dst as u16 & 15) << 4) | ((imm8 as u16) << 8)
            }
            Self::AddSelf { dst } => Self::M_ADD_SELF | ((dst as u16 & 15) << 4),
            Self::SubReg { dst, rhs } => {
                Self::M_SUB_REG | ((dst as u16 & 15) << 4) | ((rhs as u16 & 15) << 8)
            }
            Self::SubImm { dst, imm8 } => {
                Self::M_SUB_IMM | ((dst as u16 & 15) << 4) | ((imm8 as u16) << 8)
            }
            Self::NegReg { dst } => Self::M_NEG_REG | ((dst as u16 & 15) << 4),
            Self::CmpReg { lhs, rhs } => {
                Self::M_CMP_REG | ((lhs as u16 & 15) << 4) | ((rhs as u16 & 15) << 8)
            }
            Self::CmpImm { lhs, imm8 } => {
                Self::M_CMP_IMM | ((lhs as u16 & 15) << 4) | ((imm8 as u16) << 8)
            }
            Self::CmpMemImm { imm8 } => Self::M_CMP_MEM_IMM | ((imm8 as u16) << 8),
            Self::CmpMemReg { rhs } => Self::M_CMP_MEM_REG | ((rhs as u16 & 15) << 4),
            Self::CmpRegMem { lhs } => Self::M_CMP_REG_MEM | ((lhs as u16 & 15) << 4),
            Self::FullTest { reg, wide } => {
                Self::M_FULL_TEST | ((reg as u16 & 15) << 4) | ((wide as u16) << 8)
            }
        }
    }

    #[inline(always)]
    pub const fn decode(raw: u16) -> Self {
        let mode = raw & 0xf;
        let a = ((raw >> 4) & 0xf) as u8;
        let b = (raw >> 8) as u8;
        match mode {
            Self::M_LIVE => Self::Live,
            Self::M_CONST_PF_AF => {
                if b & 4 != 0 {
                    Self::FullZero
                } else {
                    Self::ConstPfAf { pf: b & 1 != 0, af: b & 2 != 0 }
                }
            }
            Self::M_LOGIC_REG => Self::LogicReg { reg: a },
            Self::M_LOGIC_PF_REG => Self::LogicPfReg,
            Self::M_ADD_REG => Self::AddReg { dst: a, rhs: b & 0xf },
            Self::M_ADD_IMM => Self::AddImm { dst: a, imm8: b },
            Self::M_ADD_SELF => Self::AddSelf { dst: a },
            Self::M_SUB_REG => Self::SubReg { dst: a, rhs: b & 0xf },
            Self::M_SUB_IMM => Self::SubImm { dst: a, imm8: b },
            Self::M_NEG_REG => Self::NegReg { dst: a },
            Self::M_CMP_REG => Self::CmpReg { lhs: a, rhs: b & 0xf },
            Self::M_CMP_IMM => Self::CmpImm { lhs: a, imm8: b },
            Self::M_CMP_MEM_IMM => Self::CmpMemImm { imm8: b },
            Self::M_CMP_MEM_REG => Self::CmpMemReg { rhs: a },
            Self::M_CMP_REG_MEM => Self::CmpRegMem { lhs: a },
            Self::M_FULL_TEST => Self::FullTest { reg: a, wide: b & 1 != 0 },
            _ => Self::Live,
        }
    }

    /// Packs into `(Site::flags_written_before, Site::completed_effects)`.
    #[inline(always)]
    pub const fn site_bytes(self) -> (u8, u8) {
        let raw = self.encode();
        (raw as u8, (raw >> 8) as u8)
    }

    /// Unpacks from `(Site::flags_written_before, Site::completed_effects)`.
    #[inline(always)]
    pub const fn from_site(site: &crate::code_object::Site) -> Self {
        Self::decode(site.flags_written_before as u16 | ((site.completed_effects as u16) << 8))
    }

    /// Applies this deferred flag descriptor onto already-banked `rflags`, using architectural
    /// `gpr[0..16]` and raw `pf_reg` (`f.x[SRA[16]]`).
    #[inline]
    pub fn apply(self, rflags: u64, gpr: &[u64; 16], pf_reg: u64) -> u64 {
        let set_pf_af = |rf: u64, pf: bool, af: bool| -> u64 {
            (rf & !(PF | AF)) | if pf { PF } else { 0 } | if af { AF } else { 0 }
        };
        let parity = |b: u8| -> bool { b.count_ones() & 1 == 0 };
        match self {
            Self::Live => rflags,
            Self::ConstPfAf { pf, af } => set_pf_af(rflags, pf, af),
            Self::FullZero => (rflags & !ARITHMETIC) | ZF | PF,
            Self::LogicReg { reg } => set_pf_af(rflags, parity(gpr[(reg & 15) as usize] as u8), false),
            Self::LogicPfReg => set_pf_af(rflags, parity(pf_reg as u8), false),
            Self::AddReg { dst, rhs } => {
                let res = gpr[(dst & 15) as usize] as u8;
                let b = gpr[(rhs & 15) as usize] as u8;
                let a = res.wrapping_sub(b);
                set_pf_af(rflags, parity(res), ((a ^ b ^ res) & 0x10) != 0)
            }
            Self::AddImm { dst, imm8 } => {
                let res = gpr[(dst & 15) as usize] as u8;
                let a = res.wrapping_sub(imm8);
                set_pf_af(rflags, parity(res), ((a ^ imm8 ^ res) & 0x10) != 0)
            }
            Self::AddSelf { dst } => {
                let res = gpr[(dst & 15) as usize] as u8;
                set_pf_af(rflags, parity(res), (res & 0x10) != 0)
            }
            Self::SubReg { dst, rhs } => {
                let res = gpr[(dst & 15) as usize] as u8;
                let b = gpr[(rhs & 15) as usize] as u8;
                let a = res.wrapping_add(b);
                set_pf_af(rflags, parity(res), ((a ^ b ^ res) & 0x10) != 0)
            }
            Self::SubImm { dst, imm8 } => {
                let res = gpr[(dst & 15) as usize] as u8;
                let a = res.wrapping_add(imm8);
                set_pf_af(rflags, parity(res), ((a ^ imm8 ^ res) & 0x10) != 0)
            }
            Self::NegReg { dst } => {
                let res = gpr[(dst & 15) as usize] as u8;
                set_pf_af(rflags, parity(res), (res & 0x0f) != 0)
            }
            Self::CmpReg { lhs, rhs } => {
                let a = gpr[(lhs & 15) as usize] as u8;
                let b = gpr[(rhs & 15) as usize] as u8;
                let res = a.wrapping_sub(b);
                set_pf_af(rflags, parity(res), ((a ^ b ^ res) & 0x10) != 0)
            }
            Self::CmpImm { lhs, imm8 } => {
                let a = gpr[(lhs & 15) as usize] as u8;
                let res = a.wrapping_sub(imm8);
                set_pf_af(rflags, parity(res), ((a ^ imm8 ^ res) & 0x10) != 0)
            }
            Self::CmpMemImm { imm8 } => {
                let res = pf_reg as u8;
                let a = res.wrapping_add(imm8);
                set_pf_af(rflags, parity(res), ((a ^ imm8 ^ res) & 0x10) != 0)
            }
            Self::CmpMemReg { rhs } => {
                let res = pf_reg as u8;
                let b = gpr[(rhs & 15) as usize] as u8;
                let a = res.wrapping_add(b);
                set_pf_af(rflags, parity(res), ((a ^ b ^ res) & 0x10) != 0)
            }
            Self::CmpRegMem { lhs } => {
                let res = pf_reg as u8;
                let a = gpr[(lhs & 15) as usize] as u8;
                let b = a.wrapping_sub(res);
                set_pf_af(rflags, parity(res), ((a ^ b ^ res) & 0x10) != 0)
            }
            Self::FullTest { reg, wide } => {
                let v = gpr[(reg & 15) as usize];
                let sz = if wide { 8 } else { 4 };
                (rflags & !ARITHMETIC) | szp(v, sz)
            }
        }
    }
}
