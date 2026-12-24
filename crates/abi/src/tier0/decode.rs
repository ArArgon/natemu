//! The decoder: one 64-bit-mode instruction from the bytes at RIP, fetched through [`Fetch::fetch`] as far as the
//! instruction needs them (a fetch never reaches past what the instruction's encoding has asked for, so a fault on the next
//! page is raised only for an instruction that crosses into it). Instructions outside the set come back as
//! [`DecodeOutcome::Stop`], system and faulting ones as [`DecodeOutcome::System`] or [`DecodeOutcome::Fault`], both before
//! any byte they do not need is fetched.
use super::{Access, DecodeOutcome, Fault, FaultKind, Fetch};

/// [`Insn::base`], [`Insn::index`]: none.
pub const NONE: u8 = 0xff;
/// [`Insn::base`]: RIP-relative.
pub const RIP: u8 = 16;

/// The segment prefix in force (in 64-bit mode CS/DS/ES/SS do not override FS/GS; in 32-bit mode the last prefix wins).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seg {
    None,
    Cs,
    Ds,
    Es,
    Ss,
    Fs,
    Gs,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Insn {
    /// The opcode: one byte, or `0x100 | b` for `0F b`.
    pub op: u16,
    pub len: u8,
    /// 66.
    pub opsize: bool,
    /// The REX byte (0x40..=0x4f) immediately before the opcode, else 0.
    pub rex: u8,
    /// The last of F2 and F3, else 0.
    pub rep: u8,
    pub lock: bool,
    pub seg: Seg,
    pub modrm: bool,
    pub md: u8,
    /// ModRM.reg with REX.R.
    pub reg: u8,
    /// ModRM.rm with REX.B (`md` 3: a register).
    pub rm: u8,
    /// The memory operand (`md` != 3): base ([`NONE`], [`RIP`], 0..15), index ([`NONE`], 0..15), scale (a shift) and
    /// displacement.
    pub base: u8,
    pub index: u8,
    pub scale: u8,
    pub disp: u64,
    /// The immediate, sign-extended to 64 bits (zero-extended: RET's imm16, a 16-bit MOV's; moffs, imm64 as they are).
    pub imm: u64,
}
impl Insn {
    pub const fn w(&self) -> bool {
        self.rex & 8 != 0
    }
    /// The operand size of a non-byte form: 8 (REX.W), 2 (66), else 4.
    pub const fn osz(&self) -> u8 {
        if self.w() {
            8
        } else if self.opsize {
            2
        } else {
            4
        }
    }
    /// A memory operand.
    pub const fn mem(&self) -> bool {
        self.modrm && self.md != 3
    }
    /// ModRM.reg without REX.R (a group's operation).
    pub const fn group(&self) -> u8 {
        self.reg & 7
    }
    /// The register an opcode names in its low bits (50+r, B8+r ...), with REX.B.
    pub const fn opreg(&self) -> u8 {
        (self.op as u8 & 7) | (self.rex & 1) << 3
    }
}

/// The canonical form for 48-bit linear addresses (4-level paging).
pub const fn canonical(va: u64) -> bool {
    ((va << 16) as i64 >> 16) as u64 == va
}

pub const fn fault(kind: FaultKind, address: u64, access: Access) -> DecodeOutcome {
    DecodeOutcome::Fault(Fault {
        kind,
        address,
        access,
    })
}

trait ByteSource {
    fn read_byte(&mut self) -> Result<u8, DecodeOutcome>;
    fn read_imm(&mut self, bytes: u32) -> Result<u64, DecodeOutcome>;
    fn len(&self) -> usize;
}

