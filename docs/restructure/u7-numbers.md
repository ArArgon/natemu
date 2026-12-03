# U7 numbers: the unified store against `main` (draft)

Part of [kde-desktop-plan.md](kde-desktop-plan.md) U7: the standing set in full (spec 3.2) and the scorecard (spec 3.1),
prototype against `main`, for `docs/dev/benchmarks.md` and the landing PR. A draft: `docs/dev/benchmarks.md` is not edited here.

- **Machine:** the Mac mini M4 (machine id `432FA525-…`), alone; load below 2.5 before each case. Every number is from a
  `tools/natemu-test` case on that machine; nothing here mixes machines.
- **Prototype:** `b0be4cc2` (`u7-cand`: `unified-store` `60053f93` with the system-decode cache fix `acca6257` and docs;
  code identical to `acca6257`), checkout `~/natemu-u7`, November 30, 2026.
- **`main`:** `29426291` (code identical to `e5b3cf39`). Stored M4 runs at `e5b3cf39` or `29426291` with the same case and
  options were reused; `main` was run once in `~/natemu-ubase` for every case without one (November 30).
- **Selections:** the bench tier's node ids (`tests/bench/family.toml::<suite>/<case>`), 4 vCPUs through
  `TESTKIT_BENCH_VCPUS=4`; the desktop cases by node id. Metrics as `docs/dev/benchmarks.md` uses them: a guest benchmark's
  first run in the boot, SciMark's Mflops, glmark2's and Speedometer's median of their boots, Paper's median of 3 boots.
