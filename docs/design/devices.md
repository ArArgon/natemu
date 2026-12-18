# Devices

What the guest sees besides CPU and memory, as built. The code is the reference; this page says where things are and why
they are shaped so. User-facing keys are in [the configuration guide](../guide/configuration.md), the socket in
[the control API](../guide/control-api.md). Tests: the `devices`, `io` and `unit` families (`tools/natemu-test`).

All devices live in `crates/host/src`. A device is a [`Device`] on a page-aligned guest-physical range outside RAM
(`devices.rs`, registry frozen before the vCPUs run) or a port. Every access is a host exit served on the accessing
vCPU's thread; a handler must return promptly and never wait for another vCPU or external input (`devices.rs` header has
the concurrency contract).

## PCI (`pci/`)

- **Bus.** Configuration mechanism #1 (CF8H/CFCH), a host bridge at 00:00.0, up to eight functions per slot
  (`pci/mod.rs`). `chipset.rs` is the one machine type's (QEMU `pc`, i440FX) part: host bridge, and in firmware boots the
  PIIX3 ISA bridge, PIIX4 PM function (PMBA fixed, writes dropped) and CF9H reset. Another machine type would be a sibling
  module.
- **BAR placement** is done once at launch (`pci/place.rs`), since natemu has no firmware to assign them in a kernel boot
  (a UEFI boot's guest firmware assigns within the machine type's window): function 0's BAR0 of at most 64 KiB keeps a
  64 KiB stride over the window's first 2 MiB (virtio layouts do not move); every other memory BAR goes above, naturally
  aligned, largest first. A BAR that does not fit is a launch error naming it.
- **The window.** A kernel boot's 32-bit PCI memory window is E0000000H-EFFFFFFFH, 256 MiB (`platform::Window::KERNEL`);
  firmware boots take the machine type's. Hence `[display] vram_mib` tops out at 64: a 128 MiB BAR would leave the rest of
  the window unplaceable.
- **Multi-BAR, multi-function.** Any function may have several memory and I/O BARs; the bus routes a window access to the
  function whose BAR currently decodes it.
- **Mapped BARs** (`pci/memory.rs`, `DeviceMemory`): a function may return host shared memory (one POSIX shm object,
  2 MiB to `MAX_MAPPED_BYTES`) for a BAR. The bus publishes where it decodes into the VM's region table and the guest
  reads and writes it natively, with no exit; another process can map the same object (the display front end).
- **Message interrupts.** MSI-X (`pci/msix.rs`, adapted from Cloud Hypervisor) delivers through a callback to the LAPICs;
  it holds messages while Bus Master is clear. Without MSI-X a function uses INTx: a wired-OR line in the chipset
  (`Irqs::wired`, one bit per slot) shared among lines 16-23 for the functions that have no MMIO device on theirs.
- **Interrupt routing** is natemu's own (`_PRT` from `boot/acpi.rs`), not the PIIX3 link registers.
- Test devices (`pci/testdev.rs`, `mapped_testdev.rs`) exist for the framework only, behind `[debug]`.

## virtio (`virtio/`)

`virtio/README.md` is the code map and stays the detailed owner of the transport and owner-loop rules. The shape:

- **Transports.** Modern (VERSION_1) only. MMIO (`mod.rs`, `queue.rs`) and PCI (`pci.rs`: BAR0 with common/ISR/device
  config/notify/MSI-X table; the PCI common-config fields go through the MMIO registers' locked path, so reset and
  ordering are one implementation). `machine.transport` picks one per device kind. Disks count per transport: slots on
  PCI, pages/lines on MMIO.
- **Copy-first I/O.** A device never holds guest addresses. A virtio owner thread copies the descriptor table and
  available ring into an owned buffer in one RAM window, parses it with natemu's own checked walk (`queue.rs`), does the
  backend work on owned buffers outside every lock, then publishes payload, status, used elements, used index and re-reads
  the available flags in one batch. A malformed chain sets NEEDS_RESET and a config interrupt; an error after a grant is
  fatal to the VM.
- **Windowless copies** (`Backing::copy_guest_windowless`, `execution/`): in the usual case no vCPU pauses. Written pages'
  code marks are cleared and posted to their holders, the body is copied, a full barrier follows, marks are rechecked, and
  the used index is published only after every posted vCPU drained, halted or ended (50 ms, then a window). A written page
  with a page-table mark takes a full window for the batch. The `--perf-log` `io` line counts windows, windowless batches,
  drain waits and fallbacks.
- **Reset.** Deferred reset closes admission, cancels the pending copy permit and waits until no request of the old
  incarnation is in flight and no window is open. The owner thread is joined before IRQ detach or VM destruction.