struct Code<'a, F: Fetch> {
    m: &'a mut F,
    rip: u64,
    buf: [u8; 15],
    have: usize,
    len: usize,
}
impl<F: Fetch> ByteSource for Code<'_, F> {
    fn read_byte(&mut self) -> Result<u8, DecodeOutcome> {
        if self.len == self.have {
            if self.have == 15 {
                // An instruction longer than 15 bytes: #GP(0).
                return Err(fault(FaultKind::Gp, self.rip, Access::Fetch));
            }
            let va = self.rip.wrapping_add(self.have as u64);
            if !canonical(va) || va < self.rip {
                return Err(fault(FaultKind::Gp, va, Access::Fetch));
            }
            // RIP's page first (up to 15 bytes), the next page only when the instruction reaches it.
            let n = if self.have == 0 {
                15usize.min(0x1000 - (va & 0xfff) as usize)
            } else {
                15 - self.have
            };
            self.m.fetch(va, &mut self.buf[self.have..self.have + n]).map_err(DecodeOutcome::Fault)?;
            self.have += n;
        }
        let b = self.buf[self.len];
        self.len += 1;
        Ok(b)
    }
    fn read_imm(&mut self, bytes: u32) -> Result<u64, DecodeOutcome> {
        let mut v = 0u64;
        for k in 0..bytes {
            v |= u64::from(self.read_byte()?) << (8 * k);
        }
        Ok(v)
    }
    fn len(&self) -> usize {
        self.len
    }
}

struct PageSlice<'a> {
    bytes: &'a [u8],
    rip: u64,
    len: usize,
    canonical_page: bool,
}
impl PageSlice<'_> {
    #[cold]
    fn fault_at_end(&self) -> DecodeOutcome {
        if self.len == 15 {
            fault(FaultKind::Gp, self.rip, Access::Fetch)
        } else {
            let va = self.rip.wrapping_add(self.len as u64);
            if !canonical(va) || va < self.rip {
                fault(FaultKind::Gp, va, Access::Fetch)
            } else {
                fault(FaultKind::PageFault, va, Access::Fetch)
            }
        }
    }
}
impl ByteSource for PageSlice<'_> {
    #[inline(always)]
    fn read_byte(&mut self) -> Result<u8, DecodeOutcome> {
        if self.len < 15 && self.len < self.bytes.len() {
            if !self.canonical_page {
                let va = self.rip.wrapping_add(self.len as u64);
                if !canonical(va) || va < self.rip {
                    return Err(fault(FaultKind::Gp, va, Access::Fetch));
                }
            }
            // SAFETY: checked `self.len < self.bytes.len()` just above.
            let b = unsafe { *self.bytes.get_unchecked(self.len) };
            self.len += 1;
            return Ok(b);
        }
        Err(self.fault_at_end())
    }
    #[inline(always)]
    fn read_imm(&mut self, bytes: u32) -> Result<u64, DecodeOutcome> {
        let n = bytes as usize;
        if self.canonical_page && self.len + n <= 15 && self.len + n <= self.bytes.len() {
            // SAFETY: checked `self.len + n <= self.bytes.len()` just above.
            let p = unsafe { self.bytes.as_ptr().add(self.len) };
            let v = match bytes {
                1 => unsafe { u64::from(*p) },
                2 => unsafe { u64::from(p.cast::<u16>().read_unaligned().to_le()) },
                4 => unsafe { u64::from(p.cast::<u32>().read_unaligned().to_le()) },
                8 => unsafe { p.cast::<u64>().read_unaligned().to_le() },
                _ => unreachable!(),
            };
            self.len += n;
            return Ok(v);
        }
        let mut v = 0u64;
        for k in 0..bytes {
            v |= u64::from(self.read_byte()?) << (8 * k);
        }
        Ok(v)
    }
    #[inline(always)]
    fn len(&self) -> usize {
        self.len
    }
}

