//! S1 unified table, record readiness, and generation-invalidation protocol (D1, D2, R7).
//!
//! Pure `core` + `natemu_abi` logic shared directly between `natemu-runtime`'s `cache` module and the `tests/unit`
//! test suite so host unit tests exercise the exact production predicates and publish protocol.

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use natemu_abi::{
    execution::{
        ENTRY_OFFSET,
        cache::{
            BLOCK_DEAD, BLOCK_READY, BLOCK_UNREADY, BLOCK_UNSHAREABLE, BLOCK_UNUSED_FLAGS, Block,
            DEAD, DETACHED, HotPagePending, HotPageQueue, INSTANCE, INTERPRETED, ORACLE_MAX,
            PIC_LEAD, PromotionNomination, PromotionStats, RECORD_ALIGN, REGION, RELOCATABLE, STEP,
            SYSTEM, SegFill, TAIL_FLAG, TIER0, TRANSLATION, WALK_GLOBAL, detached_slot_matches,
            shares,
            store::{CHUNK_MAX_RECORDS, GEN_ROLLED},
        },
    },
    fkeys, pic,
    shared::{Probe, Published, Table},
};

/// D10: the VM-wide dispatcher slot (1 and up) of `context` in `slots` (`store::Header::slot_contexts`): the one that
/// holds it, else the first empty one, claimed by compare-and-swap (a lost claim is read again: a peer may have claimed
/// it for the same context). 0 when every slot holds another context. A slot keeps its context until the store's
/// reclamation empties them all, with every vCPU stopped.
pub fn claim_slot(slots: &[AtomicU64], context: u64) -> usize {
    use natemu_abi::execution::cache::NO_CONTEXT;
    for (k, slot) in slots.iter().enumerate().skip(1) {
        let mut cur = slot.load(Ordering::SeqCst);
        if cur == NO_CONTEXT {
            cur = match slot.compare_exchange(NO_CONTEXT, context, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => return k,
                Err(now) => now,
            };
        }
        if cur == context {
            return k;
        }
    }
    0
}

/// D10: read-only lookup of `context`'s already-claimed VM-wide dispatcher slot (1 and up) in `slots` without
/// attempting to claim a free slot (`0` when `context` holds no slot). Used once `slots_full != 0` so contexts
/// that already own a slot keep binding it instead of falling back to `DISPATCH_MISS`.
pub fn find_slot(slots: &[AtomicU64], context: u64) -> usize {
    for (k, slot) in slots.iter().enumerate().skip(1) {
        if slot.load(Ordering::SeqCst) == context {
            return k;
        }
    }
    0
}

/// D10 (`[B-SELECT-L1-POST-RESET]`): binds `context` to table `t` using VM-wide `vm_slots` and this vCPU's
/// per-table/per-slot tracking (`l1_contexts`, `l1_slots`, `slot_contexts`, `slots_full`), returning the
/// `(slot, table)` pairs whose dispatcher slot code must be rewritten via `write_slot(k, Some(tbl))`.
///
/// - When `*slots_full == 0`, claims via `claim_slot`; when `*slots_full != 0`, looks up read-only via `find_slot`
///   so contexts already owning a VM slot keep binding it instead of falling back to `DISPATCH_MISS`.
/// - On the single `k == 0 && *slots_full == 0` transition per epoch (before setting `*slots_full = 1`), resolves
///   every other live table `o != t` that still has `l1_slots[o] == 0` (e.g. retained across `cache::reset()`) via
///   read-only `find_slot`, so `select_l1` can keep its O(1) `slots_full == 0` fast-path guard without leaving any
///   already-slotted context stranded on `DISPATCH_MISS`.
#[allow(clippy::too_many_arguments)]
pub fn bind_slot_in(
    vm_slots: &[AtomicU64],
    l1_contexts: &[u64; natemu_abi::execution::cache::L1_TABLES],
    l1_slots: &mut [u64; natemu_abi::execution::cache::L1_TABLES],
    slot_contexts: &mut [u64; natemu_abi::execution::cache::DISPATCH_SLOTS],
    slots_full: &mut u64,
    t: usize,
    context: u64,
    mut check_slot: impl FnMut(usize, u64, u64),
) -> ([(usize, usize); natemu_abi::execution::cache::L1_TABLES], usize) {
    use natemu_abi::execution::cache::{L1_TABLES, NO_CONTEXT};
    let mut writes = [(0usize, 0usize); L1_TABLES];
    let mut count = 0usize;
    let was_full = *slots_full != 0;
    let k = if was_full {
        find_slot(vm_slots, context)
    } else {
        claim_slot(vm_slots, context)
    };
    if k != 0 {
        if slot_contexts[k] != NO_CONTEXT && slot_contexts[k] != context {
            check_slot(k, slot_contexts[k], context);
        }
        slot_contexts[k] = context;
        for (other, slot) in l1_slots.iter_mut().enumerate() {
            if other != t && *slot == k as u64 {
                *slot = 0;
            }
        }
        l1_slots[t] = k as u64;
        writes[count] = (k, t);
        count += 1;
        return (writes, count);
    }
    l1_slots[t] = 0;
    if !was_full {
        for (o, &ctx_o) in l1_contexts.iter().enumerate() {
            if o == t || l1_slots[o] != 0 || ctx_o == NO_CONTEXT {
                continue;
            }
            let k2 = find_slot(vm_slots, ctx_o);
            if k2 != 0 {
                if slot_contexts[k2] != NO_CONTEXT && slot_contexts[k2] != ctx_o {
                    check_slot(k2, slot_contexts[k2], ctx_o);
                }
                slot_contexts[k2] = ctx_o;
                for (other, slot) in l1_slots.iter_mut().enumerate() {
                    if other != o && *slot == k2 as u64 {
                        *slot = 0;
                    }
                }
                l1_slots[o] = k2 as u64;
                writes[count] = (k2, o);
                count += 1;
            }
        }
        *slots_full = 1;
    }
    (writes, count)
}

/// Result of resolving a candidate block's mapping in `find_executable` / `execute_match`.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mapped {
    Yes(u32),
    No,
    Unknown,
}

/// Returned by `find_executable` when `mapped` returns `Mapped::Unknown`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LookupBail;

/// U3 (shared-code plan section 4, with guard A): the form of a link from a source's exit to a target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    /// A direct `b` to the target's entry: right for every vCPU and address space that runs the source, since every
    /// linear page and frame of the target is one of the source's.
    Local,
    /// A direct `b` to the target's guard stub, which enters it only where its page, frame and generation are in the
    /// running vCPU's code TLB.
    Guarded,
    /// U6: a `b`, in the exit's `svc` word (x0 holds the target RIP), to the guard stub of a position-independent
    /// translation, which enters it only where the code TLB of the running vCPU holds x0's page from the
    /// translation's frame at its generation.
    GuardedPic,
    /// A `b` to the source context's VM-wide dispatcher slot (x0 holds the target RIP): through the taker's own L1.
    Checked,
    /// No link: the exit keeps entering the resident.
    None,
}
/// What [`link_decide`] goes by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinkFacts {
    /// The source is position-independent code (it runs at several addresses).
    pub source_pic: bool,
    /// The target is an absolute block with code, and the exit's RIP is its RIP.
    pub target_absolute: bool,
    /// Every (linear page, frame) pair of the target is one of the source's ([`local_pairs`]).
    pub local: bool,
    /// Both position-independent, the target's frames the source's, the exit on the page the source runs at.
    pub pic_local: bool,
    /// The target has a guard stub (guard A's: with its page's generation).
    pub target_guarded: bool,
    /// U6: the target is a position-independent translation with a guard stub, and the exit's RIP has its page
    /// offset.
    pub target_pic_guarded: bool,
    /// The target was compiled without an x87 guess, or the source with one too ([`spec_admits`] decides entering).
    pub spec_ok: bool,
    /// The exit is a REP string's self-exit.
    pub rep_exit: bool,
    /// The source's context has a VM-wide dispatcher slot.
    pub has_slot: bool,
}
/// U3: the one rule for the form of a link. Direct forms only where they hold for EVERY vCPU that can run the source:
/// - local, when the target's pages and frames are the source's (a write that kills the target kills the source);
/// - guarded, from absolute code only (a position-independent source's other addresses exit to other RIPs, and the
///   stub checks only the target's own page); into a position-independent translation's stub from any code (U6:
///   that stub checks x0's page);
/// - a target compiled for an x87 guess only from a source compiled for one.
/// Everything else is checked, unless the exit is a REP self-exit (it must reach the resident) or the context has no
/// slot.
pub const fn link_decide(f: LinkFacts) -> Form {
    if f.spec_ok && ((!f.source_pic && f.target_absolute && f.local) || (f.source_pic && f.pic_local)) {
        Form::Local
    } else if f.spec_ok && !f.source_pic && f.target_absolute && f.target_guarded {
        Form::Guarded
    } else if f.spec_ok && f.target_pic_guarded && !f.rep_exit {
        // (From any source: the stub takes the page from x0, so a position-independent source's other addresses,
        // which exit to other RIPs of the same page offset, are checked each for itself.)
        Form::GuardedPic
    } else if f.has_slot && !f.rep_exit {
        Form::Checked
    } else {
        Form::None
    }
}
/// Builds [`LinkFacts`] for an exit from `source` (`here`: the address it runs for) to `target` (`code`: its executable
/// record) at `to`, using 32-bit addressing `bits32` and VM-wide slot availability `has_slot`.
#[allow(clippy::too_many_arguments)]
pub fn link_facts_for(
    source: &Block,
    code: &Block,
    target: &Block,
    here: u64,
    to: u64,
    bits32: bool,
    has_slot: bool,
) -> LinkFacts {
    use natemu_abi::execution::cache::GUARDED;
    use natemu_abi::execution::cache::PIC;
    let named = |p: &natemu_abi::execution::LinkPoint| {
        p.offset != 0 && pic::moved(p.target, source.rip, here, bits32) == to
    };
    let source_pic = source.flags & (PIC | TRANSLATION | INSTANCE) != 0;
    let same_frames = code.source_gpa[0] == source.source_gpa[0]
        && (code.source_gpa[1] == u64::MAX || code.source_gpa[1] == source.source_gpa[1]);
    LinkFacts {
        source_pic,
        target_absolute: target.flags & (INSTANCE | TRANSLATION | PIC | SYSTEM | STEP | DETACHED) == 0
            && target.code_size != 0
            && target.rip == to,
        local: local_pairs(target.rip, target.source_gpa, source.rip, source.source_gpa),
        pic_local: code.flags & (PIC | TRANSLATION) != 0
            && code.flags & DETACHED == 0
            && code.code_size != 0
            && same_frames
            && to >> 12 == here >> 12,
        target_guarded: code.flags & (GUARDED | PIC | DETACHED) == GUARDED,
        target_pic_guarded: code.flags & (GUARDED | PIC | TAIL_FLAG | DETACHED) == GUARDED | PIC
            && code.code_size != 0
            && (code.rip ^ to) & 0xfff == 0,
        spec_ok: code.spec == 0 || code.spec == source.spec,
        rep_exit: source
            .links
            .iter()
            .any(|p| named(p) && source.rep_exit(u64::from(p.offset))),
        has_slot,
    }
}
/// Placement-time pre-linking gate: only direct forms (`Local`, `Guarded`, `GuardedPic`) whose target is ready/live,
/// whose code has a synchronized `stamp` with no peer `behind`, with no armed instruction breakpoint, no overlapping
/// stop/fence limit, and no `STI_FIRST` self-loop.
pub const fn prelink_direct_allowed(
    form: Form,
    target_ready_live: bool,
    code_stamp: u64,
    behind_mask: u64,
    armed: u64,
    limit_held: bool,
    sti_self_loop: bool,
) -> bool {
    matches!(form, Form::Local | Form::Guarded | Form::GuardedPic)
        && target_ready_live
        && code_stamp != 0
        && behind_mask == 0
        && armed == 0
        && !limit_held
        && !sti_self_loop
}
/// U3: every (linear page, frame) pair of an absolute target at `t_rip` is one of an absolute source's at `s_rip`
/// (`*_gpa`: their source frames, `u64::MAX` for no second page). Equal frames alone would admit aliases that later
/// remap apart.
pub fn local_pairs(t_rip: u64, t_gpa: [u64; 2], s_rip: u64, s_gpa: [u64; 2]) -> bool {
    let (tp, sp) = (t_rip >> 12, s_rip >> 12);
    let has = |page: u64, gpa: u64| {
        gpa != u64::MAX
            && ((page == sp && gpa == s_gpa[0]) || (page == sp.wrapping_add(1) && s_gpa[1] != u64::MAX && gpa == s_gpa[1]))
    };
    has(tp, t_gpa[0]) && (t_gpa[1] == u64::MAX || has(tp.wrapping_add(1), t_gpa[1]))
}
/// U3: the form of an exit as its words stand ([`natemu_abi::execution::cache::unified::FORMS`]' index): the computed
/// exit; else by the exit's trampoline (`trampoline`: its word differs from the admitted one, and where it leads) and
/// its `svc` word (`svc`: the same). A branch `into_head` is a checked link, one to a guard `stub` a guarded link,
/// any other a local one. A linked trampoline is what runs, so it decides first.
pub const fn exit_form(computed: bool, trampoline: Option<(bool, bool)>, svc: Option<(bool, bool)>) -> usize {
    use natemu_abi::execution::cache::unified::{CHECKED, COMPUTED, GUARDED, LOCAL, UNLINKED};
    if computed {
        return COMPUTED;
    }
    match (trampoline, svc) {
        (Some((into_head, stub)), _) | (None, Some((into_head, stub))) => {
            if into_head {
                CHECKED
            } else if stub {
                GUARDED
            } else {
                LOCAL
            }
        }
        (None, None) => UNLINKED,
    }
}
/// Inclusive `(first, last)` linear byte span of a block at `rip` (`is_region`: single-page `REGION`
/// starting at `(rip & !0xfff) + span_lo`; otherwise single-block starting at `rip`).
/// Never wraps past `u64::MAX` on the top canonical page (`0xffff_ffff_ffff_f000..=0xffff_ffff_ffff_ffff`).
#[inline(always)]
pub const fn span_of(rip: u64, guest_bytes: u32, span_lo: u16, is_region: bool) -> (u64, u64) {
    let first = if is_region {
        (rip & !0xfff) + span_lo as u64
    } else {
        rip
    };
    let len = if guest_bytes == 0 { 1 } else { guest_bytes as u64 };
    let last = first.saturating_add(len - 1);
    (first, last)
}

/// Inclusive `(first, last)` linear byte span of `b` (at `b.rip`).
#[inline(always)]
pub const fn block_span(b: &Block) -> (u64, u64) {
    span_of(b.rip, b.guest_bytes, b.span_lo, b.flags & REGION != 0)
}

/// U3 / Stage 2 (B4): whether inclusive linear byte span `[first, last]` overlaps one of `limits`
/// (half-open ranges `[start, stop)`; `start >= stop`: empty): some vCPU's stop RIP or host fence.
/// Never wraps on the top canonical page (`last == u64::MAX`).
pub fn limited_span(limits: impl Iterator<Item = [u64; 2]>, first: u64, last: u64) -> bool {
    let mut limits = limits;
    limits.any(|[start, stop]| start < stop && start <= last && first < stop)
}

/// U3: whether a single-block span of `bytes` guest bytes at `rip` overlaps one of `limits` (ranges `[start, stop)`;
/// `start >= stop`: none): some vCPU's stop RIP or host fence, its first byte included (a direct link skips the lookup
/// that would stop a vCPU at a limit on the block's first instruction).
pub fn limited(limits: impl Iterator<Item = [u64; 2]>, rip: u64, bytes: u32) -> bool {
    let (first, last) = span_of(rip, bytes, 0, false);
    limited_span(limits, first, last)
}

