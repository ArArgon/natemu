# U5 baselines of `main` and the S2 to S3b attribution

Part of [kde-desktop-plan.md](../restructure/kde-desktop-plan.md) U5 (the loop's baseline) and U0 finding 3 (the staging costs of
S1-S3b, compared from stored runs first). All numbers are from `tools/natemu-test` cases on the Mac mini M4
(machine id `432FA525-…`), November 27-30, 2026. Nothing here mixes machines.

## 1. `main` baselines for the iteration loop

`main` is `29426291`, code-identical to `e5b3cf39` (29426291 adds only docs). Stored runs at `e5b3cf39` were reused
where the case and options match; a run's commit comes from its checkout's reflog at the run's start (`run.json` has no
commit): `~/natemu-m1-low-cr3` moved to `e5b3cf39` at 15:26:28 on November 27 and never moved again, and its later runs
report the same `natemu` build hash (`f65a93df…`). Only `desktop-kde-browser-profile` had no stored run at that commit;
it was run at `29426291` in a new checkout (`~/natemu-ubase`, cloned from a bundle of `main`).

Selections, as the S-steps ran them: guest benchmarks through `--tier bench` with their `family.toml` node ids
(4 vCPUs through `TESTKIT_BENCH_VCPUS=4`, today `--set machine.vcpus=4`, as the runs' `vcpus` fields show), the desktop case through
`tools/natemu-test run tests/bench -k "desktop-kde-browser-profile and not warm"` (the `perf` and `profile` residents).

| case | vCPUs | run id | checkout (M4) | commit | date | headline |
|---|---|---|---|---|---|---|
| `guest-build` | 1 | `20261127-153100-7c60` | `~/natemu-m1-low-cr3` | `e5b3cf39` | Nov 27 | pass 1 7.075 s, pass 2 5.522 s, total 15.044 s, cold exits 54 |
| `guest-build` | 4 | `20261127-152634-3439` | `~/natemu-m1-low-cr3` | `e5b3cf39` | Nov 27 | pass 1 3.501 s, pass 2 2.158 s, total 8.342 s, cold exits 16 |
| `guest-hackbench` | 4 | `20261127-152634-3439` | `~/natemu-m1-low-cr3` | `e5b3cf39` | Nov 27 | 3.100 / 3.587 s, total 8.876 s |
| `guest-hackbench` | 4 | `20261127-153225-307f` (repeat) | `~/natemu-m1-low-cr3` | `e5b3cf39` | Nov 27 | 3.208 / 3.457 s, total 8.868 s |
| `guest-locks` | 4 | `20261127-152634-3439` | `~/natemu-m1-low-cr3` | `e5b3cf39` | Nov 27 | 5.545 / 5.841 s, total 13.581 s |
| `guest-locks` | 4 | `20261127-152815-e04a` (repeat) | `~/natemu-m1-low-cr3` | `e5b3cf39` | Nov 27 | 6.026 / 5.497 s, total 13.746 s |
| `speedometer-natemu` | 4 | `20261127-155550-6ef8` | `~/natemu-m1-low-cr3` | `e5b3cf39` | Nov 27 | 3.16 (boots 3.23, 3.03, 3.16; geomean 321.2 ms) |
| `desktop-kde-browser-profile` | 4 | `20261130-014520-72d5` | `~/natemu-ubase` | `29426291` | Nov 30 | boot 1 291.22 s, Speedometer 3.00 ± 0.62, `cpu_ns` 524.0 vCPU-s |

The desktop run's rows: `session:idle-ready` 27.51 s, `app-chromium-1:start` 8.14 s, `app-chromium-2:start` 3.91 s,
`app-firefox-1:start` 9.19 s, `app-firefox-2:start` 4.59 s, `app-chromium-3:start` 5.08 s. Its build is the one the
stored `e5b3cf39` runs measured: `natemu` `f65a93df…` and the `perf` resident `5ddeb99b…` (as in
`20261127-160816-a5d2`). Its buckets are in section 2's table (column `main`).

A first run, `20261130-013825-07f8` (295.93 s, Speedometer 2.97, `app-chromium-1:start` 10.12 s), is **not** the
baseline: Spotlight indexed the fresh clone during it (`mds_stores` 444%, Tailscale 177%), and the host's compile time
per fexc answer, which no natemu change moves, was 13.6 µs against 12.3 µs in the second run. The second run was
started once the machine was quiet (`mediaanalysisd` at about 100%, as in most stored runs).

**Known noise on the M4** (repeated runs of one build; the pairs at other commits are reused as the case's noise, per
AGENTS.md):

- `guest-build`, 1 vCPU: 16.767 / 16.800 s total (`20261129-202344-3e5c` / `-202402-5bb6`, `cc6d0eaf`), pass 1 and
  pass 2 within 0.07 s. Under background load (fseventsd at 150-190%) four runs of one build spread 15.85-16.89 s
  (`20261126-0521*`, `~/de-profile`). No repeat at 4 vCPUs.
- `guest-hackbench`, 4 vCPUs: the pair above, pass 1 3.100 / 3.208 s, pass 2 3.587 / 3.457 s.
- `guest-locks`, 4 vCPUs: the pair above, pass 1 5.545 / 6.026 s, pass 2 5.841 / 5.497 s (the noisiest guest case,
  about ±0.25 s).
- `speedometer-natemu`: no repeated run; the three boots inside one run spread 3.03-3.23.
- `desktop-kde-browser-profile`: two pairs. `91fe2a1b` (`20261127-034301-c5cc` / `-034859-a9c8`): boot 1 280.51 /
  278.49 s, Speedometer 3.04 / 3.17, `session:idle-ready` 25.30 / 27.17 s, `app-chromium-1:start` 8.57 / 7.94 s,
  `app-firefox-1:start` 9.10 / 8.99 s; buckets within 2 s (`guest` 172.07 / 170.25 s, `pool` 46.59 / 44.83 s).
  `f27e293f` store off (`20261129-184952-fed4` / `-191345-8b76`): 417.92 / 420.52 s, Speedometer 1.31 / 1.39, `guest`
  227.36 / 231.55 s, other buckets within 1.5 s. So boot 1 moves about ±1.5-2.5 s, a bucket about ±2 s (`guest` ±4 s),
  a cold row about ±0.6 s and `session:idle-ready` about ±2 s between identical builds.

## 2. The S2 to S3b slowdown, from stored runs

### The runs

| step | code commit | run id | where it is now | boot 1 | Speedometer | `cpu_ns` (vCPU-s) |
|---|---|---|---|---|---|---|
| `main` | `e5b3cf39` (`29426291`) | `20261130-014520-72d5` | M4 `~/natemu-ubase` | 291.22 s | 3.00 | 524.0 |
| S1 | `da3adf70` | `20261128-140614-72ce` | M4 `~/natemu-p2-store` | 305.85 s | 2.75 | 584.6 |
| S2 | `b0608974` | `20261128-160034-f2bc` | **gone**: not on the M4 or in its archives | 311.54 s | 2.78 | 584.8 |
| S3 | `9ab75058` (checkout `bb85f797`, docs on top) | `20261129-193235-63b6` | x86 box `~/m4-archive/natemu-bisect-s3-runs` | 359.11 s | 2.26 | 718.1 |
| S3b | `ed076fc8` (checkout `fd5806fb`, docs on top) | `20261129-192456-e386` | x86 box `~/m4-archive/natemu-bisect-s3b-runs` | 334.56 s | 2.45 | 658.0 |
| S4a store off | `f27e293f`, `NATEMU_STORE_OFF=1` | `20261129-191345-8b76` | M4 `~/natemu-p2-store` | 420.52 s | 1.39 | (counter broken) |
| S4a store off, `invalidate_own` fixed | `cc6d0eaf` | `20261129-194110-5305` | x86 box `~/m4-archive/natemu-perf-s4a-runs` | 338.59 s | 2.43 | (counter broken) |

- **S2's run folder no longer exists** (it was not archived; S2's `guest-build` run `20261128-155920-07d8` neither).
  Its numbers below are the ones the plan recorded from it (S2 section): `cpu_ns`, boot 1, rows, and the buckets
  `guest` 191.44 s, `link` 36.86 s, `patch` 7.68 s, `tlb` 1.16 s, `relink` 0. Its other buckets are unknown; since
  S2's `cpu_ns` matches S1's within 0.2 s and the recorded buckets net out to −0.35 s, the rest is taken as S1's
  (inferred).
