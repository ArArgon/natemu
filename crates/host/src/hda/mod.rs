//! Intel High Definition Audio controller (ICH6, `8086:2668`) with one output stream and a one-path codec
//! (`codec.rs`), written from the Intel High Definition Audio Specification 1.0a. Playback only: 48 kHz, 16-bit stereo.
//! Design: docs/design/devices.md, "Audio".
//!
//! **Threads.** Register handlers run on the vCPU's thread and never touch guest memory. One owner thread (`hda`,
//! time-constraint policy) does every guest copy through `Backing::copy_guest_windowless`: the CORB/RIRB exchange and
//! the stream's fetches. Each copy is admitted by a [`CopyPermit`] the owner takes under the state mutex.
//!
//! **Stream clock.** A stream started at V₀ is at byte `base + frames(V - V₀) x 4` (48 kHz of V exactly); LPIB is that
//! modulo CBL, so a register read gives an exact value. The owner fetches the data behind that position each tick (1 ms,
//! or the next buffer-completion crossing if sooner), up to FIFOS bytes ahead, and publishes the same position it
//! tested to the DMA position buffer: an interrupt is raised only for IOC entries whose end that published position has
//! reached. Lateness delays fetches and interrupts, never the position.
//!
//! **Stops.** RUN 1->0, SRST 0->1, CRST 1->0, a DPLBASE change and Bus Master off cancel the pending permit; if a copy
//! was already granted the effect waits for the owner to finish it, and until then the bit the guest polls reads its
//! old value (as AHCI's GHC.HR).
//!
//! **Output.** Frames go to the ring (a shared object of kind audio, handed to the viewer by the control method
//! `audio`) and, with `debug.io.audio_wav`, to a WAV file through its own writer thread (`wav.rs`).
pub mod codec;
pub mod wav;

use crate::{
    Result,
    devices::{Access, mask},
    execution::{
        Backing, Stops,
        io::{CopyPermit, Transfer},
    },
    irq::{Busy, Irqs},
    pci::{
        self as bus,
        configuration::{
            PciBarConfiguration, PciBarPrefetchable, PciBarRegionType, PciCapability, PciCapabilityId, PciClassCode,
            PciConfiguration, PciHeaderType, PciMultimediaSubclass,
        },
    },
    shared::{COMMON_LEN, KIND_AUDIO, PAGE, Shared},
    vm::Machine,
};
use codec::Codec;
use natemu_abi::clock::{count_at, scale};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed, Ordering::Release, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;
use wav::Wav;

const VENDOR_INTEL: u16 = 0x8086;
const DEVICE_ICH6_HDA: u16 = 0x2668;
const REVISION: u8 = 0x01;
const SUBSYSTEM_VENDOR: u16 = 0x1af4;
const SUBSYSTEM_ID: u16 = 0x1100;

const BAR_IDX: u8 = 0;
const BAR_LEN: u64 = 0x4000;
const REQUESTS: [(u8, bus::BarKind, u64); 1] = [(BAR_IDX, bus::BarKind::Mem32, BAR_LEN)];

const PCI_BUS_MASTER: u16 = 1 << 2;
const PCI_INTX_DISABLE: u16 = 1 << 10;
const PCI_INTERRUPT_STATUS: u32 = 1 << 19;
const PCI_INTA: u32 = 1 << 8;

// Registers (HDA 1.0a section 3.3).
const GCAP: u64 = 0x00;
const OUTPAY: u64 = 0x04;
const GCTL: u64 = 0x08;
const WAKEEN: u64 = 0x0c;
const INTCTL: u64 = 0x20;
const INTSTS: u64 = 0x24;
const WALCLK: u64 = 0x30;
const SSYNC_OLD: u64 = 0x34;
const SSYNC: u64 = 0x38;
const CORBLBASE: u64 = 0x40;
const CORBUBASE: u64 = 0x44;
const CORBWP: u64 = 0x48;
const CORBCTL: u64 = 0x4c;
const RIRBLBASE: u64 = 0x50;
const RIRBUBASE: u64 = 0x54;
const RIRBWP: u64 = 0x58;
const RIRBCTL: u64 = 0x5c;
const DPLBASE: u64 = 0x70;
const DPUBASE: u64 = 0x74;
const SD_CTL: u64 = 0x80;
const SD_LPIB: u64 = 0x84;
const SD_CBL: u64 = 0x88;
const SD_LVI: u64 = 0x8c;
const SD_FIFOS: u64 = 0x90;
const SD_BDPL: u64 = 0x98;
const SD_BDPU: u64 = 0x9c;
const WALCLK_ALIAS: u64 = 0x2030;
const SD_LPIB_ALIAS: u64 = 0x2084;

/// GCAP: one output stream (OSS 15:12), no input or bidirectional streams, no serial data out signals beyond one,
/// 64-bit addressing (bit 0).
const GCAP_VALUE: u32 = 0x1001;
const VMIN: u32 = 0x00;
const VMAJ: u32 = 0x01;
const OUTPAY_VALUE: u32 = 0x3c;
const INPAY_VALUE: u32 = 0x1d;

const GCTL_CRST: u32 = 1 << 0;
const GCTL_MASK: u32 = GCTL_CRST | 1 << 1 | 1 << 8; // CRST, FCNTRL, UNSOL
const INTCTL_SIE0: u32 = 1 << 0;
const INTCTL_CIE: u32 = 1 << 30;
const INTCTL_GIE: u32 = 1 << 31;
const CORBRP_RST: u16 = 1 << 15;
const CORBCTL_CMEIE: u8 = 1 << 0;
const CORBCTL_RUN: u8 = 1 << 1;
const CORBSTS_CMEI: u8 = 1 << 0;
const RIRBWP_RST: u16 = 1 << 15;
const RIRBCTL_RINTCTL: u8 = 1 << 0;
const RIRBCTL_DMAEN: u8 = 1 << 1;
const RIRBCTL_OIC: u8 = 1 << 2;
const RIRBSTS_RINTFL: u8 = 1 << 0;
const RIRBSTS_OIS: u8 = 1 << 2;
/// CORBSIZE/RIRBSIZE: only 256 entries (capability 7:4 = 0100b, size 1:0 = 10b, read-only with one size).
const RING_SIZE_VALUE: u8 = 0x42;
const RING_ENTRIES: u16 = 256;

const SD_CTL_SRST: u32 = 1 << 0;
const SD_CTL_RUN: u32 = 1 << 1;
const SD_CTL_IOCE: u32 = 1 << 2;
const SD_CTL_FEIE: u32 = 1 << 3;
const SD_CTL_DEIE: u32 = 1 << 4;
/// Stream control's writable bits: SRST, RUN, the interrupt enables, stripe (17:16), traffic priority (18), the
/// bidirectional direction bit (19) and the stream tag (23:20).
const SD_CTL_MASK: u32 = 0x00ff_001f;
const SD_STS_BCIS: u8 = 1 << 2;
const SD_STS_FIFOE: u8 = 1 << 3;
const SD_STS_DESE: u8 = 1 << 4;
const SD_STS_FIFORDY: u8 = 1 << 5;
/// FIFOS: the most bytes fetched ahead of the position, minus one (Linux adds one).
const FIFOS: u64 = 256;
/// The one format offered: 48 kHz, 16 bits per sample, two channels (SDnFMT).
const FORMAT_48K_16_2: u16 = 0x0011;

