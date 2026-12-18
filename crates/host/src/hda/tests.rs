use super::*;
use crate::devices::Devices;
use crate::execution::io::tests as io;
use crate::memory::Memory;
use crate::pci::Function;
use crate::uart::Uart;
use std::time::Instant;

const GSI: usize = 16;
const CORB: u64 = 0x1000;
const RIRB: u64 = 0x2000;
const BDL: u64 = 0x3000;
const DPL: u64 = 0x4000;
const BUF0: u64 = 0x10000;
const BUF1: u64 = 0x20000;
/// Each BDL entry: 240 frames, 5 ms.
const ENTRY: u64 = 960;

fn make_irqs() -> Arc<Irqs> {
    let memory = Arc::new(Memory::with_size(4096).unwrap());
    let mut devices = Devices::new(64 << 20);
    let uart = Arc::new(Mutex::new(Uart::new()));
    Arc::new(crate::irq::install(&mut devices, &memory, 0, &uart).unwrap())
}

struct Rig {
    b: Backing,
    hda: Arc<Hda>,
    irqs: Arc<Irqs>,
}

impl Rig {
    fn new() -> Rig {
        let irqs = make_irqs();
        let hda = Hda::new(irqs.clone(), GSI, 4, None).unwrap();
        hda.assign(BAR_IDX, 0xe000_0000);
        hda.config_write(1, 0, &[0x06, 0x00]); // memory space and bus master
        Rig { b: io::backing_with(1, 256 * 1024), hda, irqs }
    }
    fn r(&self, offset: u64, size: u64) -> u64 {
        match self.hda.bar_access(0, BAR_IDX, offset, size, None) {
            Access::Completed(v) => v,
            other => panic!("read {offset:#x}: {other:?}"),
        }
    }
    fn w(&self, offset: u64, size: u64, value: u64) {
        assert_eq!(self.hda.bar_access(0, BAR_IDX, offset, size, Some(value)), Access::Completed(0));
    }
    fn put(&self, gpa: u64, bytes: &[u8]) {
        let p = self.b.ram.range(gpa, bytes.len() as u64).unwrap();
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len()) };
    }
    fn get(&self, gpa: u64, len: usize) -> Vec<u8> {
        let p = self.b.ram.range(gpa, len as u64).unwrap();
        unsafe { std::slice::from_raw_parts(p, len) }.to_vec()
    }
    fn out_of_reset(&self) {
        self.w(GCTL, 4, 1);
    }
    /// Two 960-byte entries, both IOC, the position buffer on, sample bytes i & 0xff (entry 0) and !i (entry 1).
    fn program_stream(&self) {
        self.out_of_reset();
        let mut bdl = Vec::new();
        for addr in [BUF0, BUF1] {
            bdl.extend_from_slice(&addr.to_le_bytes());
            bdl.extend_from_slice(&(ENTRY as u32).to_le_bytes());
            bdl.extend_from_slice(&1u32.to_le_bytes());
        }
        self.put(BDL, &bdl);
        self.put(BUF0, &(0..ENTRY).map(|i| i as u8).collect::<Vec<_>>());
        self.put(BUF1, &(0..ENTRY).map(|i| !(i as u8)).collect::<Vec<_>>());
        self.put(DPL, &[0xee; 8]);
        self.w(SD_BDPL, 4, BDL);
        self.w(SD_CBL, 4, 2 * ENTRY);
        self.w(SD_LVI, 2, 1);
        self.w(SD_FIFOS + 2, 2, u64::from(FORMAT_48K_16_2));
        self.w(DPLBASE, 4, DPL | 1);
        self.w(INTCTL, 4, u64::from(INTCTL_GIE | INTCTL_SIE0));
    }
    fn start(&self) -> Running {
        self.w(SD_CTL, 1, u64::from(SD_CTL_RUN | SD_CTL_IOCE));
        lock(&self.hda.state).sd.run.expect("running")
    }
    fn position_buffer(&self) -> u32 {
        u32::from_le_bytes(self.get(DPL, 4).try_into().unwrap())
    }
    fn at(&self, run: &Running, frames: u64) -> u64 {
        run.v0 + count_at(frames, wav::RATE, self.hda.frequency)
    }
    fn tick(&self) -> u64 {
        count_at(1, TICK_HZ, self.hda.frequency)
    }
}

