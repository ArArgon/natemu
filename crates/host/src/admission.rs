//! Admission of fexc code objects (`natemu_abi::code_object`) for the execution
//! mode, before anything reaches the VM. Object validation, always: header, profile, sizes and offsets, feature
//! profile against the vCPU's ID registers, sorted in-body access sites of supported kinds, check-stub records and
//! guest-RIP relocations of the requested RIP; then the code ([`structure`]): x25/x28 rules, sites, exits, division
//! `svc`s and control flow, everything the resident relies on. The code-shape check (that fexc emitted exactly the
//! split, branch-target and #DE checks and only the instruction classes it is known to emit) is a debug option
//! (the caller's [`crate::execution::Compiler::shape`]: the program driver's `--code-shape`, which the test runners
//! pass, except `run_slice3_vm.py contain`): hardware protects EL1 resident mappings from translated EL0 code; the
//! selected EL0 FEX-frame alias remains a guest-accessible deviation. A producer bug stays confined to the vCPU's guest.
//! The tail's literal slot is resolved here; the literal
//! exits are returned as link points and the computed exit's branch for the resident to relocate.
use natemu_abi::code_object::{self as object, Header, PcEntry, Reloc, Site};
use natemu_abi::execution::{
    ENTRY_OFFSET, LinkPoint, MAX_LINK_POINTS, PRE_NZCV_REG, SRA, SRA32, SREG_DS, SREG_FS, SREG_GS,
    STAGING_BYTES, cache::MAX_BLOCK_BYTES,
};

mod structure;
#[cfg(test)]
mod corpus;

pub(crate) use structure::canonical;

/// The vCPU ID registers features are checked against, in the order of [`Detect::Fields`]' register index. MMFR2 (LSE2) joined for the startup
/// probe ([`crate::probe`]); no fexc feature reads it.
pub(crate) const ID_REGISTERS: [(&str, u16); 6] = [
    ("ID_AA64ISAR0_EL1", 0xc030),
    ("ID_AA64ISAR1_EL1", 0xc031),
    ("ID_AA64PFR0_EL1", 0xc020),
    ("ID_AA64MMFR0_EL1", 0xc038),
    ("ID_AA64MMFR1_EL1", 0xc039),
    ("ID_AA64MMFR2_EL1", 0xc03a),
];
const ISAR0: usize = 0;
const ISAR1: usize = 1;
const PFR0: usize = 2;
const MMFR0: usize = 3;
const MMFR1: usize = 4;
const MMFR2: usize = 5;

/// How a host feature is detected.
#[derive(Clone, Copy)]
pub(crate) enum Detect {
    /// A code-generation setting or guest-visible x86 feature: nothing.
    Nothing,
    /// ID register fields (register, shift, minimum value), all required.
    Fields(&'static [(usize, u32, u64)]),
    /// Needs a register this host cannot read (ID_AA64ISAR2, DCZID, SVE length): refused.
    Unverifiable,
    /// ID register fields (register, shift) that must not read 0xF (the signed "not implemented" of Armv8.0 FP and AdvSIMD).
    Present(&'static [(usize, u32)]),
    /// Apple's TSO bit: ACTLR_EL1 bit 1 reads back set after the resident's setup wrote it ([`crate::probe`] only).
    Tso,
}
/// What natemu does with a host feature (CPU-features plan section 2.2a). `Required` and `Exactness` are checked by the
/// startup probe; the others only decide what fexc is told.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Class {
    /// A core guest feature or the machine cannot run without it: startup refuses, listing every missing item.
    Required,
    /// Runs without it, but a guest-visible result differs from x86 (AFP): the startup line names it.
    Exactness,
    /// A fallback exists; fexc gets `name=0` and emits FEX's fallback (the fallback gate, `debug.translation.hide_features`).
    Speed,
    /// Used only when a command-line option asks for it (SB, CSV3).
    Option,
    /// Present on some hosts, never used: the reason.
    Off(&'static str),
    /// Nothing in natemu or fexc uses it; listed so a new use has to change its class.
    Unused,
    /// Not a host feature: a code-generation setting or a guest-visible x86 bit fexc forces (no vCPU dependency).
    Setting,
}
// (Not `Class::*`: its `Option` would shadow the prelude's.)
use {
    Class::{Exactness, Off, Required, Setting, Speed, Unused},
    Detect::*,
};
/// One host feature row.
pub(crate) struct Feature {
    /// fexc's name (`--feature NAME=0`; `features.host_features` in every reply).
    pub name: &'static str,
    /// Arm's name (`FEAT_DotProd`) for the startup lines; empty for features they never name.
    pub arm: &'static str,
    pub detect: Detect,
    pub class: Class,
    /// Present on every supported chip's vCPU (the M1, M2 and M4 records; the plan's appendix floor).
    #[allow(dead_code)] // read by the policy tests; chunk 1's validator and the host-derived mask use it
    pub floor: bool,
    /// The admission encoding class that depends on it (documentation; `structure.rs` holds the check).
    #[allow(dead_code)] // documentation
    pub encodes: &'static str,
}
const fn feature(name: &'static str, detect: Detect, class: Class, floor: bool) -> Feature {
    Feature {
        name,
        arm: "",
        detect,
        class,
        floor,
        encodes: "",
    }
}
const KEPT_OFF: Class = Off("kept off to match the reference producer");
/// fexc's feature table (`fexc.cpp FeatureTable`), in object bit order, names and order checked against every fexc reply.
pub(crate) const FEATURES: [Feature; 32] = [
    Feature {
        encodes: "LSE-only atomics (LOCK forms, XCHG, CMPXCHG; no exclusive-pair loops)",
        ..feature("atomics_lse", Fields(&[(ISAR0, 20, 2)]), Required, true)
    },
    feature("lrcpc", Fields(&[(ISAR1, 20, 1)]), KEPT_OFF, true),
    feature("lrcpc2", Fields(&[(ISAR1, 20, 2)]), KEPT_OFF, true),
    feature("sve128", Fields(&[(PFR0, 32, 1)]), Unused, false),
    feature("sve256", Unverifiable, Unused, false),
    feature("preserve_all_abi", Nothing, Setting, false),
    Feature {
        encodes: "VRCP*/VRSQRT*: 12-bit frecpe/frsqrte with AFP+RPRES, else fdiv/fsqrt",
        arm: "FEAT_RPRES",
        ..feature("rpres", Unverifiable, Speed, false)
    },
    feature("wfxt", Unverifiable, KEPT_OFF, false),
    feature("flagm", Fields(&[(ISAR0, 52, 1)]), Required, true),
    Feature {
        encodes: "AXFLAG/XAFLAG (SSE compare flags)",
        arm: "FEAT_FlagM2",
        ..feature("flagm2", Fields(&[(ISAR0, 52, 2)]), Speed, true)
    },
    // Exactness, not Speed: FEX's ADDSUBPS fallback without FCMA flips a NaN's sign (AFP inventory 1.4).
    Feature { arm: "FEAT_FCMA", ..feature("fcma", Fields(&[(ISAR1, 16, 1)]), Exactness, true) },
    feature("crc32", Fields(&[(ISAR0, 16, 1)]), Required, true),
    feature("aes", Fields(&[(ISAR0, 4, 1)]), Required, true),
    feature("sha", Fields(&[(ISAR0, 8, 1), (ISAR0, 12, 1)]), Required, true),
    feature("pmull128", Fields(&[(ISAR0, 4, 2)]), Required, true),
    feature("rng", Fields(&[(ISAR0, 60, 1)]), Unused, false),
    Feature {
        encodes: "POPCNT: without CSSC a vector sequence",
        arm: "FEAT_CSSC",
        ..feature("cssc", Unverifiable, Speed, false)
    },
    Feature { arm: "FEAT_AFP", ..feature("afp", Fields(&[(MMFR1, 44, 1)]), Exactness, false) },
    Feature { arm: "FEAT_FRINTTS", ..feature("frintts", Fields(&[(ISAR1, 32, 1)]), Speed, true) },
    Feature { arm: "FEAT_MOPS", ..feature("mops", Unverifiable, Speed, false) },
    Feature { arm: "FEAT_I8MM", ..feature("i8mm", Fields(&[(ISAR1, 52, 1)]), Speed, false) },
    // Speed for now: nothing emits it until AVX-VNNI is built (plan section 2.2a).
    Feature { arm: "FEAT_DotProd", ..feature("dotprod", Fields(&[(ISAR0, 44, 1)]), Speed, true) },
    Feature {
        encodes: "RDTSC counter read: CNTVCTSS with ECV, else ISB and CNTVCT",
        arm: "FEAT_ECV",
        ..feature("ecv", Fields(&[(MMFR0, 60, 1)]), Speed, false)
    },
    feature("clzero", Unverifiable, Unused, false),
    feature("svebitperm", Unverifiable, Unused, false),
    // Kept off (undetectable, `Unused`): FEXCore reads SupportsFloatExceptions nowhere (it is only set in
    // Source/Common/HostFeatures.cpp), so off is the pinned safe choice. Trapped FP exceptions are not this row: natemu's own
    // `fptraps` check is the resident's FPCR readback at its first run (`probe::fptraps_refusal`).
    feature("float_exceptions", Unverifiable, Unused, false),
    feature("cache_maintenance_ops", Nothing, Setting, false),
    feature("prefer_zva_for_vzero", Unverifiable, Setting, false),
    feature("x86_avx", Nothing, Setting, false),
    feature("x86_aes256", Nothing, Setting, false),
    feature("x86_3dnow", Nothing, Setting, false),
    feature("x86_sse4a", Nothing, Setting, false),
];
/// Machine needs that are not fexc features (no object bit, no `--feature`): the startup probe's own rows.
pub(crate) const MACHINE: [(&str, Detect, Class); 6] = [
    ("lse2", Fields(&[(MMFR2, 32, 1)]), Required),
    ("apple_tso", Tso, Required),
    // Armv8.0 FP and AdvSIMD (PFR0[19:16], [23:20]): every SSE-through-AVX2 form; 0xf means not implemented.
    ("fp", Present(&[(PFR0, 16)]), Required),
    ("advsimd", Present(&[(PFR0, 20)]), Required),
    ("csv3", Fields(&[(PFR0, 60, 1)]), Class::Option),
    ("sb", Fields(&[(ISAR1, 36, 1)]), Class::Option),
];
/// Index (object bit) of the FEATURES row `name`: a lookup, so no code hard-codes a position. Fails to compile (const) or
/// panics when there is no such row.
pub(crate) const fn index(name: &str) -> usize {
    let mut i = 0;
    while i < FEATURES.len() {
        if str_eq(FEATURES[i].name, name) {
            return i;
        }
        i += 1;
    }
    panic!("no such host feature");
}
const fn str_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}
/// Whether `d` holds for ID register values `id` (`tso`: the TSO readback). Unverifiable never does.
pub(crate) fn detected(d: &Detect, id: &[u64; ID_REGISTERS.len()], tso: bool) -> bool {
    match d {
        Nothing => true,
        Fields(fields) => fields
            .iter()
            .all(|&(r, shift, min)| (id[r] >> shift) & 15 >= min),
        Present(fields) => fields.iter().all(|&(r, shift)| (id[r] >> shift) & 15 != 15),
        Unverifiable => false,
        Tso => tso,
    }
}

/// Feature bits the vCPU with these ID register values can execute.
pub(crate) fn supported_features(id: &[u64; ID_REGISTERS.len()]) -> u64 {
    (FEATURES.iter().enumerate())
        .filter(|(_, f)| detected(&f.detect, id, true))
        .fold(0, |bits, (i, _)| bits | 1 << i)
}
/// fexc `--feature` overrides that turn off every feature the vCPU lacks, plus `rpres=1` when live-probed (fexc's
/// default profile keeps `rpres` off so standalone fexc tests keep their reference baseline).
pub(crate) fn feature_overrides(supported: u64) -> Vec<String> {
    let mut out: Vec<String> = (FEATURES.iter().enumerate())
        .filter(|&(i, _)| supported & 1 << i == 0)
        .map(|(_, f)| format!("{}=0", f.name))
        .collect();
    if supported & (1 << index("rpres")) != 0 {
        out.push("rpres=1".to_string());
    }
    out
}
/// The feature bits `debug.translation.hide_features` (comma-separated fexc names; test only: the fallback gate, plan
/// section 2.2a) names. An unknown name is an error, and so is one that is not a Speed or Exactness feature (Required ones have no off
/// path, the rest changes nothing or cannot be read from the vCPU). The caller clears them from `supported`; admission's subset check is unaffected.
pub(crate) fn forced_off(list: &str) -> Result<u64, String> {
    (list.split(',').filter(|n| !n.is_empty()))
        .try_fold(0, |bits, name| match FEATURES.iter().position(|f| f.name == name) {
            Some(i) if matches!(FEATURES[i].class, Speed | Exactness) => Ok(bits | 1 << i),
            Some(_) => Err(format!("{name} is not a speed or exactness feature")),
            None => Err(format!("unknown feature {name:?}")),
        })
}

/// An object the host translates again from the same RIP with fewer guest instructions: its instruction count and why, the
/// typed stop's reason when one instruction is still too much. I9 review: code over [`MAX_BLOCK_BYTES`] (`code_too_large`).
/// R2 review: a spill area (`spill_area`; admission verifies no spill-slot code, so a block that needs one is refused; fewer
/// instructions have fewer live values). `None` otherwise (including an object too short to hold a header: [`admit`]
/// refuses it).
pub(crate) fn retry(bytes: &[u8]) -> Option<(u32, &'static str)> {
    let h = (bytes.len() >= std::mem::size_of::<Header>()).then(|| record::<Header>(bytes, 0))?;
    match () {
        _ if h.code_size as usize > MAX_BLOCK_BYTES => Some((h.guest_insns, "code_too_large")),
        _ if h.spill_bytes != 0 => Some((h.guest_insns, "spill_area")),
        _ => None,
    }
}
fn record<T: Copy>(bytes: &[u8], offset: usize) -> T {
    assert!(offset + size_of::<T>() <= bytes.len());
    unsafe { std::ptr::read_unaligned(bytes.as_ptr().add(offset).cast()) }
}
/// `count` records of `T` at `offset`, aligned and inside `[from, to)`, into `out` (emptied first).
fn table<T: Copy>(
    out: &mut Vec<T>,
    bytes: &[u8],
    offset: u32,
    count: u32,
    from: usize,
    to: usize,
) -> Result<(), String> {
    let (offset, count) = (offset as usize, count as usize);
    let end = count
        .checked_mul(size_of::<T>())
        .and_then(|n| n.checked_add(offset));
    if offset < from || end.is_none_or(|end| end > to) || offset % align_of::<T>() != 0 {
        return Err(format!("table at {offset:#x} x{count} outside the object"));
    }
    out.clear();
    out.extend((0..count).map(|i| record::<T>(bytes, offset + i * size_of::<T>())));
    Ok(())
}

/// Tests: `object` with its PC entries (FEX's RIP stream in the code's tail) changed by `f` and written back in FEX's encoding
/// where the stream was; when the new stream is longer than the code after it, the code grows (by 16-byte steps, zeros),
/// and the site and relocation tables and the sizes move with it.
#[cfg(test)]
pub(crate) fn with_pc_entries(object: &[u8], f: impl FnOnce(&mut Vec<PcEntry>)) -> Vec<u8> {
    let h: Header = record(object, 0);
    let (code, size, region) = (h.code_offset as usize, h.code_size as usize, h.code_region_end as usize);
    let mut pcs = Vec::new();
    object::pc_entries(&object[code..code + size], h.code_region_end, |p| pcs.push(p)).expect("the object's PC entries");
    f(&mut pcs);
    let mut stream = Vec::new();
    let (mut n, mut g) = (0i64, 0i64);
    for p in &pcs {
        let (b, k) = object::pc_delta_bytes(i64::from(p.native_offset) - n, i64::from(p.guest_offset) - g);
        stream.extend(&b[..k]);
        (n, g) = (i64::from(p.native_offset), i64::from(p.guest_offset));
    }
    let tail = code + region;
    let start = tail + u32::from_le_bytes(object[tail + object::TAIL_ENTRY_OFFSET..][..4].try_into().unwrap()) as usize;
    let grow = (start + stream.len()).saturating_sub(code + size).next_multiple_of(16);
    let mut out = object[..code + size].to_vec();
    out.resize(code + size + grow, 0);
    out.extend(&object[code + size..]);
    out[start..code + size + grow].fill(0);
    out[start..start + stream.len()].copy_from_slice(&stream);
    out[tail + object::TAIL_ENTRY_COUNT..][..4].copy_from_slice(&(pcs.len() as u32).to_le_bytes());
    let mut h2 = h;
    h2.code_size += grow as u32;
    h2.total_size += grow as u32;
    for at in [&mut h2.sites_offset, &mut h2.stops_offset, &mut h2.relocs_offset] {
        if *at as usize >= code + size {
            *at += grow as u32;
        }
    }
    let raw = unsafe { std::slice::from_raw_parts((&raw const h2).cast::<u8>(), size_of::<Header>()) };
    out[..size_of::<Header>()].copy_from_slice(raw);
    out
}

/// Feature bit of FlagM (the contract requires it: FEX emits CFINV/RMIF).
const FLAGM: u64 = 1 << index("flagm");

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Admitted {
    /// The object with its guest-RIP literals resolved.
    pub object: Vec<u8>,
    /// Guest bytes the block translated from `rip`.
    pub guest_bytes: u32,
    /// Guest instructions in it.
    pub guest_insns: u32,
    /// Why translation ended ([`object::end_reason`]).
    pub end_reason: u8,
    /// Its literal exits, the only words the resident's linker may rewrite.
    pub links: Vec<LinkPoint>,
    /// Its computed exit's branch to the dispatcher, which the resident relocates.
    pub dispatch_exit: Option<u32>,
    /// X2: the RIP of the REP string instruction that ends the block (proven from the guest bytes): its self-exits are
    /// the link points to it.
    pub rep_self: Option<u64>,
    /// Perf chunk 25: its first instruction is a translated STI ([`interrupt_flag`]): the resident runs that STI itself
    /// where the block's slow path would exit to the block's own start, and never links that exit.
    pub sti_first: bool,
    /// Perf chunk 26: it holds a bulk REP STOS loop (fexc's `--bulk`; the host refuses one it did not ask for).
    pub bulk: bool,
    /// The guest offset of its last instruction (the performance log reads it for a call's return site).
    pub last: u32,
}

/// Direct branch target of the x86 instruction `insn` ending at `end`
/// (jmp/jcc rel8/rel32, loopne/loope/loop/jrcxz rel8, call rel32), if it is one. REX and the ES/CS/SS/DS segment
/// overrides may precede the opcode: in 64-bit mode those segments are null and a near direct branch has no memory
/// operand, so they change nothing (2E/3E are Jcc hints; Linux's `-mindirect-branch-cs-prefix` emits `2e e8 rel32`).
/// 0x67 (I10) may too: the target is RIP + rel in 64-bit mode whatever the address size (it selects only ECX for
/// LOOP/JECXZ); linkers relax `call *f@GOTPCREL(%rip)` to `addr32 call f`.
/// X1c: F2 too: MPX's BND prefix on CALL/RET/JMP/Jcc, ignored without MPX (fexc compiles such a branch as without it).
/// R2 review: FS/GS too (reserved with a branch by the SDM; processors ignore them, and fexc compiles the branch as
/// without them). 66 too: Intel ignores it on a near direct branch in 64-bit mode (the operand size is forced to 64 bits,
/// the displacement stays rel8/rel32: SDM Vol.2 CALL/JMP/Jcc, Appendix A "f64"), and fexc decodes it so (patch 0029).
fn branch_target(insn: &[u8], end: u64) -> Option<u64> {
    let start = insn.iter().position(|&b| {
        b & 0xf0 != 0x40
            && !matches!(
                b,
                0x26 | 0x2e | 0x36 | 0x3e | 0x64 | 0x65 | 0x66 | 0x67 | 0xf2
            )
    })?;
    let rel = match &insn[start..] {
        [0xeb | 0x70..=0x7f | 0xe0..=0xe3, r] => *r as i8 as i64,
        [0xe9 | 0xe8, r @ ..] | [0x0f, 0x80..=0x8f, r @ ..] if r.len() == 4 => {
            i32::from_le_bytes(r.try_into().unwrap()) as i64
        }
        _ => return None,
    };
    Some(end.wrapping_add(rel as u64))
}

/// M2: a guest address of 32-bit code (`bits32`) wraps at 4 GiB, as fexc compiles its branch targets and return addresses.
pub(super) fn wrap(address: u64, bits32: bool) -> u64 {
    if bits32 { address & 0xffff_ffff } else { address }
}

/// Whether `insn` is a REP/REPE/REPNE string instruction (movs, cmps, stos, lods, scas): legacy prefixes including F2 or
/// F3 (and REX bytes, [`crate::system::opcode_at`]), then a4-a7/aa-af as the instruction's last byte. Such an instruction ends its block and exits to its own RIP while RCX is
/// not 0 (I2), so that RIP is a proven literal-exit target.
fn rep_string(insn: &[u8]) -> bool {
    let (o, _) = crate::system::opcode_at(insn);
    let rep = insn[..o].iter().any(|&b| b == 0xf2 || b == 0xf3);
    rep && o + 1 == insn.len() && matches!(insn[o], 0xa4..=0xa7 | 0xaa..=0xaf)
}

/// Whether `insn` is exactly one LOCK NEG with a memory operand (legacy prefixes including F0 and REX bytes, f6/f7 /3,
/// mod != 3, its SIB and displacement bytes). Its compare-and-swap exits to its own RIP when it loses a race (I3, fexc
/// patch 0016), and it ends its block, so that RIP is a proven literal-exit target. Other legacy prefixes (F2/F3 included,
/// which fexc refuses with LOCK) are accepted here: this only proves the exit target from the bytes, never that the form
/// is admitted (the allowlist decides that).
fn lock_neg(insn: &[u8]) -> bool {
    let (o, _) = crate::system::opcode_at(insn);
    let (Some(&op), Some(&modrm)) = (insn.get(o), insn.get(o + 1)) else {
        return false;
    };
    let (mode, reg, rm) = (modrm >> 6, modrm >> 3 & 7, modrm & 7);
    let sib = usize::from(mode != 3 && rm == 4);
    let disp = match mode {
        0 if rm == 5 || (sib == 1 && insn.get(o + 2).is_some_and(|b| b & 7 == 5)) => 4,
        0 => 0,
        1 => 1,
        2 => 4,
        _ => return false,
    };
    insn[..o].contains(&0xf0)
        && matches!(op, 0xf6 | 0xf7)
        && reg == 3
        && o + 2 + sib + disp == insn.len()
}

/// Admits `bytes`, an fexc `--object` compiled at `rip` from `source` (the guest
/// bytes given to fexc), for a vCPU executing `supported` feature bits; `shape` adds the code-shape check; `cpl0`: the
/// request was at CPL 0 (perf chunk 15: its CLI and STI may be translated, [`interrupt_flag`]). Tests only: the host
/// admits through [`admit_mode`], which carries the request's code mode.
#[cfg(test)]
pub(crate) fn admit(
    bytes: &[u8],
    rip: u64,
    source: &[u8],
    supported: u64,
    shape: bool,
    cpl0: bool,
) -> Result<Admitted, String> {
    admit_mode(bytes, rip, source, supported, shape, cpl0, false)
}

/// [`admit`] for the code mode the request was made in: `bits32` for 32-bit code (M2: fexc's `--bitness 32`, FEX's
/// compact register plan with the static map [`SRA32`], targets that wrap at 4 GiB, the ES/CS/SS/DS base loads).
pub(crate) fn admit_mode(
    bytes: &[u8],
    rip: u64,
    source: &[u8],
    supported: u64,
    shape: bool,
    cpl0: bool,
    bits32: bool,
) -> Result<Admitted, String> {
    admit_user(bytes, rip, source, supported, shape, cpl0, bits32, User32 { cpl3: true, limited: [false; 2] })
}

/// M2 checkpoint C: what a 32-bit request's code identity says of its FS and GS operands: the request was at CPL 3, and
/// FS, GS was a limited segment ([`natemu_abi::execution::Cpu::limited_segment`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct User32 {
    pub cpl3: bool,
    pub limited: [bool; 2],
}

