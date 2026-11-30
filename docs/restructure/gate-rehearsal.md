# Gate rehearsal at 8c2ae5c4 (unified-store), mosaic, 2026-11-30

Nothing fixed, nothing committed. FEX cloned at pin 22cd3b5c into gate-wt (untracked).
Reruns "alone" = the failing family cases rerun once with `-k` on the M2.

## Runs
| run | machine | families | result |
|---|---|---|---|
| 20261130-081049-dd79 | M2 Max (gate-wt) | unit (no rust-afp), static, interp, correctness, diag, smp, bench | 28936 passed, 774 skipped, 12 expected-fail, 1 known-bug-passed, 0 failed |
| 20261130-081249-0d86 | M3 (~/Documents/natemu-gate-rehearsal) | devices, fp, rust-afp (the `-k` also pulled in rust-fp unit) | 5181 passed, 250 skipped, 202 excluded (nan-results, by design), 0 failed |
| 20261130-081441-7cb6 | rented M4 | system, faults, io, boot, programs | 81 failed, 73870 passed, 268 skipped |
| 20261130-084903-acb1 | M2 (moved at orchestrator request) | boot, io, programs | 3420 passed, 0 failed (programs 61 units/3144 items, io 19, boot 20) |
| 20261130-085811-74af | M2 | system, faults (run in addition: M4 queue was long) | 55 failed, 70476 passed, 268 skipped |
| 20261130-092742-1781 | M2 | rerun of failing system cases | 53 failed (all guard-stub-records/k1-c4/k1-c3@3/frame-randomization*), pic-and and shared-flush-store passed |

Per family: unit, static, interp, correctness, diag, smp, bench, devices, fp, boot, io, programs, faults: no failure.
system: failures below (the only failing family). smp (incl. kicks, contain) and static/stack pass on this commit.
M2 known-bug-passed: block-abandoned-worker-retire-timeout (remove from known-bugs.toml). Expected-fails in correctness as before.
The rented M4 faults family had in-run failures that passed on the retry (cases listed as passing at the end); the
rented-M4 run also ran boot/io/programs, duplicated on M2; all pass on both.

## Failures (system family), each on M2 and M4 unless noted
1. **guard-stub-records** (40 items: `two-system/*`, `system-then-code/*`): M2 `-74af`, M4 `-7cb6`, M2 rerun `-1781`.
   First error: `driver exit 1: owner 0: NATEMU_GUARD_STOP_TEST: layout 1: 3 or 4` (and `layout 2`).
   OLD-DESIGN EXPECTATION: `crates/host/src/execution.rs:6047` accepts only layouts 3 and 4 (comment: "Layouts 1 and 2 checked the
   private placement order, gone"); the test still passes layouts 1 and 2. Deterministic. (Passed at U1 per ladder-u1.)
2. **frame-randomization, frame-randomization-1** (`tables-{after,before,last-after}-ctlb-load-cpl0`): same three runs.
   First error: `fault reached ['0x0',...], expected [13,0,0,1048594]` (a CPL0 load of the code TLB block expected #GP).
   OLD-DESIGN EXPECTATION: `crates/host/src/memory.rs:454` (U6) now maps the code TLB block in the supervisor space too (for the
   global-page guards, `cache::GTLB`); `tests/system/run_frame_randomization.py` still expects it unmapped at CPL 0.
3. **k1-c4** (`k1-regions@4 (max-block 1)`): M2 `-74af`, M2 rerun `-1781`, M4 `-7cb6`. First error:
   `cpu0 regions [2, 0] cross=6 links=30208 copies 4022, flushes 2, code used 0x281358`; rerun adds
   `last code by CPU in regions [1,1,1,0], region-1 checked edge by CPU [False x4] (want the fill ended in region 1, an edge there)`.
   Deterministic across 3 runs on 2 machines, values vary slightly. Likely an old-design expectation of the 4-vCPU two-region
   store layout (it expects per-vCPU regions, the store is now shared); needs a look: flushes 2, only 2 regions used, no edge in
   region 1. Not a flake. Classify: old-design expectation, possibly prototype defect if the region-1 edge should exist.
4. **k1-c3@3**: M2 `-74af`: `page-counts@3 cpu1: 50 more blocks added (hits, walks) (52, 0), want (50, 0)`; M4 `-7cb6`: `(51, 0)`;
   M2 rerun `-1781`: `k1-pic-now@3: cpu0 (instances, checked links, local links) (6, 2, 0), at least (1, 0, 1)`. A different counter
   fails each time, always a 3-vCPU link/hit counter off by a little. LIKELY PROTOTYPE DEFECT (or counters racy under sharing):
   hits are 1-2 over, a local link is not made. Related to the ladder-u1 "re-check once U3 lands" list (k1-page-counts).
5. **pic-and**: M2 `-74af` only. `and: FAIL ... cpu1 (instances, checked links, local links) (14, 5, 1), at least (6, 2, 2)`.
   FLAKE: passed on M4 and when rerun alone (`-1781`). Same counter family as 4 (local links short); the same race may be behind both.
6. **shared-flush-store** (`flush-store/store-gen-rolled-dma: barrier_requests=0, want >= 1`): M2 `-74af`, M4 `-7cb6`.
   FLAKE by the rule (passed alone on M2, `-1781`), but it failed in both full runs: timing-dependent under load. Ladder-u1 lists this
   sub-case as U2's (rollover); suspect a race in the roll barrier.
7. **M4-only kicks failures: k2-stifirst, k2-sysfast, k2-repbulk, k2-repmovs, k2-verw, k2-swapgs** (`only 4 taken`, `kicks-events:
   16 interrupts, 0 outside CPL 3`, `stop reached ... at_rep`, `only 23 stops`): M4 `-7cb6` only. All pass on the M2 (`-74af`).
   ENVIRONMENTAL (the rented M4's throttled host kicker; ladder-u1 saw `k2-sysfast` pass on one machine and fail on another). Not
   rerun alone on the M4.

## Notes
- The `-k` for M3 matched `fp` in unit tests, so rust-fp ran there too (extra coverage; rust-afp[afp=True] 5 passed, 243 skipped by design).
- bench `--gate` selects only `census-check` (1 case, passed).
- M3 disk stayed above 2.8 GB; checkouts left: M4 `~/natemu-gate-rehearsal`, M3 `~/Documents/natemu-gate-rehearsal`, bundles `~/gate-rehearsal.bundle`.
