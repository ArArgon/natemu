//! The guest's sound (docs/guide/control-api.md#audio): natemu's audio ring mapped read-only, played through Core
//! Audio's default output unit by a render callback. The bindings are the dozen AudioToolbox calls this needs, written
//! here (no crate).
//!
//! The player ([`Player::fill`]) keeps its own cursor in the ring, a target behind natemu's position ([`TARGET`], or two
//! of the output's callbacks if those are longer), and trims its rate by at most [`TRIM`] (linear interpolation) to stay
//! there, so the Mac's output clock and natemu's (the same Mac's, but sampled by different code) never drift apart.
//! Fewer frames than asked: what is there, then silence, counted as an underrun while the guest's stream runs, and the
//! cursor re-anchored when frames come again. More than [`BEHIND`] behind, or the frames overwritten: jump to the
//! target. An epoch change (the guest started or reset its stream): the cursor stays where it is (what follows it is the
//! old stream's unplayed tail, then the new stream), silence until the target's frames exist beyond it, nothing
//! counted. The callback never locks or allocates.
use std::ffi::c_void;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicU64, Ordering::*};

pub const RATE: u32 = 48000;
const CHANNELS: usize = 2;
const HEADER: usize = 16384;
/// The header's words (crates/host/src/hda: kind 1 of the shared objects).
const MAGIC: u64 = u64::from_le_bytes(*b"NTMSHM01");
const KIND_VERSION: u64 = 1 | 1 << 32;
const W_SEQ: usize = 3;
const W_EPOCH: usize = 4;
const W_RUNNING: usize = 5;
const W_RATE: usize = 6;
const W_CAPACITY: usize = 9;
/// 40 ms behind natemu's position.
pub const TARGET: u64 = RATE as u64 / 25;
/// More than 250 ms behind: jump to the target.
pub const BEHIND: u64 = RATE as u64 / 4;
/// The largest rate trim: 0.2 %.
pub const TRIM: f64 = 0.002;

/// What the player reads: the ring's header words and frames.
pub trait Ring {
    fn word(&self, i: usize) -> u64;
    fn capacity(&self) -> u64;
    /// Frame `f` (counted from the first ever written) as (left, right).
    fn frame(&self, f: u64) -> [i16; 2];
}

/// The ring mapped read-only.
pub struct Mapped {
    base: *const u8,
    len: usize,
    capacity: u64,
}

// Shared memory this process only reads; natemu writes it.
unsafe impl Send for Mapped {}
unsafe impl Sync for Mapped {}

impl Mapped {
    pub fn map(fd: &OwnedFd, size: u64) -> io::Result<Mapped> {
        let len = usize::try_from(size).map_err(|_| io::Error::other("ring size does not fit"))?;
        if len < HEADER {
            return Err(io::Error::other(format!("audio ring of {len} bytes: smaller than its header")));
        }
        let p = unsafe { libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ, libc::MAP_SHARED, fd.as_raw_fd(), 0) };
        if p == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let mut m = Mapped { base: p.cast(), len, capacity: 0 };
        let capacity = m.word(W_CAPACITY);
        let fits = capacity > 0 && (HEADER as u64).checked_add(capacity * 4).is_some_and(|end| end <= len as u64);
        if m.word(0) != MAGIC || m.word(1) != KIND_VERSION || m.word(W_RATE) != u64::from(RATE) || !fits {
            return Err(io::Error::other("not an audio ring this viewer plays (kind 1, version 1, 48 kHz)"));
        }
        m.capacity = capacity;
        Ok(m)
    }
}

impl Drop for Mapped {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.base as *mut c_void, self.len) };
    }
}

impl Ring for Mapped {
    fn word(&self, i: usize) -> u64 {
        // An atomic load: natemu stores the position with release after the frames it counts.
        unsafe { (*(self.base.add(i * 8) as *const AtomicU64)).load(Acquire) }
    }
    fn capacity(&self) -> u64 {
        self.capacity
    }
    fn frame(&self, f: u64) -> [i16; 2] {
        let at = HEADER + (f % self.capacity) as usize * 4;
        let w = unsafe { std::ptr::read_volatile(self.base.add(at) as *const u32) };
        [w as u16 as i16, (w >> 16) as u16 as i16]
    }
}

/// The player's state: its cursor (a fractional frame), the epoch it follows and its counts.
#[derive(Default)]
pub struct Player {
    pos: Option<f64>,
    /// After an epoch change: the frame to start from, once the target's frames exist beyond it.
    wait: Option<u64>,
    epoch: u64,
    starved: bool,
    pub underruns: u64,
    pub jumps: u64,
}

