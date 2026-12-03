# Configuring a natemu launch

A launch can be described in a TOML file and started with `natemu --config FILE`. The file holds the
same settings as the command-line flags, plus a device list (several disks, read-only disks) that
the flags cannot express. Flags still work alone, exactly as before.

Settings are layered, lowest first: built-in defaults, the file, the deprecated environment
variables, the flags, then `--set KEY=VALUE`. A later layer overrides an earlier one. Paths in the
file are relative to the file's folder; paths in flags and `--set` are relative to the working
directory. `--fexc` is only required when the file does not give `[engine] fexc`, and `--kernel` only when
the file gives no `[boot.kernel] image` and the boot is not through UEFI (`--uefi` or `[boot.uefi]`) or a firmware
image (`--firmware` or `[boot.firmware]`).

## An annotated example

This is `crates/cli/tests/example.toml`, which the tests parse, so it stays valid.

```toml
# debian.toml: a direct-boot Debian launch. Relative paths mean this file's folder.

[machine]                    # what the guest sees
ram = "4G"                   # bytes, 0x hex, or a K/M/G suffix
vcpus = 2
transport = { disk = "pci", nic = "pci", rng = "pci" }   # "mmio" or "pci"

[serial]                     # COM1's host end
output = "serial.log"        # a file; the word "stdout" means standard output
stdin = false                # true: the terminal is the console (Ctrl-A x quits)

[engine]                     # how natemu runs the guest
fexc = "../build/fexc"
fp = "fast"                  # or "accurate"
compile_cache = "off"        # a folder or "off"; left out, the user cache folder
compile_cache_mb = 512
speculation_barriers = false

[boot.kernel]
image = "vmlinuz-6.12.107"
initrd = "initrd.img-6.12.107"
cmdline = "console=ttyS0 root=/dev/vda1 ro"

[[disk]]                     # the guest sees disks in this order: /dev/vda, /dev/vdb, ...
id = "root"
path = "runs/r1/root.qcow2"  # a qcow2 overlay, created at the first launch when missing (runs/r1 must exist)
backing = "debian13.raw"     # its base: opened read-only, never written

[[disk]]
id = "data"
path = "data.raw"

[[disk]]
id = "tools"
path = "tools.iso"
readonly = true              # an ISO, or any image the guest must not change

[[disk]]
id = "scratch"
path = "clean.raw"
snapshot = true              # the guest may write; every change is thrown away when the VM exits

[[nic]]                      # user-mode NAT (slirp)
id = "net0"
forward = ["tcp:2222:22", "8080:80"]   # host 127.0.0.1 port : guest port
host_loopback = false

[[rng]]
id = "rng0"

[debug]                      # experiment switches; the defaults are right for normal use
pool = true
check_reuse = false
page_currency = "on"         # on, off or check
writable_on_read = true
perf_log = "perf.log"
inspect = true               # SIGINFO (Ctrl-T) prints each vCPU's state; the run goes on
watchdog = 60                # seconds; a guest hang ends the run with the vCPU's report
```

## Sections and defaults

Every table rejects unknown keys, so a misspelled key is an error, not silently ignored.

