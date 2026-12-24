//! Binary code object written by `tools/fexc --object` (JSON format `natemu-fexc-v2`, object version 6; 32-bit code 8).
//!
//! Little-endian, fixed-width, no pointers. One file: [`Header`], the FEX block's code bytes (relocation
//! literal slots zeroed), then the [`Site`] and [`Reloc`] tables at the offsets the header names. The PC entries (where each
//! guest instruction's translation starts) are FEX's own RIP-reconstruction stream in the code's tail, read by
//! [`pc_entries`]; until version 4 (32-bit: 7) the object repeated them as a table of its own.
//! Offsets into the code are from the start of the code bytes, which is the start of FEX's block (its 4-byte
//! header included), the same origin as the JSON. This module only defines the layout; admission (bounds,
//! sorting, version, feature checks) belongs to the consumer.
//!
//! Numeric codes are shared with `tools/fexc/shim/fexc_hook.h`; keep them in sync.

pub const MAGIC: [u8; 8] = *b"NFXOBJ\0\x01";
/// 6: Stage 2 Variant C multiblock regions (`SETTING_REGION`, `Header::{stops_offset, stops_count, span_lo}`, [`RegionStop`]).
/// 5: no PC table (lazy-exceptions A0: the PC entries are read from FEX's stream, [`pc_entries`]); 4 had one.
pub const VERSION: u32 = 6;
/// 32-bit objects: 8 is 7 without the PC table (as [`VERSION`] 5); 7 is the generic FS/GS operand check (M2 checkpoint C: one [`kind::SEGMENT`] check per instruction under a
/// limited segment, FS/GS tags on access sites); 6 was the per-opcode check.
pub const COMPAT_VERSION: u32 = 8;
/// "No value" for a u32 offset field.
pub const NONE32: u32 = u32::MAX;
pub const NO_REG: u8 = 0xff;

/// [`Site::kind`]. Guard and split sites (profile slice1) are check stubs: `brk #1` / `brk #2` words after the block
/// body, each reached only by its check. `GUARD` is a non-canonical indirect branch target in `base_reg` (#GP(0)),
/// `guest_offset2` = [`NONE32`]; until E3 (fexc series12) it was also the address guard of an access site, which
/// admission now refuses. Non-canonical accesses fault at their sites except for the selected EL0 frame alias,
/// which remains guest-accessible as a documented deviation. `SPLIT` is a store wider than
/// one byte (read-modify-write stores included) crossing a 4 KiB page (access site in `guest_offset2`): the runtime
/// writes the access site's data register to both pages or neither, applies the access site's writeback and resumes
/// after that store.
/// At a stub, `base_reg + imm` is the access's address (no index) and the guest state is that of the access site.
/// `DIVIDE` (`brk #3`) is a div/idiv whose divisor is zero or whose quotient does not fit its destination (#DE): no
/// access (`guest_offset2` = [`NONE32`], no address registers, width 0); the guest state is that before the instruction.
/// Push/pop pairs exist while FEX fuses two guest push/pop into one `stp`/`ldp`; `OTHER` is a guest-memory operation
/// the record cannot describe, which a consumer must refuse. `SWAP` is a memory XCHG (implicitly locked): one `swpal`
/// (`data_reg` = [Rt, Rs]), write intent, nothing written if it aborts; an operand crossing 16 bytes takes an alignment
/// fault there (LSE2), which the runtime does not complete. `ATOMIC` (I3) is a LOCK read-modify-write: one
/// `ld{add,clr,eor,set}al`, `casal` or `caspal` (`data_reg` = [Rt, Rs]; caspal: the even registers of both pairs, `width`
/// both elements), write intent, nothing written if it aborts (CAS/CASP even when the comparison fails: the Arm ARM's
/// MemAtomic translates the access as a write before the compare, so a read-only page faults whatever the outcome); an operand crossing 16 bytes takes an alignment fault there (LSE2), as does a 16-byte caspal that is
/// not 16-byte aligned (CMPXCHG16B: #GP(0)). LOCK NEG's `casal` follows a load site of the same operand (`rmw`: the pair).
/// `ALIGN` (I5a, `brk #4`) is a check stub like `SPLIT` before the first access of a legacy SSE instruction whose 16-byte
/// operand must be 16-byte aligned: reached when `base_reg + imm` is not (#GP(0); access site in `guest_offset2`). A
/// `LOAD`/`STORE` site of [`CLASS_FPR`] (I5a) transfers the low `width` bytes of vector register `data_reg[0]`.
pub mod kind {
    /// A check stub's site (its native offset is the stub's first word): the kinds admission takes as stubs.
    pub const fn is_stub_kind(k: u8) -> bool {
        matches!(k, SEGMENT | GUARD | SPLIT | DIVIDE | ALIGN | SIMD | X87 | PENDING | DENORM | STACK | FLDCW | X87TAG | X87GUESS | LDMXCSR | CR8 | MASKMOV)
    }
    pub const LOAD: u8 = 0;
    pub const STORE: u8 = 1;
    pub const LOAD_PAIR: u8 = 2;
    pub const STORE_PAIR: u8 = 3;
    pub const PUSH: u8 = 4;
    pub const POP: u8 = 5;
    pub const GUARD: u8 = 6;
    pub const SPLIT: u8 = 7;
    pub const PUSH_PAIR: u8 = 8;
    pub const POP_PAIR: u8 = 9;
    pub const OTHER: u8 = 10;
    pub const DIVIDE: u8 = 11;
    pub const SWAP: u8 = 12;
    pub const ATOMIC: u8 = 13;
    pub const ALIGN: u8 = 14;
    /// I5c check stubs (no access, no address): an SSE/AVX instruction raised an unmasked SIMD exception (#XM, or #UD without
    /// CR4.OSXMMEXCPT; `brk #5`); an x87 instruction raised an unmasked exception that leaves its operands unaltered (`brk #7`:
    /// `width` its length, its check word in w0); a waiting x87, WAIT or MMX instruction found an x87 exception pending (#MF,
    /// `brk #8`). (`brk #6` is the resident's stop word, `execution::STOP_IMM`.) Without AFP and with UE unmasked a SIMD stub may
    /// describe the operands of its instruction's multiplies, divides, FMAs and narrowing converts ([`crate::tiny`]): `width` =
    /// the descriptor's meta byte, `imm` its registers, `guest_offset2` the offset after the check's `cbnz` (else 0, 0, [`NONE32`]).
    pub const SIMD: u8 = 15;
    pub const X87: u8 = 16;
    pub const PENDING: u8 = 17;
    /// AFP accurate plan chunk 4: the NaN check of a fused multiply-add, in the body (no stub, no brk): the site is the check's `fcmge`
    /// word (`fcmge vD, vR, #0`, D = v1, never read), which traps (FPCR.IOE) on any NaN lane of R, the FMA's result. `width` = the
    /// [`crate::tiny::Desc`] meta byte (kind FMA, element size and scalar bits only), `imm` = Rn, Rm and the addend's registers (slots
    /// 0..2), `guest_offset2` [`NONE32`], no address registers.
    pub const FMA: u8 = 18;
    /// The in-block skip of the masked DE screen (accurate mode without AFP): a check stub (`brk #9`, no access, no address, `width` 0) reached by
    /// `ldrb w0, [x28, #DE_PENDING]; cbnz w0` right before an instruction whose operand screens were dropped because the operands are
    /// results of earlier FP ops in the block. The resident's FP trap handler sets the byte when it writes a result that may be a denormal;
    /// at the stub it clears the byte and exits to the dispatcher at the stub's instruction, the state before it, as at any site.
    pub const DENORM: u8 = 19;
    /// Stack check runs (fexc --push-run): the 8-byte alignment check (`brk #10`) of a run of naturally aligned 2-, 4- or 8-byte stores (pushes, frame stores) on one base register, `and x0, xS, #7; cbnz x0` (S is x2 or above)
    /// (32-bit code, M2 task 4: the slot is 4 bytes: `and x0, xS, #3`, covering 2- and 4-byte stores)
    /// before the first push of a run, recorded like a split stub of that push (address `base_reg` = S, `imm` 0). While S stays
    /// 8-byte aligned no store of the run can cross a page, so the run's pushes carry no split check. At the stub (S not aligned)
    /// the state is the state before the push: the resident steps the push alone (its one-instruction block has the split check).
    pub const STACK: u8 = 20;
    /// M2 task 4: a translated FLDCW's check `ldrh w0, [x28, #FCW]; eor w0, w0, wN; and w0, w0, #0x3f; cbnz w0` (`brk #11`): the
    /// loaded word has other exception masks than the control word in the guest state. At the stub the state is the state
    /// before the instruction: the resident steps it alone (in a one-instruction unit FLDCW is the resident's transaction).
    pub const FLDCW: u8 = 21;
    /// M2 task 4: an x87 instruction's stack check `lsr w0, wF, wI; tbnz w0, #0` (a push: the register TOP - 1 must be empty)
    /// or `tbz w0, #0` (a read: the register must not be), wF the tag byte and wI the register's number (`brk #12`), at the
    /// instruction's start. At the stub (a stack fault) the state is the state before the instruction: the resident steps it
    /// alone, and its one-instruction unit computes the masked response inline.
    pub const X87TAG: u8 = 22;
    /// M2 task 4: the test of a unit compiled for an x87 stack top and tag byte (fexc `--x87-guess`), at an IR block's first
    /// x87 instruction: `ldrb w0, [x28, #TOP]; ldrb w1, [x28, #FTW]; orr w0, w1, w0, lsl #8; sub w0, w0, #V; cbnz w0`
    /// (`brk #13`). At the stub (the guest state holds another pair) the state is the state before the instruction: the
    /// resident retires the unit, notes its RIP ([`crate::execution::cache::Control::x87_varied`]) and goes on at the instruction.
    pub const X87GUESS: u8 = 23;
    /// M2 task 4, no access and no stub: the x87 stack state at the fault points of the guest instruction whose translation
    /// starts at `insn_native_offset` ([`super::x87_map`]), which generated code did not write to the guest-state page before
    /// that instruction. Its `native_offset` is that offset + 1 (no word is there: the record is found by this key).
    pub const X87MAP: u8 = 24;
    /// M2 checkpoint C: the check of an instruction's whole operand through a limited FS or GS (`segment` 4 or 5; `width`
    /// bytes, `intent`) at the offset in `base_reg`, before any access of the instruction: inline against the vCPU's read-only
    /// record, and this stub (`brk #14`) when that fails. The resident judges the operand and resumes at native offset `imm`
    /// with the segment's base in x1. `guest_offset2` is the native offset of the check's `sub x2, x2, #width`.
    pub const SEGMENT: u8 = 25;
    /// Inline (V)LDMXCSR control/mask-change or reserved-bit fallback (`brk #15`): `base_reg` holds the loaded MXCSR
    /// value, `width` is the guest instruction length, and `imm` is the continuation native offset in the block.
    pub const LDMXCSR: u8 = 26;
    /// Inline MOV CR8, r64 fallback (`brk #16`, value >= 16 or lowering TPR with IRR pending): steps the instruction.
    pub const CR8: u8 = 27;
    /// Inline VMASKMOVPS/PD or VPMASKMOVD/Q store fallback (`brk #17`, 4 KiB page crossing or watchpoint armed): steps the instruction.
    pub const MASKMOV: u8 = 28;
    /// No access and no stub: deferred AVX YMM upper-128-bit state at the fault points of the guest instruction whose
    /// translation starts at `insn_native_offset` ([`super::avx_high_map`]). Its `native_offset` is `insn_native_offset | 2`.
    pub const AVXHIGHMAP: u8 = 29;
    /// Inline EL1 Tier-0 string helper trap (`brk #18`): `guest_offset2` carries [`super::StringCompletion::encode`];
    /// the resident completes the string instruction in EL1 (fast intra-page RAM bulk path or `execution/strings.rs`)
    /// and resumes at `elr + 4` when finished, or delivers a fault / yields at `mid_string`.
    pub const STRING_OP: u8 = 30;
}
/// [`Site::segment`] of an access through FS or GS in a 32-bit object (the x86 segment register numbers); 64-bit objects
/// have only [`SEG_DS`] and [`SEG_SS`].
pub const SEG_FS: u8 = 4;
pub const SEG_GS: u8 = 5;

