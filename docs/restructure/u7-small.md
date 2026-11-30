# U7: the three small worse rows of the standing set

Part of [kde-desktop-plan.md](kde-desktop-plan.md) U7, branch `u7-small`. The question: what makes the prototype slower
than `main` on three compute rows of [u7-numbers.md](u7-numbers.md) (Mac mini M4, `b0be4cc2` against `main`, two runs a
side): `guest-cray-strict` at 4 vCPUs (+5.6%), `guest-7zip` at 1 vCPU (+2.6%) and `guest-scimark32-sse2`'s sparse kernel
(-3.5% Mflops). The cause given there was inferred: guard stubs on cross-page calls in steady state.

Every number here is an experiment on the rented M4 (Apple M4, 4 performance cores, machine id `9A9BB6D7-…`), both sides
on that machine, one checkout (`~/natemu-u7small`, this branch): the prototype `eac03c7d` (`unified-store`, which is
`b0be4cc2`'s code plus [u7-compat.md](u7-compat.md)'s changes) and `main` `29426291` (`TESTKIT_BENCH_AT=29426291`). Each
number names its case and run. The Mac mini's A/B decides; these place the costs. Times from the `-profile` and `-sample`
cases are of the `perf` resident: they place a cost, they do not measure it. Samples are 4,000 a second a vCPU (250 us),
so 4 samples are 1 ms of one vCPU.

## Runs

| run id | side | cases |
|---|---|---|
| `20261130-115618-04d2` | `main` | `guest-7zip-sample`, `guest-cray-strict-sample-4`, `guest-scimark32-sse2-sample` |
| `20261130-115618-fe7e` | prototype | the same |
| `20261130-120240-c35a` | `main` | `guest-7zip`, `guest-scimark32-sse2` |
| `20261130-120240-a65c` | prototype | the same |
| `20261130-120547-128d` | `main` | `guest-scimark32-sse2-profile` |
| `20261130-120547-ecd6` | prototype | the same |
| `20261130-120847-8b72`, `20261130-121049-7e57` | `main` | `guest-cray-strict`, 4 vCPUs (`TESTKIT_BENCH_VCPUS=4`) |
| `20261130-120847-ab73`, `20261130-121049-25a5` | prototype | the same |

`guest-cray-strict-sample-4` and `guest-7zip-sample` are new (this branch, `tests/bench/family.toml`), made as the other
`-sample` cases. A guard stub's samples are the report's role `far`: the stub's words are before the block's code, so
their native offset is negative (`sample::at`).

## Summary

| row | Mac mini | here, plain build | guard stub samples, `main` → prototype | cause |
|---|---|---|---|---|
| `guest-7zip`, 1 vCPU | +2.6% | +3.1%, +2.4% (two runs of one boot) | 93 → 473 of 13,751 in run 1 (+2.8% of the run) | guard stubs on jumps across a page boundary inside one function |
| `guest-cray-strict`, 4 vCPUs | +5.6% | level: 1.044, 1.003 s against 0.993, 1.053 s | 6 → 34 of about 16,000 (0.2%) | not the store's code: the threads' finish order (spread ±0.05 s here) |
| `guest-scimark32-sse2` sparse | -3.5% | -6.4%, -7.7% | 0 → 0 in the sparse kernel's blocks | not guard stubs: `main`'s sparse loop is faster in some builds and runs, the prototype's never |

## 1. `guest-7zip`: guard stubs on page-crossing jumps

- **The time.** Plain `guest-7zip`: `main` 3.334 / 3.193 s, prototype 3.437 / 3.271 s (runs `c35a`, `a65c`): +0.103 s
  (+3.1%) and +0.078 s (+2.4%). Under the sampler (`guest-7zip-sample`, `04d2` against `fe7e`): 3.466 / 3.219 s against
  3.508 / 3.277 s, +1.2% and +1.8%.
