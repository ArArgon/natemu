# UEFI boot with OVMF: plan (prototype first)

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or
> superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

Status: draft, December 1, 2026, revised the same day after an independent review (accept with required changes:
`etc/e820` in QEMU's shape, every fw_cfg selector claimed, OVMF's reset path through CF9H, four more unknowns;
alternatives taken: fw_cfg before milestone P-A instead of CMOS, the table-loader script from walking the built tables,
the natemu-rate firmware build not gating the board work; folded in below). Owner direction (same day, in discussion): M3 starts; stock OVMF (`OvmfPkgX64`) on
natemu's i440FX identity, not Cloud Hypervisor's build, microvm, bhyve or UefiPayloadPkg; Q35 later as a second machine
type if a need appears, so nothing here bakes i440FX in; prototype first, then plan the rest from what it finds. Only
stage P (the prototype) is meant to be executed from this draft; stages 1-6 are a sketch to be redrafted from the
prototype's findings.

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

Branch `ovmf-proto` off main. Prototype quality: correct, tested by framework cases, but not polished; what survives
review may be kept in stages 1-6, decided in the redraft. Each task ends with `tools/natemu-test run` on what it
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

- [ ] Build a second image from the same pinned source with the APIC rate set for natemu: add
  `--pcd gEfiMdePkgTokenSpaceGuid.PcdFSBClock=24000000` (U1) to a second `build` invocation. Keep the stock image
  (references and the QEMU control use it). DEBUG, GCC, `SMM_REQUIRE=FALSE`, `SECURE_BOOT_ENABLE=FALSE`, as today.
  Editing `container.sh` makes the stock `ovmf` input stale too: one rebuild of both (about 90 minutes), re-checking
  the `ovmf` suite's lock.
- [ ] Declare it as an input (`ovmf-24mhz`; `ovmf-natemu` is already a case name) with provenance, as `ovmf` is; its
  outputs `OVMF.fd` and the maps.