- **Entropy** (`mod.rs`): one 8-entry queue, one request in flight, at most 256 bytes returned.

### Block (`virtio/block.rs`, `disk/`)

- virtio-blk offers FLUSH, DISCARD, WRITE_ZEROES, BLK_SIZE, INDIRECT_DESC (a request then takes one ring slot) and MQ (PCI:
  one queue per vCPU up to 8). Queue 256; up to 32 requests and 4 MiB owned buffers in flight; four worker threads share
  one file; a lone plain read or write runs on the owner thread to save two hand-offs.
- `disk/mod.rs` is the seam: `open` detects the format by content and returns an `Image` (a `DiskBackend` plus what is
  offered). **Raw** (`disk/raw.rs`): regular file, sector-aligned, advisory exclusive lock (shared when read-only), holes via
  `F_PUNCHHOLE`. **qcow2** (`disk/qcow.rs` over `crates/qcow`, vendored from Cloud Hypervisor, see its README for what was
  dropped and replaced).
- **qcow2 rules.** No compression (a compressed cluster reads as EIO, zstd headers are refused). Backing files form a chain
  the caller opens read-only; a header's backing must match the configured `backing`. A link below the configured base
  must be relative, plain components, inside the referring image's folder, with a format extension, opened O_NOFOLLOW.
  An overlay is created under a temporary name and renamed in exclusively, so a path never holds a partial file. An image
  whose refcount table cannot cover its growth is refused at open. A whole-cluster write over a backing file carries its own
  data as the fill, so a new cluster never holds zeros before its L2 entry exists.
