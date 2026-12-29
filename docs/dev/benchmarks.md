# natemu benchmarks

natemu compared with QEMU TCG, both running the same x86 Linux guest on the same Mac, an Apple M4.

| Workload | natemu vs QEMU |
| --- | --- |
| 64-bit programs, 16 items, 1 vCPU | **6.2×** (geometric mean, 1.2× to 42×) |
| 64-bit programs, 15 items, 4 vCPUs | **5.6×** (1.4× to 43×) |
| 64-bit, 1-vCPU items plus CPython configure and build (4 vCPUs), 18 items | **5.9×** |
| 32-bit programs, 8 items, 1 vCPU (CPython build at 4 vCPUs) | **6.4×** (1.3× to 94×; **5.3×** without x87) |
| Geekbench 7.1.2 CPU, 4 vCPUs | **12.6×** Single-Core (**1586** vs **126**); **11.7×** Multi-Core (**4467** vs **383**) |
| OpenGL on the CPU (`glmark2` on llvmpipe), 4 vCPUs | **25×** (AVX2); **30×** (SSE4.1) |
| Web browsing — Speedometer 3.1 (Firefox ESR), 4 vCPUs | **3.5×** (cold **5.04**, warm **5.07**; Chromium **5.90**) |
| Web browsing — Web Tooling Benchmark v0.5.3 (Node.js), 4 vCPUs | **4.8×** (**8.99** vs **1.88** runs/s) |

