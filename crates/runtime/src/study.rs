//! PCID gain study (`pcid-study` builds only; measurement, never a default build): what a (CR3, PCID) design could keep.
//! It models the TLB a PCID Linux guest would have: [`SPACES`] address spaces by CR3 value (found, else taken round-robin,
//! as Linux takes its 6 dynamic ASIDs), each one set, or with `PTI` true a kernel and a
//! user set (page-table isolation: the two roots differ in bit 12), plus one set for the kept half's global shadows.
//! A set holds, by 2 MiB region, which 4 KiB pages had a shadow, by space and read/write. A load of another CR3 keeps
//! the old sets. What a PCID guest's TLB loses too clears them: a load of the current CR3 (both sets of the space), a
//! load of a kernel-only root (the space left: Linux flushes a lazily held space that way, at exit too, so a reused root
//! is not taken for the old space on this vCPU), a global flush, INVLPG, a #PF, and every shadow reset a CR3 load did
//! not cause. A shadow miss whose page is still in the set is a refill. A block revalidation is a refill when the block
//! was last current in an epoch of the current set, after that set's last clear ([`Head::born`], the ring). Refills are
//! work a CR3 load caused and PCID would spare; the resident entry holding one is charged (`Control::pcid_study`,
//! [`natemu_abi::execution::cache::pcid_study`]). An upper bound: no table pool limit, and a flush of a space another
//! vCPU holds unloaded is not seen (Linux catches up by generation when it loads it again).
#[cfg(feature = "pcid-study")]
mod on {
    use crate::cache;
    use natemu_abi::execution::cache::{PCID_STUDY, pcid_study::*};
    use natemu_abi::execution::perf::*;

    /// Page-table isolation modelled (a kernel and a user set per space): false; set it true to study a PTI guest.
    pub(super) const PTI: bool = false;
    const SPACES: usize = 6;
    const SLOTS: usize = 2 * SPACES;
    const GLOBAL_SET: usize = SLOTS;
    const ENTRIES: usize = 4096;
    const LIMIT: u64 = 3072;
    const RING: usize = 1 << 16;
    const TABLES: usize = 4096 + RING;
    /// Buckets a refill's entry would keep (or that are another matter), and the ones a refill itself is.
    const KEPT: u64 = 1 << HOST | 1 << HALTED | 1 << MAILBOX | 1 << SHOOTDOWN | 1 << TLB | 1 << SYSTEM | 1 << DELIVERY | 1 << PLACE;
    const OWN: u64 = 1 << REVALIDATE | 1 << SHADOW | 1 << LOOKUP;
    #[repr(C)]
    struct Region {
        /// `generation << 32 | 1 << 31 | region`; another generation's is free.
        tag: u64,
        bits: [[u64; 8]; 4],
    }
    const EVICT_LARGE: u32 = 1;
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct EvictEntry {
        rip: u64,
        context: u64,
        prev_epoch: u64,
        id: u32,
        epoch_gen: u32,
        guest_bytes: u32,
        flags: u32,
    }
    const EVICT_WAYS: usize = 4;
    const EVICT_SETS: usize = 16384;
    const EVICT_SET_WORDS: usize = EVICT_SETS / 64;
    const EVICTS_OFFSET: usize = TABLES + (SLOTS + 1) * ENTRIES * size_of::<Region>();

