//! EL1 Tier-0 asynchronous Tier-1 promotion: EL1's half.
//!
//! When a hot Tier-0 block triggers `svc::PROMOTE` ([`promote`]):
//! - Skips any block already `BLOCK_NO_PROMOTE`, `BLOCK_SUPERSEDED`, or dead.
//! - Checks shared L2 for a live `!TIER0` (`l2_holds_tier1`) block first: if already promoted by a peer, marks the
//!   Tier-0 block `BLOCK_SUPERSEDED` and forwards it immediately without posting a duplicate request.
//! - Otherwise posts a `Request` carrying `tier0_id`, `frames: [gpa0, gpa1]`, `generation`, `slot_epoch`, and
//!   trusted CPU inputs into this vCPU's request ring, waking workers only when `TIER0_ASLEEP != 0`. Under
//!   `debug.translation.tier0_wait`, issues `REQUEST_ASYNC_WAIT` (leaving the store barrier cleanly) and installs the
//!   result synchronously.
//!
//! On EL1 entries (`find_from`, with `miss_fast`/`guard_miss_fast`/`link_fast` declining only when `results_pending()`
//! is true), [`install`] drains self-contained `Completion` entries without ever indexing back into the request ring
//! (`promotes_stale_seq` is structurally 0):
//! - `POOLED` fetches from `Pool` by position, peeks `gpa0` (and `gpa1` if cross-page) via `page_record`, marks source
//!   frames and verifies `PAGE_GENS` + prefix bytes + invalidations, places via `cache::copy_pooled` into Tier-1 chunks,
//!   marks `tier0_id` `BLOCK_SUPERSEDED`, updates L1, and runs R2-safe `cache::forward_tier0`.
//! - `SYNC` or `FAILED` latches `BLOCK_NO_PROMOTE` on `tier0_id` (`Release`) so refused promotions never re-ask.

use super::*;
use core::sync::atomic::{
    AtomicU64,
    Ordering::{Acquire, Release, SeqCst},
};
use natemu_abi::tier0_rings::{self as rings, Completion, Header, Request, count};

fn header() -> *mut Header {
    cache::lookup_area::<Header>(area::TIER0_RINGS)
}

fn word(at: *mut u64) -> &'static AtomicU64 {
    // SAFETY: `at` is an aligned word inside this vCPU's `TIER0_RINGS` header (EL1 read/write).
    unsafe { AtomicU64::from_ptr(at) }
}

fn request_at(seq: u64) -> *mut Request {
    let i = seq as usize % rings::REQUESTS;
    cache::lookup_area::<Request>(area::TIER0_RINGS + rings::REQUESTS_AT + i * size_of::<Request>())
}

fn completion_at(seq: u64) -> *const Completion {
    let i = seq as usize % rings::COMPLETIONS;
    cache::lookup_area::<Completion>(area::TIER0_RINGS + rings::COMPLETIONS_AT + i * size_of::<Completion>())
}

fn bump(k: usize) {
    // SAFETY: EL1 is the sole writer of `Header::counts`.
    unsafe { (*header()).counts[k] += 1 };
}

/// Outcome of [`try_promote_fast`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FastPromote {
    Posted,
    PostedNeedWake,
    Declined,
}

fn asleep() -> &'static AtomicU64 {
    // SAFETY: `GLOBAL_VA + TIER0_ASLEEP` is 64-byte aligned and mapped EL1 read/write in every vCPU.
    unsafe { AtomicU64::from_ptr((area::GLOBAL_VA + area::TIER0_ASLEEP as u64) as *mut u64) }
}

/// Lock-free check whether promotion worker threads are currently parked asleep.
#[inline(always)]
pub(crate) fn workers_asleep() -> bool {
    asleep().load(SeqCst) != 0
}

/// Wakes parked promotion worker threads if `TIER0_ASLEEP != 0`.
pub(crate) fn wake_if_asleep(s: &mut State) {
    if workers_asleep() {
        bump(count::WAKES);
        exit(s, rings::REQUEST_ASYNC_WAKE);
    }
}

fn permanently_fenced(s: &State, rip: u64, guest_bytes: u32) -> bool {
    let (pool_mode, reuse_mode, index_slots, reuse_fences) = {
        let ctrl = cache::control();
        (ctrl.pool, ctrl.reuse, ctrl.pool_layout[0], ctrl.reuse_fences)
    };
    let min_crosses = (rip & 4095) + u64::from(guest_bytes) > 4096;
    pool_mode == area::POOL_OFF
        || reuse_mode == cache::REUSE_OFF
        || index_slots == 0
        || reuse_fences
            .iter()
            .any(|&f| natemu_abi::execution::reuse_fenced(rip, min_crosses, f))
        || (s.stop_at != u64::MAX
            && natemu_abi::execution::reuse_fenced(rip, min_crosses, [s.stop_at, s.stop_at.wrapping_add(1)]))
}

