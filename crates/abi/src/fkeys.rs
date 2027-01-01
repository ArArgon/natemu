//! Frame-keyed plan step 1a (docs/work/frame-keyed-plan.md): the exact table of templates and shared translations by
//! (frame, page offset, half, context), as pure functions over its slots (the resident's `cache` keeps it in its lookup area,
//! `execution::cache::FKEYS`). Open addressing with linear probing: a slot is {32-bit tag of the key's hash, block number + 1}
//! (0: empty). A key names at most one block, and a block is in at most one slot, so the table never holds more entries than
//! blocks; [`enter`] keeps at most `max` live entries, half the slots, so every probe ends at an empty slot. A tag match is
//! only a candidate: the caller checks the block's record (`fits`).

/// A slot: {tag, block number + 1}.
pub type Slot = [u32; 2];

/// The 64-bit hash of the key (frame `gpa`, `rip`'s page offset and half, `context`): remixed SplitMix64 avalanche
/// excluding `rip[62:12]` so all canonical aliases share one home slot (`shared::Table::at`) and 24-bit `shared::tag_of`.
pub const fn hash(gpa: u64, rip: u64, context: u64) -> u64 {
    let mut z = ((gpa & !0xfff) | (rip & 0xfff))
        ^ ((rip >> 63) << 62)
        ^ context.rotate_left(29);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}
/// The hash of a shared `TRANSLATION` record's key in the shared L2: [`hash`]'s frame/offset/half/context key mixed
/// with a distinct domain constant so `TRANSLATION` records never share a home slot or probe chain with absolute
/// `RELOCATABLE` templates filed under [`hash`].
pub const fn hash_translation(gpa: u64, rip: u64, context: u64) -> u64 {
    let mut z = hash(gpa, rip, context) ^ 0x5452_414e_534c_4154u64;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}
/// The hash of an executable record's key in the shared L2 (frame `gpa`, the whole `rip`, `context`): [`hash`]'s key
/// with the RIP's page mixed in. A record that runs at one address only (every record but a shared translation) is
/// filed under this, so the aliases of one frame (the same code mapped at another address by each process that
/// execs it) do not share a probe chain: under [`hash`] each alias is a live record of the same home slot and tag,
/// and a lookup reads every one of them (io5's regression, docs/restructure/u7-io5.md).
pub const fn hash_at(gpa: u64, rip: u64, context: u64) -> u64 {
    let mut z = hash(gpa, rip, context) ^ (rip >> 12).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}
