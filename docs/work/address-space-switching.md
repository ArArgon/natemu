# Address-space switching: requirements, measurements and design discussion

Draft, December 2026. See [the memory design](../design/memory.md#pcid-and-invpcid-on-arm-asids) for the current switch paths.
The December 20 baseline predates the kernel code guards, larger upper-half list and non-PCID Hyper-V fixes.

## Goal

Reduce data shadow refills, code dispatch/lookup refills, and hardware TLB maintenance across frequent `CR3` switches—with and without PCID, across idle and transient address spaces, and across many concurrent processes—within a bounded memory budget.

## Findings and recommendation

> **Update (December 22, 2026 — PR #54, `f43f94df`):** Adaptive shared/per-slot ASID retention with dedicated slot roots
> (8-bit for `vcpus <= 10`, 16-bit for `11..=64` vCPUs when the host exposes `ASIDBits = 16`, classic 3-ASID fallback
> otherwise), Arm global (`nG = 0`) mappings for VM-wide identical regions, 4 KiB-exact `INVLPG`, and `ctlb_restore`
> generation-skipping have landed on `main` (on by default), addressing the cold-churn regression of the earlier
> December 21 opt-in prototype documented below. The HVF hardware experiments and baseline measurements below are kept
> as historical reference.

**Earlier December 21 prototype note (kept hardware ASID retention opt-in).** On the M4 mini, the [Linux process ring](#linux-process-rings)
with one vCPU, PCID on and PTI off improved from 7.15 to 4.93 µs per handoff with two
processes. With 16 processes it regressed from 11.42 to 12.94 µs. The target is to keep
the benefit on frequent returns and approach stock performance within measurement noise
when almost every switch starts cold. The prototype misses the second target.

**Keep disjoint tags and local LRU for the prototype.** On both Macs, [a matching
ASID on a peer](#peer-invalidation-on-hvf) made local invalidation expensive for
the reader. [Sharing tables with CnP](#cnp-on-shared-roots) produced no measurable
warm handoff. Lowering the per-vCPU ASID budget on [M4](#capping-hardware-asids-independently-of-software-slots)
and [M2 Max](#m2-max-asid-cap-check) cost reusable translations and left the Linux
churn regression in place. The prototype uses one switch policy for both guest
modes. They differ in how [the incoming slot qualifies for reuse](../../crates/runtime/src/execution.rs#L5043).

### What determines the working set

There is no measured system-wide cutoff at 16 processes. Each vCPU has its own history.
In a strict round-robin ring of 16 distinct physical roots on one vCPU with PCID off,
15 others run before the first returns. An eight-slot LRU evicts it every time.
With the same 16 spread evenly over eight vCPUs and no migration, each vCPU could
alternate between just two. That example illustrates locality. Guest flush requests,
validation failures and shared kernel mappings still determine what survives.

| Question on return to an address space | Evidence | Consequence |
| --- | --- | --- |
| Does the guest allow reuse? | [Linux with PCID](#linux-process-rings) requested 65,536 flushing loads in the eight-process ring. No software slot was evicted. | More Arm tags cannot turn those loads into NOFLUSH hits. |
| Does natemu still have valid shadows? | [Plain CR3](#linux-process-rings) had over 65,500 validated restores at eight processes and 65,536 evictions at 16. | More software slots could help if the saved walks still validate. |
| Can hardware translations survive? | [Linux PTI](#linux-with-pti-enabled) restored every slot in one syscall loop, yet removing shared upper leaves forced supervisor invalidation on 65,567 of 65,592 switches. | A successful slot restore alone cannot predict the benefit. |
| How much work follows the switch? | [M4 profiling](#where-the-m4-slowdown-occurs) showed less time in the TLB handler and more in resumed guest execution under churn. | Compare elapsed time through the next accesses. The profile cannot isolate the hardware cause. |

The [Windows 10 captures](#baseline-measurements-existing-m2-max-windows-10-captures)
show why both the ring and a desktop workload matter. On the M2 Max, eight slots per
vCPU sufficed to keep or restore validated software state on 93.2% of 2.90 million
CR3 loads. During warm launches the eight most frequent roots accounted for 97.0%
of writes across 121 distinct roots in one window. During a busy drag they accounted
for 73.4% across 131. Frequency coverage ignores ordering, whereas the slot counters
measure actual software reuse. Hardware residency and the Windows speedup from this
prototype remain unmeasured.

### What to try next

1. **Remove the penalty on cold switches.** Compare a single adaptive policy with
   stock and the current prototype. Keep local LRU for reusable roots and try the stock
   switch path during sustained churn. Test a small hot set interleaved with a stream of
   cold roots, then a return to the hot set. Include the cost of changing paths and
   invalidating stale bindings. Measure elapsed time, flush requests, restores and
   evictions separately with PCID on and off. Avoid selecting a policy by process count.
2. **Measure repeated kernel data refills.** [Code guards already landed](#landed-quick-wins-non-global-kernel-code--non-pcid-slot-retention-win-small-fixes-december-21).
   They do not keep non-global upper-half data leaves mapped. The Windows observation
   that 99.55% of sampled non-global **code** accesses used the dominant frame for their
   VA cannot establish that data mappings or permissions match. [Measure data reuse](#where-to-look-for-a-larger-return)
   before testing per-slot upper roots. Compare Windows drags and launches and Linux PTI.
3. **Increase software capacity only where evictions matter.** One candidate is 32
   software slots backed by eight hardware ASID triples per vCPU. The [Windows trace
   replay](#2-distinct-cr3-working-sets-and-per-vcpu-lru-hit-rates) suggests fewer evictions.
   The [cap experiment](#capping-hardware-asids-independently-of-software-slots) held software
   capacity at eight. A 32-slot implementation would require changes to the
   [slot layout](../../crates/abi/src/shadow.rs#L90) and a memory cost comparison.

These are proposed experiments. The [first-write proposal](#first-writes-and-generations)
remains deferred. Its best possible savings are bounded by validation time, and its
writer synchronization and direct resident writes still need a correctness solution.

## Requirements

### Correctness and isolation

- **Exact x86 paging and TLB semantics.** Preserve SDM behavior for `MOV CR3` (with and without PCID), `INVLPG`, `INVPCID`, `#PF`, Hyper-V synthetic TLB flushes, paging-control/`PAT`/`MTRR` writes, `A`/`D` bit updates, device DMA into page tables, and self-mapped or aliased page tables.
- **Architectural isolation and containment.** Preserve x86 isolation across guest address spaces, privilege classes (supervisor, 64-bit user, 32-bit compat), distinct non-global kernel/session mappings, and different vCPUs sharing a physical core, while maintaining VM containment. EL0/EL1 placement of emulator and guest structures is negotiable as long as isolation and containment hold.
- **Code-write coherence.** Preserve exact self-modifying and cross-modifying code detection and writable-shadow shootdowns across all retained state.
- **Architectural only.** Behavior must depend only on x86 architectural state, with no OS-specific detection or special cases ([decisions.md](../design/decisions.md#scope-and-principles)). Do not rely on workload-specific layout quirks (such as assuming non-global kernel code sits in a single L0 slot or is shared across processes); any sharing must be a purely optional, validated optimization on top of sound per-address-space semantics.
- **Cover PTI / KVA Shadow naturally.** Guests running with kernel page-table isolation (Linux KPTI with or without PCID, Windows KVA Shadow) mark all kernel mappings non-global and switch between paired user/kernel `CR3`s on every syscall and interrupt, doubling active `CR3` count per process. The design should benefit PTI/KVA Shadow through the same general mechanism rather than treating it as a separate mode.

### Retention and scalability

- **Avoid cascading resets.** High counts of non-global upper-half/kernel pages should not force a full discard of global mappings and other retained address spaces in normal operation.
- **Coordinate data, code, and hardware TLB retention.** Reduce refills across data shadows (including fault-around), code dispatch/linking state, and Arm hardware TLB residency together so a cold layer does not cap gains in the others.
- **Reduce repeated work across shared non-global mappings and idle bounces.** Aim to avoid rebuilding identical non-global kernel/session mappings on every process switch or idle round-trip where a clean mechanism pays for itself.
- **Scale gracefully with active address spaces.** Support desktop-scale process working sets without starving large processes or letting transient/idle `CR3`s crowd out hot working sets.
- **Limit the blast radius of small invalidations.** Prefer dropping only the affected translations over discarding a whole retained address space (or all inactive slots) on small table edits or remote range flushes when the trade-off is net positive.

### Resource use and overhead

- **Bounded, proportional memory.** Cap total per-vCPU memory (shadow tables, validation state, code-TLB/dispatcher state) within the configured budget, avoiding fixed per-slot slices that waste memory on idle/tiny address spaces or starve large ones.
- **Decouple address-space retention from hardware ASID count.** Probe ASID width. Let a vCPU retain
  more software slots than it has hardware tags. Disjoint ranges keep tag reuse local to one vCPU.
  [Arm's ASID and CnP rules, §5.4](https://developer.arm.com/-/media/Arm%20Developer%20Community/PDF/Learn%20the%20Architecture/LearnTheArchitecture-MemoryManagement-101811_0100_00_en.pdf#page=16)
  allow different uses of a numeric ASID on separate processing elements with private translations.
  [HVF maps vCPUs to threads](https://developer.apple.com/documentation/hypervisor). Migration can
  lose TLB residency. It does not by itself establish a need for VM-wide unique ASIDs.
- **Net win across switch rates.** Switch, validation, and invalidation overhead must stay low enough to improve high-churn switching without regressing single-process or low-CR3 workloads.

### How to judge success

- **Performance under churn.** As the working set outgrows the slots, the target is to
  approach stock switch time within run-to-run noise while preserving gains on hot roots.
  Check elapsed time including the work after the switch, separately with PTI on and off.
- **Correctness:** Pass synthetic PCID and non-PCID tests covering remaps, permissions, `A`/`D` bits, self-maps/aliases, DMA, Hyper-V remote flushes, and SMP (with check-mode verification).
- **Diagnostics and regression:** Show clear gains on the standalone non-PCID non-global-kernel CR3 test proposed in [windows-performance.md](windows-performance.md#how-to-test-retention) (64 vs. >64 non-global upper-half pages, global-only bounce, cross-process non-global mappings, remapped page), with no regression on Linux `hackbench` and [context-switch handoffs](../dev/microbenchmarks.md#context-switches).
- **End-to-end validation:** Materially reduce matched CR3 refill time (shadow handling and miss+lookup) and direct TLB maintenance on Windows desktop drags and warm app launches.

---

## Baseline measurements (existing M2 Max Windows 10 captures)

Extracted from the December 20, 2026 M2 Max Windows 10 IoT Enterprise LTSC captures (`bdcba347`, 8 vCPUs, 8 GiB RAM, PCID off, 8 slots; raw captures from the investigation summarized in [windows-performance.md](windows-performance.md)):
- **Baseline (`LIST_MAX = 64`):** `rootcause` capture.
- **Raised upper-half list (`LIST_MAX = 384`):** `rootlimit` capture (same workload, only `shadow::LIST_MAX` raised from 64 to 384).

### 1. Whole-boot resident buckets and CR3/slot counters

| Metric | `LIST_MAX = 64` | `LIST_MAX = 384` | Notes |
| --- | ---: | ---: | --- |
| `cr3_loads` | 3,960,215 | 2,904,887 | Different run length (209 s vs. 185 s) |
| `pcid.switch.reset` (full shadow resets) | 21,015 | 161 | 130× fewer full resets |
| `pcid.switch.restored + kept` | 3,719,176 (93.9%) | 2,706,735 (93.2%) | Validated slot reuse |
| `pcid.switch.drop_invpcid` | 96,259 | 102,303 | **#1 slot killer** — Hyper-V remote TLB flushes (`hv.rs`) |
| `pcid.switch.evicted` (8-slot LRU) | 28,653 | 34,397 | Real 8-slot LRU evictions |
| `pcid.root_cache.kept` | 3,719,176 | 2,706,735 | **99.26% hit rate** when a slot is found |
| `pcid.root_cache` misses (`l1`/`l2`/`l3`/`l4`/`mixed`/`unretainable`) | 2,614 / 4,040 / 230 / 173 / 4,825 / 318 | 3,568 / 10,395 / 248 / 269 / 5,330 / 440 | Total 20,250 misses (0.74%) at `LIST_MAX = 384` |
| `pcid.code.saves` / `restores` | 1.87M / 1.75M | 1.38M / 1.27M | Copied **265M / 281M** `CTLB` entries (~200/restore) |
| `unified.l1_emptied.cr3` | 34.26M | 38.31M | Direct non-global L1 entries wiped on CR3 |
| `pcid.installs.flush` (demand shadow installs) | 46.40M | 41.26M | Still high even with 161 resets |
| Resident `miss + lookup` (% of busy) | 82.3 s (21.8%) | 89.1 s (22.3%) | 98.6% of drag CR3 refills are kernel (`win32k*`, `cdd.dll`) |
| Resident `shadow + abort` (% of busy) | 56.1 s (14.8%) | 53.5 s (13.4%) | Non-global upper-half still unmapped every switch, no fault-around |
| Resident `tlb` bucket (% of busy) | 15.4 s (4.1%) | 13.5 s (3.4%) | Includes ASID invalidation, CTLB copies and L1 clearing. Validation is charged separately. |

### 2. Distinct CR3 working sets and per-vCPU LRU hit rates

From the zero-drop `MOV CR3` event stream across drag and warm Explorer launch windows:

| Window | CR3 writes | Distinct CR3s (per-vCPU range) | Idle / Registry share | Top-8 / Top-16 / Top-32 coverage | Per-vCPU LRU evictions: `K=8` → `K=16` → `K=32` → `K=64` |
| --- | ---: | ---: | ---: | --- | --- |
| `rootcause` 2 drags (`LIST_MAX = 64`) | 77,284 | 129 (23–129) | 32.7% / 9.6% | 96.2% / 97.6% / 98.3% | 2,125 → 1,865 → 1,708 → 1,528 |
| `rootcause` 9 warm launches | 596,534 | 152 (73–152) | 9.0% / 38.2% | 93.7% / 97.0% / 99.1% | 6,658 → 3,592 → 2,374 → 1,596 |
| `rootlimit` drag1+drag3 (quiet) | 96,819 | 125 (30–124) | 24.4% / 17.6% | 92.9% / 98.4% / 99.1% | 1,724 → 1,272 → 1,043 → 919 |
| `rootlimit` drag2 (busy background) | 92,377 | 131 (62–131) | 13.3% / 20.4% | **73.4% / 86.7% / 97.2%** | **5,055 → 2,158 → 1,535 → 1,041** |
| `rootlimit` e7–e10 warm launches | 110,277 | 121 (23–121) | 21.5% / 25.7% | 97.0% / 98.7% / 99.5% | 1,533 → 960 → 731 → 613 |

### 3. Upper-half non-global code locality and cross-CR3 sharing (`gleaf` capture)

From the 362,532 `0xca13` upper-half page-walk samples in the December 20 `gleaf` drag + open capture (120 distinct CR3 roots executing non-global kernel code):

- **Single dominant non-global L0 slot:** Global kernel code (`ntoskrnl`, `dxgkrnl`, `dxgmms2`, `viogpudo`) lived in 512 GiB L0 slot `496` (`268,446` global samples, `31` non-global). **99.97%** (`94,055` samples) of all non-global kernel code (`win32kbase`, `win32kfull`, `win32k`, `cdd`) lived in a **single 512 GiB L0 slot (`341`)**.
- **Heavy cross-process sharing across sessions:** Out of `650` distinct non-global code pages, `501` ran under multiple CR3 roots (up to `75` distinct CR3s on one page). Across all `120` CR3s, `595` pages mapped to **1** physical frame, `54` to **2** frames, and `1` to **3** frames; **99.55%** (`93,664 / 94,086`) of samples hit the single primary physical frame for their VA (the remaining `0.45%` clustering in a second physical range, consistent with Session 0 vs. Session 1).

### 4. Findings on the December 20 baseline

1. **99.26% of validations succeeded** when a slot was present (`2.71M` kept vs. `20.25k` misses).
   Unchanged recorded entries do not prove that the containing table pages went unwritten.
2. Hyper-V flushes dominated inactive slot losses (`102,303` drops vs. `34,397` LRU evictions at
   `LIST_MAX = 384`). [Current range flushes](../../crates/runtime/src/execution/hv.rs#L498)
   preserve inactive non-PCID slots and rely on revalidation.
3. **Background activity increases capacity pressure.** In a replay of the 92,377 writes
   during busy `drag2`, per-vCPU LRU eviction counts fell from 5,055 at eight slots to
   2,158 at 16 and 1,535 at 32. These counts do not predict the time saved.
4. Non-global kernel code accounted for 98.6% of CR3-matched dispatcher refills during drags
   (`9.25M` kernel vs. `0.13M` user) before [supervisor guards](../../crates/runtime/src/cache.rs#L4042).
5. The `tlb` bucket took 3.4–4.1% of busy time. [Validation](../../crates/runtime/src/execution.rs#L5077)
   precedes [the TLB timer](../../crates/runtime/src/execution.rs#L4942). The next day’s probe measured both.

---

## Important design discussions and open directions

> **Status.** The [disjoint ASID prototype](#disjoint-asid-prototype) is opt-in. It helps on
> stable roots and regresses on sustained churn. Kernel code guards, the 416-entry upper-half list
> and inactive non-PCID slot retention across Hyper-V flushes have already landed.

1. **Hardware ASID allocation.** Prefer disjoint numbers when they fit. Private translations
   passed the [mapping checks](#private-asids-on-hvf), but [peer invalidations](#peer-invalidation-on-hvf)
   made the reader pay to refill translations with the same tag.
   - **Host probe fact (December 21, 2026):** `HV_FEATURE_REG_ID_AA64MMFR0_EL1` reports `ASIDBits = 0` (**8-bit only**, `0x000010000f100002`) on this **M2 Max**, and `ASIDBits = 2` (**16-bit**, `0x000010000f100022`) on the **Mac mini M4**.
   - The default uses 8-bit ASIDs with three fixed ASIDs per vCPU. Every switch invalidates all three.
     [Root copies](../../crates/abi/src/shadow.rs#L910) occur when changing slots in this mode.
   - **Tag budget.** Wider ASIDs allow more names. They imply no increase in TLB capacity.
     Reserving zero and dividing the rest evenly would give the following upper bounds.
     The [prototype encoding](../design/memory.md#pcid-and-invpcid-on-arm-asids) uses eight
     bits on both machines.
     - **16-bit (M4 mini)** gives 8,191 tags per vCPU with eight vCPUs.
     - **8-bit (M2 Max)** gives 31 tags per vCPU with eight vCPUs and three with 64.
   - **LRU prototype.** Give each software slot its own supervisor, user and compat tags.
     The existing slot LRU picks a free slot or reclaims an inactive one. Complete the required
     invalidation before reusing its tags. A separate tag allocator would only be needed if
     the software slots outnumbered the available triples.
   - **Pool alternative.** With disjoint ranges, measure local evictions while peers have idle capacity.
     A VM-wide free list can lend spare tags in batches while keeping hits local. Before reassigning a
     live tag, prevent the old owner from selecting it again and complete the necessary invalidation.
     A ring cursor alone cannot do this. At eight vCPUs and eight slots, all 192 tags already fit.
   - **PCID.** Keep the [per-vCPU slot key](../../crates/runtime/src/execution.rs#L4877). With PCIDE
     set, a NOFLUSH hit can keep valid tags. A flushing load clears the destination PCID's non-global
     translations even on a same-value reload. With PCIDE clear, key by physical root and require
     validation. Bind tags to the local slot lifetime and execution class. The same PCID on two
     vCPUs can name different roots. Exercise that case and PCID reuse after a flushing root change.
   - **Safety.** Every invalidation and slot drop must reach affected waiting tags too. Cover global
     mappings, shared upper-half edits, writable revocation, table recycling and migration. Audit
     [local maintenance](../../crates/runtime/src/tables.rs#L56) and [ASID decoding](../../crates/abi/src/shadow.rs#L178)
     before retaining tags. The default [switch](../../crates/abi/src/shadow.rs#L987) relies on flushing
     all three tags. Removing that flush alone is unsafe.
   - Note: ASIDs alone do not remove the EL1 software refill work (`miss + lookup` + `shadow`), so they should be paired with fixing the software wipes and slot drops.

2. **Upper-half non-global data (`win32k*`, session space, self-map):**
   - **Option A (per-slot upper-half L0s).** Keep purely global 512 GiB subtrees shared and move non-global ones into each CR3 slot. Mixed subtrees need a safe fallback. This duplicates session shadows per process.
   - **Option B (subtree-keyed sharing by `(l0_index, guest_pml4e)`):** If Windows desktop processes in the same session share identical `PML4E` values (with `A = 1`), keying non-global upper-half shadow subtrees by `(l0_index, guest_pml4e)` (skipping self-maps where `entry_pa == cr3_pa`) could avoid duplicating session shadows across processes. Needs empirical check first (see open measurements).

3. **Non-global kernel code (`win32k*`, `cdd.dll`) and dispatcher refills:**
   - **Option A landed.** Eligible supervisor blocks use guards and the per-slot code TLB. Switches still copy entries.
   - **Option B (deferred/slot-aware L1 retention):** Keep multiple L1 tables or avoid wiping non-global L1 across global-only CR3s (like `Idle`, which accounted for 69.2% of warm-launch scheduler refills). Covers unguarded blocks with zero guard overhead, though cross-page links stay `Checked`.

4. **Dynamic shadow pool + Hyper-V remote flush precision:**
   - Replace static `1/K` shadow sub-pools with a shared per-vCPU page free list so 16–64 slots can coexist without starving large processes or wasting memory on `Idle`/`Registry`.
   - Remote range flushes still drop waiting PCID slots. Measure this separately from the Windows non-PCID runs.

5. See [First writes and generations](#first-writes-and-generations) for a proposed shortcut through non-PCID validation.

## Private ASIDs on HVF

**Observed on December 21, 2026, macOS 26.6.2 (25G83).** Different vCPUs used ASID 7 for different
translations of the same two virtual addresses in one VM. All reads matched on both Macs. The
[Arm guest](../../tests/system/hvf_asid.c) runs at EL1 with private 4 KiB tables, 8-bit ASIDs,
`CnP = 0`, non-global leaves and TTBR0 supplying the ASID for both halves, as in natemu. It uses
HVF directly because the current resident assigns disjoint tags. Run the [debug case](../../tests/system/hvf_asid.py)
with `tools/natemu-test run --tier debug tests/system -k hvf-asid --keep-outputs`. See
`hvf-asid.log` in the run directory. No x86 translation or runtime change is involved.

The fixed-mapping trial never issues a guest TLBI. The remap trials rotate the lower leaf among 32 frames
every fourth entry, using break-before-make and local `TLBI ASIDE1`. The upper leaf stays fixed.
An HVC returns both frame markers and a step counter for host checking on every iteration.
Each 16-vCPU trial checked 524,288 pairs. The distinct-tag control also passed. Wrong initial and
deliberately unchanged mappings were detected at steps 0 and 4 on both machines.

| `system/hvf-asid/private-asids` | Fixed ASID 7, sampled owner changes | ASID 7 with remaps, sampled A → B → A | Distinct ASIDs with remaps, sampled A → B → A | Wrong or stale pairs in positive trials |
| --- | ---: | ---: | ---: | ---: |
| M2 Max | 32,231 | 1,786 | 1,816 | 0 |
| M2 Max, independent repeat | 32,871 | 1,695 | 1,621 | 0 |
| M4 mini | 33,641 | 2,831 | 2,760 | 0 |

The host samples `pthread_cpu_number_np` immediately before and after each run and counts only
matching endpoints. An owner change means a different vCPU was sampled on that core. A → B → A
means the last read before remapping, the remap and the next read sampled those cores in order.
The one-vCPU control saw seven such trips on the M2 Max, 31 on the repeat and zero on the M4, where it provided no
migration evidence. Sampling cannot pin a thread, prove the core executing an instruction or show
that a translation remained cached. The test checks data correctness and reports scheduling coverage
separately. It does not measure cross-vCPU eviction, test 16-bit tags or exercise the EL0 dispatcher.

**Interpretation.** [Arm permits private translations](https://developer.arm.com/-/media/Arm%20Developer%20Community/PDF/Learn%20the%20Architecture/LearnTheArchitecture-MemoryManagement-101811_0100_00_en.pdf#page=16).
Apple documents [vCPU thread ownership](https://developer.apple.com/documentation/hypervisor/vcpu-management).
We found no explicit Apple promise about private ASID reuse across migration or TLB residency.
EL2 can [broaden invalidation scope](https://support.arm.com/documentation/ddi0601/2026-03/AArch64-Registers/HCR-EL2--Hypervisor-Configuration-Register)
even for a local instruction. Correct reads are compatible with frequent eviction.

### Peer invalidation on HVF

**Experiment, December 21, 2026, same OS and debug case.** Two vCPUs use ASID 7 in one VM.
The reader warms a dependent chain of 128 upper-half 4 KiB pages. The peer performs one operation
between barriers, then signals completion. The reader times two consecutive traversals with
`CNTVCT_EL0`. The handshake stays in the guest. The six operations are interleaved, with 1,024
samples each. Separate VMs run the same experiment with tagged and Arm-global data leaves.

| M4 mini, peer operation | Tagged first pass, median ticks | Arm-global first pass, median ticks |
| --- | ---: | ---: |
| Barriers only | 2 | 2 |
| `ASIDE1` 7 | 48 | 2 |
| `ASIDE1` 8 | 2 | 2 |
| `ASIDE1IS` 7 | 48 | 2 |
| `ASIDE1IS` 8 | 2 | 2 |
| `VMALLE1IS` | 47 | 47 |

Every second pass took a median of two ticks at 24 MHz. The extra 46 ticks (1.92 µs) measure
the reader's refill penalty for this chain alone. The sender's instruction cost is outside the interval.

On the M2 Max the tagged first-pass medians in the same order were 3, 71, 3, 71, 3, 71 ticks.
An independent repeat gave 3, 69, 3, 69, 3, 69. Arm-global medians were three except for
`VMALLE1IS` (73 and 71). Every second pass had a median of three ticks at 24 MHz.

**Implication.** Budget for matching-tag peer eviction even with the local instruction form.
The effect matches explicit broadcast. These fixed-mapping timings neither identify the TLB level
or EL2 mechanism nor establish a shootdown guarantee. Use the required synchronization and
invalidation scope for correctness. The case checks completion and reports timing without a speed threshold.

### Same-core vCPU handoffs on HVF

**Experiment, December 21, 2026, same OS and debug case.** No measurable warm handoff, even
when both vCPUs used ASID 7 and the very same Arm tables. The returning vCPU also paid close
to the cold cost after the other guest ran, including when the other guest used ASID 8.

Each trial starts with `VMALLE1IS` on A, followed by two timed passes over the same 128-page
chain. A exits to its host thread, which hands off to B's thread. In alternating trials B either
immediately hands back control or enters the guest for two timed passes first. A then reenters
and times two passes. Both vCPUs keep fixed TTBRs and ASIDs, with `CnP = 0`. There is no guest
TLBI between priming and return. Private tables map the chain identically. The shared control
points both vCPUs at the same root pair. Each row uses a fresh VM.

| M4 mini, median ticks at 24 MHz | A cold | A returns after host only | B first pass | A returns after B | A → B → A samples |
| --- | ---: | ---: | ---: | ---: | ---: |
| Private roots, tags 7 / 7 | 69 | 9 | 69 | 68 | 8,184 |
| Private roots, tags 7 / 8 | 69 | 9 | 68 | 68 | 8,185 |
| Shared roots, tags 7 / 7 | 70 | 9 | 69 | 69 | 8,184 |
| Shared roots, tags 7 / 8 | 69 | 9 | 68 | 68 | 8,184 |

All second passes had a median of three ticks. The cold column uses the A → B → A trials.
Each path attempted 8,192 trials per row. Only trials with the same host CPU number sampled
before and after every guest entry count. This cannot prove continuous placement or identify
which caches HVF preserves. Check the sample counts in the log even if the case passes.

On the M2 Max, median first passes were 89 ticks cold, 9–10 after a host-only handoff,
89–90 on B and 90–91 on A's return. An independent M2 Max run gave 89–90, 9–10, 89–91
and 89–92 respectively, with at least 7,774 qualifying trials per path in every row.

#### CnP on shared roots

**December 21 follow-up, same OS and debug case.** HVF exposes `FEAT_TTCNP` on both Macs.
[HVF's feature register](https://developer.apple.com/documentation/Hypervisor/hv_feature_reg_t)
and both guests' EL1 reads of [`ID_AA64MMFR2_EL1`](https://support.arm.com/documentation/111107/2026-06/AArch64-Registers/ID-AA64MMFR2-EL1--AArch64-Memory-Model-Feature-Register-2?lang=en)
agreed on `0x1001001100001011` (M2 Max) and `0x1001001102001011` (M4 mini). Bits 3–0 were
1. With ASID 7 both vCPUs read back `TTBR0_EL1 = 0x0007000000440001` and
`TTBR1_EL1 = 0x0000000000444001`. The controls read back bit 0 clear. The probe only
requests CnP with physically shared roots and skips those variants if unsupported.

| M4 mini, median ticks | ASIDs | A cold | A after host only | B first | A after B | A → B → A samples |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| CnP off | 7 / 7 | 69 | 9 | 69 | 69 | 8,188 |
| CnP on | 7 / 7 | 69 | 9 | 69 | 69 | 8,186 |
| CnP off | 7 / 8 | 70 | 8 | 69 | 69 | 8,187 |
| CnP on | 7 / 8 | 69 | 9 | 68 | 69 | 8,186 |

Every second pass had a median of three ticks. In the separate concurrent test with shared
roots, a peer's `ASIDE1` 7 cost the reader 47 ticks on its first pass with CnP off and 48
with CnP on. Barriers alone and `ASIDE1` 8 took two ticks in both runs.

On the M2 Max with both tags 7, B's first pass matched the cold median of 89 ticks with
CnP off and on. The independent repeat saw 74 ticks for all three. In the concurrent test
matching-tag medians were 73 and 71 ticks (repeat 75 and 76), versus three for the other tag.

CnP gave no measurable warm handoff and the peer penalty remained. [Arm's CnP rules](https://support.arm.com/documentation/ddi0601/2024-03/AArch64-Registers/TTBR1-EL1--Translation-Table-Base-Register-1--EL1-)
permit sharing under specific conditions. Sharing combined translations across processing
elements requires CnP at both stages. This test controls only stage 1 and cannot identify
HVF's stage-2 configuration or how it handles vCPU switches. Keep CnP clear on natemu's
private shadows, which can differ across vCPUs even for identical guest CR3s.

**What the public evidence adds.** An independent [M1 register dump](https://gist.github.com/ryo/f533af313ac9dfd971f682b7ae951d63)
also reports the feature. Apple's [vCPU configuration query](https://developer.apple.com/documentation/Hypervisor/hv_feature_reg_t)
describes guest capabilities. We found no Apple guarantee of TLB residency across vCPU changes.
The two-stage sharing rule across physical cores does not explain a sequential handoff on one
core by itself. For comparison, Linux KVM both [sets stage-2 CnP when supported](https://codebrowser.dev/linux/linux/arch/arm64/include/asm/kvm_mmu.h.html#308)
and [invalidates local state on a change of vCPU](https://codebrowser.dev/linux/linux/arch/arm64/kvm/arm.c.html#610)
within the same VM on the same physical CPU. Such a policy would fit these timings. The separate
peer invalidation experiment is consistent with forced broadcast. Neither observation establishes
which mechanisms HVF uses.

**Allocation consequence.** Sharing a tag per address space could conserve tag numbers and
confine ASID-specific collateral eviction to that space if unrelated contexts never use its
live tag. It still evicts peers on local maintenance. Disjoint tags avoided that interference
in the concurrent test. Neither scheme kept the chain warm across a same-core guest handoff.
The handoff experiment does not measure an in-guest CR3 switch within one vCPU.

**Prototype choice.** Keep the existing per-vCPU slot LRU. With eight vCPUs and eight slots,
[the boot-compatible encoding](../design/memory.md#pcid-and-invpcid-on-arm-asids) uses 192 disjoint tags and needs no shared allocator.
Compare overlapping tags under capacity pressure. Use the same allocator for both CR3 modes
with the [different reuse rules](../../crates/runtime/src/execution.rs#L5046) above. Retaining
hardware translations requires stable tables and invalidating affected inactive tags too.

**Globals in both modes.** Ordinary CR3 loads can keep effective x86 globals (`CR4.PGE && G`,
[Intel SDM vol. 3, §4.10.4](https://cdrdv2-public.intel.com/812391/325384-sdm-vol-3abcd.pdf#page=156)).
Keep the [shared upper-half supervisor shadows](../../crates/abi/src/shadow.rs#L987) where valid.
Their [Arm leaves carry nG](../../crates/abi/src/shadow.rs#L564), so ASID invalidation can still
cost a hardware walk. [ASID invalidation spares global final translations](https://support.arm.com/documentation/ddi0601/2024-06/AArch64-Instructions/TLBI-ASIDE1IS--TLB-Invalidate-by-ASID--EL1--Inner-Shareable),
but clearing nG would bypass the [privilege separation](../../crates/abi/src/shadow.rs#L188)
between supervisor and user roots. Both run generated code at EL0. A retained hardware translation
must stay scoped to its class and be invalidated on relevant changes, including an `INVLPG`
covering that global page or an `INVPCID` type 2.

## Disjoint ASID prototype

**Experiment on the Mac mini M4, December 21, 2026.** Prototype on `a40927b9`, macOS 26.6.2
(25G83), one vCPU, eight slots. The [implementation](../design/memory.md#pcid-and-invpcid-on-arm-asids)
keeps the default unchanged. Stock uses the default. Retain enables `debug.pcid.retain_asids`.
The original experiment included a third control in the same executable. Forced used the
same dedicated roots and tags as retain and invalidated the incoming triple even on a hit.
Compare forced with retain to isolate retention, then compare retain with stock for the net
effect. The temporary control has since been removed. To reproduce it, set `let flush = true;`
in [`finish_switch`](../../crates/runtime/src/tables.rs#L56) and repeat the retention cases.
Run the stock and retention cases with

```sh
tools/natemu-test run --tier debug tests/system -k cr3-asid --keep-outputs
tools/natemu-test run --tier debug tests/bench -k 'asid-switch or asid-profile' --keep-outputs
```

### Stable roots

The [CPL0 loop](../../tests/system/run_pcid.py) alternates two x86 roots with different
mappings via MOV CR3. Each switch includes the first traversal of a dependent chain of
4 KiB pages. The zero-page case omits the traversal. Guest RDTSC at 1 GHz measures five
batches of 4,096 pairs after 256 warmup pairs. Both roots' checksums passed in all modes.
Including warmup, each mode had 41,470 slot restores with PCID and 41,471 without it.
Shadow installs matched across modes at 1, 33 and 257 for the three chain lengths.

| Median ns per switch including reads | Pages | Stock | Forced | Retain | Time saved vs forced |
| --- | ---: | ---: | ---: | ---: | ---: |
| PCID NOFLUSH | 0 | 1,538 | 1,274 | 518 | 59% |
| PCID NOFLUSH | 16 | 1,834 | 1,593 | 561 | 65% |
| PCID NOFLUSH | 128 | 3,578 | 3,203 | 807 | 75% |
| Plain CR3, validated | 0 | 1,711 | 1,359 | 561 | 59% |
| Plain CR3, validated | 16 | 2,114 | 1,705 | 650 | 62% |
| Plain CR3, validated | 128 | 4,385 | 3,970 | 1,204 | 70% |

At 128 pages, retention saved about 2.40 µs with PCID and 2.77 µs without. The decrease in
the `tlb` bucket divided by all 41,472 switches was only 0.34 and 0.35 µs respectively.
That bucket includes setup, warmup and software work. The end-to-end difference captures
the cost of subsequent accesses too. These timings cannot identify exact hardware miss counts.

### Linux process rings

Debian Linux 6.12.107, `pti=off`, with PCID or explicit `nopcid`. Each cell is the mean
of four runs across two boots per configuration, 65,536 pipe hops per run. These are
unprofiled times. Two threads in one process serve as the no-address-space-switch control.

| µs per hop | PCID stock | PCID forced | PCID retain | Plain stock | Plain forced | Plain retain |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 2 threads | 3.87 | 3.75 | 3.69 | 3.52 | 3.83 | 3.67 |
| 2 processes | 7.15 | 7.27 | 4.93 | 7.06 | 7.28 | 5.05 |
| 4 processes | 7.49 | 8.46 | 6.64 | 7.67 | 8.63 | 6.98 |
| 8 processes | 11.53 | 13.22 | 13.03 | 7.52 | 8.68 | 7.98 |
| 16 processes | 11.42 | 12.91 | 12.94 | 14.57 | 16.14 | 16.11 |
| 64 processes | 11.25 | 12.75 | 12.66 | 14.44 | 15.99 | 16.10 |

Two-process retention beat stock in every sample. With PCID the ranges were 4.72–5.29 vs
6.72–7.39 µs, without it 4.73–5.51 vs 6.87–7.48 µs. At eight processes the plain ranges
overlap. At 16 and 64 processes both prototype modes consistently lost to stock. The
forced arm already pays that penalty. The comparison cannot apportion it among root
switches, invalidations and working-set effects.

Separate `asid-profile` runs sampled slot counters at each workload boundary. Both repeats
showed the same distinction.

- With PCID, two and four processes used NOFLUSH. At eight, there were 65,536 flushing
  loads, 65,536 emptied slots and **zero evictions**. Linux 6.12 uses
  [six dynamic ASIDs per CPU](https://github.com/torvalds/linux/blob/v6.12/arch/x86/include/asm/tlbflush.h#L61)
  and [requests a flush when recycling one](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/tlb.c#L201).
  More hardware tags cannot turn those loads into NOFLUSH hits.
- With `nopcid`, eight processes had over 65,500 validated restores. At 16 and 64,
  each run had **65,536 LRU evictions**. The software capacity matters here.

### Where the M4 slowdown occurs

**Follow-up experiment on the same M4.** The two `asid-profile` cases were run with retention
off and on, emitting slot counters in both builds. Temporary probes counted switches with
listed upper leaves, page invalidations in the shared supervisor half and changes of root.
The means below use two loops per boot. Profiling adds overhead. Compare columns within
this experiment only.

| µs per hop | Stock TLB handler | Retain TLB handler | Stock guest | Retain guest |
| --- | ---: | ---: | ---: | ---: |
| PCID, 8 processes | 0.95 | 0.81 | 5.24 | 6.72 |
| Plain, 16 processes | 3.48 | 3.28 | 5.28 | 6.96 |

Neither workload removed listed upper leaves or invalidated individual shared supervisor
pages. Both paths took about five shadow faults per hop. The extra time accumulated in
guest execution after the switch. Even plain CR3 at eight processes, with validated hits,
spent 1.20 µs more there while saving 0.68 µs inside the handler. In separate unprofiled
`asid-switch-*-retain` runs, also flushing the outgoing triple immediately after each
cold root change left the slowdown in place.

**Tag controls.** Temporary builds of the same one-vCPU cases decoded the software slot
from the physical root offset so it could be varied independently of the ASID. Keep eight
software slots and the same dedicated roots, flush the incoming triple unconditionally
and write TTBR0 on every switch. Alternating between two triples performed much like
selecting the slot's triple. A separate fixed-triple experiment stopped on a repeated
guest fault during one plain boot. Exclude that variant even though its repeat completed.

To avoid reusing an active tag across a root change, a second pair first invalidated an
unused triple, loaded the destination root under it, then invalidated and selected the
final triple. Fixed and alternating final triples performed similarly with this sequence.
Adding the intermediate switch to cold loads in the actual eight-slot policy still took
13.29 µs per hop with PCID at eight processes and 16.44 µs without PCID at 16 processes.
Using consecutive triple indices in the retention prototype instead of spacing them by
eight took 12.82 and 16.15 µs respectively (two loops per variant). None of the
diagnostic variants is a production path. These runs
locate the loss in resumed execution but cannot distinguish hardware TLB misses from
other processor effects.

**Allocator alternatives.** Allocating fresh ASIDs by generation could defer invalidations
until safe recycling. It cannot recover discarded shadows or increase hardware TLB capacity.
A separate slot for transient roots could protect frequently reused roots from eviction
at the cost of one fewer permanent binding. [Test mixed workloads](#what-to-try-next)
before reserving that slot or adding a second replacement policy.

### Capping hardware ASIDs independently of software slots

**M4 mini experiment, December 21, 2026, temporary build on `a40927b9`.** Keep eight software
slots per vCPU. Allow two, four or eight hardware triples per vCPU. Each triple covers
supervisor, user and compat. A second local LRU binds triples to software slots. On a
binding miss, flush the least recently used inactive triple before loading the new roots.
Losing the hardware binding leaves the software slot intact. Decode the current slot
from the physical root offset. For ten owners use triple index `i = vcpu + 10 * bank`
with tags `2*i+2`, `2*i+3` and `162+i`. All 240 tags fit in eight bits. Stock uses the
ordinary shared-root switching path and one flushed triple per owner. The extra allocator
and ten-owner layout were confined to the experiment.

**Concurrent test.** In a variant of the debug `cr3-timing` case every vCPU starts each
batch at a barrier, cycles through the indicated number of roots using PCID NOFLUSH,
and follows a dependent chain of 4 KiB pages after every switch. Every root maps the same
virtual addresses to different physical frames. Each vCPU reads its own offsets. The
128-page variant overlaps physical frames between roots to fit the fixture. Check the
sum of chain ends and each vCPU's software restores or evictions. After one warm-up batch,
take the slowest vCPU per batch and report the median of five batches of 4,096 switches.

| µs per switch including reads | Roots per vCPU | Pages per root | Stock | Cap 2 | Cap 4 | Cap 8 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 vCPU | 8 | 128 | 4.30 | 4.34 | 3.98 | 1.91 |
| 8 vCPUs | 8 | 128 | 7.93 | 6.91 | 6.94 | 3.48 |
| 10 vCPUs | 8 | 16 | 4.08 | 3.50 | 3.54 | 1.76 |
| 10 vCPUs | 2 | 128 | 10.45 | 2.42 | 2.48 | 2.46 |
| 10 vCPUs | 4 | 128 | 10.81 | 8.23 | 2.79 | 2.82 |
| 10 vCPUs | 8 | 128 | 9.87 | 8.33 | 8.35 | 3.74 |
| 10 vCPUs | 16 | 128 | 97.45 | 100.47 | 97.00 | 96.58 |

The threshold tracked roots per vCPU. Once the ring exceeded the hardware cap, it
recycled a triple on each switch. At 16 roots every vCPU also evicted software slots.
The slowest-worker times include scheduling and core differences. They cannot establish
aggregate throughput, physical TLB occupancy or the absence of contention.

**Linux check.** Run the same debug `asid-switch` pipe cases with each hardware budget,
PTI off, two timed loops in one boot per cell. Workers pass one token between processes.
The ten-vCPU configuration allows scheduling across CPUs and does not saturate them.

| µs per hop | Processes | Stock | Cap 2 | Cap 4 | Cap 8 |
| --- | ---: | ---: | ---: | ---: | ---: |
| 1 vCPU, PCID | 4 | 7.31 | 8.31 | 6.51 | 6.61 |
| 1 vCPU, PCID | 8 | 11.98 | 13.19 | 13.27 | 13.42 |
| 1 vCPU, plain | 8 | 7.89 | 8.84 | 8.67 | 8.04 |
| 1 vCPU, plain | 16 | 14.60 | 16.19 | 16.21 | 16.28 |
| 10 vCPUs, PCID | 4 | 15.97 | 16.03 | 16.16 | 15.46 |
| 10 vCPUs, PCID | 8 | 17.31 | 17.54 | 18.16 | 17.88 |
| 10 vCPUs, PCID | 16 | 19.38 | 19.39 | 19.58 | 19.22 |

No smaller cap consistently improved the ten-vCPU results. At one vCPU it cost reusable
hits and left the churn regression in place. Keep one triple per software slot when
the tag numbers fit. Use a smaller hardware LRU if the namespace requires it. This
experiment did not change the supported vCPU count of the working prototype.

### M2 Max ASID cap check

**Reference experiment, December 21, 2026.** Repeated the 128-page `cr3-timing` sweep
above with the same temporary build on `a40927b9`. This M2 Max has eight performance
cores and four efficiency cores. The M4 mini has four performance cores and six
efficiency cores. We let macOS schedule the vCPUs. The experimental tag layout stops
at ten vCPUs.

| µs per switch including reads | Roots per vCPU | Stock | Cap 2 | Cap 4 | Cap 8 |
| --- | ---: | ---: | ---: | ---: | ---: |
| 1 vCPU | 8 | 6.18 | 5.33 | 5.35 | 2.51 |
| 8 vCPUs | 2 | 9.71 | 1.66 | 1.65 | 1.66 |
| 10 vCPUs | 2 | 10.80 | 2.26 | 2.24 | 2.34 |
| 8 vCPUs | 4 | 9.98 | 8.53 | 2.23 | 2.28 |
| 10 vCPUs | 4 | 11.52 | 9.81 | 2.85 | 2.66 |
| 8 vCPUs | 8 | 9.85 | 7.89 | 8.19 | 2.72 |
| 10 vCPUs | 8 | 11.44 | 9.69 | 9.86 | 3.53 |
| 10 vCPUs | 16 | 114.79 | 114.88 | 115.04 | 114.17 |

With eight roots and cap 8, the slowest worker took 30% longer at ten vCPUs than
at eight. Even with just two roots and cap 2 the increase was 36%. The slowdown
therefore also appears with few live tags. The test cannot separate core placement
from TLB or other shared resource contention. At ten vCPUs and eight roots, cutting
the cap from eight to four nearly tripled the time per switch.

**Which workers slowed down?** For eight roots and cap 8, sort the recorded
`percpu` times in each batch from fastest to slowest, then take the median at
each rank across the five batches. The eighth-fastest worker went from 2.72 µs
with eight vCPUs to 3.02 µs with ten. At ten vCPUs the ninth and tenth took
3.48 and 3.53 µs. The sixth took 2.68 µs at both concurrency levels. Most of the
slowdown was concentrated in the slowest workers. Their identities changed
between batches. This fits a mix of core speeds or scheduling delays, but the
experiment did not record which physical cores executed the guest.

The Linux `asid-switch` check used PTI off and averaged two loops of 65,536 pipe
hops in one boot per cell. A dash means the configuration was omitted.

| µs per hop | Processes | Stock | Cap 2 | Cap 8 |
| --- | ---: | ---: | ---: | ---: |
| 1 vCPU, PCID | 2 | 8.93 | 5.55 | 5.78 |
| 1 vCPU, PCID | 4 | 9.54 | 10.06 | 8.11 |
| 1 vCPU, PCID | 8 | 14.97 | 16.11 | 16.00 |
| 1 vCPU, plain | 2 | 9.56 | — | 6.13 |
| 1 vCPU, plain | 8 | 9.58 | — | 10.08 |
| 1 vCPU, plain | 16 | 19.09 | — | 21.49 |
| 10 vCPUs, PCID | 4 | 23.99 | 24.59 | 25.23 |
| 10 vCPUs, PCID | 8 | 26.16 | 25.77 | 26.03 |
| 10 vCPUs, PCID | 16 | 30.43 | 28.63 | 29.07 |

Retention helped the two-process case on one vCPU with and without PCID. Reducing
the cap to two left the eight-process PCID regression in place. With ten vCPUs
and eight processes the ranges for all three configurations overlapped. One token
circulates in this test, so it cannot establish throughput under full CPU load.

### Linux with PTI enabled

**M4 mini experiment, December 21, 2026.** Same guest, one vCPU, eight slots, prototype on
`a40927b9` with the boolean setting. Repeat the debug `asid-switch` suite above with
`--pti` added to each `switch_report.py` invocation. The guest confirmed PTI on and
confirmed PCID disabled in the plain runs. Each cell averages four unprofiled loops
across two boots (32,768 calls or 16,384 pipe hops per loop).

| µs per call or hop | PCID stock | PCID retain | Plain stock | Plain retain |
| --- | ---: | ---: | ---: | ---: |
| `getpid` | 9.50 | 8.27 | 9.62 | 8.81 |
| Pipe, 1 task | 32.29 | 30.04 | 33.65 | 31.84 |
| 2 threads | 45.86 | 43.33 | 45.82 | 44.22 |
| 2 processes | 54.93 | 54.43 | 55.85 | 54.35 |
| 4 processes | 63.83 | 63.42 | 65.17 | 64.32 |
| 8 processes | 82.95 | 82.86 | 89.36 | 90.35 |
| 16 processes | 83.52 | 83.28 | 89.75 | 90.27 |
| 64 processes | 86.13 | 85.93 | 92.19 | 93.01 |

The process-ring ranges overlap between stock and retention in every row. With PCID,
`getpid` took 9.01–10.00 µs stock and 8.01–8.44 µs with retention. The cost of PTI
itself is still large. The earlier PTI-off stock run measured 0.44 µs per call.

The [Linux entry code](https://github.com/torvalds/linux/blob/v6.12/arch/x86/entry/calling.h#L151-L195)
normally uses NOFLUSH on entry with PCID, and checks for a pending flush on return.
The [PTI design](https://docs.kernel.org/6.12/arch/x86/pti.html) separates user and kernel
roots. In the `asid-profile` loops each process hop averaged about five CR3 writes.
Two and four processes requested zero flushing loads with PCID. At eight, 32,768
of roughly 82,000 loads requested a flush and about 32,750 slots were evicted per loop.
Those are separate counters. With PCID disabled, every load had flushing semantics,
yet at eight processes about 49,300 loads restored validated slots per loop.

In a separate repeat with the upper-leaf probe, the first PCID `getpid` loop restored
all 65,592 slots and requested zero flushes. On 65,567 switches
[`finish_switch`](../../crates/runtime/src/tables.rs#L56) invalidated all eight supervisor
tags because the shared upper root lost non-global mappings. About ten shadow handler
entries per syscall remained. Avoiding these invalidations needs a way to keep or
validate the affected upper mappings separately for each root.

### What the Windows captures suggest

The [Windows 10 traces](windows-performance.md#desktop-cpu-cost) on the M2 Max showed PCID
off and no evidence of KVA Shadow switches on ordinary syscalls. This differs from
[Microsoft's documented KVA Shadow design](https://www.microsoft.com/en-us/msrc/blog/2018/03/kva-shadow-mitigating-meltdown-on-windows/),
which can preserve two PCIDs across user/kernel transitions and flush them on process changes.
In the [185-second capture](#1-whole-boot-resident-buckets-and-cr3slot-counters), Windows
issued 2.90 million CR3 loads across eight vCPUs. Natemu kept or restored a validated
slot on 93.2% of them. Neither figure measures hardware TLB residency. A separate drag
removed 895,000 non-global supervisor mappings in 118,000 loads. Several mappings can
be removed in one switch.

**Synthetic experiment, M4 mini, December 21, same prototype.** To isolate this cost, repeat
`cr3-asid-stock` and `cr3-asid-retain` using the plain CR3 loop above with PGE enabled.
Point each root's PML4[511] at its private chain instead of PML4[1], use supervisor
non-global leaves (`0x63`) and start the chain at `HIGH`. The roots map the same VAs to
different frames. Both checksums passed. Pooled median over two runs of five batches
each, including dependent reads, one vCPU.

| Non-global upper pages per switch | Stock µs | Retain µs |
| ---: | ---: | ---: |
| 0 | 1.72 | 0.56 |
| 1 | 2.00 | 1.72 |
| 8 | 4.05 | 3.76 |
| 16 | 6.52 | 6.09 |
| 64 | 21.13 | 21.35 |

Each run restored 41,471 slots. Each upper page still needed a shadow install on all
41,472 switches. The first such page triggers invalidation of the supervisor tags across
slots. More pages add refill work to both builds. At 64 pages the ranges overlap.
This isolates a mechanism. Windows mixes scheduler, idle and Registry switches with
variable working sets and remote invalidations. No Windows application A/B was run.

## First writes and generations

**Reviewed against `a40927b9`. Deferred pending two correctness issues and a cost comparison.**
Can a vCPU skip a [top-down comparison](../../crates/abi/src/root_cache.rs#L398)
when returning to an unchanged root with PCID disabled? Keep the existing validator as the fallback and reference.
Leave PCID, global mappings, invalidation semantics, Arm ASIDs and code generation checks unchanged.

**Why watch active roots too?** A guest can remap a non-global page under A, switch to B without
`INVLPG`, then load A with a flushing write. The new mapping must be effective. Protecting A only after
the switch misses that edit. A shootdown can also omit a vCPU on which A is merely cached. Guest
invalidations remain mandatory inputs to natemu, but cannot serve as a complete write log.
See [Intel SDM vol. 3, §§4.10.4–5](https://cdrdv2-public.intel.com/812391/325384-sdm-vol-3abcd.pdf#page=156).

### Proposed protocol

1. Give each retained physical root a VM-wide generation and a lifetime identifier. Each vCPU slot
   remembers the pair it last validated independently. Track dependencies by guest physical page-table
   frame at every level, including aliases, shared subtrees, fetch walks and fault-around. One frame
   can affect several roots. A bounded reverse index must cover every subscriber or disable the shortcut.
2. Protect stable table frames across both active and inactive periods. Before accepting a clean snapshot,
   interlock with new writable installs, revoke existing writable aliases across vCPUs, complete required
   TLB invalidations and wait for acknowledgements. Then validate the recorded entries. Publish clean
   only if no concurrent writer or dependency change escaped the snapshot. An atomic increment alone
   cannot revoke a writable mapping. See the existing [writer handshake](../../crates/runtime/src/execution.rs#L4648).
3. Before allowing a first write, mark the frame dirty and advance every dependent root's generation.
   Restore write access only where guest permissions and code protection allow it. Subsequent stores
   through that writable mapping run normally. Other aliases can fault separately. A root stays suspect
   while any dependency is writable. One vCPU's validation cannot certify another vCPU's saved state.
4. At [every non-PCID CR3 load](../../crates/runtime/src/execution.rs#L5051), including same-root reloads, skip
   entry comparisons only for a valid slot with matching controls, lifetime and generation, complete
   clean coverage and no mixed records. Serialize this decision with writers and retain required ordering.
   A new dependency must be covered before use or force revalidation. On uncertainty,
   run today's full comparison or discard the slot. Reprotect stable frames after a burst. Leave hot
   writers on the fallback. Selective validation of dirty paths is a separate optimization.

### Independent review

The reviewer found two blockers to implementing the shortcut. Both concern the proposed path.

- **Keep waits outside the switch.** [`load_cr3`](../../crates/runtime/src/execution.rs#L5066) changes
  guest CR3 before switching the shadow slot. A [writer wait](../../crates/runtime/src/execution.rs#L4674)
  can service a [Hyper-V flush](../../crates/runtime/src/execution.rs#L4914) that labels the outgoing slot
  using the incoming CR3. Rearm only when the slot and guest CR3 agree. Restart if the slot or epoch
  changes. Force a pending peer reset and global flush at this boundary and verify both root labels and data.
- **Cover direct resident writes.** [SynIC timer delivery](../../crates/runtime/src/execution/hv.rs#L128)
  and [VP assist](../../crates/runtime/src/execution/hv.rs#L263) write guest-selected physical frames
  without using guest shadows. Track those stores or exclude the frames across configuration changes,
  then test each output aliasing a peer's retained table. Preserve the existing
  [host I/O reset protocol](../../crates/abi/src/execution.rs#L1688). Its table bitmap records reads.
  It cannot establish an unchanged generation.

**Proof still needed.** Define the ordering for registration, in-flight writes, concurrent rearming and
slot eviction. Cover resident stores, descriptor updates, DMA, walker A/D updates, recursive aliases,
frame reuse and generation wrap. Preserve the validator's rules for cleared A/D bits, large pages and
mixed walks. A slot that lost coverage must never regain it merely by copying the current generation.
The current [writable removal path](../../crates/runtime/src/cache.rs#L6781) can discard a waiting slot
or reset all shadows on reverse-map overflow. Count subsequent refills against any savings.

**Cheaper alternative from review.** Keep every comparison. Inspect optimized code for the
[`guest_ram().load64` loop](../../crates/runtime/src/execution/root_cache.rs#L88). If repeated work
remains, build the RAM view once and reuse a checked 4 KiB frame base for consecutive entries in the
same frame. Keep [aligned atomic loads and bounds checks](../../crates/abi/src/guest_memory.rs#L75),
level barriers, A/D folding and mixed-entry rejection. Measure locality and scan time by level.
If further savings justify tracking, measure the fraction of scan time spent on roots with **no**
possible writable aliases in the [writer masks](../../crates/runtime/src/cache.rs#L6706). Try protecting
only those frames and declining enrollment on conflict. A zero mask is a screening signal. Registration
must still interlock with new writers and cover direct stores.

### How to decide

The [December 21 Windows diagnostic](#live-cr3-diagnostic-probe-december-21-m2-max-list_max--384)
spent 6.31 of 276.1 busy vCPU-seconds in validation overall, 0.539 of 28.7 during dragging and
0.961 of 19.8 in warm launches. Eliminating it for free would remove at most **2.3%, 1.9% and 4.9%**
of those samples respectively. These are historical CPU shares. First-write cost, dirty-frame frequency,
peer waits and wall-time gains are unmeasured. The [older shadow experiment](shadow-fault-cost.md)
measured an ordinary permission upgrade, a different operation.

Compare with the current implementation and a cheaper validator on the same build base. Count clean
returns, distinct dirty frames, faults per alias, local revocations, remote waits, slot drops and total
validation plus tracking time. Exercise A → B → A without INVLPG, same-root loads, a shared table changed
by a peer with a cached third copy, and racing writers during rearm. Check against full validation under
controlled writes and compare end-to-end results with fixed timer settings. Stop if tracking costs
consume the validation savings or a retained mapping can outlive its validity.

### Where to look for a larger return

**Measure the cost after a flush before ranking ASIDs against shadow retention.** The
[profiler](../../crates/runtime/src/perf.rs#L10) charges elapsed ticks to the current bucket.
After [guest execution resumes](../../crates/runtime/src/execution.rs#L5754), an Arm TLB miss that
finds a valid shadow can stall generated code without an exception. Its cost is inside `guest`.
Resident accesses can likewise pay in other buckets. Even a guest-global data mapping has an
[ASID-tagged Arm leaf](../../crates/abi/src/shadow.rs#L564). Neither `tlb` time nor the number of
software faults bounds this cost.

**Controlled experiment.** The [two-root experiment](#stable-roots) measured this effect.
For a separate single-root control, keep one root and its shadows warm. At identical
resident boundaries compare the same fixed guest work with and without an *extra* local
[three-ASID invalidation](../../crates/runtime/src/tables.rs#L31). Keep required invalidations in both
arms. Vary pages touched and work between boundaries. Measure the full iteration, the maintenance
sequence and the first versus repeated pass separately. Check equal work and unchanged shadow and
dispatcher misses. This measures sensitivity to a cold TLB. It cannot predict how much survives
intervening work in another address space.

**Software refills.** Measure repeat faults on non-global upper-half kernel data after successful
slot restores. [The switch](../../crates/abi/src/shadow.rs#L987) still removes those mappings even on
a hit. The December 21 diagnostic counted 895,000 removals during one drag. Count actual refills on
the current build that match the same root, VA, physical frame and rights before another invalidation.
Separately time residual dispatcher refills after the guard fix. The entire shadow and dispatcher
profiles include unrelated work. Neither is a speedup estimate.

If repeated data faults dominate, try **per-slot upper-half retention** with the existing validator
and fixed ASID policy to isolate the effect. Extend [walk recording](../../crates/runtime/src/execution.rs#L8096)
to the newly retained paths. Check isolation across remaps, changed permissions, recursive mappings
and mixed global subtrees. Charge added validation, memory and evictions to the result. Use the
[A → B → A experiment](windows-performance.md#how-to-test-retention) at the current 416/417 boundary
as well as below it, [non-PCID root cases](../../tests/system/run_pcid.py#L1602) for correctness and
[`guest-switch` with and without PTI](../dev/microbenchmarks.md#context-switches) as controls.

**Visible Windows responsiveness.** Repeat the [frame pacing experiment](windows-performance.md#frame-pacing-and-display-work)
separately. Changing timer resolution moved median frame gaps in one trial. Reducing shadow resets
alone left them near 30 ms. Hold timer settings constant when comparing emulator changes.

---

## Live CR3 diagnostic probe (December 21, M2 Max, `LIST_MAX = 384`)

One 80 s disposable offline Windows 10 clone run (`bdcba347` host + instrumented `perf,profile` runtime with `LIST_MAX = 384`, 8 vCPUs, 8 GiB, AC power, no sleep): boot → desktop settle → cold Explorer → 8 s drag at 100 Hz (`drag1`) → 3 warm Explorer opens (`e2..e4`).

### 1. Inside `load_cr3` / `tlb_load` breakdown (`cntvct` at 24 MHz)

`root_cache::validate_slot` runs in `load_cr3` *before* `perf::enter(TLB)` (so it is charged to `system`, not `tlb`). Measuring the full `load_cr3` + `tlb_load` span shows it takes **4.5%** of whole-run busy time (`12.54 / 276.1 vCPU-s`), **3.4%** in `drag1` (`0.96 / 28.7 vCPU-s`), and **7.9%** during warm Explorer launches (`1.57 / 19.8 vCPU-s`):

| Phase inside `load_cr3` + `tlb_load` | Whole run (2.53M loads) | `drag1` (118k loads) | Warm launches `e2..e4` (181k loads) |
| --- | ---: | ---: | ---: |
| `root_cache::validate_slot` | **6.31 s (50.4%)** · 2.49 µs | **0.539 s (56.0%)** · 4.56 µs | **0.961 s (61.1%)** · 5.31 µs |
| `Space::switch` root copy (`save_current` + `restore`) | **2.11 s (16.8%)** · 0.83 µs | **0.114 s (11.8%)** · 0.96 µs | **0.166 s (10.5%)** · 0.92 µs |
| `ctlb_save` + `ctlb_restore` (211M entries copied) | **1.39 s (11.1%)** · 0.55 µs | **0.118 s (12.3%)** · 1.00 µs | **0.202 s (12.9%)** · 1.11 µs |
| `Tlb::invalidate_all` (`3× tlbi aside1; dsb ish; isb`) | **1.42 s (11.3%)** · 0.56 µs | **0.073 s (7.6%)** · 0.62 µs | **0.104 s (6.6%)** · 0.58 µs |
| `cache::tlb(false)` (L1 clear) | 0.34 s (2.7%) · 0.13 µs | 0.043 s (4.5%) · 0.36 µs | 0.040 s (2.5%) · 0.22 µs |
| `Space::switch` upper-half `LIST` unmap | 0.20 s (1.6%) · 0.08 µs | 0.030 s (3.1%) · 0.25 µs | 0.040 s (2.5%) · 0.22 µs |
| Other / wrapper overhead | 0.77 s (6.2%) | 0.046 s (4.8%) | 0.060 s (3.8%) |
| **Total `load_cr3` + `tlb_load`** | **12.54 s** | **0.962 s** | **1.573 s** |

The `Tlb::invalidate_all` row covers the direct maintenance sequence. Later hardware walks are
[charged wherever they occur](#where-to-look-for-a-larger-return).

### 2. Hyper-V remote TLB flush (`hv.rs`) slot-drop breakdown

Out of **88,529** whole-run `pcid.switch.drop_invpcid` slot drops (vs. `22,580` LRU evictions and `96` full resets):

| `hv.rs::apply_flush` path | Calls (whole run) | Avg pages/call | Slots dropped (share) | `drag1` drops | `e2..e4` drops |
| --- | ---: | ---: | ---: | ---: | ---: |
| `ranges && all_spaces` (`drop_other_slots`) | 133,670 | **5.0** | **85,993 (97.1%)** | 4,577 (avg 15.3 pp) | 6,313 (avg 3.5 pp) |
| `ranges && 1 root inactive` (`drop_nonpcid_root`) | 1,593 | 4.3 | 1,540 (1.7%) | 67 | 81 |
| `ack_ng < req_ng` fallback (`drop_other_slots`) | — | — | 976 (1.1%) | 38 | 96 |
| `space && all_spaces` / `1 root inactive` | 14 | — | 20 (0.02%) | 3 | 4 |
| `space && global` (`tlb(true)`) | 8,617 | — | (full flush) | 96 calls | 10 calls |

On this older build, **97.1% of Hyper-V slot drops** came from `HvCallFlushVirtualAddressList`
with `all_spaces = true`. A request for five pages on average could drop all seven waiting slots.
The non-PCID fix below supersedes this behavior.

Cross-checking the `otherSlotTime` shadow-attribution bucket in the earlier `rootcause` (`LIST_MAX = 64`) and `rootlimit` (`LIST_MAX = 384`) captures gives the direct shadow-refill cost of those non-CR3 slot drops (excluding matching `abort` trap entry/exit and lost `CTLB`/`page_record` refills):

| Capture & window | `shadow` total | `upper` (LIST) | `lower` (CR3) | `fullReset` (CR3) | **`otherSlot` (HV drops)** | `otherFull` (global flush) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `LIST_MAX = 64` · drags | 3.705 s | 0.161 s | 0.116 s | 2.766 s | **0.148 s (4.0% sh / 0.60% busy)** | 0.245 s |
| `LIST_MAX = 64` · 9 launches | 5.288 s | 0.548 s | 0.185 s | 2.588 s | **0.536 s (10.1% sh / 1.16% busy)** | 0.892 s |
| `LIST_MAX = 384` · quiet drags | 1.902 s | 0.637 s | 0.407 s | 0.075 s | **0.287 s (15.1% sh / 1.25% busy)** | 0.277 s |
| `LIST_MAX = 384` · busy `drag2` | 3.358 s | 0.391 s | 0.328 s | 0.015 s | **0.815 s (24.3% sh / 2.12% busy)** | 1.234 s |
| `LIST_MAX = 384` · `e7..e10` | 0.982 s | 0.366 s | 0.181 s | 0.028 s | **0.141 s (14.4% sh / 1.25% busy)** | 0.144 s |

### 3. Upper-half non-global data & code L0 diversity

- **Volume:** `Space::switch` unmapped **5.47M** listed non-global upper-half shadows across the run (**895k** in 8 s `drag1`, **1.22M** in `e2..e4`; `LISTED > 64` occurred **11,169** times, **2,684** in `drag1`, **3,261** in `e2..e4`), and **99%+** of those refilled via `abort_fast` with fault-around disabled. Even at `LIST_MAX = 384`, **96** full resets still occurred.
- **Diverse L0 behavior (proves no single-L0 or always-shared assumption holds):**
  - **Self-maps (`L0 = 493, 262`):** 100% recursive PML4 self-map (`(pml4e & PA_MASK) == cr3_pa`).
  - **Session space (`L0 = 401` on this boot, KASLR-randomized vs. `341` on Dec 20):** both code (`14,967` samples) and data (`181` slow-path samples) had **only 2 distinct `PML4E`s** (Session 0 and Session 1). Across CR3 switches, `48.1%` transitioned to `0` (`Idle`/`Registry`), `46.5%` to a different non-zero value (return from `Idle`/`Registry` or session change), and `5.4%` stayed identical.
  - **Per-process non-global kernel data (`L0 = 328`):** **140 distinct `PML4E`s** across 73,753 switches (`0.0%` identical across switches—distinct per process, *not* shared!).
  - **Global-mostly kernel L0s with occasional non-global leaves (`L0 = 258, 295, 441, 496`):** 1–2 `PML4E`s (`99.9–100%` identical across switches).

---

## Landed quick wins: non-global kernel code & non-PCID slot retention (`win-small-fixes`, December 21)

1. **Unified per-slot `CTLB` for non-global upper-half supervisor code (`21240302`, `9e7202f0`):** Decoupled `GTLB` (`Block::GUARDED_GLOBAL`) from per-slot `CTLB` (`Block::GUARDED`), packing a 1-bit `upper`/supervisor tag at bit 26 of `ctlb_entry` (26-bit frame numbers, 256 GiB cap) and placing non-global supervisor guard stubs into `DL1` (unlisted, surviving `cache::tlb(false)`). Gated non-global supervisor guards on `CR4.PGE != 0` (`WALK_PGE`) and matched link/guard-miss globalness via `guard_walk_compatible`.
2. **Non-PCID (`CR4.PCIDE == 0`) inactive-slot retention (`beaaaa20`, `72b46b3c`, `1c308fee`):** Raised `shadow::LIST_MAX` from 64 to 416, stopped dropping inactive non-PCID slots on Hyper-V range flushes, `INVLPG`/`#PF` (`drop_globals_elsewhere`), and Hyper-V global flushes (`Space::reset_current_and_kept` + `tlb_hv_global`), relying on `root_cache::validate_slot` on next `MOV CR3`.

### Windows 10 M2 Max A/B (experiment, 8 vCPUs, 8 GiB, `perf`-only release builds)

Baseline `beaaaa20` (`LIST_MAX = 416` + Hyper-V `!pcide` range-flush fix) vs. initial `win-ng-kcode` prototype (`513edfe6`, AC) vs. final stacked `win-small-fixes` (`9e7202f0`, battery — counters deterministic, wall timings reference):

| Window & metric | Baseline (`beaaaa20`) | Initial proto (`513edfe6`) | Final stacked (`9e7202f0`) | Stacked vs. baseline |
| --- | ---: | ---: | ---: | ---: |
| `drag1` (8 s @ 100 Hz) — `n_miss` | 8,272,684 | 2,897,178 | **2,865,926** | **-65.4%** |
| `drag1` — `miss + lookup` | 2.86 s (21.3%) | 1.67 s (13.7%) | **1.77 s** | **-38.1%** |
| `drag1` — `tlb` bucket | 0.32 s | 0.32 s | **0.30 s** | **-6.3%** |
| `e2..e4` (3 warm launches) — `n_miss` | 7,911,952 | 5,283,309 | **4,126,220** | **-47.8%** |
| `e2..e4` — `miss + lookup` / `busy` | 2.81 s / 13.26 s | 2.82 s / 15.78 s | **2.19 s / 12.75 s** | **-22.0% / -3.8%** |
| Whole run — `l1_emptied[CR3]` | 21,770,544 | 2,925,170 | **3,035,296** | **-86.1%** |
| Whole run — `tlb` bucket | 9.85 s | 10.02 s | **8.05 s** | **-18.3%** |
| Whole run — `pcid.code.saves` / `overflowed` | 1.18M / 0 | 2.39M / 0 | **1.19M / 0** | +0.9% / **0** |
| Whole run — `drop_global` / `drop_invpcid` | 0 / 0 | 26,500 / 0 | **0 / 0** | **0 / 0** |

### Key findings from the experiment

1. **Unified `CTLB` works cleanly with zero interference:** `pcid_code.overflowed = 0`, `ctlb_conflicts` dropped 62%, and `tlb` time dropped 18.3% once early-boot `CR4.PGE == 0` blocks were excluded; no specialized `STLB` is needed.
2. **Early-boot `CR4.PGE == 0` trap caught by measurement:** In the initial prototype, `ntoskrnl` blocks compiled during early boot while `CR4.PGE == 0` were stamped with `CTLB` stubs, doubling `pcid.code.saves` (`1.18M → 2.39M`) and causing `26,500` `drop_global` drops once `CR4.PGE = 1` turned on (and `+15.5M guard_misses` once `ctlb_fill` rejected `!user && WALK_GLOBAL != 0`). Gating `sup_ng` on `CR4.PGE != 0` (`WALK_PGE`) plus `guard_walk_compatible` eliminated both completely.
3. **Post-fix `drag1` profile (AC proto `12.18 s` busy):** `guest` 59.0% (`7.18 s`), `miss + lookup` 13.7% (`1.67 s`), `shadow + abort` 13.4% (`1.63 s`), `system` 4.5% (`0.55 s`), `link` 3.9% (`0.48 s`), `tlb` 2.6% (`0.32 s`).
4. **Boot `global_flushes` (80,325):** 66,480 occur in a single 2 s early-boot burst (`t = 4..6 s`), vs. ~103/s across 8 vCPUs during `drag1`.
