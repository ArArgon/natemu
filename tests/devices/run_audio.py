#!/usr/bin/env python3
"""The devices family's audio runner: natemu's HDA controller (`[audio] device = "hda"`, crates/host/src/hda) driven by
the stock snd_hda_intel driver and its generic codec driver in the guest, judged from what the controller played: the
WAV file `debug.io.audio_wav` writes (48 kHz, 16-bit stereo, silence from the first stream start where nothing played),
and the controller's counters (`debug.run.counters`: the `natemu-hda` line on stderr, its register accesses and late
fetches), through the `natemu` CLI.

prepare builds one small initramfs: Debian's unchanged BusyBox, the stock snd_hda_intel and snd_hda_codec_generic
modules with what they depend on (from the Debian kernel package, as run_platform.py takes modules), pcm_tone
(tests/devices/pcm_tone.c: raw ALSA ioctls, built static by testkit/inputs.py static_program() in the amd64 Debian
builder) and an init that runs the case the kernel command line names (`audio_case=NAME`). run boots one VM through
run_control.boot (the control socket, `quit` at the end) with the WAV in the case's folder, then judges. self-check runs
the init's shell through `sh -n`, checks pcm_tone.c's constants, and runs the WAV analysis and the judges' negative
controls on synthetic WAVs, without a VM.

The init loads snd_hda_codec_generic and then snd_hda_intel (with /proc/sys/kernel/modprobe pointing at BusyBox's
modprobe, so the driver's own module requests work), waits for the playback node, and prints what the probe found:
/proc/asound/cards, card 0's codec#0 listing and the controller's PCI IDs. Every case prints the kernel log between
AUDIO-DMESG-BEGIN and AUDIO-DMESG-END before AUDIO-READY; the judges refuse the driver's fallbacks (polling mode,
single_cmd, no codecs found, an invalid position buffer, the IRQ timing workaround) and any kernel error.

Cases (each ends with `quit`: `stopped: cancelled`, `natemu: Cancelled`, exit status 2):
- audio-probe: the probe alone: card 0 is "HDA Intel", its codec 0 has vendor 0x1af4e001 with the DAC (node 0x02)
  and the pin (node 0x03), and the controller is 8086:2668.
- audio-tone: burst A (1000 Hz left, 1500 Hz right, TONE_SECONDS), then snd_hda_intel unbound and bound again (the
  init waits for the playback node to go and come back), then burst B (700 Hz left, 1100 Hz right). The WAV must hold
  exactly two bursts, each at least TONE_MIN seconds of its two tones (each channel's frequency within FREQ_TOLERANCE
  Hz, every 10 ms block a clean sine: at least PURITY of its energy at the tone), with no run of silence longer than
  GAP_FRAMES frames inside; pcm_tone must report no underruns, and the controller no late fetches. The counters'
  register accesses per second of stream go into the case's notes (`exits`), not judged.
- audio-ring: audio-tone's guest, read through the control API's `audio` ring (docs/guide/control-api.md#audio, the
  viewer's source): taken while burst B plays, the ring's write position must advance at 48000 frames a second
  (within RING_RATE_TOLERANCE over RING_WINDOW seconds) with `running` set; after both bursts its header must be the
  audio kind, version 1, 48000 Hz, 2 channels, 2-byte samples, RING_FRAMES frames, `running` clear and an epoch of at
  least 3 (it counts stream starts and controller resets: two bursts and the rebind); its last frames must be the
  WAV's last frames, byte for byte, and its position the counters' frame count. The WAV is judged as audio-tone's.
"""
import sys, pathlib; sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'tests' / 'lib')); import testenv  # noqa: E401,E402 (tests/README.md)
import argparse
import array
import dataclasses
import hashlib
import json
import math
import mmap
import os
from pathlib import Path
import re
import struct
import subprocess
import time

import testkit.results as tkr
from io_common import VM_LOCK
import run_control
from run_control import Run, cancelled
from run_platform import KVER

MODULES = ('snd_hda_intel', 'snd_hda_codec_generic')
APPLETS = ('sh', 'mount', 'nproc', 'uname', 'modprobe', 'cat', 'ls', 'readlink', 'basename', 'dmesg', 'sync', 'poweroff',
           'sleep', 'stty')
