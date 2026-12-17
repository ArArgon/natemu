//! U2/U3 (docs/restructure/u2-u3-impl.md): the resident's pure lock-free pieces (`cache_s1`), run on threads.
use super::runtime_cache_s1 as s1;
use natemu_abi::execution::cache;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};

fn slots() -> Vec<AtomicU64> {
    (0..cache::DISPATCH_SLOTS).map(|_| AtomicU64::new(cache::NO_CONTEXT)).collect()
}

/// D10: two vCPUs claiming the same contexts in opposite orders agree on every slot number, and no two contexts share
/// a slot.
#[test]
fn d10_opposite_claim_orders_agree_on_slot_numbers() {
    for round in 0..200u64 {
        let table = slots();
        let contexts: Vec<u64> = (0..40).map(|i| 0x1000 + round * 64 + i).collect();
        let (a, b) = std::thread::scope(|s| {
            let a = s.spawn(|| contexts.iter().map(|&c| s1::claim_slot(&table, c)).collect::<Vec<_>>());
            let b = s.spawn(|| contexts.iter().rev().map(|&c| s1::claim_slot(&table, c)).collect::<Vec<_>>());
            (a.join().unwrap(), b.join().unwrap())
        });
        let b: Vec<usize> = b.into_iter().rev().collect();
        assert_eq!(a, b, "round {round}");
        let mut seen = std::collections::HashSet::new();
        for (&k, &c) in a.iter().zip(&contexts) {
            assert!(k >= 1 && seen.insert(k), "slot {k} twice");
            assert_eq!(table[k].load(SeqCst), c);
            assert_eq!(s1::claim_slot(&table, c), k, "a claimed context keeps its slot");
        }
        assert_eq!(table[0].load(SeqCst), cache::NO_CONTEXT, "slot 0 is the dispatcher itself");
    }
}

/// D10: with every slot taken a new context gets none (its blocks exit to the miss), a held one keeps its own, and
/// emptying the slots (the store's reclamation) starts the numbering again.
#[test]
fn d10_exhaustion_gives_no_slot_and_a_reclamation_frees_them() {
    let table = slots();
    for c in 0..cache::DISPATCH_SLOTS as u64 - 1 {
        assert_eq!(s1::claim_slot(&table, c), c as usize + 1);
    }
    assert_eq!(s1::claim_slot(&table, 9999), 0);
    assert_eq!(s1::claim_slot(&table, 5), 6);
    for s in &table {
        s.store(cache::NO_CONTEXT, SeqCst);
    }
    assert_eq!(s1::claim_slot(&table, 9999), 1);
}

/// D10: once slots are full, `find_slot` returns existing contexts' slots read-only and `0` for unslotted contexts
/// without ever claiming an empty slot.
#[test]
fn d10_find_slot_returns_existing_slot_when_full_and_zero_for_extra() {
    let table = slots();
    // Before filling: `find_slot` must never claim an empty slot.
    assert_eq!(s1::find_slot(&table, 42), 0);
    assert_eq!(table[1].load(SeqCst), cache::NO_CONTEXT);

    for c in 0..cache::DISPATCH_SLOTS as u64 - 1 {
        assert_eq!(s1::claim_slot(&table, c), c as usize + 1);
    }
    let extra = 99_999u64;
    assert_eq!(s1::claim_slot(&table, extra), 0);
    for c in [0u64, 5, 63, cache::DISPATCH_SLOTS as u64 - 2] {
        assert_eq!(s1::find_slot(&table, c), c as usize + 1);
    }
    assert_eq!(s1::find_slot(&table, extra), 0);
}

/// D10 (`[B-SELECT-L1-POST-RESET]`): after `cache::reset()`, retained table `now` still holds `l1_contexts[now] = A`
/// with `l1_slots[now] = 0` and `slots_full = 0`. If peers fill slots `1..=127` (with `A` owning slot `k`) and this
/// vCPU binds an unslotted context `B` to another table `t_B != now`, the single `slots_full: 0 -> 1` transition
/// resolves `l1_slots[now]` to `k` (and records `slot_contexts[k] = A` + returns `(k, now)` for `write_slot`) so
/// later O(1) `select_l1(A)` hits never strand `A` on `DISPATCH_MISS`.
#[test]
fn d10_post_reset_retained_table_resolves_slot_on_slots_full_transition() {
    let vm_slots = slots();
    // Peers fill all 127 VM slots (`0..127`), with `ctx_a = 42` owning slot `43` and `ctx_c = 7` owning slot `8`.
    for c in 0..cache::DISPATCH_SLOTS as u64 - 1 {
        assert_eq!(s1::claim_slot(&vm_slots, c), c as usize + 1);
    }
    let ctx_a = 42u64;
    let ctx_b = 99_999u64; // unslotted (128th context)
    let ctx_c = 7u64;
    let ctx_unslotted_retained = 88_888u64;

    // Post-reset per-vCPU state: tables 0, 2, 3 retained contexts across reset with `l1_slots == 0`, `slots_full == 0`.
    let mut l1_contexts = [cache::NO_CONTEXT; cache::L1_TABLES];
    let mut l1_slots = [0u64; cache::L1_TABLES];
    let mut slot_contexts = [cache::NO_CONTEXT; cache::DISPATCH_SLOTS];
    let mut slots_full = 0u64;
    l1_contexts[0] = ctx_a;
    l1_contexts[1] = ctx_b;
    l1_contexts[2] = ctx_c;
    l1_contexts[3] = ctx_unslotted_retained;

    // Binding unslotted `B` onto table 1 triggers the one-time `slots_full: 0 -> 1` transition.
    let (writes, count) = s1::bind_slot_in(
        &vm_slots,
        &l1_contexts,
        &mut l1_slots,
        &mut slot_contexts,
        &mut slots_full,
        1,
        ctx_b,
        |k, prev, ctx| panic!("unexpected slot conflict k={k} prev={prev} ctx={ctx}"),
    );
    assert_eq!(slots_full, 1);
    assert_eq!(l1_slots[1], 0, "unslotted B gets slot 0 (DISPATCH_MISS)");
    assert_eq!(l1_slots[0], 43, "retained table 0 (A) must resolve to its peer slot 43");
    assert_eq!(l1_slots[2], 8, "retained table 2 (C) must resolve to its peer slot 8");
    assert_eq!(l1_slots[3], 0, "unslotted retained table 3 stays 0");
    assert_eq!(slot_contexts[43], ctx_a);
    assert_eq!(slot_contexts[8], ctx_c);
    assert_eq!(&writes[..count], &[(43, 0), (8, 2)]);

    // Simulate `dispatcher_for(A)` on table 0 without calling `bind_slot` again (since `slots_full == 1`):
    let k_a = l1_slots[0] as usize;
    assert!(k_a == 43 && l1_contexts[0] == ctx_a && slot_contexts[k_a] == ctx_a);

    // Subsequent bind of another already-slotted context `ctx_d = 100` onto table 1 while `slots_full == 1`
    // uses read-only `find_slot` and binds slot 101 directly.
    let ctx_d = 100u64;
    l1_contexts[1] = ctx_d;
    let (writes2, count2) = s1::bind_slot_in(
        &vm_slots,
        &l1_contexts,
        &mut l1_slots,
        &mut slot_contexts,
        &mut slots_full,
        1,
        ctx_d,
        |k, prev, ctx| panic!("unexpected slot conflict k={k} prev={prev} ctx={ctx}"),
    );
    assert_eq!(l1_slots[1], 101);
    assert_eq!(slot_contexts[101], ctx_d);
    assert_eq!(&writes2[..count2], &[(101, 1)]);
}

/// Piece L: a model of the resident's linear index over an L1 of `(tag, block, large)` entries by `(table, slot)`.
struct Lin {
    arena: Vec<cache::L1FrameItem>,
    used: u64,
    heads: Vec<u64>,
    epoch: u64,
    entries: std::collections::HashMap<(usize, usize), (u64, u32, bool)>,
}
impl Lin {
    fn new() -> Self {
        Self {
            arena: vec![cache::L1FrameItem::default(); 4096],
            used: 0,
            heads: vec![0; cache::LIN_BUCKETS],
            epoch: 7,
            entries: Default::default(),
        }
    }
    fn fill(&mut self, t: usize, slot: usize, tag: u64, id: u32, bytes: u32, large: bool) {
        self.entries.insert((t, slot), (tag, id, large));
        let (first, last) = s1::span_of(tag, bytes, 0, false);
        for key in s1::lin_keys_span(first, last, large).into_iter().flatten() {
            s1::lin_push(&mut self.heads[cache::lin_bucket(key)], self.epoch, &mut self.arena, &mut self.used, t, slot, id);
        }
    }
    /// INVLPG of `address`: the entries emptied, and the items visited.
    fn invlpg(&mut self, address: u64) -> (Vec<(usize, usize)>, u64) {
        let (mut gone, mut walked) = (Vec::new(), 0);
        for key in [address >> 12, cache::LIN_REGION | address >> 21] {
            let entries = &mut self.entries;
            walked += s1::lin_walk(&mut self.heads[cache::lin_bucket(key)], self.epoch, &mut self.arena, |t, slot, id| {
                match entries.get(&(t, slot)) {
                    Some(&(tag, held, large)) if held == id => {
                        if s1::lin_covers(tag, large, key) {
                            entries.remove(&(t, slot));
                            gone.push((t, slot));
                            false
                        } else {
                            true
                        }
                    }
                    _ => false,
                }
            });
        }
        gone.sort();
        (gone, walked)
    }
}

#[test]
fn lin_an_entry_is_found_from_each_page_it_covers_and_from_no_other() {
    let mut l = Lin::new();
    l.fill(0, 1, 0x40_1ff0, 10, 0x20, false); // crosses into 0x402000
    l.fill(0, 2, 0x40_3000, 11, 0x10, false);
    l.fill(1, 3, 0x7fff_0000_0040, 12, 8, false);
    assert_eq!(l.invlpg(0x40_5000).0, vec![]);
    assert_eq!(l.invlpg(0x40_2abc).0, vec![(0, 1)], "from its second page");
    assert_eq!(l.invlpg(0x40_1000).0, vec![], "already gone: its other item is stale and unlinked");
    l.fill(0, 1, 0x40_1ff0, 10, 0x20, false);
    assert_eq!(l.invlpg(0x40_1000).0, vec![(0, 1)], "from its first page");
    assert_eq!(l.invlpg(0x40_3fff).0, vec![(0, 2)]);
    assert_eq!(l.invlpg(0x7fff_0000_0000).0, vec![(1, 3)]);
    assert!(l.entries.is_empty());
}

#[test]
fn lin_a_large_leaf_entry_goes_with_any_page_of_its_region() {
    let mut l = Lin::new();
    l.fill(0, 1, 0xffff_ffff_8120_0040, 20, 0x30, true);
    l.fill(0, 2, 0xffff_ffff_8120_1040, 21, 0x30, false);
    l.fill(0, 3, 0xffff_ffff_813f_fff8, 22, 0x10, true); // crosses into the next region
    assert_eq!(l.invlpg(0xffff_ffff_8100_0000).0, vec![], "another region");
    assert_eq!(l.invlpg(0xffff_ffff_8140_5000).0, vec![(0, 3)], "its second region");
    assert_eq!(l.invlpg(0xffff_ffff_8130_0000).0, vec![(0, 1)], "a page it has no code in");
    assert_eq!(l.entries.len(), 1, "the 4 KiB entry of the region stays: {:?}", l.entries);
    assert_eq!(l.invlpg(0xffff_ffff_8120_1000).0, vec![(0, 2)]);
}

