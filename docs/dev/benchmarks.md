# natemu benchmarks

natemu compared with QEMU TCG, both running the same x86 Linux guest on the same Mac, an Apple M4.

| | natemu speed-up over QEMU |
| --- | --- |
| 64-bit programs, 12 items, 1 vCPU | **6.3×** (geometric mean, 2.0× to 41×) |
| 64-bit programs, 11 items, 4 vCPUs | **5.7×** (2.1× to 41×) |
| 64-bit, the 1-vCPU items with the CPython configure and build (4 vCPUs), 14 items | **5.8×** |
| 32-bit programs, 8 items, 1 vCPU (the CPython build at 4) | **6.2×** (geometric mean, 1.25× to 84×, **5.0×** without the x87 builds) |
| Debian cloud image: package installs and a build (io5), 4 vCPUs, November 14 | **1.7×** |
| OpenGL on the CPU (glmark2 on llvmpipe), 4 vCPUs, the glmark2 score | **14×** (AVX2); **23×** (SSE4.1) |
| Web browsing (Speedometer 3.1 in Firefox), 4 vCPUs, the Speedometer score | **2.7×** |

32-bit and 64-bit code are summarised separately. A program measured in several builds or kernels (c-ray's builds,
SciMark's five kernels) counts as one item, the geometric mean of its ratios. At 4 vCPUs the c-ray item is `cray`
alone and SciMark, a 1-vCPU program, is not counted. The 32-bit items are the CPython configure and build, `hackbench32`,
`hackbench32-int80`, `sqlite32`, `startup32`, c-ray (its three small scenes, the ones QEMU ran) and SciMark (ten kernels:
the x87 and the SSE2 build); without the x87 builds, the c-ray and SciMark items are their SSE2 builds alone. Every item
is a row of a table below.

This page shows each benchmark's latest numbers. Each table names its bench case (`tests/bench/family.toml`, run by
`tools/natemu-test run --tier bench`), the machine, the natemu commit and the date. QEMU and real x86 are the control
group: QEMU was measured on the same M4 and real x86 on an x86 reference machine, at the dates the tables give. Numbers
are compared only within one machine, so every emulator number here is from the M4. What moved a number, and by how
much, is in the commit messages and the pages of the work that moved it.

## Setup

