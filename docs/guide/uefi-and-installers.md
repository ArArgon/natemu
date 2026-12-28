# Booting through UEFI and installing a distribution

natemu can start a disk image the way a PC does: through UEFI firmware, which finds the image's own bootloader and runs
it. This is also how you run an installer from an ISO and install to a disk. The settings are in
[configuration](configuration.md#booting-through-uefi); this page walks through using them.

To generate a ready-to-boot ISO install VM inside a setup workspace (with thin-provisioned `qcow2` or `raw` disk,
SATA/virtio bus, CD-ROM media, optional driver ISO, `virtio-gpu`/`bochs`/headless display, tablet, HD Audio, and OVMF
discovery), run `tools/workspace vm` (guided) or `tools/workspace vm iso NAME --iso /path/to/installer.iso` and
start it with `natemu-run NAME`. To boot an existing UEFI disk image, run `tools/workspace vm disk NAME --disk PATH`.

## What you need

- UEFI firmware: an OVMF image (`OVMF.fd`, or `OVMF_CODE.fd` and `OVMF_VARS.fd`). natemu does not ship one. Build it as
  [configuration](configuration.md#booting-through-uefi) shows, or let the tests build it
  (`tools/natemu-test prepare tests/boot -k fw-shell-natemu`). The quickest source is Homebrew's QEMU:
  `brew install qemu` installs `/opt/homebrew/share/qemu/edk2-x86_64-code.fd` and, in some versions, its variables file
  `edk2-i386-vars.fd`, which boot as the pair `code` and `vars` below. `tools/workspace vm` finds them by itself and
  writes the variables file, which starts out empty, when it is missing; to use your own firmware, choose a single file or code and variables under
  UEFI firmware, or pass `--uefi OVMF.fd` or `--uefi CODE,VARS`. That build was not made for natemu's timer, so the firmware's own timed waits
  take about 42 times as long (a 2-second wait for a key takes over a minute): press Enter at a menu rather than wait.
  Its `edk2-x86_64-secure-code.fd` is a Secure Boot build and does not work.
- The `fexc` compiler build, as for any natemu boot, and 2 GiB of RAM or more.
- A disk image, or an installer ISO and an empty disk file to install to (for example `python3 -c 'import os; os.truncate("target.raw", 10 << 30)'`).

## Booting a disk image

```toml
[machine]
ram = "2G"

[engine]
fexc = "build/fexc"           # leave [engine] out in a workspace: natemu-run passes both
runtime = "build/natemu-runtime"

[boot.uefi]
image = "OVMF.fd"             # or, with Homebrew's QEMU (above):
# code = "/opt/homebrew/share/qemu/edk2-x86_64-code.fd"
# vars = "/opt/homebrew/share/qemu/edk2-i386-vars.fd"
nvram = "debian.nvram"

[[disk]]
id = "root"
path = "debian.raw"
```

```sh
natemu --config debian.toml
```

First you see the firmware's messages, then the distribution's own boot menu (GRUB for Debian and Fedora), then the
kernel, then the login prompt on the display or serial console. A guest reboot starts the machine again.
`nvram` keeps the boot entries the system has made, so it comes up through its own entry next time. Without it the
firmware starts from its defaults each time, which still boots a disk that has the standard removable-media bootloader
(both installers below write one).

## Installing from an ISO

Give the ISO as a read-only disk, before the target disk, and boot as above:

```toml
[[disk]]
id = "iso"
path = "debian-13.7.0-amd64-netinst.iso"
readonly = true

[[disk]]
id = "target"
path = "target.raw"
```

Debian 13.7 netinst and Fedora 45 Server can read the ISO from this virtio disk. For an installer that expects a
CD-ROM, add `media = "cdrom"` to the ISO's `[[disk]]` section. This selects a [SATA CD-ROM](configuration.md#the-device-list-and-guest-names).

Choose the installer in the firmware's boot menu or let it start by default. Run the installation and let the
installer reboot. Once natemu restarts the machine, remove the ISO disk from the configuration and start again
to boot the installed system.
Two things to know:

- Install to the target disk only. In Debian's installer, the boot loader goes to the first disk by default, which is
  the read-only ISO; pick the target disk when it asks.
- Keep `nvram` set, so the boot entry the installer writes survives the restart.

With a network device (`[[nic]]`, see [configuration](configuration.md)) the installers can use their mirrors; without
one they install from the ISO alone.

An install takes minutes, not hours: on a rented M4 the offline Debian netinst install ran 154 s
(case `fw-install-debian-natemu`, campaign tier). It is one observation from a campaign case, not a benchmark.

## Windows

Windows guests are experimental, and Windows 11 has not been tried. For Windows 10, `tools/workspace vm iso NAME --iso /path/to/windows.iso --os windows` makes a VM with what Windows needs, and
the template "Windows 10" in the window of `tools/workspace vm` fills in the same:

- A SATA disk of 64 GB, which Windows installs to without a driver. Give another size with `--disk-size`.
- `virtio-win.iso` as a second CD-ROM. Without its drivers Windows has no network, because natemu's only network card is a virtio one. Download it
  from [Fedora](https://fedorapeople.org/groups/virt/virtio-win/direct-downloads/stable-virtio/virtio-win.iso) and name it once with
  `tools/workspace config windows.enabled=true files.virtio_iso=/path/to/virtio-win.iso`; the tool copies it into the workspace. After the installation, run `virtio-win-guest-tools.exe` on
  that disc in Windows. `--driver-iso none` leaves the disc out. When the file is not chosen or no longer there, the tool makes the VM without it
  and says what to add to `vm.toml` later.
- "Hardware clock" set to local time (`rtc = "localtime"` under `[machine]`), because Windows reads the PC's clock so. In a VM made before December 27, 2026 the clock in
  Windows is off by the time zone: choose "Local time" at "Hardware clock" under System in `tools/workspace vm`.
- With Direct3D in the workspace, the disc with natemu's 3D driver as well, and Direct3D turned on in `vm.toml`. `--direct3d` chooses between
  `dxmt`, `d3dmetal` and `venera`, or `none`, which leaves the driver's disc out too; `--no-3d-disc` leaves out only the disc. A part that is not built yet
  is left turned off in `vm.toml`; the build that makes it turns it on.

Installing Windows 10, with the VM made and started as the tool says:

1. Press a key in the window when it says "Press any key to boot from CD or DVD". That is about 2 seconds after the start, for
   3 seconds. If you miss it, the screen ends at "Start PXE": press Ctrl-A, then x in the terminal, and start the VM again.
2. Answer Setup's questions. Choose "Custom" and the empty 64 GB drive. Windows restarts by itself; press no key then.
3. Windows asks for a network, which it does not have yet. Choose "I don't have internet", at the bottom left, then "Continue with limited setup".
4. On the desktop, run `virtio-win-guest-tools.exe` on the virtio-win disc and keep its choices. The network then works without a restart.

Windows starts from its disk from then on, also with the ISO still attached. Once the ISO file is moved or deleted, the VM
starts with that CD drive empty, and natemu says so in the terminal. To remove the drive, use `tools/workspace vm`, or delete its `[[disk]]` block in `vm.toml`. This was done once from start to finish, with Windows 10 Enterprise LTSC 2021 on an M2 Max.
Windows 11 was not tried.

For a Windows disk you already have: `tools/workspace vm disk NAME --disk PATH --os windows`.

### Windows 7

64-bit Windows 7 starts from a disk it is installed on: `tools/workspace vm disk NAME --disk PATH --os windows7`, or the template "Windows 7" in
`tools/workspace vm`. The disk needs no change: `legacy_video = true` in the VM's `vm.toml` gives the firmware the old video BIOS call that Windows 7
expects ([configuration](configuration.md#booting-through-uefi)). Windows 7 also needs Hyper-V off. For a VM you already have, turn "Legacy video" on under
Boot and "Hyper-V features" off under System in `tools/workspace vm`, or write `legacy_video = true` under `[boot.uefi]` and `hyperv = false` under `[machine]`. If you once put UefiSeven on
the disk by hand, it can stay.

- With Direct3D in the workspace, the VM has it turned on, and the disc with natemu's driver. Direct3D 10 and 11 then use the Mac's GPU, as an experiment: [3D graphics in Windows](windows-3d.md#windows-7).
- For the network, install the driver from `virtio-win.iso` by hand: open the Device Manager, right-click the network card (an "Ethernet
  Controller" under "Other devices"), choose "Update Driver Software", then "Browse my computer for driver software", and give the folder
  `NetKVM\w7\amd64` on that disc.
- `tools/workspace vm iso NAME --iso PATH --os windows7` makes a VM to install Windows 7 from its disc. Setup of the original Windows 7
  SP1 disc reaches its first screen, with 1 and 4 processors, and a full installation through the VM window worked without
  issues, once.
- 32-bit Windows 7 does not start: it has no UEFI boot.

### 3D graphics

Direct3D on the Mac's GPU, what it needs and how to install its driver: [3D graphics in Windows 10](windows-3d.md).

## Current limits

Secure Boot firmware builds are unsupported. Windows Setup can read the installation media, and an installed
Windows 10 guest has run desktop apps. Installing Windows 11 is still open. See the
[Windows milestone](../roadmap.md#windows-10-and-11-m4).