/// U2 / Stage 2 (B4): pure predicate for `debug_refuses`: whether `block` at entry `rip` holds one of this vCPU's
/// limits inside its inclusive linear span `[first, last]` (excluding `a == rip` when `!at_start` because the caller
/// already checked limits at entry `rip`; for a `REGION` with `span_lo < (rip & 4095)`, addresses in `first..rip`
/// ARE inside even when `!at_start`).
pub fn debug_refuses_in(
    rip: u64,
    block: &Block,
    at_start: bool,
    breakpoints_enabled: bool,
    mut breakpoints: impl Iterator<Item = u64>,
    stop_at: u64,
    reuse_fences: &[[u64; 2]],
) -> bool {
    let (first, last) = span_of(rip, block.guest_bytes, block.span_lo, block.flags & REGION != 0);
    let inside = |a: u64| first <= a && a <= last && (at_start || a != rip);
    (breakpoints_enabled && breakpoints.any(inside))
        || (stop_at != u64::MAX && inside(stop_at))
        || reuse_fences
            .iter()
            .any(|&[start, stop]| start < stop && start <= last && first < stop)
}
/// U3: `b` from code-area offset `at` to `to`, if in reach (±128 MiB).
pub const fn branch_in_reach(at: u64, to: u64) -> Option<u32> {
    let d = to.wrapping_sub(at) as i64;
    if d % 4 == 0 && d >= -(1 << 27) && d < (1 << 27) { Some(0x1400_0000 | (d >> 2) as u32 & 0x03ff_ffff) } else { None }
}
/// Decision for `cache::forward` when a guard miss came from `dead` at code-area offset `stub` and
/// the resident just admitted `live`.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForwardPlan {
    /// `dead` is not a ready, dead-by-generation guarded stub at `stub` (or equals `live`): count `forward_none[0]` only.
    Skip,
    /// `dead` is a valid dead guarded stub, but `live` is not a direct-forward successor (e.g. PIC vs non-PIC
    /// mismatch, unguarded, context/RIP/spec mismatch): count `forward_none[0]` and convert `dead` via `check_stub`.
    CheckNotSuccessor,
    /// `live` is a valid successor, but out of `b` reach (or `guard_far_test`): count `forward_none[4]` and `check_stub`.
    CheckFar,
    /// `live` is a valid in-reach successor: patch `stub` (`NOP -> branch_word`) after limit & peer sync checks.
    Direct(u32),
}

/// Pure planning predicate for `cache::forward`: separates `dead_ok` (whether `dead` may be converted to a
/// checked dispatcher branch via `check_stub`) from `successor` (whether `dead` may forward directly to `live`'s stub).
#[allow(dead_code, clippy::too_many_arguments)]
pub fn plan_guard_forward_in(
    dead: &Block,
    stub: u64,
    live: &Block,
    dead_gens_live: bool,
    live_dead: bool,
    guard_far_test: bool,
) -> ForwardPlan {
    use natemu_abi::execution::cache::{GUARDED, PIC};
    let pic = dead.flags & PIC != 0;
    let dead_ok = dead.flags & (GUARDED | TAIL_FLAG) == GUARDED
        && stub == u64::from(dead.code).wrapping_sub(u64::from(dead.guard_lead()))
        && state_acquire(dead) & BLOCK_READY != 0
        && !dead_gens_live;
    if core::ptr::eq(dead, live) || !dead_ok {
        return ForwardPlan::Skip;
    }
    let successor = live.flags & (GUARDED | TAIL_FLAG | INSTANCE) == GUARDED
        && live.flags & PIC == dead.flags & PIC
        && (if pic {
            (dead.rip ^ live.rip) & 0xfff == 0
        } else {
            dead.rip == live.rip
        })
        && dead.source_gpa == live.source_gpa
        && dead.context == live.context
        && (live.spec == 0 || live.spec == dead.spec)
        && !live_dead;
    if !successor {
        return ForwardPlan::CheckNotSuccessor;
    }
    if guard_far_test {
        return ForwardPlan::CheckFar;
    }
    let to = u64::from(live.code).wrapping_sub(u64::from(live.guard_lead()));
    match branch_in_reach(stub, to) {
        Some(b) => ForwardPlan::Direct(b),
        None => ForwardPlan::CheckFar,
    }
}

/// Converts a dead guard stub's final `b GUARD_MISS` word (at `stub + 60` for PIC, `stub + 56` for non-PIC)
/// into `b` the dispatcher slot of `dead.context` in the stub's own region head.
/// Returns `true` iff the patch succeeded (caller increments `guard_checked`).
#[allow(dead_code)]
pub fn check_stub_in(
    dead: &Block,
    stub: u64,
    vm_slot: usize,
    word_at: impl Fn(u64) -> u32,
    mut patch_word: impl FnMut(u64, u32, u32) -> bool,
) -> bool {
    use natemu_abi::execution::cache::{DISPATCH, DISPATCH_SLOT_BYTES, GUARD_MISS, PIC, store::head_at};
    if vm_slot == 0 {
        return false;
    }
    let at = stub + if dead.flags & PIC != 0 { 60 } else { 56 };
    let slot_off = (DISPATCH + vm_slot * DISPATCH_SLOT_BYTES) as u64;
    let Some(miss) = branch_in_reach(at, head_at(at, GUARD_MISS as u64)) else {
        return false;
    };
    let Some(slot) = branch_in_reach(at, head_at(at, slot_off)) else {
        return false;
    };
    word_at(at) == miss && patch_word(at, miss, slot)
}

/// Decodes an unconditional ARM64 `B` instruction (`word & 0xfc00_0000 == 0x1400_0000`) at
/// code-area offset `at` into its target code-area offset, rejecting negative or overflowing offsets.
pub const fn decode_branch_target(at: u64, word: u32) -> Option<u64> {
    if word & 0xfc00_0000 != 0x1400_0000 {
        return None;
    }
    let delta = (((word << 6) as i32 >> 6) as i64) * 4;
    at.checked_add_signed(delta)
}

/// U2 (docs/restructure/u2-u3-impl.md, sequence A): what [`admit_in`] says of a record a lookup found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admit {
    /// This vCPU may enter the block and keep an L1 entry of it: the generations it read after its own marks are the
    /// record's, and its marks were still set afterwards.
    Yes,
    /// A write got in (a generation moved, or this vCPU's mark was cleared): the block is not used.
    Stale,
    /// A generation wrap waits for its flush: nothing is admitted until then.
    Flushed,
}
/// U2, sequence A's steps 4 to 7, for a record of source `frames` labelled `record_gens`, by a vCPU that has ALREADY set
/// its code bit of every frame (and made sure no writable shadow of them is left): loads each frame's generation, then
/// the wrap latch, compares the generations with the record's, and last loads its own bit of each frame (`kept`).
/// The caller fills its L1 (and lists the entry on the frames' chains) with no drain of its invalidations in between.
///
/// Why this order (shared-code plan section 6): a pre-store write clears the bits, then bumps. If its clear came before
/// `kept`, this refuses; if after, this vCPU's bit was in it, so it is posted and drains the entry it is about to list. A
/// post-store recheck bumps before it clears: a vCPU that marked before the bump is in the clear, and one that marked
/// after reads the new generation here. Reading the generation before the mark would admit a block killed in between
/// with nobody posted.
pub fn admit_in(
    frames: [u64; 2],
    record_gens: [u32; 2],
    gens: &[AtomicU32],
    latch: &AtomicU64,
    kept: impl Fn(u64) -> bool,
) -> Admit {
    let mut now = [0u32; 2];
    for k in 0..2 {
        if frames[k] != u64::MAX {
            let Some(g) = gens.get((frames[k] >> 12) as usize) else {
                return Admit::Stale;
            };
            now[k] = g.load(Ordering::SeqCst);
        }
    }
    if latch.load(Ordering::SeqCst) != 0 {
        return Admit::Flushed;
    }
    for k in 0..2 {
        if frames[k] != u64::MAX && (now[k] != record_gens[k] || now[k] == GEN_ROLLED) {
            return Admit::Stale;
        }
    }
    for k in 0..2 {
        if frames[k] != u64::MAX && !kept(frames[k]) {
            return Admit::Stale;
        }
    }
    Admit::Yes
}

/// Borrow-safe snapshot of an executable candidate's metadata passed into `mapped` callbacks.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug)]
pub struct BlockSnapshot {
    pub id: u32,
    pub rip: u64,
    pub context: u64,
    pub paddr: u64,
    pub paddr2: u64,
    pub flags: u32,
    pub guest_bytes: u32,
    pub page_generations: [u32; 2],
    /// U2 (D11): [`Block::spec`].
    pub spec: u32,
}
/// U2 (D11): whether a vCPU uses a block of `spec` ([`Block::spec`]): one compiled without an x87 guess always; one
/// compiled for a guess unless that guess's test has fired on this vCPU at the block's RIP (`varied`,
/// `Control::x87_varied`). So a vCPU meets a mismatched block's test once at most, then passes it over at every
/// lookup (the probe goes on to the next record of the key) and never links into it.
#[inline(always)]
pub const fn spec_admits(spec: u32, varied: bool) -> bool {
    spec == 0 || !varied
}

/// Outcome of probing one candidate slot in [`execute_match`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecuteStep {
    Match(u32),
    Other { remapped: bool },
    Dead,
    Bail,
}

/// Result of resolving a candidate block's second guest-physical page (`find_template`).
#[allow(dead_code)]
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

/// Marks `b_ptr` unshareable (`BLOCK_UNSHAREABLE`) in `state` without mutating immutable `b.flags`.
#[allow(dead_code)]
#[inline(always)]
pub unsafe fn mark_unshareable(b_ptr: *mut Block) {
    // SAFETY: caller ensures `b_ptr` points to a valid aligned `Block`.
    unsafe {
        AtomicU32::from_ptr(&raw mut (*b_ptr).state).fetch_or(BLOCK_UNSHAREABLE, Ordering::Release)
    };
}

/// Verifies `gen_wrapped == 0`, no sampled/current generation equals `GEN_ROLLED`, and every active source page holds
/// its sampled generation.
#[inline(always)]
pub fn pages_live_in(
    gens: &[AtomicU32],
    source_gpa: [u64; 2],
    page_generations: [u32; 2],
    gen_wrapped: u64,
) -> bool {
    if gen_wrapped != 0 {
        return false;
    }
    for (k, &gpa) in source_gpa.iter().enumerate() {
        if gpa != u64::MAX {
            if page_generations[k] == GEN_ROLLED {
                return false;
            }
            let page = (gpa >> 12) as usize;
            let Some(g) = gens.get(page) else {
                return false;
            };
            let cur = g.load(Ordering::Acquire);
            if cur == GEN_ROLLED || cur != page_generations[k] {
                return false;
            }
        }
    }
    true
}

/// Verifies `gen_wrapped == 0` and that every active source page of `b` still holds its sampled generation.
#[inline(always)]
pub fn gens_live_in(gens: &[AtomicU32], b: &Block, gen_wrapped: u64) -> bool {
    pages_live_in(gens, b.source_gpa, b.page_generations, gen_wrapped)
}

/// R4's post-store recheck of one page's code marks, for a store to RAM that has already completed (the resident's
/// `rechecked` after an EL1 RAM-alias store, the host's windowless DMA after its copy): a full fence, then, when any of
/// `bits` is marked, the page's generation bump (`bump`) BEFORE the marks are cleared, and the bits actually removed
/// returned (the caller posts and kicks those vCPUs). A vCPU that marks between the bump and the clear reads the new
/// generation and is posted; one marking after the clear reads the new generation and the stored bytes. Clearing first
/// would let a mark between the clear and the bump validate the old generation, fill its L1 and never be posted.
/// (`between` is a test seam between the two steps.) The pre-store order (`written`) stays clear, then bump.
#[allow(dead_code)]
#[inline(always)]
pub fn recheck_after_store(mask: &AtomicU64, bits: u64, bump: impl FnOnce(), between: impl FnOnce()) -> u64 {
    core::sync::atomic::fence(Ordering::SeqCst);
    if mask.load(Ordering::SeqCst) & bits == 0 {
        return 0;
    }
    bump();
    between();
    mask.fetch_and(!bits, Ordering::SeqCst) & bits
}

/// S4a saturating `store::PAGE_GENS` bump (`SeqCst` CAS loop saturating at `GEN_ROLLED = u32::MAX`).
/// Returns `true` when the page reaches or is already at `GEN_ROLLED` (latching `gen_wrapped = 1`).
#[allow(dead_code)]
#[inline(always)]
pub fn invalidate_store_gen(gens: &[AtomicU32], gpa: u64, gen_wrapped: &AtomicU64) -> bool {
    let page = (gpa >> 12) as usize;
    let Some(g) = gens.get(page) else {
        return false;
    };
    let mut cur = g.load(Ordering::SeqCst);
    loop {
        if cur == GEN_ROLLED {
            gen_wrapped.store(1, Ordering::SeqCst);
            return true;
        }
        let next = cur + 1;
        match g.compare_exchange_weak(cur, next, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => {
                if next == GEN_ROLLED {
                    gen_wrapped.store(1, Ordering::SeqCst);
                    return true;
                }
                return false;
            }
            Err(now) => cur = now,
        }
    }
}

