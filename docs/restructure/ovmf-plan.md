# UEFI boot with OVMF: plan (prototype first)

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or
> superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

Status: December 2, 2026. **Stage P (the prototype) is done**: the stock OVMF image boots Debian through GRUB under
natemu at 1, 2 and 4 vCPUs ([findings](ovmf-prototype-findings.md)). Stages 1-6 below are redrafted from those findings
and await an independent review, then the owner; nothing in them is started. Drafted December 1, 2026 and revised the
same day after an independent review (`etc/e820` in QEMU's shape, every fw_cfg selector claimed, OVMF's reset path
through CF9H, four more unknowns; fw_cfg before milestone P-A instead of CMOS, the table-loader script from walking the
built tables, the natemu-rate firmware build not gating the board work). Owner direction (December 1, in discussion):
M3 starts; stock OVMF (`OvmfPkgX64`) on natemu's i440FX identity, not Cloud Hypervisor's build, microvm, bhyve or
UefiPayloadPkg; Q35 later as a second machine type if a need appears, so nothing here bakes i440FX in; prototype first,
then plan the rest from what it finds.

**Goal (M3, [roadmap](../roadmap.md)):** unmodified installers of named distributions boot via UEFI from disk and ISO,
through OVMF, alongside the existing direct kernel boot.

**Goal of the prototype:** the stock OVMF image, built from the pinned edk2, runs under natemu to its boot manager, then
boots Debian through GRUB from a virtio disk and an installer ISO, at 1, 2 and 4 vCPUs; every unknown below gets an
answer; the firmware's boot time is a framework number against QEMU's.

**Architecture:** the firmware boot mode (M2 Part 2, [firmware-mode.md](firmware-mode.md)) already maps a firmware
image read-only below 4 GiB, drops stores to it and runs OVMF from the reset vector to SEC (case `boot/ovmf-natemu`).
It boots a bare board today: no PCI bus, no virtio, no display (`linux.rs`, `prepare_firmware`). The prototype gives it
the kernel boot's board plus the pieces OVMF's QEMU path reads: QEMU's firmware-config device (fw_cfg) with the
memory map, CPU count and natemu's own ACPI and SMBIOS tables, the PIIX3 ISA bridge (with its reset register, CF9H)
and PIIX4 PM function at 00:01.0 and 00:01.3 (config space only), a PCI window where OVMF places BARs, and the debug
console at port 402H. With `etc/e820` present OVMF never reads the CMOS memory bytes (`MemDetect.c:478-481`), so
those are left to stage 1.

**Spec:** edk2-stable202608 (`tests/resources.toml` `edk2-src`), read for behaviour: `OvmfPkg/Library/PlatformInitLib`
(memory, PCI window, PIIX4), `OvmfPkg/Library/AcpiTimerLib`, `OvmfPkg/AcpiPlatformDxe` and
`OvmfPkg/Library/AcpiPlatformLib/QemuFwCfgAcpi.c` (table loader), `OvmfPkg/Library/QemuFwCfgLib`,
`OvmfPkg/Library/PlatformBootManagerLib/BdsPlatform.c`, `OvmfPkg/QemuVideoDxe`. QEMU's `docs/specs/fw_cfg.rst` and
`hw/acpi/bios-linker-loader.c`'s command layout as a specification. Behaviour references only, no code adapted (QEMU is
GPL; edk2 is BSD-2-Clause-Patent and is not linked into natemu either).

## Why this build (summary of the December 1 survey)

Four read-only source reviews of the candidates in the pinned edk2 found:

- **OvmfPkgX64 (stock).** Accepts natemu's host bridge (8086:1237). Every timer reads the PM base from 00:01.3 register
  40H (`BaseRomAcpiTimerLib.c:132`); with nothing there it reads port 6 and hangs. RAM size from fw_cfg `etc/e820`,
  else CMOS 34H/35H and 5BH-5DH; zero CMOS means 16 MiB and a broken boot (`MemDetect.c:478-519`). ACPI and SMBIOS
  come only from fw_cfg (QEMU's table loader). Without fw_cfg it still runs (memory from CMOS, CPUs by a 50 ms
  broadcast wait, a boot option per disk), but boots no OS usefully. Drivers for everything natemu has: Virtio10
  (modern virtio-pci), QemuVideoDxe (1234:1111), PS/2 behind an ISA bridge, AHCI, NVMe, USB; El Torito works on a
  512-byte-sector disk (`ElTorito.c:70`).
- **CloudHv.** Keyed on host bridge 0x0D57, which switches the shared libraries to Cloud Hypervisor's platform in
  about 15 places: PVH memory map, its ports 600H/608H, a fixed PCI window, and a serial-only console
  (`BdsPlatform.c:266`). Its image has no display, PS/2 or USB drivers. Rejected: a fork plus an untried combination.
- **Microvm** needs a device tree, ECAM and the GED device; **bhyve** an HPET, its own ports and display. Rejected.
- **UefiPayloadPkg** (natemu as the bootloader handing over a HOB list) skips PEI and the chipset, but needs a custom
  build (no virtio on X64, ECAM-only segment library, HPET timer by default), an ISA bridge for PS/2 anyway, and no VMM
  uses it on x86. Rejected for now.

