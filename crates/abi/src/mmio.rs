//! Host-decoded MMIO instruction descriptor (`REQUEST_DECODE` / `REPLY_DECODE`) and per-vCPU EL1 decode cache.
//!
//! Used by the EL1 resident's `mmio::device` fallback whenever a translated memory access hits a device page without
//! a fast `Completion` or `StringCompletion` record, across both 64-bit and 32-bit compatibility modes.
//! The host decodes guest bytes once with `iced-x86`; the resident caches decoded records keyed by `(mode, rip, bytes)`
//! so repeated accesses pay zero extra host decode exits and self-modifying code can never hit a stale entry.

/// Resident → host MMIO decode request and reply codes (distinct from all other `REQUEST_*` codes).
pub const REQUEST_DECODE: u64 = 0x38;
pub const REPLY_DECODE: u64 = 0x38;

/// Offsets inside `STAGING_VA` for [`MmioDecodeReq`] and [`MmioInsn`].
pub const REQ_OFFSET: usize = 0;
pub const REPLY_OFFSET: usize = 64;

/// Register sentinel values for [`MmioInsn::reg`], [`MmioInsn::reg2`], [`MmioInsn::base`], [`MmioInsn::index`].
pub const NO_REG: u8 = 0xff;
/// [`MmioInsn::base`] value meaning RIP-relative addressing (`rip + len + disp`).
pub const RIP_REG: u8 = 16;

/// Operation classes for [`MmioInsn::op`].
pub mod op {
    pub const UNSUPPORTED: u8 = 0;
    /// `MOV`, `MOVZX` (`!SIGNED`), `MOVSX`/`MOVSXD` (`SIGNED`), `MOVNTI`, `MOVBE` (`aux == 1`).
    pub const MOV: u8 = 1;
    /// Binary ALU: `aux` in `0..=7` = `ADD`, `OR`, `ADC`, `SBB`, `AND`, `SUB`, `XOR`, `CMP`.
    pub const ALU: u8 = 2;
    /// `TEST m, r/imm` (read-only, sets flags as `AND`).
    pub const TEST: u8 = 3;
    /// `NOT m` (RMW, no flags modified).
    pub const NOT: u8 = 4;
    /// `NEG m` (RMW, flags as `0 - m`).
    pub const NEG: u8 = 5;
    /// `INC` (`aux == 0`) / `DEC` (`aux == 1`) `m` (RMW, preserves `CF`).
    pub const INC_DEC: u8 = 6;
    /// Shifts/rotates `m`: `aux` = `0:ROL`, `1:ROR`, `2:RCL`, `3:RCR`, `4:SHL/SAL`, `5:SHR`, `7:SAR`.
    /// Count from `imm` if `IMM_SRC`, else `CL`.
    pub const SHIFT: u8 = 7;
    /// Double-precision shifts `m, reg, imm8/CL`: `aux` = `0:SHLD`, `1:SHRD`.
    pub const SHLD_SHRD: u8 = 8;
    /// Bit test `m, imm8/reg`: `aux` = `0:BT`, `1:BTS`, `2:BTR`, `3:BTC`.
    /// Non-immediate form (`!IMM_SRC`) adjusts the word EA by signed `(sext(reg) >> log2(bits)) * mem_width`.
    pub const BIT: u8 = 9;
    /// `XCHG m, reg` (or `reg, m`): reads `m`, writes `reg`, writes old `m` into `reg`, no flags.
    pub const XCHG: u8 = 10;
    /// `XADD m, reg`: reads `m`, writes `m + reg` to `m`, sets `ARITHMETIC` flags, writes old `m` into `reg`.
    pub const XADD: u8 = 11;
    /// `CMPXCHG m, reg`: compares `rAX - m`; if equal writes `reg` to `m`, else writes old `m` to `m` and `rAX`.
    pub const CMPXCHG: u8 = 12;
    /// `CMOVcc reg, m` (`aux` = `cc` `0..=15`): always reads `m`, conditionally writes `reg` (32-bit zero-extends).
    pub const CMOV: u8 = 13;
    /// `SETcc m8` (`aux` = `cc` `0..=15`): pure 1-byte store of 0 or 1.
    pub const SETCC: u8 = 14;
    /// `BSF` (`aux == 0`), `BSR` (`aux == 1`), `TZCNT` (`aux == 2`), `LZCNT` (`aux == 3`) `reg, m`.
    pub const BITSCAN: u8 = 15;
    /// Signed `IMUL reg, m` (`!IMM_SRC`) or `IMUL reg, m, imm` (`IMM_SRC`).
    pub const IMUL: u8 = 16;
    /// 1-operand `MUL` (`0`), `IMUL` (`1`), `DIV` (`2`), `IDIV` (`3`) with memory operand `m`.
    pub const MUL_DIV: u8 = 17;
    /// `PUSH m` (`HAS_MEM`) or `PUSH r/imm` onto an MMIO stack (`!HAS_MEM`).
    pub const PUSH: u8 = 18;
    /// `POP m` (`HAS_MEM`) or `POP r` from an MMIO stack (`!HAS_MEM`).
    pub const POP: u8 = 19;
    /// Near indirect `JMP m` (`aux == 0`) or `CALL m` (`aux == 1`).
    pub const CALL_JMP: u8 = 20;
    /// Scalar/vector SSE/AVX moves (`mem_width` 4/8/16/32):
    /// `aux == 0`: zero-extending load / plain store (`MOVD`, `MOVQ`, `MOVSS`, `MOVSD`, `MOVUPS`, `MOVDQU`, `MOVAPS`, `V*`);
    /// `aux == 1`: low-64 merge load (`MOVLPS`/`MOVLPD` preserving `xmm[1]`);
    /// `aux == 2`: high-64 load/store (`MOVHPS`/`MOVHPD` lane `xmm[1]`).
    pub const SSE_MOV: u8 = 21;
}

