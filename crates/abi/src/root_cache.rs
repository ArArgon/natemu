//! Non-PCID (`CR4.PCIDE == 0`) per-slot sparse page-table entry record and top-down validator.
//!
//! When `CR4.PCIDE == 0`, each slot holds retained lower-half/user shadows, a saved user code TLB,
//! and slot-scoped `page_record` entries for a specific CR3 root and paging controls. Before reusing
//! any retained slot across a `MOV CR3`, every `USED` entry recorded for that slot is compared top-down
//! (`L4 -> L3 -> L2 -> L1` with read barriers between levels) against guest RAM after a full barrier.

pub const SLOTS: usize = crate::shadow::SLOTS_MAX;

pub const STATE_EMPTY: u8 = 0;
pub const STATE_ACTIVE: u8 = 1;
pub const STATE_UNRETAINABLE: u8 = 2;

pub const L4_CAP: usize = 64;
pub const L3_CAP: usize = 256;
pub const L3_HASH: usize = 512;
pub const L2_CAP: usize = 2048;
pub const L2_HASH: usize = 4096;
pub const L1_CAP: usize = 8192;
pub const L1_HASH: usize = 16384;

const VA_KEY_MASK: u64 = (1u64 << 36) - 1;
const FLAG_USED: u64 = 1u64 << 56;
const FLAG_MIXED: u64 = 1u64 << 57;
const FLAG_LARGE_LEAF: u64 = 1u64 << 58;
const FLAG_ALIASED: u64 = 1u64 << 59;
const FLAG_HAS_VA: u64 = 1u64 << 60;

/// Bits 5 and 6 in an x86 paging structure entry: Accessed (`0x20`) and Dirty (`0x40`).
const AD_MASK: u64 = 0x60;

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

/// One recorded page-table entry at a given level.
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

/// Outcome of validating one slot at a CR3 load.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValidateResult {
    Valid,
    MissControls,
    MissUnretainable,
    MissMixed,
    /// Mismatch (or A/D cleared) at level `0 = L1 ..= 3 = L4`.
    MissLevel(u8),
}

/// Per-slot sparse page-table entry cache.
#[repr(C)]
pub struct SlotRecord {
    pub controls: SlotControls,
    pub l4: [Entry; L4_CAP],
    pub l3: [Entry; L3_CAP],
    pub l3_gpa_hash: [u16; L3_HASH],
    pub l2: [Entry; L2_CAP],
    pub l2_gpa_hash: [u16; L2_HASH],
    pub l2_va_hash: [u16; L2_HASH],
    pub l1: [Entry; L1_CAP],
    pub l1_gpa_hash: [u16; L1_HASH],
    pub l1_va_hash: [u16; L1_HASH],
    pub l4_len: u16,
    pub l3_len: u16,
    pub l2_len: u16,
    pub l1_len: u16,
    pub state: u8,
    pub _pad: [u8; 7],
}