/// [`admit_mode`] with the request's [`User32`] (read for 32-bit code only).
#[allow(clippy::too_many_arguments)]
pub(crate) fn admit_user(
    bytes: &[u8],
    rip: u64,
    source: &[u8],
    supported: u64,
    shape: bool,
    cpl0: bool,
    bits32: bool,
    user: User32,
) -> Result<Admitted, String> {
    admit_request(bytes, rip, source, supported, shape, cpl0, cpl0, bits32, user)
}

/// [`admit_user`] with explicit `--tsc` permission (`tsc`, independent of `cpl0` for 64-bit CPL-3 with CR4.TSD = 0).
#[allow(clippy::too_many_arguments)]
pub(crate) fn admit_request(
    bytes: &[u8],
    rip: u64,
    source: &[u8],
    supported: u64,
    shape: bool,
    cpl0: bool,
    tsc: bool,
    bits32: bool,
    user: User32,
) -> Result<Admitted, String> {
    SCRATCH.with(|s| match s.try_borrow_mut() {
        Ok(mut s) => admit_in(&mut s, bytes, rip, source, supported, shape, cpl0, tsc, bits32, user),
        // (Never: admission admits nothing inside itself. A fresh set of buffers would do as well.)
        Err(_) => admit_in(&mut Scratch::default(), bytes, rip, source, supported, shape, cpl0, tsc, bits32, user),
    })
}

/// Buffers admission reuses from one object to the next on its thread (each vCPU thread admits its own requests): their
/// allocation and release were about a quarter of an admission's time (the November 25 profile, an experiment). Each is
/// emptied before it is filled, so nothing of one object is read while admitting another; a refusal may drop some (they
/// are allocated again).
#[derive(Default)]
struct Scratch {
    sites: Vec<Site>,
    maps: Vec<Site>,
    fma: Vec<Site>,
    rest: Vec<Site>,
    pcs: Vec<PcEntry>,
    stops: Vec<object::RegionStop>,
    relocs: Vec<Reloc>,
    literals: Vec<std::ops::Range<usize>>,
    starts: Vec<u32>,
    insn_ends: Vec<(u32, u32)>,
    probe_returns: Vec<u64>,
    targets: Vec<u64>,
    code: structure::Scratch,
}
thread_local! {
    static SCRATCH: std::cell::RefCell<Scratch> = Default::default();
}
impl Scratch {
    /// `parts`' tables, back for the next object.
    fn keep(&mut self, parts: Parts) {
        let Parts {
            header: _,
            region: _,
            span_lo: _,
            fma,
            rest,
            split: _,
            pcs,
            stops,
            relocs,
            literals,
            starts,
            insn_ends,
            targets,
        } = parts;
        (
            self.fma,
            self.rest,
            self.pcs,
            self.stops,
            self.relocs,
            self.literals,
            self.starts,
            self.insn_ends,
            self.targets,
        ) = (fma, rest, pcs, stops, relocs, literals, starts, insn_ends, targets);
    }
}
/// A buffer of `s`, emptied.
fn emptied<T>(v: &mut Vec<T>) -> Vec<T> {
    let mut v = std::mem::take(v);
    v.clear();
    v
}

/// [`admit_user`] with the thread's buffers.
#[allow(clippy::too_many_arguments)]
fn admit_in(
    s: &mut Scratch,
    bytes: &[u8],
    rip: u64,
    source: &[u8],
    supported: u64,
    shape: bool,
    cpl0: bool,
    tsc: bool,
    bits32: bool,
    user: User32,
) -> Result<Admitted, String> {
    let (mut admitted, parts) = admit_records(s, bytes, rip, source, supported, cpl0, tsc, bits32)?;
    let checked = {
        let h = &parts.header;
        let code = &admitted.object[h.code_offset as usize..][..h.code_region_end as usize];
        // (admit_records' own split of the sites: FMA checks apart, then the access sites and the check stubs.)
        let (fma, (accesses, stubs)) = (&parts.fma, parts.rest.split_at(parts.split));
        let c = structure::Code {
            code,
            literals: &parts.literals,
            accesses,
            stubs,
            fma,
            pcs: &parts.pcs,
            stops: &parts.stops,
            starts: &parts.starts,
            insn_ends: &parts.insn_ends,
            relocs: &parts.relocs,
            source,
            rip,
            region: parts.region,
            span_lo: parts.span_lo,
            guest_bytes: h.guest_bytes,
            targets: &parts.targets,
            shape,
            cpl0,
            tsc,
            bits32,
            cpl3: user.cpl3,
            limited: user.limited,
        };
        structure::check(&c, &mut s.code)
    };
    s.keep(parts);
    let (links, dispatch_exit, bulk) = checked.map_err(|e| format!("object refused: {e}"))?;
    if links.len() > MAX_LINK_POINTS {
        return Err(format!(
            "object refused: {} literal exits, at most {MAX_LINK_POINTS}",
            links.len()
        ));
    }
    (admitted.links, admitted.dispatch_exit, admitted.bulk) = (links, dispatch_exit, bulk);
    Ok(admitted)
}

/// Cold-path diagnostic summary for a refused code object: original x86 bytes, object metadata (header, sites, relocs),
/// and the compiled ARM64 instruction words. Never panics on truncated or malformed objects.
#[cold]
#[inline(never)]
pub(crate) fn format_refused(
    reason: &str,
    rip: u64,
    bits32: bool,
    cpl0: bool,
    source: &[u8],
    object: &[u8],
) -> String {
    use std::fmt::Write;
    let mode = if bits32 { "32-bit" } else { "64-bit" };
    let mut out = format!("natemu: admission refused at rip {rip:#x} ({mode}, cpl0={cpl0}): {reason}\n");
    let table_slice = |off: u32, count: u32, elem: usize| -> Option<&[u8]> {
        let len = (count as usize).checked_mul(elem)?;
        let end = (off as usize).checked_add(len)?;
        object.get(off as usize..end)
    };
    let mut x86_len = source.len();
    if object.len() >= size_of::<Header>() {
        let h: Header = record(object, 0);
        let is_region = h.settings & object::SETTING_REGION != 0;
        let x86_start = if is_region { usize::from(h.span_lo).min(source.len()) } else { 0 };
        let x86_slice = if is_region
            && h.guest_bytes > 0
            && x86_start.saturating_add(h.guest_bytes as usize) <= source.len()
        {
            x86_len = h.guest_bytes as usize;
            &source[x86_start..x86_start + x86_len]
        } else {
            if h.guest_bytes > 0 && (h.guest_bytes as usize) <= source.len() {
                x86_len = h.guest_bytes as usize;
            }
            &source[..x86_len]
        };
        let shown_x86 = x86_len.min(256);
        let _ = write!(out, "  x86 ({x86_len} bytes, input {}): ", source.len());
        for (i, b) in x86_slice[..shown_x86].iter().enumerate() {
            let _ = write!(out, "{}{b:02x}", if i == 0 { "" } else { " " });
        }
        if x86_len > shown_x86 {
            let _ = write!(out, " ... (+{} bytes)", x86_len - shown_x86);
        }
        let _ = writeln!(
            out,
            "\n  object ({} bytes): version={} bitness={} guest_rip={:#x} span_lo={:#x} guest_bytes={} insns={} code={:#x}+{:#x} region_end={:#x} spill={} sites={}@{} stops={}@{} relocs={}@{} end_reason={} profile={} settings={:#x}",
            object.len(),
            h.version,
            h.guest_bitness,
            h.guest_rip,
            h.span_lo,
            h.guest_bytes,
            h.guest_insns,
            h.code_offset,
            h.code_size,
            h.code_region_end,
            h.spill_bytes,
            h.sites_count,
            h.sites_offset,
            h.stops_count,
            h.stops_offset,
            h.relocs_count,
            h.relocs_offset,
            h.end_reason,
            h.profile,
            h.settings,
        );
        if let Some(sites) = table_slice(h.sites_offset, h.sites_count, size_of::<Site>()) {
            let n = (h.sites_count as usize).min(32);
            let _ = writeln!(out, "  sites ({}, showing {n}):", h.sites_count);
            for i in 0..n {
                let s: Site = record(sites, i * size_of::<Site>());
                let _ = writeln!(
                    out,
                    "    [{i}] nat={:#x} guest={:#x} insn_nat={:#x} kind={} w={} intent={} rmw={} seg={} base={} idx={} imm={:#x} go2={:#x} loc={}",
                    s.native_offset,
                    s.guest_offset,
                    s.insn_native_offset,
                    s.kind,
                    s.width,
                    s.intent,
                    s.rmw,
                    s.segment,
                    s.base_reg,
                    s.index_reg,
                    s.imm,
                    s.guest_offset2,
                    s.located,
                );
            }
        } else if h.sites_count != 0 {
            let _ = writeln!(out, "  sites: out of bounds ({} @ {:#x})", h.sites_count, h.sites_offset);
        }
        if let Some(relocs) = table_slice(h.relocs_offset, h.relocs_count, size_of::<Reloc>()) {
            let n = (h.relocs_count as usize).min(32);
            let _ = writeln!(out, "  relocs ({}, showing {n}):", h.relocs_count);
            for i in 0..n {
                let r: Reloc = record(relocs, i * size_of::<Reloc>());
                let _ = writeln!(
                    out,
                    "    [{i}] off={:#x} kind={} reg={} size={} val={:#x}",
                    r.offset, r.kind, r.register, r.size, r.value,
                );
            }
        } else if h.relocs_count != 0 {
            let _ = writeln!(out, "  relocs: out of bounds ({} @ {:#x})", h.relocs_count, h.relocs_offset);
        }
        if let Some(code) = table_slice(h.code_offset, h.code_size, 1)
            && h.code_offset.is_multiple_of(4)
            && h.code_size.is_multiple_of(4)
        {
            let words = code.len() / 4;
            let shown = words.min(512);
            let _ = writeln!(out, "  arm64 ({words} words, showing {shown}):");
            for base in (0..shown).step_by(8) {
                let _ = write!(out, "    +{:#06x}:", base * 4);
                for idx in base..(base + 8).min(shown) {
                    let w = u32::from_le_bytes(code[idx * 4..idx * 4 + 4].try_into().unwrap());
                    let _ = write!(out, " {w:08x}");
                }
                out.push('\n');
            }
        } else if h.code_size != 0 {
            let _ = writeln!(out, "  arm64: invalid code slice ({:#x} @ {:#x})", h.code_size, h.code_offset);
        }
    } else {
        let shown_x86 = x86_len.min(256);
        let _ = write!(out, "  x86 ({x86_len} bytes): ");
        for (i, b) in source[..shown_x86].iter().enumerate() {
            let _ = write!(out, "{}{b:02x}", if i == 0 { "" } else { " " });
        }
        if x86_len > shown_x86 {
            let _ = write!(out, " ... (+{} bytes)", x86_len - shown_x86);
        }
        let _ = writeln!(out, "\n  object: truncated ({} bytes < header {})", object.len(), size_of::<Header>());
    }
    out
}

