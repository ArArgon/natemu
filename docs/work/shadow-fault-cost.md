# Where a shadow page fault's cost goes, and what would cut it (experiment, December 1, 2026)

Status: an experiment on branch `exp-shadow-cost` (base `main` 84203313), not for landing. Every number here is labelled
with its case and machine. The M2 Max numbers are profiles: `perf` resident, one boot each. They show direction only. The
deciding A/B runs on the rented M4 (section 6). PCID is out of scope: CR3-load refills are counted, not attacked.

## 1. Method

- **Instrumentation** (commits `eb644cbc`, `f3a3615a`, in the `perf` resident only). `crates/runtime/src/perf.rs`
  `fstudy` times each stage of a shadow-miss abort with CNTVCT (24 MHz). Averages over millions of events resolve well
  below one tick. It also counts the kinds of fault. The values go into `Control::pcid_study`'s slots, widened from 28
  to 32 for the experiment. Those slots are zero in every build without `pcid-study`, and the host prints them as
  `k1.pcid_study`. `tests/bench/guest_userland.py` `shadow_study()` sums them per case, and `run_speedometer.py` adds the
  sum to `result.json`. The instrumentation hardly changes what it measures. On Speedometer the shadow bucket is
  1306-1348 ns per entry with it, against 1337 ns in an uninstrumented run of a November 30 tree (same case, same Mac).
- **Cases**:
  - existing: `speedometer-profile` (4 vCPUs) and `guest-mem-profile`, `guest-startup32-profile`,
    `guest-hackbench32-profile` (1 vCPU);
  - added here: `guest-build-profile` and `guest-hackbench-profile` (1 vCPU), and `-fa-off` twins of
    `speedometer-profile`, mem, build and startup32 (`--natemu-set debug.fault_around=off`).
- **What is not in the breakdown.** The 1-vCPU cases include the boot: about 400 k of their translations, with the
  2 MiB-leaf, upgrade and code-write counts that every case shares. The gate itself (exception entry, the register save,
  the `eret`) is charged to the `guest` bucket. Its cost comes from `guest-coldtrip-profile` in the
  [trip-cost plan](../restructure/trip-cost-plan.md) section 11 (M2 Max, November 24): 54 ns gate and about 33 ns cold state per trip.
  An abort also copies the 800-byte frame (an estimate of 10-15 ns, from the same plan). That case could not be
  re-run here: on `main` its runner rejects the `--natemu-set` options the bench harness now passes. This is a
  framework defect, not fixed here.

## 2. One shadow fault, stage by stage (M2 Max, experiment)

ns per shadow abort for the rows down to "pending invalidations", and for "return". ns per translation for the other
rows. A translation is one page walked: an abort translates 1.0-1.1 pages. Runs: `20261201-020121-144b` (Speedometer)
and `20261201-020116-f85e` (the others), fault-around on (16 pages, the default).