/// The home slot of hash `h` in a table of `len` (a power of two) slots.
pub const fn home(h: u64, len: usize) -> usize {
    (h >> (64 - len.trailing_zeros())) as usize
}
/// The block (number + 1) of the key hashed `h` for which `fits(number + 1)` holds, from its home on.
pub fn find(table: &[Slot], h: u64, fits: impl Fn(u32) -> bool) -> Option<u32> {
    let mask = table.len() - 1;
    let mut i = home(h, table.len());
    loop {
        let [tag, number] = table[i];
        if number == 0 {
            return None;
        }
        if tag == h as u32 && fits(number) {
            return Some(number);
        }
        i = (i + 1) & mask;
    }
}
/// What [`enter`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entered {
    /// In a free slot (one more live entry).
    New,
    /// In place of the key's block (`replaces`: a shared translation in place of its template).
    Replaced,
    /// The key names a block already (a copy of an entered template): nothing written.
    Kept,
    /// The table holds `max` entries: nothing written.
    Full,
}
/// Enters block `number` (+ 1) under the key hashed `h`: in place of the key's block when there is one (`same(number + 1)`: a
/// live block of the same key) and `replaces`, else kept as it is; in the first free slot otherwise, unless `live` entries
/// are `max` or more.
pub fn enter(table: &mut [Slot], h: u64, number: u32, replaces: bool, same: impl Fn(u32) -> bool, live: usize, max: usize) -> Entered {
    let mask = table.len() - 1;
    let mut i = home(h, table.len());
    loop {
        let [tag, n] = table[i];
        if n == 0 {
            if live >= max {
                return Entered::Full;
            }
            table[i] = [h as u32, number];
            return Entered::New;
        }
        if tag == h as u32 && same(n) {
            if replaces {
                table[i] = [tag, number];
                return Entered::Replaced;
            }
            return Entered::Kept;
        }
        i = (i + 1) & mask;
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;

    /// A model: blocks numbered 1.. with a key each; the table's answers checked against a scan of the live blocks.
    struct Model {
        table: [Slot; 64],
        keys: [(u64, u64, u64); 200],
        live: [bool; 200],
        translation: [bool; 200],
        entries: usize,
    }
    impl Model {
        fn new() -> Self {
            Model { table: [[0; 2]; 64], keys: [(0, 0, 0); 200], live: [false; 200], translation: [false; 200], entries: 0 }
        }
        fn h(&self, n: u32) -> u64 {
            let (g, r, c) = self.keys[n as usize];
            hash(g, r, c)
        }
        fn same(&self, n: u32, m: u32) -> bool {
            self.live[m as usize] && self.keys[m as usize] == self.keys[n as usize]
        }
        fn place(&mut self, n: u32, key: (u64, u64, u64), translation: bool) -> Entered {
            (self.keys[n as usize], self.live[n as usize], self.translation[n as usize]) = (key, true, translation);
            let h = self.h(n);
            let keys = self.keys;
            let live = self.live;
            let e = enter(&mut self.table, h, n, translation, |m| live[m as usize] && keys[m as usize] == keys[n as usize], self.entries, 32);
            self.entries += usize::from(e == Entered::New);
            e
        }
        fn kill(&mut self, n: u32) {
            self.live[n as usize] = false;
        }
        fn found(&self, key: (u64, u64, u64)) -> Option<u32> {
            let (g, r, c) = key;
            find(&self.table, hash(g, r, c), |m| self.live[m as usize] && self.keys[m as usize] == key)
        }
    }

    #[test]
    fn hash_keys_frame_offset_half_and_context() {
        let k = hash(0x1234_5000, 0x7f00_0000_0123, 3);
        assert_eq!(k, hash(0x1234_5000, 0x5500_0000_7123, 3), "the RIP's page does not count, only its offset");
        assert_ne!(k, hash(0x1234_6000, 0x7f00_0000_0123, 3));
        assert_ne!(k, hash(0x1234_5000, 0x7f00_0000_0124, 3));
        assert_ne!(k, hash(0x1234_5000, 0xffff_8000_0000_0123, 3));
        assert_ne!(k, hash(0x1234_5000, 0x7f00_0000_0123, 0x8000_0003));
    }

    #[test]
    fn hash_avalanche_two_mib_stride_below_two_gib() {
        let mut old_homes = std::collections::BTreeSet::new();
        let mut new_homes = std::collections::BTreeSet::new();
        let mut tags = std::collections::BTreeSet::new();
        let mask = (1usize << 21) - 1;
        for i in 0..1024u64 {
            let gpa = i << 21;
            let old_key = gpa;
            let old_h = (old_key ^ (old_key >> 31)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            old_homes.insert((old_h as usize) & mask);
            let h = hash(gpa, 0, 0);
            new_homes.insert((h as usize) & mask);
            tags.insert(crate::shared::tag_of(h));
        }
        assert_eq!(old_homes.len(), 1);
        assert_eq!(new_homes.len(), 1023);
        assert_eq!(tags.len(), 1024);
    }

    #[test]
    fn hash_invariant_across_rip_middle_bits() {
        let base = hash(0x1234_5000, 0x0000_7f00_0000_0abc, 0x1234);
        for mid in [0x1000u64, 0xdead_beef_0000, 0x7fff_ffff_f000] {
            assert_eq!(hash(0x1234_5000, mid | 0xabc, 0x1234), base);
            assert_eq!(hash(0x1234_5000, (1 << 63) | mid | 0xabc, 0x1234), hash(0x1234_5000, (1 << 63) | 0xabc, 0x1234));
        }
        assert_ne!(base, hash(0x1234_5000, (1 << 63) | 0xabc, 0x1234));
        assert_ne!(base, hash(0x1234_6000, 0xabc, 0x1234));
        assert_ne!(base, hash(0x1234_5000, 0xabd, 0x1234));
        assert_ne!(base, hash(0x1234_5000, 0xabc, 0x1235));
        let tbase = hash_translation(0x1234_5000, 0x0000_7f00_0000_0abc, 0x1234);
        assert_ne!(tbase, base);
        assert_ne!(tbase, hash_at(0x1234_5000, 0x0000_7f00_0000_0abc, 0x1234));
        for mid in [0x1000u64, 0xdead_beef_0000, 0x7fff_ffff_f000] {
            assert_eq!(hash_translation(0x1234_5000, mid | 0xabc, 0x1234), tbase);
            assert_eq!(
                hash_translation(0x1234_5000, (1 << 63) | mid | 0xabc, 0x1234),
                hash_translation(0x1234_5000, (1 << 63) | 0xabc, 0x1234),
            );
        }
        assert_ne!(tbase, hash_translation(0x1234_5000, (1 << 63) | 0xabc, 0x1234));
    }

    #[test]
    fn every_live_entered_block_is_found_after_kills() {
        let mut m = Model::new();
        for n in 1..=32u32 {
            let key = (u64::from(n % 5) << 12, 0x4000_0000_0000 + u64::from(n) * 8, u64::from(n % 3));
            assert_eq!(m.place(n, key, false), Entered::New);
        }
        assert_eq!(m.place(33, (0, 0x10, 0), false), Entered::Full, "half the slots at most");
        for n in (1..=32u32).step_by(3) {
            m.kill(n);
        }
        for n in 1..=32u32 {
            let want = m.live[n as usize].then_some(n);
            assert_eq!(m.found(m.keys[n as usize]), want, "block {n}");
        }
    }

    #[test]
    fn a_translation_replaces_its_template_and_a_copy_does_not() {
        let mut m = Model::new();
        let key = (0x9000, 0x7f12_3440_b000, 7);
        assert_eq!(m.place(1, key, false), Entered::New);
        assert_eq!(m.place(2, key, false), Entered::Kept, "a copy of the template: the key names one block");
        assert_eq!(m.found(key), Some(1));
        assert_eq!(m.place(3, key, true), Entered::Replaced);
        assert_eq!(m.found(key), Some(3));
        m.kill(1);
        assert_eq!(m.found(key), Some(3));
        m.kill(3);
        assert_eq!(m.found(key), None);
        assert!(m.same(2, 2), "the copy lives on, at its own RIP only");
    }
}