#[test]
fn lin_a_reused_slot_is_not_emptied_through_its_old_item() {
    let mut l = Lin::new();
    l.fill(0, 5, 0x1000, 30, 4, false);
    l.fill(0, 5, 0x8_0000, 31, 4, false); // the same way, another block and page
    assert_eq!(l.invlpg(0x1000).0, vec![]);
    assert_eq!(l.entries[&(0, 5)], (0x8_0000, 31, false));
    assert_eq!(l.invlpg(0x8_0123).0, vec![(0, 5)]);
}

#[test]
fn lin_a_walk_visits_only_its_buckets_and_drops_stale_items() {
    let mut l = Lin::new();
    for i in 0..500u64 {
        l.fill(0, i as usize, 0x10_0000 + (i << 12), 100 + i as u32, 4, false);
    }
    for round in 0..3 {
        l.fill(1, 9, 0x5000, 40 + round, 4, false); // three fills of one slot: two stale items
    }
    let (gone, walked) = l.invlpg(0x5000);
    assert_eq!(gone, vec![(1, 9)]);
    assert!(walked <= 8, "{walked} items walked for one page of 500 entries");
    assert_eq!(l.invlpg(0x5000), (vec![], 0), "the chain is empty again");
}

#[test]
fn lin_a_head_of_another_epoch_is_empty() {
    let mut l = Lin::new();
    l.fill(0, 1, 0x1000, 50, 4, false);
    l.epoch += 1; // a CR3 load: every non-global entry went with it
    l.entries.clear();
    assert_eq!(l.invlpg(0x1000), (vec![], 0));
    l.fill(0, 2, 0x1000, 51, 4, false);
    assert_eq!(s1::lin_first(l.heads[cache::lin_bucket(1)], l.epoch - 1), 0);
    assert_eq!(l.invlpg(0x1000), (vec![(0, 2)], 1), "the old epoch's item is not on the new chain");
}

/// Piece 2 (sequence A): one page's shared state, an adopter (bit 1) of a block the placer (bit 0) labelled `G`, and a
/// writer, stepped by hand in every order that matters.
struct Page {
    mask: AtomicU64,
    gens: Vec<std::sync::atomic::AtomicU32>,
    latch: AtomicU64,
    /// The vCPUs a writer's clear removed: each is posted, and drains its L1 entries of the page.
    posted: AtomicU64,
}
const G: u32 = 5;
const PLACER: u64 = 1;
const ADOPTER: u64 = 2;
impl Page {
    fn new() -> Self {
        Self {
            mask: AtomicU64::new(PLACER),
            gens: vec![std::sync::atomic::AtomicU32::new(G)],
            latch: AtomicU64::new(0),
            posted: AtomicU64::new(0),
        }
    }
    fn mark(&self) {
        self.mask.fetch_or(ADOPTER, SeqCst);
    }
    fn admit(&self) -> s1::Admit {
        s1::admit_in([0, u64::MAX], [G, 0], &self.gens, &self.latch, |_| self.mask.load(SeqCst) & ADOPTER != 0)
    }
    /// `written`'s two steps (R4, pre-store): clear, then bump.
    fn clear(&self) {
        self.posted.fetch_or(natemu_abi::shared::clear(&self.mask), SeqCst);
    }
    fn bump(&self) {
        natemu_abi::shared::bump_latched(&self.gens[0], &self.latch);
    }
    /// The writer's writable install after `written`: it reads the marks again, and a mark set since takes the write
    /// path again.
    fn install(&self) {
        if self.mask.load(SeqCst) != 0 {
            self.clear();
            self.bump();
        }
    }
    /// `rechecked` (R4, post-store): fence, and if any bit is set, bump, then clear.
    fn recheck(&self) {
        if self.mask.load(SeqCst) != 0 {
            self.bump();
            self.clear();
        }
    }
    /// The adopter holds an L1 entry of a dead block and nobody will tell it.
    fn stale(&self, filled: bool) -> bool {
        filled && self.gens[0].load(SeqCst) != G && self.posted.load(SeqCst) & ADOPTER == 0
    }
}

#[test]
fn admit_refuses_or_is_posted_in_every_order_against_a_pre_store_write() {
    use s1::Admit::*;
    // The write wholly before the mark: the generation moved.
    let p = Page::new();
    (p.clear(), p.bump(), p.install(), p.mark());
    assert_eq!(p.admit(), Stale);
    // The mark before the clear, the label and the last look after the bump: refused twice over.
    let p = Page::new();
    (p.mark(), p.clear(), p.bump());
    assert_eq!(p.admit(), Stale);
    // Everything before the write: admitted, and the clear posts it.
    let p = Page::new();
    p.mark();
    assert_eq!(p.admit(), Yes);
    (p.clear(), p.bump(), p.install());
    assert!(!p.stale(true));
    // The mark between the clear and the bump, admitted before the bump: the writer's install sees the mark and clears
    // again.
    let p = Page::new();
    (p.clear(), p.mark());
    assert_eq!(p.admit(), Yes, "the hole a second clear closes");
    (p.bump(), p.install());
    assert!(!p.stale(true));
}

#[test]
fn admit_refuses_or_is_posted_in_every_order_against_a_post_store_recheck() {
    use s1::Admit::*;
    // Marked before the recheck: admitted, then posted by its clear.
    let p = Page::new();
    p.mark();
    assert_eq!(p.admit(), Yes);
    p.recheck();
    assert!(!p.stale(true));
    // Marked between its bump and its clear: the label reads the new generation.
    let p = Page::new();
    (p.bump(), p.mark());
    assert_eq!(p.admit(), Stale);
    p.clear();
    // Marked after it: the same.
    let p = Page::new();
    (p.recheck(), p.mark());
    assert_eq!(p.admit(), Stale);
}

/// The mutation sequence A forbids: the generation read BEFORE the mark (what a lookup's own check is). A recheck
/// between the two kills the block, clears only the placer, and the adopter fills an entry nobody drains.
#[test]
fn admit_with_the_label_before_the_mark_keeps_a_dead_block() {
    let p = Page::new();
    let early = p.gens[0].load(SeqCst);
    p.recheck();
    p.mark();
    let admitted = early == G && p.mask.load(SeqCst) & ADOPTER != 0;
    assert!(admitted && p.stale(true), "the mutated order admits a block that died unposted");
    // The right order at the same point refuses.
    assert_eq!(p.admit(), s1::Admit::Stale);
}

/// A wrap waiting for its flush admits nothing, whatever the generations say.
#[test]
fn admit_refuses_everything_while_the_wrap_latch_is_set() {
    let p = Page::new();
    p.mark();
    p.latch.store(1, SeqCst);
    assert_eq!(p.admit(), s1::Admit::Flushed);
    p.latch.store(0, SeqCst);
    assert_eq!(p.admit(), s1::Admit::Yes);
    p.gens[0].store(natemu_abi::shared::ROLLED, SeqCst);
    assert_eq!(
        s1::admit_in([0, u64::MAX], [natemu_abi::shared::ROLLED, 0], &p.gens, &p.latch, |_| true),
        s1::Admit::Stale
    );
}

/// On threads: an adopter and writers of both kinds, many rounds. An admitted block is live, or its adopter posted.
#[test]
fn admit_never_keeps_a_dead_block_unposted_under_racing_writes() {
    for round in 0..4000u32 {
        let p = Page::new();
        let filled = std::thread::scope(|s| {
            let adopter = s.spawn(|| {
                p.mark();
                p.admit() == s1::Admit::Yes
            });
            s.spawn(|| {
                if round % 2 == 0 {
                    (p.clear(), p.bump());
                } else {
                    p.recheck();
                }
            });
            adopter.join().unwrap()
        });
        // (The pre-store writer's install, once both are done: the store itself comes after it.)
        if round % 2 == 0 {
            p.install();
        }
        assert!(!p.stale(filled), "round {round}");
    }
}

/// Piece 4 (D11): a block compiled without an x87 guess is anyone's; a guessed one is used until its test has fired on
/// this vCPU at its RIP, never after.
#[test]
fn d11_a_guessed_block_is_refused_once_its_test_fired_here() {
    assert!(s1::spec_admits(0, false) && s1::spec_admits(0, true));
    assert!(s1::spec_admits(1, false));
    assert!(!s1::spec_admits(1, true));
}

/// Piece 4 (D11): the guessed copy and the copy without a guess are both published under one key (neither adopts the
/// other), and each vCPU's lookup takes the first it uses: the vCPU the guess is wrong for is never offered the
/// guessed one again, and the vCPU it is right for keeps it.
#[test]
fn d11_guessed_and_plain_copies_coexist_under_one_key() {
    use natemu_abi::shared::{Probe, Published, Table};
    let gens: Vec<std::sync::atomic::AtomicU32> = (0..4).map(|_| std::sync::atomic::AtomicU32::new(0)).collect();
    let block = |spec: u32| {
        // SAFETY: `Block` is plain integers; all-zero is a valid one.
        let mut b: cache::Block = unsafe { std::mem::zeroed() };
        (b.rip, b.context, b.source_gpa, b.spec, b.state) = (0x8048_000, 3, [0x1000, u64::MAX], spec, cache::BLOCK_READY);
        b
    };
    let records = [block(0), block(1), block(0), block(1)]; // ids 1 (guessed, vCPU A's) and 2 (plain, vCPU B's)
    let slots: Vec<AtomicU64> = (0..64).map(|_| AtomicU64::new(0)).collect();
    let table = Table { slots: &slots, epoch: 1, window: 64 };
    let hash = natemu_abi::fkeys::hash(0x1000, 0x8048_000, 3);
    let publish = |id: u32| table.publish(hash, id, |cand| s1::publish_probe(&records[id as usize], &records[cand as usize], &gens, 0));
    assert_eq!(publish(1), Published::Here);
    assert_eq!(publish(2), Published::Here, "the plain copy does not adopt the guessed one");
    assert_eq!(publish(3), Published::Adopt(1), "a second guessed copy does");
    let find = |varied: bool| {
        table.find(hash, |cand| if s1::spec_admits(records[cand as usize].spec, varied) { Probe::Match } else { Probe::Other })
    };
    assert_eq!(find(false), Some(1), "the vCPU the guess holds for keeps its copy");
    assert_eq!(find(true), Some(2), "the vCPU it failed on passes it over, every time");
    assert_eq!(find(true), Some(2));
}

/// Piece 7: the one rule for a link's form.
#[test]
fn link_decide_gives_direct_forms_only_where_every_vcpu_may_take_them() {
    use s1::{Form, LinkFacts, link_decide};
    let base = LinkFacts {
        source_pic: false,
        target_absolute: true,
        local: true,
        pic_local: false,
        target_guarded: true,
        target_pic_guarded: false,
        spec_ok: true,
        rep_exit: false,
        has_slot: true,
    };
    assert_eq!(link_decide(base), Form::Local);
    // U6: into a guarded position-independent translation, from absolute and from position-independent code alike;
    // a local link still wins, an x87 guess the source lacks and a REP self-exit still refuse it.
    let to_pic = LinkFacts { target_absolute: false, local: false, target_guarded: false, target_pic_guarded: true, ..base };
    assert_eq!(link_decide(to_pic), Form::GuardedPic);
    assert_eq!(link_decide(LinkFacts { source_pic: true, ..to_pic }), Form::GuardedPic);
    assert_eq!(link_decide(LinkFacts { source_pic: true, pic_local: true, ..to_pic }), Form::Local);
    assert_eq!(link_decide(LinkFacts { spec_ok: false, ..to_pic }), Form::Checked);
    assert_eq!(link_decide(LinkFacts { rep_exit: true, ..to_pic }), Form::None);
    assert_eq!(link_decide(LinkFacts { target_pic_guarded: false, ..to_pic }), Form::Checked);
    assert_eq!(link_decide(LinkFacts { local: false, ..base }), Form::Guarded, "another page: through its stub");
    assert_eq!(link_decide(LinkFacts { local: false, target_guarded: false, ..base }), Form::Checked);
    // A position-independent source runs at several addresses: never a guarded link, a local one only by its own rule.
    let pic = LinkFacts { source_pic: true, ..base };
    assert_eq!(link_decide(pic), Form::Checked, "absolute pages mean nothing to code that runs at several");
    assert_eq!(link_decide(LinkFacts { pic_local: true, ..pic }), Form::Local);
    assert_eq!(link_decide(LinkFacts { pic_local: true, local: false, target_absolute: false, ..pic }), Form::Local);
    // A target compiled for an x87 guess, from a source compiled without one: only through the taker's own L1.
    assert_eq!(link_decide(LinkFacts { spec_ok: false, ..base }), Form::Checked);
    assert_eq!(link_decide(LinkFacts { spec_ok: false, local: false, ..base }), Form::Checked);
    // A REP self-exit must reach the resident unless its link is direct; a context without a slot has no checked link.
    assert_eq!(link_decide(LinkFacts { rep_exit: true, ..base }), Form::Local);
    assert_eq!(link_decide(LinkFacts { rep_exit: true, local: false, target_guarded: false, ..base }), Form::None);
    assert_eq!(link_decide(LinkFacts { has_slot: false, local: false, target_guarded: false, ..base }), Form::None);
    // Not a block's own RIP (or no code): never direct.
    assert_eq!(link_decide(LinkFacts { target_absolute: false, ..base }), Form::Checked);
}

