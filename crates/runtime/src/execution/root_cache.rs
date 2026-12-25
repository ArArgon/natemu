//! Non-PCID (`CR4.PCIDE == 0`) per-slot page-table validation cache in the resident.
//!
//! When `CR4.PCIDE == 0`, each of `Space`'s 8 slots keeps its lower-half/user shadows,
//! saved user code TLB, and slot-scoped `page_record` entries across `MOV CR3` switches,
//! validated top-down against guest RAM after a full barrier (`dsb ish`).

use super::*;
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};
use natemu_abi::root_cache::{PtPage, REPAIR_MAX, RootCache, SlotControls, ValidateResult};

#[inline(always)]
fn table() -> &'static mut RootCache {
    // SAFETY: `ROOT_CACHE` lives inside this vCPU's private EL1-only lookup area.
    unsafe { &mut *cache::lookup_area::<RootCache>(area::ROOT_CACHE) }
}

/// Captures the current guest paging controls and root address for non-PCID slot comparison.
pub(super) fn slot_controls(s: &State) -> SlotControls {
    SlotControls {
        cr3: s.cpu.cr3 & paging::PA_MASK,
        cr0_bits: s.cpu.cr0 & (CR0_PG | CR0_WP),
        cr4_bits: s.cpu.cr4 & CR4_PAGING,
        efer_bits: s.cpu.efer & (EFER_NXE | EFER_LME | EFER_LMA),
        pat: msr_get(cpu::msr(cpu::MSR_PAT).unwrap()),
        mtrr_gen: cache::control().mtrr_gen,
    }
}

#[inline(never)]
pub(super) fn reset_all() {
    table().reset_all();
}

#[inline(never)]
pub(super) fn init_slot(slot: usize, controls: SlotControls) {
    table().init_slot(slot, controls);
}

#[inline(never)]
pub(crate) fn drop_slots(mask: u64) {
    if mask == 0 {
        return;
    }
    let t = table();
    for slot in 0..natemu_abi::shadow::SLOTS_MAX {
        if (mask >> slot) & 1 != 0 {
            t.reset_slot(slot);
        }
    }
}

#[inline(never)]
pub(crate) fn mark_unretainable(slot: usize) {
    if tables::slots() > 1 {
        table().mark_unretainable(slot);
    }
}

#[inline(never)]
pub(super) fn is_retainable(slot: usize) -> bool {
    tables::slots() > 1 && table().is_retainable(slot)
}

#[inline(never)]
pub(super) fn record_walk(s: &State, steps: &[(u64, u64)], va: u64) {
    if s.cpu.cr4 & CR4_PCIDE != 0 || tables::slots() <= 1 || s.cpu.paging().is_none() {
        return;
    }
    table().record_walk(tables::current_slot(), steps, va);
}

#[inline(never)]
pub(super) fn prepare_pt_page(s: &State, pt_gpa: u64, region_va: u64) -> Option<&'static mut PtPage> {
    if s.cpu.cr4 & CR4_PCIDE != 0 || tables::slots() <= 1 || s.cpu.paging().is_none() {
        return None;
    }
    table().prepare_pt_page(tables::current_slot(), pt_gpa, region_va)
}

#[inline(never)]
pub(super) fn invalidate_va(s: &State, va: u64, large_unmapped: bool) {
    if s.cpu.cr4 & CR4_PCIDE != 0 || tables::slots() <= 1 {
        return;
    }
    table().invalidate_va(tables::current_slot(), va, large_unmapped);
}

#[inline(never)]
pub(super) fn validate_slot(s: &State, slot: usize, repaired: &mut [u64; REPAIR_MAX]) -> Option<usize> {
    // Ensure all guest table writes visible to this vCPU before MOV CR3 complete before top-down compares.
    unsafe { asm!("dsb ish", options(nostack, preserves_flags)) };
    let res = table().validate(
        slot,
        slot_controls(s),
        |gpa| {
            debug_assert!(guest_ram().load64(gpa).is_some());
            // SAFETY: a walk read every recorded address from guest RAM ([`GuestRam::load64`]: aligned, in bounds), which
            // the alias maps at one offset for the VM's life. Peers write these entries: a single-copy-atomic load.
            unsafe { AtomicU64::from_ptr((GUEST_RAM_VA + gpa) as *mut u64) }.load(Relaxed)
        },
        || unsafe { asm!("dmb ishld", options(nostack, preserves_flags)) },
        repaired,
    );
    let idx = match res {
        ValidateResult::Valid => area::root_cache_stat::KEPT,
        ValidateResult::Repaired { has_l1_mismatch: true, .. } => area::root_cache_stat::L1,
        ValidateResult::Repaired { has_l1_mismatch: false, .. } => area::root_cache_stat::MIXED,
        ValidateResult::MissControls => area::root_cache_stat::CONTROLS,
        ValidateResult::MissUnretainable => area::root_cache_stat::UNRETAINABLE,
        ValidateResult::MissMixed => area::root_cache_stat::MIXED,
        ValidateResult::MissLevel(3) => area::root_cache_stat::L4,
        ValidateResult::MissLevel(2) => area::root_cache_stat::L3,
        ValidateResult::MissLevel(1) => area::root_cache_stat::L2,
        ValidateResult::MissLevel(_) => area::root_cache_stat::L1,
    };
    cache::control().root_cache_stats[idx] += 1;
    match res {
        ValidateResult::Valid => Some(0),
        ValidateResult::Repaired { count, .. } => Some(count),
        _ => None,
    }
}
