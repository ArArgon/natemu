# natemu

natemu runs x86-64 Linux on an Apple Silicon Mac. It runs the guest system in a hardware virtual machine and
translates its x86 instructions to the Mac's ARM instructions as it goes, which makes it several times faster than
QEMU's software emulation: nearly 7 times faster on average across a set of 12 programs on an M4 Mac
([benchmarks](docs/dev/benchmarks.md)).

## Status

natemu is experimental. What works today:

- **Systems:** the Debian 13 cloud image runs with networking and a disk, and the Debian 13 and Fedora 45 installers
  install from their ISO files. The kernels of Debian 10 to 12, Ubuntu 20.04 to 26.04, Fedora 45 and Alpine 3.24 have
  also booted.
- **Programs:** 64-bit Linux programs, and 32-bit ones inside a 64-bit system.
- **Devices:** disks (raw or qcow2 image files), CD-ROMs, IPv4 networking with port forwarding, a serial console,
  a random-number device, a resizable display, keyboard and mouse input, and stereo audio playback.
- **3D graphics:** Linux programs can draw on the Mac's GPU. This is new and off by default
  ([3D graphics](docs/guide/graphics.md)). Programs in Windows 10 and 64-bit Windows 7 that use Direct3D can too, on macOS 26 or
  later, as an experiment and only with a Windows and programs you trust ([3D graphics in Windows](docs/guide/windows-3d.md)).