/// Piece 7: a local link needs every (linear page, frame) pair of the target in the source: equal frames at another
/// linear page are an alias that can remap apart.
#[test]
fn local_pairs_needs_the_targets_pages_and_frames_in_the_source() {
    const NONE: u64 = u64::MAX;
    assert!(s1::local_pairs(0x40_1080, [0x7000, NONE], 0x40_1000, [0x7000, NONE]));
    assert!(!s1::local_pairs(0x40_2080, [0x7000, NONE], 0x40_1000, [0x7000, NONE]), "the same frame at another page");
    assert!(!s1::local_pairs(0x40_1080, [0x8000, NONE], 0x40_1000, [0x7000, NONE]), "the same page from another frame");
    // A crossing source holds both its pages; a crossing target needs both in it.
    assert!(s1::local_pairs(0x40_2010, [0x9000, NONE], 0x40_1ff0, [0x7000, 0x9000]));
    assert!(s1::local_pairs(0x40_1ffc, [0x7000, 0x9000], 0x40_1ff0, [0x7000, 0x9000]));
    assert!(!s1::local_pairs(0x40_1ffc, [0x7000, 0x9000], 0x40_1000, [0x7000, NONE]), "its second page is not the source's");
    assert!(!s1::local_pairs(0x40_1ffc, [0x7000, 0xa000], 0x40_1ff0, [0x7000, 0x9000]));
}

/// Piece 7: every word the linker writes into published code, and the word it replaces, is of the set that may
/// change under execution; the mutation (a link in a RIP move's first word, a `movz`) is refused.
#[test]
fn every_link_word_pair_is_patchable_and_a_movz_is_not() {
    use natemu_abi::shared::patchable;
    let svc_link = natemu_abi::pic::SVC_LINK;
    let b = s1::branch_in_reach(0x10_0000, 0x10_4000).unwrap();
    let cold = s1::branch_in_reach(0x10_0000, 0x10_0040).unwrap(); // a trampoline's `b` to its cold exit
    assert_eq!(b, 0x1400_1000);
    assert!(patchable(svc_link, b), "L-s");
    assert!(patchable(cold, b), "L-b");
    let movz_x0 = 0xd280_0000u32;
    assert!(!patchable(movz_x0, b), "the first word of a RIP move is never patched");
    assert!(!patchable(svc_link, movz_x0));
    assert_eq!(s1::branch_in_reach(0, 1 << 27), None, "out of `b` reach");
    assert_eq!(s1::branch_in_reach(1 << 27, 0), Some(0x1400_0000 | 0x0200_0000), "the last offset back");
    assert_eq!(s1::branch_in_reach(0, (1 << 27) - 4), Some(0x1400_0000 | 0x01ff_ffff));
    assert_eq!(s1::branch_in_reach(0, 6), None);
}

#[test]
fn decode_branch_target_roundtrips_and_rejects_invalid() {
    // Forward, self, and backward B instructions.
    assert_eq!(s1::decode_branch_target(0x10_0000, 0x1400_0000), Some(0x10_0000));
    let fwd = s1::branch_in_reach(0x10_0000, 0x10_4000).unwrap();
    assert_eq!(s1::decode_branch_target(0x10_0000, fwd), Some(0x10_4000));
    let bwd = s1::branch_in_reach(0x10_4000, 0x10_0000).unwrap();
    assert_eq!(s1::decode_branch_target(0x10_4000, bwd), Some(0x10_0000));

    // Maximum ±128 MiB offsets.
    let max_fwd = s1::branch_in_reach(0, (1 << 27) - 4).unwrap();
    assert_eq!(s1::decode_branch_target(0, max_fwd), Some((1 << 27) - 4));
    let max_bwd = s1::branch_in_reach(1 << 27, 0).unwrap();
    assert_eq!(s1::decode_branch_target(1 << 27, max_bwd), Some(0));

    // Reject negative target offsets and u64 overflow.
    assert_eq!(s1::decode_branch_target((1 << 27) - 4, max_bwd), None);
    assert_eq!(s1::decode_branch_target(0, 0x17ff_ffff), None);
    assert_eq!(s1::decode_branch_target(u64::MAX - 3, 0x1400_0001), None);
    assert_eq!(s1::decode_branch_target(u64::MAX - 3, 0x1400_0000), Some(u64::MAX - 3));

    // Reject non-B instructions (NOP, BL, B.cond, SVC, MOVZ).
    for non_b in [
        natemu_abi::execution::NOP,
        0x9400_0001,
        0x5400_0000,
        natemu_abi::pic::SVC_LINK,
        0xd280_0000,
    ] {
        assert_eq!(s1::decode_branch_target(0x10_0000, non_b), None, "word {non_b:#010x} must be rejected");
    }
}

/// Piece 8 (guard A, sequence E): a frame's chain lists its L1 entries and the code-TLB slots it was filled into. Its
/// drain empties each slot that still holds the frame, and no other; the mutation (the code-TLB items skipped) leaves
/// an entry that an old stub passes.
#[test]
fn guard_a_a_frames_drain_empties_its_code_tlb_slots() {
    let frame = 0x1234_5000u64;
    let other = 0x0777_7000u64;
    let va = 0x7f00_1234_5000u64;
    let mut ctlb = vec![0u64; cache::CTLB_ENTRIES];
    let mut arena = vec![cache::L1FrameItem::default(); 16];
    let (mut head, mut used) = (0u32, 0u64);
    let slot = cache::ctlb_slot(va);
    // The frame filled at generation 7: one L1 entry and its page's code-TLB slot; a second slot, since refilled by
    // another frame's page.
    ctlb[slot] = cache::ctlb_entry(va, frame, 7);
    s1::l1_arena_push(&mut head, &mut arena, &mut used, 1, 42, 900);
    s1::l1_arena_push(&mut head, &mut arena, &mut used, cache::CTLB_ITEM as usize, 0, slot as u32);
    let reused = cache::ctlb_slot(va + 0x9000);
    ctlb[reused] = cache::ctlb_entry(va + 0x9000, other, 3);
    s1::l1_arena_push(&mut head, &mut arena, &mut used, cache::CTLB_ITEM as usize, 0, reused as u32);
    let stub_of = |generation: u32| cache::ctlb_entry(va, frame, generation);
    assert_eq!(ctlb[slot], stub_of(7), "the stub placed at generation 7 passes");
    let drain = |ctlb: &mut [u64], head: &mut u32, skip_ctlb: bool| {
        let (mut l1, mut emptied) = (Vec::new(), 0);
        s1::l1_arena_drain_page(head, &arena, |t, s, id| {
            if t == cache::CTLB_ITEM as usize {
                if !skip_ctlb && cache::ctlb_frame(ctlb[id as usize]) == Some(frame >> 12) {
                    ctlb[id as usize] = 0;
                    emptied += 1;
                }
            } else {
                l1.push((t, s, id));
            }
        });
        (l1, emptied)
    };
    // The mutation first, on a copy: the entry stays, and the dead block's stub still passes.
    let (mut ctlb_m, mut head_m) = (ctlb.clone(), head);
    assert_eq!(drain(&mut ctlb_m, &mut head_m, true), (vec![(1, 42, 900)], 0));
    assert_eq!(ctlb_m[slot], stub_of(7), "a drain that skips the code TLB leaves the old stub passing");
    // The drain: the frame's slot is emptied, the reused one kept, the L1 entry handed over, the chain gone.
    assert_eq!(drain(&mut ctlb, &mut head, false), (vec![(1, 42, 900)], 1));
    assert_eq!((ctlb[slot], head), (0, 0));
    assert_eq!(ctlb[reused], cache::ctlb_entry(va + 0x9000, other, 3));
    // Filled again after the kill, with the generation the write left: the old stub misses, the new block's passes.
    ctlb[slot] = cache::ctlb_entry(va, frame, 8);
    assert_ne!(ctlb[slot], stub_of(7));
    assert_eq!(ctlb[slot], stub_of(8));
}

/// U3: a direct link is refused into a block that overlaps any vCPU's stop RIP or fence, its first byte included.
#[test]
fn a_block_overlapping_any_vcpus_limit_takes_no_direct_link() {
    let limits = || [[0x1010u64, 0x1011], [0, 0], [0x3000, 0x4000], [5, 5]].into_iter();
    let limited = |rip, bytes| {
        let (first, last) = s1::span_of(rip, bytes, 0, false);
        s1::limited_span(limits(), first, last)
    };
    assert!(limited(0x1000, 0x20), "the stop RIP inside");
    assert!(limited(0x1010, 4), "at its first byte: a link skips the lookup that stops there");
    assert!(!limited(0x1011, 4) && !limited(0x1000, 0x10), "beside it");
    assert!(limited(0x2ff0, 0x20) && limited(0x3ffc, 8), "a fence's edges");
    assert!(!limited(0x4000, 8) && !limited(0, 0x1000), "empty ranges limit nothing");
}

