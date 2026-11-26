//! One code copy for all vCPUs (docs/restructure/shared-code-plan.md, chunk 1): the lock-free pieces every vCPU's
//! resident will use on the shared code area, as pure code over atomics so the host's unit tests run them on threads.
//! Nothing uses them yet.
//!
//! - [`patchable`]: the word pairs a published (so possibly running) word may be changed between.
//! - [`Table`]: the shared L2: one word per slot, published by compare-and-swap, never emptied before a flush.
//! - [`take`]: chunks of the area, by one `fetch_add`.
//! - [`clear`], [`bump`], [`label`], [`live`], [`kept`]: a guest-physical page's code generation and the order of a
//!   write against a mark (plan section 6, review finding B1).
//! - [`State`], [`link`], [`cut`]: a record's lock, its death and the links into it.
//! - [`Barrier`]: the stop-the-world flush's request, acknowledgements and away words (plan section 8).
//! - [`behind`]: which vCPUs have not passed through their resident since a block was synchronized (plan section 4,
//!   review finding B2).
//!
//! Every shared word is read and written with `SeqCst`: the arguments of the plan are store-load (Dekker) pairs, which no
//! weaker ordering keeps.
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering::SeqCst};

/// `b` (any offset).
const fn is_b(w: u32) -> bool {
    w & 0xfc00_0000 == 0x1400_0000
}
const NOP: u32 = 0xd503_201f;
/// `svc` (any immediate).
const fn is_svc(w: u32) -> bool {
    w & 0xffe0_001f == 0xd400_0001
}
/// Whether a word that another vCPU may be executing can be changed from `old` to `new`: both are `b`, `nop` or `svc`.
/// The Arm ARM ("Concurrent modification and execution of instructions") gives the old or the new instruction's
/// behaviour only when both are in a small set (`B`, `BL`, `NOP`, `SVC`, `HVC`, `SMC` and `BRK`); shared code uses these
/// three of it. Anything else (the first word of a RIP move, a `brk`, a conditional branch) is refused.
pub const fn patchable(old: u32, new: u32) -> bool {
    (is_b(old) || old == NOP || is_svc(old)) && (is_b(new) || new == NOP || is_svc(new))
}

/// A chunk of `chunk` bytes of an area of `limit` bytes whose fill word is `fill`: its offset, or `None` when the area
/// is exhausted (the fill word then stays beyond the limit until the flush stores 0).
pub fn take(fill: &AtomicU64, chunk: u64, limit: u64) -> Option<u64> {
    if fill.load(SeqCst) > limit - chunk {
        return None; // (also keeps the word from growing without bound between a full area and its flush)
    }
    let at = fill.fetch_add(chunk, SeqCst);
    (at <= limit - chunk).then_some(at)
}

/// A slot of the shared L2: {record (25 bits: a record offset / 8 in a 256 MiB span, never 0), flush epoch (15 bits),
/// key tag (24 bits)}. 0 is empty.
pub const RECORD_BITS: u32 = 25;
pub const EPOCH_BITS: u32 = 15;
pub const TAG_BITS: u32 = 24;
/// Epochs before the field wraps: the flush that wraps it clears the table ([`Table::clear`]).
pub const EPOCHS: u64 = 1 << EPOCH_BITS;
pub const fn slot(record: u32, epoch: u64, tag: u32) -> u64 {
    record as u64 & ((1 << RECORD_BITS) - 1)
        | (epoch % EPOCHS) << RECORD_BITS
        | (tag as u64 & ((1 << TAG_BITS) - 1)) << (RECORD_BITS + EPOCH_BITS)
}
pub const fn slot_record(s: u64) -> u32 {
    (s & ((1 << RECORD_BITS) - 1)) as u32
}
pub const fn slot_epoch(s: u64) -> u64 {
    s >> RECORD_BITS & (EPOCHS - 1)
}
pub const fn slot_tag(s: u64) -> u32 {
    (s >> (RECORD_BITS + EPOCH_BITS)) as u32 & ((1 << TAG_BITS) - 1)
}
/// The tag of a key's hash (its top bits; the slot index uses the low ones).
pub const fn tag_of(hash: u64) -> u32 {
    (hash >> (64 - TAG_BITS)) as u32
}