/// All `SLOTS` non-PCID slot validation records held in the lookup area.
#[repr(C)]
pub struct RootCache {
    pub slots: [SlotRecord; SLOTS],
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
const fn va_key_l1(va: u64) -> u64 {
    (va >> 12) & VA_KEY_MASK
}

#[inline(always)]
const fn va_key_l2(va: u64) -> u64 {
    (va >> 21) & ((1u64 << 27) - 1)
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
    pub fn reset(&mut self) {
        if self.l3_len != 0 {
            self.l3_gpa_hash.fill(0);
            self.l3_len = 0;
        }
        if self.l2_len != 0 {
            self.l2_gpa_hash.fill(0);
            self.l2_va_hash.fill(0);
            self.l2_len = 0;
        }
        if self.l1_len != 0 {
            self.l1_gpa_hash.fill(0);
            self.l1_va_hash.fill(0);
            self.l1_len = 0;
        }
        self.l4_len = 0;
        self.state = STATE_EMPTY;
    }

    pub fn init(&mut self, controls: SlotControls) {
        self.reset();
        self.controls = controls;
        self.state = STATE_ACTIVE;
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

    fn record_l1(&mut self, gpa: u64, val: u64, va: u64) -> bool {
        let len = self.l1_len as usize;
        let va_key = va_key_l1(va);
        if let Some(idx) = hash_find_gpa(&self.l1[..len], &self.l1_gpa_hash, gpa) {
            if apply_existing(&mut self.l1[idx], val, va_key, true, false) {
                hash_insert_va(&mut self.l1_va_hash, va_key, idx);
            }
            return true;
        }
        if len >= L1_CAP {
            return false;
        }
        self.l1[len] = Entry {
            gpa,
            val,
            meta: (va_key & VA_KEY_MASK) | FLAG_USED | FLAG_HAS_VA,
        };
        self.l1_len = (len + 1) as u16;
        hash_insert_gpa(&self.l1[..len + 1], &mut self.l1_gpa_hash, len);
        hash_insert_va(&mut self.l1_va_hash, va_key, len);
        true
    }

    pub fn record_walk(&mut self, steps: &[(u64, u64)], va: u64) {
        if self.state != STATE_ACTIVE {
            self.state = STATE_UNRETAINABLE;
            return;
        }
        if !matches!(steps.len(), 3 | 4) {
            self.state = STATE_UNRETAINABLE;
            return;
        }
        let ok = self.record_l4(steps[0].0, steps[0].1)
            && self.record_l3(steps[1].0, steps[1].1)
            && self.record_l2(steps[2].0, steps[2].1, va, steps.len() == 3)
            && (steps.len() == 3 || self.record_l1(steps[3].0, steps[3].1, va));
        if !ok {
            self.state = STATE_UNRETAINABLE;
        }
    }

    pub fn record_leaf_l1(&mut self, entry_gpa: u64, val: u64, va: u64) {
        if self.state != STATE_ACTIVE {
            self.state = STATE_UNRETAINABLE;
            return;
        }
        if !self.record_l1(entry_gpa, val, va) {
            self.state = STATE_UNRETAINABLE;
        }
    }

    pub fn invalidate_va(&mut self, va: u64, large_unmapped: bool) {
        if self.state != STATE_ACTIVE {
            return;
        }
        if self.l1_len != 0 {
            let key = va_key_l1(va);
            let mask = L1_HASH - 1;
            let mut pos = mix_hash(key, mask);
            loop {
                let slot = self.l1_va_hash[pos];
                if slot == 0 {
                    break;
                }
                let e = &mut self.l1[(slot - 1) as usize];
                if e.has_va() && e.va_key() == key && !e.aliased() {
                    e.meta &= !(FLAG_USED | FLAG_MIXED);
                }
                pos = (pos + 1) & mask;
            }
        }
        if large_unmapped && self.l2_len != 0 {
            let key = va_key_l2(va);
            let mask = L2_HASH - 1;
            let mut pos = mix_hash(key, mask);
            loop {
                let slot = self.l2_va_hash[pos];
                if slot == 0 {
                    break;
                }
                let e = &mut self.l2[(slot - 1) as usize];
                if e.has_va() && e.large_leaf() && e.va_key() == key && !e.aliased() {
                    e.meta &= !(FLAG_USED | FLAG_MIXED);
                }
                pos = (pos + 1) & mask;
            }
        }
    }

    pub fn validate(
        &mut self,
        current: SlotControls,
        read: impl Fn(u64) -> u64,
        mut between_levels: impl FnMut(),
    ) -> ValidateResult {
        if self.state != STATE_ACTIVE {
            return ValidateResult::MissUnretainable;
        }
        if self.controls != current {
            return ValidateResult::MissControls;
        }
        // Nonzero unless the entry is in use, not mixed and unchanged.
        let differs = |e: &Entry| (read(e.gpa) ^ e.val) | ((e.meta & (FLAG_USED | FLAG_MIXED)) ^ FLAG_USED);
        // A Windows process has about a thousand entries, nearly always all unchanged: four are compared at a time, and
        // only a group with a difference is looked at entry by entry.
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
        validate_slice(&mut self.l1[..self.l1_len as usize], 0)
    }
}

impl RootCache {
    pub fn reset_all(&mut self) {
        for s in &mut self.slots {
            if s.state != STATE_EMPTY {
                s.reset();
            }
        }
    }

    pub fn reset_slot(&mut self, slot: usize) {
        if let Some(s) = self.slots.get_mut(slot) {
            s.reset();
        }
    }

    pub fn init_slot(&mut self, slot: usize, controls: SlotControls) {
        if let Some(s) = self.slots.get_mut(slot) {
            s.init(controls);
        }
    }

    pub fn mark_unretainable(&mut self, slot: usize) {
        if let Some(s) = self.slots.get_mut(slot) {
            s.state = STATE_UNRETAINABLE;
        }
    }

    #[inline(always)]
    pub fn is_retainable(&self, slot: usize) -> bool {
        self.slots.get(slot).is_some_and(|s| s.state == STATE_ACTIVE)
    }

    pub fn record_walk(&mut self, slot: usize, steps: &[(u64, u64)], va: u64) {
        if let Some(s) = self.slots.get_mut(slot) {
            s.record_walk(steps, va);
        }
    }

    pub fn record_leaf_l1(&mut self, slot: usize, entry_gpa: u64, val: u64, va: u64) {
        if let Some(s) = self.slots.get_mut(slot) {
            s.record_leaf_l1(entry_gpa, val, va);
        }
    }

    pub fn invalidate_va(&mut self, slot: usize, va: u64, large_unmapped: bool) {
        if let Some(s) = self.slots.get_mut(slot) {
            s.invalidate_va(va, large_unmapped);
        }
    }

    pub fn validate(
        &mut self,
        slot: usize,
        current: SlotControls,
        read: impl Fn(u64) -> u64,
        between_levels: impl FnMut(),
    ) -> ValidateResult {
        match self.slots.get_mut(slot) {
            Some(s) => s.validate(current, read, between_levels),
            None => ValidateResult::MissUnretainable,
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
        let res = c.validate(0, ctrl(0x1000), |g| mem.get(&g).copied().unwrap_or(0), || barriers += 1);
        assert_eq!(res, ValidateResult::Valid);
        assert_eq!(barriers, 3);

        // Peer sets Dirty bit while away: Valid and updates stored value.
        mem.insert(0x4000, 0x10_0005 | 0x60);
        assert_eq!(
            c.validate(0, ctrl(0x1000), |g| mem.get(&g).copied().unwrap_or(0), || {}),
            ValidateResult::Valid
        );
        assert_eq!(c.slots[0].l1[0].val, 0x10_0005 | 0x60);

        // Peer clears Dirty bit: MissLevel(0) (L1).
        mem.insert(0x4000, 0x10_0005 | 0x20);
        assert_eq!(
            c.validate(0, ctrl(0x1000), |g| mem.get(&g).copied().unwrap_or(0), || {}),
            ValidateResult::MissLevel(0)
        );
    }

    /// The entries are compared four at a time: a change at any place of a group, in a full or a short one, beside an entry
    /// no longer in use or not, is found, and accessed/dirty bits set meanwhile are taken over.
    #[test]
    fn every_place_of_a_group_is_compared() {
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
                    let check = |c: &mut RootCache, mem: &BTreeMap<u64, u64>| c.validate(0, ctrl(0x1000), |g| mem[&g], || {});
                    assert_eq!(check(&mut c, &mem), ValidateResult::Valid);
                    let gpa = 0x5000 + at * 8;
                    mem.insert(gpa, mem[&gpa] | 0x40);
                    assert_eq!(check(&mut c, &mem), ValidateResult::Valid);
                    assert_eq!(c.slots[0].l1[at as usize].val, mem[&gpa]);
                    mem.insert(gpa, mem[&gpa] ^ 0x1000);
                    assert_eq!(check(&mut c, &mem), ValidateResult::MissLevel(0), "{at} of {len}, unused {unused:?}");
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
            c.validate(1, ctrl(0x1000), |g| mem.get(&g).copied().unwrap_or(0), || {}),
            ValidateResult::MissLevel(0)
        );
        mem.insert(0x4018, 0x20_0027);
        assert_eq!(
            c.validate(1, ctrl(0x1000), |g| mem.get(&g).copied().unwrap_or(0), || {}),
            ValidateResult::Valid
        );

        // Active edit WITHOUT INVLPG followed by ABA -> MIXED stays sticky!
        c.record_walk(1, &steps_for(0x30_0027), 0x3000);
        c.record_walk(1, &steps_for(0x20_0027), 0x3000);
        assert_eq!(
            c.validate(1, ctrl(0x1000), |g| mem.get(&g).copied().unwrap_or(0), || {}),
            ValidateResult::MissMixed
        );

        // Active edit WITH INVLPG clears USED + MIXED -> Valid!
        c.invalidate_va(1, 0x3000, true);
        c.record_walk(1, &steps_for(0x30_0027), 0x3000);
        mem.insert(0x4018, 0x30_0027);
        assert_eq!(
            c.validate(1, ctrl(0x1000), |g| mem.get(&g).copied().unwrap_or(0), || {}),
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
            c.validate(0, ctrl(0x1000), |g| mem.get(&g).copied().unwrap_or(0), || {}),
            ValidateResult::MissMixed
        );

        // INVLPG (`large_unmapped = true`) clears 2 MiB L2 leaf.
        c.invalidate_va(0, 0x20_1000, true);
        c.record_walk(0, &[(0x1000, 0x2027), (0x2000, 0x3027), (0x3008, 0x60_00a7)], 0x20_2000);
        assert_eq!(
            c.validate(0, ctrl(0x1000), |g| mem.get(&g).copied().unwrap_or(0), || {}),
            ValidateResult::Valid
        );

        // Shared/aliased L1 entry GPA across two VAs: single-VA INVLPG must NOT clear it!
        c.record_leaf_l1(0, 0x5000, 0x70_0027, 0x1000);
        c.record_leaf_l1(0, 0x5000, 0x70_0027, 0x20_1000);
        c.invalidate_va(0, 0x1000, true);
        let mem2 = BTreeMap::from([
            (0x1000, 0x2027),
            (0x2000, 0x3027),
            (0x3008, 0x60_00a7),
            (0x5000, 0x80_0027),
        ]);
        assert_eq!(
            c.validate(0, ctrl(0x1000), |g| mem2.get(&g).copied().unwrap_or(0), || {}),
            ValidateResult::MissLevel(0)
        );
    }

    #[test]
    fn windows_self_map_multi_level_and_controls_and_overflow() {
        let mut c = make_cache();
        c.init_slot(2, ctrl(0x1000));
        // Recursive PML4 self-map: physical page 0x1000 appears at L4, L3, L2, and L1 simultaneously.
        let pml4_self = 0x1000 | 0x23;
        let self_va = 0xffff_f6fb_7dbe_d000u64;
        c.record_walk(
            2,
            &[(0x1000 + 493 * 8, pml4_self), (0x1000 + 493 * 8, pml4_self), (0x1000 + 493 * 8, pml4_self), (0x1000, 0x9003)],
            self_va,
        );
        let mut mem = BTreeMap::from([(0x1000 + 493 * 8, pml4_self), (0x1000, 0x9003)]);
        assert_eq!(
            c.validate(2, ctrl(0x1000), |g| mem.get(&g).copied().unwrap_or(0), || {}),
            ValidateResult::Valid
        );
        // Edit the PML4 entry -> L4 validates and catches it immediately.
        mem.insert(0x1000 + 493 * 8, 0x2000 | 0x23);
        assert_eq!(
            c.validate(2, ctrl(0x1000), |g| mem.get(&g).copied().unwrap_or(0), || {}),
            ValidateResult::MissLevel(3)
        );
        mem.insert(0x1000 + 493 * 8, pml4_self);

        // PAT control mismatch.
        let mut pat_changed = ctrl(0x1000);
        pat_changed.pat ^= 1;
        assert_eq!(
            c.validate(2, pat_changed, |g| mem.get(&g).copied().unwrap_or(0), || {}),
            ValidateResult::MissControls
        );

        // L1 capacity overflow -> UNRETAINABLE.
        c.init_slot(3, ctrl(0x2000));
        let mut map3 = BTreeMap::new();
        map3.insert(0x2000, 0x2027);
        map3.insert(0x3000, 0x3027);
        map3.insert(0x4000, 0x4027);
        for i in 0..=L1_CAP {
            let va = (i as u64) << 12;
            c.record_leaf_l1(3, 0x10_0000 + (i as u64) * 8, 0x20_0027 + (i as u64) * 4096, va);
        }
        assert!(!c.is_retainable(3));
        assert_eq!(
            c.validate(3, ctrl(0x2000), |g| map3.get(&g).copied().unwrap_or(0), || {}),
            ValidateResult::MissUnretainable
        );
        let _ = vec![0u8; 1];
    }
}
