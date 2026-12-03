# UEFI boot with OVMF: plan (prototype first)

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or
> superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

Status: December 2, 2026. **Stage P (the prototype) is done**: the stock OVMF image boots Debian through GRUB under
natemu at 1, 2 and 4 vCPUs ([findings](ovmf-prototype-findings.md)). Stages 1-6 below are redrafted from those findings
and revised after two independent reviews (their findings: the last section); the owner decided scope (stages 1-3 now) and D2, D4, D6 on December 2; D1 (persistent variables) is deferred within M3 and undecided. **Stages 1-3 are done (December 2)**: stage 1, the firmware board at merge quality (streamed virtio-blk, port 64H reads FFH, PCI config-space pin of kernel boots); stage 2, Debian 13.7.0 and Fedora 45 install offline under QEMU with RAM variables and the installer cases check the installer's own evidence; stage 3, `[boot.uefi]`/`--uefi`, restart on guest reset, README section. Stages 4-6 wait for the owner. Drafted December 1, 2026 and revised the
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
patch, no stop or assert. All thirteen unknowns have answers (U11's cause has a fix being validated). Not foreseen: two virtio conformance fixes (Subsystem Device ID, virtio-blk's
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
- [x] Independent review of the redraft (two; the plan's last section).
- [ ] The owner's four decisions.

**Rough cost (as guessed before the run):** 20-40 agent hours, most of it in P2, P5 and P6, plus one 90-minute
firmware build. What happened: built between December 1 and 2 by parallel agents; the firmware build takes about 90
seconds on the x86 box (observation), and the work the guess missed was in the two virtio fixes, not in P5.

## Stages 1-6 (redrafted from the prototype's findings, December 2, 2026; revised after two reviews)

Each stage names its unknown-numbers (U1-U13) from [the findings](ovmf-prototype-findings.md). Branch `m3-uefi`
continues; every stage stacks on its head. Each task ends with `tools/natemu-test run` on what it touched; the gate
runs once, at the landing (stage 6).

### What the prototype settles

- **Kept as it is** (reviewed, tested by framework cases): fw_cfg's port interface, `etc/e820` and the CPU count
  (`fw_cfg.rs`, 01e8876a); the table loader built by walking the tables (`boot/table_loader.rs`, 80b676d3: the
  builder that records its own pointers is not needed); the per-boot PCI window (`pci::platform::Window`, 378d7deb);
  the chipset functions and CF9H (`pci/chipset.rs`, with f6c97187's revision and I/O ranges); the debug console; the
  `fw-shell`, `fw-countdown`, `fw-debian`, `fw-installer` and `ovmf-24mhz-pcd` cases and the `fw-boot` bench cases.
- **To bring to merge quality** (stage 1): the virtio-blk change (two review defects); the shared board function in
  `linux.rs` (not yet reviewed as a whole); the 8042's absent status (U11); the deviation records.
- **No longer needed:** the CMOS memory bytes; a refusal at 2 GiB of RAM; a firmware source patch; a CD-ROM device for
  Debian's installer (U10, on QEMU and on natemu); fw_cfg's DMA interface (cold and warm firmware time are equal and
  the gap to QEMU has another cause, U11); fw_cfg's `bootorder` (review); a RELEASE firmware build (the firmware
  phase's cost is not the firmware's code, U11); moving natemu's APIC timer to 1 GHz (U1).
- **New work:** persistent variables (U13); a user-facing way to boot through UEFI; what happens when the guest
  resets (natemu exits); installers run to their end and the installed disk booted.

### Decided here (engineering calls, taken as the reviews recommend)

- **The APIC rate (was D3):** natemu's APIC timer stays at 24 MHz (CPUID 15H's crystal, which every kernel boot's Linux
  reads). The image natemu's cases and its documented recipe use becomes `ovmf-24mhz`; the stock image stays the QEMU
  control's. A stock OVMF a user brings still boots, with EFI timer events about 41.7 times slow (U1): documented.
- **Kernel boots (was D5):** unchanged for this landing. The PIIX functions are firmware-only, no CMOS memory bytes,
  and kernel boots keep the bare Subsystem Device ID, so the byte-for-byte check of stage 1 holds. One Subsystem ID
  for all boots is a later, separate, guest-visible change.
- **How variables persist (was D1's mechanism):** a flash device for the variable region, the narrow variant below
  (stage 4), not the paravirtual store and not a saved RAM block.
- **Landing:** one landing, one gate on its exact commit, at the end of stage 6, unless the owner wants the
  disk-image boot on main earlier.

### Stage 1: the firmware board, merge quality

**Files:** `crates/host/src/virtio/block.rs`, `crates/host/src/linux.rs` (`Boot::board_and_devices`,
`prepare_firmware`), `crates/host/src/pci/chipset.rs`, `crates/host/src/pci/place.rs`, the 8042's port handler,
`docs/restructure/boot-handoff.md`, `docs/guide/configuration.md`, `tests/boot/family.toml`.

- [x] **Landing blocker:** virtio-blk's path for a driver without the limits (e6cb4f72) holds a host buffer of the
  whole request (up to 1 GiB) outside the device's 4 MiB budget, and a large read can publish its completion before
  the invalidation of code on earlier payload pages is acknowledged. Stream within the budget (fix in progress); unit
  tests for a large read, a large write and concurrent requests; then the review closed.
- [x] Port 64H reads FFH when the 8042 is absent (U11: six 1.27 s self-test time-outs per firmware boot with
  `machine.ps2` off). A kernel-boot A/B decides it (being run); `fw-boot-natemu` once after it.
- [x] Independent review of the shared board function: a kernel boot's devices, slots, interrupt lines and tables as
  at the base. Reuse the existing direct-boot topology, ACPI and e820 fixtures (`linux.rs` tests) and add only the
  PCI config-space coverage they lack.
- [x] Audit against "no i440FX constants baked in": the chipset slot, CF9H, the PM function and the window formula
  each behind one module. Fix what is not; no Q35 code.
- [x] Record the deviations of the findings page in `boot-handoff.md` and what a firmware boot accepts and refuses in
  `docs/guide/configuration.md`; correct the `fw-debian` suite's comment (it still says the natemu cases fail).
- [x] The affected tier on the stage's head, both halves (final heads, below).

**Done (December 2):** 7df6c705 "virtio-blk: a driver without the limits is streamed, not buffered" with review fixes 3f2d6e2f; ed539e5e "pm: port 64H without the 8042 reads FFH"; f75b40b9 "firmware board review: i440FX in pci::chipset alone; kernel boots' PCI config space pinned at the base" with docs 2d133bfa; review fixes 6a15402f. Each commit reviewed independently (Codex), all findings fixed. One older race is recorded, not fixed (a windowless copy can publish before stale code is drained; not M3 scope). Affected tier on the final heads: boot/devices/io/unit 2585 passed (rented M4, d2447939); system 15548 (Mac mini, e89e1a4e); faults/interp/programs/smp 84995 (Mac mini, e89e1a4e); static/fp 5109 and fexc-replay passed (M2, run 20261202-030915-d0a0); smp at c0bdd8ce still running.

**Cost:** 8-16 agent hours. Confidence: medium-high; the unknown is what the board review finds.

### Stage 2: installer evidence first (started as S5a)

Before the largest commitment (stage 4), find out what the named installers need. The prototype's installer verdict is
too weak: it starts the kernel from GRUB's command line and accepts a kernel banner.

**Files:** `tests/boot/run_fw_boot.py`, `tests/boot/family.toml`, `tests/resources.toml`.

- [x] On QEMU (reference, `-bios`, so variables in RAM as on natemu today), each candidate of D4 installed to its
  end, offline, onto an empty target disk, then relaunched from the installed disk alone. Running: Debian 13 on the
  rented M4, Fedora 45 on the M3 (Ubuntu dropped, D4). It answers, per distribution: does the installed system boot
  without persistent variables (a removable-media loader, or the `NvVars` file OVMF keeps on the ESP); does the
  installer need the display, a CD-ROM drive or anything else natemu lacks; how long an installation takes.
- [x] Tighten `fw-installer-*`: the installer's own menu entry selected (not `linux` and `initrd` typed at GRUB's
  prompt), and a pass only when the installer reads a file from the mounted ISO (Debian: `.disk/info`); a
  kernel-only transcript or a failed mount fails. Shown to fail when it should. QEMU first, then natemu.
- [x] An installer that fails on a virtio disk: the same ISO on QEMU as virtio disk and as optical media, before a
  CD-ROM device is brought forward from M4.

**Done (December 2):** 14ffc434 "fw-install-debian-qemu" and 137d422b/7c6af8b0 (Fedora kept, Ubuntu dropped), then 957b98a4 "S5a findings (ovmf-installers.md)". Evidence: fw-install-debian-qemu (rented M4, run 20261202-014704-4f72), fw-install-fedora-qemu (M3, runs 20261202-013710-3eca, 20261202-020110-a323), negative control fw-install-debian-noremovable-qemu (runs 20261202-015557-114a, 20261202-021324-c4bc). Tightened by c0bdd8ce "installer cases pick the installer's own menu entry and pass only on the installer's own evidence" (Debian: cdrom-detect's mount and the `.disk/info` media name; Fedora: Anaconda's auto-detected installation source): fw-installer-qemu (M3, 20261202-023054-9d8c), fw-installer-fedora-qemu (M3, 20261202-024142-db0c), fw-installer-natemu (M2 Max, 20261202-030234-7fee), fw-installer-fedora-natemu (M2 Max, 20261202-023828-3a59). The virtio-disk-versus-optical-media comparison was not needed: both installers read the ISO as the virtio disk the cases give them. All installer and install cases are in the campaign tier, not the required list (owner). D4 stays Debian and Fedora; D1 deferred within M3, undecided.

**Cost:** 4-8 agent hours plus machine time. Confidence: medium.

### Stage 3: the firmware image and the user's option

Today a user must find or build an OVMF image and pass the development option `--firmware`; `[boot.uefi]` is refused
as "planned (M3)"; and a guest reset ends natemu with status 2, the status of an error.

**Files:** `crates/cli/src/config.rs`, `crates/cli/src/main.rs`, `tests/boot/built_inputs.py`, `tests/boot/family.toml`,
`docs/guide/configuration.md`, `README.md`.

- [x] `[boot.uefi]` and `--uefi`: an image the user names by path, either one file (`OVMF.fd`) or the code and
  variables pair (`OVMF_CODE.fd`, `OVMF_VARS.fd`; the `ovmf` inputs already output both), and with stage 4 a
  variables file per VM that natemu creates from the image's. A UEFI boot defaults to `transport = pci` (a CLI run
  without a file defaults to `mmio` today, which a firmware boot refuses). `--firmware` stays the development option.