/// M2 task 4, in the `guest_offset2` slot of an 8-byte store site with a general data register: the store of a FISTP or
/// FISTTP m64 that stores the integer its block's FILD m64 loaded (fexc; no [`Completion`] has these top bits). At a fault
/// there the resident keeps that integer for the instruction's rerun ([`crate::execution::frame::X87_INT`]).
pub const X87_INT64: u32 = 0xC000_0001;
/// Gather plan (docs/restructure/gather-fast-path-plan.md 2.3), in the `guest_offset2` slot of a 4- or 8-byte load site with a
/// vector data register: one element load of an AVX2 gather that runs inside the block (fexc's FexcGatherLoad, only in a
/// `--bulk` object). Every guest-state write of the gather comes after its last element's load, so the state at the site is
/// the state before the gather; a guest fault there, or a page that is not plain RAM, runs the gather alone (the resident's
/// transaction gives the SDM's partial progress). No [`Completion`] has these top bits.
pub const GATHER_ELEMENT: u32 = 0xC000_0002;
/// Whether `site` is an element load of an inline gather ([`GATHER_ELEMENT`]).
pub fn gather_element(site: &Site) -> bool {
    site.guest_offset2 == GATHER_ELEMENT && site.kind == kind::LOAD
}
/// In the `guest_offset2` slot of a 4- or 8-byte FPR load or store site: one element of an inline `VMASKMOVPS/PD` or
/// `VPMASKMOVD/Q` inside a `--bulk` object (`FexcMaskLoad` / `FexcMaskStore`). A guest fault or non-RAM page runs the
/// instruction alone through `system::MASKMOV`. No [`Completion`] has these top bits.
pub const MASKMOV_ELEMENT: u32 = 0xC000_0003;
/// Whether `site` is an element load or store of an inline masked move ([`MASKMOV_ELEMENT`]).
pub fn maskmov_element(site: &Site) -> bool {
    site.guest_offset2 == MASKMOV_ELEMENT && matches!(site.kind, kind::LOAD | kind::STORE)
}
/// An [`kind::X87MAP`] record: x87 register r (its number) is the low 64 bits of host register v`reg[r]` (`NO_REG`: as the
/// guest-state page holds it), TOP is `top` and the abridged tag byte `tags`. Numbers, not changes: applying it again
/// changes nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct X87Map {
    pub top: u8,
    pub tags: u8,
    pub reg: [u8; 8],
}
/// The record's map, when `site` is a well-formed [`kind::X87MAP`] record.
pub fn x87_map(site: &Site) -> Option<X87Map> {
    let low = (site.imm as u32).to_le_bytes();
    let reg = [low[0], low[1], low[2], low[3], site.base_reg, site.index_reg, site.extend, site.shift];
    (site.kind == kind::X87MAP
        && site.native_offset == site.insn_native_offset | 1
        && site.insn_native_offset % 4 == 0
        && site.guest_offset2 >> 16 == 0
        && site.guest_offset2 & 0xf8 == 0
        && reg.iter().all(|&r| r < 32 || r == NO_REG)
        && (site.width, site.intent, site.rmw, site.segment, site.writeback, site.writeback_delta) == (0, 0, 0, 0, 0, 0)
        && (site.data_reg, site.data_class, site.nzcv, site.cf_inverted, site.flags_written_before, site.ordering) == ([0, 0], 0, 0, 0, 0, 0)
        && (site.completed_effects, site.located) == (EFFECTS_NONE, 1))
    .then_some(X87Map { top: site.guest_offset2 as u8, tags: (site.guest_offset2 >> 8) as u8, reg })
}
/// Sentinel in [`AvxHighMap::reg`]: the guest YMM register's upper 128 bits are deferred zero (written by a 128-bit VEX op).
pub const AVX_HIGH_ZERO: u8 = 0xFE;
/// An [`kind::AVXHIGHMAP`] record: guest YMM register `r` (`0..16`)'s upper 128 bits live in host `f.q[reg[r]]` (`0..32`),
/// are zero ([`AVX_HIGH_ZERO`]), or are already in the guest-state page ([`NO_REG`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AvxHighMap {
    pub reg: [u8; 16],
}
/// The record's map, when `site` is a well-formed [`kind::AVXHIGHMAP`] record.
pub fn avx_high_map(site: &Site) -> Option<AvxHighMap> {
    let g2 = site.guest_offset2.to_le_bytes();
    let im = (site.imm as u32).to_le_bytes();
    let reg = [
        g2[0], g2[1], g2[2], g2[3],
        im[0], im[1], im[2], im[3],
        site.width, site.intent, site.rmw, site.segment,
        site.base_reg, site.index_reg, site.extend, site.shift,
    ];
    (site.kind == kind::AVXHIGHMAP
        && site.native_offset == site.insn_native_offset | 2
        && site.insn_native_offset % 4 == 0
        && reg.iter().all(|&r| r < 32 || r == AVX_HIGH_ZERO || r == NO_REG)
        && (site.writeback, site.writeback_delta) == (0, 0)
        && (site.data_reg, site.data_class, site.nzcv, site.cf_inverted, site.flags_written_before, site.ordering)
            == ([0, 0], 0, 0, 0, 0, 0)
        && (site.completed_effects, site.located) == (EFFECTS_NONE, 1))
    .then_some(AvxHighMap { reg })
}
/// [`Site::intent`].
pub const INTENT_READ: u8 = 0;
pub const INTENT_WRITE: u8 = 1;
/// [`Site::rmw`]: the load or the store half of a read-modify-write instruction.
pub const RMW_NONE: u8 = 0;
pub const RMW_LOAD: u8 = 1;
pub const RMW_STORE: u8 = 2;
/// [`Site::segment`]: decides #GP(0) (DS) versus #SS(0) (SS) for a non-canonical address.
pub const SEG_DS: u8 = 0;
pub const SEG_SS: u8 = 1;
/// [`Site::extend`] of the index register.
pub const EXT_NONE: u8 = 0;
pub const EXT_UXTW: u8 = 1;
pub const EXT_SXTW: u8 = 2;
pub const EXT_SXTX: u8 = 3;
/// [`Site::writeback`]: the access also updates its base register by `writeback_delta`.
pub const WB_NONE: u8 = 0;
pub const WB_PRE: u8 = 1;
pub const WB_POST: u8 = 2;
/// [`Site::data_class`].
pub const CLASS_GPR: u8 = 0;
pub const CLASS_FPR: u8 = 1;
/// [`Site::nzcv`]: where the guest NZCV is at the site.
pub const NZCV_PSTATE: u8 = 0;
/// In the header's `pre_nzcv_register` (saved at the instruction start).
pub const NZCV_SAVED: u8 = 1;
/// [`Site::ordering`].
pub const ORD_PLAIN: u8 = 0;
pub const ORD_ACQUIRE: u8 = 1;
pub const ORD_RELEASE: u8 = 2;
/// [`Site::completed_effects`]: `NONE` means guest state at the site is the state before the guest instruction and
/// no effect of it is committed (guaranteed by the precision patches); `UNVERIFIED` is what S1a emits.
pub const EFFECTS_NONE: u8 = 0;
pub const EFFECTS_UNVERIFIED: u8 = 1;