/// The stream engine's tick while a stream runs.
const TICK_HZ: u64 = 1000;
const COPY_TIMEOUT: Duration = Duration::from_secs(2);
/// The ring: frames of s16le L, R after a one-page header.
pub const RING_FRAMES: u64 = 65536;
/// One stream batch's most bytes and sample ranges: under the copy's limits, with room for the position's write.
const MAX_BATCH: u64 = (crate::execution::io::MAX_BYTES - 4096) as u64;
const MAX_BATCH_SPANS: usize = crate::execution::io::MAX_SPANS - 2;
pub const RING_VERSION: u32 = 1;
/// The ring's header fields after the common header (8-byte words from [`COMMON_LEN`]): its epoch (+1 at each stream
/// start and controller reset), whether the guest's stream runs, then the format's constants.
const RING_EPOCH: u64 = COMMON_LEN;
const RING_RUNNING: u64 = COMMON_LEN + 8;
const RING_RATE: u64 = COMMON_LEN + 16;
const RING_CHANNELS: u64 = COMMON_LEN + 24;
const RING_SAMPLE_BYTES: u64 = COMMON_LEN + 32;
const RING_CAPACITY: u64 = COMMON_LEN + 40;

/// The registers whose accesses the counters line names; everything else is `other`.
const NAMES: [&str; 17] = [
    "gctl", "statests", "intctl", "intsts", "walclk", "ssync", "corb", "rirb", "dpl", "sd_ctl", "sd_sts", "lpib", "sd_other",
    "gcap", "gsts", "ics", "other",
];
fn name_of(offset: u64) -> usize {
    match offset {
        0x08..=0x0b => 0,
        0x0c..=0x0f => 1,
        0x20..=0x23 => 2,
        0x24..=0x27 => 3,
        0x30..=0x33 | WALCLK_ALIAS..=0x2033 => 4,
        0x34..=0x3b => 5,
        0x40..=0x4f => 6,
        0x50..=0x5f => 7,
        0x70..=0x77 => 8,
        0x80..=0x82 => 9,
        0x83 => 10,
        0x84..=0x87 | SD_LPIB_ALIAS..=0x2087 => 11,
        0x88..=0x9f => 12,
        0x00..=0x07 => 13,
        0x10..=0x1f => 14,
        0x60..=0x6f => 15,
        _ => 16,
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the counters line reports (`debug.run.counters`).
#[derive(Default)]
struct Counts {
    reads: [AtomicU64; NAMES.len()],
    writes: [AtomicU64; NAMES.len()],
    frames: AtomicU64,
    iocs: AtomicU64,
    late_fetch: AtomicU64,
    format_mismatch: AtomicU64,
    bdl_mismatch: AtomicU64,
    /// The most a stream tick woke after its due V, in microseconds.
    lag_max_us: AtomicU64,
    /// V ticks the stream ran (finished runs).
    running: AtomicU64,
    verbs: AtomicU64,
}

/// 8-byte PCI Power Management capability (version 3, D0 and D3hot only).
struct PmCap([u8; 6]);
impl PciCapability for PmCap {
    fn bytes(&self) -> &[u8] {
        &self.0
    }
    fn id(&self) -> PciCapabilityId {
        PciCapabilityId::PowerManagement
    }
}

/// The owner's wake-up: a register change or a deadline.
#[derive(Default)]
struct Bell {
    rung: Mutex<bool>,
    signal: Condvar,
}
impl Bell {
    fn ring(&self) {
        *lock(&self.rung) = true;
        self.signal.notify_one();
    }
    fn wait(&self, timeout: Option<Duration>) {
        let mut rung = lock(&self.rung);
        if !*rung {
            rung = match timeout {
                Some(t) => self.signal.wait_timeout_while(rung, t, |r| !*r).unwrap_or_else(|e| e.into_inner()).0,
                None => self.signal.wait_while(rung, |r| !*r).unwrap_or_else(|e| e.into_inner()),
            };
        }
        *rung = false;
    }
}

/// A running stream: started at V `v0` at byte `base` (LPIB when RUN was set). `id` tells runs apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Running {
    id: u64,
    v0: u64,
    base: u64,
}

/// Output stream 0's registers.
#[derive(Default)]
struct Stream {
    /// SDnCTL as the guest reads it (RUN reads 1 while a stop waits for a granted copy).
    ctl: u32,
    sts: u8,
    cbl: u32,
    lvi: u8,
    fmt: u16,
    bdpl: u32,
    bdpu: u32,
    /// LPIB while not running.
    lpib: u32,
    run: Option<Running>,
    /// The last run that ended: its id and the byte it ended at.
    ended: Option<(u64, u64)>,
}

/// Effects of stop actions that wait for the owner's granted copy to finish (module documentation, "Stops").
#[derive(Default, Debug)]
struct Lag {
    stop: bool,
    stream_reset: bool,
    controller_reset: bool,
    dpl: Option<(u32, u32)>,
    /// CORBCTL.RUN or RIRBCTL.DMAEN cleared while a command copy was granted: the bit reads 1 until it finishes.
    corb_stop: bool,
    rirb_stop: bool,
}
impl Lag {
    fn any(&self) -> bool {
        self.stop || self.stream_reset || self.controller_reset || self.dpl.is_some() || self.corb_stop || self.rirb_stop
    }
}

#[derive(Default)]
struct State {
    gctl: u32,
    wakeen: u16,
    statests: u16,
    intctl: u32,
    ssync: u32,
    corb_base: (u32, u32),
    corb_wp: u8,
    corb_rp: u8,
    corb_rp_rst: bool,
    corb_ctl: u8,
    corb_sts: u8,
    rirb_base: (u32, u32),
    rirb_wp: u8,
    rintcnt: u16,
    rirb_ctl: u8,
    rirb_sts: u8,
    /// Responses written since RINTFL was last set.
    responses: u16,
    dpl: (u32, u32),
    sd: Stream,
    codec: Codec,
    /// The owner's permits: the CORB/RIRB exchange's and the stream's (stream stops cancel only the latter).
    cmd_permit: Option<Arc<CopyPermit>>,
    stream_permit: Option<Arc<CopyPermit>>,
    lag: Lag,
    /// +1 at each controller reset: the owner drops a CORB exchange begun before it.
    epoch: u64,
    /// The next run's id.
    runs: u64,
    stopped: bool,
    quiescing: bool,
    drained: bool,
    busy: Option<Busy>,
}

/// Whether a cancel left the copy uncopied (true: the stop takes effect now) or it was already granted (false: it
/// waits for the owner).
fn cancel(permit: &Option<Arc<CopyPermit>>) -> bool {
    permit.as_ref().is_none_or(|p| p.cancel())
}

impl State {
    fn crst(&self) -> bool {
        self.gctl & GCTL_CRST != 0
    }
    fn verbs_pending(&self) -> bool {
        self.crst() && self.corb_ctl & CORBCTL_RUN != 0 && self.corb_rp != self.corb_wp
    }
    fn sis(&self) -> bool {
        let (sts, ctl) = (self.sd.sts, self.sd.ctl);
        (sts & SD_STS_BCIS != 0 && ctl & SD_CTL_IOCE != 0)
            || (sts & SD_STS_FIFOE != 0 && ctl & SD_CTL_FEIE != 0)
            || (sts & SD_STS_DESE != 0 && ctl & SD_CTL_DEIE != 0)
    }
    fn cis(&self) -> bool {
        (self.rirb_sts & RIRBSTS_RINTFL != 0 && self.rirb_ctl & RIRBCTL_RINTCTL != 0)
            || (self.rirb_sts & RIRBSTS_OIS != 0 && self.rirb_ctl & RIRBCTL_OIC != 0)
            || (self.corb_sts & CORBSTS_CMEI != 0 && self.corb_ctl & CORBCTL_CMEIE != 0)
            || self.statests & self.wakeen != 0
    }
    fn intsts(&self) -> u32 {
        let (sis, cis) = (self.sis(), self.cis());
        u32::from(sis) | u32::from(cis) << 30 | u32::from(sis || cis) << 31
    }
    fn interrupt(&self) -> bool {
        self.intctl & INTCTL_GIE != 0
            && ((self.sis() && self.intctl & INTCTL_SIE0 != 0) || (self.cis() && self.intctl & INTCTL_CIE != 0))
    }
    /// The stream's byte count at V `now` (the position before taking it modulo CBL).
    fn bytes_at(r: &Running, now: u64, frequency: u64) -> u64 {
        r.base + scale(now.saturating_sub(r.v0), wav::RATE, frequency) * wav::FRAME
    }
    fn lpib(&self, now: u64, frequency: u64) -> u32 {
        match &self.sd.run {
            Some(r) if self.sd.cbl != 0 => (State::bytes_at(r, now, frequency) % u64::from(self.sd.cbl)) as u32,
            Some(_) => 0,
            None => self.sd.lpib,
        }
    }
    fn dpl_address(&self) -> Option<u64> {
        (self.dpl.0 & 1 != 0).then(|| u64::from(self.dpl.1) << 32 | u64::from(self.dpl.0 & !0x7f))
    }
}

/// The audio controller: a PCI function and its owner thread ([`Hda::run`]).
pub struct Hda {
    config: Mutex<PciConfiguration>,
    bars: bus::Bars,
    irqs: Arc<Irqs>,
    gsi: usize,
    wire: u32,
    frequency: u64,
    bus_master: AtomicBool,
    intx_disable: AtomicBool,
    irq_pending: AtomicBool,
    running: AtomicBool,
    wake: Bell,
    state: Mutex<State>,
    ring: Shared,
    wav: Option<Arc<Wav>>,
    counts: Counts,
}

#[derive(Clone, Copy)]
enum Copier<'a> {
    Vm { machine: &'a Machine, stops: &'a Stops },
    #[cfg(test)]
    Test(&'a TestCopy<'a>),
}
#[cfg(test)]
type TestCopy<'a> = dyn Fn(&mut [Transfer<'_>], usize, &CopyPermit) -> Result<()> + Sync + 'a;

