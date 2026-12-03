# A faster KDE desktop: plan

Status: draft 7 (November 30, 2026). The owner replaced draft 6's staged store (S4a-S4b, M4 and M5) with a
prototype-first build. The unified code store replaces the per-vCPU code path completely, with no compatibility mode,
on branch `unified-store`. The tree may be unusable while it is built (M4 below), and the prototype is then measured
against `main` in a loop built for fast iteration (M5). Design choices are then made from its data and
profiles until the store is either the deliverable or discarded (M6).
[kde-desktop-spec.md](kde-desktop-spec.md) keeps the goal (1), the testing and benchmark cadence (3), management (4) and
the store's requirements R1-R7 (5.1). Where its milestones (2.2) or its decisions D1-D14 (5.2) disagree with M4-M6 below,
this plan holds until step U7 reconciles the spec. Branch names are local; nothing is pushed without the owner.

**Goal:** the KDE desktop scorecard clearly better than `main`, cold first, with no standing benchmark worse except an
accepted trade-off.

**Why the change** (owner, November 30). The staged form kept the store beside the private code path so that every step
stayed safe to back out of. That protected nothing the project needed. Whether the store pays off is a property of its
end state, and the staged form reached the end state only at M5. Meanwhile:

- every interim step cost time without any sharing. On `desktop-kde-browser-profile` (Mac mini M4, 4 vCPUs) boot 1 went
  from 305.9 s (S1) to 311.5 s (S2) to about 335 s (S3b), and Speedometer from 2.75 to about 2.45. S2's link rule added
  14.5% to `guest-build` and 4 s to the idle desktop;
- S4a's interim form (each vCPU placing its own copies in a store beside its unused private rows) measured 522 s and
  Speedometer 1.09, against 338.6 s and 2.43 with the store off. The causes were the interim form's sizing and its
  lookups stepping over peers' copies, not sharing;
- at draft 6's M4, shared blocks still left only through the dispatcher (D12), so M4's bar could not be met by design;
- the largest unknown, links in code that other vCPUs are running (D4), was untouched until M5.

**Architecture:** build the end state directly on the shared base S1-S3b plus S4a's placement; delete the per-vCPU code
path; accept an unusable tree during the build; then measure the prototype against `main` with counters that separate a
losing design from an unoptimized prototype.

**Tools:** Rust (`crates/abi`, `crates/runtime`, `crates/host`), `tools/natemu-test` for every test and number, the Mac
mini M4 for numbers, the M2 Max, M3 and rented M4 for builds and correctness runs, the x86 box for amd64 builds and the
KVM reference.

Each step names its **base**, **work**, **tests** (each new check shown to fail when it should) and **done when**.
"Unusable" means that from U1 to U4 the tree need not boot a guest: each step still builds and runs the unit tests of
what it touches, and nothing is gated or benchmarked until U4.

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
  `be88e684`'s cases with the same options, run once where not. `docs/dev/benchmarks.md` updated with every number that moved (known:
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

## M3 The shared base (S1-S3b) — done; S4a superseded

S1-S3b and S4a's placement are the base M4 builds on. They are recorded as built. Each step's design was reviewed before
its code (Fable or Astra), and its code by a model other than its author.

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

### S4a Owner-only placement — built, superseded

- **Built:** on `p2-store` (`be605cdf..f27e293f`), with the review fixes on `s4a-fix` (`d595474a`) and the performance
  fixes on `s4a-perf` (`03586c15`, design [s4a-perf-plan.md](s4a-perf-plan.md)). Never accepted: no review approval,
  smoke mosaic or D12 decision run.
- **Measured** (Mac mini M4, `desktop-kde-browser-profile`, one run each): store on, 522 s boot 1 and Speedometer 1.09
  (`20261129-183920-c7d2`, `f27e293f`); store off with the `invalidate_own` scan fixed, 338.6 s and 2.43
  (`20261129-194110-5305`, `cc6d0eaf`). `s4a-perf`'s fixes were never measured.
- **Kept by M4:** placement into the store's chunks; the per-chunk PC ownership published before the L2 CAS (R7, D13)
  and used by `block_at`, the host's audits and symbolization; the private frame-to-L1 `{slot, block}` index;
  reclamation through S3b's barrier with forward progress; the store sizing of `s4a-perf-plan.md` (1); and the fixes on
  `s4a-fix` and `s4a-perf` that do not belong to what U1 deletes.
- **Dropped by M4:** owner-only execution; the owner-salted keys of `s4a-perf-plan.md` (2), which exist only because
  every vCPU published its own copy; D12's interim exits; the store-off path.
- **Open:** 44 failures in the full `tests/system` run at `661801d1` were never triaged, and the base's full run at
  `f27e293f` never finished. U4 meets whatever remains of them in the new code.

Draft 6's S4b, M4 (S5) and M5 (S6) are replaced by M4-M6 below.

---

## M4 The unified store, the shortest way to a running prototype (not a barrier; the tree may be unusable)

Base: `unified-store` at `s4a-perf` (`03586c15`). One line: each step starts from the last one's tip. **The first
priority is a state ready for fast iteration** (owner, November 30). So M4 builds the end state from mechanisms that
already exist, with the fewest new ones, and design choices are made later from data and profiles (U6), not up front.
No tripwire or smoke run until U4. U4 reviews U1-U3's code together; only substantive correctness, execution or
reproduction defects block.

### U0 The design review: hypotheses for the data

- **Decided** (owner, November 30):
  - one code path, the store, with no private fallback;
  - D12 dropped: shared blocks are linked from U3 on;
  - D4's lock-free links are built in U3, not deferred to the end;
  - D9 and R6: the budget sizes the store only. A host that cannot fit the wanted size runs a smaller store with more
    capacity flushes;
  - D14: S4b is gone, and the head's writable private alias stays;
  - design changes are decided by data and profiling results, not by review.
