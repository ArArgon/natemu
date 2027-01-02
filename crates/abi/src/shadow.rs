//! Native stage-1 shadows of guest linear pages in an owner's private
//! translation tables (4 KiB granule, 48-bit VA, separate from guest
//! translation). TTBR0 maps the guest lower canonical half (below 2^47) beside
//! the resident's private region at L0 index 256; TTBR1 maps the upper half.
//! The x86 non-canonical gap is never mapped. Roots, the host's pre-linked
//! tables and the shadow state live in the owner's 2 MiB window at fixed pages;
//! further intermediate and leaf tables come from a bounded pool of the owner's,
//! outside the window ([`POOL_OFFSET`]).
//!
//! Each owner has two shadow spaces, one per x86 privilege class: supervisor
//! (CPL 0-2; roots [`LOWER_ROOT`]/[`UPPER_ROOT`], the host's pre-linked windows)
//! and user (CPL 3; [`USER_LOWER_ROOT`]/[`USER_UPPER_ROOT`]), each with its own
//! ASID. A space shadows only accesses the software walker granted at its
//! privilege, so a supervisor shadow never serves a CPL3 access and a CPL change
//! switches roots instead of dropping shadows. Both spaces share the pool;
//! [`Space::reset`] empties both, and unmapping is per space (callers unmap a
//! page in both, as for INVLPG).
//!
//! Perf chunk 14: a CR3 load without PCID keeps global translations (SDM Vol.3
//! 4.10.4.1), and so do the shadows ([`Space::reset_cr3`]): the supervisor
//! space's upper half (the "kept half", where a 64-bit kernel's global pages
//! live) survives a CR3 load but for its shadows of non-global translations,
//! which the load removes alone (listed since the last reset, up to
//! `LIST_MAX`; more make the load a full reset, IO5). Its tables come from the
//! top of the pool, every other table from the bottom, so a CR3 load returns
//! the bottom part alone.
pub const HIGH_BASE: u64 = 0xffff_8000_0000_0000;
pub const WINDOW_BYTES: u64 = 0x20_0000;
pub const LOWER_ROOT: usize = 0x10000;
pub const LOWER_LEAF: usize = 0x16000;
pub const UPPER_ROOT: usize = 0x17000;
pub const UPPER_L1: usize = 0x18000;
pub const UPPER_L2: usize = 0x19000;
pub const UPPER_LEAF: usize = 0x1a000;
/// Roots of the user (CPL 3) space; its TTBR0 root links the resident's private region like [`LOWER_ROOT`].
pub const USER_LOWER_ROOT: usize = 0x1c000;
pub const USER_UPPER_ROOT: usize = 0x1d000;
/// `[lower, upper]` roots of the supervisor (index 0) and user (index 1) spaces.
pub const ROOTS: [[usize; 2]; 2] = [[LOWER_ROOT, UPPER_ROOT], [USER_LOWER_ROOT, USER_UPPER_ROOT]];
/// Pool allocation counts in their own private page: word 0 the bottom of the pool, word 1 the top (the kept half's
/// tables); word 2 nonzero once the kept half held a shadow of a non-global translation the list could not take;
/// word 3 the count and words 4.. the linear pages of the kept half's non-global shadows since the last reset.
pub const STATE_OFFSET: usize = 0x1b000;
const BOTTOM: usize = 0;
const TOP: usize = 1;
const NOT_ALL_GLOBAL: usize = 2;
const LISTED: usize = 3;
const LIST: usize = 4;
/// PCID stage 2 (docs/restructure/pcid-design.md section 2): the state page's words past the kept half's list. `SLOTS`:
/// the number of slots K (0 or 1: one, the layout before PCID: every CR3 load empties it), set by the resident at start
/// ([`Space::init_slots`]); `CURRENT` the slot the roots hold; `GLOBALS` the current slot's filter of the 2 MiB regions
/// (bit `(va >> 21) % 64`) in which it holds (or may hold) a shadow of a global translation outside the kept half
/// (design 2.7: an INVLPG of one, under any PCID, must reach every slot's); each waiting slot's own filter is in its
/// record ([`SLOT_GLOBALS`]), saved and restored with its tables and cleared with them, so a filter never outlives the
/// shadows it describes; `CLOCK` the slots' use counter; then [`SLOT_WORDS`] words a slot ([`SLOT_PCID`] ..).
const SLOTS: usize = LIST + LIST_MAX;
const CURRENT: usize = SLOTS + 1;
const GLOBALS: usize = SLOTS + 2;
const CLOCK: usize = SLOTS + 3;
const SLOT_BASE: usize = SLOTS + 4;
/// Elastic shared pool state (slots > 1): `SHARED_BUMP` is the next never-allocated page index in
/// `[shared_start..shared_end)`; `FREE_LIST` packs the head of the returned-page free list (`u16`, 0 = none) in bits
/// 15:0 and its page count in bits 63:32; `POOL_LAYOUT` caches `(meta_start, shared_start, shared_end, slot_limit)`
/// as four `u16`s (`slot_limit == u16::MAX` means unlimited) so hot paths never divide.
const SHARED_BUMP: usize = SLOT_BASE + SLOTS_MAX * SLOT_WORDS;
const FREE_LIST: usize = SHARED_BUMP + 1;
const POOL_LAYOUT: usize = FREE_LIST + 1;
/// Small limits (tests only; 0: none): the kept half's list length (at most [`LIST_MAX`]) and a slot's sub-pool in
/// pages (at most the computed size, at least [`SUBPOOL_MIN`]); set at start ([`Space::set_limits`]), kept by resets.
const LIST_LIMIT: usize = 500;
const SUBPOOL_LIMIT: usize = 501;
const _: () = assert!(POOL_LAYOUT < LIST_LIMIT);
/// The smallest sub-pool [`Space::set_limits`] takes: the save pages and 16 table pages.
pub const SUBPOOL_MIN: usize = 1 + CODE_SAVE_PAGES + 16;
/// A slot's record: its PCID + 1 (0: none), its last use ([`CLOCK`]), its table pages (its sub-pool's count, while it is
/// not current: the current slot's is the state's `BOTTOM`), how many root entries it holds while not current
/// (`u64::MAX`: none, its tables were dropped; the entries themselves, pairs of (root slot, descriptor), up to
/// [`SLOT_SAVED_MAX`], in its sub-pool's first page, which no table takes), and its four compat level-1 copies
/// ([`COMPAT_L1`]).
const SLOT_PCID: usize = 0;
const SLOT_USED: usize = 1;
const SLOT_COUNT: usize = 2;
const SLOT_NSAVED: usize = 3;
const SLOT_COMPAT: usize = 4;
const SLOT_GLOBALS: usize = 8;
const SLOT_WORDS: usize = 9;
pub const SLOT_SAVED_MAX: usize = 255;
/// PCID stage 3: the pages of a slot's saved code TLB (its sub-pool's after the root save page): a header page (the
/// count, the tags, the 2 MiB region filter), the slots (u32), the entries (u64). Small sub-pools (< 256 pages, tests)
/// use [`CODE_SAVE_PAGES`] (4 + 8 data pages = 4096 entries); large sub-pools (>= 256 pages) use [`CODE_SAVE_PAGES_LARGE`]
/// (16 + 32 data pages = 16384 entries).
pub const CODE_SAVE_PAGES: usize = 13;
pub const CODE_SAVE_PAGES_LARGE: usize = 49;
pub const CODE_SAVE_SMALL_CAP: usize = 4096;
pub const CODE_SAVE_LARGE_CAP: usize = 16384;
const CODE_SAVE_LARGE_THRESHOLD: usize = 256;
/// The most slots a vCPU has (the state page holds their records).
pub const SLOTS_MAX: usize = 8;
const _: () = assert!(SLOT_BASE + SLOTS_MAX * SLOT_WORDS <= LIST_LIMIT);
/// Root entry keys of a slot's saved descriptors: `root_class * 512 + index`, root classes [`SLOT_ROOTS`]' order.
const SLOT_ROOTS: [(usize, core::ops::Range<usize>); 3] =
    [(LOWER_ROOT, 0..256), (USER_LOWER_ROOT, 0..256), (USER_UPPER_ROOT, 256..512)];
/// IO5 (November 13): Linux maps some of its direct map non-global (4 KiB, G clear, with CR4.PGE): under configure 80-97 k
/// such shadows a vCPU, a few per CR3 load, made 58-68% of the loads reset the kept half whole. Listed, a load removes
/// only them (what the load must drop); past this many it resets everything, as before. Sized to 416 so Windows'
/// recursive self-map and per-process non-global kernel shadows fit inside the existing `STATE_OFFSET` page
/// (`LIST (4) + 416 + 4 + SLOTS_MAX (8) * SLOT_WORDS (9) = 496 <= LIST_LIMIT (500)`).
pub const LIST_MAX: usize = 416;
/// Intermediate/leaf table pages allocated on demand; never freed except by `reset` (a full pool resets: the vCPU's
/// `evictions`). M1 put 288 pages (285 after checkpoint C's compat tables) at the end of the window's 2 MiB: a leaf table
/// per 2 MiB of linear addresses spans ~560 MiB when the working set is dense, but node's V8 (and SpiderMonkey) place
/// 256 KiB heap pages at random addresses, so its layout needs about 2,140 table pages (one sample: 1,283 distinct 2 MiB,
/// 728 distinct 1 GiB, 131 distinct 512 GiB regions), and a Web Tooling Benchmark run reset every shadow about 946 k
/// times. Since November 25 the pool has a reservation of its own: [`POOL_MAX_PAGES`] pages (64 MiB) in the vCPU's own
/// block of the backing right after the resident's text block, at the same offset of the private region as of the block
/// ([`POOL_OFFSET`] is both), mapped whole by the host as 2 MiB blocks, EL1 read/write, no EL0 access, never executable
/// (host `memory::private_space`). A vCPU allocates from its first `execution::cache::Control::shadow_pool_pages` pages
/// (the host's launch setting: the whole reservation unless `machine.shadow_pool_pages` caps it, [`pool_pages`]). Pages
/// are backed as allocated (each is zeroed when taken), so the reservation costs address space; the worst case, a guest
/// filling every vCPU's pool, is 64 MiB of host memory per vCPU.
pub const POOL_OFFSET: usize = crate::resident::TEXT_END;
/// The reservation (64 MiB). The private region has room up to the metadata arena (`execution::cache::META_VA`, 640 MiB), the
/// backing at any size (it is address space until touched).
pub const POOL_MAX_PAGES: usize = 16384;
/// The least pool a launch may set (`machine.shadow_pool_pages`): the window's pool before November 25, so tests can still
/// fill a pool of that size.
pub const POOL_MIN_PAGES: usize = 285;
/// The end of the reservation: the window, the text block and the pool precede the cache's areas in a vCPU's block
/// (`execution::cache::LOOKUP_OFFSET`).
pub const POOL_END: usize = POOL_OFFSET + POOL_MAX_PAGES * 4096;
/// Whether a launch's pool size (`Control::shadow_pool_pages`) is one the host maps and the resident accepts.
pub const fn pool_pages_valid(pages: u64) -> bool {
    pages >= POOL_MIN_PAGES as u64 && pages <= POOL_MAX_PAGES as u64
}
/// The pages a space allocates from, from the launch's `Control::shadow_pool_pages`: never past the reservation (the
/// resident refuses to start with an invalid value; this bound holds whatever the field says).
pub const fn pool_pages(field: u64) -> usize {
    if field > POOL_MAX_PAGES as u64 { POOL_MAX_PAGES } else { field as usize }
}
/// M2 checkpoint C: the roots 32-bit user code runs under (three window pages, never pool pages), with an ASID
/// of their own. They map the first 4 GiB and nothing else of the guest: [`COMPAT_LOWER_ROOT`]'s entry 0 links
/// [`COMPAT_L1`] and its entry 256 the resident's private region (the host writes both); [`COMPAT_UPPER_ROOT`] holds
/// only the guest-state alias's entry. `COMPAT_L1`'s entries 0 to 3 are copies of the user space's level-1 entries of
/// the same range ([`Space::leaf`] writes a copy with each link, the resets clear them), so both roots share every
/// table below and a shadow of a page under 4 GiB is one leaf entry. Any native address with a bit above 31 set then
/// aborts under these roots, whatever a generated 64-bit sum or a register's upper half made it.
pub const COMPAT_LOWER_ROOT: usize = 0xe0000;
pub const COMPAT_UPPER_ROOT: usize = 0xe1000;
pub const COMPAT_L1: usize = 0xe2000;
/// Level-1 entries (GiB) the compat root shares with the user space.
pub const COMPAT_GIBS: usize = 4;
/// `[lower, upper]` roots by class: supervisor, user, compat.
pub const CLASS_ROOTS: [[usize; 2]; 3] = [ROOTS[0], ROOTS[1], [COMPAT_LOWER_ROOT, COMPAT_UPPER_ROOT]];
/// Dedicated per-slot roots for slots `1..SLOTS_MAX` (slot 0 keeps the boot roots):
/// five pages per slot (`LOWER_ROOT`, `USER_LOWER_ROOT`, `USER_UPPER_ROOT`, `COMPAT_LOWER_ROOT`,
/// `COMPAT_L1`). `UPPER_ROOT` (kept supervisor upper half) and `COMPAT_UPPER_ROOT` (guest-state
/// alias only) stay shared across all slots of a vCPU.
pub const BANK_START: usize = 0x10_0000;
const BANK_STRIDE: usize = 5 * 4096;
pub const BANK_BYTES: usize = (SLOTS_MAX - 1) * BANK_STRIDE;
const _: () = assert!(BANK_START >= COMPAT_L1 + 4096 && BANK_START + BANK_BYTES <= WINDOW_BYTES as usize);

/// Window offset of `root` for slot `slot` (slot 0 and shared upper roots return `root` unchanged).
pub const fn bank_root(slot: usize, root: usize) -> usize {
    if slot == 0 {
        return root;
    }
    let page = match root {
        LOWER_ROOT => 0,
        USER_LOWER_ROOT => 1,
        USER_UPPER_ROOT => 2,
        COMPAT_LOWER_ROOT => 3,
        COMPAT_L1 => 4,
        _ => return root,
    };
    BANK_START + (slot - 1) * BANK_STRIDE + page * 4096
}

/// Host-written flag (`1` when `vcpus <= ASID_RETAIN_MAX_VCPUS`): enables dedicated per-slot roots
/// and adaptive 8-bit ASIDs (`1..=250`, stride 25: 1 shared supervisor ASID + 8 per-slot dedicated
/// supervisor ASIDs + 8 user + 8 compat). Slots start on the shared supervisor ASID (zero `UPPER_ROOT`
/// duplication) and promote to their dedicated supervisor ASID if they exceed [`SUP_LOWER_MAX`]
/// supervisor lower-half pages. Zero falls back to classic 3-ASID/vCPU mode (up to 64 vCPUs).
pub const ASID_RETAIN_OFFSET: usize = STATE_OFFSET + (SUBPOOL_LIMIT + 1) * 8;
const OWN_SUP_MASK: usize = SUBPOOL_LIMIT + 2;
/// Per-slot head of the singly-linked list of owned shared-pool pages (`u16` page index, 0 = empty),
/// indexed by `SLOT_HEAD_BASE + slot` for `slot in 0..SLOTS_MAX`.
const SLOT_HEAD_BASE: usize = OWN_SUP_MASK + 1;
pub const OWN_SUP_MASK_OFFSET: usize = STATE_OFFSET + OWN_SUP_MASK * 8;
pub const CURRENT_SLOT_OFFSET: usize = STATE_OFFSET + CURRENT * 8;
const _: () = assert!(OWN_SUP_MASK_OFFSET + 8 <= STATE_OFFSET + 4096);
const _: () = assert!(SLOT_HEAD_BASE + SLOTS_MAX <= 512);
/// Per-page metadata (`u32`, stored in the pool right after the slots' fixed save areas) for elastic shared
/// allocation (`slots > 1`): bits 15:0 hold the next page index (`0` = none), bits 23:16 hold the owner
/// (`0..SLOTS_MAX` for a slot, [`OWNER_FREE`] for a page on `FREE_LIST`).
const OWNER_FREE: u8 = 0xfe;
#[inline(always)]
const fn pack_meta(owner: u8, next: u16) -> u32 {
    ((owner as u32) << 16) | (next as u32)
}
#[inline(always)]
const fn meta_owner(v: u32) -> u8 {
    (v >> 16) as u8
}
#[inline(always)]
const fn meta_next(v: u32) -> u16 {
    (v & 0xffff) as u16
}
pub const ASID_RETAIN_MAX_VCPUS: usize = 10;
pub const ASID_SLOTS_STRIDE: u64 = 25;
const _: () = assert!(1 + ASID_RETAIN_MAX_VCPUS * (ASID_SLOTS_STRIDE as usize) <= 256);
/// Maximum per-slot supervisor lower-half VAs tracked in `save_page(slot)` while on the shared
/// supervisor ASID; exceeding this promotes the slot to its dedicated per-slot supervisor ASID.
/// Sized to 32 so Linux workloads (pipe/socket `copy_from_user` + 16-page fault-around) stay on the
/// shared supervisor ASID with zero `UPPER_ROOT` duplication, while Windows desktop processes
/// (`win32k` / GDI touching 50+ user pages at CPL 0) promote to dedicated supervisor ASIDs.
const SUP_LOWER_MAX: usize = 32;

/// Retained ASID (`1..=250` for 8-bit `vcpu < 10`; `1..=1601` for 16-bit `vcpu < 64`) for `vcpu`,
/// `class` (`0..3`), `slot` (`0..8`). At boot, class 0 starts on the shared supervisor ASID (`base`);
/// promoted slots use `base + 1 + slot`.
pub const fn retained_asid(vcpu: usize, class: usize, slot: usize) -> u16 {
    let base = 1 + vcpu * (ASID_SLOTS_STRIDE as usize);
    (match class {
        0 => base,
        1 => base + 9 + (slot & 7),
        _ => base + 17 + (slot & 7),
    }) as u16
}
/// Dedicated per-slot supervisor ASID (`base + 1 + slot`) for a promoted slot.
pub const fn retained_own_sup(loaded: u64, slot: usize) -> u64 {
    retained_base(loaded) + 1 + (slot & 7) as u64
}
/// Base ASID (`1 + 25 * vcpu`, also the shared supervisor ASID) of the vCPU owning `loaded`.
pub const fn retained_base(loaded: u64) -> u64 {
    1 + ((loaded - 1) / ASID_SLOTS_STRIDE) * ASID_SLOTS_STRIDE
}
/// `[supervisor, user, compat]` ASIDs for `slot` of the vCPU owning `loaded` in retained-ASID mode.
pub const fn retained_slot_asids(loaded: u64, slot: usize, own_sup: bool) -> [u64; 3] {
    let base = retained_base(loaded);
    let s = (slot & 7) as u64;
    let sup = if own_sup { base + 1 + s } else { base };
    [sup, base + 9 + s, base + 17 + s]
}
/// Decodes `loaded` (`TTBR0_EL1[55:48]`) in retained-ASID mode into `(class, slot, [sup, user, compat])`,
/// using `current_slot` when `loaded == base` (`sup_shared`) and `own_sup_mask` to pick `sup`.
pub const fn retained_decode(loaded: u64, current_slot: usize, own_sup_mask: u64) -> (usize, usize, [u64; 3]) {
    let x = loaded - 1;
    let base = 1 + (x / ASID_SLOTS_STRIDE) * ASID_SLOTS_STRIDE;
    let rem = x % ASID_SLOTS_STRIDE;
    let (class, slot) = if rem == 0 {
        (0, current_slot & 7)
    } else if rem <= 8 {
        (0, (rem - 1) as usize)
    } else if rem <= 16 {
        (1, (rem - 9) as usize)
    } else {
        (2, (rem - 17) as usize)
    };
    let own_sup = (own_sup_mask >> slot) & 1 != 0;
    let sup = if own_sup { base + 1 + slot as u64 } else { base };
    (class, slot, [sup, base + 9 + slot as u64, base + 17 + slot as u64])
}

