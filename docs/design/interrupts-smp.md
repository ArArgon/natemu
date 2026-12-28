# Interrupts and SMP

What natemu does for interrupts, inter-processor interrupts (IPIs), CPU start-up, vCPU limits and memory ordering. The
code is the evidence; this page names where to look.

## Interrupt controllers

- **Host side (Arm).** The VM has HVF's in-kernel GIC (`hv_gic_create`, [`crates/host/src/vm.rs`](../../crates/host/src/vm.rs)).
  It is natemu's doorbell, not the guest's interrupt controller: vCPU `v`'s doorbell is the SPI `spi_base + v`
  (`hv_gic_set_spi`), and a resident stops a peer with the SGI `KICK_SGI` ([`vcpu_sgi`, `vcpu_affinity`](../../crates/abi/src/execution.rs);
  16 targets per affinity group, independent of the x86 APIC IDs).
- **Guest side (x86).** Every vCPU has its own local APIC, kept by the resident ([`crates/runtime/src/execution/lapic.rs`](../../crates/runtime/src/execution/lapic.rs);
  the pure rules and the presented APIC, [`crates/abi/src/lapic.rs`](../../crates/abi/src/lapic.rs)): version 0x14, six LVT entries,
  xAPIC and x2APIC, no TSC-deadline, timer on the 24 MHz crystal clock. xAPIC page accesses are answered in the resident
  with no host exit: 32-bit accesses, and 1- and 2-byte reads inside a register's 32 bits (Windows reads the version's
  low byte); a narrower write or any other access stops `unsupported_mmio`. APIC IDs are the vCPU numbers.
- **Chipset.** [`irq.rs`](../../crates/host/src/irq.rs) is the PC board's routing, after QEMU's `pc` machine: the I/O APIC
  ([`ioapic.rs`](../../crates/host/src/ioapic.rs)), the 8259 pair ([`pic.rs`](../../crates/host/src/pic.rs)), ISA IRQ n to PIC input
  n and I/O APIC pin n except IRQ0 to pin 2, and the master PIC's output on every LAPIC's LINT0. Sources set a line's
  level ([`Irqs::line`]) from any thread; one mutex orders the chipset. An I/O APIC message reaches a LAPIC through
  `execution::post` and the target's doorbell; the EOI of a level-triggered vector comes back as the EOI broadcast.
- **Timers and sources:** [`pit.rs`](../../crates/host/src/pit.rs) (8254, IRQ0), [`rtc.rs`](../../crates/host/src/rtc.rs) (MC146818, IRQ8),
  [`pm.rs`](../../crates/host/src/pm.rs) (ACPI PM timer, SCI on IRQ9). All are timed from the virtual clock, and lost-tick
  policy is QEMU's (PIT reinjects, RTC discards). The RTC starts at the Mac's UTC time, or its local time with `machine.rtc = "localtime"`, which the Windows templates write. An asynchronous source holds an `Irqs::busy` guard while it may still
  fire, so the run's end rule does not stop halted vCPUs under it.
- **Hyper-V enlightenments:** [`crates/runtime/src/execution/hv.rs`](../../crates/runtime/src/execution/hv.rs) handles
  Hyper-V SynIC/synthetic timers (including Direct Mode) armed against `lapic::effective_deadline`, `VP_ASSIST_PAGE`
  Lazy EOI synced against `Lapic::isr`, and `ud2; ret` hypercalls for `HvCallSendIpi`, `HvCallNotifyLongSpinWait`, and
  `HvCallFlushVirtualAddressSpace`/`List` remote TLB shootdowns (serviced through `cache::HV_TLB` alongside `SHADOWS`/`DROPS`
  in barriers, retaining inactive non-PCID slots across non-global, range, and global flushes (`tlb_global_keep_slots` ->
  `Space::reset_current_and_kept`) so `root_cache` validates them on return, and handling up to 32 VA ranges / 256 pages
  via a 4-slot shared pool in `HvGlobal` with generation-tagged `va_busy` handshaking). Controlled by `machine.hyperv`
  (default `true`; `false` sets `HOST_CPU_NO_HYPERV` in `HostCpu::flags`, hiding CPUID `0x40000000..=0x40000005` /
  `CPUID.1.ECX[31]` and refusing `0x40000000..=0x4000ffff` MSRs with `#GP`).
  A flush always covers the target's running address space, whatever AddressSpace the caller names (`apply_flush`): under
  page-table isolation a vCPU in user mode runs the same process on another CR3 than the one Linux names, and nothing tells
  natemu which CR3s share page tables. Flushing more than asked is always allowed, and guests rely on it: Linux's commit
  617ab45c records Microsoft's statement that "in practice, the AddressSpace argument is ignored on any VM that supports
  PCIDs". Case: `pcid-hv-flush` (`tests/system`).

