# HDA audio: playback through the viewer (design)

Status: design, not built. Revised December 18, 2026 after an independent review. This is one of four parallel
desktop-device designs: virtio tablet, virtio-gpu 2D, HDA playback, 64-bit PCI window. Claims are marked
**source-backed**, **inferred** or **hypothesis**.

## 1. Intent

The guest should make sound on the Mac. Windows 10/11 and Linux ship drivers for an Intel High Definition Audio (HDA)
controller. The owner's virtio-win ISO has no virtio sound driver. So natemu adds an HDA controller with a minimal
codec: playback first, recording later.

Sound plays in the viewer, which is a separate process. natemu writes samples into a shared-memory ring, and the viewer
plays them through macOS Core Audio. A VM without a viewer is silent. A debug key writes the guest's output to a WAV
file, so tests run without speakers.

**Goals.**
- Stock drivers play 48 kHz, 16-bit stereo: Linux `snd-hda-intel` with the generic codec driver, and Windows' inbox
  HDAudio drivers.
- Few VM exits during steady playback.
- No gaps caused by the host, even while vCPUs are busy.
- New interfaces: one user key (`[audio] device`), one debug key (`debug.io.audio_wav`) and one control method
  (`audio`).
- A regression case that checks a tone's frequencies in the WAV.

**Non-goals (now).** Recording, other rates or formats, more than one stream, hardware volume, jack detection, plain
MSI, sound without a viewer.

**Anti-goals.**
- No code copied or adapted from QEMU's `intel-hda`/`hda-codec` or from Linux. Both are GPL and serve only as
  behaviour references. The code is written from the Intel HDA specification 1.0a.
- No resampling or mixing in natemu, and no audio library in natemu.

## 2. Current state

- Register handlers run on the vCPU's thread. They must return promptly and never wait, so they cannot do guest DMA
  (`crates/host/src/devices.rs:17-20`).
- The PCI function interface is `pci::Function` (`crates/host/src/pci/mod.rs:130-157`). The audio class enum is
  private and marked `#[expect(dead_code)]` (`pci/configuration.rs:105-114`).
- Interrupts: shared INTx (`Irqs::wired`, `irq.rs:249`), the idle guard `Irqs::busy` (`irq.rs:258`) and MSI-X. Plain MSI
  is missing (`docs/roadmap.md:266`).
- AHCI is the pattern to follow.
  - Identity constants: `ahci/mod.rs:39-53`. Constructor: `:859`.
  - Owner thread: `run` (`:918`) and `stop` (`:950`).
  - `update_busy` (`:963`) and `drive_irq_locked` (`:983`).
  - Host-reset handling: HR stays set until no I/O is active (`:754`, `:1040-1077`).
  - Test copier: `:763-797`.
  - Wiring in `linux.rs`: slot (`:362-372`), construction (`:1055-1068`), owner thread spawn (`:1611-1622`). The display
    takes the next free slot after the line assignment (`:407-411`).
- Guest copies go through `Backing::copy_guest_windowless` (`execution/io.rs:720`).
  - It takes ordered `Transfer` spans (`:56`) behind a cancelable `CopyPermit` (`:25`).
  - A reset "either cancels the batch before its first effect or waits for this call" (`:713-715`).
  - Read-only batches touch no marks (`:711`).
- The clock V is `mach_absolute_time`. Device clocks are exact functions of V, and time-constraint threads wake
  1-5 µs late (`clock.rs:4-13`, `:176`). The `Timer` fires devices under their mutex (`:76-120`), so it cannot do
  guest copies. HDA needs its own owner thread.
- Descriptors go to the viewer as `SCM_RIGHTS` (`control/mod.rs:18-19`, `:615`, `:662`). The viewer's `receive`
  collects them and `take_fd` hands them out (`crates/viewer/src/control.rs:67-100`).
- `objc2` 0.6.5 is already in `Cargo.lock`.
- A qcow2 overlay over a raw base works on `bus = "sata"` (`docs/guide/configuration.md:41-44`, `:105`). The base holds
  a shared lock (`disk/raw.rs:66-73`).
- Debug keys are declared in `crates/launch/src/debug.rs` (`io.debugcon` at `:247`).

## 3. Choices

### 3.1 Controller identity: ICH6 `8086:2668` (picked) over ICH9 `8086:293e`

Linux gives both IDs the same driver data, `AZX_DRIVER_ICH | AZX_DCAPS_INTEL_ICH`. That flag set is `OLD_SSYNC |
NO_ALIGN_BUFSIZE`, without `PM_RUNTIME` (source-backed: `sound/hda/controllers/intel.c`).

