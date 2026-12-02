# UEFI prototype (stage P): findings

Status: December 2, 2026. Stage P of [the UEFI plan](ovmf-plan.md), built on branch `m3-uefi` (commits cec27f74 to
e6cb4f72 on main ca17abd2). What the board is now: [firmware-mode.md](firmware-mode.md) section 7. Four results were
still running or under review when this page was written and are marked **pending** below.

**Result.** The stock OVMF image (`OvmfPkgX64`, edk2-stable202608, DEBUG, unpatched) runs under natemu from the reset
vector to its boot manager and EFI shell, draws on the Bochs display, takes PS/2 keys, and boots the Debian 13 cloud
image through shim and GRUB to a login prompt at 1, 2 and 4 vCPUs, with natemu's ACPI and SMBIOS tables delivered
through fw_cfg. No firmware source patch was needed. Two device bugs outside the plan had to be fixed (virtio-pci's
Subsystem Device ID, virtio-blk's optional limits). Variables are not persistent (U13), which is the largest piece of
work left for M3.

How to read the evidence column: a case is a `tools/natemu-test` case in `tests/boot` or `tests/bench`; run ids marked
"checked" exist under the named worktree's `.natemu/runs/` on the M2 Max with no failures in their report; ids from
other machines are cited as their agents reported them. "Observation" means seen during bring-up, not measured by a
case. "Source reading" names the edk2 file.

## The unknowns

| # | Answer | Evidence | Fix needed |
|---|---|---|---|
| U1 | **Yes**: `--pcd gEfiMdePkgTokenSpaceGuid.PcdFSBClock=24000000` overrides the fixed-at-build value. The effect of the wrong rate on the stock image (the 10 ms tick stretched) was **not timed**: open. | Input `ovmf-24mhz`; case `boot/ovmf-24mhz-pcd` (the build's report and `AutoGen.h` hold 24000000, the stock build's 1000000000), run 20261201-234916-077f, M2 Max (checked, `ovmf-fw24-wt`). Observation: the build takes about 90 s on the x86 box, not the 90 minutes the plan guessed. | None. Every other case still runs the stock image. |
| U2 | **Yes**: QemuVideoDxe drives the Bochs display; the boot manager and the shell draw at 1024x768. | Cases `boot/fw-shell-natemu` and `fw-shell-natemu-2g` (a control API snapshot of the shell prompt), run 20261202-002622-0e42, M2 Max (checked, `ovmf-board-wt`; first pass 20261202-002244-c4e2). | None. |
| U3 | **Yes**: the firmware's PS/2 drivers accept natemu's 8042; keys sent with the control API's `send_input` move the boot-manager menu and type shell commands. COM1 input works too (control: `machine.ps2 = false`). | The same cases and run. | None. |
| U4 | **Both windows work**, for the display and the disk. OVMF places 32-bit BARs bottom-up from 4 GiB - pow2floor(4 GiB - low RAM end) to FC000000H: from C0000000H at 3 GiB of RAM, from 80000000H at 2 GiB. The display's BAR0 lands at the window's start and is mapped there. No 64-bit BAR exists, so OVMF's 64-bit window is unused. | The same cases (3 GiB and 2 GiB). Linux booted from the firmware reports `root bus resource [mem 0x80000000-0xfbffffff window]` (cases `fw-debian-natemu-*`, 2 GiB). Source reading: `PlatformInitLib/MemDetect.c:84-85`; an independent review (GPT-6.2) found the arithmetic equal to OVMF's. | The window became a value per boot (10d9b613, review fixes 378d7deb). Nothing was refused at 2 GiB. |
| U5 | **Nothing refused.** No stop, #GP or ASSERT from reset to the shell or to Debian's login at 1, 2 and 4 vCPUs; REP INSB on fw_cfg works. The one assert seen was before P4, with 00:01.3 absent (`IoLibGcc.c(211)`), as the survey predicted. | The shell and `fw-debian-natemu-*` cases (they fail on an ASSERT in the debug log). | None. |
| U6 | **Yes with fw_cfg's CPU count**: Linux brings up 2 and 4 CPUs through the firmware. At 8 vCPUs the firmware finds all 8 (experiment). Without fw_cfg's count (the 50 ms broadcast wait): **not tried**. | Cases `fw-debian-natemu-2` and `-4` (`nproc` = vCPUs), run 20261202-004931-a8d0, M2 Max (checked). Experiment: `fw-shell-natemu-2g` edited to 8 vCPUs, not committed, run 20261202-005114-eb6f, M2 Max: the debug log says "MpInitLib: Find 8 processors". | None. |
| U7 | **No probe hangs.** Seen in the debug log: the CPU-hotplug probe at port AF00H reads all-ones ("modern CPU hotplug interface unavailable"); COM2 at 2F8H is absent ("PciSioSerial ... Device Error" at each connect); port 92H is unassigned. The per-port access record was **not pulled**: open. | Observation from the shell cases' debug logs. | None. |
| U8 | **Yes**: PcRtc reports no error; the shell's `time` and `date` give the right UTC time. | Cases `fw-shell-natemu*` (they type both commands). | None. |
| U9 | **Works.** OVMF installs natemu's tables through the table loader ("InstallQemuFwCfgTables: installed 4 tables"); Linux takes RSDP, XSDT, FACP, DSDT, FACS and APIC, the root bridge's `_CRS` is the firmware's window, the I/O APIC, MSI-X on virtio-blk, efivars and S0/S5 work, `sys_vendor` is natemu. Two cosmetic kernel messages are being fixed on another branch: "Found PM-Timer Bug" (the PIIX4 PM function's revision is 0; fix: revision 03H) and "can't claim [io 0xb000-0xb03f]" (`_CRS` had no I/O range; fix: QEMU's 0000-0CF7 and 0D00-FFFF in firmware boots). | In-guest checks of `fw-debian-natemu-1/-2/-4` (runs under U6 and U10). Independent review of P6 (GPT-6.2): the files match what OVMF's consumer reads. | The table loader (cfbe2f4a, 80b676d3); the two fixes above, not on `m3-uefi` yet. |
| U10 | **Disk: works.** The cloud image boots from its ESP's removable-media path (`\EFI\BOOT\BOOTX64.EFI`, shim, then `grubx64`). **ISO: no CD-ROM device is needed on the reference.** Under QEMU the Debian 13.7.0 netinst ISO as a read-only virtio-blk disk boots through OVMF and GRUB and the installer finds its media there ("Detecting hardware to find installation media", "Scanning installation media", "Configuring apt-cdrom-setup"). Under natemu the same ISO passes its case (GRUB's menu on COM1 and the installer kernel's first line); whether the installer also finds its media under natemu: **pending** (a rerun that keeps `media.txt`). | `fw-debian-natemu-1`, run 20261202-004732-21f6, M2 Max (checked; observation: the case took 1 min 32 s). `fw-installer-qemu`, M3, runs 20261202-002326-93f7 and 20261202-004154-63eb (as reported). `fw-installer-natemu`, rented M4, commit e6cb4f72, run 20261202-005022-8516 (as reported; observation: the case took 3 min 15 s). The installer kernel is started from GRUB's command line (`c`, `linux /install.amd/vmlinuz console=ttyS0,115200n8 ---`, `initrd`, `boot`). | The two virtio fixes below. |
| U11 | **Pending**: bench case `fw-boot-natemu` (cold and warm, 1 and 4 vCPUs) is running on the Mac mini M4 at e6cb4f72. The control is measured (below). The cold-boot profile of P8 was not taken: open. Observation from bring-up: reset to the boot manager takes about 1.5 s of wall time with the debug console on, and most of a Debian boot's time is user space. | Control: bench case `fw-boot-qemu`, Mac mini M4, natemu commit d80db54a, run 20261201-235521-f3c7 (as reported). | None so far. |
| U12 | **Yes**: the shell's `reset -s` ends the run as a power-off (status 0) and `reset` as a reset through CF9H (status 2). | `fw-shell-natemu` ends with `reset -s`, `fw-shell-natemu-2g` with `reset` (run 20261202-002622-0e42). | The CF9H register (cac18457). |
| U13 | **The probe passes without a stop, and variables are RAM-only.** The debug log: "QemuFlashDetected => FD behaves as ROM", "QEMU flash was not detected. Writable FVB is not being installed", "EMU Variable FVB: Using pre-reserved block". Variables, boot entries included, are lost at power-off, and the fault-tolerant-write area is initialised again at each boot. | Observation from the shell cases' debug logs; source reading `QemuFlash.c:107-110`. | None in the prototype; persistent variables are stage 4. |

### U11: the control's numbers

Bench case `fw-boot-qemu` (QEMU 11.1.2 under TCG, machine `pc`, the stock OVMF, the Debian cloud image, 2 GiB), Mac
mini M4, natemu commit d80db54a, December 1, 2026, run 20261201-235521-f3c7. Seconds from launch.

| vCPUs | Boot manager (BdsDxe loading the boot option) | Linux's first line | Login prompt |
|---|---|---|---|
| 1 | 0.72 | 9.46 | 37.02 |
| 4 | 0.78 | 9.62 | 24.99 |

natemu, same machine, case `fw-boot-natemu` at e6cb4f72: **pending**.

## Fixes the plan did not foresee

- **virtio-pci Subsystem Device ID** (a3f957c1). OVMF's Virtio10Dxe binds only functions whose Subsystem Device ID is
  40H or more (`Virtio10BindingSupported`), which is what virtio 1.2 section 4.1.2.1 says a modern device should
  have. natemu's was the bare device ID, so the firmware saw the disk and bound no driver. Firmware boots now give
  40H + the device ID; kernel boots keep the old value (a decision for stage 1).
- **virtio-blk without SIZE_MAX and SEG_MAX** (e6cb4f72). Both features are optional in the specification; natemu
  refused a driver that did not accept them and answered an I/O error to any data buffer over 4096 bytes. Linux always
  accepts both, which hid it. OVMF accepts neither and sends each transfer as one descriptor of up to 1 GiB. The
  device now serves such a driver in pieces; drivers that accept the limits take the path they took. This is a
  conformance fix for every boot kind, not a firmware-only change. Its independent review is **pending**.
- **fw_cfg port details** (01e8876a, from the review of P3): the selector's write bit (4000H) is not part of an item's
  name; a byte read of 510H is a data read, as on QEMU.
- **The EFI shell is not booted by itself.** OVMF registers it as an application (`LOAD_OPTION_CATEGORY_APP`), so the
  shell cases select it in the boot manager's menu with the keyboard.

## Deviations introduced

- A firmware boot refuses virtio devices on `mmio` (OVMF's X64 build does not look for them, and their pages would lie
  inside the firmware's PCI window).
- The PIIX4 PM function drops writes to its registers 40H and 80H: natemu's PM block stays at B000H. OVMF sees it
  already programmed and writes nothing.
- The PIIX3 ISA bridge stores the PIRQ routing registers and ignores them: natemu's interrupt routing is its `_PRT`.
- Port CF9H is claimed only when the board has the reset control register (firmware boots).
- A firmware boot's virtio functions have Subsystem Device ID 40H + device ID; a kernel boot's have the bare ID.
- The debug console at 402H costs one exit per byte. It is a debugging aid and is never on in bench cases.
- fw_cfg has no DMA interface and no writable item; a 32-bit read of port 510H reads byte by byte where QEMU returns 0
  (OVMF makes no such read).

## Kernel boots

The plan's constraint is that the direct kernel boot is unchanged. The affected tier at 63fe00c8 on the Mac mini
(families boot, devices, io, smp, unit): 25154 passed; the one failure was a unit test of the bring-up itself, fixed in
a3f957c1. The other half (faults, interp, programs, static, system, fp) on the M3: **pending**. The commits after
63fe00c8 that touch kernel boots are the virtio-blk change (its unit suite, M2 Max, run 20261202-004215-82aa: 1062
passed) and the window's constructors (378d7deb); they need the affected tier once more before a merge (stage 6).

## Open items

- U1: time the stock image's tick stretch on natemu, to decide whether the 24 MHz build is worth carrying (D3).
- U6: MpInitLib without fw_cfg's CPU count. Low value: natemu always provides the count.
- U7: pull the device-access record of one shell boot, to list every absent port the firmware touches.
- U10: whether Debian's installer finds its media under natemu (pending); installers beyond Debian's, and an installation run to its end.
- U11: `fw-boot-natemu` numbers (pending) and the cold-boot profile.
- U13: persistent variables.
- The independent review of the virtio-blk change (pending), and the two cosmetic ACPI fixes landing on the branch.
- The second half of the affected tier (pending).
- Not started in the prototype: Secure Boot (D2), a RELEASE firmware build, `bootorder`, a Windows PE probe
  (roadmap M3, P3).