/// Code-only page retirement for hot-page promotion: conditionally bumps `gens[page]` from `old_gen`
/// to `old_gen + 1` with a single `SeqCst` CAS, leaving `CODE_PAGES` intact, and following R4 ordering
/// (`SeqCst` CAS -> `fence(SeqCst)` -> load `CODE_PAGES` mask).
///
/// Returns `Some(code_mask)` on success, or `None` if `old_gen` is at/near `GEN_ROLLED`, would wrap
/// the low 16 bits to `0`, `page` is out of range, or the CAS lost to an external write / peer turnover.
#[allow(dead_code)]
#[inline(always)]
pub fn retire_page_for_promotion_in(
    gens: &[AtomicU32],
    gpa: u64,
    old_gen: u32,
    load_code_mask: impl FnOnce() -> u64,
) -> Option<u64> {
    if old_gen >= GEN_ROLLED - 1 {
        return None;
    }
    let next_gen = old_gen + 1;
    if next_gen & 0xffff == 0 {
        return None;
    }
    let page = (gpa >> 12) as usize;
    let g = gens.get(page)?;
    if g.compare_exchange(old_gen, next_gen, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return None;
    }
    core::sync::atomic::fence(Ordering::SeqCst);
    Some(load_code_mask())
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
    // U2 (D11): a copy compiled for an x87 guess and one compiled without are both kept (each vCPU's lookup takes the
    // first it uses, [`spec_admits`]).
    if cand.spec != new.spec {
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

/// Probe predicate for `cache::lookup`: finds an executable (non-`TRANSLATION`) record at `(rip, gpa0, context)`.
/// Copies candidate metadata into a stack [`BlockSnapshot`] and releases any `&Block` borrow before calling `mapped`,
/// then re-acquires the record and verifies `!BLOCK_DEAD`, `BLOCK_READY`, `!DEAD`/`!TRANSLATION`/`!STEP`/`!TAIL_FLAG`/`!INTERPRETED`,
/// and `PAGE_GENS` + `gen_wrapped` afterwards so any mutation or rollover during the walk is never ignored.
#[allow(clippy::too_many_arguments)]
pub fn execute_match<'a>(
    block_by_id: impl Fn(u32) -> &'a Block,
    cand_id: u32,
    rip: u64,
    gpa0: u64,
    context: u64,
    gens: &[AtomicU32],
    gen_wrapped: &impl Fn() -> u64,
    mapped: &mut impl FnMut(&BlockSnapshot) -> Mapped,
) -> ExecuteStep {
    let page0 = gpa0 & !0xfff;
    let snap = {
        let b = block_by_id(cand_id);
        let st = state_acquire(b);
        if st & BLOCK_DEAD != 0 {
            return ExecuteStep::Dead;
        }
        if st & BLOCK_READY == 0 {
            return ExecuteStep::Other { remapped: false };
        }
        assert!(b.flags & BLOCK_UNUSED_FLAGS == 0);
        if b.flags & (DEAD | TRANSLATION | STEP | TAIL_FLAG | INTERPRETED | DETACHED) != 0
            || b.rip != rip
            || b.context != context
            || b.source_gpa[0] != page0
        {
            return ExecuteStep::Other { remapped: false };
        }
        if !gens_live_in(gens, b, gen_wrapped()) {
            return ExecuteStep::Dead;
        }
        BlockSnapshot {
            id: cand_id,
            rip: b.rip,
            context: b.context,
            paddr: b.source_gpa[0],
            paddr2: b.source_gpa[1],
            flags: b.flags,
            guest_bytes: b.guest_bytes,
            page_generations: b.page_generations,
            spec: b.spec,
        }
    };
    let walked = match mapped(&snap) {
        Mapped::Yes(w) => w,
        Mapped::Unknown => return ExecuteStep::Bail,
        Mapped::No => {
            return ExecuteStep::Other {
                remapped: snap.paddr2 != u64::MAX,
            };
        }
    };
    let b = block_by_id(cand_id);
    let st_after = state_acquire(b);
    if st_after & BLOCK_DEAD != 0 || !gens_live_in(gens, b, gen_wrapped()) {
        return ExecuteStep::Dead;
    }
    if st_after & BLOCK_READY == 0
        || b.flags & (DEAD | TRANSLATION | STEP | TAIL_FLAG | INTERPRETED | DETACHED) != 0
    {
        return ExecuteStep::Other { remapped: false };
    }
    assert!(b.flags & BLOCK_UNUSED_FLAGS == 0);
    ExecuteStep::Match(walked)
}

/// Probe predicate for `cache::template`: prefers a matching `TRANSLATION`, falling back to the first live `RELOCATABLE`
/// absolute template (`best_abs`) after verifying post-walk liveness and generation currency.
/// When `allow_tier0` is `false`, `TIER0` records are skipped during candidate selection so they never mask a valid
/// `fexc` `best_abs` in the same bucket while preserving `fexc` template reuse.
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
    allow_tier0: bool,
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
        if b.flags & (STEP | TAIL_FLAG | INTERPRETED | INSTANCE | SYSTEM | DETACHED | REGION) != 0
            || (!allow_tier0 && b.flags & TIER0 != 0)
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

/// Queries `table` for a `TRANSLATION` or the frame key's `RELOCATABLE` template at `(rip, gpa0, context)` (under
/// the frame's key, [`fkeys::hash`]: a translation, and the one absolute record a key that
/// [`publish_record_capped`] gives a slot there), then asks whether `hint` is a template of the key (U7: an absolute
/// record is filed under its own address, [`fkeys::hash_at`]; when the shared slot was not made or its record does
/// not fit this address, the caller's own last one, `cache::hint`). Returns the winning `record_id` after re-verifying any fallback
/// `best_abs` post-probe. `hint` is any record of the table's epoch (or `None`): every field is checked here.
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
    hint: Option<u32>,
    allow_tier0: bool,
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
            allow_tier0,
        )
    });
    if let Some(id) = found {
        return (Some(id), saw_wrong_page1);
    }
    if let Some(id) = hint.filter(|_| best_abs.is_none()) {
        // (A translation the hint names is as good as one the probe found: the same checks passed.)
        if template_match(
            &block_by_id,
            id,
            rip,
            gpa0,
            context,
            pic_mode,
            gens,
            gen_wrapped,
            &mut page1,
            &mut best_abs,
            &mut saw_wrong_page1,
            allow_tier0,
        ) == Probe::Match
        {
            return (Some(id), saw_wrong_page1);
        }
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

/// Queries `table` via `execute_match`, returning `Ok((Some((id, walked)), remapped))` on hit,
/// `Ok((None, remapped))` on miss, or `Err(LookupBail)` if `mapped` returned `Mapped::Unknown`.
#[allow(clippy::too_many_arguments)]
pub fn find_executable<'a>(
    table: &Table<'_>,
    block_by_id: impl Fn(u32) -> &'a Block,
    rip: u64,
    gpa0: u64,
    context: u64,
    gens: &[AtomicU32],
    gen_wrapped: &impl Fn() -> u64,
    mapped: &mut impl FnMut(&BlockSnapshot) -> Mapped,
) -> Result<(Option<(u32, u32)>, bool), LookupBail> {
    let mut matched_walked = 0u32;
    let mut remapped = false;
    let mut bail = false;
    let found = table.find(fkeys::hash_at(gpa0, rip, context), |cand_id| {
        match execute_match(
            &block_by_id,
            cand_id,
            rip,
            gpa0,
            context,
            gens,
            gen_wrapped,
            mapped,
        ) {
            ExecuteStep::Match(walked) => {
                matched_walked = walked;
                Probe::Match
            }
            ExecuteStep::Other { remapped: r } => {
                remapped |= r;
                Probe::Other
            }
            ExecuteStep::Dead => Probe::Dead,
            ExecuteStep::Bail => {
                bail = true;
                Probe::Match
            }
        }
    });
    if bail {
        return Err(LookupBail);
    }
    Ok((found.map(|id| (id, matched_walked)), remapped))
}

/// Pure eligibility check for `lookup_peek` spec filtering in `prelink_placed`: accepts unguessed blocks, or
/// guessed blocks whose x87 guess has not varied at `rip` and matches `required_spec`.
#[inline(always)]
pub const fn peek_spec_ok(cand_spec: u32, varied: bool, required_spec: Option<u32>) -> bool {
    match required_spec {
        None => true,
        Some(req) => cand_spec == 0 || (!varied && cand_spec == req),
    }
}

/// Overflow sentinel state when `Control::ctlb_listed` exceeds `CTLB_LIST_ENTRIES`:
/// - `CTLB_OVERFLOW_DIRTY`: table overflowed list capacity and at least one slot has since been cleared without resetting
///   to an exact list; the next empty-slot `ctlb_fill` runs `compact_ctlb_list` once.
/// - `CTLB_OVERFLOW_FULL`: `compact_ctlb_list` observed `>= CTLB_LIST_ENTRIES` live non-zero slots and no slot has been
///   cleared since; empty-slot fills skip full-table scans until a slot is cleared.
pub const CTLB_OVERFLOW_DIRTY: u64 = natemu_abi::execution::cache::CTLB_LIST_ENTRIES as u64 + 1;
pub const CTLB_OVERFLOW_FULL: u64 = natemu_abi::execution::cache::CTLB_LIST_ENTRIES as u64 + 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CtlbFillStep {
    Append,
    CompactThenAppend,
    SkipOverflowed,
}

/// Action to take in `ctlb_fill` before filling an empty (`old == 0`) slot when `ctlb_listed == listed`.
#[inline(always)]
pub const fn ctlb_empty_fill_step(listed: u64) -> CtlbFillStep {
    let cap = natemu_abi::execution::cache::CTLB_LIST_ENTRIES as u64;
    if listed < cap {
        CtlbFillStep::Append
    } else if listed <= CTLB_OVERFLOW_DIRTY {
        CtlbFillStep::CompactThenAppend
    } else {
        CtlbFillStep::SkipOverflowed
    }
}

/// Updated `ctlb_listed` after `compact_ctlb_list` counts `live` non-zero CTLB slots.
#[inline(always)]
pub const fn ctlb_after_compact(live: usize) -> u64 {
    if live >= natemu_abi::execution::cache::CTLB_LIST_ENTRIES {
        CTLB_OVERFLOW_FULL
    } else {
        live as u64
    }
}

/// Updated `ctlb_listed` after clearing one or more CTLB slots (`FULL` -> `DIRTY`, never dropping below `DIRTY`).
#[inline(always)]
pub const fn ctlb_after_clear(listed: u64) -> u64 {
    if listed > CTLB_OVERFLOW_DIRTY { CTLB_OVERFLOW_DIRTY } else { listed }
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
        && walked & WALK_GLOBAL == 0
}

/// Effective leaf flags from source pages' raw walks (`[a, b]`, unused page `WALK_GLOBAL`): global iff every leaf has
/// `PTE.G` AND `CR4.PGE` is enabled; large iff any leaf is `2 MiB`.
#[inline(always)]
pub const fn leaves(cr4: u64, [a, b]: [u32; 2]) -> u32 {
    use natemu_abi::execution::{CR4_PGE, cache::WALK_LARGE};
    let global = cr4 & CR4_PGE != 0 && a & b & WALK_GLOBAL != 0;
    (if global { WALK_GLOBAL } else { 0 }) | (a | b) & WALK_LARGE
}

/// Global eligibility gate for `cache::share`: effective global targets cannot be shared cleanly (no `UNSHAREABLE` poison).
#[inline(always)]
pub const fn share_target_global_eligible(target_global: bool) -> bool {
    !target_global
}

/// The shared L2 key a record is filed under (U7): a translation runs at any address of its frames and is found by
/// the frame's key ([`fkeys::hash`]); every other record runs at its own address only and is filed under that
/// ([`fkeys::hash_at`]), so that the aliases of a frame are not one probe chain. Every probe checks the record it
/// reads in full, so the key decides only where a record is looked for: [`find_executable`] and the peeks under
/// `hash_at`, [`find_template`] under `hash`.
pub fn record_key(b: &Block) -> u64 {
    if b.flags & TRANSLATION != 0 {
        fkeys::hash(b.source_gpa[0], b.rip, b.context)
    } else {
        fkeys::hash_at(b.source_gpa[0], b.rip, b.context)
    }
}

/// U7: a record [`template_match`] can give as an absolute template (relocatable, placed code that runs at its own
/// address).
pub fn is_template(b: &Block) -> bool {
    b.flags & (TRANSLATION | STEP | TAIL_FLAG | INTERPRETED | INSTANCE | SYSTEM | DEAD | DETACHED | RELOCATABLE)
        == RELOCATABLE
}
/// U7: what `cand` is to `new`'s slot under the frame's key: a live template of the same frames, context, page
/// offset and half and x87 guess is the key's template already (`Match`: `new` takes no slot); a dead record's slot
/// may be taken.
pub fn template_probe(new: &Block, cand: &Block, gens: &[AtomicU32], gen_wrapped: u64) -> Probe {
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
    if is_template(cand)
        && cand.spec == new.spec
        && cand.source_gpa == new.source_gpa
        && cand.context == new.context
        && (cand.rip ^ new.rip) & ((1 << 63) | 0xfff) == 0
    {
        Probe::Match
    } else {
        Probe::Other
    }
}

/// R7 steps 1-5: drains invalidations, checks flush BEFORE touching `new_id`, checks marks, generations,
/// and `extra_live`, runs `on_commit()`, stores `BLOCK_READY` (`Release`), and runs `on_ready(new_id)`.
/// Shared by public [`publish_record_capped`] and detached publication (which stops before L2/hint insertion).
#[allow(clippy::too_many_arguments)]
#[allow(dead_code)]
pub fn commit_unready_record<'a>(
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
) -> Result<(), PublishOutcome> {
    let now_epoch = drain_epoch();
    if now_epoch != placed_epoch || now_epoch != missed {
        return Err(PublishOutcome::Flushed);
    }
    {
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
            return Err(PublishOutcome::Stale);
        }
    }
    on_commit();
    // SAFETY: `new_id` is owned by the current arena, `now_epoch == placed_epoch`, and no `&Block` borrow is live.
    unsafe { store_ready(block_ptr_by_id(new_id)) };
    on_ready(new_id);
    Ok(())
}

/// R7 steps 3-5: drains invalidations, checks flush BEFORE touching `new_id`, checks marks and generations, stores
/// `BLOCK_READY` (`Release`), and publishes `new_id` into `table` (validating any adopted winner).
#[allow(clippy::too_many_arguments)]
pub fn publish_record_capped<'a>(
    table: &Table<'_>,
    block_by_id: impl Fn(u32) -> &'a Block,
    block_ptr_by_id: impl Fn(u32) -> *mut Block,
    gens: &[AtomicU32],
    gen_wrapped: &impl Fn() -> u64,
    new_id: u32,
    placed_epoch: u64,
    missed: u64,
    l2_cap: Option<(&AtomicU64, u64)>,
    marked_ok: impl Fn(u64) -> bool,
    extra_live: impl Fn() -> bool,
    drain_epoch: impl FnMut() -> u64,
    on_commit: impl FnMut(),
    on_ready: impl FnMut(u32),
    mut retire: impl FnMut(u32),
) -> PublishOutcome {
    if let Err(outcome) = commit_unready_record(
        &block_by_id,
        block_ptr_by_id,
        gens,
        gen_wrapped,
        new_id,
        placed_epoch,
        missed,
        &marked_ok,
        &extra_live,
        drain_epoch,
        on_commit,
        on_ready,
        &mut retire,
    ) {
        return outcome;
    }
    let key = record_key(block_by_id(new_id));
    let published = {
        let b = block_by_id(new_id);
        let probe = |cand_id| publish_probe(b, block_by_id(cand_id), gens, gen_wrapped());
        if let Some((l2_live, l2_limit)) = l2_cap {
            table.publish_capped(key, new_id, l2_live, l2_limit, probe)
        } else {
            table.publish(key, new_id, probe)
        }
    };
    match published {
        Published::Here => {
            // U7: the frame key's shared template. A relocatable absolute record also takes a slot under the frame's
            // key ([`fkeys::hash`], where [`find_template`] probes), unless a live template of that key holds one
            // already: at most one a key (two from a race), whatever the number of addresses the frame runs at, and
            // a dead one's slot is taken in place. The record is published already (ready, found under its own
            // address); this slot is one more way to it, and whoever follows it checks the record
            // ([`template_match`]). Best effort: not made in the last quarter of the L2's limit, which is kept for
            // records.
            let b = block_by_id(new_id);
            if is_template(b) {
                let key = fkeys::hash(b.source_gpa[0], b.rip, b.context);
                let probe = |cand_id| template_probe(b, block_by_id(cand_id), gens, gen_wrapped());
                let _ = match l2_cap {
                    Some((l2_live, l2_limit)) => table.publish_capped(key, new_id, l2_live, l2_limit - l2_limit / 4, probe),
                    None => table.publish(key, new_id, probe),
                };
            }
            PublishOutcome::Ready(new_id)
        }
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

#[allow(dead_code)]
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
    drain_epoch: impl FnMut() -> u64,
    on_commit: impl FnMut(),
    on_ready: impl FnMut(u32),
    retire: impl FnMut(u32),
) -> PublishOutcome {
    publish_record_capped(
        table,
        block_by_id,
        block_ptr_by_id,
        gens,
        gen_wrapped,
        new_id,
        placed_epoch,
        missed,
        None,
        marked_ok,
        extra_live,
        drain_epoch,
        on_commit,
        on_ready,
        retire,
    )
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

/// Advances TLB flush epoch state (`epoch`, and `global_epoch` / `global_flushes` when `global`).
#[inline(always)]
pub fn tlb_flush_state(
    global: bool,
    epoch: &mut u64,
    global_epoch: &mut u64,
    global_flushes: &mut u64,
) {
    *epoch += 1;
    if global {
        *global_epoch = *epoch;
        *global_flushes += 1;
    }
}

/// Inserts or updates `(rip, context) -> (tag32, id)` in `ways` (4-way set), scanning all 4 ways first for an
/// existing matching key (only dereferencing `block_by_id` when `tag32` matches) so an earlier empty way never
/// duplicates a key in a later way:
/// - On same-key match, updates `ways[w] = pack_remap_slot(tag32, id)`.
/// - Otherwise if an empty slot exists (`first_empty`), writes `ways[w] = pack_remap_slot(tag32, id)` without
///   dereferencing any non-matching occupied way.
/// - Otherwise scans `ways` for the first dead, unready, or stale-gen victim and evicts it; if all 4 ways hold
///   live ready records, evicts `w = (id as usize) & (REMAP_INDEX_WAYS - 1)`.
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
) {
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
            ways[w] = pack_remap_slot(tag32, id);
            return;
        }
    }
    if let Some(w) = first_empty {
        ways[w] = pack_remap_slot(tag32, id);
        return;
    }
    for slot in ways.iter_mut() {
        let cur = *slot as u32;
        let cb = block_by_id(cur);
        let st = state_acquire(cb);
        if st & (BLOCK_READY | BLOCK_DEAD) != BLOCK_READY
            || cb.flags & DEAD != 0
            || !gens_live_in(gens, cb, gen_wrapped)
        {
            *slot = pack_remap_slot(tag32, id);
            return;
        }
    }
    let w = (id as usize) & (REMAP_INDEX_WAYS - 1);
    ways[w] = pack_remap_slot(tag32, id);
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
            && b.flags & (DEAD | TRANSLATION | INTERPRETED | STEP | DETACHED) == 0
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