- **Flushes.** A guest FLUSH is fsync: it survives a natemu crash, not host power loss. The power-off drain ends with
  `F_FULLFSYNC`. qcow2 write order: data before tables (barrier), dirty L2/refcount blocks, barrier, then L1 and refcount
  tables; freed clusters return to the free list only after that sync. The header's dirty bit is cleared only by a clean
  close. A failed sync makes later flushes fail (as QEMU's `page_cache_inconsistent`). DISCARD and WRITE_ZEROES punches are
  merged under a time budget per window, at most 128 MiB each.

### Network, console

- **Network** (`virtio/net.rs`, `slirp.rs`): one RX/TX pair of bounded owned Ethernet packets behind `PacketPort`; the
  backend is libslirp (hand-written bindings, 4.9) on one owner thread: 10.0.2.0/24, gateway 10.0.2.2, DNS 10.0.2.3,
  DHCP from 10.0.2.15; IPv4 only, no root. TCP/UDP forwards are configured before the guest runs; guest access to host
  loopback is opt-in. Keys: the guide's `[[nic]]`.
- **Console** (`virtio/console.rs`): a second console (`/dev/hvc0`), one port, no feature bits; backed by an output file
  or a Unix socket (one client; the model buffers at most `TX_BUFFER` bytes, then `Busy`). COM1 is a 16550A (`uart.rs`) with
  a bounded transmit staging and receive feeding that keeps a halted guest alive.

## AHCI (`ahci/`)

When any `[[disk]]` selects `bus = "sata"` (or `media = "cdrom"`, which defaults to SATA), natemu attaches one Intel
ICH9-style AHCI 1.3.1 PCI function (`8086:2922`, rev 2, class `01:06:01`) after the virtio consoles (`linux.rs`), with
one port per SATA device (`CAP.NP = ports - 1`, up to 32 ports).

- **Registers & interrupts.** Single 8 KiB BAR5 (`Mem32`, aligned 1/2/4/8-byte reads, 4/8-byte writes) and an 8-byte PCI
  Power Management capability. `CAP` advertises 64-bit addressing (`S64A`), AHCI-only (`SAM`, `GHC.AE` RO=1), Command List
  Override (`SCLO`), 32 command slots (`NCS = 31`), Gen3 speed, no staggered spin-up (`SSS = 0`), and no NCQ (`SNCQ = 0`).
  Interrupts use shared INTx (`Irqs::wired`), gated on `GHC.IE`, `(PxIS & PxIE) != 0`, and `COMMAND.INTX_DISABLE`
  (`Status.INTERRUPT_STATUS` stays set independent of `INTX_DISABLE`); an `Irqs::busy` guard stays held while command
  slots, worker calls, reset drains, or initial D2H FIS deliveries are pending.
- **DMA & worker pool.** Command-header/table reads, PRDT payload transfers, Received FIS writes (`PxFB`), and `PRDBC`
  updates run through `Backing::copy_guest_windowless` gated on PCI `COMMAND.BME` and a cancelable `CopyPermit`, chunked
  to `MAX_BYTES`/`MAX_SPANS` with a 1-byte `Transfer::Read` publication on intermediate read chunks and `(Received FIS,
  PRDBC)` in `publication` on completion. Blocking `DiskBackend` calls run on a 4-thread worker pool with the 120 s
  call-limit watchdog and per-port sticky sync errors; `PxCMD.ST` 1→0 and `GHC.HR` drain asynchronously, and
  `Function::quiesce()` triggers async drain + `F_FULLFSYNC` on writable ports.
- **ATA disk (`ahci/ata.rs`).** Signature `0x00000101`, 512 B sectors on `disk::Image`: `IDENTIFY DEVICE`, LBA28/LBA48 DMA
  and PIO R/W, `FLUSH CACHE [EXT]`, `DATA SET MANAGEMENT` (TRIM → 4 KiB-aligned `discard`), power/diagnostic commands.
- **ATAPI CD-ROM (`ahci/atapi.rs`).** Signature `0xEB140101`, 2048 B logical blocks over read-only images (including
  non-512 B-aligned raw ISOs via `disk::open_cdrom`): `IDENTIFY PACKET DEVICE`, `DEVICE RESET`, DMA and PIO `PACKET`,
  and standard read-only SCSI MMC CDBs with per-port sense state (`CHECK CONDITION` / `REQUEST SENSE`).

## Display (`display/`)

A Bochs display PCI function (QEMU's `bochs-display`, vendor 1234H device 1111H; Linux's `bochs` DRM driver runs it).
BAR0 is the framebuffer, mapped device memory of `vram_mib` MiB (default 32); BAR2 holds the EDID and the DISPI
registers (`display/bochs.rs`). A register write only stores; the host reads the published `Mode` (geometry, stride,
offset, byte order) under one lock with its change counter. `Display::snapshot` copies the picture into an RGB frame
(PNG via a crate; a row may be part old, part new, as scan-out); `Display::framebuffer` hands the mode with a read-only
descriptor for a client to map. `Spec::check` refuses video memory with fewer than two frames of the preferred size
(Linux drops modes over half of video memory). No VNC; virtio-gpu is deferred. The device sits at the lowest free PCI slot,
so a PCI bus exists even when every other device is MMIO.

## Audio (`hda/`)

`[audio] device = "hda"`: an Intel HDA 1.0a controller as the ICH6's (`8086:2668`, rev 1, class `04:03:00`, subsystem
`1AF4:1100`) with one output stream (`GCAP` OSS 1, ISS 0, 64-bit), one codec and no input. It takes the lowest PCI slot
still free after the display and the next INTx line of the shared round robin (`linux.rs` places it last, so turning it
on moves nothing). BAR0 is 16 KiB (`Mem32`, 1-, 2- and 4-byte naturally aligned accesses; others read 0); a PCI Power
Management capability at 40H (Linux's TCSEL write to 44H lands in PMCSR's low byte as 0, harmless).

- **Registers** (`hda/mod.rs`): the global block, CORB/RIRB (256 entries only, size registers read-only), DPLBASE,
  stream descriptor 0 at 80H with LPIB's alias at 2084H and WALCLK's at 2030H. A write is a dword with byte enables.
  WALCLK and LPIB are computed from the Mac's clock (V, `mach_absolute_time`) at the read; nothing ticks.
- **Codec** (`hda/codec.rs`): address 0, vendor `1AF4:E001`; root, AFG (NID 1), DAC (2: 48 kHz, 16-bit PCM only), pin
  (3: line out, default `0x01014110`), no amplifiers. Verbs to other addresses get no response.
- **Owner thread** (`hda`, time-constraint policy). The CORB/RIRB exchange and the stream's DMA run on it, through
  `Backing::copy_guest_windowless` with a cancelable `CopyPermit` gated on Bus Master (one permit for commands, one for
  the stream, so stopping a stream never cancels a verb). Per turn: CORB entries read in one batch, answers written in
  one batch, then RIRBWP, CORBRP, RINTFL.
- **Stream clock.** The stream's position is `base + frames(V - V0) x 4 mod CBL` (`natemu_abi::clock`), 48 kHz from
  RUN 0→1. The thread wakes each 1 ms, or at the next IOC buffer end. It fetches up to the position plus FIFOS (256
  bytes) in one batch of sample reads, followed by the position buffer write as the publication; BCIS is raised only
  for IOC ends at or before the published position. A stream more than one buffer behind skips to the position, plays
  silence for the gap and counts `late_fetch`. The BDL is read once per run (`LVI + 1` entries) at its start.