/// [`Header::profile`]: the fexc compile profile.
pub const PROFILE_DEFAULT: u8 = 0;
pub const PROFILE_SLICE1: u8 = 1;

/// [`Header::settings`] bits.
pub const SETTING_TSO: u8 = 1;
pub const SETTING_MULTIBLOCK: u8 = 2;
pub const SETTING_DENSE_PC: u8 = 4;
pub const SETTING_END_MARKER: u8 = 8;
/// Stage 2 Variant C single-page multiblock region (`--region`): guest offsets are page-relative (`guest_rip & !0xfff`),
/// `Header::span_lo` gives the lowest byte offset in the page, `Header::guest_bytes == span_hi - span_lo`, and
/// `Header::{stops_offset, stops_count}` names the sorted [`RegionStop`] table.
pub const SETTING_REGION: u8 = 16;

/// [`Header::end_reason`]: why translation of the block ended. Names are the JSON `guest.end.reason` strings.
pub mod end_reason {
    pub const END_OF_INPUT: u8 = 1;
    pub const BLOCK_ENDING_INSTRUCTION: u8 = 2;
    pub const MAX_INSTRUCTIONS: u8 = 3;
    pub const FEX_INSTRUCTION_LIMIT: u8 = 4;
    pub const SYSTEM_INSTRUCTION: u8 = 5;
    pub const UNSUPPORTED_FORM: u8 = 6;
    pub const DISPATCH_FAILURE: u8 = 7;
    pub const INVALID_INSTRUCTION: u8 = 8;
    pub const PARTIAL_DECODE: u8 = 9;
    pub const NOT_EXECUTABLE: u8 = 10;
    pub const BAD_RELOCATION: u8 = 11;
    pub const UNIMPLEMENTED_INSTRUCTION: u8 = 12;
    /// An instruction that needs a 16th byte (fexc series28): #GP(0) at it.
    pub const INSTRUCTION_TOO_LONG: u8 = 13;
    /// Any other reason string.
    pub const OTHER: u8 = 255;
}