/// Validates whether a single block placement fits an empty store under the active store caps.
#[allow(clippy::too_many_arguments)]
#[inline(always)]
pub const fn fits_empty_store_code_in(
    region_chunk_cap: u64,
    code_limit: u64,
    record_limit: u64,
    l2_limit: u64,
    l2_window: u64,
    test_reserved: u64,
    size: u64,
    lead: u32,
    rec_need: u64,
) -> bool {
    use natemu_abi::execution::cache::{FIRST_RECORD_OFFSET, store};
    let reserved = if test_reserved != 0 { 64 } else { 0 };
    region_chunk_cap >= 1
        && code_limit >= store::CHUNK_BYTES
        && record_limit >= store::RECORD_CHUNK_BYTES
        && l2_limit >= 1
        && l2_window >= 1
        && size + lead as u64 <= store::CHUNK_BYTES - reserved
        && rec_need <= store::RECORD_CHUNK_BYTES - FIRST_RECORD_OFFSET
}

/// Validates whether a single system record fits an empty store under the active store caps.
#[inline(always)]
pub const fn fits_empty_store_system_in(record_limit: u64, l2_limit: u64, l2_window: u64) -> bool {
    use natemu_abi::execution::cache::{FIRST_RECORD_OFFSET, store};
    record_limit >= store::RECORD_CHUNK_BYTES
        && store::SYS_RECORD_STRIDE <= store::RECORD_CHUNK_BYTES - FIRST_RECORD_OFFSET
        && l2_limit >= 1
        && l2_window >= 1
}

/// Pushes one `(t, slot, block_id)` reverse-map node onto `arena` and prepends it to `*head`.
#[inline(always)]
pub fn l1_arena_push(
    head: &mut u32,
    arena: &mut [natemu_abi::execution::cache::L1FrameItem],
    arena_used: &mut u64,
    t: usize,
    slot: usize,
    block_id: u32,
) {
    let idx = *arena_used as usize;
    *arena_used += 1;
    let prev = *head;
    arena[idx] = natemu_abi::execution::cache::L1FrameItem {
        entry: ((t as u32) << 16) | (slot as u32),
        block_id,
        next: prev,
        lnext: 0,
    };
    *head = (idx + 1) as u32;
}

/// U2 piece L: a linear head's word ([`natemu_abi::execution::cache::LIN_LOCAL`], [`natemu_abi::execution::cache::LIN_GLOBAL`]):
/// the TLB epoch its chain is of (`epoch` or `global_epoch`) and the chain's first item (index + 1; 0: none).
#[inline(always)]
pub const fn lin_head(epoch: u64, first: u32) -> u64 {
    (epoch & 0xffff_ffff) << 32 | first as u64
}
/// U2 piece L: the first item of `head`'s chain in `epoch` (a head of another epoch is empty).
#[inline(always)]
pub const fn lin_first(head: u64, epoch: u64) -> u32 {
    if head >> 32 == epoch & 0xffff_ffff { head as u32 } else { 0 }
}
/// U2 piece L: pushes the linear item of L1 entry `(t, slot)` holding `block_id` onto `*head`'s chain in `epoch`.
#[inline(always)]
pub fn lin_push(
    head: &mut u64,
    epoch: u64,
    arena: &mut [natemu_abi::execution::cache::L1FrameItem],
    arena_used: &mut u64,
    t: usize,
    slot: usize,
    block_id: u32,
) {
    let idx = *arena_used as usize;
    *arena_used += 1;
    arena[idx] = natemu_abi::execution::cache::L1FrameItem {
        entry: ((t as u32) << 16) | (slot as u32),
        block_id,
        next: 0,
        lnext: lin_first(*head, epoch),
    };
    *head = lin_head(epoch, (idx + 1) as u32);
}
/// U2 piece L: walks `*head`'s chain in `epoch`, asking `keep(t, slot, block_id)` of each item; an item it refuses
/// (stale: its entry holds another block now; or just emptied) is unlinked, so a chain stays as long as its live
/// entries. Returns the items visited.
#[inline(always)]
pub fn lin_walk(
    head: &mut u64,
    epoch: u64,
    arena: &mut [natemu_abi::execution::cache::L1FrameItem],
    mut keep: impl FnMut(usize, usize, u32) -> bool,
) -> u64 {
    let mut cur = lin_first(*head, epoch);
    let (mut first, mut last, mut visited) = (0u32, 0u32, 0u64);
    while cur != 0 {
        let item = arena[cur as usize - 1];
        visited += 1;
        if keep((item.entry >> 16) as usize, (item.entry & 0xffff) as usize, item.block_id) {
            if last == 0 {
                first = cur;
            } else {
                arena[last as usize - 1].lnext = cur;
            }
            last = cur;
        }
        cur = item.lnext;
    }
    if last != 0 {
        arena[last as usize - 1].lnext = 0;
    }
    *head = lin_head(epoch, first);
    visited
}
/// U2 piece L / Stage 2 (B4): the keys of the linear chains an L1 entry covering inclusive `[first, last]` belongs on:
/// its 2 MiB regions when filled through a large leaf (an INVLPG anywhere in the region drops it), else its pages.
#[inline(always)]
pub const fn lin_keys_span(first: u64, last: u64, large: bool) -> [Option<u64>; 2] {
    use natemu_abi::execution::cache::LIN_REGION;
    let (a, b) = if large {
        (LIN_REGION | first >> 21, LIN_REGION | last >> 21)
    } else {
        (first >> 12, last >> 12)
    };
    [Some(a), if a != b { Some(b) } else { None }]
}
/// U2 piece L: the keys of the linear chains an L1 entry tagged `rip` for a single-block of `guest_bytes` belongs on.
#[inline(always)]
pub const fn lin_keys(rip: u64, guest_bytes: u32, large: bool) -> [Option<u64>; 2] {
    let (first, last) = span_of(rip, guest_bytes, 0, false);
    lin_keys_span(first, last, large)
}
/// U2 piece L: whether an entry tagged `tag` (`large`: filled through a large leaf) may cover `key`'s page or region.
/// The second page is taken for covered whether or not the block reaches it (no record is read): emptying an entry
/// too many costs a miss, never a result.
#[inline(always)]
pub const fn lin_covers(tag: u64, large: bool, key: u64) -> bool {
    use natemu_abi::execution::cache::LIN_REGION;
    let (p0, p1) = (tag >> 12, (tag >> 12).wrapping_add(1));
    if key & LIN_REGION != 0 {
        let r = key & (LIN_REGION - 1);
        large && (p0 >> 9 == r || p1 >> 9 == r)
    } else {
        p0 == key || p1 == key
    }
}

/// Walks a page's `L1_ARENA` list from `*head`, invokes `on_item(t, slot, block_id)` for each valid entry, and clears `*head`.
#[inline(always)]
pub fn l1_arena_drain_page(
    head: &mut u32,
    arena: &[natemu_abi::execution::cache::L1FrameItem],
    mut on_item: impl FnMut(usize, usize, u32),
) {
    use natemu_abi::execution::cache::{L1_ENTRIES, L1_TABLES};
    let mut cur = *head;
    while cur != 0 {
        let item = arena[cur as usize - 1];
        let t = (item.entry >> 16) as usize;
        let slot = (item.entry & 0xffff) as usize;
        // (U3: a code-TLB item names the slot in its `block_id` field; the caller tells by the table number.)
        if (t < L1_TABLES && slot < L1_ENTRIES)
            || t == natemu_abi::execution::cache::CTLB_ITEM as usize
            || t == natemu_abi::execution::cache::GTLB_ITEM as usize
        {
            on_item(t, slot, item.block_id);
        }
        cur = item.next;
    }
    *head = 0;
}

/// Scans only the committed `[0..entry.count)` prefixes of allocated `SYS_REC_CHUNKS` in reverse order.
#[allow(dead_code)]
#[inline(always)]
pub fn sys_rec_chunks_find<'a>(
    chunks: &[natemu_abi::execution::cache::SysRecChunk],
    block_by_id: impl Fn(u32) -> &'a Block,
    matches: impl Fn(&Block) -> bool,
) -> Option<&'a Block> {
    use natemu_abi::execution::cache::store::SYS_RECORD_STRIDE;
    for entry in chunks.iter().rev() {
        for k in (0..entry.count).rev() {
            let off = u64::from(entry.chunk_off) + u64::from(k) * SYS_RECORD_STRIDE;
            let b = block_by_id((off >> 4) as u32);
            if matches(b) {
                return Some(b);
            }
        }
    }
    None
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
            && b.flags & (DEAD | TRANSLATION | INTERPRETED | DETACHED) == 0
            && gens_live_in(gens, b, gen_wrapped)
        {
            return Some(b);
        }
        i = (i + 1) & mask;
    }
    None
}

/// Inserts `id` at the front (MRU) of a 4-way `PC_HINTS_TABLE` set, preserving other distinct entries.
#[inline(always)]
pub fn pc_hint_insert(ways: &mut [u32; 4], id: u32) {
    if ways[0] == id {
        return;
    }
    if ways[1] == id {
        ways[1] = ways[0];
        ways[0] = id;
    } else if ways[2] == id {
        ways[2] = ways[1];
        ways[1] = ways[0];
        ways[0] = id;
    } else {
        ways[3] = ways[2];
        ways[2] = ways[1];
        ways[1] = ways[0];
        ways[0] = id;
    }
}

/// Seeds `id` into the first empty (`0`) slot of a 4-way `PC_HINTS_TABLE` set without evicting existing entries.
/// Returns `true` when `ways` was modified.
#[inline(always)]
pub fn pc_hint_seed(ways: &mut [u32; 4], id: u32) -> bool {
    for w in ways.iter_mut() {
        if *w == id {
            return false;
        }
        if *w == 0 {
            *w = id;
            return true;
        }
    }
    false
}

/// Peeks the next claimable 256 KiB code chunk `(claim_cur, chunk_idx, start, row_end)`
/// at `code_fill` using the same region-skipping and cap rules as `claim_code_chunk` without mutating.
#[allow(dead_code)]
pub const fn peek_next_code_chunk(
    code_fill: u64,
    code_limit: u64,
    region_chunk_cap: u64,
    byte_cap: u64,
    regions: u64,
    test_reserved: u64,
) -> Option<(u64, usize, u64, u64)> {
    use natemu_abi::execution::cache::store::{CHUNK_BYTES, CHUNKS_PER_REGION, REGION_CODE, code_start, row_offset};
    let mut cur = code_fill;
    while cur < code_limit {
        let r = cur / REGION_CODE;
        if r >= regions {
            return None;
        }
        let cur_in_r = cur % REGION_CODE;
        let in_r_chunk = cur_in_r / CHUNK_BYTES;
        if in_r_chunk >= region_chunk_cap || cur_in_r >= byte_cap {
            cur = (r + 1) * REGION_CODE;
            continue;
        }
        let Some(end) = cur.checked_add(CHUNK_BYTES) else {
            return None;
        };
        if end > code_limit {
            return None;
        }
        let idx = (cur / CHUNK_BYTES) as usize;
        let row_start = row_offset(cur);
        let region_limit = code_start(r) + byte_cap;
        let row_end = if row_start + CHUNK_BYTES < region_limit {
            row_start + CHUNK_BYTES
        } else {
            region_limit
        };
        let last_chunk = ((regions - 1) * CHUNKS_PER_REGION) as usize;
        let start = if idx == last_chunk && test_reserved != 0 {
            row_start + 64
        } else {
            row_start
        };
        if start >= row_end {
            return None;
        }
        return Some((cur, idx, start, row_end));
    }
    None
}

/// Refusal reason from [`preflight_detached_in`], keeping placement exclusion distinct from branch reach.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DetachedRefuse {
    PlacementExcluded,
    OracleExhausted,
    BudgetExhausted,
    BranchOutOfReach,
}

/// Cursor snapshot and constraints for pure non-mutating detached placement preflight.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DetachedPreflightInput {
    pub code_chunk_owned: bool,
    pub chunk_records_count: u32,
    pub seg: SegFill,
    pub store_code_used: u64,
    pub store_code_end: u64,
    pub store_rec_used: u64,
    pub store_rec_end: u64,
    pub owner_slot_at: u64,
    pub code_size: u32,
    pub rec_bytes: u64,
    pub is_pic: bool,
    pub check_block_at: bool,
    pub oracle_ids_used: u32,
    pub promo_bytes_used: u64,
    pub promo_budget_bytes: u64,
}

/// Verified detached placement geometry produced by [`preflight_detached_in`].
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DetachedLayout {
    pub start: u64,
    pub code: u64,
    pub code_end: u64,
    pub rec_offset: u64,
    pub rec_end: u64,
    pub next_seg: SegFill,
    pub branch_word: u32,
    pub promo_bytes: u64,
}

/// Rounds `v` up to a power-of-two `align` without panicking on overflow.
const fn align_up_pow2(v: u64, align: u64) -> Option<u64> {
    let mask = align - 1;
    match v.checked_add(mask) {
        Some(n) => Some(n & !mask),
        None => None,
    }
}

/// Checks whether a detached entry (`code_size >= ENTRY_OFFSET + 4`, `start % 16 == 0`) placed at
/// the next linear allocation (`min_entry`) in `[store_code_used, store_code_end)` can be reached
/// by `b` from `owner_slot_at`.
#[allow(dead_code)]
pub const fn chunk_can_reach_slot(
    owner_slot_at: u64,
    store_code_used: u64,
    store_code_end: u64,
    is_pic: bool,
) -> bool {
    let lead = if is_pic { PIC_LEAD as u64 } else { 0 };
    let min_span = lead + ENTRY_OFFSET as u64 + 4;
    let Some(min_start) = align_up_pow2(store_code_used, 16) else {
        return false;
    };
    let Some(max_end_base) = store_code_end.checked_sub(min_span) else {
        return false;
    };
    let max_start = max_end_base & !15;
    if min_start > max_start {
        return false;
    }
    let entry_off = lead + ENTRY_OFFSET as u64;
    let Some(min_entry) = min_start.checked_add(entry_off) else {
        return false;
    };
    branch_in_reach(owner_slot_at, min_entry).is_some()
}

