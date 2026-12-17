# natemu roadmap (tentative)

Drafted November 16, 2026, revised the same day; last revised December 1, 2026 (M1 and M2
closed, "Where we are" brought up to date). This is the owner's direction, not an
accepted plan: nothing here has an estimate beyond the rough ones quoted from existing
notes, and later milestones are deliberately vague. Order and scope are revisited at each
milestone's close. Only 64-bit guest operating systems are in scope; 32-bit support means
32-bit *programs* inside a 64-bit OS.

Guiding rules carried over: the finished product is OS-agnostic (justify behaviour by the
specs or real PC hardware, not one kernel); performance is a feature at every milestone,
not a final phase; each milestone closes on evidence (boots, test suite, benchmarks), not
on review convergence.

## Where we are

As of December 2, 2026, M1, M2 and M3 are closed (each section below says on what evidence).
Debian 13 runs from raw or qcow2 disks with a configuration file, 32-bit programs run
inside it, and the boot-time interpreter takes firmware code from the reset vector to
64-bit mode. Every test runs through one framework, `tools/natemu-test`
([testing.md](dev/testing.md)), with a machine queue and tiers. Other distributions' kernels
(Debian 10 to 13, Ubuntu 20.04 to 26.04, Fedora 45, Alpine 3.24) and Ubuntu's cloud
userlands boot since commit `a899956a`
([findings](restructure/distro-boot-design.md)).

The current performance work targets a KDE Plasma desktop with a browser, measured with
Speedometer 3.1 and the desktop bench cases ([benchmarks.md](dev/benchmarks.md)). M3 (UEFI
boot) is done on branch `m3-uefi`: stock OVMF boots Debian and Fedora installers and their installed disks, with
persistent EFI variables; MU (usability) is next, then M4 (Windows).

## Priority order

M1 is the platform everything else stands on, so it gets the clear order below. The
items marked "parallel" touch different parts of the tree and can overlap.

| # | Work | Why now |
| --- | --- | --- |
| 1 | **Test and results hygiene** (parallel) | Stops the disk filling and the lock contention; every later item needs working tests. |
| 2 | **qcow2 disk images** | Directly attacks disk use; also needed by later milestones. |
| 3 | **Merge what is ready** (CPU features, floating-point fast mode) and finish accurate mode | Ready or nearly ready; unblocks a clean base. |
| 4 | **Settle configuration and device interface** (design only first) | Decide before the option count and device count grow with qcow2, USB, audio, GPU. |
| 5 | **M2: 32-bit programs** | First new capability after the platform is stable. |
| 6 | M3 UEFI, MU usability, M4 Windows | In order; see below. |

Anything in "Beyond" waits for the owner to schedule it.

### 1. Test and results hygiene

Goal: tests are cheap to run, results stay small, nothing depends on the scratch area
being a permanent store. The scratch area stays a scratchpad and ledger.

- **Results policy.** Keep a short summary per run (verdict, key numbers, how to
  reproduce) and delete bulky raw output after a fixed age or once a record cites the
  summary. Never keep a per-run disk image once the run ends; boot from a shared base.
  First action is a one-time prune of the current 86 GB, then enforce the policy.
- **Decouple the tests.** Test runners take their inputs and output folder from one
  place (already partly there: a single "raw root" setting) and keep their results
  outside the scratch area; runners that hard-code it are fixed one by one, not in a big
  rewrite.
- **Tiers.** A fast tier that runs on every change (minutes, at most one VM boot), the
  full suite once before merge (the current rule), and a long tier (benchmarks, large
  differential runs) only when a feature completes.
- **One job queue instead of a lock.** A single runner executes VM jobs one at a time
  and agents submit to it, so no agent spins waiting for the lock and a rerun after
  contention is not needed.
- **Build service.** GitHub's hosted macOS machines most likely cannot run the
  Hypervisor framework (nested virtualization), so assume a self-hosted runner on the
  owner's Mac for anything that boots a VM; hosted CI can still run the build and the
  non-VM tests. Verify before relying on it.