- **The review** (Fable, November 30; read-only, nothing run). Verdict: the end state as written (shared-code plan plus
  D3) loses to `main`. Its costs fall on every cross-page transfer, on every vCPU, while L5 caps its benefit. Findings,
  ranked:
  1. **D3's checked link is the largest design cost.** A checked cross-page exit runs the dispatcher slot (13 words,
     two loads, a shared `br x1`; `cache.rs` `write_slot`), and its L1 entry then enters the guard stub (12 words;
     `execution.rs` `guard_words`), so it pays both checks. Measured at S2: `guest` +16.9 s (174.5 to 191.4 s), which
     only cancelled the relink, TLB, link and patch savings; `guest-build` +14.5%. An adopted block also arrives linked
     only inside its page.
  2. **The benefit ceiling is small and partly unmeasured.** Confirmed peer-live requests take 7.0-11.9% of pool and
     host time on the cold rows (L5.4). `peer_unknown` is 88-93%, because the diagnostic's presence table evicts.
     First-seen compiles (40-71% of host time) are untouched by any store.
     **Measured since** ([peer-live-exact.md](peer-live-exact.md), M4, diagnostic build, run `20261130-015636-0721`):
     with the classification made exact, `peer_unknown` falls to 0.5-1.0%, and confirmed peer-live work is 18-21% of
     pool and host seconds (42-48% of requests). L5.5's ranges become: `app-chromium-1:start` 0.73-2.25 s of 8.14 s,
     `session:idle-ready` 1.11-3.72 s, `session:shell` 0.95-3.19 s, `app-firefox-1:start` 0.76-1.86 s (before the
     store's own lookup and link costs).
  3. **The base is behind `main` before any sharing, and part of it is unexplained.** Speedometer: 3.10 at M1
     (`91fe2a1b`, `perf` build, L5), 2.75 at S1, about 2.45 at S3b, 2.43 at S4a store-off. Nothing attributes the
     roughly 24 s of boot 1 between S2 and S3b (S3 removed A1's low-CR3 plain links; S3b added `away` stores,
     `SPLIT_GEN` and `Mem::check` replay).
  4. **An all-or-nothing VM-wide flush turns one core's JIT churn into every vCPU's refill.** The record span fills
     first (265 bytes of record per 164 bytes of code) and sets the flush rate.
  5. **The `synced` rule adds a second trip to most links into fresh blocks** (estimate: up to +5-15 s of a 36.9 s
     `link` bucket).
  6. **With one vCPU the design is all cost.**
  7. **Kicks multiply:** every write to a hot JIT page kicks every vCPU that ever ran it (unmeasured).
- **Hypotheses**, each with the measurement that decides it (A on S2's data, in U3; the rest in U6, none built before
  its data says so):
  - **A. A guard that checks generations**, in place of D3's checked links. Already decided by data: S2 measured D3's
    checked links (`guest` +16.9 s, `guest-build` +14.5%), so U3 builds A's minimal form. Its later parts (a global-page
    code TLB, re-pointing forwarding chains) are decided by the exit-form counters, split by CPL.
  - **B. Stable and volatile region classes, reclaimed separately.** Decided by flushes by cause, and requests in the
    second after a flush.
  - **C. A deferred-link queue** for links the `synced` rule blocks, and no `isb` before `mrs cntvct_el0`. Decided by
    links deferred by `synced` and the trips they cost.
  - **Plain cross-page links: rejected** (Fable, follow-up). In a shared store a plain link asserts one vCPU's
    page-to-frame mapping under one address space, while the same shared source runs validly under others (forked
    processes, a library at the same address). So eager undo through records breaks peers (R3), and no undo is wrong.
    A lazy undo needs a check in the path, which is a guard. At one vCPU a lazy reset at lookup would need the per-page
    block lists U1 deletes: a second mechanism. If guard time shows in the counters, the next forms are links inside one
    2 MiB leaf (sound without records; but each `text_poke` would kill the leaf's blocks VM-wide, so count those first),
    then per-vCPU pads.
  - **Pointer authentication for link invalidation: rejected** (Fable, follow-up). A false accept silently runs wrong
    code: at the 15 PAC bits of 48-bit addresses, about 460 per boot at S2's 15M relinks, and never zero at any address
    width. A signed slot is also tied to one address space and one vCPU's key, so code shared between processes is
    re-signed at every switch. As a filter in front of an exact check it only adds cost, since the exact check is guard
    A. Whether HVF exposes PAuth stays unknown; the probe belongs to `return-prediction-plan.md` 4.6, if ever.
  - **Slimmer records.** Decided by which span fills first at a flush.
  - **D. Per-vCPU link pads** (a per-address-space code view) on shared exits: parked unless A's stub shows in the
    profile.
  - **The staging costs of S1-S3b** (finding 3): the stored runs' buckets are compared first, with no new runs.

### U1 Clean-up: the old design removed (the tree need not run)

- **Work:** remove the old design outright, before anything new is built. Nothing is kept working for a later step:
  where U2 or U3 builds the replacement, the old code goes now, and the tree is not expected to boot until U4.
  - the per-vCPU code path: the private code rows and their write aliases (the head and its writable alias stay), the
    private `META` reserve (`STORE_META_RESERVE`), and the zero-store table;
  - store-off: `NATEMU_STORE_OFF`, `budget_off` and the budget's fallback; the host keeps one layout and one budget;
  - owner-only mode: `only_owner`, the owner checks in the probes, the owner-salted keys, and `peer_blocks_skipped`;
  - D12's interim exit selection;
  - P1's private link records (`LINKS_VA`), relink and unlink;
  - the private kill path: `PAGE_BLOCKS`, `Block::next`, `cut_one` and `invalidate_own`;
  - what only served the staged comparisons: environment switches, counters and diagnostic modes for store on against
    off;
  - the tests, fixtures and test-family entries of everything above (store-off chains, owner-only fixtures, private-row
    mapping tests, parity checks), and the docs' references to them.

  The 44 `tests/system` failures at `661801d1` are not triaged here; U4 meets whatever remains in the new code.
- **Tests:** none beyond every `cargo check` configuration. The unit tests of code this step keeps unchanged still
  pass.
- **Done when:** a search for each item above finds nothing, and every `cargo check` configuration builds.

### U2 Every vCPU runs every live block, and a write kills it for all (D1, D11, R4)

- **Work:** shared-code plan sections 6 and 6a:
  - a lookup finds any vCPU's ready block that this vCPU may execute (D1's execute match: full RIP, both frames of a
    crossing block, PIC alias and compat32 checks), marks before reading, and fills its L1 from the shared record;
  - a specialization mismatch is never adopted and never offered again and again (D11);
  - a vCPU with an armed breakpoint, a stop RIP or host fences in the block's range runs its own unpublished copy;
  - guest stores and host DMA bump the page's generation and drain every vCPU's L1 entries of that frame through its
    frame index, in R4's order;
  - a safe generation rollover.
