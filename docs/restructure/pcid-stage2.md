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
  (design 2.7's filter, also set by every all-ones and ROM shadow, whose leaf's G the install does not see).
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
`-mutated` twin. Unit tests: the slot machinery and the writable map's slots (`shadow.rs`, `writers.rs`). Resident
mutations: `tests/system/run_pcid_mutations.py`.

## Profile (Mac mini M4, one boot each, December 1)

Debug case `speedometer-profile` and its `-fa-off` twin: base `exp-shadow-ipa` cd28158a, stage 2 (b) 82106394.

| | base | stage 2 (b) | change |
|---|---:|---:|---:|
| busy vCPU-s (every bucket but `halted`) | 154.1 | 148.4 | -5.7 (-3.7%) |
| `shadow` + `abort`, vCPU-s | 9.08 + 5.89 = 14.97 | 7.16 + 4.16 = 11.32 | -3.65 (-24%) |
| shadow aborts | 13.20M | 9.03M | -32% |
| CR3 loads (h, the held share) | 69,834 | 69,078 (0.77) | |
| loads: restored / emptied / new / evicted / unsaved | | 51,022 / 17,591 / 465 / 0 / 2,507 | |
| installs after held loads (stage 1: 8.48M on its base) | | 4.49M | |
| aborts per CR3 load | 189 | 131 | |
| `miss` + `lookup` (the code side, as before) | 22.53 | 22.39 | |
| evictions (pool) | 0 | 0 | |
| fault-around neighbours installed | 130.9M | 75.5M | |
| fault-around's used share, (retries off - on) / neighbours | 11.2% | 16.0% | |
| `shadow` + `abort` with fault-around off | 15.28 | 12.22 | |

`unsaved`: loads whose outgoing slot held more than 20 root entries (the record's limit then; a browser's address spaces
spread over many 512 GiB regions), which the review fix moved to 255 in the sub-pool's save page: those loads now keep
their slot too (not measured).

Stop rule (design section 5): revert if `shadow` + `abort` fall by less than half of h x stage 0's refill time. Stage 0
counted 11.94 vCPU-s of refills on the rented M4 at the old base (1.85 us an entry); h x that is 9.2, half 4.6, against
3.65 measured: literally under. On this base a shadow fault costs 1.13 us (14.97 vCPU-s over 13.2M aborts, against
1.39-1.85 before `exp-shadow-ipa`), so stage 0's 6.44M refills are 7.3 vCPU-s here; h x that is 5.6, half 2.8, which
3.65 passes. The decision is the coordinator's (both readings above).

Fault-around after PCID: its neighbours live longer (used share 11% to 16%), but its fill still costs about what it
saves on Speedometer (`shadow` + `abort` 11.32 on, 12.22 off; the `guest` bucket aside). Not retuned here.

## A/B

(Below.)

## Not built

- **(c) distinct ASIDs per slot**: the one-ASID form refills the Arm TLB by hardware walk after every switch (the
  `tlb` bucket is level: 0.187 to 0.184 vCPU-s on Speedometer); distinct ASIDs need a root page per slot and `select`
  by root (design 2.2), and would save those walks only.
- **(d) chunk chains, in-place drops in other slots**: no eviction or capacity reset in the profiles to count.
