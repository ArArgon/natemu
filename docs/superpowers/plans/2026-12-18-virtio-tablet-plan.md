# virtio tablet: build plan (December 18, 2026)

Status: done (see [Outcome](#outcome)).

Builds [the virtio tablet design](../specs/2026-12-18-virtio-tablet-design.md) on branch `dd-tablet-gpu`. Machine: the
M2 Max (builds, unit tests, framework runs); the Windows proof is an experiment on the same Mac.

## Steps, in order

1. **Prototype (prove first).** `Model::config_write` and the PCI device-window hook; `ModelPort::deliver_all`;
   `virtio/input.rs` (the tablet model, its config table, `TabletInput`); `control/ps2.rs` renamed `control/input.rs`
   with the tablet thread, the pending position, per-client routing and the per-device button masks;
   `pointer_position`, `devices.tablet`, `tablet_changed`; `machine.tablet`, placement (slot after the display, a line
   after every other function), wiring, `Prepared::tablet()`, the CLI's `Target`.
   *Checked by:* `cargo build` and the existing control and placement unit tests.
2. **Linux proof (the decisive evidence).** Case `control-tablet` in devices-control (`virtio_input` joins `MODULES`),
   at 1 vCPU first. *Checked by:* `tools/natemu-test run tests/devices -k control-tablet`: ABS_X/ABS_Y 0/0,
   16384/8192, 32767/32767, BTN_LEFT 1/0, REL_WHEEL -3, each report ended by SYN_REPORT, no SYN_DROPPED; `tablet`
   false before the driver binds, true after.
3. **Windows proof (an experiment).** The design's step 3 from `natemu-run/tablet-proof/` (the folder the orchestrator
   named; the design's `vms/tablet-proof/` would be under the owner's VM tree), through `tools/vmlock.py shared`, after
   checking the owner's VM is not running and taking the proof lock. *Checked by:* Device Manager / `pnputil`,
   `tablet_changed`, snapshots with the pointer at the corners and centre, a click after `pointer_motion` landing at the
   PS/2 pointer. Recorded as an experiment in the design page's findings; the folder deleted afterwards.
4. **Viewer.** Absolute mode, the hand-over rules (§4.4), the inverse of `fit` beside it. *Checked by:* unit tests of the
   mapping and the hand-over state machine; the KDE by-eye check (design step 2) only if time allows, labelled an
   experiment.
5. **Harden once.** Unit tests: config table and select/subsel writes on the PCI rig; MMIO still refuses writes;
   `deliver_all` all-or-nothing; the stall on the model rig; routing per client; wire parsing and range errors;
   placement unchanged without the tablet and lines unchanged with it. VM cases `control-tablet` (with the routing
   checks) at 1 and 2 vCPUs, `control-tablet-unbind`, `control-tablet-absent`, each judge with negative controls.
   *Checked by:* `tools/natemu-test run` on the change (no gate: the orchestrator pools it).
6. **Docs.** `docs/design/devices.md`, `crates/host/src/virtio/README.md`, `docs/guide/control-api.md`,
   `docs/guide/viewer.md`, `docs/guide/configuration.md`, as the design's §4.6 lists.

## Out of scope

A virtio keyboard, multitouch, pens, horizontal wheel, side buttons, several screens, an MMIO tablet, a host-drawn
guest cursor (the design's non-goals); the gate (pooled by the orchestrator); a Windows regression case (its image is
not framework-built).

## Outcome

All six steps are built. Runs on the M2 Max through `tools/natemu-test`: devices `control-tablet`, `control-tablet[2]`
and `control-status` (which now covers the absent tablet) pass in run `20261218-025252-ee2f`; `control-tablet-unbind`
and `control-selfcheck` (71 negative judge controls) in `20261218-025401-efa7`; a filtered unit run (`-k "rust and not
qcow and not fp and not sweep and not admission and not afp"`, so `rust` and `rust-viewer` without the filtered-out
suites) in `20261218-025832-339e`. The gate covers the rest and is the orchestrator's. The review fixes are recorded
under [Review fixes](#review-fixes).

Deviations from the design:
- Positions in `control-tablet` go (0.5, 0.25), (0, 0), (1, 1): Linux's input core drops an axis value equal to the
  one it holds (0 at the start), so (0, 0) first reports nothing; likewise the ABS values a button report repeats are
  not seen in evdev. A position and a click sent in one `send_input` may share one report (latest wins), so the routing
  check sends them as two steps.
- The absent-tablet case is folded into `control-status` (a `pointer_position` there is -32001 naming the tablet, and
  `query_status` lists no tablet) rather than a VM case of its own.
- The unbind case's power button tells the guest when to bind again; the new input device may reuse the old eventN.
- A `send_input` without PS/2 refuses key and motion events up front (-32001 ps2); buttons routed to an absent PS/2
  give the same.
- The Windows proof ran from `natemu-run/tablet-proof/`, as the orchestrator named, not the design's `vms/tablet-proof/`.
- The KDE by-eye check of the viewer was not run.

Windows proof (an experiment, December 18, 2026, M2 Max): the owner's Windows 10 IoT Enterprise LTSC 2021 disk as the
base of a qcow2 overlay (the base never written), 8 vCPUs, `machine.tablet = true`, Bochs display 1024 x 768, the
natemu binary the framework built from this branch. `vioinput` was already installed on that disk, so no `pnputil
/add-driver` was needed: `pnputil /enum-devices` lists `PCI\VEN_1AF4&DEV_1052...` as "VirtIO Input Driver", Started,
and a "HID-compliant mouse" beside the "PS/2 Compatible Mouse". `query_status` said `tablet: false` from the start
(firmware, boot) and `true` about 12 seconds into the watch, with one `tablet_changed` `live: true`. Positions (0.25,
0.25), (0.75, 0.75), (1, 0), (0, 1), (1, 1), (0.5, 0.5), (0, 0.5), (0.5, 0) and (0.001, 0.001) put the pointer's tip at
the expected pixel in snapshots (for example (0.25, 0.25) at 256, 192). A position of exactly (0, 0) did not move the
pointer (twice, from two places); (0.001, 0.001) did, so the corner is reachable. A right click after a tablet position
and a `pointer_motion` opened the desktop menu where the PS/2 motion had left the pointer (not back at the tablet's
position); a right click after a position opened it at the position; a wheel of `dy -5` scrolled a command prompt up
15 lines. A driver restart (`pnputil /restart-device`) needs an elevated prompt and was not tried; the Linux unbind
case covers restarts. The VM was stopped, the lock removed and the folder deleted.

Left open:
- The viewer's absolute mode is unit-tested only (the hand-over state machine and the window-to-picture mapping); its
  first interactive check against a tablet guest (corners and centre at scale 1 and letterboxed, a click, the wheel,
  the hand-over at driver load) is pending, to be done with the virtio-gpu viewer work.
- The (0, 0) quirk: the control server now sends (0, 0) as units (1, 0); that this moves Windows' pointer is to be
  confirmed at the next Windows proof run (no separate boot).

## Review fixes

After the code review (merge after fixes): a viewer press that starts on the black bars is dropped (a drag that
started on the picture still clamps to the edge); the viewer leaves absolute mode on -32001 only when it names the
tablet; a tablet job keeps the incarnation it was queued in, so its report is refused by a later one rather than
carrying an old position into it; `tablet_changed` `live: true` is sent again after a restart that ends live; a failed
tablet press is undone on the tablet only; (0, 0) goes out as units (1, 0); the guides no longer state the viewer's
absolute mode as tested behaviour; four more negative controls (75 in all). Runs (M2 Max): devices control-tablet, control-tablet[2], control-tablet-unbind, control-status and control-selfcheck `20261218-031232-7480`; the same filtered unit run `20261218-031502-0aa7`.