- **Tests:** the ones a measurement must be able to trust: U4's `xsmc-storm` (self-modifying code at 2-4 vCPUs, and
  DMA), `herd` (a competing reader of a record not yet ready), `spec-mix` and `bp-adopt`; a near-wrap generation unit
  case. Section 9's full mutation set runs before landing (U7).
- **Done when:** those cases pass at 1-4 vCPUs (targeted cases, not whole families).

### U3 Links in shared code: local links and guard A (D3, D4, D10)

- **Work:** shared-code plan section 4, with D3's cross-page rule replaced by guard A's minimal form (Fable, follow-up):
  - the L-b and L-s forms written through the one patch function (`patchable`; `stop::BAD_LINK` halts on any other
    pair), the `synced[v]` and `stamp` rule for every direct link, and no link undone before a flush;
  - **the generation in the code-TLB entry:** (page tag, frame, low 16 bits of the generation); the stub gains a fourth
    `movk`. A 16-word stub reserves a leading `nop` and an `adr x1, .` in its miss path for forwarding;
  - **code-TLB fills through the adopter protocol:** `mark(F)`, then `g = label(gen[F])`, the record's generations
    compared, `kept`, then the entry written with that same g and `{ctlb slot}` appended to F's frame-index chain;
  - **the drain:** a kill of F zeroes each listed code-TLB slot whose frame is still F, beside F's L1 items. A full arena
    clears the whole code TLB. A page whose low 16 bits wrap to 0 requests a full store flush;
  - **guarded links:** the linker patches `svc`→`b stub` when the target is guarded, live, of the same specialization as
    the source, and in reach. The armed-breakpoint count applies to guarded links as to local ones;
  - checked links into VM-wide dispatcher slots (D10) stay for computed exits, kernel edges (until a global-page code
    TLB) and unguardable targets;
  - counters: transfers by exit form split by CPL, guard misses, `guard_miss_dead` (a guard missing because its block
    died). Forwarding (about 40 lines in the resident) is built as soon as `guard_miss_dead` is non-trivial, expected on
    the first Speedometer run, since V8 writes new code into pages that hold live code.
- **Correctness of the code-TLB entry** (Fable): it is a per-page capability ("v holds F's bit at generation g"),
  filled and emptied under the same rules as an L1 entry, so plan section 6's argument carries over:
  - a pre-store write (`written`: clear, bump, post) refuses a fill whose `kept` ran after the clear. A fill whose
    `kept` ran before it is posted and drained. A mark between the clear and the bump is caught when the writer's
    writable install faults again and clears again;
  - a post-store recheck (fence, bump, clear, post) leaves a later label reading g+1, and a vCPU that labelled earlier
    is posted;
  - until the kick lands, a vCPU can pass an old stub into dead code, as through a stale L1 entry today;
  - after the drain and a refill, the entry holds g+1, so every old stub misses. This closes D3's hole.

  Rejected: loading the shared `gen[page]` in the stub (a second load from a line writers bump, a stub of about 18
  words), and clearing the whole code TLB on every drain (thrashes under V8).
- **Tests:** a `movz` word linked, a direct link written without the `synced` test, and a code-TLB drain skipped, each
  shown to fail; D5's stop tests extended to the new stub words; the paired-stop sweep at a link made by a peer;
  `relink-mutations`' successor for guard A.
- **Done when:** those pass.

---

## M5 Ready for fast iteration (a barrier: the loop works)

### U4 It runs right: the concurrency ladder, then the desktop

- **Work:** debug from the fastest case that can catch a bug up, never from a desktop boot (Fable, follow-up). Rungs:
  1. `tests/unit` Rust: the `shared` tests and mutations (seconds);
  2. invariant asserts in the `link-check` build, run under rung 3: `behind() == 0` and `patchable` at every patch,
     live by generation at every L1 and code-TLB fill, `BLOCK_READY` at every entry;
  3. K1 programs in `run_k1.py` / `run_s4a.py` at 2-4 vCPUs, block sizes default and 1, each also with a one-region
     store so reclamation runs constantly (seconds each);
  4. `flush-store`, `s3b-*`, `shared-stop*`, `mmio-flush-return` (tens of seconds);
  5. `tests/smp`: `coherence`, `sharedpt`, `kicks`, `corpora-c2` (minutes);
  6. `x3-stress`, `l4a-stress`, `io-stress-n4` (minutes);
  7. stress-ng's `code1` family (`icache`, `far-branch`, `funccall`), then `split` and `ipc1`;
  8. `guest-build` at 1 and 4 vCPUs, then `desktop-kde-browser-profile`, which is for performance only.

  The seeded delay hooks (`S3bHook`, `DeferControl`) widen races at four points: before `BLOCK_READY`, between clear
  and bump, before a link patch, before the barrier acknowledgement.
- **New K1 cases for the gaps** (each shown to fail on a mutation):
  - `xsmc-storm`: one vCPU cycles an immediate in a function while others execute it; the value never goes backwards
    and is final after an IPI handshake. Variants: in-page link, guarded link, computed exit, crossing block, RAM-alias
    write, DMA, one-region store;
  - `herd`: N vCPUs released together into the same never-seen chain of tiny functions, checksummed, repeated across
    forced flushes; adoptions and lost CASes above 0;
  - `link-peer`: vCPU 1 loops S while vCPU 0 places T and links; results right and link trips reach 0;
  - `spec-mix`: two vCPUs with different x87 guesses run the same compat32 code; per-vCPU reference results, at least
    one refusal, forward progress;
  - `bp-adopt`: a peer arms DR7 inside a block another vCPU placed and linked into, and takes #DB;
  - `guard-xkill`: vCPU 1 loops A→B over a guarded link while vCPU 0 rewrites B's page, with a preset-generation
    variant for the wrap;
  - `xas-link`: two vCPUs under different CR3s map S alike and T's page to different frames; each gets its own T.
- **Then:** `--tier smoke` on the families the store touches (system, smp, faults, boot, programs, io), and one code
  review of U1-U3 together by a model other than their authors.
- **Done when:** the ladder through rung 8 is clean and the review's substantive findings are fixed.

- **Ladder status** (`u23` @`ebc73ac2`, [stress-u4.md](stress-u4.md)): rung 6 (`x3-stress` 6/6, `l4a-stress` 2/2,
  `io-campaign` 9/9 including `io-stress-n2`/`-n4`) and rung 7 (stress-ng, all 18 parts at smoke size at 4 vCPUs: 151 of
  153 stressor runs pass and the 2 others are the listed expected failures; `code1`, `split`, `ipc1` again at
  `scale=0.25`: all pass) found no shared-store defect. Rented M4 and M2 Max. Rungs 3-5: [ladder-u1.md](ladder-u1.md)
  and the `u4-fix` work.