/// [`Reloc::kind`].
pub const RELOC_GUEST_RIP_LITERAL: u8 = 1;
pub const RELOC_NAMED_SYMBOL_LITERAL: u8 = 2;
pub const RELOC_GUEST_RIP_MOVE: u8 = 3;
/// A computed exit's placeholder `b .` the resident relocates to its dispatcher (`execution::DISPATCH_PLACEHOLDER`).
pub const RELOC_DISPATCH_BRANCH: u8 = 4;
/// A probing split stub's placeholder `b .` the resident points at its shared probe; the value is the probe's index
/// (`execution::probe`).
pub const RELOC_PROBE_BRANCH: u8 = 5;
pub const RELOC_OTHER: u8 = 255;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub magic: [u8; 8],
    pub version: u32,
    /// `size_of::<Header>()` of the writer.
    pub header_size: u32,
    /// Whole file.
    pub total_size: u32,
    pub guest_bitness: u32,
    /// Guest RIP of the block entry.
    pub guest_rip: u64,
    /// Guest bytes and instructions translated.
    pub guest_bytes: u32,
    pub guest_insns: u32,
    pub code_offset: u32,
    pub code_size: u32,
    /// First native instruction after the entry prologue.
    pub body_offset: u32,
    /// `udf #0x420f` marker offset, or [`NONE32`].
    pub end_marker_offset: u32,
    /// End of the instruction region; FEX's tail follows.
    pub code_region_end: u32,
    /// Bytes the prologue subtracts from sp.
    pub spill_bytes: u32,
    pub sites_offset: u32,
    pub sites_count: u32,
    /// [`SETTING_REGION`]: byte offset and entry count of the sorted [`RegionStop`] table; both 0 otherwise.
    pub stops_offset: u32,
    pub stops_count: u32,
    pub relocs_offset: u32,
    pub relocs_count: u32,
    /// Native register numbers of RAX..R15, PF, AF in x86 order (first `sra_count` entries).
    pub sra_gpr: [u8; 20],
    pub sra_count: u8,
    /// [`PROFILE_DEFAULT`] or [`PROFILE_SLICE1`].
    pub profile: u8,
    /// One of [`end_reason`]; the end RIP is `guest_rip + guest_bytes`.
    pub end_reason: u8,
    /// `SETTING_*` bits of the compile.
    pub settings: u8,
    /// Feature profile: bit i is the i-th entry of fexc's feature table (JSON `features.host_features`, in order).
    pub feature_bits: u64,
    /// Entries in that table.
    pub feature_count: u8,
    pub dcache_line_log2: u8,
    /// [`SETTING_REGION`]: lowest guest page offset (`0..4096`) covered by the region (`span_lo <= (guest_rip & 4095)`); 0 otherwise.
    pub span_lo: u16,
    /// The register in which an [`NZCV_SAVED`] site finds its instruction's incoming NZCV (PSTATE layout);
    /// [`NONE32`] if the compile has no such sites (default profile).
    pub pre_nzcv_register: u32,
}

/// One native instruction that performs a guest memory access, sorted by `native_offset` in the table.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Site {
    /// The faulting native instruction.
    pub native_offset: u32,
    /// Guest instruction, as an offset from the block RIP. For push/pop pairs, the first of two.
    pub guest_offset: u32,
    /// Push/pop pairs: the second guest instruction. Split stubs: the native offset of the access site they cover.
    /// Else (a branch-target guard included) [`NONE32`].
    pub guest_offset2: u32,
    /// Where that guest instruction's translation starts (its PC entry, [`pc_entries`]).
    pub insn_native_offset: u32,
    /// Constant address offset from the base register as it is before the access, read from the emitted instruction
    /// (pre-index writeback: equals `writeback_delta`; post-index: 0; 0 when an index register is used).
    pub imm: i32,
    pub kind: u8,
    /// Bytes the native instruction accesses (pairs: both registers).
    pub width: u8,
    pub intent: u8,
    pub rmw: u8,
    pub segment: u8,
    /// Native register number; 31 is sp.
    pub base_reg: u8,
    /// [`NO_REG`] if none.
    pub index_reg: u8,
    pub extend: u8,
    pub shift: u8,
    pub writeback: u8,
    pub writeback_delta: i8,
    /// Transfer registers, 31 = xzr; the second is used only by pair kinds.
    pub data_reg: [u8; 2],
    pub data_class: u8,
    pub nzcv: u8,
    /// Guest CF is inverted in PSTATE at the guest instruction's start.
    pub cf_inverted: u8,
    /// An NZCV-writing IR op of this guest instruction precedes the site.
    pub flags_written_before: u8,
    pub ordering: u8,
    pub completed_effects: u8,
    /// 1 if fexc found the access word in the op's emitted range (0 would be a recorder bug; consumers refuse it).
    pub located: u8,
}

/// One entry of FEX's RIP-reconstruction stream ([`pc_entries`]): the native instruction (an offset from the code start) where
/// the translation of the guest instruction at `guest_offset` (from the block RIP) begins. FEX's `DebugData.GuestOpcodes` in
/// emission order: the block entry, every guest instruction, the block end when code follows the last instruction (guest
/// offset = guest bytes); an instruction with no code has its successor's native offset.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct PcEntry {
    pub native_offset: u32,
    pub guest_offset: u32,
}

/// FEX's `JITCodeTail` (FEXCore `CPUBackend.h`) at the code region's end: its RIP-entry count at +24 and the entries' offset
/// from the tail at +28.
pub const TAIL_ENTRY_COUNT: usize = 24;
pub const TAIL_ENTRY_OFFSET: usize = 28;
pub const TAIL_BYTES: usize = 40;

/// The PC entries of the code bytes `code` (the object's code, its head word FEX's tail offset `region`), decoded from FEX's
/// RIP-reconstruction stream (FEXCore `Utils/variable_length_integer.h`, `vl64pair`: per entry the native and guest deltas
/// from the previous one, from (0, 0)), each passed to `each` in order; returns how many. `Err` for a tail or stream that
/// does not lie inside `code`, or an offset outside `u32` (entries before the error were passed). Nothing about the entries
/// is checked here: that is the consumer's admission.
pub fn pc_entries(code: &[u8], region: u32, mut each: impl FnMut(PcEntry)) -> Result<u32, &'static str> {
    let region = region as usize;
    let u32_at = |o: usize| code.get(o..o.checked_add(4)?).map(|b| u32::from_le_bytes(b.try_into().unwrap()));
    let (Some(count), Some(offset)) = (u32_at(region + TAIL_ENTRY_COUNT), u32_at(region + TAIL_ENTRY_OFFSET)) else {
        return Err("no tail");
    };
    if region + TAIL_BYTES > code.len() || (offset as usize) < TAIL_BYTES {
        return Err("tail");
    }
    let mut at = region + offset as usize;
    // (At least one byte per entry: a count past the code is refused before anything is reserved for it.)
    if count as usize > code.len().saturating_sub(at) {
        return Err("RIP entries past the code");
    }
    let (mut native, mut guest) = (0i64, 0i64);
    for _ in 0..count {
        let t = *code.get(at).ok_or("RIP entries past the code")?;
        let bytes = |n: usize| code.get(at + 1..at + 1 + n).ok_or("RIP entries past the code");
        let (dn, dg, size) = if t >> 7 == 0 {
            // 8-bit: bits 3:0 the native delta / 4 - 1, bits 6:4 the guest delta - 1.
            (((i64::from(t) & 15) + 1) << 2, (i64::from(t) >> 4 & 7) + 1, 1)
        } else if t >> 6 == 2 {
            // 16-bit: bits 5:0 the guest delta (signed), the next byte the native delta / 4 (signed).
            (i64::from(bytes(1)?[0] as i8) << 2, i64::from(((t << 2) as i8) >> 2), 2)
        } else if t == 0xc0 {
            // 32-bit: exactly 0b110 << 5 (FEX's Decode takes any other byte from 0xc0 up as the 64-bit form).
            let b = bytes(8)?;
            (i64::from(i32::from_le_bytes(b[..4].try_into().unwrap())), i64::from(i32::from_le_bytes(b[4..].try_into().unwrap())), 9)
        } else {
            let b = bytes(16)?;
            (i64::from_le_bytes(b[..8].try_into().unwrap()), i64::from_le_bytes(b[8..].try_into().unwrap()), 17)
        };
        native = native.checked_add(dn).ok_or("RIP entry out of range")?;
        guest = guest.checked_add(dg).ok_or("RIP entry out of range")?;
        let (Ok(native_offset), Ok(guest_offset)) = (u32::try_from(native), u32::try_from(guest)) else {
            return Err("RIP entry out of range");
        };
        each(PcEntry { native_offset, guest_offset });
        at += size;
    }
    Ok(count)
}