### 2. qcow2

Raw images are the main way disk use grows, so qcow2 comes forward from M3 into M1.

- **Scope for the first version:** qcow2 version 3, read and write, backing files,
  zero-cluster and discard support (the virtio disk already handles discard and
  write-zeroes). Not in v1: compression, encryption, internal snapshots.
- **Honest caveat to check first:** on this filesystem, raw images are already sparse
  files, so qcow2 alone saves less than hoped if the space is guest-written data. The
  big wins are (a) many small overlays on one shared base image, which is what the test
  tiers need, and (b) discard passing through so freed guest space is returned. Measure
  where the 86 GB actually goes before promising a number.
- **Disk-only snapshots** come almost free once backing files work. Whole-VM
  snapshots are not a priority.
- **VHD/VHDX** stays with Windows (M4), where Windows images need it.

### 4. Configuration and device interface (design first)

The owner is considering a code overhaul. To keep that productive rather than open-ended:

- **Rule:** an overhaul item is taken on only when it unblocks a milestone or removes a
  measured cost; each gets its own short plan and independent review, and the full
  suite must stay green throughout.
- **Configuration:** move to a written configuration file (TOML) with the command line
  as overrides once the option list is long enough to hurt. The decision is cheap now
  and expensive after USB, audio and GPU add options, so decide the format early even if
  conversion is gradual.
- **Device interface:** define one small way for a device to plug in (registers, memory
  mapping, interrupts, DMA, host backend), then move existing virtio devices onto it
  as they are touched, not all at once. Block backends (raw, qcow2) are the first test
  of it.
- **Multiple devices:** today the command line allows one disk, one NIC and one
  entropy device (the PCI bus itself has 32 slots; whether the virtio code copes with
  two of one kind is unchecked). The config describes devices as a list. Multi-disk,
  including read-only ISO disks, is built in M1 because M3 (installer ISO plus target
  disk) and M4 (Windows ISO, system disk, driver ISO) need it. Multi-NIC is in the
  config shape but built only when something needs it.
- **Architectural inefficiencies:** collect them as a measured list (the existing
  guest-code review already points at translation glue and exit paths) and schedule
  by payoff; no standing "cleanup phase".

## How priorities work

Every item in a milestone carries a tag:

- **P1:** required to close this milestone.
- **P2:** a later item depends on it. It need not finish inside this milestone, but it
  must land before the item that needs it starts. (Currently no item carries this tag;
  the dependencies are written into P1 items instead.)
- **P3:** optional: nothing depends on it. Free to move to another milestone or to MU,
  or to drop, without changing any exit criterion.

A milestone closes when its P1 items are done. P3 items are done when cheap, moved, or
left in MU. If a P3 item turns out to have a dependency, it is promoted to P1 or P2.

## M1 — 64-bit Linux, finished and a platform to build on

- **P1** Test and results hygiene (item 1), qcow2 (item 2).
- **P1** Merge the ready branches (CPU features, floating-point fast mode).
- **P1** Finish accurate floating-point mode (in progress): the exact behaviours hosts without Arm's alternate
  floating-point feature (AFP) need.
- **P1** Configuration format and device list (item 4), with multi-disk including
  read-only ISO disks (M3 and M4 need them).
- **P3** An accurate 80-bit x87 path (optional; fast mode keeps x87 in double precision).
- **P3** The deferred correctness pass: large-scale differential testing against real
  x86 behaviour, real workloads, re-checking decisions inferred from QEMU.
- **P3** Disk-only snapshots, which come with qcow2 backing files if that stays cheap.
- **P3** Multi-NIC built on the device list (the config shape is P1), IPv6 completion,
  lower idle latency, offloads where measurable.
- Debian stays the only guest here on purpose: it has no 32-bit code at boot, so it does
  not depend on M2. Other distributions come at or after M2.
- **Exit:** Debian boots from qcow2 and from raw; the fast test tier and the full suite
  run through the queue without manual lock handling; results stay under an agreed size
  budget; benchmark round recorded.