/// Admits every object in `dir` (`NAME.obj`: fexc's `--object`, compiled from `NAME.src` at its header's RIP and in its
/// header's code mode) for a vCPU with every feature, with the code-shape check, as a CPL-0 or a CPL-3 request: a
/// summary with the admission time per block, and one line per refused object. The offline admission check of a set of
/// compiled blocks (the driver's `admit-corpus`; the ignored `corpus` test).
pub fn corpus(dir: &std::path::Path, cpl0: bool) -> (String, Vec<String>) {
    let (mut n, mut words, mut time) = (0u64, 0u64, std::time::Duration::ZERO);
    let mut refused = Vec::new();
    let mut entries: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
    entries.sort();
    for obj in entries.iter().filter(|p| p.extension().is_some_and(|e| e == "obj")) {
        let name = obj.file_name().unwrap().to_string_lossy();
        let (bytes, source) = (std::fs::read(obj).unwrap(), std::fs::read(obj.with_extension("src")).unwrap());
        n += 1;
        if bytes.len() < size_of::<Header>() {
            refused.push(format!("{name}: shorter than a header"));
            continue;
        }
        let h: Header = record(&bytes, 0);
        let t = std::time::Instant::now();
        let r = admit_mode(&bytes, h.guest_rip, &source, u64::MAX, true, cpl0, h.guest_bitness == 32);
        time += t.elapsed();
        words += u64::from(h.code_region_end) / 4;
        if let Err(e) = r {
            refused.push(format!("{name}: {e}"));
        }
    }
    let summary = format!(
        "{n} objects, {} refused; {:.1} us per block, {:.1} ns per code word",
        refused.len(),
        time.as_secs_f64() * 1e6 / n.max(1) as f64,
        time.as_secs_f64() * 1e9 / words.max(1) as f64
    );
    (summary, refused)
}

/// The records of an object [`admit_records`] accepted.
struct Parts {
    header: Header,
    region: bool,
    span_lo: u32,
    /// The FMA check sites, and the other sites (not the x87 maps) split at the first check stub.
    fma: Vec<Site>,
    rest: Vec<Site>,
    split: usize,
    pcs: Vec<PcEntry>,
    stops: Vec<object::RegionStop>,
    relocs: Vec<Reloc>,
    /// Literal slots in the code (offsets from the code start).
    literals: Vec<std::ops::Range<usize>>,
    /// Sorted unique guest instruction starts in `span_lo..span_lo + guest_bytes`.
    starts: Vec<u32>,
    /// For `SETTING_REGION`: sorted `(guest_offset, guest_end)` pairs from independent 64-bit decode.
    insn_ends: Vec<(u32, u32)>,
    /// The block end and the direct target of the branch ending it (when it is one).
    targets: Vec<u64>,
}

/// Perf chunk 15: the translated CLI and STI of a block (`starts`: its instructions' guest offsets, ascending, from fexc's PC
/// table; `end` its guest bytes): each must be the one-byte form in a CPL-0 block (fexc translates no other: at CPL 0
/// neither faults, and a prefix makes it the resident's), and an STI never the block's last instruction, nor right before
/// a REP string or LOCK NEG (whose exits to their own RIP would put a resident boundary inside the shadow), so the
/// boundary its shadow covers is inside the block (a doorbell there arms a stop at a later exit). Perf chunk 25: it may be
/// the first ([`Admitted::sti_first`]). Returns the STIs' RIPs: each one's exit to its own RIP (taken when an event is pending) is a literal-exit
/// target. Containment: IF's flag byte is guest state the resident banks like DF (it decides only which events are taken),
/// and the exit is to a RIP of the block's own bytes. Likewise a translated RDTSC is the two-byte form in a CPL-0 block (no
/// CR4.TSD check is needed there), the only place its counter read may be ([`structure`]). Perf P2: the RIPs of the
/// translated VERWs follow (each exits to its own RIP when the resident must decide); none is the block's first, so the
/// first RIP returned is the block's start only for an STI ([`Admitted::sti_first`]).
fn interrupt_flag(
    source: &[u8],
    starts: &[u32],
    end: u32,
    rip: u64,
    cpl0: bool,
    tsc: bool,
) -> Result<Vec<u64>, String> {
    let mut sti = Vec::new();
    for (k, &g) in starts.iter().enumerate() {
        let next = starts.get(k + 1).copied().unwrap_or(end);
        let insn = &source[g as usize..next as usize];
        let (o, _) = crate::system::opcode_at(insn);
        if insn.get(o..o + 2) == Some(&[0x0f, 0x31]) && (!tsc || insn.len() != 2) {
            return Err(format!(
                "object refused: RDTSC translated at guest offset {g:#x} without --tsc or with a prefix"
            ));
        }
        // Perf chunk 17: likewise a translated SWAPGS is the plain three-byte form in a CPL-0 block (no #GP there; LOCK, its #UD,
        // is a prefix).
        if insn.get(o..o + 3) == Some(&[0x0f, 0x01, 0xf8]) && (!cpl0 || insn.len() != 3) {
            return Err(format!(
                "object refused: SWAPGS translated at guest offset {g:#x} outside a CPL-0 block or with a prefix"
            ));
        }
        // Perf P2: a translated VERW (0f 00 /5) is the form fexc translates, a memory operand and no prefix but a REX, in a
        // CPL-0 block and never its first instruction (its slow path exits to its own RIP, a literal-exit target, where the
        // resident runs it: a block starting there would be this one again).
        if insn.get(o..o + 2) == Some(&[0x0f, 0x00])
            && insn.get(o + 2).is_some_and(|m| m >> 3 & 7 == 5)
        {
            if !cpl0
                || g == 0
                || insn[o + 2] >> 6 == 3
                || !(o == 0 || o == 1 && insn[0] & 0xf0 == 0x40)
            {
                return Err(format!(
                    "object refused: VERW translated at guest offset {g:#x} outside a CPL-0 block, first, or with a prefix"
                ));
            }
            sti.push(rip.wrapping_add(u64::from(g)));
            continue;
        }
        if !matches!(insn.get(o), Some(0xfa | 0xfb)) {
            continue;
        }
        if !cpl0 || insn.len() != 1 {
            return Err(format!(
                "object refused: CLI/STI translated at guest offset {g:#x} outside a CPL-0 block or with a prefix"
            ));
        }
        if insn[0] == 0xfb {
            let after = &source[next as usize..starts.get(k + 2).copied().unwrap_or(end) as usize];
            if next == end || rep_string(after) || lock_neg(after) {
                return Err(format!(
                    "object refused: STI at guest offset {g:#x} last in its block, or before a self-exit"
                ));
            }
            sti.push(rip.wrapping_add(u64::from(g)));
        }
    }
    Ok(sti)
}

/// Stage 2 Variant C region variant of [`interrupt_flag`]: checks each decoded `(g, g_end)` instruction in the region
/// (across arbitrary holes) for RDTSC/SWAPGS/CLI; STI and VERW are cut in Variant C regions and refused here.
fn interrupt_flag_region(
    source: &[u8],
    insn_ends: &[(u32, u32)],
    cpl0: bool,
    tsc: bool,
) -> Result<(), String> {
    for &(g, next) in insn_ends {
        let insn = &source[g as usize..next as usize];
        let (o, _) = crate::system::opcode_at(insn);
        if insn.get(o..o + 2) == Some(&[0x0f, 0x31]) && (!tsc || insn.len() != 2) {
            return Err(format!(
                "object refused: RDTSC translated at guest offset {g:#x} without --tsc or with a prefix"
            ));
        }
        if insn.get(o..o + 3) == Some(&[0x0f, 0x01, 0xf8]) && (!cpl0 || insn.len() != 3) {
            return Err(format!(
                "object refused: SWAPGS translated at guest offset {g:#x} outside a CPL-0 block or with a prefix"
            ));
        }
        if insn.get(o..o + 2) == Some(&[0x0f, 0x00])
            && insn.get(o + 2).is_some_and(|m| m >> 3 & 7 == 5)
        {
            return Err(format!(
                "object refused: VERW translated at guest offset {g:#x} in a region"
            ));
        }
        if matches!(insn.get(o), Some(0xfa | 0xfb)) {
            if insn.get(o) == Some(&0xfb) || !cpl0 || insn.len() != 1 {
                return Err(format!(
                    "object refused: CLI/STI translated at guest offset {g:#x} outside a CPL-0 block, STI in region, or with a prefix"
                ));
            }
        }
    }
    Ok(())
}

/// Whether a translated instruction retries at its own RIP: an STI (an exit taken when an event is pending) or a VERW (when the
/// resident must decide), the two [`interrupt_flag`] returns RIPs for. CLI and SWAPGS never exit.
fn retries_own_rip(insn: &[u8]) -> bool {
    let (o, _) = crate::system::opcode_at(insn);
    insn == [0xfb] || insn.get(o..o + 2) == Some(&[0x0f, 0x00]) && insn.get(o + 2).is_some_and(|m| m >> 3 & 7 == 5)
}

/// The guest offset of the first PC-table entry past guest offset `g`, or `end` (the block's guest bytes) if none is: the
/// end of the instruction at `g`. `pcs` is a PC table admission accepted, its guest offsets ascending (equal ones next to each
/// other), so this is a binary search where it was the least of a scan.
pub(super) fn next_boundary(pcs: &[PcEntry], g: u32, end: u32) -> u32 {
    pcs.get(pcs.partition_point(|p| p.guest_offset <= g)).map_or(end, |p| p.guest_offset)
}

/// The accepted PC table `pcs` holds the entry `(native, guest)`: `pcs` is monotonic in `native_offset` (not necessarily
/// `guest_offset` in a `SETTING_REGION` object), so search by `native_offset` and scan the matching native-offset run.
pub(super) fn pc_entry(pcs: &[PcEntry], native: u32, guest: u32) -> bool {
    let i = pcs.partition_point(|p| p.native_offset < native);
    pcs[i..]
        .iter()
        .take_while(|p| p.native_offset == native)
        .any(|p| p.guest_offset == guest)
}

