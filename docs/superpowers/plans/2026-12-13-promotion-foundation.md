# Tier-0 promotion implementation plan

> For implementation agents, use `superpowers:executing-plans` for the combined build or
> `superpowers:subagent-driven-development` for independent work. Track the checkpoints below.

**Goal.** Find out whether selectively replacing hot Tier-0 code with synchronous fexc pays for
itself while retaining Tier-0's startup advantage. Start at `22f62666` and keep the default unchanged.

**Architecture.** One Rust implementation across the ARM64 emitter, EL1 resident and host, using
the existing code store, one public entry per owner and a private replacement. Follow the
[handover and PIC design](../specs/2026-12-13-promotion-foundation.md) and the
[five constraints](../../design/translation.md#promotion-design-constraints-for-future-step-2-candidates).
Use the existing Python test framework and TOML launches.

**Scope.** Build the working path once, including shared PIC entries and SMP. Take a one-vCPU
measurement as soon as the path runs. Keep forced selection and identical re-emission as diagnostic
modes of that path. Defer workers, arbitrary region formation, internal loops, cross-page optimization,
new recovery maps and allocator redesign. Record results and changes of direction in the local goal
state. Harden the version worth keeping in one checkpoint.

## 1. Establish the controls

- [ ] On the Mac mini M4 check existing runs for matching revision, launch, inputs, vCPU count and
  noise. Reuse matches. For missing controls use [the bench harness](../../dev/testing.md#benchmarks)
  with the existing `guest-zstd` case in [tests/bench/family.toml](../../../tests/bench/family.toml).
  Keep its launch unchanged for fexc. For Tier-0 add just the following line under
  `[suite.cases.guest-zstd.launch]` for that experiment. Keep the rendered launch with each result.

  ```toml
  debug.translation.tier0 = true
  ```

  ```sh
  TESTKIT_BENCH_AT=22f62666 TESTKIT_BENCH_VCPUS=1 tools/natemu-test run tests/bench/family.toml::bench/guest-zstd
  ```

- [ ] Require both verification passes, no contention and the intended mode. Record cold `wall_s`,
  warm `wall2_s`, polling bounds and spread separately. Restore the case after each experiment.
  Collect these controls alongside the build. The difference between the two policies informs the
  choice of producer. It does not decide whether to build the foundation.

## 2. Build the real handover

Keep these changes together. Leave promotion off until a reachable entry, its copies, the installer
and recovery all obey the same rules.

- [ ] Wire a proposed `debug.translation.promotion` mode through [launch](../../../crates/launch/src/debug.rs),
  [host settings](../../../crates/host/src/debug.rs), [control words and stats](../../../crates/host/src/execution.rs)
  and [the execution ABI](../../../crates/abi/src/execution.rs). Use `off` by default, `slot` for
  layout alone, `identical` for re-emission and `fexc` for real promotion. Require Tier-0 for the
  enabled modes. Declare `promotion_threshold` (positive samples per owner), `promotion_budget_bytes`
  (per store epoch) and optional `promotion_force_rip` (directed tests only) in the same strict
  TOML group. List them in `--help-debug`. Pass the mode through `linux.rs` to
  [the startup banner](../../../crates/host/src/probe.rs) and report the effective settings.
- [ ] Bump execution `MODE` from 65 to 66 and update both ABI and host version tests. Keep
  `store::Header` below `SYNCED_OFFSET` (0x2000). Align the bounded claim table and shared byte
  counter after `store::limits_at(MAX_VCPUS)`. Assert they end by `cache::BLOCK` and per-vCPU
  `Control` still fits before `L1_OWNERS`. Clear shared state in `reclaim_store_stopped` and
  private nominations and deferred installs in `cache::reset`.
- [ ] In [EmitConfig](../../../crates/abi/src/tier0/mod.rs) make slot emission explicit, default false.
  In [emit_all](../../../crates/abi/src/tier0/emit.rs) keep the body offset at the entry word.
  Reserve the slot before emitting any instruction, site, link or relocation.

  ```rust
  self.code.emit(0)?;
  let body_offset = self.code.offset();
  if cfg.promotion_slot {
      self.code.nop()?;
  }
  ```

- [ ] Have `try_tier0` and `place_tier0` agree on `SLOTTED`. In [cache](../../../crates/runtime/src/cache.rs)
  normalize the word before scanning or copying and keep slotted records unsplit. Implement the
  [copy and tail rules](../specs/2026-12-13-promotion-foundation.md#entry-copying-and-inspection)
  before enabling the patch. Keep the original, a shared translation made from it and the detached
  bodies independently identifiable. Verify byte-identical emission in off mode.
- [ ] In [resident execution](../../../crates/runtime/src/execution.rs) handle RF and interrupt
  shadows in `find_from` and both `sys_commit` continuations. Preserve committed system effects.
  Check the invariant in `try_enter`. Share the entry test between `entered_rip` and `doorbell`,
  including stale RF clearing. Recognize `entry + 4` only on a slotted owner, regardless of
  later patching. Use `running_rip` and the existing PIC body bucket for both the slot and the
  word after its NOP. Exercise a pending stop on either side of the switch.
- [ ] Factor the checked commit through `on_ready` out of
  [publish_record_capped](../../../crates/runtime/src/cache_s1.rs). Keep public publication unchanged.
  For all detached records force `want = 0` and `hot_size = 0`. Preflight both owned chunks,
  alignment, PC index, budget and branch reach without changing cursors. Require
  `oracle_ids_used < ORACLE_MAX` when `check_block_at != 0`. Commit code, metadata and PC
  ownership, then stop before table insertion.
  Assert that lookup still returns the public owner and native PC lookup identifies both bodies.
- [ ] Revalidate owner, candidate, generations and peer stamps on every commit attempt. Increment
  `direct_links` with `SeqCst` before reading `armed_count` and checking `limited` over the
  candidate's full extent or `any_limit()` for PIC. Factor private `patch_word` out of `cache::patch`.
  Retain alignment and `patchable` checks, one `SeqCst` CAS and code sync on success. Leave
  `links_lost` in the link wrapper. Count promotion races and abandoned committed bytes separately.
- [ ] Require an unslotted target for the x87 skip in `link_entry`. In host `check_links` and
  `region_evidence` exclude detached public destinations and allow `entry + 8` only for a proven
  run-test skip. Audit the actual slot, forwards and detached outgoing links. Keep detached
  records in native PC and occupancy accounting.

## 3. Feed it hot entries and admitted code

### Sample interrupts and selection

- [ ] Share one bell source between selection and profiling in [linux.rs](../../../crates/host/src/linux.rs),
  [sampler.rs](../../../crates/host/src/sampler.rs) and [bell.rs](../../../crates/runtime/src/bell.rs).
  Move the active `bell_intid` and held real INTID to per-vCPU `cache::Control`. Initialize before
  running the vCPU. Use `bell_intid != 0` for `is`, `Bells`, `bells_only` and `wfi` in all builds.
  Keep selection independent of `PCID_STUDY`, profile files and the guest control port. Keep
  `gates.S` timing, `bell::left`, the ring and object capture behind `profile`. Retain the existing
  exclusion between `profile` and `pcid-study`.
- [ ] Preserve [event acknowledgement](../../../crates/runtime/src/execution/events.rs) and
  [LAPIC waits](../../../crates/runtime/src/execution/lapic.rs). Consume bells without waking a
  halted guest or charging IRQ counters. Deliver a held real interrupt exactly once.
- [ ] Filter `block_at(pc)` before `id_of`. Skip private `STEP` and `TAIL_FLAG` records, probes,
  guards, prologues and unknown PCs. Count detached execution separately. Nominate only a ready,
  live, eligible, unsplit `SLOTTED | TIER0` body with an unpatched slot. Capture the public ID,
  full `store_epoch()`, context and executing RIP at the sample. For PIC use `running_rip` only
  once `pc >= block_entry(b)` in that body. Aggregate aliases by owner.
- [ ] Use one fixed threshold and budget for the first comparison. In `interrupted` end the
  bell once. Ordinary samples resume the frame with pending stops intact. On threshold crossing
  coalesce with a pending stop or enter `doorbell` directly with `Ring::Promote` to stop linked
  loops precisely. Avoid self-kicks, `Ring::Irq` accounting and `guard_stop::interrupt`. Never
  compile in the interrupt handler.

### Optional compilation

- [ ] Consume at most one nomination at a slow resident boundary after invalidations and
  guest-event checks. Keep the real
  continuation RIP intact. Refuse stale context, an unknown current mapping, missing marks, odd or
  changed split generations, unsupported entry state or exhausted budget. Do not walk a speculative
  guest address. Use [answer_peek](../../../crates/runtime/src/execution/page_record.rs) to
  check a cached mapping and separately verify the code mark. A forced nomination joins the same
  path here, including in directed program runs without the Linux sampler.
- [ ] Add `REQUEST_PROMOTE` with `REPLY_PROMOTE_READY` and `REPLY_PROMOTE_DECLINED` to the ABI
  and host `serve`. Require `owner.context == state.cpu.code_context()` in EL1 and on the host
  before deriving CPL, bulk, TSC and feature flags. Share fexc compilation and admission with
  `translation`. Compile the nominated RIP and bounded page suffix from the snapshot. Leave
  `state.cpu`, the continuation and other requests' staging alone. Bypass ordinary fetch,
  `hook.at` and `stop_at` actions. Decline unsupported, system or next-page requests without
  parking or halting the guest. Preserve debug limits, host cancellation and fatal protocol checks.
  When capturing objects call `objects.served` for admitted code with the snapshot RIP, frames,
  context and bytes. This records compilation only.
- [ ] Use the existing host departure and return barrier protocol. After return, drain, check the
  full epoch before touching an ID, reacquire the owner and recheck live context, claim, mapping,
  marks, generations and bytes. Restart normal dispatch at the saved continuation with fresh lookup state.
  Never resume a cached pre-request pointer. Feed both producers into the same detached installer.
- [ ] For PIC require a reusable object. Apply `placed_size` and `pack_placed` to staged fexc
  output before [`pic::eligible` and `rewrite`](../../../crates/abi/src/pic.rs). Relocate the
  dispatcher and finish the PIC lead and header. Run `pic::proved` against that object's original
  words before `point_probes`. Preserve alias-relative exits, fault RIPs and page-base state.
  Give the shared record its own slot. Prove validity for every alias or leave the slot untouched.

### Measurement

- [ ] Report nominations, distinct owners, attempts, refusals by reason, installations, detached execution
  samples, compilation time, bytes and flushes in diagnostic `k1` and a per-vCPU stderr summary
  under `debug.run.counters` in `linux.rs`. The [runner](../../../tools/bench/run.py) already
  enables this switch. Keep counters off the normal entry path.
- [ ] For profiles use [sample format](../../../crates/abi/src/sample.rs) version 3 with explicit
  record identity, full epoch, code class and detached status. Preserve the existing flags and
  context. The 12-bit flush count cannot identify a lifetime. Update ring sizing and bounds,
  host sample and object headers and [sample_report.py](../../../tests/bench/sample_report.py)
  together. Retain v1/v2 readers and mark missing fields unknown.

## 4. Take the first reading, then exercise concurrency

- [ ] Run the unchanged benchmark case with the experimental launch below. Repeat with just
  `promotion` changed to `slot` and `identical` when attribution is needed. Omit the new key on
  the baseline revision. Check the banner and launch file. Confirm detached execution in a matched
  diagnostic run using samples within each benchmark pass. An installation count or a boot-time hit alone
  cannot establish that the benchmark reached the replacement.

  ```toml
  debug.translation.tier0 = true
  debug.translation.promotion = "fexc"
  ```

  ```sh
  TESTKIT_BENCH_VCPUS=1 tools/natemu-test run tests/bench/family.toml::bench/guest-zstd
  ```

  Follow the [first decision](../specs/2026-12-13-promotion-foundation.md#first-decision).
  If timing is inconclusive, separate selection, reach, actual redirected work and compiler cost
  before changing any policy. Time the ordinary build. Use `guest-zstd-sample` only for attribution.
- [ ] Before allowing multiple requesters, combine samples across vCPUs by owner and serialize
  claims with unique tokens. Keep at most one deferred install per vCPU with owner and target IDs,
  store epoch and claim token. Use the linker's peer kick, expiry and retry limits. On cancellation,
  failure or expiry release by CAS only for a matching token in the same epoch. After a flush
  discard stale work without reading the IDs or clearing a new claim. Until these checks work
  refuse promotion on multi-vCPU launches. Use the same installer for one and many vCPUs.
- [ ] Drive two aliases on different vCPUs, promote one shared record and add a third alias.
  Require correct RIP-relative effects, resident entry with unrelated x0, local and guarded arrivals,
  one winning redirect and no lookup of its detached destination. Race a write, private remap,
  lagging peer and flush against installation. Reject the stale reply even when the ID is reused.
  Check that an independent alias survives a private remap and all dependent entries die on a write.

## 5. Harden once

- [ ] Extend [the Tier-0 driver](../../../tests/system/run_tier0.py) and
  [system cases](../../../tests/system/family.toml) with promotion-enabled variants. Require explicit
  proof the replacement executed, exact guest state and correct PC ownership. Exercise the existing
  stop, fault and boot cases with promotion enabled as well as their original launches.

  ```sh
  tools/natemu-test run tests/system -k 'tier0 or promotion or shared-stop'
  tools/natemu-test run tests/faults -k tier0-rmw-split-flags
  tools/natemu-test run tests/boot -k boot-tier0
  ```

- [ ] Stop on two non-reference PIC aliases at the slot, after the NOP and at detached entry.
  Race the post-NOP stop with patching. Check RIP, flags, shadow and unchanged `SVC_STOPS`.
  Sample private steps, tails and PIC prologues with a stale page base. Require no nomination.
- [ ] Check ordinary, `profile` and `pcid-study` builds separately with selection on and off.
  Exercise bell-only waits, mixed real IRQs and bells, and a threshold crossing with a pending
  stop. Check wakeups, delivery and IRQ accounting. Round-trip the new diagnostic records.
- [ ] Sample CPL3 then enter CPL0 before service. Require a decline with the continuation intact.
  Force stale epochs, claim reuse, oracle exhaustion and a debug limit inside a wider replacement.
  Check that failed preflight leaves allocation and store-full state untouched and that a refusal
  after commit retains the byte charge until reclamation. In host tests reject a
  forged slot target, ordinary links or forwards to detached code and a slotted `entry + 8` bypass.
- [ ] Pool the [full prototype comparisons](../specs/2026-12-13-promotion-foundation.md#full-prototype-checks)
  on the M4. Replicate decision-changing results independently. Record compiler, selection and
  layout costs separately, including disabled overhead. Keep a negative result if fexc cannot pay
  for itself. Do not enable promotion by default.
- [ ] Independently review the combined implementation. Update [translation](../../design/translation.md)
  and affected guide pages with what runs, and [benchmarks](../../dev/benchmarks.md) for changes
  beyond noise. Run `tools/natemu-test run --gate` at the exact candidate before integration.
  Retire this plan and the proposal when the work lands.