unsafe fn write_request_slot(
    s: &State,
    h: *mut Header,
    tail: u64,
    rip: u64,
    context: u64,
    frames: [u64; 2],
    tier0_id: u32,
) {
    let request = Request {
        rip,
        context,
        frames,
        generation: s.generation,
        slot_epoch: current_slot_epoch(),
        seq: tail as u32,
        tier0_id,
        tier0_epoch: cache::tier0_half_epoch_for_id(tier0_id) as u32,
        ..Request::default()
    }
    .with_inputs(&s.cpu);
    // SAFETY: entry slot is below `head + REQUESTS`, published by the `Release` store to `request_tail`.
    unsafe {
        request_at(tail).write_volatile(request);
        word(&raw mut (*h).request_tail).store(tail.wrapping_add(1), Release);
    }
    bump(count::POSTED);
    cache::control().tier0_stats.promotes_posted += 1;
}

/// Fast lock-free check whether any promotion completions await consumption in this vCPU's ring.
#[inline(always)]
pub(crate) fn results_pending() -> bool {
    let h = header();
    // SAFETY: `Header` lives in mapped `TIER0_RINGS`; only `completion_tail` is host-written (`Acquire` load pairs with
    // the host's `Release` store), and `completion_head` is EL1-owned.
    unsafe { word(&raw mut (*h).completion_tail).load(Acquire) != (*h).completion_head }
}

fn current_slot_epoch() -> u64 {
    let slot = crate::tables::current_slot();
    let epoch = cache::control().page_slot_epochs.get(slot).copied().unwrap_or(0).max(1);
    rings::slot_epoch(slot, epoch)
}

fn page_resolve_for_promote(s: &mut State, va: u64) -> Option<u64> {
    if let Some(((gpa, _), _)) = page_record::answer_or_walk(s, va) {
        return Some(gpa);
    }
    if cfg!(feature = "page-study") || cache::control().pages != area::PAGES_ON {
        return page_translation(s, va, natemu_abi::page_study::REVAL)
            .ok()
            .map(|(g, _)| g);
    }
    None
}

fn page_peek_for_install(s: &mut State, va: u64) -> Option<(u64, u32)> {
    if let Some(ans) = page_record::answer_peek(s, va) {
        return Some(ans);
    }
    if let Some((ans, _)) = page_record::answer_or_walk(s, va) {
        return Some(ans);
    }
    if cfg!(feature = "page-study") || cache::control().pages != area::PAGES_ON {
        return page_translation(s, va, natemu_abi::page_study::REVAL).ok();
    }
    None
}

