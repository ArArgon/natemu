# natemu benchmarks

Industry-standard CPU and GPU benchmarks comparing natemu against native Apple Silicon, user-space x86-64 translators
(Rosetta 2, FEX-Emu, Box64), and QEMU TCG, followed by our internal 64-bit, 32-bit, browser, and desktop suites.

Every comparison stays on a single Mac: Apple M4 numbers are compared only with Apple M4 controls, and Apple M2 Max
(30-core GPU) numbers only with the same M2 Max. Real x86 numbers come from a separate Ryzen 7 8845HS reference
machine and are never used for cross-machine ratios. Diagnostic and synthetic microbenchmarks live in
[microbenchmarks.md](microbenchmarks.md).

## Industry-standard Linux CPU benchmarks (Apple M4)

![CPU performance on Apple M4 comparing natemu against Rosetta 2, FEX-Emu and Box64 as a percentage of a Native VM.](../images/natemu-benchmarks-m4.svg)

### Setup

- **Host:** Mac mini M4 (`Mac16,10`, 4 performance + 6 efficiency cores, 16 GiB RAM, `FEAT_AFP`, macOS 26.6.2). Every
  timed run ran alone on the machine.
- **natemu:** `da217084` (December 29–30, 2026), stock Debian 13 cloud image (kernel 6.12.107, `mitigations=off`,
  `engine.compile_cache = "off"`), 4 vCPUs, 8 GiB RAM (10 GiB for Blender).