impl Player {
    /// Fills `out` (interleaved stereo) from `ring`.
    pub fn fill<R: Ring>(&mut self, ring: &R, out: &mut [i16]) {
        let seq = ring.word(W_SEQ);
        let epoch = ring.word(W_EPOCH);
        let running = ring.word(W_RUNNING) != 0;
        let frames = out.len() / CHANNELS;
        let target = TARGET.max(2 * frames as u64);
        let anchor = seq.saturating_sub(target) as f64;
        if epoch != self.epoch {
            self.epoch = epoch;
            self.starved = false;
            // Never back: from the frame under the cursor (or, with none yet, a target behind the position).
            let from = self.pos.map_or(anchor, |p| p.floor().min(seq as f64));
            self.wait = Some(from as u64);
        }
        if let Some(from) = self.wait {
            if seq < from + target && seq.saturating_sub(from) < ring.capacity() {
                out.fill(0);
                return;
            }
            self.wait = None;
            self.pos = Some(from as f64);
        }
        let mut pos = match self.pos {
            Some(p) if self.starved && (seq as f64) > p + 1.0 => {
                self.starved = false;
                anchor.max(p)
            }
            Some(p) => p,
            None => anchor,
        };
        let lag = seq as f64 - pos;
        if lag > BEHIND as f64 || lag > (ring.capacity() - 1) as f64 || lag < 0.0 {
            self.jumps += 1;
            pos = anchor;
        }
        let error = ((seq as f64 - pos) - target as f64) / target as f64;
        // A stopped stream drains at the plain rate, its last frame included.
        let step = if running { 1.0 + TRIM * error.clamp(-1.0, 1.0) } else { 1.0 };
        let mut short = false;
        for i in 0..frames {
            let f = pos.floor();
            let n = f as u64;
            if n + 1 >= seq && (running || n >= seq) {
                // The frame after `n` is not there yet: the rest is silence.
                out[i * CHANNELS..].fill(0);
                short = true;
                break;
            }
            let t = pos - f;
            let a = ring.frame(n);
            let b = if n + 1 < seq { ring.frame(n + 1) } else { a };
            for c in 0..CHANNELS {
                out[i * CHANNELS + c] = (f64::from(a[c]) + (f64::from(b[c]) - f64::from(a[c])) * t).round() as i16;
            }
            pos += step;
        }
        if short {
            if running && !self.starved {
                self.underruns += 1;
            }
            self.starved = true;
        }
        self.pos = Some(pos);
    }
}

// ---------------------------------------------------------------- Core Audio (AudioToolbox)

#[repr(C)]
struct ComponentDescription {
    kind: u32,
    sub_kind: u32,
    manufacturer: u32,
    flags: u32,
    flags_mask: u32,
}

#[repr(C)]
struct StreamDescription {
    sample_rate: f64,
    format_id: u32,
    format_flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels_per_frame: u32,
    bits_per_channel: u32,
    reserved: u32,
}

#[repr(C)]
struct Buffer {
    channels: u32,
    bytes: u32,
    data: *mut c_void,
}

#[repr(C)]
struct BufferList {
    count: u32,
    buffers: [Buffer; 1],
}

type RenderProc = extern "C" fn(*mut c_void, *mut u32, *const c_void, u32, u32, *mut BufferList) -> i32;

#[repr(C)]
struct RenderCallback {
    proc_: RenderProc,
    context: *mut c_void,
}

type Unit = *mut c_void;

#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    fn AudioComponentFindNext(after: *mut c_void, desc: *const ComponentDescription) -> *mut c_void;
    fn AudioComponentInstanceNew(component: *mut c_void, out: *mut Unit) -> i32;
    fn AudioComponentInstanceDispose(unit: Unit) -> i32;
    fn AudioUnitSetProperty(unit: Unit, id: u32, scope: u32, element: u32, data: *const c_void, size: u32) -> i32;
    fn AudioUnitInitialize(unit: Unit) -> i32;
    fn AudioUnitUninitialize(unit: Unit) -> i32;
    fn AudioOutputUnitStart(unit: Unit) -> i32;
    fn AudioOutputUnitStop(unit: Unit) -> i32;
}

