//! The mapped-memory test function (`[debug] mapped_testdev`, a test option; docs/restructure/mapped-device-memory-plan.md):
//! natemu's own test function for mapped device memory, for Linux guest cases. No driver binds it and it is never on by
//! default.
//!
//! Identity: vendor 1B36H, device 0005H (as the multi-BAR test function, [`super::testdev`]), revision 01H, class code
//! 00FFH, header type 0, subsystem 1B36H:0100H (natemu's choice, so a guest can tell the two apart), no interrupt pin, no
//! capabilities.
//!
//! BARs:
//! - BAR0-1: [`REGION`] (2 MiB) of 64-bit prefetchable memory, mapped ([`Function::mapped`]): host-backed device memory
//!   ([`DeviceMemory`]) that the guest reads and writes natively wherever BAR0 decodes. It starts zeroed. An access that
//!   still reaches the bus inside it (none should) reads all-ones and its write is dropped.
//! - BAR2: 4 KiB of 32-bit memory, the control page, emulated. 8-byte registers: `SUM` (+8, read: the wrapping 64-bit sum
//!   of the region's 8-byte words, computed through a second, read-only mapping of the object, [`super::memory::View`],
//!   never the guest's) and `FILL` (+16, write: the host fills the region, word k = [`fill_word`]`(value, k)`). Every
//!   other access reads 0 or is dropped.
//! - BAR3-4, only with `debug.io.live_testdev`: [`WINDOW`] (1 GiB) of 64-bit prefetchable memory, a live window
//!   ([`super::live`]). The guest asks the function's own thread ([`MappedTestDev::run`]) to map, check and unmap memory in
//!   it through words in BAR0 ([`mail`]), so that neither side's wait makes an exit.
use super::configuration::{
    PciBarConfiguration, PciBarPrefetchable, PciClassCode, PciConfiguration, PciHeaderType, PciSubclass,
};
use super::memory::View;
use super::live::{LiveMemory, MapError, Vm, Window};
use super::{BARS, Bar, BarKind, Bars, DeviceMemory, Function};
use crate::devices::{Access, mask};
use crate::execution::io::{Drops, Pause, Revoked};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::{Acquire, SeqCst}, fence};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const VENDOR: u16 = 0x1b36;
const DEVICE: u16 = 0x0005;
const REVISION: u8 = 0x01;
const SUBSYSTEM: (u16, u16) = (0x1b36, 0x0100);
/// BAR0's region, mapped.
pub const REGION: u64 = 2 << 20;
/// BAR2, the control page.
const CONTROL: u64 = 0x1000;
/// The control page's registers.
pub const SUM: u64 = 8;
pub const FILL: u64 = 16;
/// With the live window: a write asks for a device reset, which the function's thread does later (every mapping goes, in one
/// pause); reads 1 until it is done.
pub const RESET: u64 = 24;
/// With the live window: a write keeps the writing vCPU in this exit for so many milliseconds (1000 at most), so it cannot
/// park. With [`STALL_END`] the access is then refused, which ends the run: the only way one ends while an unmap waits, since
/// the vCPUs that parked for it cannot end it.
pub const STALL: u64 = 32;
pub const STALL_END: u64 = 1 << 32;

