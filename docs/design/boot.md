# Boot: direct Linux, firmware mode and UEFI

How a natemu machine starts. `[boot]` names exactly one method ([configuration](../guide/configuration.md)); each
builds the guest's first state differently, and none of them knows what kernel or operating system it starts.
The runner's board code is `crates/host/src/boot.rs` and `crates/host/src/boot/`, with the machine assembled in
`crates/host/src/linux.rs` (`prepare`, `prepare_firmware`).

## Direct Linux boot (`[boot.kernel]`)

natemu is the bootloader. `boot::load_kernel` reads a bzImage's setup header and enters the kernel as the published
64-bit boot protocol says (64-bit mode with paging, identity maps of the kernel's `init_size` window, the zero page,
the command line, flat `__BOOT_CS`/`__BOOT_DS`, `RSI` = the zero page, `RIP` = kernel + 0x200). It follows
`Documentation/arch/x86/boot.rst` only; nothing depends on a kernel's internals. The memory map comes from the end of
low RAM and the size of RAM above 4 GiB (`boot::Layout`). An image with no Linux header but a Multiboot v1 header is
loaded as Multiboot (`boot/multiboot.rs`; kvm-unit-tests and the test stubs are such images).

Tables the kernel reads are built at load time by the host, not by firmware:

- ACPI (`boot/acpi.rs`): RSDP, XSDT, FADT, FACS, DSDT, MADT, in the ACPI NVS range, published through
  `boot_params.acpi_rsdp_addr`. Values follow QEMU's `pc` machine where the ACPI spec leaves a choice (power-management
  base 0xb000, reset register 0xb040 = 6, SCI on IRQ 9).
- SMBIOS (`boot/smbios.rs`, adapted from cloud-hypervisor, licences in `third_party/cloud-hypervisor/`).

The independent judge of the entry state is `tools/models/bootproto.py` (cases `l1`, `l2`, `l2-iasl` in `tests/boot`).

### Other CPUs

Only vCPU 0 (the BSP) is started. With the default ACPI multiprocessor wakeup mailbox in the MADT, an AP is released
by a write to the mailbox page and starts in 64-bit mode (`boot::ap_wake`). With `machine.mailbox=false` the APs stay in the
power-on wait-for-SIPI state and Linux starts them with INIT and start-up IPIs through its real-mode trampoline, which
the [boot-time interpreter](interpreter.md) runs (case `boot-startup`, 2 and 4 vCPUs both ways).

## Firmware mode (`[boot.firmware]`)

For firmware-style code: the image goes read-only at the top of the 4 GiB space (stores to it are dropped, as x86 drops
a store to ROM), and every processor is in the SDM's power-on state, the BSP at the reset vector and the others waiting
for a start-up IPI. There is no kernel, no tables and no memory map: the image is the firmware and natemu its board
(`boot/firmware.rs`, `Machine::prepare_firmware`). The real-mode and 32-bit code before 64-bit mode runs in the
[boot-time interpreter](interpreter.md) (`crates/host/src/interp.rs`). The exit test is a small firmware
(`tests/boot/exit_fw.asm`, with an AP part in `exit_ap.inc`) compared with QEMU's and real x86 hardware's reports at 1, 2,
4 and 8 CPUs (cases `exit-fw-*`, `exit-ap-*`).

## UEFI (`[boot.uefi]`)

Stock OVMF (edk2 `OvmfPkgX64`, tag `edk2-stable202608`) runs on natemu's i440FX board; natemu builds the board
pieces OVMF's QEMU path reads and nothing in the firmware is modified. Decided: stock OVMF on the i440FX identity,
not Cloud Hypervisor's build, microvm, bhyve or UefiPayloadPkg; Q35 only if a need appears, so nothing bakes i440FX in.