PCM_TONE = 'bin/pcm_tone'
CMDLINE = 'console=ttyS0 earlyprintk=serial mitigations=off nokaslr'
HDA_ID = '0x8086 0x2668'
VENDOR = '0x1af4e001'
RATE, CHANNELS = 48000, 2
TONE_SECONDS = 5
TONE_MIN = 4.9                      # seconds of each burst the WAV must hold
TONE_MAX = 5.3                      # and at most (the silence pcm_tone writes after the tone ends it)
BURSTS = ((1000, 1500), (700, 1100))
FREQ_TOLERANCE = 2.0                # Hz
BLOCK = RATE // 100                 # 10 ms: a whole number of cycles of every tone above
PURITY = 0.95                       # the least share of a block's energy at its tone
GAP_FRAMES = RATE * 2 // 1000       # 2 ms: the longest run of silent frames inside a burst
BURST_GAP = RATE // 4               # silence longer than this separates bursts
# The ring (crates/host/src/hda: the shared object's header, then RING_FRAMES frames): word offsets in its header.
RING_MAGIC, RING_KIND_AUDIO, RING_HEADER = 0x3130_4d48_534d_544e, 1, 16384      # b"NTMSHM01", 16 KiB of header
RING_FRAMES = 65536
RING_WINDOW = 1.0                   # seconds between the two reads of the position while burst B plays
RING_RATE_TOLERANCE = 0.1
REJECTS = ('polling mode', 'single_cmd', 'No codecs found', 'Invalid position buffer', 'IRQ timing workaround',
           'azx_get_response timeout', 'spurious response')

INIT = r'''#!/bin/sh
export PATH=/bin
drain_console() { console_mode=$(stty -F /dev/console -g) && stty -F /dev/console "$console_mode"; }
dump_dmesg() { echo AUDIO-DMESG-BEGIN; dmesg; echo AUDIO-DMESG-END; }
fail() { echo "AUDIO-FAIL $*"; dump_dmesg; drain_console || true; poweroff -f; while :; do sleep 1; done; }
idle() { while :; do sleep 1; done; }
# playback: the first playback node of device 0, or nothing.
playback() { for p in /dev/snd/pcmC*D0p; do test -e "$p" && { echo "$p"; return; }; done; }
# wait_playback: up to 20 s for a playback node (the driver probes asynchronously).
wait_playback() { n=0; until test -n "$(playback)"; do n=$((n + 1)); test $n -le 20 || fail "no playback node after 20 s"; sleep 1; done; }
mount -t proc proc /proc || fail proc
mount -t sysfs sysfs /sys || fail sysfs
mount -t devtmpfs devtmpfs /dev || fail devtmpfs
exec </dev/console >/dev/console 2>&1
name=
for item in $(cat /proc/cmdline); do case "$item" in audio_case=*) name=${item#*=};; esac; done
echo "AUDIO-BEGIN case=$name cpus=$(nproc) kernel=$(uname -r)"
test "$(uname -r)" = '@KVER@' || fail kernel
echo 1 > /proc/sys/kernel/printk || fail printk
echo /bin/modprobe > /proc/sys/kernel/modprobe || fail modprobe-path

probe() {
  modprobe snd_hda_codec_generic || fail modprobe-generic
  modprobe snd_hda_intel || fail modprobe-intel
  wait_playback
  for d in /sys/bus/pci/devices/*; do
    test -e "$d/vendor" && echo "AUDIO-PCI $(basename "$d") $(cat "$d/vendor") $(cat "$d/device")"
  done
  echo AUDIO-CARDS-BEGIN; cat /proc/asound/cards; echo AUDIO-CARDS-END
  echo AUDIO-CODEC-BEGIN; cat /proc/asound/card0/codec#0; echo AUDIO-CODEC-END
  echo "AUDIO-PLAYBACK $(playback)"
}

# audio-probe: what the driver found.
case_audio_probe() {
  probe
  dump_dmesg
  echo AUDIO-READY
  idle
}

# audio-tone: burst A, the driver unbound and bound again, burst B.
case_audio_tone() {
  probe
  /@PCM_TONE@ "$(playback)" @A_LEFT@ @A_RIGHT@ @SECONDS@ || fail "pcm_tone A exited ($?)"
  bdf=
  for d in /sys/bus/pci/drivers/snd_hda_intel/0000:*; do bdf=$(basename "$d"); done
  test -n "$bdf" || fail "no device bound to snd_hda_intel"
  echo "$bdf" > /sys/bus/pci/drivers/snd_hda_intel/unbind || fail unbind
  n=0; while test -n "$(playback)"; do n=$((n + 1)); test $n -le 20 || fail "playback node still there 20 s after unbind"; sleep 1; done
  echo "$bdf" > /sys/bus/pci/drivers/snd_hda_intel/bind || fail bind
  wait_playback
  echo "AUDIO-REBOUND $bdf $(playback)"
  /@PCM_TONE@ "$(playback)" @B_LEFT@ @B_RIGHT@ @SECONDS@ || fail "pcm_tone B exited ($?)"
  dump_dmesg
  echo AUDIO-READY
  idle
}

case "$name" in
  audio-probe) case_audio_probe;;
  audio-tone|audio-ring) case_audio_tone;;
  *) fail "unknown case '$name'";;
esac
fail "case $name returned"
'''
for _k, _v in {'KVER': KVER, 'PCM_TONE': PCM_TONE, 'SECONDS': TONE_SECONDS, 'A_LEFT': BURSTS[0][0], 'A_RIGHT': BURSTS[0][1],
               'B_LEFT': BURSTS[1][0], 'B_RIGHT': BURSTS[1][1]}.items():
    INIT = INIT.replace(f'@{_k}@', str(_v))