/// Bitflags for [`MmioInsn::flags`].
pub mod flags {
    /// Memory operand is the destination (store or RMW); clear when memory is source.
    pub const MEM_DST: u16 = 1 << 0;
    /// 8-bit register `reg` is a high byte (`AH`/`CH`/`DH`/`BH`, encoded with `reg` in `0..4`).
    pub const HIGH_REG: u16 = 1 << 1;
    /// Instruction has a `LOCK` prefix.
    pub const LOCK: u16 = 1 << 2;
    /// Sign-extend (`MOVSX`/`MOVSXD`).
    pub const SIGNED: u16 = 1 << 3;
    /// 32-bit effective address size (`bits == 32` without `0x67`, or `bits == 64` with `0x67`).
    pub const ADDR32: u16 = 1 << 4;
    /// 16-bit effective address size (`bits == 32` with `0x67`).
    pub const ADDR16: u16 = 1 << 5;
    /// Source operand (or shift/bit count) is `imm` rather than `reg`.
    pub const IMM_SRC: u16 = 1 << 6;
    /// VEX-encoded instruction: 128-bit vector loads zero upper 128 bits of YMM (`frame::AVX_HIGH`).
    pub const VEX: u16 = 1 << 7;
    /// Requires 16/32-byte alignment (`MOVAPS`/`MOVAPD`/`MOVDQA`/`VMOVAPS`/`VMOVAPD`/`VMOVDQA`): `#GP(0)` if misaligned.
    pub const ALIGNED: u16 = 1 << 8;
    /// Instruction has an explicit memory operand (`false` for `PUSH r/imm` or `POP r` hitting an MMIO stack).
    pub const HAS_MEM: u16 = 1 << 9;
    /// Explicit memory operand is written (store or RMW).
    pub const WRITE_MEM: u16 = 1 << 10;
    /// Explicit memory operand is read (load or RMW).
    pub const READ_MEM: u16 = 1 << 11;
}

/// Request written by the resident at `STAGING_VA + REQ_OFFSET`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MmioDecodeReq {
    /// Code segment bitness: `64` or `32`.
    pub bits: u32,
    /// Number of valid bytes in `bytes` (`1..=15`).
    pub len: u32,
    pub bytes: [u8; 16],
}

/// Compact decoded MMIO instruction written by the host at `STAGING_VA + REPLY_OFFSET`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MmioInsn {
    pub op: u8,
    pub len: u8,
    pub mem_width: u8,
    pub reg_width: u8,
    pub flags: u16,
    pub aux: u8,
    pub seg: u8,
    pub reg: u8,
    pub reg2: u8,
    pub base: u8,
    pub index: u8,
    pub scale: u8,
    pub _pad: [u8; 3],
    pub disp: u64,
    pub imm: u64,
}

impl MmioInsn {
    pub const UNSUPPORTED: Self = Self {
        op: op::UNSUPPORTED,
        len: 0,
        mem_width: 0,
        reg_width: 0,
        flags: 0,
        aux: 0,
        seg: 0,
        reg: NO_REG,
        reg2: NO_REG,
        base: NO_REG,
        index: NO_REG,
        scale: 0,
        _pad: [0; 3],
        disp: 0,
        imm: 0,
    };

