//! The virtio-input tablet (virtio 1.2 §5.8, device ID 18; `machine.tablet`): an absolute pointer with three buttons
//! and a wheel, the layout QEMU's virtio-tablet advertises (EV_ABS {ABS_X, ABS_Y} 0..32767, EV_KEY {BTN_LEFT,
//! BTN_RIGHT, BTN_MIDDLE}, EV_REL {REL_WHEEL}), which Linux's `virtio_input` with udev and Windows' `vioinput` both
//! turn into "a mouse that knows positions" (docs/superpowers/specs/2026-12-18-virtio-tablet-design.md). Written from
//! the virtio specification; no driver or device source is adapted.
//!
//! **Model.** Queue 0 `eventq` (DeviceWrites, messages): each 8-byte event (`le16 type, le16 code, le32 value`) is
//! one message. Queue 1 `statusq` (DeviceReads): every request is answered and ignored (LED feedback, which a device
//! without EV_LED never gets). The configuration (§5.8.4) answers the (select, subsel) pair the driver last wrote
//! ([`super::Model::config_write`], PCI only), from the table in [`answer`]; a reset sets both to 0.
//!
//! **Host side** ([`TabletInput`]): a report (events ending with SYN_REPORT) goes in whole or not at all
//! ([`super::ModelPort::deliver_all`]; §5.8.6.2). `wait_report` waits for backlog room on the model's doorbell, never
//! on a vCPU. Liveness is DRIVER_OK: [`super::Model::started`] records the incarnation's port and bumps a change
//! counter, [`super::Model::reset`] clears it and bumps the counter, so a waiter or the control server's watcher sees
//! every start and reset.
use super::model::{Direction, Model, ModelPort, QueueSpec, Reply};
use crate::pci::configuration::PciClassCode;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// virtio-input's device ID (virtio 1.2 §5).
pub const DEVICE_ID: u32 = 18;
const EVENTQ: u16 = 0;
/// Configuration: select, subsel, size, 5 reserved bytes, a 128-byte union (§5.8.4).
const CONFIG: usize = 136;
const UNION: usize = 128;
/// `select` values (§5.8.4).
const ID_NAME: u8 = 0x01;
const ID_SERIAL: u8 = 0x02;
const ID_DEVIDS: u8 = 0x03;
const PROP_BITS: u8 = 0x10;
const EV_BITS: u8 = 0x11;
const ABS_INFO: u8 = 0x12;

/// Linux's event types and codes (include/uapi/linux/input-event-codes.h), which virtio-input uses (§5.8.6).
pub const EV_SYN: u16 = 0x00;
pub const EV_KEY: u16 = 0x01;
pub const EV_REL: u16 = 0x02;
pub const EV_ABS: u16 = 0x03;
pub const SYN_REPORT: u16 = 0;
pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;
pub const REL_WHEEL: u16 = 0x08;
pub const ABS_X: u16 = 0x00;
pub const ABS_Y: u16 = 0x01;
/// The axes' range is 0..=ABS_MAX (with exactly this range `vioinput` adds no HID Physical items).
pub const ABS_MAX: u32 = 32767;

const NAME: &[u8] = b"natemu Virtio Tablet";
const SERIAL: &[u8] = b"tablet0";
/// bustype BUS_VIRTUAL, vendor, product, version: QEMU's tablet numbers, so guest hwdb entries for it match.
const DEVIDS: [u16; 4] = [0x0006, 0x0627, 0x0003, 0x0002];

/// One input event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Event {
    pub kind: u16,
    pub code: u16,
    pub value: i32,
}
impl Event {
    pub const SYN: Event = Event { kind: EV_SYN, code: SYN_REPORT, value: 0 };
    pub fn bytes(self) -> [u8; 8] {
        let mut b = [0; 8];
        b[..2].copy_from_slice(&self.kind.to_le_bytes());
        b[2..4].copy_from_slice(&self.code.to_le_bytes());
        b[4..].copy_from_slice(&self.value.to_le_bytes());
        b
    }
}

