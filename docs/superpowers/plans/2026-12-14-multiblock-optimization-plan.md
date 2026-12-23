# Multiblock optimization implementation plan

> **For agentic workers** — Use `superpowers:subagent-driven-development` or
> `superpowers:executing-plans` to implement this plan. Track progress with
> the checkboxes. Follow the repository's [build-first workflow](../../dev/workflow.md).

**Goal** — Decide which compiler changes can improve warm desktop or web
performance while keeping Tier-0 startup, then integrate the smallest
precise implementation justified by the measurements.

**Architecture** — Improve ordinary promotion first. Use real nominations to
select loops for five controlled replays. Choose the graph, recovery and page
lifetime rules before paying for a general verifier, resident stops or new
profiling transport.

**Tech stack** — Rust host, ABI and EL1 resident, natemu's C++ FEX fork,
AArch64, Python testkit and TOML launch cases.

---

Draft against `94b87e52`. The [design](../specs/2026-12-14-multiblock-optimization-design.md)
defines the experiments and correctness contracts. Its detailed single-page
implementation is one possible outcome. No change to defaults is planned.

## Scope and evidence

- The first checkpoint ends with a measured baseline, discovery results,
  two or three representative loops and an architecture decision. Keep
  experimental changes on a work branch. Do not land D or turn replay
  shortcuts into ordinary compiler options.
- Use [testing](../../dev/testing.md) and `tools/natemu-test` exclusively.
  Use the local Mac for development and the quiet Mac mini M4 for decisive
  measurements. Build first, run a short case, then alternate controls.
  Reuse comparable runs and known noise. Pool hardening at checkpoints.
- Keep a compact results table with the work. For each measurement record
  revision including FEX, case, machine, date, launch settings, phase,
  repetitions, noise, result and exclusions. Separate observations from
  projections. Keep raw results in framework output and record how to
  regenerate them. A fresh checkout must need no private replay files.
- Commands naming new cases below apply once their declarations land.
  Each checkpoint should be independently reviewable. Commit a coherent
  change with its result, including negative findings.

## 1. Establish ordinary promotion cost

### 1.1 Reproduce the controls

- [ ] In `tests/bench/family.toml` derive cases from the original runners,
  inputs, launches and tiers. Use names `mb-<workload>-<control>` with
  workload names below and control names from the table. Preserve
  `{launch}`, use `{runtime}` for timings and keep compile cache off.
  Set `debug.translation.tier0 = true` in all four. Preserve the counters
  that `tools/bench/run.py` enables for zstd and sqlite across controls.
  Keep extra instrumentation, profiling and forced roots out of timings.

  | Control | `debug.translation.promotion` | Purpose |
  | --- | --- | --- |
  | `tier0` | `"off"` | Tier-0 with ordinary fallback |
  | `stock` | `"fexc"` | Current sampled promotion |
  | `pad` | proposed `"fexc-pad"` | Extra NOP, ordinary SVC link |
  | `local` | proposed `"fexc-local"` | Same bytes before linking, NOP can branch |

  | Workload | Existing case | Tier | vCPUs |
  | --- | --- | --- | --- |
  | `zstd` | `guest-zstd` | bench | 1 |
  | `sqlite` | `guest-sqlite` | bench | 1 |
  | `firefox` | `speedometer-natemu` | bench | 4 |
  | `desktop` | `desktop-kde-browser` | debug | 4 |

- [ ] Start with `tier0` and `stock` on zstd. Check rendered TOML and guest
  results. For active promotion keep 500 Hz, threshold 8, budget 4194304
  bytes and ordinary `--ext-conds 4`. Verify installs from counters. Where
  absent, use a separate run with `debug.run.counters = true`. No installs means the
  experiment has not exercised replacement. Retain cold and warm results.

```sh
tools/natemu-test run --tier bench -k 'mb-zstd-tier0 or mb-zstd-stock'
```

### 1.2 Isolate the source exit

