//! EL1 Tier-0 template compiler shared decoder, boundary flags, and helpers.
//! `no_std`, no allocation, no panics on any input.

pub mod a64;
pub mod decode;
pub mod emit;
pub mod flags;
pub mod liveness;
#[cfg(test)]
mod tests;

use crate::code_object::{Site, end_reason};
use crate::execution::LinkPoint;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultKind {
    PageFault,
    Gp,
    Ss,
    Ud,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Fetch,
    Read,
    Write,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fault {
    pub kind: FaultKind,
    pub address: u64,
    pub access: Access,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeOutcome {
    Stop,
    System,
    Fault(Fault),
}

/// Guest instruction-byte reader used by [`decode::decode`].
pub trait Fetch {
    fn fetch(&mut self, va: u64, buf: &mut [u8]) -> Result<(), Fault>;
}

/// The lazy flags: the last flag-setting operation, enough to compute any arithmetic flag on demand.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LazyFlags {
    pub op: u8,
    pub size: u8,
    pub cf_in: u8,
    pub _pad: [u8; 5],
    pub result: u64,
    pub src: u64,
    pub dst: u64,
}

/// Minimal flag-state container for [`flags`] round-trips and verification.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FlagState {
    pub flags: LazyFlags,
    pub rflags_other: u64,
}

/// Whether `i` is a valid `LOCK`-prefixed memory read-modify-write instruction.
pub const fn lockable(i: &decode::Insn) -> bool {
    i.mem()
        && match i.op {
            0x00 | 0x01 | 0x08 | 0x09 | 0x10 | 0x11 | 0x18 | 0x19 | 0x20 | 0x21 | 0x28 | 0x29 | 0x30 | 0x31 => true,
            0x80 | 0x81 | 0x83 => i.group() != 7,
            0x86 | 0x87 | 0x1ab | 0x1b3 | 0x1bb | 0x1b0 | 0x1b1 | 0x1c0 | 0x1c1 => true,
            0xf6 | 0xf7 => matches!(i.group(), 2 | 3),
            0xfe | 0xff => i.group() < 2,
            0x1ba => i.group() >= 5,
            _ => false,
        }
}

/// Fallback-histogram index for an instruction's bytes: first byte after legacy/REX prefixes,
/// or `256 + b` after a `0F` escape (range `0..512`).
pub fn stop_index(bytes: &[u8]) -> usize {
    let mut i = 0;
    while i < bytes.len()
        && matches!(bytes[i], 0x26 | 0x2e | 0x36 | 0x3e | 0x64..=0x67 | 0xf0 | 0xf2 | 0xf3 | 0x40..=0x4f)
    {
        i += 1;
    }
    match (bytes.get(i), bytes.get(i + 1)) {
        (Some(0x0f), Some(&b)) => 256 + b as usize,
        (Some(&b), _) => b as usize,
        _ => 0,
    }
}

/// Default single-block guest byte cap.
pub const MAX_GUEST_BYTES: usize = 256;
/// Maximum guest instructions per Tier-0 block.
pub const MAX_INSNS: usize = 64;
/// Maximum literal exit `LinkPoint`s per Tier-0 block (matches FEX `--ext-conds 4`).
pub const MAX_LINK_POINTS: usize = crate::execution::MAX_LINK_POINTS;
/// Recommended fixed stack `Site` buffer capacity for one Tier-0 block.
pub const MAX_SITES: usize = 128;
/// AArch64 `NOP` encoding.
pub const NOP_WORD: u32 = 0xd503_201f;

/// One decoded guest instruction and its byte offset from block entry `rip`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodedInsn {
    pub insn: decode::Insn,
    pub guest_offset: u16,
}