/// A bitmap with `bits` set, cut after its last set byte (§5.8.4: `size` is the bitmap's length).
fn bitmap(bits: &[u16]) -> Vec<u8> {
    let mut map = vec![0u8; UNION];
    for &b in bits {
        map[usize::from(b / 8)] |= 1 << (b % 8);
    }
    let len = map.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
    map.truncate(len);
    map
}

/// The configuration union for (select, subsel): its bytes, whose length is `size` (empty: size 0, the answer for
/// any pair the device does not support, §5.8.5.2).
pub fn answer(select: u8, subsel: u8) -> Vec<u8> {
    match (select, subsel) {
        (ID_NAME, 0) => NAME.to_vec(),
        (ID_SERIAL, 0) => SERIAL.to_vec(),
        (ID_DEVIDS, 0) => DEVIDS.iter().flat_map(|v| v.to_le_bytes()).collect(),
        (PROP_BITS, 0) => Vec::new(),
        (EV_BITS, s) if s == EV_KEY as u8 => bitmap(&[BTN_LEFT, BTN_RIGHT, BTN_MIDDLE]),
        (EV_BITS, s) if s == EV_REL as u8 => bitmap(&[REL_WHEEL]),
        (EV_BITS, s) if s == EV_ABS as u8 => bitmap(&[ABS_X, ABS_Y]),
        // struct virtio_input_absinfo: min, max, fuzz, flat, res (le32 each).
        (ABS_INFO, s) if s == ABS_X as u8 || s == ABS_Y as u8 => {
            [0, ABS_MAX, 0, 0, 0].iter().flat_map(|v| v.to_le_bytes()).collect()
        }
        _ => Vec::new(),
    }
}

/// What the tablet's host side and the model share.
#[derive(Default)]
struct LiveState {
    /// The started incarnation's port (DRIVER_OK), none before or after a reset.
    port: Option<ModelPort>,
    /// Bumped at every start and reset.
    changes: u64,
    /// `changes` when the model's doorbell was last registered on `port`.
    registered: Option<u64>,
    /// Bumped by the doorbell (backlog room, a receive queue ready, DRIVER_OK, stop).
    rings: u64,
}
#[derive(Default)]
struct Live {
    state: Mutex<LiveState>,
    changed: Condvar,
}
impl Live {
    fn lock(&self) -> MutexGuard<'_, LiveState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The tablet device model.
pub struct Tablet {
    queues: [QueueSpec; 2],
    /// (select, subsel) as the driver last wrote them.
    select: Mutex<(u8, u8)>,
    live: Arc<Live>,
}

impl Tablet {
    /// The model and its host input handle.
    pub fn new() -> (Arc<Tablet>, TabletInput) {
        let live = Arc::new(Live::default());
        let queue = |direction| QueueSpec { max: 64, direction, stream: false };
        let tablet = Arc::new(Tablet {
            queues: [queue(Direction::DeviceWrites), queue(Direction::DeviceReads)],
            select: Mutex::new((0, 0)),
            live: live.clone(),
        });
        (tablet, TabletInput { live })
    }
}

impl Model for Tablet {
    fn device_id(&self) -> u32 {
        DEVICE_ID
    }
    fn features(&self) -> u64 {
        0
    }
    fn accepts(&self, _: u64) -> bool {
        true
    }
    fn config(&self) -> Vec<u8> {
        let (select, subsel) = *self.select.lock().unwrap_or_else(|e| e.into_inner());
        let union = answer(select, subsel);
        let mut config = vec![0u8; CONFIG];
        config[0] = select;
        config[1] = subsel;
        config[2] = union.len() as u8;
        config[8..8 + union.len()].copy_from_slice(&union);
        config
    }
    /// Only `select` (offset 0) and `subsel` (offset 1) are writable; a wider write sets the bytes it covers.
    fn config_write(&self, offset: u64, bytes: &[u8]) {
        let mut sel = self.select.lock().unwrap_or_else(|e| e.into_inner());
        for (i, &b) in bytes.iter().enumerate() {
            match offset + i as u64 {
                0 => sel.0 = b,
                1 => sel.1 = b,
                _ => {}
            }
        }
    }
    fn queues(&self) -> &[QueueSpec] {
        &self.queues
    }
    /// Input device (09H), other (80H), as QEMU's virtio-tablet.
    fn pci_class(&self) -> (PciClassCode, u8) {
        (PciClassCode::InputDevice, 0x80)
    }
    /// statusq: answered and ignored.
    fn request(&self, _queue: u16, _readable: &[u8], _last: bool, _writable: usize) -> Reply {
        Reply::Done(None)
    }
    fn started(&self, port: ModelPort) {
        let mut s = self.live.lock();
        s.port = Some(port);
        s.changes += 1;
        drop(s);
        self.live.changed.notify_all();
    }
    fn reset(&self) {
        *self.select.lock().unwrap_or_else(|e| e.into_inner()) = (0, 0);
        let mut s = self.live.lock();
        s.port = None;
        s.changes += 1;
        drop(s);
        self.live.changed.notify_all();
    }
    fn drain(&self) -> bool {
        true
    }
}

/// How a report fared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Report {
    /// The device took the whole report.
    Taken,
    /// No room until the deadline (or the waiter was stopped): nothing of it was taken.
    Full,
    /// The incarnation the report was for is gone (reset, or not started): nothing was taken.
    Gone,
}