- **U4 done** (November 30): the ladder's rungs 1-7 pass at the tip; the `--tier smoke` mosaic on every family
  ([smoke-u4.md](smoke-u4.md), rented M4, M3, M2 Max) passes after its follow-ups (`smp/kicks` forged stops reworked
  for a shared store, the resident stack checker taught the `synced` stamp, the `synced` starvation fixed in U6), and
  the code reviews of U1-U3 and of `u6-guard` found no open substantive defect. Known gap kept: INVLPG inside a 1 GiB
  page drops only the 2 MiB region of the address (L1 global regions and both code TLBs), recorded in
  [u6-guard.md](u6-guard.md).

- **Known deviation, accepted** (orchestrator, November 30): the code TLB, like the guest-state alias and the dispatcher
  tables already were, lives in `GUEST_STATE_SLOT`, an address non-canonical for x86 but mapped in TTBR1 on Arm.
  Generated code makes no canonical check, so a guest load from that address at CPL 0 completes instead of taking #GP;
  stores still fault. The data is this vCPU's own page-to-frame pairs; nothing of the host or another VM is exposed.
  `frame-randomization` records it as the deviation the test already accepted for the tables (`u7-flakes` `a922d978`).
  Removing it (a canonical check on guest accesses, or moving the slot) is a separate exactness item.

### U5 The iteration loop

- **Work:** one loop that turns a change into numbers and a profile, with everything from framework cases:
  - **cases**, short first so a bad change fails fast: `guest-build` at 1 vCPU (nothing to share: the control) and at 4;
    then `desktop-kde-browser-profile` in its `perf` build (the cold rows and Speedometer);
  - **counters in the cases' reports**, not a scratch script: adoptions against host translate requests, lost compile
    races; capacity flushes by cause, barrier wait, requests in the second after a flush; kills, drains and kicks per
    kill; linker trips, links deferred by `synced`; transfers by exit form (sampled at stops), guard misses and
    code-TLB refills; L2 probe lengths; the buckets (lookup, miss, link, host, pool, guest);
  - **a profile** of the one case concerned (buckets, the EL0 sampler, guest `perf`), labelled an experiment;
  - **the baseline:** the M4's stored runs of `main` (`29426291`) with the same cases and options, and one run of
    `main` where none exists: done, [u-baselines.md](u-baselines.md) (`desktop-kde-browser-profile` at `main`: boot 1
    291.2 s, Speedometer 3.00, run `20261130-014520-72d5`). L5's peer-live counter made exact and run once on `main`:
    done, U0 finding 2.
- **The loop, as run** (Mac mini M4, in the prototype's checkout; P1, P4 and PD are the run ids `tools/natemu-test`
  prints; stop at the first `** worse` far beyond the noise and find its cause before the next case):

  ```sh
  ulimit -n 61440; eval "$(/opt/homebrew/bin/brew shellenv)"   # an ssh login: open files and Homebrew (docs/dev/testing.md)
  tools/natemu-test run --tier bench tests/bench/family.toml::bench/guest-build                # 1 vCPU: run P1
  python3 tools/vmlock.py shared python3 tests/bench/loop_compare.py .natemu/runs/P1 ~/natemu-m1-low-cr3/.natemu/runs/20261127-153100-7c60 --case guest-build
  TESTKIT_BENCH_VCPUS=4 tools/natemu-test run --tier bench tests/bench/family.toml::bench/guest-build tests/bench/family.toml::bench/guest-hackbench tests/bench/family.toml::bench/guest-locks   # run P4
  python3 tools/vmlock.py shared python3 tests/bench/loop_compare.py .natemu/runs/P4 ~/natemu-m1-low-cr3/.natemu/runs/20261127-152634-3439
  tools/natemu-test run tests/bench -k "desktop-kde-browser-profile and not warm"              # the perf case: run PD
  python3 tools/vmlock.py shared python3 tests/bench/loop_compare.py .natemu/runs/PD ~/natemu-ubase/.natemu/runs/20261130-014520-72d5
  touch .natemu/runs/{P1,P4,PD}/keep                                                           # kept past the 20 newest
  ```

  `loop_compare.py` prints each row with baseline, prototype, difference and the M4 noise of u-baselines.md section 1,
  and refuses runs from different machines.
- **Done when:** the loop's first run, the prototype against `main`, is in this section with its counters, and one turn
  of the loop (build, short cases, desktop, report) takes under an hour on the M4 (estimate; the desktop case is most of
  it).

---

## M6 Store complete (a barrier; the deliverable)

- **First loop run** (Mac mini M4, 4 vCPUs, prototype `u23` @`85dbe06e` against `main`'s stored runs, one run each,
  `loop_compare.py`):
  - `desktop-kde-browser-profile` (`20261130-032344-b7ac` vs `20261130-014520-72d5`): boot 1 291.22 → 264.27 s
    (-9.3%, noise ±2.5), `session:idle-ready` 27.51 → 26.31 s (-4.4%, ±2), `app-chromium-1:start` 8.14 → 6.88 s
    (-15.4%, ±0.6), Speedometer 3.00 → 4.10 (+37%, ±0.13).
  - Buckets of boot 1 (vCPU-s): `pool` 44.96 → 3.18, `host` 95.75 → 64.12, `link` 37.87 → 11.55, `relink` 8.57 → 0;
    worse: `lookup` 23.56 → 42.15, `miss` 22.80 → 33.82; all buckets 521.8 → 423.8.
  - `guest-build` at 1 vCPU (`20261130-032248-898e` vs `20261127-153100-7c60`): total 15.044 → 16.025 s (+6.5%,
    ±0.07): over the 3% bar.
  - Counters naming U6's first costs: 78.5M L1 entries emptied by 223k CR3 loads; 23.2M guard misses, 2.4M at a dead
    block's stub (forwarding); 24.3M linker trips for 10.7M links; 1.6M links deferred by `synced`. (`adoptions` counts
    every L1 fill of a peer's block, not first adoptions per block: to be split.)