/// U7 (docs/restructure/u7-io5.md): the aliases of one frame (the same code at another address in each process
/// that execs it) are each filed under their own address, so a lookup reads its own record and not every alias's,
/// and a publication reads the frame key's one shared template and no other alias. Under the frame's key alone
/// (`fkeys::hash` for every record) the lookups below read 2,080 records and the publications 2,016.
#[test]
fn u7_a_frames_aliases_are_not_one_probe_chain() {
    use natemu_abi::shared::Table;
    use s1::{Mapped, MappedPage, PublishOutcome};
    use std::cell::{Cell, UnsafeCell};
    use std::sync::atomic::AtomicU32;
    const ALIASES: u32 = 64;
    let (gpa0, context, offset) = (0x5000u64, 3u64, 0x120u64);
    let rip_of = |k: u32| 0x5555_0000_0000 + (u64::from(k) << 12) + offset;
    let gens: Vec<AtomicU32> = (0..16).map(|_| AtomicU32::new(1)).collect();
    let slots: Vec<AtomicU64> = (0..4096).map(|_| AtomicU64::new(0)).collect();
    let table = Table { slots: &slots, epoch: 1, window: 4096 };
    // Ids 1..=ALIASES and ALIASES + 2: absolute relocatable records of the frame, one an address; ALIASES + 1: its
    // translation.
    let record = |k: u32, flags: u32| {
        // SAFETY: `Block` is plain integers; all-zero is a valid one.
        let mut b: cache::Block = unsafe { std::mem::zeroed() };
        (b.rip, b.context, b.source_gpa, b.flags) = (rip_of(k), context, [gpa0, u64::MAX], flags);
        (b.guest_bytes, b.page_generations, b.state) = (16, [1, 0], cache::BLOCK_UNREADY);
        UnsafeCell::new(b)
    };
    let (trans_id, late_id) = (ALIASES + 1, ALIASES + 2);
    let blocks: Vec<UnsafeCell<cache::Block>> = (0..=late_id)
        .map(|k| record(k, if k == trans_id { cache::TRANSLATION | cache::RELOCATABLE } else { cache::RELOCATABLE }))
        .collect();
    // Every record a probe reads, counted once a probe (a candidate is read again after its walk).
    let (read, last) = (Cell::new(0u64), Cell::new(0u32));
    let block_by_id = |id: u32| {
        if last.replace(id) != id {
            read.set(read.get() + 1);
        }
        unsafe { &*blocks[id as usize].get() }
    };
    let reads = |f: &mut dyn FnMut()| {
        (read.set(0), last.set(0));
        f();
        read.get()
    };
    let publish = |id: u32| {
        s1::publish_record(
            &table,
            block_by_id,
            |id: u32| blocks[id as usize].get(),
            &gens,
            &|| 0,
            id,
            1,
            1,
            |_| true,
            || true,
            || 1,
            || {},
            |_| {},
            |_| panic!("no alias adopts another"),
        )
    };
    let live = |hash: u64| {
        let mut n = 0;
        table.find(hash, |_| {
            n += 1;
            natemu_abi::shared::Probe::Other
        });
        n
    };
    let mut published = 0;
    for id in 1..=ALIASES {
        published += reads(&mut || assert_eq!(publish(id), PublishOutcome::Ready(id)));
    }
    // (A publication reads its own record, and the key's template where it asks for the shared slot, each perhaps
    // twice: nothing that grows with the aliases.)
    assert!(published <= 4 * u64::from(ALIASES), "publications read {published} records");
    assert_eq!(live(natemu_abi::fkeys::hash(gpa0, rip_of(1), context)), 1, "one shared template a frame key, not one an alias");
    let mut looked = 0;
    for id in 1..=ALIASES {
        looked += reads(&mut || {
            let found = s1::find_executable(&table, block_by_id, rip_of(id), gpa0, context, &gens, &|| 0, &mut |_| Mapped::Yes(0));
            assert_eq!(found, Ok((Some((id, 0)), false)), "alias {id} is found at its own address");
        });
    }
    assert!(looked <= u64::from(ALIASES) + u64::from(ALIASES) / 8, "{ALIASES} lookups read {looked} records");
    // An address the frame was never run at: no alias is read to learn that.
    let absent = reads(&mut || {
        let found = s1::find_executable(&table, block_by_id, rip_of(ALIASES + 7), gpa0, context, &gens, &|| 0, &mut |_| Mapped::Yes(0));
        assert_eq!(found, Ok((None, false)));
    });
    assert!(absent <= 1, "a miss read {absent} records");
    // A template for that address, for any vCPU: the key's shared one (the first alias published), read alone.
    let template = |hint: Option<u32>, pic: u64| {
        s1::find_template(&table, block_by_id, rip_of(ALIASES + 7), gpa0, context, pic, &gens, &|| 0, |_| MappedPage::Unknown, hint, true).0
    };
    assert_eq!(reads(&mut || assert_eq!(template(None, cache::PIC_USER), Some(1))), 1);
    assert_eq!(template(Some(5), cache::PIC_USER), Some(1), "the shared template before the vCPU's own hint");
    // The shared template dead (its record only: the frame is not written): the vCPU's hint serves, checked as a
    // probe's candidate is, and the next alias published takes the dead one's slot in place.
    unsafe { s1::mark_block_dead(blocks[1].get()) };
    assert_eq!(template(None, cache::PIC_USER), None);
    assert_eq!(template(Some(5), cache::PIC_USER), Some(5));
    assert_eq!(publish(late_id), PublishOutcome::Ready(late_id));
    assert_eq!(template(None, cache::PIC_USER), Some(late_id));
    assert_eq!(live(natemu_abi::fkeys::hash(gpa0, rip_of(1), context)), 1, "replaced in place");
    // A translation is found by the frame's key too, and first.
    assert_eq!(publish(trans_id), PublishOutcome::Ready(trans_id));
    assert_eq!(template(None, cache::PIC_USER), Some(trans_id));
    assert_eq!(template(Some(5), cache::PIC_OFF), Some(late_id), "sharing off: the shared absolute template");
    // A hint is only a candidate: one of another frame, or dead by its page's generation, is no template.
    unsafe { s1::mark_block_dead(blocks[late_id as usize].get()) };
    assert_eq!(template(Some(5), cache::PIC_OFF), Some(5));
    unsafe { (*blocks[6].get()).source_gpa[0] = 0x6000 };
    assert_eq!(template(Some(6), cache::PIC_OFF), None);
    gens[5].store(2, SeqCst);
    assert_eq!(template(Some(5), cache::PIC_OFF), None, "a written page's alias");
}

#[test]
fn prelink_direct_allowed_enforces_synced_armed_limits_and_sti_guards() {
    use s1::{Form, prelink_direct_allowed};
    assert!(prelink_direct_allowed(Form::Local, true, 10, 0, 0, false, false));
    assert!(prelink_direct_allowed(Form::Guarded, true, 10, 0, 0, false, false));
    assert!(prelink_direct_allowed(Form::GuardedPic, true, 10, 0, 0, false, false));
    assert!(!prelink_direct_allowed(Form::Checked, true, 10, 0, 0, false, false));
    assert!(!prelink_direct_allowed(Form::None, true, 10, 0, 0, false, false));
    assert!(!prelink_direct_allowed(Form::Local, false, 10, 0, 0, false, false), "dead/SMC target");
    assert!(!prelink_direct_allowed(Form::Local, true, 0, 0, 0, false, false), "unstamped target");
    assert!(!prelink_direct_allowed(Form::Local, true, 10, 0b10, 0, false, false), "peer behind SYNCED stamp");
    assert!(!prelink_direct_allowed(Form::Guarded, true, 10, 0, 1, false, false), "armed DR7 breakpoint");
    assert!(!prelink_direct_allowed(Form::Guarded, true, 10, 0, 0, true, false), "overlapping stop/fence limit");
    assert!(!prelink_direct_allowed(Form::Local, true, 10, 0, 0, false, true), "STI_FIRST self-loop");
}

#[test]
fn link_facts_for_builds_local_guarded_and_spec_facts() {
    use natemu_abi::execution::LinkPoint;
    use s1::{Form, link_decide, link_facts_for};
    let mut source: cache::Block = unsafe { std::mem::zeroed() };
    source.rip = 0x10_1000;
    source.context = 0x1003;
    source.source_gpa = [0x10_1000, u64::MAX];
    source.code_size = 32;
    source.links[0] = LinkPoint { offset: 12, word: 0, target: 0x10_1200 };

    let mut local_t: cache::Block = unsafe { std::mem::zeroed() };
    local_t.rip = 0x10_1200;
    local_t.context = 0x1003;
    local_t.source_gpa = [0x10_1000, u64::MAX];
    local_t.code_size = 16;
    let f = link_facts_for(&source, &local_t, &local_t, source.rip, 0x10_1200, false, true);
    assert_eq!(link_decide(f), Form::Local);

    // Target on another frame with GUARDED -> Form::Guarded; without GUARDED -> Form::Checked.
    let mut guarded_t = local_t;
    guarded_t.rip = 0x10_2100;
    guarded_t.source_gpa = [0x10_2000, u64::MAX];
    guarded_t.flags = cache::GUARDED;
    source.links[0].target = 0x10_2100;
    let f_g = link_facts_for(&source, &guarded_t, &guarded_t, source.rip, 0x10_2100, false, true);
    assert_eq!(link_decide(f_g), Form::Guarded);

    // x87 guess mismatch forces Form::Checked.
    let mut spec_t = guarded_t;
    spec_t.spec = 1;
    let f_s = link_facts_for(&source, &spec_t, &spec_t, source.rip, 0x10_2100, false, true);
    assert_eq!(link_decide(f_s), Form::Checked);

    // Position-independent translation with GUARDED | PIC matching page offset -> Form::GuardedPic.
    let mut pic_t = local_t;
    pic_t.rip = 0x5555_0000_0100;
    pic_t.source_gpa = [0x10_2000, u64::MAX];
    pic_t.flags = cache::TRANSLATION | cache::GUARDED | cache::PIC;
    source.links[0].target = 0x7777_0000_0100;
    let f_p = link_facts_for(&source, &pic_t, &pic_t, source.rip, 0x7777_0000_0100, false, true);
    assert_eq!(link_decide(f_p), Form::GuardedPic);
}

#[test]
fn ctlb_fill_overflow_state_machine_skips_redundant_scans_until_clear() {
    use cache::CTLB_LIST_ENTRIES;
    use s1::{CTLB_OVERFLOW_DIRTY, CTLB_OVERFLOW_FULL, CtlbFillStep, ctlb_after_clear, ctlb_after_compact, ctlb_empty_fill_step};

    let cap = CTLB_LIST_ENTRIES as u64;
    assert_eq!(ctlb_empty_fill_step(0), CtlbFillStep::Append);
    assert_eq!(ctlb_empty_fill_step(cap - 1), CtlbFillStep::Append);
    assert_eq!(ctlb_empty_fill_step(cap), CtlbFillStep::CompactThenAppend);
    assert_eq!(ctlb_empty_fill_step(CTLB_OVERFLOW_DIRTY), CtlbFillStep::CompactThenAppend);
    assert_eq!(ctlb_empty_fill_step(CTLB_OVERFLOW_FULL), CtlbFillStep::SkipOverflowed);

    // Compacting fewer than cap recovers Append mode; >= cap saturates at FULL (> cap so clears empty all).
    assert_eq!(ctlb_after_compact(CTLB_LIST_ENTRIES - 1), cap - 1);
    let full = ctlb_after_compact(CTLB_LIST_ENTRIES);
    assert_eq!(full, CTLB_OVERFLOW_FULL);
    assert!(full > cap && CTLB_OVERFLOW_DIRTY > cap);
    assert_eq!(ctlb_empty_fill_step(full), CtlbFillStep::SkipOverflowed);

    // Clearing a slot transitions FULL -> DIRTY (never dropping below cap + 1) so the next fill compacts once.
    let dirty = ctlb_after_clear(full);
    assert_eq!(dirty, CTLB_OVERFLOW_DIRTY);
    assert_eq!(ctlb_empty_fill_step(dirty), CtlbFillStep::CompactThenAppend);
    assert_eq!(ctlb_after_clear(42), 42);
}

#[test]
fn peek_spec_ok_enforces_x87_varied_and_matching_spec() {
    assert!(s1::peek_spec_ok(1, true, None));
    assert!(s1::peek_spec_ok(0, true, Some(1)));
    assert!(s1::peek_spec_ok(0, false, Some(0)));
    assert!(s1::peek_spec_ok(1, false, Some(1)));
    assert!(!s1::peek_spec_ok(1, true, Some(1)), "varied guess must be skipped even on matching source spec");
    assert!(!s1::peek_spec_ok(1, false, Some(0)), "mismatched guessed target must be skipped");
}