/// A test copier: the windowless protocol on the fixture's RAM.
fn plain(b: &Backing) -> impl Fn(&mut [Transfer<'_>], usize, &CopyPermit) -> Result<()> + Sync + '_ {
    move |t: &mut [Transfer<'_>], publish: usize, permit: &CopyPermit| io::windowless_permit(b, t, publish, permit)
}

/// Widths, read-only identity, write-1-to-clear bits, the aliases, the ring sizes and the CORBRP reset handshake; a
/// controller reset returns everything but STATESTS to its reset value.
#[test]
fn the_register_file() {
    let r = Rig::new();
    assert_eq!(r.r(GCAP, 2), 0x1001);
    assert_eq!((r.r(2, 1), r.r(3, 1)), (0, 1), "VMIN, VMAJ");
    assert_eq!((r.r(OUTPAY, 2), r.r(OUTPAY + 2, 2)), (0x3c, 0x1d));
    assert_eq!(r.r(GCTL, 4), 0, "in reset at power-on");
    r.w(INTCTL, 4, 0xc000_0001);
    assert_eq!(r.r(INTCTL, 4), 0, "writes are dropped in reset");
    r.out_of_reset();
    assert_eq!(r.r(GCTL, 4), 1);
    assert_eq!(r.r(0x0e, 2), 1, "the codec at address 0 in STATESTS");
    r.w(INTCTL, 4, 0xc000_0001);
    assert_eq!(r.r(INTCTL, 4), 0xc000_0001);
    assert_eq!((r.r(0x4e, 1), r.r(0x5e, 1)), (0x42, 0x42), "256-entry rings only");
    r.w(0x4e, 1, 2);
    assert_eq!(r.r(0x4e, 1), 0x42);
    assert_eq!(r.r(SD_FIFOS, 2), 0xff);
    r.w(0x4a, 2, 0x8000);
    assert_eq!(r.r(0x4a, 2), 0x8000, "CORBRP reset reads 1 until cleared");
    r.w(0x4a, 2, 0);
    assert_eq!(r.r(0x4a, 2), 0);
    lock(&r.hda.state).sd.sts = SD_STS_BCIS | SD_STS_DESE;
    r.w(0x83, 1, u64::from(SD_STS_BCIS));
    assert_eq!(r.r(0x83, 1), u64::from(SD_STS_DESE));
    // A dword read at SD_CTL carries SDnSTS in its top byte; a dword write of it back clears what was set.
    let ctl = r.r(SD_CTL, 4);
    r.w(SD_CTL, 4, ctl);
    assert_eq!(r.r(0x83, 1), 0);
    let w0 = r.r(WALCLK_ALIAS, 4);
    std::thread::sleep(Duration::from_millis(1));
    assert!(r.r(WALCLK, 4).wrapping_sub(w0) >= 24_000, "WALCLK counts 24 MHz of V");
    assert_eq!(r.r(SD_LPIB_ALIAS, 4), r.r(SD_LPIB, 4));
    r.w(0x0e, 2, 1);
    assert_eq!(r.r(0x0e, 2), 0, "STATESTS is write-1-to-clear");
    r.w(GCTL, 4, 0);
    assert_eq!((r.r(GCTL, 4), r.r(INTCTL, 4)), (0, 0));
    r.w(GCTL, 4, 1);
    assert_eq!((r.r(INTCTL, 4), r.r(0x0e, 2)), (0, 1));
    assert_eq!(r.r(0x3000, 4), 0, "an unimplemented register reads 0");
    assert_eq!(r.hda.bar_access(0, BAR_IDX, 1, 2, None), Access::Completed(0), "a misaligned access reads 0");
}

/// Two verbs through the CORB come back in the RIRB, then RIRBWP and CORBRP move, RINTFL raises the line (CIE), and
/// clearing RIRBSTS lowers it.
#[test]
fn verbs_go_through_the_corb_and_rirb() {
    let r = Rig::new();
    r.out_of_reset();
    r.w(CORBLBASE, 4, CORB);
    r.w(RIRBLBASE, 4, RIRB);
    r.w(0x5a, 2, 1);
    r.w(RIRBCTL, 1, u64::from(RIRBCTL_DMAEN | RIRBCTL_RINTCTL));
    r.w(CORBCTL, 1, u64::from(CORBCTL_RUN));
    r.w(INTCTL, 4, u64::from(INTCTL_GIE | INTCTL_CIE));
    r.w(0x0e, 2, 1);
    r.put(CORB + 4, &0x000f_0000u32.to_le_bytes()); // root: vendor ID
    r.put(CORB + 8, &0x001f_0004u32.to_le_bytes()); // AFG: subordinate nodes
    r.put(CORB + 12, &0x100f_0000u32.to_le_bytes()); // codec 1: absent, no response
    let cancel = AtomicBool::new(false);
    let copy = plain(&r.b);
    let guest = Guest { backing: &r.b, copier: Copier::Test(&copy) };
    std::thread::scope(|scope| {
        let owner = scope.spawn(|| r.hda.owner(guest, &cancel));
        r.w(CORBWP, 2, 3);
        let start = Instant::now();
        while r.r(0x4a, 2) != 3 {
            assert!(start.elapsed() < Duration::from_secs(5), "CORBRP never reached 3");
            std::thread::sleep(Duration::from_micros(200));
        }
        assert!(r.irqs.level(GSI), "RINTFL with RINTCTL, CIE and GIE");
        r.hda.stop();
        owner.join().unwrap().unwrap();
    });
    assert_eq!(r.r(RIRBWP, 2), 2);
    let rirb = r.get(RIRB + 8, 16);
    assert_eq!(u32::from_le_bytes(rirb[0..4].try_into().unwrap()), codec::VENDOR_ID);
    assert_eq!(u32::from_le_bytes(rirb[4..8].try_into().unwrap()), 0, "codec address 0");
    assert_eq!(u32::from_le_bytes(rirb[8..12].try_into().unwrap()), 0x0002_0002);
    assert_eq!(r.r(0x5d, 1), u64::from(RIRBSTS_RINTFL));
    assert_eq!(r.r(INTSTS, 4), 0xc000_0000);
    // Stopped: the line is low. Served on as if running, clearing RINTFL lowers it.
    assert!(!r.irqs.level(GSI));
    lock(&r.hda.state).stopped = false;
    r.hda.update(&mut lock(&r.hda.state));
    assert!(r.irqs.level(GSI));
    r.w(0x5d, 1, u64::from(RIRBSTS_RINTFL));
    assert!(!r.irqs.level(GSI));
}

/// The BDL walk and the interrupt on the published position: a tick just before a crossing publishes a position short
/// of the boundary and raises nothing, and asks for its next turn at the crossing's V; that turn publishes the boundary
/// and raises BCIS (the line, with SIE and GIE). The ring gets exactly the played frames, entry 1 after entry 0, and
/// the position wraps at CBL.
#[test]
fn interrupts_follow_the_published_position() {
    let r = Rig::new();
    r.program_stream();
    let run = r.start();
    let copy = plain(&r.b);
    let guest = Guest { backing: &r.b, copier: Copier::Test(&copy) };
    let mut eng = Engine::default();
    let tick = r.tick();
    assert_eq!(r.hda.stream_turn(guest, &mut eng, run.v0, tick).unwrap(), Some(run.v0), "the BDL read");
    assert_eq!(eng.pass, 2 * ENTRY);
    let before = r.at(&run, 239);
    let next = r.hda.stream_turn(guest, &mut eng, before, tick).unwrap().unwrap();
    assert_eq!(r.position_buffer(), 956);
    assert_eq!(r.r(0x83, 1) & u64::from(SD_STS_BCIS), 0, "no interrupt short of the boundary");
    assert!(!r.irqs.level(GSI));
    assert_eq!(next, r.at(&run, 240), "the next turn at the crossing");
    r.hda.stream_turn(guest, &mut eng, next, tick).unwrap();
    assert_eq!(r.position_buffer(), 960);
    assert_ne!(r.r(0x83, 1) & u64::from(SD_STS_BCIS), 0);
    assert!(r.irqs.level(GSI));
    assert_eq!(r.hda.ring.seq().load(SeqCst), 240);
    assert_eq!(r.hda.ring.read_data(0, ENTRY as usize), r.get(BUF0, ENTRY as usize));
    r.w(0x83, 1, u64::from(SD_STS_BCIS));
    assert!(!r.irqs.level(GSI));
    // Past the end of the list: the position wraps at CBL, entry 1's bytes follow entry 0's.
    r.hda.stream_turn(guest, &mut eng, r.at(&run, 250), tick).unwrap();
    r.hda.stream_turn(guest, &mut eng, r.at(&run, 490), tick).unwrap();
    assert_eq!(r.position_buffer(), 40);
    assert_eq!(r.hda.ring.read_data(ENTRY, ENTRY as usize), r.get(BUF1, ENTRY as usize));
    assert_eq!(r.hda.ring.read_data(2 * ENTRY, 40), r.get(BUF0, 40));
    assert_eq!(r.hda.counts.iocs.load(SeqCst), 2);
    assert_eq!(r.hda.counts.late_fetch.load(SeqCst), 0);
    // A turn more than a buffer late skips to the present with silence and counts it.
    r.hda.stream_turn(guest, &mut eng, r.at(&run, 2000), tick).unwrap();
    assert_eq!(r.hda.counts.late_fetch.load(SeqCst), 1);
    assert_eq!(r.hda.ring.seq().load(SeqCst), 2000);
    assert!(r.hda.ring.read_data(600 * 4, 400 * 4).iter().all(|&b| b == 0));
}

/// The five actions that cancel the stream's pending copy, each while the copy is pending (the effect is at once, the
/// copy is dropped: no position published) and once it was granted (the polled bit or DPLBASE keeps its old value
/// until the owner finishes the copy, then the effect lands). No later batch writes the old position buffer.
#[test]
fn stops_cancel_a_pending_copy_and_wait_for_a_granted_one() {
    #[derive(Clone, Copy, Debug)]
    enum Act {
        Run,
        Srst,
        Crst,
        Dpl,
        BusMaster,
    }
    for act in [Act::Run, Act::Srst, Act::Crst, Act::Dpl, Act::BusMaster] {
        for granted in [false, true] {
            let r = Rig::new();
            r.program_stream();
            let run = r.start();
            let mut eng = Engine::default();
            let tick = r.tick();
            {
                let copy = plain(&r.b);
                let guest = Guest { backing: &r.b, copier: Copier::Test(&copy) };
                r.hda.stream_turn(guest, &mut eng, run.v0, tick).unwrap();
            }
            let act_now = || match act {
                Act::Run => r.w(SD_CTL, 1, u64::from(SD_CTL_IOCE)),
                Act::Srst => r.w(SD_CTL, 1, u64::from(SD_CTL_SRST)),
                Act::Crst => r.w(GCTL, 4, 0),
                Act::Dpl => r.w(DPLBASE, 4, 0),
                Act::BusMaster => r.hda.config_write(1, 0, &[0x02, 0x00]),
            };
            // What the guest polls: RUN, SRST, CRST, DPLBASE; Bus Master has nothing to poll.
            let polled = || match act {
                Act::Run => r.r(SD_CTL, 1) & u64::from(SD_CTL_RUN),
                Act::Srst => r.r(SD_CTL, 1) & u64::from(SD_CTL_SRST),
                Act::Crst => r.r(GCTL, 4) & 1,
                Act::Dpl => r.r(DPLBASE, 4),
                Act::BusMaster => 0,
            };
            let old = polled();
            let during = Mutex::new(None);
            let copy = |t: &mut [Transfer<'_>], publish: usize, permit: &CopyPermit| {
                if granted {
                    let result = io::windowless_permit(&r.b, t, publish, permit);
                    act_now();
                    *lock(&during) = Some(polled());
                    result
                } else {
                    act_now();
                    io::windowless_permit(&r.b, t, publish, permit)
                }
            };
            let guest = Guest { backing: &r.b, copier: Copier::Test(&copy) };
            r.hda.stream_turn(guest, &mut eng, r.at(&run, 100), tick).unwrap();
            let what = format!("{act:?}, granted {granted}");
            if granted {
                assert_eq!(*lock(&during), Some(old), "{what}: the polled value lags");
                assert_eq!(r.position_buffer(), 400, "{what}: the granted copy published");
            } else {
                assert_eq!(r.position_buffer(), 0xeeee_eeee, "{what}: the cancelled copy wrote nothing");
            }
            let after = polled();
            match act {
                Act::Run | Act::Crst | Act::Dpl => assert_eq!(after, 0, "{what}"),
                Act::Srst => assert_eq!(after, u64::from(SD_CTL_SRST), "{what}"),
                Act::BusMaster => {}
            }
            let running = lock(&r.hda.state).sd.run.is_some();
            assert_eq!(running, matches!(act, Act::Dpl | Act::BusMaster), "{what}: the run");
            r.put(DPL, &[0xee; 8]);
            let copy = plain(&r.b);
            let guest = Guest { backing: &r.b, copier: Copier::Test(&copy) };
            r.hda.stream_turn(guest, &mut eng, r.at(&run, 200), tick).unwrap();
            assert_eq!(r.position_buffer(), 0xeeee_eeee, "{what}: a later turn");
        }
    }
}

/// A BDL outside RAM sets DESE; a list whose length differs from CBL is counted; a format other than 48 kHz/16/2 is
/// counted.
#[test]
fn descriptor_errors_and_mismatches_are_reported() {
    let r = Rig::new();
    r.program_stream();
    r.w(SD_CBL, 4, 3 * ENTRY);
    r.w(SD_FIFOS + 2, 2, 0x0031);
    let run = r.start();
    let copy = plain(&r.b);
    let guest = Guest { backing: &r.b, copier: Copier::Test(&copy) };
    let mut eng = Engine::default();
    r.hda.stream_turn(guest, &mut eng, run.v0, r.tick()).unwrap();
    assert_eq!(r.hda.counts.bdl_mismatch.load(SeqCst), 1);
    assert_eq!(r.hda.counts.format_mismatch.load(SeqCst), 1);
    r.w(SD_CTL, 1, 0);
    r.w(SD_BDPL, 4, 0x8000_0000);
    r.w(SD_CTL, 1, u64::from(SD_CTL_RUN | SD_CTL_DEIE));
    let run = lock(&r.hda.state).sd.run.unwrap();
    r.hda.stream_turn(guest, &mut eng, run.v0, r.tick()).unwrap();
    assert_eq!(r.r(0x83, 1) & u64::from(SD_STS_DESE), u64::from(SD_STS_DESE));
}

/// The busy guard is held only while an interrupt can still come.
#[test]
fn busy_only_while_an_interrupt_can_come() {
    let r = Rig::new();
    r.program_stream();
    r.w(INTCTL, 4, 0);
    r.start();
    assert_eq!(r.irqs.live(), 0, "a running stream with SIE and GIE clear cannot fire");
    r.w(INTCTL, 4, u64::from(INTCTL_GIE | INTCTL_SIE0));
    assert_eq!(r.irqs.live(), 1);
    r.w(SD_CTL, 1, 0);
    assert_eq!(r.irqs.live(), 0);
}

/// Writes a BDL of `n` entries of `len` bytes, all at BUF0, with CBL `cbl`, and starts the stream.
fn hostile(r: &Rig, n: u64, len: u32, cbl: u64) -> Running {
    r.program_stream();
    let mut bdl = Vec::new();
    for _ in 0..n {
        bdl.extend_from_slice(&BUF0.to_le_bytes());
        bdl.extend_from_slice(&len.to_le_bytes());
        bdl.extend_from_slice(&0u32.to_le_bytes());
    }
    r.put(BDL, &bdl);
    r.w(SD_LVI, 2, n - 1);
    r.w(SD_CBL, 4, cbl);
    r.start()
}

/// Turns at one V until one asks for a later V: each turn at once must have moved the fetch on. The turns taken.
fn turns_until_rest(r: &Rig, guest: Guest<'_>, eng: &mut Engine, now: u64) -> usize {
    for n in 1..10_000 {
        let before = eng.fetched;
        let next = r.hda.stream_turn(guest, eng, now, r.tick()).unwrap().unwrap();
        if next > now {
            return n;
        }
        assert!(eng.fetched > before, "a turn again at once without progress (turn {n})");
    }
    panic!("the owner never rests");
}

/// B1: a batch never exceeds the copy's limits. A list of 256 two-byte entries under a CBL of 4 GiB - 256, a turn
/// 0.5 s late (about 50,000 ranges due), and a list of 32 KiB entries under an 8 MiB CBL, a turn 6 s late (1.15 MB due):
/// each is fetched in batches within the limits, every batch's copy succeeds (no descriptor error, no late skip), and
/// the owner rests once it caught up.
#[test]
fn batches_stay_within_the_copy_limits() {
    for (n, len, cbl, frames) in [(256u64, 2u32, 0xffff_ff00u64, 24_000u64), (256, 0x8000, 256 * 0x8000, 288_000)] {
        let r = Rig::new();
        let run = hostile(&r, n, len, cbl);
        let copy = |t: &mut [Transfer<'_>], publish: usize, permit: &CopyPermit| {
            let bytes: usize = t.iter().map(|t| match t {
                Transfer::Read { bytes, .. } => bytes.len(),
                Transfer::Write { bytes, .. } => bytes.len(),
            }).sum();
            assert!(t.len() <= crate::execution::io::MAX_SPANS && bytes <= crate::execution::io::MAX_BYTES, "{} ranges, {bytes} bytes", t.len());
            io::windowless_permit(&r.b, t, publish, permit)
        };
        let guest = Guest { backing: &r.b, copier: Copier::Test(&copy) };
        let mut eng = Engine::default();
        r.hda.stream_turn(guest, &mut eng, run.v0, r.tick()).unwrap();
        assert_eq!(eng.pass, n * u64::from(len));
        let now = r.at(&run, frames);
        let turns = turns_until_rest(&r, guest, &mut eng, now);
        assert!(turns > 1, "the backlog took more than one batch");
        assert_eq!(eng.fetched, frames * 4 + FIFOS);
        assert_eq!(r.r(0x83, 1) & u64::from(SD_STS_DESE), 0);
        assert_eq!(r.hda.counts.late_fetch.load(SeqCst), 0);
        assert_eq!(r.position_buffer() as u64, frames * 4 % cbl);
    }
}

/// B1: a copy refused before its grant with nothing stopping the stream is a descriptor error, not a retry at once.
#[test]
fn a_refused_copy_is_a_descriptor_error() {
    let r = Rig::new();
    r.program_stream();
    let run = r.start();
    let refuse = |t: &mut [Transfer<'_>], publish: usize, permit: &CopyPermit| {
        if t.len() > 1 { Err("refused".to_string()) } else { io::windowless_permit(&r.b, t, publish, permit) }
    };
    let guest = Guest { backing: &r.b, copier: Copier::Test(&refuse) };
    let mut eng = Engine::default();
    r.hda.stream_turn(guest, &mut eng, run.v0, r.tick()).unwrap();
    let now = r.at(&run, 100);
    let next = r.hda.stream_turn(guest, &mut eng, now, r.tick()).unwrap().unwrap();
    assert!(next > now, "no turn again at once after a refusal");
    assert!(eng.dead);
    assert_ne!(r.r(0x83, 1) & u64::from(SD_STS_DESE), 0);
    assert_eq!(r.hda.stream_turn(guest, &mut eng, next, r.tick()).unwrap(), Some(next + r.tick()), "a dead run rests");
}

/// Clearing CORBCTL.RUN or RIRBCTL.DMAEN stops the command rings as the stream's stops do: during a pending copy the
/// exchange is dropped (no RIRB entry written); during a granted one the bit reads 1 until the copy finished, then 0,
/// and no later write reaches the RIRB.
#[test]
fn corb_and_rirb_stops_cancel_or_wait_for_the_command_copy() {
    for (reg, bit) in [(CORBCTL, CORBCTL_RUN), (RIRBCTL, RIRBCTL_DMAEN)] {
        for granted in [false, true] {
            let r = Rig::new();
            r.out_of_reset();
            r.w(CORBLBASE, 4, CORB);
            r.w(RIRBLBASE, 4, RIRB);
            r.w(RIRBCTL, 1, u64::from(RIRBCTL_DMAEN));
            r.w(CORBCTL, 1, u64::from(CORBCTL_RUN));
            r.put(CORB + 4, &0x000f_0000u32.to_le_bytes());
            r.put(RIRB + 8, &[0xee; 8]);
            r.w(CORBWP, 2, 1);
            let keep = if reg == CORBCTL { 0 } else { u64::from(RIRBCTL_RINTCTL) };
            let during = Mutex::new(None);
            let copy = |t: &mut [Transfer<'_>], publish: usize, permit: &CopyPermit| {
                let reads = matches!(t[0], Transfer::Read { .. });
                if granted && reads {
                    let result = io::windowless_permit(&r.b, t, publish, permit);
                    r.w(reg, 1, keep);
                    *lock(&during) = Some(r.r(reg, 1) & u64::from(bit));
                    result
                } else {
                    if reads {
                        r.w(reg, 1, keep);
                    }
                    io::windowless_permit(&r.b, t, publish, permit)
                }
            };
            let guest = Guest { backing: &r.b, copier: Copier::Test(&copy) };
            r.hda.command_turn(guest).unwrap();
            let what = format!("{reg:#x}, granted {granted}");
            if granted {
                assert_eq!(*lock(&during), Some(u64::from(bit)), "{what}: the bit lags");
            }
            assert_eq!(r.r(reg, 1) & u64::from(bit), 0, "{what}: stopped after the copy");
            assert_eq!(r.get(RIRB + 8, 8), [0xee; 8], "{what}: no RIRB entry written after the stop");
            assert_eq!(r.r(RIRBWP, 2), 0, "{what}");
        }
    }
}