/// Classic 8-bit ASIDs (used when `vcpus > ASID_RETAIN_MAX_VCPUS`): vCPU `v` has `2v + 2` (supervisor),
/// `2v + 3` (user), and `COMPAT_ASID + v` (compat).
pub const COMPAT_ASID: u64 = 130;
/// From the loaded ASID (`TTBR0_EL1[55:48]`): the loaded class (`CLASS_ROOTS` index) and the owner's three ASIDs.
pub const fn asids(loaded: u64) -> (usize, [u64; 3]) {
    let (class, supervisor) = if loaded >= COMPAT_ASID {
        (2, 2 * (loaded - COMPAT_ASID) + 2)
    } else {
        ((loaded & 1) as usize, loaded & !1)
    };
    (class, [supervisor, supervisor + 1, COMPAT_ASID - 1 + supervisor / 2])
}
pub const TCR_BOTH: u64 =
    16 | 1 << 8 | 1 << 10 | 3 << 12 | 16 << 16 | 1 << 24 | 1 << 26 | 3 << 28 | 2 << 30 | 2 << 32;
/// `TCR_EL1.AS` (bit 36): 16-bit ASID size (enabled only when `ID_AA64MMFR0_EL1.ASIDBits == 2`).
pub const TCR_AS16: u64 = 1 << 36;
/// Valid page, AF, inner shareable, normal memory (MAIR index 0), EL0 read/write (AP 01: generated code runs at EL0),
/// UXN and PXN: generated code never executes from guest pages. x86 privilege is not in the descriptor but in the space:
/// a shadow exists only for a data access the software walker granted at the space's CPL class (U/S, WP; SMEP concerns
/// fetches, which never use shadows), and generated code runs with the space of its CPL selected.
pub const PAGE: u64 = 3 | 1 << 10 | 3 << 8 | 1 << 6 | 3 << 53;
/// nG: the entry is tagged with the owner's ASID (every owner maps the same
/// addresses differently, so its entries must not match another owner's).
pub const NOT_GLOBAL: u64 = 1 << 11;
/// AP[2]: read-only at both levels (AP 11).
pub const READ_ONLY: u64 = 1 << 7;
const TABLE: u64 = 3;
/// Software-defined bit (ARMv8-A Stage-1 Table Descriptor bit 55, IGNORED by hardware) set on a
/// level-2 table descriptor whenever any shadow in its 2 MiB leaf table came from a 2 MiB large
/// guest leaf (or an unknown page size). When clear, `unmap_invlpg` drops only the single 4 KiB
/// shadow page instead of wiping all 512 siblings in the 2 MiB region.
const LARGE_TABLE: u64 = 1 << 55;
const OUTPUT: u64 = 0x0000_ffff_ffff_f000;
// The pool follows the resident's text block and precedes the cache's areas in the vCPU's block; in the private region it
// lies below the metadata arena, the lowest of the areas above it (nothing else is mapped between). The host maps it in 2 MiB
// blocks: its start and size are 2 MiB multiples.
const _: () = assert!(POOL_OFFSET >= crate::resident::TEXT_END && POOL_END <= crate::execution::cache::LOOKUP_OFFSET);
const _: () = assert!(POOL_END as u64 <= crate::execution::cache::META_VA - crate::PRIVATE);
const _: () = assert!(POOL_OFFSET % crate::execution::cache::BLOCK == 0 && POOL_END % crate::execution::cache::BLOCK == 0);
// The compat tables are window pages.
const _: () = assert!(COMPAT_TABLES.end <= crate::resident::TEXT_OFFSET);
const _: () =
    assert!(STATE_OFFSET < USER_LOWER_ROOT && USER_UPPER_ROOT + 4096 <= crate::SHARED_OFFSET);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// In the x86 non-canonical gap (or the resident's private half).
    Noncanonical,
    Misaligned,
    /// The guest-physical page is not in the owner's mappable RAM.
    OutsideRam,
    /// No free table page: the caller evicts (`reset`) or contains.
    Capacity,
    /// A table descriptor does not link to one of the shadow table pages.
    Corrupt,
    /// The target is a page of the owner's window, text block or pool reservation (below [`OWN_END`]).
    Private,
}

/// Translation-table maintenance on the owning CPU. Non-broadcast TLBI
/// (VAE1/ASIDE1) suffices only while the table pages are walked by this CPU
/// alone (owner-private tables); tables shared between CPUs need the
/// inner-shareable variants (VAE1IS/VMALLE1IS).
pub trait Maintenance {
    /// Whether each slot owns permanent roots in [`BANK_START`] and its own per-slot ASIDs.
    fn dedicated_roots(&self) -> bool {
        false
    }
    /// Complete prior table stores for the walker (DSB). Needs no ISB where nothing translates through the tables before a
    /// context synchronization event: the resident's publish relies on the `eret` into generated code
    /// (docs/work/shadow-fault-cost.md, docs/restructure/isb-eret.md).
    fn publish(&mut self);
    /// Complete prior table stores, invalidate `va`'s cached translations
    /// in this space (its ASID), complete the invalidation, then ISB.
    fn invalidate(&mut self, va: u64);
    /// The same for every translation of every slot and space of this owner.
    fn invalidate_all(&mut self);
    /// Invalidate only slot `slot`'s ASIDs (capacity empty of one slot).
    fn invalidate_slot(&mut self, _slot: usize) {
        self.invalidate_all();
    }
    /// Invalidate the shared kept half (supervisor ASID) plus `slot`'s user/compat ASIDs.
    fn invalidate_kept_and_slot(&mut self, _slot: usize) {
        self.invalidate_all();
    }
    /// Promotes `slot` from the shared supervisor ASID to its dedicated per-slot supervisor ASID:
    /// switches `TTBR0_EL1` (if currently supervisor), invalidates `sup_own(slot)`, and removes
    /// `old_lower_vas` from `sup_shared` (or flushes `sup_shared` whole when `flush_shared_all` is
    /// true, e.g. because non-global `UPPER_ROOT` leaves were installed under `sup_shared`).
    fn promote_slot_sup(&mut self, _slot: usize, _old_lower_vas: &[u64], _flush_shared_all: bool) {}
    /// Complete a slot switch from `old_slot` to `new_slot`. Switches TTBR0/TTBR1 to `new_slot` first,
    /// then invalidates any removed supervisor VAs (`sup_vas`, or whole supervisor ASID when
    /// `sup_flush_all` is true) under `old_slot`'s outgoing supervisor ASID (`old_own_sup`) and
    /// `new_slot`'s user/compat ASIDs when `!retained`.
    fn finish_switch(
        &mut self,
        _old_slot: usize,
        _new_slot: usize,
        _retained: bool,
        _old_own_sup: bool,
        _new_own_sup: bool,
        _sup_flush_all: bool,
        _sup_vas: &[u64],
    ) {
        self.invalidate_all();
    }
    /// Zeroes the 4 KiB table page at `page` (page-aligned, not yet linked: no walker reaches it). By default 512 volatile
    /// 8-byte stores; the resident uses DC ZVA (shadow-cost experiment).
    fn zero_table(&mut self, page: *mut u64) {
        for index in 0..512 {
            unsafe { page.add(index).write_volatile(0) }
        }
    }
    /// [`Maintenance::invalidate`] of the pages of the 2 MiB region at `base` whose bits `pages` holds (bit `i` of word
    /// `i / 64`: page `base + 4096 i`), as one: complete prior table stores once, invalidate each page, complete the
    /// invalidations once, then ISB (fault-around plan chunk 2: an INVLPG's region drop no longer pays a full barrier
    /// sequence per valid entry). By default one [`Maintenance::invalidate`] per page.
    fn invalidate_many(&mut self, base: u64, pages: &[u64; 8]) {
        for (w, &bits) in pages.iter().enumerate() {
            let mut bits = bits;
            while bits != 0 {
                let i = w * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                self.invalidate(base + 4096 * i as u64);
            }
        }
    }
}

/// One neighbour shadow for [`Space::fill`] (fault-around plan 3.4): its leaf index in the 2 MiB region, its target (an IPA,
/// page-aligned), whether writable and whether its translation is global; `written` is the fill's answer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Fill {
    pub index: u16,
    pub target: u64,
    pub writable: bool,
    pub global: bool,
    pub written: bool,
}

/// The owner's private tables: window offset 0 is at resident address
/// `window` and at IPA `ipa`. `upper` says whether TTBR1 walks are enabled
/// (TCR_EL1.EPD1 clear); without it the upper half and its tables are unused
/// and their pages need not be mapped. `user` selects the space (CPL 3, else
/// supervisor) that `map`, `unmap` and `descriptor` work on; `tlb` names its ASID.
pub struct Space<M> {
    pub window: *mut u8,
    pub ipa: u64,
    pub pool_pages: usize,
    pub upper: bool,
    pub user: bool,
    pub tlb: M,
}
/// The pre-linked lower and upper shadow tables below the roots.
const LOWER_TABLES: [usize; 3] = [0x11000, 0x15000, LOWER_LEAF];
const UPPER_TABLES: [usize; 3] = [UPPER_L1, UPPER_L2, UPPER_LEAF];
/// Window pages holding the owner's tables and shadow state, the compat tables, and (G1) the frame page (the guest-state
/// page, also reached by its EL0 alias) and the alias's tables: all below [`OWN_END`], so never a target.
const PRIVATE_TABLES: core::ops::Range<usize> = LOWER_ROOT..USER_UPPER_ROOT + 4096;
const COMPAT_TABLES: core::ops::Range<usize> = COMPAT_LOWER_ROOT..COMPAT_L1 + 4096;
const GUEST_STATE: [core::ops::Range<usize>; 3] = [
    crate::execution::FRAME_OFFSET..crate::execution::FRAME_OFFSET + 4096,
    crate::execution::GUEST_STATE_TABLES[0]..crate::execution::GUEST_STATE_TABLES[2] + 4096,
    crate::execution::GUEST_STATE_USER_TABLES[0]..crate::execution::GUEST_STATE_USER_TABLES[1] + 4096,
];
/// No shadow targets a page of the owner's block below this offset (relative to its window's IPA): the window (tables,
/// state, frame, stacks, staging, the pages the pool held before November 25), the resident's text block and the pool's
/// whole reservation. Targets are guest RAM and device pages, which lie past every vCPU's block, or the all-ones page,
/// below the backing (so far above any offset here, wrapped).
pub const OWN_END: usize = POOL_END;
const _: () = assert!(
    PRIVATE_TABLES.end <= OWN_END
        && COMPAT_TABLES.end <= OWN_END
        && GUEST_STATE[0].end <= OWN_END
        && GUEST_STATE[1].end <= OWN_END
        && GUEST_STATE[2].end <= OWN_END
        && crate::resident::TEXT_END <= OWN_END
        && crate::ALL_ONES_IPA + crate::ALL_ONES_BYTES <= crate::IPA
);

impl<M: Maintenance> Space<M> {
    fn slot(&self, table: usize, index: usize) -> *mut u64 {
        self.window.wrapping_add(table + index * 8).cast()
    }
    fn get(&self, table: usize, index: usize) -> u64 {
        unsafe { self.slot(table, index).read_volatile() }
    }
    fn set(&self, table: usize, index: usize, value: u64) {
        unsafe { self.slot(table, index).write_volatile(value) }
    }
    fn count(&self, end: usize) -> usize {
        self.get(STATE_OFFSET, end) as usize
    }
    /// Table pages taken from the pool.
    pub fn used(&self) -> usize {
        self.count(BOTTOM) + self.count(TOP)
    }
    /// Whether `va`'s tables are the kept half's: the supervisor space's upper half.
    pub fn is_kept(&self, va: u64) -> bool {
        self.kept(va)
    }
    /// Whether `va`'s tables are the kept half's: the supervisor space's upper half.
    fn kept(&self, va: u64) -> bool {
        !self.user && va >> 47 != 0
    }
    /// The number of slots (1 without PCID slots).
    pub fn slots(&self) -> usize {
        (self.get(STATE_OFFSET, SLOTS) as usize).clamp(1, SLOTS_MAX)
    }
    /// The slot the roots hold.
    pub fn current_slot(&self) -> usize {
        (self.get(STATE_OFFSET, CURRENT) as usize).min(self.slots() - 1)
    }
    /// K slots: nominal per-slot budget (three quarters of the pool divided by K, or the smaller test limit),
    /// used to size `CODE_SAVE` and (when `SUBPOOL_LIMIT != 0`) the per-slot test cap.
    fn sub_pool_size(&self) -> usize {
        let size = self.pool_pages * 3 / 4 / self.slots();
        match self.get(STATE_OFFSET, SUBPOOL_LIMIT) as usize {
            0 => size,
            limit => size.min(limit.max(SUBPOOL_MIN)),
        }
    }
    /// Small limits (tests only, 0: none): the kept half's list length and a slot's sub-pool in pages. Called at start,
    /// after [`Space::init_slots`]; everything is reset (the layout moves).
    pub fn set_limits(&mut self, list: usize, subpool: usize) {
        self.set(STATE_OFFSET, LIST_LIMIT, list.min(LIST_MAX) as u64);
        self.set(STATE_OFFSET, SUBPOOL_LIMIT, subpool as u64);
        self.reset(0);
    }
    fn list_max(&self) -> usize {
        match self.get(STATE_OFFSET, LIST_LIMIT) as usize {
            0 => LIST_MAX,
            n => n.min(LIST_MAX),
        }
    }
    /// The pages at the pool's top the kept half may take.
    fn kept_pages(&self) -> usize {
        let k = self.slots();
        if k == 1 { self.pool_pages } else { self.pool_pages - self.pool_pages * 3 / 4 }
    }
    fn code_save_pages(&self) -> usize {
        if self.sub_pool_size() >= CODE_SAVE_LARGE_THRESHOLD {
            CODE_SAVE_PAGES_LARGE
        } else {
            CODE_SAVE_PAGES
        }
    }
    /// The fixed pages per slot holding its root save / supervisor-lower page (1) and its saved code TLB
    /// (`code_save_pages`, PCID stage 3; none with one slot).
    fn save_pages(&self) -> usize {
        if self.slots() > 1 { 1 + self.code_save_pages() } else { 0 }
    }
    /// Start page of the per-page `u32` metadata array (right after all K slots' fixed save areas).
    fn meta_start(&self) -> usize {
        self.slots() * self.save_pages()
    }
    /// Pages reserved for the per-page `u32` metadata array (1024 entries per 4 KiB page; 0 with one slot).
    fn meta_pages(&self) -> usize {
        if self.slots() > 1 { self.pool_pages.div_ceil(1024) } else { 0 }
    }
    /// First pool page index available for elastic shared table allocation (`slots > 1`).
    fn shared_start(&self) -> usize {
        self.meta_start() + self.meta_pages()
    }
    /// Per-slot table-page limit (`usize::MAX` in production so an active slot can use the entire shared pool;
    /// `sub_pool_size() - save_pages()` when `SUBPOOL_LIMIT` is set for tests).
    fn slot_table_limit(&self) -> usize {
        if self.get(STATE_OFFSET, SUBPOOL_LIMIT) == 0 {
            usize::MAX
        } else {
            self.sub_pool_size().saturating_sub(self.save_pages())
        }
    }
    /// Exclusive end page index of the elastic shared table pool (`slots > 1`).
    fn shared_end(&self) -> usize {
        let ceiling = self.pool_pages * 3 / 4;
        if self.get(STATE_OFFSET, SUBPOOL_LIMIT) == 0 {
            ceiling
        } else {
            let per_slot = self.slot_table_limit();
            let cap = (self.slots() * per_slot / 2).max(per_slot);
            self.shared_start().saturating_add(cap).min(ceiling)
        }
    }
    /// Caches `(meta_start, shared_start, shared_end, slot_limit)` into `POOL_LAYOUT` (called on reset/init).
    fn cache_layout(&mut self) {
        if self.slots() <= 1 {
            self.set(STATE_OFFSET, POOL_LAYOUT, 0);
            return;
        }
        let ms = self.meta_start() as u64;
        let ss = self.shared_start() as u64;
        let se = self.shared_end() as u64;
        let lim = self.slot_table_limit().min(u16::MAX as usize) as u64;
        self.set(STATE_OFFSET, POOL_LAYOUT, ms | (ss << 16) | (se << 32) | (lim << 48));
    }
    /// Unpacks `(meta_start, shared_start, shared_end, slot_limit)` from `POOL_LAYOUT` in one read.
    #[inline(always)]
    fn layout(&self) -> (usize, usize, usize, usize) {
        let v = self.get(STATE_OFFSET, POOL_LAYOUT);
        let lim = (v >> 48) as usize;
        (
            (v & 0xffff) as usize,
            ((v >> 16) & 0xffff) as usize,
            ((v >> 32) & 0xffff) as usize,
            if lim == u16::MAX as usize { usize::MAX } else { lim },
        )
    }
    fn shared_free_pages(&self) -> usize {
        let (_, ss, se, _) = self.layout();
        let free_count = (self.get(STATE_OFFSET, FREE_LIST) >> 32) as usize;
        let bump = (self.get(STATE_OFFSET, SHARED_BUMP) as usize).max(ss);
        free_count + se.saturating_sub(bump)
    }
    #[inline(always)]
    fn meta_base_at(&self, meta_start: usize) -> *mut u32 {
        self.window
            .wrapping_add(POOL_OFFSET + meta_start * 4096)
            .cast()
    }
    #[cfg(test)]
    fn get_meta(&self, page: usize) -> u32 {
        let (ms, _, _, _) = self.layout();
        unsafe { self.meta_base_at(ms).add(page).read() }
    }
    /// Returns every shared-pool table page owned by `slot` to `FREE_LIST`.
    fn free_slot_pages(&mut self, slot: usize) -> usize {
        if self.slots() <= 1 {
            return 0;
        }
        let mut cur = self.get(STATE_OFFSET, SLOT_HEAD_BASE + slot) as usize;
        if cur == 0 {
            return 0;
        }
        self.set(STATE_OFFSET, SLOT_HEAD_BASE + slot, 0);
        let (ms, _, _, _) = self.layout();
        let meta = self.meta_base_at(ms);
        let free = self.get(STATE_OFFSET, FREE_LIST);
        let mut free_head = (free & 0xffff) as u16;
        let mut free_count = free >> 32;
        let mut freed = 0usize;
        while cur != 0 {
            let next = meta_next(unsafe { meta.add(cur).read() }) as usize;
            unsafe { meta.add(cur).write(pack_meta(OWNER_FREE, free_head)) };
            free_head = cur as u16;
            free_count += 1;
            freed += 1;
            cur = next;
        }
        self.set(STATE_OFFSET, FREE_LIST, (free_head as u64) | (free_count << 32));
        freed
    }
    /// PCID stage 3: the base pointer and entry capacity of slot `slot`'s saved code TLB (after its root save page);
    /// `None` with one slot.
    pub fn code_save(&self, slot: usize) -> Option<(*mut u64, usize)> {
        (self.slots() > 1 && slot < self.slots()).then(|| {
            let cap = if self.sub_pool_size() >= CODE_SAVE_LARGE_THRESHOLD {
                CODE_SAVE_LARGE_CAP
            } else {
                CODE_SAVE_SMALL_CAP
            };
            (
                self.window
                    .wrapping_add(POOL_OFFSET + (slot * self.save_pages() + 1) * 4096)
                    .cast(),
                cap,
            )
        })
    }
    /// Whether the current slot cannot allocate another table page (either it hit its per-slot test limit,
    /// or the elastic shared pool is exhausted; K slots only).
    pub fn current_full(&self) -> bool {
        self.slots() > 1 && (self.count(BOTTOM) >= self.slot_table_limit() || self.shared_free_pages() == 0)
    }
    /// Reclaims inactive slots in LRU order (least recently used first) until the elastic shared pool has at
    /// least `min_pages` free pages or no inactive slot holds any pages. Returns `(dropped_mask, ready)` where
    /// `dropped_mask` has a bit per evicted inactive slot and `ready` is true iff the current slot can now
    /// allocate at least `min_pages` pages without exceeding its per-slot test cap.
    ///
    /// Under `dedicated_roots()`, clearing an inactive slot's roots and setting `SLOT_PCID = 0` defers
    /// `tlbi aside1` until the slot is reused: the inactive slot's per-slot ASIDs are not loaded in
    /// `TTBR0`/`TTBR1`, and `SLOT_PCID == 0` forces its next [`Space::switch`] through `Switch::New`
    /// (`retained = false`), which invalidates the slot's ASIDs before any access can run under them.
    pub fn reclaim_inactive_for_capacity(&mut self, min_pages: usize) -> (u64, bool) {
        let k = self.slots();
        if k <= 1 || self.count(BOTTOM) >= self.slot_table_limit() {
            return (0, false);
        }
        let current = self.current_slot();
        let mut dropped = 0u64;
        while self.shared_free_pages() < min_pages {
            let victim = (0..k)
                .filter(|&s| s != current && self.get(STATE_OFFSET, SLOT_HEAD_BASE + s) != 0)
                .min_by_key(|&s| self.record(s, SLOT_USED));
            let Some(slot) = victim else { break };
            if self.tlb.dedicated_roots() {
                self.empty_slot_roots(slot);
            }
            self.drop_record(slot);
            dropped |= 1 << slot;
        }
        let ready = self.shared_free_pages() >= min_pages && self.count(BOTTOM) < self.slot_table_limit();
        (dropped, ready)
    }
    /// A zeroed table page from the pool: from its top for the kept half, else from the current slot's
    /// elastic shared pool (or bottom in single-slot mode).
    fn allocate(&mut self, kept: bool) -> Result<usize, Error> {
        let (bottom, top) = (self.count(BOTTOM), self.count(TOP));
        if self.slots() == 1 {
            if bottom.saturating_add(top) >= self.pool_pages {
                return Err(Error::Capacity);
            }
            let (table, end, used) = match kept {
                true => (POOL_OFFSET + (self.pool_pages - 1 - top) * 4096, TOP, top),
                false => (POOL_OFFSET + bottom * 4096, BOTTOM, bottom),
            };
            self.tlb.zero_table(self.slot(table, 0));
            self.set(STATE_OFFSET, end, used as u64 + 1);
            return Ok(table);
        }
        if kept {
            if top >= self.kept_pages() {
                return Err(Error::Capacity);
            }
            let table = POOL_OFFSET + (self.pool_pages - 1 - top) * 4096;
            self.tlb.zero_table(self.slot(table, 0));
            self.set(STATE_OFFSET, TOP, top as u64 + 1);
            return Ok(table);
        }
        let (ms, ss, se, limit) = self.layout();
        if bottom >= limit {
            return Err(Error::Capacity);
        }
        let meta = self.meta_base_at(ms);
        let free = self.get(STATE_OFFSET, FREE_LIST);
        let free_head = (free & 0xffff) as usize;
        let page = if free_head != 0 {
            let next = meta_next(unsafe { meta.add(free_head).read() }) as u64;
            let free_count = (free >> 32).saturating_sub(1);
            self.set(STATE_OFFSET, FREE_LIST, next | (free_count << 32));
            free_head
        } else {
            let bump = (self.get(STATE_OFFSET, SHARED_BUMP) as usize).max(ss);
            if bump >= se {
                return Err(Error::Capacity);
            }
            self.set(STATE_OFFSET, SHARED_BUMP, bump as u64 + 1);
            bump
        };
        let slot = self.current_slot();
        let old_head = self.get(STATE_OFFSET, SLOT_HEAD_BASE + slot) as u16;
        unsafe { meta.add(page).write(pack_meta(slot as u8, old_head)) };
        self.set(STATE_OFFSET, SLOT_HEAD_BASE + slot, page as u64);
        let table = POOL_OFFSET + page * 4096;
        self.tlb.zero_table(self.slot(table, 0));
        self.set(STATE_OFFSET, BOTTOM, bottom as u64 + 1);
        Ok(table)
    }
    fn active_root(&self, root: usize) -> usize {
        if self.tlb.dedicated_roots() {
            bank_root(self.current_slot(), root)
        } else {
            root
        }
    }
    fn root(&self, va: u64) -> Result<usize, Error> {
        let [lower, upper] = ROOTS[self.user as usize];
        if va >> 47 == 0 {
            Ok(self.active_root(lower))
        } else if va >= HIGH_BASE && self.upper {
            Ok(self.active_root(upper))
        } else {
            Err(Error::Noncanonical)
        }
    }
    /// Guest halves of both spaces as (root, L0 indices); the private region
    /// (lower index 256) and the non-canonical gap are never included.
    fn halves(&self) -> impl Iterator<Item = (usize, core::ops::Range<usize>)> + use<M> {
        let upper = self.upper;
        ROOTS.into_iter().flat_map(move |[lower, high]| {
            [(lower, 0..256), (high, 256..512)]
                .into_iter()
                .take(if upper { 2 } else { 1 })
        })
    }
    /// Whether `offset` is an allocated pool table page (owned by the current slot, or the kept half's top).
    fn allocated(&self, offset: usize) -> bool {
        let Some(page) = offset.checked_sub(POOL_OFFSET).map(|o| o / 4096) else {
            return false;
        };
        if page < self.pool_pages
            && self
                .pool_pages
                .checked_sub(self.count(TOP))
                .is_some_and(|first| page >= first)
        {
            return true;
        }
        if self.slots() == 1 {
            return page < self.count(BOTTOM);
        }
        let (ms, ss, _, _) = self.layout();
        let bump = (self.get(STATE_OFFSET, SHARED_BUMP) as usize).max(ss);
        page >= ss
            && page < bump
            && meta_owner(unsafe { self.meta_base_at(ms).add(page).read() }) == self.current_slot() as u8
    }
    /// Fast hoisted descriptor check for [`Self::leaf_with_l2`]: avoids repeated volatile state reads across levels.
    #[inline(always)]
    fn next_hoisted(
        &self,
        descriptor: u64,
        slots: usize,
        current: u8,
        kept_first: usize,
        bottom: usize,
        ss: usize,
        bump: usize,
        meta: *const u32,
    ) -> Result<Option<usize>, Error> {
        if descriptor & 1 == 0 {
            return Ok(None);
        }
        let offset = (descriptor & OUTPUT).wrapping_sub(self.ipa) as usize;
        let in_pool = offset.checked_sub(POOL_OFFSET).is_some_and(|o| {
            let page = o / 4096;
            if page < self.pool_pages && page >= kept_first {
                return true;
            }
            if slots == 1 {
                page < bottom
            } else {
                page >= ss && page < bump && meta_owner(unsafe { meta.add(page).read() }) == current
            }
        });
        let table = in_pool
            || (!self.user && LOWER_TABLES.contains(&offset))
            || (!self.user && self.upper && UPPER_TABLES.contains(&offset));
        if descriptor & 3 != TABLE || !table {
            return Err(Error::Corrupt);
        }
        Ok(Some(offset))
    }
    /// The table a descriptor links to, `None` when invalid. Only shadow
    /// table pages qualify, so a corrupt link never reaches private pages.
    fn next(&self, descriptor: u64) -> Result<Option<usize>, Error> {
        if descriptor & 1 == 0 {
            return Ok(None);
        }
        let offset = (descriptor & OUTPUT).wrapping_sub(self.ipa) as usize;
        // The host pre-links its windows in the supervisor space only.
        let table = (!self.user && LOWER_TABLES.contains(&offset))
            || (!self.user && self.upper && UPPER_TABLES.contains(&offset))
            || self.allocated(offset);
        if descriptor & 3 != TABLE || !table {
            return Err(Error::Corrupt);
        }
        Ok(Some(offset))
    }
    /// `(l2_table, l2_index, leaf_table, leaf_index)` of `va`'s leaf entry; allocates missing tables when asked.
    fn leaf_with_l2(&mut self, va: u64, allocate: bool) -> Result<Option<(usize, usize, usize, usize)>, Error> {
        let mut table = self.root(va)?;
        let (mut l2_table, mut l2_index) = (0usize, 0usize);
        let slots = self.slots();
        let current = (self.get(STATE_OFFSET, CURRENT) as usize).min(slots - 1) as u8;
        let kept_first = self.pool_pages.checked_sub(self.count(TOP)).unwrap_or(usize::MAX);
        let (bottom, ss, bump, meta) = if slots == 1 {
            (self.count(BOTTOM), 0, 0, core::ptr::null())
        } else {
            let (ms, ss, _, _) = self.layout();
            let bump = (self.get(STATE_OFFSET, SHARED_BUMP) as usize).max(ss);
            (0, ss, bump, self.meta_base_at(ms) as *const u32)
        };
        for level in 0..3 {
            let index = ((va >> (39 - 9 * level)) & 511) as usize;
            if level == 2 {
                (l2_table, l2_index) = (table, index);
            }
            table = match self.next_hoisted(
                self.get(table, index),
                slots,
                current,
                kept_first,
                bottom,
                ss,
                bump,
                meta,
            )? {
                Some(next) => next,
                None if allocate => {
                    let next = self.allocate(self.kept(va))?;
                    // The zeroed table is complete before the walker can reach it.
                    self.tlb.publish();
                    self.set(table, index, (self.ipa + next as u64) | TABLE);
                    // The compat root's copy of a user level-1 entry below 4 GiB ([`COMPAT_L1`]).
                    if self.user && level == 1 && va >> 32 == 0 {
                        self.set(self.active_root(COMPAT_L1), index, (self.ipa + next as u64) | TABLE);
                    }
                    next
                }
                None => return Ok(None),
            };
        }
        Ok(Some((l2_table, l2_index, table, ((va >> 12) & 511) as usize)))
    }
    /// `(table, index)` of `va`'s leaf entry; allocates missing tables when asked.
    fn leaf(&mut self, va: u64, allocate: bool) -> Result<Option<(usize, usize)>, Error> {
        Ok(self.leaf_with_l2(va, allocate)?.map(|(_, _, t, i)| (t, i)))
    }

