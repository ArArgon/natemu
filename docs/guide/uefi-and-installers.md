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
  `brew install qemu` installs `/opt/homebrew/share/qemu/edk2-x86_64-code.fd` and `edk2-i386-vars.fd`, which boot
  as the pair `code` and `vars` below. That build was not made for natemu's timer, so the firmware's own timed waits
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

Windows guests are experimental. `tools/workspace vm iso NAME --iso /path/to/windows.iso --os windows` makes a VM with what Windows needs, and
the guided `tools/workspace vm` asks for the system too:

- A SATA disk of 64 GB, which Windows installs to without a driver. Give another size with `--disk-size`.
- `virtio-win.iso` as a second CD-ROM. Without its drivers Windows has no network, because natemu's only network card is a virtio one. Download it
  from [Fedora](https://fedorapeople.org/groups/virt/virtio-win/direct-downloads/stable-virtio/virtio-win.iso) and name it once with
  `tools/workspace config windows.enabled=true files.virtio_iso=/path/to/virtio-win.iso`. After the installation, run `virtio-win-guest-tools.exe` on
  that disc in Windows. `--driver-iso none` leaves the disc out. When the file is not chosen or no longer there, the tool makes the VM without it
  and says what to add to `vm.toml` later.
- With Direct3D in the workspace, the disc with natemu's 3D driver as well, and Direct3D turned on in `vm.toml`. `--direct3d` chooses between
  `dxmt` and `d3dmetal`, or `none`, which leaves the driver's disc out too; `--no-3d-disc` leaves out only the disc. A part that is not built yet
  is left turned off in `vm.toml`; the build that makes it says what to change there.

For a Windows disk you already have: `tools/workspace vm disk NAME --disk PATH --os windows`.

To have Direct3D in the workspace, choose it on the page of `tools/workspace config`, or:

```sh
tools/workspace config graphics.windows=dxmt            # or d3dmetal, or dxmt,d3dmetal
```

| Choice | Direct3D | You supply |
|---|---|---|
| `dxmt` | 10 and 11. Direct3D 9 programs stop working in that Windows, even without 3D | Microsoft's two packages |
| `d3dmetal` | 10, 11 and 12. 9 ran in one benchmark; little else was tried | Microsoft's two packages, Apple's Game Porting Toolkit 3.0, Rosetta |

It is for Windows 10 and needs macOS 26 or later. The driver is not signed by Microsoft, so Windows has to run in test-signing mode, which
lowers the security of that Windows. `tools/workspace check` lists what is missing, with links; it checks that each file is the right one.
`tools/workspace build` then builds what you chose, and later builds a part again only when something it is made from has changed. When the driver
is a new one, `build` names the VMs that use it: start each and run `install.cmd` on the disc in Windows again. For a VM that you made before
the driver was built, it names the file and the lines to change.

## Current limits

Secure Boot firmware builds are unsupported. Windows Setup can read the installation media, and an installed
Windows 10 guest has run desktop apps. A repeatable installation guide for Windows 10 and 11 is still open. See the
[Windows milestone](../roadmap.md#windows-10-and-11-m4).
