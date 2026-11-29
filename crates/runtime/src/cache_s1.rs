//! S1 unified table, record readiness, and generation-invalidation protocol (D1, D2, R7).
//!
//! Pure `core` + `natemu_abi` logic shared directly between `natemu-runtime`'s `cache` module and the `tests/unit`
//! test suite so host unit tests exercise the exact production predicates and publish protocol.

use core::sync::atomic::{AtomicU32, Ordering};
use natemu_abi::{
    execution::cache::{
        BLOCK_DEAD, BLOCK_READY, BLOCK_UNREADY, Block, DEAD, GLOBAL, INSTANCE, INTERPRETED,
        RELOCATABLE, STEP, SYSTEM, TAIL_FLAG, TRANSLATION, shares,
    },
    fkeys, pic,
    shared::{Probe, Published, Table},
};

/// Result of resolving a candidate block's second guest-physical page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MappedPage {
    Ok(u64, u32),
    No,
    Unknown,
}

/// Outcome of the R7 drain, currency check, readiness release, and `shared::Table::publish` sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublishOutcome {
    Ready(u32),
    Stale,
    Flushed,
    Full,
}

/// Returns a reference to `b.state` as an `AtomicU32` for acquire loads.
#[inline(always)]
pub fn state_atomic(b: &Block) -> &AtomicU32 {
    // SAFETY: `b.state` is a 4-byte-aligned `u32` inside `Block` (`#[repr(C, align(16))]`).
    unsafe { AtomicU32::from_ptr((&raw const b.state).cast_mut()) }
}

/// Loads `b.state` with `Acquire` ordering before inspecting any payload field.
#[inline(always)]
pub fn state_acquire(b: &Block) -> u32 {
    state_atomic(b).load(Ordering::Acquire)
}

/// Stores `BLOCK_READY` with `Release` ordering on `b_ptr`.
#[inline(always)]
pub unsafe fn store_ready(b_ptr: *mut Block) {
    // SAFETY: caller ensures `b_ptr` points to a valid aligned `Block`.
    unsafe { AtomicU32::from_ptr(&raw mut (*b_ptr).state).store(BLOCK_READY, Ordering::Release) };
}

/// Marks `b_ptr` permanently dead (`BLOCK_DEAD`) with `Release` ordering.
#[inline(always)]
pub unsafe fn mark_block_dead(b_ptr: *mut Block) {
    // SAFETY: caller ensures `b_ptr` points to a valid aligned `Block`.
    unsafe { AtomicU32::from_ptr(&raw mut (*b_ptr).state).fetch_or(BLOCK_DEAD, Ordering::Release) };
}

/// Verifies `gen_wrapped == 0` and that every active source page of `b` still holds its sampled generation.
#[inline(always)]
pub fn gens_live_in(gens: &[AtomicU32], b: &Block, gen_wrapped: u64) -> bool {
    if gen_wrapped != 0 {
        return false;
    }
    for (k, &gpa) in b.source_gpa.iter().enumerate() {
        if gpa != u64::MAX {
            let page = (gpa >> 12) as usize;
            let Some(g) = gens.get(page) else {
                return false;
            };
            if g.load(Ordering::Acquire) != b.page_generations[k] {
                return false;
            }
        }
    }
    true
}

/// Bumps the `PAGE_GENS` generation for `gpa`'s 4 KiB page and latches `gen_wrapped = 1` on `u32` rollover to `0`.
#[inline(always)]
pub fn invalidate_page_gen(gens: &[AtomicU32], gpa: u64, gen_wrapped: &mut u64) {
    let page = (gpa >> 12) as usize;
    if let Some(g) = gens.get(page) {
        let new_gen = g.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        if new_gen == 0 {
            *gen_wrapped = 1;
        }
    }
}

/// Advances `shared_epoch` on cache reset, physically clearing `table` only when `shared_epoch % EPOCHS == 0`.
#[inline(always)]
pub fn advance_shared_epoch(table: &Table<'_>, shared_epoch: &mut u64, gen_wrapped: &mut u64) {
    *shared_epoch = shared_epoch.wrapping_add(1);
    if *shared_epoch % natemu_abi::shared::EPOCHS == 0 {
        table.clear();
    }
    *gen_wrapped = 0;
}