## Interrupts at instruction boundaries

Senders set a vector bit (or the NMI bit) in the target's shared `Events` record with an atomic OR, then ring its
doorbell. The doorbell only stops generated code precisely (the private tail copy stops at the block's next exit with exact
state); the x86 rules are applied in [`events.rs`](../../crates/runtime/src/execution/events.rs) at every boundary the resident sees:

- Order: INIT, then NMI, then maskable (SDM Table 7-2). A maskable interrupt (the LAPIC's highest IRR vector above the
  PPR, or an ExtINT from the PIC at LINT0) needs IF and no shadow. An NMI needs NMI blocking clear (released by IRET)
  and no shadow; natemu blocks NMIs in an STI shadow too (the model allows either).
- `lapic::deliverable` reads all four interrupt request words in order with sequentially consistent loads.
  It ORs the words to detect an empty queue and synchronizes any lazy EOI even when the queue is empty.
  Priority selection uses those same four readings.
- A shadow (STI, MOV SS) ends after exactly one more instruction, which runs alone (a single-instruction block).
- [Delivery](../../crates/runtime/src/execution/delivery.rs) and IRET can reuse
  [supervisor translations](memory.md#shadow-paging) for descriptor tables, TSS and kernel stack frames.
  They fetch the current gate, descriptors, stack pointer and frame on each use. Delivery chains double
  faults per Table 7-5 and sets EXT = 1 and RF = 1 between REP iterations.
- HLT parks the vCPU in `wfi`; a doorbell wakes it, it wakes only for an event it can take. While parked the vCPU's record
  says so, so the watchdog treats it as idle and the host may end the run when no source could wake it.
- IPIs (ICR writes) send at once (delivery status always idle): fixed and lowest-priority set the target's IRR bit, NMI its bit, then ring the target. Lowest-priority picks the lowest-numbered member.
  A fixed message to a software-disabled APIC is dropped.

The oracle is `tools/models/delivery_model.py`.

## INIT and SIPI

[`startup.rs`](../../crates/runtime/src/execution/startup.rs). Each vCPU's `Events::pending` word holds N (NMI pending), I (INIT
pending), W (waiting for SIPI), S (SIPI latched) and the latched vector. Every update is one atomic read-modify-write whose
pure rules live in `natemu_abi::lapic::startup` (unit-tested against `tools/models/initsipi_model.py`), and a sender posts
only when the word changed, so a SIPI is latched or dropped on the word the target itself publishes, with no window between
the target entering the wait and a sender seeing it.

- An AP takes INIT at a boundary, after an HLT wake, in the ACPI mailbox wait and in the interpreter loop, and waits for a SIPI
  in a `wfi` loop (idle for the watchdog; reported as waiting for a SIPI, never as halted). The BSP takes INIT with S
  cleared. An NMI sent to a waiting vCPU stays pending until after the start.
- The start enters the interpreter, which climbs to 64-bit code ([interpreter](interpreter.md)). A boot without the ACPI mailbox
  (Multiboot, program driver sections) starts APs in wait-for-SIPI (`execution::wait_for_sipi`). The firmware's own AP wake-up path is
  the ACPI mailbox in [`boot/acpi.rs`](../../crates/host/src/boot/acpi.rs).

## vCPU and RAM limits

- `MAX_VCPUS` is 64, the width of the ABI's CPU masks ([`abi/src/execution.rs`](../../crates/abi/src/execution.rs)). VM creation also
  checks the host's `hv_vm_get_max_vcpu_count` and the IPA width ([`vm.rs`](../../crates/host/src/vm.rs)), so 64 is not a promise on
  every host.
- Installed RAM is tested to 34 GiB (physical span to 35 GiB); the layout accepts high RAM up to the 40-bit physical limit minus the top 4 GiB (`Layout::e820`): RAM above 3 GiB resumes at 4 GiB, the 3-4 GiB device hole and
  the legacy VGA/ROM hole stay reserved (E820 map in [`boot.rs`](../../crates/host/src/boot.rs)). These are layout bounds, not x86 limits.