ICH6 is plain PCI, which matches natemu's bus. It is also QEMU's default `intel-hda` identity (inferred: most mileage
under VMs).

The function: rev 1, class `04:03:00`, subsystem `1AF4:1100`, one 16 KiB `Mem32` BAR0, INTA, and a PM capability. The
stream sync register is served at both 34H and 38H, because of OLD_SSYNC.

### 3.2 Codec: one output path (picked)

The codec sits at address 0 and has four nodes:
- NID 0: root.
- NID 1: audio function group (AFG).
- NID 2: DAC.
- NID 3: output pin, whose connection list is NID 2.

It has no amplifiers, no presence detect and no unsolicited responses, so guests use software volume. The vendor ID is
`1AF4` with a device word that no Linux codec table or Windows INF claims, so both use their generic drivers.

| Item | Value |
|---|---|
| Parameters (F00) | root: vendor (00h), revision (02h), subordinate nodes (04h). AFG: subordinate nodes, type (05h) = audio, AFG caps (08h) = 0, rates and sizes (0Ah) = `0002_0040h` (16-bit, 48 kHz), formats (0Bh) = PCM, power states (0Fh) = D0 and D3, GPIO (11h) = 0, amp caps (0Dh, 12h) = 0. DAC: widget caps (09h) = output, stereo. Pin: widget caps = pin, stereo, connection list; pin caps (0Ch) = output; connection list length (0Eh) = 1 |
| Pin default (F1C) | jack, rear, line out, 1/8", green, jack-detect override, association 1, sequence 0 |
| Verbs answered | F01/701, F02, F05/705, F06/706, F07/707, F08/708, F09, F0C/70C, F0D/70D, F1C/71C-71F, F20/720-723, A/2 (format), B/3 (amp: 0), 7FF (function reset). Every other verb answers 0 |

The codec is a pure function `verb → response` over a small state struct, and it is unit-tested.

### 3.3 Stream clock: position as a function of V (picked)

A stream that starts running at V₀ has link position `LPIB = frames(V − V₀) × 4 mod CBL`, counting exactly 48 kHz of V.
A register read therefore gives an exact value. An owner thread fetches the data behind that position. Lateness delays
events but never changes counts, which is natemu's clock rule.

Two alternatives were rejected:
- Advancing the position only by what was fetched: a late thread would slow the guest's clock.
- Driving the position from the viewer's audio clock: the guest's timing would then depend on the viewer, and natemu
  would need a back channel.

### 3.4 Position reporting: LPIB and the DMA position buffer (picked)

natemu implements four ways to read the position:
- LPIB.
- LPIB's alias at 2084h.
- WALCLK (the wall clock, 24 MHz derived from V) and its alias at 2030h.
- The DMA position buffer, written only while DPLBASE bit 0 is set: 8 bytes per stream, stream 0 at offset 0
  (`core/controller.c`).

How each guest reads it:
- **Linux** on ICH uses `POS_FIX_AUTO`. It tries the position buffer first and falls back to LPIB only if the buffer
  reads 0 or all ones at the first period interrupt (source-backed: `intel.c`, `azx_position_ok`). Linux then reads the
  position without exits.
- **Windows'** HD Audio DDI maps LPIB and WALCLK so drivers read them directly (source-backed: Microsoft Learn, "Wall
  Clock and Link Position Registers"). Each read is an exit, and their rate is risk R1.

### 3.5 Formats

Only 48 kHz, 16-bit stereo is offered. Guests resample themselves. natemu copies the bytes unchanged. If a guest
programs another `SDFMT`, natemu still plays it as 48 kHz/16/2 and counts `format_mismatch`. The viewer hands s16
samples straight to Core Audio.

### 3.6 Ring to the viewer, on the shared-object helper

The ring uses the shared-object helper `crates/host/src/shared.rs`, created by this change (it lands before virtio-gpu,
which builds on it). It provides:
- an unlinked POSIX shm object;
- a read-only descriptor for clients;
- a header with the helper's one magic, a kind, a version and a sequence word; the header's length and the sequence
  word's meaning belong to the kind (frames written for audio, a seqlock for virtio-gpu's present object);
- a handover once through the control API with its descriptor.

It is not mapped into the guest, so it uses none of `DeviceMemory`'s 2 MiB minimum or its mapped budget.

```
header, 16 KiB (one macOS page): the helper's magic, kind = audio, version = 1,
  seq     u64  frames ever written (release store after the data), the helper's sequence word
  epoch   u64  +1 at each stream start and controller reset
  running u64  1 while the guest's stream runs
  rate 48000, channels 2, bytes_per_sample 2, capacity_frames 65536
data at 16 KiB: capacity_frames x 4 bytes, s16le L,R; frame f at (f mod capacity) x 4
```