- **Closed** (December 1, 2026). Debian boots from qcow2 and from raw: cases
  `io/io-coverage-qcow2` and `io/io-coverage-readonly` (`tests/io/family.toml`). The queue
  and tiers are `tools/natemu-test` ([testing.md](dev/testing.md)). Results stay within the
  framework's own limits: the 20 newest runs are kept and the cache is capped at 100 GiB;
  no separate size budget was agreed with the owner and recorded. Accurate floating point:
  [the plan's progress, §10](restructure/afp-accurate-plan.md#10-progress), and
  [floating-point.md](guide/floating-point.md). Configuration file and multiple disks:
  [the design, as built](m1-config-and-qcow2-design.md). Benchmark round:
  [benchmarks.md](dev/benchmarks.md).

## M2 — 32-bit programs in a 64-bit Linux

Existing source assessment: about 4–8 engineer-weeks for a useful, tested profile; 1–2
weeks for a first demonstration.

- **P1** Compatibility-mode execution for 32-bit *user* programs, the only 32-bit code
  with a performance expectation (flat 32-bit code under the current 64-bit kernel
  and four-level paging), 32-bit syscalls and signals, thread-local storage, 32-bit
  floating point and SIMD.
- **P1** [Checkpoint C](restructure/m2-checkpoint-c-plan.md) covers mixed 32/64 user execution in one process,
  including far transfers between flat code segments and FS/GS limit checks in 32-bit code.
  Windows' 32-bit layer needs the mode-switch path. General non-flat default segments are deferred until a workload needs them.
  **Built** (branch `m2-checkpoint-c`, November 23, 2026; [findings](restructure/m2-checkpoint-c-findings.md)): far
  JMP/CALL/RET between 32-bit and 64-bit user code and SYSEXIT to 32-bit code; FS/GS limits checked in 32-bit code,
  with no check for Linux's thread-data segment; 32-bit addresses wrap exactly in mixed processes.
- **P1** Narrow boot-time 16- and 32-bit execution, only the sequences that must run:
  the firmware's reset-vector climb to 64-bit mode, the start-up stubs firmware and
  Windows use to bring up extra CPUs, and the short protected-mode stretch before the
  jump to 64-bit. Not general real mode or protected-mode support. **Needed by M3.**
  - An interpreter is enough: boot-time 16-bit and 32-bit code has no performance
    expectation. Correctness only.
  - **Built** (branch `boot-interp`, November 22, 2026;
    [the plan](restructure/m2-boot-interpreter-plan.md)): the interpreter runs in the
    shim, fed by the host's decoder, in real mode, 16- and 32-bit protected mode with
    paging off and compatibility mode at CPL 0, and hands over to the translator once
    64-bit code runs. Segment-descriptor loads, control-register and mode-switch writes
    and memory with paging off are its own. Instructions outside its first list (what
    real start-up code uses) stop the VM with a report naming them; each one a real boot
    hits becomes a small addition.
  - **INIT and start-up inter-processor interrupts** work: parked vCPUs start in real
    mode at the given vector. Debian's kernel starts its CPUs that way when the ACPI
    wake-up mailbox is left out (`--no-mailbox`), and kvm-unit-tests' SMP tests pass.
  - **Estimate:** the plan guessed 72–118 agent hours (low confidence); the earlier cost
    note's 2–4 weeks covered flat 32-bit kernel-mode code only.
  - **Test in M2:** an exit test that runs a firmware-style reset vector from a mapped
    image through to 64-bit mode, since the real firmware only arrives in M3. It passes
    at 1, 2 and 4 vCPUs, and OVMF's reset vector runs to SEC, its first 64-bit stage.
- **P3** Other 64-bit distributions (Fedora, Alpine, Ubuntu...), which usually carry
  32-bit code at boot or in their installers, to test the OS-agnostic claim. **Done**
  (commit `a899956a`, December 1, 2026; [findings and design](restructure/distro-boot-design.md)):
  nine kernels from Debian, Ubuntu, Fedora and Alpine boot at 2, 4 and 8 vCPUs, Ubuntu's
  cloud userlands boot, and Alpine's and Fedora's userlands install packages and build
  code. Still open: musl's 32-bit maths library gives wrong results under the 64-bit x87
  precision (`x87-doubles`); the 80-bit x87 work is the fix.
- **P3** Emulated USB controller with keyboard and mouse (HID). Nothing needs it while
  M3 provides PS/2 for firmware and installer input; promote it if PS/2 is dropped.
- **P3** Translation-glue and exit-cost work, and warm start through the persistent code
  cache, measured in this milestone's benchmark round.
- **P3** Audio through an Intel-HDA-class device; shared folders. Both are testable on
  Debian today and independent of the CPU work.
- **First check:** confirm the Debian 13 guest kernel has 32-bit program support enabled
  and that its i386 multiarch toolchain packages exist; the earlier note did not verify
  either. The 4–8 week estimate covered flat segments only, so expect it to grow with
  the far-transfer path.
- **Exit:** a stock i386 userland (static and dynamically linked, threaded) runs under
  the Debian guest, including a 32-bit toolchain build; performance recorded against
  QEMU.
- **Closed** (December 1, 2026). Checkpoint B: a Debian i386 userland builds CPython 3.13,
  compared against QEMU ([findings](restructure/m2-checkpoint-b-findings.md)). The wasteful
  design it found, 32-bit code compiled again in every process, is fixed
  ([32-bit code reuse](restructure/m2-reuse32-findings.md)). Mixed 32/64-bit processes and
  FS/GS limits: [checkpoint C's findings](restructure/m2-checkpoint-c-findings.md). The
  boot-time interpreter: cases `exit-fw-natemu` and `ovmf-natemu` (`tests/boot/family.toml`),
  [firmware-mode.md](restructure/firmware-mode.md). Deferred, as this section allows: task 6,
  non-flat default 32-bit segments ([the M2 design](restructure/m2-32bit-design.md)).

## M3 — UEFI boot

**Closed December 2, 2026** (branch `m3-uefi`, [plan](restructure/ovmf-plan.md), [prototype findings](restructure/ovmf-prototype-findings.md),
[installers](restructure/ovmf-installers.md)). Stock OVMF (`OvmfPkgX64`, edk2-stable202608, built with natemu's 24 MHz
APIC rate) boots on natemu's i440FX board: fw_cfg with QEMU's memory map and table loader (natemu's ACPI and SMBIOS),
the PIIX3/PIIX4 functions with CF9H, a PCI window per boot, the Bochs display and PS/2 under the firmware. Users boot
through `[boot.uefi]` (an image path they give; [configuration](guide/configuration.md)); a guest reset restarts the machine;
EFI variables persist in a per-VM file saved whenever natemu stops the machine (`[boot.uefi] nvram`). Exit met: the
named installers, Debian 13.7 netinst and Fedora 45 Server (owner, December 2), boot from their ISOs on a read-only
virtio disk (no CD-ROM device needed), install to the end offline and from the network, and their installed disks boot
by the installers' own entries (campaign cases `fw-install-*-natemu`, `fw-installer-*`, `fw-installer-gui-*`; never in
the gate). Firmware boot to login: 17.8 s at 1 vCPU on the Mac mini M4 (QEMU 38.6 s), after the 64H fix and the
speculation barriers on by default ([benchmarks](dev/benchmarks.md)). Decided: no Secure Boot in M3 (an unprotected
Secure-Boot build is cheap on the variables file; protected variables need SMM or a host-mediated store); the
Windows PE probe reached its command prompt and the Windows 10 IoT LTSC ISO reached Setup, after the FADT access sizes
and the CPU profile's MCE/MCA and three MSRs, which landed in M3. Left for M4: Windows install to a disk (a storage driver
or virtio drivers), keyboard input after the desktop, Secure Boot. Recorded, not M3: a pre-existing race in the
windowless guest copy (a device can publish before stale code is drained).

- **P1** A UEFI firmware (a build of the open-source reference firmware; writing our own
  is not worth it) and the platform pieces it expects: ACPI tables, a firmware-config
  channel, persistent variable storage, a boot menu path.
- **P1** **Choose the firmware build first, as a short spike.** The choice sets most of
  M3's work. A stock QEMU-style firmware build expects chipset pieces natemu does not
  have: a power-management PCI function it programs itself (ours is a fixed block with
  no PCI function), QEMU's firmware-config channel with ACPI table loading, a flash
  device near 4 GB for code and variables, and CMOS memory sizing. The firmware built
  for the Cloud Hypervisor VMM needs a much smaller platform; compare the two before
  committing. Whichever is chosen, natemu's own ACPI builder must be delivered through
  the channel it reads. (From my own knowledge of the firmware project, unverified.)
- **P1** Platform pieces that do not exist yet (checked in the code today): the flash
  or firmware-config device from the spike, a host input source for the PS/2 keyboard
  and mouse (built November 24, 2026: the control API's `send_input`, [control-api.md](guide/control-api.md)), and
  SMBIOS tables for a firmware boot (a direct boot has them; the firmware's come with M3). The ACPI tables already include the PCI root bridge with resources and
  interrupt routing.
- **P1** Multi-BAR, multi-function PCI. **Landed** on main (built on branch
  `claude/pci-multibar-44dd6e`, November 23, 2026; commits `f99234d6`, `83800173`;
  [the plan](restructure/pci-multibar-plan.md)): a PCI function may have up to six BARs
  of any kind (32- and 64-bit memory, I/O ports) and a slot up to eight functions.
  natemu places the BARs at launch and follows the guest when it moves them; I/O BARs go
  in a port window at C000H-FFFFH, which the root bridge's ACPI resources list when some
  function has one. That covers a SATA controller (BAR5 plus I/O BARs), a Bochs-style
  display (BAR0 and BAR2) and a firmware PM function (second function). Still missing,
  for when a device needs it: a 64-bit memory window above 4 GB, expansion ROM BARs,
  interrupt routing per pin (INTB-INTD; every function of a slot shares INTA), PCI
  bridges, PCIe extended configuration space and plain MSI.
- **P1** Boot Linux the way a PC does (firmware, bootloader, kernel) from the existing
  virtio disk, alongside the current direct-boot path.
- **P1** Display for the firmware and installers: a framebuffer device with resolution
  changes. Built for Linux guests November 24, 2026: a Bochs-style PCI display on mapped device memory
  ([plan](restructure/bochs-display-plan.md)); the firmware's own driver for it comes with this milestone's firmware. Input comes from the PS/2 controller above.
- **P1** Decide whether Secure Boot variables are supported (Windows 11 expects a
  Secure-Boot-capable machine). Real variable protection normally needs System
  Management Mode, which stays out of scope.
- **P3** (recommended) A cheap Windows PE boot probe as soon as the firmware runs, to surface Windows
  surprises before the usability milestone rather than in M4.
- **Exit:** unmodified installers of named distributions boot via UEFI from disk and ISO.
  Some installers look for a CD-ROM drive and may not find their media on a virtio disk
  (unverified); if so, bring the CD-ROM device forward from M4.

## MU — Usability (between M3 and M4)

The user-facing work, kept apart so it can flex. It sits before Windows so M4 starts
with a usable machine: working display, input, audio and clipboard. It is also the home
for any P2 or P3 item that slipped from M1–M3, and the owner can reorder what is in it.

- **P1** A Linux desktop session usable end to end: display, keyboard and mouse,
  clipboard (needs a guest-side helper agent).
- **P1** **Desktop experience & tiered translation** (updated December 14, 2026):
  - **Goals:**
    - Responsive experience: faster boot time and snappy application launches.
    - Better browser performance hindered by synchronous compilation.
    - **[stretch goal]** Better peak hot performance achieved by PGO.
  - **Three-step strategy:**
    1. **Step 1 — Tier-0-only mode (built, opt-in):** synchronous EL1 Tier-0 template compiler (`debug.translation.tier0 = true`, default `false`) alongside the existing synchronous blocking `fexc` path, sharing the unified code store and R1–R7 lifetime, plus `Tier0Stats` (`k1.tier0`).
    2. **Step 2 — Promotion foundation (built, opt-in):** landed behind `debug.translation.promotion = "fexc"` (alongside `"slot"` and `"identical"` controls; default `"off"`, requires `debug.translation.tier0 = true`), covering sampled cross-vCPU selection (500 Hz shared sample bell, 16K 8-way sample table, 1024-slot claim table), synchronous `REQUEST_PROMOTE` via in-process `libfexc.dylib`, `SLOTTED` → `DETACHED` entry-slot handover for absolute and shared PIC entries, `Form::Local` direct-link bypass, and R4/R5 unified-store lifetime under the [five promotion constraints](design/translation.md#promotion-design-constraints) with zero disabled overhead (`off`).
    3. **Step 3 — Multiblock, async workers, and profile-guided optimization (single-page multiblock built, opt-in; rest future work):** Stage 1 hot-page promotion (`debug.translation.promotion = "hot-page"`) and Stage 2 single-page Variant C multiblock regions (`debug.translation.multiblock = true`, default `false`; findings in [multiblock-v2-findings-2026-12.md](work/multiblock-v2-findings-2026-12.md)) are built; cross-page regions, background worker compilation, internal-loop recovery maps, and PGO tuning remain future work if profiling warrants them.
  - **Non-regression bar & exit evidence:** Tier-0-off stays within measurement noise of `main` (aspirationally zero cost), and Tier-0 / promotion must not regress warm steady-state workloads. Measured on the Mac mini M4 with `desktop-kde-browser` (boot + Chromium/Firefox first launch), `speedometer-natemu`, and the 1-vCPU standard guest suite, alongside `Tier0Stats` coverage and `stop_index`. (Synchronous compilation is only ~1/5 of busy vCPU time on `desktop-kde-browser` and ~6% on `web-tooling`; shadow paging and inline check / L1i density are separate buckets.)
- **P3** Audio (if not done in M2).
- **P2** A 64-bit PCI memory window above RAM (backlog, owner November 24, 2026): today every memory BAR is placed in
  one 256 MiB window below 4 GiB, which caps the display's `vram_mib` at 64 (a 128 MiB BAR fills the window under the
  launch placement, `pci/place.rs`); a 4K desktop needs 128, and virtio-gpu's host-visible memory needs 64-bit BARs.
  Work: a second, 64-bit range in the root bridge's ACPI `_CRS`, placement of 64-bit prefetchable BARs there, the
  display's BAR0 as one; first step, audit the device paths (registry ranges, the resident's claim cache, request
  records, the advertised physical address width) for addresses above 4 GiB. A smaller stopgap if 4K comes first:
  first-fit placement in the existing window.
- **P3** A display path better than the M3 framebuffer, sized to what a Windows desktop
  needs (this absorbs the display-acceleration item that was in M4).
- **P3** Shared folders (if not done in M2).
- **P3** vmnet as a second host network backend alongside slirp. Slirp is usable for now;
  vmnet needs root on this OS, which makes it hard to test and iterate on, so it waits
  until something needs bridged or faster networking.
- **P3** USB forwarding of physical devices, starting from a single-device probe (the
  existing source audit favours an emulated USB controller or USB/IP), once the emulated
  controller from M2 is solid.
- **P3** Whole-VM save/restore, last and only if cheap; not a priority.
- **P3** A management interface (control API) if it turns out easy; front ends build on it. Built November 24,
  2026: JSON-RPC 2.0 over a Unix socket ([control-api.md](guide/control-api.md)); a minimal display viewer is built on
  it (`crates/viewer`, [guide/viewer.md](guide/viewer.md)).
- **Exit:** the P1 desktop session works and every P2/P3 item is done or explicitly
  deferred.

## M4 — Windows 10 / 11 (TPM out of scope)

The largest unknown. Windows asserts far more about the machine than Linux does, so expect
a long tail of platform-compatibility fixes.

- **P1** Storage and network: reuse our virtio devices with the free signed virtio-win
  drivers on a second ISO (the installer loads the disk driver from it; network and the
  rest install afterwards).
- **P1** Installer media the Windows setup can read before any driver loads: an emulated
  SATA CD-ROM (or USB mass storage) for the install ISO and the driver ISO. Virtio alone
  is not enough, because the installer must keep reading its own media; the alternative
  is modifying the ISO, which breaks "stock".
- **P1** Windows starts extra CPUs through its own real-mode stub (from the M2 boot-time
  execution item).
- **P1** A Windows CPU-requirements audit early in M4: CPU identification bits and
  model-specific registers against Windows' needs. For example, the extended CPUID
  leaf does not report PREFETCHW today, which 64-bit Windows 8.1 and later require
  (whether it checks the bit or just runs the instruction is unverified).
- **P3** VHD/VHDX image support (a stock-ISO install onto qcow2 or raw does not need it).
- **P1** Timers and interrupt plumbing Windows needs (local APIC timer, RTC, ACPI
  power-management timer), PAT/MTRR behaviour. **P3** HPET (promote to P1 if the boot needs it): I believe Windows runs
  without one on other hypervisors, so add it only if the boot needs it (unverified).
- **P1** 32-bit applications inside Windows (the M2 work pays off here).
- **P1** Windows 11's TPM/Secure Boot checks: use the supported install-time bypasses
  while the TPM is out of scope.
- **P3** Multi-vCPU scaling and interrupt/exit costs under a Windows workload.
- **P3** Emulated NVMe (Windows 10/11 drives it without extra drivers) for a no-ISO
  install; optional Hyper-V-style paravirtual hints if they pay for themselves.
- **Exit:** a stock Windows 10 and Windows 11 ISO installs, boots to desktop, runs ordinary
  applications on multiple vCPUs; boot and install times recorded.

## Future (unordered, owner schedules)

Everything else on the earlier wish list is scheduled in M1–M4 or MU above, or is the separate hardware-coverage track below. What remains here:

- **Windows 7:** left for the future. If it is revisited, real CSM (legacy BIOS layer,
  needs real-mode execution) stays out of scope; the idea to check first is UEFI plus a
  small shim that fakes the legacy video call, assuming Windows 7 interprets that call in
  software (unverified).
- **Front end / native apps:** the window shell is the easy part. The real work is in the
  emulator: zero-copy display, input capture, cursor, resize, clipboard, audio, and
  usually a helper agent in the guest (several of these arrive in M3, M4 and MU).
  Depends on the management interface in MU. Packaging and signing (the Hypervisor
  entitlement) also belong here.
- **Software TPM** if Windows 11 users need it.

## Separate track: hardware coverage

Runs beside the milestones and does not gate them. It validates the CPU feature floor and
the guest-visible behaviour on every M-series generation we claim (M1 is supported but
unverified today; M2 and M4 are the machines we have run on), using the owner's machines
for the runs. Scheduled by the owner; results are recorded per chip.

## How performance is handled

Performance is expected only where it matters: translated 64-bit code and 32-bit user
programs. Boot-time 16-bit and 32-bit code is interpreted and judged on correctness.

Each milestone adds a benchmark for its own workload from existing public suites (we do
not author benchmarks), recorded once against QEMU and then re-run only when a feature
completes. A milestone is not closed with a known wasteful design, but a performance gap
against native may stay open if labelled as a gap.

## Open questions for the owner

1. Test hygiene first: OK to start with the one-time prune of the scratch area (keeping
   what current records cite) before anything else? Deleting is not reversible, so I will
   list what goes before removing it.
2. Should qcow2 land before or after the configuration-format decision? My suggestion:
   decide the format first (a day of design), build qcow2 against it.
