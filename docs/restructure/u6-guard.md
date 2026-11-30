# U6 experiment 1: cross-page transfers in kernel and switch-heavy code

Step U6 of [kde-desktop-plan.md](kde-desktop-plan.md), on `unified-store` at `be33f16c` (branch `u6-guard`). The
question: where the prototype's cross-page transfers cost more than `main`'s, and what removes that. Counts first;
the timing A/B is the Mac mini M4's (the plan's loop). Every count below is from a framework case on the rented M4
(Apple M4, 4 performance cores), named with its run; counts do not depend on the machine's speed, timings on it are
experiments.

## 1. The counts at the base

Bench cases `guest-build` (1 vCPU, run `20261130-040410-8dec`), `guest-build`, `guest-hackbench`, `guest-locks`
(4 vCPUs, run `20261130-040410-eeef`), and debug case `speedometer-profile` (4 vCPUs, run `20261130-041357-d7a7`), at
`5d4ebd96` (the base plus counters). Whole boot, summed over the vCPUs.

| | `guest-build` 1v | `guest-build` 4v | `guest-hackbench` 4v | `guest-locks` 4v | `speedometer-profile` |
|---|---|---|---|---|---|
| SYSCALL + SYSRET run by the resident | 0.24M | 0.24M | 64.0M | 109.3M | |
| linker trips | 1.08M | 1.24M | 2.53M | 2.66M | 10.92M |
| of them with no link: the boundary moved (a system instruction, an event) | 0.87M | 0.88M | 2.36M | 2.52M | 7.93M |
| links deferred by `synced` | 0 | 142k | 94k | 71k | 419k |
| links made: local / guarded / checked | 233k / 88k / 41k | 234k / 88k / 42k | 79k / 2.7k / 28k | 80k / 2.7k / 28k | 3.69M / 778k / 480k |
| checked links from supervisor code to an absolute one-page block (`sup_abs1`) | 27.0k | 28.3k | 27.5k | 27.6k | 41.8k |
| checked links: PIC source / PIC target / unguarded / out of `b` reach | 5.1k / 7.6k / 0.8k / 0 | 5.2k / 7.7k / 0.8k / 0 | 0 / 0 / 15 / 0 | 1 / 1 / 25 / 0 | 127k / 210k / 16k / 85k |
| guard misses, of them at a dead block's stub | 161k, 0 | 157k, 0 | 288k, 0 | 3.9k, 0 | 18.04M, 9.82M |
| kills | 1,947 | 1,889 | 1,893 | 1,904 | 57,260 |
| `cold_exits` | 0 | 617 | 7 | 13 | |

What they say:

- **`guest-locks` and `guest-hackbench` are system-call cases.** 54.7M and 32.0M system calls, each two resident
  trips (`sys_fast`), and between them the kernel's own path. The per-trip cost is the lookup's (the other U6 track).
  The kernel's path is where this experiment acts: every direct cross-page transfer in it is a checked link
  (`sup_abs1` is 98% of the checked links these cases make), where `main` has a plain `b`.
- **A supervisor checked transfer is an L1 hit.** Of the sampled supervisor checked exits, the taker's L1 held the
  target as a global one-page absolute block in 140 of 142 (`guest-locks`), 113 of 116 (`guest-hackbench`) and 771 of
  794 (`speedometer-profile`). So its cost is the dispatcher slot (13 words, two loads) and the slot's `br x1`, which
  every checked link and every computed exit of a context share, not a miss.
- **On the browser, dead stubs are half of all guard misses** (9.82M of 18.04M), and user checked transfers are
  position-independent code's: of 5,197 sampled user checked exits, 3,390 leave a position-independent source and
  2,577 enter a position-independent target; 1,668 enter an absolute one-page block (links out of `b` reach, 85k
  made, and position-independent sources), 905 miss.
- **The linker trips that link nothing are system instructions:** 73 to 95% of all trips are "the boundary moved".
  Links deferred by `synced` are 3 to 11% of trips. A deferred-link queue (hypothesis C) is not the next cost.
