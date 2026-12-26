//! Non-PCID (`CR4.PCIDE == 0`) per-slot page-table entry record and top-down validator.
//!
//! When `CR4.PCIDE == 0`, each slot holds retained lower-half/user shadows, a saved user code TLB,
//! and slot-scoped `page_record` entries for a specific CR3 root and paging controls. Before reusing
//! any retained slot across a `MOV CR3`, every `USED` entry recorded for that slot is compared top-down
//! (`L4 -> L3 -> L2 -> L1` with read barriers between levels) against guest RAM after a full barrier.
//!
//! L1 leaf entries are grouped by 4 KiB guest page-table page (`PtPage`) allocated from a shared
//! pool across all `SLOTS` slots (`PT_POOL_CAP = 2048` pages = up to 4 GiB / 1,048,576 L1 entries,
//! demand-paged by the OS). When controls, L4, L3, and L2 are all valid and at most `REPAIR_MAX`
//! non-aliased L1 leaves differ (or were mixed), `validate` surgically removes those L1 entries and
//! returns their canonical 4 KiB VAs so the caller can unmap only those pages instead of wiping the
//! entire retained slot.

pub const SLOTS: usize = crate::shadow::SLOTS_MAX;

pub const STATE_EMPTY: u8 = 0;
pub const STATE_ACTIVE: u8 = 1;
pub const STATE_UNRETAINABLE: u8 = 2;

pub const L4_CAP: usize = 64;
pub const L3_CAP: usize = 256;
pub const L3_HASH: usize = 512;
pub const L2_CAP: usize = 2048;
pub const L2_HASH: usize = 4096;

/// Shared pool of 4 KiB guest L1 page-table records across all slots (up to 4 GiB of 4 KiB leaves).
pub const PT_POOL_CAP: usize = 2048;
/// Maximum distinct guest L1 PT pages tracked by a single slot (matches `L2_CAP`).
pub const SLOT_PT_CAP: usize = 2048;
pub const SLOT_PT_HASH: usize = 4096;
/// Maximum changed/mixed non-aliased L1 leaves surgically unmapped before falling back to a full slot empty.
pub const REPAIR_MAX: usize = 64;

const VA_KEY_MASK: u64 = (1u64 << 36) - 1;
const VA_KEY_L2_MASK: u64 = (1u64 << 27) - 1;
const FLAG_USED: u64 = 1u64 << 56;
const FLAG_MIXED: u64 = 1u64 << 57;
const FLAG_LARGE_LEAF: u64 = 1u64 << 58;
const FLAG_ALIASED: u64 = 1u64 << 59;
const FLAG_HAS_VA: u64 = 1u64 << 60;

/// Bits 5 and 6 in an x86 paging structure entry: Accessed (`0x20`) and Dirty (`0x40`).
const AD_MASK: u64 = 0x60;
const CR4_PGE: u64 = 1 << 7;
const PTE_G: u64 = 1 << 8;

/// Paging controls and guest-root identity under which a slot's translations were built.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SlotControls {
    pub cr3: u64,
    pub cr0_bits: u64,
    pub cr4_bits: u64,
    pub efer_bits: u64,
    pub pat: u64,
    pub mtrr_gen: u64,
}

/// One recorded page-table entry at levels L4..L2.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Entry {
    pub gpa: u64,
    pub val: u64,
    pub meta: u64,
}

impl Entry {
    #[inline(always)]
    const fn va_key(self) -> u64 {
        self.meta & VA_KEY_MASK
    }

    #[inline(always)]
    const fn used(self) -> bool {
        self.meta & FLAG_USED != 0
    }

    #[inline(always)]
    const fn mixed(self) -> bool {
        self.meta & FLAG_MIXED != 0
    }

    #[inline(always)]
    const fn large_leaf(self) -> bool {
        self.meta & FLAG_LARGE_LEAF != 0
    }

    #[inline(always)]
    const fn aliased(self) -> bool {
        self.meta & FLAG_ALIASED != 0
    }

    #[inline(always)]
    const fn has_va(self) -> bool {
        self.meta & FLAG_HAS_VA != 0
    }
}

/// Recorded L1 entries belonging to one 4 KiB guest page-table page (`pt_gpa`, 4 KiB-aligned).
///
/// `vals[i]` is valid iff bit `i` of `used` is set; `mixed` is always a subset of `used`.
/// `vals` is never zeroed on allocation because it is only read where `used` is 1.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PtPage {
    pub pt_gpa: u64,
    pub va_meta: u64,
    pub used: [u64; 8],
    pub mixed: [u64; 8],
    pub vals: [u64; 512],
}

impl PtPage {
    #[inline(always)]
    const fn va_key(&self) -> u64 {
        self.va_meta & VA_KEY_L2_MASK
    }

    #[inline(always)]
    const fn has_va(&self) -> bool {
        self.va_meta & FLAG_HAS_VA != 0
    }

    #[inline(always)]
    const fn aliased(&self) -> bool {
        self.va_meta & FLAG_ALIASED != 0
    }

    #[inline(always)]
    fn init_header(&mut self, pt_gpa: u64, va_key: u64) {
        self.pt_gpa = pt_gpa;
        self.va_meta = (va_key & VA_KEY_L2_MASK) | FLAG_HAS_VA;
        self.used = [0; 8];
        self.mixed = [0; 8];
    }

    /// Records guest L1 PTE `val` at index `idx` (`0..512`) inside this PT page.
    #[inline(always)]
    pub fn record_entry(&mut self, idx: usize, val: u64) {
        debug_assert!(idx < 512);
        let w = idx >> 6;
        let bit = 1u64 << (idx & 63);
        if self.used[w] & bit == 0 {
            self.vals[idx] = val;
            self.used[w] |= bit;
            self.mixed[w] &= !bit;
        } else {
            let old = self.vals[idx];
            if old != val {
                // Latch PTE_G across mixed updates so `validate` never surgically unmaps a global leaf under CR4.PGE=1.
                self.vals[idx] = val | (old & PTE_G);
                if !ad_only_set(old, val) {
                    self.mixed[w] |= bit;
                }
            }
        }
    }
}

