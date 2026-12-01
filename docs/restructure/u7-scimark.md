# U7: `guest-scimark` on the unified store

Part of [kde-desktop-plan.md](kde-desktop-plan.md) U7, branch `u7-scimark` (from `unified-store` at `c47440e5`). The
question: is 64-bit SciMark 2.0 at 1 vCPU slower on the store because of where its code lands (a layout it happens to
get) or because of work the store adds (guard stubs, dispatcher trips, lookups) that can be removed? The Mac mini M4's
readings (Mflops, two runs a boot): `main` `29426291` sparse 3760/3633 and 3307/3313, Monte Carlo 968/955 and 851/851;
the store sparse 3268 to 3372, Monte Carlo 870/861, 775/774 and 769/768.

**Answer.** Monte Carlo is both, about 10% each: a real cost (the guard stub on its cross-page call into
`Random_nextDouble`, twice an iteration) and a placement mode both sides draw per boot (whether `Random_nextDouble`'s
hot copy enters on an 8-byte boundary). Sparse is no store cost: the same code, the same hot words and no store
mechanism in its samples; its speed moves with each run's data (3145 to 3963 on `main`'s code), and the store's readings
lie inside `main`'s range.

Every number here is an experiment on the rented M4 (Apple M4, machine id `9A9BB6D7-…`), all sides in one checkout
(`~/natemu-scimark`), each side built by `TESTKIT_BENCH_AT`. The Mac mini's A/B decides; these place the costs. Times
from the sampled case are of the `perf,profile` resident; samples are 4,000 a second (250 us).

## Runs

Bench case `guest-scimark-sample` is new (this branch, `tests/bench/family.toml`, made as `guest-scimark32-sse2-sample`):
the 64-bit SciMark at 1 vCPU under the EL0 sampler. To place each hot block's host code, most sampled boots ran
experiment builds, each a few lines on its side and none on this branch:

- `exp-pc-main` `1533f755` and `exp-pc-store` `90151744`: `main` `29426291` and this branch's `2a064f1b` with one line in
  `crates/abi/src/sample.rs` (a block sample's `since`, the bell latency, carries the host PC's low 32 bits instead).
- `exp-align8-store` `c173d82a` and `exp-entry8-store` `2070d077`: `exp-pc-store` with the store's `place` reserving one
  word more in the hot zone and starting the hot copy one word later when that makes its body (`align8`), or its entry,
  the body's word 1 (`entry8`), 8-byte aligned.

The scratch readers that take the PCs apart are an experiment's, not a case. "Random" is `Random_nextDouble`'s hot copy
body (its word 0; the block is entered at word 1), mod 8; `-` where the build records no PC.

| run | build | case | Random | Monte Carlo | sparse |
|---|---|---|---:|---|---|
| `20261130-161325-9921` | `exp-pc-main` | `guest-scimark-sample` | 0 | 847 / 846 | 3330 / 3386 |
| `20261130-161325-c320` | `exp-pc-main` | the same | 0 | 841 / 841 | 3355 / 3483 |
| `20261130-163017-6e38` | `exp-pc-main` | the same | 0 | 843 / 843 | 3238 / 3246 |
| `20261130-163017-dd17` | `exp-pc-main` | the same | 0 | 844 / 844 | 3432 / 3545 |
| `20261130-163017-7f3a` | `exp-pc-main` | the same | 0 | 842 / 838 | 3963 / 3635 |
| `20261130-161325-b033` | `exp-pc-main` | the same | 4 | 931 / 932 | 3336 / 3212 |
| `20261130-161148-7ec3` | `main` | the same | - | 922 / 920 | 3657 / 3799 |
| `20261130-161325-49fd` | `exp-pc-store` | the same | 0 | 762 / 764 | 3282 / 3372 |
| `20261130-161325-63bd` | `exp-pc-store` | the same | 0 | 764 / 763 | 3255 / 3278 |
| `20261130-163831-e189` | `exp-pc-store` | the same | 0 | 755 / 758 | 3424 / 3224 |
| `20261130-163831-6193` | `exp-pc-store` | the same | 4 | 833 / 836 | 3320 / 3280 |
| `20261130-163831-bd91` | `exp-pc-store` | the same | 4 | 837 / 834 | 3562 / 3407 |
| `20261130-165102-4eb4` | this branch | the same | - | 833 / 833 | 3269 / 3314 |
| `20261130-164552-94ff`, `-9092`, `-ba81` | `exp-align8-store` | the same | 0 (forced) | 760 to 765 | 3182 to 3543 |
| `20261130-165743-0631` | `exp-entry8-store` | the same | 4 (forced) | 835 / 835 | 2952 / 2952 |
| `20261130-165743-949d` | `exp-entry8-store` | the same | cold | 792 / 818 | 2940 / 2934 |
| `20261130-163408-4658`, `-c793` | `main` | `guest-scimark` | - | 950 / 948, 950 / 952 | 3180 / 3161, 3324 / 3438 |
| `20261130-163408-d089` | `main` | the same | - | 858 / 859 | 3154 / 3145 |
| `20261130-163408-b8b4` | this branch | the same | - | 852 / 852 | 3242 / 3300 |
| `20261130-163408-2374` | this branch | the same | - | 777 / 779 | 3183 / 3380 |

## 1. Monte Carlo: a guard stub per call, and an 8-byte mode