#[derive(Clone, Copy)]
struct Guest<'a> {
    backing: &'a Backing,
    copier: Copier<'a>,
}
impl Guest<'_> {
    fn in_ram(&self, gpa: u64, len: u64) -> bool {
        len == 0 || self.backing.ram.range(gpa, len).is_some()
    }
    fn copy(&self, transfers: &mut [Transfer<'_>], publish: usize, permit: &CopyPermit) -> Result<()> {
        match self.copier {
            Copier::Vm { machine, stops } => {
                self.backing.copy_guest_windowless(machine, stops, COPY_TIMEOUT, transfers, publish, permit)
            }
            #[cfg(test)]
            Copier::Test(f) => f(transfers, publish, permit),
        }
    }
}

/// One BDL entry: its address, length and IOC bit.
#[derive(Clone, Copy, Debug)]
struct Entry {
    address: u64,
    len: u64,
    ioc: bool,
}

/// The owner's state of the run it is fetching for.
#[derive(Default)]
struct Engine {
    run: Option<Running>,
    bdl: Vec<Entry>,
    /// Each entry's end, as a byte offset into one pass of the list.
    ends: Vec<u64>,
    /// The bytes in one pass of the list.
    pass: u64,
    /// Bytes fetched (the stream's byte count up to which data is in `fifo` or handed on).
    fetched: u64,
    /// Bytes handed on to the ring and the WAV.
    handed: u64,
    fifo: VecDeque<u8>,
    /// The next IOC entry's end in the stream's byte count.
    next_ioc: Option<u64>,
    /// A descriptor error ended fetching for this run.
    dead: bool,
    /// Frames ever written to the ring.
    ring_frames: u64,
    /// The V the last turn asked for its next turn (how late a turn woke is measured from it).
    due: u64,
}
impl Engine {
    /// The first IOC end after byte `after` of the stream.
    fn ioc_after(&self, after: u64) -> Option<u64> {
        if self.pass == 0 {
            return None;
        }
        let lap = after / self.pass * self.pass;
        let within = after % self.pass;
        let iocs = || self.bdl.iter().zip(&self.ends).filter(|(e, _)| e.ioc).map(|(_, &end)| end);
        iocs().find(|&end| end > within).map(|end| lap + end).or_else(|| iocs().next().map(|end| lap + self.pass + end))
    }
    /// The guest spans holding stream bytes [from, to).
    /// The guest ranges of stream bytes [from, to), at most `max` of them: (the ranges, where they end). None if an
    /// entry's address plus offset overflows (a descriptor error).
    fn spans(&self, from: u64, to: u64, max: usize) -> Option<(Vec<(u64, usize)>, u64)> {
        let mut out = Vec::new();
        let mut at = from;
        while at < to && self.pass != 0 && out.len() < max {
            let within = at % self.pass;
            let i = self.ends.partition_point(|&end| end <= within);
            let (e, end) = (self.bdl[i], self.ends[i]);
            let offset = within - (end - e.len);
            let take = (end - within).min(to - at);
            out.push((e.address.checked_add(offset)?, take as usize));
            at += take;
        }
        Some((out, at))
    }
}

impl Hda {
    /// The controller on PCI `slot`, its INTx on `gsi`; frames also go to `wav` if given.
    pub fn new(irqs: Arc<Irqs>, gsi: usize, slot: u8, wav: Option<Arc<Wav>>) -> Result<Arc<Self>> {
        let mut config = PciConfiguration::new(
            VENDOR_INTEL,
            DEVICE_ICH6_HDA,
            REVISION,
            PciClassCode::MultimediaController,
            &PciMultimediaSubclass::AudioDevice,
            None,
            PciHeaderType::Device,
            SUBSYSTEM_VENDOR,
            SUBSYSTEM_ID,
            None,
        );
        config
            .add_pci_bar(&PciBarConfiguration::new(
                usize::from(BAR_IDX),
                BAR_LEN,
                PciBarRegionType::Memory32BitRegion,
                PciBarPrefetchable::NotPrefetchable,
            ))
            .map_err(|e| format!("hda BAR0: {e}"))?;
        config
            .add_capability(&PmCap([0x03, 0x00, 0x00, 0x00, 0x00, 0x00]))
            .map_err(|e| format!("hda PM capability: {e}"))?;
        let ring = Shared::new(KIND_AUDIO, RING_VERSION, PAGE, RING_FRAMES * wav::FRAME)?;
        for (offset, value) in [
            (RING_RATE, wav::RATE),
            (RING_CHANNELS, 2),
            (RING_SAMPLE_BYTES, 2),
            (RING_CAPACITY, RING_FRAMES),
        ] {
            ring.word(offset).store(value, Relaxed);
        }
        Ok(Arc::new(Hda {
            config: Mutex::new(config),
            bars: bus::Bars::new(&REQUESTS),
            irqs,
            gsi,
            wire: 1 << slot,
            frequency: crate::clock::frequency(),
            bus_master: AtomicBool::new(false),
            intx_disable: AtomicBool::new(false),
            irq_pending: AtomicBool::new(false),
            running: AtomicBool::new(false),
            wake: Bell::default(),
            state: Mutex::new(State::default()),
            ring,
            wav,
            counts: Counts::default(),
        }))
    }