impl DecodedInsn {
    const EMPTY: Self = Self {
        insn: decode::Insn {
            op: 0,
            len: 0,
            opsize: false,
            rex: 0,
            rep: 0,
            lock: false,
            seg: decode::Seg::None,
            modrm: false,
            md: 3,
            reg: 0,
            rm: 0,
            base: decode::NONE,
            index: decode::NONE,
            scale: 0,
            disp: 0,
            imm: 0,
        },
        guest_offset: 0,
    };
}

/// Stack-allocated decoded single-page basic-block plan.
#[derive(Clone, Copy, Debug)]
pub struct BlockPlan {
    pub rip: u64,
    pub insns: [DecodedInsn; MAX_INSNS],
    pub count: usize,
    pub guest_bytes: u32,
    pub end_reason: u8,
    pub next_stop_index: Option<u16>,
}

/// Reason a Tier-0 block could not begin at `rip`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopReason {
    NonCanonical,
    Truncated,
    CrossPage,
    System,
    Unsupported,
    Fault(Fault),
    BufferTooSmall,
    /// `fexc` compiles the block whole ([`fexc_joins`]).
    Handoff,
    /// Direct PIC Tier-0 hit a `|k| >= pic::WIDE_REACH` offset or non-canonical branch; caller retries with `pic = false`.
    PicReach,
}

/// Refusal returned when Tier-0 cannot emit a block starting at `rip`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EmitStop {
    pub stop_index: u16,
    pub is_system: bool,
    pub reason: StopReason,
}

/// Block-cutting parameters for Tier-0 emission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EmitConfig {
    pub max_insns: usize,
    pub max_guest_bytes: usize,
    pub max_link_points: usize,
    pub sse_enabled: bool,
    /// Reserve a 4-byte `NOP` promotion slot at `ENTRY_OFFSET` before the first body instruction.
    pub promotion_slot: bool,
    /// Allow speculative 8-byte `RSP` alignment checks (`kind::STACK`, `brk #10`) to elide
    /// redundant split checks across aligned stack/frame stores in the block.
    /// Set to `false` once a vCPU hits `STACK_TRAP_LIMIT` stack alignment traps.
    pub push_run_ok: bool,
    /// Emit position-independent (`fexc`-PIC-ABI-identical) code directly (`STORE_BASE` at `+0`, `pic::form` / `pic::form_wide` RIP moves).
    pub pic: bool,
}

impl Default for EmitConfig {
    fn default() -> Self {
        Self {
            max_insns: MAX_INSNS,
            max_guest_bytes: MAX_GUEST_BYTES,
            max_link_points: MAX_LINK_POINTS,
            sse_enabled: true,
            promotion_slot: false,
            push_run_ok: true,
            pic: false,
        }
    }
}

/// Metadata for an emitted Tier-0 block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EmittedBlock {
    pub code_len: u32,
    pub body_offset: u32,
    /// Byte offset where the hot straight-line body ends (the terminating exit offset for
    /// fallthrough / `JMP` / `CALL` / `RET`, or the end of the body before cold exit stubs).
    pub hot_body_end: u32,
    pub sites_len: usize,
    pub links_len: usize,
    pub relocs_len: usize,
    pub relocatable: bool,
    pub dispatch_exit: u32,
    pub guest_bytes: u32,
    pub guest_insns: u32,
    pub end_reason: u8,
    pub next_stop_index: Option<u16>,
    /// Whether `NOP` promotion slot was emitted at `ENTRY_OFFSET`.
    pub promotion_slot: bool,
    /// Whether this block was emitted directly in PIC form (`STORE_BASE` at `+0`, `pic::form` / `pic::form_wide` RIP moves).
    pub pic: bool,
}

/// Whether `i` is a conditional branch (`Jcc rel8 / rel32`).
#[inline(always)]
pub const fn is_cond_branch(i: &decode::Insn) -> bool {
    matches!(i.op, 0x70..=0x7f | 0x180..=0x18f)
}

