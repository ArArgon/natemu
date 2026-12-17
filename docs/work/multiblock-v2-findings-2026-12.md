# Multiblock v2 findings (December 2026): Stage 1 hot-page promotion and Stage 2 Variant C

Status: **experimental findings record** (December 15–17, 2026, branch `multiblock-opt-v2`, HEAD `8341dc6c`, FEX
`03299ee`). Default launch settings remain `debug.translation.tier0 = false`, `debug.translation.promotion = "off"`,
and `debug.translation.multiblock = "off"`; `docs/dev/benchmarks.md` is unchanged. All Stage 1, Stage 2, Track B1,
Track A, offline sweep, and Geekbench 7 numbers below are **observed experiments** (run through experimental `hp-*`
bench cases, offline ELF sweeps, or standalone reference experiments overriding `debug.translation.*`).
Every table and ratio compares runs on **one machine only** (Mac mini M4, Rented M4, and M2 Max are never mixed).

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

## 4. Track B1 coverage expansion (`a153db2d` / `3ccbb61c`, FEX `03299ee`, offline experiment)

Unlocking `>4` cold literal exits via `FexcSharedDispatchLabel`, plain non-`LOCK` memory RMWs, non-root `EVEX` cuts,
irreducible multi-entry loops via 3-color DFS, and mid-block `RegionStop` splitting (`a153db2d`, hardened in `3ccbb61c`,
zero ABI/runtime changes) expanded offline Variant C region admission across benchmark ELFs (observed **offline ELF
sweep experiment** on **M2 Max**, `26d1637d → a153db2d`, December 16, 2026; `shape = true` + `verify_region_iced`):

| Benchmark binary (offline ELF sweep, M2 Max) | `26d1637d` (FEX `6f5b5c2`) | `a153db2d` (FEX `03299ee`) | Delta |
| --- | ---: | ---: | ---: |
| `zstd` | `66.7%` | `80.0%` | `+13.3 pp` |
| `c-ray-mt-strict` | `43.5%` | `50.8%` | `+7.3 pp` |
| `scimark2` | `45.0%` | `52.2%` | `+7.2 pp` |
| `x264` | `51.8%` | `58.6%` | `+6.8 pp` |
| `7zz` | `41.5%` | `46.3%` | `+4.8 pp` |

- Across all 5 binaries, **`5,760 / 5,760`** discovered regions passed release admission + `--code-shape` + `iced-x86`
  cross-check (`0` refused).

## 5. Expanded M4 benchmarks (`3ccbb61c` and post-fix `e9dbbc8f`, FEX `03299ee`, experiments)

Configs compared in experimental `hp-*` / `hp4-*` bench cases:
- **`t0off`**: `tier0 = false`, `promotion = "off"`, `multiblock = "off"` (default launch settings).
- **`off`**: `tier0 = true`, `promotion = "off"`, `multiblock = "off"`.
- **`k20`** (Stage 1): `tier0 = true`, `promotion = "hot-page"`, `warm = 12`, `hot = 20`, `multiblock = "off"`.
- **`vc`** (Stage 2): `k20` + `multiblock = "variant-c"`, `promotion_region_threshold = 20`.

### 5.1 Rented M4 (strictly Rented M4, cool, `0` admission failures)

Observed on **Rented M4** (December 16, 2026; `3ccbb61c` and post-fix `e9dbbc8f`, FEX `03299ee`; cold / warm shown
as `iter 1 / iter 2` where applicable):

**1-vCPU compute (`3ccbb61c`, experimental 5-way `hp-*` cases):** `vc` beats `t0off` on **total VM wall time on 7/7**
workloads and on **warm time on 5/7**:

| Workload (experimental `hp-*` case, Rented M4) | vCPUs | `t0off` (`3ccbb61c`) | `vc` (`3ccbb61c`) | `vc` vs `t0off` |
| --- | ---: | ---: | ---: | --- |
| `zstd` cold / warm (s, lower better) | 1 | `2.481 / 2.307` (tot `6.84`) | `2.457 / 2.280` (tot `6.29`) | `-8.0%` tot / `-1.2%` warm (`-19.6%` warm vs `off`) |
| `7zip` cold / warm (s, lower better) | 1 | `3.354 / 3.212` (tot `9.01`) | `3.353 / 3.163` (tot `8.47`) | `-6.0%` tot / `-1.5%` warm (`-6.5%` warm vs `off`) |
| `cray` cold / warm (s, lower better) | 1 | `3.042 / 2.984` | `2.929 / 2.905` | `-3.7%` cold / `-2.6%` warm (`-7.9%` tot) |
| `cray-strict` cold / warm (s, lower better) | 1 | `3.230 / 3.216` | `3.130 / 3.123` | `-3.1%` cold / `-2.9%` warm (`-7.6%` tot) |
| `SciMark 2.0` Composite (Mflops, higher better) | 1 | `3,311 / 3,686` | `4,173 / 4,025` | `+26.0% / +9.2%` |
| `SciMark 2.0` Sparse (Mflops, higher better) | 1 | — | `4,743 / 4,740` | `+49.6% / +43.1%` (`2.08×` vs `off`) |
| `SciMark 2.0` LU (Mflops, higher better) | 1 | — | `8,749 / 8,737` | `+28.5% / +28.1%` (`+84.5%` vs `off`) |
| `avx` cold / warm (s, lower better) | 1 | tot `17.00` | `7.666 / 7.568` (tot `16.74`) | faster tot (`-1.5%`); warm `+1.5%` |
| `sqlite` cold / warm (s, lower better) | 1 | tot `9.16` | `3.870 / 3.745` (tot `9.03`) | faster tot (`-1.4%`) |

**4-vCPU graphics, guest compute, and web benchmarks on Rented M4 (`0` admission failures):**

- **`glmark2` (4 vCPU, 3 boots, `3ccbb61c`, experimental `hp4-glmark2-*`):** `vc` beats both `t0off` and `off`:
  AVX2 **`583`** vs `572` (`t0off`, `+1.9%`) and `579` (`off`); SSE4.1 **`916`** vs `912` (`t0off`, `+0.4%`) and
  `909` (`off`) (`conditionals` `+4.4% / +5.9%` vs `off`, `build` `+12.3%` vs `t0off`).
- **4-vCPU guest benchmarks (`3ccbb61c`, with `hp4-mem` re-verified at `e9dbbc8f`, experimental `hp4-*`):** after the
  `RFLAGS.RF` fix in `e9dbbc8f`, `vc` beats `t0off` total VM wall time on **8/8** benchmarks (`build` `-18.6%` tot /
  `-24.2%` cold, `luajit` `-17.5%` tot, `cray` `-15.2%` tot, `zstd` `-14.5%` tot [`-19.1% / -23.3%` vs `off`], `7zip`
  `-13.2%` tot, `hackbench` `-11.4%` tot, `hp4-mem` **`5.488 s` vs `6.163 s` `t0off` [`-10.9%`]** and `5.561 s` `off`,
  `avx` `-7.2%` tot).
- **`web-tooling` (4 vCPU, `3ccbb61c`, experimental `hp4-web-tooling-*`):** `vc` **`8.98 runs/s`** (wall `99.86 s`) vs
  `off` `9.04 runs/s` (wall `100.51 s`) and `t0off` `9.30 runs/s`.
- **Firefox Speedometer (4 vCPU, `3 boots × 5 iters`, post-fix `e9dbbc8f`, experimental `hp-speedometer-vc`, `0`
  thermal events):** median **`5.134`** (up from `5.076` at `3ccbb61c`), **`+1.17%`** paired geomean vs `off`
  (bootstrap CI **`-0.96..+3.34%`**, includes 0, within noise; cold iter 1 **`+0.30%`**), `k1.region_blocks` `2.15×`
  (`74 → 159` from Track B1), `link_none.source` **`187,831 → 1,330` (`-141×`)**, `host.step` `214.5k → 26.5k`
  (`-8.1×`), `busy_s` `104.74 → 102.58 s`.
- **1-vCPU triage (`3ccbb61c`, `{runtime_perf}`, Rented M4):** verified `sqlite32` (`5.131 s` vs `5.159 s` `t0off`,
  `region_compiles = 0`) and `luajit` (`2.83 / 2.77 s`, tot `7.16 s` vs `7.12 s` `off` / `7.46 s` `t0off`) had zero
  regression, while `locks` showed a small `+2.6%` vs `off` (`+6.6%` vs `k20`) `guest_s` delta across 19 atomic/mutex
  regions.

### 5.2 Mac mini M4 (strictly Mac mini M4, cool, `0` thermal events, `0` admission failures)

Observed on **Mac mini M4** (December 16, 2026; `3ccbb61c`, plus post-fix `mem` at `e9dbbc8f`, FEX `03299ee`; cool
chassis, `0` thermal events, `0` admission failures):