    #[repr(C)]
    struct Head {
        current: u64,
        next: u64,
        /// A CR3 load's own full reset is under way: no set is cleared.
        hold: u64,
        entry: u64,
        flags: u64,
        kind: u64,
        kept: u64,
        own: u64,
        last: u64,
        cr3: [u64; SPACES],
        taken: [u64; SPACES],
        generation: [u64; SLOTS + 1],
        used: [u64; SLOTS + 1],
        /// The epoch each set was last cleared for code at.
        born: [u64; SLOTS],
        /// Monotonic generation for `EvictEntry` table (`0` unused; bumped on global flush / reset).
        evict_gen: u32,
        _evict_pad: u32,
        /// 2 MiB region filters and non-empty set bitmap for `EvictEntry` invalidation on `INVLPG`/`#PF`.
        evict_regions: [u64; 16],
        evict_large_regions: [u64; 16],
        evict_set_bits: [u64; EVICT_SET_WORDS],
    }
    const _: () = assert!(size_of::<Head>() <= 4096);
    const _: () = assert!(
        EVICTS_OFFSET + EVICT_SETS * EVICT_WAYS * size_of::<EvictEntry>()
            <= natemu_abi::execution::cache::PCID_STUDY_BYTES
    );
    fn head() -> &'static mut Head {
        // SAFETY: this vCPU's lookup area; only its resident touches the study's part.
        unsafe { &mut *cache::lookup_area::<Head>(PCID_STUDY) }
    }
    /// The set current in each of the last [`RING`] epochs.
    fn ring(epoch: u64) -> *mut u8 {
        unsafe { cache::lookup_area::<u8>(PCID_STUDY + 4096).add(epoch as usize % RING) }
    }
    fn table(slot: usize) -> *mut Region {
        unsafe { cache::lookup_area::<Region>(PCID_STUDY + TABLES).add(slot * ENTRIES) }
    }
    fn count() -> &'static mut [u64; COUNT] {
        &mut cache::control().pcid_study
    }
    fn clear(slot: usize) {
        let h = head();
        (h.generation[slot], h.used[slot]) = (h.generation[slot] + 1, 0);
    }
    /// The space's sets go, for shadows and (from `epoch` on) for code.
    fn clear_space(space: usize, epoch: u64) {
        for slot in [2 * space, 2 * space + 1] {
            clear(slot);
            head().born[slot] = epoch;
        }
    }
    fn key(cr3: u64) -> u64 {
        if PTI { cr3 & !0x1000 } else { cr3 }
    }
    /// The region record of `va` in `slot`, made when `make` (none when the set is full).
    fn region(slot: usize, va: u64, make: bool) -> Option<&'static mut Region> {
        let h = head();
        let r = va >> 21 & 0x7ff_ffff;
        let tag = (h.generation[slot] + 1) << 32 | 1 << 31 | r;
        let mut i = (r.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 52) as usize;
        loop {
            // SAFETY: inside the slot's table.
            let e = unsafe { &mut *table(slot).add(i) };
            if e.tag == tag {
                return Some(e);
            }
            if e.tag >> 32 != tag >> 32 {
                if !make {
                    return None;
                }
                if h.used[slot] >= LIMIT {
                    count()[FULL] += 1;
                    return None;
                }
                h.used[slot] += 1;
                count()[PEAK] = count()[PEAK].max(h.used[slot]);
                (e.tag, e.bits) = (tag, [[0; 8]; 4]);
                return Some(e);
            }
            i = (i + 1) & (ENTRIES - 1);
        }
    }
    fn held(slot: usize, va: u64, kind: usize) -> bool {
        let p = (va >> 12 & 511) as usize;
        region(slot, va, false).is_some_and(|e| e.bits[kind][p / 64] >> (p % 64) & 1 != 0)
    }
    fn hold(slot: usize, va: u64, kind: usize) {
        let p = (va >> 12 & 511) as usize;
        if let Some(e) = region(slot, va, true) {
            e.bits[kind][p / 64] |= 1 << (p % 64);
        }
    }
    /// The set a shadow of `va` belongs to: the kept half's global ones outlive CR3 loads today.
    fn data_slot(user: bool, va: u64, global: bool) -> usize {
        if global && !user && va >= natemu_abi::shadow::HIGH_BASE { GLOBAL_SET } else { head().current as usize }
    }
    /// A CR3 load, before its flush (which moves the epoch). `kernel_only`: the new root maps no user half.
    pub fn cr3(old: u64, new: u64, kernel_only: impl FnOnce() -> bool) {
        let h = head();
        let epoch = cache::control().epoch + 1;
        let space = h.current as usize / 2;
        h.last = if old == new {
            clear_space(space, epoch);
            SAME
        } else if key(old) == key(new) {
            h.current = (2 * space + (new >> 12 & 1) as usize) as u64;
            KNOWN
        } else {
            if kernel_only() {
                clear_space(space, epoch);
                count()[LAZY] += 1;
            }
            let half = if PTI { (new >> 12 & 1) as usize } else { 0 };
            if let Some(k) = (0..SPACES).find(|&k| h.taken[k] != 0 && h.cr3[k] == key(new)) {
                h.current = (2 * k + half) as u64;
                KNOWN
            } else {
                h.next = (h.next + 1) % SPACES as u64;
                let k = h.next as usize;
                (h.cr3[k], h.taken[k], h.current) = (key(new), 1, (2 * k + half) as u64);
                clear_space(k, epoch);
                NEW
            }
        } as u64;
        unsafe { ring(epoch).write(h.current as u8) };
        count()[h.last as usize] += 1;
    }
    /// The flush took `ticks` (`global`: no CR3 load, every set goes; the epoch has moved).
    pub fn flushed(global: bool, ticks: u64) {
        if global {
            let epoch = cache::control().epoch;
            (0..SPACES).for_each(|k| clear_space(k, epoch));
            clear(GLOBAL_SET);
            unsafe { ring(epoch).write(head().current as u8) };
        } else {
            count()[TLB_TICKS + head().last as usize] += ticks;
        }
    }
    pub fn holding(on: bool) {
        head().hold = on as u64;
    }
    /// Every shadow went (capacity, a peer's request, a device change): a PCID design loses them too. Blocks stay current.
    pub fn reset() {
        if head().hold == 0 {
            (0..=SLOTS).for_each(clear);
        }
    }
    /// INVLPG drops the shadows of the address's 2 MiB range (`large`), a #PF those of its page.
    pub fn invalidated(va: u64, large: bool) {
        let space = head().current as usize / 2;
        for slot in [2 * space, 2 * space + 1, GLOBAL_SET] {
            if let Some(e) = region(slot, va, false) {
                let p = (va >> 12 & 511) as usize;
                e.bits.iter_mut().for_each(|b| if large { *b = [0; 8] } else { b[p / 64] &= !(1 << (p % 64)) });
            }
        }
    }
    /// A data access found no shadow it could use (`old`: the descriptor there) and its walk succeeded.
    pub fn missed(user: bool, va: u64, write: bool, global: bool, old: u64) {
        if old & 1 != 0 && !(write && old & natemu_abi::shadow::READ_ONLY != 0) {
            return;
        }
        let slot = data_slot(user, va, global);
        let refill = held(slot, va, 2 * !user as usize + write as usize);
        count()[DATA + if !refill { FIRST } else if slot == GLOBAL_SET { REFILL_GLOBAL } else { REFILL }] += 1;
        head().flags |= if refill { 1 } else { 4 };
    }
    pub fn installed(user: bool, va: u64, writable: bool, global: bool) {
        let slot = data_slot(user, va, global);
        hold(slot, va, 2 * !user as usize);
        if writable {
            hold(slot, va, 2 * !user as usize + 1);
        }
    }
    /// A block not current, last current in epoch `checked` (0: cut since), was found mapped as before.
    pub fn revalidated(checked: u64, global: bool) {
        let h = head();
        let refill = !global
            && checked != 0
            && cache::control().epoch - checked < RING as u64
            && unsafe { ring(checked).read() } as u64 == h.current
            && checked >= h.born[h.current as usize];
        count()[CODE + if refill { REFILL } else { FIRST }] += 1;
        h.flags |= if refill { 2 } else { 8 };
    }
    fn evict_set_idx(id: u32, rip: u64, context: u64) -> usize {
        let mut h = rip ^ context.rotate_left(23) ^ (u64::from(id)).rotate_left(41);
        h = h.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        ((h >> (64 - EVICT_SETS.trailing_zeros())) as usize) & (EVICT_SETS - 1)
    }
    fn evict_set_at(set: usize) -> &'static mut [EvictEntry] {
        // SAFETY: `EVICTS_OFFSET + EVICT_SETS * EVICT_WAYS * size_of::<EvictEntry>() <= PCID_STUDY_BYTES` is asserted above.
        unsafe {
            let base = cache::lookup_area::<EvictEntry>(PCID_STUDY + EVICTS_OFFSET)
                .add(set * EVICT_WAYS);
            core::slice::from_raw_parts_mut(base, EVICT_WAYS)
        }
    }
    fn evict_set(id: u32, rip: u64, context: u64) -> &'static mut [EvictEntry] {
        evict_set_at(evict_set_idx(id, rip, context))
    }
    fn evict_region_bit(va: u64) -> (usize, u64) {
        let r = va >> 21;
        (((r % 1024) / 64) as usize, 1u64 << (r % 64))
    }
    fn cur_evict_gen() -> u32 {
        let h = head();
        if h.evict_gen == 0 {
            h.evict_gen = 1;
        }
        h.evict_gen
    }
    pub fn clear_all_evicts() {
        let h = head();
        let next = h.evict_gen.wrapping_add(1);
        h.evict_gen = if next == 0 { 1 } else { next };
        h.evict_regions = [0; 16];
        h.evict_large_regions = [0; 16];
        h.evict_set_bits = [0; EVICT_SET_WORDS];
    }
    pub fn note_cr3_evict(
        id: u32,
        rip: u64,
        context: u64,
        old_epoch: u64,
        guest_bytes: u32,
        large: bool,
    ) {
        if id == 0 || old_epoch == 0 {
            return;
        }
        let g = cur_evict_gen();
        let set = evict_set_idx(id, rip, context);
        let h = head();
        h.evict_set_bits[set / 64] |= 1u64 << (set % 64);
        let last = rip.wrapping_add(u64::from(guest_bytes).max(1) - 1);
        for va in [rip, last] {
            let (w, bit) = evict_region_bit(va);
            h.evict_regions[w] |= bit;
            if large {
                h.evict_large_regions[w] |= bit;
            }
        }
        let ways = evict_set_at(set);
        let flags = if large { EVICT_LARGE } else { 0 };
        let mut empty = None;
        for (w, e) in ways.iter_mut().enumerate() {
            if e.epoch_gen != g || e.prev_epoch == 0 {
                empty.get_or_insert(w);
            } else if e.id == id && e.rip == rip && e.context == context {
                e.prev_epoch = old_epoch;
                e.guest_bytes = guest_bytes;
                e.flags = flags;
                return;
            }
        }
        let w = empty.unwrap_or((id as usize) & (EVICT_WAYS - 1));
        ways[w] = EvictEntry {
            rip,
            context,
            prev_epoch: old_epoch,
            id,
            epoch_gen: g,
            guest_bytes,
            flags,
        };
    }
    pub fn clear_cr3_evict_id(id: u32, rip: u64, context: u64) {
        if id == 0 {
            return;
        }
        let g = cur_evict_gen();
        for e in evict_set(id, rip, context).iter_mut() {
            if e.epoch_gen == g && e.id == id && e.rip == rip && e.context == context {
                e.prev_epoch = 0;
            }
        }
    }
    /// Clears any saved CR3 eviction history whose linear page (or 2 MiB region if `L1_LARGE`)
    /// covers `address`, including entries already evicted from `L1` by `tlb(false)`.
    pub fn clear_cr3_evicts_at(address: u64) {
        let g = cur_evict_gen();
        let h = head();
        let page = address >> 12;
        let r = address >> 21;
        let (rw, rbit) = evict_region_bit(address);
        if (h.evict_regions[rw] & rbit) == 0 && (h.evict_large_regions[rw] & rbit) == 0 {
            return;
        }
        for (word_idx, word) in h.evict_set_bits.iter_mut().enumerate() {
            let mut bits = *word;
            while bits != 0 {
                let tz = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let set = word_idx * 64 + tz;
                let mut any_live = false;
                for e in evict_set_at(set).iter_mut() {
                    if e.epoch_gen == g && e.prev_epoch != 0 {
                        let last = e.rip.wrapping_add(u64::from(e.guest_bytes).max(1) - 1);
                        let matches_page = (e.rip >> 12) == page || (last >> 12) == page;
                        let matches_large = (e.flags & EVICT_LARGE != 0)
                            && ((e.rip >> 21) == r || (last >> 21) == r);
                        if matches_page || matches_large {
                            e.prev_epoch = 0;
                        } else {
                            any_live = true;
                        }
                    }
                }
                if !any_live {
                    *word &= !(1u64 << tz);
                }
            }
        }
    }
    pub fn on_fill_l1(id: u32, rip: u64, context: u64, global: bool, current_epoch: u64) {
        let g = cur_evict_gen();
        let mut prev_epoch = 0;
        for e in evict_set(id, rip, context).iter_mut() {
            if e.epoch_gen == g && e.id == id && e.rip == rip && e.context == context && e.prev_epoch != 0 {
                if current_epoch > e.prev_epoch {
                    prev_epoch = e.prev_epoch;
                }
                e.prev_epoch = 0;
                break;
            }
        }
        revalidated(prev_epoch, global);
    }
    /// Every bucket switch (`from` ran for `ticks`): a resident entry runs from leaving `GUEST` to entering it.
    #[inline(always)]
    pub fn switched(from: u64, to: u64, t: u64, ticks: u64) {
        let h = head();
        if from == GUEST {
            (h.entry, h.flags, h.kind, h.kept, h.own) = (t, 0, to, 0, 0);
            return;
        }
        if 1 << from.min(63) & KEPT != 0 {
            h.kept += ticks;
        }
        if 1 << from.min(63) & OWN != 0 {
            h.own += ticks;
        }
        if to == GUEST && h.flags != 0 {
            let k = if h.flags & 2 != 0 {
                ENTRY_CODE
            } else if h.flags & 1 != 0 {
                ENTRY_DATA
            } else if h.flags & 8 != 0 {
                ENTRY_CODE_FIRST
            } else {
                ENTRY_DATA_FIRST
            };
            let gone = h.kind == MISS || h.kind == LINK || h.kind == ABORT;
            count()[k] += 1;
            count()[k + 1] += if gone { t.wrapping_sub(h.entry).saturating_sub(h.kept) } else { h.own };
            count()[k + 2] += h.own;
            h.flags = 0;
        }
    }
}
#[cfg(feature = "pcid-study")]
pub use on::*;