/// What [`Table::publish`] did.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Published {
    /// The record is in the table.
    Here,
    /// Another record of the same key got there first and is live: the caller uses it and leaves its own dead.
    Adopt(u32),
    /// Every slot of the probe window holds a live record of another key: a capacity flush.
    Full,
}
/// What a record is to a probe for one key.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Probe {
    /// Live, and of the key.
    Match,
    /// Live, of another key (a tag collision).
    Other,
    /// Not live: its slot may be reused.
    Dead,
}
/// The shared L2 (open addressing, linear probes; `slots.len()` a power of two). A slot goes from empty to a record, or
/// from a dead record's to another's; it is never emptied, and a live record's slot is never replaced. So a probe that
/// stops at the first empty slot misses no live record: every slot before a live record's, in its probe sequence, was
/// full when it was published and stays full.
pub struct Table<'a> {
    pub slots: &'a [AtomicU64],
    /// The flush epoch: slots of another epoch are empty.
    pub epoch: u64,
    /// Most slots a probe looks at.
    pub window: usize,
}
impl Table<'_> {
    fn at(&self, hash: u64, i: usize) -> &AtomicU64 {
        &self.slots[(hash as usize).wrapping_add(i) & (self.slots.len() - 1)]
    }
    fn current(&self, s: u64) -> bool {
        s != 0 && slot_epoch(s) == self.epoch % EPOCHS
    }
    /// The first live record of the key hashed to `hash` (`probe` says what a record with the key's tag is).
    pub fn find(&self, hash: u64, mut probe: impl FnMut(u32) -> Probe) -> Option<u32> {
        for i in 0..self.window {
            let s = self.at(hash, i).load(SeqCst);
            if !self.current(s) {
                return None;
            }
            if slot_tag(s) == tag_of(hash) && probe(slot_record(s)) == Probe::Match {
                return Some(slot_record(s));
            }
        }
        None
    }
    /// Publishes `record` (complete, its code synchronized, on its pages' chains) under the key hashed to `hash`.
    /// `probe` says what any record found on the way is to this key (it is asked for every current slot, whatever its
    /// tag: a dead record's slot is taken whatever key it had).
    pub fn publish(
        &self,
        hash: u64,
        record: u32,
        mut probe: impl FnMut(u32) -> Probe,
    ) -> Published {
        let new = slot(record, self.epoch, tag_of(hash));
        for i in 0..self.window {
            let at = self.at(hash, i);
            let mut s = at.load(SeqCst);
            loop {
                if self.current(s) {
                    match probe(slot_record(s)) {
                        Probe::Match if slot_tag(s) == tag_of(hash) => {
                            return Published::Adopt(slot_record(s));
                        }
                        Probe::Match | Probe::Other => break, // next slot
                        Probe::Dead => {}
                    }
                }
                match at.compare_exchange(s, new, SeqCst, SeqCst) {
                    Ok(_) => return Published::Here,
                    Err(now) => s = now, // lost: look at what is there now
                }
            }
        }
        Published::Full
    }
    /// The flush that wraps the epoch field: every slot empty (with every vCPU stopped).
    pub fn clear(&self) {
        for s in self.slots {
            s.store(0, SeqCst);
        }
    }
}

/// A write to a page, first step: every vCPU's code bit of the page, cleared at once. Before [`bump`].
pub fn clear(mask: &AtomicU64) -> u64 {
    mask.fetch_and(0, SeqCst)
}
/// A write to a page, second step: its generation moves, after [`clear`]. Every block placed from the page under an
/// earlier generation is dead from here on.
pub fn bump(generation: &AtomicU32) {
    generation.fetch_add(1, SeqCst);
}
/// A page's generation as a placer or an adopter reads it: after its bit of the page is set (and, for a placer, no vCPU
/// keeps a writable shadow), before the bytes are read or the record's generation is compared.
pub fn label(generation: &AtomicU32) -> u32 {
    generation.load(SeqCst)
}
/// A block labelled `label` is of the page's generation now.
pub fn live(generation: &AtomicU32, label: u32) -> bool {
    generation.load(SeqCst) == label
}
/// The last step of a placement (after the publication) and of an adoption (after the generations compared equal):
/// the vCPU's own bit of the page (`own`) is still set, so no write cleared it since its mark. False: the block is not
/// used (a placer sets it dead).
///
/// With [`clear`] before [`bump`] this closes the race of a mark against a write (plan section 6): a store to the page
/// after a placer read its bytes needs the mask emptied after the placer's mark, by a `clear` X followed by its `bump`.
/// A label read before that bump is behind (not [`live`]); a label read after it was read after X, and so is this load.
pub fn kept(mask: &AtomicU64, own: u64) -> bool {
    mask.load(SeqCst) & own != 0
}