The destination-side [local bypass](../../design/translation.md#tier-0-promotion-foundation-opt-in)
already exists. Test skipping the source's redundant RIP move on proven
local links. Leave nonlocal transfers and ordinary objects alone.

- [ ] Add the two experimental values to `crates/host/src/debug.rs`,
  `crates/launch/src/debug.rs` and `crates/abi/src/execution.rs`. Use the
  existing mode word and `needs_bells`. Check every mode comparison,
  including `nomination_gate_in`, `service_promotion`, profile and PCID
  builds. Check parsing in `crates/launch/src/config/tests.rs` and
  propagation through `ControlWords` and `Control`. Keep selection and
  placement policy identical to stock. Version any changed ABI.
- [ ] In `crates/host/src/execution.rs` request the padded layout only
  for those promotion compiles. In `tools/fexc/fexc.cpp` and
  `third_party/FEX/FEXCore/Source/Interface/Core/JIT/BranchOps.cpp`
  emit the slot before the literal x0 move. Identify padded exits in
  admitted metadata. Isolate the layout from ordinary caches, templates
  and compiler state on reuse. Keep the move relocation and link offset
  unchanged in meaning. Follow [the fork rule](../../../AGENTS.md#the-fex-fork)
  on the first real fork change.

```text
                           pad                       local after linking
move_offset - 4            nop                       b validated_destination
move_offset                construct RIP in x0       same admitted move
svc_offset                 svc LINK or linked b      same fallback sequence
```

- [ ] In `crates/host/src/admission.rs`, `admission/structure.rs` and
  `crates/abi/src/pic.rs` verify the marked NOP, local transfer shape and
  every incoming path. Refuse overlap, entry after the slot, mid-move
  targets or incorrect PIC relocation. Never infer a slot from a nearby NOP.
- [ ] In `crates/runtime/src/cache.rs` extend `patch_matching_exits` only
  for validated unsplit detached sources in local mode. Use the existing
  link plan, synchronization, generation, limit and branch-reach checks
  and aligned NOP-to-B patch. Preserve the current SVC path on refusal.
  Keep x0 for checked and guarded PIC transfers. Update
  `relink_promo_chunk_local` to recognize both branch locations, and
  normalize the extra word for copies, `check_links` and `region_evidence`.
- [ ] Extend `cache::tail`, `exit_boundary`, `stopped` and the stepping
  fallback in `crates/runtime/src/{cache,execution}.rs`. The slot and move start
  recover the alias-adjusted literal target. At the SVC use x0. An
  interrupt partway through a move must reach the SVC trap. Check the
  current PC before stepping so a patched self-edge cannot escape.
- [ ] Extend `tests/system/run_promotion.py` and its `family.toml` with
  `promotion-local-exit`. Start with the forced loop, then cover a
  two-block link, PIC aliases, an already linked self-loop under tail and
  step stops and an unreachable patch. Require matching guest state,
  positive local patches in local mode, zero in pad, and successful audit.
  Count the new patches separately from SVC links in diagnostic runs.
  In host unit tests corrupt a slot target and require audit rejection.

```sh
tools/natemu-test run tests/unit -k rust
tools/natemu-test run tests/system -k 'promotion or tier0'
tools/natemu-test run tests/static -k 'fexc-slice1-exits or sample-roles or stack'
tools/natemu-test run tests/boot -k boot-tier0
```

### 1.3 Measure and freeze the baseline

- [ ] Run the controls separately on the M4. Start with zstd, then sqlite,
  Firefox and desktop. Alternate order across repeated runs. Keep phase
  results and check installs as in section 1.1. Record
  eligible link forms, slot patches, residual owner redirects, bytes and
  store flushes. Compare pad against stock for layout, local against pad
  for the skipped move, and local against stock for the net effect.

```sh
tools/natemu-test run --tier bench -k mb-zstd
tools/natemu-test run --tier bench -k mb-sqlite
tools/natemu-test run --tier bench -k mb-firefox
tools/natemu-test run --tier debug -k mb-desktop
```

- [ ] If the gap warrants attribution, compare off, slot, active sampling
  with zero nominations, then identical promotion. Time synchronous host
  service separately. Keep selection, compilation scheduling and chunk
  allocation unchanged. A is local for the replays. Retain stock as the
  deployment control if local loses. Record the remaining Tier-0 gap.

## 2. Build discovery on real nominations

- [ ] Add a diagnostic-only `"fexc-discover"` mode alongside the controls.
  In `crates/abi/src/execution.rs` version the request to carry the page
  base, entry offset, context, frame, generation and owner identity
  (store epoch and ID). In `crates/runtime/src/execution.rs::promote_fexc`
  copy and hash the full validated RAM page and revalidate after the host
  trip. In `crates/host/src/execution.rs::promote_translation` keep serving
  ordinary A from the entry suffix. Check the [snapshot and fallback
  rules](../specs/2026-12-14-multiblock-optimization-design.md#which-graph-to-compile).
  Keep discovery out of the timed control.
- [ ] Implement the production worklist in `tools/fexc/fexc.cpp` using
  `DecodeInstruction` in FEX's `FEXCore/Source/Interface/Core/Frontend.cpp`
  and the form policy in `tools/fexc/shim/fexc_slice1.inc`. Start at the
  entry, follow both arms and direct jumps, split exact starts, reject
  overlapping decodes, retain cut reasons and prune unreachable blocks.
  Use page offsets throughout, including at the top canonical page.
  Bound each trial to 8 blocks, 64 instructions, four distinct literal
  sites and one computed site. Keep calls terminal. Predict site merges
  after edge effects. Keep the graph separate from ordinary compiler
  state and cache keys.
- [ ] In `crates/host/src/admission.rs` decode selected guest intervals with
  iced-x86. Compare boundaries, forms, successors and terminal effects.
  For the restricted trial use `crates/abi/src/tier0/decode.rs` as an
  additional filter. Rerun selection for each combination below rather
  than dropping offending nodes from a finished graph.

```text
window                     independent decode
[entry, 4096)              iced-x86 alone / also require Tier-0
[0, 4096)                  iced-x86 alone / also require Tier-0

fixture                    expected result
0x140 → 0x180 → 0x100 → 0x140   only full page closes the loop
0x100 contains supported POPCNT  Tier-0 filter cuts before the header
0xfff contains a one-byte NOP    ends at 4096, never reads the next page
0xfff begins a near jump         cut before it, decline if it is the root
```

- [ ] Write a bounded host-side nomination summary in the diagnostic
  case output. Key by epoch, owner ID, context, source digest and trial.
  Record entry, exact spans, closed cycles, joins, internal edges, cut
  reasons, calls, page exits and ordinary result. Use existing v3 samples
  in `tests/bench/sample_report.py` for attribution. Join only proven
  identities. If needed record owner-to-replacement IDs in diagnostic
  counters at handover. Leave ambiguous aliases, lost records, private
  tails without a valid origin and unjoined execution unknown. Never
  credit the same sample to two loops. Cap representative instruction
  slices and report totals and drops. Do not dump pages or add v4 events.
- [ ] Add `mb-discover-{zstd,sqlite,firefox,desktop}` in a new
  `mb-discovery` suite (bench harness, debug tier) in
  `tests/bench/family.toml` using the existing sample runners with
  `{runtime_profile}` and `{sample_us}`. Use one boot per browser run.
  Match the timing phases including Chromium Speedometer on desktop.
  Verify a 2000 µs interval and active nominations. Keep a control at the
  same cadence without discovery.
  If a measured phase has no corresponding profile, leave its weight unknown.
- [ ] Set `debug.profile.objects = false` for desktop discovery and its
  control. V8 object dumps previously exhausted disk space. Use the
  header-only `.objects` file and nomination summary. Check this mode in
  `tests/bench/test_sample_report.py` without depending on object symbols
  or roles. Continue to reject missing files and invalid headers.

```sh
TESTKIT_SAMPLE_US=2000 tools/natemu-test run --tier debug -k mb-discover
```

- [ ] Rank disjoint groups by warm execution exposure. Explain differences
  between the four trials and identify the leading exclusions. Select
  two or three loops including a web or desktop loop. Seek a branchy loop,
  one with live state across faultable accesses and a call-heavy loop if
  calls matter. Record the selection before timing. If coverage is thin,
  examine missed loops and try the dominant feasible change first.
  No fixed coverage threshold and no inference from a backward edge alone.

## 3. Replay the five variants

### 3.1 Prepare a bounded, isolated fixture

- [ ] Add the proposed `mb-loop-replay` bench case in
  `tests/bench/family.toml`, driven by `tests/bench/run_multiblock.py`.
  Use declared framework inputs to regenerate each selected loop or a
  checked-in minimal equivalent with deterministic inputs. Record source,
  entry, bytes, initial flags and registers, private memory, trip count,
  branch outcomes, call targets and expected output. Include the callee
  and return path for call experiments. If a JIT loop cannot be reproduced,
  label any substitute synthetic and exclude it from measured coverage.
- [ ] Time A through E at EL0 in a test-only Hypervisor.framework VM.
  Follow `tools/fp_trap_probe/hvf_trap.c` for the EL0 transition and
  timer. Use private mapped pages and match TSO (`ACTLR_EL1 = 2`) in
  `crates/host/src/vm.rs`. A macOS process running `exec_words.c` cannot
  establish the VM's load and store costs. Declare build and signing
  prerequisites in testkit. Run each fixture in a queued, isolated child
  with a timeout. Seed and capture registers including NZCV. Use the same
  batch timer and fixed exit, and measure empty harness overhead.
- [ ] Allow only reviewed fixture code and validated local branches.
  Exclude live guest mappings, guest interrupts, dispatch, in-loop SVCs,
  external services and the product cache. Reproduce the work of an
  out-of-line transfer locally or mark that comparison unavailable.
- [ ] Validate a short untimed replay against ordinary execution. Compare
  architectural output, defined flags, memory, exits and path counts.
  Deliberately perturb a flag and an output byte and require rejection.
  For precise variants check state at selected stops and before faulting
  operations with an untimed reference trace. Time only correct batches,
  with setup, copying and output comparison outside the timed interval.

### 3.2 Run matched comparisons

- [ ] Use the [five variants](../specs/2026-12-14-multiblock-optimization-design.md#3-compare-five-variants-on-the-selected-loops)
  on the same useful work. Prefer actual compiler output. For missing
  lowering, use matched hand-written AArch64 fixtures in the replay
  harness, clearly labelled. Do not build a production register allocator
  or general deoptimizer for these measurements.

  | Run | Preserve | Question |
  | --- | --- | --- |
  | A | Ordinary linked exits with the local fix, plus stock and pad controls | What cost remains after the fix? |
  | B | One closed graph, canonical state at all guest blocks, precise sites | What does closure buy against A? Repeat A with B's flag, alignment, cut and padding restrictions for attribution. |
  | C | B's graph with canonical loop headers, required bounded stops, precise faults and external ABI | What does relaxing other boundaries buy over B? |
  | D | C's graph, stops, checks, effects and output with internal fault recovery relaxed | How much more might richer recovery buy over C? Match optimization effort on both sides. |
  | E | Caller and cross-page callee, real stack effects, page guards and guarded returns | What is the combined gain over A? Isolate inlining only with a matched cross-page caller retaining out-of-line calls. |

- [ ] Keep D entirely inside the isolated child. Never expose it as a
  launch setting, compiler service reply or guest-executable object. Use
  prevalidated nonfaulting inputs. Abort on any unexpected fault, timeout
  or mismatch and invalidate that comparison. Never skip an access or
  guard to make D faster. Verify C and D differ in emitted work before
  interpreting a tie.
- [ ] Alternate order and vary placement at matched alignment. Record
  time per useful iteration, spread, code bytes, dynamic branches, checks,
  flag work and moves. Collect counts separately from timings. For E
  include observed guard misses and charge the entire call and return.
  B and C terminate at calls. Record unavailable variants explicitly.

```sh
tools/natemu-test run --tier bench -k mb-loop-replay
```

## 4. Decide what to build

- [ ] For each target phase report measured Tier-0, stock and A separately
  from projections. For disjoint groups use the following calculation,
  with all costs relative to A and in elapsed-time units. Report CPU-only
  evidence separately when the effect on a parallel critical path is unknown.

```python
def projected_time(a_seconds, groups, extra_seconds):
    # Each group contains its fraction of A's wall time and two iteration times.
    assert a_seconds > 0 and 0 <= sum(w for w, _, _ in groups) <= 1
    assert all(w >= 0 and a > 0 and candidate > 0 for w, a, candidate in groups)
    saved = sum(w * (1 - candidate / a) for w, a, candidate in groups)
    return a_seconds * (1 - saved) + extra_seconds

assert abs(projected_time(10, [(0.2, 10, 8)], 0.1) - 9.7) < 1e-9
```

- [ ] Bracket coverage and unbuilt compilation, stop, placement and
  recovery costs. Include only incremental costs once. Use elapsed work
  times for score-based suites. Leave unknown groups uncredited. If one
  loop determines the conclusion, test another representative before
  committing. Replicate decisive measurements independently on the M4.
- [ ] Seek a credible path to about 2% net warm improvement on a web or
  desktop workload across the direction, while closing the gap to Tier-0.
  Report gains against A, stock and Tier-0 separately. This guides
  investment. It does not require B alone to clear 2% or establish
  significance. Record the choice and rejected alternatives.

  | Evidence | Next action |
  | --- | --- |
  | B gets most of the gain | Implement the canonical graph. |
  | C adds useful savings | Select observable boundaries before optimization and prove bounded stops again. |
  | Only D shows enough opportunity | Recover one winning transformation precisely and remeasure its cost before funding richer maps. |
  | E dominates | Design page dependencies, self-writes, alias validation and call recovery first. Skip a single-page rollout. |
  | Several effects matter | Replay the combination. Do not sum overlapping gains. |
  | No credible path | Park multiblock. Retain only independently verified baseline wins. |

## 5. Integrate the chosen path and harden once

These steps apply only to a selected precise architecture. Revise the
[design](../specs/2026-12-14-multiblock-optimization-design.md) for the
decision before implementing any departures from the reference contract.

- [ ] Lower one forced graph end to end through `tools/fexc/fexc.cpp`,
  the fork's `Core.cpp`, `OpcodeDispatcher.cpp`, `JIT/JIT.cpp` and flag
  passes. Freeze selected edges, emit the entry first, preserve fault
  uses, and budget actual exits. Start with a diamond, loop, load and
  shared join. Demonstrate a header below the entry and more than four
  internal conditions.
- [ ] Version the object and handover in `crates/abi/src/code_object.rs`
  and `execution.rs`. Add mandatory graph admission in
  `crates/host/src/admission.rs` and `admission/structure.rs`. Validate
  both edge directions, fallthrough at shared exits, exact instruction
  lengths, flag provenance, PIC relocations and stop reachability. Reject
  missing observations and any cycle avoiding all stops before publication.
- [ ] In `crates/runtime/src/cache.rs` and `execution.rs` connect the
  [placement](../specs/2026-12-14-multiblock-optimization-design.md#placement-and-lifetime)
  and [recovery](../specs/2026-12-14-multiblock-optimization-design.md#recovery-contract)
  contracts. Prove the forced loop, both arms, precise fault, tail and
  stepping fallback first. Then allow normal nominations. Preserve the
  ordinary fallback, single public entry and quiescent reclamation.
- [ ] Add the selected path's [attribution](../specs/2026-12-14-multiblock-optimization-design.md#attribute-execution-and-cost)
  in `crates/abi/src/sample.rs`, `crates/runtime/src/bell.rs`,
  `crates/host/src/sampler.rs` and `tests/bench/sample_{report,roles}.py`.
  Verify dropped events, deferred installs and alias and tail attribution.
- [ ] Add the selected precise mode to the matched workload cases. Repeat
  section 1.3 with the same timing settings, then check `boot-natemu`,
  `guest-build` and `guest-hackbench`. Use [both Speedometer intervals](../../dev/testing.md#comparing-speedometer-runs)
  and separate iteration one. Require a reproducible improvement over the
  best validated ordinary control while keeping Tier-0 launch and warm
  performance within noise or better. A narrow loop win stays experimental.
- [ ] Run the [directed hardening cases](../specs/2026-12-14-multiblock-optimization-design.md#harden-once-the-performance-direction-is-clear)
  through `tests/system`, `tests/static` and host unit tests. Check disabled
  cost. Remove disposable modes and replay-only shortcuts from shipping
  code. Update [translation](../../design/translation.md), affected guides
  and [benchmarks](../../dev/benchmarks.md) with any qualifying changes.
  Get independent code review and run the full gate at the exact candidate
  commit before integrating any runtime changes. Retire this plan when done.

```sh
tools/natemu-test run
tools/natemu-test run --gate
```
