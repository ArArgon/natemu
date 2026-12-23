//! The presented CPU's architectural answers (`crate::cpu_profile`, generated from `tools/models/cpu_profile.json`):
//! CPUID with its dynamic fields, and the MSR checks the resident's RDMSR/WRMSR transactions apply. Pure functions of
//! the profile and the vCPU's state; the resident owns the side effects. The tests replay `cpu_profile.py`'s answers
//! (`cpu_profile::vectors`), so this module and the Python judge cannot drift apart.
use crate::cpu_profile::{self as profile, Msr, access, rule};

pub const MSR_TSC: u32 = 0x10;
pub const MSR_APIC_BASE: u32 = 0x1b;
pub const MSR_FEATURE_CONTROL: u32 = 0x3a;
pub const MSR_TSC_ADJUST: u32 = 0x3b;
pub const MSR_MCG_CAP: u32 = 0x179;
pub const MSR_MCG_STATUS: u32 = 0x17a;
pub const MSR_SYSENTER_CS: u32 = 0x174;
pub const MSR_SYSENTER_ESP: u32 = 0x175;
pub const MSR_SYSENTER_EIP: u32 = 0x176;
pub const MSR_UCODE_REV: u32 = 0x8b;
pub const MSR_ARCH_CAPABILITIES: u32 = 0x10a;
pub const MSR_MISC_ENABLE: u32 = 0x1a0;
pub const MSR_PAT: u32 = 0x277;
pub const MSR_MTRR_DEF_TYPE: u32 = 0x2ff;
pub const MSR_EFER: u32 = 0xc000_0080;
pub const MSR_STAR: u32 = 0xc000_0081;
pub const MSR_LSTAR: u32 = 0xc000_0082;
pub const MSR_FMASK: u32 = 0xc000_0084;
pub const MSR_FS_BASE: u32 = 0xc000_0100;
pub const MSR_GS_BASE: u32 = 0xc000_0101;
pub const MSR_KERNEL_GS_BASE: u32 = 0xc000_0102;
pub const MSR_TSC_AUX: u32 = 0xc000_0103;
/// Hyper-V TLFS synthetic MSRs (handled in `runtime::execution::hv`).
pub const MSR_HV_GUEST_OS_ID: u32 = 0x4000_0000;
pub const MSR_HV_HYPERCALL: u32 = 0x4000_0001;
pub const MSR_HV_VP_INDEX: u32 = 0x4000_0002;
pub const MSR_HV_TIME_REF_COUNT: u32 = 0x4000_0020;
pub const MSR_HV_REFERENCE_TSC: u32 = 0x4000_0021;
pub const MSR_HV_TSC_FREQUENCY: u32 = 0x4000_0022;
pub const MSR_HV_APIC_FREQUENCY: u32 = 0x4000_0023;
pub const MSR_HV_EOI: u32 = 0x4000_0070;
pub const MSR_HV_ICR: u32 = 0x4000_0071;
pub const MSR_HV_TPR: u32 = 0x4000_0072;
pub const MSR_HV_VP_ASSIST_PAGE: u32 = 0x4000_0073;
pub const MSR_HV_SCONTROL: u32 = 0x4000_0080;
pub const MSR_HV_SVERSION: u32 = 0x4000_0081;
pub const MSR_HV_SIEFP: u32 = 0x4000_0082;
pub const MSR_HV_SIMP: u32 = 0x4000_0083;
pub const MSR_HV_EOM: u32 = 0x4000_0084;
pub const MSR_HV_SINT0: u32 = 0x4000_0090;
pub const MSR_HV_SINT15: u32 = 0x4000_009f;
pub const MSR_HV_STIMER0_CONFIG: u32 = 0x4000_00b0;
pub const MSR_HV_STIMER3_COUNT: u32 = 0x4000_00b7;
/// Hyper-V reference time base: 10 MHz (100 ns ticks).
pub const HV_REF_HZ: u64 = 10_000_000;
/// `ceil((10_000_000 << 64) / TSC_HZ)` so `((tsc * HV_TSC_SCALE) >> 64)` hits exact 10 MHz ticks at 1 GHz.
pub const HV_TSC_SCALE: u64 =
    ((((HV_REF_HZ as u128) << 64) + (profile::TSC_HZ as u128) - 1) / (profile::TSC_HZ as u128))
        as u64;
/// Hypercall page stub: `ud2; ret`. At CPL 0 when RIP translates to the hypercall page, `system::UD` dispatches the
/// hypercall and advances RIP past `ud2` onto `ret`; outside that, it faults #UD cleanly with zero `fexc` changes.
pub const HV_HYPERCALL_STUB: [u8; 3] = [0x0f, 0x0b, 0xc3];

pub const HVCALL_FLUSH_VIRTUAL_ADDRESS_SPACE: u16 = 0x0002;
pub const HVCALL_FLUSH_VIRTUAL_ADDRESS_LIST: u16 = 0x0003;
pub const HVCALL_NOTIFY_LONG_SPIN_WAIT: u16 = 0x0008;
pub const HVCALL_SEND_IPI: u16 = 0x000b;

pub const HV_STATUS_SUCCESS: u64 = 0;
pub const HV_STATUS_INVALID_HYPERCALL_CODE: u64 = 2;
pub const HV_STATUS_INVALID_HYPERCALL_INPUT: u64 = 3;
pub const HV_STATUS_INVALID_ALIGNMENT: u64 = 4;
pub const HV_STATUS_INVALID_PARAMETER: u64 = 5;

pub const HV_FLUSH_ALL_PROCESSORS: u64 = 1 << 0;
pub const HV_FLUSH_ALL_VIRTUAL_ADDRESS_SPACES: u64 = 1 << 1;
pub const HV_FLUSH_NON_GLOBAL_MAPPINGS_ONLY: u64 = 1 << 2;
pub const HV_FLUSH_USE_EXTENDED_RANGE_FORMAT: u64 = 1 << 3;

/// Hyper-V 100 ns partition reference count from a 1 GHz guest TSC value (`HV_TSC_SCALE`).
pub const fn hv_ref_time(tsc: u64) -> u64 {
    (((tsc as u128) * (HV_TSC_SCALE as u128)) >> 64) as u64
}
/// The per-vCPU MSR values, one per [`profile::MSRS`] entry (the x2APIC range's slot and EFER's are unused: the LAPIC
/// owner's, and `Cpu::efer`; TSC's holds the offset added to the common count).
pub type Msrs = [u64; profile::MSRS.len()];

/// The variable and fixed MTRRs and MTRR_DEF_TYPE (SDM Vol.3 11.11): a write changes memory types.
pub fn is_mtrr(index: u32) -> bool {
    matches!(index, 0x200..=0x20f | 0x250 | 0x258 | 0x259 | 0x268..=0x26f | MSR_MTRR_DEF_TYPE)
}

/// The slot of MSR `index` (ECX) in [`profile::MSRS`]; `None`: not in the profile (#GP(0)).
pub const fn msr(index: u32) -> Option<usize> {
    let mut i = 0;
    while i < profile::MSRS.len() {
        if profile::MSRS[i].index <= index && index <= profile::MSRS[i].last {
            return Some(i);
        }
        i += 1;
    }
    None
}
const fn slot(index: u32) -> usize {
    match msr(index) {
        Some(i) => i,
        None => panic!("not in the profile"),
    }
}