/// Applies the `gen_wrapped` rollover latch to a drained `pending` word so a `u32` `PAGE_GENS` wrap
/// triggers a full cache flush in the same drain.
#[inline(always)]
pub const fn drain_pending_with_rollover(pending: u64, gen_wrapped: u64) -> u64 {
    if gen_wrapped != 0 {
        pending | natemu_abi::execution::cache::FLUSH
    } else {
        pending
    }
}

/// Whether `cut_with` should run `check_no_dead_links` in `link-check` builds: skipped when
/// `gen_wrapped != 0` because `finish_invalidations` immediately flushes the cache and retires all links.
#[allow(dead_code)]
#[inline(always)]
pub const fn should_check_no_dead_links(dead: bool, gen_wrapped: u64) -> bool {
    dead && gen_wrapped == 0
}

/// Probe predicate for `shared::Table::publish`, allowing absolute templates, `TRANSLATION`s, and copies to coexist.
pub fn publish_probe(new: &Block, cand: &Block, gens: &[AtomicU32], gen_wrapped: u64) -> Probe {
    let st = state_acquire(cand);
    if st & BLOCK_DEAD != 0 {
        return Probe::Dead;
    }
    if st & BLOCK_READY == 0 {
        return Probe::Other;
    }
    if !gens_live_in(gens, cand, gen_wrapped) {
        return Probe::Dead;
    }
    if (cand.flags ^ new.flags) & TRANSLATION != 0 {
        return Probe::Other;
    }
    if new.flags & TRANSLATION != 0 {
        if cand.source_gpa == new.source_gpa
            && cand.context == new.context
            && ((cand.rip ^ new.rip) & ((1 << 63) | 0xfff)) == 0
        {
            Probe::Match
        } else {
            Probe::Other
        }
    } else if cand.rip == new.rip
        && cand.context == new.context
        && cand.source_gpa == new.source_gpa
    {
        Probe::Match
    } else {
        Probe::Other
    }
}

/// Probe predicate for `cache::lookup`: finds an executable (non-`TRANSLATION`) record at `(rip, gpa0, page1, context)`.
/// Ends any `&Block` borrow before `page1` (which may mutate candidate flags on A-bit writes) and reloads `gen_wrapped`
/// afterwards so a rollover during the walk is never ignored.
#[allow(clippy::too_many_arguments)]
pub fn execute_match<'a>(
    block_by_id: impl Fn(u32) -> &'a Block,
    cand_id: u32,
    rip: u64,
    gpa0: u64,
    context: u64,
    gens: &[AtomicU32],
    gen_wrapped: &impl Fn() -> u64,
    mut page1: impl FnMut(u64) -> MappedPage,
) -> (Probe, Option<u32>, bool) {
    let src_gpa1 = {
        let b = block_by_id(cand_id);
        let st = state_acquire(b);
        if st & BLOCK_DEAD != 0 {
            return (Probe::Dead, None, false);
        }
        if st & BLOCK_READY == 0 {
            return (Probe::Other, None, false);
        }
        if b.flags & (DEAD | TRANSLATION | STEP | TAIL_FLAG | INTERPRETED) != 0 {
            return (Probe::Other, None, false);
        }
        if b.rip != rip || b.context != context || b.source_gpa[0] != gpa0 {
            return (Probe::Other, None, false);
        }
        if !gens_live_in(gens, b, gen_wrapped()) {
            return (Probe::Dead, None, false);
        }
        b.source_gpa[1]
    };
    if src_gpa1 == u64::MAX {
        return (Probe::Match, None, false);
    }
    let (flags1, remapped) = match page1((rip & !0xfff).wrapping_add(4096)) {
        MappedPage::Unknown => return (Probe::Other, None, false),
        MappedPage::No => return (Probe::Other, None, true),
        MappedPage::Ok(gpa1, f1) => {
            if gpa1 != src_gpa1 {
                return (Probe::Other, None, true);
            }
            (Some(f1), false)
        }
    };
    let b = block_by_id(cand_id);
    let st_after = state_acquire(b);
    if st_after & BLOCK_DEAD != 0 || !gens_live_in(gens, b, gen_wrapped()) {
        return (Probe::Dead, None, remapped);
    }
    if st_after & BLOCK_READY == 0 || b.flags & DEAD != 0 {
        return (Probe::Other, None, remapped);
    }
    (Probe::Match, flags1, remapped)
}