/// Outcome of validating one slot at a CR3 load.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValidateResult {
    Valid,
    /// Controls, L4, L3, and L2 are valid; `count` (`1..=REPAIR_MAX`) non-aliased L1 leaves were
    /// stale or mixed, have been cleared from `root_cache`, and their canonical 4 KiB VAs were
    /// written to `repaired[..count]`. The caller must unmap those VAs (shadows, CTLB/L1,
    /// `page_record`) in the restored slot before resuming EL0 or running `pcid_check_slot`.
    Repaired {
        count: usize,
        has_l1_mismatch: bool,
    },
    MissControls,
    MissUnretainable,
    MissMixed,
    /// Mismatch (or A/D cleared) at level `0 = L1 ..= 3 = L4`.
    MissLevel(u8),
}

/// Per-slot page-table entry cache (L4..L2 inline, L1 PT pages referenced in `RootCache::pt_pool`).
#[repr(C)]
pub struct SlotRecord {
    pub controls: SlotControls,
    pub l4: [Entry; L4_CAP],
    pub l3: [Entry; L3_CAP],
    pub l3_gpa_hash: [u16; L3_HASH],
    pub l2: [Entry; L2_CAP],
    pub l2_gpa_hash: [u16; L2_HASH],
    pub l2_va_hash: [u16; L2_HASH],
    pub pt_pages: [u16; SLOT_PT_CAP],
    pub pt_gpa_hash: [u16; SLOT_PT_HASH],
    pub pt_va_hash: [u16; SLOT_PT_HASH],
    pub l4_len: u16,
    pub l3_len: u16,
    pub l2_len: u16,
    pub pt_len: u16,
    pub state: u8,
    pub _pad: [u8; 7],
}

/// All `SLOTS` non-PCID slot validation records plus their shared `PtPage` pool in the lookup area.
#[repr(C)]
pub struct RootCache {
    pub slots: [SlotRecord; SLOTS],
    pub pt_pool: [PtPage; PT_POOL_CAP],
    pub pt_free: [u16; PT_POOL_CAP],
    pub pt_bump: u16,
    pub pt_free_len: u16,
    pub _pad: [u8; 4],
}

pub const BYTES: usize = core::mem::size_of::<RootCache>();

/// True iff `new` differs from `old` only by setting additional `A`/`D` bits (`0x60`) without clearing any.
#[inline(always)]
pub const fn ad_only_set(old: u64, new: u64) -> bool {
    ((old & !AD_MASK) == (new & !AD_MASK)) && (((old & AD_MASK) & !new) == 0)
}

#[inline(always)]
const fn mix_hash(key: u64, mask: usize) -> usize {
    let mut x = key.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    x ^= x >> 32;
    (x as usize) & mask
}

#[inline(always)]
const fn va_key_l2(va: u64) -> u64 {
    (va >> 21) & VA_KEY_L2_MASK
}

/// Reconstructs the canonical 2 MiB-aligned 64-bit VA from a 27-bit L2 `va_key` (sign-extending bit 47).
#[inline(always)]
const fn canonical_va_from_l2_key(va_key: u64) -> u64 {
    (((va_key << 21) as i64) << 16 >> 16) as u64
}

fn hash_insert_gpa(entries: &[Entry], table: &mut [u16], idx: usize) {
    let mask = table.len() - 1;
    let gpa = entries[idx].gpa;
    let mut pos = mix_hash(gpa, mask);
    loop {
        if table[pos] == 0 {
            table[pos] = (idx + 1) as u16;
            return;
        }
        pos = (pos + 1) & mask;
    }
}

fn hash_find_gpa(entries: &[Entry], table: &[u16], gpa: u64) -> Option<usize> {
    let mask = table.len() - 1;
    let mut pos = mix_hash(gpa, mask);
    loop {
        let slot = table[pos];
        if slot == 0 {
            return None;
        }
        let idx = (slot - 1) as usize;
        if entries[idx].gpa == gpa {
            return Some(idx);
        }
        pos = (pos + 1) & mask;
    }
}

fn hash_insert_va(table: &mut [u16], va_key: u64, idx: usize) {
    let mask = table.len() - 1;
    let mut pos = mix_hash(va_key, mask);
    loop {
        if table[pos] == 0 {
            table[pos] = (idx + 1) as u16;
            return;
        }
        pos = (pos + 1) & mask;
    }
}

fn hash_find_pt_gpa(pt_pages: &[u16], pool: &[PtPage; PT_POOL_CAP], table: &[u16], pt_gpa: u64) -> Option<usize> {
    let mask = table.len() - 1;
    let mut pos = mix_hash(pt_gpa, mask);
    loop {
        let slot = table[pos];
        if slot == 0 {
            return None;
        }
        let local_idx = (slot - 1) as usize;
        if pool[pt_pages[local_idx] as usize].pt_gpa == pt_gpa {
            return Some(local_idx);
        }
        pos = (pos + 1) & mask;
    }
}

fn hash_insert_pt_gpa(table: &mut [u16], pt_gpa: u64, local_idx: usize) {
    let mask = table.len() - 1;
    let mut pos = mix_hash(pt_gpa, mask);
    loop {
        if table[pos] == 0 {
            table[pos] = (local_idx + 1) as u16;
            return;
        }
        pos = (pos + 1) & mask;
    }
}

fn apply_existing(e: &mut Entry, val: u64, va_key: u64, is_leaf: bool, large_leaf: bool) -> bool {
    let mut added_va = false;
    if is_leaf {
        if e.has_va() {
            if e.va_key() != va_key {
                e.meta |= FLAG_ALIASED;
            }
        } else {
            e.meta = (e.meta & !VA_KEY_MASK) | (va_key & VA_KEY_MASK) | FLAG_HAS_VA;
            added_va = true;
        }
    }
    if !e.used() {
        e.val = val;
        e.meta = (e.meta & !(FLAG_MIXED | FLAG_LARGE_LEAF))
            | FLAG_USED
            | if large_leaf { FLAG_LARGE_LEAF } else { 0 };
    } else if e.val != val {
        if ad_only_set(e.val, val) && e.large_leaf() == large_leaf {
            e.val = val;
        } else {
            e.val = val;
            e.meta |= FLAG_MIXED;
        }
    }
    added_va
}

impl SlotRecord {
    fn clear_non_pt(&mut self) {
        if self.l3_len != 0 {
            self.l3_gpa_hash.fill(0);
            self.l3_len = 0;
        }
        if self.l2_len != 0 {
            self.l2_gpa_hash.fill(0);
            self.l2_va_hash.fill(0);
            self.l2_len = 0;
        }
        self.l4_len = 0;
    }