const fn four(c: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*c)
}
const TYPE_OUTPUT: u32 = four(b"auou");
const SUB_DEFAULT_OUTPUT: u32 = four(b"def ");
const APPLE: u32 = four(b"appl");
const FORMAT_LINEAR_PCM: u32 = four(b"lpcm");
const FLAG_SIGNED: u32 = 1 << 2;
const FLAG_PACKED: u32 = 1 << 3;
const PROPERTY_STREAM_FORMAT: u32 = 8;
const PROPERTY_RENDER_CALLBACK: u32 = 23;
const SCOPE_INPUT: u32 = 1;

/// What the callback owns: the ring and the player. Boxed, so its address stays put while the unit runs.
struct Source<R: Ring> {
    ring: R,
    player: Player,
    underruns: AtomicU64,
}

extern "C" fn render<R: Ring>(
    context: *mut c_void,
    _flags: *mut u32,
    _time: *const c_void,
    _bus: u32,
    frames: u32,
    data: *mut BufferList,
) -> i32 {
    let source = context as *mut Source<R>;
    let list = unsafe { &mut *data };
    if list.count == 0 || list.buffers[0].data.is_null() {
        return 0;
    }
    let n = (frames as usize * CHANNELS).min(list.buffers[0].bytes as usize / 2);
    let out = unsafe { std::slice::from_raw_parts_mut(list.buffers[0].data as *mut i16, n) };
    // The player and ring are the callback's alone while the unit runs; the counter is shared, read as an atomic.
    let (player, ring) = unsafe { (&mut *std::ptr::addr_of_mut!((*source).player), &*std::ptr::addr_of!((*source).ring)) };
    player.fill(ring, out);
    unsafe { &*std::ptr::addr_of!((*source).underruns) }.store(player.underruns, Relaxed);
    0
}

/// The default output playing a ring; stopped when dropped.
pub struct Output<R: Ring> {
    unit: Unit,
    /// The callback's, from `Box::into_raw`: only the callback makes a reference to the player, and this side reads
    /// the atomic through the raw pointer or takes the box back once the unit has stopped.
    source: *mut Source<R>,
}

// The unit is only started and stopped from the thread that owns this value.
unsafe impl<R: Ring + Send> Send for Output<R> {}

impl<R: Ring> Output<R> {
    pub fn start(ring: R) -> Result<Output<R>, String> {
        let desc = ComponentDescription { kind: TYPE_OUTPUT, sub_kind: SUB_DEFAULT_OUTPUT, manufacturer: APPLE, flags: 0, flags_mask: 0 };
        let component = unsafe { AudioComponentFindNext(std::ptr::null_mut(), &desc) };
        if component.is_null() {
            return Err("no default audio output".into());
        }
        let mut unit: Unit = std::ptr::null_mut();
        check(unsafe { AudioComponentInstanceNew(component, &mut unit) }, "AudioComponentInstanceNew")?;
        let source = Box::into_raw(Box::new(Source { ring, player: Player::default(), underruns: AtomicU64::new(0) }));
        let out = Output { unit, source };
        let format = StreamDescription {
            sample_rate: f64::from(RATE),
            format_id: FORMAT_LINEAR_PCM,
            format_flags: FLAG_SIGNED | FLAG_PACKED,
            bytes_per_packet: 4,
            frames_per_packet: 1,
            bytes_per_frame: 4,
            channels_per_frame: CHANNELS as u32,
            bits_per_channel: 16,
            reserved: 0,
        };
        let callback = RenderCallback { proc_: render::<R>, context: out.source.cast() };
        unsafe {
            check(set(out.unit, PROPERTY_STREAM_FORMAT, &format), "the stream format")?;
            check(set(out.unit, PROPERTY_RENDER_CALLBACK, &callback), "the render callback")?;
            check(AudioUnitInitialize(out.unit), "AudioUnitInitialize")?;
            check(AudioOutputUnitStart(out.unit), "AudioOutputUnitStart")?;
        }
        Ok(out)
    }

    /// Stops the output: the player as the callback left it.
    #[cfg(test)]
    fn stop(self) -> Player {
        unsafe {
            AudioOutputUnitStop(self.unit);
            std::mem::take(&mut (*self.source).player)
        }
    }

    /// Underruns while the guest's stream ran (the callback's count, read at any time).
    pub fn underruns(&self) -> u64 {
        unsafe { &*std::ptr::addr_of!((*self.source).underruns) }.load(Relaxed)
    }
}

