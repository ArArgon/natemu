# A faster KDE desktop: plan

Status: draft 6 (patched after code audit, November 27, 2026), with [kde-desktop-spec.md](kde-desktop-spec.md): the goal and what today's numbers
do and do not show (1, 1.1), the deliverables and barriers (2), the testing and benchmark cadence (3), management (4) and
the combined code store's requirements R1-R7 and decisions D1-D14 (5). Nothing here starts before the owner agrees.
Branch names are local; nothing is pushed without the owner. When the owner agrees, both documents become the first
commit of the implementation line, with `shared-code-plan.md` reconciled from `mmio-flush-return` (chunk 5 and MMIO return),
`shared-code-regions` (`13cd1ae1`, chunk 2 review and M2 Max replication), `shared-tail` (`73a8b354`, chunk 3 as-built and
paired-stop sweeps), and `tail-owned-recovery` (`e366e24f`, private-cache prerequisite, dropping its draft placeholders).

**Goal:** the KDE desktop scorecard clearly better than `main` at M1, better again at M5, cold first, with no standing
benchmark worse except an accepted trade-off.

**Architecture:** land P1 + P3 + caps once their crash is fixed; measure what the cold rows spend their time on and
choose the next investment; by default bring the code store's four branches onto that base as one line and build the
store in steps, pooled between the barriers M4 and M5.

**Tools:** Rust (`crates/abi`, `crates/runtime`, `crates/host`), `tools/natemu-test` for every test and number, the Mac
mini M4 for numbers, the M2 Max, M3 and rented M4 for builds and correctness runs, the x86 box for amd64 builds and the
KVM reference.

Each step names its **base**, **work**, **tests** (each new check shown to fail when it should) and **done when**; a
decision run is named where a step decides something. Tripwires, smoke runs and barriers follow spec section 3. Sizes
are estimates of changed code lines, provisional until the barrier, the tail's stop oracle and S6's patch ownership are
designed.

---

## M1 Base landed, next investment chosen (a barrier)

### L0 The work branch

A new work branch `m1` from `b39c4393`. (`land-kde1-fix` stays where it is: `f498d2e5`, an earlier stage.)
`land-kde1-gate` stays at the gated `b39c4393` until `m1`'s exact tip is gated.

### L1 The crash's cause — done

Spec section 6: `diag-badstop` `e02b84ea`, run `20261126-215633-c8dc` on the M4: kind 3, a live guarded owner with a
24-byte body, the PC in its stub, `block_at` finding nothing. The two earlier halts used the first diagnostic
(`01ae36a1`) and are not evidence either way.

### L2 The fix and its regression

- **Work:** `block_at` finds the record whose executable extent (guard stub, code, hot copy) holds the PC, by a search
  keyed on extent starts rather than code addresses with a fixed lookahead; the step slot, hot copies and dead owners are
  found as before.
- **Files:** `crates/runtime/src/cache.rs` (`block_at`, filing); a K1 program in `tests/system/run_k1.py`.
- **Tests:** K1 `guard-stub-records`, two layouts: a short guarded block followed by two records without code; and one
  followed by a record without code and then real code at the next aligned address. In each, the PC hint missed and
  guards on (not the PIC stop mode); an exact SGI at every reachable stub word on a guard hit and a miss and at the body's
  first word; the observed stop address and banked state equal to a stop at the entry. The case asserts its layout and is
  shown to fail with the old search.
- **Then, predeclared:** six desktop case runs on the fixed build (three of each desktop case, on the M2 Max and the M4),
  every one counted; any `BAD_STOP` fails L2.
- **Done when:** the K1 case passes and fails as stated, the six runs are clean, the record is in
  `frame-keyed-plan.md` section 12.

### L3 The desktop cases: strict, and plain-build variants