| Stage | Where | Speedometer | mem | build | hackbench | startup32 |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| gate, frame copy | `gates.S`, `finish` (guest bucket) | ~65-70 | ~65-70 | ~65-70 | ~65-70 | ~65-70 |
| state record load | `aborted`: `load()` | 34 | 30 | 32 | 34 | 31 |
| block and site search | `cache::block_at`, site binary search, syndrome checks | **237** | 46 | **132** | 86 | 78 |
| pending invalidations | `cache::drain`, barrier, `finish_invalidations` | 20 | 15 | 19 | 20 | 18 |
| no-progress shadow walk | `tables::descriptor` | 20 | 10 | 16 | 15 | 16 |
| the rest before the walk | RF and tail checks, `access_aborted`'s checks, `perf` charges | 84 | 81 | 78 | 79 | 81 |
| guest walk | `paging::walk`: 4 levels, code-page observer, A/D compare-exchange | 71 | 44 | 50 | 70 | 42 |
| checks | memory type, writable-on-read protocol, old descriptor | 63 | 18 | 31 | 48 | 32 |
| install | `install`: split wait, `tables::install`, reverse map | 231 | 134 | 97 | **348** | 89 |
| of which `tables::install` | AT S1E1R + ISB, shadow leaf walk (table zeroing when new), store, `dsb; isb` | 205 | 128 | 82 | 332 | 78 |
| of which AT S1E1R | `tables::native` (per call; also once per neighbour) | 35 | 25 | 25 | 34 | 26 |
| fault-around fill | `fault_around::fill` | **910** | 155 | **197** | 155 | 81 |
| of which the scan | `valid_slots`, then per neighbour: PTE, memory type, split lock, AT, writable protocol | 743 | 143 | 163 | 138 | 73 |
| return | 2nd `descriptor`, `write_record`, `resume` (`post_pending`, `select`) | 74 | 27 | 49 | 64 | 48 |
| **buckets: `abort` + `shadow`, per abort** | | **1,861** | **636** | **818** | **995** | **652** |

Shares of each case's busy vCPU time (every bucket but `halted`, boot included):
- Speedometer: `abort` + `shadow` are 26.8 vCPU-s of 213. The second boot, `20261201-022720-7c0b`, gave 27.0.
- mem: 5.0 of 20.7 s.
- build: 0.52 of 18.6 s.
- hackbench: 0.53 of 31.0 s.
- startup32: 0.25 of 16.6 s.

**What the stages say:**
- **Speedometer.** Fault-around's fill is half of every abort. The block and site search comes second (a large JIT
  code footprint: the `pc_hints` table misses, and each probe of the chunk's binary search misses the cache). Then
  come the install and the fixed resident entry and exit: about 230 ns of load, drain, checks and return.
- **mem.** Many upgrades (24% of translations: a read installed read-only, then a write) make the install expensive.
  Each upgrade's `tables::install` is 358 ns: break-before-make with a TLBI.
- **hackbench.** The install is dominated by zeroing new shadow table pages. After each CR3 load the next fault in each
  2 MiB region allocates a leaf table, and `Space::allocate` zeroes it with 512 volatile stores.
- **The AT.** Every install and every neighbour pays AT S1E1R + ISB + MRS PAR_EL1: 25-35 ns, and 94 ns per call in
  Speedometer with fault-around off (no warm neighbour walks). Speedometer makes 151 M of these per boot: about
  5.3 vCPU-s.

## 3. What the faults are (counts per boot, same runs)

| | Speedometer | mem | build | hackbench | startup32 |
| --- | ---: | ---: | ---: | ---: | ---: |
| shadow aborts | 14.40 M | 7.88 M | 0.64 M | 0.53 M | 0.38 M |
| translations | 14.64 M | 7.93 M | 0.70 M | 0.58 M | 0.43 M |
| first touch (no shadow before) | 86% | 44% | 69% | 88% | 67% |
| upgrade, read-only to writable | 0.1% | 24% | 0.2% | 0.3% | 0.3% |
| walk faulted: guest #PF delivered, retried later | 5% | 31% | 22% | 1% | 19% |
| A/D compare-exchanges by walks | 1 k | 2.49 M | 1 k | 3 k | 1 k |
| code-page writes (a write or A/D update into a translated page) | 57 k | 2 k | 2 k | 2 k | 2 k |
| walks lost to A/D races (contended) | 0 | 0 | 0 | 0 | 0 |
| demand installs from 2 MiB guest leaves | 1.47 M (10%) | 0.41 M | 0.28 M | 0.23 M | 0.22 M |
| CPL 3 installs | 75% | 66% | 34% | 34% | 22% |

- **First touch and refills.** "First touch" means no shadow existed. Most of Speedometer's are refills after CR3 loads
  (81 k loads, about 175 aborts per epoch). The PCID work's study puts that at about half. The rest are fresh pages.
