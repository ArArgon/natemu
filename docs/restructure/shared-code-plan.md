# One code copy for all vCPUs (P2): design

Status: design, not built (November 26, 2026), branch `shared-code` from `main` at `be88e684`; independent review in
section 13. It is option (c) of the [cross-vCPU reuse plan](cross-vcpu-reuse-plan.md) ("one code area shared by all vCPUs:
a redesign, not a step"), taken up now with P1 and P3. Line numbers are `main`'s at `be88e684`. Inputs:
`crates/runtime/src/cache.rs` (`link` 2370, `arm` 2245, `disarm` 2288, `written` 2947, `rechecked` 2962, `invalidate` 3003,
`mark` 3577, `drain` 3850), `crates/runtime/src/execution.rs` (`mark` 1892, `flush` 1973, `interrupted` 2581, `stopped`
2718, the I/O window 2047-2130), `crates/abi/src/execution.rs` (the `cache` areas, 281-600), and
[translated-code-layout.md](translated-code-layout.md). Every number marked *estimate* shows its arithmetic; the profile
numbers of section 11 are an experiment's (the brief's Konsole profile), not a bench case's, and chunk 2 replaces them.

P1 (branch `frame-keyed`: exact L2 keyed by frame, a code TLB per vCPU, guarded entries, cross-page links that persist) is
assumed built; its text was not available when this was written, so section 2 lists exactly what P2 needs of it, to be
checked at the rebase. P3 (shadow fault-around) does not touch this plan.

## Recommendation in one paragraph

Put every translated block, its record and the exact L2 in one area that every vCPU maps at the same address, beside a
private head (dispatcher, probes, step slot, a new tail slot) that stays each vCPU's own. A vCPU places blocks into chunks it
takes from the area and publishes each with one compare-and-swap into the shared L2; a peer that looks the block up runs
the same code, with the links already made. Shared code is patched only in the forms Arm allows to change under a running
core (`b`/`nop`/`svc` words), a stop no longer patches code at all (the interrupted block's tail runs from a private copy
whose exits stop), a guest write kills a page's blocks once for everyone by a per-page generation and cuts the links into
them, and nothing is freed except with every vCPU stopped at a block boundary. What a vCPU still owns is what the
hardware gives each CPU: its TLB (the code TLB, L1), its dispatcher, its pending stop. Expected (estimate, section 11):
0.10-0.21 vCPU-s of the 0.95 s Konsole stretch (11-22%), up to 0.35; and one copy of the code instead of one per vCPU.

## 1. What goes wrong today

A vCPU's cache is its own: code area, records, L2, links (`cache.rs` 1-14: "Blocks and L1 are this vCPU's own (its code
area is backed by its own memory), so a patch stops no other vCPU"). Code that moves to another vCPU (a thread migrates, a
second thread of the same program, the kernel on every CPU) is fetched again there: found in the pool or asked of the
host, admitted or re-checked, copied, placed, split into hot and cold, and linked point by point as its exits are first
taken. The brief's profile of a warm Konsole start: in a 0.95 s stretch on one vCPU, `pool` 0.188, `place` 0.035, `link`
0.142 and `patch` 0.026 vCPU-s, 0.391 of 0.95 (41%), and 26-53% of the EL0 samples were of code another vCPU had run less
than a second before. The pool (cross-vCPU reuse plan) removed the host round trip from such a miss; the copy, the
placement and all the linking remain, once per vCPU and again after each vCPU's own capacity flush.

## 2. What P2 needs of P1 (to check at the rebase)

- **R1, block identity.** A block is named without any vCPU's state: (first source frame and page offset, RIP, context),
  the exact L2's key. Its record holds no per-vCPU currency (`checked`, the `GLOBAL`/`LARGE` flags of the last walk, the
  linear chains `lnext`): whether a block is current for a vCPU is that vCPU's code TLB (linear page to frame).
- **R2, no code is patched for a TLB event.** A CR3 load, INVLPG or global flush empties code-TLB and L1 entries (data)
  and patches no word: today's `prune`, `suspend` and `relink` (`cache.rs` 3252-3600) are gone. P2 cannot patch shared
  code for one vCPU's TLB.