- Cross-vCPU shadow and code invalidation sends the reset requests to every peer before waiting for any acknowledgement
  ([`runtime/src/cache.rs`](../../crates/runtime/src/cache.rs)); the split-access lock still serializes the atomic itself.
- Checked by the `capacity` suite of the smp family (campaign tier, not the gate):
  `tools/natemu-test run --tier campaign tests/smp/family.toml -k capacity` (64 vCPUs, 34 GiB, code coherence, split
  atomics, the APIC cases).

## Thread priority

**What serves a vCPU runs above it.** [`priority.rs`](../../crates/host/src/priority.rs) sets this in one place, for `natemu` and
`natemu-host`:

| Threads | QoS class | Priority |
|---|---|---|
| timers, sound, serial output pacing | time-constraint policy | 97 |
| everything else, and the children a guest waits for (the 3D renderer): disk, net, input, console, control socket, watchdogs, 3D | user-interactive | 46, as the interface of the Mac's apps |
| vCPUs | user-initiated | 37 |
| the compile cache's writer; for comparison, compilers and other programs started from a shell | default | 31 |

- A vCPU can run without a pause on every core. A thread below the vCPUs then gets next to no time: with disk workers at 31, 4 KB
  disk reads were over ten times slower. A thread level with them waits its turn behind them, which cost 3D a third of its frame rate.
- A hook that libpthread calls on each new thread sets the serving class, so a new thread needs no code. A thread may choose another.
  The SDK calls the hook a debugging interface, not one for shipping code to rely on, and it does not govern libdispatch's workers. If it
  is never called, the vCPUs stay at the default class, so nothing is below them.
- macOS ignores the class unless the process has a task role (`TASK_DEFAULT_APPLICATION`), which a program started from a shell does
  not have. A child process inherits neither role nor class, so the renderer's processes set both themselves.
- A vCPU compiles on its own thread, with `libfexc.dylib` loaded into natemu, so no other thread or process has to get a core for it. Only
  the debug setting `debug.translation.fexc_subprocess` compiles in child processes (`fexc --serve`), which then set role and class too.
- `natemu-viewer`, a program of its own, puts its threads for input, pictures and sound at the user-interactive class (`serve` in
  [`app.rs`](../../crates/viewer/src/app.rs)).
- `tests/io`'s `busy-vcpus` case checks the speed and the priorities, those of the children too.

## Memory ordering

Guest RAM is mapped Normal write-back, inner shareable, and each vCPU runs with TSO on (`ACTLR_EL1` bit 1, set in
`enter_resident_with_asid`, [`vm.rs`](../../crates/host/src/vm.rs)), so plain x86 loads and stores, LOCK-prefixed operations, XCHG and
MFENCE need no extra barriers in generated code.

- **Evidence.** The `litmus` suite of the correctness family runs 1,318 litmus7 tests (herdtools7 catalogue, litmus-tests-x86, diy7
  XCHG/LOCK variants), judged by herd7's x86-TSO states at 2 and 4 threads. No run ever showed a forbidden state. natemu
  shows fewer of the allowed relaxed outcomes than real x86 (a stronger machine is correct, but a relaxed outcome that never
  appears cannot catch a missing fence). Plus the kernel x86 selftests in the same family.
- **M1 caveat.** The M1's efficiency cores have no TSO, so SMP and litmus cases must run on performance cores there
  ([`docs/dev/testing.md`](../dev/testing.md)); a case that needs more cores than an M1 has performance cores is not runnable.

## Open items

- Installer boot at 4 vCPUs: a small unexplained cost (median +0.06 s on a roughly 4.5 s boot) after the capacity change; profiling is an open
  question in [`docs/work/questions.md`](../work/questions.md).
- Known flaky case: `smp/kicks::adversarial` (a peer's doorbell must be pending exactly as a vCPU enters the resident); see `tests/smp/known-bugs.toml`.
- Open correctness bug: a Hyper-V TLB flush can be acknowledged while its target still holds, and then uses or records, a page walk made
  before it; see [the open findings](../work/test-migration-findings.md#a-hyper-v-tlb-flush-is-acknowledged-while-the-target-still-holds-an-older-page-walk-december-23).
