# Performance findings, November 30 to December 1, 2026: what moved, what we learned, how to measure

Status: a record, not a plan. Fixes are frozen (owner, December 1) until the measurement method below is agreed; the
last fix taken was the hashed dispatcher index. Numbers are experiments unless a bench case is named; each says its
machine. Timings that matter come from the Mac mini M4; M2 Max numbers are for direction only.

## 1. What landed (main, in order)

| Change | Commit on main | What it bought (Mac mini M4 unless noted) |
| --- | --- | --- |
| Unified code store | deeb2701 (PR #29) | Chromium desktop Speedometer suite time −32% (geometric mean, iterations 2–5); most Firefox suites −10 to −20% |
| Compile-cost batch: fexc per-request waste, the address-space switch's last ISB | 4fc4cd68 | compile −12% (M2 experiment), −8 ns a switch |
| Batch 3: PCMPxSTRx inline, fexc A0 metadata, dead-block guard links | 84203313 | sqlite −33%, sqlite32 −25%, startup32 −27%, build 1v −5%, hackbench 4v −9% |
| Batch 4: shadow installs without AT, no publish ISB, DC ZVA; bench runner fix | in d779b081 | mem −3% (1 and 4 vCPUs) |
| PCID stages 1–3 (shadows and the user code TLB per PCID; check mode) | d779b081 (MODE 61) | speedometer-profile busy −9.4%, shadow+abort −35%, miss+lookup −23%; Chromium Speedometer +8% (one boot); Speedometer under PTI 1.28 → 2.04 |
| Batch 5: hashed dispatcher L1 index; seed-only K1 QEMU reference cases | a5867bbd (MODE 63), fe2c3967 | dispatcher misses −31%, Speedometer +2.4%, per-suite −2.5% (see section 4 on how sure that is) |
| Speedometer per-suite recording and `speedometer_ab.py` | 5a213053 | measurement only |

The benchmark page (`docs/dev/benchmarks.md`) holds the current numbers: Speedometer 3.71 (2.6× QEMU), Chromium desktop
Speedometer 4.97.

## 2. Where Speedometer's time goes (experiments)

**Critical path** (case `speedometer-crit-study` and `desktop-kde-browser-crit-study`, branch `exp-spd-critical`,
page `docs/restructure/speedometer-critical-path.md` there; Mac mini M4). The score follows one thread: the browser's
main thread, on a CPU 96% (Firefox) or 84% (Chromium) of the run, so not waiting on other threads.

| Main thread's busy time | Firefox content (72.2 vCPU-s) | Chromium renderer (52.2 vCPU-s) |
| --- | ---: | ---: |
| translated code | 49.5% | 44.9% |
| waiting for translations | 19.5% (1.26 M requests × 11.2 µs) | 22.9% (906 k × 13.2 µs) |
| dispatcher misses, without their translations | 15.7% | 15.2% |
| the rest of the resident (shadow, link, pool, place, abort) | 15.3% | 17.0% |

- Both JITs are active: 72% of Firefox's translation requests are SpiderMonkey's JIT region, 39% of Chromium's are
  V8's code range. JIT code costs translation latency; most execution is the browsers' own C++ (libxul is 58% of
  Firefox's EL0 samples, case `speedometer-sample`).
- Dispatcher misses: about half were L1 set conflicts from 32 KiB aliasing (fixed by the hash); 0.94 M cold misses
  carry most of the miss time through the host; 7.8 M take the full miss path (about 1 µs against 0.4 µs) because the
  page record has no answer yet; guard-stub code-TLB misses are 19% of the desktop's misses.
- Not levers: process switches after PCID (about 1–3% of Speedometer's busy time), user L1 per PCID slot (0.4%,
  branch `exp-l1-slot-measure`), tier 2 regions and leaf inlining (coverage too low, branch `exp-tier2-stage0`).

**Speedometer's own report, per suite** (the score is 1000 over the geometric mean of the 20 suite times, averaged
over iterations; every suite weighs the same on a log scale). From November 25 to the hash, on the Mac mini:
- Firefox: most TodoMVC suites take 70–80% of their November 25 time; TodoMVC-jQuery is the outlier at 111% (slower
  since the November 27 store work), Charts-chartjs 104%, NewsSite-Next 94%.
- Chromium (from the desktop runs' serial logs): suite geometric mean 308 → 187 ms (Nov 30 before the store → hash);
  TodoMVC-jQuery again the least improved (92%).
- Iteration 1 takes about 1.6× the later ones in Chromium (up to 4× for some suites): cold translation, paid in the score.

**Ground truth** (branch `exp-ground-truth`, page `docs/restructure/measurement-ground-truth.md` there):
- A FEX-only control, upstream FEX-2611.1 in user mode inside an Arm64 VM on the same Mac, running the same x86
  Firefox and Speedometer (cases `speedometer-fex`, `speedometer-fex-swtso`): **6.87 against natemu's 2.75 on the
  M2 Max (median of 3 boots each), about 2.5×**; on the Mac mini two finished FEX boots scored 8.5 and 9.3 against
  natemu's 3.89, but most FEX boots there hang (a lost wakeup in Firefox under FEX; open).
- Per-thread fixed counters (cycles, instructions; readable as the normal user, guest execution included): natemu's
  vCPU threads retire about 1,407 G instructions plus 248 G in fexc against FEX's 616 G; IPC 2.42 against 2.71
  (M2 Max, one boot each). natemu does not run slower per cycle; it runs about 2.3× the instructions.
- The control is not "natemu minus overhead": the FEX VM runs a native arm64 kernel (no translated kernel, no shadow
  paging, native system calls), uses FEX's own block choices and offers more CPU features (VAES, AVX-VNNI…).
  Splitting the 2.3× between the translated kernel, natemu's machinery and per-block exactness is the open question.

## 3. Why projections kept overshooting

| Change | Projected | Measured |
| --- | --- | --- |
| remove every guard stub (unsound ceiling) | 28.5% of block samples | +4.2% Speedometer |
| PCID | −9.4% busy time | +1 to 3% Speedometer, +8% Chromium desktop |
| hashed L1 index | +5% | +2.4% score; per-suite −2.5% |

- Cost models multiplied an event count by its average cost from an instrumented build and assumed removing the
  event saves all of it; on an out-of-order core much of that overlaps other work.
- Sum-over-vCPUs busy time is not the critical path: the score follows the main thread.
- Sample shares are not time (skid puts a slow event's cost on the next word; stubs converted at about 0.5).
- The noise of a single score (±3% a run) hides changes of a few percent.

## 4. The measurement method (agreed parts, and the rest)

In use now (landed in 5a213053; `docs/dev/testing.md`, "Comparing Speedometer runs"):
- Every Speedometer run keeps each suite's time for every iteration and each step's sync/async time
  (`result.json`: Firefox `suite_iterations`, `iteration_scores`, `steps`; Chromium `speedometer.suites`, `steps`).
- `tests/bench/speedometer_ab.py --base RUN... --change RUN...` gives the paired per-suite change with a t interval
  over suites and a bootstrap interval over boots and iterations, iteration 1 apart, noisy suites flagged. Only an
  interval excluding zero is "beyond noise".
- How sure the hash is: t interval −3.8..−1.3%, but the bootstrap −5.6..+0.7% (3 runs of 3 boots a side): nine boots
  a side do not settle 2.5% against boot-to-boot noise. A decision under about 3% needs more boots: at least 3 runs of
  3 boots a side for Firefox and at least 5 runs for Chromium (one boot a run), alternated on one quiet Mac mini.
- Nothing else runs on the timing machine during a bench run, builds included (a concurrent smoke run on the rented
  M4 contaminated one Speedometer run by about 6%).

Proposed, not agreed: `--suites` isolation (one suite, many iterations; for bisects like TodoMVC-jQuery), causal
slow-down experiments (delay one component, measure the score), ceiling experiments before building anything, a
kernel/user split of instructions, natemu builds with exactness relaxed as ceilings.

## 5. Tooling setup

| Tool | Where | How to run |
| --- | --- | --- |
| per-suite A/B | main | `python3 tools/vmlock.py shared python3 tests/bench/speedometer_ab.py --base RUN... --change RUN...` |
| critical path per thread, miss classes, L1 models | `exp-spd-critical` (crit-study resident) | debug cases `speedometer-crit-study`, `desktop-kde-browser-crit-study` (Mac mini) |
| PCID refill model | main (pcid-study resident) | debug case `speedometer-pcid-study` |
| L1-per-slot model | `exp-l1-slot-measure` | debug cases `*-pcid-study` on that branch |
| shadow-fault stage timings | `exp-shadow-cost` | debug cases `guest-*-profile`, `*-fa-off` |
| tier 2 coverage census | `exp-tier2-stage0` | `guest-*-trunks`, `guest-*-leaf` census cases (QEMU plugin) |
| FEX-only control, per-thread counters | `exp-ground-truth` | `speedometer-fex`, `speedometer-fex-swtso`, `speedometer-counters`, `speedometer-fex-counters`; `run_speedometer.py --counters` |
| K1 QEMU reference answers | main | `TESTKIT_SEED_ANSWERS=1` runs of the `k1-qemu-reference-*` cases, then `crosscheck.py take --from-run` (`docs/dev/testing.md`) |

Machine notes: the Mac mini M4 is the timing machine and has the desktop inputs cached; the rented M4 has QEMU and
Xcode but no desktop inputs (it downloads them at about 1 MB/s) and its smp kicker is throttled; the M3 has 8 GB and
no QEMU plugin build; a git bundle sent to another machine must be based on a commit that machine already has.

## 6. Open leads, parked until agreed

| Lead | Evidence | Estimated value |
| --- | --- | --- |
| translation off the browser's main thread (ahead, other cores, cheaper fexc, known blocks without a host trip) | 19–23% of the main thread | up to +24–30% (model; untested causally) |
| the gap to the FEX control | 2.3× instructions | the largest; split not yet measured |
| cheaper miss path (page record "unknown" fallbacks) | 7.8 M (Firefox), 21.2 M (desktop) full-path misses | +3–9% (model) |
| TodoMVC-jQuery regression since November 27 | both browsers | about +3% if it improved like the others |
| guard-stub code-TLB misses | 19% of desktop misses | up to +3.5% (model) |
| mem +1% from per-slot shadow pools | PCID A/B | a shared free list |
| PTI: the kernel half and kernel L1 per PCID | hackbench-PTI 50× slower | PTI guests only |
| FEX control hang on the M4 | 5 of 7 boots | needed for clean M4 medians |
