# Memory: shadow paging, page currency, PCID, mapped and live device memory

How natemu gives the guest its linear address space and keeps translations and code exact against it. What is
described is what the code does at December 22, 2026 (`main` `f43f94df`), live device memory at December 24; where a page and
the code disagreed, the code won. For the translator (blocks, the store, links) see [translation.md](translation.md); for
the 80-bit and SIMD pieces [floating-point.md](floating-point.md).

## Shadow paging

The guest's page tables are never given to the CPU. Each vCPU's resident (EL1 code in the VM) walks the guest's tables in
software and installs what the walk granted as a native Arm stage-1 **shadow** in its own private tables, so the next
access runs with no exit and no walk.

- **Spaces and roots** (`crates/abi/src/shadow.rs`, `crates/runtime/src/tables.rs`). Two spaces per vCPU, one per x86
  privilege class: supervisor (CPL 0-2) and user (CPL 3), each with its own ASID and roots (TTBR0 the lower canonical
  half, TTBR1 the upper; the non-canonical gap is never mapped), plus a compat (32-bit) class. A space shadows only
  what the software walker granted at its privilege. `tables::select` chooses the class and its ASID together.
  A class change switches roots and keeps shadows. The two ISBs protect the root change and `eret` synchronizes
  the final TCR write. Table pages come from a bounded per-vCPU pool outside the vCPU's 2 MiB window. VM-wide
  identical regions (resident text, guest RAM alias, unified code store, global tables, template pool, and firmware
  ROM) are mapped as Arm global (`nG = 0`, `crates/host/src/memory.rs`) so they remain warm in the Arm TLB across
  guest ASID switches, while per-vCPU private mappings stay non-global (`nG = 1`).
- **The abort path.** A guest data access with no shadow aborts from EL0 into the resident (`abort_fast`, backed by
  `Space::install_returning`), which handles plain shadow misses directly from the EL1 gate frame without saving or
  restoring the 800-byte `State`, walking the guest tables for that page, applying the x86 rights (present, U/S, R/W,
  NX, reserved bits, A and D) and installing one shadow leaf, or declining to the full path to upgrade D = 0 writes
  (installed read-only first, then upgraded with break-before-make) or deliver #PF. Shadows are never more permissive
  than the guest tables; a TLB-like staleness (guest edits without INVLPG) is allowed exactly as on hardware.
- **Fault-around** (`crates/abi/src/fault_around.rs`, `crates/runtime/src/execution/fault_around.rs`). At a demand
  install the resident performs a single walk (`valid_table` / `fill_table` with batched clean-writable release under one
  `SeqCst` fence) to install other pages of the faulting page's aligned window (adaptive window sizing via
  `fault_around::Adaptive` in `Control::pc_hints[1]` when default on; `--fault-around` / `debug.memory.fault_around`, 0
  off) inside the same guest leaf table or 2 MiB leaf, for entries that are present, reserved-bit clean and **already
  accessed (A = 1)**; each read-only unless D = 1 and the write is granted. Nothing is written to the guest tables, so A
  and D read back as without the fill (SDM Vol.3 4.10.2.3: a TLB may cache any translation the tables permit).
  Supervisor-space neighbours are never installed writable: a writable fill of the kernel's direct map would turn many
  page-cache frames writable and overflow the writable map (below). Reason in one line: after a CR3 load the guest's
  tables are populated but natemu's shadows are gone, and one abort per 4 KiB page was the largest single cost on a
  desktop.
- **Writable shadows and code.** A vCPU never keeps a writable shadow of a page it holds translations from (so a write
  to translated code is seen). `cache::mark(gpa)` (`crates/runtime/src/cache.rs`) marks a page before its bytes are
  copied for a block and returns the vCPUs that may hold a writable shadow; `execution::mark` makes them drop it (the
  one synchronous shootdown). Only the owning vCPU sets or clears its own bit in `WRITABLE_PAGES` (and its own
  `SPLIT` holding word), so `shadowed_writable` / `shadowed_writable_release` and `cache::holding` skip the atomic
  write when their bit is already 1 (preserving Dekker ordering from the earlier `SeqCst` publication and eliminating
  multi-core MESI ping-pong on shared pages). Each vCPU keeps a bounded reverse map of its writable shadows
  (`crates/abi/src/writers.rs`, 512 Ki entries, probe window 64, tagged by epoch and PCID slot) so `drop_writable`
  removes exactly the shadows of one frame in both spaces; when the map could not record one ("lossy") further inserts
  short-circuit and the vCPU resets all its shadows on the next drop instead. A JIT that writes then runs the same page
  was dominated by those full resets before this existed.