/// The tablet's host input (the control server's counterpart of [`crate::ps2::Ps2Input`]): cloneable, `Send`.
#[derive(Clone)]
pub struct TabletInput {
    live: Arc<Live>,
}

impl TabletInput {
    /// Whether the guest's driver started the device (DRIVER_OK) and has not reset it since.
    pub fn is_live(&self) -> bool {
        self.live.lock().port.is_some()
    }
    /// The change counter: bumped at every start and reset (an incarnation is the value while live).
    pub fn changes(&self) -> u64 {
        self.live.lock().changes
    }
    /// Waits until the change counter differs from `seen`, at most `timeout`; the counter then.
    pub fn wait_change(&self, seen: u64, timeout: Duration) -> u64 {
        let s = self.live.lock();
        let (s, _) = self
            .live
            .changed
            .wait_timeout_while(s, timeout, |s| s.changes == seen)
            .unwrap_or_else(|e| e.into_inner());
        s.changes
    }
    /// Wakes every waiter in [`TabletInput::wait_report`] (it then looks at its `stop` flag).
    pub fn wake(&self) {
        let mut s = self.live.lock();
        s.rings += 1;
        drop(s);
        self.live.changed.notify_all();
    }
    /// One report into incarnation `incarnation` (a value of [`TabletInput::changes`] while live), whole or not at all.
    pub fn try_report(&self, incarnation: u64, events: &[Event]) -> Report {
        self.attempt(incarnation, events).0
    }
    /// [`TabletInput::try_report`], waiting for room until `deadline` or `stop`.
    pub fn wait_report(&self, incarnation: u64, events: &[Event], deadline: Instant, stop: &AtomicBool) -> Report {
        loop {
            let (report, rings) = self.attempt(incarnation, events);
            if report != Report::Full {
                return report;
            }
            let s = self.live.lock();
            let mut s = s;
            while s.rings == rings && s.changes == incarnation && !stop.load(SeqCst) {
                let now = Instant::now();
                if now >= deadline {
                    return Report::Full;
                }
                s = self.live.changed.wait_timeout(s, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
            }
            if stop.load(SeqCst) {
                return Report::Full;
            }
        }
    }
    /// One try, and the doorbell count before it (a ring after that means room may have freed).
    fn attempt(&self, incarnation: u64, events: &[Event]) -> (Report, u64) {
        let (port, rings, register) = {
            let mut s = self.live.lock();
            let Some(port) = s.port.clone().filter(|_| s.changes == incarnation) else {
                return (Report::Gone, s.rings);
            };
            let register = s.registered != Some(s.changes);
            s.registered = Some(s.changes);
            (port, s.rings, register)
        };
        // Outside the lock: the doorbell runs under the device's lock and takes this one.
        if register {
            let live = self.live.clone();
            port.on_ready(move || {
                let mut s = live.lock();
                s.rings += 1;
                drop(s);
                live.changed.notify_all();
            });
        }
        let bytes: Vec<[u8; 8]> = events.iter().map(|e| e.bytes()).collect();
        let messages: Vec<&[u8]> = bytes.iter().map(|b| &b[..]).collect();
        if port.deliver_all(EVENTQ, &messages) {
            (Report::Taken, rings)
        } else if self.live.lock().changes != incarnation {
            (Report::Gone, rings)
        } else {
            (Report::Full, rings)
        }
    }
}

/// A started tablet on the model test rig (`super::model::tests::Rig`), for this module's tests and the control
/// server's.
#[cfg(test)]
pub(crate) mod testing {
    use super::super::model::tests::Rig;
    use super::*;

