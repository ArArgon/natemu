# Code store lifecycle requirements

Draft, December 19, 2026. The design remains open, including whether to use generations.

## Goal

At the same memory budget, improve application relaunch time and responsiveness under sustained code churn.
For example, a browser tab generating and rewriting code should leave the desktop, kernel and other applications
able to keep using their frequently executed translations.

Today, when the [unified code store](../design/translation.md#the-unified-code-store) fills, reclaiming code and
record space discards the whole store. Even when the host has a cached answer, putting that code back into
service costs time. Measure the effect on the guest, including the work after reclamation.

## Correctness and progress

The [translation and execution decisions](../design/decisions.md#translation-and-execution) apply throughout.

- **Preserve x86 behavior and isolation.** Keep admission, EL0 containment, memory ordering, code publication
  and invalidation correct across all vCPUs, including guest writes and device DMA. Keep raw host and EL1
  pointers out of EL0-writable memory. Preserve precise faults, interrupts, debugging and resumption.
- **Distinguish validity from retention.** Invalidation prevents further use of stale translations. Eviction
  may discard valid translations to make room. Losing one mapping does not invalidate a translation shared
  through another. CR3 loads and INVLPG retain their existing semantics.
- **Reuse storage safely.** Code, metadata and block IDs may be reused only when no execution, lookup or
  recovery path can still use the old contents. This includes vCPUs returning from the host, device access
  or a parked state. A direct link must never outlive its target, and a
  [superseded entry](../design/translation.md#promotion-design-constraints) may still serve callers.
  In-flight work must never republish stale code.
- **Guarantee forward progress.** Every vCPU must be able to complete guest instructions under contention,
  repeated invalidation and capacity pressure, even in the smallest supported store or when the active code
  exceeds capacity. Bound retries and prevent starvation.

## Retention and resource use

- **Limit interference.** Ordinary capacity pressure from one workload must not force a whole-store discard.
  Preserve useful translations across churn and application relaunches while allowing eviction when demand
  exceeds capacity. Exceptional events such as page invalidation counter rollover are outside this restriction.
- **Adapt to changing demand.** Previously hot code must be able to give way to new work. Generated code that
  stabilizes and sees repeated use should benefit from retention. Reusing a physical frame must not permanently
  carry over assumptions about its previous contents.
- **Recover usable capacity.** Repeated invalidation, replacement and eviction must leave space available for
  new translations, whether code bytes, records or lookup slots run out first. Repeated workload cycles must
  not progressively reduce usable capacity.
- **Bound memory and disk use.** Keep aggregate memory use within a budget sized for guest RAM and available
  host memory. Include the shared store, metadata, per-vCPU state, host caches and temporary peaks. Distinguish
  reserved space, resident memory, space reusable within natemu and memory returned to the host. Bound
  persistent disk storage separately.

## Execution and translation cost

- Preserve instruction locality and efficient dispatch and linking. Limit reclamation pauses and total CPU
  time spent managing the store as vCPU count increases.
- Reduce repeated compilation, placement and redundant copies across compatible address mappings. Limit the
  cost of sharing when reuse is rare. Avoid spending more on optimization than subsequent execution saves.
  Preserve first-use translation coverage with Tier-0 enabled or disabled.
- Keep the lifecycle simple. Avoid duplicating mechanisms or adding bookkeeping to common execution paths
  without a demonstrated end-to-end benefit.

## How to judge success

Compare against the current implementation on the same machine with the same inputs, settings and memory
budget. Use the [benchmark method](../dev/testing.md#benchmarks) to establish baseline performance and
run-to-run variation. Require improvements in guest responsiveness under churn and relaunch time beyond
that variation, with no material regression when the working set fits. Numerical targets remain open.
Correctness and progress are mandatory in every case.

| Scenario | Evidence |
|---|---|
| A stable workload runs alone and alongside sustained code churn | Compare its latency, throughput and repeated translation work. Measure how much interference falls. |
| Applications relaunch in the same VM after intervening work | Measure time to first window. Separate fresh compilation from cache hits, relocation, admission and placement. |
| Demand shifts or exceeds capacity over repeated cycles | Track usable capacity by resource, peak and steady resident memory, reclamation CPU time, pause distribution and longest pause. |
| Cold startup and steady execution with a working set that fits | Check for regressions beyond measurement noise, with one and multiple vCPUs and with Tier-0 on and off. |