- **A/D updates.** They are nearly free. Only mem's walks write A or D bits, at about one per delivered #PF: the guest
  kernel sets them itself. They cost about 20 ns each, 0.05 s per boot.
- **Code pages and contention.** Write-protect (code-page) faults are 0.4% of translations at most. No walk lost an
  A/D race.

**Fault-around: neighbours installed against retries saved.** The `-fa-off` twins give the retries without the fill.
A neighbour that is used saves one retry, so the share of neighbours used is (retries off − retries on) / neighbours:

| | neighbours installed | retries on / off | neighbours used | `abort` + `shadow` on / off |
| --- | ---: | ---: | ---: | ---: |
| Speedometer | 138.7 M (10.9 per fill, 68% writable) | 12.57 M / 28.08 M | **11%** | 26.8 / 24.0 vCPU-s |
| mem | 9.40 M | 5.44 M / 13.07 M | **81%** | 5.0 / 6.5 s |
| build | 1.37 M | 0.48 M / 1.05 M | 42% | 0.52 / 0.70 s |
| startup32 | 0.21 M | 0.29 M / 0.42 M | 63% | 0.25 / 0.26 s |

Why Speedometer's neighbours go unused: on Speedometer the fill costs more than it saves. Its `guest` bucket is 1.5 s
lower with the fill (90.8 against 92.3 vCPU-s: fewer trips), so the net cost is about 1.3 vCPU-s. Its neighbours mostly
die unused at the next CR3 load. Speedometer averages about 1,700 neighbours installed per CR3 epoch. A process's
non-global user shadows go at every CR3 load, and Firefox runs many processes per vCPU. With PCID keeping those shadows
across switches, the same neighbours would live long enough to be used. The fill's value therefore depends on PCID and
should be measured again once PCID lands.

## 4. Fixes, ranked

The gains are vCPU-s per boot of the profile cases above, from the stage costs. They are estimates unless a row says
measured. "Non-PCID" means the shadow cost that stays once PCID removes the CR3 refills: about half of Speedometer's.