- **Noise** (the column): the spread (largest minus smallest) of repeated runs of one build on this M4, reused from
  stored runs. For the guest benchmarks it is the three boots of `c0cadd54` (runs `20261125-203014-0575`,
  `-203913-dce6`, `-204804-7ce8` at 1 vCPU, `-205656-b78b`, `-205843-0406`, `-210031-5be0` at 4, `~/basecap-ab`), or,
  marked (r), the spread of the two `main` runs where a row was run twice on each side (then each side's value is the
  mean of its two runs); (s) marks the spread of the samples inside the `main` run (`compat-tls-natemu`'s three samples,
  `mixed-far-natemu`'s three pairs). Other sources are named under each table. A row is **better** or **worse** when the
  difference is beyond twice the noise, **level** otherwise.
- **Repeats:** one run a case and side, except a second, interleaved run of each side for the rows whose first
  difference was close to twice the noise (`guest-7zip`, `guest-mem`, `guest-locks`, `guest-scimark32-sse2` at 1 vCPU;
  `guest-7zip`, `guest-cray-strict`, `guest-sqlite` at 4), and a same-day `main` run of `speedometer-natemu-warm`.
- **Every run passed** (verified output, exit 0, no problems); all runs listed here are marked `keep`.

## Runs

Tables quote a run by its last four characters.

| run id | checkout (M4) | commit | what |
|---|---|---|---|
| `20261130-092259-d66d` | `~/natemu-u7` | prototype | 1-vCPU guest set, `compat-tls-natemu`, `mixed-far-natemu`, `display-fill` |
| `20261130-094141-5f8d` | `~/natemu-u7` | prototype | 4-vCPU guest set (without `hackbench`, `locks`) |
| `20261130-094309-17b5` | `~/natemu-u7` | prototype | `io5-solo32`, `guest-paper`, `glmark2-natemu`, `glmark2-natemu-sse41` |
| `20261130-101019-856d` | `~/natemu-u7` | prototype | `speedometer-natemu`, `speedometer-natemu-warm` |
| `20261130-103652-f3fd` | `~/natemu-u7` | prototype | the six desktop cases |
| `20261130-110413-4b4c` | `~/natemu-u7` | prototype | repeat: 1 vCPU `7zip`, `mem`, `locks`, `scimark32-sse2` |
| `20261130-110633-ad17` | `~/natemu-u7` | prototype | repeat: 4 vCPUs `7zip`, `cray-strict`, `sqlite` |
| `20261130-093238-4385` | `~/natemu-ubase` | `29426291` | 1-vCPU guest cases with no stored `main` run, `compat-tls`, `mixed-far`, `display-fill` |
| `20261130-094035-e638` | `~/natemu-ubase` | `29426291` | 4-vCPU guest cases with no stored `main` run |
| `20261130-102147-0e92` | `~/natemu-ubase` | `29426291` | `desktop-kde-profile`, `desktop-kde-profile-warm`, `desktop-kde-browser-profile-warm` |
| `20261130-110223-108c` | `~/natemu-ubase` | `29426291` | repeat: 1 vCPU `7zip`, `mem`, `locks`, `scimark32-sse2` |
| `20261130-110603-5778` | `~/natemu-ubase` | `29426291` | repeat: 4 vCPUs `7zip`, `cray-strict`, `sqlite` |
| `20261130-110704-2b11` | `~/natemu-ubase` | `29426291` | `speedometer-natemu-warm` (same day) |
| `20261127-153100-7c60` | `~/natemu-m1-low-cr3` | `e5b3cf39` | stored: 1 vCPU `build`, `locks`, `luajit-interp`, `sqlite`, `sqlite32`, `startup32` |
| `20261127-152634-3439` | `~/natemu-m1-low-cr3` | `e5b3cf39` | stored: 4 vCPUs `build`, `sqlite` |
| `20261127-153451-98fc` | `~/natemu-m1-low-cr3` | `e5b3cf39` | stored: `io5-solo32`, `guest-paper`, `glmark2-natemu`, `-sse41` |
| `20261127-155550-6ef8` | `~/natemu-m1-low-cr3` | `e5b3cf39` | stored: `speedometer-natemu-warm` (noise only) |
| `20261127-161014-32b3` | `~/natemu-m1-low-cr3` | `e5b3cf39` | stored: `desktop-kde` |
| `20261127-161310-dcc3` | `~/natemu-m1-low-cr3` | `e5b3cf39` | stored: `desktop-kde-browser` |
| `20261130-035146-91bc`, `-070253-a81a` | `~/natemu-ubase` | `29426291` | stored: `desktop-kde-browser` |
| `20261130-014520-72d5` | `~/natemu-ubase` | `29426291` | stored: `desktop-kde-browser-profile` (U5's baseline) |
| `20261130-043304-f6a1`, `-070734-061c` | `~/natemu-ubase` | `29426291` | stored: `speedometer-natemu` (same day) |
| `20261130-085501-bfe6` … `-090027-23d5` | `~/natemu-ubase`, `~/natemu-u6s` | `29426291`, `acca6257` | stored: plan A/B 7, 4 vCPUs `hackbench`, `locks` |

## Summary

Standing set: **73 rows: 9 better, 56 level, 8 worse.** Scorecard: **44 rows: 30 better, 14 level, none worse.**

Worse rows: `mixed-far-natemu` (+37%), `io5-solo32` 64-bit configure (3.0×) and make (+44%), `guest-hackbench32-int80`
(+10.6%), `guest-mem` at 1 vCPU (+8.2%), `guest-cray-strict` at 4 vCPUs (+5.6%), `guest-7zip` at 1 vCPU (+2.6%),
`guest-scimark32-sse2` sparse (-3.5% Mflops). The section [Worse rows](#worse-rows) gives each one's likely cause.

The scorecard's bottom line (spec 3.1, "clearly better"): every Chromium and Firefox start and `session:idle-ready`
is better beyond twice its noise in every case that has them, Speedometer in Chromium is +43 to +45%, and no row is
worse. Konsole's first start (-28 to -35% in the three KDE cases) and Dolphin's first start in the plain `desktop-kde`
(-38%) and the warm case (-41%) are inside twice their noise (±0.30 and ±0.34 s from three runs), so those cold rows do
not decide "clearly better" on their own; one more run of each side of `desktop-kde` would.

## 1. Process- and switch-heavy, compute and 32-bit programs, 1 vCPU

Seconds, lower is better; SciMark in Mflops, higher is better.

| case | metric | `main` (run) | prototype (run) | difference | noise | verdict |
|---|---|---:|---:|---:|---:|---|
| `guest-build` | first run, s | 7.075 (`7c60`) | 6.843 (`d66d`) | -0.232 (-3.3%) | ±0.102 | **better** |
| `guest-zstd` | first run, s | 2.659 (`4385`) | 2.607 (`d66d`) | -0.052 (-2.0%) | ±0.025 | **better** |
| `guest-hackbench` | first run, s | 11.186 (`4385`) | 11.326 (`d66d`) | +0.140 (+1.3%) | ±0.305 | level |
| `guest-locks` | first run, s | 3.465 (`7c60`, `108c`) | 3.605 (`d66d`, `4b4c`) | +0.140 (+4.0%) | ±0.121 (r) | level |
| `guest-luajit` | first run, s | 2.939 (`4385`) | 2.942 (`d66d`) | +0.003 (+0.1%) | ±0.027 | level |
| `guest-luajit-interp` | first run, s | 3.621 (`7c60`) | 3.581 (`d66d`) | -0.040 (-1.1%) | ±0.043 | level |
| `guest-mem` | first run, s | 6.200 (`4385`, `108c`) | 6.709 (`d66d`, `4b4c`) | +0.509 (+8.2%) | ±0.112 (r) | **worse** |
| `guest-cray` | first run, s | 3.068 (`4385`) | 3.039 (`d66d`) | -0.029 (-0.9%) | ±0.074 | level |
| `guest-cray-strict` | first run, s | 3.306 (`4385`) | 3.293 (`d66d`) | -0.013 (-0.4%) | ±0.025 | level |
| `guest-7zip` | first run, s | 3.580 (`4385`, `108c`) | 3.672 (`d66d`, `4b4c`) | +0.091 (+2.6%) | ±0.043 (r) | **worse** |
| `guest-sqlite` | first run, s | 5.673 (`7c60`) | 5.688 (`d66d`) | +0.015 (+0.3%) | ±0.024 | level |
| `guest-avx` | first run, s | 7.749 (`4385`) | 7.689 (`d66d`) | -0.060 (-0.8%) | ±0.077 | level |
| `guest-hackbench32` | first run, s | 11.014 (`4385`) | 11.295 (`d66d`) | +0.281 (+2.6%) | ±0.325 | level |
| `guest-hackbench32-int80` | first run, s | 25.372 (`4385`) | 28.060 (`d66d`) | +2.688 (+10.6%) | ±0.222 | **worse** |
| `guest-sqlite32` | first run, s | 7.488 (`7c60`) | 7.419 (`d66d`) | -0.069 (-0.9%) | ±0.043 | level |
| `guest-startup32` | first run, s | 7.080 (`7c60`) | 6.916 (`d66d`) | -0.164 (-2.3%) | ±0.007 | **better** |
| `guest-cray32` | first run, s | 9.157 (`4385`) | 9.106 (`d66d`) | -0.051 (-0.6%) | ±0.043 | level |
| `guest-cray32-small` | first run, s | 0.648 (`4385`) | 0.601 (`d66d`) | -0.047 (-7.3%) | ±0.092 | level |
| `guest-cray32-strict` | first run, s | 8.812 (`4385`) | 8.738 (`d66d`) | -0.074 (-0.8%) | ±0.039 | level |
| `guest-cray32-strict-small` | first run, s | 0.630 (`4385`) | 0.652 (`d66d`) | +0.022 (+3.5%) | ±0.069 | level |
| `guest-cray32-sse2` | first run, s | 3.893 (`4385`) | 3.918 (`d66d`) | +0.025 (+0.6%) | ±0.026 | level |
| `guest-cray32-sse2-small` | first run, s | 0.298 (`4385`) | 0.326 (`d66d`) | +0.028 (+9.4%) | ±0.014 | level |
| `guest-scimark` | composite, Mflops | 3,552 (`4385`) | 3,533 (`d66d`) | -19 (-0.5%) | ±144 | level |
| `guest-scimark` | fft, Mflops | 2,013 (`4385`) | 2,290 (`d66d`) | +277 (+13.8%) | ±373 | level |
| `guest-scimark` | sor, Mflops | 4,251 (`4385`) | 4,259 (`d66d`) | +8 (+0.2%) | ±168 | level |
| `guest-scimark` | montecarlo, Mflops | 944 (`4385`) | 869 (`d66d`) | -75 (-7.9%) | ±100 | level |
| `guest-scimark` | sparse, Mflops | 3,779 (`4385`) | 3,371 (`d66d`) | -408 (-10.8%) | ±239 | level |
| `guest-scimark` | lu, Mflops | 6,772 (`4385`) | 6,875 (`d66d`) | +103 (+1.5%) | ±124 | level |
| `guest-scimark32` | composite, Mflops | 1,246 (`4385`) | 1,282 (`d66d`) | +36 (+2.9%) | ±54 | level |
| `guest-scimark32` | fft, Mflops | 1,107 (`4385`) | 1,270 (`d66d`) | +163 (+14.7%) | ±264 | level |
| `guest-scimark32` | sor, Mflops | 1,698 (`4385`) | 1,716 (`d66d`) | +17 (+1.0%) | ±25 | level |
| `guest-scimark32` | montecarlo, Mflops | 293 (`4385`) | 293 (`d66d`) | +0 (+0.1%) | ±1 | level |
| `guest-scimark32` | sparse, Mflops | 1,191 (`4385`) | 1,192 (`d66d`) | +1 (+0.1%) | ±14 | level |
| `guest-scimark32` | lu, Mflops | 1,940 (`4385`) | 1,938 (`d66d`) | -2 (-0.1%) | ±17 | level |
| `guest-scimark32-sse2` | composite, Mflops | 3,347 (`4385`, `108c`) | 3,330 (`d66d`, `4b4c`) | -17 (-0.5%) | ±108 (r) | level |
| `guest-scimark32-sse2` | fft, Mflops | 2,688 (`4385`, `108c`) | 2,683 (`d66d`, `4b4c`) | -5 (-0.2%) | ±677 (r) | level |
| `guest-scimark32-sse2` | sor, Mflops | 4,070 (`4385`, `108c`) | 4,090 (`d66d`, `4b4c`) | +20 (+0.5%) | ±136 (r) | level |
| `guest-scimark32-sse2` | montecarlo, Mflops | 256 (`4385`, `108c`) | 259 (`d66d`, `4b4c`) | +3 (+1.3%) | ±1 (r) | **better** |
| `guest-scimark32-sse2` | sparse, Mflops | 3,025 (`4385`, `108c`) | 2,918 (`d66d`, `4b4c`) | -107 (-3.5%) | ±25 (r) | **worse** |
| `guest-scimark32-sse2` | lu, Mflops | 6,695 (`4385`, `108c`) | 6,701 (`d66d`, `4b4c`) | +6 (+0.1%) | ±68 (r) | level |

## 2. The same at 4 vCPUs

| case | metric | `main` (run) | prototype (run) | difference | noise | verdict |
|---|---|---:|---:|---:|---:|---|
| `guest-build` | first run, s | 3.501 (`3439`) | 3.152 (`5f8d`) | -0.349 (-10.0%) | ±0.076 | **better** |
| `guest-zstd` | first run, s | 1.252 (`e638`) | 1.259 (`5f8d`) | +0.007 (+0.6%) | ±0.058 | level |
| `guest-luajit` | first run, s | 1.027 (`e638`) | 1.068 (`5f8d`) | +0.041 (+4.0%) | ±0.067 | level |
| `guest-luajit-interp` | first run, s | 1.036 (`e638`) | 0.960 (`5f8d`) | -0.076 (-7.3%) | ±0.047 | level |
| `guest-mem` | first run, s | 2.201 (`e638`) | 2.173 (`5f8d`) | -0.028 (-1.3%) | ±0.036 | level |
| `guest-cray` | first run, s | 1.025 (`e638`) | 1.036 (`5f8d`) | +0.011 (+1.1%) | ±0.053 | level |
| `guest-cray-strict` | first run, s | 1.026 (`e638`, `5778`) | 1.083 (`5f8d`, `ad17`) | +0.057 (+5.6%) | ±0.020 (r) | **worse** |
| `guest-7zip` | first run, s | 1.551 (`e638`, `5778`) | 1.569 (`5f8d`, `ad17`) | +0.017 (+1.1%) | ±0.035 (r) | level |
| `guest-sqlite` | first run, s | 5.631 (`3439`, `5778`) | 5.770 (`5f8d`, `ad17`) | +0.139 (+2.5%) | ±0.128 (r) | level |
| `guest-avx` | first run, s | 3.041 (`e638`) | 2.975 (`5f8d`) | -0.066 (-2.2%) | ±0.012 | **better** |
| `guest-hackbench` | both passes of three runs, mean, s | 3.268 (`bfe6`, `a33b`, `db03`) | 3.295 (`38d5`, `9bfa`, `3447`) | +0.027 (+0.8%) | ±0.382 | level |
| `guest-locks` | both passes of three runs, mean, s | 5.731 (`bfe6`, `a33b`, `db03`) | 5.979 (`38d5`, `9bfa`, `3447`) | +0.248 (+4.3%) | ±0.640 | level |

`hackbench` and `locks` at 4 vCPUs are plan A/B 7's interleaved runs (three rounds of `main` in `~/natemu-ubase` and the
change `acca6257` in `~/natemu-u6s`, both passes of each run), not rerun here. Noise: the spread of `main`'s six passes.
The plan records `locks` as +4.4% against `main`: a consistent difference of the means, inside a single run's spread.

## 3. Whole-system workloads

`io5-solo32` (4 vCPUs, 8 GiB, the disk compile cache on in both runs), seconds:

| step | `main` (`98fc`) | prototype (`17b5`) | difference | noise | verdict |
|---|---:|---:|---:|---:|---|
| 64-bit configure | 45.4 | 137.0 | +91.6 (+202%) | ±11.1 (b) | **worse** |
| 64-bit make | 88.8 | 127.9 | +39.1 (+44%) | ±7.7 (b) | **worse** |
| i386 configure | 45.0 | 56.7 | +11.7 (+26%) | ±11.8 (b) | level |
| i386 make | 107.8 | 102.1 | -5.7 (-5.3%) | ±7.6 (b) | level |

(b): no build has two `io5-solo32` runs on the M4, so the noise is an upper bound, the spread across three builds' runs
(`c0cadd54` `20261125-210218-e677`, `ecb5717e` `20261127-060736-c274`, `e5b3cf39` `98fc`). The untimed `i386-setup`
step (apt and dpkg in the chroot) also grew, 61.3 → 211.4 s; the whole use phase 390.7 → 683.4 s.

`guest-paper` (4 vCPUs), seconds, the median of 3 boots; noise: the spread of `main`'s 3 boots:

| start | `main` (`98fc`) | prototype (`17b5`) | difference | noise | verdict |
|---|---:|---:|---:|---:|---|
| first in the boot | 21.40 (20.94-21.56) | 19.77 (19.47-19.80) | -1.63 (-7.6%) | ±0.62 | **better** |
| second in the boot | 20.24 (20.08-20.27) | 19.61 (19.56-19.75) | -0.63 (-3.1%) | ±0.19 | **better** |

## 4. 32-bit and segment code

1 vCPU, lower is better.

| case | metric | `main` (run) | prototype (run) | difference | noise | verdict |
|---|---|---:|---:|---:|---:|---|
| `compat-tls-natemu` | dword, flat DS, ns/access | 0.171 (`4385`) | 0.171 (`d66d`) | -0.001 (-0.3%) | ±0.003 (s) | level |
| `compat-tls-natemu` | dword, FS 4 GiB, ns/access | 0.175 (`4385`) | 0.176 (`d66d`) | +0.001 (+0.7%) | ±0.005 (s) | level |
| `compat-tls-natemu` | dword, FS 4 KiB, ns/access | 0.547 (`4385`) | 0.547 (`d66d`) | +0.000 (+0.1%) | ±0.046 (s) | level |
| `compat-tls-natemu` | dword, GS 4 KiB, ns/access | 0.538 (`4385`) | 0.533 (`d66d`) | -0.005 (-1.0%) | ±0.052 (s) | level |
| `compat-tls-natemu` | mixed, flat DS, ns/access | 0.219 (`4385`) | 0.215 (`d66d`) | -0.004 (-1.6%) | ±0.014 (s) | level |
| `compat-tls-natemu` | mixed, FS 4 GiB, ns/access | 0.252 (`4385`) | 0.250 (`d66d`) | -0.002 (-0.9%) | ±0.020 (s) | level |
| `compat-tls-natemu` | mixed, FS 4 KiB, ns/access | 0.625 (`4385`) | 0.620 (`d66d`) | -0.005 (-0.7%) | ±0.015 (s) | level |
| `mixed-far-natemu` | ns per iteration | 1,783 (`4385`) | 2,444 (`d66d`) | +661 (+37.1%) | ±2 (s) | **worse** |

The prototype's three `mixed-far-natemu` pairs read 2,429 to 2,446 ns per iteration, `main`'s 1,781 to 1,783: about
+165 ns per far transfer (4 per iteration).

## 5. Graphics and web

| case | metric | `main` (run) | prototype (run) | difference | noise | verdict |
|---|---|---:|---:|---:|---:|---|
| `glmark2-natemu` | score, median of 5 boots | 534 (`98fc`) | 541 (`17b5`) | +7 (+1.3%) | ±32 (5 boots) | level |
| `glmark2-natemu-sse41` | score, median of 5 boots | 843 (`98fc`) | 842 (`17b5`) | -1 (-0.1%) | ±26 (5 boots) | level |
| `display-fill` | 1 GiB into the framebuffer, s | 0.0257 (`4385`) | 0.0255 (`d66d`) | -0.0002 (-0.8%) | ±0.0007 (b) | level |
| `display-fill` | 1 GiB into guest RAM, s | 0.0261 (`4385`) | 0.0261 (`d66d`) | +0.0001 (+0.2%) | ±0.0005 (b) | level |
| `display-fill` | a snapshot, ms | 4.54 (`4385`) | 4.53 (`d66d`) | -0.01 (-0.3%) | ±0.21 (b) | level |
| `speedometer-natemu` | score, median of 3 boots | 3.29 (`f6a1` 3.34, `061c` 3.24) | 3.41 (`856d`; 3.40-3.45) | +0.12 (+3.6%) | ±0.11 (2 runs) | level |
| `speedometer-natemu-warm` | score, median of 3 timed boots | 3.25 (`2b11`; 3.25-3.34) | 3.42 (`856d`; 3.42-3.45) | +0.17 (+5.3%) | ±0.08 (2 runs) | **better** |

Noise: glmark2, the spread of `main`'s 5 boots; `display-fill` (b), the spread across three builds' runs (`c0cadd54`
`e677`, `ecb5717e` `20261127-055730-9d89`, `main` `4385`); Speedometer, the two same-build `main` runs (cold: the two of
November 30, against whose mean the prototype is compared; warm: `6ef8` of November 27 at 3.17 and `2b11`).

## 6. The scorecard (desktop, 4 vCPUs, 8 GiB)

Seconds, lower is better; Speedometer 3.1 in Chromium, higher is better. Warm cases: boot 1 (the boot that reuses the
cache); the warm browser case runs the starts only.

**Plain build** (`desktop-kde-browser`, the ordinary resident, the numbers for `docs/dev/benchmarks.md`'s Desktop experience
section). `main` is the mean of three runs of one build (`91bc`, `a81a`, `dcc3`), the noise their spread:

| row | `main` | prototype (`f3fd`) | difference | noise | verdict |
|---|---:|---:|---:|---:|---|
| boot 1 | 284.58 | 235.14 | -49.44 (-17.4%) | ±10.66 | **better** |
| `session:shell` | 21.418 | 18.232 | -3.186 (-14.9%) | ±1.886 | level |
| `session:idle-ready` | 25.160 | 20.520 | -4.640 (-18.4%) | ±2.300 | **better** |
| Chromium 1st start | 7.900 | 6.302 | -1.598 (-20.2%) | ±0.311 | **better** |
| Chromium 2nd start | 3.739 | 2.622 | -1.117 (-29.9%) | ±0.514 | **better** |
| Firefox 1st start | 9.298 | 7.414 | -1.884 (-20.3%) | ±0.428 | **better** |
| Firefox 2nd start | 4.425 | 2.107 | -2.318 (-52.4%) | ±0.729 | **better** |
| Speedometer | 2.99 | 4.33 | +1.33 (+44.5%) | ±0.21 | **better** |

**Plain build** (`desktop-kde`), `main` `32b3` (no repeated run: noise as `desktop-kde-profile` below):

| row | `main` (`32b3`) | prototype (`f3fd`) | difference | noise | verdict |
|---|---:|---:|---:|---:|---|
| boot 1 | 154.05 | 153.01 | -1.04 (-0.7%) | ±8.39 | level |
| `session:shell` | 22.682 | 18.365 | -4.317 (-19.0%) | ±2.0 | **better** |
| `session:idle-ready` | 25.500 | 21.100 | -4.400 (-17.3%) | ±2.0 | **better** |
| Konsole 1st start | 1.618 | 1.057 | -0.561 (-34.7%) | ±0.295 | level |
| Konsole 2nd start | 0.976 | 0.597 | -0.379 (-38.8%) | ±0.098 | **better** |
| Dolphin 1st start | 1.620 | 1.002 | -0.618 (-38.1%) | ±0.342 | level |
| Dolphin 2nd start | 1.211 | 0.679 | -0.532 (-43.9%) | ±0.274 | level |

**`perf` build** (`desktop-kde-browser-profile`), `main` `72d5`, noise `loop_compare.py`'s (u-baselines.md section 1):

| row | `main` (`72d5`) | prototype (`f3fd`) | difference | noise | verdict |
|---|---:|---:|---:|---:|---|
| boot 1 | 291.22 | 245.67 | -45.55 (-15.6%) | ±2.5 | **better** |
| `session:shell` | 22.583 | 18.341 | -4.242 (-18.8%) | ±2.0 | **better** |
| `session:idle-ready` | 27.510 | 21.720 | -5.790 (-21.0%) | ±2.0 | **better** |
| Chromium 1st start | 8.137 | 6.679 | -1.458 (-17.9%) | ±0.6 | **better** |
| Chromium 2nd start | 3.911 | 2.694 | -1.217 (-31.1%) | ±0.6 | **better** |
| Firefox 1st start | 9.188 | 7.793 | -1.395 (-15.2%) | ±0.6 | **better** |
| Firefox 2nd start | 4.588 | 2.132 | -2.456 (-53.5%) | ±0.6 | **better** |
| Speedometer | 3.00 | 4.28 | +1.29 (+42.9%) | ±0.13 | **better** |

**`perf` build, warm** (`desktop-kde-browser-profile-warm`), `main` `0e92`, the cold case's noise:

| row | `main` (`0e92`) | prototype (`f3fd`) | difference | noise | verdict |
|---|---:|---:|---:|---:|---|
| boot 1 | 166.66 | 154.60 | -12.06 (-7.2%) | ±2.5 | **better** |
| `session:shell` | 19.117 | 15.566 | -3.551 (-18.6%) | ±2.0 | level |
| `session:idle-ready` | 25.840 | 20.660 | -5.180 (-20.0%) | ±2.0 | **better** |
| Chromium 1st start | 6.961 | 5.209 | -1.752 (-25.2%) | ±0.6 | **better** |
| Chromium 2nd start | 4.473 | 2.968 | -1.505 (-33.6%) | ±0.6 | **better** |
| Firefox 1st start | 8.841 | 6.815 | -2.026 (-22.9%) | ±0.6 | **better** |
| Firefox 2nd start | 4.677 | 2.209 | -2.468 (-52.8%) | ±0.6 | **better** |

**`perf` build, KDE** (`desktop-kde-profile` and `-warm`), `main` `0e92`. Noise: the three runs of one build of
`desktop-kde-profile` on this M4 (`20261126-205447-84bd`, `20261126-044120-f80a`, `20261127-045825-0183`; boot 1
±8.39, Konsole ±0.295 / ±0.098, Dolphin ±0.342 / ±0.274), the session rows at least `loop_compare.py`'s ±2. (Two other
pairs, `~/de-profile` `20261126-053944-b24b` / `-053945-b913`, spread wider: boot 1 10.8 s, `session:idle-ready` 6.4 s.)

| row | cold: `main` | cold: prototype | difference | verdict | warm: `main` | warm: prototype | difference | verdict |
|---|---:|---:|---:|---|---:|---:|---:|---|
| boot 1 | 160.70 | 155.98 | -4.72 (-2.9%) | level | 153.22 | 155.66 | +2.44 (+1.6%) | level |
| `session:shell` | 24.992 | 18.671 | -6.321 (-25.3%) | **better** | 18.816 | 15.992 | -2.824 (-15.0%) | level |
| `session:idle-ready` | 31.020 | 23.230 | -7.790 (-25.1%) | **better** | 24.870 | 20.470 | -4.400 (-17.7%) | **better** |
| Konsole 1st start | 1.557 | 1.118 | -0.439 (-28.2%) | level | 1.489 | 0.984 | -0.505 (-33.9%) | level |
| Konsole 2nd start | 1.010 | 0.628 | -0.382 (-37.8%) | **better** | 1.031 | 0.599 | -0.432 (-41.9%) | **better** |
| Dolphin 1st start | 1.861 | 1.050 | -0.811 (-43.6%) | **better** | 1.608 | 0.954 | -0.654 (-40.7%) | level |
| Dolphin 2nd start | 0.834 | 0.708 | -0.126 (-15.1%) | level | 1.149 | 0.673 | -0.476 (-41.4%) | level |

Buckets of the `perf` cases (diagnostic, `loop_compare.py`): on `desktop-kde-browser-profile` all buckets fall except
`miss` (22.80 → 34.87 vCPU-s, beyond ±2); `pool` 44.96 → 4.25, `host` 95.75 → 69.90, `link` 37.87 → 13.54, `guest` 171.36 →
154.08, `lookup` 23.56 → 19.48; `tlb`, `delivery` and `system` are at `main`'s level (4.01, 2.35, 5.31 against 4.41,
2.97, 5.41). On `desktop-kde-profile` and its warm variant `lookup` is the one bucket worse beyond its noise (5.61 →
12.64 and 5.14 → 12.75 vCPU-s); `miss` and `place` also grew (+2.2 and +2.1).