natemu never waits for the viewer and never learns whether one is attached. The viewer keeps its own cursor.

## 4. Design

### 4.1 Registers (BAR0, 16 KiB; 1-, 2- and 4-byte accesses, naturally aligned)

Implemented:
- Global: GCAP (`OSS=1, ISS=0, 64OK=1`), VMIN/VMAJ, OUTPAY/INPAY, GCTL (CRST, FCNTRL, UNSOL), WAKEEN, STATESTS (write 1
  to clear), INTCTL, INTSTS, WALCLK, SSYNC at 34H and 38H.
- CORB and RIRB: bases, WP, RP with reset, CTL, STS, SIZE (256 entries only), RINTCNT.
- DPLBASE/DPUBASE.
- Stream 0 at 80h: CTL (SRST, RUN, IOCE, tag), STS (write 1 to clear), LPIB, CBL, LVI, FIFOW, FIFOS = 256, FMT,
  BDPL/BDPU.
- Aliases at 2030h and 2084h.

Everything else reads 0 and drops writes. That includes the immediate-command registers IC/IR/IRS: Linux uses them only
after the CORB/RIRB path fails, and that failure is already a `dmesg` line the tests reject.

### 4.2 CORB/RIRB

A CORBWP write stores WP, marks verbs pending and wakes the owner; the handler does no DMA. The owner thread then:
1. reads the new CORB entries in one read-only batch;
2. answers each through the codec;
3. writes the RIRB entries;
4. publishes RIRBWP and CORBRP under the mutex;
5. sets RINTFL when RINTCTL is set and either RINTCNT responses are reached or the CORB is empty.

### 4.3 Stream engine (owner thread `hda`, time-constraint policy, a 1 ms tick while a stream runs)

Each tick:
1. **Read V once.** Under the mutex, snapshot the stream and the Bus Master bit, take a fresh `CopyPermit`, then release
   the mutex.
2. **Compute one position** `P = LPIB(V)`.
3. **Build one batch:**
   - the BDL entries crossed (16 bytes each; wrap at LVI);
   - the sample bytes up to `P + FIFOS`;
   - one `Write` of `P` to the position buffer as the publication.
4. **Raise interrupts only for what was published.** Under the mutex, raise BCIS only for IOC entries whose end is at
   or before `P`. The value published and the value tested are the same number. So an interrupt never arrives with a
   position buffer short of its boundary, which is what triggers Linux's "IRQ timing workaround". A unit test covers a
   tick that wakes just before a crossing.
5. **Hand the frames on.** Append them to the ring and to an in-memory WAV buffer. A separate writer thread flushes the
   buffer to disk, so file I/O never delays the tick.
6. **Sleep** until the next tick or the next IOC crossing, whichever is earlier. The crossing time is computed from V.

Edge cases:
- **Late wake.** A wake more than one buffer late skips to the present, writes silence for the frames it skipped and
  counts `late_fetch`.
- **Length mismatch.** If CBL differs from the sum of the BDL entry lengths, the stream wraps at LVI and counts modulo
  CBL, as hardware does, and the mismatch is counted.
- **Copy error.** An error after the grant is fatal to the VM, as it is for AHCI.

### 4.4 Interrupts: INTx only

The line is driven as `Irqs::wired(gsi, 1<<slot, GIE && (stream SIS || CIS) && !INTX_DISABLE)`.
- Linux tries MSI first. When allocation fails, which it will without an MSI capability, it uses shared INTx
  (source-backed: `intel.c` `azx_acquire_irq`).
- ICH6-era Windows controllers have only line interrupts (inferred).
- The rate is at most one interrupt per period. Plain MSI is not built.

`Irqs::busy` is held only while an interrupt can still come:
- a running stream with IOCE, its SIE bit and GIE all set;
- verbs pending with RINTCTL set;
- an interrupt already pending.

A guest that has halted for good, for example after a panic, therefore still ends.

### 4.5 Stop, reset and disable

The guest may stop a stream while a batch is in flight. A batch includes a guest write, so a stale write after the stop
could corrupt memory the guest has reused. Five guest actions **cancel the pending permit**:
- RUN 1→0;
- SRST 0→1;
- CRST 1→0;
- a DPLBASE write that clears the enable bit or moves the buffer;
- Bus Master off.

If a copy was already granted, the effect lags until the owner finishes that copy, as AHCI's HR does:
- the bit the guest polls keeps its old value (RUN reads 1; SRST and CRST do not yet read their new values);
- a new DPLBASE takes effect only after the copy;
- with Bus Master off, no further batch starts.

