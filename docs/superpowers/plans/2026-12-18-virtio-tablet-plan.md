# virtio tablet: build plan (December 18, 2026)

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