/// Handles `svc::PROMOTE` for `tier0_id`: checks eligibility & L2 for an existing live Tier-1 block, otherwise posts
/// an asynchronous promotion request and optionally waits (`debug.translation.tier0_wait`).
pub(crate) fn promote(s: &mut State, tier0_id: u32, rip: u64) {
    bump(count::ASKS);
    take_invalidations(s);
    install(s);
    if !cache::valid_block_id(tier0_id) {
        return;
    }
    let origin_ptr = cache::block_ptr_by_id(tier0_id);
    // SAFETY: `tier0_id` was validated inside `active_record_limit()`; read fields via raw `*mut Block` (no `&Block`).
    let (flags, context, origin_gpa0, origin_guest_bytes, code) = unsafe {
        (
            (*origin_ptr).flags,
            (*origin_ptr).context,
            (*origin_ptr).source_gpa[0],
            (*origin_ptr).guest_bytes,
            (*origin_ptr).code,
        )
    };
    if !cache::tier0_code_live(flags, code)
        || cache::is_dead_id(tier0_id)
        || cache::state_acquire_id(tier0_id)
            & (cache::BLOCK_NO_PROMOTE
                | cache::BLOCK_SUPERSEDED
                | cache::BLOCK_DEAD
                | cache::BLOCK_PROMOTING
                | cache::BLOCK_SYNC_PROMOTE)
            != 0
        || flags & cache::TIER0 == 0
    {
        return;
    }
    if s.cpu.code_context() != context
        || s.cpu.code_mode() != Some(CodeMode::Bits64)
        || cache::bits32(context)
        || cache::control().tier0_k == 0
        || cache::control().tier0_k == u32::MAX
    {
        return;
    }
    // Avoid posting promotion requests that are statically refused (`POOL_OFF`, `REUSE_OFF`, `reuse_fences`, or `stop_at`).
    if permanently_fenced(s, rip, origin_guest_bytes) {
        cache::mark_no_promote_id(tier0_id);
        cache::bypass_tier0_prologue_id(tier0_id);
        return;
    }
    let page0 = rip & !4095;
    let Some(gpa0) = page_resolve_for_promote(s, page0) else {
        bump(count::NO_FRAME);
        cache::control().tier0_stats.promotes_dropped += 1;
        return;
    };
    if !cache::tier0_chunk_live_id(tier0_id)
        || cache::is_dead_id(tier0_id)
        || cache::state_acquire_id(tier0_id)
            & (cache::BLOCK_NO_PROMOTE
                | cache::BLOCK_SUPERSEDED
                | cache::BLOCK_DEAD
                | cache::BLOCK_PROMOTING
                | cache::BLOCK_SYNC_PROMOTE)
            != 0
        || gpa0 != origin_gpa0
    {
        return;
    }
    if flags & cache::TRANSLATION != 0 {
        if let (Some(t1_trans), _) = cache::template(rip, gpa0, context, |va| {
            match page_resolve_for_promote(s, va) {
                Some(gpa1) => cache::MappedPage::Ok(gpa1, 0),
                None => cache::MappedPage::No,
            }
        }) && t1_trans.flags & (cache::TRANSLATION | cache::TIER0) == cache::TRANSLATION
            && !cache::is_superseded(t1_trans)
        {
            let t1_id = cache::id_of(t1_trans);
            bump(count::IN_L2);
            if !cache::is_superseded_id(tier0_id) {
                cache::mark_superseded_id(tier0_id);
                cache::control().tier0_stats.promotes_upgraded += 1;
            }
            cache::forward_tier0(tier0_id, t1_id, s.generation);
            return;
        }
    } else if let Some(tier1_id) =
        cache::l2_holds_tier1(rip, context, gpa0, |va| page_record::answer_peek(s, va))
    {
        bump(count::IN_L2);
        if !cache::is_superseded_id(tier0_id) {
            cache::mark_superseded_id(tier0_id);
            cache::control().tier0_stats.promotes_upgraded += 1;
        }
        cache::forward_tier0(tier0_id, tier1_id, s.generation);
        return;
    }
    let next = page0.wrapping_add(4096);
    let gpa1 = if natemu_abi::execution::canonical(next) {
        page_record::answer_peek(s, next)
            .map(|(g, _)| g)
            .or_else(|| page_resolve_for_promote(s, next))
            .unwrap_or(u64::MAX)
    } else {
        u64::MAX
    };
    install(s);
    // Re-check origin currency after page-1 walk and completion drain in case `tier0_id` was already promoted or invalidated.
    if !cache::tier0_chunk_live_id(tier0_id)
        || cache::is_dead_id(tier0_id)
        || cache::state_acquire_id(tier0_id)
            & (cache::BLOCK_NO_PROMOTE
                | cache::BLOCK_SUPERSEDED
                | cache::BLOCK_DEAD
                | cache::BLOCK_PROMOTING
                | cache::BLOCK_SYNC_PROMOTE)
            != 0
    {
        return;
    }
    if !cache::claim_promoting_id(tier0_id) {
        return;
    }
    let Some(seq) = post(s, rip, context, [gpa0, gpa1], tier0_id) else {
        cache::clear_promoting_id(tier0_id);
        if cache::control().tier0_k == 1 {
            exit(s, rings::REQUEST_ASYNC_WAKE);
            install(s);
        }
        return;
    };
    cache::bypass_tier0_prologue_id(tier0_id);
    if cache::control().tier0_wait != 0 {
        wait(s, seq);
    }
}

fn post(s: &mut State, rip: u64, context: u64, frames: [u64; 2], tier0_id: u32) -> Option<u64> {
    let h = header();
    // SAFETY: EL1 is the sole writer of `request_tail`.
    let tail = unsafe { (*h).request_tail };
    let head = unsafe { word(&raw mut (*h).request_head) }.load(Acquire);
    let comp_head = unsafe { word(&raw mut (*h).completion_head) }.load(Acquire);
    let in_flight = tail.wrapping_sub(comp_head);
    if tail.wrapping_sub(head) >= rings::REQUESTS as u64 || in_flight >= rings::COMPLETIONS as u64 {
        bump(count::RING_FULL);
        cache::control().tier0_stats.promotes_dropped += 1;
        if asleep().load(SeqCst) != 0 {
            bump(count::WAKES);
            exit(s, rings::REQUEST_ASYNC_WAKE);
        }
        return None;
    }
    unsafe { write_request_slot(s, h, tail, rip, context, frames, tier0_id) };
    // Store-load fence orders `request_tail` before reading `TIER0_ASLEEP`.
    core::sync::atomic::fence(SeqCst);
    if asleep().load(SeqCst) != 0 {
        bump(count::WAKES);
        exit(s, rings::REQUEST_ASYNC_WAKE);
    }
    Some(tail)
}