/// M2: memory-type encodings (SDM Vol.3 Table 14-8 "Memory Types That Can Be Encoded in MTRRs" and Table 14-10 "... With
/// PAT"; UC- only in the PAT). WRMSR refuses every other encoding (#GP, [`write_ok`]), so the MSRs hold only these.
pub mod memory_type {
    pub const UC: u8 = 0;
    pub const WC: u8 = 1;
    pub const WT: u8 = 4;
    pub const WP: u8 = 5;
    pub const WB: u8 = 6;
    pub const UC_MINUS: u8 = 7;
}
use memory_type::*;
const MTRRCAP: u32 = 0xfe;
/// Variable ranges (IA32_MTRRCAP.VCNT; MTRRCAP is read-only, so the profile's value) and their PHYSBASE/PHYSMASK slots.
const VCNT: usize = (profile::MSRS[slot(MTRRCAP)].reset & 0xff) as usize;
const VARIABLE: [usize; 2 * VCNT] = {
    let mut out = [0; 2 * VCNT];
    let mut n = 0;
    while n < 2 * VCNT {
        out[n] = slot(0x200 + n as u32);
        n += 1;
    }
    out
};
/// The fixed-range MTRRs (SDM Vol.3 Table 14-9): FIX64K_00000, FIX16K_80000, FIX16K_A0000, FIX4K_C0000 ..= FIX4K_F8000.
const FIXED: [usize; 11] = {
    let mut out = [
        slot(0x250),
        slot(0x258),
        slot(0x259),
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
    ];
    let mut k = 0;
    while k < 8 {
        out[3 + k] = slot(0x268 + k as u32);
        k += 1;
    }
    out
};
const _: () = assert!(
    profile::MSRS[slot(MTRRCAP)].reset >> 8 & 1 != 0,
    "fixed ranges advertised"
);

