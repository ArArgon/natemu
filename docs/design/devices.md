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
  (`pci/mod.rs`). `chipset.rs` is the one machine type's (QEMU `pc`, i440FX) part: host bridge (including PAM0–PAM6
  at `0x59..=0x5F` to unlock/lock shadow RAM over `0xC0000..0xFFFFF`, published through `MappedRegions` with the same
  remap shootdown), and in firmware boots the PIIX3 ISA bridge, PIIX4 PM function (PMBA fixed, writes dropped) and CF9H
  reset. Another machine type would be a sibling module.
- **BAR placement** is done once at launch (`pci/place.rs`), since natemu has no firmware to assign them in a kernel boot
  (a UEFI boot's guest firmware assigns within the machine type's windows): function 0's BAR0 of at most 64 KiB keeps a
  64 KiB stride over the 32-bit window's first 2 MiB whatever its kind (virtio layouts do not move); every other 32-bit
  memory BAR goes above, every other 64-bit memory BAR goes to the 64-bit window, each naturally aligned, largest first.
  A BAR that does not fit is a launch error naming it.
- **The windows.** Two memory windows, both forwarded by the bus (one registered range each), both declared by the root
  bridge's `_CRS` (in firmware boots `_CRS` also declares the legacy VGA aperture `0xA0000..=0xBFFFF`, matching QEMU's
  i440FX DSDT, so an OS PCI arbiter can assign fixed VGA resources to a class `030000` display). The 32-bit one: E0000000H-EFFFFFFFH, 256 MiB, in a kernel boot (`platform::Window::KERNEL`); the
  machine type's in a firmware boot. The 64-bit one, 32 GiB above RAM in both boots (`platform::Window64::above_ram`):
  OVMF's classic rule (`MemDetect.c`, `PlatformGetFirstNonAddress`; natemu's CPUID width is one OVMF does not trust, so
  OVMF does not use its dynamic window): start at the end of RAM above 4 GiB (at least 4 GiB), aligned to 1 GiB, then to
  32 GiB. So 32-64 GiB for RAM up to 31 GiB, 64-96 GiB above. A firmware boot tells OVMF the size through fw_cfg
  (`opt/ovmf/X-PciMmio64Mb` = `32768`, today also OVMF's default), so the firmware and natemu compute the same window
  from the same `etc/e820`. Every 64-bit BAR goes there, as OVMF puts them; natemu's 64-bit BARs are all prefetchable.
  A configuration write that makes a memory BAR decode outside both windows (a firmware with another rule; not a size
  probe) prints one stderr line naming the BAR (`pci::Outside`): such a BAR does not decode. Neither window is in any memory map, as on
  QEMU; the 64-bit window costs no IPA bits (memory.md, mapped device memory).
- **Multi-BAR, multi-function.** Any function may have several memory and I/O BARs; the bus routes a window access to the
  function whose BAR currently decodes it.
- **Mapped BARs** (`pci/memory.rs`, `DeviceMemory`): a function may return host shared memory (one POSIX shm object,
  2 MiB to `MAX_MAPPED_BYTES`) for a BAR. The bus publishes where it decodes into the VM's region table and the guest
  reads and writes it natively, with no exit; another process can map the same object (the display front end).
- **A live window** (`pci/live.rs`, `Function::live`): a 64-bit BAR into which a device thread maps Mac memory while the guest runs
  ([memory.md](memory.md#live-device-memory)). At most one in a VM.
- **Message interrupts.** MSI-X (`pci/msix.rs`, adapted from Cloud Hypervisor) delivers through a callback to the LAPICs;
  it holds messages while Bus Master is clear. Without MSI-X a function uses INTx: a wired-OR line in the chipset
  (`Irqs::wired`, one bit per slot) shared among lines 16-23 for the functions that have no MMIO device on theirs.
- **Interrupt routing** is natemu's own (`_PRT` from `boot/acpi.rs`), not the PIIX3 link registers.
- **Placement order** (`linux.rs`, `place`): the disks, network, console and other virtio devices first, then the
  functions added later, each at the lowest slot still free and, on INTx, the next line after every earlier function's,
  in this fixed order: the test functions, the display, the tablet, the sound card. The display takes its slot in that
  order whichever device it is, but only virtio-gpu has an INTx line, and that line comes after the sound card's. A new
  kind of device goes at the end of the list, so turning a device on (or choosing virtio-gpu over Bochs) never moves one
  that was there before (unit tests `audio_comes_after_the_tablet_and_moves_nothing`,
  `the_virtio_gpu_line_comes_last_and_moves_nothing`).
- Test devices (`pci/testdev.rs`, `mapped_testdev.rs`) exist for the framework only, behind `[debug]`.

## virtio (`virtio/`)

`virtio/README.md` is the code map and stays the detailed owner of the transport and owner-loop rules. The shape:

- **Transports.** Modern (VERSION_1) only. MMIO (`mod.rs`, `queue.rs`) and PCI (`pci.rs`: BAR0 with common/ISR/device
  config/notify/MSI-X table, or another BAR of a composite function that has BARs of its own before it, as virtio-gpu's
  BAR4; the PCI common-config fields go through the MMIO registers' locked path, so reset and
  ordering are one implementation). `machine.transport` picks one per device kind. Disks count per transport: slots on
  PCI, pages/lines on MMIO.
- **Copy-first I/O.** A device never holds guest addresses. A virtio owner thread copies the descriptor table and
  available ring into an owned buffer in one RAM window, parses it with natemu's own checked walk (`queue.rs`), does the
  backend work on owned buffers outside every lock, then publishes payload, status, used elements, used index and re-reads
  the available flags in one batch. One stated exception: virtio-gpu keeps a resource's backing as guest-physical
  addresses (numbers only, checked to lie in RAM when attached) across requests, and reads them at each flush through
  read-only windowless copies (`Model::request_with`'s `GuestReader`); it never writes guest RAM outside a reply. A malformed chain sets NEEDS_RESET and a config interrupt; an error after a grant is
  fatal to the VM.
- **Windowless copies** (`Backing::copy_guest_windowless`, `execution/`): in the usual case no vCPU pauses. Written pages'
  code marks are cleared and posted to their holders, the body is copied, a full barrier follows, marks are rechecked, and
  the used index is published only after every posted vCPU drained, halted or ended (50 ms, then a window). A
  write into a guest page table is no special case: as after a CPU's store, translations made from the old entry may
  stay until the guest invalidates them, and `root_cache` rereads a remembered address space's entries before reuse
  ([memory.md](memory.md)). The `--perf-log` `io` line counts windows, windowless batches, drain waits and expiries.
- **Reset.** Deferred reset closes admission, cancels the pending copy permit and waits until no request of the old
  incarnation is in flight and no window is open. The owner thread is joined before IRQ detach or VM destruction.
- **Entropy** (`mod.rs`): one 8-entry queue, one request in flight, at most 256 bytes returned.
- **Hosted models** (`model.rs`): a device written as a `Model` (the console, the tablet, virtio-gpu) gets the generic
  queue engine. `Model::request_with` gives a model guest reads during a request (virtio-gpu's flushes), and
  `ModelPort::config_changed` raises a configuration interrupt once the driver is running. A model may answer a request
  `Later` and give its reply through `ModelPort::complete` from any thread, in any order, while the queue goes on; the
  owner thread copies it. A reset, stop or power-off drops unanswered requests without waiting; until then they keep a
  halted VM alive.
  Its device configuration is `Model::config`; on PCI a 1, 2 or 4-byte write inside it goes to `Model::config_write`
  (block and network ignore such writes; MMIO refuses them). `ModelPort::deliver_all` queues a group of messages whole
  or not at all.

### Block (`virtio/block.rs`, `disk/`)

- virtio-blk offers FLUSH, DISCARD, WRITE_ZEROES, BLK_SIZE, INDIRECT_DESC (a request then takes one ring slot) and MQ (PCI:
  one queue per vCPU up to 8). Queue 256; up to 32 requests and 4 MiB owned buffers in flight; four worker threads share
  one file; a lone plain read or write runs on the owner thread to save two hand-offs.
- `disk/mod.rs` is the seam: `open` detects the format by content and returns an `Image` (a `DiskBackend` plus what is
  offered). **Raw** (`disk/raw.rs`): regular file, sector-aligned, advisory exclusive lock (shared when read-only), holes via
  `F_PUNCHHOLE`. **qcow2** (`disk/qcow.rs` over `crates/qcow`, vendored from Cloud Hypervisor, see its README for what was
  dropped and replaced).
- **qcow2 rules.** Compressed clusters, zlib and zstd, are read and never written: a write into one decompresses it (under
  the table lock) into a new, uncompressed cluster. Reads decompress on the thread that runs the request, a disk worker or,
  for a lone virtio request, the owner thread, without a lock, and keep the last four clusters read in part, so small sequential
  reads decompress each once. A cluster that does not decompress is EIO, not a corrupt image. Backing files form a chain
  the caller opens read-only; a header's backing must match the configured `backing`. A link below the configured base
  must be relative, plain components, inside the referring image's folder, with a format extension, opened O_NOFOLLOW.
  An overlay is created under a temporary name and renamed in exclusively, so a path never holds a partial file. An image
  whose refcount table cannot cover its growth is refused at open, with the space of compressed data counted on top
  (a write into it takes a new cluster). A writable image with compressed clusters below 64 KiB must also stay within 50
  refcount blocks (400 MiB of file at 4 KiB clusters), which leaves room for L2 tables that move repeatedly. The L2 tables are read to tell only when the sizes leave it open. A whole-cluster
  write over a backing file carries its own data as the fill, so a new cluster never holds zeros before its L2 entry exists.
- **Flushes.** A guest FLUSH is fsync: it survives a natemu crash, not host power loss. The power-off drain ends with
  `F_FULLFSYNC`. qcow2 write order: data before tables (barrier), dirty L2/refcount blocks, barrier, then L1 and refcount
  tables; freed clusters return to the free list only after that sync. A refcount block moves to a new cluster at its first
  change after a flush and then changes in place until the next. The header's dirty bit is cleared only by a clean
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
  and standard read-only SCSI MMC CDBs with per-port sense state (`CHECK CONDITION` / `REQUEST SENSE`). A CD-ROM whose
  file does not exist at start is an empty drive (capacity 0): commands that need a disc answer NOT READY, MEDIUM NOT PRESENT (02H/3AH).

## Display (`display/`)

A Bochs display PCI function (QEMU's `bochs-display`, vendor 1234H device 1111H; Linux's `bochs` DRM driver runs it).
BAR0 is the framebuffer, mapped device memory of `vram_mib` MiB (default 32, at most 256; 128 holds a 4K desktop's
buffers; 256 fills the mapped total alone, so a launch refuses it beside the mapped test function). It is a 32-bit
prefetchable BAR up to 64 MiB, as it always was. Above, a kernel boot makes it 64-bit prefetchable, in the 64-bit
window, since the 256 MiB kernel window cannot hold it beside the others; a firmware boot keeps it 32-bit, which OVMF
places in its 32-bit window (960 MiB with 3 GiB of RAM). OVMF's console driver (`QemuVideoDxe`) asks for the registers
as the function's third BAR *resource* (`PciIo` index 2), which a 64-bit BAR0 moves from register 18H to 1CH, and then
falls back to VBE ports natemu does not have: no firmware console, so no Windows display. BAR2 holds the EDID and the DISPI
registers (`display/bochs.rs`). A register write only stores; the host reads the published `Mode` (geometry, stride,
offset, byte order) under one lock with its change counter. `Display::snapshot` copies the picture into an RGB frame
(PNG via a crate; a row may be part old, part new, as scan-out; at most 3840 x 2160, `SNAPSHOT_MAX`, whose answer is one
line of up to about 32 MiB of base64); `Display::framebuffer` hands the mode with a read-only
descriptor for a client to map. `Spec::check` refuses video memory with fewer than two frames of the preferred size
(Linux drops modes over half of video memory). No VNC. The device sits at the lowest free PCI slot, so a PCI bus exists
even when every other device is MMIO.

**virtio-gpu** (`display/virtio_gpu.rs`, `[display] device = "virtio-gpu"`): QEMU's `virtio-vga` shape, one composite
function 1AF4:1050, class VGA (030000H), revision 1. BAR0 is the Bochs fallback framebuffer (`vram_mib`, default 16) and
BAR2 its registers, as above, plus the legacy IBM VGA register file (`display/vga.rs`) on I/O ports `0x3B0..=0x3DF` and
BAR2 `0x400..0x420`, and the Bochs registers also on QEMU's ports `0x1CE..=0x1D0` (index, data; the legacy video helper sets the size there) (so VGA-probing drivers like Windows 7's `vga.sys` pass detection and draw through the BAR0
fallback), so firmware and boot screens use the Bochs path (OVMF's `QemuVideoDxe` drives 1050 through
BAR2; `Virtio10Dxe` skips it); BAR4 (32 KiB) holds the virtio structures and MSI-X; it has an INTx line.
With 3D on (4096 MiB) or `debug.display.memory_window_mib` (a power of two up to 8192) BAR4-5 is instead a live window, named
to the driver as shared memory region 1 (host-visible memory), and the virtio structures sit in BAR3; the window is empty unless 3D
uses it.

**3D** (`display/venus.rs`; on with `[display.acceleration.venus]`, `[display.acceleration.neptune]` or both, off by default; debug key
`debug.display.venus_log`). `display/renderer.rs` checks the renderer's folder (`engine.renderer`) at launch and picks Venus's driver by `backend`: `auto` is KosmicKrisp on macOS 26 and later, MoltenVK before.
Anything missing refuses the launch, never a run without 3D. `renderer.pins` holds the sources' commits; natemu has it inside,
`tools/renderer` builds from it, and a folder with a different copy is refused. `testkit/artifacts.py` puts the folder together from virglrenderer
(`build.sh`), KosmicKrisp with the Vulkan loader (`kosmickrisp.sh`), MoltenVK's release and the pins. A guest that does not use 3D
keeps its 2D display. DXMT and MoltenVK write errors only, and a guest's end of a context, mapping or attachment that
is not there (Windows' driver does that all the time) is refused without a line, and any other command refused with the same error gets one line, not one each time; `debug.display.venus_log` brings all of it back.
The same virglrenderer build also has Neptune, Direct3D for Windows guests, on what `lib/renderer/neptune` holds: `dxmt/` (`tools/renderer/dxmt.sh`: the
DXMT library, LGPL and so never linked into natemu) and `d3dmetal/` (`tools/renderer/d3dmetal.sh`: Apple's D3DMetal.framework, 3.0 or later, unchanged, which
`tools/workspace` takes from the disk image that the user downloaded, UTM's connector to it, and a render server for both processors, since D3DMetal 3.0 is Intel code and runs under Rosetta). Each script
builds one folder, from its commits in `tools/renderer/neptune.pins` and, for the render server, `renderer.pins`; the folder's `pins` names them. A build that
fails leaves the folder that was there. The guest's driver and the renderer are a pair: their protocol has changed without its version number changing, so
virglrenderer moves only together with the Windows driver.
Vulkan in a Linux guest through Mesa's Venus: the device also offers VIRGL, RESOURCE_BLOB and CONTEXT_INIT and the capability set Venus (4). Direct3D in
Windows through the Neptune driver: the same device and renderer with the capability set Neptune (7). The guest is offered exactly the sets that
are enabled; one that is off is refused, by number and for a context, before the library hears of it. Neptune's `backend` is a library in
`neptune/` of the renderer's folder, which the render server's process for each context loads: `dxmt/libdxmt-native.dylib`, or
`d3dmetal/libd3dmetal-native.dylib` beside Apple's framework. That one is Intel code, so its folder has a render server of its own, which natemu
then starts: a universal file of an Intel build and the one in `libexec/`. The server runs as Apple silicon code. That folder is built on its own, so natemu also compares the virglrenderer line of its `pins`: the server must match the library that
talks to it. One program is every context's process: natemu refuses one without Intel code and, with Venus on too, one without Apple silicon code; the
server starts the Intel half for Neptune's contexts and the other for Venus's. natemu gives the choice to the server and the library in `NPT_` variables, and
drops those it was started with. The owner thread parses and bounds a 3D command and queues it; one 3D thread alone calls virglrenderer (loaded at run time), maps a
blob's shared memory into the window and answers late; a fence on a ring is answered when the library reports it. The renderer is a separate process,
and one more per context: when one dies its commands get errors and the VM goes on. A device reset kills and restarts it, and so
do a library call of over 60 s and a context that cannot be made: every 3D context is then lost, not the VM. If a renderer process
survives the kill and keeps the call waiting 20 s more, the run ends with an error; at a run's end natemu exits without it. At most 272 commands, the
two queues' sizes together, wait for their answers; a guest that resets a queue to send more is told it is out of memory. Guest-memory
blobs and virgl are refused. `SET_SCANOUT_BLOB` shows a blob's picture (32-bit, linear, blue, alpha or red first; its size, stride and offset checked against the
blob's length): at each flush the 3D thread copies the damaged rows from the blob's shared memory into the present object, 1 MiB at a time
under a lock that a scanout change or a reset takes to end what is still queued (whoever waits for it, a cursor move too, goes first at
the next MiB); a queued flush that a later one covers is skipped. Linux
neither fences such a flush nor waits for the drawing, so a guest program must wait for the GPU before it flips (Mesa's swapchains do),
and one that redraws a buffer sooner than a copy takes shows torn frames. Before Linux 6.19 the driver reports each flip done at once, and
no command of such a flip waits for the device, so natemu cannot pace the guest; later ones pace it with a timer of their own. A cursor
image may be a blob too (its first 64 x 64 pixels, B8G8R8A8). Open: a guest program can make the renderer use any amount of the Mac's
memory, and make natemu and the renderer write without limit to natemu's standard error; a context whose process never answers holds up the
others for those 60 s. Neptune's part of the pinned virglrenderer lacks fixes that the fork's newer Neptune branch has, and any program in Windows
can reach these holes: a Direct3D 12 CPU descriptor handle is passed on unchecked, so the back end reads or writes at an address the guest chose
(only with D3DMetal, as DXMT has no Direct3D 12); an object id given to a second object keeps the first one's pointer under the new type, so a
call goes through a wrong function table; an object released while another ring is inside a call on it is used after it was freed; and a context
may make any number of rings, each with a thread and a buffer. The renderer runs as the user, without a sandbox, so
whoever takes it over has the user's rights on the Mac; [the guide](../guide/windows-3d.md) warns of it. The pin is older because it must match the
Windows driver, and the newer branch also changed the protocol between them; moving both is [next](../roadmap.md#3d-in-windows-and-older-windows). The framework builds the renderer, its drivers and the
guests (`tests/graphics`, [3D](../dev/testing.md#3d)). A guest needs Mesa 26.3.3 or later: Debian 13's 25.0.7 leaves KDE's screen off, and
26.1.6 crashes programs at their exit.
[The guide](../guide/graphics.md) says how to set one up and what works.

Without 3D the model is 2D only, one scanout: control queue 256, cursor queue 16; VERSION_1 and EDID; `GET_DISPLAY_INFO`, `GET_EDID`,
`RESOURCE_CREATE_2D` (B8G8R8X8, B8G8R8A8, X8R8G8B8, A8R8G8B8), `UNREF`, `ATTACH_BACKING`, `DETACH_BACKING`,
`SET_SCANOUT`, `TRANSFER_TO_HOST_2D`, `RESOURCE_FLUSH`, `UPDATE_CURSOR`, `MOVE_CURSOR`. `SET_SCANOUT` with resource 0
unbinds the scanout but keeps the last picture showing (in the viewer and in `snapshot`), as do a detach and an unref;
only a device reset returns to the fallback. A flush reads the rows into a scratch buffer first and then writes them
to the present object, so a canceled read publishes nothing; `Model::reset` publishes the fallback itself (no request
is in flight then). Resources are their guest
backing only: a transfer is a no-op beyond its checks, and a flush of the scanout's resource reads the flushed rows from
guest RAM into the **present object** (a shared object, below), which then is the picture `snapshot` and `framebuffer`
give. Caps: 1024 resources, 2^20 backing entries in all and 16384 per resource (QEMU's limit; Windows' viogpudo attaches
its whole 16 MiB segment to a smaller resource), a request's readable part at most 262176 bytes; over one,
`ERR_OUT_OF_MEMORY`. A cursor resource's fourth byte is alpha even in an X format (Linux makes every dumb buffer
B8G8R8X8). `set_display_size` (`VirtioGpu::set_size`, 64 to `max_width` x `max_height`, default 3840 x 2160) stores the
size, sets `EVENT_DISPLAY` and raises a configuration interrupt; the guest reads the new display info. A device reset
returns the picture to the fallback (`display_changed` with the fallback's mode, or disabled), and the owner forgets the
resources at its next request. Locks: the model's owner lock, then the virtio state lock, then the present writer's,
then the display's published state. With `debug.run.perf_log` the run ends with a `gpu {..}` line (flushes, bytes read,
transfers, cursor updates, display events). Checked by the `devices-display` cases `virtio-gpu`, `virtio-gpu-resize`,
`virtio-gpu-rebind`, `virtio-gpu-window`, the boot cases `fw-shell-natemu-virtio-gpu` and `fw-shell-natemu-virtio-gpu-window`, and by hand on Windows 10 with viogpudo (December 18,
2026: binds, follows `set_display_size`, hardware cursor with `HWCursor` = 1, disable and enable).

## Audio (`hda/`)

`[audio] device = "hda"`: an Intel HDA 1.0a controller as the ICH6's (`8086:2668`, rev 1, class `04:03:00`, subsystem
`1AF4:1100`) with one output stream (`GCAP` OSS 1, ISS 0, 64-bit), one codec and no input. It takes the lowest PCI slot
still free after the display and the tablet, and the INTx line after the tablet's (last in the placement order, so
turning it on moves nothing). BAR0 is 16 KiB (`Mem32`, 1-, 2- and 4-byte naturally aligned accesses; others read 0); a PCI Power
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
  for IOC ends at or before the published position. A batch stays under the copy's limits (1 MiB less a page, the span
  limit less two): a longer backlog (a list of tiny entries, a huge CBL) is fetched in several batches back to back,
  each publishing the position it reached. A copy refused with nothing stopping the stream is a descriptor error
  (DESE), never a retry at once. A stream more than one buffer behind skips to the position, plays
  silence for the gap and counts `late_fetch`. The BDL is read once per run (`LVI + 1` entries) at its start.
- **Stops.** RUN 1→0, SRST 0→1, CRST 1→0, a DPLBASE change and Bus Master off cancel a pending copy (and CORBCTL.RUN
  or RIRBCTL.DMAEN 1→0 the command copy); a copy already
  granted finishes first and the polled bit keeps its old value until it has (the lag), so the guest never sees a stop
  take effect while natemu still writes its memory.
- **Interrupts**: `Irqs::wired`, level, `GIE && ((SIS && SIE0) || (CIS && CIE))`, gated on INTX_DISABLE; an
  `Irqs::busy` guard held only while an interrupt can still come (a stream running with IOC, a CORB entry pending).
- **Output.** Played frames go to the audio ring (below) and, with `debug.io.audio_wav`, to a WAV writer thread
  (`hda/wav.rs`: silence from the first stream start where nothing played; one sink per path in the process). The
  stream thread only queues frames, under the writer's queue lock and outside the controller's; the writer makes its
  file calls with no lock held.
  `debug.run.counters` prints a `natemu-hda` JSON line: register accesses by name, verbs, frames, IOCs, late fetches,
  the longest lag and stream seconds.

## Shared objects (`shared.rs`)

Host-to-viewer memory: an unlinked POSIX shared-memory object natemu maps read-write and hands out once as a read-only
descriptor through the control API (`SCM_RIGHTS`). A common header of 32 bytes (magic `NTMSHM01`, kind, version,
header length, a sequence word), the header whole 16 KiB pages, then the data. Kind 1 is the audio ring: position
(frames ever written, stored with release after the data) as the sequence word, then epoch, running, rate, channels,
sample bytes and capacity (65536 frames); the layout is the [control API's `audio`](../guide/control-api.md#audio).
Kind 2 (version 1) is virtio-gpu's present object: a 64 KiB header, then the pixels at 65536 in rows `max_width x 4`
apart. Its header, after the common words: `enabled`, `width`, `height`, `format` (0 `x8r8g8b8`, 1 `b8g8r8x8`), `stride`,
the damage union (`since`, x, y, w, h: every flush published after sequence `since`; a new union starts when the old
one is older than 100 ms or covers the whole picture, or the mode changed), the cursor (`shape` counting image changes,
`visible`, the hot spot's `x` and `y`, `hot_x`, `hot_y`), `max_width`, `max_height`, and the 64 x 64 cursor image (B, G,
R, A) at 4096. The sequence word is a seqlock: odd while natemu writes the header (the owner thread at a flush or cursor change, the resetting thread at a device
reset, one at a time under the present object's writer lock; pixels are written by the owner thread only, before,
outside it, and may tear), even after; a reader takes a header only when `seq` was even and the same before and after
it. The layout is the [control API's `framebuffer`](../guide/control-api.md). natemu never waits for a reader.

## Input, platform devices

- **PS/2** (`ps2.rs`, `ps2/`): an 8042 at 60H/64H with a keyboard (set 2) and mouse, IRQ 1 and 12, installed only with
  `machine.ps2`; with it, port 64H FEH is the 8042's reset. Host input (`Ps2Input`) queues from any thread and drives
  the IRQ from the caller, so a key reaches a vCPU halted in HLT. `keyboard`/`mouse` lose what does not fit; the control
  API uses `try_*`/`wait_*`, which queue whole keys or packets or nothing and retry when the guest reads 60H.
- **Tablet** (`virtio/input.rs`, `machine.tablet`, default off): a virtio-input device (ID 18) on virtio-PCI only, with
  QEMU's virtio-tablet identity (bus 6, vendor 0627H, product 3, version 2) so the guest's stock driver (Linux
  `virtio_input`, Windows `vioinput`) runs it: ABS_X/ABS_Y 0-32767, left, right and middle buttons, REL_WHEEL. It sits at
  the lowest PCI slot free after the display and takes its INTx line after every other function's, so turning it on
  moves nothing. Queue 0 carries events (8 bytes each), one report delivered whole or not at all and ending with
  SYN_REPORT; queue 1 (status, LEDs) is read and ignored. A position of exactly (0, 0) goes out as units (1, 0): Windows'
  `vioinput` ignored (0, 0), and with (1, 0) its pointer reaches the corner (checked December 18, 2026). Live means the driver set DRIVER_OK; every start and reset bumps
  a change counter, which `TabletInput` reports and waits on.
- **pvpanic** (`pvpanic.rs`): port 505H, QEMU's contract; PANICKED ends the run `Power(4)` after the usual quiesce;
  CRASH_LOADED is counted and the run continues.
- **SMBIOS 3.0** (`boot.rs`): entry point in a read-only legacy ROM page at F0000H, built only for a bzImage direct boot.
- **EL1 resident port mirrors** (`ResidentPorts` in `GLOBAL_VA + cache::PORTS`, `execution/ports.rs` `ports::local`): hot
  side-effect-free port paths are served inside EL1 without a host VM-exit when their device is installed — ACPI PM timer
  (`0xb008..=0xb00b` reads + ignored writes, `0xb004..=0xb005` `PM1a_CNT` reads, `0xb040` reset-reg read, no-8042 `0x64`
  read), CMOS/RTC (`0x70` reads/writes and `0x71` reads for all registers except Status C via seqlock + shared index,
  falling back to host on `0x71` writes, Status C, wide accesses, or due timer edges), PS/2 status (`0x64` read), and PIC
  ELCR (`0x4d0..=0x4d1` reads). I/O permission checks and `DR0–3` I/O watchpoints still run first.
- Others: debugcon, debug-exit, RTC, PIT, PIC, IOAPIC, fw_cfg, PM (see their module headers).

## Control API internals (`control/`)

The wire format and methods are the [guide](../guide/control-api.md); `control/protocol.rs` is the schema. `serve` binds a
0600 socket inside a fresh 0700 folder and renames it into place; one listener thread, at most `MAX_CLIENTS`; each
connection has a reader and a writer thread, the writer with a send timeout and an `OUTPUT_CAP` on queued bytes, so a
client that stops reading is dropped and never blocks the server. The server holds an `Irqs::busy` guard so a guest idle
in HLT waiting for input is not ended as idle. A disconnect releases held keys and buttons. `control/input.rs` turns input
events into 8042 bytes or tablet reports with flow control: one delivery thread per device (keyboard, mouse, tablet).
Positions are latest-wins: one pending position, which never waits; buttons and the wheel go to the device of each
client's last pointer event (a position the tablet took, or `pointer_motion`), each tablet report carrying that client's
position; held buttons are counted per device, and a driver restart (a new change count) forgets the tablet's and routes
every client back to PS/2. With a tablet, one thread follows its change counter and sends `tablet_changed` when liveness
changes, at most once per 50 ms. With a display, one thread follows the change counter and sends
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
- virtio-gpu: one scanout; the viewer rescales the whole window when the guest flushed
  anything (not only the damaged part), and its present-object path has unit tests but no automated run against a live
  VM yet.
- NVMe and IDE are not built (multi-BAR PCI exists for them).
- IPv6 and a separate contained network process are not built.
- qcow2 images are not written compressed (compressed ones are read).
