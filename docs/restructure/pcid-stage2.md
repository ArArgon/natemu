# PCID stage 2: shadows kept per PCID (one-ASID slots)

Status: December 1, 2026, branch `exp-pcid-stage2` (stage 1, [pcid-stage1.md](pcid-stage1.md), merged with
`exp-shadow-ipa`). Stage 2 of [pcid-design.md](pcid-design.md) section 5, steps (a) and (b); (c) distinct ASIDs and (d)
chunks not built (below).

## What it does

- **Slots** (`crates/abi/src/shadow.rs`, `Space::switch`): K per vCPU (`NATEMU_PCID_SLOTS`, default 8; 1 is the layout
  before PCID, every CR3 load empties it). Each slot has a fixed sub-pool of the shadow pool (K equal parts of three
  quarters of it; the kept half, the supervisor space's upper half, keeps the last quarter and stays one per vCPU, shared
  by every slot). The roots stay the fixed window pages: a slot not current has its root entries saved in its sub-pool's
  first page (and its compat level-1 copies in its record), its tables unlinked.
- **One-ASID form** (design 2.2's "shared-ASID mode", step (b)): every switch invalidates the vCPU's three ASIDs after
  its stores, so the Arm TLB never holds a slot not current, and a slot not current is walked by nothing. Dropping one is
  forgetting its record.
- **A CR3 load** (`execution::tlb_load`): the code side goes as at every load (stage 2 keeps it); the kept half's
  non-global shadows go (listed, as before); with bit 63 and a slot holding the PCID, its tables stay (kept current, or
  restored); else the PCID's slot starts empty (bit 63 clear), or a free slot, else the least recently used other's.
- **Every invalidation of a waiting slot drops it whole**: INVPCID types 0 and 1 naming it and type 3; every full reset
  (paging controls, MTRR, remaps, peers' `SHADOWS`, a lossy writable map, pool capacity, the uncached list); a writable
  shadow of a frame turned code found in it (the writable map's entries carry their slot and an epoch per slot; a peer's
  `DROPS` the same); an INVLPG or #PF of a 2 MiB region where a slot holds a global translation outside the kept half
  (design 2.7's filter, also set by every all-ones and ROM shadow, whose leaf's G the install does not see). The filter
  is the slot's own: saved in its record at a switch, loaded with it, and cleared only with the slot's tables (an empty,
  a drop, a reset). That is sound because a bit can only be stale in the safe direction: it says the slot may hold a
  global translation in that region, and while the tables it describes are kept nothing of them goes without the bit;
  when they go, the bit goes with them.
- **Capacity**: a full sub-pool empties its own slot and retries once; a full kept half (or a second failure) resets
  everything, as before.
- A UC page shadowed for a step goes before the switch (it is in the outgoing slot).
- Counters `k1.pcid.switch` (kept, restored, emptied, new, evicted, reset, unsaved, drops by cause, capacity) and the
  perf summary's installs and aborts per load. MODE 60 (59 is `exp-shadow-ipa`'s).

## Tests

`tests/system` (`run_pcid.py`, `NATEMU_PCID_SLOTS=8`): stage 1's five cases now run with slots (their checks of a
no-flush load accept either frame where the SDM does, so they exercise retention), with stage 2 checks added to
`pcid-invpcid` (types 0 and 3 under another PCID before a no-flush load) and `pcid-pcide` (nothing of before PCIDE 1 to
0 comes back); new: `pcid-recycle` (10 PCIDs on 8 slots; `pool`: a 704-page pool, slots filling), `pcid-root-swap`,
`pcid-global` (`high`, `low`), `pcid-nonglobal-kept`, `pcid-smc` (`base`, `peer`, `kept`, `user-upper`), each with a
`-mutated` twin; `pcid-smp` (`shared`, `swap`: 2 and 4 vCPUs switching PCIDs over shared tables, a peer's write
dropping a waiting slot) and `pcid-compat` (32-bit user code under a no-flush load, its compat level-1 copies saved and
restored); `pcid-flush-one-slot` and `pcid-invpcid-one-slot` (`NATEMU_PCID_SLOTS=1`: the same oracles with every load
emptying). Unit tests: the slot machinery and the writable map's slots (`shadow.rs`, `writers.rs`). Resident mutations:
`tests/system/run_pcid_mutations.py`.

## Profile (Mac mini M4, one boot each, December 1)