/// Cursor snapshot and constraints for pure pre-compile detached reach and placement preflight.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DetachedPossibleInput {
    pub code_chunk_owned: bool,
    pub chunk_records_count: u32,
    pub store_code_used: u64,
    pub store_code_end: u64,
    pub store_rec_used: u64,
    pub store_rec_end: u64,
    pub owner_slot_at: u64,
    pub is_pic: bool,
    pub check_block_at: bool,
    pub oracle_ids_used: u32,
    pub promo_bytes_used: u64,
    pub promo_budget_bytes: u64,
}

const fn preflight_detached_record(
    code_chunk_owned: bool,
    chunk_records_count: u32,
    store_rec_used: u64,
    store_rec_end: u64,
    rec_bytes: u64,
    check_block_at: bool,
    oracle_ids_used: u32,
) -> Result<(u64, u64), DetachedRefuse> {
    if check_block_at && oracle_ids_used as usize >= ORACLE_MAX {
        return Err(DetachedRefuse::OracleExhausted);
    }
    if !code_chunk_owned || chunk_records_count as usize >= CHUNK_MAX_RECORDS || store_rec_end == 0 {
        return Err(DetachedRefuse::PlacementExcluded);
    }
    let Some(rec_offset) = align_up_pow2(store_rec_used, RECORD_ALIGN) else {
        return Err(DetachedRefuse::PlacementExcluded);
    };
    let Some(rec_sum) = rec_offset.checked_add(rec_bytes) else {
        return Err(DetachedRefuse::PlacementExcluded);
    };
    let Some(rec_end) = align_up_pow2(rec_sum, RECORD_ALIGN) else {
        return Err(DetachedRefuse::PlacementExcluded);
    };
    if rec_offset == 0 || rec_end > store_rec_end {
        return Err(DetachedRefuse::PlacementExcluded);
    }
    Ok((rec_offset, rec_end))
}

/// Pre-compile detached placement and reach check strictly inside the installing vCPU's already-owned chunks.
/// Never mutates any cursor or claims a new chunk.
#[allow(dead_code)]
pub const fn preflight_detached_possible(input: DetachedPossibleInput) -> Result<(), DetachedRefuse> {
    let (_, rec_end) = match preflight_detached_record(
        input.code_chunk_owned,
        input.chunk_records_count,
        input.store_rec_used,
        input.store_rec_end,
        core::mem::size_of::<Block>() as u64,
        input.check_block_at,
        input.oracle_ids_used,
    ) {
        Ok(v) => v,
        Err(e) => return Err(e),
    };
    let lead = if input.is_pic { PIC_LEAD as u64 } else { 0 };
    let min_total = ENTRY_OFFSET as u64 + 4 + lead;
    let Some(min_start) = align_up_pow2(input.store_code_used, 16) else {
        return Err(DetachedRefuse::PlacementExcluded);
    };
    let Some(min_code_end) = min_start.checked_add(min_total) else {
        return Err(DetachedRefuse::PlacementExcluded);
    };
    if min_code_end > input.store_code_end {
        return Err(DetachedRefuse::PlacementExcluded);
    }
    let min_promo_bytes = (min_code_end - input.store_code_used) + (rec_end - input.store_rec_used);
    if input.promo_bytes_used >= input.promo_budget_bytes {
        return Err(DetachedRefuse::BudgetExhausted);
    }
    match input.promo_bytes_used.checked_add(min_promo_bytes) {
        Some(n) if n <= input.promo_budget_bytes => {}
        _ => return Err(DetachedRefuse::BudgetExhausted),
    }
    if !chunk_can_reach_slot(
        input.owner_slot_at,
        input.store_code_used,
        input.store_code_end,
        input.is_pic,
    ) {
        return Err(DetachedRefuse::BranchOutOfReach);
    }
    Ok(())
}

/// Preflights detached code and record placement strictly inside the installing vCPU's already-owned chunks
/// on copies of its cursors (`want = 0`, `hot_size = 0`, `lead = 0` abs or `PIC_LEAD` PIC).
/// Never mutates any caller cursor or claims a new chunk.
#[allow(dead_code)]
pub fn preflight_detached_in(input: DetachedPreflightInput) -> Result<DetachedLayout, DetachedRefuse> {
    let (rec_offset, rec_end) = preflight_detached_record(
        input.code_chunk_owned,
        input.chunk_records_count,
        input.store_rec_used,
        input.store_rec_end,
        input.rec_bytes,
        input.check_block_at,
        input.oracle_ids_used,
    )?;
    if input.code_size == 0 || input.code_size % 4 != 0 {
        return Err(DetachedRefuse::PlacementExcluded);
    }
    let lead = if input.is_pic { PIC_LEAD } else { 0 };
    let total = u64::from(input.code_size) + u64::from(lead);
    let mut seg = input.seg;
    let mut code_used = input.store_code_used;
    let Some((start, _)) = seg.reserve(&mut code_used, input.store_code_end, 0, total, 0) else {
        return Err(DetachedRefuse::PlacementExcluded);
    };
    let code = start + u64::from(lead);
    let code_end = start + total;
    let promo_bytes = (code_end - input.store_code_used) + (rec_end - input.store_rec_used);
    if input
        .promo_bytes_used
        .checked_add(promo_bytes)
        .is_none_or(|n| n > input.promo_budget_bytes)
    {
        return Err(DetachedRefuse::BudgetExhausted);
    }
    let detached_entry = code + u64::from(ENTRY_OFFSET);
    let Some(branch_word) = branch_in_reach(input.owner_slot_at, detached_entry) else {
        return Err(DetachedRefuse::BranchOutOfReach);
    };
    Ok(DetachedLayout {
        start,
        code,
        code_end,
        rec_offset,
        rec_end,
        next_seg: seg,
        branch_word,
        promo_bytes,
    })
}

/// Validates whether a `SLOTTED` record's `DETACHED` target preserves identity, context, lifetime, and ABI.
#[allow(dead_code)]
pub fn detached_target_matches(
    owner: &Block,
    dest: &Block,
    branch_target_off: u64,
    code_va: u64,
    same_epoch: bool,
) -> bool {
    detached_slot_matches(owner, dest, branch_target_off, code_va, state_acquire(dest), same_epoch)
}

/// Transient exclusive lock value in `PromotionSample::packed` (`owner_id = 0`, `count = 0`,
/// `PROMO_SAMPLE_NOMINATED` bit set). Disjoint from `0` (empty) and every valid `owner_id != 0` entry.
#[allow(dead_code)]
pub const PROMO_SAMPLE_LOCKED: u64 = natemu_abi::execution::cache::store::PROMO_SAMPLE_NOMINATED;

enum SampleInc {
    Done(bool),
    Locked,
    NotThisOwner,
}

#[allow(clippy::too_many_arguments)]
fn try_increment_sample_slot(
    slot: &[AtomicU64; 2],
    owner_id: u32,
    epoch: u64,
    rip: u64,
    context: u64,
    is_pic: bool,
    can_nominate: bool,
    threshold: u64,
    nom_slot: &mut PromotionNomination,
    stats: &mut PromotionStats,
    get_store_epoch: &impl Fn() -> u64,
) -> SampleInc {
    use natemu_abi::execution::cache::store;
    let epoch_atom = &slot[0];
    let packed_atom = &slot[1];
    let mut cur = packed_atom.load(Ordering::Acquire);
    loop {
        if cur == 0 {
            return SampleInc::NotThisOwner;
        }
        if cur == PROMO_SAMPLE_LOCKED {
            return SampleInc::Locked;
        }
        if epoch_atom.load(Ordering::Acquire) != epoch || get_store_epoch() != epoch {
            return SampleInc::NotThisOwner;
        }
        let cur_owner = (cur & store::PROMO_SAMPLE_OWNER_MASK) as u32;
        if cur_owner != owner_id {
            return SampleInc::NotThisOwner;
        }
        if cur & store::PROMO_SAMPLE_NOMINATED != 0 {
            return SampleInc::Done(false);
        }
        let cur_count = (cur & store::PROMO_SAMPLE_COUNT_MASK) >> store::PROMO_SAMPLE_COUNT_SHIFT;
        let new_count = cur_count
            .saturating_add(1)
            .min(store::PROMO_SAMPLE_MAX_COUNT);
        let nom = can_nominate && new_count >= threshold && nom_slot.valid == 0;
        let mut next = u64::from(owner_id) | (new_count << store::PROMO_SAMPLE_COUNT_SHIFT);
        if nom {
            next |= store::PROMO_SAMPLE_NOMINATED;
        }
        if next == cur {
            return SampleInc::Done(false);
        }
        match packed_atom.compare_exchange(cur, next, Ordering::SeqCst, Ordering::Acquire) {
            Ok(_) => {
                if nom {
                    *nom_slot = PromotionNomination {
                        valid: 1,
                        store_epoch: epoch,
                        rip,
                        context,
                        owner_id,
                        is_pic: u32::from(is_pic),
                    };
                    stats.nominated += 1;
                    return SampleInc::Done(true);
                }
                return SampleInc::Done(false);
            }
            Err(now) => cur = now,
        }
    }
}

/// Aggregates a sample hit for `(owner_id, epoch)` in `PromotionStore::samples` using 8-way bounded
/// linear probing (`PROMO_SAMPLE_WAYS`) with priority reuse:
/// 1) empty or stale-epoch slots,
/// 2) retired incumbents (`is_retired`: dead or already patched),
/// 3) cold un-nominated incumbents with `count <= 1`.
/// Only latches `PROMO_SAMPLE_NOMINATED` when `can_nominate` is true and `nom_slot.valid == 0` so an
/// out-of-reach vCPU or a pending nomination never locks out an in-reach peer vCPU or another hot block.
#[allow(dead_code, clippy::too_many_arguments)]
pub fn record_sample_nomination_in(
    samples: &[[AtomicU64; 2]],
    owner_id: u32,
    epoch: u64,
    rip: u64,
    context: u64,
    is_pic: bool,
    can_nominate: bool,
    threshold: u64,
    nom_slot: &mut PromotionNomination,
    stats: &mut PromotionStats,
    get_store_epoch: &impl Fn() -> u64,
    is_retired: &impl Fn(u32) -> bool,
) -> bool {
    use natemu_abi::execution::cache::store;
    if owner_id == 0
        || u64::from(owner_id) > store::PROMO_SAMPLE_OWNER_MASK
        || epoch == 0
        || samples.len() != store::PROMO_SAMPLES
        || get_store_epoch() != epoch
    {
        return false;
    }
    let threshold = threshold.clamp(1, store::PROMO_SAMPLE_MAX_COUNT);
    let base = store::promo_sample_slot(owner_id);
    let mask = store::PROMO_SAMPLES - 1;

    for _attempt in 0..4 {
        let mut saw_locked = false;
        // Pass 1: find an existing `(epoch, owner_id)` entry across the 8 ways and increment it.
        for step in 0..store::PROMO_SAMPLE_WAYS {
            let idx = (base + step) & mask;
            match try_increment_sample_slot(
                &samples[idx],
                owner_id,
                epoch,
                rip,
                context,
                is_pic,
                can_nominate,
                threshold,
                nom_slot,
                stats,
                get_store_epoch,
            ) {
                SampleInc::Done(triggered) => return triggered,
                SampleInc::Locked => saw_locked = true,
                SampleInc::NotThisOwner => {}
            }
        }

        // Pass 2: select the highest-priority reusable slot among the 8 ways.
        let mut pref1: Option<(usize, u64)> = None;
        let mut pref2: Option<(usize, u64)> = None;
        let mut pref3: Option<(usize, u64)> = None;

        for step in 0..store::PROMO_SAMPLE_WAYS {
            if get_store_epoch() != epoch {
                return false;
            }
            let idx = (base + step) & mask;
            let epoch_atom = &samples[idx][0];
            let packed_atom = &samples[idx][1];
            let cur = packed_atom.load(Ordering::Acquire);
            if cur == PROMO_SAMPLE_LOCKED {
                saw_locked = true;
                continue;
            }
            let cur_epoch = epoch_atom.load(Ordering::Acquire);
            if cur == 0 || cur_epoch != epoch {
                if pref1.is_none() {
                    pref1 = Some((idx, cur));
                }
                continue;
            }
            let cur_owner = (cur & store::PROMO_SAMPLE_OWNER_MASK) as u32;
            if cur_owner == owner_id {
                match try_increment_sample_slot(
                    &samples[idx],
                    owner_id,
                    epoch,
                    rip,
                    context,
                    is_pic,
                    can_nominate,
                    threshold,
                    nom_slot,
                    stats,
                    get_store_epoch,
                ) {
                    SampleInc::Done(triggered) => return triggered,
                    SampleInc::Locked | SampleInc::NotThisOwner => {
                        saw_locked = true;
                        continue;
                    }
                }
            }
            if pref2.is_none() && is_retired(cur_owner) {
                pref2 = Some((idx, cur));
            } else if pref3.is_none() {
                let already_nominated = cur & store::PROMO_SAMPLE_NOMINATED != 0;
                let cur_count =
                    (cur & store::PROMO_SAMPLE_COUNT_MASK) >> store::PROMO_SAMPLE_COUNT_SHIFT;
                if !already_nominated && cur_count <= 1 {
                    pref3 = Some((idx, cur));
                }
            }
        }

        // Never insert into an alternate way while another way in this bucket is locked, as the
        // locker may be publishing this same `(owner_id, epoch)`.
        if saw_locked {
            core::hint::spin_loop();
            continue;
        }

        let nom = can_nominate && 1 >= threshold && nom_slot.valid == 0;
        let mut new_packed = u64::from(owner_id) | (1u64 << store::PROMO_SAMPLE_COUNT_SHIFT);
        if nom {
            new_packed |= store::PROMO_SAMPLE_NOMINATED;
        }

        if let Some((idx, cur)) = pref1 {
            let epoch_atom = &samples[idx][0];
            let packed_atom = &samples[idx][1];
            if packed_atom
                .compare_exchange(cur, PROMO_SAMPLE_LOCKED, Ordering::SeqCst, Ordering::Acquire)
                .is_ok()
            {
                if get_store_epoch() != epoch {
                    epoch_atom.store(0, Ordering::SeqCst);
                    packed_atom.store(0, Ordering::SeqCst);
                    return false;
                }
                epoch_atom.store(epoch, Ordering::SeqCst);
                packed_atom.store(new_packed, Ordering::SeqCst);
                stats.distinct_owners += 1;
                if nom {
                    *nom_slot = PromotionNomination {
                        valid: 1,
                        store_epoch: epoch,
                        rip,
                        context,
                        owner_id,
                        is_pic: u32::from(is_pic),
                    };
                    stats.nominated += 1;
                    return true;
                }
                return false;
            }
            core::hint::spin_loop();
            continue;
        }

        if let Some((idx, cur)) = pref2.or(pref3) {
            let epoch_atom = &samples[idx][0];
            let packed_atom = &samples[idx][1];
            if epoch_atom.load(Ordering::Acquire) == epoch
                && get_store_epoch() == epoch
                && packed_atom
                    .compare_exchange(cur, new_packed, Ordering::SeqCst, Ordering::Acquire)
                    .is_ok()
            {
                stats.distinct_owners += 1;
                if nom {
                    *nom_slot = PromotionNomination {
                        valid: 1,
                        store_epoch: epoch,
                        rip,
                        context,
                        owner_id,
                        is_pic: u32::from(is_pic),
                    };
                    stats.nominated += 1;
                    return true;
                }
                return false;
            }
            core::hint::spin_loop();
            continue;
        }

        return false;
    }
    false
}