/// Whether `i` terminates sequential fall-through execution (`RET`, `JMP`, `CALL`, indirect `CALL`/`JMP`).
#[inline(always)]
pub const fn is_block_terminator(i: &decode::Insn) -> bool {
    matches!(i.op, 0xc2 | 0xc3 | 0xe8 | 0xe9 | 0xeb) || (i.op == 0xff && matches!(i.group(), 2 | 4))
}

/// Whether `i` is a Tier-0 SSE instruction gated by `CR0.EM`, `CR0.TS`, and `CR4.OSFXSR`.
#[inline(always)]
pub const fn is_sse(i: &decode::Insn) -> bool {
    matches!(
        i.op,
        0x110 | 0x111 | 0x128 | 0x129 | 0x157 | 0x16e | 0x16f | 0x17e | 0x17f | 0x1d6 | 0x1ef
    )
}

/// Whether `i` belongs to Tier-0's implemented integer, Option 2B-lite atomic, and leaf SSE subset.
pub const fn is_supported(i: &decode::Insn) -> bool {
    if i.lock {
        if !lockable(i) {
            return false;
        }
        // Option 2B-lite cuts LOCK {ADC, SBB, NEG} cleanly to FEX.
        match i.op {
            0x10 | 0x11 | 0x18 | 0x19 => return false,
            0x80 | 0x81 | 0x83 if matches!(i.group(), 2 | 3) => return false,
            0xf6 | 0xf7 if i.group() == 3 => return false,
            _ => {}
        }
    }
    match i.op {
        0x00..=0x3f => (i.op & 7) < 6,
        0x50..=0x5f | 0x63 | 0x68..=0x6b | 0x70..=0x7f => true,
        0x80 | 0x81 | 0x83..=0x8b => true,
        0x8d => i.mem(),
        0x8f => i.group() == 0,
        0x90..=0x99 => true,
        0xa0..=0xa3 | 0xa8..=0xa9 | 0xb0..=0xbf => true,
        0xc0 | 0xc1 | 0xd0..=0xd3 => !matches!(i.group(), 2 | 3),
        0xc2 | 0xc3 | 0xc9 | 0xe8 | 0xe9 | 0xeb | 0xf5 | 0xf8 | 0xf9 | 0xfc | 0xfd => true,
        0xc6 | 0xc7 => i.group() == 0,
        0xf6 | 0xf7 => matches!(i.group(), 0 | 2 | 3 | 4 | 5),
        0xfe => i.group() < 2,
        0xff => match i.group() {
            0 | 1 | 6 => true,
            2 | 4 => !i.opsize || i.w(),
            _ => false,
        },
        0x10d => i.mem(),
        0x110 | 0x111 | 0x128 | 0x129 | 0x157 | 0x16e | 0x16f | 0x17e | 0x17f | 0x1d6 | 0x1ef => true,
        0x118..=0x11f | 0x140..=0x14f | 0x180..=0x19f => true,
        0x1a3 | 0x1ab | 0x1b3 | 0x1bb => true,
        0x1af..=0x1b1 | 0x1b6 | 0x1b7 | 0x1bc..=0x1c1 => true,
        0x1ba => i.group() >= 4,
        0x1c8..=0x1cf => !i.opsize || i.w(),
        _ => false,
    }
}

/// Whether `i` is supported under `sse_enabled` (cuts SSE cleanly to FEX for `#UD`/`#NM` when false).
#[inline(always)]
pub const fn is_supported_for(i: &decode::Insn, sse_enabled: bool) -> bool {
    (!is_sse(i) || sse_enabled) && is_supported(i)
}