- **Invalidation.** `INVLPG` unmaps only the single 4 KiB leaf entry in both spaces when the enclosing 2 MiB leaf table
  holds no large-page shadows (`tables::unmap_invlpg`), falling back to dropping the 2 MiB region only when large-page
  shadows are present; `#PF` drops the page's shadows in both spaces and any overlapping 2 MiB large-page shadows
  (`execution::page_faulted`, `cache::invlpg`); a CR3 load keeps the kernel's global ones (the supervisor upper half, the
  "kept half") while non-global slot state (data shadows in `SLOT_ROOTS`, saved per-slot code TLB, and slot-scoped
  `page_record` entries) is retained either by `CR4.PCIDE` NOFLUSH loads or, when `CR4.PCIDE = 0`, by top-down guest
  table validation (`root_cache`); paging-control changes (CR0.PG/WP, CR4 paging bits, EFER), MTRR writes, remaps, a
  peer's request, a lossy writable map and pool exhaustion reset everything (`reset_shadows`).
- **Supervisor translations.** [`segments::pages`](../../crates/runtime/src/execution/segments.rs) keeps eight
  direct-mapped entries per vCPU in `Control::system_tlb` (128 bytes). Each caches a 4 KiB linear-to-physical
  mapping for implicit descriptor and TSS reads or CPL 0 interrupt-frame accesses. Every access still reads or
  writes the actual bytes. Only a successful write walk grants writes and establishes the dirty bit. Atomic
  descriptor updates always walk. Crossing a page, pending uncached ordering, and anything outside a full
  write-back RAM page use the walker. Hits retain range checks, the configured speculation barrier, split-lock
  protection and the usual watchpoint and code-write handling. A hit is checked again after waiting because a
  vCPU can service a remote flush during the wait.
  Every CR3 load, including NOFLUSH, discards these entries. They never move into a saved PCID slot. INVLPG,
  #PF and address invalidations discard the whole 2 MiB region to cover slices of a large leaf. Full shadow
  resets, writable-shadow drops, cache resets and PAT writes clear all eight entries. As with shadows, a guest
  changing a mapping must invalidate it before relying on the change. The `pcid-controls` stack case exercises
  descriptor edits, remapping across CR3 and INVPCID, INVLPG before IRET, A/D bits and CR0.WP.
- **IPA arithmetic.** A guest-RAM page's IPA is computed by the resident as a constant offset (`Control::ram_ipa`)
  instead of translating through the alias; a fallback walks with `AT S1E1R` (see `m1`'s `high-ram` check in
  `tests/system`).

## Extended state transfers

`execution/xsave.rs` walks and checks the entire store range before `XSAVE`, `XSAVEOPT`, or `XSAVEC` writes any part
of the image. It stages the upper YMM halves only when requested. The checked stores share the walk's
split-lock hold. `XRSTOR` reads and validates the header first. It reuses that translation if the image fits
in the same guest RAM page and no uncached access or fence is active. Otherwise it walks the selected
ranges separately. Both paths preserve access order and check watchpoints on each range.

## Page currency

A block (a translated stretch of guest code) is **current** when it may run without a fetch walk of its page: its
`checked` epoch is the vCPU's TLB epoch, or it is global and was checked since the last global flush. Every CR3 load
without PCID moves the epoch, so a new process revalidates each block it touches.

- **The page record** (`crates/runtime/src/execution/page_record.rs`, rules in `crates/abi/src/page_study.rs`). A
  per-vCPU record of fetch-walk results keyed by `(slot, linear page, user)` (`GLOBAL_SLOT = 8` for effective global
  leaves) and validated against per-slot epochs (`Control::page_slot_epochs` / `page_global_epoch`). A fetch
  translation, a block revalidation or a placement is answered from the record when a walk of that page in the current
  slot or global epoch already found it, as a TLB entry answers; NOFLUSH CR3 switches preserve valid slot and global
  entries across retained PCID slots, while INVLPG, every #PF, INVPCID 0–3, global flushes, writable drops, and slot
  resets/reuse invalidate the affected records. A hit sets no A bit. Default on
  (`debug.memory.page_currency`: off, on, and check modes that also walk and count or halt on a difference; the check
  modes are for tests). Reason: the same page was walked nine to eleven times per epoch, once per block.
