//! Page-currency plan, chunk 0 (`page-study` builds only; the record and its rules are `natemu_abi::page_study`): the record of
//! fetch-walk results in shadow mode. At every fetch walk, a revalidation's or a placement's ([`super::page_translation`]), the
//! record is probed, the walk is made all the same, the two answers are compared and counted, and a walk the record would
//! not have answered is recorded. Nothing the guest or the cache sees changes: the walk's answer is what is returned. The
//! timestamps are plain counter reads around the probe and around the walk alone (not `mark`, which a placement does after
//! it), so the cost of a walk the record would have saved is measured apart from the one it would not.
use super::*;
use natemu_abi::page_study::{self as ps, Counts};

use super::page_record::table;
fn counts() -> &'static mut Counts {
    &mut cache::control().page_study
}
/// The virtual counter, with no barrier (accounting, not ordering; as `perf`), but ordered against the compiler's memory
/// accesses.
#[inline(always)]
fn now() -> u64 {
    let t: u64;
    // SAFETY: reads the virtual counter.
    unsafe { asm!("mrs {}, cntvct_el0", out(reg) t, options(nostack, preserves_flags)) };
    t
}

/// Start-up: what reading the counter twice in a row costs, in ticks over many pairs (the timestamps' own share of a measured
/// walk).
pub fn init() {
    let k = counts();
    for _ in 0..1024 {
        let t0 = now();
        let t1 = now();
        k.tick_pair_ticks += t1.wrapping_sub(t0);
        k.tick_pairs += 1;
    }
}

/// A revalidation of a block is starting: until [`block_end`], `translate` calls for it say whether the record answered each page.
pub fn block_begin() {
    counts().block_all_hit = 1;
}
/// The revalidation of `b` succeeded with `flags` ([`super::leaves`]).
pub fn block_end(b: &Block, flags: u32) {
    let k = counts();
    let crossing = b.source_gpa[1] != u64::MAX;
    let classes = [
        (ps::B_ALL, true),
        (ps::B_GLOBAL, flags & cache::WALK_GLOBAL != 0),
        (ps::B_LARGE, flags & cache::WALK_LARGE != 0),
        (ps::B_USER, b.context & 3 == 3),
        (ps::B_CROSSING, crossing),
    ];
    for (class, member) in classes {
        k.blocks[class] += u64::from(member);
        k.blocks_hit[class] += u64::from(member) & k.block_all_hit;
    }
}

/// INVLPG or a #PF cleared `cleared` records ([`super::page_record::invalidated`]).
pub fn cleared(cleared: u64) {
    if cleared != 0 {
        let k = counts();
        k.clear_events += 1;
        k.cleared += cleared;
    }
}

/// One authoritative fetch-walk measurement for a page, shared across `REVAL` and `PLACE` without re-walking.
#[derive(Clone, Copy)]
pub(super) struct WalkSample {
    pub va: u64,
    pub result: Result<(u64, u32), [u64; 3]>,
    pub initial_probe: Option<(Option<(u64, u64, bool)>, u64)>,
}

/// Runs a single timed probe (when paging is active) followed by the authoritative `fetch_walk` for `va`,
/// accounting `walk_ticks` and `walk_count` immediately under `who`.
pub(super) fn walk_once(s: &mut State, va: u64, who: usize) -> WalkSample {
    let paging_info = s.cpu.paging().map(|c| (c.cpl == 3, s.cpu.cr4 & CR4_PGE != 0));
    let initial_probe = paging_info.map(|(user, pge)| {
        let slot = crate::tables::current_slot();
        let (slot_epoch, global_epoch) = {
            let c = cache::control();
            (c.page_slot_epochs[slot].max(1), c.page_global_epoch.max(1))
        };
        let p0 = now();
        let answer = ps::probe_slot(table(), va, user, slot as u8, slot_epoch, global_epoch, pge);
        let p1 = now();
        (answer, p1.wrapping_sub(p0))
    });
    let t0 = now();
    let result = fetch_walk(s, va);
    let t1 = now();
    if let Some((answer, _)) = initial_probe {
        let hit = usize::from(answer.is_some());
        let k = counts();
        k.walk_ticks[who][hit] += t1.wrapping_sub(t0);
        k.walk_count[who][hit] += 1;
    }
    WalkSample {
        va,
        result,
        initial_probe,
    }
}

