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

    // Oversized or zero-sized requests leave fill unchanged and return None.
    let small = AtomicU64::new(0);
    assert_eq!(take(&small, 64, 63), None);
    assert_eq!(small.load(SeqCst), 0);
    assert_eq!(take(&small, 0, 64), None);
    assert_eq!(small.load(SeqCst), 0);

    // Boundary sizes near 2^63 / u64::MAX never wrap fill across concurrent callers.
    let half = 1u64 << 63;
    let big_fill = AtomicU64::new(0);
    let big_results: [Option<u64>; 2] = thread::scope(|s| {
        let h0 = s.spawn(|| take(&big_fill, half, half));
        let h1 = s.spawn(|| take(&big_fill, half, half));
        [h0.join().unwrap(), h1.join().unwrap()]
    });
    assert_eq!(big_results.iter().filter(|r| r.is_some()).count(), 1);
    assert!(big_results.contains(&Some(0)));
    assert!(big_results.contains(&None));
    assert_eq!(big_fill.load(SeqCst), half);

    let max_fill = AtomicU64::new(0);
    assert_eq!(take(&max_fill, u64::MAX, u64::MAX), Some(0));
    assert_eq!(take(&max_fill, u64::MAX, u64::MAX), None);
    assert_eq!(max_fill.load(SeqCst), u64::MAX);
}

