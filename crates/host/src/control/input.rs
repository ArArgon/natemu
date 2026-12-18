//! Input events to the 8042's PS/2 keyboard and mouse (`docs/restructure/control-api-plan.md`, Translation to PS/2)
//! and to the virtio tablet (`docs/superpowers/specs/2026-12-18-virtio-tablet-design.md`), delivered without loss.
//!
//! **Translation.** A key is its set 2 make code ([`KeyCode::set2`], Microsoft's "USB HID to PS/2 Scan Code
//! Translation Table") and its break, F0 before the make's last byte (`Pause` has none). A pointer motion is split into
//! packets of at most 255 per axis (the mouse clamps beyond its 9 bits; each axis is clamped on its own, so the path
//! bends while the final position is exact) with dy negated (the API's dy is positive
//! downward, PS/2's upward); a scroll is packets whose wheel byte is the scroll's dy (at most 127 each), which the mouse
//! sends only in IntelliMouse mode. Every packet carries the buttons the guest holds.
//!
//! **Held state** ([`Held`]) is the server's, since the 8042 has one keyboard and one button mask: each key has the
//! set of clients holding it (a make when the first takes it, a break when the last lets go) and each client a button
//! mask, whose OR the guest sees. Beside it, what the guest was sent: the keys whose make reached the 8042 and the mask
//! of the last packet. Whatever differs between the two is owed to the guest and sent before anything else.
//!
//! **Delivery** ([`Input`]): a queue per device, drained by its own thread (`control-keyboard`, `control-mouse`) into
//! the 8042 one whole key or packet at a time through `Ps2Input::wait_keyboard` and `wait_mouse`, which wait for room
//! as the guest reads 60H. A client's `send` queues one event at a time and waits for it, so its events reach the
//! guest in order across both devices, and clients interleave per event, never inside a key or a packet. When a
//! device takes nothing for the stall time (5 s, [`STALL`]), the event in progress and every event queued on that
//! device fail with [`SendError::Stalled`] (-32003) and are discarded, and the held state stays consistent: a press
//! whose make was not delivered is undone (the guest never saw it), a release is kept and its break stays owed, sent
//! once the guest reads again (the thread retries while nothing else is queued). So no key is left down in the guest
//! that no client holds, and a client's leaving ([`Input::release`]) sends only the transitions its leaving causes.
//!
//! **Tablet.** A third thread (`control-tablet`) delivers reports through [`TabletInput::wait_report`], each a whole
//! virtio-input report ending with SYN_REPORT. Positions are latest-wins: a `pointer_position` sets the one pending
//! position and returns at once; the thread sends it when nothing older is owed, so positions never wait and never
//! stall. Buttons and the wheel follow each client's last pointer event: after a position the tablet took they go to
//! the tablet, each report carrying that client's position (ABS_X/ABS_Y first, as the click is where the client put the
//! pointer), after a `pointer_motion` to the PS/2 mouse. Held buttons are kept per device ([`Held::button`]); a
//! release lets go on both. The tablet's change counter is its incarnation: a driver restart (a new count) forgets what
//! the tablet held and was sent, and every client's route goes back to PS/2 until its next position.
use super::protocol::{Error, ErrorCode, InputEvent, KeyCode, MouseButton};
use crate::ps2::{Ps2Input, LEFT, MIDDLE, RIGHT};
use crate::virtio::TabletInput;
use crate::virtio::input::{
    ABS_MAX, ABS_X, ABS_Y, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, EV_ABS, EV_KEY, EV_REL, Event, REL_WHEEL, Report,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How long a device may take nothing before `send_input` fails with -32003.
pub const STALL: Duration = Duration::from_secs(5);
/// While the guest is owed a transition and no event waits, how long each retry waits for room.
const RETRY: Duration = Duration::from_millis(50);

/// A client of the server (its connection), for the held state.
pub type ClientId = u64;

impl KeyCode {
    /// The key's set 2 make code (E0-prefixed keys with their E0), from the set 2 column of Microsoft's "USB HID to
    /// PS/2 Scan Code Translation Table" (PrintScreen is the table's E0 7C, without the modifier-dependent codes of
    /// its Note 1).
    pub fn set2(self) -> &'static [u8] {
        use KeyCode::*;
        match self {
            KeyA => &[0x1c],
            KeyB => &[0x32],
            KeyC => &[0x21],
            KeyD => &[0x23],
            KeyE => &[0x24],
            KeyF => &[0x2b],
            KeyG => &[0x34],
            KeyH => &[0x33],
            KeyI => &[0x43],
            KeyJ => &[0x3b],
            KeyK => &[0x42],
            KeyL => &[0x4b],
            KeyM => &[0x3a],
            KeyN => &[0x31],
            KeyO => &[0x44],
            KeyP => &[0x4d],
            KeyQ => &[0x15],
            KeyR => &[0x2d],
            KeyS => &[0x1b],
            KeyT => &[0x2c],
            KeyU => &[0x3c],
            KeyV => &[0x2a],
            KeyW => &[0x1d],
            KeyX => &[0x22],
            KeyY => &[0x35],
            KeyZ => &[0x1a],
            Digit1 => &[0x16],
            Digit2 => &[0x1e],
            Digit3 => &[0x26],
            Digit4 => &[0x25],
            Digit5 => &[0x2e],
            Digit6 => &[0x36],
            Digit7 => &[0x3d],
            Digit8 => &[0x3e],
            Digit9 => &[0x46],
            Digit0 => &[0x45],
            Enter => &[0x5a],
            Escape => &[0x76],
            Backspace => &[0x66],
            Tab => &[0x0d],
            Space => &[0x29],
            Minus => &[0x4e],
            Equal => &[0x55],
            BracketLeft => &[0x54],
            BracketRight => &[0x5b],
            Backslash => &[0x5d],
            Semicolon => &[0x4c],
            Quote => &[0x52],
            Backquote => &[0x0e],
            Comma => &[0x41],
            Period => &[0x49],
            Slash => &[0x4a],
            CapsLock => &[0x58],
            ShiftLeft => &[0x12],
            ShiftRight => &[0x59],
            ControlLeft => &[0x14],
            ControlRight => &[0xe0, 0x14],
            AltLeft => &[0x11],
            AltRight => &[0xe0, 0x11],
            MetaLeft => &[0xe0, 0x1f],
            MetaRight => &[0xe0, 0x27],
            ContextMenu => &[0xe0, 0x2f],
            F1 => &[0x05],
            F2 => &[0x06],
            F3 => &[0x04],
            F4 => &[0x0c],
            F5 => &[0x03],
            F6 => &[0x0b],
            F7 => &[0x83],
            F8 => &[0x0a],
            F9 => &[0x01],
            F10 => &[0x09],
            F11 => &[0x78],
            F12 => &[0x07],
            PrintScreen => &[0xe0, 0x7c],
            ScrollLock => &[0x7e],
            Pause => &[0xe1, 0x14, 0x77, 0xe1, 0xf0, 0x14, 0xf0, 0x77],
            Insert => &[0xe0, 0x70],
            Home => &[0xe0, 0x6c],
            PageUp => &[0xe0, 0x7d],
            Delete => &[0xe0, 0x71],
            End => &[0xe0, 0x69],
            PageDown => &[0xe0, 0x7a],
            ArrowRight => &[0xe0, 0x74],
            ArrowLeft => &[0xe0, 0x6b],
            ArrowDown => &[0xe0, 0x72],
            ArrowUp => &[0xe0, 0x75],
            NumLock => &[0x77],
            NumpadDivide => &[0xe0, 0x4a],
            NumpadMultiply => &[0x7c],
            NumpadSubtract => &[0x7b],
            NumpadAdd => &[0x79],
            NumpadEnter => &[0xe0, 0x5a],
            Numpad1 => &[0x69],
            Numpad2 => &[0x72],
            Numpad3 => &[0x7a],
            Numpad4 => &[0x6b],
            Numpad5 => &[0x73],
            Numpad6 => &[0x74],
            Numpad7 => &[0x6c],
            Numpad8 => &[0x75],
            Numpad9 => &[0x7d],
            Numpad0 => &[0x70],
            NumpadDecimal => &[0x71],
            IntlBackslash => &[0x61],
            IntlRo => &[0x51],
            IntlYen => &[0x6a],
        }
    }

    /// The key's set 2 break: F0 before the make's last byte; none for `Pause`.
    pub fn set2_break(self) -> Option<Vec<u8>> {
        if self == KeyCode::Pause {
            return None;
        }
        let make = self.set2();
        let (last, prefix) = make.split_last().expect("every make has a byte");
        Some(prefix.iter().copied().chain([0xf0, *last]).collect())
    }
}

