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
    FLUSH, GUARDED, GUARD_LEAD, INSTANCE, LEAF_DIRTY, LOCAL_INBOUND, MAX_VCPUS, PAGES, PIC,
    PIC_LEAD, PIC_TEST_AND, PIC_TEST_BODY, PIC_TEST_FORGE, PIC_TEST_FORGE_HALF,
    PIC_TEST_FORGE_NONCANONICAL, PIC_TEST_STR, PIC_TEST_SVC, RELOCATABLE, REUSE_CHECK, REUSE_OFF,
    SHADOWS, STEP, DROPS, DROP_SLOTS, STI_FIRST, SYSTEM, TAIL_FLAG, TRANSLATION, UNSHAREABLE,
    WALK_GLOBAL, WALK_LARGE, head_pc, is_dispatch_pc, store,
};
use core::sync::atomic::Ordering::{Acquire, Release};
use natemu_abi::execution::cache::{MAX_RELOCS, RELOCS_SHIFT};
use natemu_abi::execution::{
    LinkPoint, MAX_LINK_POINTS, STATE_VA, STOP_WORD, State, System,
    cache::{
        self as area, Control, CpuMask, LinkRecord, MASK_PAGES_PER_WORD, Record, SLOT, SLOT_BYTES,
        SLOT_WRITE_VA,
    },
};
use natemu_abi::interp::Insn;
use natemu_abi::pic::{self, count};

