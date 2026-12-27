# How natemu works

natemu runs an unmodified x86-64 operating system on an Apple Silicon Mac inside a Hypervisor.framework VM. A small
resident runtime (`crates/runtime`) runs at EL1 in that VM; guest x86 code is translated to ARM64 by natemu's fork of FEX's compiler
(`fexc`, on the host) and runs at EL0. The Mac's hardware does what QEMU TCG does in software: guest page tables become
real (shadow) page tables, Apple's TSO mode gives x86 memory ordering, and exceptions, system calls and interrupts are
taken inside the VM. The host process (`crates/host`, the `natemu` command in `crates/cli`) loads the guest, compiles
code on request and runs the devices. Decisions and their reasons: [decisions](decisions.md).

The workspace has five crates: `crates/host` (the library `natemu`: machine, boot, devices, compile and admission),
`crates/cli` (the `natemu` command), `crates/driver` (the test driver `natemu-host`), `crates/runtime` (the EL1
resident) and `crates/abi` (the state bank, records and code-object format that host and resident share). The guest
sees an x86-64-v3 CPU on an i440FX-style PC; see the CPU section of [decisions](decisions.md). Where natemu knowingly
differs from x86, the same page lists it.

## Translation

Each vCPU runs x86 code as ARM64 blocks at EL0 inside the VM. On a miss the resident asks the host, which compiles one
block with fexc (natemu's FEX fork), admits the object (no code reaches the VM unchecked) and hands it back; the
resident publishes it into the unified code store that every vCPU maps, so a block compiled once runs on every vCPU.
Exits are linked into direct branches where provably safe and otherwise dispatch through a hashed L1 table; a write to
a code page kills its blocks for all vCPUs by page generation. Compiled answers are reused across addresses, processes
and runs. See [translation](translation.md); the September draft the execution mode grew from is
[arm64-execution-abi](arm64-execution-abi.md) (historical; the code is the contract).

## Memory

Each vCPU's resident walks the guest page tables in software and installs native Arm stage-1 shadows (supervisor and
user spaces, ASIDs, fault-around neighbours). Blocks stay exact through page currency (a per-vCPU page record, #PF and
INVLPG cutting only current blocks) and a writable-shadow reverse map; address spaces survive CR3 loads in PCID slots.
Device memory (the Bochs framebuffer) is host shared memory mapped at a fixed address. See [memory](memory.md).

## Interrupts and SMP

HVF's in-kernel GIC is only a doorbell (an SPI per vCPU, SGIs between residents). The x86 local APIC, I/O APIC, 8259
pair, PIT, RTC and PM timer are natemu's own, QEMU-pc-shaped, and every event is applied at an instruction boundary in
the resident (INIT, then NMI, then maskable). INIT/SIPI is a lock-free atomic word per vCPU. Limits: 64 vCPUs; RAM tested to 34 GiB. Memory ordering is hardware TSO on performance cores; M1 efficiency cores lack it. See
[interrupts and SMP](interrupts-smp.md).

## Interpreter

Real mode, protected mode with paging off and compatibility mode at CPL 0 run in a small boot-time interpreter in the
resident, not the translator: the host decodes, the resident fetches and executes records validated by bytes, and
anything outside the supported forms is a precise typed stop. Far transfers, MOV CR and HLT carry boot code up to
64-bit code, where translation takes over; a running 64-bit OS pays nothing. See [interpreter](interpreter.md).

## Devices

Devices sit on a frozen guest-physical registry; every access is a host exit on the vCPU's thread. PCI is i440FX-style
(multi-BAR, MSI-X or shared INTx, mapped BARs the guest touches natively). virtio (MMIO and PCI) is copy-first: owned
copies of the rings, windowless publication with code-mark invalidation, raw and qcow2 disks, libslirp NAT, a second
console. A Bochs display, PS/2, pvpanic, SMBIOS and a JSON-RPC control socket complete it. See [devices](devices.md).

## Boot and UEFI

Three modes: direct Linux (the host loads the bzImage and builds ACPI and SMBIOS), raw firmware (reset vector, boot-time
interpreter) and UEFI (stock OVMF on the i440FX board with fw_cfg, the table loader and a per-VM variables file). Debian
13.7 and Fedora 45 installers install and boot; Windows is M4. See [boot](boot.md) and the user-facing
[UEFI and installers](../guide/uefi-and-installers.md).

## Floating point

Floating point is FEX's translation. Fast mode is exact for SSE and AVX on M4 (FEAT_AFP); on M1 and M2 a documented list of corner cases
differs. `--fp accurate` traps those in the resident and corrects them. x87 registers are 64-bit doubles in fast mode and
80-bit values in accurate mode, on every Mac.
See [floating point](floating-point.md) and the user-facing [guide](../guide/floating-point.md).