Linux polls SRST and CRST and tolerates the delay (`core/stream.c`).

After a controller reset:
- CRST 1→0 completes by returning every register except STATESTS to its reset value and resetting the codec;
- CRST 0→1 sets STATESTS bit 0;
- `Function::quiesce` closes admission and reports done when nothing is in flight.

On `8086:2668`, Linux never runtime-suspends the controller, because ICH lacks `AZX_DCAPS_PM_RUNTIME` (source-backed:
`intel.c` `azx_runtime_idle`). CRST toggles only at probe, unbind, suspend and shutdown. The real-driver test of the
reset path is therefore an **unbind and rebind** of `snd_hda_intel` between the two tone bursts (§6). Unit tests cover
CRST and the other four actions during a running stream, each both with a pending permit and with a granted one.

### 4.6 Viewer

The viewer:
- calls `audio` after `framebuffer`; -32001 means it stays silent;
- maps the ring read-only;
- opens Core Audio's default output unit (48 kHz s16 stereo, render callback) through about a dozen hand-written
  AudioToolbox bindings, adding no crate. The fallback is `objc2-audio-toolbox` 0.3.2 (Zlib OR Apache-2.0 OR MIT). The
  other options, `coreaudio-rs` (MIT/Apache-2.0) and `cpal` (Apache-2.0), bring more than needed.

Playback rules:
- **Latency.** The viewer targets 40 ms behind `seq`, with a ±0.2 % rate trim by linear interpolation to absorb drift.
- **Underrun** (fewer frames than asked): play what is there, then silence. Count it only while `running` is 1, and
  re-anchor when data returns.
- **Behind by more than 250 ms:** jump to the target.
- **Epoch change:** re-anchor without counting.

The callback never locks or allocates.

### 4.7 Keys and API

- **`[audio] device = "hda" | "none"`**, default `"none"`. The HDA function needs an INTx line. The display keeps its
  slot: HDA is placed after it and takes a line in the same pass, so turning audio on moves nothing.
- **`debug.io.audio_wav = PATH`**: a 48 kHz s16 stereo WAV. Time while the stream is stopped is written as silence
  (frames counted from V), so burst boundaries survive in the file. The file belongs to the process and survives a
  machine restart, so this key is not refused with `on_reset = "restart"`.
- **`debug.run.counters`** prints one `natemu-hda` line: accesses per register, frames, IOCs, `late_fetch`,
  `format_mismatch` and BDL mismatches.
- **Control method `audio`**: answers `{"kind":"audio","version":1,"size":N}` plus the descriptor, as `framebuffer`
  does. It answers -32001 without a device.

### 4.8 Docs and plumbing in the same change

- **Docs:** `docs/design/devices.md` (new HDA section; drop audio from "Open items"), `docs/guide/configuration.md`,
  `docs/guide/control-api.md`, `docs/guide/viewer.md`, `docs/roadmap.md`.
- **`tests/devices/family.toml`:** `covers` gains `crates/host/src/hda/**`, `crates/host/src/shared.rs` and the viewer's
  audio file.
- **`testkit/inputs.py`:** gains the tone program's build and an `audio_inputs()` set.
- **`tests/devices/kms_pattern.sh`:** takes the source name as an argument, so it also builds `pcm_tone.c` instead of
  a second copy of the script.

## 5. Guest facts not stated above

| Fact | Status |
|---|---|
| Linux clears TCSEL bits 0-2 (config 44h). natemu drops the write and reads 0 | source-backed (`azx_init_pci`); harmless is inferred |
| `single_cmd` is auto: a CORB timeout makes Linux fall back to polling, then to single-command mode | source-backed (`azx_create`) |
| Linux zeroes the position buffer itself at stream reset | source-backed (`core/stream.c`) |
| Windows' `hdaudbus` binds by class 04:03 | inferred (inbox INF `PCI\CC_0403`) |
| Windows accepts one DAC and one pin with no amps and ISS = 0 | hypothesis (R3) |
| PipeWire reads the position often, by timer | inferred; with the position buffer, those reads cause no exits |

## 6. Prove first

Debian steps are **draft cases** in `tests/devices` (suite `devices-audio`, runner `tests/devices/run_audio.py` on the
`run_display.py` pattern). They run through `tools/natemu-test run --keep-outputs` and later become the regression
cases. Windows runs are **experiments**, labelled so.

