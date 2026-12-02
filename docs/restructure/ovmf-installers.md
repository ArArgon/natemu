# UEFI installers: without persistent variables (experiment S5a), then on natemu (stage 5)

Status: December 2, 2026, branch `ovmf-s5a` (on `m3-uefi` 479cd5d5). Stage 5 of [the UEFI plan](ovmf-plan.md) asks
whether an installed system boots when the firmware keeps its variables in RAM only (finding U13 of
[the prototype](ovmf-prototype-findings.md)), which decides whether stage 4 (persistent variables) is needed for M3's
exit. This page holds the reference's answer: QEMU, with the same firmware and the same restriction as natemu.

**Result.** No, for both named installers: neither needs persistent variables. Both installers write the
removable-media path `\EFI\BOOT\BOOTX64.EFI` (shim) next to their own folder, and a fresh launch with empty RAM
variables boots the installed disk to its login prompt through OVMF's automatic boot option for the disk. The boot
entry an installer writes (into RAM) is lost at power-off and is not needed.

## How it was run

Case `fw-install-<distro>-qemu` in `tests/boot` (runner `tests/boot/run_fw_install.py`, suites `fw-install-debian` and
`fw-install-fedora`). They are in the campaign tier, so smoke, affected and the gate never run them:
`tools/natemu-test run --tier campaign tests/boot -k fw-install`. Each case does the following:

- **Machine.** The pinned QEMU 11.1.2 under TCG, machine `pc`, 2 vCPUs and 2 GiB. The firmware is the stock `OVMF.fd`
  as `-bios`, so it is ROM: "QEMU flash was not detected", and the variables are emulated in RAM (U13), exactly
  natemu's situation. The machine has no network device and no display, COM1 is the console, and it runs with
  `-no-reboot`, so the installer's reboot ends QEMU.
- **Install launch.** The ISO is a read-only virtio-blk disk; there is no CD-ROM device, since natemu has none. Next
  come an empty sparse 10 GiB raw target disk (virtio-blk) and a small read-only seed disk with the answers. The runner
  types the installer's kernel line at the ISO's GRUB command line, with a serial console, and waits for QEMU to exit.
- **ESP listing.** The runner then reads the target disk itself (GPT, then FAT) and lists the ESP's files in
  `esp.txt`.
- **Fresh launch.** A second launch has only the target disk and new, empty RAM variables. It passes when the installed
  system's getty prints `s5a login:` on COM1. If OVMF ended in its shell instead, the runner would record the boot
  manager's lines and start `FS0:\EFI\<distro>\shimx64.efi` from the shell as a diagnostic. Neither distribution came
  to that.

Answers: **Debian** takes a preseed file, packed in a newc cpio on the seed disk. GRUB loads that cpio by block list as
a second initrd (`initrd /install.amd/initrd.gz (hd1)0+5`), and debian-installer reads `/preseed.cfg` from its initrd.
The install is offline from the netinst ISO alone: no network, no mirror, no tasks. **Fedora** takes a kickstart on a
FAT12 volume labelled OEMDRV, written by the runner, named by `inst.ks=hd:LABEL=OEMDRV:/ks.cfg`. The DVD's repository
comes from the ISO disk by its label (`inst.repo=hd:LABEL=Fedora-S-dvd-x86_64-45`). The kickstart runs in `cmdline`
mode and installs `@core`. Neither answer file touches the boot-loader defaults, except Debian's GRUB target disk
(below).

## Debian 13.7.0 netinst

- **Install: completed, offline, no CD-ROM, no display.** The installer found its media on the virtio disk. It
  installed the base system and GRUB, then printed "Rebooting into your new system" and "reboot: Restarting system".
  Machine time on the Mac mini M4: about 6.5 min from launch to QEMU's exit (2 vCPUs, TCG).
- **One answer was needed beyond the defaults:** `grub-installer/bootdev /dev/vdb`. The default target, the first
  disk, is the read-only ISO, and the installer stopped there with "[!!] Install the GRUB boot loader: Installation
  step failed" (after "Running "grub-install /dev/vda""). On a real machine the target disk would normally be the only
  writable one.
