//! Pure `no_std` AArch64 instruction encoder writing directly into a caller-supplied byte slice.
//! Never allocates and never panics on buffer exhaustion.

use crate::execution::{load_constant as abi_load_constant, logical_immediate};

pub const XZR: u8 = 31;
pub const SP: u8 = 31;
pub const NOP: u32 = 0xd503_201f;
pub const DMB_ISH: u32 = 0xd503_3bbf;
pub const DMB_ISHLD: u32 = 0xd503_39bf;
pub const DMB_ISHST: u32 = 0xd503_3abf;
pub const CFINV: u32 = 0xd500_401f;

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cond {
    Eq = 0,
    Ne = 1,
    Cs = 2,
    Cc = 3,
    Mi = 4,
    Pl = 5,
    Vs = 6,
    Vc = 7,
    Hi = 8,
    Ls = 9,
    Ge = 10,
    Lt = 11,
    Gt = 12,
    Le = 13,
    Al = 14,
}

impl Cond {
    #[inline(always)]
    pub const fn invert(self) -> Self {
        match self {
            Self::Eq => Self::Ne,
            Self::Ne => Self::Eq,
            Self::Cs => Self::Cc,
            Self::Cc => Self::Cs,
            Self::Mi => Self::Pl,
            Self::Pl => Self::Mi,
            Self::Vs => Self::Vc,
            Self::Vc => Self::Vs,
            Self::Hi => Self::Ls,
            Self::Ls => Self::Hi,
            Self::Ge => Self::Lt,
            Self::Lt => Self::Ge,
            Self::Gt => Self::Le,
            Self::Le => Self::Gt,
            Self::Al => Self::Al,
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shift {
    Lsl = 0,
    Lsr = 1,
    Asr = 2,
    Ror = 3,
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Extend {
    Uxtb = 0,
    Uxth = 1,
    Uxtw = 2,
    Uxtx = 3,
    Sxtb = 4,
    Sxth = 5,
    Sxtw = 6,
    Sxtx = 7,
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtomicOp {
    Add = 0,
    Clr = 1,
    Eor = 2,
    Set = 3,
}

pub struct CodeBuf<'a> {
    buf: &'a mut [u8],
    pos: usize,
}

impl<'a> CodeBuf<'a> {
    pub fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    #[inline(always)]
    pub const fn offset(&self) -> u32 {
        self.pos as u32
    }

    #[inline(always)]
    pub fn emit(&mut self, word: u32) -> Result<u32, ()> {
        let off = self.pos;
        let end = off.checked_add(4).ok_or(())?;
        if end > self.buf.len() {
            return Err(());
        }
        // SAFETY: `off..off + 4` was just bounds-checked against `self.buf.len()`.
        unsafe {
            self.buf
                .as_mut_ptr()
                .add(off)
                .cast::<u32>()
                .write_unaligned(word.to_le());
        }
        self.pos = end;
        Ok(off as u32)
    }

    #[inline(always)]
    pub fn word_at(&self, off: u32) -> Result<u32, ()> {
        let o = off as usize;
        let end = o.checked_add(4).ok_or(())?;
        let slice = self.buf.get(o..end).ok_or(())?;
        Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
    }

    #[inline(always)]
    pub fn patch_word(&mut self, off: u32, word: u32) -> Result<(), ()> {
        let o = off as usize;
        let end = o.checked_add(4).ok_or(())?;
        let slice = self.buf.get_mut(o..end).ok_or(())?;
        slice.copy_from_slice(&word.to_le_bytes());
        Ok(())
    }

    /// Patches an already-emitted branch (`B`, `B.cond`, `CBZ`, `CBNZ`, `TBZ`, `TBNZ`) at `branch_off`
    /// to jump to `target_off`.
    pub fn patch_branch(&mut self, branch_off: u32, target_off: u32) -> Result<(), ()> {
        let w = self.word_at(branch_off)?;
        let delta_bytes = (i64::from(target_off)).wrapping_sub(i64::from(branch_off));
        if delta_bytes & 3 != 0 {
            return Err(());
        }
        let imm = delta_bytes >> 2;
        let patched = if w & 0xfc00_0000 == 0x1400_0000 {
            // B imm26
            if imm < -(1 << 25) || imm >= (1 << 25) {
                return Err(());
            }
            (w & !0x03ff_ffff) | ((imm as u32) & 0x03ff_ffff)
        } else if (w & 0xff00_0010 == 0x5400_0000) || (w & 0x7e00_0000 == 0x3400_0000) {
            // B.cond / CBZ / CBNZ imm19
            if imm < -(1 << 18) || imm >= (1 << 18) {
                return Err(());
            }
            (w & !(0x7_ffff << 5)) | (((imm as u32) & 0x7_ffff) << 5)
        } else if w & 0x7e00_0000 == 0x3600_0000 {
            // TBZ / TBNZ imm14
            if imm < -(1 << 13) || imm >= (1 << 13) {
                return Err(());
            }
            (w & !(0x3fff << 5)) | (((imm as u32) & 0x3fff) << 5)
        } else {
            return Err(());
        };
        self.patch_word(branch_off, patched)
    }

    // ---- Helpers ----

    #[inline(always)]
    const fn sf(wide: bool) -> u32 {
        if wide { 1 } else { 0 }
    }

    #[inline(always)]
    const fn size_bits(bytes: u8) -> Result<u32, ()> {
        match bytes {
            1 => Ok(0),
            2 => Ok(1),
            4 => Ok(2),
            8 => Ok(3),
            _ => Err(()),
        }
    }

    // ---- Move / Constants ----

    pub fn nop(&mut self) -> Result<u32, ()> {
        self.emit(NOP)
    }

    pub fn mov_reg(&mut self, wide: bool, rd: u8, rm: u8) -> Result<u32, ()> {
        self.orr_shifted(wide, rd, XZR, rm, Shift::Lsl, 0)
    }

    pub fn mvn_reg(&mut self, wide: bool, rd: u8, rm: u8) -> Result<u32, ()> {
        self.orn_shifted(wide, rd, XZR, rm, Shift::Lsl, 0)
    }

    pub fn movz(&mut self, wide: bool, rd: u8, imm16: u16, hw: u8) -> Result<u32, ()> {
        self.emit(0x5280_0000 | (Self::sf(wide) << 31) | (u32::from(hw & 3) << 21) | (u32::from(imm16) << 5) | u32::from(rd & 31))
    }

    pub fn movn(&mut self, wide: bool, rd: u8, imm16: u16, hw: u8) -> Result<u32, ()> {
        self.emit(0x1280_0000 | (Self::sf(wide) << 31) | (u32::from(hw & 3) << 21) | (u32::from(imm16) << 5) | u32::from(rd & 31))
    }

    pub fn movk(&mut self, wide: bool, rd: u8, imm16: u16, hw: u8) -> Result<u32, ()> {
        self.emit(0x7280_0000 | (Self::sf(wide) << 31) | (u32::from(hw & 3) << 21) | (u32::from(imm16) << 5) | u32::from(rd & 31))
    }

    /// Loads any 64-bit constant into `rd` using `execution::load_constant` (matches `link_point` / `move_value`).
    /// Returns the offset of the first emitted word.
    pub fn load_u64(&mut self, rd: u8, val: u64) -> Result<u32, ()> {
        let (words, n) = abi_load_constant(val, rd & 31);
        let first = self.emit(words[0])?;
        for &w in &words[1..n] {
            self.emit(w)?;
        }
        Ok(first)
    }

    /// Loads a RIP-dependent 64-bit constant into `rd` using 64-bit `movz`/`movk` (`sf = 1`) of at
    /// least 3 words (4 words when `val >> 48 != 0`) so [`crate::pic`] reaches `+-16 MiB`.
    pub fn load_rip_u64(&mut self, rd: u8, val: u64) -> Result<u32, ()> {
        let rd = rd & 31;
        let first = self.movz(true, rd, (val & 0xffff) as u16, 0)?;
        self.movk(true, rd, ((val >> 16) & 0xffff) as u16, 1)?;
        self.movk(true, rd, ((val >> 32) & 0xffff) as u16, 2)?;
        if val >> 48 != 0 {
            self.movk(true, rd, ((val >> 48) & 0xffff) as u16, 3)?;
        }
        Ok(first)
    }

    /// Loads a RIP-dependent 32-bit constant into `w[rd]` (zero-extending `x[rd]`) using 32-bit mode's
    /// fixed 3-word form (`movz wR, #lo; movk wR, #hi, lsl #16; nop`) required by `link_point`,
    /// `relocate_move_mode`, and `pic::rewrite`.
    pub fn load_rip_u32(&mut self, rd: u8, val: u64) -> Result<u32, ()> {
        let [z, k] = crate::execution::guest_rip_move32(val, u32::from(rd & 31));
        let first = self.emit(z)?;
        self.emit(k)?;
        self.nop()?;
        Ok(first)
    }

    /// Loads a 32-bit constant into `w[rd]` (zero-extending `x[rd]`).
    pub fn load_u32(&mut self, rd: u8, val: u32) -> Result<u32, ()> {
        self.load_u64(rd, u64::from(val))
    }

    // ---- Add / Sub (immediate, shifted, extended, carry) ----

    pub fn add_imm(&mut self, wide: bool, rd: u8, rn: u8, imm12: u16, shift12: bool) -> Result<u32, ()> {
        debug_assert_ne!(rn, XZR, "ADD (immediate) treats Rn=31 as SP, not XZR");
        self.emit(
            0x1100_0000
                | (Self::sf(wide) << 31)
                | (u32::from(shift12) << 22)
                | (u32::from(imm12 & 0xfff) << 10)
                | (u32::from(rn & 31) << 5)
                | u32::from(rd & 31),
        )
    }

    pub fn adds_imm(&mut self, wide: bool, rd: u8, rn: u8, imm12: u16, shift12: bool) -> Result<u32, ()> {
        debug_assert_ne!(rn, XZR, "ADDS (immediate) treats Rn=31 as SP, not XZR");
        self.emit(
            0x3100_0000
                | (Self::sf(wide) << 31)
                | (u32::from(shift12) << 22)
                | (u32::from(imm12 & 0xfff) << 10)
                | (u32::from(rn & 31) << 5)
                | u32::from(rd & 31),
        )
    }

    pub fn sub_imm(&mut self, wide: bool, rd: u8, rn: u8, imm12: u16, shift12: bool) -> Result<u32, ()> {
        debug_assert_ne!(rn, XZR, "SUB (immediate) treats Rn=31 as SP, not XZR");
        self.emit(
            0x5100_0000
                | (Self::sf(wide) << 31)
                | (u32::from(shift12) << 22)
                | (u32::from(imm12 & 0xfff) << 10)
                | (u32::from(rn & 31) << 5)
                | u32::from(rd & 31),
        )
    }

    pub fn subs_imm(&mut self, wide: bool, rd: u8, rn: u8, imm12: u16, shift12: bool) -> Result<u32, ()> {
        debug_assert_ne!(rn, XZR, "SUBS (immediate) treats Rn=31 as SP, not XZR");
        self.emit(
            0x7100_0000
                | (Self::sf(wide) << 31)
                | (u32::from(shift12) << 22)
                | (u32::from(imm12 & 0xfff) << 10)
                | (u32::from(rn & 31) << 5)
                | u32::from(rd & 31),
        )
    }

    pub fn cmp_imm(&mut self, wide: bool, rn: u8, imm12: u16, shift12: bool) -> Result<u32, ()> {
        self.subs_imm(wide, XZR, rn, imm12, shift12)
    }

    #[inline(always)]
    fn add_sub_shifted(
        &mut self,
        wide: bool,
        sub: bool,
        set_flags: bool,
        rd: u8,
        rn: u8,
        rm: u8,
        shift: Shift,
        imm6: u8,
    ) -> Result<u32, ()> {
        let st = match shift {
            Shift::Lsl | Shift::Lsr | Shift::Asr => shift as u32,
            Shift::Ror => return Err(()),
        };
        let imm6 = if wide { imm6 & 63 } else { imm6 & 31 };
        self.emit(
            0x0b00_0000
                | (Self::sf(wide) << 31)
                | (u32::from(sub) << 30)
                | (u32::from(set_flags) << 29)
                | (st << 22)
                | (u32::from(rm & 31) << 16)
                | (u32::from(imm6) << 10)
                | (u32::from(rn & 31) << 5)
                | u32::from(rd & 31),
        )
    }

    pub fn add_shifted(&mut self, wide: bool, rd: u8, rn: u8, rm: u8, shift: Shift, imm6: u8) -> Result<u32, ()> {
        self.add_sub_shifted(wide, false, false, rd, rn, rm, shift, imm6)
    }

    pub fn adds_shifted(&mut self, wide: bool, rd: u8, rn: u8, rm: u8, shift: Shift, imm6: u8) -> Result<u32, ()> {
        self.add_sub_shifted(wide, false, true, rd, rn, rm, shift, imm6)
    }

    pub fn sub_shifted(&mut self, wide: bool, rd: u8, rn: u8, rm: u8, shift: Shift, imm6: u8) -> Result<u32, ()> {
        self.add_sub_shifted(wide, true, false, rd, rn, rm, shift, imm6)
    }

    pub fn subs_shifted(&mut self, wide: bool, rd: u8, rn: u8, rm: u8, shift: Shift, imm6: u8) -> Result<u32, ()> {
        self.add_sub_shifted(wide, true, true, rd, rn, rm, shift, imm6)
    }

    pub fn neg(&mut self, wide: bool, rd: u8, rm: u8) -> Result<u32, ()> {
        self.sub_shifted(wide, rd, XZR, rm, Shift::Lsl, 0)
    }

    pub fn negs(&mut self, wide: bool, rd: u8, rm: u8) -> Result<u32, ()> {
        self.subs_shifted(wide, rd, XZR, rm, Shift::Lsl, 0)
    }

    pub fn cmp_shifted(&mut self, wide: bool, rn: u8, rm: u8, shift: Shift, imm6: u8) -> Result<u32, ()> {
        self.subs_shifted(wide, XZR, rn, rm, shift, imm6)
    }

    pub fn subs_ext(&mut self, wide: bool, rd: u8, rn: u8, rm: u8, ext: Extend, imm3: u8) -> Result<u32, ()> {
        self.emit(
            0x6b20_0000
                | (Self::sf(wide) << 31)
                | (u32::from(rm & 31) << 16)
                | (u32::from(ext as u8) << 13)
                | (u32::from(imm3 & 7) << 10)
                | (u32::from(rn & 31) << 5)
                | u32::from(rd & 31),
        )
    }

    pub fn cmp_ext(&mut self, wide: bool, rn: u8, rm: u8, ext: Extend, imm3: u8) -> Result<u32, ()> {
        self.subs_ext(wide, XZR, rn, rm, ext, imm3)
    }

    pub fn adc(&mut self, wide: bool, rd: u8, rn: u8, rm: u8) -> Result<u32, ()> {
        self.emit(0x1a00_0000 | (Self::sf(wide) << 31) | (u32::from(rm & 31) << 16) | (u32::from(rn & 31) << 5) | u32::from(rd & 31))
    }

    pub fn adcs(&mut self, wide: bool, rd: u8, rn: u8, rm: u8) -> Result<u32, ()> {
        self.emit(0x3a00_0000 | (Self::sf(wide) << 31) | (u32::from(rm & 31) << 16) | (u32::from(rn & 31) << 5) | u32::from(rd & 31))
    }

    pub fn sbc(&mut self, wide: bool, rd: u8, rn: u8, rm: u8) -> Result<u32, ()> {
        self.emit(0x5a00_0000 | (Self::sf(wide) << 31) | (u32::from(rm & 31) << 16) | (u32::from(rn & 31) << 5) | u32::from(rd & 31))
    }

    pub fn sbcs(&mut self, wide: bool, rd: u8, rn: u8, rm: u8) -> Result<u32, ()> {
        self.emit(0x7a00_0000 | (Self::sf(wide) << 31) | (u32::from(rm & 31) << 16) | (u32::from(rn & 31) << 5) | u32::from(rd & 31))
    }

    // ---- Logical (shifted register & immediate) ----

    #[inline(always)]
    fn logic_shifted(
        &mut self,
        wide: bool,
        opc: u32,
        invert: bool,
        rd: u8,
        rn: u8,
        rm: u8,
        shift: Shift,
        imm6: u8,
    ) -> Result<u32, ()> {
        let imm6 = if wide { imm6 & 63 } else { imm6 & 31 };
        self.emit(
            0x0a00_0000
                | (Self::sf(wide) << 31)
                | ((opc & 3) << 29)
                | ((shift as u32) << 22)
                | (u32::from(invert) << 21)
                | (u32::from(rm & 31) << 16)
                | (u32::from(imm6) << 10)
                | (u32::from(rn & 31) << 5)
                | u32::from(rd & 31),
        )
    }

    pub fn and_shifted(&mut self, wide: bool, rd: u8, rn: u8, rm: u8, shift: Shift, imm6: u8) -> Result<u32, ()> {
        self.logic_shifted(wide, 0, false, rd, rn, rm, shift, imm6)
    }

    pub fn orr_shifted(&mut self, wide: bool, rd: u8, rn: u8, rm: u8, shift: Shift, imm6: u8) -> Result<u32, ()> {
        self.logic_shifted(wide, 1, false, rd, rn, rm, shift, imm6)
    }

    pub fn orn_shifted(&mut self, wide: bool, rd: u8, rn: u8, rm: u8, shift: Shift, imm6: u8) -> Result<u32, ()> {
        self.logic_shifted(wide, 1, true, rd, rn, rm, shift, imm6)
    }

    pub fn eor_shifted(&mut self, wide: bool, rd: u8, rn: u8, rm: u8, shift: Shift, imm6: u8) -> Result<u32, ()> {
        self.logic_shifted(wide, 2, false, rd, rn, rm, shift, imm6)
    }

    pub fn ands_shifted(&mut self, wide: bool, rd: u8, rn: u8, rm: u8, shift: Shift, imm6: u8) -> Result<u32, ()> {
        self.logic_shifted(wide, 3, false, rd, rn, rm, shift, imm6)
    }

    pub fn tst_shifted(&mut self, wide: bool, rn: u8, rm: u8, shift: Shift, imm6: u8) -> Result<u32, ()> {
        self.ands_shifted(wide, XZR, rn, rm, shift, imm6)
    }

    /// Logical immediate (`opc`: 0=AND, 1=ORR, 2=EOR, 3=ANDS). Returns `Err(())` if `imm` is not encodable.
    pub fn logic_imm(&mut self, wide: bool, opc: u32, rd: u8, rn: u8, imm: u64) -> Result<u32, ()> {
        let width = if wide { 64 } else { 32 };
        let (n, immr, imms) = logical_immediate(imm, width).ok_or(())?;
        self.emit(
            0x1200_0000
                | (Self::sf(wide) << 31)
                | ((opc & 3) << 29)
                | (n << 22)
                | (immr << 16)
                | (imms << 10)
                | (u32::from(rn & 31) << 5)
                | u32::from(rd & 31),
        )
    }

    pub fn and_imm(&mut self, wide: bool, rd: u8, rn: u8, imm: u64) -> Result<u32, ()> {
        self.logic_imm(wide, 0, rd, rn, imm)
    }

    pub fn orr_imm(&mut self, wide: bool, rd: u8, rn: u8, imm: u64) -> Result<u32, ()> {
        self.logic_imm(wide, 1, rd, rn, imm)
    }

    pub fn eor_imm(&mut self, wide: bool, rd: u8, rn: u8, imm: u64) -> Result<u32, ()> {
        self.logic_imm(wide, 2, rd, rn, imm)
    }

    pub fn ands_imm(&mut self, wide: bool, rd: u8, rn: u8, imm: u64) -> Result<u32, ()> {
        self.logic_imm(wide, 3, rd, rn, imm)
    }

    pub fn tst_imm(&mut self, wide: bool, rn: u8, imm: u64) -> Result<u32, ()> {
        self.ands_imm(wide, XZR, rn, imm)
    }

    // ---- Variable shifts / rotates ----

    fn var_shift(&mut self, wide: bool, op2: u32, rd: u8, rn: u8, rm: u8) -> Result<u32, ()> {
        self.emit(
            0x1ac0_2000
                | (Self::sf(wide) << 31)
                | (u32::from(rm & 31) << 16)
                | ((op2 & 3) << 10)
                | (u32::from(rn & 31) << 5)
                | u32::from(rd & 31),
        )
    }

    pub fn lslv(&mut self, wide: bool, rd: u8, rn: u8, rm: u8) -> Result<u32, ()> {
        self.var_shift(wide, 0, rd, rn, rm)
    }

    pub fn lsrv(&mut self, wide: bool, rd: u8, rn: u8, rm: u8) -> Result<u32, ()> {
        self.var_shift(wide, 1, rd, rn, rm)
    }

    pub fn asrv(&mut self, wide: bool, rd: u8, rn: u8, rm: u8) -> Result<u32, ()> {
        self.var_shift(wide, 2, rd, rn, rm)
    }

    pub fn rorv(&mut self, wide: bool, rd: u8, rn: u8, rm: u8) -> Result<u32, ()> {
        self.var_shift(wide, 3, rd, rn, rm)
    }

    // ---- Bitfields (SBFM / UBFM / BFM) ----

    pub fn sbfm(&mut self, wide: bool, rd: u8, rn: u8, immr: u8, imms: u8) -> Result<u32, ()> {
        let sf = Self::sf(wide);
        self.emit(
            0x1300_0000
                | (sf << 31)
                | (sf << 22)
                | (u32::from(immr & 63) << 16)
                | (u32::from(imms & 63) << 10)
                | (u32::from(rn & 31) << 5)
                | u32::from(rd & 31),
        )
    }

    pub fn ubfm(&mut self, wide: bool, rd: u8, rn: u8, immr: u8, imms: u8) -> Result<u32, ()> {
        let sf = Self::sf(wide);
        self.emit(
            0x5300_0000
                | (sf << 31)
                | (sf << 22)
                | (u32::from(immr & 63) << 16)
                | (u32::from(imms & 63) << 10)
                | (u32::from(rn & 31) << 5)
                | u32::from(rd & 31),
        )
    }

    pub fn bfm(&mut self, wide: bool, rd: u8, rn: u8, immr: u8, imms: u8) -> Result<u32, ()> {
        let sf = Self::sf(wide);
        self.emit(
            0x3300_0000
                | (sf << 31)
                | (sf << 22)
                | (u32::from(immr & 63) << 16)
                | (u32::from(imms & 63) << 10)
                | (u32::from(rn & 31) << 5)
                | u32::from(rd & 31),
        )
    }

    pub fn sbfx(&mut self, wide: bool, rd: u8, rn: u8, lsb: u8, width: u8) -> Result<u32, ()> {
        self.sbfm(wide, rd, rn, lsb, lsb + width - 1)
    }

    pub fn ubfx(&mut self, wide: bool, rd: u8, rn: u8, lsb: u8, width: u8) -> Result<u32, ()> {
        self.ubfm(wide, rd, rn, lsb, lsb + width - 1)
    }

    pub fn bfi(&mut self, wide: bool, rd: u8, rn: u8, lsb: u8, width: u8) -> Result<u32, ()> {
        let bits = if wide { 64 } else { 32 };
        let immr = (bits - lsb) & (bits - 1);
        self.bfm(wide, rd, rn, immr, width - 1)
    }

    pub fn sxtb(&mut self, wide: bool, rd: u8, rn: u8) -> Result<u32, ()> {
        self.sbfm(wide, rd, rn, 0, 7)
    }

    pub fn sxth(&mut self, wide: bool, rd: u8, rn: u8) -> Result<u32, ()> {
        self.sbfm(wide, rd, rn, 0, 15)
    }

    pub fn sxtw(&mut self, rd: u8, rn: u8) -> Result<u32, ()> {
        self.sbfm(true, rd, rn, 0, 31)
    }

    pub fn uxtb(&mut self, wide: bool, rd: u8, rn: u8) -> Result<u32, ()> {
        self.ubfm(wide, rd, rn, 0, 7)
    }

    pub fn uxth(&mut self, wide: bool, rd: u8, rn: u8) -> Result<u32, ()> {
        self.ubfm(wide, rd, rn, 0, 15)
    }

    pub fn lsl_imm(&mut self, wide: bool, rd: u8, rn: u8, shift: u8) -> Result<u32, ()> {
        let bits = if wide { 64 } else { 32 };
        let s = shift & (bits - 1);
        if s == 0 {
            self.mov_reg(wide, rd, rn)
        } else {
            self.ubfm(wide, rd, rn, bits - s, bits - 1 - s)
        }
    }

    pub fn lsr_imm(&mut self, wide: bool, rd: u8, rn: u8, shift: u8) -> Result<u32, ()> {
        let bits = if wide { 64 } else { 32 };
        let s = shift & (bits - 1);
        if s == 0 {
            self.mov_reg(wide, rd, rn)
        } else {
            self.ubfm(wide, rd, rn, s, bits - 1)
        }
    }

    pub fn asr_imm(&mut self, wide: bool, rd: u8, rn: u8, shift: u8) -> Result<u32, ()> {
        let bits = if wide { 64 } else { 32 };
        let s = shift & (bits - 1);
        if s == 0 {
            self.mov_reg(wide, rd, rn)
        } else {
            self.sbfm(wide, rd, rn, s, bits - 1)
        }
    }

    // ---- Conditional select ----

    fn cond_sel(&mut self, wide: bool, op: bool, op2: u32, rd: u8, rn: u8, rm: u8, cond: Cond) -> Result<u32, ()> {
        self.emit(
            0x1a80_0000
                | (Self::sf(wide) << 31)
                | (u32::from(op) << 30)
                | (u32::from(rm & 31) << 16)
                | ((cond as u32) << 12)
                | ((op2 & 3) << 10)
                | (u32::from(rn & 31) << 5)
                | u32::from(rd & 31),
        )
    }

    pub fn csel(&mut self, wide: bool, rd: u8, rn: u8, rm: u8, cond: Cond) -> Result<u32, ()> {
        self.cond_sel(wide, false, 0, rd, rn, rm, cond)
    }

    pub fn csinc(&mut self, wide: bool, rd: u8, rn: u8, rm: u8, cond: Cond) -> Result<u32, ()> {
        self.cond_sel(wide, false, 1, rd, rn, rm, cond)
    }

    pub fn csinv(&mut self, wide: bool, rd: u8, rn: u8, rm: u8, cond: Cond) -> Result<u32, ()> {
        self.cond_sel(wide, true, 0, rd, rn, rm, cond)
    }

    pub fn cset(&mut self, wide: bool, rd: u8, cond: Cond) -> Result<u32, ()> {
        self.csinc(wide, rd, XZR, XZR, cond.invert())
    }

    pub fn csetm(&mut self, wide: bool, rd: u8, cond: Cond) -> Result<u32, ()> {
        self.csinv(wide, rd, XZR, XZR, cond.invert())
    }

    // ---- Multiply & Bit Manipulation ----

    pub fn mul(&mut self, wide: bool, rd: u8, rn: u8, rm: u8) -> Result<u32, ()> {
        self.emit(
            0x1b00_0000
                | (Self::sf(wide) << 31)
                | (u32::from(rm & 31) << 16)
                | (u32::from(XZR) << 10)
                | (u32::from(rn & 31) << 5)
                | u32::from(rd & 31),
        )
    }

    pub fn smulh(&mut self, rd: u8, rn: u8, rm: u8) -> Result<u32, ()> {
        self.emit(0x9b40_7c00 | (u32::from(rm & 31) << 16) | (u32::from(rn & 31) << 5) | u32::from(rd & 31))
    }

    pub fn umulh(&mut self, rd: u8, rn: u8, rm: u8) -> Result<u32, ()> {
        self.emit(0x9bc0_7c00 | (u32::from(rm & 31) << 16) | (u32::from(rn & 31) << 5) | u32::from(rd & 31))
    }

    pub fn msub(&mut self, wide: bool, rd: u8, rn: u8, rm: u8, ra: u8) -> Result<u32, ()> {
        self.emit(
            0x1b00_8000
                | (Self::sf(wide) << 31)
                | (u32::from(rm & 31) << 16)
                | (u32::from(ra & 31) << 10)
                | (u32::from(rn & 31) << 5)
                | u32::from(rd & 31),
        )
    }

    pub fn udiv(&mut self, wide: bool, rd: u8, rn: u8, rm: u8) -> Result<u32, ()> {
        self.emit(
            0x1ac0_0800
                | (Self::sf(wide) << 31)
                | (u32::from(rm & 31) << 16)
                | (u32::from(rn & 31) << 5)
                | u32::from(rd & 31),
        )
    }

    pub fn sdiv(&mut self, wide: bool, rd: u8, rn: u8, rm: u8) -> Result<u32, ()> {
        self.emit(
            0x1ac0_0c00
                | (Self::sf(wide) << 31)
                | (u32::from(rm & 31) << 16)
                | (u32::from(rn & 31) << 5)
                | u32::from(rd & 31),
        )
    }

    pub fn extr(&mut self, wide: bool, rd: u8, rn: u8, rm: u8, lsb: u8) -> Result<u32, ()> {
        let sf = Self::sf(wide);
        let imms = if wide { lsb & 63 } else { lsb & 31 };
        self.emit(
            0x1380_0000
                | (sf << 31)
                | (sf << 22)
                | (u32::from(rm & 31) << 16)
                | (u32::from(imms) << 10)
                | (u32::from(rn & 31) << 5)
                | u32::from(rd & 31),
        )
    }

    pub fn cnt_8b(&mut self, vd: u8, vn: u8) -> Result<u32, ()> {
        self.emit(0x0e20_5800 | (u32::from(vn & 31) << 5) | u32::from(vd & 31))
    }

    pub fn addv_8b(&mut self, vd: u8, vn: u8) -> Result<u32, ()> {
        self.emit(0x0e31_b800 | (u32::from(vn & 31) << 5) | u32::from(vd & 31))
    }

    pub fn umov_b0(&mut self, wd: u8, vn: u8) -> Result<u32, ()> {
        self.emit(0x0e01_3c00 | (u32::from(vn & 31) << 5) | u32::from(wd & 31))
    }

    pub fn rbit(&mut self, wide: bool, rd: u8, rn: u8) -> Result<u32, ()> {
        self.emit(0x5ac0_0000 | (Self::sf(wide) << 31) | (u32::from(rn & 31) << 5) | u32::from(rd & 31))
    }

    pub fn clz(&mut self, wide: bool, rd: u8, rn: u8) -> Result<u32, ()> {
        self.emit(0x5ac0_1000 | (Self::sf(wide) << 31) | (u32::from(rn & 31) << 5) | u32::from(rd & 31))
    }

    pub fn rev(&mut self, wide: bool, rd: u8, rn: u8) -> Result<u32, ()> {
        let base = if wide { 0xdac0_0c00 } else { 0x5ac0_0800 };
        self.emit(base | (u32::from(rn & 31) << 5) | u32::from(rd & 31))
    }

    // ---- Memory Load / Store ----

    pub fn ldr_uimm(&mut self, bytes: u8, rt: u8, rn: u8, byte_off: u32) -> Result<u32, ()> {
        let sz = Self::size_bits(bytes)?;
        if byte_off & (u32::from(bytes) - 1) != 0 {
            return Err(());
        }
        let imm12 = byte_off >> sz;
        if imm12 >= 4096 {
            return Err(());
        }
        self.emit((sz << 30) | 0x3940_0000 | (imm12 << 10) | (u32::from(rn & 31) << 5) | u32::from(rt & 31))
    }

    pub fn str_uimm(&mut self, bytes: u8, rt: u8, rn: u8, byte_off: u32) -> Result<u32, ()> {
        let sz = Self::size_bits(bytes)?;
        if byte_off & (u32::from(bytes) - 1) != 0 {
            return Err(());
        }
        let imm12 = byte_off >> sz;
        if imm12 >= 4096 {
            return Err(());
        }
        self.emit((sz << 30) | 0x3900_0000 | (imm12 << 10) | (u32::from(rn & 31) << 5) | u32::from(rt & 31))
    }

    pub fn ldur(&mut self, bytes: u8, rt: u8, rn: u8, simm9: i16) -> Result<u32, ()> {
        let sz = Self::size_bits(bytes)?;
        if !(-256..=255).contains(&simm9) {
            return Err(());
        }
        self.emit(
            (sz << 30)
                | 0x3840_0000
                | (((simm9 as u32) & 0x1ff) << 12)
                | (u32::from(rn & 31) << 5)
                | u32::from(rt & 31),
        )
    }

    pub fn stur(&mut self, bytes: u8, rt: u8, rn: u8, simm9: i16) -> Result<u32, ()> {
        let sz = Self::size_bits(bytes)?;
        if !(-256..=255).contains(&simm9) {
            return Err(());
        }
        self.emit(
            (sz << 30)
                | 0x3800_0000
                | (((simm9 as u32) & 0x1ff) << 12)
                | (u32::from(rn & 31) << 5)
                | u32::from(rt & 31),
        )
    }

    fn mem_indexed(&mut self, bytes: u8, opc: u32, idx_mode: u32, rt: u8, rn: u8, simm9: i16) -> Result<u32, ()> {
        let sz = Self::size_bits(bytes)?;
        if rt >= 32 || rn >= 32 || !(-256..=255).contains(&simm9) {
            return Err(());
        }
        self.emit(
            (sz << 30)
                | 0x3800_0000
                | ((opc & 3) << 22)
                | (((simm9 as u32) & 0x1ff) << 12)
                | ((idx_mode & 3) << 10)
                | (u32::from(rn) << 5)
                | u32::from(rt),
        )
    }

    /// `STR rt, [rn, #simm9]!` (pre-index writeback, `idx = 0b11`, `opc = 0b00`).
    pub fn str_pre(&mut self, bytes: u8, rt: u8, rn: u8, simm9: i16) -> Result<u32, ()> {
        self.mem_indexed(bytes, 0b00, 0b11, rt, rn, simm9)
    }

    /// `LDR rt, [rn], #simm9` (post-index writeback, `idx = 0b01`, `opc = 0b01`).
    pub fn ldr_post(&mut self, bytes: u8, rt: u8, rn: u8, simm9: i16) -> Result<u32, ()> {
        self.mem_indexed(bytes, 0b01, 0b01, rt, rn, simm9)
    }

    pub fn ldr_reg(&mut self, bytes: u8, rt: u8, rn: u8, rm: u8, shift: u8) -> Result<u32, ()> {
        let sz = Self::size_bits(bytes)?;
        let s_bit = if shift == 0 {
            0u32
        } else if u32::from(shift) == sz {
            1u32
        } else {
            return Err(());
        };
        self.emit(
            (sz << 30)
                | 0x3860_6800
                | (u32::from(rm & 31) << 16)
                | (s_bit << 12)
                | (u32::from(rn & 31) << 5)
                | u32::from(rt & 31),
        )
    }

    pub fn str_reg(&mut self, bytes: u8, rt: u8, rn: u8, rm: u8, shift: u8) -> Result<u32, ()> {
        let sz = Self::size_bits(bytes)?;
        let s_bit = if shift == 0 {
            0u32
        } else if u32::from(shift) == sz {
            1u32
        } else {
            return Err(());
        };
        self.emit(
            (sz << 30)
                | 0x3820_6800
                | (u32::from(rm & 31) << 16)
                | (s_bit << 12)
                | (u32::from(rn & 31) << 5)
                | u32::from(rt & 31),
        )
    }

    pub fn ldrs_uimm(&mut self, bytes: u8, wide: bool, rt: u8, rn: u8, byte_off: u32) -> Result<u32, ()> {
        if bytes > 4 || (bytes == 4 && !wide) {
            return Err(());
        }
        let sz = Self::size_bits(bytes)?;
        if byte_off & (u32::from(bytes) - 1) != 0 {
            return Err(());
        }
        let imm12 = byte_off >> sz;
        if imm12 >= 4096 {
            return Err(());
        }
        let opc = if wide { 2u32 } else { 3u32 };
        self.emit(
            (sz << 30)
                | 0x3900_0000
                | (opc << 22)
                | (imm12 << 10)
                | (u32::from(rn & 31) << 5)
                | u32::from(rt & 31),
        )
    }

    pub fn ldurs(&mut self, bytes: u8, wide: bool, rt: u8, rn: u8, simm9: i16) -> Result<u32, ()> {
        if bytes > 4 || (bytes == 4 && !wide) {
            return Err(());
        }
        let sz = Self::size_bits(bytes)?;
        if !(-256..=255).contains(&simm9) {
            return Err(());
        }
        let opc = if wide { 2u32 } else { 3u32 };
        self.emit(
            (sz << 30)
                | 0x3800_0000
                | (opc << 22)
                | (((simm9 as u32) & 0x1ff) << 12)
                | (u32::from(rn & 31) << 5)
                | u32::from(rt & 31),
        )
    }

    pub fn ldrs_reg(&mut self, bytes: u8, wide: bool, rt: u8, rn: u8, rm: u8, shift: u8) -> Result<u32, ()> {
        if bytes > 4 || (bytes == 4 && !wide) {
            return Err(());
        }
        let sz = Self::size_bits(bytes)?;
        let s_bit = if shift == 0 {
            0u32
        } else if u32::from(shift) == sz {
            1u32
        } else {
            return Err(());
        };
        let opc = if wide { 2u32 } else { 3u32 };
        self.emit(
            (sz << 30)
                | 0x3820_6800
                | (opc << 22)
                | (u32::from(rm & 31) << 16)
                | (s_bit << 12)
                | (u32::from(rn & 31) << 5)
                | u32::from(rt & 31),
        )
    }

    // ---- SIMD & FP Move / Bitwise / Load-Store ----

    #[inline(always)]
    const fn fp_size_opc(bytes: u8) -> Result<(u32, u32), ()> {
        match bytes {
            4 => Ok((2, 0)),
            8 => Ok((3, 0)),
            16 => Ok((0, 1)),
            _ => Err(()),
        }
    }

    /// `ORR Vd.16B, Vn.16B, Vn.16B` (`MOV Vd.16B, Vn.16B`).
    pub fn mov_vec16(&mut self, vd: u8, vn: u8) -> Result<u32, ()> {
        let v = u32::from(vn & 31);
        self.emit(0x4ea0_1c00 | (v << 16) | (v << 5) | u32::from(vd & 31))
    }

    /// `EOR Vd.16B, Vn.16B, Vm.16B`.
    pub fn eor_vec16(&mut self, vd: u8, vn: u8, vm: u8) -> Result<u32, ()> {
        self.emit(0x6e20_1c00 | (u32::from(vm & 31) << 16) | (u32::from(vn & 31) << 5) | u32::from(vd & 31))
    }

    /// `INS Vd.S[0], Vn.S[0]` (preserves bits `[127:32]` of `Vd`).
    pub fn ins_s0(&mut self, vd: u8, vn: u8) -> Result<u32, ()> {
        self.emit(0x6e04_0400 | (u32::from(vn & 31) << 5) | u32::from(vd & 31))
    }

    /// `INS Vd.D[0], Vn.D[0]` (preserves bits `[127:64]` of `Vd`).
    pub fn ins_d0(&mut self, vd: u8, vn: u8) -> Result<u32, ()> {
        self.emit(0x6e08_0400 | (u32::from(vn & 31) << 5) | u32::from(vd & 31))
    }

    /// `FMOV Dd, Dn` (copies `[63:0]` and zeroes bits `[127:64]` of `Vd`).
    pub fn fmov_d(&mut self, vd: u8, vn: u8) -> Result<u32, ()> {
        self.emit(0x1e60_4000 | (u32::from(vn & 31) << 5) | u32::from(vd & 31))
    }

    /// `FMOV Sd, Wn` (zeroes bits `[127:32]` of `Vd`).
    pub fn fmov_s_from_w(&mut self, vd: u8, wn: u8) -> Result<u32, ()> {
        self.emit(0x1e27_0000 | (u32::from(wn & 31) << 5) | u32::from(vd & 31))
    }

    /// `FMOV Wd, Sn` (zeroes bits `[63:32]` of `Xd`).
    pub fn fmov_w_from_s(&mut self, wd: u8, vn: u8) -> Result<u32, ()> {
        self.emit(0x1e26_0000 | (u32::from(vn & 31) << 5) | u32::from(wd & 31))
    }

    /// `FMOV Dd, Xn` (zeroes bits `[127:64]` of `Vd`).
    pub fn fmov_d_from_x(&mut self, vd: u8, xn: u8) -> Result<u32, ()> {
        self.emit(0x9e67_0000 | (u32::from(xn & 31) << 5) | u32::from(vd & 31))
    }

    /// `FMOV Xd, Dn`.
    pub fn fmov_x_from_d(&mut self, xd: u8, vn: u8) -> Result<u32, ()> {
        self.emit(0x9e66_0000 | (u32::from(vn & 31) << 5) | u32::from(xd & 31))
    }

    pub fn ldr_fp_uimm(&mut self, bytes: u8, vt: u8, rn: u8, byte_off: u32) -> Result<u32, ()> {
        let (sz, opc_hi) = Self::fp_size_opc(bytes)?;
        if byte_off & (u32::from(bytes) - 1) != 0 {
            return Err(());
        }
        let imm12 = byte_off >> bytes.trailing_zeros();
        if imm12 >= 4096 {
            return Err(());
        }
        self.emit((sz << 30) | 0x3d40_0000 | (opc_hi << 23) | (imm12 << 10) | (u32::from(rn & 31) << 5) | u32::from(vt & 31))
    }

    pub fn str_fp_uimm(&mut self, bytes: u8, vt: u8, rn: u8, byte_off: u32) -> Result<u32, ()> {
        let (sz, opc_hi) = Self::fp_size_opc(bytes)?;
        if byte_off & (u32::from(bytes) - 1) != 0 {
            return Err(());
        }
        let imm12 = byte_off >> bytes.trailing_zeros();
        if imm12 >= 4096 {
            return Err(());
        }
        self.emit((sz << 30) | 0x3d00_0000 | (opc_hi << 23) | (imm12 << 10) | (u32::from(rn & 31) << 5) | u32::from(vt & 31))
    }

    pub fn ldur_fp(&mut self, bytes: u8, vt: u8, rn: u8, simm9: i16) -> Result<u32, ()> {
        let (sz, opc_hi) = Self::fp_size_opc(bytes)?;
        if !(-256..=255).contains(&simm9) {
            return Err(());
        }
        self.emit(
            (sz << 30)
                | 0x3c40_0000
                | (opc_hi << 23)
                | (((simm9 as u32) & 0x1ff) << 12)
                | (u32::from(rn & 31) << 5)
                | u32::from(vt & 31),
        )
    }

    pub fn stur_fp(&mut self, bytes: u8, vt: u8, rn: u8, simm9: i16) -> Result<u32, ()> {
        let (sz, opc_hi) = Self::fp_size_opc(bytes)?;
        if !(-256..=255).contains(&simm9) {
            return Err(());
        }
        self.emit(
            (sz << 30)
                | 0x3c00_0000
                | (opc_hi << 23)
                | (((simm9 as u32) & 0x1ff) << 12)
                | (u32::from(rn & 31) << 5)
                | u32::from(vt & 31),
        )
    }

    pub fn ldr_fp_reg(&mut self, bytes: u8, vt: u8, rn: u8, rm: u8, shift: u8) -> Result<u32, ()> {
        let (sz, opc_hi) = Self::fp_size_opc(bytes)?;
        let s_bit = if shift == 0 {
            0u32
        } else if shift == bytes.trailing_zeros() as u8 {
            1u32
        } else {
            return Err(());
        };
        self.emit(
            (sz << 30)
                | 0x3c60_6800
                | (opc_hi << 23)
                | (u32::from(rm & 31) << 16)
                | (s_bit << 12)
                | (u32::from(rn & 31) << 5)
                | u32::from(vt & 31),
        )
    }

    pub fn str_fp_reg(&mut self, bytes: u8, vt: u8, rn: u8, rm: u8, shift: u8) -> Result<u32, ()> {
        let (sz, opc_hi) = Self::fp_size_opc(bytes)?;
        let s_bit = if shift == 0 {
            0u32
        } else if shift == bytes.trailing_zeros() as u8 {
            1u32
        } else {
            return Err(());
        };
        self.emit(
            (sz << 30)
                | 0x3c20_6800
                | (opc_hi << 23)
                | (u32::from(rm & 31) << 16)
                | (s_bit << 12)
                | (u32::from(rn & 31) << 5)
                | u32::from(vt & 31),
        )
    }

    // ---- LSE Atomics & Barriers ----

    pub fn swpal(&mut self, bytes: u8, rs: u8, rt: u8, rn: u8) -> Result<u32, ()> {
        let sz = Self::size_bits(bytes)?;
        self.emit(
            (sz << 30)
                | 0x38e0_8000
                | (u32::from(rs & 31) << 16)
                | (u32::from(rn & 31) << 5)
                | u32::from(rt & 31),
        )
    }

    pub fn ld_atomic_al(&mut self, op: AtomicOp, bytes: u8, rs: u8, rt: u8, rn: u8) -> Result<u32, ()> {
        let sz = Self::size_bits(bytes)?;
        self.emit(
            (sz << 30)
                | 0x38e0_0000
                | (u32::from(rs & 31) << 16)
                | (u32::from(op as u8) << 12)
                | (u32::from(rn & 31) << 5)
                | u32::from(rt & 31),
        )
    }

    pub fn casal(&mut self, bytes: u8, rs: u8, rt: u8, rn: u8) -> Result<u32, ()> {
        let sz = Self::size_bits(bytes)?;
        self.emit(
            (sz << 30)
                | 0x08e0_fc00
                | (u32::from(rs & 31) << 16)
                | (u32::from(rn & 31) << 5)
                | u32::from(rt & 31),
        )
    }

    /// `CASPAL` (`wide = false`: 8-byte `w` pair, `wide = true`: 16-byte `x` pair).
    /// `rs` and `rt` must be even registers (`rs:rs+1` expected/old, `rt:rt+1` new).
    pub fn caspal(&mut self, wide: bool, rs: u8, rt: u8, rn: u8) -> Result<u32, ()> {
        debug_assert!(rs & 1 == 0 && rt & 1 == 0);
        self.emit(
            (u32::from(wide) << 30)
                | 0x0860_fc00
                | (u32::from(rs & 31) << 16)
                | (u32::from(rn & 31) << 5)
                | u32::from(rt & 31),
        )
    }

    pub fn dmb_ish(&mut self) -> Result<u32, ()> {
        self.emit(DMB_ISH)
    }

    pub fn dmb_ishld(&mut self) -> Result<u32, ()> {
        self.emit(DMB_ISHLD)
    }

    pub fn dmb_ishst(&mut self) -> Result<u32, ()> {
        self.emit(DMB_ISHST)
    }

    // ---- FlagM & System ----

    pub fn cfinv(&mut self) -> Result<u32, ()> {
        self.emit(CFINV)
    }

    pub fn rmif(&mut self, rn: u8, lsb: u8, nzcv_mask: u8) -> Result<u32, ()> {
        self.emit(
            0xba00_0400
                | (u32::from(lsb & 63) << 15)
                | (u32::from(rn & 31) << 5)
                | u32::from(nzcv_mask & 15),
        )
    }

    pub fn mrs_nzcv(&mut self, rt: u8) -> Result<u32, ()> {
        self.emit(0xd53b_4200 | u32::from(rt & 31))
    }

    pub fn msr_nzcv(&mut self, rt: u8) -> Result<u32, ()> {
        self.emit(0xd51b_4200 | u32::from(rt & 31))
    }

    pub fn svc(&mut self, imm16: u16) -> Result<u32, ()> {
        self.emit(0xd400_0001 | (u32::from(imm16) << 5))
    }

    pub fn brk(&mut self, imm16: u16) -> Result<u32, ()> {
        self.emit(0xd420_0000 | (u32::from(imm16) << 5))
    }

    // ---- Branches (emit with placeholder 0, patch later with patch_branch) ----

    pub fn b(&mut self, imm26: i32) -> Result<u32, ()> {
        self.emit(0x1400_0000 | ((imm26 as u32) & 0x03ff_ffff))
    }

    pub fn b_cond(&mut self, cond: Cond, imm19: i32) -> Result<u32, ()> {
        self.emit(0x5400_0000 | (((imm19 as u32) & 0x7_ffff) << 5) | (cond as u32))
    }

    pub fn cbz(&mut self, wide: bool, rt: u8, imm19: i32) -> Result<u32, ()> {
        self.emit(
            0x3400_0000
                | (Self::sf(wide) << 31)
                | (((imm19 as u32) & 0x7_ffff) << 5)
                | u32::from(rt & 31),
        )
    }

    pub fn cbnz(&mut self, wide: bool, rt: u8, imm19: i32) -> Result<u32, ()> {
        self.emit(
            0x3500_0000
                | (Self::sf(wide) << 31)
                | (((imm19 as u32) & 0x7_ffff) << 5)
                | u32::from(rt & 31),
        )
    }

    pub fn tbz(&mut self, rt: u8, bit: u8, imm14: i32) -> Result<u32, ()> {
        let b5 = u32::from(bit >> 5 & 1);
        let b40 = u32::from(bit & 31);
        self.emit(
            0x3600_0000
                | (b5 << 31)
                | (b40 << 19)
                | (((imm14 as u32) & 0x3fff) << 5)
                | u32::from(rt & 31),
        )
    }

    pub fn tbnz(&mut self, rt: u8, bit: u8, imm14: i32) -> Result<u32, ()> {
        let b5 = u32::from(bit >> 5 & 1);
        let b40 = u32::from(bit & 31);
        self.emit(
            0x3700_0000
                | (b5 << 31)
                | (b40 << 19)
                | (((imm14 as u32) & 0x3fff) << 5)
                | u32::from(rt & 31),
        )
    }
}
