# Amendment to Multiblock Optimization Design: Hot-Page Tiering + Variant C on Top of `tier0-flags`

**Date:** December 16, 2026 (revised after independent review and `tier0-flags` completion)  
**Amends:** [2026-12-14-multiblock-optimization-design.md](2026-12-14-multiblock-optimization-design.md) and [2026-12-14-multiblock-optimization-plan.md](../plans/2026-12-14-multiblock-optimization-plan.md)  
**Base:** `tier0-flags` (`fad22596`, 12 commits on `main` `94b87e52`; `tier0-fp-handoff` `c5030dd9` held constant/excluded from initial Stage 1 comparisons); Phase 1–4 evidence on `multiblock-opt` (rebased onto `tier0-flags`, FEX `0641613f`).  
**Status:** Ready for Stage 1 prototyping (incorporates `tier0-flags`, independent review corrections, `Warm`/`Persistently Hot` replay data, progress-guarantee and lifetime contracts).

---

## Executive Summary

**Goal pivot:** The December 14 plan used a ~2% net warm web/desktop speedup as its investment bar. Based on Phases 1–4 and the `tier0-flags` browser results, this amendment pivots the target to:
- **Neutral-to-positive web/desktop experience** relative to `tier0-flags` (keeping Speedometer, KDE desktop, boot, and cold iteration 1 within noise or better), and
- **Strong gains on compute-intensive and hot-CFG workloads** (`zstd`, `sqlite`, compilers, codecs, raytracing/rasterizing).
- **Success criteria:** judge strictly on end-to-end M4 timings; treat promoted coverage as a diagnostic metric, not a hard gate.

**Why this pivot is justified by the data:**
1. **Tier-0 codegen & density (`tier0-flags`, now done) already delivered meaningful web gains (owner-reported runs):**
   - **Chromium (in KDE, 6 runs/version):** `5.72 → 5.93` average (**`+3.7%`**).
   - **Firefox (standalone, 3 runs/version):** `5.07 → 5.22` median (**`+2.9%`**).
   - Straight-line whole-block handoff (`tier0-fp-handoff`, `c5030dd9`, covering all unsupported straight-line Tier-0 prefixes, not only FP/SIMD) also exists on top of `tier0-flags` and will be evaluated/held constant separately so Stage 1 isolates promotion cleanly.
   - Those pure-Tier-0 gains exceed the entire impossible zero-cost ceiling (`+1.1%`) of the December 14 per-block multiblock design — and because `tier0-flags` shrinks the gap between Tier-0 and single-block `fexc`, **eliminating fixed promotion overhead** and targeting **multi-block Variant C** (which beats single-block `fexc` by 23%–31.5% on hot loops) are now the two things that matter.
