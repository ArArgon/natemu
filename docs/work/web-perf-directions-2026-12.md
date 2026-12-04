# Web Performance Findings & Direction-2 Roadmap (December 4, 2026)

Status: working synthesis and Direction-2 execution record on branch `dir2-dispatch-perf` (branched from `main` `aa262cc9`). Consolidates the December 3–4 causal measurement studies (`exp-tier0-measure` branch `tier0-interp-estimate.md` and `exp-wall-breakdown` branch `wall-time-breakdown-2026-12.md`) with earlier critical-path findings ([perf-findings-2026-12.md](perf-findings-2026-12.md)).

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

---

## 4. Direction-2 Screening, Pooling, Soundness Fixes, and Verification (December 4, 2026)

All patches were evaluated on isolated worktrees from `main` (`aa262cc9` / doc base `baa5b6dc`), pooled onto `dir2-dispatch-perf`, reviewed independently, hardened in `adabc852`, and verified across all four Macs (Mac mini M4, Rented M4, M3, M2 Max). Same-machine discipline held throughout: no table or ratio mixes timings across machines.

### 4.1 Standalone Prototypes and Keep/Drop Decisions

| Variant (commit) | Scope | Screening observations (profiles vs Wave 0 on same Mac) | Decision |
|---|---|---|---|
| `dir2-missfast` (`0a962a98`) | Per-slot `page_record` epoch retention (`GLOBAL_SLOT = 8`, `page_epoch_seq` / `page_global_epoch` / `page_slot_epochs`), in-place `answer_or_walk` (`fetch_walk_and_record`), `guard_miss_fast`, `CTLB_LIST_ENTRIES = 16384` + `compact_ctlb_list` | Mac mini M4 `desktop-kde-browser-profile`: **4.775 -> 4.98** (`miss` `25.921s -> 20.103s`, `revalidate` `3.901s -> 1.763s`, `ctlb_clears` ~1.7k); unprofiled `desktop-kde-browser` **5.082**. Rented M4 `speedometer-profile`: **3.788 -> 3.882** (`miss` `10.464s -> 8.454s`). | **Pooled** (`9c6aa1cf`) |
| `dir2-linkfast` (`6576fe61`) | `SysFastOutcome` refactor sharing `NativeFrame`-only L1/L2 lookup into `link_fast`, plus placement pre-linking (`prelink_placed`) | Mac mini M4 `desktop-kde-browser-profile`: **4.775 -> 4.93** (`boot-1` `217.39s`, `link` `13.639s -> 12.117s`, `patch` `2.091s -> 1.445s`). Rented M4 `speedometer-profile`: **3.805** (`link` `4.832s -> 4.497s`, `patch` `0.871s -> 0.664s`). | **Pooled** (`6576fe61`) |
| `dir2-el0-l1ctlb` (`5d2be24f`) | 64K hashed CTLB + 4-way 14-bit hashed EL0 L1 (`25`-word `write_slot` vs `14`) | Regressed Mac mini M4 `desktop-kde-browser-profile` to **4.562** (`guest` `139.65s -> 146.12s`, `+6.5s`; `guard_misses` `14.92M`); Rented M4 `speedometer-profile` **3.801** (`geomean_ms 266.89`, `guest 64.10s`, `guard_misses 4.54M`), `web-tooling-profile` dropped to **8.80** (`guest 120.05s`). | **Dropped** |

### 4.2 Soundness Audit and Regression Hardening (`adabc852`)

An independent review of `main..721013ee` found **0 P0** bugs and **3 P1** soundness/performance defects, all fixed and committed in `adabc852`:

1. **`x87_varied` enforcement in `lookup_peek` and `prelink_placed` (`crates/runtime/src/{cache.rs,cache_s1.rs}`):** Added pure `peek_spec_ok` (`required_spec: Option<u32>`) across `l1_current` and `lookup_peek` so EL0 `x87_varied` guesses no longer link blocks compiled for another x87 top/tag state.
2. **Side-effect-free `shared_fast` and accurate `page_hits` (`crates/runtime/src/execution.rs`):** Moved `cache::shared_at` mutation until after `admit`, `STI_FIRST`, and `!is_dead(ran)` pass in `sys_commit`/`miss_fast`/`link_fast` (`shared_at_ok` checks read-only via `rip & !4095`); stopped double-counting `page_hits` on `miss_fast` `STEP`/`!admit` declines; passed `rip` into `spec_admits` in `guard_miss_fast`.
3. **O(N²) CTLB fill rescan avoidance (`crates/runtime/src/{cache.rs,cache_s1.rs}`):** Added `CTLB_OVERFLOW_DIRTY = 16385` / `CTLB_OVERFLOW_FULL = 16386` (`ctlb_empty_fill_step`, `ctlb_after_compact`, `ctlb_after_clear`) so `compact_ctlb_list` does not rescan all 16,384 entries once full until `ctlb_invalidate`, `drain_l1_for_page`, or `drop_own_entries` frees a slot.

Unit + negative-mutation checks on `adabc852`:
- `tests/static -k "stack or barriers"`: `3 passed`; `tests/unit -k "rust/all"`: `1132 passed, 15 skipped, 85 deselected, 1 known-bug-passed` (`abandoned_blocked_worker`).
- `tests/system -k "u4-link-fast or pcid-page-record or k1-guard-fast"`: `58 passed, 238 deselected` (covering `u4-link-fast` base + `Form::GuardedPic`, `u4-link-fast-mutated`, `pcid-page-record` incl. `INVPCID` types `0..3`, `pcid-page-record-mutated`, `pcid-page-record-check`, `k1-guard-fast`).
- Negative mutations temporarily breaking `peek_spec_ok` and `ctlb_after_clear` in `cache_s1.rs` failed `peek_spec_ok_enforces_x87_varied_and_matching_spec` and `ctlb_fill_overflow_state_machine_skips_redundant_scans_until_clear` (`left: 16386, right: 16385`) in `tests/unit -k "rust/all"` before reverting.

### 4.3 Same-Machine Unprofiled A/Bs, Canaries, and Confirming Profiles (`dir2-dispatch-perf`, Dec 4, 2026)

| Machine / Suite | Baseline (`baa5b6dc`) | Candidate (`721013ee` + confirming `adabc852`) | Verdict (`speedometer_ab.py` / delta) |
|---|---|---|---|
| **Mac mini M4** (`desktop-kde-browser`, Chromium, unprofiled) | `4.900` (`216.55s`), `4.857` (`213.88s`), `4.783` (`218.28s`) — median `4.857`, mean `4.847` | `5.016` (`215.98s`), `5.020` (`209.07s`), `4.982` (`216.34s`), plus `adabc852` **`5.081`** (`217.05s`, `app-chromium-3: 66.76s`) — mean `5.025` | **Beyond noise: `-3.39%` per suite (`95% CI -5.65..-1.08%`, bootstrap `-6.86..+0.23%`), `15/5` suites faster, score `4.847 -> 5.025` (+3.7%)** |
| **Rented M4** (`speedometer-natemu`, Firefox, unprofiled) | 2 runs × 3 boots: `3.904` (`260.54 ms`), `3.940` (`258.02 ms`) — 6-boot median `3.905`, mean `3.922` | 3 runs × 3 boots: `721013ee` `3.984` (`254.53 ms`), `3.947` (`256.84 ms`); `adabc852` **`3.983`** (`255.46 ms`) — mean `3.958` | Within noise: `-0.96%` per suite (`95% CI -2.17..+0.28%`, bootstrap `-3.87..+2.03%`), `14/6` suites faster, score `3.922 -> 3.958` (+0.9%) |