    /// Map guest linear page `va` to native page `target` (an IPA). A changed
    /// valid entry is broken first: store 0, invalidate `va`, then store the
    /// new entry (break-before-make); this covers read-only → writable.
    pub fn map(&mut self, va: u64, target: u64, writable: bool) -> Result<(), Error> {
        self.install(va, target, writable, false, false)
    }
    /// [`Space::map`] of a global translation (its leaf's G with CR4.PGE): in the kept half it survives a CR3 load.
    pub fn map_global(&mut self, va: u64, target: u64, writable: bool) -> Result<(), Error> {
        self.install(va, target, writable, true, false)
    }
    /// Maps `va` to `target` with explicit guest-leaf size (`large`: true for 2 MiB guest leaves).
    pub fn map_sized(&mut self, va: u64, target: u64, writable: bool, global: bool, large: bool) -> Result<(), Error> {
        self.install(va, target, writable, global, large)
    }
    /// Maps `va` to `target` and returns `(old_descriptor, new_descriptor)`.
    pub fn map_returning(&mut self, va: u64, target: u64, writable: bool, global: bool) -> Result<(u64, u64), Error> {
        self.install_returning(va, target, writable, global, false)
    }
    /// Maps `va` to `target` with explicit guest-leaf size and returns `(old_descriptor, new_descriptor)`.
    pub fn map_returning_sized(
        &mut self,
        va: u64,
        target: u64,
        writable: bool,
        global: bool,
        large: bool,
    ) -> Result<(u64, u64), Error> {
        self.install_returning(va, target, writable, global, large)
    }
    fn install(&mut self, va: u64, target: u64, writable: bool, global: bool, large: bool) -> Result<(), Error> {
        self.install_returning(va, target, writable, global, large).map(|_| ())
    }
    fn install_returning(
        &mut self,
        va: u64,
        target: u64,
        writable: bool,
        global: bool,
        large: bool,
    ) -> Result<(u64, u64), Error> {
        if va & 4095 != 0 || target & !OUTPUT != 0 {
            return Err(Error::Misaligned);
        }
        // Any page of the owner's window, text block or pool reservation (its tables, state and pool among them).
        if (target.wrapping_sub(self.ipa) as usize) < OWN_END {
            return Err(Error::Private);
        }
        let (l2_table, l2_index, table, index) = self.leaf_with_l2(va, true)?.ok_or(Error::Corrupt)?;
        if large {
            let l2 = self.get(l2_table, l2_index);
            if l2 & LARGE_TABLE == 0 {
                self.set(l2_table, l2_index, l2 | LARGE_TABLE);
            }
        }
        if global && !self.kept(va) {
            self.mark_global(va);
        }
        // Before the entry: a CR3 load that sees the entry sees the list too (one CPU, program order).
        if !global && self.kept(va) && self.get(STATE_OFFSET, NOT_ALL_GLOBAL) == 0 {
            let n = self.get(STATE_OFFSET, LISTED) as usize;
            if !(0..n).any(|i| self.get(STATE_OFFSET, LIST + i) == va) {
                if n < self.list_max() {
                    self.set(STATE_OFFSET, LIST + n, va);
                    self.set(STATE_OFFSET, LISTED, n as u64 + 1);
                } else {
                    self.set(STATE_OFFSET, NOT_ALL_GLOBAL, 1);
                }
            }
        }
        let new = target | PAGE | NOT_GLOBAL | if writable { 0 } else { READ_ONLY };
        let old = self.get(table, index);
        if old == new {
            return Ok((old, new));
        }
        self.record_sup_lower(va);
        if old & 1 != 0 {
            self.set(table, index, 0);
            self.tlb.invalidate(va);
        }
        self.set(table, index, new);
        self.tlb.publish();
        Ok((old, new))
    }
    /// Records a supervisor lower-half leaf VA (`va < 2^47`) in the current slot's unused save page.
    /// Up to [`SUP_LOWER_MAX`] VAs stay on the shared supervisor ASID; exceeding that promotes the
    /// slot to its dedicated per-slot supervisor ASID so subsequent CR3 switches need zero `TLBI`s.
    fn record_sup_lower(&mut self, va: u64) {
        if !self.tlb.dedicated_roots() || self.user || va >> 47 != 0 || self.slots() <= 1 {
            return;
        }
        let slot = self.current_slot();
        let page = self.save_page(slot);
        let n = self.get(page, 0);
        if n == u64::MAX {
            return;
        }
        let n = n as usize;
        for i in 0..n {
            if self.get(page, 1 + i) == va {
                return;
            }
        }
        if n < SUP_LOWER_MAX {
            self.set(page, 1 + n, va);
            self.set(page, 0, (n + 1) as u64);
        } else {
            let mut old = [0u64; SUP_LOWER_MAX];
            for i in 0..SUP_LOWER_MAX {
                old[i] = self.get(page, 1 + i);
            }
            self.set(page, 0, u64::MAX);
            let mask = self.get(STATE_OFFSET, OWN_SUP_MASK) | (1u64 << slot);
            self.set(STATE_OFFSET, OWN_SUP_MASK, mask);
            let has_ng_upper =
                self.get(STATE_OFFSET, LISTED) != 0 || self.get(STATE_OFFSET, NOT_ALL_GLOBAL) != 0;
            self.tlb.promote_slot_sup(slot, &old, has_ng_upper);
        }
    }
    /// Remove `va`'s shadow, if any, and invalidate it.
    pub fn unmap(&mut self, va: u64) -> Result<(), Error> {
        if let Some((table, index)) = self.leaf(va & !4095, false)? {
            if self.get(table, index) & 1 != 0 {
                self.set(table, index, 0);
                self.tlb.invalidate(va & !4095);
            }
        }
        Ok(())
    }
    /// Removes the shadow(s) covering `va` for an x86 `INVLPG`: when the 2 MiB leaf table holds
    /// only 4 KiB guest shadows (`LARGE_TABLE` clear on the L2 descriptor), clears only the single
    /// 4 KiB page `va`; otherwise clears the entire 2 MiB leaf table and resets `LARGE_TABLE`.
    pub fn unmap_invlpg(&mut self, va: u64) -> Result<(), Error> {
        let Some((l2_table, l2_index, table, index)) = self.leaf_with_l2(va & !4095, false)? else {
            return Ok(());
        };
        let l2 = self.get(l2_table, l2_index);
        if l2 & LARGE_TABLE == 0 {
            if self.get(table, index) & 1 != 0 {
                self.set(table, index, 0);
                self.tlb.invalidate(va & !4095);
            }
            return Ok(());
        }
        let start = va & !0x1f_ffff;
        let mut cleared = [0u64; 8];
        for i in 0..512 {
            if self.get(table, i) & 1 != 0 {
                self.set(table, i, 0);
                cleared[i / 64] |= 1 << (i % 64);
            }
        }
        self.set(l2_table, l2_index, l2 & !LARGE_TABLE);
        if cleared != [0; 8] {
            self.tlb.invalidate_many(start, &cleared);
        } else {
            self.tlb.publish();
        }
        Ok(())
    }
    /// Removes every shadow of the 2 MiB-aligned range holding `va` (its leaf table's entries: one walk) and invalidates
    /// them, every entry cleared before one batch of invalidations ([`Maintenance::invalidate_many`]).
    pub fn unmap_large(&mut self, va: u64) -> Result<(), Error> {
        let start = va & !0x1f_ffff;
        if let Some((table, _)) = self.leaf(start, false)? {
            let mut cleared = [0u64; 8];
            for index in 0..512 {
                if self.get(table, index) & 1 != 0 {
                    self.set(table, index, 0);
                    cleared[index / 64] |= 1 << (index % 64);
                }
            }
            if cleared != [0; 8] {
                self.tlb.invalidate_many(start, &cleared);
            }
        }
        Ok(())
    }
    /// Fault-around plan 3.2: the slots of `range` (leaf indices) in the leaf table of the 2 MiB region holding `region`
    /// that hold a valid descriptor (bit `i % 64` of word `i / 64` for index `i`), `None` when the region has no leaf table.
    pub fn valid_slots(&mut self, region: u64, range: core::ops::Range<usize>) -> Result<Option<[u64; 8]>, Error> {
        Ok(self.valid_table(region, range)?.map(|(_, v)| v))
    }
    /// Same as [`Self::valid_slots`], also returning the leaf table's window offset for a subsequent [`Self::fill_in`].
    pub fn valid_table(&mut self, region: u64, range: core::ops::Range<usize>) -> Result<Option<(usize, [u64; 8])>, Error> {
        let Some((table, _)) = self.leaf(region & !0x1f_ffff, false)? else {
            return Ok(None);
        };
        let mut valid = [0u64; 8];
        for index in range.start.min(512)..range.end.min(512) {
            if self.get(table, index) & 1 != 0 {
                valid[index / 64] |= 1 << (index % 64);
            }
        }
        Ok(Some((table, valid)))
    }
    /// Fault-around plan 3.4: installs the neighbour shadows `entries` in the leaf table of the 2 MiB region holding
    /// `region`, which a demand install has just made (the fill never allocates: no table, nothing written). Only empty
    /// slots are written (no entry is replaced, so no break-before-make and no TLB invalidation: an invalid descriptor is
    /// never cached), then one publish for the batch. Refused (left unwritten): a non-global entry in the kept half (a CR3
    /// load would have to remove it, and the fill lists nothing, so the kept-half invariant is the install's alone), a
    /// private target (any page below [`OWN_END`] of the owner's block), a misaligned target, an index past the table.
    /// Each entry's `written` says whether it was installed; returns how many were.
    pub fn fill(&mut self, region: u64, entries: &mut [Fill]) -> Result<usize, Error> {
        let start = region & !0x1f_ffff;
        let Some((table, _)) = self.leaf(start, false)? else {
            entries.iter_mut().for_each(|e| e.written = false);
            return Ok(0);
        };
        Ok(self.fill_in(table, start, entries))
    }
    /// Same as [`Self::fill`], writing directly into the leaf table offset `table` returned by [`Self::valid_table`].
    pub fn fill_in(&mut self, table: usize, region: u64, entries: &mut [Fill]) -> usize {
        let start = region & !0x1f_ffff;
        let kept = self.kept(start);
        let mut written = 0;
        for e in entries.iter_mut() {
            let index = e.index as usize;
            e.written = index < 512
                && e.target & !OUTPUT == 0
                && !(kept && !e.global)
                && (e.target.wrapping_sub(self.ipa) as usize) >= OWN_END
                && self.get(table, index) & 1 == 0;
            if e.written {
                if e.global && !kept {
                    self.mark_global(start);
                }
                self.record_sup_lower(start + 4096 * index as u64);
                self.set(table, index, e.target | PAGE | NOT_GLOBAL | if e.writable { 0 } else { READ_ONLY });
                written += 1;
            }
        }
        if written != 0 {
            self.tlb.publish();
        }
        written
    }
    /// The leaf descriptor shadowing `va` (0 when none).
    pub fn descriptor(&mut self, va: u64) -> u64 {
        match self.leaf(va & !4095, false) {
            Ok(Some((table, index))) => self.get(table, index),
            _ => 0,
        }
    }
    /// Evict everything in both spaces: unlink every guest half and return the
    /// pool. Tables the host pre-linked are dropped too; later maps allocate
    /// from the pool.
    /// Every shadow goes; the current slot, emptied, holds PCID `pcid`'s from now on (its record says so): the
    /// caller's current PCID, so that after every reset the current slot's label is the current PCID (a slot never
    /// holds shadows under another PCID's label).
    pub fn reset(&mut self, pcid: u64) {
        self.reset_labelled(pcid + 1);
    }
    fn reset_labelled(&mut self, label: u64) {
        if self.tlb.dedicated_roots() {
            for slot in 0..SLOTS_MAX {
                self.empty_slot_roots(slot);
            }
            if self.upper {
                for index in 256..512 {
                    self.set(UPPER_ROOT, index, 0);
                }
            }
        } else {
            for (root, indices) in self.halves() {
                for index in indices {
                    self.set(root, index, 0);
                }
            }
            self.unlink_compat();
        }
        for word in [BOTTOM, TOP, NOT_ALL_GLOBAL, LISTED, GLOBALS, OWN_SUP_MASK, FREE_LIST] {
            self.set(STATE_OFFSET, word, 0);
        }
        self.cache_layout();
        self.set(STATE_OFFSET, SHARED_BUMP, self.shared_start() as u64);
        // Every slot's tables return with the pool in O(1): zero heads before `drop_record` so it does no walk.
        let current = self.current_slot();
        for slot in 0..SLOTS_MAX {
            self.set(STATE_OFFSET, SLOT_HEAD_BASE + slot, 0);
            self.drop_record(slot);
        }
        self.set_record(current, SLOT_PCID, label);
        self.tlb.invalidate_all();
    }
    /// A CR3 load (no PCID): every shadow goes but the kept half's while it holds global translations only (else
    /// everything goes, [`Space::reset`]); the bottom of the pool returns. Whether everything went.
    pub fn reset_cr3(&mut self) -> bool {
        let label = self.record(self.current_slot(), SLOT_PCID);
        if self.get(STATE_OFFSET, NOT_ALL_GLOBAL) != 0 || !self.upper {
            self.reset_labelled(label);
            return true;
        }
        // The kept half's non-global shadows go (the invalidation below covers them); its global ones stay.
        for i in 0..self.get(STATE_OFFSET, LISTED) as usize {
            match self.leaf(self.get(STATE_OFFSET, LIST + i), false) {
                Ok(Some((table, index))) => self.set(table, index, 0),
                Ok(None) => {}
                Err(_) => {
                    self.reset_labelled(label);
                    return true;
                }
            }
        }
        self.set(STATE_OFFSET, LISTED, 0);
        self.empty_current();
        self.tlb.invalidate_all();
        false
    }
    /// The compat root's copies go with the user root's entries: the tables they link return to the pool.
    fn unlink_compat(&mut self) {
        let compat_l1 = self.active_root(COMPAT_L1);
        for index in 0..COMPAT_GIBS {
            self.set(compat_l1, index, 0);
        }
    }
    /// Empties slot `slot`'s dedicated guest halves and compat level-1 copies.
    fn empty_slot_roots(&mut self, slot: usize) {
        for (root, indices) in SLOT_ROOTS {
            let root = bank_root(slot, root);
            for index in indices {
                self.set(root, index, 0);
            }
        }
        let compat_l1 = bank_root(slot, COMPAT_L1);
        for index in 0..COMPAT_GIBS {
            self.set(compat_l1, index, 0);
        }
        let mask = self.get(STATE_OFFSET, OWN_SUP_MASK) & !(1u64 << slot);
        self.set(STATE_OFFSET, OWN_SUP_MASK, mask);
        if self.slots() > 1 && slot < self.slots() {
            self.set(self.save_page(slot), 0, 0);
        }
    }

