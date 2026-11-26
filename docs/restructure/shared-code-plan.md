# One code copy for all vCPUs (P2): design

Status: design, not built (November 26, 2026), branch `shared-code` from `main` at `be88e684`; accepted with fixes by an
independent review (section 13; six blocking findings, all adopted in the text). It is option (c) of the
[cross-vCPU reuse plan](cross-vcpu-reuse-plan.md) ("one code area shared by all vCPUs: a redesign, not a step"), taken up
now with P1 and P3. Line numbers are `main`'s at `be88e684`. Inputs: `crates/runtime/src/cache.rs` (`link` 2370, `arm` 2245,
`disarm` 2288, `written` 2947, `rechecked` 2962, `invalidate` 3003, `mark` 3577, `drain` 3850),
`crates/runtime/src/execution.rs` (`kept` 631, `mark` 1892, `flush` 1973, `interrupted` 2581, `stopped` 2718, the I/O window
2047-2130), `crates/abi/src/execution.rs` (the `cache` areas, 281-600), and
[translated-code-layout.md](translated-code-layout.md). Every number marked *estimate* shows its arithmetic; the evidence of
sections 1 and 11 is experiments' (the Konsole profile; the counting boot on the M4, scratch branch `desktop-counting` at
`8d2ed580`), not bench cases', and chunk 8's A/B is what measures P2.