/// One canonical preemption stop point inside a [`SETTING_REGION`] block, sorted by `native_offset`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct RegionStop {
    /// Native offset from the block's code start (`> ENTRY_OFFSET`, 4-byte aligned).
    pub native_offset: u32,
    /// Guest page offset (`0..4096`) relative to `guest_rip & !0xfff`.
    pub guest_offset: u32,
}

/// Parses the [`RegionStop`] table named by `header` from a raw `NFXOBJ` byte buffer `bytes` into `each`.
/// Validates bounds and alignment; does not check native CFG acyclicity or instruction-level stop rules (admission's job).
pub fn region_stops(bytes: &[u8], header: &Header, mut each: impl FnMut(RegionStop)) -> Result<u32, &'static str> {
    if header.stops_count == 0 {
        return if header.stops_offset == 0 { Ok(0) } else { Err("nonzero stops_offset with zero stops_count") };
    }
    let off = header.stops_offset as usize;
    let count = header.stops_count as usize;
    let byte_len = count.checked_mul(core::mem::size_of::<RegionStop>()).ok_or("stops table overflow")?;
    let end = off.checked_add(byte_len).ok_or("stops table overflow")?;
    if off % 4 != 0 || off < core::mem::size_of::<Header>() || end > bytes.len() {
        return Err("stops table out of bounds");
    }
    for i in 0..count {
        let p = &bytes[off + i * 8..off + i * 8 + 8];
        each(RegionStop {
            native_offset: u32::from_le_bytes(p[0..4].try_into().unwrap()),
            guest_offset: u32::from_le_bytes(p[4..8].try_into().unwrap()),
        });
    }
    Ok(header.stops_count)
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reloc {
    /// Offset of the literal slot (zeroed in the code) or of the first instruction of a move sequence.
    pub offset: u32,
    pub kind: u8,
    /// Destination register of a move sequence.
    pub register: u8,
    /// Literal size in bytes, 0 for a move sequence.
    pub size: u8,
    pub reserved: u8,
    /// Guest RIP for the guest-RIP kinds, else 0.
    pub value: u64,
}

/// M3 (fexc series23-m3, `tools/fexc/shim/fexc_mmio.inc`): how the resident completes a load or store site's guest
/// instruction when the access hits a device page, recorded from FEX's own decode of the instruction it translated, in the
/// site's `guest_offset2` slot (otherwise [`NONE32`] for load and store sites). Only MOV-family instructions whose one access
/// is that site get one: MOV loads and stores, MOV of an immediate, moffs, MOVZX, MOVSX, MOVSXD. A store's data is the site's
/// native transfer register (`data_reg[0]`, a general one: what the translated instruction stores, its immediate or AH..BH
/// included); a load's value goes to x86 register `reg` (AH..BH: bits 15:8 of `reg` 0..3 when `high`), zero- or
/// sign-extended from `width` to `dest` bytes, with x86's merge (8- and 16-bit destinations keep the other bits, 32-bit
/// zero-extends). RIP then moves `length` bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Completion {
    pub length: u8,
    pub store: bool,
    pub reg: u8,
    pub high: bool,
    pub dest: u8,
    pub width: u8,
    pub signed: bool,
}
/// The site's [`Completion`], when it carries a well-formed one consistent with it (`None` for every other site).
pub fn completion(site: &Site) -> Option<Completion> {
    let r = site.guest_offset2;
    let store = r >> 4 & 1 != 0;
    let c = Completion {
        length: (r & 15) as u8,
        store,
        reg: (r >> 5 & 15) as u8,
        high: r >> 9 & 1 != 0,
        dest: if store { 0 } else { 1 << (r >> 10 & 3) },
        width: 1 << (r >> 12 & 3),
        signed: r >> 14 & 1 != 0,
    };
    let kind = if store { kind::STORE } else { kind::LOAD };
    let shape = r >> 30 == 2
        && r & 0x3fff_8000 == 0
        && c.length != 0
        && site.kind == kind
        && site.width == c.width;
    let operands = if store {
        r & 0x4fe0 == 0 && site.data_class == CLASS_GPR
    } else {
        c.dest >= c.width
            && (!c.high || (c.dest == 1 && c.reg < 4))
            && (!c.signed || c.dest > c.width)
    };
    (shape && site.rmw == RMW_NONE && operands).then_some(c)
}

/// String instruction kind encoded in [`StringCompletion`].
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StringOp {
    Movs = 0,
    Stos = 1,
    Lods = 2,
    Cmps = 3,
    Scas = 4,
}

pub const STRING_REP_NONE: u8 = 0;
pub const STRING_REP: u8 = 1;
pub const STRING_REPNE: u8 = 2;

/// M3 (`tools/fexc/shim/fexc_mmio.inc`, top bits `0b01`): string instruction completion record attached to any
/// non-RMW access site of `MOVS`, `STOS`, `LODS`, `CMPS`, or `SCAS` (including bulk `FexcRepMovs`/`FexcRepStos` pair sites).
///   bits 0-3 length, 4-6 op, 7-8 log2 width, 9-10 repeat (0 none, 1 F3, 2 F2),
///   11 addr32 (0x67 in 64-bit mode), 12-14 src_seg (`SREG_ES..=SREG_GS`), 30 set (31 clear).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StringCompletion {
    pub length: u8,
    pub op: StringOp,
    pub width: u8,
    pub repeat: u8,
    pub addr32: bool,
    pub src_seg: u8,
}

impl StringCompletion {
    /// Packs into the `Site::guest_offset2` representation decoded by [`string_completion`].
    pub const fn encode(self) -> u32 {
        let op_bits = match self.op {
            StringOp::Movs => 0u32,
            StringOp::Stos => 1,
            StringOp::Lods => 2,
            StringOp::Cmps => 3,
            StringOp::Scas => 4,
        };
        let w_bits = self.width.trailing_zeros();
        (1u32 << 30)
            | ((self.src_seg as u32 & 7) << 12)
            | ((self.addr32 as u32) << 11)
            | ((self.repeat as u32 & 3) << 9)
            | ((w_bits & 3) << 7)
            | (op_bits << 4)
            | (self.length as u32 & 15)
    }
}

/// The site's [`StringCompletion`], when it carries a well-formed one consistent with it (`None` for every other site).
pub fn string_completion(site: &Site) -> Option<StringCompletion> {
    let r = site.guest_offset2;
    if r >> 30 != 1 || r & 0x3fff_8000 != 0 || site.rmw != RMW_NONE {
        return None;
    }
    let op = match r >> 4 & 7 {
        0 => StringOp::Movs,
        1 => StringOp::Stos,
        2 => StringOp::Lods,
        3 => StringOp::Cmps,
        4 => StringOp::Scas,
        _ => return None,
    };
    let length = (r & 15) as u8;
    let width = 1u8 << (r >> 7 & 3);
    let repeat = (r >> 9 & 3) as u8;
    let addr32 = r >> 11 & 1 != 0;
    let src_seg = (r >> 12 & 7) as u8;
    if length == 0
        || repeat > STRING_REPNE
        || (repeat == STRING_REPNE && !matches!(op, StringOp::Cmps | StringOp::Scas))
        || src_seg > 5
        || (matches!(op, StringOp::Stos | StringOp::Scas) && src_seg != 3)
    {
        return None;
    }
    let site_ok = if site.kind == kind::STRING_OP {
        site.width == width
    } else {
        match op {
            StringOp::Movs => {
                (matches!(site.kind, kind::LOAD | kind::STORE)
                    && site.data_class == CLASS_GPR
                    && site.width == width)
                    || (repeat == STRING_REP
                        && matches!(width, 1 | 8)
                        && matches!(site.kind, kind::LOAD_PAIR | kind::STORE_PAIR)
                        && site.data_class == CLASS_GPR
                        && site.width == 16)
            }
            StringOp::Stos => {
                (site.kind == kind::STORE && site.data_class == CLASS_GPR && site.width == width)
                    || (repeat == STRING_REP
                        && site.kind == kind::STORE_PAIR
                        && matches!((site.width, site.data_class), (16, CLASS_GPR) | (32, CLASS_FPR)))
            }
            StringOp::Lods | StringOp::Cmps | StringOp::Scas => {
                site.kind == kind::LOAD && site.data_class == CLASS_GPR && site.width == width
            }
        }
    };
    site_ok.then_some(StringCompletion {
        length,
        op,
        width,
        repeat,
        addr32,
        src_seg,
    })
}