/// Probe predicate for `cache::template`: prefers a matching `TRANSLATION`, falling back to the first live `RELOCATABLE`
/// absolute template (`best_abs`) after verifying post-walk liveness and generation currency.
#[allow(clippy::too_many_arguments)]
pub fn template_match<'a>(
    block_by_id: impl Fn(u32) -> &'a Block,
    id: u32,
    rip: u64,
    gpa0: u64,
    context: u64,
    pic_mode: u64,
    gens: &[AtomicU32],
    gen_wrapped: &impl Fn() -> u64,
    mut page1: impl FnMut(u64) -> MappedPage,
    best_abs: &mut Option<u32>,
    saw_wrong_page1: &mut bool,
) -> Probe {
    let src_gpa1 = {
        let b = block_by_id(id);
        let st = state_acquire(b);
        if st & BLOCK_DEAD != 0 {
            return Probe::Dead;
        }
        if st & BLOCK_READY == 0 {
            return Probe::Other;
        }
        if b.flags & (STEP | TAIL_FLAG | INTERPRETED | INSTANCE | SYSTEM) != 0
            || b.flags & (TRANSLATION | RELOCATABLE) == 0
        {
            return Probe::Other;
        }
        if (gpa0 & !0xfff) != b.source_gpa[0]
            || b.context != context
            || ((b.rip ^ rip) & ((1 << 63) | 0xfff)) != 0
        {
            return Probe::Other;
        }
        if !natemu_abi::execution::canonical(rip)
            || (natemu_abi::execution::context_bits32(context) && (rip >> 32) != 0)
        {
            return Probe::Other;
        }
        if b.flags & TRANSLATION != 0 && !shares(pic_mode, context) {
            return Probe::Other;
        }
        if !gens_live_in(gens, b, gen_wrapped()) {
            return Probe::Dead;
        }
        if b.flags & DEAD != 0 {
            return Probe::Other;
        }
        b.source_gpa[1]
    };
    if src_gpa1 != u64::MAX {
        match page1((rip & !0xfff).wrapping_add(4096)) {
            MappedPage::Unknown | MappedPage::No => return Probe::Other,
            MappedPage::Ok(gpa1, _) => {
                if gpa1 != src_gpa1 {
                    *saw_wrong_page1 = true;
                    return Probe::Other;
                }
            }
        }
    }
    let b = block_by_id(id);
    let st_after = state_acquire(b);
    if st_after & BLOCK_DEAD != 0 || !gens_live_in(gens, b, gen_wrapped()) {
        return Probe::Dead;
    }
    if st_after & BLOCK_READY == 0 || b.flags & DEAD != 0 {
        return Probe::Other;
    }
    if b.flags & TRANSLATION != 0 {
        Probe::Match
    } else {
        if best_abs.is_none() {
            *best_abs = Some(id);
        }
        Probe::Other
    }
}

/// Queries `table` for a `TRANSLATION` or `RELOCATABLE` template at `(rip, gpa0, context)`, returning the winning
/// `record_id` after re-verifying any fallback `best_abs` post-probe.
#[allow(clippy::too_many_arguments)]
pub fn find_template<'a>(
    table: &Table<'_>,
    block_by_id: impl Fn(u32) -> &'a Block,
    rip: u64,
    gpa0: u64,
    context: u64,
    pic_mode: u64,
    gens: &[AtomicU32],
    gen_wrapped: &impl Fn() -> u64,
    mut page1: impl FnMut(u64) -> MappedPage,
) -> (Option<u32>, bool) {
    let mut best_abs = None;
    let mut saw_wrong_page1 = false;
    let found = table.find(fkeys::hash(gpa0, rip, context), |cand_id| {
        template_match(
            &block_by_id,
            cand_id,
            rip,
            gpa0,
            context,
            pic_mode,
            gens,
            gen_wrapped,
            &mut page1,
            &mut best_abs,
            &mut saw_wrong_page1,
        )
    });
    if let Some(id) = found {
        return (Some(id), saw_wrong_page1);
    }
    if let Some(abs_id) = best_abs {
        let a = block_by_id(abs_id);
        if state_acquire(a) & (BLOCK_READY | BLOCK_DEAD) == BLOCK_READY
            && gens_live_in(gens, a, gen_wrapped())
            && a.flags & DEAD == 0
        {
            return (Some(abs_id), saw_wrong_page1);
        }
    }
    (None, saw_wrong_page1)
}

