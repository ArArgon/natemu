# PCID stage 3: the user code TLB kept per PCID (stage 3a)

Status: December 1, 2026, branch `exp-pcid-stage2` (stages 1 and 2: [pcid-stage1.md](pcid-stage1.md),
[pcid-stage2.md](pcid-stage2.md)). Stage 3 of [pcid-design.md](pcid-design.md) section 5, built in part (3a, below);
the rest is listed under "Not built".

## The inventory (design 2.5)

Stage 2 left the code side as it was: every CR3 load ran `cache::tlb(false)`, and `miss` + `lookup` stayed at 22.4
vCPU-s on `speedometer-profile` (Mac mini M4, 22.5 at the base). By reading, here is everything per vCPU that holds a
translation, or that `cache::tlb`, `execution::tlb`/`tlb_load` or `cache::invlpg` clear, and what stage 3 needs of it.

| Structure | Today at a CR3 load | Stage 3 needs |
|---|---|---|
| User code TLB (`CTLB`: page, frame, 16 bits of the frame's code generation; the table guard stubs read) | emptied by its list (`ctlb_clear`) | per slot: **3a saves it with the outgoing slot and restores it with a kept one** |
| Listed L1 entries (non-global body entries of the dispatcher's tables; `l1_emptied.cr3`, 3.95M a boot, 60 a load) | emptied | per slot (design 2.4: a slot's own user L1 block behind its upper root, its owners and lists). Not built |
| Guarded and global L1 entries (stub entries, `L1_GLOBAL`) | kept (U7) | nothing: they outlive loads now |
| Local page filter (`L1_PAGES`, `l1_regions`), local linear heads (`LIN_LOCAL`) | cleared; the heads by the epoch | per slot with the L1 tables. Not built |
| TLB epoch: the fetch page record (`page_record`), the handoff walk caches | a new epoch per load | an epoch per slot, `global_epoch` from the counter's high-water mark (design 2.5). Not built |
| Global-page code TLB (`GTLB`), global L1 entries, global linear heads | kept | nothing (global) |
| Shadow tables, writable map | per slot (stage 2) | nothing more |
| `shadow_generation` | moves at every switch | nothing (the install's "no reset since" test) |
| System-decode cache, x87 `address_space` hook (by CR3 value), `stack_traps` (every CR3 write) | as today | nothing: keyed by the value or cleared at every write, always exact |
| `pcid-study`, page-study hooks | study builds only | nothing |

What 3a buys at most is the share of `miss` + `lookup` caused by guard misses after a load. The design's estimate for
all of stage 3 is h x 3.7 vCPU-s: at h = 0.78 (stage 2's count), **2.9 vCPU-s**; its stop rule asks for half,
**1.44 vCPU-s** less `miss` + `lookup`.

## What 3a does

- **Save** (`cache::ctlb_save`, called by `execution::tlb_load` before the load empties the code TLB, CR4.PCIDE 1 only):
  the outgoing slot's listed entries and its 2 MiB region filter go into 13 pages after the slot's root save page in its
  sub-pool (`shadow::code_save`; `save_pages()` is 1 + 13 with K > 1), with three tags: the vCPU's full writer epoch,
  the slot's writer epoch, and `Control::ctlb_gen`. Nothing is saved when the list had overflowed.
- **Restore** (`cache::ctlb_restore`, after `tables::switch` returns `Restored` or `Kept`): when the tags are equal (no
  drop of the slot, no full reset, no code-side reset since), each saved entry is admitted again as `admit` admits a
  record: its frame's code generation unchanged, no wrap latched, the frame still marked by this vCPU. Then it is
  written and listed.
- **`ctlb_gen`** moves at every `cache::reset()` (a store flush, the VM-wide flush after a generation wrap) and every
  `ctlb_clear_all()` (an arena rebuild, a dropped arena), which drop the chain items or the marks a restored entry
  relies on.
- **Global fills**: a user block is guarded only when it was placed through non-global leaves, but its entry can later
  be filled through a global one. Such a fill marks the slot's global filter (stage 2's design 2.7 filter, which drops a
  waiting slot at an INVLPG or #PF of the region under another PCID) and `Control::ctlb_globals`, which follows the
  code TLB's entries and is ORed into the outgoing slot's filter at the save: a capacity empty or a full reset of the
  slot's tables clears their filter but not the code TLB.
- Counters `k1.pcid.code`: saves, overflowed, restores, entries (restored), stale (refused by a tag), killed (entries
  left out by the generation or mark). MODE 61.

**Why a restored entry is exact.** A guard stub compares an entry with the frame generation the block was compiled
under, not with the frame's current one; a kill protects by draining the entries listed on the frame's chain from the
tables current at that moment (sequence E), which never reaches a saved copy. So the restore re-reads the generation:
an entry whose frame was killed while its slot waited is left out (`killed`). A kill that bumps the generation after that
read kicks this vCPU, whose drain finds the restored entry by the frame's chain: chain items go only with a drain of
their frame (which follows a bump) or an arena rebuild (which moves `ctlb_gen`). INVPCID naming the PCID, types 2 and 3,
writable shadows of a frame turned code and full resets drop the slot, so its switch is never `Restored`.

**Not used**: design 2.4's lazy form (no copy: the slot's own code TLB pages behind its upper root). It needs the
upper root per slot and the EL0 alias remapped at each switch; the copy measured below costs 0.19 vCPU-s on Speedometer.

## Tests

`tests/system` (`run_pcid.py`, case `pcid-kill`, its `-mutated` twin, `pcid-kill-one-slot`): user code calls V
through C (a block on another page that calls V directly, so through V's guard stub) and through a computed call, the
linked call first (a computed call refills the entry through the dispatcher and would hide a stale one).

- `base`: under Q, a store into V's frame (a kill); back under P with bit 63, both calls return the round just stored.
- `global`: V's block placed through a non-global leaf, then its leaf made global under P and the code TLB filled
  through it; under Q, P's PTE moved and INVLPG V: P's slot must go.
- `global-capacity`: `global` with a 704-page pool and 80 2 MiB regions read after the global fill, so P's sub-pool
  empties (its filter with it) while the code TLB keeps V's entry.
- `arena`: an arena of 64 items rebuilt under Q (100 blocks of a page Z), a kill of V under P after the return.

Design cases not written, because 3a has nothing they test: `pcid-global-span` (a guarded block is on one page),
`pcid-ctx` (the code TLB holds no context; the per-slot L1 tables that would are not built), `pcid-epoch` (the epoch is
not per slot). `pcid-smc`'s code half is `pcid-kill base`.

Resident mutations (`tests/system/run_pcid_mutations.py`), each red: `ctlb-restore-ignores-generation` (base),
`ctlb-restore-ignores-tags` (arena), `ctlb-global-unmarked` (global), `ctlb-globals-not-saved` (global-capacity).

## Profile (Mac mini M4, one boot each, December 1, 10:52-11:00)

Debug case `speedometer-profile`: base origin/batch4 23492b61, stage 2 66941224, stage 3a bbf91f02.

| | base | stage 2 | stage 3a |
|---|---:|---:|---:|
| busy vCPU-s | 154.86 | 146.27 | 140.22 |
| `miss` + `lookup`, vCPU-s | 16.31 + 6.42 = 22.73 | 16.00 + 6.38 = 22.38 | 11.75 + 5.86 = **17.61** |
| `enter` | 2.23 | 2.17 | 1.83 |
| `shadow` + `abort` | 15.00 | 9.15 | 9.89 |
| `tlb` (the switches) | 0.185 | 0.181 | 0.367 |
| guard misses | 10.96M | 11.51M | 4.18M |
| dispatcher misses | 43.2M | 43.4M | 35.8M |
| page walks (`k1.page.walks`) | 12.97M | 12.63M | 8.30M |
| `l1_emptied.cr3` | 4.09M | 3.95M | 4.01M |
| code TLB fills | 13.09M | 13.67M | 5.59M |
| `l1_emptied.arena` (arena rebuilds' emptied entries) | 0 | 0 | 0 |
| CR3 loads / held (bit 63, a slot restored) | 68,725 / - | 66,205 / 52,788 | 66,545 / 51,412 |
| code TLB saves / restores / entries restored | | | 66,468 / 51,170 / 30.95M (605 a restore) |
| refused: overflowed / stale tags / killed entries | | | 77 / 184 / 130 |

**Stop rule** (design section 5: revert if `miss` + `lookup` fall by less than half of h x 3.7 vCPU-s): they fall by
4.77 vCPU-s from stage 2, against 1.44 asked and 2.9 estimated. **Go.** The copy costs 0.19 vCPU-s in `tlb`; busy time
falls 6.05 vCPU-s (4.1%) from stage 2 and 14.6 (9.5%) from the base. `shadow` + `abort` at 9.89 is within stage 2's
two boots (9.95 and 9.15).

## The wrong-PCID bug of stage 2, and check mode

`--tier smoke` at the stage 3 tip failed `io-coverage`: a busybox `sha256sum` segfaulted at `ip 0` in every run on the
M2 Max, at stage 2's tip (66941224) too, never at the base. A debug check (an experiment: each restored shadow compared
with a walk of the guest's tables) and an event ring found it: a CR3 load that resets every shadow (the kept half's list
of non-global shadows overflowed) left the emptied current slot labelled with the outgoing PCID, so the outgoing PCID's
next no-flush load kept the incoming one's shadows: one process read another's frames. Fixed in 1ee9923c (case
`pcid-nonglobal-kept reset`, mutation `reset-load-keeps-label`), and made structural after the second review (below):
`Space::reset` takes the current PCID, every caller passes it, so after every reset the current slot's label is the
current PCID.

**Check mode** (`NATEMU_PCID_CHECK=on`, tests only, off by default and free when off): at every load that keeps or
restores a slot, each of its shadows of a guest-RAM page and each restored user code-TLB entry is compared with a
read-only walk of the guest's tables under the loaded CR3 (frame, writability, presence); after every load the current
slot's label must be the loaded PCID and no writer epoch may have fallen; a failure is stop `pcid_check` (89), its
record naming the page, what the slot held and the kind. A difference counts only when the slot's next check finds it
again: the first check found a legitimate one in io-coverage, a fork on another vCPU that had write-protected the shared
tables and not yet sent its shootdown to the vCPU just loading them. Experiments on the M2 Max with the fix reverted in
`Space::reset` (labels kept): io-coverage stopped `pcid_check` kind 5 (the label); with lower-half INVLPGs skipped: kind 3
on io-coverage's shells. The fixed tip runs `io-coverage` and every pcid case clean under check mode.

**Small limits** (tests only): `NATEMU_PCID_LIST_MAX` (the kept half's list, 1 to 64), `NATEMU_PCID_SUBPOOL` (pages
a sub-pool, from 30), with `NATEMU_PCID_SLOTS`. The gate runs check mode with a list of 4, sub-pools of 40 pages and 4
slots in `tests/system` `pcid-{flush,invpcid,recycle,global,nonglobal-kept,smc,smp,kill}-check`, `tests/io`
`io-coverage-pcid-check` and `tests/boot` `boot-startup-pcid-check` (about 4 minutes together on the M2 Max).

## A/B

(Below, once measured.)

## Not built

- **User L1 tables per slot** (design 2.4): `l1_emptied.cr3` stays at 4.0M a boot. Needs the slot's user L1 block
  behind its upper root, per-slot owners, lists and filters, dispatcher rebinding at a switch.
- **The epoch per slot** (design 2.5): the page record is walked again after every load (8.3M walks a boot).
- **The `clear` mark and arena items carrying their slot**: 3a refuses a saved code TLB after any rebuild instead
  (`stale`: 184 of 51,354 on Speedometer).

## Review

A second independent review of the whole PCID diff (23492b61..1ee9923c) found, all fixed after 1ee9923c: the listed
loop's corrupt-link reset in `Space::switch` had the same missing label (now through the labelled reset); a capacity
empty between a 2 MiB-crossing access's two pages could end in a `no_progress` stop (the record of the last retry is
cleared when a reset or a capacity empty fell inside the access; case `pcid-capacity cross`, mutation
`capacity-cross-no-progress`); INIT's reset kept a stale label (labelled resets; unit tests); a CPL 3 ROM shadow in the
upper half did not mark its space's filter. Mutations added: `pf-globals-ignored` (case `pcid-global pf`: a #PF under
another PCID ends a global translation) and the label one above. Removing `retry_capacity`'s `writers_dropped` is not
added: the stale entries it leaves only over-approximate (an extra unmap, or a waiting slot dropped), which no oracle can
see.

The first review, of stage 3a:

An independent review of 66941224..bbf91f02 (December 1) found one substantive point: a capacity empty (or full reset)
of the current slot cleared its global filter while the code TLB kept an entry filled through a global leaf, so an
INVLPG under another PCID would not drop the slot and the entry would come back. Fixed: `Control::ctlb_globals`, ORed
into the slot's filter at the save, marked before the fill's early return; case `pcid-kill global-capacity`, mutation
`ctlb-globals-not-saved`. Its minor points taken: the saved region filter is ORed only when an entry is restored, and
`ctlb_clear` clears it with no entry listed; no save with CR4.PCIDE 0, and none of an empty list. The generation check
at the restore (bbf91f02) came before the review: `pcid-kill base` found it once its linked call ran first.
