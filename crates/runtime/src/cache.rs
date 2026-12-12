//! The vCPU's resident code cache (`natemu_abi::execution::cache`): host-admitted
//! blocks placed by sequential fill into the code area, their records (key, code
//! range, access sites, guest-physical source pages) in the metadata arena, lookup
//! by (guest RIP, context) through L1 and L2, native PC → block, whole-cache
//! flush, block linking (patching a link point into a branch to its target's entry
//! and restoring it), system instructions' decodes kept as records without code
//! ([`place_system`], K2), per-page invalidation of the blocks translated from a written
//! page, the uncached single-step block in the slot, and this vCPU's side of the
//! global area shared by all vCPUs: its bits in the code-page and writable masks,
//! the invalidation records it posts to and drains, and its shadow-reset counter.
//! Every global update is an atomic read-modify-write (SeqCst). The code area's head
//! holds the slot, the tail slot and the dispatcher (`gates.S` `dispatch_template`), which probes L1 directly. A precise
//! stop runs the rest of the interrupted block from a copy whose exits are [`STOP_WORD`] ([`tail`]): no placed code is
//! patched for it. Blocks and L1 are this vCPU's own (its code area is backed by its own memory).
use super::*;
use core::mem::align_of;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering::SeqCst};
use natemu_abi::code_object::{Header, Reloc, Site};
pub use crate::cache_s1::{MappedPage, PublishOutcome, state_acquire};
pub use natemu_abi::execution::cache::{
    BLOCK_DEAD, BLOCK_READY, BLOCK_UNSHAREABLE, Block, CODE_VA, DEAD, DISPATCH, DISPATCH_MISS,
    FLUSH, GUARDED, GUARD_LEAD, HV_TLB, INSTANCE, LEAF_DIRTY, MAX_VCPUS, PAGES, PIC,
    PIC_LEAD, PIC_TEST_AND, PIC_TEST_BODY, PIC_TEST_FORGE, PIC_TEST_FORGE_HALF,
    PIC_TEST_FORGE_NONCANONICAL, PIC_TEST_STR, PIC_TEST_SVC, RELOCATABLE, REUSE_CHECK, REUSE_OFF,
    SHADOWS, STEP, DROPS, DROP_SLOTS, STI_FIRST, SYSTEM, TAIL_FLAG, TIER0, TIER0_PROLOGUE,
    TRANSLATION, UNSHAREABLE, WALK_GLOBAL, WALK_LARGE, head_pc, is_dispatch_pc, store,
};
#[allow(unused_imports)]
pub use natemu_abi::execution::cache::{
    BLOCK_NO_PROMOTE, BLOCK_PROMOTING, BLOCK_SUPERSEDED, BLOCK_SYNC_PROMOTE,
    BLOCK_TIER0_FAR_CLAIMED,
};
use core::sync::atomic::Ordering::{Acquire, Release};
use natemu_abi::execution::cache::{MAX_RELOCS, RELOCS_SHIFT};
use natemu_abi::execution::{
    LinkPoint, MAX_LINK_POINTS, STATE_VA, STOP_WORD, State, System,
    cache::{
        self as area, Control, CpuMask, MASK_PAGES_PER_WORD, Record, SLOT, SLOT_BYTES,
        SLOT_WRITE_VA,
    },
};
use natemu_abi::interp::Insn;
use natemu_abi::pic::{self, count};

/// This vCPU's number (its state record's; checked below `MAX_VCPUS` at start).
pub fn vcpu() -> usize {
    unsafe { (&raw const (*(STATE_VA as *const State)).vcpu).read_volatile() as usize }
}
/// This vCPU's bit in the mask page masks.
fn own() -> CpuMask {
    1 << vcpu()
}
/// This vCPU's bit in every page mask of a mask word.
fn own_all() -> u64 {
    1 << vcpu()
}
/// Guest-physical pages of guest RAM (the VM's R / 4096; the host set `ram_bytes` at prepare).
fn pages() -> usize {
    (natemu_abi::execution::ram_end(control().ram_bytes) / 4096) as usize
}
/// The bytes of an admitted object's code that are placed: those before FEX's tail (its `JITCodeTail` data words after
/// `code_region_end`, which no generated code and no resident path reads).
pub fn placed_size(h: &Header) -> u32 {
    h.code_region_end.min(h.code_size) & !3
}
/// `r` packed for a block of `size` placed bytes ([`natemu_abi::execution::pack_reloc`]); a literal in the
/// dropped tail (the tail's RIP) is not placed, so nothing relocates it (`Some(None)`).
pub fn pack_placed(r: &Reloc, size: u32) -> Option<Option<u32>> {
    if r.offset >= size && r.kind == natemu_abi::code_object::RELOC_GUEST_RIP_LITERAL {
        return Some(None);
    }
    natemu_abi::execution::pack_reloc(r, size)
}
/// Hot/cold layout: a block's words up to its first exit are copied, their branches out
/// re-encoded, into a dense hot stream where it is entered; its whole code (`Block::code`) stays below in its segment and
/// is what every exit, link, stop, site and resume names ([`split`]).
#[cfg(feature = "pic-count")]
compile_error!("pic-count is not available: the hot/cold layout does not mirror its counting stubs (the study's stubs would have to be placed in the hot stream as well)");
/// Hot/cold: where block's hot copy ends ([`natemu_abi::execution::body_end`]: its body's end, its exit words and check
/// stubs' first words being where it stops; `word` reads its code as admitted, `stub` says whether a word is a check stub's
/// first) and the bytes it takes in the hot zone past its first word (which is the block before's last): the trampolines of
/// the exits after its body, its words from its entry to that end, and an exit's trampoline right after it. (0, 0): not split.
fn split_point(
    word: impl Fn(u64) -> u32,
    links: &[LinkPoint; MAX_LINK_POINTS],
    dispatch_exit: u32,
    size: u32,
    stub: impl Fn(u64) -> bool,
) -> (u32, u64) {
    let (e, n) = natemu_abi::execution::exit_offsets(links, dispatch_exit);
    if n == 0 {
        return (0, 0);
    }
    let exit = |o: u64| e[..n].contains(&(o as u32));
    // M2 task 4: the run's end a block's top test for an open x87 run branches to ([`run_tested`]) stands behind the body's
    // exits and is no site: cold, as the check stubs (it runs when x87 code jumped to SSE code, and then goes on in the
    // block's code below).
    let run_end = natemu_abi::execution::run_test_info(&word, u64::from(size)).map(|(e, _)| e);
    let stub = |o: u64| stub(o) || run_end == Some(o);
    let Some(h) = natemu_abi::execution::body_end(word, u64::from(size), |o| exit(o) || stub(o)) else {
        return (0, 0);
    };
    if h >= u64::from(size) {
        return (0, 0);
    }
    let after = e[..n].iter().filter(|&&x| u64::from(x) > h).count() as u64;
    (h as u32, 4 * after + h)
}
/// Hot/cold: makes the hot copy of the block `b` (its record as it will be filed: `code`, `hot`, `hot_size`, links and
/// computed exit; its code placed and relocated), each branch going where its target is now (a word of its body or its first
/// exit: the hot copy's; another exit: that exit's trampoline; anything else: its code), and synchronizes it. False (nothing
/// entered: the words written are above the hot fill point) when a word has no moved form. `sites` are the block's (the
/// record is not filed yet): its probing split stubs' returns are re-pointed at the hot copy ([`probe_returns`]).
fn split(b: &mut Block, sites: impl Iterator<Item = Site>) -> bool {
    b.hot_body = b.hot_body_for();
    let (code, h, body) = (u64::from(b.code), u64::from(b.hot_size), b.hot_body());
    // (Word `h` of the body is written only by an exit's trampoline: a branch to a non-exit word there has no moved form.)
    let (lost, exit_at_h) = (core::cell::Cell::new(false), b.trampolines().any(|(e, _)| e == code + h));
    let map = |t: u64| {
        if t >= code + 4 && t <= code + h {
            lost.set(lost.get() || (t == code + h && !exit_at_h));
            return body + (t - code);
        }
        b.trampolines().find(|&(e, _)| e == t).map_or(t, |(_, at)| at)
    };
    // (The word before `h` falling through into a word that is no exit would run what the hot zone held before: a stub's first
    // word reached by falling through is a malformed block, so it is placed whole and its code stays as admitted.)
    // (An empty body — no word copied, no exit at its end — has nothing to enter: placed whole as well.)
    if !exit_at_h && (h == u64::from(natemu_abi::execution::ENTRY_OFFSET) || natemu_abi::execution::falls_through(word(code + h - 4))) {
        return false;
    }
    for o in (u64::from(natemu_abi::execution::ENTRY_OFFSET)..h).step_by(4) {
        let Some(w) = natemu_abi::execution::moved_word(word(code + o), code + o, body + o, map) else {
            return false;
        };
        unsafe { ((code_write_va() + body + o) as *mut u32).write_volatile(w) };
    }
    if lost.get() {
        return false;
    }
    let mut patch = [0; MAX_LINK_POINTS];
    for (e, at) in b.trampolines() {
        unsafe { ((code_write_va() + at) as *mut u32).write_volatile(natemu_abi::execution::trampoline_word(word(e), e, at)) };
        if let Some(k) = b.links.iter().position(|p| p.offset != 0 && code + u64::from(p.offset) == e) {
            patch[k] = at as u32;
        }
    }
    b.patch = patch;
    let from = u64::from(b.hot) + 4;
    synchronize_code(code_write_va() + from, exec_code_va() + from, (body + h + 4 - from) as usize);
    // M2 task 4: the run's end of a top x87 run test is cold; its return goes to the hot copy's third word, not the cold
    // code's (whose exits no link patches: each arrival with a run open, x87 code jumping or returning to SSE code,
    // would leave through the linker). The one word of a block's code the resident changes besides its link points
    // ([`run_return`]: a copy restores it, the reuse check knows it).
    if let Some((_, ret)) = natemu_abi::execution::run_test_info(|o| word(code + o), u64::from(b.code_size)) {
        // (Only the word fexc emits there: any other stays, and the block is then no source of a copy, [`copy`].)
        if word(code + ret) == natemu_abi::execution::run_return_word_at(ret) {
            rewrite(code + ret, branch(code + ret, body + u64::from(natemu_abi::execution::ENTRY_OFFSET) + 8));
        }
    }
    probe_returns(b, sites);
    true
}
/// Split-check plan step A: the hot copy's word for code offset `o` of split block `b` (a code-area offset): its body's
/// copy for ENTRY_OFFSET <= o < `hot_size`, or at `hot_size` the first exit's trampoline when it stands there in place (a
/// store that is the last word before that exit resumes at it). `None`: not split, or no hot word stands for `o`.
pub fn hot_at(b: &Block, o: u64) -> Option<u64> {
    b.hot_word(o)
}
/// Split-check plan step A, in [`split`] once it can no longer fail (beside the run end's return): each probing split stub
/// (a SPLIT site whose first word is `adr x0, R`, R in the block's code, and whose second branches to a shared probe) gets
/// `adr x0` to R's hot word ([`hot_at`]), so the probe returns into the hot copy, whose exits links patch, and not into the
/// cold code, whose exits would all leave through the linker. Exact: the hot word is R moved unchanged (R is the word after
/// the check, an x0/x1 write or the store: no branch), and so are the words from it to the store. A stub whose R has no
/// hot word keeps its `adr`. The word stands for its admitted form ([`admitted_adr`]): a copy, a share, the PIC proof, the
/// reuse check and the host's audit read that.
fn probe_returns(b: &Block, sites: impl Iterator<Item = Site>) {
    use natemu_abi::execution::probe;
    let (code, size) = (u64::from(b.code), u64::from(b.code_size));
    for s in sites.filter(|s| s.kind == natemu_abi::code_object::kind::SPLIT) {
        let at = code + u64::from(s.native_offset);
        let Some(r) = probe::adr_x0_target(word(at), at).filter(|&r| r >= code && r < code + size) else {
            continue;
        };
        if !probe_branch(at + 4) {
            continue;
        }
        if let Some(w) = hot_at(b, r - code).and_then(|t| probe::adr_x0(at, t)) {
            rewrite(at, w);
        }
    }
}
/// Split-check plan step A: the admitted form of the word at code offset `o` of `b` when [`probe_returns`] rewrote it (a
/// probing split stub's `adr x0` whose target lies in `b`'s hot copy): `adr x0` to the code word that hot word stands for,
/// code + (t - hot_body). A PC-relative word, the same wherever the code is placed. `None`: any other word.
pub fn admitted_adr(b: &Block, o: u64) -> Option<u32> {
    use natemu_abi::execution::probe;
    let code = u64::from(b.code);
    if b.hot_size == 0 {
        return None;
    }
    let at = code + o;
    let t = probe::adr_x0_target(word(at), at)?;
    // (Exactly the words [`hot_at`] gives: offset `hot_size` only where an exit's trampoline stands in place.)
    let admitted = b.probe_return_admitted(t);
    if admitted == t {
        return None;
    }
    sites(b).iter().any(|s| s.kind == natemu_abi::code_object::kind::SPLIT && u64::from(s.native_offset) == o).then(|| ())?;
    probe::adr_x0(at, admitted)
}
/// Split-check plan step A, the `cold_exits` count: a linker entry from `b`'s link point at native offset `offset` (its
/// code's) came through the cold code of a split block: the point's trampoline is linked (no longer its admitted word), so
/// the hot copy could not have reached the `svc`.
pub fn cold_exit(b: &Block, offset: u64) -> bool {
    b.hot_size != 0
        && b.links.iter().any(|p| p.offset != 0 && u64::from(p.offset) == offset && word(b.link_at(p.offset)) != b.admitted_at(p))
}
/// M2 task 4 and reuse: for a block that begins with the test for an open x87 run, the offset of its run end's return
/// word, the word as admitted (`b` to the block's third word) and, if the block is split, the word [`split`] put there
/// (`b` to its hot copy's third word).
pub fn run_return(b: &Block) -> Option<(u64, u32, Option<u32>)> {
    let code = u64::from(b.code);
    let (_, ret) = natemu_abi::execution::run_test_info(|o| word(code + o), u64::from(b.code_size))?;
    let at = code + ret;
    let hot = (b.hot_size != 0).then(|| branch(at, b.hot_body() + u64::from(natemu_abi::execution::ENTRY_OFFSET) + 8));
    Some((ret, natemu_abi::execution::run_return_word_at(ret), hot))
}
/// The native offset in `b` (its code's) of `pc`, a PC [`block_at`] found in it: in its hot copy (a trampoline stands for
/// its exit word) or its code.
pub fn native_offset(b: &Block, pc: u64) -> u64 {
    let x = pc.wrapping_sub(exec_code_va());
    if !in_hot(b, x) {
        return pc.wrapping_sub(block_code_va(b));
    }
    match b.trampolines().find(|&(_, t)| t == x) {
        Some((e, _)) => e - u64::from(b.code),
        None => x - b.hot_body(),
    }
}
/// Code-area offset `x` is in `b`'s hot copy (its trampolines and body words).
fn in_hot(b: &Block, x: u64) -> bool {
    b.hot_size != 0 && u64::from(b.hot) + 4 <= x && x < b.hot_body() + u64::from(b.hot_size) + 4
}

/// A placed block's access sites (they follow its record), sorted by native offset (checked by the host).
pub fn sites(b: &Block) -> &'static [Site] {
    // (The tail's are its origin's: the same offsets.)
    let b = if b.flags & TAIL_FLAG != 0 { tail_origin(b) } else { b };
    let at = (b as *const Block).wrapping_add(1).cast::<Site>();
    unsafe { core::slice::from_raw_parts(at, b.sites_count as usize) }
}
const _: () = assert!(size_of::<Block>() % align_of::<Site>() == 0);
/// A [`RELOCATABLE`] block's packed guest-RIP relocations (perf chunk 10; they follow its sites).
pub fn relocs(b: &Block) -> &'static [u32] {
    let at = sites(b).as_ptr_range().end.cast::<u32>();
    let n = if b.flags & RELOCATABLE != 0 {
        b.flags >> RELOCS_SHIFT & MAX_RELOCS
    } else {
        0
    };
    unsafe { core::slice::from_raw_parts(at, n as usize) }
}
const _: () = assert!(size_of::<Site>() % 4 == 0);

pub(crate) fn lookup_area<T>(offset: usize) -> *mut T {
    (area::LOOKUP_VA + offset as u64) as *mut T
}
pub fn control() -> &'static mut Control {
    unsafe { &mut *lookup_area(area::CONTROL) }
}
pub fn store_regions() -> u64 {
    control().store_regions
}
/// The store's code row, where every block runs (each region begins with an alias of this vCPU's head).
pub fn exec_code_va() -> u64 {
    area::store::CODE_VA
}
/// The store's writable alias of its code (not of the head aliases).
pub fn code_write_va() -> u64 {
    area::store::CODE_WRITE_VA
}
/// The head's writable alias: this vCPU's private row, which is its head alone.
pub fn head_write_va() -> u64 {
    area::CODE_WRITE_VA
}
pub fn write_ptr_for_offset(o: u64) -> *mut u8 {
    if area::store::in_region(o) < area::REGION_HEAD {
        (head_write_va() + area::head_offset(o)) as *mut u8
    } else {
        (code_write_va() + o) as *mut u8
    }
}
pub fn readable_word(pc: u64) -> Option<u32> {
    let o = pc.checked_sub(exec_code_va()).filter(|&o| o < control().store_row_end)?;
    Some(word(o))
}
pub fn block_code_va(b: &Block) -> u64 {
    b.code_va_at(exec_code_va())
}
pub fn block_entry(b: &Block) -> u64 {
    b.entry_at(exec_code_va())
}
pub fn block_body_entry(b: &Block) -> u64 {
    b.body_entry_at(exec_code_va())
}
pub fn block_full_entry(b: &Block) -> u64 {
    b.full_entry_at(exec_code_va())
}
pub fn block_guard_entry(b: &Block) -> u64 {
    b.guard_entry_at(exec_code_va())
}
pub fn is_unshareable(b: &Block) -> bool {
    b.flags & UNSHAREABLE != 0 || state_acquire(b) & BLOCK_UNSHAREABLE != 0
}
pub fn is_superseded(b: &Block) -> bool {
    state_acquire(b) & BLOCK_SUPERSEDED != 0
}
pub fn state_acquire_id(id: u32) -> u32 {
    // SAFETY: `id` is a live store record ID (`block_ptr_by_id` validates bounds).
    unsafe { crate::cache_s1::state_acquire_ptr(block_ptr_by_id(id)) }
}
pub fn is_dead_id(id: u32) -> bool {
    let p = block_ptr_by_id(id);
    // SAFETY: `id` is a live store record ID inside the active store epoch; no mutation aliases `p` here.
    unsafe { crate::cache_s1::is_dead_ptr(p, page_gens(), gen_wrapped()) }
}
pub fn is_superseded_id(id: u32) -> bool {
    state_acquire_id(id) & BLOCK_SUPERSEDED != 0
}
pub fn mark_superseded_id(id: u32) {
    // SAFETY: `id` points to an allocated record inside the store's record arena (no `&Block` alias).
    unsafe { crate::cache_s1::mark_superseded(block_ptr_by_id(id)) };
}
pub fn mark_no_promote_id(id: u32) {
    // SAFETY: `id` points to an allocated record inside the store's record arena (no `&Block` alias).
    unsafe { crate::cache_s1::mark_no_promote(block_ptr_by_id(id)) };
}
pub fn claim_promoting_id(id: u32) -> bool {
    // SAFETY: `id` points to an allocated record inside the store's record arena (no `&Block` alias).
    unsafe { crate::cache_s1::claim_promoting(block_ptr_by_id(id)) }
}
pub fn clear_promoting_id(id: u32) {
    // SAFETY: `id` points to an allocated record inside the store's record arena (no `&Block` alias).
    unsafe { crate::cache_s1::clear_promoting(block_ptr_by_id(id)) };
}
pub fn mark_sync_promote_id(id: u32) {
    // SAFETY: `id` points to an allocated record inside the store's record arena (no `&Block` alias).
    unsafe { crate::cache_s1::mark_sync_promote(block_ptr_by_id(id)) };
}
pub fn take_sync_promote_id(id: u32) -> bool {
    // SAFETY: `id` points to an allocated record inside the store's record arena (no `&Block` alias).
    unsafe { crate::cache_s1::take_sync_promote(block_ptr_by_id(id)) }
}
pub fn is_dead(b: &Block) -> bool {
    state_acquire(b) & (BLOCK_READY | BLOCK_DEAD) != BLOCK_READY
        || !gens_live(b)
        || b.flags & DEAD != 0
}
fn store_layout() -> area::store::Layout {
    let h = unsafe { &*store_header() };
    area::store::Layout {
        regions: h.regions,
        guest_pages: h.guest_pages,
    }
}
pub fn store_epoch() -> u64 {
    unsafe { AtomicU64::from_ptr(&raw mut (*store_header()).epoch) }.load(SeqCst)
}
pub fn store_tier0_epoch() -> u64 {
    unsafe { AtomicU64::from_ptr(&raw mut (*store_header()).tier0_epoch) }.load(SeqCst)
}
pub(crate) fn store_tier0_active_half() -> usize {
    let raw = unsafe { AtomicU64::from_ptr(&raw mut (*store_header()).tier0_active_half) }.load(SeqCst);
    usize::from(raw != 0)
}
pub(crate) fn store_tier0_half_epoch(half: usize) -> u64 {
    unsafe { AtomicU64::from_ptr(&raw mut (*store_header()).tier0_half_epoch[half & 1]) }.load(SeqCst)
}
pub(crate) fn tier0_half_epoch_for_id(id: u32) -> u64 {
    let h = unsafe { &*store_header() };
    if h.regions >= 2
        && h.test_reserved == 0
        && area::store::is_tier0_record_id(id, h.tier0_rec_base, h.total_record_limit)
    {
        let half = area::store::tier0_record_half(id, h.tier0_rec_base, h.total_record_limit);
        store_tier0_half_epoch(half)
    } else {
        store_tier0_epoch()
    }
}
pub(crate) fn store_tier0_rec_base() -> u64 {
    unsafe { (*store_header()).tier0_rec_base }
}
pub(crate) fn store_total_record_limit() -> u64 {
    unsafe { (*store_header()).total_record_limit }
}
pub(crate) fn is_tier0_partitioned() -> bool {
    let h = unsafe { &*store_header() };
    h.regions >= 2 && h.test_reserved == 0
}
pub(crate) fn is_tier0_record_id(id: u32) -> bool {
    let h = unsafe { &*store_header() };
    area::store::is_tier0_record_id(id, h.tier0_rec_base, h.total_record_limit)
}
pub(crate) fn tier0_code_live(flags: u32, code: u32) -> bool {
    if flags & TIER0 == 0 || !is_tier0_partitioned() {
        return true;
    }
    let h = unsafe { &*store_header() };
    crate::cache_s1::tier0_code_chunk_live(
        flags,
        code,
        h.regions,
        h.test_reserved,
        h.region_chunk_cap,
        store_byte_cap(),
        store_tier0_half_epoch,
        |chunk_idx| {
            unsafe { AtomicU64::from_ptr((&raw const (*store_chunk_table(chunk_idx)).epoch).cast_mut()) }
                .load(Acquire)
        },
    )
}
pub(crate) fn tier0_chunk_live(b: &Block) -> bool {
    tier0_code_live(b.flags, b.code)
}
pub(crate) fn tier0_chunk_live_id(id: u32) -> bool {
    if !valid_block_id(id) {
        return false;
    }
    let p = block_ptr_by_id(id);
    // SAFETY: `id` was validated by `valid_block_id`; read immutable fields via raw `*mut Block`.
    let (flags, code) = unsafe { ((*p).flags, (*p).code) };
    tier0_code_live(flags, code)
}
pub(crate) fn set_barrier_tier0(e: u64) {
    unsafe { AtomicU64::from_ptr(&raw mut (*store_header()).barrier_tier0).store(e, SeqCst) };
}
/// U3 (shared-code plan section 4), U6: vCPU `v`'s `synced` word: the counter at a moment it was last known to be in
/// its resident (read at each entry from generated code, [`synced_enter`], and again just before each `eret`, the
/// gate's `resume_exception`), or all ones while it is away in a wait or a host exit ([`synced_away`]).
///
/// The linker's rule ([`behind`]): a direct link into a block of stamp s is written only when every other vCPU's
/// word is above s. Why that is the B2 rule (a vCPU follows a link into words only after a context synchronization
/// event later than their synchronization):
/// - **A counter e > s:** the vCPU read e inside its resident, after the block's synchronization completed, so every
///   run of generated code it starts from then on begins with an `eret` later than s (the read before an `eret`
///   too: the `eret` follows it). A stale read gives an older counter, which only defers.
/// - **All ones:** the vCPU is away, or back in its resident after being away during this stay, or on its way out
///   with its store of the counter not complete. That one store (the gate finds all ones in the word) is followed by
///   `dsb ish` before the `eret`, so the linker's read, itself later than s, precedes the barrier's end, and the
///   `eret` comes after it.
///
/// Two things this stands on. The counter is one clock for every vCPU: the host gives each the virtual-timer
/// offset 0 (`crates/host/src/vm.rs`), so `cntvct_el0` compares across vCPUs, as the stamp's comparison always
/// assumed. And an exception entry and an `eret` are context synchronization events here (SCTLR_EL1's EIS and EOS
/// are set), which is what makes "an `eret` later than s" enough.
///
/// Before U6 the word was all ones for every stay in the resident and the counter at the `eret`: a store and a
/// `dsb ish` on every trip's way out (review M3: without the barrier a linker could read a stale all-ones after the
/// `eret`). With no all-ones for an ordinary stay in the resident, the stores need no barrier: two plain stores a
/// trip, and the barrier only at the end of a stay that went away (a host exit or a wait: a long trip already). (The entry's store alone would do; the exit's lets a link through as
/// soon as a peer that was in its resident at the stamp leaves it, instead of at its next entry.)
fn synced_of(v: usize) -> &'static AtomicU64 {
    unsafe { &*((area::store::LOOKUP_VA + area::store::synced_at(v)) as *const AtomicU64) }
}
fn synced_own() -> &'static AtomicU64 {
    synced_of(vcpu())
}
/// U6: this vCPU has entered its resident from generated code: the counter, read here (after the exception entry;
/// any later `eret` is later than it), in its `synced` word. A plain store: a reader that misses it sees an older
/// entry.
#[inline(always)]
pub fn synced_enter() {
    let t: u64;
    unsafe { asm!("mrs {t}, cntvct_el0", t = out(reg) t, options(nomem, nostack, preserves_flags)) };
    synced_own().store(t, core::sync::atomic::Ordering::Relaxed);
}
/// U6: this vCPU goes away (a host exit, a `wfi` wait, its end): it runs no generated code before the `eret` that
/// ends this stay, so nothing waits for it. (A reader that misses the store sees its last entry and only defers.)
fn synced_away() {
    synced_own().store(u64::MAX, SeqCst);
}
/// Raw virtual-counter read (without ISB) for lightweight EL1 Tier-0 stage timing.
#[inline(always)]
pub(crate) fn tier0_tick() -> u64 {
    let t: u64;
    unsafe { asm!("mrs {t}, cntvct_el0", t = out(reg) t, options(nomem, nostack, preserves_flags)) };
    t
}
/// U3: the counter, read after a context synchronization: a block's `stamp` once its code is synchronized.
fn stamp_now() -> u64 {
    let t: u64;
    unsafe { asm!("isb", "mrs {t}, cntvct_el0", t = out(reg) t, options(nomem, nostack)) };
    t
}
/// U3: the other vCPUs (bits) that have not passed through their resident since `stamp`
/// ([`natemu_abi::shared::behind`]): a direct link into a block of that stamp is written only when there are none.
fn behind(stamp: u64) -> u64 {
    let vcpus = unsafe { (&raw const (*(STATE_VA as *const State)).vcpus).read_volatile() as usize }.min(MAX_VCPUS);
    let me = vcpu();
    (0..vcpus).filter(|&v| v != me && synced_of(v).load(SeqCst) <= stamp).fold(0, |bits, v| bits | 1 << v)
}
/// U6: a direct link (or a forward) into code of `stamp` waits for the vCPUs `bits` ([`behind`]). One that has been
/// in generated code for longer than [`area::SYNCED_KICK_TICKS`] is kicked, once for that stay: it passes its
/// resident (a doorbell stop at its next block boundary, as a kill's kick; the guest sees nothing), its `synced`
/// word moves past the stamp, and the link is made at this exit's next trip. Without it a vCPU that spins in linked
/// code with no interrupt to take holds every other vCPU's new links back for as long as it spins.
///
/// True: one of them was kicked for this very stay [`area::SYNCED_STUCK_TICKS`] ago and is still in it (a kick
/// lands within microseconds on a vCPU that runs): the caller stops waiting for it.
fn nudge_behind(bits: u64) -> bool {
    let now = stamp_now();
    let mut stuck = false;
    for v in (0..MAX_VCPUS).filter(|v| bits & 1 << v != 0) {
        let since = synced_of(v).load(SeqCst);
        // (`MAX`: it is away by now; 0: not started.)
        if since == u64::MAX || since == 0 || now.wrapping_sub(since) < area::SYNCED_KICK_TICKS {
            continue;
        }
        if control().synced_kicked[v] == since {
            // (The kick is on its way, or unheard.)
            stuck |= now.wrapping_sub(control().synced_kick_at[v]) >= area::SYNCED_STUCK_TICKS;
            continue;
        }
        control().synced_kicked[v] = since;
        control().synced_kick_at[v] = now;
        kick(v);
        control().unified.synced_kicks += 1;
    }
    stuck
}
/// U3: vCPU `v`'s published limit `k` ([`area::store::limits_at`]): two words, start and stop.
fn limit_words(v: usize, k: usize) -> &'static [AtomicU64; 2] {
    unsafe { &*((area::store::LOOKUP_VA + area::store::limits_at(v) + 16 * k as u64) as *const [AtomicU64; 2]) }
}
/// U3: publishes this vCPU's limits (its stop RIP and the host's fences) if they are not the ones it published last.
/// True: they changed, and the caller asks for the VM-wide flush AFTER this (a linker reads the limits before it
/// patches, so a direct link the new limits forbid is either refused or made before the flush that takes it).
pub fn publish_limits(stop_at: u64) -> bool {
    let c = control();
    let mut now = [[0u64; 2]; area::store::LIMITS];
    if stop_at != u64::MAX {
        now[0] = [stop_at, stop_at.wrapping_add(1)];
    }
    now[1..].copy_from_slice(&c.reuse_fences);
    if now == c.limits {
        return false;
    }
    c.limits = now;
    let v = vcpu();
    for (k, range) in now.iter().enumerate() {
        // (An emptied range first loses its stop, a new one gains its start first: never a range wider than either.)
        limit_words(v, k)[1].store(0, SeqCst);
        limit_words(v, k)[0].store(range[0], SeqCst);
        limit_words(v, k)[1].store(range[1], SeqCst);
    }
    true
}
/// U3: whether any vCPU has tried a direct link since the store was last emptied (read after publishing limits).
pub fn direct_links_made() -> bool {
    unsafe { AtomicU64::from_ptr(&raw mut (*store_header()).direct_links) }.load(SeqCst) != 0
}
/// U3: whether a block of `bytes` at `rip` overlaps any vCPU's published limit ([`crate::cache_s1::limited`]).
fn limited(rip: u64, bytes: u32) -> bool {
    let vcpus = unsafe { (&raw const (*(STATE_VA as *const State)).vcpus).read_volatile() as usize }.min(MAX_VCPUS);
    crate::cache_s1::limited(
        (0..vcpus).flat_map(|v| {
            (0..area::store::LIMITS).map(move |k| [limit_words(v, k)[0].load(SeqCst), limit_words(v, k)[1].load(SeqCst)])
        }),
        rip,
        bytes,
    )
}
/// U6: whether any vCPU has published a limit at all (a link into position-independent code is taken at addresses
/// the linker cannot list, so one limit anywhere holds it off).
pub(crate) fn any_limit() -> bool {
    let vcpus = unsafe { (&raw const (*(STATE_VA as *const State)).vcpus).read_volatile() as usize }.min(MAX_VCPUS);
    (0..vcpus).any(|v| {
        (0..area::store::LIMITS).any(|k| limit_words(v, k)[0].load(SeqCst) < limit_words(v, k)[1].load(SeqCst))
    })
}
/// D10/D11 (U3's linker reads it): the vCPUs with an enabled instruction breakpoint (`store::Header::armed`).
fn armed_count() -> &'static AtomicU64 {
    unsafe { AtomicU64::from_ptr(&raw mut (*store_header()).armed) }
}
/// U2: this vCPU has (`armed`) or no longer has an enabled instruction breakpoint: its share of the VM's count, which
/// is raised BEFORE the flush an arming asks for (shared-code plan section 4: while it is not 0 nobody makes a direct
/// link, and the flush takes the ones made before).
pub fn set_armed(armed: bool) {
    let c = control();
    if (c.bp_armed != 0) != armed {
        c.bp_armed = u64::from(armed);
        if armed {
            armed_count().fetch_add(1, SeqCst);
        } else {
            armed_count().fetch_sub(1, SeqCst);
        }
    }
}
/// U2 (D11): [`Block::spec`] of a block with these sites: 1 when one is an x87 guess's test.
fn guess_spec(mut sites: impl Iterator<Item = Site>) -> u32 {
    u32::from(sites.any(|s| s.kind == natemu_abi::code_object::kind::X87GUESS))
}
/// U2 (D11): whether this vCPU uses a block of `spec` at `rip` ([`crate::cache_s1::spec_admits`]); a refusal is counted.
pub fn spec_admits(spec: u32, rip: u64) -> bool {
    if spec == 0 {
        return true;
    }
    let (word, bit) = area::x87_varied_bit(rip);
    let c = control();
    let ok = crate::cache_s1::spec_admits(spec, c.x87_varied[word] & bit != 0);
    if !ok {
        c.unified.refusals += 1;
    }
    ok
}
/// U2, sequence A's steps 4 to 7 ([`crate::cache_s1::admit_in`]) for record `id`, whose source frames this vCPU has
/// marked: ready, not given up, its generations current as read now, and this vCPU's marks still set.
pub fn admit(id: u32) -> crate::cache_s1::Admit {
    let (frames, record_gens, state, flags, code) = {
        let b = block_by_id(id);
        (b.source_gpa, b.page_generations, state_acquire(b), b.flags, b.code)
    };
    if !tier0_code_live(flags, code)
        || state & (BLOCK_READY | BLOCK_DEAD | BLOCK_SUPERSEDED) != BLOCK_READY
        || flags & DEAD != 0
    {
        return crate::cache_s1::Admit::Stale;
    }
    let latch = unsafe { AtomicU64::from_ptr(&raw mut (*store_header()).gen_wrapped) };
    crate::cache_s1::admit_in(frames, record_gens, page_gens(), latch, marked)
}
pub fn gen_wrapped() -> u64 {
    unsafe { AtomicU64::from_ptr(&raw mut (*store_header()).gen_wrapped) }.load(SeqCst)
}
fn store_record_limit() -> u64 {
    unsafe { AtomicU64::from_ptr(&raw mut (*store_header()).record_limit) }.load(Acquire)
}
fn store_chunk_table_ptr(idx: usize) -> *mut area::store::ChunkTable {
    let base = area::store::RECORDS_VA + store_layout().chunks_offset();
    (base as *mut area::store::ChunkTable).wrapping_add(idx)
}
fn store_chunk_table(idx: usize) -> &'static area::store::ChunkTable {
    unsafe { &*store_chunk_table_ptr(idx) }
}
pub(crate) fn record_id(offset: u64) -> u32 {
    debug_assert!(offset >= area::FIRST_RECORD_OFFSET && offset % area::RECORD_ALIGN == 0);
    (offset >> 4) as u32
}
pub fn id_of(b: &Block) -> u32 {
    let addr = b as *const Block as u64;
    let base = area::store::RECORDS_VA;
    debug_assert!(
        addr >= base + area::FIRST_RECORD_OFFSET
            && (addr - base < store_record_limit()
                || (addr - base >= store_tier0_rec_base() && addr - base < store_total_record_limit()))
    );
    record_id(addr - base)
}
pub(crate) fn block_ptr_by_id(id: u32) -> *mut Block {
    let off = u64::from(id) << 4;
    debug_assert!(
        id != 0
            && ((off >= area::FIRST_RECORD_OFFSET && off < store_record_limit())
                || (is_tier0_record_id(id) && off < store_total_record_limit()))
    );
    (area::store::RECORDS_VA + off) as *mut Block
}
pub(crate) fn valid_block_id(id: u32) -> bool {
    if id == 0 {
        return false;
    }
    let off = u64::from(id) << 4;
    if !off.is_multiple_of(area::RECORD_ALIGN) {
        return false;
    }
    let h = store_header();
    unsafe {
        let rec_fill = AtomicU64::from_ptr(&raw mut (*h).record_fill)
            .load(Acquire)
            .min((*h).record_limit);
        if off >= area::FIRST_RECORD_OFFSET && off < rec_fill {
            return true;
        }
        let t0_base = (*h).tier0_rec_base;
        let t0_limit = (*h).total_record_limit;
        if t0_base >= t0_limit {
            return false;
        }
        let active_half = store_tier0_active_half();
        let (a_start, a_end) = area::store::tier0_rec_half_range(active_half, t0_base, t0_limit);
        let t0_fill = AtomicU64::from_ptr(&raw mut (*h).tier0_rec_fill)
            .load(Acquire)
            .min(a_end);
        if off >= a_start && off < t0_fill {
            return true;
        }
        let other_half = 1 - active_half;
        if (*h).regions >= 2 && (*h).test_reserved == 0 && store_tier0_half_epoch(other_half) != 0 {
            let (o_start, o_end) = area::store::tier0_rec_half_range(other_half, t0_base, t0_limit);
            return off >= o_start && off < o_end;
        }
        false
    }
}
pub fn block_by_id(id: u32) -> &'static Block {
    unsafe { &*block_ptr_by_id(id) }
}
fn interp_block_ptr_by_id(id: u32) -> *mut Block {
    let off = u64::from(id) << 4;
    let meta_used = unsafe { core::ptr::addr_of!((*lookup_area::<Control>(area::CONTROL)).meta_used).read() };
    debug_assert!(id != 0 && off >= area::FIRST_RECORD_OFFSET && off < meta_used);
    (area::META_VA + off) as *mut Block
}
fn interp_block_by_id(id: u32) -> &'static Block {
    unsafe { &*interp_block_ptr_by_id(id) }
}
fn shared_table() -> natemu_abi::shared::Table<'static> {
    // U6: the slot count and the probe window never change after the host's `prepare`: read once into `Control`, so a
    // lookup does not load the header line that every publication writes (`l2_live`).
    let (l2_slots, window) = {
        let c = control();
        if c.table_slots == 0 {
            let h = unsafe { &*store_header() };
            (c.table_slots, c.table_window, c.tier0_table_slots) =
                (h.l2_slots, h.l2_window.min(h.l2_slots), h.tier0_l2_slots);
        }
        (c.table_slots as usize, c.table_window as usize)
    };
    let slots = unsafe {
        core::slice::from_raw_parts((area::store::LOOKUP_VA + store_layout().l2_offset()) as *const AtomicU64, l2_slots)
    };
    natemu_abi::shared::Table { slots, epoch: store_epoch(), window }
}
fn tier0_table_half(half: usize) -> natemu_abi::shared::Table<'static> {
    let half = half & 1;
    let (half_slots, window) = {
        let c = control();
        if c.table_slots == 0 || c.tier0_table_slots == 0 {
            let h = unsafe { &*store_header() };
            (c.table_slots, c.table_window, c.tier0_table_slots) =
                (h.l2_slots, h.l2_window.min(h.l2_slots), h.tier0_l2_slots);
        }
        let half_slots = (c.tier0_table_slots as usize) / 2;
        (half_slots, (c.table_window as usize).min(half_slots))
    };
    let slots = unsafe {
        core::slice::from_raw_parts(
            ((area::store::LOOKUP_VA + store_layout().tier0_l2_offset()) as *const AtomicU64)
                .add(half * half_slots),
            half_slots,
        )
    };
    natemu_abi::shared::Table {
        slots,
        epoch: store_tier0_half_epoch(half),
        window,
    }
}
fn page_gens() -> &'static [AtomicU32] {
    let layout = store_layout();
    unsafe {
        core::slice::from_raw_parts(
            (area::store::LOOKUP_VA + layout.generations_offset()) as *const AtomicU32,
            layout.guest_pages as usize,
        )
    }
}
pub fn page_gen(gpa: u64) -> &'static AtomicU32 {
    let page = (gpa >> 12) as usize;
    let gens = page_gens();
    debug_assert!(page < gens.len());
    &gens[page]
}
pub fn gens_live(b: &Block) -> bool {
    crate::cache_s1::gens_live_in(page_gens(), b, gen_wrapped())
}
/// Ready, generation-live, non-dead, non-superseded check for entry/reuse paths.
pub fn entry_live(b: &Block) -> bool {
    tier0_chunk_live(b) && crate::cache_s1::block_entry_live(b, page_gens(), gen_wrapped())
}
/// Whether a `ShareOutcome::Stale` in `reused` should fall through locally rather than forcing `STEP`.
pub fn share_stale_fallthrough(b: &Block, fetch0_marked: bool, crosses: bool, fetch1_marked: bool, same_epoch: bool) -> bool {
    crate::cache_s1::share_stale_fallthrough(b, fetch0_marked, crosses, fetch1_marked, page_gens(), gen_wrapped(), same_epoch)
}
fn store_bump_gen(gpa: u64) {
    let header = store_header();
    let gw = unsafe { AtomicU64::from_ptr(&raw mut (*header).gen_wrapped) };
    let Some(generation) = page_gens().get((gpa >> 12) as usize) else {
        return;
    };
    control().unified.kills += 1;
    // U2, sequence D: a bump that wraps the low 16 bits (a guard stub of 65,536 bumps ago would compare equal again)
    // or saturates sets the latch before it installs the value; nothing is admitted or published until the VM-wide
    // flush asked for here has cleared it.
    if natemu_abi::shared::bump_latched(generation, gw) {
        control().unified.gen16_wraps += 1;
        unsafe { AtomicU64::from_ptr(&raw mut (*header).gen16_wraps) }.fetch_add(1, SeqCst);
        let vcpus = unsafe { (&raw const (*(STATE_VA as *const State)).vcpus).read_volatile() as usize };
        let me = vcpu();
        for v in 0..vcpus.min(MAX_VCPUS) {
            record_word(v, None).fetch_or(FLUSH, SeqCst);
            if v != me {
                kick(v);
            }
        }
    }
}
fn interp_l2(i: usize) -> *mut [u64; 2] {
    lookup_area::<[u64; 2]>(area::INTERP_L2).wrapping_add(i)
}
fn sys_l2_ptr() -> *mut [u64; 2] {
    lookup_area::<[u64; 2]>(area::SYS_L2)
}
fn remap_index(i: usize) -> *mut u64 {
    lookup_area::<u64>(area::REMAP_INDEX).wrapping_add(i)
}
fn remap_set_and_tag(rip: u64, context: u64) -> (usize, u32) {
    crate::cache_s1::remap_set_and_tag(rip, context)
}
fn remap_record(b: &Block, id: u32) {
    if b.flags & TIER0 != 0 {
        return;
    }
    let (set_idx, tag32) = remap_set_and_tag(b.rip, b.context);
    let base = set_idx * area::REMAP_INDEX_WAYS;
    let rec_limit = active_record_limit();
    let gw = gen_wrapped();
    let ways = unsafe { core::slice::from_raw_parts_mut(remap_index(base), area::REMAP_INDEX_WAYS) };
    crate::cache_s1::remap_record_in(
        ways,
        b.rip,
        b.context,
        tag32,
        id,
        rec_limit,
        block_by_id,
        page_gens(),
        gw,
    );
}
fn remap_check(rip: u64, context: u64, gpa0: u64) -> bool {
    let (set_idx, tag32) = remap_set_and_tag(rip, context);
    let base = set_idx * area::REMAP_INDEX_WAYS;
    let rec_limit = active_record_limit();
    let gw = gen_wrapped();
    let ways = unsafe { core::slice::from_raw_parts(remap_index(base), area::REMAP_INDEX_WAYS) };
    crate::cache_s1::remap_check_in(
        ways,
        rip,
        context,
        tag32,
        gpa0,
        rec_limit,
        block_by_id,
        page_gens(),
        gw,
    )
}
pub(crate) fn active_record_limit() -> u64 {
    store_record_limit()
}
/// S4a `STOP_TEST_FLUSH` handoff: clears retired origin record `id` inside the barrier stopped interval.
fn replace_retired_test_origin_id(id: u32) {
    let ptr = block_ptr_by_id(id);
    unsafe {
        ((*ptr).flags, (*ptr).rip, (*ptr).sites_count, (*ptr).state) =
            (0, 0, 0, area::BLOCK_UNREADY);
    }
}
/// The single-step block's record (zero, so holding no code, until the first step).
pub(crate) fn step_block() -> &'static Block {
    unsafe { &*lookup_area::<Block>(area::STEP_RECORD) }
}
/// Live cache block `id`, or the single-step slot's block when `id == u32::MAX`.
pub fn block_or_step(id: u32) -> &'static Block {
    if id == u32::MAX {
        step_block()
    } else {
        block_by_id(id)
    }
}
fn global<T>(offset: usize) -> *mut T {
    (area::GLOBAL_VA + offset as u64) as *mut T
}
/// Physical-page dependency, published before a guest page-table load. The host sees all prior
/// marks after the resident's I/O acknowledgement; no cache/shadow reset clears them, only a
/// host window that writes the page (every resident then flushes all translations).
/// Already-marked pages cost one load (see [`area::mark_table_page`] for the ordering argument).
pub fn table_read(gpa: u64) {
    let page = (gpa >> 12) as usize;
    if page < natemu_abi::execution::MAX_GUEST_PAGES {
        // SAFETY: TABLE_PAGES covers MAX_GUEST_PAGES bits in the live global area; the word is aligned.
        let word = unsafe { AtomicU64::from_ptr(global::<u64>(area::TABLE_PAGES).add(page / 64)) };
        area::mark_table_page(word, 1 << (page % 64));
    }
}
/// The word of the mask at global offset `at` (code or writable pages) holding `page`'s peer bits, and their shift.
fn mask(at: usize, page: usize) -> (&'static AtomicU64, u32) {
    let (word, shift) = area::mask_location(page);
    (
        unsafe { AtomicU64::from_ptr(global::<u64>(at).wrapping_add(word)) },
        shift,
    )
}
/// The vCPUs whose bits are set in mask at `shift` of mask word `w`.
fn peers(w: u64, shift: u32) -> CpuMask {
    area::mask_peers(w, shift)
}
/// The code-page mask word and shift of guest-physical `gpa`; `None` outside guest RAM.
fn code_page(gpa: u64) -> Option<(&'static AtomicU64, u32)> {
    let page = (gpa >> 12) as usize;
    (page < pages()).then(|| mask(area::CODE_PAGES, page))
}
/// This vCPU's summary of the mask at `mask` (`area::CODE_SUMMARY`, `area::WRITABLE_SUMMARY`).
fn summary(mask: usize) -> *mut u64 {
    lookup_area(if mask == area::CODE_PAGES {
        area::CODE_SUMMARY
    } else {
        area::WRITABLE_SUMMARY
    })
}
/// Sets this vCPU's bit of `page` in the mask at `mask_at`, noting its word in the summary.
fn set_own_ordered(mask_at: usize, page: usize, order: core::sync::atomic::Ordering) {
    let (m, shift) = mask(mask_at, page);
    m.fetch_or(u64::from(own()) << shift, order);
    unsafe {
        *summary(mask_at).add(page / MASK_PAGES_PER_WORD / 64) |=
            1 << (page / MASK_PAGES_PER_WORD % 64)
    };
}
fn set_own(mask_at: usize, page: usize) {
    set_own_ordered(mask_at, page, SeqCst);
}
/// Clears this vCPU's bits in the mask at `mask_at`: only in the words its summary names (only this vCPU sets its bits, so
/// no other word holds one; peers only clear them), and empties the summary. Its cost follows what was marked, not R:
/// zero summary words are only read, and a word whose load shows none of its bits (a peer cleared them) is not written.
fn clear_own(mask_at: usize) {
    let own = own_all();
    for k in 0..pages().div_ceil(MASK_PAGES_PER_WORD * 64) {
        let s = unsafe { summary(mask_at).add(k) };
        let mut bits = unsafe { s.read() };
        if bits == 0 {
            continue;
        }
        unsafe { s.write(0) };
        while bits != 0 {
            let w = unsafe {
                AtomicU64::from_ptr(
                    global::<u64>(mask_at).wrapping_add(k * 64 + bits.trailing_zeros() as usize),
                )
            };
            if w.load(SeqCst) & own != 0 {
                w.fetch_and(!own, SeqCst);
            }
            bits &= bits - 1;
        }
    }
}
/// vCPU `v`'s invalidation record: its `pending` word and `stale` word `i`.
fn record_word(v: usize, i: Option<usize>) -> &'static AtomicU64 {
    let r = global::<Record>(area::RECORDS).wrapping_add(v);
    unsafe {
        AtomicU64::from_ptr(match i {
            None => &raw mut (*r).pending,
            Some(i) => (&raw mut (*r).stale).cast::<u64>().wrapping_add(i),
        })
    }
}
/// vCPU `v`'s invalidation record's `summary` word `k`.
fn summary_word(v: usize, k: usize) -> &'static AtomicU64 {
    let r = global::<Record>(area::RECORDS).wrapping_add(v);
    unsafe { AtomicU64::from_ptr((&raw mut (*r).summary).cast::<u64>().wrapping_add(k)) }
}
/// vCPU `v`'s shadow-reset counter.
fn resets(v: usize) -> &'static AtomicU64 {
    unsafe { AtomicU64::from_ptr(global::<u64>(area::RESETS).wrapping_add(v)) }
}

fn interp_hash(linear: u64, key: u64) -> usize {
    let h = linear ^ key.rotate_left(47);
    (h.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (64 - area::INTERP_L2_ENTRIES.trailing_zeros()))
        as usize
}

/// Empties the cache: bump pointers, L1, lookup tables, block index, link records and this vCPU's code-page bits.
/// Called with no generated code live and the state banked.
pub fn reset() {
    // PCID stage 3: no slot's saved code TLB outlives a reset (a store flush, a VM-wide flush after a generation wrap).
    control().ctlb_gen += 1;
    // (No tail outlives its origin's record.)
    unsafe { (*lookup_area::<Block>(area::TAIL_RECORD)).flags = 0 };
    let (had_store_work, clear_pc_hints, now) = {
        let store_used = unsafe {
            let h = store_header();
            let t1_used = AtomicU64::from_ptr(&raw mut (*h).code_fill).load(SeqCst);
            let t0_used = if (*h).regions >= 2 && (*h).test_reserved == 0 {
                let valid_in_r =
                    crate::cache_s1::valid_region_chunks((*h).region_chunk_cap, store_byte_cap());
                let active_half = store_tier0_active_half();
                let (start_chunk, _) =
                    area::store::tier0_half_chunk_range((*h).regions, valid_in_r, active_half);
                AtomicU64::from_ptr(&raw mut (*h).tier0_code_fill)
                    .load(SeqCst)
                    .saturating_sub(start_chunk * area::store::CHUNK_BYTES)
            } else {
                0
            };
            t1_used.saturating_add(t0_used)
        };
        let c = control();
        let row_peak = c.store_code_used.max(c.store_tier0_used);
        // (Code: the store's allocator's cursor, so the peak spans its reclamations.)
        for (p, used) in c.peak.iter_mut().zip([store_used.max(row_peak), c.meta_used]) {
            *p = (*p).max(used);
        }
        let had_store_work = c.store_code_chunk != u64::MAX
            || c.store_tier0_chunk != u64::MAX
            || c.sys_rec_chunks_used != 0
            || c.l1_arena_used != 0;
        c.meta_used = area::FIRST_RECORD_OFFSET;
        c.store_row_end = c.store_regions * area::REGION_BYTES;
        c.store_code_chunk = u64::MAX;
        c.store_code_used = 0;
        c.store_code_end = 0;
        c.store_tier0_chunk = u64::MAX;
        c.store_tier0_used = 0;
        c.store_tier0_end = 0;
        c.store_seg = area::SegFill::default();
        c.store_rec_used = 0;
        c.store_rec_end = 0;
        c.store_tier0_rec_used = 0;
        c.store_tier0_rec_end = 0;
        c.store_sys_rec_used = 0;
        c.store_sys_rec_end = 0;
        c.sys_rec_chunks_used = 0;
        c.store_test_armed = 0;
        c.last_placed_id = 0;
        c.tier0_skip_id = 0;
        c.guard_stop_test[2] &= 0xffff_ffff;
        c.l1_arena_used = 0;
        c.oracle_ids_used = 0;
        let clear_pc_hints = c.pc_hints[0] != 0 || had_store_work;
        c.pc_hints[0] = 0;
        (c.epoch, c.global_epoch) = (c.epoch.max(1), c.global_epoch.max(1));
        c.page_epoch_seq = c.page_epoch_seq.max(1);
        c.page_global_epoch = c.page_global_epoch.max(1);
        for slot in &mut c.page_slot_epochs {
            *slot = (*slot).max(1);
        }
        (had_store_work, clear_pc_hints, c.l1_table as usize)
    };
    // Block IDs start again: every L1 table is emptied (`now` keeps its context; the others hold none).
    for t in 0..area::L1_TABLES {
        clear_l1(t);
    }
    clear_touched_page_l1_heads();
    {
        let c = control();
        for t in (0..area::L1_TABLES).filter(|&t| t != now) {
            (c.l1_contexts[t], c.l1_used[t]) = (area::NO_CONTEXT, 0);
        }
    }
    for k in 1..area::DISPATCH_SLOTS {
        let clear_slot = {
            let c = control();
            if c.slot_contexts[k] != area::NO_CONTEXT {
                c.slot_contexts[k] = area::NO_CONTEXT;
                true
            } else {
                false
            }
        };
        if clear_slot {
            write_slot(k, None);
        }
    }
    // (D10: no slot is bound here. This reset may be a barrier's local part, before the reclamation that empties the
    // VM-wide slot numbers: a claim now would be of the old numbering. [`select_l1`] binds the current table's again
    // at the next lookup, which comes after the barrier.)
    {
        let c = control();
        c.l1_slots = [0; area::L1_TABLES];
        c.slots_full = 0;
    }
    {
        let c = control();
        if c.interp_entries != 0 {
            unsafe { ptr::write_bytes(lookup_area::<u8>(area::INTERP_L2), 0, area::INTERP_L2_ENTRIES * 16) };
            c.interp_entries = 0;
        }
        let sys_l2_bytes = unsafe {
            core::slice::from_raw_parts_mut(
                lookup_area::<u8>(area::SYS_L2),
                area::SYS_L2_ENTRIES * 16,
            )
        };
        crate::cache_s1::reset_sys_l2(c, sys_l2_bytes);
    }
    l1_filter_clear_all();
    ctlb_clear();
    gtlb_clear();
    control().guard_dead_stub = 0;
    control().shadow_entry_kind = 0;
    {
        let c = control();
        c.link_queue = [[0; 5]; area::LINK_QUEUE];
        c.link_queue_live = 0;
        c.forward_queue = [[0; 4]; area::FORWARD_QUEUE];
        c.forward_queue_next = 0;
        c.forward_queue_live = 0;
    }
    if control().tier0_k != 0 && control().tier0_k != u32::MAX {
        unsafe { ptr::write_bytes(lookup_area::<u8>(area::TIER0_COUNTS), 0, area::TIER0_COUNTS_BYTES) };
    }
    crate::study::clear_all_evicts();
    {
        let c = control();
        if c.checked_any != 0 {
            unsafe { ptr::write_bytes(lookup_area::<u8>(area::CHECKED_AT), 0, area::CHECKED_ENTRIES * 16) };
            c.checked_any = 0;
        }
        if c.entered_any != 0 {
            unsafe { ptr::write_bytes(lookup_area::<u8>(area::ENTERED_AT), 0, area::ENTERED_ENTRIES * 32) };
            c.entered_any = 0;
        }
    }
    // (U7: the hints at every reset: [`template`] follows an entry to its record, and a record number of an earlier
    // epoch names whatever the store placed there since.)
    unsafe { ptr::write_bytes(lookup_area::<u8>(area::HINTS), 0, area::HINT_ENTRIES * 4) };
    if clear_pc_hints {
        unsafe { ptr::write_bytes(lookup_area::<u8>(area::PC_HINTS_TABLE), 0, area::PC_HINTS_SETS * area::PC_HINTS_WAYS * 4) };
    }
    if had_store_work {
        unsafe { ptr::write_bytes(lookup_area::<u8>(area::REMAP_INDEX), 0, area::REMAP_INDEX_ENTRIES * 8) };
    }
    // The reverse map's heads: only pages this vCPU marked (its code summary) can hold one.
    clear_touched_page_l1_heads();
    lin_clear(true);
    clear_own(area::CODE_PAGES);
}
fn clear_touched_page_l1_heads() {
    for k in 0..pages().div_ceil(MASK_PAGES_PER_WORD * 64) {
        let mut bits = unsafe { summary(area::CODE_PAGES).add(k).read() };
        while bits != 0 {
            let first = MASK_PAGES_PER_WORD * (64 * k + bits.trailing_zeros() as usize);
            unsafe { ptr::write_bytes(head(first), 0, MASK_PAGES_PER_WORD) };
            bits &= bits - 1;
        }
    }
}
/// The frame-to-L1 reverse map's head of guest-physical page `page` ([`area::PAGE_L1_HEADS`]).
fn head(page: usize) -> *mut u32 {
    lookup_area::<u32>(area::PAGE_L1_HEADS).wrapping_add(page)
}
/// U2 piece L: the head of `key`'s linear chain ([`area::LIN_LOCAL`]; `global`: [`area::LIN_GLOBAL`]).
fn lin_head(global: bool, key: u64) -> *mut u64 {
    lookup_area::<u64>(if global { area::LIN_GLOBAL } else { area::LIN_LOCAL }).wrapping_add(area::lin_bucket(key))
}
/// U2 piece L: the epoch a linear head is of: [`Control::epoch`] for non-global chains (`tlb(false)` empties them by
/// moving it), [`Control::global_epoch`] for global ones (`tlb(true)` moves it; 32-bit wraps clear `LIN_GLOBAL`).
fn lin_epoch(global: bool) -> u64 {
    let c = control();
    if global { c.global_epoch } else { c.epoch }
}
/// U2 piece L: empties every linear chain (`global` only: the global ones; the others go with the TLB epoch).
fn lin_clear(local_too: bool) {
    unsafe {
        ptr::write_bytes(lookup_area::<u64>(area::LIN_GLOBAL), 0, area::LIN_BUCKETS);
        if local_too {
            ptr::write_bytes(lookup_area::<u64>(area::LIN_LOCAL), 0, area::LIN_BUCKETS);
        }
    }
}
/// U2 piece L: puts L1 entry `(t, slot)` (tagged `rip`, holding `id`) on its linear chains.
fn lin_add(t: usize, slot: usize, id: u32, rip: u64, guest_bytes: u32, global: bool, large: bool) {
    let arena = unsafe { core::slice::from_raw_parts_mut(l1_arena_item(0), area::L1_ARENA_ITEMS) };
    let epoch = lin_epoch(global);
    for key in crate::cache_s1::lin_keys(rip, guest_bytes, large).into_iter().flatten() {
        let at = lin_head(global, key);
        let (mut h, mut used) = (unsafe { at.read() }, control().l1_arena_used);
        crate::cache_s1::lin_push(&mut h, epoch, arena, &mut used, t, slot, id);
        control().l1_arena_used = used;
        unsafe { at.write(h) };
    }
}
fn l1_arena_item(idx: usize) -> *mut area::L1FrameItem {
    lookup_area::<area::L1FrameItem>(area::L1_ARENA).wrapping_add(idx)
}
/// Slot `i` of L1 table `t`'s owner: the block it enters, number + 1 (0: empty), and the flags [`area::L1_FLAGS`]
/// ([`area::L1_LISTED`]; [`area::L1_NEXT`] in way 0's word only): every raw read of it masks or keeps them.
fn l1_owner(t: usize, i: usize) -> *mut u32 {
    lookup_area::<u32>(area::L1_OWNERS).wrapping_add(t * area::L1_ENTRIES + i)
}
/// The block slot `i` of L1 table `t` enters, number + 1 (0: empty).
fn l1_block(t: usize, i: usize) -> u32 {
    unsafe { l1_owner(t, i).read() & area::L1_ID_MASK }
}
/// Slot `k` of L1 table `t`'s list ([`area::L1_LISTS`]).
fn l1_list(t: usize, k: usize) -> *mut u32 {
    lookup_area::<u32>(area::L1_LISTS).wrapping_add(t * area::L1_ENTRIES + k)
}
/// Data tables: the dispatcher reads its tables as data ([`area::DL1`]). An empty
/// entry's target is the dispatcher's miss: [`area::DL1_EMPTY`] passes the computed exit's canonical check (it compares bits
/// 63 and 47 only), so a guest jump to that very address matches the marker and must miss like any other (review, defect 1).
fn dl1(t: usize, i: usize) -> *mut [u64; 2] {
    lookup_area::<[u64; 2]>(area::DL1).wrapping_add(t * area::L1_ENTRIES + i)
}
/// Publish through the resident-only lookup alias. EL0 sees these two tags read-only. The
/// target word never changes; a coincidental tag match and an ordinary miss reach the same gate.
pub fn publish_segment_view(view: [u64; 2]) {
    for (slot, tag) in area::SEGMENT_SLOTS.into_iter().zip(view) {
        let word = dl1(area::SEGMENT_TABLE, slot).cast::<u64>();
        unsafe {
            if word.read() != tag {
                word.write(tag);
            }
        }
    }
}
/// Empties slot `i` of L1 table `t` (it stays on its table's list if it was, and keeps the set's next-victim bit; clears ID,
/// `L1_GLOBAL`, and `L1_LARGE`).
fn empty_l1(t: usize, i: usize) {
    if area::segment_slot(t, i) {
        return; // permanently unowned, even when a context clear scans the complete table
    }
    unsafe { l1_owner(t, i).write(l1_owner(t, i).read() & area::L1_META_FLAGS) };
    unsafe { dl1(t, i).write([area::DL1_EMPTY, exec_code_va() + area::DISPATCH_MISS as u64]) };
}
/// Empties every entry of L1 table `t` and its list using the table's private dirty-group bitmap.
fn clear_l1(t: usize) {
    let miss_va = exec_code_va() + area::DISPATCH_MISS as u64;
    let clear_table = {
        let c = control();
        c.l1_listed[t] = 0;
        let bit = 1u64 << t;
        let dirty = c.l1_dirty_any & bit != 0;
        if dirty {
            c.l1_dirty_any &= !bit;
        }
        dirty
    };
    if clear_table {
        for w in 0..area::L1_DIRTY_WORDS {
            let mut bits = {
                let c = control();
                let bits = c.l1_dirty[t][w];
                if bits != 0 {
                    c.l1_dirty[t][w] = 0;
                }
                bits
            };
            while bits != 0 {
                let b = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let base = ((w << 6) | b) << area::L1_DIRTY_SHIFT;
                unsafe { ptr::write_bytes(l1_owner(t, base), 0, area::L1_DIRTY_GROUP) };
                if t == area::SEGMENT_TABLE && base == 0 {
                    for i in 0..area::L1_DIRTY_GROUP {
                        if !area::segment_slot(t, i) {
                            unsafe { dl1(t, i).write([area::DL1_EMPTY, miss_va]) };
                        }
                    }
                } else {
                    for i in base..base + area::L1_DIRTY_GROUP {
                        unsafe { dl1(t, i).write([area::DL1_EMPTY, miss_va]) };
                    }
                }
            }
        }
    }
    #[cfg(feature = "link-check")]
    {
        if control().l1_dirty[t] != [0; area::L1_DIRTY_WORDS] {
            crate::execution::halt_native([line!() as u64, t as u64, 0], natemu_abi::execution::stop::LINK_CHECK);
        }
        for i in 0..area::L1_ENTRIES {
            if area::segment_slot(t, i) {
                continue;
            }
            if unsafe { l1_owner(t, i).read() } != 0 || unsafe { dl1(t, i).read() } != [area::DL1_EMPTY, miss_va] {
                crate::execution::halt_native([line!() as u64, t as u64, i as u64], natemu_abi::execution::stop::LINK_CHECK);
            }
        }
    }
}
/// Code-area offset of dispatcher slot `k` ([`area::DISPATCH`]; slot 0 is the dispatcher itself).
fn slot_at(k: usize) -> u64 {
    (area::DISPATCH + k * area::DISPATCH_SLOT_BYTES) as u64
}
/// Fills the code area's head once, before any block runs: the dispatcher's code (slot 0, whose hash words the bound
/// slots copy and which falls through to the miss) and every other slot unbound (`b` to the miss). False if the dispatcher is
/// not of that form.
pub fn fill_head(dispatcher: &[u8]) -> bool {
    {
        let c = control();
        c.store_row_end = c.store_regions * area::REGION_BYTES;
        c.store_code_chunk = u64::MAX;
        c.store_tier0_chunk = u64::MAX;
    }
    unsafe {
        copy_record(
            (head_write_va() + area::DISPATCH as u64) as *mut u8,
            dispatcher.as_ptr(),
            dispatcher.len(),
        )
    };
    // The dispatcher's form: the hash of the set index ([`area::L1_HASH_WORDS`], [`area::l1_set_of`]), two `nop`s, the
    // miss's `svc`.
    let form = (0..2).all(|k| word(slot_at(0) + 4 * k as u64) == area::L1_HASH_WORDS[k])
        && (2..4).all(|k| word(slot_at(0) + 4 * k) == 0xd503_201f)
        && dispatcher.len() == 20;
    {
        let c = control();
        for k in 1..area::DISPATCH_SLOTS {
            let mut words = [0u32; area::DISPATCH_SLOT_BYTES / 4];
            words[0] = branch(slot_at(k), area::DISPATCH_MISS as u64);
            unsafe {
                copy_record(
                    (head_write_va() + slot_at(k)) as *mut u8,
                    words.as_ptr().cast(),
                    area::DISPATCH_SLOT_BYTES,
                )
            };
            c.slot_contexts[k] = area::NO_CONTEXT;
        }
        (c.slot_contexts[0], c.l1_slots) = (area::NO_CONTEXT, [0; area::L1_TABLES]);
    }
    // (Frame-keyed plan 8.2: the guard stubs' miss, the dispatcher's own `svc` word copied to slot 0's unused words.)
    unsafe {
        ((head_write_va() + area::GUARD_MISS as u64) as *mut u32).write(word(area::DISPATCH_MISS as u64))
    };
    let miss_va = exec_code_va() + area::DISPATCH_MISS as u64;
    for t in 0..area::L1_TABLES {
        for i in 0..area::L1_ENTRIES {
            let tag = if area::segment_slot(t, i) { 0 } else { area::DL1_EMPTY };
            unsafe { dl1(t, i).write([tag, miss_va]) };
        }
    }
    {
        let c = control();
        c.l1_dirty_any = 0;
        c.l1_dirty = [[0; area::L1_DIRTY_WORDS]; area::L1_TABLES];
        c.gtlb_dirty = [0; area::GTLB_DIRTY_WORDS];
        c.gtlb_any = 0;
        c.link_queue_live = 0;
        c.forward_queue_live = 0;
    }
    synchronize_head(area::DISPATCH as u64, area::DISPATCH_BYTES);
    // U6: all ones, as the host left it: a vCPU starts away (it may wait long for its mailbox or a SIPI), and the
    // gate stamps it, and completes the store, before its first `eret`.
    synced_away();
    control().synced_ptr = synced_own() as *const AtomicU64 as u64;
    control().l1_table == 0 && form
}
/// Perf chunk 12: slot `k` names L1 table `t` (the dispatcher's words with its own `adrp`), or misses (`None`).
fn write_slot(k: usize, t: Option<usize>) {
    let at = slot_at(k);
    let mut words = [0u32; area::DISPATCH_SLOT_BYTES / 4];
    match t {
        None => words[0] = branch(at, area::DISPATCH_MISS as u64),
        Some(t) => {
            // The tables of `t`'s class lie a whole number of pages from x28, after its 2 MiB or before it
            // ([`area::dl1_after`]): `add x2, x28, #pages, lsl #12`, or `sub`.
            let va = control().guest_state_va;
            let page = (va >> 12 & 511) as u32;
            // (One data table's pages.)
            const TABLE_PAGES: u32 = (area::L1_ENTRIES * 16 / 4096) as u32;
            let reach = |after: u32, before: u32| {
                (if area::dl1_after(va) { 0x9140_0000 | (512 - page + after) << 10 } else { 0xd140_0000 | (page + before) << 10 }) | 28 << 5 | 2
            };
            let miss = |k: usize| 0xb500_0001 | ((area::DISPATCH_MISS as u64).wrapping_sub(at + 4 * k as u64) as u32 >> 2 & 0x7_ffff) << 5;
            // Data tables: the hash of the set index (slot 0's two words, [`area::L1_HASH_WORDS`]: `eor x1, x0, x0, lsr
            // #15; eor x1, x1, x0, lsr #30`); `add x2, x28, #table` (independent of the hash); `bfi x2, x1, #5, #15`
            // (the set's address: the table's base is 1 MiB-aligned, [`area::L1_SET_INSERT`]); `ldr x1, [x2]; eor x1,
            // x1, x0; cbnz x1, way 1; ldr x1, [x2, #8]; br x1; way 1: ldr x1, [x2, #16]; eor x1, x1, x0; cbnz x1, miss;
            // ldr x1, [x2, #24]; br x1`.
            const _: () = assert!(TABLE_PAGES as usize * 4096 == 1 << (area::L1_SET_BITS + 5));
            words[..14].copy_from_slice(&[
                area::L1_HASH_WORDS[0],
                area::L1_HASH_WORDS[1],
                {
                    let k = (t % area::L1_SPACE_TABLES) as u32;
                    reach(TABLE_PAGES * k, 512 - TABLE_PAGES * k)
                },
                area::L1_SET_INSERT,
                0xf940_0041,
                0xca00_0021,
                0xb500_0061,
                0xf940_0441,
                0xd61f_0020,
                0xf940_0841,
                0xca00_0021,
                miss(11),
                0xf940_0c41,
                0xd61f_0020,
            ]);
        }
    }
    unsafe {
        copy_record(
            (head_write_va() + at) as *mut u8,
            words.as_ptr().cast(),
            size_of_val(&words),
        )
    };
    synchronize_head(at, size_of_val(&words));
    control().slot_writes += 1;
}
/// D10: the VM-wide dispatcher slots' contexts (`store::Header::slot_contexts`).
fn vm_slots() -> &'static [AtomicU64] {
    unsafe {
        core::slice::from_raw_parts(
            (&raw const (*store_header()).slot_contexts).cast::<AtomicU64>(),
            area::DISPATCH_SLOTS,
        )
    }
}
/// D10: `context`'s VM-wide dispatcher slot, claimed if it has none ([`crate::cache_s1::claim_slot`]); 0: none is free.
fn vm_slot(context: u64) -> usize {
    crate::cache_s1::claim_slot(vm_slots(), context)
}
/// Perf chunk 12: table `t` now holds `context`'s entries: its slot (bound before, else a free one; none free: 0, its
/// blocks exit to the miss) names `t`.
fn bind_slot(t: usize, context: u64) {
    // D10: the slot's number is the VM's ([`vm_slot`]); which table it names here is this vCPU's.
    let k = if control().slots_full != 0 { 0 } else { vm_slot(context) };
    {
        let c = control();
        if k != 0 {
            #[cfg(feature = "link-check")]
            if c.slot_contexts[k] != area::NO_CONTEXT && c.slot_contexts[k] != context {
                crate::execution::halt_native(
                    [k as u64, c.slot_contexts[k], context],
                    natemu_abi::execution::stop::LINK_CHECK,
                );
            }
            c.slot_contexts[k] = context;
        } else {
            c.slots_full = 1;
        }
    }
    if k != 0 {
        write_slot(k, Some(t));
        // No other table names it any more (a context holds one table).
        let c = control();
        for other in (0..area::L1_TABLES).filter(|&o| o != t) {
            if c.l1_slots[other] == k as u64 {
                c.l1_slots[other] = 0;
            }
        }
    }
    control().l1_slots[t] = k as u64;
}
/// Perf chunk 12: the head offset a computed exit of a block of `context` placed now branches to (in the head alias of
/// its own region, [`area::head_at`]): the slot of `context` in the current table if bound there, else its VM-wide
/// slot via [`vm_slot`] (unbound slots on a vCPU's head branch to `DISPATCH_MISS` until `select_l1` binds a table),
/// else `DISPATCH_MISS` when all slots are full.
pub fn dispatcher_for(context: u64) -> u64 {
    let c = control();
    let t = c.l1_table as usize;
    match c.l1_slots[t] as usize {
        k if k != 0 && c.l1_contexts[t] == context && c.slot_contexts[k] == context => slot_at(k),
        _ => match vm_slot(context) {
            0 => area::DISPATCH_MISS as u64,
            k => slot_at(k),
        },
    }
}

/// L1 is keyed by RIP alone, so each table holds entries of one context, and a block's computed exit probes the table of
/// its own context through its context's dispatcher slot (perf chunk 12; [`area::DISPATCH`]): a block runs only in its
/// context, so no block is entered from L1 under another context than its own, and a change of context switches tables
/// with no code written (before, the one dispatcher's `adr` was rewritten at every change, about 90 ns). A context
/// with no table takes the least recently left one, cleared first: the old context's slot then misses (its blocks exit
/// to the resident until it takes a table again) and the new one's names the table. Every table's entries are kept as
/// exact as the current one's: a TLB flush, an invalidation or a reset reaches them all. A context takes only a table of
/// its privilege class ([`area::l1_user_table`]): each shadow space maps only its class's tables, so a slot's table is
/// always mapped where its blocks run and user code can read no supervisor context's entries.
pub fn select_l1(context: u64) {
    let (existing, evict_table, evict_slot) = {
        let c = control();
        let now = c.l1_table as usize;
        if c.l1_contexts[now] == context {
            // (D10: its slot went with the last reset, [`reset`].)
            if c.l1_slots[now] == 0 && c.slots_full == 0 {
                c.slot_rebinds += 1;
                bind_slot(now, context);
            }
            return;
        }
        c.l1_switches += 1;
        c.l1_used[now] = c.l1_switches;
        if let Some(t) = (0..area::L1_TABLES).find(|&t| c.l1_contexts[t] == context) {
            // (Review M2: a table that kept its context through a reset lost its slot with it, and is bound again here
            // as on the path above. Otherwise the context's computed exits miss for the rest of the epoch, and every
            // block placed for it meanwhile bakes the miss in for every vCPU that adopts it.)
            if c.l1_slots[t] == 0 && c.slots_full == 0 {
                c.slot_rebinds += 1;
                bind_slot(t, context);
            }
            (Some(t), 0, 0)
        } else {
            let user = context & 3 == 3;
            let t = (0..area::L1_TABLES)
                .filter(|&t| area::l1_user_table(t) == user)
                .min_by_key(|&t| c.l1_used[t])
                .unwrap_or(0);
            (None, t, c.l1_slots[t] as usize)
        }
    };
    let t = match existing {
        Some(t) => t,
        None => {
            let p = crate::perf::enter(crate::perf::L1);
            // Before the table changes hands: the old context's blocks reach no entry of the new one.
            if evict_slot != 0 {
                write_slot(evict_slot, None);
            }
            clear_l1(evict_table);
            {
                let c = control();
                c.l1_contexts[evict_table] = context;
                c.l1_clears += 1;
            }
            bind_slot(evict_table, context);
            crate::perf::leave(p);
            evict_table
        }
    };
    control().l1_table = t as u64;
}
/// The guest-physical pages of `source_gpa` that hold `L1_ARENA` items for an L1 entry: each distinct one
/// below the VM's page count.
fn arena_pages(source_gpa: [u64; 2], pages_cap: usize) -> [Option<usize>; 2] {
    let page = |g: u64| (g != u64::MAX && ((g >> 12) as usize) < pages_cap).then_some((g >> 12) as usize);
    let (a, b) = (page(source_gpa[0]), page(source_gpa[1]));
    [a, b.filter(|&q| a != Some(q))]
}
/// The L1 arena's capacity in items: all of it, or less for a test (`Control::l1_arena_cap`).
fn l1_arena_cap() -> u64 {
    match control().l1_arena_cap {
        0 => area::L1_ARENA_ITEMS as u64,
        cap => cap.min(area::L1_ARENA_ITEMS as u64),
    }
}
/// Rebuilds `L1_ARENA` from the live L1 entries of every table, so that items of entries since overwritten (most of a
/// full arena) are dropped without emptying the tables. False, with nothing changed, when the live entries' items and
/// `need` more would not fit: the caller clears the tables instead.
fn compact_l1_arena(need: u64) -> bool {
    let pages_cap = pages();
    let live = |t: usize, i: usize| (!area::segment_slot(t, i)).then(|| l1_block(t, i)).filter(|&id| id != 0);
    // U2 piece L: a body entry's linear items (its tag, the bits of its owner word, its block's length); an entry
    // that enters a guard stub has none ([`fill_l1`]). (U7: a global entry is known by `L1_GLOBAL`, a non-global one
    // by `L1_LISTED`, which a stub entry may hold from its slot's earlier occupant.)
    let linear = |t: usize, i: usize, id: u32| {
        let o = unsafe { l1_owner(t, i).read() };
        let [tag, target] = unsafe { dl1(t, i).read() };
        let b = block_by_id(id);
        let stub = b.flags & GUARDED != 0 && target == block_guard_entry(code_of(b));
        (o & (area::L1_LISTED | area::L1_GLOBAL) != 0 && !stub)
            .then(|| (tag, b.guest_bytes, o & area::L1_GLOBAL != 0, o & area::L1_LARGE != 0))
    };
    let mut total = need;
    for t in 0..area::L1_TABLES {
        for i in 0..area::L1_ENTRIES {
            if let Some(id) = live(t, i) {
                total += arena_pages(block_by_id(id).source_gpa, pages_cap).iter().flatten().count() as u64;
                if let Some((tag, bytes, _, large)) = linear(t, i, id) {
                    total += crate::cache_s1::lin_keys(tag, bytes, large).iter().flatten().count() as u64;
                }
            }
        }
    }
    if total > l1_arena_cap() {
        return false;
    }
    clear_touched_page_l1_heads();
    lin_clear(true);
    // (U3: the code TLB's items go with the arena, so its entries go too: a stub misses once and is filled again.)
    ctlb_clear_all();
    let arena = unsafe { core::slice::from_raw_parts_mut(l1_arena_item(0), area::L1_ARENA_ITEMS) };
    let mut used = 0u64;
    for t in 0..area::L1_TABLES {
        for i in 0..area::L1_ENTRIES {
            let Some(id) = live(t, i) else { continue };
            for page in arena_pages(block_by_id(id).source_gpa, pages_cap).into_iter().flatten() {
                let mut h = unsafe { head(page).read() };
                crate::cache_s1::l1_arena_push(&mut h, arena, &mut used, t, i, id);
                unsafe { head(page).write(h) };
            }
            control().l1_arena_used = used;
            if let Some((tag, bytes, global, large)) = linear(t, i, id) {
                lin_add(t, i, id, tag, bytes, global, large);
            }
            used = control().l1_arena_used;
        }
    }
    control().l1_arena_used = used;
    true
}
/// Enters block `id` for `rip` in the dispatcher's L1 table if the block's context is the table's ([`select_l1`] ran for
/// it before the lookup that found it), recording `L1_GLOBAL`/`L1_LARGE` and updating `L1_PAGES`/`L1_GLOBAL_PAGES`.
pub fn fill_l1(rip: u64, id: u32, walked: u32) {
    assert!(id != 0 && id != area::L1_ID_MASK);
    if is_superseded_id(id) {
        return;
    }
    // U2 (rung 2): every fill is of the record `admit` just admitted (ready, live by generations read after this
    // vCPU's marks, the marks kept), with no drain of this vCPU's invalidations since.
    #[cfg(feature = "link-check")]
    {
        let c = control();
        let b = block_by_id(id);
        if c.admitted_id != u64::from(id)
            || c.admitted_serial != c.drain_serial
            || state_acquire(b) & (BLOCK_READY | BLOCK_DEAD) != BLOCK_READY
            || !b.source_gpa.iter().all(|&g| g == u64::MAX || marked(g))
        {
            crate::execution::halt_native(
                [u64::from(id), c.admitted_id, c.admitted_serial ^ c.drain_serial],
                natemu_abi::execution::stop::LINK_CHECK,
            );
        }
    }
    // U6 (u6-locks): decided before anything of the table is read, since a period's start clears the user tables.
    // (The rule is asked at every fill, a supervisor block's too: a vCPU whose user code no longer misses would
    // otherwise never learn that its period began.)
    let direct = {
        let low = low_cr3();
        let f = block_by_id(id).flags;
        low && f & GUARDED != 0 && f & (PIC | TRANSLATION | INSTANCE) == 0 && !area::guard_global(rip)
    };
    let (context, flags, guest_bytes, source_gpa, entry, guard_va) = {
        let b = block_by_id(id);
        assert!(b.flags & area::BLOCK_UNUSED_FLAGS == 0);
        ctlb_fill(b, rip, walked);
        let code_blk = code_of(b);
        (
            b.context,
            b.flags,
            b.guest_bytes,
            b.source_gpa,
            // (U6: a global page's guarded block is entered at its body, as an unguarded global block is: this
            // entry is listed and emptied as global entries are, and only direct links use the stub.)
            // (U6: a guarded position-independent translation's at its stub, which takes the page from x0.)
            // (U6, u6-locks: an absolute user guarded block's at its body too in a low-CR3 period: listed and
            // emptied as an unguarded block's entry, in this vCPU's own table.)
            if b.flags & GUARDED != 0 && (area::guard_global(b.rip) || direct) {
                block_entry(code_blk)
            } else if b.flags & (GUARDED | PIC) == GUARDED | PIC {
                block_guard_entry(code_blk)
            } else {
                block_full_entry(code_blk)
            },
            block_guard_entry(code_blk),
        )
    };
    let t = control().l1_table as usize;
    // (PIC study test [`PIC_TEST_SVC`]: none, so every computed exit and checked link enters the resident, which then
    // enters blocks in a tail after their links are made.)
    if control().l1_contexts[t] != context || control().pic_test == PIC_TEST_SVC {
        #[cfg(feature = "dispatch-study")]
        {
            control().l1_counts[area::L1_SKIPPED] += 1;
        }
        return;
    }
    let guarded_incoming = flags & GUARDED != 0 && entry == guard_va;
    let global_bit = if !guarded_incoming && walked & WALK_GLOBAL != 0 {
        area::L1_GLOBAL
    } else {
        0
    };
    let large_bit = if walked & WALK_LARGE != 0 {
        area::L1_LARGE
    } else {
        0
    };
    let (w0, w1) = area::l1_slots_of(rip);
    let pick_slot = |t: usize| {
        let (o0, o1) = unsafe { (l1_owner(t, w0).read(), l1_owner(t, w1).read()) };
        let tags = unsafe { [dl1(t, w0).read()[0], dl1(t, w1).read()[0]] };
        let f = match tags.iter().position(|&tag| tag == rip) {
            Some(way) if !(way == 1 && area::segment_slot(t, w1)) => {
                area::L1Fill { way, there: true, victim: false }
            }
            _ => area::l1_fill_set(t, w1, o0, o1, area::L1_ID_MASK),
        };
        (o0, o1, f)
    };
    let (mut o0, mut o1, mut f) = pick_slot(t);
    let old_id = [o0, o1][f.way] & area::L1_ID_MASK;
    // U2 piece L: the entry's linear items, unless its slot holds them already (the same block under the same tag and
    // leaf bits). An entry that enters a guard stub has none: INVLPG empties its code-TLB slot, found by the address.
    // (U7: a global entry is not on its table's list, and its slot's `L1_LISTED` is an earlier occupant's: its own
    // bits are `L1_GLOBAL` and `L1_LARGE` alone.)
    let lin_mask = area::L1_GLOBAL | area::L1_LARGE | if global_bit == 0 { area::L1_LISTED } else { 0 };
    let lin_bits = global_bit | large_bit | if global_bit == 0 { area::L1_LISTED } else { 0 };
    // (U6, u6-locks: nor does a slot that holds this block's stub entry: its `L1_LISTED` may be an earlier
    // occupant's, and a body entry without its own items would outlive an INVLPG of its page.)
    let old_target = unsafe { dl1(t, [w0, w1][f.way]).read()[1] };
    let lin_fresh = !guarded_incoming
        && !(f.there
            && old_id == id
            && old_target == entry
            && [o0, o1][f.way] & lin_mask == lin_bits);
    let lin_need = if lin_fresh {
        crate::cache_s1::lin_keys(rip, guest_bytes, large_bit != 0).iter().flatten().count() as u64
    } else {
        0
    };
    if !(f.there && old_id == id) || lin_need != 0 {
        let frames = !(f.there && old_id == id);
        if frames && block_by_id(id).owner != vcpu() as u32 {
            // (First by this vCPU, or a refill: the block's own word says, set once a vCPU.)
            let adopters = unsafe { AtomicU64::from_ptr(&raw mut (*block_ptr_by_id(id)).adopters) };
            let bit = 1u64 << vcpu();
            if adopters.load(Acquire) & bit != 0 {
                control().unified.adoption_refills += 1;
            } else {
                adopters.fetch_or(bit, SeqCst);
                control().unified.adoptions += 1;
                // U6: this vCPU's remap index learns a peer's block once, here, as it learns its own at publication.
                if flags & (TIER0 | TRANSLATION | area::INTERPRETED | STEP) == 0 {
                    remap_record(block_by_id(id), id);
                }
                // U7: and its hint table, as at publication: a peer's absolute template is not found by a probe.
                if flags & (TIER0 | RELOCATABLE | TRANSLATION) == RELOCATABLE {
                    unsafe { hint(source_gpa[0], rip, context).write(id) };
                }
            }
        }
        let pages_cap = pages();
        let p0 = source_gpa[0];
        let p1 = source_gpa[1];
        let mut need = lin_need;
        let frame_items = |frames: bool| {
            let has0 = frames && p0 != u64::MAX && ((p0 >> 12) as usize) < pages_cap;
            let has1 = frames
                && p1 != u64::MAX
                && ((p1 >> 12) as usize) < pages_cap
                && (!has0 || (p1 >> 12) != (p0 >> 12));
            (has0, has1)
        };
        let (mut has0, mut has1) = frame_items(frames);
        if has0 {
            need += 1;
        }
        if has1 {
            need += 1;
        }
        if need > 0 {
            // A full arena holds mostly items of entries since overwritten: rebuild it from the live entries first
            // (S4a perf plan, L1 arena), and clear the tables only when even those do not fit.
            if control().l1_arena_used + need > l1_arena_cap()
                && !compact_l1_arena(need)
            {
                for tbl in 0..area::L1_TABLES {
                    clear_l1(tbl);
                }
                l1_filter_clear_all();
                crate::study::clear_all_evicts();
                clear_touched_page_l1_heads();
                lin_clear(true);
                ctlb_clear_all();
                let c = control();
                c.l1_arena_used = 0;
                c.l1_arena_resets += 1;
                (o0, o1, f) = pick_slot(t);
                // (Review S1: every chain is gone, this entry's too: it is written as a new one, so it gets its frame
                // items again even when only its leaf bits had changed. Without them no kill of its frames would ever
                // drain it.)
                (has0, has1) = frame_items(true);
            }
            let slot_idx = [w0, w1][f.way];
            let arena = unsafe {
                core::slice::from_raw_parts_mut(l1_arena_item(0), area::L1_ARENA_ITEMS)
            };
            let mut add_page = |gpa: u64| {
                let page = (gpa >> 12) as usize;
                let mut h = unsafe { head(page).read() };
                let mut used = control().l1_arena_used;
                crate::cache_s1::l1_arena_push(&mut h, arena, &mut used, t, slot_idx, id);
                control().l1_arena_used = used;
                unsafe {
                    head(page).write(h);
                    *summary(area::CODE_PAGES).add(page / MASK_PAGES_PER_WORD / 64) |=
                        1 << (page / MASK_PAGES_PER_WORD % 64);
                }
            };
            if has0 {
                add_page(p0);
            }
            if has1 {
                add_page(p1);
            }
        }
    }
    let i = [w0, w1][f.way];
    #[cfg(feature = "dispatch-study")]
    if f.victim {
        control().l1_counts[area::L1_EVICTED] += 1;
    }
    #[cfg(feature = "perf")]
    if f.victim && (unsafe { dl1(t, i).read()[0] } ^ rip) & area::L1_SET_MASK != 0 {
        control().l1_counts[area::L1_NEW_CONFLICT] += 1;
    }
    let flip = if f.victim { area::L1_NEXT } else { 0 };
    let old_listed = [o0, o1][f.way] & area::L1_LISTED;
    if !guarded_incoming {
        l1_filter_mark(global_bit != 0, large_bit != 0, rip, guest_bytes);
    }
    // U7 (u7-cr3): the list is the set a CR3 load empties: the entries that enter a non-global body. A global entry
    // survives CR3 loads (SDM Vol.3 4.10.4.1) and is found for INVLPG by its linear chain, so it is not listed: a CR3
    // load then walks what was filled since the last one, not every kernel entry of every table.
    let listed = if !guarded_incoming && global_bit == 0 {
        if old_listed == 0 {
            let c = control();
            unsafe { l1_list(t, c.l1_listed[t] as usize).write(i as u32) };
            c.l1_listed[t] += 1;
        }
        area::L1_LISTED
    } else {
        // Preserve `L1_LISTED` if overwriting an already-listed slot until `tlb(false)` removes it from `L1_LISTS[t]`.
        old_listed
    };
    let owner_word = listed | global_bit | large_bit | id;
    if f.way == 0 {
        unsafe { l1_owner(t, w0).write(owner_word | (o0 & area::L1_NEXT ^ flip)) };
    } else {
        unsafe { l1_owner(t, w1).write(owner_word) };
        if f.victim {
            unsafe { l1_owner(t, w0).write(o0 ^ area::L1_NEXT) };
        }
    }
    unsafe { dl1(t, i).write([rip, entry]) };
    let g = i >> area::L1_DIRTY_SHIFT;
    let c = control();
    c.l1_dirty[t][g >> 6] |= 1u64 << (g & 63);
    c.l1_dirty_any |= 1u64 << t;
    if direct && !guarded_incoming {
        control().unified.l1_direct_fills += 1;
    }
    if lin_fresh {
        lin_add(t, i, id, rip, guest_bytes, global_bit != 0, large_bit != 0);
    }
    let epoch = control().epoch;
    crate::study::on_fill_l1(id, rip, context, global_bit != 0, epoch);
}

/// Dispatch study (`dispatch-study` builds only: its loads and stores cost measurable time in the `perf` gate builds):
/// counts a dispatcher miss for `rip` in code `context` by what the current L1 table's entry at its index holds
/// ([`area::MISS_EMPTY`] and the rest).
#[cfg(feature = "dispatch-study")]
pub fn count_miss(rip: u64, context: u64) {
    let c = control();
    let t = c.l1_table as usize;
    let (w0, w1) = area::l1_slots_of(rip);
    let owners = [l1_block(t, w0), l1_block(t, w1)];
    c.l1_counts[if c.l1_contexts[t] != context {
        area::MISS_CONTEXT
    } else if owners.iter().any(|&o| o != 0 && block_by_id(o).rip == rip) {
        area::MISS_SAME
    } else if owners.contains(&0) {
        area::MISS_EMPTY
    } else {
        area::MISS_OTHER
    }] += 1;
}

/// Diagnostics only (`perf` accounting; `pic-count` miss split): walk-free lookup of a ready, live block for
/// `(rip, context)`, checking `SYS_L2` (O(1) in `perf`), then the store's chunks on `pic-count`.
#[cfg(any(feature = "perf", feature = "pic-count"))]
pub fn kept_at(rip: u64, context: u64) -> Option<&'static Block> {
    let table = unsafe { core::slice::from_raw_parts(sys_l2_ptr(), area::SYS_L2_ENTRIES) };
    let gw = gen_wrapped();
    if let Some(b) = crate::cache_s1::sys_l2_find_in(
        table,
        rip,
        context,
        block_by_id,
        page_gens(),
        gw,
    ) {
        return Some(b);
    }
    #[cfg(feature = "pic-count")]
    {
        let matches = |b: &Block| {
            state_acquire(b) & (BLOCK_READY | BLOCK_DEAD | BLOCK_SUPERSEDED) == BLOCK_READY
                && b.rip == rip
                && b.context == context
                && b.flags & (DEAD | TRANSLATION | area::INTERPRETED) == 0
                && gens_live(b)
        };
        let chunks_used = control().sys_rec_chunks_used as usize;
        let sys_chunks = unsafe {
            core::slice::from_raw_parts(lookup_area::<area::SysRecChunk>(area::SYS_REC_CHUNKS), chunks_used)
        };
        if let Some(b) = crate::cache_s1::sys_rec_chunks_find(sys_chunks, block_by_id, matches) {
            return Some(b);
        }
        let t1_epoch = store_epoch();
        let h = unsafe { &*store_header() };
        let (regions, test_reserved) = (h.regions, h.test_reserved);
        let valid_in_r = crate::cache_s1::valid_region_chunks(h.region_chunk_cap, store_byte_cap());
        let num_chunks = (regions * area::store::CHUNKS_PER_REGION) as usize;
        for idx in (0..num_chunks).rev() {
            let ct = store_chunk_table(idx);
            let want_epoch = if area::store::is_tier0_code_chunk(idx, regions, test_reserved) {
                let half = area::store::tier0_code_chunk_half(idx, regions, valid_in_r);
                store_tier0_half_epoch(half)
            } else {
                t1_epoch
            };
            if want_epoch == 0
                || unsafe { AtomicU64::from_ptr((&raw const (*ct).epoch).cast_mut()) }.load(Acquire) != want_epoch
            {
                continue;
            }
            let count = (unsafe { AtomicU32::from_ptr((&raw const (*ct).count).cast_mut()) }.load(Acquire) as usize)
                .min(area::store::CHUNK_MAX_RECORDS);
            for k in (0..count).rev() {
                let b = block_by_id(ct.records[k]);
                if matches(b) {
                    return Some(b);
                }
            }
        }
    }
    None
}
/// Whether `shared_table()` or `REMAP_INDEX` holds a ready executable block for `(rip, context)` (`page-study`).
#[cfg_attr(not(feature = "page-study"), allow(dead_code))]
pub fn has_lookup_candidate(rip: u64, gpa0: u64, context: u64) -> bool {
    let matches = |id: u32| {
        let b = block_by_id(id);
        state_acquire(b) & (BLOCK_READY | BLOCK_DEAD | BLOCK_SUPERSEDED) == BLOCK_READY
            && b.flags & (DEAD | TRANSLATION | area::INTERPRETED) == 0
            && b.rip == rip
            && b.context == context
    };
    let read = core::cell::Cell::new(0u64);
    let hit = shared_table()
        .find(natemu_abi::fkeys::hash_at(gpa0, rip, context), |id| {
            read.set(read.get() + 1);
            if matches(id) {
                natemu_abi::shared::Probe::Match
            } else {
                natemu_abi::shared::Probe::Other
            }
        })
        .is_some();
    l2_probed(area::unified::L2_LOOKUP, read.get());
    if hit {
        return true;
    }
    let (set_idx, tag32) = remap_set_and_tag(rip, context);
    let base = set_idx * area::REMAP_INDEX_WAYS;
    let rec_limit = active_record_limit();
    let ways = unsafe { core::slice::from_raw_parts(remap_index(base), area::REMAP_INDEX_WAYS) };
    crate::cache_s1::has_lookup_candidate_remap_in(ways, tag32, rec_limit, matches)
}

pub use crate::cache_s1::{Admit, BlockSnapshot, LookupBail, Mapped};

/// Verifies `snap.page_generations` against `PAGE_GENS` using active `gen_wrapped`.
#[cfg(feature = "io-test-hooks")]
pub fn gens_live_snap(snap: &BlockSnapshot) -> bool {
    crate::cache_s1::pages_live_in(page_gens(), [snap.paddr, snap.paddr2], snap.page_generations, gen_wrapped())
}

/// Borrow-safe unified `shared::Table` lookup for `(rip, context, gpa0)`: delegates candidate filtering,
/// `&BlockSnapshot` extraction, `mapped(&snap)` callback, and post-walk re-acquisition to `cache_s1::find_executable`.
pub fn lookup(
    rip: u64,
    context: u64,
    gpa0: u64,
    count_remap: bool,
    mapped: &mut impl FnMut(&BlockSnapshot) -> Mapped,
) -> Result<Option<(&'static Block, u32)>, LookupBail> {
    // U2 (D11): a record compiled for an x87 guess whose test fired on this vCPU is passed over, so the probe reaches
    // the copy compiled without one.
    let mut mapped = |snap: &BlockSnapshot| if spec_admits(snap.spec, snap.rip) { mapped(snap) } else { Mapped::No };
    // U6: the wrap latch is read once a lookup. What is found here is a hint: every caller admits it before use
    // (`admit` reads the generations and then the latch, after this vCPU's marks), so a latch set during the probe is
    // seen there. The latch's header line is one every direct link writes (`direct_links`).
    let latch = gen_wrapped();
    // (U7: the records this probe reads, counted once each: `execute_match` reads a candidate again after its walk.)
    let (read, last) = (core::cell::Cell::new(0u64), core::cell::Cell::new(0u32));
    let res = crate::cache_s1::find_executable(
        &shared_table(),
        |id| {
            if last.replace(id) != id {
                read.set(read.get() + 1);
            }
            block_by_id(id)
        },
        rip,
        gpa0,
        context,
        page_gens(),
        &|| latch,
        &mut mapped,
    );
    l2_probed(area::unified::L2_LOOKUP, read.get());
    let (found, remapped) = res?;
    if remapped || (found.is_none() && count_remap && remap_check(rip, context, gpa0)) {
        control().remapped += 1;
    }
    let Some((id, matched_walked)) = found else {
        return Ok(None);
    };
    let b = block_by_id(id);
    control().revalidated += 1;
    #[cfg(feature = "page-study")]
    crate::execution::page_study::block_end(b, matched_walked);
    // U6: no `remap_record` here (54 ns of every hit for the diagnostic count `Control::remapped`): a block is
    // recorded when this vCPU publishes it ([`publish`]'s winner) and when it first adopts a peer's ([`fill_l1`]).
    let _ = id;
    Ok(Some((b, matched_walked)))
}

/// U6 ([`Control::sys_current`]): the stamps a system decode's entry carries, as they are now: the TLB's, the
/// drains' and the flushes'.
fn sys_current_stamps(global: bool, generation: u64) -> [u64; 3] {
    let c = control();
    [if global { c.global_epoch } else { c.epoch }, c.drain_serial, generation]
}
/// U6: the system decode this vCPU validated for (`rip`, `context`) and may use again with no lookup: nothing
/// since has flushed the cache (`generation`, the vCPU's), loaded CR3 (a non-global decode), invalidated its page
/// (INVLPG, #PF: [`sys_current_invlpg`]) or drained an invalidation of this vCPU. The caller still declines on a
/// posted invalidation or a barrier ([`pending_or_barrier`]), as it does after a lookup.
pub fn sys_current(rip: u64, context: u64, generation: u64) -> Option<&'static Block> {
    let c = control();
    let set = area::sys_current_slot(rip);
    let holds = |e: &[u64; 8]| e[2] != 0 && e[0] == rip && e[1] == context;
    // (U7: two ways; a hit in the second makes it the first, so a note replaces the one used longest ago.)
    if !holds(&c.sys_current[set]) {
        if !holds(&c.sys_current[set + 1]) {
            return None;
        }
        c.sys_current.swap(set, set + 1);
    }
    let e = &c.sys_current[set];
    if [e[4], e[6], e[7]] != sys_current_stamps(e[3] != 0, generation) {
        return None;
    }
    Some(block_by_id(e[2] as u32))
}
/// U6: `b`, the decode at (`rip`, `context`) that a lookup just found and `admit` admitted, fetched through a global
/// leaf or not, is remembered for [`sys_current`].
pub fn sys_current_note(rip: u64, context: u64, b: &Block, global: bool, generation: u64) {
    let stamps = sys_current_stamps(global, generation);
    let c = control();
    let set = area::sys_current_slot(rip);
    // (The first way: a stale entry of this decode there is replaced, [`sys_current`] having moved it there; any
    // other moves to the second way, whose entry, the one used longest ago, goes.)
    let first = c.sys_current[set];
    if first[2] != 0 && (first[0] != rip || first[1] != context) {
        c.sys_current[set + 1] = first;
    }
    c.sys_current[set] = [rip, context, u64::from(id_of(b)), u64::from(global), stamps[0], 0, stamps[1], stamps[2]];
    c.sys_regions |= area::sys_region_bit(rip);
}
/// U7: INVLPG or #PF of `address`: the decodes [`sys_current`] holds in its 2 MiB region go. That is the page's own
/// and those fetched through a large leaf over the page, the rule the L1's linear chains follow (`lin_covers`); every
/// other entry's translation is one the event leaves in a TLB (SDM Vol.3 4.10.4.1: INVLPG and a #PF invalidate the
/// entries of the address's page), so it stays, as the L1 entries of other pages do. Before, every such event
/// emptied the whole cache by a serial: a workload that faults between its system calls (bench `guest-mem`) then
/// looked every decode up again.
fn sys_current_invlpg(address: u64) {
    let c = control();
    if c.sys_regions & area::sys_region_bit(address) == 0 {
        return;
    }
    let mut left = 0;
    for e in c.sys_current.iter_mut().filter(|e| e[2] != 0) {
        if e[0] >> 21 == address >> 21 {
            e[2] = 0;
        } else {
            left |= area::sys_region_bit(e[0]);
        }
    }
    c.sys_regions = left;
}
/// U6: the block the dispatcher's L1 holds for `rip` in the current table (the one [`select_l1`] just chose for
/// `context`), when generated code would enter it from a computed exit: its entry is there (so `admit` admitted it for
/// this vCPU and nothing has drained it, and no TLB event or INVLPG has emptied it), and, for an entry into a guard
/// stub, the code TLB holds its page with the block's frame and generation (the stub's own test: such an entry
/// outlives CR3 loads, the code TLB does not). The resident may then enter the block's body as the stub would.
pub fn l1_current(rip: u64, context: u64) -> Option<u32> {
    let c = control();
    let t = c.l1_table as usize;
    if c.l1_contexts[t] != context || c.pic_test != 0 {
        return None;
    }
    let (w0, w1) = area::l1_slots_of(rip);
    for i in [w0, w1] {
        if area::segment_slot(t, i) {
            continue;
        }
        let [tag, target] = unsafe { dl1(t, i).read() };
        if tag != rip {
            continue;
        }
        let id = l1_block(t, i);
        if id == 0 {
            return None;
        }
        let b = block_by_id(id);
        if !tier0_chunk_live(b)
            || state_acquire(b) & (BLOCK_READY | BLOCK_DEAD | BLOCK_SUPERSEDED) != BLOCK_READY
        {
            return None;
        }
        if b.flags & GUARDED != 0 && target == block_guard_entry(code_of(b)) {
            let held = unsafe { ctlb_table().add(area::ctlb_slot(rip)).read() };
            return (guards_on() && held == area::ctlb_entry(rip, b.source_gpa[0], b.page_generations[0])).then_some(id);
        }
        return Some(id);
    }
    None
}
/// Read-only `shared::Table` probe for `sys_fast`, `prelink_placed`, or `bell::Here::target` (zero `Control`/`REMAP_INDEX` mutation).
pub fn lookup_peek(
    rip: u64,
    context: u64,
    gpa0: u64,
    system_only: bool,
    required_spec: Option<u32>,
    page1: impl FnMut(u64) -> Option<(u64, u32)>,
) -> Option<(&'static Block, Option<u32>)> {
    lookup_peek_filtered(rip, context, gpa0, system_only, false, required_spec, page1)
}
/// Probes dedicated shared `tier0_table_half` (`TIER0_L2`) for a ready, non-superseded, generation-live `TIER0` block.
pub fn lookup_tier0(rip: u64, context: u64, gpa0: u64) -> Option<&'static Block> {
    let page0 = gpa0 & !0xfff;
    let gens = page_gens();
    let gw = gen_wrapped();
    let hash = natemu_abi::fkeys::hash_at(gpa0, rip, context);
    let mut read = 0u64;
    let mut probe_half = |half: usize| {
        tier0_table_half(half).find(hash, |cand_id| {
            read += 1;
            let b = block_by_id(cand_id);
            let st = state_acquire(b);
            if st & BLOCK_DEAD != 0 || !tier0_chunk_live(b) {
                return natemu_abi::shared::Probe::Dead;
            }
            if st & (BLOCK_READY | BLOCK_SUPERSEDED) != BLOCK_READY {
                return natemu_abi::shared::Probe::Other;
            }
            assert!(b.flags & area::BLOCK_UNUSED_FLAGS == 0);
            if b.flags & (DEAD | TRANSLATION | STEP | TAIL_FLAG | area::INTERPRETED | TIER0) != TIER0
                || b.rip != rip
                || b.context != context
                || b.source_gpa[0] != page0
                || b.source_gpa[1] != u64::MAX
            {
                return natemu_abi::shared::Probe::Other;
            }
            if !crate::cache_s1::gens_live_in(gens, b, gw) {
                return natemu_abi::shared::Probe::Dead;
            }
            natemu_abi::shared::Probe::Match
        })
    };
    let active = store_tier0_active_half();
    let mut found = probe_half(active);
    if found.is_none() && is_tier0_partitioned() {
        let other = 1 - active;
        if store_tier0_half_epoch(other) != 0 {
            found = probe_half(other);
        }
    }
    l2_probed(area::unified::L2_LOOKUP, read);
    let id = found?;
    let b = block_by_id(id);
    control().revalidated += 1;
    Some(b)
}
/// Returns the record ID of a live non-`TIER0` (Tier-1 or `SYSTEM`) block matching `(rip, context, gpa0)` in shared L2.
pub fn l2_holds_tier1(
    rip: u64,
    context: u64,
    gpa0: u64,
    page1: impl FnMut(u64) -> Option<(u64, u32)>,
) -> Option<u32> {
    lookup_peek_filtered(rip, context, gpa0, false, true, None, page1).map(|(b, _)| id_of(b))
}
/// Test hook (`guard_stop` layout 5): locates a non-dead `TIER0` block matching `(rip, context, gpa0)` in `tier0_table()`
/// (or cached by `place_tier0` in `guard_stop_test[2]` bits 63..32 even after `BLOCK_SUPERSEDED` overwrote L2).
#[cfg(feature = "io-test-hooks")]
pub fn find_tier0_for_test(rip: u64, context: u64, gpa0: u64) -> Option<&'static Block> {
    let page0 = gpa0 & !0xfff;
    let saved = (control().guard_stop_test[2] >> 32) as u32;
    if valid_block_id(saved) {
        let b = block_by_id(saved);
        let st = state_acquire(b);
        if tier0_chunk_live(b)
            && st & (BLOCK_READY | BLOCK_DEAD) == BLOCK_READY
            && b.flags & (DEAD | TIER0 | STEP | TAIL_FLAG | area::INTERPRETED) == TIER0
            && b.rip == rip
            && b.context == context
            && b.source_gpa[0] == page0
        {
            return Some(b);
        }
    }
    let hash = natemu_abi::fkeys::hash_at(gpa0, rip, context);
    let probe_half = |half: usize| {
        tier0_table_half(half).find(hash, |cand_id| {
            let b = block_by_id(cand_id);
            let st = state_acquire(b);
            if st & BLOCK_DEAD != 0 || b.flags & DEAD != 0 || !tier0_chunk_live(b) {
                return natemu_abi::shared::Probe::Dead;
            }
            if st & BLOCK_READY != 0
                && b.flags & (TIER0 | STEP | TAIL_FLAG | area::INTERPRETED) == TIER0
                && b.rip == rip
                && b.context == context
                && b.source_gpa[0] == page0
            {
                natemu_abi::shared::Probe::Match
            } else {
                natemu_abi::shared::Probe::Other
            }
        })
    };
    let active = store_tier0_active_half();
    probe_half(active)
        .or_else(|| {
            let other = 1 - active;
            (is_tier0_partitioned() && store_tier0_half_epoch(other) != 0)
                .then(|| probe_half(other))
                .flatten()
        })
        .map(block_by_id)
}
fn lookup_peek_filtered(
    rip: u64,
    context: u64,
    gpa0: u64,
    system_only: bool,
    skip_tier0: bool,
    required_spec: Option<u32>,
    mut page1: impl FnMut(u64) -> Option<(u64, u32)>,
) -> Option<(&'static Block, Option<u32>)> {
    let page0 = gpa0 & !0xfff;
    let gens = page_gens();
    let gw = gen_wrapped();
    let (varied_word, varied_bit) = area::x87_varied_bit(rip);
    let varied = required_spec.is_some() && (control().x87_varied[varied_word] & varied_bit != 0);
    let mut matched_f1 = None;
    let mut read = 0u64;
    let found = shared_table().find(natemu_abi::fkeys::hash_at(gpa0, rip, context), |cand_id| {
        read += 1;
        let src_gpa1 = {
            let b = block_by_id(cand_id);
            let st = state_acquire(b);
            if st & BLOCK_DEAD != 0 || !tier0_chunk_live(b) {
                return natemu_abi::shared::Probe::Dead;
            }
            if st & (BLOCK_READY | BLOCK_SUPERSEDED) != BLOCK_READY {
                return natemu_abi::shared::Probe::Other;
            }
            assert!(b.flags & area::BLOCK_UNUSED_FLAGS == 0);
            if b.flags & (DEAD | TRANSLATION | STEP | TAIL_FLAG | area::INTERPRETED) != 0
                || (skip_tier0 && b.flags & TIER0 != 0)
                || (system_only && b.flags & SYSTEM == 0)
                || !crate::cache_s1::peek_spec_ok(b.spec, varied, required_spec)
                || b.rip != rip
                || b.context != context
                || b.source_gpa[0] != page0
            {
                return natemu_abi::shared::Probe::Other;
            }
            if !crate::cache_s1::gens_live_in(gens, b, gw) {
                return natemu_abi::shared::Probe::Dead;
            }
            b.source_gpa[1]
        };
        let f1 = if src_gpa1 == u64::MAX {
            None
        } else {
            let Some((g1, f1)) = page1((rip & !0xfff).wrapping_add(4096)) else {
                return natemu_abi::shared::Probe::Other;
            };
            if g1 != src_gpa1 {
                return natemu_abi::shared::Probe::Other;
            }
            Some(f1)
        };
        let b = block_by_id(cand_id);
        let st_after = state_acquire(b);
        if st_after & BLOCK_DEAD != 0 || !crate::cache_s1::gens_live_in(gens, b, gw) {
            return natemu_abi::shared::Probe::Dead;
        }
        if st_after & (BLOCK_READY | BLOCK_SUPERSEDED) != BLOCK_READY || b.flags & DEAD != 0 {
            return natemu_abi::shared::Probe::Other;
        }
        matched_f1 = f1;
        natemu_abi::shared::Probe::Match
    });
    l2_probed(area::unified::L2_LOOKUP, read);
    found.map(|id| (block_by_id(id), matched_f1))
}

/// Read-only frame lookup for the EL0 bell sampler (`bell::Here::target`): verifies active DL1 context/tag/owner (and
/// active `CTLB` or read-only `page_record` for guarded entries), falling back on DL1 miss to `lookup_peek`.
#[cfg_attr(not(feature = "profile"), allow(dead_code))]
pub fn target_frame_peek(
    rip: u64,
    context: u64,
    mut answer: impl FnMut(u64) -> Option<(u64, u32)>,
) -> Option<u64> {
    let contexts = control().l1_contexts;
    for t in 0..area::L1_TABLES {
        if contexts[t] != context {
            continue;
        }
        let (w0, w1) = area::l1_slots_of(rip);
        for i in [w0, w1] {
            if area::segment_slot(t, i) {
                continue;
            }
            let [tag, target] = unsafe { dl1(t, i).read() };
            let id = l1_block(t, i);
            if tag == rip && id != 0 {
                let b = block_by_id(id);
                if state_acquire(b) & (BLOCK_READY | BLOCK_DEAD | BLOCK_SUPERSEDED) == BLOCK_READY
                    && b.flags & DEAD == 0
                    && gens_live(b)
                    && b.context == context
                {
                    if b.flags & GUARDED != 0 && target == block_guard_entry(code_of(b)) {
                        let ctlb_ok = unsafe { ctlb_table().add(area::ctlb_slot(rip)).read() }
                            == area::ctlb_entry(rip, b.source_gpa[0], b.page_generations[0]);
                        let page_ok = answer(rip & !0xfff).is_some_and(|(g, _)| g == b.source_gpa[0]);
                        return (ctlb_ok || page_ok).then_some(b.source_gpa[0]);
                    }
                    return Some(b.source_gpa[0]);
                }
                return None;
            }
        }
    }
    let (gpa0, _) = answer(rip & !0xfff)?;
    lookup_peek(rip, context, gpa0, false, None, answer).map(|(b, _)| b.source_gpa[0])
}

/// S3: TLB flush of this vCPU (`global`: global entries too). `tlb(false)` clears non-global `L1_PAGES`/`l1_regions`,
/// clears `CTLB`, and empties every listed L1 entry (the non-global body entries filled since the last one; U7: global
/// entries are not listed and stay, as do the unlisted entries into guard stubs);
/// `tlb(true)` clears all L1 tables (preserving `segment_slot` tags and `slot_contexts`), both `L1_PAGES` and `L1_GLOBAL_PAGES`,
/// `CTLB`, and `study` CR3 eviction history.
pub fn tlb(global: bool) {
    // `link-check` audits follow this vCPU's record IDs into the store. While away (an `io_checkpoint` of a parked or
    // waiting vCPU, before its barrier catch-up) a reclamation may have reused them for other blocks: the private state
    // is cleared without them, and the next TLB flush after the catch-up audits again.
    #[cfg(feature = "link-check")]
    let audit = !is_away();
    #[cfg(feature = "link-check")]
    if audit {
        check_l1_lists();
    }
    let (old_epoch, old_global, new_global) = {
        let (mut epoch, mut global_epoch, mut global_flushes) = {
            let c = control();
            (c.epoch, c.global_epoch, c.global_flushes)
        };
        let (old, old_global) = (epoch, global_epoch);
        crate::cache_s1::tlb_flush_state(global, &mut epoch, &mut global_epoch, &mut global_flushes);
        let c = control();
        (c.epoch, c.global_epoch, c.global_flushes) = (epoch, global_epoch, global_flushes);
        // (Review M4: a linear head keeps 32 bits of the epoch: where they wrap, every head goes, so one of 2^32 loads
        // ago never reads as current.)
        // (U7 review: the non-global heads only here. The global ones track `global_epoch` and go on 32-bit `global_epoch` wraps.)
        if epoch & 0xffff_ffff == 0 {
            unsafe { ptr::write_bytes(lookup_area::<u64>(area::LIN_LOCAL), 0, area::LIN_BUCKETS) };
        }
        (old, old_global, global_epoch)
    };
    ctlb_clear();
    if global {
        // (U6: the global-page code TLB lives as this vCPU's global L1 entries do: a CR3 load leaves both.)
        gtlb_clear();
        let now = control().l1_table as usize;
        for t in 0..area::L1_TABLES {
            clear_l1(t);
        }
        for t in (0..area::L1_TABLES).filter(|&t| t != now) {
            let slot = {
                let c = control();
                (c.l1_contexts[t], c.l1_used[t]) = (area::NO_CONTEXT, 0);
                let slot = c.l1_slots[t] as usize;
                c.l1_slots[t] = 0;
                slot
            };
            if slot != 0 {
                write_slot(slot, None);
            }
        }
        l1_filter_clear_all();
        if (old_global >> 32) != (new_global >> 32) {
            unsafe { ptr::write_bytes(lookup_area::<u64>(area::LIN_GLOBAL), 0, area::LIN_BUCKETS) };
        }
        crate::study::clear_all_evicts();
    } else {
        let entered = {
            let c = control();
            c.cr3_loads += 1;
            let disabled = low_cr3_disabled(c);
            c.low_cr3.on_cr3_load(cntvct_now, c.cr3_loads, disabled, true)
        };
        if entered {
            enter_low_cr3();
        }
        l1_filter_clear_local();
        for t in 0..area::L1_TABLES {
            let (ctx, listed) = {
                let c = control();
                (c.l1_contexts[t], c.l1_listed[t] as usize)
            };
            if ctx == area::NO_CONTEXT || listed == 0 {
                continue;
            }
            for k in 0..listed {
                let i = unsafe { l1_list(t, k).read() } as usize;
                let o = unsafe { l1_owner(t, i).read() };
                let id = o & area::L1_ID_MASK;
                if id == 0 {
                    unsafe { l1_owner(t, i).write(o & area::L1_NEXT) };
                    continue;
                }
                // U2 piece L: no block record is read here (a CR3 load walks every listed entry). A listed slot since
                // refilled with an entry into a guard stub goes too: it costs that entry one miss.
                // U7 (u7-cr3): a listed slot since refilled with a global entry keeps the entry and leaves the list
                // (its bit with it, so a later non-global fill of the slot lists it again): the list is empty after
                // every CR3 load.
                if o & area::L1_GLOBAL != 0 {
                    unsafe { l1_owner(t, i).write(o & !area::L1_LISTED) };
                } else {
                    #[cfg(feature = "pcid-study")]
                    let guest_bytes = block_by_id(id).guest_bytes;
                    #[cfg(not(feature = "pcid-study"))]
                    let guest_bytes = 0;
                    crate::study::note_cr3_evict(
                        id,
                        unsafe { dl1(t, i).read() }[0],
                        ctx,
                        old_epoch,
                        guest_bytes,
                        o & area::L1_LARGE != 0,
                    );
                    empty_l1(t, i);
                    let c = control();
                    c.unvalidated += 1;
                    c.unified.l1_emptied[area::unified::CR3] += 1;
                    unsafe { l1_owner(t, i).write(l1_owner(t, i).read() & area::L1_NEXT) };
                }
            }
            control().l1_listed[t] = 0;
        }
    }
    #[cfg(feature = "link-check")]
    if audit {
        check_l1_lists();
    }
}
/// `link-check` builds: validates `L1_LISTS`, `L1_LISTED`, `L1_GLOBAL`/`L1_LARGE` consistency, and `L1_PAGES`/`L1_GLOBAL_PAGES`.
#[cfg(feature = "link-check")]
#[track_caller]
fn check_l1_lists() {
    let c = control();
    let line = u64::from(core::panic::Location::caller().line());
    let halt = |a: u64, b: u64| -> ! { crate::execution::halt_native([line, a, b], natemu_abi::execution::stop::LINK_CHECK) };
    if c.l1_any == 0 {
        if c.l1_regions != [0; 16] {
            halt(100, 0);
        }
        for w in 0..(area::L1_FILTER_BYTES / 8) {
            if unsafe { lookup_area::<u64>(area::L1_PAGES).add(w).read() } != 0 {
                halt(101, w as u64);
            }
        }
    }
    if c.l1_global_any == 0 {
        if c.l1_global_regions != [0; 16] {
            halt(102, 0);
        }
        for w in 0..(area::L1_FILTER_BYTES / 8) {
            if unsafe { lookup_area::<u64>(area::L1_GLOBAL_PAGES).add(w).read() } != 0 {
                halt(103, w as u64);
            }
        }
    }
    if c.gtlb_any == 0 && c.gtlb_dirty != [0; area::GTLB_DIRTY_WORDS] {
        halt(200, 0);
    }
    for k in 0..area::GTLB_ENTRIES {
        if unsafe { gtlb_table().add(k).read() } != 0 {
            let g = k >> area::GTLB_DIRTY_SHIFT;
            if c.gtlb_any == 0 || (c.gtlb_dirty[g >> 6] >> (g & 63)) & 1 == 0 {
                halt(201, k as u64);
            }
        }
    }
    let miss_va = exec_code_va() + area::DISPATCH_MISS as u64;
    for t in 0..area::L1_TABLES {
        let listed = c.l1_listed[t] as usize;
        let mut bad = (listed > area::L1_ENTRIES).then_some(0);
        if c.l1_dirty_any & (1u64 << t) == 0 && c.l1_dirty[t] != [0; area::L1_DIRTY_WORDS] {
            bad = Some(0);
        }
        for i in 0..area::L1_ENTRIES {
            if area::segment_slot(t, i) {
                continue;
            }
            let g = i >> area::L1_DIRTY_SHIFT;
            let dirty = (c.l1_dirty_any & (1u64 << t) != 0) && ((c.l1_dirty[t][g >> 6] >> (g & 63)) & 1 != 0);
            if (!dirty || c.l1_contexts[t] == area::NO_CONTEXT)
                && (unsafe { l1_owner(t, i).read() } != 0
                    || unsafe { dl1(t, i).read() } != [area::DL1_EMPTY, miss_va])
            {
                bad = Some(i);
            }
        }
        for k in 0..listed.min(area::L1_ENTRIES) {
            let i = unsafe { l1_list(t, k).read() } as usize;
            if i >= area::L1_ENTRIES {
                bad = Some(i);
                continue;
            }
            let o = unsafe { l1_owner(t, i).read() };
            if o & area::L1_LISTED == 0 {
                bad = Some(i);
            }
            unsafe { l1_owner(t, i).write(o & !area::L1_LISTED) };
        }
        for i in 0..area::L1_ENTRIES {
            if unsafe { l1_owner(t, i).read() } & area::L1_LISTED != 0 {
                bad = Some(i);
            }
        }
        for k in 0..listed.min(area::L1_ENTRIES) {
            let i = unsafe { l1_list(t, k).read() } as usize;
            if i < area::L1_ENTRIES {
                unsafe { l1_owner(t, i).write(l1_owner(t, i).read() | area::L1_LISTED) };
            }
        }
        if c.l1_contexts[t] != area::NO_CONTEXT {
            for i in 0..area::L1_ENTRIES {
                if area::segment_slot(t, i) {
                    continue;
                }
                let o = unsafe { l1_owner(t, i).read() };
                let id = o & area::L1_ID_MASK;
                if id == 0 {
                    if o & (area::L1_GLOBAL | area::L1_LARGE) != 0 {
                        bad = Some(i);
                    }
                    continue;
                }
                let b = block_by_id(id);
                let [tag, target] = unsafe { dl1(t, i).read() };
                // The entry is in its tag's set ([`area::l1_set_of`]): the one the dispatcher's probe reads.
                if area::l1_slots_of(tag).0 != i & !1 {
                    bad = Some(i);
                    continue;
                }
                if b.flags & DEAD != 0 || b.flags & area::BLOCK_UNUSED_FLAGS != 0 || b.context != c.l1_contexts[t] {
                    bad = Some(i);
                    continue;
                }
                let guarded_stub = b.flags & GUARDED != 0 && target == block_guard_entry(code_of(b));
                if guarded_stub {
                    if o & area::L1_GLOBAL != 0 {
                        bad = Some(i);
                    }
                } else {
                    // (U7: a non-global body entry is on the list; a global one need not be.)
                    if o & (area::L1_LISTED | area::L1_GLOBAL) == 0 {
                        bad = Some(i);
                    }
                    let last = tag.wrapping_add(u64::from(b.guest_bytes).max(1) - 1);
                    let is_global = o & area::L1_GLOBAL != 0;
                    let base = if is_global { area::L1_GLOBAL_PAGES } else { area::L1_PAGES };
                    let any = if is_global { c.l1_global_any } else { c.l1_any };
                    let regs = if is_global { &c.l1_global_regions } else { &c.l1_regions };
                    if any == 0 {
                        bad = Some(i);
                    }
                    for page in [tag >> 12, last >> 12] {
                        if unsafe { *l1_word(base, page) } & l1_bit(page) == 0 {
                            bad = Some(i);
                        }
                    }
                    if o & area::L1_LARGE != 0 {
                        for r in [tag >> 21, last >> 21] {
                            let (w, bit) = region(r);
                            if regs[w] & bit == 0 {
                                bad = Some(i);
                            }
                        }
                    }
                }
            }
        }
        if let Some(i) = bad {
            halt(t as u64, i as u64);
        }
    }
}

/// Outcome of [`place`], [`copy`], [`copy_pooled`], [`place_tier0`], or [`place_system`] under the R7 readiness & publish sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaceOutcome {
    Ready(&'static Block),
    Stale,
    Flushed,
    Full,
    Tier0Full,
    TooBig,
}

/// Host callbacks required during [`place`], [`copy`], and [`copy_pooled`] to drain invalidations,
/// read the vCPU page record without walking, and credit per-vCPU links made during pre-linking.
pub trait PlaceHost {
    fn drain_epoch(&mut self) -> u64;
    fn page_answer(&self, va: u64) -> Option<(u64, u32)>;
    fn record_links(&mut self, made: u64);
}

/// Outcome of [`share`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShareOutcome {
    Ready(u32),
    Ineligible,
    Stale,
    Flushed,
    Full,
    Tier0Full,
    TooBig,
}

fn sys_l2_insert(b: &Block) {
    if b.flags & SYSTEM == 0 || !crate::cache_s1::is_sys_l2_kind(system_of(b).kind) {
        return;
    }
    let id = id_of(b);
    let c = control();
    let table = unsafe { core::slice::from_raw_parts_mut(sys_l2_ptr(), area::SYS_L2_ENTRIES) };
    crate::cache_s1::sys_l2_insert_in(
        table,
        &mut c.sys_l2_entries,
        &mut c.sys_l2_dropped,
        b.rip,
        b.context,
        id,
    );
}

#[derive(Clone, Copy)]
struct StoreCodeClaim {
    start: u64,
    code: u64,
    code_end: u64,
    hot: u64,
    next_seg: area::SegFill,
    chunk_idx: usize,
}
fn store_byte_cap() -> u64 {
    area::store::region_byte_cap(control().region_cap)
}
fn init_claimed_chunk(idx: usize, r: u64, byte_cap: u64, epoch: u64, reserve_trampoline: bool) -> (usize, u64, u64) {
    let cur = (idx as u64) * area::store::CHUNK_BYTES;
    let row_start = area::store::row_offset(cur);
    let region_limit = area::store::code_start(r) + byte_cap;
    let row_end = (row_start + area::store::CHUNK_BYTES).min(region_limit);
    let ct = store_chunk_table_ptr(idx);
    unsafe {
        AtomicU32::from_ptr(&raw mut (*ct).count).store(0, Release);
        (*ct).owner = vcpu() as u32;
        AtomicU64::from_ptr(&raw mut (*ct).epoch).store(epoch, Release);
    }
    let start = if reserve_trampoline { row_start + 64 } else { row_start };
    (idx, start, row_end)
}
fn claim_chunk_raw() -> Option<(usize, u64, u64)> {
    let h = store_header();
    let epoch = store_epoch();
    let byte_cap = store_byte_cap();
    unsafe {
        let code_fill = AtomicU64::from_ptr(&raw mut (*h).code_fill);
        let code_limit = (*h).code_limit;
        let regions = (*h).regions;
        let test_reserved = (*h).test_reserved;
        let valid_in_r = crate::cache_s1::valid_region_chunks((*h).region_chunk_cap, byte_cap);
        if valid_in_r == 0 {
            return None;
        }
        let mut cur = code_fill.load(SeqCst);
        let logical_chunk = loop {
            if cur + area::store::CHUNK_BYTES > code_limit {
                return None;
            }
            let lc = cur / area::store::CHUNK_BYTES;
            let in_r = lc % area::store::CHUNKS_PER_REGION;
            if in_r >= u64::from(valid_in_r) {
                let next_r = (lc / area::store::CHUNKS_PER_REGION + 1) * area::store::CHUNKS_PER_REGION;
                let skip_to = next_r * area::store::CHUNK_BYTES;
                if skip_to + area::store::CHUNK_BYTES > code_limit {
                    return None;
                }
                match code_fill.compare_exchange(cur, skip_to, SeqCst, SeqCst) {
                    Ok(_) => cur = skip_to,
                    Err(now) => cur = now,
                }
                continue;
            }
            let next = cur + area::store::CHUNK_BYTES;
            match code_fill.compare_exchange(cur, next, SeqCst, SeqCst) {
                Ok(_) => break lc,
                Err(now) => cur = now,
            }
        };
        let idx = area::store::tier1_phys_chunk(logical_chunk, regions, test_reserved) as usize;
        let r = (idx as u64) / area::store::CHUNKS_PER_REGION;
        let last_chunk = ((regions - 1) * area::store::CHUNKS_PER_REGION) as usize;
        Some(init_claimed_chunk(idx, r, byte_cap, epoch, idx == last_chunk && test_reserved != 0))
    }
}
fn claim_tier0_chunk_raw(partitioned: bool) -> Option<(usize, u64, u64)> {
    if !partitioned {
        return claim_chunk_raw();
    }
    let h = store_header();
    let active_half = store_tier0_active_half();
    let epoch = store_tier0_half_epoch(active_half);
    let byte_cap = store_byte_cap();
    unsafe {
        let regions = (*h).regions;
        let valid_in_r = crate::cache_s1::valid_region_chunks((*h).region_chunk_cap, byte_cap);
        if valid_in_r == 0 {
            return None;
        }
        let (_, end_chunk) = area::store::tier0_half_chunk_range(regions, valid_in_r, active_half);
        let limit = end_chunk * area::store::CHUNK_BYTES;
        let cur = natemu_abi::shared::take(
            AtomicU64::from_ptr(&raw mut (*h).tier0_code_fill),
            area::store::CHUNK_BYTES,
            limit,
        )?;
        let idx = (cur / area::store::CHUNK_BYTES) as usize;
        Some(init_claimed_chunk(idx, 0, byte_cap, epoch, false))
    }
}
fn claim_code_chunk() -> Option<(usize, u64, u64)> {
    let (idx, start, row_end) = claim_chunk_raw()?;
    let c = control();
    c.store_code_chunk = idx as u64;
    c.store_code_used = start;
    c.store_code_end = row_end;
    c.store_seg.reset(start);
    Some((idx, start, row_end))
}
fn claim_tier0_chunk(partitioned: bool) -> Option<(usize, u64, u64)> {
    let (idx, start, row_end) = claim_tier0_chunk_raw(partitioned)?;
    let c = control();
    c.store_tier0_chunk = idx as u64;
    c.store_tier0_used = start;
    c.store_tier0_end = row_end;
    Some((idx, start, row_end))
}
#[derive(Clone, Copy)]
struct StoreTier0Claim {
    start: u64,
    code: u64,
    code_end: u64,
    chunk_idx: usize,
}
fn tier0_claim_in_current(total: u64, lead: u32) -> Option<StoreTier0Claim> {
    let c = control();
    if c.store_tier0_chunk == u64::MAX {
        return None;
    }
    let idx = c.store_tier0_chunk as usize;
    let ct = store_chunk_table(idx);
    let count = unsafe { AtomicU32::from_ptr((&raw const (*ct).count).cast_mut()) }.load(Acquire) as usize;
    if count >= area::store::CHUNK_MAX_RECORDS {
        return None;
    }
    let start = c.store_tier0_used.next_multiple_of(16);
    let code_end = start + total;
    (code_end <= c.store_tier0_end).then_some(StoreTier0Claim {
        start,
        code: start + u64::from(lead),
        code_end,
        chunk_idx: idx,
    })
}
fn reserve_store_tier0(size: u64, lead: u32, partitioned: bool) -> Option<StoreTier0Claim> {
    let total = size + u64::from(lead);
    if let Some(claim) = tier0_claim_in_current(total, lead) {
        return Some(claim);
    }
    if claim_tier0_chunk(partitioned).is_none() {
        if !partitioned {
            control().full[0] += 1;
            control().reset_cause = 1;
        }
        return None;
    }
    if let Some(claim) = tier0_claim_in_current(total, lead) {
        return Some(claim);
    }
    if !partitioned {
        let c = control();
        c.full[0] += 1;
        c.reset_cause = 1;
    }
    None
}
fn claim_record_chunk() -> Option<(u64, u64)> {
    let h = store_header();
    let raw = unsafe {
        natemu_abi::shared::take(
            AtomicU64::from_ptr(&raw mut (*h).record_fill),
            area::store::RECORD_CHUNK_BYTES,
            (*h).record_limit,
        )?
    };
    let start = if raw == 0 { area::FIRST_RECORD_OFFSET } else { raw };
    let end = raw + area::store::RECORD_CHUNK_BYTES;
    let c = control();
    c.store_rec_used = start;
    c.store_rec_end = end;
    Some((start, end))
}
fn claim_tier0_record_chunk(partitioned: bool) -> Option<(u64, u64)> {
    if !partitioned {
        return claim_record_chunk();
    }
    let h = store_header();
    let active_half = store_tier0_active_half();
    let raw = unsafe {
        let (_, end) = area::store::tier0_rec_half_range(
            active_half,
            (*h).tier0_rec_base,
            (*h).total_record_limit,
        );
        natemu_abi::shared::take(
            AtomicU64::from_ptr(&raw mut (*h).tier0_rec_fill),
            area::store::RECORD_CHUNK_BYTES,
            end,
        )?
    };
    let end = raw + area::store::RECORD_CHUNK_BYTES;
    let c = control();
    c.store_tier0_rec_used = raw;
    c.store_tier0_rec_end = end;
    Some((raw, end))
}
fn claim_sys_record_chunk() -> Option<(u64, u64)> {
    let c_used = control().sys_rec_chunks_used as usize;
    if c_used >= area::store::MAX_SYSTEM_CHUNKS {
        return None;
    }
    let h = store_header();
    let raw = unsafe {
        natemu_abi::shared::take(
            AtomicU64::from_ptr(&raw mut (*h).record_fill),
            area::store::RECORD_CHUNK_BYTES,
            (*h).record_limit,
        )?
    };
    let start = if raw == 0 { area::FIRST_RECORD_OFFSET } else { raw };
    let end = raw + area::store::RECORD_CHUNK_BYTES;
    unsafe {
        lookup_area::<area::SysRecChunk>(area::SYS_REC_CHUNKS)
            .add(c_used)
            .write(area::SysRecChunk { chunk_off: start as u32, count: 0 });
    }
    let c = control();
    c.sys_rec_chunks_used = (c_used + 1) as u32;
    c.store_sys_rec_used = start;
    c.store_sys_rec_end = end;
    Some((start, end))
}
fn reserve_store_code(size: u64, lead: u32, want: u64) -> Option<StoreCodeClaim> {
    let total = size + u64::from(lead);
    let c = control();
    if c.store_code_chunk != u64::MAX {
        let idx = c.store_code_chunk as usize;
        let ct = store_chunk_table(idx);
        let count = unsafe { AtomicU32::from_ptr((&raw const (*ct).count).cast_mut()) }.load(Acquire) as usize;
        if count < area::store::CHUNK_MAX_RECORDS {
            let mut seg = c.store_seg;
            let mut used = c.store_code_used;
            if let Some((start, hot)) =
                seg.reserve(&mut used, c.store_code_end, 0, total, want)
            {
                return Some(StoreCodeClaim {
                    start,
                    code: start + u64::from(lead),
                    code_end: start + total,
                    hot,
                    next_seg: seg,
                    chunk_idx: idx,
                });
            }
        }
    }
    let (idx, _, end) = match claim_code_chunk() {
        Some(v) => v,
        None => {
            control().full[0] += 1;
            control().reset_cause = 1;
            return None;
        }
    };
    let c = control();
    let mut seg = c.store_seg;
    let mut used = c.store_code_used;
    let Some((start, hot)) = seg.reserve(&mut used, end, 0, total, want)
    else {
        c.full[0] += 1;
        c.reset_cause = 1;
        return None;
    };
    Some(StoreCodeClaim {
        start,
        code: start + u64::from(lead),
        code_end: start + total,
        hot,
        next_seg: seg,
        chunk_idx: idx,
    })
}
pub(crate) fn fits_empty_store_code(size: u64, lead: u32, rec_need: u64) -> bool {
    let h = unsafe { &*store_header() };
    crate::cache_s1::fits_empty_store_code_in(
        h.region_chunk_cap,
        h.code_limit,
        h.record_limit,
        h.l2_limit,
        h.l2_window,
        h.test_reserved,
        size,
        lead,
        rec_need,
    )
}
pub(crate) fn fits_empty_store_tier0(size: u64, lead: u32, rec_need: u64, partitioned: bool) -> bool {
    let h = unsafe { &*store_header() };
    if partitioned {
        crate::cache_s1::fits_empty_store_tier0_in(
            h.region_chunk_cap,
            h.tier0_rec_base,
            h.total_record_limit,
            h.tier0_l2_limit,
            h.l2_window,
            size,
            lead,
            rec_need,
        )
    } else {
        crate::cache_s1::fits_empty_store_code_in(
            h.region_chunk_cap,
            h.code_limit,
            h.record_limit,
            h.tier0_l2_limit,
            h.l2_window,
            h.test_reserved,
            size,
            lead,
            rec_need,
        )
    }
}
pub(crate) fn fits_empty_store_system() -> bool {
    let h = unsafe { &*store_header() };
    crate::cache_s1::fits_empty_store_system_in(h.record_limit, h.l2_limit, h.l2_window)
}

fn commit_chunk_record(chunk_idx: usize, new_id: u32, rec_end: u64, tier0_arena: bool) {
    record_oracle_id(new_id);
    let ct = store_chunk_table_ptr(chunk_idx);
    unsafe {
        let k = AtomicU32::from_ptr(&raw mut (*ct).count).load(Acquire) as usize;
        (*ct).records[k] = new_id;
        AtomicU32::from_ptr(&raw mut (*ct).count).store((k + 1) as u32, Release);
    }
    let c = control();
    if tier0_arena {
        c.store_tier0_rec_used = rec_end;
    } else {
        c.store_rec_used = rec_end;
    }
    c.last_placed_id = new_id;
}

enum StoreCommit {
    Code { claim: StoreCodeClaim, hot_end: Option<u64>, rec_end: u64 },
    System { rec_end: u64 },
}

/// R7's publication of record `new_id`, its placement committed to this vCPU's chunks (`commit`) before it is ready.
fn publish(
    new_id: u32,
    placed_epoch: u64,
    missed: u64,
    commit: StoreCommit,
    extra_live: impl Fn() -> bool,
    drain_epoch: &mut impl FnMut() -> u64,
) -> PlaceOutcome {
    let l2_cap = {
        let h = store_header();
        Some(unsafe { (AtomicU64::from_ptr(&raw mut (*h).l2_live), (*h).l2_limit) })
    };
    // U3 (sequence F): its code is written and synchronized (R7) and nobody can reach the record yet: the stamp a
    // direct link into it is measured against.
    unsafe { (*block_ptr_by_id(new_id)).stamp = stamp_now() };
    // (U7: the other records the publication's probe reads on its way.)
    let read = core::cell::Cell::new(0u64);
    let outcome = crate::cache_s1::publish_record_capped_upgrade(
        &shared_table(),
        |id| {
            if id != new_id {
                read.set(read.get() + 1);
            }
            block_by_id(id)
        },
        block_ptr_by_id,
        page_gens(),
        &gen_wrapped,
        new_id,
        placed_epoch,
        missed,
        l2_cap,
        marked,
        extra_live,
        drain_epoch,
        || match commit {
            StoreCommit::Code { claim, hot_end, rec_end } => {
                commit_chunk_record(claim.chunk_idx, new_id, rec_end, false);
                let c = control();
                c.store_seg = claim.next_seg;
                if let Some(hot) = hot_end {
                    c.store_seg.hot_used = hot;
                }
                c.store_code_used = claim.code_end;
            }
            StoreCommit::System { rec_end } => {
                let c = control();
                let idx = (c.sys_rec_chunks_used as usize) - 1;
                unsafe {
                    let entry = lookup_area::<area::SysRecChunk>(area::SYS_REC_CHUNKS).add(idx);
                    let mut sc = entry.read();
                    sc.count += 1;
                    entry.write(sc);
                }
                c.store_sys_rec_used = rec_end;
            }
        },
        |_| {},
        |_| {},
        |loser_id| unsafe { crate::cache_s1::mark_block_dead(block_ptr_by_id(loser_id)) },
    );
    l2_probed(area::unified::L2_PUBLISH, read.get());
    match outcome {
        PublishOutcome::Ready(winner_id) => {
            // (U2: the L2's compare-and-swap lost to a live record of the key; this vCPU's copy is left dead.)
            if winner_id != new_id {
                control().unified.lost_cases += 1;
            }
            let winner = block_by_id(winner_id);
            if winner_id == new_id && winner.code_size != 0 {
                seed_pc_hints(winner);
            }
            // (U7: the frame key's absolute template for this vCPU's later misses at other addresses,
            // [`template`]. A translation is found in the table.)
            if winner.flags & (TIER0 | RELOCATABLE | TRANSLATION) == RELOCATABLE {
                unsafe { hint(winner.source_gpa[0], winner.rip, winner.context).write(winner_id) };
            }
            if winner.flags & (SYSTEM | area::INTERPRETED) == SYSTEM {
                sys_l2_insert(winner);
            }
            if winner.flags & (TIER0 | TRANSLATION | area::INTERPRETED | STEP) == 0 {
                remap_record(winner, winner_id);
            }
            PlaceOutcome::Ready(winner)
        }
        PublishOutcome::Stale => PlaceOutcome::Stale,
        PublishOutcome::Flushed => PlaceOutcome::Flushed,
        PublishOutcome::Full => {
            control().full[2] += 1;
            control().reset_cause = 3;
            PlaceOutcome::Full
        }
    }
}

/// Publishes a shared Tier-0 record into dedicated `tier0_table()` (`TIER0_L2`), checking both full-store
/// generation and `store_tier0_epoch()` currency across `drain_epoch()`.
#[allow(clippy::too_many_arguments)]
fn publish_tier0_record(
    new_id: u32,
    placed_epoch: u64,
    missed: u64,
    tier0_missed: u64,
    partitioned: bool,
    claim: StoreTier0Claim,
    rec_end: u64,
    extra_live: impl Fn() -> bool,
    drain_epoch: &mut impl FnMut() -> u64,
) -> PlaceOutcome {
    let active_half = if partitioned { store_tier0_active_half() } else { 0 };
    let l2_cap = {
        let h = store_header();
        Some(unsafe { (AtomicU64::from_ptr(&raw mut (*h).tier0_l2_live[active_half]), (*h).tier0_l2_limit) })
    };
    unsafe { (*block_ptr_by_id(new_id)).stamp = stamp_now() };
    let read = core::cell::Cell::new(0u64);
    let mut drain = || {
        let g = drain_epoch();
        if g != missed || control().tier0_seen_epoch != tier0_missed {
            missed.wrapping_add(1)
        } else {
            g
        }
    };
    let outcome = crate::cache_s1::publish_record_capped(
        &tier0_table_half(active_half),
        |id| {
            if id != new_id {
                read.set(read.get() + 1);
            }
            block_by_id(id)
        },
        block_ptr_by_id,
        page_gens(),
        &gen_wrapped,
        new_id,
        placed_epoch,
        missed,
        l2_cap,
        marked,
        extra_live,
        &mut drain,
        || {
            commit_chunk_record(claim.chunk_idx, new_id, rec_end, partitioned);
            control().store_tier0_used = claim.code_end;
        },
        |_| {},
        |loser_id| unsafe { crate::cache_s1::mark_block_dead(block_ptr_by_id(loser_id)) },
    );
    l2_probed(area::unified::L2_PUBLISH, read.get());
    match outcome {
        PublishOutcome::Ready(winner_id) => {
            if winner_id != new_id {
                control().unified.lost_cases += 1;
            }
            let winner = block_by_id(winner_id);
            if winner_id == new_id && winner.code_size != 0 && !partitioned {
                seed_pc_hints(winner);
            }
            PlaceOutcome::Ready(winner)
        }
        PublishOutcome::Stale => PlaceOutcome::Stale,
        PublishOutcome::Flushed => PlaceOutcome::Flushed,
        PublishOutcome::Full => {
            if partitioned {
                PlaceOutcome::Tier0Full
            } else {
                control().full[2] += 1;
                control().reset_cause = 3;
                PlaceOutcome::Full
            }
        }
    }
}

/// Publishes a shared Tier-0 block into dedicated `tier0_table()` (`TIER0_L2`) and pre-links direct exits.
#[allow(clippy::too_many_arguments)]
fn publish_tier0(
    new_id: u32,
    placed_epoch: u64,
    missed: u64,
    tier0_missed: u64,
    partitioned: bool,
    claim: StoreTier0Claim,
    rec_end: u64,
    host: &mut impl PlaceHost,
) -> PlaceOutcome {
    let mut drain = || host.drain_epoch();
    let out = publish_tier0_record(
        new_id,
        placed_epoch,
        missed,
        tier0_missed,
        partitioned,
        claim,
        rec_end,
        || true,
        &mut drain,
    );
    if let PlaceOutcome::Ready(winner) = out
        && id_of(winner) == new_id
    {
        let made = prelink_placed(winner, |va| host.page_answer(va));
        host.record_links(made);
    }
    out
}

/// Commits `new_id` into the unified store and pre-links direct (`Local`/`Guarded`/`GuardedPic`) constant exits
/// whose targets are already placed, live, synchronized (`behind(stamp) == 0`), and free of limits/breakpoints.
fn publish_and_prelink(
    new_id: u32,
    placed_epoch: u64,
    missed: u64,
    commit: StoreCommit,
    host: &mut impl PlaceHost,
) -> PlaceOutcome {
    let mut drain = || host.drain_epoch();
    let out = publish(new_id, placed_epoch, missed, commit, || true, &mut drain);
    if let PlaceOutcome::Ready(winner) = out
        && id_of(winner) == new_id
    {
        let made = prelink_placed(winner, |va| host.page_answer(va));
        host.record_links(made);
    }
    out
}

/// Places the admitted object at `object` (header `h`) for (`h.guest_rip`, `context`) with its guest-physical
/// source pages, sampled `fetch_gen`, and link points, relocates its computed exit's `b` (at `dispatch_exit`, 0 for none),
/// and runs the R7 publish sequence into `shared::Table`.
#[allow(clippy::too_many_arguments)]
pub fn place(
    h: &Header,
    object: *const u8,
    context: u64,
    source_gpa: [u64; 2],
    fetch_gen: [u32; 2],
    walked: u32,
    links: [LinkPoint; MAX_LINK_POINTS],
    dispatch_exit: u64,
    rep_exits: u64,
    relocatable: bool,
    sti_first: bool,
    placed_epoch: u64,
    missed: u64,
    host: &mut impl PlaceHost,
) -> PlaceOutcome {
    if placed_epoch != missed {
        return PlaceOutcome::Flushed;
    }
    let size = placed_size(h);
    // Perf chunk 10: a template keeps its guest-RIP relocations (packed after its sites); one that cannot be packed is none.
    let reloc = |i: u32| unsafe {
        object
            .add(h.relocs_offset as usize + i as usize * size_of::<Reloc>())
            .cast::<Reloc>()
            .read_unaligned()
    };
    let packed = || {
        (0..h.relocs_count)
            .filter_map(move |i| pack_placed(&reloc(i), size)?)
    };
    let relocatable = relocatable
        && control().reuse != REUSE_OFF
        && h.relocs_count <= MAX_RELOCS
        && (0..h.relocs_count)
            .all(|i| pack_placed(&reloc(i), size).is_some());
    let count = if relocatable {
        packed().count() as u32
    } else {
        0
    };
    let staged = |o: u64| unsafe { object.add(h.code_offset as usize + o as usize).cast::<u32>().read_unaligned() };
    let staged_sites = unsafe { core::slice::from_raw_parts(object.add(h.sites_offset as usize).cast::<Site>(), h.sites_count as usize) };
    let (h_at, want) = split_point(staged, &links, dispatch_exit as u32, size, |o| {
        staged_sites.iter().any(|s| natemu_abi::code_object::kind::is_stub_kind(s.kind) && u64::from(s.native_offset) == o)
    });
    // Frame-keyed plan 8.2: a guarded block's stub before its code.
    let lead = guard_lead(h.guest_rip, h.guest_bytes, context, source_gpa, walked);
    let rec_need = (size_of::<Block>()
        + size_of::<Site>() * h.sites_count as usize
        + 4 * count as usize) as u64;
    if !fits_empty_store_code(u64::from(size), lead, rec_need) {
        return PlaceOutcome::TooBig;
    }
    let Some(claim) = reserve_store_code(u64::from(size), lead, want) else {
        return PlaceOutcome::Full;
    };
    let (start, code, hot) = (claim.start, claim.code, claim.hot);
    let mut record = Block { spec: guess_spec(staged_sites.iter().copied()), promote_stub: [0; 2], stamp: 0, adopters: 0, relink_stub: 0, _pad_adopters: 0,
        rip: h.guest_rip,
        context,
        source_gpa,
        code: code as u32,
        code_size: size,
        sites_count: h.sites_count,
        guest_bytes: h.guest_bytes,
        owner: vcpu() as u32,
        flags: if relocatable {
            RELOCATABLE | count << RELOCS_SHIFT
        } else {
            0
        } | if sti_first { STI_FIRST } else { 0 }
            | if lead != 0 { GUARDED } else { 0 },
        dispatch_exit: dispatch_exit as u32,
        rep_exits: rep_exits as u32,
        links,
        shared: 0,
        hot: if hot != u64::MAX { hot as u32 } else { claim.next_seg.hot_used as u32 },
        hot_size: 0,
        hot_body: 0,
        patch: [0; MAX_LINK_POINTS],
        state: area::BLOCK_UNREADY,
        page_generations: [
            fetch_gen[0],
            if source_gpa[1] == u64::MAX { 0 } else { fetch_gen[1] },
        ],
    };
    let (id, rec_end, hot_end) = unsafe {
        // Copied above the fill point first: nothing refers to it until the record is filed.
        copy_record(
            (code_write_va() + code) as *mut u8,
            object.add(h.code_offset as usize),
            size as usize,
        );
        relocate(code, dispatch_exit, dispatcher_for(context));
        point_probes(code, staged_sites.iter().copied(), context);
        if hot != u64::MAX {
            (record.hot, record.hot_size) = (hot as u32, h_at);
            if !split(&mut record, staged_sites.iter().copied()) {
                (record.hot, record.hot_size, record.hot_body, record.patch) =
                    (claim.next_seg.hot_used as u32, 0, 0, [0; MAX_LINK_POINTS]);
            }
        }
        write_guard(&record);
        synchronize_code(code_write_va() + start, exec_code_va() + start, (size + lead) as usize);
        let tail_bytes = size_of::<Site>() * h.sites_count as usize;
        let extra = 4 * count as usize;
        let Some((id, rec_end)) = file_unready_code(
            record,
            object.add(h.sites_offset as usize),
            tail_bytes,
            extra,
        ) else {
            return PlaceOutcome::Full;
        };
        let placed = block_by_id(id);
        // In increasing order (insertion sort: at most 255; fexc lists them in emission order already).
        let table = sites(placed).as_ptr_range().end.cast::<u32>().cast_mut();
        for (i, r) in packed().take(count as usize).enumerate() {
            let mut j = i;
            while j > 0 && table.add(j - 1).read() > r {
                table.add(j).write(table.add(j - 1).read());
                j -= 1;
            }
            table.add(j).write(r);
        }
        // PIC study counts (`pic-count` builds only).
        #[cfg(feature = "pic-count")]
        placed_pic(
            placed,
            core::slice::from_raw_parts(object.add(h.code_offset as usize), size as usize),
        );
        let hot_end = (placed.hot_size != 0).then(|| placed.hot_body() + u64::from(placed.hot_size));
        (id, rec_end, hot_end)
    };
    publish_and_prelink(id, placed_epoch, missed, StoreCommit::Code { claim, hot_end, rec_end }, host)
}
/// Places a resident-compiled EL1 Tier-0 block linearly into the dedicated Tier-0 chunk stream (`hot_size = 0`),
/// relocates `dispatch_exit`, builds any guard stub, synchronizes I-cache, and runs R7 publication.
#[allow(clippy::too_many_arguments)]
pub fn place_tier0(
    rip: u64,
    code_bytes: &[u8],
    sites_slice: &[Site],
    links_slice: &[LinkPoint],
    relocs_slice: &[u32],
    emitted: &natemu_abi::tier0::EmittedBlock,
    context: u64,
    source_gpa: [u64; 2],
    fetch_gen: [u32; 2],
    walked: u32,
    placed_epoch: u64,
    missed: u64,
    host: &mut impl PlaceHost,
    icache_ticks: &mut u64,
    publish_ticks: &mut u64,
) -> PlaceOutcome {
    if placed_epoch != missed {
        return PlaceOutcome::Flushed;
    }
    let size = emitted.code_len;
    if code_bytes.len() != size as usize
        || sites_slice.len() > u32::MAX as usize
        || links_slice.len() > MAX_LINK_POINTS
    {
        return PlaceOutcome::TooBig;
    }
    let (promote_off, promote_end) = if emitted.has_prologue {
        let (Ok(off), Ok(end)) = (
            u16::try_from(emitted.promote_stub_off),
            u16::try_from(emitted.promote_stub_end),
        ) else {
            return PlaceOutcome::TooBig;
        };
        (off, end)
    } else {
        (0, 0)
    };
    let partitioned = is_tier0_partitioned();
    let tier0_missed = control().tier0_seen_epoch;
    let lead = guard_lead(rip, emitted.guest_bytes, context, source_gpa, walked);
    let relocatable = emitted.relocatable && relocs_slice.len() <= MAX_RELOCS as usize;
    let reloc_count = if relocatable { relocs_slice.len() } else { 0 };
    let sites_bytes = core::mem::size_of_val(sites_slice);
    let relocs_bytes = 4 * reloc_count;
    let rec_need = (size_of::<Block>() + sites_bytes + relocs_bytes) as u64;
    if !fits_empty_store_tier0(u64::from(size), lead, rec_need, partitioned) {
        return PlaceOutcome::TooBig;
    }
    let Some(claim) = reserve_store_tier0(u64::from(size), lead, partitioned) else {
        return if partitioned { PlaceOutcome::Tier0Full } else { PlaceOutcome::Full };
    };
    let mut links = [LinkPoint::NONE; MAX_LINK_POINTS];
    links[..links_slice.len()].copy_from_slice(links_slice);
    let record = Block {
        spec: 0,
        promote_stub: [promote_off, promote_end],
        stamp: 0,
        adopters: 0,
        relink_stub: emitted.relink_stub_off,
        _pad_adopters: 0,
        rip,
        context,
        source_gpa,
        code: claim.code as u32,
        code_size: size,
        sites_count: sites_slice.len() as u32,
        guest_bytes: emitted.guest_bytes,
        owner: vcpu() as u32,
        flags: TIER0
            | if emitted.has_prologue { TIER0_PROLOGUE } else { 0 }
            | if lead != 0 { GUARDED } else { 0 }
            | if relocatable {
                RELOCATABLE | ((reloc_count as u32) << RELOCS_SHIFT)
            } else {
                0
            },
        dispatch_exit: emitted.dispatch_exit,
        rep_exits: 0,
        links,
        shared: 0,
        hot: 0,
        hot_size: 0,
        hot_body: 0,
        patch: [0; MAX_LINK_POINTS],
        state: area::BLOCK_UNREADY,
        page_generations: [
            fetch_gen[0],
            if source_gpa[1] == u64::MAX { 0 } else { fetch_gen[1] },
        ],
    };
    unsafe {
        copy_record(
            (code_write_va() + claim.code) as *mut u8,
            code_bytes.as_ptr(),
            size as usize,
        );
    }
    relocate(claim.code, u64::from(emitted.dispatch_exit), dispatcher_for(context));
    write_guard(&record);
    let t_ic0 = tier0_tick();
    synchronize_code(
        code_write_va() + claim.start,
        exec_code_va() + claim.start,
        (size + lead) as usize,
    );
    let t_ic1 = tier0_tick();
    *icache_ticks = t_ic1.wrapping_sub(t_ic0);
    let Some((id, rec_end)) = (unsafe {
        file_unready_tier0(
            record,
            sites_slice.as_ptr().cast(),
            sites_bytes,
            relocs_bytes,
            partitioned,
        )
    }) else {
        return if partitioned { PlaceOutcome::Tier0Full } else { PlaceOutcome::Full };
    };
    if reloc_count != 0 {
        unsafe {
            let reloc_dst = sites(block_by_id(id)).as_ptr_range().end.cast::<u8>().cast_mut();
            copy_record(reloc_dst, relocs_slice.as_ptr().cast(), relocs_bytes);
        }
    }
    let t_pub0 = tier0_tick();
    let out = publish_tier0(
        id,
        placed_epoch,
        missed,
        tier0_missed,
        partitioned,
        claim,
        rec_end,
        host,
    );
    let t_pub1 = tier0_tick();
    *publish_ticks = t_pub1.wrapping_sub(t_pub0);
    #[cfg(feature = "io-test-hooks")]
    if matches!(out, PlaceOutcome::Ready(_))
        && control().guard_stop_test[2] as u32 == 5
        && control().guard_stop_test[0] == rip
    {
        control().guard_stop_test[2] = 5 | (u64::from(id) << 32);
    }
    out
}
/// PIC study counter `k` ([`count`]).
fn counted(k: usize) {
    control().pic_counts[k] += 1;
}
/// A user (CPL 3) context ([`natemu_abi::execution::Cpu::code_context`]'s CPL bits).
#[cfg_attr(not(feature = "pic-count"), allow(dead_code))]
pub(crate) fn user(context: u64) -> bool {
    context & 3 == 3
}
/// PIC study (`pic-count` builds), a block placed from the host's answer (`admitted`, its code as admitted): counted by
/// what sharing could do with it. Its first frame and linear page are noted ([`frame_met`]).
#[cfg(feature = "pic-count")]
fn placed_pic(b: &Block, admitted: &[u8]) {
    let u = user(b.context);
    if u {
        counted(count::HOST);
        frame_met(b);
    }
    if b.flags & RELOCATABLE == 0 {
        if u {
            counted(count::NOT_TEMPLATE);
        }
        return;
    }
    let k = pic::eligible(admitted, relocs(b), &b.links, b.rip, bits32(b.context))
        .err()
        .unwrap_or(count::ELIGIBLE);
    counted(if u { k } else { count::KERNEL_TEMPLATES });
}
/// PIC study stage 3: whether templates of `context` are shared ([`Control::pic`]: user code, or every privilege level).
pub fn shares(context: u64) -> bool {
    natemu_abi::execution::cache::shares(control().pic, context)
}
/// The code of `context` is 32-bit code ([`natemu_abi::execution::context_bits32`]).
pub fn bits32(context: u64) -> bool {
    natemu_abi::execution::context_bits32(context)
}
/// PIC study stage 3, the lazy rewrite: the shared translation of the template `t` (absolute, live, not [`UNSHAREABLE`]),
/// made when a second address first needs its code (a global target is refused cleanly without poisoning `UNSHAREABLE`;
/// a template with no position-independent form is marked [`UNSHAREABLE`]).
pub fn share(
    s: &mut natemu_abi::execution::State,
    source_id: Option<u32>,
    t_id: u32,
    target_global: bool,
) -> ShareOutcome {
    if !crate::cache_s1::share_target_global_eligible(target_global) {
        return ShareOutcome::Ineligible;
    }
    let missed = s.generation;
    let tier0_missed = control().tier0_seen_epoch;
    let partitioned = is_tier0_partitioned();
    let fetch_gen = source_id.is_none().then(|| control().fetch_gen);
    let live_marked = |id: u32| {
        let b = block_by_id(id);
        tier0_chunk_live(b)
            && state_acquire(b) & (BLOCK_READY | BLOCK_DEAD) == BLOCK_READY
            && gens_live(b)
            && b.flags & DEAD == 0
            && marked(b.source_gpa[0])
            && (b.source_gpa[1] == u64::MAX || marked(b.source_gpa[1]))
    };
    if !live_marked(t_id) || source_id.is_some_and(|sid| !live_marked(sid)) {
        return ShareOutcome::Stale;
    }
    let t0 = block_by_id(t_id);
    if is_superseded(t0) {
        return ShareOutcome::Stale;
    }
    let is_tier0 = t0.flags & TIER0 != 0;
    if !crate::cache_s1::share_block_relocatable(t0) || run_tested(t0) {
        unsafe { crate::cache_s1::mark_unshareable(block_ptr_by_id(t_id)) };
        return ShareOutcome::Ineligible;
    }
    // U6: a translation of a user context whose bytes lie on one page of a frame a code-TLB entry can name gets a
    // guard stub before its lead ([`area::guard_words_pic`]): links from any page and its L1 entries enter there.
    let guarded = {
        let t = block_by_id(t_id);
        // (Not 32-bit code: its translations may run below 16 MiB, where the entry's bit for position-independent
        // code, a 64-bit rule, is clear and the stub would miss every time.)
        guards_on()
            && user(t.context)
            && !bits32(t.context)
            && t.source_gpa[1] == u64::MAX
            && t.rip >> 12 == t.rip.wrapping_add(u64::from(t.guest_bytes).max(1) - 1) >> 12
            && area::ctlb_frame_ok(0, t.source_gpa[0])
    };
    let pic_lead = PIC_LEAD + if guarded { GUARD_LEAD } else { 0 };
    enum ShareClaim {
        Code(StoreCodeClaim),
        Tier0(StoreTier0Claim),
    }
    let (claim, start, code, code_end, from, size, tail_bytes) = {
        let t = block_by_id(t_id);
        let tail_bytes = size_of::<Site>() * t.sites_count as usize + 4 * relocs(t).len();
        let rec_need = (size_of::<Block>() + tail_bytes) as u64;
        if is_tier0 {
            if !fits_empty_store_tier0(u64::from(t.code_size), pic_lead, rec_need, partitioned) {
                return ShareOutcome::TooBig;
            }
            let Some(c) = reserve_store_tier0(u64::from(t.code_size), pic_lead, partitioned) else {
                return if partitioned { ShareOutcome::Tier0Full } else { ShareOutcome::Full };
            };
            (
                ShareClaim::Tier0(c),
                c.start,
                c.code,
                c.code_end,
                u64::from(t.code),
                t.code_size as usize,
                tail_bytes,
            )
        } else {
            if !fits_empty_store_code(u64::from(t.code_size), pic_lead, rec_need) {
                return ShareOutcome::TooBig;
            }
            let Some(c) = reserve_store_code(u64::from(t.code_size), pic_lead, 0) else {
                return ShareOutcome::Full;
            };
            (
                ShareClaim::Code(c),
                c.start,
                c.code,
                c.code_end,
                u64::from(t.code),
                t.code_size as usize,
                tail_bytes,
            )
        }
    };
    enum ShareBuild {
        Ready { record: Block, tail_ptr: *const u8, tail: usize },
        Stale,
        Ineligible,
    }
    let built = {
        let t = block_by_id(t_id);
        // `t`'s link points' words as admitted: (offset, first word) and (its `svc` word's offset, `svc #LINK`).
        let mut admitted = [(u64::MAX, 0u32); 2 * MAX_LINK_POINTS];
        for (k, p) in t.links.iter().enumerate().filter(|(_, p)| p.offset != 0) {
            admitted[2 * k] = (u64::from(p.offset), p.word);
            admitted[2 * k + 1] = (svc_slot(t, p), pic::SVC_LINK);
        }
        let probe_branch = |o: u64| probe_branch(from + o);
        let relink_stub = t.relink_stub;
        let original = |o: usize| {
            if let Some(w) = crate::cache_s1::tier0_share_original_word(o, is_tier0, relink_stub) {
                return w;
            }
            if probe_branch(o as u64) {
                return natemu_abi::execution::DISPATCH_PLACEHOLDER;
            }
            if let Some(w) = admitted_adr(t, o as u64) {
                return w;
            }
            admitted
                .iter()
                .find(|&&(at, _)| at == o as u64)
                .map_or_else(|| word(from + o as u64), |&(_, w)| w)
        };
        let mut links = t.links;
        unsafe {
            let write_base = code_write_va();
            let at = core::slice::from_raw_parts_mut((write_base + code) as *mut u8, size);
            copy_record(
                at.as_mut_ptr(),
                (write_base + from) as *const u8,
                size,
            );
            if is_tier0 && is_superseded(t) {
                ShareBuild::Stale
            } else {
                crate::cache_s1::normalize_tier0_share(at, is_tier0, relink_stub);
                for &(o, w) in admitted.iter().filter(|(o, _)| *o != u64::MAX) {
                    at[o as usize..o as usize + 4].copy_from_slice(&w.to_le_bytes());
                }
                for o in sites(t).iter().map(|s| u64::from(s.native_offset) + 4).filter(|&o| o + 4 <= size as u64 && probe_branch(o)) {
                    at[o as usize..o as usize + 4].copy_from_slice(&natemu_abi::execution::DISPATCH_PLACEHOLDER.to_le_bytes());
                }
                for o in sites(t).iter().map(|s| u64::from(s.native_offset)).filter(|&o| o + 4 <= size as u64) {
                    if let Some(w) = admitted_adr(t, o) {
                        at[o as usize..o as usize + 4].copy_from_slice(&w.to_le_bytes());
                    }
                }
                let bits32 = bits32(t.context);
                if let Err(why) = pic::eligible(at, relocs(t), &t.links, t.rip, bits32) {
                    counted(why);
                    ShareBuild::Ineligible
                } else {
                    if pic::rewrite(at, relocs(t), &mut links, t.rip, bits32).is_err() {
                        counted(count::UNPROVED);
                        if control().reuse != REUSE_CHECK {
                            crate::cache_s1::mark_unshareable(block_ptr_by_id(t_id));
                        }
                        return ShareOutcome::Ineligible;
                    }
                    relocate(code, u64::from(t.dispatch_exit), dispatcher_for(t.context));
                    ((write_base + code - 16) as *mut [u32; 4]).write_volatile([
                        0,
                        0,
                        0,
                        pic::AND_PAGE,
                    ]);
                    let at = core::slice::from_raw_parts_mut((write_base + code) as *mut u8, size);
                    poison(t, at);
                    let rewritten = |o: usize| u32::from_le_bytes(at[o..o + 4].try_into().unwrap_or([0; 4]));
                    if !pic::proved(
                        original,
                        rewritten,
                        size,
                        relocs(t),
                        &links,
                        t.rip,
                        t.dispatch_exit,
                        bits32,
                    ) {
                        counted(count::UNPROVED);
                        if control().reuse != REUSE_CHECK {
                            crate::cache_s1::mark_unshareable(block_ptr_by_id(t_id));
                        }
                        return ShareOutcome::Ineligible;
                    }
                    point_probes(code, sites(t).iter().copied(), t.context);
                    let flags = TRANSLATION
                        | PIC
                        | if guarded { GUARDED } else { 0 }
                        | t.flags
                            & (RELOCATABLE
                                | MAX_RELOCS << RELOCS_SHIFT
                                | STI_FIRST
                                | TIER0
                                | TIER0_PROLOGUE);
                    let gens = fetch_gen.unwrap_or(t.page_generations);
                    let hot = match claim {
                        ShareClaim::Code(c) => c.next_seg.hot_used as u32,
                        ShareClaim::Tier0(_) => 0,
                    };
                    let record = Block {
                        code: code as u32,
                        owner: vcpu() as u32,
                        flags,
                        links,
                        shared: 0,
                        hot,
                        hot_size: 0,
                        hot_body: 0,
                        patch: [0; MAX_LINK_POINTS],
                        state: area::BLOCK_UNREADY,
                        page_generations: [
                            gens[0],
                            if t.source_gpa[1] == u64::MAX { 0 } else { gens[1] },
                        ],
                        ..*t
                    };
                    write_guard(&record);
                    ShareBuild::Ready { record, tail_ptr: sites(t).as_ptr().cast(), tail: tail_bytes }
                }
            }
        }
    };
    let (record, tail_ptr, tail) = match built {
        ShareBuild::Ready { record, tail_ptr, tail } => (record, tail_ptr, tail),
        ShareBuild::Stale => return ShareOutcome::Stale,
        ShareBuild::Ineligible => {
            unsafe { crate::cache_s1::mark_unshareable(block_ptr_by_id(t_id)) };
            return ShareOutcome::Ineligible;
        }
    };
    synchronize_code(
        code_write_va() + start,
        exec_code_va() + start,
        (code_end - start) as usize,
    );
    let extra_live = || live_marked(t_id) && source_id.is_none_or(live_marked);
    match claim {
        ShareClaim::Tier0(c) => {
            let Some((new_id, rec_end)) = (unsafe {
                file_unready_tier0(record, tail_ptr, tail, 0, partitioned)
            }) else {
                return if partitioned { ShareOutcome::Tier0Full } else { ShareOutcome::Full };
            };
            match publish_tier0_record(
                new_id,
                missed,
                missed,
                tier0_missed,
                partitioned,
                c,
                rec_end,
                extra_live,
                &mut || {
                    crate::execution::take_invalidations(s);
                    s.generation
                },
            ) {
                PlaceOutcome::Ready(b) => {
                    counted(count::SHARES);
                    ShareOutcome::Ready(id_of(b))
                }
                PlaceOutcome::Stale => ShareOutcome::Stale,
                PlaceOutcome::Flushed => ShareOutcome::Flushed,
                PlaceOutcome::Tier0Full => ShareOutcome::Tier0Full,
                PlaceOutcome::Full => ShareOutcome::Full,
                PlaceOutcome::TooBig => ShareOutcome::TooBig,
            }
        }
        ShareClaim::Code(c) => {
            let Some((new_id, rec_end)) = (unsafe { file_unready_code(record, tail_ptr, tail, 0) }) else {
                return ShareOutcome::Full;
            };
            let commit = StoreCommit::Code { claim: c, hot_end: None, rec_end };
            match publish(
                new_id,
                missed,
                missed,
                commit,
                extra_live,
                &mut || {
                    crate::execution::take_invalidations(s);
                    s.generation
                },
            ) {
                PlaceOutcome::Ready(b) => {
                    counted(count::SHARES);
                    ShareOutcome::Ready(id_of(b))
                }
                PlaceOutcome::Stale => ShareOutcome::Stale,
                PlaceOutcome::Flushed => ShareOutcome::Flushed,
                PlaceOutcome::Full | PlaceOutcome::Tier0Full => ShareOutcome::Full,
                PlaceOutcome::TooBig => ShareOutcome::TooBig,
            }
        }
    }
}
/// Frame-keyed plan step 1b: translation `t` entered at `rip` with no record.
pub fn shared_at(t: &'static Block, rip: u64, walked: u32) -> Result<&'static Block, usize> {
    if !crate::cache_s1::shared_at_ok(t, rip, walked) {
        counted(count::INSTANCE_REFUSED);
        return Err(natemu_abi::execution::refusal::PLACE);
    }
    counted(count::INSTANCES);
    unsafe { entered_slot(rip).write([rip, t.source_gpa[0], t.source_gpa[1], 0]) };
    control().entered_any = 1;
    Ok(t)
}
/// Frame-keyed plan step 1b: whether a shared translation was last entered at `rip` from other frames than `frame` (`u64::MAX`:
/// the fetch faults now) and, when known, `second` (the next page's frame), or `global` holds now (shared code is for
/// non-global mappings only), which forgets it (`forget`; the fast paths only look, leaving the count to the full path): the
/// remap a stale instance's revalidation found ([`Control::remapped`]).
pub fn entered_moved(rip: u64, frame: u64, second: Option<u64>, global: bool, forget: bool) -> bool {
    if control().entered_any == 0 {
        return false;
    }
    let at = entered_slot(rip);
    let [r, f0, f1, _] = unsafe { at.read() };
    let moved = r == rip
        && (f0 != frame & !0xfff || global || second.is_some_and(|g| f1 != u64::MAX && f1 != g & !0xfff));
    if moved && forget {
        unsafe { at.write([0; 4]) };
    }
    moved
}
fn entered_slot(rip: u64) -> *mut [u64; 4] {
    let h = rip.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    lookup_area::<[u64; 4]>(area::ENTERED_AT).wrapping_add((h >> (64 - area::ENTERED_ENTRIES.trailing_zeros())) as usize)
}
/// Frame-keyed plan step 1b: the record stage 3 filed as `t`'s instance at `rip` (`source_gpa` its frames there, `walked` as
/// for [`place`]), made only for the reuse check's comparison ([`REUSE_CHECK`]): `t`'s link-point targets moved to `rip`.
/// Never filed: its `shared` names `id_of(t)`.
pub fn virtual_instance(t: &Block, rip: u64, source_gpa: [u64; 2], _walked: u32) -> Block {
    let mut links = t.links;
    for p in links.iter_mut().filter(|p| p.offset != 0) {
        p.target = pic::moved(p.target, t.rip, rip, bits32(t.context));
    }
    Block {
        rip,
        source_gpa,
        code_size: 0,
        sites_count: 0,
        flags: INSTANCE | t.flags & STI_FIRST,
        dispatch_exit: 0,
        links,
        shared: id_of(t),
        hot: 0,
        hot_size: 0,
        hot_body: 0,
        patch: [0; MAX_LINK_POINTS],
        state: area::BLOCK_READY,
        ..*t
    }
}
/// Frame-keyed plan 8.2: guarded blocks are placed (the host did not turn them off, and no check or study mode compares or
/// counts what plain links would do: the reuse check, a page-record check mode, the PIC tests and `pic-count`).
pub fn guards_on() -> bool {
    let c = control();
    c.guards_off == 0
        && c.reuse != REUSE_CHECK
        && c.pages == natemu_abi::execution::cache::PAGES_ON
        && c.pic_test == 0
        && !cfg!(feature = "pic-count")
}
fn ctlb_table() -> *mut u64 {
    lookup_area::<u64>(area::CTLB)
}
fn ctlb_list() -> *mut u32 {
    lookup_area::<u32>(area::CTLB_LIST)
}
/// Frame-keyed plan 8.2: the code TLB gets guarded block `b`'s page when current validated `walked` evidence confirms
/// it; `WALK_LARGE` comes strictly from the caller's validated walk (`walked`), never retained `L1_OWNERS`.
///
/// U6: `rip` is the address the block is entered at: its own, or for a position-independent translation the
/// address of this entry (its page is the one the stub will ask for).
pub fn ctlb_fill(b: &Block, rip: u64, walked: u32) {
    if b.flags & GUARDED == 0 || b.flags & DEAD != 0 || !guards_on() {
        return;
    }
    // U6: the dead stub the last guard miss came from forwards to this block, if it is its successor.
    let dead = core::mem::take(&mut control().guard_dead_stub);
    if dead != 0 {
        forward(dead, b);
    }
    if area::guard_global(b.rip) {
        return gtlb_fill(b, walked);
    }
    if !area::ctlb_frame_ok(rip, b.source_gpa[0]) {
        return;
    }
    // PCID stage 3 (design 2.7): a fetch translation through a global leaf may be saved with its slot; an INVLPG of its
    // region under any PCID must reach it (the slot's global filter, which drops the slot whole). Marked before the
    // entry is looked at: an entry already there may have been filled through a non-global leaf.
    if walked & WALK_GLOBAL != 0 {
        control().ctlb_globals |= 1 << ((rip >> 21) & 63);
        crate::tables::mark_global(rip);
    }
    let slot = area::ctlb_slot(rip);
    // U3 (guard A): the entry holds the frame's generation as this vCPU read it after its mark: `admit` just found it
    // equal to the record's, so the record's it is. Filled under the same rules as an L1 entry, and listed on the
    // frame's chain like one, so a kill of the frame drains it (sequence E).
    let entry = area::ctlb_entry(rip, b.source_gpa[0], b.page_generations[0]);
    let at = ctlb_table().wrapping_add(slot);
    let old = unsafe { at.read() };
    if old == entry {
        return;
    }
    let page = (b.source_gpa[0] >> 12) as usize;
    if page < pages() {
        // (No room even after the arena is rebuilt, which empties the code TLB: the stub misses until a fill finds
        // room; the block itself is entered at its body by the resident.)
        if control().l1_arena_used + 1 > l1_arena_cap() && !compact_l1_arena(1) {
            return;
        }
        let arena = unsafe { core::slice::from_raw_parts_mut(l1_arena_item(0), area::L1_ARENA_ITEMS) };
        let (mut h, mut used) = (unsafe { head(page).read() }, control().l1_arena_used);
        crate::cache_s1::l1_arena_push(&mut h, arena, &mut used, area::CTLB_ITEM as usize, 0, slot as u32);
        control().l1_arena_used = used;
        unsafe {
            head(page).write(h);
            *summary(area::CODE_PAGES).add(page / MASK_PAGES_PER_WORD / 64) |= 1 << (page / MASK_PAGES_PER_WORD % 64);
        }
    }
    let c = control();
    let old = unsafe { at.read() };
    if old == 0 {
        match crate::cache_s1::ctlb_empty_fill_step(c.ctlb_listed) {
            crate::cache_s1::CtlbFillStep::Append => {
                unsafe { ctlb_list().add(c.ctlb_listed as usize).write(slot as u32) };
                c.ctlb_listed += 1;
            }
            crate::cache_s1::CtlbFillStep::CompactThenAppend => {
                compact_ctlb_list(c);
                if (c.ctlb_listed as usize) < area::CTLB_LIST_ENTRIES {
                    unsafe { ctlb_list().add(c.ctlb_listed as usize).write(slot as u32) };
                    c.ctlb_listed += 1;
                }
            }
            crate::cache_s1::CtlbFillStep::SkipOverflowed => {}
        }
    } else {
        c.ctlb_conflicts += 1;
    }
    if walked & WALK_LARGE != 0 {
        let (w, bit) = region(rip >> 21);
        c.ctlb_regions[w] |= bit;
    }
    unsafe { at.write(entry) };
    c.ctlb_fills += 1;
}
/// Compacts `ctlb_list` directly from live non-zero slots in `ctlb_table`, eliminating cleared/duplicate entries.
#[inline(never)]
fn compact_ctlb_list(c: &mut area::Control) {
    let list = ctlb_list();
    let table = ctlb_table();
    let mut live = 0usize;
    for slot in 0..area::CTLB_ENTRIES {
        if unsafe { table.add(slot).read() } != 0 {
            if live < area::CTLB_LIST_ENTRIES {
                unsafe { list.add(live).write(slot as u32) };
            }
            live += 1;
        }
    }
    c.ctlb_listed = crate::cache_s1::ctlb_after_compact(live);
}
/// PCID stage 3: the saved code TLB's header words (in the slot's save pages, [`natemu_abi::shadow::code_save`]): the
/// count (`u64::MAX`: nothing saved), three tags, the 2 MiB region filter, the regions filled through global leaves
/// ([`Control::ctlb_globals`]); the slots at byte 4096 (u32), the entries at `4096 + cap * 4` (u64).
const SAVE_COUNT: usize = 0;
const SAVE_TAGS: usize = 1;
const SAVE_REGIONS: usize = 4;
const SAVE_GLOBALS: usize = 20;
const SAVE_SLOTS: usize = 4096;
/// PCID stage 3 (docs/restructure/pcid-stage3.md): this vCPU's code TLB at a CR3 load that leaves the slot it is for (the
/// caller empties the table after, as at every load), saved at `save` (up to `cap` entries) with `tags`: the listed
/// slots' entries (a slot since emptied by an INVLPG, a #PF or a kill is left out) and the region filter; nothing when
/// the compacted live entries exceed `cap`.
pub fn ctlb_save(save: *mut u64, cap: usize, tags: [u64; 3]) {
    use area::pcid_code::*;
    let c = control();
    let mut listed = c.ctlb_listed as usize;
    if listed == 0 {
        unsafe { save.add(SAVE_COUNT).write(u64::MAX) };
        return;
    }
    // (The outgoing slot's filter covers its code TLB's global fills: saved with its record by the switch after.)
    crate::tables::mark_globals(c.ctlb_globals);
    if listed > cap {
        compact_ctlb_list(c);
        listed = c.ctlb_listed as usize;
        if listed == 0 {
            unsafe { save.add(SAVE_COUNT).write(u64::MAX) };
            return;
        }
        if listed > cap {
            unsafe { save.add(SAVE_COUNT).write(u64::MAX) };
            c.pcid_code[OVERFLOWED] += 1;
            return;
        }
    }
    let slots = save.cast::<u8>().wrapping_add(SAVE_SLOTS).cast::<u32>();
    let entries = save.cast::<u8>().wrapping_add(SAVE_SLOTS + cap * 4).cast::<u64>();
    let mut n = 0;
    for k in 0..listed {
        let slot = unsafe { ctlb_list().add(k).read() };
        let entry = unsafe { ctlb_table().add(slot as usize).read() };
        if entry != 0 {
            unsafe {
                slots.add(n).write(slot);
                entries.add(n).write(entry);
            }
            n += 1;
        }
    }
    unsafe {
        for (i, t) in tags.into_iter().enumerate() {
            save.add(SAVE_TAGS + i).write(t);
        }
        for (i, r) in c.ctlb_regions.into_iter().enumerate() {
            save.add(SAVE_REGIONS + i).write(r);
        }
        save.add(SAVE_GLOBALS).write(c.ctlb_globals);
        save.add(SAVE_COUNT).write(n as u64);
    }
    c.pcid_code[SAVES] += 1;
}
/// PCID stage 3: restores the code TLB saved at `save` (up to `cap` entries) into this vCPU's (empty after the load's
/// clear) when its tags are `tags` (the vCPU's full shadow epoch, the slot's epoch, [`Control::ctlb_gen`]: nothing of
/// the slot went since, and no code-side reset came): its entries, listed again, and its region filter.
///
/// Each entry is admitted again as `admit` admits a record: its frame's code generation now (low 16 bits) must be the
/// one it holds, no wrap latched, and the frame still marked by this vCPU. A guard stub compares an entry with the
/// generation it was placed under, not the frame's current one: a kill protects through the drain of the tables then
/// current (sequence E), which never reaches a saved copy, so an entry of a frame killed while its slot waited would
/// enter the dead block. A kill that bumps after this read kicks this vCPU, whose drain finds the entry by the frame's
/// chain: its items stay until a drain of that frame (after a bump) or an arena rebuild (which moves `ctlb_gen`).
pub fn ctlb_restore(save: *mut u64, cap: usize, tags: [u64; 3]) {
    use area::pcid_code::*;
    let n = unsafe { save.add(SAVE_COUNT).read() };
    if n == u64::MAX || n as usize > cap.min(area::CTLB_LIST_ENTRIES) {
        return;
    }
    let c = control();
    if (0..3).any(|i| unsafe { save.add(SAVE_TAGS + i).read() } != tags[i]) {
        unsafe { save.add(SAVE_COUNT).write(u64::MAX) };
        c.pcid_code[STALE] += 1;
        return;
    }
    let slots = save.cast::<u8>().wrapping_add(SAVE_SLOTS).cast::<u32>();
    let entries = save.cast::<u8>().wrapping_add(SAVE_SLOTS + cap * 4).cast::<u64>();
    let gens = page_gens();
    let wrapped = gen_wrapped() != 0;
    let live = |entry: u64| {
        !wrapped
            && area::ctlb_frame(entry).is_some_and(|f| {
                gens.get(f as usize).is_some_and(|g| {
                    let g = g.load(SeqCst);
                    g != area::store::GEN_ROLLED && u64::from(g) & 0xffff == entry >> 48
                }) && marked(f << 12)
            })
    };
    let mut restored = 0;
    for k in 0..n as usize {
        let (slot, entry) = unsafe { (slots.add(k).read(), entries.add(k).read()) };
        if !live(entry) {
            c.pcid_code[KILLED] += 1;
            continue;
        }
        let at = ctlb_table().wrapping_add(slot as usize & (area::CTLB_ENTRIES - 1));
        if unsafe { at.read() } == 0 && (c.ctlb_listed as usize) < area::CTLB_LIST_ENTRIES {
            unsafe {
                at.write(entry);
                ctlb_list().add(c.ctlb_listed as usize).write(slot);
            }
            c.ctlb_listed += 1;
            c.pcid_code[ENTRIES] += 1;
            restored += 1;
        }
    }
    if restored != 0 {
        for i in 0..16 {
            c.ctlb_regions[i] |= unsafe { save.add(SAVE_REGIONS + i).read() };
        }
        c.ctlb_globals |= unsafe { save.add(SAVE_GLOBALS).read() };
    }
    unsafe { save.add(SAVE_COUNT).write(u64::MAX) };
    c.pcid_code[RESTORES] += 1;
}
/// PCID check mode: each listed user code-TLB entry's linear page and frame (its page number), the list not overflowed.
pub fn ctlb_entries(mut f: impl FnMut(u64, u64)) {
    let c = control();
    let listed = c.ctlb_listed as usize;
    if listed > area::CTLB_LIST_ENTRIES {
        return;
    }
    for k in 0..listed {
        let slot = unsafe { ctlb_list().add(k).read() } as u64;
        let entry = unsafe { ctlb_table().add(slot as usize).read() };
        if entry == 0 {
            continue;
        }
        let x = (entry & ((1 << 48) - 1)) - 1;
        f((x >> 28) << 27 | slot << 12, x & ((1 << 27) - 1));
    }
}
/// Frame-keyed plan 8.2: the code TLB emptied (a CR3 load, a global flush, a reset): the listed slots, or the whole table when
/// the list overflowed.
fn ctlb_clear() {
    let c = control();
    c.ctlb_globals = 0;
    if c.ctlb_listed == 0 {
        c.ctlb_regions = [0; 16];
        return;
    }
    if c.ctlb_listed as usize > area::CTLB_LIST_ENTRIES {
        unsafe { ptr::write_bytes(ctlb_table(), 0, area::CTLB_ENTRIES) };
    } else {
        for k in 0..c.ctlb_listed as usize {
            unsafe { ctlb_table().add(ctlb_list().add(k).read() as usize).write(0) };
        }
    }
    (c.ctlb_listed, c.ctlb_regions) = (0, [0; 16]);
    c.ctlb_clears += 1;
}
/// U3 (guard A): every code-TLB entry, when the frame chains that list them are rebuilt or dropped. PCID stage 3: no
/// slot's saved code TLB outlives it either ([`Control::ctlb_gen`]).
fn ctlb_clear_all() {
    gtlb_clear();
    let c = control();
    c.ctlb_gen += 1;
    c.ctlb_globals = 0;
    if c.ctlb_listed != 0 {
        unsafe { ptr::write_bytes(ctlb_table(), 0, area::CTLB_ENTRIES) };
        (c.ctlb_listed, c.ctlb_regions) = (0, [0; 16]);
        c.ctlb_clears += 1;
    }
}
/// U3 (guard A): a guard stub missed, and its `adr` left its own address (`x1`, the stub's word at
/// [`area::GUARD_MISS_ADR`]) for this: counted, and apart when the stub's block is dead by generation (its page was
/// written since: the miss is the kill taking effect, and the dispatcher finds the page's new block), which is what
/// forwarding would remove.
pub fn guard_missed(x1: u64) -> Option<&'static Block> {
    let c = control();
    c.guard_misses += 1;
    c.unified.guard_misses += 1;
    c.guard_dead_stub = 0;
    let b = block_at(x1)?;
    #[cfg(feature = "link-check")]
    if b.flags & GUARDED == 0 || x1 != block_guard_entry(b) + b.guard_miss_adr() {
        crate::execution::halt_native([x1, u64::from(id_of(b)), u64::from(b.flags)], natemu_abi::execution::stop::LINK_CHECK);
    }
    let c = control();
    if b.flags & (GUARDED | TAIL_FLAG) != GUARDED {
        return None;
    }
    if area::guard_global(b.rip) {
        c.unified.guard_misses_global += 1;
    }
    if b.flags & PIC != 0 {
        c.unified.guard_misses_pic += 1;
    }
    if is_dead(b) {
        c.unified.guard_miss_dead += 1;
        // U6: remembered until the miss finds the page's live block ([`ctlb_fill`], [`forward`]).
        c.guard_dead_stub = u64::from(b.code) - u64::from(b.guard_lead());
        return None;
    }
    if is_superseded(b) {
        c.guard_dead_stub = u64::from(b.code) - u64::from(b.guard_lead());
        return None;
    }
    Some(b)
}
/// U6 (plan U3, forwarding): the guard stub at code-area offset `stub` belongs to a block that is dead by generation,
/// and `live` is the block this vCPU just admitted after a miss there. If `live` is its successor (the same RIP and
/// context, guarded, and of an x87 guess every source linked to the dead block admits), the stub's first word, the
/// reserved `nop`, becomes `b live's stub`: a source still linked to the dead block then reaches the live one's check
/// with no resident trip.
///
/// Sound: whoever branches to the dead stub runs in its context to enter its RIP (a link's source is of the target's
/// context; the dead block's L1 entries are drained and never filled again), and the live stub checks everything
/// about entering `live` on the vCPU that arrives (its page, frame and generation in that vCPU's code TLB). Only a
/// dead stub forwards: a live one that missed for a remap still serves the address spaces it is right for. Dead by
/// generation is for good (until the flush that takes both blocks). The word is written as a direct link is
/// ([`link`], sequence G): by [`patch`], only while no vCPU has a breakpoint armed or a limit in `live`, and only
/// once every other vCPU has passed its resident since `live`'s code was synchronized.
fn forward(stub: u64, live: &Block) {
    let live = code_of(live);
    let Some(dead) = block_at(exec_code_va() + stub) else { return };
    if !tier0_chunk_live(live) {
        return;
    }
    // (U6: stub to stub of one kind. An absolute block's forwards to the live block of its RIP. A
    // position-independent translation's, which is entered with x0 = the RIP to run at, forwards to the live
    // translation of its page offset: that stub checks x0's page against its own frame. Never across kinds: an
    // absolute stub is reached by trampolines that leave no RIP in x0, and checks one page only.)
    let pic = dead.flags & PIC != 0;
    let successor = crate::cache_s1::guard_forward_successor(
        dead,
        live,
        stub,
        state_acquire(dead),
        gens_live(dead),
        is_dead(live),
    );
    if !successor {
        control().unified.forward_none[0] += 1;
        return;
    }
    let same_tier0_half = !is_tier0_partitioned()
        || (dead.flags & TIER0 == 0)
        || (live.flags & TIER0 == 0)
        || {
            let h = unsafe { &*store_header() };
            area::store::tier0_record_half(id_of(dead), h.tier0_rec_base, h.total_record_limit)
                == area::store::tier0_record_half(id_of(live), h.tier0_rec_base, h.total_record_limit)
        };
    let to = u64::from(live.code).wrapping_sub(u64::from(live.guard_lead()));
    // (Out of reach first: the checked word is no direct link, and needs neither the limits nor the peers' sync, as a
    // checked link does not in [`link`]. `debug.translation.guard_far_test` takes every successor as out of reach, and
    // cross-tier / cross-half pairs must never branch directly across independent Tier-0 reclamation.)
    let reach = crate::cache_s1::guard_forward_branch(
        dead.flags,
        live.flags,
        same_tier0_half,
        control().guard_far_test,
        stub,
        to,
    );
    let Some(b) = reach else {
        control().unified.forward_none[4] += 1;
        if !gens_live(dead) {
            check_stub(dead, stub);
        }
        return;
    };
    // (As [`link`]: counted before the limits are read.)
    unsafe { AtomicU64::from_ptr(&raw mut (*store_header()).direct_links) }.fetch_add(1, SeqCst);
    if armed_count().load(SeqCst) != 0 || if pic { any_limit() } else { limited(live.rip, live.guest_bytes) } {
        control().unified.forward_none[1] += 1;
        return;
    }
    let waits = if live.stamp == 0 { 0 } else { behind(live.stamp) };
    if live.stamp == 0 || waits != 0 {
        control().unified.forward_none[2] += 1;
        nudge_behind(waits);
        return;
    }
    const NOP: u32 = 0xd503_201f;
    let made = word(stub) == NOP && patch(stub, NOP, b);
    let u = &mut control().unified;
    if made {
        u.guard_forwards += 1;
    } else {
        u.forward_none[3] += 1;
    }
}
/// U6: dead guard stub `stub` (of `dead`, a successor's forward found out of `b` reach: the store placed the page's
/// new code in another region) is made checked: its miss's last word, `b GUARD_MISS` (x0 the RIP by then, x1 and x2
/// scratch), becomes `b` the dispatcher slot of `dead`'s context in the head of the stub's own region. Its sources
/// then look the RIP up in the arriving vCPU's L1, as a checked exit does, instead of a resident trip at every pass.
///
/// Sound as a checked link is ([`link`], the far case): whoever reaches the stub runs in `dead`'s context (a link's
/// source is of its target's context; `dead`'s L1 entries are drained and never filled again), at a block boundary
/// with x0 the RIP to run at, exactly as at `GUARD_MISS`, which is the dispatcher's own miss; the slot finds in this
/// vCPU's L1 only what the resident filled for it there, and misses to the same resident path otherwise. Both words
/// are `b` (`patchable`), written once by [`patch`]; dead by generation is for good, so the stub is never entered for
/// its own block again. A stub that a REP self-exit links reached the resident by `GUARD_MISS`'s miss already, which
/// does not see the self-exit either. Neither the limits nor the peers' sync are asked ([`forward`]): the word is no
/// direct link, and the slot it reaches is the head's, synchronized since the start.
///
/// Not a hang: a peer whose L1 still holds `dead`'s entry (the kill drains it at the kick it sends, which takes a
/// moment to land) may go round slot -> its L1 entry -> the dead stub's guard miss -> slot for as long as that kick
/// takes, microseconds; the kick stops it, its resident drains the entry, and the next pass misses to the resident.
fn check_stub(dead: &Block, stub: u64) {
    let at = stub + if dead.flags & PIC != 0 { 60 } else { 56 };
    let k = vm_slot(dead.context);
    if k == 0 {
        return;
    }
    let reach = crate::cache_s1::branch_in_reach;
    if let (Some(miss), Some(slot)) =
        (reach(at, area::head_at(at, area::GUARD_MISS as u64)), reach(at, area::head_at(at, slot_at(k))))
        && word(at) == miss
        && patch(at, miss, slot)
    {
        control().unified.guard_checked += 1;
    }
}
fn gtlb_table() -> *mut u64 {
    lookup_area::<u64>(area::GTLB)
}
/// U6: whether blocks of global pages get guard stubs (wherever guards are on).
pub fn gtlb_on() -> bool {
    guards_on()
}
/// U6: the global-page code TLB gets guarded supervisor block `b`'s page, when this vCPU's walk of it (`walked`) found
/// a global leaf: the same evidence, at the same moment, as a global L1 entry is filled on ([`fill_l1`]), and emptied
/// by every event that empties one (INVLPG and #PF of the page or its large leaf's region, a flush of global
/// translations, a reset), so a slot says no more than "this vCPU's TLB may hold this global translation for a
/// supervisor fetch". It carries the frame's generation as the user code TLB's entry does, is listed on the frame's
/// chain, and is drained with it. A walk that found no global leaf (the kernel's text mapped non-global on this
/// vCPU) fills nothing: the stub misses and the resident enters the block as it would any unguarded one.
fn gtlb_fill(b: &Block, walked: u32) {
    if walked & WALK_GLOBAL == 0 || user(b.context) || !area::gtlb_frame_ok(b.rip, b.source_gpa[0]) {
        control().unified.gtlb_unfilled += 1;
        return;
    }
    let slot = area::gtlb_slot(b.rip);
    let entry = area::gtlb_entry(b.rip, b.source_gpa[0], b.page_generations[0]);
    let at = gtlb_table().wrapping_add(slot);
    if unsafe { at.read() } == entry {
        return;
    }
    let page = (b.source_gpa[0] >> 12) as usize;
    if page < pages() {
        // (No room even after the arena is rebuilt, which empties both code TLBs: the stub misses until a fill finds
        // room.)
        if control().l1_arena_used + 1 > l1_arena_cap() && !compact_l1_arena(1) {
            return;
        }
        let arena = unsafe { core::slice::from_raw_parts_mut(l1_arena_item(0), area::L1_ARENA_ITEMS) };
        let (mut h, mut used) = (unsafe { head(page).read() }, control().l1_arena_used);
        crate::cache_s1::l1_arena_push(&mut h, arena, &mut used, area::GTLB_ITEM as usize, 0, slot as u32);
        control().l1_arena_used = used;
        unsafe {
            head(page).write(h);
            *summary(area::CODE_PAGES).add(page / MASK_PAGES_PER_WORD / 64) |= 1 << (page / MASK_PAGES_PER_WORD % 64);
        }
    }
    let c = control();
    if walked & WALK_LARGE != 0 {
        let (w, bit) = region(b.rip >> 21);
        c.gtlb_regions[w] |= bit;
    }
    c.gtlb_any = 1;
    let g = slot >> area::GTLB_DIRTY_SHIFT;
    c.gtlb_dirty[g >> 6] |= 1u64 << (g & 63);
    unsafe { at.write(entry) };
    c.unified.gtlb_fills += 1;
}
/// U6: the global-page code TLB emptied: a flush of global translations ([`tlb`]), a reset, or the frame arena
/// rebuilt or dropped (its items went with it).
fn gtlb_clear() {
    let c = control();
    if c.gtlb_any != 0 {
        for w in 0..area::GTLB_DIRTY_WORDS {
            let mut bits = c.gtlb_dirty[w];
            if bits == 0 {
                continue;
            }
            c.gtlb_dirty[w] = 0;
            while bits != 0 {
                let b = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let base = ((w << 6) | b) << area::GTLB_DIRTY_SHIFT;
                unsafe { ptr::write_bytes(gtlb_table().add(base), 0, area::GTLB_DIRTY_GROUP) };
            }
        }
        (c.gtlb_any, c.gtlb_regions) = (0, [0; 16]);
        c.unified.gtlb_clears += 1;
    }
    #[cfg(feature = "link-check")]
    {
        if c.gtlb_dirty != [0; area::GTLB_DIRTY_WORDS] {
            crate::execution::halt_native([line!() as u64, 0, 0], natemu_abi::execution::stop::LINK_CHECK);
        }
        for k in 0..area::GTLB_ENTRIES {
            if unsafe { gtlb_table().add(k).read() } != 0 {
                crate::execution::halt_native([line!() as u64, 1, k as u64], natemu_abi::execution::stop::LINK_CHECK);
            }
        }
    }
}
/// U6: INVLPG or #PF at `address` (SDM Vol.3 4.10.4.1: both drop the address's translations, global ones included):
/// the slot of its page, whatever page it holds, and every slot of its 2 MiB region when a large leaf filled one
/// there (the slots of a region's 512 pages are 512 different ones).
fn gtlb_invalidate(address: u64) {
    let c = control();
    // (Only an upper-half address has entries here, [`area::gtlb_frame_ok`]: a user address's #PF, by far the most of
    // these events, would only empty the slot of a kernel page that shares its low page-number bits.)
    if c.gtlb_any == 0 || !area::guard_global(address) {
        return;
    }
    unsafe { gtlb_table().add(area::gtlb_slot(address)).write(0) };
    let (w, bit) = region(address >> 21);
    if c.gtlb_regions[w] & bit != 0 {
        let base = address & !((2 << 20) - 1);
        for page in 0..512u64 {
            unsafe { gtlb_table().add(area::gtlb_slot(base + (page << 12))).write(0) };
        }
    }
    c.unified.gtlb_invalidated += 1;
}
/// Frame-keyed plan 8.2: INVLPG or #PF at `address` (SDM Vol.3 4.10.4.1): the slot of its page, whatever page it holds (a
/// slot may hold another page's entry: emptying it is only conservative), and every slot of its 2 MiB region when a large
/// leaf filled one there. Unconditional: a guarded block not current is reachable through the table alone.
fn ctlb_invalidate(address: u64) {
    gtlb_invalidate(address);
    let c = control();
    if c.ctlb_listed == 0 {
        return;
    }
    unsafe { ctlb_table().add(area::ctlb_slot(address)).write(0) };
    let (w, bit) = region(address >> 21);
    if c.ctlb_regions[w] & bit != 0 {
        let base = address & !((2 << 20) - 1);
        for page in 0..512u64 {
            unsafe { ctlb_table().add(area::ctlb_slot(base + (page << 12))).write(0) };
        }
    }
    c.ctlb_listed = crate::cache_s1::ctlb_after_clear(c.ctlb_listed);
    c.ctlb_invalidated += 1;
}
/// Frame-keyed plan 8.2: the guard stub's bytes for a block placed now for `rip` (`guest_bytes` long, from `source_gpa`,
/// `walked` its fetch translation's flags) under `context`: [`GUARD_LEAD`] for an absolute block of a user context on one
/// linear page through a non-global leaf whose frame and address an entry can say ([`area::ctlb_frame_ok`]); else 0.
fn guard_lead(rip: u64, guest_bytes: u32, context: u64, source_gpa: [u64; 2], walked: u32) -> u32 {
    let one_page = rip >> 12 == rip.wrapping_add(u64::from(guest_bytes).max(1) - 1) >> 12;
    let fits = guards_on()
        && user(context)
        && walked & WALK_GLOBAL == 0
        && one_page
        && source_gpa[1] == u64::MAX
        && area::ctlb_frame_ok(rip, source_gpa[0]);
    // U6: or a block of a supervisor context on one upper-half page through a global leaf, guarded by the
    // global-page code TLB ([`gtlb_fill`]). (64-bit code only: 32-bit code has no upper half.)
    let global = gtlb_on()
        && !user(context)
        && !bits32(context)
        && walked & WALK_GLOBAL != 0
        && one_page
        && source_gpa[1] == u64::MAX
        && area::guard_global(rip)
        && area::gtlb_frame_ok(rip, source_gpa[0]);
    if fits || global { GUARD_LEAD } else { 0 }
}
/// Frame-keyed plan 8.2: writes guarded block `b`'s stub (its record as it is filed: `code`, its entry) in the [`GUARD_LEAD`]
/// bytes before its code. It loads the code-TLB slot of `b`'s page (x28 + the table's distance, [`area::ctlb_delta`]) and
/// enters `b` only if it holds the entry of `b`'s page and frame; otherwise it exits to [`area::GUARD_MISS`] (a dispatcher miss
/// the resident counts apart) with x0 = `b`'s RIP. No word writes NZCV (guest flags live there across every exit); x1 and x2 are dead at every exit, as the dispatcher
/// slots' use shows.
///
/// ```text
/// add/sub x1, x28, #pages, lsl #12;  ldr x1, [x1, #off]
/// movz x2, #e0;  movk x2, #e1, lsl #16;  movk x2, #e2, lsl #32;  eor x1, x1, x2;  cbnz x1, miss;  b entry
/// miss: movz x0, #r0;  movk x0, #r1, lsl #16;  movk x0, #r2, lsl #32;  b DISPATCH_MISS
/// ```
fn write_guard(b: &Block) {
    if b.flags & GUARDED == 0 {
        return;
    }
    // (U6: a position-independent translation's stub is [`area::guard_words_pic`]'s, before its own lead.)
    let at = u64::from(b.code) - u64::from(b.guard_lead());
    let words = b.guard_stub(control().guest_state_va);
    let base = code_write_va();
    for (k, w) in words.into_iter().enumerate() {
        unsafe { ((base + at + 4 * k as u64) as *mut u32).write(w) };
    }
}
/// Frame-keyed plan step 1b, under the reuse check: whether translation `t`'s entry at `rip` was compared already
/// ([`area::CHECKED_AT`]).
pub fn entry_checked(t: &Block, rip: u64) -> bool {
    let want = [rip, u64::from(id_of(t))];
    control().checked_any != 0 && (0..area::CHECKED_WAYS).any(|w| unsafe { checked_set(t, rip).add(w).read() } == want)
}
/// Frame-keyed plan step 1b: translation `t`'s entry at `rip` compared (under the reuse check): in its set's first empty way,
/// else in place of its way 0, the others moving down (the oldest goes).
pub fn note_checked(t: &Block, rip: u64) {
    let set = checked_set(t, rip);
    let way = (0..area::CHECKED_WAYS).find(|&w| unsafe { set.add(w).read() }[1] == 0).unwrap_or_else(|| {
        for w in 0..area::CHECKED_WAYS - 1 {
            unsafe { set.add(w).write(set.add(w + 1).read()) };
        }
        area::CHECKED_WAYS - 1
    });
    unsafe { set.add(way).write([rip, u64::from(id_of(t))]) };
    control().checked_any = 1;
}
/// The first way of the set of (`t`, `rip`) in [`area::CHECKED_AT`].
fn checked_set(t: &Block, rip: u64) -> *mut [u64; 2] {
    let sets = area::CHECKED_ENTRIES / area::CHECKED_WAYS;
    let h = (rip ^ u64::from(id_of(t)).rotate_left(40)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    lookup_area::<[u64; 2]>(area::CHECKED_AT).wrapping_add((h >> (64 - sets.trailing_zeros())) as usize * area::CHECKED_WAYS)
}
/// Filter word and bit of linear page `page` in `L1_PAGES` or `L1_GLOBAL_PAGES`.
fn l1_word(base: usize, page: u64) -> *mut u64 {
    lookup_area::<u64>(base).wrapping_add((page as usize & (area::L1_FILTER_BITS - 1)) / 64)
}
fn l1_bit(page: u64) -> u64 {
    1 << (page % 64)
}
/// Marks `rip`'s page(s) (and 2 MiB region(s) when `large`) in the non-global (`L1_PAGES`/`l1_regions`) or global
/// (`L1_GLOBAL_PAGES`/`l1_global_regions`) private filter.
fn l1_filter_mark(global: bool, large: bool, rip: u64, guest_bytes: u32) {
    let last = rip.wrapping_add(u64::from(guest_bytes).max(1) - 1);
    let c = control();
    let (base, regions, any) = if global {
        (area::L1_GLOBAL_PAGES, &mut c.l1_global_regions, &mut c.l1_global_any)
    } else {
        (area::L1_PAGES, &mut c.l1_regions, &mut c.l1_any)
    };
    for page in [rip >> 12, last >> 12] {
        unsafe { *l1_word(base, page) |= l1_bit(page) };
    }
    if large {
        for r in [rip >> 21, last >> 21] {
            let (w, bit) = region(r);
            regions[w] |= bit;
        }
    }
    *any = 1;
}
fn l1_filter_clear_local() {
    let c = control();
    if c.l1_any != 0 {
        unsafe { ptr::write_bytes(lookup_area::<u8>(area::L1_PAGES), 0, area::L1_FILTER_BYTES) };
        (c.l1_regions, c.l1_any) = ([0; 16], 0);
    }
}
fn l1_filter_clear_all() {
    l1_filter_clear_local();
    let c = control();
    if c.l1_global_any != 0 {
        unsafe { ptr::write_bytes(lookup_area::<u8>(area::L1_GLOBAL_PAGES), 0, area::L1_FILTER_BYTES) };
        (c.l1_global_regions, c.l1_global_any) = ([0; 16], 0);
    }
}
/// PIC study stage 3: the word at offset `o` of `t`'s code with its link points' words as admitted (their first words and,
/// for every link point, `svc #LINK` after the move): what its static proof reads ([`pic::proved`]) while links patch it.
pub fn unlinked_word(t: &Block, o: usize) -> u32 {
    let o = o as u64;
    for p in t.links.iter().filter(|p| p.offset != 0) {
        if o == u64::from(p.offset) {
            return p.word;
        }
        if o == svc_slot(t, p) {
            return pic::SVC_LINK;
        }
    }
    // (A probing split stub's branch, which the resident points at its shared probe: the placeholder it was admitted as.)
    if probe_branch(u64::from(t.code) + o) {
        return natemu_abi::execution::DISPATCH_PLACEHOLDER;
    }
    // (Split-check plan step A: its `adr`, which a split block's hot copy has the probe return to, [`admitted_adr`].)
    if let Some(w) = admitted_adr(t, o) {
        return w;
    }
    word(u64::from(t.code) + o)
}
/// The word at code-area offset `at` is a `b` into the shared probes: a probing split stub's second word as the resident
/// points it ([`point_probes`]; every other branch of a block goes inside it, to a block or to the dispatcher). (In the
/// head alias of the word's region: by its head offset.)
pub fn probe_branch(at: u64) -> bool {
    area::is_probe_branch(word(at), at)
}
/// The block whose code `b` runs: an [`INSTANCE`]'s translation, else `b`.
pub fn code_of(b: &Block) -> &'static Block {
    if b.flags & INSTANCE != 0 {
        block_by_id(b.shared)
    } else {
        unsafe { &*(b as *const Block) }
    }
}
/// PIC study stage 3: the address the running block `b` (its code's, [`block_at`]) runs for: a [`PIC`] translation's, the
/// page base slot plus its page offset (the instance it was entered for; the resident checks the slot only where it links,
/// `accepted`); any other block's, its own.
pub fn running_rip(b: &Block) -> u64 {
    if b.flags & PIC == 0 {
        return b.rip;
    }
    let slot = unsafe {
        (natemu_abi::execution::FRAME_VA as *const u64)
            .byte_add(natemu_abi::execution::frame::PAGE_BASE as usize)
            .read_volatile()
    };
    // (32-bit code's adds build its addresses modulo 2^32, whatever the slot's high half: a forged slot's too.)
    let rip = slot & !0xfff | b.rip & 0xfff;
    if bits32(b.context) { rip & 0xffff_ffff } else { rip }
}
/// PIC study stage 2, under the check ([`REUSE_CHECK`]): a position-independent block's literal slots (the tail's RIP,
/// left as the template's in its copies) hold a non-canonical value, so code that read one would be caught by the
/// suites (the tail-literal test: none does).
fn poison(b: &Block, code: &mut [u8]) {
    if control().reuse != REUSE_CHECK {
        return;
    }
    for &r in relocs(b)
        .iter()
        .filter(|&&r| r & natemu_abi::execution::RELOC_MOVE == 0)
    {
        let at = (r >> 6) as usize * 4;
        code[at..at + 8].copy_from_slice(&POISON.to_le_bytes());
    }
}
/// The crash tripwire ([`Control::trip`]): one user-mode fault at `rip` in block `b` (the code that ran: a shared
/// translation's when shared).
pub fn trip(b: &Block, rip: u64, vector: u64, cr2: u64, cr3: u64) {
    let c = control();
    let targets = b
        .links
        .iter()
        .enumerate()
        .fold(0, |t, (k, p)| t | (p.target & 0xffff) << (16 * k));
    let (flags, code_rip) = (u64::from(b.flags) | u64::from(b.shared) << 32, b.rip);
    let slot = unsafe {
        (natemu_abi::execution::FRAME_VA as *const u64)
            .byte_add(natemu_abi::execution::frame::PAGE_BASE as usize)
            .read_volatile()
    };
    c.trip[c.trip_count as usize % c.trip.len()] =
        [rip, vector, cr2, flags, code_rip, slot, cr3, targets];
    c.trip_count += 1;
}
/// [`poison`]'s value.
pub const POISON: u64 = 0x8000_dead_beef_0000;
/// PIC study (`pic-count` builds): a user block's first frame met at its first linear page in this TLB epoch (one address space): counted
/// ([`count::ALIASES`]) when the frame was last met at another linear page in the same epoch ([`area::PIC_FRAMES`]).
#[cfg(feature = "pic-count")]
pub fn frame_met(b: &Block) {
    let c = control();
    let frame = b.source_gpa[0] >> 12;
    let i = (frame.wrapping_mul(0x9e37_79b9_7f4a_7c15)
        >> (64 - area::PIC_FRAME_ENTRIES.trailing_zeros())) as usize;
    let at = lookup_area::<[u64; 2]>(area::PIC_FRAMES).wrapping_add(i);
    let now = [(frame + 1) | (c.epoch & 0xffff_ffff) << 32, b.rip >> 12];
    let [key, page] = unsafe { at.read() };
    if key == now[0] && page != now[1] {
        counted(count::ALIASES);
    }
    unsafe { at.write(now) };
}
/// U7: one probe of the shared L2 of kind `k` ([`area::unified::L2_PROBES`]) that read `read` records.
fn l2_probed(k: usize, read: u64) {
    let u = &mut control().unified;
    u.l2_finds[k] += 1;
    u.l2_read[k] += read;
}
/// Unified `shared::Table` template/translation lookup for `(rip, gpa0, context)`.
pub fn template(
    rip: u64,
    gpa0: u64,
    context: u64,
    mut page1: impl FnMut(u64) -> MappedPage,
) -> (Option<&'static Block>, bool) {
    // U7: the frame's probe chain holds one absolute template a key (every other alias is filed under its own
    // address alone). Where that one does not serve (its second page is another frame here, no slot was made), the
    // one this vCPU last published or adopted for the frame key, from its hint table, which a reset empties, so an
    // entry names a record of this epoch.
    let hint = Some(unsafe { hint(gpa0, rip, context).read() }).filter(|&id| {
        if id == 0 || (u64::from(id) << 4) >= active_record_limit() {
            return false;
        }
        let b = block_by_id(id);
        b.flags & TIER0 == 0 && tier0_chunk_live(b)
    });
    let (read, last) = (core::cell::Cell::new(0u64), core::cell::Cell::new(0u32));
    let (id, saw_wrong_page1) = crate::cache_s1::find_template(
        &shared_table(),
        |id| {
            if last.replace(id) != id {
                read.set(read.get() + 1);
            }
            block_by_id(id)
        },
        rip,
        gpa0,
        context,
        control().pic,
        page_gens(),
        &gen_wrapped,
        &mut page1,
        hint,
    );
    let id = id.filter(|&id| {
        let b = block_by_id(id);
        b.flags & TIER0 == 0 && tier0_chunk_live(b)
    });
    let (id, saw_wrong_page1) = if id.is_none() && control().tier0_k != 0 {
        let active = store_tier0_active_half();
        let mut probe_t0 = |half: usize| {
            last.set(0);
            let (t0_id, wrong) = crate::cache_s1::find_template(
                &tier0_table_half(half),
                |id| {
                    if last.replace(id) != id {
                        read.set(read.get() + 1);
                    }
                    block_by_id(id)
                },
                rip,
                gpa0,
                context,
                control().pic,
                page_gens(),
                &gen_wrapped,
                &mut page1,
                None,
            );
            (t0_id.filter(|&tid| tier0_chunk_live(block_by_id(tid))), wrong)
        };
        let (mut t0_id, mut t0_wrong) = probe_t0(active);
        if t0_id.is_none() && is_tier0_partitioned() {
            let other = 1 - active;
            if store_tier0_half_epoch(other) != 0 {
                let (other_id, other_wrong) = probe_t0(other);
                t0_id = other_id;
                t0_wrong |= other_wrong;
            }
        }
        (t0_id, saw_wrong_page1 || t0_wrong)
    } else {
        (id, saw_wrong_page1)
    };
    l2_probed(area::unified::L2_TEMPLATE, read.get());
    (id.map(block_by_id), saw_wrong_page1)
}
/// Frame-keyed plan step 1a: what the old hint table would have given for the same key: whether its entry still names a block
/// that fits. Counting only ([`Control::fkey_lost`]).
pub fn hinted(rip: u64, gpa: u64, context: u64) -> bool {
    let id = unsafe { hint(gpa, rip, context).read() };
    if id == 0 || (u64::from(id) << 4) >= active_record_limit() {
        return false;
    }
    let b = block_by_id(id);
    tier0_chunk_live(b)
        && state_acquire(b) & (BLOCK_READY | BLOCK_DEAD | BLOCK_SUPERSEDED) == BLOCK_READY
        && gens_live(b)
        && b.flags & (DEAD | SYSTEM | STEP | RELOCATABLE | TIER0) == RELOCATABLE
        && b.source_gpa[0] & !0xfff == gpa & !0xfff
        && b.context == context
        && (b.rip ^ rip) & (1 << 63 | 0xfff) == 0
}
/// The hint table's entry for (`gpa`'s frame, `rip`'s half and page offset, `context`): the absolute template this
/// vCPU last published or adopted for the frame key (U7: [`template`]'s candidate; [`hinted`] counts with it).
fn hint(gpa: u64, rip: u64, context: u64) -> *mut u32 {
    let key = (gpa & !0xfff | rip & 0xfff) ^ (rip >> 63) << 62 ^ context.rotate_left(29);
    let i = (key.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (64 - area::HINT_ENTRIES.trailing_zeros()))
        as usize;
    lookup_area::<u32>(area::HINTS).wrapping_add(i)
}
/// Perf chunk 10: places a copy of template `b_id` for `rip`, running the R7 publish sequence.
#[allow(clippy::too_many_arguments)]
pub fn copy(
    b_id: u32,
    rip: u64,
    source_gpa: [u64; 2],
    fetch_gen: [u32; 2],
    walked: u32,
    placed_epoch: u64,
    missed: u64,
    host: &mut impl PlaceHost,
) -> Result<PlaceOutcome, usize> {
    if placed_epoch != missed {
        return Ok(PlaceOutcome::Flushed);
    }
    let b = block_by_id(b_id);
    if state_acquire(b) & (BLOCK_READY | BLOCK_DEAD) != BLOCK_READY
        || !gens_live(b)
        || b.flags & DEAD != 0
    {
        return Ok(PlaceOutcome::Stale);
    }
    if b.flags & PIC != 0 {
        return Err(natemu_abi::execution::refusal::PLACE); // a translation is shared, not copied
    }
    if b.flags & TIER0 != 0 {
        return Err(0); // Tier-0 blocks are recompiled or shared via `cache::share`, never copied as Tier-1
    }
    let run = run_return(b);
    if run.is_some_and(|(o, admitted, split)| {
        let w = word(u64::from(b.code) + o);
        w != admitted && Some(w) != split
    }) {
        return Err(natemu_abi::execution::refusal::PLACE);
    }
    let (h_at, want) = split_point(|o| word(u64::from(b.code) + o), &b.links, b.dispatch_exit, b.code_size, |o| {
        sites(b).iter().any(|s| natemu_abi::code_object::kind::is_stub_kind(s.kind) && u64::from(s.native_offset) == o)
    });
    let lead = guard_lead(rip, b.guest_bytes, b.context, source_gpa, walked);
    let tail = size_of::<Site>() * b.sites_count as usize + 4 * relocs(b).len();
    let rec_need = (size_of::<Block>() + tail) as u64;
    if !fits_empty_store_code(u64::from(b.code_size), lead, rec_need) {
        return Ok(PlaceOutcome::TooBig);
    }
    let Some(claim) = reserve_store_code(u64::from(b.code_size), lead, want) else {
        return Ok(PlaceOutcome::Full);
    };
    let (start, code, hot) = (claim.start, claim.code, claim.hot);
    let mut links = b.links;
    let flags = (b.flags & (RELOCATABLE | MAX_RELOCS << RELOCS_SHIFT | STI_FIRST | UNSHAREABLE))
        | if state_acquire(b) & BLOCK_UNSHAREABLE != 0 { UNSHAREABLE } else { 0 }
        | if lead != 0 { GUARDED } else { 0 };
    unsafe {
        let write_base = code_write_va();
        copy_record(
            (write_base + code) as *mut u8,
            (write_base + u64::from(b.code)) as *const u8,
            b.code_size as usize,
        );
        let at = core::slice::from_raw_parts_mut(
            (write_base + code) as *mut u8,
            b.code_size as usize,
        );
        for p in b.links.iter().filter(|p| p.offset != 0) {
            let o = svc_slot(b, p) as usize;
            at[o..o + 4].copy_from_slice(&pic::SVC_LINK.to_le_bytes());
        }
        if let Some((o, admitted, _)) = run {
            at[o as usize..o as usize + 4].copy_from_slice(&admitted.to_le_bytes());
        }
        for o in sites(b).iter().map(|s| u64::from(s.native_offset)) {
            if let Some(w) = admitted_adr(b, o) {
                at[o as usize..o as usize + 4].copy_from_slice(&w.to_le_bytes());
            }
        }
        let bits32 = natemu_abi::execution::context_bits32(b.context);
        natemu_abi::execution::relocate_code_mode(at, relocs(b), &mut links, b.rip, rip, b.guest_bytes, bits32)?;
        relocate(code, u64::from(b.dispatch_exit), dispatcher_for(b.context));
        point_probes(code, sites(b).iter().copied(), b.context);
    }
    let mut record = Block {
        rip,
        source_gpa,
        code: code as u32,
        owner: vcpu() as u32,
        flags,
        links,
        hot: if hot != u64::MAX { hot as u32 } else { claim.next_seg.hot_used as u32 },
        hot_size: 0,
        hot_body: 0,
        patch: [0; MAX_LINK_POINTS],
        state: area::BLOCK_UNREADY,
        page_generations: [
            fetch_gen[0],
            if source_gpa[1] == u64::MAX { 0 } else { fetch_gen[1] },
        ],
        ..*b
    };
    if hot != u64::MAX {
        (record.hot, record.hot_size) = (hot as u32, h_at);
        if !split(&mut record, sites(b).iter().copied()) {
            (record.hot, record.hot_size, record.hot_body, record.patch) =
                (claim.next_seg.hot_used as u32, 0, 0, [0; MAX_LINK_POINTS]);
        }
    }
    synchronize_code(
        code_write_va() + code,
        exec_code_va() + code,
        b.code_size as usize,
    );
    if lead != 0 {
        write_guard(&record);
        synchronize_code(code_write_va() + start, exec_code_va() + start, lead as usize);
    }
    let Some((new_id, rec_end)) = (unsafe { file_unready_code(record, sites(b).as_ptr().cast(), tail, 0) }) else {
        return Ok(PlaceOutcome::Full);
    };
    let placed_hot_end = {
        let p = block_by_id(new_id);
        (p.hot_size != 0).then(|| p.hot_body() + u64::from(p.hot_size))
    };
    let out = publish_and_prelink(
        new_id,
        placed_epoch,
        missed,
        StoreCommit::Code { claim, hot_end: placed_hot_end, rec_end },
        host,
    );
    #[cfg(feature = "pic-count")]
    if let PlaceOutcome::Ready(p) = out {
        if user(p.context) {
            counted(count::COPIES);
            if !is_unshareable(p) {
                counted(count::COPIES_COVERED);
            }
            frame_met(p);
        } else {
            counted(count::KERNEL_COPIES);
        }
    }
    Ok(out)
}
/// Cross-vCPU reuse (chunk 3): places a block for `rip` under `context` from pool entry `e`, running the R7 publish sequence.
#[allow(clippy::too_many_arguments)]
pub fn copy_pooled(
    e: &natemu_abi::pool::Entry,
    rip: u64,
    context: u64,
    source_gpa: [u64; 2],
    fetch_gen: [u32; 2],
    walked: u32,
    placed_epoch: u64,
    missed: u64,
    host: &mut impl PlaceHost,
) -> Result<PlaceOutcome, usize> {
    if placed_epoch != missed {
        return Ok(PlaceOutcome::Flushed);
    }
    let head = e.code.get(..4).map_or(u32::MAX, |w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]));
    let len = if head % 4 == 0 && (head as usize) <= e.code.len() {
        head as usize
    } else {
        e.code.len()
    };
    let code_size = len as u64;
    let (h_at, want) = split_point(
        |o| e.code.get(o as usize..o as usize + 4).map_or(0, |w| u32::from_le_bytes([w[0], w[1], w[2], w[3]])),
        &e.links,
        e.dispatch_exit,
        len as u32,
        |o| (0..e.sites_count()).any(|i| natemu_abi::code_object::kind::is_stub_kind(e.site(i).kind) && u64::from(e.site(i).native_offset) == o),
    );
    let lead = guard_lead(rip, e.guest_bytes, context, source_gpa, walked);
    let tables = e.tables();
    let sites_bytes = size_of::<Site>() * e.sites_count();
    let mut relocs = [0u32; MAX_RELOCS as usize];
    let Some(count) = crate::cache_s1::filter_pooled_relocs(e.relocs_count(), |i| e.reloc(i), len, &mut relocs) else {
        return Ok(PlaceOutcome::TooBig);
    };
    let relocs_bytes = 4 * count;
    let rec_need = (size_of::<Block>() + sites_bytes + relocs_bytes) as u64;
    if !fits_empty_store_code(code_size, lead, rec_need) {
        return Ok(PlaceOutcome::TooBig);
    }
    let Some(claim) = reserve_store_code(code_size, lead, want) else {
        return Ok(PlaceOutcome::Full);
    };
    let (start, code, hot) = (claim.start, claim.code, claim.hot);
    let mut links = e.links;
    let flags = RELOCATABLE
        | (count as u32) << RELOCS_SHIFT
        | if e.sti_first { STI_FIRST } else { 0 }
        | if lead != 0 { GUARDED } else { 0 };
    unsafe {
        let write_base = code_write_va();
        copy_record(
            (write_base + code) as *mut u8,
            e.code.as_ptr(),
            len,
        );
        let at = core::slice::from_raw_parts_mut((write_base + code) as *mut u8, len);
        let bits32 = natemu_abi::execution::context_bits32(context);
        natemu_abi::execution::relocate_code_mode(at, &relocs[..count], &mut links, e.rip, rip, e.guest_bytes, bits32)?;
        relocate(code, u64::from(e.dispatch_exit), dispatcher_for(context));
        point_probes(code, (0..e.sites_count()).map(|i| e.site(i)), context);
    }
    let mut record = Block { spec: guess_spec((0..e.sites_count()).map(|i| e.site(i))), promote_stub: [0; 2], stamp: 0, adopters: 0, relink_stub: 0, _pad_adopters: 0,
        rip,
        context,
        source_gpa,
        code: code as u32,
        code_size: len as u32,
        sites_count: e.sites_count() as u32,
        guest_bytes: e.guest_bytes,
        owner: vcpu() as u32,
        flags,
        dispatch_exit: e.dispatch_exit,
        rep_exits: e.rep_exits,
        links,
        shared: 0,
        hot: if hot != u64::MAX { hot as u32 } else { claim.next_seg.hot_used as u32 },
        hot_size: 0,
        hot_body: 0,
        patch: [0; MAX_LINK_POINTS],
        state: area::BLOCK_UNREADY,
        page_generations: [
            fetch_gen[0],
            if source_gpa[1] == u64::MAX { 0 } else { fetch_gen[1] },
        ],
    };
    if hot != u64::MAX {
        (record.hot, record.hot_size) = (hot as u32, h_at);
        if !split(&mut record, (0..e.sites_count()).map(|i| e.site(i))) {
            (record.hot, record.hot_size, record.hot_body, record.patch) =
                (claim.next_seg.hot_used as u32, 0, 0, [0; MAX_LINK_POINTS]);
        }
    }
    synchronize_code(code_write_va() + code, exec_code_va() + code, len);
    if lead != 0 {
        write_guard(&record);
        synchronize_code(code_write_va() + start, exec_code_va() + start, lead as usize);
    }
    let Some((new_id, rec_end)) = (unsafe { file_unready_code(record, tables.as_ptr(), sites_bytes, relocs_bytes) }) else {
        return Ok(PlaceOutcome::Full);
    };
    if count != 0 {
        unsafe {
            let reloc_dst = sites(block_by_id(new_id)).as_ptr_range().end.cast::<u8>().cast_mut();
            copy_record(reloc_dst, relocs.as_ptr().cast(), relocs_bytes);
        }
    }
    let placed_hot_end = {
        let p = block_by_id(new_id);
        (p.hot_size != 0).then(|| p.hot_body() + u64::from(p.hot_size))
    };
    Ok(publish_and_prelink(
        new_id,
        placed_epoch,
        missed,
        StoreCommit::Code { claim, hot_end: placed_hot_end, rec_end },
        host,
    ))
}
/// K2: enters the host's decode `i` of the system instruction at `rip`, running the R7 publish sequence.
#[allow(clippy::too_many_arguments)]
pub fn place_system(
    rip: u64,
    context: u64,
    source_gpa: [u64; 2],
    fetch_gen: [u32; 2],
    _walked: u32,
    guest_bytes: u32,
    i: &System,
    placed_epoch: u64,
    missed: u64,
    drain_epoch: &mut impl FnMut() -> u64,
) -> PlaceOutcome {
    if placed_epoch != missed {
        return PlaceOutcome::Flushed;
    }
    if !fits_empty_store_system() {
        return PlaceOutcome::TooBig;
    }
    let code = 0;
    let links = [LinkPoint::NONE; MAX_LINK_POINTS];
    let record = Block { spec: 0, promote_stub: [0; 2], stamp: 0, adopters: 0, relink_stub: 0, _pad_adopters: 0,
        rip,
        context,
        source_gpa,
        code,
        code_size: 0,
        sites_count: 0,
        guest_bytes,
        owner: vcpu() as u32,
        flags: SYSTEM,
        dispatch_exit: 0,
        rep_exits: 0,
        links,
        shared: 0,
        hot: 0,
        hot_size: 0,
        hot_body: 0,
        patch: [0; MAX_LINK_POINTS],
        state: area::BLOCK_UNREADY,
        page_generations: [
            fetch_gen[0],
            if source_gpa[1] == u64::MAX { 0 } else { fetch_gen[1] },
        ],
    };
    let Some((new_id, rec_end)) = (unsafe {
        file_unready_sys(record, (i as *const System).cast(), size_of::<System>())
    }) else {
        return PlaceOutcome::Full;
    };
    publish(new_id, placed_epoch, missed, StoreCommit::System { rec_end }, || true, drain_epoch)
}
/// The decode a [`SYSTEM`] record holds.
pub fn system_of(b: &Block) -> System {
    unsafe { (b as *const Block).add(1).cast::<System>().read() }
}
const _: () = assert!(size_of::<Block>() % align_of::<System>() == 0);

/// M2 Part 2: files the boot-time interpreter's record `i` of the instruction at linear address `linear`, under `key`,
/// isolated in [`area::INTERP_L2`] (`<= area::INTERP_MAX`).
pub fn place_interpreted(linear: u64, key: u64, i: &Insn) -> Option<()> {
    if let Some(b) = interpreted_at(linear, key) {
        unsafe { (b as *const Block).cast_mut().add(1).cast::<Insn>().write(*i) };
        return Some(());
    }
    if control().interp_entries >= area::INTERP_MAX as u64 {
        control().full[2] += 1;
        control().reset_cause = 3;
        return None;
    }
    let record = Block { spec: 0, promote_stub: [0; 2], stamp: 0, adopters: 0, relink_stub: 0, _pad_adopters: 0,
        rip: linear,
        context: key,
        source_gpa: [u64::MAX; 2],
        code: 0,
        code_size: 0,
        sites_count: 0,
        guest_bytes: u32::from(i.length),
        owner: vcpu() as u32,
        flags: SYSTEM | area::INTERPRETED,
        dispatch_exit: 0,
        rep_exits: 0,
        links: [LinkPoint::NONE; MAX_LINK_POINTS],
        shared: 0,
        hot: 0,
        hot_size: 0,
        hot_body: 0,
        patch: [0; MAX_LINK_POINTS],
        state: area::BLOCK_UNREADY,
        page_generations: [0; 2],
    };
    let id = unsafe { file_private_interp(record, (i as *const Insn).cast(), size_of::<Insn>())? };
    unsafe { crate::cache_s1::store_ready(interp_block_ptr_by_id(id)) };
    let mask = area::INTERP_L2_ENTRIES - 1;
    let mut idx = interp_hash(linear, key);
    while unsafe { interp_l2(idx).read()[1] } != 0 {
        idx = (idx + 1) & mask;
    }
    unsafe { interp_l2(idx).write([linear, u64::from(id)]) };
    control().interp_entries += 1;
    Some(())
}
/// M2 Part 2: the interpreter's live record for (`linear`, `key`) in [`area::INTERP_L2`].
pub fn interpreted_at(linear: u64, key: u64) -> Option<&'static Block> {
    let mask = area::INTERP_L2_ENTRIES - 1;
    let mut i = interp_hash(linear, key);
    for _ in 0..area::INTERP_L2_ENTRIES {
        let [k, id] = unsafe { interp_l2(i).read() };
        if id == 0 {
            return None;
        }
        let b = interp_block_by_id(id as u32);
        let st = state_acquire(b);
        if st & (BLOCK_READY | BLOCK_DEAD) == BLOCK_READY
            && k == linear
            && b.rip == linear
            && b.context == key
            && b.flags & (DEAD | area::INTERPRETED) == area::INTERPRETED
        {
            return Some(b);
        }
        i = (i + 1) & mask;
    }
    None
}
/// The record an interpreter record holds ([`place_interpreted`]).
pub fn interpreted_of(b: &Block) -> Insn {
    unsafe { (b as *const Block).add(1).cast::<Insn>().read() }
}
const _: () = assert!(size_of::<Block>() % align_of::<Insn>() == 0);
/// Files the interpreter's record in this vCPU's metadata arena (`META_VA`: interpreter records only).
unsafe fn file_private_interp(record: Block, tail: *const u8, tail_bytes: usize) -> Option<u32> {
    let c = control();
    let meta = c
        .meta_used
        .max(area::FIRST_RECORD_OFFSET)
        .next_multiple_of(area::RECORD_ALIGN);
    let meta_end = meta + (size_of::<Block>() + tail_bytes) as u64;
    if meta_end > area::META_BYTES as u64 {
        c.full[1] += 1;
        c.reset_cause = 2;
        return None;
    }
    let id = record_id(meta);
    unsafe {
        let at = (area::META_VA + meta) as *mut Block;
        at.write(Block { state: area::BLOCK_UNREADY, ..record });
        if tail_bytes != 0 {
            copy_record(at.add(1).cast(), tail, tail_bytes);
        }
    }
    c.meta_used = meta_end;
    Some(id)
}
unsafe fn file_unready_with(
    record: Block,
    tail: *const u8,
    tail_bytes: usize,
    extra: usize,
    tier0_arena: bool,
) -> Option<(u32, u64)> {
    let need = (size_of::<Block>() + tail_bytes + extra) as u64;
    let (mut rec, rec_end_cur) = {
        let c = control();
        if tier0_arena {
            (c.store_tier0_rec_used.next_multiple_of(area::RECORD_ALIGN), c.store_tier0_rec_end)
        } else {
            (c.store_rec_used.next_multiple_of(area::RECORD_ALIGN), c.store_rec_end)
        }
    };
    let mut end = rec_end_cur;
    if rec == 0 || rec + need > end {
        let (start, new_end) = match if tier0_arena {
            claim_tier0_record_chunk(true)
        } else {
            claim_record_chunk()
        } {
            Some(v) => v,
            None => {
                if !tier0_arena {
                    control().full[1] += 1;
                    control().reset_cause = 2;
                }
                return None;
            }
        };
        rec = start;
        end = new_end;
    }
    let rec_end = (rec + need).next_multiple_of(area::RECORD_ALIGN);
    if rec_end > end {
        if !tier0_arena {
            control().full[1] += 1;
            control().reset_cause = 2;
        }
        return None;
    }
    let id = record_id(rec);
    unsafe {
        let at = (area::store::RECORDS_VA + rec) as *mut Block;
        assert!(record.flags & area::BLOCK_UNUSED_FLAGS == 0);
        debug_assert_eq!(record.state, area::BLOCK_UNREADY);
        at.write(record);
        if tail_bytes != 0 {
            copy_record(at.add(1).cast(), tail, tail_bytes);
        }
    }
    Some((id, rec_end))
}
unsafe fn file_unready_code(
    record: Block,
    tail: *const u8,
    tail_bytes: usize,
    extra: usize,
) -> Option<(u32, u64)> {
    unsafe { file_unready_with(record, tail, tail_bytes, extra, false) }
}
unsafe fn file_unready_tier0(
    record: Block,
    tail: *const u8,
    tail_bytes: usize,
    extra: usize,
    partitioned: bool,
) -> Option<(u32, u64)> {
    unsafe { file_unready_with(record, tail, tail_bytes, extra, partitioned) }
}
unsafe fn file_unready_sys(record: Block, tail: *const u8, tail_bytes: usize) -> Option<(u32, u64)> {
    debug_assert!(size_of::<Block>() + tail_bytes <= area::store::SYS_RECORD_STRIDE as usize);
    let mut rec = control().store_sys_rec_used;
    if rec == 0 || rec + area::store::SYS_RECORD_STRIDE > control().store_sys_rec_end {
        let (start, _) = match claim_sys_record_chunk() {
            Some(v) => v,
            None => {
                control().full[1] += 1;
                control().reset_cause = 2;
                return None;
            }
        };
        rec = start;
    }
    let rec_end = rec + area::store::SYS_RECORD_STRIDE;
    let id = record_id(rec);
    unsafe {
        let at = (area::store::RECORDS_VA + rec) as *mut Block;
        assert!(record.flags & area::BLOCK_UNUSED_FLAGS == 0);
        debug_assert_eq!(record.state, area::BLOCK_UNREADY);
        at.write(record);
        if tail_bytes != 0 {
            copy_record(at.add(1).cast(), tail, tail_bytes);
        }
    }
    Some((id, rec_end))
}
pub fn place_step(
    h: &Header,
    object: *const u8,
    context: u64,
    source_gpa: [u64; 2],
    links: [LinkPoint; MAX_LINK_POINTS],
    dispatch_exit: u64,
    rep_exits: u64,
) -> Option<&'static Block> {
    let sites = size_of::<Site>() * h.sites_count as usize;
    if size_of::<Block>() + sites > area::STEP_RECORD_BYTES
        || h.code_size as usize > SLOT_BYTES
        || h.guest_insns != 1
        || h.guest_bytes > 15
    {
        return None;
    }
    let record = Block { spec: 0, promote_stub: [0; 2], stamp: 0, adopters: 0, relink_stub: 0, _pad_adopters: 0,
        rip: h.guest_rip,
        context,
        source_gpa,
        code: SLOT as u32,
        code_size: h.code_size,
        sites_count: h.sites_count,
        guest_bytes: h.guest_bytes,
        owner: vcpu() as u32,
        flags: STEP,
        dispatch_exit: dispatch_exit as u32,
        rep_exits: rep_exits as u32,
        links,
        shared: 0,
        hot: 0,
        hot_size: 0,
        hot_body: 0,
        patch: [0; MAX_LINK_POINTS],
        state: area::BLOCK_READY,
        page_generations: [0; 2],
    };
    unsafe {
        let at = lookup_area::<Block>(area::STEP_RECORD);
        at.write(record);
        copy_record(at.add(1).cast(), object.add(h.sites_offset as usize), sites);
        copy_record(
            SLOT_WRITE_VA as *mut u8,
            object.add(h.code_offset as usize),
            h.code_size as usize,
        );
        relocate_head(SLOT as u64, dispatch_exit, DISPATCH_MISS as u64);
        point_probes_head(SLOT as u64, self::sites(&*at).iter().copied(), context);
        synchronize_code(SLOT_WRITE_VA, exec_code_va() + SLOT as u64, h.code_size as usize);
        Some(&*at)
    }
}

/// Regions: `bytes` of the head written at head offset `offset` become visible to instruction fetch at every region's
/// alias of the head: a dispatcher slot or a probe runs at the alias of whichever region's block branched to it, and
/// `ic ivau` is only sure to invalidate the address it is given (Arm ARM: aliases of a location need not be, on a VIPT
/// instruction cache). The step slot alone runs at region 0's only ([`place_step`]).
/// (And at every region's alias in the store's row, `area::store`: its regions begin with this vCPU's head too.)
fn synchronize_head(offset: u64, bytes: usize) {
    synchronize_code(head_write_va() + offset, area::CODE_VA + offset, bytes);
    for r in 0..store_regions() {
        synchronize_code(head_write_va() + offset, area::store::CODE_VA + r * area::REGION_BYTES + offset, bytes);
    }
}

/// The store's test hook (`Control::store_test`; shared-code plan chunk 2): the store's lookup header.
fn store_header() -> *mut area::store::Header {
    #[cfg(feature = "io-test-hooks")]
    crate::io_test::header_access(vcpu());
    area::store::LOOKUP_VA as *mut area::store::Header
}
/// Returns the VM-wide `Barrier` sliced to `..vcpus`.
pub(crate) fn store_barrier<'a>(vcpus: usize) -> natemu_abi::shared::Barrier<'a> {
    #[cfg(feature = "io-test-hooks")]
    crate::io_test::header_access(vcpu());
    debug_assert!((1..=area::MAX_VCPUS).contains(&vcpus));
    let n = vcpus.clamp(1, area::MAX_VCPUS);
    let h = area::store::LOOKUP_VA as *mut area::store::Header;
    // SAFETY: `store::LOOKUP_VA` maps `store::Header` (8-byte aligned `u64` words), and `n <= MAX_VCPUS`.
    unsafe {
        natemu_abi::shared::Barrier {
            request: AtomicU64::from_ptr(&raw mut (*h).request),
            released: AtomicU64::from_ptr(&raw mut (*h).released),
            ack: core::slice::from_raw_parts((&raw const (*h).ack).cast::<AtomicU64>(), n),
            away: core::slice::from_raw_parts((&raw const (*h).away).cast::<AtomicU64>(), n),
        }
    }
}
fn host_away(v: usize) -> &'static AtomicU64 {
    unsafe { AtomicU64::from_ptr(global::<u64>(area::HOST_AWAY).wrapping_add(v)) }
}
/// Whether peer `v` is currently in a host exit (`HOST_AWAY[v] != 0` in `GLOBAL_VA`, R5 safe).
pub(crate) fn host_away_of(v: usize) -> bool {
    host_away(v).load(SeqCst) != 0
}
/// Whether this vCPU is currently marked away from the barrier (`Control::away & AWAY_BARRIER != 0`; private read, zero `store::Header` access).
pub(crate) fn is_away() -> bool {
    (control().away & area::AWAY_BARRIER) != 0
}
/// Whether a local invalidation bit or a VM-wide flush barrier is pending (for active EL0 fast-path decline).
pub(crate) fn pending_or_barrier(vcpus: usize) -> bool {
    if pending() {
        return true;
    }
    let seen = control().barrier_epoch;
    store_barrier(vcpus).pending(seen).is_some()
}
/// Marks this vCPU away before a blocking `TRANSLATE_HVC` host exit:
/// publishes `HOST_AWAY[v] = 1` (`GLOBAL_VA`, `SeqCst`) and `Header::away[v] = 1` (`SeqCst`) without dropping shadows eagerly.
/// Returns the prior `Control::away` bitmask for [`barrier_return_host`].
pub(crate) fn barrier_leave_host(s: &mut natemu_abi::execution::State) -> u64 {
    let prev = control().away;
    let v = vcpu();
    let vcpus = s.vcpus as usize;
    if prev & area::AWAY_HOST == 0 {
        control().away |= area::AWAY_HOST;
        host_away(v).store(1, SeqCst);
    }
    if prev & area::AWAY_BARRIER == 0 {
        control().away |= area::AWAY_BARRIER;
        store_barrier(vcpus).leave(v);
        synced_away();
    }
    prev
}
/// Returns from a blocking `TRANSLATE_HVC` host exit matching `prev = barrier_leave_host(s)`:
/// clears `AWAY_BARRIER` (with barrier catch-up) if `prev & AWAY_BARRIER == 0`, then clears `AWAY_HOST`
/// and `HOST_AWAY[v] = 0` (`SeqCst`) before draining pending `SHADOWS | DROPS` (`GLOBAL_VA`-only, R5 safe).
pub(crate) fn barrier_return_host(s: &mut natemu_abi::execution::State, prev: u64) {
    if prev & area::AWAY_BARRIER == 0 {
        barrier_return(s);
    }
    if prev & area::AWAY_HOST == 0 {
        let v = vcpu();
        control().away &= !area::AWAY_HOST;
        host_away(v).store(0, SeqCst);
        crate::execution::serve_pending_shadows(s);
    }
}
/// Marks this vCPU away before a resident EL1 wait (`io_checkpoint`, `events::park`, `wait_mailbox`, `startup::wait`),
/// setting only `AWAY_BARRIER` (`Header::away[v]`), never `HOST_AWAY[v]`. Returns the prior `Control::away` bitmask.
pub(crate) fn barrier_leave_wait(s: &mut natemu_abi::execution::State) -> u64 {
    let prev = control().away;
    if prev & area::AWAY_BARRIER == 0 {
        let v = vcpu();
        let vcpus = s.vcpus as usize;
        control().away |= area::AWAY_BARRIER;
        store_barrier(vcpus).leave(v);
        synced_away();
    }
    prev
}
/// Returns from a resident EL1 wait matching `prev = barrier_leave_wait(s)`.
pub(crate) fn barrier_return_wait(s: &mut natemu_abi::execution::State, prev: u64) {
    if prev & area::AWAY_BARRIER == 0 {
        barrier_return(s);
    }
}
/// Marks this vCPU away from terminal `halt` after `reset_shadows` has already cleared all shadows,
/// `HOLD[v]`, and `WRITERS[v]` and bumped `RESETS[v]`. Publishes both `HOST_AWAY[v] = 1` and
/// `Header::away[v] = 1` and clears any target-owned `SHADOWS | DROPS` and `drop_word` slots directly
/// without calling back into `serve_peers` / `halt` (keeping `halt` acyclic).
pub(crate) fn barrier_leave_halt(vcpus: usize) {
    let v = vcpu();
    if control().away & area::AWAY_HOST == 0 {
        control().away |= area::AWAY_HOST;
        host_away(v).store(1, SeqCst);
    }
    if control().away & area::AWAY_BARRIER == 0 {
        control().away |= area::AWAY_BARRIER;
        store_barrier(vcpus).leave(v);
        synced_away();
    }
    let _ = take_shadows();
    let _ = take_hv_tlb();
    for i in 0..natemu_abi::execution::cache::DROP_SLOTS {
        let w = drop_word(v, i);
        let val = w.load(SeqCst);
        if val != 0 {
            let _ = w.compare_exchange(val, 0, SeqCst, SeqCst);
        }
    }
}
/// Returns this vCPU from away (`AWAY_BARRIER = 0` via `Barrier::back`), catching up via `peer_flush` for any
/// barrier epoch(s) requested while away and serving any remaining target-owned `SHADOWS | DROPS`.
pub(crate) fn barrier_return(s: &mut natemu_abi::execution::State) {
    debug_assert!((control().away & area::AWAY_BARRIER) != 0);
    let v = vcpu();
    let vcpus = s.vcpus as usize;
    let seen = control().barrier_epoch;
    let mut catchup = store_barrier(vcpus).back(v, seen);
    control().away &= !area::AWAY_BARRIER;
    // (U6: its `synced` word stays all ones to the end of this stay in the resident: the gate's `eret` path stamps
    // it and completes that store, [`synced_of`].)
    while let Some(e) = catchup {
        crate::execution::peer_flush(s, e);
        let next_seen = control().barrier_epoch;
        catchup = store_barrier(vcpus).pending(next_seen);
    }
    crate::execution::serve_pending_shadows(s);
}
/// The hook's start (each vCPU, once its head is filled): its own tail slot marks x0 with its number and goes on to its
/// dispatcher's miss; the first vCPU here writes the trampoline (`b` to the tail slot in the last region's head alias)
/// through the store's writable alias, synchronizes it at the executable one and publishes it. A word the others run.
pub fn store_test_start() {
    let regions = control().store_regions;
    if control().store_test == 0 {
        return;
    }
    let tail = area::TAIL as u64;
    let words = [0xf2e0_0000 | ((vcpu() as u32 + 1) & 0xffff) << 5, branch(tail + 4, area::DISPATCH_MISS as u64)];
    unsafe { copy_record((head_write_va() + tail) as *mut u8, words.as_ptr().cast(), size_of_val(&words)) };
    synchronize_head(tail, size_of_val(&words));
    let header = store_header();
    let writer = unsafe { AtomicU64::from_ptr(&raw mut (*header).test_writer) };
    if writer.compare_exchange(0, vcpu() as u64 + 1, SeqCst, SeqCst).is_ok() {
        let at = area::store::trampoline(regions);
        unsafe { ((area::store::CODE_WRITE_VA + at) as *mut u32).write_volatile(branch(at, area::store::head_at(at, tail))) };
        synchronize_code(area::store::CODE_WRITE_VA + at, area::store::CODE_VA + at, 4);
        control().store_wrote = 1;
        unsafe { AtomicU64::from_ptr(&raw mut (*header).test_ready) }.store(1, SeqCst);
    }
}
/// The hook at a block entry: the trampoline's address when this entry goes through it (every other entry, once it is
/// published), with the guest RIP kept to check the miss against ([`store_test_missed`]).
pub fn store_test_entry(guest_rip: u64, block_rip: u64, block_flags: u64, entries: u64) -> Option<u64> {
    let c = control();
    if c.store_test == 0 || entries % 2 != 0 {
        return None;
    }
    if unsafe { AtomicU64::from_ptr(&raw mut (*store_header()).test_ready) }.load(SeqCst) == 0 {
        return None;
    }
    c.store_test_rip = guest_rip;
    c.store_test_in_shared = if guest_rip != block_rip && block_flags & u64::from(TRANSLATION) != 0 {
        [guest_rip, block_rip, block_flags]
    } else {
        [0; 3]
    };
    c.store_test_armed = 1;
    Some(area::store::CODE_VA + area::store::trampoline(c.store_regions))
}
/// The hook's miss from the store's row (`elr` its `svc`'s return address, `x0` as it arrived): counted as this vCPU's
/// own head's (from the last region's alias, x0 the RIP entered with this vCPU's mark) or not; x0 is the RIP again.
pub fn store_test_missed(elr: u64, x0: &mut u64) {
    let c = control();
    if c.store_test == 0 || c.store_test_armed == 0 {
        return;
    }
    c.store_test_armed = 0;
    let last = area::store::CODE_VA + (c.store_regions - 1) * area::REGION_BYTES + area::DISPATCH_MISS as u64 + 4;
    let marked = c.store_test_rip & ((1 << 48) - 1) | (vcpu() as u64 + 1) << 48;
    if elr == last && *x0 == marked {
        c.store_entries += 1;
        for i in 0..2 {
            if c.store_test_watch[i] != 0 && c.store_test_rip == c.store_test_watch[i] {
                c.store_test_watch_hits[i] += 1;
            }
        }
        if c.store_test_in_shared[0] == c.store_test_rip
            && c.store_test_in_shared[0] != 0
            && (c.store_test_watch[1] == 0 || c.store_test_rip == c.store_test_watch[1])
        {
            if c.store_test_shared[3] == 0 {
                c.store_test_shared[0] = c.store_test_in_shared[0];
                c.store_test_shared[1] = c.store_test_in_shared[1];
                c.store_test_shared[2] = c.store_test_in_shared[2];
            }
            c.store_test_shared[3] += 1;
        }
    } else {
        c.store_foreign += 1;
    }
    c.store_test_in_shared = [0; 3];
    *x0 = c.store_test_rip;
}

/// `bytes` of code written at `write` (a writable alias) become visible to instruction fetch at `exec` (its executable alias).
fn synchronize_code(write: u64, exec: u64, bytes: usize) {
    let ctr = control().ctr_el0;
    unsafe {
        if ctr & CTR_IDC == 0 {
            let dline = 4u64 << ((ctr >> 16) & 15);
            let mut at = 0;
            while at < bytes as u64 + (write & (dline - 1)) {
                asm!("dc cvau, {0}", in(reg) (write & !(dline - 1)) + at);
                at += dline;
            }
            asm!("dsb ish");
        } else {
            asm!("dsb ishst");
        }
        if ctr & CTR_DIC == 0 {
            let iline = 4u64 << (ctr & 15);
            let mut at = 0;
            while at < bytes as u64 + (exec & (iline - 1)) {
                asm!("ic ivau, {0}", in(reg) (exec & !(iline - 1)) + at);
                at += iline;
            }
        }
        asm!("dsb ish", "isb");
    }
}
/// Reads CNTFRQ_EL0 once into [`Control::low_cr3`] (resident start-up): the CR3-rate windows are fractions of a second.
pub fn read_cntfrq_el0() {
    let hz: u64;
    unsafe { asm!("mrs {0}, cntfrq_el0", out(reg) hz, options(nomem, nostack)) };
    control().low_cr3.cntfrq_el0 = hz;
}
fn cntvct_now() -> u64 {
    let t: u64;
    unsafe { asm!("mrs {t}, cntvct_el0", t = out(reg) t, options(nomem, nostack, preserves_flags)) };
    t
}
fn low_cr3_disabled(c: &Control) -> bool {
    c.low_cr3_off == 1 || c.guards_off != 0 || c.pic_test != 0 || cfg!(feature = "pic-count")
}
/// U6 (docs/restructure/u6-locks.md): this vCPU is in a low-CR3 period ([`area::LowCr3`]: few CR3 loads lately, past
/// its warm-up, not switched off by `debug.pcid.low_cr3=off`): [`fill_l1`] then enters a user guarded block at its body.
/// Such an entry is this vCPU's own word, listed on its frame's chain and its linear chains like an unguarded
/// block's, so every TLB event and every kill that would make a guard stub miss empties it. Shared code and records
/// are not touched (R3), and direct links keep their stubs.
fn low_cr3() -> bool {
    let (active, entered) = {
        let c = control();
        let disabled = low_cr3_disabled(c);
        // (`debug.pcid.low_cr3=always`, K1's cases: every such fill, whatever the rate. The rule itself is
        // `LowCr3`'s, unit-tested.)
        if c.low_cr3_off == 2 && !disabled {
            return true;
        }
        c.low_cr3.evaluate(cntvct_now, c.cr3_loads, disabled, true)
    };
    if entered {
        enter_low_cr3();
    }
    active
}
/// The rule asked outside a fill (an external interrupt's delivery): a period that begins clears the user tables.
pub fn low_cr3_tick() {
    low_cr3();
}
/// A low-CR3 period begins: the user tables are cleared, so that the entries that enter guard stubs (hot ones are
/// never filled again otherwise) are filled again at their bodies.
fn enter_low_cr3() {
    control().unified.low_cr3_entries += 1;
    let contexts = control().l1_contexts;
    for t in 0..area::L1_TABLES {
        if contexts[t] != area::NO_CONTEXT && user(contexts[t]) {
            clear_l1(t);
        }
    }
}
/// Reads CTR_EL0 once into [`Control::ctr_el0`] (resident start-up): every later code synchronization uses that copy, as a
/// read of the register at each one could trap to the host.
pub fn read_ctr_el0() {
    let ctr: u64;
    unsafe { asm!("mrs {0}, ctr_el0", out(reg) ctr) };
    control().ctr_el0 = ctr;
}
/// CTR_EL0.IDC = 1: a data cache clean to the point of unification is not required for instruction-to-data coherence, so
/// `dc cvau` is skipped and a store-ordering barrier suffices (as Linux's `caches_clean_inval_pou`); CTR_EL0.DIC = 1:
/// `ic ivau` is not required either (only `dsb ish; isb`).
const CTR_IDC: u64 = 1 << 28;
const CTR_DIC: u64 = 1 << 29;

/// Code-area word at `offset` (read through the writable alias: the same memory).
pub(crate) fn word(offset: u64) -> u32 {
    unsafe { (write_ptr_for_offset(offset) as *const u32).read_volatile() }
}
/// Rewrites one placed word and makes it visible to instruction fetch.
pub(crate) fn rewrite(offset: u64, w: u32) {
    let ptr = write_ptr_for_offset(offset);
    unsafe { (ptr as *mut u32).write_volatile(w) };
    synchronize_code(ptr as u64, exec_code_va() + offset, 4);
}
/// Rewrites one word of the head (or a region's head alias) and synchronizes every alias.
#[cfg(feature = "io-test-hooks")]
pub(crate) fn rewrite_head(offset: u64, w: u32) {
    let h = area::head_offset(offset);
    unsafe { ((head_write_va() + h) as *mut u32).write_volatile(w) };
    synchronize_head(h, 4);
}
/// `b` from code-area offset `from` to `to`. Both in one region (128 MiB), so the target is in range: a head word as
/// `from`'s region aliases it ([`area::head_at`]), a block of the same region ([`link`] reaches another region's through
/// the dispatcher).
fn branch(from: u64, to: u64) -> u32 {
    0x1400_0000 | (to.wrapping_sub(from) >> 2) as u32 & 0x03ff_ffff
}
/// Relocates the placeholder of the block just copied to code-area offset `code` (before its code is synchronized):
/// its computed exit (at `dispatch_exit`, 0 for none) becomes `b` to head offset `to` (its context's dispatcher slot, or
/// the miss, [`dispatcher_for`]) in the head alias of the block's region. (The placeholder was checked at the reply.)
fn relocate(code: u64, dispatch_exit: u64, to: u64) {
    if dispatch_exit != 0 {
        let at = code + dispatch_exit;
        unsafe { ((code_write_va() + at) as *mut u32).write_volatile(branch(at, area::head_at(at, to))) };
    }
}
fn relocate_head(code: u64, dispatch_exit: u64, to: u64) {
    if dispatch_exit != 0 {
        let at = code + dispatch_exit;
        unsafe { ((head_write_va() + at) as *mut u32).write_volatile(branch(at, area::head_at(at, to))) };
    }
}

/// The shared probes of page-crossing stores ([`natemu_abi::execution::probe`]), once, before any block runs: every
/// probe's words in the code area's head.
pub fn fill_probes() {
    use natemu_abi::execution::probe;
    for i in 0..probe::THUNKS as u32 {
        let w = probe::words(i);
        unsafe { copy_record((head_write_va() + probe::offset(i)) as *mut u8, w.as_ptr().cast(), size_of_val(&w)) };
    }
    synchronize_head(area::PROBES as u64, area::PROBES_BYTES);
}
/// Points the probing split stubs of the block just copied to code-area offset `code` (before its code is synchronized),
/// whose sites are `sites` and code context `context`, at their shared probes: each such stub's second word (the
/// admitted placeholder, or a branch from where the block was before) becomes `b` to its store's probe, which the site
/// names ([`natemu_abi::execution::probe::index`]; admission checked there is one). A split stub that is a `brk` stays.
fn point_probes_at(write_base: u64, code: u64, sites: impl Iterator<Item = Site>, context: u64) {
    use natemu_abi::execution::probe;
    let bits32 = natemu_abi::execution::context_bits32(context);
    for s in sites.filter(|s| s.kind == natemu_abi::code_object::kind::SPLIT) {
        let at = code + u64::from(s.native_offset);
        let w0 = unsafe { ((write_base + at) as *const u32).read_volatile() };
        if probe::adr_x0_target(w0, at).is_none() {
            continue;
        }
        let Some(i) = probe::index(bits32, s.base_reg, u32::from(s.width)) else {
            crate::execution::halt_native([at, u64::from(s.base_reg), u64::from(s.width)], natemu_abi::execution::stop::SITE_MISMATCH)
        };
        unsafe { ((write_base + at + 4) as *mut u32).write_volatile(probe::branch_word(at + 4, i)) };
    }
}
fn point_probes(code: u64, sites: impl Iterator<Item = Site>, context: u64) {
    point_probes_at(code_write_va(), code, sites, context);
}
fn point_probes_head(code: u64, sites: impl Iterator<Item = Site>, context: u64) {
    point_probes_at(head_write_va(), code, sites, context);
}
/// The tail's record ([`area::TAIL_RECORD`]; flags 0, holding no code, until the first tail and after a flush).
fn tail_block() -> &'static Block {
    unsafe { &*lookup_area::<Block>(area::TAIL_RECORD) }
}
/// Shared-code plan section 5, the private tail: copies `b` (the block a doorbell interrupted, or a resume found a stop
/// still wanted in; dead ones too: their code is intact until the flush) into [`area::TAIL`] in `b`'s region's head alias
/// and files the tail's record ([`TAIL_FLAG`]: `b`'s with its code there, no hot copy and no guard stub). With `all`,
/// every exit word of the copy is [`STOP_WORD`]: each link point's first word and its `svc` word (linked or not: a
/// doorbell inside a RIP move resumes past the first word) and the computed exit's `b`; else (the PIC study's stage 2
/// test, [`area::PIC_TEST_SVC`]) only the `svc` words, and only if one of them is linked (`None` otherwise). Every other
/// word is [`natemu_abi::execution::tail_word`] of its word in `b`'s code: a branch or address to a word of the code
/// moves with it, one to the hot copy goes to the word it stands for in the tail (a probing split stub's `adr x0`, the
/// run end's return), one to the head is re-encoded. Every path out of a block passes an exit word or enters the resident
/// (branches inside a block go forward and none enters a link point after its first word: admission), so the copy runs
/// from any word of `b` to its next exit and stops there, or enters the resident. Nothing of `b` is patched; the next
/// tail overwrites the slot. `None` (no tail): a step block or tail, a record without code, active `store_test`, or a word
/// with no moved form.
/// Whether `offset` inside `b` (or its [`tail_origin`] when [`TAIL_FLAG`] is set) is Tier-0's `far_stub` exit branch (`br x1`).
pub fn is_tier0_relink_branch(b: &Block, offset: u64) -> bool {
    if b.flags & TIER0 == 0 {
        return false;
    }
    let orig = if b.flags & TAIL_FLAG != 0 { tail_origin(b) } else { b };
    orig.relink_stub != 0 && offset == u64::from(orig.relink_stub) + 12
}
pub fn tail(b: &Block, all: bool) -> Option<&'static Block> {
    use natemu_abi::execution::cache::tail as count;
    if b.flags & (STEP | TAIL_FLAG | SYSTEM | INSTANCE) != 0
        || b.code_size == 0
        || b.code_size as usize > area::TAIL_BYTES
        || control().store_test != 0
    {
        return None;
    }
    if all && matches!(control().stop_test, area::STOP_TEST_STEP | area::STOP_TEST_FP) {
        control().tails[count::REFUSED] += 1;
        return None;
    }
    let (code, size) = (u64::from(b.code), u64::from(b.code_size));
    let to = area::head_at(code, area::TAIL as u64);
    let points = || b.links.iter().filter(|p| p.offset != 0);
    let svc_linked = points().any(|p| linked_svc(b, p));
    if !all && !svc_linked {
        return None;
    }
    let stop = |o: u64| {
        points().any(|p| (all && u64::from(p.offset) == o) || svc_slot(b, p) == o)
            || (all && b.dispatch_exit != 0 && u64::from(b.dispatch_exit) == o)
            || (all && b.flags & TIER0 != 0 && o == u64::from(natemu_abi::execution::ENTRY_OFFSET))
            || (all && is_tier0_relink_branch(b, o))
    };
    // (A word of the hot copy: the code word it stands for, a trampoline its exit word.)
    let map = |t: u64| {
        if t >= code && t < code + size {
            to + (t - code)
        } else if in_hot(b, t) {
            to + native_offset(b, exec_code_va() + t)
        } else {
            t
        }
    };
    for o in (0..size).step_by(4) {
        let w = if stop(o) {
            STOP_WORD
        } else {
            match natemu_abi::execution::tail_word(word(code + o), code + o, to + o, map, || {
                o + 8 <= size && stub_return(b, o + 4).is_some()
            }) {
                Some(w) => w,
                None => {
                    control().tails[count::REFUSED] += 1;
                    return None;
                }
            }
        };
        unsafe { ((area::TAIL_WRITE_VA + o) as *mut u32).write_volatile(w) };
    }
    synchronize_code(area::TAIL_WRITE_VA, exec_code_va() + to, size as usize);
    let mut r = *b;
    (r.code, r.hot, r.hot_size, r.hot_body, r.patch) = (to as u32, 0, 0, 0, [0; MAX_LINK_POINTS]);
    r.flags = b.flags & !(RELOCATABLE | GUARDED | MAX_RELOCS << RELOCS_SHIFT) | TAIL_FLAG;
    let run = run_tested(b);
    let split = sites(b).iter().any(|s| {
        s.kind == natemu_abi::code_object::kind::SPLIT && probe_branch(code + u64::from(s.native_offset) + 4)
    });
    let origin_epoch = if b.flags & TIER0 != 0 && is_tier0_partitioned() {
        tier0_half_epoch_for_id(id_of(b))
    } else {
        store_epoch()
    };
    let c = control();
    c.tail_origin = b as *const Block as u64;
    c.tail_origin_epoch = origin_epoch;
    c.tails[count::BUILT] += 1;
    c.tails[count::DEAD] += u64::from(is_dead(b));
    c.tails[count::REP] += u64::from(b.rep_exits != 0);
    c.tails[count::RUN] += u64::from(run);
    c.tails[count::SVC_LINKED] += u64::from(svc_linked);
    c.tails[count::SPLIT] += u64::from(split);
    unsafe {
        let at = lookup_area::<Block>(area::TAIL_RECORD);
        at.write(r);
        Some(&*at)
    }
}
/// The tail and a probing split stub: at native offset `offset` of `b`, the stub's second word (`b` to its probe), whose
/// first (`adr x0, R`) has run: R's native offset in `b` (R in its code or its hot copy), which x0 holds.
pub fn stub_return(b: &Block, offset: u64) -> Option<u64> {
    use natemu_abi::execution::probe;
    let (code, at) = (u64::from(b.code), offset.checked_sub(4)?);
    sites(b).iter().find(|s| s.kind == natemu_abi::code_object::kind::SPLIT && u64::from(s.native_offset) == at)?;
    let r = probe::adr_x0_target(word(code + at), code + at).filter(|_| probe_branch(code + offset))?;
    Some(native_offset(b, exec_code_va() + r))
}
/// The record the tail `t` ([`TAIL_FLAG`]) was copied from.
pub fn tail_origin(t: &Block) -> &'static Block {
    debug_assert!(t.flags & TAIL_FLAG != 0);
    unsafe { &*(control().tail_origin as *const Block) }
}
/// Native address `pc` lies in the active tail's executable region alias.
pub fn in_tail(pc: u64) -> bool {
    let t = tail_block();
    t.flags & TAIL_FLAG != 0
        && pc.checked_sub(block_code_va(t)).is_some_and(|o| o < u64::from(t.code_size))
}
/// PIC study stage 2: link point `p` of `b` is linked in its `svc` word ([`link`]).
pub fn linked_svc(b: &Block, p: &LinkPoint) -> bool {
    word(u64::from(b.code) + svc_slot(b, p)) != pic::SVC_LINK
}
/// PIC study stage 2: the native offset in block `b` of link point `p`'s `svc` word ([`pic::svc_slot`]).
pub fn svc_slot(b: &Block, p: &LinkPoint) -> u64 {
    pic::svc_slot(|o| word(u64::from(b.code) + o), p)
}

/// U3: what [`link`] did at a linker trip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Linked {
    /// This many words now branch to the target (its entry, its guard stub, or the source context's dispatcher slot).
    Made(u64),
    /// This many words were temporarily linked `Form::Checked` to a promotable Tier-0 target; queue an upgrade.
    TempChecked(u64),
    /// Not now: a peer has not passed through its resident since the target's code was synchronized.
    Deferred,
    /// Not while a vCPU has an enabled instruction breakpoint.
    Armed,
    /// No form applies, or every word holds a link already.
    None,
}
/// U3 (shared-code plan section 4): THE write to a word of published code, which a peer may be executing. `admitted`
/// is the word the cache put there (`b` to the cold exit in a trampoline, or `svc #LINK`), `new` a `b`: both of the set
/// the architecture lets change under execution ([`natemu_abi::shared::patchable`]: any other pair halts `BAD_LINK`,
/// in every build). One compare-and-swap of the aligned word through the write alias: a word a peer linked first is
/// left alone (false). Then the word is made visible to every vCPU's instruction fetch (`ic ivau` and `dsb ish` are
/// broadcast, and the address is the one every vCPU runs at); no `isb` is owed on the cores executing it.
fn patch(at: u64, admitted: u32, new: u32) -> bool {
    if !natemu_abi::shared::patchable(admitted, new) || at % 4 != 0 {
        crate::execution::halt_native([at, u64::from(admitted), u64::from(new)], natemu_abi::execution::stop::BAD_LINK);
    }
    let word = unsafe { AtomicU32::from_ptr(write_ptr_for_offset(at).cast()) };
    if word.compare_exchange(admitted, new, SeqCst, SeqCst).is_err() {
        control().unified.links_lost += 1;
        return false;
    }
    synchronize_code(write_ptr_for_offset(at) as u64, exec_code_va() + at, 4);
    true
}
/// Where a direct link from `source`'s code enters `code` (a code-area offset): its body entry, or, from a block that
/// leaves with no x87 run open into a block that begins with the test for one, the word after the test's two
/// ([`run_tested`]: the test would find nothing). A property of the two blocks' words alone, so the same for every vCPU.
fn link_entry(source: &Block, code: &Block) -> u64 {
    let skip = if run_tested(code_of(source)) && run_tested(code) { 8 } else { 0 };
    block_entry(code) - exec_code_va() + skip
}
/// U3 (docs/restructure/u2-u3-impl.md, sequence G): links the exits of `source` that leave for `to` (it ran at `here`)
/// to `target`, which this vCPU found and admitted for `to`. Lock-free and without a record: nothing is ever undone
/// before the flush, and a link into or out of a block that dies meanwhile is harmless (shared-code plan section 6).
///
/// 1. Both live, in one context; the form by [`crate::cache_s1::link_decide`].
/// 2. A direct form (local, guarded) only while no vCPU has an enabled instruction breakpoint, and only once every
///    other vCPU has passed through its resident since the target's code was synchronized (`synced` against `stamp`).
/// 3. The word: the exit's trampoline when it has one (`b` cold-exit → `b` target: L-b, the RIP move never runs), else
///    its `svc #LINK` (L-s). A checked link always goes in the `svc` word: the dispatcher slot needs x0.
fn tier0_promotion_enabled() -> bool {
    let c = control();
    c.tier0_k != 0
        && c.tier0_k != u32::MAX
        && c.pool != area::POOL_OFF
        && c.reuse != REUSE_OFF
        && c.pool_layout[0] != 0
}
pub(crate) fn tier0_promotable(code: &Block) -> bool {
    code.flags & TIER0 != 0
        && !bits32(code.context)
        && tier0_chunk_live(code)
        && !is_dead(code)
        && state_acquire(code) & (BLOCK_NO_PROMOTE | BLOCK_SUPERSEDED | BLOCK_DEAD) == 0
        && tier0_promotion_enabled()
}
pub(crate) fn tier0_promotable_id(id: u32) -> bool {
    if !valid_block_id(id) || !tier0_promotion_enabled() || !tier0_chunk_live_id(id) {
        return false;
    }
    if is_dead_id(id)
        || state_acquire_id(id) & (BLOCK_NO_PROMOTE | BLOCK_SUPERSEDED | BLOCK_DEAD) != 0
    {
        return false;
    }
    let ptr = block_ptr_by_id(id);
    // SAFETY: `id` was validated inside `valid_block_id`; read immutable fields without `&Block`.
    let (flags, context) = unsafe { ((*ptr).flags, (*ptr).context) };
    flags & TIER0 != 0 && !bits32(context)
}
fn build_link_plan(
    source: &Block,
    target: &Block,
    here: u64,
    to: u64,
) -> Option<(crate::cache_s1::LinkFacts, crate::cache_s1::Form, u64)> {
    use crate::cache_s1::Form;
    let code = code_of(target);
    let facts = crate::cache_s1::link_facts_for(
        source,
        code,
        target,
        here,
        to,
        bits32(source.context),
        true,
    );
    let mut form = crate::cache_s1::adjust_tier0_link_form(
        crate::cache_s1::link_decide(facts),
        source.flags & TIER0 == 0,
        code.flags & TIER0 != 0,
        crate::cache_s1::tier0_patch_full(code),
        tier0_promotable(code),
        facts.has_slot,
        facts.rep_exit,
    );
    if is_tier0_partitioned()
        && source.flags & TIER0 != 0
        && code.flags & TIER0 != 0
        && !matches!(form, Form::None)
    {
        let h = unsafe { &*store_header() };
        if area::store::tier0_record_half(id_of(source), h.tier0_rec_base, h.total_record_limit)
            != area::store::tier0_record_half(id_of(code), h.tier0_rec_base, h.total_record_limit)
        {
            form = if facts.has_slot && !facts.rep_exit {
                Form::Checked
            } else {
                Form::None
            };
        }
    }
    let dest = match form {
        Form::Local => link_entry(source, code),
        Form::Guarded | Form::GuardedPic => block_guard_entry(code) - exec_code_va(),
        Form::Checked => match vm_slot(source.context) {
            0 => return None,
            k => area::head_at(u64::from(source.code), slot_at(k)),
        },
        Form::None => return None,
    };
    Some((facts, form, dest))
}

fn direct_limits_held(form: crate::cache_s1::Form, source_pic: bool, target: &Block, to: u64) -> bool {
    use crate::cache_s1::Form;
    // (Counted before the limits are read: a vCPU that publishes new limits and then reads 0 here knows no direct
    // link was made under the old ones, [`direct_links_made`].)
    unsafe { AtomicU64::from_ptr(&raw mut (*store_header()).direct_links) }.fetch_add(1, SeqCst);
    // (A vCPU's instruction breakpoints, anywhere; or its stop RIP or a host fence in this target: its own blocks
    // are cut there, and a link is everyone's.)
    // (U6: a position-independent target runs at the exit's RIP, and from a position-independent source at
    // addresses the linker cannot list.)
    match form {
        Form::GuardedPic if source_pic => any_limit(),
        Form::GuardedPic => limited(to, target.guest_bytes),
        _ => limited(target.rip, target.guest_bytes),
    }
}

/// Records an incoming direct (`is_checked = false`) or temporary `Checked` (`is_checked = true`)
/// branch site into a `TIER0` target's `Block::patch` slots (`hot_size == 0`) for Tier-1 promotion backpatching.
fn record_tier0_incoming_slot(
    target_id: u32,
    at_off: u64,
    is_guarded: bool,
    is_checked: bool,
) -> bool {
    let target_ptr = block_ptr_by_id(target_id);
    // SAFETY: `target_id` is a live store record ID; copy immutable header fields without holding `&Block` over atomic `patch` writes.
    let (flags, hot_size) = unsafe { ((*target_ptr).flags, (*target_ptr).hot_size) };
    let tier0_kind = flags & (TIER0 | TRANSLATION | PIC);
    if (tier0_kind != TIER0 && tier0_kind != (TIER0 | TRANSLATION | PIC))
        || hot_size != 0
        || is_superseded_id(target_id)
        || is_dead_id(target_id)
    {
        return false;
    }
    let Some(encoded) =
        crate::cache_s1::encode_tier0_incoming_slot(at_off, is_guarded, is_checked)
    else {
        return false;
    };
    // SAFETY: `&raw mut (*target_ptr).patch` points to the 4-word patch array of live store record `target_ptr`.
    unsafe { crate::cache_s1::try_record_tier0_patch(&raw mut (*target_ptr).patch, encoded) }
}
fn record_tier0_incoming(target_id: u32, at_off: u64, is_guarded: bool) -> bool {
    record_tier0_incoming_slot(target_id, at_off, is_guarded, false)
}

fn patch_matching_exits(
    source: &Block,
    code: &Block,
    form: crate::cache_s1::Form,
    dest: u64,
    named: &impl Fn(&LinkPoint) -> bool,
    upgrade_checked: bool,
) -> (u64, bool) {
    use crate::cache_s1::Form;
    let direct = matches!(form, Form::Local | Form::Guarded | Form::GuardedPic);
    let tier0_kind = code.flags & (TIER0 | TRANSLATION | PIC);
    let code_id = id_of(code);
    let record_incoming = matches!(form, Form::Local | Form::Guarded | Form::GuardedPic)
        && (tier0_kind == TIER0 || tier0_kind == (TIER0 | TRANSLATION | PIC))
        && !is_superseded_id(code_id);
    let record_checked_upgrade = !upgrade_checked
        && form == Form::Checked
        && source.flags & TIER0 == 0
        && tier0_promotable(code)
        && !is_superseded_id(code_id);
    let is_guarded = matches!(form, Form::Guarded | Form::GuardedPic);
    let mut made = 0;
    let mut far = false;
    for p in source.links.iter().filter(|p| named(p)) {
        // L-b: the exit's trampoline, where its word may change under execution (`b` to the cold exit).
        let (at_b, admitted) = (source.link_at(p.offset), source.admitted_at(p));
        // (Not into a position-independent translation's stub: it needs the RIP in x0, which the move after the
        // trampoline makes.)
        if direct && form != Form::GuardedPic && natemu_abi::shared::patchable(admitted, 0x1400_0000) {
            match crate::cache_s1::branch_in_reach(at_b, dest) {
                Some(b) => {
                    if !record_incoming || record_tier0_incoming(code_id, at_b, is_guarded) {
                        #[cfg(feature = "link-check")]
                        check_patch(source, block_by_id(code_id), form, dest);
                        if patch(at_b, admitted, b) {
                            made += 1;
                        }
                    }
                }
                None => far = true,
            }
        }
        // L-s: the `svc #LINK` after the RIP move (a block placed whole; a split block's exit reached in its cold code,
        // whose trampoline is linked already; every checked link).
        let at_s = u64::from(source.code) + svc_slot(source, p);
        let expected_checked = (upgrade_checked && direct && code.flags & TIER0 == 0)
            .then(|| {
                let k = vm_slot(source.context);
                (k != 0)
                    .then(|| {
                        crate::cache_s1::branch_in_reach(
                            at_s,
                            area::head_at(u64::from(source.code), slot_at(k)),
                        )
                    })
                    .flatten()
            })
            .flatten();
        if let Some(old_s) = crate::cache_s1::can_upgrade_checked_word(
            word(at_s),
            expected_checked,
            upgrade_checked,
            direct,
            code.flags & TIER0 != 0,
        ) {
            match crate::cache_s1::branch_in_reach(at_s, dest) {
                Some(b) => {
                    let recorded = if record_incoming {
                        record_tier0_incoming(code_id, at_s, is_guarded)
                    } else {
                        if record_checked_upgrade {
                            let _ = record_tier0_incoming_slot(code_id, at_s, false, true);
                        }
                        true
                    };
                    if recorded {
                        #[cfg(feature = "link-check")]
                        check_patch(source, block_by_id(code_id), form, dest);
                        if patch(at_s, old_s, b) {
                            made += 1;
                        }
                    }
                }
                None => far = true,
            }
        }
    }
    (made, far)
}

fn record_link_stats(
    source: &Block,
    target: &Block,
    form: crate::cache_s1::Form,
    facts: &crate::cache_s1::LinkFacts,
    made: u64,
    stuck: bool,
    far: bool,
) {
    use crate::cache_s1::Form;
    let c = control();
    if far {
        c.unified.links_far += 1;
    }
    let target_pic = target.flags & (INSTANCE | TRANSLATION) != 0;
    match form {
        Form::Local => c.unified.links_local += made,
        Form::Guarded => {
            c.unified.links_guarded += made;
            if !user(source.context) {
                c.unified.links_guarded_sup += made;
            }
        }
        Form::GuardedPic => {
            c.unified.links_guarded += made;
            c.unified.links_guarded_pic += made;
        }
        _ => {
            c.unified.links_checked += made;
            // U6: why the exit is checked ([`area::unified::CHECKED_BY`]).
            let one_page = facts.target_absolute && target.source_gpa[1] == u64::MAX;
            let by = if stuck {
                7
            } else if far {
                6
            } else if !user(source.context) {
                usize::from(!one_page || facts.source_pic)
            } else if facts.source_pic {
                2
            } else if !facts.target_absolute {
                3
            } else if !facts.spec_ok {
                5
            } else {
                4
            };
            c.unified.links_checked_by[by] += made;
        }
    }
    // (The PIC study's counters, which the K1 report keeps: a checked link with a position-independent end, and links
    // by class.)
    // (U6: a guarded link into a translation is one too: checked at every transfer, by the stub.)
    if matches!(form, Form::Checked | Form::GuardedPic) && (facts.source_pic || target_pic) {
        counted(count::CHECKED_LINKS);
    }
    if form == Form::Local && facts.source_pic {
        counted(count::LINKS + pic::Class::SamePage as usize);
    } else if matches!(form, Form::Checked | Form::GuardedPic) && !facts.source_pic && target_pic {
        counted(count::LINKS + pic::Class::AbsoluteToShared as usize);
    }
}

/// Pre-links direct (`Local`, `Guarded`, `GuardedPic`) constant exits of a freshly placed block `source` whose
/// targets are already placed, live, synchronized (`behind(stamp) == 0`), and uninhibited by breakpoints or limits.
fn prelink_placed(source: &Block, mut page_answer: impl FnMut(u64) -> Option<(u64, u32)>) -> u64 {
    use crate::cache_s1::Form;
    let c = control();
    if c.reuse == REUSE_CHECK
        || (c.pic_test | c.store_test | c.stop_test) != 0
        || cfg!(any(feature = "pic-count", feature = "dispatch-study", feature = "io-test-hooks"))
    {
        return 0;
    }
    if !tier0_chunk_live(source)
        || is_dead(source)
        || source.flags & (STEP | SYSTEM | TRANSLATION | INSTANCE | PIC | DEAD) != 0
        || gen_wrapped() != 0
        || armed_count().load(SeqCst) != 0
    {
        return 0;
    }
    let here = source.rip;
    let bits32_ctx = bits32(source.context);
    let sp = here >> 12;
    let mut total_made = 0u64;
    for idx in 0..source.links.len() {
        let p = source.links[idx];
        if p.offset == 0 || source.rep_exit(u64::from(p.offset)) {
            continue;
        }
        let to = p.target;
        if source.links[..idx].iter().any(|prev| prev.offset != 0 && prev.target == to) {
            continue;
        }
        if source
            .links
            .iter()
            .any(|q| q.offset != 0 && q.target == to && source.rep_exit(u64::from(q.offset)))
        {
            continue;
        }
        if (bits32_ctx && to >> 32 != 0) || !natemu_abi::execution::canonical(to) {
            continue;
        }
        let mut l1_ok = false;
        let target = if to == here {
            source
        } else if let Some(tid) = l1_current(to, source.context) {
            let b = block_by_id(tid);
            if !tier0_chunk_live(b)
                || is_dead(b)
                || is_superseded(b)
                || b.flags & (SYSTEM | STEP | TAIL_FLAG | area::INTERPRETED) != 0
                || b.context != source.context
            {
                continue;
            }
            let (vw, vb) = area::x87_varied_bit(to);
            let varied = b.spec != 0 && (c.x87_varied[vw] & vb != 0);
            if crate::cache_s1::peek_spec_ok(b.spec, varied, Some(source.spec)) {
                l1_ok = true;
                b
            } else {
                b
            }
        } else {
            source
        };
        let target = if to == here || l1_ok {
            target
        } else {
            if !crate::cache_s1::prelink_probe_l2(source.flags, here, to) {
                continue;
            }
            let tp = to >> 12;
            let Some(gpa0) = (if tp == sp {
                Some(source.source_gpa[0])
            } else if source.source_gpa[1] != u64::MAX && tp == sp.wrapping_add(1) {
                Some(source.source_gpa[1])
            } else {
                page_answer(to & !0xfff).map(|(g, _)| g)
            }) else {
                continue;
            };
            let Some((b, _)) = lookup_peek(to, source.context, gpa0, false, Some(source.spec), |va| {
                let vp = va >> 12;
                if vp == sp {
                    Some((source.source_gpa[0], 0))
                } else if source.source_gpa[1] != u64::MAX && vp == sp.wrapping_add(1) {
                    Some((source.source_gpa[1], 0))
                } else {
                    page_answer(va)
                }
            }) else {
                continue;
            };
            if !tier0_chunk_live(b)
                || b.flags & (SYSTEM | STEP | DEAD | TAIL_FLAG | area::INTERPRETED) != 0
            {
                continue;
            }
            b
        };
        if !tier0_chunk_live(target) {
            continue;
        }
        let Some((facts, form, dest)) = build_link_plan(source, target, here, to) else {
            continue;
        };
        if !matches!(form, Form::Local | Form::Guarded | Form::GuardedPic) {
            continue;
        }
        let code = code_of(target);
        let held = direct_limits_held(form, facts.source_pic, target, to);
        let armed = armed_count().load(SeqCst);
        let behind_mask = if code.stamp == 0 { u64::MAX } else { behind(code.stamp) };
        let target_ready_live = tier0_chunk_live(target)
            && tier0_chunk_live(source)
            && !is_dead(target)
            && !is_superseded(target)
            && !is_dead(source);
        let sti_self_loop = (target.flags & source.flags & STI_FIRST != 0) && to == here;
        if !crate::cache_s1::prelink_direct_allowed(
            form,
            target_ready_live,
            code.stamp,
            behind_mask,
            armed,
            held,
            sti_self_loop,
        ) {
            continue;
        }
        let named = |q: &LinkPoint| q.offset != 0 && pic::moved(q.target, source.rip, here, bits32_ctx) == to;
        let (made, far) = patch_matching_exits(source, code, form, dest, &named, false);
        if made != 0 {
            record_link_stats(source, target, form, &facts, made, false, far);
            total_made += made;
        }
    }
    total_made
}

pub fn link(source_id: u32, target_id: u32, here: u64, to: u64) -> Linked {
    link_inner(source_id, target_id, here, to, false)
}
fn link_inner(
    source_id: u32,
    target_id: u32,
    here: u64,
    to: u64,
    upgrade_checked: bool,
) -> Linked {
    use crate::cache_s1::Form;
    let source = block_by_id(source_id);
    let target = block_by_id(target_id);
    let code = code_of(target);
    if !tier0_chunk_live(source)
        || !tier0_chunk_live(target)
        || !tier0_chunk_live(code)
        || is_dead(source)
        || is_dead(target)
        || is_superseded(target)
        || source.context != target.context
    {
        control().unified.link_none[area::unified::NO_DEAD] += 1;
        return Linked::None;
    }
    let bits32_ctx = bits32(source.context);
    let named = |p: &LinkPoint| p.offset != 0 && pic::moved(p.target, source.rip, here, bits32_ctx) == to;
    let Some((facts, mut form, mut dest)) = build_link_plan(source, target, here, to) else {
        control().unified.link_none[area::unified::NO_FORM] += 1;
        return Linked::None;
    };
    let mut direct = matches!(form, Form::Local | Form::Guarded | Form::GuardedPic);
    let mut stuck = false;
    if direct {
        let held = direct_limits_held(form, facts.source_pic, target, to);
        if armed_count().load(SeqCst) != 0 || held {
            control().unified.links_armed += 1;
            return Linked::Armed;
        }
        let waits = if code.stamp == 0 { 0 } else { behind(code.stamp) };
        if code.stamp == 0 || waits != 0 {
            control().unified.links_deferred_synced += 1;
            // A peer that stays behind long after its kick (its doorbell is off, or its thread is not running) would
            // hold this exit at a linker trip a pass for as long as it does: the exit is made checked instead (it
            // enters through the taker's own L1, which needs nothing of the peer), for good.
            let slot = if facts.rep_exit { 0 } else { vm_slot(source.context) };
            if !nudge_behind(waits) || slot == 0 {
                return Linked::Deferred;
            }
            (form, direct, stuck) = (Form::Checked, false, true);
            dest = area::head_at(u64::from(source.code), slot_at(slot));
        }
    }
    let defer_tier0 = source.flags & TIER0 == 0 && tier0_promotable(code);
    let (mut made, far) = patch_matching_exits(source, code, form, dest, &named, upgrade_checked);
    // A direct link's target out of `b` reach (another region): the exit is made checked instead, in its `svc` word.
    if far && direct && made == 0 && !facts.rep_exit {
        let k = vm_slot(source.context);
        let code_id = id_of(code);
        let record_checked_upgrade =
            !upgrade_checked && defer_tier0 && !is_superseded_id(code_id);
        for p in source.links.iter().filter(|p| k != 0 && named(p)) {
            let at_s = u64::from(source.code) + svc_slot(source, p);
            let slot = area::head_at(u64::from(source.code), slot_at(k));
            if word(at_s) == pic::SVC_LINK
                && let Some(b) = crate::cache_s1::branch_in_reach(at_s, slot)
            {
                if record_checked_upgrade {
                    let _ = record_tier0_incoming_slot(code_id, at_s, false, true);
                }
                made += u64::from(patch(at_s, pic::SVC_LINK, b));
                form = Form::Checked;
            }
        }
    }
    let c = control();
    if made == 0 {
        if far && !defer_tier0 {
            c.unified.links_far += 1;
        }
        let cause = if far && defer_tier0 {
            area::unified::NO_FORM
        } else {
            area::unified::NO_ALREADY
        };
        c.unified.link_none[cause] += 1;
        return Linked::None;
    }
    record_link_stats(source, target, form, &facts, made, stuck, far);
    if !upgrade_checked && crate::cache_s1::is_temp_checked_tier0(source.flags & TIER0 == 0, form, tier0_promotable(code)) {
        Linked::TempChecked(made)
    } else {
        Linked::Made(made)
    }
}
/// U6 (hypothesis C): [`link`] deferred the exit of `source_id` to `target_id` for `synced`. Kept, to be made at this
/// vCPU's next linker trips and misses ([`drain_links`]) instead of at this exit's own next trip: a peer that was in
/// its resident when the target was stamped has usually left it by then, and the exit's next pass is linked.
pub fn queue_link(source_id: u32, target_id: u32, here: u64, to: u64, generation: u64) {
    let c = control();
    let key = u64::from(source_id) | u64::from(target_id) << 32;
    if c.link_queue_live != 0 && c.link_queue.iter().any(|e| e[0] == key && e[1] == here && e[2] == to) {
        return;
    }
    let at = (c.link_queue_next as usize) % area::LINK_QUEUE;
    if c.link_queue[at][0] == 0 {
        c.link_queue_live += 1;
    }
    c.link_queue[at] = [key, here, to, generation, 0];
    c.link_queue_next += 1;
    c.unified.links_queued += 1;
    debug_assert_eq!(
        c.link_queue_live,
        c.link_queue.iter().filter(|e| e[0] != 0).count() as u64
    );
}
/// U6: tries the queued links again (the same [`link`], with every check it makes at a linker trip: both blocks live
/// by generation, the armed count, the limits, `synced`). An entry of another flush generation is dropped (its ids
/// are that epoch's), as is one tried [`area::LINK_QUEUE_TRIES`] times. The words linked.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ForwardOutcome {
    Done,
    Deferred(u64),
}
/// Patches a Tier-0 block's `ENTRY_OFFSET` `NOP` to jump directly over its 6-word counter
/// prologue (`b body_entry_at(0)`), used when promotion is permanently refused (`BLOCK_NO_PROMOTE`) or in flight.
pub fn bypass_tier0_prologue_id(id: u32) {
    const NOP: u32 = 0xd503_201f;
    let b = block_by_id(id);
    if !crate::cache_s1::tier0_prologue_patchable(b, false) {
        return;
    }
    let tier0_nop = u64::from(b.code) + u64::from(natemu_abi::execution::ENTRY_OFFSET);
    if word(tier0_nop) != NOP {
        return;
    }
    if let Some(b_body) = crate::cache_s1::branch_in_reach(tier0_nop, b.body_entry_at(0)) {
        let _ = patch(tier0_nop, NOP, b_body);
    }
}
/// Restores a Tier-0 block's `ENTRY_OFFSET` `b body_entry` back to `NOP` before clearing `BLOCK_PROMOTING` after a
/// transient promotion failure, while refusing to overwrite an already-superseded block.
pub fn restore_tier0_prologue_id(id: u32) {
    const NOP: u32 = 0xd503_201f;
    let b = block_by_id(id);
    if !crate::cache_s1::tier0_prologue_patchable(b, true) {
        return;
    }
    let tier0_nop = u64::from(b.code) + u64::from(natemu_abi::execution::ENTRY_OFFSET);
    if let Some(b_body) = crate::cache_s1::branch_in_reach(tier0_nop, b.body_entry_at(0))
        && word(tier0_nop) == b_body
    {
        let _ = patch(tier0_nop, b_body, NOP);
    }
}
/// R2-safe Tier-0 -> Tier-1 entry forwarding at `tier0.code + ENTRY_OFFSET` (the `NOP` jumped to by both `Form::Local`
/// links and `tier0`'s `guard_stub`):
/// - Case 1a: Same 1-page source (`tier1.source_gpa == tier0.source_gpa`), matching `page_generations[0]`, `tier1.spec == 0`,
///   and within +-128 MiB reach: wait for R2/U3 (`armed == 0 && !limited && behind(tier1.stamp) == 0`, deferring on
///   `forward_queue` if busy), then patch `NOP -> b tier1.entry_at(0)`.
/// - Case 1b: Same 1-page source beyond +-128 MiB `b` reach: claim `BLOCK_TIER0_FAR_CLAIMED`, write 4-word
///   `movz/movk x1 + br x1` targeting `tier1.entry_at(exec_code_va())` into `tier0`'s `far_stub`, flush I-cache,
///   wait for `behind(stamp) == 0` with `!armed && !limited`, then patch `NOP -> b far_stub`.
/// - Case 1c: Cross-page `Tier1`, `page_generations`/`spec` mismatch, or stuck R2 retries: redirect `NOP -> b far_stub`
///   where `far_stub` reconstructs `x0 = rip` and branches to `DISPATCH_MISS` (trapping at most once per stale vCPU to
///   resolve `Tier1` in L2 and update `DL1`), falling back to `b tier0.body_entry_at(0)` only if no `relink_stub` is
///   available or out of +-128 MiB reach.
pub fn forward_tier0(tier0_id: u32, tier1_id: u32, generation: u64) {
    if let ForwardOutcome::Deferred(far_stamp) = try_forward_tier0(tier0_id, tier1_id, 0, false) {
        queue_forward(tier0_id, tier1_id, generation, far_stamp);
    }
}
/// Forwards a promoted `same_pages` guarded Tier-0 block's guard stub directly to `tier1`'s guard stub
/// (`b tier1_guard`). When out of +-128 MiB reach, leaves `b GUARD_MISS` intact so stale `DL1[tier0]` entries
/// never livelock on `check_stub` after CTLB eviction.
fn forward_tier0_guard(tier0: &Block, tier1: &Block) {
    const NOP: u32 = 0xd503_201f;
    if !tier0_chunk_live(tier0)
        || !tier0_chunk_live(tier1)
        || is_superseded(tier1)
        || is_dead(tier1)
        || (tier0.flags & (GUARDED | PIC)) != (tier1.flags & (GUARDED | PIC))
        || tier0.flags & GUARDED == 0
    {
        return;
    }
    let tier0_guard = u64::from(tier0.code).wrapping_sub(u64::from(tier0.guard_lead()));
    if word(tier0_guard) != NOP {
        return;
    }
    let tier1_guard = u64::from(tier1.code).wrapping_sub(u64::from(tier1.guard_lead()));
    let reach = if control().guard_far_test != 0 {
        None
    } else {
        crate::cache_s1::branch_in_reach(tier0_guard, tier1_guard)
    };
    if let Some(b_guard) = reach
        && patch(tier0_guard, NOP, b_guard)
    {
        control().unified.guard_forwards += 1;
    }
}
/// R2-safe back-patching of incoming `Form::Local` / `Form::Guarded` / `Form::GuardedPic` branch sites recorded in `tier0.patch`:
/// - Direct patch `expected_old_b -> new_b` when `direct_forwarded` (`same_pages`) and in +-128 MiB reach.
/// - Keep far Case-1b `Form::Local` pointing at `tier0_entry -> far_stub -> tier1` (0 traps, no DL1 lookup).
/// - Convert Case-1c, mismatched-guard, and far guarded callers to `Form::Checked` (`b slot_at(k)`).
/// Returns `true` iff no recorded slot still directly branches to `expected_old_b`.
fn backpatch_tier0_callers(tier0: &Block, tier1: &Block, direct_forwarded: bool) -> bool {
    use crate::cache_s1::Tier0BackpatchAction;
    if tier0.hot_size != 0 || !tier0_chunk_live(tier0) || !tier0_chunk_live(tier1) {
        return true;
    }
    let row_end = control().store_row_end;
    let tier0_entry = tier0.entry_at(0);
    let tier0_guard = u64::from(tier0.code).wrapping_sub(u64::from(tier0.guard_lead()));
    let tier1_entry = tier1.entry_at(0);
    let tier1_guard_ok = (tier0.flags & (GUARDED | PIC)) == (tier1.flags & (GUARDED | PIC))
        && tier0.flags & GUARDED != 0;
    let tier1_guard = u64::from(tier1.code).wrapping_sub(u64::from(tier1.guard_lead()));
    let k = vm_slot(tier0.context);
    let mut all_converted = true;
    for slot in &tier0.patch {
        let packed = unsafe { AtomicU32::from_ptr((&raw const *slot).cast_mut()) }.load(Acquire);
        let Some((at_off, is_guarded, is_checked)) =
            crate::cache_s1::decode_tier0_incoming_slot(packed)
        else {
            continue;
        };
        if at_off >= row_end || area::store::in_region(at_off) < area::REGION_HEAD {
            continue;
        }
        if is_checked {
            if let Some(source) = block_at(exec_code_va() + at_off)
                && source.flags & (STEP | TAIL_FLAG | SYSTEM | INSTANCE) == 0
                && tier0_chunk_live(source)
                && !is_dead(source)
                && source.context == tier1.context
                && let Some(p) = source.links.iter().find(|p| {
                    p.offset != 0
                        && u64::from(source.code) + svc_slot(source, p) == at_off
                        && !source.rep_exit(u64::from(p.offset))
                })
            {
                let _ = link_inner(id_of(source), id_of(tier1), source.rip, p.target, true);
            }
            continue;
        }
        let (old_dest, new_dest) = if is_guarded {
            (tier0_guard, tier1_guard)
        } else {
            (tier0_entry, tier1_entry)
        };
        let Some(expected_old_b) = crate::cache_s1::branch_in_reach(at_off, old_dest) else {
            continue;
        };
        let new_b = crate::cache_s1::branch_in_reach(at_off, new_dest);
        match crate::cache_s1::decide_tier0_backpatch(
            direct_forwarded,
            is_guarded,
            tier1_guard_ok,
            new_b,
        ) {
            Tier0BackpatchAction::Direct(b) => {
                if word(at_off) == expected_old_b {
                    let _ = patch(at_off, expected_old_b, b);
                }
            }
            Tier0BackpatchAction::KeepDirectFar => {}
            Tier0BackpatchAction::MakeChecked => {
                if word(at_off) != expected_old_b {
                    continue;
                }
                if k != 0
                    && let Some(source) = block_at(exec_code_va() + at_off)
                    && source.flags & (STEP | TAIL_FLAG | SYSTEM | INSTANCE) == 0
                    && source.context == tier0.context
                    && tier0_chunk_live(source)
                    && !is_dead(source)
                {
                    if source.hot_size != 0 && in_hot(source, at_off) {
                        if let Some(p) = source
                            .links
                            .iter()
                            .find(|p| p.offset != 0 && source.link_at(p.offset) == at_off)
                            && !source.rep_exit(u64::from(p.offset))
                        {
                            let at_s = u64::from(source.code) + svc_slot(source, p);
                            let slot_off = area::head_at(at_s, slot_at(k));
                            if let Some(b_slot) = crate::cache_s1::branch_in_reach(at_s, slot_off) {
                                let cur_s = word(at_s);
                                if cur_s == pic::SVC_LINK {
                                    let _ = patch(at_s, pic::SVC_LINK, b_slot);
                                } else if let Some(old_s) =
                                    crate::cache_s1::branch_in_reach(at_s, old_dest)
                                    && cur_s == old_s
                                {
                                    let _ = patch(at_s, old_s, b_slot);
                                }
                                if word(at_s) == b_slot {
                                    let admitted = source.admitted_at(p);
                                    if natemu_abi::shared::patchable(expected_old_b, admitted)
                                        && word(at_off) == expected_old_b
                                    {
                                        let _ = patch(at_off, expected_old_b, admitted);
                                    }
                                }
                            }
                        }
                    } else if let Some(p) = source.links.iter().find(|p| {
                        p.offset != 0 && u64::from(source.code) + svc_slot(source, p) == at_off
                    }) && !source.rep_exit(u64::from(p.offset))
                    {
                        let slot_off = area::head_at(at_off, slot_at(k));
                        if let Some(b_slot) = crate::cache_s1::branch_in_reach(at_off, slot_off)
                            && word(at_off) == expected_old_b
                        {
                            let _ = patch(at_off, expected_old_b, b_slot);
                        }
                    }
                }
                if word(at_off) == expected_old_b {
                    all_converted = false;
                }
            }
        }
    }
    all_converted
}
fn try_forward_tier0(
    tier0_id: u32,
    tier1_id: u32,
    saved_stamp: u64,
    fallback_relink: bool,
) -> ForwardOutcome {
    const NOP: u32 = 0xd503_201f;
    if tier0_id == 0
        || tier1_id == 0
        || tier0_id == tier1_id
        || !valid_block_id(tier0_id)
        || !valid_block_id(tier1_id)
        || !tier0_chunk_live_id(tier0_id)
        || !tier0_chunk_live_id(tier1_id)
    {
        return ForwardOutcome::Done;
    }
    let tier0_ptr = block_ptr_by_id(tier0_id);
    // SAFETY: `tier0_id` was validated via `valid_block_id`; copy scalar fields via `*mut Block` before mutating `state`.
    let (
        tier0_flags,
        tier0_rip,
        tier0_context,
        tier0_code,
        tier0_relink_stub,
        tier0_source_gpa,
        tier0_page_gen0,
        tier0_body_entry,
    ) = unsafe {
        (
            (*tier0_ptr).flags,
            (*tier0_ptr).rip,
            (*tier0_ptr).context,
            (*tier0_ptr).code,
            (*tier0_ptr).relink_stub,
            (*tier0_ptr).source_gpa,
            (*tier0_ptr).page_generations[0],
            (*tier0_ptr).body_entry_at(0),
        )
    };
    let tier1 = code_of(block_by_id(tier1_id));
    let is_pic = tier0_flags & PIC != 0;
    let same_rip = if is_pic {
        ((tier0_rip ^ tier1.rip) & ((1 << 63) | 0xfff)) == 0
    } else {
        tier0_rip == tier1.rip
    };
    if tier0_flags & (TIER0 | TAIL_FLAG | STEP | SYSTEM) != TIER0
        || tier1.flags & (TIER0 | INSTANCE | SYSTEM | STEP | TAIL_FLAG | area::INTERPRETED) != 0
        || (tier0_flags ^ tier1.flags) & (TRANSLATION | PIC) != 0
        || !same_rip
        || tier0_context != tier1.context
        || is_dead_id(tier0_id)
        || is_dead(tier1)
    {
        return ForwardOutcome::Done;
    }
    let tier0_nop = u64::from(tier0_code) + u64::from(natemu_abi::execution::ENTRY_OFFSET);
    let b_body = (tier0_flags & TIER0_PROLOGUE != 0)
        .then(|| crate::cache_s1::branch_in_reach(tier0_nop, tier0_body_entry))
        .flatten();
    let cur = word(tier0_nop);
    if cur != NOP && Some(cur) != b_body {
        return ForwardOutcome::Done;
    }
    let patch_entry = |dest: u32| -> bool {
        crate::cache_s1::patch_tier0_entry_slot(
            b_body,
            dest,
            || word(tier0_nop),
            |expected, new| patch(tier0_nop, expected, new),
        )
    };
    let is_blocked = |stamp: u64| -> (bool, u64) {
        let waits = if stamp == 0 { u64::MAX } else { behind(stamp) };
        let limit_held = if is_pic {
            any_limit()
        } else {
            limited(tier1.rip, tier1.guest_bytes)
        };
        let blocked = armed_count().load(SeqCst) != 0
            || limit_held
            || waits != 0
            || {
                #[cfg(feature = "io-test-hooks")]
                {
                    control().guard_stop_break[0] != 0
                }
                #[cfg(not(feature = "io-test-hooks"))]
                {
                    false
                }
            };
        (blocked, waits)
    };
    let claim_far = || -> bool {
        // SAFETY: `tier0_ptr` points to a live record in `RECORDS_VA` (`noalias` free).
        let prev = unsafe {
            AtomicU32::from_ptr(&raw mut (*tier0_ptr).state)
                .fetch_or(BLOCK_TIER0_FAR_CLAIMED, SeqCst)
        };
        prev & BLOCK_TIER0_FAR_CLAIMED == 0
    };
    let write_far_stub = |far_off: u64, words: [u32; 4]| {
        unsafe {
            let ptr = write_ptr_for_offset(far_off).cast::<u32>();
            for (i, &w) in words.iter().enumerate() {
                ptr.add(i).write_volatile(w);
            }
        }
        synchronize_code(write_ptr_for_offset(far_off) as u64, exec_code_va() + far_off, 16);
    };
    let same_pages = tier1.source_gpa == tier0_source_gpa
        && tier1.page_generations[0] == tier0_page_gen0
        && tier1.spec == 0;
    let direct_branch = same_pages
        .then(|| crate::cache_s1::branch_in_reach(tier0_nop, tier1.entry_at(0)))
        .flatten();
    let mut owns_far = saved_stamp != 0;
    if let Some(b_direct) = direct_branch {
        if !fallback_relink {
            unsafe { AtomicU64::from_ptr(&raw mut (*store_header()).direct_links) }.fetch_add(1, SeqCst);
            let (blocked, waits) = is_blocked(tier1.stamp);
            if !blocked {
                if patch_entry(b_direct) {
                    control().tier0_stats.promotes_forwarded_direct += 1;
                    let tier0 = block_by_id(tier0_id);
                    forward_tier0_guard(tier0, tier1);
                    let _ = backpatch_tier0_callers(tier0, tier1, true);
                }
                return ForwardOutcome::Done;
            }
            if waits == 0 || waits == u64::MAX || !nudge_behind(waits) {
                return ForwardOutcome::Deferred(0);
            }
            // Peer stayed behind after being kicked: fall through to Case 1c (`relink_stub -> DISPATCH_MISS`).
        }
    } else if same_pages && tier0_relink_stub != 0 && !fallback_relink {
        let far_off = u64::from(tier0_code) + u64::from(tier0_relink_stub);
        if let Some(b_far) = crate::cache_s1::branch_in_reach(tier0_nop, far_off) {
            let far_stamp = if saved_stamp != 0 {
                saved_stamp
            } else {
                if !claim_far() {
                    // Another vCPU won Case 1b ownership of `far_stub` and handles patching/queuing.
                    return ForwardOutcome::Done;
                }
                owns_far = true;
                let target_va = tier1.entry_at(exec_code_va());
                debug_assert_eq!(target_va >> 48, 0);
                write_far_stub(
                    far_off,
                    [
                        0xd280_0001u32 | (((target_va & 0xffff) as u32) << 5),
                        0xf2a0_0001u32 | ((((target_va >> 16) & 0xffff) as u32) << 5),
                        0xf2c0_0001u32 | ((((target_va >> 32) & 0xffff) as u32) << 5),
                        0xd61f_0020u32, // br x1
                    ],
                );
                stamp_now().max(tier1.stamp).max(1)
            };
            unsafe { AtomicU64::from_ptr(&raw mut (*store_header()).direct_links) }.fetch_add(1, SeqCst);
            let (blocked, waits) = is_blocked(far_stamp);
            if !blocked {
                if patch_entry(b_far) {
                    control().tier0_stats.promotes_forwarded_relink += 1;
                    let tier0 = block_by_id(tier0_id);
                    forward_tier0_guard(tier0, tier1);
                    let _ = backpatch_tier0_callers(tier0, tier1, true);
                }
                return ForwardOutcome::Done;
            }
            if waits == 0 || waits == u64::MAX || !nudge_behind(waits) {
                return ForwardOutcome::Deferred(far_stamp);
            }
            // Peer stayed behind after being kicked: fall through to Case 1c (`relink_stub -> DISPATCH_MISS`).
        }
    }
    // Case 1c: cross-page Tier-1, generation/spec mismatch, or stuck R2 retries ->
    // convert recorded direct callers FIRST, then redirect `relink_stub` (`far_stub`) to `DISPATCH_MISS`.
    // If any recorded direct caller could not be converted, fall back to `b_body` so it never loops on `DISPATCH_MISS`.
    let far_miss = if tier0_relink_stub != 0 {
        let far_off = u64::from(tier0_code) + u64::from(tier0_relink_stub);
        let miss_off = area::head_at(far_off + 12, area::DISPATCH_MISS as u64);
        match (
            crate::cache_s1::branch_in_reach(tier0_nop, far_off),
            crate::cache_s1::branch_in_reach(far_off + 12, miss_off),
        ) {
            (Some(b_far), Some(b_miss)) => Some((far_off, b_far, b_miss)),
            _ => None,
        }
    } else {
        None
    };
    let all_converted = backpatch_tier0_callers(block_by_id(tier0_id), tier1, false);
    match crate::cache_s1::choose_case1c_entry(far_miss.map(|(_, f, _)| f), all_converted, b_body) {
        Some((b_far, true)) => {
            let (far_off, _, b_miss) = far_miss.expect("far_miss present");
            if !owns_far && !claim_far() {
                return ForwardOutcome::Done;
            }
            write_far_stub(
                far_off,
                crate::cache_s1::tier0_miss_stub_words(tier0_rip, is_pic, b_miss),
            );
            if patch_entry(b_far) {
                let stats = &mut control().tier0_stats;
                stats.promotes_forwarded_relink += 1;
                stats.promotes_forwarded_miss += 1;
            }
        }
        Some((b, false)) => {
            if (word(tier0_nop) == NOP && patch(tier0_nop, NOP, b)) || word(tier0_nop) == b {
                control().tier0_stats.promotes_forwarded_relink += 1;
            }
        }
        None => {}
    }
    ForwardOutcome::Done
}
fn queue_forward(tier0_id: u32, tier1_id: u32, generation: u64, far_stamp: u64) {
    let c = control();
    let key = u64::from(tier0_id) | (u64::from(tier1_id) << 32);
    if c.forward_queue_live != 0 && c.forward_queue.iter().any(|e| e[0] == key && e[1] == generation) {
        return;
    }
    let at = (c.forward_queue_next as usize) % area::FORWARD_QUEUE;
    if c.forward_queue[at][0] == 0 {
        c.forward_queue_live += 1;
    }
    c.forward_queue[at] = [key, generation, 0, far_stamp];
    c.forward_queue_next = c.forward_queue_next.wrapping_add(1);
    debug_assert_eq!(
        c.forward_queue_live,
        c.forward_queue.iter().filter(|e| e[0] != 0).count() as u64
    );
}
pub fn drain_forwards(generation: u64) {
    if control().forward_queue_live == 0 {
        debug_assert!(control().forward_queue.iter().all(|e| e[0] == 0));
        return;
    }
    for k in 0..area::FORWARD_QUEUE {
        let [key, of, tries, far_stamp] = control().forward_queue[k];
        if key == 0 {
            continue;
        }
        {
            let c = control();
            c.forward_queue[k][0] = 0;
            c.forward_queue_live -= 1;
        }
        if of != generation {
            continue;
        }
        let tid0 = key as u32;
        let tid1 = (key >> 32) as u32;
        if !tier0_chunk_live_id(tid0) || !tier0_chunk_live_id(tid1) {
            continue;
        }
        let fallback = tries + 1 >= area::LINK_QUEUE_TRIES;
        if let ForwardOutcome::Deferred(next_stamp) =
            try_forward_tier0(tid0, tid1, far_stamp, fallback)
            && !fallback
        {
            let c = control();
            if c.forward_queue[k][0] == 0 {
                c.forward_queue_live += 1;
            }
            c.forward_queue[k] = [key, of, tries + 1, next_stamp];
        }
    }
    debug_assert_eq!(
        control().forward_queue_live,
        control().forward_queue.iter().filter(|e| e[0] != 0).count() as u64
    );
}
pub fn drain_links(generation: u64) -> u64 {
    drain_forwards(generation);
    if control().link_queue_live == 0 {
        debug_assert!(control().link_queue.iter().all(|e| e[0] == 0));
        return 0;
    }
    let mut made = 0;
    for k in 0..area::LINK_QUEUE {
        let [key, here, to, of, tries] = control().link_queue[k];
        if key == 0 {
            continue;
        }
        {
            let c = control();
            c.link_queue[k][0] = 0;
            c.link_queue_live -= 1;
        }
        if of != generation {
            continue;
        }
        let src_id = key as u32;
        let mut tgt_id = (key >> 32) as u32;
        if !tier0_chunk_live_id(src_id) || !tier0_chunk_live_id(tgt_id) {
            continue;
        }
        {
            let t = block_by_id(tgt_id);
            let wrap = |id: u32| {
                let b = block_by_id(id);
                (id, b, is_dead(b))
            };
            if let Some(new_tgt) = crate::cache_s1::resolve_superseded_tier0_target(
                t,
                || l1_current(to, t.context).map(wrap),
                || {
                    l2_holds_tier1(to, t.context, t.source_gpa[0], |va| {
                        (t.source_gpa[1] != u64::MAX && (va >> 12) == (to >> 12).wrapping_add(1))
                            .then_some((t.source_gpa[1], 0))
                    })
                    .map(wrap)
                },
            ) {
                tgt_id = new_tgt;
            }
        }
        let resolved_key = u64::from(src_id) | (u64::from(tgt_id) << 32);
        // (A retry is not another deferral: the counter keeps counting exits that had to wait.)
        let deferred = control().unified.links_deferred_synced;
        let r = link(src_id, tgt_id, here, to);
        control().unified.links_deferred_synced = deferred;
        match r {
            Linked::Made(n) | Linked::TempChecked(n) => {
                made += n;
                control().unified.links_queue_made += 1;
            }
            Linked::Deferred if tries + 1 < area::LINK_QUEUE_TRIES => {
                let c = control();
                if c.link_queue[k][0] == 0 {
                    c.link_queue_live += 1;
                }
                c.link_queue[k] = [resolved_key, here, to, of, tries + 1];
            }
            _ => {}
        }
    }
    debug_assert_eq!(
        control().link_queue_live,
        control().link_queue.iter().filter(|e| e[0] != 0).count() as u64
    );
    made
}
/// `link-check` builds (rung 2), at every entry from the resident: the record is ready, and a guarded block's stub is
/// the 16 words its record makes (its page's generation among them).
#[cfg(feature = "link-check")]
pub fn check_entry(code: &Block) {
    let mut bad = state_acquire(code) & BLOCK_READY == 0;
    if code.flags & (GUARDED | TAIL_FLAG) == GUARDED {
        let at = u64::from(code.code) - u64::from(code.guard_lead());
        let want = code.guard_stub(control().guest_state_va);
        // (Word 0 is the forwarding slot: a `nop`, or once forwarded a `b`.)
        bad |= (1..want.len()).any(|k| word(at + 4 * k as u64) != want[k]);
    }
    if bad {
        crate::execution::halt_native([u64::from(id_of(code)), u64::from(code.flags), code.rip], natemu_abi::execution::stop::LINK_CHECK);
    }
}
/// `link-check` builds (rung 2), after a drain of `page`: no L1 entry of this vCPU names a block of that frame and no
/// code-TLB slot holds it (a full scan: what the frame's chain replaces).
#[cfg(feature = "link-check")]
fn check_drained(page: usize) {
    if is_away() {
        return; // (record ids may be another epoch's)
    }
    for t in 0..area::L1_TABLES {
        for i in 0..area::L1_ENTRIES {
            let id = if area::segment_slot(t, i) { 0 } else { l1_block(t, i) };
            if id != 0 && block_by_id(id).source_gpa.iter().any(|&g| g != u64::MAX && (g >> 12) as usize == page) {
                crate::execution::halt_native([page as u64, u64::from(id), (t * area::L1_ENTRIES + i) as u64], natemu_abi::execution::stop::LINK_CHECK);
            }
        }
    }
    for k in 0..area::CTLB_ENTRIES {
        if area::ctlb_frame(unsafe { ctlb_table().add(k).read() }) == Some(page as u64) {
            crate::execution::halt_native([page as u64, k as u64, 1], natemu_abi::execution::stop::LINK_CHECK);
        }
    }
    for k in 0..area::GTLB_ENTRIES {
        if area::gtlb_frame(unsafe { gtlb_table().add(k).read() }) == Some(page as u64) {
            crate::execution::halt_native([page as u64, k as u64, 2], natemu_abi::execution::stop::LINK_CHECK);
        }
    }
}
/// U3: counts the exit of `b` at native `offset` (a stop landed on it: one sample of the transfers out of generated
/// code) by its form as its words stand now and by privilege ([`area::Unified::transfers`]).
pub fn sample_transfer(b: &Block, offset: u64) {
    let origin = if b.flags & TAIL_FLAG != 0 { tail_origin(b) } else { b };
    if origin.flags & STEP != 0 {
        return;
    }
    let code = u64::from(origin.code);
    let lead = |at: u64| {
        let w = word(at);
        (w >> 26 == 5).then(|| {
            let to = at.wrapping_add((((w << 6) as i32 >> 6) as i64 * 4) as u64);
            let stub = block_at(exec_code_va() + to)
                .is_some_and(|t| t.flags & GUARDED != 0 && to == u64::from(t.code) - u64::from(t.guard_lead()));
            (area::store::in_region(to) < area::REGION_HEAD, stub)
        })
    };
    let computed = origin.dispatch_exit != 0 && offset == u64::from(origin.dispatch_exit);
    let point = origin.links.iter().find(|p| p.offset != 0 && (u64::from(p.offset) == offset || svc_slot(origin, p) == offset));
    let form = match point {
        _ if computed => crate::cache_s1::exit_form(true, None, None),
        Some(p) => {
            let at_b = origin.link_at(p.offset);
            let trampoline = (word(at_b) != origin.admitted_at(p)).then(|| lead(at_b)).flatten();
            let at_s = code + svc_slot(origin, p);
            let svc = (word(at_s) != pic::SVC_LINK).then(|| lead(at_s)).flatten();
            crate::cache_s1::exit_form(false, trampoline, svc)
        }
        None => return,
    };
    let cpl = usize::from(user(origin.context));
    control().unified.transfers[form][cpl] += 1;
    // U6: a checked exit, by what the slot's probe would find for its target in this vCPU's table now
    // ([`area::unified::CHECKED_TO`]), and whether its source is position-independent.
    if let (true, Some(p)) = (form == area::unified::CHECKED, point) {
        let to = pic::moved(p.target, origin.rip, running_rip(origin), bits32(origin.context));
        let t = control().l1_table as usize;
        let (w0, w1) = area::l1_slots_of(to);
        let held = (control().l1_contexts[t] == origin.context)
            .then(|| [w0, w1].into_iter().find(|&w| !area::segment_slot(t, w) && unsafe { dl1(t, w).read() }[0] == to))
            .flatten()
            .filter(|&w| l1_block(t, w) != 0);
        let far = held.is_some_and(|w| {
            let target = block_by_id(l1_block(t, w));
            target.flags & (GUARDED | PIC | TRANSLATION | INSTANCE) == GUARDED
                && origin.flags & (PIC | TRANSLATION | INSTANCE) == 0
                && (target.spec == 0 || target.spec == origin.spec)
        });
        if far {
            control().unified.transfers_checked_far[cpl] += 1;
        }
        let class = match held {
            None => 5,
            Some(w) => {
                let target = block_by_id(l1_block(t, w));
                if target.flags & (SYSTEM | STEP) != 0 || target.code_size == 0 {
                    4
                } else if target.flags & (PIC | TRANSLATION | INSTANCE) != 0 {
                    3
                } else if target.source_gpa[1] != u64::MAX {
                    2
                } else {
                    usize::from(unsafe { l1_owner(t, w).read() } & area::L1_GLOBAL == 0)
                }
            }
        };
        let u = &mut control().unified;
        u.transfers_checked[class][cpl] += 1;
        if origin.flags & (PIC | TRANSLATION | INSTANCE) != 0 {
            u.transfers_checked_pic[cpl] += 1;
        }
    }
}
/// `link-check` builds (rung 2), at every patch: nothing is behind the target's stamp, nobody is armed, both blocks
/// are ready, and the destination is what the form says (the target's entry for frames the source has, its stub at
/// offset 0, or the source context's VM-wide slot in the source's region).
#[cfg(feature = "link-check")]
fn check_patch(source: &Block, code: &Block, form: crate::cache_s1::Form, dest: u64) {
    use crate::cache_s1::Form;
    let ready = |b: &Block| state_acquire(b) & (BLOCK_READY | BLOCK_DEAD) == BLOCK_READY;
    let ok = ready(source)
        && ready(code)
        && match form {
            Form::Local => {
                behind(code.stamp) == 0
                    && armed_count().load(SeqCst) == 0
                    && (in_hot(code, dest)
                        || (dest >= u64::from(code.code) && dest < u64::from(code.code) + u64::from(code.code_size)))
                    && source.source_gpa.contains(&code.source_gpa[0])
            }
            Form::Guarded => {
                behind(code.stamp) == 0
                    && armed_count().load(SeqCst) == 0
                    && code.flags & (GUARDED | PIC) == GUARDED
                    && source.flags & (PIC | TRANSLATION | INSTANCE) == 0
                    && dest == u64::from(code.code) - u64::from(GUARD_LEAD)
            }
            Form::GuardedPic => {
                behind(code.stamp) == 0
                    && armed_count().load(SeqCst) == 0
                    && code.flags & (GUARDED | PIC) == GUARDED | PIC
                    && dest == u64::from(code.code) - u64::from(code.guard_lead())
            }
            Form::Checked => {
                let k = vm_slot(source.context);
                k != 0 && dest == area::head_at(u64::from(source.code), slot_at(k))
            }
            Form::None => false,
        };
    if !ok {
        crate::execution::halt_native([u64::from(id_of(source)), u64::from(id_of(code)), dest], natemu_abi::execution::stop::LINK_CHECK);
    }
}
/// M2 task 4, the second entry: whether `code` (a block with code) begins with the test for an open x87 run (`ldrb w0,
/// [x28, #X87_RUN]; cbnz w0, <the run's end, behind the body>`: fexc puts it there, and only there, in a unit of 32-bit code
/// that has no x87 instruction and an SSE instruction that needs the run closed; the host's code shape check pins the run's
/// end and that the block opens no run). Such a block opens no run, so behind its test none is open, to its every exit.
/// (The word after a conditional branch is a word the block reaches anyway: entering there needs no trust in the rest.)
fn run_tested(code: &Block) -> bool {
    code.code_size != 0
        && code.flags & (SYSTEM | STEP) == 0
        && natemu_abi::execution::run_test_info(|o| word(u64::from(code.code) + o), u64::from(code.code_size)).is_some()
}
/// S4a `STOP_TEST_FLUSH` handoff: record retired `origin` before `finish_invalidations` / `flush`.
pub(crate) fn publish_test_retired_origin(origin: &Block) {
    let h = store_header();
    unsafe {
        (*h).test_retired_epoch = AtomicU64::from_ptr(&raw mut (*h).epoch).load(SeqCst);
        AtomicU32::from_ptr(&raw mut (*h).test_retired_id).store(id_of(origin), Release);
    }
}
/// Verifies `STOP_TEST_FLUSH` handoff cleared `test_retired_id` inside the barrier.
pub(crate) fn test_retired_cleared() -> bool {
    let h = store_header();
    unsafe { AtomicU32::from_ptr(&raw mut (*h).test_retired_id).load(Acquire) == 0 }
}
/// S4a barrier-leader reclamation (`preclaim`: 0 = none, 1 = code+record, 2 = sys record).
/// Runs strictly inside the stopped interval of `Barrier` before `b.release(e)`.
pub(crate) fn reclaim_store_stopped(preclaim: u8) {
    let regions = store_regions();
    let h = store_header();
    unsafe {
        let epoch_at = AtomicU64::from_ptr(&raw mut (*h).epoch);
        let old_epoch = epoch_at.load(SeqCst);
        let ret_id = AtomicU32::from_ptr(&raw mut (*h).test_retired_id).load(Acquire);
        if ret_id != 0 && (*h).test_retired_epoch == old_epoch {
            replace_retired_test_origin_id(ret_id);
            let b = block_ptr_by_id(ret_id);
            if (*b).rip == 0 && (*b).state == area::BLOCK_UNREADY {
                AtomicU32::from_ptr(&raw mut (*h).test_retired_id).store(0, Release);
            }
        }
        let gw = AtomicU64::from_ptr(&raw mut (*h).gen_wrapped);
        if gw.swap(0, SeqCst) != 0 {
            for g in page_gens() {
                let _ = g.compare_exchange(area::store::GEN_ROLLED, 0, SeqCst, SeqCst);
            }
        }
        let partitioned = (*h).regions >= 2 && (*h).test_reserved == 0;
        let valid_in_r = crate::cache_s1::valid_region_chunks((*h).region_chunk_cap, store_byte_cap());
        (*h).code_fill = 0;
        (*h).tier0_code_fill = if partitioned {
            area::store::tier0_half_chunk_range(regions, valid_in_r, 0).0 * area::store::CHUNK_BYTES
        } else {
            0
        };
        (*h).record_fill = 0;
        (*h).tier0_rec_fill = (*h).tier0_rec_base;
        AtomicU64::from_ptr(&raw mut (*h).l2_live).store(0, SeqCst);
        AtomicU64::from_ptr(&raw mut (*h).tier0_l2_live[0]).store(0, SeqCst);
        AtomicU64::from_ptr(&raw mut (*h).tier0_l2_live[1]).store(0, SeqCst);
        AtomicU64::from_ptr(&raw mut (*h).tier0_active_half).store(0, SeqCst);
        AtomicU64::from_ptr(&raw mut (*h).tier0_half_epoch[0]).store(1, SeqCst);
        AtomicU64::from_ptr(&raw mut (*h).tier0_half_epoch[1]).store(0, SeqCst);
        AtomicU64::from_ptr(&raw mut (*h).direct_links).store(0, SeqCst);
        AtomicU64::from_ptr(&raw mut (*h).barrier_tier0).store(0, SeqCst);
        // D10: the VM-wide slot numbers go with the blocks that encode them.
        for slot in vm_slots() {
            slot.store(area::NO_CONTEXT, SeqCst);
        }
        if old_epoch == u64::MAX {
            shared_table().clear();
            let num_chunks = (regions * area::store::CHUNKS_PER_REGION) as usize;
            for idx in 0..num_chunks {
                AtomicU64::from_ptr(&raw mut (*store_chunk_table_ptr(idx)).epoch).store(0, SeqCst);
            }
            epoch_at.store(1, SeqCst);
        } else {
            if partitioned {
                let t0_start = area::store::tier0_region_base_chunk(regions) as usize;
                let t0_end = t0_start + area::store::CHUNKS_PER_REGION as usize;
                for idx in t0_start..t0_end {
                    AtomicU64::from_ptr(&raw mut (*store_chunk_table_ptr(idx)).epoch).store(0, SeqCst);
                }
            }
            let next_epoch = old_epoch + 1;
            if next_epoch.is_multiple_of(natemu_abi::shared::EPOCHS) {
                shared_table().clear();
            }
            epoch_at.store(next_epoch, SeqCst);
        }
        tier0_table_half(0).clear();
        tier0_table_half(1).clear();
        let t0_epoch_at = AtomicU64::from_ptr(&raw mut (*h).tier0_epoch);
        let old_t0 = t0_epoch_at.load(SeqCst);
        let next_t0 = if old_t0 == u64::MAX { 1 } else { old_t0 + 1 };
        t0_epoch_at.store(next_t0, SeqCst);
    }
    let c = control();
    c.store_seen_epoch = store_epoch();
    c.tier0_seen_epoch = store_tier0_epoch();
    match preclaim {
        1 => {
            let _ = claim_code_chunk();
            let _ = claim_record_chunk();
        }
        2 => {
            let _ = claim_sys_record_chunk();
        }
        _ => {}
    }
}
/// Leader-side shared Tier-0 (`R0` half + `TIER0_L2` half + Tier-0 record arena half) reclamation strictly inside `BARRIER_TIER0`.
pub(crate) fn reclaim_tier0_stopped() {
    let h = store_header();
    let byte_cap = store_byte_cap();
    unsafe {
        let regions = (*h).regions;
        let valid_in_r = crate::cache_s1::valid_region_chunks((*h).region_chunk_cap, byte_cap);
        let active_half = store_tier0_active_half();
        let next_half = if valid_in_r >= 2 { 1 - active_half } else { 0 };
        let ret_id = AtomicU32::from_ptr(&raw mut (*h).test_retired_id).load(Acquire);
        if ret_id != 0
            && area::store::is_tier0_record_in_half(ret_id, next_half, (*h).tier0_rec_base, (*h).total_record_limit)
        {
            replace_retired_test_origin_id(ret_id);
            let b = block_ptr_by_id(ret_id);
            if (*b).rip == 0 && (*b).state == area::BLOCK_UNREADY {
                AtomicU32::from_ptr(&raw mut (*h).test_retired_id).store(0, Release);
            }
        }
        let (code_start_chunk, code_end_chunk) =
            area::store::tier0_half_chunk_range(regions, valid_in_r, next_half);
        (*h).tier0_code_fill = code_start_chunk * area::store::CHUNK_BYTES;
        let (rec_start, _) =
            area::store::tier0_rec_half_range(next_half, (*h).tier0_rec_base, (*h).total_record_limit);
        (*h).tier0_rec_fill = rec_start;
        AtomicU64::from_ptr(&raw mut (*h).tier0_l2_live[next_half]).store(0, SeqCst);
        AtomicU64::from_ptr(&raw mut (*h).tier0_resets).fetch_add(1, SeqCst);
        let half_epoch_at = AtomicU64::from_ptr(&raw mut (*h).tier0_half_epoch[next_half]);
        let old_half = half_epoch_at.load(SeqCst);
        let (next_half_epoch, clear_table, clear_chunks) = if old_half == 0 || old_half == u64::MAX {
            (1u64, true, true)
        } else {
            let next = old_half + 1;
            (next, next.is_multiple_of(natemu_abi::shared::EPOCHS), false)
        };
        if clear_table {
            tier0_table_half(next_half).clear();
        }
        if clear_chunks {
            for idx in code_start_chunk as usize..code_end_chunk as usize {
                AtomicU64::from_ptr(&raw mut (*store_chunk_table_ptr(idx)).epoch).store(0, SeqCst);
            }
        }
        half_epoch_at.store(next_half_epoch, SeqCst);
        AtomicU64::from_ptr(&raw mut (*h).tier0_active_half).store(next_half as u64, SeqCst);
        let t0_epoch_at = AtomicU64::from_ptr(&raw mut (*h).tier0_epoch);
        let old_t0 = t0_epoch_at.load(SeqCst);
        let next_t0 = if old_t0 == u64::MAX { 1 } else { old_t0 + 1 };
        t0_epoch_at.store(next_t0, SeqCst);
        AtomicU64::from_ptr(&raw mut (*h).barrier_tier0).store(0, SeqCst);
    }
    reset_tier0_local();
}
/// Selectively resets only shared Tier-0 state on this vCPU after `BARRIER_TIER0`, preserving Tier-1 `DL1`,
/// `L1_ARENA`, `LIN_*`, `CTLB`, `GTLB`, and `vm_slots` (and survivor-half Tier-0 state on single-flip 2-half reclaims).
pub(crate) fn reset_tier0_local() {
    let (t0_base, t0_limit) = (store_tier0_rec_base(), store_total_record_limit());
    let partitioned = is_tier0_partitioned();
    let valid_in_r = crate::cache_s1::valid_region_chunks(unsafe { (*store_header()).region_chunk_cap }, store_byte_cap());
    let flips = store_tier0_epoch().wrapping_sub(control().tier0_seen_epoch);
    let partial = flips == 1 && partitioned && valid_in_r >= 2;
    let reclaimed_half = store_tier0_active_half();
    let purge_id = |id: u32| {
        if partial {
            area::store::is_tier0_record_in_half(id, reclaimed_half, t0_base, t0_limit)
        } else {
            area::store::is_tier0_record_id(id, t0_base, t0_limit)
        }
    };
    unsafe {
        let tail = lookup_area::<Block>(area::TAIL_RECORD);
        if (*tail).flags & TIER0 != 0 {
            let drop_tail = if partial {
                let origin_id = (control().tail_origin.saturating_sub(area::store::RECORDS_VA) >> 4) as u32;
                control().tail_origin < area::store::RECORDS_VA + t0_base || purge_id(origin_id)
            } else {
                true
            };
            if drop_tail {
                (*tail).flags = 0;
                control().tail_origin = 0;
            }
        }
    }
    let miss_va = exec_code_va() + area::DISPATCH_MISS as u64;
    let dirty_any = control().l1_dirty_any;
    for t in 0..area::L1_TABLES {
        if dirty_any & (1u64 << t) == 0 {
            continue;
        }
        for w in 0..area::L1_DIRTY_WORDS {
            let mut bits = control().l1_dirty[t][w];
            while bits != 0 {
                let b = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let base = ((w << 6) | b) << area::L1_DIRTY_SHIFT;
                for i in base..base + area::L1_DIRTY_GROUP {
                    if area::segment_slot(t, i) {
                        continue;
                    }
                    let owner = unsafe { l1_owner(t, i).read() };
                    let id = owner & area::L1_ID_MASK;
                    if purge_id(id) {
                        unsafe {
                            dl1(t, i).write([area::DL1_EMPTY, miss_va]);
                            l1_owner(t, i).write(owner & area::L1_META_FLAGS);
                        }
                    }
                }
            }
        }
    }
    let c = control();
    if purge_id(c.last_placed_id) {
        c.last_placed_id = 0;
    }
    if purge_id((c.guard_stop_test[2] >> 32) as u32) {
        c.guard_stop_test[2] &= 0xffff_ffff;
    }
    if c.guard_dead_stub != 0 {
        let regions = unsafe { (*store_header()).regions };
        let chunk_idx = area::store::chunk_index(c.guard_dead_stub);
        if area::store::is_tier0_code_chunk(chunk_idx, regions, unsafe { (*store_header()).test_reserved })
            && (!partial || area::store::tier0_code_chunk_half(chunk_idx, regions, valid_in_r) == reclaimed_half)
        {
            c.guard_dead_stub = 0;
        }
    }
    if c.check_block_at != 0 {
        let used = c.oracle_ids_used as usize;
        let ids = lookup_area::<u32>(area::ORACLE_IDS);
        let mut kept = 0usize;
        for i in 0..used {
            let id = unsafe { ids.add(i).read() };
            if !purge_id(id) {
                unsafe { ids.add(kept).write(id) };
                kept += 1;
            }
        }
        c.oracle_ids_used = kept as u32;
    }
    c.store_tier0_chunk = u64::MAX;
    c.store_tier0_used = 0;
    c.store_tier0_end = 0;
    c.store_tier0_rec_used = 0;
    c.store_tier0_rec_end = 0;
    if !partial || purge_id(c.tier0_skip_id) {
        c.tier0_skip_id = 0;
    }
    if c.forward_queue_live != 0 {
        for e in &mut c.forward_queue {
            if e[0] != 0 {
                let tid0 = e[0] as u32;
                let tid1 = (e[0] >> 32) as u32;
                if purge_id(tid0) || purge_id(tid1) {
                    e[0] = 0;
                    c.forward_queue_live -= 1;
                }
            }
        }
    }
    debug_assert_eq!(
        c.forward_queue_live,
        c.forward_queue.iter().filter(|e| e[0] != 0).count() as u64
    );
    if c.link_queue_live != 0 {
        for e in &mut c.link_queue {
            if e[0] != 0 {
                let src = e[0] as u32;
                let tgt = (e[0] >> 32) as u32;
                if purge_id(src) || purge_id(tgt) {
                    e[0] = 0;
                    c.link_queue_live -= 1;
                }
            }
        }
    }
    debug_assert_eq!(
        c.link_queue_live,
        c.link_queue.iter().filter(|e| e[0] != 0).count() as u64
    );
    if !partial && c.tier0_k != 0 && c.tier0_k != u32::MAX {
        unsafe { ptr::write_bytes(lookup_area::<u8>(area::TIER0_COUNTS), 0, area::TIER0_COUNTS_BYTES) };
    }
    c.tier0_seen_epoch = store_tier0_epoch();
}

/// This vCPU is about to write `gpa`'s page, which holds translations: clears every vCPU's code bit of the page at
/// once, bumps `store::PAGE_GENS`, posts the page to each other vCPU that had one, and drains this vCPU's own L1 entries of
/// it ([`invalidate`]). A write through the RAM alias is followed by [`rechecked`].
pub fn written(gpa: u64) {
    let masked = if let Some((m, shift)) = code_page(gpa) {
        peers(
            m.fetch_and(!(u64::from(CpuMask::MAX) << shift), SeqCst),
            shift,
        )
    } else {
        0
    };
    store_bump_gen(gpa);
    post(masked & !own(), gpa);
    invalidate(gpa);
}
/// This vCPU wrote `gpa`'s page through the RAM alias (a split store's part, a walker's A/D update), the store already
/// complete: R4's post-store order ([`crate::cache_s1::recheck_after_store`]): fence, bump `store::PAGE_GENS` when a peer
/// marked the page, THEN clear peers' marks, and post the page to every peer whose mark was removed.
pub fn rechecked(gpa: u64) {
    if let Some((m, shift)) = code_page(gpa) {
        let others = !own();
        let removed = crate::cache_s1::recheck_after_store(
            m,
            u64::from(others) << shift,
            || store_bump_gen(gpa),
            || {},
        );
        let m_peers = peers(removed, shift) & others;
        if m_peers != 0 {
            post(m_peers, gpa);
        }
    }
}
/// Posts `gpa`'s page to the vCPUs whose bits are set in `peers` and kicks them.
fn post(peers: CpuMask, gpa: u64) {
    let page = (gpa >> 12) as usize;
    for v in (0..MAX_VCPUS).filter(|v| peers & 1 << v != 0) {
        record_word(v, Some(page / 64)).fetch_or(1 << (page % 64), SeqCst);
        summary_word(v, page / 64 / 64).fetch_or(1 << (page / 64 % 64), SeqCst);
        record_word(v, None).fetch_or(PAGES, SeqCst);
        kick(v);
        control().unified.kill_kicks += 1;
    }
}
/// Rings vCPU `v`'s doorbell (SGI to its grouped Arm affinity): it stops at its next block boundary and
/// drains its record. The `dsb` makes this vCPU's record updates visible before the interrupt.
pub fn kick(v: usize) {
    let c = control();
    let sgi = natemu_abi::execution::vcpu_sgi(v);
    let (t0, t1): (u64, u64);
    unsafe {
        asm!("dsb ish", "isb", "mrs {t0}, cntvct_el0", "msr S3_0_C12_C11_5, {sgi}", "isb", "mrs {t1}, cntvct_el0",
             sgi = in(reg) sgi, t0 = out(reg) t0, t1 = out(reg) t1);
    }
    c.sgis += 1;
    c.sgi_ticks += t1 - t0;
}

fn drain_l1_for_page(page: usize) {
    // (U2: `admit` checks that no drain ran between its last look at its marks and its fill.)
    control().drain_serial += 1;
    let mut h = unsafe { head(page).read() };
    if h == 0 {
        #[cfg(feature = "link-check")]
        check_drained(page);
        return;
    }
    let arena = unsafe { core::slice::from_raw_parts(l1_arena_item(0), area::L1_ARENA_ITEMS) };
    let mut emptied = 0u64;
    // U2 (sequence E): data only. No block record is read: while this vCPU is away a reclamation may have reused the
    // items' record ids, and a peer's kill is of every block of the frame whatever they were.
    let mut ctlb_emptied = 0u64;
    let mut gtlb_emptied = 0u64;
    crate::cache_s1::l1_arena_drain_page(&mut h, arena, |t, slot, block_id| {
        if t == area::CTLB_ITEM as usize {
            // U3 (guard A): a code-TLB slot this frame was filled into, if it still holds the frame: after it every
            // stub of the frame's old generation misses, and a refill carries the new one.
            let cslot = ctlb_table().wrapping_add(block_id as usize & (area::CTLB_ENTRIES - 1));
            if area::ctlb_frame(unsafe { cslot.read() }) == Some(page as u64) {
                unsafe { cslot.write(0) };
                ctlb_emptied += 1;
            }
            return;
        }
        if t == area::GTLB_ITEM as usize {
            // (U6: the same for a slot of the global-page code TLB.)
            let gslot = gtlb_table().wrapping_add(block_id as usize & (area::GTLB_ENTRIES - 1));
            if area::gtlb_frame(unsafe { gslot.read() }) == Some(page as u64) {
                unsafe { gslot.write(0) };
                gtlb_emptied += 1;
            }
            return;
        }
        if l1_block(t, slot) == block_id {
            let tag = unsafe { dl1(t, slot).read()[0] };
            crate::study::clear_cr3_evict_id(block_id, tag, control().l1_contexts[t]);
            empty_l1(t, slot);
            emptied += 1;
        }
    });
    unsafe { head(page).write(h) };
    let c = control();
    c.unvalidated += emptied;
    c.unified.drains += 1;
    c.unified.drained_entries += emptied;
    c.unified.ctlb_drained += ctlb_emptied;
    c.unified.gtlb_drained += gtlb_emptied;
    if ctlb_emptied != 0 {
        c.ctlb_listed = crate::cache_s1::ctlb_after_clear(c.ctlb_listed);
    }
    c.unified.l1_emptied[area::unified::KILL] += emptied;
    #[cfg(feature = "link-check")]
    check_drained(page);
}
/// Drains this vCPU's L1 entries of `gpa`'s page through its frame index (`PAGE_L1_HEADS`, `L1_ARENA`); its own
/// `CODE_PAGES` bit stays (R4).
pub fn invalidate(gpa: u64) {
    let page = (gpa >> 12) as usize;
    if page < pages() {
        drain_l1_for_page(page);
    }
}
/// Stop-test 8th-round kill: bumps `store::PAGE_GENS` as a peer write does before draining `L1_ARENA`.
pub fn invalidate_stop_test(gpa: u64) {
    store_bump_gen(gpa);
    invalidate(gpa);
}
/// U2: this vCPU gives up its own L1 entries (and code-TLB entry) of block `id`, which stays as it is for every other
/// vCPU. A published block is never killed alone: peers run it and are linked into it, and no link is ever undone; it
/// dies with its page's generation or at the flush. (Before U2 this set `BLOCK_DEAD`, which took a block that was
/// right for its placer away from it.)
pub fn drop_own_entries(id: u32) {
    let b = block_by_id(id);
    crate::study::clear_cr3_evict_id(id, b.rip, b.context);
    if b.flags & GUARDED != 0 && area::guard_global(b.rip) {
        let slot = unsafe { gtlb_table().add(area::gtlb_slot(b.rip)) };
        if area::gtlb_names(unsafe { slot.read() }, b.rip, b.source_gpa[0]) {
            unsafe { slot.write(0) };
        }
    } else if b.flags & GUARDED != 0 {
        let slot = unsafe { ctlb_table().add(area::ctlb_slot(b.rip)) };
        if area::ctlb_names(unsafe { slot.read() }, b.rip, b.source_gpa[0]) {
            unsafe { slot.write(0) };
            let c = control();
            c.ctlb_listed = crate::cache_s1::ctlb_after_clear(c.ctlb_listed);
        }
    }
    // A translation runs at any RIP of its page offset, and the hashed index ([`area::l1_set_of`]) puts those in any
    // set: every slot of the tables holding its context is visited (a rare event: a retired unit's guess; a table
    // holds only its context's entries, `check_l1_lists`). A block at one RIP is in its own set only.
    let (w0, w1) = area::l1_slots_of(b.rip);
    let translation = b.flags & TRANSLATION != 0;
    for t in 0..area::L1_TABLES {
        if translation && control().l1_contexts[t] != b.context {
            continue;
        }
        let mut drop = |i: usize| {
            if l1_block(t, i) == id {
                let tag = unsafe { dl1(t, i).read()[0] };
                crate::study::clear_cr3_evict_id(id, tag, b.context);
                empty_l1(t, i);
            }
        };
        if translation {
            (0..area::L1_ENTRIES).for_each(&mut drop);
        } else {
            [w0, w1].into_iter().for_each(&mut drop);
        }
    }
}
/// The bit of linear 2 MiB region `r` in `l1_regions` / `l1_global_regions`.
fn region(r: u64) -> (usize, u64) {
    ((r % 1024 / 64) as usize, 1 << (r % 64))
}
/// S3: INVLPG or #PF on `address`: invalidates `page_record` and `CTLB`, then checks non-global (`L1_PAGES`, `l1_regions`)
/// and global (`L1_GLOBAL_PAGES`, `l1_global_regions`) private filters before walking the page's and its region's linear
/// chains (piece L), matching `dl1[0]` tag pages (and `L1_LARGE` 2 MiB regions); entries into guard stubs have no items.
pub fn invlpg(address: u64, fault: bool) {
    crate::execution::page_record::invalidated(address);
    ctlb_invalidate(address);
    sys_current_invlpg(address);
    crate::study::clear_cr3_evicts_at(address);
    let page = address >> 12;
    let r = address >> 21;
    let (w, bit) = region(r);
    let (check_local, check_global) = {
        let c = control();
        c.invlpg_serial = c.invlpg_serial.wrapping_add(1);
        let local_hit = c.l1_any != 0
            && (unsafe { *l1_word(area::L1_PAGES, page) } & l1_bit(page) != 0
                || c.l1_regions[w] & bit != 0);
        let global_hit = c.l1_global_any != 0
            && (unsafe { *l1_word(area::L1_GLOBAL_PAGES, page) } & l1_bit(page) != 0
                || c.l1_global_regions[w] & bit != 0);
        (local_hit, global_hit)
    };
    if !check_local && !check_global {
        return;
    }
    // U2 piece L: the entries of this page, and those filled through a large leaf over it, from their linear chains
    // (at most four: page and region, non-global and global). No table is scanned and no block record read.
    control().tl1_scans += 1;
    let arena = unsafe { core::slice::from_raw_parts_mut(l1_arena_item(0), area::L1_ARENA_ITEMS) };
    let mut walked = 0u64;
    let mut emptied = 0u64;
    for global in [false, true] {
        if !(if global { check_global } else { check_local }) {
            continue;
        }
        let epoch = lin_epoch(global);
        for key in [page, area::LIN_REGION | r] {
            let at = lin_head(global, key);
            let mut h = unsafe { at.read() };
            walked += crate::cache_s1::lin_walk(&mut h, epoch, arena, |t, i, id| {
                let o = unsafe { l1_owner(t, i).read() };
                // (U7: a global entry is known by `L1_GLOBAL` alone; a non-global body entry is listed.)
                if o & area::L1_ID_MASK != id
                    || (o & area::L1_GLOBAL != 0) != global
                    || (!global && o & area::L1_LISTED == 0)
                {
                    return false; // stale: the slot was emptied, or refilled (with items of its own)
                }
                let tag = unsafe { dl1(t, i).read() }[0];
                if !crate::cache_s1::lin_covers(tag, o & area::L1_LARGE != 0, key) {
                    return true;
                }
                #[cfg(feature = "pcid-study")]
                crate::study::clear_cr3_evict_id(id, tag, block_by_id(id).context);
                empty_l1(t, i);
                emptied += 1;
                false
            });
            unsafe { at.write(h) };
        }
    }
    let c = control();
    c.tl1_scanned += walked;
    c.unified.lin_walked += walked;
    if emptied != 0 {
        c.tl1_emptied += emptied;
        c.unvalidated += emptied;
        c.unified.l1_emptied[if fault { area::unified::FAULT } else { area::unified::INVLPG }] += emptied;
    }
    #[cfg(feature = "link-check")]
    check_invlpg(address);
}
/// `link-check` builds, after [`invlpg`]: a scan of every entry (what the linear chains replace) finds none
/// left that covers `address`'s page, or was filled through a large leaf over it.
#[cfg(feature = "link-check")]
fn check_invlpg(address: u64) {
    if is_away() {
        return; // (record ids may be another epoch's: `tlb`'s audit skips there too)
    }
    let (page, r) = (address >> 12, address >> 21);
    for t in 0..area::L1_TABLES {
        if control().l1_contexts[t] == area::NO_CONTEXT {
            continue;
        }
        // (U7: every slot, not the list: a global entry is not listed and is found by its linear chain alone.)
        for i in 0..area::L1_ENTRIES {
            if area::segment_slot(t, i) {
                continue;
            }
            let o = unsafe { l1_owner(t, i).read() };
            let id = o & area::L1_ID_MASK;
            if id == 0 {
                continue;
            }
            let b = block_by_id(id);
            let [tag, target] = unsafe { dl1(t, i).read() };
            if b.flags & GUARDED != 0 && target == block_guard_entry(code_of(b)) {
                continue;
            }
            let last = tag.wrapping_add(u64::from(b.guest_bytes).max(1) - 1);
            if tag >> 12 == page
                || last >> 12 == page
                || o & area::L1_LARGE != 0 && (tag >> 21 == r || last >> 21 == r)
            {
                crate::execution::halt_native([address, tag, u64::from(o)], natemu_abi::execution::stop::LINK_CHECK);
            }
        }
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum OracleAt {
    Step,
    Tail(u64),
    Store(u32),
    None,
}

fn record_oracle_id(id: u32) {
    let c = control();
    if c.check_block_at == 0 {
        return;
    }
    let idx = c.oracle_ids_used as usize;
    if idx >= area::ORACLE_MAX {
        crate::execution::halt_native(
            [idx as u64, u64::from(id), 0],
            natemu_abi::execution::stop::LINK_CHECK,
        );
    }
    unsafe { lookup_area::<u32>(area::ORACLE_IDS).add(idx).write(id) };
    c.oracle_ids_used = (idx + 1) as u32;
}

#[inline(never)]
fn block_at_oracle(pc: u64) -> OracleAt {
    let exec_base = exec_code_va();
    if let Some(offset) = pc
        .checked_sub(exec_base + SLOT as u64)
        .filter(|&o| o < SLOT_BYTES as u64)
    {
        let b = step_block();
        return if b.flags & STEP != 0 && offset < u64::from(b.code_size) {
            OracleAt::Step
        } else {
            OracleAt::None
        };
    }
    let Some(offset) = pc.checked_sub(exec_base).filter(|&o| o < control().store_row_end) else {
        return OracleAt::None;
    };
    if area::head_pc(pc)
        .checked_sub(area::TAIL_VA)
        .is_some_and(|o| o < area::TAIL_BYTES as u64)
    {
        return if in_tail(pc) {
            OracleAt::Tail(block_code_va(tail_block()))
        } else {
            OracleAt::None
        };
    }
    if area::store::in_region(offset) < area::REGION_HEAD {
        return OracleAt::None;
    }
    let in_code = |b: &Block| {
        b.code_size != 0 && u64::from(b.start()) <= offset && offset < u64::from(b.code) + u64::from(b.code_size)
    };
    let used = control().oracle_ids_used as usize;
    let ids = lookup_area::<u32>(area::ORACLE_IDS);
    for i in 0..used {
        let id = unsafe { ids.add(i).read() };
        let b = block_by_id(id);
        if state_acquire(b) & area::BLOCK_READY == 0 {
            continue;
        }
        if in_code(b) || in_hot(b, offset) {
            return OracleAt::Store(id);
        }
    }
    OracleAt::None
}

fn pc_hints_set(idx: usize) -> *mut [u32; area::PC_HINTS_WAYS] {
    lookup_area::<[u32; area::PC_HINTS_WAYS]>(area::PC_HINTS_TABLE).wrapping_add(idx)
}

fn seed_pc_hints_range(start: u64, end: u64, id: u32) {
    if start >= end {
        return;
    }
    for line in (start >> 6)..=((end - 1) >> 6) {
        let p = pc_hints_set(area::pc_hint_set(line << 6));
        unsafe {
            let mut w = p.read();
            if crate::cache_s1::pc_hint_seed(&mut w, id) {
                p.write(w);
            }
        }
    }
}

fn seed_pc_hints(b: &Block) {
    let id = id_of(b);
    seed_pc_hints_range(u64::from(b.start()), u64::from(b.code) + u64::from(b.code_size), id);
    if b.hot_size != 0 {
        seed_pc_hints_range(u64::from(b.hot) + 4, b.hot_body() + u64::from(b.hot_size) + 4, id);
    }
    control().pc_hints[0] = 1;
}

fn block_at_lookup(pc: u64, use_hints: bool) -> Option<&'static Block> {
    let exec_base = exec_code_va();
    if let Some(offset) = pc
        .checked_sub(exec_base + SLOT as u64)
        .filter(|&o| o < SLOT_BYTES as u64)
    {
        let b = step_block();
        return (b.flags & STEP != 0 && offset < u64::from(b.code_size)).then_some(b);
    }
    let offset = pc.checked_sub(exec_base).filter(|&o| o < control().store_row_end)?;
    if area::head_pc(pc)
        .checked_sub(area::TAIL_VA)
        .is_some_and(|o| o < area::TAIL_BYTES as u64)
    {
        return in_tail(pc).then(tail_block);
    }
    if area::store::in_region(offset) < area::REGION_HEAD {
        return None;
    }
    let in_code = |b: &Block| {
        b.code_size != 0 && u64::from(b.start()) <= offset && offset < u64::from(b.code) + u64::from(b.code_size)
    };
    let chunk_idx = area::store::chunk_index(offset);
    let (is_t0_chunk, want_epoch) = {
        let h = unsafe { &*store_header() };
        let is_t0 = area::store::is_tier0_code_chunk(chunk_idx, h.regions, h.test_reserved);
        let want = if is_t0 {
            let valid_in_r = crate::cache_s1::valid_region_chunks(h.region_chunk_cap, store_byte_cap());
            let half = area::store::tier0_code_chunk_half(chunk_idx, h.regions, valid_in_r);
            store_tier0_half_epoch(half)
        } else {
            store_epoch()
        };
        (is_t0, want)
    };
    if want_epoch == 0 {
        return None;
    }
    let hint_idx = area::pc_hint_set(offset);
    let rec_limit = store_record_limit();
    if use_hints && !is_t0_chunk {
        let ways = unsafe { pc_hints_set(hint_idx).read() };
        for id in ways {
            if id == 0 {
                break;
            }
            if (u64::from(id) << 4) < rec_limit {
                let b = block_by_id(id);
                if state_acquire(b) & area::BLOCK_READY != 0 && (in_code(b) || in_hot(b, offset)) {
                    return Some(b);
                }
            }
        }
    }
    let ct = store_chunk_table(chunk_idx);
    if unsafe { AtomicU64::from_ptr((&raw const (*ct).epoch).cast_mut()) }.load(Acquire) != want_epoch {
        return None;
    }
    let count = (unsafe { AtomicU32::from_ptr((&raw const (*ct).count).cast_mut()) }.load(Acquire) as usize)
        .min(area::store::CHUNK_MAX_RECORDS);
    let at_idx = |k: usize| block_by_id(ct.records[k]);
    let last = |lo_init: usize, x: u64, start: fn(&Block) -> u32| {
        let (mut lo, mut hi) = (lo_init, count);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if u64::from(start(at_idx(mid))) <= x {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo.checked_sub(1).filter(|&k| k >= lo_init)
    };
    let k_code = last(0, offset, Block::start);
    let k = k_code
        .filter(|&k| in_code(at_idx(k)))
        .or_else(|| {
            let lo = k_code.map_or(0, |k| k + 1);
            last(lo, offset.checked_sub(4)?, |b| b.hot).filter(|&k| in_hot(at_idx(k), offset))
        })?;
    let b = at_idx(k);
    if state_acquire(b) & area::BLOCK_READY == 0 {
        return None;
    }
    if use_hints && !is_t0_chunk {
        let p = pc_hints_set(hint_idx);
        unsafe {
            let mut ways = p.read();
            crate::cache_s1::pc_hint_insert(&mut ways, id_of(b));
            p.write(ways);
        }
        control().pc_hints[0] = 1;
    }
    Some(b)
}

/// The block whose code holds native address `pc` (the single-step block in the slot, the tail's record in the tail slot,
/// or a cache block, dead ones too; never the head's dispatcher or L1).
pub fn block_at(pc: u64) -> Option<&'static Block> {
    let found = block_at_lookup(pc, true);
    if control().check_block_at != 0 {
        let uncached = block_at_lookup(pc, false);
        let oracle = block_at_oracle(pc);
        let to_oracle = |opt: Option<&'static Block>| -> OracleAt {
            let Some(b) = opt else {
                return OracleAt::None;
            };
            if core::ptr::eq(b, step_block()) {
                OracleAt::Step
            } else if core::ptr::eq(b, tail_block()) {
                OracleAt::Tail(block_code_va(b))
            } else {
                OracleAt::Store(id_of(b))
            }
        };
        let c = control();
        c.block_at_oracle_checks += 1;
        if to_oracle(found) != oracle || to_oracle(uncached) != oracle {
            c.block_at_oracle_mismatches += 1;
            crate::execution::halt_native(
                [pc, u64::from(found.map_or(0, id_of)), c.block_at_oracle_mismatches],
                natemu_abi::execution::stop::BAD_STOP,
            );
        }
    }
    found
}

/// Marks `gpa`'s page as holding this vCPU's translations, before its bytes are copied for a block: from here on a
/// write to the page posts it to this vCPU. Returns the vCPUs that may hold a writable shadow of it, read after the
/// mark (a writable install sets its bit before it reads the marks, so it either sees this mark or is returned here).
pub fn mark(gpa: u64) -> CpuMask {
    if code_page(gpa).is_none() {
        return 0;
    }
    set_own(area::CODE_PAGES, (gpa >> 12) as usize);
    writable(gpa)
}
/// This vCPU's mark of `gpa`'s page is still set (no write cleared it since [`mark`]); pages outside guest RAM count as
/// marked (no code is fetched from them).
pub fn marked(gpa: u64) -> bool {
    code_page(gpa).is_none_or(|(m, shift)| peers(m.load(SeqCst), shift) & own() != 0)
}
/// The vCPUs that may hold a writable shadow of `gpa`'s page.
pub fn writable(gpa: u64) -> CpuMask {
    let page = (gpa >> 12) as usize;
    if page >= pages() {
        return 0;
    }
    let (m, shift) = mask(area::WRITABLE_PAGES, page);
    peers(m.load(SeqCst), shift)
}
/// vCPU `v`'s shadow-reset count (it moves each time `v` drops all its shadows, see [`shadows_reset`]).
pub fn resets_of(v: usize) -> u64 {
    resets(v).load(SeqCst)
}
/// Asks vCPU `v` to drop all its shadows ([`SHADOWS`], then a kick).
pub fn ask_shadows(v: usize) {
    record_word(v, None).fetch_or(SHADOWS, SeqCst);
    kick(v);
}
/// Asks vCPU `v` to service a pending Hyper-V remote TLB invalidation ([`area::HV_TLB`], then a kick).
pub fn ask_hv_tlb(v: usize) {
    record_word(v, None).fetch_or(area::HV_TLB, SeqCst);
    kick(v);
}
/// Some vCPU holds translations from `gpa`'s page: shadows of it stay read-only.
pub fn translated(gpa: u64) -> bool {
    code_page(gpa).is_some_and(|(m, shift)| peers(m.load(SeqCst), shift) != 0)
}
/// Records that this vCPU shadows `gpa`'s page writable.
pub fn shadowed_writable(gpa: u64) {
    let page = (gpa >> 12) as usize;
    if page < pages() {
        set_own(area::WRITABLE_PAGES, page);
    }
}
/// Same as [`shadowed_writable`], using `Release` ordering for batched fault-around followed by one `SeqCst` fence.
pub fn shadowed_writable_release(gpa: u64) {
    let page = (gpa >> 12) as usize;
    if page < pages() {
        set_own_ordered(area::WRITABLE_PAGES, page, Release);
    }
}
/// The reverse map of this vCPU's writable shadows (docs/writable-drop.md).
fn writers_table() -> &'static mut [[u64; 2]] {
    unsafe { core::slice::from_raw_parts_mut(lookup_area(area::WRITERS), natemu_abi::writers::ENTRIES) }
}
fn writer_epochs() -> natemu_abi::writers::Epochs {
    let c = control();
    let [full, _, lossy] = c.writer_epochs;
    let slot = crate::tables::current_slot();
    natemu_abi::writers::Epochs { full, cr3: c.writer_slots[slot], lossy, slot, others: c.writer_slots }
}
/// Records that this vCPU installed a writable shadow of `va` (in the space of `user`) onto `gpa`'s page; a full probe
/// window makes the map lossy until the next full reset.
pub fn writable_installed(user: bool, va: u64, gpa: u64) {
    use natemu_abi::writers::{count, insert};
    let e = writer_epochs();
    let c = control();
    c.writers[count::INSERTS] += 1;
    if !insert(writers_table(), &e, user, va & !4095, gpa >> 12) {
        c.writers[count::OVERFLOWS] += 1;
        c.writer_epochs[2] = e.full.wrapping_add(1);
    }
}
/// Every shadow of this vCPU went (a full reset): every entry of the map dies.
pub fn writers_reset() {
    control().writer_epochs[0] += 1;
}
/// PCID stage 2: the shadows of the slots `dropped` names (bit per slot) went: their entries die.
pub fn writers_dropped(dropped: u64) {
    let c = control();
    for slot in 0..c.writer_slots.len() {
        if dropped >> slot & 1 != 0 {
            c.writer_slots[slot] += 1;
        }
    }
}
/// Removes this vCPU's writable shadows of `gpa`'s page (both spaces, with their TLB entries) and then its writable bit
/// of the page; `false` (nothing done) when the map is lossy: the caller resets every shadow instead.
pub fn drop_writable(gpa: u64) -> Result<bool, natemu_abi::shadow::Error> {
    use natemu_abi::writers::{count, drop_page};
    let e = writer_epochs();
    if e.lossy() {
        control().writers[count::LOSSY_RESETS] += 1;
        return Ok(false);
    }
    let mut failed = None;
    let mut elsewhere = 0u64;
    let n = drop_page(
        writers_table(),
        &e,
        gpa >> 12,
        |va| {
            if let Err(err) = crate::tables::unmap(va) {
                failed = Some(err);
            }
        },
        |slot| elsewhere |= 1 << slot,
    );
    if let Some(err) = failed {
        return Err(err);
    }
    // PCID stage 2: a writable shadow in a slot not current: that slot's shadows go (none of it is walked or cached:
    // one-ASID slots), and its entries die.
    if elsewhere != 0 {
        let mut dropped = 0u64;
        for slot in 0..natemu_abi::shadow::SLOTS_MAX {
            if elsewhere >> slot & 1 != 0 && crate::tables::drop_slot(slot) {
                dropped |= 1 << slot;
            }
        }
        writers_dropped(elsewhere);
        crate::execution::page_record::drop_slots(dropped);
        crate::execution::root_cache::drop_slots(dropped);
        control().pcid_switch[area::pcid_switch::DROP_WRITER] += u64::from(dropped.count_ones());
    }
    {
        let c = control();
        c.writers[count::DROPS] += 1;
        c.writers[count::UNMAPPED] += n as u64;
    }
    // The unmaps' TLB invalidations completed (`dsb ish`) before the bit goes.
    let page = (gpa >> 12) as usize;
    if page < pages() {
        let (m, shift) = mask(area::WRITABLE_PAGES, page);
        m.fetch_and(!(u64::from(own()) << shift), SeqCst);
    }
    Ok(true)
}
/// This vCPU's shadows were all removed (and the TLB invalidated): clears its writable bits, then counts the reset
/// (a peer waiting for this vCPU to drop its writable shadows waits for the counter to change).
pub fn shadows_reset() {
    split_word(3 + vcpu()).store(0, SeqCst);
    clear_own(area::WRITABLE_PAGES);
    resets(vcpu()).fetch_add(1, SeqCst);
}

/// Split locks (no-stop change, November 6, 2026): a LOCKed access (or XCHG, or CMPXCHG8B/16B) crossing 16 bytes, which
/// no Arm atomic performs, is made by the resident with plain loads and stores while no other vCPU can access its pages
/// ([`split_begin`] .. [`split_end`]): one split lock for the VM; its owner names the pages, then makes every peer that may
/// hold a shadow drop all of them ([`SHADOWS`], a kick) and waits for each reset, so every peer access to the pages from
/// then on misses its shadows and waits in its resident ([`split_wait`], before installing a shadow or making an access of
/// its own) until the owner is done. `serve` is called while waiting (the caller drains its record: two vCPUs waiting for
/// each other both progress). The x86 locked access is atomic against every access of every vCPU and orders as a fence:
/// a peer's reset completes its earlier stores (the TLB invalidation's `dsb`), and the owner's stores complete before it
/// releases. While waiting, a vCPU serves only shadow-drop requests ([`take_shadows`]): enough for every wait to progress
/// (peers wait on one another only for shadow resets), and safe with a block of its own live.
fn split_word(k: usize) -> &'static AtomicU64 {
    unsafe { AtomicU64::from_ptr(global::<u64>(area::SPLIT).wrapping_add(k)) }
}
fn split_gen_word(stripe: usize) -> &'static AtomicU64 {
    unsafe { AtomicU64::from_ptr(global::<u64>(area::SPLIT_GEN).wrapping_add(stripe)) }
}
/// Per-page (256-stripe) split-lock seqlock generation (`GLOBAL_VA`, R5 safe). Odd while a split
/// lock on this stripe is active (`split_begin` .. `split_end`), even otherwise.
pub fn split_gen(gpa: u64) -> u64 {
    let stripe = ((gpa >> 12) as usize) & (area::SPLIT_GEN_LEN - 1);
    split_gen_word(stripe).load(SeqCst)
}
fn bump_split_gen(gpa: [u64; 2]) {
    let i0 = ((gpa[0] >> 12) as usize) & (area::SPLIT_GEN_LEN - 1);
    split_gen_word(i0).fetch_add(1, SeqCst);
    if gpa[1] != u64::MAX {
        let i1 = ((gpa[1] >> 12) as usize) & (area::SPLIT_GEN_LEN - 1);
        if i1 != i0 {
            split_gen_word(i1).fetch_add(1, SeqCst);
        }
    }
}
/// This vCPU may hold a shadow from now on (set before a shadow is installed, cleared by [`shadows_reset`]).
pub fn holding() {
    split_word(3 + vcpu()).store(1, SeqCst);
}
/// Mapped device memory (docs/restructure/mapped-device-memory-plan.md): the region table in the global area, which only
/// the host writes ([`area::MappedRegions`], a seqlock).
pub fn mapped_regions() -> &'static area::MappedRegions {
    // SAFETY: the table lies in the live global area at its fixed offset, aligned; its fields are atomics.
    unsafe { &*global::<area::MappedRegions>(area::MAPPED) }
}
pub fn split_begin(gpa: [u64; 2], vcpus: usize, mut serve: impl FnMut()) {
    while split_word(0)
        .compare_exchange(0, vcpu() as u64 + 1, SeqCst, SeqCst)
        .is_err()
    {
        serve();
        core::hint::spin_loop();
    }
    bump_split_gen(gpa);
    split_word(1).store((gpa[0] >> 12) + 1, SeqCst);
    split_word(2).store(
        if gpa[1] == u64::MAX { 0 } else { (gpa[1] >> 12) + 1 },
        SeqCst,
    );
    let mut counts = [0; area::MAX_VCPUS];
    let mut requested = 0u64;
    for p in (0..vcpus).filter(|&p| p != vcpu()) {
        counts[p] = resets_of(p);
        if split_word(3 + p).load(SeqCst) == 0 {
            continue;
        }
        requested |= 1 << p;
    }
    #[cfg(feature = "io-test-hooks")]
    if requested != 0 {
        crate::io_test::point(vcpu(), area::io_test::SPLIT_BEFORE_ASK);
    }
    for p in 0..vcpus {
        if requested & (1 << p) != 0 {
            ask_shadows(p);
        }
    }
    // Let peers reset concurrently; serialize only the locked memory access.
    while requested != 0 {
        let p = requested.trailing_zeros() as usize;
        while resets_of(p) == counts[p] && !host_away_of(p) {
            serve();
            core::hint::spin_loop();
        }
        requested &= requested - 1;
    }
}
/// Makes every other vCPU that may hold a shadow (its holding flag set) drop all of them ([`SHADOWS`], a kick) and waits
/// for each one's reset counter to move, calling `serve` meanwhile (two vCPUs shooting each other down both progress).
/// Each peer's counter is read before its flag (both SeqCst, after the caller's publication): a peer found with its flag
/// clear either holds nothing, or is between a reset (flag cleared, then the counter moved) and its next `holding()`,
/// after which it reads the published state anew. A vCPU that stopped for good reset first (`execution.rs`
/// `halt`): its flag is clear and it is never waited for. Halted peers are woken by the kick and counted by counter.
/// [`split_begin`]'s scan, kept as its own copy so the split lock's path is as before mapped device memory.
#[cold]
#[inline(never)]
fn shoot_peers(vcpus: usize, serve: &mut impl FnMut()) {
    let mut counts = [0; area::MAX_VCPUS];
    let mut requested = 0u64;
    for p in (0..vcpus).filter(|&p| p != vcpu()) {
        counts[p] = resets_of(p);
        if split_word(3 + p).load(SeqCst) == 0 {
            continue;
        }
        requested |= 1 << p;
        ask_shadows(p);
    }
    // Let peers reset concurrently.
    while requested != 0 {
        let p = requested.trailing_zeros() as usize;
        while resets_of(p) == counts[p] && !host_away_of(p) {
            serve();
            core::hint::spin_loop();
        }
        requested &= requested - 1;
    }
}
/// Mapped device memory (docs/restructure/mapped-device-memory-plan.md): the region table moved during this vCPU's port or
/// device exit ([`area::MappedRegions`]' `seq` changed across it). Makes every peer that may hold a shadow built from the old
/// table drop all of its shadows and waits for each ([`shoot_peers`]; `serve` while waiting); the caller then resets its
/// own. No split lock is taken: concurrent remaps (every vCPU whose exit spanned the publish runs one) and split locks
/// wait for each other only through served shadow requests. After it and the caller's reset, no vCPU holds a shadow built
/// from a table older than the one this vCPU saw after its exit.
///
/// Ordering (a Dekker pairing with the install protocol, `mmio::mapped`: holding flag store, `fence(SeqCst)`, table
/// read): the publication (the host's seqlock stores, made before this vCPU's exit returned, or seen through `seq`) is
/// followed here by `fence(SeqCst)`, then each peer's flag is loaded (SeqCst). Either this load sees a peer's flag, so the
/// peer is asked and its shadows go, or the peer's table read follows the publication and sees the new table.
#[cold]
#[inline(never)]
pub fn remap_shootdown(vcpus: usize, mut serve: impl FnMut()) {
    core::sync::atomic::fence(SeqCst);
    shoot_peers(vcpus, &mut serve);
    control().remaps += 1;
}
pub fn split_end() {
    unsafe { asm!("dsb ish") };
    let w1 = split_word(1).load(SeqCst);
    let w2 = split_word(2).load(SeqCst);
    let g0 = w1.checked_sub(1).map_or(u64::MAX, |p| p << 12);
    let g1 = w2.checked_sub(1).map_or(u64::MAX, |p| p << 12);
    if g0 != u64::MAX {
        bump_split_gen([g0, g1]);
    }
    split_word(1).store(0, SeqCst);
    split_word(2).store(0, SeqCst);
    split_word(0).store(0, SeqCst);
}
/// While waiting on a split lock: takes only peers' shadow requests (the bits of [`SHADOWS`], drop all shadows, and [`DROPS`],
/// drop pages' writable shadows from the drop slots; the caller serves them), leaving the rest of the record (code
/// invalidations, a flush) to the next resident entry, as a block of this vCPU may be live here (its abort handler resumes it).
pub fn take_shadows() -> u64 {
    use natemu_abi::execution::cache::DROPS;
    let word = record_word(vcpu(), None);
    if word.load(SeqCst) & (SHADOWS | DROPS) == 0 {
        return 0;
    }
    word.fetch_and(!(SHADOWS | DROPS), SeqCst) & (SHADOWS | DROPS)
}
/// Drains only [`area::HV_TLB`] from this vCPU's record word without clearing `FLUSH` or `PAGES`.
pub fn take_hv_tlb() -> bool {
    let word = record_word(vcpu(), None);
    if word.load(SeqCst) & area::HV_TLB == 0 {
        return false;
    }
    word.fetch_and(!area::HV_TLB, SeqCst) & area::HV_TLB != 0
}
/// Whether vCPU `v` is currently inside a host exit ([`area::HOST_AWAY`]).
pub fn is_host_away(v: usize) -> bool {
    host_away_of(v)
}
/// vCPU `v`'s drop slot `i` (`Record::drops`).
fn drop_word(v: usize, i: usize) -> &'static AtomicU64 {
    let r = global::<Record>(area::RECORDS).wrapping_add(v);
    unsafe { AtomicU64::from_ptr((&raw mut (*r).drops).cast::<u64>().wrapping_add(i)) }
}
/// Asks vCPU `v` to drop its writable shadows of `gpa`'s page ([`DROPS`], then a kick): the slot claimed and its value,
/// which `v` replaces by 0 once it holds none; `None` when every slot is taken (the caller asks for a full reset).
pub fn ask_drop(v: usize, gpa: u64) -> Option<(usize, u64)> {
    use natemu_abi::execution::cache::{DROPS, DROP_SLOTS};
    let value = (gpa >> 12) + 1;
    let i = (0..DROP_SLOTS).find(|&i| drop_word(v, i).compare_exchange(0, value, SeqCst, SeqCst).is_ok());
    let Some(i) = i else {
        control().writers[natemu_abi::writers::count::SLOTS_FULL] += 1;
        return None;
    };
    record_word(v, None).fetch_or(DROPS, SeqCst);
    kick(v);
    Some((i, value))
}
/// Whether vCPU `v`'s slot `i` still holds `value` (the request is not served yet).
pub fn drop_waiting(v: usize, (i, value): (usize, u64)) -> bool {
    drop_word(v, i).load(SeqCst) == value
}
/// This vCPU's drop slot `i`: the page asked for (`gpa`), if any.
pub fn drop_asked(i: usize) -> Option<(u64, u64)> {
    let value = drop_word(vcpu(), i).load(SeqCst);
    (value != 0).then(|| (value, (value - 1) << 12))
}
/// Slot `i`'s request (`value`) is served: this vCPU holds no writable shadow of its page.
pub fn drop_served(i: usize, value: u64) {
    let _ = drop_word(vcpu(), i).compare_exchange(value, 0, SeqCst, SeqCst);
    control().writers[natemu_abi::writers::count::SERVED] += 1;
}
/// Current owner of the VM split lock (0 when free).
pub fn split_owner() -> u64 {
    split_word(0).load(SeqCst)
}
/// Another vCPU holds the split lock over `gpa`'s page.
pub fn split_held(gpa: u64) -> bool {
    let page = (gpa >> 12) + 1;
    split_word(0).load(SeqCst) != vcpu() as u64 + 1
        && (split_word(1).load(SeqCst) == page || split_word(2).load(SeqCst) == page)
}

/// Perf chunk 22: [`drain`] would find something pending (its first load).
pub fn pending() -> bool {
    record_word(vcpu(), None).load(SeqCst) != 0
}
/// A full local flush awaits this vCPU. Native page classification checks this bit
/// before continuing an instruction from the old placement.
pub fn flush_pending() -> bool {
    record_word(vcpu(), None).load(SeqCst) & FLUSH != 0
}
/// Takes this vCPU's pending invalidations: swaps `pending` to 0, then each summary word and each stale word it names
/// (a word that loads 0 is skipped unwritten: a bit set after that load comes with a later `pending`, as its producer
/// sets the stale bit, then the summary bit, then `pending`), and invalidates each listed
/// page ([`invalidate`], whose `None` this returns) unless the whole cache goes anyway. Returns the pending bits;
/// the caller flushes on [`FLUSH`] and resets its shadows on [`SHADOWS`].
pub fn drain() -> u64 {
    let wrapped = if is_away() { 0 } else { gen_wrapped() };
    let word = record_word(vcpu(), None);
    if word.load(SeqCst) == 0 {
        return crate::cache_s1::drain_pending_with_rollover(0, wrapped);
    }
    let pending = word.swap(0, SeqCst);
    if pending & PAGES != 0 {
        for k in 0..pages().div_ceil(64 * 64) {
            let summary = summary_word(vcpu(), k);
            if summary.load(SeqCst) == 0 {
                continue;
            }
            let mut words = summary.swap(0, SeqCst);
            while words != 0 {
                let i = k * 64 + words.trailing_zeros() as usize;
                let stale = record_word(vcpu(), Some(i));
                let mut bits = if stale.load(SeqCst) == 0 {
                    0
                } else {
                    stale.swap(0, SeqCst)
                };
                while bits != 0 && pending & FLUSH == 0 {
                    invalidate(((i * 64 + bits.trailing_zeros() as usize) as u64) << 12);
                    bits &= bits - 1;
                }
                words &= words - 1;
            }
        }
    }
    crate::cache_s1::drain_pending_with_rollover(pending, wrapped)
}