- **#PF and INVLPG touch only current blocks.** Delivering a #PF or an INVLPG finds blocks on the page through the
  frame's chains and cuts those that are current; a block that is not current cannot run without a fetch walk, which
  checks it again. Exactness rests on two invariants: no L1 entry into a block's body and no
  active link names a non-current block (an entry into a guard stub may: the stub checks), and every live current block is on each of its chains (a placement files it, a revalidation relists it). The chains are now the
  unified store's frame and linear chains; `LIN_GLOBAL` heads tag `Control::global_epoch` (low 32 bits, cleared on
  32-bit wrap across global flushes), and `clear_l1`/`gtlb_clear` walk private EL1-only 128-byte dirty-group bitmaps in
  `Control` (`l1_dirty_any`, `l1_dirty`, `gtlb_dirty`) instead of zeroing whole L1/GTLB tables; the original per-block
  flags (`OFF0`/`OFF1`) are retired. In `link-check`
  builds `check_chains` halts when a chain disagrees (built for `arena-full`, `global-dirty` and `flush-stubs` in
  `tests/system`).

## PCID and INVPCID on Arm ASIDs

Linux with PCID tells natemu when a returning address space's translations may still be used (bit 63 of the MOV to
CR3), so natemu keeps them with no check. Landed in three stages (design reasoning and the profile that justified it are
in the history; what follows is the code).

- **Architecture presented.** CPUID PCID and INVPCID advertised (`tools/models/cpu_profile.json`); CR4.PCIDE valid only
  with EFER.LMA = 1 and CR3[11:0] = 0, and any PCIDE change is a global flush; with PCIDE, CR3 bit 63 is the no-flush
  bit (never stored), bits 62:40 reserved, bits 11:0 the PCID (abi `cr3_write`, `cr4_write_ok`). INVPCID types 0-3
  follow the SDM pseudocode order (type 0 does INVLPG's work, 1 and 3 a CR3 load's flush, 2 the global flush). INVPCID in
  the boot-time interpreter (protected mode) is a typed stop: Linux issues it only in 64-bit mode.
- **Shadow slots and adaptive ASID retention** (stage 2; `Space::switch` in `crates/abi/src/shadow.rs`,
  `crates/runtime/src/tables.rs`, `execution::tlb_load`). K slots per vCPU (`debug.pcid.slots`, default 8; 1 is the
  pre-PCID layout), each with its own roots and fixed save area (root save / supervisor-lower page plus saved code TLB)
  drawing table pages from an elastic shared pool (`POOL_LAYOUT`, a per-page `u32` owner/next-link metadata array, and
  `FREE_LIST`, with a test-only per-slot cap via `SUBPOOL_LIMIT`); the kept half is shared by every slot. A load with
  bit 63 and a slot holding the PCID keeps its tables; else the PCID's slot starts empty (or a free or
  least-recently-used one).
  - **Adaptive shared/per-slot ASIDs** (default on for `vcpus <= 10` using 8-bit ASIDs, 25 tags/vCPU in `1..=250`;
    also on for `11..=64` vCPUs using 16-bit ASIDs with `TCR_EL1.AS = 1`, `1..=1601`, when the host vCPU exposes
    `ID_AA64MMFR0_EL1.ASIDBits == 2`): each slot owns dedicated private roots (`BANK_START`) and its own
    supervisor/user/compat ASID triple, alongside one shared triple per vCPU. Under steady slot reuse (kept or
    validated-restored slots), switches stay on per-slot ASIDs without flushing the Arm TLB; under sustained cold
    churn, the vCPU adapts back to the shared-ASID path to avoid tag-thrash regressions.
  - **Classic 3-ASID fallback** (`11..=64` vCPUs on 8-bit-ASID hosts): every switch invalidates the vCPU's three
    ASIDs (`2v + 2`, `2v + 3`, `COMPAT_ASID + v`) after its stores, so waiting slots hold no Arm TLB entries.
