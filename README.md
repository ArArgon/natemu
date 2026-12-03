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

Not yet supported: Windows, 32-bit operating systems, Secure Boot, IPv6, sound, USB, shared folders and 3D graphics
acceleration. On the CPU side natemu offers no AVX-512, and the old x87 floating-point unit calculates with 64 bits
instead of 80, so a 32-bit program's `long double` is less precise than on a real PC
([floating point](docs/guide/floating-point.md)).

## Requirements

- An Apple Silicon Mac (M1, M2, M3 or M4) with macOS 15 or later. natemu is tested mostly on M4, also on M2 and M3,
  all with macOS 26. If the Mac lacks a hardware feature natemu needs, it says so at startup and stops.
- Xcode Command Line Tools: `xcode-select --install`
- [rustup](https://rustup.rs), the Rust installer. It fetches the Rust version the repository asks for by itself.
- From [Homebrew](https://brew.sh): `brew install cmake ninja pkg-config libslirp e2fsprogs`
- Python 3 and git.

## Build

```sh
git clone https://github.com/ArArgon/natemu.git
cd natemu
git submodule update --init
python3 -B tools/check_setup.py      # optional: checks the tools above; installs nothing
```

Build natemu, then give it permission to use the Mac's virtualization (repeat the `codesign` line after every
rebuild):

```sh
cargo build --release
cargo build --release -p natemu-runtime --target aarch64-unknown-none
codesign --force --sign - --entitlements crates/host/entitlements.plist target/release/natemu
```

natemu also needs `fexc`, the compiler that translates x86 code. Build it once into a new folder (about 30 seconds):

```sh
tools/fexc/build.sh ~/natemu-fexc
```

## First boot: the Debian cloud image

Download Debian's ready-made disk image into a folder next to the compiler, and copy its Linux kernel out of it
(`tools/boot_files.py` does that and prints the setting that tells the kernel where its disk is):

```sh
mkdir ~/natemu-vm && cd ~/natemu-vm
IMG=debian-13-nocloud-amd64-20260914-2601
curl -fLO https://cloud.debian.org/images/cloud/trixie/20260914-2601/$IMG.tar.xz
tar -xJf $IMG.tar.xz disk.raw
truncate -s 16G disk.raw                       # room to grow; the file only takes the space it uses
python3 ~/natemu/tools/boot_files.py disk.raw  # writes vmlinuz and initrd.img, prints root=PARTUUID=...
```

(Adjust `~/natemu` if you cloned natemu elsewhere.) A launch is described in a small text file. Save this as
`~/natemu-vm/debian.toml`, put the `root=PARTUUID=...` that `boot_files.py` printed in place of the first word of
`cmdline`, and choose a root password in place of `CHANGE-ME`:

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

Paths in the file are relative to the file's folder. Start it:

```sh
~/natemu/target/release/natemu --config debian.toml
```

You see Linux start, then a login prompt; log in as `root` with your password. The first boot takes a little longer,
because natemu translates the code it meets for the first time and keeps the result for later boots. `poweroff` in the
guest ends natemu, and **Ctrl-A x** stops it at any time (Ctrl-C goes to the guest).

After the first boot, delete the four `systemd.set_credential=...` options from `cmdline`: Debian reads them only at
its first boot, and any program in the guest can read the kernel command line. To use the extra disk space, run
`apt install cloud-guest-utils && growpart /dev/vda 1 && resize2fs /dev/vda1` once in the guest.

To change one setting for a single run, add `--set`, for example `--set machine.ram=8G`. `natemu --help` lists the
command-line options. natemu reads no environment variables: everything is in the file or on the command line.

## Where to go next

- [Running a VM](docs/guide/running.md): what natemu prints, how a run ends, what to do when the guest seems stuck,
  and reaching the guest from the Mac with port forwarding.
- [Configuration](docs/guide/configuration.md): every setting of the launch file: several disks, read-only and
  throwaway disks, networking and port forwarding, a second console, the screen.
- [UEFI and installers](docs/guide/uefi-and-installers.md): boot a disk the way a PC does, through its own boot menu,
  and install Debian or Fedora from an ISO. You supply the UEFI firmware (OVMF); natemu keeps its settings in a file
  between runs.
- [The viewer](docs/guide/viewer.md): `natemu-viewer` shows the guest's screen in a window on the Mac.
- [The control API](docs/guide/control-api.md): let other programs on the Mac take screenshots of the guest, type into
  it or stop it.
- [Performance](docs/guide/performance.md): what speed to expect, how natemu spares Linux its slow protection against
  the Meltdown CPU flaw, and what to do on a Mac where it cannot.
- [Floating point](docs/guide/floating-point.md): the fast and accurate modes, and the differences on M1 and M2.
- [A small RAM-only system](tools/play/README.md): a minimal Debian that boots in seconds without a disk (building it
  needs an x86-64 Linux machine).

Working on natemu: [testing](docs/dev/testing.md) and the [documentation map](docs/README.md).