- **First loop, the rest** (same machine and commit, runs `20261130-033601-5ea1`, `-033647-31ea`, `-034206-23a2`
  against `20261127-152634-3439`, `-155550-6ef8`): `guest-build` at 4 vCPUs 8.342 → 7.744 s (-7.2%; no repeat, noise
  unknown; `cold_exits` 45 → 538); `guest-hackbench` at 4 vCPUs 8.876 → 9.723 s (+9.5%, ±0.13); `guest-locks` at 4
  vCPUs 13.581 → 17.324 s (+27.6%, ±0.48); standalone `speedometer-natemu` (plain build) 3.157 → 2.993 and 2.965
  (-5 to -6%, two runs). So the desktop `perf` case's Speedometer gain needs the plain-build desktop pair to confirm
  it, and the lock- and switch-heavy cases lose about what `main`'s A1 low-CR3 plain links gave (L6.4: -21% on
  `guest-locks`): U6's first targets with the kernel edges' code TLB.

- **Plain-build desktop pair** (Mac mini M4, `desktop-kde-browser`, 4 vCPUs, `main` `29426291` run
  `20261130-035146-91bc` against prototype `u23` @`385fc86f` (review S1, M2 fixed) run `20261130-035643-bc43`, one run
  each): boot 1 288.77 → 240.36 s (-16.8%), `session:shell` 21.30 → 19.98 s (-6.2%, within its ±2), `session:idle-ready`
  26.24 → 22.19 s (-15.4%), `app-chromium-1:start` 7.79 → 6.44 s (-17.2%), `app-chromium-2:start` 3.79 → 2.67 s (-29.7%,
  just inside twice the noise), `app-firefox-1:start` 9.03 → 7.74 s (-14.3%), `app-firefox-2:start` 4.08 → 2.32 s
  (-43.2%), Speedometer 2.97 → 4.17 (+40%). The `perf` case's gain was not a logging artefact: the plain build gains more.

- **After the review fixes** (Mac mini M4, `unified-store` @`be33f16c`, one run each): `guest-build` at 1 vCPU
  15.044 → 14.925 s (-0.8%, within the 3% bar; `cold_exits` 54 → 0; run `20261130-040646-ff8f`); at 4 vCPUs
  (`20261130-040505-4713`) `guest-build` 8.342 → 8.134 s (-2.5%), `guest-hackbench` 8.876 → 10.136 s (+14.2%, ±0.13),
  `guest-locks` 13.581 → 15.327 s (+12.9%, ±0.48); standalone `speedometer-natemu` 3.157 → 2.931 (-7.2%; three prototype
  runs 2.93-2.99, run `20261130-040736-9d9a`). Open: the switch-heavy 4-vCPU cases and the standalone Speedometer, whose
  steady state (JIT execution, not cold compiles) is what U6's link and guard work targets.

### U6 Iterate on the data

- **Work:** take the largest cost the loop shows, change the design or the code that causes it (U0's hypotheses first,
  where their deciding measurement points at them), and run the loop again. One A/B per change set, against the
  prototype's last run on the M4. Each experiment's numbers and result are recorded here, kept or not.
- **Go / no-go**, judged on event counts after the experiments, not on the first run (the design fixes counts, the
  implementation fixes time per event):
  - **go:** the cold start rows (`app-chromium-1:start`, `session:idle-ready`) better than `main` beyond twice their
    noise, Speedometer not worse beyond noise, and `guest-build` at 1 vCPU within 3% of `main`;
  - **keep iterating:** the counts meet the design's aim, so repeat requests fall by the peer-live share, flushes ×
    vCPUs stay at or below `main`'s private flushes, and checked transfers stay a small share of cross-page transfers.
    But the resident buckets still cost more per call than `main`'s;
  - **no-go:** the counts meet the aim, per-call costs are at `main`'s level, and the rows are still not better. The
    design loses, and the branch is parked with this record.

- **A/B 1: `u6-lookup` @`4a156d7c`** (lookup hit path without `remap_record`, `sys_fast` entering from L1; Mac mini M4,
  one run each, runs `20261130-044930-af57`, `-045111-64e9`, `-045128-a5e4`, `-045624-bf94` in `~/natemu-u6l`):
  - against the prototype at `be33f16c`: `guest-hackbench` 4v 10.136 → 8.841 s (-12.8%, ±0.13), `guest-locks` 4v
    15.327 → 16.792 s (+9.6%; pass 1 +22%, pass 2 -4%: the prototype's `guest-locks` passes spread by about ±0.7 s
    across its three runs, more than `main`'s ±0.48, so one run does not decide it), `guest-build` 4v 8.134 → 7.763 s,
    `speedometer-natemu` 2.93 → 3.02;
  - against `main`: `guest-hackbench` 4v -0.4% (level), `guest-build` 1v +0.7% (within the bar), 4v -6.9%,
    `speedometer-natemu` 3.02 against the same day's 3.34 (-9.6%), plain desktop boot 1 288.77 → 249.03 s (-13.8%),
    `app-chromium-1:start` -16.9%, Speedometer in the desktop 2.97 → 4.25 (+42.9%);
  - against the plain desktop at `385fc86f`: boot 1 240.36 → 249.03 s (+3.6%), `session:idle-ready` +2.3 s. Between the
    two commits are the review fixes and this change set. Suspect, unmeasured: M3's `dsb ish` before every `eret` (one
    per resident trip). To be measured in the same build with and without it.

- **A/B 2: `u6-refill` @`046a523c`** (refill at a translation's address first; a fill gives its page back the L1
  entries the last CR3 load emptied; the fast miss path walks to fill the page record; Mac mini M4, one run each, runs
  `20261130-060658-7322`, `-060826-0245`, `-060843-624f`, `-061339-35b4` in `~/natemu-u6r`), against A/B 1's runs:
  `guest-hackbench` 4v 8.841 → 9.519 s (+7.7%, beyond ±0.13), `guest-locks` 4v 16.79 → 17.10 s, `guest-build` 4v
  +2.6%, 1v 15.154 → 15.459 s (+2.0%), plain desktop boot 1 249.0 → 249.8 s (level), `speedometer-natemu` 3.02 → 2.97.
  The counts it moved (misses -20%, full entries -40% on `speedometer-profile`) did not become time: **not kept**.