- **Dead-cold 4-vCPU KDE/Chromium desktop (`desktop-kde-browser`, experimental `hp-desktop-vc`, `3ccbb61c`):** score
  **`5.702`** (warm iterations 2–5 mean **`6.010`**, iterations 4–5 **`6.131 / 6.126`**), **`-5.86%` faster per
  suite** than `off` (`5.367`), **17/20 suites faster**, `idle_desktop_s = 12.09 s`, `0` admission refusals.
- **1-vCPU UEFI `fw-boot` (`3ccbb61c`, experimental `hp-fw-boot-*`):** `t0off` `18.69 / 18.72 s` → `off`
  `16.29 / 16.36 s` → **`vc` `16.36 / 16.34 s` (`-12.5% / -12.7%` vs `t0off`)**.
- **1-vCPU compute (`3ccbb61c` warm `run2` vs `dc5a5455`, plus `build` / `scimark32-sse2`):** `zstd` `2.410 s`
  (`-1.8%`, region declines `57% → 35%`), `cray` `2.975 s` (`-2.7%`), `cray-strict` `3.197 s` (`-2.2%`), `7zip`
  `3.432 s` (`-1.0%`), `avx` `7.809 s` (`-0.8%`), `sqlite` `3.830 s`, SciMark LU `8,657` / Sparse `4,696`, `build`
  `5.87 / 5.48 s` (cold `-6.2%` vs `t0off` `6.26 s`, warm `-0.3%` vs `off` `5.50 s`), `scimark32-sse2` `2480 / 2549`
  (vs `t0off` `2348 / 2534`). Earlier Mac mini M4 `3ccbb61c` `sqlite32`/`luajit`/`locks` spikes did not reproduce on
  the cool Rented M4 `{runtime_perf}` triage above.

## 6. `RFLAGS.RF` / `sti_shadow` fix (`31b68b91`, `e9dbbc8f`, experiments)

Profiling the `3ccbb61c` `hp-mem` / `hp4-mem` regression (`+41%..+53%` in `mmap`/`fork`) showed that Stage 1 `k20`
had `0%` regression, while Variant C forced `REQUEST_STEP` on every user-mode `IRETQ` return from `#PF` into a
`cache::REGION` block because x86 `#PF` delivery sets `RFLAGS.RF = 1` even with `DR7 == 0` (also firing ~`186.5k`
extra exits in Firefox). Gating `region_needs_step` on `mov_ss` or active debug state (`DR7_ENABLES` / `TF` / `debug`)
and handling entry-prologue shadows via `try_step_region_entry_shadow` (`31b68b91`, `e9dbbc8f`) eliminated the trap
storm on both M4 machines (strictly same-machine comparisons, cool, `0` admission failures):

- **Mac mini M4 (1-vCPU `hp-mem-vc`, `3ccbb61c → e9dbbc8f`):** `9.548 / 10.193 s → 6.960 / 6.906 s`
  (**`-27.1% / -32.2%`**, beating `off` `7.145 / 7.199 s` by `-2.6% / -4.1%` and `t0off` cold `7.060 s` by `-1.4%`);
  `host.step` **`2,137,660 → 1,961` (`-1,090×`)**, `fault_around.declined` **`2,136,127 → 434` (`-4,922×`)**, `host`
  bucket `4.882 s → 0.408 s` (`-12.0×`).
- **Rented M4 (4-vCPU `hp4-mem-vc`, `3ccbb61c → e9dbbc8f`):** `2.840 / 2.922 s → 2.129 / 1.990 s`
  (**`-25.0% / -31.9%`**, total VM wall **`5.488 s`** vs `off` `5.561 s` and `t0off` `6.163 s` [`-10.9%`]);
  `host.step` **`2.08M → 3,010` (`-692×`)**, `link_none.source` **`2.08M → 1,293` (`-1,608×`)**, `busy_s`
  `27.62 → 19.26 s` (beating `off` `19.51 s`).

## 7. Track A broad correctness sweep (M2 Max, `1/1/1 @ 1000 us` Variant C, experiments)

Observed on **M2 Max** under aggressive Stage 2 stress thresholds (`promotion_warm_threshold = 1`,
`promotion_hot_threshold = 1`, `promotion_region_threshold = 1`, `promotion_interval_us = 1000`, `multiblock =
"variant-c"`, December 16, 2026):