/// Queries `table` via `execute_match`, returning `(Some((id, flags1)), remapped)` on hit.
#[allow(clippy::too_many_arguments)]
pub fn find_executable<'a>(
    table: &Table<'_>,
    block_by_id: impl Fn(u32) -> &'a Block,
    rip: u64,
    gpa0: u64,
    context: u64,
    gens: &[AtomicU32],
    gen_wrapped: &impl Fn() -> u64,
    mut page1: impl FnMut(u64) -> MappedPage,
) -> (Option<(u32, Option<u32>)>, bool) {
    let mut matched_flags1 = None;
    let mut remapped = false;
    let found = table.find(fkeys::hash(gpa0, rip, context), |cand_id| {
        let (probe, flags1, r) =
            execute_match(&block_by_id, cand_id, rip, gpa0, context, gens, gen_wrapped, &mut page1);
        remapped |= r;
        if probe == Probe::Match {
            matched_flags1 = flags1;
        }
        probe
    });
    (found.map(|id| (id, matched_flags1)), remapped)
}

/// Pure eligibility check for recordless PIC `shared_at` entry of translation `t` at `rip`.
pub fn shared_at_ok(t: &Block, rip: u64, walked: u32) -> bool {
    let bits32 = natemu_abi::execution::context_bits32(t.context);
    let place = if bits32 {
        natemu_abi::execution::in_32_bits(rip, t.guest_bytes)
    } else {
        pic::reaches(rip & !0xfff)
            && rip
                .checked_add(t.guest_bytes.into())
                .is_some_and(natemu_abi::execution::canonical)
    };
    t.flags & TRANSLATION != 0
        && (t.rip ^ rip) & ((1 << 63) | 0xfff) == 0
        && place
        && walked & GLOBAL == 0
}

/// R7 steps 3-5: drains invalidations, checks flush BEFORE touching `new_id`, checks marks and generations, stores
/// `BLOCK_READY` (`Release`), and publishes `new_id` into `table` (validating any adopted winner).
#[allow(clippy::too_many_arguments)]
pub fn publish_record<'a>(
    table: &Table<'_>,
    block_by_id: impl Fn(u32) -> &'a Block,
    block_ptr_by_id: impl Fn(u32) -> *mut Block,
    gens: &[AtomicU32],
    gen_wrapped: &impl Fn() -> u64,
    new_id: u32,
    placed_epoch: u64,
    missed: u64,
    marked_ok: impl Fn(u64) -> bool,
    extra_live: impl Fn() -> bool,
    mut drain_epoch: impl FnMut() -> u64,
    mut on_commit: impl FnMut(),
    mut on_ready: impl FnMut(u32),
    mut retire: impl FnMut(u32),
) -> PublishOutcome {
    let now_epoch = drain_epoch();
    if now_epoch != placed_epoch || now_epoch != missed {
        return PublishOutcome::Flushed;
    }
    let key = {
        let b = block_by_id(new_id);
        debug_assert_eq!(state_acquire(b), BLOCK_UNREADY);
        let marks_live = b
            .source_gpa
            .iter()
            .all(|&g| g == u64::MAX || marked_ok(g));
        if !marks_live
            || !gens_live_in(gens, b, gen_wrapped())
            || b.flags & DEAD != 0
            || !extra_live()
        {
            retire(new_id);
            return PublishOutcome::Stale;
        }
        fkeys::hash(b.source_gpa[0], b.rip, b.context)
    };
    on_commit();
    // SAFETY: `new_id` is owned by the current arena, `now_epoch == placed_epoch`, and no `&Block` borrow is live.
    unsafe { store_ready(block_ptr_by_id(new_id)) };
    on_ready(new_id);
    let published = {
        let b = block_by_id(new_id);
        table.publish(key, new_id, |cand_id| {
            publish_probe(b, block_by_id(cand_id), gens, gen_wrapped())
        })
    };
    match published {
        Published::Here => PublishOutcome::Ready(new_id),
        Published::Adopt(existing_id) => {
            retire(new_id);
            let existing = block_by_id(existing_id);
            let ex_marks = existing
                .source_gpa
                .iter()
                .all(|&g| g == u64::MAX || marked_ok(g));
            if state_acquire(existing) & (BLOCK_READY | BLOCK_DEAD) == BLOCK_READY
                && ex_marks
                && gens_live_in(gens, existing, gen_wrapped())
                && existing.flags & DEAD == 0
                && extra_live()
            {
                PublishOutcome::Ready(existing_id)
            } else {
                PublishOutcome::Stale
            }
        }
        Published::Full => {
            retire(new_id);
            PublishOutcome::Full
        }
    }
}

