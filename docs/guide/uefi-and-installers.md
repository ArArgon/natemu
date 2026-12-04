# Booting through UEFI and installing a distribution

natemu can start a disk image the way a PC does: through UEFI firmware, which finds the image's own bootloader and runs
it. This is also how you run an installer from an ISO and install to a disk. The settings are in
[configuration](configuration.md#booting-through-uefi); this page walks through using them.

To generate a ready-to-boot ISO install VM inside a setup workspace (including sparse disk creation and OVMF discovery),
run `tools/natemu-setup vm iso NAME --iso /path/to/installer.iso` and start it with `natemu-run NAME`.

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
fexc = "build/fexc"           # omit when running from a setup workspace (../lib/fexc is auto-discovered)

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

natemu has no CD-ROM device, so the installer finds its media on the read-only disk; the two installers that were
tested (Debian 13.7 netinst and Fedora 45 Server) work this way without changes. Choose the installer in the firmware's
boot menu or let it start by default, run the installation (text or graphical), and let the installer reboot. When it
does, natemu restarts the machine; remove the ISO disk from the file and start again, and the installed system boots.
Two things to know:

- Install to the target disk only. In Debian's installer, the boot loader goes to the first disk by default, which is
  the read-only ISO; pick the target disk when it asks.
- Keep `nvram` set, so the boot entry the installer writes survives the restart.

With a network device (`[[nic]]`, see [configuration](configuration.md)) the installers can use their mirrors; without
one they install from the ISO alone.

An install takes minutes, not hours: on a rented M4 the offline Debian netinst install ran 154 s
(case `fw-install-debian-natemu`, campaign tier). It is one observation from a campaign case, not a benchmark.

## Not supported

Secure Boot firmware builds, and installing Windows (it reaches Setup but not a finished install). See
[the design](../design/boot.md).