- [ ] If `--pcd` cannot override a fixed-at-build PCD, record it and fall back to the stock image; U1's alternatives
  (natemu's APIC at 1 GHz, or a one-line source patch) become an owner decision, not a prototype change.

### P1: the debug console

**Files:** new `crates/host/src/debugcon.rs`, `crates/host/src/linux.rs`, `crates/cli/src/config.rs`.

- [ ] Port 402H: reads return E9H (OVMF's `DebugIoPortQemu.c` probe), writes append to a file named by
  `debug.debugcon = "PATH"` (off by default, every boot kind). One port exit per byte: documented as a debugging aid,
  never on in bench cases.
- [ ] Unit test: probe value; bytes reach the file in order.

### P2: the board in firmware boots

**Files:** `crates/host/src/linux.rs` (`prepare_firmware`, the device installation it shares with `prepare`),
`crates/host/src/pci/mod.rs`, `crates/host/src/pci/place.rs`.

- [ ] Remove `prepare_firmware`'s refusals of virtio devices, the PCI bus and the display; install them as the kernel
  boot does (one shared function, not a copy). Still refused: kernel, initrd, command line (the firmware loads those).
  No ACPI tables, SMBIOS or e820 written by the loader in a firmware boot, and no AP mailbox.
- [ ] Slots: in a firmware boot slot 01 belongs to the chipset functions (P4); the first disk moves to the first free
  slot after the fixed ones (net stays at 02: its slot is in Linux's interface name). Kernel boots keep today's slots.
- [ ] Virtio devices on PCI only in firmware boots (OVMF's X64 build has no virtio-mmio discovery); refuse
  `transport = mmio` there with a message saying so.

### P3: minimal fw_cfg (memory map and CPU count)

**Files:** new `crates/host/src/fw_cfg.rs`, `crates/host/src/linux.rs`.

Before milestone P-A, so the firmware gets its memory from `etc/e820` and its CPU count from fw_cfg (no 50 ms
broadcast wait); the CMOS memory bytes are not needed (`MemDetect.c:478-481`, `:545-547`, `:1314-1316`) and move to
stage 1 with D5.

- [ ] The port interface only (QEMU's `fw_cfg.rst`): selector 510H (16-bit write), data 511H (byte reads, advancing);
  item 0000H "QEMU", 0001H feature word 1 (traditional interface, no DMA), 0005H CPU count, 0019H file directory
  (big-endian count, then size, select, name entries), files from 0020H. No DMA (514H) and no writes: OVMF reads
  without DMA, and nothing here needs writes.
- [ ] **Every selector is claimed:** an unknown selector, and a read past an item's end, read as zeros. natemu's
  unassigned-port rule (all-ones, `devices.rs:130-136`) must not apply: the stock build's `QemuKernelLoaderFsDxe`
  reads the kernel, initrd and command-line size items (`QemuKernelLoaderFsDxe.c:58-69`) and would take all-ones as
  4 GiB blobs.
- [ ] `etc/e820` in QEMU's shape, not the kernel boot's map: one RAM entry `[0, low RAM end)` and, with high RAM, one
  `[4 GiB, 4 GiB + high)`, nothing else. OVMF counts low RAM only from entries that start exactly at its running total
  from 0 (`MemDetect.c:174-188`) and turns other entries into reserved ranges; `Layout::e820()`'s reserved page 0 and
  its 1-16 MiB carve-outs (`boot.rs:357-366`) would give it no low RAM and reserve RAM it uses itself (page tables and
  firmware volumes from 800000H). The firmware itself keeps the legacy hole out of its map.
- [ ] Unit tests: the directory and item reads byte-exact; an unknown selector reads zeros; the e820 file for 256 MiB,
  2 GiB, 3 GiB, and 3 GiB + 1 GiB high.

### P4: PIIX3 ISA bridge and PIIX4 PM function, config space only

**Files:** new `crates/host/src/pci/chipset.rs`, `crates/host/src/pci/mod.rs`.

- [ ] 00:01.0: 8086:7000, class 0601H (ISA bridge), header type 80H (multi-function), command register I/O enabled.
  Registers written by firmware (PIRQ routing 60H-63H) are stored and otherwise ignored: natemu's interrupt routing
  is its own (`_PRT`), not the PIRQ links.
- [ ] PIIX3's reset control register at port CF9H (U12): OVMF's reset writes 06H there first (`ResetSystemLib.c:31-34`);
  natemu has no device there today, so the write is dropped and the reset falls through to port 64H. A write with bit 2
  set ends the run with the reset power state, as port 64H's FEH does; a stated device, firmware boots first.
- [ ] 00:01.3: 8086:7113, class 0680H, register 40H reads B001H (PM base B000H, I/O), register 80H bit 0 set (PM I/O
  enabled), so OVMF's PEI skips programming them (`PlatformInitLib/Platform.c:348-404`) and every timer reads
  B000H + 8, natemu's PM timer. Writes to 40H and 80H dropped (natemu's PM block does not move); stated as a
  deviation.
- [ ] Unit tests: the config reads OVMF makes; Linux's view (`lspci`-equivalent read of every register the PIIX quirks
  read) in a later case.

**Milestone P-A:** the firmware reaches its boot manager with the minimal fw_cfg (no ACPI or SMBIOS yet). Case `boot/fw-shell-natemu` (new, family
`tests/boot`): firmware boot, 1 vCPU, 3 GiB, debug console on; pass = the debug log reaches BDS and the EFI shell
prompt appears on COM1. Answers U5, U7, U8 partly; U2 and U3 by a snapshot and a key press through the control API.

### P5: the PCI window where OVMF puts it

**Files:** `crates/host/src/pci/mod.rs` (`platform::WINDOW`), `crates/host/src/boot/acpi.rs` (`_CRS`).

- [ ] OVMF allocates 32-bit BARs bottom-up in [Uc32Base, FC000000H), Uc32Base = 4 GiB - pow2floor(4 GiB - low RAM
  end) (`PlatformInitLib/MemDetect.c:84-85`, `Platform.c:184-193`). natemu's window is fixed at E0000000H-F0000000H
  and a BAR outside it never decodes (`pci/mod.rs:30-34`). Make the window a per-boot value computed by the same
  formula in firmware boots, and declare it in the DSDT's root-bridge `_CRS`; kernel boots keep the fixed window.
  The fixed window is assumed in two more places: `Layout::e820()`'s window check (`boot.rs`) and the mapped-region
  cap `MAX_MAPPED_BYTES` (256 MiB of mapped BARs in total, independent of their addresses, `abi/src/execution.rs`).
- [ ] Check the mapped-device path for BARs anywhere in the window (the resident's alias of the 3-4 GiB hole, the
  256 MiB mapped-region cap) at 3 GiB of low RAM (window C0000000H-FC000000H); at 2 GiB (window from 80000000H) record
  what breaks (U4) and refuse that combination for now if it is not cheap.
- [ ] natemu's BARs are all 32-bit memory BARs (virtio `Mem32`), so OVMF's 64-bit window is unused; confirm in the log.

### P6: ACPI and SMBIOS through fw_cfg

**Files:** `crates/host/src/fw_cfg.rs`, new `crates/host/src/boot/table_loader.rs`, `crates/host/src/boot/acpi.rs`
(inputs only), `crates/host/src/boot/smbios.rs`, `crates/host/src/linux.rs`.

- [ ] Files: `etc/acpi/tables`, `etc/acpi/rsdp`, `etc/table-loader`, `etc/smbios/smbios-anchor`,
  `etc/smbios/smbios-tables`.
- [ ] The loader script from the built tables, leaving the builder as it is: build the tables at base 0 with today's
  builder, walk RSDP to XSDT to its entries to the FADT's FACS and DSDT fields, and emit ALLOCATE `etc/acpi/tables`
  (64-byte aligned, high zone) and `etc/acpi/rsdp` (16-byte aligned, F-segment zone), ADD_POINTER per pointer field,
  ADD_CHECKSUM per table and the RSDP. OVMF harvests tables only through ADD_POINTER targets, skips the RSDT and XSDT
  and publishes its own RSDP and XSDT (`Library/AcpiPlatformLib/QemuFwCfgAcpi.c:980-1030`), so the RSDP's own bytes
  matter little. (A builder that records its pointer fields itself is the stage-2 alternative if walking proves
  fragile.)
- [ ] Firmware-boot tables: no AP wakeup mailbox in the MADT (the firmware parks its own APs; Linux starts them by
  INIT and SIPI), the root bridge's `_CRS` from P5, the PS/2, pvpanic and COM1 entries as in kernel boots.
- [ ] Unit test modelling OVMF's harvest: replay the script on a byte buffer at a chosen base, follow the ADD_POINTER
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

- [ ] EFI shell `reset -s` powers off (SLP_TYP 0 and SLP_EN to PM1a control, natemu's S5) and `reset` reboots (CF9H
  from P4, else port 64H's FEH); both end the run with the right power state (U12). Add to `fw-shell-natemu`.

### P8: how long it takes

**Files:** `tests/bench/family.toml`, a runner under `tests/bench/`.

- [ ] Bench case `fw-boot-natemu`: firmware boot of the cloud image, 1 and 4 vCPUs, debug console off; times from
  launch to (a) the boot manager (a COM1 marker: BDS's first line, or GRUB's), (b) Linux's first kernel line, (c) login;
  cold (empty translation cache) and warm (cache filled by an untimed boot). Control: `fw-boot-qemu`, QEMU 11.1.2 under
  TCG, machine `pc`, the stock image, same disk, same CPUs and RAM. Mac mini M4.
- [ ] One profile of a cold firmware boot (the sampler) to say where the time goes: compiles, exits, busy-waits (U11).

### P9: findings and redraft

- [ ] `docs/restructure/ovmf-prototype-findings.md`: each unknown's answer, each fix, the numbers with case and machine.
- [ ] Redraft stages 1-6 below from the findings; independent review; then the owner.

**Rough cost:** unknown until the prototype runs; my guess is 20-40 agent hours for stage P, most of it in P2, P5 and
P6, plus one 90-minute firmware build (P0). Low confidence.

## Stages 1-6 (sketch, redrafted after stage P)

1. **The firmware board, finished.** P1-P5 brought to merge quality; decide whether kernel boots also get the PIIX
   functions and CMOS bytes (as on QEMU's `pc`), with the affected families re-run. The CMOS memory bytes (34H/35H,
   5BH-5DH, as QEMU's `pc_cmos_init`) for firmware that does not read fw_cfg's map, if any target needs them.
2. **fw_cfg finished.** The boot order (`bootorder`) from the config's device order; `etc/hardware-info` if the
   variable store in stage 4 needs it; DMA only if P8 shows the byte interface costs measurable time.
3. **Firmware input.** The natemu image as a declared, reproducible input; RELEASE and DEBUG builds; the APIC-rate
   decision (D3).
4. **Persistent variables** (roadmap M3 P1). Options: a CFI flash device for the variable region (QEMU's pflash
   layout: `OVMF_CODE` read-only, `OVMF_VARS` writable, backed by a file per VM), or QEMU's paravirtual store
   (`uefi-vars` device, found through fw_cfg `etc/hardware-info`; the host keeps the variables). Decision D1 after the
   prototype.
5. **Installers.** The named distributions (D4) from ISO and disk; the CD-ROM device moved forward from M4 if an
   installer needs it (U10).
6. **Tests and numbers.** The firmware cases in the gate; the bench case on the benchmarks page; the gate.

## Owner decisions this plan will need

- **D1** Persistent variables: flash device or paravirtual store (after the prototype).
- **D2** Secure Boot: supported or not in M3 (roadmap M3 P1 "decide"). Without SMM neither route protects variables from
  the guest except the paravirtual store, whose host enforces authenticated writes.
- **D3** The APIC timer rate: keep 24 MHz and build the firmware for it (P0), or move natemu's APIC timer to 1 GHz so any
  stock OVMF works (changes a clock every guest sees).
- **D4** Which installers are "named" for M3's exit.
- **D5** Whether kernel boots also get the PIIX functions and CMOS memory bytes (stage 1).