/// A pointer motion in the API's directions (dy downward) as PS/2 steps (dy upward), each axis at most 255 in
/// magnitude. Each axis is clamped on its own, so the path bends (the shorter axis is done first, the longer one goes
/// on alone) while the final position is exact. No motion is no step.
pub fn motion_steps(dx: i32, dy: i32) -> impl Iterator<Item = (i16, i16)> {
    let mut rest = (i64::from(dx), -i64::from(dy));
    std::iter::from_fn(move || {
        if rest == (0, 0) {
            return None;
        }
        let step = (rest.0.clamp(-255, 255), rest.1.clamp(-255, 255));
        rest = (rest.0 - step.0, rest.1 - step.1);
        Some((step.0 as i16, step.1 as i16))
    })
}

/// A wheel movement (dy positive downward) as PS/2 wheel bytes, each at most 127 in magnitude: the byte is the
/// scroll's dy (+1 is 01, which Linux reports as REL_WHEEL -1).
pub fn scroll_steps(dy: i32) -> impl Iterator<Item = i8> {
    let mut rest = i64::from(dy);
    std::iter::from_fn(move || {
        if rest == 0 {
            return None;
        }
        let step = rest.clamp(-127, 127);
        rest -= step;
        Some(step as i8)
    })
}

/// A button as the packet's bit.
fn bit(button: MouseButton) -> u8 {
    match button {
        MouseButton::Left => LEFT,
        MouseButton::Right => RIGHT,
        MouseButton::Middle => MIDDLE,
    }
}

/// Which device's button mask: the PS/2 mouse's or the tablet's.
const PS2: usize = 0;
const TABLET: usize = 1;

/// The server-wide held state: what the clients hold, and what the guest was sent (see the module documentation).
#[derive(Default)]
pub struct Held {
    /// The clients holding each key down (`Pause` never: it has no break).
    keys: BTreeMap<KeyCode, BTreeSet<ClientId>>,
    /// The keys whose make reached the 8042 and whose break has not.
    guest_keys: BTreeSet<KeyCode>,
    /// Each client's buttons, per pointing device (`PS2`, `TABLET`): a press holds a button on the device it went to;
    /// a release lets it go on both.
    buttons: BTreeMap<ClientId, [u8; 2]>,
    /// Per pointing device, the buttons of the last packet or report sent.
    guest_buttons: [u8; 2],
}

impl Held {
    /// A client's press or release of a key: whether what it holds changed (a second press, or a release of a key it
    /// does not hold, changes nothing).
    pub fn key(&mut self, client: ClientId, code: KeyCode, pressed: bool) -> bool {
        if code == KeyCode::Pause {
            return false;
        }
        let holders = self.keys.entry(code).or_default();
        let changed = if pressed { holders.insert(client) } else { holders.remove(&client) };
        if holders.is_empty() {
            self.keys.remove(&code);
        }
        changed
    }
    /// A client's press (on pointing device `device`) or release (on both) of a button: whether its masks changed.
    pub fn button(&mut self, client: ClientId, device: usize, button: MouseButton, pressed: bool) -> bool {
        let masks = self.buttons.entry(client).or_default();
        let old = *masks;
        if pressed {
            masks[device] |= bit(button);
        } else {
            masks[PS2] &= !bit(button);
            masks[TABLET] &= !bit(button);
        }
        let changed = *masks != old;
        if *masks == [0, 0] {
            self.buttons.remove(&client);
        }
        changed
    }
    /// A press of `button` on `device` that did not reach the guest is undone there only (the client may hold the
    /// same button on the other device).
    pub fn undo_press(&mut self, client: ClientId, device: usize, button: MouseButton) {
        if let Some(masks) = self.buttons.get_mut(&client) {
            masks[device] &= !bit(button);
            if *masks == [0, 0] {
                self.buttons.remove(&client);
            }
        }
    }
    /// A client leaves: it holds no key.
    pub fn release_keys(&mut self, client: ClientId) {
        self.keys.retain(|_, holders| {
            holders.remove(&client);
            !holders.is_empty()
        });
    }
    /// A client leaves: it holds no button on `device`.
    pub fn release_buttons(&mut self, client: ClientId, device: usize) {
        if let Some(masks) = self.buttons.get_mut(&client) {
            masks[device] = 0;
            if *masks == [0, 0] {
                self.buttons.remove(&client);
            }
        }
    }
    /// The tablet's driver restarted: nothing is held on it, and it was sent nothing.
    fn forget_tablet(&mut self) {
        self.buttons.retain(|_, masks| {
            masks[TABLET] = 0;
            masks[PS2] != 0
        });
        self.guest_buttons[TABLET] = 0;
    }
    /// The next key transition the guest is owed: a break for a key it has down that nobody holds, or a make for a key
    /// held that it does not have down (true), in key code order.
    pub fn owed_key(&self) -> Option<(KeyCode, bool)> {
        let brk = self.guest_keys.iter().find(|k| !self.keys.contains_key(k)).map(|&k| (k, false));
        brk.or_else(|| self.keys.keys().find(|k| !self.guest_keys.contains(k)).map(|&k| (k, true)))
    }
    /// A key transition reached the 8042.
    pub fn key_sent(&mut self, code: KeyCode, down: bool) {
        if down {
            self.guest_keys.insert(code);
        } else {
            self.guest_keys.remove(&code);
        }
    }
    /// The buttons `device` should report: every client's on it, ORed.
    pub fn mask(&self, device: usize) -> u8 {
        self.buttons.values().fold(0, |m, b| m | b[device])
    }
    /// The mask `device` is owed, if its last packet's differs.
    pub fn owed_buttons(&self, device: usize) -> Option<u8> {
        Some(self.mask(device)).filter(|&m| m != self.guest_buttons[device])
    }
    /// A packet or report with `mask` reached `device`.
    pub fn buttons_sent(&mut self, device: usize, mask: u8) {
        self.guest_buttons[device] = mask;
    }
}

/// Why `Input::send` did not deliver everything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendError {
    /// The device took nothing for the stall time (-32003): this event and the rest were discarded.
    Stalled,
    /// The run is stopping (-32002).
    Stopping,
    /// The device the event goes to is absent, or (the tablet) its driver is not running (-32001 naming it).
    NoDevice(&'static str),
}

