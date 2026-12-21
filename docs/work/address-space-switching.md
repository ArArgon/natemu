# Address-space switching: requirements, measurements and design discussion

Draft, December 21, 2026. Requirements and early evidence for scaling CR3 switching across Windows and Linux; design remains open.

## Goal

Reduce data shadow refills, code dispatch/lookup refills, and hardware TLB maintenance across frequent `CR3` switches—with and without PCID, across idle and transient address spaces, and across many concurrent processes—within a bounded memory budget.

## Requirements

### Correctness and isolation

- **Exact x86 paging and TLB semantics.** Preserve SDM behavior for `MOV CR3` (with and without PCID), `INVLPG`, `INVPCID`, `#PF`, Hyper-V synthetic TLB flushes, paging-control/`PAT`/`MTRR` writes, `A`/`D` bit updates, device DMA into page tables, and self-mapped or aliased page tables.
- **Architectural isolation and containment.** Preserve x86 isolation across guest address spaces, privilege classes (supervisor, 64-bit user, 32-bit compat), distinct non-global kernel/session mappings, and different vCPUs sharing a physical core, while maintaining VM containment. EL0/EL1 placement of emulator and guest structures is negotiable as long as isolation and containment hold.
- **Code-write coherence.** Preserve exact self-modifying and cross-modifying code detection and writable-shadow shootdowns across all retained state.
- **Architectural only.** Behavior must depend only on x86 architectural state, with no OS-specific detection or special cases ([decisions.md](../design/decisions.md#scope-and-principles)). Do not rely on workload-specific layout quirks (such as assuming non-global kernel code sits in a single L0 slot or is shared across processes); any sharing must be a purely optional, validated optimization on top of sound per-address-space semantics.
- **Cover PTI / KVA Shadow naturally.** Guests running with kernel page-table isolation (Linux KPTI with or without PCID, Windows KVA Shadow) mark all kernel mappings non-global and switch between paired user/kernel `CR3`s on every syscall and interrupt, doubling active `CR3` count per process. The design should benefit PTI/KVA Shadow through the same general mechanism rather than treating it as a separate mode.

### Retention and scalability

- **Avoid cascading resets.** High counts of non-global upper-half/kernel pages should not force a full discard of global mappings and other retained address spaces in normal operation.
- **Coordinate data, code, and hardware TLB retention.** Reduce refills across data shadows (including fault-around), code dispatch/linking state, and Arm hardware TLB residency together so a cold layer does not cap gains in the others.
- **Reduce repeated work across shared non-global mappings and idle bounces.** Aim to avoid rebuilding identical non-global kernel/session mappings on every process switch or idle round-trip where a clean mechanism pays for itself.
- **Scale gracefully with active address spaces.** Support desktop-scale process working sets without starving large processes or letting transient/idle `CR3`s crowd out hot working sets.
- **Limit the blast radius of small invalidations.** Prefer dropping only the affected translations over discarding a whole retained address space (or all inactive slots) on small table edits or remote range flushes when the trade-off is net positive.

### Resource use and overhead

- **Bounded, proportional memory.** Cap total per-vCPU memory (shadow tables, validation state, code-TLB/dispatcher state) within the configured budget, avoiding fixed per-slot slices that waste memory on idle/tiny address spaces or starve large ones.
- **Decouple address-space retention from hardware ASID count.** Hardware ASID width varies across supported Macs (`ID_AA64MMFR0_EL1.ASIDBits`: **8-bit on M2 Max**, **16-bit on M4**), and vCPUs sharing a VMID require disjoint ASIDs—leaving only `31` ASIDs/vCPU at 8 vCPUs (and `3` at 64 vCPUs) on 8-bit hosts. Retention capacity (how many guest address spaces/working sets stay warm) must not depend on 16-bit ASIDs or static 1-to-1 ASID-per-slot assignment; hardware ASIDs should be probed and used dynamically over `(2^asid_bits - 1) / num_vcpus` as a bounded TLB-tag layer with clean rollover/fallback across 8-bit and 16-bit hosts and all vCPU counts.
- **Net win across switch rates.** Switch, validation, and invalidation overhead must stay low enough to improve high-churn switching without regressing single-process or low-CR3 workloads.

### How to judge success

- **Correctness:** Pass synthetic PCID and non-PCID tests covering remaps, permissions, `A`/`D` bits, self-maps/aliases, DMA, Hyper-V remote flushes, and SMP (with check-mode verification).
- **Diagnostics and regression:** Show clear gains on the standalone non-PCID non-global-kernel CR3 test proposed in [windows-performance.md](windows-performance.md#how-to-test-retention) (64 vs. >64 non-global upper-half pages, global-only bounce, cross-process non-global mappings, remapped page), with no regression on Linux `hackbench` and [context-switch handoffs](../dev/microbenchmarks.md#context-switches).
- **End-to-end validation:** Materially reduce matched CR3 refill time (shadow handling and miss+lookup) and direct TLB maintenance on Windows desktop drags and warm app launches.

---

## Baseline measurements (existing M2 Max Windows 10 captures)

Extracted from the December 20, 2026 M2 Max Windows 10 IoT Enterprise LTSC captures (`bdcba347`, 8 vCPUs, 8 GiB RAM, PCID off, 8 slots; raw captures from the investigation summarized in [windows-performance.md](windows-performance.md)):
- **Baseline (`LIST_MAX = 64`):** `rootcause` capture.
- **Raised upper-half list (`LIST_MAX = 384`):** `rootlimit` capture (same workload, only `shadow::LIST_MAX` raised from 64 to 384).

### 1. Whole-boot resident buckets and CR3/slot counters

| Metric | `LIST_MAX = 64` | `LIST_MAX = 384` | Notes |
| --- | ---: | ---: | --- |
| `cr3_loads` | 3,960,215 | 2,904,887 | Different run length (209 s vs. 185 s) |
| `pcid.switch.reset` (full shadow resets) | 21,015 | 161 | 130× fewer full resets |
| `pcid.switch.restored + kept` | 3,719,176 (93.9%) | 2,706,735 (93.2%) | Validated slot reuse |
| `pcid.switch.drop_invpcid` | 96,259 | 102,303 | **#1 slot killer** — Hyper-V remote TLB flushes (`hv.rs`) |
| `pcid.switch.evicted` (8-slot LRU) | 28,653 | 34,397 | Real 8-slot LRU evictions |
| `pcid.root_cache.kept` | 3,719,176 | 2,706,735 | **99.26% hit rate** when a slot is found |
| `pcid.root_cache` misses (`l1`/`l2`/`l3`/`l4`/`mixed`/`unretainable`) | 2,614 / 4,040 / 230 / 173 / 4,825 / 318 | 3,568 / 10,395 / 248 / 269 / 5,330 / 440 | Total 20,250 misses (0.74%) at `LIST_MAX = 384` |
| `pcid.code.saves` / `restores` | 1.87M / 1.75M | 1.38M / 1.27M | Copied **265M / 281M** `CTLB` entries (~200/restore) |
| `unified.l1_emptied.cr3` | 34.26M | 38.31M | Direct non-global L1 entries wiped on CR3 |
| `pcid.installs.flush` (demand shadow installs) | 46.40M | 41.26M | Still high even with 161 resets |
| Resident `miss + lookup` (% of busy) | 82.3 s (21.8%) | 89.1 s (22.3%) | 98.6% of drag CR3 refills are kernel (`win32k*`, `cdd.dll`) |
| Resident `shadow + abort` (% of busy) | 56.1 s (14.8%) | 53.5 s (13.4%) | Non-global upper-half still unmapped every switch, no fault-around |
| Resident `tlb` bucket (% of busy) | 15.4 s (4.1%) | 13.5 s (3.4%) | ~4.65 µs/load (`validate`, `tlbi aside1`, `ctlb_save/restore`, `l1` clear) |

### 2. Distinct CR3 working sets and per-vCPU LRU hit rates

From the zero-drop `MOV CR3` event stream across drag and warm Explorer launch windows:

| Window | CR3 writes | Distinct CR3s (per-vCPU range) | Idle / Registry share | Top-8 / Top-16 / Top-32 coverage | Per-vCPU LRU evictions: `K=8` → `K=16` → `K=32` → `K=64` |
| --- | ---: | ---: | ---: | --- | --- |
| `rootcause` 2 drags (`LIST_MAX = 64`) | 77,284 | 129 (23–129) | 32.7% / 9.6% | 96.2% / 97.6% / 98.3% | 2,125 → 1,865 → 1,708 → 1,528 |
| `rootcause` 9 warm launches | 596,534 | 152 (73–152) | 9.0% / 38.2% | 93.7% / 97.0% / 99.1% | 6,658 → 3,592 → 2,374 → 1,596 |
| `rootlimit` drag1+drag3 (quiet) | 96,819 | 125 (30–124) | 24.4% / 17.6% | 92.9% / 98.4% / 99.1% | 1,724 → 1,272 → 1,043 → 919 |
| `rootlimit` drag2 (busy background) | 92,377 | 131 (62–131) | 13.3% / 20.4% | **73.4% / 86.7% / 97.2%** | **5,055 → 2,158 → 1,535 → 1,041** |
| `rootlimit` e7–e10 warm launches | 110,277 | 121 (23–121) | 21.5% / 25.7% | 97.0% / 98.7% / 99.5% | 1,533 → 960 → 731 → 613 |

### 3. Upper-half non-global code locality and cross-CR3 sharing (`gleaf` capture)

From the 362,532 `0xca13` upper-half page-walk samples in the December 20 `gleaf` drag + open capture (120 distinct CR3 roots executing non-global kernel code):

- **Single dominant non-global L0 slot:** Global kernel code (`ntoskrnl`, `dxgkrnl`, `dxgmms2`, `viogpudo`) lived in 512 GiB L0 slot `496` (`268,446` global samples, `31` non-global). **99.97%** (`94,055` samples) of all non-global kernel code (`win32kbase`, `win32kfull`, `win32k`, `cdd`) lived in a **single 512 GiB L0 slot (`341`)**.
- **Heavy cross-process sharing across sessions:** Out of `650` distinct non-global code pages, `501` ran under multiple CR3 roots (up to `75` distinct CR3s on one page). Across all `120` CR3s, `595` pages mapped to **1** physical frame, `54` to **2** frames, and `1` to **3** frames; **99.55%** (`93,664 / 94,086`) of samples hit the single primary physical frame for their VA (the remaining `0.45%` clustering in a second physical range, consistent with Session 0 vs. Session 1).

### 4. Key surprises from the data

1. **`root_cache` validation is already 99.26% valid** when a slot is present (`2.71M` kept vs. `20.25k` misses). Selective L1/L2 validation inside `root_cache` is *not* the immediate bottleneck.
2. **Hyper-V remote TLB flushes (`hv.rs`) are the #1 destroyer of inactive slots** (`102,303` `drop_invpcid` drops vs. `34,397` LRU evictions at `LIST_MAX = 384`). In `crates/runtime/src/execution/hv.rs:514-518`, `apply_flush` calls `drop_other_slots(s)` on every `all_spaces` range flush (wiping all 7 inactive slots on every target vCPU for a small VA range) and `drop_nonpcid_root(target_pa)` on every single-space range flush for an inactive root.
3. **8 slots thrash under realistic background activity:** during busy `drag2`, top-8 CR3s covered only 73.4% of switches; moving from `K = 8` to `K = 16` cuts LRU evictions 2.3× (5,055 → 2,158) and `K = 32` cuts them 3.3× (to 1,535). `Idle`/`System` and `Registry` together account for 34–47% of all CR3 writes.
4. **Non-global kernel code (`win32k*`, `cdd.dll`) accounts for 98.6% of CR3-matched dispatcher refills** during drags (`9.25M` kernel vs. `0.13M` user). Today `guard_lead` (`crates/runtime/src/cache.rs:4003`) excludes non-global supervisor blocks from both `CTLB` (user-only) and `GTLB` (global-only), forcing `Checked` links and `L1_LISTED` entries wiped on every CR3 load.
5. **Direct `tlb` bucket cost is 3.4–4.1% of all busy time (~4.65 µs/load)** across 2.9–4.0M loads, combining 3× `tlbi aside1`, copying 281M `CTLB` entries in `ctlb_save`/`ctlb_restore`, `cache::tlb(false)` L1 sweeps, `LIST` unmaps, and `root_cache::validate_slot`.

---

## Important design discussions and open directions

> **Status:** The shadow-slots / ASID redesign is **parked for now** pending a broader redesign that does not rely on simple static-ASID-per-slot assumptions (since M1/M2 expose only 8-bit ASIDs). The standalone quick wins—`LIST_MAX = 416`, non-PCID inactive-slot retention across Hyper-V flushes and `INVLPG`/`#PF`, and non-global kernel code retention via unified `CTLB`—landed on `win-small-fixes` (`beaaaa20..1c308fee`).

1. **Dynamic ASIDs (probed `ID_AA64MMFR0_EL1.ASIDBits`, per-vCPU slice = `(2^asid_bits - 1) / num_vcpus`):**
   - **Host probe fact (December 21, 2026):** `HV_FEATURE_REG_ID_AA64MMFR0_EL1` reports `ASIDBits = 0` (**8-bit only**, `0x000010000f100002`) on this **M2 Max**, and `ASIDBits = 2` (**16-bit**, `0x000010000f100022`) on the **Mac mini M4**.
   - Today `TCR_BOTH` uses 8-bit ASIDs with only 3 fixed ASIDs per vCPU ("one-ASID slots"), forcing 3× `tlbi aside1` + `dsb ish; isb` and `save_current`/`restore` root copies on every CR3 load—even on validated slot hits.
   - Partitioning the probed ASID space by actual `num_vcpus` works on **both** generations:
     - **16-bit ASID hosts (M4+):** 8,191 ASIDs/vCPU at 8 vCPUs (16,383 at 4 vCPUs, 1,023 at 64 vCPUs) — virtually zero rollovers.
     - **8-bit ASID hosts (M1/M2):** 31 ASIDs/vCPU at 8 vCPUs (63 at 4 vCPUs) — still enough to give ~10–15 active slots their own ASIDs (allocating compat ASIDs lazily only when 32-bit user code runs), eliminating most `tlbi aside1`s and falling back cleanly at high vCPU counts.
   - Bump-allocating fresh ASIDs from each vCPU's slice eliminates `tlbi aside1` on both retained switches and slot evictions until rollover, while `TLBI VAAE1` handles shared upper-half `INVLPG` in one local instruction.
   - Note: ASIDs alone do not remove the EL1 software refill work (`miss + lookup` + `shadow`), so they should be paired with fixing the software wipes and slot drops.

2. **Upper-half non-global data (`win32k*`, session space, self-map):**
   - **Option A (per-slot upper-half L0s):** Split `UPPER_ROOT` by 512 GiB L0 entry; purely global L0s stay shared, non-global L0s move into each CR3 slot (killing `LIST_MAX = 64` resets and unlocking fault-around). Simpler, but duplicates session shadows per process.
   - **Option B (subtree-keyed sharing by `(l0_index, guest_pml4e)`):** If Windows desktop processes in the same session share identical `PML4E` values (with `A = 1`), keying non-global upper-half shadow subtrees by `(l0_index, guest_pml4e)` (skipping self-maps where `entry_pa == cr3_pa`) could avoid duplicating session shadows across processes. Needs empirical check first (see open measurements).

3. **Non-global kernel code (`win32k*`, `cdd.dll`) and dispatcher refills:**
   - **Option A (guard stubs + non-global supervisor code TLB):** Guard single-page non-global upper-half supervisor blocks (backed by a per-slot or per-session code TLB, ideally swapped in O(1) rather than copied), upgrading cross-page links to direct guarded branches and keeping DL1 entries across CR3 switches.
   - **Option B (deferred/slot-aware L1 retention):** Keep multiple L1 tables or avoid wiping non-global L1 across global-only CR3s (like `Idle`, which accounted for 69.2% of warm-launch scheduler refills). Covers unguarded blocks with zero guard overhead, though cross-page links stay `Checked`.

4. **Dynamic shadow pool + Hyper-V remote flush precision:**
   - Replace static `1/K` shadow sub-pools with a shared per-vCPU page free list so 16–64 slots can coexist without starving large processes or wasting memory on `Idle`/`Registry`.
   - Narrow `hv.rs` remote range flushes (`apply_flush`) so flushing a few pages in `all_spaces` or an inactive `target_pa` does not unconditionally wipe all inactive slots (102,303 drops in one run).

5. **Making non-PCID validation cheaper (`validate_slot` = 50–61% of `load_cr3`):**
   - **Arm/unarm PT write-protection on every CR3 switch ("only while inactive")** is too expensive: catching peer-vCPU writes through direct maps/self-maps requires removing writable shadows across all vCPUs, which costs far more per switch than `validate_slot` (~4.5 µs).
   - **Optimistic persistent PT write-protection with unprotect-on-first-write (KVM "unsync" style)** *can* make both traps and `MOV CR3` cheap, and composes cleanly with 16-bit ASIDs: protect only stable PT pages once; on the first guest write, trap in EL1 (~0.3 µs), mark the PT page unsynced, and immediately grant a writable shadow so the rest of a PTE write burst runs natively; on `MOV CR3`, validate only unsynced PT pages (usually 0–3 instead of thousands of PTEs).
   - Worth comparing against simpler layout/batching improvements to `validate_slot`, and prioritizing after the much larger `miss + lookup` (22–24%) and `shadow + abort` (13–15%) buckets.

---

## Live CR3 diagnostic probe (December 21, M2 Max, `LIST_MAX = 384`)

One 80 s disposable offline Windows 10 clone run (`bdcba347` host + instrumented `perf,profile` runtime with `LIST_MAX = 384`, 8 vCPUs, 8 GiB, AC power, no sleep): boot → desktop settle → cold Explorer → 8 s drag at 100 Hz (`drag1`) → 3 warm Explorer opens (`e2..e4`).

### 1. Inside `load_cr3` / `tlb_load` breakdown (`cntvct` at 24 MHz)

`root_cache::validate_slot` runs in `load_cr3` *before* `perf::enter(TLB)` (so it is charged to `system`, not `tlb`). Measuring the full `load_cr3` + `tlb_load` span shows it takes **4.5%** of whole-run busy time (`12.54 / 276.1 vCPU-s`), **3.4%** in `drag1` (`0.96 / 28.7 vCPU-s`), and **7.9%** during warm Explorer launches (`1.57 / 19.8 vCPU-s`):

| Phase inside `load_cr3` + `tlb_load` | Whole run (2.53M loads) | `drag1` (118k loads) | Warm launches `e2..e4` (181k loads) |
| --- | ---: | ---: | ---: |
| `root_cache::validate_slot` | **6.31 s (50.4%)** · 2.49 µs | **0.539 s (56.0%)** · 4.56 µs | **0.961 s (61.1%)** · 5.31 µs |
| `Space::switch` root copy (`save_current` + `restore`) | **2.11 s (16.8%)** · 0.83 µs | **0.114 s (11.8%)** · 0.96 µs | **0.166 s (10.5%)** · 0.92 µs |
| `ctlb_save` + `ctlb_restore` (211M entries copied) | **1.39 s (11.1%)** · 0.55 µs | **0.118 s (12.3%)** · 1.00 µs | **0.202 s (12.9%)** · 1.11 µs |
| `Tlb::invalidate_all` (`3× tlbi aside1; dsb ish; isb`) | **1.42 s (11.3%)** · 0.56 µs | **0.073 s (7.6%)** · 0.62 µs | **0.104 s (6.6%)** · 0.58 µs |
| `cache::tlb(false)` (L1 clear) | 0.34 s (2.7%) · 0.13 µs | 0.043 s (4.5%) · 0.36 µs | 0.040 s (2.5%) · 0.22 µs |
| `Space::switch` upper-half `LIST` unmap | 0.20 s (1.6%) · 0.08 µs | 0.030 s (3.1%) · 0.25 µs | 0.040 s (2.5%) · 0.22 µs |
| Other / wrapper overhead | 0.77 s (6.2%) | 0.046 s (4.8%) | 0.060 s (3.8%) |
| **Total `load_cr3` + `tlb_load`** | **12.54 s** | **0.962 s** | **1.573 s** |

Note: `t_tlbi` measures only the `TLBI` instruction stall itself, not post-switch Arm hardware TLB re-walk misses inside `guest`.

### 2. Hyper-V remote TLB flush (`hv.rs`) slot-drop breakdown

Out of **88,529** whole-run `pcid.switch.drop_invpcid` slot drops (vs. `22,580` LRU evictions and `96` full resets):

| `hv.rs::apply_flush` path | Calls (whole run) | Avg pages/call | Slots dropped (share) | `drag1` drops | `e2..e4` drops |
| --- | ---: | ---: | ---: | ---: | ---: |
| `ranges && all_spaces` (`drop_other_slots`) | 133,670 | **5.0** | **85,993 (97.1%)** | 4,577 (avg 15.3 pp) | 6,313 (avg 3.5 pp) |
| `ranges && 1 root inactive` (`drop_nonpcid_root`) | 1,593 | 4.3 | 1,540 (1.7%) | 67 | 81 |
| `ack_ng < req_ng` fallback (`drop_other_slots`) | — | — | 976 (1.1%) | 38 | 96 |
| `space && all_spaces` / `1 root inactive` | 14 | — | 20 (0.02%) | 3 | 4 |
| `space && global` (`tlb(true)`) | 8,617 | — | (full flush) | 96 calls | 10 calls |

**97.1% of Hyper-V slot drops** come from `HvCallFlushVirtualAddressList` with `all_spaces = true` flushing an average of **5 pages**—yet `hv.rs:515` calls `drop_other_slots(s)`, wiping all 7 inactive slots on every target vCPU.

Cross-checking the `otherSlotTime` shadow-attribution bucket in the earlier `rootcause` (`LIST_MAX = 64`) and `rootlimit` (`LIST_MAX = 384`) captures gives the direct shadow-refill cost of those non-CR3 slot drops (excluding matching `abort` trap entry/exit and lost `CTLB`/`page_record` refills):

| Capture & window | `shadow` total | `upper` (LIST) | `lower` (CR3) | `fullReset` (CR3) | **`otherSlot` (HV drops)** | `otherFull` (global flush) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `LIST_MAX = 64` · drags | 3.705 s | 0.161 s | 0.116 s | 2.766 s | **0.148 s (4.0% sh / 0.60% busy)** | 0.245 s |
| `LIST_MAX = 64` · 9 launches | 5.288 s | 0.548 s | 0.185 s | 2.588 s | **0.536 s (10.1% sh / 1.16% busy)** | 0.892 s |
| `LIST_MAX = 384` · quiet drags | 1.902 s | 0.637 s | 0.407 s | 0.075 s | **0.287 s (15.1% sh / 1.25% busy)** | 0.277 s |
| `LIST_MAX = 384` · busy `drag2` | 3.358 s | 0.391 s | 0.328 s | 0.015 s | **0.815 s (24.3% sh / 2.12% busy)** | 1.234 s |
| `LIST_MAX = 384` · `e7..e10` | 0.982 s | 0.366 s | 0.181 s | 0.028 s | **0.141 s (14.4% sh / 1.25% busy)** | 0.144 s |

### 3. Upper-half non-global data & code L0 diversity

- **Volume:** `Space::switch` unmapped **5.47M** listed non-global upper-half shadows across the run (**895k** in 8 s `drag1`, **1.22M** in `e2..e4`; `LISTED > 64` occurred **11,169** times, **2,684** in `drag1`, **3,261** in `e2..e4`), and **99%+** of those refilled via `abort_fast` with fault-around disabled. Even at `LIST_MAX = 384`, **96** full resets still occurred.
- **Diverse L0 behavior (proves no single-L0 or always-shared assumption holds):**
  - **Self-maps (`L0 = 493, 262`):** 100% recursive PML4 self-map (`(pml4e & PA_MASK) == cr3_pa`).
  - **Session space (`L0 = 401` on this boot, KASLR-randomized vs. `341` on Dec 20):** both code (`14,967` samples) and data (`181` slow-path samples) had **only 2 distinct `PML4E`s** (Session 0 and Session 1). Across CR3 switches, `48.1%` transitioned to `0` (`Idle`/`Registry`), `46.5%` to a different non-zero value (return from `Idle`/`Registry` or session change), and `5.4%` stayed identical.
  - **Per-process non-global kernel data (`L0 = 328`):** **140 distinct `PML4E`s** across 73,753 switches (`0.0%` identical across switches—distinct per process, *not* shared!).
  - **Global-mostly kernel L0s with occasional non-global leaves (`L0 = 258, 295, 441, 496`):** 1–2 `PML4E`s (`99.9–100%` identical across switches).

---

## Landed quick wins: non-global kernel code & non-PCID slot retention (`win-small-fixes`, December 21)

1. **Unified per-slot `CTLB` for non-global upper-half supervisor code (`21240302`, `9e7202f0`):** Decoupled `GTLB` (`Block::GUARDED_GLOBAL`) from per-slot `CTLB` (`Block::GUARDED`), packing a 1-bit `upper`/supervisor tag at bit 26 of `ctlb_entry` (26-bit frame numbers, 256 GiB cap) and placing non-global supervisor guard stubs into `DL1` (unlisted, surviving `cache::tlb(false)`). Gated non-global supervisor guards on `CR4.PGE != 0` (`WALK_PGE`) and matched link/guard-miss globalness via `guard_walk_compatible`.
2. **Non-PCID (`CR4.PCIDE == 0`) inactive-slot retention (`beaaaa20`, `72b46b3c`, `1c308fee`):** Raised `shadow::LIST_MAX` from 64 to 416, stopped dropping inactive non-PCID slots on Hyper-V range flushes, `INVLPG`/`#PF` (`drop_globals_elsewhere`), and Hyper-V global flushes (`Space::reset_current_and_kept` + `tlb_hv_global`), relying on `root_cache::validate_slot` on next `MOV CR3`.

### Windows 10 M2 Max A/B (experiment, 8 vCPUs, 8 GiB, `perf`-only release builds)

Baseline `beaaaa20` (`LIST_MAX = 416` + Hyper-V `!pcide` range-flush fix) vs. initial `win-ng-kcode` prototype (`513edfe6`, AC) vs. final stacked `win-small-fixes` (`9e7202f0`, battery — counters deterministic, wall timings reference):

| Window & metric | Baseline (`beaaaa20`) | Initial proto (`513edfe6`) | Final stacked (`9e7202f0`) | Stacked vs. baseline |
| --- | ---: | ---: | ---: | ---: |
| `drag1` (8 s @ 100 Hz) — `n_miss` | 8,272,684 | 2,897,178 | **2,865,926** | **-65.4%** |
| `drag1` — `miss + lookup` | 2.86 s (21.3%) | 1.67 s (13.7%) | **1.77 s** | **-38.1%** |
| `drag1` — `tlb` bucket | 0.32 s | 0.32 s | **0.30 s** | **-6.3%** |
| `e2..e4` (3 warm launches) — `n_miss` | 7,911,952 | 5,283,309 | **4,126,220** | **-47.8%** |
| `e2..e4` — `miss + lookup` / `busy` | 2.81 s / 13.26 s | 2.82 s / 15.78 s | **2.19 s / 12.75 s** | **-22.0% / -3.8%** |
| Whole run — `l1_emptied[CR3]` | 21,770,544 | 2,925,170 | **3,035,296** | **-86.1%** |
| Whole run — `tlb` bucket | 9.85 s | 10.02 s | **8.05 s** | **-18.3%** |
| Whole run — `pcid.code.saves` / `overflowed` | 1.18M / 0 | 2.39M / 0 | **1.19M / 0** | +0.9% / **0** |
| Whole run — `drop_global` / `drop_invpcid` | 0 / 0 | 26,500 / 0 | **0 / 0** | **0 / 0** |

### Key findings from the experiment

1. **Unified `CTLB` works cleanly with zero interference:** `pcid_code.overflowed = 0`, `ctlb_conflicts` dropped 62%, and `tlb` time dropped 18.3% once early-boot `CR4.PGE == 0` blocks were excluded; no specialized `STLB` is needed.
2. **Early-boot `CR4.PGE == 0` trap caught by measurement:** In the initial prototype, `ntoskrnl` blocks compiled during early boot while `CR4.PGE == 0` were stamped with `CTLB` stubs, doubling `pcid.code.saves` (`1.18M → 2.39M`) and causing `26,500` `drop_global` drops once `CR4.PGE = 1` turned on (and `+15.5M guard_misses` once `ctlb_fill` rejected `!user && WALK_GLOBAL != 0`). Gating `sup_ng` on `CR4.PGE != 0` (`WALK_PGE`) plus `guard_walk_compatible` eliminated both completely.
3. **Post-fix `drag1` profile (AC proto `12.18 s` busy):** `guest` 59.0% (`7.18 s`), `miss + lookup` 13.7% (`1.67 s`), `shadow + abort` 13.4% (`1.63 s`), `system` 4.5% (`0.55 s`), `link` 3.9% (`0.48 s`), `tlb` 2.6% (`0.32 s`).
4. **Boot `global_flushes` (80,325):** 66,480 occur in a single 2 s early-boot burst (`t = 4..6 s`), vs. ~103/s across 8 vCPUs during `drag1`.