1. **Probe** (`audio-probe`, controller and codec only, no stream code). Retires R3 for Linux.
   - The initramfs carries the closure of `snd_hda_intel` and `snd_hda_codec_generic` (`run_platform.py:46`, `:1086`).
   - Expect "HDA Intel" in `/proc/asound/cards` and NIDs 2-3 in `codec#0`.
   - `dmesg` must not contain: polling mode, single_cmd, no codecs, Invalid position buffer, IRQ timing workaround.
2. **Tone** (`audio-tone[1]`, `audio-tone[2]`). Retires R1 for Linux and R4.
   - `pcm_tone` uses raw ALSA ioctls: `HW_PARAMS` with a buffer of about 0.5 s, `PREPARE`, `WRITEI_FRAMES`, `DRAIN`.
   - Burst A: 1000/1500 Hz (L/R) for 5 s. Then an unbind and rebind of `snd_hda_intel`. Then burst B: 700/1100 Hz for
     5 s.
   - The judge reads the WAV and finds the bursts by their frequencies. For each burst it requires:
     - at least 4.9 s of tone;
     - the dominant frequency within ±2 Hz, by Goertzel in plain Python;
     - no silence longer than 2 ms.
   - Non-zero `late_fetch` fails the case with that count named, since a host gap is natemu's fault.
   - `self_check` feeds the judge synthetic WAVs (swapped channels, a gap, a wrong frequency, a missing burst), and
     each must fail.
   - Exit counts per register come from the `natemu-hda` line.
3. **Ring** (`audio-ring`). Through `testkit/control_client.py`: call `audio`, map the descriptor, check the header, and
   check that `seq` advances during the tone.
4. **Windows** (experiment; retires R1 and R3 for Windows).
   - The proof folder sits outside the owner's VM folder. Its `vm.toml` is the owner's with five keys changed:
     - `[[disk]] root`: `path` = the folder's `root.qcow2`, `backing` = the absolute path of the owner's `disk.raw`;
     - `nvram` = a copy of the owner's `nvram.bin`;
     - `compile_cache` = its own;
     - `[control] socket` = its own;
     - `[audio] device = "hda"`, with `debug.io.audio_wav` set.
   - Absolute paths throughout. `[[rng]]` and the display's `width`/`height` are kept, so the machine differs only by
     the HDA function.
   - It starts as `python3 tools/vmlock.py shared target/release/natemu --config <proof>/vm.toml`.
   - Never while the owner's VM runs (orchestrator ruling from the owner's words). The base's shared lock also refuses
     it then.
   - After any boot of the owner's VM, delete `root.qcow2` and copy `nvram.bin` again.
   - **Checks:** Device Manager shows the controller and "High Definition Audio Device" without errors (control
     `snapshot`). Then a PowerShell line typed through `send_input` builds a 5 s tone and plays it with
     `SoundPlayer.PlaySync()`. Count LPIB and WALCLK reads per second, and WAV gaps when idle and under load.
   - **If step 1 fails on Windows:** in one step, set ISS = 1 (with an input stream that never runs) and add an output
     amp with mute.
5. **Viewer** (after the regression cases). Listen once. Read the underrun count over 5 minutes.

Rust unit tests cover:
- the register file: widths, write-1-to-clear bits, aliases;
- every codec verb;
- the BDL walk and §4.3 step 4, through a test copier;
- the stop rules of §4.5.

## 7. Risks

| # | Risk | Retire / fallback |
|---|---|---|
| R1 | Windows reads LPIB and WALCLK through exits at an unknown rate; one read costs a few µs of exit | Step 4 counters, judged as the share of vCPU time. The fallback is costly: the alias page would need sub-BAR, 4 KiB-granular, read-only guest mappings, none of which exist (`Function::mapped` maps a whole BAR, and `DeviceMemory` is at least 2 MiB). It would also give Windows a position in 48-frame steps. Build it only if the measured share warrants it |
| R2 | Gaps while vCPUs are busy. Host-side gaps are counted (`late_fetch`); guest-side xruns are the guest's own | Step 2 under load. If guest gaps dominate, the lever is guest buffering or translation latency, not HDA |
| R3 | Windows' class driver refuses the minimal codec | Step 4, then the one-step fallback |
| R4 | Linux rejects the position buffer or applies its IRQ timing workaround | §4.3 step 4, and the `dmesg` checks |
| R5 | A reset races a copy in flight | §4.5 rule, the unit tests, and the unbind/rebind in step 2 |
| R6 | Viewer drift and underruns | Step 5. If needed, raise the latency target to 60 ms |

**Left to the builder:** the codec's device word and pin default value, the module layout (`hda/mod.rs`, `codec.rs`),
`shared.rs`'s exact API (agreed with the virtio-gpu builder), and whether the viewer plays sound without a display.