/// The MTRRs' memory type of guest-physical `gpa` (SDM Vol.3 14.11.4.1 "MTRR Precedences"): all UC while
/// IA32_MTRR_DEF_TYPE.E is clear; below 1 MiB with FE set, the fixed range's field (14.11.2.2, Table 14-9); else the
/// matching variable ranges (`gpa & PhysMask == PhysBase & PhysMask` with V set, 14.11.2.3): one, or several of one type,
/// gives that type, any UC among them UC, WT with WB WT; with none, the default type. Other overlaps are undefined in the
/// SDM; natemu takes UC for them (the strongest: an access there is then strongly ordered, M2 addendum 2).
pub fn mtrr_type(m: &Msrs, gpa: u64) -> u8 {
    let def = m[const { slot(MSR_MTRR_DEF_TYPE) }];
    if def >> 11 & 1 == 0 {
        return UC;
    }
    if def >> 10 & 1 != 0 && gpa < 0x10_0000 {
        let (k, field) = match gpa {
            ..0x8_0000 => (0, gpa >> 16),
            ..0xc_0000 => (1 + ((gpa - 0x8_0000) >> 17), gpa >> 14 & 7),
            _ => (3 + ((gpa - 0xc_0000) >> 15), gpa >> 12 & 7),
        };
        return (m[FIXED[k as usize]] >> (8 * field)) as u8;
    }
    let mut found = None;
    for n in 0..VCNT {
        let (base, mask) = (m[VARIABLE[2 * n]], m[VARIABLE[2 * n + 1]]);
        let range = mask & crate::paging::PA_MASK;
        if mask >> 11 & 1 == 0 || gpa & range != base & range {
            continue;
        }
        let t = base as u8;
        found = Some(match found {
            None => t,
            Some(f) if f == t => t,
            Some(f) if f == UC || t == UC => UC,
            Some(WT | WB) if matches!(t, WT | WB) => WT,
            Some(_) => UC,
        });
    }
    found.unwrap_or(def as u8)
}
/// [lo, hi) as power-of-two sized, size-aligned blocks (what one variable pair describes), appended to `out` with type
/// `t` from `n`; the count after, or `None` past [`VCNT`] pairs. `cpu_profile.py`'s `uc_pairs`.
fn blocks(
    out: &mut [(u64, u64, u64); VCNT],
    mut n: usize,
    mut lo: u64,
    hi: u64,
    t: u64,
) -> Option<usize> {
    while lo < hi {
        let mut size = 1u64 << (63 - (hi - lo).leading_zeros());
        while lo % size != 0 {
            size >>= 1;
        }
        *out.get_mut(n)? = (lo, size, t);
        (n, lo) = (n + 1, lo + size);
    }
    Some(n)
}
/// The virtual firmware's variable MTRRs and default type for guest RAM [0, `ram`) (M1: a 2 MiB multiple up to 3 GiB),
/// written over [`reset_msrs`]' state, which is this for the profile's L = 2 GiB: `cpu_profile.py`'s `mtrr_state(ram)`
/// (the generated vectors check it). Default type WB with [ram, 4 GiB) in UC pairs; when they need more than [`VCNT`]
/// pairs, default type UC with [0, ram) in WB pairs: the fewer of its power-of-two blocks or one block to the next power
/// of two with the rest carved out in UC pairs (UC wins an overlap, SDM Vol.3 14.11.4.1). Every RAM page is then WB by
/// the MTRRs and every other address below 4 GiB UC.
pub fn firmware_mtrrs(m: &mut Msrs, ram: u64) {
    let mut pairs = [(0, 0, 0); VCNT];
    let def = profile::MTRR_INITIAL
        .iter()
        .find(|e| e.0 == MSR_MTRR_DEF_TYPE)
        .unwrap()
        .1;
    let (def, n) = match blocks(&mut pairs, 0, ram, 1 << 32, UC as u64) {
        Some(n) => (def, n),
        None => {
            let mut direct = [(0, 0, 0); VCNT];
            let d = blocks(&mut direct, 0, 0, ram, WB as u64);
            let top = ram.next_power_of_two();
            let mut carved = [(0, 0, 0); VCNT];
            carved[0] = (0, top, WB as u64);
            let c = blocks(&mut carved, 1, ram, top, UC as u64);
            let (chosen, n) = match (d, c) {
                (Some(d), Some(c)) if c < d => (carved, c),
                (Some(d), _) => (direct, d),
                (None, Some(c)) => (carved, c),
                (None, None) => panic!("RAM of {ram:#x} needs more than {VCNT} variable MTRRs"),
            };
            pairs = chosen;
            (def & !0xff, n)
        }
    };
    m[const { slot(MSR_MTRR_DEF_TYPE) }] = def;
    for (k, &(base, size, t)) in pairs.iter().enumerate() {
        let used = k < n;
        m[VARIABLE[2 * k]] = if used { base | t } else { 0 };
        m[VARIABLE[2 * k + 1]] = if used {
            !(size - 1) & crate::paging::PA_MASK | 1 << 11
        } else {
            0
        };
    }
}
/// True when `mtrr_type(m, gpa)` is constant across every 2 MiB-aligned region `[r, r + 2 MiB)` for `gpa >= 0x10_0000`:
/// either MTRRs are disabled (`E == 0`) or no enabled variable range has mask bits 20:12 set.
pub fn mtrrs_2m_uniform(m: &Msrs) -> bool {
    let def = m[const { slot(MSR_MTRR_DEF_TYPE) }];
    if def >> 11 & 1 == 0 {
        return true;
    }
    for n in 0..VCNT {
        let mask = m[VARIABLE[2 * n + 1]];
        if mask >> 11 & 1 != 0 && (mask & crate::paging::PA_MASK & 0x1f_f000) != 0 {
            return false;
        }
    }
    true
}
/// The effective memory type of an MTRR type and a PAT entry (SDM Vol.3 Table 14-7, normal caching: CR0.CD and NW clear;
/// with CD set the processor stops filling its caches but the table's types and orderings stay, Table 14-5).
pub fn effective_type(mtrr: u8, pat: u8) -> u8 {
    match (mtrr, pat) {
        (_, UC) => UC,
        (_, WC) => WC,
        (UC, _) => UC,
        (WC, UC_MINUS | WB) => WC,
        (WC, _) => UC,
        (WT | WB, UC_MINUS) => UC,
        (WT, WT | WB) => WT,
        (WT, WP) => WP,
        (WB, t) => t,
        (WP, UC_MINUS) => WC,
        (WP, WT) => WT,
        (WP, _) => WP,
        _ => UC,
    }
}
/// The effective memory type of a guest-physical page that a leaf with PAT index `pat` (paging `Translation::pat`) maps:
/// the PAT entry it selects (IA32_PAT bits 8i+2:8i, Table 14-11) combined with the MTRRs' type of `gpa` (Table 14-7). M2:
/// WB, WT, WP and WC RAM run natively, UC RAM one access at a time between full barriers (owner decision, November 2:
/// strong ordering), and a device page goes to its device whatever its type; the resident counts data shadows by this type
/// (`cache::Control::memory_types`).
/// [`memory_type`] using an already-resolved MTRR type `mtrr` for `gpa`.
#[inline(always)]
pub fn memory_type_with_mtrr(m: &Msrs, mtrr: u8, pat: u8) -> u8 {
    effective_type(
        mtrr,
        (m[const { slot(MSR_PAT) }] >> (8 * (pat & 7))) as u8 & 7,
    )
}
pub fn memory_type(m: &Msrs, gpa: u64, pat: u8) -> u8 {
    memory_type_with_mtrr(m, mtrr_type(m, gpa), pat)
}
/// Fault-around plan chunk 1 (3.3 item 6, 3.7): whether a demand READ installs its shadow writable. Yes when the walk grants the write
/// (`walk_writable`: every level's R/W, and WP and CPL as the write rule of the walk has them), the leaf's D is already set (a TLB entry
/// filled by a read carries the entry's permissions, and a write through one with D = 1 changes nothing, SDM Vol.3 4.8), the page is
/// WB or WC memory (never UC, WT or WP: writes there run alone), and no vCPU holds translations from the frame. The read-side
/// protocol: `translated` first; if it holds, read-only and NO writable bit (nothing is written here, so `code_written` is never
/// called for a read); else `mark_writable` (the writable bit, before the marks are read again, as `mark` expects), then `translated`
/// again: a peer that marked the frame in between leaves the shadow read-only (the bit stays set, which is conservative).
pub fn writable_on_read(
    enabled: bool,
    walk_writable: bool,
    dirty: bool,
    kind: u8,
    mut translated: impl FnMut() -> bool,
    mut mark_writable: impl FnMut(),
) -> bool {
    if !(enabled && walk_writable && dirty && matches!(kind, WB | WC)) || translated() {
        return false;
    }
    mark_writable();
    !translated()
}
/// RDMSR is allowed. The x2APIC range's entry is not (`owned-by-LAPIC`): the resident's local APIC answers 0x800-0x8ff
/// before the profile is consulted (X3).
pub fn read_ok(m: &Msr) -> bool {
    matches!(m.access, access::RO | access::RW)
}
/// WRMSR of `value` is allowed (else #GP(0)), with `cr0`/`efer` the current values (EFER.LME may not change while
/// CR0.PG = 1). The order and the checks are `cpu_profile.py`'s `msr_write_ok`.
pub fn write_ok(m: &Msr, value: u64, cr0: u64, efer: u64) -> bool {
    if m.access != access::RW || value & !m.writable != 0 {
        return false;
    }
    let has = |r: u8| m.rules & r != 0;
    let mtrr_type = |t: u64| matches!(t, 0 | 1 | 4 | 5 | 6); // UC WC WT WP WB (SDM Vol.3 11.11.2.1)
    let bytes = |ok: &dyn Fn(u64) -> bool| (0..8).all(|k| ok(value >> (8 * k) & 0xff));
    !(has(rule::EFER) && cr0 >> 31 & 1 != 0 && (value ^ efer) >> 8 & 1 != 0
        || has(rule::CANONICAL) && !canonical(value)
        || has(rule::MTRR_TYPE_LOW_BYTE) && !mtrr_type(value & 0xff)
        || has(rule::MTRR_TYPE_ALL_BYTES) && !bytes(&mtrr_type)
        || has(rule::PAT_TYPE_ALL_BYTES) && !bytes(&|t| mtrr_type(t) || t == 7) // and UC- (11.12.2)
        || has(rule::APIC_BASE_EXTD_NEEDS_EN) && value >> 10 & 1 != 0 && value >> 11 & 1 == 0)
}
/// A WRMSR of the TSC or of IA32_TSC_ADJUST (`index`, already accepted by [`write_ok`]) of `value`, with `now` the vCPU's TSC
/// before it, `offset` the TSC slot (what the vCPU adds to the common count) and `adjust` IA32_TSC_ADJUST: the slots' values
/// after it. SDM Vol.3 17.17.3: a write adding X to the TSC adds X to IA32_TSC_ADJUST, and a write adding X to
/// IA32_TSC_ADJUST adds X to the TSC, so TSC - IA32_TSC_ADJUST (the count since reset) runs on unchanged by either.
pub const fn tsc_write(index: u32, value: u64, now: u64, offset: u64, adjust: u64) -> (u64, u64) {
    let delta = if index == MSR_TSC_ADJUST {
        value.wrapping_sub(adjust)
    } else {
        value.wrapping_sub(now)
    };
    (offset.wrapping_add(delta), adjust.wrapping_add(delta))
}
/// A register locked by its bit 0 (`rule::LOCK_BIT0`: IA32_FEATURE_CONTROL) holding `current` with that bit set: every WRMSR is
/// #GP(0) whatever [`write_ok`] says of the value (SDM Vol.4 Table 2-2 3AH bit 0), until the next power-on.
pub const fn locked(m: &Msr, current: u64) -> bool {
    m.rules & rule::LOCK_BIT0 != 0 && current & 1 != 0
}
/// Canonical for the profile's linear-address width.
pub fn canonical(v: u64) -> bool {
    let shift = 64 - profile::MAXLINADDR;
    ((v << shift) as i64 >> shift) as u64 == v
}
/// IA32_MISC_ENABLE after an accepted write: the committed bits from `value`, the rest at reset (CPU 17).
pub fn misc_enable_after_write(value: u64) -> u64 {
    let reset = profile::MSRS[msr(MSR_MISC_ENABLE).unwrap()].reset;
    value & profile::MISC_ENABLE_COMMITTED | reset & !profile::MISC_ENABLE_COMMITTED
}
/// IA32_ARCH_CAPABILITIES as this host presents it (`cpu_profile.json`, its entry's per-bit reasons): the profile's
/// always-on value, plus RDCL_NO when `rdcl_no` holds. The caller (host `set_cpu`) passes the coupling the owner set
/// (November 5): the speculation-barrier switch is on AND the host reports FEAT_CSV3, so RDCL_NO is advertised only when
/// the page-walk barriers that make it true are running (PCID plan P1).
pub const fn arch_capabilities(rdcl_no: bool) -> u64 {
    profile::MSRS[slot(MSR_ARCH_CAPABILITIES)].reset
        | if rdcl_no {
            profile::ARCH_CAPABILITIES_CSV3
        } else {
            0
        }
}
/// A vCPU's MSRs after reset (vCPU 0 is the BSP) with the virtual firmware's state applied: its MTRRs
/// ([`profile::MTRR_INITIAL`]) and the other registers it leaves ([`profile::FIRMWARE`]: IA32_FEATURE_CONTROL locked).
pub const fn reset_msrs(bsp: bool) -> Msrs {
    let mut out = power_on_msrs(bsp);
    let mut i = 0;
    while i < out.len() {
        let mut k = 0;
        while k < profile::MTRR_INITIAL.len() {
            if profile::MTRR_INITIAL[k].0 == profile::MSRS[i].index {
                out[i] = profile::MTRR_INITIAL[k].1;
            }
            k += 1;
        }
        k = 0;
        while k < profile::FIRMWARE.len() {
            if profile::FIRMWARE[k].0 == profile::MSRS[i].index {
                out[i] = profile::FIRMWARE[k].1;
            }
            k += 1;
        }
        i += 1;
    }
    out
}
/// A vCPU's MSRs at power-on and RESET (vCPU 0 is the BSP: IA32_APIC_BASE's BSP flag), before any firmware: every MSR at
/// the profile's reset value, so the fixed and variable MTRRs are disabled (IA32_MTRR_DEF_TYPE 0, SDM Vol.3 Table 12-1)
/// and all RAM is UC by the MTRRs ([`mtrr_type`]); the TSC slot is the offset the host sets. INIT changes none of these
/// ([`crate::power_on`]).
pub const fn power_on_msrs(bsp: bool) -> Msrs {
    let mut out = [0; profile::MSRS.len()];
    let mut i = 0;
    while i < out.len() {
        let m = &profile::MSRS[i];
        out[i] = if m.index == MSR_APIC_BASE && bsp {
            profile::APIC_BASE_BSP_RESET
        } else {
            m.reset
        };
        i += 1;
    }
    out
}