Debug case `speedometer-profile` and its `-fa-off` twin: base `exp-shadow-ipa` cd28158a; stage 2 (b) as first measured
(82106394), and after the review's fixes (16ed5115: a slot's root entries up to 255, not 20; a reset keeps the current
slot's PCID; a full sub-pool empties its own slot).

| | base | (b) 82106394 | (b) 16ed5115 |
|---|---:|---:|---:|
| busy vCPU-s (every bucket but `halted`) | 154.1 | 148.4 | 148.0 (-4.0%) |
| `shadow` + `abort`, vCPU-s | 9.08 + 5.89 = 14.97 | 7.16 + 4.16 = 11.32 | 6.11 + 3.84 = **9.95** (-5.02, -34%) |
| shadow aborts | 13.20M | 9.03M | 8.21M (-38%) |
| CR3 loads | 69,834 | 69,078 | 67,618 |
| loads restored / emptied / new / evicted / unsaved | | 51,022 / 17,591 / 465 / 0 / 2,507 | 52,474 / 14,634 / 510 / 0 / 0 |
| h (bit 63 to a held PCID) | | 0.77 | 0.78 |
| aborts per CR3 load | 189 | 131 | 121 |
| installs after held loads (stage 1: 8.48M, its own base) | | 4.49M | 3.38M |
| `miss` + `lookup` (the code side, unchanged) | 22.53 | 22.39 | 21.99 |
| `tlb` bucket (the switches) | 0.187 | 0.184 | 0.188 |
| pool evictions / capacity empties / full shadow resets | 0 / - / 238 | 0 / - / 178 | 0 / 0 / 202 |
| slots dropped: INVPCID / writable shadow of a code frame / global filter | | 0 / 64 / 0 | 0 / 104 / 0 |
| fault-around neighbours installed | 130.9M | 75.5M | 61.5M |
| fault-around's used share, (retries off - on) / neighbours | 11.2% | 16.0% | not measured |
| `shadow` + `abort` with fault-around off | 15.28 | 12.22 | not measured |

Linux never reloads the current PCID with bit 63 (`kept` 0): every keep is a restore of another slot.

**Stop rule** (design section 5: revert if `shadow` + `abort` fall by less than half of h x stage 0's refill time):
stage 0's 11.94 vCPU-s (rented M4, the old base) x 0.78 = 9.3, half 4.7: the fixed stage 2 removes 5.02. Measured
against this base's cost of a fault instead (1.13 us, 14.97 vCPU-s over 13.2M aborts: stage 0's 6.44M refills are 7.3
vCPU-s here), half of h x that is 2.8. **Go**, by either reading.

**Fault-around** after PCID: its neighbours live longer (used share 11% to 16%), but its fill still costs about what it
saves on Speedometer (`shadow` + `abort` 11.32 on, 12.22 off at 82106394; the `guest` bucket aside). Not retuned here.

## Step (a): level, and the hackbench question

Step (a) is the slot machinery with one slot (7f25cab6, `PCID_SLOTS_DEFAULT` 1): every load empties the slot, stage 1's
behaviour. `guest-hackbench-profile` (1 vCPU, Mac mini M4, the same session, 05:53-05:55): busy 24.88 vCPU-s at the base,
25.01 at (a), 24.87 at (b) 16ed5115; `shadow` + `abort` 0.30 / 0.29 / 0.31; `tlb` 0.049 / 0.047 / 0.069 (b's switches:
76k loads, 0.26 us each). Linux with PCID makes about 2% more CR3 loads and a third fewer global flushes (INVPCID type 2
in place of CR4.PGE toggles); h is 0.16 there (160 processes on six PCIDs). Its timing case beside each profile: 11.36,
11.81 (+4.0%), 10.93 (-3.8%) s; in the A/B below, (a) +4.5% and (b) +6.2% an hour earlier; in stage 1's diagnosis pair
on the same base -0.7%. So `guest-hackbench` at 1 vCPU swings by about 4% between back-to-back runs on the mini this
evening, both ways, while the profile build's resident work is level: no loss of natemu's to find, and none of Linux's
PCID paths costs measurably.

## A/B (Mac mini M4, one session, 04:07-05:49, December 1)

One run a side, base cd28158a (`TESTKIT_BENCH_AT`), step (a) 7f25cab6 (the 1-vCPU and 4-vCPU groups only), step (b)
82106394. Seconds of one boot's first run, lower is better, unless the row says otherwise.

