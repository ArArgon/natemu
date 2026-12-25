# Diagnostic and microbenchmarks

Synthetic microbenchmarks and subsystem diagnostics measured on the same Apple M4 as [benchmarks.md](benchmarks.md).
Each case ran alone on the machine; natemu `f43a2012` (December 20, 2026; EL1 Tier-0 and hot-page Variant C multiblock
promotion on by default, `engine.compile_cache = "off"`).

## Context switches

`getpid` syscall loop and 4-byte pipe-token handoff across 1 task, 2 threads, and 2–64 processes (Debian 6.12.107, 2 GiB,
`nokaslr`, explicit `pti=off` or `pti=on`). Bench cases `guest-switch` and `guest-switch-pti` (Apple M4, natemu
`f43a2012`, December 20, 2026), `guest-switch-qemu` (QEMU 11.1.2, same M4, December 12, 2026), and
`guest-switch-reference` (Ryzen KVM, December 12, 2026). Microseconds per syscall or hop (mean of two timed loops),
lower is better:

| Loop | natemu off 1v | off 4v | natemu PTI 1v | PTI 4v | QEMU off 1v | QEMU off 4v | x86 KVM 1v | x86 KVM 4v |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `getpid` | 0.418 | 0.390 | 13.015 | 12.687 | 0.365 | 0.411 | 0.042 | 0.041 |
| Pipe, 1 task | 1.600 | 1.414 | 59.529 | 59.088 | 2.730 | 2.785 | 0.217 | 0.218 |
| 2 threads | 3.786 | 8.276 | 110.187 | 113.805 | 6.695 | 16.821 | 0.737 | 12.356 |
| 2 processes | 6.991 | 8.270 | 123.854 | 113.909 | 24.066 | 16.671 | 0.845 | 12.357 |
| 4 processes | 7.608 | 15.637 | 154.467 | 118.548 | 28.220 | 17.421 | 1.062 | 13.097 |
| 8 processes | 11.732 | 19.804 | 162.104 | 136.637 | 28.600 | 35.500 | 1.073 | 13.237 |
| 16 processes | 11.522 | 19.366 | 163.835 | 141.222 | 28.441 | 37.706 | 1.083 | 13.264 |
| 64 processes | 11.449 | 23.161 | 170.050 | 143.281 | 29.075 | 38.011 | 1.179 | 13.563 |

Without speculation barriers, Linux turns on PTI by default and system-call-heavy workloads slow down severely (see
[CPU vulnerability mitigations](../guide/performance.md#cpu-vulnerability-mitigations)). Since December 2, speculation
barriers are on by default on hosts with `FEAT_SB` and `FEAT_CSV3` (including this M4), keeping PTI off on stock guest
command lines.

## Display fill

Bochs display (`1024×768`), `kms_pattern bench` copying 1 GiB into the mapped framebuffer and 1 GiB into guest RAM, plus
100 PNG control-socket snapshots (1 vCPU, 2 GiB). Bench cases `display-fill` (natemu `f43a2012`, December 20, 2026) and
`display-fill-qemu` (QEMU 11.1.2, same M4, November 24, 2026):

| Metric | natemu | QEMU |
| --- | ---: | ---: |
| 1 GiB into framebuffer | 0.025 s (39.4 GiB/s) | 0.301 s (3.3 GiB/s) |
| 1 GiB into guest RAM | 0.026 s (38.0 GiB/s) | 0.289 s (3.5 GiB/s) |
| Framebuffer / RAM | 0.97 | 1.04 |
| 1024×768 PNG snapshot (mean of 100) | 4.6 ms | — |

## Unmapping live device memory

What removing [live device memory](../design/memory.md#live-device-memory) costs the vCPUs that do not use it: at 4 vCPUs, CPU 0 maps and
unmaps while the others read all over 16 MiB of RAM each. Bench case `live-rate-4cpu` (Apple M4, natemu `40af4bb0`, December 24, 2026,
one run). Without any unmaps their speed varies by up to 5%. Parking the vCPUs takes about 10 µs and they are then held for about 6 µs
(medians).

| Unmaps per second | Speed of the other vCPUs |
| ---: | ---: |
| 60 | 103% |
| 250 | 100% |
| 1,000 | 97% |
| 4,000 | 96% |

## 32-bit compatibility loops

Standalone 1-vCPU timing programs (no Linux boot); Apple M4; natemu `f43a2012` (December 20, 2026):

- **FS/GS segment accesses (`compat-tls-natemu`, ns/access, median of 3 samples):**

| Loop | flat DS | FS (4 GiB limit) | FS (4 KiB limit) | GS (4 KiB limit) |
| --- | ---: | ---: | ---: | ---: |
| dword load/store | 0.175 | 0.161 | 0.571 | 0.578 |
| mixed forms | 0.212 | 0.244 | 0.624 | — |

- **64↔32 far transfers (`mixed-far-natemu`, median of 3 pairs of 1M vs 2M iterations):** **1,560 ns** per 4-transfer
  iteration (~**390 ns** per far transfer).