- **ESP written:** `\EFI\debian\` holds shimx64.efi, grubx64.efi, mmx64.efi, fbx64.efi, BOOTX64.CSV and grub.cfg.
  `\EFI\BOOT\` holds BOOTX64.EFI (shim, the same size as shimx64.efi), grubx64.efi, mmx64.efi and fbx64.efi. The
  removable path is the installer's own default: the installed system's debconf database has
  `grub2/force_efi_extra_removable` true (marked seen) and `grub2/update_nvram` true, and the preseed sets neither.
  This was read from the target disk with debugfs, as an experiment outside the case.
- **Fresh launch with empty variables: boots.** OVMF prints `BdsDxe: loading Boot0002 "UEFI Misc Device" from
  PciRoot(0x0)/Pci(0x2,0x0)`, its automatic option for the disk, which loads `\EFI\BOOT\BOOTX64.EFI`. Then come the
  installed GRUB 2.12-9+deb13u2 menu on COM1, "Loading Linux 6.12.107+deb13-amd64", and `s5a login:` on ttyS0.
- Runs: `fw-install-debian-qemu` on the Mac mini M4. Run 20261202-013709-14fa is the install and fresh boot described
  here; its judge was still waiting for a kernel line the quiet kernel does not print, so it records no verdict. Run
  20261202-014704-4f72 (commit 21d92994) is the pass: install 396 s, login 20 s after the fresh launch.

## Fedora 45 Server DVD

- **Install: completed, offline, no CD-ROM, no display.** dracut found the DVD on the read-only virtio disk by its
  label, mounted its stage 2 and repository from it, and took the kickstart from OEMDRV. It also examined OEMDRV as a
  driver disk ("Examining /dev/vdc"), which found nothing and did no harm. Anaconda installed `@core` (390 packages)
  and the boot loader, then rebooted. Machine time on the MacBook Air M3: 1328 s from launch to QEMU's exit (2 vCPUs,
  TCG).
- **ESP written:** `\EFI\fedora\` holds shimx64.efi, shim.efi, grubx64.efi, mmx64.efi and BOOTX64.CSV.
  `\EFI\BOOT\` holds BOOTX64.EFI (shim) and fbx64.efi, with no GRUB. So a boot through the removable path runs
  shim's fallback, which reads `\EFI\fedora\BOOTX64.CSV`, writes a boot entry and starts it. With RAM variables it
  does this on every cold boot. Here it started the entry without a reset: a reset would have ended QEMU, which runs
  with `-no-reboot`.
- **Fresh launch with empty variables: boots.** `BdsDxe: loading Boot0002 "UEFI Misc Device" from
  PciRoot(0x0)/Pci(0x2,0x0)`, then Fedora's GRUB and kernel, and a login prompt 42 s after launch.
- Runs: `fw-install-fedora-qemu`, MacBook Air M3, run 20261202-013710-3eca (commit a1f02ac3: install pass, fresh-boot
  pass) and run 20261202-020110-a323 (commit d345b81e, the final judge: install 1752 s, `s5a login:` 44 s after
  the fresh launch). The two install times differ by 32 %; the M3 was shared with another run, and these are
  observations, not benchmark numbers.

## What this means for M3

- **M3's exit needs no persistent variables for its named installers (Debian, Fedora).** Both boot again after a
  power-off through the removable-media path and OVMF's automatic disk option, which is the path the Debian cloud image
  already uses under natemu (U10). This holds as long as natemu's firmware boot behaves as the reference here: the
  matching `-natemu` installer cases are the next step (stage 5).
- **What persistent variables would still buy** is shown by `fw-install-debian-noremovable-qemu`: the same Debian
  install with "Force GRUB installation to the EFI removable media path?" answered no. The installer
  then writes only `\EFI\debian\` (shimx64, grubx64, mmx64, fbx64, BOOTX64.CSV) and its boot entry into RAM. On
  the fresh launch OVMF says `BdsDxe: failed to load Boot0002 "UEFI Misc Device" ...: Not Found`, then "No bootable
  option or device was found" and "Press any key to enter the Boot Manager Menu". This OVMF build does not fall into
  its shell by itself. Mac mini M4, run 20261202-015557-114a (commit d345b81e): install 418 s, then the fresh boot
  waited its full 600 s cap with no login, which is the expected answer.
  The rerun at ed921656 (run 20261202-021324-c4bc, install 452 s) stops at that line and presses a key. OVMF then
  starts `Boot0000 "BootManagerMenuApp"`, where a person at the console would have to choose a file by hand; the run
  did not parse the menu's entries. An installer that
  writes only its own boot entry needs stage 4, or a user who picks the loader by hand in that menu at every boot.
  Debian does this when the question is answered no; other installers are not checked here.
- Neither installer needed a CD-ROM device or a display; serial and virtio disks were enough. Both read their answers
  from a disk, with no network.

## On natemu (stage 5)

December 2, branch `m3-uefi-s5`, commit 680065b2. Each S5a case has a natemu twin in the same suite and the campaign
tier: `fw-install-debian-natemu` and `fw-install-fedora-natemu`. The answers, disks and launches are the reference's. On
top of that, natemu gets the VM's variables file (`[boot.uefi] nvram`, made for the run), so the boot entry the
installer writes is still there on the fresh launch. At the login prompt the case logs in as root and checks the
machine as the `fw-debian` cases do: SMBIOS vendor `natemu`, `nproc` 2, root on a partition of `/dev/vda`, and the
FADT's access sizes 2, 2, 3. Like the QEMU cases, the run deletes its target disk, seed disk and variables file at
the end and keeps only logs.

| Case | Machine | Run | Install | Fresh boot to `s5a login:` | QEMU reference, same machine |
|---|---|---|---|---|---|
| `fw-install-debian-natemu` | rented M4 | 20261202-140341-1dc1 | 154 s | 14 s, `Boot0006 "debian"` | 396 s, login 20 s (20261202-014704-4f72) |
| `fw-install-fedora-natemu` | MacBook Air M3 | 20261202-141243-9e32 | 348 s | 25 s, `Boot0006 "Fedora"` | 1328 s and 1752 s, login 42-44 s (20261202-013710-3eca, 20261202-020110-a323) |

All three results pass in both runs: install, fresh boot and machine checks. These are single observations from
campaign runs, not benchmark numbers. On the same machine, natemu's installs took 2.6x (Debian) and 3.8-5x
(Fedora) less time than QEMU's TCG.

- **What the installers needed from natemu:** nothing beyond the stages already built. The virtio disks were enough,
  with the ISO as a read-only disk and no CD-ROM device. The reset at the end ends the run (`on_reset = "exit"`).
  The variables file saves the entry each installer wrote from Linux (`efibootmgr`). On the fresh launch OVMF starts
  that entry, `\EFI\<distro>\shimx64.efi`, rather than the removable-media path. No answer had to change for
  natemu.
- **Found on the way (fixed in the runner, not natemu):** Fedora 45's systemd prints an OSC 3008 escape sequence
  before each command's first output line. `run_fw_boot.plain()` leaves it in place, so `FWCHK vendor=natemu` was
  not at a line start. The Mac mini M4's first run (20261202-140346-a56f, install 297 s) failed only that check.
  Since 680065b2 the run strips OSC sequences before it reads the fields.

### With the network (not reproducible)

Two more campaign cases give the VM a NIC (natemu's slirp NAT) and install from the distribution's own mirrors, as
a user with a network would. What they install depends on the mirror that day, and their time depends on the host's
network, so they are evidence that the network path works, never numbers to compare. Their suite comments say so.

- `fw-install-debian-net-natemu`: DHCP, deb.debian.org with the security and updates services, the `standard` task
  and the mirror's upgrades. MacBook Air M3, run 20261202-140508-a737: pass, install 268 s, login 16 s through
  `Boot0007 "debian"`, machine checks pass.
- `fw-install-fedora-net-natemu`: Anaconda's stage 2 from the DVD, `ip=dhcp`, and the packages from the `fedora-45`
  and `updates-released-f45` mirror lists. Rented M4, run 20261202-141335-e0c2: pass. Anaconda downloaded 429 RPMs
  (615 MiB) in about 4 min. Install 535 s, login 24 s through `Boot0007 "Fedora"`, machine checks pass.

### What a user sees (stage 5)

December 2, campaign cases `fw-installer-gui-debian-natemu` and `fw-installer-gui-fedora-natemu`
(`tests/boot/run_fw_gui.py`). The ISO is a read-only virtio disk, the display is natemu's Bochs display, the
keyboard is the PS/2 keyboard, and every key goes in through the control API's `send_input`. GRUB's menu of both ISOs
is found as a picture that stands still (Debian's menu is graphical and writes nothing on COM1). The runner takes the
installer's default graphical entry ("Graphical install"; Fedora's "Install Fedora 45", one Up from the menu's
default "Test this media"), opens GRUB's editor with `e` and appends a serial console to the `linux` line, so the
kernel's log is on COM1; it then boots the entry and takes a snapshot every 10 s.

Pass: the kernel's command line has the appended console; `bochs-drm`, the driver of natemu's display device, binds
and registers a frame buffer device after the firmware's framebuffer driver; the snapshot has more than 100
distinct colours, is at least 640 x 480, differs from GRUB's picture and stands unchanged for 30 s; and ArrowDown
then changes it (the installer reads the PS/2 keyboard). Each check fails on its own in `tests/boot/test_fw_gui.py`;
`--no-display` (the run ends at once), `--expect-size 1x1` and `--timeout 12` failed as they should in real runs.

| Case | Machine | Run | GRUB | Kernel | First screen | Picture |
|---|---|---|---|---|---|---|
| `fw-installer-gui-debian-natemu` | MacBook Air M3 | 20261202-144936-802f | 14.7 s | 21.7 s | 63 s: language list | 1024 x 768, 1954 colours |
| `fw-installer-gui-debian-natemu` | Mac mini M4 | 20261202-144825-6217 | 13.9 s | 20.9 s | 62 s | the same digest as the M3's |
| `fw-installer-gui-fedora-natemu` | MacBook Air M3 | 20261202-144936-802f | 14.6 s | 24.5 s | 138 s: Anaconda's welcome | 1024 x 768, 6598 colours |

(Seconds from the start of natemu; one observation each, not benchmark numbers.)

- **Linux's display driver:** on both ISOs the firmware's framebuffer (OVMF's GOP, the Bochs display in its VBE mode at
  `c0000000`) is taken first by the kernel's own early driver (Debian `efifb`, "EFI VGA frame buffer device" at
  about 2.0 s; Fedora `simpledrm`, 1.7 s). Then `bochs-drm` finds the device ("Found bochs VGA, ID 0xb0c5",
  framebuffer 32 MiB, EDID blob), replaces it, and registers the frame buffer device for the console. natemu's
  `display_changed` notifications show the mode changes. Debian: GRUB's graphical menu sets 800 x 600 (efifb
  inherits it), `bochs-drm` sets 1024 x 768 and then flips pages (offset 3 MiB). Fedora: 1024 x 768 from the
  firmware to the end (GRUB's menu is text, and the display turns off and on once at the driver handover).
- **Two things about the installers, not natemu:** debian-installer starts its graphical frontend only when
  `/dev/console` is the framebuffer console (it prints "Framebuffer not available; disabling graphical frontend"
  and shows the text frontend otherwise), so the appended consoles are `console=ttyS0,115200n8 console=tty0` in
  that order: the last one is `/dev/console`. Fedora 45's Anaconda chooses its text interface when the kernel has a
  serial console ("setting display mode to TUI" in `/tmp/anaconda.log`), so its entry also gets `inst.graphical`.
- **What the installers needed from natemu:** nothing. Anaconda's graphical interface (on
  `bochs-drm`) starts and draws its welcome screen with the language list.
- The key check differs in what it sees: on Debian ArrowDown moves the language list's selection to the next language
  (5.6 % of the picture); on Fedora the search field has the focus, so ArrowDown moves the focus to the Quit button
  (0.3 %).
