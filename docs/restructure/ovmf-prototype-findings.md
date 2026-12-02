# UEFI prototype (stage P): findings

Status: December 2, 2026. Stage P of [the UEFI plan](ovmf-plan.md), built on branch `m3-uefi` (commits cec27f74 to
e6cb4f72 on main ca17abd2). What the board is now: [firmware-mode.md](firmware-mode.md) section 7. Updated the same day with the results that
were still running; what is left is marked **pending**.

**Result.** The stock OVMF image (`OvmfPkgX64`, edk2-stable202608, DEBUG, unpatched) runs under natemu from the reset
vector to its boot manager and EFI shell, draws on the Bochs display, takes PS/2 keys, and boots the Debian 13 cloud
image through shim and GRUB to a login prompt at 1, 2 and 4 vCPUs, with natemu's ACPI and SMBIOS tables delivered
through fw_cfg. No firmware source patch was needed. Two device bugs outside the plan had to be fixed (virtio-pci's
Subsystem Device ID, virtio-blk's optional limits; the second has two review defects still being fixed). Variables are not persistent (U13), which is the largest piece of
work left for M3.

How to read the evidence column: a case is a `tools/natemu-test` case in `tests/boot` or `tests/bench`; run ids marked
"checked" exist under the named worktree's `.natemu/runs/` on the M2 Max with no failures in their report; ids from
other machines are cited as their agents reported them. "Observation" means seen during bring-up, not measured by a
case. "Source reading" names the edk2 file.

## The unknowns

| # | Answer | Evidence | Fix needed |
|---|---|---|---|
| U1 | **Yes**: `--pcd gEfiMdePkgTokenSpaceGuid.PcdFSBClock=24000000` overrides the fixed-at-build value. **And it matters:** the stock image's timer driver is LocalApicTimerDxe, its period computed from PcdFSBClock, so under natemu's 24 MHz APIC every EFI timer event runs about 41.7 times slow on the stock image (1 GHz / 24 MHz). The terminal's 2 s ESC wait takes 2.90-2.91 s to pass on `ovmf-24mhz` and had not passed after 4 s on the stock image (a lower bound: the shell's countdown ended first). `Stall`-based delays are unaffected (PM timer): the shell's countdown takes 4.96 s on stock and 4.89 s on 24 MHz. | Input `ovmf-24mhz`; case `boot/ovmf-24mhz-pcd`, run 20261201-234916-077f, M2 Max (checked, `ovmf-fw24-wt`). Cases `fw-countdown-esc-natemu` and `fw-countdown-esc-24mhz-natemu`, M2 Max, run 20261202-010227-b8a0; `fw-countdown-natemu` and `-24mhz-natemu`, run 20261202-010152-e4ca (as reported). Source reading: `OvmfPkgX64.fdf:203`, `.dsc:920`, `LocalApicTimerDxe.c:179-190`. Observation: the build takes about 90 s on the x86 box. | None in natemu: keep the 24 MHz APIC and make `ovmf-24mhz` the image natemu runs by default (plan stage 3). |
| U2 | **Yes**: QemuVideoDxe drives the Bochs display; the boot manager and the shell draw at 1024x768. | Cases `boot/fw-shell-natemu` and `fw-shell-natemu-2g` (a control API snapshot of the shell prompt), run 20261202-002622-0e42, M2 Max (checked, `ovmf-board-wt`; first pass 20261202-002244-c4e2). | None. |
| U3 | **Yes**: the firmware's PS/2 drivers accept natemu's 8042; keys sent with the control API's `send_input` move the boot-manager menu and type shell commands. COM1 input works too (control: `machine.ps2 = false`). | The same cases and run. | None. |
| U4 | **Both windows work**, for the display and the disk. OVMF places 32-bit BARs bottom-up from 4 GiB - pow2floor(4 GiB - low RAM end) to FC000000H: from C0000000H at 3 GiB of RAM, from 80000000H at 2 GiB. The display's BAR0 lands at the window's start and is mapped there. No 64-bit BAR exists, so OVMF's 64-bit window is unused. | The same cases (3 GiB and 2 GiB). Linux booted from the firmware reports `root bus resource [mem 0x80000000-0xfbffffff window]` (cases `fw-debian-natemu-*`, 2 GiB). Source reading: `PlatformInitLib/MemDetect.c:84-85`; an independent review (GPT-6.2) found the arithmetic equal to OVMF's. | The window became a value per boot (10d9b613, review fixes 378d7deb). Nothing was refused at 2 GiB. |
| U5 | **Nothing refused.** No stop, #GP or ASSERT from reset to the shell or to Debian's login at 1, 2 and 4 vCPUs; REP INSB on fw_cfg works. The one assert seen was before P4, with 00:01.3 absent (`IoLibGcc.c(211)`), as the survey predicted. | The shell and `fw-debian-natemu-*` cases (they fail on an ASSERT in the debug log). | None. |
| U6 | **Yes with fw_cfg's CPU count**: Linux brings up 2 and 4 CPUs through the firmware. At 8 vCPUs the firmware finds all 8 (experiment). Without fw_cfg's count (the 50 ms broadcast wait): **not tried**. | Cases `fw-debian-natemu-2` and `-4` (`nproc` = vCPUs), run 20261202-004931-a8d0, M2 Max (checked). Experiment: `fw-shell-natemu-2g` edited to 8 vCPUs, not committed, run 20261202-005114-eb6f, M2 Max: the debug log says "MpInitLib: Find 8 processors". | None. |
| U7 | **No probe hangs.** Seen in the debug log: the CPU-hotplug probe at port AF00H reads all-ones ("modern CPU hotplug interface unavailable"); COM2 at 2F8H is absent ("PciSioSerial ... Device Error" at each connect); port 92H is unassigned. The per-port access record was **not pulled**: open. | Observation from the shell cases' debug logs. | None. |
| U8 | **Yes**: PcRtc reports no error; the shell's `time` and `date` give the right UTC time. | Cases `fw-shell-natemu*` (they type both commands). | None. |
| U9 | **Works.** OVMF installs natemu's tables through the table loader ("InstallQemuFwCfgTables: installed 4 tables"); Linux takes RSDP, XSDT, FACP, DSDT, FACS and APIC, the root bridge's `_CRS` is the firmware's window, the I/O APIC, MSI-X on virtio-blk, efivars and S0/S5 work, `sys_vendor` is natemu. Two cosmetic kernel messages were fixed (f6c97187): "Found PM-Timer Bug" (the PIIX4 PM function's revision was 0; now 03H) and "can't claim [io 0xb000-0xb03f]" (`_CRS` had no I/O range; a firmware boot's now has QEMU's 0000-0CF7 and 0D00-FFFF). Linux then reports `root bus resource [io 0x0000-0x0cf7]` and `[io 0x0d00-0xffff]` and neither message. | In-guest checks of `fw-debian-natemu-1/-2/-4` (runs under U6 and U10); the two fixes on a firmware Debian boot, M2 Max, run 20261202-010204-3617 (as reported). Independent review of P6 (GPT-6.2): the files match what OVMF's consumer reads. | The table loader (cfbe2f4a, 80b676d3); the two fixes (f6c97187). |
| U10 | **Disk: works.** The cloud image boots from its ESP's removable-media path (`\EFI\BOOT\BOOTX64.EFI`, shim, then `grubx64`). **ISO: no CD-ROM device is needed, on the reference or on natemu.** Under QEMU the Debian 13.7.0 netinst ISO as a read-only virtio-blk disk boots through OVMF and GRUB and the installer finds its media there ("Detecting hardware to find installation media", "Scanning installation media", "Configuring apt-cdrom-setup"). Under natemu the same ISO passes its case and the installer finds its media too ("Scanning installation media", "Loading additional components", "Configuring apt-cdrom-setup", no failure word), then stops at "Detect network hardware: No Ethernet card" (the case has no network device). The evidence is weaker than it should be: the case starts the kernel from GRUB's command line, not from the installer's own menu entry, and takes the scan's words as success without reading a file from the mounted ISO (plan stage 2 tightens it). | `fw-debian-natemu-1`, run 20261202-004732-21f6, M2 Max (checked; observation: the case took 1 min 32 s). `fw-installer-qemu`, M3, runs 20261202-002326-93f7 and 20261202-004154-63eb (as reported). `fw-installer-natemu`, rented M4, commit e6cb4f72, run 20261202-005022-8516, and a rerun there that kept `media.txt` (as reported; observation: the case took 3 min 15 s). The installer kernel is started from GRUB's command line (`c`, `linux /install.amd/vmlinuz console=ttyS0,115200n8 ---`, `initrd`, `boot`). | The two virtio fixes below. |
| U11 | **Measured; the firmware phase is about 8 s slower than QEMU's, from one cause.** Table and cause below. Cold and warm differ by under 0.4 s, so translation is not where the time goes. | Bench cases `fw-boot-natemu` (run 20261202-005321-94f5, commit e6cb4f72) and `fw-boot-qemu` (run 20261201-235521-f3c7, commit d80db54a), both Mac mini M4 (as reported). Cause: a debug-tier profile, Mac mini M4, branch `ovmf-u11`, run 20261202-010632-3863 (as reported). | Port 64H reads FFH when the 8042 is absent: being validated, not on the branch yet. |
| U12 | **Yes**: the shell's `reset -s` ends the run as a power-off (status 0) and `reset` as a reset through CF9H (status 2). | `fw-shell-natemu` ends with `reset -s`, `fw-shell-natemu-2g` with `reset` (run 20261202-002622-0e42). | The CF9H register (cac18457). |
| U13 | **The probe passes without a stop, and variables are RAM-only.** The debug log: "QemuFlashDetected => FD behaves as ROM", "QEMU flash was not detected. Writable FVB is not being installed", "EMU Variable FVB: Using pre-reserved block". Variables, boot entries included, are lost at power-off, and the fault-tolerant-write area is initialised again at each boot. | Observation from the shell cases' debug logs; source reading `QemuFlash.c:107-110`. | None in the prototype; persistent variables are stage 4. |