    /// The ring shared with the viewer (the control method `audio`).
    pub fn ring(&self) -> &Shared {
        &self.ring
    }

    /// Runs the owner thread until stopped, cancelled or quiesced.
    pub fn run(&self, backing: &Backing, machine: &Machine, stops: &Stops, cancel: &AtomicBool) -> Result<()> {
        if self.running.swap(true, SeqCst) {
            return Err("hda owner already started".into());
        }
        crate::clock::time_constraint();
        let result = self.owner(Guest { backing, copier: Copier::Vm { machine, stops } }, cancel);
        if result.is_err() {
            crate::owners::cancel_owners(cancel);
        }
        let mut s = lock(&self.state);
        s.stopped = !s.drained;
        s.cmd_permit = None;
        s.stream_permit = None;
        self.update(&mut s);
        result
    }

    /// Closes admission and cancels ungranted copies; the caller joins [`Hda::run`].
    pub fn stop(&self) {
        let mut s = lock(&self.state);
        s.stopped = true;
        cancel(&s.cmd_permit);
        cancel(&s.stream_permit);
        self.update(&mut s);
        self.wake.ring();
    }

    /// The `natemu-hda` counters line (`debug.run.counters`).
    pub fn report(&self) -> String {
        let c = &self.counts;
        let per = |a: &[AtomicU64; NAMES.len()]| {
            NAMES.iter().zip(a).filter(|(_, n)| n.load(Relaxed) != 0).map(|(k, n)| (k.to_string(), n.load(Relaxed))).collect()
        };
        let reads: std::collections::BTreeMap<String, u64> = per(&c.reads);
        let writes: std::collections::BTreeMap<String, u64> = per(&c.writes);
        let mut ran = c.running.load(Relaxed);
        if let Some(r) = lock(&self.state).sd.run {
            ran += crate::clock::now().saturating_sub(r.v0);
        }
        serde_json::json!({
            "reads": reads,
            "writes": writes,
            "verbs": c.verbs.load(Relaxed),
            "frames": c.frames.load(Relaxed),
            "iocs": c.iocs.load(Relaxed),
            "late_fetch": c.late_fetch.load(Relaxed),
            "lag_max_us": c.lag_max_us.load(Relaxed),
            "format_mismatch": c.format_mismatch.load(Relaxed),
            "bdl_mismatch": c.bdl_mismatch.load(Relaxed),
            "stream_seconds": ran as f64 / self.frequency as f64,
        })
        .to_string()
    }

    /// The busy guard and the INTx line after a state change.
    fn update(&self, s: &mut State) {
        let pending = !s.stopped && !s.drained && s.interrupt();
        self.irq_pending.store(pending, SeqCst);
        self.irqs.wired(self.gsi, self.wire, pending && !self.intx_disable.load(SeqCst));
        let stream_can_fire = s.sd.run.is_some()
            && s.sd.ctl & SD_CTL_IOCE != 0
            && s.intctl & INTCTL_SIE0 != 0
            && s.intctl & INTCTL_GIE != 0;
        let verbs_can_fire = s.verbs_pending() && s.rirb_ctl & RIRBCTL_RINTCTL != 0;
        let active = !s.stopped && !s.drained && (stream_can_fire || verbs_can_fire || pending || s.quiescing);
        match (active, s.busy.is_some()) {
            (true, false) => s.busy = Some(self.irqs.busy()),
            (false, true) => s.busy = None,
            _ => {}
        }
    }

    // ---------------------------------------------------------------- stream starts and stops (under the mutex)

    fn start_stream(&self, s: &mut State, now: u64) {
        s.runs += 1;
        s.sd.run = Some(Running { id: s.runs, v0: now, base: u64::from(s.sd.lpib) });
        if s.sd.fmt != FORMAT_48K_16_2 {
            self.counts.format_mismatch.fetch_add(1, Relaxed);
        }
        self.wake.ring();
    }
    fn stop_stream(&self, s: &mut State, now: u64) {
        if let Some(r) = s.sd.run.take() {
            s.sd.lpib = if s.sd.cbl == 0 { 0 } else { (State::bytes_at(&r, now, self.frequency) % u64::from(s.sd.cbl)) as u32 };
            s.sd.ended = Some((r.id, State::bytes_at(&r, now, self.frequency)));
            self.counts.running.fetch_add(now.saturating_sub(r.v0), Relaxed);
            self.wake.ring();
        }
        s.sd.ctl &= !SD_CTL_RUN;
    }
    fn reset_stream(&self, s: &mut State, now: u64) {
        self.stop_stream(s, now);
        let ended = s.sd.ended;
        s.sd = Stream { ctl: SD_CTL_SRST, ended, ..Stream::default() };
    }
    fn reset_controller(&self, s: &mut State, now: u64) {
        self.stop_stream(s, now);
        let keep = State {
            statests: s.statests,
            epoch: s.epoch + 1,
            runs: s.runs,
            stopped: s.stopped,
            quiescing: s.quiescing,
            drained: s.drained,
            busy: s.busy.take(),
            ..State::default()
        };
        let ended = s.sd.ended;
        *s = keep;
        s.sd.ended = ended;
        self.ring.word(RING_EPOCH).fetch_add(1, Release);
        self.wake.ring();
    }
    /// The owner finished a copy: the stops that waited for it take effect.
    fn retire_lag(&self, s: &mut State) {
        if !s.lag.any() {
            return;
        }
        let lag = std::mem::take(&mut s.lag);
        let now = crate::clock::now();
        if lag.controller_reset {
            self.reset_controller(s, now);
            return;
        }
        if lag.stream_reset {
            self.reset_stream(s, now);
        } else if lag.stop {
            self.stop_stream(s, now);
        }
        if let Some(dpl) = lag.dpl {
            s.dpl = dpl;
        }
        if lag.corb_stop {
            s.corb_ctl &= !CORBCTL_RUN;
        }
        if lag.rirb_stop {
            s.rirb_ctl &= !RIRBCTL_DMAEN;
        }
    }

    // ---------------------------------------------------------------- registers