What natemu provides in this mode (the firmware boot's reset-vector start plus):

- **fw_cfg** (`fw_cfg.rs`): QEMU's traditional I/O-port interface (selector 510H, data 511H, no DMA, every selector
  claimed so a missing item reads as zero, never all-ones). Items: signature, features, CPU counts (OVMF waits for
  exactly that many APs), the file directory with `etc/e820` in QEMU's shape, `opt/ovmf/X-PciMmio64Mb` (the 64-bit PCI
  window's size, `32768` MiB, so OVMF places that window where natemu forwards it), and the table-loader files. Read from
  QEMU's `fw_cfg.rst` as a specification; no GPL code is adapted.
- **ACPI and SMBIOS through the table loader** (`boot/table_loader.rs`): natemu's own tables (built by
  `acpi::build_firmware` at base 0) as `etc/acpi/tables`, `etc/acpi/rsdp` and an ALLOCATE/ADD_POINTER/ADD_CHECKSUM
  script the firmware runs. The FADT declares the access sizes OVMF and Windows expect.
- **PIIX3 ISA bridge and PIIX4 power-management** functions (00:01.0 and 00:01.3) with the reset register at CF9H and
  the PM base at 40H: every OVMF timer reads the PM base there, and a guest reset goes through CF9H.
- Two PCI windows where OVMF places BARs: the 32-bit one by OVMF's i440FX rule from where low RAM ends, the 64-bit one
  (32 GiB above RAM) by OVMF's classic rule from `etc/e820` and the size natemu sends (devices.md, the windows); the
  Bochs display and PS/2 for the console, the debug console at
  port 402H (`debug.debugcon`), pvpanic.
- The APIC timer counts 24 MHz where QEMU's counts 1 GHz, so the tested firmware sets `PcdFSBClock=24000000`
  (`tools/boot/ovmf-24mhz/`). A build without it boots, but timer-event waits take about 42 times as long.

Not supported: Secure Boot and SMM builds (`OVMF_CODE.secboot.fd` and similar loop early; natemu cannot refuse them by
file), other machine types and 32-bit builds. Decided: no Secure Boot in M3; protected variables would need SMM or a
host-mediated store.

### Persistent variables (`[boot.uefi] nvram`)

natemu's machine has no flash, so OVMF keeps its variables in a RAM block it fills from the image's variable region at
every cold boot. With `nvram` set, `crates/cli/src/nvram.rs` patches the file's contents in as that region before the
firmware runs (`Nvram::patch`), and whenever the machine stops (power-off, a reset, panic, natemu ending the run) finds
the store in guest RAM by its headers (`find_store`) and saves a whole, settled store through a new file renamed over
the old one (`Nvram::save`). Nothing is written while the machine runs. A guest reset restarts the machine in this
mode (`on_reset = "restart"`), after the save. Simple route chosen over emulating flash: the cost is that a killed
natemu loses the run's changes.

### The old video BIOS call (`[boot.uefi] legacy_video`)

Windows 7 sets its first screen mode through the video BIOS call, interrupt 10h, which OVMF stopped providing (its VbeShim is gone).
natemu carries an EFI program that provides it, `crates/host/src/boot/legacy_video.c`; `crates/host/build.rs` compiles it with Apple's clang and links it with
the Rust toolchain's `rust-lld`, so it needs nothing the README does not ask for, and the same tools give the same bytes. A rewrite after UefiSeven and
OVMF's VbeShim, with their notices (`third_party/uefiseven/`).

- **How it runs.** `FwCfg::set_first` offers it as QEMU's "kernel" (items 0008H and 0011H). OVMF runs that at every start of the machine, before it
  looks at a boot option, and goes on with the boot options when it returns (`TryRunningQemuKernel`). So it depends on no disk, boot entry or boot
  order. With the setting off both items read 0, as before, and the guest sees no change.