/// BAR3's live window.
pub const WINDOW: u64 = 1 << 30;
/// The live window's mailbox: 8-byte words of BAR0. The guest writes the arguments, then a new number to `REQUEST`; the
/// thread answers with `RESULT`, then the number in `DONE`. tests/devices/live_map.c is the other side.
pub mod mail {
    pub const REQUEST: u64 = 0;
    pub const OP: u64 = 8;
    pub const OFFSET: u64 = 16;
    pub const LEN: u64 = 24;
    pub const SEED: u64 = 32;
    pub const NEXT: u64 = 40;
    pub const DONE: u64 = 64;
    pub const RESULT: u64 = 72;
    /// Map `LEN` bytes of a new object at `OFFSET`, word k = `fill_word(SEED, k)`. `RESULT`: 0, or why it was refused, with
    /// nothing changed: 1 a bad range, 2 an overlap, 3 the table is full, 4 the pool is.
    pub const MAP: u64 = 1;
    /// `RESULT` = the words that are not `SEED`'s; then writes `NEXT`'s.
    pub const EXCHANGE: u64 = 2;
    /// Unmap `OFFSET`, waiting `NEXT` ms at most for the vCPUs (0: 4000). `RESULT`: 0, or 1 when they did not park in time.
    /// `SEED`: 0, or a control that breaks it: 1 asks no vCPU to drop its shadows, 2 no halted one.
    pub const UNMAP: u64 = 3;
    /// Starts a new series: the report's counts and times begin here.
    pub const BEGIN: u64 = 4;
    /// Ends it: one `natemu: live {json}` line on standard error, `NEXT` its label.
    pub const END: u64 = 5;
    /// Adds 1 to word `NEXT` of the mapping at `OFFSET`, `SEED` times, each an atomic of the Mac's.
    pub const ADD: u64 = 6;
    /// How many times a vCPU has entered [`super::STALL`]'s wait.
    pub const STALLS: u64 = 80;
}
/// One series' times, in nanoseconds, and the region table's `seq` at its start.
#[derive(Default)]
struct Series {
    seq: u64,
    map: Vec<u64>,
    /// Mappings taken away, in `held.len()` pauses.
    unmaps: u64,
    admit: Vec<u64>,
    held: Vec<u64>,
    halted: u64,
    /// vCPUs asked to drop their shadows.
    asked: u64,
}
impl Series {
    fn paused(&mut self, p: Pause) {
        self.admit.push(p.admit.as_nanos() as u64);
        self.held.push(p.held.as_nanos() as u64);
        self.halted += u64::from(p.halted);
        self.asked += u64::from(p.asked);
        self.unmaps += p.unmapped;
    }
}
/// How long an unmap waits for every vCPU to park.
const WAIT: Duration = Duration::from_secs(4);
fn spread(v: &mut [u64]) -> serde_json::Value {
    v.sort_unstable();
    let at = |q: usize| v.get(v.len().saturating_sub(1) * q / 1000).copied().unwrap_or(0);
    serde_json::json!({"p50": at(500), "p99": at(990), "max": at(1000)})
}

struct Subclass(u8);
impl PciSubclass for Subclass {
    fn get_register_value(&self) -> u8 {
        self.0
    }
}

