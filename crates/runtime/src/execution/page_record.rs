//! Page-currency plan chunk 1 (docs/restructure/page-currency-plan.md): the per-vCPU record of fetch-walk results
//! (`natemu_abi::page_study`, the record and its rules as pure functions) used for real. A fetch translation, a block's
//! revalidation or a placement ([`translation`]), is answered from the record when a walk of this page in this TLB epoch
//! under this privilege class already found it, as a TLB entry answers; else it is a walk, and its answer is recorded.
//! INVLPG and every #PF clear the entries of their page and 2 MiB region, both classes ([`invalidated`]).
//!
//! `Control::pages` (the host's `--page-currency`): off is today's walk; on answers from the record; the check modes answer
//! from the record too and make the walk as well, counting (and in `check-halt` stopping at) a difference. A hit sets no A
//! bit (a TLB hit sets none); the check's walk is a real walk (A bits, the observer killing blocks) that never overwrites the
//! record, which is the entry under test.
//!
//! Epochs are `u64`, monotonic for the vCPU's life (`cache::reset` keeps them), so a record never aliases: at a million
//! events a second the counter wraps after 5.8 x 10^5 years (not handled).
use super::*;
use natemu_abi::{execution::cache::{PAGES_CHECK, PAGES_CHECK_HALT, PAGES_OFF, PAGES_ON}, page_study as ps};

/// This vCPU's record, in the lookup area (`area::PAGE_STAMPS`).
pub(super) fn table() -> &'static mut [ps::Record] {
    // SAFETY: the record is this vCPU's, in its lookup area; only this vCPU's resident reads or writes it.
    unsafe {
        core::slice::from_raw_parts_mut(
            cache::lookup_area::<ps::Record>(natemu_abi::execution::cache::PAGE_STAMPS),
            ps::ENTRIES,
        )
    }
}

/// Ensures per-slot page-record epochs are non-zero (`0` in `Control` before first reset/use becomes `1`).
#[inline(always)]
fn ensure_epochs(c: &mut natemu_abi::execution::cache::Control) {
    if c.page_epoch_seq == 0 {
        c.page_epoch_seq = 1;
        c.page_global_epoch = 1;
        c.page_slot_epochs = [1; natemu_abi::shadow::SLOTS_MAX];
    }
}

/// INVLPG or a #PF at `address`, at any CPL ([`cache::invlpg`]): clears the current slot's 4 KiB and 2 MiB records and
/// `GLOBAL_SLOT`'s global records, both privilege classes (SDM Vol.3 4.10.4.1).
pub(crate) fn invalidated(address: u64) {
    let slot = crate::tables::current_slot() as u8;
    let _cleared = ps::invalidate_slot(table(), address, slot);
    #[cfg(feature = "page-study")]
    page_study::cleared(_cleared);
}

/// INVPCID type 0 targeting a non-current PCID: clears `GLOBAL_SLOT` entries for `address` across PCIDs (SDM 4.10.4.1).
pub(crate) fn invalidated_global(address: u64) {
    let _cleared = ps::invalidate_global(table(), address);
    #[cfg(feature = "page-study")]
    page_study::cleared(_cleared);
}

/// Advances epochs for every slot whose bit is set in `mask`, invalidating that slot's non-global `page_record`
/// entries without disturbing `NOFLUSH`-preserved slots or `GLOBAL_SLOT`.
pub(crate) fn drop_slots(mask: u64) {
    if mask == 0 {
        return;
    }
    let c = cache::control();
    ensure_epochs(c);
    c.page_epoch_seq += 1;
    let next = c.page_epoch_seq;
    for slot in 0..natemu_abi::shadow::SLOTS_MAX {
        if (mask >> slot) & 1 != 0 {
            c.page_slot_epochs[slot] = next;
        }
    }
}

/// Global TLB flush: invalidates all `GLOBAL_SLOT` entries and every slot's non-global entries.
pub(crate) fn flush_global() {
    let c = cache::control();
    c.page_epoch_seq = c.page_epoch_seq.max(1) + 1;
    let next = c.page_epoch_seq;
    c.page_global_epoch = next;
    c.page_slot_epochs = [next; natemu_abi::shadow::SLOTS_MAX];
}

/// Global TLB flush that preserves inactive slots: invalidates all `GLOBAL_SLOT` entries and
/// `slot`'s entries, leaving other slots' `page_slot_epochs` intact.
pub(crate) fn flush_global_and_slot(slot: usize) {
    let c = cache::control();
    ensure_epochs(c);
    c.page_epoch_seq += 1;
    let next = c.page_epoch_seq;
    c.page_global_epoch = next;
    if let Some(e) = c.page_slot_epochs.get_mut(slot) {
        *e = next;
    }
}

/// The record's answer for `va` now, or `None`: `(the 4 KiB page, the leaf's flags)`. With the speculation barriers on, a hit
/// ends in the `sb` the walk's leaf check ends in, so every fetch translation handed out follows a barrier (no load is issued
/// through the answer: a revalidation compares frame numbers and a placement's bytes are copied by the host after the `hvc`).
#[inline(always)]
fn probe(s: &State, va: u64) -> Option<(u64, u32)> {
    let control = s.cpu.paging()?;
    let slot = crate::tables::current_slot();
    let (slot_epoch, global_epoch, speculation_barriers) = {
        let c = cache::control();
        let se = c.page_slot_epochs.get(slot).copied().unwrap_or(0).max(1);
        (se, c.page_global_epoch.max(1), c.speculation_barriers)
    };
    let (page, flags, _) = ps::probe_slot(
        table(),
        va,
        control.cpl == 3,
        slot as u8,
        slot_epoch,
        global_epoch,
        s.cpu.cr4 & CR4_PGE != 0,
    )?;
    if speculation_barriers != 0 {
        paging::speculation_barrier();
    }
    Some((page, flags as u32))
}