# ---------------------------------------------------------------- the WAV (self-checked)

def wav_frames(data: bytes) -> array.array:
    """A 48 kHz 16-bit stereo PCM WAV's samples, interleaved (the RIFF header checked)."""
    if data[:4] != b'RIFF' or data[8:16] != b'WAVEfmt ': raise ValueError('not a RIFF WAVE file')
    fmt, channels, rate, _, align, bits = struct.unpack_from('<HHIIHH', data, 20)
    if (fmt, channels, rate, align, bits) != (1, CHANNELS, RATE, 4, 16):
        raise ValueError(f'format {fmt}, {channels} channels, {rate} Hz, {bits} bits: expected PCM, 2, 48000, 16')
    if data[36:40] != b'data': raise ValueError('no data chunk at 36')
    n = struct.unpack_from('<I', data, 40)[0]
    if 44 + n > len(data) or n % 4: raise ValueError(f'data chunk of {n} bytes in a file of {len(data)}')
    samples = array.array('h')
    samples.frombytes(data[44:44 + n])
    if sys.byteorder != 'little': samples.byteswap()
    return samples


def bursts(samples: array.array) -> list:
    """The sounding stretches as (first frame, end frame): frames not both zero, silence of up to BURST_GAP inside."""
    out, start, last = [], None, None
    for f in range(len(samples) // 2):
        if samples[2 * f] or samples[2 * f + 1]:
            if start is None: start = f
            elif f - last > BURST_GAP: out.append((start, last + 1)); start = f
            last = f
    if start is not None: out.append((start, last + 1))
    return out


def longest_silence(samples: array.array, start: int, end: int) -> int:
    run = best = 0
    for f in range(start, end):
        run = run + 1 if not (samples[2 * f] or samples[2 * f + 1]) else 0
        best = max(best, run)
    return best


def frequency(samples: array.array, channel: int, start: int, end: int) -> float:
    """A channel's frequency from its upward zero crossings between its first and last one."""
    ups, prev = [], samples[2 * start + channel]
    for f in range(start + 1, end):
        s = samples[2 * f + channel]
        if prev < 0 <= s: ups.append(f)
        prev = s
    return (len(ups) - 1) * RATE / (ups[-1] - ups[0]) if len(ups) > 1 else 0.0


def purity(samples: array.array, channel: int, start: int, end: int, hz: float) -> tuple:
    """Each whole 10 ms block's share of energy at `hz` (Goertzel): (the least, how many under PURITY)."""
    coeff = 2 * math.cos(2 * math.pi * hz / RATE)
    least, bad = 1.0, 0
    for b in range(start, end - BLOCK + 1, BLOCK):
        s1 = s2 = 0.0
        energy = 0.0
        for f in range(b, b + BLOCK):
            x = samples[2 * f + channel]
            s1, s2 = x + coeff * s1 - s2, s1
            energy += x * x
        power = s1 * s1 + s2 * s2 - coeff * s1 * s2
        share = 2 * power / BLOCK / energy if energy else 0.0
        least = min(least, share)
        bad += share < PURITY
    return least, bad


def analyse(data: bytes) -> dict:
    """What the judge reads from the WAV: each burst's seconds, longest inner silence, and per channel its frequency
    and purity against the tone expected at that place (BURSTS, in order)."""
    samples = wav_frames(data)
    found = bursts(samples)
    out = {'seconds': round(len(samples) / 2 / RATE, 3), 'bursts': []}
    for i, (start, end) in enumerate(found):
        b = {'start': round(start / RATE, 3), 'seconds': round((end - start) / RATE, 4),
             'gap_frames': longest_silence(samples, start, end), 'channels': []}
        for c in range(CHANNELS):
            hz = frequency(samples, c, start, end)
            want = BURSTS[i][c] if i < len(BURSTS) else hz
            least, bad = purity(samples, c, start, end, want)
            b['channels'].append({'hz': round(hz, 3), 'purity': round(least, 4), 'impure_blocks': bad})
        out['bursts'].append(b)
    return out


def counters(stderr: str) -> dict | None:
    """The controller's counters (the `natemu-hda` line), with its register accesses per second of stream."""
    m = re.search(r'^natemu-hda (\{.*\})$', stderr, re.M)
    if not m: return None
    c = json.loads(m.group(1))
    accesses = sum(c.get('reads', {}).values()) + sum(c.get('writes', {}).values())
    seconds = c.get('stream_seconds') or 0
    c['exits'] = {'accesses': accesses, 'per_stream_second': round(accesses / seconds, 1) if seconds else None}
    return c


# ---------------------------------------------------------------- judges

def section(serial: str, name: str) -> str | None:
    m = re.search(rf'^AUDIO-{name}-BEGIN$\n(.*?)^AUDIO-{name}-END$', serial, re.M | re.S)
    return m.group(1) if m else None


def common(run: Run) -> list:
    errors = []
    begin = re.findall(r'^AUDIO-BEGIN case=(\S*) cpus=(\d+) kernel=(\S+)$', run.serial, re.M)
    if begin != [(run.case, str(run.vcpus), KVER)]:
        errors.append(f'the init did not start case {run.case} at {run.vcpus} vCPUs on {KVER} (AUDIO-BEGIN: {begin})')
    errors += [f'guest: {why}' for why in re.findall(r'^(?:AUDIO|TONE)-FAIL (.*)$', run.serial, re.M)]
    if (bad := re.search(rf'^.*(?:{tkr.FORBIDDEN_RE}).*$', run.serial, re.M)):
        errors.append(f'kernel error: {bad.group(0)!r}')
    if run.timeout: errors.append(f'timed out: no stop within {run_control.VM_SECONDS} s, or the VM ran on after the driver ended')
    if run.control.get('error'): errors.append(f'driver: {run.control["error"]}')
    if len(re.findall(r'^AUDIO-READY$', run.serial, re.M)) != 1: errors.append('the init never finished (AUDIO-READY)')
    dmesg = section(run.serial, 'DMESG')
    if dmesg is None: errors.append('no kernel log (AUDIO-DMESG-BEGIN/END)')
    else: errors += [f'the driver fell back: {line.strip()!r}' for line in dmesg.splitlines() if any(r in line for r in REJECTS)]
    cards, codec = section(run.serial, 'CARDS') or '', section(run.serial, 'CODEC') or ''
    if not re.search(r'^\s*0 \[\w+\s*\]: HDA-Intel - HDA Intel', cards, re.M): errors.append(f'card 0 is not HDA Intel: {cards!r}')
    if f'Vendor Id: {VENDOR}' not in codec: errors.append(f'codec 0 is not vendor {VENDOR}')
    for node in ('Node 0x02 [Audio Output]', 'Node 0x03 [Pin Complex]'):
        if node not in codec: errors.append(f'codec 0 lacks {node}')
    if not re.search(rf'^AUDIO-PCI \S+ {HDA_ID}$', run.serial, re.M): errors.append(f'no {HDA_ID} function on the guest\'s PCI bus')
    c = run.control.get('counters')
    if c is None: errors.append('no natemu-hda counters line on stderr')
    elif c.get('late_fetch'): errors.append(f'{c["late_fetch"]} late fetches (the stream fell more than a buffer behind)')
    return errors


def judge_probe(run: Run) -> list:
    return common(run) + cancelled(run)


def judge_tone(run: Run) -> list:
    errors = common(run)
    done = re.findall(r'^TONE-DONE frames=(\d+) xruns=(\d+)$', run.serial, re.M)
    if done != [(str(TONE_SECONDS * RATE), '0')] * 2: errors.append(f'pcm_tone reported {done}, expected two of {TONE_SECONDS * RATE} frames and no underruns')
    if not re.search(r'^AUDIO-REBOUND ', run.serial, re.M): errors.append('the driver was not bound again (AUDIO-REBOUND)')
    wav = run.control.get('wav')
    if not isinstance(wav, dict): return errors + [f'the WAV: {wav!r}'] + cancelled(run)
    found = wav.get('bursts', [])
    if len(found) != len(BURSTS): errors.append(f'{len(found)} bursts in the WAV, expected {len(BURSTS)}: {found}')
    for i, (b, want) in enumerate(zip(found, BURSTS)):
        if not TONE_MIN <= b['seconds'] <= TONE_MAX: errors.append(f'burst {i}: {b["seconds"]} s, expected {TONE_MIN} to {TONE_MAX}')
        if b['gap_frames'] > GAP_FRAMES: errors.append(f'burst {i}: {b["gap_frames"]} silent frames in a row inside it (at most {GAP_FRAMES})')
        for c, (ch, hz) in enumerate(zip(b['channels'], want)):
            if abs(ch['hz'] - hz) > FREQ_TOLERANCE: errors.append(f'burst {i} channel {c}: {ch["hz"]} Hz, expected {hz}')
            if ch['impure_blocks']: errors.append(f'burst {i} channel {c}: {ch["impure_blocks"]} blocks of 10 ms not a clean {hz} Hz sine (least {ch["purity"]})')
    return errors + cancelled(run)


# ---------------------------------------------------------------- drivers

def ring_words(m) -> list:
    """The ring's first 10 header words: magic, kind | version << 32, header length, position (frames written),
    epoch, running, rate, channels, sample bytes, capacity."""
    return list(struct.unpack_from('<10Q', m, 0))


def drive_ring(d: run_control.Driver):
    vm = d.connect()
    d.until(lambda t: len(re.findall(r'^TONE-START ', t, re.M)) >= 2 or re.search(r'^AUDIO-FAIL', t, re.M),
            run_control.VM_SECONDS - 30, 'burst B')
    answer, fd = vm.audio(timeout=30)
    d.control['audio'] = answer
    try:
        with mmap.mmap(fd, answer['size'], flags=mmap.MAP_SHARED, prot=mmap.PROT_READ) as m:
            time.sleep(1.0)                                  # past the stream's start
            t0, w0 = time.monotonic(), ring_words(m)
            time.sleep(RING_WINDOW)
            t1, w1 = time.monotonic(), ring_words(m)
            d.control['live'] = {'rate': round((w1[3] - w0[3]) / (t1 - t0), 1), 'running': [w0[5], w1[5]]}
            d.until(lambda t: re.search(r'^(AUDIO-READY|AUDIO-FAIL .*)$', t, re.M), run_control.VM_SECONDS - 30, 'AUDIO-READY')
            words = ring_words(m)
            d.control['header'] = words
            n = min(words[3], RING_FRAMES)
            start = (words[3] - n) % RING_FRAMES
            data = m[RING_HEADER:RING_HEADER + RING_FRAMES * 4]
            tail = (data + data)[start * 4:(start + n) * 4]
            d.control['ring_tail'] = {'frames': n, 'sha256': hashlib.sha256(tail).hexdigest()}
    finally:
        os.close(fd)
    d.control['quit'] = vm.call('quit')
    d.control['stopped'] = vm.wait_stopped()
    vm.close()


def judge_ring(run: Run) -> list:
    errors = judge_tone(run)
    c = run.control
    if c.get('audio') != {'kind': 'audio', 'version': 1, 'size': RING_HEADER + RING_FRAMES * 4}:
        errors.append(f'audio answered {c.get("audio")!r}')
    live = c.get('live') or {}
    if not abs(live.get('rate', 0) - RATE) <= RATE * RING_RATE_TOLERANCE or live.get('running') != [1, 1]:
        errors.append(f'while burst B played the ring advanced at {live.get("rate")} frames/s with running {live.get("running")} '
                      f'(expected {RATE} within {RING_RATE_TOLERANCE:.0%}, running 1)')
    h = c.get('header') or [0] * 10
    want = [RING_MAGIC, RING_KIND_AUDIO | 1 << 32, RING_HEADER, None, None, 0, RATE, CHANNELS, 2, RING_FRAMES]
    for i, (got, w) in enumerate(zip(h, want)):
        if w is not None and got != w: errors.append(f'ring header word {i}: {got:#x}, expected {w:#x}')
    if h[4] < 3: errors.append(f'ring epoch {h[4]}: expected at least 3 (two stream starts and the rebind\'s controller reset)')
    counted = (c.get('counters') or {}).get('frames')
    if h[3] != counted: errors.append(f'ring position {h[3]} frames, the counters {counted}')
    if c.get('ring_tail') != c.get('wav_tail'): errors.append(f'the ring\'s last frames {c.get("ring_tail")} are not the WAV\'s {c.get("wav_tail")}')
    return errors


def drive(d: run_control.Driver):
    vm = d.connect()
    d.until(lambda t: re.search(r'^(AUDIO-READY|AUDIO-FAIL .*)$', t, re.M), run_control.VM_SECONDS - 30, 'AUDIO-READY')
    d.control['quit'] = vm.call('quit')
    d.control['stopped'] = vm.wait_stopped()
    vm.close()


@dataclasses.dataclass(frozen=True)
class Case:
    judge: object
    drive: object


CASES = {
    'audio-probe': Case(judge_probe, drive),
    'audio-tone': Case(judge_tone, drive),
    'audio-ring': Case(judge_ring, drive_ring),
}


def boot(args, name: str, work: Path) -> Run:
    wav = work.resolve() / 'audio.wav'
    args.set = [*getattr(args, 'set', []), f'debug.io.audio_wav={wav}', 'debug.run.counters=true']
    r = run_control.boot(args, name, work, CASES, 'audio_case')
    control = dict(r.control, counters=counters(r.stderr))
    try:
        data = wav.read_bytes()
        control['wav'] = analyse(data)
        if (tail := control.get('ring_tail')) and tail['frames'] * 4 <= len(data) - 44:
            control['wav_tail'] = {'frames': tail['frames'], 'sha256': hashlib.sha256(data[len(data) - tail['frames'] * 4:]).hexdigest()}
    except (OSError, ValueError) as e: control['wav'] = f'{type(e).__name__}: {e}'
    return dataclasses.replace(r, control=control)


def prepare(args):
    tone = args.pcm_tone.read_bytes()
    assert tone[:4] == b'\x7fELF' and int.from_bytes(tone[18:20], 'little') == 62, 'pcm_tone: not an x86-64 program'
    run_control.prepare(args, INIT, MODULES, APPLETS, 'audio.cpio', {PCM_TONE: args.pcm_tone},
                        "natemu's HDA controller driven by the stock snd_hda_intel driver and pcm_tone (tests/devices)")


def run(args):
    return run_control.run(args, CASES, boot)


# ---------------------------------------------------------------- self-check

def tone_wav(parts: list) -> bytes:
    """A WAV of `parts`: (seconds, left Hz, right Hz) with Hz 0 for silence, phase 0 at each part's start."""
    samples = array.array('h')
    for seconds, left, right in parts:
        for f in range(int(seconds * RATE)):
            for hz in (left, right):
                samples.append(round(16384 * math.sin(2 * math.pi * hz * (f % RATE) / RATE)) if hz else 0)
    if sys.byteorder != 'little': samples.byteswap()
    body = samples.tobytes()
    return (b'RIFF' + struct.pack('<I', 36 + len(body)) + b'WAVEfmt ' + struct.pack('<IHHIIHH', 16, 1, 2, RATE, RATE * 4, 4, 16)
            + b'data' + struct.pack('<I', len(body)) + body)


def self_check():
    subprocess.run(['sh', '-n'], input=INIT, text=True, check=True)
    assert '@' not in INIT, 'a placeholder left in INIT'
    assert '\n  audio-tone|audio-ring) case_audio_tone;;\n' in INIT, 'audio-ring runs audio-tone\'s guest'
    for name in ('audio-probe',):
        assert f'\n  {name}) case_{name.replace("-", "_")};;\n' in INIT, f'{name}: no dispatch line in INIT'
    for name in ('audio-probe', 'audio-tone'):
        assert f'\ncase_{name.replace("-", "_")}() {{\n' in INIT, f'{name}: no case function in INIT'
    loaded = set(re.findall(r'modprobe (\w+)', INIT))
    assert loaded == set(MODULES), f'the init loads {sorted(loaded)}, MODULES are {sorted(MODULES)}'
    source = (Path(__file__).resolve().parent / 'pcm_tone.c').read_text()
    defines = dict(re.findall(r'^#define (\w+) (\d+)\b', source, re.M))
    assert (int(defines['RATE']), int(defines['CHANNELS'])) == (RATE, CHANNELS), defines
    assert int(defines['PERIOD']) * 4 % 128 == 0, 'snd_hda_intel wants periods of whole 128-byte units'
    assert 'TONE-DONE frames=%ld xruns=%u' in source and 'TONE-FAIL %s: %s' in source
    neg = self_check_judges()
    print(f'Init shell syntax, {len(CASES)} case dispatches, pcm_tone.c\'s constants, and {neg} negative controls passed; '
          f'no VM launched.')


def self_check_judges() -> int:
    quiet = (1.0, 0, 0)
    good_wav = tone_wav([quiet, (5.0, *BURSTS[0]), (2.0, 0, 0), (5.0, *BURSTS[1]), quiet])
    a = analyse(good_wav)
    assert [len(a['bursts'])] == [2] and a['bursts'][0]['channels'][0]['impure_blocks'] == 0, a
    codec = (f'Codec: Generic\nVendor Id: {VENDOR}\nNode 0x02 [Audio Output] wcaps 0x11: Stereo\n'
             'Node 0x03 [Pin Complex] wcaps 0x40010c: Stereo Amp-Out\n')
    probe = (f'AUDIO-PCI 0000:00:02.0 {HDA_ID}\nAUDIO-CARDS-BEGIN\n 0 [Intel          ]: HDA-Intel - HDA Intel\n'
             f'                      HDA Intel at 0xe0000000 irq 16\nAUDIO-CARDS-END\nAUDIO-CODEC-BEGIN\n{codec}AUDIO-CODEC-END\n'
             'AUDIO-PLAYBACK /dev/snd/pcmC0D0p\n')
    tail = 'AUDIO-DMESG-BEGIN\n[    1.0] snd_hda_intel 0000:00:02.0: enabling device\nAUDIO-DMESG-END\nAUDIO-READY\n'
    quit = {'quit': {}, 'stopped': 'cancelled', 'socket_left': False,
            'counters': {'late_fetch': 0, 'exits': {'accesses': 10, 'per_stream_second': 1.0}}}
    host = 'natemu-hda {}\nnatemu: Cancelled\n'

    def serial(case, body):
        return f'AUDIO-BEGIN case={case} cpus=1 kernel={KVER}\n{probe}{body}{tail}'
    done = f'TONE-DONE frames={TONE_SECONDS * RATE} xruns=0\n'
    good_probe = Run('audio-probe', 1, serial('audio-probe', ''), host, 2, False, dict(quit))
    good_tone = Run('audio-tone', 1, serial('audio-tone', f'{done}AUDIO-REBOUND 0000:00:02.0 /dev/snd/pcmC0D0p\n{done}'), host, 2,
                    False, dict(quit, wav=a))
    tail = {'frames': RING_FRAMES, 'sha256': 'ab' * 32}
    header = [RING_MAGIC, RING_KIND_AUDIO | 1 << 32, RING_HEADER, 500000, 6, 0, RATE, CHANNELS, 2, RING_FRAMES]
    good_ring = dataclasses.replace(good_tone, case='audio-ring', serial=good_tone.serial.replace('case=audio-tone', 'case=audio-ring'), control=dict(
        good_tone.control, audio={'kind': 'audio', 'version': 1, 'size': RING_HEADER + RING_FRAMES * 4},
        live={'rate': 47990.0, 'running': [1, 1]}, header=header, ring_tail=tail, wav_tail=dict(tail),
        counters=dict(good_tone.control['counters'], frames=500000)))
    for good in (good_probe, good_tone, good_ring):
        assert not CASES[good.case].judge(good), (good.case, CASES[good.case].judge(good))
    assert counters('natemu-hda {"reads": {"LPIB": 30}, "writes": {"CTL": 2}, "stream_seconds": 2.0}\n')['exits'] == {'accesses': 32, 'per_stream_second': 16.0}

    def wav(parts):
        return analyse(tone_wav(parts))
    glitch = tone_wav([quiet, (5.0, *BURSTS[0]), (2.0, 0, 0), (5.0, *BURSTS[1]), quiet])
    skip = bytearray(glitch); cut = 44 + 4 * (RATE * 8 + 1234)
    del skip[cut:cut + 4 * 37]                        # 37 frames dropped from burst B: a phase jump
    hole = bytearray(glitch); at = 44 + 4 * (RATE * 3)
    hole[at:at + 4 * 200] = bytes(4 * 200)            # 200 frames of silence in burst A
    ctl = lambda r, **kw: dataclasses.replace(r, control=dict(r.control, **kw))
    swap = lambda r, old, new: dataclasses.replace(r, serial=r.serial.replace(old, new, 1))
    bad = {
        'wrong frequency': ctl(good_tone, wav=wav([quiet, (5.0, 1004, 1500), (2.0, 0, 0), (5.0, *BURSTS[1]), quiet])),
        'channels swapped': ctl(good_tone, wav=wav([quiet, (5.0, 1500, 1000), (2.0, 0, 0), (5.0, *BURSTS[1]), quiet])),
        'short burst': ctl(good_tone, wav=wav([quiet, (4.5, *BURSTS[0]), (2.0, 0, 0), (5.0, *BURSTS[1]), quiet])),
        'one burst': ctl(good_tone, wav=wav([quiet, (5.0, *BURSTS[0]), quiet])),
        'skipped frames': ctl(good_tone, wav=analyse(bytes(skip[:4]) + struct.pack('<I', len(skip) - 8) + bytes(skip[8:40])
                                                     + struct.pack('<I', len(skip) - 44) + bytes(skip[44:]))),
        'silence inside': ctl(good_tone, wav=analyse(bytes(hole))),
        'no WAV': ctl(good_tone, wav='FileNotFoundError: audio.wav'),
        'late fetch': ctl(good_tone, counters={'late_fetch': 3}),
        'no counters': ctl(good_probe, counters=None),
        'underrun': swap(good_tone, 'xruns=0', 'xruns=1'),
        'no rebind': swap(good_tone, 'AUDIO-REBOUND', 'AUDIO-NOT'),
        'polling': swap(good_probe, 'enabling device', 'azx_get_response timeout, switching to polling mode'),
        'single_cmd': swap(good_probe, 'enabling device', 'switching to single_cmd mode'),
        'no codecs': swap(good_probe, 'enabling device', 'no codecs found!'.replace('no', 'No')),
        'position buffer': swap(good_probe, 'enabling device', 'Invalid position buffer, using LPIB read method instead.'),
        'irq timing': swap(good_probe, 'enabling device', 'IRQ timing workaround is activated for card #0.'),
        'other card': swap(good_probe, 'HDA-Intel - HDA Intel', 'Dummy - Dummy'),
        'other codec': swap(good_probe, VENDOR, '0x10ec0662'),
        'no pin': swap(good_probe, 'Node 0x03 [Pin Complex]', 'Node 0x03 [Audio Mixer]'),
        'no function': swap(good_probe, HDA_ID, '0x1af4 0x1000'),
        'guest failed': swap(good_probe, 'AUDIO-READY', 'AUDIO-FAIL no playback node after 20 s\nAUDIO-READY'),
        'oops': swap(good_probe, 'AUDIO-READY', 'Oops: 0000 [#1]\nAUDIO-READY'),
        'no READY': swap(good_probe, 'AUDIO-READY\n', ''),
        'no dmesg': swap(good_probe, 'AUDIO-DMESG-END', 'AUDIO-DMESG-OVER'),
        'not cancelled': ctl(good_probe, stopped='power_off'),
        'timeout': dataclasses.replace(good_probe, timeout=True),
        'ring: no answer': ctl(good_ring, audio={'code': -32001, 'data': {'device': 'audio'}}),
        'ring: stalled': ctl(good_ring, live={'rate': 0.0, 'running': [1, 1]}),
        'ring: half speed': ctl(good_ring, live={'rate': 24000.0, 'running': [1, 1]}),
        'ring: not running': ctl(good_ring, live={'rate': 48000.0, 'running': [0, 0]}),
        'ring: still running': ctl(good_ring, header=header[:5] + [1] + header[6:]),
        'ring: other kind': ctl(good_ring, header=header[:1] + [2 | 1 << 32] + header[2:]),
        'ring: other rate': ctl(good_ring, header=header[:6] + [44100] + header[7:]),
        'ring: no epochs': ctl(good_ring, header=header[:4] + [2] + header[5:]),
        'ring: position': ctl(good_ring, header=header[:3] + [499999] + header[4:]),
        'ring: other data': ctl(good_ring, wav_tail={'frames': RING_FRAMES, 'sha256': 'cd' * 32}),
        'ring: tone judged': ctl(good_ring, wav=wav([quiet, (5.0, *BURSTS[0]), quiet])),
    }
    for what, r in bad.items(): assert CASES[r.case].judge(r), f'{what}: passed'
    expect = {'skipped frames': 'not a clean', 'silence inside': 'silent frames', 'wrong frequency': 'expected 1000',
              'channels swapped': 'channel 0', 'late fetch': 'late fetches', 'polling': 'fell back'}
    for what, words in expect.items():
        assert any(words in e for e in CASES[bad[what].case].judge(bad[what])), (what, CASES[bad[what].case].judge(bad[what]))
    return len(bad)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest='command', required=True)
    prep = sub.add_parser('prepare')
    for name in ('kernel-deb', 'kernel', 'busybox-deb', 'pcm-tone', 'out'): prep.add_argument('--' + name, type=Path, required=True)
    runner = sub.add_parser('run')
    for name in ('natemu', 'launch', 'inputs', 'out'): runner.add_argument('--' + name, type=Path, required=True)
    runner.add_argument('--lock', type=Path, default=VM_LOCK, help='the VM lock file, held shared (default: the state root\'s)')
    runner.add_argument('--case', choices=sorted(CASES), required=True)
    runner.add_argument('--vcpus', type=int, default=1)
    sub.add_parser('self-check')
    args = parser.parse_args()
    if args.command == 'prepare': return prepare(args)
    if args.command == 'self-check': return self_check()
    return run(args)


if __name__ == '__main__':
    testenv.require_framework(__file__)
    raise SystemExit(main())