- **R3, the entry rule.** A vCPU enters a block only (i) by the resident's `eret` after a lookup, (ii) from L1, (iii) by
  a link from a block on the same linear page all of whose source pages are among the source's, or (iv) by a cross-page
  link through a guard that reads this vCPU's code TLB for every source page of the target (both pages of a crossing
  block). So: *a vCPU executes a block only while its code TLB held every source page of it at the entry.*
- **R4, code-TLB entries are marked.** A code-TLB or L1 entry of vCPU v for frame F is filled only by v's resident after
  it set v's code-page bit of F (`cache::mark`), and is dropped when v drains a post for F. So a vCPU that can enter code
  of F without the resident has its bit set, or a post pending.

If P1 guards less than R3 (iii)-(iv) say, the missing guard is P1's defect as well (a persistent link into a crossing
block whose second page was remapped), and is fixed there.

## 3. The shared area

**Addresses.** The code window keeps its place: `CODE_VA = PRIVATE + 0x1000_0000`, at most 128 MiB (one `b` reaches
everything, `CODE_BYTES_MAX`), write alias at `CODE_WRITE_VA`.

| Part | Where | Backing | Mapped |
| --- | --- | --- | --- |
| private head: step slot, dispatcher and slots, probes, **tail slot** (new, 64 KiB) | `CODE_VA`, the first 2 MiB block | the vCPU's own block, as today | EL0 execute-only; EL1 write alias |
| shared code | `CODE_VA + 2 MiB`, `machine.shared_code_mib` (default 64, at most 126) | one span for the VM | the same, in every vCPU, same address |
| shared records (block records, sites, link records, chunk tables) | `META_VA`, 256 MiB of address space, backed as touched | one span | EL1 read-write, every vCPU |
| shared lookup (L2, page chains, generations, slot contexts, flush words) | a new 2 MiB-aligned span after the global area | one span | EL1 read-write, every vCPU |
| private lookup (Control, L1 and its owner lists, code TLB, summaries, writers map, step and tail records) | `LOOKUP_VA` | own block | as today |

The spans go in the backing after the last vCPU's block, before the pool and guest RAM (the pool's rule, cross-vCPU reuse
plan N7), each with a compile-time range check in `natemu_abi`. The private head is at the same address in every vCPU
already, so a `b` from shared code to a dispatcher slot, the miss or a probe is the same word for every vCPU and lands in
the running vCPU's own head.

**Same address in every vCPU is required, not a convenience.** `ic ivau` invalidates by virtual address, and on a VIPT
instruction cache is only guaranteed for the address given (Arm ARM, the cache maintenance instructions' rules for VIPT
instruction caches: aliases of the location under other addresses need not be invalidated; section number to be pinned
by the review). One vCPU's synchronization (`synchronize_code`, `cache.rs` 2126:
`dc cvau` unless IDC, `dsb`, `ic ivau` unless DIC, `dsb ish`, `isb`) must make the new words visible to every vCPU: `ic
ivau` and `dsb ish` are broadcast over the inner shareable domain, which holds every core a vCPU thread can run on, and the
address is the one every vCPU executes at.

**Chunks.** The code area is cut into 256 KiB chunks (eight 32 KiB hot/cold segments). A vCPU takes its next chunk with a
`fetch_add` on the shared fill word and fills it alone with today's `SegFill` (hot zone and code side per segment,
`cache.rs` 105); records and link records come from 64 KiB chunks of the record span the same way. No lock, no shared
line written per block. A chunk's unused end at a flush is lost: at most 256 KiB a vCPU, 0.4% of 64 MiB each.
The chunk table (one entry per code chunk: owner, its index array of record offsets in code-address order and in
hot-address order, a count published with a release store after the record is complete) replaces the block index:
`block_at(pc)` finds the chunk by division and searches that chunk's arrays as today (`cache.rs` 3500-3570). A reader of a
peer's chunk reads the count (acquire) and only entries below it, which never change.

**Records.** A record is written whole by its placer before publication and is read-only afterwards, except three atomic
fields: `state` (bit `DEAD`, bit `LOCK`), `inbound` (head of the links into it) and `out[k]` (the link out of point k).
`next[2]` (the page chains) is written once, before the block is published.