#[cfg(not(feature = "pcid-study"))]
mod off {
    #[inline(always)]
    pub fn cr3(_: u64, _: u64, _: impl FnOnce() -> bool) {}
    #[inline(always)]
    pub fn flushed(_: bool, _: u64) {}
    #[inline(always)]
    pub fn holding(_: bool) {}
    #[inline(always)]
    pub fn reset() {}
    #[inline(always)]
    pub fn invalidated(_: u64, _: bool) {}
    #[inline(always)]
    pub fn missed(_: bool, _: u64, _: bool, _: bool, _: u64) {}
    #[inline(always)]
    pub fn installed(_: bool, _: u64, _: bool, _: bool) {}
    #[allow(dead_code)]
    #[inline(always)]
    pub fn revalidated(_: u64, _: bool) {}
    #[inline(always)]
    pub fn clear_all_evicts() {}
    #[inline(always)]
    pub fn note_cr3_evict(_: u32, _: u64, _: u64, _: u64, _: u32, _: bool) {}
    #[inline(always)]
    pub fn clear_cr3_evict_id(_: u32, _: u64, _: u64) {}
    #[inline(always)]
    pub fn clear_cr3_evicts_at(_: u64) {}
    #[inline(always)]
    pub fn on_fill_l1(_: u32, _: u64, _: u64, _: bool, _: u64) {}
}
#[cfg(not(feature = "pcid-study"))]
pub use off::*;