Rented M4 **5 non-browser canaries** (`baa5b6dc` vs `adabc852`, all 5 improved):
- `guest-build`: `6.095 / 4.799s (13.31s)` -> **`6.070 / 4.759s (13.35s)`**
- `guest-hackbench`: `11.148 / 11.144s (24.43s)` -> **`10.654 / 10.598s (23.41s)`** (**-4.7%**)
- `guest-locks`: `3.443 / 3.322s (8.93s)` -> **`3.339 / 3.305s (8.83s)`**
- `guest-mem`: `6.930 / 6.665s (15.79s)` -> **`6.862 / 6.687s (15.76s)`**
- `guest-sqlite`: `3.809 / 3.547s (9.49s)` -> **`3.729 / 3.587s (9.45s)`**

Confirming **`adabc852` profiles** (`boot-1` sums on M4; counters from `unified` stats):
- **Mac mini M4 `desktop-kde-browser-profile`** (`245s` wall, `boot_s 219.88s`, score `4.842`, disjoint phase sum): `guest 139.681s`, `miss 18.976s`, `lookup 13.849s`, `link 11.442s`, `enter+enter_copy 3.281s` (`2.838+0.443`), `revalidate 1.555s`, `patch 1.353s`, `system 4.962s`; `guard_misses 14,596,599` (`3,776,908` PIC, `375,590` global), `gtlb_clears 1,706`, `gtlb_fills 439,494`, `link_trips 22,054,849` (`links_local 7,531,058`, `links_guarded 5,175,993`, `links_checked 1,169,723`, `links_deferred_synced 2,239,369`, `link_none.moved 15,864,576`), `l1_direct_fills 3,215,330`, `sys_current_misses 21,106,583`.
- **Rented M4 `speedometer-profile`** (`82s`, score `3.870`, `geomean_ms 262.00`): `guest 61.168s`, `miss 8.390s` (-19.8% vs Wave 0 `10.464s`), `lookup 6.291s`, `link 4.502s`, `enter+enter_copy 1.336s` (`1.147+0.189`, -36.1%), `revalidate 0.630s` (-54.4%), `patch 0.674s` (-22.6%), `system 1.589s`; `guard_misses 4,981,248` (`1,643,508` PIC, `66,684` global), `gtlb_clears 185`, `gtlb_fills 75,229`, `link_trips 9,511,265` (`links_local 3,865,098`, `links_guarded 1,296,405`, `links_checked 232,777`, `links_deferred_synced 404,953`, `link_none.moved 7,397,593`), `l1_direct_fills 3,964,701`, `sys_current_misses 9,390,414`.
- **Rented M4 `web-tooling-profile`** (`105s`, `boot 103.39s`): **`9.11` runs/s** (`guest 115.46s`, `shadow 15.36s`, `host 9.32s`, `abort 4.59s`, `miss 4.11s` [-14.4%], `lookup 2.03s`, `link 1.63s`, `system 0.80s`, `enter+enter_copy 0.62s` [`0.54+0.08`, -29.8%], `revalidate 0.28s` [-35.3%], `patch 0.19s` [-20.8%]).

### 4.4 Multi-Mac Correctness Verification (`adabc852`)

- **M3 (`Kawaii-MacAir-3.local`, incl. AFP):**
  - `tests/unit -k rust-afp`: `5 passed, 265 skipped, 85 deselected` (`23.17s`)
  - `tests/fp -k "True"`: `2,328 passed, 2,330 deselected` (`146.87s`)
  - `tests/devices`: `56 passed` (`59.13s`)
  - `tests/system -k "not k1-qemu-reference"`: `15,657 passed, 268 skipped, 40 deselected` (`29m 11s`)
- **M2 Max (local):**
  - `./tools/natemu-test run` (`boot, devices, faults, interp, io, programs, smp, static, system`): `103,920 passed, 1,112 skipped, 5,171 deselected, 44 excluded, 9 not-runnable, 1 known-bug-passed` (`block-abandoned-worker-retire-timeout`), with `1` host-`PATH` build failure on `tests/static/family.toml::fexc/fexc-replay` (`BuildFailure` because `/usr/local/RemoteDevelopmentToolkit/bin/cmake` [`x86_64`] shadowed `/opt/homebrew/bin/cmake` [`arm64`]).
  - Re-run with `/opt/homebrew/bin` first on `PATH` (`./tools/natemu-test run tests/static/family.toml -k fexc-replay`): `2 passed, 36 deselected` (`33.07s`).