- **Work:** `desktop-kde-profile` and `desktop-kde-browser-profile` already fail when the driver does not reach its end or
  a phase has no windows (the crashed runs of November 26 did). Check the remaining conditions (a missing row, a phase
  timeout, a failed VM exit, a session that never reaches idle) and add only those missing; add one that a UI action took
  effect (the window's geometry or the active window after it: KWin may return from a switch without switching). A
  test-framework change: each added check shown red once on a broken input, the UI check on a no-op action with complete
  markers. Then apply the checks offline (`run_desktop.py`'s `analyse`) to the stored base runs before reusing them.
  Add plain-build variants of both cases (ordinary resident, no request log; spec 3.1), each run once to show it reports
  every row.
- **Files:** `tests/bench/run_desktop.py`, `tests/bench/family.toml` (desktop suite).

### L4 Guard-cost, chosen before the scorecard (a decision run)

- **Work:** the guard local-skip commits on `m1` after L2. Its cold Chromium start (`desktop-kde-browser-profile`) and
  `guest-build` against L2's commit, by the noise rule (spec 3); L2's six predeclared runs repeated on it. It joins `m1`
  only if it is better beyond noise on both and crash-free; inconclusive leaves it out. (Note: if M2–M5 proceeds, S2
  disables cross-page guarded links for shared-capable blocks per D3, so local-skip is an M1 gain unless a
  generation-aware guard is built later.)

### L5 The barrier's numbers and the next investment

- **Scorecard** (spec 3.1): `m1`'s tip against the stored base runs at `b168570a` (`84bd`, `fd58`), the existing desktop
  cases and their `-warm` variants; a row's noise from its stored repeats, one more base run only for a row with none;
  the cold start rows that make "clearly better" confirmed with L3's plain-build cases, one run a side.
- **Breakdown** (`perf` build, the same runs): on each cold start row, host time by request kind (first-seen
  compilation and admission, repeated requests, device I/O); requests and placement for blocks a peer held live,
  counted at request time by a diagnostic counter that applies D1's execute rule (the request trace alone cannot tell),
  or marked unknown; CR3 load and refill cost in the serial
  stretches; the trace's dropped records checked. Each candidate investment (the store, a bounded first-seen translation
  change, process-switch work) gets a range of wall time it could plausibly remove, with the overlap stated.
- **If the ranges cannot tell the candidates apart,** a bounded A/B (a prototype of the leading candidates on one cold row)
  settles it before M2 starts. References (spec 3.1) are measured here only if the choice needs them.
- **Done when:** the scorecard (every row's verdict) and the breakdown are in `frame-keyed-plan.md` section 12; every
  worse row is named as a trade-off for the owner (spec 1).

### L6 The standing set

- **Work:** the standing set in full (spec 3.2) at `m1`'s tip; the base side reused where the M4 has stored runs of
  `be88e684`'s cases with the same options, run once where not. `docs/benchmarks.md` updated with every number that moved (known:
  `debug/web-tooling-profile` about 4% slower, in the diagnostic record), the io5 row moved into a Whole-system workloads
  section and a Desktop experience section added from the plain-build cases (spec 3.2).

### L7 The gate, the PR and the choice

- **Work:** the gate at `m1`'s exact tip (a mosaic allowed); `land-kde1-gate` moved to it; the owner's approval of L5's
  scorecard, L6's numbers and the named trade-offs; the PR. The owner chooses the next investment from L5.
- **Done when:** `main` holds the commit. **M1 ends here.** If the owner chooses something other than the store, M2-M5
  wait for that work's own plan.

---

## M2 One store line (not a barrier) — done

Base: M1's commit on `main`. Work line `p2-store`. Behaviour unchanged. Tripwire and smoke per batch (spec 3).

### I1 Primitives (chunk 1) — done

- **Work:** merge `shared-code` (`68896964`) onto M1 (`29426291`), reconcile `docs/restructure/shared-code-plan.md`
  (removing `tail-owned-recovery` draft placeholders, updating chunk 3's tail slot to D8's 64 KiB `TAIL`, noting
  one-time I4 paired-stop sweeps, updating `P1` refs to `29426291`, marking Questions 1–4 decided per spec §5, and
  aligning `rechecked` with R4), and apply review fixes to `crates/abi/src/shared.rs` and `crates/abi/src/shared/tests.rs`.
- **Commits:** merge `76502718` (`Merge shared-code (68896964): I1 store primitives`, zero code conflicts), followed by
  the review-fix and doc-reconciliation commit on `p2-store`.
- **Tests:** `tools/natemu-test run tests/unit -k rust/all` (runs `20261127-183458-849b` and `20261127-183819-0134`):
  `939 passed, 15 skipped, 78 deselected, 1 known-bug-passed` (unrelated `natemu::virtio::block::tests::abandoned_blocked_worker_retains_only_owned_resources_until_it_retires`);
  all 10 `natemu_abi::shared::tests` passed, with 0 failures.
- **Review (`gpt-6.2-astra` via `codex exec`):** first pass `REVISE` (4 blocking findings: `take` underflow/wrap on
  oversized/large chunks, `clear`/`bump` R4 post-store order in comments and `rechecked`, probabilistic 20-try barrier
  return-check mutation test, and invalid `machine.code_mib` / prototype minimum-region wording); all 4 fixed and
  re-verified with verdict `APPROVE` (zero blocking findings).

### I2 Regions, the store's spans and the budget (chunk 2, D8, D9) — done

- **Work:** merge `shared-code-regions` (`13cd1ae1` onto I1 `d4780951`, resolving 10 conflicting hunks across `crates/abi/src/execution.rs`, `crates/host/src/execution.rs`, `crates/runtime/src/cache.rs`, `crates/runtime/src/execution.rs`, `docs/restructure/shared-code-plan.md`, `tests/system/family.toml`, and `tests/system/run_k1.py`); place `REGION_TABLES_OFFSET` after P1's `LINKS_OFFSET`; keep chunk 2's 64 KiB `TAIL` slot after `PROBES` (preserving `SLOT_BYTES = 64 KiB` and `NATEMU_STORE_TEST`); route P1's region-dependent sites through `head_at` / `head_offset` / `head_pc` (`guard_words` D8 `b(at + 44, head_at(at + 44, GUARD_MISS as u64))`, `returned()`'s `GUARD_MISS` & `perf` checks, `link()`'s `in_some_form`, `probe_branch` delegating to `is_probe_branch`, and `interrupted()` running `guard_stop::interrupt` before `is_dispatch_pc`); rewrite P1's `LINKS_VA` assert; forbid far `local_shared`, `can_low_cr3`, and `guarded` links; implement the owner-approved unified memory budget (D9) with bounded `Dropped` FIFO and `AnswerAllowance`, `store_regions == 0` fallback in M2–S3, and `NATEMU_STORE_TEST` zero-region rejection.
- **Commits:** merge `583a4a7f`, Round 1 review fixes `f5869e6a`, Round 2 hardening fixes `8e80325a` on `p2-store`.
- **Negative controls:** temporarily reverting `guard_words` `head_at` (`crates/abi/src/execution.rs:925`) caused `regions-guard` to fail RED (`private_access status=1 detail=14`, run `20261127-205619-c8ad`); temporarily reverting `returned()` `GUARD_MISS` `head_pc(elr)` (`crates/runtime/src/execution.rs:2607`) caused `regions-guard` to fail RED (`unknown_abort status=1 detail=3`, run `20261127-205801-2395`); both cleanly restored.
- **Tests:** verified on `8e80325a` via `tools/natemu-test`: `tests/unit -k rust/all` (run `20261127-212951-ba5d`: `951 passed, 15 skipped, 78 deselected, 2 known-bug` for pre-existing `block-abandoned-worker-retire-timeout`), `tests/system -k "k1-regions or k1-store or k1-store-pic or guard-stub-records or guard or relink or regions"` (run `20261127-213136-e454`: `61 passed, 92 deselected`), `tests/boot -k boot-startup-regions` (run `20261127-213330-0477`: `3 passed, 19 deselected`, `full[0] >= 1`), and `--tier smoke` (run `20261127-213412-1708`: `29327 passed, 868 skipped, 8341 deselected, 4 excluded, 9 not-runnable, 5 known-bug-passed`, 0 failures); `NATEMU_STORE_TEST=1` `system/s4` also passed (`77 passed`, run `20261127-205559-ca8f`).
- **Review (`gpt-6.2-astra` via `codex exec`, 2 rounds):** Round 1 (`583a4a7f`, `REVISE`, 5 findings) fixed in `f5869e6a`; Round 2 (`f5869e6a`, `REVISE`, 4 remaining L1/test/low-CR3 hardening items) fixed in `8e80325a` and re-verified across all suites above (2-round Codex cap).

### I3 MMIO flush-return fix and private flush harness (chunk 5 prerequisites) — done

- **Work:** merge `mmio-flush-return` (`adf92e20` onto I2 `c13fb0fb`, keeping `ours` on `docs/restructure/shared-code-plan.md` and adding zero runtime `shared::Barrier` wiring): `mmio::ones` pre-classification `BankSite` snapshot, `flush_pending()` precise `step(s)` (clearing discarded provisional `debug::HITS`), `ReplyKind::Page`, `program_flush.rs`, `tests/system/run_m3.py` (`mmio-flush-return`, including `page-cmpsb-watch-{default,one}`), `tests/system/run_x3.py` (`shared-flush-private`), and the `shared::Barrier` unit schedule. Note: P1's `cache::reset()` already clears `FKEYS`, `CHECKED_AT`, `ENTERED_AT`, `TL1_PAGES`, `CTLB`, segment slots and L1 owners; the VM-wide runtime barrier itself is built in S3b.
- **Commits:** merge `b108e441`, Round 1 review fix `2aaa26f9` on `p2-store`.
- **Negative control:** before `2aaa26f9`'s `s.debug &= !(0xf << debug::HITS)` fix in `crates/runtime/src/execution/mmio.rs`, `page-cmpsb-watch-default` and `page-cmpsb-watch-one` failed RED (`guest_fault` at `1048600` instead of `reached` `1048603`, run `20261127-220345-8bdc`).
- **Tests:** verified on `2aaa26f9`'s tree: `cargo check -p natemu-abi -p natemu --tests`, `cargo check -p natemu-runtime --target aarch64-unknown-none --features link-check` and `--features perf` passed; `tests/unit -k rust/all` (run `20261127-220511-291b`: `953 passed, 15 skipped, 78 deselected, 1 known-bug-passed`, including `natemu_abi::shared::tests::capacity_reuse_waits_for_a_returning_peer_and_catches_up_a_parked_peer`); `tests/system -k "mmio-flush-return or shared-flush-private"` (run `20261127-220438-ea7e`: `16 passed, 100 deselected`, covering all 10 `mmio-flush-return` sub-cases and all 4 `shared-flush-private` sub-cases).
- **Review (`gpt-6.2-astra` via `codex exec`, 2 rounds):** Round 1 (`b108e441`, `REVISE`, 1 blocking finding: stale provisional `debug::HITS` promoted after `mmio::ones` recovery `step(s)`) fixed and regression-tested in `2aaa26f9`; Round 2 (`2aaa26f9`, `APPROVE`, zero blocking findings).

### I4 Private-tail stops (chunk 3, D5-D8) — done

- **Work:** merge `shared-tail` (`73a8b354`) and `tail-owned-recovery` (`e366e24f`) onto chunk 2's 64 KiB `TAIL` slot after `PROBES` (keeping `SLOT_BYTES = 64 KiB`, not `shared-tail`'s 32 KiB `SLOT`/`TAIL_SLOT` split); port `tail-owned-recovery`'s pre-reset banking fix with its overwrite test; update `cache::tail()` so head branch targets from regions `r >= 1` map into `TAIL`'s reach (`head_offset` at region 0's `TAIL_VA`, or `head_at(code, TAIL)`); move `TAIL` off bit 24 and clear `GUARDED` on the synthetic tail record; handle stops in a guard stub (D5) and in a shared translation by the RIP actually entered (D6); add `Control::rf_entry_pc` + `STEPPING_RF` + `resume_boundary` (retiring `RF` after ARM insn #0 and handling `DISPATCH`/`GUARDED`/cross-block entry boundaries), `step_stop_wanted` for `dispatch_merged`, `STOP_TEST_SPURIOUS`, 7-word `probe_return_sample`, and `shadowed_entry` across `full_entry()..=entry()`. One-time I4 paired-stop observer sweeps (`shared-tail-observer`, `rep-stop-pair`, `ls-stop-pair`, `x87-stop-pair`, Step 4c) ran in a separate throwaway worktree rather than keeping commit-pinned `git archive` source-patching scripts on `p2-store`/`main`.
- **Commits:** merge `096e5045`, Round 1 review fixes `2671d0e0`, Round 2 review fixes `582dfe12`, Step 5b zero-overhead `RF=1` fixes `c34cac57` and `911e5009` on `p2-store`.
- **Negative control:** before `582dfe12`'s `resume_boundary` handling in `step_taken()` (`STEPPING_RF`), `d5/spurious-resume` failed RED (`trapped status=1 detail=15` in run `20261128-010239-dbda`, `bad_stop status=1 detail=11` in run `20261128-010556-cb21` at `0x285100`) when ARM insn #0 of `p_addr` branched into `owner.guard_entry()` and `into_tail()` underflowed `native_offset`; cleanly restored and passing in `582dfe12`.
- **Tests:** verified on `582dfe12`'s tree: `cargo check -p natemu-abi`, `cargo check -p natemu --tests`, and `cargo check -p natemu-runtime --target aarch64-unknown-none` (`--features link-check`, `--features perf`, `--features io-test-hooks`) passed; `tests/unit -k "rust/all or rust-admission/all"` (run `20261128-012149-4cbe`: `959 passed, 16 skipped, 77 deselected, 1 known-bug-passed` for pre-existing `block-abandoned-worker-retire-timeout`); `tests/static -k "stack or stack-profile"` (run `20261128-012331-0809`: `2 passed, 36 deselected`); `tests/system -k "shared-stop or pic-svc or pic-and or pic-str or pic-body or guard-stub-records or regions or k1-store or s4 or mmio-flush-return"` (run `20261128-012401-5f80`: `179 passed, 88 deselected`, including `shared-stop`, `shared-stop-d5`, `shared-stop-d6`, `shared-stop-r3-probe`, `shared-stop-fp`, `shared-stop-rep`, `shared-stop-rep-exit`, `shared-stop-flush`, `shared-stop-x87`, `pic-{and,str,body,svc}`, `guard-stub-records`, `k1-regions`, `regions-{guard,low-cr3,irq}`, `k1-store`, `k1-store-pic`, `s4`, `mmio-flush-return`); `tests/smp` (run `20261128-012632-fcaa`: `22841 passed`).
- **Step 4c paired stop-pair sweeps (clean pass in throwaway `.natemu/i4-sweep-wt`, removed after pass):** runs `20261128-014240-3bd6` and `20261128-020332-78c5`, all 6 stop-pair groups passed (`shared-stop-pair-guard`: 23/23, `shared-stop-pair-pic`: 20/20, `shared-stop-pair-rep`: 26/26, plus unit `x87`/`cold`/`hot`/`full`/`guard` plus-k pairs).
- **Step 5b Tripwire regression & zero-overhead fix (`c34cac57`, `911e5009` on `p2-store`):** Mac mini M4 bisect eliminated an orphaned 100% CPU background `Python` process on `guest-build` (4v clean means `29426291` `3.547 s` vs `d1cdc2aa` `3.544 s`) and isolated a `+1.49M` trap / `+3.6 s cpu_ns` regression from `582dfe12`'s unconditional `STEPPING_RF` single-step on every `RF=1` `enter()`. Replaced `STEPPING_RF` with zero-overhead `!rf_entry` deferral in `doorbell()` (`c34cac57`, preserving `rf_entry_pc` across `STEPPING_STOP` within guest insn #0 in `911e5009`, plus `completed()`/`sys_fast()`/`aborted()` `!rf_owns` cleanup and accepted zero-overhead self-link boundary; verified via `tests/system -k "shared-stop-d5 or shared-stop"` run `20261128-030838-d3fd`: `22 passed, 0 failed` including `d5/self-link-rf: ok`; prior `c34cac57` also passed `tests/system -k "shared-stop or pic-"` run `20261128-025032-ad2c` `40 passed` and `tests/unit` run `20261128-025417-a2e8` `2014 passed, 738 skipped, 1 not-runnable rust-afp, 1 KBP`).
- **Mac mini M4 Tripwire confirmation at `911e5009`:** `tests/bench -k desktop-kde-profile` (run `20261128-031106-8780`, `boot 1` = `153.51 s`, `cpu_ns` = `135.5 s`, `abort - shadow` = `-6,725`, `DE-IDLE-READY` `26.79 s`, `16 GiB` free; vs M1 `913d` `153.16 s` / `138.5 s` and `5e95` `158.73 s` / `144.5 s` / `+1,489,300`).
- **3-Machine Mosaic `--gate` at exact commit `911e5009` (`0` failed, `0` not-runnable):**
  - **M3 Air** (`20261128-031048-1c01`, `3m59s`): `tests/unit` `rust-afp/all[afp=True]`, `tests/devices`, `tests/fp` -> `5,157 passed, 236 skipped, 202 excluded, 0 failed, 0 not-runnable`.
  - **Rented M4** (`20261128-031229-476c`, `21m30s`): `tests/faults`, `tests/boot`, `tests/programs`, `tests/io` -> `58,831 passed, 2 known-bug-passed (io-pending-compiler), 0 skipped, 0 failed, 0 not-runnable` (`151` units).
  - **M2 Max** (`20261128-031020-9b64`, `24m06s`): `tests/unit`, `tests/smp`, `tests/interp`, `tests/correctness`, `tests/static`, `tests/system`, `tests/diag`, `tests/bench` (`-k 'not rust-afp'`) -> `43,872 passed, 1,006 skipped, 4 known-bug, 12 expected-fail, 2 known-bug-passed (system/r1a r1-serial), 0 failed, 0 not-runnable` (`44,813` unique items in `coverage.json`).
- **Review (2 rounds completed, Codex cap):** Round 1 (`096e5045`) findings fixed in `2671d0e0`; Round 2 (`2671d0e0`) findings fixed in `582dfe12` and verified across all suites above.

---

## M3 Store in use, private (S1-S4b; not a barrier)

Each step's design is reviewed before its code (Fable or Astra), its code by a model other than its author; tripwire and
smoke per batch.

### S1 One table, find and execute (D1, D2, R7) — done

- **Work:** `fkeys`' storage becomes `shared::Table`'s (one instance per vCPU in its lookup area) under a remixed hash;
  template and execute matches separate (full RIP for absolute code; both frames for crossing code; alias, canonicality
  and compat32 checks for PIC); blocks named by record offset (0 reserved, 16-byte aligned); P1's private link records by record
  offset; deletion replaced by generations; a record published only after relocation, code synchronization, sites and
  the final page check, with a readiness word a reader checks.
- **Commit:** `da3adf70` (`da3adf7051500057ec4839a50637a6476de2528b`) on `p2-store` (ABI `MODE = 36`,
  `LOOKUP_BYTES = 124 MiB`, `REMAP_INDEX` tagged `u64` `32,768 × 4`, `REQUEST_CHECK_TRANSLATE`, `MovedBucket` O(1)
  removal/shrink, monotonic `sys_l2_dropped` across `cache::reset()`, exact `mapping_frames`, non-crossing
  `execute_match` fast return).
- **Files:** `crates/abi/src/execution.rs`, `crates/abi/src/fkeys.rs`, `crates/host/src/execution.rs`,
  `crates/runtime/src/cache.rs`, `crates/runtime/src/cache_s1.rs`, `crates/runtime/src/execution.rs` (plus
  `crates/runtime/src/execution/{fault_around,page_record,page_study,segments}.rs`, `crates/driver/src/drivers/program.rs`,
  `tests/smp/{run_slice3_vm,test_slice3_vm}.py`, `tests/system/{run_k1,run_stop}.py`).
- **Tests (`tools/natemu-test`, all on `da3adf70`):**
  - `--tier smoke` on M2 Max (`20261128-135831-db31`, `14m 03s`): `29337 passed, 883 skipped, 8352 deselected, 4 excluded, 9 not-runnable, 5 known-bug-passed` (`0` failed).
  - Targeted verification: `tests/system -k "k1-c1 or k1-relink-stale or k1-mixed or relink or shared-stop-d5 or shared-stop-d6"` (`20261128-134852-6191`, `378 passed`), `tests/smp --tier smoke` (`20261128-135116-d056`, `8546 passed`), `tests/faults -k "probes and 1"` (`20261128-135511-556e`, `45 passed`, `77.75 s`), plus 24/24 `cargo check` configs and Rust/Python unit tests (`natemu-abi` 238, `natemu` execution 88, `natemu-host` 19).
- **Mac mini M4 Tripwire & S2 Baselines at `da3adf70` (Nov 28, 2026):**
  - `desktop-kde-profile` (`20261128-140236-5a32`): `boot 1 = 157.46 s`, `idle_desktop_s = 27.04 s`, `cpu_ns = 150.1 s`, `lookup = 9.81 s`, `relink = 2.09 s`, `abort - shadow = -6,364` (recovered `-4.99 s` wall, `-3.88 s` idle, `-2.82 s` lookup from `39970cc8`; residual `+3.95 s` wall / `+0.25 s` idle vs M2 `911e5009` reflects S1 R4/R7 `PAGE_GENS`, `state_acquire`, and `shared::Table` lookup primitives).
  - Protected S2 Decision baselines (`keep`): `guest-build` (`20261128-140537-6033`: `total_s = 14.486 s`, pass 1 `6.814 s`, pass 2 `5.343 s`, `cold_exits = 53`) and `desktop-kde-browser-profile` (`20261128-140614-72ce`: `boot 1 = 305.85 s`, `idle_desktop_s = 27.15 s`, `app-chromium-1 = 8.46 s`, `app-chromium-2 = 4.39 s`, `app-firefox-1 = 10.36 s`, `app-firefox-2 = 5.68 s`, `Speedometer = 2.75 ± 0.57`, `cpu_ns = 584.6 s`).
- **Reviews:** `gpt-6.2-astra` via `codex exec` (final confirming reviews `514616ce` on `39970cc8` and `57ab5129` on `da3adf70` returned `APPROVE`, zero P0/P1 defects).

### S2 One link rule (D3) — done

- **Work:** Unconditional D3 `LOCAL` + `CHECKED` linking with `STEP_RECORD` ordering across `store_regions >= 1`,
  zero-store D3 parity, retired P1 relink mutations (`relink-mutations` `18/18` RED), and all S2 K1/unit checks
  (`guard-local`, `link-two-forms`, `pic-abs-alias`, `guard-hits`, `link-check` rollover, `k1-full-links`);
  guarded cross-page links and plain global links off for shared-capable blocks, keeping P1's PIC-alias and
  STI-first restrictions.
- **Commits (`p2-store`):** initial implementation `b0608974` (`b0608974e50273505d48f361686e28d969bb080b`),
  Review #1 fixes `48956881` (`48956881facee09fa290baea6b715297dc589b9d`, final runtime/host code tip), Confirming
  Review #2 test-only closure `172abbf8` (`172abbf8cd3ecf72b780ae0807106013e613010a`).
- **Files:** `crates/abi/src/execution.rs`, `crates/host/src/execution.rs`, `crates/runtime/src/cache.rs`,
  `crates/runtime/src/cache_s1.rs`, `crates/runtime/src/execution.rs`, `crates/runtime/src/execution/guard_stop.rs`,
  `testkit/tests/test_layout.py`, `tests/system/family.toml`, `tests/system/run_k1.py`,
  `tests/system/run_relink_mutations.py`, `tests/system/run_stop.py`.
- **Negative-control RED runs:**
  - Initial 7 §3.2 RED mutations (`b0608974`): `20261128-145702-51ec`, `20261128-145827-fca9`, `20261128-145955-ede1`,
    `20261128-150127-238f`, `20261128-150329-bfad`, `20261128-150629-c065`, `20261128-150908-6550`.
  - `48956881` rollover audit RED control: `20261128-163109-ff2f` (GREEN `20261128-162912-8219`;
    `link-check-rollover` also passed in `20261128-164131-fda8`).
  - `172abbf8` `link-two-forms` pre-PGE exclusivity RED control: `20261128-170816-cb53` (paired with
    `classify_k1_result` negative-control checks for `relink-mutations`).
- **Reviews:**
  - Review #1 (`668f8b51`) on `b0608974`: found 9 P1 + 3 P2; all runtime/host items fixed in `48956881`.
  - Confirming Review #2 (`a7d522d8`) on `b0608974..48956881`: closed 7 of 9 P1 findings (zero `crates/*` P0/P1
    defects); remaining 2 test-harness P1 findings (#4 `relink-mutations`, #7 `link-two-forms`) closed and verified
    in `172abbf8`.
- **Tests (`tools/natemu-test`, `48956881` + `172abbf8`):**
  - M3 Air (`48956881`): `tests/devices tests/fp` (`20261128-164807-a228`: `345 passed, 0 failed, 4 excluded`),
    `tests/unit -k rust-afp` (`20261128-164932-a10a`: `5 passed, 0 failed, 238 skipped`).
  - Rented M4 (`48956881`): `tests/faults tests/boot tests/programs tests/io` (`20261128-164810-948d`:
    `8535 passed, 2 known-bug-passed, 0 failed`).
  - M2 Max (`48956881`): `20261128-164740-640e` (`18348 passed, 887 skipped, 3 known-bug-passed, 1 failed` — only
    `system/cpu-forms` 30s E1 contention timeout), followed at `172abbf8` by
    `tests/system -k "relink-mutations or k1-c1 or link-two-forms or cpu-forms"` (`20261128-171418-7da9`:
    `2518 passed, 0 failed`, including `relink-mutations` `18/18` red, `k1-c1`, `link-two-forms`, and standalone
    `cpu-forms`).
- **Mac mini M4 S2 Decision Run (measured at `b0608974`, whose production D3 hot path is unchanged in `48956881`/`172abbf8`):**
  - `guest-build` (`20261128-155920-07d8` vs S1 `20261128-140537-6033`): `total_s = 16.584 s` vs `14.486 s`
    (`+2.098 s`, `+14.5%`; pass 1 `7.644 s` vs `6.814 s`, pass 2 `6.181 s` vs `5.343 s`, `cold_exits = 0` vs `53`).
  - `desktop-kde-browser-profile` (`20261128-160034-f2bc` vs S1 `20261128-140614-72ce`): `cpu_ns = 584.8 s` vs
    `584.6 s` (`+0.2 s`, CPU-neutral); `boot 1 = 311.54 s` vs `305.85 s` (`+5.69 s`, `+1.9%`);
    `idle_desktop_s = 31.15 s` vs `27.15 s` (`+4.00 s`); `app-chromium-1 = 8.45 s` (`8.46 s`),
    `app-chromium-2 = 4.51 s` (`4.39 s`), `app-firefox-1 = 10.55 s` (`10.36 s`), `app-firefox-2 = 4.79 s` (`5.68 s`),
    `app-chromium-3 = 7.67 s` (`7.78 s`), `Speedometer = 2.78 ± 0.59` (`2.75 ± 0.57`); breakdown shows `relink`
    dropped `8.91 s -> 0.00 s` (`15.25M -> 0`), `tlb` `4.45 s -> 1.16 s`, `link` `40.19 s -> 36.86 s`, `patch`
    `9.43 s -> 7.68 s`, offsetting `guest` `174.51 s -> 191.44 s` (`+16.93 s`).
  - **Decision:** S2 Decision Run trade-off documented transparently; proceeding into **M3 S3** per this plan
    (S3's TLB/global cleanup and S4a/S4b code store work will act directly on the warm-path dispatch overhead).

### S3 Per-vCPU state out of the records (shared-code plan chunk 6, private-L1-state split) — done

- **Work:** `Block::checked`, `Block::lnext` (`LINEAR_HEADS`), stored `Block` walk flags (`GLOBAL`/`LARGE`/`INBOUND`/`OFF0`/`OFF1`), and legacy non-D3 relink/suspend (`suspend`, `relink`, `prune_tlb`, `drop_suspended`, `enter_low_cr3`, `NATEMU_LINK_FORM=plain`) are removed (`MODE = 37`, S1 `REMAP_INDEX` perf preserved, `local_edges` P2 log bloat bounded). `TL1_PAGES` becomes `L1_PAGES` + `L1_GLOBAL_PAGES`, `L1_OWNERS` carries `L1_GLOBAL`/`L1_LARGE` metadata, `cache::lookup` / `cache_s1::find_executable` share a borrow-safe post-walk readiness/`PAGE_GENS` validation predicate (`shared_at` zeroed, `study::clear_cr3_evicts_at` + `cr3-invlpg-excl`), `enter` uses a non-recursive `try_enter(s, target_id)` loop dropping `&Block` before `guard_stop`, `CTLB` / `guard_stop_ctlb` (with ID carry) / `bell::Here::target` require validated mapping evidence, and `PAGE_BLOCKS` (`Block::next`, `invalidate(gpa) -> cut_one`) is retained through S3 (Chunk 6's bounded private frame-to-L1 `{slot, block}` index, its D9 budget, and its frame-index acceptance tests are formally reassigned to **S4a** in this plan and `shared-code-plan.md`).
- **Commits (`p2-store`):**
  - Initial S3 implementation: `579a278c` (`579a278caea0fb560723899dae9c5a3fb4d6d50c`) (`MODE = 37`, S1 `REMAP_INDEX` perf preserved, `PAGE_BLOCKS` kept through S3 with Chunk 6 frame-to-L1 `{slot, block}` index formally reassigned to S4a, `local_edges` P2 log bloat bounded).
  - `<S3_FIX1>` Review #1 fixes: `b252729e` (`b252729e7799e5bcb934057a69f462f243bac329`) (unified `cache::lookup` / `cache_s1::find_executable` post-walk predicate + host unit tests, per-program `run_relink_mutations` checking, `shared_at` zeroed, `study::clear_cr3_evicts_at` + `cr3-invlpg-excl`, `guard_stop_ctlb` ID carry).
  - `<S3_FIX2>` Review #2 runtime & audit fixes: `b80fb76d` (`b80fb76df619f48e51c5d8b76230380e82cb9c26`) (replaced recursive `enter` with `try_enter(s, target_id)` loop & dropped `&Block` before `guard_stop`, tightened multi-program audit checks).
  - `<S3_TIP3>` Test-only closure: `9ab75058` (`9ab75058b03ca7a923853642ad991f8d5d40c2a8`) (removed `or not has_report` fallback for multi-program mutations in `tests/system/run_relink_mutations.py` + `tests/system/test_run_relink_mutations.py`).
- **Files:** `crates/abi/src/{execution,page_study}.rs`, `crates/host/src/execution.rs`, `crates/runtime/src/{bell,cache,cache_s1,execution,study}.rs`, `crates/runtime/src/execution/{guard_stop,page_record,page_study}.rs`, `docs/restructure/{kde-desktop-plan,shared-code-plan}.md`, `tests/static/check_resident_stack.py`, `tests/system/{family.toml,run_k1.py,run_relink_mutations.py,test_pic_slot.py,test_run_relink_mutations.py}`.
- **§4.3 Negative-control RED runs (`relink-mutations` `2/2` baselines `green`, `8/8` S3 mutations `red`):**
  - `20261128-185034-c0a3` (`579a278c`), `20261128-195929-3b1b` (`b80fb76d`), and `20261128-202152-e242` (`9ab75058`): `2/2` baselines `green`, `8/8` S3 mutations `red` (`s3-stale-global-invlpg-pf`, `s3-cr3-drops-global-l1`, `s3-invlpg-skips-l1-large`, `s3-pge-zero-passes-raw-g`, `s3-tlb-true-leaves-global-l1`, `s3-tlb-true-clears-slot-contexts`, `s3-invlpg-matches-block-rip`, `s3-global-refusal-poisons-unshareable`).
  - `find_executable` post-walk `PAGE_GENS`/rollover RED proof (3/3 host unit tests failed when `gens_live_in` check omitted) and `tests/system/test_run_relink_mutations.py` synthetic mixed-program and missing-report checks (`20261128-202124-5ca8`: `6 passed, 80 deselected`).
- **Reviews:**
  - Review #1 (`464bcc2b` on `579a278c`): `REQUEST_CHANGES` (0 P0/P1 production guest-execution defects; 2 test-evidence P1s + 4 P2 notes).
  - Confirming Review #2 (`dc851235` on `579a278c..b252729e`): closed P1 #2 and all 3 fixed P2 items; flagged `enter <-> dispatch` recursion, `&Block` hazard across Layout 4 walk, and multi-program audit early return.
  - Final Verifier (`b08d3719` on `b252729e..b80fb76d`): closed P1-B & P1-C (`0` `crates/*` P0/P1 defects), leaving only P1-A `or not has_report` (closed and re-verified in `9ab75058`).
- **Verification & 3-Machine `--tier smoke` Mosaic (`b80fb76d` code tip + `9ab75058` test-only checks):**
  - `cargo +1.97.0 check` (5 targets: `default`, `link-check`, `io-test-hooks`, `pcid-study`, workspace host) + `--features io-test-hooks` `check_resident_stack.check`: ok.
  - `tests/static` at `b80fb76d` (`20261128-194921-d5d9`): `283 passed, 0 failed`.
  - Targeted `tests/unit` (`20261128-200305-a7e0`: `990 passed, 15 skipped, 1 known-bug-passed`) & `tests/system` (`20261128-195929-3b1b`: `434 passed`) at `b80fb76d`, plus `9ab75058` runs `tests/unit -k test_run_relink_mutations` (`20261128-202124-5ca8`: `6 passed, 80 deselected`) and `tests/system -k relink-mutations` (`20261128-202152-e242`: `1 passed, 113 deselected`, `2/2` baselines `green`, `8/8` S3 mutations `red`).
  - M3 Air (`b80fb76d`): `20261128-200713-1451` (`345 passed, 4 excluded`) + `20261128-200751-f1ec` (`5 passed, 238 skipped`).
  - Rented M4 (`b80fb76d`): `20261128-200606-a9e9` (`8535 passed, 2 known-bug-passed, 0 failed`).
  - M2 Max (`b80fb76d`): `20261128-200541-72c2` (`18364 passed, 887 skipped, 2 known-bug, 2 known-bug-passed, 1 failed` — only `system/cpu-forms` 30s E1 contention timeout, standalone `20261128-201915-155b` `2135 passed, 0 failed`).

### S3b VM-wide flush barrier (`shared::Barrier`, D14) — done

- **Work:** wired `natemu_abi::shared::Barrier` into the resident and host (`GLOBAL_VA`, `MODE = 40`), driving private resets together across vCPUs before shared-store placement: `HOST_AWAY` Dekker protocol keeping shadows/`HOLD`/`WRITERS` intact across `TRANSLATE_HVC` and draining deferred `SHADOWS | DROPS` on `barrier_return_host`; `away` published before every host exit (`ask`, `mmio::page`, `mmio::device`) and resident wait (`io_checkpoint`, `HLT`, AP start-up) and re-checked (`SeqCst`) on return; requester and peer (`while !over(e)`) wait loops serving `take_shadows` so mid-block peers in `split_begin`/`remap_shootdown`/`mark` cannot deadlock the barrier (R5); per-page 256-stripe seqlock `SPLIT_GEN[256]` (ABI `MODE = 40`) checked only on `!block` (`REQUEST_STEP`) to avoid unrelated split locks livelocking block translations (`smp/corpora-c2`); `Mem::check` shadow-generation replay and iterative rewrite (`check_resident_stack.py` direct self-recursion detection); `SET_CPL`/`EVENT_HOOK` `fetch_gen` validation after draining invalidations; `mmio::readable_pages` cross-page remap; `mmio::ones` barrier catch-up on return; `mmio::device` poll-loop `take_invalidations` without touching shared store while `away = 1`; and hardened §7 witnesses (`S3bHook::expired`, `DeferControl::expired`, `step-split` per-page `split_gen`).
- **Commits (`p2-store`):**
  - `3d85fbe5` (`3d85fbe57fe45e66ed116d8baf760b4daefca23c`): `feat(s3b): wire VM-wide shared::Barrier flush coordination (D14, R5)`
  - `635927fc` (`635927fc24add41201e27dbadbc52ac1c98b0814`): `fix(s3b): HOST_AWAY protocol and P1 review/smoke closures`
  - `c069626c` (`c069626cc627e5d52ebe960e4b5fef66743d91fb`): `fix(s3b): close all 8 round-2 P1 findings (ABI mode 39, SPLIT_SEQ, Mem::check, retries & test witnesses)`
  - `ed076fc8` (`ed076fc8e9fb67ed9fe6e57ae675048277d09381`): `fix(s3b): 256-stripe SPLIT_GEN seqlock (ABI mode 40) and hardened test witnesses`
- **Files:** `crates/abi/src/{execution,shared/tests}.rs`, `crates/driver/src/drivers/{program,program_flush,program_s3b,test_devices}.rs`, `crates/host/src/{execution,execution/io,execution/io_test,linux}.rs`, `crates/runtime/src/{cache,execution,io_test}.rs`, `crates/runtime/src/execution/{events,interpret,interpret/transitions,lapic,mmio,ports,startup,syscalls}.rs`, `tests/static/{check_resident_stack,test_check_resident_stack}.py`, `tests/system/{family.toml,run_m3.py,run_x3.py}`.
- **Negative-control RED runs (`RED -> GREEN`):**
  - Mutation A (`init-repark`, on `3d85fbe5`): `20261128-214127-8102` (`RED`).
  - Mutation B (`page-catchup`, on `3d85fbe5`): `20261128-215444-0520` (`RED`) -> `20261128-215521-d9c2` (`GREEN`).
  - Mutation C (`midblock-shadow`, on `3d85fbe5`): `20261128-215736-cbae` (`RED`).
  - Fix3 `!block` `step-split` negative control: `20261129-022646-0044` (`RED`, reverted cleanly to `ed076fc8`).
- **Reviews:** scoped confirming Codex review of `c069626c..ed076fc8` (`codex_round4.md`) **APPROVED** with `0` P0/P1 defects.
- **Verification & 3-Machine `--tier smoke` Mosaic (`ed076fc8`, all GREEN):**
  - `cargo +1.97.0 check` (5 targets: `natemu-runtime` default, `link-check`, `io-test-hooks`, `pcid-study`, `--workspace --exclude natemu-runtime`) + host resident-stack check (`--release --features io-test-hooks`, `PROBLEMS: 0`).
  - Targeted M2 Max runs: `tests/static` (`20261129-024344-bf6e`: `283 passed, 0 failed`), `tests/unit -k "rust or python"` (`20261129-023616-d339`: `2046 passed, 755 skipped, 1 not-runnable, 2 pre-existing known-bug`), `tests/system` S3b/L3 slice (`20261129-022821-b6c1`: `1602 passed, 0 failed`), `tests/smp -k "corpora-c2 or contain or privilege"` (`20261129-023230-bd0c`: `7650 passed, 0 failed`).
  - 3-machine `--tier smoke` mosaic:
    - M2 Max (`20261129-025359-7955`): `tests/correctness tests/diag tests/interp tests/smp tests/system` -> `18204 passed, 0 failed, 134 skipped, 445 deselected, 2 known-bug-passed` (`smp/corpora-c2` `7055/7055`, `system/cpu-forms` `2135/2135`).
    - Rented M4 (`20261129-025429-0264`): `tests/faults tests/boot tests/programs tests/io` -> `8535 passed, 0 failed, 0 skipped, 3081 deselected, 2 known-bug-passed`.
    - M3 Air: `tests/devices tests/fp` (`20261129-025440-0291`: `345 passed, 0 failed`), `tests/unit -k rust-afp` (`20261129-025606-d29c`: `5 passed, 0 failed, 240 skipped`).

### S4a Placement into the store, owner only, with reclamation (D12-D14) — about 700 lines

- **Work:** every vCPU places into, files and publishes in the store, executing only its own blocks; Chunk 6's bounded private frame-to-L1 `{slot, block}` index (plus its D9 budget inside `LOOKUP_BYTES` replacing `PAGE_BLOCKS` / `Block::next` full L1 sweeps on cross-vCPU drain) is introduced here alongside store placement; per-chunk PC
  ownership index entry (with release store of chunk count) published before the L2 CAS (R7) and used by `block_at`, the
  host's audits and symbolization; the writable private head; adoptable blocks'
  literal exits in D12's interim form; store reclamation through S3b's VM-wide barrier when the store fills, with forward progress
  for a requester that loses the freed space (5.2's open question, designed here).
- **Tests:** the system family at 1-4 vCPUs; private frame-to-L1 `{slot, block}` index drain/arena-wrap acceptance tests (moved from S3); a block placed by vCPU 1 never entered by vCPU 0 (counter); `block_at`
  against a full scan at every K1 stop; a store-full reclamation with a peer running, a peer parked through several
  epochs, a held host reply and a completed non-idempotent MMIO read; a requester losing the freed space must complete;
  section 9's deadlock mutations.
- **Decision run:** D12's interim form against linked exits, on the cold start rows and `guest-build`.

### S4b The private code rows removed — about 300 lines

- **Work:** the per-vCPU code row and its write alias removed; a writable private alias of the head kept.
- **Tests:** the system family; the host's audits over the store only.

---

## M4 Shared code (S5; a barrier) — about 900 lines

- **Work:** a vCPU enters a peer's live block (the execute match, the marks and bit checks of shared-code plan section 6,
  its L1 fill); dispatcher slots VM-wide (D10); compiler specializations never adopted across a mismatch, without
  offering the same block again and again (D11); adoptable blocks in D12's interim form; a page's generation kills its
  blocks for every vCPU on guest stores and host DMA (R4), using `clear` → `bump` for pre-store shadow writes (`written`)
  and `fence(SeqCst)` → `bump` → `clear` for post-store rechecks (`rechecked` and windowless host DMA's post-copy
  recheck), with a safe epoch rollover (5.2's open question, designed here).
- **Tests:** section 9's stale-code and write-ordering mutations; a competing reader of a record not yet ready;
  self-modifying code at 2-4 vCPUs; host DMA into code pages, parked and live, and windowless DMA / `rechecked` racing
  an adopter between `bump` and `clear` (plus the mutation running `clear` before `bump` on the post-store recheck);
  P3's prefaulted writable neighbour during an adoption; a specialization mismatch that makes forward progress; slot
  acquisition in opposite orders and exhaustion; a near-wrap generation unit case; stress at 4 vCPUs.
- **Barrier:** the gate at its exact commit; the scorecard against M1; adoption on and off on the same layout; adoption
  counters with L5's eligibility rule; the process-heavy standing group.
- **Decision (go / no-go for M5):** adoptions replace most eligible requests a peer held live, and the cold start rows
  move.

## M5 Store complete (S6; a barrier) — about 700 lines

- **Work:** D4's concurrent patch ownership written, reviewed, built: lock-free links in shared code with no shared link records, made once for every vCPU, legal words
  only at a trampoline or `svc` word (R2), the `synced` rule for every direct edge; the per-vCPU code path deleted; the
  store on by default.
- **Tests:** section 9's link mutations; the paired-stop sweep at a link made by a peer.
- **Barrier:** the gate; the scorecard against M1 and `main` (with ordinary-resident cases for the page, and the
  references); the standing set in full; `docs/benchmarks.md`; spec 1.1's table redone with L5's breakdown.
- **Done when:** the owner approves the PR. **The project's deliverable.**

---

## Machines

| When | M4 | M2 Max | M3 | Rented M4 | x86 box |
|---|---|---|---|---|---|
| M1 | L2's and L4's runs, L5, L6 | L2's runs, builds, gate | gate (AFP units, devices) | gate | KVM reference if needed |
| M2-M3 | tripwires, decision runs (S2, S4a) | builds, tests, smoke | tests (AFP units, devices) | tests (system, faults) | amd64 builds |
| M4, M5 | barrier runs | gate, builds | gate | gate | amd64 builds, references |

The M4 runs only timed cases, alone; its disk is kept above 15 GB free before a desktop run (each leaves about 2.5 GB).

## Risks

- **L5 ranks another investment first.** The store waits; the owner chooses.
- **A regression enters between barriers.** The tripwire catches large ones per batch; the barrier's A/B catches the rest.
- **S2's link rule or D12's interim form costs too much.** Their decision runs come before S5.
- **Adoption gains less than the one measured row suggests.** M4's counters and scorecard decide before S6.
- **A coordinator outage.** Assignments expire at their named tip (spec 4.1).

## Review

- Reviews 1-3 (GPT-6.2 Astra) of drafts 1-3: spec section 7.
- Review 4 of draft 4: spec section 7.
- [ ] The owner.