/// Everything but the code: header, tables, site records, relocations.
#[allow(clippy::too_many_arguments)]
fn admit_records(
    s: &mut Scratch,
    bytes: &[u8],
    rip: u64,
    source: &[u8],
    supported: u64,
    cpl0: bool,
    tsc: bool,
    bits32: bool,
) -> Result<(Admitted, Parts), String> {
    let fail = |what: &str| Err(format!("object refused: {what}"));
    if bytes.len() < size_of::<Header>() || bytes.len() > STAGING_BYTES {
        return fail("size");
    }
    let h: Header = record(bytes, 0);
    if h.magic != object::MAGIC
        || h.version != if h.guest_bitness == 32 { object::COMPAT_VERSION } else { object::VERSION }
        || h.header_size as usize != size_of::<Header>()
        || h.total_size as usize != bytes.len()
    {
        return fail("magic, version or size");
    }
    let is_region = h.settings & object::SETTING_REGION != 0;
    let valid_settings = if is_region {
        !bits32 && h.settings == (object::SETTING_DENSE_PC | object::SETTING_REGION)
    } else {
        h.settings == object::SETTING_DENSE_PC
    };
    if h.guest_bitness != if bits32 { 32 } else { 64 }
        || h.profile != object::PROFILE_SLICE1
        || !valid_settings
    {
        return fail("profile or settings");
    }
    if h.guest_rip != rip {
        return fail("compiled for another RIP");
    }
    if h.feature_count as usize != FEATURES.len()
        || h.feature_bits & !supported != 0
        || h.feature_bits & FLAGM == 0
    {
        return fail("feature profile not supported by the vCPU");
    }
    let code = h.code_offset as usize;
    let code_end = code
        .checked_add(h.code_size as usize)
        .filter(|&end| end <= bytes.len());
    let region = h.code_region_end;
    let (guest_base, span_lo, span_hi, entry_off) = if is_region {
        let entry = (rip & 4095) as u32;
        let lo = u32::from(h.span_lo);
        let Some(hi) = lo.checked_add(h.guest_bytes) else {
            return fail("code layout");
        };
        if !structure::canonical(rip)
            || h.guest_bytes == 0
            || lo > entry
            || entry >= hi
            || hi > 4096
            || source.len() > 4096
            || (hi as usize) > source.len()
            || h.stops_count == 0
            || h.stops_count > u32::from(u16::MAX)
        {
            return fail("code layout");
        }
        (rip & !0xfff, lo, hi, entry)
    } else {
        if h.guest_bytes == 0 || h.guest_bytes as usize > source.len() {
            return fail("code layout");
        }
        (rip, 0, h.guest_bytes, 0)
    };
    if code < size_of::<Header>()
        || code % 16 != 0
        || code_end.is_none()
        || h.code_size as usize > MAX_BLOCK_BYTES
        || h.code_size % 4 != 0
        || region > h.code_size
        || region % 4 != 0
        || h.body_offset < ENTRY_OFFSET
        || h.body_offset > region
        || h.end_marker_offset != object::NONE32
        // ponytail: no spill area (fexc never spilled on the slice-1 corpora or the boots); admitting one needs the sp
        // prologue/epilogue and spill-slot accesses verified on every path. The host retries such a block with fewer
        // instructions first and stops `spill_area` at one ([`retry`]), so this refusal is reached only through a tamper.
        || h.spill_bytes != 0
        || h.pre_nzcv_register != u32::from(PRE_NZCV_REG)
    {
        return fail("code layout");
    }
    let code_end = code_end.unwrap();
    // (Word 0 is FEX's tail offset; the resident (pool copies too) takes it as the placed length, so it must be the
    // validated `code_region_end`.)
    if region < 4 || bytes[code..code + 4] != region.to_le_bytes() {
        return fail("code layout: head word is not the code region end");
    }
    if h.sra_gpr.get(..h.sra_count as usize) != Some(if bits32 { &SRA32[..] } else { &SRA[..] }) {
        return fail("static register map");
    }
    let (mut sites, mut pcs, mut stops, mut relocs) = (
        emptied(&mut s.sites),
        emptied(&mut s.pcs),
        emptied(&mut s.stops),
        emptied(&mut s.relocs),
    );
    table(&mut sites, bytes, h.sites_offset, h.sites_count, code_end, bytes.len())?;
    // The PC entries: FEX's RIP-reconstruction stream in the code's tail (object version 6: no table of its own;
    // words 72..80 hold RegionStop table for SETTING_REGION, 0 for single-block objects).
    if is_region {
        table(&mut stops, bytes, h.stops_offset, h.stops_count, code_end, bytes.len())?;
        if stops.is_empty()
            || !stops.windows(2).all(|w| w[0].native_offset < w[1].native_offset)
            || stops.iter().any(|st| {
                st.native_offset % 4 != 0
                    || st.native_offset <= ENTRY_OFFSET
                    || st.native_offset >= region
                    || st.guest_offset < span_lo
                    || st.guest_offset >= span_hi
            })
        {
            return fail("region stops");
        }
    } else if h.stops_offset != 0 || h.stops_count != 0 || h.span_lo != 0 {
        return fail("PC table");
    }
    if let Err(e) = object::pc_entries(&bytes[code..code_end], region, |p| pcs.push(p)) {
        return fail(&format!("PC entries: {e}"));
    }
    table(
        &mut relocs,
        bytes,
        h.relocs_offset,
        h.relocs_count,
        code_end,
        bytes.len(),
    )?;
    if is_region {
        // Region PC table (B8): monotonic in `native_offset` ONLY (internal jumps and `lo < entry` make `guest_offset`
        // non-monotonic in native order). First entry is `entry_off`; every entry lies in `[span_lo, span_hi]`.
        if pcs.is_empty()
            || pcs.first().map(|p| p.guest_offset) != Some(entry_off)
            || pcs.windows(2).any(|w| w[0].native_offset > w[1].native_offset)
            || pcs.iter().any(|p| {
                p.native_offset < ENTRY_OFFSET
                    || p.native_offset >= region
                    || p.native_offset % 4 != 0
                    || p.guest_offset < span_lo
                    || p.guest_offset > span_hi
            })
        {
            return fail("PC table");
        }
        if stops.iter().any(|st| !pc_entry(&pcs, st.native_offset, st.guest_offset)) {
            return fail("region stop not at a PC entry");
        }
    } else {
        // Dense, in emission order: the block entry, every guest instruction, and the
        // block end when code follows the last instruction (guest offset = guest bytes). (Each in the code region: the stream is
        // FEX's, but nothing in it is trusted.)
        // (Perf chunk 25: the first entry is the block's start, guest offset 0, so an STI there is always seen and marked.)
        if pcs.len() <= h.guest_insns as usize
            || pcs.first().map(|p| p.guest_offset) != Some(0)
            || pcs.windows(2).any(|w| {
                w[0].native_offset > w[1].native_offset || w[0].guest_offset > w[1].guest_offset
            })
            || pcs.iter().any(|p| {
                p.native_offset < ENTRY_OFFSET
                    || p.native_offset >= region
                    || p.guest_offset > h.guest_bytes
            })
        {
            return fail("PC table");
        }
    }
    let mut starts = emptied(&mut s.starts);
    starts.extend(
        pcs.iter()
            .map(|p| p.guest_offset)
            .filter(|&g| g >= span_lo && g < span_hi),
    );
    if is_region {
        starts.sort_unstable();
    }
    starts.dedup();
    let mut insn_ends = emptied(&mut s.insn_ends);
    if is_region {
        use iced_x86::{Decoder, DecoderOptions};
        if starts.is_empty() || starts.binary_search(&entry_off).is_err() {
            return fail("PC table");
        }
        let mut prev_end = span_lo;
        for &g in &starts {
            if g < prev_end {
                return fail("region overlapping guest instructions");
            }
            let mut dec = Decoder::with_ip(
                64,
                &source[g as usize..span_hi as usize],
                guest_base.wrapping_add(u64::from(g)),
                DecoderOptions::NONE,
            );
            let insn = dec.decode();
            let len = insn.len() as u32;
            if insn.is_invalid() || len == 0 || g.checked_add(len).is_none_or(|e| e > span_hi) {
                return fail(&format!("region invalid guest instruction at {g:#x}"));
            }
            let g_end = g + len;
            insn_ends.push((g, g_end));
            prev_end = g_end;
        }
    }
    let insn_end_of = |g: u32| -> u32 {
        if is_region {
            insn_ends
                .binary_search_by_key(&g, |&(s, _)| s)
                .map_or(span_hi, |i| insn_ends[i].1)
        } else {
            next_boundary(&pcs, g, h.guest_bytes).min(h.guest_bytes)
        }
    };
    if !sites.windows(2).all(|w| w[0].native_offset < w[1].native_offset) {
        return fail("access sites not sorted");
    }
    // The FMA NaN checks (AFP accurate plan chunk 4) are in the body, between the access sites: apart; then the access sites, then the
    // check stubs placed after the body.
    // M2 task 4: the x87 maps are no access and no stub: apart, each a well-formed record at an instruction's start (a PC-table
    // entry of its guest offset). A wrong map could only give the guest a wrong x87 state of its own.
    let (mut maps, mut fma, mut rest) = (emptied(&mut s.maps), emptied(&mut s.fma), emptied(&mut s.rest));
    for x in &sites {
        match x.kind {
            object::kind::X87MAP | object::kind::AVXHIGHMAP => maps.push(*x),
            object::kind::FMA => fma.push(*x),
            _ => rest.push(*x),
        }
    }
    s.sites = sites;
    for s in &maps {
        let ok = if s.kind == object::kind::AVXHIGHMAP {
            object::avx_high_map(s).is_some()
        } else {
            object::x87_map(s).is_some()
        };
        if !ok
            || s.guest_offset < span_lo
            || s.guest_offset >= span_hi
            || !pc_entry(&pcs, s.insn_native_offset, s.guest_offset)
        {
            let kind_name = if s.kind == object::kind::AVXHIGHMAP { "avx_high" } else { "x87" };
            return fail(&format!("{kind_name} map at native offset {:#x}", s.native_offset));
        }
    }
    s.maps = maps;
    for s in &fma {
        if !site_fields_valid(s, &h, region, span_lo, span_hi) || !fma_site_ok(s) {
            return fail(&format!("FMA check site at native offset {:#x}", s.native_offset));
        }
    }
    let split = rest.iter().position(is_stub).unwrap_or(rest.len());
    let (accesses, stubs) = rest.split_at(split);
    for s in accesses {
        let boundary_ok = |len: u8| {
            let end = s.guest_offset + u32::from(len);
            end == insn_end_of(s.guest_offset)
        };
        let completion_ok = if s.guest_offset2 == object::NONE32 {
            true
        } else if (s.guest_offset2 == object::X87_INT64
            && (s.kind, s.width, s.data_class) == (object::kind::STORE, 8, object::CLASS_GPR))
            || (s.guest_offset2 == object::GATHER_ELEMENT
                && s.kind == object::kind::LOAD
                && matches!(s.width, 4 | 8)
                && s.data_class == object::CLASS_FPR)
            || (s.guest_offset2 == object::MASKMOV_ELEMENT
                && matches!(s.kind, object::kind::LOAD | object::kind::STORE)
                && matches!(s.width, 4 | 8)
                && s.data_class == object::CLASS_FPR)
        {
            true
        } else if let Some(c) = object::completion(s) {
            boundary_ok(c.length)
        } else if let Some(sc) = object::string_completion(s) {
            let mode_ok = if bits32 {
                !sc.addr32
                    && sc.width <= 4
                    && !matches!(usize::from(sc.src_seg), SREG_FS | SREG_GS)
                    && !matches!(s.kind, object::kind::LOAD_PAIR | object::kind::STORE_PAIR)
            } else {
                matches!(usize::from(sc.src_seg), SREG_DS | SREG_FS | SREG_GS)
            };
            mode_ok && boundary_ok(sc.length)
        } else {
            false
        };
        if !site_fields_valid(s, &h, region, span_lo, span_hi)
            // M3: a load or store site (or string site) may carry its instruction's completion record: its length must end
            // at the next instruction boundary of the PC table, or at the block's end.
            || !completion_ok
            || !matches!(
                s.kind,
                object::kind::LOAD | object::kind::STORE | object::kind::PUSH | object::kind::POP | object::kind::SWAP | object::kind::ATOMIC
                    | object::kind::LOAD_PAIR | object::kind::STORE_PAIR
            )
            || !(matches!(s.width, 1 | 2 | 4 | 8)
                || (matches!(s.kind, object::kind::ATOMIC | object::kind::LOAD | object::kind::STORE | object::kind::LOAD_PAIR | object::kind::STORE_PAIR) && s.width == 16)
                || (matches!(s.kind, object::kind::LOAD_PAIR | object::kind::STORE_PAIR) && s.width == 32))
            // I5a: an X-register pair is MOVAPS/MOVAPD/MOVDQA m128's one 16-byte access, two general registers; I8: a Q-register
            // pair is a VEX.256 operand's one 32-byte access.
            || (matches!(s.kind, object::kind::LOAD_PAIR | object::kind::STORE_PAIR)
                && !matches!((s.width, s.data_class), (16, object::CLASS_GPR) | (32, object::CLASS_FPR)))
            // Vector registers (I5a): only plain loads and stores and (I8) 32-byte pairs transfer them; a 16-byte plain access
            // is a vector one.
            || (s.data_class == object::CLASS_FPR && !matches!(s.kind, object::kind::LOAD | object::kind::STORE | object::kind::LOAD_PAIR | object::kind::STORE_PAIR))
            || (s.width == 16 && matches!(s.kind, object::kind::LOAD | object::kind::STORE) && s.data_class != object::CLASS_FPR)
            || s.intent != intent(s)
        {
            return fail(&format!(
                "access site at native offset {:#x}",
                s.native_offset
            ));
        }
    }
    let word = |at: u32| {
        u32::from_le_bytes(
            bytes[code + at as usize..code + at as usize + 4]
                .try_into()
                .unwrap(),
        )
    };
    let mut probe_returns = emptied(&mut s.probe_returns);
    for st in stubs {
        let access = accesses
            .binary_search_by_key(&st.guest_offset2, |a| a.native_offset)
            .ok()
            .map(|i| &accesses[i]);
        // I5c: an x87 stub's width is its instruction's length (the resident resumes after it): to the next PC-table entry.
        let length = if is_region {
            insn_end_of(st.guest_offset).saturating_sub(st.guest_offset)
        } else {
            next_boundary(&pcs, st.guest_offset, h.guest_bytes) - st.guest_offset
        };
        // A split stub is its `brk`, or two words that go to the shared probe of its store and say where to come back
        // (`natemu_abi::execution::probe`; the resident takes a fault at a probe, and its `brk`, as the stub's `brk`):
        // `adr x0, R` with R a word at or before the access, then the placeholder `b .` at a `probe_branch` relocation whose
        // value is the probe of exactly this store (bitness, the site's address register and width; no index or offset:
        // the probe writes [xA]).
        let probe_back = || -> Option<u64> {
            use natemu_abi::execution::probe;
            let at = st.native_offset;
            let back = probe::adr_x0_target(word(at), u64::from(at))?;
            let index = probe::index(bits32, st.base_reg, u32::from(st.width))?;
            (st.kind == object::kind::SPLIT
                && (st.imm, st.index_reg) == (0, object::NO_REG)
                && at + 8 <= region
                && back % 4 == 0
                && back >= u64::from(ENTRY_OFFSET)
                && access.is_some_and(|a| back <= u64::from(a.native_offset))
                && word(at + 4) == natemu_abi::execution::DISPATCH_PLACEHOLDER
                && relocs.iter().any(|r| {
                    r.kind == object::RELOC_PROBE_BRANCH
                        && r.offset == at + 4
                        && r.value == u64::from(index)
                }))
            .then_some(back)
        };
        let mut back_opt = None;
        let word_ok = if !is_stub(st) || !site_fields_valid(st, &h, region, span_lo, span_hi) {
            false
        } else if word(st.native_offset) == stub_word(st.kind) {
            true
        } else if let Some(back) = probe_back() {
            back_opt = Some(back);
            true
        } else {
            false
        };
        if !word_ok
            || !stub_matches(st, access)
            || (st.kind == object::kind::X87 && u32::from(st.width) != length)
            || (st.kind == object::kind::LDMXCSR
                && (u32::from(st.width) != length
                    || (st.imm as u32) < ENTRY_OFFSET
                    || (st.imm as u32) >= region))
        {
            return fail(&format!(
                "check stub at native offset {:#x}",
                st.native_offset
            ));
        }
        if let Some(back) = back_opt {
            probe_returns.push(back);
        }
    }
    if is_region && probe_returns.len() > 1 {
        probe_returns.sort_unstable();
        if probe_returns.windows(2).any(|w| w[0] == w[1]) {
            s.probe_returns = probe_returns;
            return fail("duplicate split probe return offset");
        }
    }
    s.probe_returns = probe_returns;
    let mut targets = emptied(&mut s.targets);
    let (end, last, target) = if is_region {
        let last = starts.last().copied().unwrap_or(entry_off) as usize;
        for &(g, g_end) in &insn_ends {
            let insn = &source[g as usize..g_end as usize];
            let end_rip = guest_base.wrapping_add(u64::from(g_end));
            let (o, _) = crate::system::opcode_at(insn);
            let is_call = matches!(insn.get(o), Some(0xe8));
            if let Some(t) = branch_target(insn, end_rip) {
                if structure::canonical(t) {
                    targets.push(t);
                }
                if !is_call {
                    structure::push_trivial_chain_targets(source, guest_base, t, &mut targets);
                }
            }
            if !is_call {
                if structure::canonical(end_rip) || g_end == 4096 {
                    targets.push(end_rip);
                }
                structure::push_trivial_chain_targets(source, guest_base, end_rip, &mut targets);
            }
        }
        targets.sort_unstable();
        targets.dedup();
        (guest_base.wrapping_add(u64::from(span_hi)), last, None)
    } else {
        let end = wrap(rip.wrapping_add(h.guest_bytes as u64), bits32);
        let last = pcs
            .iter()
            .map(|p| p.guest_offset)
            .filter(|&g| g < h.guest_bytes)
            .max()
            .unwrap_or(0) as usize;
        let target = (h.end_reason == object::end_reason::BLOCK_ENDING_INSTRUCTION)
            .then(|| branch_target(&source[last..h.guest_bytes as usize], end))
            .flatten()
            .map(|t| wrap(t, bits32));
        (end, last, target)
    };
    // Literal values: the block's own RIP (FEX's tail), its end, or the direct target
    // of a branch that ends it (or any proven region target in `SETTING_REGION`).
    let plausible = |v: u64| {
        if is_region {
            (v == rip || targets.binary_search(&v).is_ok())
                && (structure::canonical(v) || v == end)
        } else {
            (v == rip || v == end || Some(v) == target) && (structure::canonical(v) || v == end)
        }
    };
    let mut out = bytes.to_vec();
    let mut literals = emptied(&mut s.literals);
    for r in &relocs {
        let at = r.offset as usize;
        match r.kind {
            object::RELOC_GUEST_RIP_LITERAL
                if r.size == 8
                    && at % 4 == 0
                    && at + 8 <= h.code_size as usize
                    && out[code + at..code + at + 8] == [0; 8]
                    && plausible(r.value) =>
            {
                out[code + at..code + at + 8].copy_from_slice(&r.value.to_le_bytes());
                literals.push(at..at + 8);
            }
            // Materialised in the code by fexc for the requested RIP (structure checks the value), and the computed
            // exit's branch (structure checks the word).
            object::RELOC_GUEST_RIP_MOVE
                if r.size == 0 && at % 4 == 0 && at < region as usize && r.register < 31 => {}
            object::RELOC_DISPATCH_BRANCH if r.size == 0 && at % 4 == 0 && at < region as usize => {
            }
            // A probing split stub's branch to its shared probe (its stub checks the word and the value).
            object::RELOC_PROBE_BRANCH
                if r.size == 0
                    && at % 4 == 0
                    && at < region as usize
                    && u32::try_from(r.value).is_ok_and(|i| natemu_abi::execution::probe::decode(i).is_some()) => {}
            _ => return fail(&format!("relocation at {at:#x}")),
        }
    }
    let (rep_self, sti_first) = if is_region {
        interrupt_flag_region(source, &insn_ends, cpl0, tsc)?;
        (None, false)
    } else {
        let tail = &source[last..h.guest_bytes as usize];
        let own = (rep_string(tail) || lock_neg(tail)).then_some(rip.wrapping_add(last as u64));
        let rep_self = own.filter(|_| rep_string(tail));
        let sti = interrupt_flag(source, &starts, h.guest_bytes, rip, cpl0, tsc)?;
        let sti_first = sti.first() == Some(&rip);
        // Extended blocks (fexc --ext-conds): the direct target of a branch inside the block (a conditional branch
        // whose fall-through the unit goes on with) is proven like the last instruction's. A plain block has none.
        let inner = starts.iter().enumerate().filter_map(|(i, &g)| {
            // (the last instruction too: a unit whose last branch's fall-through is a cut ends `system_instruction`)
            let next = starts.get(i + 1).copied().unwrap_or(h.guest_bytes);
            branch_target(&source[g as usize..next as usize], rip.wrapping_add(u64::from(next)))
                .map(|t| wrap(t, bits32))
        });
        targets.extend([Some(end), target, own].into_iter().flatten().chain(sti).chain(inner));
        (rep_self, sti_first)
    };
    let admitted = Admitted {
        object: out,
        guest_bytes: h.guest_bytes,
        guest_insns: h.guest_insns,
        end_reason: h.end_reason,
        links: Vec::new(),
        dispatch_exit: None,
        rep_self,
        sti_first,
        bulk: false,
        last: last as u32,
    };
    Ok((
        admitted,
        Parts {
            header: h,
            region: is_region,
            span_lo,
            fma,
            rest,
            split,
            pcs,
            stops,
            relocs,
            literals,
            starts,
            insn_ends,
            targets,
        },
    ))
}

/// The intent a site's kind implies: stores write; a load writes only as the
/// first half of a read-modify-write (its page must be writable for the store).
fn intent(s: &Site) -> u8 {
    use object::kind::*;
    match (s.kind, s.rmw) {
        (STORE | PUSH | ATOMIC, object::RMW_NONE | object::RMW_STORE)
        | (SWAP, object::RMW_NONE) => object::INTENT_WRITE,
        (LOAD, object::RMW_LOAD) => object::INTENT_WRITE,
        (LOAD | POP | LOAD_PAIR, object::RMW_NONE) => object::INTENT_READ,
        (STORE_PAIR, object::RMW_NONE) => object::INTENT_WRITE,
        _ => u8::MAX,
    }
}