- **Every invalidation of a waiting slot drops it whole:** INVPCID 0/1 naming it and 3, every full reset, a writable
  shadow of a frame turned code found in it (the writable map's entries carry slot and epoch; a peer's `DROPS` the
  same), and an INVLPG or #PF of a 2 MiB region where a slot may hold a global translation outside the kept half (a
  per-slot filter, set conservatively, cleared only with the slot's tables). When the elastic shared pool runs out of
  table pages for a non-kept mapping, `Space::reclaim_inactive_for_capacity` first evicts inactive slots in LRU order
  (freeing their tables back to `FREE_LIST` and notifying `writers`, `page_record`, and `root_cache`) and retries once;
  if the mapping still hits capacity (or no inactive slot holds pages, or the test `SUBPOOL_LIMIT` was hit), it falls
  back to `empty_current_for_capacity` to empty the current slot alone and retry once. A full kept half resets
  everything.
- **Per-PCID code TLB** (stage 3a; `cache::ctlb_save` / `ctlb_restore`). The per-slot code TLB (`CTLB`, indexed by the
  bijective XOR hash `ctlb_slot(va) = ((va >> 12) ^ (va >> 27)) & 0x7fff` and holding both lower-half user entries with
  bit 26 clear and non-global upper-half supervisor entries with bit 26 set over 26-bit frame numbers, disjoint by
  privilege class) is saved with the outgoing slot (13 or 49 pages after its root save page)
  and restored with a kept one,
  under three tags: the vCPU's full writer epoch, the slot's writer epoch and `Control::ctlb_gen` (moved by every
  `cache::reset` and `ctlb_clear_all`). When no page generations have bumped globally since the slot was saved,
  `ctlb_restore` skips the per-entry `PAGE_GENS` / `CODE_PAGES` checks; otherwise each restored entry is re-admitted as
  a record is: its frame's code generation unchanged and the frame still marked by this vCPU, so a kill while the slot
  waited leaves it out. Entries filled
  through a global leaf mark the slot's global filter and `Control::ctlb_globals`. On save, a nonempty
  global filter is merged into the outgoing slot. Taking and clearing each live entry in one pass saves a
  slot listed twice only once. The normal TLB clear handles skipped saves and lists still too large after
  compaction.