    fn release_pts(&mut self, pt_free: &mut [u16; PT_POOL_CAP], pt_free_len: &mut u16) {
        let len = self.pt_len as usize;
        if len != 0 {
            let base = *pt_free_len as usize;
            debug_assert!(base + len <= PT_POOL_CAP);
            pt_free[base..base + len].copy_from_slice(&self.pt_pages[..len]);
            *pt_free_len = (base + len) as u16;
            self.pt_gpa_hash.fill(0);
            self.pt_va_hash.fill(0);
            self.pt_len = 0;
        }
    }

    fn record_l4(&mut self, gpa: u64, val: u64) -> bool {
        let len = self.l4_len as usize;
        for e in &mut self.l4[..len] {
            if e.gpa == gpa {
                apply_existing(e, val, 0, false, false);
                return true;
            }
        }
        if len >= L4_CAP {
            return false;
        }
        self.l4[len] = Entry {
            gpa,
            val,
            meta: FLAG_USED,
        };
        self.l4_len = (len + 1) as u16;
        true
    }

    fn record_l3(&mut self, gpa: u64, val: u64) -> bool {
        let len = self.l3_len as usize;
        if let Some(idx) = hash_find_gpa(&self.l3[..len], &self.l3_gpa_hash, gpa) {
            apply_existing(&mut self.l3[idx], val, 0, false, false);
            return true;
        }
        if len >= L3_CAP {
            return false;
        }
        self.l3[len] = Entry {
            gpa,
            val,
            meta: FLAG_USED,
        };
        self.l3_len = (len + 1) as u16;
        hash_insert_gpa(&self.l3[..len + 1], &mut self.l3_gpa_hash, len);
        true
    }

    fn record_l2(&mut self, gpa: u64, val: u64, va: u64, is_leaf: bool) -> bool {
        let len = self.l2_len as usize;
        let va_key = if is_leaf { va_key_l2(va) } else { 0 };
        if let Some(idx) = hash_find_gpa(&self.l2[..len], &self.l2_gpa_hash, gpa) {
            if apply_existing(&mut self.l2[idx], val, va_key, is_leaf, is_leaf) {
                hash_insert_va(&mut self.l2_va_hash, va_key, idx);
            }
            return true;
        }
        if len >= L2_CAP {
            return false;
        }
        let meta = FLAG_USED
            | if is_leaf {
                (va_key & VA_KEY_MASK) | FLAG_HAS_VA | FLAG_LARGE_LEAF
            } else {
                0
            };
        self.l2[len] = Entry { gpa, val, meta };
        self.l2_len = (len + 1) as u16;
        hash_insert_gpa(&self.l2[..len + 1], &mut self.l2_gpa_hash, len);
        if is_leaf {
            hash_insert_va(&mut self.l2_va_hash, va_key, len);
        }
        true
    }

    fn validate_upper(
        &mut self,
        current: SlotControls,
        read: &impl Fn(u64) -> u64,
        between_levels: &mut impl FnMut(),
    ) -> ValidateResult {
        if self.state != STATE_ACTIVE {
            return ValidateResult::MissUnretainable;
        }
        if self.controls != current {
            return ValidateResult::MissControls;
        }
        let differs = |e: &Entry| (read(e.gpa) ^ e.val) | ((e.meta & (FLAG_USED | FLAG_MIXED)) ^ FLAG_USED);
        let validate_slice = |entries: &mut [Entry], level: u8| -> ValidateResult {
            for group in entries.chunks_mut(4) {
                if group.iter().fold(0, |d, e| d | differs(e)) == 0 {
                    continue;
                }
                for e in group {
                    if !e.used() {
                        continue;
                    }
                    if e.mixed() {
                        return ValidateResult::MissMixed;
                    }
                    let mem = read(e.gpa);
                    if mem == e.val {
                        continue;
                    }
                    if !ad_only_set(e.val, mem) {
                        return ValidateResult::MissLevel(level);
                    }
                    e.val = mem;
                }
            }
            ValidateResult::Valid
        };

        let r4 = validate_slice(&mut self.l4[..self.l4_len as usize], 3);
        if r4 != ValidateResult::Valid {
            return r4;
        }
        between_levels();
        let r3 = validate_slice(&mut self.l3[..self.l3_len as usize], 2);
        if r3 != ValidateResult::Valid {
            return r3;
        }
        between_levels();
        let r2 = validate_slice(&mut self.l2[..self.l2_len as usize], 1);
        if r2 != ValidateResult::Valid {
            return r2;
        }
        between_levels();
        ValidateResult::Valid
    }
}

impl RootCache {
    pub fn reset_all(&mut self) {
        for s in &mut self.slots {
            if s.state != STATE_EMPTY {
                s.clear_non_pt();
                if s.pt_len != 0 {
                    s.pt_gpa_hash.fill(0);
                    s.pt_va_hash.fill(0);
                    s.pt_len = 0;
                }
                s.state = STATE_EMPTY;
            }
        }
        self.pt_bump = 0;
        self.pt_free_len = 0;
    }

    pub fn reset_slot(&mut self, slot: usize) {
        if let Some(s) = self.slots.get_mut(slot) {
            s.clear_non_pt();
            s.release_pts(&mut self.pt_free, &mut self.pt_free_len);
            s.state = STATE_EMPTY;
        }
    }

    pub fn init_slot(&mut self, slot: usize, controls: SlotControls) {
        if let Some(s) = self.slots.get_mut(slot) {
            s.clear_non_pt();
            s.release_pts(&mut self.pt_free, &mut self.pt_free_len);
            s.controls = controls;
            s.state = STATE_ACTIVE;
        }
    }

    pub fn mark_unretainable(&mut self, slot: usize) {
        if let Some(s) = self.slots.get_mut(slot) {
            s.release_pts(&mut self.pt_free, &mut self.pt_free_len);
            s.state = STATE_UNRETAINABLE;
        }
    }

    #[inline(always)]
    pub fn is_retainable(&self, slot: usize) -> bool {
        self.slots.get(slot).is_some_and(|s| s.state == STATE_ACTIVE)
    }