/// Lock-free, walk-free, HVC-free promotion post for [`promote_fast`] and [`link_fast`].
/// Declines without mutating state whenever any precondition, `page_record` peek, ring capacity, or
/// `TIER0_ASLEEP` requires the full path; returns [`FastPromote::PostedNeedWake`] only if `TIER0_ASLEEP`
/// transitioned to `1` in the window between the pre-check and the `SeqCst` fence after posting.
pub(crate) fn try_promote_fast(s: &mut State, tier0_id: u32, rip: u64) -> FastPromote {
    if cache::control().tier0_wait != 0
        || results_pending()
        || s.cpu.code_mode() != Some(CodeMode::Bits64)
        || cache::control().tier0_k == 0
        || cache::control().tier0_k == u32::MAX
        || !cache::valid_block_id(tier0_id)
    {
        return FastPromote::Declined;
    }
    let origin_ptr = cache::block_ptr_by_id(tier0_id);
    // SAFETY: `tier0_id` was validated inside `valid_block_id`; read fields via raw `*mut Block`.
    let (flags, context, origin_gpa0, origin_guest_bytes, code) = unsafe {
        (
            (*origin_ptr).flags,
            (*origin_ptr).context,
            (*origin_ptr).source_gpa[0],
            (*origin_ptr).guest_bytes,
            (*origin_ptr).code,
        )
    };
    const SKIP_STATE: u32 = cache::BLOCK_NO_PROMOTE
        | cache::BLOCK_SUPERSEDED
        | cache::BLOCK_DEAD
        | cache::BLOCK_PROMOTING
        | cache::BLOCK_SYNC_PROMOTE;
    if flags & cache::TIER0 == 0
        || !cache::tier0_code_live(flags, code)
        || s.cpu.code_context() != context
        || cache::bits32(context)
        || cache::is_dead_id(tier0_id)
        || cache::state_acquire_id(tier0_id) & SKIP_STATE != 0
        || permanently_fenced(s, rip, origin_guest_bytes)
    {
        return FastPromote::Declined;
    }
    let page0 = rip & !4095;
    let Some((gpa0, _)) = page_record::answer_peek(s, page0) else {
        return FastPromote::Declined;
    };
    if gpa0 != origin_gpa0 {
        return FastPromote::Declined;
    }
    let next = page0.wrapping_add(4096);
    let gpa1 = if natemu_abi::execution::canonical(next) {
        match page_record::answer_peek(s, next) {
            Some((g, _)) => g,
            None if (rip & 4095) >= 3584 => return FastPromote::Declined,
            None => u64::MAX,
        }
    } else {
        u64::MAX
    };
    let h = header();
    // SAFETY: EL1 is the sole writer of `request_tail`.
    let tail = unsafe { (*h).request_tail };
    let head = unsafe { word(&raw mut (*h).request_head) }.load(Acquire);
    let comp_head = unsafe { word(&raw mut (*h).completion_head) }.load(Acquire);
    if tail.wrapping_sub(head) >= rings::REQUESTS as u64
        || tail.wrapping_sub(comp_head) >= rings::COMPLETIONS as u64
        || workers_asleep()
    {
        return FastPromote::Declined;
    }
    if !cache::claim_promoting_id(tier0_id) {
        return FastPromote::Declined;
    }
    if !cache::tier0_chunk_live_id(tier0_id)
        || cache::is_dead_id(tier0_id)
        || cache::state_acquire_id(tier0_id)
            & (cache::BLOCK_NO_PROMOTE | cache::BLOCK_SUPERSEDED | cache::BLOCK_DEAD | cache::BLOCK_SYNC_PROMOTE)
            != 0
    {
        cache::clear_promoting_id(tier0_id);
        return FastPromote::Declined;
    }
    bump(count::ASKS);
    unsafe { write_request_slot(s, h, tail, rip, context, [gpa0, gpa1], tier0_id) };
    cache::bypass_tier0_prologue_id(tier0_id);
    core::sync::atomic::fence(SeqCst);
    if workers_asleep() {
        FastPromote::PostedNeedWake
    } else {
        FastPromote::Posted
    }
}

#[inline(never)]
fn exit(s: &mut State, kind: u64) {
    let prev = cache::barrier_leave_host(s);
    (s.request, s.reply) = (kind, NONE);
    let bytes = size_of::<State>();
    unsafe {
        copy_record(record().cast(), (&raw const *s).cast(), bytes);
        let p = crate::perf::enter(crate::perf::HOST);
        asm!("dsb sy", "hvc #{imm}", imm = const TRANSLATE_HVC);
        crate::perf::leave(p);
        copy_record((&raw mut *s).cast(), record().cast(), bytes);
    }
    cache::barrier_return_host(s, prev);
    s.request = NONE;
    if s.reply != rings::REPLY_ASYNC {
        halt(s, stop::BAD_REPLY);
    }
}

fn wait(s: &mut State, seq: u64) {
    bump(count::WAITS);
    // SAFETY: `wait_seq` is EL1-written before `REQUEST_ASYNC_WAIT`.
    unsafe { (*header()).wait_seq = seq };
    exit(s, rings::REQUEST_ASYNC_WAIT);
    install(s);
}