/// [`HostCpu::flags`]: hide Hyper-V CPUID leaves (`0x40000000..=0x40000005`), clear `CPUID.1.ECX[31]`, and refuse
/// Hyper-V synthetic MSRs / hypercalls (`machine.hyperv = false`).
pub const HOST_CPU_NO_HYPERV: u32 = 1 << 0;

/// Optional host CPU identity overrides passed from host to resident (zero-init = disabled: static profile).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct HostCpu {
    /// Nonzero when overriding CPUID `0x80000002..=0x80000004` (at most 47 printable ASCII bytes + NUL padding).
    pub brand: [u8; 48],
    /// CPUID leaf `0x16` processor base frequency in MHz (`0`: leaf `0x16` absent, `MAX_BASIC_LEAF = 0x15`).
    pub base_mhz: u32,
    /// CPUID leaf `0x16` maximum frequency in MHz.
    pub max_mhz: u32,
    /// CPUID leaf `0x16` bus (reference) frequency in MHz (e.g. `100`).
    pub bus_mhz: u32,
    /// L1 data cache size in KiB (`0`: static profile caches).
    pub l1d_kib: u32,
    /// L1 instruction cache size in KiB (`0`: static profile caches).
    pub l1i_kib: u32,
    /// L2 unified cache size in KiB (`0`: static profile caches).
    pub l2_kib: u32,
    /// L3 unified cache size in KiB (`0`: no L3 when L1/L2 are overridden; L2 is then shared across vCPUs).
    pub l3_kib: u32,
    /// Partition-wide CPUID/MSR feature flags (`HOST_CPU_*`; `0` keeps the static profile defaults).
    pub flags: u32,
}

impl Default for HostCpu {
    fn default() -> Self {
        Self::NONE
    }
}

impl HostCpu {
    /// All-zero disabled state: `cpuid_with_host` matches the static profile identically.
    pub const NONE: Self = Self {
        brand: [0; 48],
        base_mhz: 0,
        max_mhz: 0,
        bus_mhz: 0,
        l1d_kib: 0,
        l1i_kib: 0,
        l2_kib: 0,
        l3_kib: 0,
        flags: 0,
    };
    pub const fn hyperv_enabled(&self) -> bool {
        self.flags & HOST_CPU_NO_HYPERV == 0
    }
    pub const fn has_brand(&self) -> bool {
        self.brand[0] != 0
    }
    pub const fn has_freq(&self) -> bool {
        self.base_mhz != 0
    }
    pub const fn has_caches(&self) -> bool {
        self.l1d_kib != 0 && self.l1i_kib != 0 && self.l2_kib != 0
    }
}

const _: () = assert!(core::mem::size_of::<HostCpu>() == 80 && core::mem::align_of::<HostCpu>() == 4);

/// Factors `size_kib` KiB of 64-byte cache lines into `(ways, sets)` with `1 <= ways <= 1024`, `sets >= 1`,
/// `ways * sets * 64 == size_kib * 1024`, and power-of-two `sets` whenever the odd factor of the line count fits in
/// `1024` (covering non-power-of-two sizes like 192 KiB -> 6 ways × 512 sets, 12 MiB -> 12 ways × 16384 sets).
pub const fn cache_ways_and_sets(size_kib: u32, target_ways: u32) -> (u32, u32) {
    let lines = (size_kib as u64) * 16; // 1 KiB / 64 B = 16 lines
    if lines == 0 {
        return (1, 1);
    }
    let k = lines.trailing_zeros();
    let odd = lines >> k;
    if odd <= 1024 {
        let mut ways = odd;
        let mut sets = 1u64 << k;
        let target = if target_ways == 0 { 1 } else { target_ways as u64 };
        while ways * 2 <= target && ways * 2 <= 1024 && sets > 1 {
            ways *= 2;
            sets >>= 1;
        }
        while sets > u32::MAX as u64 && ways * 2 <= 1024 {
            ways *= 2;
            sets >>= 1;
        }
        (ways as u32, sets as u32)
    } else if lines <= u32::MAX as u64 {
        (1, lines as u32)
    } else {
        (1024, ((lines + 1023) / 1024) as u32)
    }
}

/// Encodes `(EBX, ECX)` for CPUID leaf `0x4` with 64-byte lines (`LineSize = 63`, `Partitions = 0`).
pub const fn encode_cache_leaf4(size_kib: u32, target_ways: u32) -> (u32, u32) {
    let (ways, sets) = cache_ways_and_sets(size_kib, target_ways);
    let ebx = ((ways - 1) << 22) | 63;
    let ecx = sets - 1;
    (ebx, ecx)
}

/// Encodes `ECX` for CPUID leaf `0x80000006` (L2 size in KiB, SDM Vol.2A Table 3-17 associativity code, 64-byte line).
pub const fn encode_l2_ext(size_kib: u32, ways: u32) -> u32 {
    let assoc = match ways {
        0 => 0x0,
        1 => 0x1,
        2..=3 => 0x2,
        4..=7 => 0x4,
        8..=15 => 0x6,
        16..=31 => 0x8,
        32..=47 => 0xa,
        48..=63 => 0xb,
        64..=95 => 0xc,
        96..=127 => 0xd,
        _ => 0xe,
    };
    let kib = if size_kib > 0xffff { 0xffff } else { size_kib };
    (kib << 16) | (assoc << 12) | 64
}