/// Whether `fexc` translates the instruction at the start of `bytes`, which Tier-0 does not, into the same block as the
/// instructions before it. False for what `fexc` cuts or leaves to the resident (system instructions, FXSAVE, MASKMOV,
/// FP/SIMD under `CR0.EM`/`CR0.TS`, ...) and for `REP` strings and `LOCK NEG`, which can restart at their own RIP. Only a
/// choice of compiler: whatever the answer, the block then runs as it does with Tier-0 off. The forms are
/// `tools/fexc/shim/fexc_slice1.inc`'s.
fn fexc_joins(bytes: &[u8], sse_enabled: bool) -> bool {
    let (mut opsize, mut rep, mut lock) = (false, false, false);
    let mut i = 0;
    while let Some(&p) = bytes.get(i) {
        match p {
            0x66 => opsize = true,
            0xf2 | 0xf3 => rep = true,
            0xf0 => lock = true,
            0x26 | 0x2e | 0x36 | 0x3e | 0x40..=0x4f | 0x64 | 0x65 | 0x67 => {}
            _ => break,
        }
        i += 1;
    }
    let at = |k: usize| bytes.get(i + k).copied().unwrap_or(0);
    let is_reg = |modrm: u8| modrm >> 6 == 3;
    let group = |modrm: u8| modrm >> 3 & 7;
    if lock {
        // ADC, SBB and CMPXCHG8B/16B with a memory destination.
        return match at(0) {
            0x0f => at(1) == 0xc7 && !opsize && !is_reg(at(2)) && group(at(2)) == 1,
            0x10 | 0x11 | 0x18 | 0x19 => !is_reg(at(1)),
            0x80 | 0x81 | 0x83 => !is_reg(at(1)) && matches!(group(at(1)), 2 | 3),
            _ => false,
        };
    }
    match at(0) {
        // VEX (AVX, FMA, BMI) and x87.
        0xc4 | 0xc5 | 0xd8..=0xdf => sse_enabled,
        // DIV, IDIV; RCL, RCR of a register; PUSHF, SAHF, LAHF, XLAT; LOOPcc, JRCXZ; a string instruction without REP.
        0xf6 | 0xf7 => group(at(1)) >= 6,
        0xc0 | 0xc1 | 0xd0..=0xd3 => is_reg(at(1)),
        0x9c | 0x9e | 0x9f | 0xa4..=0xa7 | 0xaa..=0xaf | 0xd7 | 0xe0..=0xe3 => !rep,
        0x0f => match at(1) {
            // MMX and SSE to SSE4.2, AES, SHA, and the general-register forms of the three-byte maps.
            0x12..=0x17 | 0x2a..=0x2f | 0x38 | 0x3a | 0x50..=0x77 | 0x7c..=0x7f => sse_enabled,
            0xc2 | 0xc4..=0xc6 | 0xd0..=0xf6 | 0xf8..=0xfe => sse_enabled,
            // SHLD, SHRD; POPCNT; MOVNTI; CMPXCHG8B/16B; LFENCE, MFENCE, SFENCE.
            0xa4 | 0xa5 | 0xac | 0xad => !opsize && !rep,
            0xb8 => rep,
            0xc3 => !opsize && !rep,
            0xc7 => !opsize && !rep && !is_reg(at(2)) && group(at(2)) == 1,
            0xae => !opsize && !rep && is_reg(at(2)) && group(at(2)) >= 5,
            _ => false,
        },
        _ => false,
    }
}

use core::mem::MaybeUninit;

/// Metadata summary returned by [`decode_block_into`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockHeader {
    pub rip: u64,
    pub count: usize,
    pub guest_bytes: u32,
    pub end_reason: u8,
    pub next_stop_index: Option<u16>,
}