- [x] The natemu cases move to `ovmf-24mhz` (decided above), the QEMU cases stay on the stock image; one natemu case
  stays on the stock image so a user's own build keeps working.
- [x] Guest reset: the CLI starts the machine again on a reset (the same process relaunching the run, disks kept;
  OS-written variables are lost at a reset until stage 4's variables file) instead of exiting with status 2; a case: the shell's `reset` comes back to the boot manager. An
  installer's last step and `reboot` in a guest depend on it.
- [x] A case booting an OVMF build natemu did not build (QEMU 11.1.2's bundled `edk2-x86_64-code.fd`), if D6 promises
  that users' own images work; an image that requires SMM is refused or documented as unsupported.
- [x] README: how to boot a disk image through UEFI and what the user sees, by the README's rules; the recipe that
  builds the tested image.

**Done (December 2):** cf3f2c11 "cli: a UEFI boot ([boot.uefi], --uefi FILE[,VARS]) and machine.on_reset", 1a281ddc "README, docs: booting a disk image through UEFI", 8e2c8543 "README: the UEFI command needs no --speculation-barriers", review fixes 50dc5717. Restart is the default reset action for UEFI boots, exit for kernel and `--firmware` boots; SMM images are documented unsupported. Cases fw-shell-natemu-2g, -reset-exit, -stock-pair, -qemu-edk2 (QEMU's bundled `edk2-x86_64-code.fd`) and fw-debian-reboot-natemu passed (M2 Max, run 20261202-023035-2cda). Variables-file creation waits for stage 4.

**Cost:** 8-13 agent hours (of them 3-5 for the reset). Confidence: medium. Fetching an image for the user (not
recommended for M3, D6) would add 6-10.

### Stage 4: persistent variables

**Built (December 2) as D1 decided, not the flash route below**, which is kept as the record of the earlier design.
`[boot.uefi] nvram = "FILE"` (or `--set boot.uefi.nvram=FILE`) is the VM's variables file (`crates/cli/src/nvram.rs`):

- Created on first use from the image's variable region, the first firmware volume (its length from the volume header:
  84000H in the 4 MiB builds natemu tests, 20000H in 1 and 2 MiB builds; with the pair, the whole `OVMF_VARS.fd`).
  EmuVariableFvbRuntimeDxe takes `EMU_FVB_SIZE` = 2 x `PcdFlashNvStorageFtwSpareSize` (2 x 42000H = 84000H, 2 x 10000H =
  20000H) from the template only when the template's `FvLength` equals it (`Fvb.c` `ValidateFvHeader`, 611): the variable
  store, the event log block, the FTW working block and the spare (`OvmfPkgDefines.fdf.inc`, `VarStore.fdf.inc`).
- Each start of the machine gets the file's contents as the image's variable region; `image`, `code` and `vars` are read
  only, and naming one of them as `nvram` is refused.
- Whenever a run of the machine ends (power-off, reset before the in-process restart, pvpanic's panic stop, quit, Ctrl-C,
  SIGTERM, a watchdog or another stop of natemu's, a host error after the run), natemu scans guest RAM at page boundaries
  for the store and saves it only when it is whole and settled: wholly in RAM; the image's own volume and store headers
  (so the store's `Size` is exactly the image's); its variables walking cleanly to FFH up to the store's end (a store
  still being copied in from the image by OVMF's forward REP MOVSQ has fresh RAM's zeros there); and the FTW working
  header right after the store, where EmuVariableFvbRuntimeDxe puts the working block (`Fvb.c` 835-839; the spare's
  copy of the store during a reclaim has erased bytes there). Exactly one must be found (a found store is skipped
  whole). It goes to the file through a new file with the old one's permissions, synced, locked and renamed over the
  old (the path's symbolic links resolved once at the start). None or several: one line, the file kept. A failed
  write ends natemu with status 1 and no restart. A hard kill loses the run's changes. The pvpanic stop comes before
  Linux writes any pstore crash record (Linux 6.12 notifies pvpanic first), so such a record is not saved.
- The file is locked (flock) for the process; a second natemu is refused. A file of another build's length is refused.

Tests: unit tests in `nvram.rs` (finding the store in synthetic RAM, first-use creation, refusals, the lock across a
save, the save's atomic replacement) and `config/tests.rs`; case `boot/fw-debian-vars-natemu` (a variable, a `Boot0042`
entry for `\EFI\debian\shimx64.efi` and `BootNext` written through efivarfs survive the in-process restart, BootCurrent
being 0042, a power-off and a guest panic; a new file has none of them); campaign case `fw-install-debian-noremovable-natemu`
(the installer's own entry boots the installed system on a fresh launch).

Evidence: `fw-debian-vars-natemu` passed (M2 Max, run 20261202-135702-d2ee, the tree of commit 932ff2e2);
`fw-install-debian-noremovable-natemu` passed (rented M4, run 20261202-135231-f67b, commit 807f2b0f): the Debian 13.7.0
installation, declining the removable path, ended by itself after 154 s (its QEMU reference took 396 s there), natemu saved
the variables when the installer's reboot ended the run, and the fresh launch with the same file booted `Boot0006 "debian"`
(`HD(1,GPT,...)/\EFI\debian\shimx64.efi`) to the login prompt in 13 s; the ESP has no `\EFI\BOOT`. Found on the way: with
a new store OVMF restores variables from the `NvVars` file it writes on a disk's ESP at each boot (its fallback without
flash), so a new variables file on a disk that booted before can come back with older variables; the case's negative control
uses a new clone for that reason.

U13: with the image as ROM, OVMF keeps variables in RAM. An installer writes its boot entry from Linux through the
runtime services (`efibootmgr`), after the point where OVMF's fallback of saving variables to a file on the ESP stops
working, so that entry is lost at power-off. Whether the named distributions boot anyway is stage 2's answer; the
roadmap lists persistent storage as P1, so this stage is built unless the owner defers it (D1).

**Design (to be reviewed before code):** a flash device for the variable region only; the code stays ROM.

- The region is found, not assumed: the variable store's length from its firmware-volume header (20000H in 1 and
  2 MiB builds, 84000H in the 4 MiB build), or the whole `OVMF_VARS.fd` mapped below the code with a split pair.
- Reads stay as they are (the image's pages shadowed read-only), because OVMF reads the store as memory in read-array
  mode. Stores to the region, which natemu drops today, go to the host's flash device instead, which follows the
  command set of OVMF's `QemuFlash.c` (byte program, block erase, clear and read status, read array) and updates the
  mapped bytes in place and the VM's variables file. By source reading only the flash probe reads outside read-array
  mode; its two status reads are served by putting the status into the byte at the command's address until the next
  write: a recorded deviation. So no shadow is dropped and restored, no read traps, and the interpreter is untouched
  (PEI does not write the flash).
- If the experiment below shows reads outside read-array mode that this cannot serve: trap reads and writes of the
  region while it is not in read-array mode (the earlier draft's design, 20-35 hours).

**Files:** new `crates/host/src/flash.rs`, `crates/host/src/execution.rs` (`prepare_with_firmware`),
`crates/host/src/linux.rs`, the resident's ROM store arm (`mmio.rs`), `crates/cli/src/config.rs`,
`docs/restructure/firmware-mode.md`, `tests/boot/`, `tests/interp/`.

- [ ] Experiment first: a stub that answers enough of the command set to pass OVMF's probe (a stub that only logs
  selects the RAM store again) and records every store form and every read outside read-array mode, from PEI to the
  shell, through a `SetVariable` in the shell, one from Linux through efivarfs, and a reclaim.
- [ ] The device and its unit tests: the command sequences, erase and reclaim, the file reopened after an
  acknowledged write (a write the guest saw complete is in the file even if natemu is killed next).
- [ ] The store path in the resident, with `tests/interp` cases beside the ROM's (`l64-rom*`); the store forms the
  experiment did not see stay typed refusals.
- [x] The variables file per VM, created from the image's region or its `OVMF_VARS.fd` (built without the flash device, above).
- [ ] Case, in `fw-debian-natemu`'s shape: Linux writes a non-volatile variable and a `Boot####` entry with a vendor
  path through efivarfs; power off; natemu launched again with the same variables file; the value, `BootCurrent` and
  the loader path are as written. Negative control: the same with a fresh variables file. The debug log says the
  flash was detected.
- [ ] Kernel boots, and firmware boots without a variables file, unchanged (the affected tier).

**Cost:** 11-18 agent hours on this design; 20-35 if the experiment forces the fallback. Confidence: medium-low: the
design rests on a source reading the experiment has yet to confirm, and it touches the resident's memory paths.

### Stage 5: installers on natemu

**Files:** `tests/boot/run_fw_install.py`, `tests/boot/run_fw_boot.py`, `tests/boot/family.toml`, `tests/resources.toml`
(one pinned ISO per named distribution; any unattended answers pinned in the repository, no package from a mirror,
except the network cases, labelled as not reproducible).

- [x] Per named distribution (D4), in stage 2's order: the installation to its end on natemu onto an empty target,
  the reset at its end (stage 3), then the installed disk alone booted to login through the entry the installer
  wrote (stage 4). In a `campaign` suite: installations are too long for the gate.
  **Done (December 2):** 353b7f59 and 680065b2 on `m3-uefi-s5`. The cases are `fw-install-debian-natemu` (rented
  M4, run 20261202-140341-1dc1: install 154 s against QEMU's 396 s there) and `fw-install-fedora-natemu` (M3, run
  20261202-141243-9e32: install 348 s against QEMU's 1328-1752 s there). Both pass install, a fresh boot through
  the entry the installer wrote, and the machine checks after logging in as root. The installers needed nothing
  new from natemu. The network variants `fw-install-{debian,fedora}-net-natemu` (slirp and the distribution's
  mirror, labelled not reproducible) pass too: M3 run 20261202-140508-a737 and M4 run 20261202-141335-e0c2.
  Details: [ovmf-installers.md](ovmf-installers.md#on-natemu-stage-5).
- [x] Per named installer, one case of what a user sees: its default menu entry chosen with `send_input`, and a
  display snapshot of its first screen.
  **Done (December 2):** `fw-installer-gui-debian-natemu` and `fw-installer-gui-fedora-natemu` (campaign tier,
  `tests/boot/run_fw_gui.py`): the ISO as a read-only disk, natemu's Bochs display and PS/2 keyboard, every key
  through `send_input`. Debian's graphical installer shows its language list (M3 run 20261202-144936-802f, Mac mini
  run 20261202-144825-6217, the same picture byte for byte on both) and Fedora's Anaconda its welcome screen (M3, same
  run). Details and what Linux's display driver did: [ovmf-installers.md](ovmf-installers.md#what-a-user-sees-stage-5).
- [ ] What an installer needs that natemu lacks is a finding: fixed if small, brought to the owner if it is a device.
- [ ] Roadmap M3 P3, optional: a Windows PE boot probe, one run, findings only.
  Experiment (branch `exp-winpe`, December 2, a local ISO, not a framework case): Windows PE reaches its prompt and the
  Windows 10 IoT ISO its Setup once natemu gives two things, both now built without any Windows input: the firmware boot's
  FADT with word access for the PM1 blocks and dword for the PM timer (Windows' HAL bugchecks 0x5C on the undefined size;
  `acpi.rs` `firmware_tables_take_the_window`, the `fw-debian-natemu` checks' FADT_GAS), and the CPU's MCE and MCA with no
  bank plus IA32_FEATURE_CONTROL and IA32_TSC_ADJUST (`cpu_profile.json` sources.WIN, case `cpu-model`).

**Cost:** 20-35 agent hours for three distributions, plus machine time. Confidence: low: each installer is a new
unknown.

### Stage 6: tests, numbers, landing

**Files:** `tests/boot/family.toml`, `tests/bench/family.toml`, `tools/bench/fwboot.py`, `tests/boot/run_fw_boot.py`,
`docs/dev/benchmarks.md`, `docs/dev/testing.md`, `docs/roadmap.md`.

- [ ] Tiers: `fw-shell-natemu` in smoke; the shell cases and `fw-debian-natemu-*` (fast checks mode) in the gate;
  every installer/live-ISO case (`fw-installer-*`, `fw-install-*`), the `-qemu` reference cases and the short
  variables case outside it, in `campaign` (owner, December 2: installer ISOs are too expensive for the required list).
- [ ] The matched control: `fw-boot-qemu` and the `-qemu` reference cases with a modern-only virtio-blk device (QEMU's
  default on `pc` is transitional, which OVMF drives with another driver), and split flash for the variables
  reference. Re-measure the control on the Mac mini M4, then `docs/dev/benchmarks.md` gets a firmware-boot table from the
  two bench cases with case, machine, commit and date.
- [ ] Roadmap M3 brought up to date, with any deferral the owner approved.
- [ ] The gate on the exact commit; one landing.

**Cost:** 4-8 agent hours and one gate. Confidence: medium-high.

### Not built unless a case needs it

fw_cfg `bootorder` (when it matches, OVMF rewrites the guest's `BootOrder` and can delete the `Boot####` entries
stage 4 preserves; if host priority is ever needed it is an explicit override, tested with both disks' PCI addresses
fixed), `etc/boot-menu-wait`, `etc/hardware-info`, fw_cfg DMA, a RELEASE firmware build, a CD-ROM device, the
paravirtual variable store.

### Order and total

Stages 1, 2 and 3 run in parallel now (2 is running). Stage 4's experiment starts when stage 1's virtio-blk fix is
in; its build follows stage 2's answer. Stage 5 needs 3 and 4. Then 6. **55-98 agent hours**, to about 115 if stage 4
falls back to trapping reads; machine time for installations and one gate on top. Confidence: medium for stages 1-3
and 6, medium-low for 4, low for 5. These are judgments, not measurements.

## Owner decisions

Decided by the owner, December 2, 2026:

- **Scope now: stages 1-3 only.** Stages 4-6 (persistent variables, installers to their end on natemu, the landing)
  wait for the owner's word after stage 3.
- **D4** The named installers are **Debian and Fedora**: Debian 13.7 netinst and Fedora Server 45, each from its pinned
  ISO on a read-only virtio disk, installed to an empty disk and booted from it; plus the Debian cloud image as the
  ready-made disk. (Ubuntu dropped.)
- **D2** Secure Boot: **not in M3**; revisit with Windows (M4).
- **D6** The firmware image: **a path the user gives** to `[boot.uefi]`; natemu documents the recipe for the image it
  tests; no download and no bundled image in M3.
- **D1** Persistent variables: **build the minimal version now** (owner, December 2, after discussion): natemu saves
  OVMF's in-RAM variable store (EmuVariableFvbRuntimeDxe, which loads its store from the image's variable region at
  every cold boot, `Fvb.c:816-822`) into the VM's variables file whenever it stops the machine (guest power-off, guest
  reset, quit/Ctrl-C/SIGTERM); no per-write or periodic flush, no flash device; a hard kill loses that boot's
  changes. Replaces stage 4's flash route.

## Review of the redraft (December 2, 2026)

Two independent reviews of 12db1edf (Opus; GPT-6.2), neither with a blocking defect. A = adopted, R = rebutted.

| Finding | |
|---|---|
| Opus 1: flash without read traps or shadow changes | A: stage 4's design, the earlier one as fallback |
| Opus 2: region size from the FV header; split code and variables images | A: stages 3 and 4 |
| Opus 3, GPT 5: test what Linux writes at runtime, across a real relaunch, with a negative control | A: stage 4's case |
| Opus 4: a guest reset ends natemu with an error's status | A: stage 3 |
| Opus 5, GPT 1, 3: installer evidence before the variables work; a stock menu entry and a positive media read | A: stage 2 (running as S5a) |
| Opus 6, GPT 7: `stall` does not measure the tick; no 1 GHz APIC | A: measured by a timer event (U1); 24 MHz kept |
| Opus 7, GPT 4: cut `bootorder`, DMA, RELEASE build | A: "Not built unless a case needs it" |
| Opus 8: a default-menu and display case per installer | A: stage 5 |
| Opus 9, GPT 10: stage 5 under-estimated; conditional budget | A: 20-35 h; stage 4's range conditional on its experiment |
| Opus 9: byte-for-byte fixtures captured at the base | R in part: the existing direct-boot fixtures are reused and extended (GPT 2); no cherry-pick onto the base |
| Opus 10, GPT 8: D3, D5 and the variable mechanism are engineering calls | A: "Decided here" |
| GPT 8: kernel boots keep the bare Subsystem ID for this landing | A, against the draft's recommendation |
| Opus 10: Secure Boot working and variables protected are two things | A: D2's wording |
| Opus 11, GPT 7: D6 as a concrete recommendation; a case on an image natemu did not build | A: D6, stage 3 |
| GPT 2: virtio-blk's whole-request buffer as a landing blocker; drop U7's inventory from landing | A: stage 1 |
| GPT 6: trap reads and writes of the region first | R: Opus 1's design is cheaper by source reading; GPT's is the stated fallback, chosen by the experiment |
| GPT 6: RAM variables and the fallback loader as M3's route | R as the default (roadmap P1); kept as D1's deferral |
| GPT 9: modern-only QEMU control, split flash, `campaign` not "stress" | A: stage 6 |
| Opus 9 two landings; GPT 9 one | One landing (a gate is per exact commit and no one waits for the early half) |
| GPT 1: two distributions | R: three, as S5a already runs them; D4 is the owner's |
| Opus 12-14 (gate contents, reply buffer, stale comment) | A: stages 6 and 1 |