- **`cold_exits` at 4 vCPUs** (617 on `guest-build`): 431 had their `svc` word linked by the time the linker looked
  (a peer linked the exit after this vCPU passed its trampoline), 186 not (cause not found). Each is one more
  linker trip; none at 1 vCPU.

A caution about `transfers` (the exits sampled at stops): a stop that arrives while the resident runs is taken at the
first word of the next block, so the sample over-weights the block after each resident trip. It shows what forms
exist, not their shares of events.

## 2. Forwarding at dead stubs

A guard miss at a stub whose block is dead by generation remembers the stub (`Control::guard_dead_stub`). The miss
then finds or compiles the page's live block, and its code-TLB fill makes the dead stub's reserved first word a `b`
to the live block's stub (`cache::forward`).

- **Sound because** whoever branches to the dead stub runs in its context to enter its RIP (a link's source has its
  target's context; the dead block's own L1 entries are drained and never filled again), and the live stub checks
  everything about entering the live block on the vCPU that arrives. Only a dead stub forwards: a live one that
  missed for a remap is still right for other address spaces. Dead by generation is for good.
- **Conditions:** the same RIP and context, the live block guarded, and its x87 guess one every source of the dead
  block admits (`live.spec == 0 || live.spec == dead.spec`).
- **Written as a direct link is** (sequence G): by `patch` (`nop` to `b`, both of the set that may change under
  execution), not while a vCPU has a breakpoint armed or a limit in the block, and only once every other vCPU has
  passed its resident since the live block's code was synchronized. A forward refused for `synced` is made at the
  stub's next miss.
- **Chains:** each later kill adds a hop (`dead -> dead' -> live`). Not re-pointed: on `speedometer-profile` 13k
  forwards serve 57k kills, so chains are short.

## 3. The global-page code TLB