#[inline(always)]
fn imm_from<S: ByteSource>(c: &mut S, bytes: u32) -> Result<u64, DecodeOutcome> {
    c.read_imm(bytes)
}

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum Imm {
    No = 0,
    /// 8 bits, sign-extended.
    B = 1,
    /// 16 bits, zero-extended.
    W = 2,
    /// 16 bits with 66, else 32, sign-extended.
    Z = 3,
    /// 32 bits, sign-extended (rel32).
    D = 4,
    /// The operand size's: 16, 32 or 64 bits (B8+r).
    V = 5,
    /// 64 bits (moffs).
    Q = 6,
    /// F6/F7: TEST's immediate for /0 and /1, else none.
    Group3 = 7,
}
enum Shape {
    Run(bool, Imm),
    Stop,
    System,
}

const fn shape(op: u16) -> Shape {
    use Imm::*;
    use Shape::*;
    match op {
        0x00..=0x3f => match op & 7 {
            0..=3 => Run(true, No),
            4 => Run(false, B),
            5 => Run(false, Z),
            _ => Stop,
        },
        0x40..=0x4f => Run(false, No),
        0x50..=0x5f => Run(false, No),
        0x63 => Run(true, No),
        0x68 => Run(false, Z),
        0x6a => Run(false, B),
        0x69 => Run(true, Z),
        0x6b => Run(true, B),
        0x6c..=0x6f => System,
        0x70..=0x7f => Run(false, B),
        0x80 | 0x83 => Run(true, B),
        0x81 => Run(true, Z),
        0x84..=0x8d | 0x8f => Run(true, No),
        0x90..=0x99 | 0x9c | 0x9e | 0x9f => Run(false, No),
        0xa0..=0xa3 => Run(false, Q),
        0xa4..=0xa7 | 0xaa..=0xaf => Run(false, No),
        0xa8 => Run(false, B),
        0xa9 => Run(false, Z),
        0xb0..=0xb7 => Run(false, B),
        0xb8..=0xbf => Run(false, V),
        0xc0 | 0xc1 => Run(true, B),
        0xc2 => Run(false, W),
        0xc3 | 0xc9 => Run(false, No),
        0xc6 => Run(true, B),
        0xc7 => Run(true, Z),
        0xcc | 0xcd | 0xcf | 0xf1 | 0xf4 | 0xfa | 0xfb | 0xe4..=0xe7 | 0xec..=0xef => System,
        0xd0..=0xd3 | 0xd7 => Run(true, No),
        0xe0..=0xe3 => Run(false, B),
        0xe8 | 0xe9 => Run(false, D),
        0xeb => Run(false, B),
        0xf5 | 0xf8 | 0xf9 | 0xfc | 0xfd => Run(false, No),
        0xf6 | 0xf7 => Run(true, Group3),
        0xfe | 0xff => Run(true, No),
        // 0F: SLDT.., LGDT.. (and every 0F 01 form), SYSCALL, CLTS, SYSRET, INVD, WBINVD, UD2, MOV CR/DR, WRMSR, RDTSC,
        // RDMSR, RDPMC, SYSENTER, SYSEXIT, GETSEC, CPUID, UD1, UD0.
        0x100 | 0x101 | 0x105..=0x109 | 0x10b | 0x120..=0x123 | 0x130..=0x135 | 0x137 | 0x1a2 | 0x1b9 | 0x1ff => System,
        // PREFETCH*, the hint NOPs (0F 18-1F, ENDBR64 among them).
        0x10d | 0x118..=0x11f => Run(true, No),
        // Leaf SSE moves & bitwise XORs.
        0x110 | 0x111 | 0x128 | 0x129 | 0x157 | 0x16e | 0x16f | 0x17e | 0x17f | 0x1d6 | 0x1ef => {
            Run(true, No)
        }
        0x140..=0x14f | 0x190..=0x19f => Run(true, No),
        0x180..=0x18f => Run(false, D),
        0x1a3 | 0x1a5 | 0x1ab | 0x1ad | 0x1ae | 0x1b3 | 0x1b8 | 0x1bb | 0x1af | 0x1b0 | 0x1b1 | 0x1b6 | 0x1b7 | 0x1be | 0x1bf | 0x1c0 | 0x1c1 | 0x1c3 | 0x1c7 => {
            Run(true, No)
        }
        0x1a4 | 0x1ac | 0x1ba => Run(true, B),
        0x1bc | 0x1bd => Run(true, No),
        0x1c8..=0x1cf => Run(false, No),
        _ => Stop,
    }
}
const fn build_shape_lut() -> [u8; 512] {
    let mut lut = [0xffu8; 512];
    let mut op = 0usize;
    while op < 512 {
        lut[op] = match shape(op as u16) {
            Shape::Run(modrm, imm) => ((modrm as u8) << 3) | (imm as u8),
            Shape::Stop => 0xff,
            Shape::System => 0xfe,
        };
        op += 1;
    }
    lut
}