2. **The December 14 promotion & multiblock design fell short on web/desktop:**
   - Fixed promotion overhead (`-2.6%`) nearly cancelled single-block `fexc` (`+2.4%`) on Firefox Speedometer (`-0.3%` net vs `tier0`, `+2.2%` slower boot, `-1.9%` cold iter 1), and local-exit `NOP` padding (`fexc-local`) regressed Firefox by **`-1.6%` vs `stock`** (`-1.9%` vs `tier0`).
   - Per-block, Tier-0-only nomination reached only **`5.9%` EL0 (`3.3%` busy CPU)** on Firefox and **`7.6%` EL0 (`3.4%` busy CPU)** on Chromium Speedometer, capping realistic single-page multiblock (**B/C**) at **`+0.17%..+0.77%` busy CPU** on Firefox and **`+0.17%..+0.44%`** on Chromium (`+1.11%` / `+1.16%` impossible ceiling).
   - **Variant D (general fault-recovery maps) added `0.0%` over Variant C on `zstd`** once loop headers were held constant (and `-8.9%..-10.5%` on `desktop`'s tight 13-insn loop, so D is deferred rather than permanently ruled out).
3. **New two-stage direction (rebased on `tier0-flags`):**
   - **Stage 1 — Low-tax, selective hot-page promotion:** drop 500 Hz GIC bells to **`100 Hz`** (counting `TIER0` samples only, decoupled from `SLOTTED` so cold Tier-0 blocks carry zero `NOP` slots and zero `DETACHED` handover), build **two-level 4 KiB page hotness** together in one prototype (**`Warm` `K=2`** for immediate `prefer_fexc` on new misses + **`Persistently Hot` `K=3`**, comparing `K=4`, for deferred coalesced whole-page turnover with a bounded fallback stop), carry page hotness safely across its own promotion-induced `page_gen` bump, retain mandatory structural/recovery invariants, and measure live M4 results vs `tier0-flags`.
   - **Stage 2 — Lean Multiblock Variant C (+ SSE/AVX FP/SIMD) for compute & hot CFGs:** build **Variant C** (defer **D**), allow SSE/AVX inside regions after inspecting Chromium's `0x7f695e014000`, keep heavy independent cross-checks (`iced-x86`, `--code-shape`) debug/test-only, and defer async memory-ring compilation and cross-page call inlining (**Variant E**) until live measurements justify them.

---

## Part 1 — Why the Original Design Was Not Good Enough (Evidence)

All observed numbers keep machines strictly separate; projections and offline trace replays are reported separately from live observations.

### 1.1 Ordinary promotion overhead (`-2.6%`) + `fexc-local` regression (`-1.6%`) on Firefox Speedometer

**Observed — Rented M4 (Apple M4, 16 GB, `ff4897b6`/`abfb7132`/`9440de1f`, pre-`tier0-flags`, 2026-12-14/15).**  
Launch: `engine.compile_cache = "off"`, ordinary `{runtime}`, `debug.translation.tier0 = true`, default 500 Hz bell, `promotion_threshold = 8`, `promotion_budget_bytes = 4 MiB`. `zstd`/`sqlite`: 1 vCPU, 2048M, 2 alternating reps each; `firefox`: 4 vCPUs, 4 GiB, 3 boots × 5 iters. All `contended = []`, `verified = true`/`pass = true`, 0 refusals/races.

**Four-way comparison (`mb-{zstd,sqlite,firefox}-{tier0,stock,pad,local}`):**

| Workload | `tier0` | `stock` | `pad` | `local` | `pad` vs `stock` | `local` vs `stock` |
|---|---:|---:|---:|---:|---:|---:|
| `zstd` warm (s) | 2.964 | 2.518 (`-15.0%`) | 2.518 | **2.479** | `0.0%` | **`-1.5%`** (win) |
| `sqlite` warm (s) | 3.877 | 3.870 (`-0.2%`) | 3.830 | 3.860 | `-1.0%` | `-0.3%` (flat) |
| `firefox` score (med) | **5.091** | 5.076 (`-0.3%`) | 5.020 | 4.995 | **`-1.1%`** | **`-1.6%`** (loss) |
| `firefox` warm 2–5 | **5.302** | **5.302** (`0.0%`) | 5.234 | 5.191 | `-1.3%` | **`-2.1%`** (loss) |
| `firefox` host boot (s) | **59.78** | 61.10 (`+2.2%`) | 60.82 | 60.87 | `-0.5%` | `-0.4%` |

*(Mac mini M4 clean 1-vCPU controls at `ff4897b6`, cool, 0 thermal events, replicated `zstd` `-14.1%` warm [`3.104 s → 2.665 s`] and `sqlite` `-0.1%` [`4.000 s → 3.996 s`]. Mac mini M4 4-vCPU `firefox`/`desktop` runs from `23:23–23:48` were discarded after `pmset -g log` recorded 230 `ThermalEvent: Ignored DarkWake thermal emergency signal` entries starting at `23:46:19`.)*

**Firefox gap attribution waterfall (`mb-firefox-attr-*`, Rented M4, `9440de1f`, 3 boots × 5 iters):**

| Stage | Case (`promotion`) | Score med (spread) | Iter 1 | Warm 2–5 | Host boot | Step delta |
|---|---|---:|---:|---:|---:|---|
| 1. `tier0` | `mb-firefox-tier0` (`off`) | **5.091** (0.043) | 4.255 | **5.302** | 59.78 s | baseline |
| 2. `slot` | `mb-firefox-attr-slot` (`slot`) | **5.046** (0.027) | 4.195 | 5.264 | 60.58 s | **`-0.9%`** / `+0.80 s` (per-block `NOP` slot) |
| 3. `sample0` | `mb-firefox-attr-sample0` (`fexc`, `thr=1e9`) | **4.987** (0.048) | 4.200 | 5.202 | 60.81 s | **`-1.2%`** / `+0.23 s` (500 Hz GIC bells, verified 0 installs) |
| 4. `identical` | `mb-firefox-attr-identical` (`identical`, `thr=8`) | **4.959** (0.169) | 4.107 | 5.172 | 61.60 s | `-0.6%` *(within spread)* / `+0.79 s` (detached placement/redirect) |
| 5. `stock` | `mb-firefox-stock` (`fexc`, `thr=8`) | **5.076** (0.075) | 4.172 | **5.302** | 61.10 s | **`+2.4%`** (`fexc` codegen; `-0.3%` net vs `tier0`) |

**Takeaways from Phase 1:**
- **Web is highly L1i-sensitive:** a single 4-byte `NOP` per block (`slot`: `-0.9%`; `pad`: another `-1.1%`) measurably hurts Firefox Speedometer.
- **Synchronous promotion compile time was tiny:** `mb-firefox-attr-stock-counters` recorded only **125 installed blocks (`91 KiB`, `5.23 ms` total compile time)** out of **18,104 distinct block owners** sampled at 500 Hz (`sample0-counters`), alongside **8 store flushes (2/vCPU)**.
- **Fixed promotion overhead (`-2.6%`)** — not compile blocking — is why `stock` trailed `tier0` on Firefox. On top of `tier0-flags` (`+2.9%` Firefox / `+3.7%` Chromium), keeping a `-2.6%` tax would give back most of `tier0-flags`'s web gain.

### 1.2 Per-block, Tier-0-only nomination leaves web/desktop coverage too thin

**Observed — Phase 2 graph discovery (`fexc-discover`, `TESTKIT_SAMPLE_US=2000`, `ea82262f`/`06577038`, FEX `0641613f`, 0 `iced-x86` verification mismatches, 0 lost samples, 0 dropped nominations/handovers):**

| Workload (case, machine) | EL0 (`EL0/busy`) | Joined (`% EL0`) | `full_iced` closed cyc | `full_iced` MB-gain | `full_iced` calls | Leading cuts (`full_iced`) |
|---|---:|---:|---:|---:|---:|---|
| `zstd` (`mb-discover-zstd`, Rented M4) | 2,669 (81.4%) | 69.0% | **56.9%** | **60.0%** | 2.1% | `budget_blocks`, `return` |
| `sqlite` (`mb-discover-sqlite`, Rented M4) | 3,935 (86.0%) | 44.0% | **13.3%** | **32.5%** | 15.2% | `return`, `budget_blocks`, `page_boundary`, `call` |
| `firefox` (`mb-discover-firefox`, Rented M4) | 28,291 (55.1%) | **5.92%** | **1.34%** | **4.41%** | **2.00%** | `budget_blocks`, `rmw_lock`, `call`, `return` |
| `desktop` Chromium SP (`mb-discover-desktop`, M2 Max) | 46,463 (~44.9%) | **7.61%** | **1.64%** | **3.11%** | **1.54%** | **`fp_vector`** (1,626), `budget_blocks`, `return`, `call` |

**Why web coverage collapsed under the original design:**
1. **Flat working set vs. per-block `K=8` threshold:** Across the whole `mb-discover-desktop` run (`78,578` EL0 samples across KDE + Chromium), **52.3% of EL0** (`41,115`) was unnominated `tier0` blocks that never hit 8 samples individually before suite switches or store flushes.
2. **`CLASS_SPLIT` exclusion & `fp_vector` cuts (with correction):** In the same whole `mb-discover-desktop` run, another **30.2% of EL0** (`23,731`) was classified as `CLASS_SPLIT` (untracked by `SLOTTED | TIER0` promotion), and `fp_vector` was the #1 graph cut inside nominated Chromium Speedometer blocks (`1,626` samples). *Correction from review:* `crates/runtime/src/bell.rs` assigns `CLASS_SPLIT` whenever `hot_size != 0` before checking `TIER0`, so `CLASS_SPLIT` **does not prove** that all `30.2%` consists of FEX FP/SIMD blocks — nor that those blocks run on Chromium's Speedometer critical-path thread (see §2.2).

### 1.3 Isolated EL0 HVF TSO loop replays: C/E win big, D adds little

**Variant definitions** (from [2026-12-14-multiblock-optimization-design.md](2026-12-14-multiblock-optimization-design.md#3-compare-five-variants-on-the-selected-loops), summarized here for self-containment):

| Variant | What it compiles & preserves | Design question tested |
|---|---|---|
| **A** (`A-stock`, `A-local`, `A-restricted`) | Ordinary single-block `fexc` with linked exits (`stock`, `local` exit bypass, and `restricted` matching `B`'s flag/alignment rules). | Baseline: what cost remains after single-block local-exit fixing? |
| **B** (canonical closed graph) | One single-page multi-block CFG keeping canonical guest register/flag state at **every** internal guest block boundary and every precise fault site. | What does closing internal edges alone buy over `A`? |
| **C** (selective canonical boundaries) | `B`'s single-page CFG, keeping canonical state at **loop headers, preemption stops, external exits, and existing precise fault sites**, while allowing values/flags to stay live in host registers across other internal blocks. | What does relaxing non-header internal boundaries buy over `B` without adding general fault-recovery maps? |
| **D** (relaxed internal fault recovery; replay-only ceiling) | Same graph, loop headers, stops, and observable output as `C`, but relaxes internal fault-site state preservation across faultable loads/stores (the upper bound of general deoptimization/recovery maps). | How much extra speedup could general fault-recovery/deopt maps buy over `C`? |
| **E** (cross-page call inlining) | Single-page caller with a hot **cross-page callee inlined** (preserving real stack effects, page guards, and guarded returns), compared against `E-out-of-line` (same caller keeping the call out-of-line). | What does cross-page call inlining buy on call-heavy loops? |

**Observed — Two-M4 replication (`mb-loop-replay`, commit `1c24ca0c`, 3× runs each on Mac mini M4 [0 thermal events] and Rented M4, Apple TSO `ACTLR_EL1=2`, all 5 negative checks and 9 `stop_checks` PASS):**

| Loop / Variant | DynInsns/it | Mac mini M4 med (`ns/it`) | Mac mini M4 vs `A-stock` | Rented M4 med (`ns/it`) | Rented M4 vs `A-stock` |
|---|---:|---:|---:|---:|---:|
| `zstd 0x44c1e8` `A-stock` / `A-local` | 44.28 / 40.28 | 1.218 / 1.097 | `1.000×` / `-10.0%` | 1.193 / 1.099 | `1.000×` / `-7.9%` |
| `zstd 0x44c1e8` **`B`** / **`C`** | 38.28 / 32.30 | 0.987 / **0.834** | `-19.0%` / **`-31.5%`** | 0.987 / **0.834** | `-17.2%` / **`-30.1%`** |
| `zstd 0x44c1e8` **`D`** | 30.30 | 0.842 | `-30.9%` (**`+1.0%` vs `C`**) | 0.841 | `-29.5%` (**`+0.8%` vs `C`**) |
| `desktop 0x7fddb992ed60` `A-stock` | 19.01 | 0.467 | `1.000×` | 0.466 | `1.000×` |
| `desktop 0x7fddb992ed60` **`B`** / **`C`** | 15.02 / 15.02 | 0.360 / **0.358** | `-22.9%` / **`-23.4%`** | 0.353 / **0.363** | `-24.3%` / **`-22.0%`** |
| `desktop 0x7fddb992ed60` **`D`** | 13.02 | 0.326 | `-30.1%` (`-8.9%` vs `C`) | 0.325 | `-30.2%` (`-10.5%` vs `C`) |
| `sqlite 0x46c8ec→0x409840` `A-stock` | 110.69 | 3.371 | `1.000×` | 3.389 | `1.000×` |
| `sqlite 0x46c8ec→0x409840` `E-ool` / **`E`** | 96.81 / 80.81 | 2.632 / **2.223** | `-21.9%` / **`-34.0%`** | 2.675 / **2.231** | `-21.1%` / **`-34.2%`** |

Once loop headers are held canonical on both `C` and `D`, Apple M4's wide out-of-order core hides `C`'s ~2 remaining fault-precision instructions on spare execution ports — so general fault-recovery maps (`D`) yielded **`0.0%` extra speedup on `zstd`** and only `-8.9%..-10.5%` on `desktop`'s ultra-short 13-insn loop.

### 1.4 Phase 4 projections under the original design (Projected, separate from Observed)

Using Plan §4's `projected_time(..., extra_seconds=0.0)` with Mac mini M4 `1c24ca0c` ratios and Phase 2 busy-CPU exposure weights (charging zero incremental compile/stop/deopt cost):

| Workload | **B** (closed..all MB) | **C** (closed..all MB) | **D** (all MB) | **E** (calls) | Impossible ceiling (34.1% off 100% joined) |
|---|---:|---:|---:|---:|---:|
| **Firefox Speedometer** (busy CPU) | `+0.17%..+0.56%` | `+0.23%..+0.77%` | `+0.73%` | `+0.37%` | **`+1.11%`** |
| **Chromium Speedometer** (busy CPU) | `+0.17%..+0.32%` | `+0.17%..+0.44%` | `+0.42%` | `+0.24%` | **`+1.16%`** |
| **`sqlite`** (1 vCPU warm `3.870 s`) | `+2.18%` | `+3.62%..+8.81%` | `+3.55%` | `+4.45%` | — |
| **`zstd`** (1 vCPU warm `2.518 s`) | `+8.79%` | `+14.61%..+15.39%` | `+14.30%` | — | — |

---

## Part 2 — Proposed Changes (Two-Stage Plan on Top of `tier0-flags`)

### 2.1 Offline rate, granularity & delay sizing (Experiments, two independent traces)

**Experiment A — M2 Max 500 Hz `tier0` (`promotion = "off"`) online-causal replay (`main` `94b87e52`, 2026-12-15):**  
Counts only samples arriving *after* a block or 4 KiB page crosses `K` (1-shot code gets `0%`):

| Workload | Mode (`gran / elig`) | `500 Hz, K=8` (orig) | **`100 Hz, K=2`** | `50 Hz, K=2` |
|---|---|---:|---:|---:|
| **`zstd`** | `block / tier0` | `66.0%` EL0 (`51` blk) | **`66.0%`** (`50` blk) | `61.3%` (`28` blk) |
| **`zstd`** | `page / tier0` | `73.2%` EL0 (`18` pg) | **`73.3%`** (`19` pg) | `71.2%` (`12` pg) |
| **`sqlite`** | `block / tier0` | `38.0%` EL0 (`114` blk) | **`39.3%`** (`154` blk) | `31.3%` (`83` blk) |
| **`sqlite`** | `page / tier0` | `68.7%` EL0 (`65` pg) | **`67.6%`** (`72` pg) | `61.3%` (`50` pg) |
| **Firefox SP** | `block / tier0` | `7.3%` EL0 (`315` blk) | **`7.7%`** (`597` blk) | `4.8%` (`228` blk) |
| **Firefox SP** | **`page / tier0`** | `32.5%` EL0 (`944` pg) | **`32.0%`** (`1,056` pg) | `22.7%` (`547` pg) |
| **Chromium SP** | `block / tier0` | `4.1%` EL0 (`204` blk) | **`4.1%`** (`401` blk) | `2.4%` (`146` blk) |
| **Chromium SP** | **`page / tier0`** | `20.1%` EL0 (`824` pg) | **`20.0%`** (`976` pg) | `12.4%` (`470` pg) |

**Experiment B — Independent 4,000 Hz Firefox Speedometer replay (Rented M4, pre-Tier-0, 170,209 user samples, 40 offsets at 100 Hz):**

| Policy (100 Hz) | Median nominations | Subsequent execution covered | Coverage with **100 ms delay** |
|---|---:|---:|---:|
| `Block, K=2` | 371 | `8.15%` | `7.97%` (`97.8%` retained) |
| **`Page, K=2`** | 679 | **`29.29%`** | **`28.66%` (`97.8%` retained)** |
| **`Page, K=3`** | **338** | **`21.57%`** | **`21.07%`** |
| `Page, K=4` | 202 | `16.82%` | `16.40%` |

**Warm-only vs. turnover breakdown (`Page, K=2` at 100 Hz, same 4,000 Hz trace, 40 offsets):**

| Execution opportunity on warm pages | Share of user block samples |
|---|---:|
| All subsequent execution on warm pages | `29.29%` |
| Previously observed entries (already compiled in Tier-0) | **`24.22%`** (`82.7%` of warm-page opportunity) |
| Previously unseen entries (new misses captured by `Warm`-only) | **`5.04%`** *(remainder `0.03%` rounding)* |

**Critical implications from Experiment B:**
1. **Build `Warm` and `Persistently Hot` together in Stage 1:** `82.7%` of subsequent execution on warm pages revisits entries already observed when the page became warm, so `Warm`-only (`5.04%`) would underperform by itself. Requiring a 3rd sample (`K=3`) before forced turnover still exposes `21.57%` while cutting qualifying pages in half (`679 → 338`).
2. **Real compilation demand must be measured live:** Counting distinct block entries on those hot pages after nomination yielded `2,550` entries at `500 Hz` vs **`8,257` entries at `4,000 Hz` (3.24× higher)**. Because 500 Hz undercounts observed entries and actual compilation demand also depends on cache reuse and invalidation, 500 Hz is neither an accurate estimate nor a strict lower bound — real compile volume must be measured live in the Stage 1 prototype.

**Key design lessons:**
1. **`100 Hz, K=2` matches `500 Hz, K=8` everywhere at 5× fewer interrupts** — dedicated 500 Hz GIC bells are unnecessary.
2. **Promotion tolerates ~100 ms delay on web (`97.8%` retained):** we do not need an immediate precise boundary stop (`doorbell(..., Ring::Promote)` at `crates/runtime/src/execution.rs:6342`) on every threshold crossing, provided tight loops still have a bounded fallback stop.
3. **Per-4 KiB-page hotness captures 3.5×–5× more subsequent execution than per-block** without eager full-page decoding (hotness is aggregated per frame; compilation remains demand-driven on execution).

---

### 2.2 Stage 1 — Low-Tax, Selective Hot-Page Promotion (on Top of `tier0-flags`)

Build and measure Stage 1 on top of `tier0-flags` (`fad22596`; holding `tier0-fp-handoff` constant across comparisons) **before** building a multiblock compiler.

**Starting prototype configuration:**
- **Baseline:** `tier0-flags` (`fad22596`), `promotion = "off"`.
- **Sampling:** `100 Hz` (`10_000 µs` via `PROMOTION_INTERVAL_US` in unprofiled `ring_promotion`; note `--profile` runs ring at `options.interval_us`), counting **`TIER0` samples only**.
- **`Warm`:** `K = 2` (immediate lightweight `prefer_fexc` hint for new misses).
- **`Persistently Hot`:** `K = 3` (also compare `K = 4`), deferred coalesced whole-page turnover with bounded fallback stop.
- **Retirement:** dedicated code-only page-generation helper `cache::retire_page_for_promotion(gpa, old_gen)` (NOT `cache::written` — see Contract 3 below).
- **Benchmark hygiene:** no permanent benchmark-suite expansion for experimental controls until Stage 1 proves a live M4 win.

**Five mandatory Stage 1 implementation contracts:**

1. **Decouple sampling & eligibility from `SLOTTED` (eliminates `-0.9%` slot & `-0.6%` detached taxes):**
   - Today `nomination_gate_in` (`crates/runtime/src/cache_s1.rs:2390`, eligibility check at `:2421`) requires `SLOTTED`, `slot_word == NOP`, `hot_size == 0`, and `can_reach_owner_from_current_chunk`, while `tier0_wants_slot` (`crates/runtime/src/cache.rs:2842`) emits the 4-byte `NOP` slot for *every* active promotion mode.
   - The new hot-page mode (`PROMOTION_HOT_PAGE`, with explicit dispatch in `service_promotion`, `Debug::Promotion::needs_bells()`, and an ABI `MODE` bump if `Control`/`PromotionStore` layout changes) MUST keep `tier0_wants_slot = false` (zero `NOP` slots on Tier-0 blocks, zero `DETACHED` placement).
   - Use a dedicated page-sampling gate (do **not** reuse `nomination_gate_in` / `bell::nominate_sample`): accept any `b.flags & TIER0 != 0` block with `b.flags & (STEP | TAIL_FLAG | SYSTEM | INTERPRETED) == 0` (including copied `TIER0` blocks with `hot_size != 0` and `TRANSLATION | PIC | TIER0` blocks) and read `b.source_gpa[0]` directly.
   - Count **only `TIER0` samples** toward `Warm` and `Persistently Hot` so already-optimized `fexc` blocks never re-trigger turnover.
2. **Filter `TIER0` templates in `reused()` when `prefer_fexc` is active (prevents silent `Warm` bypass):**
   - `place_tier0` sets `RELOCATABLE`, and `cache::share`/`cache::copy` preserve `TIER0` on shared templates. Because `reused()` (`crates/runtime/src/execution.rs:3212`) runs `cache::template()` **before** `try_tier0()` (`:3351`), shared-library / alias misses on a `Warm` page would otherwise copy live `TIER0` templates and bypass `fexc`.
   - Pass `allow_tier0 = !cache::page_prefers_fexc(s.fetch[0], fetch_gen[0])` into `cache::template` → `cache_s1::template_match` (slow path only) so `template_match` skips `b.flags & TIER0 != 0` inside candidate selection (avoiding masking a valid `fexc` `best_abs` in the same bucket) while retaining `fexc` template and `pooled()` reuse.
   - Leave `shared_fast`, `miss_fast`, `guard_miss_fast`, `link_fast`, and `sys_fast` untouched (Promotion Constraint 4).
3. **Code-only page retirement via conditional CAS — do NOT call `cache::written`:**
   - Calling `cache::written(gpa)` unconditionally loops `cur -> cur + 1` (double-bumping on concurrent guest/DMA writes), clears `CODE_PAGES` (allowing `writable_on_read` / `fault_around` on mixed code/rodata pages to install writable shadows and force synchronous TLB shootdowns on recompile), and can trip 16-bit wrap `FLUSH` barriers or `u32` overflow near `GEN_ROLLED`.
   - Implement a dedicated helper `cache::retire_page_for_promotion(gpa, old_gen) -> bool`:
     1. Abort turnover if `old_gen >= GEN_ROLLED - 1` or `(old_gen + 1) & 0xffff == 0`.
     2. Perform a **single conditional `SeqCst` CAS** on `PAGE_GENS[gpa]` from `old_gen` to `old_gen + 1`; if CAS fails (an external write or peer already bumped it), abort without bumping.
     3. Keep `CODE_PAGES` intact and follow `recheck_after_store`'s R4 ordering (`cache_s1.rs:416-433`): `SeqCst` CAS bump → `fence(SeqCst)` → load `CODE_PAGES[gpa]` → `post(peers & !own(), gpa)` + local `invalidate(gpa)`.
   - *Known side effect to measure in Step 2:* because `PAGE_GENS` is per physical frame, turnover at `K=3/4` also retires any `fexc` blocks compiled between `K=2` and `K=3`, pre-existing `fexc`/`SYSTEM`/`TRANSLATION` records on `gpa`, and cross-page blocks with `source_gpa[1] == gpa`.
4. **Deferred servicing, bounded fallback progress guarantee & publish-before-bump lifetime semantics:**
   - Today `service_promotion` (`crates/runtime/src/execution.rs:462`, defined at `:3651`) runs at the slow lookup boundary `find_from`, while `bell::sample` (`execution.rs:6339`, `bell.rs:258`) triggers `Ring::Promote` (`execution.rs:6342`). A fully linked tight Tier-0 loop (e.g. `zstd`) can take repeated sampling interrupts without reaching `find_from`, and on `Ring::Promote`, execution stops at the *next* exit where `s.cpu.rip` may already point to another page.
   - Contract:
     - **State keying:** key hotness per `(store_epoch, frame)` carrying `(expected_gen, state)` where `state ∈ {Cold, Warm, TurnoverPending, Claimed, Promoted}` (compiler-selection hint only, never a correctness invariant).
     - **`Warm` (`K=2`):** publish `(epoch, F, G, Warm)` immediately in shared page-hotness metadata (no stop, no invalidation).
     - **`Persistently Hot` (`K=3` or `4`):** enqueue `(frame, expected_gen)` into a small per-vCPU bounded pending-turnover buffer (e.g. 8–16 frames, coalesced) serviced at `find_from` (discarding entries whose `current_gen != expected_gen`).
     - **Bounded fallback stop:** if a `Persistently Hot` page continues accumulating `TIER0` samples (`K_hot + F`, with small bounded `F` such as `1–2`, ~10–20 ms at 100 Hz) without its turnover being serviced, enqueue `(frame, expected_gen)` into the triggering vCPU's fallback slot and arm `Ring::Promote` — so **any** vCPU stuck in a tight Tier-0 loop retires `F` in bounded time (even if the original nominating vCPU halted) without relying on `s.cpu.rip`.
     - **Publish-before-bump with CAS rollback (servicing commit time):** enforce "at most one turnover winner per `(store_epoch, F, G)`" inside `service_promotion` by first CAS-ing hotness `(epoch, F, G, Warm|TurnoverPending) → (epoch, F, G + 1, Claimed)` **before** calling `retire_page_for_promotion(F, G)`. If `retire_page_for_promotion` returns `false` (external write won the `PAGE_GENS` CAS or wrap refused), **roll back** the hotness slot to `Cold` so `prefer_fexc` never leaks across SMC/OS page reuse; if `true`, transition `Claimed → Promoted` at `expected_gen = G + 1`.
     - **Reader visibility & expiration:** treat `prefer_fexc` as active iff `entry.epoch == store_epoch` and (`current_gen == entry.expected_gen` in `{Warm, Claimed, Promoted}` **or** `current_gen + 1 == entry.expected_gen` in `{Claimed, Promoted}` during the brief publish-to-bump window; readers never overwrite `<` as expired). Any genuine external write (`current_gen > entry.expected_gen`) or whole-store flush (`store_epoch` change) expires the entry automatically.
5. **Retain mandatory runtime admission invariants; measure `admit` under `tier0-flags`:**
   - Retain mandatory structural, control-flow, and recovery invariants in release mode regardless of admission cost.
   - Keep heavy independent cross-checks (`iced-x86`, `--code-shape`) strictly in debug/test builds.
   - Measure actual host `admit` time under `tier0-flags` + Stage 1 (the earlier `3.1–6.6 s` figures were pre-Tier-0 4-vCPU sums); optimize only via deduplication/caching of validated objects if `admit` is actually material.

**Pre-Stage-2 diagnostic (Step 0):**
- Inspect the 4 `CLASS_SPLIT` blocks on page `0x7f695e014000` (`26.0%` of Chromium Speedometer EL0 in the M2 Max trace) to identify their actual x86 instructions, originating compiler, process, and thread (critical-path renderer vs. background thread), and measure `admit` time under `tier0-flags`.

**Stage 1 Exit Gate (decisive M4 A/B on top of `tier0-flags`):**
- Measure Firefox Speedometer (3 boots × 5 iters, `speedometer_ab.py` both intervals + iter 1), Chromium desktop (`desktop-kde-browser`), `zstd`, `sqlite`, and `boot-natemu` on M4 against `tier0-flags` (`promotion = "off"`) and `stock`, comparing `K=3` vs `K=4` (and `Warm`-only control) plus recording live lazy compile counts, turnover counts, and `resets.code`.
- Require: (a) **neutral-to-positive** web/desktop experience vs `tier0-flags` (boot and cold iter 1 within noise or better), and (b) preserved or improved compute wins (`zstd`, `sqlite`). Coverage is recorded as a diagnostic metric, not a pass/fail threshold.

---

### 2.3 Stage 2 — Lean Multiblock Variant C + SSE/AVX for Compute & Hot CFGs

Build Stage 2 once Stage 1 establishes a neutral-to-positive web/desktop floor:

1. **Build Variant C first (defer D):**
   - Single-page CFG closure + selective canonical loop headers + natemu's existing precise fault sites.
   - Defer general fault-recovery / deoptimization maps (**D**): Phase 3 proved `D` added `0.0%` over `C` on `zstd`, while its `-8.9%..-10.5%` gain on `desktop`'s tight 13-insn loop warrants preserving the architectural option without funding general recovery maps upfront.
2. **Allow SSE/AVX FP/SIMD inside Variant C regions (and reconcile Stage 2 qualification):**
   - Lift the December 14 `fp_vector` cut rule for standard SSE/AVX ops (keeping x87/exotic forms cut if needed) so branchy FP/SIMD and mixed integer+SIMD compute loops (`zstd`, `c-ray`, `scimark`, codecs, software rasterizers) close into single contiguous L1i regions with cold stubs pushed out of line.
   - **Reconciliation with Stage 1 `TIER0`-only counting:** Stage 1's `TIER0`-only rule governs single-block Tier-0→`fexc` turnover only. Because pure-FP/SIMD pages (`c-ray`, `scimark`, software rasterizers) decline Tier-0 on first miss and accumulate zero `TIER0` samples — and post-turnover pages already run single-block `fexc` — Stage 2 will add a separate non-region `fexc` sample counter/state (distinct from Stage 1's `Promoted` single-block state, so it never re-triggers single-block turnover) to qualify persistently hot `fexc` pages for Variant C region compilation.
3. **Verification discipline:**
   - Keep full edge-fidelity (`iced-x86`) and `--code-shape` verification in debug builds and test suites (`tests/unit`, `tests/system`, `--gate`); retain mandatory loop-stop, control-flow, and recovery invariants in release (caching validated results where object identity permits).
4. **Defer until measured need:**
   - **Shared-memory async promotion ring** (E-core/background worker, installing completions **only** at the slow sampling point, never on `miss_fast`/`link_fast`): build only if live Stage 1/2 compile latency becomes a measured bottleneck on web.
   - **Cross-page call inlining (Variant E):** defer until Variant C lands and call-heavy workloads (`sqlite`, C++ helpers) justify multi-page dependency and invalidation complexity.

---

### 2.4 Execution Sequence (Step 0 → Step 4)

| Step | Scope | Primary Question / Gate |
|---|---|---|
| **Step 0** | Diagnostics on `tier0-flags` | Measure `admit` under `tier0-flags`; identify `0x7f695e014000`'s instructions, compiler, process, and thread. |
| **Step 1** | Stage 1 prototype (`100 Hz`, `TIER0`-only, unslotted, `Warm K=2` + `Persistently Hot K=3/4`, deferred + bounded fallback, lifetime contract) | Unit/system correctness tests + independent code review. |
| **Step 2** | Stage 1 M4 A/B (`tier0-flags` vs `Warm`-only vs `K=3` vs `K=4` vs `stock`) | Do `fexc` savings on hot pages beat turnover/recompile/relink cost? Gate: neutral-to-positive web/desktop vs `tier0-flags`, strong `zstd`/`sqlite`. |
| **Step 3** | Stage 2 lean Variant C (+ SSE/AVX) on persistently hot pages | Strong compute/hot-CFG wins (`zstd`, `sqlite`, `c-ray`/`scimark`) while keeping web/desktop neutral-to-positive vs `tier0-flags`. |
| **Step 4** | Conditional async ring / Variant E + hardening | Add async/E only if live profiles show compile or call bottlenecks; independent review + `--gate`. |

---

### 2.5 What We Can Size Today vs. What Needs Live Measurement

| Item | Status | Current evidence / unknown |
|---|---|---|
| Drop 500 Hz bells → `100 Hz` + deferred servicing | **Plausible, pending live M4** | Rented M4 waterfall showed `-1.2%` for 500 Hz bells; 4,000 Hz trace retained `97.8%` at 100 ms delay; live M4 A/B needed to confirm recovery. |
| Remove per-block `NOP` slot + detached placement | **Sized (gross)** | Rented M4 waterfall (`9440de1f`): `-0.9%` slot, `-0.6%` detached (`~1.6 s` boot) before subtracting hot-page compile & turnover costs. |
| Variant C on integer compute (`zstd`, `sqlite`) | **Sized (projected)** | **`+14.6%`** warm on `zstd`, **`+3.6%`** warm on `sqlite` (`1c24ca0c` two-M4 replays, `extra_seconds = 0`). |
| Live lazy compile volume, R4 turnover cost & `fexc` gain over `tier0-flags` | **Needs live M4 run** | 4,000 Hz replay showed `3.24×` more entries than 500 Hz (and actual demand also depends on reuse/invalidation); this is Stage 1's decisive unknown. |
| Host admission cost under `tier0-flags` | **Needs live profile** | Previous `3.1–6.6 s` figures were pre-Tier-0 4-vCPU sums. |
| Chromium `0x7f695e014000` & FP/SIMD compute benchmarks | **Needs diagnostic** | Must verify instructions/process/thread of `0x7f695e014000` and profile `c-ray`/`scimark`/`7zip`. |

---

### 2.6 Summary of Changes vs. December 14 Design

| Dimension | Original Design (Dec 14) | Amended Design (Dec 16, on `tier0-flags`) | Why |
|---|---|---|---|
| **Success target** | `~2%` net warm speedup on web/desktop | **Neutral-to-positive web/desktop** (vs `tier0-flags`) + **strong compute/hot-CFG gains** | `tier0-flags` already moved browsers `+2.9%..+3.7%` (owner-reported); multiblock shines on hot CFGs (`15–31%`) |
| **Tier-0 codegen & handoff** | Not separated | **Owned by `tier0-flags` (`fad22596`)**; `tier0-fp-handoff` (`c5030dd9`) held constant separately | Isolates promotion cleanly on top of `tier0-flags` |
| **Sampling trigger** | 500 Hz GIC bells, `K=8`, immediate `Ring::Promote` stop | **`100 Hz` (`TIER0`-only)**, **deferred servicing** + bounded fallback stop | 5× fewer bells, `97.8%` retained at 100 ms delay, prevents tight-loop starvation |
| **Nomination & handover** | Per-block `NOP` slot + `DETACHED` + local-exit `NOP` pad | **Unslotted two-level 4 KiB page (`Warm K=2` + `Persistently Hot K=3/4`)** + explicit `page_gen` lifetime | Eliminates `-0.9%` slot, `-1.1%` pad, `-0.6%` detached; captures `21.6%` at half the pages (`338` vs `679`) |
| **FP/SIMD in multiblock** | Excluded (`fp_vector` cut + `CLASS_SPLIT` untracked) | **Included (SSE/AVX)** in Stage 2 Variant C (after `0x7f695e014000` audit) | Unlocks compute/media/SIMD loops without breaking them at `fp_vector` cuts |
| **Target multiblock variant** | Open across B / C / D / E | **Variant C** (defer D, E & async ring) | `C` captures 23%–31.5% on M4; `D` added `0.0%` on `zstd`, `9–10.5%` on `desktop` |
| **Admission / region verifier** | Always on in release | **Retain mandatory runtime/recovery invariants**; heavy cross-checks (`iced-x86`, `--code-shape`) debug/test-only | Preserves loop-stop/recovery safety; cache validated objects if Tier-0 `admit` is material |
| **Coverage gate** | Implicitly sought high coverage | **Diagnostic only**; gate on M4 timings | Small high-value promotions can beat wider noisy ones |