/// The state CPUID's dynamic fields follow (CPU 16): the vCPU count and number (initial APIC ID = x2APIC ID = vCPU
/// number), CR4 (OSXSAVE), IA32_APIC_BASE (EN), IA32_MISC_ENABLE (bit 22) and XCR0.
#[derive(Clone, Copy, Debug)]
pub struct Dynamic {
    pub vcpus: u64,
    pub vcpu: u64,
    pub cr4: u64,
    pub apic_base: u64,
    pub misc_enable: u64,
    pub xcr0: u64,
}
/// CPUID(EAX = `leaf`, ECX = `sub`) in 64-bit mode with no host overrides: [EAX, EBX, ECX, EDX]. Above the maximum, a
/// basic or extended leaf returns the highest basic leaf's data; holes and subleaves past the last return zero.
pub fn cpuid(leaf: u32, sub: u32, d: &Dynamic) -> [u32; 4] {
    cpuid_with_host(leaf, sub, d, &HostCpu::NONE)
}
/// CPUID(EAX = `leaf`, ECX = `sub`) in 64-bit mode with optional host identity overrides (`host`). Leaf `0x15` (TSC /
/// crystal ratio) and leaf `0x1` `EBX[15:8]` (64-byte CLFLUSH line) are never altered.
pub fn cpuid_with_host(leaf: u32, sub: u32, d: &Dynamic, host: &HostCpu) -> [u32; 4] {
    let max_basic = if d.misc_enable >> 22 & 1 != 0 {
        profile::MAX_BASIC_LEAF_LIMITED
    } else if host.has_freq() {
        profile::MAX_BASIC_LEAF.max(0x16)
    } else {
        profile::MAX_BASIC_LEAF
    };
    let l = match leaf {
        0x4000_0000..=profile::HYPERVISOR_LEAF if host.hyperv_enabled() => leaf,
        0x4000_0000..=0x4fff_ffff => return [0; 4],
        0x8000_0000.. if leaf <= profile::MAX_EXT_LEAF => leaf,
        _ => leaf.min(max_basic),
    };
    if l == 0x16 && host.has_freq() {
        return [
            host.base_mhz & 0xffff,
            host.max_mhz & 0xffff,
            host.bus_mhz & 0xffff,
            0,
        ];
    }
    if host.has_brand() && (0x8000_0002..=0x8000_0004).contains(&l) {
        let base = ((l - 0x8000_0002) as usize) * 16;
        let word = |o: usize| {
            u32::from_le_bytes([
                host.brand[base + o],
                host.brand[base + o + 1],
                host.brand[base + o + 2],
                host.brand[base + o + 3],
            ])
        };
        return [word(0), word(4), word(8), word(12)];
    }
    if host.has_caches() {
        if l == 4 {
            let n = d.vcpus as u32;
            let (kind_level, size_kib, target_ways, shared) = match sub {
                0 => (0x121, host.l1d_kib, 8, false),
                1 => (0x122, host.l1i_kib, 8, false),
                2 => (0x143, host.l2_kib, 16, host.l3_kib == 0),
                3 if host.l3_kib != 0 => (0x163, host.l3_kib, 16, true),
                _ => return [0; 4],
            };
            let (ebx, ecx) = encode_cache_leaf4(size_kib, target_ways);
            let eax = kind_level | ((n - 1) << 26) | if shared { (n - 1) << 14 } else { 0 };
            return [eax, ebx, ecx, 0x1];
        }
        if l == 0x8000_0006 {
            let (ways, _) = cache_ways_and_sets(host.l2_kib, 16);
            return [0, 0, encode_l2_ext(host.l2_kib, ways), 0];
        }
    }
    let find = |s: u32| {
        profile::CPUID
            .iter()
            .find(|e| e.0 == l && e.1 == s)
            .map(|e| e.2)
    };
    let Some([mut eax, mut ebx, mut ecx, mut edx]) = find(profile::ANY)
        .or_else(|| find(sub))
        .or_else(|| if l == 0xb && sub >= 2 { find(2) } else { None })
    else {
        return [0; 4];
    };
    let (n, bit) = (d.vcpus as u32, |v: u64, b: u32| (v >> b & 1) as u32);
    match l {
        0 => eax = max_basic,
        1 => {
            ebx = ebx & 0xffff | (d.vcpu as u32 & 0xff) << 24 | (n & 0xff) << 16;
            ecx |= bit(d.cr4, 18) << 27;
            if !host.hyperv_enabled() {
                ecx &= !(1 << 31);
            }
            edx |= bit(d.apic_base, 11) << 9 | u32::from(n > 1) << 28;
        }
        // The terminator (cache type 0, EAX[4:0] = 0) stays all zeros (SDM Vol.2A CPUID leaf 4).
        4 if eax & 31 != 0 => eax |= (n - 1) << 26 | if sub == 3 { (n - 1) << 14 } else { 0 },
        0xb => {
            edx = d.vcpu as u32;
            if sub == 1 {
                (eax, ebx) = (32 - (n - 1).leading_zeros(), n);
            }
            if sub >= 2 {
                ecx = sub & 0xff;
            }
        }
        // 0xD.1 EBX with XSAVEC and no XSAVES (EAX = 3): XSAVEC's area size for XCR0, the standard one (SDM Vol.1 13.2).
        0xd if sub == 0 || (sub == 1 && eax & 2 != 0) => {
            ebx = if d.xcr0 & 4 != 0 { 832 } else { 576 }
        }
        0x8000_0001 => edx |= 1 << 11, // SYSCALL: 64-bit mode
        _ => {}
    }
    [eax, ebx, ecx, edx]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu_profile::vectors as v;

    #[test]
    fn cpuid_matches_the_model() {
        for &(leaf, sub, vcpus, vcpu, cr4, en, misc_enable, xcr0, want) in v::CPUID.iter() {
            let d = Dynamic {
                vcpus,
                vcpu,
                cr4,
                apic_base: if en { 0xfee0_0800 } else { 0xfee0_0000 },
                misc_enable,
                xcr0,
            };
            assert_eq!(cpuid(leaf, sub, &d), want, "leaf {leaf:#x}.{sub} {d:?}");
        }
    }

    #[test]
    fn msr_checks_match_the_model() {
        for &(index, read, writes) in v::MSR.iter() {
            let m = msr(index).map(|i| profile::MSRS[i]);
            assert_eq!(m.is_some_and(|m| read_ok(&m)), read, "rdmsr {index:#x}");
            for (k, &value) in v::VALUES.iter().enumerate() {
                let ok = m.is_some_and(|m| write_ok(&m, value, v::CR0, v::EFER));
                assert_eq!(ok, writes >> k & 1 != 0, "wrmsr {index:#x} <- {value:#x}");
            }
        }
        for &(value, after) in v::MISC_ENABLE.iter() {
            assert_eq!(misc_enable_after_write(value), after, "{value:#x}");
        }
    }

    /// M2: SDM Vol.3 Table 14-7, transcribed row by row (MTRR type, PAT entry, effective type).
    #[test]
    fn effective_type_is_table_14_7() {
        const TABLE: [(u8, [u8; 6]); 5] = [
            // PAT entry:  UC  UC-        WC  WT  WB  WP
            (UC, [UC, UC, WC, UC, UC, UC]),
            (WC, [UC, WC, WC, UC, WC, UC]),
            (WT, [UC, UC, WC, WT, WT, WP]),
            (WB, [UC, UC, WC, WT, WB, WP]),
            (WP, [UC, WC, WC, WT, WP, WP]),
        ];
        for (mtrr, row) in TABLE {
            for (pat, want) in [UC, UC_MINUS, WC, WT, WB, WP].into_iter().zip(row) {
                assert_eq!(effective_type(mtrr, pat), want, "MTRR {mtrr} PAT {pat}");
            }
        }
    }

    /// M2: the MTRR precedences (SDM Vol.3 14.11.4.1) and the PAT entry selected by index (Table 14-11).
    #[test]
    fn memory_types_follow_the_mtrrs_and_the_pat() {
        let mut m = reset_msrs(true);
        let set = |m: &mut Msrs, index: u32, v: u64| {
            assert!(
                write_ok(&profile::MSRS[slot(index)], v, 0x8000_0011, 0xd00),
                "{index:#x} <- {v:#x}"
            );
            m[slot(index)] = v;
        };
        // The firmware state (`profile::MTRR_INITIAL`): fixed 0-0x9ffff WB, 0xa0000-0xfffff UC; 2-4 GiB UC; default WB.
        let t = |m: &Msrs, gpa| mtrr_type(m, gpa);
        assert_eq!(
            [
                0,
                0x9_f000,
                0xa_0000,
                0xf_f000,
                0x10_0000,
                0x7fff_f000,
                0x8000_0000,
                0xffff_f000,
                0x1_0000_0000
            ]
            .map(|g| t(&m, g)),
            [WB, WB, UC, UC, WB, WB, UC, UC, WB]
        );
        // The reset PAT (Table 14-12): WB WT UC- UC WB WT UC- UC; under WB the index selects WB WT UC UC (UC- -> UC).
        assert_eq!(
            core::array::from_fn::<u8, 8, _>(|i| memory_type(&m, 0x10_0000, i as u8)),
            [WB, WT, UC, UC, WB, WT, UC, UC]
        );
        // Linux's PAT (WB WC UC- UC WB WP UC- WT): under the UC range at 2 GiB, WC stays WC and the rest is UC.
        set(&mut m, MSR_PAT, 0x0407_0506_0007_0106);
        assert_eq!(
            core::array::from_fn::<u8, 8, _>(|i| memory_type(&m, 0x10_0000, i as u8)),
            [WB, WC, UC, UC, WB, WP, UC, WT]
        );
        assert_eq!(
            core::array::from_fn::<u8, 8, _>(|i| memory_type(&m, 0x8000_0000, i as u8)),
            [UC, WC, UC, UC, UC, UC, UC, UC]
        );
        // Every fixed-range field: register k's byte j covers its own sub-range (Table 14-9).
        let fixed = [
            (0x250, 0u64, 0x1_0000u64),
            (0x258, 0x8_0000, 0x4000),
            (0x259, 0xa_0000, 0x4000),
        ]
        .into_iter()
        .chain((0..8).map(|k| (0x268 + k, 0xc_0000 + 0x8000 * k as u64, 0x1000)));
        for (index, start, size) in fixed {
            let types = [UC, WC, WT, WP, WB, WC, WT, UC];
            set(&mut m, index, u64::from_le_bytes(types));
            for (j, &want) in types.iter().enumerate() {
                for gpa in [start + size * j as u64, start + size * (j as u64 + 1) - 1] {
                    assert_eq!(t(&m, gpa), want, "{index:#x} {gpa:#x}");
                }
            }
        }
        // FE clear: the fixed ranges are off, the variable ranges and the default apply below 1 MiB too.
        set(&mut m, MSR_MTRR_DEF_TYPE, 0x806);
        assert_eq!(t(&m, 0xa_0000), WB);
        set(&mut m, 0x20e, 0x5); // range 7: 0-1 MiB WP
        set(&mut m, 0x20f, 0xff_fff0_0800);
        assert_eq!(t(&m, 0xa_0000), WP);
        // Overlaps: identical types; UC wins; WT with WB is WT; a range with V clear is ignored.
        set(&mut m, 0x202, 0x4000_0006); // range 1: 1 GiB at 1 GiB, WB
        set(&mut m, 0x203, 0xff_c000_0800);
        set(&mut m, 0x204, 0x4000_0004); // range 2: 4 KiB at 1 GiB, WT
        set(&mut m, 0x205, 0xff_ffff_f800);
        set(&mut m, 0x206, 0x4000_1000); // range 3: 4 KiB at 1 GiB + 4 KiB, UC
        set(&mut m, 0x207, 0xff_ffff_f800);
        set(&mut m, 0x208, 0x4000_2006); // range 4: 4 KiB at 1 GiB + 8 KiB, WB (identical to range 1)
        set(&mut m, 0x209, 0xff_ffff_f800);
        set(&mut m, 0x20a, 0x4000_3001); // range 5: 4 KiB at 1 GiB + 12 KiB, WC, not valid
        set(&mut m, 0x20b, 0xff_ffff_f000);
        assert_eq!(
            [
                0x4000_0000,
                0x4000_1000,
                0x4000_2000,
                0x4000_3000,
                0x4000_4000,
                0x7fff_f000
            ]
            .map(|g| t(&m, g)),
            [WT, UC, WB, WB, WB, WB]
        );
        // A discontinuous mask (14.11.2.3): bit 30 only, so every address with bit 30 set matches: WC alone; WC with range
        // 1's WB is undefined (natemu: UC); with range 0's UC, UC; bit 30 clear, the default.
        set(&mut m, 0x20b, 0x00_4000_0800);
        assert_eq!(
            [0x1_4000_3000, 0x4000_3000, 0xc000_3000, 0x10_3000].map(|g| t(&m, g)),
            [WC, UC, UC, WB]
        );
        // Default type: outside every range.
        set(&mut m, MSR_MTRR_DEF_TYPE, 0x800);
        assert_eq!(t(&m, 0x2_0000_0000), UC);
        // E clear: everything UC (the PAT cannot make it cacheable; WC stays WC, Table 14-7).
        set(&mut m, MSR_MTRR_DEF_TYPE, 0x406);
        assert_eq!(
            [0, 0x10_0000, 0x4000_0000].map(|g| memory_type(&m, g, 0)),
            [UC; 3]
        );
        assert_eq!(memory_type(&m, 0x10_0000, 1), WC);
    }

    /// M2: WRMSR to IA32_PAT and the MTRRs (SDM Vol.3 Tables 14-8, 14-10 and 14.11.2): only the defined encodings in every
    /// type field, no reserved bit; IA32_MTRRCAP is read-only.
    #[test]
    fn memory_type_msrs_refuse_reserved_encodings() {
        let ok = |index: u32, v: u64| write_ok(&profile::MSRS[slot(index)], v, 0x8000_0011, 0xd00);
        for byte in 0..=255u64 {
            let pat = matches!(byte, 0 | 1 | 4 | 5 | 6 | 7);
            let mtrr = matches!(byte, 0 | 1 | 4 | 5 | 6);
            for k in 0..8 {
                let v = 0x0606_0606_0606_0606 & !(0xff << (8 * k)) | byte << (8 * k);
                assert_eq!(ok(MSR_PAT, v), pat, "PAT {v:#x}");
                for fixed in [0x250, 0x258, 0x259, 0x268, 0x26f] {
                    assert_eq!(ok(fixed, v), mtrr, "{fixed:#x} {v:#x}");
                }
            }
            assert_eq!(ok(MSR_MTRR_DEF_TYPE, 0xc00 | byte), mtrr);
            assert_eq!(ok(0x200, 0x8000_0000 | byte), mtrr);
        }
        for bit in 0..64 {
            let b = 1u64 << bit;
            assert_eq!(
                ok(MSR_MTRR_DEF_TYPE, 6 | b),
                matches!(bit, 1 | 2 | 10 | 11),
                "DEF_TYPE bit {bit}"
            );
            assert_eq!(
                ok(0x200, 6 | b),
                matches!(bit, 1 | 2 | 12..=39),
                "PHYSBASE bit {bit}"
            );
            assert_eq!(ok(0x201, b), matches!(bit, 11..=39), "PHYSMASK bit {bit}");
        }
        assert_ne!(profile::MSRS[slot(MTRRCAP)].access, access::RW);
    }

    /// M2 addendum: the firmware's MTRRs follow guest RAM (`cpu_profile.py`'s `mtrr_state(ram)`, as vectors), and for
    /// every RAM size M1 allows (2 MiB multiples to 3 GiB) every RAM page is WB by the MTRRs and every other address
    /// below 4 GiB UC: the legacy hole, [ram, 4 GiB) with the I/O APIC and the local APIC, at 1, 2 and 3 GiB and all others.
    #[test]
    fn firmware_mtrrs_cover_guest_ram() {
        for &(ram, want) in v::MTRR_FOR_RAM.iter() {
            let mut m = reset_msrs(false);
            firmware_mtrrs(&mut m, ram);
            for (index, value) in want {
                assert_eq!(m[slot(index)], value, "RAM {ram:#x}: MSR {index:#x}");
            }
        }
        let mut m = reset_msrs(true);
        firmware_mtrrs(&mut m, 2 << 30);
        assert_eq!(
            m,
            reset_msrs(true),
            "the profile's state is the one for its L = 2 GiB"
        );
        let block = 2u64 << 20;
        for ram in (1..=1536).map(|k| k * block) {
            let mut m = reset_msrs(false);
            firmware_mtrrs(&mut m, ram);
            for page in (0..0xa_0000).step_by(0x1000) {
                assert_eq!(mtrr_type(&m, page), WB, "RAM {ram:#x}: {page:#x}");
            }
            for page in (0xa_0000..0x10_0000).step_by(0x1000) {
                assert_eq!(mtrr_type(&m, page), UC, "RAM {ram:#x}: {page:#x}");
            }
            // Every range is 2 MiB aligned, so each 2 MiB block has one type: its first and last page.
            for start in [0x10_0000]
                .into_iter()
                .chain((block..1 << 32).step_by(block as usize))
            {
                let want = if start < ram { WB } else { UC };
                for gpa in [start, (start | (block - 1)) & !0xfff] {
                    assert_eq!(mtrr_type(&m, gpa), want, "RAM {ram:#x}: {gpa:#x}");
                }
            }
            if [1 << 30, 2 << 30, 3 << 30].contains(&ram) {
                assert_eq!(
                    [ram - 0x1000, ram, 0xfec0_0000, 0xfee0_0000, 0xffff_f000]
                        .map(|g| mtrr_type(&m, g)),
                    [WB, UC, UC, UC, UC]
                );
            }
        }
    }

    /// The registers Windows reads without a fault handler and MCE/MCA (December 2, `cpu_profile.json` sources.WIN), as the
    /// SDM defines them: CPUID.1:EDX MCE (7) and MCA (14) set, CPUID.(7,0):EBX TSC_ADJUST (1) clear; IA32_FEATURE_CONTROL 0 at
    /// power-on, its Lock alone writable, locked with nothing enabled after the virtual firmware (Vol.4 Table 2-2 3AH); IA32_TSC_ADJUST 0 at reset, any value writable;
    /// IA32_MCG_CAP 0 (no bank, Vol.3 15.3.1.1) and read-only; IA32_MCG_STATUS 0, RIPV/EIPV/MCIP writable, LMCE_S and 63:3
    /// reserved (15.3.1.2); MCG_CTL, MCG_EXT_CTL, the banks and their CTL2 absent.
    #[test]
    fn machine_check_and_windows_registers_follow_the_sdm() {
        let d = Dynamic {
            vcpus: 1,
            vcpu: 0,
            cr4: 0,
            apic_base: 0xfee0_0900,
            misc_enable: 0x1801,
            xcr0: 1,
        };
        let edx = cpuid(1, 0, &d)[3];
        assert_eq!((edx >> 7 & 1, edx >> 14 & 1), (1, 1));
        // Windows' KiInitializeProcessor feature mask (bugcheck 0x5D without every bit).
        assert_eq!(edx & 0x789_f3fd, 0x789_f3fd);
        assert_eq!(cpuid(7, 0, &d)[1] >> 1 & 1, 0, "TSC_ADJUST not enumerated");
        assert_ne!(profile::CR4_VALID & 1 << 6, 0, "CR4.MCE");
        let (ap, bsp) = (reset_msrs(false), reset_msrs(true));
        let m = |index| profile::MSRS[slot(index)];
        for (index, reset) in [(MSR_FEATURE_CONTROL, 1), (MSR_TSC_ADJUST, 0), (MSR_MCG_CAP, 0), (MSR_MCG_STATUS, 0)] {
            assert!(read_ok(&m(index)), "{index:#x}");
            assert_eq!((ap[slot(index)], bsp[slot(index)]), (reset, reset), "{index:#x}");
        }
        // IA32_FEATURE_CONTROL: 0 at power-on (a firmware boot), which may then set Lock and nothing else (no VMX, SMX, SGX
        // or LMCE to enable); locked, as the virtual firmware leaves it for every other start, every write is #GP(0).
        let fc = m(MSR_FEATURE_CONTROL);
        for bsp in [false, true] {
            assert_eq!(power_on_msrs(bsp)[slot(MSR_FEATURE_CONTROL)], 0);
        }
        assert!(!locked(&fc, 0) && locked(&fc, 1) && !locked(&m(MSR_MCG_STATUS), 1));
        for bit in 0..64 {
            assert_eq!(write_ok(&fc, 1 << bit, v::CR0, v::EFER), bit == 0, "3AH bit {bit} unlocked");
        }
        for v in [0, 1, 5, 1 << 20] {
            assert!(!write_ok(&m(MSR_MCG_CAP), v, v::CR0, v::EFER), "179H <- {v:#x}");
        }
        for v in [0, 1, 1 << 63, u64::MAX] {
            assert!(write_ok(&m(MSR_TSC_ADJUST), v, v::CR0, v::EFER), "3BH <- {v:#x}");
        }
        for bit in 0..64 {
            assert_eq!(write_ok(&m(MSR_MCG_STATUS), 1 << bit, v::CR0, v::EFER), bit < 3, "17AH bit {bit}");
        }
        for index in [0x17b, 0x280, 0x29f, 0x400, 0x473, 0x4d0] {
            assert!(msr(index).is_none(), "{index:#x} absent");
        }
    }

    /// SDM Vol.3 17.17.3: writing the TSC moves IA32_TSC_ADJUST by the same amount, writing IA32_TSC_ADJUST moves the TSC.
    #[test]
    fn tsc_and_tsc_adjust_move_together() {
        // The common count is 1000, the offset 5: the TSC reads 1005, TSC_ADJUST 0.
        let (count, offset) = (1000u64, 5u64);
        let (o, a) = tsc_write(MSR_TSC, 300, count + offset, offset, 0);
        assert_eq!((count.wrapping_add(o), a), (300, 300u64.wrapping_sub(1005)));
        let (o2, a2) = tsc_write(MSR_TSC_ADJUST, 40, count.wrapping_add(o), o, a);
        assert_eq!((count.wrapping_add(o2), a2), (300u64.wrapping_add(40u64.wrapping_sub(a)), 40));
        // TSC - TSC_ADJUST is the count plus the reset offset whatever was written.
        for (o, a) in [(o, a), (o2, a2)] {
            assert_eq!(count.wrapping_add(o).wrapping_sub(a), count + offset);
        }
        assert_eq!(tsc_write(MSR_TSC_ADJUST, 7, 0, 0, 7), (0, 7), "the same value: nothing moves");
    }

    /// IA32_ARCH_CAPABILITIES (PCID plan P1): read-only (WRMSR #GP for every value), RDCL_NO (bit 0) only with the host's
    /// FEAT_CSV3, the other bits the profile's; CPUID.(7,0):EDX[29] enumerates it, MD_CLEAR (EDX[10]) stays clear.
    #[test]
    fn arch_capabilities_is_read_only_and_rdcl_no_follows_csv3() {
        let m = profile::MSRS[slot(MSR_ARCH_CAPABILITIES)];
        assert!(read_ok(&m));
        for &v in v::VALUES
            .iter()
            .chain(&[0, arch_capabilities(true), arch_capabilities(false)])
        {
            assert!(!write_ok(&m, v, v::CR0, v::EFER), "{v:#x}");
        }
        assert_eq!(arch_capabilities(false) & 1, 0, "no RDCL_NO without CSV3");
        assert_eq!(arch_capabilities(true), arch_capabilities(false) | 1);
        // TAA_NO 8, IF_PSCHANGE_MC_NO 6, SBDR_SSDP_NO 13, FBSDP_NO 14, PSDP_NO 15, GDS_NO 26, RFDS_NO 27, ITS_NO 62.
        assert_eq!(
            arch_capabilities(false),
            [6, 8, 13, 14, 15, 26, 27, 62]
                .iter()
                .map(|b| 1u64 << b)
                .sum::<u64>()
        );
        let d = Dynamic {
            vcpus: 1,
            vcpu: 0,
            cr4: 0,
            apic_base: 0xfee0_0900,
            misc_enable: 0x1801,
            xcr0: 1,
        };
        let edx = cpuid(7, 0, &d)[3];
        assert_eq!((edx >> 29 & 1, edx >> 10 & 1), (1, 0));
    }

    /// Fault-around plan chunk 1: the rule table of `writable_on_read` (switch, walk grant, D, memory type, translated) and the order of
    /// the protocol: `translated` first; a translated frame gets no writable bit and nothing more is asked; otherwise the bit is set,
    /// then `translated` is read again (a peer's mark in between leaves the shadow read-only, the bit set).
    #[test]
    fn writable_on_read_rule_table_and_protocol() {
        for enabled in [false, true] {
            for granted in [false, true] {
                for dirty in [false, true] {
                    for kind in [UC, WC, WT, WP, WB, UC_MINUS] {
                        // `first`, `second`: what `translated` answers at its first and its second call.
                        for (first, second) in [(false, false), (true, false), (false, true)] {
                            let (log, n) = (core::cell::Cell::new(["", "", ""]), core::cell::Cell::new(0));
                            let push = |what| {
                                let mut l = log.get();
                                l[n.get()] = what;
                                log.set(l);
                                n.set(n.get() + 1);
                            };
                            let mut calls = 0;
                            let got = writable_on_read(
                                enabled,
                                granted,
                                dirty,
                                kind,
                                &mut || {
                                    calls += 1;
                                    push("translated");
                                    [first, second][calls.min(2) - 1]
                                },
                                &mut || push("bit"),
                            );
                            let log = log.get();
                            let log = &log[..n.get()];
                            let applies = enabled && granted && dirty && matches!(kind, WB | WC);
                            let want: &[&str] = match (applies, first) {
                                (false, _) => &[],
                                (true, true) => &["translated"],
                                (true, false) => &["translated", "bit", "translated"],
                            };
                            assert_eq!(log, want, "{enabled} {granted} {dirty} {kind} {first} {second}");
                            assert_eq!(got, applies && !first && !second, "{enabled} {granted} {dirty} {kind} {first} {second}");
                        }
                    }
                }
            }
        }
    }
    #[test]
    fn reset_matches_the_model() {
        let (ap, bsp) = (reset_msrs(false), reset_msrs(true));
        for &(index, want_ap, want_bsp) in v::RESET.iter() {
            let i = msr(index).unwrap();
            assert_eq!((ap[i], bsp[i]), (want_ap, want_bsp), "{index:#x}");
        }
        assert_eq!(
            v::RESET.len(),
            profile::MSRS.iter().filter(|m| read_ok(m)).count()
        );
        // CR4: the profile's mask (bits whose CPUID feature is advertised, and MCE: the recorded deviation).
        assert_eq!(profile::CR4_VALID, 0x170ffc); // PCIDE (bit 17) since PCID stage 1
    }
    /// Power-on: the firmware MTRRs are what `reset_msrs` adds; without them every MTRR is 0 (disabled: all RAM UC), the
    /// rest as `reset_msrs`, the BSP flag on vCPU 0 only.
    #[test]
    fn power_on_has_the_mtrrs_disabled() {
        for bsp in [false, true] {
            let (on, fw) = (power_on_msrs(bsp), reset_msrs(bsp));
            for (i, m) in profile::MSRS.iter().enumerate() {
                if is_mtrr(m.index) || m.index == MSR_FEATURE_CONTROL {
                    assert_eq!(on[i], 0, "{:#x}", m.index);
                } else {
                    assert_eq!(on[i], fw[i], "{:#x}", m.index);
                }
            }
            for gpa in [0, 0x7_c000, 0xf_0000, 0x10_0000, 0x7fff_f000, 0xffff_f000] {
                assert_eq!(mtrr_type(&on, gpa), memory_type::UC, "{gpa:#x}");
            }
            assert_eq!(on[msr(MSR_APIC_BASE).unwrap()] >> 8 & 1, u64::from(bsp));
        }
    }
    #[test]
    fn mtrrs_2m_uniform_detects_sub_2m_variable_ranges() {
        let mut m = reset_msrs(true);
        firmware_mtrrs(&mut m, 2 << 30);
        assert!(mtrrs_2m_uniform(&m));
        for gpa in [0x20_0000u64, 0x40_0000, 0x8000_0000] {
            let base_type = mtrr_type(&m, gpa);
            for j in [0u64, 1, 15, 511] {
                assert_eq!(mtrr_type(&m, gpa + 4096 * j), base_type);
            }
        }
        // A 4 KiB variable MTRR inside a 2 MiB region makes the region non-uniform.
        m[VARIABLE[0]] = 0x20_5000 | UC as u64;
        m[VARIABLE[1]] = (!(0xfffu64) & crate::paging::PA_MASK) | (1 << 11);
        assert!(!mtrrs_2m_uniform(&m));
    }
    #[test]
    fn hv_time_scale_and_hypervisor_cpuid() {
        assert_eq!(HV_TSC_SCALE, 0x028f_5c28_f5c2_8f5d);
        assert_eq!(hv_ref_time(0), 0);
        assert_eq!(hv_ref_time(99), 0);
        assert_eq!(hv_ref_time(100), 1);
        assert_eq!(hv_ref_time(1_000_000_000), 10_000_000);
        assert!(hv_ref_time(123_456_789) <= hv_ref_time(123_456_790));
        let d = Dynamic {
            vcpus: 4,
            vcpu: 1,
            cr4: 0,
            apic_base: 0xfee0_0800,
            misc_enable: 0x1801,
            xcr0: 1,
        };
        assert_eq!(cpuid(0x4000_0000, 0, &d), [0x4000_0005, 0x7263_694d, 0x666f_736f, 0x7648_2074]);
        assert_eq!(cpuid(0x4000_0003, 0, &d), [0x0000_0a7e, 0, 0, 0x0008_0100]);
        assert_eq!(cpuid(0x4000_0004, 0, &d), [0x0000_062c, 0x0000_0fff, 0, 0]);
        assert_eq!(cpuid(0x4000_0006, 0, &d), [0; 4]);

        let no_hv = HostCpu { flags: HOST_CPU_NO_HYPERV, ..HostCpu::NONE };
        assert_eq!(cpuid_with_host(1, 0, &d, &no_hv)[2] >> 31, 0);
        for leaf in 0x4000_0000..=0x4000_0006 {
            assert_eq!(cpuid_with_host(leaf, 0, &d, &no_hv), [0; 4], "leaf {leaf:#x}");
        }
    }

    #[test]
    fn cpuid_host_overrides_brand_freq_and_caches() {
        let mut brand = [0u8; 48];
        let s = b"Apple M2 Max (natemu)";
        brand[..s.len()].copy_from_slice(s);
        let host = HostCpu {
            brand,
            base_mhz: 3504,
            max_mhz: 3504,
            bus_mhz: 100,
            l1d_kib: 128,
            l1i_kib: 192,
            l2_kib: 16384,
            l3_kib: 0,
            flags: 0,
        };
        let d = Dynamic {
            vcpus: 4,
            vcpu: 1,
            cr4: 0,
            apic_base: 0xfee0_0800,
            misc_enable: 0x1801,
            xcr0: 1,
        };
        // Leaf 0 exposes 0x16 when freq is set; leaf 1 CLFLUSH line stays 64 B (EBX[15:8] = 8); leaf 0x15 untouched.
        assert_eq!(cpuid_with_host(0, 0, &d, &host)[0], 0x16);
        assert_eq!((cpuid_with_host(1, 0, &d, &host)[1] >> 8) & 0xff, 8);
        assert_eq!(cpuid_with_host(0x15, 0, &d, &host), [3, 125, 24_000_000, 0]);
        assert_eq!(cpuid_with_host(0x16, 0, &d, &host), [3504, 3504, 100, 0]);
        // Out-of-range leaves clamp to max_basic (0x16).
        assert_eq!(cpuid_with_host(0x17, 0, &d, &host), [3504, 3504, 100, 0]);
        assert_eq!(cpuid_with_host(0x8000_0009, 0, &d, &host), [3504, 3504, 100, 0]);
        // IA32_MISC_ENABLE bit 22 still clamps max_basic to 0x2.
        let lim = Dynamic { misc_enable: 0x401801, ..d };
        assert_eq!(cpuid_with_host(0, 0, &lim, &host)[0], 2);
        assert_eq!(cpuid_with_host(0x16, 0, &lim, &host), cpuid(2, 0, &lim));
        assert_eq!(cpuid_with_host(4, 0, &lim, &host), cpuid(2, 0, &lim));
        // Brand string in 0x80000002..=0x80000004.
        let mut got_brand = [0u8; 48];
        for k in 0..3u32 {
            let regs = cpuid_with_host(0x8000_0002 + k, 0, &d, &host);
            for (j, r) in regs.into_iter().enumerate() {
                got_brand[(k as usize) * 16 + j * 4..(k as usize) * 16 + (j + 1) * 4]
                    .copy_from_slice(&r.to_le_bytes());
            }
        }
        assert_eq!(got_brand, brand);
        // Leaf 4 cache geometry: exact byte sizes, 64 B line size, L2 shared across 4 vCPUs, no L3.
        for (sub, want_kib, want_type, want_level, want_shared) in [
            (0, 128u64, 1u32, 1u32, 0u32),
            (1, 192, 2, 1, 0),
            (2, 16384, 3, 2, 3),
        ] {
            let [eax, ebx, ecx, edx] = cpuid_with_host(4, sub, &d, &host);
            assert_eq!(eax & 0x1f, want_type);
            assert_eq!((eax >> 5) & 7, want_level);
            assert_eq!((eax >> 14) & 0xfff, want_shared);
            assert_eq!((eax >> 26) & 0x3f, 3);
            let line = (ebx & 0xfff) + 1;
            let parts = ((ebx >> 12) & 0x3ff) + 1;
            let ways = ((ebx >> 22) & 0x3ff) + 1;
            let sets = ecx as u64 + 1;
            assert_eq!((line, parts, edx), (64, 1, 1));
            assert_eq!(ways as u64 * parts as u64 * line as u64 * sets, want_kib * 1024);
        }
        assert_eq!(cpuid_with_host(4, 3, &d, &host), [0; 4]);
        // Leaf 0x80000006: 16384 KiB, 16-way (0x8), 64 B line (0x40).
        assert_eq!(cpuid_with_host(0x8000_0006, 0, &d, &host), [0, 0, (16384 << 16) | (0x8 << 12) | 64, 0]);
        // Non-power-of-two cache sizes (e.g., M1 12 MiB L2 = 12288 KiB, 192 KiB L1i).
        for kib in [32u32, 64, 128, 192, 256, 384, 4096, 12288, 16384, 24576, 32768] {
            let (ebx, ecx) = encode_cache_leaf4(kib, 16);
            let line = (ebx & 0xfff) + 1;
            let ways = ((ebx >> 22) & 0x3ff) + 1;
            let sets = ecx as u64 + 1;
            assert_eq!(line, 64);
            assert_eq!(ways as u64 * 64 * sets, kib as u64 * 1024, "{kib} KiB");
        }
    }
}
