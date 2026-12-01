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

At the fixed tips, the same case and machine: 1ee9923c (12:55) busy 137.55, `miss` + `lookup` 11.56 + 5.65 = 17.21,
`tlb` 0.356; 81b68e2e (14:25, every fix below) busy 140.37, 11.82 + 5.74 = 17.56, `tlb` 0.370: the fixes cost
nothing beyond the profile's spread.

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

## A/B (Mac mini M4, one session, 12:58-14:25, December 1)

PCID stages 1-3 at the fixed tip 1ee9923c against the base origin/batch4 23492b61 (`TESTKIT_BENCH_AT`), one run a
side, the tip first in each group. Seconds of one boot's first run, lower is better, unless the row says otherwise.
(An earlier A/B the same afternoon, of bbf91f02/d21a1764 with the stage 2 bug, is superseded.)

| Case | base | tip | change |
|---|---:|---:|---:|
| `guest-build` | 6.354 | 6.359 | +0.1% |
| `guest-startup32` | 5.013 | 5.048 | +0.7% |
| `guest-mem` | 6.483 | 6.534 | +0.8% |
| `guest-sqlite32` | 5.523 | 5.519 | -0.1% |
| `guest-hackbench` | 11.114 | 11.181 | +0.6% |
| `guest-hackbench32-int80` | 25.956 | 26.029 | +0.3% |
| `guest-7zip` | 3.622 | 3.714 | +2.5% |
| `guest-locks` | 3.446 | 3.521 | +2.2% |
| `guest-hackbench-pti` (the PTI canary) | 620.2 | 561.8 | -9.4% |
| `guest-build`, 4 vCPUs | 3.091 | 3.016 | -2.4% |
| `guest-hackbench`, 4 vCPUs | 3.453 | 3.426 | -0.8% |
| `guest-locks`, 4 vCPUs | 6.459 | 5.677 | -12.1% |
| `guest-scimark` (seconds) | 30.735 | 30.514 | -0.7% |
| `speedometer-natemu`, score (higher is better, median of 3) | 3.523 | 3.549 | +0.8% |
| `desktop-kde-browser`, Speedometer in Chromium (higher is better) | 4.48 | 4.84 | +8.1% |
| `desktop-kde-browser`, the boot | 225.4 | 220.9 | -2.0% |
| `desktop-kde`, the boot | 138.4 | 137.9 | -0.4% |
| second pair, 14:23-14:25: `guest-hackbench32-int80` | 25.848 | 26.831 | +3.8% |
| second pair: `guest-mem` | 6.547 | 6.640 | +1.4% |

`guest-7zip` and `guest-locks` at 1 vCPU move by about their run-to-run spread (stage 2's A/B: -1.7% and +1.9% on the
same code path; locks at 4 vCPUs swings both ways by 10%). `guest-hackbench32-int80` read +2.1% (superseded A/B), +0.3%
and +3.8%; `guest-mem` +1.5%, +0.8% and +1.4%. One round of diagnosis, the profile cases at the tip (81b68e2e) and the
base, Mac mini M4, 14:49-14:54:

- `guest-hackbench32-int80-profile`: the tip ran 23.93 s, the base 25.73 s; busy 50.1 against 53.3 vCPU-s, no bucket
  larger at the tip beyond 0.2 vCPU-s (`abort` 5.37 against 5.18, `tlb` 0.073 against 0.052; the code TLB is saved
  55,602 times and restored 2,196, 12,293 entries: nothing to gain, nothing to pay). The timing case's loss is not in
  natemu's work; its spread on the mini is about 4% (stage 2's hackbench at 1 vCPU, the same evening).
- `guest-mem-profile`, two pairs: busy 15.19 against 14.81 vCPU-s, then 14.96 against 14.81, with `shadow` + `abort`
  3.49 against 3.17, then 3.36 against 3.21, the event counts level; `k1.page_fault_us` 205 against 160 ms. The same
  session with one slot (`NATEMU_PCID_SLOTS=1`, the tip): `guest-mem` 6.456 s, the tip 6.528, the base 6.375; busy
  14.74. So about 1% of `guest-mem` is the slots' shadow work (each event a little dearer, none more often: a
  sub-pool per slot touches more memory than the one hot pool prefix a single slot reuses), not the code TLB (`tlb`
  +4 ms). No cheap rule removes it; left as a lead (a shared free list of table pages).

## PTI's cost (Mac mini M4, the same session)

The four PTI cases (the kernel's default mitigations and `pti=on`; `speedometer-natemu-pti` one boot; each confirms
"Mitigation: PTI" for Meltdown) against their `mitigations=off` twins above, at the base (no PCID presented: every
system call's two CR3 loads flush) and at the tip (PCID: they keep both copies' shadows and code TLBs).

| Case | off, tip | PTI, base | PTI, tip | PTI's cost, base | PTI's cost, tip |
|---|---:|---:|---:|---:|---:|
| `hackbench` (s) | 11.18 | 620.2 | 561.8 | 56x | 50x |
| `build` (s) | 6.36 | 20.54 | 16.60 | 3.2x | 2.6x |
| `mem` (s) | 6.53 | 113.3 | 109.6 | 17x | 17x |
| Speedometer (score, higher is better) | 3.55 | 1.28 | 2.04 | -64% | -42% |

PCID halves Speedometer's loss to PTI and takes a fifth off the build's, little of hackbench's and mem's. Where a PTI
system call's time goes, `guest-hackbench-pti-profile` (the tip 81b68e2e, Mac mini M4; 616 s, 64.8M CR3 loads, 63.4M of
them restoring the PCID's slot, h 0.98): `guest` 389 vCPU-s, `miss` + `lookup` 256, `shadow` + `abort` 379, `tlb` 85,
`link` 67. Per CR3 load: 3.9 us of dispatcher misses (2.12G listed L1 entries emptied, 33 a load, and as many
dispatcher misses: the user L1 tables are not per slot), 5.9 us of shadow faults (with PTI Linux maps its own image
non-global: the kept half's non-global shadows, listed or past the list a full reset, go at every load and fault back
in), 1.3 us for the switch itself (the code TLB's save and restore, 3 entries a load). The two not built pieces of the
design are what is left: user L1 tables per slot (design 2.4) and the kept half per slot for PTI guests (pcid-plan
3.6's split by top-level entry).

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