    /// The dword at `offset` (4-aligned) as the guest reads it.
    fn read_dword(&self, s: &State, offset: u64) -> u32 {
        let now = || crate::clock::now();
        if !s.crst() && !matches!(offset, GCAP | OUTPAY | GCTL | WAKEEN | WALCLK | WALCLK_ALIAS) {
            return 0;
        }
        match offset {
            GCAP => GCAP_VALUE | VMIN << 16 | VMAJ << 24,
            OUTPAY => OUTPAY_VALUE | INPAY_VALUE << 16,
            // CRST keeps reading 1 while a controller reset waits for a granted copy.
            GCTL => s.gctl | if s.lag.controller_reset { GCTL_CRST } else { 0 },
            WAKEEN => u32::from(s.wakeen) | u32::from(s.statests) << 16,
            INTCTL => s.intctl,
            INTSTS => s.intsts(),
            WALCLK | WALCLK_ALIAS => scale(now(), 24_000_000, self.frequency) as u32,
            SSYNC_OLD | SSYNC => s.ssync,
            CORBLBASE => s.corb_base.0,
            CORBUBASE => s.corb_base.1,
            CORBWP => u32::from(s.corb_wp) | (u32::from(s.corb_rp) | if s.corb_rp_rst { u32::from(CORBRP_RST) } else { 0 }) << 16,
            CORBCTL => u32::from(s.corb_ctl) | u32::from(s.corb_sts) << 8 | u32::from(RING_SIZE_VALUE) << 16,
            RIRBLBASE => s.rirb_base.0,
            RIRBUBASE => s.rirb_base.1,
            RIRBWP => u32::from(s.rirb_wp) | u32::from(s.rintcnt) << 16,
            RIRBCTL => u32::from(s.rirb_ctl) | u32::from(s.rirb_sts) << 8 | u32::from(RING_SIZE_VALUE) << 16,
            DPLBASE => s.dpl.0,
            DPUBASE => s.dpl.1,
            SD_CTL => {
                let fifordy = if s.sd.run.is_some() { SD_STS_FIFORDY } else { 0 };
                s.sd.ctl | u32::from(s.sd.sts | fifordy) << 24
            }
            SD_LPIB | SD_LPIB_ALIAS => s.lpib(now(), self.frequency),
            SD_CBL => s.sd.cbl,
            SD_LVI => u32::from(s.sd.lvi),
            SD_FIFOS => (FIFOS as u32 - 1) | u32::from(s.sd.fmt) << 16,
            SD_BDPL => s.sd.bdpl,
            SD_BDPU => s.sd.bdpu,
            _ => 0,
        }
    }

    /// A write of the bytes `bytes` (a mask of byte enables, 0xff per byte) of `value` to the dword at `offset`.
    fn write_dword(&self, s: &mut State, offset: u64, value: u32, bytes: u32) {
        let now = crate::clock::now();
        let has = |b: u32| bytes >> (8 * b) & 0xff != 0;
        let byte = |b: u32| (value >> (8 * b)) as u8;
        let word = |b: u32| (value >> (8 * b)) as u16;
        // Merges the written bytes into `old`.
        let merge = |old: u32| old & !bytes | value & bytes;
        if offset == GCTL {
            if s.lag.controller_reset {
                return;
            }
            let new = merge(s.gctl) & GCTL_MASK;
            if s.crst() && new & GCTL_CRST == 0 {
                // Both permits are always cancelled (a granted one stays granted).
                let (cmd, stream) = (cancel(&s.cmd_permit), cancel(&s.stream_permit));
                if cmd && stream {
                    self.reset_controller(s, now);
                } else {
                    s.lag.controller_reset = true;
                }
            } else if !s.crst() && new & GCTL_CRST != 0 {
                s.gctl = new;
                // The codec at address 0 asks for a state change: the guest finds it in STATESTS.
                s.statests |= 1;
            } else {
                s.gctl = new;
            }
            return;
        }
        if !s.crst() || s.lag.controller_reset {
            return;
        }
        match offset {
            WAKEEN => {
                if has(0) || has(1) {
                    s.wakeen = (merge(u32::from(s.wakeen)) & 0x7fff) as u16;
                }
                if has(2) || has(3) {
                    s.statests &= !(word(2) & ((bytes >> 16) as u16));
                }
            }
            INTCTL => s.intctl = merge(s.intctl) & (INTCTL_GIE | INTCTL_CIE | INTCTL_SIE0),
            SSYNC_OLD | SSYNC => s.ssync = merge(s.ssync) & 1,
            CORBLBASE => s.corb_base.0 = merge(s.corb_base.0) & !0x7f,
            CORBUBASE => s.corb_base.1 = merge(s.corb_base.1),
            CORBWP => {
                if has(0) {
                    s.corb_wp = byte(0);
                    self.wake.ring();
                }
                if has(2) || has(3) {
                    let rp = word(2);
                    s.corb_rp_rst = rp & CORBRP_RST != 0;
                    if s.corb_rp_rst {
                        s.corb_rp = 0;
                    }
                }
            }
            CORBCTL => {
                if has(0) {
                    let new = byte(0) & (CORBCTL_CMEIE | CORBCTL_RUN);
                    // Clearing RUN stops the CORB: a pending command copy is cancelled; a granted one finishes first,
                    // RUN reading 1 until it has (as the stream's stops).
                    let stopping = s.corb_ctl & CORBCTL_RUN != 0 && new & CORBCTL_RUN == 0;
                    if stopping && !cancel(&s.cmd_permit) {
                        s.corb_ctl = new | CORBCTL_RUN;
                        s.lag.corb_stop = true;
                    } else {
                        s.corb_ctl = new;
                        s.lag.corb_stop = false;
                    }
                    self.wake.ring();
                }
                if has(1) {
                    s.corb_sts &= !byte(1);
                }
            }
            RIRBLBASE => s.rirb_base.0 = merge(s.rirb_base.0) & !0x7f,
            RIRBUBASE => s.rirb_base.1 = merge(s.rirb_base.1),
            RIRBWP => {
                if (has(0) || has(1)) && word(0) & RIRBWP_RST != 0 {
                    s.rirb_wp = 0;
                }
                if has(2) || has(3) {
                    s.rintcnt = (merge(u32::from(s.rintcnt) << 16) >> 16) as u16 & 0xff;
                }
            }
            RIRBCTL => {
                if has(0) {
                    let new = byte(0) & (RIRBCTL_RINTCTL | RIRBCTL_DMAEN | RIRBCTL_OIC);
                    // Clearing DMAEN stops the RIRB, as RUN stops the CORB.
                    let stopping = s.rirb_ctl & RIRBCTL_DMAEN != 0 && new & RIRBCTL_DMAEN == 0;
                    if stopping && !cancel(&s.cmd_permit) {
                        s.rirb_ctl = new | RIRBCTL_DMAEN;
                        s.lag.rirb_stop = true;
                    } else {
                        s.rirb_ctl = new;
                        s.lag.rirb_stop = false;
                    }
                    self.wake.ring();
                }
                if has(1) {
                    s.rirb_sts &= !(byte(1) & (RIRBSTS_RINTFL | RIRBSTS_OIS));
                }
            }
            DPLBASE | DPUBASE => {
                let old = s.lag.dpl.unwrap_or(s.dpl);
                let new = if offset == DPLBASE { (merge(old.0) & !0x7e, old.1) } else { (old.0, merge(old.1)) };
                let enabled = |d: (u32, u32)| d.0 & 1 != 0;
                let moved = enabled(s.dpl) && (!enabled(new) || (new.0 & !0x7f, new.1) != (s.dpl.0 & !0x7f, s.dpl.1));
                if s.lag.dpl.is_some() || (moved && !cancel(&s.stream_permit)) {
                    s.lag.dpl = Some(new);
                } else {
                    s.dpl = new;
                }
            }
            SD_CTL => {
                if has(0) || has(1) || has(2) {
                    self.write_sd_ctl(s, merge(s.sd.ctl) & SD_CTL_MASK, now);
                }
                if has(3) {
                    s.sd.sts &= !(byte(3) & (SD_STS_BCIS | SD_STS_FIFOE | SD_STS_DESE));
                }
            }
            SD_CBL => s.sd.cbl = merge(s.sd.cbl),
            SD_LVI => {
                if has(0) {
                    s.sd.lvi = byte(0);
                }
            }
            SD_FIFOS => {
                if has(2) || has(3) {
                    s.sd.fmt = (merge(u32::from(s.sd.fmt) << 16) >> 16) as u16;
                }
            }
            SD_BDPL => s.sd.bdpl = merge(s.sd.bdpl) & !0x7f,
            SD_BDPU => s.sd.bdpu = merge(s.sd.bdpu),
            _ => {}
        }
    }