A second, smaller code TLB per vCPU (`cache::GTLB`, 2^14 entries, in the code TLB's 2 MiB block, which the supervisor
space now maps too). A supervisor block of 64-bit code on one upper-half page through a global leaf gets guard A's
stub, reading this table: (page, frame, low 16 bits of the frame's generation). Links from other pages to it are
guarded-direct (`b stub`) instead of checked.

- **What an entry says:** this vCPU's TLB may hold this global translation for a supervisor fetch. It is filled
  where a global L1 entry is filled, from the same evidence (`fill_l1`'s walk found a global leaf, which CR4.PGE
  masks), under a supervisor context only.
- **SDM Vol.3 4.10.4.1, event by event:**
  - MOV to CR3 (CR4.PGE = 1) keeps global translations: the table is left alone. That is its purpose.
  - INVLPG, and a #PF, drop the address's translations, global ones too: the page's slot is emptied, and every slot
    of its 2 MiB region when a large leaf filled one there (the kernel's text is under large leaves).
  - MOV to CR4 that changes PGE (or PAE, PSE, SMEP, ...), MOV to CR0 that changes PG, WP or CD, and whatever else
    natemu treats as a flush of global translations (`cache::tlb(true)`): the whole table.
  - PCID and INVPCID: natemu's CPU profile does not expose them (`x86-64-v3 ... +smep +umip`), so there is no
    MOV to CR3 with bit 63 and no INVPCID to map. If they are added, INVPCID types 0 and 1 are the per-address and
    CR3-load cases above and types 2 and 3 are the flush with and without global translations.
  - A reset, and a rebuilt or dropped frame arena (the table's items went with it): the whole table.
- **Writes** (R4): a fill appends `{GTLB_ITEM, slot}` to the frame's chain; a kill of the frame empties the slots
  that hold it, as it does the user code TLB's. After the refill the entry carries the new generation, so the dead
  blocks' stubs miss, and section 2 forwards them. A `text_poke` therefore kills the blocks of the one frame it
  writes, not a leaf's.
- **R3:** every word written for a TLB event is the vCPU's own table. No shared code or record changes.
- **L1 is unchanged for these blocks.** Their L1 entries enter the body, listed as global entries, and are emptied
  by INVLPG as before. A computed exit pays the slot and no stub. (A user guarded block's L1 entry enters its stub
  so that it survives CR3 loads; a global entry survives them anyway.)
- **A vCPU whose walk finds the page non-global** fills nothing: the stub misses and the resident enters the block.
  Right, and slow only if a guest maps kernel text global on some CPUs only.
- **`NATEMU_GTLB=off`** places no such stub (the A/B's other side).
- **Known gap, shared with the L1's global regions and the user code TLB** (review): the region bits are per 2 MiB,
  so an INVLPG in another 2 MiB part of a 1 GiB leaf leaves a slot that leaf filled, where the SDM drops the whole
  translation. Code under a 1 GiB global leaf is not something Linux maps; not fixed here.
- **Not chosen: plain links inside one 2 MiB leaf** (U0's alternative). They would cost nothing per transfer, but a
  leaf split or remapped under a link needs the link undone or checked, and a kill would have to take the whole
  leaf's blocks. The stub costs 9 words and one load, all branches direct.

## 4. Links that waited for a vCPU that never came

The `synced` rule defers a direct link into a block until every other vCPU has passed its resident since the
block's code was synchronized. The plan assumed a timer interrupt does that within milliseconds. A vCPU that spins
in linked code with no interrupt never does, and every other vCPU's link into newer code then waits for good: a
linker trip a pass.

- **Seen:** `smp/contain`'s legit spin at a 10 s watchdog and its `unacked` cases (base failures), and the new K1 case
  `u4-spin-link` at the commit before the fix (`ced14c9e`, rented M4, run `20261130-045719-0a93`): 204,702 linker
  trips for 200,000 passes at 2 vCPUs, 9.57M at 4.
- **The kick:** on a deferral (a link, or a forward) the linker kicks each vCPU that is behind and has been in
  generated code longer than `SYNCED_KICK_TICKS` (2048 counter ticks, about 85 us), once for that stay. The kick
  is a doorbell stop at its next block boundary, as a kill's; the guest sees nothing. `synced_kicks`.
- **The fallback:** a vCPU whose word has not moved 100 ms after its kick (`SYNCED_STUCK_TICKS`: its doorbell is off,
  or its host thread has not run for that long) is given up on: the waiting exit is linked checked, which needs
  nothing of the peer (`links_checked_by.stuck`). It stays checked, which is why the bound is long; the A/B reports
  the count (0 on every run so far outside `contain`).
- **Kicks that buy nothing** (review, performance only): the word says when a vCPU was last seen in its resident, so
  one that is still there is kicked too; and a forward's kick helps only the stub's next miss.
- **The queue** (hypothesis C, small): a deferred link (source, target, the address it ran at, the exit's RIP, the
  flush generation) waits in a per-vCPU queue of 8 and is tried again, by the same `link()` with all its checks, at
  each of that vCPU's next 16 linker trips and misses, whichever exit they are (`links_queued`,
  `links_queue_made`). On the benchmarks it has little to do: with the kick, `guest-locks` and `guest-hackbench` at
  4 vCPUs defer 7.5 to 9.2 thousand links a run (70 to 94 thousand before) against 2.5 to 3.2M trips. It is there
  for code that takes an exit once or twice (section 5: K1's exact link counts).
- **After:** `u4-spin-link` 17 to 437 trips and 1 to 31 kicks; `contain`'s legit spin at 10 s ends in under a second,
  `unacked-v1`, `-v2`, `-v3` are green (rented M4 run `20261130-051812-5fe6`, M2 Max run `20261130-051205-8b38`).

## 5. `synced` needs no barrier on a trip

Review fix M3 had put `dsb ish` after the `synced` store before every `eret`: with all ones meaning "in its resident"
and the counter stored on the way out, a linker could read a stale all-ones after the `eret` and link into code
synchronized after it. That is a store and a barrier on every resident trip (109M on `guest-locks`).

- **Now:** `synced[v]` is the counter at a moment vCPU v was last in its resident: read at each entry
  (`cache::synced_enter`) and again just before each `eret` (`resume_exception`), two plain stores. It is all ones
  only from the moment v goes away (a host exit, a `wfi` wait, its end; and from its start) to the `eret` that ends
  that stay in the resident. An ordinary stay never shows all ones, so there is no stale all-ones to fear on it.
- **The rule is the same:** a direct link into a block of stamp s is written only when every other vCPU's word is
  above s.
- **Why it is the B2 rule** (shared-code plan section 4: a vCPU follows a link into words only after a context
  synchronization event later than their synchronization):
  - a counter e > s was read inside the resident after the block's synchronization completed, so every run of
    generated code that vCPU starts from then on begins with an `eret` later than s. A stale read gives an older
    counter, which only defers;
  - all ones: the vCPU is away, or back in its resident in a stay that went away, or on its way out with its store
    of the counter not yet complete. That one store (the gate found all ones in the word) is followed by `dsb ish`
    before the `eret`, so the linker's read (itself later than s) precedes the barrier's end, and the `eret` follows
    it. This is the one barrier left, paid by trips that went to the host or waited.
- **A vCPU starts all ones** (the host's value) and keeps it to its first `eret`. (An earlier form stamped it in
  `fill_head`, which made waiting APs look behind every block of the boot: 81M deferred links and a 32 s boot, run
  `20261130-050534-7c9d`.)
- **It stands on** one clock for every vCPU (the host sets each virtual-timer offset to 0) and on exception entry and
  `eret` being synchronization events (SCTLR_EL1's EIS and EOS).
- **What it costs in links:** a peer in an ordinary stay in its resident at s used to pass (all ones); now the link
  waits until it leaves, in the queue of section 4. Two earlier forms cost more and K1 at 2 to 4 vCPUs said so
  (its vCPUs are mostly in their residents, and its cases count links exactly: `k1-place-global`, `k1-pic-gmap`,
  `k1-page-counts` failed): the entry's stamp alone (a peer held links until its next entry: 17 to 29 deferrals in
  50 trips), and a stamp at the return from a host exit (the rest of that stay, placing what the host compiled,
  looked behind). With the stamp before the `eret`, all ones kept through a stay that went away, and the queue,
  those cases pass again (rented M4 run `20261130-061221-d47b`).
- **The barrier's price** (experiment, rented M4, 1 vCPU so the work is fixed, one run each; run
  `20261130-052207-c2dd` at `e0dc9ffb` against `-4dbc` at `1814c293`, the same code with the exit store and `dsb`):
  (the tip's build measured here had the entry's stamp only; the second plain store is not priced)
  bench `guest-hackbench` passes 13.14 and 13.11 s against 13.35 and 13.22 s (64.0M system-call trips: about 2.5 ns a
  trip, 1.2%); bench `guest-locks` 3.79 and 3.73 s against 3.83 and 3.75 s (12.5M trips: about 2.6 ns). At 4 vCPUs
  the same machine cannot resolve it in single runs (`guest-locks` does 51 to 62M system calls depending on the run).

## 6. What the counts moved

Rented M4, experiments (one run each; counts, not timings).

| Case | Counter | Base | With sections 2 and 3 |
|---|---|---|---|
| debug `speedometer-profile` (runs `-041357-d7a7`, `-042627-906a`) | guard misses at a dead stub | 9.82M | 18.4k (13.0k forwards) |
| | guard misses | 18.04M | 8.55M |
| | checked links made from supervisor code to one-page blocks | 41.8k | 372 (74.0k guarded supervisor links) |
| | sampled supervisor checked exits | 794 | 24 |
| | buckets `guest` / `lookup` / `miss` (vCPU-s) | 76.3 / 17.4 / 14.8 | 73.2 / 16.9 / 14.6 |
| bench `guest-locks`, 4 vCPUs (runs `-040410-eeef`, `-045917-7be2`) | checked links from supervisor code | 27.6k | 375 (50.5k guarded) |
| | links deferred by `synced` | 70.5k | 7.9k (1,053 kicks) |
| bench `guest-hackbench`, 4 vCPUs (same runs) | checked links from supervisor code | 27.5k | 375 (50.2k guarded) |
| | links deferred by `synced` | 94.3k | 7.5k (964 kicks) |

At the tip (`91c10b66`, run `20261130-061221-c946`, with sections 4 and 5): 10.61M linker trips (10.92M at the base),
489k links deferred of which 454k queued and 426k made from the queue, 6.4k kicks, none given up as stuck;
70k global-table slots emptied at INVLPG (the boot's), 174k misses at global stubs; `lookup` 12.5 vCPU-s (the other
track's change set is merged in).

The earlier run of `speedometer-profile` also emptied 1.2M global-table slots at INVLPG and #PF, nearly all user #PFs whose
page number shares its low bits with a kernel page (210k misses at global stubs); `2956bf7e` leaves the table alone
for lower-half addresses.

The timing A/B is the Mac mini's. Expected to move: `guest-locks` and `guest-hackbench` at 4 vCPUs (every direct
cross-page kernel transfer loses the dispatcher slot and its shared `br`; no barrier and one store less a trip),
the standalone Speedometer and the desktop (dead-stub misses gone), `guest-build` little.

## 7. Next, by the counts

- **A guard for position-independent translations** (page from x0). On `speedometer-profile` the user checked exits
  are theirs: 3,390 of 5,197 sampled leave a position-independent source and 2,577 enter a position-independent
  target (links made: 127k and 210k), against 1,622 sampled guarded exits. A stub that takes the page from x0 fits
  the 16 words (slot index and tag from x0, one constant for frame and generation: 12 words and a 2-word miss). It
  would serve position-independent targets from any source; an absolute target from a position-independent source
  needs an x0 compare the absolute stub has no room for. Its larger effect is on L1: such a block's L1 entry would
  enter the stub and survive CR3 loads (34.3M entries emptied on this case), which is the other U6 track's ground.
- **Links out of `b` reach: not worth a mechanism.** 85 to 89 thousand are made checked on `speedometer-profile` (none
  on the guest benchmarks, whose stores stay inside one region), but they are 116 of the 5,086 sampled user checked
  exits (`transfers_checked_far`, run `20261130-061221-c946` at `91c10b66`).
- **Not next:** the deferred-link queue (section 4), and re-pointing forwarding chains (13k forwards for 57k kills).

## 8. The guard for position-independent translations

A/B 3 kept sections 2 to 5 (Mac mini M4, plan U6). Its perf desktop run (`20261130-064913-858e`) made 1.78M checked
links, 918k of them into position-independent targets and 507k from position-independent sources, and 318k out of
`b` reach.

- **The stub** (`cache::guard_words_pic`, 16 words before the translation's own lead): it is entered with x0 = the
  RIP to run at, takes the code-TLB slot and the tag from x0, and compares the slot with one constant (frame,
  generation, and the bit below) and x0's tag. It then branches to the translation's full entry, which records the
  page base from x0 as before. No word writes x0, so a miss leaves the RIP there.
- **What it checks, and what it leaves to its callers:** that this vCPU's code TLB holds x0's page from the
  translation's frame at its generation. The page offset is the caller's: an L1 entry's tag is the whole RIP, and a
  link's exit RIP has its target's offset at every address its source runs at (`pic::moved`).
- **The address rule:** the resident enters a translation at an address only where its moves stay canonical
  (`pic::reaches`: 16 MiB either way). The stub cannot ask, so a code-TLB entry says it: bit 27 (`cache::pic_page`,
  a function of the address alone, so an absolute block's stub still builds its whole entry as a constant), and
  the frame's page number is now 27 bits. Not 32-bit code: its translations may run below 16 MiB.
- **Links:** into such a stub from any source, absolute or position-independent (`Form::GuardedPic`), in the
  exit's `svc` word only: the stub needs the RIP the move before it makes, which a trampoline skips. Same rules as
  every direct link (armed count, limits, `synced`); a limit anywhere holds off a link from a position-independent
  source, whose other addresses the linker cannot list.
- **L1:** the translation's entries enter the stub, unlisted like an absolute guarded block's, and survive CR3
  loads; the code-TLB fill is for the address entered, not the translation's first address.
- **Forwarding:** stub to stub of one kind; a translation's dead stub forwards to the live translation of its page
  offset and context (that stub checks x0's page against its own frame).
- **Stops:** a stop inside the stub resumes at x0 (`entered_rip`).
- **Not covered:** a position-independent source's exit into an absolute guarded block stays checked (that stub
  checks one page; a compare of x0 with its RIP has no room in 16 words).
- **`NATEMU_GTLB` and `u4-gtlb-off` are removed.**

Counts, debug case `speedometer-profile` on the rented M4 (experiment; `91c10b66`, run `20261130-061221-c946`, against
`0eca232c` with the guard, run `20261130-072516-1c30`; one boot each):

| Counter | Before | With the guard |
|---|---|---|
| L1 entries emptied by CR3 loads | 33.81M | 0.92M |
| L1 fills of a peer's block adopted before (`adoption_refills`) | 47.1M | 20.5M |
| checked links made | 443k | 232k (203k guarded links into translations) |
| sampled user exits: checked / guarded | 5,086 / 1,785 | 2,189 / 4,422 |
| guard misses | 8.58M | 10.66M (4.20M at translations' stubs: a page's first use after a CR3 load) |
| buckets `lookup` / `miss` / `guest` (vCPU-s) | 12.5 / 15.7 / 72.0 | 6.5 / 14.0 / 65.6 |
| the boot | 95.2 s | 87.3 s |

What is left checked on that case: a position-independent source's exit into an absolute guarded block (1,555 of
the 2,189 sampled user checked exits enter an absolute one-page block; 65k such links), and links out of `b` reach
(146k made, 122 of the sampled exits).

## 9. Tests

- Unit (`tests/unit -k rust`): the global stub's words decoded (`global_guard_words_read_the_global_table_...`), the
  entry's packing.
- K1 (`tests/system`, `run_u4.py --case gtlb`, at 1, 2 and 4 vCPUs, block sizes default and 1):
  - `u4-gtlb`: S (`jmp T`) and T on upper-half global 4 KiB pages. vCPU 0 maps T's page to another frame and back,
    300 times, dropping the old translation by INVLPG and by CR4.PGE off and on in turn, and calls S twice after
    each: the new frame's value both times. The others, whose T never changes, call S 20,000 times with a CR3 load
    before each call: their own value every time, and the global stubs' misses stay bounded (the entries survive
    CR3 loads).
  - `u4-gtlb-large`: the same under one 2 MiB global leaf, swapped for a page table and back; leaving the leaf, the
    INVLPG names another page of the region.
  - `u4-gtlb-mutated`: the negative control. vCPU 0 drops no translation; the oracle must fail in every run
    (`--mutate --expect-fail`): 300 of 600 calls run the old frame's T.
  - `u4-spin-link` (section 4): strict on `link_trips` (at most a tenth of the passes) and `synced_kicks`.
  - `u4-guard-xkill-pic` (section 8): the kill storm with A's and B's frames at two more user addresses, the readers
    at CPL 3 calling A at one and the other in turn: translations of both, a guarded link into B's translation
    (counted at block size 1), dead stubs of both kinds. `u4-guard-xkill-pic-mutated` is its negative control (the
    last immediate written stale: the oracle must fail). The `k1-pic-*` cases run at CPL 0, where translations get
    no stub: they do not reach it.
- Unit: the translation's stub run on a model of x0-x2 and one slot (`pic_guard_words_take_the_page_from_x0`): it
  passes exactly for x0's page from its frame at its generation on a page fit for position-independent code;
  `pic_page` agrees with `pic::reaches`; `link_decide`'s table with the new form.