| # | Fix | Speedometer | mem / build / hackbench / startup32 | Complexity | Notes |
| --- | --- | --- | --- | --- | --- |
| 1 | **IPA by arithmetic instead of AT S1E1R** (`Control::ram_ipa`), and **no ISB in `publish`** (the `eret` synchronizes). **Built**, section 5 | measured: `shadow` 18.99 → 14.20 (-4.8, -18% of `abort` + `shadow`) | measured: mem 3.25 → 2.70; build 0.30 → 0.24; hackbench 0.36 → 0.31; startup32 0.13 → 0.11 | about 60 lines | Sound. See 5. Applies to the PCID and non-PCID shares alike: every install and neighbour pays it |
| 2 | **Fault-around sized to the epoch.** For example, no fill or W = 8 while the vCPU's CR3 load rate is high (U6's `LowCr3` already measures it), or a per-vCPU hit-rate feedback | up to about 7 for an oracle (keep the 15.5 M saved retries at about 70 ns per used neighbour instead of 9.8 s of fills); realistically 2-4 | none on mem (81% used); a rate rule must keep mem's and build's fills | a day for the rate rule; more for feedback | After PCID the epochs lengthen and this rule matters less: decide it after PCID |
| 3 | **Cheaper neighbours**: one split-lock check per fill (an "any split lock held" word, not three SeqCst loads per neighbour); the memory type once per fill when MTRRs cover the 2 MiB region uniformly; the writable bits set with one RMW per mask word, then `translated` checked once per page | 2-4 (71 ns per neighbour after fix 1, about 45 of it the scan, × 137 M) | mem 0.3, build 0.05 | 1-2 days | The writable protocol's order (bit, then `translated`) must hold per page in the batched form: needs a written argument and the `fa-fill-*` mutations |
| 4 | **Block and site search in O(1)**: an owner map of the code area (block id per 64-byte line, kept by placement and relocation), or a site hint beside `pc_hints` | about 2.2 (237 → about 80 ns × 14.4 M) | mem 0.1, build 0.06 | 2-3 days (store layout, relocation, `block_at` oracle checks) | Also speeds every other resident entry that calls `block_at` |
| 5 | **Lean EL1 path for a plain miss**: first touch, 64-bit code, A = 1 (and D = 1 for a writable install), WB RAM, no split lock, no pending record word, leaf table present. Handled before the frame copy and `load`, with no `aborted` classification | 4-6.5 (saves about 300-450 ns of each 14.4 M) | mem about 2 of 5; build 0.25 | 1-2 weeks + review | Needs the site's intent (an RMW load is walked as a write). Without the site lookup it may install read-only only and let the store fault (exact, since no A/D bit is written), but it loses writable-on-read. It also skips `drain`: a peer's request then waits for the doorbell IRQ after the `eret`, which needs review against the mark and shootdown protocol |
| 6 | **DC ZVA for new table pages** (`Maintenance::zero_table`). **Built**, measurement pending (section 5) | estimate 0.5-1 | hackbench 0.1 (install 271 ns, of which about 230 is the zeroing) | 30 lines | Sound: the page is unlinked until the publish that links it |
| 7 | Upgrade without break-before-make: a read-only → writable change of AP only, then TLBI | small | mem about 0.3 (1.93 M × about 150 ns) | 1 day | Arm permits AP-only changes without a break. The TLBI stays: a stale read-only entry would refault into the no-progress halt |
| 8 | 2 MiB shadow blocks for 2 MiB guest leaves (read-only blocks for the kernel's direct map) | ≤ 1.4 (1.47 M demand installs + 2.2 M neighbours) | ≤ 0.1-0.3 | large | Writes to any page of the block split it (break-before-make of an L2 entry). Writable blocks need 512 writable bits and drops by region, and every frame untranslated |
| 9 | Batched A/D updates | none (1 k) | mem ≤ 0.05 | n/a | Not worth building: walks almost never write A/D |

**Unsound or impossible:**
- Hardware A/D (FEAT_HAFDBS) standing in for x86 A/D. An Arm descriptor's AF and DBM are not the guest's PTE bits:
  the guest must see A and D in its own tables when the access happens.
- Installing a neighbour with A = 0 or writable with D = 0. x86 sets A before caching a translation and D before the
  first write (SDM Vol.3 4.8).
- Keeping non-global shadows across a CR3 load without PCID tags.
- Skipping the writable-bit-then-`translated` order, or the code-page observer on A/D writes. Either breaks cross-vCPU
  code coherence.
- Dropping the no-progress test. It is the containment for an install that does not cure the fault.

## 5. Prototype: arithmetic IPA, no publish ISB, DC ZVA

Branch `exp-shadow-ipa` from `main`:

- **`1ce92343`, arithmetic IPA.** The host maps the whole backing at one IPA range (`hv_vm_map(base, IPA, bytes)`)
  and the alias's low and high RAM spans at `ram_offset + gpa`. A RAM page's IPA is therefore a constant plus its
  address. At start the resident checks the constant with AT on the end pages of each span, and sets
  `Control::ram_ipa`. If a check fails, `ram_ipa` stays 0 and every page goes through AT, as before. Mapped regions,
  firmware and ROM keep AT.
- **`c94d094e`, no ISB in `Tlb::publish`.** A publish only makes empty slots valid, and nothing at EL1 translates a
  guest address through the shadow tables. The `eret` is the context synchronization event: SCTLR_EL1.EOS is checked at
  start, the same argument as [isb-eret](../restructure/isb-eret.md). The removal rests on that architectural argument alone: no test
  case can show a missing ISB on Apple hardware, which may synchronize sooner than the architecture requires.
- **`cd28158a`, DC ZVA zeroing of new table pages.**

Profile with the first two on the study branch (`exp-shadow-cost-fix`; M2 Max, runs `20261201-020641-c6b1` and
`-f0ec`; experiment):

| | `tables::install` per translation | fill per translation | `shadow` bucket | ATs per boot |
| --- | --- | --- | --- | --- |
| Speedometer | 205 → 118 ns | 910 → 680 ns | 18.99 → 14.20 vCPU-s | 151 M → 16 |
| mem | 128 → 80 ns (first installs 34 ns) | 155 → 123 ns | 3.25 → 2.70 s | 14.9 M → 4 |
| build | 82 → 39 ns | 197 → 151 ns | 0.30 → 0.24 s | 1.9 M → 4 |
| hackbench | 332 → 271 ns | 155 → 133 ns | 0.36 → 0.31 s | 1.0 M → 4 |

The `abort` buckets did not move, as expected. Every boot ran to its end with its checks. On `exp-shadow-ipa` the
narrow check `tools/natemu-test run tests/system -k "fa-fill or shadow or writable"` passed (23 cases, M2 Max, run
`20261201-023629-ea43`). No wider tier has run: it is a prototype.

**A/B on the M4** (bench cases `guest-mem`, `guest-build`, `guest-hackbench`, `guest-startup32` at 1 vCPU and
`speedometer-natemu`; base `TESTKIT_BENCH_AT=84203313`, change `exp-shadow-ipa` `cd28158a`; one run a side): see
section 6.

## 6. M4 results (Mac mini M4 rented, `gate1`; December 1, 2026)

**Profiles: the study branch against the study branch with all three fixes** (`exp-shadow-cost` against
`exp-shadow-cost-fix3` = `f19e247f`; runs `20261201-023430-d599` and `-31ce`; experiment). The DC ZVA zeroing shows
in hackbench's install:

| | `tables::install` per translation | `shadow` per entry | `shadow` bucket |
| --- | --- | --- | --- |
| hackbench | 255.5 → 77.4 ns | 462.8 → 301.6 ns | 0.26 → 0.17 s |
| build | 59.3 → 19.2 ns | 315.6 → 248.0 ns | 0.22 → 0.17 s |

**A/B, default resident** (base `TESTKIT_BENCH_AT=84203313`, change `exp-shadow-ipa` `cd28158a`; one run a side, the
first run of each boot). The noise is the known spread of repeated runs on this M4 ([u7-numbers](../restructure/u7-numbers.md)):

| case | base (run) | change (run) | difference | noise | verdict |
| --- | ---: | ---: | ---: | ---: | --- |
| `guest-mem`, 1 vCPU, s | 6.437 (`023000-3d60`) | 6.063 (`023815-7387`) | -0.374 (-5.8%) | ±0.112 | **better** |
| `guest-build`, 1 vCPU, s | 6.113 (`025412-2745`) | 6.068 (`025552-07f3`) | -0.045 (-0.7%) | ±0.102 | level |
| `guest-hackbench`, 1 vCPU, s | 10.643 (`025412-2745`) | 10.762 (`025552-07f3`) | +0.119 (+1.1%) | ±0.305 | level |
| `guest-startup32`, 1 vCPU, s | 4.848 (`025412-2745`) | 4.783 (`025552-07f3`) | -0.065 (-1.3%) | ±0.007 | **better** |
| `speedometer-natemu`, score (median of 3 boots) | 3.677 (`025656-5739`; 3.64-3.70) | 3.716 (`030121-4717`; 3.70-3.83) | +0.039 (+1.1%) | ±0.11 | level |

Both of mem's passes moved: 6.184 → 5.887 s in the second. Its phases moved too: `vm` 1.289 → 1.217 s, `mmap`
2.331 → 2.264 s, `fork` 2.817 → 2.582 s. The build and hackbench differences are within their noise, as the profiles
predicted: there the shadow buckets are 1-2% of busy time.

Speedometer's `abort` + `shadow` is about 12% of its busy time, and fix 1 takes about a sixth of that (the M2
profile). That is about 2% of busy time, below the score's noise from one run a side. The profile, not the score,
shows that the shadow bucket moved.