### U11: the numbers

Bench cases `fw-boot-natemu` (natemu commit e6cb4f72, run 20261202-005321-94f5, cold = empty translation cache, warm =
cache filled by an untimed boot) and `fw-boot-qemu` (QEMU 11.1.2 under TCG, machine `pc`, commit d80db54a, run
20261201-235521-f3c7), both on the Mac mini M4, December 1-2, 2026: the stock OVMF, the Debian cloud image, 2 GiB,
debug console off. Seconds from launch.

| vCPUs | | Boot manager (`BdsDxe: loading Boot`) | Linux's first line | Login prompt |
|---|---|---|---|---|
| 1 | natemu cold / warm | 8.69 / 8.40 | 15.28 / 14.95 | 68.25 / 67.94 |
| 1 | QEMU | 0.72 | 9.46 | 37.02 |
| 4 | natemu cold / warm | 8.56 / 8.60 | 15.16 / 15.17 | 44.25 / 44.18 |
| 4 | QEMU | 0.78 | 9.62 | 24.99 |

- **The firmware phase.** About 7.6 of natemu's 8.7 s are six waits of about 1.27 s each in Ps2KeyboardDxe's 8042
  self-test (the profile run above). The bench cases run with `machine.ps2` off, and natemu answers a read of port 64H
  with 0 when the 8042 is absent; OVMF takes the controller as absent only when the status reads FFH, so each console
  connect self-tests it and times out. QEMU with its 8042 off, and natemu with PS/2 on, show no such gaps. The fix
  (64H reads FFH when absent) landed (ed539e5e). Final boot (`fw-boot-natemu`, Mac mini M4, run 20261202-020313-3783), 1 vCPU: boot manager 0.78 s, kernel's first line 7.42 s, login 17.82 s (were 8.69 / 15.28 / 68.25, run 20261202-005321-94f5); 4 vCPUs login 15.22 s (was 44.25). The rest of the login gain came from the speculation barriers, on by default where the host has FEAT_SB and FEAT_CSV3 (c081f2f7). The modern-only QEMU control `fw-boot-qemu-modern` takes 38.63 s / 25.80 s; the arm64 HVF reference `fw-boot-qemu-arm64-hvf` (M4, run 20261202-015322-75fe) reaches its boot manager in 5.57 s / 5.14 s. `ovmf-24mhz` shows
  the same six gaps, so the APIC rate is not this cost.