- **Check mode** (`debug.pcid.check = true`, tests only, free when off): at every load that keeps or restores a slot, each
  guest-RAM shadow and each restored code-TLB entry is compared with a read-only walk of the guest's tables under the
  loaded CR3, and the slot's label must be the loaded PCID; a difference seen twice is stop `pcid_check` (89). It found
  the stage-2 bug in which a load that reset every shadow left the emptied slot labelled with the outgoing PCID (one
  process read another's frames); `Space::reset` now takes the current PCID so the label is correct by construction.
  Small limits for tests: `debug.pcid.list_max`, `debug.pcid.subpool_pages`. Cases: `tests/system` `pcid-*` (and their
  `-check` variants), `tests/io` `io-coverage/pcid-check`, `tests/boot` `boot-startup-pcid-check`.
- **Not built:** user L1 tables per slot (so `l1_emptied.cr3` stays at about 4 M a boot), the `clear` mark and arena
  items carrying their slot (a saved code TLB is refused after any arena rebuild), and a per-slot kept half for PTI
  guests. Effect so far: PCID roughly halves Speedometer's loss to PTI and moves non-PTI cases by about their noise; the
  benchmark page owns the numbers.
- **Validated non-PCID slot retention (`CR4.PCIDE = 0`; `crates/abi/src/root_cache.rs`, `crates/runtime/src/execution/root_cache.rs`).**
  Guests running with `CR4.PCIDE = 0` (including Windows with `RDCL_NO` advertised) reuse the same 8 shadow slots,
  `CTLB` save/restore, and per-slot `page_record` epochs keyed by `(cr3 & PA_MASK) | (1 << 62)` instead of 12-bit
  PCIDs. Every retained walk whose outputs can outlive a CR3 switch (`cpl == 3` or lower-half `va >> 47 == 0` data
  walks/fault-around leaves, and `!global`, user, or lower-half fetch walks) records its traversed `(entry_gpa, value)`
  steps per level (`L4`/`L3`/`L2`/`L1`) via `WalkRecorder`, and `page_record` keeps user (`cpl == 3`) global fetch
  records per-slot (not in `GLOBAL_SLOT`) so another slot cannot fill its `CTLB` without recording the walk; supervisor
  global fetches never enter `CTLB`/`CODE_SAVE` and stay in `GLOBAL_SLOT` across CR3 loads. Non-global
  supervisor upper-half data walks (such as Windows' recursive PML4 self-map) install only into `UPPER_ROOT` (`LIST`)
  which `Space::switch` clears every load, and multi-level/aliased walks validate independently per level. Because every
  lower-half and user entry in an inactive non-PCID slot (including `G = 1` pages such as `KUSER_SHARED_DATA`) is
  covered by `root_cache`, `INVLPG`/`#PF` skip `drop_globals_elsewhere` under `CR4.PCIDE = 0`, and both Hyper-V global
  flushes and architectural `CR4.PGE`-only toggles (`tlb_global_keep_slots` -> `Space::reset_current_and_kept` +
  `page_record::flush_global_and_slot`) clear only the kept supervisor upper half and current slot while preserving
  inactive slots (which validate `CR4_PAGING` including `CR4.PGE` and recorded PTEs top-down on return). `INVLPG` clears `USED | MIXED` on
  matching non-aliased 4 KiB L1 and 2 MiB L2 leaf entries, while `#PF` clears 4 KiB L1 leaves only; active entry edits
  without `INVLPG` latch `MIXED`. L1 entries are grouped by 4 KiB guest PT page (`PtPage`, 512 PTEs with `used`/`mixed`
  bitmaps) allocated from a shared 2,048-page pool across all 8 slots (up to 4 GiB / 1,048,576 L1 entries, reclaiming
  the largest inactive slot on pool exhaustion and batched per 2 MiB region during fault-around). At a CR3 load into an
  existing slot, `validate_slot` issues `dsb ish`, checks paging controls (including `IA32_PAT` and `mtrr_gen`), and
  walks recorded `USED` entries top-down (`L4` through `L1` with `dmb ishld` between levels), folding additional `A/D`
  bits set and rejecting cleared `A/D`, `MIXED`, or modified entries (`pcid-nonpcid-roots*` in `tests/system`). When
  controls and `L4`..`L2` are valid and at most `REPAIR_MAX` (64) non-aliased L1 leaves differ or were mixed,
  `validate_slot` surgically clears only those L1 entries and `tlb_load` unmaps their VAs from data shadows, `CTLB`,
  `DL1`, and `page_record` before resuming EL0 or running `pcid_check_slot`, preserving the rest of the slot. A device's
  write into a recorded entry is found the same way: nothing else reacts to it (`virtio-lifecycle`'s `inactive-root` in
  `tests/io`). Dense 64-entry L1 runs and upper levels compare four entries at a time and inspect a group entry by entry
  only when one differs. It reads them through the guest-RAM alias without a range check: every recorded address was
  read from guest RAM by a walk.

## Mapped device memory

A PCI memory BAR can be backed by host memory that the guest reads and writes natively (no exit per access) and the host
reads and writes directly; the primitive the Bochs display stands on.

- **Backing** (`crates/host/src/pci/memory.rs`, `DeviceMemory`). One POSIX shared-memory object per region (a power of two,
  2 MiB to 256 MiB in total, at most 8 regions: `MAX_MAPPED_REGIONS`, `MAX_MAPPED_BYTES` in `crates/abi/src/execution.rs`),
  unlinked at creation so nothing outlives the process, so a front end can map the same pages through a read-only
  descriptor.
- **Mapping** (`crates/host/src/vm.rs` `mapping_plan`). Each region is mapped into the VM once, at VM creation, at a fixed IPA
  above the RAM backing, and into the resident's tables at a fixed alias VA (`MAPPED_VA`). The guest-physical address the BAR
  decodes at is only a table: a shadow of a BAR page points at the region's fixed IPA, so any BAR placement works and a
  BAR remap is a shootdown of shadows (the one place the resident and the host synchronise on a remap, `mmio.rs`). A BAR
  may sit in either PCI window (devices.md), the 64-bit one above RAM included (32-64 or 64-96 GiB, past the 35 GiB the
  resident's per-page arrays span): its address costs no IPA bits and indexes no per-page array (`cache.rs` `post`
  refuses a page past the span all the same).
- **Classification.** A guest access to such a page is classified in the resident as device memory, not RAM and not
  MMIO; RAM-only completion paths (DMA) must not take it. String instructions (`MOVS`, `STOS`,
  `LODS`, `CMPS`, `SCAS`) execute element by element through unified `execution/strings.rs`, handling RAM, mapped device
  memory, ROM, unassigned reads/writes, and claimed device MMIO (`fexc_mmio.inc` `StringCompletion` records on translated
  sites, including bulk `FexcRepMovs`/`FexcRepStos`, and the compat-32 `FS`/`GS` system transaction). Non-MOV scalar,
  atomic, stack, control, and SSE/AVX instructions reaching a device page without a fast `Completion` record (in both
  64-bit and 32-bit compatibility modes) are decoded once by the host via `iced-x86` (`natemu_abi::mmio::REQUEST_DECODE`,
  cached per-vCPU in `LOOKUP_VA + MMIO_CACHE` keyed by `(bits, rip, bytes)`) and completed in `mmio::emulate_mmio`
  through `mmio::transfer`; the boot-time interpreter (`execution/interpret.rs`) also routes single-page data accesses on
  device pages through `mmio::transfer` while continuing to refuse system-table accesses (`lgdt`, far transfers). Plain
  non-writeback SIMD/FP stores without a scalar completion record (such as `MOVUPS` or `VMOVDQU`) to confirmed
  unassigned/ROM pages, or to currently undecoded PCI memory-window pages (e.g., a framebuffer BAR temporarily disabled
  during guest PCI re-enumeration, classified live via `Direct::page_claim`), are dropped (`mmio::drop_unassigned_store`,
  still honoring `--strict-unassigned` outside the PCI window and mapped-region remap retries).
- **Locked instructions.** Inside 16 bytes they are one Arm atomic, so atomic against the Mac's threads too (`live-lock-4cpu`). An
  operand that crosses 16 bytes, a page, RAM and a region, or two regions takes the VM's split lock, as in RAM (`split_atomic`):
  every other vCPU drops its shadows, and waits before it reaches either page again (`install_mapped`, and each completion's
  `split_wait`). The owner looks the region up after its wait, as a remap may have moved it; an unmap waits for the owner, which
  does not park meanwhile. Two limits. It is atomic for all vCPUs, but not against a Mac thread or the GPU touching the same
  misaligned bytes. And the lock goes by guest-physical page, so it does not hold off a vCPU that reaches the same Mac memory at
  another window offset. In translated code, an operand partly on a page that is neither RAM nor mapped (a hole, a device) still
  stops the VM.
- **Users:** the Bochs display's framebuffer BAR (`crates/host/src/display/`) and natemu's own test function
  (`pci/mapped_testdev.rs`, `[debug] mapped_testdev`).

## Live device memory

Mapped device memory is fixed at launch. A **live window** (`crates/host/src/pci/live.rs`) is a 64-bit memory BAR, a power of two up
to 8 GiB and mostly holes, into which a device thread maps pieces of Mac memory while vCPUs run, and from which it takes them away
again: what 3D needs for GPU memory. A VM has at most one (the bus refuses a second). Users: the test function
(`debug.io.live_testdev`), and the virtio-gpu display's window (4 GiB with `display.acceleration`, or
`debug.display.memory_window_mib`), which 3D fills ([devices.md](devices.md)) and which is empty without it.

- **Memory.** A shared-memory descriptor, our own or another process's (`LiveMemory::from_fd`). An object shorter than the mapping is
  refused, since an access past its end would end the VM; so is a file, which its owner could cut short later.
- **Reserved once.** At launch the VM reserves an IPA pool as large as the window after everything else (`MappingPlan::live`), and
  every resident gets one EL1 alias of the whole pool (`LIVE_VA`, 1 GiB blocks). Afterwards only `hv_vm_map` and `hv_vm_unmap`
  change what is behind them. A window the Mac's IPA size cannot hold is refused at launch. Without a window nothing is reserved.
- **The table** (`cache::LiveRegions` in the global area): up to 4096 mappings by window offset, sorted, read by binary search under
  a sequence word. That is the number of blobs the 3D device allows a guest, which may map them all at once (Mesa keeps many of 4 KiB):
  with fewer places a map would fail that the guest had every right to, and its program with it. The build checks that the table is no smaller. The number
  is not higher because each blob is a descriptor: with 4096, natemu asks for the 10240 that macOS gives a process on a Mac with 8 GB.
  A program that needs more, or several together, gets "out of memory" for the next blob; Mesa 25.0.7 (Debian 13's) can crash on that, the source of newer ones returns the error. It is separate from the region table, whose every change makes each vCPU then in a device exit have all the others drop their shadows, and drop its own. The guest sees
  exactly the length mapped, in 4 KiB pages; in the pool each mapping has 16 KiB pages of its own, so neighbours never show.
- **Two writers.** The device thread owns the entries, the PCI bus the window's base. When the base or its decoding changes the bus
  moves the region table's sequence word in the same exit, and today's remap shootdown drops the old shadows.
- **Mapping stops nobody:** a hole of a decoding window never has a shadow. Reads of a hole give all-ones and writes are dropped
  (through the function's `bar_access`).
- **Unmapping parks every vCPU** (`Backing::revoke`, on the I/O window's epochs): request, wait until each has parked or sleeps in HLT,
  then remove the entries, `hv_vm_unmap`, release. Any number of mappings go in one pause. If a vCPU does not park in time nothing
  has changed and the caller may retry; the end of the run ends the wait; a failed `hv_vm_unmap` ends the VM. The pause is needed
  because an access that reaches a removed IPA ends the VM, and because replacing the memory behind a mapped address does not reach
  the guest.
- **Who drops shadows.** Dropping all shadows costs a vCPU far more than the pause, so only those that may hold one of the window are
  asked. A vCPU sets its mark (`LiveRegions::held`) before every lookup inside the window, a hole's too; only a full reset of its
  shadows clears it; the unmap reads the marks while every vCPU is parked. So `mmio::live` must stay the only source of a `LIVE_VA`
  alias, no path may clear the mark after a partial drop, and the reset must move `shadow_generation` with it: code that keeps an
  alias across a device wait (strings, the interpreter) compares that and looks up again.
- **Reset and stop.** A device reset arrives in a vCPU's exit, which must not wait for the vCPUs: the device thread does it
  (`Window::clear`), and holds no lock a vCPU's exit takes. At the end of a run there is no pause: the memory goes after the VM.

Measured cost: [microbenchmarks](../dev/microbenchmarks.md#unmapping-live-device-memory). Checked by the `devices-live` cases, whose
two controls leave the drops out and must stop the VM.

## Open items

- **Live memory, before 3D is on for users.** On any device memory, some ordinary instructions still stop the VM: AVX2 gathers and
  masked moves on first touch, `VCVTPS2PH` stores, rotates through carry, `XSAVE` and `FXSAVE` images, `LDMXCSR`/`STMXCSR`, `INS`, and
  a store or string element that crosses a page from one live mapping into another (two
  allocations next to each other in a program's addresses are enough). So do unusual accesses to a hole; Linux programs should not
  reach one, but Windows may write late during a device reset.
- **The second look at mapped memory after a wait is untested**: the split lock's (`split_atomic`) and the interpreter's
  (`interpret.rs` `pointer`). It matters only when a region moves or goes while a locked instruction waits for its turn, or, in
  boot code, during a far return with one stack slot on a slow device register and the other in the window.

- **#PF and fractured large-page shadows** (unverified, unfixed). On a #PF the SDM (4.10.2.3) allows dropping all
  translations of a large page's region; natemu drops the faulting page and the region's large-page shadow but may keep a
  sibling 4 KiB shadow that hardware could also have kept. Exactness is not at risk (shadows are never more permissive
  than the tables); it is an unchecked corner of the INVLPG/#PF filter.
- **Device copy and stale code** (unfixed): a windowless device copy can publish before stale code is drained.
- **Parked:** the shadow-cost leads ([work/shadow-fault-cost.md](../work/shadow-fault-cost.md)) and full non-PCID
  block/L1 retention ([work/root-retention-plan.md](../work/root-retention-plan.md); only slot data shadows, CTLB, and
  `page_record` retention via `root_cache` above is built).