/// Clears or resets `(owner_id, epoch)` across the 8 sample ways:
/// - `free_slot == true`: atomically frees the bucket (`epoch = 0, packed = 0`) after successful slot install.
/// - `free_slot == false`: clears `PROMO_SAMPLE_NOMINATED` and resets count to `0` after a transient decline
///   so the owner can re-nominate after another `threshold` samples.
#[allow(dead_code)]
pub fn clear_sample_nomination_in(
    samples: &[[AtomicU64; 2]],
    owner_id: u32,
    epoch: u64,
    free_slot: bool,
    get_store_epoch: &impl Fn() -> u64,
) {
    use natemu_abi::execution::cache::store;
    if owner_id == 0
        || u64::from(owner_id) > store::PROMO_SAMPLE_OWNER_MASK
        || epoch == 0
        || samples.len() != store::PROMO_SAMPLES
        || get_store_epoch() != epoch
    {
        return;
    }
    let base = store::promo_sample_slot(owner_id);
    let mask = store::PROMO_SAMPLES - 1;
    for step in 0..store::PROMO_SAMPLE_WAYS {
        let idx = (base + step) & mask;
        let epoch_atom = &samples[idx][0];
        let packed_atom = &samples[idx][1];
        let mut cur = packed_atom.load(Ordering::Acquire);
        loop {
            if cur == 0 || cur == PROMO_SAMPLE_LOCKED {
                break;
            }
            if epoch_atom.load(Ordering::Acquire) != epoch || get_store_epoch() != epoch {
                break;
            }
            let cur_owner = (cur & store::PROMO_SAMPLE_OWNER_MASK) as u32;
            if cur_owner != owner_id {
                break;
            }
            if free_slot {
                match packed_atom.compare_exchange(
                    cur,
                    PROMO_SAMPLE_LOCKED,
                    Ordering::SeqCst,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {
                        epoch_atom.store(0, Ordering::Release);
                        packed_atom.store(0, Ordering::Release);
                        break;
                    }
                    Err(now) => cur = now,
                }
            } else {
                let next = u64::from(owner_id);
                if cur == next {
                    break;
                }
                match packed_atom.compare_exchange(
                    cur,
                    next,
                    Ordering::SeqCst,
                    Ordering::Acquire,
                ) {
                    Ok(_) => break,
                    Err(now) => cur = now,
                }
            }
        }
    }
}

/// Entry classification for `entered_rip` and `doorbell`: recognizes `AND_PAGE`/`STORE_BASE`
/// prologue entries on all `PIC` blocks (including `DETACHED | PIC`), while keeping `entry + 4`
/// strictly on `SLOTTED` public records (`!DETACHED`), regardless of whether the slot holds `NOP` or `B`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntryClass {
    pub rip: u64,
    pub pic_word: Option<usize>,
    pub in_guard: bool,
    pub entry_start: u64,
    pub entry_end: u64,
}

#[inline(always)]
pub fn classify_entry_in(
    b: &Block,
    elr: u64,
    x0: u64,
    full: u64,
    code: u64,
    entry: u64,
    running_rip: u64,
    in_stub: bool,
) -> Option<EntryClass> {
    use natemu_abi::execution::cache::{DETACHED, PIC, SLOTTED};
    let pic_entry = b.flags & PIC != 0;
    let slotted_public = b.flags & (SLOTTED | DETACHED) == SLOTTED;
    let entry_start = if pic_entry { full } else { entry };
    let entry_end = if slotted_public { entry + 4 } else { entry };
    if in_stub {
        let rip = if pic_entry { x0 } else { b.rip };
        return Some(EntryClass { rip, pic_word: None, in_guard: true, entry_start, entry_end });
    }
    if pic_entry && elr == full {
        return Some(EntryClass {
            rip: x0,
            pic_word: Some(0),
            in_guard: false,
            entry_start,
            entry_end,
        });
    }
    if pic_entry && elr == code {
        return Some(EntryClass {
            rip: x0 & !0xfff | b.rip & 0xfff,
            pic_word: Some(1),
            in_guard: false,
            entry_start,
            entry_end,
        });
    }
    if elr == entry || (slotted_public && elr == entry + 4) {
        let rip = if pic_entry { running_rip } else { b.rip };
        let pic_word = pic_entry.then_some(2);
        return Some(EntryClass { rip, pic_word, in_guard: false, entry_start, entry_end });
    }
    None
}

/// Checks whether `owner` is a live, ready, unpatched `SLOTTED | TIER0` record eligible for promotion.
#[inline(always)]
pub fn eligible_slotted_owner_in(
    owner: &Block,
    owner_id: Option<u32>,
    gens_live: bool,
    slot_word: u32,
) -> Option<u32> {
    use natemu_abi::execution::{NOP, cache::{PIC, SLOTTED, STI_FIRST, TIER0}, context_bits32};
    let _ = PIC;
    let id = owner_id?;
    if owner.flags & DEAD != 0
        || state_acquire(owner) & (BLOCK_READY | BLOCK_DEAD) != BLOCK_READY
        || !gens_live
        || owner.flags
            & (SLOTTED | TIER0 | DETACHED | INSTANCE | SYSTEM | STEP | TAIL_FLAG | STI_FIRST | INTERPRETED)
            != SLOTTED | TIER0
        || owner.hot_size != 0
        || owner.spec != 0
        || owner.source_gpa[0] == u64::MAX
        || owner.source_gpa[1] != u64::MAX
        || context_bits32(owner.context)
        || owner.code_size < ENTRY_OFFSET + 4
        || owner.guest_bytes == 0
        || owner.rip >> 12 != owner.rip.wrapping_add(u64::from(owner.guest_bytes) - 1) >> 12
        || slot_word != NOP
    {
        return None;
    }
    Some(id)
}

/// Outcome of checking whether a sample bell at `elr` may nominate an owner for promotion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NominationGate {
    Eligible { owner_id: u32, rip: u64, context: u64, is_pic: bool },
    DetachedHit,
    Excluded,
}

/// Evaluates all private/guard/prologue/detached sample gating rules for one sample bell tick.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
pub fn nomination_gate_in(
    promotion: u64,
    is_dispatch_pc: bool,
    is_probe_pc: bool,
    b: Option<&Block>,
    owner_id: Option<u32>,
    elr: u64,
    block_entry: u64,
    running_rip: u64,
    gens_live: bool,
    slot_word: u32,
) -> NominationGate {
    use natemu_abi::execution::cache::{PIC, store::{PROMOTION_FEXC, PROMOTION_IDENTICAL}};
    if !matches!(promotion, PROMOTION_IDENTICAL | PROMOTION_FEXC) || is_dispatch_pc || is_probe_pc {
        return NominationGate::Excluded;
    }
    let Some(b) = b else {
        return NominationGate::Excluded;
    };
    if b.flags & (STEP | TAIL_FLAG) != 0 {
        return NominationGate::Excluded;
    }
    let Some(oid) = owner_id else {
        return NominationGate::Excluded;
    };
    if elr < block_entry {
        return NominationGate::Excluded;
    }
    if b.flags & DETACHED != 0 {
        return NominationGate::DetachedHit;
    }
    if eligible_slotted_owner_in(b, Some(oid), gens_live, slot_word) != Some(oid) {
        return NominationGate::Excluded;
    }
    let is_pic = b.flags & PIC != 0;
    let rip = if is_pic { running_rip } else { b.rip };
    if rip >> 12 != rip.wrapping_add(u64::from(b.guest_bytes) - 1) >> 12
        || (is_pic && ((rip ^ b.rip) & ((1 << 63) | 0xfff)) != 0)
    {
        return NominationGate::Excluded;
    }
    NominationGate::Eligible { owner_id: oid, rip, context: b.context, is_pic }
}

/// Outcome of attempting to commit a detached promotion slot branch (`try_commit_promotion`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromoCommit {
    Installed,
    Deferred,
    Race,
    Abandon,
    Flushed,
}

#[inline(always)]
pub fn claim_promotion_in(claims: &[AtomicU64], claim_seq: &AtomicU64, owner_id: u32) -> Option<u64> {
    use natemu_abi::execution::cache::store;
    let slot = store::promo_claim_slot(owner_id);
    if slot >= claims.len() {
        return None;
    }
    let seq = claim_seq.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
    let token = store::promo_claim_token(seq, owner_id);
    claims[slot]
        .compare_exchange(0, token, Ordering::SeqCst, Ordering::SeqCst)
        .ok()
        .map(|_| token)
}

#[inline(always)]
pub fn release_promotion_in(claims: &[AtomicU64], token: u64, current_epoch: u64, expected_epoch: u64) {
    use natemu_abi::execution::cache::store;
    if token == 0 || current_epoch != expected_epoch {
        return;
    }
    let owner_id = (token & ((1u64 << natemu_abi::shared::RECORD_BITS) - 1)) as u32;
    let slot = store::promo_claim_slot(owner_id);
    if slot < claims.len() {
        let _ = claims[slot].compare_exchange(token, 0, Ordering::SeqCst, Ordering::SeqCst);
    }
}

#[inline(always)]
pub fn promotion_claim_matches_in(
    claims: &[AtomicU64],
    owner_id: u32,
    token: u64,
    current_epoch: u64,
    expected_epoch: u64,
) -> bool {
    use natemu_abi::execution::cache::store;
    if token == 0 || current_epoch != expected_epoch {
        return false;
    }
    let slot = store::promo_claim_slot(owner_id);
    slot < claims.len() && claims[slot].load(Ordering::SeqCst) == token
}

#[inline(always)]
pub fn try_reserve_promotion_budget_in(counter: &AtomicU64, budget: u64, bytes: u64) -> bool {
    let mut cur = counter.load(Ordering::SeqCst);
    loop {
        let Some(next) = cur.checked_add(bytes).filter(|&n| n <= budget) else {
            return false;
        };
        match counter.compare_exchange(cur, next, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return true,
            Err(now) => cur = now,
        }
    }
}

/// Resets shared promotion store accounting and tables while all vCPUs are stopped on reclamation.
#[inline(always)]
pub fn reclaim_promo_store_in(
    bytes: &AtomicU64,
    claims: &[AtomicU64],
    samples: &[[AtomicU64; 2]],
    hot_page_set_locks: &[AtomicU64],
    hot_pages: &[[AtomicU64; 4]],
) {
    bytes.store(0, Ordering::Relaxed);
    for slot in claims {
        slot.store(0, Ordering::Relaxed);
    }
    for s in samples {
        s[0].store(0, Ordering::Relaxed);
        s[1].store(0, Ordering::Relaxed);
    }
    for lock in hot_page_set_locks {
        lock.store(0, Ordering::Relaxed);
    }
    for hp in hot_pages {
        hp[0].store(0, Ordering::Relaxed);
        hp[1].store(0, Ordering::Relaxed);
        hp[2].store(0, Ordering::Relaxed);
        hp[3].store(0, Ordering::Relaxed);
    }
}

/// Dedicated Stage 1 / Stage 2 hot-page sampling gate (decoupled from `SLOTTED` / `nomination_gate_in`).
/// - Always accepts any live, ready `TIER0` block with `STEP | TAIL_FLAG | SYSTEM | INTERPRETED == 0`
///   (returning `is_tier0 = true`).
/// - When `multiblock == MULTIBLOCK_VARIANT_C`, also accepts live, ready 64-bit non-`TIER0`, non-`REGION`,
///   non-`DETACHED` `fexc` blocks with `STEP | TAIL_FLAG | SYSTEM | INTERPRETED == 0` (returning `is_tier0 = false`)
///   so pure-FP/SIMD pages and mixed Tier-0/`fexc` pages qualify for Variant C regions.
/// Returns `Some((frame, sampled_gen, is_tier0))` directly from `b.source_gpa[0]` and `b.page_generations[0]`.
#[allow(dead_code)]
#[inline(always)]
pub fn hot_page_sample_gate_in(
    promotion: u64,
    multiblock: u64,
    is_dispatch_pc: bool,
    is_probe_pc: bool,
    b: Option<&Block>,
    gens_live: bool,
) -> Option<(u64, u32, bool)> {
    use natemu_abi::execution::{
        cache::store::{MULTIBLOCK_VARIANT_C, PROMOTION_HOT_PAGE},
        context_bits32,
    };
    if promotion != PROMOTION_HOT_PAGE || is_dispatch_pc || is_probe_pc {
        return None;
    }
    let b = b?;
    if b.flags & DEAD != 0
        || state_acquire(b) & (BLOCK_READY | BLOCK_DEAD) != BLOCK_READY
        || !gens_live
        || b.flags & (STEP | TAIL_FLAG | SYSTEM | INTERPRETED) != 0
        || b.source_gpa[0] == u64::MAX
        || b.page_generations[0] == GEN_ROLLED
    {
        return None;
    }
    let is_tier0 = b.flags & TIER0 != 0;
    if !is_tier0
        && (multiblock != MULTIBLOCK_VARIANT_C
            || b.flags & (REGION | DETACHED) != 0
            || context_bits32(b.context))
    {
        return None;
    }
    Some((b.source_gpa[0] & !0xfff, b.page_generations[0], is_tier0))
}

#[inline(always)]
const fn hot_page_can_retire_gen(g: u32) -> bool {
    g < GEN_ROLLED - 1 && (g + 1) & 0xffff != 0
}

#[inline(always)]
const fn hot_page_state_for_tier0(samples: u16, sampled_gen: u32, warm_thr: u64, hot_thr: u64) -> u8 {
    use natemu_abi::execution::cache::store::{
        HOT_PAGE_STATE_COLD, HOT_PAGE_STATE_TURNOVER_PENDING, HOT_PAGE_STATE_WARM,
    };
    let s = samples as u64;
    if s >= warm_thr {
        if hot_thr > 0 && s >= hot_thr && hot_page_can_retire_gen(sampled_gen) {
            HOT_PAGE_STATE_TURNOVER_PENDING
        } else {
            HOT_PAGE_STATE_WARM
        }
    } else {
        HOT_PAGE_STATE_COLD
    }
}

#[inline(always)]
const fn hot_page_state_for_fexc(cur_state: u8, samples: u16, sampled_gen: u32, region_thr: u64) -> u8 {
    use natemu_abi::execution::cache::store::HOT_PAGE_STATE_TURNOVER_PENDING;
    let s = samples as u64;
    if region_thr > 0 && s >= region_thr && hot_page_can_retire_gen(sampled_gen) {
        HOT_PAGE_STATE_TURNOVER_PENDING
    } else {
        // Stay in `Cold` (do NOT needlessly transition `Cold -> Warm`) or stay in `Warm` if already warm.
        cur_state
    }
}

/// Coalesces `(epoch, frame, expected_gen)` into this vCPU's bounded pending-turnover buffer.
#[allow(dead_code)]
pub fn hot_page_enqueue_pending(queue: &mut HotPageQueue, epoch: u64, frame: u64, expected_gen: u32) {
    let frame = frame & !0xfff;
    let mut n = (queue.count as usize).min(queue.entries.len());
    // Drop stale-epoch entries if the store epoch advanced.
    let mut write = 0;
    for read in 0..n {
        let e = queue.entries[read];
        if e.valid != 0 && e.store_epoch == epoch {
            queue.entries[write] = e;
            write += 1;
        }
    }
    n = write;
    queue.count = n as u64;
    for e in &mut queue.entries[..n] {
        if e.frame == frame {
            if expected_gen > e.expected_gen {
                e.expected_gen = expected_gen;
            }
            return;
        }
    }
    if n < queue.entries.len() {
        queue.entries[n] = HotPagePending { store_epoch: epoch, frame, expected_gen, valid: 1 };
        queue.count = (n + 1) as u64;
    }
}

