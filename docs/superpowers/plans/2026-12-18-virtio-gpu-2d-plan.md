# virtio-gpu 2D: build plan (December 18, 2026)

Status: in progress.

Builds [the virtio-gpu 2D design](../specs/2026-12-18-virtio-gpu-2d-design.md) on branch `dd-tablet-gpu` (the tablet
and `shared.rs` are already in it). Machine: the M2 Max (builds, unit tests, framework runs); the Windows proof is an
experiment on the same Mac.

## Steps, in order

1. **Device prototype (prove first).** `[display] device = "virtio-gpu"` with `max_width`/`max_height`; the transport
   with its structures in BAR4 beside extra BARs (class 030000H); the composite function in `display/` (BAR0 mapped
   fallback framebuffer, BAR2 Bochs registers, BAR4 virtio); `virtio_gpu.rs` (commands, caps, present object writer);
   `Model::request_with` and its guest reader, `ModelPort::config_changed`; placement gives the display an INTx line
   with this device. *Checked by:* `cargo build`, the existing display, placement and virtio unit tests.
2. **OVMF on the new function (riskiest unknown 1).** A `boot` case running `run_fw_shell.py` with `display.device =
   "virtio-gpu"`. *Checked by:* `tools/natemu-test run tests/boot -k virtio-gpu`: the shell prompt shows on the
   display (a snapshot with more than one colour), no Mem64 BAR. A failure here stops the work and is reported.
3. **Linux kernel boot (config event, guest reads, present object).** The `devices-display` initramfs with
   `virtio-gpu.ko`; `kms_pattern` at offset 0 with a hotplug-following mode; control API `set_display_size`,
   `display_resizable`, `kind`/`version` on modes, `framebuffer` and `snapshot` from the present object. *Checked by:*
   `tools/natemu-test run tests/devices -k virtio-gpu`.
4. **Windows (riskiest unknowns 3; an experiment).** From `natemu-run/gpu-proof/` as the orchestrator's brief says
   (qcow2 overlay, copied nvram, own cache and socket, `tools/vmlock.py shared`, the owner's VM checked not running,
   the proof lock held). First boot on Bochs installs viogpudo and `vgpusrv -i`; second boot on virtio-gpu: OVMF logo,
   the desktop after viogpudo binds, `set_display_size` 1600x900 and 1280x720, idle `seq`, and the tablet's (0,0)
   fix (the pointer reaches the top-left corner). Recorded as an experiment; the folder deleted afterwards.
5. **Viewer.** `picture.rs` reads the present header with the seqlock reader; `app.rs` skips ticks whose `seq` did not
   move, updates the damage rectangle only, applies the cursor rule, sends `set_display_size` (debounced) when the
   display is resizable, and keeps the user's window size then. *Checked by:* unit tests of the reader against a racing
   writer (union restart, cursor shape, mode change), the damage rule and the debounce.
6. **Debian desktop (riskiest unknown 2).** Only if time allows after 1-5: a by-hand look with the viewer on a clone of
   the `desktop` bench disk through `tools/vmlock.py shared`, labelled an experiment; otherwise left open.
7. **Harden once.** Unit tests in `virtio_gpu.rs` (each command's validation, caps, `SET_SCANOUT` beyond the maximum,
   *needs all*, fences, a reset during a flush, the header layout); cases `virtio-gpu`, `virtio-gpu-resize`,
   `virtio-gpu-cursor`, `virtio-gpu-rebind` in devices-display and the firmware case in `boot`; self-check negative
   controls. *Checked by:* `tools/natemu-test run` on the change (no gate: the orchestrator pools it).
8. **Docs.** `docs/design/devices.md`, `crates/host/src/virtio/README.md`, `docs/guide/configuration.md`,
   `docs/guide/control-api.md`, `docs/guide/viewer.md`.

## Out of scope

3D, blob resources, more than one scanout, VNC, clipboard (the design's non-goals); the `desktop-kde` bench variant
with virtio-gpu (joins once prototype 2 holds, a later change); the gate (pooled by the orchestrator); a Windows
regression case (its image is not framework-built).