## 7. What next

The prototype is clearly positive on `guest-mem` (-5.8%) and `guest-startup32` (-1.3%), and level elsewhere. If it is
taken further, it needs:
- an independent review of the three soundness arguments: the linear IPA and its start check, the publish without ISB,
  and DC ZVA on unlinked tables;
- `tools/natemu-test run` (affected), then the gate.

Its commits are small and separate: `1ce92343`, `c94d094e` and `cd28158a` on `exp-shadow-ipa`.

The larger items are:
- fault-around sized to the CR3 epoch: decide after PCID lands;
- cheaper neighbours;
- the O(1) block and site search.

Each starts with its own profile on the M4.

## 8. Landing in batch4 (December 1, 2026)

An independent soundness review found no blocking defect, and `exp-shadow-ipa` goes into batch4. Its own commits after
`cd28158a` add the following, without rewriting the three above:

- **MODE 59.** `Control::ram_ipa` and `Control::ram_ipa_mode` are new.
- **`NATEMU_RAM_IPA=on|off|check`.** It is for tests only, and every driver reads it:
  - `off` keeps `ram_ipa` 0, so every guest-RAM page's IPA comes from AT, as before the fix;
  - `check` also makes the AT for every page the arithmetic serves, and stops `ram_ipa` (stop 88) on a mismatch.