- **A/B 3: `u6-guard` @`cd2aeef8`** (forwarding at dead guard stubs; a global-page code TLB so kernel one-page edges
  are guarded-direct; `synced` stamped at resident entry and before the `eret` with no per-trip barrier, a kick for a
  vCPU that stays in generated code while a link waits, a checked fallback after 100 ms, a queue of 8 deferred links;
  review [u6-guard.md](u6-guard.md); Mac mini M4, one run each, runs `20261130-063823-3afb`, `-064005-d1a2`,
  `-064022-66ee`, `-064511-7cc8`, `-064913-858e` in `~/natemu-u6g`), against A/B 1:
  `guest-hackbench` 4v 8.841 → 8.542 s (-3.4%), `guest-locks` 4v 16.792 → 15.794 s (-5.9%), `guest-build` 4v and 1v
  level, plain desktop boot 1 249.03 → 238.64 s (-4.2%), `speedometer-natemu` 3.02 → 3.19. **Kept.**
  Against `main`: `guest-hackbench` -3.8%, `guest-locks` +16.3%, `guest-build` 1v +0.2%, 4v -7.2%, plain desktop
  boot 1 -17.4% (`app-chromium-1:start` -17.2%, `app-firefox-1:start` -14.4%), `speedometer-natemu` 3.19 against the
  same day's 3.34 (-4.5%). Perf desktop (`-064913-858e`): Speedometer 4.30 (+43.5%); `miss` +13.8 and `lookup` +7.8
  vCPU-s still above `main`; 1.78M checked links, of them 918k into PIC targets, 507k from PIC sources, 318k out of
  `b` reach; `links_checked_by.stuck` 0; 1.70M deferred links, 111k kicks. `NATEMU_GTLB` and `u4-gtlb-off` are
  experiment knobs to remove before landing.