**P2 depends on one thing of P1: the exact frame-keyed L2** (P1's first step; section 2). It does not need P1's code TLB,
guarded entries or persistent cross-page links: the counting boot found revalidation and instance misses small (0.09-0.11
vCPU-s), and section 2 says how P2 stands without them and what it gains when they land. P3 (shadow fault-around) does
not touch this plan.

## Recommendation in one paragraph

Put every translated block, its record and the exact L2 in one area that every vCPU maps at the same address, beside a
private head (dispatcher, probes, step slot, a new tail slot) that stays each vCPU's own. A vCPU places blocks into chunks it
takes from the area and publishes each with one compare-and-swap into the shared L2; a peer that looks the block up runs
the same code, with the links already made. Shared code is patched only in the forms Arm allows to change under a running
core (`b`/`nop`/`svc` words), a stop no longer patches code at all (the interrupted block's tail runs from a private copy
whose exits stop), a guest write kills a page's blocks once for everyone by a per-page generation and cuts the links into
them, and nothing is freed except with every vCPU stopped at a block boundary. Edges inside a guest page are the same
for every vCPU and process, so a link made there by one vCPU's linker serves all; only transfers between pages go
through per-vCPU state. Linking stays lazy (section 4a). What a vCPU still owns is what the
hardware gives each CPU: its TLB (L1, and P1's code TLB when it lands), its dispatcher, its pending stop. Expected
(section 11): of warm Konsole's 0.55 vCPU-s in pool and host requests, the 0.33 spent on blocks a peer holds live
(experiment, counting boot), less about a tenth for the adoptions, and the linking of those blocks; fewer capacity flushes;
and one copy of the code instead of one per vCPU.

## 1. What goes wrong today

A vCPU's cache is its own: code area, records, L2, links (`cache.rs` 1-14: "Blocks and L1 are this vCPU's own (its code
area is backed by its own memory), so a patch stops no other vCPU"). Code that moves to another vCPU (a thread migrates, a
second thread of the same program, the kernel on every CPU) is fetched again there: found in the pool or asked of the
host, admitted or re-checked, copied, placed, split into hot and cold, and linked point by point as its exits are first
taken. The brief's profile of a warm Konsole start: in a 0.95 s stretch on one vCPU, `pool` 0.188, `place` 0.035, `link`
0.142 and `patch` 0.026 vCPU-s, 0.391 of 0.95 (41%), and 26-53% of the EL0 samples were of code another vCPU had run less
than a second before. The pool (cross-vCPU reuse plan) removed the host round trip from such a miss; the copy, the
placement and all the linking remain, once per vCPU and again after each vCPU's own capacity flush.

The counting boot (experiment: Mac mini M4, scratch branch `desktop-counting` at `8d2ed580`, runs `c244` at 4 vCPUs and
`772b` at 1) classed every pool and host request by why the block was not in the asking vCPU's cache:

| Class | Warm Konsole (4 vCPUs) | Warm Dolphin (4 vCPUs) | Who fixes it |
| --- | --- | --- | --- |
| (a) a peer vCPU holds the block live | 71% of requests, 59% of their time: 0.33 of 0.55 vCPU-s | 41% of requests | P2 |
| (b) the asking vCPU had it and flushed it | | (a) + (b) = 65% | P2 in part: one area for all flushes less often than N small ones |
| (c) the lossy hint table lost it | 21-28% | 21-28% | P1 step 1, the exact frame-keyed L2 |

On 1 vCPU class (a) turns into (b) almost one for one: the same blocks are asked for again, after a capacity flush instead
of after a move. So the cost is "this vCPU does not have a block that exists", and the flush rate is part of it.

## 2. What P2 depends on: the exact frame-keyed L2

- **R1, block identity (P1 step 1).** A block is named without any vCPU's state: L2 is exact and keyed by (first source
  frame and page offset, RIP, context). A lookup first finds the frame RIP is fetched from on this vCPU now (the fetch
  walk, or the fast miss path's page record), so an L2 hit is current for the asking vCPU by construction; a crossing
  block's second frame is checked against that vCPU's walk of the next page before it is used. The shared L2 *is* that
  table, published by CAS instead of written by one owner (section 3).

That is all. What P1's later steps would have given, P2 arranges itself with what exists today:

- **No per-vCPU currency in a record.** `Block::checked` (the TLB epoch of its last walk), the `GLOBAL` and `LARGE` flags of
  that walk and the linear chains (`lnext`) are one vCPU's view. With R1 the lookup proves currency, so `checked` goes; what
  a TLB event must find is *this vCPU's L1 entries* (the only place a vCPU caches "current"), and it finds them through the
  private L1 owner lists (`L1_OWNERS`, `L1_LISTS`), whose owner words take the two flags and the linear page. Chunk 6.
- **No shared word is patched for a TLB event.** Today cross-page links are undone at a CR3 load or flush and made again
  (`prune`, `suspend`, `relink`, `cache.rs` 3252-3600): one vCPU's TLB event patching code. In the shared area a link is
  one of two kinds, both independent of any vCPU's TLB:
  - *local* (today's `local`, `cache.rs` 2684: every linear page of the target is a page of the source from the same
    frame): a direct branch, valid for every vCPU that is validly in the source;
  - *checked* (today's PIC stage 2 form, `cache.rs` 2437): any other link is a `b` to the source context's dispatcher
    slot with the target RIP in x0, which probes the running vCPU's own L1. Currency is that vCPU's data, emptied by its
    own TLB events as today.
  Cost: a cross-page transfer that is a direct branch today pays the L1 probe, about 9 ns by the layout page's
  measurement of a dispatched return against a linked jump (section 7 there); chunk 4 counts those transfers and A/Bs the
  form on the private areas before anything is shared. In exchange the whole relink machinery and its `tlb` bucket work
  go. **When P1's guarded entries land, a checked link becomes a direct branch to the target's guard**, and the 9 ns go
  too; nothing else in this plan changes.
- **The entry rule.** A vCPU enters a block only (i) by its resident's `eret` after a lookup, (ii) from its own L1, or
  (iii) by a local link. L1 entries of vCPU v for a block on frame F are filled only by v's resident after it set v's
  code-page bit of every source frame (`cache::mark`), and are emptied when v drains a post for F. So *a vCPU that can enter
  code of F without its resident has its bit of F set, or a post for F pending* (used in section 6).
- PIC translations and their instances keep their forms (local or checked); they hold no vCPU's value (an instance's
  page base is read through x28). If P1 removes them, less to share.

## 3. The shared area

**Addresses.** The code window keeps its place: `CODE_VA = PRIVATE + 0x1000_0000`, at most 128 MiB (one `b` reaches
everything, `CODE_BYTES_MAX`), write alias at `CODE_WRITE_VA`.

| Part | Where | Backing | Mapped |
| --- | --- | --- | --- |
| private head: step slot, dispatcher and slots, probes, **tail slot** (new, 64 KiB) | `CODE_VA`, the first 2 MiB block | the vCPU's own block, as today | EL0 execute-only; EL1 write alias |
| shared code | `CODE_VA + 2 MiB`, `machine.shared_code_mib` (default 64, at most 126) | one span for the VM | the same, in every vCPU, same address |
| shared records (block records, sites, link records, chunk tables) | `META_VA`, 256 MiB of address space, backed as touched | one span | EL1 read-write, every vCPU |
| shared lookup (L2, page chains, generations, slot contexts, flush words) | a new 2 MiB-aligned span after the global area | one span | EL1 read-write, every vCPU |
| private lookup (Control, L1 and its owner lists, summaries, writers map, step and tail records) | `LOOKUP_VA` | own block | as today |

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
fields: `state` (bits `DEAD` and `LOCK`, and the flags written after filing today: `INBOUND`, `LOCAL_INBOUND` at
`cache.rs` 2512, `UNSHAREABLE` at 1350 and 1396, set with `fetch_or`), `inbound` (head of the links into it) and `out[k]`
(the link out of point k). `next[2]` (the page chains) is written once, before the block is published. It also holds the
generations of its source pages (section 6) and the stamp of its synchronization (section 4).

**Publication by compare-and-swap.** An L2 slot is one `AtomicU64`: {record offset / 8 (25 bits: 256 MiB), flush epoch
(15 bits), key tag (24 bits)}; 0 is empty. (The epoch field wraps after 32,768 flushes; the flush that wraps it clears
L2, so a slot of an old epoch never reads as current.) To publish block B the placer (1) writes and synchronizes the code, (2) writes the record and
the chunk index entry, (3) pushes B on the page chain of each source frame (a CAS on the chain head), (4) probes from the
key's hash and CASes B into the first slot that is empty, of another epoch, or names a dead record, (5) checks its own
code-page bits of B's source frames are still set (section 6); if not, it sets `DEAD`, uses nothing and steps the
instruction from fresh bytes, as `kept` does today (`execution.rs` 631). A slot value is unique in an epoch (records are never
reused before a flush), so the CAS has no ABA. A lost CAS re-reads the slot: if it now names a live block of the same key,
the placer adopts that one and its own is left dead (space lost until the flush; counted). Duplicates that slip through
(two placers taking different slots of one probe sequence) are both right translations of the same bytes and die
together; lookup returns the first. Nothing needs the key to be unique.
A lookup probes until an empty or other-epoch slot, compares the tag and epoch, then the record's full key, then
liveness. Replacing a dead slot cannot hide a live key: a live block's slot is never replaced, and every slot before it
in its probe sequence stays non-empty for the epoch (slots only go from empty to full, or from one record to another). The order (code synchronized, then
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

So in the shared area (the two kinds of link are section 2's):

- **L-b:** a *local* link from a point reached from a hot copy is made in its trampoline word: `b` cold-exit becomes `b`
  target (or `nop`). Unchanged from today for split blocks, which are the hot path.
- **L-s:** every other link is made in the point's `svc #LINK` word, after the RIP move (2-4 words, which still run): a
  local link out of a block placed whole, or out of a split block's cold exit (reached only by code resumed in the cold
  copy), becomes `b` target entry (x0 is dead there); a *checked* link becomes `b` to the context's dispatcher slot, which
  needs x0. Blocks placed whole are those with no exit to split at or malformed for the split (translated-code-layout
  section 4); chunk 4 counts their share of taken links before choosing whether to give them a trampoline too.
- The first word of a RIP move is never patched. A link word is restored only to the word it held (`b` cold-exit or
  `svc #LINK`).
- `natemu_abi::shared::patchable(old, new)` is the one predicate (both words in the set); every write to a published
  word goes through one function that halts (`stop::BAD_LINK`) when it is false. Test builds check it; so does release.

**When a peer may be sent into new words (review finding B2).** A published block's code was written into a chunk no
other vCPU can reach, and synchronized (ending in `dsb ish`) before the slot's CAS. That clears every core's instruction
cache of the old words, but the architecture promises another core the new instructions only after that core has had a
context synchronization event: words it fetched before the invalidation may still be in its pipeline. (Linux's arm64
`flush_icache_range` therefore follows the invalidation with `kick_all_cpus_sync()`, an interrupt on every CPU, except
for the hot-patchable set.) Three of the four ways into a block give the entering vCPU such an event after the block's
synchronization: its resident's `eret`; its own L1, which its resident filled before an `eret`; a checked link, which
goes through its L1. The fourth, a local link's direct branch, does not: a peer running the source could follow a freshly
patched `b` into words it has never been synchronized for. So:

- every vCPU keeps `synced[v]` in the shared lookup span: all ones while it is in its resident (stored at each entry
  from generated code), the counter (`cntvct_el0`) at its `eret` back to generated code otherwise;
- a block keeps `stamp`, the counter read after its code's synchronization completed;
- **a local link into T is written only when `synced[p] > T.stamp` for every other vCPU p** (a vCPU in its resident, or
  away, passes: it will `eret` before it runs anything). Otherwise the linker enters T by `eret` without patching, and the
  point links at a later trip. After 8 refusals of one point the linker kicks the peers still behind: an interrupt is
  the event.

Cost: two stores to a line of its own per resident trip; links into blocks placed microseconds ago are sometimes made
one trip later (counted in chunk 7: refusals, and the kicks they cause). Words of the last epoch at a reused address are
covered by the same rule (and every vCPU passed through its resident at the flush).

**Who may patch a link point.** Point k of source S is claimed by `out[k]`: a linker CASes it from 0 to its new link
record, and only the claimant writes the word. Then, under the target's `LOCK` (a spin bit in its `state`; held for a
few stores): if the target is live (section 6), write the word, synchronize it, push the record on the target's `inbound`
list; otherwise release the claim. A linker only *tries* the lock and makes no link when it is held (a link is optional,
and a holder, though it runs with interrupts masked, `execution.rs` 2575, can be descheduled by the host); only the
writer of section 6 waits for it. A checked link names no target block (its word is `b` slot) and takes no lock: the
claim alone. Links are never undone for capacity or TLB events (section 2); a link record lives until its target dies or
the flush. Records full is a capacity flush (section 8).

**The lazy link, in one place** (what the linker does at an `svc #LINK` trip in shared code):

1. *Cold path, under a lock:* claim the point (`out[k]`: CAS from 0 to the new link record), try the target record's
   lock (a bit of its `state` word; a striped table by page would do the same job, the record's own word costs no
   memory and is finer), check the target is live, push the link record on the target's inbound list.
2. *The code word, with no lock:* one aligned 32-bit store, by the claimant alone, between two legal forms (`patchable`:
   L-b or L-s), then the instruction-cache maintenance for that word (`dc cvau` unless IDC, `dsb`, `ic ivau` unless DIC,
   `dsb ish`, `isb`). Peers running the source see the old word or the new one.
3. *For a local (direct) link only:* not before every peer has passed its resident since the target's stamp (`synced`).
4. Undone only by the writer that kills the target (section 6): the same lock, the word restored by one store to the
   word it held, one batched synchronization.

**Instruction breakpoints are one vCPU's and links are everyone's** (second review). Today arming DR7 flushes the arming
vCPU's cache and its linker refuses a target at a breakpoint address (`execution.rs` 793), so its blocks reach `find`,
which delivers the #DB. A link made by a peer would carry the armed vCPU past its breakpoint. So the shared lookup span
holds a count of vCPUs with an enabled instruction breakpoint: arming one (0 to 1 on that vCPU) is a VM-wide flush, and
while the count is not 0 no local link is made by anyone (every in-page exit enters the resident, as on the armed vCPU
today). Debugging speed, by design.

## 4a. In-page edges: certain, linked lazily (eager linking evaluated and set aside)

The owner's direction (November 26): an edge between two blocks of the same guest page holds for every vCPU and every
process that runs the source; only lookup and branching *between* pages are per vCPU (now the dispatcher's L1; later
P1's guard). In the shared area that is section 2's local link: made once, by whichever vCPU first takes the exit, and
there for all. Linking them *eagerly*, at placement, was drafted here and reviewed (Opus, second review); the owner then
said lazy linking is fine, so it is off the critical path. What the review found, kept for whoever builds it:

- The claim "a link made at placement is the same link made lazily" was wrong in four places. The lazy linker and `find`
  refuse things placement does not know: a system-instruction record as target (its `code` is the fill point: a link
  would branch into the next block placed; `cache.rs` 1942), targets at an instruction breakpoint and an STI-first
  block's self-link (`execution.rs` 793-798), points already holding a checked link (`Link::Bad` would halt), and
  anything before `kept` and the reuse check have passed (`execution.rs` 355-407; the check compares the copy word for
  word). An eager link belongs after those, in `find`, filtered to absolute live blocks with code.
- The page chain holds every record filed from the frame (decodes, translations, instances, dead ones), so a walk of 64
  buys little; an index of pending edges by (frame, offset, context) would replace it.
- It removes less than it seems: the trip that places the target stays, and the linker links that source anyway.
  Outbound-only linking (up to four exact L2 probes, no walk) covers loops and joins and is what to build first, if ever.
- Its measurement is not the sampled transitions of the draft (those are nearly all linked already) but the linker's
  trips classed by what would have removed them: local with the target older than the source (outbound eager), local
  with the target newer (inbound), target placed in this trip (nothing), cross-page (nothing), not linkable (nothing),
  each charged its ticks. Block numbers rise in placement order, so the classing is free.

## 5. Stops without patching code

A doorbell (a peer's kick, a timer, the host) interrupts a block mid-way; the vCPU must reach the next instruction boundary
the resident can bank, which is the block's next exit, and stop there. Today `interrupted` (`execution.rs` 2581) stops at
once at a block's first word and otherwise arms: every exit word of the block becomes `STOP_WORD` (`cache::arm`), the block
resumes, traps at an exit, and `disarm` restores the words at the next resident entry: two patch-and-synchronize rounds on
words that, shared, every other vCPU would trap on too.

**Chosen: the private tail.** At a doorbell inside block B at native offset o (from `native_offset`, which already maps
a hot-copy PC to the code's offset), the resident copies B's code (its whole cold copy, `code_size` bytes, at most 32
KiB, about 260 bytes on average) into the tail slot of its private head, rewriting on the way:

- every exit's first word (each link point, and the computed exit's `b`) **and every link point's `svc` word**, linked
  or not (`svc_slot`): `STOP_WORD`. A doorbell inside a RIP move resumes past the first word, and in shared code that
  `svc` word may be a link's `b` (L-s): unstopped, the vCPU would leave the tail with its kick lost. `arm_words` arms
  those words today (`cache.rs` 2264) and `stopped` already takes a stop there with x0 as the RIP (2738);
- every other word that names an address outside the copy, by `natemu_abi::execution::moved_word` (the hot copy's own
  re-encoder, `cache.rs` 135): the split stubs' `b` to a probe (re-encoded from the new address; the head is in reach),
  the run-end return and the probe returns that the placement pointed into the hot copy (pointed at the same offset of
  the tail instead);
- nothing else: branches, `adr` and literal loads inside the block are relative and move with it.

It synchronizes the tail (its own memory; one round) and resumes at tail + o with the interrupted registers. When the
interrupted PC is in a probe thunk (in the head, not in B), the PC stays and the thunk's return address into B is moved
to the tail wherever the thunk holds it at that word: x0 at its first word, d0 after it, both at its last two
(`probe::words`, `probe::returns_to`). A PC in the dispatcher is a boundary already (as today). The tail has a record in the private lookup area, as
the step block has (`STEP_RECORD`): B's record with `code` = the tail slot, no hot copy, flag `TAIL`, and B's sites read
from B's record (the offsets are the same). So an abort in the tail finds its site, resumes in the tail, and a stop word
there is taken by `stopped` (`execution.rs` 2718) with the link point's target as RIP exactly as today; a second doorbell
in the tail merges (`s.merged`) and never rebuilds the tail: the PC is already in it. Nothing is restored afterwards:
the next stop overwrites the slot. What else changes with `arm` gone:

- `interrupted` (`execution.rs` 2652) and `stopped` (2725) refuse a `DEAD` block and halt (`BAD_STOP`). In shared code a
  writer's kick normally finds its peer inside a block the writer has just killed, so a dead block is a normal place to
  be interrupted and stopped in: the filters go, there and on the abort paths (the code is intact until the flush).
- `resume` (2526) and `resume_interrupted` (2542) arm again when a stop is still wanted after an abort: they resume in
  the tail if the PC is in it and build it otherwise; the PIC stage 2 test's `arm_svc` (2326) becomes a tail whose `svc`
  words alone stop.
- The step block is private and alone in its slot: its exits already enter the resident (`place_step`), so a wanted stop
  is taken there; it never needs a tail.
- Everything that reads a block's words by a PC (`probe::stub_of`, the site checks) reads the tail's words for a tail PC.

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
every block for an event that is rare per block. If P1's guarded entries come to load a word of the vCPU's own at
every entry, the poll folds into that load for nothing and becomes the better choice; that is decided when they land.
Chunk 3 builds the tail on today's private areas, where it is an A/B of its own.

## 6. Guest writes to translated code

**Shared state per guest-physical page** (global area and shared lookup span):

- the code-page mask (as today, one word of vCPU bits): bit v now means *v may hold private references to code of this
  page* (L1 entries, a PC, a tail) and, as today, any bit set keeps every shadow of the page read-only (`translated`,
  `cache.rs` 3609);
- `gen[page]`, a new `AtomicU32`: the page's code generation. A record keeps the generations of its source pages as its
  placer read them. **A block is live iff `DEAD` is clear and each of its generations equals its page's now.**
- the page chain head (`PAGE_BLOCKS`, now shared, tagged with the flush epoch): the blocks placed from the page.

**Mark before read, in shared state.** To translate from a frame, or to adopt a block it found in L2, vCPU v does, for
*every* source frame F of the block (both of a crossing block; and it has walked its own mapping of the second page,
section 2):

1. sets its bit of F and makes sure no vCPU keeps a writable shadow of F: today's `mark` (`execution.rs` 1892, the one
   synchronous shootdown), unchanged; the `fetch_or` is skipped when a load shows the bit set;
2. loads `gen[F]` (SeqCst), after the mark;
3. reads the guest bytes and has them translated (a placer), or compares the record's generations with those just read
   (an adopter);
4. a placer pushes the chains and publishes (section 3);
5. **last, loads its own bit of F again** (SeqCst): clear means a write got in; the placer sets `DEAD` and steps, the
   adopter does not use the block. This is `kept`'s check of today (`execution.rs` 639), and it is the authority; the
   generation is what lets everyone else see the death without being told.

**The write.** `written(F)` (a write faulted on a read-only shadow, or the walker's A/D write, `cache.rs` 2947) becomes:

1. `bits = mask[F].fetch_and(0)`: every vCPU's bit, as today;
2. `gen[F] += 1` (SeqCst), **after** the bits are cleared;
3. for each peer in `bits`: post F to its record and kick it (`post`, 2975, unchanged);
4. take F's chain (`head.swap(0)`); for each block on it, under its `LOCK`: set `DEAD`, and for each record on its
   `inbound` list restore the source's link word (a legal pair, section 4), then clear the source's `out[k]`; one batched
   synchronization for the words restored;
5. empty its own L1 entries of F; then the write goes ahead as today (its own writable install reads the marks again).

`rechecked` (after a write through the RAM alias, 2962) does 1-4 when any peer bit is set. A peer's drain (`drain`, 3850)
of a posted page empties that peer's L1 entries of the page: data only, no code, no clearing of bits.

**Why this is sound.**

- *Stores.* A store to F is made only by a vCPU whose writable install read F's mask as empty after setting its own
  writable bit, or between `written` and `rechecked` through the RAM alias (both as today).
- *No block that passed its placer's last check, with current generations, has stale bytes.* Let v be the placer: its bit
  was set and the shadows shot down before it loaded `gen` and read the bytes. A store after that read needs the mask
  emptied after v's `fetch_or`: some `fetch_and` X, followed by X's bump. If v loaded `gen` before X's bump, its block's
  generation is behind: not live. If after, then X's `fetch_and` preceded v's last load of its bit: v sees it clear and
  discards. (The first draft bumped before clearing and had no last check; the review's interleaving B1 then leaves a
  stale block live for good.) Between a RAM-alias store and `rechecked` a block placed in between is live with the old
  bytes until `rechecked`'s bump: that is today's window between that store and the peers' posts, inside the writing
  instruction.
- *An adopter never keeps a stale block.* If u's bit was set before X's `fetch_and`: either u loaded `gen` before X's
  bump, and a block placed after it does not match, or u's last check sees its bit clear. If u set its bit after X's
  `fetch_and`: the writer's writable install then reads u's mark and goes through `written` again, which bumps, posts and
  kicks u before any store. A block that is right when adopted and written later: u's bit is in that write's `fetch_and`.
- *The mask is never empty while a live block of F exists.* A placer's bit stays until a write (step 1 is followed by step
  2, which ends every block of F) or the flush. No vCPU clears its bit alone (today's `invalidate` and `reset` do; both
  go).
- *No link enters a dead block from live code.* A link into B is made under B's lock after a liveness check, and step 4
  takes the lock, sets `DEAD` and restores every inbound word (local links of the same page too): a linker either
  finished before (its word is restored) or sees B dead. B is on its pages' chains before its L2 slot is published, so a
  block anyone could have linked to is on the chain the writer takes; a block pushed after the `swap` carries the old
  generation unless its placer marked after step 1, in which case it is a block of the new bytes. Checked links name no
  block. Links *out* of a dead block stay: they lead to live code from code that is about to end.
- *Who can still be inside dead code.* A vCPU in a block of F, or holding an L1 entry of F, has its bit of F set or a
  post pending (section 2's entry rule), so step 3 kicks it: it stops at its block's next exit (section 5), drains, and
  its L1 entries of F go. Until then it runs dead code at most to that exit: the inbound words are restored, so each exit
  it takes into a dead block ends in the resident.
- *The writer itself* empties its own entries and finds every block of F dead before its store completes, as today.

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
| L1 tables, their owner lists (with each entry's global and large flags and linear page) and the dispatcher slots' contents; P1's code TLB when it lands | a CPU's TLB: which linear pages map to which frames is each vCPU's own CR3 and flush history |
| the private head: dispatcher, probes, the step slot and its record, the tail slot and its record | per-vCPU code that may be rewritten without stopping peers |
| the pending stop (`stop_wanted`), events, the invalidation record, the doorbell | an interrupt is one CPU's |
| code-page and writable bits (its bit), summaries, the writers map, shadows | which pages it may reference or write |
| staging, the host channel, `Control`'s counters, PC hints | one writer each; counters summed by the host |
| the chunks it is filling, `synced[v]`, `away[v]` | allocation without a lock; one writer each |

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
3. A peer stops at its next block boundary (section 5), and in `flush`: empties its L1, slots, PC hints and tail, **gives
   up the chunks it was filling**, clears its own code-page bits by its summary (`clear_own`), moves `s.generation`
   (every resident path that holds a block pointer across a drain re-checks it, as `kept` does; a `mark` wait that
   drains a `FLUSH` abandons its placement the same way), stores its `ack`, and waits for `flush.released == e + 1`.
4. With every peer acknowledged or away, the requester resets the fill words and the slot contexts and bumps the epoch:
   L2 slots and page chain heads of another epoch are empty (no 32 MiB clear, which `reset` does per vCPU today,
   `cache.rs` 446; and no need to read an away vCPU's private summary to find its chain heads). Then `released = e + 1`.
5. **Away.** A vCPU that will run no generated code and touch no shared state until it has looked again stores `away = 1`:
   before every exit to the host (a compile, a device), and before every wait inside its resident: the I/O window's park
   (`io_checkpoint`, 2095-2130), HLT (a `wfi` loop in the resident, `lapic.rs` 334) and the AP start-up wait. When it
   comes back: `away = 0`, a SeqCst fence, load `flush.request`; if it moved, it does step 3's local part (no `ack`, no wait
   for `released` beyond the epoch it saw) before it touches shared state or enters code. The requester reads `away`
   after publishing the request, so it either sees the peer away (and the peer sees the request on return) or gets its
   acknowledgement. A vCPU stopped for good stays away. So a requester never waits for a vCPU parked in an I/O window
   while the host waits for the requester's own acknowledgement of that window (review finding B4).
6. **A flush the host asks for** (`FLUSH` posted from a host write window, a new instruction breakpoint): the host,
   holding the window with every resident parked (so away), bumps the epoch itself and resets the fill words; each
   resident does step 3's local part on return. Host tools that read a vCPU's code or records (the reuse check, the audit,
   profile symbolization) read the shared spans.

Generations are not reset (a block's generation can only match again after 2^32 bumps of one page inside one epoch, and
each bump needs a translation of the page first, which the area cannot hold).

Sizing (*estimate*): today 16 MiB of code and its records per vCPU, each flushed on its own; 64 MiB shared holds what four
vCPUs hold now if nothing were common, and more by whatever is. The counting boot's class (b) is what a lower flush rate
buys; chunk 8 measures it.

## 9. Tests and mutations

Unit (host threads, `natemu_abi::shared`, family `unit`): the chunk allocator (no two takers overlap); L2 publication
under contention (every published key found, lost CAS adopts, duplicates both live, dead and old-epoch slots reused, no
torn record seen: a checksum in the test build); the mark/write pair as a model (threads marking and adopting against
threads bumping: no adopted block whose bytes differ from the page's); link/cut under the record lock (after a cut no
source word names the dead target; a late linker never links); the flush barrier with away/return races (no thread
touches the area between release and its own reset; a requester against a peer parked in an I/O window; chunks given
up; chain heads of an old epoch); the review's interleaving B1 as a fixed schedule; the epoch field's wrap; `patchable`
over every word pair the resident writes; the `synced`/`stamp` rule; the tail encoder over the admission corpus.

System (new cases in family `system`, natemu only, 2 and 4 vCPUs, both block sizes, the `pool-*` programs' bodies):

- `shared-peer`: CPU 0 runs a page, CPU 1 runs it: no host request, no pool hit, no placement and no link on CPU 1.
- `shared-smc`: CPU 1 rewrites a page CPU 0 is looping in; then CPU 2 runs it: new bytes' effects everywhere; with the
  write racing CPU 2's adoption after its mark (`pool-race`'s handshake).
- `shared-xmod`: the SDM's cross-modifying protocol and an unsynchronized writer against a two-block loop on one page
  (dead blocks linked to each other): the looping CPU leaves within one kick.
- `shared-stop`: interrupts and kicks at every native offset of a block with a probing split stub, a run test, a REP
  string and an L-s link (the tail's forms), at every word of a probe thunk, in a block killed just before, and a second
  doorbell in the tail; the stop's RIP and state equal the armed stop's of the baseline.
- `shared-link`: two CPUs taking the same unlinked exit at once; a link made by one is taken by the other without a
  resident entry; a block placed whole links in its `svc` word.
- `shared-flush`: a 2 MiB area so flushes are constant, with one CPU halted, one in a long device exit and one in a
  compile at the request: all values right, no stale entry used after release.
- `shared-ctx`: the 128th context (slots exhausted) and a table changing hands on one CPU while another runs the context.
- the standing SMP suites (`smp`, hackbench, the split-lock and writable-drop cases) and a `--check-reuse` boot.

Mutations, each red in the named test: no generation bump in `written` (`shared-smc`); bits cleared before the bump
(the unit model, `shared-smc` race); no inbound cut (`shared-xmod`: a live block enters the dead one after its page is
translated again); chain push after the slot (unit); liveness not re-checked after publication (unit, `shared-smc` race);
the bump before the `fetch_and` or no last bit check (the B1 schedule); a `movz` word linked (`patchable`,
`shared-link`); a local link written without the `synced` test (unit); a tail exit or a linked `svc` word left unpatched
(`shared-stop`: a stop lost); the tail's probe return left in the hot copy, or d0 not moved (`shared-stop`); a parked
vCPU not away (`shared-flush`: hangs, bounded by the case's timeout); chunks kept across a flush (unit); `away` not re-checked on return (`shared-flush`); a slot context
bound per vCPU (`shared-ctx`); a chunk index count published before the record (unit).

## 10. What it does not fix

First-ever translations (fexc, admission), the pool's hits at other frames, class (c) (P1 step 1), each vCPU's own L1
fills after its CR3 loads and the fetch walks of its lookups (P1's code TLB), shadow faults (P3), and the adoption
itself: one L2 probe, two shared loads, the bit checks and, the first time on a page, a mark.

## 11. Expected gain

From the counting boot (experiment, section 1), warm Konsole at 4 vCPUs: pool and host requests take 0.55 vCPU-s; 0.33 of
it (59%; 71% of the requests) is class (a), a block a peer holds live.

- **Requests:** class (a) becomes an adoption: an L2 probe, the marks and bit checks, an L1 fill; no pool lookup, copy,
  re-check or placement. At a tenth of a request's cost (*estimate*: the same-vCPU reuse path measured 0.21-0.25 us a
  copy against 2.9-3.4 us a host hit in the cross-vCPU reuse plan; an adoption copies nothing), 0.33 × 0.9 = **0.30
  vCPU-s** of warm Konsole. Dolphin: 41% of requests are (a); its times were not given.
- **Links:** an adopted block arrives linked. In the profile's 0.95 s stretch `link` is 0.142 vCPU-s; if links are spread
  as requests are (59-71% on peers' blocks) that is 0.08-0.10 vCPU-s of the stretch (*estimate*; the two experiments are
  different windows and are not added).
- **Flushes:** class (b) (with (a), 65% of Dolphin's requests) shrinks as far as one 64 MiB area flushes less often than
  four 16 MiB ones whose contents overlap; on 1 vCPU (a) is (b), so this is the part of the gain a single-vCPU guest
  sees. Not sized: chunk 8 measures it.
- **Stops:** one synchronization instead of two: about half of `patch` (0.026 in the stretch).
- **Costs added:** checked links where today's cross-page links are direct (about 9 ns a transfer until P1's guards;
  chunk 4 measures it alone, and it is the number that could make chunk 7 wait for P1); the RIP move of L-s links on
  blocks placed whole; local links deferred by the `synced` rule; the record lock on each link (uncontended); shared lines
  for L2 and generations (read-mostly).
- **Memory:** one code area and record arena instead of N.

## 12. Chunks, in build order

Each is testable alone; 4 and 5 are useful without the rest and are measured on the private areas. The counting the
plan's first draft put second is done (the counting boot); what is still worth counting is noted where it is used.

1. **`natemu_abi::shared` (abi only; no P1 file). Built** (section 14). The slot word and probe, the chunk allocator, generations and the
   mark/write order with the last bit check, the record `state` lock and inbound list, the flush words with away, the
   `synced`/`stamp` rule, `patchable`. Pure code on atomics with the unit tests and mutations of section 9. New file
   `crates/abi/src/shared.rs` and one line in `lib.rs`.
   - **1a (optional, gates nothing): class the linker's trips** as section 4a's last item says, in the counting build. It
     prices eager linking and, split by `local`, says how many transfers chunk 4 turns into checked links. The sampled
     exits in `stopped` (in-page, cross-page, computed, by CPL) are the execution-weighted number chunk 4 wants.
   - (1b, eager in-page linking on the private areas: dropped from the path, section 4a.)
2. **Layout.** The spans, their mappings in every vCPU and both shadow spaces, the tail slot, range checks; unused. Test:
   a word written through one vCPU's alias is executed by another (a K1 program).
3. **Stops by the private tail,** on the private areas: `arm`/`disarm` and `armed_words` removed, the `DEAD` filters
   lifted. `shared-stop`; A/B.
4. **Legal link forms, checked cross-page links and VM-wide slot numbers,** still private: links only as L-b and L-s
   through the one patch function; `prune`/`suspend`/`relink` removed. Counts L-s and checked transfers; A/B: the cost of
   the forms alone, which decides whether chunk 7 goes ahead on step 1 of P1 or waits for its guards.
5. **The VM-wide flush barrier,** driving today's per-vCPU flushes together, with away at every wait. `shared-flush`.
6. **Per-vCPU currency out of the record** (on P1's exact L2): `checked`, the walk's flags and the linear chains move to
   the L1 owner lists.
7. **The switch** (`machine.shared_code`, off by default): placement into chunks, publication, adoption, generations and
   the writer's cut, shared links with the `synced` rule. Every system test and mutation of section 9.
8. **Measurement and default.** One A/B on the M4 (the desktop case, hackbench, the build), `docs/benchmarks.md`, the
   gate; then the per-vCPU path is deleted.

Rebase points onto `frame-keyed`: chunks 1 and 2 none (new file; new spans beside the existing ones in
`crates/abi/src/execution.rs`'s `cache` module and the host's `prepare`). Chunk 3 edits `interrupted`, `resume`,
`resume_interrupted`, `stopped` (`execution.rs`) and `arm`/`disarm` (`cache.rs` 2245-2330), which P1 does not need to
touch: it can start from `main` and rebase. Chunks 4-7 edit `link`, `written`, `invalidate`, `file`, `reset`, `block_at`,
`lookup` and the TLB paths, all of which P1 rewrites: they start from P1's head.

## 13. Review (November 26)

Independent review by a second model (Opus), told to break the design and to propose cheaper ways to the same end.
Verdict: accept with fixes. Every blocking finding is adopted.

- **B1 (blocking), a stale block could stay live for good.** The draft bumped the generation before clearing the bits and
  judged a new block by its generation alone: a placer that marked between the two read the new generation and the old
  bytes, and nothing ever bumped again. Adopted: bits cleared first, then the bump; the placer's and the adopter's last
  step is a load of their own bit, today's `kept` (section 6, with the case analysis; the schedule is a unit test and a
  mutation).
- **B2 (blocking), a peer may be sent into words it was never synchronized for.** The instruction-cache invalidation is
  broadcast, the context synchronization event is not (Linux's `flush_icache_range` interrupts every CPU for this).
  Adopted for the one path that lacks an event, a local link's direct branch: the `synced`/`stamp` rule of section 4.
  `eret`, L1 and checked links have the event already.
- **B3 (blocking), the tail was incomplete.** Linked `svc` words not stopped; the probe thunk's return address also lives
  in d0; `interrupted` and `stopped` halt on a dead block, which becomes the normal case; `resume` and
  `resume_interrupted` arm again; stub words read by PC. All adopted (section 5).
- **B4 (blocking), deadlock with the I/O window,** and HLT is a resident loop, not a host exit. Adopted: away covers
  every wait inside the resident (section 8, step 5).
- **B5 (blocking), chunks and chain heads across a flush.** Adopted: chunks are given up in step 3; chain heads carry the
  epoch (section 8, steps 3-4).
- **B6 (blocking), an 8-bit epoch wraps.** Adopted: 15 bits, and the wrapping flush clears L2 (section 3).
- **Second review (Opus, section 4a's eager in-page linking):** accept with fixes; four blocking findings (a decode
  record as a link target, `Link::Bad` halting, linking before `kept` and the reuse check, the breakpoint and STI-first
  refusals), the measurement and the build order corrected. The owner then kept linking lazy; the findings are
  recorded in section 4a. One finding reaches the plan itself and is adopted: instruction breakpoints are per vCPU and
  shared links are not (section 4, the armed count).
- **N1** crossing blocks: both frames marked, compared and walked (section 6). **N2** flags written after filing move
  into `state` (section 3). **N3** linkers only try the lock (section 4). **N4** the host's flush has its own form, and
  host tools read the shared spans (section 8, step 6). **N5** the estimate: replaced by the counting boot's numbers
  (section 11). **N6** tail against poll: the reviewer keeps the tail (a stop costs 0.026 vCPU-s of the stretch; the poll
  costs every block) while crediting the poll with removing B3's whole class; unchanged. **N7** a third design (arm
  shared `b`/`svc` words with `brk`, legal, peers emulating the original word when they hit a stop that is not theirs):
  noted, not taken: it makes every peer trap on one vCPU's stop.
- Not verified by the review: the current DDI 0487 section number of the concurrent-modification rule (B2.6.5 in the
  first ARMv8 issue is confirmed from Linux's quotation; B2.2.5 later is believed) and whether its list names `ISB` and
  `BRK` beside `B`, `BL`, `NOP`, `SVC`, `HVC`, `SMC` (the plan uses only `B`, `NOP` and `SVC` on shared words, which are in
  both); Apple cores' `CTR_EL0` (read at run time); the VIPT rule's section number.

**Alternatives the review put forward, and what becomes of them.**

| Alternative | Removes | Verdict |
| --- | --- | --- |
| Link at placement: when a block is placed, link its exits whose targets are in L2, and the recent sources into it, in one synchronization (private caches) | link trips for *all* code, not only peers' | Evaluated for in-page edges (section 4a, second review) and set aside: the owner keeps linking lazy. |
| Exact peer copy (cross-vCPU reuse option (a) with a shared key index): copy a peer's placed block at the same RIP | most of class (a)'s request time | Rebutted as the end state: every vCPU still places and links its copy, memory stays N-fold, and class (b) is untouched, which the 1-vCPU run shows is the same cost in another class. It also reads peers' private records, whose every field is written with plain stores (that plan's reasons against (a) stand). It is the fallback if chunk 4's forms cost too much. |
| Copy a peer's whole page group, links inside it intact | placement and same-page links of peers' code | As above: a cheaper copy is still a copy per vCPU and per flush. |
| Share only hot code, or one area per address space | a subset | Rebutted (the reviewer agrees): the same protocol and burden for less; the kernel is shared by every address space anyway. |
| Hand a cache over with a migrating thread | | Not applicable: guest threads move inside the guest. |

The review's order (count first, build the cheap competitors, then decide) is answered by the counting boot for the
request side: class (a) is 59% of request time, not a margin. Its point that the *link* side has a cheaper competitor
stands; section 4a records what building it would take.

## 14. As built

**Chunk 1 (November 26), `crates/abi/src/shared.rs` and `shared/tests.rs`.** `patchable`; `take` (chunks); the slot word and
`Table` (find, publish with adoption and reuse of dead slots, clear at the epoch's wrap); `clear`, `bump`, `label`, `live`,
`kept`; `State`, `link`, `cut`; `behind`; `Barrier`. Twelve unit tests, among them review finding B1 as a fixed schedule
(the plan's order leaves no stale block; the first draft's order is shown to leave one), the mark/write model on
threads, publishers against killers, linkers against a cutting writer, and the flush barrier with vCPUs going away and
coming back (and its mutation, no check on return, shown to be caught). Run: unit suite `rust` on the M3, 916 passed, 15
skipped, with the suite's one known bug (`block-abandoned-worker-retire-timeout`, unrelated). Nothing uses the module yet.

## Questions for the owner

1. The private tail (chosen; the review agrees) or the entry poll?
2. If chunk 4 shows checked cross-page links cost more than they save, does chunk 7 wait for P1's guarded entries?
3. The shared area's default size (64 MiB proposed) and whether `machine.code_mib` keeps its meaning.
4. (Answered November 26: linking stays lazy, section 4a.)