## Global constraints

- **The direct kernel boot is unchanged.** Every existing case and benchmark runs byte-for-byte as at the base; firmware
  boot pieces are installed only in firmware boots unless a stage says otherwise and re-checks the affected families.
- **No i440FX constants baked in** (owner: Q35 may follow): the ACPI builder takes the machine type as an input; config
  space has one implementation behind the CF8/CFC ports; the PCI window is computed per boot; slot placement knows which
  slots the chipset reserves (01 on i440FX, 1F on Q35).
- **Numbers only from framework cases** (AGENTS.md): every time or count quoted comes from a `tools/natemu-test` case,
  named with its machine. Timings on the Mac mini M4; QEMU 11.1.2 on the same Mac is the control.
- **Firmware stays upstream source.** Build-time settings (`build --pcd`, `-D`) in the recipe are allowed; source patches
  are not, unless a finding shows no other way, and then they need the owner's word.
- **Permissive only:** QEMU and Linux are behaviour references, never sources of code.

## Stage P: the prototype

**Done, December 2, 2026** (branch `m3-uefi`, commits cec27f74 to e6cb4f72). The stock image reaches its boot manager
and EFI shell, draws on the Bochs display, takes PS/2 keys, powers off and resets, and boots the Debian 13 cloud image
through shim and GRUB to login at 1, 2 and 4 vCPUs with natemu's ACPI and SMBIOS tables from fw_cfg; no firmware source
patch, no stop or assert. Eleven of the thirteen unknowns have answers; U11 (time against QEMU) and the natemu half of
U10's media question were still running. Not foreseen: two virtio conformance fixes (Subsystem Device ID, virtio-blk's
optional limits), and variables that live in RAM only (U13). Each answer with its case, run and machine, the
deviations and the open items: [ovmf-prototype-findings.md](ovmf-prototype-findings.md). The tasks below are kept as
the record of what was asked; the unticked ones are carried into stages 1-6.

Branch `ovmf-proto` off main (built as `m3-uefi`). Prototype quality: correct, tested by framework cases, but not
polished; what survives review may be kept in stages 1-6, decided in the redraft. Each task ends with `tools/natemu-test run` on what it
touched; no gate until stage 6.

### Unknowns the prototype must answer