    // ---- PCID stage 2: slots (docs/restructure/pcid-design.md section 2, one-ASID form) ----------------------------
    fn record(&self, slot: usize, word: usize) -> u64 {
        self.get(STATE_OFFSET, SLOT_BASE + slot * SLOT_WORDS + word)
    }
    fn set_record(&self, slot: usize, word: usize, value: u64) {
        self.set(STATE_OFFSET, SLOT_BASE + slot * SLOT_WORDS + word, value)
    }
    /// Forgets slot `slot`: no PCID, no tables (its pages return to the shared free list), nothing saved.
    fn drop_record(&mut self, slot: usize) {
        self.free_slot_pages(slot);
        for word in [SLOT_PCID, SLOT_USED, SLOT_COUNT, SLOT_GLOBALS] {
            self.set_record(slot, word, 0);
        }
        self.set_record(slot, SLOT_NSAVED, u64::MAX);
    }
    /// PCID check mode: every valid 4 KiB leaf the current slot's roots reach (the guest halves a slot saves, not the
    /// kept half): its linear address and descriptor.
    pub fn slot_leaves(&mut self, mut f: impl FnMut(u64, u64)) {
        for (root, indices) in SLOT_ROOTS {
            let root = self.active_root(root);
            for i0 in indices {
                let Ok(Some(t1)) = self.next(self.get(root, i0)) else { continue };
                for i1 in 0..512 {
                    let Ok(Some(t2)) = self.next(self.get(t1, i1)) else { continue };
                    for i2 in 0..512 {
                        let Ok(Some(t3)) = self.next(self.get(t2, i2)) else { continue };
                        for i3 in 0..512 {
                            let d = self.get(t3, i3);
                            if d & 1 != 0 {
                                let va = (i0 as u64) << 39 | (i1 as u64) << 30 | (i2 as u64) << 21 | (i3 as u64) << 12;
                                f(if i0 >= 256 { va | 0xffff_0000_0000_0000 } else { va }, d);
                            }
                        }
                    }
                }
            }
        }
    }
    /// PCID check mode: the current slot's label (its PCID + 1; 0 none).
    pub fn current_label(&self) -> u64 {
        self.record(self.current_slot(), SLOT_PCID)
    }
    /// Finds a retained slot holding `pcid` whose saved tables were not discarded and that a CR3 load can reuse
    /// (`keep = true`), without modifying any slot state.
    pub fn find_slot(&self, pcid: u64) -> Option<usize> {
        if self.get(STATE_OFFSET, NOT_ALL_GLOBAL) != 0 || !self.upper || self.slots() <= 1 {
            return None;
        }
        let current = self.current_slot();
        if self.record(current, SLOT_PCID) == pcid + 1 {
            return Some(current);
        }
        (0..self.slots()).find(|&s| {
            s != current && self.record(s, SLOT_PCID) == pcid + 1 && self.record(s, SLOT_NSAVED) != u64::MAX
        })
    }
    /// The resident's start-up (and every INIT's, through [`Space::reset`]'s caller): `k` slots (clamped to
    /// 1..=[`SLOTS_MAX`]; 1 is the layout before PCID), none holding a PCID, slot 0 current, everything reset.
    /// A pool too small for K sub-pools of 64 pages each gets one.
    pub fn init_slots(&mut self, k: usize) {
        let old = self.current_slot();
        let k = if self.pool_pages * 3 / 4 / k.clamp(1, SLOTS_MAX) < 64 { 1 } else { k.clamp(1, SLOTS_MAX) };
        self.set(STATE_OFFSET, SLOTS, k as u64);
        self.set(STATE_OFFSET, CURRENT, 0);
        self.set(STATE_OFFSET, CLOCK, 0);
        let old_own = (self.get(STATE_OFFSET, OWN_SUP_MASK) >> old) & 1 != 0;
        self.reset(0);
        if self.tlb.dedicated_roots() && (old != 0 || old_own) {
            self.tlb.finish_switch(old, 0, true, old_own, false, false, &[]);
        }
    }
    /// A filter bit for `va`'s 2 MiB region: a slot holds (or may hold) a global translation there, outside the kept half
    /// (which every slot shares). Callers with a translation whose G they do not know (an all-ones or ROM shadow) mark it.
    pub fn mark_global(&mut self, va: u64) {
        if self.kept(va) {
            return;
        }
        let g = self.get(STATE_OFFSET, GLOBALS);
        self.set(STATE_OFFSET, GLOBALS, g | 1 << ((va >> 21) & 63));
    }
    /// PCID stage 3: the current slot's filter gains the regions `mask` (bits as [`mark_global`]'s).
    pub fn mark_globals(&mut self, mask: u64) {
        let g = self.get(STATE_OFFSET, GLOBALS);
        self.set(STATE_OFFSET, GLOBALS, g | mask);
    }
    /// Design 2.7: an INVLPG (or #PF, INVPCID type 0) of `va`'s region: every waiting slot whose filter
    /// ([`SLOT_GLOBALS`]) says it may hold a global translation there is dropped (their tables are walked by nothing).
    /// The current slot's own are the caller's unmap. The slots dropped (bit per slot).
    pub fn drop_globals_elsewhere(&mut self, va: u64) -> u64 {
        let bit = 1u64 << ((va >> 21) & 63);
        let current = self.current_slot();
        let mut dropped = 0;
        for slot in (0..self.slots()).filter(|&s| s != current) {
            if self.record(slot, SLOT_PCID) != 0 && self.record(slot, SLOT_GLOBALS) & bit != 0 {
                if self.tlb.dedicated_roots() {
                    self.empty_slot_roots(slot);
                }
                self.drop_record(slot);
                dropped |= 1 << slot;
            }
        }
        dropped
    }
    /// Drops the slot holding PCID `pcid` if it is not current (INVPCID types 0 and 1 naming it, a writable shadow of a
    /// frame turned code found in it): its tables return, nothing of it is walked. The slots dropped (bit per slot).
    pub fn drop_pcid(&mut self, pcid: u64) -> u64 {
        let current = self.current_slot();
        match (0..self.slots()).find(|&s| s != current && self.record(s, SLOT_PCID) == pcid + 1) {
            Some(slot) => {
                if self.tlb.dedicated_roots() {
                    self.empty_slot_roots(slot);
                }
                self.drop_record(slot);
                1 << slot
            }
            None => 0,
        }
    }
    /// Drops slot `slot` if it is not current. Whether it held anything.
    pub fn drop_slot(&mut self, slot: usize) -> bool {
        if slot >= self.slots() || slot == self.current_slot() || self.record(slot, SLOT_PCID) == 0 {
            return false;
        }
        if self.tlb.dedicated_roots() {
            self.empty_slot_roots(slot);
        }
        self.drop_record(slot);
        true
    }
    /// Every slot but the current one dropped (INVPCID type 3). The slots dropped.
    pub fn drop_others(&mut self) -> u64 {
        let current = self.current_slot();
        let mut dropped = 0;
        for slot in (0..self.slots()).filter(|&s| s != current) {
            if self.record(slot, SLOT_PCID) != 0 {
                if self.tlb.dedicated_roots() {
                    self.empty_slot_roots(slot);
                }
                self.drop_record(slot);
                dropped |= 1 << slot;
            }
        }
        dropped
    }
    /// Clears the current slot's active roots, compat copies, `BOTTOM` and `GLOBALS` without freeing its
    /// owned shared-pool pages (used when saving a slot to inactive in non-dedicated mode).
    fn clear_current_roots(&mut self) {
        if self.tlb.dedicated_roots() {
            self.empty_slot_roots(self.current_slot());
        } else {
            for (root, indices) in SLOT_ROOTS {
                for index in indices {
                    self.set(root, index, 0);
                }
            }
            self.unlink_compat();
        }
        self.set(STATE_OFFSET, BOTTOM, 0);
        self.set(STATE_OFFSET, GLOBALS, 0);
    }
    /// The current slot's own tables go (its roots' guest entries, the compat copies, its owned pool pages),
    /// the kept half and the other slots stay; no TLB maintenance (the caller's).
    fn empty_current(&mut self) {
        self.clear_current_roots();
        self.free_slot_pages(self.current_slot());
    }
    /// The page of slot `slot`'s saved root entries (or supervisor-lower VA list in dedicated-roots mode).
    fn save_page(&self, slot: usize) -> usize {
        POOL_OFFSET + (slot * self.save_pages()) * 4096
    }
    /// Removes every shadow of the kept half (supervisor upper half) and the current slot while leaving every
    /// inactive slot's saved roots, sub-pool, and saved code TLB intact; the current slot, emptied, holds `pcid`.
    /// With one slot or without an upper half, falls back to [`Space::reset`]. Returns the current slot index.
    pub fn reset_current_and_kept(&mut self, pcid: u64) -> usize {
        let current = self.current_slot();
        if self.slots() <= 1 || !self.upper {
            self.reset(pcid);
            return current;
        }
        for index in 256..512 {
            self.set(UPPER_ROOT, index, 0);
        }
        for word in [TOP, NOT_ALL_GLOBAL, LISTED] {
            self.set(STATE_OFFSET, word, 0);
        }
        self.empty_current();
        self.set_record(current, SLOT_PCID, pcid + 1);
        self.set_record(current, SLOT_NSAVED, u64::MAX);
        self.tlb.invalidate_kept_and_slot(current);
        current
    }
    /// Capacity (design 2.2): the current slot's sub-pool is full: its own tables go (its PCID's entries, which a
    /// processor may drop at any time), the kept half and the other slots stay; the slot's ASIDs are invalidated. The
    /// slot emptied.
    pub fn empty_current_for_capacity(&mut self) -> usize {
        let slot = self.current_slot();
        self.empty_current();
        self.tlb.invalidate_slot(slot);
        slot
    }
    /// Moves the current slot's root entries (into its save page) and compat copies (into its record) and empties the
    /// roots; `false` (and the slot emptied instead) when it holds more than [`SLOT_SAVED_MAX`] root entries.
    fn save_current(&mut self) -> bool {
        let slot = self.current_slot();
        let page = self.save_page(slot);
        let mut n = 0;
        for (class, (root, indices)) in SLOT_ROOTS.into_iter().enumerate() {
            for index in indices {
                let d = self.get(root, index);
                if d == 0 {
                    continue;
                }
                if n == SLOT_SAVED_MAX {
                    self.empty_current();
                    self.set_record(slot, SLOT_NSAVED, u64::MAX);
                    self.set_record(slot, SLOT_COUNT, 0);
                    return false;
                }
                self.set(page, 2 * n, (class * 512 + index) as u64);
                self.set(page, 2 * n + 1, d);
                n += 1;
            }
        }
        for i in 0..COMPAT_GIBS {
            self.set_record(slot, SLOT_COMPAT + i, self.get(COMPAT_L1, i));
        }
        self.set_record(slot, SLOT_NSAVED, n as u64);
        self.set_record(slot, SLOT_COUNT, self.count(BOTTOM) as u64);
        self.set_record(slot, SLOT_GLOBALS, self.get(STATE_OFFSET, GLOBALS));
        self.clear_current_roots();
        true
    }
    /// Makes `slot` current with the tables its record holds (none when it saved none): its root entries and compat
    /// copies back, its sub-pool's count as `BOTTOM`. The roots are empty (the caller emptied or saved them).
    fn restore(&mut self, slot: usize) {
        self.set(STATE_OFFSET, CURRENT, slot as u64);
        let n = self.record(slot, SLOT_NSAVED);
        if n == u64::MAX {
            self.set(STATE_OFFSET, BOTTOM, 0);
            self.set(STATE_OFFSET, GLOBALS, 0);
            return;
        }
        self.set(STATE_OFFSET, GLOBALS, self.record(slot, SLOT_GLOBALS));
        self.set(STATE_OFFSET, BOTTOM, self.record(slot, SLOT_COUNT));
        let page = self.save_page(slot);
        for i in 0..(n as usize).min(SLOT_SAVED_MAX) {
            let key = self.get(page, 2 * i) as usize;
            let (root, _) = SLOT_ROOTS[(key / 512).min(2)];
            self.set(root, key % 512, self.get(page, 2 * i + 1));
        }
        for i in 0..COMPAT_GIBS {
            self.set(COMPAT_L1, i, self.record(slot, SLOT_COMPAT + i));
        }
        self.set_record(slot, SLOT_NSAVED, u64::MAX);
    }
    /// PCID stage 2: a CR3 load of PCID `pcid` (0 without PCIDE), `keep` when its entries may stay (bit 63 set): the
    /// kept half's non-global shadows go (as [`Space::reset_cr3`]); with `keep` and a slot holding `pcid` that slot
    /// becomes current with its tables, else `pcid`'s slot (or a free one, else the least recently used other) starts
    /// empty. The current slot's tables are saved when it changes, emptied when it is `pcid`'s and `keep` is not set.
    /// Every ASID of the vCPU is invalidated after (one-ASID slots: a slot not current is never cached), its stores
    /// complete first. One slot: every load empties it, as [`Space::reset_cr3`].
    pub fn switch(&mut self, pcid: u64, keep: bool) -> Switch {
        if self.get(STATE_OFFSET, NOT_ALL_GLOBAL) != 0 || !self.upper {
            // The current slot, emptied, is the incoming PCID's (else a later no-flush load of the outgoing PCID would
            // find this slot, the incoming PCID's shadows, as its own).
            self.reset(pcid);
            return Switch::Reset;
        }
        let dedicated = self.tlb.dedicated_roots();
        let current = self.current_slot();
        let listed = self.get(STATE_OFFSET, LISTED) as usize;
        let mut sup_vas = [0u64; 64];
        let mut sup_n = 0usize;
        let mut sup_flush_all = false;
        for i in 0..listed {
            let va = self.get(STATE_OFFSET, LIST + i);
            match self.leaf(va, false) {
                Ok(Some((table, index))) => {
                    if self.get(table, index) & 1 != 0 {
                        self.set(table, index, 0);
                        if dedicated {
                            if sup_n < sup_vas.len() {
                                sup_vas[sup_n] = va;
                                sup_n += 1;
                            } else {
                                sup_flush_all = true;
                            }
                        }
                    }
                }
                Ok(None) => {}
                Err(_) => {
                    self.reset(pcid);
                    return Switch::Reset;
                }
            }
        }
        self.set(STATE_OFFSET, LISTED, 0);
        let clock = self.get(STATE_OFFSET, CLOCK) + 1;
        self.set(STATE_OFFSET, CLOCK, clock);
        let k = self.slots();
        // Snapshot `current`'s outgoing supervisor ASID mode and lower-half VAs before `empty_current`.
        let old_own_sup = (self.get(STATE_OFFSET, OWN_SUP_MASK) >> current) & 1 != 0;
        let mut old_lower = [0u64; SUP_LOWER_MAX];
        let mut old_lower_n = 0usize;
        let mut old_lower_overflow = false;
        if dedicated && !old_own_sup {
            if k == 1 {
                old_lower_overflow = true;
            } else {
                let page = self.save_page(current);
                let n = self.get(page, 0);
                if n == u64::MAX || n as usize > SUP_LOWER_MAX {
                    old_lower_overflow = true;
                } else {
                    old_lower_n = n as usize;
                    for i in 0..old_lower_n {
                        old_lower[i] = self.get(page, 1 + i);
                    }
                }
            }
        }
        let mut out = Switch::Emptied { slot: current, dropped: 1 << current };
        let mut retained = false;
        let target = if k == 1 || self.record(current, SLOT_PCID) == pcid + 1 {
            if keep && k > 1 {
                out = Switch::Kept { slot: current };
                retained = true;
            } else {
                self.empty_current();
            }
            self.set_record(current, SLOT_PCID, pcid + 1);
            current
        } else if dedicated {
            // Dedicated per-slot roots: leave outgoing slot's roots intact, record its metadata only.
            self.set_record(current, SLOT_COUNT, self.count(BOTTOM) as u64);
            self.set_record(current, SLOT_GLOBALS, self.get(STATE_OFFSET, GLOBALS));
            self.set_record(current, SLOT_NSAVED, 0);
            self.set_record(current, SLOT_USED, clock);
            let held = (0..k).find(|&s| s != current && self.record(s, SLOT_PCID) == pcid + 1);
            let slot = match held {
                Some(s) if keep && self.record(s, SLOT_NSAVED) != u64::MAX => {
                    self.set(STATE_OFFSET, CURRENT, s as u64);
                    self.set(STATE_OFFSET, BOTTOM, self.record(s, SLOT_COUNT));
                    self.set(STATE_OFFSET, GLOBALS, self.record(s, SLOT_GLOBALS));
                    self.set_record(s, SLOT_NSAVED, u64::MAX);
                    out = Switch::Restored { slot: s, dropped: 0 };
                    retained = true;
                    s
                }
                Some(s) => {
                    self.empty_slot_roots(s);
                    self.drop_record(s);
                    self.set(STATE_OFFSET, CURRENT, s as u64);
                    self.set(STATE_OFFSET, BOTTOM, 0);
                    self.set(STATE_OFFSET, GLOBALS, 0);
                    out = Switch::Emptied { slot: s, dropped: 1 << s };
                    s
                }
                None => {
                    let free = (0..k).find(|&s| s != current && self.record(s, SLOT_PCID) == 0);
                    let s = free.unwrap_or_else(|| {
                        (0..k).filter(|&s| s != current).min_by_key(|&s| self.record(s, SLOT_USED)).unwrap()
                    });
                    let evicted = free.is_none();
                    self.empty_slot_roots(s);
                    self.drop_record(s);
                    self.set(STATE_OFFSET, CURRENT, s as u64);
                    self.set(STATE_OFFSET, BOTTOM, 0);
                    self.set(STATE_OFFSET, GLOBALS, 0);
                    out = Switch::New { slot: s, evicted, dropped: 1 << s };
                    s
                }
            };
            self.set_record(slot, SLOT_PCID, pcid + 1);
            slot
        } else {
            let mut dropped = 0;
            if !self.save_current() {
                dropped |= 1 << current;
            }
            self.set_record(current, SLOT_USED, clock);
            let held = (0..k).find(|&s| s != current && self.record(s, SLOT_PCID) == pcid + 1);
            let slot = match held {
                Some(s) if keep && self.record(s, SLOT_NSAVED) != u64::MAX => {
                    self.restore(s);
                    out = Switch::Restored { slot: s, dropped };
                    retained = true;
                    s
                }
                Some(s) => {
                    self.drop_record(s);
                    self.restore(s);
                    out = Switch::Emptied { slot: s, dropped: dropped | 1 << s };
                    s
                }
                None => {
                    let free = (0..k).find(|&s| s != current && self.record(s, SLOT_PCID) == 0);
                    let s = free.unwrap_or_else(|| {
                        (0..k).filter(|&s| s != current).min_by_key(|&s| self.record(s, SLOT_USED)).unwrap()
                    });
                    let evicted = free.is_none();
                    self.drop_record(s);
                    self.restore(s);
                    out = Switch::New { slot: s, evicted, dropped: dropped | 1 << s };
                    s
                }
            };
            self.set_record(slot, SLOT_PCID, pcid + 1);
            slot
        };
        self.set_record(target, SLOT_USED, clock);
        if dedicated {
            // Leaving `current` (or emptying it in place): when `current` ran on the shared supervisor
            // ASID, its lower-half VAs must be invalidated so `target` cannot hit them. Promoted slots
            // have their own supervisor ASID so their lower-half entries need no flush on switch!
            if !old_own_sup && (target != current || !retained) {
                if old_lower_overflow {
                    sup_flush_all = true;
                } else {
                    for &va in &old_lower[..old_lower_n] {
                        if sup_n < sup_vas.len() {
                            sup_vas[sup_n] = va;
                            sup_n += 1;
                        } else {
                            sup_flush_all = true;
                            break;
                        }
                    }
                }
            }
            let new_own_sup = (self.get(STATE_OFFSET, OWN_SUP_MASK) >> target) & 1 != 0;
            self.tlb.finish_switch(
                current,
                target,
                retained,
                old_own_sup,
                new_own_sup,
                sup_flush_all,
                &sup_vas[..sup_n],
            );
        } else {
            self.tlb.invalidate_all();
        }
        out
    }
}