impl<R: Ring> Drop for Output<R> {
    fn drop(&mut self) {
        unsafe {
            AudioOutputUnitStop(self.unit);
            AudioUnitUninitialize(self.unit);
            AudioComponentInstanceDispose(self.unit);
            // The unit is gone: no callback runs any more.
            drop(Box::from_raw(self.source));
        }
    }
}

unsafe fn set<T>(unit: Unit, id: u32, value: &T) -> i32 {
    unsafe { AudioUnitSetProperty(unit, id, SCOPE_INPUT, 0, (value as *const T).cast(), size_of::<T>() as u32) }
}

fn check(status: i32, what: &str) -> Result<(), String> {
    if status == 0 { Ok(()) } else { Err(format!("Core Audio: {what} failed ({status})")) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    /// A ring in memory: frame f is (f mod 30000, -(f mod 30000)) unless set otherwise.
    struct Fake {
        seq: Cell<u64>,
        epoch: Cell<u64>,
        running: Cell<u64>,
    }
    impl Fake {
        fn new(seq: u64) -> Fake {
            Fake { seq: Cell::new(seq), epoch: Cell::new(1), running: Cell::new(1) }
        }
    }
    impl Ring for Fake {
        fn word(&self, i: usize) -> u64 {
            match i {
                W_SEQ => self.seq.get(),
                W_EPOCH => self.epoch.get(),
                W_RUNNING => self.running.get(),
                _ => 0,
            }
        }
        fn capacity(&self) -> u64 {
            65536
        }
        fn frame(&self, f: u64) -> [i16; 2] {
            let v = (f % 30000) as i16;
            [v, -v]
        }
    }

    /// Plays `periods` callbacks of `n` frames while natemu writes `per` frames before each; the frames played.
    fn play(p: &mut Player, ring: &Fake, periods: usize, n: usize, per: u64) -> Vec<i16> {
        let mut all = Vec::new();
        let mut out = vec![0i16; n * 2];
        for _ in 0..periods {
            ring.seq.set(ring.seq.get() + per);
            p.fill(ring, &mut out);
            all.extend_from_slice(&out);
        }
        all
    }

    #[test]
    fn plays_target_behind_in_order() {
        let ring = Fake::new(100_000);
        let mut p = Player::default();
        let out = play(&mut p, &ring, 10, 512, 512);
        // The first frame played is 40 ms behind the position after the first write.
        assert_eq!(out[0], ((100_512 - TARGET) % 30000) as i16);
        // At the target the rate is exact: consecutive frames, the right channel the left's negation.
        for w in out.chunks_exact(2).collect::<Vec<_>>().windows(2) {
            assert_eq!(w[1][0], w[0][0] + 1);
            assert_eq!(w[1][1], -w[1][0]);
        }
        assert_eq!((p.underruns, p.jumps), (0, 0));
    }

    #[test]
    fn trims_toward_the_target() {
        // natemu writes 0.05 % faster than the output takes (one frame more every fourth period of 480): untrimmed the
        // lag would grow by 2500 frames over these 100 s; trimmed it settles where the trim matches the drift, a
        // quarter of the target above it (proportional: 0.002 x 0.26 = 0.05 %).
        let ring = Fake::new(100_000);
        let mut p = Player::default();
        for i in 0..10_000u64 {
            play(&mut p, &ring, 1, 480, 480 + u64::from(i % 4 == 0));
        }
        // The lag as the next callback sees it (before it plays its 480 frames).
        let over = (ring.seq.get() as f64 + 480.0 - p.pos.unwrap() - TARGET as f64) / TARGET as f64;
        assert!((0.15..0.35).contains(&over), "{over}");
        assert_eq!((p.jumps, p.underruns), (0, 0));
    }

    #[test]
    fn underrun_is_silence_counted_once_and_reanchors() {
        let ring = Fake::new(100_000);
        let mut p = Player::default();
        play(&mut p, &ring, 4, 512, 512);
        // natemu stops writing (the guest fell behind) while its stream runs: silence, one underrun however long.
        let out = play(&mut p, &ring, 10, 512, 0);
        assert!(out[out.len() - 2..].iter().all(|&s| s == 0));
        assert_eq!(p.underruns, 1);
        // Frames come again: re-anchored to the target behind the new position.
        let out = play(&mut p, &ring, 1, 512, 4096);
        assert_eq!(out[0], ((ring.seq.get() - TARGET) % 30000) as i16);
        assert_eq!(p.underruns, 1);
        // Stopped stream: running clear, silence is not an underrun.
        ring.running.set(0);
        play(&mut p, &ring, 20, 512, 0);
        assert_eq!(p.underruns, 1);
    }

    /// A ring natemu fills at 48 kHz from `start` (silence).
    struct Clocked {
        start: std::time::Instant,
    }
    impl Ring for Clocked {
        fn word(&self, i: usize) -> u64 {
            match i {
                W_SEQ => 100_000 + (self.start.elapsed().as_secs_f64() * f64::from(RATE)) as u64,
                W_EPOCH | W_RUNNING => 1,
                _ => 0,
            }
        }
        fn capacity(&self) -> u64 {
            65536
        }
        fn frame(&self, _: u64) -> [i16; 2] {
            [0, 0]
        }
    }

    /// The default output pulls frames through the callback at about 48 kHz (no sound: the ring is silence). Ignored in
    /// test runs: it needs a session that can reach the Mac's sound server (an agent's or ssh session cannot: there even
    /// `afplay` fails with -66681); run it by hand with `cargo test -p natemu-viewer -- --ignored core_audio`.
    #[test]
    #[ignore = "needs the Mac's sound server"]
    fn core_audio_pulls_the_ring() {
        let start = std::time::Instant::now();
        let out = Output::start(Clocked { start }).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(600));
        let p = out.stop();
        let played = p.pos.expect("the callback never ran") - 100_000.0;
        let seconds = start.elapsed().as_secs_f64();
        assert!(played > 0.5 * seconds * f64::from(RATE) && played < 1.1 * seconds * f64::from(RATE), "{played} frames in {seconds} s");
    }

    #[test]
    fn far_behind_jumps() {
        let ring = Fake::new(100_000);
        let mut p = Player::default();
        play(&mut p, &ring, 2, 512, 512);
        // The output stalled (the Mac was busy): natemu wrote 300 ms meanwhile.
        let out = play(&mut p, &ring, 1, 512, 14_400);
        assert_eq!(p.jumps, 1);
        assert_eq!(out[0], ((ring.seq.get() - TARGET) % 30000) as i16);
        assert_eq!(p.underruns, 0);
    }

    /// A new epoch (the guest restarted its stream) keeps the cursor: the old stream drained to its last frame is never
    /// played again; silence until the target's frames of the new stream exist; then the new stream from its first
    /// frame, in order. Nothing is counted.
    #[test]
    fn a_new_epoch_keeps_the_cursor_and_waits_for_the_target() {
        let ring = Fake::new(100_000);
        let mut p = Player::default();
        play(&mut p, &ring, 8, 512, 512);
        // The stream stops: the player drains what is left, its last frame included.
        ring.running.set(0);
        play(&mut p, &ring, 8, 512, 0);
        let end = ring.seq.get();
        assert_eq!(p.pos.unwrap().floor() as u64, end, "drained to the old stream's end");
        // The new stream: 512 frames a callback; silence until 1920 exist past the cursor (four callbacks).
        ring.epoch.set(2);
        ring.running.set(1);
        let quiet = play(&mut p, &ring, 3, 512, 512);
        assert!(quiet.iter().all(|&s| s == 0), "silence while the cushion builds");
        let out = play(&mut p, &ring, 4, 512, 512);
        assert_eq!(out[0], (end % 30000) as i16, "the new stream's first frame first");
        for w in out.chunks_exact(2).collect::<Vec<_>>().windows(2) {
            assert_eq!(w[1][0], w[0][0] + 1, "in order, nothing replayed");
        }
        assert_eq!((p.underruns, p.jumps), (0, 0));
    }

    /// The first stream of a VM (the position under the target): silence until the target's frames exist, then frame 0.
    /// A long callback (4096 frames) raises the target to two callbacks.
    #[test]
    fn the_first_stream_builds_its_cushion() {
        let ring = Fake::new(0);
        let mut p = Player::default();
        let quiet = play(&mut p, &ring, 3, 512, 512);
        assert!(quiet.iter().all(|&s| s == 0));
        let out = play(&mut p, &ring, 1, 512, 512);
        assert_eq!(out[0], 0);
        assert_eq!((p.underruns, p.jumps), (0, 0));
        let ring = Fake::new(100_000);
        let mut p = Player::default();
        play(&mut p, &ring, 4, 4096, 4096);
        let lag = ring.seq.get() as f64 + 4096.0 - p.pos.unwrap();
        assert!((lag - 8192.0).abs() < 2.0, "{lag}");
    }
}