/// Probes the `page_study` table for `who` (`ps::REVAL` / `ps::PLACE`)—consuming `sample.initial_probe` on the first
/// commit so there is no cache-warming pre-probe—compares against `sample.result`, updates counters, and records misses.
pub(super) fn commit_walk(
    s: &State,
    sample: &mut WalkSample,
    who: usize,
) -> Result<(u64, u32), [u64; 3]> {
    let (user, pge) = match s.cpu.paging() {
        Some(c) => (c.cpl == 3, s.cpu.cr4 & CR4_PGE != 0),
        None => return sample.result,
    };
    let slot = crate::tables::current_slot();
    let (slot_epoch, global_epoch) = {
        let c = cache::control();
        (c.page_slot_epochs[slot].max(1), c.page_global_epoch.max(1))
    };
    let (answer, probe_ticks) = match sample.initial_probe.take() {
        Some(initial) => initial,
        None => {
            let t0 = now();
            let answer = ps::probe_slot(table(), sample.va, user, slot as u8, slot_epoch, global_epoch, pge);
            let t1 = now();
            (answer, t1.wrapping_sub(t0))
        }
    };
    let hit = usize::from(answer.is_some());
    let need_record = {
        let k = counts();
        k.calls[who] += 1;
        k.probe_ticks += probe_ticks;
        k.block_all_hit &= hit as u64 | u64::from(who != ps::REVAL);
        let result = &sample.result;
        // The flags the call is classed by: the walk's, or the answer's when the walk faulted.
        let flags = match (result, answer) {
            (Ok((_, f)), _) => u64::from(*f),
            (Err(_), Some((_, f, _))) => f,
            (Err(_), None) => 0,
        };
        for (class, member) in [
            (ps::C_GLOBAL, flags & ps::GLOBAL != 0),
            (ps::C_LARGE, flags & ps::LARGE != 0),
            (ps::C_USER, user),
        ] {
            k.class_calls[who][class] += u64::from(member);
            k.class_hits[who][class] += u64::from(member) & hit as u64;
        }
        if let Err(fault) = result {
            k.faulted[who] += 1;
            k.not_ram[who] += u64::from(fault[0] == fetch::NOT_RAM);
        }
        match (result, answer) {
            (Ok((gpa, f)), Some((page, aflags, large))) => {
                k.hit_4k[who] += u64::from(!large);
                k.hit_2m[who] += u64::from(large);
                // (D is not compared: the record keeps the D its walk saw, `page_record::checked`.)
                let same_flags = u64::from(*f) & (ps::GLOBAL | ps::LARGE) == aflags & (ps::GLOBAL | ps::LARGE);
                if *gpa != page {
                    k.disagree_frame += 1;
                } else if !same_flags {
                    k.disagree_flags += 1;
                }
                k.disagree[who] += u64::from(*gpa != page || !same_flags);
                None
            }
            (Err(_), Some((_, _, large))) => {
                k.hit_4k[who] += u64::from(!large);
                k.hit_2m[who] += u64::from(large);
                k.disagree_fault += 1;
                k.disagree[who] += 1;
                None
            }
            // A miss records the walk's answer (never over a hit: the record is the TLB entry under test).
            (Ok((gpa, f)), None) => Some((*gpa, u64::from(*f))),
            (Err(_), None) => None,
        }
    };
    if let Some((gpa, f)) = need_record {
        record(sample.va, gpa, f, user, (slot as u8, slot_epoch, global_epoch, pge));
    }
    sample.result
}

/// A fetch walk of `va` for `who` ([`ps::REVAL`], [`ps::PLACE`]), with the record probed before it and compared after it.
#[allow(dead_code)]
pub(super) fn translate(s: &mut State, va: u64, who: usize) -> Result<(u64, u32), [u64; 3]> {
    let mut sample = walk_once(s, va, who);
    commit_walk(s, &mut sample, who)
}

/// Records a walk's answer: `gpa` is the 4 KiB page `va` is fetched from, `flags` the leaf's.
fn record(
    va: u64,
    gpa: u64,
    flags: u64,
    user: bool,
    (slot, slot_epoch, global_epoch, pge): (u8, u64, u64, bool),
) {
    let large = flags & ps::LARGE != 0;
    if !ps::recordable(&guest_ram(), ps::base(gpa, large), large) {
        counts().split_2m += 1;
        return;
    }
    let r = ps::record_for_slot(va, gpa, flags, user, slot, slot_epoch, global_epoch, pge);
    let evicted = {
        let c = cache::control();
        ps::insert_slot(table(), r, &c.page_slot_epochs, global_epoch, pge)
    };
    let k = counts();
    k.records += 1;
    let rec_epoch = r.epoch;
    if k.epoch_of_count != rec_epoch {
        (k.epoch_of_count, k.epoch_records) = (rec_epoch, 0);
    }
    k.evictions += u64::from(evicted.is_some());
    // (A record replaced in its own epoch was counted already; one of an earlier epoch was not.)
    if !evicted.is_some_and(|old| old.epoch == rec_epoch) {
        k.epoch_records += 1;
    }
    k.live_max = k.live_max.max(k.epoch_records);
}