/// What [`Space::switch`] did. `dropped`: the slots whose shadows went (bit per slot), for the writable-shadow map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Switch {
    /// Everything went (the kept half could not be kept): [`Space::reset`].
    Reset,
    /// The PCID's slot is current and kept its tables (bit 63 set).
    Kept { slot: usize },
    /// Another slot holding the PCID became current with its tables.
    Restored { slot: usize, dropped: u64 },
    /// The PCID's slot is current, emptied (bit 63 clear, or nothing saved).
    Emptied { slot: usize, dropped: u64 },
    /// A slot for a PCID no slot held: a free one, or (`evicted`) the least recently used other's, emptied.
    New { slot: usize, evicted: bool, dropped: u64 },
}
impl Switch {
    /// The slots whose shadows went.
    pub fn dropped(&self) -> u64 {
        match *self {
            Switch::Reset => u64::MAX,
            Switch::Kept { .. } => 0,
            Switch::Restored { dropped, .. } | Switch::Emptied { dropped, .. } | Switch::New { dropped, .. } => dropped,
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::{vec, vec::Vec};

    /// Maintenance calls in order; `invalidate` also records the watched
    /// entry's value at that moment.
    #[derive(Default, Debug, PartialEq)]
    struct Log(Vec<u64>, Option<*const u64>);
    const ALL: u64 = u64::MAX;
    const PUBLISH: u64 = 1;
    impl Maintenance for Log {
        fn publish(&mut self) {
            self.0.push(PUBLISH);
        }
        fn invalidate(&mut self, va: u64) {
            self.0.push(va);
            if let Some(entry) = self.1 {
                self.0.push(unsafe { entry.read() });
            }
        }
        fn invalidate_all(&mut self) {
            self.0.push(ALL);
        }
        fn invalidate_many(&mut self, base: u64, pages: &[u64; 8]) {
            for i in 0..512 {
                if pages[i / 64] >> (i % 64) & 1 != 0 {
                    self.0.push(base + 4096 * i as u64);
                }
            }
            self.0.push(MANY);
        }
    }
    /// The end of one [`Maintenance::invalidate_many`] batch.
    const MANY: u64 = 2;
    const IPA: u64 = 0x4010_0000;
    /// Every shadow leaf: valid page, tagged with the owner's ASID.
    const LEAF: u64 = PAGE | NOT_GLOBAL;
    fn space(memory: &mut Vec<u64>, pool_pages: usize) -> Space<Log> {
        Space {
            window: memory.as_mut_ptr().cast(),
            ipa: IPA,
            pool_pages,
            upper: true,
            user: false,
            tlb: Log::default(),
        }
    }
    /// The owner's window, text block and pool (the pool's pages are backed only as touched).
    fn window() -> Vec<u64> {
        vec![0; POOL_END / 8]
    }
    fn word(memory: &[u64], offset: usize) -> u64 {
        memory[offset / 8]
    }

    /// M2 checkpoint C: the compat root's level-1 table holds exactly the user space's level-1 entries below 4 GiB, through
    /// links and both resets, and its three pages are never a shadow's target.
    #[test]
    fn every_asid_names_its_class_and_its_owners_three() {
        let mut seen = std::collections::BTreeSet::new();
        for v in 0..64u64 {
            let own = [2 * v + 2, 2 * v + 3, COMPAT_ASID + v];
            for (class, asid) in own.into_iter().enumerate() {
                assert_eq!(asids(asid), (class, own));
                assert!(asid != 0 && asid < 256 && seen.insert(asid));
            }
        }
        let mut seen_ret = std::collections::BTreeSet::new();
        for v in 0..64 {
            let max = if v < ASID_RETAIN_MAX_VCPUS { 256 } else { 65536 };
            let sup_shared = u64::from(retained_asid(v, 0, 0));
            assert!(sup_shared != 0 && sup_shared < max && seen_ret.insert(sup_shared));
            for s in 0..SLOTS_MAX {
                let own_shared = [0, 1, 2].map(|c| u64::from(retained_asid(v, c, s)));
                assert_eq!(own_shared[0], sup_shared);
                let sup_own = retained_own_sup(sup_shared, s);
                assert!(sup_own != 0 && sup_own < max && seen_ret.insert(sup_own));
                let own_prom = [sup_own, own_shared[1], own_shared[2]];
                for (class, asid) in own_shared.into_iter().enumerate() {
                    assert_eq!(retained_decode(asid, s, 0), (class, s, own_shared));
                    assert_eq!(retained_slot_asids(asid, s, false), own_shared);
                    assert!(asid != 0 && asid < max);
                    if class != 0 {
                        assert!(seen_ret.insert(asid));
                    }
                }
                for (class, asid) in own_prom.into_iter().enumerate() {
                    assert_eq!(retained_decode(asid, s, 1u64 << s), (class, s, own_prom));
                    assert_eq!(retained_slot_asids(asid, s, true), own_prom);
                }
            }
        }
    }
    #[test]
    fn compat_root_copies_the_user_links_below_4_gib() {
        let mut m = window();
        let target = 0x4007_0000;
        let copies = |m: &[u64]| [0, 1, 2, 3, 4].map(|i| word(m, COMPAT_L1 + i * 8));
        let user_l1 = |m: &[u64], i: usize| word(m, (word(m, USER_LOWER_ROOT) & OUTPUT) as usize - IPA as usize + i * 8);
        // A supervisor shadow below 4 GiB links nothing under the compat root.
        space(&mut m, POOL_MAX_PAGES).map(0x1000, target, true).unwrap();
        assert_eq!(copies(&m), [0; 5]);
        let mut s = space(&mut m, POOL_MAX_PAGES);
        s.user = true;
        for va in [0x1000, 0xffff_f000, 1 << 32, 0x7fff_ffff_f000, u64::MAX & !4095] {
            s.map(va, target, true).unwrap();
        }
        let got = copies(&m);
        assert_eq!(got, [user_l1(&m, 0), 0, 0, user_l1(&m, 3), 0]);
        assert!(got[0] & 3 == TABLE && got[3] & 3 == TABLE && got[0] != got[3]);
        for full in [true, false] {
            let mut s = space(&mut m, POOL_MAX_PAGES);
            s.user = true;
            s.map(0x4000_0000, target, false).unwrap();
            assert_ne!(copies(&m)[1], 0);
            assert!(if full { s.reset(0); true } else { !s.reset_cr3() });
            assert_eq!(copies(&m), [0; 5]);
        }
        let mut s = space(&mut m, POOL_MAX_PAGES);
        s.user = true;
        for table in [COMPAT_LOWER_ROOT, COMPAT_UPPER_ROOT, COMPAT_L1] {
            assert_eq!(s.map(0x1000, IPA + table as u64, true), Err(Error::Private));
        }
        assert!(COMPAT_TABLES.end <= crate::resident::TEXT_OFFSET && COMPAT_TABLES.end <= POOL_OFFSET);
    }

    #[test]
    fn unmap_large_clears_one_region() {
        let mut m = window();
        let mut s = space(&mut m, POOL_MAX_PAGES);
        for va in [0x20_0000, 0x20_3000, 0x3f_f000, 0x40_0000] {
            s.map(va, 0x4007_0000, false).unwrap();
        }
        s.tlb.0.clear();
        s.unmap_large(0x21_2345).unwrap();
        // Every entry cleared, then one batch of invalidations (fault-around plan chunk 2).
        assert_eq!(s.tlb.0, vec![0x20_0000, 0x20_3000, 0x3f_f000, MANY]);
        assert_eq!(
            [0x20_0000, 0x20_3000, 0x3f_f000].map(|va| s.descriptor(va)),
            [0; 3]
        );
        assert_ne!(s.descriptor(0x40_0000), 0);
        // A region with no leaf table, or none valid: nothing to do.
        s.unmap_large(0x80_0000).unwrap();
        s.unmap_large(0x20_0000).unwrap();
        assert_eq!(s.tlb.0.len(), 4);
    }

    #[test]
    fn unmap_invlpg_is_4k_exact_unless_large_leaf_installed() {
        let mut m = window();
        let mut s = space(&mut m, POOL_MAX_PAGES);
        // Install 4 KiB shadows only (large = false).
        for va in [0x20_0000, 0x20_1000, 0x20_2000] {
            s.map_sized(va, 0x4007_0000, false, false, false).unwrap();
        }
        s.tlb.0.clear();
        s.unmap_invlpg(0x20_1234).unwrap();
        // Only 0x20_1000 cleared and invalidated; siblings survive.
        assert_eq!(s.tlb.0, vec![0x20_1000]);
        assert_eq!(s.descriptor(0x20_1000), 0);
        assert_ne!(s.descriptor(0x20_0000), 0);
        assert_ne!(s.descriptor(0x20_2000), 0);
        // Install a 2 MiB large shadow in the same region: INVLPG now clears the entire 2 MiB region and resets LARGE_TABLE.
        s.map_sized(0x20_3000, 0x4007_0000, false, false, true).unwrap();
        s.tlb.0.clear();
        s.unmap_invlpg(0x20_0000).unwrap();
        assert_eq!(s.tlb.0, vec![0x20_0000, 0x20_2000, 0x20_3000, MANY]);
        assert_eq!([0x20_0000, 0x20_2000, 0x20_3000].map(|va| s.descriptor(va)), [0; 3]);
        // Subsequent 4 KiB installs in the same region are 4 KiB-exact again.
        s.map_sized(0x20_4000, 0x4007_0000, false, false, false).unwrap();
        s.map_sized(0x20_5000, 0x4007_0000, false, false, false).unwrap();
        s.tlb.0.clear();
        s.unmap_invlpg(0x20_4000).unwrap();
        assert_eq!(s.tlb.0, vec![0x20_4000]);
        assert_eq!(s.descriptor(0x20_4000), 0);
        assert_ne!(s.descriptor(0x20_5000), 0);
    }
    /// The default `invalidate_many` (host-side maintenance) invalidates each page of the batch, in order.
    #[test]
    fn default_invalidate_many_invalidates_each_page() {
        struct Each(Vec<u64>);
        impl Maintenance for Each {
            fn publish(&mut self) {}
            fn invalidate(&mut self, va: u64) {
                self.0.push(va)
            }
            fn invalidate_all(&mut self) {}
        }
        let mut e = Each(Vec::new());
        let mut pages = [0u64; 8];
        pages[0] = 1 | 1 << 63;
        pages[7] = 1 << 63;
        e.invalidate_many(HIGH_BASE, &pages);
        assert_eq!(e.0, [HIGH_BASE, HIGH_BASE + 63 * 4096, HIGH_BASE + 511 * 4096]);
    }

    /// Fault-around plan 3.4 (Tier 0; M10): `fill` writes only empty slots of an existing leaf table, never allocates,
    /// refuses kept-half non-global entries and private targets, publishes once for the batch and returns the count.
    #[test]
    fn fill_writes_only_empty_slots_and_publishes_once() {
        let mut m = window();
        let mut s = space(&mut m, POOL_MAX_PAGES);
        let fill = |index, target, writable, global| Fill { index, target, writable, global, written: false };
        // No leaf table: nothing written, nothing allocated, no maintenance.
        let mut e = [fill(1, 0x4007_1000, false, false)];
        assert_eq!(s.fill(0x20_0000, &mut e), Ok(0));
        assert_eq!((s.used(), e[0].written, s.tlb.0.len()), (0, false, 0));
        // The demand install made the table; its own slot (3) is valid already and is never replaced.
        s.map(0x20_3000, 0x4007_3000, false).unwrap();
        let used = s.used();
        s.tlb.0.clear();
        let mut e = [
            fill(0, 0x4007_0000, true, false),
            fill(3, 0x4009_0000, true, false),
            fill(4, 0x4007_4000, false, true),
            fill(5, IPA + STATE_OFFSET as u64, false, false),
            fill(6, 0x4007_6800, false, false),
            fill(512, 0x4007_0000, false, false),
        ];
        assert_eq!(s.fill(0x20_0000 + 0x1234, &mut e), Ok(2));
        assert_eq!(e.map(|e| e.written), [true, false, true, false, false, false]);
        assert_eq!(s.tlb.0, [PUBLISH]);
        assert_eq!(s.used(), used);
        assert_eq!(s.descriptor(0x20_0000), 0x4007_0000 | LEAF);
        assert_eq!(s.descriptor(0x20_3000), 0x4007_3000 | LEAF | READ_ONLY);
        assert_eq!(s.descriptor(0x20_4000), 0x4007_4000 | LEAF | READ_ONLY);
        assert_eq!(s.valid_slots(0x20_0000, 0..16), Ok(Some([0b11001, 0, 0, 0, 0, 0, 0, 0])));
        assert_eq!(s.valid_slots(0x20_0000, 4..512), Ok(Some([0b10000, 0, 0, 0, 0, 0, 0, 0])));
        assert_eq!(s.valid_slots(0x80_0000, 0..512), Ok(None));
        assert_eq!([0x20_5000, 0x20_6000].map(|va| s.descriptor(va)), [0, 0]);
        // Everything refused or present already: no publish.
        s.tlb.0.clear();
        let mut e = [fill(0, 0x4008_0000, false, false), fill(3, 0x4008_3000, false, false)];
        assert_eq!(s.fill(0x20_0000, &mut e), Ok(0));
        assert!(s.tlb.0.is_empty());
        assert_eq!(s.descriptor(0x20_0000), 0x4007_0000 | LEAF);
        // The kept half (supervisor, upper): global entries only; the list is untouched, so a CR3 load keeps the half.
        let kernel = HIGH_BASE + 0x40_0000;
        s.map_global(kernel, 0x400a_0000, false).unwrap();
        let mut e = [fill(1, 0x400a_1000, false, true), fill(2, 0x400a_2000, true, false)];
        assert_eq!(s.fill(kernel, &mut e), Ok(1));
        assert_eq!(e.map(|e| e.written), [true, false]);
        assert!(!s.reset_cr3());
        assert_eq!(s.descriptor(kernel + 0x1000), 0x400a_1000 | LEAF | READ_ONLY);
        assert_eq!(s.descriptor(kernel + 0x2000), 0);
        // The user space's upper half is not kept: non-global entries are written there.
        s.user = true;
        s.map(kernel, 0x400a_0000, false).unwrap();
        let mut e = [fill(2, 0x400a_2000, true, false)];
        assert_eq!(s.fill(kernel, &mut e), Ok(1));
        assert_eq!(s.descriptor(kernel + 0x2000), 0x400a_2000 | LEAF);
        // Every private page of the owner's block is refused, in both spaces.
        for user in [false, true] {
            s.user = user;
            s.map(0x60_0000, 0x4007_0000, false).unwrap();
            for page in (0..OWN_END / 4096).step_by(97) {
                let mut e = [fill(1, IPA + (page * 4096) as u64, false, false)];
                assert_eq!(s.fill(0x60_0000, &mut e), Ok(0), "page {page:#x}");
            }
        }
    }
    #[test]
    fn halves_allocate_tables_from_the_pool_and_gap_is_refused() {
        let mut m = window();
        let mut s = space(&mut m, POOL_MAX_PAGES);
        s.map(0x10_0000, 0x4007_0000, false).unwrap();
        assert_eq!(s.used(), 3);
        s.map(HIGH_BASE + 0x10_0000, 0x4007_0000, true).unwrap();
        assert_eq!(s.used(), 6);
        // Same 2 MiB region: no new table.
        s.map(0x10_1000, 0x4007_1000, true).unwrap();
        s.map(0x7fff_ffff_f000, 0x4007_2000, true).unwrap();
        assert_eq!(s.used(), 9);
        for va in [
            0x8000_0000_0000,
            crate::PRIVATE,
            HIGH_BASE - 4096,
            0xffff_0000_0000_0000,
        ] {
            assert_eq!(s.map(va, 0x4007_0000, true), Err(Error::Noncanonical));
            assert_eq!(s.descriptor(va), 0);
        }
        assert_eq!(s.map(0x10_0800, 0x4007_0000, true), Err(Error::Misaligned));
        assert_eq!(s.map(0x10_0000, 0x4007_0800, true), Err(Error::Misaligned));
        assert_eq!(s.descriptor(0x10_0000), 0x4007_0000 | LEAF | READ_ONLY);
        assert_eq!(s.descriptor(HIGH_BASE + 0x10_0abc), 0x4007_0000 | LEAF);
        assert_eq!(s.descriptor(0x10_2000), 0);
        drop(s);
        // Lower: root[0] -> pool 0 -> pool 1 -> pool 2; upper (the kept half): root[256] -> the pool's last three pages.
        let table = |page: usize| (IPA + (POOL_OFFSET + page * 4096) as u64) | 3;
        assert_eq!(word(&m, UPPER_ROOT + 256 * 8), table(POOL_MAX_PAGES - 1));
        assert_eq!(
            word(&m, POOL_OFFSET + (POOL_MAX_PAGES - 1) * 4096),
            table(POOL_MAX_PAGES - 2)
        );
        assert_eq!(word(&m, LOWER_ROOT), table(0));
        assert_eq!(word(&m, POOL_OFFSET), table(1));
        assert_eq!(word(&m, POOL_OFFSET + 4096), table(2));
        assert_eq!(
            word(&m, POOL_OFFSET + 2 * 4096 + 256 * 8),
            0x4007_0000 | LEAF | READ_ONLY
        );
        // Nothing reaches the private half or the gap.
        assert_eq!(word(&m, LOWER_ROOT + 256 * 8), 0);
        assert!((0..256).all(|i| word(&m, UPPER_ROOT + i * 8) == 0));
    }

    #[test]
    fn host_prelinked_windows_are_reused() {
        let mut m = window();
        let link = |m: &mut Vec<u64>, at: usize, to: usize| m[at / 8] = (IPA + to as u64) | 3;
        link(&mut m, LOWER_ROOT, 0x11000);
        link(&mut m, 0x11000, 0x15000);
        link(&mut m, 0x15000, LOWER_LEAF);
        link(&mut m, UPPER_ROOT + 256 * 8, UPPER_L1);
        link(&mut m, UPPER_L1, UPPER_L2);
        link(&mut m, UPPER_L2, UPPER_LEAF);
        let mut s = space(&mut m, 0);
        s.map(0x10_0000, 0x4007_0000, true).unwrap();
        s.map(HIGH_BASE + 0x10_0000, 0x4007_0000, false).unwrap();
        assert_eq!(s.map(0x20_0000, 0x4007_0000, false), Err(Error::Capacity));
        drop(s);
        assert_eq!(word(&m, LOWER_LEAF + 256 * 8), 0x4007_0000 | LEAF);
        assert_eq!(
            word(&m, UPPER_LEAF + 256 * 8),
            0x4007_0000 | LEAF | READ_ONLY
        );
    }

    #[test]
    fn capacity_exhaustion_is_reported_and_reset_returns_the_pool() {
        let mut m = window();
        let mut s = space(&mut m, 4);
        s.map(0, 0x4000_0000, true).unwrap();
        // Same L1 table, new L2/leaf: needs two pages but one remains.
        assert_eq!(s.map(0x4000_0000, 0x4000_0000, true), Err(Error::Capacity));
        assert_eq!(s.used(), 4);
        // The partially linked path stays valid and needs no new page later.
        assert_eq!(s.map(0x4000_0000, 0x4000_0000, true), Err(Error::Capacity));
        assert_eq!(s.descriptor(0), 0x4000_0000 | LEAF);
        s.reset(0);
        assert_eq!((s.used(), s.descriptor(0)), (0, 0));
        assert_eq!(s.tlb.0.last(), Some(&ALL));
        s.map(0x4000_0000, 0x4000_0000, true).unwrap();
        assert_eq!(s.used(), 3);
    }

    #[test]
    fn upgrade_breaks_before_make_and_unmap_invalidates() {
        let mut m = window();
        let mut s = space(&mut m, POOL_MAX_PAGES);
        let va = HIGH_BASE + 0x10_0000;
        s.map(va, 0x4007_0000, false).unwrap();
        // First map of an invalid entry needs no invalidation.
        assert!(!s.tlb.0.contains(&va));
        s.tlb.0.clear();
        // Unchanged entry: no maintenance at all.
        s.map(va, 0x4007_0000, false).unwrap();
        assert!(s.tlb.0.is_empty());
        // Read-only -> writable: invalidate while the entry is 0, then publish.
        let (table, index) = s.leaf(va, false).unwrap().unwrap();
        s.tlb.1 = Some(s.slot(table, index));
        s.map(va, 0x4007_0000, true).unwrap();
        assert_eq!(s.tlb.0, [va, 0, PUBLISH]);
        assert_eq!(s.descriptor(va), 0x4007_0000 | LEAF);
        s.tlb.0.clear();
        s.unmap(va + 0x123).unwrap();
        assert_eq!(s.descriptor(va), 0);
        assert_eq!(s.tlb.0, [va, 0]);
        // Absent mappings and missing tables need nothing.
        s.tlb.0.clear();
        s.unmap(va).unwrap();
        s.unmap(0x7000_0000_0000).unwrap();
        assert!(s.tlb.0.is_empty());
        assert_eq!(s.unmap(0x8000_0000_0000), Err(Error::Noncanonical));
        // Every shadow is tagged with the owner's ASID.
        s.map(va, 0x4007_0000, false).unwrap();
        assert_eq!(s.descriptor(va), 0x4007_0000 | LEAF | READ_ONLY);
    }

    #[test]
    fn user_and_supervisor_spaces_are_separate_and_reset_together() {
        let mut m = window();
        let mut s = space(&mut m, POOL_MAX_PAGES);
        s.map(0x10_0000, 0x4007_0000, true).unwrap();
        s.user = true;
        // Nothing of the supervisor space shows in the user space, and the reverse.
        assert_eq!(s.descriptor(0x10_0000), 0);
        s.map(0x10_0000, 0x4008_0000, false).unwrap();
        s.map(HIGH_BASE + 0x20_0000, 0x4009_0000, true).unwrap();
        assert_eq!(s.descriptor(0x10_0000), 0x4008_0000 | LEAF | READ_ONLY);
        s.user = false;
        assert_eq!(s.descriptor(0x10_0000), 0x4007_0000 | LEAF);
        assert_eq!(s.descriptor(HIGH_BASE + 0x20_0000), 0);
        // One pool: 3 + 3 + 3 tables.
        assert_eq!(s.used(), 9);
        // A space's own table pages, roots included, are never targets.
        for own in [USER_LOWER_ROOT, USER_UPPER_ROOT] {
            assert_eq!(
                s.map(0x30_0000, IPA + own as u64, false),
                Err(Error::Private)
            );
        }
        s.unmap(0x10_0000).unwrap();
        assert_eq!(s.descriptor(0x10_0000), 0);
        s.user = true;
        assert_eq!(s.descriptor(0x10_0000), 0x4008_0000 | LEAF | READ_ONLY);
        s.reset(0);
        assert_eq!(
            (
                s.used(),
                s.descriptor(0x10_0000),
                s.descriptor(HIGH_BASE + 0x20_0000)
            ),
            (0, 0, 0)
        );
        drop(s);
        // Both spaces' guest halves are unlinked; the private region index stays.
        m[USER_LOWER_ROOT / 8 + 256] = 7;
        // G1: the guest-state alias's upper-root entry (below 256) stays in both spaces.
        let alias = (crate::execution::GUEST_STATE_SLOT.start >> 39 & 511) as usize;
        for [_, upper] in ROOTS {
            m[upper / 8 + alias] = 9;
        }
        let mut s = space(&mut m, POOL_MAX_PAGES);
        s.reset(0);
        drop(s);
        for [lower, upper] in ROOTS {
            assert!((0..256).all(|i| word(&m, lower + i * 8) == 0));
            assert!((256..512).all(|i| word(&m, upper + i * 8) == 0));
        }
        assert_eq!(word(&m, USER_LOWER_ROOT + 256 * 8), 7);
        assert!(
            ROOTS
                .iter()
                .all(|&[_, upper]| word(&m, upper + alias * 8) == 9)
        );
        // The host's pre-linked tables belong to the supervisor space: a user root linking one is corrupt.
        m[USER_LOWER_ROOT / 8] = (IPA + 0x11000) | 3;
        let mut s = space(&mut m, POOL_MAX_PAGES);
        s.user = true;
        assert_eq!(s.map(0x1000, 0x4000_0000, true), Err(Error::Corrupt));
    }

    #[test]
    fn foreign_descriptor_is_corrupt_not_followed() {
        let mut m = window();
        m[LOWER_ROOT / 8] = 0x4000_0000 | 1; // block, as the boot identity alias
        let mut s = space(&mut m, POOL_MAX_PAGES);
        assert_eq!(s.map(0x1000, 0x4000_0000, true), Err(Error::Corrupt));
        drop(s);
        m[LOWER_ROOT / 8] = (IPA + crate::RAM_SIZE as u64) | 3; // outside the window
        let mut s = space(&mut m, POOL_MAX_PAGES);
        assert_eq!(s.map(0x1000, 0x4000_0000, true), Err(Error::Corrupt));
        assert_eq!(s.descriptor(0x1000), 0);
    }

    #[test]
    fn single_root_space_never_touches_the_upper_root() {
        let mut m = window();
        // An unmapped upper root would fault natively; poison it here instead.
        m[UPPER_ROOT / 8..(UPPER_LEAF + 4096) / 8].fill(u64::MAX);
        let mut s = space(&mut m, POOL_MAX_PAGES);
        s.upper = false;
        for va in [HIGH_BASE, u64::MAX & !4095] {
            assert_eq!(s.map(va, 0x4000_0000, true), Err(Error::Noncanonical));
            assert_eq!(s.unmap(va), Err(Error::Noncanonical));
            assert_eq!(s.descriptor(va), 0);
        }
        s.map(0x10_0000, 0x4000_0000, true).unwrap();
        s.reset(0);
        drop(s);
        assert!(
            m[UPPER_ROOT / 8..(UPPER_LEAF + 4096) / 8]
                .iter()
                .all(|&w| w == u64::MAX)
        );
        // Without the upper half, its pre-linked pages are not tables either.
        m[LOWER_ROOT / 8] = (IPA + UPPER_L1 as u64) | 3;
        let mut s = space(&mut m, POOL_MAX_PAGES);
        s.upper = false;
        assert_eq!(s.map(0x1000, 0x4000_0000, true), Err(Error::Corrupt));
    }

    #[test]
    fn links_reach_only_shadow_tables_and_targets_exclude_own_tables() {
        let mut m = window();
        let mut s = space(&mut m, POOL_MAX_PAGES);
        s.map(0, 0x4000_0000, true).unwrap();
        drop(s);
        // A link into the private leaf, an unallocated pool page or a root.
        for to in [0x14000, POOL_OFFSET + 5 * 4096, UPPER_ROOT] {
            m[(POOL_OFFSET + 4096) / 8] = (IPA + to as u64) | 3;
            let mut s = space(&mut m, POOL_MAX_PAGES);
            assert_eq!(s.map(0, 0x4000_0000, true), Err(Error::Corrupt));
        }
        let mut s = space(&mut m, POOL_MAX_PAGES);
        // G1: also the frame page and the guest-state alias's tables.
        let [l1, _, leaf] = crate::execution::GUEST_STATE_TABLES;
        for own in [
            LOWER_ROOT,
            0x14000,
            STATE_OFFSET,
            POOL_OFFSET + 31 * 4096,
            crate::execution::FRAME_OFFSET,
            l1,
            leaf,
            crate::execution::GUEST_STATE_USER_TABLES[1],
        ] {
            let target = IPA + own as u64;
            assert_eq!(s.map(0x20_0000, target, false), Err(Error::Private));
        }
        s.map(0x20_0000, IPA + OWN_END as u64, true)
            .unwrap_or_else(|e| panic!("{e:?}"));
    }

    /// Perf chunk 14: a CR3 load keeps the supervisor space's upper half while every shadow there is global, with its
    /// tables at the top of the pool; everything else goes and the bottom of the pool returns.
    #[test]
    fn cr3_reset_keeps_global_upper_shadows_only() {
        let mut m = window();
        let mut s = space(&mut m, POOL_MAX_PAGES);
        let kernel = HIGH_BASE + 0x10_0000;
        s.map_global(kernel, 0x4007_0000, true).unwrap();
        s.map_global(0x10_0000, 0x4008_0000, true).unwrap(); // global, but the lower half: not kept
        s.user = true;
        s.map(0x20_0000, 0x4009_0000, false).unwrap();
        s.map_global(HIGH_BASE + 0x40_0000, 0x400a_0000, false)
            .unwrap(); // the user space's upper half: not kept
        s.user = false;
        assert_eq!(s.used(), 12);
        s.tlb.0.clear();
        assert!(!s.reset_cr3());
        assert_eq!(s.tlb.0, [ALL]);
        assert_eq!(s.used(), 3);
        assert_eq!(s.descriptor(kernel), 0x4007_0000 | LEAF);
        assert_eq!(s.descriptor(0x10_0000), 0);
        s.user = true;
        assert_eq!(
            (s.descriptor(0x20_0000), s.descriptor(HIGH_BASE + 0x40_0000)),
            (0, 0)
        );
        // The bottom is reused; it never meets the kept tables.
        s.map(0x20_0000, 0x4009_0000, false).unwrap();
        s.user = false;
        assert_eq!(s.used(), 6);
        assert_eq!(s.descriptor(kernel), 0x4007_0000 | LEAF);
        // An INVLPG reaches a kept shadow.
        s.map_global(kernel + 0x1000, 0x4007_1000, false).unwrap();
        s.unmap_large(kernel).unwrap();
        assert_eq!(
            (s.descriptor(kernel), s.descriptor(kernel + 0x1000)),
            (0, 0)
        );
        s.map_global(kernel, 0x4007_0000, true).unwrap();
        // Non-global shadows in the kept half: the next CR3 load removes them alone (listed; one listed twice).
        s.map(HIGH_BASE + 0x80_0000, 0x400b_0000, false).unwrap();
        s.map(HIGH_BASE + 0x80_1000, 0x400b_1000, false).unwrap();
        s.map(HIGH_BASE + 0x80_0000, 0x400b_0000, true).unwrap();
        assert!(!s.reset_cr3());
        assert_eq!(
            (s.descriptor(HIGH_BASE + 0x80_0000), s.descriptor(HIGH_BASE + 0x80_1000)),
            (0, 0)
        );
        assert_eq!(s.descriptor(kernel), 0x4007_0000 | LEAF);
        // More than the list holds: the next CR3 load resets everything, and the one after keeps again.
        for i in 0..=LIST_MAX as u64 {
            s.map(HIGH_BASE + 0x100_0000 + 4096 * i, 0x400c_0000, false).unwrap();
        }
        assert!(s.reset_cr3());
        assert_eq!((s.used(), s.descriptor(kernel)), (0, 0));
        s.map_global(kernel, 0x4007_0000, false).unwrap();
        assert!(!s.reset_cr3());
        assert_eq!(s.descriptor(kernel), 0x4007_0000 | LEAF | READ_ONLY);
        // A full reset returns the top of the pool too.
        assert_eq!(s.used(), 3);
        s.reset(0);
        assert_eq!((s.used(), s.descriptor(kernel)), (0, 0));
        // A full reset clears the overflow mark too.
        for i in 0..=LIST_MAX as u64 {
            s.map(HIGH_BASE + 0x100_0000 + 4096 * i, 0x400c_0000, false).unwrap();
        }
        s.reset(0);
        s.map_global(kernel, 0x4007_0000, false).unwrap();
        assert!(!s.reset_cr3());
        // Without the upper half there is nothing to keep: a full reset.
        s.upper = false;
        assert!(s.reset_cr3());
    }
    /// IO5: the kept half's non-global shadows are listed whatever path made them (a global one made non-global in place,
    /// with the same frame and rights), exactly `LIST_MAX` fit, and both kinds of reset empty the list.
    #[test]
    fn cr3_reset_removes_listed_non_global_shadows() {
        let mut m = window();
        let mut s = space(&mut m, POOL_MAX_PAGES);
        let (kernel, va) = (HIGH_BASE + 0x10_0000, HIGH_BASE + 0x20_0000);
        s.map_global(kernel, 0x4007_0000, true).unwrap();
        s.map_global(va, 0x4008_0000, true).unwrap();
        s.map(va, 0x4008_0000, true).unwrap(); // the same descriptor: listed all the same
        assert!(!s.reset_cr3());
        assert_eq!((s.descriptor(va), s.descriptor(kernel)), (0, 0x4007_0000 | LEAF));
        let fill = |s: &mut Space<Log>, base: u64, n: u64| {
            for i in 0..n {
                s.map(base + 4096 * i, 0x400c_0000, false).unwrap();
            }
        };
        fill(&mut s, HIGH_BASE + 0x100_0000, LIST_MAX as u64);
        assert!(!s.reset_cr3()); // exactly full: still removed one by one
        fill(&mut s, HIGH_BASE + 0x200_0000, 1);
        assert!(!s.reset_cr3()); // the count went back to zero
        fill(&mut s, HIGH_BASE + 0x100_0000, LIST_MAX as u64);
        s.reset(0);
        fill(&mut s, HIGH_BASE + 0x200_0000, 1);
        assert!(!s.reset_cr3()); // a full reset empties the list too
        assert_eq!(s.descriptor(kernel), 0);
    }
    /// Maps one 2 MiB region after another from `base` in the space `s` selects (globally, so the supervisor upper half's
    /// tables come from the top of the pool) until the pool is full: the regions mapped, the error that ended them.
    fn fill(s: &mut Space<Log>, base: u64, global: bool) -> (u64, Error) {
        let mut regions = 0;
        loop {
            let va = base + regions * 0x20_0000;
            match if global { s.map_global(va, 0x4000_0000, true) } else { s.map(va, 0x4000_0000, true) } {
                Ok(()) => regions += 1,
                Err(e) => return (regions, e),
            }
        }
    }
    /// The pool page `link` links to (a table descriptor's output, as a pool page number).
    fn pool_page(link: u64) -> usize {
        assert_eq!(link & 3, TABLE);
        ((link & OUTPUT) - IPA) as usize / 4096 - POOL_OFFSET / 4096
    }

    /// No shadow of either space ever targets a page of the owner's block below [`OWN_END`]: every page of the window (the
    /// tables, state, frame, stacks, staging and the pages the pool held before November 25, which nothing refused by name
    /// any more), the text block and the pool's whole reservation, whatever the `pool_pages` a space allocates from; the
    /// first page past it, guest RAM's pages and the all-ones page below the backing are targets.
    #[test]
    fn no_shadow_targets_the_owners_window_text_or_pool() {
        let mut m = window();
        for pool_pages in [POOL_MAX_PAGES, POOL_MIN_PAGES] {
            for user in [false, true] {
                let mut s = space(&mut m, pool_pages);
                s.user = user;
                for page in 0..OWN_END / 4096 {
                    let target = IPA + (page * 4096) as u64;
                    assert_eq!(s.map(0x20_0000, target, true), Err(Error::Private), "page {:#x}", page * 4096);
                    assert_eq!(s.map_global(HIGH_BASE + 0x20_0000, target, false), Err(Error::Private));
                }
                assert_eq!(s.descriptor(0x20_0000), 0);
                for target in [IPA + OWN_END as u64, IPA + (1 << 30), crate::ALL_ONES_IPA] {
                    s.map(0x20_0000, target, false).unwrap_or_else(|e| panic!("{target:#x}: {e:?}"));
                    assert_eq!(s.descriptor(0x20_0000), target | LEAF | READ_ONLY);
                }
                s.reset(0);
            }
        }
        // The old window pool, named: refused although no table lives there now.
        let mut s = space(&mut m, POOL_MAX_PAGES);
        for own in [0xe3000, 0x100000, 0x1ff000] {
            assert_eq!(s.map(0x20_0000, IPA + own, true), Err(Error::Private));
        }
        // The reservation is its own: below it the text block, above it the lookup area (no window pages, no tables).
        assert!(POOL_OFFSET >= crate::resident::TEXT_END && POOL_END <= crate::execution::cache::LOOKUP_OFFSET);
    }

    /// The pool sizes a launch can set: the whole reservation (the default), the least, and one between.
    const SIZES: [usize; 3] = [POOL_MAX_PAGES, POOL_MIN_PAGES, 1000];

    /// A reset returns every page of the pool, both ends, at each size: filled to its last page (the kept half's tables
    /// from the top, the rest from the bottom), emptied, it fills again to its last page from the bottom alone, over the
    /// pages the top held; a link to a page the reset returned is corrupt until the page is taken again.
    #[test]
    fn reset_returns_the_whole_pool() {
        for pages in SIZES {
            let end = POOL_OFFSET + pages * 4096;
            let mut m = window();
            let mut s = space(&mut m, pages);
            let (kept, e) = fill(&mut s, HIGH_BASE + (1 << 39), true);
            assert_eq!((e, s.used()), (Error::Capacity, pages));
            assert!(kept as usize > pages - pages / 256 - 3, "{kept} regions: the kept half alone fills the pool");
            s.reset(0);
            assert_eq!((s.used(), s.descriptor(HIGH_BASE + (1 << 39))), (0, 0));
            drop(s);
            // The kept half's first level-1 table was the pool's last page: returned, so a link to it is corrupt.
            m[LOWER_ROOT / 8] = (IPA + (end - 4096) as u64) | TABLE;
            let mut s = space(&mut m, pages);
            assert_eq!(s.map(0x1000, 0x4000_0000, true), Err(Error::Corrupt));
            s.reset(0);
            // About half from each end, then everything from the bottom.
            for r in 0..pages as u64 / 2 {
                s.map_global(HIGH_BASE + (1 << 39) + r * 0x20_0000, 0x4000_0000, true).unwrap();
            }
            assert_eq!((fill(&mut s, 1 << 39, false).1, s.used()), (Error::Capacity, pages));
            s.reset(0);
            assert_eq!(s.used(), 0);
            let (regions, e) = fill(&mut s, 1 << 39, false);
            assert_eq!((e, s.used()), (Error::Capacity, pages));
            drop(s);
            // The bottom's first table is the pool's first page, its last tables its last pages (the top's before).
            assert_eq!(pool_page(word(&m, LOWER_ROOT + 8)), 0);
            let mut s = space(&mut m, pages);
            assert!((0..regions).all(|r| s.descriptor((1 << 39) + r * 0x20_0000) == 0x4000_0000 | LEAF));
            let last = (1u64 << 39) + (regions - 1) * 0x20_0000;
            let (table, _) = s.leaf(last, false).unwrap().unwrap();
            assert!(table >= end - 2 * 4096 && table < end, "{table:#x}");
        }
    }

    /// Perf chunk 14 at each pool size: the kept half's tables are the top pages of the pool the launch set (not of the
    /// reservation), every other table a bottom page; the two meet exactly at the pool's size; a CR3 load returns the bottom
    /// alone, keeps the top's tables and shadows, and the bottom refills to the same page count, never reaching a kept table.
    #[test]
    fn kept_half_split_at_each_pool_size() {
        for pages in SIZES {
            let end = POOL_OFFSET + pages * 4096;
            let mut m = window();
            let mut s = space(&mut m, pages);
            let kernel = HIGH_BASE + (1 << 39);
            // A quarter of the pool's kept regions: a level-1 table, a level-2 table per GiB, a leaf table each.
            let kept = pages as u64 / 4;
            for r in 0..kept {
                s.map_global(kernel + r * 0x20_0000, 0x4007_0000, true).unwrap();
            }
            let top = s.used();
            assert_eq!(top as u64, kept + 1 + kept.div_ceil(512));
            let (bottom, e) = fill(&mut s, 1 << 39, false);
            assert_eq!((e, s.used()), (Error::Capacity, pages));
            assert!(!s.reset_cr3());
            assert_eq!(s.used(), top);
            assert!((0..kept).all(|r| s.descriptor(kernel + r * 0x20_0000) == 0x4007_0000 | LEAF));
            let (again, e) = fill(&mut s, 1 << 39, false);
            assert_eq!((e, s.used(), again), (Error::Capacity, pages, bottom));
            assert!((0..kept).all(|r| s.descriptor(kernel + r * 0x20_0000) == 0x4007_0000 | LEAF));
            drop(s);
            // The kept half's level-1 table is the pool's last page, the lower half's its first.
            assert_eq!(pool_page(word(&m, UPPER_ROOT + 257 * 8)), pages - 1);
            assert_eq!(pool_page(word(&m, LOWER_ROOT + 8)), 0);
            // Every kept table is a top page, every lower one a bottom page; none lies past the pool.
            let mut s = space(&mut m, pages);
            for r in 0..kept {
                let (table, _) = s.leaf(kernel + r * 0x20_0000, false).unwrap().unwrap();
                assert!(table >= end - top * 4096 && table < end, "kept leaf {r} at {table:#x}");
            }
            for r in 0..bottom {
                let (table, _) = s.leaf((1 << 39) + r * 0x20_0000, false).unwrap().unwrap();
                assert!(table >= POOL_OFFSET && table < end - top * 4096, "lower leaf {r} at {table:#x}");
            }
        }
    }

    /// A launch's pool size: valid from [`POOL_MIN_PAGES`] to the reservation; a space never allocates past the
    /// reservation, whatever the field says.
    #[test]
    fn launch_pool_sizes_are_bounded_by_the_reservation() {
        let valid = [POOL_MIN_PAGES as u64, 1000, POOL_MAX_PAGES as u64];
        assert!(valid.iter().all(|&n| pool_pages_valid(n) && pool_pages(n) == n as usize));
        for n in [0, POOL_MIN_PAGES as u64 - 1, POOL_MAX_PAGES as u64 + 1, u64::MAX] {
            assert!(!pool_pages_valid(n), "{n}");
            assert!(pool_pages(n) <= POOL_MAX_PAGES, "{n}");
        }
        assert_eq!((POOL_MAX_PAGES * 4096, POOL_END), (64 << 20, crate::resident::TEXT_END + (64 << 20)));
    }

    /// Perf chunk 14: the two ends of the pool share its capacity, and a link into the gap between them is corrupt.
    #[test]
    fn pool_ends_share_capacity() {
        let mut m = window();
        let mut s = space(&mut m, 5);
        s.map_global(HIGH_BASE, 0x4000_0000, true).unwrap(); // 3 from the top
        assert_eq!(s.map(0, 0x4000_0000, true), Err(Error::Capacity)); // 2 of 3 from the bottom
        assert_eq!(s.used(), 5);
        assert!(!s.reset_cr3());
        assert_eq!(s.used(), 3);
        drop(s);
        // The bottom's pages went back at the reset: a link to one is corrupt.
        m[LOWER_ROOT / 8] = (IPA + POOL_OFFSET as u64) | 3;
        let mut s = space(&mut m, 5);
        assert_eq!(s.map(0x1000, 0x4000_0000, true), Err(Error::Corrupt));
    }

    // ---- PCID stage 2: slots -------------------------------------------------------------------------------------
    fn slotted(memory: &mut Vec<u64>, k: usize) -> Space<Log> {
        let mut s = space(memory, POOL_MAX_PAGES);
        s.init_slots(k);
        s.tlb.0.clear();
        s
    }
    const T1: u64 = 0x4007_1000;
    const T2: u64 = 0x4007_2000;
    const USER_VA: u64 = 0x7f00_0000_1000;

    /// One slot: every load empties it (the layout before PCID), whatever bit 63 asked; the TLB is invalidated last.
    #[test]
    fn one_slot_empties_at_every_load() {
        let mut m = window();
        let mut s = slotted(&mut m, 1);
        assert_eq!(s.slots(), 1);
        for keep in [false, true] {
            s.map(USER_VA, T1, true).unwrap();
            s.map_global(HIGH_BASE, T2, false).unwrap();
            s.tlb.0.clear();
            assert_eq!(s.switch(1, keep), Switch::Emptied { slot: 0, dropped: 1 });
            assert_eq!(s.tlb.0, [ALL]);
            assert_eq!((s.descriptor(USER_VA), s.descriptor(HIGH_BASE) & OUTPUT), (0, T2));
        }
    }

    /// A load that resets every shadow (the kept half's list overflowed) gives the emptied current slot to the
    /// incoming PCID: the outgoing PCID's next no-flush load must not find the incoming one's shadows.
    #[test]
    fn a_reset_load_gives_the_current_slot_to_the_incoming_pcid() {
        let mut m = window();
        let mut s = slotted(&mut m, 4);
        assert!(matches!(s.switch(2, false), Switch::New { .. }));
        s.map(USER_VA, T1, true).unwrap();
        s.set(STATE_OFFSET, NOT_ALL_GLOBAL, 1);
        assert_eq!(s.switch(1, true), Switch::Reset);
        s.map(USER_VA, T2, true).unwrap();
        assert!(matches!(s.switch(2, true), Switch::New { .. }));
        assert_eq!(s.descriptor(USER_VA), 0, "PCID 2 sees nothing of PCID 1's");
        assert!(matches!(s.switch(1, true), Switch::Restored { .. }));
        assert_eq!(s.descriptor(USER_VA), T2 | LEAF);
    }

    /// The same through the listed loop's corrupt link: the reset that answers it labels the current slot too.
    #[test]
    fn a_corrupt_kept_link_resets_and_labels_the_incoming_pcid() {
        let mut m = window();
        let mut s = slotted(&mut m, 4);
        assert!(matches!(s.switch(1, false), Switch::New { .. }));
        s.map(HIGH_BASE, T2, false).unwrap();
        assert_eq!(s.get(STATE_OFFSET, LISTED), 1);
        s.set(UPPER_ROOT, ((HIGH_BASE >> 39) & 511) as usize, 0x1234_5000 | TABLE);
        assert_eq!(s.switch(2, false), Switch::Reset);
        assert_eq!(s.record(s.current_slot(), SLOT_PCID), 3);
    }
    /// A reset outside a load (INIT's, with CR3 and CR4 zero) labels the current slot with the PCID it is given, whatever
    /// the slot held before.
    #[test]
    fn a_reset_takes_the_given_label() {
        let mut m = window();
        let mut s = slotted(&mut m, 4);
        assert!(matches!(s.switch(5, false), Switch::New { .. }));
        assert_eq!(s.record(s.current_slot(), SLOT_PCID), 6);
        s.reset(0);
        assert_eq!(s.record(s.current_slot(), SLOT_PCID), 1);
        assert!(!matches!(s.switch(5, true), Switch::Kept { .. } | Switch::Restored { .. }));
    }

    /// Small limits (tests only): a list of 2 overflows at the third non-global kept-half shadow, and a sub-pool of
    /// SUBPOOL_MIN pages holds its save pages and 16 tables; both survive resets.
    #[test]
    fn small_limits_shorten_the_list_and_the_sub_pools() {
        let mut m = window();
        let mut s = slotted(&mut m, 4);
        s.set_limits(2, SUBPOOL_MIN);
        assert_eq!(s.sub_pool_size(), SUBPOOL_MIN);
        assert_eq!(s.slot_table_limit(), 16);
        for i in 0..2 {
            s.map(HIGH_BASE + 4096 * i, T2, false).unwrap();
        }
        assert_eq!(s.get(STATE_OFFSET, NOT_ALL_GLOBAL), 0);
        s.map(HIGH_BASE + 8192, T2, false).unwrap();
        assert_eq!(s.get(STATE_OFFSET, NOT_ALL_GLOBAL), 1);
        s.reset(0);
        assert_eq!(s.sub_pool_size(), SUBPOOL_MIN, "a reset keeps the limits");
        assert_eq!(s.slot_table_limit(), 16);
        // Lower-half regions, one leaf table each (and the first's two upper levels): the slot's 16 tables run out.
        let mut regions = 0;
        while s.map(0x4000_0000 + regions * 0x20_0000, T1, true).is_ok() {
            regions += 1;
        }
        assert_eq!(regions, 16 - 2);
    }

    /// K slots: a no-flush load of a PCID a slot holds finds its tables (current or restored), another PCID never sees
    /// them, a load without bit 63 empties the PCID's slot, and every switch invalidates the ASIDs after its stores.
    #[test]
    fn slots_keep_each_pcid_its_own() {
        let mut m = window();
        let mut s = slotted(&mut m, 8);
        assert_eq!(s.slots(), 8);
        assert!(matches!(s.switch(1, false), Switch::New { evicted: false, .. }));
        s.map(USER_VA, T1, true).unwrap();
        let a = s.current_slot();
        assert!(matches!(s.switch(2, true), Switch::New { evicted: false, .. }));
        let b = s.current_slot();
        assert_ne!(a, b);
        assert_eq!(s.descriptor(USER_VA), 0, "PCID 2 sees nothing of PCID 1's");
        s.map(USER_VA, T2, false).unwrap();
        s.tlb.0.clear();
        assert_eq!(s.switch(1, true), Switch::Restored { slot: a, dropped: 0 });
        assert_eq!(s.tlb.0, [ALL]);
        assert_eq!(s.descriptor(USER_VA), T1 | LEAF);
        assert_eq!(s.switch(1, true), Switch::Kept { slot: a });
        assert_eq!(s.descriptor(USER_VA), T1 | LEAF);
        assert_eq!(s.switch(2, true), Switch::Restored { slot: b, dropped: 0 });
        assert_eq!(s.descriptor(USER_VA), T2 | LEAF | READ_ONLY);
        // Bit 63 clear: the PCID's slot starts empty, and its old tables are gone.
        assert_eq!(s.switch(1, false), Switch::Emptied { slot: a, dropped: 1 << a });
        assert_eq!(s.descriptor(USER_VA), 0);
        assert_eq!(s.switch(2, false), Switch::Emptied { slot: b, dropped: 1 << b });
        assert_eq!(s.descriptor(USER_VA), 0);
    }

    /// The kept half is every slot's: its global shadows survive every switch, its non-global ones go at each.
    #[test]
    fn the_kept_half_is_shared() {
        let mut m = window();
        let mut s = slotted(&mut m, 8);
        s.switch(1, false);
        s.map_global(HIGH_BASE, T1, true).unwrap();
        s.map(HIGH_BASE + 0x1000, T2, true).unwrap();
        s.switch(2, true);
        assert_eq!(s.descriptor(HIGH_BASE), T1 | LEAF);
        assert_eq!(s.descriptor(HIGH_BASE + 0x1000), 0);
        s.map(HIGH_BASE + 0x1000, T2, true).unwrap();
        s.switch(1, true);
        assert_eq!((s.descriptor(HIGH_BASE), s.descriptor(HIGH_BASE + 0x1000)), (T1 | LEAF, 0));
    }

    /// Each slot's allocated pages belong exclusively to that slot; a link into another slot's pages is corrupt
    /// while it is current (even though all slots draw elastically from the shared pool).
    #[test]
    fn sub_pools_are_disjoint() {
        let mut m = window();
        let mut s = slotted(&mut m, 8);
        s.switch(1, false);
        s.map(USER_VA, T1, true).unwrap();
        let link = s.get(LOWER_ROOT, ((USER_VA >> 39) & 511) as usize);
        let page = ((link & OUTPUT) - IPA) as usize / 4096 - POOL_OFFSET / 4096;
        assert!(page >= s.shared_start() && page < s.shared_end());
        assert_eq!(meta_owner(s.get_meta(page)), s.current_slot() as u8);
        s.switch(2, true);
        // PCID 2's current: PCID 1's link, planted in its root, does not walk.
        s.set(LOWER_ROOT, ((USER_VA >> 39) & 511) as usize, link);
        assert_eq!(s.map(USER_VA, T2, true), Err(Error::Corrupt));
    }

    /// More PCIDs than slots: the least recently used other slot is evicted, emptied; its PCID starts empty after.
    #[test]
    fn the_least_recently_used_slot_is_evicted() {
        let mut m = window();
        let mut s = slotted(&mut m, 2);
        s.switch(1, false);
        s.map(USER_VA, T1, true).unwrap();
        s.switch(2, true);
        s.map(USER_VA, T2, true).unwrap();
        assert!(matches!(s.switch(3, true), Switch::New { evicted: true, .. })); // PCID 1's slot, used least recently
        assert_eq!(s.descriptor(USER_VA), 0);
        assert!(matches!(s.switch(1, true), Switch::New { evicted: true, .. })); // PCID 2's: PCID 1 starts empty
        assert_eq!(s.descriptor(USER_VA), 0);
    }

    /// Drops: INVPCID's of a PCID not current, every other slot's (type 3), and an INVLPG of a region holding a global
    /// translation in a slot reaches every other slot; a reset drops them all.
    #[test]
    fn slots_not_current_are_dropped_whole() {
        let mut m = window();
        let mut s = slotted(&mut m, 8);
        for pcid in [1, 2, 3] {
            s.switch(pcid, false);
            s.map(USER_VA, T1, true).unwrap();
        }
        assert_eq!(s.drop_pcid(3), 0, "the current slot is not dropped");
        assert_ne!(s.drop_pcid(1), 0);
        assert!(matches!(s.switch(1, true), Switch::New { .. }));
        assert_eq!(s.descriptor(USER_VA), 0);
        assert_eq!(s.drop_others().count_ones(), 3); // PCIDs 0 (the start-up slot, labelled with CR3 0), 2 and 3
        s.switch(2, true);
        assert_eq!(s.descriptor(USER_VA), 0);
        // A global user page in PCID 2's slot: an INVLPG of its region under PCID 3 drops every other slot.
        s.map_global(USER_VA, T2, true).unwrap();
        s.switch(3, false);
        // (Only the slot holding it: PCID 1's, which holds none, stays.)
        assert_eq!(s.drop_globals_elsewhere(USER_VA + 0x5000).count_ones(), 1);
        assert_eq!(s.drop_globals_elsewhere(USER_VA + 0x5000), 0);
        assert!(matches!(s.switch(2, true), Switch::New { .. }));
        assert_eq!(s.descriptor(USER_VA), 0);
        s.map(USER_VA, T1, true).unwrap();
        s.switch(4, true);
        s.reset(4);
        assert!(matches!(s.switch(2, true), Switch::New { evicted: false, .. }));
        assert_eq!(s.descriptor(USER_VA), 0);
    }

    /// A slot with more root entries than its record holds is emptied, not saved (`dropped` names it).
    #[test]
    fn a_slot_too_wide_to_save_is_emptied() {
        let mut m = window();
        let mut s = slotted(&mut m, 8);
        s.switch(1, false);
        let a = s.current_slot();
        for k in 0..=SLOT_SAVED_MAX as u64 {
            s.map(k << 39, T1, true).unwrap();
        }
        let out = s.switch(2, true);
        assert_eq!(out.dropped() & 1 << a, 1 << a);
        assert!(matches!(s.switch(1, true), Switch::New { .. } | Switch::Emptied { .. }));
        assert_eq!(s.descriptor(0), 0);
    }

    /// Capacity & elastic borrowing: an active slot grows far past `pool / 8` when other slots are idle;
    /// when the shared pool fills, `reclaim_inactive_for_capacity` evicts the LRU inactive slot first
    /// (preserving newer inactive slots and the active slot!); only once no inactive slot holds pages does
    /// `empty_current_for_capacity` empty the current slot alone while keeping the kept half intact.
    #[test]
    fn a_full_sub_pool_empties_its_slot_alone() {
        let mut m = window();
        let mut s = space(&mut m, 704);
        s.init_slots(8);
        assert_eq!(s.slots(), 8);
        s.switch(1, false);
        let slot1 = s.current_slot();
        s.map(USER_VA, T1, true).unwrap();
        s.map_global(HIGH_BASE, T2, true).unwrap();
        s.switch(3, false);
        let slot3 = s.current_slot();
        s.map(USER_VA, T2, true).unwrap();
        s.switch(2, true);
        // Slot 2 grows elastically far beyond the old 52-table fixed cap (~409 table pages before filling).
        let mut k = 0u64;
        let err = loop {
            match s.map(k << 30, T1, true) {
                Ok(()) => k += 1,
                Err(e) => break e,
            }
        };
        assert_eq!((err, s.current_full()), (Error::Capacity, true));
        assert!(s.count(BOTTOM) > 200, "elastic pool must borrow across idle slots (got {})", s.count(BOTTOM));
        // Reclaim LRU inactive slot (PCID 1) first: slot 2 keeps all its shadows and PCID 3 survives!
        let (dropped, ready) = s.reclaim_inactive_for_capacity(3);
        assert_eq!((dropped, ready), (1 << slot1, true));
        assert_eq!(s.map(k << 30, T1, true), Ok(()));
        assert_eq!(s.descriptor(0), T1 | LEAF, "current slot stayed intact after LRU inactive reclaim");
        // Fill the remaining few pages, reclaim PCID 3, then hit true single-slot exhaustion -> empty current alone.
        loop {
            k += 1;
            if s.map(k << 30, T1, true).is_err() {
                break;
            }
        }
        let (dropped2, ready2) = s.reclaim_inactive_for_capacity(3);
        assert_eq!((dropped2, ready2), (1 << slot3, true));
        assert_eq!(s.map(k << 30, T1, true), Ok(()));
        loop {
            k += 1;
            if s.map(k << 30, T1, true).is_err() {
                break;
            }
        }
        // Now no inactive slot holds pages: reclaim returns none and empty_current_for_capacity empties slot 2 alone.
        assert_eq!(s.reclaim_inactive_for_capacity(3), (0, false));
        assert!(s.current_full());
        s.empty_current_for_capacity();
        assert_eq!(s.map(k << 30, T1, true), Ok(()));
        assert_eq!(s.descriptor(HIGH_BASE), T2 | LEAF);
        // With a test per-slot limit (`SUBPOOL_LIMIT`), capacity empties the current slot alone while keeping others.
        s.set_limits(0, 40);
        s.switch(1, false);
        s.map(USER_VA, T1, true).unwrap();
        s.switch(2, false);
        let mut r = 0u64;
        while s.map(0x4000_0000 + r * 0x20_0000, T1, true).is_ok() {
            r += 1;
        }
        assert_eq!(s.reclaim_inactive_for_capacity(3), (0, false));
        s.empty_current_for_capacity();
        assert_eq!(s.map(0x4000_0000 + r * 0x20_0000, T1, true), Ok(()));
        assert!(matches!(s.switch(1, true), Switch::Restored { .. }));
        assert_eq!(s.descriptor(USER_VA), T1 | LEAF);
    }

    /// Partial inactive reclaim (1–2 freed pages): `reclaim_inactive_for_capacity(3)` returns
    /// `(dropped != 0, ready == false)` and `current_full()` becomes `false` because `0 < shared_free_pages() < 3`.
    /// A 1–2 page install succeeds on retry without emptying the current slot, while a 3-page install that still
    /// returns `Error::Capacity` must fall back directly to `empty_current_for_capacity` (not gated on `current_full`).
    #[test]
    fn partial_reclaim_of_one_or_two_pages_recovers_or_empties_current() {
        let mut m = window();
        let mut s = space(&mut m, 704);
        s.init_slots(8);
        s.switch(2, false);
        // Seed slot 2 with an initial L0/L1/L2 chain at VA 0 so 2 MiB siblings need only 1 leaf table.
        s.map(0, T1, true).unwrap();
        // Fill slot 2 until exactly 2 free pages remain in the shared pool.
        let mut off = 0x20_0000u64;
        while s.shared_free_pages() > 2 {
            s.map(off, T1, true).unwrap();
            off += 0x20_0000;
        }
        assert_eq!(s.shared_free_pages(), 2);
        // Switch to slot 3 and attempt a fresh 3-table mapping: it consumes the last 2 pages (L1 + L2) and fails
        // on L3, leaving slot 3 owning exactly 2 pages and the shared pool at 0 free pages.
        s.switch(3, false);
        let slot3 = s.current_slot();
        assert_eq!(s.map(USER_VA, T2, true), Err(Error::Capacity));
        assert_eq!(s.shared_free_pages(), 0);
        // Return to slot 2: next mapping hits Capacity. Reclaiming inactive slot 3 frees only 2 pages (< 3),
        // so `dropped != 0`, `ready == false`, and `current_full() == false`!
        assert!(matches!(s.switch(2, true), Switch::Restored { .. }));
        assert_eq!(s.map(off, T1, true), Err(Error::Capacity));
        let (dropped, ready) = s.reclaim_inactive_for_capacity(3);
        assert_eq!((dropped, ready), (1 << slot3, false));
        assert_eq!(s.shared_free_pages(), 2);
        assert!(!s.current_full());
        // Case A: retrying a 1-page install (new 2 MiB leaf inside existing L2) succeeds without emptying slot 2.
        assert_eq!(s.map(off, T1, true), Ok(()));
        assert_eq!(s.descriptor(0), T1 | LEAF);
        assert_eq!(s.shared_free_pages(), 1);
        // Leave 1 page in inactive slot 4 so the next reclaim frees just 1 page (`dropped != 0, ready == false`).
        s.switch(4, false);
        let slot4 = s.current_slot();
        assert_eq!(s.map(USER_VA, T2, true), Err(Error::Capacity));
        assert_eq!(s.shared_free_pages(), 0);
        assert!(matches!(s.switch(2, true), Switch::Restored { .. }));
        // Case B: a 3-page install (fresh L0 entry) still returns `Error::Capacity` even after reclaiming 1 page,
        // and `empty_current_for_capacity` recovers cleanly.
        let fresh_l0 = 1u64 << 39;
        assert_eq!(s.map(fresh_l0, T1, true), Err(Error::Capacity));
        let (dropped2, ready2) = s.reclaim_inactive_for_capacity(3);
        assert_eq!((dropped2, ready2), (1 << slot4, false));
        assert_eq!(s.shared_free_pages(), 1);
        assert!(!s.current_full());
        assert_eq!(s.map(fresh_l0, T1, true), Err(Error::Capacity));
        s.empty_current_for_capacity();
        assert_eq!(s.map(fresh_l0, T1, true), Ok(()));
    }

    /// A reset labelled with the current PCID: the next no-flush load of it keeps the (refilled) tables.
    #[test]
    fn a_reset_keeps_the_current_pcid() {
        let mut m = window();
        let mut s = slotted(&mut m, 8);
        s.switch(1, false);
        s.reset(1);
        s.map(USER_VA, T1, true).unwrap();
        assert_eq!(s.switch(1, true), Switch::Kept { slot: s.current_slot() });
        assert_eq!(s.descriptor(USER_VA), T1 | LEAF);
    }

    #[test]
    fn code_save_scales_with_subpool_size() {
        let mut m = window();
        let mut s = slotted(&mut m, 8);
        // Default pool size has sub_pool_size >= 256, using large 49-page code save (16384 entries).
        assert!(s.sub_pool_size() >= 256);
        assert_eq!(s.save_pages(), 1 + CODE_SAVE_PAGES_LARGE);
        let (_, cap_large) = s.code_save(0).expect("code save in slotted mode");
        assert_eq!(cap_large, CODE_SAVE_LARGE_CAP);

        // Small sub-pool limit (< 256 pages) keeps the compact 13-page code save (4096 entries).
        s.set_limits(0, SUBPOOL_MIN);
        assert_eq!(s.sub_pool_size(), SUBPOOL_MIN);
        assert_eq!(s.save_pages(), 1 + CODE_SAVE_PAGES);
        let (_, cap_small) = s.code_save(0).expect("code save with small limit");
        assert_eq!(cap_small, CODE_SAVE_SMALL_CAP);
    }

    #[test]
    fn valid_table_fill_in_and_map_returning_match_existing_paths() {
        let mut m = window();
        let mut s = space(&mut m, POOL_MIN_PAGES);
        let (old0, new0) = s.map_returning(USER_VA, T1, false, false).unwrap();
        assert_eq!((old0, new0), (0, T1 | LEAF | READ_ONLY));
        let (old1, new1) = s.map_returning(USER_VA, T1, true, false).unwrap();
        assert_eq!((old1, new1), (new0, T1 | LEAF));
        let (table, valid) = s.valid_table(USER_VA, 0..16).unwrap().unwrap();
        assert_eq!(valid[0] & 3, 2);
        let mut entries = [Fill { index: 2, target: T2, writable: true, global: false, written: false }];
        assert_eq!(s.fill_in(table, USER_VA, &mut entries), 1);
        assert!(entries[0].written);
        assert_eq!(s.descriptor(USER_VA + 4096), T2 | LEAF);
    }

    /// `reset_current_and_kept` clears the kept half (`UPPER_ROOT`, `TOP`, `NOT_ALL_GLOBAL`, `LISTED`) and the
    /// current slot (`LOWER_ROOT`, `USER_LOWER_ROOT`, `USER_UPPER_ROOT`, `COMPAT_L1`, `BOTTOM`, `GLOBALS`) while
    /// preserving inactive slots' saved roots, sub-pools, `SLOT_GLOBALS`, `SLOT_COMPAT`, and `CODE_SAVE` pages.
    #[test]
    fn reset_current_and_kept_preserves_inactive_slots_and_code_save() {
        let mut m = window();
        let alias = (crate::execution::GUEST_STATE_SLOT.start >> 39 & 511) as usize;
        m[LOWER_ROOT / 8 + 256] = 0x1111;
        m[USER_LOWER_ROOT / 8 + 256] = 0x2222;
        m[UPPER_ROOT / 8 + alias] = 0x3333;
        m[USER_UPPER_ROOT / 8 + alias] = 0x4444;

        let mut s = slotted(&mut m, 4);
        // Populate slot A (key 10): lower supervisor global, user lower (<4 GiB for COMPAT_L1), user upper, and CODE_SAVE.
        assert!(matches!(s.switch(10, false), Switch::New { .. }));
        let slot_a = s.current_slot();
        s.map_global(0x10_0000, T1, true).unwrap();
        s.user = true;
        s.map(0x20_0000, T2, false).unwrap();
        s.map(HIGH_BASE + 0x30_0000, T1, true).unwrap();
        s.user = false;
        let (save_a, _) = s.code_save(slot_a).unwrap();
        unsafe {
            save_a.write(42);
            save_a.add(1).write(0xdead_beef_cafe_babe);
        }
        // Populate kept half with both global and non-global shadows (and force NOT_ALL_GLOBAL = 1).
        s.map_global(HIGH_BASE + 0x10_0000, T1, true).unwrap();
        s.map(HIGH_BASE + 0x10_1000, T2, false).unwrap();

        // Switch to slot B (key 20): slot A is now saved inactive.
        assert!(matches!(s.switch(20, false), Switch::New { .. }));
        let slot_b = s.current_slot();
        assert_ne!(slot_a, slot_b);
        s.map_global(0x40_0000, T2, true).unwrap();
        s.user = true;
        s.map(0x50_0000, T1, true).unwrap();
        s.map(HIGH_BASE + 0x60_0000, T2, false).unwrap();
        s.user = false;
        s.map(HIGH_BASE + 0x10_2000, T2, false).unwrap();
        s.set(STATE_OFFSET, NOT_ALL_GLOBAL, 1);

        let a_nsaved = s.record(slot_a, SLOT_NSAVED);
        let a_count = s.record(slot_a, SLOT_COUNT);
        let a_globals = s.record(slot_a, SLOT_GLOBALS);
        let a_compat0 = s.record(slot_a, SLOT_COMPAT);
        assert_ne!(a_nsaved, u64::MAX);
        assert!(a_count > 0 && a_globals != 0 && a_compat0 != 0);

        s.tlb.0.clear();
        assert_eq!(s.reset_current_and_kept(20), slot_b);
        assert_eq!(s.tlb.0, [ALL]);

        // Kept half and current slot B are completely cleared; state words reset cleanly.
        assert_eq!(s.count(TOP), 0);
        assert_eq!(s.count(BOTTOM), 0);
        assert_eq!(s.get(STATE_OFFSET, NOT_ALL_GLOBAL), 0);
        assert_eq!(s.get(STATE_OFFSET, LISTED), 0);
        assert_eq!(s.get(STATE_OFFSET, GLOBALS), 0);
        assert_eq!(s.current_label(), 21);
        assert_eq!(s.descriptor(HIGH_BASE + 0x10_0000), 0);
        assert_eq!(s.descriptor(HIGH_BASE + 0x10_2000), 0);
        assert_eq!(s.descriptor(0x40_0000), 0);
        s.user = true;
        assert_eq!(s.descriptor(0x50_0000), 0);
        assert_eq!(s.descriptor(HIGH_BASE + 0x60_0000), 0);
        s.user = false;
        assert_eq!(s.get(COMPAT_L1, 0), 0);

        // Private region and guest-state alias entries stayed untouched.
        assert_eq!(s.get(LOWER_ROOT, 256), 0x1111);
        assert_eq!(s.get(USER_LOWER_ROOT, 256), 0x2222);
        assert_eq!(s.get(UPPER_ROOT, alias), 0x3333);
        assert_eq!(s.get(USER_UPPER_ROOT, alias), 0x4444);

        // Inactive slot A's metadata and CODE_SAVE are untouched.
        assert_eq!(s.record(slot_a, SLOT_PCID), 11);
        assert_eq!(s.record(slot_a, SLOT_NSAVED), a_nsaved);
        assert_eq!(s.record(slot_a, SLOT_COUNT), a_count);
        assert_eq!(s.record(slot_a, SLOT_GLOBALS), a_globals);
        assert_eq!(s.record(slot_a, SLOT_COMPAT), a_compat0);
        unsafe {
            assert_eq!(save_a.read(), 42);
            assert_eq!(save_a.add(1).read(), 0xdead_beef_cafe_babe);
        }

        // Re-populating kept half and switching back to slot A restores all of A's shadows cleanly.
        s.map_global(HIGH_BASE + 0x10_0000, T2, false).unwrap();
        assert_eq!(s.switch(10, true), Switch::Restored { slot: slot_a, dropped: 0 });
        assert_eq!(s.descriptor(HIGH_BASE + 0x10_0000), T2 | LEAF | READ_ONLY);
        assert_eq!(s.descriptor(0x10_0000), T1 | LEAF);
        assert_eq!(s.get(STATE_OFFSET, GLOBALS), a_globals);
        assert_eq!(s.get(COMPAT_L1, 0), a_compat0);
        s.user = true;
        assert_eq!(s.descriptor(0x20_0000), T2 | LEAF | READ_ONLY);
        assert_eq!(s.descriptor(HIGH_BASE + 0x30_0000), T1 | LEAF);
        s.user = false;

        // Single-slot mode falls back to a full reset and keeps the label.
        let mut s1 = slotted(&mut m, 1);
        s1.map(0x10_0000, T1, true).unwrap();
        s1.map_global(HIGH_BASE, T2, false).unwrap();
        assert_eq!(s1.reset_current_and_kept(7), 0);
        assert_eq!((s1.used(), s1.current_label(), s1.descriptor(0x10_0000), s1.descriptor(HIGH_BASE)), (0, 8, 0, 0));

        // Slotted mode without an upper half (`!upper`) also falls back to a full reset (dropping inactive slots).
        let mut s_no_upper = slotted(&mut m, 4);
        assert!(matches!(s_no_upper.switch(10, false), Switch::New { .. }));
        let slot0 = s_no_upper.current_slot();
        s_no_upper.map(0x10_0000, T1, true).unwrap();
        assert!(matches!(s_no_upper.switch(20, false), Switch::New { .. }));
        s_no_upper.map(0x20_0000, T2, true).unwrap();
        s_no_upper.upper = false;
        assert_eq!(s_no_upper.reset_current_and_kept(20), s_no_upper.current_slot());
        assert_eq!(
            (s_no_upper.used(), s_no_upper.current_label(), s_no_upper.record(slot0, SLOT_PCID), s_no_upper.descriptor(0x20_0000)),
            (0, 21, 0, 0),
        );
    }

    #[test]
    fn dedicated_roots_retains_slot_roots_and_issues_targeted_maintenance() {
        #[derive(Default, Debug, PartialEq)]
        enum Ev {
            #[default]
            All,
            Slot(usize),
            KeptAndSlot(usize),
            Promote(usize, Vec<u64>, bool),
            Switch(usize, usize, bool, bool, bool, bool, Vec<u64>),
        }
        #[derive(Default)]
        struct Dedicated(Vec<Ev>);
        impl Maintenance for Dedicated {
            fn dedicated_roots(&self) -> bool {
                true
            }
            fn publish(&mut self) {}
            fn invalidate(&mut self, _va: u64) {}
            fn invalidate_all(&mut self) {
                self.0.push(Ev::All);
            }
            fn invalidate_slot(&mut self, slot: usize) {
                self.0.push(Ev::Slot(slot));
            }
            fn invalidate_kept_and_slot(&mut self, slot: usize) {
                self.0.push(Ev::KeptAndSlot(slot));
            }
            fn promote_slot_sup(&mut self, slot: usize, old_lower_vas: &[u64], flush_shared_all: bool) {
                self.0.push(Ev::Promote(slot, old_lower_vas.to_vec(), flush_shared_all));
            }
            fn finish_switch(
                &mut self,
                old_slot: usize,
                new_slot: usize,
                retained: bool,
                old_own_sup: bool,
                new_own_sup: bool,
                sup_flush_all: bool,
                sup_vas: &[u64],
            ) {
                self.0.push(Ev::Switch(
                    old_slot,
                    new_slot,
                    retained,
                    old_own_sup,
                    new_own_sup,
                    sup_flush_all,
                    sup_vas.to_vec(),
                ));
            }
        }
        let mut m = window();
        let mut s = Space {
            window: m.as_mut_ptr().cast(),
            ipa: IPA,
            pool_pages: 512,
            upper: true,
            user: false,
            tlb: Dedicated::default(),
        };
        s.init_slots(4);
        s.tlb.0.clear();

        // Populate slot 0 (PCID 0) with lower + compat user + non-global upper shadow.
        s.map(0x10_0000, T1, true).unwrap();
        s.user = true;
        s.map(0x20_0000, T2, false).unwrap();
        s.user = false;
        let ng_va = HIGH_BASE + 0x5000;
        s.map(ng_va, T1, true).unwrap();
        let slot0_lower0 = s.get(bank_root(0, LOWER_ROOT), 0);
        let slot0_compat0 = s.get(bank_root(0, COMPAT_L1), 0);
        assert_ne!(slot0_lower0, 0);
        assert_ne!(slot0_compat0, 0);

        // Switch to PCID 10 (slot 1): passes both ng_va and slot 0's lower VA (0x10_0000) for targeted
        // TLBI VAE1 under the shared supervisor ASID, leaves slot 0's dedicated roots intact, and never
        // flushes the shared supervisor ASID whole.
        assert_eq!(s.switch(10, true), Switch::New { slot: 1, evicted: false, dropped: 1 << 1 });
        assert_eq!(
            s.tlb.0,
            vec![Ev::Switch(0, 1, false, false, false, false, vec![ng_va, 0x10_0000])],
        );
        assert_eq!(s.get(bank_root(0, LOWER_ROOT), 0), slot0_lower0);
        assert_eq!(s.get(bank_root(0, COMPAT_L1), 0), slot0_compat0);
        assert_eq!(s.descriptor(0x10_0000), 0);
        s.map(0x30_0000, T2, true).unwrap();
        let slot1_lower0 = s.get(bank_root(1, LOWER_ROOT), 0);
        assert_ne!(slot1_lower0, 0);

        // Switch back to PCID 0 (keep=true): Restored with retained=true, zero root copies, and only
        // slot 1's lower VA (0x30_0000) invalidated under the shared supervisor ASID.
        s.tlb.0.clear();
        assert_eq!(s.switch(0, true), Switch::Restored { slot: 0, dropped: 0 });
        assert_eq!(s.tlb.0, vec![Ev::Switch(1, 0, true, false, false, false, vec![0x30_0000])]);
        // Exceeding SUP_LOWER_MAX on slot 0 promotes it to its own supervisor ASID; if non-global
        // UPPER_ROOT entries were installed while on sup_shared, flush_shared_all is true so they
        // cannot leak into another slot's sup_shared.
        s.map(HIGH_BASE + 0x9000, T2, true).unwrap();
        s.tlb.0.clear();
        for i in 1..=SUP_LOWER_MAX {
            s.map(0x10_0000 + (i as u64) * 4096, T1, true).unwrap();
        }
        assert!(matches!(s.tlb.0.as_slice(), [Ev::Promote(0, vas, true)] if vas.len() == SUP_LOWER_MAX));
        s.tlb.0.clear();
        assert_eq!(s.switch(10, true), Switch::Restored { slot: 1, dropped: 0 });
        assert_eq!(s.tlb.0, vec![Ev::Switch(0, 1, true, true, false, false, vec![HIGH_BASE + 0x9000])]);
        assert_eq!(s.switch(0, true), Switch::Restored { slot: 0, dropped: 0 });
        assert_eq!(s.descriptor(0x10_0000), T1 | LEAF);
        s.user = true;
        assert_eq!(s.descriptor(0x20_0000), T2 | LEAF | READ_ONLY);
        s.user = false;
        assert_eq!(s.get(bank_root(1, LOWER_ROOT), 0), slot1_lower0);

        // reset_current_and_kept invalidates kept+slot 0 only, preserving slot 1's roots.
        s.tlb.0.clear();
        assert_eq!(s.reset_current_and_kept(0), 0);
        assert_eq!(s.tlb.0, vec![Ev::KeptAndSlot(0)]);
        assert_eq!(s.get(bank_root(0, LOWER_ROOT), 0), 0);
        assert_eq!(s.get(bank_root(1, LOWER_ROOT), 0), slot1_lower0);

        // drop_pcid on inactive slot 1 empties slot 1's dedicated roots.
        assert_eq!(s.drop_pcid(10), 1 << 1);
        assert_eq!(s.get(bank_root(1, LOWER_ROOT), 0), 0);

        // empty_current_for_capacity invalidates only the current slot.
        s.tlb.0.clear();
        assert_eq!(s.empty_current_for_capacity(), 0);
        assert_eq!(s.tlb.0, vec![Ev::Slot(0)]);
    }
}