#[test]
fn pc_hint_set_and_4way_insert_seed_behave_correctly() {
    assert_eq!(cache::pc_hint_set(0x1000), cache::pc_hint_set(0x103c));
    assert_ne!(cache::pc_hint_set(0x1000), cache::pc_hint_set(0x1040));
    let mut ways = [0u32; 4];
    assert!(s1::pc_hint_seed(&mut ways, 10));
    assert!(!s1::pc_hint_seed(&mut ways, 10));
    assert!(s1::pc_hint_seed(&mut ways, 20));
    assert!(s1::pc_hint_seed(&mut ways, 30));
    assert!(s1::pc_hint_seed(&mut ways, 40));
    // Full set refuses seed without evicting hot entries.
    assert!(!s1::pc_hint_seed(&mut ways, 50));
    assert_eq!(ways, [10, 20, 30, 40]);
    // Insert promotes existing or shifts in new MRU entry.
    s1::pc_hint_insert(&mut ways, 30);
    assert_eq!(ways, [30, 10, 20, 40]);
    s1::pc_hint_insert(&mut ways, 99);
    assert_eq!(ways, [99, 30, 10, 20]);
}

#[test]
fn promotion_sample_8way_probing_eviction_and_nomination_reset() {
    use cache::store::{
        PROMO_SAMPLE_COUNT_MASK, PROMO_SAMPLE_COUNT_SHIFT, PROMO_SAMPLE_NOMINATED,
        PROMO_SAMPLE_OWNER_MASK, PROMO_SAMPLE_WAYS, PROMO_SAMPLES, promo_sample_slot,
    };
    use std::collections::HashSet;

    let make_samples = || -> Vec<[AtomicU64; 2]> {
        (0..PROMO_SAMPLES)
            .map(|_| [AtomicU64::new(0), AtomicU64::new(0)])
            .collect()
    };
    let mut colliding = Vec::new();
    let target_bucket = promo_sample_slot(4);
    for id in 4u32.. {
        if promo_sample_slot(id) == target_bucket {
            colliding.push(id);
            if colliding.len() == 11 {
                break;
            }
        }
    }
    assert_eq!(colliding.len(), 11);

    // 1) 8-way linear probing handles 8 simultaneous hash collisions, handles pending nomination without
    //    latching PROMO_SAMPLE_NOMINATED, and drops a 9th owner while all 8 hold live unpatched >=2 hits.
    let samples = make_samples();
    let mut nom = cache::PromotionNomination::default();
    let mut stats = cache::PromotionStats::default();
    let epoch = 7u64;
    let mut retired: HashSet<u32> = HashSet::new();

    for (i, &id) in colliding[..PROMO_SAMPLE_WAYS].iter().enumerate() {
        assert!(!s1::record_sample_nomination_in(
            &samples,
            id,
            epoch,
            0x40_1000 + u64::from(i as u32 * 0x10),
            3,
            false,
            true,
            3,
            &mut nom,
            &mut stats,
            &|| epoch,
            &|o| retired.contains(&o),
        ));
        assert!(!s1::record_sample_nomination_in(
            &samples,
            id,
            epoch,
            0x40_1000 + u64::from(i as u32 * 0x10),
            3,
            false,
            true,
            3,
            &mut nom,
            &mut stats,
            &|| epoch,
            &|o| retired.contains(&o),
        ));
    }
    assert_eq!(stats.distinct_owners, PROMO_SAMPLE_WAYS as u64);
    // 9th colliding owner cannot evict any of the 8 live unpatched count==2 incumbents.
    assert!(!s1::record_sample_nomination_in(
        &samples,
        colliding[8],
        epoch,
        0x40_2000,
        3,
        false,
        true,
        3,
        &mut nom,
        &mut stats,
        &|| epoch,
        &|o| retired.contains(&o),
    ));
    assert_eq!(stats.distinct_owners, PROMO_SAMPLE_WAYS as u64);

    // Trigger nomination for colliding[0], then keep nom.valid == 1 while colliding[1] crosses threshold.
    assert!(s1::record_sample_nomination_in(
        &samples,
        colliding[0],
        epoch,
        0x40_1000,
        3,
        false,
        true,
        3,
        &mut nom,
        &mut stats,
        &|| epoch,
        &|o| retired.contains(&o),
    ));
    assert_eq!((nom.valid, nom.owner_id), (1, colliding[0]));
    // colliding[1] hits threshold=3 while nom.valid==1: must NOT drop silently or latch NOMINATED!
    assert!(!s1::record_sample_nomination_in(
        &samples,
        colliding[1],
        epoch,
        0x40_1010,
        3,
        false,
        true,
        3,
        &mut nom,
        &mut stats,
        &|| epoch,
        &|o| retired.contains(&o),
    ));
    let c1_packed = samples[(target_bucket + 1) & (PROMO_SAMPLES - 1)][1].load(SeqCst);
    assert_eq!(c1_packed & PROMO_SAMPLE_NOMINATED, 0, "must not latch NOMINATED while another nomination is pending");
    assert_eq!((c1_packed & PROMO_SAMPLE_COUNT_MASK) >> PROMO_SAMPLE_COUNT_SHIFT, 3);
    // Once nom.valid is consumed, the next hit on colliding[1] immediately nominates it.
    nom.valid = 0;
    assert!(s1::record_sample_nomination_in(
        &samples,
        colliding[1],
        epoch,
        0x40_1010,
        3,
        false,
        true,
        3,
        &mut nom,
        &mut stats,
        &|| epoch,
        &|o| retired.contains(&o),
    ));
    assert_eq!((nom.valid, nom.owner_id), (1, colliding[1]));

    // 2) Permanent decline (not calling clear_sample_nomination_in) stays latched across future samples.
    nom.valid = 0;
    assert!(!s1::record_sample_nomination_in(
        &samples,
        colliding[0],
        epoch,
        0x40_1000,
        3,
        false,
        true,
        3,
        &mut nom,
        &mut stats,
        &|| epoch,
        &|o| retired.contains(&o),
    ));
    assert_eq!(nom.valid, 0);

    // 3) Transient decline (free_slot = false) clears NOMINATED & resets count to 0 for retry after threshold hits.
    s1::clear_sample_nomination_in(&samples, colliding[0], epoch, false, &|| epoch);
    let c0_packed = samples[target_bucket][1].load(SeqCst);
    assert_eq!(c0_packed, u64::from(colliding[0]));
    for step in 1..=2 {
        assert!(!s1::record_sample_nomination_in(
            &samples,
            colliding[0],
            epoch,
            0x40_1000,
            3,
            false,
            true,
            3,
            &mut nom,
            &mut stats,
            &|| epoch,
            &|o| retired.contains(&o),
        ), "hit {step} after transient reset must not re-nominate yet");
    }
    assert!(s1::record_sample_nomination_in(
        &samples,
        colliding[0],
        epoch,
        0x40_1000,
        3,
        false,
        true,
        3,
        &mut nom,
        &mut stats,
        &|| epoch,
        &|o| retired.contains(&o),
    ), "3rd hit after transient reset re-nominates");
    assert_eq!((nom.valid, nom.owner_id), (1, colliding[0]));
    nom.valid = 0;

    // 4) Install completion (free_slot = true) clears both epoch and packed to 0 so the slot is immediately freed.
    s1::clear_sample_nomination_in(&samples, colliding[0], epoch, true, &|| epoch);
    assert_eq!(samples[target_bucket][0].load(SeqCst), 0);
    assert_eq!(samples[target_bucket][1].load(SeqCst), 0);

    // 5) Eviction priority: empty/stale > retired (dead or already patched) > cold un-nominated count == 1.
    // Fill bucket: way 0 empty (from step 4), ways 1..7 hold colliding[1..8] (live count >= 2).
    // Give colliding[8] one hit -> fills way 0 (count == 1).
    assert!(!s1::record_sample_nomination_in(
        &samples,
        colliding[8],
        epoch,
        0x40_2000,
        3,
        false,
        true,
        3,
        &mut nom,
        &mut stats,
        &|| epoch,
        &|o| retired.contains(&o),
    ));
    assert_eq!((samples[target_bucket][1].load(SeqCst) & PROMO_SAMPLE_OWNER_MASK) as u32, colliding[8]);
    // Mark colliding[5] (at way 5) as retired (dead/patched) while way 0 holds live cold count == 1.
    // Preference 2 (retired way 5) must be chosen BEFORE preference 3 (cold count == 1 at way 0)!
    retired.insert(colliding[5]);
    assert!(!s1::record_sample_nomination_in(
        &samples,
        colliding[9],
        epoch,
        0x40_2010,
        3,
        false,
        true,
        3,
        &mut nom,
        &mut stats,
        &|| epoch,
        &|o| retired.contains(&o),
    ));
    assert_eq!((samples[(target_bucket + 5) & (PROMO_SAMPLES - 1)][1].load(SeqCst) & PROMO_SAMPLE_OWNER_MASK) as u32, colliding[9]);
    assert_eq!((samples[target_bucket][1].load(SeqCst) & PROMO_SAMPLE_OWNER_MASK) as u32, colliding[8]);
    // Now mark colliding[9] count=1 and verify when no retired/empty slots exist, cold count==1 at way 0 is evicted!
    // Bump colliding[9] to count=2 so only way 0 has count==1.
    assert!(!s1::record_sample_nomination_in(
        &samples,
        colliding[9],
        epoch,
        0x40_2010,
        3,
        false,
        true,
        3,
        &mut nom,
        &mut stats,
        &|| epoch,
        &|o| retired.contains(&o),
    ));
    // Hot colliding[10] replaces cold 1-hit colliding[8] at way 0!
    assert!(!s1::record_sample_nomination_in(
        &samples,
        colliding[10],
        epoch,
        0x40_2020,
        3,
        false,
        true,
        3,
        &mut nom,
        &mut stats,
        &|| epoch,
        &|o| retired.contains(&o),
    ));
    assert_eq!((samples[target_bucket][1].load(SeqCst) & PROMO_SAMPLE_OWNER_MASK) as u32, colliding[10]);

    // Stale-epoch slot takes priority 1 over retired/count-1 incumbents, and count==1|NOMINATED is never evicted.
    let samples2 = make_samples();
    for step in 0..PROMO_SAMPLE_WAYS {
        let idx = (target_bucket + step) & (PROMO_SAMPLES - 1);
        samples2[idx][0].store(epoch, SeqCst);
        samples2[idx][1].store(
            u64::from(colliding[step]) | (1u64 << PROMO_SAMPLE_COUNT_SHIFT) | PROMO_SAMPLE_NOMINATED,
            SeqCst,
        );
    }
    // All 8 have count==1 WITH PROMO_SAMPLE_NOMINATED: must NOT evict any.
    assert!(!s1::record_sample_nomination_in(
        &samples2,
        colliding[8],
        epoch,
        0x40_2000,
        3,
        false,
        true,
        1,
        &mut nom,
        &mut stats,
        &|| epoch,
        &|_| false,
    ));
    // Make way 6 stale-epoch: preference 1 claims way 6 and nominates immediately at threshold = 1.
    samples2[(target_bucket + 6) & (PROMO_SAMPLES - 1)][0].store(epoch - 1, SeqCst);
    assert!(s1::record_sample_nomination_in(
        &samples2,
        colliding[8],
        epoch,
        0x40_2000,
        3,
        false,
        true,
        1,
        &mut nom,
        &mut stats,
        &|| epoch,
        &|_| false,
    ));
    assert_eq!((nom.valid, nom.owner_id), (1, colliding[8]));
    assert_eq!(samples2[(target_bucket + 6) & (PROMO_SAMPLES - 1)][0].load(SeqCst), epoch);
    assert_eq!(
        (samples2[(target_bucket + 6) & (PROMO_SAMPLES - 1)][1].load(SeqCst) & PROMO_SAMPLE_OWNER_MASK) as u32,
        colliding[8]
    );
}