    /// Allocates one `PtPage` index from the shared pool. If the pool is full, reclaims the inactive
    /// slot holding the most `PtPage`s (marking that inactive slot `STATE_UNRETAINABLE`) so the active
    /// slot can continue retaining its working set.
    fn alloc_pt(&mut self, active_slot: usize) -> Option<u16> {
        if self.pt_free_len != 0 {
            self.pt_free_len -= 1;
            return Some(self.pt_free[self.pt_free_len as usize]);
        }
        if (self.pt_bump as usize) < PT_POOL_CAP {
            let idx = self.pt_bump;
            self.pt_bump += 1;
            return Some(idx);
        }
        // Pool exhausted: reclaim the inactive slot holding the most PT pages.
        let mut victim: Option<(usize, u16)> = None;
        for (i, s) in self.slots.iter().enumerate() {
            if i == active_slot || s.pt_len == 0 {
                continue;
            }
            if victim.is_none_or(|(_, best)| s.pt_len > best) {
                victim = Some((i, s.pt_len));
            }
        }
        let (v, _) = victim?;
        self.slots[v].release_pts(&mut self.pt_free, &mut self.pt_free_len);
        self.slots[v].state = STATE_UNRETAINABLE;
        debug_assert!(self.pt_free_len != 0);
        self.pt_free_len -= 1;
        Some(self.pt_free[self.pt_free_len as usize])
    }

    /// Resolves (or allocates) the `PtPage` for 4 KiB-aligned `pt_gpa` in `slot`, associating it with
    /// `region_va`'s 2 MiB region. Returns `None` (marking `slot` unretainable) if `slot` is not active
    /// or capacity is exhausted.
    pub fn prepare_pt_page(&mut self, slot: usize, pt_gpa: u64, region_va: u64) -> Option<&mut PtPage> {
        debug_assert_eq!(pt_gpa & 4095, 0);
        if slot >= SLOTS {
            return None;
        }
        if self.slots[slot].state != STATE_ACTIVE {
            self.mark_unretainable(slot);
            return None;
        }
        let va_key = va_key_l2(region_va);
        let len = self.slots[slot].pt_len as usize;
        if let Some(local_idx) = hash_find_pt_gpa(
            &self.slots[slot].pt_pages[..len],
            &self.pt_pool,
            &self.slots[slot].pt_gpa_hash,
            pt_gpa,
        ) {
            let pidx = self.slots[slot].pt_pages[local_idx] as usize;
            let pt = &mut self.pt_pool[pidx];
            if pt.has_va() {
                if pt.va_key() != va_key {
                    pt.va_meta |= FLAG_ALIASED;
                }
            } else {
                pt.va_meta = (va_key & VA_KEY_L2_MASK) | FLAG_HAS_VA;
                hash_insert_va(&mut self.slots[slot].pt_va_hash, va_key, local_idx);
            }
            return Some(&mut self.pt_pool[pidx]);
        }
        if len >= SLOT_PT_CAP {
            self.mark_unretainable(slot);
            return None;
        }
        let Some(pidx) = self.alloc_pt(slot) else {
            self.mark_unretainable(slot);
            return None;
        };
        self.pt_pool[pidx as usize].init_header(pt_gpa, va_key);
        let s = &mut self.slots[slot];
        s.pt_pages[len] = pidx;
        s.pt_len = (len + 1) as u16;
        hash_insert_pt_gpa(&mut s.pt_gpa_hash, pt_gpa, len);
        hash_insert_va(&mut s.pt_va_hash, va_key, len);
        Some(&mut self.pt_pool[pidx as usize])
    }

    pub fn record_walk(&mut self, slot: usize, steps: &[(u64, u64)], va: u64) {
        if slot >= SLOTS {
            return;
        }
        if self.slots[slot].state != STATE_ACTIVE || !matches!(steps.len(), 3 | 4) {
            self.mark_unretainable(slot);
            return;
        }
        let upper_ok = {
            let s = &mut self.slots[slot];
            s.record_l4(steps[0].0, steps[0].1)
                && s.record_l3(steps[1].0, steps[1].1)
                && s.record_l2(steps[2].0, steps[2].1, va, steps.len() == 3)
        };
        if !upper_ok {
            self.mark_unretainable(slot);
            return;
        }
        if steps.len() == 4 {
            self.record_leaf_l1(slot, steps[3].0, steps[3].1, va);
        }
    }

    pub fn record_leaf_l1(&mut self, slot: usize, entry_gpa: u64, val: u64, va: u64) {
        debug_assert_eq!(entry_gpa & 7, 0);
        let pt_gpa = entry_gpa & !4095;
        let idx = ((entry_gpa >> 3) & 511) as usize;
        if let Some(pt) = self.prepare_pt_page(slot, pt_gpa, va) {
            pt.record_entry(idx, val);
        }
    }

    pub fn invalidate_va(&mut self, slot: usize, va: u64, large_unmapped: bool) {
        let Some(s) = self.slots.get_mut(slot) else {
            return;
        };
        if s.state != STATE_ACTIVE {
            return;
        }
        let key2 = va_key_l2(va);
        if s.pt_len != 0 {
            let idx = ((va >> 12) & 511) as usize;
            let w = idx >> 6;
            let bit = 1u64 << (idx & 63);
            let mask = SLOT_PT_HASH - 1;
            let mut pos = mix_hash(key2, mask);
            loop {
                let slot_ref = s.pt_va_hash[pos];
                if slot_ref == 0 {
                    break;
                }
                let pidx = s.pt_pages[(slot_ref - 1) as usize] as usize;
                let pt = &mut self.pt_pool[pidx];
                if pt.has_va() && pt.va_key() == key2 && !pt.aliased() {
                    pt.used[w] &= !bit;
                    pt.mixed[w] &= !bit;
                }
                pos = (pos + 1) & mask;
            }
        }
        if large_unmapped && s.l2_len != 0 {
            let mask = L2_HASH - 1;
            let mut pos = mix_hash(key2, mask);
            loop {
                let slot_ref = s.l2_va_hash[pos];
                if slot_ref == 0 {
                    break;
                }
                let e = &mut s.l2[(slot_ref - 1) as usize];
                if e.has_va() && e.large_leaf() && e.va_key() == key2 && !e.aliased() {
                    e.meta &= !(FLAG_USED | FLAG_MIXED);
                }
                pos = (pos + 1) & mask;
            }
        }
    }