| Case | base | (a) | (b) | (b) change |
|---|---:|---:|---:|---:|
| `guest-build` | 6.375 | 6.468 | 6.388 | +0.2% |
| `guest-startup32` | 5.034 | 5.006 | 5.076 | +0.8% |
| `guest-mem` | 6.515 | 6.521 | 6.485 | -0.5% |
| `guest-sqlite32` | 5.565 | 5.591 | 5.525 | -0.7% |
| `guest-hackbench` | 10.987 | 11.480 | 11.663 | +6.2% (see above: about 4% run to run) |
| `guest-hackbench32-int80` | 26.504 | 26.070 | 26.095 | -1.5% |
| `guest-7zip` | 3.686 | 3.694 | 3.624 | -1.7% |
| `guest-locks` | 3.436 | 3.718 | 3.502 | +1.9% |
| `guest-hackbench-pti` (the PTI canary) | 617.0 | 637.1 | 594.6 | -3.6% |
| `guest-build`, 4 vCPUs | 3.028 | 3.043 | 3.061 | +1.1% |
| `guest-hackbench`, 4 vCPUs | 3.509 | 3.605 | 3.350 | -4.5% |
| `guest-locks`, 4 vCPUs | 5.921 | 6.043 | 5.892 | -0.5% |
| `guest-scimark`, composite Mflops (higher is better) | 3,388 | | 3,498 | +3.3% (FFT bimodal) |
| `speedometer-natemu`, score (higher is better, median of 3) | 3.502 | | 3.547 | +1.3% |
| `desktop-kde-browser`, Speedometer in Chromium (higher is better) | 4.41 | | 4.57 | +3.8% |
| `desktop-kde-browser`, the boot | 232.3 | | 222.1 | -4.4% |
| `desktop-kde`, the boot | 144.1 | | 140.0 | -2.8% |

`guest-locks` at (a), +8.2%, is that case's own noise: (a) changes nothing on its path (one address space, no CR3
loads), and (b), which runs the same code, is +1.9%. The desktop windows (application starts, UI steps) swing by up to
35% either way between boots and are not read as a change.

## Not built

- **(c) distinct ASIDs per slot**: the one-ASID form refills the Arm TLB by hardware walk after every switch (the
  `tlb` bucket is level: 0.187 to 0.184 vCPU-s on Speedometer); distinct ASIDs need a root page per slot and `select`
  by root (design 2.2), and would save those walks only.
- **(d) chunk chains, in-place drops in other slots**: no eviction or capacity empty in the profiles to count, and
  slots dropped for a writable shadow of a code frame are about 100 a boot.

## Review

An independent review of 6b1380ab..82106394 (December 1) found three substantive points, all fixed in 03fb49c7: the
writable map's dedupe let a kept-half entry cover a slot's CPL 3 shadow of the same upper-half page (so `mark` could
miss it in a waiting slot; now exact entries only, case `pcid-smc user-upper`, mutation `kept-covers-slot`); all-ones
and ROM shadows of global leaves did not set the global filter (now every such install does); a full sub-pool reset
every slot (now it empties its own, design 2.2). Its minor points taken: a reset keeps the current slot's PCID. Its
leftovers, done in 26284f94: `GLOBALS` was one word for every slot, cleared only by a full reset (now each slot's own,
above); the break-before-make argument at the switch (nothing at EL1 makes an access to a guest address between the
root stores and the ASID invalidation, which removes any conflicting entry before the `eret`) is a comment at
`Space::switch`; `pcid-smp` and `pcid-compat` were added (mutations `writer-elsewhere-ignored-smp`,
`compat-not-unlinked`, `globals-not-saved`); the one-slot cases run the stage 1 oracles at `NATEMU_PCID_SLOTS=1`.

A defect both reviews missed, found by `--tier smoke` at stage 3 (`io-coverage`): a load that resets every shadow left
the current slot labelled with the outgoing PCID, so another process's shadows came back at that PCID's next no-flush
load (fixed in 1ee9923c, then by labelled resets; check mode added to catch the class:
[pcid-stage3.md](pcid-stage3.md#the-wrong-pcid-bug-of-stage-2-and-check-mode)). The profile and A/B above are of the
defective build; stage 3's page has them again at the fixed tip.

Stage 3 (the code side per slot) continues on this branch: [pcid-stage3.md](pcid-stage3.md).
