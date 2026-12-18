# Code Cache Lifecycle Requirements (Draft)

> **Status:** Early ideation (2026-12-17). Requirements only — not a design. To be revised before prototyping or architecture work.

## Motivation

natemu currently uses a flat, bump-allocated unified code store that reclaims space only via whole-store stop-the-world flushes, alongside per-block hot/cold splitting and host-side translation caches (`Answers`, `RegionAnswers`). On desktop and browser workloads this creates three recurring tensions:

- Short-lived / JIT code (V8, SpiderMonkey, startup init) churns through the same space as long-lived kernel, library, and application code.
- Dead blocks (invalidated by SMC `PAGE_GENS` bumps, superseded by promotion, or unmapped by guest JITs) occupy code bytes and record/L2 slots until a full-store flush.
- Total auxiliary memory (code store, metadata/records, L2 tables, host caches) can grow larger than guest RAM.

## Requirements

### 1. Lifetime and generational separation
- **Discard ephemeral and JIT code early.** One-shot startup/init code, cold Tier-0 blocks, and high-churn guest JIT pages live in a young/nursery tier that reclaims cheaply and never pollutes long-lived space.
- **Tenure immutable application, library, and kernel code.** Kernel text and shared user binaries/libraries (`libc`, `libxul`, `chrome`, etc.) graduate into a long-lived tier that survives nursery reclamation, delivering significantly fewer compilations on app relaunch without over-constraining tenured eviction under memory pressure.
- **Eliminate whole-VM amnesia.** A single noisy workload (e.g., a browser tab compiling or GC'ing JS) must not force a global flush that discards the Linux kernel and every other running application.

### 2. Spatial and iTLB locality
- **Pack hot with hot, cold with cold.** Hot loops, promoted blocks, and regions live in a dense, contiguous working set so L1I, L2I, and iTLB stay tightly packed; cold blocks and rare fault/exit stubs live separately.
- **Separate hot and cold naturally by generation.** Keeping cold code in the nursery and moving only hot/promoted code into a dense tenured zone should replace or reduce per-block hot/cold splitting overhead on cold blocks.
- **Preserve cross-block locality and direct-branch reach.** Co-executed hot blocks stay close enough in the tenured zone to link with direct `±128 MiB` ARM64 branches rather than far-forwarding stubs.

### 3. Bounded memory footprint and continuous reclamation
- **Keep auxiliary memory bounded and proportional.** Combined guest-side store (code, records, L2 hash tables, per-vCPU L1/CTLB/shadow tables) and host-side caches (`Answers`, `RegionAnswers`, disk cache) should track the active working set and stay well below guest RAM rather than growing monotonically.
- **Reclaim dead weight before a full-store cliff.** Blocks killed by SMC (`PAGE_GENS` bumps), Tier-0 blocks superseded by `fexc`/regions, and unmapped JIT pages should free both code bytes and record/L2 capacity continuously or per-segment.
- **Zero-waste ASLR sharing.** Physical frames mapped at 2+ virtual addresses share one PIC copy across processes; single-VA frames (JIT code caches, non-PIE binaries) stay non-PIC with no indirection overhead.

### 4. Generational linking and multi-vCPU concurrency
- **Direction-aware direct links (old-to-young invariant).** Young/nursery code may link directly into tenured code freely; tenured-to-young transitions either go through L1/checked dispatch or are tracked so reclaiming the nursery never scans or flushes the tenured zone.
- **Low-pause reclamation.** Recycling a nursery or segment uses epoch / quiescent-state reclamation rather than long stop-the-world pauses and full I-cache/TLB storms.

### 5. Tiering and self-classification feedback
- **Align compile effort with expected lifetime.** Fast, cheap Tier-0 compilation serves the nursery; heavier `fexc` and Variant C region compilation runs only once code proves hot and stable enough to tenure.
- **Self-classify volatile pages.** Pages that experience frequent writes/invalidations (guest JIT code caches, SMC) automatically stay ephemeral — skipping PIC, region promotion, and host disk caching.

### 6. Safety and simplicity
- **Preserve EL0 containment.** Raw host/EL1 pointers never live in EL0-writable guest RAM, and partial reclamation must preserve all admission, invalidation, and memory-ordering invariants.
- **Keep it lean.** Favor replacing existing flush/split machinery over stacking another layer on top of it.

## Open questions (to revise later)
- What is the simplest generational structure (e.g., fixed nursery + tenured segments vs ring of arenas) that eliminates global flushes without adding heavy link-tracking overhead?
- How should host-side caches (`Answers`, `RegionAnswers`) share a unified memory budget and eviction policy with the guest-side store?
- Can multi-VA detection (`multi_va`) and SMC invalidation frequency jointly drive both PIC eligibility and nursery-vs-tenured placement?