- **Batch 1 (`3ccbb61c` → fixed in `31b68b91` / `e9dbbc8f`):** ran **`413` natemu VM cases** (`93,818` passed, `0`
  guest crashes, `0` architectural register/memory/fault mismatches, `0` `bad_stop`/`unknown_abort`/`site_mismatch`
  halts).
  - Caught **3 real admission refusals** (`io/net-linux` `forward-n2`, `system/k2-cr2` `smp-None`, and
    `system/pcid-recycle*`), all from one root cause: multi-hop trivial `jmp`/`nop` chains before an external exit.
    Fixed by unified 16-step `walk_trivial_chain` (`31b68b91`, `e9dbbc8f`) and re-verified **57/57 PASS** (`0`
    admission refusals).
  - Catalogued **~46 remaining failing cases** as `fexc`-only test-expectation / injection artifacts (such as expecting
    ordinary host requests, `stops + merged == irqs`, `fexc`-only PIC/pool behavior, Tier-0 compact fill sizes, or
    `1/1/1` page-currency re-probes; all underlying guest assertions passed), tracked for Track C.
- **Batch 2 (`e9dbbc8f`, `--tier campaign tests/correctness`, 15 suites, `351` boots):** **`14,778` passed**, **`0`
  admission failures** across all 351 boots (`cpyb`, `cpyt`, `gstr`, `libm`, `litmus`, `ltp32`, `openssl`, `stress`,
  `torture`, `torture32`, `x86st` 100% clean; 1 known 24 MHz `CNTVCT_EL0` tick-resolution flake in
  `ltp/part-0::syscalls:prctl10`).
  - Caught **2 real pre-existing multi-vCPU bugs** (neither a Stage 1/2 regression), both fixed in `3eb483e1` +
    `8341dc6c` and stress-verified under `1/1/1 @ 1000 us` Variant C:
    1. **`public/part-31::qemu-cross-modifying-code`:** byte-by-byte unaligned prefix reads in host `copy_out` tore
       concurrent 4-byte-aligned `xchgl` / `SWPAL` stores. Fixed with aligned `AtomicU64`/`AtomicU32`/`AtomicU8` loads;
       re-verified **10/10 consecutive PASS**.
    2. **`libm32/part-0` (`fp = accurate`):** `cache::bind_slot` returned `0` (`DISPATCH_MISS`) once `slots_full != 0`
       instead of scanning `vm_slots()` read-only for already-slotted contexts (and retained post-`reset()` L1 tables),
       triggering `stop::REUSE_MISMATCH`. Fixed via `cache_s1::find_slot` + `cache_s1::bind_slot_in`; re-verified
       **945/945 PASS** (`483` expected-fail, `0` failed, `0` `REUSE_MISMATCH`).

## 8. Geekbench 7.1.2 reference experiment & hardware/AVX2 findings (Mac mini M4, experiment)

Observed in a standalone **reference experiment** running `geekbench_avx2` (Geekbench 7.1.2, 4 vCPUs, slirp NAT) on
**Mac mini M4** at commit `3ccbb61c` (FEX `03299ee`, December 16, 2026; note `vc` boot 1 ran before the `e9dbbc8f`
`RFLAGS.RF` fix):

- **RAM sizing (`t0off`, 4 GiB vs 8 GiB, Mac mini M4):** raising guest RAM from `4 GiB` to `8 GiB` lifted Single-Core
  `1119 → 1139` (`+1.8%`) and Multi-Core **`1432 → 1706` (`+19.1%`, MC/SC `1.28× → 1.50×`)** while cutting wall time
  `991 s → 810 s` (`-18.3%`; `Ray Tracer` `367 → 245.7 s`, `Clang` `152.5 → 119.4 s`, `Photo Library`
  `63.6 → 49.5 s`). `natemu` RSS peaked at **`6.07 GiB`** mid-MC (`0` host swap), proving 4 GiB starved Multi-Core.
  (Pre-`RF`-fix 4 GiB `vc` boot 1 scored `1071` SC / `799` MC, wall `1362 s`.) Future Geekbench 7 runs require
  `ram = "8192M"`.
- **Mac mini M4 silent thermal power-budget clamp (observed host hardware behavior, not a natemu SMP bug):** unified
  logs (`thermalmonitord` + `ApplePPMPolicyCPMS`) showed `mTPL` hitting `2` (Serious) and `3` (Critical) with the
  thermal power budget clamped from **`50,000 mW` down to `4,000 mW`** while `pmset -g therm` reported `0` warnings.
  Private lock-free per-vCPU `ENTER_COPY` time scaled from **`15.3 ns` (SC)** to `45.0–64.9 ns` (MC) and **`86.4 ns`**
  in `MC Ray Tracer` phase 2 (`5.65×`), with zero natemu SMP pathology (`resets.code = 0`, `shootdowns = 0.01 s`,
  `tlb = 0.07 s`). Independently reproduced natively with a 4-thread C loop on Mac mini M4 (`1.7–1.85×` slowdown within
  4 s, recovering after a 5 s pause). Future Geekbench 7 reference experiments should run on M2 Max to avoid Mac mini
  M4's 4 W sustained clamp.