/// A record's `state` word: [`DEAD`], [`LOCK`], and flags set after filing (`fetch_or`).
pub struct State(pub AtomicU32);
pub const DEAD: u32 = 1;
pub const LOCK: u32 = 2;
impl State {
    /// The lock, if it is free (a linker: a link is optional, and the holder may have been descheduled by the host).
    pub fn try_lock(&self) -> bool {
        self.0.fetch_or(LOCK, SeqCst) & LOCK == 0
    }
    /// The lock (the writer that kills the record).
    pub fn lock(&self) {
        while !self.try_lock() {
            core::hint::spin_loop();
        }
    }
    pub fn unlock(&self) {
        self.0.fetch_and(!LOCK, SeqCst);
    }
    pub fn dead(&self) -> bool {
        self.0.load(SeqCst) & DEAD != 0
    }
}
/// What [`link`] did.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Linked {
    /// The point's word now branches to the target; `record` is on the target's inbound list.
    Made,
    /// Another link holds the point.
    Taken,
    /// The target's lock was held: no link now (the exit enters the resident again).
    Busy,
    /// The target is dead or not live: no link.
    Dead,
}
/// Links one point into a target: claims the point (`out`: 0 to `record`, the link record's number, never 0), then under
/// the target's lock, if the target is not dead and `live()` (its generations are its pages'), calls `write` (the word,
/// its synchronization, and the record's `next` set to the inbound head it is given) and makes the record the head of
/// `inbound`. A claim that makes no link is released.
pub fn link(
    out: &AtomicU32,
    record: u32,
    target: &State,
    inbound: &AtomicU32,
    live: impl FnOnce() -> bool,
    write: impl FnOnce(u32),
) -> Linked {
    if out.compare_exchange(0, record, SeqCst, SeqCst).is_err() {
        return Linked::Taken;
    }
    if !target.try_lock() {
        out.store(0, SeqCst);
        return Linked::Busy;
    }
    let made = !target.dead() && live();
    if made {
        write(inbound.load(SeqCst));
        inbound.store(record, SeqCst);
    } else {
        out.store(0, SeqCst);
    }
    target.unlock();
    if made { Linked::Made } else { Linked::Dead }
}
/// Kills a record (its page was written; the page's generation has moved): under its lock, sets [`DEAD`] and takes its
/// inbound list; `restore` is called with each link record on it (it restores the source's word, clears the source's
/// `out`, and returns the record's `next`). After it no link enters the record and none will be made.
pub fn cut(target: &State, inbound: &AtomicU32, mut restore: impl FnMut(u32) -> u32) {
    target.lock();
    target.0.fetch_or(DEAD, SeqCst);
    let mut r = inbound.swap(0, SeqCst);
    while r != 0 {
        r = restore(r);
    }
    target.unlock();
}

/// The vCPUs (bits) other than `me`, of the first `synced.len()`, that have not passed through their resident since
/// `stamp` (the counter read after a block's code was synchronized): a local link into that block is written only when
/// this is 0. `synced[v]` is all ones while v is in its resident or away, else the counter at its last return to
/// generated code.
pub fn behind(synced: &[AtomicU64], me: usize, stamp: u64) -> u64 {
    let mut bits = 0;
    for (v, s) in synced.iter().enumerate() {
        if v != me && s.load(SeqCst) <= stamp {
            bits |= 1 << v;
        }
    }
    bits
}

/// The stop-the-world flush's words (plan section 8), for at most 64 vCPUs.
pub struct Barrier<'a> {
    /// The epoch asked for (a flush is in progress while it is ahead of `released`).
    pub request: &'a AtomicU64,
    /// The epoch the last finished flush made.
    pub released: &'a AtomicU64,
    /// Per vCPU: the epoch it has made its private state ready for.
    pub ack: &'a [AtomicU64],
    /// Per vCPU: nonzero while it runs no generated code and touches no shared state until it has called [`Barrier::back`].
    pub away: &'a [AtomicU64],
}
impl Barrier<'_> {
    /// Asks for the flush after epoch `e` (the epoch the caller's shared state is of): `true` if the caller is the
    /// requester; `false`: another vCPU is, and the caller takes part as a peer.
    pub fn ask(&self, e: u64) -> bool {
        self.request
            .compare_exchange(e, e + 1, SeqCst, SeqCst)
            .is_ok()
    }
    /// A flush this vCPU has not made ready for: the epoch asked for, if it is beyond `seen`.
    pub fn pending(&self, seen: u64) -> Option<u64> {
        let e = self.request.load(SeqCst);
        (e != seen).then_some(e)
    }
    /// vCPU `v` has emptied its private state and given up its chunks for epoch `e`.
    pub fn acknowledge(&self, v: usize, e: u64) {
        self.ack[v].store(e, SeqCst);
    }
    /// The requester (`me`) may reset the shared state for epoch `e`: every other vCPU has acknowledged it or is away.
    /// (Read after the request's CAS: a vCPU found away sees the request when it comes back, [`Barrier::back`].)
    pub fn stopped(&self, me: usize, e: u64) -> bool {
        (0..self.ack.len())
            .all(|v| v == me || self.ack[v].load(SeqCst) == e || self.away[v].load(SeqCst) != 0)
    }
    /// The requester has reset the shared state.
    pub fn release(&self, e: u64) {
        self.released.store(e, SeqCst);
    }
    /// The flush for epoch `e` is over.
    pub fn over(&self, e: u64) -> bool {
        self.released.load(SeqCst) >= e
    }
    /// Before an exit to the host or a wait in the resident.
    pub fn leave(&self, v: usize) {
        self.away[v].store(1, SeqCst);
    }
    /// After it: the vCPU is no longer away; returns the flush it has to make ready for (and wait out) before it touches
    /// shared state or enters code, if one was asked for meanwhile (`seen`: the epoch its private state is of).
    pub fn back(&self, v: usize, seen: u64) -> Option<u64> {
        self.away[v].store(0, SeqCst);
        self.pending(seen)
    }
}

#[cfg(test)]
mod tests;