- **ARM64 VM & user-space translator controls:** Apple `container 1.7.1` (Virtualization.framework, 4 KiB pages,
  `--cpus 4 --kernel-arg nr_cpus=4` so `nproc=4` fits on the M4's 4 P-cores without CFS throttling), 8 GiB RAM
  (10 GiB for FEX/Box64 Blender), measured December 29–30, 2026 on the same M4:
  - **Native ARM64 VM:** Virtualization.framework Linux guest (`geekbench_aarch64`, no SME exposed to the VM).
  - **Rosetta 2:** Apple Rosetta for Linux (`--arch amd64 --rosetta`), macOS 26.6.2.
  - **FEX-Emu 2612.1:** `fex-emu-armv8.4` tested both with stock software TSO (**LRCPC2**) and with Apple Silicon
    **Hardware TSO** via a custom Linux 6.12.123 guest kernel enabling per-task `ACTLR_EL1.EnTSO` through
    `prctl(PR_SET_MEM_MODEL)`.
  - **Box64 v0.4.5:** `box64-generic-arm` (`4a7c358`, default `strongmem=0` except Blender `junkshop`, which required
    `BOX64_DYNAREC_STRONGMEM=1`).
- **QEMU:** 11.1.2, `qemu-system-x86_64 -accel tcg,thread=multi`, pinned Haswell CPU model, same M4 (dated per table).

### Geekbench 6.7.3 and 7.1.2

4 vCPUs, 8 GiB RAM, cold translation cache (`natemu` bench cases `geekbench6-natemu`, `geekbench6-x86_64-natemu`,
`geekbench-natemu`, `geekbench-x86_64-natemu`; `geekbench-qemu` from December 20, 2026). Percentages are against the
same-machine **Native 4-vCPU ARM64 Linux VM** (which exposes no SME). Native macOS M4 (10 cores, SME2) is shown for
reference only. Higher is better:

| Runtime | Binary | GB6 SC | GB6 MC (4T) | GB7 SC | GB7 MC (4T) | Links |
| --- | --- | ---: | ---: | ---: | ---: | --- |
| Native macOS M4 (10c, SME2 ref) | arm64 | 3,714 | 15,371 | 3,201 | 15,614 | [GB6](https://browser.geekbench.com/v6/cpu/19654515) · [GB7](https://browser.geekbench.com/v7/cpu/1206481) |
| **Native ARM64 VM (4c, 100%)** | `aarch64` | **3,374** | **9,964** | **3,030** | **9,814** | [GB6](https://browser.geekbench.com/v6/cpu/19654286) · [GB7](https://browser.geekbench.com/v7/cpu/1205964) |
| **natemu (full x86-64 OS)** | `avx2` | **1,706** (50.6%) | **5,078** (51.0%) | **1,631** (53.8%) | **4,452** (45.4%) | [GB6](https://browser.geekbench.com/v6/cpu/19654354) · [GB7](https://browser.geekbench.com/v7/cpu/1205865) |
| **natemu (full x86-64 OS)** | `x86_64` | 1,666 (49.4%) | 4,947 (49.6%) | 1,464 (48.3%) | 4,394 (44.8%) | [GB6](https://browser.geekbench.com/v6/cpu/19654391) · [GB7](https://browser.geekbench.com/v7/cpu/1206697) |
| Rosetta 2 | `x86_64` | 1,703 (50.5%) | 5,210 (52.3%) | 1,759 (58.1%) | 5,235 (53.3%) | [GB6](https://browser.geekbench.com/v6/cpu/19654327) · [GB7](https://browser.geekbench.com/v7/cpu/1206031) |
| Rosetta 2 | `avx2` | 1,646 (48.8%) | 4,989 (50.1%) | 1,725 (56.9%) | 4,785 (48.8%) | [GB6](https://browser.geekbench.com/v6/cpu/19654364) · [GB7](https://browser.geekbench.com/v7/cpu/1206107) |
| FEX-Emu 2612.1 (HW TSO) | `avx2` | 2,058 (61.0%) | 6,184 (62.1%) | 1,926 (63.6%) | 5,922 (60.3%) | [GB6](https://browser.geekbench.com/v6/cpu/19654683) · [GB7](https://browser.geekbench.com/v7/cpu/1206788) |
| FEX-Emu 2612.1 (LRCPC2) | `avx2` | 1,777 (52.7%) | 5,414 (54.3%) | 1,756 (58.0%) | 5,448 (55.5%) | [GB6](https://browser.geekbench.com/v6/cpu/19654415) · [GB7](https://browser.geekbench.com/v7/cpu/1206229) |
| Box64 v0.4.5 | `avx2` | 1,700 (50.4%) | 5,306 (53.3%) | 1,722 (56.8%) | 5,182 (52.8%) | [GB6](https://browser.geekbench.com/v6/cpu/19654449) · [GB7](https://browser.geekbench.com/v7/cpu/1206306) |
| QEMU 11.1.2 TCG (Dec 20) | `avx2` | — | — | 126 (4.2%) | 383 (3.9%) | wall 4,087 s vs 414 s |

On Geekbench 7 (`avx2`), natemu is **12.9×** faster than QEMU 11.1.2 TCG on single-core and **11.6×** on multi-core
(wall time 413.6 s vs 4,086.6 s).

### 7-Zip 26.06 and Linux 6.12.123 kernel compile

Integer-heavy, mostly non-SIMD workloads on the same M4 (4 vCPUs, 8 GiB, Debian 13 `gcc 14.2.0-19`, cold cache;
`natemu` bench cases `7zip-bench-natemu` and `linux-kbuild-natemu`):

- **7-Zip 26.06 (`7zz b`):** Total MIPS (higher is better), percentage of Native 4-vCPU ARM64 VM.
- **Linux 6.12.123 (`make defconfig && make -j4 bzImage`):** Wall time in seconds (lower is better), percentage of
  Native ARM64 VM cross-compiling the identical `x86_64` `bzImage` (`181.3 s`; native `arm64` `Image` reference is
  `233.5 s`).

| Runtime | 7-Zip 1T (MIPS) | 7-Zip 4T (MIPS) | Linux 6.12 `make -j4` | % of native cross |
| --- | ---: | ---: | ---: | ---: |
| Native macOS M4 (ref) | 11,164 | 47,210 | — | — |
| **Native ARM64 VM (4c, 100%)** | **10,509** | **45,195** | **181.3 s** | **100%** |
| **natemu (full x86-64 OS)** | **7,405** (70.5%) | **32,444** (71.8%) | **558.1 s** | **32.5%** |
| Rosetta 2 | 8,963 (85.3%) | 40,331 (89.2%) | 738.0 s | 24.6% |
| FEX-Emu 2612.1 (HW TSO) | 8,903 (84.7%) | 39,788 (88.0%) | 1,027.1 s | 17.7% |
| FEX-Emu 2612.1 (LRCPC2) | 7,797 (74.2%) | 32,021 (70.9%) | 1,053.0 s | 17.2% |
| Box64 v0.4.5 | 8,618 (82.0%) | 37,872 (83.8%) | failed\* | — |

On the Linux kernel build, natemu is **1.32× faster than Rosetta 2** and **1.84× faster than FEX-Emu (HW TSO)**:
natemu shares translated code across all guest processes in one VM-wide code cache, whereas user-space translators
re-translate or reload per short-lived `cc1`/`as` process. Enabling Hardware TSO sped up FEX by 14–24% on 7-Zip but
only 2.5% on the kernel build.
\*Box64 v0.4.5 hit `SIGILL` under GNU Make 4.4.1 on Debian 13 (`glibc 2.41`), even with `BOX64_DYNAREC=0`: Box64's
`my_glob64` wrapper passes `pglob` raw to native ARM64 `glibc` without handling `GLOB_ALTDIRFUNC` (`0x200`), causing
host `glob()` to branch natively into the x86-64 `box64/lstat` bridge stub.

### Blender 5.3.0 OpenData CPU

Official Blender 5.3.0 Cycles CPU benchmark (`monster`, `junkshop`, `classroom`; samples/min, higher is better; 4
vCPUs, 10 GiB RAM for `natemu`/FEX/Box64 because `junkshop` peaked at ~7.9 GiB RSS and OOM'd an 8 GiB no-swap VM;
`natemu` bench case `blender-natemu`). Because Blender 5.3.0 ships no official `linux-arm64` build, the 4-thread
native baseline is signed macOS Blender 5.3.0 (`-t 4`) running the identical OpenData 3.1.2 `main.py` script on the
same M4:

| Runtime | `monster` | `junkshop` | `classroom` | Total (samples/min) | % of native 4T |
| --- | ---: | ---: | ---: | ---: | ---: |
| Native macOS M4 (10c ref) | 100.96 | 76.34 | 48.43 | 225.73 | — |
| **Native macOS M4 (4T, 100%)** | **61.30** | **44.49** | **30.70** | **136.49** | **100%** |
| **natemu (full x86-64 OS)** | **25.87** | **12.11** | **12.20** | **50.18** | **36.8%** |
| Rosetta 2 | 29.25 | 19.79 | 12.96 | 62.00 | 45.4% |
| FEX-Emu 2612.1 (HW TSO)\* | 35.35 | 21.88 | 16.97 | 74.20 | 54.4% |
| Box64 v0.4.5\*\* | 26.94 | 17.03 | 13.16 | 57.13 | 41.9% |

\*FEX required `GODEBUG=asyncpreemptoff=1` to avoid a Go async-preemption crash in `benchmark-launcher-cli`.
\*\*Box64 failed `benchmark-launcher-cli`'s `/proc/self/exe` check (ran the cached OpenData 3.1.2 `main.py` directly)
and required `BOX64_DYNAREC_STRONGMEM=1` on `junkshop` to avoid a `realloc()` heap-corruption deadlock under default
`STRONGMEM=0`.

## GPU and Windows benchmarks (Apple M2 Max, 30-core GPU)

![GPU performance on Apple M2 Max 30-core GPU showing Linux Vulkan Geekbench GPU and Windows 10 3DMark.](../images/natemu-benchmarks-gpu.svg)

All measurements in this section ran on a single **MacBook Pro 14-inch (`Mac14,5`, Apple M2 Max binned SKU: 12-core
CPU 8P+4E, 30-core GPU, 32 GiB RAM, lacks `FEAT_AFP`, macOS 27.3.1)** on AC power with zero sleeps, natemu `da217084`,
8 vCPUs, 8 GiB RAM (December 29–30, 2026). Do not compare these scores against 38-core M2 Max GPUs or M4 results.

### Linux Vulkan: Geekbench GPU and `vkmark`

Debian 13 x86-64 guest with Mesa `26.3.3-1` Virtio-GPU Venus (`Vulkan 1.4.343`) over host `virglrenderer` +
KosmicKrisp (`Mesa 7d04a3c8`). Native references ran macOS Metal on the exact same M2 Max (30-core GPU). Higher is
better:

| Benchmark | natemu Linux Vulkan | Native macOS Metal | % of Native Metal | Links |
| --- | ---: | ---: | ---: | --- |
| Geekbench 6.7.3 GPU | **62,229** | 122,065 | **51.0%** | [Vulkan](https://browser.geekbench.com/v6/compute/7032351) · [Metal](https://browser.geekbench.com/v6/compute/7032340) |
| Geekbench 7.1.2 GPU | **51,854** | 116,852 | **44.4%** | [Vulkan](https://browser.geekbench.com/v7/gpu/559473) · [Metal](https://browser.geekbench.com/v7/gpu/559434) |
| `vkmark 2025.01` (1920×1080 headless) | **3,335** | — | — | 800×600 headless: **3,258** |

### Linux Vulkan: `vkpeak 20260527` (Venus + KosmicKrisp vs Native KosmicKrisp)

Separating raw GPU compute and transfer bandwidth from application-level Geekbench scores isolates the Virtio-GPU Venus
virtualization layer. The native control built arm64 `vkpeak 20260527` directly against the exact same host
**KosmicKrisp (`Mesa 7d04a3c8`)** library used by natemu's renderer (Native MoltenVK 1.4.1 shown as secondary reference):

| `vkpeak 20260527` test | natemu (Venus + KK) | Native KosmicKrisp | % of Native KK | Native MoltenVK (ref) |
| --- | ---: | ---: | ---: | ---: |
| `fp32-scalar` (GFLOPS) | 8,483 | 8,559 | **99.1%** | 8,513 |
| `fp32-vec4` (GFLOPS) | 9,595 | 9,619 | **99.8%** | 9,532 |
| `fp16-scalar` (GFLOPS) | 9,298 | 9,303 | **99.9%** | 9,080 |
| `fp16-vec4` (GFLOPS) | 10,080 | 10,142 | **99.4%** | 10,123 |
| `int32-vec4` (GIOPS) | 2,632 | 2,658 | **99.0%** | 2,640 |
| `int64-vec4` (GIOPS) | 648.0 | 649.3 | **99.8%** | 517.3 |
| `int8-dotprod` (GIOPS) | 35,750 | 35,515 | **100.7%** | 31,058 |
| `copy-d2d` (GB/s) | 116.62 | 150.47 | **77.5%** | 147.65 |
| `copy-h2d` (GB/s) | 5.29 | 21.57 | **24.5%** | 49.00 |
| `copy-h2h` (GB/s) | 7.06 | 48.35 | **14.6%** | 47.71 |
| `copy-d2h` (GB/s) | 6.40 | 48.59 | **13.2%** | 21.76 |

All 11 shader ALU benchmarks run at **99.0%–100.7%** of native KosmicKrisp (zero meaningful virtualization penalty on
GPU compute). The primary remaining GPU bottleneck is host/device copy bandwidth (`copy-h2d` 24.5%, `copy-h2h` 14.6%,
`copy-d2h` 13.2%), driven by per-submit Venus round-trip overhead and 4 KiB slow-path shadow-paging faults on mapped
GPU memory (`LIVE_VA` pages do not yet use `fault_around`).

### Windows 10 IoT Enterprise LTSC (M2 Max, 30-core GPU)

Experiment on a private Windows 10 IoT Enterprise LTSC (Build 19044) disk image (`snapshot = true`, Windows Defender
real-time protection verified OFF, Neptune VirtIO-GPU 3D driver `100.7.11.1` over D3DMetal, 8 vCPUs, 8 GiB, warm
2 GiB compile cache, `da217084`, December 29, 2026):

| Benchmark | Result | Details |
| --- | ---: | --- |
| **3DMark Steel Nomad Light (DX12)** | **5,392** hot / **5,116** cold | 39.95 / 37.90 FPS · both Valid (`1920×1080`, vsync off) |
| **3DMark Fire Strike Extreme (DX11)** | **4,384** overall | **4,487** Graphics · **9,451** Physics · **2,220** Combined · Valid |
| **Cinebench 2026.1.6** (CPU Multi-Core, 8T) | **1,089** pts | 1-pass standard render (`1,101.9 s` render, `15.9 s` prep) |
| **Geekbench 7.1.2** (Windows, 8 vCPUs) | **953** SC / **5,102** MC | [Result](https://browser.geekbench.com/v7/cpu/1205903) · 5.35× scaling (`516.7 s` wall) |
| *Control: Geekbench 7.1.2 (Linux, same M2 Max, 8 vCPUs)* | *1,088 SC / 5,904 MC* | *[Result](https://browser.geekbench.com/v7/cpu/1206130) · Windows is -12.4% SC / -13.6% MC vs Linux* |

---

## natemu vs QEMU TCG suites (Apple M4)

Summary of our automated M4 suites comparing natemu against QEMU 11.1.2 TCG on the same Debian 13 x86-64 guest:

| Workload | natemu vs QEMU TCG |
| --- | --- |
| Geekbench 7.1.2 CPU, 4 vCPUs | **12.9×** Single-Core (**1,631** vs **126**); **11.6×** Multi-Core (**4,452** vs **383**) |
| 64-bit programs, 16 items, 1 vCPU | **6.2×** (geometric mean, 1.2× to 42×) |
| 64-bit programs, 15 items, 4 vCPUs | **5.6×** (1.4× to 43×) |
| 64-bit, 1-vCPU items plus CPython configure and build (4 vCPUs), 18 items | **5.9×** |
| 32-bit programs, 8 items, 1 vCPU (CPython build at 4 vCPUs) | **6.4×** (1.3× to 94×; **5.3×** without x87) |
| OpenGL on the CPU (`glmark2` on llvmpipe), 4 vCPUs | **25×** (AVX2); **30×** (SSE4.1) |
| Web browsing — Speedometer 3.1 (Firefox ESR), 4 vCPUs | **3.5×** (cold **5.04**, warm **5.07**; Chromium **5.90**) |
| Web browsing — Web Tooling Benchmark v0.5.3 (Node.js), 4 vCPUs | **4.8×** (**8.99** vs **1.88** runs/s) |

A program measured in several builds or kernels (c-ray builds, SciMark's five kernels) counts as one item, using the
geometric mean of its ratios. At 4 vCPUs c-ray is `cray` alone and 1-vCPU SciMark is excluded. Unchanged sections below
were measured on the same Apple M4 at `6f9d451ca` (December 28, 2026) or `f43a2012` / `bdcba347` (December 20, 2026),
with `engine.compile_cache = "off"` and `mitigations=off nokaslr` unless noted. Real x86 reference numbers come from a
Ryzen 7 8845HS (4 cores).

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
for 4-vCPU `guest-*` cases); the real-x86 cases need [seeding](testing.md#benchmarks). For example, the industry-standard
Linux benchmarks:

```sh
tools/natemu-test run tests/bench/family.toml::geekbench/geekbench6-natemu
tools/natemu-test run tests/bench/family.toml::geekbench/geekbench-natemu
tools/natemu-test run tests/bench/family.toml::industry/7zip-bench-natemu
tools/natemu-test run tests/bench/family.toml::industry/linux-kbuild-natemu
tools/natemu-test run tests/bench/family.toml::industry/blender-natemu
```

The framework builds or downloads every pinned input (`tests/resources.toml`) into its own cache, so a fresh clone on
any Mac reproduces every automated Linux case. Compare numbers only within one machine.