- **AVX2 `system::MASKMOV` bottleneck (`t0off` 8 GiB, `{runtime_perf}`, Mac mini M4):** observed **`252.8M` unlinked
  `system::MASKMOV` (`VMASKMOVPS/PD`, `VPMASKMOVD/Q`) resident traps** (**`97%` of all system exits**), accounting for
  **`33.5%` of SC Ray Tracer**, **`38.8%` of MC Ray Tracer**, **`19–22%` of Asset Compression**, **`21%` of Photo
  Editor**, and **`24%` of Video Player** — motivating inline ARM64 `VMASKMOV*` lowering as the next clean AVX2 slice.

## 9. Track C `tier0-fp-handoff`, M2 Max Geekbench 7.1.2 verification, and wrap-up

- **Track C `tier0-fp-handoff` (`48ce0d45` + `316c2e48`, cherry-picked onto `multiblock-opt-v2` as `bc088d6b` + `0da6a0f6`) on Rented M4 (experiment):**
  handing straight-line blocks that Tier-0 cannot finish (FP/SIMD, `DIV`, `SHLD`, `PUSHF`, …) to `fexc` whole moved:
  - **SciMark 2:** `4,130 -> 4,375 Mflops` (`+6.0%`; FFT `3,213 / 3,216`, LU `8,819`, Sparse `4,766`)
  - **`guest-zstd`:** `2.415 / 2.255 s` (`-2.9% / -2.1%`)
  - **`guest-luajit`:** `2.751 s` (`-1.8%` warm)
  - **`guest-cray`:** `2.907 s`
  - **Firefox Speedometer:** `5.157` (`+0.97%` paired vs `off`; both t-CI `-0.43..+2.40%` and bootstrap `-1.49..+3.43%` include `0`, with `guest_s = 63.35 s < off 63.60 s`).
- **M2 Max Geekbench 7.1.2 reference experiment (`65e0e3c6`, 4 vCPUs, 8 GiB RAM, AC Power):**
  - Pure `fexc` (`tier0 = false`): **`867 SC / 2411 MC`** (`2.78×` scaling, peak RSS `7,566 MiB`, clean).
  - Multiblock (`tier0 = true`, `promotion = "hot-page"`, `multiblock = true`): **`817 SC / 2345 MC`** (`2.87×` scaling, peak RSS `6,501 MiB`, **`-1.04 GiB`** RSS; ran back-to-back with laptop power clamp `+150 s` in) — confirms healthy Multi-Core scaling and full resolution of the earlier MC collapse.
- **Config wrap-up (owner ruling, December 17, 2026):** `debug.translation.multiblock` is simplified from `"off" | "variant-c"` to a plain boolean (`false` / `true`, default `false`; ABI wire constant `MULTIBLOCK_ON = 1`, `MODE = 68` unchanged) while keeping `tier0`, `promotion`, and `multiblock` opt-in for merge.

## 10. Deferred and open items

- **Inline `VMASKMOV*` lowering (deferred to a follow-up slice):** lower `VMASKMOVPS/PD` and `VPMASKMOVD/Q` inline in `fexc`
  instead of trapping through `system::MASKMOV` (`252.8M` traps in the Geekbench 7 experiment; no AVX2→SSE downgrade
  tricks).
- **Default-flip & `fexc`-only test expectation updates (deferred):** keep `tier0`, `hot-page`, and `multiblock` opt-in
  under `debug.translation.*` pending owner decision and reconciling the ~46 `fexc`-only test expectations catalogued in
  Track A Batch 1.
- **Async compilation ring (deferred):** live `host.translate` is only `986.6 ms` across 4 vCPUs on Firefox
  Speedometer and `< 48 ms` on 1-vCPU compute workloads; compile latency is not currently a bottleneck worth ring
  complexity.
- **Variant E cross-page call inlining (deferred):** not justified by current live profiles.
- **Variant D general fault-recovery / deoptimization maps (deferred):** `0.0%` gain over Variant C on `zstd` in
  earlier evaluation.