- **The S3 run is contaminated.** Its unit recorded foreign load (Tailscale's network extension at 179%, fseventsd
  161%, Spotlight's `mds`, `mds_stores`, `mdworker` 164% together). The host's compile time, which no S-step changed,
  is the canary: fexc per compile is 12.2 µs at S1, 12.7 µs at S3b and at `5305`, and 16.7 µs at S3 (+31% on S3b's).
  So S3's absolute times are inflated, and S3 → S3b differences are not used as S3b's cost. S3's *shape* (which
  buckets grew against S1) is used: `tlb`, `delivery` and `system` grew 3-8× there, far beyond a 31% inflation.
- The S3b and S4a runs also ran next to fseventsd at about 190% (the run archive copying); S1 ran next to `spindump`
  at 86%. Their compile canaries agree within 4%.
- `cpu_ns` of the S4a runs is reported as 1.2-2.1 s (a reporting defect of those builds); their bucket seconds are
  intact.

### Wall time

Boot 1 rose 28.7 s from S1 to S3b (23.0 s from S2, 43.3 s from `main`). By window (measured, S1 → S3b):
`session:idle-ready` 27.15 → 33.88 s (S2 already 31.15 s), `app-firefox-1:settle` 19.18 → 27.20 s, `app-chromium-2:settle` 9.82 → 6.67 s, the
Speedometer window `app-chromium-3:settle` 90.32 → 90.42 s, and the time outside the report's windows 85.4 → 104.8 s.
The cold start rows did not move beyond noise (`app-chromium-1:start` 8.47 → 8.20 s, `app-firefox-1:start` 10.36 →
9.99 s). The two settles that grew are mostly *halted* time (`session:idle-ready` +20.8 halted vCPU-s for +6.1 busy;
`app-firefox-1:settle` +25.8 halted for +6.3 busy): the guest waited longer, not only worked more. `5305` (S4a store
off) repeats S3b's windows within noise (33.09 s, 27.27 s), so the shape belongs to S3/S3b, not to one run.

### Buckets (boot 1, vCPU-seconds; counts in millions)

| bucket | `main` | S1 | S2 | S3 (loaded) | S3b | `5305` | S2 → S3b | what moved |
|---|---|---|---|---|---|---|---|---|
| `tlb` (CR3 loads, global flushes) | 4.41 | 4.45 | 1.16 | 22.34 | 19.39 | 19.72 | **+18.2** | 18.1 → 76.3 µs per CR3 load; loads 0.243M → 0.251M |
| `delivery` (#PF and other IDT deliveries) | 2.97 | 2.99 | (2.99) | 23.66 | 17.26 | 18.98 | **+14.3** | `k1.page_fault_us` 1.09 → 15.26 s: 0.36 → 5.14 µs per #PF; #PF 2.98M → 2.97M |
| `guest` | 171.36 | 174.51 | 191.44 | 228.52 | 202.85 | 206.05 | **+11.4** | entries 238.5M → 259.5M; misses 128.5M → 152.3M |
| `pool` | 44.96 | 47.16 | (47.16) | 52.44 | 57.61 | 47.23 | +10.5 | calls 26.5M → 29.6M, 1.78 → 1.95 µs each; not at `5305` |
| `system` (INVLPG, MOV CR, …) | 5.41 | 5.78 | (5.78) | 16.58 | 15.50 | 14.33 | **+9.7** | `k1.invlpg_us` 1.68 → 11.08 s: 1.35 → 8.69 µs per INVLPG; INVLPGs 1.25M → 1.28M |
| `host` | 95.75 | 107.08 | (107.08) | 135.45 | 111.69 | 110.22 | +4.6 | translations 12.89M → 13.43M (answers from memory +0.58M) |
| `shadow` + `abort` | 53.85 | 58.17 | (58.17) | 68.28 | 62.76 | 61.59 | +4.6 | count 45.4M → 45.1M (per-call +8%) |
| `link` | 37.87 | 40.19 | 36.86 | 42.60 | 39.40 | 39.24 | +2.5 | count 63.0M → 60.5M |
| `fetch` | 4.44 | 3.91 | (3.91) | 6.02 | 6.01 | 5.64 | +2.1 | count 50.1M → 54.7M |
| `patch` | 7.48 | 9.43 | 7.68 | 8.82 | 8.81 | 7.82 | +1.1 | |
| `revalidate` | 3.04 | 5.70 | (5.70) | 7.45 | 6.72 | 6.70 | +1.0 | count 83.9M → 140.6M |
| `miss` | 22.80 | 21.34 | (21.34) | 23.81 | 22.27 | 23.79 | +0.9 | count 128.5M → 152.3M |
| `lookup` | 23.56 | 55.90 | (55.90) | 51.39 | 45.70 | 48.59 | −10.2 | 170 → 130 ns per lookup |
| `shootdown` | 1.52 | 2.09 | (2.09) | 1.98 | 0.38 | 1.59 | −1.7 | |
| `relink` | 8.57 | 8.91 | 0 | 0 | 0 | 0 | 0 | count 16.0M at `main` |
| all buckets | 521.8 | 583.4 | 584.8 | 728.8 | 654.0 | 647.4 | +69 | |

(Parenthesised S2 values are S1's, see above. Every other row moved by less than 0.5 s.)

### Attribution

1. **S3's L1 invalidation by scan: about +42 vCPU-s** (`tlb` +18.2, `delivery` +14.3, `system` +9.7).
   - *Measured:* the three buckets' growth matches, within 0.3 s, the growth of the K1 timers inside them (`k1.tlb_us` +14.9 s
     against S1, `k1.page_fault_us` +14.2 s, `k1.invlpg_us` +9.4 s), while the event counts (CR3 loads, #PF, INVLPG)
     stay within 5%. The cost per event grew 4×, 14× and 6×. It is present at S3 (larger, under load), at S3b and at
     `5305`, and absent at S1 and at S2 (`tlb` 1.16 s; S2's `delivery` and `system` were not recorded).
   - *Inferred, from the code at `ed076fc8`:* S3 removed `Block::lnext`/`LINEAR_HEADS` (the per-linear-page block
     chain) and moved L1 state into `L1_PAGES`/`L1_GLOBAL_PAGES` filters with `L1_LISTS`. `cache::invlpg`, which serves
     INVLPG and every #PF, now scans every listed L1 entry of every active L1 table and reads each entry's block record
     (`block_by_id`) whenever the page filter hits, and also calls `study::clear_cr3_evicts_at`. `tlb(false)` on a CR3
     load walks the lists to keep guarded and global entries. A #PF is the common case: about 3M per boot.
2. **`guest` +11.4 vCPU-s** (S2 191.44 → S3b 202.85 s; 5305 206.05 s).
   - *Measured:* more entries into generated code (+21M) and more dispatcher misses (+23.8M) and revalidations
     (+56.7M) than S1; the per-entry guest time is about the same (0.73 → 0.78 µs).
   - *Inferred:* blocks emptied from L1 by item 1 are found again through the dispatcher (more misses and
     revalidations, each a trip through generated dispatch code charged to `guest`), and S3 removed A1's low-CR3 plain
     links (`enter_low_cr3`), so low-switch-rate periods also take checked transfers. The run data cannot separate the
     two; an exit-form count (U5's counters) would.
3. **`pool` +10.5 vCPU-s, S3b only, unconfirmed.**
   - *Measured:* 3.1M more pool lookups than S1 and 2.4M more than S3, with 0.58M more host translations answered from
     memory; slower per call.
   - *Inferred, weakly:* S3b's barrier resets every vCPU's private cache together, so each reset is followed by every
     vCPU's refill through the pool. But `5305`, which carries S3b's barrier, is back at S1's level (47.23 s, 26.2M
     calls), and the counters that would show resets by cause (`barrier_epoch`, capacity flushes) are not in these
     reports. It may be run-to-run variation (the noise pair spread is 1.8 s, so it is beyond noise, but there is no
     repeat of S3b).
4. **Offsets:** `lookup` −10.2 vCPU-s against S1 (130 ns against 170 ns per lookup; S2's value is unknown, so this may
   partly be S2's), `shootdown` −1.7.
5. **S3b's own mechanisms** (`away` stores at every host exit and wait, `SPLIT_GEN` seqlocks, `Mem::check` replay) show
   no bucket of their own beyond noise: S3b's `stop` is +0.35 s, `host` per translation is unchanged (6.2 µs), and
   `shadow`/`abort` (+4.6 s against S1, 8% per call) is the same at `5305`. *Inferred:* their cost, if any, is inside
   items 2-3 and `shadow`/`abort`. The S3 → S3b comparison that would isolate them is unusable (S3's run was
   loaded).

The wall-time loss is smaller than the vCPU time (+23 s against +73 vCPU-s on 4 vCPUs), and lands mostly in the two
settle windows as extra halted time; item 1's work runs on the vCPU that takes the #PF, INVLPG or CR3 load, so it
lengthens the critical path of single-threaded phases (startup of the session and of Firefox) more than parallel ones.
*Inferred.*

### `main` → S1 (measured, both runs stored)

Boot 1 291.22 → 305.85 s (+14.6), Speedometer 3.00 → 2.75, `cpu_ns` +60.6 vCPU-s. `app-chromium-1:start` (8.14 → 8.47 s) and
`session:idle-ready` (27.51 → 27.15 s) moved within noise, `app-firefox-1:start` did not (9.19 → 10.36 s).

- `lookup` +32.3 vCPU-s: 74 → 170 ns per lookup at about the same count (320M → 330M). *Inferred:* S1's
  `shared::Table` lookup (remixed hash, tag and readiness checks, `PAGE_GENS` validation) in place of `main`'s.
- `host` +11.3: 2.82M → 3.50M fexc compiles (+24%) for about the same translations (12.72M → 12.89M), fexc +8.0 s.
  *Inferred:* S1's separate template and execute matches compile again blocks that `main` reused.
- `revalidate` +2.7 (29.4M → 83.9M walks), `shadow` + `abort` +4.3, `guest` +3.2, `link` +2.3, `pool` +2.2, `patch`
  +2.0. `tlb`, `delivery` and `system` are unchanged (4.41 / 2.97 / 5.41 s at `main`).

So of the 134 vCPU-s and 43 s of boot 1 between `main` and S3b, S1 accounts for about 61 vCPU-s (lookup and compiles),
S2 for about 0 (its checked links' `guest` +16.9 paid for by the relink, TLB, link and patch savings), and S3-S3b for
about 73.

### S1 → S2 (recorded in the plan; folder gone)

`guest` +16.93 vCPU-s (D3's checked links: the dispatcher slot plus the guard stub), offset by `relink` −8.91, `link`
−3.33, `tlb` −3.29 and `patch` −1.75; `cpu_ns` +0.2; boot 1 +5.69 s, `idle_desktop_s` +4.0 s. *Measured* (the plan's
S2 numbers); mechanism as U0 finding 1 states. No other bucket can be checked.

### S3b → S4a store off

- `8b76` (`f27e293f`, the full `INDEX` scan in zero-store `invalidate_own`), measured against S3b: `shadow` +112.9,
  `irq` +51.1, `place` +15.8, `miss` +13.3, `stop` +12.2, `shootdown` +10.1, `link` +9.1, `guest` +28.7 vCPU-s; boot
  1 +86.0 s, Speedometer 2.45 → 1.39. `tlb`, `delivery` and `system` fell by 8.7, 9.2 and 6.1 s. All of it is the scan
  (the `5305` fix removes it).
- `5305` (`cc6d0eaf`, scan fixed): boot 1 +4.0 s (within twice the noise), Speedometer 2.43 (2.45). Buckets within
  noise except `pool` −10.4 (item 3) and `guest` +3.2, `lookup` +2.9, `delivery` +1.7, `miss` +1.5. S4a store off is
  S3b.

## 3. What this means for U5

- The baseline for the loop is the table in section 1; `main`'s desktop buckets are the `main` column above.
- Against `main`, the shared base S1-S3b carries, on the desktop: S1's lookup (+32 vCPU-s) and extra compiles (+11);
  D3's checked links (S2, `guest` +17, offset there by the relink and TLB savings, which `main` still pays: `relink`
  8.57 s); S3's invalidation scans (item 1, about +42) and item 2 (`guest` +11). Item 1 is not a cost of sharing, and
  U1-U3 replace the code it sits in, so the prototype's `tlb`, `delivery` and `system` buckets and `k1.tlb_us`,
  `k1.page_fault_us`, `k1.invlpg_us` are the first numbers to check against `main`'s (4.41, 2.97, 5.41 s).
- U5's counters should report resets by cause and pool calls per reset, so that item 3 can be confirmed or dropped,
  and transfers by exit form, so that item 2 can be split between L1 refills and checked links.

## Repeats of `main` on the M4 (November 30, 04:33)

Same checkout `~/natemu-ubase` at `29426291`, nothing else running:

- `guest-build` at 4 vCPUs, run `20261130-043254-8368`: 3.46 / 2.168 s (stored `20261127-152634-3439`: 3.501 / 2.158 s).
  Noise about ±0.04 s a pass.
- `speedometer-natemu`, run `20261130-043304-f6a1`: score median 3.344 (boots 3.344, 3.402, 3.306), geomean 304.3 ms
  (stored `20261127-155550-6ef8`: 3.157, boots 3.03-3.23). Between days the median moved by 0.19 (6%), more than either
  run's boot spread: compare a prototype's Speedometer with a `main` run of the same day.

## More repeats of `main` (November 30, 07:03)

Same checkout `~/natemu-ubase` at `29426291`:

- `desktop-kde-browser` (plain build), run `20261130-070253-a81a` against `20261130-035146-91bc`: boot 1 278.11 against
  288.77 s (a 10.7 s spread between identical builds, much more than the ±2.5 s taken from the `perf` pairs),
  `session:idle-ready` 23.94 / 26.24 s, `app-chromium-1:start` 7.816 / 7.786 s, `app-firefox-1:start` 9.404 / 9.031 s,
  Speedometer 3.11 / 2.97. So the plain case's boot 1 noise is about ±5 s, a session row about ±1.2 s, a cold start
  about ±0.2-0.4 s, Speedometer about ±0.07.
- `speedometer-natemu`, run `20261130-070734-061c`: 3.238 (boots 3.290, 3.223, 3.238), against 3.344 at 04:33: the
  same day's `main` is 3.24-3.34.
