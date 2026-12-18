# virtio-gpu 2D: design

Status: draft, revised December 18, 2026 after an independent review (accept with fixes; its blockers and the
reconciled control API are folded in). One of four parallel desktop-device designs: virtio tablet
(`2026-12-18-virtio-tablet-design.md`), virtio-gpu 2D (this), HDA playback (`2026-12-18-hda-audio-design.md`), 64-bit
PCI window (`2026-12-18-pci-64bit-window-design.md`). Code citations are to branch `desktop-devices` at `c3059cd9`.
Claims about guests carry a tag: **[source]** (read in the named source), **[inferred]** (follows from sources, not
run), **[hypothesis]** (the prototype checks it).

## 1. Intent

Today the guest's picture comes from a Bochs display. The guest draws into a mapped BAR, and nobody tells the host what
changed. The viewer therefore compares the whole picture 20 to 60 times a second, and the window follows the guest's
mode, never the other way round. A virtio-gpu device in 2D mode (OASIS virtio 1.2, §5.7 "GPU Device") fixes the three
things users notice: the guest takes the window's size, the viewer does nothing while the picture is still, and the
mouse pointer is a hardware cursor the viewer draws.

**Goals.** `[display] device = "virtio-gpu"` beside `"bochs"` (Bochs stays the default):
- the guest follows the viewer window's size (Linux virtio_gpu DRM, Windows 10/11 viogpudo);
- the viewer copies and rescales only what the guest flushed, and does no work while the picture is still (presenting
  to the window stays whole-window, as today: Core Animation takes the whole image);
- a hardware cursor (cursor queue), drawn by the viewer;
- EDID (`VIRTIO_GPU_F_EDID`) describing the current size;
- 4K (3840 x 2160) without a big BAR: 2D resources live in guest RAM;
- firmware boots still show the OVMF boot screens and Windows' boot picture.

**Non-goals (this round).** 3D (virgl, contexts, capsets), blob resources and `SET_SCANOUT_BLOB` (owner: a live mapping
inside a BAR waits for 3D), more than one scanout shipped (structures take an index; only scanout 0 is offered), VNC,
clipboard.

**Anti-goals.** No GPL/LGPL code copied or adapted (QEMU and Linux are behaviour references only). Launch-file keys
only. No host copy of every resource (host memory must not grow with what the guest allocates). No guest RAM mapped
into the viewer process.

## 2. Current state (natemu, branch `desktop-devices`)

- **The display is Bochs only.** `[display]` builds one `Display` function, vendor 1234H device 1111H, class 0380H
  (`crates/host/src/display/mod.rs:1-17`, `display/bochs.rs:40-46`), placed at the lowest free slot with no interrupt
  line (`crates/host/src/linux.rs:407-430`, `:462-465`) and built at `linux.rs:1046-1052`. BAR0 is mapped device memory
  of `vram_mib` (4 to 64 MiB, `display/mod.rs:45-46`); BAR2 holds the EDID at 000H and DISPI registers at 500H; the VGA
  port area 400H-41FH reads 0 (`display/bochs.rs:15-16`, `:67-72`). The owner deferred virtio-gpu on November 24
  (`docs/design/decisions.md:192-194`; `docs/design/devices.md:121`, `:153`).
- **The mode** is published under one lock with a change counter (`display/mod.rs:263-279`); `wait_change` lets the
  control server follow it (`:231-238`). `Spec::check` requires two frames of the preferred size in VRAM (`:79-85`). The
  snapshot cap is 2560 x 1600 (`:152`); the 64-bit window design raises it to 3840 x 2160, and this design relies on
  that change instead of solving it again.
- **EDID**: `edid::block(w, h)` builds a 128-byte EDID with `w x h` preferred (`display/edid.rs:103`); `fits` accepts up
  to 4095 per side, and 3840 x 2160 is among its tested sizes (`:98`, `:199`).
- **Control API.** `framebuffer` answers the mode with the VRAM's read-only descriptor (`crates/host/src/control/mod.rs:662-669`);
  one thread sends `display_changed` at most every 50 ms (`:59-60`, `:323-344`).
- **Viewer.** Maps the descriptor (`crates/viewer/src/picture.rs:55-65`), compares the visible picture with the last copy
  word for word (`picture.rs:69-83`) every 16.7 ms, or every 50 ms after a second of quiet (`crates/viewer/src/app.rs:20-24`,
  `:416-444`), and resizes the window to each new mode (`app.rs:473-483`).