A program measured in several builds or kernels (c-ray builds, SciMark's five kernels) counts as one item, using the
geometric mean of its ratios. At 4 vCPUs c-ray is `cray` alone and 1-vCPU SciMark is excluded. Every emulator number
below comes from the same Apple M4; real x86 numbers come from a separate Ryzen 7 8845HS reference machine and are never
used for cross-machine ratios. Diagnostic and synthetic microbenchmarks live in [microbenchmarks.md](microbenchmarks.md).

## Setup

- **Host:** Apple M4 (4 performance + 6 efficiency cores, 16 GiB), macOS 26. Each case ran alone on the machine.
- **natemu:** `6f9d451ca` (December 28, 2026; EL1 Tier-0, pure-integer EL1 64-bit `SYSCALL`/`SYSRET` fast
  gate, hot-page Variant C multiblock promotion with same-page range-check coalescing, `DIV`/`IDIV` + straight-line LSE
  admission and cross-block flag lookahead on by default, `engine.compile_cache = "off"` unless noted). Unchanged
  sections (`guest-scimark`, 32-bit programs, Paper, Speedometer, Web Tooling, desktop) stay at `f43a2012` / `bdcba347`
  (December 20, 2026).
- **QEMU:** 11.1.2, `qemu-system-x86_64 -accel tcg,thread=multi`, pinned Haswell CPU model, on the same M4 (dated per
  table).
- **Real x86:** Ryzen 7 8845HS (4 cores), native binaries or KVM with the same guest image.
- **Guest:** Debian 13 kernel 6.12.107 with `mitigations=off nokaslr` on both emulators unless the case states
  otherwise.

## Geekbench 7.1.2

Geekbench 7.1.2 CPU (`geekbench_avx2 --cpu`) in the stock Debian 13 cloud image (4 vCPUs, 8 GiB, `mitigations=off`,
cold translation cache). Bench cases `geekbench-natemu` (natemu `6f9d451ca`, December 28, 2026) and `geekbench-qemu`
(QEMU 11.1.2, same M4, December 20, 2026); higher scores and lower wall times are better:

| Emulator | Single-Core | Multi-Core | Wall time |
| --- | ---: | ---: | ---: |
| natemu | **1586** | **4467** | 415.3 s |
| QEMU 11.1.2 TCG | **126** | **383** | 4086.6 s |
| speed-up | **12.6×** | **11.7×** | **9.8×** |

## 64-bit programs

Unmodified open-source programs in a RAM-only Debian userland, timed on the host between console markers (boot excluded;
first run of one boot with translation cache off). Bench cases `guest-build` to `guest-sysbench-threads` (4 vCPUs with
`--set machine.vcpus=4`); Apple M4; natemu `6f9d451ca` (December 28, 2026; pure-integer EL1 `SYSCALL`/`SYSRET` fast gate
and Variant C `DIV`/LSE/range-check/flag-lookahead changes moved `hackbench` and `locks`). QEMU 11.1.2 on the same M4:
November 14, 2026 (median of 3 boots; `cray-strict` and `scimark` November 21–22, 2026, one boot; `build-sqlite` and
`sysbench-*` December 28, 2026, one boot). Seconds, lower is better:

| Program | Workload | natemu 1v | QEMU 1v | speed-up | natemu 4v | QEMU 4v | speed-up |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `build` | `make -jN` of libzstd 1.5.7 (`gcc -O0`) | 5.580 | 29.34 | 5.3× | 2.415 | 12.35 | 5.1× |
| `build-sqlite` | SQLite 3.46.1 amalgamation (`gcc -O2`) | 26.597 | 135.66 | 5.1× | 28.553 | 139.95 | 4.9× |
| `zstd` | zstd 1.5.7 `-12` on 64 MiB Silesia | 2.440 | 29.78 | 12.2× | 1.053 | 11.09 | 10.5× |
| `hackbench` | `hackbench -p -g 4 -l 5000` | 5.114 | 16.34 | 3.2× | 1.505 | 5.39 | 3.6× |
| `locks` | threaded mutex/atomic/futex contention | 2.170 | 11.08 | 5.1× | 5.338 | 27.55 | 5.2× |
| `luajit` | LuaJIT 2.1 (16 benchmarks) | 2.841 | 18.38 | 6.5× | 0.899 | 5.32 | 5.9× |
| `luajit-interp` | LuaJIT 2.1 `-joff` | 3.525 | 30.34 | 8.6× | 0.974 | 9.05 | 9.3× |
| `mem` | stress-ng `vm`, `mmap`, `fork --verify` | 7.018 | 16.64 | 2.4× | 2.170 | 4.99 | 2.3× |
| `cray` | c-ray 1.1 (`-O3 -ffast-math`, 1280×960) | 3.051 | 130.35 | 42.7× | 0.980 | 42.14 | 43.0× |
| `cray-strict` | c-ray 1.1 (strict IEEE FP) | 3.251 | 132.40 | 40.7× | 1.028 | — | |
| `7zip` | 7-Zip 25.01 LZMA2 (12 MiB Silesia) | 3.544 | 20.80 | 5.9× | 1.468 | 6.44 | 4.4× |
| `sqlite` | SQLite 3.46.1 `speedtest1 --memdb --size 160` | 3.799 | 22.82 | 6.0× | 3.805 | 22.76 | 6.0× |
| `avx` | x264 0.164 (300 CIF frames, AVX2) | 6.589 | 45.12 | 6.8× | 2.575 | 16.56 | 6.4× |
| `sysbench-cpu` | sysbench 1.0.20 CPU (20k prime events) | 5.315 | 35.54 | 6.7× | 1.389 | 12.10 | 8.7× |
| `sysbench-memory` | sysbench 1.0.20 memory (20 GiB 1 KiB write) | 2.574 | 13.15 | 5.1× | 2.069 | 5.94 | 2.9× |
| `sysbench-threads` | sysbench 1.0.20 threads (`sched_yield` + mutexes) | 5.451 | 6.77 | 1.2× | 2.499 | 3.42 | 1.4× |

SciMark 2.0 (`guest-scimark`, 1 vCPU; Mflops, higher is better; first run of one boot; natemu `f43a2012`, December 20,
2026; real x86 on Ryzen, November 20–21, 2026):

| SciMark, 64-bit | FFT | SOR | Monte Carlo | sparse | LU |
| --- | ---: | ---: | ---: | ---: | ---: |
| natemu | 2644 | 4180 | 857 | 4802 | 9680 |
| QEMU | 167 | 293 | 80 | 322 | 458 |
| speed-up | 15.8× | 14.3× | 10.7× | 14.9× | 21.1× |
| real x86 (Ryzen) | 4213 | 2877 | 983 | 5499 | 11639 |

## 32-bit programs

i686 builds (x87 floating point unless labelled SSE2) under the 64-bit kernel at 1 vCPU. Bench cases
`guest-hackbench32` to `guest-scimark32-sse2`; Apple M4; natemu `f43a2012` (December 20, 2026). QEMU 11.1.2 on the same
M4 (November 21–22, 2026; small c-ray scenes only). Real x86 on Ryzen (November 20–21, 2026). Seconds, lower is better:

| Program | Workload | natemu | QEMU | speed-up | real x86 |
| --- | --- | ---: | ---: | ---: | ---: |
| `hackbench32` | 32-bit `hackbench` via vDSO (`SYSENTER`) | 9.452 | 17.79 | 1.9× | |
| `hackbench32-int80` | same with `vdso32=0` (`INT 0x80`) | 19.219 | 24.48 | 1.3× | |
| `sqlite32` | 32-bit `speedtest1 --memdb --size 160` | 5.515 | 33.70 | 6.1× | |
| `startup32` | 40× `speedtest1 --size 5` (process start) | 5.008 | 29.15 | 5.8× | |
| `cray32-small` | c-ray 320×240, x87 (`-ffast-math`) | 0.610 | 80.92 | 133× | 0.58 |
| `cray32-strict-small` | c-ray 320×240, x87 (strict IEEE) | 0.578 | 86.50 | 150× | 0.61 |
| `cray32-sse2-small` | c-ray 320×240, SSE2 | 0.247 | 10.27 | 41.6× | 0.25 |
| `cray32` | c-ray 1280×960, x87 (`-ffast-math`) | 9.225 | — | | 9.19 |
| `cray32-strict` | c-ray 1280×960, x87 (strict IEEE) | 8.775 | — | | 9.63 |
| `cray32-sse2` | c-ray 1280×960, SSE2 | 3.779 | — | | 3.91 |

SciMark 2.0, 32-bit (Mflops, higher is better; 1 vCPU; same dates and controls):

| SciMark, 32-bit | FFT | SOR | Monte Carlo | sparse | LU |
| --- | ---: | ---: | ---: | ---: | ---: |
| x87: natemu | 1136 | 1643 | 293 | 1249 | 1923 |
| x87: QEMU | 10.9 | 30.6 | 15.9 | 26.2 | 21.6 |
| x87: speed-up | 104× | 53.7× | 18.4× | 47.7× | 89.0× |
| x87: real x86 (Ryzen) | 1869 | 1226 | 852 | 4378 | 4571 |
| SSE2: natemu | 1797 | 4091 | 258 | 3570 | 6817 |
| SSE2: QEMU | 149 | 312 | 33 | 297 | 434 |
| SSE2: speed-up | 12.1× | 13.1× | 7.8× | 12.0× | 15.7× |
| SSE2: real x86 (Ryzen) | 4098 | 2887 | 796 | 5541 | 10276 |

## Whole-system workloads

### CPython 3.13 build (64-bit and i386 chroot)

Stock Debian 13 cloud image (4 vCPUs, 8 GiB, `mitigations=off`) configuring and building (`make -j4`) CPython 3.13 in
64-bit Debian and then in a 32-bit `i386` chroot. Bench case `io5-solo32`; Apple M4; natemu `6f9d451ca` (December 28,
2026). Controls: `io5-solo32-qemu` (QEMU 11.1.2, same M4, November 21–22, 2026) and `io5-solo32-reference` (KVM on
Ryzen, November 21–22, 2026). Seconds, lower is better:

| | i386 configure | i386 make | 64-bit configure | 64-bit make |
| --- | ---: | ---: | ---: | ---: |
| natemu | 39.6 | 92.3 | 30.8 | 75.3 |
| QEMU 11.1.2 TCG | 110.9 | 464.0 | 94.9 | 357.6 |
| speed-up | 2.8× | 5.0× | 3.1× | 4.7× |
| real x86 (Ryzen KVM) | 17.5 | 38.2 | 13.3 | 33.0 |

### UEFI firmware boot

Stock OVMF (`edk2-stable202608`) booting the stock Debian 13 cloud image (2 GiB, virtio-PCI disk, default image command
line; GRUB menu wait ~5.4 s on both; natemu keeps PTI off via default speculation barriers while QEMU enables PTI).
Bench case `fw-boot-natemu` (natemu `6f9d451ca`, December 28, 2026) vs `fw-boot-qemu-modern` (QEMU 11.1.2, same M4,
December 2, 2026). Seconds from launch:

| Milestone | natemu 1v cold | 1v warm | natemu 4v cold | 4v warm | QEMU 1v | QEMU 4v |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Boot manager (`BdsDxe: loading Boot`) | 0.52 | 0.52 | 0.59 | 0.60 | 0.78 | 0.79 |
| Linux first line | 6.93 | 6.98 | 7.02 | 7.10 | 9.70 | 9.86 |
| Login prompt | 14.66 | 14.60 | 13.13 | 13.16 | 38.63 | 25.80 |

### Paper (Minecraft server) start

Paper 26.3 (build 257) on OpenJDK 25 (`-Xms1G -Xmx1G`, 4 vCPUs, 2 GiB, default speculation barriers, air-gapped timed
boots, page cache dropped before each start). Bench case `guest-paper`; Apple M4; natemu `f43a2012` (December 20, 2026);
median of 3 boots, seconds:

| Start in boot | Host wall time | 3 boots | Paper "Done" | 3 boots |
| --- | ---: | ---: | ---: | ---: |
| 1st | **13.79** | 13.71–13.87 | **12.75** | 12.63, 12.75, 12.83 |
| 2nd | **14.06** | 13.95–14.37 | **13.00** | 12.91, 13.00, 13.33 |

## OpenGL on the CPU (llvmpipe)

`glmark2` 2023.01 off-screen (`800×600`, Xvfb, Mesa 25.0.7 `llvmpipe`, ten 5-second scenes, 4 vCPUs, 4 GiB, translation
cache off). Bench cases `glmark2-natemu` (AVX2) and `glmark2-natemu-sse41` (`GALLIUM_OVERRIDE_CPU_CAPS=sse4.1`); Apple
M4; natemu `6f9d451ca` (December 28, 2026; same-page range-check coalescing and cross-block flag lookahead lifted both
scores). Controls: `glmark2-qemu*` (same M4, November 25, 2026) and `glmark2-kvm*` (Ryzen KVM, November 25, 2026).
Median score (mean FPS, higher is better) of 5 boots:

| | natemu AVX2 | natemu SSE4.1 | QEMU AVX2 | QEMU SSE4.1 | real x86 AVX2 | real x86 SSE4.1 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| **Score** | **934** | **1096** | **38** | **37** | **1109** | **931** |
| 5 boots | 930–964 | 1092–1114 | 33–42 | 36–40 | 1104–1117 | 925–947 |

natemu is **25×** QEMU on AVX2 and **30×** on SSE4.1.

## Web browsing

### Speedometer 3.1

4 vCPUs, local server inside the guest, higher is better. Headless Firefox ESR 140 runs 3 boots × 5 iterations
(4 GiB, `mitigations=off`, bench cases `speedometer-natemu`, `speedometer-natemu-warm`, `speedometer-qemu`,
`speedometer-kvm`); on-screen Chromium runs 5 iterations inside the KDE Plasma Wayland session (8 GiB, default
speculation barriers, `desktop-kde-browser`). Apple M4; natemu `f43a2012` (December 20, 2026); QEMU 11.1.2 (same M4)
and Ryzen KVM controls from November 25, 2026:

| Configuration | Score | Spread |
| --- | ---: | ---: |
| natemu (Chromium, KDE Plasma) | **5.90** | 4.53–6.42 (5 iterations) |
| natemu (Firefox ESR, cold) | **5.04** | 5.00–5.08 (3 boots) |
| natemu (Firefox ESR, warm cache) | **5.07** | 5.00–5.10 (3 boots) |
| QEMU 11.1.2 TCG (Firefox ESR) | **1.43** | 1.39–1.45 (3 boots) |
| real x86 (Ryzen KVM, Firefox ESR) | **16.1** | 16.1–16.2 (3 boots) |

natemu is **3.5×** QEMU on Firefox ESR (20-suite geometric mean 199.9 ms cold, 198.4 ms warm).

### Web Tooling Benchmark (WTB v0.5.3)

V8 Web Tooling Benchmark v0.5.3 (18 JavaScript developer tools on Debian 13 Node.js 20, 4 vCPUs, 4 GiB,
`mitigations=off`, cold translation cache). Bench cases `web-tooling-natemu` (natemu `bdcba347`, December 20, 2026) and
`web-tooling-qemu` (QEMU 11.1.2, same M4, December 20, 2026); higher runs/s and lower boot wall time are better:

| Emulator | Geometric mean (runs/s) | Boot wall time |
| --- | ---: | ---: |
| natemu | **8.99** | 100.0 s |
| QEMU 11.1.2 TCG | **1.88** | 457.5 s |
| speed-up | **4.8×** | **4.6×** |

## Desktop experience

Debian 13 KDE Plasma Wayland session on the Bochs display (`1920×1080`, 4 vCPUs, 8 GiB, default speculation barriers,
cold translation cache). Bench cases `desktop-kde` and `desktop-kde-browser`; Apple M4; natemu `f43a2012` (December 20,
2026); one boot each:

| Phase / application | Metric | `desktop-kde` | `desktop-kde-browser` |
| --- | --- | ---: | ---: |
| Session start | `idle_desktop`, s | 14.3 | 14.4 |
| Konsole | 1st / 2nd start, s | 0.573 / 0.468 | |
| Dolphin | 1st / 2nd start, s | 0.593 / 0.505 | |
| Chromium | 1st / 2nd start, s | | 2.301 / 1.412 |
| Firefox ESR | 1st / 2nd start, s | | 3.476 / 1.548 |

## Reproducing

Run a case alone on the machine by its node ID, `tests/bench/family.toml::<suite>/<case>` (pass `--set machine.vcpus=4`
for 4-vCPU `guest-*` cases); the real-x86 cases need [seeding](testing.md#benchmarks). For example, a guest benchmark
and the KDE desktop cases:

```sh
tools/natemu-test run tests/bench/family.toml::bench-run/guest-build
tools/natemu-test run tests/bench/family.toml::desktop/desktop-kde
tools/natemu-test run tests/bench/family.toml::desktop/desktop-kde-browser
```

The framework builds or downloads every pinned input (`tests/resources.toml`) into its own cache, so a fresh clone on
any Mac reproduces every case. Compare numbers only within one machine.
