# natemu

natemu runs x86-64 Linux on an Apple Silicon Mac. It runs the guest system in a hardware virtual machine and
translates its x86 instructions to the Mac's ARM instructions as it goes, which makes it several times faster than
QEMU's software emulation: about 6 times faster on average across a set of 12 programs on an M4 Mac
([benchmarks](docs/dev/benchmarks.md)).

## Status

natemu is experimental. What works today:

- **Systems:** the Debian 13 cloud image runs with networking and a disk, and the Debian 13 and Fedora 45 installers
  install from their ISO files. The kernels of Debian 10 to 12, Ubuntu 20.04 to 26.04, Fedora 45 and Alpine 3.24 have
  also booted.
- **Programs:** 64-bit Linux programs, and 32-bit ones inside a 64-bit system.
- **Devices:** disks (raw or qcow2 image files, read-only disks and ISOs), IPv4 networking with port forwarding, a
  serial console, a random-number device, and a simple screen with keyboard and mouse that you watch in a window.

Not yet supported: Windows, 32-bit operating systems, Secure Boot, IPv6, sound, USB, shared folders, 3D graphics
acceleration and AVX-512 instructions. Some old 32-bit programs that use extra-precise floating-point maths get
slightly less precise results than on a PC ([floating point](docs/guide/floating-point.md)).

## Requirements

- An Apple Silicon Mac with macOS 15 or later. natemu should work on any of them (M1 to M4); it is tested on M2, M3
  and M4 with macOS 26. If the Mac lacks a hardware feature natemu needs, natemu says so at startup and stops.
- Xcode Command Line Tools: `xcode-select --install`
- [rustup](https://rustup.rs), the Rust installer. It fetches the Rust version the repository asks for, with
  everything the build needs, by itself.
- From [Homebrew](https://brew.sh): `brew install cmake ninja pkg-config libslirp e2fsprogs` (`e2fsprogs` reads the
  Debian disk image in the first boot below).
- Python 3 and git.

## Build

```sh
git clone https://github.com/ArArgon/natemu.git ~/natemu
cd ~/natemu
git submodule update --init
python3 -B tools/check_setup.py      # optional: checks the tools above; installs nothing
```

Build natemu. The second command builds the part of natemu that runs inside the virtual machine; the third gives
natemu permission to use the Mac's virtualization (repeat it after every rebuild):

```sh
cargo build --release
cargo build --release -p natemu-runtime --target aarch64-unknown-none
codesign --force --sign - --entitlements crates/host/entitlements.plist target/release/natemu
```

natemu also needs `fexc`, the compiler that translates x86 code. Build it once (about 30 seconds); the folder must not
exist yet, and the compiler ends up as `~/natemu-fexc/obj/fexc`:

```sh
tools/fexc/build.sh ~/natemu-fexc
```

## First boot: the Debian cloud image

Make a folder for the VM and run the rest of this section in it. Download Debian's ready-made disk image (about
300 MB; it unpacks to a disk image file of a few GB, `disk.raw`) and copy its Linux kernel out of it:

```sh
mkdir ~/natemu-vm && cd ~/natemu-vm
IMG=debian-13-nocloud-amd64-20260914-2601
curl -fLO https://cloud.debian.org/images/cloud/trixie/20260914-2601/$IMG.tar.xz
tar -xJf $IMG.tar.xz disk.raw
python3 ~/natemu/tools/boot_files.py disk.raw
```

Newer images work the same way: they are in the dated folders of <https://cloud.debian.org/images/cloud/trixie/>
(the `debian-13-nocloud-amd64-*.tar.xz` file). `boot_files.py` writes `vmlinuz` and `initrd.img` into this folder and
prints one line that tells the kernel where its disk is, such as `root=PARTUUID=6c3b9b5e-0e4e-4c51-8c2a-1f0e7d2a9b31`.

A launch is described in a small text file. Save this as `~/natemu-vm/debian.toml`, then edit `cmdline`: replace
`root=PARTUUID=PUT-YOURS-HERE` with the whole line `boot_files.py` printed, and `CHANGE-ME` with a root password.

```toml
[machine]
ram = "4G"
vcpus = 4

[serial]
stdin = true                 # this terminal is the guest's console

[engine]
fexc = "../natemu-fexc/obj/fexc"

[boot.kernel]
image = "vmlinuz"
initrd = "initrd.img"
cmdline = "root=PARTUUID=PUT-YOURS-HERE ro console=ttyS0 consoleblank=0 systemd.set_credential=firstboot.locale:C.UTF-8 systemd.set_credential=firstboot.timezone:UTC systemd.set_credential=firstboot.keymap:us systemd.set_credential=passwd.plaintext-password.root:CHANGE-ME"

[[disk]]
id = "root"
path = "disk.raw"

[[nic]]
id = "net0"
forward = ["2222:22"]        # the Mac's port 2222 reaches the guest's port 22

[[rng]]
id = "rng0"
```

Paths in the file are relative to the file's folder, so `../natemu-fexc` is `~/natemu-fexc`. The four
`systemd.set_credential` options answer Debian's first-boot questions (language, time zone, keyboard) and set root's
password. Start the VM:

```sh
~/natemu/target/release/natemu --config debian.toml
```

You see Linux's start-up messages, then a line ending in `login:`; the first boot takes longer than later ones,
because natemu translates the code it meets for the first time and keeps the result for later boots. Log in as `root`
with your password. `poweroff` in the guest ends natemu; to stop it at any time, press Ctrl-A, then x (Ctrl-C goes to
the guest).

After the first boot, delete the four `systemd.set_credential=...` options from `cmdline`. Debian reads them only at
its first boot, so the password stays; deleting them keeps it out of the kernel command line, which any program in
the guest can read.

To log in over SSH from the Mac: Debian does not let root log in over SSH with a password, so in the guest run
`apt install openssh-server` and `adduser NAME`, then on the Mac `ssh -p 2222 NAME@127.0.0.1`.

To change one setting for a single run, add `--set`, for example `--set machine.ram=8G`. `natemu --help` lists the
command-line options. natemu reads no environment variables: everything is in the file or on the command line.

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
- [The control API](docs/guide/control-api.md): let other programs on the Mac take screenshots of the guest, type into
  it or stop it.
- [Performance](docs/guide/performance.md): what speed to expect, and one guest setting that matters for speed on
  some Macs.
- [Floating point](docs/guide/floating-point.md): the fast and accurate modes, and the differences on M1 and M2.
- [A small RAM-only system](tools/play/README.md): a minimal Debian that boots in seconds without a disk (building it
  needs an x86-64 Linux machine).

Working on natemu: [testing](docs/dev/testing.md) and the [documentation map](docs/README.md).