The kernel is `MonteCarlo_integrate`'s loop: two calls to `Random_nextDouble` (`0x403a60`, page `0x403000`) from the
blocks at `0x404450` and `0x404458` (page `0x404000`), and the loop's test at `0x404466`. The calls are direct links
across a page, so on the store each enters `Random_nextDouble` through its guard stub; the returns go through the
dispatcher on both sides. Samples in the Monte Carlo windows (100 ms windows whose block samples are mostly these
blocks'), share of the windows' samples:

| | `main` slow (`9921`) | `main` fast (`b033`) | store slow (`49fd`) | store fast (`6193`) |
|---|---:|---:|---:|---:|
| Mflops | 847 | 931 | 763 | 834 |
| `Random_nextDouble` body | 63.0% | 65.1% | 56.9% | 60.0% |
| `Random_nextDouble` guard stub | 0 | 0 | 9.5% | 8.1% |
| the call blocks' bodies | 12.7% | 14.5% | 12.0% | 12.5% |
| the loop test's body | 8.3% | 3.5% | 7.5% | 3.3% |
| dispatcher (the two returns) | 15.1% | 16.3% | 13.2% | 15.2% |
| resident | 0.0% | 0.1% | 0.0% | 0.0% |

- **The cost.** The store's only new work is the stub: 8.0 to 9.5% of Monte Carlo's samples (eight store boots), none
  on `main`, every other share as `main`'s in the same mode. That is the gap in each mode, about -10%: 755 to 765 against
  841 to 847 sampled, 833 to 837 against 920 to 932; on the Mac mini 870 against 968 and 769 to 775 against 851.
- **The mode.** The two runs of a boot always agree (847/846, 931/932), though each run is a new process with new data
  pages: what decides it is fixed for a boot, as the placed code is. In every boot `Random_nextDouble`'s, the second call's and the loop
  test's hot copies keep their distances (`0x100`, `0x124`; the first call's is `0x290` or elsewhere), shifted as a whole by
  4-byte multiples (the hot zone packs words). The 11 sampled boots that record PCs split exactly on `Random_nextDouble`'s hot body mod 8: 0 (its entry
  at 4 mod 8) in all 8 slow ones, 4 (entry 8-aligned) in all 3 fast ones, on both sides. Forcing it confirms the direction:
  `align8` puts every hot body at 0 mod 8 and reads 760 to 765 in three of three boots; `entry8` puts entries on 8 bytes
  and reads 835 where `Random_nextDouble` kept its hot copy (`0631`). In the fast mode the loop test's samples (the
  words after its `fcmpe`: `axflag` and the `sbc` that counts) drop from 7.5-8.3% to 3.3-3.5% and `Random_nextDouble`'s
  body takes about 6% less time (`b033` against `9921`); `Random_nextDouble` stores the generator's indices and a table word that its next call
  loads, so a PC-indexed predictor (memory dependence, branch) is one possible mechanism; none is shown here.

## 2. Sparse: no store cost

`SparseCompRow_matmult`'s inner loop is one block, `0x4040e0`, linked to itself on its own page: 11 A64 words from its
entry to the `b.gt` back (two loads, `fmul`, `fadd`, the index update, the compare), run from its hot copy. In every
sampled boot on both sides its samples sit on the same words (the `fmul` at `0x18` 71 to 75% of the block, the `subs` at
`0x28`, the first word after the loop's `b.gt` at `0x30`, the row's `str` at `0x40`), and the row loop (`0x4040c0`) the
same; every sample of the two blocks (44,538 to 51,873 a boot) is in a hot copy: none in a guard stub, a cold copy, a
probe or the dispatcher. fexc is the same on both sides (no change under `tools/fexc` or `third_party` between
`29426291` and this branch).

- `main`'s code reads 3145 to 3963 here and the store's 3183 to 3562, the store inside `main`'s range; within one boot
  the two runs differ by up to 9% (3963 / 3635, 3424 / 3224), so sparse moves with each run's data, not only with the
  boot's code. By the inner loop's hot body mod 8, boots at 0 read 3182 to 3963 (20 runs, mean 3421) and at 4 read 3212
  to 3386 (8 runs, mean 3294): perhaps a small alignment term, far inside the per-run spread.
- Run cold, the loop is much slower: `entry8` left both sparse blocks and `LU_factor`'s without hot copies (a defect of
  that hack, not traced) and read 2934 to 2952.

## 3. What would fix it

- **Monte Carlo's stub is (b)**, the check that falls into the body ([u6-locks.md](u6-locks.md) section 3 (b),
  [u7-small.md](u7-small.md) section 4: designed, not built). The stub is the call link's: `b stub`, nine words with one
  load, `b entry`. (b) keeps one taken branch, as `main`'s plain link, plus its six words; its bound here is the stub's
  whole share (8 to 9.5%), its estimate a third to two thirds of that. Nothing narrower fits: a call into another page is
  what the guard is for.
- **The mode has a cheap rule: start each hot copy's entry on 8 bytes** (pad the hot zone by one word when the entry
  would fall at 4 mod 8). On Monte Carlo it is worth about 10% on either side (store 763 to 835, `main` 845 to 931), the
  same size as the stub. The few-line version tried here (`exp-entry8-store`) is not it: it lost hot copies for other
  blocks (the sparse loop ran cold in both boots, `Random_nextDouble` in one; 4.8% of `0631`'s Monte Carlo samples in
  the resident), so the rule needs the hot zone's word-0
  sharing (a hot copy's word 0 is the copy before's last word) handled as a design, then the full guest set on the Mac
  mini, since an alignment that helps one loop can cost another. Not built.
- **Both sides pay the returns through the dispatcher** (13 to 16% of Monte Carlo's samples): not the store's, but the
  next cost on this kernel once the stub is gone.