    /// Validates `slot` top-down (`L4 -> L3 -> L2 -> L1`) against guest RAM via `read`.
    ///
    /// When `repaired` is non-empty, up to `repaired.len().min(REPAIR_MAX)` changed or mixed
    /// non-aliased L1 leaves are collected and atomically cleared from `root_cache` on success
    /// (`ValidateResult::Repaired`). If more than that differ, or an aliased PT page or L4/L3/L2
    /// entry differs, no L1 `used`/`mixed` bits are cleared and `Miss*` is returned.
    pub fn validate(
        &mut self,
        slot: usize,
        current: SlotControls,
        read: impl Fn(u64) -> u64,
        mut between_levels: impl FnMut(),
        repaired: &mut [u64],
    ) -> ValidateResult {
        if slot >= SLOTS {
            return ValidateResult::MissUnretainable;
        }
        let upper = self.slots[slot].validate_upper(current, &read, &mut between_levels);
        if upper != ValidateResult::Valid {
            return upper;
        }
        let pge = current.cr4_bits & CR4_PGE != 0;
        let repair_cap = repaired.len().min(REPAIR_MAX);
        // Pending surgical L1 repairs: (pool_idx, entry_idx, canonical_va).
        // Applied atomically only if the entire L1 scan completes within `repair_cap`.
        let mut pending = [(0u16, 0u16, 0u64); REPAIR_MAX];
        let mut pending_len = 0usize;
        let mut has_l1_mismatch = false;

        let pt_len = self.slots[slot].pt_len as usize;
        for local_i in 0..pt_len {
            let pidx = self.slots[slot].pt_pages[local_i];
            let pt = &mut self.pt_pool[pidx as usize];
            let pt_gpa = pt.pt_gpa;
            let can_repair = repair_cap != 0 && pt.has_va() && !pt.aliased();
            let va_base = if can_repair { canonical_va_from_l2_key(pt.va_key()) } else { 0 };

            for w in 0..8 {
                let mut u = pt.used[w];
                if u == 0 {
                    continue;
                }
                let m = pt.mixed[w];
                let base_idx = w * 64;
                if u == u64::MAX && m == 0 {
                    // Dense 64-PTE run (256 KiB): compare four sequential u64s at a time.
                    let base_gpa = pt_gpa + (base_idx as u64) * 8;
                    let vals = &mut pt.vals[base_idx..base_idx + 64];
                    let mut i = 0usize;
                    while i < 64 {
                        let d = (read(base_gpa + (i as u64) * 8) ^ vals[i])
                            | (read(base_gpa + ((i + 1) as u64) * 8) ^ vals[i + 1])
                            | (read(base_gpa + ((i + 2) as u64) * 8) ^ vals[i + 2])
                            | (read(base_gpa + ((i + 3) as u64) * 8) ^ vals[i + 3]);
                        if d != 0 {
                            for k in 0..4 {
                                let j = i + k;
                                let mem = read(base_gpa + (j as u64) * 8);
                                let old = vals[j];
                                if mem == old {
                                    continue;
                                }
                                if ad_only_set(old, mem) {
                                    vals[j] = mem;
                                    continue;
                                }
                                if !can_repair || pending_len >= repair_cap || (pge && old & PTE_G != 0) {
                                    return ValidateResult::MissLevel(0);
                                }
                                let idx = base_idx + j;
                                pending[pending_len] = (pidx, idx as u16, va_base | ((idx as u64) << 12));
                                pending_len += 1;
                                has_l1_mismatch = true;
                            }
                        }
                        i += 4;
                    }
                } else {
                    while u != 0 {
                        let bit_idx = u.trailing_zeros() as usize;
                        let bit = 1u64 << bit_idx;
                        u &= u - 1;
                        let idx = base_idx + bit_idx;
                        if m & bit != 0 {
                            if !can_repair || pending_len >= repair_cap || (pge && pt.vals[idx] & PTE_G != 0) {
                                return ValidateResult::MissMixed;
                            }
                            pending[pending_len] = (pidx, idx as u16, va_base | ((idx as u64) << 12));
                            pending_len += 1;
                            continue;
                        }
                        let mem = read(pt_gpa + (idx as u64) * 8);
                        let old = pt.vals[idx];
                        if mem == old {
                            continue;
                        }
                        if ad_only_set(old, mem) {
                            pt.vals[idx] = mem;
                            continue;
                        }
                        if !can_repair || pending_len >= repair_cap || (pge && old & PTE_G != 0) {
                            return ValidateResult::MissLevel(0);
                        }
                        pending[pending_len] = (pidx, idx as u16, va_base | ((idx as u64) << 12));
                        pending_len += 1;
                        has_l1_mismatch = true;
                    }
                }
            }
        }

        if pending_len == 0 {
            return ValidateResult::Valid;
        }
        for (i, &(pidx, idx, va)) in pending[..pending_len].iter().enumerate() {
            let idx = idx as usize;
            let pt = &mut self.pt_pool[pidx as usize];
            let bit = 1u64 << (idx & 63);
            pt.used[idx >> 6] &= !bit;
            pt.mixed[idx >> 6] &= !bit;
            repaired[i] = va;
        }
        ValidateResult::Repaired {
            count: pending_len,
            has_l1_mismatch,
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::collections::BTreeMap;
    use std::vec;

    fn make_cache() -> std::boxed::Box<RootCache> {
        let layout = std::alloc::Layout::new::<RootCache>();
        let ptr = unsafe { std::alloc::alloc_zeroed(layout) as *mut RootCache };
        assert!(!ptr.is_null());
        unsafe { std::boxed::Box::from_raw(ptr) }
    }

    fn ctrl(cr3: u64) -> SlotControls {
        SlotControls {
            cr3,
            cr0_bits: 0x8001_0000,
            cr4_bits: 0xa0,
            efer_bits: 0xd01,
            pat: 0x0007_0406_0007_0406,
            mtrr_gen: 1,
        }
    }

    fn check_pool_conservation(c: &RootCache) {
        let in_slots: usize = c.slots.iter().map(|s| s.pt_len as usize).sum();
        assert_eq!(in_slots + c.pt_free_len as usize, c.pt_bump as usize);
        assert!(c.pt_bump as usize <= PT_POOL_CAP);
    }

    #[test]
    fn clean_validate_and_ad_bits() {
        let mut c = make_cache();
        let mut mem = BTreeMap::new();
        mem.insert(0x1000, 0x2007 | 0x20);
        mem.insert(0x2000, 0x3007 | 0x20);
        mem.insert(0x3000, 0x4007 | 0x20);
        mem.insert(0x4000, 0x10_0005 | 0x20);

        let steps = [
            (0x1000, mem[&0x1000]),
            (0x2000, mem[&0x2000]),
            (0x3000, mem[&0x3000]),
            (0x4000, mem[&0x4000]),
        ];
        c.init_slot(0, ctrl(0x1000));
        c.record_walk(0, &steps, 0x0); // va == 0 test too!

        let mut barriers = 0usize;
        let res = c.validate(0, ctrl(0x1000), |g| mem.get(&g).copied().unwrap_or(0), || barriers += 1, &mut []);
        assert_eq!(res, ValidateResult::Valid);
        assert_eq!(barriers, 3);

        // Peer sets Dirty bit while away: Valid and updates stored value.
        mem.insert(0x4000, 0x10_0005 | 0x60);
        assert_eq!(
            c.validate(0, ctrl(0x1000), |g| mem.get(&g).copied().unwrap_or(0), || {}, &mut []),
            ValidateResult::Valid
        );
        let pidx = c.slots[0].pt_pages[0] as usize;
        assert_eq!(c.pt_pool[pidx].vals[0], 0x10_0005 | 0x60);

        // Peer clears Dirty bit without repair buffer: MissLevel(0) (L1).
        mem.insert(0x4000, 0x10_0005 | 0x20);
        assert_eq!(
            c.validate(0, ctrl(0x1000), |g| mem.get(&g).copied().unwrap_or(0), || {}, &mut []),
            ValidateResult::MissLevel(0)
        );
        check_pool_conservation(&c);
    }

    /// Dense 64-entry runs are compared four at a time: a change at any place of a dense run or a sparse run,
    /// beside an entry invalidated via INVLPG or not, is found, and accessed/dirty bits set meanwhile are taken over.
    #[test]
    fn every_place_of_dense_and_sparse_runs_is_compared() {
        // Dense full 64-entry word test (exercises the 4-wide fast loop).
        for at in [0usize, 1, 2, 3, 4, 31, 32, 60, 61, 62, 63] {
            let mut c = make_cache();
            c.init_slot(0, ctrl(0x1000));
            let mut mem = BTreeMap::new();
            let pt = c.prepare_pt_page(0, 0x5000, 0).unwrap();
            for i in 0..64u64 {
                let v = (0x10_0000 + (i << 12)) | 0x27;
                mem.insert(0x5000 + i * 8, v);
                pt.record_entry(i as usize, v);
            }
            assert_eq!(c.validate(0, ctrl(0x1000), |g| mem[&g], || {}, &mut []), ValidateResult::Valid);
            let gpa = 0x5000 + (at as u64) * 8;
            mem.insert(gpa, mem[&gpa] | 0x40);
            assert_eq!(c.validate(0, ctrl(0x1000), |g| mem[&g], || {}, &mut []), ValidateResult::Valid);
            let pidx = c.slots[0].pt_pages[0] as usize;
            assert_eq!(c.pt_pool[pidx].vals[at], mem[&gpa]);
            mem.insert(gpa, mem[&gpa] ^ 0x1000);
            assert_eq!(c.validate(0, ctrl(0x1000), |g| mem[&g], || {}, &mut []), ValidateResult::MissLevel(0));
            let mut rep = [0u64; REPAIR_MAX];
            assert_eq!(
                c.validate(0, ctrl(0x1000), |g| mem[&g], || {}, &mut rep),
                ValidateResult::Repaired { count: 1, has_l1_mismatch: true }
            );
            assert_eq!(rep[0], (at as u64) << 12);
            // Subsequent validate is Valid because the repaired entry's `used` bit was cleared.
            assert_eq!(c.validate(0, ctrl(0x1000), |g| mem[&g], || {}, &mut rep), ValidateResult::Valid);
        }

        // Sparse runs of 1..=9 entries with optional invalidated neighbour.
        for len in 1..=9u64 {
            for at in 0..len {
                for unused in [None, Some((at + 1) % len)] {
                    let mut c = make_cache();
                    c.init_slot(0, ctrl(0x1000));
                    let mut mem = BTreeMap::new();
                    for i in 0..len {
                        mem.insert(0x5000 + i * 8, (0x10_0000 + (i << 12)) | 0x27);
                        c.record_leaf_l1(0, 0x5000 + i * 8, mem[&(0x5000 + i * 8)], i << 12);
                    }
                    let unused = unused.filter(|&u| u != at);
                    if let Some(u) = unused {
                        c.invalidate_va(0, u << 12, true);
                        mem.insert(0x5000 + u * 8, 0);
                    }
                    assert_eq!(c.validate(0, ctrl(0x1000), |g| mem[&g], || {}, &mut []), ValidateResult::Valid);
                    let gpa = 0x5000 + at * 8;
                    mem.insert(gpa, mem[&gpa] | 0x40);
                    assert_eq!(c.validate(0, ctrl(0x1000), |g| mem[&g], || {}, &mut []), ValidateResult::Valid);
                    let pidx = c.slots[0].pt_pages[0] as usize;
                    assert_eq!(c.pt_pool[pidx].vals[at as usize], mem[&gpa]);
                    mem.insert(gpa, mem[&gpa] ^ 0x1000);
                    assert_eq!(
                        c.validate(0, ctrl(0x1000), |g| mem[&g], || {}, &mut []),
                        ValidateResult::MissLevel(0),
                        "{at} of {len}, unused {unused:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn away_remap_aba_and_active_mixed_vs_invlpg() {
        let mut c = make_cache();
        let mut mem = BTreeMap::new();
        let steps_for = |leaf| [(0x1000, 0x2027), (0x2008, 0x3027), (0x3010, 0x4027), (0x4018, leaf)];

        // ABA while away -> unchanged at load -> Valid.
        c.init_slot(1, ctrl(0x1000));
        c.record_walk(1, &steps_for(0x20_0027), 0x3000);
        mem.insert(0x1000, 0x2027);
        mem.insert(0x2008, 0x3027);
        mem.insert(0x3010, 0x4027);
        mem.insert(0x4018, 0x90_0027);
        assert_eq!(
            c.validate(1, ctrl(0x1000), |g| mem.get(&g).copied().unwrap_or(0), || {}, &mut []),
            ValidateResult::MissLevel(0)
        );
        mem.insert(0x4018, 0x20_0027);
        assert_eq!(
            c.validate(1, ctrl(0x1000), |g| mem.get(&g).copied().unwrap_or(0), || {}, &mut []),
            ValidateResult::Valid
        );

        // Active edit WITHOUT INVLPG followed by ABA -> MIXED stays sticky!
        c.record_walk(1, &steps_for(0x30_0027), 0x3000);
        c.record_walk(1, &steps_for(0x20_0027), 0x3000);
        assert_eq!(
            c.validate(1, ctrl(0x1000), |g| mem.get(&g).copied().unwrap_or(0), || {}, &mut []),
            ValidateResult::MissMixed
        );

        // Surgical repair of mixed entry returns Repaired { count: 1, has_l1_mismatch: false } and clears it.
        let mut rep = [0u64; REPAIR_MAX];
        assert_eq!(
            c.validate(1, ctrl(0x1000), |g| mem.get(&g).copied().unwrap_or(0), || {}, &mut rep),
            ValidateResult::Repaired { count: 1, has_l1_mismatch: false }
        );
        assert_eq!(rep[0], 0x3000);
        assert_eq!(
            c.validate(1, ctrl(0x1000), |g| mem.get(&g).copied().unwrap_or(0), || {}, &mut rep),
            ValidateResult::Valid
        );

        // Active edit WITH INVLPG clears USED + MIXED -> Valid!
        c.record_walk(1, &steps_for(0x20_0027), 0x3000);
        c.record_walk(1, &steps_for(0x30_0027), 0x3000);
        c.invalidate_va(1, 0x3000, true);
        c.record_walk(1, &steps_for(0x30_0027), 0x3000);
        mem.insert(0x4018, 0x30_0027);
        assert_eq!(
            c.validate(1, ctrl(0x1000), |g| mem.get(&g).copied().unwrap_or(0), || {}, &mut []),
            ValidateResult::Valid
        );
    }

    #[test]
    fn pf_vs_invlpg_on_2m_leaf_and_aliased_pte() {
        let mut c = make_cache();
        c.init_slot(0, ctrl(0x1000));

        let large_steps = [(0x1000, 0x2027), (0x2000, 0x3027), (0x3008, 0x40_00a7)];
        c.record_walk(0, &large_steps, 0x20_0000);

        // #PF (`large_unmapped = false`) must NOT clear 2 MiB L2 leaf!
        c.invalidate_va(0, 0x20_0000, false);
        c.record_walk(0, &[(0x1000, 0x2027), (0x2000, 0x3027), (0x3008, 0x60_00a7)], 0x20_0000);
        let mem = BTreeMap::from([(0x1000, 0x2027), (0x2000, 0x3027), (0x3008, 0x60_00a7)]);
        assert_eq!(
            c.validate(0, ctrl(0x1000), |g| mem.get(&g).copied().unwrap_or(0), || {}, &mut [0u64; REPAIR_MAX]),
            ValidateResult::MissMixed
        );

        // INVLPG (`large_unmapped = true`) clears 2 MiB L2 leaf.
        c.invalidate_va(0, 0x20_1000, true);
        c.record_walk(0, &[(0x1000, 0x2027), (0x2000, 0x3027), (0x3008, 0x60_00a7)], 0x20_2000);
        assert_eq!(
            c.validate(0, ctrl(0x1000), |g| mem.get(&g).copied().unwrap_or(0), || {}, &mut [0u64; REPAIR_MAX]),
            ValidateResult::Valid
        );

        // Shared/aliased L1 PT page across two 2 MiB VAs: single-VA INVLPG must NOT clear it,
        // and surgical repair must NOT repair it (must return MissLevel(0) for full slot empty)!
        c.record_leaf_l1(0, 0x5008, 0x70_0027, 0x1000);
        c.record_leaf_l1(0, 0x5008, 0x70_0027, 0x20_1000);
        c.invalidate_va(0, 0x1000, true);
        let mem2 = BTreeMap::from([
            (0x1000, 0x2027),
            (0x2000, 0x3027),
            (0x3008, 0x60_00a7),
            (0x5008, 0x80_0027),
        ]);
        assert_eq!(
            c.validate(0, ctrl(0x1000), |g| mem2.get(&g).copied().unwrap_or(0), || {}, &mut [0u64; REPAIR_MAX]),
            ValidateResult::MissLevel(0)
        );
    }

    #[test]
    fn windows_self_map_multi_level_and_controls_and_pool_overflow() {
        let mut c = make_cache();
        c.init_slot(2, ctrl(0x1000));
        // Recursive PML4 self-map: physical page 0x1000 appears at L4, L3, L2, and L1 simultaneously.
        let pml4_self = 0x1000 | 0x23;
        let self_va = 0xffff_f6fb_7dbe_d000u64;
        c.record_walk(
            2,
            &[(0x1000 + 493 * 8, pml4_self), (0x1000 + 493 * 8, pml4_self), (0x1000 + 493 * 8, pml4_self), (0x1000 + 493 * 8, 0x9003)],
            self_va,
        );
        let mut mem = BTreeMap::from([(0x1000 + 493 * 8, pml4_self)]);
        // Self-map L1 entry at 0x1000 + 493*8 disagrees with pml4_self; set it matching first.
        c.init_slot(2, ctrl(0x1000));
        c.record_walk(
            2,
            &[(0x1000 + 493 * 8, pml4_self), (0x1000 + 493 * 8, pml4_self), (0x1000 + 493 * 8, pml4_self), (0x1000, 0x9003)],
            self_va & !0x1f_ffff,
        );
        mem.insert(0x1000, 0x9003);
        assert_eq!(
            c.validate(2, ctrl(0x1000), |g| mem.get(&g).copied().unwrap_or(0), || {}, &mut [0u64; REPAIR_MAX]),
            ValidateResult::Valid
        );
        // Edit the PML4 entry -> L4 validates and catches it immediately.
        mem.insert(0x1000 + 493 * 8, 0x2000 | 0x23);
        assert_eq!(
            c.validate(2, ctrl(0x1000), |g| mem.get(&g).copied().unwrap_or(0), || {}, &mut [0u64; REPAIR_MAX]),
            ValidateResult::MissLevel(3)
        );
        mem.insert(0x1000 + 493 * 8, pml4_self);

        // Upper-half canonical VA surgical repair preserves sign-extended bits 63:48!
        mem.insert(0x1000, 0xa003);
        let mut rep = [0u64; REPAIR_MAX];
        assert_eq!(
            c.validate(2, ctrl(0x1000), |g| mem.get(&g).copied().unwrap_or(0), || {}, &mut rep),
            ValidateResult::Repaired { count: 1, has_l1_mismatch: true }
        );
        assert_eq!(rep[0], self_va & !0x1f_ffff);

        // PAT control mismatch.
        let mut pat_changed = ctrl(0x1000);
        pat_changed.pat ^= 1;
        assert_eq!(
            c.validate(2, pat_changed, |g| mem.get(&g).copied().unwrap_or(0), || {}, &mut rep),
            ValidateResult::MissControls
        );

        // Shared PtPage pool: one slot can hold > 8,192 L1 entries (e.g., 65,536 = 128 PT pages = 256 MiB!).
        c.init_slot(3, ctrl(0x2000));
        for pt_i in 0..128u64 {
            let pt_gpa = 0x10_0000 + pt_i * 4096;
            let region_va = pt_i << 21;
            let pt = c.prepare_pt_page(3, pt_gpa, region_va).unwrap();
            for j in 0..512usize {
                pt.record_entry(j, (0x1000_0000 + ((pt_i * 512 + j as u64) << 12)) | 0x67);
            }
        }
        assert!(c.is_retainable(3));
        assert_eq!(c.slots[3].pt_len, 128);
        check_pool_conservation(&c);

        // Pool exhaustion reclaims the largest inactive slot first, keeping active slot retainable!
        c.init_slot(4, ctrl(0x3000));
        for pt_i in 0..PT_POOL_CAP as u64 {
            let pt_gpa = 0x100_0000 + pt_i * 4096;
            let region_va = pt_i << 21;
            assert!(c.prepare_pt_page(4, pt_gpa, region_va).is_some(), "pt_i {pt_i}");
        }
        assert!(c.is_retainable(4));
        assert!(!c.is_retainable(3), "inactive slot 3 should have been reclaimed to satisfy slot 4");
        assert_eq!(c.slots[3].pt_len, 0);
        check_pool_conservation(&c);

        // Exceeding PT_POOL_CAP within a single active slot marks it UNRETAINABLE and releases its pages.
        assert!(c.prepare_pt_page(4, 0x800_0000, (PT_POOL_CAP as u64) << 21).is_none());
        assert!(!c.is_retainable(4));
        assert_eq!(c.slots[4].pt_len, 0);
        assert_eq!(
            c.validate(4, ctrl(0x3000), |_| 0, || {}, &mut rep),
            ValidateResult::MissUnretainable
        );
        check_pool_conservation(&c);
        let _ = vec![0u8; 1];
    }

    #[test]
    fn surgical_repair_caps_at_repair_max_atomically() {
        let mut c = make_cache();
        c.init_slot(0, ctrl(0x1000));
        let mut mem = BTreeMap::new();
        let pt = c.prepare_pt_page(0, 0x5000, 0x40_0000).unwrap();
        for i in 0..128u64 {
            let v = (0x20_0000 + (i << 12)) | 0x67;
            mem.insert(0x5000 + i * 8, v);
            pt.record_entry(i as usize, v);
        }
        // Mutate REPAIR_MAX + 1 entries -> must return MissLevel(0) without clearing any `used` bits!
        for i in 0..=(REPAIR_MAX as u64) {
            mem.insert(0x5000 + i * 8, mem[&(0x5000 + i * 8)] ^ 0x1000);
        }
        let mut rep = [0u64; REPAIR_MAX];
        assert_eq!(c.validate(0, ctrl(0x1000), |g| mem[&g], || {}, &mut rep), ValidateResult::MissLevel(0));
        let pidx = c.slots[0].pt_pages[0] as usize;
        assert_eq!(c.pt_pool[pidx].used[0], u64::MAX, "failed repair must not clear used bits");
        assert_eq!(c.pt_pool[pidx].used[1], u64::MAX);

        // Revert the last mutated entry so exactly REPAIR_MAX differ -> succeeds and repairs all REPAIR_MAX.
        let last = REPAIR_MAX as u64;
        mem.insert(0x5000 + last * 8, mem[&(0x5000 + last * 8)] ^ 0x1000);
        assert_eq!(
            c.validate(0, ctrl(0x1000), |g| mem[&g], || {}, &mut rep),
            ValidateResult::Repaired { count: REPAIR_MAX, has_l1_mismatch: true }
        );
        for (i, &va) in rep.iter().enumerate() {
            assert_eq!(va, 0x40_0000 + ((i as u64) << 12));
        }
        assert_eq!(c.pt_pool[pidx].used[0], 0);
        assert_eq!(c.pt_pool[pidx].used[1], u64::MAX);
        assert_eq!(c.validate(0, ctrl(0x1000), |g| mem[&g], || {}, &mut rep), ValidateResult::Valid);
    }

    #[test]
    fn surgical_repair_skips_global_leaves_under_cr4_pge() {
        const CR4_PGE: u64 = 1 << 7;
        const PTE_G: u64 = 1 << 8;
        let mut c = make_cache();
        let mut ctl = ctrl(0x1000);
        ctl.cr4_bits = CR4_PGE;
        c.init_slot(0, ctl);
        let mut mem = BTreeMap::new();
        let pt = c.prepare_pt_page(0, 0x5000, 0x40_0000).unwrap();
        let g_pte = 0x20_0000 | 0x67 | PTE_G;
        mem.insert(0x5000, g_pte);
        pt.record_entry(0, g_pte);
        // Changing a global (G=1) PTE under CR4.PGE=1 must NOT surgically repair via unmap_invlpg/CTLB:
        // MOV CR3 must preserve global translations (returns MissLevel(0) so tlb_load preserves global L1).
        mem.insert(0x5000, (0x20_1000) | 0x67 | PTE_G);
        let mut rep = [0u64; REPAIR_MAX];
        assert_eq!(c.validate(0, ctl, |g| mem[&g], || {}, &mut rep), ValidateResult::MissLevel(0));

        // With CR4.PGE=0, G=1 is ignored by x86 architecture, so surgical repair is allowed.
        let mut ctl_nopge = ctrl(0x1000);
        ctl_nopge.cr4_bits = 0;
        c.init_slot(1, ctl_nopge);
        let pt1 = c.prepare_pt_page(1, 0x6000, 0x40_0000).unwrap();
        mem.insert(0x6000, g_pte);
        pt1.record_entry(0, g_pte);
        mem.insert(0x6000, (0x20_1000) | 0x67 | PTE_G);
        assert_eq!(
            c.validate(1, ctl_nopge, |g| mem[&g], || {}, &mut rep),
            ValidateResult::Repaired { count: 1, has_l1_mismatch: true }
        );
    }
}