- **From the boot manager to Linux's first line** (GRUB and the kernel's decompression) natemu takes 6.6 s where QEMU
  takes 8.7-8.8 s (differences of the table's columns).
- **From Linux's first line to login** natemu takes 53.0 s at 1 vCPU and 29.1 s at 4, QEMU 27.6 s and 15.4 s. This is
  Linux and user space, not the firmware; it is the larger gap and is not explained here (open item).
- **The control is not yet matched:** QEMU's disk was `virtio-blk-pci` with its defaults, a transitional device on
  `pc`, which OVMF drives with another driver than natemu's modern-only device. The matched control (modern-only) is
  to be measured before the page's numbers are published (plan stage 6).

## Fixes the plan did not foresee

- **virtio-pci Subsystem Device ID** (a3f957c1). OVMF's Virtio10Dxe binds only functions whose Subsystem Device ID is
  40H or more (`Virtio10BindingSupported`), which is what virtio 1.2 section 4.1.2.1 says a modern device should
  have. natemu's was the bare device ID, so the firmware saw the disk and bound no driver. Firmware boots now give
  40H + the device ID; kernel boots keep the old value (a decision for stage 1).
- **virtio-blk without SIZE_MAX and SEG_MAX** (e6cb4f72). Both features are optional in the specification; natemu
  refused a driver that did not accept them and answered an I/O error to any data buffer over 4096 bytes. Linux always
  accepts both, which hid it. OVMF accepts neither and sends each transfer as one descriptor of up to 1 GiB. The
  device now serves such a driver in pieces; drivers that accept the limits take the path they took. This is a
  conformance fix for every boot kind, not a firmware-only change. Its independent review (GPT-6.2) found two
  blocking defects, both in the new path only: the host allocates a buffer of the whole request (up to 1 GiB, outside
  the device's 4 MiB budget), and a large read can publish its completion before the invalidation of code on earlier
  payload pages is acknowledged. The fix (streaming within the budget) is in progress, **not on the branch yet**.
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
a3f957c1. The other half is in the plan's stage 1: on the final heads boot/devices/io/unit 2585 passed (rented M4), system 15548 and faults/interp/programs/smp 84995 (Mac mini, e89e1a4e), static/fp 5109 plus fexc-replay (M2, run 20261202-030915-d0a0); smp at c0bdd8ce was still running.

## Open items

- One pre-existing race, recorded and not fixed: a windowless copy can publish before stale code is drained (not M3 scope).
- U11: why Linux's own boot (first line to login) took about twice QEMU's time is answered: 64H's keyboard self-test timeouts and PTI (barriers now on by default); natemu's login is now 17.82 s against QEMU's 38.63 s.
- U10: a stronger media check (the installer's own menu entry, a file read from the mounted ISO); installers beyond
  Debian's; an installation run to its end (done under QEMU: plan stage 2; on natemu: stage 5).
- U13: persistent variables. The named installers do not need them: Debian 13.7.0 and Fedora 45 Server write the
  removable-media path, and the installed disk boots on a fresh launch with RAM variables ([S5a](ovmf-installers.md)); the
  owner deferred them within M3 (D1).
- U7: the device-access record of one shell boot was not pulled. U6 without fw_cfg's CPU count was not tried; natemu
  always gives the count, so it is dropped.
- Not started in the prototype: Secure Boot, a Windows PE probe (roadmap M3, P3).