static SHAPE_LUT: [u8; 512] = build_shape_lut();

/// Near branches: with 66 they are Stop (Intel ignores it in 64-bit mode, AMD does not; in 32-bit mode it is 16-bit).
const fn near_branch(op: u16) -> bool {
    matches!(op, 0x70..=0x7f | 0x180..=0x18f | 0xc2 | 0xc3 | 0xc9 | 0xe0..=0xe3 | 0xe8 | 0xe9 | 0xeb)
}

/// Decodes the instruction at `rip` (64-bit mode).
pub fn decode<F: Fetch>(m: &mut F, rip: u64) -> Result<Insn, DecodeOutcome> {
    decode_mode(m, rip, false)
}

/// Decodes the instruction at `rip` in 64-bit (`bits32 = false`) or 32-bit (`bits32 = true`) mode.
pub fn decode_mode<F: Fetch>(m: &mut F, rip: u64, bits32: bool) -> Result<Insn, DecodeOutcome> {
    let mut c = Code {
        m,
        rip,
        buf: [0; 15],
        have: 0,
        len: 0,
    };
    decode_with(&mut c, bits32)
}

/// Decodes one instruction from a single-page slice `bytes` starting at `rip` (64-bit mode).
/// Returns `Fault(PageFault)` if the instruction needs bytes past `bytes.len()`.
pub fn decode_in_page(bytes: &[u8], rip: u64) -> Result<Insn, DecodeOutcome> {
    decode_in_page_mode(bytes, rip, false)
}

/// Decodes one instruction from a single-page slice `bytes` starting at `rip` in 32- or 64-bit mode.
pub fn decode_in_page_mode(bytes: &[u8], rip: u64, bits32: bool) -> Result<Insn, DecodeOutcome> {
    let valid_base = if bits32 { rip >> 32 == 0 } else { canonical(rip) };
    let canonical_page =
        valid_base && bytes.len() <= 0x1000usize.saturating_sub((rip as usize) & 0xfff);
    let mut c = PageSlice {
        bytes,
        rip,
        len: 0,
        canonical_page,
    };
    decode_with(&mut c, bits32)
}

/// Decodes one instruction directly into `out` from a known-canonical single-page slice (64-bit mode).
#[inline(always)]
pub fn decode_in_page_into(bytes: &[u8], rip: u64, out: &mut Insn) -> Result<(), DecodeOutcome> {
    decode_in_page_into_mode(bytes, rip, false, out)
}

/// Decodes one instruction directly into `out` from a known-valid single-page slice in 32- or 64-bit mode.
#[inline(always)]
pub fn decode_in_page_into_mode(
    bytes: &[u8],
    rip: u64,
    bits32: bool,
    out: &mut Insn,
) -> Result<(), DecodeOutcome> {
    let mut c = PageSlice {
        bytes,
        rip,
        len: 0,
        canonical_page: true,
    };
    decode_with_into(&mut c, bits32, out)
}