/// Whether a handoff `WalkCache` captured at `(rip, context, cr3, generation, tlb_epoch, invlpg_serial)` remains current.
#[inline(always)]
pub const fn carry_walk_current(
    carried: (u64, u64, u64, u64, u64, u64),
    current: (u64, u64, u64, u64, u64, u64),
) -> bool {
    carried.0 == current.0
        && carried.1 == current.1
        && carried.2 == current.2
        && carried.3 == current.3
        && carried.4 == current.4
        && carried.5 == current.5
}

/// Outcome of checking a pooled entry's second-page walk, guest bytes, and flush currency.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PooledCurrency {
    Proceed,
    Flushed,
    Refused(usize),
}

/// Verifies a pooled entry's second-page walk (if crossing), volatile guest prefix bytes, and post-walk/drain
/// generation currency. Checks `generation` / `missed` immediately after `apply_second` and after `drain_generation`
/// before returning `Refused(BYTES)` or `Proceed`, including when `fetch_fault0_set` or `still_unmapped` short-circuits
/// before `same_bytes`, so a pending flush always takes precedence over `Refused(BYTES)`.
#[allow(clippy::too_many_arguments)]
pub fn verify_pooled_bytes_and_currency<C>(
    ctx: &mut C,
    crosses: bool,
    fetch1_unmapped: bool,
    fetch_fault0_set: bool,
    generation: u64,
    missed: u64,
    mut apply_second: impl FnMut(&mut C) -> (u64, bool),
    mut same_bytes: impl FnMut(&mut C) -> bool,
    mut drain_generation: impl FnMut(&mut C) -> u64,
) -> PooledCurrency {
    use natemu_abi::execution::cache::pool_refusal as why;
    if crosses && fetch1_unmapped {
        if fetch_fault0_set {
            let gen_after_drain = drain_generation(ctx);
            return if gen_after_drain != generation || gen_after_drain != missed {
                PooledCurrency::Flushed
            } else {
                PooledCurrency::Refused(why::BYTES)
            };
        }
        let (gen_after_second, still_unmapped) = apply_second(ctx);
        if gen_after_second != generation || gen_after_second != missed {
            return PooledCurrency::Flushed;
        }
        if still_unmapped {
            let gen_after_drain = drain_generation(ctx);
            return if gen_after_drain != generation || gen_after_drain != missed {
                PooledCurrency::Flushed
            } else {
                PooledCurrency::Refused(why::BYTES)
            };
        }
    }
    let bytes_ok = same_bytes(ctx);
    let gen_after_drain = drain_generation(ctx);
    if gen_after_drain != generation || gen_after_drain != missed {
        return PooledCurrency::Flushed;
    }
    if !bytes_ok {
        return PooledCurrency::Refused(why::BYTES);
    }
    PooledCurrency::Proceed
}