- **What it does.** It makes C0000H-C7FFFH memory (the host bridge's PAM1), sets the display to 1024 x 768, puts a handler at C000:0400 that
  offers 1024 x 768, 800 x 600 and 640 x 480 (32 bits a pixel), and points interrupt vector 10h at it. Windows runs the handler in its own 16-bit emulator.
- **Changing the size.** The modes share the frame buffer and its row length, so the handler sets one by writing the width and height to the display's
  registers through [ports 1CEH and 1CFH](devices.md), which the virtio-gpu display has; the Bochs display does not, and gets 1024 x 768 alone.
  Vista's Setup asks for 800 x 600: without it, it draws in a 16-colour VGA mode, which natemu does not show. Windows 7 takes 800 x 600 too.
- **Page 0** holds that vector, so it must not be free memory. Older firmware lets the program allocate it. Newer edk2 (seen in `edk2-stable202608`) refuses address 0
  to every caller and still lists the page as free, at which Windows 7's boot manager stops with 0xc0000225, helper or not. There the program
  leaves a copy of itself in memory as a stand-in for the firmware's GetMemoryMap that reports page 0 as taken.
- **What stays**: the handler, the vector and page 0's claim, and on newer firmware the 16 KiB copy. The claim and the copy are boot services
  memory, which the system may reuse once it has left the firmware. A restart clears everything and the program runs again.
- **A side effect**: the channel is a file system to the firmware, so its boot menu gets one more entry, "UEFI Non-Block Boot Device". It holds
  no bootloader, and the firmware passes over it.
- The setting changes nothing else. Windows 7 also needs `machine.hyperv = false`, which `tools/workspace` writes for it: with Hyper-V on and several
  processors it does not reserve page 0 and does not start.

The cases `fw-shell-natemu-legacy-video*` (`tests/boot`) check all of this but Windows itself.

### What boots

Cases are in `tests/boot/family.toml`; the long ones are in the campaign tier, never in the gate.

- Debian 13 from disk through GRUB at 1, 2, 4 vCPUs (`fw-debian-natemu-*`, `fw-debian-sata-natemu`,
  `fw-debian-reboot-natemu`, `fw-debian-vars-natemu`); firmware to login 17.8 s at 1 vCPU on the Mac mini M4, QEMU
  38.6 s ([benchmarks](../dev/benchmarks.md)).
- The Debian 13.7 netinst and Fedora 45 Server installers boot from their ISOs as read-only virtio disks (`fw-installer-*`)
  or ATAPI SATA CD-ROMs (`fw-installer-cdrom-natemu`), install offline and from the network, and the installed disks
  boot by the installers' own entries (`fw-install-*-natemu`, `fw-installer-*`, `fw-installer-gui-*`). Both installers
  write the removable-media path too, so they also boot with RAM-only variables; the Debian install's own entry is lost
  without `nvram`.
- Windows PE and Windows 10 IoT LTSC probes reach `cmd.exe` and Windows Setup over AHCI ATAPI CD-ROMs (`cdboot.efi` ->
  `bootmgr.efi`). With legacy ISA devices (`COM1`, `RTC_`, `PEVT`, `KBD_`, `MOU_`) nested under `\_SB.PCI0.ISA_`
  (`_ADR = 0x0001_0000`) in firmware DSDTs, Windows `pci.sys` enumerates PCI cleanly and `storahci.sys` / `cdrom.sys`
  start the AHCI controller, mount both ATAPI CD-ROMs (`UDF` + `CDFS`), and detect the SATA hard disk in `diskpart`.

- Windows 7 (64-bit, installed) starts to its desktop at 1 and 4 processors and after a restart from inside, on the tested firmware and on QEMU 11.1.2's
  (an experiment, no test case: it needs a Windows disk). Setup of the original Windows 7 SP1 disc reaches its first screen at 1 and 4 processors on
  natemu's firmware, and stops with 0xc0000225 without the setting (an experiment too). A full installation through the VM
  window had no issues (the owner, December 27, 2026; once, no test case).
- Windows Vista SP2 (64-bit): Setup from the original disc shows its screens at 4 processors with the setting, and an
  installed one runs its desktop without 3D (the owner, December 27, 2026; once, no test case).

## Open items

- M4 (Windows, [roadmap](../roadmap.md)): install to a disk, keyboard input after the desktop, Secure Boot.
- A device copy can publish before stale code is drained (the windowless guest copy race, found in M3; unfixed).
- The `NvVars` file OVMF writes on the ESP can bring older variables
  back onto a new `nvram` file on a disk that has booted before.