/// Decodes a single-page basic block starting at `rip` directly into `insns_out[..count]` without
/// initializing unused entries, returning its compact [`BlockHeader`]. Straight-line code that stops at an
/// instruction `fexc` compiles ([`fexc_joins`]) is refused ([`StopReason::Handoff`]), so `fexc` makes one block of both.
pub fn decode_block_into(
    rip: u64,
    bytes: &[u8],
    cfg: &EmitConfig,
    insns_out: &mut [MaybeUninit<DecodedInsn>],
) -> Result<BlockHeader, EmitStop> {
    if !decode::canonical(rip) {
        return Err(EmitStop {
            stop_index: 0,
            is_system: false,
            reason: StopReason::NonCanonical,
        });
    }
    if bytes.is_empty() {
        return Err(EmitStop {
            stop_index: 0,
            is_system: false,
            reason: StopReason::Truncated,
        });
    }
    let page_rem = 0x1000usize - ((rip as usize) & 0xfff);
    let max_insns = cfg.max_insns.min(MAX_INSNS).min(insns_out.len());
    let max_links = cfg.max_link_points.min(MAX_LINK_POINTS);
    let limit = bytes.len().min(page_rem).min(cfg.max_guest_bytes);
    if max_insns == 0 {
        return Err(EmitStop {
            stop_index: stop_index(bytes) as u16,
            is_system: false,
            reason: StopReason::Unsupported,
        });
    }
    if limit == 0 {
        return Err(EmitStop {
            stop_index: stop_index(bytes) as u16,
            is_system: false,
            reason: StopReason::Truncated,
        });
    }

    let mut insn = DecodedInsn::EMPTY.insn;
    let mut count = 0usize;
    let mut off = 0usize;
    let mut cond_exits = 0usize;
    let mut reason = end_reason::END_OF_INPUT;
    let mut next_stop = None;

    while count < max_insns && off < limit {
        let rem = &bytes[off..limit];
        let cur_rip = rip.wrapping_add(off as u64);
        match decode::decode_in_page_into(rem, cur_rip, &mut insn) {
            Ok(()) => {
                if !is_supported_for(&insn, cfg.sse_enabled) {
                    if count == 0 {
                        return Err(EmitStop {
                            stop_index: stop_index(rem) as u16,
                            is_system: false,
                            reason: StopReason::Unsupported,
                        });
                    }
                    reason = end_reason::UNSUPPORTED_FORM;
                    next_stop = Some(stop_index(rem) as u16);
                    break;
                }
                if is_cond_branch(&insn) && cond_exits + 1 >= max_links {
                    if count == 0 {
                        return Err(EmitStop {
                            stop_index: stop_index(rem) as u16,
                            is_system: false,
                            reason: StopReason::Unsupported,
                        });
                    }
                    reason = end_reason::MAX_INSTRUCTIONS;
                    break;
                }
                insns_out[count].write(DecodedInsn {
                    insn,
                    guest_offset: off as u16,
                });
                count += 1;
                off += usize::from(insn.len);
                if is_cond_branch(&insn) {
                    cond_exits += 1;
                }
                if is_block_terminator(&insn) {
                    reason = end_reason::BLOCK_ENDING_INSTRUCTION;
                    break;
                }
            }
            Err(DecodeOutcome::System) => {
                let si = stop_index(rem) as u16;
                if count == 0 {
                    return Err(EmitStop {
                        stop_index: si,
                        is_system: true,
                        reason: StopReason::System,
                    });
                }
                reason = end_reason::SYSTEM_INSTRUCTION;
                next_stop = Some(si);
                break;
            }
            Err(DecodeOutcome::Stop) => {
                let si = stop_index(rem) as u16;
                if count == 0 {
                    return Err(EmitStop {
                        stop_index: si,
                        is_system: false,
                        reason: StopReason::Unsupported,
                    });
                }
                reason = end_reason::UNSUPPORTED_FORM;
                next_stop = Some(si);
                break;
            }
            Err(DecodeOutcome::Fault(f)) => {
                if count == 0 {
                    let sr = if f.kind == FaultKind::PageFault {
                        if limit == page_rem {
                            StopReason::CrossPage
                        } else {
                            StopReason::Truncated
                        }
                    } else {
                        StopReason::Fault(f)
                    };
                    return Err(EmitStop {
                        stop_index: stop_index(rem) as u16,
                        is_system: false,
                        reason: sr,
                    });
                }
                reason = if f.kind == FaultKind::Gp {
                    end_reason::INSTRUCTION_TOO_LONG
                } else {
                    end_reason::END_OF_INPUT
                };
                break;
            }
        }
    }

    // (After a conditional exit the unsupported instruction may never run, so that block is still cut before it.)
    if reason == end_reason::UNSUPPORTED_FORM && cond_exits == 0 && fexc_joins(&bytes[off..limit], cfg.sse_enabled) {
        return Err(EmitStop {
            stop_index: stop_index(&bytes[off..limit]) as u16,
            is_system: false,
            reason: StopReason::Handoff,
        });
    }
    if count == max_insns && reason == end_reason::END_OF_INPUT {
        reason = end_reason::MAX_INSTRUCTIONS;
    }

    Ok(BlockHeader {
        rip,
        count,
        guest_bytes: off as u32,
        end_reason: reason,
        next_stop_index: next_stop,
    })
}