/// SplitMix64 hash of `(rip, context)` for `REMAP_INDEX` set indexing and 32-bit tagging.
#[inline(always)]
pub fn remap_hash(rip: u64, context: u64) -> u64 {
    let mut z = (rip ^ context.rotate_left(29)).wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Set index `[0, REMAP_INDEX_SETS)` and 32-bit tag for `(rip, context)` in `REMAP_INDEX` / `REMAP_OVERFLOW`.
#[inline(always)]
pub fn remap_set_and_tag(rip: u64, context: u64) -> (usize, u32) {
    let h = remap_hash(rip, context);
    (
        (h as usize) & (natemu_abi::execution::cache::REMAP_INDEX_SETS - 1),
        (h >> 32) as u32,
    )
}

#[inline]
pub fn pack_remap_slot(tag32: u32, id: u32) -> u64 {
    (u64::from(tag32) << 32) | u64::from(id)
}

/// Linear-head bucket index `[0, LINEAR_BUCKETS)` for linear page `page`.
#[inline(always)]
pub fn lbucket(page: u64) -> usize {
    (page.wrapping_mul(0x9e37_79b9_7f4a_7c15)
        >> (64 - natemu_abi::execution::cache::LINEAR_BUCKETS.trailing_zeros())) as usize
}

/// The linear pages of `b`'s first and last guest byte (all of its bytes: a block's source is at most two pages).
#[inline(always)]
pub fn lpages(b: &Block) -> [u64; 2] {
    [
        b.rip >> 12,
        b.rip.wrapping_add(u64::from(b.guest_bytes).max(1) - 1) >> 12,
    ]
}

#[inline(always)]
pub fn remap_overflow_get_in(overflow: &[u8], set_idx: usize) -> bool {
    debug_assert!(set_idx < natemu_abi::execution::cache::REMAP_INDEX_SETS);
    (overflow[set_idx >> 3] >> (set_idx & 7)) & 1 != 0
}

#[inline(always)]
pub fn remap_overflow_set_in(overflow: &mut [u8], set_idx: usize) {
    debug_assert!(set_idx < natemu_abi::execution::cache::REMAP_INDEX_SETS);
    overflow[set_idx >> 3] |= 1 << (set_idx & 7);
}

/// Advances TLB flush epoch state (`epoch`, and `global_epoch` / `global_flushes` when `global`).
/// On a global flush (`global == true`), zero blocks remain current, so `REMAP_OVERFLOW` (`remap_overflow`)
/// is cleared because `current_at` cannot miss any current block until new current blocks overflow a set.
#[inline(always)]
pub fn tlb_flush_state(
    global: bool,
    epoch: &mut u64,
    global_epoch: &mut u64,
    global_flushes: &mut u64,
    remap_overflow: &mut [u8],
) {
    *epoch += 1;
    if global {
        *global_epoch = *epoch;
        *global_flushes += 1;
        remap_overflow.fill(0);
    }
}

/// Inserts or updates `(rip, context) -> (tag32, id)` in `ways` (4-way set), scanning all 4 ways first for an
/// existing matching key (only dereferencing `block_by_id` when `tag32` matches) so an earlier empty way never
/// duplicates a key in a later way. `REMAP_OVERFLOW` serves `current_at_in` exclusively (falling back in bounded
/// O(bucket chain) to `LINEAR_HEADS[lbucket(rip >> 12)]`):
/// - On same-key match, updates `ways[w] = pack_remap_slot(tag32, id)` and returns `cur != id && live && current_cand`
///   (overflow is only needed when replacing a distinct live current record that `current_at_in` might still need to find).
/// - Otherwise if an empty slot exists (`first_empty`), writes `ways[w] = pack_remap_slot(tag32, id)` and returns `false`
///   without dereferencing any non-matching occupied way.
/// - Otherwise scans `ways` for the first dead, unready, non-current, or stale-gen victim, evicts it immediately, and
///   returns `false` without setting `REMAP_OVERFLOW`.
/// - Only when all 4 ways hold distinct live current records, evicts `w = (id as usize) & (REMAP_INDEX_WAYS - 1)`
///   and returns `true` so the caller sets `REMAP_OVERFLOW`.
#[allow(clippy::too_many_arguments)]
pub fn remap_record_in<'a>(
    ways: &mut [u64],
    rip: u64,
    context: u64,
    tag32: u32,
    id: u32,
    meta_used: u64,
    block_by_id: impl Fn(u32) -> &'a Block,
    gens: &[AtomicU32],
    gen_wrapped: u64,
    is_current: impl Fn(&Block) -> bool,
) -> bool {
    use natemu_abi::execution::cache::REMAP_INDEX_WAYS;
    debug_assert_eq!(ways.len(), REMAP_INDEX_WAYS);
    let mut first_empty = None;
    for (w, slot) in ways.iter().enumerate() {
        let raw = *slot;
        let cur = raw as u32;
        if cur == 0 || (u64::from(cur) << 4) >= meta_used {
            first_empty.get_or_insert(w);
            continue;
        }
        if (raw >> 32) as u32 != tag32 {
            continue;
        }
        let cb = block_by_id(cur);
        let st = state_acquire(cb);
        if st & (BLOCK_READY | BLOCK_DEAD) == BLOCK_READY
            && cb.rip == rip
            && cb.context == context
        {
            let overflow = cur != id
                && cb.flags & DEAD == 0
                && is_current(cb)
                && gens_live_in(gens, cb, gen_wrapped);
            ways[w] = pack_remap_slot(tag32, id);
            return overflow;
        }
    }
    if let Some(w) = first_empty {
        ways[w] = pack_remap_slot(tag32, id);
        return false;
    }
    for slot in ways.iter_mut() {
        let cur = *slot as u32;
        let cb = block_by_id(cur);
        let st = state_acquire(cb);
        if st & (BLOCK_READY | BLOCK_DEAD) != BLOCK_READY
            || cb.flags & DEAD != 0
            || !is_current(cb)
            || !gens_live_in(gens, cb, gen_wrapped)
        {
            *slot = pack_remap_slot(tag32, id);
            return false;
        }
    }
    let w = (id as usize) & (REMAP_INDEX_WAYS - 1);
    ways[w] = pack_remap_slot(tag32, id);
    true
}