#[test]
fn slot_fields_round_trip_and_the_epoch_wraps() {
    let s = slot(0xfff_ffff, 5, 0xab_cdef);
    assert_eq!(
        (slot_record(s), slot_epoch(s), slot_tag(s)),
        (0xfff_ffff, 5, 0xab_cdef)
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
                        Published::Here | Published::Upgraded(_) => mine,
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
/// The order of a write's two steps, and where the last check is: the plan's protocol, the first draft's (first review,
/// B1) and the second's (third review, B1).
#[derive(Clone, Copy, PartialEq)]
enum Protocol {
    Plan,      // clear, then bump; the placer's bit check before its publication
    Draft,     // bump, then clear; a block is judged by its generation alone
    LateCheck, // clear, then bump; the placer's bit check after its publication
}
use Protocol::*;
/// A block: the generation it was labelled with and the bytes it was made from.
type Made = Option<(u32, u64)>;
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
    /// The writer's install and store: it stores only if no code bit is set; otherwise it takes the write path again.
    fn store(&self, p: Protocol) {
        while !self.may_store() {
            self.written_first(p);
            self.written_second(p);
        }
        self.content.fetch_add(1, SeqCst);
    }
    /// The placer's steps after its mark: label, bytes, and (Plan) the check; `None`: nothing to publish.
    fn place(&self, p: Protocol, own: u64) -> Made {
        let made = (label(&self.generation), self.content.load(SeqCst));
        (p != Plan || kept(&self.mask, own)).then_some(made)
    }
    /// An adopter (already marked) takes a published block: generations equal, then its own bit.
    fn adopt(&self, p: Protocol, own: u64, published: Made) -> Made {
        published
            .filter(|&(l, _)| live(&self.generation, l) && (p == Draft || kept(&self.mask, own)))
    }
    fn stale(&self, held: Made) -> bool {
        held.is_some_and(|(l, bytes)| {
            live(&self.generation, l) && bytes != self.content.load(SeqCst)
        })
    }
}
/// First review, B1: the placer marks between the writer's two steps. Whether the placer holds a live block of old bytes.
fn first_b1(p: Protocol) -> bool {
    let page = Page::default();
    page.written_first(p);
    page.mark(1);
    let made = page.place(p, 1); // (the bytes are still the old ones)
    page.written_second(p);
    page.store(p);
    // A late check drops the placer's own use; Plan checked already; Draft never checks.
    let held = made.filter(|_| p != LateCheck || kept(&page.mask, 1));
    page.stale(held)
}
/// Third review, B1: mark; the write's clear and bump; the placer's label and bytes (old: the store has not been made);
/// the store; the publication; an adopter; and only then a late check. Whether the adopter holds a live block of old bytes.
fn third_b1(p: Protocol) -> bool {
    let page = Page::default();
    page.mark(1);
    page.written_first(p);
    page.written_second(p);
    let (l, bytes) = (label(&page.generation), page.content.load(SeqCst));
    assert!(page.may_store());
    page.content.fetch_add(1, SeqCst); // the store
    // The placer's check, where the protocol has it before the publication.
    let published = (p != Plan || kept(&page.mask, 1)).then_some((l, bytes));
    page.mark(2);
    let adopted = page.adopt(p, 2, published);
    // (A late check now makes the placer give its block up; nothing tells the adopter.)
    page.stale(adopted)
}
#[test]
fn a_write_racing_a_placement_leaves_no_stale_block() {
    assert!(!first_b1(Plan) && !third_b1(Plan));
    // The earlier protocols, shown so the checks above are known to be able to fail: the first draft leaves the
    // placer's own block stale and live; a check after the publication leaves an adopter's.
    assert!(first_b1(Draft));
    assert!(third_b1(LateCheck));
    assert!(!first_b1(LateCheck)); // (the late check does save the placer itself)
}

/// The same on threads: placers, adopters and writers race for a few steps, then everything stops and every block a
/// placer published or an adopter took, labelled with the page's final generation, must be of the page's final content.
#[test]
fn no_block_of_the_final_generation_is_stale() {
    const ROUNDS: usize = 3000;
    let mut held = 0;
    for round in 0..ROUNDS {
        let page = Page::default();
        let published = AtomicU64::new(0);
        let blocks: Vec<Vec<(u32, u64)>> = thread::scope(|s| {
            let (page, published) = (&page, &published);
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
            let hs: Vec<_> = (0..4u64)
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
                            if v < 2 {
                                // A placer.
                                if let Some((l, bytes)) = page.place(Plan, own) {
                                    mine.push((l, bytes));
                                    published.store(u64::from(l) << 32 | (bytes + 1), SeqCst);
                                }
                            } else {
                                // An adopter of the last block published.
                                let at = published.load(SeqCst);
                                let block =
                                    (at != 0).then(|| ((at >> 32) as u32, (at & 0xffff_ffff) - 1));
                                mine.extend(page.adopt(Plan, own, block));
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
            held += 1;
            assert!(
                l != g || bytes == c,
                "round {round}: a block of content {bytes} is live at content {c}"
            );
        }
    }
    assert!(held > ROUNDS);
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
/// Deterministic schedule forcing one peer away across a requester's full flush and release before returning.
fn barrier_return_after_flush(check_on_return: bool) -> bool {
    let (request, released) = (AtomicU64::new(0), AtomicU64::new(0));
    let (ack, away) = (words64(2), words64(2));
    let b = Barrier {
        request: &request,
        released: &released,
        ack: &ack,
        away: &away,
    };
    let (area_epoch, broken) = (AtomicU64::new(0), AtomicBool::new(false));
    let (peer_away, flush_released) = (AtomicBool::new(false), AtomicBool::new(false));
    thread::scope(|s| {
        s.spawn(|| {
            let mut seen = 0;
            b.leave(1);
            peer_away.store(true, SeqCst);
            while !flush_released.load(SeqCst) {
                core::hint::spin_loop();
            }
            if check_on_return {
                if let Some(e) = b.back(1, seen) {
                    b.acknowledge(1, e);
                    while !b.over(e) {
                        core::hint::spin_loop();
                    }
                    seen = e;
                }
            } else {
                b.away[1].store(0, SeqCst);
            }
            if area_epoch.load(SeqCst) != seen {
                broken.store(true, SeqCst);
            }
            b.leave(1);
        });
        s.spawn(|| {
            while !peer_away.load(SeqCst) {
                core::hint::spin_loop();
            }
            assert!(b.ask(0));
            while !b.stopped(0, 1) {
                core::hint::spin_loop();
            }
            area_epoch.store(1, SeqCst);
            b.release(1);
            flush_released.store(true, SeqCst);
        });
    });
    !broken.load(SeqCst)
}
/// The mutation: a vCPU that does not look at the request when it comes back runs code of a reset area. Shown
/// deterministically so the return check is known to fail when skipped.
#[test]
fn a_vcpu_that_does_not_check_on_return_is_caught() {
    assert!(barrier_return_after_flush(true));
    assert!(!barrier_return_after_flush(false));
}

/// Two 2 MiB fills, with three peers away across the capacity requests. A peer returning
/// before the requester scans its away word must hold up reuse until it acknowledges.
/// A peer that misses both releases must observe the newest request on its first return.
#[test]
fn capacity_reuse_waits_for_a_returning_peer_and_catches_up_a_parked_peer() {
    const CHUNK: u64 = 256 << 10;
    const CAPACITY: u64 = 2 << 20;
    let (request, released) = (AtomicU64::new(0), AtomicU64::new(0));
    let (ack, away) = (words64(4), words64(4));
    let b = Barrier { request: &request, released: &released, ack: &ack, away: &away };
    let fill = AtomicU64::new(0);
    // The first three chunks belong to the three peers. CPU 1 returns during each
    // request; CPU 2 and CPU 3 remain away through both.
    for v in 1..4 {
        assert_eq!(take(&fill, CHUNK, CAPACITY), Some((v as u64 - 1) * CHUNK));
        b.leave(v);
    }
    for epoch in 1..=2 {
        let previous = epoch - 1;
        while take(&fill, CHUNK, CAPACITY).is_some() {}
        assert_eq!(fill.load(SeqCst), CAPACITY);
        assert!(b.ask(previous));
        assert!(!b.ask(previous), "a competing requester must join the same flush");
        if epoch == 1 {
            // Return before the requester examines the words. Local reset and ACK
            // are required before the requester can reclaim the first chunk.
            assert_eq!(b.back(1, previous), Some(epoch));
            assert!(!b.stopped(0, epoch));
            b.acknowledge(1, epoch);
            assert!(b.stopped(0, epoch));
        } else {
            // The requester's last scan already found the peer away. It may reclaim
            // without another scan or ACK. The peer has to see this epoch on return.
            assert!(b.stopped(0, epoch));
            assert_eq!(b.back(1, previous), Some(epoch));
            assert_eq!(ack[1].load(SeqCst), previous);
        }
        assert!(!b.over(epoch));
        fill.store(0, SeqCst);
        b.release(epoch);
        // The requester may release first in the second ordering. The returning peer
        // still acknowledges the epoch; its subsequent wait is already satisfied.
        if epoch == 2 {
            b.acknowledge(1, epoch);
        }
        assert_eq!(ack[1].load(SeqCst), epoch);
        assert!(b.over(epoch));
        // Offset zero now belongs to the new epoch, even for a peer that kept it.
        assert_eq!(take(&fill, CHUNK, CAPACITY), Some(0));
        b.leave(1);
    }
    for v in [2, 3] {
        assert_eq!(ack[v].load(SeqCst), 0);
        let due = b.back(v, 0).unwrap();
        assert_eq!(due, 2, "a return after both releases must discard the original epoch");
        b.acknowledge(v, due);
        assert!(b.over(due));
        assert_eq!(b.pending(due), None);
    }
}

#[test]
fn store_header_barrier_slicing_and_atomics() {
    use crate::execution::cache::{MAX_VCPUS, store};
    let mut header = store::Header {
        regions: 1,
        guest_pages: 1,
        code_fill: 0,
        tier0_code_fill: 0,
        record_fill: 0,
        tier0_rec_base: 0,
        tier0_rec_fill: 0,
        epoch: 0,
        request: 0,
        released: 0,
        ack: [0; MAX_VCPUS],
        away: [1; MAX_VCPUS],
        _reserved_synced: [0; MAX_VCPUS],
        slot_contexts: [0; crate::execution::cache::DISPATCH_SLOTS],
        test_writer: 0,
        test_ready: 0,
        code_limit: 0,
        record_limit: 0,
        total_record_limit: 0,
        l2_slots: 0,
        l2_limit: 0,
        l2_window: 0,
        l2_live: 0,
        tier0_epoch: 1,
        tier0_active_half: 0,
        tier0_half_epoch: [1, 0],
        tier0_l2_slots: 0,
        tier0_l2_live: [0, 0],
        tier0_l2_limit: 0,
        barrier_tier0: 0,
        tier0_resets: 0,
        region_chunk_cap: 0,
        gen_wrapped: 0,
        test_reserved: 0,
        test_retired_epoch: 0,
        test_retired_id: 0,
        _pad_retired: 0,
        armed: 0,
        gen16_wraps: 0,
        direct_links: 0,
    };
    let vcpus = 3usize;
    assert!(vcpus < MAX_VCPUS);
    let b = unsafe {
        Barrier {
            request: AtomicU64::from_ptr(&raw mut header.request),
            released: AtomicU64::from_ptr(&raw mut header.released),
            ack: core::slice::from_raw_parts((&raw const header.ack).cast::<AtomicU64>(), vcpus),
            away: core::slice::from_raw_parts((&raw const header.away).cast::<AtomicU64>(), vcpus),
        }
    };
    // Inactive slots beyond `..vcpus` remain untouched even if zeroed (never polled by `stopped`).
    header.away[vcpus] = 0;
    assert_eq!(b.away.len(), vcpus);
    assert_eq!(b.ack.len(), vcpus);
    assert_eq!(b.back(0, 0), None);
    // vCPU 1 and 2 are away (`away = 1`), vCPU 0 is active (`away = 0`).
    assert!(b.ask(0));
    assert!(b.stopped(0, 1));
    // vCPU 1 returns before release -> requester must wait for vCPU 1's ack even though vcpus < MAX_VCPUS.
    assert_eq!(b.back(1, 0), Some(1));
    assert!(!b.stopped(0, 1));
    b.acknowledge(1, 1);
    assert!(b.stopped(0, 1));
    b.release(1);
    assert!(b.over(1));
    // vCPU 2 stayed away across epoch 1 -> catches up on return.
    assert_eq!(b.back(2, 0), Some(1));
    b.acknowledge(2, 1);
    assert!(b.over(1));
}

#[test]
fn publish_capped_enforces_limit_and_refunds_on_cas_loss() {
    use core::sync::atomic::Ordering::SeqCst;
    let slots = [const { AtomicU64::new(0) }; 64];
    let t = Table { slots: &slots, epoch: 1, window: 64 };
    let l2_live = AtomicU64::new(0);
    // Single slot remaining under limit = 1: first wins, second sees Full.
    let first = t.publish_capped(0x100, 10, &l2_live, 1, |_| Probe::Other);
    assert_eq!(first, Published::Here);
    assert_eq!(l2_live.load(SeqCst), 1);
    let second = t.publish_capped(0x200, 11, &l2_live, 1, |_| Probe::Other);
    assert_eq!(second, Published::Full);
    assert_eq!(l2_live.load(SeqCst), 1);
    // Reusing a current-epoch Dead slot consumes no extra permit.
    let reused = t.publish_capped(0x100, 12, &l2_live, 1, |_| Probe::Dead);
    assert_eq!(reused, Published::Here);
    assert_eq!(l2_live.load(SeqCst), 1);

    // Racing two publishers across threads for final permit (limit = 2) never overshoots.
    let slots2 = [const { AtomicU64::new(0) }; 64];
    let t2 = Table { slots: &slots2, epoch: 1, window: 64 };
    let l2_live2 = AtomicU64::new(1);
    let go = std::sync::Barrier::new(2);
    let results = std::thread::scope(|s| {
        let a = s.spawn(|| {
            go.wait();
            t2.publish_capped(0x300, 20, &l2_live2, 2, |_| Probe::Other)
        });
        let b = s.spawn(|| {
            go.wait();
            t2.publish_capped(0x400, 21, &l2_live2, 2, |_| Probe::Other)
        });
        [a.join().unwrap(), b.join().unwrap()]
    });
    assert_eq!(l2_live2.load(SeqCst), 2);
    assert!(results.contains(&Published::Here));
    assert!(results.contains(&Published::Full));

    // Deterministic `probe` rendezvous: Thread A probes `Dead` on slot 0 while Thread B replaces it with
    // live record 31, forcing Thread A's CAS to fail and retry against Thread B's entry (`Adopt(31)`).
    let slots_det = [const { AtomicU64::new(0) }; 64];
    let t_det = Table { slots: &slots_det, epoch: 1, window: 64 };
    let l2_det = AtomicU64::new(0);
    assert_eq!(t_det.publish_capped(0x500, 29, &l2_det, 2, |_| Probe::Other), Published::Here);
    assert_eq!(l2_det.load(SeqCst), 1);
    let step = core::sync::atomic::AtomicUsize::new(0);
    let det_res = std::thread::scope(|s| {
        let a = s.spawn(|| {
            t_det.publish_capped(0x500, 30, &l2_det, 2, |rec| {
                if rec == 29 {
                    step.store(1, SeqCst);
                    while step.load(SeqCst) != 2 {
                        std::hint::spin_loop();
                    }
                    Probe::Dead
                } else {
                    assert_eq!(rec, 31);
                    Probe::Match
                }
            })
        });
        let b = s.spawn(|| {
            while step.load(SeqCst) != 1 {
                std::hint::spin_loop();
            }
            let res = t_det.publish_capped(0x500, 31, &l2_det, 2, |rec| {
                if rec == 29 { Probe::Dead } else { Probe::Match }
            });
            step.store(2, SeqCst);
            res
        });
        (a.join().unwrap(), b.join().unwrap())
    });
    assert_eq!(det_res, (Published::Adopt(31), Published::Here));
    assert_eq!(l2_det.load(SeqCst), 1);

    // Contended 64-iteration empty-slot same-key race: winner holds 1 permit (`Here`), loser refunds/adopts (`l2_live == 1`).
    for iter in 0..64 {
        let slots3 = [const { AtomicU64::new(0) }; 64];
        let t3 = Table { slots: &slots3, epoch: 1, window: 64 };
        let l2_live3 = AtomicU64::new(0);
        let go3 = std::sync::Barrier::new(2);
        let same_key_results = std::thread::scope(|s| {
            let a = s.spawn(|| {
                go3.wait();
                t3.publish_capped(0x500, 30, &l2_live3, 2, |_| Probe::Match)
            });
            let b = s.spawn(|| {
                go3.wait();
                t3.publish_capped(0x500, 31, &l2_live3, 2, |_| Probe::Match)
            });
            [a.join().unwrap(), b.join().unwrap()]
        });
        assert_eq!(l2_live3.load(SeqCst), 1, "iter {iter}");
        assert!(same_key_results.contains(&Published::Here), "iter {iter}: {same_key_results:?}");
        assert!(
            same_key_results.iter().any(|r| matches!(r, Published::Adopt(_))),
            "iter {iter}: {same_key_results:?}"
        );
    }
}

/// U2 (sequence D): a labeller racing the bump that wraps the low 16 bits (or saturates) never gets the wrapped value
/// with the latch clear.
fn wrap_race(start: u32) -> bool {
    use std::sync::Arc;
    for _ in 0..2000 {
        let generation = Arc::new(AtomicU32::new(start));
        let latch = Arc::new(AtomicU64::new(0));
        let (g, l) = (generation.clone(), latch.clone());
        let reader = std::thread::spawn(move || {
            let mut bad = false;
            for _ in 0..200 {
                if let Some(v) = label_latched(&g, &l) {
                    bad |= v & 0xffff == 0 && v != 0 || v == ROLLED;
                }
            }
            bad
        });
        for _ in 0..3 {
            bump_latched(&generation, &latch);
        }
        if reader.join().unwrap() {
            return false;
        }
    }
    true
}
#[test]
fn a_wrapped_generation_is_never_labelled_before_its_flush() {
    assert!(wrap_race(0xfffd));
    assert!(wrap_race(0x0003_fffd));
    assert!(wrap_race(ROLLED - 3));
    // The mutation, at the point it opens: the wrapped value installed before the latch is set. A labeller there takes
    // it, and a guard stub of 65,536 bumps ago compares equal to what it fills.
    let (g, l) = (AtomicU32::new(0xffff), AtomicU64::new(0));
    g.store(0x1_0000, SeqCst);
    assert_eq!(label_latched(&g, &l), Some(0x1_0000), "value first: labelled before the latch");
    // And a reader that looks at the latch first, then the generation, across a right bump.
    let (g, l) = (AtomicU32::new(0xffff), AtomicU64::new(0));
    let latch_seen_first = l.load(SeqCst);
    assert!(bump_latched(&g, &l));
    assert!(latch_seen_first == 0 && g.load(SeqCst) == 0x1_0000, "latch first: the wrapped value is used");
    assert_eq!(label_latched(&g, &l), None);
}
#[test]
fn bump_latched_reports_wraps_and_saturates() {
    let (g, l) = (AtomicU32::new(0xfffe), AtomicU64::new(0));
    assert!(!bump_latched(&g, &l));
    assert_eq!((g.load(SeqCst), l.load(SeqCst)), (0xffff, 0));
    assert_eq!(label_latched(&g, &l), Some(0xffff));
    assert!(bump_latched(&g, &l));
    assert_eq!((g.load(SeqCst), l.load(SeqCst)), (0x1_0000, 1));
    assert_eq!(label_latched(&g, &l), None);
    l.store(0, SeqCst);
    assert_eq!(label_latched(&g, &l), Some(0x1_0000));
    let (g, l) = (AtomicU32::new(ROLLED - 1), AtomicU64::new(0));
    assert!(bump_latched(&g, &l));
    assert!(bump_latched(&g, &l));
    assert_eq!((g.load(SeqCst), l.load(SeqCst)), (ROLLED, 1));
    l.store(0, SeqCst);
    assert_eq!(label_latched(&g, &l), None);
}

#[test]
fn publish_capped_upgrade_replaces_in_place_without_incrementing_l2_live() {
    let slots = [const { AtomicU64::new(0) }; 64];
    let table = Table { slots: &slots, epoch: 1, window: 64 };
    let l2_live = AtomicU64::new(0);
    // Fill to l2_limit = 2: slot 0 holds key 0x100 (Tier-0 rec 10), slot 1 holds key 0x200 (Tier-1 rec 20).
    assert_eq!(table.publish_capped(0x100, 10, &l2_live, 2, |_| Probe::Other), Published::Here);
    assert_eq!(table.publish_capped(0x200, 20, &l2_live, 2, |_| Probe::Other), Published::Here);
    assert_eq!(l2_live.load(SeqCst), 2);

    // Even at l2_live == l2_limit, upgrading rec 10 -> rec 11 succeeds in-place (`l2_live` remains 2).
    let res = table.publish_capped(0x100, 11, &l2_live, 2, |rec| match rec {
        10 => Probe::Upgrade(10),
        11 => Probe::Match,
        _ => Probe::Other,
    });
    assert_eq!(res, Published::Upgraded(10));
    assert_eq!(l2_live.load(SeqCst), 2);
    assert_eq!(
        table.find(0x100, |rec| if rec == 11 { Probe::Match } else { Probe::Other }),
        Some(11)
    );
    // Concurrent upgrader racing on the same slot adopts rec 11 without touching `l2_live`.
    let slots_race = [const { AtomicU64::new(0) }; 64];
    let t_race = Table { slots: &slots_race, epoch: 1, window: 64 };
    let live_race = AtomicU64::new(0);
    assert_eq!(t_race.publish_capped(0x300, 100, &live_race, 1, |_| Probe::Other), Published::Here);
    assert_eq!(live_race.load(SeqCst), 1);
    let step = core::sync::atomic::AtomicUsize::new(0);
    let pair = std::thread::scope(|s| {
        let a = s.spawn(|| {
            t_race.publish_capped(0x300, 101, &live_race, 1, |rec| match rec {
                100 => {
                    step.store(1, SeqCst);
                    while step.load(SeqCst) != 2 {
                        std::hint::spin_loop();
                    }
                    Probe::Upgrade(100)
                }
                102 => Probe::Match,
                _ => Probe::Other,
            })
        });
        let b = s.spawn(|| {
            while step.load(SeqCst) != 1 {
                std::hint::spin_loop();
            }
            let r = t_race.publish_capped(0x300, 102, &live_race, 1, |rec| match rec {
                100 => Probe::Upgrade(100),
                102 => Probe::Match,
                _ => Probe::Other,
            });
            step.store(2, SeqCst);
            r
        });
        (a.join().unwrap(), b.join().unwrap())
    });
    assert_eq!(pair, (Published::Adopt(102), Published::Upgraded(100)));
    assert_eq!(live_race.load(SeqCst), 1);
}