/// `FILL`'s pattern: word `k` of the region for the value written (as the driver's test device, `fill_word`).
pub fn fill_word(value: u64, k: u64) -> u64 {
    value ^ k.wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

/// The test function.
pub struct MappedTestDev {
    config: Mutex<PciConfiguration>,
    requests: Vec<(u8, BarKind, u64)>,
    bars: Bars,
    memory: Arc<DeviceMemory>,
    view: View,
    live: Option<Arc<Window>>,
    /// A reset is asked for and not done ([`RESET`]).
    resetting: AtomicBool,
    stalls: AtomicU64,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl MappedTestDev {
    /// The function with a new, zeroed region, its BARs at 0 until the bus places them.
    pub fn new() -> crate::Result<Arc<Self>> {
        Self::with(None)
    }
    /// The function, with BAR3 the live window `live` (of [`WINDOW`] bytes).
    pub fn with(live: Option<Window>) -> crate::Result<Arc<Self>> {
        let memory = DeviceMemory::new(REGION)?;
        let view = memory.view()?;
        let mut config = PciConfiguration::new(
            VENDOR,
            DEVICE,
            REVISION,
            PciClassCode::TooOld,
            &Subclass(0xff),
            None,
            PciHeaderType::Device,
            SUBSYSTEM.0,
            SUBSYSTEM.1,
            None,
        );
        let mut requests = vec![(0, BarKind::Mem64, REGION), (2, BarKind::Mem32, CONTROL)];
        requests.extend(live.as_ref().map(|w| (3, BarKind::Mem64, w.len())));
        for &(index, kind, len) in &requests {
            let prefetch = if index != 2 {
                PciBarPrefetchable::Prefetchable
            } else {
                PciBarPrefetchable::NotPrefetchable
            };
            let bar = PciBarConfiguration::new(index.into(), len, kind.into(), prefetch);
            config.add_pci_bar(&bar).map_err(|e| format!("mapped test function BAR{index}: {e:?}"))?;
        }
        let bars = Bars::new(&requests);
        bars.publish(&config);
        Ok(Arc::new(MappedTestDev { config: Mutex::new(config), requests, bars, memory, view, live: live.map(Arc::new), resetting: AtomicBool::new(false), stalls: AtomicU64::new(0) }))
    }
    /// The live window's thread: serves the mailbox until the run ends (`cancel`, or [`Window::stop`]). It holds the VM busy, so a
    /// guest whose vCPUs all halt for an answer is not ended.
    pub fn run(&self, vm: Vm, irqs: &crate::irq::Irqs, cancel: &AtomicBool) -> crate::Result<()> {
        let Some(window) = &self.live else { return Ok(()) };
        let _busy = irqs.busy();
        let mut last = 0;
        let mut series = Series::default();
        while !cancel.load(SeqCst) && !window.stopped() {
            if self.resetting.load(SeqCst) {
                match window.clear(vm, WAIT) {
                    Ok(p) => series.paused(p),
                    Err(Revoked::Stopping) => return Ok(()),
                    // Still in place: the guest goes on waiting for its reset, and this tries again.
                    Err(Revoked::NotParked) => continue,
                    Err(Revoked::Refused(e) | Revoked::Failed(e)) => return Err(e),
                }
                self.resetting.store(false, SeqCst);
            }
            let mut mail = [0u64; 6];
            self.memory.read_words(mail::REQUEST, &mut mail[..1]);
            if mail[0] == last {
                std::thread::sleep(Duration::from_micros(20));
                continue;
            }
            fence(Acquire);
            last = mail[0];
            self.memory.read_words(mail::OP, &mut mail[1..]);
            let [_, op, offset, len, seed, next] = mail;
            let result = match op {
                mail::MAP => {
                    let memory = LiveMemory::new(len)?;
                    (0..len / 8).for_each(|k| memory.word(k).store(fill_word(seed, k), SeqCst));
                    let began = Instant::now();
                    let mapped = window.map(vm, offset, len, memory);
                    series.map.push(began.elapsed().as_nanos() as u64);
                    match mapped {
                        Ok(()) => 0,
                        Err(MapError::BadRange) => 1,
                        Err(MapError::Overlap) => 2,
                        Err(MapError::TableFull) => 3,
                        Err(MapError::PoolFull) => 4,
                        Err(MapError::Host(e)) => return Err(e),
                    }
                }
                mail::EXCHANGE => window.with(offset, |m| {
                    let wrong = (0..len / 8).filter(|&k| m.word(k).load(SeqCst) != fill_word(seed, k)).count();
                    (0..len / 8).for_each(|k| m.word(k).store(fill_word(next, k), SeqCst));
                    wrong as u64
                }).ok_or("live test device: nothing there to exchange")?,
                mail::ADD => window.with(offset, |m| {
                    (0..seed).for_each(|_| { m.word(next).fetch_add(1, SeqCst); });
                    0
                }).ok_or("live test device: nothing there to add to")?,
                mail::UNMAP => {
                    let drops = [Drops::Needed, Drops::None, Drops::NotHalted][seed.min(2) as usize];
                    let wait = if next == 0 { WAIT } else { Duration::from_millis(next) };
                    match window.unmap(vm, &[offset], wait, drops) {
                        Ok(p) => {
                            series.paused(p);
                            0
                        }
                        Err(Revoked::NotParked) => 1,
                        Err(Revoked::Stopping) => {
                            eprintln!("natemu: live unmap given up: the run ended");
                            return Ok(());
                        }
                        Err(Revoked::Refused(e) | Revoked::Failed(e)) => return Err(e),
                    }
                }
                mail::BEGIN => {
                    series = Series { seq: vm.backing.mapped_regions().seq.load(SeqCst), ..Series::default() };
                    0
                }
                mail::END => {
                    let report = serde_json::json!({
                        "label": next,
                        "pauses": series.held.len(),
                        "unmaps": series.unmaps,
                        "asked_to_drop": series.asked,
                        "region_seq_moved": vm.backing.mapped_regions().seq.load(SeqCst) - series.seq,
                        "halted_at_unmap": series.halted,
                        "map_ns": spread(&mut series.map),
                        "admit_ns": spread(&mut series.admit),
                        "held_ns": spread(&mut series.held),
                    });
                    eprintln!("natemu: live {report}");
                    0
                }
                _ => return Err(format!("live test device: request {op}")),
            };
            self.memory.write_words(mail::RESULT, &[result]);
            fence(SeqCst);
            self.memory.write_words(mail::DONE, &[last]);
        }
        Ok(())
    }
    /// The wrapping sum of the region's words, through the view.
    pub fn sum(&self) -> u64 {
        let mut words = vec![0u64; 4096];
        let mut sum = 0u64;
        for at in (0..self.memory.len()).step_by(8 * words.len()) {
            self.view.read_words(at, &mut words);
            sum = words.iter().fold(sum, |a, &w| a.wrapping_add(w));
        }
        sum
    }
}

impl Function for MappedTestDev {
    fn config_read(&self, reg_idx: usize) -> u32 {
        lock(&self.config).read_reg(reg_idx)
    }
    fn config_write(&self, reg_idx: usize, offset: u64, data: &[u8]) {
        let mut config = lock(&self.config);
        let _ = config.write_config_register(reg_idx, offset, data);
        self.bars.publish(&config);
    }
    fn bars(&self) -> [Option<Bar>; BARS] {
        self.bars.get()
    }
    fn bar_requests(&self) -> Vec<(u8, BarKind, u64)> {
        self.requests.clone()
    }
    fn mapped(&self, bar: u8) -> Option<Arc<DeviceMemory>> {
        (bar == 0).then(|| self.memory.clone())
    }
    fn live(&self) -> Option<(u8, Arc<Window>)> {
        self.live.clone().map(|w| (3, w))
    }
    fn assign(&self, index: u8, base: u64) {
        self.bars.assign(&mut lock(&self.config), index, base);
    }
    fn bar_access(&self, _: usize, bar: u8, offset: u64, size: u64, value: Option<u64>) -> Access {
        Access::Completed(match (bar, offset, size, value) {
            // The mapped region: what reaches the bus reads all-ones, its writes are dropped.
            (0 | 3, _, _, None) => mask(size),
            (2, RESET, 8, None) => self.resetting.load(SeqCst).into(),
            (2, RESET, 8, Some(_)) if self.live.is_some() => {
                self.resetting.store(true, SeqCst);
                0
            }
            (2, STALL, 8, Some(ms)) if self.live.is_some() => {
                self.memory.write_words(mail::STALLS, &[self.stalls.fetch_add(1, SeqCst) + 1]);
                std::thread::sleep(Duration::from_millis((ms & (STALL_END - 1)).min(1000)));
                if ms & STALL_END != 0 {
                    return Access::Refused;
                }
                0
            }
            (2, SUM, 8, None) => self.sum(),
            (2, FILL, 8, Some(v)) => {
                let words: Vec<u64> = (0..self.memory.len() / 8).map(|k| fill_word(v, k)).collect();
                self.memory.write_words(0, &words);
                0
            }
            _ => 0,
        })
    }
    fn bar_poll(&self, _: usize, _: u8, _: u64) -> Access {
        Access::Refused
    }
    fn quiesce(&self) -> crate::Result<bool> {
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_bars_and_registers() {
        let f = MappedTestDev::new().unwrap();
        assert_eq!(f.config_read(0), 0x0005_1b36, "vendor, device");
        assert_eq!(f.config_read(2), 0x00ff_0001, "class 00H, subclass FFH, revision 1");
        assert_eq!(f.config_read(11), 0x0100_1b36, "subsystem");
        assert_eq!(f.config_read(15) >> 8 & 0xff, 0, "no interrupt pin");
        assert_eq!(f.bar_requests(), vec![(0, BarKind::Mem64, 2 << 20), (2, BarKind::Mem32, 0x1000)]);
        assert!(f.mapped(0).is_some_and(|m| m.len() == 2 << 20) && f.mapped(2).is_none());
        assert_eq!(f.config_read(4) & 0xf, 0xc, "BAR0: 64-bit prefetchable memory");
        assert_eq!(f.config_read(6) & 0xf, 0, "BAR2: 32-bit memory");
        // SUM of the zeroed region, FILL, and SUM again (through the view)
        let read = |off, size| match f.bar_access(0, 2, off, size, None) {
            Access::Completed(v) => v,
            other => panic!("{other:?}"),
        };
        assert_eq!(read(SUM, 8), 0);
        f.bar_access(0, 2, FILL, 8, Some(0x0123_4567_89ab_cdef));
        let want = (0..REGION / 8).fold(0u64, |a, k| a.wrapping_add(fill_word(0x0123_4567_89ab_cdef, k)));
        assert_eq!(read(SUM, 8), want);
        let mut w = [0u64; 2];
        f.mapped(0).unwrap().read_words(8, &mut w);
        assert_eq!(w, [fill_word(0x0123_4567_89ab_cdef, 1), fill_word(0x0123_4567_89ab_cdef, 2)]);
        // the region through the bus: all-ones, writes dropped
        assert!(matches!(f.bar_access(0, 0, 16, 4, None), Access::Completed(0xffff_ffff)));
        f.bar_access(0, 0, 16, 8, Some(5));
        f.mapped(0).unwrap().read_words(16, &mut w[..1]);
        assert_eq!(w[0], fill_word(0x0123_4567_89ab_cdef, 2));
        assert_eq!(read(0, 8), 0, "other registers read 0");
    }
}