**Publication by compare-and-swap.** An L2 slot is one `AtomicU64`: {record offset / 8 (32 bits), flush epoch (8),
key tag (24)}; 0 is empty. To publish block B the placer (1) writes and synchronizes the code, (2) writes the record and
the chunk index entry, (3) pushes B on the page chain of each source frame (a CAS on the chain head), (4) probes from the
key's hash and CASes B into the first slot that is empty, of an older epoch, or names a dead record, (5) checks B is
still live (section 6); if not, it sets `DEAD` and uses nothing. A slot value is unique in an epoch (records are never
reused before a flush), so the CAS has no ABA. A lost CAS re-reads the slot: if it now names a live block of the same key,
the placer adopts that one and its own is left dead (space lost until the flush; counted). Duplicates that slip through
(two placers taking different slots of one probe sequence) are both right translations of the same bytes and die
together; lookup returns the first. Nothing needs the key to be unique.
A lookup compares the tag and epoch, then the record's full key, then liveness. The order (code synchronized, then
record, then chain, then slot) makes everything a slot leads to complete: the slot's CAS is the release, the reader's
load the acquire.

**Dispatcher slots.** A block's computed exit is a `b` to its context's dispatcher slot, bound per vCPU today
(`bind_slot`, `cache.rs` 775; `dispatcher_for` gives the miss when the context has no table *on this vCPU now*). Shared
code needs one meaning for slot k: the shared lookup span holds `slot_contexts[128]`, each claimed by CAS from
`NO_CONTEXT` and kept until the flush. Placement bakes the context's slot (the miss once all 127 are taken, as today). What
slot k *does* stays private: each vCPU's head holds `b` to the miss until that vCPU gives the context an L1 table, and is
rewritten in its own memory when tables change hands (`write_slot`), which stops nobody else.

## 4. Link forms that are legal while another core runs the code

The rule (Arm ARM, "Concurrent modification and execution of instructions": B2.2.5 in DDI 0487 issues from D on, B2.6.5 in
the first ARMv8 issue, which is the number the Linux comment at `aarch64_insn_hotpatch_safe` quotes): if one thread of
execution changes an instruction while another executes it, the result is the old or the new instruction's behaviour
only when *both* the instruction before and the instruction after are from the set **`B`, `BL`, `BRK`, `HVC`, `ISB`,
`NOP`, `SMC`, `SVC`** (A64); for any other pair the architecture allows any behaviour achievable at that exception level
(CONSTRAINED UNPREDICTABLE), unless the writer first makes sure no other thread can execute it. No `isb` is needed on
the executing cores for a pair inside the set; the writer still makes the word visible (`ic ivau`, `dsb ish`).

Today's forms against the rule:

| Patch (`cache.rs`) | Before, after | Legal on shared code |
| --- | --- | --- |
| plain link of a split block (`link_at` = the hot copy's exit trampoline, 233; `link_word` 238) | `b` to the cold exit, `b` to the target or `nop` when the target's hot copy follows | yes |
| plain link of a block placed whole (the link point's first word, 2497) | first word of the RIP move (`movz`), `b` | **no** |
| checked link (PIC stage 2, the point's `svc #LINK` word, 2437) | `svc`, `b` | yes |
| unlink (`unlink_word` 2921) | the reverse of each | as above |
| arm, disarm (2245, 2288) | exit words (`movz`, `b`), `brk` (`STOP_WORD`) | the `movz` ones no; and a stop is one vCPU's, so no shared word may carry it at all |
| placement, hot copy, probe returns, relocation of the computed exit (140-193, 2202-2237) | written before publication | not concurrent: no other vCPU can reach the words yet |

So in the shared area:

- **L-b:** a link point reached from a hot copy is linked in its trampoline word: `b` cold-exit becomes `b` target (or
  `nop`). Unchanged from today for split blocks, which are the hot path.
- **L-s:** any other link point (a block placed whole; the cold exit of a split block, reached only by code resumed in
  the cold copy) is linked in its `svc #LINK` word, which becomes `b` target entry; the RIP move before it still runs
  (2-4 words, x0 is dead at the target's entry). Blocks placed whole are those with no exit to split at or malformed for
  the split (translated-code-layout section 4); chunk 5 counts their share of taken links before choosing whether to
  give them a trampoline too.
- The first word of a RIP move is never patched. A link word is restored only to the word it held (`b` cold-exit or
  `svc #LINK`).
- `natemu_abi::shared::patchable(old, new)` is the one predicate (both words in the set); every write to a published
  word goes through one function that halts (`stop::BAD_LINK`) when it is false. Test builds check it; so does release.

**Why a new block's words are visible before anyone branches to them.** A published block's code was written into a chunk
no other vCPU can reach, and synchronized (ending in `dsb ish`) before the slot's CAS. A peer reaches it by `eret` (a
context synchronization event) or through a link word patched after the CAS: a core that fetched the patched `b` fetched
it after the target's invalidation completed on every core, so what it fetches at the target is the new code. Words of
the last epoch at the same address cannot be in flight: the flush that ended that epoch had every vCPU in its resident,
and each returns to code by `eret`.

**Who may patch a link point.** Point k of source S is claimed by `out[k]`: a linker CASes it from 0 to its new link
record, and only the claimant writes the word. Then, under the target's `LOCK` (a spin bit in its `state`; held for a
few stores): if the target is live (section 6), write the word, synchronize it, push the record on the target's `inbound`
list; otherwise release the claim. Links are never undone for capacity or TLB events (R2); a link record lives until its
target dies or the flush. Records full is a capacity flush (section 8).

## 5. Stops without patching code

A doorbell (a peer's kick, a timer, the host) interrupts a block mid-way; the vCPU must reach the next instruction boundary
the resident can bank, which is the block's next exit, and stop there. Today `interrupted` (`execution.rs` 2581) stops at
once at a block's first word and otherwise arms: every exit word of the block becomes `STOP_WORD` (`cache::arm`), the block
resumes, traps at an exit, and `disarm` restores the words at the next resident entry: two patch-and-synchronize rounds on
words that, shared, every other vCPU would trap on too.

**Chosen: the private tail.** At a doorbell inside block B at native offset o (from `native_offset`, which already maps
a hot-copy PC to the code's offset), the resident copies B's code (its whole cold copy, `code_size` bytes, at most 32
KiB, about 260 bytes on average) into the tail slot of its private head, rewriting on the way:

- every exit's first word (each link point, and the computed exit's `b`): `STOP_WORD`;
- every other word that names an address outside the copy, by `natemu_abi::execution::moved_word` (the hot copy's own
  re-encoder, `cache.rs` 135): the split stubs' `b` to a probe (re-encoded from the new address; the head is in reach),
  the run-end return and the probe returns that the placement pointed into the hot copy (pointed at the same offset of
  the tail instead);
- nothing else: branches, `adr` and literal loads inside the block are relative and move with it.

It synchronizes the tail (its own memory; one round) and resumes at tail + o with the interrupted registers. A register
holding a return address into B (x0 inside a probe thunk: the interrupted PC is in the head, not in B) is moved to the
tail too; a PC in the dispatcher is a boundary already (as today). The tail has a record in the private lookup area, as
the step block has (`STEP_RECORD`): B's record with `code` = the tail slot, no hot copy, flag `TAIL`, and B's sites read
from B's record (the offsets are the same). So an abort in the tail finds its site, resumes in the tail, and a stop word
there is taken by `stopped` (`execution.rs` 2718) with the link point's target as RIP exactly as today; a second doorbell
in the tail merges (`s.merged`). Nothing is restored afterwards: the next stop overwrites the slot.

- Cost: one copy and one synchronization per armed stop, against two rounds today (`patch` 0.026 vCPU-s of the
  stretch); none on any path that takes no stop; no change to fexc, admission or the disk cache's keys.
- Soundness: the tail is B's admitted code with exits replaced by a trap and out-of-block branches re-encoded by the rule
  the hot copy already uses; it runs the same instructions on the same state from o to the first exit. Blocks only branch
  forward and no branch enters a link point after its first word (admission; `arm`'s own argument), so it ends at an exit
  or enters the resident. B dying meanwhile changes nothing: the tail is a copy, and it stops at B's next exit like any
  block already running when its page is written.
- A word `moved_word` has no form for: the stop falls back to the software step the resident already has for watched
  accesses (`execution.rs` 2382-2390, `fp::EC_STEP`), stepping until the PC is an exit word; counted, expected 0, and a
  unit test runs the tail encoder over the admission corpus (`rust-admission`) to show which forms occur.

**The alternative: a flag polled at block entry.** fexc emits, after each unit's entry words, `ldrb w16, [x28, #stop]`;
`cbnz w16, 1f` with a stub that enters the resident; the doorbell sets the flag in the vCPU's guest-state page and
resumes, and the next block entry stops (a REP string's self-link included, which gives its between-iterations stop for
free). `arm`, `disarm`, `STOP_WORD` and the tail all go. Cost (*estimate*): 8 bytes on about 261 code bytes a block
(3%), on the hot stream; one first-level-cache load and a never-taken branch at every block entry, 2 instructions on the
20-60 of a typical block, so 1-3% of translated-code time before any effect of the denser stream; a scratch register at
entry that the block must not need; a change to the FEX fork, an admission rule for the two words, the hot/cold split, the
step unit, and every disk-cache and pool key (`TRANSLATION_ARGS`). It is the simpler mechanism and the costlier one, on
every block for an event that is rare per block. If P1's guard already loads a word of the vCPU's own at every entry,
the poll folds into that load for nothing and becomes the better choice; that is checked at the rebase (section 2).
Chunk 4 builds the tail on today's private areas, where it is an A/B of its own.

## 6. Guest writes to translated code

**Shared state per guest-physical page** (global area and shared lookup span):

- the code-page mask (as today, one word of vCPU bits): bit v now means *v may hold private references to code of this
  page* (code-TLB and L1 entries, a PC, a tail) and, as today, any bit set keeps every shadow of the page read-only
  (`translated`, `cache.rs` 3609);
- `gen[page]`, a new `AtomicU32`: the page's code generation. A record keeps the generations of its source pages as its
  placer read them. **A block is live iff `DEAD` is clear and each of its generations equals its page's now.**
- the page chain head (`PAGE_BLOCKS`, now shared): the blocks placed from the page.

**Mark before read, in shared state.** To translate from frame F, or to adopt a block of F it found in L2, vCPU v:

1. sets its bit of F and makes sure no vCPU keeps a writable shadow of F: today's `mark` (`execution.rs` 1892, the one
   synchronous shootdown), unchanged, skipped when its bit is already set;
2. loads `gen[F]` (SeqCst), after the mark;
3. reads the guest bytes (translation) or compares the record's generations with those just read (adoption).

**The write.** Every path that clears code bits today bumps the generation first. `written(F)` (a write faulted on a
read-only shadow, or the walker's A/D write, `cache.rs` 2947) becomes:

1. `gen[F] += 1` (SeqCst);
2. `bits = mask[F].fetch_and(0)`;
3. for each peer in `bits`: post F to its record and kick it (`post`, 2975, unchanged);
4. take F's chain (`head.swap(0)`); for each block on it, under its `LOCK`: set `DEAD`, and for each record on its
   `inbound` list restore the source's link word (a legal pair, section 4), then clear the source's `out[k]`; one batched
   synchronization for the words restored;
5. drop its own code-TLB and L1 entries of F; then the write goes ahead as today.

`rechecked` (a write through the RAM alias, 2962) does the same after its write when any peer bit is set. A peer's drain
(`drain`, 3850) of a posted page drops that peer's code-TLB and L1 entries of the page: data only, no code, no clearing of
bits (the writer cleared them all).

**Why this is sound.**

- *No live block has stale bytes.* A placer's bit was set and the shadows shot down before it read `gen` and then the
  bytes. Any store to F after that goes through `written` or `rechecked` (the bit keeps every shadow read-only; a
  writable install sets its writable bit before it reads the marks, as today), and both bump `gen[F]`; the block then is
  not live. A store before the placer's shootdown completed is in the bytes it read. Between a RAM-alias store and
  `rechecked`'s bump a peer can still look the old block up: that is today's window between a store and the peer's kick,
  and is inside the writing instruction.
- *Mark against write (the Dekker pair).* v: `fetch_or` its bit, then load `gen`. Writer: bump `gen`, then `fetch_and`
  the bits. All SeqCst: either the writer's `fetch_and` sees v's bit (v is posted and kicked) or v's load sees the new
  generation (v adopts nothing, or its translation is of the new generation and, by the first item, of bytes no older
  than that). The mask is never empty while a live block of F exists: bits are cleared only by steps 2 and by a flush,
  each of which ends every block of F.
- *No link enters a dead block from live code.* A link into B is made under B's lock after a liveness check, and step 4
  takes the lock, sets `DEAD` and restores every inbound word: a linker either finished before (its word is restored) or
  sees B dead. B is on its pages' chains before its L2 slot is published, so a block anyone could have linked to is on
  the chain the writer takes; a block pushed after the `swap` carries the old generation, is never live, is linked by
  nobody, and is found in L2 by nobody. Links *out* of a dead block stay: they lead to live code from code that is about
  to end.
- *Who can still be inside dead code.* A vCPU in a block of F, or holding a code-TLB or L1 entry of F, has its bit of F
  or a post pending (R3, R4), so step 3 kicks it: it stops at its block's next exit (section 5), drains, and its private
  entries of F go. The inbound list holds every link, same-page ones too, so after step 4 dead blocks do not link to
  each other either; a vCPU that entered before the cut leaves at the next restored exit or at its stop.
- *The writer itself* drops its own entries and finds every block of F dead before its store completes, as today.

**Against x86's rules.** SDM Vol.3 "Handling Self- and Cross-Modifying Code" (9.1.3; 8.1.3 in older issues): a write to
code a processor has prefetched is seen by that processor (the write's linear address is checked against the
instructions in flight), and a processor modifying code *another* processor is executing must itself keep that
processor from executing it (the SDM's protocol: the others wait on a flag, then serialize); otherwise the other
processor may run the old or the new instructions for an unspecified time. natemu's rule is the same as before P2: the
writing vCPU never runs a translation of the old bytes after its store (step 5, and its current block is ended by the
existing code-write path); a peer runs old code at most to the end of the block it is in when the kick arrives, which
real hardware allows for unsynchronized cross-modifying code, and a guest that follows the SDM's protocol (or Linux's
`text_poke_bp`: a breakpoint byte first, then `on_each_cpu` to synchronize) gets its interrupt at that block boundary. What
changes is who does the work: one vCPU kills the page's blocks once, where today each holder cut its own copy.

## 7. What stays per vCPU

| Per vCPU | Why |
| --- | --- |
| the code TLB and L1 tables (P1), their dispatcher slots' contents | a CPU's TLB: which linear pages map to which frames is each vCPU's own CR3 and flush history |
| the private head: dispatcher, probes, the step slot and its record, the tail slot and its record | per-vCPU code that may be rewritten without stopping peers |
| the pending stop (`stop_wanted`), events, the invalidation record, the doorbell | an interrupt is one CPU's |
| code-page and writable bits (its bit), summaries, the writers map, shadows | which pages it may reference or write |
| staging, the host channel, `Control`'s counters, PC hints | one writer each; counters summed by the host |
| the chunks it is filling | allocation without a lock |

Shared: code, hot copies, records and sites, L2, page chains, generations, link words and link records, slot numbering,
system-instruction decodes (records without code), the reuse hints and the PIC instances if P1 keeps them (they hold no
vCPU's value: an instance's page base is read through x28). The pool stays: it serves the same bytes at *another* frame
(configure's relinked programs), which exact L2 does not; its hits at the same frame move to L2.

## 8. Freeing only with the world stopped

Nothing in the shared area is reused while any vCPU can hold a pointer into it: a dead block's code, record and L2 slot
stay until a flush, so a vCPU in a dead block, its abort handler's `block_at`, a tail's origin record and a peer's stale L1
entry all still name intact memory. Space is recovered only by the capacity flush, VM-wide, modelled on the I/O window's
request/acknowledge/quiescent words (`execution.rs` 2047-2130):

1. The vCPU that finds a chunk, the record span, the link records or half of L2 exhausted is at a block boundary (it is
   placing). It CASes `flush.request` from e to e + 1; a loser takes part as a peer.
2. It posts `FLUSH` to every other vCPU and kicks it, then waits, serving shadow-drop requests meanwhile (`take_shadows`,
   as a split-lock wait does), until each peer p has `flush.ack[p] == e + 1` or `flush.away[p] != 0`.
3. A peer stops at its next block boundary (section 5), and in `flush`: empties its code TLB, L1, slots, PC hints and
   tail, clears its own code-page bits by its summary (`clear_own`), moves `s.generation` (every resident path that holds
   a block pointer across a drain already re-checks it), stores its `ack`, and waits for `flush.released == e + 1`.
4. With every peer acknowledged or away, the requester resets the fill words, the chain heads it finds through the code
   summaries, the slot contexts, and bumps the L2 epoch (slots of an older epoch are empty: no 32 MiB clear, which
   `reset` does per vCPU today, `cache.rs` 446); then `released = e + 1`.
5. **Away.** A vCPU leaving for the host (any exit: a compile, a device, HLT) stores `away = 1` before and, on return,
   `away = 0`, a SeqCst fence, then loads `flush.request`; if it moved, it does step 3 before it touches any shared
   state or enters code. The requester reads `away` after publishing the request, so either it sees the peer away
   (and the peer sees the request when it returns) or the peer acknowledges. A vCPU stopped for good stays away.

Generations are not reset (a block's generation can only match by 2^32 bumps of one page inside one epoch, and each bump
needs a translation of the page first, which the area cannot hold). Host-side invalidations (`FLUSH` from a host write
window) become a request of this flush made inside the window, where every resident is already parked.

Sizing (*estimate*): today 16 MiB of code and its records per vCPU, each flushed on its own; 64 MiB shared holds what four
vCPUs hold now if nothing were common, and more by whatever is. Flush frequency is counted in chunk 2 and 7.

## 9. Tests and mutations

Unit (host threads, `natemu_abi::shared`, family `unit`): the chunk allocator (no two takers overlap); L2 publication
under contention (every published key found, lost CAS adopts, duplicates both live, dead and old-epoch slots reused, no
torn record seen: a checksum in the test build); the mark/write pair as a model (threads marking and adopting against
threads bumping: no adopted block whose bytes differ from the page's); link/cut under the record lock (after a cut no
source word names the dead target; a late linker never links); the flush barrier with away/return races (no thread
touches the area between release and its own reset); `patchable` over every word pair the resident writes; the tail
encoder over the admission corpus.

System (new cases in family `system`, natemu only, 2 and 4 vCPUs, both block sizes, the `pool-*` programs' bodies):

- `shared-peer`: CPU 0 runs a page, CPU 1 runs it: no host request, no pool hit, no placement and no link on CPU 1.
- `shared-smc`: CPU 1 rewrites a page CPU 0 is looping in; then CPU 2 runs it: new bytes' effects everywhere; with the
  write racing CPU 2's adoption after its mark (`pool-race`'s handshake).
- `shared-xmod`: the SDM's cross-modifying protocol and an unsynchronized writer against a two-block loop on one page
  (dead blocks linked to each other): the looping CPU leaves within one kick.
- `shared-stop`: interrupts and kicks at every native offset of a block with a probing split stub, a run test and a REP
  string (the tail's forms); the stop's RIP and state equal the armed stop's of the baseline.
- `shared-link`: two CPUs taking the same unlinked exit at once; a link made by one is taken by the other without a
  resident entry; a block placed whole links in its `svc` word.
- `shared-flush`: a 2 MiB area so flushes are constant, with one CPU halted, one in a long device exit and one in a
  compile at the request: all values right, no stale entry used after release.
- `shared-ctx`: the 128th context (slots exhausted) and a table changing hands on one CPU while another runs the context.
- the standing SMP suites (`smp`, hackbench, the split-lock and writable-drop cases) and a `--check-reuse` boot.

Mutations, each red in the named test: no generation bump in `written` (`shared-smc`); bits cleared before the bump
(the unit model, `shared-smc` race); no inbound cut (`shared-xmod`: a live block enters the dead one after its page is
translated again); chain push after the slot (unit); liveness not re-checked after publication (unit, `shared-smc` race);
a `movz` word linked (`patchable`, `shared-link`); a tail exit left unpatched (`shared-stop`: a stop lost); the tail's
probe return left in the hot copy (`shared-stop`); `away` not re-checked on return (`shared-flush`); a slot context
bound per vCPU (`shared-ctx`); a chunk index count published before the record (unit).

## 10. What it does not fix

First-ever translations (fexc, admission), the pool's hits at other frames, each vCPU's own code-TLB and L1 fills after
its CR3 loads (P1), shadow faults (P3), and the adoption itself: one L2 probe, two shared loads and, the first time on a
page, a mark.

## 11. Expected gain (estimates)

The stretch: `pool` 0.188 + `place` 0.035 + `link` 0.142 + `patch` 0.026 = 0.391 vCPU-s of 0.95 (experiment: the brief's
warm Konsole profile, one vCPU).

- A block a peer has live is adopted instead of fetched from the pool, placed and linked. The share of this work that is
  of peers' code is not measured; the samples bound it: 26-53% of the samples were of code another vCPU ran within 1 s.
  If the fetch, place and link work is spread as the samples are: (0.188 + 0.035 + 0.142) × (0.26..0.53) = **0.095-0.19
  vCPU-s**, 10-20% of the stretch. In a warm stretch the work is first-touch work, which falls on moved code more than
  samples do, so the upper bound is all of it less the adoption cost: 0.365 × 0.9 = 0.33.
- Stops: one synchronization instead of two: about half of `patch`, 0.013.
- Together **0.10-0.21 vCPU-s (11-22%)**, at most 0.35 (36%).
- Costs added: a `svc`-word link's RIP move on blocks placed whole (chunk 5 counts them); the record lock on each link
  (uncontended, tens of ns against `link`'s microseconds); shared lines for L2 and generations (read-mostly).
- Memory: one code area and record arena instead of N.

Chunk 2 replaces the spread assumption with a count (placements whose key a peer holds live, and the time spent on
them), on the M4 with the desktop bench case.

## 12. Chunks, in build order

Each is testable alone; 4 and 5 are useful without the rest.

1. **`natemu_abi::shared` (abi only; no P1 file).** The slot word and probe, the chunk allocator, generations and the
   mark/write order, the record `state` lock and inbound list, the flush words with away, `patchable`. Pure code on
   atomics with the unit tests and mutations of section 9. New file `crates/abi/src/shared.rs` and one line in `lib.rs`.
2. **Counting (resident, on `frame-keyed`).** A direct-mapped census in the global area (key hash, vCPU bits): at each
   placement, was the key live on a peer; ticks of the fetch, placement and links of those. Gate: at least a third of
   section 11's low estimate on the desktop case, else P2 stops here and the tail (chunk 4) is judged alone.
3. **Layout.** The spans, their mappings in every vCPU and both shadow spaces, the tail slot, range checks; unused. Test:
   a word written through one vCPU's alias is executed by another (a K1 program).
4. **Stops by the private tail,** on the private areas: `arm`/`disarm` and `armed_words` removed. `shared-stop`; A/B.
5. **Legal link forms and VM-wide slot numbers,** still private: links only as L-b and L-s through the one patch function.
   Counts L-s links taken; A/B (the cost of the form alone).
6. **The VM-wide flush barrier,** driving today's per-vCPU flushes together. `shared-flush`.
7. **The switch** (`machine.shared_code`, off by default): placement into chunks, publication, adoption, generations and the
   writer's cut, shared links. Every system test and mutation of section 9.
8. **Measurement and default.** One A/B on the M4 (desktop case, hackbench, the build), `docs/benchmarks.md`, the gate;
   then the per-vCPU path is deleted.

Rebase points onto `frame-keyed`: chunk 1 none. Chunks 4-7 edit `cache.rs` (`arm`, `link`, `written`, `invalidate`,
`file`, `reset`, `block_at`) and `execution.rs` (`interrupted`, `stopped`, `flush`, `mark`), all of which P1 rewrites: they
start from P1's head, not from `main`.

## 13. Review

(Independent review pending; findings and their answers go here.)

## Questions for the owner

1. The private tail or the entry poll, if P1's guard does not already load a per-vCPU word at every entry?
2. The shared area's default size (64 MiB proposed) and whether `machine.code_mib` keeps its meaning.