/// Fields every site (access or stub) must satisfy.
fn site_fields_valid(s: &Site, h: &Header, region: u32, span_lo: u32, span_hi: u32) -> bool {
    let register = |r: u8| r < 31 && r != 28;
    s.native_offset % 4 == 0
        && s.native_offset >= h.body_offset
        && s.native_offset < region
        && s.insn_native_offset <= s.native_offset
        && s.guest_offset >= span_lo
        && s.guest_offset < span_hi
        && (s.segment <= object::SEG_SS || h.guest_bitness == 32 && matches!(s.segment, object::SEG_FS | object::SEG_GS))
        && (register(s.base_reg)
            || s.base_reg == 31
            || ((addressless(s) || s.kind == object::kind::FMA) && s.base_reg == object::NO_REG))
        && (register(s.index_reg) || s.index_reg == object::NO_REG)
        && s.extend <= object::EXT_SXTX
        && s.shift <= 4
        && s.writeback <= object::WB_POST
        && s.data_class <= object::CLASS_FPR
        && s.nzcv <= object::NZCV_SAVED
        && s.completed_effects == object::EFFECTS_NONE
        && s.located == 1
}

/// AFP accurate plan chunk 4: the record of an FMA NaN check: the descriptor of an FMA (element size and scalar bits only) whose three
/// operand registers are no temporary (v0, v1), no address, no stub, nothing else. The word at the site is `structure`'s.
fn fma_site_ok(s: &Site) -> bool {
    use natemu_abi::tiny;
    let Some(d) = tiny::Desc::decode(s.width, s.imm) else {
        return false;
    };
    d.meta & 7 == tiny::FMA
        && d.meta & !(7 | tiny::ELEM8 | tiny::SCALAR) == 0
        && d.regs[..3].iter().all(|&r| r >= 2)
        && d.regs[3..] == [0; 3]
        && s.guest_offset2 == object::NONE32
        && (s.base_reg, s.index_reg, s.writeback) == (object::NO_REG, object::NO_REG, object::WB_NONE)
        && (s.intent, s.rmw, s.segment) == (object::INTENT_READ, object::RMW_NONE, object::SEG_DS)
        && s.data_class == object::CLASS_GPR
}