    #[inline(always)]
    pub const fn has(self, f: u16) -> bool {
        self.flags & f != 0
    }
}

/// Per-vCPU direct-mapped EL1 decode cache entry (64 bytes).
#[repr(C, align(64))]
#[derive(Clone, Copy, Debug, Default)]
pub struct MmioCacheEntry {
    pub rip: u64,
    /// `((bits as u64) << 8) | (len as u64)`, 0 when empty.
    pub mode_len: u64,
    pub bytes: [u8; 16],
    pub insn: MmioInsn,
}

pub const CACHE_ENTRIES: usize = 64;
pub const CACHE_BYTES: usize = CACHE_ENTRIES * core::mem::size_of::<MmioCacheEntry>();

#[repr(C, align(64))]
pub struct MmioCache {
    pub entries: [MmioCacheEntry; CACHE_ENTRIES],
}

impl MmioCache {
    #[inline(always)]
    fn slot(rip: u64) -> usize {
        ((rip ^ (rip >> 6) ^ (rip >> 12)) as usize) & (CACHE_ENTRIES - 1)
    }

    pub fn lookup(&self, bits: u32, rip: u64, fetched: &[u8]) -> Option<MmioInsn> {
        let e = &self.entries[Self::slot(rip)];
        if e.rip != rip || e.mode_len == 0 {
            return None;
        }
        let len = (e.mode_len & 0xff) as usize;
        if (e.mode_len >> 8) != u64::from(bits) || len == 0 || len > 15 || len > fetched.len() {
            return None;
        }
        if e.bytes[..len] != fetched[..len] {
            return None;
        }
        Some(e.insn)
    }

    pub fn insert(&mut self, bits: u32, rip: u64, fetched: &[u8], insn: MmioInsn) {
        let len = usize::from(insn.len);
        if len == 0 || len > 15 || len > fetched.len() {
            return;
        }
        let e = &mut self.entries[Self::slot(rip)];
        e.rip = rip;
        e.mode_len = (u64::from(bits) << 8) | u64::from(insn.len);
        e.bytes = [0; 16];
        e.bytes[..len].copy_from_slice(&fetched[..len]);
        e.insn = insn;
    }
}

const _: () = {
    use crate::execution as e;
    assert!(core::mem::size_of::<MmioInsn>() == 32);
    assert!(core::mem::size_of::<MmioCacheEntry>() == 64);
    assert!(CACHE_BYTES == 4096);
    assert!(REQ_OFFSET + core::mem::size_of::<MmioDecodeReq>() <= REPLY_OFFSET);
    assert!(REPLY_OFFSET + core::mem::size_of::<MmioInsn>() <= e::STAGING_BYTES);
    let taken = [
        e::REQUEST_TRANSLATE,
        e::REQUEST_STEP,
        e::REQUEST_CHECK_TRANSLATE,
        e::REQUEST_DEVICE,
        e::REQUEST_ENTROPY,
        e::REQUEST_PORT,
        e::REQUEST_PAGE,
        e::REQUEST_IRQ,
        e::REQUEST_DEVICE_POLL,
        e::REQUEST_POWER_POLL,
        crate::interp::REQUEST_DECODE,
    ];
    let mut k = 0;
    while k < taken.len() {
        assert!(taken[k] != REQUEST_DECODE);
        k += 1;
    }
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_roundtrip_and_smc_invalidation() {
        let mut c = MmioCache {
            entries: [MmioCacheEntry::default(); CACHE_ENTRIES],
        };
        let bytes = [0x81, 0x4b, 0x10, 0xff, 0x00, 0x01, 0x00, 0x90];
        let insn = MmioInsn {
            op: op::ALU,
            len: 7,
            mem_width: 4,
            reg_width: 4,
            flags: flags::MEM_DST | flags::IMM_SRC | flags::HAS_MEM | flags::READ_MEM | flags::WRITE_MEM,
            aux: 1,
            seg: 3,
            base: 3,
            disp: 0x10,
            imm: 0x100ff,
            ..MmioInsn::UNSUPPORTED
        };
        assert_eq!(c.lookup(64, 0xffff_f800_03ff_5ecf, &bytes), None);
        c.insert(64, 0xffff_f800_03ff_5ecf, &bytes, insn);
        assert_eq!(c.lookup(64, 0xffff_f800_03ff_5ecf, &bytes), Some(insn));
        assert_eq!(c.lookup(32, 0xffff_f800_03ff_5ecf, &bytes), None);
        let mut modified = bytes;
        modified[3] = 0xfe;
        assert_eq!(c.lookup(64, 0xffff_f800_03ff_5ecf, &modified), None);
    }
}