- **virtio.** Devices on owned buffers implement `Model` (`crates/host/src/virtio/model.rs:59-88`): the owner hands the
  model a chain's readable bytes and copies its reply; "a model never sees guest memory or a guest address" (`:1-4`).
  Device configuration is read-only (`:66`, `virtio/mod.rs:1324-1335`). A configuration-change interrupt is raised only
  on device failure (`virtio/mod.rs:1124-1135`). Copies go through `Virtio::copy` (`virtio/mod.rs:1430-1442`) to
  `Backing::copy_guest_windowless`, whose read-only batches "touch no marks" (`crates/host/src/execution/io.rs:711`): no
  vCPU is posted, rung or waited for, and `resolve` re-checks every span against installed RAM on each batch. A batch
  holds at most 1 MiB and `MAX_SPANS` spans (`io.rs:13`, `:17`). `GuestRam::range` validates GPAs without reading them
  (`virtio/mod.rs:739-743`).
- **virtio-PCI** puts every virtio structure in BAR0, the function's only BAR (`crates/host/src/virtio/pci.rs:1-3`,
  `:64-65`, `:528`). Firmware boots use `pci_firmware`, whose Subsystem ID OVMF's Virtio10Dxe needs (`linux.rs:1109`).
- **Mapped device memory**: at most 8 regions, 256 MiB together (`crates/abi/src/execution.rs:218-220`). String
  instructions to mapped device memory run element by element (`docs/design/memory.md:170-173`).
- **Tests.** `devices-display` boots an initramfs with the stock `bochs` module and `kms_pattern`, read back through the
  control API (`tests/devices/family.toml:157-190`, `tests/devices/run_display.py:1-30`). The `desktop` bench suite runs
  KDE Plasma 6 on Wayland on the Bochs display (`tests/bench/family.toml:983-1003`; the device is hard-coded at
  `tests/bench/run_desktop.py:162`).