/// Arms this vCPU's fallback stop slot for `(epoch, frame, expected_gen)`.
/// Returns `true` when freshly armed (for `fallback_stops` accounting), `false` if already armed for the same entry.
#[allow(dead_code)]
pub fn hot_page_arm_fallback(queue: &mut HotPageQueue, epoch: u64, frame: u64, expected_gen: u32) -> bool {
    let frame = frame & !0xfff;
    let fb = queue.fallback;
    if fb.valid != 0 && fb.store_epoch == epoch && fb.frame == frame && fb.expected_gen == expected_gen {
        return false;
    }
    queue.fallback = HotPagePending { store_epoch: epoch, frame, expected_gen, valid: 1 };
    true
}

/// RAII guard for one disjoint 8-way set allocation lock bit in `PromotionStore::hot_page_set_locks`.
struct HotPageSetLockGuard<'a> {
    word: &'a AtomicU64,
    bit: u64,
}
impl<'a> HotPageSetLockGuard<'a> {
    #[inline(always)]
    fn try_lock(set_locks: &'a [AtomicU64], set_idx: usize) -> Option<Self> {
        let word = set_locks.get(set_idx / 64)?;
        let bit = 1u64 << (set_idx % 64);
        if word.fetch_or(bit, Ordering::Acquire) & bit == 0 {
            Some(Self { word, bit })
        } else {
            None
        }
    }
}
impl Drop for HotPageSetLockGuard<'_> {
    #[inline(always)]
    fn drop(&mut self) {
        self.word.fetch_and(!self.bit, Ordering::Release);
    }
}

/// Lock-free seqlock reader checking whether `(store_epoch, gpa, current_gen)` prefers `fexc`.
/// Active iff `entry.epoch == store_epoch` and (`current_gen == entry.expected_gen` in
/// `{Warm, TurnoverPending, Claimed, Promoted, Region}` or `current_gen + 1 == entry.expected_gen` in
/// `{Claimed, Promoted, Region}`). Readers never write to the table.
#[allow(dead_code)]
pub fn hot_page_prefers_fexc_in(
    entries: &[[AtomicU64; 4]],
    gpa: u64,
    current_gen: u32,
    store_epoch: u64,
) -> bool {
    use natemu_abi::execution::cache::store;
    if store_epoch == 0 || gpa == u64::MAX || current_gen == GEN_ROLLED || entries.len() != store::HOT_PAGES {
        return false;
    }
    let frame = gpa & !0xfff;
    let base = store::hot_page_slot(frame);
    for step in 0..store::HOT_PAGE_WAYS {
        let slot = &entries[base + step];
        for _retry in 0..8 {
            let s1 = slot[0].load(Ordering::Acquire);
            if s1 & 1 != 0 {
                core::hint::spin_loop();
                continue;
            }
            let ep = slot[1].load(Ordering::Acquire);
            let fr = slot[2].load(Ordering::Acquire);
            let meta = slot[3].load(Ordering::Acquire);
            core::sync::atomic::fence(Ordering::Acquire);
            let s2 = slot[0].load(Ordering::Acquire);
            if s1 != s2 || meta == store::HOT_PAGE_LOCKED {
                core::hint::spin_loop();
                continue;
            }
            if ep != store_epoch || fr != frame {
                break;
            }
            let expected_ver = ((s1 >> 1) & store::HOT_PAGE_VER_MASK) as u16;
            if store::hot_page_ver(meta) != expected_ver {
                core::hint::spin_loop();
                continue;
            }
            let expected_gen = store::hot_page_gen(meta);
            let state = store::hot_page_state(meta);
            let active = (current_gen == expected_gen
                && matches!(
                    state,
                    store::HOT_PAGE_STATE_WARM
                        | store::HOT_PAGE_STATE_TURNOVER_PENDING
                        | store::HOT_PAGE_STATE_CLAIMED
                        | store::HOT_PAGE_STATE_PROMOTED
                        | store::HOT_PAGE_STATE_REGION
                ))
                || (current_gen.checked_add(1) == Some(expected_gen)
                    && matches!(
                        state,
                        store::HOT_PAGE_STATE_CLAIMED
                            | store::HOT_PAGE_STATE_PROMOTED
                            | store::HOT_PAGE_STATE_REGION
                    ));
            return active;
        }
    }
    false
}

/// Lock-free seqlock reader checking whether `(store_epoch, gpa, current_gen)` prefers Stage 2 Variant C regions.
/// Active iff `multiblock == MULTIBLOCK_VARIANT_C`, `entry.epoch == store_epoch`, `state` is in `{Claimed, Region}`,
/// and `current_gen == expected_gen || current_gen + 1 == expected_gen` (covering the publish-to-bump window).
#[allow(dead_code)]
pub fn hot_page_prefers_region_in(
    entries: &[[AtomicU64; 4]],
    multiblock: u64,
    gpa: u64,
    current_gen: u32,
    store_epoch: u64,
) -> bool {
    use natemu_abi::execution::cache::store;
    if multiblock != store::MULTIBLOCK_VARIANT_C
        || store_epoch == 0
        || gpa == u64::MAX
        || current_gen == GEN_ROLLED
        || entries.len() != store::HOT_PAGES
    {
        return false;
    }
    let frame = gpa & !0xfff;
    let base = store::hot_page_slot(frame);
    for step in 0..store::HOT_PAGE_WAYS {
        let slot = &entries[base + step];
        for _retry in 0..8 {
            let s1 = slot[0].load(Ordering::Acquire);
            if s1 & 1 != 0 {
                core::hint::spin_loop();
                continue;
            }
            let ep = slot[1].load(Ordering::Acquire);
            let fr = slot[2].load(Ordering::Acquire);
            let meta = slot[3].load(Ordering::Acquire);
            core::sync::atomic::fence(Ordering::Acquire);
            let s2 = slot[0].load(Ordering::Acquire);
            if s1 != s2 || meta == store::HOT_PAGE_LOCKED {
                core::hint::spin_loop();
                continue;
            }
            if ep != store_epoch || fr != frame {
                break;
            }
            let expected_ver = ((s1 >> 1) & store::HOT_PAGE_VER_MASK) as u16;
            if store::hot_page_ver(meta) != expected_ver {
                core::hint::spin_loop();
                continue;
            }
            let expected_gen = store::hot_page_gen(meta);
            let state = store::hot_page_state(meta);
            let active = matches!(
                state,
                store::HOT_PAGE_STATE_CLAIMED | store::HOT_PAGE_STATE_REGION
            ) && (current_gen == expected_gen
                || current_gen.checked_add(1) == Some(expected_gen));
            return active;
        }
    }
    false
}

/// Records one `TIER0` (`is_tier0 == true`) or non-`REGION` `fexc` (`is_tier0 == false`, Stage 2 Variant C) sample
/// for `(epoch, frame, sampled_gen)` in `PromotionStore::hot_pages`.
/// Pass 1 (in-place update) is 100% lock-free; Pass 2 (new frame allocation/eviction) serializes per
/// disjoint 8-way set via `set_locks` try-lock (re-scanning the set under the lock so duplicate
/// `(epoch, frame)` slots are never inserted). Publishes `Warm` immediately for `TIER0` (no stop),
/// keeps `Cold` on `fexc` samples below `K_region`, enqueues `TurnoverPending` into `queue` for deferred
/// servicing at `find_from`, and returns `true` (arming `queue.fallback`) only when `samples` reaches the
/// bounded fallback stop threshold (`K_hot + F` for `TIER0`, `K_region + F` for `fexc`).
#[allow(dead_code, clippy::too_many_arguments)]
pub fn record_hot_page_sample_in(
    entries: &[[AtomicU64; 4]],
    set_locks: &[AtomicU64],
    frame: u64,
    sampled_gen: u32,
    is_tier0: bool,
    epoch: u64,
    warm_threshold: u64,
    hot_threshold: u64,
    region_threshold: u64,
    fallback_samples: u64,
    queue: &mut HotPageQueue,
    stats: &mut PromotionStats,
    get_store_epoch: &impl Fn() -> u64,
    current_page_gen: &impl Fn(u64) -> Option<u32>,
) -> bool {
    use natemu_abi::execution::cache::store;
    if epoch == 0
        || frame == u64::MAX
        || sampled_gen == GEN_ROLLED
        || entries.len() != store::HOT_PAGES
        || set_locks.len() != store::HOT_PAGE_SET_LOCK_WORDS
        || get_store_epoch() != epoch
    {
        return false;
    }
    let frame = frame & !0xfff;
    let warm_thr = warm_threshold.max(1);
    let hot_thr = if hot_threshold == 0 { 0 } else { hot_threshold.max(warm_thr) };
    let region_thr = region_threshold;
    let fallback_thr = if is_tier0 { hot_thr } else { region_thr };
    let set_idx = store::hot_page_set(frame);
    let base = set_idx * store::HOT_PAGE_WAYS;

    for _attempt in 0..4 {
        // Pass 1 (100% lock-free): find an existing `(epoch, frame)` slot across the 8 ways and update it in-place.
        for step in 0..store::HOT_PAGE_WAYS {
            if get_store_epoch() != epoch {
                return false;
            }
            let slot = &entries[base + step];
            let s1 = slot[0].load(Ordering::Acquire);
            if s1 & 1 != 0 {
                continue;
            }
            let ep = slot[1].load(Ordering::Acquire);
            let fr = slot[2].load(Ordering::Acquire);
            let mut cur = slot[3].load(Ordering::Acquire);
            core::sync::atomic::fence(Ordering::Acquire);
            let s2 = slot[0].load(Ordering::Acquire);
            if s1 != s2 || cur == store::HOT_PAGE_LOCKED {
                continue;
            }
            if ep != epoch || fr != frame {
                continue;
            }
            let expected_ver = ((s1 >> 1) & store::HOT_PAGE_VER_MASK) as u16;
            loop {
                if get_store_epoch() != epoch {
                    return false;
                }
                if cur == store::HOT_PAGE_LOCKED || store::hot_page_ver(cur) != expected_ver {
                    break;
                }
                let expected_gen = store::hot_page_gen(cur);
                let cur_state = store::hot_page_state(cur);
                let cur_samples = store::hot_page_samples(cur);

                // Never overwrite `<` (e.g. publish-to-bump window `sampled_gen + 1 == expected_gen`)
                // or an already `Claimed`/`Promoted`/`Region` generation.
                if sampled_gen < expected_gen {
                    return false;
                }
                let (next_gen, next_samples, next_state, became_warm) = if sampled_gen == expected_gen {
                    if matches!(
                        cur_state,
                        store::HOT_PAGE_STATE_CLAIMED
                            | store::HOT_PAGE_STATE_PROMOTED
                            | store::HOT_PAGE_STATE_REGION
                    ) {
                        return false;
                    }
                    let ns = cur_samples.saturating_add(1);
                    let mut st = if is_tier0 {
                        hot_page_state_for_tier0(ns, sampled_gen, warm_thr, hot_thr)
                    } else {
                        hot_page_state_for_fexc(cur_state, ns, sampled_gen, region_thr)
                    };
                    if cur_state == store::HOT_PAGE_STATE_TURNOVER_PENDING {
                        st = store::HOT_PAGE_STATE_TURNOVER_PENDING;
                    }
                    let warm_now = is_tier0
                        && cur_state == store::HOT_PAGE_STATE_COLD
                        && st != store::HOT_PAGE_STATE_COLD;
                    (sampled_gen, ns, st, warm_now)
                } else {
                    // Genuine external write moved `PAGE_GENS` past `expected_gen`: reset in-place.
                    let st = if is_tier0 {
                        hot_page_state_for_tier0(1, sampled_gen, warm_thr, hot_thr)
                    } else {
                        hot_page_state_for_fexc(store::HOT_PAGE_STATE_COLD, 1, sampled_gen, region_thr)
                    };
                    let warm_now = is_tier0 && st != store::HOT_PAGE_STATE_COLD;
                    (sampled_gen, 1, st, warm_now)
                };

                let next = store::hot_page_pack(next_gen, next_state, next_samples, expected_ver);
                match slot[3].compare_exchange(cur, next, Ordering::SeqCst, Ordering::Acquire) {
                    Ok(_) => {
                        if became_warm {
                            stats.warm_pages += 1;
                        }
                        if next_state == store::HOT_PAGE_STATE_TURNOVER_PENDING {
                            hot_page_enqueue_pending(queue, epoch, frame, next_gen);
                            if fallback_thr > 0
                                && u64::from(next_samples) >= fallback_thr.saturating_add(fallback_samples)
                            {
                                if hot_page_arm_fallback(queue, epoch, frame, next_gen) {
                                    stats.fallback_stops += 1;
                                }
                                return true;
                            }
                        }
                        return false;
                    }
                    Err(now) => cur = now,
                }
            }
        }

        // Pass 2: acquire the disjoint 8-way set's try-lock bit before allocating/evicting.
        // If another writer currently holds the set lock, retry Pass 1 after a brief pause (never spin-deadlock).
        let Some(_set_guard) = HotPageSetLockGuard::try_lock(set_locks, set_idx) else {
            core::hint::spin_loop();
            continue;
        };

        // Re-scan all 8 ways under the set lock:
        // - If `(epoch, frame)` was just inserted by the previous lock holder, drop the lock and retry Pass 1.
        // - Otherwise select a victim: 1) empty/stale-epoch, 2) externally expired, 3) cold (`samples <= 1`).
        let mut found_existing = false;
        let mut pref1: Option<(usize, u64, u64)> = None;
        let mut pref2: Option<(usize, u64, u64)> = None;
        let mut pref3: Option<(usize, u64, u64)> = None;
        for step in 0..store::HOT_PAGE_WAYS {
            if get_store_epoch() != epoch {
                return false;
            }
            let idx = base + step;
            let slot = &entries[idx];
            // Under the set lock no other allocator/evictor can mutate `seq`/`epoch`/`frame` in this set.
            let s1 = slot[0].load(Ordering::Acquire);
            let ep = slot[1].load(Ordering::Acquire);
            let fr = slot[2].load(Ordering::Acquire);
            let cur = slot[3].load(Ordering::Acquire);
            if ep == epoch && fr == frame {
                found_existing = true;
                break;
            }
            if ep == 0 || ep != epoch {
                if pref1.is_none() {
                    pref1 = Some((idx, s1, cur));
                }
                continue;
            }
            let expected_gen = store::hot_page_gen(cur);
            let st = store::hot_page_state(cur);
            let samples = store::hot_page_samples(cur);
            if pref2.is_none() && current_page_gen(fr).is_some_and(|g| g > expected_gen) {
                pref2 = Some((idx, s1, cur));
            } else if pref3.is_none() && st == store::HOT_PAGE_STATE_COLD && samples <= 1 {
                pref3 = Some((idx, s1, cur));
            }
        }

        if found_existing {
            drop(_set_guard);
            continue;
        }

        let Some((idx, s1, cur)) = pref1.or(pref2).or(pref3) else {
            return false;
        };
        let slot = &entries[idx];
        // Lock `slot[3]` against concurrent lock-free Pass 1 / service_hot_page_entry_in CASes on the victim.
        if slot[3]
            .compare_exchange(cur, store::HOT_PAGE_LOCKED, Ordering::SeqCst, Ordering::Acquire)
            .is_err()
        {
            drop(_set_guard);
            core::hint::spin_loop();
            continue;
        }
        let odd = s1.wrapping_add(1);
        let even = s1.wrapping_add(2);
        slot[0].store(odd, Ordering::Release);
        core::sync::atomic::fence(Ordering::SeqCst);
        if get_store_epoch() != epoch {
            slot[1].store(0, Ordering::Release);
            slot[2].store(0, Ordering::Release);
            slot[3].store(0, Ordering::Release);
            slot[0].store(even, Ordering::Release);
            return false;
        }
        let initial_state = if is_tier0 {
            hot_page_state_for_tier0(1, sampled_gen, warm_thr, hot_thr)
        } else {
            hot_page_state_for_fexc(store::HOT_PAGE_STATE_COLD, 1, sampled_gen, region_thr)
        };
        let new_ver = ((even >> 1) & store::HOT_PAGE_VER_MASK) as u16;
        let new_meta = store::hot_page_pack(sampled_gen, initial_state, 1, new_ver);
        slot[1].store(epoch, Ordering::Release);
        slot[2].store(frame, Ordering::Release);
        // Publish `meta` strictly BEFORE `even` seq so readers never observe `(s1 == s2 == even, meta == HOT_PAGE_LOCKED)`.
        slot[3].store(new_meta, Ordering::Release);
        slot[0].store(even, Ordering::Release);
        drop(_set_guard);

        if is_tier0 && initial_state != store::HOT_PAGE_STATE_COLD {
            stats.warm_pages += 1;
        }
        if initial_state == store::HOT_PAGE_STATE_TURNOVER_PENDING {
            hot_page_enqueue_pending(queue, epoch, frame, sampled_gen);
            if fallback_thr > 0 && 1 >= fallback_thr.saturating_add(fallback_samples) {
                if hot_page_arm_fallback(queue, epoch, frame, sampled_gen) {
                    stats.fallback_stops += 1;
                }
                return true;
            }
        }
        return false;
    }
    false
}