#[test]
fn promotion_sample_concurrent_collisions_nominate_at_most_once() {
    use cache::store::{PROMO_SAMPLES, promo_sample_slot};
    let samples: Vec<[AtomicU64; 2]> = (0..PROMO_SAMPLES)
        .map(|_| [AtomicU64::new(0), AtomicU64::new(0)])
        .collect();
    let base = promo_sample_slot(100);
    let mut ids = Vec::new();
    for id in 4u32.. {
        if promo_sample_slot(id) == base {
            ids.push(id);
            if ids.len() == 6 {
                break;
            }
        }
    }
    let epoch = 3u64;
    let total_noms = std::thread::scope(|s| {
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let ids = &ids;
                let samples = &samples;
                s.spawn(move || {
                    let mut nom = cache::PromotionNomination::default();
                    let mut stats = cache::PromotionStats::default();
                    let mut got = Vec::new();
                    for _ in 0..20 {
                        for &id in ids {
                            if s1::record_sample_nomination_in(
                                samples,
                                id,
                                epoch,
                                0x40_1000 + u64::from(id),
                                3,
                                false,
                                true,
                                16,
                                &mut nom,
                                &mut stats,
                                &|| epoch,
                                &|_| false,
                            ) {
                                got.push(nom.owner_id);
                                nom.valid = 0;
                            }
                        }
                    }
                    got
                })
            })
            .collect();
        let mut all = Vec::new();
        for h in handles {
            all.extend(h.join().unwrap());
        }
        all
    });
    assert_eq!(total_noms.len(), ids.len(), "each colliding owner must nominate exactly once");
    let unique: std::collections::HashSet<u32> = total_noms.into_iter().collect();
    assert_eq!(unique.len(), ids.len());
}

#[test]
fn promotion_sample_reach_gating_does_not_burn_nomination() {
    use cache::store::{
        PROMO_SAMPLE_COUNT_MASK, PROMO_SAMPLE_COUNT_SHIFT, PROMO_SAMPLE_MAX_COUNT,
        PROMO_SAMPLE_NOMINATED, PROMO_SAMPLES, promo_sample_slot,
    };
    let samples: Vec<[AtomicU64; 2]> = (0..PROMO_SAMPLES)
        .map(|_| [AtomicU64::new(0), AtomicU64::new(0)])
        .collect();
    let mut nom = cache::PromotionNomination::default();
    let mut stats = cache::PromotionStats::default();
    let epoch = 5u64;
    let owner_id = 42u32;
    let slot = promo_sample_slot(owner_id);

    // Out-of-reach samples increment count past threshold=4 without latching PROMO_SAMPLE_NOMINATED.
    for hit in 1..=6 {
        assert!(!s1::record_sample_nomination_in(
            &samples,
            owner_id,
            epoch,
            0x40_5000,
            3,
            false,
            false,
            4,
            &mut nom,
            &mut stats,
            &|| epoch,
            &|_| false,
        ), "out-of-reach hit {hit} must not nominate");
    }
    assert_eq!(nom.valid, 0);
    assert_eq!(stats.nominated, 0);
    let packed = samples[slot][1].load(SeqCst);
    assert_eq!(packed & PROMO_SAMPLE_NOMINATED, 0);
    assert_eq!((packed & PROMO_SAMPLE_COUNT_MASK) >> PROMO_SAMPLE_COUNT_SHIFT, 6);

    // Next sample from an in-reach vCPU immediately claims PROMO_SAMPLE_NOMINATED.
    assert!(s1::record_sample_nomination_in(
        &samples,
        owner_id,
        epoch,
        0x40_5000,
        3,
        false,
        true,
        4,
        &mut nom,
        &mut stats,
        &|| epoch,
        &|_| false,
    ));
    assert_eq!((nom.valid, nom.owner_id, stats.nominated), (1, owner_id, 1));
    assert_ne!(samples[slot][1].load(SeqCst) & PROMO_SAMPLE_NOMINATED, 0);

    // Threshold=1 with can_nominate=false also withholds nomination until an in-reach hit arrives.
    nom.valid = 0;
    let owner2 = 43u32;
    let slot2 = promo_sample_slot(owner2);
    assert!(!s1::record_sample_nomination_in(
        &samples,
        owner2,
        epoch,
        0x40_6000,
        3,
        true,
        false,
        1,
        &mut nom,
        &mut stats,
        &|| epoch,
        &|_| false,
    ));
    assert_eq!(nom.valid, 0);
    assert_eq!(samples[slot2][1].load(SeqCst) & PROMO_SAMPLE_NOMINATED, 0);
    assert!(s1::record_sample_nomination_in(
        &samples,
        owner2,
        epoch,
        0x40_6000,
        3,
        true,
        true,
        1,
        &mut nom,
        &mut stats,
        &|| epoch,
        &|_| false,
    ));
    assert_eq!((nom.valid, nom.owner_id, nom.is_pic), (1, owner2, 1));

    // Saturation at PROMO_SAMPLE_MAX_COUNT with can_nominate=false does not wrap or latch.
    nom.valid = 0;
    let owner3 = 44u32;
    let slot3 = promo_sample_slot(owner3);
    samples[slot3][0].store(epoch, SeqCst);
    samples[slot3][1].store(
        u64::from(owner3) | (PROMO_SAMPLE_MAX_COUNT << PROMO_SAMPLE_COUNT_SHIFT),
        SeqCst,
    );
    assert!(!s1::record_sample_nomination_in(
        &samples,
        owner3,
        epoch,
        0x40_7000,
        3,
        false,
        false,
        4,
        &mut nom,
        &mut stats,
        &|| epoch,
        &|_| false,
    ));
    assert_eq!(
        samples[slot3][1].load(SeqCst),
        u64::from(owner3) | (PROMO_SAMPLE_MAX_COUNT << PROMO_SAMPLE_COUNT_SHIFT)
    );
    assert!(s1::record_sample_nomination_in(
        &samples,
        owner3,
        epoch,
        0x40_7000,
        3,
        false,
        true,
        4,
        &mut nom,
        &mut stats,
        &|| epoch,
        &|_| false,
    ));
    assert_eq!((nom.valid, nom.owner_id), (1, owner3));
}

#[test]
fn promotion_sample_transient_decline_remains_evictable() {
    use cache::store::{
        PROMO_SAMPLE_COUNT_MASK, PROMO_SAMPLE_COUNT_SHIFT, PROMO_SAMPLE_NOMINATED,
        PROMO_SAMPLE_OWNER_MASK, PROMO_SAMPLE_WAYS, PROMO_SAMPLES, promo_sample_slot,
    };
    let samples: Vec<[AtomicU64; 2]> = (0..PROMO_SAMPLES)
        .map(|_| [AtomicU64::new(0), AtomicU64::new(0)])
        .collect();
    let target_bucket = promo_sample_slot(4);
    let mut colliding = Vec::new();
    for id in 4u32.. {
        if promo_sample_slot(id) == target_bucket {
            colliding.push(id);
            if colliding.len() == PROMO_SAMPLE_WAYS + 1 {
                break;
            }
        }
    }
    let epoch = 9u64;
    let mut nom = cache::PromotionNomination::default();
    let mut stats = cache::PromotionStats::default();

    // Fill all 8 ways, hit threshold on each, and transiently decline each (count == 0, !NOMINATED).
    for &id in &colliding[..PROMO_SAMPLE_WAYS] {
        assert!(s1::record_sample_nomination_in(
            &samples,
            id,
            epoch,
            0x40_1000,
            3,
            false,
            true,
            1,
            &mut nom,
            &mut stats,
            &|| epoch,
            &|_| false,
        ));
        nom.valid = 0;
        s1::clear_sample_nomination_in(&samples, id, epoch, false, &|| epoch);
    }
    for step in 0..PROMO_SAMPLE_WAYS {
        let idx = (target_bucket + step) & (PROMO_SAMPLES - 1);
        let packed = samples[idx][1].load(SeqCst);
        assert_eq!(packed & PROMO_SAMPLE_NOMINATED, 0);
        assert_eq!((packed & PROMO_SAMPLE_COUNT_MASK) >> PROMO_SAMPLE_COUNT_SHIFT, 0);
    }

    // A 9th live colliding owner must evict one of the count == 0 slots instead of getting locked out.
    let ninth = colliding[PROMO_SAMPLE_WAYS];
    assert!(s1::record_sample_nomination_in(
        &samples,
        ninth,
        epoch,
        0x40_2000,
        3,
        false,
        true,
        1,
        &mut nom,
        &mut stats,
        &|| epoch,
        &|_| false,
    ));
    assert_eq!((nom.valid, nom.owner_id), (1, ninth));
    assert_eq!(stats.distinct_owners, (PROMO_SAMPLE_WAYS + 1) as u64);
    let present = (0..PROMO_SAMPLE_WAYS).any(|step| {
        let idx = (target_bucket + step) & (PROMO_SAMPLES - 1);
        (samples[idx][1].load(SeqCst) & PROMO_SAMPLE_OWNER_MASK) as u32 == ninth
    });
    assert!(present, "9th colliding owner must evict a transient count==0 entry");
}

#[test]
fn promotion_sample_free_slot_clears_lock_on_epoch_change() {
    use cache::store::{PROMO_SAMPLE_COUNT_SHIFT, PROMO_SAMPLE_NOMINATED, PROMO_SAMPLES, promo_sample_slot};
    use std::sync::atomic::AtomicUsize;

    let samples: Vec<[AtomicU64; 2]> = (0..PROMO_SAMPLES)
        .map(|_| [AtomicU64::new(0), AtomicU64::new(0)])
        .collect();
    let owner_id = 77u32;
    let slot = promo_sample_slot(owner_id);
    let epoch = 11u64;
    samples[slot][0].store(epoch, SeqCst);
    samples[slot][1].store(
        u64::from(owner_id) | (4u64 << PROMO_SAMPLE_COUNT_SHIFT) | PROMO_SAMPLE_NOMINATED,
        SeqCst,
    );

    // Calls 1 (entry check) and 2 (slot loop check) see `epoch`; any later read sees `epoch + 1`.
    let calls = AtomicUsize::new(0);
    let get_epoch = || {
        if calls.fetch_add(1, SeqCst) < 2 {
            epoch
        } else {
            epoch + 1
        }
    };
    s1::clear_sample_nomination_in(&samples, owner_id, epoch, true, &get_epoch);

    assert_eq!(samples[slot][0].load(SeqCst), 0, "epoch word must be cleared after winning lock");
    assert_eq!(
        samples[slot][1].load(SeqCst),
        0,
        "PROMO_SAMPLE_LOCKED must never leak across an epoch change"
    );
    assert_ne!(s1::PROMO_SAMPLE_LOCKED, 0);
}