### 4.5 Remaining Direction-2 Follow-up

`link_none.moved` remains high (`7.40M` Firefox, `15.86M` Chromium) because non-linking CPL-3 `RDTSC`/`CPUID`/`XGETBV`/`NOP_RUN` helpers, `rep_exit`, and dispatch declines still enter `svc::LINK`; filtering or handling those without `svc::LINK` traps (alongside Directions 1, 3, and 4) is the next highest-leverage runtime dispatch follow-up.

---

## 5. Wave-2 Non-Interpreter Parallel Tracks, Pooling, Review, and Final Verification (December 4, 2026)

Five parallel tracks (excluding Tier-0 / interpreter directions) were prototyped in isolated worktrees on top of `dir2-dispatch-perf` (`272b7851` = `adabc852` + doc/benchmark updates), screened independently on the M4 machines, stacked onto `dir2-dispatch-perf`, reviewed independently, hardened in `ce945856`, and verified across all four Macs.

### 5.1 Phase 0 Arena Ceiling & Track A (`exp-w2-arena`) Drop

- **Arena sizing on 16 GiB M4s (`machine.shared_code_mib`):**
  - On Mac mini M4 (`8 GiB` VM RAM), `machine.shared_code_mib = 1536` eliminated `resets.code` (`3 -> 0`) but caused `1.77–1.78 GiB` swap and regressed Chromium `desktop-kde-browser-profile` (`4.842 -> 4.092`) and unprofiled `desktop-kde-browser` (`5.081 -> 4.296`).
  - On Rented M4 (`0` swap), `1536` / `1024 MiB` eliminated `resets.code` (`1 -> 0`) but grew L2 (`64 -> 128–192 MiB`), adding `+1.6–1.8 s` to `guest` and regressing Firefox `speedometer-natemu` (`3.983 -> 3.923` unprofiled; `3.822` and `3.815` profiled).
- **Lock-free dead-chunk reclamation:** Rejected as unsound under untracked `Form::Guarded`/`GuardedPic` branches and async SGI drain; **Track A (`exp-w2-arena`) dropped**.

### 5.2 Parallel Track Screening (Same-Machine M4)

