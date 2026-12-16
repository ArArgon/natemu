# Multiblock v2 findings (December 2026): Stage 1 hot-page promotion and Stage 2 Variant C

Status: **experimental findings record** (December 15–16, 2026, branch `multiblock-opt-v2`, HEAD `dc5a5455`, FEX
`6f5b5c2`). Default launch settings remain `debug.translation.tier0 = false`, `debug.translation.promotion = "off"`,
and `debug.translation.multiblock = "off"`; `docs/dev/benchmarks.md` is unchanged. All Stage 1 and Stage 2 numbers
below are **observed experiments** run through experimental `hp-*` bench cases overriding `debug.translation.*`.
Every table and ratio compares runs on **one machine only** (Mac mini M4 and Rented M4 are never mixed).

Design and invariants live in [docs/design/translation.md](../design/translation.md); debug keys live in
[docs/guide/configuration.md](../guide/configuration.md#debug-tier-0-promotion-profiling-and-counters).

## 1. Step 0 diagnostics (Mac mini M4, experiment)

Observed on **Mac mini M4** at commit `fad22596` (`tier0-flags` baseline with `debug.translation.tier0 = true`,
December 15, 2026):

- **Admission cost:** total host `admit` time on browser/desktop workloads was `144–312 ms` (`0.14%–0.26%` of busy
  vCPU time), `23×` lower than with `tier0 = false`. Decision: keep mandatory release admission on every compiled
  object (including Stage 2 regions) and add no validation cache.
- **`CLASS_SPLIT` attribution on Chromium desktop:** the hot `0x7f8bc8287000` `CLASS_SPLIT` region was identified as
  `kwin_wayland` `llvmpipe` AVX2 shaders (`98.7%` genuine `fexc`, not Tier-0 misses). This motivated admitting
  standard SSE/AVX ops and counting pure-`fexc` / mixed pages in Stage 2 qualification (`K_region = 20`).

## 2. Stage 1 exit gate & selectivity sweep (experiments)

Observed on **Rented M4** and **Mac mini M4** at commit `4252aa53` (Stage 1 `debug.translation.promotion = "hot-page"`,
`100 Hz` unslotted `TIER0`-only sampling; defaults tuned in `01cdf4f8`, December 15, 2026):

- **Dead-PIC guard-stub trap storm fix (`93a847e6`, `4252aa53`):** retiring a shared `PIC | TIER0` block and
  replacing it with a non-`PIC` `fexc` block previously left dead `PIC` guard stubs trapping via `b GUARD_MISS`
  (`192.2M` `guard_miss_dead` traps on multi-process browsers). Universal `check_stub` fallback plus slow-path
  `maybe_promote_placed_to_pic` cut `guard_miss_dead` by **`8,021×`** (`192.2M → 24.0k`).
- **Bell overhead (`bells0` check, `4252aa53`):** `100 Hz` bells alone measured `+0.98%` (within noise).
- **Selectivity sweep (`k20` winner, Rented M4 @ `4252aa53`, `warm = 12, hot = 20` at `100 Hz`):** `k20` won the
  Pareto frontier across 1-vCPU compute and 4-vCPU browser runs (`zstd` `-16.0%` warm / `-11.1%` cold, `sqlite`
  `-1.5%` warm, 4-vCPU Firefox Speedometer `+1.47%` with bootstrap CI `-0.39..+3.43%`, within noise, and `24` page
  turnovers) and became the `hot-page` default in `01cdf4f8`.

## 3. Stage 2 Round 1 → Round 2 M4 experiments (`904d2442` → `dc5a5455`, FEX `6f5b5c2`)

Configs compared in experimental `hp-*` bench cases (all with `debug.translation.tier0 = true`):
- **`off`**: `promotion = "off"`, `multiblock = "off"` (Tier-0 + `fexc` fallback baseline).
- **`k20`** (Stage 1): `promotion = "hot-page"`, `promotion_warm_threshold = 12`, `promotion_hot_threshold = 20`,
  `multiblock = "off"`.
- **`vc`** (Stage 2): `k20` + `multiblock = "variant-c"`, `promotion_region_threshold = 20`.

### 3.1 Rented M4 (strictly Rented M4, cool, `0` admission failures)

Observed on **Rented M4** (December 16, 2026; commits `904d2442` → `dc5a5455`, FEX `6f5b5c2`; experimental `hp-*`
cases; cold/warm shown as `iter 1 / iter 2` where two numbers are given):

| Workload (experimental `hp-*` case) | vCPUs | `off` | Stage 1 `k20` | Stage 2 `vc` (`dc5a5455`) | `vc` vs `off` | `vc` vs `k20` |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `SciMark 2.0` Composite (Mflops, higher better) | 1 | `2686` | `3436` | `4340` | `+61.5%` (iter 2 `+55.1%`) | `+26.3%` (iter 2 `+20.3%`) |
| `SciMark 2.0` Sparse (Mflops, higher better) | 1 | `2303` | `3174` | `4743` | `+106.0%` | `+49.5%` |
| `SciMark 2.0` LU (Mflops, higher better) | 1 | `4754` | `6785` | `8698` | `+83.7%` | `+27.9%` |
| `SciMark 2.0` FFT (Mflops, higher better) | 1 | `1613` | `2337` | `3270` | `+102.8%` | `+39.9%` |
| `zstd` cold / warm (s, lower better) | 1 | `2.918 / 2.836` | `2.530 / 2.405` | `2.489 / 2.290` | `-14.7% / -19.3%` | `-1.6% / -4.8%` |
| `7zip` warm (lower better) | 1 | baseline | — | — | `-3.6%` | — |
| `sqlite` warm (lower better) | 1 | baseline | — | — | `-1.5%` (R1 `-3.7%`) | — |
| `cray` warm (s, lower better) | 1 | — | — | `2.946` | fastest of the three | — |
| `cray-strict` warm (s, lower better) | 1 | — | — | `3.251` | neutral | — |
| `avx` warm (s, lower better) | 1 | — | — | `7.592` | `-0.6%` | — |

**4-vCPU Firefox Speedometer on Rented M4** (experimental `hp-speedometer-vc`, `3 boots × 5 iters`, `dc5a5455`,
FEX `6f5b5c2`, cool):
- Paired per-suite geomean: **`+1.65%`**, bootstrap CI **`-0.56..+3.99%`** (includes 0, within noise).
- `guest_s = 63.463 s` (below `off` `63.595 s`).
- `74` admitted Variant C regions, **`0` admission failures**, **`0` `resets.code`**, total `host.translate = 986.6 ms`
  (4-vCPU sum).

### 3.2 Mac mini M4 (strictly Mac mini M4, cool, `0` thermal events, `0` admission failures)

**Dead-cold 4-vCPU KDE/Chromium desktop (`desktop-kde-browser`, experimental `hp-desktop-vc`):**
Observed on **Mac mini M4** (`off` at `904d2442` vs `vc` at `dc5a5455`, FEX `6f5b5c2`, December 16, 2026; cool chassis,
`0` thermal events):

- Admission refusals: **`0`** (down from `4` before the Round 2 two-hop elided-`jmp` exit fix in `9d3d83ce`/`dc5a5455`).
- Speedometer score: **`5.367` (`off`) → `5.617` (`vc`)**; warm iterations 2–5 `5.878`, iteration 5 `6.127`.
- Per-suite time: **`-4.60%` faster** across all suites (`16/20` suites faster; iter 1 `-1.41%`), paired t-CI
  **`-6.86..-2.28%`**, bootstrap CI **`-11.43..+2.64%`**.
- **Thermal-clamping finding (Mac mini M4):** back-to-back 4-vCPU desktop runs immediately following heavy compute
  runs silently clamp clocks on Mac mini M4; decisive 4-vCPU runs there require a full chassis cooldown beforehand.

**1-vCPU compute & boot on Mac mini M4 (`dc5a5455`, FEX `6f5b5c2`, cool, December 16, 2026):**

| Workload (experimental `hp-*` case) | vCPUs | `vc` (`dc5a5455`, cold / warm) | Same-machine cool comparison notes |
| --- | ---: | ---: | --- |
| `zstd` (s, lower better) | 1 | `2.590 / 2.455` | `-16.8%` vs cool `off`, `-2.8%` vs cool `k20` |
| `sqlite` (s, lower better) | 1 | `3.927 / 3.803` | `-1.6%` vs cool `off` (`3.864 s` warm), `-2.0%` vs cool `k20` |
| `cray` (s, lower better) | 1 | `3.064 / 3.057` | — |
| `cray-strict` (s, lower better) | 1 | `3.270 / 3.270` | — |
| `7zip` (s, lower better) | 1 | `3.576 / 3.466` | *see caveat below* |
| `avx` (s, lower better) | 1 | `7.935 / 7.875` | *see caveat below* |
| `luajit` (s, lower better) | 1 | `2.940 / 2.901` | *see caveat below* |
| `luajit-interp` (s, lower better) | 1 | `3.547 / 3.511` | — |
| `boot-natemu` (s, lower better) | 1 | `1.169` | — |
| `SciMark 2.0` Composite (Mflops) | 1 | `4081 / 3920` | *see caveat below* |
| `SciMark 2.0` Sparse (Mflops) | 1 | `4702 / 4711` | *see caveat below* |
| `SciMark 2.0` LU (Mflops) | 1 | `8636 / 8611` | *see caveat below* |
| `SciMark 2.0` FFT (Mflops) | 1 | `2304` | *see caveat below* |

*Caveat (observed, Mac mini M4):* the earlier `904d2442` Mac mini M4 `off` baseline numbers for `avx`, `luajit`, `7zip`,
and `SciMark 2.0` were mildly warmed from 28 consecutive runs, so cross-config ratios for those workloads rely on the
cool Rented M4 A/B in §3.1 rather than the warmed Mac mini `off` run.

## 4. Deferred and open items

- **Async compilation ring (deferred):** live `host.translate` is only `986.6 ms` across 4 vCPUs on Firefox
  Speedometer and `< 48 ms` on 1-vCPU compute workloads; compile latency is not currently a bottleneck worth ring
  complexity.
- **Variant E cross-page call inlining (deferred):** not justified by current live profiles.
- **Variant D general fault-recovery / deoptimization maps (deferred):** `0.0%` gain over Variant C on `zstd` in
  earlier evaluation.
- **Enabling `tier0` + `hot-page` + `variant-c` by default (open):** stays opt-in under `debug.translation.*` pending
  an owner decision and evaluation of `tier0-fp-handoff`.