/// Drains pending asynchronous promotion completions for this vCPU at an EL1 entry.
pub(crate) fn install(s: &mut State) {
    #[cfg(feature = "io-test-hooks")]
    if cache::control().guard_stop_break[0] != 0 {
        return;
    }
    if !results_pending() {
        return;
    }
    let h = header();
    let tail = unsafe { word(&raw mut (*h).completion_tail) }.load(Acquire);
    let mut head = unsafe { (*h).completion_head };
    while head != tail {
        // SAFETY: host wrote entry before `completion_tail` release and will not overwrite while `head != tail`.
        let c = unsafe { completion_at(head).read_volatile() };
        head = head.wrapping_add(1);
        unsafe { word(&raw mut (*h).completion_head).store(head, Release) };
        completed(s, &c);
    }
}

fn origin_block_id(c: &Completion, current_generation: u64) -> Option<u32> {
    if c.generation != current_generation
        || !cache::valid_block_id(c.tier0_id)
        || c.tier0_epoch != (cache::tier0_half_epoch_for_id(c.tier0_id) as u32)
    {
        return None;
    }
    let p = cache::block_ptr_by_id(c.tier0_id);
    // SAFETY: `c.tier0_id` was validated via `cache::valid_block_id`; read immutable identifying fields via raw `*mut Block`.
    let (flags, rip, context, code) = unsafe { ((*p).flags, (*p).rip, (*p).context, (*p).code) };
    if !cache::tier0_code_live(flags, code) {
        return None;
    }
    let same_rip = if flags & cache::TRANSLATION != 0 {
        ((rip ^ c.rip) & ((1 << 63) | 0xfff)) == 0
    } else {
        rip == c.rip
    };
    (flags & cache::TIER0 != 0 && same_rip && context == c.context).then_some(c.tier0_id)
}

fn completed(s: &mut State, c: &Completion) {
    match c.kind {
        rings::POOLED => {
            bump(count::POOLED);
            placed(s, c);
        }
        rings::SYNC => {
            bump(count::SYNC);
            cache::control().tier0_stats.promotes_sync_rejected += 1;
            if let Some(tier0_id) = origin_block_id(c, s.generation) {
                cache::mark_sync_promote_id(tier0_id);
                cache::clear_promoting_id(tier0_id);
                cache::restore_tier0_prologue_id(tier0_id);
            }
        }
        _ => {
            bump(count::FAILED);
            cache::control().tier0_stats.promotes_sync_rejected += 1;
            if let Some(tier0_id) = origin_block_id(c, s.generation) {
                cache::mark_no_promote_id(tier0_id);
                cache::clear_promoting_id(tier0_id);
                cache::bypass_tier0_prologue_id(tier0_id);
            }
        }
    }
}

fn drop_reason(k: usize) {
    bump(k);
    cache::control().tier0_stats.promotes_dropped += 1;
}

struct CrossSlotHost<'a>(&'a mut State);

impl cache::PlaceHost for CrossSlotHost<'_> {
    fn drain_epoch(&mut self) -> u64 {
        self.0.drain_epoch()
    }
    fn page_answer(&self, _va: u64) -> Option<(u64, u32)> {
        None
    }
    fn record_links(&mut self, made: u64) {
        self.0.record_links(made)
    }
}

fn placed(s: &mut State, c: &Completion) {
    if let Err((k, permanent)) = placed_inner(s, c) {
        if k != count::DROP_L2
            && let Some(tier0_id) = origin_block_id(c, s.generation)
        {
            if permanent {
                cache::mark_no_promote_id(tier0_id);
                cache::clear_promoting_id(tier0_id);
                cache::bypass_tier0_prologue_id(tier0_id);
            } else {
                cache::restore_tier0_prologue_id(tier0_id);
                cache::clear_promoting_id(tier0_id);
            }
        }
        drop_reason(k);
    }
}

