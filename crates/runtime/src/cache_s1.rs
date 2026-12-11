//! S1 unified table, record readiness, and generation-invalidation protocol (D1, D2, R7).
//!
//! Pure `core` + `natemu_abi` logic shared directly between `natemu-runtime`'s `cache` module and the `tests/unit`
//! test suite so host unit tests exercise the exact production predicates and publish protocol.

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use natemu_abi::{
    execution::cache::{
        BLOCK_DEAD, BLOCK_NO_PROMOTE, BLOCK_PROMOTING, BLOCK_READY, BLOCK_SUPERSEDED,
        BLOCK_SYNC_PROMOTE, BLOCK_UNREADY, BLOCK_UNSHAREABLE, BLOCK_UNUSED_FLAGS, Block, DEAD,
        GUARDED, INSTANCE, INTERPRETED, PIC, RELOCATABLE, STEP, SYSTEM, TAIL_FLAG, TIER0,
        TIER0_PROLOGUE, TRANSLATION, WALK_GLOBAL, shares, store::GEN_ROLLED,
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
        target_absolute: target.flags & (INSTANCE | TRANSLATION | PIC | SYSTEM | STEP) == 0
            && target.code_size != 0
            && target.rip == to,
        local: local_pairs(target.rip, target.source_gpa, source.rip, source.source_gpa),
        pic_local: code.flags & (PIC | TRANSLATION) != 0
            && code.code_size != 0
            && same_frames
            && to >> 12 == here >> 12,
        target_guarded: code.flags & (GUARDED | PIC) == GUARDED,
        target_pic_guarded: code.flags & (GUARDED | PIC | TAIL_FLAG) == GUARDED | PIC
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
/// U3: whether a block of `bytes` guest bytes at `rip` overlaps one of `limits` (ranges `[start, stop)`; `start >=
/// stop`: none): some vCPU's stop RIP or host fence, its first byte included (a direct link skips the lookup that
/// would stop a vCPU at a limit on the block's first instruction).
pub fn limited(limits: impl Iterator<Item = [u64; 2]>, rip: u64, bytes: u32) -> bool {
    let end = rip.wrapping_add(if bytes == 0 { 1 } else { bytes as u64 });
    let mut limits = limits;
    limits.any(|[start, stop]| start < stop && start < end && rip < stop)
}
/// U3: `b` from code-area offset `at` to `to`, if in reach (±128 MiB).
pub const fn branch_in_reach(at: u64, to: u64) -> Option<u32> {
    let d = to.wrapping_sub(at) as i64;
    if d % 4 == 0 && d >= -(1 << 27) && d < (1 << 27) { Some(0x1400_0000 | (d >> 2) as u32 & 0x03ff_ffff) } else { None }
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

/// Marks a Tier-0 `b_ptr` superseded in L2 (`BLOCK_SUPERSEDED`) with `Release` ordering.
#[allow(dead_code)]
#[inline(always)]
pub unsafe fn mark_superseded(b_ptr: *mut Block) {
    // SAFETY: caller ensures `b_ptr` points to a valid aligned `Block`.
    unsafe {
        AtomicU32::from_ptr(&raw mut (*b_ptr).state).fetch_or(BLOCK_SUPERSEDED, Ordering::Release)
    };
}

/// Latches `BLOCK_NO_PROMOTE` on a Tier-0 `b_ptr` (`Release`) so refused promotions are not re-asked.
#[allow(dead_code)]
#[inline(always)]
pub unsafe fn mark_no_promote(b_ptr: *mut Block) {
    // SAFETY: caller ensures `b_ptr` points to a valid aligned `Block`.
    unsafe {
        AtomicU32::from_ptr(&raw mut (*b_ptr).state).fetch_or(BLOCK_NO_PROMOTE, Ordering::Release)
    };
}

/// Atomically claims `BLOCK_PROMOTING` (`SeqCst`); returns `true` iff this caller transitioned `0 -> 1`.
#[allow(dead_code)]
#[inline(always)]
pub unsafe fn claim_promoting(b_ptr: *mut Block) -> bool {
    // SAFETY: caller ensures `b_ptr` points to a valid aligned `Block`.
    unsafe { AtomicU32::from_ptr(&raw mut (*b_ptr).state) }
        .fetch_or(BLOCK_PROMOTING, Ordering::SeqCst)
        & BLOCK_PROMOTING
        == 0
}

/// Clears `BLOCK_PROMOTING` (`Release`) so a Tier-0 block whose promotion dropped transiently may retry.
#[allow(dead_code)]
#[inline(always)]
pub unsafe fn clear_promoting(b_ptr: *mut Block) {
    // SAFETY: caller ensures `b_ptr` points to a valid aligned `Block`.
    unsafe {
        AtomicU32::from_ptr(&raw mut (*b_ptr).state).fetch_and(!BLOCK_PROMOTING, Ordering::Release)
    };
}

/// Marks `BLOCK_SYNC_PROMOTE` (`Release`) so the next `svc::PROMOTE` translates synchronously instead of trapping in Tier-0.
#[allow(dead_code)]
#[inline(always)]
pub unsafe fn mark_sync_promote(b_ptr: *mut Block) {
    // SAFETY: caller ensures `b_ptr` points to a valid aligned `Block`.
    unsafe {
        AtomicU32::from_ptr(&raw mut (*b_ptr).state).fetch_or(BLOCK_SYNC_PROMOTE, Ordering::Release)
    };
}

/// Clears `BLOCK_SYNC_PROMOTE` (`Release`) on a Tier-0 `b_ptr`.
#[allow(dead_code)]
#[inline(always)]
pub unsafe fn clear_sync_promote(b_ptr: *mut Block) {
    // SAFETY: caller ensures `b_ptr` points to a valid aligned `Block`.
    unsafe {
        AtomicU32::from_ptr(&raw mut (*b_ptr).state)
            .fetch_and(!BLOCK_SYNC_PROMOTE, Ordering::Release)
    };
}

/// Atomically consumes `BLOCK_SYNC_PROMOTE` (`SeqCst`); returns `true` iff this caller transitioned `1 -> 0`.
#[allow(dead_code)]
#[inline(always)]
pub unsafe fn take_sync_promote(b_ptr: *mut Block) -> bool {
    // SAFETY: caller ensures `b_ptr` points to a valid aligned `Block`.
    unsafe { AtomicU32::from_ptr(&raw mut (*b_ptr).state) }
        .fetch_and(!BLOCK_SYNC_PROMOTE, Ordering::SeqCst)
        & BLOCK_SYNC_PROMOTE
        != 0
}

/// Atomically records `encoded` into the first free (`0`) slot of `patch[0..4]`.
/// Returns `true` iff `encoded` was already present or newly inserted, `false` if all 4 slots are occupied.
#[allow(dead_code)]
#[inline(always)]
pub unsafe fn try_record_tier0_patch(patch: *mut [u32; 4], encoded: u32) -> bool {
    for i in 0..4 {
        // SAFETY: `patch` points to an aligned `[u32; 4]` inside a live `Block`.
        let atom = unsafe { AtomicU32::from_ptr(&raw mut (*patch)[i]) };
        let cur = atom.load(Ordering::Acquire);
        if cur == encoded {
            return true;
        }
        if cur == 0 {
            match atom.compare_exchange(0, encoded, Ordering::SeqCst, Ordering::Acquire) {
                Ok(_) => return true,
                Err(now) if now == encoded => return true,
                Err(_) => continue,
            }
        }
    }
    false
}

/// Returns `true` only when `code` is a `TIER0` block (`hot_size == 0`) whose 4 `patch[0..4]`
/// incoming-caller slots are all occupied (non-zero, `Acquire`). Never checks `BLOCK_PROMOTING`.
#[allow(dead_code)]
#[inline(always)]
pub fn tier0_patch_full(code: &Block) -> bool {
    if code.flags & TIER0 == 0 || code.hot_size != 0 {
        return false;
    }
    code.patch.iter().all(|slot| {
        // SAFETY: `slot` is an aligned `u32` inside `Block`.
        unsafe { AtomicU32::from_ptr((&raw const *slot).cast_mut()) }.load(Ordering::Acquire) != 0
    })
}

/// Controls linking to promotable Tier-0 targets:
/// - On 4-slot `patch[0..4]` overflow, Tier-1 callers defer (`Form::None`) instead of stranding in `Form::Checked`,
///   while Tier-0 callers or non-promotable targets fall back to `Form::Checked` when slotted.
/// - When `Form::Checked` already applies to a Tier-1 caller and `patch[0..4]` has room, keeps `Form::Checked` so
///   the exit reserves an `is_checked` backpatch slot and patches `b slot_at(k)` immediately; when full, defers.
#[allow(dead_code)]
#[inline(always)]
pub const fn adjust_tier0_link_form(
    form: Form,
    source_is_tier1: bool,
    tier0_patch_full: bool,
    promotable: bool,
    has_slot: bool,
    rep_exit: bool,
) -> Form {
    if matches!(form, Form::Local | Form::Guarded | Form::GuardedPic) && tier0_patch_full {
        if source_is_tier1 && promotable {
            Form::None
        } else if has_slot && !rep_exit {
            Form::Checked
        } else {
            Form::None
        }
    } else if matches!(form, Form::Checked) && source_is_tier1 && promotable && tier0_patch_full {
        Form::None
    } else {
        form
    }
}

/// Returns `true` when a Tier-1 caller linked `Form::Checked` to a still-promotable Tier-0 target,
/// so `linker()` should queue a `drain_links` upgrade and trigger Tier-0 promotion.
#[allow(dead_code)]
#[inline(always)]
pub const fn is_temp_checked_tier0(
    source_is_tier1: bool,
    form: Form,
    promotable: bool,
) -> bool {
    source_is_tier1 && promotable && matches!(form, Form::Checked)
}

/// Returns `Some(expected_old_word)` when the `svc #LINK` slot word `cur` may be patched/upgraded
/// (either fresh `SVC_LINK`, or an existing temporary `expected_checked` branch on a `drain_links`
/// upgrade to a non-Tier-0 direct target).
#[allow(dead_code)]
#[inline(always)]
pub const fn can_upgrade_checked_word(
    cur: u32,
    expected_checked: Option<u32>,
    upgrade_checked: bool,
    direct: bool,
    target_is_tier0: bool,
) -> Option<u32> {
    if cur == pic::SVC_LINK {
        Some(pic::SVC_LINK)
    } else if upgrade_checked && direct && !target_is_tier0 {
        match expected_checked {
            Some(b_chk) if cur == b_chk => Some(b_chk),
            _ => None,
        }
    } else {
        None
    }
}

/// Resolves Case-1c entry target word: returns `Some((b_far, true))` only when `all_converted`
/// confirmed zero direct callers remain branching to `tier0`, else falls back to `b_body` (`false`)
/// so unconverted direct callers never loop on `DISPATCH_MISS`.
#[allow(dead_code)]
#[inline(always)]
pub const fn choose_case1c_entry(
    b_far: Option<u32>,
    all_converted: bool,
    b_body: Option<u32>,
) -> Option<(u32, bool)> {
    if all_converted
        && let Some(far) = b_far
    {
        return Some((far, true));
    }
    match b_body {
        Some(b) => Some((b, false)),
        None => None,
    }
}

/// Returns `true` when `cand` is a live, non-superseded `!TIER0` executable block eligible to
/// replace superseded `TIER0` block `t` during `drain_links`.
#[allow(dead_code)]
#[inline(always)]
pub fn tier1_replacement_ok(t: &Block, cand: &Block, cand_dead: bool) -> bool {
    !cand_dead
        && state_acquire(cand) & (BLOCK_READY | BLOCK_DEAD | BLOCK_SUPERSEDED) == BLOCK_READY
        && cand.flags & (TIER0 | SYSTEM | STEP | TAIL_FLAG | INTERPRETED) == 0
        && cand.context == t.context
}

/// Substitutes a live `!TIER0` target ID when queued link target `t` is a superseded `TIER0` block,
/// preferring L1 (`l1`) over L2 (`l2`).
#[allow(dead_code)]
#[inline(always)]
pub fn resolve_superseded_tier0_target<'a>(
    t: &Block,
    l1: impl FnOnce() -> Option<(u32, &'a Block, bool)>,
    l2: impl FnOnce() -> Option<(u32, &'a Block, bool)>,
) -> Option<u32> {
    if t.flags & TIER0 == 0 || state_acquire(t) & BLOCK_SUPERSEDED == 0 {
        return None;
    }
    if let Some((id, b, dead)) = l1()
        && tier1_replacement_ok(t, b, dead)
    {
        return Some(id);
    }
    if let Some((id, b, dead)) = l2()
        && tier1_replacement_ok(t, b, dead)
    {
        return Some(id);
    }
    None
}

/// Packs an incoming Tier-0 branch site `(code_offset, is_guarded, is_checked)` into one non-zero `u32`
/// (bit 31 = `is_checked`, bit 0 = `is_guarded`, bits 30:1 = word index `< 2^30`), returning `None` if `at_off`
/// is zero, unaligned, or out of range.
#[allow(dead_code)]
#[inline(always)]
pub const fn encode_tier0_incoming_slot(
    at_off: u64,
    is_guarded: bool,
    is_checked: bool,
) -> Option<u32> {
    if at_off == 0 || (at_off & 3) != 0 {
        return None;
    }
    let word_idx = at_off >> 2;
    if word_idx >= (1u64 << 30) {
        return None;
    }
    Some(
        ((word_idx as u32) << 1)
            | if is_guarded { 1 } else { 0 }
            | if is_checked { 1u32 << 31 } else { 0 },
    )
}

/// Packs an incoming Tier-0 direct branch site `(code_offset, is_guarded)` (`is_checked = false`).
#[allow(dead_code)]
#[inline(always)]
pub const fn encode_tier0_incoming(at_off: u64, is_guarded: bool) -> Option<u32> {
    encode_tier0_incoming_slot(at_off, is_guarded, false)
}

/// Decodes a packed incoming Tier-0 slot from [`encode_tier0_incoming_slot`] into `(code_offset, is_guarded, is_checked)`.
#[allow(dead_code)]
#[inline(always)]
pub const fn decode_tier0_incoming_slot(packed: u32) -> Option<(u64, bool, bool)> {
    if packed == 0 {
        return None;
    }
    let is_checked = (packed >> 31) != 0;
    let is_guarded = (packed & 1) != 0;
    let at_off = (((packed & !(1u32 << 31)) >> 1) as u64) << 2;
    Some((at_off, is_guarded, is_checked))
}

/// Decodes a packed incoming Tier-0 direct branch site from [`encode_tier0_incoming`], returning `None` for
/// `is_checked = true` upgrade slots.
#[allow(dead_code)]
#[inline(always)]
pub const fn decode_tier0_incoming(packed: u32) -> Option<(u64, bool)> {
    match decode_tier0_incoming_slot(packed) {
        Some((at_off, is_guarded, false)) => Some((at_off, is_guarded)),
        _ => None,
    }
}

/// Builds the 4-word Case-1c `relink_stub` (`far_stub`) payload that reconstructs `x0 = rip` and
/// branches to `DISPATCH_MISS` (`b_miss` at `far_off + 12`).
#[allow(dead_code)]
#[inline(always)]
pub const fn tier0_miss_stub_words(rip: u64, is_pic: bool, b_miss: u32) -> [u32; 4] {
    if is_pic {
        [
            natemu_abi::pic::load_base(0),
            0x9100_0000 | ((rip as u32 & 0xfff) << 10),
            natemu_abi::execution::NOP,
            b_miss,
        ]
    } else {
        let mov0 = if rip >> 48 != 0 {
            0x9280_0000 | ((!rip as u32 & 0xffff) << 5)
        } else {
            0xd280_0000 | ((rip as u32 & 0xffff) << 5)
        };
        [
            mov0,
            0xf2a0_0000 | (((rip >> 16) as u32 & 0xffff) << 5),
            0xf2c0_0000 | (((rip >> 32) as u32 & 0xffff) << 5),
            b_miss,
        ]
    }
}

/// Action taken by `backpatch_tier0_callers` for a recorded incoming Tier-0 branch site.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier0BackpatchAction {
    /// Direct patch from `expected_old_b` to `new_b`.
    Direct(u32),
    /// Far Case-1b `Form::Local`: stay pointed at `tier0_entry -> far_stub -> tier1`.
    KeepDirectFar,
    /// Convert the incoming exit to `Form::Checked` (`b slot_at(k)`).
    MakeChecked,
}

/// Chooses the `backpatch_tier0_callers` action for an incoming branch site.
#[allow(dead_code)]
#[inline(always)]
pub const fn decide_tier0_backpatch(
    direct_forwarded: bool,
    is_guarded: bool,
    tier1_guard_ok: bool,
    new_b: Option<u32>,
) -> Tier0BackpatchAction {
    if direct_forwarded && (!is_guarded || tier1_guard_ok) {
        match new_b {
            Some(b) => Tier0BackpatchAction::Direct(b),
            None if !is_guarded => Tier0BackpatchAction::KeepDirectFar,
            None => Tier0BackpatchAction::MakeChecked,
        }
    } else {
        Tier0BackpatchAction::MakeChecked
    }
}

/// U6 / Tier-0 guard forwarding successor predicate: `dead` may forward its guard stub to `live`
/// when `dead` is ready and retired by generation (`!dead_gens_live`) or Tier-0 supersession
/// (`BLOCK_SUPERSEDED`), and `live` is a non-dead, non-superseded matching guarded block.
#[allow(dead_code)]
#[inline(always)]
pub fn guard_forward_successor(
    dead: &Block,
    live: &Block,
    stub: u64,
    dead_state: u32,
    dead_gens_live: bool,
    live_dead: bool,
) -> bool {
    let pic = dead.flags & PIC != 0;
    dead.flags & (GUARDED | TAIL_FLAG) == GUARDED
        && stub == u64::from(dead.code).wrapping_sub(u64::from(dead.guard_lead()))
        && live.flags & (GUARDED | TAIL_FLAG | INSTANCE) == GUARDED
        && live.flags & PIC == dead.flags & PIC
        && if pic { (dead.rip ^ live.rip) & 0xfff == 0 } else { dead.rip == live.rip }
        && dead.context == live.context
        && (live.spec == 0 || live.spec == dead.spec)
        && !core::ptr::eq(dead, live)
        && dead_state & BLOCK_READY != 0
        && (!dead_gens_live || (dead_state & BLOCK_SUPERSEDED != 0))
        && !live_dead
        && state_acquire(live) & BLOCK_SUPERSEDED == 0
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

/// Probe predicate for `shared::Table::publish`, allowing absolute templates, `TRANSLATION`s, copies, and
/// Tier-0 -> Tier-1 upgrades (`Probe::Upgrade(cand_id)`) to coexist and upgrade cleanly.
#[allow(dead_code)]
pub fn publish_probe(new: &Block, cand: &Block, gens: &[AtomicU32], gen_wrapped: u64) -> Probe {
    publish_probe_for(new, 0, cand, gens, gen_wrapped)
}

/// Probe predicate with explicit `cand_id`, returning `Probe::Upgrade(cand_id)` when a non-system Tier-1 `new`
/// replaces a single-page Tier-0 `cand` (either absolute or `TRANSLATION`).
pub fn publish_probe_for(
    new: &Block,
    cand_id: u32,
    cand: &Block,
    gens: &[AtomicU32],
    gen_wrapped: u64,
) -> Probe {
    let st = state_acquire(cand);
    if st & (BLOCK_DEAD | BLOCK_SUPERSEDED) != 0 {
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
        let same_key = cand.source_gpa[0] == new.source_gpa[0]
            && cand.context == new.context
            && ((cand.rip ^ new.rip) & ((1 << 63) | 0xfff)) == 0;
        if !same_key {
            Probe::Other
        } else if (cand.flags ^ new.flags) & TIER0 == 0 {
            if cand.source_gpa == new.source_gpa {
                Probe::Match
            } else {
                Probe::Other
            }
        } else if new.flags & (TIER0 | SYSTEM) == 0 && cand.flags & (TIER0 | SYSTEM) == TIER0 {
            Probe::Upgrade(cand_id)
        } else if new.flags & TIER0 != 0 && cand.flags & TIER0 == 0 {
            if cand.source_gpa == new.source_gpa {
                Probe::Match
            } else {
                Probe::Other
            }
        } else {
            Probe::Other
        }
    } else if (cand.flags ^ new.flags) & TIER0 == 0 {
        if cand.rip == new.rip
            && cand.context == new.context
            && cand.source_gpa == new.source_gpa
        {
            Probe::Match
        } else {
            Probe::Other
        }
    } else if new.flags & (TIER0 | SYSTEM) == 0 && cand.flags & (TIER0 | SYSTEM) == TIER0 {
        if cand.rip == new.rip
            && cand.context == new.context
            && cand.source_gpa[0] == new.source_gpa[0]
        {
            Probe::Upgrade(cand_id)
        } else {
            Probe::Other
        }
    } else if new.flags & TIER0 != 0 && cand.flags & TIER0 == 0 {
        if cand.rip == new.rip
            && cand.context == new.context
            && cand.source_gpa == new.source_gpa
        {
            Probe::Match
        } else {
            Probe::Other
        }
    } else {
        Probe::Other
    }
}

/// Probe predicate for `cache::lookup`: finds an executable (non-`TRANSLATION`) record at `(rip, gpa0, context)`.
/// Copies candidate metadata into a stack [`BlockSnapshot`] and releases any `&Block` borrow before calling `mapped`,
/// then re-acquires the record and verifies `!BLOCK_DEAD`, `BLOCK_READY`, `!BLOCK_SUPERSEDED`,
/// `!DEAD`/`!TRANSLATION`/`!STEP`/`!TAIL_FLAG`/`!INTERPRETED`, and `PAGE_GENS` + `gen_wrapped` afterwards.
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
        if st & (BLOCK_READY | BLOCK_SUPERSEDED) != BLOCK_READY {
            return ExecuteStep::Other { remapped: false };
        }
        assert!(b.flags & BLOCK_UNUSED_FLAGS == 0);
        if b.flags & (DEAD | TRANSLATION | STEP | TAIL_FLAG | INTERPRETED) != 0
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
    if st_after & (BLOCK_READY | BLOCK_SUPERSEDED) != BLOCK_READY
        || b.flags & (DEAD | TRANSLATION | STEP | TAIL_FLAG | INTERPRETED) != 0
    {
        return ExecuteStep::Other { remapped: false };
    }
    assert!(b.flags & BLOCK_UNUSED_FLAGS == 0);
    ExecuteStep::Match(walked)
}

#[derive(Default)]
struct TemplateBest {
    t0_trans: Option<u32>,
    t1_abs: Option<u32>,
    t0_abs: Option<u32>,
}

#[allow(clippy::too_many_arguments)]
fn template_match_ranked<'a>(
    block_by_id: impl Fn(u32) -> &'a Block,
    id: u32,
    rip: u64,
    gpa0: u64,
    context: u64,
    pic_mode: u64,
    gens: &[AtomicU32],
    gen_wrapped: &impl Fn() -> u64,
    mut page1: impl FnMut(u64) -> MappedPage,
    best: &mut TemplateBest,
    saw_wrong_page1: &mut bool,
) -> Probe {
    let src_gpa1 = {
        let b = block_by_id(id);
        let st = state_acquire(b);
        if st & (BLOCK_DEAD | BLOCK_SUPERSEDED) != 0 {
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
    if st_after & (BLOCK_DEAD | BLOCK_SUPERSEDED) != 0 || !gens_live_in(gens, b, gen_wrapped()) {
        return Probe::Dead;
    }
    if st_after & BLOCK_READY == 0 || b.flags & DEAD != 0 {
        return Probe::Other;
    }
    if b.flags & TRANSLATION != 0 {
        if b.flags & TIER0 == 0 {
            Probe::Match
        } else {
            if best.t0_trans.is_none() {
                best.t0_trans = Some(id);
            }
            Probe::Other
        }
    } else if b.flags & TIER0 == 0 {
        if best.t1_abs.is_none() {
            best.t1_abs = Some(id);
        }
        Probe::Other
    } else {
        if best.t0_abs.is_none() {
            best.t0_abs = Some(id);
        }
        Probe::Other
    }
}

/// Probe predicate for `cache::template`: prefers a non-`TIER0` `TRANSLATION` (`Match`), recording
/// lower-priority `Tier-0 TRANSLATION` or `RELOCATABLE` templates while rejecting superseded entries.
#[allow(dead_code)]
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
    page1: impl FnMut(u64) -> MappedPage,
    best_abs: &mut Option<u32>,
    saw_wrong_page1: &mut bool,
) -> Probe {
    let mut best = TemplateBest {
        t0_trans: None,
        t1_abs: *best_abs,
        t0_abs: None,
    };
    let probe = template_match_ranked(
        block_by_id,
        id,
        rip,
        gpa0,
        context,
        pic_mode,
        gens,
        gen_wrapped,
        page1,
        &mut best,
        saw_wrong_page1,
    );
    *best_abs = best.t1_abs.or(best.t0_abs);
    probe
}

/// Queries `table` in priority order: Tier-1 `TRANSLATION` > Tier-0 `TRANSLATION` > Tier-1 `RELOCATABLE` >
/// Tier-0 `RELOCATABLE`, then falls back to `hint` (re-verifying liveness and generation currency).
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
) -> (Option<u32>, bool) {
    let mut best = TemplateBest::default();
    let mut saw_wrong_page1 = false;
    let found = table.find(fkeys::hash(gpa0, rip, context), |cand_id| {
        template_match_ranked(
            &block_by_id,
            cand_id,
            rip,
            gpa0,
            context,
            pic_mode,
            gens,
            gen_wrapped,
            &mut page1,
            &mut best,
            &mut saw_wrong_page1,
        )
    });
    if let Some(id) = found {
        return (Some(id), saw_wrong_page1);
    }
    if let Some(id) = hint
        && template_match_ranked(
            &block_by_id,
            id,
            rip,
            gpa0,
            context,
            pic_mode,
            gens,
            gen_wrapped,
            &mut page1,
            &mut best,
            &mut saw_wrong_page1,
        ) == Probe::Match
    {
        return (Some(id), saw_wrong_page1);
    }
    for cand_id in [best.t0_trans, best.t1_abs, best.t0_abs].into_iter().flatten() {
        let a = block_by_id(cand_id);
        if state_acquire(a) & (BLOCK_READY | BLOCK_DEAD | BLOCK_SUPERSEDED) == BLOCK_READY
            && gens_live_in(gens, a, gen_wrapped())
            && a.flags & DEAD == 0
        {
            return (Some(cand_id), saw_wrong_page1);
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

/// Pure eligibility check for the slow cross-page `page_answer` + `lookup_peek` fallback in
/// `prelink_placed` after `to == here` and `l1_current` checks miss: cold `TIER0` blocks only probe
/// same-page (`tp == sp`) targets and skip cross-page page walks + shared L2 probes.
#[inline(always)]
pub const fn prelink_probe_l2(source_flags: u32, source_rip: u64, target_rip: u64) -> bool {
    (source_flags & TIER0) == 0 || (target_rip >> 12) == (source_rip >> 12)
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
    b.flags & (TRANSLATION | STEP | TAIL_FLAG | INTERPRETED | INSTANCE | SYSTEM | DEAD | RELOCATABLE) == RELOCATABLE
}
/// U7: what `cand` is to `new`'s slot under the frame's key: a live template of the same frames, context, page
/// offset and half and x87 guess is the key's template already (`Match`: `new` takes no slot); a dead record's slot
/// may be taken.
pub fn template_probe(new: &Block, cand: &Block, gens: &[AtomicU32], gen_wrapped: u64) -> Probe {
    let st = state_acquire(cand);
    if st & (BLOCK_DEAD | BLOCK_SUPERSEDED) != 0 {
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
        if new.flags & TIER0 == 0 && cand.flags & TIER0 != 0 {
            Probe::Other
        } else {
            Probe::Match
        }
    } else {
        Probe::Other
    }
}

/// R7 steps 3-5: drains invalidations, checks flush BEFORE touching `new_id`, checks marks and generations, stores
/// `BLOCK_READY` (`Release`), and publishes `new_id` into `table` (validating any adopted winner).
/// [`publish_record_capped`] with an `on_upgrade(old_id)` callback when a Tier-0 slot is upgraded in place.
#[allow(clippy::too_many_arguments)]
pub fn publish_record_capped_upgrade<'a>(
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
    mut drain_epoch: impl FnMut() -> u64,
    mut on_commit: impl FnMut(),
    mut on_ready: impl FnMut(u32),
    mut on_upgrade: impl FnMut(u32),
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
        record_key(b)
    };
    on_commit();
    // SAFETY: `new_id` is owned by the current arena, `now_epoch == placed_epoch`, and no `&Block` borrow is live.
    unsafe { store_ready(block_ptr_by_id(new_id)) };
    on_ready(new_id);
    let published = {
        let b = block_by_id(new_id);
        let probe = |cand_id| publish_probe_for(b, cand_id, block_by_id(cand_id), gens, gen_wrapped());
        if let Some((l2_live, l2_limit)) = l2_cap {
            table.publish_capped(key, new_id, l2_live, l2_limit, probe)
        } else {
            table.publish(key, new_id, probe)
        }
    };
    match published {
        Published::Here | Published::Upgraded(_) => {
            if let Published::Upgraded(old_id) = published {
                // SAFETY: `old_id` is an L2 record of `now_epoch == placed_epoch` replaced in place by `new_id`.
                unsafe { mark_superseded(block_ptr_by_id(old_id)) };
                on_upgrade(old_id);
            }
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
            if state_acquire(existing) & (BLOCK_READY | BLOCK_DEAD | BLOCK_SUPERSEDED) == BLOCK_READY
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

/// R7 drain, currency check, `BLOCK_READY`, and `shared::Table::publish_capped` sequence.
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
    retire: impl FnMut(u32),
) -> PublishOutcome {
    publish_record_capped_upgrade(
        table,
        block_by_id,
        block_ptr_by_id,
        gens,
        gen_wrapped,
        new_id,
        placed_epoch,
        missed,
        l2_cap,
        marked_ok,
        extra_live,
        drain_epoch,
        on_commit,
        on_ready,
        |_| {},
        retire,
    )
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
        if st & (BLOCK_READY | BLOCK_DEAD | BLOCK_SUPERSEDED) == BLOCK_READY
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
        if st & (BLOCK_READY | BLOCK_DEAD | BLOCK_SUPERSEDED) != BLOCK_READY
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
        state_acquire(b) & (BLOCK_READY | BLOCK_DEAD | BLOCK_SUPERSEDED) == BLOCK_READY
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

/// Step produced by the two-ended lock-free code-store chunk planner (`plan_bottom_chunk` / `plan_top_chunk`).
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChunkStep {
    Claim { idx: u32, next_lo: u32, next_hi: u32 },
    Skip { next_lo: u32, next_hi: u32 },
    Full,
}

#[inline(always)]
const fn valid_region_chunks(region_chunk_cap: u64, byte_cap: u64) -> u32 {
    use natemu_abi::execution::cache::store::{CHUNK_BYTES, CHUNKS_PER_REGION};
    let byte_chunks = byte_cap.div_ceil(CHUNK_BYTES);
    let min_cap = if region_chunk_cap < byte_chunks {
        region_chunk_cap
    } else {
        byte_chunks
    };
    if min_cap > CHUNKS_PER_REGION {
        CHUNKS_PER_REGION as u32
    } else {
        min_cap as u32
    }
}

/// Plans one Tier-1 bottom-up chunk claim from `(lo, hi)` in `Header::code_ends`.
#[allow(dead_code)]
pub const fn plan_bottom_chunk(
    lo: u32,
    hi: u32,
    code_limit: u64,
    region_chunk_cap: u64,
    byte_cap: u64,
    test_reserved: u64,
) -> ChunkStep {
    use natemu_abi::execution::cache::store::{
        CHUNK_BYTES, CHUNKS_PER_REGION, code_pivot, map_code_chunk,
    };
    let total = (code_limit / CHUNK_BYTES) as u32;
    let pivot = code_pivot(code_limit, test_reserved);
    let c = CHUNKS_PER_REGION as u32;
    let valid_in_r = valid_region_chunks(region_chunk_cap, byte_cap);
    if valid_in_r == 0 || lo >= hi || lo >= total {
        return ChunkStep::Full;
    }
    let phys = map_code_chunk(lo, total, pivot);
    let in_r_chunk = phys % c;
    if in_r_chunk >= valid_in_r {
        let delta = if pivot == 0 {
            c - in_r_chunk
        } else {
            in_r_chunk - (valid_in_r - 1)
        };
        let next_lo = lo.saturating_add(delta);
        if next_lo >= hi || next_lo >= total {
            ChunkStep::Full
        } else {
            ChunkStep::Skip { next_lo, next_hi: hi }
        }
    } else {
        ChunkStep::Claim { idx: phys, next_lo: lo + 1, next_hi: hi }
    }
}

/// Plans one Tier-0 top-down chunk claim from `(lo, hi)` in `Header::code_ends`.
#[allow(dead_code)]
pub const fn plan_top_chunk(
    lo: u32,
    hi: u32,
    code_limit: u64,
    region_chunk_cap: u64,
    byte_cap: u64,
    test_reserved: u64,
) -> ChunkStep {
    use natemu_abi::execution::cache::store::{
        CHUNK_BYTES, CHUNKS_PER_REGION, code_pivot, map_code_chunk,
    };
    let total = (code_limit / CHUNK_BYTES) as u32;
    let pivot = code_pivot(code_limit, test_reserved);
    let c = CHUNKS_PER_REGION as u32;
    let valid_in_r = valid_region_chunks(region_chunk_cap, byte_cap);
    let eff_hi = if hi < total { hi } else { total };
    if valid_in_r == 0 || eff_hi <= lo {
        return ChunkStep::Full;
    }
    let cand = eff_hi - 1;
    let phys = map_code_chunk(cand, total, pivot);
    let in_r_chunk = phys % c;
    if in_r_chunk >= valid_in_r {
        let next_hi = if pivot == 0 {
            let delta = in_r_chunk - (valid_in_r - 1);
            eff_hi.saturating_sub(delta)
        } else {
            let delta = c - in_r_chunk;
            if cand >= pivot && cand - pivot < delta {
                pivot
            } else {
                eff_hi.saturating_sub(delta)
            }
        };
        if next_hi <= lo {
            ChunkStep::Full
        } else {
            ChunkStep::Skip { next_lo: lo, next_hi }
        }
    } else {
        ChunkStep::Claim { idx: phys, next_lo: lo, next_hi: cand }
    }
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
/// U2 piece L: the keys of the linear chains an L1 entry tagged `rip` for a block of `guest_bytes` belongs on: its
/// 2 MiB regions when it was filled through a large leaf (an INVLPG anywhere in the region drops it), else its pages.
#[inline(always)]
pub const fn lin_keys(rip: u64, guest_bytes: u32, large: bool) -> [Option<u64>; 2] {
    use natemu_abi::execution::cache::LIN_REGION;
    let bytes = if guest_bytes == 0 { 1 } else { guest_bytes as u64 };
    let last = rip.wrapping_add(bytes - 1);
    let (a, b) = if large { (LIN_REGION | rip >> 21, LIN_REGION | last >> 21) } else { (rip >> 12, last >> 12) };
    [Some(a), if a != b { Some(b) } else { None }]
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
        if st & (BLOCK_READY | BLOCK_DEAD | BLOCK_SUPERSEDED) == BLOCK_READY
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

/// Returns the admitted `NOP` word when `o` lies inside a shared Tier-0 block's patchable entry slot (`ENTRY_OFFSET`)
/// or 4-word `relink_stub` (`far_stub`), so `pic::proved` compares against pristine admitted `NOP`s even when the
/// live source block already had `bypass_tier0_prologue` patched.
#[inline(always)]
pub fn tier0_share_original_word(o: usize, is_tier0: bool, relink_stub: u32) -> Option<u32> {
    if !is_tier0 {
        return None;
    }
    let entry_off = natemu_abi::execution::ENTRY_OFFSET as usize;
    let relink_start = if relink_stub != 0 { relink_stub as usize } else { usize::MAX };
    (o == entry_off || (relink_start != usize::MAX && o >= relink_start && o < relink_start + 16))
        .then_some(natemu_abi::execution::NOP)
}

/// Normalizes a shared Tier-0 block copy (`at`) by resetting `ENTRY_OFFSET` and any 4-word `relink_stub` back to
/// `NOP` so the template starts unpatched regardless of prior `bypass_tier0_prologue` writes on the source.
#[inline(always)]
pub fn normalize_tier0_share(at: &mut [u8], is_tier0: bool, relink_stub: u32) {
    if !is_tier0 {
        return;
    }
    let nop = natemu_abi::execution::NOP.to_le_bytes();
    let entry_off = natemu_abi::execution::ENTRY_OFFSET as usize;
    if let Some(slot) = at.get_mut(entry_off..entry_off + 4) {
        slot.copy_from_slice(&nop);
    }
    if relink_stub != 0 {
        let relink_start = relink_stub as usize;
        if let Some(stub) = at.get_mut(relink_start..relink_start + 16) {
            for w in stub.chunks_exact_mut(4) {
                w.copy_from_slice(&nop);
            }
        }
    }
}

/// Filters pooled relocations for placed head length `len`, keeping all `RELOC_MOVE` entries and literal entries
/// completely contained within `len`, returning `None` if `kept` would overflow `out`.
#[inline(always)]
pub fn filter_pooled_relocs(
    count: usize,
    mut reloc_at: impl FnMut(usize) -> u32,
    len: usize,
    out: &mut [u32],
) -> Option<usize> {
    let mut kept = 0;
    for i in 0..count {
        let r = reloc_at(i);
        if r & natemu_abi::execution::RELOC_MOVE != 0 || (r >> 6) as usize * 4 + 8 <= len {
            if kept == out.len() {
                return None;
            }
            out[kept] = r;
            kept += 1;
        }
    }
    Some(kept)
}

/// Returns whether `b` is ready, live by page generations, non-dead, and non-superseded for lookup/reuse entry.
#[inline(always)]
pub fn block_entry_live(b: &Block, gens: &[AtomicU32], gen_wrapped: u64) -> bool {
    state_acquire(b) & (BLOCK_READY | BLOCK_DEAD | BLOCK_SUPERSEDED) == BLOCK_READY
        && gens_live_in(gens, b, gen_wrapped)
        && b.flags & DEAD == 0
}

/// Returns whether a `ShareOutcome::Stale` in `reused` should fall through to local compilation rather than forcing
/// single-step (`STEP`) execution (only page invalidation / dead template forces `STEP`; superseded Tier-0 on live
/// marked pages falls through cleanly).
#[inline(always)]
pub fn share_stale_fallthrough(
    b: &Block,
    fetch0_marked: bool,
    crosses: bool,
    fetch1_marked: bool,
    gens: &[AtomicU32],
    gen_wrapped: u64,
    same_epoch: bool,
) -> bool {
    same_epoch
        && fetch0_marked
        && (!crosses || fetch1_marked)
        && gens_live_in(gens, b, gen_wrapped)
        && state_acquire(b) & BLOCK_DEAD == 0
        && b.flags & DEAD == 0
}

/// Returns whether `b` carries the `RELOCATABLE` flag required before position-independent sharing (`cache::share`).
#[inline(always)]
pub fn share_block_relocatable(b: &Block) -> bool {
    b.flags & RELOCATABLE != 0
}

/// Pure block predicate for `shared_target_eligible`: a `PIC | TRANSLATION | INSTANCE` source may lazily share a
/// non-shared, non-superseded, non-unshareable, `RELOCATABLE` target matching `rip`.
#[inline(always)]
pub fn shared_target_block_eligible(source_flags: u32, target: &Block, rip: u64) -> bool {
    const SHARED_MASK: u32 = PIC | TRANSLATION | INSTANCE;
    source_flags & SHARED_MASK != 0
        && share_block_relocatable(target)
        && target.flags
            & (SHARED_MASK | SYSTEM | STEP | DEAD | TAIL_FLAG | INTERPRETED)
            == 0
        && state_acquire(target) & (BLOCK_SUPERSEDED | BLOCK_UNSHAREABLE) == 0
        && target.rip == rip
}

/// Loads `(*b_ptr).state` with `Acquire` ordering via raw `*mut Block` without forming a shared `&Block`.
#[allow(dead_code)]
#[inline(always)]
pub unsafe fn state_acquire_ptr(b_ptr: *mut Block) -> u32 {
    // SAFETY: caller ensures `b_ptr` points to a valid aligned `Block`.
    unsafe { AtomicU32::from_ptr(&raw mut (*b_ptr).state) }.load(Ordering::Acquire)
}

/// Returns whether a store `Block` is dead (`!BLOCK_READY | BLOCK_DEAD | !gens_live | DEAD`) via raw `*mut Block`.
#[allow(dead_code)]
#[inline(always)]
pub unsafe fn is_dead_ptr(b_ptr: *mut Block, gens: &[AtomicU32], gen_wrapped: u64) -> bool {
    // SAFETY: caller ensures `b_ptr` points to a valid aligned `Block` inside the active store epoch.
    unsafe {
        state_acquire_ptr(b_ptr) & (BLOCK_READY | BLOCK_DEAD) != BLOCK_READY
            || !gens_live_in(gens, &*b_ptr, gen_wrapped)
            || (*b_ptr).flags & DEAD != 0
    }
}

/// Returns whether `b` is eligible for `bypass_tier0_prologue` / `restore_tier0_prologue` (`TIER0 | TIER0_PROLOGUE`,
/// non-dead, and for restore non-superseded).
#[inline(always)]
pub fn tier0_prologue_patchable(b: &Block, require_not_superseded: bool) -> bool {
    b.flags & (TIER0 | TIER0_PROLOGUE | TAIL_FLAG | STEP | SYSTEM) == (TIER0 | TIER0_PROLOGUE)
        && b.flags & DEAD == 0
        && state_acquire(b) & BLOCK_DEAD == 0
        && (!require_not_superseded || state_acquire(b) & BLOCK_SUPERSEDED == 0)
}

/// Pure CAS-dispatch step for forwarding a Tier-0 `ENTRY_OFFSET` slot from `NOP` or bypassed `b_body` to `dest`:
/// reads current word via `read_cur`, tries `NOP -> dest`, and on CAS contention retries `b_body -> dest` if
/// `bypass_tier0_prologue` won concurrently.
#[inline(always)]
pub fn patch_tier0_entry_slot(
    b_body: Option<u32>,
    dest: u32,
    mut read_cur: impl FnMut() -> u32,
    mut try_patch: impl FnMut(u32, u32) -> bool,
) -> bool {
    let cur = read_cur();
    if cur == natemu_abi::execution::NOP {
        if try_patch(natemu_abi::execution::NOP, dest) {
            return true;
        }
        return matches!(b_body, Some(b) if read_cur() == b && try_patch(b, dest));
    }
    matches!(b_body, Some(b) if cur == b && try_patch(b, dest))
}