impl From<SendError> for Error {
    fn from(e: SendError) -> Error {
        match e {
            SendError::Stalled => Error::new(ErrorCode::InputStalled),
            SendError::Stopping => Error::new(ErrorCode::Stopping),
            SendError::NoDevice(device) => Error::no_device(device),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Device {
    Keyboard = 0,
    Mouse = 1,
    Tablet = 2,
}

/// A tablet position in device units (0..=[`ABS_MAX`]), and the order it was accepted in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Position {
    x: i32,
    y: i32,
    seq: u64,
}

/// A fraction of the picture (0 to 1) in device units: `min(floor(f * 32768), 32767)`.
pub fn tablet_units(f: f64) -> i32 {
    ((f * f64::from(ABS_MAX + 1)).floor() as i64).clamp(0, i64::from(ABS_MAX)) as i32
}

/// A position in device units; (0, 0) becomes (1, 0), 1/32768 of the width (the same pixel on any screen narrower
/// than 32768 pixels), because Windows' vioinput ignored a report at exactly (0, 0) (Windows proof, December 18, 2026).
pub fn tablet_position(x: f64, y: f64) -> (i32, i32) {
    match (tablet_units(x), tablet_units(y)) {
        (0, 0) => (1, 0),
        units => units,
    }
}

enum Work {
    Event(InputEvent),
    /// The client left.
    Release,
}

struct Job {
    /// Where the result goes; none for a release, which nobody waits for.
    ticket: Option<u64>,
    client: ClientId,
    work: Work,
    /// A tablet job: the client's last accepted position when it was queued, which its report carries.
    at: Option<Position>,
    /// A tablet job: the incarnation it was queued in; a report for it to a later one is refused (`Report::Gone`), so
    /// a job never carries its position into a new incarnation.
    incarnation: Option<u64>,
}

#[derive(Default)]
struct State {
    held: Held,
    queues: [VecDeque<Job>; 3],
    /// Results of finished events, by ticket.
    done: HashMap<u64, Result<(), SendError>>,
    next: u64,
    /// The tablet incarnation (`TabletInput::changes`) the tablet state below belongs to.
    incarnation: u64,
    /// Each client's last position the tablet took: a client with one is routed to the tablet (`button`, `scroll`).
    positions: HashMap<ClientId, Position>,
    /// The newest position not yet reported (latest wins).
    pending: Option<Position>,
    /// The last position a report carried (for transitions owed with no client's position).
    reported: Option<Position>,
    next_seq: u64,
}

impl State {
    /// A new tablet incarnation (a start or reset since the last look): every route goes back to PS/2, the pending
    /// and last positions are dropped, and nothing is held on the tablet or was sent to it.
    fn follow(&mut self, tablet: &TabletInput) {
        let now = tablet.changes();
        if now != self.incarnation {
            self.incarnation = now;
            self.positions.clear();
            self.pending = None;
            self.reported = None;
            self.held.forget_tablet();
        }
    }
    /// A report carrying `at` was taken: it is the tablet's last position, and supersedes an older pending one.
    fn reported(&mut self, at: Option<Position>) {
        if let Some(at) = at {
            self.reported = Some(at);
            if self.pending.is_some_and(|p| p.seq <= at.seq) {
                self.pending = None;
            }
        }
    }
}

/// When the item being delivered must be in the device, and how far each delivered item moves that: the stall time
/// for a job, [`RETRY`] while the thread only retries what the guest is owed (so a job queued meanwhile waits at most
/// that long before its own stall time starts).
struct Deadline {
    at: Instant,
    step: Duration,
}

impl Deadline {
    fn new(step: Duration) -> Self {
        Deadline { at: Instant::now() + step, step }
    }
}

struct Inner {
    ps2: Option<Ps2Input>,
    tablet: Option<TabletInput>,
    stall: Duration,
    /// Set (under `state`'s lock) once the delivery stops.
    stop: AtomicBool,
    state: Mutex<State>,
    /// Notified when a job is queued, an event finishes, a position is accepted or the delivery stops.
    changed: Condvar,
}

/// The server's input delivery into the 8042 and the tablet (see the module documentation): one per server, shared by
/// its clients. Dropping it stops it.
pub struct Input {
    inner: Arc<Inner>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl Input {
    /// Starts the delivery threads of the devices present: the keyboard's and the mouse's with `ps2`, the tablet's with
    /// `tablet`; `stall` is how long a device may take nothing before events fail ([`STALL`] in the server; shorter in
    /// tests). If a thread cannot be started, those already started are stopped and the error returned.
    pub fn start(ps2: Option<Ps2Input>, tablet: Option<TabletInput>, stall: Duration) -> std::io::Result<Input> {
        let mut devices = Vec::new();
        if ps2.is_some() {
            devices.extend([(Device::Keyboard, "control-keyboard"), (Device::Mouse, "control-mouse")]);
        }
        if tablet.is_some() {
            devices.push((Device::Tablet, "control-tablet"));
        }
        let state = State { incarnation: tablet.as_ref().map_or(0, TabletInput::changes), ..State::default() };
        let inner = Arc::new(Inner {
            ps2,
            tablet,
            stall,
            stop: AtomicBool::new(false),
            state: Mutex::new(state),
            changed: Condvar::new(),
        });
        let input = Input { inner: inner.clone(), threads: Mutex::new(Vec::new()) };
        for (device, name) in devices {
            let inner = inner.clone();
            // On an error `input` is dropped, which stops and joins the threads already started.
            let thread = std::thread::Builder::new().name(name.into()).spawn(move || inner.run(device))?;
            input.threads.lock().unwrap_or_else(|e| e.into_inner()).push(thread);
        }
        Ok(input)
    }

    /// The tablet's host input, with a tablet.
    pub fn tablet(&self) -> Option<&TabletInput> {
        self.inner.tablet.as_ref()
    }

    /// Delivers `client`'s events in order, each once the previous one is wholly in its device, and returns once the
    /// last is: the calling (client) thread waits, never a vCPU. A `pointer_position` only replaces the tablet's
    /// pending position (it never waits). On an error the events not yet delivered are discarded.
    pub fn send(&self, client: ClientId, events: &[InputEvent]) -> Result<(), SendError> {
        let inner = &*self.inner;
        // Keys and relative motion need the 8042: refused before anything is applied.
        if inner.ps2.is_none() && events.iter().any(|e| matches!(e, InputEvent::Key { .. } | InputEvent::PointerMotion { .. })) {
            return Err(SendError::NoDevice("ps2"));
        }
        for &event in events {
            let mut st = inner.lock();
            if inner.stop.load(SeqCst) {
                return Err(SendError::Stopping);
            }
            if let Some(tablet) = &inner.tablet {
                st.follow(tablet);
            }
            let device = match event {
                InputEvent::Key { .. } => Device::Keyboard,
                InputEvent::PointerMotion { .. } => {
                    st.positions.remove(&client);
                    Device::Mouse
                }
                InputEvent::PointerPosition { x, y } => {
                    let tablet = inner.tablet.as_ref().filter(|t| t.is_live());
                    // Live at the incarnation `follow` saw (a start or reset since makes the next look drop it).
                    if tablet.is_none_or(|t| t.changes() != st.incarnation) {
                        st.positions.remove(&client);
                        return Err(SendError::NoDevice("tablet"));
                    }
                    st.next_seq += 1;
                    let (x, y) = tablet_position(x, y);
                    let at = Position { x, y, seq: st.next_seq };
                    st.positions.insert(client, at);
                    st.pending = Some(at);
                    inner.changed.notify_all();
                    continue;
                }
                InputEvent::Button { .. } | InputEvent::Scroll { .. } => {
                    if st.positions.contains_key(&client) { Device::Tablet } else { Device::Mouse }
                }
            };
            if device == Device::Mouse && inner.ps2.is_none() {
                return Err(SendError::NoDevice("ps2"));
            }
            let ticket = st.next;
            st.next += 1;
            let at = (device == Device::Tablet).then(|| st.positions.get(&client).copied()).flatten();
            let incarnation = (device == Device::Tablet).then_some(st.incarnation);
            st.queues[device as usize].push_back(Job { ticket: Some(ticket), client, work: Work::Event(event), at, incarnation });
            inner.changed.notify_all();
            loop {
                if let Some(result) = st.done.remove(&ticket) {
                    result?;
                    break;
                }
                st = inner.changed.wait(st).unwrap_or_else(|e| e.into_inner());
            }
        }
        Ok(())
    }

    /// `client` left: the keys and buttons it held are let go, and the guest is sent the breaks and the button masks
    /// its leaving causes (after any event of its still queued). Returns at once.
    pub fn release(&self, client: ClientId) {
        let inner = &*self.inner;
        let mut st = inner.lock();
        if inner.stop.load(SeqCst) {
            return;
        }
        st.positions.remove(&client);
        for device in inner.devices() {
            st.queues[device as usize].push_back(Job { ticket: None, client, work: Work::Release, at: None, incarnation: None });
        }
        inner.changed.notify_all();
    }

    /// Stops the delivery: events in progress or queued fail with [`SendError::Stopping`], later ones too; the
    /// threads are joined.
    pub fn stop(&self) {
        {
            let _st = self.inner.lock();
            self.inner.stop.store(true, SeqCst);
            self.inner.changed.notify_all();
        }
        if let Some(ps2) = &self.inner.ps2 {
            ps2.wake();
        }
        if let Some(tablet) = &self.inner.tablet {
            tablet.wake();
        }
        let threads = std::mem::take(&mut *self.threads.lock().unwrap_or_else(|e| e.into_inner()));
        for t in threads {
            let _ = t.join();
        }
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn devices(&self) -> Vec<Device> {
        let mut d = Vec::new();
        if self.ps2.is_some() {
            d.extend([Device::Keyboard, Device::Mouse]);
        }
        if self.tablet.is_some() {
            d.push(Device::Tablet);
        }
        d
    }

    fn ps2(&self) -> &Ps2Input {
        self.ps2.as_ref().expect("a PS/2 thread runs only with the 8042")
    }

    fn tablet(&self) -> &TabletInput {
        self.tablet.as_ref().expect("the tablet thread runs only with the tablet")
    }

    /// A device's thread: takes its queue's jobs in order; while none waits and the guest is owed a transition,
    /// retries it; the tablet's also reports the pending position whenever the device has room.
    fn run(&self, device: Device) {
        let mut st = self.lock();
        loop {
            if self.stop.load(SeqCst) {
                let queue = std::mem::take(&mut st.queues[device as usize]);
                for t in queue.into_iter().filter_map(|j| j.ticket) {
                    st.done.insert(t, Err(SendError::Stopping));
                }
                self.changed.notify_all();
                return;
            }
            if device == Device::Tablet {
                st.follow(self.tablet());
            }
            if let Some(job) = st.queues[device as usize].pop_front() {
                drop(st);
                let result = self.process(device, &job);
                st = self.lock();
                if let Some(t) = job.ticket {
                    st.done.insert(t, result);
                }
                if let Err(e @ (SendError::Stalled | SendError::NoDevice(_))) = result {
                    // The device took nothing for the stall time (or went away): every event waiting on it fails too;
                    // a leaving client still lets go (its transitions stay owed).
                    let queue = std::mem::take(&mut st.queues[device as usize]);
                    for j in queue {
                        match (j.ticket, j.work) {
                            (Some(t), _) => {
                                st.done.insert(t, Err(e));
                            }
                            (None, _) => Self::let_go(&mut st, device, j.client),
                        }
                    }
                }
                self.changed.notify_all();
                continue;
            }
            if Self::owed(&st, device) {
                drop(st);
                let _ = self.settle(device, &mut Deadline::new(RETRY), (None, None));
                st = self.lock();
                continue;
            }
            if device == Device::Tablet {
                if let Some(at) = st.pending {
                    let incarnation = st.incarnation;
                    drop(st);
                    let report = [abs(ABS_X, at.x), abs(ABS_Y, at.y), Event::SYN];
                    let r = self.tablet().wait_report(incarnation, &report, Instant::now() + RETRY, &self.stop);
                    st = self.lock();
                    match r {
                        Report::Taken => st.reported(Some(at)),
                        // Dropped with its incarnation (`follow` clears the rest).
                        Report::Gone => st.pending = st.pending.filter(|p| p.seq != at.seq),
                        Report::Full => {}
                    }
                    continue;
                }
            }
            st = self.changed.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn let_go(st: &mut State, device: Device, client: ClientId) {
        match device {
            Device::Keyboard => st.held.release_keys(client),
            Device::Mouse => st.held.release_buttons(client, PS2),
            Device::Tablet => st.held.release_buttons(client, TABLET),
        }
    }

    fn owed(st: &State, device: Device) -> bool {
        match device {
            Device::Keyboard => st.held.owed_key().is_some(),
            Device::Mouse => st.held.owed_buttons(PS2).is_some(),
            Device::Tablet => st.held.owed_buttons(TABLET).is_some(),
        }
    }

    /// One job: first what the guest is owed, then the job's own bytes or report. Each item delivered moves the
    /// deadline to the stall time from then.
    fn process(&self, device: Device, job: &Job) -> Result<(), SendError> {
        let deadline = &mut Deadline::new(self.stall);
        let job_at = (job.at, job.incarnation);
        self.settle(device, deadline, job_at)?;
        let pointer = if device == Device::Tablet { TABLET } else { PS2 };
        match job.work {
            Work::Release => {
                Self::let_go(&mut self.lock(), device, job.client);
                self.settle(device, deadline, job_at)
            }
            Work::Event(InputEvent::Key { code: KeyCode::Pause, pressed }) => match pressed {
                true => self.keyboard(KeyCode::Pause.set2(), deadline),
                false => Ok(()),
            },
            Work::Event(InputEvent::Key { code, pressed }) => {
                let changed = self.lock().held.key(job.client, code, pressed);
                let result = self.settle(device, deadline, (None, None));
                if result.is_err() && pressed && changed {
                    // The make did not reach the guest: the press is discarded.
                    self.lock().held.key(job.client, code, false);
                }
                result
            }
            Work::Event(InputEvent::Button { button, pressed }) => {
                let changed = self.lock().held.button(job.client, pointer, button, pressed);
                let result = self.settle(device, deadline, job_at);
                if result.is_err() && pressed && changed {
                    self.lock().held.undo_press(job.client, pointer, button);
                }
                result
            }
            Work::Event(InputEvent::PointerMotion { dx, dy }) => {
                let mask = self.lock().held.guest_buttons[PS2];
                motion_steps(dx, dy).try_for_each(|(x, y)| self.mouse(x, y, 0, mask, deadline))
            }
            Work::Event(InputEvent::Scroll { dy }) if device == Device::Tablet => {
                // REL_WHEEL is positive up; the API's dy positive down.
                self.report(&[Event { kind: EV_REL, code: REL_WHEEL, value: dy.saturating_neg() }], job_at, None, deadline)
            }
            Work::Event(InputEvent::Scroll { dy }) => {
                let mask = self.lock().held.guest_buttons[PS2];
                scroll_steps(dy).try_for_each(|z| self.mouse(0, 0, z, mask, deadline))
            }
            Work::Event(InputEvent::PointerPosition { .. }) => unreachable!("a position is never a job"),
        }
    }

    /// Sends the guest every transition it is owed on `device`; a tablet report carries `at`'s position (the job's) or
    /// else the tablet's last reported one, for `at`'s incarnation (the job's) or else the current one.
    fn settle(&self, device: Device, deadline: &mut Deadline, at: (Option<Position>, Option<u64>)) -> Result<(), SendError> {
        loop {
            match device {
                Device::Keyboard => {
                    let Some((code, down)) = self.lock().held.owed_key() else { return Ok(()) };
                    match down {
                        true => self.keyboard(code.set2(), deadline)?,
                        false => self.keyboard(&code.set2_break().expect("a held key has a break"), deadline)?,
                    }
                    self.lock().held.key_sent(code, down);
                }
                Device::Mouse => {
                    let Some(mask) = self.lock().held.owed_buttons(PS2) else { return Ok(()) };
                    self.mouse(0, 0, 0, mask, deadline)?;
                    self.lock().held.buttons_sent(PS2, mask);
                }
                Device::Tablet => {
                    let (sent, mask) = {
                        let st = self.lock();
                        let Some(mask) = st.held.owed_buttons(TABLET) else { return Ok(()) };
                        (st.held.guest_buttons[TABLET], mask)
                    };
                    let keys: Vec<Event> = [(LEFT, BTN_LEFT), (RIGHT, BTN_RIGHT), (MIDDLE, BTN_MIDDLE)]
                        .into_iter()
                        .filter(|&(b, _)| (sent ^ mask) & b != 0)
                        .map(|(b, code)| Event { kind: EV_KEY, code, value: i32::from(mask & b != 0) })
                        .collect();
                    self.report(&keys, at, Some(mask), deadline)?;
                }
            }
        }
    }

    /// One tablet report: ABS_X and ABS_Y of `at` (else of the last report), `events`, SYN_REPORT, whole or not at
    /// all, waiting for room until the deadline. Taken, it records `mask` as the tablet's buttons (when given) and the
    /// position as the last reported.
    fn report(
        &self,
        events: &[Event],
        (at, job): (Option<Position>, Option<u64>),
        mask: Option<u8>,
        deadline: &mut Deadline,
    ) -> Result<(), SendError> {
        let (incarnation, at) = {
            let st = self.lock();
            (job.unwrap_or(st.incarnation), at.or(st.reported))
        };
        let mut report: Vec<Event> = at.map(|p| [abs(ABS_X, p.x), abs(ABS_Y, p.y)]).into_iter().flatten().collect();
        report.extend_from_slice(events);
        report.push(Event::SYN);
        match self.tablet().wait_report(incarnation, &report, deadline.at, &self.stop) {
            Report::Taken => {
                deadline.at = Instant::now() + deadline.step;
                let mut st = self.lock();
                if let Some(mask) = mask {
                    st.held.buttons_sent(TABLET, mask);
                }
                st.reported(at);
                Ok(())
            }
            Report::Gone => {
                // A new incarnation: nothing is owed to it (`follow`).
                self.lock().follow(self.tablet());
                Err(SendError::NoDevice("tablet"))
            }
            Report::Full if self.stop.load(SeqCst) => Err(SendError::Stopping),
            Report::Full => Err(SendError::Stalled),
        }
    }

    fn outcome(&self, delivered: bool, deadline: &mut Deadline) -> Result<(), SendError> {
        if delivered {
            deadline.at = Instant::now() + deadline.step;
            Ok(())
        } else if self.stop.load(SeqCst) {
            Err(SendError::Stopping)
        } else {
            Err(SendError::Stalled)
        }
    }

    fn keyboard(&self, set2: &[u8], deadline: &mut Deadline) -> Result<(), SendError> {
        let delivered = self.ps2().wait_keyboard(set2, deadline.at, &self.stop);
        self.outcome(delivered, deadline)
    }

    fn mouse(&self, dx: i16, dy: i16, dz: i8, mask: u8, deadline: &mut Deadline) -> Result<(), SendError> {
        let delivered = self.ps2().wait_mouse(dx, dy, dz, mask, deadline.at, &self.stop);
        self.outcome(delivered, deadline)
    }
}

fn abs(code: u16, value: i32) -> Event {
    Event { kind: EV_ABS, code, value }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ps2::testing::{board, Board};
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    use std::time::Instant;

    const A: ClientId = 1;
    const B: ClientId = 2;

    fn key(code: KeyCode, pressed: bool) -> InputEvent {
        InputEvent::Key { code, pressed }
    }
    fn button(button: MouseButton, pressed: bool) -> InputEvent {
        InputEvent::Button { button, pressed }
    }
    fn motion(dx: i32, dy: i32) -> InputEvent {
        InputEvent::PointerMotion { dx, dy }
    }

    /// A test 8042 with XLAT off (the set 2 bytes as sent) and the mouse reporting, and the delivery started on it.
    fn setup(stall: Duration) -> (Board, Input) {
        let b = board();
        b.command_with(0x60, 0x07);
        assert_eq!(b.mouse(&[0xf4]), [0xfa]);
        let input = Input::start(Some(b.input.clone()), None, stall).unwrap();
        (b, input)
    }

    /// Reads the 8042 until `kbd` keyboard and `mouse` mouse bytes arrived (2 s at most), then 20 ms more for any
    /// further byte: (keyboard, mouse).
    fn collect(b: &Board, kbd: usize, mouse: usize) -> (Vec<u8>, Vec<u8>) {
        let (mut k, mut m) = (Vec::new(), Vec::new());
        let end = Instant::now() + Duration::from_secs(2);
        let mut quiet = None;
        loop {
            match b.read() {
                Some((byte, true)) => m.push(byte),
                Some((byte, false)) => k.push(byte),
                None => {
                    if k.len() >= kbd && m.len() >= mouse {
                        let q = *quiet.get_or_insert_with(|| Instant::now() + Duration::from_millis(20));
                        if Instant::now() >= q {
                            return (k, m);
                        }
                    } else if Instant::now() >= end {
                        panic!("timed out: keyboard {k:x?}, mouse {m:x?}");
                    }
                    std::thread::sleep(Duration::from_micros(200));
                }
            }
        }
    }

    /// Microsoft's "USB HID to PS/2 Scan Code Translation Table" (revised 4/2/2004), the set 2 make and break columns,
    /// transcribed by hand for each key's W3C code name (the table's key name in the comment where they differ).
    /// PrintScreen is the table's E0 7C (Note 1: the keyboard may add codes depending on modifiers; natemu sends none).
    const MICROSOFT_SET2: &[(&str, &str, &str)] = &[
        ("KeyA", "1C", "F0 1C"), ("KeyB", "32", "F0 32"), ("KeyC", "21", "F0 21"), ("KeyD", "23", "F0 23"),
        ("KeyE", "24", "F0 24"), ("KeyF", "2B", "F0 2B"), ("KeyG", "34", "F0 34"), ("KeyH", "33", "F0 33"),
        ("KeyI", "43", "F0 43"), ("KeyJ", "3B", "F0 3B"), ("KeyK", "42", "F0 42"), ("KeyL", "4B", "F0 4B"),
        ("KeyM", "3A", "F0 3A"), ("KeyN", "31", "F0 31"), ("KeyO", "44", "F0 44"), ("KeyP", "4D", "F0 4D"),
        ("KeyQ", "15", "F0 15"), ("KeyR", "2D", "F0 2D"), ("KeyS", "1B", "F0 1B"), ("KeyT", "2C", "F0 2C"),
        ("KeyU", "3C", "F0 3C"), ("KeyV", "2A", "F0 2A"), ("KeyW", "1D", "F0 1D"), ("KeyX", "22", "F0 22"),
        ("KeyY", "35", "F0 35"), ("KeyZ", "1A", "F0 1A"),
        ("Digit1", "16", "F0 16"), ("Digit2", "1E", "F0 1E"), ("Digit3", "26", "F0 26"), ("Digit4", "25", "F0 25"),
        ("Digit5", "2E", "F0 2E"), ("Digit6", "36", "F0 36"), ("Digit7", "3D", "F0 3D"), ("Digit8", "3E", "F0 3E"),
        ("Digit9", "46", "F0 46"), ("Digit0", "45", "F0 45"),
        ("Enter", "5A", "F0 5A"),        // Return
        ("Escape", "76", "F0 76"),
        ("Backspace", "66", "F0 66"),
        ("Tab", "0D", "F0 0D"),
        ("Space", "29", "F0 29"),
        ("Minus", "4E", "F0 4E"),        // -_
        ("Equal", "55", "F0 55"),        // =+
        ("BracketLeft", "54", "F0 54"),  // [{
        ("BracketRight", "5B", "F0 5B"), // ]}
        ("Backslash", "5D", "F0 5D"),    // \| (and Europe 1)
        ("Semicolon", "4C", "F0 4C"),    // ;:
        ("Quote", "52", "F0 52"),        // '"
        ("Backquote", "0E", "F0 0E"),    // `~
        ("Comma", "41", "F0 41"),        // ,<
        ("Period", "49", "F0 49"),       // .>
        ("Slash", "4A", "F0 4A"),        // /?
        ("CapsLock", "58", "F0 58"),
        ("ShiftLeft", "12", "F0 12"),
        ("ShiftRight", "59", "F0 59"),
        ("ControlLeft", "14", "F0 14"),
        ("ControlRight", "E0 14", "E0 F0 14"),
        ("AltLeft", "11", "F0 11"),
        ("AltRight", "E0 11", "E0 F0 11"),
        ("MetaLeft", "E0 1F", "E0 F0 1F"),  // Left GUI
        ("MetaRight", "E0 27", "E0 F0 27"), // Right GUI
        ("ContextMenu", "E0 2F", "E0 F0 2F"), // App
        ("F1", "05", "F0 05"), ("F2", "06", "F0 06"), ("F3", "04", "F0 04"), ("F4", "0C", "F0 0C"),
        ("F5", "03", "F0 03"), ("F6", "0B", "F0 0B"), ("F7", "83", "F0 83"), ("F8", "0A", "F0 0A"),
        ("F9", "01", "F0 01"), ("F10", "09", "F0 09"), ("F11", "78", "F0 78"), ("F12", "07", "F0 07"),
        ("PrintScreen", "E0 7C", "E0 F0 7C"),
        ("ScrollLock", "7E", "F0 7E"),
        ("Pause", "E1 14 77 E1 F0 14 F0 77", ""), // break: None
        ("Insert", "E0 70", "E0 F0 70"),
        ("Home", "E0 6C", "E0 F0 6C"),
        ("PageUp", "E0 7D", "E0 F0 7D"),
        ("Delete", "E0 71", "E0 F0 71"),
        ("End", "E0 69", "E0 F0 69"),
        ("PageDown", "E0 7A", "E0 F0 7A"),
        ("ArrowRight", "E0 74", "E0 F0 74"),
        ("ArrowLeft", "E0 6B", "E0 F0 6B"),
        ("ArrowDown", "E0 72", "E0 F0 72"),
        ("ArrowUp", "E0 75", "E0 F0 75"),
        ("NumLock", "77", "F0 77"),
        ("NumpadDivide", "E0 4A", "E0 F0 4A"),
        ("NumpadMultiply", "7C", "F0 7C"),
        ("NumpadSubtract", "7B", "F0 7B"),
        ("NumpadAdd", "79", "F0 79"),
        ("NumpadEnter", "E0 5A", "E0 F0 5A"),
        ("Numpad1", "69", "F0 69"), ("Numpad2", "72", "F0 72"), ("Numpad3", "7A", "F0 7A"),
        ("Numpad4", "6B", "F0 6B"), ("Numpad5", "73", "F0 73"), ("Numpad6", "74", "F0 74"),
        ("Numpad7", "6C", "F0 6C"), ("Numpad8", "75", "F0 75"), ("Numpad9", "7D", "F0 7D"),
        ("Numpad0", "70", "F0 70"),
        ("NumpadDecimal", "71", "F0 71"),
        ("IntlBackslash", "61", "F0 61"), // Europe 2
        ("IntlRo", "51", "F0 51"),        // Keyboard Int'l 1 (Ro)
        ("IntlYen", "6A", "F0 6A"),       // Keyboard Int'l 3 (Yen)
    ];

    fn hex(s: &str) -> Vec<u8> {
        s.split_whitespace().map(|b| u8::from_str_radix(b, 16).unwrap()).collect()
    }

    /// Every key code has a set 2 make code and break, and they are Microsoft's table's (transcribed above as data);
    /// every name in the table is a key code's wire name.
    #[test]
    fn every_keycode_has_a_set2_code() {
        assert_eq!(KeyCode::ALL.len(), MICROSOFT_SET2.len());
        assert!(KeyCode::ALL.len() >= 104 + 3, "the 104-key US layout and the Intl keys");
        for &(name, make, brk) in MICROSOFT_SET2 {
            let code: KeyCode = serde_json::from_value(serde_json::json!(name)).unwrap();
            assert_eq!(serde_json::to_value(code).unwrap(), name);
            assert_eq!(code.set2(), hex(make), "{name}'s make");
            let expected = (!brk.is_empty()).then(|| hex(brk));
            assert_eq!(code.set2_break(), expected, "{name}'s break");
        }
    }

    /// A break is F0 before the make's last byte, the E0 prefix kept: A's F0 1C, the up arrow's E0 F0 75.
    #[test]
    fn break_inserts_f0_before_last_byte() {
        assert_eq!(KeyCode::KeyA.set2_break().unwrap(), [0xf0, 0x1c]);
        assert_eq!(KeyCode::ArrowUp.set2_break().unwrap(), [0xe0, 0xf0, 0x75]);
        assert_eq!(KeyCode::PrintScreen.set2_break().unwrap(), [0xe0, 0xf0, 0x7c]);
        for &code in KeyCode::ALL.iter().filter(|&&c| c != KeyCode::Pause) {
            let make = code.set2();
            let mut expected = make[..make.len() - 1].to_vec();
            expected.extend([0xf0, make[make.len() - 1]]);
            assert_eq!(code.set2_break().unwrap(), expected, "{code:?}");
        }
    }

    /// Pause has no break: a press sends its 8-byte make every time, a release nothing.
    #[test]
    fn pause_has_no_break() {
        assert_eq!(KeyCode::Pause.set2_break(), None);
        let (b, input) = setup(STALL);
        let make = [0xe1, 0x14, 0x77, 0xe1, 0xf0, 0x14, 0xf0, 0x77];
        input.send(A, &[key(KeyCode::Pause, true), key(KeyCode::Pause, false)]).unwrap();
        assert_eq!(collect(&b, 8, 0), (make.to_vec(), vec![]));
        input.send(A, &[key(KeyCode::Pause, true)]).unwrap();
        input.release(A);
        assert_eq!(collect(&b, 8, 0), (make.to_vec(), vec![]), "no break on release either");
    }

    /// A motion beyond the 9-bit range becomes packets of at most 255 per axis (the mouse would clamp a bigger delta
    /// to 255 with the overflow bit), all of it delivered and no overflow bit set.
    #[test]
    fn motion_splits_into_nine_bit_packets() {
        let steps: Vec<_> = motion_steps(1000, 600).collect();
        assert_eq!(steps, [(255, -255), (255, -255), (255, -90), (235, 0)]);
        assert_eq!(motion_steps(-256, 0).collect::<Vec<_>>(), [(-255, 0), (-1, 0)]);
        assert_eq!(motion_steps(0, 0).count(), 0);
        let (b, input) = setup(STALL);
        input.send(A, &[motion(1000, -600)]).unwrap();
        let (k, m) = collect(&b, 0, 12);
        assert!(k.is_empty());
        assert_eq!(m, [0x08, 255, 255, 0x08, 255, 255, 0x08, 255, 90, 0x08, 235, 0]);
        input.send(A, &[motion(-1000, 0)]).unwrap();
        let (_, m) = collect(&b, 0, 12);
        // -255 is 0x101 in 9 bits: the X sign bit and 01; the rest -235 (0x115).
        assert_eq!(m, [0x18, 1, 0, 0x18, 1, 0, 0x18, 1, 0, 0x18, 0x15, 0]);
    }

    /// The API's dy is positive downward, PS/2's upward: dy 3 is a packet with -3 (Y sign bit, FD).
    #[test]
    fn dy_is_negated_for_ps2() {
        assert_eq!(motion_steps(0, 3).collect::<Vec<_>>(), [(0, -3)]);
        let (b, input) = setup(STALL);
        input.send(A, &[motion(0, 3)]).unwrap();
        assert_eq!(collect(&b, 0, 3).1, [0x08 | 0x20, 0, 0xfd]);
        input.send(A, &[motion(2, -3)]).unwrap();
        assert_eq!(collect(&b, 0, 3).1, [0x08, 2, 3]);
    }

    /// The wheel needs IntelliMouse mode: before the 200-100-80 sample-rate sequence a scroll sends nothing and packets
    /// have three bytes; after it a scroll's dy is the fourth byte as a signed byte (+1 is 01: Linux reports REL_WHEEL
    /// -1, content moving up), split into steps of at most 127.
    #[test]
    fn scroll_needs_intellimouse() {
        assert_eq!(scroll_steps(300).collect::<Vec<_>>(), [127, 127, 46]);
        assert_eq!(scroll_steps(-2).collect::<Vec<_>>(), [-2]);
        let (b, input) = setup(STALL);
        input.send(A, &[InputEvent::Scroll { dy: 1 }, motion(1, 0)]).unwrap();
        assert_eq!(collect(&b, 0, 3).1, [0x08, 1, 0], "the wheel dropped, three bytes");
        assert_eq!(b.mouse(&[0xf3, 200, 0xf3, 100, 0xf3, 80, 0xf4]), [0xfa; 7]);
        input.send(A, &[InputEvent::Scroll { dy: 1 }, InputEvent::Scroll { dy: -2 }, motion(1, 0)]).unwrap();
        assert_eq!(collect(&b, 0, 12).1, [0x08, 0, 0, 1, 0x08, 0, 0, 0xfe, 0x08, 1, 0, 0]);
        input.send(A, &[InputEvent::Scroll { dy: 300 }]).unwrap();
        assert_eq!(collect(&b, 0, 12).1, [0x08, 0, 0, 127, 0x08, 0, 0, 127, 0x08, 0, 0, 46]);
    }

    /// The held state is the server's, over all clients: A holds the left button and B moves the pointer, the button
    /// stays down; A holds KeyA, B presses and releases it, nothing is sent; A leaves, one break. B's leaving sends
    /// nothing for what B no longer holds; A's leaving lifts the button.
    #[test]
    fn held_state_is_server_wide() {
        let (b, input) = setup(STALL);
        input.send(A, &[button(MouseButton::Left, true)]).unwrap();
        input.send(B, &[motion(5, 0)]).unwrap();
        assert_eq!(collect(&b, 0, 6).1, [0x09, 0, 0, 0x09, 5, 0], "the button stays down under B's motion");
        input.send(A, &[key(KeyCode::KeyA, true)]).unwrap();
        assert_eq!(collect(&b, 1, 0).0, [0x1c]);
        input.send(B, &[key(KeyCode::KeyA, true), key(KeyCode::KeyA, false)]).unwrap();
        assert_eq!(collect(&b, 0, 0), (vec![], vec![]), "KeyA is down already and A still holds it");
        input.send(B, &[button(MouseButton::Left, true), button(MouseButton::Left, false)]).unwrap();
        assert_eq!(collect(&b, 0, 0), (vec![], vec![]), "A holds the left button");
        input.release(B);
        assert_eq!(collect(&b, 0, 0), (vec![], vec![]));
        input.release(A);
        assert_eq!(collect(&b, 2, 3), (vec![0xf0, 0x1c], vec![0x08, 0, 0]), "one break, after A's");
        // A second press by the same client is not a second hold: one release lifts it.
        input.send(A, &[key(KeyCode::KeyB, true), key(KeyCode::KeyB, true), key(KeyCode::KeyB, false)]).unwrap();
        assert_eq!(collect(&b, 3, 0).0, [0x32, 0xf0, 0x32]);
    }

    /// A client's leaving breaks every key it held and lifts its buttons.
    #[test]
    fn release_sends_breaks_for_held_keys_and_buttons() {
        let (b, input) = setup(STALL);
        input
            .send(A, &[
                key(KeyCode::ShiftLeft, true),
                key(KeyCode::ArrowUp, true),
                button(MouseButton::Left, true),
                button(MouseButton::Right, true),
            ])
            .unwrap();
        assert_eq!(collect(&b, 3, 6), (vec![0x12, 0xe0, 0x75], vec![0x09, 0, 0, 0x0b, 0, 0]));
        input.release(A);
        assert_eq!(collect(&b, 5, 3), (vec![0xf0, 0x12, 0xe0, 0xf0, 0x75], vec![0x08, 0, 0]));
    }

    /// The guest falls behind: 200 keys (pressed and released) and a dx of 10,000 in one `send_input`, against an
    /// 8042 a reader drains slowly, all arrive in order, whole, with no OVERRUN (00) and no lost packet. With no
    /// reader the call fails with -32003 after the (shortened) timeout, nothing half-sent: the 8042 holds whole keys
    /// and packets only, and the held state is what reached it: the client's leaving breaks exactly the keys whose
    /// make was delivered.
    #[test]
    fn queue_waits_for_room() {
        let letters = &KeyCode::ALL[..26];
        let (b, input) = setup(STALL);
        let mut events = Vec::new();
        let mut expected = Vec::new();
        for i in 0..200 {
            let code = letters[i % 26];
            events.extend([key(code, true), key(code, false)]);
            expected.extend(code.set2());
            expected.extend(code.set2_break().unwrap());
        }
        events.push(motion(10_000, 0));
        let done = AtomicBool::new(false);
        let (k, m) = std::thread::scope(|s| {
            let reader = s.spawn(|| {
                let (mut k, mut m) = (Vec::new(), Vec::new());
                while !done.load(SeqCst) || b.status() & crate::ps2::testing::OBF != 0 {
                    match b.read() {
                        Some((byte, true)) => m.push(byte),
                        Some((byte, false)) => k.push(byte),
                        None => {}
                    }
                    std::thread::sleep(Duration::from_micros(20));
                }
                (k, m)
            });
            input.send(A, &events).unwrap();
            done.store(true, SeqCst);
            reader.join().unwrap()
        });
        assert_eq!(k.len(), expected.len());
        assert!(k == expected, "the keys' bytes in order, no OVERRUN");
        assert_eq!(m.len() % 3, 0, "whole packets: {m:x?}");
        let mut dx = 0;
        for p in m.chunks(3) {
            assert_eq!(p[0] & !0x10, 0x08, "no overflow, no button: {p:x?}");
            dx += if p[0] & 0x10 != 0 { i32::from(p[1]) - 256 } else { i32::from(p[1]) };
            assert_eq!(p[2], 0);
        }
        assert_eq!(dx, 10_000);
        drop(input);

        // No reader: a stall.
        let stall = Duration::from_millis(100);
        let (b, input) = setup(stall);
        // 19 one-byte makes leave one of the keyboard's 19 host places (the output buffer holds the first byte): the
        // up arrow's two bytes (E0 75) do not fit, so none of them is queued (a partial push would leave E0 alone).
        let presses: Vec<_> = letters[..19]
            .iter()
            .chain([&KeyCode::ArrowUp])
            .chain(&letters[19..])
            .map(|&c| key(c, true))
            .collect();
        let start = Instant::now();
        let stalled = input.send(A, &presses);
        assert_eq!(stalled, Err(SendError::Stalled));
        assert!(start.elapsed() >= stall);
        assert_eq!(Error::from(stalled.unwrap_err()).code.code(), -32003, "a stall is -32003");
        assert_eq!(Error::from(SendError::Stopping).code.code(), -32002);
        let delivered: Vec<u8> = letters[..19].iter().flat_map(|c| c.set2().iter().copied()).collect();
        assert_eq!(collect(&b, 19, 0), (delivered, vec![]), "the first 19 makes, whole, no E0");
        assert_eq!(input.send(A, &[motion(10_000, 0)]), Err(SendError::Stalled));
        let (k, m) = collect(&b, 0, 15);
        assert!(k.is_empty());
        // The output buffer took the first byte; four more packets fill the FIFO to 14 of its 16 bytes.
        assert_eq!(m, [0x08, 255, 0].repeat(5), "whole packets only");
        // The undelivered presses were discarded: the client's leaving breaks the 19 delivered keys, no more (no up
        // arrow).
        input.release(A);
        let breaks: Vec<u8> = letters[..19].iter().flat_map(|c| c.set2_break().unwrap()).collect();
        assert_eq!(collect(&b, 38, 0), (breaks, vec![]));
    }

    /// While the thread only retries what the guest is owed, a delivered item moves its deadline by RETRY, not the
    /// stall time: a job queued meanwhile fails about one stall time after it was sent, not two.
    #[test]
    fn retry_keeps_its_short_deadline() {
        let stall = Duration::from_secs(1);
        let (b, input) = setup(stall);
        let letters = &KeyCode::ALL[..19];
        input.send(A, &letters.iter().map(|&c| key(c, true)).collect::<Vec<_>>()).unwrap();
        // A leaves with nobody reading: its 19 breaks (38 bytes) do not fit, the release stalls and the breaks stay
        // owed, retried every RETRY.
        input.release(A);
        std::thread::sleep(stall + Duration::from_millis(300));
        // Room for a few more bytes: the retry delivers some breaks, then the guest stops reading again.
        for _ in 0..4 {
            assert!(b.read().is_some());
        }
        std::thread::sleep(Duration::from_millis(30));
        let start = Instant::now();
        assert_eq!(input.send(B, &[key(KeyCode::KeyZ, true)]), Err(SendError::Stalled));
        let took = start.elapsed();
        assert!(took >= stall, "{took:?}");
        assert!(took < stall + Duration::from_millis(600), "{took:?}: the retry's deadline was moved by the stall time");
    }

    fn pos(x: f64, y: f64) -> InputEvent {
        InputEvent::PointerPosition { x, y }
    }
    /// The tablet's reports: its events split after each SYN_REPORT (a report without one is not done).
    fn reports(events: &[Event]) -> Vec<Vec<Event>> {
        let mut out = vec![Vec::new()];
        for &e in events {
            out.last_mut().unwrap().push(e);
            if e == Event::SYN {
                out.push(Vec::new());
            }
        }
        out.pop();
        out
    }
    fn key_events(events: &[Event]) -> Vec<(u16, i32)> {
        events.iter().filter(|e| e.kind == EV_KEY).map(|e| (e.code, e.value)).collect()
    }
    /// The test 8042 and the delivery on it and `tablet`.
    fn setup_both(tablet: &TabletInput, stall: Duration) -> (Board, Input) {
        let b = board();
        b.command_with(0x60, 0x07);
        assert_eq!(b.mouse(&[0xf4]), [0xfa]);
        let input = Input::start(Some(b.input.clone()), Some(tablet.clone()), stall).unwrap();
        (b, input)
    }

    #[test]
    fn positions_become_device_units() {
        assert_eq!([0.0, 0.25, 0.5, 1.0 - 1e-9, 1.0].map(tablet_units), [0, 8192, 16384, 32767, 32767]);
        // (0, 0) is one unit right of the corner (Windows ignored a report at exactly 0, 0); either axis alone stays 0.
        assert_eq!([(0.0, 0.0), (0.0, 0.5), (0.5, 0.0), (1.0, 1.0)].map(|(x, y)| tablet_position(x, y)), [(1, 0), (0, 16384), (16384, 0), (32767, 32767)]);
    }

    /// Buttons and the wheel follow each client's last pointer event: after `pointer_motion` they go to the PS/2 mouse,
    /// after a position the tablet took, to the tablet, each report with the client's position (latest wins: the
    /// position's own report may be merged into the click's). The held button state is per device.
    #[test]
    fn buttons_follow_each_clients_last_pointer_event() {
        crate::virtio::input::testing::run(|t, guest| {
            guest.post(64);
            let (b, input) = setup_both(t, STALL);
            input.send(A, &[motion(5, 0), button(MouseButton::Left, true), button(MouseButton::Left, false)]).unwrap();
            assert_eq!(collect(&b, 0, 9).1, [0x08, 5, 0, 0x09, 0, 0, 0x08, 0, 0], "A's click on the PS/2 mouse");
            input.send(B, &[pos(0.5, 0.25), button(MouseButton::Left, true), button(MouseButton::Left, false)]).unwrap();
            input.send(B, &[InputEvent::Scroll { dy: 3 }]).unwrap();
            assert_eq!(collect(&b, 0, 0), (vec![], vec![]), "B's click and wheel are not on the PS/2 mouse");
            // Done once the wheel's report (the last) is in.
            let end = Instant::now() + Duration::from_secs(5);
            let got = loop {
                let got = guest.events();
                if got.iter().any(|e| e.kind == EV_REL) && got.last() == Some(&Event::SYN) {
                    break got;
                }
                assert!(Instant::now() < end, "timed out: {got:?}");
                std::thread::sleep(Duration::from_millis(1));
            };
            let r = reports(&got);
            assert!((3..=4).contains(&r.len()), "{got:?}");
            for report in &r {
                assert_eq!(report[..2], [abs(ABS_X, 16384), abs(ABS_Y, 8192)], "every report carries B's position");
            }
            assert_eq!(key_events(&got), [(BTN_LEFT, 1), (BTN_LEFT, 0)]);
            assert_eq!(r.last().unwrap()[2], Event { kind: EV_REL, code: REL_WHEEL, value: -3 }, "positive up");
            // A is still on the PS/2 mouse; B goes back to it with a motion.
            input.send(A, &[button(MouseButton::Right, true), button(MouseButton::Right, false)]).unwrap();
            input.send(B, &[motion(0, 0), button(MouseButton::Middle, true)]).unwrap();
            assert_eq!(collect(&b, 0, 9).1, [0x0a, 0, 0, 0x08, 0, 0, 0x0c, 0, 0]);
            assert_eq!(guest.events().len(), got.len(), "nothing more on the tablet");
            // A client's leaving lifts its buttons on the device that has them.
            input.release(B);
            assert_eq!(collect(&b, 0, 3).1, [0x08, 0, 0]);
        });
    }

    /// A position needs a live tablet: none, or one whose driver has not started it, is -32001 naming the tablet,
    /// and the client's buttons stay on the PS/2 mouse. A driver restart sends every client back to the PS/2 mouse
    /// until its next position.
    #[test]
    fn a_position_needs_a_live_tablet() {
        let (b, input) = setup(STALL);
        assert_eq!(input.send(A, &[pos(0.5, 0.5)]), Err(SendError::NoDevice("tablet")));
        assert_eq!(Error::from(SendError::NoDevice("tablet")).data, Some(serde_json::json!({"device": "tablet"})));
        drop((b, input));
        let (_, idle) = crate::virtio::Tablet::new();
        let (b, input) = setup_both(&idle, STALL);
        assert_eq!(input.send(A, &[pos(0.5, 0.5)]), Err(SendError::NoDevice("tablet")));
        input.send(A, &[button(MouseButton::Left, true)]).unwrap();
        assert_eq!(collect(&b, 0, 3).1, [0x09, 0, 0], "on the PS/2 mouse");
        drop(input);
        crate::virtio::input::testing::run(|t, guest| {
            guest.post(8);
            let (b, input) = setup_both(t, STALL);
            input.send(A, &[pos(1.0, 1.0)]).unwrap();
            assert_eq!(guest.wait(3), [abs(ABS_X, 32767), abs(ABS_Y, 32767), Event::SYN]);
            guest.restart();
            guest.post(8);
            input.send(A, &[button(MouseButton::Left, true), button(MouseButton::Left, false)]).unwrap();
            assert_eq!(collect(&b, 0, 6).1, [0x09, 0, 0, 0x08, 0, 0], "after the restart, on the PS/2 mouse");
            assert!(guest.events().is_empty());
        });
    }

    /// A guest that stops draining the tablet: positions still complete at once (each replaces the pending one), a
    /// click's report waits, fails with -32003 at the stall time and nothing of it is taken; the keyboard is not held
    /// up meanwhile.
    #[test]
    fn a_stalled_tablet_fails_clicks_not_positions() {
        crate::virtio::input::testing::run(|t, guest| {
            let stall = Duration::from_millis(100);
            let (b, input) = setup_both(t, stall);
            let at = t.changes();
            let wheel = Event { kind: EV_REL, code: REL_WHEEL, value: 1 };
            for _ in 0..20 {
                assert_eq!(t.try_report(at, &[wheel, wheel, Event::SYN]), Report::Taken);
            }
            assert_eq!(t.try_report(at, &[Event::SYN]), Report::Taken, "61 of 64 messages held");
            let start = Instant::now();
            for i in 0..50 {
                input.send(A, &[pos(f64::from(i) / 50.0, 0.5)]).unwrap();
            }
            assert!(start.elapsed() < stall, "positions never wait: {:?}", start.elapsed());
            std::thread::sleep(Duration::from_millis(50));
            let start = Instant::now();
            assert_eq!(input.send(A, &[button(MouseButton::Left, true)]), Err(SendError::Stalled));
            assert!(start.elapsed() >= stall);
            input.send(B, &[key(KeyCode::KeyA, true)]).unwrap();
            assert_eq!(collect(&b, 1, 0).0, [0x1c], "the keyboard goes on");
            guest.post(64);
            let got = guest.wait(64);
            assert!(key_events(&got).is_empty(), "nothing of the stalled click: {got:?}");
            assert_eq!(got[61..].iter().filter(|e| e.kind == EV_ABS).count(), 2, "one position fitted");
        });
    }
}