    /// The guest's side: it posts eventq buffers and reads what the device wrote into them.
    pub(crate) struct Guest<'a> {
        rig: &'a Rig<Tablet>,
        posted: std::cell::Cell<u64>,
    }
    impl Guest<'_> {
        /// Posts `n` more 8-byte eventq buffers (64 in all at most, the queue's size).
        pub fn post(&self, n: u64) {
            for _ in 0..n {
                let i = self.posted.get();
                assert!(i < 64, "the rig's eventq holds 64 buffers");
                self.rig.post_rx(i, 8);
                self.posted.set(i + 1);
            }
            self.rig.kick(0);
        }
        /// Every event the device wrote, in order.
        pub fn events(&self) -> Vec<Event> {
            self.rig
                .received()
                .chunks_exact(8)
                .map(|b| Event {
                    kind: u16::from_le_bytes([b[0], b[1]]),
                    code: u16::from_le_bytes([b[2], b[3]]),
                    value: i32::from_le_bytes([b[4], b[5], b[6], b[7]]),
                })
                .collect()
        }
        /// Waits (at most 5 s) until the device wrote `n` events.
        pub fn wait(&self, n: usize) -> Vec<Event> {
            super::super::model::tests::until("tablet events", || self.rig.used(0) as usize >= n);
            self.events()
        }
        /// A device reset and a fresh driver (a new incarnation); nothing posted.
        pub fn restart(&self) {
            self.rig.reinit();
            self.posted.set(0);
        }
    }

    /// Runs `body` with the input handle of a started tablet and its guest, the device's owner running meanwhile.
    pub(crate) fn run(body: impl FnOnce(&TabletInput, &Guest<'_>)) {
        let (tablet, input) = Tablet::new();
        let rig = Rig::with(tablet);
        rig.run(|rig| body(&input, &Guest { rig, posted: std::cell::Cell::new(0) }));
    }
}

#[cfg(test)]
mod tests {
    use super::testing::run;
    use super::*;

    fn ev(kind: u16, code: u16, value: i32) -> Event {
        Event { kind, code, value }
    }

    /// The configuration table (§5.8.4): each supported pair's size and payload, size 0 for the rest.
    #[test]
    fn config_answers_each_select() {
        assert_eq!(answer(ID_NAME, 0), b"natemu Virtio Tablet");
        assert_eq!(answer(ID_SERIAL, 0), b"tablet0");
        assert_eq!(answer(ID_DEVIDS, 0), [6, 0, 0x27, 6, 3, 0, 2, 0]);
        assert_eq!(answer(PROP_BITS, 0), b"");
        let keys = answer(EV_BITS, EV_KEY as u8);
        assert_eq!(keys.len(), 35, "BTN_MIDDLE (112H) is in byte 34");
        assert_eq!(&keys[34..], [0b111]);
        assert!(keys[..34].iter().all(|&b| b == 0));
        assert_eq!(answer(EV_BITS, EV_REL as u8), [0, 1], "REL_WHEEL is bit 8");
        assert_eq!(answer(EV_BITS, EV_ABS as u8), [0b11]);
        let info: Vec<u8> = [0u32, 32767, 0, 0, 0].iter().flat_map(|v| v.to_le_bytes()).collect();
        assert_eq!(answer(ABS_INFO, ABS_X as u8), info);
        assert_eq!(answer(ABS_INFO, ABS_Y as u8), info);
        // EV_SYN, EV_MSC, EV_LED, EV_REP, other selects and subsels: size 0.
        for (select, subsel) in [(EV_BITS, 0), (EV_BITS, 4), (EV_BITS, 0x11), (EV_BITS, 0x14), (ABS_INFO, 2), (ID_NAME, 1), (0, 0), (0x13, 0)] {
            assert_eq!(answer(select, subsel), b"", "{select:#x}/{subsel:#x}");
        }
        let (tablet, _) = Tablet::new();
        tablet.config_write(0, &[ID_SERIAL]);
        let config = tablet.config();
        assert_eq!(config.len(), 136);
        assert_eq!(config[..3], [ID_SERIAL, 0, 7]);
        assert_eq!(&config[8..15], b"tablet0");
        assert!(config[15..].iter().all(|&b| b == 0));
    }