- **Host:** Apple M4 (4 performance cores, 16 GiB), macOS 26. Each case ran alone on the machine, with no other VM.
- **natemu:** d56894a0 (November 30, 2026), one run of each bench case, unless a table gives a different setup. The Debian
  cloud-image workload (io5) and the mitigations table keep their November 13-14 builds, which no bench case has
  measured since. The rows that the compile-cost fixes and the address-space switch change
  ([fexc compile cost](fexc-compile-cost.md)) moved are natemu 2306e685 (November 30, 2026, same M4): `build` at 4
  vCPUs and Speedometer (cold), both the mean of two runs. The next batch (string comparisons compiled inline,
  cheaper translation metadata, links to dead blocks) moved `build` at 1 vCPU, `sqlite` at 1 and 4 vCPUs,
  `sqlite32` and `startup32` (natemu 3a45a219, December 1, 2026, same M4). The `build` row at 4 vCPUs includes
  speculation barriers (natemu c081f2f7, December 2, 2026, same M4). Web browsing (Firefox `speedometer-natemu`
  and Chromium `desktop-kde-browser`), moved by the
  dispatch, page-record, shadow-abort, and in-process `fexc` batch ([web-perf-directions-2026-12.md](../work/web-perf-directions-2026-12.md)),
  is natemu `ce945856` (December 4, 2026, same M4). The three hackbench rows, `mem` and the
  [context switch diagnostic](#context-switches) use `0ccb77bb` plus the switch runtime changes on
  December 13, 2026. The SHA-256 prefix of `git diff --full-index -- crates/runtime crates/abi` is
  `2ba7f6c932aa` for 64-bit hackbench and the switch diagnostic, `7713c98d0e83` for `hackbench32` and
  `84225d956ce4` for `hackbench32-int80` and `mem`. Both `mem` results average the first passes of two boots.
- **QEMU:** 11.1.2, `qemu-system-x86_64 -accel tcg,thread=multi`, on the same M4. The pinned Haswell model
  disables PCID and INVPCID, which natemu now offers. QEMU's `-cpu max` was slower on 9 of 10 tests we
  compared, so it is not used. Each table dates its control.
- **Real x86:** a Ryzen 7 8845HS (4 cores), the same binaries run natively, or the same guest under KVM for the CPython
  build and the context switch reference.
- **Guest:** Debian 13 kernel 6.12.107 with `mitigations=off nokaslr` on both emulators unless the case says otherwise. See
  [mitigations](#cpu-vulnerability-mitigations) for their cost.

## 64-bit programs

Every program is an existing, unmodified open-source program, run from a RAM-only Debian userland.
Each is timed on the host between markers it prints on the serial console, so boot time is
excluded, and its output is checked. A bench case boots the guest once and runs its program twice; its time here is
the first run of one boot, with natemu's translation cache off (`engine.compile_cache = "off"` in the case's launch), so the first run translates
everything it runs. A second run in the same boot is up to 5% faster on natemu at 1 vCPU and up to 16% at 4 vCPUs,
and 20% and 35% faster for `build`.

| Program | What it runs |
| --- | --- |
| `build` | `make -jN` of libzstd (zstd 1.5.7) with gcc 14 at `-O0`: processes, page faults, new code |
| `zstd` | zstd 1.5.7 compressing 64 MiB of the Silesia corpus at level 12 |
| `hackbench` | rt-tests 2.8 `hackbench -p -g 4 -l 5000`: wake-ups, context switches |
| `locks` | a threaded mutex, atomic and futex contention test |
| `luajit` | LuaJIT 2.1 running 16 programs from its benchmark suite |
| `luajit-interp` | the same with the JIT off (`-joff`) |
| `mem` | stress-ng 0.19.02 `vm`, `mmap` and `fork` stressors with `--verify` |
| `cray` | c-ray 1.1 multithreaded ray tracer, 1280×960 (the release's `-O3 -ffast-math`, so it links crtfastmath and runs with MXCSR DAZ+FTZ set) |
| `cray-strict` | the same renderer built without `-ffast-math` (DAZ and FTZ clear, ordinary IEEE FP): the FP-heavy program for the non-DAZ mode that FP gates need; it renders the same picture as `cray` |
| `7zip` | 7-Zip 25.01 LZMA2 compression of 12 MiB of Silesia, then a test pass |
| `sqlite` | SQLite 3.46.1 `speedtest1 --memdb --size 160` (single-threaded) |
| `avx` | x264 0.164 encoding 300 CIF frames on its AVX2 paths |
| `scimark` | SciMark 2.0's five kernels (FFT, SOR, Monte Carlo, sparse matrix multiply, LU), each for at least 2 s, in Mflops |

Bench cases `guest-build` to `guest-scimark` (at 4 vCPUs with `TESTKIT_BENCH_VCPUS=4`); Apple M4; natemu d56894a0
(November 30, 2026, one boot's first run), except the rows named in [Setup](#setup).
QEMU 11.1.2 on the same M4, November 14, 2026, the median of 3 boots' first runs
(`tools/bench/run.py`, the script the bench cases run, before they existed); `cray-strict` and SciMark November 21-22,
2026, one boot's first run (cases `guest-cray-strict-qemu` and `guest-scimark-qemu`, 1 vCPU). Seconds, lower is better:

| Program | natemu, 1 vCPU | QEMU, 1 vCPU | speed-up | natemu, 4 vCPUs | QEMU, 4 vCPUs | speed-up |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `build` | 6.380 | 29.34 | 4.6× | 3.136 | 12.35 | 3.9× |
| `zstd` | 2.601 | 29.78 | 11.4× | 1.253 | 11.09 | 8.9× |
| `hackbench` | 8.210 | 16.34 | 2.0× | 2.549 | 5.39 | 2.1× |
| `locks` | 3.555 | 11.08 | 3.1× | 5.881 | 27.55 | 4.7× |
| `luajit` | 2.931 | 18.38 | 6.3× | 0.992 | 5.32 | 5.4× |
| `luajit-interp` | 3.620 | 30.34 | 8.4× | 1.022 | 9.05 | 8.9× |
| `mem` | 6.146 | 16.64 | 2.7× | 2.181 | 4.99 | 2.3× |
| `cray` | 3.077 | 130.35 | 42.4× | 1.028 | 42.14 | 41.0× |
| `cray-strict` | 3.329 | 132.40 | 39.8× | 1.026 | not run | |
| `7zip` | 3.635 | 20.80 | 5.7× | 1.545 | 6.44 | 4.2× |
| `sqlite` | 3.832 | 22.82 | 6.0× | 3.760 | 22.76 | 6.1× |
| `avx` | 7.695 | 45.12 | 5.9× | 2.957 | 16.56 | 5.6× |

SciMark (`guest-scimark`, 1 vCPU) times its own kernels, each for at least 2 s, so its result is the Mflops it prints,
not its run time: higher is better, per kernel one boot's first run, as QEMU's; real x86's is the same binary on the
Ryzen (November 20-21, 2026):

| SciMark, 64-bit | FFT | SOR | Monte Carlo | sparse | LU |
| --- | ---: | ---: | ---: | ---: | ---: |
| natemu | 1089 | 4240 | 870 | 3268 | 6883 |
| QEMU | 167 | 293 | 80 | 322 | 458 |
| speed-up | 6.5× | 14.5× | 10.9× | 10.1× | 15.0× |
| real x86 | 4213 | 2877 | 983 | 5499 | 11639 |

FFT varies widely from run to run: the second run in the same boot read 1417 Mflops, so a single FFT number says little.

The gap is largest for floating-point and vector code (`cray`, `zstd`, `luajit-interp`), which
natemu runs as native ARM64 instructions. It is smallest where the guest kernel does most of the
work (`hackbench`, `mem`): context switches, page faults and system calls still cost natemu a trip
through its in-VM runtime. `sqlite` is single-threaded, so it does not speed up with more vCPUs.
`locks` slows down with more vCPUs on both emulators, as it does on real hardware: it measures
lock hand-off between cores. The unified code store ([the plan](../restructure/kde-desktop-plan.md)) moved `build`, at 1
and at 4 vCPUs. `sqlite` moved when natemu began compiling SSE4.2's string comparisons (`PCMPISTRI` and its kin) inline
instead of calling a helper for each.

## 32-bit programs

Some of the same programs built as 32-bit code (i686), the way Debian builds its i386 packages, with x87 floating point
unless the case says SSE2, run by the same 64-bit kernel at 1 vCPU:

| Program | What it runs |
| --- | --- |
| `hackbench32` | `hackbench`, making its system calls through the kernel's 32-bit vDSO (SYSENTER) |
| `hackbench32-int80` | the same, booted with `vdso32=0`, so every system call is an INT 0x80, as in Go's 386 runtime |
| `sqlite32` | speedtest1, as `sqlite` |
| `startup32` | speedtest1 at `--size 5` run 40 times, one process each: mostly program start |
| `cray32`, `cray32-strict`, `cray32-sse2` | c-ray built as `cray` and as `cray-strict` (x87), and for SSE2; `-small`: the scene at 320×240, 1/16 of the pixels |
| `scimark32`, `scimark32-sse2` | SciMark, the x87 and the SSE2 build |

Bench cases `guest-hackbench32` to `guest-scimark32-sse2`; Apple M4; natemu d56894a0 (November 30, 2026, one boot's
first run), except the rows named in [Setup](#setup). QEMU 11.1.2 on the same M4 (the cases with `-qemu`),
November 21-22, 2026, one boot's first run,
the small c-ray scenes only. Real x86: the same binary on the Ryzen, November 20-21, 2026, where measured:

| Program | natemu | QEMU | speed-up | real x86 |
| --- | ---: | ---: | ---: | ---: |
| `hackbench32` | 9.277 | 17.79 | 1.9× | |
| `hackbench32-int80` | 19.527 | 24.48 | 1.25× | |
| `sqlite32` | 5.608 | 33.70 | 6.0× | |
| `startup32` | 5.049 | 29.15 | 5.8× | |
| `cray32-small` | 0.669 | 80.92 | 121× | 0.58 |
| `cray32-strict-small` | 0.578 | 86.50 | 150× | 0.61 |
| `cray32-sse2-small` | 0.315 | 10.27 | 32.6× | 0.25 |
| `cray32` | 9.131 | not run | | 9.19 |
| `cray32-strict` | 8.744 | not run | | 9.63 |
| `cray32-sse2` | 3.920 | not run | | 3.91 |

QEMU runs x87 code in software, which is why the x87 rows are so large; they say more about QEMU than about natemu.
[`hackbench32-int80`](#why-int-0x80-costs-more) still takes about twice as long as the SYSENTER workload.

SciMark, as for 64-bit code (Mflops, higher is better; per kernel one boot's first run, as QEMU's; real x86 the same
binaries on the Ryzen, November 20-21, 2026):

| SciMark, 32-bit | FFT | SOR | Monte Carlo | sparse | LU |
| --- | ---: | ---: | ---: | ---: | ---: |
| x87: natemu | 903 | 1722 | 293 | 1195 | 1946 |
| x87: QEMU | 10.9 | 30.6 | 15.9 | 26.2 | 21.6 |
| x87: speed-up | 83× | 56× | 18× | 46× | 90× |
| x87: real x86 | 1869 | 1226 | 852 | 4378 | 4571 |
| SSE2: natemu | 2621 | 4170 | 260 | 3086 | 6773 |
| SSE2: QEMU | 149 | 312 | 33 | 297 | 434 |
| SSE2: speed-up | 18× | 13× | 7.9× | 10× | 16× |
| SSE2: real x86 | 4098 | 2887 | 796 | 5541 | 10276 |

### Why INT 0x80 costs more

Profile experiment on the Mac mini M4, one vCPU, December 13, 2026, [build `7713c98d0e83`](#setup),
before the x2APIC dispatch and supervisor translation changes.
`guest-hackbench32-profile` and `guest-hackbench32-int80-profile` run the same binary. The latter boots
with `vdso32=0`. The table gives exclusive busy seconds in the first pass. Differences use unrounded
values. Use the uninstrumented rows above for elapsed time.

| Phase | SYSENTER path | INT 0x80 path | Extra seconds |
| --- | ---: | ---: | ---: |
| Interrupt delivery | 0.003 | 7.142 | 7.139 |
| System instructions excluding delivery | 0.712 | 7.082 | 6.370 |
| Link | 1.467 | 4.299 | 2.832 |
| Lookup, misses and revalidation | 0.614 | 3.638 | 3.024 |
| Guest including exception gate | 5.055 | 6.899 | 1.844 |
| Entry including frame copies | 1.544 | 2.258 | 0.714 |
| **Total including smaller phases** | **9.539** | **31.521** | **21.981** |

Delivery and system instructions accounted for about 61.5% of the gap in both passes.
The whole-boot instruction timers averaged 451 ns for INT and 398 ns for IRET, compared with
15 ns for SYSENTER and 23 ns for SYSRET. The INT timer includes delivery, so adding it to the
table would double count that work.

INT and IRET already qualify for `sys_fast`. On the common path, [delivery](../../crates/runtime/src/execution/delivery.rs)
reads the interrupt gate, kernel code descriptor and kernel stack pointer, then writes a 40-byte
frame. [IRET](../../crates/runtime/src/execution/segments.rs) reads the frame and both user descriptors.

**Where the time goes within a call.** A separate experiment repeated both profile cases on the
same M4 on December 13, 2026, with the later `2ba7f6c932aa` runtime from [setup](#setup) and
temporary counters. Timing [`paging::walk` in `segments::pages`](../../crates/runtime/src/execution/segments.rs)
by call order on the common single-page path gave about **412–413 ns** for seven walks per
round trip. The four INT walks took about 62, 56, 55 and 55 ns respectively. The three IRET
walks took about 67, 62 and 55 ns. These estimates subtract the mean time of adjacent counter
reads (9 ns) per walk. The return sample includes other kernel IRETs (under 0.1% of returns).
The walks are already inside the instruction timers.

The pinned kernel's `do_int80_emulation` checks the local APIC in-service bit for vector 0x80.
Counting successful [x2APIC reads](../../crates/runtime/src/execution/lapic.rs) of MSR `0x814`
gave exactly as many as user INT 0x80 calls in both passes (16,003,464 and 16,001,067).
The read alone was near the timer floor. The entire interval in the resident containing that
read averaged **454 ns** in each pass, from leaving the guest timing bucket to resuming it.
Over 99.99% entered via a link exit. This interval includes dispatch and resumption and
excludes the guest-charged exception gate. It overlaps the phase table.

The current runtime uses [fast dispatch](../design/translation.md) for all eight x2APIC in-service
registers and [reuses supervisor translations](../design/memory.md#shadow-paging) on interrupt entry
and return. Linux still reads the current APIC state, and every gate, descriptor and frame is read
from guest memory. The uninstrumented `guest-hackbench32-int80` boot executed 32,004,534 INTs and
32,004,710 RDMSRs, the same counts as the `2ba7f6c932aa` control.

## Whole-system workloads

### Debian cloud image: package installs and a build (io5)

The stock Debian 13 nocloud image (20260914-2601), unchanged, with 4 vCPUs, 8 GiB, a disk, the
network and `mitigations=off`. The first boot installs packages with apt, grows the root filesystem,
then configures, builds (`make -j4`) and tests CPython 3.13. While the build runs, one loop downloads
the Linux source from kernel.org and another writes, drops from cache and re-reads 2 GiB of data.

Apple M4; natemu's main branch as of November 14, 2026; QEMU the same day; one run each (`tests/io/run_io5.py`, before
the bench cases existed):

| | Time |
| --- | ---: |
| natemu | 522 s |
| QEMU | 901 s |

The download and disk loops run for as long as the build does, so their share of the work is not
identical between the two emulators.

### 32-bit (i386) CPython build

The same CPython 3.13 source as the workload above, configured and built (`make -j4`) first by the 64-bit
Debian userland and then by a Debian i386 userland in a chroot, in one boot of the cloud image (bench case `io5-solo32`,
4 vCPUs, 8 GiB). Apple M4; natemu d56894a0; November 30, 2026; one run. QEMU: case `io5-solo32-qemu`
on the same M4, one run, November 21-22, 2026. Real x86: case `io5-solo32-reference`, the same disk and kernel under KVM
on the Ryzen, November 21-22, 2026 (three runs within 0.3 s). Seconds:

| | i386 configure | i386 make | 64-bit configure | 64-bit make |
| --- | ---: | ---: | ---: | ---: |
| natemu | 45.0 | 94.1 | 38.8 | 81.5 |
| QEMU 11.1.2 TCG | 110.9 | 464.0 | 94.9 | 357.6 |
| speed-up | 2.5× | 4.9× | 2.4× | 4.4× |
| real x86-64, Ryzen 7 8845HS | 17.5 | 38.2 | 13.3 | 33.0 |

The unified code store ([the plan](../restructure/kde-desktop-plan.md)) moved these times. The i386 steps come this close to the
64-bit ones because natemu reuses translated 32-bit code across processes and addresses, shares it between processes,
and walks only current blocks on a page fault ([32-bit reuse](../restructure/m2-reuse32-findings.md),
[sharing](../restructure/m2-pic32-findings.md), [page-fault chains](../restructure/m2-pfchain-findings.md)).

### Firmware boot of the Debian cloud image (UEFI)

The Debian 13 cloud image booted as a PC boots it: the stock OVMF firmware (edk2-stable202608, its DEBUG build) from the
reset vector, its boot manager, the image's own shim and GRUB, then Linux and systemd to the login prompt, 2 GiB, the
serial console only, one virtio disk. The guest's kernel command line is the image's own (no `mitigations=off`): natemu's
guest runs without PTI, which natemu's speculation barriers make unneeded ([mitigations](#cpu-vulnerability-mitigations)),
while QEMU's CPU model makes its guest turn PTI on. GRUB waits about 5.4 s at its menu on both. Bench cases
`fw-boot-natemu` (cold: no translation cache; warm: a cache filled by one untimed boot) and `fw-boot-qemu-modern`
(QEMU 11.1.2 TCG, machine `pc`, the disk modern-only as natemu's); Apple M4; natemu c081f2f7; December 2, 2026; one boot
each; seconds from launch:

| | natemu 1 vCPU cold | warm | natemu 4 vCPUs cold | warm | QEMU 1 vCPU | QEMU 4 vCPUs |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| boot manager starts the disk (`BdsDxe: loading Boot`) | 0.78 | 0.77 | 0.92 | 0.93 | 0.78 | 0.79 |
| Linux's first line | 7.42 | 7.38 | 7.53 | 7.54 | 9.70 | 9.86 |
| login prompt | 17.82 | 17.49 | 15.22 | 15.17 | 38.63 | 25.80 |

## 32-bit code: FS and GS accesses, and switching modes

Two small timing programs for the parts of 32-bit support that no stock program above exercises. Neither boots Linux:
the framework's test driver starts a few hundred bytes of x86 code directly in a natemu VM with 1 vCPU, and checks the
program's final memory before it records a time. Neither runs on natemu builds before checkpoint C of the 32-bit work
(they fault), so there are no older natemu numbers, and QEMU has not been measured on them.

**FS and GS accesses** (bench case `compat-tls-natemu`). 32-bit programs reach their thread's private data through the
FS or GS segment register. Linux gives that segment a base address and the full 4 GiB limit; Windows gives its FS
segment a 4 KiB limit, so every access through it must be checked against the limit. A warmed 32-bit loop reads and
writes the same eight words through each kind of segment in turn:

- **flat DS:** the ordinary data segment, base 0, nothing to add or check: the baseline.
- **FS, 4 GiB limit:** the shape Linux uses for thread data. natemu adds the base and compiles no check.
- **FS or GS, 4 KiB limit:** every instruction's operand is checked against the limit inside the translated code.

The dword loop is a load and a store per word; the mixed loop is five other instruction forms per word (increment and
add to memory, compare with a constant, a byte load, an SSE load). Each is timed by the guest's clock over 800,000
accesses (2,000,000 for the mixed loop), the median of 3 samples. The loop's accesses overlap in the processor, so these
are averages per access, not the time one access takes.

Bench case `compat-tls-natemu`; Apple M4; natemu d56894a0; November 30, 2026. Nanoseconds per access, lower is better:

| Loop | flat DS | FS, 4 GiB limit | FS, 4 KiB limit | GS, 4 KiB limit |
| --- | ---: | ---: | ---: | ---: |
| dword load and store | 0.171 | 0.180 | 0.540 | 0.540 |
| mixed forms | 0.217 | 0.246 | 0.625 | not run |

Checking the limit costs about 0.4 ns per access. Through Linux's 4 GiB FS, which compiles to the same
code as on main (no check, the base added from the loaded segment), the dword loop is level with flat DS and the mixed
loop about 13% slower, beyond the samples' spread: that is the base addition, not the limit check. A read-only or expand-down FS or GS segment (no known program uses one) is
checked by natemu's in-VM runtime on every access instead, which is far slower; [the checkpoint C
findings](../restructure/m2-checkpoint-c-findings.md#performance) say by how much.

**Switching between 32-bit and 64-bit code** (bench case `mixed-far-natemu`). One process loops between 64-bit and
32-bit code, as Windows' 32-bit layer does to make system calls. Each iteration makes four far transfers (a far CALL
from 64-bit into 32-bit code, one from there back into 64-bit code, and the two far RETs) and runs a dozen ordinary
instructions. It is timed on the host as the difference between 1 and 2 million iterations, so start-up and translation
drop out; the median of 3 such pairs.

Bench case `mixed-far-natemu`; Apple M4; natemu d56894a0; November 30, 2026:

| | Time |
| --- | ---: |
| One iteration (4 far transfers) | 1,760 ns |
| Per far transfer, at most | about 440 ns |

The three pairs read 1,754 to 1,765 ns per iteration.

## Paper (Minecraft server) start

A Paper 26.3 server (build 257) on OpenJDK 25 starts in the stock Debian 13 cloud image: the JVM interprets, then
compiles Java with its JIT while the server loads, so natemu translates a stream of freshly written guest code. 4 vCPUs,
2 GiB, a fixed 1 GiB Java heap, PTI off (`--speculation-barriers`), natemu's translation cache off. An untimed setup boot installs the pinned
packages and generates a world with a fixed seed; then 3 boots, each with the network cut and two timed starts. Before
each start the server folder is restored from a copy of the setup's and the page cache dropped, so every start loads
the same files. A start is timed from `java -jar` to Paper's "Done" line, after which the server is killed. The guest
has no internet at any point it is measured, and Paper needs none: its launcher finds Mojang's server jar already in
place. `tests/bench/run_paper.py` describes the case in full.

Bench case `guest-paper`; Apple M4; natemu d56894a0; November 30, 2026; seconds, the median of 3 boots:

| Start in the boot | Time | The 3 boots | Paper's own "Done" | The 3 boots |
| --- | ---: | ---: | ---: | ---: |
| first | 19.55 | 19.39–19.75 | 17.58 | 17.41, 17.58, 17.77 |
| second | 19.64 | 19.57–19.74 | 18.05 | 18.00, 18.05, 18.16 |

The unified code store ([the plan](../restructure/kde-desktop-plan.md)) moved these times.

## Display

The Bochs display (`[display] device = "bochs"`): the guest's `bochs` DRM driver sets the 1024 x 768 mode, and
`kms_pattern bench` (`tests/devices/kms_pattern.c`) copies 1 GiB of full frames into the framebuffer through the dumb
buffer's own mapping, then the same amount into a buffer in guest RAM. The framebuffer is mapped device memory, so the
guest writes it natively: it runs at about the speed of RAM. Then the program holds the pattern on the screen, and under
natemu the runner takes 100 PNG snapshots of it through the control socket (`snapshot`, timed as a client sees it: the
copy, the PNG, the base64 JSON line and the client's decoding). The control group is QEMU's `bochs-display` on the same
Mac (TCG), the same guest and program. 1 vCPU, 2 GiB, one run each (`tests/devices/run_display.py bench`).

Bench cases `display-fill` and `display-fill-qemu`; Apple M4; natemu d56894a0, November 30, 2026; QEMU November 24,
2026, with natemu 45bdaa88's run:

| | natemu | QEMU |
| --- | ---: | ---: |
| 1 GiB into the framebuffer | 0.028 s (35.4 GiB/s) | 0.301 s (3.3 GiB/s) |
| 1 GiB into guest RAM | 0.026 s (39.0 GiB/s) | 0.289 s (3.5 GiB/s) |
| framebuffer / RAM | 1.10 | 1.04 |
| a 1024 x 768 snapshot | 4.5 ms | |

The pattern's PNG is 27 KB; a busier picture compresses less and takes longer to encode.

## OpenGL on the CPU (llvmpipe)

glmark2 2023.01, a widely used OpenGL benchmark, drawn by Mesa 25.0.7's llvmpipe: OpenGL rendered entirely by the CPU,
the way a Linux desktop draws when it has no graphics card (a GNOME desktop on natemu's display does). llvmpipe turns
each shader into x86 vector code with LLVM and spreads the frame over the vCPUs. glmark2 draws off-screen at 800 x 600
under Xvfb (an X server without a screen), ten of its scenes for 5 seconds each, and reports each scene's frames per
second and a score, the mean of the scenes' FPS. By default llvmpipe uses AVX2 (256-bit vectors; it fetches texture
pixels with AVX2's gather instructions); the SSE4.1 columns hold it to SSE4.1 (`GALLIUM_OVERRIDE_CPU_CAPS=sse4.1`,
128-bit vectors, no gathers). The guest checks llvmpipe's vector width each boot, and the first boot also runs glmark2's
own check of the pictures (`--validate`), which passes on every scene that has one.

Bench cases `glmark2-natemu` and `glmark2-natemu-sse41` (4 vCPUs, 4 GiB, translation cache off); Apple M4; natemu
d56894a0; November 30, 2026. QEMU 11.1.2 on the same M4 (TCG, the CPU model of the other guest benchmarks): cases
`glmark2-qemu` and `glmark2-qemu-sse41`, November 25, 2026. Real x86: cases `glmark2-kvm` and `glmark2-kvm-sse41`, the same
kernel and pinned Debian userland recipe under KVM on the Ryzen with the same CPU model, November 25, 2026.
Score (mean FPS of the ten scenes), higher is better, the median of 5 boots:

| | natemu, AVX2 | natemu, SSE4.1 | QEMU, AVX2 | QEMU, SSE4.1 | real x86, AVX2 | real x86, SSE4.1 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| **score** | **541** | **843** | **38** | **37** | **1109** | **931** |
| the 5 boots | 536 to 549 | 839 to 851 | 33 to 42 | 36 to 40 | 1104 to 1117 | 925 to 947 |

natemu is **14×** as fast as QEMU on AVX2 and **23×** on SSE4.1.

Real x86 gains 19% from AVX2; natemu runs each 256-bit AVX2 operation as two 128-bit halves, so AVX2 brings it little
here (it scores lower than its own SSE4.1 run), and its gathers, now run inside the translated code, are still a load
per element.

## Web browsing (Speedometer 3.1)

Speedometer 3.1, the browser benchmark that the WebKit, Chromium and Firefox engine teams maintain together, in Firefox
ESR 140 without a screen (headless). Speedometer drives 20 small web apps the way a user would (adding and completing
to-do items in the same app written with React, Angular, Vue, jQuery and others, laying out news pages, typing into code
and rich-text editors, drawing charts) and times each; an iteration's score is 1000 divided by the geometric mean of its
20 suites' times in milliseconds, higher is better. The guest is Debian 13 with Firefox, Speedometer's files and a small
web server that serves them from inside the guest, which has no outside network: a results hook in the page sends the numbers to
that server, which prints them on the console. Firefox starts with a fresh profile each boot, so every boot loads and
translates the browser from nothing. Each boot runs Speedometer's 20 suites 5 times (`iterationCount=5`); its score is
the mean of the 5 iterations' scores.

Bench case `speedometer-natemu` (Firefox ESR 140 headless, 4 vCPUs, 4 GiB, translation cache off); Apple M4; natemu `ce945856`;
December 4, 2026 (one 3-boot run; median score and range). QEMU 11.1.2 on the same M4 (TCG, the CPU model of the other guest benchmarks): case `speedometer-qemu`,
November 25, 2026. Real x86: case `speedometer-kvm`, the same kernel and guest under KVM on the Ryzen with the same CPU
model, November 25, 2026:

| | Speedometer score (Firefox ESR) | the 3 boots |
| --- | ---: | ---: |
| natemu | **3.85** | 3.84 to 3.89 |
| QEMU | **1.43** | 1.39 to 1.45 |
| real x86 | **16.1** | 16.1 to 16.2 |

natemu is **2.7×** as fast as QEMU here (the real x86 control on the Ryzen is shown for reference, not as a cross-machine
ratio; natemu's 20-suite geometric mean time is 263.2 ms). PCID, the hashed dispatcher index, and the December 4
dispatch/shadow-abort/in-process `fexc` batch ([web-perf-directions-2026-12.md](../work/web-perf-directions-2026-12.md))
moved this score.

**Chromium (on-screen in KDE Plasma):** Speedometer 3.1 also runs in Chromium at the end of the desktop session below
(bench case `desktop-kde-browser`: 4 vCPUs, 8 GiB, KDE Plasma on Wayland over `bochs` DRM and Mesa `llvmpipe`,
translation cache off, 5 iterations; Apple M4, natemu `ce945856`, December 4, 2026; median across four runs `5.21`,
range `5.15 to 5.29`, and `5.29 ± 1.2` in the single run recorded in [Desktop experience](#desktop-experience); no QEMU
desktop control has been measured yet).

**With the translation cache warm** (bench case `speedometer-natemu-warm`, the same M4, natemu d56894a0,
November 30, 2026): natemu keeps its translated code on disk across boots, as a desktop keeps it across sessions. One
untimed boot fills the cache, then 3 timed boots reuse it. The score is **3.44** (3.40 to 3.45; geometric mean 294.8 ms),
matching cold. The unified code store ([the plan](../restructure/kde-desktop-plan.md)) moved the warm score.
The disk cache no longer looks up or stores code on pages the guest writes at run time (such as what Firefox's JavaScript
compiler writes), and an answer cached for one address is moved to the address that asks for it; the debug tier's
`speedometer-profile-warm` shows where the warm boots' time goes.

A browser runs JavaScript compiled by its own JIT, in several processes per vCPU, so natemu translates a stream of
freshly written code and switches address spaces often; its lead over QEMU is far smaller here than on the compiled
programs above. The debug tier's `speedometer-profile` ([testing](testing.md#the-debug-tier)) shows where natemu's
time goes in this workload.

## Desktop experience

A Debian 13 KDE Plasma desktop session on natemu's `bochs` display (`1920 x 1080`), timed with natemu's ordinary
resident (no request log), 4 vCPUs, 8 GiB, `--speculation-barriers` and natemu's translation cache off (`desktop-kde`
and `desktop-kde-browser` in `tests/bench/family.toml`). Each starts an application cold, closes it and starts it a
second time in the same boot; `desktop-kde-browser` ends with Speedometer 3.1 in Chromium (5 iterations).

Bench cases `desktop-kde` (natemu d56894a0, November 30, 2026) and `desktop-kde-browser` (natemu `ce945856`,
December 4, 2026); Apple M4; one run each (no QEMU desktop control has been measured yet):

| Phase or application | Metric | `desktop-kde` | `desktop-kde-browser` |
| --- | --- | ---: | ---: |
| Session start | `idle_desktop`, s | 22.6 | 19.2 |
| Konsole | 1st start, s | 1.030 | |
| | 2nd start, s | 0.554 | |
| Dolphin | 1st start, s | 0.921 | |
| | 2nd start, s | 0.601 | |
| Chromium | 1st start, s | | 6.259 |
| | 2nd start, s | | 2.352 |
| Firefox ESR | 1st start, s | | 7.175 |
| | 2nd start, s | | 1.768 |

Chromium's Speedometer 3.1 score from the end of `desktop-kde-browser` (`5.29`, median **`5.21`** over 4 runs) is
reported with Firefox in [Web browsing (Speedometer 3.1)](#web-browsing-speedometer-31). The unified code store ([the
plan](../restructure/kde-desktop-plan.md)), PCID, the hashed dispatcher index, and the December 4 dispatch/shadow-abort/in-process
`fexc` batch moved session start, application starts, and Speedometer. UI frame rates stay in the diagnostic record until a presentation counter replaces today's display
notifications, which are capped at one per 50 ms.

## Context switches

The pipe test passes one four-byte token. A hop is one write and the matching read. A lap takes one hop per worker.
One task reads its own write, two threads share an address space, and each process has its own.
A separate loop calls `getpid` through the syscall interface. Each loop warms up for 64 iterations or laps.
Fork, thread creation and teardown are outside the timer. [Reproduction and counter definitions](testing.md#benchmarks).

Bench cases `guest-switch`, `guest-switch-pti` and `guest-switch-qemu`, Mac mini M4, macOS 26.6.2,
natemu `0ccb77bb` with the [switch runtime changes](#setup) (default fexc), December 13, 2026.
QEMU TCG 11.1.2 was measured December 12 on the same M4.
Microseconds per syscall or hop, mean of two timed loops in one boot. Debian 6.12.107, 2 GiB,
`nokaslr`, default mitigations with explicit `pti=off` or `pti=on` verified in the guest.
Each loop has 65,536 hops or 524,288 syscalls with PTI off, 16,384 hops or 32,768 syscalls with it on.
Column numbers give the vCPU count. QEMU uses the suite's CPU model without PCID, so the control
measures the two systems as configured.

| Loop | PTI off, 1 | Off, 4 | PTI on, 1 | On, 4 | QEMU off, 1 | QEMU off, 4 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `getpid` | 0.468 | 0.470 | 12.128 | 13.056 | 0.365 | 0.411 |
| Pipe, one task | 1.724 | 1.723 | 57.160 | 59.041 | 2.730 | 2.785 |
| 2 threads | 4.557 | 8.766 | 108.137 | 114.470 | 6.695 | 16.821 |
| 2 processes | 7.634 | 8.340 | 119.945 | 113.790 | 24.066 | 16.671 |
| 4 processes | 8.173 | 16.087 | 148.334 | 113.368 | 28.220 | 17.421 |
| 8 processes | 12.213 | 20.017 | 155.952 | 137.442 | 28.600 | 35.500 |
| 16 processes | 12.086 | 20.910 | 157.534 | 138.379 | 28.441 | 37.706 |
| 64 processes | 11.830 | 23.620 | 161.460 | 141.035 | 29.075 | 38.011 |

Bench case `guest-switch-reference`, Ryzen 7 8845HS, KVM, December 12, 2026. Same guest image
and timing method, PTI off, µs per syscall or hop. This is a separate x86 reference.

| Loop | 1 vCPU | 4 vCPUs |
| --- | ---: | ---: |
| `getpid` | 0.042 | 0.041 |
| Pipe, one task | 0.217 | 0.218 |
| 2 threads | 0.737 | 12.356 |
| 2 processes | 0.845 | 12.357 |
| 4 processes | 1.062 | 13.097 |
| 8 processes | 1.073 | 13.237 |
| 16 processes | 1.083 | 13.264 |
| 64 processes | 1.179 | 13.563 |

### Where the time goes

The `guest-switch-profile` and `guest-switch-pti-profile` experiments use the perf resident with the
same M4, runtime changes, dates and guest. Each entry below averages the two loops on **one vCPU**.
A switch-out counts a worker leaving the CPU. A runtime entry counts a transfer from generated code
to the resident. Shadow walks are inside those entries. A CR3 load changes or reloads guest page tables.

Counts and busy µs per syscall or hop, rounded to two decimals. The first four numeric columns count
events. The remaining columns show time. System and entry combine `system`, `enter` and `enter_copy`.
Busy includes all buckets except `halted`, including small buckets omitted here. Guest includes the
exception gate. At one vCPU the pairs and rings recorded 1.000–1.003 switch-outs per hop in the timing
runs. The single-task loops recorded less than 0.001 per operation.

| Loop | PTI | CR3 | Entries | Misses | Walks | Guest | Link | System and entry | TLB | Miss + lookup | Abort + shadow | Busy |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `getpid` | off | 0.00 | 2.00 | 0.00 | 0.00 | 0.22 | 0.08 | 0.13 | 0.00 | 0.02 | 0.00 | 0.46 |
| Pipe, one task | off | 0.00 | 4.00 | 0.00 | 0.00 | 0.87 | 0.24 | 0.38 | 0.00 | 0.06 | 0.00 | 1.55 |
| 2 threads | off | 0.00 | 14.01 | 0.00 | 0.00 | 2.27 | 0.65 | 1.47 | 0.00 | 0.21 | 0.00 | 4.68 |
| 2 processes | off | 1.00 | 15.01 | 0.00 | 0.00 | 3.53 | 0.87 | 1.90 | 1.04 | 0.42 | 0.00 | 7.77 |
| 4 processes | off | 1.00 | 15.02 | 0.00 | 0.00 | 4.02 | 0.90 | 1.77 | 1.06 | 0.43 | 0.00 | 8.19 |
| 8 processes | off | 1.00 | 23.02 | 3.00 | 5.00 | 5.20 | 0.99 | 1.80 | 0.91 | 0.91 | 2.88 | 12.87 |
| 16 processes | off | 1.00 | 23.02 | 3.00 | 5.00 | 5.16 | 0.97 | 1.79 | 0.90 | 0.88 | 2.82 | 12.71 |
| 64 processes | off | 1.00 | 23.02 | 3.00 | 5.00 | 5.16 | 0.96 | 1.74 | 0.90 | 0.87 | 2.77 | 12.58 |
| `getpid` | on | 2.00 | 36.31 | 19.63 | 10.65 | 4.73 | 0.55 | 0.56 | 2.18 | 2.62 | 2.21 | 12.91 |
| Pipe, one task | on | 4.01 | 198.04 | 131.20 | 54.76 | 24.47 | 1.24 | 1.19 | 5.40 | 16.41 | 11.02 | 59.95 |
| 2 threads | on | 4.01 | 404.24 | 299.87 | 82.22 | 45.55 | 2.39 | 2.31 | 6.10 | 37.33 | 16.60 | 110.53 |
| 2 processes | on | 5.01 | 432.31 | 306.27 | 102.87 | 49.25 | 2.68 | 2.38 | 7.38 | 38.53 | 21.96 | 122.49 |
| 4 processes | on | 5.01 | 550.70 | 398.31 | 129.16 | 61.28 | 2.70 | 2.39 | 8.00 | 49.43 | 28.43 | 152.61 |
| 8 processes | on | 5.01 | 564.59 | 406.94 | 134.42 | 62.78 | 2.76 | 2.37 | 7.95 | 50.84 | 33.33 | 160.74 |
| 16 processes | on | 5.01 | 573.58 | 415.36 | 134.98 | 64.19 | 2.81 | 2.42 | 8.00 | 52.36 | 33.67 | 164.16 |
| 64 processes | on | 5.02 | 588.10 | 424.79 | 140.04 | 65.79 | 2.80 | 2.42 | 8.11 | 53.37 | 34.65 | 167.86 |

- **Shared cost.** A single task reading its own write makes four runtime entries. Passing the token
  between threads makes 14. Link, system and entry together take 2.12 of the 4.68 busy µs per thread hop.
- **Changing address spaces.** The profiled process pair spends 3.09 µs more per hop than the threads.
  It loads CR3 once per hop and spends 1.04 µs in TLB handling. Guest execution and dispatch also take
  longer, so the full difference cannot be attributed to the CR3 write.
- **Larger rings.** Moving from four to eight processes adds three dispatcher misses and five shadow
  walks per hop. Abort and shadow handling take 2.88 µs in the eight-process ring.
- **PTI.** Each pipe syscall switches page tables on entry and return. Even one task reading its
  own write goes from 4 to 198 runtime entries. The two-process hop adds 114.72 µs of busy time.
  Direct TLB handling explains 6.34 µs (5.5%). Misses and lookups add 38.11 µs, aborts and shadow
  walks 21.96 µs, and guest execution including the exception gate 45.72 µs. The profile cannot
  separate the gate from guest work or hardware TLB refills.

**Why PTI loses so much work.** Of the 417 extra runtime entries per process hop, about 306 are
dispatcher misses and 103 are aborts requiring shadow walks. A NOFLUSH load can restore a
[PCID slot](../design/memory.md#pcid-and-invpcid-on-arm-asids) while still losing non-global
kernel mappings in the shared supervisor half and non-global dispatcher entries.
[`Space::switch`](../../crates/abi/src/shadow.rs) removes the listed mappings and invalidates
the vCPU's three Arm ASIDs. [`cache::tlb(false)`](../../crates/runtime/src/cache.rs) clears
listed non-global L1 entries. A distinct ASID per slot alone would leave both software costs.
Before changing retention, measure how many discarded entries return with the same virtual
address, frame and permissions under a still-valid PCID. Miss counts alone cannot predict the gain.

With **four vCPUs** and PTI off, both pairs had about one switch-out, 24 runtime entries and fewer
than 0.001 CR3 loads per hop. Linux chooses worker placement. Workers can wake on different vCPUs
that retain their address spaces. For 4, 8 and 16 processes the CR3 counts rose to 0.371, 0.884 and
1.000 per hop. At 64 processes there were about 4.7 shadow walks per hop. With PTI on, both pairs saw
about four CR3 loads per hop. Busy time sums over vCPUs and can exceed elapsed time.

**Repeatability.** An independent M4 run of `guest-switch` at one vCPU measured 4.50 µs for two
threads, 7.50 µs for two processes, 7.99 µs for four and 12.22 µs for eight. At one vCPU the profiled
loops took between 10.3% less and 6.3% more time than the corresponding uninstrumented loops.
Use the uninstrumented runs for latency and the profiles to locate costs.

**Hackbench.** An independent boot of [`guest-hackbench`](#64-bit-programs) measured 8.736 s at one
vCPU and 2.781 s at four. In `guest-hackbench-profile` on the same build and M4 with `mitigations=off`, the first pass
at one vCPU recorded 32.35 million link entries and 30,565 CR3 loads. Guest execution took 54.2%
of busy time, enter 17.9%, link 14.9%, system 7.1%, lookup 4.0% and TLB handling 0.32%.
At four vCPUs the first pass had 34.22 million link entries and 171,889 CR3 loads, with 1.60% of
busy time in TLB handling. A repeat at four vCPUs recorded 70,302 CR3 loads. Worker placement varies
between boots. The process rings exercise address-space switching much more often.

### Which instructions cause the handoff entries?

In `guest-switch-profile` on one vCPU with PTI off, a warm thread hop uses 14 link entries and
28 lookup phases. A process hop uses 15 and 30. The table explains the rounded totals using the
[resident paths](../design/translation.md) and instruction identities from a separate trace of
`0ccb77bb` on the same M4, December 12, 2026. The profile measures the totals. The grouping below
assumes the same guest instruction sequence as the trace.

| Instruction group | Link entries | Lookup phases | Full system transactions |
| --- | ---: | ---: | ---: |
| Two `SYSCALL` and two `SYSRET` | 4 | 8 | 4 |
| Read the ES, DS, FS and GS selectors | 4 | 8 | 0 |
| `RDFSBASE`, `RDGSBASE`, `WRFSBASE`, `WRGSBASE` | 4 | 8 | 0 |
| `XSAVEC` and `XRSTOR` | 2 | 4 | 2 |
| **Thread pair total** | **14** | **28** | **6** |
| Write CR3 (process pair only) | 1 | 2 | 1 |
| **Process pair total** | **15** | **30** | **7** |

Each recurring entry probes the instruction and resolves its continuation. A probe can hit the
decode cache. FS and GS base operations and selector reads run in the register frame. The other
instructions use the checked decode for the system transaction. Both pairs average fewer than
0.02 revalidations per hop. At eight processes the recurring 15 link entries remain, with four
additional lookup phases per hop.

## CPU vulnerability mitigations

The switch diagnostic sets `pti` explicitly and keeps other mitigations at their defaults. Paper start and the KDE
desktop keep the default kernel command line and turn PTI off with `--speculation-barriers`. The remaining Linux
benchmarks above use `mitigations=off`. Without its speculation barriers natemu reports its virtual
CPU as affected by Meltdown, so on a default kernel command line Linux turns on page table isolation (PTI). Since
December 2 the barriers are on by default where the host has FEAT_SB and FEAT_CSV3 (the M4 that measures this page has both);
the rows the [setup](#setup) dates December 2 are measured with them, every other number before that, with the barriers
off unless the case asked for them. The barriers cost page-fault-heavy work a few percent (`mem` about 5% at 1
vCPU, `build` about 3% at 4 vCPUs) and the other cases measured nothing beyond their noise. The cloud-image workload above, on the M4 with an earlier natemu build (November 13, 2026):

| Guest configuration | Time |
| --- | ---: |
| Default command line (PTI on) | 1,656 s |
| Default command line + `--speculation-barriers` (PTI off) | 703 s |
| `mitigations=off` | 705 s |

The PTI run used an earlier version of the test script. On individual programs, Linux's other
mitigations cost about 1% once PTI is off.

PTI's cost on individual programs, bench cases `guest-hackbench-pti`, `guest-build-pti`, `guest-mem-pti` (1 vCPU) and
`speedometer-natemu-pti` (one boot), each with the kernel's default mitigations and `pti=on`, against their
`mitigations=off` twins (Mac mini M4, natemu 1ee9923c, December 1, 2026, one session; seconds of one boot's first run,
Speedometer's score higher is better). natemu presents PCID, so the two page-table copies of each process keep their
translations across the two switches every system call makes
([PCID](../restructure/pcid-stage3.md#ptis-cost-mac-mini-m4-the-same-session)):

| Case | `mitigations=off` | PTI on |
| --- | ---: | ---: |
| `hackbench` | 11.18 s | 561.8 s |
| `build` | 6.36 s | 16.60 s |
| `mem` | 6.53 s | 109.6 s |
| Speedometer 3.1 (score) | 3.55 | 2.04 |

Every system call still pays for refilling natemu's dispatcher and the kernel's own (non-global under PTI) shadows. See
the [README](../../README.md#performance-and-cpu-vulnerability-mitigations) for how to avoid the cost.

## Reproducing

Every `bench`-tier benchmark is a case of the bench family: `tools/natemu-test run --tier bench` runs them all, each
alone on the machine, and `--tier bench -k <case>` narrows by case name (for example `guest-paper`). `desktop-kde` and
`desktop-kde-browser` are in the `debug` tier of `tests/bench/family.toml` and run individually by node ID:

```sh
tools/natemu-test run tests/bench/family.toml::desktop/desktop-kde
tools/natemu-test run tests/bench/family.toml::desktop/desktop-kde-browser
```

The framework builds or downloads everything they need into its cache on first use (the guest initramfs from
`tools/bench/image`, the Debian kernel and cloud image, the Paper jar: pinned in `tests/resources.toml`), so a fresh
clone on any Mac can run them. Results stay per machine: compare numbers only within one machine.