    fn write_sd_ctl(&self, s: &mut State, new: u32, now: u64) {
        let old = s.sd.ctl;
        if s.lag.stream_reset {
            return;
        }
        if new & SD_CTL_SRST != 0 && old & SD_CTL_SRST == 0 {
            if cancel(&s.stream_permit) {
                self.reset_stream(s, now);
            } else {
                s.lag.stream_reset = true;
            }
            return;
        }
        if s.lag.stop {
            // RUN keeps reading 1 until the stop completes; the other bits take the new value.
            s.sd.ctl = new | SD_CTL_RUN;
            return;
        }
        s.sd.ctl = new;
        let (was, is) = (old & SD_CTL_RUN != 0, new & SD_CTL_RUN != 0);
        if was && !is {
            if cancel(&s.stream_permit) {
                self.stop_stream(s, now);
            } else {
                s.lag.stop = true;
                s.sd.ctl |= SD_CTL_RUN;
            }
        } else if !was && is {
            if new & SD_CTL_SRST != 0 {
                s.sd.ctl &= !SD_CTL_RUN;
            } else {
                self.start_stream(s, now);
            }
        }
    }

    // ---------------------------------------------------------------- the owner thread

    fn owner(&self, guest: Guest<'_>, cancel: &AtomicBool) -> Result<()> {
        let mut eng = Engine::default();
        let tick = count_at(1, TICK_HZ, self.frequency);
        loop {
            {
                let mut s = lock(&self.state);
                if s.stopped || cancel.load(SeqCst) {
                    break;
                }
                if s.quiescing {
                    s.drained = true;
                    self.update(&mut s);
                    break;
                }
            }
            let did = self.command_turn(guest)?;
            let now = crate::clock::now();
            let next = self.stream_turn(guest, &mut eng, now, tick)?;
            if did {
                continue;
            }
            let wait = next.map(|at| Duration::from_nanos(crate::execution::ticks_ns(at.saturating_sub(crate::clock::now()))));
            if wait != Some(Duration::ZERO) {
                self.wake.wait(wait);
            }
        }
        self.end_run(&mut eng, None);
        if let Some(w) = &self.wav {
            w.flush();
        }
        Ok(())
    }