- **Stops.** RUN 1→0, SRST 0→1, CRST 1→0, a DPLBASE change and Bus Master off cancel a pending copy; a copy already
  granted finishes first and the polled bit keeps its old value until it has (the lag), so the guest never sees a stop
  take effect while natemu still writes its memory.
- **Interrupts**: `Irqs::wired`, level, `GIE && ((SIS && SIE0) || (CIS && CIE))`, gated on INTX_DISABLE; an
  `Irqs::busy` guard held only while an interrupt can still come (a stream running with IOC, a CORB entry pending).
- **Output.** Played frames go to the audio ring (below) and, with `debug.io.audio_wav`, to a WAV writer thread
  (`hda/wav.rs`: silence from the first stream start where nothing played; one sink per path in the process).
  `debug.run.counters` prints a `natemu-hda` JSON line: register accesses by name, verbs, frames, IOCs, late fetches,
  the longest lag and stream seconds.

## Shared objects (`shared.rs`)

Host-to-viewer memory: an unlinked POSIX shared-memory object natemu maps read-write and hands out once as a read-only
descriptor through the control API (`SCM_RIGHTS`). A common header of 32 bytes (magic `NTMSHM01`, kind, version,
header length, a sequence word), the header whole 16 KiB pages, then the data. Kind 1 is the audio ring: position
(frames ever written, stored with release after the data) as the sequence word, then epoch, running, rate, channels,
sample bytes and capacity (65536 frames); the layout is the [control API's `audio`](../guide/control-api.md#audio).
Kind 2 is reserved for virtio-gpu's present object. natemu never waits for a reader.

## Input, platform devices

- **PS/2** (`ps2.rs`, `ps2/`): an 8042 at 60H/64H with a keyboard (set 2) and mouse, IRQ 1 and 12, installed only with
  `machine.ps2`; with it, port 64H FEH is the 8042's reset. Host input (`Ps2Input`) queues from any thread and drives
  the IRQ from the caller, so a key reaches a vCPU halted in HLT. `keyboard`/`mouse` lose what does not fit; the control
  API uses `try_*`/`wait_*`, which queue whole keys or packets or nothing and retry when the guest reads 60H.
- **pvpanic** (`pvpanic.rs`): port 505H, QEMU's contract; PANICKED ends the run `Power(4)` after the usual quiesce;
  CRASH_LOADED is counted and the run continues.
- **SMBIOS 3.0** (`boot.rs`): entry point in a read-only legacy ROM page at F0000H, built only for a bzImage direct boot.
- Others: debugcon, debug-exit, RTC, PIT, PIC, IOAPIC, fw_cfg, PM (see their module headers).

## Control API internals (`control/`)

The wire format and methods are the [guide](../guide/control-api.md); `control/protocol.rs` is the schema. `serve` binds a
0600 socket inside a fresh 0700 folder and renames it into place; one listener thread, at most `MAX_CLIENTS`; each
connection has a reader and a writer thread, the writer with a send timeout and an `OUTPUT_CAP` on queued bytes, so a
client that stops reading is dropped and never blocks the server. The server holds an `Irqs::busy` guard so a guest idle
in HLT waiting for input is not ended as idle. A disconnect releases held keys and buttons. `control/ps2.rs` turns input
events into 8042 bytes with flow control. With a display, one thread follows the change counter and sends
`display_changed` at most once per `DISPLAY_CHANGED_EVERY`, always ending with the latest state; a large `snapshot`
answer is bounded separately so it never delays that notification. `stopped` is queued to every client at shutdown.

## Open items

- **Windowless-copy race (unfixed).** A host windowless copy can publish between another writer's `clear_marks` and
  `post_page` on the same page (host `post_written`/`owed`, resident `cache::written`): a vCPU whose mark was cleared
  can still run translations of the old bytes. Needs two concurrent writers to one page with live translations and the
  guest executing device-written bytes within microseconds. Proposed fix: a sequence word odd between clear and post,
  rechecked before publishing; it changes the resident's write protocol, so it needs the gate.
- HDA: no input stream, no amplifiers or volume, 48 kHz 16-bit stereo only; the BDL is read once per run, so a guest
  that rewrites BDL entries of a running stream is not followed (Linux does not; the Windows trial played cleanly). The counters' `bdl_mismatch`
  counts runs whose BDL does not add up to CBL, `format_mismatch` runs started with another format (played as 48 kHz
  16-bit stereo all the same).
- virtio-gpu, NVMe and IDE are not built (multi-BAR PCI exists for them).
- IPv6 and a separate contained network process are not built.
- qcow2 compression is not supported.