## Worse rows

None of these is covered by an A/B record's measurement; the causes are inferred from the records and the cases'
workloads, and `mixed-far-natemu`, `guest-hackbench32-int80` and `guest-mem` are being profiled separately.

- **`mixed-far-natemu`, +37% (+661 ns an iteration, about +165 ns a far transfer).** Every far CALL and far RET is a
  resident trip (segments.rs) followed by a re-entry into generated code in the other mode. *Inferred:* the
  prototype's cost per resident trip and per re-entry. U6-locks finding 6 measured 487 against 452 ns of resident buckets
  a trip and a larger `lookup` bucket (perf build); plan A/B 1 named the `dsb ish` before every `eret` as a suspect, never
  measured. 165 ns is far more than those 35 ns, so the likelier part is the re-entry: a full lookup, an L1 refill or a
  guard miss on every mode change (the KDE cases' `lookup` bucket doubled, above).
- **`io5-solo32` 64-bit configure 3.0×, 64-bit make +44% (and the untimed `i386-setup` 3.4×).** The only standing-set
  case with the disk compile cache on (both sides) and with 8 GiB; configure, apt and dpkg are fork- and exec-heavy,
  a stream of short-lived processes. *Inferred:* the unified store's interaction with the disk cache's lookups or
  adoptions on new processes, or a capacity or flush pattern that only 8 GiB or the disk cache triggers; no A/B record
  ran this case (the U5 loop's cases are `guest-build`, the 4-vCPU switch cases and the desktop). `guest-build` at 1
  and 4 vCPUs, also process-heavy but with the cache off, is better.
- **`guest-hackbench32-int80`, +10.6%.** Every system call is an INT 0x80, a resident IDT delivery and return; the
  SYSENTER variant (`guest-hackbench32`) is level (+2.6%). *Inferred:* the per-system-call cost U6-locks left open
  (finding 6: "what is left is per system call", +35 ns of resident time a trip), and possibly the system-decode cache
  `acca6257` resized (32 decodes slotted by RIP) missing on the INT 0x80 path.
- **`guest-mem` at 1 vCPU, +8.2% (two runs each; level at 4 vCPUs).** stress-ng `vm`, `mmap` and `fork`: page faults,
  INVLPGs and CR3 loads. *Inferred:* the L1 entries a CR3 load empties (U5's first loop: 78.5M L1 entries emptied by 223k
  CR3 loads; A/B 5 kept them only for position-independent translations), refilled through `miss` and `lookup`, the
  buckets the desktop shows worse. The invalidation buckets (`tlb`, `delivery`, `system`) are at `main`'s level on the
  desktop, so u-baselines' S3 scan is not the cause there.
- **`guest-cray-strict` at 4 vCPUs (+5.6%), `guest-7zip` at 1 vCPU (+2.6%), `guest-scimark32-sse2` sparse (-3.5%), each
  two runs a side.** Compute cases that the store should not move. *Inferred:* cross-page calls and returns entering
  guard stubs in steady state (U6-locks findings 2-3: four guard stubs cost 8% of a `locks` round at 1 vCPU; A/B 6 removed
  the L1 entries' stubs in low-CR3 periods for user guarded blocks only, and the falling-through check for direct links
  is designed, not built). `guest-locks` at 1 vCPU, the same mechanism's measured case, is +4.0% here (level against
  the spread of `main`'s two runs, which were on different days).

## Second `desktop-kde` pair (orchestrator, November 30, 11:18)

One more run of each side of the plain `desktop-kde`, Mac mini M4, same day: `main` `29426291` run
`20261130-111804-a511` (`~/natemu-ubase`), prototype `b0be4cc2` run `20261130-112038-bc85` (`~/natemu-u7`).

| Row | `main` (first, second) | Prototype (first, second) | Verdict |
|---|---|---|---|
| Konsole 1st start (s) | 1.618, 1.613 | 1.057, 1.055 | **better** (-35%; each side's two runs agree within 0.005 s) |
| Konsole 2nd start (s) | 0.976, 1.085 | 0.597, 0.594 | **better** |
| Dolphin 1st start (s) | see above, 1.391 | see above, 1.006 | **better** (-28%) |
| Dolphin 2nd start (s) | see above, 1.242 | see above, 0.674 | **better** |
| `session:idle-ready` (s) | 26.51 | 20.61 | **better** (-22%) |

With each side's repeat this close, the ±0.295 s bound taken for Konsole's first start was too wide: every cold start
row of the scorecard is now clearly better than `main`.

## `guest-cray-strict` at 4 vCPUs, interleaved (orchestrator, November 30, 13:18)

Mac mini M4, three interleaved rounds, `main` `29426291` (`~/natemu-ubase`) against the prototype at `87451616`
(`~/natemu-u7cr`), runs `20261130-131800-67a5` … `-131830-d0a4`: passes `main` 0.972/0.998, 1.007/0.972, 1.040/0.933 s
(mean 0.987), prototype 1.000/0.937, 1.001/1.012, 1.048/0.940 s (mean 0.990). **Level**: the +5.6% above was the
case's own spread (about ±0.05 s a pass when interleaved), not a regression, as `u7-small.md` found on the rented M4.
