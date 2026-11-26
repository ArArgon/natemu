extern crate std;
use super::*;
use std::{
    sync::atomic::{AtomicBool, AtomicUsize},
    thread,
    vec::Vec,
};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}
fn words32(n: usize) -> Vec<AtomicU32> {
    (0..n).map(|_| AtomicU32::new(0)).collect()
}
fn words64(n: usize) -> Vec<AtomicU64> {
    (0..n).map(|_| AtomicU64::new(0)).collect()
}

#[test]
fn only_b_nop_and_svc_words_are_patchable() {
    let b = 0x1400_0010; // b .+0x40
    let back = 0x17ff_fff0; // b backwards
    let svc = 0xd400_0021; // svc #1
    let movz = 0xd280_0000; // mov x0, #0: the first word of a RIP move
    let brk = 0xd420_0000 | 0x7b << 5;
    let bl = 0x9400_0010;
    let bcond = 0x5400_0040;
    for (old, new) in [
        (b, back),
        (b, NOP),
        (NOP, b),
        (svc, b),
        (b, svc),
        (svc, svc),
    ] {
        assert!(patchable(old, new), "{old:#x} -> {new:#x}");
    }
    // Today's plain link of a block placed whole (movz -> b), arming (b or movz -> brk) and anything else: refused.
    for (old, new) in [
        (movz, b),
        (b, movz),
        (movz, brk),
        (b, brk),
        (brk, b),
        (bl, b),
        (bcond, b),
        (b, 0),
    ] {
        assert!(!patchable(old, new), "{old:#x} -> {new:#x}");
    }
}

