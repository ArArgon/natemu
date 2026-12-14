# Promotion in the unified code store

Design proposal, December 13, 2026. Baseline `22f62666`. No implementation or timing claim.
[Translation](../../design/translation.md#el1-tier-0-template-compiler-opt-in-no-promotion) describes what runs today.
Build one end-to-end prototype with sampled selection, synchronous fexc, SMP and both absolute and
shared position-independent (PIC) Tier-0 code. Use that system to measure which entries are worth
promoting. Keep the foundation independent of the eventual compiler, policy and default.

## One public entry, two implementations

Promote a **public Tier-0 record**. An absolute entry serves one guest RIP. A shared PIC entry
serves every admitted alias of the same code. Each owns one slot and can switch independently.
Let the compiler choose the extent of its **implementation**. For example,
a compiler can follow both arms of a branch from A, optimize B and C, and join them at D. Only A changes.
B, C and D need no previous translations, and a jump directly to B still uses B's ordinary lookup.

```text
                 lookup, dispatcher and existing callers
                                 |
                    A's normal entry checks
                                 |
                     one aligned ARM64 word
                      /                  \
                NOP before             B after
                    |                      |
             original A body        optimized A → {B,C} → D
                    |                      |
                normal exits          normal exits
```

* **Guest lookup.** A's Tier-0 record stays canonical. Existing incoming links, the guard and L1 answers
  still lead to A. Initially this is the only public route to the replacement. No caller lists or L2 swap.
* **Native PC ownership.** Each body has a complete, independent record covering its native PCs, sites,
  exits and recovery data. A fault in D belongs to the replacement. A thread already inside old A can finish it.
* **Validity.** The entry test must imply every assumption made before the next check. Initially one
  physical generation invalidates both records. Future regions with additional dependencies can
  become invalid while A is still usable. They must check those dependencies or decline installation.
* **Storage.** Both records belong to one store epoch. Neither frees the other. All code, including unreachable
  code, retains its identity through the existing [quiescent store barrier](../../design/translation.md#the-unified-code-store).

## First implementation

Opt in separately from Tier-0 under `debug.translation` in the launch file. With promotion disabled
keep today's emission, layout, allocator and dispatch.
With it enabled reserve one NOP at `ENTRY_OFFSET` before the first guest operation in eligible Tier-0 bodies.
[Today's emitter](../../../crates/abi/src/tier0/emit.rs) puts real code there. Emit the slot before computing
any offsets. Preserve the header and alignment. Compute link, relocation and site offsets with the slot
included. Use disjoint `SLOTTED` and `DETACHED` flags in the existing record, outside the relocation
count and `BLOCK_UNUSED_FLAGS`. Only a public record with a slot is eligible for a redirect. Give
the detached body no guard, no slot and no public entry. Reserve zero lead for an absolute body and
`PIC_LEAD` for a PIC body.
No counter prologue, worker queues, second L2, reserved region or work on `miss_fast`, `guard_miss_fast` or `link_fast`.

Support single-page, unsplit 64-bit Tier-0 entries at either privilege level under the existing sharing
policy. Keep both slotted and detached records unsplit for their entire lifetime. A hot copy would
duplicate the entry word and let callers bypass the switch. Preserve the code context, entry ABI, source frame, page
generation and set of legal entry addresses. Require `spec == 0` on both. Use ordinary admitted code with one public entry and bounded forward
control flow. Only the identical-body control requires the same guest extent. Allow fexc to cut at a
different instruction on the same page. Validate its own exits, sites and full extent against every
limit. A check on A alone cannot authorize the longer path. Reject step/tail/system records, REP and
special entry conventions. Never disable ordinary sharing to manufacture coverage. Compare resident-visible
entry behavior as well as bytes. [find_from](../../../crates/runtime/src/execution.rs) inspects A before
the slot. Under RF, a live shadow or a held event with IF clear, it executes a leading STI itself.
It can single-step an instruction whose initial test fires under RF or a shadow. Reject either version
with `STI_FIRST`, an initial DENORM or X87GUESS test, a run test or any
other pre-effect exit that the resident could miss by inspecting A alone.

### Shared PIC entries

Keep [the current lazy sharing rule](../../../crates/runtime/src/cache.rs). An absolute template and
its shared `PIC | TRANSLATION` can coexist. Exact execution lookup finds the former. Frame-keyed
[`find_template`](../../../crates/runtime/src/cache_s1.rs) prefers a matching shared translation
when sharing is enabled, retaining an eligible absolute template as fallback. `shared_at` admits an
alias without allocating a record. It already records the last entered address and frames in the
vCPU's hashed `ENTERED_AT` table for remap detection. Promotion leaves that table alone. The shared
switch serves all present and future callers through that record without any new per-alias state.

```text
 guarded hit or full entry             resident entry or local PIC link
          │                                           │
     AND_PAGE, STORE_BASE                   PAGE_BASE set or inherited
          └─────────────────┬─────────────────────────┘
                    body at ENTRY_OFFSET
                    NOP  →  B replacement.body
                     │                  │
                 old PIC body     detached PIC body
```

The slot follows page-base setup. A [same-page PIC link](../../../crates/runtime/src/cache_s1.rs)
can go straight to the body. A slot in the guard or prologue would miss it. Keep the public guard,
its forwarding word and the existing L1 and mapping checks. Use `PIC | DETACHED` for the replacement,
without `TRANSLATION`, `INSTANCE` or `GUARDED`. Retain the PIC layout including its 16-byte lead and
header for PC ownership. Branch directly to its body after the header. Today's unsplit PIC local
links run the RIP move before the patched `svc` word. Resident entry through `try_enter` writes
`PAGE_BASE` directly and can enter with unrelated x0. Repeating the prologue there could corrupt it.

**Prove the new body at every legal alias.** Compile from an admitted executing address. Keep its
RIP as the reference for the new record, relocations, link targets and sites. Require the host's
[reusable template checks](../../../crates/host/src/execution.rs) for fexc and a complete relocation
description for either producer. For fexc compute `placed_size` and `pack_placed` first. Reuse
`cache::share`'s [PIC transformation](../../../crates/abi/src/pic.rs) on the new object. Run
`pic::eligible` and `rewrite`, relocate the dispatcher and finish the PIC lead and header. Run
`pic::proved` against the candidate's own canonical admitted words before `point_probes` changes
the probe branches. Separately verify that every
entry allowed by the public record remains legal, including page offset, address half, canonical
reach, non-global mapping, full byte extent and entry behavior. A relocation failure leaves the
shared slot untouched. Never install code specialized to the sampled address in a shared slot.

Use `running_rip` and the actual page base for faults, helpers, stops and exits. Rebase literal
targets with `pic::moved`. Treat the replacement as a PIC source under the ordinary local, guarded
PIC and checked link rules. A target observed at one alias cannot authorize a direct link valid only
there. Preserve the public record's identity for lookup even when the reference RIPs differ.

### Entry, copying and inspection

Every route to the selected entry must pass the slot, including direct links, guard fall-through, prelinks
and resume from a lookup. Require `SLOTTED == 0` on the target for `link_entry`'s run-test skip.
The branch goes to the replacement's actual
body entry with every required entry check intact. Its exits link by the normal rules back to public entries.
No chaining replacements.

Share one entry classification between [`entered_rip` and `doorbell`](../../../crates/runtime/src/execution.rs)
for recovery, immediate stops, shadow handling and stale RF clearing. The slot, the PC after executing
its NOP and the detached entry are the same guest boundary. Count `entry + 4` as entry **only on a
slotted public record**, even if another vCPU has since patched the slot. Never infer which word ran
by rereading it. For PIC use x0 in the guard and at full entry, then combine x0's page with the
record's offset at `code`. At the body and after the NOP use `cache::running_rip(b)` for the actual
alias. Charge both to body bucket `ENTRY_STOPS + 2`. The next counter is `SVC_STOPS`.

Initially force the existing single-instruction path for entry with RF or a live STI/MOV SS shadow
into a slotted block, even while its slot is a NOP.
Apply the same rule to both continuation paths in `sys_commit` (current L1 hit and lookup/refill).
For example, IRET can restore RF and go straight to `try_enter`, bypassing `find_from`. Decline that
fast continuation after the system instruction has committed. Resume through `after_system` and
step the target once, without repeating IRET. Assert the invariant at `try_enter`. Preserve debug
and event order. Prove that other fast and linked entries cannot carry these obligations into the
slot. Otherwise decline that entry form.
The fallback avoids carrying native entry addresses across a redirect. `try_enter` records
`shadow_entry` and `rf_entry_pc`. Audit `doorbell` for both, `step_taken` for RF while stepping,
and `step_fp_site` and `aborted_slow` for RF ownership at the first faulting instruction. They
compare native PCs, including special PIC and tail cases. Relax the fallback only when these paths
can track one dynamic entry across the redirect. A linked re-entry starts a new instruction instance.

**Never copy a live redirect.** A copied PC-relative branch could target unrelated code or escape
a stop. In [cache](../../../crates/runtime/src/cache.rs) enforce the following even during installation.

* Use a canonical word accessor returning NOP at a marked slot for `share`'s original-word proof,
  the `copy` scan in `split_point` before `body_end`, `run_tested` and `run_return` calls to
  `run_test_info`, private `tail`, relocation, code-shape checks and reuse comparisons.
* Split the raw `copy_record` byte copies in both `share` and `copy` around the slot and write NOP
  explicitly. Forbid `split` on a slotted record. It may read a derived copy only after normalization
  and removal of promotion eligibility.
* Keep the explicit flag lists in `share` and `copy`. Only a new public PIC translation of a slotted
  Tier-0 template gets a fresh `SLOTTED` role after proving the NOP survived the rewrite. The private
  tail copies the entire record. Mask out `SLOTTED` and `DETACHED` there, retain PIC semantics and
  use the tail origin for ownership. Clear any inherited promotion metadata in all copies.

**Audit both routes.** Today's [host check_links](../../../crates/host/src/execution.rs) would silently
accept a detached destination. It admits both `entry` and `entry + 8` for ordinary code records and
does not validate a promotion slot. Exclude detached records from `every_guarded` and ordinary
`link_targets`, including forwarding destinations. In both `check_links` and `region_evidence`
admit `entry + 8` only for a verified run-test skip, never for a slotted record. Still audit
detached outgoing links.
Read the real slot separately. Accept NOP or a direct branch to the exact entry of a ready detached
record with matching source identity, context, generations and ABI. For absolute code require exact
RIP equality. For PIC require the same sharing identity and a PIC destination. Reject branches into the middle,
to another public entry or to a record of a different lifetime. Retain PC ownership even after invalidation.
Keep detached records in `placed_entries` for native PC inspection. Exclude them from public destination
maps in `region_evidence` (`by_key`, `entries_at` and `stubs_at`). Report their code bytes separately
so they count toward occupancy without counting the same guest entry twice.

## Request, publication and handover

1. **Select at a safe opportunity.** Aggregate samples across vCPUs by public record ID and the
   full 64-bit [`store_epoch()`](../../../crates/runtime/src/cache.rs) captured with the ID. The
   [sample format](../../../crates/abi/src/sample.rs) saves only 12 bits of a vCPU's flush count.
   Capture the identity at sampling time before IDs can be reused. Never reconstruct it at drain.
   Nominate only live, ready, unredirected, slotted Tier-0 bodies. Filter out private `STEP` and
   `TAIL_FLAG` records before calling `id_of`, which accepts only store records. Skip guards,
   prologues, probes and unknown PCs. Measure detached execution separately. All aliases of a PIC
   record contribute to one score. Capture the executing RIP as a hint with `running_rip` only in
   the body, where `PAGE_BASE` belongs to this entry. Capture the owner's context too.
   Re-resolve the exact owner through the appropriate absolute or shared route at a safe boundary.
   Check the current mapping for the chosen alias. Discard stale nominations. Never compile from an
   interrupted mid-instruction frame or wait for a naturally hot loop to miss in L2. At threshold
   request a precise stop directly through `doorbell`, preserving pending stops. No self-kick or
   guest IRQ accounting. Forced selection uses the same installer.
2. **Capture by value.** Snapshot the entry key, source bytes, extents and dependencies under the same
   fetch, mark, split-write exclusion and generation protocol as translation. Include the requesting
   vCPU's flush generation and store identity. A bounded optional profile can guide compilation.
   Use a bounded optional claim table in the store keyed by public record identity, independent of the
   observed alias. A hashed slot admits one attempt with an atomic compare-and-swap from empty to
   a unique token. Decline on collision. Only the installer owning the token may commit or release it.
   Serialize cancellation with installation and compare the token on release. Never reuse a token
   with results outstanding. Execution ignores the table and no mutable claim is copied with a block.
   Use synchronous fexc with its normal admission and keep identical re-emission as a control.
   Require the owner context to match the live CPU's code context at EL1 request, host compile
   and EL1 return. Compile the snapshot at its nominated RIP. Leave the continuation, guest hooks
   and stop state untouched. An optional refusal resumes ordinary dispatch. Bound the compiler's
   input at the end of the source page. Never walk the next page to satisfy an optional compile.
   Use separate staging or finish consuming the active request first.
   Keep existing fatal handling for broken host/runtime contracts.
3. **Reacquire after any trip away.** Discard old references. Service barrier catch-up and pending
   invalidations before touching any old ID. Reject a changed lifetime, then look up the entry again
   and validate identity, claim, context, marks, source bytes and generations. Recheck the full store
   epoch before dereferencing an ID. Discard jobs before any sequence can be reused. Recheck eligibility and
   capacity before placement. A future worker returns an owned result and request token, never pointers
   or a bare record ID. Reject late results even if a new block has the same RIP and bytes.
4. **Prepare an independent record.** Reserve space optionally. Relocate, finish sites, exits and PC
   ownership, synchronize instructions and stamp the new code. Factor the commit and release-ready
   steps out of [publish_record_capped](../../../crates/runtime/src/cache_s1.rs), retaining its flush,
   mark and generation checks. Register the chunk PC index and ownership oracle before exposing the branch.
   Keep the record out of guest lookup, template hints, `REMAP_INDEX` and sharing indexes. Native PC
   hints are fine. Ordinary duplicate-key publication would adopt A and discard the replacement.
   No other path may enter the unpublished replacement. The replacement has no independent retirement
   while reachable. In the first implementation the same physical generation kills both records.
5. **Commit the redirect last.** Revalidate source and destination. Follow the existing direct-link
   ordering on every attempt, including retries. Increment `direct_links` with `SeqCst` before
   reading `armed_count` and published limits. Check `limited` over the entire absolute replacement,
   even when it extends past A. For shared PIC use `any_limit()` because
   callers can arrive at addresses the installer cannot enumerate. Require a nonzero target stamp,
   peer synchronization past that stamp and an encodable branch. A peer can stay in linked code
   indefinitely. Reuse `behind` and `nudge_behind` with the linker's kick and stuck-peer limits.
   Keep at most one deferred installation per vCPU with the full store epoch, claim token and
   both record IDs. Retry only at slow boundaries with all checks
   repeated, at most `LINK_QUEUE_TRIES` times and within a finite expiry. On a stuck peer, expiry
   or exhausted retries leave A running and release the claim. Never spin or drain on fast paths.
   In [cache](../../../crates/runtime/src/cache.rs) factor a private `patch_word` out of `patch`
   for the checked, aligned compare-and-swap from NOP to B and instruction synchronization on
   success. Account for promotion races separately from lost links.
   That word alone commits the switch. Either version must
   remain legal under races with an executing peer. Keep the original guard's dead-page forwarding slot separate.
6. **Failure is local.** A losing or stale attempt never rewrites a winner. On failure, expiry or
   cancellation clear only the matching token by compare-and-swap in the same store epoch. After
   a flush discard the job without touching reused IDs or claims. Clear pending work on reset.
   Count committed but unreachable bytes against the budget until reclamation. No entry restoration,
   generation reuse, caller repair or forced flush on an optimization miss.

## Lifetime, code writes and mappings

```text
ordinary A → claimed → replacement ready but private → redirected
     ↑          |                  |
     └──────────┴── decline ───────┘

any state → invalid by page generation → storage reused only after barrier
```

Use [R4 and R5](../../design/translation.md#the-unified-code-store) for both bodies. Invalidation ends
eligibility for new execution. A CPU already running uses the existing bounded stop protocol. A write
does not wait for the compiler. A barrier discards both versions, claims, private tails, pending installs
and all local references, including on return from host or device work. No survival of raw IDs across a flush.

| Event | Required behavior |
|---|---|
| Write to A's physical frame through any alias, by any CPU or device | Invalidate A and every replacement depending on that frame. Preserve the existing pre-store and post-store protocols and peer drains. |
| A running region writes one of its own source frames | [code_written](../../../crates/runtime/src/execution.rs) already checks both frame slots for stores, split stores and page-table A/D updates. Preserve recovery before commit, single-step and redispatch. Extend the check when regions have more than two frames. |
| A private mapping or permission changes | Apply the vCPU's [TLB and page currency rules](../../design/memory.md#page-currency). Other valid aliases keep the shared redirect. A physical generation alone cannot prove a linear address still maps there. |
| New breakpoint, stop address or fence | Use the direct-link interlock and flush protocol. A wider region must honor limits on every extent. |
| Ordinary placement runs out of space | [handle_store_full](../../../crates/runtime/src/execution.rs) allows one reclamation attempt per instruction lookup through `flush_with_preclaim`. A repeated failure falls back to the step slot. Optional placement must never spend this retry. |
| Generation wrap | Quiescent flush. A late job cannot publish into the new lifetime. |

The existing [device-copy ordering issue](../../design/memory.md#mapped-device-memory) remains a separate
limitation. Review DMA and resident writes against the same visibility contract before relying on them.

## Locality and capacity

Start with ordinary placement. The [allocator](../../../crates/runtime/src/cache.rs) advances through
256 KiB chunks with 32 KiB segments. Proximity to the original and density among hot successors are different
goals. Check real branch displacement before committing space. An unreachable target leaves A running.
No fallback trap on each entry, far-stub race or change to the default layout.

For the first proof, try only space in the installing vCPU's already owned code and record chunks.
For both absolute and PIC detached records use `want = 0` and `hot_size = 0`. Compute the exact
aligned layout on a copy of the segment cursor, including the PC index slot, record end and branch
displacement. When `check_block_at` is enabled also require `oracle_ids_used < ORACLE_MAX`.
Decline before claiming another chunk or changing any cursor if any check fails.
The normal `reserve_store_code` and `file_unready_code` failure paths can advance allocation or set
`full[]` and `reset_cause`. Optional refusal must leave those untouched. Count this placement exclusion
separately from branch reach so a later allocator experiment can distinguish them.

Bound optional bytes per store epoch, including code, alignment waste, records, sites, recovery maps, hot copies and
abandoned installations. Check code and record headroom and chunk table capacity. Skip promotion on
pressure without invoking the normal store-full path. Even successful placement can bring the next
ordinary flush forward. Measure that cost. Tune the allowance from pressure and useful execution,
without reserving a partition. Penalize short-lived, frequently modified pages in selection.

If measurements warrant it, compare placing frequently connected regions together against simple
placement, retaining the same lifetime. Order by execution affinity rather than worker completion.
A future new direct link can bypass A only under all checks for the actual destination and the same
validity guarantee. Existing links stay untouched. Consider carrying advisory hotness across a flush
only if repeated warm-up dominates. Rebuild from current bytes with fresh records and links.

## Future compiler and resident contract for multiblock

Revisit the proposed mechanisms after the prototype, especially tail handling and recovery maps.
The first build needs no internal loops or new recovery-map encoding. A later same-page PIC region
can use one page base and physical dependency throughout. Describe guest instruction locations and
recovery RIPs relative to the executing alias. Beyond that page, two aliases of A may map the next
page to different frames. Validate the actual destination along the executing path.

A producer supplies a single public entry, a bounded set of guest extents and dependencies, native code,
a mapping from native PCs to guest actions, exit descriptions and recovery information. The resident owns
selection, publication, page currency, event delivery and reclamation. The host validates the object before
installation under a versioned admission profile. Keep the current compact single-block representation
for ordinary translations. Never silently truncate a region to today's two frame slots or contiguous RIP range.

### Cross-page execution

First admit same-page regions. Then connect independently optimized page-local fragments at a complete
instruction boundary. A taken edge from P to Q checks Q using the existing guarded-link rules. A miss
redispatches at Q with the completed P state. Do not restart P, walk Q on an untaken path, or use facts
from Q before its check. Check Q to P as well. A straddling instruction still needs both pages under
normal fetch rules, with any instruction-fetch fault attributed to its starting RIP.

True cross-page optimization may later use explicit tuples of linear page, physical frame, generation
and execution requirements. Validate every assumption before use. A non-faulting guard needs both a
current mapping and proof that the executing vCPU participates in code invalidation for every frame
used. A page-record hit alone does not establish the vCPU's code mark. Extend `admit`'s generation,
wrap and retained-mark checks, invalidation tracking and self-write detection to the full dependency
set. Without that proof, take the fallback. Before any guest effect it branches past A's slot to original A.
After an effect, use a side exit at the exact next guest action. Never speculate a guest-visible fault
or page-table update. A write to Q alone invalidates dependent code but leaves independent A usable
when the frames differ. A stale guard can fall back until the next flush. No reverse caller list.
An internal loop must still honor invalidation, stop and revalidation obligations.

### Interrupts, faults and exits

Distinguish **resuming a native frame** from **leaving translated execution**. A host pause or sample
that resumes at the same native PC needs intact native state. Preserve any already requested stop.
A doorbell signals work. Guest delivery depends on [x86 event eligibility](../../design/interrupts-smp.md#interrupts-at-instruction-boundaries).
Reclamation, invalidation or debugging may require a precise exit even without delivering a guest interrupt.

| Producer obligation | State the runtime must recover |
|---|---|
| Synchronous fault site or helper | Exact instruction and pre-commit state, or the defined partial progress for a restartable instruction. A retry must not repeat completed effects. |
| Side exit | Exact destination RIP and completed state for that path, including flags, shadow, RF and restart progress. |
| Asynchronous stop point | A legal guest boundary reachable within a verified bound from every interruptible native PC. Pending work must make progress even with guest interrupts masked. |

### Recoverable native PCs

First expose backedges as ordinary stoppable exits, eligible for direct linking. Today's
[admission](../../../crates/host/src/admission/structure.rs) restricts backward branches. For future
internal loops the compiler designates **native PCs where EL1 can leave the region precisely**.
At such a PC the saved state is the state **before** executing that native word. Ordinary execution
runs the word unchanged. No poll, trap or register shuffle is required there just to detect a stop.

Prefer the first word of a loop header. For example, let A enter B and C end in `b.ne B`, falling
through to D. For a pending stop replace B's first word with [`STOP_WORD`](../../../crates/abi/src/execution.rs)
in the **private stop tail only**. The native branch still selects the path. A taken branch traps
before the next iteration at guest B. Fall-through continues to a bounded stop along D. Entry from A
can stop at B too. All incoming paths must agree on the next guest action and how to recover it,
including any required register moves on incoming edges. If they disagree, move the point or split
the paths. An internal B never becomes a public entry. After recovery redispatch by guest RIP.

For the first internal loops use only header traps and ordinary exits. If coverage later warrants
it, a trap can replace a pure branch in the copy. Admission must match the
condition, operand width, bit or flags and both successors to the emitted instruction. EL1 selects
the correct continuation and map from the saved native operands. All other guest effects, including
any loop-counter update, must already be accounted for. If recovery needs extra instructions, use
a bounded recovery stub only with an equivalent stepping path, or expose the edge as an ordinary exit.

### Recovery maps

Start with the existing canonical register ABI. A later profile can describe where the optimizer left
each guest value, so loop-carried values can stay in native registers across iterations. Keep the
encoding open. Require the following semantics for each map.

| Field | Compiler guarantee |
|---|---|
| Identity | The owning implementation, original native word offset and event kind identify the descriptor. Distinguish a stop before a word from a fault or helper at that word. |
| Guest boundary | Give the exact guest RIP, which effects have committed and any restart progress. Describe RF, STI/MOV SS shadow, REP and debug obligations so completion and event delivery occur exactly once. |
| State | Account for every architecturally visible value, including GPRs, flags, vector and FP state. Identify unchanged authoritative state explicitly or by a profile default. Specify widths, lanes, flag conventions and any deferred flag computation. |
| Sources | Use the captured [native frame](../../../crates/abi/src/lib.rs), stable resident state, constants or initialized, bounded, vCPU-private spill slots with a guaranteed lifetime. Specify any reconstruction as a finite sequence of allowed, typed, non-faulting operations. |

For example, a header map can take guest RCX from saved X9 and derive ZF from a saved 32-bit
result. Both inputs must still be available on every arrival, even when a later native comparison
has overwritten NZCV. A guest value dead to the optimizer can still be observable on a stop.
Precise fault sites between stop points need their own recovery information. A later header cannot
repair an earlier fault or authorize moving a visible store across a guest boundary.

**Ordinary transfers still obey the destination ABI.** A direct or guarded link, dispatcher, helper
or [fast path](../../../crates/runtime/src/execution.rs) can consume the live frame without consulting
a map. Restore the required layout before transferring control, or route through an EL1 exit that
applies the map. Allow noncanonical state across internal edges where both sides agree.

Admission checks offsets, event kinds, source availability on every path, widths, spill bounds,
complete outputs and bounded work against the profile. The compiler remains responsible for each
value's guest semantics. A well-typed map can still name the wrong register. Reject unsupported
or ambiguous maps before publication. Publish immutable maps with their code and retain them through
the same quiescent barrier. Resolve a tail PC through its retained origin and offset in the same
store epoch, even after page invalidation. Before host or device work that can outlive the record,
materialize guest state or take an owned copy of the descriptor and all required inputs, as
[`BankSite`](../../../crates/runtime/src/execution.rs) does for site metadata. Never resume retired code.

Validate copies and relocations against the map, including scratch registers changed when redirecting
probe returns. A probe's return address identifies its owner. It is safe to use the return point's
map only once execution actually reaches that point.

EL1 reads one immutable snapshot at the recovery point. Reconstruct into temporary state before
committing, so one output cannot overwrite another input. No guest memory access, arbitrary pointer
chase, call into generated code or replay of completed effects. Apply completion rules once, service
pending work in architectural order and redispatch. A fault retry instead follows its site's restart
contract. A native pause that simply resumes needs no reconstruction.

### Bounded stops without steady-state polling

1. Admission checks the emitted control-flow graph from every interruptible native PC. Treat designated
   PCs and stoppable exits as endpoints only where recovery is legal on every arrival. Every unbounded
   cycle must cross one. Bound retired native instructions from the first pending request through
   nested loops, straight-line paths, probes and all fault or helper resumptions. A resident entry
   ends that path only if it services the stop. Shorten the region or use an explicit checked exit
   if the proof fails.
2. If already at a legal point, recover immediately. Otherwise retain the interrupted frame and resume
   at the corresponding word in a [private tail](../../../crates/runtime/src/cache.rs) with the stop
   points and ordinary exits armed. Never replay the prefix or patch shared code. Verify movement,
   returns, PC ownership, the complete 64 KiB tail budget and reach of any re-encoded branches.
   Extend [`stopped`](../../../crates/runtime/src/execution.rs) to accept only registered traps in
   the active tail. An internal stop need not be a completed block exit or a sampled transfer.
3. When the tail is unavailable, [`step_stop`](../../../crates/runtime/src/execution.rs) executes
   original words. Check the same PCs **before** executing them, on initial entry, each step and
   resumption. Use the same maps and enforce the same bound. Stepping alone can follow a loop forever.
   Preserve the pending stop and its original bound through faults, helpers, FP reruns and a second
   doorbell. A required rerun owns its word until resolved. Reject a region if either route can
   bypass a required point.
4. Bound reconstruction and resident work separately. A shadow fault can retry without retiring
   a word. Limit retries while a stop is pending and force a precise exit before they can starve
   it. The guarantee covers execution progress and assumes host work returns and the vCPU runs.

## Evaluating the prototype

Use [the test framework](../../dev/testing.md). These are proposed experiments. They make no
performance claim or change to defaults.

### First decision

Start with [`guest-zstd`](../../../tests/bench/family.toml) at one vCPU on the Mac mini M4. Reuse
matched controls or collect Tier-0 and ordinary fexc on the same build before changing the runtime.
The [runner](../../../tools/bench/run.py) times a first and second pass in one boot. Compare each
pass separately with the disk cache off. The warm gap measures the two global policies. Selective
promotion can keep Tier-0 where it wins, and a future compiler can produce different code.

Get the first promotion number as soon as that same case can select a hot record from samples,
compile it synchronously, install it through the real slot and execute the replacement. Use the
prototype's normal code paths with one requester, a fixed budget and one threshold. Keep the entry,
copy, lifetime and recovery rules for every reachable path. This measurement can precede concurrent
requesters, policy tuning and the full alias test matrix. It cannot establish SMP or PIC readiness.

Time the production path with the cost of selection included. Today's [sample bell](../../../crates/runtime/src/bell.rs)
is compiled out without `profile`. Share one bell between selection and profiling, with its active
interrupt ID and any held real interrupt in per-vCPU control storage outside `PCID_STUDY`. A
sample alone must leave a halted vCPU waiting. Keep logs, timing instrumentation and object capture
in diagnostic builds. Use diagnostic runs only to explain the timings.

Compare `wall_s` and `wall2_s` with unchanged Tier-0. Use the case's measured run-to-run spread on
that machine for each pass and check the runner's polling bounds. A warm gain beyond noise with no
cold regression beyond noise warrants expanding the comparison. Investigate a regression before
expanding. For an unresolved difference,
repeat near noise, then use slot-only and identical-body controls to isolate cost. If no replacement
runs, fix selection or installation before judging code quality.

Use a workload-specific coverage threshold. For a pass lasting `T` seconds with noise `N` seconds,
the minimum detectable share is `N / T`. In a separate one-vCPU `guest-zstd-sample` Tier-0 run,
apply the same selection policy without redirecting. Estimate the share of the **whole pass**
spent on guest work the replacements could cover after nomination, allowing immediate installation.
For matching extents count the selected bodies. If fexc can absorb a successor, include that work
too. Count overlapping intervals once, ending at invalidation or reclamation. Include sampling
uncertainty and unattributed time in the upper estimate. If coverage cannot be bounded, use the
profile for diagnosis only. Otherwise, if the upper estimate is below `N / T`, even eliminating
all that work with other costs fixed would fall within noise. Stop tuning that selection on that
case. Change coverage or choose a more informative case. Measure indirect effects on linking,
compilation and cache pressure in the real A/B.

### Full prototype checks

1. Profile hot execution by actual native PC owner, counting absolute unsplit Tier-0, split copies,
   PIC and other code separately. Extend the [sampler](../../../crates/runtime/src/bell.rs) and report
   format to carry these classes and detached status from the record. Record the executing alias
   only where it is known. The template RIP alone cannot identify it. Measure the share of execution
   time eligible, selected, installed and actually running optimized code. Separate alias traffic
   from the number of distinct records and attribute exclusions by reason.
2. Compare unmodified Tier-0, slot only, identical re-emission without a redirect slot in the
   replacement, sampled fexc promotion and ordinary synchronous fexc. Use forced selections to hold
   the entries fixed between producers where possible.
   Separate installation cost from warm execution. Verify the mode and actual replacement execution.
3. Exercise interrupted entry words, RF and shadow entry, first-instruction MMIO and FP faults, copied
   templates, peer writes and aliases, own-page writes, debug transitions, delayed replies across
   flush and forced far placement. Inject illegal forwards and links to detached bodies into the audit.
   Cover IRET restoring RF on both continuation paths, racing an alias copy with the redirect, and a
   near-full or region-boundary refusal with unchanged allocation and store-full counters.
   Require the right guest result and PC owner, including negative cases that refuse the redirect.
   Race publishers and deliver an expired result after a new claim. Hold a peer in linked code
   through the kick threshold. Check installation after synchronization and refusal on expiry.
   Reuse an ID across a flush with matching low epoch bits and reject the old nomination.
4. Promote the absolute template before and after sharing. Independently promote the shared record
   while two vCPUs run distinct aliases, then add a new alias. Exercise guarded, full, resident and
   local entries, including a resident entry with unrelated x0. Check RIP-relative effects, exit targets
   and exact fault and interrupt RIPs at each alias. Remap one alias, write through another, interrupt
   a private tail, and refuse a non-rewritable result or a limit at an unsampled alias.
5. Tune the threshold, budget and eligible classes in the working system. Count successful handovers,
   stale or wasted work, code and record growth, flushes, retranslation, and time in original and
   replacement bodies. When excluding a class, measure any slot and sampling costs it still pays.
   On the Mac mini M4 use matched `boot-natemu`, `guest-zstd`, `guest-sqlite`, `guest-build`,
   `guest-hackbench`, `speedometer-natemu` and `desktop-kde-browser` runs. Preserve cold gains, check
   warm non-regression against synchronous FEX and measure disabled overhead against the unchanged build.
   Diagnose regressions beyond noise and measure where opportunity is lost before adding workers
   or allocator machinery.
6. For multiblock add taken and untaken cross-page edges, remaps, straddling fetch faults, writes to
   secondary frames (including a peer write when the entering vCPU never ran Q independently),
   infinite and nested loops under both `STOP_TEST_TAIL` and `STOP_TEST_STEP`. Extend the
   [shared-stop schedules](../../../tests/system/run_stop.py) beyond sampled offsets. Inject a stop
   deterministically at every reachable native word in directed regions and confirm which route ran.
   Include both branch outcomes, masked guest interrupts, a second doorbell, invalidation during
   recovery and first entry and re-entry at a header. Reach a header on fault or helper resumption
   and through an interrupted probe. Check the bound and compare full guest state and committed
   effects at the recovered boundary with single-instruction execution. Include displaced registers,
   spills, deferred flags and vector lanes. Also take an ordinary external link with no pending stop
   and check the target's inputs. Refuse uncovered cycles, inconsistent joins, unavailable inputs,
   out-of-range spills and oversized recipes. Keep the existing profile until admission and recovery
   can enforce the new one together.