fn is_stub(s: &Site) -> bool {
    matches!(
        s.kind,
        object::kind::GUARD
            | object::kind::SPLIT
            | object::kind::DIVIDE
            | object::kind::ALIGN
            | object::kind::SEGMENT
            | object::kind::STACK
            | object::kind::LDMXCSR
    ) || addressless(s)
}
/// A stub with no access and no address: divide (#DE), (I5c) the floating-point exception checks and the denormal-result check.
fn addressless(s: &Site) -> bool {
    matches!(
        s.kind,
        object::kind::DIVIDE
            | object::kind::SIMD
            | object::kind::X87
            | object::kind::PENDING
            | object::kind::DENORM
            | object::kind::FLDCW
            | object::kind::X87TAG
            | object::kind::X87GUESS
            | object::kind::CR8
            | object::kind::MASKMOV
    )
}
/// `brk #1` (branch target), `brk #2` (split), `brk #3` (divide), `brk #4` (alignment, I5a), and (I5c) `brk #5` (SIMD
/// exception), `brk #7` (x87 exception), `brk #8` (pending x87 exception), `brk #9` (a denormal result the resident's FP trap handler
/// left: the in-block DE screen skip's check); `brk #6` is the resident's stop word.
pub(crate) fn stub_word(kind: u8) -> u32 {
    let imm = match kind {
        object::kind::GUARD => 1,
        object::kind::SPLIT => 2,
        object::kind::ALIGN => 4,
        object::kind::SEGMENT => 14,
        object::kind::SIMD => 5,
        object::kind::X87 => 7,
        object::kind::PENDING => 8,
        object::kind::DENORM => 9,
        object::kind::STACK => 10,
        object::kind::FLDCW => 11,
        object::kind::X87TAG => 12,
        object::kind::X87GUESS => 13,
        object::kind::LDMXCSR => 15,
        object::kind::CR8 => 16,
        object::kind::MASKMOV => 17,
        _ => 3,
    };
    0xd420_0000 | imm << 5
}
/// A stub's record against the access site it covers (`None`: no site at `guest_offset2`). A split stub covers a store
/// wider than one byte whose data register survives the check (x0/x1 are the check's scratch); at it the guest state is
/// that of its access, so instruction, flags location, width, intent and data registers are the access's, and its
/// address is `base_reg + imm` without index or writeback (the resident completes the store from it). An alignment stub
/// (I5a) is the same record for the first (vector) access of an SSE instruction whose operand must be 16-byte aligned. A guard stub is a
/// branch-target check with no access: the target is in `base_reg` (there is no address guard since E3). The address
/// register at a stub is neither x0 (the check's scratch, overwritten by it) nor sp (the checks cannot name it). A
/// divide stub (#DE) and the floating-point exception stubs (I5c) have no access and no address; an x87 one's width is its
/// instruction's length (the resident resumes after it).
fn stub_matches(s: &Site, access: Option<&Site>) -> bool {
    use object::kind::*;
    if s.kind == SEGMENT {
        // M2 checkpoint C: an operand check (the structure check proves its words, width, intent and place).
        return matches!(s.segment, object::SEG_FS | object::SEG_GS) && (1..=64).contains(&s.width) && s.intent <= 1
            && s.base_reg < 31 && s.index_reg == object::NO_REG && s.writeback == object::WB_NONE && s.rmw == object::RMW_NONE
            && s.imm > 0 && access.is_none();
    }
    if s.kind == LDMXCSR {
        // Inline (V)LDMXCSR: base_reg holds the loaded MXCSR value, width is the guest instruction length,
        // and imm is the continuation native offset right after the inline commit words.
        return access.is_none()
            && s.guest_offset2 == object::NONE32
            && (1..31).contains(&s.base_reg)
            && s.base_reg != 28
            && (s.index_reg, s.writeback) == (object::NO_REG, object::WB_NONE)
            && (1..=15).contains(&s.width)
            && s.imm > 0
            && (s.imm as u32) % 4 == 0
            && (s.intent, s.rmw, s.segment)
                == (object::INTENT_READ, object::RMW_NONE, object::SEG_DS);
    }
    if addressless(s) {
        // AFP fallback, decision C: a SIMD stub may describe its instruction's operands (width = meta, imm = registers,
        // guest_offset2 = the offset after the check's cbnz, which `fp_checks` verifies against the code).
        let described = s.kind == SIMD && s.width != 0;
        let width = if s.kind == X87 {
            (1..=15).contains(&s.width)
        } else {
            s.width == 0 || described && natemu_abi::tiny::Desc::decode(s.width, s.imm).is_some()
        };
        return access.is_none()
            && (s.guest_offset2 == object::NONE32) != described
            && (s.base_reg, s.index_reg, s.writeback) == (object::NO_REG, object::NO_REG, object::WB_NONE)
            && (s.imm == 0 || described)
            && width
            && (s.intent, s.rmw, s.segment)
                == (object::INTENT_READ, object::RMW_NONE, object::SEG_DS);
    }
    let address_only = s.index_reg == object::NO_REG
        && s.writeback == object::WB_NONE
        && !matches!(s.base_reg, 0 | 31);
    match access {
        None => {
            s.kind == GUARD
                && s.guest_offset2 == object::NONE32
                && address_only
                && s.imm == 0
                && (s.width, s.intent, s.rmw, s.segment)
                    == (0, object::INTENT_READ, object::RMW_NONE, object::SEG_DS)
        }
        Some(a) => {
            let same = (
                s.guest_offset,
                s.insn_native_offset,
                s.width,
                s.intent,
                s.rmw,
                s.segment,
            ) == (
                a.guest_offset,
                a.insn_native_offset,
                a.width,
                a.intent,
                a.rmw,
                a.segment,
            ) && (s.data_reg, s.data_class, s.nzcv, s.cf_inverted)
                == (a.data_reg, a.data_class, a.nzcv, a.cf_inverted);
            // x0/x1 are the checks' scratch: a general data register must survive them (vector registers do).
            let data_ok = a.data_class == object::CLASS_FPR
                || (a.data_reg[0] > 1 && (a.kind != STORE_PAIR || a.data_reg[1] > 1));
            let split_ok = s.kind == SPLIT
                && matches!(a.kind, STORE | PUSH | STORE_PAIR)
                && a.width > 1
                && data_ok;
            // An alignment stub (I5a) covers the first access of a legacy SSE instruction: a plain vector load or store, or
            // MOVAPS/MOVAPD/MOVDQA's X-register pair.
            let align_ok = s.kind == ALIGN
                && ((matches!(a.kind, LOAD | STORE) && a.data_class == object::CLASS_FPR)
                    || matches!(a.kind, LOAD_PAIR | STORE_PAIR));
            // Stack/range check runs (fexc --push-run): `imm == 0` is an RSP alignment stub covering a 2/4/8-byte
            // store or push; `2 <= imm <= 128` is a straight-line same-page range stub (with EL0 cold alignment filter)
            // covering a naturally-aligned 2/4/8-byte store on a non-RSP base register.
            let stack_ok = s.kind == STACK
                && matches!(a.kind, PUSH | STORE)
                && matches!(a.width, 2 | 4 | 8)
                && (s.imm == 0 || (a.kind == STORE && s.base_reg != 8 && (2..=128).contains(&s.imm)));
            address_only && same && (split_ok || align_ok || stack_ok)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The record checks only: the synthetic object's code is no real block (`structure` tests use fexc output).
    fn admit(bytes: &[u8], rip: u64, source: &[u8], supported: u64) -> Result<Admitted, String> {
        admit_records(&mut Scratch::default(), bytes, rip, source, supported, false, false, false).map(|(a, _)| a)
    }

    const RIP: u64 = 0x10_0000;
    /// `str x0,[x28]`, `ldr x0,[x20]`, `str x0,[x28,#24]`, `ldr x1,[x28,#2920]`, `br x1`, literal.
    fn object() -> Vec<u8> {
        object_with(&[load_site(8)])
    }
    fn load_site(native_offset: u32) -> Site {
        Site {
            native_offset,
            guest_offset: 0,
            guest_offset2: object::NONE32,
            insn_native_offset: 8,
            imm: 0,
            kind: object::kind::LOAD,
            width: 8,
            intent: object::INTENT_READ,
            rmw: object::RMW_NONE,
            segment: object::SEG_DS,
            base_reg: 20,
            index_reg: object::NO_REG,
            extend: object::EXT_NONE,
            shift: 0,
            writeback: object::WB_NONE,
            writeback_delta: 0,
            data_reg: [0, 31],
            data_class: object::CLASS_GPR,
            nzcv: object::NZCV_PSTATE,
            cf_inverted: 1,
            flags_written_before: 0,
            ordering: object::ORD_PLAIN,
            completed_effects: object::EFFECTS_NONE,
            located: 1,
        }
    }
    fn object_with(sites: &[Site]) -> Vec<u8> {
        let words: [u32; 8] = [
            24, 0xf9000380, 0xf9400280, 0xf9000f80, 0xf945b781, 0xd61f0020, 0, 0,
        ];
        let mut code: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        // FEX's tail at the region's end (24; its first 8 bytes are the literal slot here): 40 bytes, then the RIP stream,
        // two entries (native 4, guest 0) and (8, 0), each a 16-bit vl64pair (native +4, guest +0).
        code.resize(24 + object::TAIL_BYTES, 0);
        code[24 + object::TAIL_ENTRY_COUNT] = 2;
        code[24 + object::TAIL_ENTRY_OFFSET] = object::TAIL_BYTES as u8;
        code.extend([0x80, 1, 0x80, 1]);
        code.resize(code.len().next_multiple_of(16), 0);
        let reloc = Reloc {
            offset: 24,
            kind: object::RELOC_GUEST_RIP_LITERAL,
            register: 0,
            size: 8,
            reserved: 0,
            value: RIP + 3,
        };
        let sites_offset = 128 + code.len();
        let tables = sites_offset + 40 * sites.len();
        let h = Header {
            magic: object::MAGIC,
            version: object::VERSION,
            header_size: 128,
            total_size: (tables + 16) as u32,
            guest_bitness: 64,
            guest_rip: RIP,
            guest_bytes: 3,
            guest_insns: 1,
            code_offset: 128,
            code_size: code.len() as u32,
            body_offset: 8,
            end_marker_offset: object::NONE32,
            code_region_end: 24,
            spill_bytes: 0,
            sites_offset: sites_offset as u32,
            sites_count: sites.len() as u32,
            stops_offset: 0,
            stops_count: 0,
            relocs_offset: tables as u32,
            relocs_count: 1,
            sra_gpr: [
                4, 7, 5, 6, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 19, 29, 26, 27, 0, 0,
            ],
            sra_count: 18,
            profile: object::PROFILE_SLICE1,
            end_reason: object::end_reason::END_OF_INPUT,
            settings: object::SETTING_DENSE_PC,
            feature_bits: 1 << 8,
            feature_count: 32,
            dcache_line_log2: 4,
            span_lo: 0,
            pre_nzcv_register: u32::from(PRE_NZCV_REG),
        };
        let mut out = vec![0; h.total_size as usize];
        let put = |out: &mut Vec<u8>, at: usize, bytes: &[u8]| {
            out[at..at + bytes.len()].copy_from_slice(bytes)
        };
        fn raw<T>(v: &T) -> &[u8] {
            unsafe { std::slice::from_raw_parts((v as *const T).cast(), size_of::<T>()) }
        }
        put(&mut out, 0, raw(&h));
        put(&mut out, 128, &code);
        for (i, site) in sites.iter().enumerate() {
            put(&mut out, sites_offset + 40 * i, raw(site));
        }
        put(&mut out, tables, raw(&reloc));
        out
    }
    fn with<T: Copy>(mut bytes: Vec<u8>, at: usize, f: impl FnOnce(&mut T)) -> Vec<u8> {
        let mut value: T = record(&bytes, at);
        f(&mut value);
        let raw =
            unsafe { std::slice::from_raw_parts((&raw const value).cast::<u8>(), size_of::<T>()) };
        bytes[at..at + size_of::<T>()].copy_from_slice(raw);
        bytes
    }
    fn header(f: impl FnOnce(&mut Header)) -> Vec<u8> {
        with(object(), 0, f)
    }
    const ALL: u64 = u64::MAX;
    /// Guest bytes of the test block: `rex jmp $+1` (target RIP + 4).
    const SOURCE: [u8; 3] = [0x48, 0xeb, 0x01];

    #[test]
    fn lock_neg_forms() {
        // lock neg [rbx]; lock neg qword [rax+rcx*8+0x10]; lock neg byte [rip+x]; fs lock neg word [rsp]; [rbp+0] (mod 1).
        for insn in [
            &[0xf0, 0xf7, 0x1b][..],
            &[0xf0, 0x48, 0xf7, 0x5c, 0xc8, 0x10],
            &[0xf0, 0xf6, 0x1d, 1, 2, 3, 4],
            &[0x64, 0x66, 0xf0, 0xf7, 0x1c, 0x24],
            &[0xf0, 0xf7, 0x5d, 0x00],
            &[0xf0, 0xf7, 0x1c, 0x25, 0, 0x10, 0, 0],
            // R2 review: two REX bytes (the last counts) and a REX before F0 (ignored) are one instruction too.
            &[0xf0, 0x48, 0x48, 0xf7, 0x1b],
            &[0x48, 0xf0, 0xf7, 0x1b],
        ] {
            assert!(super::lock_neg(insn), "{insn:x?}");
        }
        // No LOCK, a register operand, /2 (not), a short or long span.
        for insn in [
            &[0xf7, 0x1b][..],
            &[0xf0, 0xf7, 0xdb],
            &[0xf0, 0xf7, 0x13],
            &[0xf0, 0xf7, 0x5b],
            &[0xf0, 0xf7, 0x1b, 0x90],
            &[0xf0],
            &[],
        ] {
            assert!(!super::lock_neg(insn), "{insn:x?}");
        }
    }

    /// Perf chunk 15: translated CLI/STI only in one-byte form in a CPL-0 block, STI never last (perf chunk 25: first is
    /// allowed); each STI's RIP is an exit target; 0f fa (PSUBD) is no CLI.
    #[test]
    fn interrupt_flag_forms() {
        let f = |src: &[u8], starts: &[u32], cpl0| {
            super::interrupt_flag(src, starts, src.len() as u32, 0x1000, cpl0, cpl0)
        };
        assert_eq!(super::interrupt_flag(&[0x0f, 0x31, 0x90], &[0, 2], 3, 0x1000, false, true), Ok(vec![]));
        assert!(super::interrupt_flag(&[0x0f, 0x31, 0xfa, 0x90], &[0, 2, 3], 4, 0x1000, false, true).is_err());
        assert!(super::interrupt_flag(&[0x0f, 0x01, 0xf8], &[0], 3, 0x1000, false, true).is_err());
        assert_eq!(f(&[0x90, 0xfb, 0x90], &[0, 1, 2], true), Ok(vec![0x1001]));
        assert_eq!(
            f(&[0xfa, 0x90, 0xfb, 0xfa], &[0, 1, 2, 3], true),
            Ok(vec![0x1002])
        );
        assert_eq!(f(&[0x0f, 0xfa, 0xc1, 0x90], &[0, 3], false), Ok(vec![]));
        assert_eq!(
            f(&[0x0f, 0x31, 0xfb, 0x90], &[0, 2, 3], true),
            Ok(vec![0x1002])
        ); // rdtsc; sti; nop
        // Perf chunk 25: an STI first in its block (sti; nop, sti; sti; nop), not before a self-exit (sti; rep stosb).
        assert_eq!(f(&[0xfb, 0x90], &[0, 1], true), Ok(vec![0x1000]));
        assert_eq!(
            f(&[0xfb, 0xfb, 0x90], &[0, 1, 2], true),
            Ok(vec![0x1000, 0x1001])
        );
        assert!(
            f(&[0x0f, 0x31], &[0], false).is_err() && f(&[0x48, 0x0f, 0x31], &[0], true).is_err()
        );
        for (src, starts, cpl0) in [
            (&[0xfa, 0x90][..], &[0, 1][..], false),
            (&[0x90, 0xfb, 0x90], &[0, 1, 2], false),
            (&[0xfb, 0x90], &[0, 1], false),
            (&[0xfb], &[0], true),
            (&[0xfb, 0xf3, 0xaa], &[0, 1], true),
            (&[0x90, 0xfb], &[0, 1], true),
            (&[0x90, 0x66, 0xfb, 0x90], &[0, 1, 3], true),
            (&[0xf0, 0xfa, 0x90], &[0, 2], true),
            (&[0x90, 0xfb, 0xf3, 0xaa], &[0, 1, 2], true),
            (&[0x90, 0xfb, 0xf0, 0xf7, 0x18], &[0, 1, 2], true),
        ] {
            assert!(f(src, starts, cpl0).is_err(), "{src:02x?}");
        }
        // Perf chunk 17: a translated SWAPGS only plain and in a CPL-0 block, first or not; 0f 01 f9 (RDTSCP) is no SWAPGS.
        assert_eq!(f(&[0x0f, 0x01, 0xf8, 0x90], &[0, 3], true), Ok(vec![]));
        assert_eq!(f(&[0x90, 0x0f, 0x01, 0xf8], &[0, 1], true), Ok(vec![]));
        assert_eq!(f(&[0x0f, 0x01, 0xf9], &[0], false), Ok(vec![]));
        for (src, cpl0) in [
            (&[0x0f, 0x01, 0xf8][..], false),
            (&[0x48, 0x0f, 0x01, 0xf8], true),
            (&[0x66, 0x0f, 0x01, 0xf8], true),
            (&[0xf0, 0x0f, 0x01, 0xf8], true),
        ] {
            assert!(
                f(src, &[0], cpl0).is_err_and(|e| e.contains("SWAPGS")),
                "{src:02x?}"
            );
        }
        // Perf P2: a translated VERW (memory forms, a REX) after another instruction of a CPL-0 block, its own RIP an exit
        // target; never first, at CPL 3, with a register operand or with a legacy prefix. VERR (0f 00 /4) is no VERW.
        assert_eq!(
            f(&[0x90, 0x0f, 0x00, 0x28, 0x90], &[0, 1, 4], true),
            Ok(vec![0x1001])
        );
        assert_eq!(
            f(&[0x90, 0x41, 0x0f, 0x00, 0x2d, 1, 0, 0, 0], &[0, 1], true),
            Ok(vec![0x1001])
        );
        assert_eq!(
            f(&[0xfb, 0x90, 0x0f, 0x00, 0x6e, 8], &[0, 1, 2], true),
            Ok(vec![0x1000, 0x1002])
        );
        assert_eq!(f(&[0x90, 0x0f, 0x00, 0x20], &[0, 1], false), Ok(vec![]));
        for (src, starts, cpl0) in [
            (&[0x0f, 0x00, 0x28, 0x90][..], &[0, 3][..], true),
            (&[0x90, 0x0f, 0x00, 0x28], &[0, 1], false),
            (&[0x90, 0x0f, 0x00, 0xe8], &[0, 1], true),
            (&[0x90, 0x41, 0x0f, 0x00, 0xe9], &[0, 1], true),
            (&[0x90, 0x66, 0x0f, 0x00, 0x28], &[0, 1], true),
            (&[0x90, 0x64, 0x0f, 0x00, 0x28], &[0, 1], true),
            (&[0x90, 0x67, 0x0f, 0x00, 0x28], &[0, 1], true),
            (&[0x90, 0x66, 0x48, 0x0f, 0x00, 0x28], &[0, 1], true),
        ] {
            assert!(
                f(src, starts, cpl0).is_err_and(|e| e.contains("VERW")),
                "{src:02x?}"
            );
        }
    }
    #[test]
    fn rep_string_forms() {
        // R2 review: two REX bytes (the last counts) and a REX before F3 (ignored) too.
        for insn in [
            &[0xf3, 0x48, 0xab][..],
            &[0xf3, 0xa4],
            &[0xf2, 0xae],
            &[0xf3, 0x66, 0xa7],
            &[0x64, 0xf3, 0x48, 0xa5],
            &[0xf3, 0x65, 0xac],
            &[0xf3, 0x48, 0x48, 0xab],
            &[0x48, 0xf3, 0xab],
        ] {
            assert!(super::rep_string(insn), "{insn:x?}");
        }
        // No repeat prefix, a REP on a non-string opcode (rep ret, pause), a ModRM-like tail, or bytes after the opcode (the
        // span must be exactly one instruction) is not one.
        for insn in [
            &[0x48, 0xab][..],
            &[0xa4],
            &[0xf3, 0xc3],
            &[0xf3, 0x90],
            &[0xf3, 0x0f, 0xa4],
            &[0xf3],
            &[],
            &[0xf3, 0xab, 0x90],
            &[0xf3, 0xa4, 0x75, 0x40],
        ] {
            assert!(!super::rep_string(insn), "{insn:x?}");
        }
    }

    #[test]
    fn valid_object_is_admitted_with_resolved_literal() {
        let out = admit(&object(), RIP, &SOURCE, ALL).unwrap().object;
        assert_eq!(out[128 + 24..128 + 32], (RIP + 3).to_le_bytes());
        assert!(admit(&object(), RIP + 1, &SOURCE, ALL).is_err());
    }

    #[test]
    fn truncation_bounds_and_overflow_are_refused() {
        let o = object();
        for len in 0..o.len() {
            assert!(
                admit(&o[..len], RIP, &SOURCE, ALL).is_err(),
                "admitted a {len}-byte prefix"
            );
        }
        for bad in [
            header(|h| h.code_size = u32::MAX - 3),
            header(|h| h.code_offset = u32::MAX - 15),
            header(|h| h.sites_count = u32::MAX),
            header(|h| h.sites_offset = u32::MAX - 3),
            header(|h| h.relocs_offset = 128), // inside the code
            header(|h| h.code_region_end = 64),
            header(|h| h.code_region_end = 28), // word 0 still says 24
            with(header(|h| h.code_region_end = 26), 128, |w: &mut u32| *w = 26), // head word agrees, not a multiple of 4
            with(object(), 128, |w: &mut u32| *w = 4), // a short head word
            header(|h| h.body_offset = 0),
            header(|h| h.spill_bytes = 16),
            header(|h| h.sra_gpr[3] = 4),
            header(|h| h.sra_gpr[0] = 28),
            header(|h| h.version += 1),
            header(|h| h.profile = object::PROFILE_DEFAULT),
            header(|h| h.settings |= object::SETTING_TSO),
        ] {
            assert!(admit(&bad, RIP, &SOURCE, ALL).is_err());
        }
    }

    #[test]
    fn unsorted_or_unsupported_sites_are_refused() {
        assert!(
            admit(
                &object_with(&[load_site(8), load_site(12)]),
                RIP,
                &SOURCE,
                ALL
            )
            .is_ok()
        );
        assert!(
            admit(
                &object_with(&[load_site(12), load_site(8)]),
                RIP,
                &SOURCE,
                ALL
            )
            .is_err()
        );
        assert!(
            admit(
                &object_with(&[load_site(8), load_site(8)]),
                RIP,
                &SOURCE,
                ALL
            )
            .is_err()
        );
        assert!(admit(&header(|h| h.sites_count = 2), RIP, &SOURCE, ALL).is_err());
        let at = record::<Header>(&object(), 0).sites_offset as usize;
        for bad in [
            with(object(), at, |s: &mut Site| s.kind = object::kind::OTHER),
            with(object(), at, |s: &mut Site| s.located = 0),
            with(object(), at, |s: &mut Site| {
                s.completed_effects = object::EFFECTS_UNVERIFIED
            }),
            with(object(), at, |s: &mut Site| s.native_offset = 4),
            with(object(), at, |s: &mut Site| s.base_reg = 28),
            with(object(), at, |s: &mut Site| s.guest_offset = 3),
            // Pair kinds: only MOVAPS/MOVAPD/MOVDQA's 16-byte X-register pair (I5a); a narrower pair is refused.
            with(object(), at, |s: &mut Site| {
                s.kind = object::kind::LOAD_PAIR
            }),
            with(object(), at, |s: &mut Site| {
                (s.kind, s.intent) = (object::kind::STORE_PAIR, object::INTENT_WRITE)
            }),
            with(object(), at, |s: &mut Site| s.width = 16),
        ] {
            assert!(admit(&bad, RIP, &SOURCE, ALL).is_err());
        }
        // Review E4: a STORE_PAIR record over a single-register store with a split stub (the resident would have
        // written two registers) is refused; since I5a by the code check (a pair record needs an `ldp`/`stp` word), as a
        // 16-byte LOAD_PAIR record over that `ldr` is.
        let full = |bytes: &[u8]| super::admit(bytes, RIP, &SOURCE, ALL, false, false).map(|_| ());
        let pair = Site {
            kind: object::kind::STORE_PAIR,
            intent: object::INTENT_WRITE,
            data_reg: [4, 5],
            width: 16,
            ..load_site(8)
        };
        let split = Site {
            native_offset: 20,
            kind: object::kind::SPLIT,
            guest_offset2: 8,
            ..pair
        };
        assert!(
            full(&with(
                object_with(&[pair, split]),
                128 + 20,
                |w: &mut u32| *w = 0xd420_0040
            ))
            .is_err()
        );
        assert!(
            full(&with(object(), at, |s: &mut Site| (s.kind, s.width) =
                (object::kind::LOAD_PAIR, 16)))
            .is_err()
        );
        let store = Site {
            kind: object::kind::STORE,
            width: 8,
            ..pair
        };
        assert!(
            admit(
                &with(
                    object_with(&[
                        store,
                        Site {
                            kind: object::kind::SPLIT,
                            width: 8,
                            ..split
                        }
                    ]),
                    128 + 20,
                    |w: &mut u32| *w = 0xd420_0040
                ),
                RIP,
                &SOURCE,
                ALL
            )
            .is_ok()
        );
    }

    #[test]
    fn feature_profile_must_be_supported_by_the_vcpu() {
        assert!(admit(&object(), RIP, &SOURCE, 1 << 8).is_ok());
        assert!(admit(&object(), RIP, &SOURCE, !(1 << 8)).is_err());
        assert!(admit(&header(|h| h.feature_count = 31), RIP, &SOURCE, ALL).is_err());
        // FlagM present, LSE absent: only Fields/Nothing bits whose fields hold.
        let supported = supported_features(&[1 << 52, 0, 0, 0, 0, 0]);
        assert!(supported & 1 << 8 != 0 && supported & 1 == 0 && supported & 1 << 9 == 0);
        assert!(supported & 1 << 5 != 0 && supported & 1 << 6 == 0);
        assert!(feature_overrides(supported).contains(&"atomics_lse=0".to_string()));
    }

    #[test]
    fn features_are_found_by_name() {
        assert_eq!(index("atomics_lse"), 0);
        assert_eq!(index("flagm"), 8);
        assert_eq!(FLAGM, 1 << 8);
        assert_eq!(index("x86_sse4a"), FEATURES.len() - 1);
        for (i, f) in FEATURES.iter().enumerate() {
            assert_eq!(index(f.name), i, "{} is listed twice", f.name);
        }
    }

    #[test]
    fn forced_off_names_features_and_refuses_unknown_ones() {
        assert_eq!(forced_off(""), Ok(0));
        assert_eq!(
            forced_off("flagm2,ecv"),
            Ok(1 << index("flagm2") | 1 << index("ecv"))
        );
        assert!(forced_off("fcma,nonesuch").unwrap_err().contains("nonesuch"));
        for name in ["flagm", "lrcpc", "sve128", "x86_avx"] {
            assert!(forced_off(name).unwrap_err().contains("not a speed or exactness"), "{name}");
        }
        // The arguments follow: the forced-off feature is sent as `name=0` and the rest are unchanged.
        let all = supported_features(&[u64::MAX; ID_REGISTERS.len()]);
        let off = all & !forced_off("frintts").unwrap();
        assert_eq!(feature_overrides(off).len(), feature_overrides(all).len() + 1);
        assert!(feature_overrides(off).contains(&"frintts=0".to_string()));
        // Admission's subset check is unaffected: an object built for `all` is refused only for what was cleared.
        assert!(off & !all == 0);
    }

    #[test]
    fn classes_are_consistent() {
        for f in &FEATURES {
            match f.class {
                // No fallback: the probe must be able to check it, and every supported chip has it.
                Class::Required => {
                    assert!(matches!(f.detect, Fields(_)), "{} cannot be verified", f.name);
                    assert!(f.floor, "{} is required but not in the floor", f.name);
                }
                Class::Off(why) => assert!(!why.is_empty()),
                Class::Setting => assert!(matches!(f.detect, Nothing | Unverifiable)),
                _ => {}
            }
        }
        // The appendix floor, by name (plan: the features fexc uses when present, minus AFP, I8MM and ECV).
        let floor: Vec<_> = FEATURES.iter().filter(|f| f.floor).map(|f| f.name).collect();
        assert_eq!(
            floor,
            ["atomics_lse", "lrcpc", "lrcpc2", "flagm", "flagm2", "fcma", "crc32", "aes", "sha", "pmull128", "frintts", "dotprod"]
        );
        let class = |name| FEATURES[index(name)].class;
        assert_eq!(class("afp"), Class::Exactness);
        assert_eq!(class("rpres"), Class::Speed);
        assert!(feature_overrides(1 << index("rpres")).contains(&"rpres=1".to_string()));
        assert!(feature_overrides(0).contains(&"rpres=0".to_string()));
    }

    /// The host table and the guest catalogue (tools/models/cpu_profile.json, through its generated `cpu_gates` lists) name
    /// the same Arm features: `cpu_profile.py`'s floor is FEATURES' `floor` flags; every Arm feature a built guest feature
    /// requires is a `Required` row (or a machine row); every `Required` row is named by a guest feature or is a machine need.
    #[test]
    fn the_host_table_ties_to_the_catalogue() {
        use natemu_abi::cpu_gates::{FLOOR, HOST_REQUIRED};
        // Needs of the machine itself, named by no guest feature: FlagM (every flag-setting form; the plan's "FlagM and LSE
        // for everything"). The MACHINE rows (LSE2, Apple's TSO bit, FP and AdvSIMD) are machine needs by definition.
        const MACHINE_NEEDS: [&str; 1] = ["flagm"];
        let floor: Vec<_> = FEATURES.iter().filter(|f| f.floor).map(|f| f.name).collect();
        let mut catalogue = FLOOR.to_vec();
        catalogue.sort_unstable();
        let mut table = floor.clone();
        table.sort_unstable();
        assert_eq!(catalogue, table, "cpu_profile.py FLOOR and FEATURES' floor flags");
        let required = |name: &str| {
            FEATURES.iter().any(|f| f.name == name && f.class == Class::Required)
                || MACHINE.iter().any(|m| m.0 == name && m.2 == Class::Required)
        };
        for name in HOST_REQUIRED {
            assert!(required(name), "{name}: a built guest feature requires it, but it is no Required row");
            assert!(floor.contains(&name), "{name}: required by a built guest feature (core) but not in the floor");
        }
        for f in FEATURES.iter().filter(|f| f.class == Class::Required) {
            assert!(
                HOST_REQUIRED.contains(&f.name) || MACHINE_NEEDS.contains(&f.name),
                "{}: a Required row that no guest feature names and that is no machine need",
                f.name
            );
        }
    }

    /// With `FEXC` set: fexc reports its feature table in every reply (`features.host_features`); its names, order and
    /// defaults are FEATURES' names and order, and the defaults follow the policies: an `Off` feature defaults off,
    /// a `Required` one on (fexc's defaults are what the CLI tools and corpus runners use).
    #[test]
    fn fexc_reply_matches_the_table() {
        let Some(fexc) = std::env::var_os("FEXC") else {
            return;
        };
        let out = std::process::Command::new(fexc)
            .args(["--hex", "90c3", "--rip", "0x1000", "--profile", "slice1"])
            .output()
            .unwrap();
        let json = String::from_utf8(out.stdout).unwrap();
        let table = json.split("\"host_features\":{").nth(1).expect("host_features");
        let table = &table[..table.find('}').unwrap()];
        let reply: Vec<(&str, bool)> = table
            .split(',')
            .map(|kv| {
                let (k, v) = kv.split_once(':').unwrap();
                (k.trim_matches('"'), v == "true")
            })
            .collect();
        let names: Vec<_> = FEATURES.iter().map(|f| f.name).collect();
        assert_eq!(reply.iter().map(|r| r.0).collect::<Vec<_>>(), names);
        for (f, &(_, default)) in FEATURES.iter().zip(&reply) {
            match f.class {
                Class::Off(_) => assert!(!default, "{} is off by policy but fexc defaults it on", f.name),
                Class::Required => assert!(default, "{} is required but fexc defaults it off", f.name),
                _ => {}
            }
        }
    }

    /// With `FEXC` set: VAES (256-bit), VPCLMULQDQ (256-bit), and AVX-VNNI (`vpdpbusd/s`, `vpdpwssd/s`)
    /// compile and pass full admission (including `--code-shape`) across all three host tiers:
    /// `i8mm=1` (USDOT), `i8mm=0,dotprod=1` (SDOT), and `i8mm=0,dotprod=0` (plain SIMD).
    #[test]
    fn admits_vaes_vpclmulqdq_avx_vnni_across_host_tiers() {
        let Some(fexc) = std::env::var_os("FEXC") else {
            return;
        };
        let cases: &[(&str, &str, &[u8])] = &[
            ("vaesenc-ymm", "c4e275dcc2c3", &[0xc4, 0xe2, 0x75, 0xdc, 0xc2, 0xc3]),
            ("vaesdec-ymm", "c4e275dec2c3", &[0xc4, 0xe2, 0x75, 0xde, 0xc2, 0xc3]),
            ("vpclmulqdq-ymm", "c4e37544c200c3", &[0xc4, 0xe3, 0x75, 0x44, 0xc2, 0x00, 0xc3]),
            (
                "avx-vnni-all",
                "c4e27d50e1c4e27951e1c4e27d52e9c4e27953e9c3",
                &[
                    0xc4, 0xe2, 0x7d, 0x50, 0xe1,
                    0xc4, 0xe2, 0x79, 0x51, 0xe1,
                    0xc4, 0xe2, 0x7d, 0x52, 0xe9,
                    0xc4, 0xe2, 0x79, 0x53, 0xe9,
                    0xc3,
                ],
            ),
        ];
        let tiers: &[(&str, &[&str], u64)] = &[
            ("i8mm", &[], ALL),
            ("dotprod", &["--feature", "i8mm=0"], ALL & !(1u64 << index("i8mm"))),
            (
                "plain-simd",
                &["--feature", "i8mm=0", "--feature", "dotprod=0"],
                ALL & !(1u64 << index("i8mm")) & !(1u64 << index("dotprod")),
            ),
        ];
        for (tier, extra, mask) in tiers {
            for (name, hex, src) in cases {
                let path = std::env::temp_dir().join(format!(
                    "natemu-admit-feat-{tier}-{name}-{}",
                    std::process::id()
                ));
                let out = std::process::Command::new(&fexc)
                    .args(["--hex", hex, "--rip", "0x1000", "--profile", "slice1", "--object"])
                    .arg(&path)
                    .args(*extra)
                    .output()
                    .unwrap();
                assert!(
                    out.status.success(),
                    "{tier}/{name} fexc failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                let obj = std::fs::read(&path).unwrap();
                let _ = std::fs::remove_file(&path);
                let admitted = super::admit(&obj, 0x1000, src, *mask, true, false)
                    .unwrap_or_else(|e| panic!("{tier}/{name} admission failed: {e}"));
                if *name == "avx-vnni-all" {
                    let words = |b: &[u8]| {
                        b.chunks_exact(4)
                            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                            .collect::<Vec<_>>()
                    };
                    let h: Header = record(&admitted.object, 0);
                    let insns = words(
                        &admitted.object[h.code_offset as usize
                            ..h.code_offset as usize + h.code_region_end as usize],
                    );
                    let has_usdot = insns.iter().any(|&w| w & 0xbfe0_fc00 == 0x0e80_9c00);
                    let has_sdot = insns.iter().any(|&w| w & 0xbfe0_fc00 == 0x0e80_9400);
                    if *tier == "i8mm" {
                        assert!(has_usdot, "expected USDOT under i8mm");
                    } else if *tier == "dotprod" {
                        assert!(!has_usdot && has_sdot, "expected SDOT without USDOT under dotprod");
                    } else {
                        assert!(!has_usdot && !has_sdot, "expected plain SIMD without USDOT/SDOT");
                    }
                }
            }
        }
    }

    #[test]
    fn intent_follows_the_site_kind() {
        let at = record::<Header>(&object(), 0).sites_offset as usize;
        let site = |f: fn(&mut Site)| with(object(), at, f);
        assert!(
            admit(
                &site(|s| s.intent = object::INTENT_WRITE),
                RIP,
                &SOURCE,
                ALL
            )
            .is_err()
        );
        assert!(
            admit(
                &site(|s| (s.kind, s.intent) = (object::kind::STORE, object::INTENT_READ)),
                RIP,
                &SOURCE,
                ALL
            )
            .is_err()
        );
        assert!(
            admit(
                &site(|s| (s.kind, s.intent) = (object::kind::PUSH, object::INTENT_READ)),
                RIP,
                &SOURCE,
                ALL
            )
            .is_err()
        );
        assert!(
            admit(
                &site(|s| (s.kind, s.intent) = (object::kind::STORE, object::INTENT_WRITE)),
                RIP,
                &SOURCE,
                ALL
            )
            .is_ok()
        );
        assert!(
            admit(
                &site(|s| (s.rmw, s.intent) = (object::RMW_LOAD, object::INTENT_WRITE)),
                RIP,
                &SOURCE,
                ALL
            )
            .is_ok()
        );
        assert!(
            admit(
                &site(|s| (s.rmw, s.intent) = (object::RMW_LOAD, object::INTENT_READ)),
                RIP,
                &SOURCE,
                ALL
            )
            .is_err()
        );
        // A swap (memory XCHG) writes; it is never half of a read-modify-write pair.
        assert!(
            admit(
                &site(|s| (s.kind, s.intent) = (object::kind::SWAP, object::INTENT_WRITE)),
                RIP,
                &SOURCE,
                ALL
            )
            .is_ok()
        );
        assert!(
            admit(
                &site(|s| (s.kind, s.intent) = (object::kind::SWAP, object::INTENT_READ)),
                RIP,
                &SOURCE,
                ALL
            )
            .is_err()
        );
        assert!(
            admit(
                &site(|s| (s.kind, s.intent, s.rmw) =
                    (object::kind::SWAP, object::INTENT_WRITE, object::RMW_LOAD)),
                RIP,
                &SOURCE,
                ALL
            )
            .is_err()
        );
        // A LOCK atomic writes (LOCK NEG's casal: as the store half after its load); CMPXCHG16B's caspal is 16 bytes.
        assert!(
            admit(
                &site(|s| (s.kind, s.intent) = (object::kind::ATOMIC, object::INTENT_WRITE)),
                RIP,
                &SOURCE,
                ALL
            )
            .is_ok()
        );
        assert!(
            admit(
                &site(|s| (s.kind, s.intent) = (object::kind::ATOMIC, object::INTENT_READ)),
                RIP,
                &SOURCE,
                ALL
            )
            .is_err()
        );
        assert!(
            admit(
                &site(|s| (s.kind, s.intent, s.rmw) =
                    (object::kind::ATOMIC, object::INTENT_WRITE, object::RMW_LOAD)),
                RIP,
                &SOURCE,
                ALL
            )
            .is_err()
        );
        assert!(
            admit(
                &site(|s| (s.kind, s.intent, s.width) =
                    (object::kind::ATOMIC, object::INTENT_WRITE, 16)),
                RIP,
                &SOURCE,
                ALL
            )
            .is_ok()
        );
        assert!(
            admit(
                &site(|s| (s.kind, s.intent, s.width) =
                    (object::kind::SWAP, object::INTENT_WRITE, 16)),
                RIP,
                &SOURCE,
                ALL
            )
            .is_err()
        );
    }

    #[test]
    fn register_map_flagm_and_literal_values_are_pinned() {
        // RAX and RCX swapped: would silently exchange guest registers.
        assert!(admit(&header(|h| h.sra_gpr.swap(0, 1)), RIP, &SOURCE, ALL).is_err());
        assert!(admit(&header(|h| h.sra_count = 16), RIP, &SOURCE, ALL).is_err());
        assert!(admit(&header(|h| h.feature_bits = 0), RIP, &SOURCE, ALL).is_err());
        assert!(admit(&header(|h| h.guest_bytes = 4), RIP, &SOURCE, ALL).is_err());
        let at = record::<Header>(&object(), 0).relocs_offset as usize;
        let literal = |value: u64, reason: u8| {
            let o = with(object(), at, |r: &mut Reloc| r.value = value);
            with(o, 0, |h: &mut Header| h.end_reason = reason)
        };
        let ending = object::end_reason::BLOCK_ENDING_INSTRUCTION;
        assert!(admit(&literal(RIP, ending), RIP, &SOURCE, ALL).is_ok());
        assert!(admit(&literal(RIP + 4, ending), RIP, &SOURCE, ALL).is_ok()); // jmp target
        assert!(
            admit(
                &literal(RIP + 4, object::end_reason::END_OF_INPUT),
                RIP,
                &SOURCE,
                ALL
            )
            .is_err()
        );
        assert!(admit(&literal(RIP + 5, ending), RIP, &SOURCE, ALL).is_err());
        assert!(admit(&literal(0xdead_0000, ending), RIP, &SOURCE, ALL).is_err());
        // A non-canonical branch target is refused; the fall-through RIP may leave canonical space.
        let top = 0x7fff_ffff_fffd;
        let at_top = |value: u64| {
            with(literal(value, ending), 0, |h: &mut Header| {
                h.guest_rip = top
            })
        };
        assert!(admit(&at_top(top + 3), top, &SOURCE, ALL).is_ok());
        assert!(admit(&at_top(top + 4), top, &SOURCE, ALL).is_err());
        assert_eq!(
            branch_target(&[0x48, 0xe9, 0xfb, 0xff, 0xff, 0xff], 0x10),
            Some(0x0b)
        );
        assert_eq!(branch_target(&[0x0f, 0x84, 1, 0, 0, 0], 0x10), Some(0x11));
        for op in 0xe0..=0xe3 {
            assert_eq!(branch_target(&[op, 0xfe], 0x10), Some(0x0e)); // loopne/loope/loop/jrcxz rel8
        }
        assert_eq!(branch_target(&[0xe4, 0xfe], 0x10), None); // in al, imm8
        assert_eq!(branch_target(&[0x90], 0x10), None);
        // Null segment overrides: CS-prefixed call (Linux's thunk calls), DS-prefixed jmp/jcc (hints), with REX too.
        assert_eq!(
            branch_target(&[0x2e, 0xe8, 0xfa, 0xff, 0xff, 0xff], 0x10),
            Some(0x0a)
        );
        assert_eq!(branch_target(&[0x3e, 0xe8, 1, 0, 0, 0], 0x10), Some(0x11));
        assert_eq!(
            branch_target(&[0x3e, 0x0f, 0x84, 1, 0, 0, 0], 0x10),
            Some(0x11)
        );
        assert_eq!(
            branch_target(&[0x67, 0xe8, 0xfa, 0xff, 0xff, 0xff], 0x10),
            Some(0x0a)
        ); // addr32 call (I10)
        assert_eq!(branch_target(&[0x67, 0xe3, 0xfe], 0x10), Some(0x0e)); // jecxz
        assert_eq!(
            branch_target(&[0x67, 0x66, 0xe8, 1, 0, 0, 0], 0x10),
            Some(0x11)
        );
        assert_eq!(branch_target(&[0x2e, 0x74, 0x02], 0x10), Some(0x12));
        assert_eq!(
            branch_target(&[0x26, 0x36, 0x48, 0xe9, 0, 0, 0, 0], 0x10),
            Some(0x10)
        );
        // R2 review: FS/GS ignored as by processors (the census's `65 72 79`).
        assert_eq!(branch_target(&[0x64, 0xe8, 1, 0, 0, 0], 0x10), Some(0x11));
        assert_eq!(branch_target(&[0x65, 0xeb, 1], 0x10), Some(0x11));
        assert_eq!(branch_target(&[0x65, 0x72, 0x79], 0x10), Some(0x89));
        // 66 ignored (patch 0029): the displacement stays rel32/rel8; a rel16-length form is not a branch target.
        assert_eq!(
            branch_target(&[0x66, 0xe8, 0xfa, 0xff, 0xff, 0xff], 0x10),
            Some(0x0a)
        );
        assert_eq!(
            branch_target(&[0x66, 0x0f, 0x85, 1, 0, 0, 0], 0x10),
            Some(0x11)
        );
        assert_eq!(branch_target(&[0x66, 0x75, 0xfe], 0x10), Some(0x0e));
        assert_eq!(branch_target(&[0x66, 0xe8, 1, 0], 0x10), None);
        // Not proven: an indirect CS-prefixed call.
        assert_eq!(branch_target(&[0x2e, 0xff, 0xd0], 0x10), None);
    }

    /// The load at 8 and a stub at 20 (the `br`'s word replaced by `brk`).
    fn with_stub(stub: Site, word: u32) -> Vec<u8> {
        with(
            object_with(&[load_site(8), stub]),
            128 + 20,
            |w: &mut u32| *w = word,
        )
    }
    fn stub(kind: u8, access: u32) -> Site {
        Site {
            native_offset: 20,
            kind,
            guest_offset2: access,
            ..load_site(8)
        }
    }
    const BRK1: u32 = 0xd420_0020;
    const BRK2: u32 = 0xd420_0040;

    #[test]
    fn a_simd_stub_may_describe_its_operands_and_only_consistently() {
        use natemu_abi::tiny::{Desc, MUL};
        let (meta, imm) = Desc { meta: MUL, regs: [1, 2, 0, 0, 0, 0] }.encode();
        let simd = |width: u8, imm: i32, g2: u32| Site {
            kind: object::kind::SIMD,
            width,
            imm,
            guest_offset2: g2,
            base_reg: object::NO_REG,
            index_reg: object::NO_REG,
            writeback: object::WB_NONE,
            intent: object::INTENT_READ,
            rmw: object::RMW_NONE,
            segment: object::SEG_DS,
            ..load_site(8)
        };
        assert!(stub_matches(&simd(0, 0, object::NONE32), None));
        assert!(stub_matches(&simd(meta, imm, 40), None));
        assert!(!stub_matches(&simd(meta, imm, object::NONE32), None)); // described, no resume point
        assert!(!stub_matches(&simd(0, 0, 40), None)); // a resume point, no description
        assert!(!stub_matches(&simd(0, imm, object::NONE32), None)); // registers without a description
        assert!(!stub_matches(&simd(7, imm, 40), None)); // a kind no shim writes
        assert!(!stub_matches(&simd(meta, imm | 1 << 31, 40), None));
    }

    #[test]
    fn an_ldmxcsr_stub_carries_valid_register_length_and_continuation() {
        let mk = |base_reg: u8, width: u8, imm: i32| Site {
            native_offset: 20,
            kind: object::kind::LDMXCSR,
            base_reg,
            width,
            imm,
            guest_offset2: object::NONE32,
            index_reg: object::NO_REG,
            writeback: object::WB_NONE,
            intent: object::INTENT_READ,
            rmw: object::RMW_NONE,
            segment: object::SEG_DS,
            ..load_site(8)
        };
        assert!(stub_matches(&mk(2, 3, 16), None));
        assert!(!stub_matches(&mk(0, 3, 16), None)); // x0 is scratch
        assert!(!stub_matches(&mk(28, 3, 16), None)); // x28 is STATE
        assert!(!stub_matches(&mk(31, 3, 16), None)); // sp/zr
        assert!(!stub_matches(&mk(object::NO_REG, 3, 16), None));
        assert!(!stub_matches(&mk(2, 0, 16), None)); // zero guest length
        assert!(!stub_matches(&mk(2, 16, 16), None)); // > 15 bytes
        assert!(!stub_matches(&mk(2, 3, 0), None)); // non-positive continuation
        assert!(!stub_matches(&mk(2, 3, -4), None));
        assert!(!stub_matches(&mk(2, 3, 14), None)); // unaligned continuation
        assert!(!stub_matches(&mk(2, 3, 16), Some(&load_site(8)))); // covers no access

        // Full record admission: width must match instruction length (3 bytes in SOURCE) and imm in [ENTRY_OFFSET, region).
        let brk15 = stub_word(object::kind::LDMXCSR);
        let obj = |st: Site| with(object_with(&[load_site(8), st]), 128 + 20, |w: &mut u32| *w = brk15);
        assert!(admit(&obj(mk(2, 3, 12)), RIP, &SOURCE, ALL).is_ok());
        assert!(admit(&obj(mk(2, 4, 12)), RIP, &SOURCE, ALL).is_err()); // wrong length
        assert!(admit(&obj(mk(2, 3, 24)), RIP, &SOURCE, ALL).is_err()); // imm == region
        assert!(admit(&obj(mk(0, 3, 12)), RIP, &SOURCE, ALL).is_err()); // bad base_reg
    }

    #[test]
    fn check_stubs_must_be_brk_words_covering_a_matching_access() {
        use object::kind::*;
        // No address guard (E3): a guard stub covering an access is refused.
        assert!(admit(&with_stub(stub(GUARD, 8), BRK1), RIP, &SOURCE, ALL).is_err());
        assert!(admit(&with_stub(stub(GUARD, 12), BRK1), RIP, &SOURCE, ALL).is_err()); // no access there
        // A split covers only a store wider than a byte whose data register survives the check.
        assert!(admit(&with_stub(stub(SPLIT, 8), BRK2), RIP, &SOURCE, ALL).is_err());
        let store = Site {
            kind: STORE,
            intent: object::INTENT_WRITE,
            data_reg: [4, 0],
            ..load_site(8)
        };
        let split = Site {
            native_offset: 20,
            kind: SPLIT,
            guest_offset2: 8,
            ..store
        };
        let both = |a: Site, s: Site| with(object_with(&[a, s]), 128 + 20, |w: &mut u32| *w = BRK2);
        assert!(admit(&both(store, split), RIP, &SOURCE, ALL).is_ok());
        assert!(
            admit(
                &with(object_with(&[store, split]), 128 + 20, |w: &mut u32| *w =
                    BRK1),
                RIP,
                &SOURCE,
                ALL
            )
            .is_err()
        );
        assert!(
            admit(
                &with(object_with(&[store, split]), 128 + 20, |w: &mut u32| *w =
                    0xd61f_0020),
                RIP,
                &SOURCE,
                ALL
            )
            .is_err()
        );
        assert!(
            admit(
                &both(
                    store,
                    Site {
                        kind: GUARD,
                        ..split
                    }
                ),
                RIP,
                &SOURCE,
                ALL
            )
            .is_err()
        ); // an address guard
        assert!(admit(&both(store, Site { width: 4, ..split }), RIP, &SOURCE, ALL).is_err());
        assert!(
            admit(
                &both(
                    store,
                    Site {
                        segment: object::SEG_SS,
                        ..split
                    }
                ),
                RIP,
                &SOURCE,
                ALL
            )
            .is_err()
        );
        assert!(
            admit(
                &both(
                    store,
                    Site {
                        nzcv: object::NZCV_SAVED,
                        ..split
                    }
                ),
                RIP,
                &SOURCE,
                ALL
            )
            .is_err()
        );
        assert!(
            admit(
                &both(
                    store,
                    Site {
                        index_reg: 3,
                        ..split
                    }
                ),
                RIP,
                &SOURCE,
                ALL
            )
            .is_err()
        );
        assert!(
            admit(
                &both(
                    Site {
                        data_reg: [0, 0],
                        ..store
                    },
                    Site {
                        data_reg: [0, 0],
                        ..split
                    }
                ),
                RIP,
                &SOURCE,
                ALL
            )
            .is_err()
        );
        assert!(
            admit(
                &both(Site { width: 1, ..store }, Site { width: 1, ..split }),
                RIP,
                &SOURCE,
                ALL
            )
            .is_err()
        );
        // The stub's address register survives the check: x1 after an add, not x0 (its scratch), not sp.
        assert!(
            admit(
                &both(
                    store,
                    Site {
                        base_reg: 1,
                        ..split
                    }
                ),
                RIP,
                &SOURCE,
                ALL
            )
            .is_ok()
        );
        assert!(
            admit(
                &both(
                    store,
                    Site {
                        base_reg: 0,
                        ..split
                    }
                ),
                RIP,
                &SOURCE,
                ALL
            )
            .is_err()
        );
        assert!(
            admit(
                &both(
                    store,
                    Site {
                        base_reg: 31,
                        ..split
                    }
                ),
                RIP,
                &SOURCE,
                ALL
            )
            .is_err()
        );
        // Branch-target guard: no access, width 0, target register.
        let target = Site {
            width: 0,
            base_reg: 4,
            ..stub(GUARD, object::NONE32)
        };
        assert!(admit(&with_stub(target, BRK1), RIP, &SOURCE, ALL).is_ok());
        assert!(admit(&with_stub(target, BRK2), RIP, &SOURCE, ALL).is_err());
        assert!(
            admit(
                &with_stub(Site { width: 8, ..target }, BRK1),
                RIP,
                &SOURCE,
                ALL
            )
            .is_err()
        );
        assert!(
            admit(
                &with_stub(
                    Site {
                        base_reg: 31,
                        ..target
                    },
                    BRK1
                ),
                RIP,
                &SOURCE,
                ALL
            )
            .is_err()
        );
        assert!(
            admit(
                &with_stub(
                    Site {
                        base_reg: 0,
                        ..target
                    },
                    BRK1
                ),
                RIP,
                &SOURCE,
                ALL
            )
            .is_err()
        );
        // Stubs follow every access site.
        let early = with(
            object_with(&[
                Site {
                    native_offset: 8,
                    ..split
                },
                Site {
                    native_offset: 12,
                    ..store
                },
            ]),
            128 + 8,
            |w: &mut u32| *w = BRK2,
        );
        assert!(admit(&early, RIP, &SOURCE, ALL).is_err());
    }

    #[test]
    fn divide_stubs_have_no_access_or_address() {
        use object::kind::*;
        let divide = Site {
            kind: DIVIDE,
            guest_offset2: object::NONE32,
            base_reg: object::NO_REG,
            width: 0,
            ..stub(DIVIDE, 0)
        };
        let brk3 = stub_word(DIVIDE);
        assert_eq!(brk3, 0xd420_0060);
        assert!(admit(&with_stub(divide, brk3), RIP, &SOURCE, ALL).is_ok());
        assert!(admit(&with_stub(divide, BRK1), RIP, &SOURCE, ALL).is_err());
        assert!(
            admit(
                &with_stub(
                    Site {
                        guest_offset2: 8,
                        ..divide
                    },
                    brk3
                ),
                RIP,
                &SOURCE,
                ALL
            )
            .is_err()
        ); // names an access
        assert!(
            admit(
                &with_stub(
                    Site {
                        base_reg: 4,
                        ..divide
                    },
                    brk3
                ),
                RIP,
                &SOURCE,
                ALL
            )
            .is_err()
        );
        assert!(
            admit(
                &with_stub(Site { width: 8, ..divide }, brk3),
                RIP,
                &SOURCE,
                ALL
            )
            .is_err()
        );
        assert!(
            admit(
                &with_stub(
                    Site {
                        segment: object::SEG_SS,
                        ..divide
                    },
                    brk3
                ),
                RIP,
                &SOURCE,
                ALL
            )
            .is_err()
        );
        // The base register may be NO_REG only for a divide stub.
        assert!(
            admit(
                &with_stub(
                    Site {
                        base_reg: object::NO_REG,
                        ..stub(GUARD, 8)
                    },
                    BRK1
                ),
                RIP,
                &SOURCE,
                ALL
            )
            .is_err()
        );
    }

    #[test]
    fn string_completion_admission_rules() {
        let enc = |len: u32, op: u32, lw: u32, rep: u32, a32: u32, seg: u32| {
            len | (op << 4) | (lw << 7) | (rep << 9) | (a32 << 11) | (seg << 12) | (1u32 << 30)
        };
        let at = record::<Header>(&object(), 0).sites_offset as usize;
        // 64-bit object with DS/FS/GS load string completion (length 3 = SOURCE.len()): admitted.
        for seg in [SREG_DS as u32, SREG_FS as u32, SREG_GS as u32] {
            let obj = with(object(), at, |s: &mut Site| {
                (s.kind, s.width, s.intent, s.guest_offset2) =
                    (object::kind::LOAD, 4, object::INTENT_READ, enc(3, 0, 2, 1, 0, seg));
            });
            assert!(admit(&obj, RIP, &SOURCE, ALL).is_ok(), "seg {seg}");
        }
        // Wrong length or CS/SS/ES in 64-bit or addr32/width=8/FS/pair in 32-bit: refused.
        for bad in [
            enc(2, 0, 2, 1, 0, SREG_DS as u32), // length doesn't reach boundary
            enc(3, 0, 2, 1, 0, 2),              // SS in 64-bit
            enc(3, 0, 2, 1, 0, 0),              // ES in 64-bit
        ] {
            let obj = with(object(), at, |s: &mut Site| {
                s.guest_offset2 = bad;
            });
            assert!(admit(&obj, RIP, &SOURCE, ALL).is_err(), "{bad:#x}");
        }
        // With FEXC, verify real fexc string objects (scalar, bulk, 0x67, FS/GS, compat32 SS:) are admitted and bulk sets `bulk`.
        let Some(fexc) = std::env::var_os("FEXC") else {
            return;
        };
        let compile = |hex: &str, extra: &[&str]| {
            let path = std::env::temp_dir().join(format!(
                "natemu-str-adm-{}-{hex}.obj",
                std::process::id()
            ));
            let mut cmd = std::process::Command::new(&fexc);
            cmd.args(["--hex", hex, "--rip", "0x1000", "--profile", "slice1", "--object"])
                .arg(&path);
            cmd.args(extra);
            let out = cmd.output().unwrap();
            assert!(out.status.success(), "{hex} {extra:?}: {}", String::from_utf8_lossy(&out.stderr));
            let bytes = std::fs::read(&path).unwrap();
            let _ = std::fs::remove_file(&path);
            bytes
        };
        // rep movsd; nop
        let movsd = compile("f3a590", &[]);
        assert!(!super::admit(&movsd, 0x1000, &[0xf3, 0xa5, 0x90], ALL, true, false).unwrap().bulk);
        // 67 f3 a5 (addr32 rep movsd)
        let a32 = compile("67f3a590", &[]);
        assert!(super::admit(&a32, 0x1000, &[0x67, 0xf3, 0xa5, 0x90], ALL, true, false).is_ok());
        // Bulk rep movsb and rep stosq must set `bulk` even without code-shape check (`shape = false`).
        for (hex, src) in [("f3a4", &[0xf3u8, 0xa4][..]), ("f348ab", &[0xf3u8, 0x48, 0xab][..])] {
            let obj = compile(hex, &["--bulk"]);
            let a_shaped = super::admit(&obj, 0x1000, src, ALL, true, false).unwrap();
            let a_unshaped = super::admit(&obj, 0x1000, src, ALL, false, false).unwrap();
            assert!(a_shaped.bulk && a_unshaped.bulk, "{hex}");
        }
        // Compat-32 ss: cmpsd (`36 a7`)
        let ss_cmpsd = compile("36a790", &["--bitness", "32"]);
        assert!(super::admit_mode(&ss_cmpsd, 0x1000, &[0x36, 0xa7, 0x90], ALL, true, false, true).is_ok());
        // Corrupting `addr32` or `width = 8` on the 32-bit object is refused.
        let mut bad32 = ss_cmpsd.clone();
        let s_at = record::<Header>(&bad32, 0).sites_offset as usize;
        let mut off = 0;
        while off < record::<Header>(&bad32, 0).sites_count as usize {
            let site_at = s_at + off * std::mem::size_of::<Site>();
            let cur = record::<Site>(&bad32, site_at);
            if cur.guest_offset == 0 && !object::kind::is_stub_kind(cur.kind) {
                let mut m = cur;
                m.guest_offset2 |= 1 << 11;
                bad32[site_at..site_at + std::mem::size_of::<Site>()]
                    .copy_from_slice(unsafe {
                        std::slice::from_raw_parts(
                            (&m as *const Site).cast::<u8>(),
                            std::mem::size_of::<Site>(),
                        )
                    });
                let err = super::admit_mode(&bad32, 0x1000, &[0x36, 0xa7, 0x90], ALL, true, false, true).unwrap_err();
                let dump = super::format_refused(&err, 0x1000, true, false, &[0x36, 0xa7, 0x90], &bad32);
                assert!(dump.contains("32-bit, cpl0=false") && dump.contains("x86 (3 bytes") && dump.contains("36 a7 90") && dump.contains("arm64 ("), "{dump}");
                let trunc = super::format_refused("short", 0x2000, false, true, &[0x90], &[1, 2, 3]);
                assert!(trunc.contains("truncated (3 bytes"), "{trunc}");
                break;
            }
            off += 1;
        }
        // Multiple STIs at CPL 0 must cut before the second STI and stay <= MAX_LINK_POINTS literal exits.
        let multi_sti = compile("fb90fb90fb90fb90fb9090", &["--cpl0", "--ext-conds", "4"]);
        let src = [0xfbu8, 0x90, 0xfb, 0x90, 0xfb, 0x90, 0xfb, 0x90, 0xfb, 0x90, 0x90];
        let a_sti = super::admit_mode(&multi_sti, 0x1000, &src, ALL, true, true, false).unwrap();
        assert!(a_sti.links.len() <= natemu_abi::execution::MAX_LINK_POINTS, "links={}", a_sti.links.len());
        assert_eq!(a_sti.guest_insns, 2);
    }

    #[test]
    fn format_refused_dumps_and_handles_malformed() {
        use natemu_abi::code_object::{Header, Reloc, Site};
        // Valid synthetic object: Header + 1 Site + 1 Reloc + 2 ARM64 words.
        let mut obj = vec![0u8; size_of::<Header>() + 8 + size_of::<Site>() + size_of::<Reloc>()];
        let mut h = record::<Header>(&obj, 0);
        h.version = 5;
        h.guest_bitness = 64;
        h.guest_rip = 0x1000;
        h.guest_bytes = 2;
        h.guest_insns = 1;
        h.code_offset = size_of::<Header>() as u32;
        h.code_size = 8;
        h.sites_offset = (size_of::<Header>() + 8) as u32;
        h.sites_count = 1;
        h.relocs_offset = (size_of::<Header>() + 8 + size_of::<Site>()) as u32;
        h.relocs_count = 1;
        unsafe {
            std::ptr::write_unaligned(obj.as_mut_ptr().cast(), h);
            let mut s: Site = std::mem::zeroed();
            s.native_offset = 4;
            s.kind = 1;
            s.width = 4;
            std::ptr::write_unaligned(obj.as_mut_ptr().add(h.sites_offset as usize).cast(), s);
            let mut r: Reloc = std::mem::zeroed();
            r.offset = 0;
            r.kind = 1;
            r.value = 0x1002;
            std::ptr::write_unaligned(obj.as_mut_ptr().add(h.relocs_offset as usize).cast(), r);
        }
        obj[h.code_offset as usize..h.code_offset as usize + 8]
            .copy_from_slice(&[0x1f, 0x20, 0x03, 0xd5, 0x21, 0x00, 0x00, 0xd4]);
        let dump = super::format_refused("object refused: test", 0x1000, false, true, &[0xeb, 0xfe, 0x90], &obj);
        assert!(
            dump.contains("64-bit, cpl0=true")
                && dump.contains("x86 (2 bytes, input 3): eb fe")
                && dump.contains("version=5")
                && dump.contains("sites (1, showing 1)")
                && dump.contains("relocs (1, showing 1)")
                && dump.contains("d503201f d4000021"),
            "{dump}"
        );
        // Truncated/empty & malformed bounds must never panic.
        let empty = super::format_refused("empty", 0, false, false, &[], &[]);
        assert!(empty.contains("x86 (0 bytes):") && empty.contains("truncated (0 bytes"), "{empty}");
        let long_src = vec![0x90u8; 300];
        let trunc_long = super::format_refused("short", 0x2000, true, false, &long_src, &[1, 2, 3]);
        assert!(trunc_long.contains("x86 (300 bytes):") && trunc_long.contains("... (+44 bytes)"), "{trunc_long}");
        let mut bad = obj.clone();
        h.sites_count = u32::MAX;
        h.relocs_count = u32::MAX;
        h.code_offset += 1;
        h.guest_bytes = 999;
        unsafe { std::ptr::write_unaligned(bad.as_mut_ptr().cast(), h); }
        let malformed = super::format_refused("corrupt", 0x3000, false, false, &long_src, &bad);
        assert!(
            malformed.contains("... (+44 bytes)")
                && malformed.contains("sites: out of bounds")
                && malformed.contains("relocs: out of bounds")
                && malformed.contains("arm64: invalid code slice"),
            "{malformed}"
        );
    }

    /// Every object in `$NATEMU_ADMIT_CORPUS` is admitted ([`super::corpus`], as CPL-0 requests); prints the admission
    /// time per block. `cargo test --release -p natemu-host corpus -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn corpus() {
        let dir = std::env::var("NATEMU_ADMIT_CORPUS").expect("NATEMU_ADMIT_CORPUS");
        let (summary, refused) = super::corpus(std::path::Path::new(&dir), true);
        println!("{summary}");
        assert!(refused.is_empty(), "{}", refused.join("\n"));
    }
}
