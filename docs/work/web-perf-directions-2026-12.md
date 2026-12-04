# Web Performance Findings & Direction-2 Roadmap (December 4, 2026)

Status: working synthesis and Direction-2 execution record on branch `dir2-dispatch-perf` (branched from `main` `aa262cc9`). Consolidates the December 3–4 causal measurement studies (`exp-tier0-measure`: [tier0-interp-estimate.md](tier0-interp-estimate.md) and `exp-wall-breakdown`: [wall-time-breakdown-2026-12.md](wall-time-breakdown-2026-12.md)) with earlier critical-path findings ([perf-findings-2026-12.md](perf-findings-2026-12.md)).

---

## 1. Where Web Performance Actually Stands (Causal Measurements on Apple M4)

Before December 3–4, projections overstated gains by 2×–7× because they relied on 4-vCPU `cpu_ns` sums, raw EL0 sample shares (which suffer from arrival skid), and additive `count × average_ns` models. Using spin-stripped hardware counters (`PROC_PIDTHREADCOUNTS`), CPL-0/CPL-3 `crit-study` attribution matched to `/proc/.../schedstat` (within 0.3%), and unprofiled interleaved causal ceilings/delay-injections (`speedometer_ab.py`), the true bottlenecks are now established:

### 1.1 Retired Instructions Are Not 2.3× Bloated in EL0 — Spin Loops & EL1 Resident Are
On `speedometer-counters` (rented Apple M4, 4 vCPUs):
- **Inside `hv_vcpu_run` (`in_vm`):** `1,205.4 G` instructions (`444.9 G` cycles, IPC `2.71`), splitting by `crit-study` time share into `~657 G` EL0 (`guest`, near user-mode FEX's `~616 G`) and `~548 G` EL1 resident (`miss`, `shadow`, `abort`, `link`, `lookup`, etc.).
- **Host & `fexc` compile work:** `113.4 G` in `host_work` (`82k` insns/compile) + `154.5 G` in `fexc_compile` (`112k` insns/compile, IPC `3.50`).
- **Dual `100 µs` spin loops:** `88.6 G` (`52.8 G` cycles, IPC `1.68`) in `Channel::reply` + `107.2 G` (`101.8 G` cycles, IPC `1.05`) in `fexc`'s `kServerSpinNs` = **`195.8 G` instructions (`154.6 G` cycles, `22.4%` of all cycles)** burned spinning.

### 1.2 Critical-Path Wall-Time Budget Across All Three Web Workloads
*(Firefox Speedometer & Node Web Tooling: rented M4, `exp-wall-breakdown`; Chromium Speedometer: Mac mini M4, `exp-spd-critical` pre-L1-hash.)*

| Overhead Layer Above Core FEX | Firefox SP (`68.1 s` crit) | Chromium SP (`52.2 s` crit, pre-hash) | Node WTB (`99.7 s` crit) | Causal Slope / Ceiling |
| --- | ---: | ---: | ---: | --- |
| **Core FEX user body + L1** | `~23–26 s` (~36%) | *~23.4 s guest total* | `~63 s` (~63%) | Already near FEX (`~28–31 s` total on M4) |
| **1. Translation pipeline** (`host` + `pool` + `place` + `patch`) | **`18.90 s` (27.7%)** — **#1** | **`13.89 s` (26.6%)** — **#1** | `9.07 s` (9.1%) — #2 | `host` slope `~0.94×` (`+10 µs` `fexc` check) |
| **2. EL1 dispatch / lookup / link** (`miss` + `lookup` + `link` + `enter` + `reval`) | **`11.48 s` (16.9%)** — **#2** | **`9.63 s` (18.4%)** (`miss`+`link`) — **#2** | `~5.5 s` (5.5%) — #4 | `miss` slope `0.84–0.98×` (`+300 ns` check) |
| **3. Inline safety & L1i bloat** (`guards` + `split/stack` + `precision`) | **`~6.2 s` (`-9.25%`)** — #3 | *(incl. in guest)* | `~7.2 s` (`-7.4%` 15-tool) — #3 | Guards `-3.13%`, split `-2.70%`, L1i synergy `-3.4%` |
| **4. Shadow paging (`shadow + abort`)** | `3.77 s` (5.5%) — #4 | `2.68 s` (5.1%) — small | **`14.10 s` (14.1%)** — **#1** | Slope `~0.80–1.0×` (`+500 ns` check) |
| **5. Translated x86 kernel (`CPL-0`)** | `2.13 s` (3.1%) | *small* | `2.12 s` (2.1%) | Not a lever |

---

## 2. Ranked Optimization Directions

### Direction 1 — Collapse the Translation Pipeline (`18.9 s` SP / `13.9 s` Chromium / `9.1 s` WT)
70% of compiled blocks run `≤ 200` times (0.31% of dynamic instructions); 25% of Firefox blocks run once (`execs = 1`, `3.15 s` compile).
- **1A. In-process `fexc` + slimmer `host_work` (`82k` insns/req):** eliminates IPC, serialization, and dual `100 µs` spin loops while speeding every cold and hot compile. (~`3–6 s` SP.)
- **1B. Fast below-FEX tier + async shared-memory ring to in-process `fexc`:** either a tiny EL0 interpreter (`S0 + ENDBR64`, `K=2..4`, `~5.5–8 s` SP async / `~3–3.7 s` sync while cutting code store by 36% and kills by 42%) or a ~1 µs direct template JIT (`1..200` execs) so only the hot 30% promote asynchronously to FEX.

### Direction 2 — Eliminate EL1 Traps in Dispatch, Lookup & Linking (`11.5 s` SP / `9.6 s` Chromium / `5.5 s` WT) *(Active Target)*
- **2A. `miss_fast` & `guard_miss_fast`:** eliminate `UNKNOWN` `page_record` declines (`7.8 M` Firefox / `21.2 M` desktop full-path misses at `~950–1,050 ns` vs `~350–405 ns` fast path) via PCID-retained `page_record` epochs and/or in-place `fetch_walk` inside `miss_fast`; serve guard-stub `CTLB` misses directly from `guard_miss_fast` without `bank`/`find`/L2 lookup/L1 fill.
- **2B. Stronger EL0 dispatch & `CTLB` hit rates (+ EL0 L2 evaluation):** hash `CTLB` indexing (eliminating 128 MiB stride aliasing in V8's 512 MiB code range and Firefox JIT) and check 4-way hashed L1 inside `DISPATCH_SLOT_BYTES` (and/or EL0-readable L2 probe if L2-hit `svc #MISS` volume stays high).
- **2C. Fast `link_fast` & pre-linking at `cache::place`:** serve ready/synced constant exits via a `NativeFrame`-only `link_fast` (avoiding 800-byte `bank`/`find`) and pre-patch already-placed, `synced` constant exits at block placement time.

### Direction 3 — Shadow Paging for V8/Sparse Heaps (`14.1 s` WT / `3.8 s` SP)
Profile WTB with `fstudy` first, then target cheaper/adaptive fault-around, O(1) `block_at`, a lean EL1 plain-miss fast path, and 2 MiB shadow block descriptors.

### Direction 4 — Inline Checks & Code Density (`~6.2 s` `-9.25%` ceiling SP / `-7.4%` WT)
Cache-line-shared or elided guard checks (`-3.13%` ceiling), static alignment inference beyond `--push-run` (`-2.70%` ceiling), and shrinking hot-path block footprint (`-3.4%` L1i synergy).

### Explicitly Deprioritized
- **Translated x86 kernel (`CPL-0`) micro-tuning:** only `2–3%` of critical-path time.
- **Tier-2 hot-path region/trace recompilation & leaf inlining:** `<1–2%` (`exp-tier2-stage0`); core FEX execution already tracks user-mode FEX closely.
- **FP/SIMD in Tier-0 (`S2`/`S3`) or mid-block prefix splitting:** `<0.1 s` incremental gain.

---

## 3. Wave 0 Baseline (Post-PCID, Post-L1-Hash `main` `aa262cc9`)

Profile runs on `dir2-dispatch-perf` (`main` `aa262cc9` + docs):
- **Firefox Speedometer (`speedometer-profile`, Rented M4, 1 boot, `83 s`):** score **`3.788`**, geomean **`268.1 ms`** (`speedometer-profile-fa-off`: score `3.739`, `85 s`).
- **Node Web Tooling (`web-tooling-profile`, Rented M4, 1 boot, `105 s`):** completed.
- **Chromium Speedometer (`desktop-kde-browser-profile`, Mac mini M4, 1 boot, `248 s`):** score **`4.775`** (`per_iter [3.22, 4.97, 4.79, 5.36, 5.54]`).

| Metric | Firefox SP (Rented M4) | Node WTB (Rented M4) | Chromium SP (Mac mini M4) |
| --- | ---: | ---: | ---: |
| `buckets.miss` (4 vCPUs) | **10.464 s** (30.59M) | **4.801 s** (17.69M) | **25.921 s** (59.14M) |
| `buckets.lookup` | **5.178 s** (107.40M) | **1.677 s** (53.62M) | **11.751 s** (234.01M) |
| `buckets.link` | **4.832 s** (13.44M) | **1.695 s** (5.08M) | **13.639 s** (33.22M) |
| `buckets.enter` + `enter_copy` | **2.090 s** | **0.883 s** | **5.876 s** |
| `buckets.revalidate` | **1.381 s** (30.39M) | **0.433 s** (11.49M) | **3.901 s** (75.78M) |
| `buckets.patch` | **0.871 s** (2.66M) | **0.240 s** (0.75M) | **2.091 s** (8.23M) |
| `fast_miss.taken` | **21,679,486** | **14,560,359** | **34,850,601** |
| `fast_declined.unknown` | **6,859,218** (22.4% of misses) | **2,218,416** | **19,163,864** (32.4% of misses) |
| `fast_declined.no_block` | 1,466,929 | 455,354 | 3,835,060 |
| `fast_declined.system` | 557,937 | 451,278 | 1,256,175 |
| `guard_misses` (total / PIC) | **6,412,059** (`2.33M` PIC) | **2,457,371** | **14,255,009** (`3.89M` PIC) |
| `ctlb_fills` / `ctlb_conflicts` | **7.36M** / **2.05M** (28%) | **3.12M** / **0.89M** (29%) | **16.39M** / **0.57M** |
| `ctlb_clears` / `ctlb_invalidated` | 63.9k / 1.06M | 27.4k / 0.86M | 197.5k / 3.77M |
| `l1_emptied.cr3` | 4.14M | 2.45M | 6.17M |
| `link_trips` / `link_none.moved` | **10.22M** / **7.56M** | **0.81M** | **24.49M** / **16.26M** |
| `links_local` / `guarded` / `checked` | 3.77M / 1.06M / 0.23M | 0.38M / 0.11M / 0.005M | 7.22M / 4.67M / 1.15M |
| `links_deferred_synced` | 459,733 (`421k` queued) | 63,234 | **2,305,783** (`1.96M` queued) |
| `page_walks` / `page_hits` | **7.56M** / **48.69M** | **2.27M** / **26.21M** | **21.50M** / **100.03M** |
| `sys_taken` | 0 | 0 | 0 |

### What Wave 0 Changes for Direction 2
1. **`fast_declined.unknown` + `page_walks`:** Every NOFLUSH CR3 load still bumps `c.epoch += 1` (`cache::tlb`), wiping `page_record` and forcing **6.86M** (Firefox) / **19.16M** (Chromium, 32.4% of all misses!) `UNKNOWN` declines + **7.56M / 21.50M `page_walks`**.
2. **`guard_misses` (6.41M Firefox, 14.26M Chromium, 64–73% non-PIC):** Currently runs through generic `svc::MISS` (`miss_fast` + `missed`), L2 lookup, and L1 fill even when `guard_missed(frame.x[1])` already points to the target block, and CTLB suffers `28–29%` conflicts on Firefox/WTB plus `197.5k` clears / `3.77M` invalidations on Chromium.
3. **`svc::LINK` & `link_none.moved` (10.22M / 24.49M `link_trips`, 66–74% `NO_MOVED`):** Millions of `svc::LINK` traps go through `bank()` + `find()` + `linker()` only to find RIP already moved (or link local/guarded exits that could be served by a `NativeFrame`-only `link_fast` or pre-linked at `cache::place`).
4. **User L1 clears + `fast_miss.taken` (21.7M Firefox, 34.9M Chromium):** Still ~31M–59M `svc #MISS` traps despite L1 hashing; 4-way hashed L1 (fitting in the 18 free words of `DISPATCH_SLOT_BYTES = 128`) and/or EL0-readable L2 can keep cold-L1 / post-CR3 misses in EL0.