/// The fetch translation of `va` (a revalidation's or a placement's): [`fetch_walk`]'s answer, from the record when it holds one.
pub(super) fn translation(s: &mut State, va: u64) -> Result<(u64, u32), [u64; 3]> {
    let pages_mode = cache::control().pages;
    if pages_mode == PAGES_OFF {
        cache::control().page_walks += 1;
        return fetch_walk(s, va);
    }
    if let Some(hit) = probe(s, va) {
        cache::control().page_hits += 1;
        if pages_mode >= PAGES_CHECK {
            checked(s, va, hit);
        }
        return Ok(hit);
    }
    cache::control().page_walks += 1;
    let walked = fetch_walk(s, va);
    if let Ok((gpa, flags)) = walked {
        record(s, va, gpa, flags);
    }
    walked
}

/// Records a walk's answer: `gpa` is the 4 KiB page `va` is fetched from, `flags` the leaf's. A 2 MiB leaf is recorded only if
/// its whole range lies in one guest-RAM region (`ps::recordable`): else a record made from the RAM part would later answer a
/// fetch in the non-RAM part with a frame, turning the typed stop `no_code fetch_not_ram` into a host error on the copy.
fn record(s: &State, va: u64, gpa: u64, flags: u32) {
    let large = u64::from(flags) & ps::LARGE != 0;
    if large && !ps::recordable(&guest_ram(), ps::base(gpa, true), true) {
        cache::control().page_split_2m += 1;
        return;
    }
    let Some(control) = s.cpu.paging() else { return };
    let slot = crate::tables::current_slot();
    let pge = s.cpu.cr4 & CR4_PGE != 0;
    // Under CR4.PCIDE == 0, keep user (CPL 3) global fetch records per-slot (not in `GLOBAL_SLOT`)
    // so another slot cannot hit `GLOBAL_SLOT` and populate its `CTLB`/`CODE_SAVE` without running
    // `fetch_walk` + `root_cache::record_walk` for that slot. Supervisor (CPL != 3) global fetches
    // never enter `CTLB`/`CODE_SAVE` and remain in `GLOBAL_SLOT` across CR3 loads (SDM 4.10.4.1).
    let global_slot_ok = pge && (s.cpu.cr4 & CR4_PCIDE != 0 || control.cpl != 3);
    let c = cache::control();
    ensure_epochs(c);
    let r = ps::record_for_slot(
        va,
        gpa,
        u64::from(flags),
        control.cpl == 3,
        slot as u8,
        c.page_slot_epochs[slot],
        c.page_global_epoch,
        global_slot_ok,
    );
    ps::insert_slot(table(), r, &c.page_slot_epochs, c.page_global_epoch, pge);
}

/// Out-of-line in-place `fetch_walk` for fast miss / guard miss paths when `page_record` misses, populating
/// `page_record` on success and keeping fast paths' stack frames lean.
#[inline(never)]
fn fetch_walk_and_record(s: &mut State, va: u64) -> Option<(u64, u32)> {
    cache::control().page_walks += 1;
    let walked = fetch_walk(s, va).ok()?;
    record(s, va, walked.0, walked.1);
    Some(walked)
}

/// Fast-path translation lookup under `PAGES_ON`: returns `Some(((gpa_page, leaf_flags), from_record))` (walking in place
/// via [`fetch_walk_and_record`] on a record miss), or `None` when paging/mode disables `page_record` or the fetch walk
/// faults.
#[inline(always)]
pub(super) fn answer_or_walk(s: &mut State, va: u64) -> Option<((u64, u32), bool)> {
    if cfg!(feature = "page-study") || cache::control().pages != PAGES_ON {
        return None;
    }
    if let Some(hit) = probe(s, va) {
        return Some((hit, true));
    }
    fetch_walk_and_record(s, va).map(|walked| (walked, false))
}

/// Check mode: the walk after a hit, compared with it (the walk may kill blocks and set A bits, as any walk; it never touches the
/// record). A different frame or other flags (a size, G), or a walk that faults, is a difference: counted, and a halt in
/// `check-halt`. D ([`cache::LEAF_DIRTY`]) is not compared: the record keeps the D its walk saw, as a TLB entry does, and the
/// guest's writes since may have set it.
#[inline(never)]
fn checked(s: &mut State, va: u64, (page, flags): (u64, u32)) {
    let walked = fetch_walk(s, va);
    let clean = |(page, flags): (u64, u32)| (page, flags & !cache::LEAF_DIRTY);
    if walked.map(clean) == Ok(clean((page, flags))) {
        return;
    }
    cache::control().page_disagree += 1;
    if cache::control().pages == PAGES_CHECK_HALT {
        s.native = [va, page, walked.map_or(u64::MAX, |w| w.0)];
        halt(s, stop::PAGE_CHECK)
    }
}

/// Read-only `page_record` lookup (`sys_fast`, `bell::Here::target`) with zero counter or table mutation.
pub(super) fn answer_peek(s: &State, va: u64) -> Option<(u64, u32)> {
    if cfg!(feature = "page-study") || cache::control().pages != PAGES_ON {
        return None;
    }
    probe(s, va)
}