#[test]
fn promotion_lagging_peer_nudge_defer_sync_and_stuck_expiry_token_cas() {
    use cache::store::{PROMO_CLAIMS, PROMO_SAMPLES};
    use std::sync::atomic::AtomicU32;

    let owner_id = 10u32;
    let cand_id = 11u32;
    let mut owner: cache::Block = unsafe { std::mem::zeroed() };
    owner.code = 0x2000;
    owner.code_size = 64;
    owner.rip = 0x40_1000;
    owner.context = 3;
    owner.source_gpa = [0x5000, u64::MAX];
    owner.guest_bytes = 8;
    owner.page_generations = [1, 0];
    owner.flags = cache::TIER0 | cache::SLOTTED;
    owner.state = cache::BLOCK_READY;

    let mut cand: cache::Block = unsafe { std::mem::zeroed() };
    cand.code = 0x2200;
    cand.code_size = 64;
    cand.rip = 0x40_1000;
    cand.context = 3;
    cand.source_gpa = [0x5000, u64::MAX];
    cand.guest_bytes = 8;
    cand.page_generations = [1, 0];
    cand.flags = cache::DETACHED;
    cand.state = cache::BLOCK_READY;
    cand.stamp = 500;

    let owner_slot_at = u64::from(owner.code) + u64::from(natemu_abi::execution::ENTRY_OFFSET);
    let cand_entry = u64::from(cand.code) + u64::from(natemu_abi::execution::ENTRY_OFFSET);
    let branch_word = s1::branch_in_reach(owner_slot_at, cand_entry).unwrap();

    let claims: Vec<AtomicU64> = (0..PROMO_CLAIMS).map(|_| AtomicU64::new(0)).collect();
    let samples: Vec<[AtomicU64; 2]> = (0..PROMO_SAMPLES).map(|_| [AtomicU64::new(0), AtomicU64::new(0)]).collect();
    let claim_seq = AtomicU64::new(0);
    let direct_links = AtomicU64::new(0);
    let bytes_used = AtomicU64::new(0);
    let epoch = 7u64;

    // Path 1: Peer lags behind cand.stamp -> nudge -> Deferred -> peer syncs -> drain commits Installed + releases token.
    let token = s1::claim_promotion_in(&claims, &claim_seq, owner_id).unwrap();
    assert!(s1::try_reserve_promotion_budget_in(&bytes_used, 4096, 64));
    let slot_word = AtomicU32::new(natemu_abi::execution::NOP);
    let mut deferred = cache::PromotionDeferred::default();
    let mut stats = cache::PromotionStats::default();
    let cleared = std::cell::RefCell::new(Vec::new());
    let mut clear_fn = |oid: u32, ep: u64, free: bool| cleared.borrow_mut().push((oid, ep, free));
    let mut nudged = Vec::new();

    let res = s1::install_or_defer_promotion_in(
        &mut deferred,
        &mut stats,
        &claims,
        epoch,
        1000,
        owner_id,
        cand_id,
        epoch,
        token,
        branch_word,
        64,
        &mut clear_fn,
        |s| {
            s1::try_commit_promotion_in(
                owner_id,
                &owner,
                &cand,
                true,
                true,
                true,
                true,
                0,
                epoch,
                epoch,
                token,
                branch_word,
                64,
                slot_word.load(SeqCst),
                &claims,
                &direct_links,
                || 0,
                || false,
                s,
                |_| 0b10,
                |w| {
                    nudged.push(w);
                    false
                },
                |_, _, _| panic!("must defer while peer lags"),
                |oid, ep, free| cleared.borrow_mut().push((oid, ep, free)),
            )
        },
    );
    assert_eq!(res, s1::PromoCommit::Deferred);
    assert_eq!(nudged, [0b10]);
    assert_eq!((deferred.active, stats.deferred_queued, stats.installed), (1, 1, 0));
    assert_eq!(slot_word.load(SeqCst), natemu_abi::execution::NOP);
    assert!(s1::promotion_claim_matches_in(&claims, owner_id, token, epoch, epoch));

    // One retry while peer still behind increments `tries` without installing.
    s1::drain_deferred_promotions_in(
        &mut deferred,
        &mut stats,
        &claims,
        epoch,
        1200,
        &mut clear_fn,
        |d, s| {
            s1::try_commit_promotion_in(
                d.owner_id,
                &owner,
                &cand,
                true,
                true,
                true,
                true,
                0,
                epoch,
                d.store_epoch,
                d.token,
                d.branch_word,
                d.detached_bytes,
                slot_word.load(SeqCst),
                &claims,
                &direct_links,
                || 0,
                || false,
                s,
                |_| 0b10,
                |w| {
                    nudged.push(w);
                    false
                },
                |_, _, _| unreachable!(),
                |oid, ep, free| cleared.borrow_mut().push((oid, ep, free)),
            )
        },
    );
    assert_eq!((deferred.active, deferred.tries), (1, 1));
    assert_eq!(nudged, [0b10, 0b10]);

    // Peer catches up (`behind == 0`): next drain patches NOP -> branch_word, clears claim by token CAS.
    s1::drain_deferred_promotions_in(
        &mut deferred,
        &mut stats,
        &claims,
        epoch,
        1300,
        &mut clear_fn,
        |d, s| {
            s1::try_commit_promotion_in(
                d.owner_id,
                &owner,
                &cand,
                true,
                true,
                true,
                true,
                0,
                epoch,
                d.store_epoch,
                d.token,
                d.branch_word,
                d.detached_bytes,
                slot_word.load(SeqCst),
                &claims,
                &direct_links,
                || 0,
                || false,
                s,
                |_| 0,
                |_| false,
                |_, old, new| slot_word.compare_exchange(old, new, SeqCst, SeqCst).is_ok(),
                |oid, ep, free| cleared.borrow_mut().push((oid, ep, free)),
            )
        },
    );
    assert_eq!((deferred.active, stats.installed, stats.deferred_expired), (0, 1, 0));
    assert_eq!(slot_word.load(SeqCst), branch_word);
    assert!(!s1::promotion_claim_matches_in(&claims, owner_id, token, epoch, epoch));
    assert_eq!(*cleared.borrow(), [(owner_id, epoch, true)]);

    // Path 2: Peer stuck past LINK_QUEUE_TRIES -> deferred_expired, abandoned_bytes accounted, token released.
    let token2 = s1::claim_promotion_in(&claims, &claim_seq, owner_id).unwrap();
    assert!(s1::try_reserve_promotion_budget_in(&bytes_used, 4096, 64));
    let slot_word2 = AtomicU32::new(natemu_abi::execution::NOP);
    let mut deferred2 = cache::PromotionDeferred {
        active: 1,
        store_epoch: epoch,
        token: token2,
        tries: cache::LINK_QUEUE_TRIES - 1,
        queued_at: 2000,
        detached_bytes: 64,
        owner_id,
        detached_id: cand_id,
        branch_word,
        _pad: 0,
    };
    let mut stats2 = cache::PromotionStats::default();
    let cleared2 = std::cell::RefCell::new(Vec::new());
    let mut clear2 = |oid: u32, ep: u64, free: bool| cleared2.borrow_mut().push((oid, ep, free));
    s1::drain_deferred_promotions_in(
        &mut deferred2,
        &mut stats2,
        &claims,
        epoch,
        2100,
        &mut clear2,
        |d, s| {
            s1::try_commit_promotion_in(
                d.owner_id,
                &owner,
                &cand,
                true,
                true,
                true,
                true,
                0,
                epoch,
                d.store_epoch,
                d.token,
                d.branch_word,
                d.detached_bytes,
                slot_word2.load(SeqCst),
                &claims,
                &direct_links,
                || 0,
                || false,
                s,
                |_| 0b10,
                |_| false,
                |_, _, _| unreachable!(),
                |oid, ep, free| cleared2.borrow_mut().push((oid, ep, free)),
            )
        },
    );
    assert_eq!((deferred2.active, stats2.deferred_expired, stats2.abandoned_bytes), (0, 1, 64));
    assert_eq!(slot_word2.load(SeqCst), natemu_abi::execution::NOP);
    assert!(!s1::promotion_claim_matches_in(&claims, owner_id, token2, epoch, epoch));
    assert_eq!(*cleared2.borrow(), [(owner_id, epoch, false)]);

    // Path 3: Peer stuck past SYNCED_STUCK_TICKS (`queued_at` elapsed) -> deferred_expired + token released.
    let token3 = s1::claim_promotion_in(&claims, &claim_seq, owner_id).unwrap();
    let mut deferred3 = cache::PromotionDeferred {
        active: 1,
        store_epoch: epoch,
        token: token3,
        tries: 0,
        queued_at: 10_000,
        detached_bytes: 128,
        owner_id,
        detached_id: cand_id,
        branch_word,
        _pad: 0,
    };
    let mut stats3 = cache::PromotionStats::default();
    let mut cleared3 = Vec::new();
    let mut clear3 = |oid: u32, ep: u64, free: bool| cleared3.push((oid, ep, free));
    s1::drain_deferred_promotions_in(
        &mut deferred3,
        &mut stats3,
        &claims,
        epoch,
        10_000 + cache::SYNCED_STUCK_TICKS,
        &mut clear3,
        |_, _| panic!("must expire before calling try_commit"),
    );
    assert_eq!((deferred3.active, stats3.deferred_expired, stats3.abandoned_bytes), (0, 1, 128));
    assert!(!s1::promotion_claim_matches_in(&claims, owner_id, token3, epoch, epoch));
    assert_eq!(cleared3, [(owner_id, epoch, false)]);
    assert_eq!(bytes_used.load(SeqCst), 128);
    s1::reclaim_promo_store_in(&bytes_used, &claims, &samples, &[], &[]);
    assert_eq!(bytes_used.load(SeqCst), 0);
}

#[test]
fn promotion_stale_epoch_matching_low12_bits_and_reused_owner_id() {
    use cache::store::{PROMO_CLAIMS, PROMO_SAMPLE_COUNT_SHIFT, PROMO_SAMPLES, promo_sample_slot};
    use std::sync::atomic::AtomicU32;

    let epoch1 = (1u64 << 12) | 0xabc;
    let epoch2 = (2u64 << 12) | 0xabc;
    assert_eq!(epoch1 & 0xfff, epoch2 & 0xfff, "low 12 bits intentionally collide");

    let owner_id = 42u32;
    let slot = promo_sample_slot(owner_id);
    let claims: Vec<AtomicU64> = (0..PROMO_CLAIMS).map(|_| AtomicU64::new(0)).collect();
    let samples: Vec<[AtomicU64; 2]> = (0..PROMO_SAMPLES).map(|_| [AtomicU64::new(0), AtomicU64::new(0)]).collect();
    let claim_seq = AtomicU64::new(0);
    let bytes = AtomicU64::new(0);
    let direct_links = AtomicU64::new(0);

    let token1 = s1::claim_promotion_in(&claims, &claim_seq, owner_id).unwrap();
    let mut nom1 = cache::PromotionNomination::default();
    let mut stats1 = cache::PromotionStats::default();
    assert!(!s1::record_sample_nomination_in(
        &samples,
        owner_id,
        epoch1,
        0x40_1000,
        3,
        false,
        true,
        4,
        &mut nom1,
        &mut stats1,
        &|| epoch1,
        &|_| false,
    ));
    assert_eq!((stats1.distinct_owners, stats1.nominated, nom1.valid), (1, 0, 0));
    assert_eq!(samples[slot][0].load(SeqCst), epoch1);
    assert_eq!(samples[slot][1].load(SeqCst), u64::from(owner_id) | (1u64 << PROMO_SAMPLE_COUNT_SHIFT));

    // Flush occurs: store_epoch advances from epoch1 -> epoch2 with matching low 12 bits, same owner_id reused!
    s1::reclaim_promo_store_in(&bytes, &claims, &samples, &[], &[]);
    let token2 = s1::claim_promotion_in(&claims, &claim_seq, owner_id).unwrap();

    // Old release_promotion_in from epoch1 must NOT touch epoch2's claim!
    s1::release_promotion_in(&claims, token1, epoch2, epoch1);
    assert!(s1::promotion_claim_matches_in(&claims, owner_id, token2, epoch2, epoch2));
    assert!(!s1::promotion_claim_matches_in(&claims, owner_id, token1, epoch2, epoch1));

    // Stale sample nomination carrying epoch1 under current epoch2 is rejected (nominated == 0, samples untouched).
    let mut nom_stale = cache::PromotionNomination::default();
    let mut stats_stale = cache::PromotionStats::default();
    assert!(!s1::record_sample_nomination_in(
        &samples,
        owner_id,
        epoch1,
        0x40_1000,
        3,
        false,
        true,
        1,
        &mut nom_stale,
        &mut stats_stale,
        &|| epoch2,
        &|_| false,
    ));
    assert_eq!((stats_stale.distinct_owners, stats_stale.nominated, nom_stale.valid), (0, 0, 0));
    assert_eq!((samples[slot][0].load(SeqCst), samples[slot][1].load(SeqCst)), (0, 0));

    // Stale commit / drain carrying placed_epoch = epoch1 under current_epoch = epoch2 returns Flushed and never patches!
    let mut owner: cache::Block = unsafe { std::mem::zeroed() };
    (owner.code, owner.code_size, owner.rip, owner.context, owner.source_gpa, owner.guest_bytes, owner.page_generations, owner.flags, owner.state) =
        (0x2000, 64, 0x40_1000, 3, [0x5000, u64::MAX], 8, [1, 0], cache::TIER0 | cache::SLOTTED, cache::BLOCK_READY);
    let mut cand: cache::Block = unsafe { std::mem::zeroed() };
    (cand.code, cand.code_size, cand.rip, cand.context, cand.source_gpa, cand.guest_bytes, cand.page_generations, cand.flags, cand.state, cand.stamp) =
        (0x2100, 64, 0x40_1000, 3, [0x5000, u64::MAX], 8, [1, 0], cache::DETACHED, cache::BLOCK_READY, 100);
    let slot_word = AtomicU32::new(natemu_abi::execution::NOP);
    let branch_word = s1::branch_in_reach(0x2000 + 4, 0x2100 + 4).unwrap();
    let res = s1::try_commit_promotion_in(
        owner_id,
        &owner,
        &cand,
        true,
        true,
        true,
        true,
        0,
        epoch2,
        epoch1,
        token1,
        branch_word,
        64,
        slot_word.load(SeqCst),
        &claims,
        &direct_links,
        || 0,
        || false,
        &mut stats_stale,
        |_| 0,
        |_| false,
        |_, _, _| panic!("stale low-12-bit epoch must never patch slot"),
        |_, _, _| panic!("stale epoch must not clear epoch2 nomination"),
    );
    assert_eq!(res, s1::PromoCommit::Flushed);
    assert_eq!(slot_word.load(SeqCst), natemu_abi::execution::NOP);
    assert!(s1::promotion_claim_matches_in(&claims, owner_id, token2, epoch2, epoch2));

    let mut deferred = cache::PromotionDeferred {
        active: 1,
        store_epoch: epoch1,
        token: token1,
        tries: 0,
        queued_at: 100,
        detached_bytes: 64,
        owner_id,
        detached_id: 43,
        branch_word,
        _pad: 0,
    };
    let mut clear_called = false;
    s1::drain_deferred_promotions_in(
        &mut deferred,
        &mut stats_stale,
        &claims,
        epoch2,
        200,
        &mut |_, _, _| clear_called = true,
        |_, _| panic!("stale deferred work across epoch2 must not run"),
    );
    assert_eq!((deferred.active, clear_called), (0, false));
    assert!(s1::promotion_claim_matches_in(&claims, owner_id, token2, epoch2, epoch2));
}