| # | Unknown | How it shows |
|---|---|---|
| U1 | Does `build --pcd gEfiMdePkgTokenSpaceGuid.PcdFSBClock=24000000` override the fixed-at-build APIC rate (natemu's crystal is 24 MHz, CPUID 15H; OVMF assumes 1 GHz, `OvmfPkgX64.dsc:696`)? | Boot-manager timeouts and the firmware's 10 ms tick, timed against the host |
| U2 | Does QemuVideoDxe drive natemu's Bochs display (BAR2 has DISPI at 500H; 400H-41FH read 0, writes dropped)? Does the boot manager draw? | Control API `snapshot` PNG of the boot manager |
| U3 | Do the firmware's PS/2 drivers work with natemu's 8042 (self-test, keyboard reset, timeouts)? | Control API `send_input` moves the boot-manager menu |
| U4 | Where does OVMF put BARs and can natemu decode and map them there (mapped device memory for BAR0 of the display, the 3-4 GiB alias)? Low RAM above 2 GiB gives a window from C0000000H; 2 GiB or less (every small-RAM run) gives one from 80000000H (`MemDetect.c:84-85`). | Debug log's PCI resource map; the display and disk working at 3 GiB and at 2 GiB of low RAM |
| U5 | Which MSRs, CPUID leaves, control-register bits and instructions does the firmware touch that natemu refuses or gets wrong (MTRR programming, PAT, XSAVE, CR4 bits, the interpreter's instruction list in the AP trampoline, REP INSB: every fw_cfg read is `IoReadFifo8`, `QemuFwCfgPei.c:75,82`)? Known and harmless below 64 GiB: OVMF trusts the CPU's 40 physical address bits only on AMD and assumes 36 on natemu's Intel identity (`MemDetect.c:726-735`). | Stops and #GPs in the debug log; natemu's stop reports |
| U6 | Does the firmware's AP start-up (MpInitLib, its own 16-bit trampoline) work at 2, 4 and 8 vCPUs, with and without fw_cfg's CPU count? | Debug log's CPU count; boot time with and without |
| U7 | What do natemu's absent ports and pages return to the firmware's probes, and does any probe hang? | Debug log; natemu's device-access record |
| U8 | Does the firmware's RTC driver accept natemu's CMOS (valid-RAM bit, century, update-in-progress)? | `PcRtc` errors in the debug log; EFI `GetTime` from the shell |
| U9 | Does natemu's ACPI and SMBIOS, through QEMU's table loader, satisfy OVMF and then Linux booted from the firmware (FACS, DSDT, MADT without the AP mailbox, `_CRS` = the firmware's window)? | Linux's ACPI and PCI boot lines; `/sys/firmware/acpi/tables`; SMP and interrupts work |
| U10 | Do the Debian cloud image (its ESP and GRUB for EFI) and a Debian netinst ISO on a read-only virtio disk boot through GRUB, or do installers need a CD-ROM device (roadmap M3 exit note)? | GRUB menu on serial and display; installer's first screen; whether it finds its media |
| U11 | How long does the firmware take, cold and warm, against QEMU under TCG with the same image, and where does the time go (compiles, exits, busy-waits)? | Stage P8's bench case and a profile |
| U12 | Does a firmware-initiated reset and power-off work? Power-off writes SLP_TYP 0 and SLP_EN to PM1a control (`DxeResetShutdown.c:66-67`), which matches natemu's S5; reset writes CF9H, waits 50 us, then FEH to port 64H (`ResetSystemLib.c:31-34`), never the FADT's B040H. | `reset -s` and `reset` in the EFI shell end the run with the right power state |
| U13 | The flash probe: `QemuFlashDetected` stores to the image at FFC00000H from 64-bit DXE code (`QemuFlash.c:107-110`). natemu drops plain stores to the image but stops on other store forms (`unsupported_mmio`, [firmware-mode.md](firmware-mode.md) section 2). If the probe passes, variables live in RAM only, so boot entries an installer writes do not survive power-off (stage 4). | The debug log's flash and variable-store lines |

### P0: firmware build for natemu

**Files:** `tools/boot/ovmf/container.sh`, `tests/boot/built_inputs.py`, `tests/resources.toml` (if a new derived input).

P0 does not gate P1-P6: they start on the stock image (a wrong APIC rate only stretches the firmware's 10 ms tick about
42 times; its delays use the PM timer).

- [x] Build a second image from the same pinned source with the APIC rate set for natemu: add
  `--pcd gEfiMdePkgTokenSpaceGuid.PcdFSBClock=24000000` (U1) to a second `build` invocation. Keep the stock image
  (references and the QEMU control use it). DEBUG, GCC, `SMM_REQUIRE=FALSE`, `SECURE_BOOT_ENABLE=FALSE`, as today.
  Editing `container.sh` makes the stock `ovmf` input stale too: one rebuild of both (about 90 minutes), re-checking
  the `ovmf` suite's lock.
- [x] Declare it as an input (`ovmf-24mhz`; `ovmf-natemu` is already a case name) with provenance, as `ovmf` is; its
  outputs `OVMF.fd` and the maps.
- [x] If `--pcd` cannot override a fixed-at-build PCD, record it and fall back to the stock image; U1's alternatives
  (natemu's APIC at 1 GHz, or a one-line source patch) become an owner decision, not a prototype change.

### P1: the debug console

**Files:** new `crates/host/src/debugcon.rs`, `crates/host/src/linux.rs`, `crates/cli/src/config.rs`.

- [x] Port 402H: reads return E9H (OVMF's `DebugIoPortQemu.c` probe), writes append to a file named by
  `debug.debugcon = "PATH"` (off by default, every boot kind). One port exit per byte: documented as a debugging aid,
  never on in bench cases.
- [x] Unit test: probe value; bytes reach the file in order.

### P2: the board in firmware boots

**Files:** `crates/host/src/linux.rs` (`prepare_firmware`, the device installation it shares with `prepare`),
`crates/host/src/pci/mod.rs`, `crates/host/src/pci/place.rs`.

- [x] Remove `prepare_firmware`'s refusals of virtio devices, the PCI bus and the display; install them as the kernel
  boot does (one shared function, not a copy). Still refused: kernel, initrd, command line (the firmware loads those).
  No ACPI tables, SMBIOS or e820 written by the loader in a firmware boot, and no AP mailbox.
- [x] Slots: in a firmware boot slot 01 belongs to the chipset functions (P4); the first disk moves to the first free
  slot after the fixed ones (net stays at 02: its slot is in Linux's interface name). Kernel boots keep today's slots.
- [x] Virtio devices on PCI only in firmware boots (OVMF's X64 build has no virtio-mmio discovery); refuse
  `transport = mmio` there with a message saying so.

### P3: minimal fw_cfg (memory map and CPU count)

**Files:** new `crates/host/src/fw_cfg.rs`, `crates/host/src/linux.rs`.

Before milestone P-A, so the firmware gets its memory from `etc/e820` and its CPU count from fw_cfg (no 50 ms
broadcast wait); the CMOS memory bytes are not needed (`MemDetect.c:478-481`, `:545-547`, `:1314-1316`) and move to
stage 1 with D5.

- [x] The port interface only (QEMU's `fw_cfg.rst`): selector 510H (16-bit write), data 511H (byte reads, advancing);
  item 0000H "QEMU", 0001H feature word 1 (traditional interface, no DMA), 0005H CPU count, 0019H file directory
  (big-endian count, then size, select, name entries), files from 0020H. No DMA (514H) and no writes: OVMF reads
  without DMA, and nothing here needs writes.
- [x] **Every selector is claimed:** an unknown selector, and a read past an item's end, read as zeros. natemu's
  unassigned-port rule (all-ones, `devices.rs:130-136`) must not apply: the stock build's `QemuKernelLoaderFsDxe`
  reads the kernel, initrd and command-line size items (`QemuKernelLoaderFsDxe.c:58-69`) and would take all-ones as
  4 GiB blobs.
- [x] `etc/e820` in QEMU's shape, not the kernel boot's map: one RAM entry `[0, low RAM end)` and, with high RAM, one
  `[4 GiB, 4 GiB + high)`, nothing else. OVMF counts low RAM only from entries that start exactly at its running total
  from 0 (`MemDetect.c:174-188`) and turns other entries into reserved ranges; `Layout::e820()`'s reserved page 0 and
  its 1-16 MiB carve-outs (`boot.rs:357-366`) would give it no low RAM and reserve RAM it uses itself (page tables and
  firmware volumes from 800000H). The firmware itself keeps the legacy hole out of its map.
- [x] Unit tests: the directory and item reads byte-exact; an unknown selector reads zeros; the e820 file for 256 MiB,
  2 GiB, 3 GiB, and 3 GiB + 1 GiB high.

### P4: PIIX3 ISA bridge and PIIX4 PM function, config space only

**Files:** new `crates/host/src/pci/chipset.rs`, `crates/host/src/pci/mod.rs`.

- [x] 00:01.0: 8086:7000, class 0601H (ISA bridge), header type 80H (multi-function), command register I/O enabled.
  Registers written by firmware (PIRQ routing 60H-63H) are stored and otherwise ignored: natemu's interrupt routing
  is its own (`_PRT`), not the PIRQ links.
- [x] PIIX3's reset control register at port CF9H (U12): OVMF's reset writes 06H there first (`ResetSystemLib.c:31-34`);
  natemu has no device there today, so the write is dropped and the reset falls through to port 64H. A write with bit 2
  set ends the run with the reset power state, as port 64H's FEH does; a stated device, firmware boots first.
- [x] 00:01.3: 8086:7113, class 0680H, register 40H reads B001H (PM base B000H, I/O), register 80H bit 0 set (PM I/O
  enabled), so OVMF's PEI skips programming them (`PlatformInitLib/Platform.c:348-404`) and every timer reads
  B000H + 8, natemu's PM timer. Writes to 40H and 80H dropped (natemu's PM block does not move); stated as a
  deviation.
- [x] Unit tests: the config reads OVMF makes; Linux's view (`lspci`-equivalent read of every register the PIIX quirks
  read) in a later case.

**Milestone P-A:** the firmware reaches its boot manager with the minimal fw_cfg (no ACPI or SMBIOS yet). Case `boot/fw-shell-natemu` (new, family
`tests/boot`): firmware boot, 1 vCPU, 3 GiB, debug console on; pass = the debug log reaches BDS and the EFI shell
prompt appears on COM1. Answers U5, U7, U8 partly; U2 and U3 by a snapshot and a key press through the control API.

### P5: the PCI window where OVMF puts it

**Files:** `crates/host/src/pci/mod.rs` (`platform::WINDOW`), `crates/host/src/boot/acpi.rs` (`_CRS`).

- [x] OVMF allocates 32-bit BARs bottom-up in [Uc32Base, FC000000H), Uc32Base = 4 GiB - pow2floor(4 GiB - low RAM
  end) (`PlatformInitLib/MemDetect.c:84-85`, `Platform.c:184-193`). natemu's window is fixed at E0000000H-F0000000H
  and a BAR outside it never decodes (`pci/mod.rs:30-34`). Make the window a per-boot value computed by the same
  formula in firmware boots, and declare it in the DSDT's root-bridge `_CRS`; kernel boots keep the fixed window.
  The fixed window is assumed in two more places: `Layout::e820()`'s window check (`boot.rs`) and the mapped-region
  cap `MAX_MAPPED_BYTES` (256 MiB of mapped BARs in total, independent of their addresses, `abi/src/execution.rs`).
- [x] Check the mapped-device path for BARs anywhere in the window (the resident's alias of the 3-4 GiB hole, the
  256 MiB mapped-region cap) at 3 GiB of low RAM (window C0000000H-FC000000H); at 2 GiB (window from 80000000H) record
  what breaks (U4) and refuse that combination for now if it is not cheap.
- [x] natemu's BARs are all 32-bit memory BARs (virtio `Mem32`), so OVMF's 64-bit window is unused; confirm in the log.

### P6: ACPI and SMBIOS through fw_cfg

**Files:** `crates/host/src/fw_cfg.rs`, new `crates/host/src/boot/table_loader.rs`, `crates/host/src/boot/acpi.rs`
(inputs only), `crates/host/src/boot/smbios.rs`, `crates/host/src/linux.rs`.

- [x] Files: `etc/acpi/tables`, `etc/acpi/rsdp`, `etc/table-loader`, `etc/smbios/smbios-anchor`,
  `etc/smbios/smbios-tables`.
- [x] The loader script from the built tables, leaving the builder as it is: build the tables at base 0 with today's
  builder, walk RSDP to XSDT to its entries to the FADT's FACS and DSDT fields, and emit ALLOCATE `etc/acpi/tables`
  (64-byte aligned, high zone) and `etc/acpi/rsdp` (16-byte aligned, F-segment zone), ADD_POINTER per pointer field,
  ADD_CHECKSUM per table and the RSDP. OVMF harvests tables only through ADD_POINTER targets, skips the RSDT and XSDT
  and publishes its own RSDP and XSDT (`Library/AcpiPlatformLib/QemuFwCfgAcpi.c:980-1030`), so the RSDP's own bytes
  matter little. (A builder that records its pointer fields itself is the stage-2 alternative if walking proves
  fragile.)
- [x] Firmware-boot tables: no AP wakeup mailbox in the MADT (the firmware parks its own APs; Linux starts them by
  INIT and SIPI), the root bridge's `_CRS` from P5, the PS/2, pvpanic and COM1 entries as in kernel boots.
- [x] Unit test modelling OVMF's harvest: replay the script on a byte buffer at a chosen base, follow the ADD_POINTER
  targets, and check that the installed set is exactly FACP, FACS, DSDT and APIC (plus any other table natemu adds),
  each with a valid checksum and pointers that resolve inside the buffer.

**Milestone P-B:** Linux boots through the firmware. Cases (new, `tests/boot`):
- `fw-debian-natemu`: the Debian cloud image the boot family already uses, as a virtio disk, firmware boot at 1, 2 and 4
  vCPUs; pass = GRUB loads, Linux reaches login (the same login marker the direct boot cases use), the kernel's log
  shows ACPI with natemu's tables, all CPUs online, the disk and network up. First check: the image's ESP has GRUB's EFI
  binary at the removable-media path or a boot entry OVMF creates for the disk (U10).
- `fw-installer-natemu`: a Debian 13 netinst ISO as a read-only virtio disk, a new resource pinned by hash from
  Debian's archive tree (`cdimage.debian.org/cdimage/archive/...`; current-release URLs vanish at the next point
  release); pass = GRUB's menu on COM1 and the installer kernel's first screen (serial console, or a display
  snapshot); record whether it finds its media (U10).

Variables live in RAM in the prototype (U13): an installed system boots through the disk's removable-media path
(`\EFI\BOOT\BOOTX64.EFI`) or the entry OVMF creates per disk, not through entries an installer wrote.

### P7: reset and power-off

- [x] EFI shell `reset -s` powers off (SLP_TYP 0 and SLP_EN to PM1a control, natemu's S5) and `reset` reboots (CF9H
  from P4, else port 64H's FEH); both end the run with the right power state (U12). Add to `fw-shell-natemu`.

### P8: how long it takes

**Files:** `tests/bench/family.toml`, a runner under `tests/bench/`.

- [x] Bench case `fw-boot-natemu`: firmware boot of the cloud image, 1 and 4 vCPUs, debug console off; times from
  launch to (a) the boot manager (a COM1 marker: BDS's first line, or GRUB's), (b) Linux's first kernel line, (c) login;
  cold (empty translation cache) and warm (cache filled by an untimed boot). Control: `fw-boot-qemu`, QEMU 11.1.2 under
  TCG, machine `pc`, the stock image, same disk, same CPUs and RAM. Mac mini M4.
- [ ] One profile of a cold firmware boot (the sampler) to say where the time goes: compiles, exits, busy-waits (U11).

### P9: findings and redraft

- [x] `docs/restructure/ovmf-prototype-findings.md`: each unknown's answer, each fix, the numbers with case and machine.
- [x] Redraft stages 1-6 below from the findings.
- [ ] Independent review of the redraft; then the owner.

**Rough cost (as guessed before the run):** 20-40 agent hours, most of it in P2, P5 and P6, plus one 90-minute
firmware build. What happened: built between December 1 and 2 by parallel agents; the firmware build takes about 90
seconds on the x86 box (observation), and the work the guess missed was in the two virtio fixes, not in P5.

## Stages 1-6 (redrafted from the prototype's findings, December 2, 2026)

Each stage names its unknown-numbers (U1-U13) from [the findings](ovmf-prototype-findings.md). Branch `m3-uefi`
continues; every stage stacks on its head. Each task ends with `tools/natemu-test run` on what it touched; the gate
runs once per landing (stage 6).

### What the prototype settles

- **Kept as it is** (reviewed, tested by framework cases): fw_cfg's port interface, `etc/e820` and the CPU count
  (`fw_cfg.rs`, reviewed, fixes 01e8876a); the table loader built by walking the tables (`boot/table_loader.rs`,
  reviewed, 80b676d3: the builder that records its own pointers is not needed); the per-boot PCI window
  (`pci::platform::Window`, reviewed, 378d7deb); the chipset functions and CF9H (`pci/chipset.rs`); the debug console
  (`debugcon.rs`); the cases `fw-shell-natemu`, `fw-shell-natemu-2g`, `fw-debian-*`, `fw-installer-*`,
  `ovmf-24mhz-pcd` and the bench cases `fw-boot-qemu` and `fw-boot-natemu`.
- **To bring to merge quality** (stage 1): the shared board function in `linux.rs` (the largest prototype change, not
  yet reviewed as a whole); the virtio-blk change (review pending); the Subsystem Device ID's two values; the two
  cosmetic ACPI fixes on their own branch; the deviation records and the configuration page.
- **No longer needed:** the CMOS memory bytes (OVMF takes memory from `etc/e820`; no target reads CMOS); a refusal at
  2 GiB of RAM (both windows work); a firmware source patch (none was needed); a CD-ROM device for Debian's installer
  (U10: it finds its media on a read-only virtio disk under QEMU; natemu's own answer pending); fw_cfg's DMA interface,
  unless U11's numbers say the byte interface costs time; the 90-minute rebuild (about 90 seconds, observation).
- **New work:** persistent variables are now certain to be needed (U13: RAM only); the Subsystem Device ID for kernel
  boots (a decision, D5); a user-facing way to boot through UEFI and to get a firmware image (the prototype uses the
  development option `--firmware` and the test framework's built image; D6); the boot manager does not start the EFI
  shell by itself, so boot order needs fw_cfg's `bootorder` once there is more than one disk; a run of an installer to
  its end and a boot of what it installed (the prototype stops at the installer's media scan).

### Stage 1: the firmware board, merge quality

The prototype's code reviewed and finished, so that `m3-uefi` could land on main as it stands: a firmware boot of a
disk image that carries its own boot loader, without persistence. No new behaviour except the two ACPI fixes and D5.

**Files:** `crates/host/src/linux.rs` (`Boot::board_and_devices`, `prepare_firmware`), `crates/host/src/virtio/block.rs`,
`crates/host/src/virtio/pci.rs`, `crates/host/src/pci/chipset.rs`, `crates/host/src/pci/place.rs`,
`crates/host/src/boot/acpi.rs`, `docs/restructure/boot-handoff.md`, `docs/restructure/firmware-mode.md`,
`docs/configuration.md`, `tests/boot/family.toml`.

- [ ] Fold in the two cosmetic fixes from their branch: the PIIX4 PM function's revision 03H (Linux's "Found PM-Timer
  Bug"), and the root bridge's I/O ranges 0000-0CF7 and 0D00-FFFF in a firmware boot's `_CRS` ("can't claim [io
  0xb000-0xb03f]"); add both kernel lines to `fw-debian-natemu-*`'s in-guest checks as lines that must be absent.
- [ ] Close the review of the virtio-blk change (e6cb4f72): substantive points fixed, each with a unit test.
- [ ] Independent review of `linux.rs`'s shared board function against the kernel boot at the base: the same devices,
  slots, interrupt lines and tables in a kernel boot, byte for byte (a unit test comparing a kernel boot's config
  space, ACPI and e820 bytes with the base's, for the default board and one with every device).
- [ ] D5, as decided. Recommended: kernel boots also take Subsystem Device ID 40H + device ID (one value, what the
  virtio specification asks for; Linux does not read it), and do not take the PIIX functions (slot 01 would move
  every kernel boot's first disk and nothing a kernel boot runs reads them). The CMOS memory bytes: dropped. If the
  Subsystem ID changes for kernel boots: re-run the affected families and update the `lspci`-shaped expectations.
- [ ] Audit against "no i440FX constants baked in": the chipset slot, CF9H, the PM function and the window formula
  are reached through one place each (`pci::chipset`, `pci::platform`), so a second machine type replaces a module, not
  call sites. Fix what is not; no Q35 code.
- [ ] Record the deviations of the findings page in `boot-handoff.md` ("Typed refusals" and its neighbours) and the
  firmware board in `docs/configuration.md` (what a firmware boot accepts and refuses).
- [ ] U7: pull the device-access record of one `fw-shell-natemu` boot and list the absent ports and pages the
  firmware touches in the findings page. U6 without fw_cfg's count is dropped (natemu always gives the count).
- [ ] The affected tier on the stage's head (both halves), then a decision whether stage 1 lands on main by itself
  (stage 6's first landing).

**Cost:** 8-14 agent hours. Confidence: medium-high; the unknown is what the two reviews find.

### Stage 2: fw_cfg finished

**Files:** `crates/host/src/fw_cfg.rs`, `crates/host/src/linux.rs`, `crates/cli/src/config.rs`,
`tests/boot/run_fw_shell.py` or a new case.

- [ ] `bootorder`: the firmware's boot order from the config's device order (QEMU's device-path strings for a
  virtio-blk PCI function; OVMF's `QemuBootOrderLib` is the consumer, read it first). Case: two disks, each bootable,
  the configured one boots in either order.
- [ ] `etc/boot-menu-wait` only if stage 5 needs the menu held open for a key; otherwise not built.
- [ ] `etc/hardware-info`: only if D1 chooses the paravirtual store (stage 4).
- [ ] DMA (port 514H): only if `fw-boot-natemu` shows the firmware phase measurably slower than QEMU's and a profile
  puts the time in fw_cfg reads. The ACPI tables and the e820 file are a few kilobytes; expected: not built.

**Cost:** 3-6 agent hours without DMA; DMA adds 4-6. Confidence: medium (the device-path strings are fiddly).

### Stage 3: the firmware image and the user's option

Today a user must find or build an OVMF image and pass `--firmware`; `[boot.uefi]` is refused as "planned (M3)".

**Files:** `tools/boot/ovmf/container.sh`, `tools/boot/ovmf-24mhz/container.sh`, `tests/boot/built_inputs.py`,
`tests/resources.toml`, `crates/cli/src/config.rs`, `docs/configuration.md`, `README.md`, `tests/boot/family.toml`.

- [ ] U1's open half as a case: the stock image's tick against the host under natemu (a shell `stall` or the boot
  manager's timeout, timed), with the 24 MHz image beside it. This is D3's evidence. The prototype's cases all pass
  on the stock image, so the stretch does not break a boot; the question is only menu timeouts and the firmware's
  timer events.
- [ ] D3, as decided. If the 24 MHz build is kept, it becomes the image natemu's cases and users run, and the stock
  image stays the QEMU control's; if natemu's APIC timer moves to 1 GHz, the `ovmf-24mhz` input is deleted.
- [ ] A RELEASE build as a declared input (the DEBUG image stays for the cases that read the debug log); the bench
  case states which it times.
- [ ] D6, as decided: `[boot.uefi]` (and `--uefi`) as the user-facing firmware boot. Its image either a path the user
  gives (their own OVMF; any stock build must work, which bears on D3) or one natemu fetches (a release asset built by
  the recipe, its hash recorded, never required). `--firmware` stays the development option.
- [ ] README: how to boot a disk image through UEFI and what the user sees, by the README's rules.

**Cost:** 6-10 agent hours. Confidence: medium; D3 and D6 are owner decisions that change the size.

### Stage 4: persistent variables

U13: with the image as ROM, OVMF keeps variables in RAM and loses them at power-off. A cloud image does not care (it
boots from the removable-media path). An installed system often does: an installer writes a boot entry and, on some
distributions, installs no removable-media loader, so after a power-off the firmware would not find it. (From my
knowledge of installers, to be confirmed by stage 5's first installation.)

Three routes; D1 chooses. A short design with an independent review comes before code, whichever is chosen.

- **(a) A flash device for the variable region** (recommended). The image's first 84000H bytes (the variable store,
  event log and spare area of the 4 MiB `OVMF.fd`) become a device that follows the CFI command set OVMF's
  `QemuFlash.c` uses (read array, byte program, block erase, clear and read status), backed by a file per VM; the code
  part stays ROM. Works with every stock OVMF and needs no fw_cfg change. The cost is in natemu's memory paths, not in
  the device: today an image page is shadowed read-only and a store is dropped; here a store to the region must reach
  a device, and while the device is not in read-array mode reads must reach it too (the shadows of those pages dropped
  and restored). The firmware reads the store as memory, so read-array mode must stay mapped.
- **(b) QEMU's paravirtual variable store** (`uefi-vars`, found through `etc/hardware-info`): the host implements the
  variable services themselves, including authenticated writes, so it is the only route that could protect Secure
  Boot variables without SMM (D2). It needs a firmware built for it (a build option, not a patch: unverified in the
  pinned edk2) and a host-side implementation of the UEFI variable rules written from the specification (QEMU's is
  GPL). Much larger than (a).
- **(c) Saving OVMF's RAM store** (the pre-reserved block of U13's log) to a file at power-off: no device, but it
  depends on an address the firmware chooses, loses everything on a crash, and is no specified interface. Rejected
  unless (a) proves much more expensive than estimated.

Tasks for (a):

**Files:** new `crates/host/src/flash.rs`, `crates/host/src/execution.rs` (`prepare_with_firmware`),
`crates/host/src/linux.rs`, the resident's `mmio` paths (`mmio::ones`, `mmio::device`, `copy_rom`, the interpreter's
ROM class), `crates/cli/src/config.rs`, `docs/restructure/firmware-mode.md`, `tests/boot/`, `tests/interp/`.

- [ ] Experiment first: with a stub that claims the region and logs, record which store and read forms OVMF's
  `QemuFlash.c` and the variable driver use on the region, from PEI to the shell and through one `SetVariable` (the
  prototype saw only the probe's two MOV stores). The design follows from that list.
- [ ] The device model and its unit tests (the command sequences, the status register, a file that survives).
- [ ] The memory paths: a region of the image with a device behind it, mapped read-only in read-array mode, trapped
  otherwise, in the interpreter, the resident's `copy` and the shadows; the forms the experiment did not see stay
  typed refusals. Cases in `tests/interp` as for the ROM (`r-rom-*`, `l64-rom*`).
- [ ] A variables file per VM: created from the image's own region on first boot, named in the config.
- [ ] Case `fw-vars-natemu`: set a variable in the shell, power off, boot again, read it; and the same boot entry
  surviving a `reset`. The debug log says "QEMU Flash: detected" instead of U13's lines.
- [ ] Kernel boots and firmware boots without a variables file are unchanged (the affected tier).

**Cost:** (a) 20-35 agent hours; (b) 50-90. Confidence: low for both. (a)'s risk is the resident's memory paths, the
part of natemu where a mistake costs most; the experiment in its first task is there to narrow it.

### Stage 5: installers

U10: Debian's netinst ISO boots as a read-only virtio disk and, on the reference, the installer finds its media there,
so the CD-ROM device stays in M4 unless a named installer needs it. The prototype stops at the media scan.

**Files:** `tests/boot/run_fw_boot.py`, `tests/boot/family.toml`, `tests/resources.toml` (one pinned ISO per named
distribution), `docs/restructure/ovmf-prototype-findings.md` or a new findings page.

- [ ] Close U10 for natemu: `media.txt` of `fw-installer-natemu` says the installer found its media.
- [ ] Debian to its end: the ISO and an empty target disk, the installation answered on COM1 (a preseed file where
  the installer takes one), power-off, then a boot of the installed disk to login. With stage 4 this goes through the
  entry the installer wrote; a case for each. The QEMU reference case first, as in the prototype.
- [ ] The same for each named distribution (D4), one at a time, each first on QEMU. An installer that needs the
  display is driven by snapshots and `send_input`. What each needs that natemu lacks is a finding, fixed if it is
  small, brought to the owner if it is a device (a CD-ROM drive, USB, a second display mode).
- [ ] Roadmap M3 P3 (recommended there): a Windows PE boot probe, one run, findings only.

**Cost:** 10-20 agent hours for Debian and two more distributions, plus machine time (an installation under emulation
is long; these are stress-tier cases, not gate cases). Confidence: low: each installer is a new unknown, and the
prototype ran one of them to its first screen.

### Stage 6: tests, numbers, landing

**Files:** `tests/boot/family.toml`, `tests/bench/family.toml`, `docs/benchmarks.md`, `docs/testing.md`,
`docs/roadmap.md`, `docs/restructure/firmware-mode.md`.

- [ ] Tiers: `fw-shell-natemu` in smoke; the shell and `fw-debian-natemu-*` cases in the gate; the installer runs in
  the stress tier. Each new check shown to fail when it should (the prototype's cases already are).
- [ ] The cold-boot profile P8 left open, only if `fw-boot-natemu` is slower than the control beyond its noise.
- [ ] `docs/benchmarks.md`: a firmware-boot table from `fw-boot-natemu` and `fw-boot-qemu`, both on the Mac mini M4,
  with case, machine, commit and date; the control re-measured if its commit's inputs differ.
- [ ] Landing, decided before any gate runs. Proposed: two landings, each with one gate on its exact commit: stages
  1-3 (firmware boot of a disk image, no persistence), then stages 4-6. One landing at the end is the alternative if
  the owner prefers a single gate.
- [ ] Roadmap M3 brought up to date (what is built, what moved to M4).

**Cost:** 6-10 agent hours and two gates. Confidence: medium-high.

### Order and total

1, then 2 and 3 in parallel (both stack on 1), first landing; then 4 and 5 (5's Debian run can start on the cloud
image's fallback path before 4 is done; its "boots through the installer's entry" case needs 4), then 6. With route
(a): 53-95 agent hours; with route (b) about 30-55 more. Overall confidence: medium for stages 1-3 and 6 (the
prototype ran that code), low for 4 and 5 (the prototype only showed they are needed and that they start).

## Owner decisions

- **D1** Persistent variables: (a) flash device, (b) paravirtual store, (c) saved RAM store (stage 4). **Ripe.** The
  prototype found that the stock image runs with its flash as ROM and then keeps variables in RAM (U13), so M3 works
  without persistence for images with a removable-media loader, and not reliably for installed systems. Recommended:
  (a), with its experiment first.
- **D2** Secure Boot in M3 or not. **Ripe, tied to D1.** The prototype's image is built without it
  (`SECURE_BOOT_ENABLE=FALSE`) and nothing in the Linux boots needs it. Without SMM only route (b) protects the
  variables from the guest. Recommended: not in M3; revisit with Windows (M4), which is the guest that asks for it.
- **D3** The APIC timer rate: keep 24 MHz and build the firmware for it, keep 24 MHz and run stock images with a
  stretched tick, or move natemu's APIC timer to 1 GHz. **Nearly ripe.** Found: the build option works (U1) and costs
  a 90-second build (observation); every prototype case passes on the stock image, so the wrong rate breaks no boot.
  Missing: how long the stretched tick makes the boot manager's timeouts (stage 3's first task). It also depends on
  D6: if users bring their own OVMF, only the second and third options serve them.
- **D4** Which installers are "named" for M3's exit. **Ripe.** Found: Debian 13's cloud image boots and its netinst
  ISO starts without a CD-ROM device. Each further name costs a reference case, a natemu case and whatever it finds
  (stage 5).
- **D5** What kernel boots take from the firmware board. **Ripe.** Found: the CMOS memory bytes are not needed by
  anything; the PIIX functions are needed only by the firmware; the Subsystem Device ID 40H + device ID is what the
  virtio specification asks of every modern device, and kernel boots still present the bare ID. Recommended: the
  Subsystem ID for all boots, the PIIX functions for firmware boots only, no CMOS bytes (stage 1).
- **D6** (new) How a user boots through UEFI: `[boot.uefi]` with an image natemu fetches, an image the user supplies,
  or both (stage 3). The prototype has only the development option `--firmware` and the test framework's own build.