- **Debian's kernel** (6.12.107+deb13, the framework's `debian-kernel-deb`): `CONFIG_DRM_VIRTIO_GPU=m`,
  `CONFIG_DRM_VIRTIO_GPU_KMS=y`, `CONFIG_DRM_BOCHS=m`, `CONFIG_VIRTIO_PCI=y` **[source: the package's /boot/config]**.
  virtio-gpu is a module: initramfs cases ship `virtio-gpu.ko` and its DRM dependencies, as `run_display.py` ships
  `bochs.ko`; the desktop image installs the whole kernel package, so udev loads it there.
- **qcow2 overlays** work on any bus, SATA included: `backing` names the base, opened read-only with a shared lock; a
  missing overlay is created (`docs/guide/configuration.md:540-563`).
- **Shared memory to the viewer.** `crates/host/src/shared.rs` does not exist yet. The HDA change creates it (an
  unlinked POSIX shm object, a read-only descriptor for clients, a header with one helper magic, then kind, version and a
  sequence word) and lands first; this design builds on it.

## 3. Approaches

### 3.1 Device shape: plain virtio-gpu-pci or VGA-compatible

- **A. Plain virtio-gpu-pci** (1AF4:1050, class 0380H). Simplest. But OVMF's VirtioGpuDxe offers only a Blt GOP
  (`PixelBltOnly`, edk2 `OvmfPkg/VirtioGpuDxe/Gop.c:262`) **[source]**; viogpudo on a non-VGA function skips
  `DxgkCbAcquirePostDisplayOwnership` and refuses `SystemDisplayEnable` (viogpudo.cpp:184, :1946) **[source]**. Windows
  would boot blind until its driver loads, and may not boot **[hypothesis, reported by QEMU users]**. Adding a plain
  virtio-gpu beside the Bochs function gives Windows two adapters (Basic Display on the firmware picture, viogpudo as a
  second monitor), which is worse.
- **B. VGA-compatible, the virtio-vga idea** (1AF4:1050, class 030000H): BAR0 a linear framebuffer, BAR2 the Bochs
  registers, the virtio structures in BAR4 (natemu's choice; drivers follow the capabilities, so this need not be QEMU's
  layout). OVMF's Virtio10Dxe leaves exactly this device to QemuVideoDxe (`OvmfPkg/Virtio10Dxe/Virtio10.c:1029-1039`)
  **[source]**, which drives it through the Bochs MMIO BAR2 (`OvmfPkg/QemuVideoDxe/Driver.c:60-64`, `:321`)
  **[source]**: a linear GOP and boot screens as today. viogpudo treats a VGA-subclass 1050 as its VGA device and takes
  the firmware framebuffer (viogpudo.cpp:96-98, :184-216) **[source]**.
- **Pick B, one shape for every boot.** It is the shape Windows needs, it reuses the Bochs code, and a kernel boot loses
  nothing (Linux binds virtio_gpu by ID). The fallback framebuffer is small (default 16 MiB); 4K comes from virtio
  resources.

**How the function is built: a composite function (pick) or BARs supplied by the model.** Model-supplied BARs would
teach `Model` about PCI BARs and mapped memory, which no other model needs, and would route BAR2's Bochs registers
through the virtio state lock. A composite function in `display/` instead holds the existing Bochs parts (BAR0 mapped,
BAR2 emulated) and the virtio `PciFunction`, and routes `bar_access`, `mapped` and `bar_requests` by BAR number. The
transport then needs one change, which BAR holds its structures (named in its capabilities); `Model` stays
PCI-agnostic; the Bochs code is reused whole. The composite owns the one configuration space (class, the Bochs BARs,
the transport's BAR and capabilities). Pick the composite.

### 3.2 Where resources live and how the viewer gets the scanout

- **A. Host copy per resource (QEMU's way), one present buffer.** Host memory grows with what the guest allocates (a
  4K swapchain is 3 x 33 MB plus cursors), so it needs a budget, and every transferred byte is copied twice.
- **B. One shared-memory object per resource, handed to the viewer.** Page flips are free, but many descriptors cross
  the socket, the viewer tracks resource lifetimes, and host memory grows as in A.
- **C. Resources describe guest backing; one present buffer per scanout (pick).** A resource is its format, size and
  backing list (GPAs and lengths, as numbers). `TRANSFER_TO_HOST_2D` only validates. `RESOURCE_FLUSH` reads the flushed
  rectangle from guest RAM (windowless read-only copies) into the scanout's present buffer, a shared object the viewer
  maps read-only. `SET_SCANOUT` marks the scanout *needs all*: the next flush that touches it reads the whole scanout
  rectangle, whatever its own rectangle, so a partial flush after binding never leaves the previous resource's pixels.
  Host memory is the present buffer per scanout (sized by `max_width x max_height`) plus backing lists; each byte moves
  once per flush.
- **Stated deviations from the specification's host copy.** (1) A flush shows the backing as it is at flush time, not
  at the transfer: a guest that writes backing between the two shows the newer picture (Bochs does the same). (2) A
  flush after `RESOURCE_DETACH_BACKING`, or of a resource whose backing no longer covers it, reads nothing: the present
  buffer keeps its last picture, where a host copy would still show the transferred one. Linux, viogpudo and OVMF never
  flush a detached resource **[source, section 5]**.
- Rejected: mapping guest RAM into the viewer (isolation); pixels over the socket (a 4K frame is 33 MB).

### 3.3 How damage and cursor reach the viewer

- **A. A JSON notification per flush and cursor move**: up to hundreds of lines a second per client through the writer
  threads.
- **B. A header in the present object, under a seqlock (pick).** One sequence word; the viewer's frame tick reads it,
  and an unchanged value means no work. Damage is one bounding rectangle (section 4.5), not a ring of rectangles: Linux
  compositors flip, so most flushes are the whole plane anyway, and presenting is whole-window, so a list would save
  only part of a copy the bounding rectangle already avoids. Nothing that matters is lost.

### 3.4 How the window size reaches the device

The control method `set_display_size` (section 4.6). The viewer sends it, debounced (about 150 ms after the last resize
event), only when `query_status` says the display is resizable. The host stores the size for scanout 0, sets
`VIRTIO_GPU_EVENT_DISPLAY` in `events_read` and raises a configuration interrupt; the guest driver asks for display info
and EDID again and the guest's own software picks the mode (section 5).

## 4. The design

### 4.1 Device

- PCI 1AF4:1050, revision 1, class 030000H (VGA). Subsystem: the transport's existing rule (kernel boots as today;
  firmware boots `pci_firmware`'s 40H + 16 = 0050H, which viogpudo matches through the INF's plain
  `PCI\VEN_1AF4&DEV_1050`, ISO 0.1.302 `viogpudo.inf:38` **[source]**).
- BAR0: fallback framebuffer, mapped device memory, `vram_mib`. BAR2: 4 KiB, `bochs::Registers` unchanged; its EDID
  stays the launch size (only OVMF reads it). BAR4: the virtio structures and MSI-X (32 KiB as today). An INTx line as
  every virtio function has.
- **Which picture shows.** The fallback (Bochs mode) until the first flush after a `SET_SCANOUT` with a nonzero
  resource on scanout 0 (switching at that flush, which reads the whole scanout because of *needs all*, avoids a black
  frame); the virtio picture from then on; the fallback again after a device reset. viogpudo's bug-check path relies on
  that last rule (`SystemDisplayEnable` -> `ResetToVgaMode`: `SET_SCANOUT` 0, device reset, then writes to the firmware
  framebuffer) **[source: viogpudo.cpp:1946-1960, :3653-3658]**.
- Features: VERSION_1 and `VIRTIO_GPU_F_EDID` (bit 1). Not offered: VIRGL, RESOURCE_UUID, RESOURCE_BLOB, CONTEXT_INIT,
  INDIRECT_DESC, EVENT_IDX, ACCESS_PLATFORM.
- Configuration: `events_read` (read-only), `events_clear` (write 1s to clear), `num_scanouts` = 1, `num_capsets` = 0.
- Queues: control queue 256 (DeviceReads, writable reply), cursor queue 16 (DeviceReads, no reply).

### 4.2 Commands

A control request is a 24-byte header (type, flags, fence_id, ctx_id, ring_idx) and a body. Replies echo
`VIRTIO_GPU_FLAG_FENCE` and `fence_id`; the device completes in order and synchronously, so a fence is done with its
reply.

| Command | Handling |
| --- | --- |
| `GET_DISPLAY_INFO` | scanout 0: enabled, `0, 0, w, h` of the requested (or launch) size; others disabled |
| `GET_EDID` | `edid::block(w, h)` of that size, in the 1024-byte field |
| `RESOURCE_CREATE_2D` | id nonzero and unused; format B8G8R8X8, B8G8R8A8, X8R8G8B8 or A8R8G8B8 (the two byte orders the viewer shows); sides 1 to 16384 |
| `RESOURCE_ATTACH_BACKING` | entries read whole (up to the caps below), each inside installed RAM (`GuestRam::range`); stored as numbers |
| `RESOURCE_DETACH_BACKING`, `RESOURCE_UNREF` | drop; a scanout or cursor that used the resource keeps its last picture (deviation 2) |
| `SET_SCANOUT` | resource 0 disables. Otherwise the rectangle must lie inside the resource **and within `max_width x max_height`**; if not, `ERR_INVALID_PARAMETER` and the scanout keeps its previous state. Marks the scanout *needs all*; shows nothing new until the next flush |
| `TRANSFER_TO_HOST_2D` | validates rectangle, resource and backing size; `offset` must equal `y * stride + x * 4` (all three guest drivers send that) |
| `RESOURCE_FLUSH` | for each scanout showing the resource: the rectangle intersected with the scanout (the whole scanout if *needs all*, which it then clears), read row pieces from backing into the present buffer, then publish (4.5) |
| `UPDATE_CURSOR`, `MOVE_CURSOR` (cursor queue) | update reads the 64 x 64 cursor resource into the header; move only moves; resource 0 hides |

Everything else (capsets, contexts, 3D, blob, UUID, `SET_SCANOUT_BLOB`) answers `ERR_UNSPEC`; bad ids
`ERR_INVALID_RESOURCE_ID` / `ERR_INVALID_SCANOUT_ID`; bad rectangles or formats `ERR_INVALID_PARAMETER`; a cap
`ERR_OUT_OF_MEMORY`. A chain too short for its header fails the device, as every model does. Struct layouts may be
adapted from crosvm's `devices/src/virtio/gpu/protocol.rs` (BSD-3) or virtio-win's `viogpu/common/viogpu.h` (BSD-3),
with provenance in the file header.

**Caps that bound host memory.** At most 1024 live resources; at most 2^20 backing entries over all resources (16 MiB of
lists), per resource at most `ceil(bytes / 4096) + 1`; backing must cover `stride x height`. One present object per
scanout: 64 KiB header + `max_width x max_height x 4` (33 MB at the default 3840 x 2160, touched lazily, whether or not
a viewer attaches; one sentence in the configuration guide). Its row stride is fixed at `max_width x 4`, so a mode change
never re-lays pixels.

### 4.3 Reading guest backing safely

Flush builds `Transfer::Read` spans (one per row piece per backing entry), batched to `MAX_BYTES` and `MAX_SPANS`, and
copies them through `Virtio::copy` with the request's identity, so a reset cancels the next batch like any request's.
Each read lands in the present buffer directly (the owner thread is its only writer). This is the existing windowless
path: a read-only batch has no written pages, posts nobody and waits for no vCPU (`io.rs:711`); `resolve` re-checks each
span. No vCPU pause is needed: a row the guest rewrites meanwhile may show part old, part new, as Bochs scan-out does,
and the next flush heals it. Before publishing (4.5) the owner checks that the request's incarnation is still current: a
granted copy always completes (`virtio/mod.rs:1436`), but a flush overtaken by a reset must not publish its damage; the
owner publishes the reset instead (4.4). The rule "a device never holds guest addresses"
(`virtio/README.md`) gets one stated exception: a resource keeps its backing GPAs as numbers across requests (the
protocol requires it; the queues' GPAs are already kept so); no pointer is kept, and every use is revalidated.

### 4.4 Threading, model changes, reset

- The device is a `Model` on the usual owner thread. Three additions, small and shared: `Model::config_write(offset,
  bytes)` (default: ignore; the tablet change lands it, and this design uses it), `ModelPort::config_changed()` (sets the
  ISR's configuration bit and sends the configuration vector, as `Virtio::fail` does, `virtio/mod.rs:1124-1135`), and a
  guest reader for `Model::request` (read-only copies of GPAs through `Virtio::copy` for that request's identity).
- A full 4K flush is about 33 MB of reads on the owner thread (milliseconds); cursor commands wait behind it. A second
  owner for the cursor queue is the lever if cursor lag shows.
- `set_display_size` runs on the control thread: it updates the requested size under the model's lock and calls
  `config_changed`; it never touches guest memory.
- **One writer.** The owner thread is the only writer of the present object, header and pixels. Device reset
  (`Model::reset`, under the state lock) only records: it bumps the model's incarnation, clears `events_read` and
  rings the owner. The owner, on its next pass, sees the new incarnation, forgets resources and scanouts, returns the
  picture to the fallback, and publishes once (4.5) with `enabled` = 0 and the cursor hidden. The helper's `kind` never
  changes: `enabled` = 0 is how the header says the virtio picture is gone. The requested size stays. Power-off drain:
  nothing to drain.

### 4.5 Present object (kind `present`, version 1)

Built on `shared.rs` (helper magic, `kind`, `version`, `seq`). Header 64 KiB; pixels at 65536, rows `max_width x 4`
apart. Header fields after the helper's: `enabled`, `width`, `height`, `format` (`x8r8g8b8` or `b8g8r8x8`), damage
`{since, x, y, w, h}`, cursor `{shape, visible, x, y, hot_x, hot_y}` and the 64 x 64 x 4 cursor image.

**Damage.** One bounding rectangle: the union of every flush published after sequence `since`, where `since` is the
last sequence published before the current union began. The host starts a new union (`since` = the current `seq`, the
rectangle = this flush) when the old one began more than 100 ms ago or already covers the whole picture; otherwise it
grows the union. A reader whose last used sequence is `since` or later needs only the rectangle; so a viewer polling at
least ten times a second never redraws everything at a union restart, and one that fell further behind does. A union
over-draws a little and never misses a changed pixel.

**Writer (the owner thread only, 4.4), one publication.** (1) For a flush, read the pixels into the pixel area
(outside the lock). (2) Store `seq` + 1, odd (release). (3) Write the mode, `enabled`, damage and cursor fields, and the
image on a shape change. (4) Store `seq` + 2, even (release). A cursor move, a mode change or a reset is steps 2-4 alone.

**Reader (viewer, each frame tick).**
1. `s1` = load `seq` (acquire). If `s1` equals the last sequence it used and the window size did not change: done.
2. If `s1` is odd: go back to 1 (a few times at most in this tick; otherwise skip the tick).
3. Copy the header fields it needs into its own memory: `kind`, `version`, mode, damage, cursor fields, and the image
   only if `shape` changed.
4. Acquire fence, then load `seq` again. If it differs from `s1`, go back to 1.
5. If `kind`/`version` are not `present`/1, stop using the object. If `enabled` is 0, the virtio picture is gone:
   ask `framebuffer` again (it hands the fallback) and stop. If the mode changed, or there is no last used sequence,
   or it is before `since`, the area to update is the whole picture; else the damage rectangle.
6. Copy that area's pixels from the pixel area into its kept picture (pixels may tear; the next flush heals them),
   rescale that part, apply the cursor rule (4.6), present. Remember `s1` as the last used sequence.

A unit test runs a reader thread against a writer that restarts the union, changes the cursor shape and changes the
mode as fast as it can, and checks that the reader never uses a half-written header.

### 4.6 Control API (protocol 1, additions only; the reconciled set)

- `query_status.devices`: `ps2` (as today); `display` (as today, the mode or `null`; the mode gains `kind` and `version`
  when it describes the present object); `display_resizable` (bool, only with a display; false for Bochs); `tablet` (the
  tablet design's: absent without the device, else `false` or `true` by liveness).
- `set_display_size {"width": W, "height": H}` -> `{}`. No scanout parameter until a second scanout ships. Errors: -32001
  `{"device":"display"}` without a display, -32001 `{"device":"virtio-gpu"}` on Bochs; -32602 with the limits in `data`
  outside 64..`max_width` or 64..`max_height`, or when `edid::fits` refuses; -32002 while stopping. Repeating the current
  size changes nothing. The viewer sends its window size in pixels divided by `--scale`.
- `framebuffer`: the fallback as today; in virtio mode the present object's descriptor with `"kind":"present",
  "version":1`, `offset` 65536, `stride` `max_width x 4`, `size` the object's length. The HDA design's `audio` answers
  with the same two members.
- `display_changed`: the mode gains `kind`/`version`. The guide's "the descriptor stays the same object" becomes "while
  `kind` stays the same"; a client asks `framebuffer` again when it changes.
- `snapshot`: reads whichever picture shows, up to 3840 x 2160 once the 64-bit window design's cap lands.
- Input: `send_input`'s `pointer_position` (0..1 across the picture now shown, the rectangle `picture::fit` gives for the
  mode on screen), `tablet_changed {"live": bool}` and the routing rules are the tablet design's, unchanged. A resize
  needs nothing more: the next position maps through the new `fit`, and until the guest takes the new size the shown
  mode is still the old one.
- **One pointer and cursor rule** (also in the tablet design): in absolute mode with a visible hardware cursor, the
  viewer sets the Mac pointer to the header's cursor image and hot spot and ignores the header's position (no lag); in
  captured mode it draws the image at the header's position; with no hardware cursor (Windows by default) it hides the
  Mac pointer inside the picture, as the tablet design says.

### 4.7 Code layout

- `crates/host/src/display/virtio_gpu.rs`: the model, commands, caps, present writer.
- `crates/host/src/display/mod.rs`: `Display` gains the picture source (fallback BAR0 or present object), `kind` and
  `set_size`; the composite PCI function (3.1) lives beside it. The control server keeps one `Display` handle.
- `crates/host/src/virtio/pci.rs`: which BAR holds the structures (0 for every existing device, 4 here).
- `crates/host/src/virtio/model.rs`: the three additions of 4.4.
- `crates/host/src/linux.rs`: with `virtio-gpu`, `Kind::Display` gets an interrupt line and an owner thread.
- Viewer: `picture.rs` reads the header (4.5); `app.rs` skips a tick whose `seq` did not move, updates only the damage
  rectangle in its kept picture, applies the cursor rule, sends `set_display_size` on resize, and keeps the user's window
  size once the display is resizable (only the first mode sizes the window).

### 4.8 Launch keys

`[display] device = "virtio-gpu"`. `width`, `height`: the size reported until a client sets one, and the fallback's
EDID size (default 1024 x 768). `vram_mib`: the fallback framebuffer, default 16 for this device; `Spec::check`'s rule
applies unchanged to `width x height` (two frames must fit), so a larger launch size needs more `vram_mib`. New
`max_width`, `max_height` (default 3840 x 2160; each at least `width`/`height` and an EDID-describable mode): the
largest size `set_display_size` and `SET_SCANOUT` accept, and the present object's size. No debug keys. A `--perf-log`
line `gpu {...}` counts flushes, bytes read, transfers, cursor updates and display events.

### 4.9 Docs to update in the same change

`docs/design/devices.md` (Display, open items, the GPA exception), `crates/host/src/virtio/README.md`,
`docs/guide/configuration.md` (keys, errors, limits, present-object memory), `docs/guide/control-api.md`,
`docs/guide/viewer.md`, and `docs/dev/benchmarks.md` if a bench case is added.

## 5. Guest driver facts

**Linux virtio_gpu (6.12; behaviour reference only):**
- Refuses a device without VERSION_1 (`virtgpu_kms.c:129`); reads `num_scanouts` (capped at 16), asks EDIDs (if
  negotiated) and display info at probe, waiting up to 5 s (`:224-254`) **[source]**.
- On a configuration interrupt with `VIRTIO_GPU_EVENT_DISPLAY`: asks EDIDs and display info again, raises a DRM hotplug
  event, writes `events_clear` (`virtgpu_kms.c:40-56`) **[source]**.
- Modes: the EDID's when there is one; otherwise all standard modes up to 8192 plus a CVT mode of the display info's size
  marked preferred (`virtgpu_display.c:159-186`) **[source]**. So the EDID must name the new size as preferred.
- Plane update: transfer of the merged damage of dumb buffers, `SET_SCANOUT` when the framebuffer or source changes,
  then one `RESOURCE_FLUSH` of the damage (`virtgpu_plane.c:271-316`, master) **[source]**; a dumb-buffer flip ignores
  damage clips, so a flip transfers and flushes the whole plane (`:118-127`) **[source]**. Cursor: transfer then
  `UPDATE_CURSOR` on a new image, `MOVE_CURSOR` otherwise (`:470-512`) **[source]**.
- Transfer offsets come from the plane rectangle and pitch only, so a framebuffer at a nonzero `offsets[0]` inside a
  buffer (as `kms_pattern` sets, `tests/devices/kms_pattern.c:136`) is not shown at that offset **[inferred]**: the
  virtio-gpu case uses a variant with offset 0.
- A VGA-class function becomes the boot VGA device (`pci_fixup_video`, `VGA_ARB=y`) **[inferred]**: harmless, but the
  probe case's expected dmesg changes.
- Whether KWin 6.3 (Debian 13) re-applies the preferred mode after the hotplug event: KDE bug 477985 shows KWin acting on
  virtio-gpu resize events in 2023 **[hypothesis]**. Regression cases use our own guest program.

**Windows viogpudo** (virtio-win, BSD-3, `viogpu/viogpudo/viogpudo.cpp`, master):
- Requires VERSION_1, accepts ACCESS_PLATFORM if offered (`:2410-2416`) **[source]**.
- VGA subclass: takes the firmware framebuffer (`:184-216`) **[source]**, and reports its child as always connected
  (`HpdAwarenessAlwaysConnected`, `:376`) **[source]**: a resize therefore rests on the user-mode helper alone.
- Commands: `GET_DISPLAY_INFO`, `GET_EDID` (if F_EDID), `RESOURCE_CREATE_2D`, `ATTACH_BACKING` (one entry per 4 KiB page,
  `:4058-4081`), `SET_SCANOUT`, then `TRANSFER_TO_HOST_2D` + `RESOURCE_FLUSH` of one rectangle per present (the union of
  dirty and move rectangles, `:2880-2922`), `DETACH_BACKING`, `UNREF` (`common/viogpu_queue.cpp:221-489`) **[source]**.
  It never flushes a detached resource **[source, same files]**.
- Resize: on the display event it re-reads display info into a custom mode, reports the child connected and signals a
  resolution event (`:3783-3815`, `:3553-3568`); the user-mode helper `viogpuap`, started per session by the `vgpusrv`
  service, applies it (`viogpuap/GpuAdapter.cpp:147`, `:251-261`) **[source]**. The INF installs no service (ISO 0.1.302
  `viogpudo/2k22/amd64/viogpudo.inf`, which `w10/amd64` links to) **[source]**. `vgpusrv.exe -i` registers it
  (`viogpusc/viogpusc.cpp:60`) **[source]** with the path it ran from, so copy `vgpusrv.exe` and `viogpuap.exe` to the
  disk first. `FlexResolution` = 1 (INF line 72) lets any size through **[source]**.
- Hardware cursor: implemented (`:2994-3090`) but off by default (`HWCursor` = 0, INF line 71) **[source]**: Windows
  draws a software cursor unless that value is set to 1.

**OVMF.** `OvmfPkgX64` includes VirtioGpuDxe (`OvmfPkgX64.fdf:310`, `OvmfPkgX64.dsc:1007`, edk2 master) **[source]**; it
polls, offers a Blt-only GOP and takes its first mode from display info (`Gop.c:195-275`) **[source]**. With the VGA
shape, Virtio10Dxe leaves the device to QemuVideoDxe (3.1) **[source]**, so boot screens use the Bochs path natemu
already serves. Whether the owner's `OVMF.fd` contains QemuVideoDxe's 1AF4:1050 entry **[hypothesis]**: the entry dates
from 2016; the firmware case in 7 checks it.

## 6. Expected performance against Bochs (hypotheses)

| Hypothesis | Why | Measured by |
| --- | --- | --- |
| Guest CPU per frame falls | the compositor copies into guest RAM, not into mapped device memory, where string instructions run element by element (`memory.md:170-173`) | the `desktop-kde` bench case with each display device on the M4: KWin frames per second and resident buckets per phase |
| A frame costs one exit | one notification per plane update, completion by MSI-X without an exit | `--perf-log` exit counters divided by the `gpu` line's flushes, same case |
| Host copies only damage, except on flips | flush reads the damaged rows; a dumb-buffer flip reads the full plane | `gpu` line: bytes read per flush, per phase |
| Viewer idle CPU near zero | one header word per tick instead of a whole-picture compare at 20 Hz | an experiment on the M2 Max in a GUI session (the viewer's rusage over a fixed idle and typing script against the desktop guest), labelled an experiment until a bench case exists |
| 4K at a usable rate | 33 MB per full flush through 1 MiB windowless batches | the `gpu` line's flush time at 3840 x 2160 in the same case |

If flips dominate, the lever is 3.2 B for scanout resources only; measure before choosing.

## 7. Prove first, then regression cases

**Prototype 1, Linux kernel boot (config event, guest reads, present object).** The `devices-display` initramfs with
`virtio-gpu.ko` and its dependencies; `kms_pattern` with offset 0 and a mode that listens for hotplug uevents and sets
the connector's new preferred mode. Shows: the pattern through `framebuffer` and `snapshot`; `set_display_size 1600 900`
leads to the new mode in the guest and `display_changed`; `seq` moves only on publications.

**Prototype 2, Debian desktop.** The `desktop` bench input (`tools/bench/desktop`, KDE Plasma 6). Making
`run_desktop.py`'s display device a parameter is a test-framework change (re-run what it can weaken). The by-hand look
with the viewer needs a VM that stays up: a launch of a clone of the bench's root disk under
`python3 tools/vmlock.py shared target/release/natemu --config ...`. Shows: the session draws, the cursor shows, resizing
the window resizes the session (or the KWin hypothesis fails and is recorded).

**Prototype 3, Windows: an experiment, and its numbers are experiments (the orchestrator's ruling from the owner's
words).**
- It runs in its own folder outside the owner's VM folder, `<run>/gpu-proof/windows/`, where `<run>` is the owner's
  machine-local natemu run folder (never written into git). First copy `<run>/vms/windows/nvram.bin` into it.
- Its `vm.toml` has the owner's device set, with absolute paths:

```toml
[machine]
ram = "8G"
vcpus = 8
[engine]
compile_cache = "<run>/gpu-proof/windows/cache.raw"
[serial]
stdin = true
[boot.uefi]
image = "<run>/resources/OVMF.fd"
nvram = "<run>/gpu-proof/windows/nvram.bin"
[[disk]]
id = "virtio"
path = "<virtio-win ISO>"                      # the owner's virtio-win-0.1.302.iso, machine-local path
media = "cdrom"
readonly = true
[[disk]]
id = "root"
bus = "sata"
path = "<run>/gpu-proof/windows/root.qcow2"   # created at the first launch
backing = "<run>/vms/windows/disk.raw"        # opened read-only, never written
[[nic]]
id = "net0"
[[rng]]
id = "rng0"
[display]
device = "bochs"                               # first boot; "virtio-gpu" from the second
width = 1024
height = 768
[control]
socket = "<run>/gpu-proof/windows/vm.sock"
```

- It starts as `python3 tools/vmlock.py shared target/release/natemu --config <run>/gpu-proof/windows/vm.toml`, never
  while the owner's VM runs (the base's shared lock also refuses it).
- An agent drives Windows through the control API: `send_input` keys and mouse to open a command prompt and type,
  `snapshot` to see each step. The owner may watch with `natemu-viewer` on the same socket.
- First boot (Bochs): copy `D:\viogpudo\w10\amd64\*` to `C:\viogpu\`, run `pnputil /add-driver C:\viogpu\viogpudo.inf
  /install` and `C:\viogpu\vgpusrv.exe -i`, shut down.
- Second boot (`virtio-gpu`). The agent observes and records:
  - snapshots of the OVMF logo and Windows' boot picture (the fallback path);
  - the desktop after viogpudo binds (`display_changed` with `kind: present`);
  - after `set_display_size 1600 900` and `1280 720`: the modes in `display_changed` and the snapshots' sizes;
  - the header's `seq` standing still while the desktop is idle.
- Deleting the folder undoes everything.

**Then regression cases** (`tools/natemu-test`, family `devices`, suite `devices-display`):
- `virtio-gpu`: the pattern through the present object and `snapshot` (smoke);
- `virtio-gpu-resize`: set a size, the guest takes it, `display_changed`; `set_display_size` errors; a mode beyond
  `max_width x max_height` refused (`SET_SCANOUT` answers `ERR_INVALID_PARAMETER`, the picture unchanged);
- `virtio-gpu-cursor`: the guest program sets a cursor plane; header cursor fields and image;
- `virtio-gpu-rebind`: driver unbind and bind: fallback, then virtio again; a partial first flush after the rebind still
  shows the whole new picture; no leak in the resource count;
- in the `boot` family: OVMF with `virtio-gpu` shows a non-black boot screen.

Self-check gets negative controls (wrong byte order, stale damage). Unit tests in `virtio_gpu.rs`: every command's
validation, each cap, `SET_SCANOUT` beyond the maximum, *needs all*, fences, a reset during a flush (no publication),
and the seqlock race test of 4.5. A `desktop-kde` variant with virtio-gpu joins the bench suite once prototype 2 holds.
Windows stays an experiment, not a case: the framework cannot build its image.

## 8. Risks and unknowns

| Risk | Cheap way to retire it |
| --- | --- |
| viogpudo misbehaves on natemu's VGA shape (no legacy VGA ports or memory; virtio in BAR4) | prototype 3, second boot |
| Windows resize never applies (always-connected child; only `vgpusrv`/`viogpuap` act) | prototype 3's `set_display_size` steps |
| KWin does not follow the preferred mode | prototype 2; `kscreen-doctor` in the guest as fallback; our own program in the cases |
| Flush-on-flip costs too much at 4K | the `gpu` line in prototype 2 at 3840 x 2160; lever in section 6 |
| Owner's `OVMF.fd` lacks QemuVideoDxe's virtio-vga entry | one firmware boot with the owner's image |
| Moving virtio structures to BAR4 breaks firmware BAR placement | `pci/place.rs` unit tests plus prototype 3 |
| Viewer feedback loop (window follows mode, mode follows window) | the rule in 4.7; prototype 2 |

**Left to the builder:** struct and constant names, the span builder, the debounce, the header's field offsets (fixed by
a unit test), the viewer's rescale of a rectangle, and `shared.rs`'s exact API (agreed with the HDA builder).