/// One entry's deltas from the previous entry as FEX encodes them (`vl64pair::Encode`, its smallest form), in the first
/// `.1` bytes of `.0`. (For tests and tools that write a stream; fexc never needs it: FEX writes the stream.)
pub fn pc_delta_bytes(native: i64, guest: i64) -> ([u8; 17], usize) {
    let mut b = [0u8; 17];
    if (4..=64).contains(&native) && native % 4 == 0 && (1..=8).contains(&guest) {
        b[0] = ((guest - 1) << 4 | ((native - 1) >> 2)) as u8;
        (b, 1)
    } else if (-512..=508).contains(&native) && native % 4 == 0 && (-32..=31).contains(&guest) {
        (b[0], b[1]) = (0x80 | (guest as u8 & 63), (native >> 2) as i8 as u8);
        (b, 2)
    } else if let (Ok(n), Ok(g)) = (i32::try_from(native), i32::try_from(guest)) {
        b[0] = 0xc0;
        b[1..5].copy_from_slice(&n.to_le_bytes());
        b[5..9].copy_from_slice(&g.to_le_bytes());
        (b, 9)
    } else {
        b[0] = 0xe0;
        b[1..9].copy_from_slice(&native.to_le_bytes());
        b[9..17].copy_from_slice(&guest.to_le_bytes());
        (b, 17)
    }
}