/// Services one hot-page turnover `(epoch, frame, expected_gen)` using publish-before-bump single-winner
/// CAS with rollback to `Cold` if `retire(frame, expected_gen)` returns `false`.
/// Commits `HOT_PAGE_STATE_REGION` directly when `multiblock == MULTIBLOCK_VARIANT_C` (zero double-turnover!),
/// else `HOT_PAGE_STATE_PROMOTED`.
#[allow(dead_code, clippy::too_many_arguments)]
pub fn service_hot_page_entry_in(
    entries: &[[AtomicU64; 4]],
    multiblock: u64,
    epoch: u64,
    frame: u64,
    expected_gen: u32,
    stats: &mut PromotionStats,
    get_store_epoch: &impl Fn() -> u64,
    retire: impl FnOnce(u64, u32) -> bool,
) -> bool {
    use natemu_abi::execution::cache::store;
    let Some(next_gen) = expected_gen.checked_add(1) else {
        return false;
    };
    if epoch == 0
        || frame == u64::MAX
        || entries.len() != store::HOT_PAGES
        || get_store_epoch() != epoch
    {
        return false;
    }
    let frame = frame & !0xfff;
    let base = store::hot_page_slot(frame);
    let committed_state = if multiblock == store::MULTIBLOCK_VARIANT_C {
        store::HOT_PAGE_STATE_REGION
    } else {
        store::HOT_PAGE_STATE_PROMOTED
    };

    for step in 0..store::HOT_PAGE_WAYS {
        let slot = &entries[base + step];
        for _retry in 0..8 {
            if get_store_epoch() != epoch {
                return false;
            }
            let s1 = slot[0].load(Ordering::Acquire);
            if s1 & 1 != 0 {
                core::hint::spin_loop();
                continue;
            }
            let ep = slot[1].load(Ordering::Acquire);
            let fr = slot[2].load(Ordering::Acquire);
            let mut cur = slot[3].load(Ordering::Acquire);
            core::sync::atomic::fence(Ordering::Acquire);
            let s2 = slot[0].load(Ordering::Acquire);
            if s1 != s2 || cur == store::HOT_PAGE_LOCKED {
                core::hint::spin_loop();
                continue;
            }
            if ep != epoch || fr != frame {
                break;
            }
            let expected_ver = ((s1 >> 1) & store::HOT_PAGE_VER_MASK) as u16;
            loop {
                if get_store_epoch() != epoch {
                    return false;
                }
                if cur == store::HOT_PAGE_LOCKED || store::hot_page_ver(cur) != expected_ver {
                    break;
                }
                let cur_gen = store::hot_page_gen(cur);
                let cur_state = store::hot_page_state(cur);
                if cur_gen != expected_gen
                    || !matches!(
                        cur_state,
                        store::HOT_PAGE_STATE_WARM | store::HOT_PAGE_STATE_TURNOVER_PENDING
                    )
                {
                    return false;
                }
                let samples = store::hot_page_samples(cur);
                let claimed =
                    store::hot_page_pack(next_gen, store::HOT_PAGE_STATE_CLAIMED, samples, expected_ver);
                match slot[3].compare_exchange(cur, claimed, Ordering::SeqCst, Ordering::Acquire) {
                    Ok(_) => {
                        stats.turnover_attempts += 1;
                        if retire(frame, expected_gen) {
                            let committed = store::hot_page_pack(
                                next_gen,
                                committed_state,
                                samples,
                                expected_ver,
                            );
                            let _ = slot[3].compare_exchange(
                                claimed,
                                committed,
                                Ordering::SeqCst,
                                Ordering::Acquire,
                            );
                            stats.turnover_committed += 1;
                            return true;
                        } else {
                            // Roll back to `Cold` so `prefer_fexc`/`prefer_region` never leak across SMC/OS page reuse.
                            let cold = store::hot_page_pack(
                                0,
                                store::HOT_PAGE_STATE_COLD,
                                0,
                                expected_ver,
                            );
                            let _ = slot[3].compare_exchange(
                                claimed,
                                cold,
                                Ordering::SeqCst,
                                Ordering::Acquire,
                            );
                            stats.turnover_aborted += 1;
                            return false;
                        }
                    }
                    Err(now) => cur = now,
                }
            }
        }
    }
    false
}

/// Drains this vCPU's fallback slot and coalesced pending-turnover buffer at `find_from`.
/// Discards entries whose `store_epoch != epoch` or `current_page_gen(frame) != Some(expected_gen)`.
#[allow(dead_code, clippy::too_many_arguments)]
pub fn service_hot_page_queue_in(
    entries: &[[AtomicU64; 4]],
    multiblock: u64,
    queue: &mut HotPageQueue,
    epoch: u64,
    stats: &mut PromotionStats,
    get_store_epoch: &impl Fn() -> u64,
    current_page_gen: &impl Fn(u64) -> Option<u32>,
    mut retire: impl FnMut(u64, u32) -> bool,
) -> bool {
    let fb = queue.fallback;
    let count = (queue.count as usize).min(queue.entries.len());
    if fb.valid == 0 && count == 0 {
        return false;
    }
    let mut local = [HotPagePending::default(); natemu_abi::execution::cache::HOT_PAGE_QUEUE_CAP];
    local[..count].copy_from_slice(&queue.entries[..count]);
    queue.fallback = HotPagePending::default();
    queue.count = 0;

    let mut retired_any = false;
    let mut fb_frame = u64::MAX;
    if fb.valid != 0 && fb.store_epoch == epoch {
        fb_frame = fb.frame & !0xfff;
        if current_page_gen(fb_frame) == Some(fb.expected_gen)
            && service_hot_page_entry_in(
                entries,
                multiblock,
                epoch,
                fb_frame,
                fb.expected_gen,
                stats,
                get_store_epoch,
                &mut retire,
            )
        {
            retired_any = true;
        }
    }
    for e in &local[..count] {
        if e.valid == 0 || e.store_epoch != epoch {
            continue;
        }
        let f = e.frame & !0xfff;
        if f == fb_frame {
            continue;
        }
        if current_page_gen(f) == Some(e.expected_gen)
            && service_hot_page_entry_in(
                entries,
                multiblock,
                epoch,
                f,
                e.expected_gen,
                stats,
                get_store_epoch,
                &mut retire,
            )
        {
            retired_any = true;
        }
    }
    retired_any
}

#[allow(clippy::too_many_arguments)]
pub fn try_commit_promotion_in(
    owner_id: u32,
    owner: &Block,
    cand: &Block,
    owner_gens_live: bool,
    cand_gens_live: bool,
    owner_pages_marked: bool,
    cand_pages_marked: bool,
    gen_wrapped: u64,
    current_epoch: u64,
    placed_epoch: u64,
    token: u64,
    branch_word: u32,
    detached_bytes: u64,
    owner_slot_word: u32,
    claims: &[AtomicU64],
    direct_links: &AtomicU64,
    armed_now: impl FnOnce() -> u64,
    limit_held_now: impl FnOnce() -> bool,
    stats: &mut PromotionStats,
    behind: impl FnOnce(u64) -> u64,
    nudge_behind: impl FnOnce(u64) -> bool,
    patch_slot: impl FnOnce(u64, u32, u32) -> bool,
    clear_nomination: impl FnOnce(u32, u64, bool),
) -> PromoCommit {
    use natemu_abi::execution::NOP;
    if current_epoch != placed_epoch {
        return PromoCommit::Flushed;
    }
    let owner_live = owner.flags & DEAD == 0
        && state_acquire(owner) & (BLOCK_READY | BLOCK_DEAD) == BLOCK_READY
        && owner_gens_live
        && owner_pages_marked;
    let cand_live = cand.flags & DEAD == 0
        && state_acquire(cand) & (BLOCK_READY | BLOCK_DEAD) == BLOCK_READY
        && cand_gens_live
        && cand_pages_marked
        && cand.stamp != 0;
    let cand_entry = u64::from(cand.code) + u64::from(ENTRY_OFFSET);
    if !owner_live
        || !cand_live
        || gen_wrapped != 0
        || !promotion_claim_matches_in(claims, owner_id, token, current_epoch, placed_epoch)
        || !detached_target_matches(owner, cand, cand_entry, 0, true)
    {
        stats.revalidation_failed += 1;
        stats.abandoned_bytes += detached_bytes;
        release_promotion_in(claims, token, current_epoch, placed_epoch);
        clear_nomination(owner_id, placed_epoch, false);
        return PromoCommit::Abandon;
    }
    let owner_slot_at = u64::from(owner.code) + u64::from(ENTRY_OFFSET);
    if owner_slot_word != NOP {
        stats.races += 1;
        stats.abandoned_bytes += detached_bytes;
        release_promotion_in(claims, token, current_epoch, placed_epoch);
        clear_nomination(owner_id, placed_epoch, false);
        return PromoCommit::Race;
    }
    if branch_in_reach(owner_slot_at, cand_entry) != Some(branch_word) {
        stats.branch_out_of_reach += 1;
        stats.abandoned_bytes += detached_bytes;
        release_promotion_in(claims, token, current_epoch, placed_epoch);
        clear_nomination(owner_id, placed_epoch, false);
        return PromoCommit::Abandon;
    }
    direct_links.fetch_add(1, Ordering::SeqCst);
    if armed_now() != 0 || limit_held_now() {
        stats.revalidation_failed += 1;
        stats.abandoned_bytes += detached_bytes;
        release_promotion_in(claims, token, current_epoch, placed_epoch);
        clear_nomination(owner_id, placed_epoch, false);
        return PromoCommit::Abandon;
    }
    let waits = behind(cand.stamp);
    if waits != 0 {
        if nudge_behind(waits) {
            stats.revalidation_failed += 1;
            stats.abandoned_bytes += detached_bytes;
            release_promotion_in(claims, token, current_epoch, placed_epoch);
            clear_nomination(owner_id, placed_epoch, false);
            return PromoCommit::Abandon;
        }
        return PromoCommit::Deferred;
    }
    if patch_slot(owner_slot_at, NOP, branch_word) {
        stats.installed += 1;
        release_promotion_in(claims, token, current_epoch, placed_epoch);
        clear_nomination(owner_id, placed_epoch, true);
        PromoCommit::Installed
    } else {
        stats.races += 1;
        stats.abandoned_bytes += detached_bytes;
        release_promotion_in(claims, token, current_epoch, placed_epoch);
        clear_nomination(owner_id, placed_epoch, false);
        PromoCommit::Race
    }
}

#[allow(clippy::too_many_arguments)]
pub fn install_or_defer_promotion_in(
    deferred: &mut natemu_abi::execution::cache::PromotionDeferred,
    stats: &mut PromotionStats,
    claims: &[AtomicU64],
    current_epoch: u64,
    now: u64,
    owner_id: u32,
    detached_id: u32,
    placed_epoch: u64,
    token: u64,
    branch_word: u32,
    detached_bytes: u64,
    clear_nomination: &mut impl FnMut(u32, u64, bool),
    try_commit: impl FnOnce(&mut PromotionStats) -> PromoCommit,
) -> PromoCommit {
    use natemu_abi::execution::cache::PromotionDeferred;
    stats.attempts += 1;
    let res = try_commit(stats);
    if res == PromoCommit::Deferred {
        if deferred.active != 0 && deferred.store_epoch == current_epoch {
            stats.abandoned_bytes += deferred.detached_bytes;
            let (old_owner, old_epoch, old_token) =
                (deferred.owner_id, deferred.store_epoch, deferred.token);
            release_promotion_in(claims, old_token, current_epoch, old_epoch);
            clear_nomination(old_owner, old_epoch, false);
        }
        *deferred = PromotionDeferred {
            active: 1,
            store_epoch: placed_epoch,
            token,
            tries: 0,
            queued_at: now,
            detached_bytes,
            owner_id,
            detached_id,
            branch_word,
            _pad: 0,
        };
        stats.deferred_queued += 1;
    }
    res
}

#[allow(clippy::too_many_arguments)]
pub fn drain_deferred_promotions_in(
    deferred: &mut natemu_abi::execution::cache::PromotionDeferred,
    stats: &mut PromotionStats,
    claims: &[AtomicU64],
    current_epoch: u64,
    now: u64,
    clear_nomination: &mut impl FnMut(u32, u64, bool),
    try_commit: impl FnOnce(&natemu_abi::execution::cache::PromotionDeferred, &mut PromotionStats) -> PromoCommit,
) {
    use natemu_abi::execution::cache::{LINK_QUEUE_TRIES, PromotionDeferred, SYNCED_STUCK_TICKS};
    let d = *deferred;
    if d.active == 0 {
        return;
    }
    deferred.active = 0;
    if d.store_epoch != current_epoch {
        return;
    }
    if d.tries >= LINK_QUEUE_TRIES || now.wrapping_sub(d.queued_at) >= SYNCED_STUCK_TICKS {
        stats.deferred_expired += 1;
        stats.abandoned_bytes += d.detached_bytes;
        release_promotion_in(claims, d.token, current_epoch, d.store_epoch);
        clear_nomination(d.owner_id, d.store_epoch, false);
        return;
    }
    if let PromoCommit::Deferred = try_commit(&d, stats) {
        let next_tries = d.tries + 1;
        if next_tries < LINK_QUEUE_TRIES && now.wrapping_sub(d.queued_at) < SYNCED_STUCK_TICKS {
            *deferred = PromotionDeferred { active: 1, tries: next_tries, ..d };
        } else {
            stats.deferred_expired += 1;
            stats.abandoned_bytes += d.detached_bytes;
            release_promotion_in(claims, d.token, current_epoch, d.store_epoch);
            clear_nomination(d.owner_id, d.store_epoch, false);
        }
    }
}