| Section | Key | Default | Meaning |
| --- | --- | --- | --- |
| `[machine]` | `ram` | `2G` | Guest RAM: a size string (as `--ram`) or an integer of bytes |
| | `vcpus` | `1` | Processors |
| | `transport` | all `pci` with a file or in a UEFI boot | `disk`, `nic`, `rng`, `console`, each `"mmio"` or `"pci"` |
| | `pvpanic` | `true` | The pvpanic device (ACPI `QEMU0001`, port 505H): a guest kernel panic ends the run (`natemu: Power(4)`, exit status 2) |
| | `smbios` | `true` | SMBIOS 3.0 tables naming the machine `natemu` (what `dmidecode` and `/sys/class/dmi/id` show), the entry point at F0000H; a firmware boot or a Multiboot kernel ignores it |
| | `ps2` | `true` | An 8042 controller with a PS/2 keyboard and mouse (no host input reaches them yet); `false` leaves port 64H a reset-only register |
| | `mailbox` | `true` | The ACPI wakeup mailbox in the MADT: the other processors wait on it and the OS starts each by writing it, with no 16-bit code; `false` leaves it out, and each processor waits for INIT and a start-up IPI, as on a PC (Linux 5.19 and earlier ignore the mailbox and do that anyway) |
| | `on_reset` | `"restart"` in a UEFI boot, `"exit"` otherwise | What a guest reset does: `"restart"` starts the machine again, `"exit"` ends natemu with status 2 ([below](#when-the-guest-resets)) |
| | `shadow_pool_pages` | `16384` | The most 4 KiB page-table pages each processor may use to map the guest's memory ([below](#page-tables-for-guest-memory)) |
| | `shared_code_mib` | an eighth of the guest's RAM, less on a Mac with little memory to spare | Room set aside for translated code all processors will share, in MiB, rounded up to whole 126 MiB parts (at most 16); nothing uses it yet ([below](#shared-code)) |
| `[serial]` | `output` | standard output | A file path, or the word `stdout` |
| | `stdin` | `false` | Feed standard input to COM1 |
| `[engine]` | `fexc` | none (required) | The fexc compiler |
| | `runtime` | the resident built beside the binary | The resident runtime ELF |
| | `fp` | `"fast"` | `"fast"` or `"accurate"` |
| | `compile_cache` | the user cache folder | A folder, or `"off"` |
| | `compile_cache_mb` | the guest's RAM, at most a tenth of the cache folder's free disk space, at least 1024 | Cache cap in MiB: when a run starts above 3/4 of it, other fexc builds' code goes first, then the code no run has used for longest ([why these numbers](../restructure/disk-cache-cap-plan.md)) |
| | `speculation_barriers` | on where the host has FEAT_SB and FEAT_CSV3, else off | Page-walk speculation barriers: with FEAT_CSV3 natemu reports the CPU not affected by Meltdown, so Linux skips PTI. `true` needs FEAT_SB (refused without it) |
| `[boot.kernel]` | `image` | none (required) | The Linux bzImage |
| | `initrd`, `cmdline` | none, empty | Initramfs and kernel command line |
| `[boot.uefi]` | `image` | none | UEFI firmware (OVMF) in one file, `OVMF.fd` (`--uefi FILE`; [below](#booting-through-uefi)) |
| | `code`, `vars` | none | The same firmware as its two files, `OVMF_CODE.fd` and `OVMF_VARS.fd` (`--uefi CODE,VARS`); give `image`, or these two |
| | `nvram` | none | The VM's variables file, which natemu creates on first use and saves whenever it stops the machine ([below](#booting-through-uefi)); none: the variables live in memory only |
| `[boot.firmware]` | `image` | none (required) | A firmware image to boot instead of a kernel (`--firmware FILE`; see below) |
| | `start` | `"reset"` | `"reset"` or `"flat32"`: where the first processor starts (see below) |
| `[[disk]]` | `id`, `path` | required | A disk image |
| | `readonly` | `false` | The guest cannot write it |
| | `backing` | none | The base image of a qcow2 overlay at `path` (see below) |
| | `snapshot` | `false` | The guest's writes are thrown away when the VM exits; `path` is never changed (see below) |
| `[[nic]]` | `id` | required | User-mode NAT network device |
| | `forward` | none | List of `[tcp\|udp:]HOST_PORT:GUEST_PORT` strings |
| | `host_loopback` | `false` | The guest may reach the Mac's `127.0.0.1` via `10.0.2.2` |
| `[[rng]]` | `id` | required | Entropy device |
| `[[console]]` | `id` | required | A second console for the guest (see below) |
| | `output` | none | A file: what the guest writes to the console is added to its end (created when missing) |
| | `socket` | none | A Unix socket natemu listens on: a program that connects talks to the guest's console (see below) |
| `[control]` | `socket` | none | A Unix socket natemu listens on for programs that drive the VM: keyboard and mouse input, quit, status ([the control API](../control-api.md)) |
| `[display]` | `device` | `"none"` | `"bochs"` gives the guest a display (see below) |
| | `vram_mib` | `32` | The display's video memory in MiB: 4, 8, 16, 32 or 64 |
| | `width`, `height` | `1024`, `768` | The picture size the display tells the guest it prefers |
| `[debug]` | `pool` | `true` | Shared template pool |
| | `check_reuse` | `false` | Verify every reused block (a mismatch stops the run) |
| | `page_currency` | `"on"` | `on`, `off` or `check` |
| | `writable_on_read` | `true` | Map a page writable on a demand read of a dirty entry |
| | `fault_around` | `"16"` | A string. At a shadow miss, also map the neighbouring pages (a window of this many pages) that the guest's page table already maps as accessed: `off`, 8, 16, 32, 64 or 512 (`NATEMU_FAULT_AROUND` overrides it; [the fault-around plan](../restructure/fault-around-plan.md)) |
| | `inline_gather` | `true` | Run the AVX2 gathers inside translated code; `false` keeps every gather in natemu's resident, element by element, as a single-instruction step does (`NATEMU_INLINE_GATHER=on\|off` overrides it; [the gather plan](../restructure/gather-fast-path-plan.md)) |
| | `perf_log` | none | Write the timing log to a file |
| | `debugcon` | none | Debugging aid: a debug console at I/O port 402H, as QEMU's `isa-debugcon`; every byte the guest writes there is appended to this file (OVMF's DEBUG builds write their log there). Each byte is a trip out of the guest, so leave it off when timing |
| | `inspect` | `true` | SIGINFO (Ctrl-T in a terminal, `kill -INFO`) prints every vCPU's state and the run goes on |
| | `watchdog` | `60` | Seconds a vCPU may run guest code without a host exit before the run ends with its report; a vCPU waiting that long in the host (outside a compile) is reported once and the run goes on |
| | `pci_testdev` | `false` | Test option: a PCI test device for guest test programs (see below) |
| | `mapped_testdev` | `false` | Test option: a PCI test device whose memory the guest reads and writes directly (see below) |
| | `profile` | none | Measurement: sample where every vCPU is into `NAME.samples` and `NAME.objects` (`--profile NAME`; needs a resident built with its `profile` feature, [the sampler plan](../restructure/el0-sampler-plan.md)); SIGUSR1 turns sampling off and on |
| | `profile_us` | `250` | The sampler's interval in microseconds (`--profile-us`) |
| | `profile_start` | `"run"` | `run`: sample from the start; `guest`: from the guest's first start through port F8H (`--profile-start`) |
| | `profile_objects` | `true` | Write every answer served to `NAME.objects`; `false`: its header only, to measure what writing it costs (`--profile-objects`) |

The `[debug]` keys are experiment and measurement switches; leave them alone for normal use.

`pci_testdev = true` is a test option, for programs that test how a guest handles PCI devices (such as
kvm-unit-tests' `pci-testdev` test). It adds QEMU's PCI test device (`pci-testdev`, vendor 1B36H, device 0005H) as
two functions, 0 and 1, of the lowest PCI slot no other device uses. Each has a memory and an I/O region with a small
table of tests; function 1 also has a 64 KiB memory region in which every 4-byte word reads as its own offset. The
guest gets a PCI bus for it even when every other device is on `mmio`, and the bus then also passes the I/O ports
C000H-FFFFH to its devices. The launch fails when all 31 slots are taken. The register layout is described in
`crates/host/src/pci/testdev.rs`.

`mapped_testdev = true` is a test option too. It adds natemu's own test device (vendor 1B36H, device 0005H, subsystem
0100H) as function 0 of the lowest PCI slot still free. Its first memory region, 2 MiB, is memory held by natemu that
the guest reads and writes at full speed, wherever the guest places it; its second, 4 KiB, has two registers: one reads
the sum of the first region's contents and one fills it with a pattern. When it is on, natemu prints one more line to
standard error before the stop line, `natemu: mapped {...}`, with how often the guest moved the region and how the
processors followed. The register layout is described in `crates/host/src/pci/mapped_testdev.rs`.

`[boot]` must name exactly one boot method: `[boot.kernel]`, `[boot.uefi]` or `[boot.firmware]`.

### Booting through UEFI

`[boot.uefi]` (or `--uefi`) starts UEFI firmware instead of a Linux kernel. The firmware looks at the disks, finds a
bootloader on one and starts it, as a PC does, so a disk image boots the way its distribution made it boot: through
its own bootloader, with its own kernel and command line. natemu loads no kernel, initrd or command line in this mode
(a launch that gives one is refused).

```toml
[machine]
ram = "2G"

[engine]
fexc = "build/fexc"

[boot.uefi]
image = "OVMF.fd"                 # or: code = "OVMF_CODE.fd" and vars = "OVMF_VARS.fd"
nvram = "debian.nvram"            # the VM's variables, kept from one start to the next (optional)

[[disk]]
id = "root"
path = "debian.raw"
```

The same from the command line: `natemu --fexc build/fexc --uefi OVMF.fd --disk debian.raw`, or
`--uefi OVMF_CODE.fd,OVMF_VARS.fd` for the two files (a path with a comma in it needs the file).

**The firmware image.** The firmware is OVMF, the UEFI firmware the edk2 project builds for virtual machines. natemu
does not include an image and downloads none: `image` is a file you give. OVMF builds come as one file, `OVMF.fd`,
or as two, the code (`OVMF_CODE.fd`) and the variables' initial contents (`OVMF_VARS.fd`); natemu takes either. The
two files together are the one file: natemu puts the variables below the code, which is where `OVMF.fd` has them.
natemu tells what each file is from its first bytes and refuses a file of another kind, a variables file or a code
file given alone as `image`, the two files given the other way round, and a whole `OVMF.fd` given as `code` or as
`vars`. The image is at most 16 MiB; a larger file is refused by its size, without being read.

**The image natemu is tested with** is edk2's `OvmfPkgX64` platform at the tag `edk2-stable202608`, a debug build
with one setting changed: `PcdFSBClock=24000000`. OVMF assumes the timer in each processor counts a billion times a
second, as QEMU's does; natemu's counts 24 million times a second, and this setting tells the firmware so. On a Linux
x86-64 machine with gcc, nasm, iasl, uuid-dev and python3:

```sh
git clone --branch edk2-stable202608 --recurse-submodules https://github.com/tianocore/edk2
cd edk2 && make -C BaseTools && . ./edksetup.sh
build -a X64 -t GCC -b DEBUG -p OvmfPkg/OvmfPkgX64.dsc --pcd gEfiMdePkgTokenSpaceGuid.PcdFSBClock=24000000
# the image: Build/OvmfX64/DEBUG_GCC/FV/OVMF.fd (and OVMF_CODE.fd, OVMF_VARS.fd beside it)
```

natemu's tests build exactly this from pinned sources in a container (`tools/boot/ovmf/container.sh`, with
`tools/boot/ovmf-24mhz/container.sh` adding the setting). On a Mac set up for the tests ([testing.md](../dev/testing.md)),
`tools/natemu-test prepare tests/boot -k fw-shell-natemu` builds it into the tests' cache, in a folder named by a
hash; this prints the folder's `provenance.json`, and `OVMF.fd` is beside it:

```sh
grep -l '"name": "ovmf-24mhz"' ~/Library/Caches/natemu/testkit/derived/*/provenance.json
```

**Other OVMF builds.** An `OvmfPkgX64` build without the setting boots too (tests: the stock build as two files,
and the pair QEMU 11.1.2 installs, `edk2-x86_64-code.fd` with `edk2-i386-vars.fd`), with one difference: everything
the firmware times with its timer events takes about 42 times as long (a wait for a key that should take 2 seconds
takes over a minute); waits the firmware counts another way, such as the EFI shell's start-up countdown, are right.
Not supported:

- An image built to need System Management Mode, which Secure Boot builds are (`OVMF_CODE.secboot.fd`,
  `OVMF_CODE_4M.ms.fd`, QEMU's `edk2-x86_64-secure-code.fd`). natemu's machine has no System Management Mode and no
  Secure Boot. natemu cannot tell such an image from its file (the parts that differ are compressed inside it), so it
  is not refused: it stops early in its start-up and loops there, with nothing on the screen or COM1, and after a
  minute natemu ends the run with its report of a stuck guest (`natemu: Watchdog ...`, exit status 2). With
  `debug.debugcon` set, the log of such a build ends with `no TSEG (SMRAM) on host bridge ... only ... (Q35) is
  supported` (seen with QEMU 11.1.2's `edk2-x86_64-secure-code.fd` on an M2 Max; an experiment, not a test case).
- Builds for another machine than QEMU's `pc` (i440FX) or for 32-bit processors: `OvmfPkgIa32`, the `microvm` and
  cloud-hypervisor builds, and firmware for other architectures.

**Variables.** UEFI firmware keeps settings (the boot order, boot entries an installer adds, `BootNext`) in variables.
The image is read-only to the guest, so OVMF keeps them in the guest's memory, starting from the image's own (its
variables region, the first 528 KiB of a 4 MiB `OVMF.fd`, or the whole `OVMF_VARS.fd`) at every start of the machine.
`nvram` keeps them for the VM in a file of its own:

- The first launch that names the file creates it from the image's variables (the same bytes as `OVMF_VARS.fd`). From
  then on the firmware starts with the file's contents instead of the image's. `image`, `code` and `vars` are only
  read, never written; naming one of them as `nvram` is refused.
- natemu saves the variables to the file whenever it stops the machine: when the guest powers it off, when the guest
  resets it (before the machine starts again, so the next start sees them), when the guest's kernel panics (what it
  stored before; Linux reports the panic to the pvpanic device before it writes any crash record, so a record that
  efi-pstore would write after it is not saved), and when natemu ends the run itself
  (`quit` on the control socket, Ctrl-A x, Ctrl-C or SIGTERM once, a stuck guest, an instruction natemu cannot run, a
  host error). It finds OVMF's variable store in the guest's memory by its headers and writes a new file beside the
  old one (with the old one's permissions), then puts it in its place, so the file is always one whole store. It
  prints `natemu: UEFI variables saved to FILE` (or `unchanged in FILE`). It saves only a whole, settled store: if
  the guest's memory holds none (the firmware stopped before it had one, for example while it was still copying the
  file's contents in, or the image is not OVMF), a store in the middle of being rewritten, or more than one, it says
  so in one line and leaves the file as it was. If the file cannot be written (a full disk, a folder made read-only),
  natemu says so and ends with status 1, even after a guest's power-off, and does not start the machine again.
- A symbolic link as `nvram` is followed once, at the start: natemu saves into the file it points to.
- Nothing is saved while the machine runs. If natemu is killed outright (`kill -9`, a second Ctrl-C, the Mac losing
  power), the changes since the machine last started are lost, and the file has what the last stop saved.
- A file is one VM's: natemu holds a lock on it while it runs, and a second natemu given the same file is refused
  (`... is in use by another natemu`). A file made for another OVMF build (whose variables region has another size)
  is refused too; delete it to start again from the image's variables. A new file on a disk that has booted before can
still bring back older variables: OVMF writes them to an `NvVars` file on the disk's EFI system partition at each boot
and reads that file into a variable store it has just made from the image's (below).

The file holds the firmware's whole variable store: OVMF's own settings, the boot entries and anything the operating
system stored (`efibootmgr`, `systemctl reboot --firmware-setup`, `BootNext`). With `--uefi` on the command line, give
it with `--set boot.uefi.nvram=FILE`.

Without `nvram` the variables live in memory only, and natemu starts every start of the machine, a restart after a
guest reset included, from the image's:

- A variable the operating system sets is lost at the next reset, before the restart it was meant for, and at natemu's
  exit. This differs from QEMU with `-bios`, where memory and with it OVMF's variables survive a guest reset (not a
  power-off).
- A variable set while the firmware itself runs (its setup screens, the EFI shell) can come back: OVMF writes
  those to a file named `NvVars` on a disk's EFI system partition when it can write there, and reads the file at
  its next start (edk2's `PlatformBootManagerLib`; natemu has no test of it).

Either way, without the file the firmware boots a disk by its standard loader, `\EFI\BOOT\BOOTX64.EFI` on the disk's EFI system
partition (the Debian cloud image has one).

**What the firmware sees.** The disks, the network device, the entropy device and the consoles, on PCI only (OVMF
does not look for virtio-mmio devices; a UEFI boot's transport default is `pci`, and a device put on `mmio` is
refused, the message naming `machine.transport = "pci"`); COM1; the PS/2 keyboard and the pvpanic device
(`machine.ps2`, `machine.pvpanic`); natemu's SMBIOS tables (`machine.smbios`), which the firmware passes on with its
own BIOS entry; the display when `[display] device = "bochs"` is set; and the debug console and the test functions of
`[debug]`. `machine.mailbox` does nothing here: the firmware starts the other processors itself. On the PCI bus the
network device is in slot 2, the entropy device in slot 3 and the first disk in slot 4, and the firmware places the
devices' memory from C0000000H when the machine has more than 2 GiB of RAM below 4 GiB and from 80000000H
otherwise, up to FC000000H. The firmware writes its boot manager and the EFI shell on both the display and
COM1 and takes keys from the keyboard (through the [control API](../control-api.md)) and from COM1. A debug build
writes its log to the debug console (`debug.debugcon = "FILE"`).

**Resets.** A guest reset (the firmware's own while it starts, `reset` in the EFI shell, `reboot` in a guest, an
installer's last step) starts the machine again: see [When the guest resets](#when-the-guest-resets).

How natemu's machine is put together for the firmware is in
[docs/restructure/firmware-mode.md](../restructure/firmware-mode.md).

### When the guest resets

`machine.on_reset` says what natemu does when the guest resets the machine (through the ACPI reset register, the
keyboard controller's reset line or the reset control register at port CF9H):

- `"restart"`: natemu starts the machine again, in the same process: the memory empty, every device as at power-on,
  the firmware (or the kernel, initrd and command line) as natemu read them when it was launched, and the disks as
  the guest left them. It prints `natemu: the guest reset the machine: starting it again (N)` to standard error. COM1
  goes on in the same file or terminal, and the debug console's file is added to. A request to end natemu that
  arrives while the machine is resetting (`quit` on the control socket, Ctrl-A x, Ctrl-C) wins: natemu exits as it
  does for that request, and does not start the machine again. A client of the
  [control API](../control-api.md) gets `stopped` with the reason `reset` and its connection ends; the socket is there
  again, at the same path, for the next start. Network connections of the guest end, and the forwards are set up
  again. UEFI variables the guest stored are saved to the VM's variables file first, if it has one (`nvram`, above);
without one they are gone.
- `"exit"`: natemu ends with `natemu: Power(2)` and exit status 2, as QEMU does with `-no-reboot`.

The default is `"restart"` in a UEFI boot and `"exit"` in a kernel boot and in a `[boot.firmware]` boot. A kernel
boot has no bootloader to come back to, and scripts that boot a kernel use the guest's reset as the end of the run;
`on_reset = "restart"` there loads the same kernel, initrd and command line again.

Three things make a reset end the run even in a UEFI boot, with a line saying why: a snapshot disk (its changes
exist only for one run of the machine, so a restart would lose them without a word), a profile (`--profile`) and a
timing log (`--perf-log`), whose files one run writes. `on_reset = "restart"` together with one of them is refused at
launch. A reset that comes again and again (firmware that cannot start and resets) restarts again and again: end it
with Ctrl-C, or Ctrl-A x at the serial console.

### Booting a firmware image

`[boot.firmware]` (or `--firmware FILE`) boots a firmware image instead of a Linux kernel, the way a PC
starts: the image sits at the top of the first 4 GiB of the guest's address space (a 4 MiB image at
FFC00000H to FFFFFFFFH), read-only as a PC's flash ROM is (the guest's writes to it are ignored, except that a
few kinds of store in 64-bit code stop the run with `unsupported_mmio` instead: store pairs, pushes, stores
that cross a page, read-modify-write instructions such as `add [rom], eax`, and LOCK or XCHG), and the
first processor starts at its reset vector, the last 16 bytes, in the state a processor has right after
power-on: 16-bit real mode. `start = "flat32"` starts it at the same address in 32-bit protected mode with
flat segments, the start some firmware (OVMF's `Main32`) also takes. The other processors wait until the
firmware starts them. The image must be whole 4 KiB pages, at most 16 MiB. natemu loads nothing else: no
initrd, no command line, no ACPI tables, and no virtio devices (a launch with any of them is refused).
This is a development feature: natemu runs a firmware's 16- and 32-bit start-up code with its boot-time
interpreter, which does not yet run every instruction such code uses
([docs/restructure/firmware-mode.md](../restructure/firmware-mode.md)).

### Transport default

Virtio devices attach over PCI when a `--config` file is given or the boot is a UEFI boot, and over MMIO otherwise
(the old command lines). `machine.transport` or `--virtio-transport` overrides either; in a UEFI boot without a file,
a kind the command line does not name takes `pci` (`--virtio-transport disk=pci` names the disk only: in a kernel
boot the other kinds then take `mmio`, in a UEFI boot `pci`).

### Page tables for guest memory

natemu runs the guest's memory accesses through page tables of its own, one set per processor, built as the guest
touches its memory. Each processor may use up to 16,384 of these 4 KiB table pages (64 MiB). A page is taken only when
the guest touches memory that needs one, so most guests use a small part of that. The worst case is a guest that fills
every processor's tables: 64 MiB of host memory per processor, 256 MiB with four. When a processor's tables are full,
natemu empties all of them and builds them again as the guest goes on; that costs time, and the run's statistics count
it as `evictions`.

`shadow_pool_pages` lowers the limit, to any number of pages from 285 to 16384: to bound the host memory a guest can
take this way, or for tests that need the tables to fill (`--set machine.shadow_pool_pages=285`).

### Shared code

natemu is being changed so that all processors run one copy of the translated code instead of one each. The room for
that copy is reserved at start (address space only: a page costs memory once it is used) and nothing uses it yet. Its
size is an eighth of the guest's RAM in whole parts of 126 MiB, at least one part and at most 16, and at most a third of
what the Mac has left after the guest's RAM, 3 GiB for macOS and natemu's own caches; `shared_code_mib` sets it
instead (`--set machine.shared_code_mib=252` reserves two parts).

### A second console

`[[console]]` gives the guest a console besides COM1: a virtio console, which Linux calls `/dev/hvc0` (the
next one `/dev/hvc1`). It needs exactly one of `output` and `socket`. With `output = "console.log"`,
everything the guest writes to `/dev/hvc0` is added to the end of that file, and the guest reads
nothing from it. A guest that writes faster than the Mac takes the bytes waits for it, as it would at a
slow terminal; at power-off natemu waits up to 2 seconds for the last bytes to reach the file, then
drops what is left and says so on standard error. `machine.transport.console` chooses MMIO or PCI for
every console.

With `socket = "console.sock"`, natemu listens on that Unix socket (a path of at most 103 bytes) and
removes it when it exits; a socket an earlier run left behind is replaced. One program at a time can
connect, for example `nc -U console.sock` or `socat - UNIX-CONNECT:console.sock`: what it sends, the
guest reads from `/dev/hvc0`, and what the guest writes, it receives. A second connection while one is
open is closed at once. While nobody is connected, what the guest writes is dropped: the guest does not
wait, and natemu says at exit on standard error how many bytes it dropped. After the program
disconnects, the next one to connect gets the guest's later output. A connected program that stops
reading makes the guest wait, as a slow terminal does; at power-off natemu waits for it at most 2
seconds. A program that closes its sending half counts as disconnected and receives nothing after
that, so `echo cmd | socat - UNIX-CONNECT:console.sock` gets no reply: use an interactive client.

Unless the guest sets `/dev/hvc0` to raw mode (for example `stty -F /dev/hvc0 raw`), Linux's terminal
layer adds a carriage return before every line feed the guest writes, so the file or the connected
program receives CR LF line ends.

```toml
[[console]]
id = "log"
output = "guest-console.log"
```

### A display

`[display] device = "bochs"` gives the guest a display: the device QEMU calls `bochs-display` (vendor 1234H, device
1111H), which Linux's `bochs` driver runs. It is a PCI device, at the lowest PCI slot no other device uses (after the
`[debug]` test devices), so the guest gets a PCI bus for it even when every other device is on `mmio`; turning it on
moves no other device. The guest draws into the display's video memory directly, at full speed. `natemu-viewer` shows
the picture in a window and passes the keyboard and mouse to the guest ([the viewer](../viewer.md)); it and other
programs reach the display through the [control API](../control-api.md#snapshot) (`[control] socket`), which can also
take pictures of the screen (PNG) or map the video memory. The console stays on the serial port unless the kernel
command line also names the screen (`console=tty0`).

`vram_mib` is the size of the video memory: a power of two from 4 to 64. 64 is the most because natemu places
every PCI device's memory in one 256 MiB range, largest first, and a 128 MiB one would fill the part of that range
it lands in. `width` and `height` are the picture size the display reports as its preferred one (in its EDID, the
description a monitor gives its computer), with 800 x 600 and 640 x 480 as the other sizes it offers. Each must be
at least 64 and at most 4095, and very large sizes are refused (at 60 pictures a second they would need a faster
signal than an EDID can describe; 4095 x 2048 is accepted). natemu refuses video memory that cannot hold two pictures
of the preferred size (`vram_mib` MiB at least 2 x width x height x 4 bytes), because Linux offers only sizes that fit
twice. A graphical desktop needs more: a compositor (Weston, for example) keeps two buffers of its own besides the text
console's, each a little taller than the picture, so give it 32 for 1920 x 1080 and 64 for 2560 x 1600 (with 16 at
1920 x 1080 it fails to allocate its second buffer and the screen stays black). The default, 32, covers 1920 x 1080.
These limits are checked when natemu starts, even with `device = "none"`.

```toml
[display]
device = "bochs"
width = 1280
height = 800
```

### Serial: `stdout` as a keyword and as a file name

`[serial] output = "stdout"` (and `--set serial.output=stdout`) means standard output. The flag
`--serial stdout` is a file named `stdout` in the working directory, as it always was. To write
to standard output with the flag, leave `--serial` out.

### The device list and guest names

The guest names disks in list order: the first `[[disk]]` is `/dev/vda`, the second `/dev/vdb`, and so on.
Inserting a disk in the middle renumbers every later one, so a `root=` on the command line must
follow the list. Name devices by `id` only in the file and in `--set`; the guest never sees ids.

## Overriding with `--set`

`--set KEY=VALUE` is repeatable and wins over everything else. Keys are the table path:
`--set machine.ram=8G`, `--set engine.fp=accurate`, `--set boot.kernel.cmdline="console=ttyS0 root=/dev/vdb1"`.
A device is addressed by its id: `--set disk.root.path=other.raw`, `--set disk.tools.readonly=false`,
`--set nic.net0.forward=tcp:2222:22,8080:80` (a comma-separated list). `--set` can change a listed
device but cannot create one. Setting one key twice on the command line (by flag, `--set`, or
both) is an error. `--disk`, `--net` and `--rng` are refused when the file lists devices of that
kind. `--set machine.transport` takes both `nic=` and the old `net=`. `--set machine.pvpanic=false`,
`--set machine.smbios=false` and `--set machine.ps2=false` turn those devices off (the benchmarks run with all three off).

## Deprecated environment variables

Ten flags can still be set from the environment: `NATEMU_SERIAL_STDIN`, `NATEMU_SPECULATION_BARRIERS`,
`NATEMU_FP`, `NATEMU_PAGE_CURRENCY`, `NATEMU_WRITABLE_ON_READ`, `NATEMU_POOL`, `NATEMU_CHECK_REUSE`,
`NATEMU_COMPILE_CACHE`, `NATEMU_COMPILE_CACHE_MB` and `NATEMU_PERF_LOG`. They sit above the file and
below the flags. Each one used prints once to standard error, for example:

```
natemu: NATEMU_FP is deprecated; use [engine] fp or --set engine.fp=...
```

## Errors you can see

Every message is one line, starts with `natemu:`, and names the file (or `config` when there is
none) and the key. All of these are found before the VM starts, and the process exits 1.

| Message (shortened) | Meaning |
| --- | --- |
| `c.toml: bogus: unknown field 'bogus', expected one of ...` | A misspelled or unknown table |
| `c.toml: disk[0].fromat: unknown field 'fromat', expected one of ...` | A misspelled key; `disk[0]` is the first `[[disk]]` |
| `c.toml: string values must be quoted, expected literal string` | TOML syntax error (the text is the TOML parser's) |
| `c.toml: machine.ram: bad size 4X: bytes, 0x hex, or a K/M/G suffix` | `ram` is not a size |
| `c.toml: machine.transport.disk: bad transport "usb": mmio or pci` | Transport is not `mmio` or `pci` |
| `c.toml: [boot] needs exactly one boot method, [boot.kernel], [boot.firmware] or [boot.uefi]; found none` | `[boot]` without a method (also `found more`) |
| `c.toml: [boot.uefi] needs the firmware: image (...), or code and vars (...); or pass --uefi FILE[,VARS]` | The table names no firmware |
| `c.toml: boot.uefi: code needs vars, the firmware's variables file (OVMF_VARS.fd); ...` | Half of the pair (also `vars needs code`) |
| `c.toml: boot.uefi: image is the whole firmware in one file; give it, or code and vars, not both` | Both shapes at once |
| `boot.uefi: FILE is not UEFI firmware as OVMF builds it (it does not start with a firmware volume)` | The file is something else (a kernel, a disk image) |
| `boot.uefi: vars FILE is not a variables file (OVMF_VARS.fd); are code and vars the other way round?` | The pair is swapped, or `vars` names a code file |
| `boot.uefi: code FILE starts with the variables, so it is a variables file or a whole image (...)` | `code` names `OVMF_VARS.fd` or a whole `OVMF.fd` |
| `boot.uefi: vars FILE is a whole image, code and variables (which goes in image, alone)` | `vars` names a whole `OVMF.fd` |
| `boot.uefi: image FILE holds only the firmware's variables (OVMF_VARS.fd): give the code too, as code and vars` | `image` names half a firmware (also `only the firmware's code`) |
| `FILE is N bytes: a firmware image is at most 16 MiB (is it a disk image?)` | A firmware file (`[boot.uefi]` or `[boot.firmware]`) that is too large; nothing of it was read |
| `boot.uefi: nvram FILE is in use by another natemu (two VMs cannot share a variables file)` | Another natemu runs with this variables file |
| `boot.uefi: nvram FILE is not this firmware's variables (N bytes; this firmware's are M bytes ...)` | The file was made for another OVMF build, is damaged, or is not a variables file |
| `boot.uefi: nvram FILE is a symbolic link to T, which does not exist ...` | `nvram` is a link to nothing |
| `boot.uefi: nvram FILE is the firmware's own file ...` | `nvram` names the image or `OVMF_VARS.fd`, which natemu never writes |
| `c.toml: machine.on_reset: bad value "never": restart or exit` | `on_reset` is another word |
| `c.toml: machine.on_reset = "restart": disk "d" is a snapshot disk, whose changes a restart would throw away` | A restart was asked for with a snapshot disk (also with a profile or a timing log) |
| `c.toml: [boot.kernel] needs image (or pass --kernel FILE)` | The table has no kernel |
| `c.toml: no boot method: --kernel FILE or --uefi FILE, or [boot.kernel] or [boot.uefi] in a --config file (...)` | No kernel or firmware anywhere |
| `c.toml: two boot methods: give one of a kernel (...), UEFI firmware (...) and a firmware image (...)` | Two of a kernel, UEFI firmware and a firmware image given |
| `c.toml: [boot.firmware] needs image (or pass --firmware FILE)` | The table has no image |
| `c.toml: a UEFI boot takes no initrd or kernel command line` | The firmware's bootloader loads those itself (`a firmware boot ...` with `[boot.firmware]`) |
| `c.toml: a UEFI boot finds virtio devices on PCI only (...), and the disk is on mmio: set machine.transport = "pci" (...)` | A UEFI or firmware boot with a disk, nic, rng or console on `mmio`: OVMF only looks for them on PCI |
| `c.toml: no fexc: --fexc FILE, or [engine] fexc in a --config file` | No compiler anywhere |
| `c.toml: device id "A b" must match [a-z0-9_-]+ (disk 1)` | An id has other characters |
| `c.toml: device id "a" is used twice (disk 1 and nic 1)` | Ids are unique across all device kinds |
| `c.toml: at most one [[nic]] is supported in M1; found 2` | Also for `[[rng]]` |
| `c.toml: disks "a" and "b" are the same file; that is allowed only when both are readonly or snapshot` | One image, two writers |
| `c.toml: nic[0].forward: bad forward "x": [tcp\|udp:]HOST_PORT:GUEST_PORT, decimal ports 1-65535` | A forward is malformed |
| `c.toml: console[0]: needs exactly one of output, socket; found none` | Also `found both` |
| `console "log": c.sock: exists and is not a socket` | Something other than a socket is at the `socket` path (also `another program listens on this socket`, and a path over 103 bytes) |
| `control socket vm.sock: another program listens on this socket` | Another natemu (or program) uses the `[control] socket` path (also `exists and is not a socket`, and a path over 103 bytes) |
| `console "log": no interrupt line left on mmio (lines 16-23 are all held); use pci` | Every MMIO interrupt line is taken (6 MMIO disks with the NIC and entropy device) |
| `console "log": PCI slots 1-31 are all used; use mmio or fewer disks on pci` | 29 disks on PCI leave no slot |
| `c.toml: display.device: unknown display device "vga": bochs or none` | Only the Bochs display exists |
| `c.toml: display.vram_mib: 3: a power of two from 4 to 64 (MiB)` | `vram_mib` is not 4, 8, 16, 32 or 64 |
| `c.toml: display.width, display.height: 63 x 768: not a mode the EDID can describe (...)` | A side under 64 or over 4095, or a size too large for 60 pictures a second |
| `c.toml: display.vram_mib: 4 MiB holds fewer than two 1024 x 768 frames; 1024 x 768 needs at least 8` | The video memory is too small for the preferred size |
| `--set bad: expected key=value` | `--set` without `=` |
| `--set disk.zz.path: no disk with id "zz" (an override cannot create a device)` | Unknown device id |
| `--set machine.nope: unknown key; expected one of ...` | Unknown key; the message lists all valid keys |
| `--set machine.ram: set twice on the command line` | A key given twice |
| `c.toml: machine.shadow_pool_pages: 100: from 285 to 16384 pages` | The pool limit is outside its range |
| `c.toml: machine.shared_code_mib: 0: from 1 to 2016 MiB (whole regions of 126 MiB, at most 16)` | The shared code's size is outside its range |
| `--set machine.ps2: bad boolean "maybe": 1/0, yes/no, on/off or true/false` | A switch (`machine.pvpanic`, `machine.smbios`, `machine.ps2`, ...) given something else |
| `--disk: the config file lists [[disk]] devices; use --set disk.ID.path=... or edit the file` | Flag and file disagree on who owns the devices |
| `c.toml: disk "a" is its own backing file` | `backing` and `path` are one file |
| `c.toml: the backing file of disk "a" is disk "b", which is writable; ...` | A base must not change under its overlay |
| `disk top.qcow2: top.qcow2 is based on /x/base.raw; add backing = "/x/base.raw" to this disk (or --set disk.disk0.backing=/x/base.raw)` | An overlay opened without its base |
| `disk top.qcow2: top.qcow2 is based on /x/base.raw, not on the backing /y/other.raw` | `backing` names another file than the overlay's |
| `disk d.raw: a backing file needs a qcow2 image` | `backing` on a raw image |
| `c.toml: disks "a" and "b" both name /x/new.qcow2, which does not exist yet; ...` | One new overlay named by two disks |
| `disk top.qcow2: another launch created this overlay first; launch again to use it` | Two launches created one overlay at once |
| `disk top.qcow2: does not exist; a read-only overlay is never created ...` | `readonly` and `backing` on a missing file |

## Limits

- At most 6 disks on MMIO and 29 on PCI. Over either, the launch is refused with
  `at most 6 disks on mmio (interrupt lines 16-23); use pci for more` (or
  `PCI slots 1-31 are all used: at most 29 disks on pci`).
- One NIC and one entropy device.
- A console on MMIO needs one of the interrupt lines 16-23 that no other MMIO device holds, and one on
  PCI a slot after the disks'; a launch without one is refused, naming the console.
- One display, of at most 64 MiB of video memory (see [A display](#a-display)).
- A UEFI boot keeps the firmware's variables in memory, saved to the VM's variables file (`nvram`) only when natemu
  stops the machine; it has no Secure Boot, and takes OVMF images that need no System Management Mode
  ([Booting through UEFI](#booting-through-uefi)).
- Disk images are detected by content, not name (raw or qcow2; VMDK, VHDX, VDI, VHD and DMG are
  refused by name).
- **Overlays.** A disk with `backing` is a qcow2 overlay over that base (raw or qcow2). If `path`
  does not exist, natemu creates it (never overwriting a file, and never creating folders): a qcow2 v3 image, 64 KiB clusters,
  the base's virtual size, recording the base's absolute path and format, as `qemu-img create -f
  qcow2 -b BASE -F FMT` would. If it exists, it must be a qcow2 image based on that same file
  (compared by device and inode). A read-only disk with `backing` must already exist. The base is
  opened read-only with a shared lock, so several overlays (and read-only disks) may share it; it
  must not be another disk's writable image. An overlay whose base the configuration does not name
  is refused, with the key to add (a downloaded image could otherwise name any host file). Bases
  below the configured one must be named relative to their image's folder, with a backing format.
- **Snapshot disks** (`snapshot = true`, or `--set disk.disk0.snapshot=true` with `--disk`): the guest can write
  to the disk as usual, but every change is thrown away when the VM exits, as with QEMU's `-snapshot`. natemu
  creates an empty overlay over `path` in the temporary folder and deletes the file as soon as it is open, so the
  changes live only in that open, already-deleted file and the Mac frees its space at exit, even after a crash.
  `path` is opened read-only, so other read-only or snapshot disks may share it. Not with `readonly` or `backing`.
- The new overlay is written under a temporary name in the same folder,
  `.NAME.natemu-new-PID-TIME-N`, and moved to `path` only when complete, so `path` never holds a
  partial image. A crash while creating leaves at most such a file; natemu never reads it, and it
  may be deleted.
- An overlay natemu creates records its base by absolute path, so in M1 it cannot itself be the
  `backing` of another overlay: links below the configured base must be relative names (a
  downloaded image could otherwise name any host file). Point the second overlay's `backing` at
  the original base instead, or make the chain with qemu-img using relative names
  (`qemu-img create -f qcow2 -b mid.qcow2 -F qcow2 top.qcow2` in the folder of `mid.qcow2`, itself
  made with a relative `-b`), and name the chain's top base as `backing`.
- **Heavy writes to a new image can pause for seconds.** A sparse raw image, or a qcow2 image that is
  still growing, gets its space from macOS as the guest writes. While the guest's disk flush is being
  written out, macOS holds those writes back. A busy Mac can take 10–20 s to write the flush out, and
  the guest then waits that long (natemu reports `virtio-block: slow host disk` past 2 s; it gives up
  on a single disk operation only after 2 minutes). Writes into space the image already holds don't
  wait, so preallocating the image (`mkfile 16g disk.raw` for raw, or `qemu-img create -f qcow2 -o
  preallocation=full disk.qcow2 16G` for qcow2) keeps writes going; a guest that waits for its own
  flush still waits as long.
- Two read-only disks on one file get different serials: the second use's serial starts with a
  letter after `f` (`g`, `h`, ...), so it matches no file's.
- A file's `[boot.kernel]` must give `image` unless `--kernel` supplies it, `[boot.firmware]` unless
  `--firmware` does, and `[boot.uefi]` its firmware unless `--uefi` does.