- **A/B 4: `u6-peek-only` @`e768c2f9`** (only the fast miss path's write-free page walk; Mac mini M4, runs in
  `~/natemu-u6p`), against A/B 3: `guest-hackbench` 4v 8.542 → 9.005 s (+5.4%, beyond ±0.13), `guest-locks` 4v level,
  `guest-build` 1v +0.7%, plain desktop rows -1 to -8% but boot 1 +2.3% (inside the plain case's ±5 s), `speedometer-natemu`
  3.19 → 3.18. No gain where it was aimed and a loss on the process-heavy case: **not kept**.

- **A/B 5: `u6-guard` @`8b1de40b`** (a guard stub for position-independent translations that takes the page from x0,
  so their L1 entries outlive CR3 loads and links into them are guarded-direct; `NATEMU_GTLB` removed; Mac mini M4, runs in
  `~/natemu-u6pic`), against A/B 3: `speedometer-natemu` 3.19 → 3.50 (+10%; the same day's `main` 3.24-3.34);
  perf desktop boot 1 262.0 → 239.3 s, `guest` 167.3 → 152.6, `lookup` 31.4 → 19.0 vCPU-s, `l1_emptied.cr3` 78.2M → 2.4M,
  `adoption_refills` 81.7M → 35.6M, checked links 1.78M → 1.17M; plain desktop level with A/B 3 (boot 1 236.4 s, -15%
  against the same day's `main` repeat). The first single runs read `guest-hackbench`/`guest-locks` 4v +9%; two
  interleaved repeats of each build (runs `20261130-080017-ae40` … `-080142-f9f4`) put both inside the prototype's
  spread (`hackbench` passes 3.16-3.62 against 3.17-3.76 s, `locks` 7.38-7.70 against 6.16-7.66 s): the prototype's
  4-vCPU lock and switch cases spread far wider than `main`'s. **Kept.**

- **`guest-locks` at 4 vCPUs: `u6-locks`** ([u6-locks.md](u6-locks.md); experiments on the rented M4, both sides
  there). The gap is what A1 gave `main`: `main` with `NATEMU_LOW_CR3=off` runs at the prototype's time (bench
  `guest-locks`, 4 vCPUs, passes 6.89 to 7.25 s against 5.29 to 5.55 s, the prototype 6.66 to 7.30 s). With no
  contention (1 vCPU) the round costs 8% more (1.3 ns), and that is its four guard stubs (8.3% of the round's samples,
  bench `guest-locks-sample-4`): two guarded calls and two returns whose L1 entries enter the stub. The critical
  section holds two of the four, so it is not longer in proportion; contention multiplies the round's cost.
  - **Built:** in a low-CR3 period (`main`'s rule) a vCPU's L1 entry of an absolute user guarded block enters its
    body, listed and emptied as an unguarded block's. Its own table only: sound in a shared store. At 1 vCPU it takes
    back 0.12 of the 0.26 s. K1 `u4-l1-direct` and its negative control. The Mac mini's A/B decides.
  - **Designed, not built:** a check that falls into the body for direct links. Its bound (an unsound build with plain
    user links) is 5.8% at 1 vCPU and inside the spread at 4.
  - **Open:** with every user stub gone the prototype is still about 16% above `main` at 4 vCPUs on that machine
    (+11% system calls, more thread switches and idle entries, 35 ns more resident time a trip in the `perf` build).
- **A/B 6: `u6-locks` @`fe773977`** (A1's L1 half in a shared store: in low-CR3-rate periods a vCPU's L1 entries of
  user guarded blocks enter the body, listed and emptied like an unguarded entry; per vCPU, no shared word; record
  [u6-locks.md](u6-locks.md)). Mac mini M4, interleaved against `8b1de40b` (same code as `8c2ae5c4`), runs
  `20261130-083311-badb` … `-083636-873c` in `~/natemu-u6pic` / `~/natemu-u6lk`: `guest-locks` 4v passes 7.36/7.41,
  6.37/7.35 → 6.56/6.45, 6.59/6.64 s (about -8%, and a much tighter spread); `guest-hackbench` 4v 3.39/3.37, 3.44/3.48
  → 3.72/3.27, 3.28/3.32 s (level); `guest-locks` 1v 3.74/3.73 → 3.65/3.53 s; `guest-build` 1v 7.035/5.649 →
  6.861/5.581 s; `speedometer-natemu` 3.46 (3.50 before, within its spread). **Kept.** The guard stub's other half
  (a falling-through check in place of the stub) was bounded by an unsound build at about 1 ns of the round and is not
  built; what remains of `guest-locks` against `main` is per system call and more guest thread switches.

- **A/B 7: `u6-locks-sys` @`acca6257`** (the system-decode cache holds 32 decodes slotted by more of the RIP; at 8
  slots glibc's two futex system calls evicted each other, 30% of `guest-locks`' system calls missing, 3% now).
  Mac mini M4, three interleaved rounds of `main` (`~/natemu-ubase`), the tip `60053f93` (`~/natemu-u6lk`) and the
  change (`~/natemu-u6s`), runs `20261130-085501-bfe6` … `-090027-23d5`; means of six passes:
  `guest-locks` 4v `main` 5.73, tip 6.25, change 5.98 s (+4.4% against `main`); `guest-hackbench` 4v `main` 3.27, tip
  3.49, change 3.30 s (level with `main`); `guest-locks` and `guest-build` at 1 vCPU unchanged. **Kept.**

- **A/B 8: `u7-compat` @`29b2481e`** (system-decode cache: INVLPG and #PF drop only their 2 MiB region, two ways a set;
  `miss_fast` probes it first and admits what it looks up; far JMP/CALL/RET join `sys_fast`; record
  [u7-compat.md](u7-compat.md)). Mac mini M4, two interleaved rounds against the U7 candidate `b0be4cc2`
  (`~/natemu-u7`, `~/natemu-u7c`, runs `20261130-112549-c238` … `-113701-8a05`): `mixed-far-natemu` 2,410 / 2,465 →
  1,767 / 1,767 ns an iteration (`main` 1,783: level); `guest-hackbench32-int80` 27.86 / 29.46 → 26.80 / 26.60 s (-7%;
  `main` 25.37, so +5% left); `guest-mem`, `guest-build`, `guest-hackbench`, `guest-7zip` at 1 vCPU level (the change's
  first round was slower on every case at once, a disturbed round; the second is level). `guest-mem`'s +8% against
  `main` stays: the kernel's guard stubs between global pages and per-trip costs ([u7-compat.md](u7-compat.md)).
  **Kept.**

- **A/B 9: `u7-io5` @`7f87af8d`** (shared L2 files a record under its own address, `hash_at`; templates from a
  per-vCPU hint table only; record [u7-io5.md] on its branch). Mac mini M4, one run each against the U7 candidate
  `b0be4cc2`, runs in `~/natemu-u7i`: `io5-solo32` use, compared, 454.4 → 290.0 s (`main` 313.6, so -7.5%);
  `guest-build` 1v -1.0%, 4v +2.6%. But the plain desktop regresses (`20261130-123340-0dd5` against
  `-101019-…`/`-103652-f3fd`): boot 1 235.1 → 240.2 s, `session:idle-ready` 20.5 → 24.9 s (+21%), Chromium 2nd start
  2.62 → 3.22 s, Firefox 2nd start 2.11 → 3.37 s (+60%); perf desktop `pool` 4.25 → 8.87 vCPU-s, `reuse` 5.28 → 2.88:
  the per-vCPU template hint gives up cross-vCPU and cross-process template copies. **Not kept as is;** being redone
  with a bounded shared template index by frame key next to `hash_at`.

- **A/B 10: `u7-cr3` @`87451616`** (global L1 entries no longer on the CR3 list: a CR3 load walks only what it must
  empty, as `main` does; [u7-cr3.md](u7-cr3.md); rented M4 experiment: 3,867 → 674 ns a CR3 load on `int80`, `main`
  616). Mac mini M4, two interleaved rounds against `eac03c7d` (`~/natemu-u7c`, `~/natemu-u7cr`, runs
  `20261130-124637-8283` … `-130000-3894`): `guest-hackbench32-int80`, `guest-mem`, `guest-build` at 1 and 4 vCPUs,
  `guest-hackbench` and `guest-locks` at 4 level (the per-load saving, about 0.2 s a boot on `int80`, is inside these
  cases' noise); plain desktop boot 1 231.5 → 223.4 s (inside its ±5 s), every row level. **Kept** (correct, removes a
  scan, no cost).

- **A/B 11: `u7-io5` @`25d42054`** (A/B 9's redo: besides `hash_at`, one shared absolute template a frame key in the
  L2, then the vCPU's hint; [u7-io5.md](u7-io5.md)). Mac mini M4, one run each in `~/natemu-u7i` against the stored runs
  of the candidate `b0be4cc2` and of A/B 9: `io5-solo32` use, compared, 454.4 → 279.3 s (`20261130-133541-6646`;
  `main` 313.6, so -11%); plain desktop (`-134248-cd7b`) boot 1 235.1 → 235.8 s, `session:idle-ready` 20.5 → 21.4 s,
  Chromium's second start 2.62 → 2.49 s, Firefox's 2.11 → 2.02 s (A/B 9: 3.37), Speedometer 4.35; `guest-build` 1v
  level (7.02 / 5.58 s against 6.93 / 5.57), 4v 3.15 / 2.15 s (A/B 9 3.28 / 2.19). **Kept**, MODE 55 at the merge.

- **A/B 12: `u7-fallthru` @`9bbd7c10`** (an absolute guarded block's guard as a nine-word check that falls into its
  body, its miss path in the lead; [u7-fallthru.md] on its branch), stacked on `d886e7da` as `u7-ft-ab` `7c807c83`.
  Mac mini M4, two interleaved rounds against `d886e7da` (`~/natemu-u7c`, `~/natemu-u7cr`, runs
  `20261130-134950-74a8` … `-135623-bf2e`): `guest-7zip` 1v 3.65 / 3.68 → 3.67 / 3.69 s (the case it was for: level),
  `guest-mem`, `guest-build` 1v and 4v level, `guest-locks` and `guest-hackbench` 4v inside their spread;
  `speedometer-natemu` 3.46 / 3.40 → 3.53 / 3.52 (one run each, `-135658-40b8`, `-140126-aa9c`); plain desktop
  (`-140551-1754`, one run) boot 1 235.8 → 226.8 s, but Chromium's second start 2.49 → 3.14 s and Firefox's 2.02 →
  2.99 s; `shared-stop::tail` fails on the stack (M2 run `20261130-135027-8d6d`). **Not kept:** no gain on 7-Zip, and
  the residual +2.6% there is left as a trade-off candidate.

- **A/B 13: `u7-trip` @`428fdd07`** (`find_from` takes a current system decode or L1 block before the full lookup;
  [u7-trip.md] on its branch; rented M4 experiment: shared-L2 lookups 5.92M → 0.41M on `guest-mem-profile`,
  `guest-mem` -2.7% on a shared machine). Mac mini M4, against `d56894a0` (`~/natemu-u7c`, `~/natemu-u7cr`; one run
  `20261130-163345-5db8` … `-163641-c1dd`, then two interleaved rounds `-163722-38c0` … `-164054-dc99`): `guest-mem` 1v
  6.524 / 6.531 → 6.443 / 6.450 s (-1.2%; the base's five runs today spread 6.50-6.55), `guest-hackbench32-int80`
  25.31 / 25.73 → 25.80 / 25.78 s (+1.4%, inside the base's 25.14-25.73), `guest-build` 1v, `guest-mem` 4v,
  `guest-hackbench` and `guest-locks` 4v level. **Not kept:** no gain beyond the noise on the Mac mini for a new path.
  `guest-mem` 1v stays about +5% against `main` (the kernel's guard stubs between global pages: a design change).

- **SciMark at the final build** ([u7-scimark.md](u7-scimark.md); new bench case `guest-scimark-sample`; rented M4
  experiments). Sparse: placement only (the same hot code and words on both sides, no store mechanism in its samples;
  the store's 3,183-3,562 Mflops inside `main`'s 3,145-3,963). Monte Carlo: about -10% from the guard stub on its two
  cross-page calls into `Random_nextDouble` an iteration (8-9.5% of its samples, none on `main`), plus a per-boot
  placement mode on both sides (the callee's hot entry at 4 mod 8: about -10%). Both fixes are design work: the
  check that falls into the body did not move `guest-7zip` or `guest-mem` (A/B 12), and 8-byte hot entries need a
  rule for the hot zone's shared first word.

### U7 Land

- **Work:** section 9's full mutation set; the gate at the exact commit (a mosaic allowed); the scorecard against `main`
  (spec 3.1), confirmed with the plain-build cases; the standing set in full; `docs/dev/benchmarks.md`; the PR.
- **`io5-solo32`: `u7-io5`** ([u7-io5.md](u7-io5.md); experiments on the rented M4, all sides there). The standing
  set's largest regression was the shared L2's key: it left out the RIP's page, so every address a frame's code ran
  at (one per exec'd process) was a live record in one probe chain, and a lookup read them all (bench
  `io5-solo32-profile`: `lookup` 26.9 to 315.2 vCPU-s, `place` 2.8 to 73.9). Built: a record that runs at one address
  is filed under it; one shared absolute template a frame key, then the vCPU's hint (first form, hint alone: configure
  132.6 to 39.8 s against `main`'s 40.3; the use launch 450.8 to 282.8 s against 304.7). Mac mini: A/B 9 and A/B 11.
- **The gate at `d56894a0`** (a mosaic, each family on one machine, November 30): M2 Max `20261130-142953-8cdf` (unit,
  static, interp, correctness, diag, smp, bench: 28,936 passed; the one `needs afp` variant ran on the M3), M3
  `20261130-142958-ebc4` (devices, fp and the unit AFP variants: 5,181 passed), Mac mini M4 `20261130-142957-68ff` (boot,
  io, programs: 3,420 passed), and system and faults on the M2 `20261130-145708-48ae` (70,589 passed; `shared-stop-d5`
  failed its `step-dispatch-merge` race at load 16 and passed alone twice at load 5). The rented M4's system and faults
  run (`20261130-142957-ff9b`) failed only the `k2-*` kick cases (its throttled host kicker) and `shared-flush-store`
  (a load flake that passed alone at `d886e7da`); both pass in the M2's run. Load flakes to fix after landing:
  `shared-stop-d5` (`spurious-resume`, `step-dispatch-merge`), `shared-flush-store` (`store-gen-rolled-dma`),
  `k1-place-global@3` (one extra revalidation).
- **Done when:** the owner approves the PR. **The project's deliverable.**
- **The standing set's three 1-vCPU regressions: `u7-compat`** ([u7-compat.md](u7-compat.md); experiments on the
  rented M4, both sides there, one run each). `mixed-far-natemu` (1,735 → 2,390 ns an iteration) and
  `guest-hackbench32-int80` (25.4 → 27.7 s) were the far transfers and the kernel's IRET reached by computed exits:
  dispatcher misses whose decode the fast miss path looked up in the shared table every time, and for a far transfer
  left to the full path. `guest-mem` (5.99 → 6.31 s) had its decode cache emptied by every page fault, which turned
  out not to be its time.
  - **Built:** the fast miss path uses the decode cache and admits what it looks up; JMP, CALL and RET far run in
    `sys_fast` and from the fast miss path; INVLPG and #PF empty the decode cache's entries of their 2 MiB region
    only; the cache has two ways. MODE 53. K1 `u4-sys-drop` and its negative control.
  - **Result:** `mixed-far-natemu` level with `main` (1,730 to 1,762 ns), `guest-hackbench32-int80` 2 to 3% above it
    (25.9 to 26.2 s), `guest-mem` unchanged. The Mac mini's A/B decides.
  - **Open:** `guest-mem`'s gap is the kernel's guard stubs between global pages (961 samples of bench
    `guest-mem-sample`, none on `main`) and three resident costs (`shadow` +20 ns a fault, the `sys_fast` trip
    +22 ns, the CR3 load, which is the `u7-io5` track's).

---

## Machines

| When | M4 | M2 Max | M3 | Rented M4 | x86 box |
|---|---|---|---|---|---|
| M1 | L2's and L4's runs, L5, L6 | L2's runs, builds, gate | gate (AFP units, devices) | gate | KVM reference if needed |
| M4 (U0-U3) | idle, or other work | builds, unit tests | unit tests (AFP) | targeted system and smp cases | amd64 builds |
| M5 (U4-U5) | U5's runs | smoke, debugging | smoke (AFP units, devices) | smoke (system, faults) | amd64 builds |
| M6 | A/B runs, the scorecard, the standing set | gate, builds | gate | gate | amd64 builds, references |

The M4 runs only timed cases, alone. Its disk is kept above 15 GB free before a desktop run (each run leaves about
2.5 GB).

## Risks

- **The design loses (U5 no-go).** The branch is parked, `main` is unaffected, and the record says why.
- **The tree stays unusable longer than expected.** U4 debugs one failing case at a time from the smallest (system
  family, then `guest-build`, then the desktop). The branch can always be discarded.
- **Concurrent patching and self-modifying code are wrong in shared code.** Section 9's mutations run in U2 and U3, and
  stress at 4 vCPUs in U4.
- **S1-S3b's own costs are inside the prototype's number** (about 10% on the browser profile before any sharing). U5's
  buckets name them, and U6 removes what U0 lists as staging only.
- **A coordinator outage.** Assignments expire at their named tip (spec 4.1).

## Review

- Reviews 1-4 of drafts 1-4 (GPT-6.2 Astra): spec section 7.
- [x] Draft 7: Fable's design grill (U0), November 30. Its proposals are hypotheses that U6 decides from data (owner).
- [ ] The owner.
