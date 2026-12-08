# Tier-0 remeasure, December 2026 (experiment)

Stage 0 of the EL0 interpreter design (`docs/superpowers/specs/2026-12-07-el0-interpreter-design.md`): this page
re-measures what a tier-0 interpreter could save and answers three questions the first study (branch
`exp-tier0-measure`) could not:
- where cold blocks enter the translator from;
- how long each vCPU waits for a translation;
- how much of the cold code the design's first instruction set (D1) covers.

Everything here is an **experiment**. The instrumentation lives only on branch `exp-tier0-measure-2` and never goes
to main.

- **Machine:** the rented M4 (`9A9BB6D7-86CC-5ADE-89B7-AD33301B72EC`), for every number on this page.
- **Code:** main `69bec801` plus the measurement commit `30a882d6`. The uninstrumented control,
  `speedometer-profile`, ran in the same run as the instrumented cases.
- **Date:** December 7, 2026.

## What was measured

| run id | cases | result |
|---|---|---|
| `20261207-161737-0d13` | `system/tier0-verify` plus neighbours | 183 passed |
| `20261207-161834-8130` | `--tier smoke -k "boot or system"` | 8619 passed, 9 failed (see [Verification](#verification)) |
| `20261207-162524-1e08` | `debug/speedometer-tier0`, `debug/speedometer-profile`, `debug/web-tooling-tier0` | all ran |
| `20261207-163032-0d19` | `paper/guest-paper-tier0` (1 start, 1 boot, with the dump) | ran |

`desktop/desktop-kde-tier0` exists but **was not run**:
- The M4 has no desktop inputs. Building them means a 914-package Debian KDE image with Chromium and Firefox debug
  symbols, built through Rosetta over a link of about 1 MB/s, and the M4 had only about 19 GiB of disk free.
- Running the case on another Mac would mix machines on this page.
- The prepare step had started; it was killed together with its container.

### What changed from the first study

All settings are launch-table keys under `debug.translation`: `tier0_dump`, `tier0_counters` and `fexc_delay_us`. None
is an environment variable.

**Entry source.** Each translate request now records where it came from:
- `MISS`: the dispatcher's `svc #MISS`, through `miss_fast`;
- `LINK`: the `svc #LINK` linker, a direct branch whose target had no code yet;
- `GUARD`: a guard-stub miss;
- `OTHER`: EL1, or any path that reaches `try_ask_with_walks` with a different RIP.

The runtime stamps the source and RIP in Control on each path. `try_ask_with_walks` keeps the source only if the RIP
matches, then clears the stamp. The source is byte 14 of each `requests.bin` record.

`tier0-verify` checks the stamp:
- direct-loop entry is `OTHER`, and l1/l2 are `LINK`;
- the computed-l1 loop is `OTHER`, and B1/B2/ret1/ret2 are `MISS`.

**Translate waits per vCPU.** The host times each `TRANSLATE` serve from start to reply. It counts the time in log2-ns
buckets per vCPU, split into all requests and fresh compiles (`fexc` ran), and writes the result to `waits.txt` in the
dump folder.

**D1 coverage tier.** The analyzer's fifth tier is D1 = S1 + `LEAVE` + `ENDBR64`. It also bails on any CPL0 or 32-bit
unit, because the design's first set is user-mode, 64-bit code only.

The table also lists the new cases: `paper/guest-paper-tier0` and `desktop/desktop-kde-tier0`.

## Perturbation

**Speedometer (Firefox), M4, run `20261207-162524-1e08`:**

| case | score | wallMs | fexc s | translate s | requests |
|---|---|---|---|---|---|
| `speedometer-profile` (no dump) | 3.900 | 66,709 | 13.55 | 21.78 | 2,033,831 |
| `speedometer-tier0` (dump + counters) | 3.543 | 75,047 | 12.66 | 21.06 | 2,031,042 |

- Instrumentation costs **+12.5 % wall** and **-9.2 % score**. The first study measured +6.3 % wall.
- Translation work is the same either way, at about 2.03 M requests and 21 s. The counters slow execution, not
  compilation.
- Every saving below is in compile seconds taken from the instrumented run. Shares are against the uninstrumented
  wallMs.

## Trace totals

| workload | requests (fresh) | translate s | fexc s | units | critical process | its blocks | its compile s |
|---|---|---|---|---|---|---|---|
| Speedometer | 2,031,042 (1,332,568) | 20.76 | 12.61 | 3,022,929 | Isolated Web Co, CR3 `0x100d30000` | 2,084,330 | 11.85 |
| Web Tooling | 749,746 (592,048) | 7.09 | 4.56 | 975,848 | node, CR3 `0x100cee000` | 896,840 | 6.41 |
| Paper (JVM) | 739,655 (610,035) | 8.89 | 6.22 | 1,270,506 | java, CR3 `0x5802000` | 963,340 | 5.59 |

Run results:
- Web Tooling geomean was 7.41 runs/s, with 122 s uptime.
- Paper's start took 20.43 s from wall to done (18.25 s by Paper's own `Done`).

Paper has no guest maps, so it gets no jit/binary split. Its c_interp of 12 ns is borrowed from Web Tooling's
calibration.

## Execs distribution (critical processes)

**Speedometer, Isolated Web Co:**

| execs | blocks | blk% | compile ms | cmp% |
|---|---|---|---|---|
| 0 | 4,637 | 0.2 | 130.7 | 1.1 |
| 1 | 514,590 | 24.7 | 2,939.0 | 24.8 |
| 2 | 100,102 | 4.8 | 585.3 | 4.9 |
| 3-5 | 131,177 | 6.3 | 666.9 | 5.6 |
| 6-10 | 120,737 | 5.8 | 610.8 | 5.2 |
| 11-20 | 107,593 | 5.2 | 577.7 | 4.9 |
| 21-50 | 150,479 | 7.2 | 923.1 | 7.8 |
| 51-200 | 329,471 | 15.8 | 1,567.8 | 13.2 |
| >200 | 625,544 | 30.0 | 3,844.3 | 32.5 |

**Execs 1 and the cold share across workloads** (cold = the 0 to 11-20 buckets):

| workload | execs = 1 blocks / cmp | cold blocks / cmp |
|---|---|---|
| Speedometer, critical process | 24.7 % / 24.8 % | 47.0 % / 46.5 % |
| Speedometer, all units | 24.5 % / 20.3 % | 48.4 % / 44.1 % |
| Web Tooling, critical process | 7.6 % / 8.0 % | 22.4 % / 25.4 % |
| Paper, critical process | 30.1 % / 33.7 % | 53.1 % / 54.5 % |

Instruction counts and cost fits for the critical processes:

| workload | cold insns p10 / p50 / p90 / mean | fresh total_ns fit | fexc_ns fit |
|---|---|---|---|
| Speedometer | 2 / 7 / 15 / 8.55 | 5850 + 720·insns | 3037 + 534·insns |
| Web Tooling | 2 / 6 / 15 / 7.79 | 3898 + 810·insns | 2162 + 614·insns |
| Paper | 3 / 7 / 20 / 10.21 | 8049 + 671·insns | 5187 + 536·insns |

## Entry sources of cold blocks

These are shares of cold (execs < 20) **requested** blocks. Copies that came from the pool or a share have no request
and are counted separately as "no request".

Each cell is blocks / compile ms.

| scope | dispatcher miss | svc #LINK | guard | other (EL1) |
|---|---|---|---|---|
| Speedometer, critical process | 50.8 % / 43.0 % | 48.6 % / 55.4 % | 0.0 % / 0.0 % | 0.6 % / 1.5 % |
| Speedometer, all units | 51.0 % / 44.6 % | 47.8 % / 53.1 % | 0.0 % / 0.0 % | 1.1 % / 2.3 % |
| Web Tooling, critical process | 49.5 % / 39.4 % | 48.7 % / 56.6 % | 0.0 % / 0.0 % | 1.8 % / 4.0 % |
| Paper, critical process | 41.3 % / 40.1 % | 56.5 % / 57.9 % | 1.6 % / 1.0 % | 0.7 % / 1.0 % |

What the shares say:
- Cold blocks split about evenly between dispatcher misses and the linker.
- Linked blocks are the larger and costlier half.
- Guard misses are negligible, except Paper's 1.6 %.
- EL1-originated requests are 1-2 %.

An interpreter therefore needs both entry points, the dispatcher and the linker, from the start.

Counting all blocks rather than only cold ones moves the split towards the linker: Speedometer's critical process is
46.0 % miss / 53.6 % link.

## Translate waits per vCPU

These are host-measured serve times. The buckets are log2, so each percentile is an upper bound.

| workload | vCPU totals s | mean µs (all / fresh) | p50 | p90 | p99 | p99.9 | ≥16 µs share of time |
|---|---|---|---|---|---|---|---|
| Speedometer | 3.92, 6.02, 6.77, 4.19 | 9.5-10.8 / 12.8-15.3 | ≤8.2 µs (fresh ≤16.4) | ≤32.8 | ≤65.5 | ≤131 | 43-55 % |
| Web Tooling | 2.47, 1.42, 1.59, 1.67 | 8.3-9.9 | ≤8.2 | ≤16.4-32.8 | ≤65.5 | ≤131 | 27-41 % |
| Paper | 2.08, 2.26, 2.05, 2.60 | 10.4-11.7 | ≤8.2-16.4 | ≤32.8 | ≤65.5 | ≤131 | 52-59 % |

What the waits say:
- The waits are spread over the vCPUs rather than piled on one.
- Each wait is short: half the waits finish within 8 µs, and 99 % within 65 µs.
- There is a thin tail of waits of a few ms, about 85 per vCPU on Speedometer.

An asynchronous design wins because there are so many waits, not because any single one is long.

## Coverage: survival per tier (critical processes, cold blocks)

`cold_full` is the share of cold blocks the tier runs whole. `cmp` is the same share weighted by compile time.

| tier | Speedometer | Web Tooling | Paper |
|---|---|---|---|
| S0 | 95.6 % / 91.0 % | 94.8 % / 89.7 % | 90.9 % / 84.5 % |
| S1 | 96.8 % / 93.2 % | 95.8 % / 92.6 % | 92.1 % / 86.5 % |
| S2 | 97.0 % / 93.6 % | 96.3 % / 93.2 % | 92.2 % / 86.8 % |
| S3 | 97.3 % / 94.6 % | 97.5 % / 96.3 % | 92.8 % / 89.1 % |
| **D1** | **97.8 % / 94.6 %** | **96.2 % / 92.1 %** | **93.0 % / 88.5 %** |

D1 also cuts the blocks it cannot even start (idx0) to 0.7 %. On Speedometer, S1 leaves 1.8 %, because ENDBR64 alone
stopped 11,574 cold blocks.

Across all of Speedometer's units, D1 covers only 92.5 % / 86.4 %, and Web Tooling's all units 79.8 %. In both, the
largest exclusion is CPL0, the guest kernel: Speedometer 47,445 blocks and 447 ms.

**Top D1 bailouts** (cold, by compile ms):

| Speedometer | Web Tooling | Paper |
|---|---|---|
| Xorps 3052 / 48.8 ms | CPL0 2030 / 26.2 ms | Prefetchnta 3742 / 40.3 ms |
| Movups 2117 / 44.6 | Pxor 974 / 15.3 | Movdqa 1913 / 39.0 |
| CPL0 1210 / 42.4 | Movq 642 / 14.2 | Vzeroupper 6516 / 30.1 |
| Vmovsd 5112 / 37.9 | Movdqa 551 / 12.4 | CPL0 2403 / 24.7 |
| Movss 673 / 9.7 | Sbb 181 / 7.0 | LOCK:Or 3953 / 22.5 |
| Rol 681 / 9.2 | Movdqu 260 / 6.6 | Movq 622 / 18.6 |
| Xorpd 815 / 8.5 | Movups 201 / 6.1 | LOCK:Cmpxchg 2037 / 16.5 |
| Movsd 637 / 8.4 | Movsd 665 / 5.3 | Pxor 658 / 16.0 |

The next cheapest additions to D1:
- SSE moves and zeroing (`xorps`/`pxor`, `movups`/`movdqa`/`movq`/`movsd`/`movss`), common to all three workloads;
- for the JVM, `prefetchnta`, `vzeroupper` and the LOCK read-modify-writes.

None of them is a large share alone.

## Savings: K sweep (critical processes, D1, whole-block)

All values are compile seconds saved. K is the execution count at which a block is promoted to the compiler.

**Speedometer, c_interp 9.4 ns:**

| K | sync | async_ideal | async_blk | store | code | kills | marks | pages |
|---|---|---|---|---|---|---|---|---|
| 1 | +0.073 | +5.726 | +4.816 | 0.1 % | 0.1 % | 0.2 % | 0.2 % | 0.0 % |
| 2 | +2.778 | +7.128 | **+5.360** | 24.4 % | 23.8 % | 30.9 % | 24.5 % | 4.2 % |
| 4 | +3.353 | **+7.307** | +5.341 | 31.3 % | 30.6 % | 39.3 % | 31.9 % | 5.8 % |
| 8 | **+3.535** | +7.181 | +5.114 | 36.8 % | 36.1 % | 45.6 % | 37.8 % | 9.4 % |
| 16 | +3.385 | +6.712 | +4.586 | 42.6 % | 42.0 % | 52.0 % | 44.0 % | 11.3 % |
| 32 | +2.580 | +5.607 | +3.492 | 47.6 % | 46.9 % | 56.8 % | 49.1 % | 13.3 % |
| 64 | +0.827 | +3.463 | +1.426 | 53.1 % | 52.4 % | 61.5 % | 54.9 % | 16.3 % |

**Web Tooling, c_interp 12 ns:**

| K | sync | async_ideal | async_blk | store | kills | pages |
|---|---|---|---|---|---|---|
| 1 | +0.177 | +3.844 | **+1.740** | 0.7 % | 1.6 % | 0.0 % |
| 2 | +0.575 | **+3.951** | +1.713 | 7.5 % | 9.7 % | 2.9 % |
| 4 | **+0.686** | +3.903 | +1.612 | 11.5 % | 15.7 % | 3.5 % |
| 8 | +0.629 | +3.707 | +1.390 | 15.4 % | 21.6 % | 4.3 % |
| 16 | +0.306 | +3.243 | +0.938 | 19.5 % | 27.7 % | 5.0 % |
| 32 | -0.384 | +2.336 | +0.064 | 26.1 % | 34.5 % | 6.6 % |
| 64 | -1.956 | +0.549 | -1.649 | 32.0 % | 41.5 % | 7.5 % |

**Paper (java), c_interp 12 ns.** These seconds are summed over the JVM's threads on 4 vCPUs. They are not wall time.

| K | sync | async_ideal | async_blk | store | kills | pages |
|---|---|---|---|---|---|---|
| 1 | +0.090 | +3.355 | +2.789 | 0.6 % | 0.8 % | 0.0 % |
| 2 | +1.676 | **+3.887** | **+2.801** | 27.4 % | 33.2 % | 3.1 % |
| 4 | **+1.850** | +3.847 | +2.688 | 34.2 % | 40.7 % | 4.6 % |
| 8 | +1.833 | +3.670 | +2.468 | 39.7 % | 46.6 % | 5.7 % |
| 16 | +1.586 | +3.272 | +2.050 | 45.0 % | 52.1 % | 6.7 % |
| 32 | +0.961 | +2.497 | +1.281 | 50.2 % | 57.2 % | 7.8 % |
| 64 | -0.312 | +1.080 | -0.103 | 55.6 % | 62.8 % | 9.0 % |

## Interpreter-speed grid (critical processes, D1, best K)

| c_interp | Speedometer sync / ideal / blk | Web Tooling sync / ideal / blk | Paper sync / ideal / blk |
|---|---|---|---|
| 4.7-6 ns | +4.184 (K16) / +7.595 (K8) / +6.091 (K4) | +0.895 (K8) / +4.023 (K4) / +2.078 (K2) | +2.097 (K8) / +3.977 (K4) / +3.060 (K2) |
| 9.4-12 ns | +3.535 (K8) / +7.307 (K4) / +5.360 (K2) | +0.686 (K4) / +3.951 (K2) / +1.740 (K1) | +1.850 (K4) / +3.887 (K2) / +2.801 (K2) |
| 15 ns | +3.114 (K4) / +7.068 (K4) / +4.915 (K2) | +0.627 (K4) / +3.930 (K2) / +1.640 (K1) | +1.785 (K4) / +3.860 (K2) / +2.717 (K1) |
| 30 ns | +2.474 (K4) / +6.771 (K2) / +4.169 (K2) | +0.449 (K2) / +3.844 (K1) / +1.330 (K1) | +1.512 (K2) / +3.723 (K2) / +2.493 (K1) |
| 60 ns | +1.901 (K2) / +6.251 (K2) / +3.388 (K1) | +0.239 (K2) / +3.844 (K1) / +1.107 (K1) | +1.239 (K2) / +3.450 (K2) / +2.250 (K1) |
| 100 ns | +1.207 (K2) / +5.726 (K1) / +2.975 (K1) | +0.177 (K1) / +3.844 (K1) / +0.953 (K1) | +0.874 (K2) / +3.355 (K1) / +2.054 (K1) |

In the first row, Speedometer uses 4.7 ns and the others 6 ns.

Speedometer, all units, at 9.4 ns: D1 sync +5.307 (K16), async_ideal +12.189 (K4), async_blk +8.812 (K2).

## Stop rule and recommendation

**Stop rule: not triggered.** On Speedometer's critical process, the D1 savings against the uninstrumented wallMs of
66,709 ms are:
- async_ideal, 7.31 s: 11.0 %;
- async_blk, 5.36 s: 8.0 %;
- sync, 3.54 s: 5.3 %.

The first study measured that each second of fexc time costs about 0.55 s of wall time. Applying that factor, async is
still about 4-6 %, above the 2 % threshold.

**K:**
- For an asynchronous interpreter, compile in the background, use **K = 2**. For both async models it is within 2.5 %
  of the best on all three workloads, and it avoids 24-27 % of store, code and mark work on Speedometer and Paper.
  K = 4 is within 7 % and avoids 31-34 %.
- For a synchronous interpreter, use **K = 4-8**. K = 4 is the safe choice: it is best on Web Tooling and Paper, and
  about 5 % below the best on Speedometer.
- K ≥ 32 loses on Web Tooling, where node's hot set dominates.

## Old vs new

Both are Speedometer's critical process at c_interp 9.4 ns, from the first study's numbers and this run. The two runs
are on different natemu commits; the first study's branch, `exp-tier0-measure`, records its own machine and commit.

| | first study | this run |
|---|---|---|
| `speedometer-profile` wallMs / score | 70,882 / 3.632 | 66,709 / 3.900 |
| fexc s / translate s (profile) | 12.30 / 20.53 | 13.55 / 21.78 |
| critical-process compile s | 11.94 | 11.85 |
| S1 sync / ideal / blk | +3.699 / +7.103 / +5.461 | +3.536 / +7.101 / +5.242 |
| Web Tooling compile s | 6.84 | 6.41 |
| Web Tooling S1 sync / ideal / blk | +0.757 / +4.385 / +2.078 | +0.687 / +3.957 / +1.749 |
| perturbation (wall) | +6.3 % | +12.5 % |

Moving fexc in-process has not noticeably changed what one compile costs: the per-block intercepts and slopes, and so
the savings, are essentially the same. D1, the set the design plans first, saves about what S1 does: 3 % more on
Speedometer (async_ideal 7.307 against 7.101 s), 5 % more on Paper (3.887 against 3.716 s), and 0.2 % less on Web
Tooling, where CPL0 outweighs LEAVE and ENDBR64.

## Verification

- **`system/tier0-verify`** (run `0d13`): passed. Direct-loop counts {entry 1, l1 1000, l2 1000} with 3 requests, and
  the entry sources above. Computed-l1 counts 500 each. pic-shared shares 2, head/inner 25. store-reclaim epochs 2..6,
  4006 requests, 4002 blocks.
- **Smoke** (run `8130`): 9 failures.
  - `unit/python` `test_pic_slot::test_store_base_only_from_the_rewrite` is expected: the tier-0 counter code in
    `runtime/src/cache.rs` uses `STORE_BASE`.
  - `system/k1-c2@1` (reuse-cross, pic-ctx, guard-local, guard-fast-pic) passed on a rerun, so it is flaky.
  - `boot/exit-fw-natemu` "CPU 3: shootdowns 9 > 8" repeats on this build but passes at main `69bec801` on the same M4.
    It is an effect of the instrumentation, for example the `TIER0_FLUSH` hvc in the store barrier, and does not
    matter for an experiment branch.

## Reproduce

On one Mac, from a checkout of `exp-tier0-measure-2`:

```
tools/natemu-test run tests/system -k tier0-verify
tools/natemu-test run --tier debug tests/bench/family.toml::debug/speedometer-tier0 \
    tests/bench/family.toml::debug/speedometer-profile tests/bench/family.toml::debug/web-tooling-tier0
tools/natemu-test run --tier bench tests/bench/family.toml::paper/guest-paper-tier0
cargo build --release -p natemu-host --example tier0_analyze
target/release/examples/tier0_analyze --dir <case>/tier0_dump --serial <case>/boot-1.serial \
    --c-interp 9.4 --out-json sp.json      # 12.0 for Web Tooling and Paper; Paper has no --serial
```