    /// A copy under `permit` (taken by the caller under the mutex): Ok(true) if it was copied, Ok(false) if a stop
    /// cancelled it first; an error after the grant is fatal to the VM.
    fn copy(&self, guest: Guest<'_>, transfers: &mut [Transfer<'_>], publish: usize, permit: &CopyPermit) -> Result<bool> {
        let result = guest.copy(transfers, publish, permit);
        let granted = !permit.cancel();
        match result {
            Ok(()) => Ok(true),
            Err(_) if !granted => Ok(false),
            Err(e) => Err(format!("hda: {e}")),
        }
    }

    /// One CORB/RIRB exchange if verbs are pending: read the new CORB entries, answer each through the codec, write
    /// the RIRB entries, then publish RIRBWP and CORBRP and raise RINTFL. Whether anything was done.
    fn command_turn(&self, guest: Guest<'_>) -> Result<bool> {
        let (epoch, corb, rp, wp, permit) = {
            let mut s = lock(&self.state);
            if !s.verbs_pending() || !self.bus_master.load(SeqCst) || s.stopped || s.rirb_ctl & RIRBCTL_DMAEN == 0 {
                return Ok(false);
            }
            let permit = Arc::new(CopyPermit::new());
            s.cmd_permit = Some(permit.clone());
            let corb = u64::from(s.corb_base.1) << 32 | u64::from(s.corb_base.0);
            (s.epoch, corb, s.corb_rp, s.corb_wp, permit)
        };
        let n = usize::from(wp.wrapping_sub(rp));
        let first = usize::from(rp.wrapping_add(1));
        let mut raw = vec![0u8; n * 4];
        let ok = {
            let (a, b) = raw.split_at_mut(((RING_ENTRIES as usize - first).min(n)) * 4);
            let mut t = vec![Transfer::Read { gpa: corb + first as u64 * 4, bytes: a }];
            if !b.is_empty() {
                t.push(Transfer::Read { gpa: corb, bytes: b });
            }
            if !guest.in_ram(corb, u64::from(RING_ENTRIES) * 4) {
                self.memory_error(&mut lock(&self.state), epoch, false);
                return Ok(false);
            }
            let publish = t.len();
            self.copy(guest, &mut t, publish, &permit)?
        };
        let (rirb, rirb_wp, answers, permit) = {
            let mut s = lock(&self.state);
            s.cmd_permit = None;
            let stopped = s.lag.corb_stop || s.lag.rirb_stop;
            self.retire_lag(&mut s);
            let running = s.corb_ctl & CORBCTL_RUN != 0 && s.rirb_ctl & RIRBCTL_DMAEN != 0;
            if !ok || stopped || !running || s.epoch != epoch || s.corb_rp != rp {
                self.update(&mut s);
                return Ok(true);
            }
            let mut answers = Vec::with_capacity(n * 8);
            for v in raw.chunks_exact(4) {
                let verb = u32::from_le_bytes(v.try_into().unwrap());
                let address = verb >> 28;
                // Only the codec at address 0 exists; verbs to others get no response, as on a real link.
                if address == 0 {
                    answers.extend_from_slice(&s.codec.verb(verb & 0x0fff_ffff).to_le_bytes());
                    answers.extend_from_slice(&address.to_le_bytes());
                }
            }
            self.counts.verbs.fetch_add(n as u64, Relaxed);
            let permit = Arc::new(CopyPermit::new());
            s.cmd_permit = Some(permit.clone());
            (u64::from(s.rirb_base.1) << 32 | u64::from(s.rirb_base.0), s.rirb_wp, answers, permit)
        };
        let responses = answers.len() / 8;
        let first = usize::from(rirb_wp.wrapping_add(1));
        let ok = if responses == 0 {
            true
        } else {
            if !guest.in_ram(rirb, u64::from(RING_ENTRIES) * 8) {
                self.memory_error(&mut lock(&self.state), epoch, true);
                return Ok(false);
            }
            let (a, b) = answers.split_at(((RING_ENTRIES as usize - first).min(responses)) * 8);
            let mut t = vec![Transfer::Write { gpa: rirb + first as u64 * 8, bytes: a }];
            if !b.is_empty() {
                t.push(Transfer::Write { gpa: rirb, bytes: b });
            }
            let publish = t.len();
            self.copy(guest, &mut t, publish, &permit)?
        };
        let mut s = lock(&self.state);
        s.cmd_permit = None;
        // A stop that waited for this write lands now; the entries were written, so they are published with it.
        self.retire_lag(&mut s);
        if ok && s.epoch == epoch && s.corb_rp == rp {
            s.rirb_wp = s.rirb_wp.wrapping_add(responses as u8);
            s.corb_rp = wp;
            s.responses += responses as u16;
            let count = if s.rintcnt == 0 { 256 } else { s.rintcnt };
            if s.responses > 0 && (s.responses >= count || s.corb_rp == s.corb_wp) {
                s.rirb_sts |= RIRBSTS_RINTFL;
                s.responses = 0;
            }
        }
        self.update(&mut s);
        Ok(true)
    }

    /// A CORB or RIRB outside guest RAM: the memory error bit (CMEI) on the CORB, overrun status on the RIRB; the ring
    /// stops until the guest restarts it.
    fn memory_error(&self, s: &mut State, epoch: u64, rirb: bool) {
        s.cmd_permit = None;
        if s.epoch == epoch {
            if rirb {
                s.rirb_sts |= RIRBSTS_OIS;
            } else {
                s.corb_sts |= CORBSTS_CMEI;
            }
            s.corb_ctl &= !CORBCTL_RUN;
        }
        self.update(s);
    }

    /// The previous run ended (stopped at byte `end`, or the owner stops): hand on what was fetched up to its end.
    fn end_run(&self, eng: &mut Engine, end: Option<u64>) {
        if eng.run.take().is_none() {
            return;
        }
        let end = end.unwrap_or(eng.fetched).min(eng.fetched);
        if end > eng.handed {
            let n = (end - eng.handed) as usize;
            let bytes: Vec<u8> = eng.fifo.drain(..n.min(eng.fifo.len())).collect();
            self.hand(eng, &bytes);
        }
        eng.fifo.clear();
        self.ring.word(RING_RUNNING).store(0, Release);
    }

    /// Frames (whole, s16le L, R) to the ring and the WAV.
    fn hand(&self, eng: &mut Engine, bytes: &[u8]) {
        let frames = bytes.len() as u64 / wav::FRAME;
        let mut at = 0u64;
        while at < frames {
            let f = eng.ring_frames + at;
            let slot = f % RING_FRAMES;
            let take = (RING_FRAMES - slot).min(frames - at);
            let from = (at * wav::FRAME) as usize;
            self.ring.write_data(slot * wav::FRAME, &bytes[from..from + (take * wav::FRAME) as usize]);
            at += take;
        }
        eng.ring_frames += frames;
        eng.handed += frames * wav::FRAME;
        self.ring.seq().store(eng.ring_frames, Release);
        self.counts.frames.fetch_add(frames, Relaxed);
        if let Some(w) = &self.wav {
            w.push(bytes);
        }
    }

    /// One turn of the stream engine at V `now`; the V it next wants a turn at (None: no stream to serve).
    fn stream_turn(&self, guest: Guest<'_>, eng: &mut Engine, now: u64, tick: u64) -> Result<Option<u64>> {
        // 1. Under the mutex: the run, its registers and a permit.
        let (run, cbl, bdl, lvi, dpl, permit) = {
            let mut s = lock(&self.state);
            if eng.run.is_some() && s.sd.run != eng.run {
                let end = s.sd.ended.filter(|e| Some(e.0) == eng.run.map(|r| r.id)).map(|e| e.1);
                self.end_run(eng, end);
            }
            let Some(run) = s.sd.run else { return Ok(None) };
            if !self.bus_master.load(SeqCst) || s.stopped || (eng.run == Some(run) && eng.dead) {
                return Ok(Some(now + tick));
            }
            let permit = Arc::new(CopyPermit::new());
            s.stream_permit = Some(permit.clone());
            let bdl = u64::from(s.sd.bdpu) << 32 | u64::from(s.sd.bdpl);
            (run, u64::from(s.sd.cbl), bdl, s.sd.lvi, s.dpl_address(), permit)
        };
        if eng.run != Some(run) {
            return self.start_run(guest, eng, run, bdl, lvi, cbl, &permit, now);
        }
        // 2. One position.
        let total = State::bytes_at(&run, now, self.frequency);
        let late_us = crate::execution::ticks_ns(now.saturating_sub(eng.due)) / 1000;
        self.counts.lag_max_us.fetch_max(late_us, Relaxed);
        if total > eng.fetched + cbl.max(FIFOS) {
            // More than one buffer late: skip to the present, silence for what was skipped (handed on in pieces, so
            // a long gap allocates nothing in proportion to it).
            self.counts.late_fetch.fetch_add(1, Relaxed);
            let fifo: Vec<u8> = eng.fifo.drain(..).collect();
            self.hand(eng, &fifo);
            const SILENCE: [u8; 16384] = [0; 16384];
            while eng.handed < total {
                let n = (total - eng.handed).min(SILENCE.len() as u64) as usize;
                self.hand(eng, &SILENCE[..n]);
            }
            eng.fetched = total;
        }
        // 3. One batch: the samples up to FIFOS ahead, then the position as the publication. A batch stays within
        // the copy's limits (MAX_BATCH bytes, MAX_BATCH_SPANS ranges and the publication); what is left is fetched by
        // the next turn, at once, and this turn publishes and interrupts only up to what it fetched.
        let Some((spans, target)) =
            eng.spans(eng.fetched, (total + FIFOS).min(eng.fetched + MAX_BATCH), MAX_BATCH_SPANS)
        else {
            self.descriptor_error(eng, &permit);
            return Ok(Some(now + tick));
        };
        let whole = target >= total + FIFOS;
        if !whole && target == eng.fetched {
            // No progress possible (an empty list): never a turn again at once.
            self.descriptor_error(eng, &permit);
            return Ok(Some(now + tick));
        }
        let total = total.min(target);
        let position = if cbl == 0 { 0 } else { (total % cbl) as u32 };
        let mut data = vec![0u8; (target - eng.fetched) as usize];
        if !spans.iter().all(|&(gpa, len)| guest.in_ram(gpa, len as u64)) {
            self.descriptor_error(eng, &permit);
            return Ok(Some(now + tick));
        }
        let pos = position.to_le_bytes();
        let ok = {
            let mut t = Vec::with_capacity(spans.len() + 1);
            let mut rest = &mut data[..];
            for &(gpa, len) in &spans {
                let (now, later) = rest.split_at_mut(len);
                rest = later;
                t.push(Transfer::Read { gpa, bytes: now });
            }
            let publish = t.len();
            if let Some(gpa) = dpl {
                if !guest.in_ram(gpa, 8) {
                    self.descriptor_error(eng, &permit);
                    return Ok(Some(now + tick));
                }
                t.push(Transfer::Write { gpa, bytes: &pos });
            }
            self.copy(guest, &mut t, publish, &permit)?
        };
        // 4. Interrupts for what was published only.
        {
            let mut s = lock(&self.state);
            s.stream_permit = None;
            let still = s.sd.run == Some(run) && !s.lag.stop && !s.lag.stream_reset && !s.lag.controller_reset;
            self.retire_lag(&mut s);
            if !ok && still {
                // Refused, not cancelled: nothing stopped the stream, so the copy itself was refused (an address the
                // range check passed but the copy would not take). A descriptor error, never a retry at once.
                drop(s);
                self.descriptor_error(eng, &permit);
                return Ok(Some(now + tick));
            }
            if !ok || !still {
                // A stop: the next turn ends the run.
                self.update(&mut s);
                return Ok(Some(now + tick));
            }
            let mut crossed = false;
            while let Some(at) = eng.next_ioc.filter(|&at| at <= total) {
                crossed = true;
                self.counts.iocs.fetch_add(1, Relaxed);
                eng.next_ioc = eng.ioc_after(at);
            }
            if crossed {
                s.sd.sts |= SD_STS_BCIS;
            }
            self.update(&mut s);
        }
        // 5. Hand the played frames on.
        eng.fetched = target;
        eng.fifo.extend(&data);
        let played = (total - eng.handed) as usize;
        let bytes: Vec<u8> = eng.fifo.drain(..played.min(eng.fifo.len())).collect();
        self.hand(eng, &bytes);
        // 6. The next tick, or the next crossing if sooner; at once if this batch stopped short of the position.
        if !whole {
            eng.due = now;
            return Ok(Some(now));
        }
        let mut next = now + tick;
        if let Some(at) = eng.next_ioc {
            let frames = (at - run.base).div_ceil(wav::FRAME);
            next = next.min(run.v0 + count_at(frames, wav::RATE, self.frequency));
        }
        eng.due = next;
        Ok(Some(next))
    }

    /// A new run: read its buffer descriptor list (LVI + 1 entries) in one batch and set the engine up.
    #[allow(clippy::too_many_arguments)]
    fn start_run(
        &self,
        guest: Guest<'_>,
        eng: &mut Engine,
        run: Running,
        bdl: u64,
        lvi: u8,
        cbl: u64,
        permit: &CopyPermit,
        now: u64,
    ) -> Result<Option<u64>> {
        let entries = usize::from(lvi) + 1;
        let mut raw = vec![0u8; entries * 16];
        *eng = Engine { ring_frames: eng.ring_frames, run: Some(run), fetched: run.base, handed: run.base, ..Engine::default() };
        if !guest.in_ram(bdl, raw.len() as u64) {
            self.descriptor_error(eng, permit);
            return Ok(Some(now));
        }
        let ok = self.copy(guest, &mut [Transfer::Read { gpa: bdl, bytes: &mut raw }], 1, permit)?;
        let mut s = lock(&self.state);
        s.stream_permit = None;
        let current = ok && s.sd.run == Some(run) && !s.lag.any();
        self.retire_lag(&mut s);
        if !current {
            eng.run = None;
            self.update(&mut s);
            return Ok(Some(now));
        }
        for e in raw.chunks_exact(16) {
            let address = u64::from_le_bytes(e[0..8].try_into().unwrap());
            let len = u64::from(u32::from_le_bytes(e[8..12].try_into().unwrap()));
            let ioc = u32::from_le_bytes(e[12..16].try_into().unwrap()) & 1 != 0;
            if len != 0 {
                eng.pass += len;
                eng.bdl.push(Entry { address, len, ioc });
                eng.ends.push(eng.pass);
            }
        }
        if eng.pass == 0 {
            drop(s);
            self.descriptor_error(eng, &CopyPermit::new());
            return Ok(Some(now));
        }
        if eng.pass != cbl {
            self.counts.bdl_mismatch.fetch_add(1, Relaxed);
        }
        eng.next_ioc = eng.ioc_after(run.base);
        eng.due = now;
        self.ring.word(RING_EPOCH).fetch_add(1, Release);
        self.ring.word(RING_RUNNING).store(1, Release);
        drop(s);
        if let Some(w) = &self.wav {
            w.start(run.v0, self.frequency);
        }
        Ok(Some(now))
    }

    /// A buffer descriptor or sample address outside guest RAM: DESE, and no more fetching for this run.
    fn descriptor_error(&self, eng: &mut Engine, _permit: &CopyPermit) {
        eng.dead = true;
        let mut s = lock(&self.state);
        s.stream_permit = None;
        self.retire_lag(&mut s);
        if s.sd.run == eng.run {
            s.sd.sts |= SD_STS_DESE;
        }
        self.update(&mut s);
    }
}