fn placed_inner(s: &mut State, c: &Completion) -> Result<(), (usize, bool)> {
    use natemu_abi::pool::{Layout, Pool, Refusal};

    if s.generation != c.generation {
        return Err((count::DROP_EPOCH, false));
    }
    let (pool_mode, reuse_mode, pool_layout) = {
        let ctrl = cache::control();
        (ctrl.pool, ctrl.reuse, ctrl.pool_layout)
    };
    let [index_slots, ring_bytes, control_bytes] = pool_layout;
    if pool_mode == area::POOL_OFF || reuse_mode == cache::REUSE_OFF || index_slots == 0 {
        return Err((count::DROP_REFUSED, true));
    }
    let pool = unsafe {
        Pool::new(
            area::POOL_VA as *mut u8,
            Layout {
                index_slots: index_slots as usize,
                ring_bytes: ring_bytes as usize,
                control_bytes: control_bytes as usize,
            },
        )
    };
    if !pool.enabled() {
        return Err((count::DROP_REFUSED, true));
    }
    let pos = c.pool & ((1 << 48) - 1);
    let expected_guest_bytes = ((c.pool >> 48) & 0xffff) as u32;
    let staging = unsafe { core::slice::from_raw_parts_mut(STAGING_VA as *mut u8, STAGING_BYTES) };
    let e = match pool.fetch(pos, staging) {
        Ok(e) => e,
        Err(Refusal::Overwritten) | Err(_) => return Err((count::DROP_REFUSED, false)),
    };
    if e.context != c.context
        || (e.rip ^ c.rip) & ((1 << 63) | 0xfff) != 0
        || e.guest_bytes == 0
        || e.guest_bytes != expected_guest_bytes
    {
        return Err((count::DROP_REFUSED, false));
    }
    let page_off = (c.rip & 4095) as usize;
    let crosses = page_off + e.guest_bytes as usize > 4096;
    if (page_off + e.prefix.len() > 4096) != crosses || page_off + e.prefix.len() > 8192 {
        return Err((count::DROP_REFUSED, false));
    }
    let code = e.code;
    let word = |at: u64| {
        code.get(at as usize..at as usize + 4)
            .map_or(0, |w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
    };
    if e.links.iter().any(|p| {
        p.offset != 0
            && !natemu_abi::execution::link_point(word, code.len() as u32, p, cache::bits32(c.context))
    }) {
        return Err((count::DROP_REFUSED, false));
    }
    if e.dispatch_exit != 0 && word(u64::from(e.dispatch_exit)) != DISPATCH_PLACEHOLDER {
        return Err((count::DROP_REFUSED, false));
    }
    let reuse_fences = cache::control().reuse_fences;
    let fenced = |fence| natemu_abi::execution::reuse_fenced(c.rip, crosses, fence);
    if reuse_fences.iter().any(|&f| fenced(f))
        || (s.stop_at != u64::MAX && fenced([s.stop_at, s.stop_at.wrapping_add(1)]))
    {
        return Err((count::DROP_REFUSED, true));
    }
    if s.cpu.dr[5] & DR7_ENABLES != 0
        && s.cpu
            .code_breakpoints()
            .any(|a| a >= c.rip && a < c.rip + u64::from(e.guest_bytes))
    {
        return Err((count::DROP_REFUSED, false));
    }

    let same_ctx_slot = current_slot_epoch() == c.slot_epoch
        && s.cpu.code_context() == c.context
        && s.cpu.code_mode() == Some(CodeMode::Bits64);
    let page0 = c.rip & !4095;
    let (gpa0, gpa1, walk) = if same_ctx_slot {
        let Some((g0, flags0)) = page_peek_for_install(s, page0) else {
            return Err((count::DROP_FRAMES, false));
        };
        if g0 != c.frames[0] || !mmio::ram(g0) || guest_ram().range(g0, 4096).is_none() {
            return Err((count::DROP_FRAMES, false));
        }
        let (g1, flags1) = if crosses {
            if c.frames[1] == u64::MAX {
                return Err((count::DROP_FRAMES, false));
            }
            let next = page0.wrapping_add(4096);
            let Some((g1, f1)) = page_peek_for_install(s, next) else {
                return Err((count::DROP_FRAMES, false));
            };
            if g1 != c.frames[1] || !mmio::ram(g1) || guest_ram().range(g1, 4096).is_none() {
                return Err((count::DROP_FRAMES, false));
            }
            (g1, f1)
        } else {
            (u64::MAX, cache::WALK_GLOBAL)
        };
        (g0, g1, leaves(s, [flags0, flags1]))
    } else {
        let g0 = c.frames[0];
        if g0 == u64::MAX || !mmio::ram(g0) || guest_ram().range(g0, 4096).is_none() {
            return Err((count::DROP_FRAMES, false));
        }
        let g1 = if crosses {
            let g1 = c.frames[1];
            if g1 == u64::MAX || !mmio::ram(g1) || guest_ram().range(g1, 4096).is_none() {
                return Err((count::DROP_FRAMES, false));
            }
            g1
        } else {
            u64::MAX
        };
        let w = if !crosses && !cache::user(c.context) && area::guard_global(c.rip) {
            cache::WALK_GLOBAL
        } else {
            0
        };
        (g0, g1, w)
    };

    let origin_is_trans = origin_block_id(c, s.generation).is_some_and(|id| {
        // SAFETY: `id` is inside `active_record_limit()`.
        unsafe { (*cache::block_ptr_by_id(id)).flags & cache::TRANSLATION != 0 }
    });
    if origin_is_trans {
        if let (Some(t1_trans), _) = cache::template(c.rip, gpa0, c.context, |va| {
            if same_ctx_slot {
                match page_record::answer_peek(s, va) {
                    Some((g, f)) => cache::MappedPage::Ok(g, f),
                    None => cache::MappedPage::No,
                }
            } else {
                cache::MappedPage::Unknown
            }
        }) && t1_trans.flags & (cache::TRANSLATION | cache::TIER0) == cache::TRANSLATION
            && !cache::is_superseded(t1_trans)
        {
            let t1_id = cache::id_of(t1_trans);
            if let Some(origin_id) = origin_block_id(c, s.generation) {
                if !cache::is_superseded_id(origin_id) {
                    cache::mark_superseded_id(origin_id);
                    cache::control().tier0_stats.promotes_upgraded += 1;
                }
                cache::clear_promoting_id(origin_id);
                cache::forward_tier0(c.tier0_id, t1_id, s.generation);
            }
            if same_ctx_slot
                && admit(s, t1_id, c.rip, s.generation, false) == cache::Admit::Yes
                && !at_breakpoint(&s.cpu, c.rip)
                && cache::shared_at(cache::block_by_id(t1_id), c.rip, walk).is_ok()
            {
                cache::select_l1(c.context);
                cache::fill_l1(c.rip, t1_id, walk);
            }
            return Ok(());
        }
    } else if let Some(existing_t1) = cache::l2_holds_tier1(c.rip, c.context, gpa0, |va| {
        same_ctx_slot.then(|| page_peek_for_install(s, va)).flatten()
    }) {
        if let Some(origin_id) = origin_block_id(c, s.generation) {
            if !cache::is_superseded_id(origin_id) {
                cache::mark_superseded_id(origin_id);
                cache::control().tier0_stats.promotes_upgraded += 1;
            }
            cache::clear_promoting_id(origin_id);
            cache::forward_tier0(c.tier0_id, existing_t1, s.generation);
        }
        let existing_blk = cache::block_by_id(existing_t1);
        if same_ctx_slot
            && existing_blk.flags & (cache::SYSTEM | cache::STEP | cache::DEAD | cache::TAIL_FLAG) == 0
            && existing_blk.code_size != 0
            && (existing_blk.source_gpa[1] == u64::MAX || crosses)
            && admit(s, existing_t1, c.rip, s.generation, false) == cache::Admit::Yes
            && !at_breakpoint(&s.cpu, c.rip)
            && (existing_blk.flags & cache::TRANSLATION == 0
                || cache::shared_at(existing_blk, c.rip, walk).is_ok())
        {
            cache::select_l1(c.context);
            cache::fill_l1(c.rip, existing_t1, walk);
        }
        bump(count::DROP_L2);
        return Ok(());
    }

    // R4/R7 admission: mark pages, sample PAGE_GENS, wait out split locks, verify volatile guest bytes, drain invalidations.
    let saved_state = (s.source_gpa, s.fetch, s.fetch_fault);
    let saved_ctrl = {
        let ctrl = cache::control();
        (ctrl.fetched, ctrl.fetch_gen)
    };
    let source_gpa = [gpa0, gpa1];
    s.source_gpa = source_gpa;
    s.fetch = source_gpa;
    let gen0 = sample_fetch_gen(s, gpa0, false);
    if !cache::marked(gpa0) {
        mark(s, gpa0);
    }
    let gen1 = if crosses {
        let g1 = sample_fetch_gen(s, gpa1, true);
        if !cache::marked(gpa1) {
            mark(s, gpa1);
        }
        g1
    } else {
        0
    };
    let fetch_gen = [gen0, gen1];
    split_wait(s, &source_gpa[..1 + usize::from(crosses)]);
    unsafe { asm!("dmb ish", options(nostack, preserves_flags)) };
    let ram = guest_ram();
    let first = e.prefix.len().min(4096 - page_off);
    let bytes_ok = same_bytes(&ram, gpa0 | page_off as u64, &e.prefix[..first])
        && (!crosses || same_bytes(&ram, gpa1, &e.prefix[first..]));
    take_invalidations(s);
    if s.generation != c.generation {
        (s.source_gpa, s.fetch, s.fetch_fault) = saved_state;
        let ctrl = cache::control();
        (ctrl.fetched, ctrl.fetch_gen) = saved_ctrl;
        return Err((count::DROP_EPOCH, false));
    }
    if !bytes_ok
        || !cache::marked(gpa0)
        || (crosses && !cache::marked(gpa1))
        || cache::page_gen(gpa0).load(SeqCst) != gen0
        || (crosses && cache::page_gen(gpa1).load(SeqCst) != gen1)
    {
        (s.source_gpa, s.fetch, s.fetch_fault) = saved_state;
        let ctrl = cache::control();
        (ctrl.fetched, ctrl.fetch_gen) = saved_ctrl;
        return Err((count::DROP_REFUSED, false));
    }
    let origin_guarded_user = origin_block_id(c, s.generation).is_some_and(|id| {
        // SAFETY: `id` is inside `active_record_limit()`.
        unsafe { (*cache::block_ptr_by_id(id)).flags & cache::GUARDED != 0 }
    }) && cache::user(c.context)
        && !crosses;
    let place_walk = if origin_guarded_user {
        walk & !cache::WALK_GLOBAL
    } else {
        walk
    };
    let placed = if same_ctx_slot {
        cache::copy_pooled(
            &e,
            c.rip,
            c.context,
            source_gpa,
            fetch_gen,
            place_walk,
            c.generation,
            s.generation,
            s,
        )
    } else {
        let mut cross_host = CrossSlotHost(s);
        cache::copy_pooled(
            &e,
            c.rip,
            c.context,
            source_gpa,
            fetch_gen,
            place_walk,
            c.generation,
            c.generation,
            &mut cross_host,
        )
    };
    (s.source_gpa, s.fetch, s.fetch_fault) = saved_state;
    {
        let ctrl = cache::control();
        (ctrl.fetched, ctrl.fetch_gen) = saved_ctrl;
    }
    match placed {
        Ok(cache::PlaceOutcome::Ready(winner)) => {
            let winner_id = cache::id_of(winner);
            bump(count::INSTALLED);
            cache::control().tier0_stats.promotes_installed += 1;
            let mut enter_id = winner_id;
            let origin_is_trans = origin_block_id(c, s.generation).is_some_and(|id| {
                // SAFETY: `id` is inside `active_record_limit()`.
                unsafe { (*cache::block_ptr_by_id(id)).flags & cache::TRANSLATION != 0 }
            });
            if origin_is_trans {
                cache::control().fetch_gen = fetch_gen;
                match cache::share(s, None, winner_id, walk & cache::WALK_GLOBAL != 0) {
                    cache::ShareOutcome::Ready(t1_trans_id) => {
                        if let Some(origin_id) = origin_block_id(c, s.generation) {
                            if !cache::is_superseded_id(origin_id) {
                                cache::mark_superseded_id(origin_id);
                                cache::control().tier0_stats.promotes_upgraded += 1;
                            }
                            cache::clear_promoting_id(origin_id);
                            cache::forward_tier0(c.tier0_id, t1_trans_id, s.generation);
                        }
                        enter_id = t1_trans_id;
                    }
                    cache::ShareOutcome::Ineligible => {
                        if let Some(origin_id) = origin_block_id(c, s.generation) {
                            cache::mark_no_promote_id(origin_id);
                            cache::clear_promoting_id(origin_id);
                            cache::bypass_tier0_prologue_id(origin_id);
                        }
                    }
                    cache::ShareOutcome::Full
                    | cache::ShareOutcome::Tier0Full
                    | cache::ShareOutcome::TooBig
                    | cache::ShareOutcome::Stale
                    | cache::ShareOutcome::Flushed => {
                        if let Some(origin_id) = origin_block_id(c, s.generation) {
                            cache::restore_tier0_prologue_id(origin_id);
                            cache::clear_promoting_id(origin_id);
                        }
                    }
                }
                let ctrl = cache::control();
                (ctrl.fetched, ctrl.fetch_gen) = saved_ctrl;
            } else if let Some(origin_id) = origin_block_id(c, s.generation) {
                // Ensure originating Tier-0 is marked `BLOCK_SUPERSEDED` even if `Published::Here` took an earlier dead
                // L2 slot before probing `c.tier0_id`, clear `BLOCK_PROMOTING`, and forward its entry NOP safely.
                if !cache::is_superseded_id(origin_id) {
                    cache::mark_superseded_id(origin_id);
                    cache::control().tier0_stats.promotes_upgraded += 1;
                }
                cache::clear_promoting_id(origin_id);
                cache::forward_tier0(c.tier0_id, winner_id, s.generation);
            }
            if current_slot_epoch() == c.slot_epoch
                && s.generation == c.generation
                && s.cpu.code_context() == c.context
                && s.cpu.code_mode() == Some(CodeMode::Bits64)
                && admit(s, enter_id, c.rip, s.generation, false) == cache::Admit::Yes
                && !at_breakpoint(&s.cpu, c.rip)
                && (cache::block_by_id(enter_id).flags & cache::TRANSLATION == 0
                    || cache::shared_at(cache::block_by_id(enter_id), c.rip, walk).is_ok())
            {
                cache::select_l1(c.context);
                cache::fill_l1(c.rip, enter_id, walk);
            }
            Ok(())
        }
        Ok(cache::PlaceOutcome::Stale | cache::PlaceOutcome::Flushed) => Err((count::DROP_EPOCH, false)),
        Ok(cache::PlaceOutcome::Full | cache::PlaceOutcome::Tier0Full | cache::PlaceOutcome::TooBig) => {
            Err((count::DROP_STORE, false))
        }
        Err(_) => Err((count::DROP_REFUSED, false)),
    }
}