- **Doc fixes.** `Maintenance::publish`'s doc no longer promises an ISB. `init_ram_ipa`'s doc now names the host's spans
  as the guarantee and its end-page probes as a sanity check.

The tests:

- **Host unit test `ram_alias_is_ipa_linear`.** Every 2 MiB alias descriptor of the low and high RAM spans maps
  `IPA + ram_offset + off`. It covers R = 4 MiB, 3 GiB and 3 GiB + 4 MiB, with and without firmware. A host whose high
  span is shifted by one block fails it.
- **`tests/system` `m1` `high-ram`.** At R = 3 GiB + 4 MiB, words preloaded at low RAM's last page and at high RAM's
  first and last page are read back, written and read again. It runs by default and under `check`.
- **`m1-ram-ipa-off` (smoke).** The `top-` and `high-ram` cases with every IPA from AT.
- **K1 `fa-fill-reuse`.** Table pages reused after a CR3 load must be zeroed:
  - 20 user regions' leaf tables are dirtied at indices 8, 40 and 511;
  - the PTEs are cleared and CR3 is reloaded;
  - index 0 is touched again in the same order;
  - then a #PF is expected at a first-pass address.

Mutations, each built from its own checkout and run through `tools/natemu-test` on the rented M4:

| mutation | caught by |
| --- | --- |
| `ram_offset` also accepts [3 GiB, 4 GiB): mapped regions taken for RAM | `mapped-load-store`: a stage-2 fault by default; stop `ram_ipa` under `check` |
| the high span's IPA one 2 MiB block off | `m1` `high-ram`: an unmapped IPA by default; stop `ram_ipa` under `check`. `m1-ram-ipa-off` passes under it: `off` bypasses the arithmetic |
| DC ZVA zeroes every fourth block (`zva-stride`) | `k1-c1` `fa-fill-reuse`: the last read succeeds (no #PF) at the default window, a stale link stops `shadow` with fault-around off; `fa-fill-invlpg` also fails (7 failures in all) |
| `zero_table` returns at once (`zva-early-return`) | `k1-c1`: `fa-fill-reuse`, `fa-fill-invlpg` and 98 other K1 rows (102 failures) |

`run_fault_around_mutations.py` lists the two DC ZVA mutations, with `fa-fill-reuse` as the program that must go red.