impl bus::Function for Hda {
    fn config_read(&self, reg_idx: usize) -> u32 {
        let value = lock(&self.config).read_reg(reg_idx);
        match reg_idx {
            1 if self.irq_pending.load(SeqCst) => value | PCI_INTERRUPT_STATUS,
            15 => value | PCI_INTA,
            _ => value,
        }
    }

    fn config_write(&self, reg_idx: usize, offset: u64, data: &[u8]) {
        let (on, off) = {
            let mut config = lock(&self.config);
            let _ = config.write_config_register(reg_idx, offset, data);
            self.bars.publish(&config);
            let cmd = config.command();
            let master = cmd & PCI_BUS_MASTER != 0;
            self.intx_disable.store(cmd & PCI_INTX_DISABLE != 0, SeqCst);
            let was = self.bus_master.swap(master, SeqCst);
            (!was && master, was && !master)
        };
        let mut s = lock(&self.state);
        if off {
            // No further batch starts; a granted one finishes.
            cancel(&s.cmd_permit);
            cancel(&s.stream_permit);
        }
        if on {
            self.wake.ring();
        }
        self.update(&mut s);
    }

    fn bars(&self) -> [Option<bus::Bar>; bus::BARS] {
        self.bars.get()
    }

    fn bar_requests(&self) -> Vec<(u8, bus::BarKind, u64)> {
        REQUESTS.to_vec()
    }

    fn assign(&self, index: u8, base: u64) {
        self.bars.assign(&mut lock(&self.config), index, base);
    }

    /// 1-, 2- and 4-byte accesses, naturally aligned; other widths read 0 and drop their write.
    fn bar_access(&self, _vcpu: usize, bar: u8, offset: u64, size: u64, value: Option<u64>) -> Access {
        if bar != BAR_IDX || offset >= BAR_LEN || !matches!(size, 1 | 2 | 4) || offset % size != 0 {
            return Access::Completed(0);
        }
        let dword = offset & !3;
        let shift = (offset & 3) * 8;
        let name = name_of(offset);
        match value {
            None => {
                self.counts.reads[name].fetch_add(1, Relaxed);
                let s = lock(&self.state);
                Access::Completed((u64::from(self.read_dword(&s, dword)) >> shift) & mask(size))
            }
            Some(v) => {
                self.counts.writes[name].fetch_add(1, Relaxed);
                let mut s = lock(&self.state);
                let bytes = (mask(size) << shift) as u32;
                self.write_dword(&mut s, dword, (v << shift) as u32, bytes);
                self.update(&mut s);
                Access::Completed(0)
            }
        }
    }

    fn bar_poll(&self, _vcpu: usize, _bar: u8, _token: u64) -> Access {
        Access::Refused
    }

    fn quiesce(&self) -> Result<bool> {
        let mut s = lock(&self.state);
        s.quiescing = true;
        cancel(&s.cmd_permit);
        cancel(&s.stream_permit);
        self.update(&mut s);
        self.wake.ring();
        Ok(s.drained || !self.running.load(SeqCst))
    }
}

#[cfg(test)]
mod tests;