#[test]
fn chunks_never_overlap_and_the_area_ends() {
    const CHUNK: u64 = 64;
    const LIMIT: u64 = 64 * 1000 + 13; // (a ragged end: the last partial chunk is never given out)
    let fill = AtomicU64::new(0);
    let taken: Vec<Vec<u64>> = thread::scope(|s| {
        let hs: Vec<_> = (0..4)
            .map(|_| {
                s.spawn(|| {
                    let mut mine = Vec::new();
                    while let Some(at) = take(&fill, CHUNK, LIMIT) {
                        mine.push(at);
                    }
                    // Exhausted stays exhausted, and the word does not run away.
                    for _ in 0..1000 {
                        assert_eq!(take(&fill, CHUNK, LIMIT), None);
                    }
                    mine
                })
            })
            .collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let mut all: Vec<u64> = taken.into_iter().flatten().collect();
    all.sort();
    assert_eq!(all, (0..1000).map(|i| i * CHUNK).collect::<Vec<_>>());
    assert!(fill.load(SeqCst) <= LIMIT + 4 * CHUNK);
}

#[test]
fn slot_fields_round_trip_and_the_epoch_wraps() {
    let s = slot(0x1ff_ffff, 5, 0xab_cdef);
    assert_eq!(
        (slot_record(s), slot_epoch(s), slot_tag(s)),
        (0x1ff_ffff, 5, 0xab_cdef)
    );
    assert_ne!(slot(1, 0, 0), 0);
    assert_eq!(slot_epoch(slot(1, EPOCHS + 3, 0)), 3);
    assert_eq!(RECORD_BITS + EPOCH_BITS + TAG_BITS, 64);
}

/// Records of the table tests: record r (from 1) has key `keys[r]` and is dead when `dead[r]` is set.
struct Records {
    keys: Vec<AtomicU64>,
    dead: Vec<AtomicU32>,
    next: AtomicUsize,
}
impl Records {
    fn new(n: usize) -> Self {
        Self {
            keys: words64(n),
            dead: words32(n),
            next: AtomicUsize::new(1),
        }
    }
    fn make(&self, key: u64) -> Option<u32> {
        let r = self.next.fetch_add(1, SeqCst);
        (r < self.keys.len()).then(|| {
            self.keys[r].store(key, SeqCst);
            r as u32
        })
    }
    fn probe(&self, key: u64) -> impl FnMut(u32) -> Probe + '_ {
        move |r| {
            if self.dead[r as usize].load(SeqCst) != 0 {
                Probe::Dead
            } else if self.keys[r as usize].load(SeqCst) == key {
                Probe::Match
            } else {
                Probe::Other
            }
        }
    }
}
/// Keys hash to few slots and fewer tags, so probes collide in both.
fn hash_of(key: u64) -> u64 {
    (key % 7) << 60 | key % 13
}

#[test]
fn the_table_publishes_adopts_reuses_dead_slots_and_fills() {
    let slots = words64(16);
    let t = Table {
        slots: &slots,
        epoch: 3,
        window: 4,
    };
    let r = Records::new(64);
    let (k1, k2) = (5, 5 + 13 * 7); // the same hash: slot and tag
    assert_eq!(hash_of(k1), hash_of(k2));
    let a = r.make(k1).unwrap();
    assert_eq!(t.find(hash_of(k1), r.probe(k1)), None);
    assert_eq!(t.publish(hash_of(k1), a, r.probe(k1)), Published::Here);
    assert_eq!(t.find(hash_of(k1), r.probe(k1)), Some(a));
    // The same key again: the first is adopted, nothing is written.
    let dup = r.make(k1).unwrap();
    assert_eq!(
        t.publish(hash_of(k1), dup, r.probe(k1)),
        Published::Adopt(a)
    );
    // Another key with the same tag: the next slot; each is found by its own key.
    let b = r.make(k2).unwrap();
    assert_eq!(t.publish(hash_of(k2), b, r.probe(k2)), Published::Here);
    assert_eq!(t.find(hash_of(k2), r.probe(k2)), Some(b));
    assert_eq!(t.find(hash_of(k1), r.probe(k1)), Some(a));
    // `a` dies: it is no longer found, `b` behind it still is, and the next publication takes a's slot.
    r.dead[a as usize].store(1, SeqCst);
    assert_eq!(t.find(hash_of(k1), r.probe(k1)), None);
    assert_eq!(t.find(hash_of(k2), r.probe(k2)), Some(b));
    let a2 = r.make(k1).unwrap();
    assert_eq!(t.publish(hash_of(k1), a2, r.probe(k1)), Published::Here);
    assert_eq!(
        slot_record(slots[hash_of(k1) as usize & 15].load(SeqCst)),
        a2
    );
    assert_eq!(t.find(hash_of(k1), r.probe(k1)), Some(a2));
    // A full window of live records of other keys.
    for i in 2..4 {
        let k = 5 + 13 * 7 * i;
        assert_eq!(
            t.publish(hash_of(k), r.make(k).unwrap(), r.probe(k)),
            Published::Here
        );
    }
    let k = 5 + 13 * 7 * 9;
    assert_eq!(
        t.publish(hash_of(k), r.make(k).unwrap(), r.probe(k)),
        Published::Full
    );
    // The next epoch: every slot is empty, and is taken again.
    let t = Table {
        slots: &slots,
        epoch: 4,
        window: 4,
    };
    assert_eq!(t.find(hash_of(k2), r.probe(k2)), None);
    assert_eq!(
        t.publish(hash_of(k), r.make(k).unwrap(), r.probe(k)),
        Published::Here
    );
    // The wrap: a slot of epoch e reads as current at e + EPOCHS, so that flush clears the table.
    let wrapped = Table {
        slots: &slots,
        epoch: 4 + EPOCHS,
        window: 4,
    };
    assert!(wrapped.find(hash_of(k), r.probe(k)).is_some());
    wrapped.clear();
    assert_eq!(wrapped.find(hash_of(k), r.probe(k)), None);
}

/// Publishers and killers on threads: a record that was published and is still live after a lookup of its key was
/// found by that lookup (as itself or as a live duplicate of its key); nothing found is of another key.
#[test]
fn a_live_published_record_is_always_found() {
    const KEYS: u64 = 40;
    let slots = words64(256);
    let t = Table {
        slots: &slots,
        epoch: 1,
        window: 256,
    };
    let r = Records::new(200_000);
    let (found, adopted, full) = (
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
    );
    thread::scope(|s| {
        for id in 0..4u64 {
            let (t, r, found, adopted, full) = (&t, &r, &found, &adopted, &full);
            s.spawn(move || {
                let mut rng = Rng(77 + id);
                loop {
                    let key = rng.next() % KEYS;
                    let Some(mine) = r.make(key) else { break };
                    let now = match t.publish(hash_of(key), mine, r.probe(key)) {
                        Published::Here => mine,
                        Published::Adopt(other) => {
                            adopted.fetch_add(1, SeqCst);
                            assert_eq!(r.keys[other as usize].load(SeqCst), key);
                            r.dead[mine as usize].store(1, SeqCst);
                            other
                        }
                        Published::Full => {
                            full.fetch_add(1, SeqCst);
                            r.dead[mine as usize].store(1, SeqCst);
                            continue;
                        }
                    };
                    let got = t.find(hash_of(key), r.probe(key));
                    if let Some(g) = got {
                        assert_eq!(r.keys[g as usize].load(SeqCst), key);
                        found.fetch_add(1, SeqCst);
                    }
                    if r.dead[now as usize].load(SeqCst) == 0 {
                        assert!(got.is_some(), "live record {now} of key {key} not found");
                    }
                    // A guest write: some record dies (often this one, so slots are reused).
                    let victim = if rng.below(2) == 0 {
                        now as usize
                    } else {
                        1 + rng.below(mine as usize)
                    };
                    r.dead[victim].store(1, SeqCst);
                }
            });
        }
    });
    assert!(found.load(SeqCst) > 10_000 && adopted.load(SeqCst) > 0);
    assert_eq!(full.load(SeqCst), 0);
}

/// One page of the mark/write model: its content (a version number stands for its bytes), code bits, generation.
#[derive(Default)]
struct Page {
    content: AtomicU64,
    mask: AtomicU64,
    generation: AtomicU32,
    /// Writable-shadow bits (docs/writable-drop.md): a writer sets its bit before it reads the code bits; a placer waits
    /// for them to clear after setting its code bit.
    writable: AtomicU64,
}
/// The order of a write's two steps, and whether the last check is made: the plan's protocol and the first draft's.
#[derive(Clone, Copy, PartialEq)]
enum Protocol {
    ClearThenBumpWithLastCheck,
    Draft, // bump, then clear; a block is judged by its generation alone
}
use Protocol::*;
impl Page {
    fn mark(&self, own: u64) {
        self.mask.fetch_or(own, SeqCst);
    }
    fn written_first(&self, p: Protocol) {
        if p == Draft {
            bump(&self.generation)
        } else {
            clear(&self.mask);
        }
    }
    fn written_second(&self, p: Protocol) {
        if p == Draft {
            clear(&self.mask);
        } else {
            bump(&self.generation)
        }
    }
    /// A writable install: allowed only when no code bit is set.
    fn may_store(&self) -> bool {
        self.mask.load(SeqCst) == 0
    }
    /// The block a placer made from (`label`, `content`) is usable.
    fn usable(&self, p: Protocol, own: u64, label: u32) -> bool {
        live(&self.generation, label) && (p == Draft || kept(&self.mask, own))
    }
}
/// Review finding B1 as a fixed schedule: the placer marks between the writer's two steps. Returns whether a block of
/// the old bytes is usable after the store.
fn b1_schedule(p: Protocol) -> bool {
    let page = Page::default();
    let own = 1;
    page.written_first(p); // the writer's first step
    page.mark(own); // the placer marks ...
    let l = label(&page.generation); // ... reads the generation ...
    let bytes = page.content.load(SeqCst); // ... and the bytes, which are still the old ones
    page.written_second(p); // the writer's second step
    // The writer's install: it stores only if no code bit is set; otherwise it takes the write path again.
    while !page.may_store() {
        page.written_first(p);
        page.written_second(p);
    }
    page.content.fetch_add(1, SeqCst); // the store
    // The placer publishes, then decides.
    page.usable(p, own, l) && bytes != page.content.load(SeqCst)
}
/// The other half: the placer marked before the writer's first step and reads the generation after its second.
fn late_label_schedule(p: Protocol) -> bool {
    let page = Page::default();
    let own = 1;
    page.mark(own);
    page.written_first(p);
    page.written_second(p);
    let l = label(&page.generation);
    let bytes = page.content.load(SeqCst);
    assert!(page.may_store());
    page.content.fetch_add(1, SeqCst);
    page.usable(p, own, l) && bytes != page.content.load(SeqCst)
}
#[test]
fn a_mark_between_a_writes_steps_leaves_no_stale_block() {
    assert!(!b1_schedule(ClearThenBumpWithLastCheck));
    assert!(!late_label_schedule(ClearThenBumpWithLastCheck));
    // The first draft's order (the review's B1): the block of the old bytes stays usable for good. Shown so the two
    // checks above are known to be able to fail.
    assert!(b1_schedule(Draft));
}

/// The same on threads: placers and writers race for a few steps, then everything stops and every block a placer
/// kept, labelled with the page's final generation, must be of the page's final content.
#[test]
fn no_kept_block_of_the_final_generation_is_stale() {
    const ROUNDS: usize = 3000;
    let mut kept_blocks = 0;
    for round in 0..ROUNDS {
        let page = Page::default();
        let blocks: Vec<Vec<(u32, u64)>> = thread::scope(|s| {
            let page = &page;
            for w in 0..2u64 {
                s.spawn(move || {
                    let bit = 1 << w;
                    for _ in 0..3 {
                        loop {
                            page.writable.fetch_or(bit, SeqCst);
                            if page.may_store() {
                                break;
                            }
                            page.writable.fetch_and(!bit, SeqCst);
                            clear(&page.mask);
                            bump(&page.generation);
                        }
                        page.content.fetch_add(1, SeqCst);
                        page.writable.fetch_and(!bit, SeqCst); // (a placer's shootdown, or its own drop)
                    }
                });
            }
            let hs: Vec<_> = (0..2u64)
                .map(|v| {
                    s.spawn(move || {
                        let own = 1 << v;
                        let mut mine = Vec::new();
                        for i in 0..4 {
                            if i % 2 == 0 || !kept(&page.mask, own) {
                                page.mark(own); // (odd turns skip the mark when the bit is set)
                            }
                            while page.writable.load(SeqCst) != 0 {
                                core::hint::spin_loop(); // the shootdown: no writable shadow is left
                            }
                            let l = label(&page.generation);
                            let bytes = page.content.load(SeqCst);
                            if kept(&page.mask, own) {
                                mine.push((l, bytes));
                            }
                        }
                        mine
                    })
                })
                .collect();
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let (g, c) = (page.generation.load(SeqCst), page.content.load(SeqCst));
        for (l, bytes) in blocks.into_iter().flatten() {
            kept_blocks += 1;
            assert!(
                l != g || bytes == c,
                "round {round}: a block of content {bytes} is live at content {c}"
            );
        }
    }
    assert!(kept_blocks > ROUNDS);
}

/// Linkers and a writer that kills the targets one by one: once a target is cut no word names it, and at the end
/// (every target dead) no word is linked and no point is claimed.
#[test]
fn after_a_cut_no_link_names_the_target_and_none_is_made() {
    const SOURCES: usize = 64;
    const TARGETS: usize = 8;
    let (word, out, next) = (words32(SOURCES), words32(SOURCES), words32(SOURCES));
    let states: Vec<State> = (0..TARGETS).map(|_| State(AtomicU32::new(0))).collect();
    let inbound = words32(TARGETS);
    let cut_done = words32(TARGETS);
    let (made, refused, done) = (
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        AtomicBool::new(false),
    );
    let tries = AtomicUsize::new(0);
    thread::scope(|s| {
        for id in 0..3u64 {
            let (word, out, next, states, inbound, cut_done, made, refused, done, tries) = (
                &word, &out, &next, &states, &inbound, &cut_done, &made, &refused, &done, &tries,
            );
            s.spawn(move || {
                let mut rng = Rng(9 + id);
                while !done.load(SeqCst) {
                    let (src, t) = (rng.below(SOURCES), rng.below(TARGETS));
                    let was_cut = cut_done[t].load(SeqCst) != 0;
                    tries.fetch_add(1, SeqCst);
                    let l = link(
                        &out[src],
                        src as u32 + 1,
                        &states[t],
                        &inbound[t],
                        || true,
                        |head| {
                            next[src].store(head, SeqCst);
                            word[src].store(t as u32 + 1, SeqCst);
                        },
                    );
                    match l {
                        Linked::Made => {
                            assert!(!was_cut, "a link into a target cut before the attempt");
                            made.fetch_add(1, SeqCst);
                        }
                        Linked::Dead => {
                            refused.fetch_add(1, SeqCst);
                        }
                        Linked::Taken | Linked::Busy => {}
                    }
                }
            });
        }
        let (word, out, next, states, inbound, cut_done, tries) =
            (&word, &out, &next, &states, &inbound, &cut_done, &tries);
        let (refused, done) = (&refused, &done);
        s.spawn(move || {
            for t in 0..TARGETS {
                // (Sources linked to a live target stay linked: the cuts are paced by attempts, not by links made.)
                while tries.load(SeqCst) < 20_000 * (t + 1) {
                    core::hint::spin_loop();
                }
                cut(&states[t], &inbound[t], |r| {
                    let src = r as usize - 1;
                    assert_eq!(word[src].load(SeqCst), t as u32 + 1);
                    word[src].store(0, SeqCst);
                    let n = next[src].load(SeqCst);
                    out[src].store(0, SeqCst);
                    n
                });
                cut_done[t].store(1, SeqCst);
                assert!(word.iter().all(|w| w.load(SeqCst) != t as u32 + 1));
            }
            // Let the linkers try the dead targets for a while.
            let refused_then = refused.load(SeqCst);
            while refused.load(SeqCst) < refused_then + 1000 {
                core::hint::spin_loop();
            }
            done.store(true, SeqCst);
        });
    });
    assert!(made.load(SeqCst) > SOURCES);
    assert!(
        word.iter()
            .chain(&out)
            .chain(&inbound)
            .all(|w| w.load(SeqCst) == 0)
    );
    assert!(
        states
            .iter()
            .all(|s| s.dead() && s.0.load(SeqCst) & LOCK == 0)
    );
}

#[test]
fn a_local_link_waits_for_every_peer_to_pass_its_resident() {
    let synced = words64(4);
    let stamp = 1000;
    synced[0].store(5, SeqCst); // the linker itself: not asked
    synced[1].store(u64::MAX, SeqCst); // in its resident (or away)
    synced[2].store(1000, SeqCst); // returned to code at the stamp: not after it
    synced[3].store(1001, SeqCst);
    assert_eq!(behind(&synced, 0, stamp), 1 << 2);
    synced[2].store(1500, SeqCst);
    assert_eq!(behind(&synced, 0, stamp), 0);
    assert_eq!(behind(&synced, 3, stamp), 1 << 0);
}

/// vCPUs that run "code" (a burst during which the shared area must not be reset), go away and come back, and ask for
/// flushes: the area is never reset while a vCPU is in code, and no vCPU is in code with private state of an old epoch.
fn barrier(vcpus: usize, check_on_return: bool) -> bool {
    let (request, released) = (AtomicU64::new(0), AtomicU64::new(0));
    let (ack, away) = (words64(vcpus), words64(vcpus));
    let b = Barrier {
        request: &request,
        released: &released,
        ack: &ack,
        away: &away,
    };
    let in_code = words32(vcpus);
    let (resetting, area_epoch, broken, flushes) = (
        AtomicBool::new(false),
        AtomicU64::new(0),
        AtomicBool::new(false),
        AtomicUsize::new(0),
    );
    thread::scope(|s| {
        for v in 0..vcpus {
            let (b, in_code, resetting, area_epoch, broken, flushes) =
                (&b, &in_code, &resetting, &area_epoch, &broken, &flushes);
            s.spawn(move || {
                let mut rng = Rng(31 + v as u64);
                let mut seen = 0; // the epoch this vCPU's private state is of
                // A peer's part: private state made ready, acknowledged, the flush waited out.
                let take_part = |seen: &mut u64, e: u64| {
                    b.acknowledge(v, e);
                    while !b.over(e) {
                        core::hint::spin_loop();
                    }
                    *seen = e;
                };
                while flushes.load(SeqCst) < 300 && !broken.load(SeqCst) {
                    // A block boundary: drain.
                    if let Some(e) = b.pending(seen) {
                        take_part(&mut seen, e);
                    }
                    match rng.below(16) {
                        0 => {
                            // The area is full: ask (a loser takes part as a peer at its next boundary).
                            if b.ask(seen) {
                                let e = seen + 1;
                                while !b.stopped(v, e) {
                                    core::hint::spin_loop();
                                }
                                resetting.store(true, SeqCst);
                                if in_code.iter().any(|c| c.load(SeqCst) != 0) {
                                    broken.store(true, SeqCst);
                                }
                                area_epoch.store(e, SeqCst);
                                resetting.store(false, SeqCst);
                                b.release(e);
                                seen = e;
                                flushes.fetch_add(1, SeqCst);
                            }
                            continue;
                        }
                        1 | 2 => {
                            // An exit to the host, or a wait in the resident.
                            b.leave(v);
                            for _ in 0..rng.below(200) {
                                core::hint::spin_loop();
                            }
                            match b.back(v, seen) {
                                Some(e) if check_on_return => take_part(&mut seen, e),
                                _ => {}
                            }
                        }
                        _ => {}
                    }
                    // Generated code.
                    in_code[v].store(1, SeqCst);
                    if resetting.load(SeqCst) || area_epoch.load(SeqCst) != seen {
                        broken.store(true, SeqCst);
                    }
                    in_code[v].store(0, SeqCst);
                }
                b.leave(v); // stopped for good: away, so no requester waits for it
            });
        }
    });
    !broken.load(SeqCst)
}
#[test]
fn the_area_is_never_reset_under_a_vcpu_in_code() {
    for vcpus in [2, 4] {
        assert!(barrier(vcpus, true));
    }
}
/// The mutation: a vCPU that does not look at the request when it comes back runs code of a reset area. Shown so the
/// test above is known to be able to fail.
#[test]
fn a_vcpu_that_does_not_check_on_return_is_caught() {
    assert!((0..20).any(|_| !barrier(4, false)));
}