| Track (`branch` -> `dir2-dispatch-perf` commit) | Scope | Same-Machine M4 Screening Results | Decision |
| --- | --- | --- | --- |
| Track A (`exp-w2-arena`) | Oversized code arena / dead-chunk reclamation | Regressed MM4 (`4.842 -> 4.092` / `5.081 -> 4.296`) and RM4 (`3.983 -> 3.923`) | **Dropped** |
| Track B1 (`exp-w2-link-moved` -> `e2eb62d0`) | Inline CPL-3 64-bit `RDTSC` under `CR4.TSD=0` (`CODE_CONTEXT_BITS = 37`, bit 36 `cpl==3 && CR4.TSD`); in-frame `try_frame_sys` (`RDTSC`/`RDTSCP`/`CPUID`/`XGETBV`/`NOP_RUN`, `page_record::answer_or_walk` in `sys_fast`); in-frame `try_rep_exit_zero` (`RCX == 0`); `u4-link-moved` + `u4-link-moved-mutated` | MM4 Chromium **`4.952`** (`+2.3%` vs `4.842`, `link_none.moved -46.3%`, `link -26.5%`); RM4 Firefox **`3.871`** (`link_none.moved -42.1%`, `link -26.4%`, `revalidate -34.3%`); RM4 WTB `8.96` (`link -18.5%`) | **Kept** (`e2eb62d0`) |
| Track B2 (`exp-w2-el0-l2`, `fb4405b3`) | Extra 6 MiB EL0-RO L2 table | Regressed all 3 targets: MM4 Chromium **`4.814`** (`216.84s`), RM4 Firefox **`3.794`**, RM4 WTB **`8.73`** (`-4.2%`) | **Dropped** |
| Track C1 (`exp-w2-shadow-fast` -> `4ba031b2`) | O(1) 512 KiB 4-way `PC_HINTS_TABLE` (preserving `LOOKUP_BYTES = 78 MiB`); single-walk `fault_around` (`valid_table`/`fill_table` + `fault_around::Adaptive`); lean `abort_fast` (`install_returning`) | MM4 Chromium **`5.040`** (`+4.1%`, `abort -25.8%`, `miss -16.4%`); RM4 WTB **`9.18`** (`abort -53.4%`, `shadow+abort -18.1%`); RM4 Firefox **`3.861`** profiled (`abort -40.0%`, `miss -13.3%`) / **`3.977`** unprofiled | **Kept** (`4ba031b2`) |
| Track C2 (`exp-w2-compile-fast` -> `e6be144f`) | 64B unrolled `FexcRepStos` (`stp q0, q0, [x11]`, pinned in `admission/structure.rs`, 26 `boot.digests` entries, zero `third_party/FEX` edits); in-process `libfexc.dylib`; slimmed `host_work` (`SHARDS=64`, `has_dropped`, zero-alloc formatters, single-pass `admit_records`) | MM4 Chromium **`4.954`** (`+2.3%`, `TodoMVC-jQuery 384.3ms`, `Charts-chartjs 399.6ms`); RM4 Firefox **`3.870`** (`host 27.763s` vs `~29.9s`); RM4 WTB **`9.09`** (`106.24s`) | **Kept** (`e6be144f`) |

### 5.3 Wave-3 Aggregation, Independent Soundness Review & Hardening (`ce945856`)

Tracks B1 (`e2eb62d0`), C1 (`4ba031b2`), and C2 (`e6be144f`) stacked cleanly on `272b7851`. An independent `pro` soundness review found **1 P0**, **2 P1**, and **1 P2**, all fixed and committed in `ce945856`:

1. **P0 — `ProgramHook::needs_subprocess()` missing `flush_peers` (`crates/driver/src/drivers/program.rs`):** Added `|| self.flush_peers.is_some()` so `--flush-peers` (`shared-flush-private`) routes through subprocess/barrier mode rather than `libfexc.dylib`; added unit test `program_hook_needs_subprocess_covers_flush_peers` (with `Doorbell::none()` exposed under `feature = "testing"` in `crates/host/src/vm.rs`). **Negative mutation:** reverting this check failed both `program_hook_needs_subprocess_covers_flush_peers` and `shared-flush-private@4-{default,one}` (`timeout waiting for peer hold/release: compiler false`).
2. **P1 — `Verifier::bulk_loop` missing 32-bit guard (`crates/host/src/admission/structure.rs`):** Added `if self.c.bits32 { return None; }` and unit test `bulk_rep_stos_loops_are_pinned` calling `structure::check` directly (`bits32: false` -> `bulk = true`, `bits32: true` -> `"not forward"`). **Negative mutation:** reverting the check failed `bulk_rep_stos_loops_are_pinned` (`guest-RIP move at 0xb4`).
3. **P1 — `rip == s.stop_at` guards in fast paths (`crates/runtime/src/execution.rs`):** Added `rip == s.stop_at` checks in `sys_fast`, `try_frame_sys` (`NOP_RUN` loop), `miss_fast`, and `guard_miss_fast`, plus `u4-stop-at-fast` (`tests/system/run_u4.py`, `tests/system/family.toml`). Documented transparently as defense-in-depth for self-owned blocks across sequential `execution::run()` calls: mutating those four checks out still passed `u4-stop-at-fast` because `admit()`/`debug_refuses()` already guards peer-owned blocks.
4. **P2 — `Answers::forget` `has_dropped` ordering (`crates/host/src/execution.rs`):** Moved `self.has_dropped.store(true, Release)` inside the `self.dropped.lock()` critical section.
5. **System test alignment (`tests/system/run_k1.py`):** Switched `miss-system` from `CPUID` (`0fa2`, now handled in-frame by `try_frame_sys`) to CPL-0 `WBINVD` (`0f09`), keeping `0fa2` for `l1-dup`.