    /// `deliver_all`: a report goes in whole or not at all. With no buffer posted, reports of three events fill the
    /// 64-message backlog to 63; the next one (three more) is refused whole, a one-event report still fits; once the
    /// guest posts buffers they arrive in order, and nothing of the refused report.
    #[test]
    fn a_report_is_taken_whole_or_not_at_all() {
        run(|input, guest| {
            assert!(input.is_live());
            let at = input.changes();
            let report = |x: i32| [ev(EV_ABS, ABS_X, x), ev(EV_ABS, ABS_Y, x), Event::SYN];
            for x in 0..21 {
                assert_eq!(input.try_report(at, &report(x)), Report::Taken, "report {x}");
            }
            assert_eq!(input.try_report(at, &report(99)), Report::Full);
            assert_eq!(input.try_report(at, &[ev(EV_KEY, BTN_LEFT, 1)]), Report::Taken);
            guest.post(64);
            let got = guest.wait(64);
            let want: Vec<Event> = (0..21).flat_map(report).chain([ev(EV_KEY, BTN_LEFT, 1)]).collect();
            assert_eq!(got, want);
            // An old incarnation's report is refused.
            assert_eq!(input.try_report(at + 1, &report(1)), Report::Gone);
        });
    }

    /// A guest that posts no buffers: `wait_report` waits for room until its deadline and takes nothing; buffers
    /// posted meanwhile let a waiting report in; a reset ends the incarnation (Gone) and a new start is live again.
    #[test]
    fn a_report_waits_for_room_until_its_deadline() {
        run(|input, guest| {
            let at = input.changes();
            let one = [ev(EV_REL, REL_WHEEL, 1), Event::SYN];
            for _ in 0..32 {
                assert_eq!(input.try_report(at, &one), Report::Taken);
            }
            let stop = AtomicBool::new(false);
            let start = Instant::now();
            assert_eq!(input.wait_report(at, &one, start + Duration::from_millis(100), &stop), Report::Full);
            assert!(start.elapsed() >= Duration::from_millis(100));
            // Room frees as the guest posts buffers: the waiting report goes in.
            std::thread::scope(|s| {
                let waiter = s.spawn(|| input.wait_report(at, &one, Instant::now() + Duration::from_secs(5), &stop));
                std::thread::sleep(Duration::from_millis(50));
                guest.post(2);
                assert_eq!(waiter.join().unwrap(), Report::Taken);
            });
            assert_eq!(guest.wait(2).len(), 2);
            let seen = input.changes();
            guest.restart();
            assert_eq!(input.wait_change(seen, Duration::from_secs(1)), seen + 2, "a reset and a start");
            assert!(input.is_live());
            assert_eq!(input.try_report(at, &one), Report::Gone, "the old incarnation");
            let now = input.changes();
            assert_eq!(input.try_report(now, &one), Report::Taken);
            guest.post(2);
            assert_eq!(guest.wait(2), one, "the new incarnation's report, nothing of the old backlog");
        });
    }
}