- **Where.** Run 1 has 13,751 samples on `main` and 13,911 on the prototype (+160); EL0 samples +156, resident +7, the
  dispatcher +38. All the difference is in generated code. Guard stub samples (user): 93 → 473 (+380, 2.8% of `main`'s
  run 1); run 2 58 → 446 (+388, 3.0%). The resident's buckets are level (`guest` +0.038 s, every other bucket within
  ±0.003 s). Kernel stubs are 0 → 51 in the whole run. The words that fell are the exits' link words (`exit_literal`
  -63 and -181 in runs 1 and 2) and split checks: a sample at a link's `b` on `main` is in the stub on the prototype.
- **Which edges.** The prototype's top 50 blocks hold 741 stub samples of the whole run, on 10 blocks. 722 of them (97%)
  are entered by a jump from the other side of a 4 KiB page boundary inside one function (`7zz` is stripped; read
  from its disassembly): `0x42202b` and `0x422075` → `0x421eb9` (224), `0x422145` → `0x421ffb` (270), `0x421ff9` →
  `0x422030` (122), `0x421de3` → `0x4220d0` (13), `0x42c48b` → `0x42bb82` (55), `0x42bb7c` → `0x42c2b0` (21),
  `0x42c1e6`, `0x42c248` → `0x42b940` (13), `0x42c7d2` → `0x42bb39` (3). One is a call (`0x428ef0`, from four
  sites on page `0x42a`/`0x42b`, 19). The hot loops straddle the pages `0x421`/`0x422` and `0x42b`/`0x42c`, so every
  iteration crosses through a stub. They are not calls: the U7 numbers page's "cross-page calls" is the wrong edge here.
- **Why `main` has none.** At 1 vCPU 7-Zip loads CR3 rarely; `main`'s low-CR3 period (A1) writes these links as plain
  branches. The prototype's (a) ([u6-locks.md](u6-locks.md) section 3) covers only the L1 entries: in the sampled run it
  made 3 periods and 3,884 direct fills, while 57,721 guarded user links stayed guarded (counters `low_cr3_entries`,
  `l1_direct_fills`, `links_guarded`, run `fe7e`).
- **What it explains.** All of it: the net cost of the stubs is the wall difference (+0.04 to +0.10 s, +1.2 to +3.1%
  over the four comparisons here, +2.6% on the Mac mini); the stub samples themselves (95 and 97 ms a run) are more,
  less the link words' share they took over.

## 2. `guest-cray-strict` at 4 vCPUs: not reproduced, not the stubs

- **The time.** Plain `guest-cray-strict`, 4 vCPUs, two runs a side, first run in the boot: `main` 1.044 and 1.003 s
  (`8b72`, `7e57`), prototype 0.993 and 1.053 s (`ab73`, `25a5`): means 1.024 and 1.023 s. Second runs: 0.995 and
  0.900 s against 1.012 and 0.938 s. One build's two runs differ by up to 0.06 s here, three times the ±0.020 s the
  Mac mini's two `main` runs gave the row.
- **Under the sampler** (`guest-cray-strict-sample-4`, `04d2` against `fe7e`) the prototype is faster: run 1 1.026
  against 0.990 s, run 2 0.975 against 0.966 s. Guard stub samples are 6 → 34 (user 33, kernel 1) of 16,196 and 15,796
  samples (0.2%), on `render_scanline`, `shade`, `powf64`, `__ieee754_pow_fma`, `fputc` and a short block at
  `0x401078`. EL0 samples are 14,033 against 13,888: the threads' work is the same or less.
- **What sets the time.** The four threads end at different times: per vCPU, 187 to 624 of about 4,050 run 1 samples are
  halted on `main`, 112 to 669 on the prototype. The run ends with the last thread, so the row moves with which vCPU
  gets the most work and when, by more than the stubs' 0.2%.
- **What it explains.** The stubs explain at most 0.2% (2 ms); the rest is the case's own spread at 4 vCPUs, which two
  runs a side do not bound. Neither (b) nor anything in the store would move it.

## 3. `guest-scimark32-sse2` sparse: not the stubs