/// Decodes a single-page basic block starting at `rip` using fixed stack storage.
/// Continues past not-taken `Jcc` up to `max_link_points` total literal exits, stopping cleanly
/// before page crossings, unsupported/system/`REP` opcodes, or exceeding `max_insns`/`max_guest_bytes`.
pub fn decode_block(rip: u64, bytes: &[u8], cfg: &EmitConfig) -> Result<BlockPlan, EmitStop> {
    let mut insns = [DecodedInsn::EMPTY; MAX_INSNS];
    // SAFETY: `DecodedInsn` and `MaybeUninit<DecodedInsn>` share layout; every element starts valid.
    let uninit = unsafe {
        core::slice::from_raw_parts_mut(insns.as_mut_ptr().cast::<MaybeUninit<DecodedInsn>>(), MAX_INSNS)
    };
    let h = decode_block_into(rip, bytes, cfg, uninit)?;
    Ok(BlockPlan {
        rip: h.rip,
        insns,
        count: h.count,
        guest_bytes: h.guest_bytes,
        end_reason: h.end_reason,
        next_stop_index: h.next_stop_index,
    })
}

/// Decodes, runs backward 6-bit flag liveness, and emits a Tier-0 AArch64 block into caller buffers.
pub fn compile_block(
    rip: u64,
    bytes: &[u8],
    cfg: &EmitConfig,
    code_buf: &mut [u8],
    sites_buf: &mut [Site],
    links_buf: &mut [LinkPoint],
) -> Result<EmittedBlock, EmitStop> {
    let mut relocs = [0u32; crate::execution::cache::MAX_RELOCS as usize];
    compile_block_with_relocs(rip, bytes, cfg, code_buf, sites_buf, links_buf, &mut relocs)
}

/// [`compile_block`] capturing packed `RELOC_MOVE` entries into `relocs_buf`.
pub fn compile_block_with_relocs(
    rip: u64,
    bytes: &[u8],
    cfg: &EmitConfig,
    code_buf: &mut [u8],
    sites_buf: &mut [Site],
    links_buf: &mut [LinkPoint],
    relocs_buf: &mut [u32],
) -> Result<EmittedBlock, EmitStop> {
    let mut insns = [const { MaybeUninit::uninit() }; MAX_INSNS];
    let h = decode_block_into(rip, bytes, cfg, &mut insns)?;
    // SAFETY: `decode_block_into` initialized `insns[..h.count]`.
    let decoded = unsafe {
        core::slice::from_raw_parts(insns.as_ptr().cast::<DecodedInsn>(), h.count)
    };
    let mut live = [const { MaybeUninit::uninit() }; MAX_INSNS];
    liveness::analyze_decoded_into(decoded, &mut live[..h.count]);
    // SAFETY: `analyze_decoded_into` initialized `live[..h.count]`.
    let live_slice = unsafe {
        core::slice::from_raw_parts(live.as_ptr().cast::<liveness::FlagInfo>(), h.count)
    };
    emit::emit_block_parts(&h, decoded, live_slice, cfg, code_buf, sites_buf, links_buf, relocs_buf)
}