### 5.4 Wave-4 Interleaved Unprofiled M4 A/Bs, Confirming Profiles, Canaries, and 4-Mac Verification (`ce945856`)

**Interleaved Unprofiled Browser A/Bs (`main` `aa262cc9` vs pooled `dir2-dispatch-perf` `ce945856`):**

| Machine / Suite | `main` (`aa262cc9`) | `dir2-dispatch-perf` (`ce945856`) | Delta (same-machine, non-overlapping) |
| --- | --- | --- | --- |
| **Mac mini M4** (`desktop-kde-browser`, Chromium, 3× interleaved) | Score: `4.915, 4.942, 4.902` (median **`4.915`**)<br>Wall: `210.11, 211.51, 224.34s` (median **`211.51s`**) | Score: `5.218, 5.195, 5.145` (median **`5.195`**)<br>Wall: `202.92, 199.85, 203.82s` (median **`202.92s`**) | **`+5.7%`** score (`-8.6 s` wall); **16/20** suites faster (`TodoMVC-React-Complex-DOM -13.7%`, `TodoMVC-React-Redux -11.5%`, `NewsSite-Next -10.8%`, `Perf-Dashboard -9.0%`, `ES6-Webpack-Complex-DOM -8.8%`, `TodoMVC-Vue -8.2%`, `TodoMVC-Svelte-Complex-DOM -8.1%`, `Angular-Complex-DOM -6.9%`; `Charts-chartjs +16.1%`, `TodoMVC-JavaScript-ES5 +6.8%`) |
| **Rented M4** (`speedometer-natemu`, Firefox, 2× 3-boot = 6 boots/side) | Score: `3.950, 3.938, 3.905, 3.878, 3.914, 3.907` (median **`3.910`**, mean **`3.915`**)<br>Geomean: median **`259.47 ms`** | Score: `4.077, 4.058, 4.057, 4.032, 4.032, 4.009` (median **`4.045`**, mean **`4.044`**)<br>Geomean: median **`250.81 ms`** | **`+3.4%`** median score (`-3.3%` geomean); **19/20** suites faster (`Charts-chartjs -26.5%`, `TodoMVC-Svelte-Complex-DOM -5.9%`, `TodoMVC-React-Complex-DOM -5.6%`, `TodoMVC-Preact-Complex-DOM -5.2%`, `NewsSite-Next -4.7%`, `TodoMVC-Lit-Complex-DOM -4.4%`, `Editor-CodeMirror -4.3%`, `Angular-Complex-DOM -4.2%`; only `React-Stockcharts-SVG +17.2%`) |

**Confirming Profiles (`ce945856`):**
- **Mac mini M4 `desktop-kde-browser-profile`:** score **`5.079`**, `211.35s` (`guest 145.234s`, `host 62.962s` [`fexc 29.856s`, `admit 6.569s`, `lookup 4.731s`, `keep 3.634s`], `miss 16.690s`, `shadow 16.372s`, `lookup 16.065s`, `link 9.163s`, `abort 8.503s`, `revalidate 1.078s`; `link_trips 14,756,277`, `link_none.moved 8,582,406` [-45.9% vs `adabc852` `15.86M`], `sys_current_misses 14,028,339`, `resets.code 3`).
- **Rented M4 `speedometer-profile`:** score **`3.943`**, `geomean_ms 257.68 ms` (`guest 61.606s`, `host 26.412s` [`fexc 13.471s`, `admit 3.071s`], `miss 7.095s`, `lookup 6.635s`, `shadow 5.853s`, `link 3.369s`, `abort 2.362s`, `revalidate 0.413s`; `link_trips 6,431,782`, `link_none.moved 4,299,489` [-41.9% vs `adabc852` `7.40M`], `sys_current_misses 6,380,203`, `resets.code 1`).
- **Rented M4 `web-tooling-profile`:** **`9.33` runs/s**, `101.44s` (`guest 117.628s`, `shadow 14.313s`, `host 9.193s` [`fexc 4.780s`, `admit 1.124s`], `miss 3.967s`, `lookup 2.243s`, `abort 2.217s` [-51.7% vs `adabc852` `4.59s`], `link 1.341s`, `enter 0.502s`).