- **Windows, as an experiment:** Windows 10 and 64-bit Windows 7 start from a disk they are installed on
  ([Windows guests](docs/guide/uefi-and-installers.md#windows)). Windows 10 was also installed from its disc, once, from start to
  finish; the Windows 7 installer reaches its first screen. Windows Vista and Windows 11 have not been tried.

Not yet supported: 32-bit operating systems, Secure Boot, IPv6, USB, shared folders and
AVX-512 instructions. Some old 32-bit programs that use extra-precise floating-point maths get
slightly less precise results than on a PC ([floating point](docs/guide/floating-point.md)).

## Requirements

- An Apple Silicon Mac with macOS 15 or later. natemu should work on any of them (M1 to M4); it is tested on M2, M3
  and M4 with macOS 26. If the Mac lacks a hardware feature natemu needs, natemu says so at startup and stops.
- Xcode Command Line Tools: `xcode-select --install`
- [rustup](https://rustup.rs), the Rust installer. It fetches the Rust version the repository asks for, with
  everything the build needs, by itself.
- From [Homebrew](https://brew.sh): `brew install cmake ninja pkg-config libslirp e2fsprogs uv` (`e2fsprogs` reads the
  Debian disk image; `uv` runs the guided setup UI).
- Python 3 and git.
- Optional, for booting UEFI / ISO installers when you do not have an OVMF firmware file: `brew install qemu`.
- Optional, for 3D graphics on macOS 26 or later: Python 3.11 or later and Apple's `container`, which runs one step of
  the build in Linux: `brew install container`, then `container system start`.
- Optional, for Windows guests: `virtio-win.iso`, the disc with the drivers for natemu's network card. For 3D graphics in Windows there is
  more to download, which depends on your choices: `tools/workspace check` names each file, with a link.

`tools/workspace check` lists what your Mac has and what is missing, with the command or the link that gets it. It lists what 3D
graphics and Windows need once your workspace has them on. It installs nothing.

### Testing requirements

If you plan to run the test suite (`tools/natemu-test`, [testing guide](docs/dev/testing.md)), you also need:

- Python 3.11 or later.
- From Homebrew: `brew install glib pixman zstd nasm e2fsprogs acpica dtc` (`libslirp`, `pkg-config`, `cmake`, and `ninja` above are
  also used).
- Apple's `container` (`brew install container`, started with `container system start`) for tests that build Linux inputs
  or seed reference answers.

`tools/workspace check --tests` checks these too. Before a test run starts anything,
`tools/natemu-test` also lists every tool that is missing and how to install it.

## Setup and first boot

Clone the repository and create a workspace, the folder that holds the built natemu and your virtual machines (VMs):

```sh
git clone https://github.com/ArArgon/natemu.git ~/natemu
cd ~/natemu
tools/workspace init
```

`init` asks where the workspace goes (default `~/natemu-workspace`) and whether you want
[3D graphics](docs/guide/graphics.md) and Windows guests, shows what is missing on your Mac, builds `natemu`, `natemu-viewer`,
the in-VM runtime, and the `fexc` translator, and signs `natemu` for Apple's hypervisor. Once built, the workspace is
self-contained and does not depend on the source checkout:

```text
~/natemu-workspace/
  workspace.toml       # your settings, and which natemu is installed
  bin/                 # natemu, natemu-viewer, natemu-run
  lib/                 # fexc, natemu-runtime and, with 3D, renderer (natemu-run passes them to natemu);
                       # windows/ has the disc with the 3D driver for Windows
  resources/           # shared base images and UEFI firmware files; supplied/ has copies of the files you gave
  vms/<name>/vm.toml   # one self-contained folder per VM
```

To answer no questions and build into a folder directly, without 3D graphics: `tools/workspace init ~/natemu-workspace --no-guide`.

Then create a VM. `tools/workspace vm` first asks what kind: a system installed from an ISO, a disk you already have, or a
Debian 13 cloud image. Then a window lists the VM's devices on the left and the settings of the chosen one on the right.
For a first try choose the Debian 13 cloud image, change nothing and choose "Save and start":

```sh
tools/workspace vm
```

Later, `~/natemu-workspace/bin/natemu-run debian` starts it again.

You see Linux's start-up
messages, then Debian's first-boot setup wizard on the console (language, time zone, keyboard, root password). The
first boot takes longer than later ones, because natemu translates code it meets for the first time and keeps the
result for later boots. `poweroff` in the guest ends natemu; to stop it at any time, press Ctrl-A, then x (Ctrl-C goes
to the guest).

To log in over SSH from the Mac: Debian does not let root log in over SSH with a password, so in the guest run
`apt install openssh-server` and `adduser NAME`, then on the Mac `ssh -p 2222 NAME@127.0.0.1`.

To change one setting for a single run, pass `--set`, for example `natemu-run debian --set machine.ram=8G`.
`natemu --help` lists the command-line options. natemu reads no environment variables: everything is in the file or on
the command line.

## Updating, settings and more VMs

The tool remembers your workspace. Update your checkout and build everything into it in one step:

```sh
cd ~/natemu
tools/workspace update             # pulls current branch and rebuilds incrementally
tools/workspace update --rev REV   # checks out a branch, tag, or commit and rebuilds
tools/workspace build              # rebuilds your local edits incrementally
```

Change your answers later, or see them:

```sh
tools/workspace config                          # asks the questions again, then offers to build
tools/workspace config graphics.enabled=true    # changes one setting
tools/workspace config --show                   # prints them all, with what each is for
```

Some answers need files that you download, such as Windows drivers. The page has a field for each, or set it with
`tools/workspace config files.virtio_iso=/path/to/virtio-win.iso`. Give each file as you downloaded it. The tool checks it and copies it into
the workspace, in `resources/supplied`, before it builds anything; it then tells you that you can delete the download. You can leave a file
for later: the tool then builds everything else and says what it left out. Emptying a field makes the tool forget the file; the copy stays
until you delete it, because a VM may still use it.

`tools/workspace path` prints the remembered workspace and `tools/workspace path DIR` switches to another one you have. To use
another one for a single command, add `--path DIR`. `tools/workspace --help` lists every command. (Until December 2026 the tool was called
`tools/natemu-setup`; the old name still works.)

`tools/workspace vm` also changes a VM you have: choose it from the list. It writes only what you changed into the VM's
`vm.toml`; comments and everything else in the file stay. To create VMs without the window:

```sh
tools/workspace vm debian [NAME] [--disk-size 16G] [--disk-bus virtio|mmio|sata] [--disk-format raw|qcow2] [--display none|virtio-gpu|bochs]
tools/workspace vm iso NAME --iso /path/to/installer.iso [--os linux|windows|windows7] [--driver-iso /path/to/drivers.iso] [--disk-bus virtio|sata] [--disk-format qcow2|raw] [--disk-size 20G]
tools/workspace vm disk NAME --disk /path/to/disk.qcow2 [--os linux|windows|windows7] [--disk-mode use|overlay|copy] [--compress zstd|zlib] [--disk-bus virtio|sata]
tools/workspace vm template [NAME]
```

The window has every setting. The commands let you pick storage buses (`virtio`, `mmio` on Linux kernel
boots, or `sata`), disk formats (`qcow2` or `raw`, plus throwaway `--snapshot`), installer CD-ROMs and a second driver
ISO, display (`virtio-gpu`, `bochs`, or headless `none`), [3D graphics](docs/guide/graphics.md) for Linux guests (`--3d`), optional viewer/control socket (`--viewer` / `--no-viewer`),
[tablet](docs/guide/configuration.md#a-tablet), [HD Audio](docs/guide/configuration.md#sound), port forwards, and
floating-point mode.

`natemu-run` opens `natemu-viewer` when the VM configuration enables a display and sets a control socket.
Use `--no-viewer` to keep it headless and `natemu-run --list` to list your VMs.

## Where to go next

- [Running a VM](docs/guide/running.md): what natemu prints, how a run ends, what to do when the guest seems stuck,
  reaching the guest from the Mac, a bigger disk, and the translation cache.
- [Configuration](docs/guide/configuration.md): every setting of the launch file: several disks, read-only and
  throwaway disks, networking and port forwarding, a second console, the screen.
- [UEFI and installers](docs/guide/uefi-and-installers.md): boot a disk the way a PC does, through its own boot menu,
  and install Debian or Fedora from an ISO. This needs UEFI firmware (OVMF), which natemu does not include;
  `brew install qemu` provides one that works, and the page says how to use it.
- [The viewer](docs/guide/viewer.md): `natemu-viewer` (built with natemu above) shows the guest's screen in a window
  on the Mac.
- [3D graphics](docs/guide/graphics.md): let programs in a Linux guest draw on the Mac's GPU, and which ones can.
- [The control API](docs/guide/control-api.md): let other programs on the Mac take screenshots of the guest, type into
  it or stop it.
- [Performance](docs/guide/performance.md): what speed to expect, and one guest setting that matters for speed on
  some Macs.
- [Floating point](docs/guide/floating-point.md): the fast and accurate modes, and the differences on M1 and M2.
- [A small RAM-only system](tools/play/README.md): a minimal Debian that boots in seconds without a disk (building it
  needs an x86-64 Linux machine).

Working on natemu: [testing](docs/dev/testing.md) and the [documentation map](docs/README.md).
