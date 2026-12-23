# Multiblock optimization for promoted code

Draft for review, December 14, 2026. Based on `94b87e52`. Only the
[promotion foundation](../../design/translation.md#tier-0-promotion-foundation-opt-in)
exists today. This proposes the compiler experiment in [Step 3](../../roadmap.md).

## Decision to test

Which change can pay for promotion on desktop and web workloads? Compare
better single-block exits, closed loops, fewer recovery constraints and
cross-page call inlining on the same hot code. Choose the compiler and
runtime work from those results. The detailed single-page design below
is the canonical reference for this comparison.

The goal is faster warm desktop and web execution **while keeping Tier-0
startup**. Today's [extended blocks](../../design/translation.md#generated-code)
already follow conditional fallthroughs. The [64-bit ABI](../../../crates/abi/src/execution.rs)
keeps all 16 guest GPRs plus PF and AF in fixed registers across ordinary
links. Look first for redundant RIP construction, branches, checks, flag
work and poor layout. Larger bodies and synchronous compilation may cost
more than they save.

The [parked experiment](../../work/perf-findings-2026-12.md) is recorded
in `git show exp-tier2-stage0:docs/restructure/tier2-stage0.md` under
“Stage 0b: results” and “Coverage census” (rented M4, December 1, 2026).
It measured 5–21% guest-instruction
coverage for ascending one-page paths (12% mean across five
`guest-*-trunks` cases). One forced path in `guest-scimark` saved
0–0.23 ns per crossing depending on placement. The census **projected**
about −0.5% net including an assumed 1% counting cost, or about +2.5%
for the broader cross-page and inlining design. A forced Monte Carlo
loop gained 41–56% in throughput with two calls inlined, while its
backedge still exited. The census did not measure Speedometer or close
loops internally. Neither projection predicts sampled promotion.

## Execution order

### 1. Establish the ordinary promotion baseline

Use the Mac mini M4. Add reproducible [bench launch variants](../../../tests/bench/family.toml)
with `debug.translation.tier0 = true` and `debug.translation.promotion`
set to `"off"` or `"fexc"`. Compare Tier-0 alone, stock promotion and
the exit change below at the same revision. Reuse matching controls.
Pin the default 500 Hz bell for active promotion, threshold 8, 4 MiB
budget, ordinary `--ext-conds 4`, vCPU count, cache state and workload
inputs. Separate cold, first-iteration and warm results. Earlier M4 runs
favored promotion on warm `guest-zstd` but suggested a deficit on desktop
and web. Those runs used different revisions. Remeasure the gap before
using it in a projection.

**First change only the outgoing literal exit.** The [existing local
bypass](../../design/translation.md#tier-0-promotion-foundation-opt-in)
can already skip the destination owner's slot. On an unsplit detached
source, [`patch_matching_exits`](../../../crates/runtime/src/cache.rs)
can patch the SVC after the RIP move. The [live patch rules](../../../crates/abi/src/shared.rs)
leave the move intact. On a direct local link its result can be dead.

- For a promotion-only control, emit a patchable NOP immediately before
  eligible literal moves. Keep the admitted move and SVC intact. Keep
  `LinkPoint.offset` at the move for PIC and identify the preceding slot
  explicitly. Every path to the exit must cross it. On a proven
  `Form::Local` link, including a self-edge, patch the NOP to branch to
  the same validated destination. On refusal, fall through as usual.
  Leave checked, guarded and computed transfers unchanged. Checked and
  guarded PIC transfers need x0. Count eligible local exits in diagnostics.
  Include a layout-matched control with the NOP left unpatched so the
  cost of adding the slot is visible separately from skipping the move.
- Preserve reach, synchronization, limit and invalidation checks. Cover
  the extra word in admission, PIC proof, relinking, canonical copies,
  audits, stop tails and software stepping. A pending stop must catch a
  linked self-loop at the new slot and still catch an exit already past
  it. Never overwrite a live move. Isolate this layout from ordinary
  cached objects. Measure added bytes, unlinked NOPs and layout sensitivity
  alongside the time saved. Use matched alignment when attributing gains.
- If the exit change leaves a gap, use the existing [promotion modes](../../../crates/host/src/debug.rs)
  as diagnostics. Compare `"off"` with `"slot"` for slot layout. Compare
  `"slot"` with active promotion at an unreachable threshold (verify zero
  nominations) for sampling cost. Use `"identical"` at the normal threshold
  to expose relocation and redirection costs without changing the compiler.
  This also pays for placement. Time synchronous `fexc` service separately.
  Check residual redirects and locality before changing relink policy.
  Tune selection only in a separate
  comparison if short-lived installs dominate. Keep workers, allocator
  changes and broader codegen tuning outside the exit experiment.

Carry the exit change into matched external exits throughout the comparison.
Keep stock results visible and retain stock as the product baseline if the
change loses. An improvement here belongs to ordinary promotion.

### 2. Discover opportunities on real requests

Run reusable [graph discovery](#which-graph-to-compile) on snapshots from
actual nominations before implementing region execution. Continue serving
ordinary code. Use `speedometer-natemu`, `desktop-kde-browser`, `guest-zstd`
and `guest-sqlite` with matching diagnostic runs. Keep nomination cadence
fixed. Existing [samples](../../../tests/bench/sample_report.py) lack the
page snapshots and changing bell frequency changes selection. The
`desktop-kde-browser-sample` case omits the timed run's Speedometer phase.
Add matching phase coverage or report only the measured phases and leave
the rest unknown. Do not substitute Firefox samples for Chromium.

On the same inputs vary full page versus suffix and independent
`iced-x86` versus the Tier-0 restriction. Apply actual opcode, exit and
size limits. Count closed loops, joins, internal taken edges and cuts,
including unsupported forms, page boundaries, calls and returns. A backward
target alone does not establish closure. Record missed call opportunities
even when the single-page graph fails. Rank by warm execution time and
report ambiguous attribution and overlapping roots separately.

Select two or three representative hot loops, including a branchy loop,
one with live values across faultable operations and, where material,
a call-heavy loop. Include target web or desktop code. Record the workload,
phase, selection rule and inputs so the framework can reproduce them.
If selection misses most of the hot code, examine the leading cuts before
investing in a general verifier, stop machinery or new profiling format.

### 3. Compare five variants on the selected loops

Use an isolated, bounded loop replay under [`tools/natemu-test`](../../dev/testing.md).
Use identical initial state, input data, branch outcomes, useful iterations
and externally visible results. Check the final registers, flags, memory
and exit against ordinary execution. Capture actual linked code for A or
reproduce its linked paths faithfully. Keep layout and alignment comparable,
repeat across placements and record native words and time per useful iteration.
Measure compilation separately. These experiments estimate loop costs.

For attribution, replay A again with B's cuts, flag liveness, alignment
resets and stop padding on matched paths. Compare B with this restricted
control for closure and layout, and with regular A for the total change.
Keep the same lowering quality across B, C and D. Inspect the emitted
code for changes in moves, checks, branches and flag work.

| Variant | What changes | Comparison |
| --- | --- | --- |
| **A · Ordinary promotion** | Ordinary promoted `fexc` with the local exit fix. Retain the unmodified control. | Establish the cost left after ordinary linking. |
| **B · Canonical closed loop** | Compile the same work into one graph with canonical registers and all arithmetic flags at every guest block start. Preserve precise faults. | Compare with both forms of A to separate closure from changes in code quality. |
| **C · Relaxed internal boundaries** | Keep B's graph. Materialize canonical state at selected loop headers, additional bounded stops and external exits. Preserve exact fault state using existing site conventions. Optimize across other edges. | C against B measures the benefit available before general recovery maps. |
| **D · Unrestricted internal optimization** | Keep C's graph, stop locations and external results. Free register and flag choices from exact fault recovery inside the replay. | D against C estimates the extra opportunity from relaxing fault liveness. |
| **E · Cross-page call inlining** | Close a call-heavy loop with an inlined callee across pages. Preserve precise state, stack effects, page checks and guarded returns. | Compare the entire iteration with A, including the callee and return. This measures the combined gain of closure and inlining. |

The single-page B and C policies end a path at a call. Mark unavailable
comparisons explicitly. To claim an inlining-only gain, also replay the
same cross-page caller graph with the callee out of line and matched
recovery rules. Include guard misses at observed frequencies.

**D is a disposable comparison only.** Run on controlled, prevalidated
inputs and private memory in an isolated harness. No guest dispatch,
publication, caching or guest-visible interrupts. Abort and discard any
faulting run. Keep the same accesses, checks and guest work so a gain
cannot come from skipping effects. Never enable D in the runtime. FEX's
[allocator](../../../third_party/FEX/FEXCore/Source/Interface/IR/Passes/RegisterAllocationPass.cpp)
works within blocks. If it cannot exploit the freedom, use equally
optimized, clearly labelled hand-written versions of both C and D. Hold
non-recovery optimizations constant. A hand-tuned D versus compiler C
cannot price recovery. The gap estimates potential. A precise compiler
may recover only part of it. Do not build a new allocator for this test.

### 4. Choose the architecture

Use **roughly 2% net warm improvement on a target web or desktop workload**
as an investment guideline for the direction as a whole. B need not earn
that alone. This is a projection. Only A, stock promotion and Tier-0 have
end-to-end timings at this point. For each disjoint group of similar loops,
multiply its share of A's elapsed time by `1 - candidate_time / A_time`
using per-iteration times. Sum once and subtract incremental compilation,
placement and runtime costs as a fraction of the same elapsed time.
Bracket unbuilt costs and show sensitivity to coverage and recovery overhead.
Project against stock promotion and Tier-0, including any existing deficit.

Report CPU-time savings separately if the workload is parallel and the
effect on elapsed time is unknown. Never add overlapping variant gains.
If the conclusion hinges on extrapolating one loop, sample another.
The 2% figure is no substitute for statistical evidence. Earlier
[Speedometer comparisons](../../work/perf-findings-2026-12.md) could
not resolve a 2.5% change even with nine boots per side.

- If B captures most of the worthwhile gain, build canonical and stop there.
- If C adds material savings, keep precise sites and select fewer canonical
  boundaries. Prove the stop bound again for the selected points.
- If only D opens enough headroom, demonstrate a precise reconstruction
  of the winning optimization and price its overhead before committing
  to richer maps. D itself cannot qualify for deployment.
- If E leads, design page dependencies and call recovery first. Skip a
  standalone single-page rollout. If multiple changes matter, test the
  combination before crediting it.
- If representative loops leave little opportunity, park multiblock.
  Retain only independently demonstrated baseline wins.

### 5. Build the selected path, iterate, then harden

Reuse single ownership, graph and edge verification, bounded stops and
versioned observations. The following sections specify **B** in detail.
For C or richer recovery replace the per-block canonical proof where
needed. For E extend the snapshot, lifetime and invalidation proof before
running guest code. Defer the general verifier, resident multi-stop tail
and new telemetry transport until this choice. Every integrated path must
meet the full recovery and placement contracts before guest execution.

## One owner, one implementation

In the diagram and the runtime contract, A is the entry block. B, C and
D are guest destinations. The variant letters above label experiments.

```text
public A → slot ──────→ detached entry (public ABI, PIC base ready)
            │              ↓
            │              A → B ─────→ C ──→ ordinary exit to D
            │                  ↑        │
            │                  └────────┘
            ↓
     original A if unpatched           public B and C stay independent
```

Only the entry for A selects this region. Existing validated L1 and local-link
bypasses may enter the corresponding detached prologue or body as today. B and C
are private labels even if there are ordinary translations for both. An outside
jump to B uses ordinary lookup. A stop at B can therefore leave the region and
redispatch at B without redoing A. No incoming-link repair, secondary entrances
or dependencies on the records for B and C. Overlap between independently
promoted roots costs space. Count it before adding coordination.

### Which graph to compile

Use the existing cross-vCPU nomination, claim and synchronous `REQUEST_PROMOTE`.
No new sampling interrupt or counters on normal edges. One versioned request
selects the region profile. Keep a distinct ordinary `fexc` control and allow a
bounded single-block fallback in the same request when the graph is unprofitable
or unsupported. Name the returned profile explicitly. A malformed object is a
producer error and never falls back as if the experiment had succeeded.

**A is the public entry.** Suppose H at page offset 0x100
branches to a body at 0x140 and its latch at 0x180 jumps to H. A nomination
for the owner at 0x140 can close this loop. Enter the body first. Execute H
only when a guest edge reaches it. A sample names the enclosing Tier-0 owner,
which may already span several fallthroughs. Other owners can qualify later.

**Snapshot one page.** In the region version of [`PromoteRequest`](../../../crates/abi/src/execution.rs)
keep `rip = A`, derive `base = A & ~4095` and `entry = A - base`, and copy
and hash all 4096 bytes of the validated RAM page from offset zero. Check
the profile, length, entry, context and aligned source frame on the host.
Today [`promote_fexc`](../../../crates/runtime/src/execution.rs) sends only
the suffix and [`promote_translation`](../../../crates/host/src/execution.rs)
enforces that layout. Keep that contract for ordinary requests. For an
ordinary fallback slice the snapshot at `entry`, apply the usual forward
limits and restore ordinary offset, length, PIC and reply semantics. Identify
the request snapshot separately from the returned object's source extent.

Use page offsets and remaining lengths for region bounds, including in the
driver and decoder cache. [`CheckWindow`](../../../tools/fexc/fexc.cpp)
rejects a full snapshot of the highest canonical page. If that guard alone
were removed, `CheckRangeExecutable` could repeatedly
query a range whose exclusive end wraps to zero. Bypass both absolute-end
calculations for regions. Validate a canonical page base and require
`offset < 4096` and `size ≤ 4096 - offset` for every read, including
instruction lookahead. A wrapped next RIP is external. Decline an ordinary
fallback if its suffix cannot pass the ordinary window check.

**Discover before generating IR.** Start at A and follow only reachable
successors in the snapshot, in either direction. Never linearly decode from
the page base to find A. Reuse [FEX's `DecodeInstruction`](../../../third_party/FEX/FEXCore/Source/Interface/Core/Frontend.cpp)
through a region wrapper that initializes the stream, output and mode for
each instruction and enforces the bounds above. Own interval tracking,
overlap checks and splitting in the region worklist. Use unsigned 32-bit
page offsets for starts, exclusive ends and `lo..hi`, with an explicit
absent successor. Offset 4095 is a real start and 4096 is a legal end.
Bypass `AddBranchTarget`, `InstCanContinue` and the ordinary loop's absolute
`OpEndAddress` and all-ones sentinel. Give `Core.cpp` the checked start and
length directly instead of deriving them from a wrapped `DecodedMaxAddress`.

Apply the slice allowlist, active context and region policy. Tier-0 eligibility
selects the owner only. A private block may begin with an instruction Tier-0
cannot translate. Cut unsupported forms during discovery. Disagreement
on an emitted instruction is an error.
The ordinary `DecodeLoop` can stop at two zero bytes or erase a non-entry block
after a decode failure. A late [IR cut](../../../third_party/FEX/FEXCore/Source/Interface/Core/Core.cpp)
can leave successors unreachable. Bypass those heuristics for regions. Freeze
the selected graph before lowering. If lowering disagrees, decline the attempt.

1. Follow direct jumps and both conditional arms. Split at exact instruction
   starts and merge identical successors. Keep an overlapping decode or a
   target outside this page external. Exit at a straddling
   instruction's start without fetching another page. Keep the [existing cut](../../../tools/fexc/shim/fexc_slice1.inc)
   before a branch with a noncanonical target. Its taken fault belongs to
   the branch itself. A cut at A falls back.
2. Prioritize closing reducible loops and joining selected paths, then
   fallthrough and nearby forward targets. This heuristic does not assume
   edge probabilities from block samples. Restore the external continuation
   for every cut, prune unreachable nodes and recompute the boundary. Reject
   any loss of an arm, irreducible cycle or zero-progress cut back to A.
   A real guest self-loop is legal even with no ordinary exit.
3. Start with at most **8 guest blocks and 64 guest instructions**. Apply
   the limits during discovery including splits. Bound work by visiting
   each candidate start once and considering at most two successors per
   decoded instruction. Enforce staging, code, record, relocation and stop
   budgets independently. Require a new internal taken edge or join beyond
   the fallthrough unit. Try one graph and at most one ordinary fallback.
4. Admit integer ALU, direct Jcc/JMP and supported scalar loads and stores
   in either 64-bit privilege context. Keep operand, address, split,
   ordering and exception checks. Cut before system or context changes,
   shadow setters, locked and unlocked memory read-modify-write operations,
   partial-progress or multi-access instructions, REP, gathers, FP/vector
   operations and resident helpers. This excludes helper-based 64-bit
   DIV/IDIV. Narrow inline forms require a proved #DE path. Keep the
   [slice's MMIO recording](../../../tools/fexc/shim/fexc_slice1.inc) for
   exactly the selected accesses, even when bypassing its ordinary cut logic.

**Preserve compatible terminal forms.** Allow a direct call to finish a path
through a literal exit, and a return, indirect jump or indirect call through
the existing computed exit. Never follow them into a callee or continuation.
Override the [`CALL +0` special case](../../../third_party/FEX/FEXCore/Source/Interface/Core/OpcodeDispatcher.cpp)
in discovery and lowering. Preserve the push and exit to the next RIP,
or cut before the call.
Admit only forms whose target validation, stack effects, fault and completion
paths and alias-relative return address pass the region verifier.
Exclude multi-access forms. Keep `--push-run` where enabled and proven
inside a single straight-line block. Disable the forward alignment carry
from [`FexcBeforeOp`](../../../tools/fexc/shim/fexc_sites.inc) across guest
blocks. Clear [`FexcAlignedMask`](../../../third_party/FEX/FEXCore/Source/Interface/Core/JIT/JIT.cpp)
and the verifier's corresponding facts at every guest block start, including
fallthroughs and backedges. No target may enter a checked run midway. Cut
before an unproved form and count the lost coverage. Preserve the ordinary
fallback's original settings.

### Budget exits, remove the conditional count

Separate `TRANSLATION_ARGS` from [`Compiler::feature_args`](../../../crates/host/src/execution.rs)
when constructing region requests. Omit `--ext-conds` for regions and retain
4 for ordinary requests and fallback. Today's [driver](../../../tools/fexc/fexc.cpp) accepts up to
8 and can retry a shorter unit if literal exits overflow. Regions use neither
the count nor that prefix retry. A conditional with both arms inside consumes
zero links. Six such decisions can fit with one external destination.

- Each external **edge** records its guest source, taken or fallthrough
  outcome, reason and continuation. Distinguish ordinary branch, instruction
  cut, page end, budget cut and terminal transfer. A cut points at the first
  unexecuted instruction. A terminal exit describes the completed transfer.
  Apply this per edge in `promote_translation` in place of the unit-wide
  `end_reason` filter for regions. An unsupported cold arm can thus leave a
  usable hot loop. Preserve ordinary reply checks for fallback.
- After all effects and ABI fixups, merge compatible literal transfers to one
  exit sequence when target expression, relocation, link and retirement
  semantics agree for every alias. Keep each predecessor's evidence. Three
  breaks to one epilogue can share one `LinkPoint`. Validate every path,
  including fallthrough, before merging. Never share a call's push or skip
  a path-specific check.
- Count emitted **sites** after merging. Enforce [`MAX_LINK_POINTS`](../../../crates/abi/src/execution.rs)
  (four) plus at most one computed site (`mov x0, xR` and `dispatch_exit`).
  Predict sites by target expression and transfer kind before freezing the
  graph. Trim only then, after pruning and accounting for predicted merges.
  A transient fifth edge may disappear. Cut before a second computed
  transfer and charge its literal continuation. If lowering needs more
  sites than predicted or exceeds capacity, decline without another graph.
  Match the backend's actual transfer forms. Do not rely on `LiteralExits`
  counting `OP_INLINECONSTANT` as literal when the backend emits a computed
  transfer. Measure pressure before widening the format.

### Representation and admission

Add a versioned promotion-only profile. The [driver](../../../tools/fexc/fexc.cpp)
rejects `slice1 --multiblock`. Keep ordinary objects and admission unchanged.
Keep the region worklist's address order for splitting only. After freezing
the graph, pass an **A-first** list to [`CreateJumpBlocks`](../../../third_party/FEX/FEXCore/Source/Interface/Core/OpcodeDispatcher.cpp)
and IR emission. `BeginFunction` starts traversal at A, so earlier addresses
must appear later in the list. Mark only A as an entry point. Verify every
selected node survives lowering exactly once.

Teach `OpcodeDispatcher` to consult the selected **edge** by source and
outcome in every branch handler and `FinishOp`. Give `JUMPOp` the same
rule without enabling generic `Config.Multiblock`. A target can be present
while one edge to it stays external. Abandon the attempt on any late
`HadDispatchError`, even after successful instructions. Distinguish guest
labels from internal IR blocks such as variable rotate paths. Never
register the latter as guest stops.

Reset the decoder's executable range cache on a window change. Start an
independent ordinary fallback with fresh `Extent`, gating reads, sites,
MMIO, cut state and settings. Keep accumulated dependencies across ordinary
prefix retries within that attempt. Bypass answer reuse, disk cache and the
template pool for region objects initially. Distinguish them in profiling.

| Producer output | Meaning |
| --- | --- |
| Root and source | Exact reachable instruction intervals in page offsets, entry offset, one context and physical generation. Record external targets separately as guest expressions. Track all bytes consulted during discovery. |
| Native layout | Block labels and ranges, per-edge continuations and reasons, shared exit sites, instruction lengths, PC entries, checks, sites and relocations. Logical order and native order can differ. |
| Observations | Key by implementation, original native offset and event kind. Record guest action, commit phase and recovery convention. A pre-word stop and fault at the same word are distinct. |
| Resident payload | Keep ordinary `Site` records for synchronous events. A region flag identifies a bounded, versioned extension after the sites with a sorted list of stop offsets and guest offsets. The first version implies canonical recovery everywhere and rejects unknown versions. No extra storage for ordinary records. |

For a region, let `lo` and `hi` be the minimum included instruction start
and maximum exclusive end in page offsets. Require `0 ≤ lo ≤ entry < hi ≤ 4096`,
an instruction at `entry` and exact agreement with the decoded intervals.
Carry `lo` in the region header and store it in [`Block.span_lo`](../../../crates/abi/src/execution.rs),
reusing the `_pad_spec` word without growing `Block`. Zero it on ordinary
records. Keep `Block.rip = A` and `guest_bytes = hi - lo`, including holes.
The current writer's `Cap.info.TotalLength` sums lengths and misses holes.
Use one checked span calculation from the fixed fields alone, also before
placement. For regions require `span_lo + guest_bytes == hi` with checked
addition and derive the runtime start from the executing page and `span_lo`.
For ordinary blocks the start stays RIP. Replace entry-plus-length tests
in `promote_fexc`, `place_detached`, `detached_slot_matches`, `check_links`
and all limit and audit paths. Both detached validators must reject
`RELOCATABLE` and nonzero packed relocation counts.
Never infer an exit RIP from the end of that span.

Use one checked pair of conversions for guest instruction offsets and RIPs.
For regions subtract or add the page base, for ordinary code use the entry.
Keep architectural entry-relative expressions relative to A. Compute
targets from the instruction and its length with x86 displacement and
wrap semantics. Native offsets retain their own units.

- At every driver entry including cached setups, choose the region bounds
  check before `CheckWindow`. In `Prepare` set `W.base` to the page base and
  retain A separately. Use `pc - W.base` in `JoinSites`, dumps and source
  indexing. Use `W.base + guest_offset` in `MmioRecord`.
- In `CreateJumpBlocks` encode `Target.Entry - base` for region
  `GuestEntryOffset`, including A. Use the same offsets for
  [`fexc_cf_inverted` and `_GuestOpcode`](../../../third_party/FEX/FEXCore/Source/Interface/Core/Core.cpp),
  guest PC and prologue records and both guest instructions of paired sites.
  A split stub's `guest_offset2` still names a native access.
- Reconstruct A once for the JIT entry address. Use a shared
  `FexcGuestRip` conversion for `Entry + FexcGuest` and equivalent lookups
  in the [site shim](../../../tools/fexc/shim/fexc_sites.inc) (including
  `FexcDivCheck`), `AtomicOps.cpp`, `ALUOps.cpp` and `fexc_precision.h`.
  A nonzero entry must never be added twice.

The region path through
[`admit_records`](../../../crates/host/src/admission.rs) must replace the
jointly monotone PC table, `next_boundary` length inference and last-instruction
target set. Keep native ranges in native order and a separate guest instruction
index with exact decoded lengths. Verify completion lengths against that index,
even next to a hole. Associate relocations and transfers with their actual
source instructions. Label shared exits and stubs separately where a sample
cannot identify a unique guest source.

Use a separate [host verifier](../../../crates/host/src/admission/structure.rs)
for regions with no debug switch. Ordinary `Verifier::run` gates several
checks on `c.shape`. Always prove the full region shape, including stubs,
alignment, access sites and canonical branch targets, even when ordinary
code-shape checks are disabled.

- Independently decode reachable spans with the host's existing `iced-x86`
  dependency in 64-bit mode. Check the region allowlist, operand forms,
  exact instruction boundaries, both conditional destinations and exit
  continuations. Decodability alone grants no permission to emit a form.
  Verify condition lowering, counter effects where supported, and correspondence
  of native edges to guest edges, including inverted branches and fallthrough.
- Decode native control flow from the words. Check all branch targets, joins,
  entry and termination, sealed instruction sequences, protected registers,
  sites and their check paths. Allow only recognized probe round trips and
  external exits. No entry halfway through a check, parallel copy, literal
  move or instruction. Replace forward-only `sealed` reasoning. Check entry
  from either direction against each sequence's permitted edges, including
  branches from later addresses. Refuse unchecked paths into code or data.
- For each shared exit verify the guest target and native transfer on
  **every** incoming edge, including a fallthrough alongside branches.
  Ordinary `exits` checks fallthrough only when no branch targets the exit.
  Check each computed transfer and the ordering of its canonical-address
  check and stack update.
- Prove the source of the pre-instruction flags on every path to a site.
  For `NZCV_SAVED`, a same-instruction `mrs x25, nzcv` must dominate the
  site, capture the incoming flags before any clobber and reach the site
  without x25 being overwritten. For `NZCV_PSTATE` require the incoming
  flags still live in PSTATE. Check CF polarity too. A prior iteration's
  save cannot satisfy this proof. Restricting writes to x25 is insufficient.
- For B, check each guest block independently from the canonical
  incoming ABI. Require the same ABI at all outgoing guest edges. Reuse local
  proofs for sealed sequences. No temporary, alignment fact or unchecked
  precondition may enter from a predecessor. Verify the stop bound below.
  Recheck invariants affected by relocation, PIC rewriting, probe patching
  and legal link forms before handover.

Distinguish expected discovery cuts from host verification failures. Today
an admission error propagates through `promote_translation`. For this
optional region profile only, log and count an unexpected verification
failure before handover, return `REPLY_PROMOTE_DECLINED` and leave A intact.
Do not retry it as ordinary code or include the run as performance evidence.
Fail validation runs on unexpected refusals. Keep malformed requests,
corrupt resident replies and ordinary admission errors fatal.
Differential execution from the first runnable graph checks guest semantics
that structural admission alone cannot establish.

## Recovery contract

The compiler decides where state is observable and which effects have
committed. Each observation consumes the corresponding architectural state.
The initial convention uses canonical registers at block boundaries and
the existing site-specific convention at faults. Future versions may describe
other locations without changing the meaning of the observation.

| Event | Contract |
| --- | --- |
| Public entry, external link, dispatch or existing helper ABI | Canonical layout expected by the destination, including flag conventions. Finish any edge moves before the first patchable exit word. |
| Internal branch or join | One agreed location per live value at the destination. Resolve conflicting inputs on incoming edges, splitting critical edges if needed. |
| Synchronous exception or exit before an instruction commits | Exact pre-instruction state, RIP and fault information. A later loop header cannot repair it. |
| Host pause, profiling sample or retry of an unchanged native access | Preserve the native frame and pending stop. Resume the exact word only while its execution context and code lifetime allow it. |
| Requested precise stop | Recover at a verified boundary, then apply [resident event eligibility](../../design/interrupts-smp.md#interrupts-at-instruction-boundaries). Flush, invalidation and debugging can require this even with guest interrupts masked. |

### Canonical recovery in B

Keep the existing static assignments and CF convention on both sides of every
internal guest edge. Require all six arithmetic flags live at those boundaries,
including during [flag elimination and branch folding](../../../third_party/FEX/FEXCore/Source/Interface/IR/Passes/RedundantFlagCalculationElimination.cpp).
A flag overwritten on both successors can still be observed at a stop.
In the region profile include `FLAG_ALL` in live-out at guest jumps and
conditional jumps, prevent `FoldBranch` from discarding observed flags,
and start `OptimizeParity` with full parity at each guest block. Check carry
polarity separately at joins and backedges. Retain required `CARRYINVERT`
even if both successors overwrite CF. Ordinary extended Jcc already has a
taken exit that normally keeps flags live. Measure actual extra parity and
alignment work on fallthroughs. Preserve the existing
[`FaultPoint` and `StaticBarrier`](../../../tools/fexc/shim/fexc_precision.h)
rules, saved NZCV and per-site CF polarity. Keep the allocator local and reject
spills. No general map interpreter, deferred recipes or new edge allocator.

Resolve a region site or stop as `(running_rip & ~4095) + guest_offset`
using the executing alias. Ordinary sites remain entry-relative. The
resident accessor resolves a tail's origin internally before selecting
the convention. Use it in `BankSite::at`, restart, MMIO, split completions
and the inline flush test in `aborted_slow`. Mirror the rule in
[host diagnostics](../../../crates/host/src/execution/diag.rs). Report
unknown when the origin is stale or a guest interval cannot be inferred
across a join or hole. A stop uses the live
canonical frame. A fault uses the site's pre-instruction convention.
Neither can default to stale fields in `State::cpu`.

- Read sources from one snapshot before writing outputs. The
  [resident](../../../crates/runtime/src/execution.rs) must use this on every
  path that banks a region, including direct `BankSite::at` callers, invalidation
  during abort, debug, split access and device paths. Preserve effective
  address and transfer operands separately. A retry uses the original frame.
  A successful emulated access resuming in native code needs exactly the
  post-access register result and continuation expected by that code. Otherwise
  finish the instruction once in EL1 and dispatch at the next guest RIP.
- Before a barrier, host or device wait can outlive the record, bank the state
  or own all required map, input and completion data. Keep the [MMIO](../../../crates/runtime/src/execution/mmio.rs)
  instruction length and merge rules. Never replay a device effect. On a write
  to the executing physical page, preserve the pre-effect recovery and
  one-instruction `step` path, including split writes and page-table updates.
  Never resume an invalidated suffix after completing that write.

### Bounded stops without a loop poll

Register every private guest block start in B. Use the first
native word after incoming moves and before the next guest effect. Require one
next RIP and convention on every arrival. A backedge to A **must** target a
distinct private header strictly after `ENTRY_OFFSET`. Never arm the public
entry, PIC prologue, a patchable exit or the middle of a sealed sequence as
an internal stop. Record starts at `BindOrRestart(Target)` after emitting
any deferred predecessor branch. For a backedge to A, record the public
prologue end at +4, emit a NOP there, then bind private A at +8. Insert
a dedicated NOP for any elided block that would share a boundary or put
a stop on an excluded word. Verify final uniqueness. A conditional backedge
still evaluates its own condition. In the diagram, a taken branch stops
before B when armed and the other arm reaches the D exit.

**Proof.** Construct the native successor graph, including fallthrough, check
paths, edge shuffles, probe returns, resume continuations and both possible
linked and unlinked exit sequences. In the armed copy, cut outgoing edges at
registered pre-word stops and existing trapped exits. Treat precise resident
departures as sinks and include any resumable path. The remainder must be
acyclic. Compute its longest path from **every** interruptible word to a sink,
including PCs mid-exit or inside a probe. Start with a proposed cap of 256
retired native words per pending stop. Decline an overlong result. Additional
points must be identified before optimization so their state stays available.
A bound on guest block count alone cannot prove this. Check the equivalent
software-step graph too. This bounds execution progress once a stop is armed,
assuming the vCPU runs and host work returns.

**Delivery.** Extend [`cache::tail`](../../../crates/runtime/src/cache.rs) to
replace designated words with `STOP_WORD` in the private copy on a real stop.
Keep existing exit traps, including the SVC word when already past a RIP
move. Resume at the interrupted word, preserving captured registers, relocated
branches and probe returns. No shared word changes. Validate movement and reach
within the 64 KiB tail and the independent 32 KiB block limit. Treat a probe's
saved return as ownership information until the probe actually returns.
Include its x0/d0 scratch effects in map validation. Require unique probe
return offsets within the region because [`probe::stub_of`](../../../crates/abi/src/execution.rs)
selects the first match. Verify equivalent live values on the normal path
and the emulated split path, which rejoins at `access.native_offset + 4`.

For `TAIL_FLAG`, check the saved 64-bit epoch against `store_epoch()`
before dereferencing the origin. Centralize this in `try_tail_origin`.
Sampling treats failure as unknown. The execution wrapper `tail_origin`
halts with `BAD_STOP` on mismatch, including calls via `sites`.
Read the region flag and extension from the origin at the original
offset. The private record contains only a `Block`.
Clear the region flag and `span_lo` on the private copy.
In `stopped`, recognize registered pre-word traps of the active armed tail
before requiring `exit_boundary`. Reject every other unexpected trap. A dead
origin remains readable until quiescent reclaim. Drain the stop, retire
predecessor RF and debug obligations exactly once and redispatch at the
recovered guest RIP. An internal stop does not count as an external link.

**Fallback.** Use one pending-stop rule in `doorbell`, `step_stop`, `step_taken`,
`resume` and `resume_interrupted`, including sample and spurious IRQ returns.
Before running another word, test the actual resume PC for a registered
stop or exit boundary, including after split or MMIO completion at +4.
When stopped, bank from the supplied frame on a cold path. It may be on
the exception stack rather than in `Shared::captured`. A probe's return PC
alone does not mean the probe has returned. Otherwise continue in a fully
armed tail or step with the same pre-word checks. After tail failure, keep
stepping to the next boundary without retrying placement on each word.

No pending stop may enter unarmed code through a slot or bypass. Exclude
test deferral, `PIC_TEST_SVC`, `STOP_TEST_FP` and `STOP_TEST_SPURIOUS`
where they could cause such entry. Preserve pending stops through repeated
doorbells, faults and required reruns. On a pre-effect shadow miss, install
the translation or otherwise ensure retry progress before redispatch.
Retain every completed effect. Bound resident retries separately. Refuse
shapes without both proofs, including a rerun that could consume a stop word.
Host-only pauses that resume unchanged need neither route. A guest IRQ
may stay pending even after a precise stop.

## Placement and lifetime

Keep the [five constraints](../../design/translation.md#promotion-design-constraints)
and the existing [handover](../../../crates/runtime/src/cache.rs). Use an unsplit
`DETACHED | REGION` record with `want = 0`. Forbid `RELOCATABLE` on this
record. Its packed relocation array would occupy the same space after
`Site[]` as the region extension. PIC placement consumes relocations before
publication. Use at most eight-byte alignment and check padding and sizes in all
record reservation, preflight, budget, walking and audit paths. Charge maps
alongside code and sites. Publish immutable metadata and PC ownership before
the slot CAS. A refusal leaves the original intact. No extra lookup table.

- After the host trip, `promote_fexc` revalidates the source mapping, context,
  full-page snapshot hash, page and split generations before placement.
  Validate the returned profile's bounds before reading variable data. Immediate and
  deferred `try_commit_promotion` use the immutable owner and candidate,
  epoch, claim token, marks, live generations and limits. A deferred install
  has no borrowed snapshot. Keep the `direct_links` interlock, synchronization,
  bounded peer nudges and branch reach checks. No install on stale evidence.
- Pass the caller's optional `stop_at` into `promote_translation`. Use
  the existing hook's `fences()` for both directions and `boundary` for
  ordinary fallback. Never execute `hook.at` during optional compilation.
  Decline on a stop, hook fence or code breakpoint anywhere in the
  candidate span, including holes below A. Decline PIC with any armed
  code breakpoint or limit. Preserve the distinction between an absent
  stop and a real breakpoint on the last byte.
- At placement, deferred commit, L1 access, guard forwarding (`forward`)
  and `direct_limits_held` check all reachable spans. A route through the
  owner's slot can reach a wider `active_detached_target` even on
  `Guarded` and `GuardedPic` paths. Resolve instances to their code owner
  and check both spans, including same-vCPU `debug_refuses` paths. A
  previous lookup at A covers only that address. Use page offsets or
  checked inclusive endpoints throughout `limited`, `debug_refuses` and
  `promotion_limits_forbid`. Neither wrapping nor saturating the exclusive
  end represents 2⁶⁴. Retain the direct-link interlock, conservative PIC
  checks and flush on newly armed limits.
  Preserve RF, interrupt shadow, stepping and system-return exclusions, even
  when an installed slot or a direct bypass could skip the public lookup.
  Keep live RF and shadowed entries on the ordinary step path. A backedge
  to A completes a guest transfer. Neither a site at the entry offset nor
  a tail grants RF ownership. Exclude region origins from the first-site
  RF exception in `aborted_slow`, `step_fp_site` and `step_taken`. Test a
  second-iteration fault and an RF-setting return to a promoted root.
- For shared PIC replace only the region profile's ordinary
  [`compiler.read < bytes_len` test](../../../crates/host/src/execution.rs).
  Require a complete 4096-byte snapshot, no limit, guess or halving and
  alias-independent selection. Check bounds before probing, including
  post-compile end classification. [`InWindow`](../../../tools/fexc/fexc.cpp)
  advances `Extent` even on a failed check. Separate a page-edge cut from
  actual reads for decoding, lookahead and lowering. Allow an instruction
  ending at offset 4096. Reject unknown or out-of-page dependencies.
  Preserve ordinary cache keys and fallback checks.
- Screen [PIC reach and move forms](../../../crates/abi/src/pic.rs) during
  selection where predictable. Keep the prologue, relocation cap and
  `placed_size`. Require native-offset order after `pack_placed`, reject
  overlaps and check eligibility, rewrite and proof before `point_probes`. Decline
  if final forms fail. Every embedded address, external target, pushed return
  RIP, site and stop must work for every legal alias. Keep offsets stable or
  remap and revalidate them. Extend `check_links` and `region_evidence` to
  audit the extension and ensure links, L1 and relinking can only bypass to
  the approved detached entry forms.
- One physical generation kills A and the region together. The existing flush
  barrier reclaims code and maps together. B and C stay within one page.
  For an integrated E, track page, offset and inlined occurrence. Require
  guarded returns and precise stack effects. Code spanning pages requires
  validation of the executing alias, code marks, all frame dependencies and
  self-writes before using that work.

## Integrate the chosen architecture

### Prove the execution path

Use an opt-in under `debug.translation.promotion` with settings and debug
help, for example `"region-canonical"` for B. Keep defaults unchanged.
Version the request, object, diagnostics and host/resident ABI together.
Force a loop with a diamond, a load, a shared join and more than four
internal conditions. Demonstrate detached execution, a precise stop on
each arm or its next selected boundary, and a fault after an earlier
update. Repeat with a root inside the loop and a header below A. Then
run sampled promotion.

### Attribute execution and cost

**Measure execution.** Record nominations, fallback and final outcomes
in diagnostic runs. Keep [v3 samples](../../../crates/abi/src/sample.rs)
and the sampling ring unchanged. Use a separate version for `.objects`.

- Define a v4 `.objects` format with length-tagged object and promotion
  records. [`Objects::served`](../../../crates/host/src/sampler.rs) assigns
  a run-local ID to each distinct served object and returns that ID even
  on deduplication. Include the profile, hash, source start and length.
  For regions save `snapshot[lo..hi]` with origin `lo`. For ordinary
  fallback save the ordinary source starting at `entry`. Skip
  `compiler.publish` for regions. Carry the ID in the reply and any
  deferred install. A missing ID means unknown.
- In `profile` builds with object capture enabled, use a separate bounded
  per-vCPU promotion ring with its own drop count. Place it after
  `sample::BYTES` in the reserved `PCID_STUDY` area, assert that it fits,
  and initialize its header independently before vCPUs start.
  The resident publishes placement and final install or refusal events
  with time, served ID, epoch, owner and detached IDs when available,
  context and outcome. Preserve the original epoch across deferral.
  Publish complete records with release/acquire ordering. Never wait for
  space. Drain into `.objects` on the sampler's regular and final drains.
  Keep this active from startup even before `--profile-start guest` or
  while sample collection is toggled off. No event traffic in timing
  builds or reliance on `ring_promotion` to drain records.
- Change [capture](../../../crates/runtime/src/bell.rs) while keeping the
  v3 wire layout. For valid tails keep `CLASS_TAIL` and the native offset
  but take the block ID and detached bit from the epoch-checked origin.
  Record the executing entry alias via `running_rip` for PIC bodies. Pass
  frame information to apply `classify_entry` rules before the base is
  established. Mark unresolved aliases unknown.
- Update [`sample_report.py`](../../../tests/bench/sample_report.py) to
  read older objects and index v4 events independently of file order.
  Before grouping by RIP, match detached samples by epoch and block ID
  to placement, then by served ID. Report install status separately.
  Use the executing alias, page offsets and exact guest instruction lengths
  in both reports and [`sample_roles.py`](../../../tests/bench/sample_roles.py).
  Index the saved source at `guest_offset - lo` for regions. Validate
  that each instruction lies inside that slice before attributing it.
  Never infer length across holes. Count drops and label unmatched or
  ambiguous samples unknown.

Give each sample one outcome. Separate estimated opportunity at qualifying
roots from actual execution in installed regions and their loops. Report
unclassified and never-nominated time. Weight refusals by affected samples.
Track earlier targets, page edges, calls and returns, unsupported instructions,
PIC restrictions, exit capacity and budget losses. Report overlap separately.
Coverage alone cannot predict time saved.

A stop at B can strand execution outside A's region for the rest of the
loop. Count departures by cause, including stops, device completions and
stack steps. Track subsequent samples in public loop code on that vCPU
until re-entry or a context or lifetime change. Report this as an estimate.
If material, try nominating B as an independent owner.

**Measure cost during the build.** The existing [`compile_us`](../../../crates/host/src/execution.rs)
comes from timing `compiler.compile` and [adding it on a ready reply](../../../crates/runtime/src/execution.rs).
It includes answer lookup and any admission done by that call. It misses
host-declined work and the surrounding resident and host transitions.
In diagnostic builds time the forced stop to service, staging and host round
trip, admission, placement and publication. Separate time waiting for the
[in-process compiler mutex](../../../tools/fexc/fexc.cpp) from work while held.
Account for failed attempts and ordinary fallback. Measure active service time
for deferred installs separately from elapsed time waiting to install. Record
counts, totals and latency distributions by phase and vCPU. Do not sum nested
intervals or treat aggregate vCPU time as wall time. Report sampling cost
separately. Revisit workers only if blocking or contention is material.

### Iterate on the Mac mini M4

Compare Tier-0 alone, stock promotion, the exit control and the selected
precise implementation under matched settings. Reuse valid controls.
Attribute differences separately from the end-to-end result.

- **Comparable code.** Record earlier cuts and lost grouped checks against
  ordinary `fexc`. Where they differ, use a diagnostic ordinary control
  with the same restrictions on matched roots. Report divergent root sets
  and fallback rates. Use forced roots for attribution only. Keep the
  ordinary workload comparison for the product decision.
- Begin with one-vCPU `guest-zstd` and `guest-sqlite` cold and warm. Check
  `boot-natemu`, `guest-build` and `guest-hackbench`. Bring four-vCPU
  `desktop-kde-browser` and `speedometer-natemu` into the first comparison
  before tuning region size. Use `web-tooling-profile` only for diagnosis.
  It uses `runtime_perf`. Add a matching unprofiled case before using web
  tooling for timing decisions. Separate launch from warm iterations and
  require valid workload results.
- Use the [sample cases](../../../tests/bench/family.toml) to locate time
  in actual regions, ordinary replacements, Tier-0 and resident work. Report
  execution coverage, code and metadata bytes, duplicated spans, exit
  sequences and store flushes. Use edge counters only for diagnostics.
  Confirm timings without extra instrumentation.
- Low coverage calls for ranking missed opportunities. High coverage with
  flat time calls for inspecting loop instructions, branches, checks and
  flag work. For launch regressions inspect stalls and selection first.

### If the measurements justify richer recovery

Use observed redundant work and register pressure to choose the next
change. Try local simplifications and reuse of checks or constants with
proof on every incoming edge. Keep a canonical control on the same graph
and distinguish changes to stop placement from allocation. All executable
guest paths must preserve fault liveness. The isolated D replay above is
the only exception for estimating potential.

For example, in `add rax, rbx`, `mov rcx, [rdx]`, `sub rsi, rdi`, a load
fault observes the new RAX, old RCX and add flags. A future compiler could
reconstruct those flags from saved operands even though the subtract kills
them on success. Keeping the operands live may cost more than eager flags.

- Introduce explicit observation uses before dead-code and flag elimination.
  Carry them through renaming, [allocation](../../../third_party/FEX/FEXCore/Source/Interface/IR/Passes/RegisterAllocationPass.cpp)
  and [site emission](../../../tools/fexc/shim/fexc_sites.inc). Select loop
  headers and any extra stops required by the bound before dropping other
  boundary uses. Resolve merges with agreed locations and incoming copies.
  Restore the external ABI before any linkable word.
- Extend the versioned format only then. Describe deviations from canonical
  state per native PC and event, including partial writes and flag polarity.
  Allow bounded, typed, nonfaulting reconstruction from constants and
  captured registers only. No guest rereads. Read one snapshot before
  committing any output. Validate source availability, widths and clobbers
  to a fixed point across all predecessors, including backedges. Reject
  incomplete maps or unproved spills. Preserve all fault and effect ordering.

**Integration decision.** Require a reproducible warm improvement beyond
noise over the best validated ordinary promotion control on a target web or
desktop workload while matching or beating Tier-0 launch and warm
performance within noise. Check the standard guest suite for regressions.
For Speedometer use [interleaved runs and both
intervals](../../dev/testing.md#comparing-speedometer-runs), separating the
first iteration. Replicate decisive results independently. Narrow loop wins
alone keep the feature experimental. Stop expanding when repeat runs show
no net gain and profiles identify no remaining opportunity worth its cost.

### Harden once the performance direction is clear

Use [the testing workflow](../../dev/testing.md) through `tools/natemu-test`.
Retain differential cases against ordinary execution and x86 where appropriate.

- Interrupt every native word of a loop, both arms and the join. Include
  a loop with no ordinary exit and a backedge to A. Force tail and stepping,
  repeated doorbells, masked interrupts, retries and a flush while stopped.
  Verify bounds, all flags and exactly-once retirement.
- Exercise split stores, probe faults, MMIO, self-writes on either page,
  peer invalidation, simultaneous PIC aliases, a header below A, a site
  at offset zero, both page edges and a limit below A. On the highest
  canonical page check a read of the last byte, a straddling instruction
  and a declined fallback. Cover jumps over holes, `CALL +0`, two returns,
  terminal stack faults, RF and shadowed returns. Audit all bypasses. Retry
  an ordinary compile after declining a wider region at the same RIP.
- With ordinary `shape = false`, reject missing split or computed-target
  checks, a stack run depending on a predecessor's alignment, a stale
  x25 save and a PSTATE site after a flag clobber.
- Check `entry = 0xf00`, `lo = 0x100`, `hi = 0x1000` through placement,
  slot validation and audit. Exercise an earlier MMIO site and narrow
  divide, a branch to byte 4095 and a split in a block ending at 4096.
  Verify pre-start installs join to later samples, including deferred
  installs, deduplication, dropped events and a private tail.
- Reject shared exits with a wrong fallthrough, backward entries inside
  checks, missing or colliding stops, cycles avoiding stops, wrong PIC
  targets, unsorted relocations, truncated records and oversized
  paths. With richer maps, include missing inputs on one predecessor and
  a well-typed wrong value detectable by differential execution.
- Check disabled-mode cost and run the full gate before integration.
  Background workers and wider page dependencies stay out of scope.