**Rented M4 Non-Browser Canaries (`baa5b6dc` baseline vs `ce945856`, cold / warm `wall_s`, all `verified=True`):**
- `guest-build`: `6.095 / 4.799s` -> `6.178 / 4.771s` (`guest 6.15 / 4.80s`)
- `guest-hackbench`: `11.148 / 11.144s` -> **`10.851 / 10.870s`** (`guest 10.84 / 10.88s`, **`-2.7% / -2.5%`**)
- `guest-locks`: `3.443 / 3.322s` -> `3.483 / 3.378s` (`guest 3.44 / 3.41s`)
- `guest-mem`: `6.930 / 6.665s` -> **`6.549 / 6.535s`** (`guest 6.53 / 6.58s`, **`-5.5% / -2.0%`**)
- `guest-sqlite`: `3.809 / 3.547s` -> `3.742 / 3.565s` (`guest 3.73 / 3.55s`)

**Multi-Mac Correctness Verification (`ce945856`):**
- **M3 (`Kawaii-MacAir-3.local`, incl. AFP):**
  - `tests/unit -k rust-afp`: `5 passed, 268 skipped, 85 deselected` (`57.57s`)
  - `tests/fp -k "True"`: `2,328 passed, 2,330 deselected` (`117.49s`)
  - `tests/devices`: `56 passed` (`58.17s`)
  - `tests/system -k "not k1-qemu-reference"`: `15,678 passed, 268 skipped, 40 deselected` (`33m 14s`)
- **M2 Max (local):**
  - `./tools/natemu-test run` (`boot, devices, diag, faults, fp, interp, io, programs, smp, static, system, unit`): `106,380 passed, 1,116 skipped, 530 deselected, 242 excluded, 2,329 not-runnable, 1 known-bug-passed` (`47m 48s`).
  - `6` load-contention timing flakes under 8-core saturation (`k1-pic-flush`, `k2-stifirst`, `shared-stop-flush`, `u4-guard-xkill-far`, `exit-fw-natemu`, and `rust/all::channel_detects_a_dead_or_hung_server` at `2.396s` / `2.208s`) all passed cleanly on isolated reruns: all 5 system/boot units passed together on rerun (`30s` unit time), and `tests/unit -k "rust/all"` passed alone (`1,139 passed, 15 skipped, 85 deselected, 2 known-bug`, exit 0, `75.24s`).
  - **Replay gate fix (`only_bulk_stos` in `tools/fexc/replay.py`):** Bounded the intentional 64-byte `FexcRepStos` `Loop64` insertion and its two `STORE_PAIR` sites (`width=32`, `data_class=1`) plus mutation checks (`inside Loop64`, `outside Loop64`, and `Loop64` site record). `./tools/natemu-test run tests/static/family.toml -k "fexc-replay"` passed (`2 passed, 36 deselected` in `36.18s`: `53,210` requests, `0` unexpected differences, `1,111` bounded by `only_bulk_stos`, `0` uncaught mutations; `fexc-replay-order` `0` differences across `53,174` + `82` 32-bit requests).
  - **Remaining `--gate` cases (skipping the `8,339` items already covered above):** `./tools/natemu-test run tests/bench/family.toml tests/correctness/family.toml -k "census-check or (i386 and part-1)"` passed (`127 passed, 502 deselected, 12 expected-fail` in `89.32s`), closing all `8,343` `--gate` items across M2 Max and M3 (`ce945856` + `tools/fexc/replay.py`).