/// Probes the 4 ways of `REMAP_INDEX` for `(rip, context)` (skipping tag mismatches before `block_by_id`) and, if not
/// found and `overflowed` is true, falls back to scanning `LINEAR_HEADS[lbucket(rip >> 12)]` (starting from `lhead_id`)
/// with `state_acquire` before payload fields and `is_current` before `gens_live_in`.
#[allow(clippy::too_many_arguments)]
pub fn current_at_in<'a>(
    ways: &mut [u64],
    overflowed: bool,
    lhead_id: u32,
    rip: u64,
    context: u64,
    tag32: u32,
    meta_used: u64,
    block_by_id: impl Fn(u32) -> &'a Block,
    gens: &[AtomicU32],
    gen_wrapped: u64,
    is_current: impl Fn(&Block) -> bool,
) -> Option<&'a Block> {
    use natemu_abi::execution::cache::REMAP_INDEX_WAYS;
    debug_assert_eq!(ways.len(), REMAP_INDEX_WAYS);
    for slot in ways.iter_mut() {
        let raw = *slot;
        let cur = raw as u32;
        if cur == 0 || (raw >> 32) as u32 != tag32 || (u64::from(cur) << 4) >= meta_used {
            continue;
        }
        let b = block_by_id(cur);
        let st = state_acquire(b);
        if st & BLOCK_DEAD != 0 || (st & BLOCK_READY != 0 && b.flags & DEAD != 0) {
            *slot = 0;
            continue;
        }
        if st & (BLOCK_READY | BLOCK_DEAD) == BLOCK_READY
            && b.flags & (DEAD | TRANSLATION | INTERPRETED) == 0
            && b.rip == rip
            && b.context == context
            && is_current(b)
            && gens_live_in(gens, b, gen_wrapped)
        {
            return Some(b);
        }
    }
    if overflowed {
        let h = lbucket(rip >> 12);
        let mut cur = lhead_id;
        while cur != 0 {
            let b = block_by_id(cur);
            let st = state_acquire(b);
            if st & (BLOCK_READY | BLOCK_DEAD) == 0 {
                break;
            }
            if st & (BLOCK_READY | BLOCK_DEAD) == BLOCK_READY
                && b.flags & (DEAD | TRANSLATION | INTERPRETED) == 0
                && b.rip == rip
                && b.context == context
                && is_current(b)
                && gens_live_in(gens, b, gen_wrapped)
            {
                return Some(b);
            }
            let pages = lpages(b);
            let k = usize::from(lbucket(pages[0]) != h);
            cur = b.lnext[k];
        }
    }
    None
}

/// Probes `ways` (O(1), read-only) for a live ready executable block at `(rip, context)` whose
/// `source_gpa[0] != gpa0 & !0xfff`. `Control::remapped` is a diagnostic counter (collision forgets a record, just
/// like `ENTERED_AT`).
#[allow(clippy::too_many_arguments)]
pub fn remap_check_in<'a>(
    ways: &[u64],
    rip: u64,
    context: u64,
    tag32: u32,
    gpa0: u64,
    meta_used: u64,
    block_by_id: impl Fn(u32) -> &'a Block,
    gens: &[AtomicU32],
    gen_wrapped: u64,
) -> bool {
    use natemu_abi::execution::cache::REMAP_INDEX_WAYS;
    debug_assert_eq!(ways.len(), REMAP_INDEX_WAYS);
    let page0 = gpa0 & !0xfff;
    let is_remapped = |b: &Block| {
        state_acquire(b) == BLOCK_READY
            && b.flags & (DEAD | TRANSLATION | INTERPRETED | STEP) == 0
            && b.rip == rip
            && b.context == context
            && b.source_gpa[0] != page0
            && gens_live_in(gens, b, gen_wrapped)
    };
    for &raw in ways {
        let cur = raw as u32;
        if cur == 0 || (raw >> 32) as u32 != tag32 || (u64::from(cur) << 4) >= meta_used {
            continue;
        }
        if is_remapped(block_by_id(cur)) {
            return true;
        }
    }
    false
}