/// This vCPU's number (its state record's; checked below `MAX_VCPUS` at start).
fn vcpu() -> usize {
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
    let run_end = natemu_abi::execution::run_test_end(&word, u64::from(size));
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
/// Where a block of `size` bytes goes and where its hot copy ([`natemu_abi::execution::cache::SegFill::reserve`]); `None`: the
/// area is full.
fn reserve(size: u64, hot: u64) -> Option<(u64, u64)> {
    let c = control();
    let r = c.seg.reserve(&mut c.code_used, c.code_bytes, c.region_cap, size, hot);
    if r.is_none() {
        c.full[0] += 1;
    }
    r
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
    if let Some(e) = natemu_abi::execution::run_test_end(|o| word(code + o), u64::from(b.code_size)) {
        // (Only the word fexc emits there: any other stays, and the block is then no source of a copy, [`copy`].)
        if word(code + e + 36) == natemu_abi::execution::run_return_word(e) {
            rewrite(code + e + 36, branch(code + e + 36, body + u64::from(natemu_abi::execution::ENTRY_OFFSET) + 8));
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
    let e = natemu_abi::execution::run_test_end(|o| word(code + o), u64::from(b.code_size))?;
    let at = code + e + 36;
    let hot = (b.hot_size != 0).then(|| branch(at, b.hot_body() + u64::from(natemu_abi::execution::ENTRY_OFFSET) + 8));
    Some((e + 36, natemu_abi::execution::run_return_word(e), hot))
}
fn link_at(b: &Block, offset: u64) -> u64 {
    b.link_at(offset as u32)
}
/// The word a link from code-area offset `at` to `to` writes: `b`, or `nop` when `to` is the next word (a split block's
/// trampoline with its target's hot copy right after it).
fn link_word(at: u64, to: u64) -> u32 {
    if to == at + 4 { NOP } else { branch(at, to) }
}
const NOP: u32 = 0xd503_201f;
fn admitted_at(b: &Block, p: &LinkPoint) -> u32 {
    b.admitted_at(p)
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
pub fn exec_code_va() -> u64 {
    if store_regions() != 0 {
        area::store::CODE_VA
    } else {
        area::CODE_VA
    }
}
pub fn code_write_va() -> u64 {
    if store_regions() != 0 {
        area::store::CODE_WRITE_VA
    } else {
        area::CODE_WRITE_VA
    }
}
pub fn head_write_va() -> u64 {
    area::CODE_WRITE_VA
}
fn only_owner() -> Option<u32> {
    (store_regions() != 0).then_some(vcpu() as u32)
}
pub fn write_ptr_for_offset(o: u64) -> *mut u8 {
    if store_regions() == 0 {
        (area::CODE_WRITE_VA + o) as *mut u8
    } else if area::store::in_region(o) < area::REGION_HEAD {
        (head_write_va() + area::head_offset(o)) as *mut u8
    } else {
        (code_write_va() + o) as *mut u8
    }
}
pub fn readable_word(pc: u64) -> Option<u32> {
    let base = exec_code_va();
    let end = if store_regions() != 0 {
        control().store_row_end
    } else {
        area::row_end(control().code_bytes as usize)
    };
    let o = pc.checked_sub(base).filter(|&o| o < end)?;
    Some(word(o))
}
pub fn block_code_va(b: &Block) -> u64 {
    b.code_va_at(exec_code_va())
}
pub fn block_entry(b: &Block) -> u64 {
    b.entry_at(exec_code_va())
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
    if store_regions() != 0 {
        unsafe { AtomicU64::from_ptr(&raw mut (*store_header()).epoch) }.load(SeqCst)
    } else {
        control().shared_epoch
    }
}
pub fn gen_wrapped() -> u64 {
    if store_regions() != 0 {
        unsafe { AtomicU64::from_ptr(&raw mut (*store_header()).gen_wrapped) }.load(SeqCst)
    } else {
        control().gen_wrapped
    }
}
fn store_record_limit() -> u64 {
    if store_regions() != 0 {
        unsafe { AtomicU64::from_ptr(&raw mut (*store_header()).record_limit) }.load(Acquire)
    } else {
        control().meta_used
    }
}
fn store_chunk_table_ptr(idx: usize) -> *mut area::store::ChunkTable {
    let base = area::store::RECORDS_VA + store_layout().chunks_offset();
    (base as *mut area::store::ChunkTable).wrapping_add(idx)
}
fn store_chunk_table(idx: usize) -> &'static area::store::ChunkTable {
    unsafe { &*store_chunk_table_ptr(idx) }
}
fn records_base() -> u64 {
    if store_regions() != 0 {
        area::store::RECORDS_VA
    } else {
        area::META_VA
    }
}
pub(crate) fn record_id(offset: u64) -> u32 {
    debug_assert!(offset >= area::FIRST_RECORD_OFFSET && offset % area::RECORD_ALIGN == 0);
    (offset >> 4) as u32
}
pub fn id_of(b: &Block) -> u32 {
    let addr = b as *const Block as u64;
    let base = records_base();
    debug_assert!(
        addr >= base + area::FIRST_RECORD_OFFSET
            && if store_regions() != 0 {
                addr - base < store_record_limit()
            } else {
                addr < area::META_VA + area::META_BYTES as u64
            }
    );
    record_id(addr - base)
}
pub(crate) fn block_ptr_by_id(id: u32) -> *mut Block {
    let off = u64::from(id) << 4;
    if store_regions() != 0 {
        debug_assert!(id != 0 && off >= area::FIRST_RECORD_OFFSET && off < store_record_limit());
        (area::store::RECORDS_VA + off) as *mut Block
    } else {
        let meta_used = unsafe { core::ptr::addr_of!((*lookup_area::<Control>(area::CONTROL)).meta_used).read() };
        debug_assert!(id != 0 && off >= area::FIRST_RECORD_OFFSET && off < meta_used);
        (area::META_VA + off) as *mut Block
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
fn shared_table_slots() -> &'static [AtomicU64] {
    unsafe {
        core::slice::from_raw_parts(
            lookup_area::<AtomicU64>(area::SHARED_TABLE),
            area::SHARED_TABLE_ENTRIES,
        )
    }
}
fn shared_table() -> natemu_abi::shared::Table<'static> {
    if store_regions() != 0 {
        let h = unsafe { &*store_header() };
        let l2_slots = h.l2_slots as usize;
        let window = (h.l2_window as usize).min(l2_slots);
        let slots = unsafe {
            core::slice::from_raw_parts(
                (area::store::LOOKUP_VA + store_layout().l2_offset()) as *const AtomicU64,
                l2_slots,
            )
        };
        natemu_abi::shared::Table {
            slots,
            epoch: store_epoch(),
            window,
        }
    } else {
        natemu_abi::shared::Table {
            slots: shared_table_slots(),
            epoch: control().shared_epoch,
            window: area::SHARED_TABLE_ENTRIES,
        }
    }
}
fn page_gens() -> &'static [AtomicU32] {
    if store_regions() != 0 {
        let layout = store_layout();
        unsafe {
            core::slice::from_raw_parts(
                (area::store::LOOKUP_VA + layout.generations_offset()) as *const AtomicU32,
                layout.guest_pages as usize,
            )
        }
    } else {
        unsafe {
            core::slice::from_raw_parts(
                lookup_area::<AtomicU32>(area::PAGE_GENS),
                natemu_abi::execution::MAX_GUEST_PAGES,
            )
        }
    }
}
pub fn page_gen(gpa: u64) -> &'static AtomicU32 {
    let page = (gpa >> 12) as usize;
    let gens = page_gens();
    debug_assert!(page < gens.len());
    &gens[page]
}
pub fn gens_live(b: &Block) -> bool {
    crate::cache_s1::gens_live_in_mode(page_gens(), b, gen_wrapped(), store_regions() != 0)
}
fn store_bump_gen(gpa: u64) {
    let header = store_header();
    let gw = unsafe { AtomicU64::from_ptr(&raw mut (*header).gen_wrapped) };
    if crate::cache_s1::invalidate_store_gen(page_gens(), gpa, gw) {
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
fn active_record_limit() -> u64 {
    if store_regions() != 0 {
        store_record_limit()
    } else {
        control().meta_used
    }
}
fn index(n: usize) -> *mut u32 {
    lookup_area::<u32>(area::INDEX).wrapping_add(n)
}
fn block_ptr(n: usize) -> *mut Block {
    unsafe { (area::META_VA + u64::from(*index(n))) as *mut Block }
}
pub(crate) fn block(n: usize) -> &'static Block {
    unsafe { &*block_ptr(n) }
}
/// The flush test reuses the retired origin's record for an absolute block with no recovery sites.
/// Reads the pre-reset pointer captured in `Control::retired_test_origin` (zero-store S4a).
pub fn replace_retired_test_origin() {
    let c = control();
    debug_assert_eq!(c.blocks, 0);
    let ptr = c.retired_test_origin as *mut Block;
    debug_assert!(
        ptr as u64 >= area::META_VA + area::FIRST_RECORD_OFFSET
            && ptr as u64 + size_of::<Block>() as u64 <= area::META_VA + area::META_BYTES as u64
    );
    unsafe {
        ((*ptr).flags, (*ptr).rip, (*ptr).sites_count, (*ptr).state) =
            (0, 0, 0, area::BLOCK_UNREADY);
    }
    c.retired_test_origin = 0;
}
/// Store-mode S4a `STOP_TEST_FLUSH` handoff: clears retired origin record `id` inside the barrier stopped interval.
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
fn record(i: usize) -> *mut LinkRecord {
    (area::LINKS_VA as *mut LinkRecord).wrapping_add(i)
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
/// Sets this vCPU's bit of `page` in the mask at `mask`, noting its word in the summary.
fn set_own(mask_at: usize, page: usize) {
    let (m, shift) = mask(mask_at, page);
    m.fetch_or(u64::from(own()) << shift, SeqCst);
    unsafe {
        *summary(mask_at).add(page / MASK_PAGES_PER_WORD / 64) |=
            1 << (page / MASK_PAGES_PER_WORD % 64)
    };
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
/// Called with no generated code live and the state banked (links already undone, see [`unlink_all`]).
pub fn reset() {
    {
        let c = control();
        c.seg.reset(area::HEAD_BYTES as u64);
    }
    // (No tail outlives its origin's record.)
    unsafe { (*lookup_area::<Block>(area::TAIL_RECORD)).flags = 0 };
    let (old_blocks, had_store_work, now) = {
        let c = control();
        // (Code: the active allocator's cursor, the store's in store mode, so the peak spans its reclamations.)
        let code_used = if c.store_regions != 0 { c.store_code_used } else { c.code_used };
        for (p, used) in c.peak.iter_mut().zip([code_used, c.meta_used, c.blocks]) {
            *p = (*p).max(used);
        }
        let old_blocks = c.blocks;
        let had_store_work = c.store_code_chunk != u64::MAX
            || c.sys_rec_chunks_used != 0
            || c.l1_arena_used != 0;
        (
            c.code_used,
            c.meta_used,
            c.blocks,
            c.links,
            c.links_susp,
            c.links_cr3,
            c.links_tlb,
            c.links_local,
        ) = (area::HEAD_BYTES as u64, area::FIRST_RECORD_OFFSET, 0, 0, 0, 0, 0, 0);
        c.store_row_end = c.store_regions * area::REGION_BYTES;
        c.store_code_chunk = u64::MAX;
        c.store_code_used = 0;
        c.store_code_end = 0;
        c.store_seg = area::SegFill::default();
        c.store_rec_used = 0;
        c.store_rec_end = 0;
        c.store_sys_rec_used = 0;
        c.store_sys_rec_end = 0;
        c.sys_rec_chunks_used = 0;
        c.store_test_armed = 0;
        c.last_placed_id = 0;
        c.l1_arena_used = 0;
        c.oracle_ids_used = 0;
        c.pc_hints.fill(0);
        (c.epoch, c.global_epoch) = (c.epoch.max(1), c.global_epoch.max(1));
        (old_blocks, had_store_work, c.l1_table as usize)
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
    let now_ctx = {
        let c = control();
        c.l1_slots = [0; area::L1_TABLES];
        c.l1_contexts[now]
    };
    if now_ctx != area::NO_CONTEXT {
        bind_slot(now, now_ctx);
    }
    if store_regions() == 0 {
        let (mut shared_epoch, mut gen_wrapped) = {
            let c = control();
            (c.shared_epoch, c.gen_wrapped)
        };
        let table = shared_table();
        crate::cache_s1::advance_shared_epoch(&table, &mut shared_epoch, &mut gen_wrapped);
        let c = control();
        c.shared_epoch = shared_epoch;
        c.gen_wrapped = gen_wrapped;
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
    if old_blocks != 0 || had_store_work {
        unsafe {
            ptr::write_bytes(lookup_area::<u8>(area::HINTS), 0, area::HINT_ENTRIES * 4);
            if old_blocks != 0 {
                ptr::write_bytes(lookup_area::<u8>(area::INDEX), 0, old_blocks as usize * 4);
            }
            ptr::write_bytes(lookup_area::<u8>(area::REMAP_INDEX), 0, area::REMAP_INDEX_ENTRIES * 8);
        }
    }
    // The reverse map's heads: only pages this vCPU marked (its code summary) can hold one.
    clear_touched_page_l1_heads();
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
/// Empties every entry of L1 table `t` and its list.
fn clear_l1(t: usize) {
    for i in 0..area::L1_ENTRIES {
        empty_l1(t, i);
        unsafe { l1_owner(t, i).write(0) };
    }
    control().l1_listed[t] = 0;
}
/// Code-area offset of dispatcher slot `k` ([`area::DISPATCH`]; slot 0 is the dispatcher itself).
fn slot_at(k: usize) -> u64 {
    (area::DISPATCH + k * area::DISPATCH_SLOT_BYTES) as u64
}
/// Fills the code area's head once, before any block runs: the dispatcher's code (slot 0, whose `and` the bound slots
/// copy and which falls through to the miss) and every other slot unbound (`b` to the miss). False if the dispatcher is
/// not of that form.
pub fn fill_head(dispatcher: &[u8]) -> bool {
    {
        let c = control();
        c.store_row_end = c.store_regions * area::REGION_BYTES;
        c.store_code_chunk = u64::MAX;
    }
    unsafe {
        copy_record(
            (head_write_va() + area::DISPATCH as u64) as *mut u8,
            dispatcher.as_ptr(),
            dispatcher.len(),
        )
    };
    // The dispatcher's form: `and x1, x0, #L1_SET_MASK`, three `nop`s, the miss's `svc`.
    let form = word(slot_at(0)) == 0x9240_0001 | (area::L1_SET_BITS - 1) << 10
        && (1..4).all(|k| word(slot_at(0) + 4 * k) == 0xd503_201f)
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
    synchronize_head(area::DISPATCH as u64, area::DISPATCH_BYTES);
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
            // Data tables: `and x1, x0, #mask; add x2, x28, #table; add x2, x2, x1, lsl #5; ldr x1, [x2]; eor x1, x1,
            // x0; cbnz x1, way 1; ldr x1, [x2, #8]; br x1; way 1: ldr x1, [x2, #16]; eor x1, x1, x0; cbnz x1, miss; ldr x1,
            // [x2, #24]; br x1`.
            words[..13].copy_from_slice(&[
                word(slot_at(0)),
                {
                    let k = (t % area::L1_SPACE_TABLES) as u32;
                    reach(TABLE_PAGES * k, 512 - TABLE_PAGES * k)
                },
                0x8b01_1442,
                0xf940_0041,
                0xca00_0021,
                0xb500_0061,
                0xf940_0441,
                0xd61f_0020,
                0xf940_0841,
                0xca00_0021,
                miss(10),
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
/// Perf chunk 12: table `t` now holds `context`'s entries: its slot (bound before, else a free one; none free: 0, its
/// blocks exit to the miss) names `t`.
fn bind_slot(t: usize, context: u64) {
    let k = {
        let c = control();
        let k = (1..area::DISPATCH_SLOTS)
            .find(|&k| c.slot_contexts[k] == context)
            .or_else(|| (1..area::DISPATCH_SLOTS).find(|&k| c.slot_contexts[k] == area::NO_CONTEXT))
            .unwrap_or(0);
        if k != 0 {
            c.slot_contexts[k] = context;
        }
        k
    };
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
/// its own region, [`area::head_at`]): the slot of the current table's context when that is `context` ([`select_l1`] ran
/// for it), else the miss.
pub fn dispatcher_for(context: u64) -> u64 {
    let c = control();
    let t = c.l1_table as usize;
    match c.l1_slots[t] as usize {
        k if k != 0 && c.l1_contexts[t] == context && c.slot_contexts[k] == context => slot_at(k),
        _ => area::DISPATCH_MISS as u64,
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
            return;
        }
        c.l1_switches += 1;
        c.l1_used[now] = c.l1_switches;
        if let Some(t) = (0..area::L1_TABLES).find(|&t| c.l1_contexts[t] == context) {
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
/// The guest-physical pages of `source_gpa` that hold `L1_ARENA` items for an L1 entry (store mode): each distinct one
/// below the VM's page count.
fn arena_pages(source_gpa: [u64; 2], pages_cap: usize) -> [Option<usize>; 2] {
    let page = |g: u64| (g != u64::MAX && ((g >> 12) as usize) < pages_cap).then_some((g >> 12) as usize);
    let (a, b) = (page(source_gpa[0]), page(source_gpa[1]));
    [a, b.filter(|&q| a != Some(q))]
}
/// Rebuilds `L1_ARENA` from the live L1 entries of every table, so that items of entries since overwritten (most of a
/// full arena) are dropped without emptying the tables. False, with nothing changed, when the live entries' items and
/// `need` more would not fit: the caller clears the tables instead.
fn compact_l1_arena(need: u64) -> bool {
    let pages_cap = pages();
    let live = |t: usize, i: usize| (!area::segment_slot(t, i)).then(|| l1_block(t, i)).filter(|&id| id != 0);
    let mut total = need;
    for t in 0..area::L1_TABLES {
        for i in 0..area::L1_ENTRIES {
            if let Some(id) = live(t, i) {
                total += arena_pages(block_by_id(id).source_gpa, pages_cap).iter().flatten().count() as u64;
            }
        }
    }
    if total > area::L1_ARENA_ITEMS as u64 {
        return false;
    }
    clear_touched_page_l1_heads();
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
        }
    }
    control().l1_arena_used = used;
    true
}
/// Enters block `id` for `rip` in the dispatcher's L1 table if the block's context is the table's ([`select_l1`] ran for
/// it before the lookup that found it), recording `L1_GLOBAL`/`L1_LARGE` and updating `L1_PAGES`/`L1_GLOBAL_PAGES`.
pub fn fill_l1(rip: u64, id: u32, walked: u32) {
    assert!(id != 0 && id != area::L1_ID_MASK);
    let (owner, context, flags, guest_bytes, source_gpa, entry, guard_va) = {
        let b = block_by_id(id);
        assert!(b.flags & area::BLOCK_UNUSED_FLAGS == 0);
        if store_regions() != 0 && b.owner != vcpu() as u32 {
            control().foreign_entries += 1;
            crate::execution::halt_native(
                [u64::from(id), u64::from(b.owner), vcpu() as u64],
                natemu_abi::execution::stop::BAD_STOP,
            );
        }
        ctlb_fill(b, walked);
        let code_blk = code_of(b);
        (
            b.owner,
            b.context,
            b.flags,
            b.guest_bytes,
            b.source_gpa,
            block_full_entry(code_blk),
            block_guard_entry(code_blk),
        )
    };
    let _ = owner;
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
    if !(f.there && old_id == id) {
        let pages_cap = pages();
        let p0 = source_gpa[0];
        let p1 = source_gpa[1];
        let mut need = 0u64;
        // (Store mode only: zero-store mode chains blocks per page at filing instead, [`file_unready`], and a kill
        // clears the block's own L1 slots, `cut_one`.)
        let store = store_regions() != 0;
        let has0 = store && p0 != u64::MAX && ((p0 >> 12) as usize) < pages_cap;
        let has1 = store
            && p1 != u64::MAX
            && ((p1 >> 12) as usize) < pages_cap
            && (!has0 || (p1 >> 12) != (p0 >> 12));
        if has0 {
            need += 1;
        }
        if has1 {
            need += 1;
        }
        if need > 0 {
            // A full arena holds mostly items of entries since overwritten: rebuild it from the live entries first
            // (S4a perf plan, L1 arena), and clear the tables only when even those do not fit.
            if control().l1_arena_used + need > area::L1_ARENA_ITEMS as u64
                && !compact_l1_arena(need)
            {
                for tbl in 0..area::L1_TABLES {
                    clear_l1(tbl);
                }
                l1_filter_clear_all();
                crate::study::clear_all_evicts();
                clear_touched_page_l1_heads();
                let c = control();
                c.l1_arena_used = 0;
                c.l1_arena_resets += 1;
                (o0, o1, f) = pick_slot(t);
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
    if f.victim && (unsafe { dl1(t, i).read()[0] } >> 15 & 1 != 0) != (rip >> 15 & 1 != 0) {
        control().l1_counts[area::L1_NEW_CONFLICT] += 1;
    }
    let flip = if f.victim { area::L1_NEXT } else { 0 };
    let old_listed = [o0, o1][f.way] & area::L1_LISTED;
    let listed = if !guarded_incoming {
        if old_listed == 0 {
            let c = control();
            unsafe { l1_list(t, c.l1_listed[t] as usize).write(i as u32) };
            c.l1_listed[t] += 1;
        }
        l1_filter_mark(global_bit != 0, large_bit != 0, rip, guest_bytes);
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
/// `(rip, context)`, checking `SYS_L2` (O(1) in `perf`), then backwards `INDEX` scan on `pic-count`.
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
        if store_regions() != 0 {
            let me = vcpu() as u32;
            let matches = |b: &Block| {
                state_acquire(b) & (BLOCK_READY | BLOCK_DEAD) == BLOCK_READY
                    && b.owner == me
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
            let epoch = store_epoch();
            let num_chunks = (store_regions() * area::store::CHUNKS_PER_REGION) as usize;
            for idx in (0..num_chunks).rev() {
                let ct = store_chunk_table(idx);
                if unsafe { AtomicU64::from_ptr((&raw const (*ct).epoch).cast_mut()) }.load(Acquire) != epoch
                    || ct.owner != me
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
        } else {
            for n in (0..control().blocks as usize).rev() {
                let b = block(n);
                let st = state_acquire(b);
                if st & (BLOCK_READY | BLOCK_DEAD) == BLOCK_READY
                    && b.rip == rip
                    && b.context == context
                    && b.flags & (DEAD | TRANSLATION | area::INTERPRETED) == 0
                    && gens_live(b)
                {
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
    let owner = only_owner();
    let matches = |id: u32| {
        let b = block_by_id(id);
        state_acquire(b) & (BLOCK_READY | BLOCK_DEAD) == BLOCK_READY
            && owner.is_none_or(|me| b.owner == me)
            && b.flags & (DEAD | TRANSLATION | area::INTERPRETED) == 0
            && b.rip == rip
            && b.context == context
    };
    if shared_table()
        .find(crate::cache_s1::store_key(gpa0, rip, context, owner), |id| {
            if matches(id) {
                natemu_abi::shared::Probe::Match
            } else {
                natemu_abi::shared::Probe::Other
            }
        })
        .is_some()
    {
        return true;
    }
    let (set_idx, tag32) = remap_set_and_tag(rip, context);
    let base = set_idx * area::REMAP_INDEX_WAYS;
    let rec_limit = active_record_limit();
    let ways = unsafe { core::slice::from_raw_parts(remap_index(base), area::REMAP_INDEX_WAYS) };
    crate::cache_s1::has_lookup_candidate_remap_in(ways, tag32, rec_limit, matches)
}

pub use crate::cache_s1::{BlockSnapshot, LookupBail, Mapped};

/// Verifies `snap.page_generations` against `PAGE_GENS` using active `gen_wrapped`.
pub fn gens_live_snap(snap: &BlockSnapshot) -> bool {
    crate::cache_s1::pages_live_in_mode(
        page_gens(),
        [snap.paddr, snap.paddr2],
        snap.page_generations,
        gen_wrapped(),
        store_regions() != 0,
    )
}

/// Borrow-safe unified `shared::Table` lookup for `(rip, context, gpa0)`: delegates candidate filtering,
/// `&BlockSnapshot` extraction, `mapped(&snap)` callback, and post-walk re-acquisition to `cache_s1::find_executable_owned`.
pub fn lookup(
    rip: u64,
    context: u64,
    gpa0: u64,
    count_remap: bool,
    mapped: &mut impl FnMut(&BlockSnapshot) -> Mapped,
) -> Result<Option<(&'static Block, u32)>, LookupBail> {
    let mut peer_skipped = 0u64;
    let (found, remapped) = crate::cache_s1::find_executable_owned(
        &shared_table(),
        block_by_id,
        rip,
        gpa0,
        context,
        page_gens(),
        &gen_wrapped,
        only_owner(),
        &mut peer_skipped,
        mapped,
    )?;
    if peer_skipped != 0 {
        control().peer_blocks_skipped += peer_skipped;
    }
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
    remap_record(b, id);
    Ok(Some((b, matched_walked)))
}

/// Read-only `shared::Table` probe for `sys_fast` / `bell::Here::target` (zero `Control`/`REMAP_INDEX` mutation).
pub fn lookup_peek(
    rip: u64,
    context: u64,
    gpa0: u64,
    system_only: bool,
    mut page1: impl FnMut(u64) -> Option<(u64, u32)>,
) -> Option<(&'static Block, Option<u32>)> {
    let page0 = gpa0 & !0xfff;
    let gens = page_gens();
    let gw = gen_wrapped();
    let owner = only_owner();
    let mut matched_f1 = None;
    let found = shared_table().find(crate::cache_s1::store_key(gpa0, rip, context, owner), |cand_id| {
        let src_gpa1 = {
            let b = block_by_id(cand_id);
            let st = state_acquire(b);
            if st & BLOCK_DEAD != 0 {
                return natemu_abi::shared::Probe::Dead;
            }
            if st & BLOCK_READY == 0 {
                return natemu_abi::shared::Probe::Other;
            }
            if owner.is_some_and(|me| b.owner != me) {
                return natemu_abi::shared::Probe::Other;
            }
            assert!(b.flags & area::BLOCK_UNUSED_FLAGS == 0);
            if b.flags & (DEAD | TRANSLATION | STEP | TAIL_FLAG | area::INTERPRETED) != 0
                || (system_only && b.flags & SYSTEM == 0)
                || b.rip != rip
                || b.context != context
                || b.source_gpa[0] != page0
            {
                return natemu_abi::shared::Probe::Other;
            }
            if !crate::cache_s1::gens_live_in_mode(gens, b, gw, owner.is_some()) {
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
        if st_after & BLOCK_DEAD != 0 || !crate::cache_s1::gens_live_in_mode(gens, b, gw, owner.is_some()) {
            return natemu_abi::shared::Probe::Dead;
        }
        if st_after & BLOCK_READY == 0
            || owner.is_some_and(|me| b.owner != me)
            || b.flags & DEAD != 0
        {
            return natemu_abi::shared::Probe::Other;
        }
        matched_f1 = f1;
        natemu_abi::shared::Probe::Match
    });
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
                if state_acquire(b) & (BLOCK_READY | BLOCK_DEAD) == BLOCK_READY
                    && b.flags & DEAD == 0
                    && gens_live(b)
                    && b.context == context
                {
                    if b.flags & GUARDED != 0 && target == block_guard_entry(code_of(b)) {
                        let ctlb_ok = unsafe { ctlb_table().add(area::ctlb_slot(rip)).read() }
                            == area::ctlb_entry(rip, b.source_gpa[0]);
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
    lookup_peek(rip, context, gpa0, false, answer).map(|(b, _)| b.source_gpa[0])
}

/// S3: TLB flush of this vCPU (`global`: global entries too). `tlb(false)` clears non-global `L1_PAGES`/`l1_regions`,
/// clears `CTLB`, retains guarded `DL1` stubs (removing `L1_LISTED`) and `L1_GLOBAL` entries, and drops all other L1 entries;
/// `tlb(true)` clears all L1 tables (preserving `segment_slot` tags and `slot_contexts`), both `L1_PAGES` and `L1_GLOBAL_PAGES`,
/// `CTLB`, and `study` CR3 eviction history. Under D3 only `LOCAL` and `CHECKED` links exist, so no link records are touched.
pub fn tlb(global: bool) -> Option<u64> {
    // `link-check` audits follow this vCPU's record IDs into the store. While away (an `io_checkpoint` of a parked or
    // waiting vCPU, before its barrier catch-up) a reclamation may have reused them for other blocks: the private state
    // is cleared without them, and the next TLB flush after the catch-up audits again.
    #[cfg(feature = "link-check")]
    let audit = !is_away();
    #[cfg(feature = "link-check")]
    if audit {
        check_l1_lists();
        check_out_slots();
    }
    let old_epoch = {
        let (mut epoch, mut global_epoch, mut global_flushes) = {
            let c = control();
            (c.epoch, c.global_epoch, c.global_flushes)
        };
        let old = epoch;
        crate::cache_s1::tlb_flush_state(global, &mut epoch, &mut global_epoch, &mut global_flushes);
        let c = control();
        (c.epoch, c.global_epoch, c.global_flushes) = (epoch, global_epoch, global_flushes);
        old
    };
    ctlb_clear();
    if global {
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
        crate::study::clear_all_evicts();
    } else {
        control().cr3_loads += 1;
        l1_filter_clear_local();
        for t in 0..area::L1_TABLES {
            let (ctx, listed) = {
                let c = control();
                (c.l1_contexts[t], c.l1_listed[t] as usize)
            };
            if ctx == area::NO_CONTEXT || listed == 0 {
                continue;
            }
            let mut kept = 0usize;
            for k in 0..listed {
                let i = unsafe { l1_list(t, k).read() } as usize;
                let o = unsafe { l1_owner(t, i).read() };
                let id = o & area::L1_ID_MASK;
                if id == 0 {
                    unsafe { l1_owner(t, i).write(o & area::L1_NEXT) };
                    continue;
                }
                let b = block_by_id(id);
                let dl1_entry = unsafe { dl1(t, i).read() };
                if b.flags & GUARDED != 0 && dl1_entry[1] == block_guard_entry(code_of(b)) {
                    // Retain guarded DL1 stub across CR3; remove from L1_LISTS[t] and clear L1_LISTED.
                    unsafe { l1_owner(t, i).write(o & !area::L1_LISTED) };
                    continue;
                }
                if o & area::L1_GLOBAL != 0 {
                    unsafe { l1_list(t, kept).write(i as u32) };
                    kept += 1;
                } else {
                    crate::study::note_cr3_evict(
                        id,
                        dl1_entry[0],
                        ctx,
                        old_epoch,
                        b.guest_bytes,
                        o & area::L1_LARGE != 0,
                    );
                    empty_l1(t, i);
                    control().unvalidated += 1;
                    unsafe { l1_owner(t, i).write(l1_owner(t, i).read() & area::L1_NEXT) };
                }
            }
            control().l1_listed[t] = kept as u64;
        }
    }
    #[cfg(feature = "link-check")]
    if audit {
        check_l1_lists();
        check_out_slots();
        check_no_dead_links();
    }
    Some(0)
}
/// `link-check` builds, at the start and the end of every TLB flush: every outbound slot of every block names a live record of its
/// source and point, and every live record is named by its source's slot for its point. Halts `stop::LINK_CHECK` otherwise.
#[cfg(feature = "link-check")]
#[track_caller]
fn check_out_slots() {
    let line = u64::from(core::panic::Location::caller().line());
    let c = control();
    for n in 0..c.blocks as usize {
        let id = record_id(u64::from(unsafe { *index(n) }));
        for k in 0..MAX_LINK_POINTS {
            let slot = u64::from(block(n).out[k]);
            let named = slot
                .checked_sub(1)
                .filter(|&i| i < c.links)
                .map(|i| unsafe { record(i as usize).read() });
            if slot != 0 && !named.is_some_and(|r| r.source == id && r.point() == k) {
                crate::execution::halt_native([line, n as u64, slot], natemu_abi::execution::stop::LINK_CHECK)
            }
        }
    }
    for i in 0..c.links {
        let r = unsafe { record(i as usize).read() };
        if unsafe { *out_slot(&r) } != i as u32 + 1 {
            crate::execution::halt_native([line, i, u64::from(r.source)], natemu_abi::execution::stop::LINK_CHECK)
        }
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
    for t in 0..area::L1_TABLES {
        let listed = c.l1_listed[t] as usize;
        let mut bad = (listed > area::L1_ENTRIES).then_some(0);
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
                    if o & area::L1_LISTED == 0 {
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

/// Outcome of [`place`], [`copy`], [`copy_pooled`], or [`place_system`] under the R7 readiness & publish sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaceOutcome {
    Ready(&'static Block),
    Stale,
    Flushed,
    Full,
    TooBig,
}

/// Outcome of [`share`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShareOutcome {
    Ready(u32),
    Ineligible,
    Stale,
    Flushed,
    Full,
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
fn claim_code_chunk() -> Option<(usize, u64, u64)> {
    let h = store_header();
    let epoch = store_epoch();
    let byte_cap = if control().region_cap >= area::MIN_REGION_CAP {
        control().region_cap.min(area::store::REGION_CODE)
    } else {
        area::store::REGION_CODE
    };
    unsafe {
        let code_fill = AtomicU64::from_ptr(&raw mut (*h).code_fill);
        let code_limit = (*h).code_limit;
        let region_chunk_cap = (*h).region_chunk_cap;
        let regions = (*h).regions;
        let test_reserved = (*h).test_reserved;
        loop {
            let cur = code_fill.load(SeqCst);
            if cur >= code_limit {
                return None;
            }
            let r = cur / area::store::REGION_CODE;
            let cur_in_r = cur % area::store::REGION_CODE;
            let in_r_chunk = cur_in_r / area::store::CHUNK_BYTES;
            if in_r_chunk >= region_chunk_cap || cur_in_r >= byte_cap {
                let next_region = (r + 1) * area::store::REGION_CODE;
                let _ = code_fill.compare_exchange(cur, next_region, SeqCst, SeqCst);
                continue;
            }
            let end = cur + area::store::CHUNK_BYTES;
            if end > code_limit {
                return None;
            }
            if code_fill.compare_exchange(cur, end, SeqCst, SeqCst).is_ok() {
                let idx = (cur / area::store::CHUNK_BYTES) as usize;
                let row_start = area::store::row_offset(cur);
                let region_limit = area::store::code_start(r) + byte_cap;
                let row_end = (row_start + area::store::CHUNK_BYTES).min(region_limit);
                let ct = store_chunk_table_ptr(idx);
                AtomicU32::from_ptr(&raw mut (*ct).count).store(0, Release);
                (*ct).owner = vcpu() as u32;
                AtomicU64::from_ptr(&raw mut (*ct).epoch).store(epoch, Release);
                let last_chunk = ((regions - 1) * area::store::CHUNKS_PER_REGION) as usize;
                let start = if idx == last_chunk && test_reserved != 0 {
                    row_start + 64
                } else {
                    row_start
                };
                let c = control();
                c.store_code_chunk = idx as u64;
                c.store_code_used = start;
                c.store_code_end = row_end;
                c.store_seg.reset(start);
                return Some((idx, start, row_end));
            }
        }
    }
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
    if store_regions() == 0 {
        let (start, hot) = reserve(total, want)?;
        return Some(StoreCodeClaim {
            start,
            code: start + u64::from(lead),
            code_end: start + total,
            hot,
            next_seg: control().seg,
            chunk_idx: usize::MAX,
        });
    }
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
            return None;
        }
    };
    let c = control();
    let mut seg = c.store_seg;
    let mut used = c.store_code_used;
    let Some((start, hot)) = seg.reserve(&mut used, end, 0, total, want)
    else {
        c.full[0] += 1;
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
/// D12's interim literal-exit form for a block placed into the store: a checked branch into its context's dispatcher
/// slot (its L1 lookup misses a block at an armed execution breakpoint, which `find` never puts in L1; a stop there banks
/// x0), or the unpatched `svc #LINK` where the resident must see the exit: a REP string's self-exit to a RIP after the
/// block's start (its first pass may end the string, whose boundary is then the next instruction,
/// `execution::rep_exited`), a context with no slot, and an STI-first block's slow self-exit (it serves the held event).
/// A same-RIP exit goes through the slot like any other (a `jmp self` must meet a breakpoint again), except a REP
/// string's self-exit at the block's start: a direct branch to the block's body, so a long string's passes stay in
/// generated code (passes are no instruction boundary: no breakpoint or event check is owed between them, and the stop
/// machinery banks such a pass from its exit words). Its last pass re-enters the body with RCX 0, which completes the
/// REP at once, as private links to the same body always did.
fn d12_exit_word(
    code: u64,
    entry_off: u64,
    context: u64,
    flags: u32,
    rip: u64,
    rep_exits: u32,
    links: &[LinkPoint; MAX_LINK_POINTS],
    p: &LinkPoint,
    svc_off: u64,
) -> u32 {
    let is_rep = links
        .iter()
        .enumerate()
        .any(|(k, q)| (rep_exits >> k) & 1 != 0 && q.offset != 0 && q.offset == p.offset);
    let disp = dispatcher_for(context);
    if flags & STI_FIRST != 0 && p.target == rip {
        pic::SVC_LINK
    } else if is_rep && p.target == rip {
        branch(code + svc_off, entry_off)
    } else if is_rep || disp == area::DISPATCH_MISS as u64 {
        pic::SVC_LINK
    } else {
        let at = code + svc_off;
        branch(at, area::store::head_at(at, disp))
    }
}
fn place_d12_exits(
    code: u64,
    entry_off: u64,
    context: u64,
    flags: u32,
    rip: u64,
    rep_exits: u32,
    links: &[LinkPoint; MAX_LINK_POINTS],
) {
    if store_regions() == 0 {
        return;
    }
    let write_base = code_write_va();
    for p in links.iter().filter(|p| p.offset != 0) {
        let svc_off = pic::svc_slot(
            |o| unsafe { ((write_base + code + o) as *const u32).read_volatile() },
            p,
        );
        let w = d12_exit_word(code, entry_off, context, flags, rip, rep_exits, links, p, svc_off);
        unsafe { ((write_base + code + svc_off) as *mut u32).write_volatile(w) };
    }
}
pub fn expected_d12_word(t: &Block, p: &LinkPoint, svc_off: u64) -> u32 {
    d12_exit_word(
        u64::from(t.code),
        t.entry_at(0),
        t.context,
        t.flags,
        t.rip,
        t.rep_exits,
        &t.links,
        p,
        svc_off,
    )
}
pub(crate) fn fits_empty_store_code(size: u64, lead: u32, rec_need: u64) -> bool {
    if store_regions() == 0 {
        return true;
    }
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
pub(crate) fn fits_empty_store_system() -> bool {
    if store_regions() == 0 {
        return true;
    }
    let h = unsafe { &*store_header() };
    crate::cache_s1::fits_empty_store_system_in(h.record_limit, h.l2_limit, h.l2_window)
}

enum StoreCommit {
    None,
    Code { claim: StoreCodeClaim, hot_end: Option<u64>, rec_end: u64 },
    System { rec_end: u64 },
}

fn publish_id_mode(
    new_id: u32,
    placed_epoch: u64,
    missed: u64,
    commit: StoreCommit,
    priv_code_end: Option<u64>,
    priv_hot_end: Option<u64>,
    extra_live: impl Fn() -> bool,
    drain_epoch: &mut impl FnMut() -> u64,
) -> PlaceOutcome {
    let is_store = store_regions() != 0;
    let l2_cap = if is_store {
        let h = store_header();
        Some(unsafe { (AtomicU64::from_ptr(&raw mut (*h).l2_live), (*h).l2_limit) })
    } else {
        None
    };
    let outcome = crate::cache_s1::publish_record_capped(
        &shared_table(),
        block_by_id,
        block_ptr_by_id,
        page_gens(),
        &gen_wrapped,
        new_id,
        placed_epoch,
        missed,
        only_owner(),
        l2_cap,
        marked,
        extra_live,
        drain_epoch,
        || {
            if is_store {
                match commit {
                    StoreCommit::Code { claim, hot_end, rec_end } => {
                        record_oracle_id(new_id);
                        let ct = store_chunk_table_ptr(claim.chunk_idx);
                        unsafe {
                            let k = AtomicU32::from_ptr(&raw mut (*ct).count).load(Acquire) as usize;
                            (*ct).records[k] = new_id;
                            AtomicU32::from_ptr(&raw mut (*ct).count).store((k + 1) as u32, Release);
                        }
                        let c = control();
                        c.store_seg = claim.next_seg;
                        if let Some(hot) = hot_end {
                            c.store_seg.hot_used = hot;
                        }
                        c.store_code_used = claim.code_end;
                        c.store_rec_used = rec_end;
                        c.last_placed_id = new_id;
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
                    StoreCommit::None => {}
                }
            } else {
                let c = control();
                if let Some(end) = priv_code_end {
                    c.code_used = end;
                }
                if let Some(hot) = priv_hot_end {
                    c.seg.hot_used = hot;
                }
                c.last_placed_id = new_id;
            }
        },
        |_| {},
        |loser_id| {
            if is_store {
                unsafe { crate::cache_s1::mark_block_dead(block_ptr_by_id(loser_id)) };
            } else {
                let _ = cut_with(core::iter::once(loser_id), true, true);
            }
        },
    );
    match outcome {
        PublishOutcome::Ready(winner_id) => {
            let winner = block_by_id(winner_id);
            if winner.flags & RELOCATABLE != 0 {
                unsafe { hint(winner.source_gpa[0], winner.rip, winner.context).write(winner_id) };
            }
            if winner.flags & (SYSTEM | area::INTERPRETED) == SYSTEM {
                sys_l2_insert(winner);
            }
            if winner.flags & (TRANSLATION | area::INTERPRETED | STEP) == 0 {
                remap_record(winner, winner_id);
            }
            PlaceOutcome::Ready(winner)
        }
        PublishOutcome::Stale => {
            if !is_store {
                let c = control();
                if let Some(end) = priv_code_end {
                    c.code_used = c.code_used.max(end);
                }
                if let Some(hot) = priv_hot_end {
                    c.seg.hot_used = c.seg.hot_used.max(hot);
                }
            }
            PlaceOutcome::Stale
        }
        PublishOutcome::Flushed => PlaceOutcome::Flushed,
        PublishOutcome::Full => {
            control().full[2] += 1;
            PlaceOutcome::Full
        }
    }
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
    drain_epoch: &mut impl FnMut() -> u64,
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
    let (start, code, code_end, hot) = (claim.start, claim.code, claim.code_end, claim.hot);
    let mut record = Block {
        rip: h.guest_rip,
        context,
        source_gpa,
        next: [0; 2],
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
        inbound: 0,
        out: [0; MAX_LINK_POINTS],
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
        place_d12_exits(
            code,
            record.entry_at(0),
            context,
            record.flags,
            record.rip,
            record.rep_exits,
            &record.links,
        );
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
    let commit = if store_regions() != 0 {
        StoreCommit::Code { claim, hot_end, rec_end }
    } else {
        StoreCommit::None
    };
    publish_id_mode(id, placed_epoch, missed, commit, Some(code_end), hot_end, || true, drain_epoch)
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
    let fetch_gen = source_id.is_none().then(|| control().fetch_gen);
    let live_marked = |id: u32| {
        let b = block_by_id(id);
        state_acquire(b) & (BLOCK_READY | BLOCK_DEAD) == BLOCK_READY
            && gens_live(b)
            && b.flags & DEAD == 0
            && marked(b.source_gpa[0])
            && (b.source_gpa[1] == u64::MAX || marked(b.source_gpa[1]))
    };
    if !live_marked(t_id) || source_id.is_some_and(|sid| !live_marked(sid)) {
        return ShareOutcome::Stale;
    }
    let t0 = block_by_id(t_id);
    if run_tested(t0) {
        unsafe { crate::cache_s1::mark_unshareable(block_ptr_by_id(t_id)) };
        return ShareOutcome::Ineligible;
    }
    let (claim, start, code, code_end, from, size, tail_bytes) = {
        let t = block_by_id(t_id);
        let tail_bytes = size_of::<Site>() * t.sites_count as usize + 4 * relocs(t).len();
        let rec_need = (size_of::<Block>() + tail_bytes) as u64;
        if !fits_empty_store_code(u64::from(t.code_size), PIC_LEAD, rec_need) {
            return ShareOutcome::TooBig;
        }
        let Some(claim) = reserve_store_code(u64::from(t.code_size), PIC_LEAD, 0) else {
            return ShareOutcome::Full;
        };
        (
            claim,
            claim.start,
            claim.code,
            claim.code_end,
            u64::from(t.code),
            t.code_size as usize,
            tail_bytes,
        )
    };
    let (ineligible, record, tail_ptr, tail) = {
        let t = block_by_id(t_id);
        // `t`'s link points' words as admitted: (offset, first word) and (its `svc` word's offset, `svc #LINK`).
        let mut admitted = [(u64::MAX, 0u32); 2 * MAX_LINK_POINTS];
        for (k, p) in t.links.iter().enumerate().filter(|(_, p)| p.offset != 0) {
            admitted[2 * k] = (u64::from(p.offset), p.word);
            admitted[2 * k + 1] = (svc_slot(t, p), pic::SVC_LINK);
        }
        let probe_branch = |o: u64| probe_branch(from + o);
        let original = |o: usize| {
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
                (true, None, core::ptr::null(), 0)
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
                    | t.flags & (RELOCATABLE | MAX_RELOCS << RELOCS_SHIFT | STI_FIRST);
                place_d12_exits(
                    code,
                    code + u64::from(natemu_abi::execution::ENTRY_OFFSET),
                    t.context,
                    flags,
                    t.rip,
                    t.rep_exits,
                    &links,
                );
                let gens = fetch_gen.unwrap_or(t.page_generations);
                let record = Block {
                    next: [0; 2],
                    code: code as u32,
                    owner: vcpu() as u32,
                    flags,
                    links,
                    shared: 0,
                    inbound: 0,
                    out: [0; MAX_LINK_POINTS],
                    hot: claim.next_seg.hot_used as u32,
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
                (false, Some(record), sites(t).as_ptr().cast(), tail_bytes)
            }
        }
    };
    if ineligible {
        unsafe { crate::cache_s1::mark_unshareable(block_ptr_by_id(t_id)) };
        return ShareOutcome::Ineligible;
    }
    let Some(record) = record else {
        return ShareOutcome::Ineligible;
    };
    synchronize_code(
        code_write_va() + start,
        exec_code_va() + start,
        (code_end - start) as usize,
    );
    let Some((new_id, rec_end)) = (unsafe { file_unready_code(record, tail_ptr, tail, 0) }) else {
        return ShareOutcome::Full;
    };
    let extra_live = || live_marked(t_id) && source_id.is_none_or(live_marked);
    let commit = if store_regions() != 0 {
        StoreCommit::Code { claim, hot_end: None, rec_end }
    } else {
        StoreCommit::None
    };
    match publish_id_mode(
        new_id,
        missed,
        missed,
        commit,
        Some(code_end),
        None,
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
        PlaceOutcome::Full => ShareOutcome::Full,
        PlaceOutcome::TooBig => ShareOutcome::TooBig,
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
        next: [0; 2],
        code_size: 0,
        sites_count: 0,
        flags: INSTANCE | t.flags & STI_FIRST,
        dispatch_exit: 0,
        links,
        shared: id_of(t),
        inbound: 0,
        out: [0; MAX_LINK_POINTS],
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
#[cfg(feature = "io-test-hooks")]
pub(crate) fn guard_stop_ctlb(s: &mut State, id: u32, miss: bool) -> Option<u64> {
    let (rip, gpa0) = {
        let b = block_by_id(id);
        (b.rip, b.source_gpa[0])
    };
    let slot = unsafe { ctlb_table().add(area::ctlb_slot(rip)) };
    if miss {
        unsafe { slot.write(0) };
    } else if let Some(walked) = crate::execution::guard_stop_walk(s, rip, gpa0) {
        let b = block_by_id(id);
        let st = state_acquire(b);
        if st & (BLOCK_READY | BLOCK_DEAD) != BLOCK_READY || b.flags & DEAD != 0 {
            unsafe { slot.write(0) };
            return None;
        }
        ctlb_fill(b, walked);
    } else {
        unsafe { slot.write(0) };
    }
    Some(unsafe { slot.read() })
}
fn ctlb_list() -> *mut u32 {
    lookup_area::<u32>(area::CTLB_LIST)
}
/// Frame-keyed plan 8.2: the code TLB gets guarded block `b`'s page when current validated `walked` evidence confirms
/// it; `WALK_LARGE` comes strictly from the caller's validated walk (`walked`), never retained `L1_OWNERS`.
pub fn ctlb_fill(b: &Block, walked: u32) {
    if b.flags & GUARDED == 0 || b.flags & DEAD != 0 || !guards_on() {
        return;
    }
    let c = control();
    let slot = area::ctlb_slot(b.rip);
    let entry = area::ctlb_entry(b.rip, b.source_gpa[0]);
    let at = ctlb_table().wrapping_add(slot);
    let old = unsafe { at.read() };
    if old == entry {
        return;
    }
    if old == 0 {
        if (c.ctlb_listed as usize) < area::CTLB_LIST_ENTRIES {
            unsafe { ctlb_list().add(c.ctlb_listed as usize).write(slot as u32) };
        }
        c.ctlb_listed += 1;
    } else {
        c.ctlb_conflicts += 1;
    }
    if walked & WALK_LARGE != 0 {
        let (w, bit) = region(b.rip >> 21);
        c.ctlb_regions[w] |= bit;
    }
    unsafe { at.write(entry) };
    c.ctlb_fills += 1;
}
/// Frame-keyed plan 8.2: the code TLB emptied (a CR3 load, a global flush, a reset): the listed slots, or the whole table when
/// the list overflowed.
fn ctlb_clear() {
    let c = control();
    if c.ctlb_listed == 0 {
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
/// Frame-keyed plan 8.2: INVLPG or #PF at `address` (SDM Vol.3 4.10.4.1): the slot of its page, whatever page it holds (a
/// slot may hold another page's entry: emptying it is only conservative), and every slot of its 2 MiB region when a large
/// leaf filled one there. Unconditional: a guarded block not current is reachable through the table alone.
fn ctlb_invalidate(address: u64) {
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
    if fits { GUARD_LEAD } else { 0 }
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
    let at = u64::from(b.code) - u64::from(GUARD_LEAD);
    let words = area::guard_words(
        at,
        block_entry(b) - exec_code_va(),
        b.rip,
        b.source_gpa[0],
        control().guest_state_va,
    );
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
/// Unified `shared::Table` template/translation lookup for `(rip, gpa0, context)`.
pub fn template(
    rip: u64,
    gpa0: u64,
    context: u64,
    mut page1: impl FnMut(u64) -> MappedPage,
) -> (Option<&'static Block>, bool) {
    let mut peer_skipped = 0u64;
    let (id, saw_wrong_page1) = crate::cache_s1::find_template_owned(
        &shared_table(),
        block_by_id,
        rip,
        gpa0,
        context,
        control().pic,
        page_gens(),
        &gen_wrapped,
        only_owner(),
        &mut peer_skipped,
        &mut page1,
    );
    if peer_skipped != 0 {
        control().peer_blocks_skipped += peer_skipped;
    }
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
    state_acquire(b) & (BLOCK_READY | BLOCK_DEAD) == BLOCK_READY
        && only_owner().is_none_or(|me| b.owner == me)
        && gens_live(b)
        && b.flags & (DEAD | SYSTEM | STEP | RELOCATABLE) == RELOCATABLE
        && b.source_gpa[0] & !0xfff == gpa & !0xfff
        && b.context == context
        && (b.rip ^ rip) & (1 << 63 | 0xfff) == 0
}
/// The old hint table's entry for (`gpa`'s frame, `rip`'s half and page offset, `context`), kept for [`hinted`].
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
    drain_epoch: &mut impl FnMut() -> u64,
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
    let (start, code, code_end, hot) = (claim.start, claim.code, claim.code_end, claim.hot);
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
        next: [0; 2],
        code: code as u32,
        owner: vcpu() as u32,
        flags,
        links,
        inbound: 0,
        out: [0; MAX_LINK_POINTS],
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
    place_d12_exits(
        code,
        record.entry_at(0),
        b.context,
        flags,
        rip,
        b.rep_exits,
        &record.links,
    );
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
    let commit = if store_regions() != 0 {
        StoreCommit::Code { claim, hot_end: placed_hot_end, rec_end }
    } else {
        StoreCommit::None
    };
    let out = publish_id_mode(
        new_id,
        placed_epoch,
        missed,
        commit,
        Some(code_end),
        placed_hot_end,
        || true,
        drain_epoch,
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
    drain_epoch: &mut impl FnMut() -> u64,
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
    let rec_need = (size_of::<Block>() + tables.len()) as u64;
    if !fits_empty_store_code(code_size, lead, rec_need) {
        return Ok(PlaceOutcome::TooBig);
    }
    let Some(claim) = reserve_store_code(code_size, lead, want) else {
        return Ok(PlaceOutcome::Full);
    };
    let (start, code, code_end, hot) = (claim.start, claim.code, claim.code_end, claim.hot);
    let count = e.relocs_count();
    let mut relocs = [0u32; MAX_RELOCS as usize];
    let mut kept = 0;
    for i in 0..count {
        let r = e.reloc(i);
        if r & natemu_abi::execution::RELOC_MOVE != 0 || (r >> 6) as usize * 4 + 8 <= len {
            relocs[kept] = r;
            kept += 1;
        }
    }
    let count = kept;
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
    let mut record = Block {
        rip,
        context,
        source_gpa,
        next: [0; 2],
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
        inbound: 0,
        out: [0; MAX_LINK_POINTS],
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
    place_d12_exits(
        code,
        record.entry_at(0),
        context,
        flags,
        rip,
        e.rep_exits,
        &record.links,
    );
    synchronize_code(code_write_va() + code, exec_code_va() + code, len);
    if lead != 0 {
        write_guard(&record);
        synchronize_code(code_write_va() + start, exec_code_va() + start, lead as usize);
    }
    let Some((new_id, rec_end)) = (unsafe { file_unready_code(record, tables.as_ptr(), tables.len(), 0) }) else {
        return Ok(PlaceOutcome::Full);
    };
    let placed_hot_end = {
        let p = block_by_id(new_id);
        (p.hot_size != 0).then(|| p.hot_body() + u64::from(p.hot_size))
    };
    let commit = if store_regions() != 0 {
        StoreCommit::Code { claim, hot_end: placed_hot_end, rec_end }
    } else {
        StoreCommit::None
    };
    Ok(publish_id_mode(
        new_id,
        placed_epoch,
        missed,
        commit,
        Some(code_end),
        placed_hot_end,
        || true,
        drain_epoch,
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
    let code = if store_regions() != 0 {
        0
    } else {
        control().code_used as u32
    };
    let links = [LinkPoint::NONE; MAX_LINK_POINTS];
    let record = Block {
        rip,
        context,
        source_gpa,
        next: [0; 2],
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
        inbound: 0,
        out: [0; MAX_LINK_POINTS],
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
    let commit = if store_regions() != 0 {
        StoreCommit::System { rec_end }
    } else {
        StoreCommit::None
    };
    publish_id_mode(new_id, placed_epoch, missed, commit, None, None, || true, drain_epoch)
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
        return None;
    }
    let record = Block {
        rip: linear,
        context: key,
        source_gpa: [u64::MAX; 2],
        next: [0; 2],
        code: control().code_used as u32,
        code_size: 0,
        sites_count: 0,
        guest_bytes: u32::from(i.length),
        owner: vcpu() as u32,
        flags: SYSTEM | area::INTERPRETED,
        dispatch_exit: 0,
        rep_exits: 0,
        links: [LinkPoint::NONE; MAX_LINK_POINTS],
        shared: 0,
        inbound: 0,
        out: [0; MAX_LINK_POINTS],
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
unsafe fn file_private_interp(record: Block, tail: *const u8, tail_bytes: usize) -> Option<u32> {
    if store_regions() == 0 {
        return unsafe { file_unready(record, tail, tail_bytes, 0) };
    }
    let c = control();
    let meta = c
        .meta_used
        .max(area::FIRST_RECORD_OFFSET)
        .next_multiple_of(area::RECORD_ALIGN);
    let meta_end = meta + (size_of::<Block>() + tail_bytes) as u64;
    if meta_end > area::META_BYTES as u64 {
        c.full[1] += 1;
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
unsafe fn file_unready_code(
    record: Block,
    tail: *const u8,
    tail_bytes: usize,
    extra: usize,
) -> Option<(u32, u64)> {
    if store_regions() == 0 {
        let id = unsafe { file_unready(record, tail, tail_bytes, extra)? };
        return Some((id, 0));
    }
    let need = (size_of::<Block>() + tail_bytes + extra) as u64;
    let mut rec = control().store_rec_used.next_multiple_of(area::RECORD_ALIGN);
    if rec == 0 || rec + need > control().store_rec_end {
        let (start, _) = match claim_record_chunk() {
            Some(v) => v,
            None => {
                control().full[1] += 1;
                return None;
            }
        };
        rec = start;
    }
    let rec_end = (rec + need).next_multiple_of(area::RECORD_ALIGN);
    if rec_end > control().store_rec_end {
        control().full[1] += 1;
        return None;
    }
    let id = record_id(rec);
    unsafe {
        let at = (area::store::RECORDS_VA + rec) as *mut Block;
        assert!(record.flags & area::BLOCK_UNUSED_FLAGS == 0);
        at.write(Block { state: area::BLOCK_UNREADY, ..record });
        if tail_bytes != 0 {
            copy_record(at.add(1).cast(), tail, tail_bytes);
        }
    }
    Some((id, rec_end))
}
unsafe fn file_unready_sys(record: Block, tail: *const u8, tail_bytes: usize) -> Option<(u32, u64)> {
    if store_regions() == 0 {
        let id = unsafe { file_unready(record, tail, tail_bytes, 0)? };
        return Some((id, 0));
    }
    debug_assert!(size_of::<Block>() + tail_bytes <= area::store::SYS_RECORD_STRIDE as usize);
    let mut rec = control().store_sys_rec_used;
    if rec == 0 || rec + area::store::SYS_RECORD_STRIDE > control().store_sys_rec_end {
        let (start, _) = match claim_sys_record_chunk() {
            Some(v) => v,
            None => {
                control().full[1] += 1;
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
        at.write(Block { state: area::BLOCK_UNREADY, ..record });
        if tail_bytes != 0 {
            copy_record(at.add(1).cast(), tail, tail_bytes);
        }
    }
    Some((id, rec_end))
}
/// Files `record` (`BLOCK_UNREADY`, assigned sparse `record_id = (meta >> 4) as u32`) in private `META_VA` and `INDEX`
/// (`store_regions == 0` fallback). Does not publish to `shared_table()`, `SYS_L2`, `INTERP_L2`, or `HINTS`.
unsafe fn file_unready(
    record: Block,
    tail: *const u8,
    tail_bytes: usize,
    extra: usize,
) -> Option<u32> {
    let (meta, meta_end, n, hot_used) = {
        let c = control();
        let meta = c
            .meta_used
            .max(area::FIRST_RECORD_OFFSET)
            .next_multiple_of(area::RECORD_ALIGN);
        let meta_end = meta + (size_of::<Block>() + tail_bytes + extra) as u64;
        if meta_end > area::META_BYTES as u64 || c.blocks as usize >= area::MAX_BLOCKS {
            c.full[if meta_end > area::META_BYTES as u64 {
                1
            } else {
                2
            }] += 1;
            return None;
        }
        (meta, meta_end, c.blocks as usize, c.seg.hot_used as u32)
    };
    let id = record_id(meta);
    unsafe {
        let at = (area::META_VA + meta) as *mut Block;
        assert!(record.flags & area::BLOCK_UNUSED_FLAGS == 0);
        // Zero-store mode's per-page chains (as S3's `PAGE_BLOCKS`): the block goes at the head of each source page's
        // chain while still unready, so a write racing its placement kills it too (`cut_one` sets `DEAD`, and
        // publication then refuses it: `publish_record_capped`). Records are never reused before a flush, which clears
        // the heads (their summary bits, `clear_touched_page_l1_heads`).
        let pages_cap = pages();
        let chained = |g: u64| g != u64::MAX && ((g >> 12) as usize) < pages_cap;
        let mut next = [0u32; 2];
        for (k, &g) in record.source_gpa.iter().enumerate() {
            if chained(g) {
                next[k] = head((g >> 12) as usize).read();
            }
        }
        at.write(Block {
            hot: if record.hot_size != 0 { record.hot } else { hot_used },
            flags: record.flags,
            state: area::BLOCK_UNREADY,
            next,
            ..record
        });
        if tail_bytes != 0 {
            copy_record(at.add(1).cast(), tail, tail_bytes);
        }
        for (k, &g) in record.source_gpa.iter().enumerate() {
            if chained(g) {
                let page = (g >> 12) as usize;
                head(page).write(id);
                // (A page's first block since the last flush: its head is cleared by the next one.)
                if next[k] == 0 {
                    *summary(area::CODE_PAGES).add(page / MASK_PAGES_PER_WORD / 64) |=
                        1 << (page / MASK_PAGES_PER_WORD % 64);
                }
            }
        }
        index(n).write(meta as u32);
        let c = control();
        (c.meta_used, c.blocks) = (meta_end, n as u64 + 1);
        if record.code_size != 0 {
            record_oracle_id(id);
        }
        Some(id)
    }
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
    let record = Block {
        rip: h.guest_rip,
        context,
        source_gpa,
        next: [0; 2],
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
        inbound: 0,
        out: [0; MAX_LINK_POINTS],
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
    for r in 0..area::regions(control().code_bytes) {
        synchronize_code(head_write_va() + offset, area::CODE_VA + r * area::REGION_BYTES + offset, bytes);
    }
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
/// Returns the VM-wide `Barrier` sliced to `..vcpus`, or `None` when `store_regions == 0`
/// without forming any pointer into `store::LOOKUP_VA`.
pub(crate) fn store_barrier<'a>(vcpus: usize) -> Option<natemu_abi::shared::Barrier<'a>> {
    #[cfg(feature = "io-test-hooks")]
    crate::io_test::header_access(vcpu());
    if control().store_regions == 0 {
        return None;
    }
    debug_assert!((1..=area::MAX_VCPUS).contains(&vcpus));
    let n = vcpus.clamp(1, area::MAX_VCPUS);
    let h = area::store::LOOKUP_VA as *mut area::store::Header;
    // SAFETY: `store_regions != 0` guarantees `store::LOOKUP_VA` maps `store::Header` (8-byte aligned `u64` words),
    // and `n <= MAX_VCPUS`.
    unsafe {
        Some(natemu_abi::shared::Barrier {
            request: AtomicU64::from_ptr(&raw mut (*h).request),
            released: AtomicU64::from_ptr(&raw mut (*h).released),
            ack: core::slice::from_raw_parts((&raw const (*h).ack).cast::<AtomicU64>(), n),
            away: core::slice::from_raw_parts((&raw const (*h).away).cast::<AtomicU64>(), n),
        })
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
    store_barrier(vcpus).is_some_and(|b| b.pending(seen).is_some())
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
        if let Some(b) = store_barrier(vcpus) {
            b.leave(v);
        }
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
        if let Some(b) = store_barrier(vcpus) {
            b.leave(v);
        }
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
        if let Some(b) = store_barrier(vcpus) {
            b.leave(v);
        }
    }
    let _ = take_shadows();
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
    let mut catchup = store_barrier(vcpus).and_then(|b| b.back(v, seen));
    control().away &= !area::AWAY_BARRIER;
    while let Some(e) = catchup {
        crate::execution::peer_flush(s, e);
        let next_seen = control().barrier_epoch;
        catchup = store_barrier(vcpus).and_then(|b| b.pending(next_seen));
    }
    crate::execution::serve_pending_shadows(s);
}
/// The hook's start (each vCPU, once its head is filled): its own tail slot marks x0 with its number and goes on to its
/// dispatcher's miss; the first vCPU here writes the trampoline (`b` to the tail slot in the last region's head alias)
/// through the store's writable alias, synchronizes it at the executable one and publishes it. A word the others run.
pub fn store_test_start() {
    let regions = control().store_regions;
    if control().store_test == 0 || regions == 0 {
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
    if c.store_test == 0 || c.store_regions == 0 || entries % 2 != 0 {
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
    if c.store_test == 0 || c.store_regions == 0 || c.store_test_armed == 0 {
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
/// Reads CTR_EL0 once into [`Control::ctr_el0`] (resident start-up): every later code synchronization uses that copy, as a
/// read of the register at each one could trap to the host.
pub fn read_ctr_el0() {
    let ctr: u64;
    unsafe { asm!("mrs {0}, ctr_el0", out(reg) ctr) };
    control().ctr_el0 = ctr;
}
/// Reads CNTFRQ_EL0 once into [`Control::low_cr3`] at start-up so low-CR3 rate windows scale with hardware timer frequency.
pub fn read_cntfrq_el0() {
    let hz: u64;
    unsafe { asm!("mrs {0}, cntfrq_el0", out(reg) hz, options(nomem, nostack)) };
    control().low_cr3.cntfrq_el0 = hz;
}
/// CTR_EL0.IDC = 1: a data cache clean to the point of unification is not required for instruction-to-data coherence, so
/// `dc cvau` is skipped and a store-ordering barrier suffices (as Linux's `caches_clean_inval_pou`); CTR_EL0.DIC = 1:
/// `ic ivau` is not required either (only `dsb ish; isb`).
const CTR_IDC: u64 = 1 << 28;
const CTR_DIC: u64 = 1 << 29;
/// Cleans the line at `a` to the point of unification, unless `ctr` says that is not needed (IDC).
fn clean_pou(ctr: u64, a: u64) {
    if ctr & CTR_IDC == 0 {
        unsafe { asm!("dc cvau, {0}", in(reg) a) };
    }
}
/// The barrier after the cleans: with IDC only the code stores must be ordered before the invalidates.
fn clean_barrier(ctr: u64) {
    unsafe {
        if ctr & CTR_IDC == 0 {
            asm!("dsb ish");
        } else {
            asm!("dsb ishst");
        }
    }
}
/// Invalidates the instruction line at `a` to the point of unification, unless `ctr` says that is not needed (DIC).
fn invalidate_pou(ctr: u64, a: u64) {
    if ctr & CTR_DIC == 0 {
        unsafe { asm!("ic ivau, {0}", in(reg) a) };
    }
}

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
        // PIC study (`pic-count` builds only): through a counting stub ([`computed`]).
        #[cfg(feature = "pic-count")]
        let to = computed(to);
        unsafe { ((code_write_va() + at) as *mut u32).write_volatile(branch(at, area::head_at(at, to))) };
    }
}
fn relocate_head(code: u64, dispatch_exit: u64, to: u64) {
    if dispatch_exit != 0 {
        let at = code + dispatch_exit;
        #[cfg(feature = "pic-count")]
        let to = computed(to);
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
    let origin_epoch = store_epoch();
    let origin_owner = if store_regions() != 0 { b.owner } else { vcpu() as u32 };
    let c = control();
    c.tail_origin = b as *const Block as u64;
    c.tail_origin_epoch = origin_epoch;
    c.tail_origin_owner = origin_owner;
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
/// Words written through the writable alias at code-area `offsets` (in any order; the iterator is walked twice) become visible
/// to instruction fetch: every line cleaned, one barrier, every line invalidated, a barrier and `isb`. The one place a batch of
/// word writes is synchronized (relinking); the CTR_EL0 shortcuts are [`clean_pou`],
/// [`clean_barrier`] and [`invalidate_pou`].
fn synchronize_offsets(offsets: impl Iterator<Item = u64> + Clone) {
    let ctr = control().ctr_el0;
    let exec = exec_code_va();
    for o in offsets.clone() {
        clean_pou(ctr, write_ptr_for_offset(o) as u64);
    }
    clean_barrier(ctr);
    for o in offsets {
        invalidate_pou(ctr, exec + o);
    }
    unsafe { asm!("dsb ish", "isb") };
}
/// The link point's words are its admitted form: the first word of its RIP move, and the `svc #LINK` after it (PIC study
/// stage 2: a link into a [`PIC`] block may patch that word instead, [`link`]).
fn unlinked(b: &Block, p: &LinkPoint) -> bool {
    let base = u64::from(b.code);
    word(link_at(b, u64::from(p.offset))) == admitted_at(b, p)
        && word(base + u64::from(p.offset)) == p.word
        && word(base + svc_slot(b, p)) == pic::SVC_LINK
}
/// PIC study stage 2: link point `p` of `b` is linked in its `svc` word ([`link`]).
pub fn linked_svc(b: &Block, p: &LinkPoint) -> bool {
    word(u64::from(b.code) + svc_slot(b, p)) != pic::SVC_LINK
}
/// PIC study stage 2: the native offset in block `b` of link point `p`'s `svc` word ([`pic::svc_slot`]).
pub fn svc_slot(b: &Block, p: &LinkPoint) -> u64 {
    pic::svc_slot(|o| word(u64::from(b.code) + o), p)
}

pub enum Link {
    /// This many link points now branch to the target.
    Linked(u64),
    /// `source` has no link point to the target, or one holds a word the cache did not put there.
    Bad,
    /// `share(target)` saw a generation mismatch or stale mark: abort without patching or entering saved ID.
    Stale,
    /// `share(target)` drained invalidations that triggered a flush: abort without patching or entering saved ID.
    Flushed,
}
/// M2 task 4, the second entry: whether `code` (a block with code) begins with the test for an open x87 run (`ldrb w0,
/// [x28, #X87_RUN]; cbnz w0, <the run's end, behind the body>`: fexc puts it there, and only there, in a unit of 32-bit code
/// that has no x87 instruction and an SSE instruction that needs the run closed; the host's code shape check pins the run's
/// end and that the block opens no run). Such a block opens no run, so behind its test none is open, to its every exit.
/// (The word after a conditional branch is a word the block reaches anyway: entering there needs no trust in the rest.)
fn run_tested(code: &Block) -> bool {
    code.code_size != 0
        && code.flags & (SYSTEM | STEP) == 0
        && natemu_abi::execution::run_test_end(|o| word(u64::from(code.code) + o), u64::from(code.code_size)).is_some()
}
/// Where a plain link from `source`'s code enters `code` (code-area offset): its body entry, or, from a block that leaves
/// with no x87 run open into a block that begins with the test for one, the word after the test's two ([`run_tested`]:
/// the test would find nothing). A property of the two blocks' words alone, so the same whenever the link is made, checked
/// or made again. Every other entry into a block runs its test: the dispatcher and L1, the resident's own entries, a link
/// through a dispatcher slot, a link from any other block.
fn link_entry(source: &Block, code: &Block) -> u64 {
    let skip = if run_tested(code_of(source)) && run_tested(code) { 8 } else { 0 };
    block_entry(code) - exec_code_va() + skip
}
/// Links every link point of `source` to `target.rip` (in the same context) to `target`: its first word becomes `b`
/// to the target's entry, recorded with the original word in the segment of its kind ([`Control::links_tlb`]: local,
/// else by the target's [`GLOBAL`], which stays as it is while the target is current, that is while the link is there).
/// Link points already branching there stay, unless the record area is full: then links are dropped first.
pub fn link(
    s: &mut natemu_abi::execution::State,
    source_id: u32,
    target_id: u32,
    at: u64,
    to: u64,
    target_global: bool,
) -> Link {
    {
        let source = block_by_id(source_id);
        let target = block_by_id(target_id);
        if state_acquire(source) & (BLOCK_READY | BLOCK_DEAD) != BLOCK_READY
            || !gens_live(source)
            || source.flags & DEAD != 0
            || state_acquire(target) & (BLOCK_READY | BLOCK_DEAD) != BLOCK_READY
            || !gens_live(target)
            || target.flags & DEAD != 0
        {
            return Link::Stale;
        }
    }
    let (shared, now_id, local_shared, local_abs, far) = {
        let (shared, need_share, target_rip, target_gpa, target_ctx, local_ok) = {
            let source = block_by_id(source_id);
            let target = block_by_id(target_id);
            let named = |p: &LinkPoint| {
                p.offset != 0 && pic::moved(p.target, source.rip, at, bits32(source.context)) == to
            };
            if source.context != target.context || !source.links.iter().any(named) {
                return Link::Bad;
            }
            let shared = source.flags & PIC != 0;
            let same_frames = |code: &Block, source: &Block| {
                code.source_gpa[0] == source.source_gpa[0]
                    && (code.source_gpa[1] == u64::MAX || code.source_gpa[1] == source.source_gpa[1])
            };
            let (reuse, pic_check_local, pic_test) = {
                let c = control();
                (c.reuse, c.pic_check_local, c.pic_test)
            };
            let local_ok = shared
                && (reuse != REUSE_CHECK || pic_check_local != 0)
                && pic_test != natemu_abi::execution::cache::PIC_TEST_NOLOCAL
                && to >> 12 == at >> 12;
            // S3: check `target_global` BEFORE `need_share` (before any `TRANSLATION` lookup or `share` call).
            let need_share = !target_global
                && local_ok
                && target.flags & (INSTANCE | PIC | SYSTEM | STEP | DEAD | UNSHAREABLE) == 0
                && state_acquire(target) & BLOCK_UNSHAREABLE == 0
                && target.flags & RELOCATABLE != 0
                && same_frames(target, source)
                && shares(target.context);
            (
                shared,
                need_share,
                target.rip,
                target.source_gpa,
                target.context,
                local_ok,
            )
        };
        let now_id = if need_share {
            let existing = template(target_rip, target_gpa[0], target_ctx, |_| {
                if target_gpa[1] == u64::MAX {
                    MappedPage::No
                } else {
                    MappedPage::Ok(target_gpa[1], 0)
                }
            })
            .0
            .filter(|t| {
                t.flags & TRANSLATION != 0
                    && t.source_gpa == target_gpa
                    && t.context == target_ctx
                    && state_acquire(t) & (BLOCK_READY | BLOCK_DEAD) == BLOCK_READY
                    && gens_live(t)
            })
            .map(id_of);
            if let Some(t_id) = existing {
                Some(t_id)
            } else {
                match share(s, Some(source_id), target_id, target_global) {
                    ShareOutcome::Ready(t_id) => Some(t_id),
                    ShareOutcome::Ineligible => None,
                    ShareOutcome::Full | ShareOutcome::TooBig => return Link::Linked(0),
                    ShareOutcome::Stale => return Link::Stale,
                    ShareOutcome::Flushed => return Link::Flushed,
                }
            }
        } else {
            None
        };
        let source = block_by_id(source_id);
        let target = block_by_id(target_id);
        if state_acquire(source) & (BLOCK_READY | BLOCK_DEAD) != BLOCK_READY
            || !gens_live(source)
            || source.flags & DEAD != 0
            || state_acquire(target) & (BLOCK_READY | BLOCK_DEAD) != BLOCK_READY
            || !gens_live(target)
            || target.flags & DEAD != 0
        {
            return Link::Stale;
        }
        let same_frames = |code: &Block, source: &Block| {
            code.source_gpa[0] == source.source_gpa[0]
                && (code.source_gpa[1] == u64::MAX || code.source_gpa[1] == source.source_gpa[1])
        };
        let code = now_id.map(block_by_id).unwrap_or_else(|| code_of(target));
        let far = area::region(link_entry(source, code)) != area::region(u64::from(source.code));
        let local_shared = !far
            && local_ok
            && (target.flags & (INSTANCE | TRANSLATION) != 0 || now_id.is_some())
            && same_frames(code, source);
        let local_abs = !far
            && !shared
            && target.flags & (INSTANCE | TRANSLATION) == 0
            && local(target, source);
        (shared, now_id, local_shared, local_abs, far)
    };
    if far {
        control().far_links += 1;
    }
    let (checked, segment, inbound, dest, code_id, pic_checked, pic_meta, ntodo) = {
        let source = block_by_id(source_id);
        let target = block_by_id(target_id);
        let named = |p: &LinkPoint| {
            p.offset != 0 && pic::moved(p.target, source.rip, at, bits32(source.context)) == to
        };
        let points = || source.links.iter().filter(move |p| named(p));
        let code = now_id.map(block_by_id).unwrap_or_else(|| code_of(target));
        let code_id = id_of(code);
        let checked = !local_shared
            && (shared
                || target.flags & (INSTANCE | TRANSLATION) != 0
                || !local(target, source)
                || far);
        if checked && points().any(|p| source.rep_exit(u64::from(p.offset))) {
            return Link::Linked(0);
        }
        let entry = if checked {
            match dispatcher_for(source.context) {
                d if d == area::DISPATCH_MISS as u64 => return Link::Linked(0),
                d => area::head_at(u64::from(source.code), d),
            }
        } else {
            link_entry(source, code)
        };
        let offset_of = |p: &LinkPoint| if checked { svc_slot(source, p) } else { u64::from(p.offset) };
        let word_at = |p: &LinkPoint| {
            if checked {
                u64::from(source.code) + offset_of(p)
            } else {
                link_at(source, offset_of(p))
            }
        };
        let links = control().links;
        let body_target = local_shared
            || (!shared
                && !far
                && code.flags & (INSTANCE | TRANSLATION) == 0
                && local(code, source));
        let same_frames = |t: &Block, source: &Block| {
            t.source_gpa[0] == source.source_gpa[0]
                && (t.source_gpa[1] == u64::MAX || t.source_gpa[1] == source.source_gpa[1])
        };
        let in_some_form = |k: usize, p: &LinkPoint| {
            links_to(word_at(p), entry)
                || (body_target && links_to(link_at(source, u64::from(p.offset)), link_entry(source, code)))
                || {
                    let svc = u64::from(source.code) + svc_slot(source, p);
                    let to = destination(svc);
                    word(svc) & 0xfc00_0000 == 0x1400_0000
                        && area::checked_slot_valid(svc, to, &control().slot_contexts, source.context)
                }
                || u64::from(source.out[k]).checked_sub(1).is_some_and(|idx| {
                    idx < links && {
                        let r = unsafe { record(idx as usize).read() };
                        r.target & area::CHECKED == 0 && {
                            let t = block_by_id(r.target);
                            state_acquire(t) & (BLOCK_READY | BLOCK_DEAD) == BLOCK_READY
                                && t.flags & DEAD == 0
                                && gens_live(t)
                                && t.context == source.context
                                && area::region(u64::from(t.code)) == area::region(u64::from(source.code))
                                && links_to(link_at(source, u64::from(p.offset)), link_entry(source, t))
                                && if shared {
                                    t.flags & TRANSLATION != 0
                                        && (t.rip & 0xfff) == (p.target & 0xfff)
                                        && same_frames(t, source)
                                        && (p.target >> 12) == (source.rip >> 12)
                                } else {
                                    t.rip == p.target
                                        && t.flags & (INSTANCE | TRANSLATION) == 0
                                        && local(t, source)
                                }
                        }
                    }
                })
        };
        let mut pending = 0usize;
        for (k, p) in source.links.iter().enumerate().filter(|(_, p)| named(p)) {
            if unlinked(source, p) {
                pending += 1;
            } else if !in_some_form(k, p) {
                return Link::Bad;
            }
        }
        let (segment, inbound) = if checked {
            (CHECKED, 0)
        } else {
            debug_assert!(local_shared || local_abs);
            (LOCAL, LOCAL_INBOUND)
        };
        #[cfg(feature = "pic-count")]
        let class = {
            let class = pic::class(shared, at, code.flags & PIC != 0, to);
            if class == pic::Class::Absolute && segment != LOCAL {
                pic::Class::CrossPage
            } else {
                class
            }
        };
        #[cfg(feature = "pic-count")]
        let dest = if pending != 0 { stub(entry, class) } else { entry };
        #[cfg(not(feature = "pic-count"))]
        let dest = entry;
        let pic_checked = checked && (shared || target.flags & (INSTANCE | TRANSLATION) != 0);
        #[cfg(feature = "pic-count")]
        let pic_meta = {
            let same_frames = |code: &Block, source: &Block| {
                code.source_gpa[0] == source.source_gpa[0]
                    && (code.source_gpa[1] == u64::MAX || code.source_gpa[1] == source.source_gpa[1])
            };
            (
                class,
                code.flags & PIC == 0 && dest >> 12 == at >> 12 && same_frames(code, source),
            )
        };
        #[cfg(not(feature = "pic-count"))]
        let pic_meta = ();
        (
            checked,
            segment,
            inbound,
            dest,
            code_id,
            pic_checked,
            pic_meta,
            pending,
        )
    };
    if ntodo == 0 {
        return Link::Linked(0);
    }
    let (links, link_cap) = {
        let c = control();
        (c.links, c.link_cap)
    };
    let cap = area::link_cap(link_cap);
    if area::links_full(links as usize, cap) || (links as usize) + ntodo > cap {
        let floor = area::reclaim_floor(cap).min(cap.saturating_sub(ntodo));
        let Some(dropped) = reclaim_to(floor) else {
            return Link::Bad;
        };
        let c = control();
        c.reclaims += 1;
        c.reclaimed += dropped;
    }
    let mut todo = [(0usize, 0u64, 0u64, 0u32); MAX_LINK_POINTS];
    let mut count_todo = 0usize;
    {
        let source = block_by_id(source_id);
        let named = |p: &LinkPoint| {
            p.offset != 0 && pic::moved(p.target, source.rip, at, bits32(source.context)) == to
        };
        let offset_of = |p: &LinkPoint| if checked { svc_slot(source, p) } else { u64::from(p.offset) };
        let word_at = |p: &LinkPoint| {
            if checked {
                u64::from(source.code) + offset_of(p)
            } else {
                link_at(source, offset_of(p))
            }
        };
        for (k, p) in source.links.iter().enumerate().filter(|&(_, p)| named(p) && unlinked(source, p)) {
            let patch_at = word_at(p);
            todo[count_todo] = (k, offset_of(p), patch_at, word(patch_at));
            count_todo += 1;
        }
    }
    let mut linked = 0;
    for &(k, offset, patch_at, original) in &todo[..count_todo] {
        rewrite(patch_at, link_word(patch_at, dest));
        insert(
            LinkRecord {
                source: source_id,
                offset_point: LinkRecord::pack(offset as u32, k),
                original,
                target: if checked { area::CHECKED } else { code_id },
                prev_in: 0,
                next_in: 0,
            },
            segment,
        );
        if inbound != 0 {
            unsafe { (*block_ptr_by_id(code_id)).flags |= inbound };
        }
        linked += 1;
    }
    let c = control();
    if linked != 0 && checked && !pic_checked {
        c.links_checked_cross += linked;
    }
    if linked != 0 && checked && far {
        let src = block_by_id(source_id);
        let tgt = block_by_id(code_id);
        let src_r = area::region(u64::from(src.code));
        if c.far_checked_sample[0] == 0 || src_r == 3 {
            c.far_checked_sample = [src.rip, tgt.rip, src_r, area::region(u64::from(tgt.code)), dest];
        }
    }
    if linked != 0 && pic_checked {
        counted(count::CHECKED_LINKS);
    }
    #[cfg(not(feature = "pic-count"))]
    if linked != 0 && (local_shared || pic_checked && !shared) {
        counted(
            count::LINKS
                + if local_shared {
                    pic::Class::SamePage
                } else {
                    pic::Class::AbsoluteToShared
                } as usize,
        );
    }
    // (Study, `pic-count` builds: links by class, and a shared source's into an absolute block on its own page and
    // frame, which sharing the target at link time would make local.)
    #[cfg(not(feature = "pic-count"))]
    let _ = pic_meta;
    #[cfg(feature = "pic-count")]
    if linked != 0 {
        let (class, shareable) = pic_meta;
        counted(count::LINKS + class as usize);
        if shared && shareable {
            counted(count::SHAREABLE_TARGETS);
        }
    }
    Link::Linked(linked)
}
/// The destination of the `b` at code-area offset `at`, through a counting stub's (`pic-count` builds, [`stub`]).
fn destination(at: u64) -> u64 {
    let to = branch_to(at);
    #[cfg(feature = "pic-count")]
    if to >= area::HEAD_BYTES as u64 && stub_placed(to) && stub_load(word(to)) {
        return branch_to(to + 12);
    }
    to
}
/// The destination of the `b` at code-area offset `at`.
fn branch_to(at: u64) -> u64 {
    at.wrapping_add((((word(at) << 6) as i32 >> 6) as i64 * 4) as u64)
}
/// The word at `at` is a link into `entry`: `b` to it, or (`pic-count` builds) to a counting stub ending in one.
fn links_to(at: u64, entry: u64) -> bool {
    if area::region(at) != area::region(entry) {
        return false;
    }
    if word(at) == link_word(at, entry) {
        return true;
    }
    #[cfg(feature = "pic-count")]
    {
        let s = branch_to(at);
        if word(at) & 0xfc00_0000 == 0x1400_0000
            && stub_placed(s)
            && s >= area::HEAD_BYTES as u64
            && stub_load(word(s))
            && word(s + 12) == branch(s + 12, entry)
        {
            return true;
        }
    }
    false
}
/// PIC study (`pic-count` builds): the live block a counting stub holding native address `pc` enters ([`stub`]): `pc`
/// in no block, the stub's first word a counter load and its last a `b` to a live block's entry.
#[cfg(feature = "pic-count")]
pub fn stub_target(pc: u64) -> Option<Option<&'static Block>> {
    if block_at(pc).is_some() {
        return None;
    }
    let s = pc.checked_sub(area::CODE_VA)? & !15;
    if s < area::HEAD_BYTES as u64 || !stub_placed(s) || !stub_load(word(s)) {
        return None;
    }
    let to = branch_to(s + 12);
    // (A checked link's stub enters a dispatcher slot: the address is x0's.)
    if (area::DISPATCH as u64..area::HEAD_BYTES as u64).contains(&area::head_offset(to)) {
        return Some(None);
    }
    let b = block_at(area::CODE_VA + to)?;
    (b.flags & DEAD == 0 && [b.entry(), b.full_entry()].contains(&(area::CODE_VA + to)))
        .then_some(Some(b))
}
/// PIC study (`pic-count` builds): a stub at the code area's fill point counting the transitions of class `class` (but
/// [`pic::Class::Absolute`]) in a guest-state field no generated code uses (FEX's header, deferred-signal count, PF/AF
/// pair and call-return stack pointer; read by the host after the run), then entering `entry`: `ldr x1, [x28, #c]; add x1,
/// x1, #1; str x1, [x28, #c]; b entry` (x1 is dead at every exit: no static register, and the dispatcher writes it). The
/// code area holds it until the next flush; full: `entry` itself.
#[cfg(feature = "pic-count")]
fn stub(entry: u64, class: pic::Class) -> u64 {
    let field = match class {
        pic::Class::Absolute => return entry,
        pic::Class::SamePage => 0x0u32,
        pic::Class::CrossPage => 0x8,
        pic::Class::SharedToAbsolute => 0x10,
        pic::Class::AbsoluteToShared => 0xb0,
    };
    counting(entry, field, true)
}
/// PIC study (`pic-count` builds): the stub before the dispatcher slot (or miss) `to` that counts computed exits, in 32
/// bits (wrapping) in FEX's flag bytes 28-31, which no code uses (between the NZCV word and the x87 flags). One per
/// dispatcher entry, made once and kept ([`Control::computed_stubs`]): taken from the code area's top (blocks are placed
/// below it, so a block placed after can never overwrite it; the area is smaller by 16 bytes per stub).
#[cfg(feature = "pic-count")]
fn computed(to: u64) -> u64 {
    let c = control();
    let Some(k) = area::head_offset(to)
        .checked_sub(area::DISPATCH as u64)
        .map(|o| o as usize / 16)
        .filter(|&k| k < c.computed_stubs.len())
    else {
        return to;
    };
    if c.computed_stubs[k] == 0 {
        let at = (c.code_bytes - 16) & !15;
        // (The block being placed lies above the fill point, below its end: a margin no block reaches.)
        if at < c.code_used + (1 << 20) {
            return to;
        }
        let used = c.code_used;
        c.code_used = at;
        let s = counting(to, natemu_abi::execution::frame::FLAGS + 28, false);
        (c.code_used, c.code_bytes) = (used, at);
        if s == to {
            return to;
        }
        c.computed_stubs[k] = s as u32;
    }
    u64::from(c.computed_stubs[k])
}
/// A counting stub may be at code-area offset `s`: below the fill point (a link's), or above the area's end (a computed
/// exit's, [`computed`]).
#[cfg(feature = "pic-count")]
fn stub_placed(s: u64) -> bool {
    let c = control();
    s + 16 <= c.code_used || s >= c.code_bytes
}
/// The first word of a counting stub: `ldr x1` or `ldr w1, [x28, #c]`.
#[cfg(feature = "pic-count")]
fn stub_load(w: u32) -> bool {
    w & 0xbfc0_03ff == 0xb940_0381
}
#[cfg(feature = "pic-count")]
fn counting(entry: u64, field: u32, wide: bool) -> u64 {
    let c = control();
    let at = c.code_used.next_multiple_of(16);
    if at + 16 > c.code_bytes {
        return entry;
    }
    let (ldr, add, str, scale) = if wide {
        (0xf940_0000, 0x9100_0421, 0xf900_0000, 8)
    } else {
        (0xb940_0000, 0x1100_0421, 0xb900_0000, 4)
    };
    let imm = field / scale << 10 | 28 << 5 | 1;
    let words = [ldr | imm, add, str | imm, branch(at + 12, entry)];
    unsafe {
        copy_record(
            (area::CODE_WRITE_VA + at) as *mut u8,
            words.as_ptr().cast(),
            16,
        )
    };
    synchronize_code(area::CODE_WRITE_VA + at, area::CODE_VA + at, 16);
    c.code_used = at + 16;
    at
}
/// Perf chunk 8: a link from `source` into `target` is local when every linear page of `target` is a page of `source`
/// translated from the same guest-physical page. It may then stay while `target` is not current: `source` runs only
/// under a translation of its pages that is valid now (it was entered current, or by a local link from a block that
/// was), and `target` reads only those pages, through the same frames, in the same context (CPL and gating).
fn local(target: &Block, source: &Block) -> bool {
    let pages = |b: &Block| {
        [
            (b.rip >> 12, b.source_gpa[0]),
            ((b.rip >> 12).wrapping_add(1), b.source_gpa[1]),
        ]
    };
    pages(target)
        .iter()
        .all(|&(p, g)| g == u64::MAX || pages(source).contains(&(p, g)))
}
/// S3 unconditional D3 link segments: `[0, links_local)` (`LOCAL`) and `[links_local, links)` (`CHECKED`).
const LOCAL: usize = 0;
const CHECKED: usize = 1;
fn ends(c: &mut Control) -> [&mut u64; 2] {
    [&mut c.links_local, &mut c.links]
}
/// The inbound lists ([`LinkRecord::next_in`]): record `i` is named `i + 1` (0: none), so a list survives records moving.
/// A checked link is on none (its `target` is not a block).
fn listed(r: &LinkRecord) -> bool {
    r.target & area::CHECKED == 0
}
fn inbound_head(id: u32) -> *mut u32 {
    unsafe { &raw mut (*block_ptr_by_id(id)).inbound }
}
/// Puts record `i` (already in place) at the front of its target's list.
fn list_add(i: usize) {
    unsafe {
        let r = record(i);
        let h = inbound_head((*r).target);
        ((*r).prev_in, (*r).next_in) = (0, *h);
        if *h != 0 {
            (*record(*h as usize - 1)).prev_in = i as u32 + 1;
        }
        *h = i as u32 + 1;
    }
}
/// Takes record `i` out of its target's list.
fn list_del(i: usize) {
    unsafe {
        let r = record(i).read();
        if !listed(&r) {
            return;
        }
        if r.prev_in != 0 {
            (*record(r.prev_in as usize - 1)).next_in = r.next_in;
        } else {
            *inbound_head(r.target) = r.next_in;
        }
        if r.next_in != 0 {
            (*record(r.next_in as usize - 1)).prev_in = r.prev_in;
        }
    }
}
/// The slot of block `source`'s [`Block::out`] for the link point of record `r`.
fn out_slot(r: &LinkRecord) -> *mut u32 {
    unsafe { &raw mut (*block_ptr_by_id(r.source)).out[r.point()] }
}
/// `link-check` builds: halts `stop::LINK_CHECK` (with the line, the slot's value and the value it should hold) when an
/// outbound slot does not name the record it is said to; other builds leave it to the writes.
#[cfg(feature = "link-check")]
#[track_caller]
fn out_check(slot: *mut u32, named: u32) {
    let value = unsafe { *slot };
    if value != named {
        let line = u64::from(core::panic::Location::caller().line());
        crate::execution::halt_native([line, u64::from(value), u64::from(named)], natemu_abi::execution::stop::LINK_CHECK)
    }
}
/// Names record `i` (already in place) in its source's slot for its link point.
fn out_add(i: usize) {
    let slot = out_slot(unsafe { &*record(i) });
    #[cfg(feature = "link-check")]
    out_check(slot, 0);
    unsafe { *slot = i as u32 + 1 };
}
/// Clears record `i`'s slot in its source's [`Block::out`].
fn out_del(i: usize) {
    let slot = out_slot(unsafe { &*record(i) });
    #[cfg(feature = "link-check")]
    out_check(slot, i as u32 + 1);
    unsafe { *slot = 0 };
}
/// The record now at `to` was at `from` (another record's old place): its neighbours (or its target's head) name it
/// again, and so does its source's outbound slot (the one write that keeps [`Block::out`] right). A record that does not
/// move (`from == to`: a removed or stale one) is left alone.
fn list_moved(from: u64, to: u64) {
    if from == to {
        return;
    }
    // (Relink plan: a suspended record is named by no slot: its point's slot is empty or names a live record, which is another one.)
    let slot = out_slot(unsafe { &*record(to as usize) });
    if unsafe { *slot } == from as u32 + 1 {
        unsafe { *slot = to as u32 + 1 };
    }
    unsafe {
        let r = record(to as usize).read();
        if !listed(&r) {
            return;
        }
        let to = to as u32 + 1;
        if r.prev_in != 0 {
            (*record(r.prev_in as usize - 1)).next_in = to;
        } else {
            *inbound_head(r.target) = to;
        }
        if r.next_in != 0 {
            (*record(r.next_in as usize - 1)).prev_in = to;
        }
    }
}
/// The segment holding record `i`.
fn segment_of(i: u64) -> usize {
    usize::from(i >= control().links_local)
}
/// Appends `r` to segment `k`: each later segment's first record moves to that segment's end.
fn insert(r: LinkRecord, k: usize) {
    let mut end = ends(control()).map(|e| *e);
    let mut hole = end[CHECKED];
    for j in (k + 1..=CHECKED).rev() {
        let first = end[j - 1];
        unsafe { record(hole as usize).write(record(first as usize).read()) };
        list_moved(first, hole);
        hole = first;
    }
    unsafe { record(hole as usize).write(r) };
    out_add(hole as usize);
    if listed(&r) {
        list_add(hole as usize);
    }
    for e in &mut end[k..] {
        *e += 1;
    }
    for (dst, src) in ends(control()).into_iter().zip(end) {
        *dst = src;
    }
}
/// Drops record `i` of segment `k`: its segment's last record fills it, then each later segment's last record fills the
/// slot so freed. `follow` (a record's index + 1, or 0) is kept pointing at its record if that moves.
fn remove(i: u64, k: usize, follow: &mut u32) {
    list_del(i as usize);
    out_del(i as usize);
    let mut end = ends(control()).map(|e| *e);
    let mut hole = i;
    for e in &mut end[k..] {
        *e -= 1;
        unsafe { record(hole as usize).write(record(*e as usize).read()) };
        list_moved(*e, hole);
        if hole != *e && *follow == *e as u32 + 1 {
            *follow = hole as u32 + 1;
        }
        hole = *e;
    }
    for (dst, src) in ends(control()).into_iter().zip(end) {
        *dst = src;
    }
}
/// Synchronized bounded link reclamation: restores original branch words via `unlink_word`, flushes/invalidates
/// instruction caches in batch (`clean_pou` / `clean_barrier` / `invalidate_pou` / `dsb ish; isb`), removes from
/// `out` and (ONLY for `LOCAL` records, never `CHECKED` sentinels) target inbound lists, and compacts down to `floor`.
fn reclaim_to(floor: usize) -> Option<u64> {
    if floor == 0 {
        return unlink_all();
    }
    let (ctr, links, links_local) = {
        let c = control();
        (c.ctr_el0, c.links, c.links_local)
    };
    let floor = floor as u64;
    if links <= floor {
        return Some(0);
    }
    let drop = links - floor;
    let d_local = drop.min(links_local);
    let d_checked = drop - d_local;
    for i in (0..d_local).chain(links_local..links_local + d_checked) {
        let r = unsafe { record(i as usize).read() };
        let at = unlink_word(r)?;
        clean_pou(ctr, area::CODE_WRITE_VA + at);
    }
    clean_barrier(ctr);
    for i in (0..d_local).chain(links_local..links_local + d_checked) {
        let r = unsafe { record(i as usize).read() };
        let source = block_by_id(r.source);
        let at = if r.target & area::CHECKED != 0 {
            u64::from(source.code) + u64::from(r.offset())
        } else {
            link_at(source, u64::from(r.offset()))
        };
        invalidate_pou(ctr, area::CODE_VA + at);
        out_del(i as usize);
        if i < links_local {
            list_del(i as usize);
        }
    }
    unsafe { asm!("dsb ish", "isb") };
    let mut w = 0u64;
    for i in d_local..links_local {
        if w != i {
            let r = unsafe { record(i as usize).read() };
            unsafe { record(w as usize).write(r) };
            list_moved(i, w);
        }
        w += 1;
    }
    let new_local = w;
    for i in (links_local + d_checked)..links {
        if w != i {
            let r = unsafe { record(i as usize).read() };
            unsafe { record(w as usize).write(r) };
            list_moved(i, w);
        }
        w += 1;
    }
    let c = control();
    (c.links_local, c.links) = (new_local, w);
    Some(drop)
}
/// Undoes all `LOCAL` inbound links on dead block `id` and drops their records.
fn unlink_inbound(id: u32) -> Option<u64> {
    let mut undone = 0;
    let mut at = block_by_id(id).inbound;
    while at != 0 {
        let i = at as u64 - 1;
        let r = unsafe { record(i as usize).read() };
        at = r.next_in;
        unlink(r)?;
        undone += 1;
        remove(i, segment_of(i), &mut at);
    }
    Some(undone)
}
/// Undoes the links out of block `id` (dead) by its [`Block::out`] slots and drops their records. Returns the links undone;
/// `None` if a record does not describe its word.
fn unlink_outbound(id: u32) -> Option<u64> {
    let mut undone = 0;
    for k in 0..MAX_LINK_POINTS {
        let Some(i) = (block_by_id(id).out[k] as u64).checked_sub(1) else {
            continue;
        };
        unlink(unsafe { record(i as usize).read() })?;
        undone += 1;
        remove(i, segment_of(i), &mut 0);
    }
    Some(undone)
}
/// Restores every linked point's original word and drops every record (the invalidation of all blocks at a flush).
/// `None` if a record does not describe its word (it is not left as is).
pub fn unlink_all() -> Option<u64> {
    let links = control().links;
    for i in 0..links as usize {
        let r = unsafe { record(i).read() };
        unlink(r)?;
        if listed(&r) {
            unsafe { *inbound_head(r.target) = 0 };
        }
        unsafe { *out_slot(&r) = 0 };
    }
    {
        let c = control();
        (c.links, c.links_susp, c.links_cr3, c.links_tlb, c.links_local) = (0, 0, 0, 0, 0);
    }
    Some(links)
}
/// Restores the original word of the link point `r` describes, if it holds the branch `r` says, and makes it visible.
fn unlink(r: LinkRecord) -> Option<()> {
    let at = unlink_word(r)?;
    synchronize_offsets(core::iter::once(at));
    Some(())
}
/// [`unlink`]'s write alone: the word is restored but not yet visible to instruction fetch (the caller synchronizes the
/// code-area offset returned, [`synchronize_offsets`]). `None` (nothing written) when the word is not the branch `r` says.
/// (PIC study stage 2: a record of an `svc`-word link, its original word `svc #LINK`, names the target's full entry.)
fn unlink_word(r: LinkRecord) -> Option<u64> {
    let source = block_by_id(r.source);
    let at = if r.target & area::CHECKED != 0 {
        u64::from(source.code) + u64::from(r.offset())
    } else {
        link_at(source, u64::from(r.offset()))
    };
    let restore = |at: u64| {
        unsafe { (write_ptr_for_offset(at) as *mut u32).write_volatile(r.original) };
        at
    };
    // (A checked link's word is `b` to a dispatcher slot, [`area::CHECKED`].)
    if r.target & area::CHECKED != 0 {
        if r.target != area::CHECKED {
            return None;
        }
        let to = destination(at);
        let into = word(at) & 0xfc00_0000 == 0x1400_0000
            && area::checked_slot_valid(at, to, &control().slot_contexts, source.context);
        return (into && r.original == pic::SVC_LINK).then(|| restore(at));
    }
    let target = block_by_id(r.target);
    if area::region(u64::from(target.code)) != area::region(u64::from(source.code)) {
        return None;
    }
    let entry = link_entry(source, target);
    let ok_d3 = if source.flags & PIC != 0 {
        target.flags & TRANSLATION != 0
            && target.source_gpa[0] == source.source_gpa[0]
            && (target.source_gpa[1] == u64::MAX || target.source_gpa[1] == source.source_gpa[1])
            && source
                .links
                .get(r.point())
                .is_some_and(|p| p.target >> 12 == source.rip >> 12)
    } else {
        target.flags & (INSTANCE | TRANSLATION) == 0 && local(target, source)
    };
    (ok_d3 && links_to(at, entry)).then(|| restore(at))
}

/// Store-mode S4a `STOP_TEST_FLUSH` handoff: record retired `origin` before `finish_invalidations` / `flush`.
pub(crate) fn publish_test_retired_origin(origin: &Block) {
    if store_regions() != 0 {
        let h = store_header();
        unsafe {
            (*h).test_retired_epoch = AtomicU64::from_ptr(&raw mut (*h).epoch).load(SeqCst);
            AtomicU32::from_ptr(&raw mut (*h).test_retired_id).store(id_of(origin), Release);
        }
    } else {
        control().retired_test_origin = origin as *const Block as u64;
    }
}
/// Verifies `STOP_TEST_FLUSH` handoff cleared `test_retired_id` inside the barrier.
pub(crate) fn test_retired_cleared() -> bool {
    if store_regions() == 0 {
        return true;
    }
    let h = store_header();
    unsafe { AtomicU32::from_ptr(&raw mut (*h).test_retired_id).load(Acquire) == 0 }
}
/// Store-mode S4a barrier-leader reclamation (`preclaim`: 0 = none, 1 = code+record, 2 = sys record).
/// Runs strictly inside the stopped interval of `Barrier` before `b.release(e)`.
pub(crate) fn reclaim_store_stopped(preclaim: u8) {
    let regions = store_regions();
    if regions == 0 {
        return;
    }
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
        (*h).code_fill = 0;
        (*h).record_fill = 0;
        AtomicU64::from_ptr(&raw mut (*h).l2_live).store(0, SeqCst);
        if old_epoch == u64::MAX {
            shared_table().clear();
            let num_chunks = (regions * area::store::CHUNKS_PER_REGION) as usize;
            for idx in 0..num_chunks {
                AtomicU64::from_ptr(&raw mut (*store_chunk_table_ptr(idx)).epoch).store(0, SeqCst);
            }
            epoch_at.store(1, SeqCst);
        } else {
            let next_epoch = old_epoch + 1;
            if next_epoch.is_multiple_of(natemu_abi::shared::EPOCHS) {
                shared_table().clear();
            }
            epoch_at.store(next_epoch, SeqCst);
        }
    }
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

/// This vCPU is about to write `gpa`'s page, which holds translations: clears every vCPU's code bit of the page at
/// once, bumps `store::PAGE_GENS` (when `store_regions != 0`), posts the page to each other vCPU that had one, and
/// invalidates this vCPU's own L1 / blocks from it ([`invalidate_own`]). A write through the RAM alias is followed by [`rechecked`].
pub fn written(gpa: u64) -> Option<u64> {
    let masked = if let Some((m, shift)) = code_page(gpa) {
        peers(
            m.fetch_and(!(u64::from(CpuMask::MAX) << shift), SeqCst),
            shift,
        )
    } else {
        0
    };
    if store_regions() != 0 {
        store_bump_gen(gpa);
    }
    post(masked & !own(), gpa);
    invalidate_own(gpa, store_regions() == 0)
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
            || {
                if store_regions() != 0 {
                    store_bump_gen(gpa);
                }
            },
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
    let mut h = unsafe { head(page).read() };
    let arena = unsafe { core::slice::from_raw_parts(l1_arena_item(0), area::L1_ARENA_ITEMS) };
    let away_store = is_away() && store_regions() != 0;
    crate::cache_s1::l1_arena_drain_page(&mut h, arena, |t, slot, block_id| {
        if l1_block(t, slot) == block_id {
            let tag = unsafe { dl1(t, slot).read()[0] };
            if away_store {
                // While `away` (e.g. MMIO PENDING), a barrier winner may have reclaimed/reused `block_id`.
                let cslot = unsafe { ctlb_table().add(area::ctlb_slot(tag)) };
                let entry = unsafe { cslot.read() };
                if entry != 0 && (entry.wrapping_sub(1) >> 28) == (tag >> 27) {
                    unsafe { cslot.write(0) };
                }
                let ctx = if t != 0 {
                    control().slot_contexts[t]
                } else {
                    area::NO_CONTEXT
                };
                crate::study::clear_cr3_evict_id(block_id, tag, ctx);
            } else {
                let b = block_by_id(block_id);
                if b.flags & GUARDED != 0 {
                    let cslot = unsafe { ctlb_table().add(area::ctlb_slot(b.rip)) };
                    if unsafe { cslot.read() } == area::ctlb_entry(b.rip, b.source_gpa[0]) {
                        unsafe { cslot.write(0) };
                    }
                }
                crate::study::clear_cr3_evict_id(block_id, tag, b.context);
            }
            empty_l1(t, slot);
            control().unvalidated += 1;
        }
    });
    unsafe { head(page).write(h) };
}
fn invalidate_own(gpa: u64, is_zero_store: bool) -> Option<u64> {
    let page = (gpa >> 12) as usize;
    if page >= pages() {
        return Some(0);
    }
    if is_zero_store {
        crate::cache_s1::invalidate_page_gen(page_gens(), gpa, &mut control().gen_wrapped);
        // The page's chain ([`file_unready`]): each block, unready ones included, is cut (its L1 slots cleared by
        // `cut_one`); a block on two pages links on through the half for this page.
        let first = unsafe { head(page).read() };
        let chain = core::iter::successors(Some(first).filter(|&x| x != 0), |&id| {
            let b = block_by_id(id);
            let k = usize::from(b.source_gpa[0] >> 12 != page as u64);
            Some(b.next[k]).filter(|&y| y != 0)
        });
        let unlinked = cut_with(chain, true, false)?;
        unsafe { head(page).write(0) };
        if let Some((m, shift)) = code_page(gpa) {
            m.fetch_and(!(u64::from(own()) << shift), SeqCst);
        }
        Some(unlinked)
    } else {
        // S4a store mode: drain `L1_ARENA` only; never clear own `CODE_PAGES` bit inside `drain()`/`invalidate()` (R4).
        drain_l1_for_page(page);
        Some(0)
    }
}
/// Drains invalidations for `gpa`'s page: in `store_regions != 0` drains `PAGE_L1_HEADS` + `L1_ARENA` (preserving own
/// `CODE_PAGES` bit); in `store_regions == 0` bumps private `PAGE_GENS` and cuts the page's chain of blocks.
pub fn invalidate(gpa: u64) -> Option<u64> {
    invalidate_own(gpa, store_regions() == 0)
}
/// Stop-test 8th-round kill: in store mode, bumps `store::PAGE_GENS` as a peer write does before draining `L1_ARENA`.
pub fn invalidate_stop_test(gpa: u64) -> Option<u64> {
    if store_regions() != 0 {
        store_bump_gen(gpa);
    }
    invalidate(gpa)
}
/// Invalidates the live block `id` alone (non-write permanent kill: sets `BLOCK_DEAD` and sweeps L1/CTLB).
pub fn discard_id(id: u32) -> Option<u64> {
    if store_regions() != 0 {
        let b_ptr = block_ptr_by_id(id);
        unsafe { crate::cache_s1::mark_block_dead(b_ptr) };
        let b = block_by_id(id);
        crate::study::clear_cr3_evict_id(id, b.rip, b.context);
        if b.flags & GUARDED != 0 {
            let slot = unsafe { ctlb_table().add(area::ctlb_slot(b.rip)) };
            if unsafe { slot.read() } == area::ctlb_entry(b.rip, b.source_gpa[0]) {
                unsafe { slot.write(0) };
            }
        }
        let sets = if b.flags & TRANSLATION != 0 { 1 << (area::L1_SET_BITS - 12) } else { 1 };
        for k in 0..sets {
            let (w0, w1) = area::l1_slots_of(b.rip ^ (k << 12));
            for t in 0..area::L1_TABLES {
                for i in [w0, w1] {
                    if l1_block(t, i) == id {
                        let tag = unsafe { dl1(t, i).read()[0] };
                        crate::study::clear_cr3_evict_id(id, tag, b.context);
                        empty_l1(t, i);
                    }
                }
            }
        }
        Some(0)
    } else {
        cut_with(core::iter::once(id), true, true)
    }
}
/// The bit of linear 2 MiB region `r` in `l1_regions` / `l1_global_regions`.
fn region(r: u64) -> (usize, u64) {
    ((r % 1024 / 64) as usize, 1 << (r % 64))
}
/// S3: INVLPG or #PF on `address`: invalidates `page_record` and `CTLB`, then checks non-global (`L1_PAGES`, `l1_regions`)
/// and global (`L1_GLOBAL_PAGES`, `l1_global_regions`) private filters before scanning `L1_LISTS` across active tables,
/// matching `dl1[0]` tag pages (and `L1_LARGE` 2 MiB regions) while skipping active guarded `DL1` entries.
pub fn invlpg(address: u64) -> Option<u64> {
    crate::execution::page_record::invalidated(address);
    ctlb_invalidate(address);
    crate::study::clear_cr3_evicts_at(address);
    let page = address >> 12;
    let r = address >> 21;
    let (w, bit) = region(r);
    let (check_local, check_global, l1_contexts, l1_listed) = {
        let c = control();
        c.invlpg_serial = c.invlpg_serial.wrapping_add(1);
        let local_hit = c.l1_any != 0
            && (unsafe { *l1_word(area::L1_PAGES, page) } & l1_bit(page) != 0
                || c.l1_regions[w] & bit != 0);
        let global_hit = c.l1_global_any != 0
            && (unsafe { *l1_word(area::L1_GLOBAL_PAGES, page) } & l1_bit(page) != 0
                || c.l1_global_regions[w] & bit != 0);
        (local_hit, global_hit, c.l1_contexts, c.l1_listed)
    };
    if !check_local && !check_global {
        return Some(0);
    }
    control().tl1_scans += 1;
    let mut scanned = 0u64;
    let mut emptied = 0u64;
    for t in 0..area::L1_TABLES {
        if l1_contexts[t] == area::NO_CONTEXT {
            continue;
        }
        for k in 0..l1_listed[t] as usize {
            let i = unsafe { l1_list(t, k).read() } as usize;
            scanned += 1;
            let o = unsafe { l1_owner(t, i).read() };
            let id = o & area::L1_ID_MASK;
            if id == 0 {
                continue;
            }
            let is_global = o & area::L1_GLOBAL != 0;
            if (is_global && !check_global) || (!is_global && !check_local) {
                continue;
            }
            let b = block_by_id(id);
            let dl1_entry = unsafe { dl1(t, i).read() };
            if b.flags & GUARDED != 0 && dl1_entry[1] == code_of(b).guard_entry() {
                continue;
            }
            let tag = dl1_entry[0];
            let last = tag.wrapping_add(u64::from(b.guest_bytes).max(1) - 1);
            let matches_page = (tag >> 12) == page || (last >> 12) == page;
            let matches_large = (o & area::L1_LARGE != 0) && ((tag >> 21) == r || (last >> 21) == r);
            if matches_page || matches_large {
                crate::study::clear_cr3_evict_id(id, tag, b.context);
                empty_l1(t, i);
                emptied += 1;
            }
        }
    }
    let c = control();
    c.tl1_scanned += scanned;
    if emptied != 0 {
        c.tl1_emptied += emptied;
        c.unvalidated += emptied;
    }
    Some(0)
}
/// Kills (`dead`) the blocks named by `doomed` (`record_id`).
/// `set_block_dead` sets `BLOCK_DEAD` in `b.state` for non-write permanent kills, while `invalidate` leaves `BLOCK_READY`
/// and bumps `PAGE_GENS` instead.
fn cut_with(doomed: impl Iterator<Item = u32>, _dead: bool, set_block_dead: bool) -> Option<u64> {
    let mut undone = 0;
    for id in doomed {
        if cut_one(id, set_block_dead).is_some() {
            undone += unlink_inbound(id)?;
        }
        // A dead block's own links out, from its outbound slots (cost: its own links, not the area's records).
        if block_by_id(id).out != [0; MAX_LINK_POINTS] {
            undone += unlink_outbound(id)?;
        }
        #[cfg(feature = "link-check")]
        check_inbound(id);
    }
    #[cfg(feature = "link-check")]
    if crate::cache_s1::should_check_no_dead_links(true, control().gen_wrapped) {
        check_no_dead_links();
    }
    Some(undone)
}
/// `link-check` builds, after a cut that killed blocks.
#[cfg(feature = "link-check")]
#[track_caller]
fn check_no_dead_links() {
    let line = u64::from(core::panic::Location::caller().line());
    let (links, links_susp, links_cr3, links_tlb, links_local) = {
        let c = control();
        (c.links, c.links_susp, c.links_cr3, c.links_tlb, c.links_local)
    };
    if links_susp != 0 || links_cr3 != 0 || links_tlb != 0 {
        crate::execution::halt_native(
            [line, links_susp, links_tlb],
            natemu_abi::execution::stop::LINK_CHECK,
        )
    }
    let live = |id: u32| {
        let b = block_by_id(id);
        state_acquire(b) & (BLOCK_READY | BLOCK_DEAD) == BLOCK_READY
            && b.flags & DEAD == 0
            && gens_live(b)
    };
    for i in 0..links as usize {
        let r = unsafe { record(i).read() };
        let mut bad = !live(r.source);
        if !bad && r.target & area::CHECKED != 0 {
            bad = r.target != area::CHECKED || (i as u64) < links_local;
        } else if !bad {
            let t = block_by_id(r.target);
            let s = block_by_id(r.source);
            bad = !live(r.target)
                || (i as u64) >= links_local
                || area::region(u64::from(t.code)) != area::region(u64::from(s.code))
                || t.context != s.context
                || if s.flags & PIC != 0 {
                    t.flags & TRANSLATION == 0
                        || t.source_gpa[0] != s.source_gpa[0]
                        || (t.source_gpa[1] != u64::MAX && t.source_gpa[1] != s.source_gpa[1])
                } else {
                    t.flags & (INSTANCE | TRANSLATION) != 0 || !local(t, s)
                };
        }
        if bad {
            crate::execution::halt_native(
                [line, i as u64, u64::from(r.source)],
                natemu_abi::execution::stop::LINK_CHECK,
            )
        }
    }
}
/// `link-check` builds: block `id`'s inbound list, after its death (must be empty).
#[cfg(feature = "link-check")]
#[track_caller]
fn check_inbound(id: u32) {
    let at = block_by_id(id).inbound;
    if at == 0 {
        return;
    }
    let line = u64::from(core::panic::Location::caller().line());
    crate::execution::halt_native([line, u64::from(at), u64::from(id)], natemu_abi::execution::stop::LINK_CHECK)
}
/// [`cut_with`]'s work on dead block `id` (`record_id`): sets `DEAD` (`BLOCK_DEAD` if `set_block_dead`), clears matching
/// `CTLB` slot if `GUARDED`, sweeps active L1 tables (all `8` congruent sets for `TRANSLATION`s), and clears `study` evicts.
fn cut_one(id: u32, set_block_dead: bool) -> Option<()> {
    let b_ptr = block_ptr_by_id(id);
    if set_block_dead && state_acquire(block_by_id(id)) & BLOCK_DEAD == 0 {
        unsafe { crate::cache_s1::mark_block_dead(b_ptr) };
    }
    let b = *block_by_id(id);
    if b.flags & DEAD != 0 {
        return None;
    }
    let scope = (b.flags & INSTANCE == 0 && b.flags & LOCAL_INBOUND != 0).then_some(());
    unsafe { (*b_ptr).flags |= DEAD };
    control().killed += 1;
    crate::study::clear_cr3_evict_id(id, b.rip, b.context);
    if b.flags & GUARDED != 0 {
        let slot = unsafe { ctlb_table().add(area::ctlb_slot(b.rip)) };
        if unsafe { slot.read() } == area::ctlb_entry(b.rip, b.source_gpa[0]) {
            unsafe { slot.write(0) };
        }
    }
    let sets = if b.flags & TRANSLATION != 0 { 1 << (area::L1_SET_BITS - 12) } else { 1 };
    for k in 0..sets {
        let (w0, w1) = area::l1_slots_of(b.rip ^ (k << 12));
        for t in 0..area::L1_TABLES {
            for i in [w0, w1] {
                if l1_block(t, i) == id {
                    let tag = unsafe { dl1(t, i).read()[0] };
                    crate::study::clear_cr3_evict_id(id, tag, b.context);
                    empty_l1(t, i);
                }
            }
        }
    }
    scope
}
/// Self-check: every link point of every placed block holds its admitted word (after [`unlink_all`]).
pub fn links_restored() -> bool {
    (0..control().blocks as usize).all(|n| {
        let b = block(n);
        b.flags & INSTANCE != 0
            || b.links
                .iter()
                .filter(|p| p.offset != 0)
                .all(|p| unlinked(b, p))
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OracleAt {
    Step,
    Tail(u64),
    Store(u32),
    Private(u32),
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
    let is_store = store_regions() != 0;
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
    let row_end = if is_store {
        control().store_row_end
    } else {
        area::ROW_BYTES
    };
    let Some(offset) = pc.checked_sub(exec_base).filter(|&o| o < row_end) else {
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
    if is_store {
        if area::store::in_region(offset) < area::REGION_HEAD {
            return OracleAt::None;
        }
    } else if area::in_region(offset) < area::region_start(area::region(offset)) {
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
        if is_store && state_acquire(b) & area::BLOCK_READY == 0 {
            continue;
        }
        if in_code(b) || in_hot(b, offset) {
            return if is_store {
                OracleAt::Store(id)
            } else {
                OracleAt::Private(id)
            };
        }
    }
    OracleAt::None
}

fn block_at_lookup(pc: u64, use_hints: bool) -> Option<&'static Block> {
    let is_store = store_regions() != 0;
    let exec_base = exec_code_va();
    if let Some(offset) = pc
        .checked_sub(exec_base + SLOT as u64)
        .filter(|&o| o < SLOT_BYTES as u64)
    {
        let b = step_block();
        return (b.flags & STEP != 0 && offset < u64::from(b.code_size)).then_some(b);
    }
    let row_end = if is_store {
        control().store_row_end
    } else {
        area::ROW_BYTES
    };
    let offset = pc.checked_sub(exec_base).filter(|&o| o < row_end)?;
    if area::head_pc(pc)
        .checked_sub(area::TAIL_VA)
        .is_some_and(|o| o < area::TAIL_BYTES as u64)
    {
        return in_tail(pc).then(tail_block);
    }
    let in_code = |b: &Block| {
        b.code_size != 0 && u64::from(b.start()) <= offset && offset < u64::from(b.code) + u64::from(b.code_size)
    };
    let hint = (offset >> 2) as usize % area::PC_HINTS;
    if is_store {
        if area::store::in_region(offset) < area::REGION_HEAD {
            return None;
        }
        let hint_id = control().pc_hints[hint];
        if use_hints && hint_id != 0 && (u64::from(hint_id) << 4) < store_record_limit() {
            let b = block_by_id(hint_id);
            if state_acquire(b) & area::BLOCK_READY != 0 && (in_code(b) || in_hot(b, offset)) {
                return Some(b);
            }
        }
        let ct = store_chunk_table(area::store::chunk_index(offset));
        if unsafe { AtomicU64::from_ptr((&raw const (*ct).epoch).cast_mut()) }.load(Acquire) != store_epoch() {
            return None;
        }
        let count = (unsafe { AtomicU32::from_ptr((&raw const (*ct).count).cast_mut()) }.load(Acquire) as usize)
            .min(area::store::CHUNK_MAX_RECORDS);
        let at_idx = |k: usize| block_by_id(ct.records[k]);
        let last = |x: u64, start: fn(&Block) -> u32| {
            let (mut lo, mut hi) = (0, count);
            while lo < hi {
                let mid = (lo + hi) / 2;
                if u64::from(start(at_idx(mid))) <= x {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            lo.checked_sub(1)
        };
        let k = last(offset, Block::start)
            .filter(|&k| in_code(at_idx(k)))
            .or_else(|| last(offset.checked_sub(4)?, |b| b.hot).filter(|&k| in_hot(at_idx(k), offset)))?;
        let b = at_idx(k);
        if state_acquire(b) & area::BLOCK_READY == 0 {
            return None;
        }
        if use_hints {
            control().pc_hints[hint] = id_of(b);
        }
        Some(b)
    } else {
        if area::in_region(offset) < area::region_start(area::region(offset)) {
            return None;
        }
        let count = control().blocks as usize;
        let hint_id = control().pc_hints[hint];
        if use_hints && hint_id != 0 && (u64::from(hint_id) << 4) < control().meta_used {
            let b = block_by_id(hint_id);
            if in_code(b) || in_hot(b, offset) {
                return Some(b);
            }
        }
        let last = |x: u64, start: fn(&Block) -> u32| {
            let (mut lo, mut hi) = (0, count);
            while lo < hi {
                let mid = (lo + hi) / 2;
                if u64::from(start(block(mid))) <= x {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            lo.checked_sub(1)
        };
        let n = last(offset, Block::start)
            .filter(|&n| in_code(block(n)))
            .or_else(|| last(offset.checked_sub(4)?, |b| b.hot).filter(|&n| in_hot(block(n), offset)))?;
        let b = block(n);
        if use_hints {
            control().pc_hints[hint] = id_of(b);
        }
        Some(b)
    }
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
            } else if store_regions() != 0 {
                OracleAt::Store(id_of(b))
            } else {
                OracleAt::Private(id_of(b))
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
/// The reverse map of this vCPU's writable shadows (docs/writable-drop.md).
fn writers_table() -> &'static mut [[u64; 2]] {
    unsafe { core::slice::from_raw_parts_mut(lookup_area(area::WRITERS), natemu_abi::writers::ENTRIES) }
}
fn writer_epochs() -> natemu_abi::writers::Epochs {
    let [full, cr3, lossy] = control().writer_epochs;
    natemu_abi::writers::Epochs { full, cr3, lossy }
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
/// A CR3 load removed every shadow but the kept half's: the other entries die.
pub fn writers_cr3() {
    control().writer_epochs[1] += 1;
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
    let n = drop_page(writers_table(), &e, gpa >> 12, |va| {
        if let Err(err) = crate::tables::unmap(va) {
            failed = Some(err);
        }
    });
    if let Some(err) = failed {
        return Err(err);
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
pub fn drain() -> Option<u64> {
    let wrapped = if is_away() { 0 } else { gen_wrapped() };
    let word = record_word(vcpu(), None);
    if word.load(SeqCst) == 0 {
        return Some(crate::cache_s1::drain_pending_with_rollover(0, wrapped));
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
                    invalidate(((i * 64 + bits.trailing_zeros() as usize) as u64) << 12)?;
                    bits &= bits - 1;
                }
                words &= words - 1;
            }
        }
    }
    Some(crate::cache_s1::drain_pending_with_rollover(pending, wrapped))
}