- **The Mflops**, runs 1 and 2 of one boot:

  | build (case) | `main` | prototype |
  |---|---|---|
  | plain (`guest-scimark32-sse2`, `c35a` / `a65c`) | 3,136.9 / 3,204.0 | 2,937.4 / 2,956.6 |
  | `perf` (`guest-scimark32-sse2-profile`, `128d` / `ecd6`) | 3,097.9 / 2,995.4 | 2,950.1 / 2,950.8 |
  | `perf,profile`, sampled (`guest-scimark32-sse2-sample`, `04d2` / `fe7e`) | 2,920.6 / 2,930.6 | 2,924.3 / 2,914.8 |

  The prototype reads 2,915 to 2,957 in all six (1.4% apart); `main` reads 2,921 to 3,204 (9.7% apart), and level with
  the prototype under the sampler. The difference is `main` sometimes being faster, not the prototype slower than it
  can be.
- **Where.** In the sampled pair the sparse kernel (`SparseCompRow_matmult`) has 28,529 and 28,565 samples, on the same
  two blocks (`0x804c640`, the row loop, and `0x804c660`, the inner loop) with the same words hot (the inner loop's
  `fex_simd` word at `0x2c`, 32,563 and 32,756) and no guard stub, dispatcher or resident sample: the loop links to
  itself on its own page (a local link on both sides) and makes no exit. fexc is the same on both sides.
- **The stubs elsewhere in SciMark** are in Monte Carlo: 1,806 at `0x804a057` (`mov (%esp),%edi; ret`, i686's
  `__x86.get_pc_thunk.di`) and 1,537 at `Random_nextDouble`'s entry, 1,704 user stub samples in run 1 against 0 on
  `main`. Monte Carlo is not slower (254.3 → 257.1 sampled, 259.0 → 260.3 plain, and better on the Mac mini):
  in run 1 `main` has more samples in `guard_check` words (2,318 against 1,500) and in dispatcher returns (2,775
  against 2,498), the path those returns take there.
- **What it explains.** None of it is guard stubs, links or the resident: the same code runs at two speeds on `main`
  depending on the build and the run, and at the lower one on the prototype. The likeliest kind of cause is placement
  (where the loop's code or the guest-state page lands, which differs between the builds and between `main`'s
  per-vCPU rows and the store), not measured here; (b) would not move it.

## 4. What would remove them

- **(b), the check that falls into the body** ([u6-locks.md](u6-locks.md) section 3 (b), designed, not built), is the
  fix for `guest-7zip`: its stubs are direct links, which (b) is for. A guarded link today is `b stub`, nine words with
  one load, and `b entry`: two taken branches. (b) is `b check` and six words with two loads (the slot and a literal),
  falling into the body: one taken branch, as `main`'s plain link, plus the six words. The bound is the plain link:
  the whole +2.6% (U6's unsound build, every guarded link plain, took 5.8% from `guest-locks` at 1 vCPU, where stubs
  were 8.3% of the round's samples: about 70% of their share). (b) keeps the check's loads and compare, so an estimate
  (not measured) is a third to two thirds of the bound: `guest-7zip` from +2.6% to about +1 to +1.8%. It gains the same
  way on the kernel's global stubs (`guest-mem`'s 961 samples, [u7-compat.md](u7-compat.md) finding 4) and
  `guest-locks`' four stubs a round.
- **Nothing narrower fits 7-Zip.** The edges are jumps inside one function across a page boundary, so a fix for calls
  and returns would not reach them; a block that runs on across the boundary is not guardable (`guard_lead` asks one
  page) and links in through the dispatcher, which costs more than a stub.
- **`guest-cray-strict` at 4 vCPUs** needs no fix: 0.2% of its samples are stubs, and the row is inside the case's spread
  on this M4. It needs three or more interleaved runs a side on the Mac mini before it is called worse.
- **Sparse** needs no store fix: the store's mechanisms are not in its samples. What makes `main`'s loop faster in some
  builds would be its own experiment (the loop's native address and the state page's against the data, in each build).

## Recommendation

Build (b) as one change for user and global guard stubs: it is the measured cause of `guest-7zip` (all of its +2.6%) and
the open item of `guest-mem` and `guest-locks`, and an estimated one to two thirds of each. Accept `guest-cray-strict` at
4 vCPUs (not reproduced; 0.2% stubs; scheduling spread) and the sparse kernel (no stub, link or resident sample; `main`'s
faster speed depends on its build and run) as level or trade-offs, with the cray row rerun three times a side on the
Mac mini before it is reported as worse.