#[test]
fn promotion_concurrent_claim_race_and_token_cas_release() {
    use cache::store::PROMO_CLAIMS;
    use std::sync::{Arc, Barrier};

    let claims: Arc<Vec<AtomicU64>> =
        Arc::new((0..PROMO_CLAIMS).map(|_| AtomicU64::new(0)).collect());
    let seq = Arc::new(AtomicU64::new(0));
    let owner_id = 123u32;
    let threads = 4;

    for _round in 0..8 {
        let barrier = Arc::new(Barrier::new(threads));
        let mut handles = Vec::new();
        for _ in 0..threads {
            let c = claims.clone();
            let s = seq.clone();
            let b = barrier.clone();
            handles.push(std::thread::spawn(move || {
                b.wait();
                let tok = s1::claim_promotion_in(&c, &s, owner_id);
                if let Some(t) = tok {
                    // Bogus token release must NEVER clear winner's claim!
                    s1::release_promotion_in(&c, t ^ (1 << 40), 5, 5);
                    assert!(s1::promotion_claim_matches_in(&c, owner_id, t, 5, 5));
                }
                tok
            }));
        }
        let tokens: Vec<u64> = handles.into_iter().filter_map(|h| h.join().unwrap()).collect();
        assert_eq!(tokens.len(), 1, "exactly one contender must win claim per round");
        let winner = tokens[0];
        assert!(s1::promotion_claim_matches_in(&claims, owner_id, winner, 5, 5));
        s1::release_promotion_in(&claims, winner, 5, 5);
        assert!(!s1::promotion_claim_matches_in(&claims, owner_id, winner, 5, 5));
    }
}

#[test]
fn promotion_commit_dekker_order_and_branch_out_of_reach_clears_nomination() {
    use cache::store::PROMO_CLAIMS;

    let owner_id = 33u32;
    let epoch = 9u64;
    let claims: Vec<AtomicU64> = (0..PROMO_CLAIMS).map(|_| AtomicU64::new(0)).collect();
    let seq = AtomicU64::new(0);
    let mut owner: cache::Block = unsafe { std::mem::zeroed() };
    (owner.code, owner.code_size, owner.rip, owner.context, owner.source_gpa, owner.guest_bytes, owner.page_generations, owner.flags, owner.state) =
        (0x2000, 64, 0x40_1000, 3, [0x5000, u64::MAX], 8, [1, 0], cache::TIER0 | cache::SLOTTED, cache::BLOCK_READY);
    let mut cand: cache::Block = unsafe { std::mem::zeroed() };
    (cand.code, cand.code_size, cand.rip, cand.context, cand.source_gpa, cand.guest_bytes, cand.page_generations, cand.flags, cand.state, cand.stamp) =
        (0x2100, 64, 0x40_1000, 3, [0x5000, u64::MAX], 8, [1, 0], cache::DETACHED, cache::BLOCK_READY, 1);
    let branch_word = s1::branch_in_reach(0x2000 + 4, 0x2100 + 4).unwrap();

    // 1) armed_now and limit_held_now must observe direct_links already incremented (Dekker ordering).
    let direct_links = AtomicU64::new(0);
    let tok1 = s1::claim_promotion_in(&claims, &seq, owner_id).unwrap();
    let mut stats1 = cache::PromotionStats::default();
    let mut cleared1 = Vec::new();
    let res1 = s1::try_commit_promotion_in(
        owner_id,
        &owner,
        &cand,
        true,
        true,
        true,
        true,
        0,
        epoch,
        epoch,
        tok1,
        branch_word,
        64,
        natemu_abi::execution::NOP,
        &claims,
        &direct_links,
        || {
            assert_eq!(direct_links.load(SeqCst), 1, "armed_now must observe incremented direct_links");
            0
        },
        || {
            assert_eq!(direct_links.load(SeqCst), 1, "limit_held_now must observe incremented direct_links");
            true
        },
        &mut stats1,
        |_| 0,
        |_| false,
        |_, _, _| panic!("limit_held must prevent patching"),
        |oid, ep, free| cleared1.push((oid, ep, free)),
    );
    assert_eq!(res1, s1::PromoCommit::Abandon);
    assert_eq!(direct_links.load(SeqCst), 1);
    assert_eq!((stats1.revalidation_failed, stats1.abandoned_bytes), (1, 64));
    assert_eq!(cleared1, [(owner_id, epoch, false)]);
    assert!(!s1::promotion_claim_matches_in(&claims, owner_id, tok1, epoch, epoch));

    // 2) branch_in_reach failure clears nomination so another reachable vCPU is not starved.
    let direct_links2 = AtomicU64::new(0);
    let tok2 = s1::claim_promotion_in(&claims, &seq, owner_id).unwrap();
    let mut stats2 = cache::PromotionStats::default();
    let mut cleared2 = Vec::new();
    let res2 = s1::try_commit_promotion_in(
        owner_id,
        &owner,
        &cand,
        true,
        true,
        true,
        true,
        0,
        epoch,
        epoch,
        tok2,
        branch_word ^ 1, // mismatches branch_in_reach
        96,
        natemu_abi::execution::NOP,
        &claims,
        &direct_links2,
        || panic!("armed_now should not run on branch_out_of_reach"),
        || panic!("limit_held_now should not run on branch_out_of_reach"),
        &mut stats2,
        |_| 0,
        |_| false,
        |_, _, _| unreachable!(),
        |oid, ep, free| cleared2.push((oid, ep, free)),
    );
    assert_eq!(res2, s1::PromoCommit::Abandon);
    assert_eq!(direct_links2.load(SeqCst), 0);
    assert_eq!((stats2.branch_out_of_reach, stats2.abandoned_bytes), (1, 96));
    assert_eq!(cleared2, [(owner_id, epoch, false)]);
    assert!(!s1::promotion_claim_matches_in(&claims, owner_id, tok2, epoch, epoch));
}

#[test]
fn promotion_sample_locked_way_never_inserts_duplicate_slot() {
    use cache::store::{
        PROMO_SAMPLE_OWNER_MASK, PROMO_SAMPLE_WAYS, PROMO_SAMPLES, promo_sample_slot,
    };

    let samples: Vec<[AtomicU64; 2]> = (0..PROMO_SAMPLES)
        .map(|_| [AtomicU64::new(0), AtomicU64::new(0)])
        .collect();
    let owner_id = 55u32;
    let base = promo_sample_slot(owner_id);
    let mask = PROMO_SAMPLES - 1;
    let epoch = 7u64;
    let mut nom = cache::PromotionNomination::default();
    let mut stats = cache::PromotionStats::default();

    // Case A: way 0 holds PROMO_SAMPLE_LOCKED while ways 1..7 are empty -> must drop without inserting at way 1!
    samples[base][1].store(s1::PROMO_SAMPLE_LOCKED, SeqCst);
    assert!(!s1::record_sample_nomination_in(
        &samples,
        owner_id,
        epoch,
        0x40_1000,
        3,
        false,
        true,
        1,
        &mut nom,
        &mut stats,
        &|| epoch,
        &|_| false,
    ));
    assert_eq!((stats.distinct_owners, stats.nominated, nom.valid), (0, 0, 0));
    for step in 1..PROMO_SAMPLE_WAYS {
        let idx = (base + step) & mask;
        assert_eq!((samples[idx][0].load(SeqCst), samples[idx][1].load(SeqCst)), (0, 0));
    }

    // Case B: way 0 is empty and way 1 holds PROMO_SAMPLE_LOCKED -> Pass 1 sees lock and suppresses insert at way 0!
    samples[base][1].store(0, SeqCst);
    samples[(base + 1) & mask][1].store(s1::PROMO_SAMPLE_LOCKED, SeqCst);
    assert!(!s1::record_sample_nomination_in(
        &samples,
        owner_id,
        epoch,
        0x40_1000,
        3,
        false,
        true,
        1,
        &mut nom,
        &mut stats,
        &|| epoch,
        &|_| false,
    ));
    assert_eq!((stats.distinct_owners, stats.nominated, nom.valid), (0, 0, 0));
    assert_eq!((samples[base][0].load(SeqCst), samples[base][1].load(SeqCst)), (0, 0));

    // Concurrent race on fresh owner_id across threads: owner_id must occupy at most 1 way per epoch.
    for round in 1u64..=32 {
        for s in &samples {
            s[0].store(0, SeqCst);
            s[1].store(0, SeqCst);
        }
        let b = std::sync::Barrier::new(4);
        std::thread::scope(|sc| {
            let b_ref = &b;
            let samples_ref = &samples;
            for _ in 0..4 {
                sc.spawn(move || {
                    let mut n = cache::PromotionNomination::default();
                    let mut st = cache::PromotionStats::default();
                    b_ref.wait();
                    let _ = s1::record_sample_nomination_in(
                        samples_ref,
                        owner_id,
                        round,
                        0x40_1000,
                        3,
                        false,
                        true,
                        16,
                        &mut n,
                        &mut st,
                        &|| round,
                        &|_| false,
                    );
                });
            }
        });
        let matches: usize = (0..PROMO_SAMPLE_WAYS)
            .filter(|&step| {
                let idx = (base + step) & mask;
                samples[idx][0].load(SeqCst) == round
                    && (samples[idx][1].load(SeqCst) & PROMO_SAMPLE_OWNER_MASK) as u32 == owner_id
            })
            .count();
        assert_eq!(matches, 1, "round {round}: concurrent fresh owner must occupy exactly one way");
    }
}
