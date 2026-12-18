# HDA audio: build plan

Builds [the HDA design](../specs/2026-12-18-hda-audio-design.md) on branch `dd-hda`. Steps in order; each says how it is
checked. Prove the goal first (steps 1-4), harden once (5-8).

1. **Shared-object helper** `crates/host/src/shared.rs`: an unlinked POSIX shm object, a read-only descriptor, a common
   header (magic `NTMSHM01`, kind, version, header length, sequence word) whose length and sequence meaning belong to the
   kind (audio: 16 KiB, frames written; virtio-gpu's present object: 64 KiB, a seqlock). Check: unit tests (create, map
   the read-only descriptor, write refused through it, header fields).
2. **Controller and codec, no stream** (`crates/host/src/hda/`): the register file, CORB/RIRB on an owner thread, the
   four-node codec, INTx, `[audio] device`, placement after the display. Check: codec and register unit tests, then draft
   case `audio-probe` (tests/devices, through `tools/natemu-test run --keep-outputs`): "HDA Intel" in
   `/proc/asound/cards`, NIDs 2-3 in `codec#0`, none of the rejected `dmesg` lines.
3. **Stream engine** (V-derived LPIB, BDL walk, position buffer, IOC on the published position, the ring, the WAV
   writer thread, `debug.io.audio_wav`, the `natemu-hda` counters line). Check: unit tests through a test copier (BDL walk,
   a tick just before a crossing, the five stop actions with a pending and a granted permit), then draft cases
   `audio-tone[1]`/`[2]`: `pcm_tone` plays 1000/1500 Hz, the driver is unbound and rebound, then 700/1100 Hz; the
   Goertzel judge reads the WAV. Reading: exits per second per register and `late_fetch`.
4. **Windows** (experiment, in a folder of its own outside the repository, `tools/vmlock.py shared`, the proof lock): Device
   Manager accepts the controller and codec; a 5 s tone; LPIB/WALCLK reads per second; WAV gaps idle and under load.
   Stop and report if the codec is refused after the design's one-step fallback, or if the exit rate makes playback
   unusable.
5. **Control method `audio`** and draft case `audio-ring` (map the descriptor, check the header, `seq` advances).
6. **Viewer**: `audio` after `framebuffer`, Core Audio default output through hand-written AudioToolbox bindings, the
   40 ms target, trim, underrun and re-anchor rules. Check: unit tests of the cursor logic; listen once; underruns over
   5 minutes.
7. **Regression cases**: the draft cases become the `devices-audio` suite, with `audio-selfcheck` (the judge's negative
   controls on synthetic WAVs). Check: `tools/natemu-test run tests/devices -k audio`.
8. **Docs**: `docs/design/devices.md` (HDA section, shared objects), configuration, control API, viewer guide, roadmap;
   this plan retired into them.

**Out of scope:** recording, other rates and formats, more than one stream, hardware volume, jack detection, plain MSI,
sound without a viewer, the LPIB mapping fallback of risk R1 (unless step 4 shows it is needed: then reported, not built).
The gate is the orchestrator's.