fn decode_with<S: ByteSource>(c: &mut S, bits32: bool) -> Result<Insn, DecodeOutcome> {
    let mut out = Insn {
        op: 0,
        len: 0,
        opsize: false,
        rex: 0,
        rep: 0,
        lock: false,
        seg: Seg::None,
        modrm: false,
        md: 3,
        reg: 0,
        rm: 0,
        base: NONE,
        index: NONE,
        scale: 0,
        disp: 0,
        imm: 0,
    };
    decode_with_into(c, bits32, &mut out)?;
    Ok(out)
}

#[inline(always)]
fn decode_with_into<S: ByteSource>(c: &mut S, bits32: bool, i: &mut Insn) -> Result<(), DecodeOutcome> {
    i.opsize = false;
    i.rex = 0;
    i.rep = 0;
    i.lock = false;
    i.seg = Seg::None;
    i.modrm = false;
    i.md = 3;
    i.reg = 0;
    i.rm = 0;
    i.base = NONE;
    i.index = NONE;
    i.scale = 0;
    i.disp = 0;
    let mut saw_rep_conflict = false;
    let mut b;
    loop {
        b = c.read_byte()?;
        // A REX byte counts only immediately before the opcode in 64-bit mode: a legacy prefix after it discards it.
        // In 32-bit mode 0x40..=0x4f are 1-byte INC/DEC opcodes, not prefixes, and the last segment prefix wins.
        match b {
            0x66 => i.opsize = true,
            0x67 => return Err(DecodeOutcome::Stop),
            0xf0 => i.lock = true,
            0xf2 | 0xf3 => {
                if i.rep != 0 && i.rep != b {
                    saw_rep_conflict = true;
                }
                i.rep = b;
            }
            0x26 if bits32 => i.seg = Seg::Es,
            0x2e if bits32 => i.seg = Seg::Cs,
            0x36 if bits32 => i.seg = Seg::Ss,
            0x3e if bits32 => i.seg = Seg::Ds,
            // In 64-bit mode CS/DS/ES/SS are null prefixes: they do not replace an earlier FS/GS override.
            0x26 | 0x2e | 0x3e if !matches!(i.seg, Seg::Fs | Seg::Gs) => i.seg = Seg::Ds,
            0x36 if !matches!(i.seg, Seg::Fs | Seg::Gs) => i.seg = Seg::Ss,
            0x26 | 0x2e | 0x36 | 0x3e => {}
            0x64 => i.seg = Seg::Fs,
            0x65 => i.seg = Seg::Gs,
            0x40..=0x4f if !bits32 => {
                i.rex = b;
                continue;
            }
            _ => break,
        }
        i.rex = 0;
    }
    i.op = if b == 0x0f {
        let b2 = c.read_byte()?;
        if b2 == 0x38 || b2 == 0x3a {
            // INVPCID (66 0F 38 82) is a system instruction; the rest of the three-byte maps is not in the set.
            let b3 = c.read_byte()?;
            return Err(if b2 == 0x38 && b3 == 0x82 && i.opsize {
                DecodeOutcome::System
            } else {
                DecodeOutcome::Stop
            });
        }
        0x100 | u16::from(b2)
    } else {
        u16::from(b)
    };
    if bits32 && matches!(i.op, 0x60..=0x63 | 0xd4) {
        // 32-bit PUSHA, POPA, BOUND, ARPL, AAM are resident-handled system instructions.
        return Err(DecodeOutcome::System);
    }
    let code = SHAPE_LUT[usize::from(i.op)];
    if code >= 0xfe {
        return Err(if code == 0xfe {
            DecodeOutcome::System
        } else {
            DecodeOutcome::Stop
        });
    }
    let modrm = (code & 8) != 0 && i.op != 0xd7;
    let imm_code = code & 7;
    if i.opsize && near_branch(i.op) {
        return Err(DecodeOutcome::Stop);
    }
    // Validate mandatory/disallowed `66`/`F2`/`F3` prefix combinations before reading ModRM.
    let prefix_ok = match i.op {
        0x110 | 0x111 => !saw_rep_conflict && !(i.opsize && i.rep != 0),
        0x128 | 0x129 | 0x157 => !saw_rep_conflict && i.rep == 0,
        0x16e | 0x1d6 | 0x1ef => !saw_rep_conflict && i.opsize && i.rep == 0,
        0x16f | 0x17e | 0x17f => {
            !saw_rep_conflict && ((i.opsize && i.rep == 0) || (!i.opsize && i.rep == 0xf3))
        }
        0xa6 | 0xa7 | 0xae | 0xaf => !saw_rep_conflict,
        0xa4 | 0xa5 | 0xaa..=0xad | 0xc3 | 0x118..=0x11f | 0x1bc | 0x1bd => {
            !saw_rep_conflict && (i.rep == 0 || i.rep == 0xf3)
        }
        0x90 => !saw_rep_conflict && (i.rep == 0 || (i.rep == 0xf3 && (i.rex & 1) == 0)),
        0x1b8 => !saw_rep_conflict && i.rep == 0xf3,
        0x1ae | 0x1c3 | 0x1c7 => !i.opsize && i.rep == 0,
        _ => i.rep == 0,
    };
    if !prefix_ok {
        return Err(DecodeOutcome::Stop);
    }
    if modrm {
        let mb = c.read_byte()?;
        i.modrm = true;
        i.md = mb >> 6;
        i.reg = (mb >> 3 & 7) | (i.rex & 4) << 1;
        let low = mb & 7;
        let rexb = (i.rex & 1) << 3;
        if i.md == 3 {
            i.rm = low | rexb;
        } else {
            let mut disp32 = i.md == 2;
            if low == 4 {
                let sib = c.read_byte()?;
                i.scale = sib >> 6;
                let index = (sib >> 3 & 7) | (i.rex & 2) << 2;
                i.index = if index == 4 { NONE } else { index };
                if sib & 7 == 5 && i.md == 0 {
                    i.base = NONE;
                    disp32 = true;
                } else {
                    i.base = (sib & 7) | rexb;
                }
            } else if low == 5 && i.md == 0 {
                i.base = if bits32 { NONE } else { RIP };
                disp32 = true;
            } else {
                i.base = low | rexb;
            }
            i.disp = if disp32 {
                let d = imm_from(c, 4)? as u32;
                if bits32 {
                    u64::from(d)
                } else {
                    d as i32 as i64 as u64
                }
            } else if i.md == 1 {
                imm_from(c, 1)? as u8 as i8 as i64 as u64
            } else {
                0
            };
        }
        match i.op {
            0x1ae if !(i.md == 3 && (i.rm & 7) == 0 && i.group() >= 5) => {
                return Err(DecodeOutcome::Stop);
            }
            0x1c3 if i.md == 3 => return Err(DecodeOutcome::Stop),
            0x1c7 if !(i.md != 3 && i.group() == 1) => return Err(DecodeOutcome::Stop),
            _ => {}
        }
    }
    let osz = i.osz();
    i.imm = match imm_code {
        0 => 0,
        1 => imm_from(c, 1)? as u8 as i8 as i64 as u64,
        2 => imm_from(c, 2)?,
        3 if osz == 2 => imm_from(c, 2)? as u16 as i16 as i64 as u64,
        3 | 4 => imm_from(c, 4)? as u32 as i32 as i64 as u64,
        5 => imm_from(c, u32::from(osz))?,
        6 => imm_from(c, if bits32 { 4 } else { 8 })?,
        _ if i.group() < 2 => {
            if i.op == 0xf6 {
                imm_from(c, 1)?
            } else if osz == 2 {
                imm_from(c, 2)? as u16 as i16 as i64 as u64
            } else {
                imm_from(c, 4)? as u32 as i32 as i64 as u64
            }
        }
        _ => 0,
    };
    i.len = c.len() as u8;
    Ok(())
}