/// Probes `ways` (O(1)) for a matching candidate block ID in `REMAP_INDEX`.
pub fn has_lookup_candidate_remap_in(
    ways: &[u64],
    tag32: u32,
    meta_used: u64,
    matches: impl Fn(u32) -> bool,
) -> bool {
    use natemu_abi::execution::cache::REMAP_INDEX_WAYS;
    debug_assert_eq!(ways.len(), REMAP_INDEX_WAYS);
    for &raw in ways {
        let id = raw as u32;
        if id != 0
            && (raw >> 32) as u32 == tag32
            && (u64::from(id) << 4) < meta_used
            && matches(id)
        {
            return true;
        }
    }
    false
}

/// Returns whether a `SYSTEM` instruction kind belongs in `SYS_L2` (syscall/trap-return class only).
#[inline(always)]
pub fn is_sys_l2_kind(kind: u32) -> bool {
    use natemu_abi::execution::system;
    matches!(
        kind,
        system::SYSCALL | system::SYSRET | system::SYSENTER | system::INT | system::IRET
    )
}

#[inline(always)]
pub fn sys_l2_hash(rip: u64, context: u64) -> usize {
    use natemu_abi::execution::cache::SYS_L2_ENTRIES;
    let h = rip ^ context.rotate_left(47);
    (h.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (64 - SYS_L2_ENTRIES.trailing_zeros())) as usize
}

/// Inserts `(rip, id)` into `table` (`SYS_L2`), capping live entries at `SYS_L2_MAX` and incrementing
/// `dropped` on saturation.
pub fn sys_l2_insert_in(
    table: &mut [[u64; 2]],
    entries: &mut u64,
    dropped: &mut u64,
    rip: u64,
    context: u64,
    id: u32,
) {
    use natemu_abi::execution::cache::{SYS_L2_ENTRIES, SYS_L2_MAX};
    debug_assert_eq!(table.len(), SYS_L2_ENTRIES);
    let id = u64::from(id);
    let mask = SYS_L2_ENTRIES - 1;
    let mut i = sys_l2_hash(rip, context);
    for _ in 0..SYS_L2_ENTRIES {
        let [key, cur] = table[i];
        if cur == 0 {
            if *entries >= SYS_L2_MAX as u64 {
                *dropped += 1;
                return;
            }
            table[i] = [rip, id];
            *entries += 1;
            return;
        }
        if key == rip && cur == id {
            return;
        }
        i = (i + 1) & mask;
    }
    *dropped += 1;
}

/// Clears `SYS_L2` (`SYS_L2_ENTRIES * 16` bytes) and resets `c.sys_l2_entries` when `c.sys_l2_entries != 0`,
/// preserving `c.sys_l2_dropped` monotonically across cache resets so mid-run saturation drops remain visible.
#[inline(always)]
pub fn reset_sys_l2(c: &mut natemu_abi::execution::cache::Control, table_bytes: &mut [u8]) {
    use natemu_abi::execution::cache::SYS_L2_ENTRIES;
    debug_assert_eq!(table_bytes.len(), SYS_L2_ENTRIES * 16);
    if c.sys_l2_entries != 0 {
        table_bytes.fill(0);
        c.sys_l2_entries = 0;
    }
}

/// Probes `table` (`SYS_L2`) for `(rip, context)` and returns the matching ready, live, non-translation block.
#[allow(dead_code)]
pub fn sys_l2_find_in<'a>(
    table: &[[u64; 2]],
    rip: u64,
    context: u64,
    block_by_id: impl Fn(u32) -> &'a Block,
    gens: &[AtomicU32],
    gen_wrapped: u64,
) -> Option<&'a Block> {
    use natemu_abi::execution::cache::SYS_L2_ENTRIES;
    debug_assert_eq!(table.len(), SYS_L2_ENTRIES);
    let mask = SYS_L2_ENTRIES - 1;
    let mut i = sys_l2_hash(rip, context);
    for _ in 0..SYS_L2_ENTRIES {
        let [key, id] = table[i];
        if id == 0 {
            break;
        }
        let b = block_by_id(id as u32);
        let st = state_acquire(b);
        if st & (BLOCK_READY | BLOCK_DEAD) == BLOCK_READY
            && key == rip
            && b.rip == rip
            && b.context == context
            && b.flags & (DEAD | TRANSLATION | INTERPRETED) == 0
            && gens_live_in(gens, b, gen_wrapped)
        {
            return Some(b);
        }
        i = (i + 1) & mask;
    }
    None
}