const _: () = assert!(core::mem::size_of::<Header>() == 128);
const _: () = assert!(core::mem::size_of::<Site>() == 40);
const _: () = assert!(core::mem::size_of::<RegionStop>() == 8);
const _: () = assert!(core::mem::size_of::<Reloc>() == 16);
const _: () = assert!(core::mem::align_of::<Header>() == 8);
const _: () = assert!(core::mem::align_of::<Site>() == 4);
const _: () = assert!(core::mem::align_of::<RegionStop>() == 4);
const _: () = assert!(core::mem::align_of::<Reloc>() == 8);

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::{vec, vec::Vec};
    use core::mem::offset_of;

    #[test]
    fn header_layout() {
        assert_eq!(offset_of!(Header, magic), 0);
        assert_eq!(offset_of!(Header, version), 8);
        assert_eq!(offset_of!(Header, header_size), 12);
        assert_eq!(offset_of!(Header, total_size), 16);
        assert_eq!(offset_of!(Header, guest_bitness), 20);
        assert_eq!(offset_of!(Header, guest_rip), 24);
        assert_eq!(offset_of!(Header, guest_bytes), 32);
        assert_eq!(offset_of!(Header, guest_insns), 36);
        assert_eq!(offset_of!(Header, code_offset), 40);
        assert_eq!(offset_of!(Header, code_size), 44);
        assert_eq!(offset_of!(Header, body_offset), 48);
        assert_eq!(offset_of!(Header, end_marker_offset), 52);
        assert_eq!(offset_of!(Header, code_region_end), 56);
        assert_eq!(offset_of!(Header, spill_bytes), 60);
        assert_eq!(offset_of!(Header, sites_offset), 64);
        assert_eq!(offset_of!(Header, sites_count), 68);
        assert_eq!(offset_of!(Header, stops_offset), 72);
        assert_eq!(offset_of!(Header, stops_count), 76);
        assert_eq!(offset_of!(Header, relocs_offset), 80);
        assert_eq!(offset_of!(Header, relocs_count), 84);
        assert_eq!(offset_of!(Header, sra_gpr), 88);
        assert_eq!(offset_of!(Header, sra_count), 108);
        assert_eq!(offset_of!(Header, profile), 109);
        assert_eq!(offset_of!(Header, end_reason), 110);
        assert_eq!(offset_of!(Header, settings), 111);
        assert_eq!(offset_of!(Header, feature_bits), 112);
        assert_eq!(offset_of!(Header, feature_count), 120);
        assert_eq!(offset_of!(Header, dcache_line_log2), 121);
        assert_eq!(offset_of!(Header, span_lo), 122);
        assert_eq!(offset_of!(Header, pre_nzcv_register), 124);
    }

    #[test]
    fn completion_records() {
        let site = |kind, width, g2| Site {
            kind,
            width,
            guest_offset2: g2,
            ..unsafe { core::mem::zeroed() }
        };
        // fexc series23-m3's records: mov eax, [m]; mov ah, [m]; movsx rax, word [m]; mov [m], ch; mov qword [m], imm32.
        let c = |length, store, reg, high, dest, width, signed| Completion {
            length,
            store,
            reg,
            high,
            dest,
            width,
            signed,
        };
        assert_eq!(
            completion(&site(kind::LOAD, 4, 0x8000_2803)),
            Some(c(3, false, 0, false, 4, 4, false))
        );
        assert_eq!(
            completion(&site(kind::LOAD, 1, 0x8000_0202)),
            Some(c(2, false, 0, true, 1, 1, false))
        );
        assert_eq!(
            completion(&site(kind::LOAD, 2, 0x8000_5c04)),
            Some(c(4, false, 0, false, 8, 2, true))
        );
        assert_eq!(
            completion(&site(kind::STORE, 1, 0x8000_0012)),
            Some(c(2, true, 0, false, 0, 1, false))
        );
        assert_eq!(
            completion(&site(kind::STORE, 8, 0x8000_3018)),
            Some(c(8, true, 0, false, 0, 8, false))
        );
        for bad in [
            site(kind::LOAD, 4, NONE32),
            site(kind::LOAD, 2, 0x8000_2803), // width disagrees with the site
            site(kind::STORE, 4, 0x8000_2803), // direction disagrees
            site(kind::LOAD, 4, 0x8000_2800), // length 0
            site(kind::LOAD, 4, 0x0000_2803), // no marker
            site(kind::LOAD, 4, 0x8001_2803), // stray bits
            site(kind::LOAD, 1, 0x8000_02e2), // AH..BH of register 7
            site(kind::LOAD, 4, 0x8000_6803), // sign-extend to its own width
            site(kind::LOAD, 2, 0x8000_1002), // a 1-byte destination for a 2-byte access
            site(kind::STORE, 4, 0x8000_2833), // a store naming a register
            site(kind::ATOMIC, 4, 0x8000_2803),
            site(kind::STORE, 8, X87_INT64), // the marks of the x87 integer store and of a gather's element load
            site(kind::LOAD, 4, GATHER_ELEMENT),
            site(kind::LOAD, 8, GATHER_ELEMENT),
            Site {
                rmw: RMW_LOAD,
                ..site(kind::LOAD, 4, 0x8000_2803)
            },
        ] {
            assert_eq!(completion(&bad), None, "{bad:?}");
        }
        // Gather plan: only a load site carries the element mark.
        assert!(gather_element(&site(kind::LOAD, 4, GATHER_ELEMENT)) && gather_element(&site(kind::LOAD, 8, GATHER_ELEMENT)));
        assert!(!gather_element(&site(kind::STORE, 4, GATHER_ELEMENT)) && !gather_element(&site(kind::LOAD, 4, X87_INT64)));
    }

    #[test]
    fn string_completion_records() {
        let enc = |len: u32, op: u32, lw: u32, rep: u32, a32: u32, seg: u32| {
            len | (op << 4) | (lw << 7) | (rep << 9) | (a32 << 11) | (seg << 12) | (1u32 << 30)
        };
        let site = |kind, width, data_class, g2| Site {
            kind,
            width,
            data_class,
            guest_offset2: g2,
            ..unsafe { core::mem::zeroed() }
        };
        let sc = |length, op, width, repeat, addr32, src_seg| StringCompletion {
            length,
            op,
            width,
            repeat,
            addr32,
            src_seg,
        };
        // rep movsd (width=4, len=2, F3, DS=3) on both load and store sites.
        let r_movsd = enc(2, 0, 2, 1, 0, 3);
        assert_eq!(
            string_completion(&site(kind::LOAD, 4, CLASS_GPR, r_movsd)),
            Some(sc(2, StringOp::Movs, 4, STRING_REP, false, 3))
        );
        assert_eq!(
            string_completion(&site(kind::STORE, 4, CLASS_GPR, r_movsd)),
            Some(sc(2, StringOp::Movs, 4, STRING_REP, false, 3))
        );
        assert_eq!(completion(&site(kind::LOAD, 4, CLASS_GPR, r_movsd)), None);
        // Bulk rep movsb/movsq pairs, bulk rep stosb/stosq pairs, 67h + FS/GS, compat32 SS:, REPNE cmpsq/scasb.
        assert_eq!(
            string_completion(&site(kind::LOAD_PAIR, 16, CLASS_GPR, enc(2, 0, 0, 1, 0, 3))),
            Some(sc(2, StringOp::Movs, 1, STRING_REP, false, 3))
        );
        assert_eq!(
            string_completion(&site(kind::STORE_PAIR, 16, CLASS_GPR, enc(3, 0, 3, 1, 0, 3))),
            Some(sc(3, StringOp::Movs, 8, STRING_REP, false, 3))
        );
        assert_eq!(
            string_completion(&site(kind::STORE_PAIR, 32, CLASS_FPR, enc(3, 1, 3, 1, 0, 3))),
            Some(sc(3, StringOp::Stos, 8, STRING_REP, false, 3))
        );
        assert_eq!(
            string_completion(&site(kind::STORE_PAIR, 16, CLASS_GPR, enc(2, 1, 0, 1, 0, 3))),
            Some(sc(2, StringOp::Stos, 1, STRING_REP, false, 3))
        );
        assert_eq!(
            string_completion(&site(kind::LOAD, 4, CLASS_GPR, enc(3, 2, 2, 0, 1, 4))),
            Some(sc(3, StringOp::Lods, 4, STRING_REP_NONE, true, 4))
        );
        assert_eq!(
            string_completion(&site(kind::LOAD, 8, CLASS_GPR, enc(3, 3, 3, 2, 0, 5))),
            Some(sc(3, StringOp::Cmps, 8, STRING_REPNE, false, 5))
        );
        assert_eq!(
            string_completion(&site(kind::LOAD, 1, CLASS_GPR, enc(2, 4, 0, 2, 0, 3))),
            Some(sc(2, StringOp::Scas, 1, STRING_REPNE, false, 3))
        );
        assert_eq!(
            string_completion(&site(kind::LOAD, 4, CLASS_GPR, enc(2, 3, 2, 0, 0, 2))),
            Some(sc(2, StringOp::Cmps, 4, STRING_REP_NONE, false, 2))
        );
        for bad in [
            site(kind::LOAD, 4, CLASS_GPR, NONE32),
            site(kind::LOAD, 4, CLASS_GPR, 0x8000_2803), // scalar tag
            site(kind::LOAD, 4, CLASS_GPR, enc(2, 0, 2, 1, 0, 3) | (1 << 15)), // reserved bit
            site(kind::LOAD, 4, CLASS_GPR, enc(0, 0, 2, 1, 0, 3)), // len 0
            site(kind::LOAD, 4, CLASS_GPR, enc(2, 5, 2, 1, 0, 3)), // invalid op
            site(kind::LOAD, 4, CLASS_GPR, enc(2, 0, 2, 3, 0, 3)), // invalid repeat 3
            site(kind::LOAD, 4, CLASS_GPR, enc(2, 0, 2, 2, 0, 3)), // REPNE on MOVS
            site(kind::STORE, 4, CLASS_GPR, enc(2, 1, 2, 2, 0, 3)), // REPNE on STOS
            site(kind::LOAD, 4, CLASS_GPR, enc(2, 2, 2, 2, 0, 3)), // REPNE on LODS
            site(kind::LOAD, 4, CLASS_GPR, enc(2, 0, 2, 0, 0, 6)), // src_seg > 5
            site(kind::STORE, 4, CLASS_GPR, enc(2, 1, 2, 0, 0, 4)), // non-DS seg on STOS
            site(kind::LOAD, 4, CLASS_GPR, enc(2, 4, 2, 0, 0, 4)), // non-DS seg on SCAS
            site(kind::LOAD_PAIR, 16, CLASS_GPR, enc(2, 0, 2, 1, 0, 3)), // bulk MOVSD pair invalid
            site(kind::LOAD_PAIR, 16, CLASS_GPR, enc(2, 0, 0, 0, 0, 3)), // non-REP pair invalid
            site(kind::STORE_PAIR, 32, CLASS_FPR, enc(2, 0, 3, 1, 0, 3)), // FPR pair on MOVS invalid
            site(kind::STORE, 4, CLASS_GPR, enc(2, 2, 2, 0, 0, 3)), // store on LODS invalid
            site(kind::LOAD, 2, CLASS_GPR, r_movsd), // width mismatch
            Site { rmw: RMW_LOAD, ..site(kind::LOAD, 4, CLASS_GPR, r_movsd) },
        ] {
            assert_eq!(string_completion(&bad), None, "{bad:?}");
        }
    }

    #[test]
    fn site_layout() {
        assert_eq!(offset_of!(Site, native_offset), 0);
        assert_eq!(offset_of!(Site, guest_offset), 4);
        assert_eq!(offset_of!(Site, guest_offset2), 8);
        assert_eq!(offset_of!(Site, insn_native_offset), 12);
        assert_eq!(offset_of!(Site, imm), 16);
        assert_eq!(offset_of!(Site, kind), 20);
        assert_eq!(offset_of!(Site, width), 21);
        assert_eq!(offset_of!(Site, intent), 22);
        assert_eq!(offset_of!(Site, rmw), 23);
        assert_eq!(offset_of!(Site, segment), 24);
        assert_eq!(offset_of!(Site, base_reg), 25);
        assert_eq!(offset_of!(Site, index_reg), 26);
        assert_eq!(offset_of!(Site, extend), 27);
        assert_eq!(offset_of!(Site, shift), 28);
        assert_eq!(offset_of!(Site, writeback), 29);
        assert_eq!(offset_of!(Site, writeback_delta), 30);
        assert_eq!(offset_of!(Site, data_reg), 31);
        assert_eq!(offset_of!(Site, data_class), 33);
        assert_eq!(offset_of!(Site, nzcv), 34);
        assert_eq!(offset_of!(Site, cf_inverted), 35);
        assert_eq!(offset_of!(Site, flags_written_before), 36);
        assert_eq!(offset_of!(Site, ordering), 37);
        assert_eq!(offset_of!(Site, completed_effects), 38);
        assert_eq!(offset_of!(Site, located), 39);
    }

    #[test]
    fn table_entry_layout() {
        assert_eq!(offset_of!(RegionStop, native_offset), 0);
        assert_eq!(offset_of!(RegionStop, guest_offset), 4);
        assert_eq!(offset_of!(Reloc, offset), 0);
        assert_eq!(offset_of!(Reloc, kind), 4);
        assert_eq!(offset_of!(Reloc, register), 5);
        assert_eq!(offset_of!(Reloc, size), 6);
        assert_eq!(offset_of!(Reloc, value), 8);
    }

    #[test]
    fn magic_and_version() {
        assert_eq!(&MAGIC[..6], b"NFXOBJ");
        assert_eq!(VERSION, 6);
        assert_eq!(COMPAT_VERSION, 8);
        assert_eq!(SETTING_REGION, 16);
    }

    #[test]
    fn region_stops_parse_and_bounds() {
        let mut h: Header = unsafe { core::mem::zeroed() };
        h.magic = MAGIC;
        h.version = VERSION;
        h.header_size = 128;
        let mut buf = vec![0u8; 160];
        let mut out = Vec::new();
        assert_eq!(region_stops(&buf, &h, |s| out.push(s)), Ok(0));
        assert!(out.is_empty());

        // Nonzero offset with zero count refused.
        h.stops_offset = 128;
        assert!(region_stops(&buf, &h, |_| {}).is_err());

        // Two stops at offset 128.
        h.stops_count = 2;
        buf[128..132].copy_from_slice(&12u32.to_le_bytes());
        buf[132..136].copy_from_slice(&0x10u32.to_le_bytes());
        buf[136..140].copy_from_slice(&44u32.to_le_bytes());
        buf[140..144].copy_from_slice(&0x40u32.to_le_bytes());
        assert_eq!(region_stops(&buf, &h, |s| out.push(s)), Ok(2));
        assert_eq!(
            out,
            vec![
                RegionStop { native_offset: 12, guest_offset: 0x10 },
                RegionStop { native_offset: 44, guest_offset: 0x40 },
            ]
        );

        // Truncated, misaligned, or inside header refused.
        assert!(region_stops(&buf[..143], &h, |_| {}).is_err());
        h.stops_offset = 130;
        assert!(region_stops(&buf, &h, |_| {}).is_err());
        h.stops_offset = 64;
        assert!(region_stops(&buf, &h, |_| {}).is_err());
    }

    fn encode(out: &mut Vec<u8>, dn: i64, dg: i64) {
        let (b, n) = pc_delta_bytes(dn, dg);
        out.extend(&b[..n]);
    }

    #[test]
    fn avx_high_map_record_roundtrip_and_rejects() {
        let mut s = unsafe { std::mem::zeroed::<Site>() };
        s.kind = kind::AVXHIGHMAP;
        s.insn_native_offset = 0x24;
        s.native_offset = 0x24 | 2;
        s.located = 1;
        s.completed_effects = EFFECTS_NONE;
        let regs: [u8; 16] = [
            12, AVX_HIGH_ZERO, NO_REG, 15,
            31, 0, NO_REG, AVX_HIGH_ZERO,
            NO_REG, 7, NO_REG, NO_REG,
            NO_REG, NO_REG, 14, AVX_HIGH_ZERO,
        ];
        s.guest_offset2 = u32::from_le_bytes([regs[0], regs[1], regs[2], regs[3]]);
        s.imm = i32::from_le_bytes([regs[4], regs[5], regs[6], regs[7]]);
        s.width = regs[8];
        s.intent = regs[9];
        s.rmw = regs[10];
        s.segment = regs[11];
        s.base_reg = regs[12];
        s.index_reg = regs[13];
        s.extend = regs[14];
        s.shift = regs[15];
        assert_eq!(avx_high_map(&s), Some(AvxHighMap { reg: regs }));
        assert!(!kind::is_stub_kind(kind::AVXHIGHMAP));

        let mut bad = s;
        bad.native_offset = 0x24 | 1;
        assert!(avx_high_map(&bad).is_none());

        let mut bad_reg = s;
        bad_reg.width = 32; // invalid host vector register
        assert!(avx_high_map(&bad_reg).is_none());

        let mut bad_wb = s;
        bad_wb.writeback = WB_PRE;
        assert!(avx_high_map(&bad_wb).is_none());
    }

    #[test]
    fn maskmov_element_and_stub_kind() {
        assert!(kind::is_stub_kind(kind::MASKMOV));
        assert_eq!(kind::MASKMOV, 28);
        let mut s = unsafe { std::mem::zeroed::<Site>() };
        s.guest_offset2 = MASKMOV_ELEMENT;
        assert!(completion(&s).is_none());
        assert!(string_completion(&s).is_none());
        s.kind = kind::LOAD;
        assert!(maskmov_element(&s));
        assert!(!gather_element(&s));
        s.kind = kind::STORE;
        assert!(maskmov_element(&s));
        s.kind = kind::PUSH;
        assert!(!maskmov_element(&s));
    }

    #[test]
    fn rip_stream() {
        // Every form: 8-bit, 16-bit (a zero and a negative guest delta, a zero native one), 32-bit and 64-bit; the bytes of the
        // first four as FEX's encoder writes them (vl64pair: 8-bit (dg - 1) << 4 | (dn - 1) >> 2; 16-bit 0b10 << 6 | dg, dn / 4).
        assert_eq!(pc_delta_bytes(8, 1).0[..1], [0x01]);
        assert_eq!(pc_delta_bytes(64, 8).0[..1], [0x7f]);
        assert_eq!(pc_delta_bytes(0, 0).0[..2], [0x80, 0]);
        assert_eq!(pc_delta_bytes(-8, -2).0[..2], [0xbe, 0xfe]);
        assert_eq!(pc_delta_bytes(1 << 40, 0).1, 17);
        let want = [(8u32, 0u32), (12, 3), (12, 3), (300, 3), (296, 40), (296 + 4096, 40 + 100), (296 + 4100, 40 + 101), (296 + 4104, 40 + 99)];
        let mut stream = Vec::new();
        let (mut n, mut g) = (0i64, 0i64);
        for &(a, b) in &want {
            encode(&mut stream, i64::from(a) - n, i64::from(b) - g);
            (n, g) = (i64::from(a), i64::from(b));
        }
        let mut code = vec![0u8; 16];
        let mut tail = [0u8; TAIL_BYTES];
        tail[TAIL_ENTRY_COUNT..][..4].copy_from_slice(&(want.len() as u32).to_le_bytes());
        tail[TAIL_ENTRY_OFFSET..][..4].copy_from_slice(&(TAIL_BYTES as u32).to_le_bytes());
        code.extend(tail);
        code.extend(&stream);
        let mut got = Vec::new();
        assert_eq!(pc_entries(&code, 16, |p| got.push((p.native_offset, p.guest_offset))), Ok(want.len() as u32));
        assert_eq!(got, want);
        // Truncated anywhere, a count past the code, a tail past it, an entry below 0: refused.
        for cut in 16 + TAIL_BYTES..code.len() {
            assert!(pc_entries(&code[..cut], 16, |_| {}).is_err(), "{cut}");
        }
        assert!(pc_entries(&code, 20, |_| {}).is_err());
        let mut big = code.clone();
        big[16 + TAIL_ENTRY_COUNT..][..4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(pc_entries(&big, 16, |_| {}).is_err());
        let mut neg = code[..16 + TAIL_BYTES].to_vec();
        neg[16 + TAIL_ENTRY_COUNT] = 1;
        encode(&mut neg, -4, 0);
        assert!(pc_entries(&neg, 16, |_| {}).is_err());
    }
}
