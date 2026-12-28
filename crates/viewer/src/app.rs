//! The window (macOS): see the crate root.
use crate::{audio, control, cursor, keys, menu, metal, picture};
use control::{Connection, describe_error};
use picture::{Framebuffer, Header, Mode};
use serde_json::{Value, json};
use std::collections::{HashSet, VecDeque};
use std::num::NonZeroU32;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{DeviceEvent, DeviceId, ElementState, KeyEvent, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{CursorGrabMode, Window, WindowId};

const FRAME: Duration = Duration::from_micros(16_667);
/// How often the picture is checked once nothing changed and no input went out for [`QUIET_AFTER`]: looking costs a read
/// of the whole picture (the Bochs display does not say when the guest drew), so a still screen is looked at less.
const QUIET_FRAME: Duration = Duration::from_millis(50);
const QUIET_AFTER: Duration = Duration::from_secs(1);
/// How long after the last resize of the window its size goes to the guest (`set_display_size`).
const RESIZE_DEBOUNCE: Duration = Duration::from_millis(150);
/// The ids of `set_display_size` requests, on a handle of the display connection: far above `follow_display`'s own.
const RESIZE_IDS: u64 = 1 << 40;
/// The size of one `pointer_motion` or `scroll` field (docs/guide/control-api.md: at most 65535 in magnitude).
const MAX_STEP: i64 = 65535;
/// Trackpad scrolling: logical pixels per wheel step.
const PIXELS_PER_STEP: f64 = 24.0;
const TITLE: &str = "natemu";
/// After a click or wheel step stalled on the tablet (the guest stopped draining it), how long the window stays out of
/// absolute mode before it tries positions again (a guest that stays stuck costs at most one 5-second stall per
/// interval).
const ABSOLUTE_RETRY: Duration = Duration::from_secs(10);
/// The zoom levels of the View menu, in percent: screen pixels per 100 guest pixels.
const LEVELS: [u32; 7] = [50, 75, 100, 150, 200, 300, 400];
/// The size the window opens at before the guest shows a picture, in points.
const FIRST_SIZE: (f64, f64) = (1024.0, 768.0);

/// The zoom after a View menu item with `tag` (menu.rs): the next level up or down from `zoom` (staying at the last), or
/// the level the item names.
fn zoom_after(zoom: u32, tag: isize) -> u32 {
    match tag {
        menu::ZOOM_IN => LEVELS.iter().copied().find(|&l| l > zoom).unwrap_or(zoom),
        menu::ZOOM_OUT => LEVELS.iter().rev().copied().find(|&l| l < zoom).unwrap_or(zoom),
        level => level as u32,
    }
}

/// The window's size in screen pixels that shows a `width` x `height` picture at `zoom`.
fn window_pixels((width, height): (u32, u32), zoom: u32) -> PhysicalSize<u32> {
    let side = |n: u32| ((n as u64 * zoom as u64 + 50) / 100).max(1) as u32;
    PhysicalSize::new(side(width), side(height))
}

/// The guest size that fills a window of `size` screen pixels at `zoom`: 64 to `max` on each side.
fn guest_size(size: PhysicalSize<u32>, zoom: u32, (max_w, max_h): (u32, u32)) -> (u32, u32) {
    let side = |n: u32, max: u32| ((n as u64 * 100 + zoom as u64 / 2) / zoom as u64).clamp(64, max.max(64) as u64) as u32;
    (side(size.width, max_w), side(size.height, max_h))
}

/// How the Mac pointer reaches the guest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Pointer {
    /// The guest's tablet runs: the window sends where the pointer is; no capture.
    Absolute,
    /// "Click to capture": nothing goes to the guest until a click captures the pointer.
    Free,
    /// Captured: hidden and locked, its movement sent as relative motion to the PS/2 mouse.
    Captured,
}

/// The hand-over between absolute pointing and capture (docs/guide/viewer.md): absolute while the guest's tablet driver
/// runs; free (click to capture) when it does not, when a position is refused, or for [`ABSOLUTE_RETRY`] after a click
/// or wheel step stalled on the tablet, after which positions are tried again and the first one taken returns to
/// absolute mode.
#[derive(Debug)]
struct Handover {
    mode: Pointer,
    tablet_live: bool,
    /// Free after a stall: positions are tried again from this time.
    retry_at: Option<Instant>,
}

impl Handover {
    fn new() -> Handover {
        Handover { mode: Pointer::Free, tablet_live: false, retry_at: None }
    }
    /// The tablet's liveness (`query_status` at connect, then `tablet_changed`): live goes absolute from any mode (the
    /// caller releases a capture first); not live leaves absolute mode.
    fn tablet(&mut self, live: bool) {
        self.tablet_live = live;
        self.retry_at = None;
        if live {
            self.mode = Pointer::Absolute;
        } else if self.mode == Pointer::Absolute {
            self.mode = Pointer::Free;
        }
    }
    /// A position was refused (-32001): the tablet is gone; free until `tablet_changed` says it is back.
    fn position_refused(&mut self) {
        self.tablet_live = false;
        self.retry_at = None;
        if self.mode == Pointer::Absolute {
            self.mode = Pointer::Free;
        }
    }
    /// A click or wheel step stalled on the tablet (-32003) in absolute mode: free, positions tried again after
    /// [`ABSOLUTE_RETRY`].
    fn stalled(&mut self, now: Instant) {
        if self.mode == Pointer::Absolute {
            self.mode = Pointer::Free;
            self.retry_at = Some(now + ABSOLUTE_RETRY);
        }
    }
    /// A position was answered `{}`: a retry that was due returns to absolute mode.
    fn position_taken(&mut self, now: Instant) {
        if self.mode == Pointer::Free && self.tablet_live && self.retry_at.is_some_and(|t| now >= t) {
            self.mode = Pointer::Absolute;
            self.retry_at = None;
        }
    }
    /// Whether pointer movement goes out as positions: in absolute mode, and while a due retry waits for its answer.
    fn sends_positions(&self, now: Instant) -> bool {
        self.mode == Pointer::Absolute
            || (self.mode == Pointer::Free && self.tablet_live && self.retry_at.is_some_and(|t| now >= t))
    }
    /// Whether we are temporarily in `Pointer::Free` solely because the tablet stalled (not because the user
    /// disengaged capture or there is no tablet driver).
    fn tablet_stalled(&self) -> bool {
        self.mode == Pointer::Free && self.tablet_live && self.retry_at.is_some()
    }
}

/// What the display connection publishes: the mapped framebuffer and the mode the guest shows in it.
#[derive(Default)]
struct Picture {
    framebuffer: Option<Framebuffer>,
    mode: Option<Mode>,
    /// The last mode shown from this framebuffer (which source it is: the present object or the fallback).
    kind: Option<Mode>,
}

enum Note {
    /// The mode changed (or the framebuffer was mapped): resize the window to it. `wake` is `Some(true/false)` when
    /// a `framebuffer` answer updated the present-wake subscription, or `None` to keep the current subscription across
    /// same-kind virtio-gpu resizes.
    Mode { mode: Option<Mode>, wake: Option<bool> },
    /// The host's present object published a new `seq` (flush, cursor, or reset): redraw immediately without polling.
    Present,
    /// The present wake channel closed unexpectedly: fall back to the periodic polling timer.
    WakeClosed,
    /// The run ended (`Ok`: natemu stopped, the reason) or the viewer cannot go on (`Err`): say so and exit.
    Gone(Result<String, String>),
    /// The tablet's liveness changed (or was first learnt).
    Tablet(bool),
    /// A `send_input` failed with `code` (for -32001, the device named in `data`) on input `epoch`; it held a position
    /// (`position`) or a button, wheel or motion event (`mouse`).
    Failed { epoch: u64, code: i64, device: Option<String>, position: bool, mouse: bool },
    /// A `send_input` with a position was answered `{}` on input `epoch`.
    PositionTaken { epoch: u64 },
    /// The display takes the window's size (`display_resizable`, virtio-gpu).
    Resizable(bool),
    /// A View menu item was chosen (its tag: menu.rs).
    Zoom(isize),
}

/// natemu-viewer: a window on a running natemu's display, with its keyboard and mouse.
///
/// With the guest's tablet driver running the Mac pointer moves in and out of the window freely; otherwise click in the
/// window to capture the mouse, and Control-Option, pressed and let go on its own, releases it. Closing the window
/// leaves the VM running. See docs/guide/viewer.md.
#[derive(clap::Parser)]
#[command(name = "natemu-viewer")]
struct Args {
    /// natemu's control socket (its `control.socket`)
    socket: PathBuf,
    /// The zoom in percent, 25 to 400: screen pixels per 100 guest pixels, so 100 shows one guest pixel per screen
    /// pixel (sharp). The default is the screen's own scale, 200 on a Retina screen, where a guest pixel takes one
    /// point. View > Zoom changes it while the viewer runs
    #[arg(long, value_parser = zoom)]
    zoom: Option<u32>,
}

fn zoom(s: &str) -> Result<u32, String> {
    match s.trim_end_matches('%').parse::<u32>() {
        Ok(v) if (25..=400).contains(&v) => Ok(v),
        _ => Err(format!("{s}: a percentage from 25 to 400")),
    }
}

pub fn main() {
    let args = <Args as clap::Parser>::parse();
    match run(&args) {
        Ok(Some(stopped)) => eprintln!("natemu-viewer: {stopped}"),
        Ok(None) => {}
        Err(e) => {
            eprintln!("natemu-viewer: {e}");
            std::process::exit(1);
        }
    }
}

/// Puts the calling thread at the user-interactive class, as natemu's own threads that serve a guest: at the default class it would be
/// below the vCPUs (docs/design/interrupts-smp.md, "Thread priority"), and with a vCPU on every core input and pictures would wait.
fn serving() {
    unsafe { libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0) };
}

/// Starts a thread that carries input, pictures or sound.
fn serve(work: impl FnOnce() + Send + 'static) {
    std::thread::spawn(move || {
        serving();
        work();
    });
}

/// `Ok(Some(why))` when the VM stopped, `Ok(None)` when the window was closed, `Err` when the viewer could not go on.
fn run(args: &Args) -> Result<Option<String>, String> {
    let socket = &args.socket;
    let what = |e: std::io::Error| format!("control socket {}: {e}", socket.display());
    let display = Connection::open(socket).map_err(what)?;
    let resize = display.try_clone().map_err(what)?.ids_from(RESIZE_IDS);
    let input = Connection::open(socket).map_err(what)?;
    let sound = Connection::open(socket).map_err(what)?;
    serve(move || {
        if let Err(e) = play_audio(sound) {
            eprintln!("natemu-viewer: audio: {e}; no sound");
        }
    });

    let event_loop = EventLoop::<Note>::with_user_event().build().map_err(|e| e.to_string())?;
    let picture = Arc::new(Mutex::new(Picture::default()));
    let wake_pending = Arc::new(AtomicBool::new(false));
    let proxy = event_loop.create_proxy();
    {
        let picture = picture.clone();
        let wake_pending = wake_pending.clone();
        serve(move || {
            let end = follow_display(display, &picture, wake_pending, &proxy);
            let _ = proxy.send_event(Note::Gone(end));
        });
    }
    let (tx, rx) = channel();
    let input_proxy = event_loop.create_proxy();
    serve(move || {
        if let Err(e) = send_input(input, rx, input_proxy) {
            eprintln!("natemu-viewer: input connection: {e}; keyboard and mouse no longer reach the guest");
        }
    });

    let mut app = App::new(picture, tx, args.zoom, resize, event_loop.create_proxy(), wake_pending);
    event_loop.run_app(&mut app).map_err(|e| e.to_string())?;
    app.gone.transpose()
}

/// Stops and joins the `present-wake` reader thread when dropped or replaced.
struct WakeGuard {
    stop: Option<UnixStream>,
    thread: Option<JoinHandle<()>>,
}

impl WakeGuard {
    fn start(wake_fd: OwnedFd, pending: Arc<AtomicBool>, proxy: EventLoopProxy<Note>) -> Option<WakeGuard> {
        let (stop, stop_rx) = UnixStream::pair().ok()?;
        let thread = std::thread::Builder::new()
            .name("viewer-present-wake".into())
            .spawn(move || {
                serving();
                let p_wake = proxy.clone();
                let p_eof = proxy;
                watch_present_wake(
                    wake_fd,
                    stop_rx,
                    pending,
                    move || p_wake.send_event(Note::Present).is_ok(),
                    move || {
                        let _ = p_eof.send_event(Note::WakeClosed);
                    },
                );
            })
            .ok()?;
        Some(WakeGuard { stop: Some(stop), thread: Some(thread) })
    }

    fn is_alive(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }
}

impl Drop for WakeGuard {
    fn drop(&mut self) {
        // Closing `stop` wakes `poll(POLLIN)` on `stop_rx` via `POLLHUP` without writing to a possibly closed peer.
        drop(self.stop.take());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Computes `(keep_guard, active_wake)` on a same-kind `display_changed` notification (no new `framebuffer` RPC).
/// Keeps the wake subscription alive across transient `present -> disabled -> present` (e.g. driver TDR/reset) so
/// re-enabling returns to zero-polling event-driven mode instead of degrading permanently to 60/20 Hz polling.
fn same_kind_wake_transition(mode: Option<Mode>, kind: Option<Mode>, wake_alive: bool) -> (bool, bool) {
    let keep_guard = kind.is_some_and(|k| k.present);
    let active_wake = keep_guard && wake_alive && mode.is_some_and(|m| m.present);
    (keep_guard, active_wake)
}

/// Blocks in `poll` on the host's `framebuffer {"wake": true}` descriptor (0% idle CPU), drains all coalesced wake
/// bytes at once, and invokes `on_wake` at most once while `pending` is set (cleared by the main thread before reading
/// `fb.seq()`). Exits cleanly when `stop_rx` signals or `wake_fd` reaches EOF (`on_eof`).
fn watch_present_wake(
    wake_fd: OwnedFd,
    stop_rx: UnixStream,
    pending: Arc<AtomicBool>,
    mut on_wake: impl FnMut() -> bool,
    mut on_eof: impl FnMut(),
) {
    unsafe {
        let flags = libc::fcntl(wake_fd.as_raw_fd(), libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(wake_fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
    let mut buf = [0u8; 256];
    let mut fds = [
        libc::pollfd { fd: wake_fd.as_raw_fd(), events: libc::POLLIN, revents: 0 },
        libc::pollfd { fd: stop_rx.as_raw_fd(), events: libc::POLLIN, revents: 0 },
    ];
    loop {
        fds[0].revents = 0;
        fds[1].revents = 0;
        let n = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if n < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if fds[1].revents != 0 {
            break;
        }
        if fds[0].revents != 0 {
            let mut eof = false;
            loop {
                let r = unsafe { libc::read(wake_fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
                if r > 0 {
                    continue;
                }
                if r == 0 {
                    eof = true;
                } else {
                    match std::io::Error::last_os_error().kind() {
                        std::io::ErrorKind::Interrupted => continue,
                        std::io::ErrorKind::WouldBlock => {}
                        _ => eof = true,
                    }
                }
                break;
            }
            if eof {
                on_eof();
                break;
            }
            if !pending.swap(true, Ordering::SeqCst) && !on_wake() {
                break;
            }
        }
    }
}

/// The display connection: map the framebuffer once the guest shows a picture, then follow its mode. Returns the
/// reason natemu stopped (`Ok`), or why the viewer cannot go on.
///
/// Requests `framebuffer {"wake": true}` so virtio-gpu present objects supply a wake descriptor for zero-polling
/// event-driven redraws; falls back transparently to `framebuffer` without parameters against older hosts (-32602).
///
/// natemu computes an answer on the client's reader thread and announces mode changes from another, so a
/// `display_changed` can arrive before the answer to a `framebuffer` asked earlier, with the answer's mode (or its
/// -32004) already stale. A change seen while the request is pending therefore asks again once the answer is in.
fn follow_display(
    mut c: Connection,
    picture: &Mutex<Picture>,
    wake_pending: Arc<AtomicBool>,
    proxy: &EventLoopProxy<Note>,
) -> Result<String, String> {
    let io = |e: std::io::Error| format!("display connection: {e}");
    let mut want_wake = true;
    let ask_fb = |c: &mut Connection, wake: bool| {
        c.request("framebuffer", wake.then(|| json!({"wake": true}))).map_err(io)
    };
    // The tablet's liveness at connect; `tablet_changed` (on this connection) follows it.
    let status = c.request("query_status", None).map_err(io)?;
    let mut pending = Some(ask_fb(&mut c, want_wake)?);
    let mut changed_while_pending = false;
    let mut wake_guard: Option<WakeGuard> = None;
    while let Some(msg) = c.next().map_err(io)? {
        if msg.get("id").and_then(Value::as_u64) == Some(status) {
            let live = msg.pointer("/result/devices/tablet").and_then(Value::as_bool).unwrap_or(false);
            let _ = proxy.send_event(Note::Tablet(live));
            let resizable = msg.pointer("/result/devices/display_resizable").and_then(Value::as_bool).unwrap_or(false);
            let _ = proxy.send_event(Note::Resizable(resizable));
            continue;
        }
        if let Some(id) = msg.get("id") {
            if pending.is_none() || id.as_u64() != pending {
                continue;
            }
            pending = None;
            if let Some(result) = msg.get("result") {
                let fd = c.take_fd().ok_or("natemu answered `framebuffer` without its descriptor")?;
                let wake_fd = (result.get("wake").and_then(Value::as_bool) == Some(true))
                    .then(|| c.take_fd())
                    .flatten();
                let size = result.get("size").and_then(Value::as_u64).ok_or("`framebuffer` answer without size")?;
                let fb = Framebuffer::map(&fd, size).map_err(|e| format!("mapping the framebuffer: {e}"))?;
                let mode = Mode::parse(result);
                let mut p = picture.lock().unwrap();
                p.framebuffer = Some(fb);
                p.mode = mode;
                p.kind = mode;
                drop(p);
                wake_guard = None;
                let has_wake = match (mode.is_some_and(|m| m.present), wake_fd) {
                    (true, Some(wfd)) => {
                        wake_pending.swap(false, Ordering::SeqCst);
                        wake_guard = WakeGuard::start(wfd, wake_pending.clone(), proxy.clone());
                        wake_guard.is_some()
                    }
                    _ => false,
                };
                let _ = proxy.send_event(Note::Mode { mode, wake: Some(has_wake) });
            } else if let Some(err) = msg.get("error") {
                match err.get("code").and_then(Value::as_i64) {
                    // Older host rejects `{"wake": true}`: retry without parameters and fall back to polling.
                    Some(-32602) if want_wake => {
                        want_wake = false;
                        pending = Some(ask_fb(&mut c, false)?);
                        continue;
                    }
                    // The guest shows no picture yet: wait for display_changed.
                    Some(-32004) => {}
                    Some(-32001) => return Err("this VM has no display (`[display]` in its configuration)".into()),
                    _ => return Err(format!("framebuffer: {}", describe_error(err))),
                }
            }
            if std::mem::take(&mut changed_while_pending) {
                pending = Some(ask_fb(&mut c, want_wake)?);
            }
            continue;
        }
        match msg.get("method").and_then(Value::as_str) {
            Some("display_changed") => {
                if pending.is_some() {
                    changed_while_pending = true;
                    continue;
                }
                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                let mode = Mode::parse(&params);
                let mut p = picture.lock().unwrap();
                // Another picture source (the present object or the fallback) comes with another descriptor.
                let other_kind = mode.zip(p.mode.or(p.kind)).is_some_and(|(new, old)| new.present != old.present);
                if p.framebuffer.is_some() && !other_kind {
                    if mode.is_some() {
                        p.kind = mode;
                    }
                    p.mode = mode;
                    let kind = p.kind;
                    drop(p);
                    let wake_alive = wake_guard.as_ref().is_some_and(WakeGuard::is_alive);
                    let (keep_guard, active_wake) = same_kind_wake_transition(mode, kind, wake_alive);
                    if !keep_guard {
                        wake_guard = None;
                    }
                    let _ = proxy.send_event(Note::Mode { mode, wake: Some(active_wake) });
                } else if mode.is_some() {
                    drop(p);
                    pending = Some(ask_fb(&mut c, want_wake)?);
                }
            }
            Some("tablet_changed") => {
                let live = msg.pointer("/params/live").and_then(Value::as_bool).unwrap_or(false);
                let _ = proxy.send_event(Note::Tablet(live));
            }
            Some("stopped") => {
                let reason = msg.pointer("/params/reason").and_then(Value::as_str).unwrap_or("stopped");
                return Ok(format!("the VM stopped ({reason})"));
            }
            _ => {}
        }
    }
    Err("natemu closed the connection".into())
}

/// The audio connection: `audio` once; with a sound card, its ring played through the Mac's default output until the
/// connection ends (the VM stopped). The connection is read all along, as natemu expects of every client. Without a
/// sound card (-32001) the viewer stays silent and says nothing.
fn play_audio(mut c: Connection) -> Result<(), String> {
    let io = |e: std::io::Error| e.to_string();
    let id = c.request("audio", None).map_err(io)?;
    let mut output = None;
    while let Some(msg) = c.next().map_err(io)? {
        if msg.get("id").and_then(Value::as_u64) != Some(id) {
            continue;
        }
        if let Some(result) = msg.get("result") {
            let fd = c.take_fd().ok_or("natemu answered `audio` without its descriptor")?;
            let size = result.get("size").and_then(Value::as_u64).ok_or("`audio` answer without size")?;
            let ring = audio::Mapped::map(&fd, size).map_err(|e| format!("mapping the ring: {e}"))?;
            output = Some(audio::Output::start(ring)?);
        } else if let Some(err) = msg.get("error") {
            return match err.get("code").and_then(Value::as_i64) {
                Some(-32001) => Ok(()),
                _ => Err(describe_error(err)),
            };
        }
    }
    if let Some(o) = output {
        eprintln!("natemu-viewer: audio: {} underruns while the guest played", o.underruns());
    }
    Ok(())
}

/// The most events one `send_input` carries (a line of them stays far below natemu's 1 MiB bound).
const EVENTS_PER_REQUEST: usize = 512;
/// After the guest stopped taking mouse input, mouse motion and wheel steps the window queued before it let the mouse
/// go are dropped for this long, so they do not stall the keyboard again.
const MOUSE_QUIET: Duration = Duration::from_secs(1);

/// One event sent from the window to the `send_input` thread, tagged with the mode `epoch` it belonged to so stale
/// failures or queued pre-stall events from an older mode can never disrupt a later capture or mode switch.
#[derive(Clone, Debug, PartialEq)]
struct InputMsg {
    epoch: u64,
    event: Value,
}

#[derive(Clone, Debug, PartialEq)]
struct Batch {
    epoch: u64,
    is_key: bool,
    events: Vec<Value>,
}

fn is_key_event(e: &Value) -> bool {
    e["type"] == "key"
}

/// Tracks `(epoch, is_key)` pairs that recently stalled (`-32003`) so bursts already queued before the main thread
/// handles the stall do not stack repeated 5-second timeouts. Events from a newer epoch (e.g. click to capture) or
/// the other device class are never suppressed.
#[derive(Default)]
struct StallSuppression {
    mouse: Option<(u64, Instant)>,
    key: Option<(u64, Instant)>,
}

impl StallSuppression {
    fn record_stall(&mut self, epoch: u64, is_key: bool, now: Instant) {
        let slot = if is_key { &mut self.key } else { &mut self.mouse };
        *slot = Some((epoch, now + MOUSE_QUIET));
    }

    fn is_suppressed(&self, epoch: u64, is_key: bool, now: Instant) -> bool {
        let slot = if is_key { self.key } else { self.mouse };
        slot.is_some_and(|(e, until)| e == epoch && now < until)
    }
}

/// Filters queued events after a `-32003` stall on `(stalled_epoch, stalled_is_key)`: drops stale events targeting the
/// same epoch and device class, while keeping events for the other device class or a newer epoch.
fn retain_after_stall(msgs: impl IntoIterator<Item = InputMsg>, stalled_epoch: u64, stalled_is_key: bool) -> Vec<InputMsg> {
    msgs.into_iter()
        .filter(|m| !(m.epoch == stalled_epoch && is_key_event(&m.event) == stalled_is_key))
        .collect()
}

/// The input connection: send what the window queued, one `send_input` at a time, waiting for each answer, so input
/// piles up here (where pointer motion merges) rather than in natemu. A reader thread drains the connection all the
/// time: natemu sends every client its notifications and disconnects one that does not read them within a second.
///
/// Batches are split by `(epoch, is_key)` so a stalled mouse/tablet click never drops a key release (and vice versa).
/// On a non-stall error (`code != -32003`), any final releases in the failed batch are re-sent on their own. On a
/// `-32003` stall, natemu already undid undelivered presses and retries owed releases in the background, so re-sending
/// releases immediately to the stalled device would only burn another 5 s; instead we drop stale queued events for the
/// stalled `(epoch, is_key)` and let newer-epoch recovery (such as clicking to capture) run immediately.
fn send_input(c: Connection, rx: Receiver<InputMsg>, proxy: EventLoopProxy<Note>) -> std::io::Result<()> {
    let (answers_tx, answers) = channel();
    let mut reader = c.try_clone()?;
    serve(move || {
        while let Ok(Some(msg)) = reader.next() {
            if let Some(id) = msg.get("id").and_then(Value::as_u64) {
                if answers_tx.send((id, msg.get("error").cloned())).is_err() {
                    return;
                }
            }
        }
    });
    let mut c = c;
    let mut call = |events: &[Value]| -> std::io::Result<Option<Value>> {
        let id = c.request("send_input", Some(json!({ "events": events })))?;
        loop {
            match answers.recv() {
                Ok((got, err)) if got == id => return Ok(err),
                Ok(_) => {}
                Err(_) => return Err(std::io::Error::other("natemu closed the connection")),
            }
        }
    };
    let mut pending: VecDeque<InputMsg> = VecDeque::new();
    let mut suppression = StallSuppression::default();
    while let Some(first) = pending.pop_front().or_else(|| rx.recv().ok()) {
        let mut msgs = Vec::with_capacity(pending.len() + 1);
        msgs.push(first);
        msgs.extend(pending.drain(..));
        msgs.extend(rx.try_iter());
        let now = Instant::now();
        msgs.retain(|m| !suppression.is_suppressed(m.epoch, is_key_event(&m.event), now));
        let mut iter = prepare_batches(msgs).into_iter();
        while let Some(batch) = iter.next() {
            if suppression.is_suppressed(batch.epoch, batch.is_key, Instant::now()) {
                continue;
            }
            let position = batch.events.iter().any(|e| e["type"] == "pointer_position");
            let Some(err) = call(&batch.events)? else {
                if position {
                    let _ = proxy.send_event(Note::PositionTaken { epoch: batch.epoch });
                }
                continue;
            };
            eprintln!("natemu-viewer: send_input: {}", describe_error(&err));
            let code = err.get("code").and_then(Value::as_i64).unwrap_or(0);
            let mouse = batch.events.iter().any(|e| e["type"] != "key" && e["type"] != "pointer_position");
            let device = err.pointer("/data/device").and_then(Value::as_str).map(str::to_owned);
            let _ = proxy.send_event(Note::Failed { epoch: batch.epoch, code, device, position, mouse });
            if code == -32003 {
                suppression.record_stall(batch.epoch, batch.is_key, Instant::now());
                let remaining = iter
                    .flat_map(|b| b.events.into_iter().map(move |event| InputMsg { epoch: b.epoch, event }))
                    .chain(rx.try_iter());
                pending.extend(retain_after_stall(remaining, batch.epoch, batch.is_key));
                break;
            }
            let releases = final_releases(&batch.events);
            if !releases.is_empty() {
                if let Some(err) = call(&releases)? {
                    eprintln!("natemu-viewer: send_input (releases): {}", describe_error(&err));
                }
            }
        }
    }
    Ok(())
}

/// The keys and buttons whose last event in `events` is a release, as release events (in the order of each one's first event).
fn final_releases(events: &[Value]) -> Vec<Value> {
    let mut last: Vec<(String, &Value)> = Vec::new();
    for e in events {
        let name = match e["type"].as_str() {
            Some("key") => format!("key {}", e["code"]),
            Some("button") => format!("button {}", e["button"]),
            _ => continue,
        };
        match last.iter_mut().find(|(n, _)| *n == name) {
            Some(slot) => slot.1 = e,
            None => last.push((name, e)),
        }
    }
    last.into_iter().filter(|(_, e)| e["pressed"] == false).map(|(_, e)| e.clone()).collect()
}

/// Merges adjacent `pointer_motion` and `pointer_position` events within the same epoch, then splits into contiguous
/// single-epoch, single-device-class (`key` vs `mouse/tablet`) batches of at most [`EVENTS_PER_REQUEST`] events.
fn prepare_batches(msgs: Vec<InputMsg>) -> Vec<Batch> {
    let mut merged: Vec<InputMsg> = Vec::with_capacity(msgs.len());
    for m in msgs {
        if m.event["type"] == "pointer_position" {
            if let Some(last) = merged.last_mut().filter(|l| l.epoch == m.epoch && l.event["type"] == "pointer_position") {
                *last = m;
                continue;
            }
        }
        if m.event["type"] == "pointer_motion" {
            if let Some(last) = merged.last_mut().filter(|l| l.epoch == m.epoch && l.event["type"] == "pointer_motion") {
                let dx = last.event["dx"].as_i64().unwrap_or(0) + m.event["dx"].as_i64().unwrap_or(0);
                let dy = last.event["dy"].as_i64().unwrap_or(0) + m.event["dy"].as_i64().unwrap_or(0);
                if dx.abs() <= MAX_STEP && dy.abs() <= MAX_STEP {
                    last.event = json!({"type": "pointer_motion", "dx": dx, "dy": dy});
                    continue;
                }
            }
        }
        merged.push(m);
    }
    let mut batches: Vec<Batch> = Vec::new();
    for m in merged {
        let is_key = is_key_event(&m.event);
        let append = batches.last().is_some_and(|b| {
            b.epoch == m.epoch && b.is_key == is_key && b.events.len() < EVENTS_PER_REQUEST
        });
        if append {
            batches.last_mut().unwrap().events.push(m.event);
        } else {
            batches.push(Batch { epoch: m.epoch, is_key, events: vec![m.event] });
        }
    }
    batches
}

/// How a `Note::Failed` from `send_input` affects pointer mode, gated by `input_epoch` so stale in-flight failures
/// from an older mode can never disrupt a later capture or handover.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FailureOutcome {
    Ignore,
    ReleaseCapture,
    StallTablet,
    RefusePosition,
}

fn handle_input_failure(
    current_epoch: u64,
    mode: Pointer,
    epoch: u64,
    code: i64,
    device: Option<&str>,
    position: bool,
    mouse: bool,
) -> FailureOutcome {
    if epoch != current_epoch {
        return FailureOutcome::Ignore;
    }
    match (mode, code) {
        (Pointer::Captured, -32003) if mouse => FailureOutcome::ReleaseCapture,
        (Pointer::Absolute, -32003) if mouse => FailureOutcome::StallTablet,
        (_, -32001) if position && device == Some("tablet") => FailureOutcome::RefusePosition,
        _ => FailureOutcome::Ignore,
    }
}

/// How `WindowEvent::MouseInput` updates window focus, capture, and guest button forwarding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClickAction {
    Ignore,
    /// Focus the window (and sync `self.focused = true`) without forwarding the focusing click into the guest.
    RefocusOnly,
    /// Focus the window (if needed) and enter `Pointer::Captured`.
    Capture,
    /// Forward the button event to the guest (syncing `self.focused = true` if OS already focused the window).
    Forward,
}

fn classify_click(
    focused: bool,
    os_has_focus: bool,
    mode: Pointer,
    state: ElementState,
    button: MouseButton,
) -> ClickAction {
    if focused || os_has_focus {
        match mode {
            Pointer::Free => {
                if state == ElementState::Pressed && button == MouseButton::Left {
                    ClickAction::Capture
                } else {
                    ClickAction::Ignore
                }
            }
            Pointer::Absolute | Pointer::Captured => ClickAction::Forward,
        }
    } else if state == ElementState::Pressed {
        if mode == Pointer::Free && button == MouseButton::Left {
            ClickAction::Capture
        } else {
            ClickAction::RefocusOnly
        }
    } else {
        ClickAction::Ignore
    }
}

/// Tracks keys held in the guest and gates forwarding on window focus and engagement (`Pointer::Captured`,
/// `Pointer::Absolute`, or temporary tablet-stall fallback; never while unfocused or explicitly disengaged).
#[derive(Default)]
struct Keyboard {
    keys: HashSet<&'static str>,
    /// Command (the guest's Windows or Super key) pressed with nothing else since: not yet sent (see [`Keyboard::key`]).
    meta_held: HashSet<&'static str>,
    /// Control and Option are down together with nothing else since (a release of either lets capture go).
    release_armed: bool,
}

impl Keyboard {
    /// Whether keyboard events are forwarded to the guest: while the window has focus and input is engaged
    /// (`Pointer::Absolute`, `Pointer::Captured`, or temporarily in `Pointer::Free` due to a tablet stall — never
    /// when unfocused or explicitly disengaged).
    fn accepts(focused: bool, mode: Pointer, tablet_stalled: bool) -> bool {
        focused && (mode != Pointer::Free || tablet_stalled)
    }

    /// Processes a physical key transition, appending guest `send_input` events to `out`. Returns `true` when a lone
    /// Control-Option chord released in captured mode asks the caller to disengage capture.
    fn key(
        &mut self,
        code: KeyCode,
        pressed: bool,
        focused: bool,
        mode: Pointer,
        tablet_stalled: bool,
        out: &mut Vec<Value>,
    ) -> bool {
        if !Self::accepts(focused, mode, tablet_stalled) {
            return false;
        }
        let Some(name) = keys::name(code) else {
            self.release_armed = false;
            return false;
        };
        // Command is the guest's Windows (Super) key, and also the viewer's menu shortcuts (⌘0, ⌘=, ⌘-, ⌘Q), whose
        // other key the menu takes before the window sees it. So a Command press waits: the next key or button sends it
        // first; its release alone sends it as a tap (Windows opens Start); a shortcut drops it (App::set_zoom), so the
        // guest never sees a lone tap it did not get.
        let meta = matches!(name, "MetaLeft" | "MetaRight");
        if pressed {
            // A held key's auto-repeat is the guest's to make; send each press once.
            if !self.keys.insert(name) {
                return false;
            }
            if meta {
                self.meta_held.insert(name);
                self.release_armed = false;
                return false;
            }
            self.flush_held_meta(out);
        } else if !self.keys.remove(name) {
            return false;
        } else if self.meta_held.remove(name) {
            out.push(json!({"type": "key", "code": name, "pressed": true}));
        }
        out.push(json!({"type": "key", "code": name, "pressed": pressed}));
        // Control-Option on its own lets capture go, when the pair is let go with no other key pressed meanwhile, so
        // the guest still gets Control-Alt-F2 or Control-Alt-Delete while captured.
        let pair = |k: &str| matches!(k, "ControlLeft" | "ControlRight" | "AltLeft" | "AltRight");
        if pressed {
            let control = self.keys.contains("ControlLeft") || self.keys.contains("ControlRight");
            let option = self.keys.contains("AltLeft") || self.keys.contains("AltRight");
            self.release_armed = pair(name) && control && option && self.keys.iter().all(|k| pair(k));
            false
        } else {
            pair(name) && std::mem::take(&mut self.release_armed) && mode == Pointer::Captured
        }
    }

    /// Emits any Command presses held back (another key, button or wheel step follows them).
    fn flush_held_meta(&mut self, out: &mut Vec<Value>) {
        for k in std::mem::take(&mut self.meta_held) {
            out.push(json!({"type": "key", "code": k, "pressed": true}));
        }
    }

    /// Drops held Command presses without sending them (consumed by a viewer menu shortcut).
    fn drop_held_meta(&mut self) {
        for k in std::mem::take(&mut self.meta_held) {
            self.keys.remove(k);
        }
    }

    /// Releases every key currently held in the guest and drops unsent Command presses (focus lost or disengaged).
    fn release_all(&mut self, out: &mut Vec<Value>) {
        self.release_armed = false;
        self.drop_held_meta();
        for k in std::mem::take(&mut self.keys) {
            out.push(json!({"type": "key", "code": k, "pressed": false}));
        }
    }
}

/// What was last presented to the Metal layer (so resize, scale, mode, or capture changes re-present without
/// re-copying the framebuffer).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Drawn {
    mode: Option<Mode>,
    width: NonZeroU32,
    height: NonZeroU32,
    scale_bits: u64,
    captured: bool,
}

/// GPU work required on a virtio-gpu present tick when `seq` advanced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PresentWork {
    /// Upload guest framebuffer pixels into the persistent Metal guest texture (`replaceRegion`).
    upload_fb: bool,
    /// Run a Metal render pass and present to `CAMetalLayer`.
    present: bool,
}

/// Decides what Metal work a present-object tick needs. On cursor-only ticks (`flush_seq` unchanged) when the guest
/// texture is already populated, the window size/scale/mode is unchanged, and the pointer is not captured, both
/// framebuffer upload and Metal presentation are skipped.
fn plan_present_work(
    cursor_only: bool,
    has_tex: bool,
    captured: bool,
    needs_present: bool,
    frame_unchanged: bool,
    cursor_visible: bool,
    prev_cursor_visible: bool,
) -> PresentWork {
    let upload_fb = !cursor_only || !has_tex;
    let cursor_affects_metal = captured && (cursor_visible || prev_cursor_visible);
    let present = upload_fb || needs_present || !frame_unchanged || cursor_affects_metal;
    PresentWork { upload_fb, present }
}

/// Event-loop pacing decision for [`App::about_to_wait`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WaitPlan {
    request_redraw: bool,
    next_frame: Instant,
    /// `Some(deadline)` -> `ControlFlow::WaitUntil(deadline)`; `None` -> `ControlFlow::Wait` (zero polling).
    wait_until: Option<Instant>,
}

/// Computes the next event-loop wake deadline. Under event-driven virtio-gpu presentation (`event_driven == true`)
/// with no missed drawable (`!needs_present`), no polling timer is armed at all (`wait_until = resize_at`).
fn plan_wait(
    now: Instant,
    event_driven: bool,
    needs_present: bool,
    active: Instant,
    next_frame: Instant,
    resize_at: Option<Instant>,
) -> WaitPlan {
    if event_driven && !needs_present {
        return WaitPlan { request_redraw: false, next_frame, wait_until: resize_at };
    }
    let (request_redraw, next_frame) = if now >= next_frame {
        let step = if !event_driven && now.duration_since(active) > QUIET_AFTER { QUIET_FRAME } else { FRAME };
        (true, now + step)
    } else {
        (false, next_frame)
    };
    let wait_until = Some(resize_at.map_or(next_frame, |t| t.min(next_frame)));
    WaitPlan { request_redraw, next_frame, wait_until }
}

struct App {
    picture: Arc<Mutex<Picture>>,
    input: Sender<InputMsg>,
    /// Incremented on every pointer-mode transition so stale `Note::Failed` / `Note::PositionTaken` results from an
    /// earlier mode cannot undo a newer capture or handover.
    input_epoch: u64,
    window: Option<Rc<Window>>,
    renderer: Option<metal::Renderer>,
    shown: Option<(u32, u32)>,
    /// Whether the viewer window currently has OS keyboard focus.
    focused: bool,
    /// Absolute, free or captured, and the tablet's liveness.
    handover: Handover,
    /// The Mac cursor is hidden over the picture (absolute mode).
    cursor_hidden: bool,
    /// The pointer's last place in the window (physical pixels), while it is in the window.
    cursor: Option<PhysicalPosition<f64>>,
    keyboard: Keyboard,
    buttons: HashSet<&'static str>,
    motion: (f64, f64),
    scroll: f64,
    next_frame: Instant,
    /// Screen pixels per 100 guest pixels (`--zoom`, then the View menu); `requested_zoom` is `--zoom`, the screen's own
    /// scale when it was not given (known once the window exists).
    zoom: u32,
    requested_zoom: Option<u32>,
    menu: Option<menu::ViewMenu>,
    proxy: EventLoopProxy<Note>,
    /// Last Bochs picture uploaded to the GPU (used only when `mode.present == false` to diff dirty rows).
    last: Vec<u32>,
    drawn: Option<Drawn>,
    /// Texture was updated (or presentation missed a drawable) and needs a Metal render pass.
    needs_present: bool,
    /// When the picture last changed or input last went out (the window then checks at full rate).
    active: Instant,
    gone: Option<Result<String, String>>,
    /// The present object's last header used (its `seq` the last used sequence), and the cursor image of its shape.
    header: Option<Header>,
    cursor_image: Vec<u8>,
    /// The scaled native `NSCursor` made from the guest's cursor image and its picture-scoped tracking area.
    hw_cursor: cursor::CursorManager,
    /// The display takes the window's size once the guest's driver runs: from the driver's first picture on, or once the
    /// user resized the window by hand, the window keeps its size (`sized`), and a resize goes to the guest once
    /// [`RESIZE_DEBOUNCE`] passed since the last one. Before that the window follows the picture, as Bochs' always does.
    resizable: bool,
    sized: bool,
    /// The size the window last got here: when it has another, the user resized it.
    given: Option<PhysicalSize<u32>>,
    /// The picture shown is the guest's driver's (virtio-gpu), not the firmware's or a boot screen's.
    driver: bool,
    resize_at: Option<Instant>,
    resize: Connection,
    /// True while virtio-gpu present mode has an active host wake descriptor (disables 60/20 Hz polling timer).
    present_wake: bool,
    /// Coalescing flag shared with `watch_present_wake`: at most one `Note::Present` in flight at a time.
    wake_pending: Arc<AtomicBool>,
}

impl App {
    fn new(
        picture: Arc<Mutex<Picture>>,
        input: Sender<InputMsg>,
        zoom: Option<u32>,
        resize: Connection,
        proxy: EventLoopProxy<Note>,
        wake_pending: Arc<AtomicBool>,
    ) -> App {
        App {
            picture,
            input,
            input_epoch: 0,
            window: None,
            renderer: None,
            shown: None,
            focused: false,
            handover: Handover::new(),
            cursor_hidden: false,
            cursor: None,
            keyboard: Keyboard::default(),
            buttons: HashSet::new(),
            motion: (0.0, 0.0),
            scroll: 0.0,
            next_frame: Instant::now(),
            zoom: 100,
            requested_zoom: zoom,
            menu: None,
            proxy,
            last: Vec::new(),
            drawn: None,
            needs_present: false,
            active: Instant::now(),
            gone: None,
            header: None,
            cursor_image: Vec::new(),
            hw_cursor: cursor::CursorManager::default(),
            resizable: false,
            given: None,
            driver: false,
            sized: false,
            resize_at: None,
            resize,
            present_wake: false,
            wake_pending,
        }
    }

    fn send(&mut self, event: Value) {
        self.active = Instant::now();
        // Back to full rate at once, so the guest's answer (a typed character's echo) shows within a frame.
        self.next_frame = self.next_frame.min(self.active + FRAME);
        let _ = self.input.send(InputMsg { epoch: self.input_epoch, event });
    }

    fn title(&self) -> String {
        let size = match self.shown {
            Some((w, h)) => format!("{w} x {h} at {}%", self.zoom),
            None => "no picture".into(),
        };
        let hint = match self.handover.mode {
            Pointer::Captured => "Control-Option releases input",
            Pointer::Free => "click to capture input",
            Pointer::Absolute => "absolute pointer",
        };
        format!("{TITLE} — {size} — {hint}")
    }

    fn captured(&self) -> bool {
        self.handover.mode == Pointer::Captured
    }

    fn set_captured(&mut self, on: bool) {
        let Some(w) = self.window.clone() else { return };
        if on {
            self.show_cursor(true);
            if w.set_cursor_grab(CursorGrabMode::Locked).or_else(|_| w.set_cursor_grab(CursorGrabMode::Confined)).is_err() {
                eprintln!("natemu-viewer: cannot capture the mouse on this system");
                return;
            }
            self.input_epoch += 1;
            self.handover.mode = Pointer::Captured;
            self.handover.retry_at = None;
            // Clear any prior tablet routing on the host so captured clicks/scrolls go to the PS/2 mouse immediately
            // even before the user moves the mouse (motion_steps(0, 0) sends no PS/2 bytes).
            self.send(json!({"type": "pointer_motion", "dx": 0, "dy": 0}));
        } else {
            let _ = w.set_cursor_grab(CursorGrabMode::None);
            self.input_epoch += 1;
            self.handover.mode = Pointer::Free;
            self.handover.retry_at = None;
            self.release_keys();
            self.release_buttons();
        }
        self.motion = (0.0, 0.0);
        self.sync_cursor();
        w.set_title(&self.title());
        // Show or hide the GPU-drawn captured cursor right away, even while the guest screen is still.
        w.request_redraw();
    }

    /// Shows or hides the Mac cursor directly when changing grab state.
    fn show_cursor(&mut self, show: bool) {
        if self.cursor_hidden == show {
            if let Some(w) = &self.window {
                w.set_cursor_visible(show);
            }
            self.cursor_hidden = !show;
        }
    }

    /// Rebuilds the scaled native `NSCursor` when shape/scale changed and applies the cursor policy for the current
    /// focus, pointer mode, and whether the pointer is inside the picture (never over letterbox bars or in `Free`).
    fn sync_cursor(&mut self) {
        let Some(window) = self.window.clone() else { return };
        let size = window.inner_size();
        let scale = window.scale_factor();
        let mode = self.picture.lock().unwrap().mode;
        let cursor = mode
            .filter(|m| m.present)
            .and_then(|_| self.header.and_then(|h| h.cursor.visible.then_some(h.cursor)));
        self.hw_cursor.sync_image(cursor, &self.cursor_image, mode, size.width, size.height, scale);
        let (inside, picture_pts) = match mode {
            Some(m) => {
                let (ox, oy, ow, oh) = picture::fit(m.width, m.height, size.width, size.height);
                let picture_pts = (ow > 0 && oh > 0 && scale.is_finite() && scale > 0.0).then_some((
                    f64::from(ox) / scale,
                    f64::from(oy) / scale,
                    f64::from(ow) / scale,
                    f64::from(oh) / scale,
                ));
                let inside = self.cursor.is_some_and(|p| {
                    picture::to_picture(p.x, p.y, m.width, m.height, size.width, size.height)
                        .is_some_and(|(_, _, i)| i)
                });
                (inside, picture_pts)
            }
            None => (false, None),
        };
        self.hw_cursor.apply(
            &window,
            self.focused,
            self.handover.mode,
            inside,
            picture_pts,
            &mut self.cursor_hidden,
        );
    }

    /// Lets go of every key currently held in the guest (and drops unsent Command presses).
    fn release_keys(&mut self) {
        let mut events = Vec::new();
        self.keyboard.release_all(&mut events);
        for e in events {
            self.send(e);
        }
    }

    /// Lets go of the buttons held in the guest.
    fn release_buttons(&mut self) {
        for b in std::mem::take(&mut self.buttons) {
            self.send(json!({"type": "button", "button": b, "pressed": false}));
        }
    }

    /// Applies a hand-over change: `before` is the mode it left. Leaving absolute mode lets the buttons go and shows
    /// the cursor; entering it from capture releases the capture first; landing in free mode releases held keys.
    fn handed_over(&mut self, before: Pointer) {
        let now = self.handover.mode;
        if before == now {
            return;
        }
        if before == Pointer::Captured {
            // Release the capture (and the buttons/keys it held), then take up the mode the hand-over chose.
            self.set_captured(false);
            self.handover.mode = now;
        }
        self.input_epoch += 1;
        if before == Pointer::Absolute {
            self.release_buttons();
        }
        if now == Pointer::Free && !self.handover.tablet_stalled() {
            self.release_keys();
        }
        self.sync_cursor();
        if let Some(w) = &self.window {
            w.set_title(&self.title());
        }
        if now == Pointer::Absolute {
            if let Some(p) = self.cursor {
                self.pointer_at(p, true);
            }
        }
    }

    /// Whether `p` (window pixels) is over the picture.
    fn over_picture(&self, p: PhysicalPosition<f64>) -> bool {
        let (Some(window), Some((mw, mh))) = (self.window.as_ref(), self.picture.lock().unwrap().mode.map(|m| (m.width, m.height))) else {
            return false;
        };
        let size = window.inner_size();
        picture::to_picture(p.x, p.y, mw, mh, size.width, size.height).is_some_and(|(_, _, inside)| inside)
    }

    /// The pointer is at `p` (window pixels): with positions going out, sends where it is on the picture. Over the
    /// picture the Mac cursor takes the scaled guest hardware cursor (or hides if the guest draws its own); outside it
    /// (letterbox, title bar) or in `Free` mode the default Mac arrow shows, and nothing is sent unless a button is
    /// held (then the clamped position, so drags reach the edges) or `force` asks for it.
    fn pointer_at(&mut self, p: PhysicalPosition<f64>, force: bool) {
        self.cursor = Some(p);
        self.sync_cursor();
        if !self.focused || !self.handover.sends_positions(Instant::now()) {
            return;
        }
        let (Some(window), Some((mw, mh))) = (self.window.as_ref(), self.picture.lock().unwrap().mode.map(|m| (m.width, m.height))) else {
            return;
        };
        let size = window.inner_size();
        let Some((fx, fy, inside)) = picture::to_picture(p.x, p.y, mw, mh, size.width, size.height) else { return };
        if inside || force || !self.buttons.is_empty() {
            self.send(json!({"type": "pointer_position", "x": fx, "y": fy}));
        }
    }

    /// Lets go of every key and button this window holds in the guest (focus lost: the releases would go elsewhere).
    fn release_all(&mut self) {
        self.release_keys();
        if self.captured() {
            self.set_captured(false);
        }
        self.release_buttons();
        self.sync_cursor();
    }

    fn key(&mut self, event: &KeyEvent) {
        let PhysicalKey::Code(code) = event.physical_key else { return };
        if !self.focused && self.window.as_ref().is_some_and(|w| w.has_focus()) {
            self.focused = true;
            self.sync_cursor();
        }
        let pressed = event.state == ElementState::Pressed;
        let mut events = Vec::new();
        let disengage = self.keyboard.key(
            code,
            pressed,
            self.focused,
            self.handover.mode,
            self.handover.tablet_stalled(),
            &mut events,
        );
        for e in events {
            self.send(e);
        }
        if disengage {
            self.set_captured(false);
        }
    }

    /// Sends the Command presses held back (see [`Keyboard::key`]): another key or a button follows them.
    fn send_held_meta(&mut self) {
        let mut events = Vec::new();
        self.keyboard.flush_held_meta(&mut events);
        for e in events {
            self.send(e);
        }
    }

    /// Uploads only the changed Bochs rows (or clears to black when the display is off) and presents via Metal.
    fn redraw(&mut self) {
        if self.picture.lock().unwrap().mode.is_some_and(|m| m.present) {
            return self.redraw_present();
        }
        if self.header.take().is_some() {
            if self.hw_cursor.clear() {
                self.sync_cursor();
            }
            self.last.clear();
        }
        let Some(window) = self.window.as_ref() else { return };
        let size = window.inner_size();
        let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else { return };
        let scale = window.scale_factor();
        let captured = self.captured();
        let Some(renderer) = self.renderer.as_mut() else { return };

        let p = self.picture.lock().unwrap();
        let mode = p.mode.filter(|_| p.framebuffer.is_some());
        let frame = Drawn { mode, width: w, height: h, scale_bits: scale.to_bits(), captured };
        match (&p.framebuffer, mode) {
            (Some(fb), Some(mode)) => {
                if renderer.guest_size() != Some((mode.width, mode.height)) {
                    self.last.clear();
                }
                let dirty_rows = fb.update_diff(&mode, &mut self.last);
                drop(p);
                if let Some((y_min, y_max)) = dirty_rows {
                    if renderer.ensure_guest_texture(mode.width, mode.height).is_err() {
                        return;
                    }
                    renderer.upload_packed_rows(mode.width, y_min, y_max, &self.last);
                    self.needs_present = true;
                }
                if !self.needs_present && self.drawn == Some(frame) {
                    return;
                }
                if renderer.present_picture(&mode, None, w.get(), h.get(), scale) {
                    self.active = Instant::now();
                    self.needs_present = false;
                    self.drawn = Some(frame);
                }
            }
            _ => {
                drop(p);
                self.last.clear();
                if !self.needs_present && self.drawn == Some(frame) {
                    return;
                }
                if renderer.present_black(w.get(), h.get(), scale) {
                    self.active = Instant::now();
                    self.needs_present = false;
                    self.drawn = Some(frame);
                } else {
                    self.needs_present = true;
                }
            }
        }
    }

    /// A frame tick on the present object: nothing while `seq` stands still and window/capture state is unchanged;
    /// on resize/scale/capture change re-renders from the persistent Metal texture with no shm copy; on cursor-only
    /// ticks (`flush_seq` unchanged, window unchanged, not captured) only updates the native `NSCursor` and skips both
    /// `replaceRegion` and Metal presentation; on a picture flush uploads only the damaged rectangle and presents.
    fn redraw_present(&mut self) {
        // Clear coalescing flag with a read-modify-write before reading `fb.seq()` for a clean release/acquire edge
        // with `watch_present_wake`'s `swap(true, SeqCst)`.
        self.wake_pending.swap(false, Ordering::SeqCst);
        let Some(window) = self.window.as_ref() else { return };
        let size = window.inner_size();
        let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else { return };
        let scale = window.scale_factor();
        let captured = self.captured();

        let mut p = self.picture.lock().unwrap();
        let Some(fb) = p.framebuffer.as_ref() else { return };
        let offset = p.mode.map_or(0, |m| m.offset);
        let used = self.header;
        if let Some(u) = used.filter(|u| u.seq == fb.seq()) {
            let mode = u.mode(offset);
            let frame = Drawn { mode, width: w, height: h, scale_bits: scale.to_bits(), captured };
            if !self.needs_present && self.drawn == Some(frame) {
                return;
            }
            if let (Some(mode), Some(renderer)) = (mode, self.renderer.as_mut()) {
                if renderer.guest_size() == Some((mode.width, mode.height)) {
                    drop(p);
                    self.sync_cursor();
                    let cursor = u.cursor.visible.then_some(u.cursor);
                    let draw_cursor = captured.then_some(cursor).flatten();
                    if let (Some(c), Some(renderer)) = (draw_cursor, self.renderer.as_mut()) {
                        renderer.upload_cursor(c.shape, &self.cursor_image);
                    }
                    let Some(renderer) = self.renderer.as_mut() else { return };
                    if renderer.present_picture(&mode, draw_cursor, w.get(), h.get(), scale) {
                        self.needs_present = false;
                        self.drawn = Some(frame);
                    } else {
                        self.needs_present = true;
                    }
                    return;
                }
            }
        }

        let shape = used.map_or(u64::MAX, |u| u.cursor.shape);
        let Some(header) = fb.header(shape, &mut self.cursor_image) else { return };
        // Off: the virtio picture is gone; display_changed brings the fallback's mode and descriptor.
        let Some(mode) = header.mode(offset) else { return };
        if !self.last.is_empty() {
            self.last.clear();
            self.last.shrink_to_fit();
        }
        let kept = used.and_then(|u| u.mode(offset));
        let cursor = header.cursor.visible.then_some(header.cursor);
        let prev_cursor_visible = used.is_some_and(|u| u.cursor.visible);
        let frame = Drawn { mode: Some(mode), width: w, height: h, scale_bits: scale.to_bits(), captured };
        let has_tex = self.renderer.as_ref().is_some_and(|r| r.guest_size() == Some((mode.width, mode.height)));
        let cursor_only = header.cursor_only_since(used.as_ref());
        let work = plan_present_work(
            cursor_only,
            has_tex,
            captured,
            self.needs_present,
            self.drawn == Some(frame),
            cursor.is_some(),
            prev_cursor_visible,
        );
        if work.upload_fb {
            let Some(renderer) = self.renderer.as_mut() else { return };
            match header.area(used.map(|u| u.seq), kept.as_ref()).filter(|_| has_tex) {
                Some((_, _, 0, _)) | Some((_, _, _, 0)) => {}
                Some(rect) => renderer.upload_fb_rect(fb, &mode, rect),
                None => {
                    if renderer.ensure_guest_texture(mode.width, mode.height).is_err() {
                        return;
                    }
                    renderer.upload_fb_rect(fb, &mode, (0, 0, mode.width, mode.height));
                }
            }
        }
        // The header is the newer word on the mode: display_changed may still be on its way.
        p.mode = Some(mode);
        drop(p);
        self.header = Some(header);

        let cursor_changed = self.hw_cursor.sync_image(cursor, &self.cursor_image, Some(mode), w.get(), h.get(), scale);
        if cursor_changed || prev_cursor_visible != cursor.is_some() || kept.map(|m| (m.width, m.height)) != Some((mode.width, mode.height)) {
            self.sync_cursor();
        }
        if !work.present {
            if cursor_changed {
                self.active = Instant::now();
            }
            return;
        }

        let Some(renderer) = self.renderer.as_mut() else { return };
        let draw_cursor = captured.then_some(cursor).flatten();
        if let Some(c) = draw_cursor {
            renderer.upload_cursor(c.shape, &self.cursor_image);
        }
        if renderer.present_picture(&mode, draw_cursor, w.get(), h.get(), scale) {
            self.active = Instant::now();
            self.needs_present = false;
            self.drawn = Some(frame);
        } else {
            self.needs_present = true;
        }
    }

    /// A new zoom. With virtio-gpu the window keeps its size and the guest is asked for the size that fills it at the new
    /// zoom; otherwise the window takes the picture's size at it.
    fn set_zoom(&mut self, zoom: u32) {
        // The shortcut's Command press was the window's, never the guest's: its release sends nothing.
        self.keyboard.drop_held_meta();
        if zoom == self.zoom {
            return;
        }
        self.zoom = zoom;
        if let Some(m) = &self.menu {
            m.show(zoom);
        }
        if self.resizable && self.sized {
            self.resize_at = Some(Instant::now());
        } else if let Some(shown) = self.shown {
            self.fit_window(shown);
        }
        if let Some(w) = &self.window {
            w.set_title(&self.title());
        }
        self.sync_cursor();
    }

    /// Gives the window the picture's size at the zoom.
    fn fit_window(&mut self, picture: (u32, u32)) {
        if let Some(w) = &self.window {
            let _ = w.request_inner_size(window_pixels(picture, self.zoom));
            self.given = Some(w.inner_size());
        }
    }

    /// The window's size in guest pixels (at the zoom), sent to the guest once the debounce passed.
    fn send_size(&mut self) {
        let Some(window) = &self.window else { return };
        let max = self.header.map_or((u32::MAX, u32::MAX), |h| h.max);
        let (width, height) = guest_size(window.inner_size(), self.zoom, max);
        if let Err(e) = self.resize.request("set_display_size", Some(json!({"width": width, "height": height}))) {
            eprintln!("natemu-viewer: set_display_size: {e}");
        }
    }
}

impl ApplicationHandler<Note> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = Window::default_attributes().with_title(self.title()).with_inner_size(LogicalSize::new(FIRST_SIZE.0, FIRST_SIZE.1));
        let window = match event_loop.create_window(attrs) {
            Ok(w) => Rc::new(w),
            Err(e) => {
                self.gone = Some(Err(format!("cannot open a window: {e}")));
                return event_loop.exit();
            }
        };
        match metal::Renderer::new(&window) {
            Ok(r) => self.renderer = Some(r),
            Err(e) => {
                self.gone = Some(Err(format!("cannot draw in the window: {e}")));
                return event_loop.exit();
            }
        }
        self.zoom = self.requested_zoom.unwrap_or_else(|| (window.scale_factor() * 100.0).round() as u32);
        window.set_title(&self.title());
        self.focused = window.has_focus();
        window.request_redraw();
        self.given = Some(window.inner_size());
        self.window = Some(window);
        if let Some(shown) = self.shown {
            self.fit_window(shown);
            self.sized |= self.driver;
        } else if self.requested_zoom.is_some() {
            self.fit_window((FIRST_SIZE.0 as u32, FIRST_SIZE.1 as u32));
        }
        if let Some(mtm) = objc2_foundation::MainThreadMarker::new() {
            let proxy = self.proxy.clone();
            let m = menu::ViewMenu::install(mtm, &LEVELS, move |tag| {
                let _ = proxy.send_event(Note::Zoom(tag));
            });
            m.show(self.zoom);
            self.menu = Some(m);
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, note: Note) {
        match note {
            Note::Mode { mode, wake } => {
                if let Some(w) = wake {
                    self.present_wake = w;
                } else if !mode.is_some_and(|m| m.present) {
                    self.present_wake = false;
                }
                let shown = mode.map(|m| (m.width, m.height));
                self.driver = mode.is_some_and(|m| m.present);
                if shown != self.shown {
                    self.shown = shown;
                    // Resizable: the window is the user's from the driver's first picture on (`sized`).
                    if let (Some(size), false) = (shown, self.resizable && self.sized) {
                        self.fit_window(size);
                    }
                    self.sized |= self.driver && self.window.is_some();
                    if let Some(w) = &self.window {
                        w.set_title(&self.title());
                        w.request_redraw();
                    }
                    self.sync_cursor();
                } else if wake.is_some() {
                    if let Some(w) = &self.window {
                        w.request_redraw();
                    }
                }
            }
            Note::Present => {
                self.wake_pending.swap(false, Ordering::SeqCst);
                if self.picture.lock().unwrap().mode.is_some_and(|m| m.present) {
                    self.redraw_present();
                }
            }
            Note::WakeClosed => {
                self.present_wake = false;
                self.next_frame = Instant::now();
            }
            Note::Tablet(live) => {
                let before = self.handover.mode;
                self.handover.tablet(live);
                self.handed_over(before);
            }
            Note::Failed { epoch, code, device, position, mouse } => {
                let before = self.handover.mode;
                match handle_input_failure(self.input_epoch, before, epoch, code, device.as_deref(), position, mouse) {
                    FailureOutcome::Ignore => return,
                    FailureOutcome::ReleaseCapture => {
                        eprintln!("natemu-viewer: the guest is not reading the mouse (no mouse driver?); mouse released");
                        // The mouse just stalled: clear local button state so we do not queue more doomed releases.
                        self.buttons.clear();
                        self.set_captured(false);
                        return;
                    }
                    FailureOutcome::StallTablet => {
                        eprintln!("natemu-viewer: the guest is not draining the tablet; click to capture the mouse");
                        // The tablet just stalled: clear local button state so handed_over does not queue a doomed
                        // button release back into the stalled tablet.
                        self.buttons.clear();
                        self.handover.stalled(Instant::now());
                    }
                    FailureOutcome::RefusePosition => self.handover.position_refused(),
                }
                self.handed_over(before);
            }
            Note::Resizable(on) => self.resizable = on,
            Note::Zoom(tag) => self.set_zoom(zoom_after(self.zoom, tag)),
            Note::PositionTaken { epoch } => {
                if epoch != self.input_epoch {
                    return;
                }
                let before = self.handover.mode;
                self.handover.position_taken(Instant::now());
                self.handed_over(before);
            }
            Note::Gone(end) => {
                self.gone = Some(end);
                event_loop.exit();
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::RedrawRequested => self.redraw(),
            WindowEvent::Resized(_) => {
                self.sized |= self.window.as_ref().is_some_and(|w| self.given.is_some_and(|given| given != w.inner_size()));
                if self.resizable && self.sized {
                    self.resize_at = Some(Instant::now() + RESIZE_DEBOUNCE);
                }
                self.sync_cursor();
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                self.sync_cursor();
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }
            WindowEvent::Focused(true) => {
                self.focused = true;
                self.sync_cursor();
                if self.handover.sends_positions(Instant::now()) {
                    if let Some(p) = self.cursor {
                        self.pointer_at(p, false);
                    }
                }
            }
            WindowEvent::Focused(false) => {
                self.focused = false;
                self.release_all();
            }
            WindowEvent::KeyboardInput { event, is_synthetic: false, .. } => self.key(&event),
            WindowEvent::CursorMoved { position, .. } => self.pointer_at(position, false),
            WindowEvent::CursorLeft { .. } => {
                self.cursor = None;
                self.sync_cursor();
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let os_has_focus = self.window.as_ref().is_some_and(|w| w.has_focus());
                match classify_click(self.focused, os_has_focus, self.handover.mode, state, button) {
                    ClickAction::Ignore => return,
                    ClickAction::RefocusOnly => {
                        if let Some(w) = &self.window {
                            w.focus_window();
                        }
                        self.focused = true;
                        self.sync_cursor();
                        return;
                    }
                    ClickAction::Capture => {
                        if !os_has_focus {
                            if let Some(w) = &self.window {
                                w.focus_window();
                            }
                        }
                        self.focused = true;
                        self.set_captured(true);
                        return;
                    }
                    ClickAction::Forward => {
                        if !self.focused {
                            self.focused = true;
                            self.sync_cursor();
                        }
                    }
                }
                if self.handover.mode == Pointer::Absolute && state == ElementState::Pressed && self.buttons.is_empty() {
                    // A press that starts outside the picture (the black bars) is dropped, so a click there never
                    // hits the guest's edge; its release finds the button not held and sends nothing. One that
                    // starts inside lands where the pointer is; a drag from it is clamped to the edge.
                    match self.cursor.filter(|&p| self.over_picture(p)) {
                        Some(p) => self.pointer_at(p, true),
                        None => return,
                    }
                }
                let name = match button {
                    MouseButton::Left => "left",
                    MouseButton::Right => "right",
                    MouseButton::Middle => "middle",
                    _ => return,
                };
                let pressed = state == ElementState::Pressed;
                let changed = if pressed { self.buttons.insert(name) } else { self.buttons.remove(name) };
                if changed {
                    self.send_held_meta();
                    self.send(json!({"type": "button", "button": name, "pressed": pressed}));
                }
            }
            WindowEvent::MouseWheel { delta, .. } if self.focused && self.handover.mode != Pointer::Free => {
                // winit: positive y scrolls up; send_input: positive dy scrolls down.
                self.scroll += match delta {
                    MouseScrollDelta::LineDelta(_, y) => -y as f64,
                    MouseScrollDelta::PixelDelta(p) => -p.y / PIXELS_PER_STEP,
                };
                let steps = (self.scroll.trunc() as i64).clamp(-MAX_STEP, MAX_STEP);
                if steps != 0 {
                    self.scroll -= steps as f64;
                    self.send_held_meta();
                    self.send(json!({"type": "scroll", "dy": steps}));
                }
            }
            _ => {}
        }
    }

    fn device_event(&mut self, _: &ActiveEventLoop, _: DeviceId, event: DeviceEvent) {
        if let DeviceEvent::MouseMotion { delta: (dx, dy) } = event {
            if !self.focused || !self.captured() {
                return;
            }
            self.motion.0 += dx;
            self.motion.1 += dy;
            let (ix, iy) = (self.motion.0.trunc() as i64, self.motion.1.trunc() as i64);
            if ix != 0 || iy != 0 {
                self.motion.0 -= ix as f64;
                self.motion.1 -= iy as f64;
                let (ix, iy) = (ix.clamp(-MAX_STEP, MAX_STEP), iy.clamp(-MAX_STEP, MAX_STEP));
                self.send(json!({"type": "pointer_motion", "dx": ix, "dy": iy}));
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
        if self.resize_at.is_some_and(|t| now >= t) {
            self.resize_at = None;
            self.send_size();
        }
        let event_driven = self.present_wake && self.picture.lock().unwrap().mode.is_some_and(|m| m.present);
        let plan = plan_wait(now, event_driven, self.needs_present, self.active, self.next_frame, self.resize_at);
        self.next_frame = plan.next_frame;
        if plan.request_redraw {
            if let Some(w) = &self.window {
                w.request_redraw();
            }
        }
        match plan.wait_until {
            Some(wake) => event_loop.set_control_flow(ControlFlow::WaitUntil(wake)),
            None => event_loop.set_control_flow(ControlFlow::Wait),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_serving_thread_is_above_the_vcpus() {
        unsafe extern "C" {
            fn qos_class_self() -> libc::qos_class_t;
        }
        let (tx, rx) = channel();
        serve(move || tx.send(unsafe { qos_class_self() } as u32).unwrap());
        assert_eq!(rx.recv().unwrap(), libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE as u32);
    }

    #[test]
    fn zoom_steps_through_the_levels() {
        assert_eq!(zoom_after(200, menu::ZOOM_IN), 300);
        assert_eq!(zoom_after(200, menu::ZOOM_OUT), 150);
        assert_eq!(zoom_after(400, menu::ZOOM_IN), 400, "the last level stays");
        assert_eq!(zoom_after(50, menu::ZOOM_OUT), 50);
        assert_eq!(zoom_after(120, menu::ZOOM_IN), 150, "a --zoom between levels steps to the next one");
        assert_eq!(zoom_after(120, menu::ZOOM_OUT), 100);
        assert_eq!(zoom_after(30, 100), 100, "Actual Size");
        assert_eq!(zoom("150%"), Ok(150));
        assert!(zoom("20").is_err() && zoom("401").is_err() && zoom("1.5").is_err());
    }

    /// 100%: a guest pixel per screen pixel; the window and the guest size are inverse (up to rounding and the bounds).
    #[test]
    fn zoom_sizes_the_window_and_the_guest() {
        assert_eq!(window_pixels((1280, 800), 100), PhysicalSize::new(1280, 800));
        assert_eq!(window_pixels((1280, 800), 200), PhysicalSize::new(2560, 1600));
        assert_eq!(window_pixels((1024, 768), 75), PhysicalSize::new(768, 576));
        let max = (3840, 2160);
        assert_eq!(guest_size(PhysicalSize::new(2560, 1600), 100, max), (2560, 1600));
        assert_eq!(guest_size(PhysicalSize::new(2560, 1600), 200, max), (1280, 800));
        assert_eq!(guest_size(PhysicalSize::new(2560, 1600), 150, max), (1707, 1067));
        assert_eq!(guest_size(PhysicalSize::new(5120, 2880), 50, max), (3840, 2160), "clamped to the display's largest");
        assert_eq!(guest_size(PhysicalSize::new(40, 40), 100, max), (64, 64));
        for zoom in LEVELS {
            assert_eq!(guest_size(window_pixels((1280, 800), zoom), zoom, max), (1280, 800), "{zoom}%");
        }
    }

    #[test]
    fn motion_merges_until_another_event_or_the_bound() {
        let msg = |epoch: u64, event: Value| InputMsg { epoch, event };
        let m = |dx: i64, dy: i64| json!({"type": "pointer_motion", "dx": dx, "dy": dy});
        let click = json!({"type": "button", "button": "left", "pressed": true});
        let batches = prepare_batches(vec![
            msg(1, m(1, 2)),
            msg(1, m(3, -1)),
            msg(1, click.clone()),
            msg(1, m(5, 5)),
            msg(1, m(MAX_STEP, 0)),
        ]);
        assert_eq!(batches, vec![Batch { epoch: 1, is_key: false, events: vec![m(4, 1), click, m(5, 5), m(MAX_STEP, 0)] }]);
    }

    #[test]
    fn positions_merge_to_the_last_and_split_by_epoch_and_device_class() {
        let msg = |epoch: u64, event: Value| InputMsg { epoch, event };
        let p = |x: f64| json!({"type": "pointer_position", "x": x, "y": 0.5});
        let k = json!({"type": "key", "code": "KeyA", "pressed": true});
        let click = json!({"type": "button", "button": "left", "pressed": true});
        let batches = prepare_batches(vec![
            msg(1, p(0.1)),
            msg(1, p(0.2)),
            msg(1, click.clone()),
            msg(1, k.clone()),
            msg(1, p(0.3)),
            msg(2, p(0.4)),
        ]);
        assert_eq!(
            batches,
            vec![
                Batch { epoch: 1, is_key: false, events: vec![p(0.2), click] },
                Batch { epoch: 1, is_key: true, events: vec![k] },
                Batch { epoch: 1, is_key: false, events: vec![p(0.3)] },
                Batch { epoch: 2, is_key: false, events: vec![p(0.4)] },
            ]
        );
    }

    #[test]
    fn stall_suppression_drops_same_epoch_same_class_and_keeps_recovery_events() {
        let t0 = Instant::now();
        let mut sup = StallSuppression::default();
        sup.record_stall(1, false, t0);
        // Same epoch & mouse class suppressed during quiet window; keys and newer epochs (click-to-capture) pass through!
        assert!(sup.is_suppressed(1, false, t0 + Duration::from_millis(500)));
        assert!(!sup.is_suppressed(1, true, t0 + Duration::from_millis(500)), "keyboard not suppressed by mouse stall");
        assert!(!sup.is_suppressed(2, false, t0 + Duration::from_millis(500)), "newer epoch (captured) not suppressed");
        assert!(!sup.is_suppressed(1, false, t0 + MOUSE_QUIET), "expires after MOUSE_QUIET");

        let msg = |epoch: u64, event: Value| InputMsg { epoch, event };
        let click = json!({"type": "button", "button": "left", "pressed": true});
        let key = json!({"type": "key", "code": "Enter", "pressed": true});
        let motion0 = json!({"type": "pointer_motion", "dx": 0, "dy": 0});
        let kept = retain_after_stall(
            vec![msg(1, click.clone()), msg(1, key.clone()), msg(2, motion0.clone()), msg(2, click.clone())],
            1,
            false,
        );
        assert_eq!(kept, vec![msg(1, key), msg(2, motion0), msg(2, click)]);
    }

    #[test]
    fn stale_failure_from_prior_epoch_never_kicks_out_of_capture() {
        // Tablet stalled at epoch 1 -> user clicked to capture (epoch 2). Late -32003 from epoch 1 is ignored!
        assert_eq!(
            handle_input_failure(2, Pointer::Captured, 1, -32003, None, true, true),
            FailureOutcome::Ignore
        );
        // A fresh -32003 at the current Captured epoch 2 does release capture.
        assert_eq!(
            handle_input_failure(2, Pointer::Captured, 2, -32003, None, false, true),
            FailureOutcome::ReleaseCapture
        );
        // A pure-key -32003 (mouse=false) at Absolute epoch 1 does not stall the tablet.
        assert_eq!(
            handle_input_failure(1, Pointer::Absolute, 1, -32003, None, false, false),
            FailureOutcome::Ignore
        );
        // A tablet click/scroll -32003 at Absolute epoch 1 stalls the tablet.
        assert_eq!(
            handle_input_failure(1, Pointer::Absolute, 1, -32003, None, true, true),
            FailureOutcome::StallTablet
        );
        // A -32001 naming tablet at current epoch refuses position.
        assert_eq!(
            handle_input_failure(1, Pointer::Absolute, 1, -32001, Some("tablet"), true, false),
            FailureOutcome::RefusePosition
        );
    }

    #[test]
    fn click_refocuses_and_captures_even_when_focused_flag_was_stale() {
        // Stale self.focused=false when OS window IS focused: left-click in Free captures; click in Absolute forwards.
        assert_eq!(
            classify_click(false, true, Pointer::Free, ElementState::Pressed, MouseButton::Left),
            ClickAction::Capture
        );
        assert_eq!(
            classify_click(false, true, Pointer::Absolute, ElementState::Pressed, MouseButton::Left),
            ClickAction::Forward
        );
        // Unfocused window: left-click in Free focuses + captures; click in Absolute refocuses without clicking guest UI.
        assert_eq!(
            classify_click(false, false, Pointer::Free, ElementState::Pressed, MouseButton::Left),
            ClickAction::Capture
        );
        assert_eq!(
            classify_click(false, false, Pointer::Absolute, ElementState::Pressed, MouseButton::Left),
            ClickAction::RefocusOnly
        );
        // Stray button release while unfocused does nothing.
        assert_eq!(
            classify_click(false, false, Pointer::Free, ElementState::Released, MouseButton::Left),
            ClickAction::Ignore
        );
        assert_eq!(
            classify_click(false, false, Pointer::Absolute, ElementState::Released, MouseButton::Left),
            ClickAction::Ignore
        );
    }

    /// The hand-over rules: live goes absolute (from capture too), not live or a refused position goes free, a stall
    /// goes free for ABSOLUTE_RETRY, after which positions go out again and the first one taken returns to absolute.
    #[test]
    fn hand_over_between_absolute_and_capture() {
        let t0 = Instant::now();
        let mut h = Handover::new();
        assert_eq!(h.mode, Pointer::Free);
        assert!(!h.sends_positions(t0));
        h.tablet(true);
        assert_eq!(h.mode, Pointer::Absolute);
        assert!(h.sends_positions(t0));
        h.tablet(false);
        assert_eq!(h.mode, Pointer::Free);
        h.mode = Pointer::Captured;
        h.tablet(true);
        assert_eq!(h.mode, Pointer::Absolute, "live releases a capture");
        h.position_refused();
        assert_eq!((h.mode, h.tablet_live), (Pointer::Free, false));
        h.position_taken(t0 + ABSOLUTE_RETRY);
        assert_eq!(h.mode, Pointer::Free, "no retry without a stall");
        // A stall: free (tablet_stalled = true so keyboard stays usable while focused); no positions until the
        // interval passed; then the first one taken goes absolute.
        h.tablet(true);
        assert!(!h.tablet_stalled());
        h.stalled(t0);
        assert_eq!(h.mode, Pointer::Free);
        assert!(h.tablet_stalled());
        assert!(!h.sends_positions(t0 + Duration::from_secs(9)));
        h.position_taken(t0 + Duration::from_secs(9));
        assert_eq!(h.mode, Pointer::Free, "an answer before the interval does not count");
        assert!(h.sends_positions(t0 + ABSOLUTE_RETRY));
        h.position_taken(t0 + ABSOLUTE_RETRY);
        assert_eq!(h.mode, Pointer::Absolute);
        assert!(!h.tablet_stalled());
        // A stall, then tablet_changed live: absolute at once.
        h.stalled(t0);
        assert!(h.tablet_stalled());
        h.tablet(true);
        assert_eq!(h.mode, Pointer::Absolute);
        assert!(!h.tablet_stalled());
        // A stall while captured changes nothing here (the window lets the capture go).
        h.mode = Pointer::Captured;
        h.stalled(t0);
        assert_eq!(h.mode, Pointer::Captured);
        assert!(!h.tablet_stalled());
    }

    #[test]
    fn a_failed_request_resends_its_final_releases() {
        let k = |code: &str, pressed: bool| json!({"type": "key", "code": code, "pressed": pressed});
        let b = |pressed: bool| json!({"type": "button", "button": "left", "pressed": pressed});
        let motion = json!({"type": "pointer_motion", "dx": 1, "dy": 0});
        let batch = [k("KeyB", true), motion, k("ShiftLeft", false), b(true), k("KeyA", false), b(false), k("KeyB", false), k("KeyA", true)];
        assert_eq!(final_releases(&batch), vec![k("KeyB", false), k("ShiftLeft", false), b(false)]);
    }

    #[test]
    fn keyboard_gates_unfocused_and_disengaged_and_releases_on_transition() {
        let k = |code: &str, pressed: bool| json!({"type": "key", "code": code, "pressed": pressed});
        let mut kb = Keyboard::default();
        let mut out = Vec::new();

        // Unfocused: nothing forwarded in any pointer mode (including tablet_stalled).
        for mode in [Pointer::Free, Pointer::Captured, Pointer::Absolute] {
            for stalled in [false, true] {
                assert!(!kb.key(KeyCode::KeyA, true, false, mode, stalled, &mut out));
                assert!(!kb.key(KeyCode::KeyA, false, false, mode, stalled, &mut out));
            }
        }
        assert!(out.is_empty());

        // Focused but explicitly disengaged (Pointer::Free, tablet_stalled=false): nothing forwarded.
        assert!(!kb.key(KeyCode::KeyA, true, true, Pointer::Free, false, &mut out));
        assert!(!kb.key(KeyCode::KeyA, false, true, Pointer::Free, false, &mut out));
        assert!(out.is_empty());

        // Focused + temporary tablet-stall fallback (Pointer::Free, tablet_stalled=true): PS/2 keyboard stays usable.
        assert!(!kb.key(KeyCode::KeyA, true, true, Pointer::Free, true, &mut out));
        assert!(!kb.key(KeyCode::KeyA, false, true, Pointer::Free, true, &mut out));
        assert_eq!(out, vec![k("KeyA", true), k("KeyA", false)]);
        out.clear();

        // Focused + Absolute: keys forwarded; release_all releases held keys and drops unsent Command.
        assert!(!kb.key(KeyCode::KeyA, true, true, Pointer::Absolute, false, &mut out));
        assert!(!kb.key(KeyCode::SuperLeft, true, true, Pointer::Absolute, false, &mut out));
        assert_eq!(out, vec![k("KeyA", true)]);
        out.clear();
        kb.release_all(&mut out);
        assert_eq!(out, vec![k("KeyA", false)], "held key released, unsent MetaLeft dropped");
        out.clear();
        // Stray release while unfocused after losing focus does nothing.
        assert!(!kb.key(KeyCode::KeyA, false, false, Pointer::Absolute, false, &mut out));
        assert!(out.is_empty());

        // Focused + Captured: Control-Option disengages and release_all releases the remaining held modifier.
        assert!(!kb.key(KeyCode::ControlLeft, true, true, Pointer::Captured, false, &mut out));
        assert!(!kb.key(KeyCode::AltLeft, true, true, Pointer::Captured, false, &mut out));
        assert!(kb.key(KeyCode::AltLeft, false, true, Pointer::Captured, false, &mut out), "Control-Option disengages");
        assert_eq!(out, vec![k("ControlLeft", true), k("AltLeft", true), k("AltLeft", false)]);
        out.clear();
        // Caller disengages -> releases remaining held ControlLeft so it never sticks in the guest.
        kb.release_all(&mut out);
        assert_eq!(out, vec![k("ControlLeft", false)]);
        out.clear();
        // Subsequent release of ControlLeft or typing while disengaged (Pointer::Free, tablet_stalled=false) is ignored.
        assert!(!kb.key(KeyCode::ControlLeft, false, true, Pointer::Free, false, &mut out));
        assert!(!kb.key(KeyCode::KeyB, true, true, Pointer::Free, false, &mut out));
        assert!(out.is_empty());

        // Control-Alt-Delete while captured does NOT disengage.
        assert!(!kb.key(KeyCode::ControlLeft, true, true, Pointer::Captured, false, &mut out));
        assert!(!kb.key(KeyCode::AltLeft, true, true, Pointer::Captured, false, &mut out));
        assert!(!kb.key(KeyCode::Delete, true, true, Pointer::Captured, false, &mut out));
        assert!(!kb.key(KeyCode::Delete, false, true, Pointer::Captured, false, &mut out));
        assert!(!kb.key(KeyCode::AltLeft, false, true, Pointer::Captured, false, &mut out));
        assert!(!kb.key(KeyCode::ControlLeft, false, true, Pointer::Captured, false, &mut out));
    }

    #[test]
    fn present_work_skips_fb_upload_and_present_on_cursor_only_ticks() {
        // Cursor-only tick in Absolute/Free with unchanged window & texture: skip both replaceRegion and present.
        assert_eq!(
            plan_present_work(true, true, false, false, true, true, true),
            PresentWork { upload_fb: false, present: false }
        );
        // Cursor-only tick when window resized or scale changed: skip shm upload, still re-present guest texture.
        assert_eq!(
            plan_present_work(true, true, false, false, false, true, true),
            PresentWork { upload_fb: false, present: true }
        );
        // Cursor-only tick in Captured mode with visible cursor: skip shm upload, present updated cursor quad.
        assert_eq!(
            plan_present_work(true, true, true, false, true, true, true),
            PresentWork { upload_fb: false, present: true }
        );
        // Cursor-only tick in Captured mode when cursor just hid: skip shm upload, present to erase cursor quad.
        assert_eq!(
            plan_present_work(true, true, true, false, true, false, true),
            PresentWork { upload_fb: false, present: true }
        );
        // Cursor-only tick in Captured mode when cursor stayed hidden and window unchanged: skip both.
        assert_eq!(
            plan_present_work(true, true, true, false, true, false, false),
            PresentWork { upload_fb: false, present: false }
        );
        // Picture flush (flush_seq moved) or missing texture: upload framebuffer and present.
        assert_eq!(
            plan_present_work(false, true, false, false, true, true, true),
            PresentWork { upload_fb: true, present: true }
        );
        assert_eq!(
            plan_present_work(true, false, false, false, true, true, true),
            PresentWork { upload_fb: true, present: true }
        );
    }

    #[test]
    fn wait_plan_eliminates_polling_under_event_wake_and_preserves_bochs_and_retry() {
        let now = Instant::now();
        let active = now - Duration::from_secs(5);
        // Event-driven virtio-gpu with no missed drawable and no pending resize -> Wait forever (0 idle wakeups).
        let p = plan_wait(now, true, false, active, now, None);
        assert!(!p.request_redraw);
        assert_eq!(p.wait_until, None);
        // Event-driven virtio-gpu with resize debounce pending -> WaitUntil(resize_at), no redraw timer.
        let resize = now + Duration::from_millis(120);
        let p = plan_wait(now, true, false, active, now, Some(resize));
        assert!(!p.request_redraw);
        assert_eq!(p.wait_until, Some(resize));
        // Event-driven virtio-gpu with missed drawable (`needs_present`) -> retries at FRAME rate until presented.
        let p = plan_wait(now, true, true, active, now, None);
        assert!(p.request_redraw);
        assert_eq!(p.wait_until, Some(now + FRAME));
        // Bochs fallback (event_driven = false): 60 Hz when active, 20 Hz when quiet > QUIET_AFTER.
        let p_active = plan_wait(now, false, false, now, now, None);
        assert!(p_active.request_redraw);
        assert_eq!(p_active.wait_until, Some(now + FRAME));
        let p_quiet = plan_wait(now, false, false, active, now, None);
        assert!(p_quiet.request_redraw);
        assert_eq!(p_quiet.wait_until, Some(now + QUIET_FRAME));
    }

    #[test]
    fn present_wake_thread_coalesces_bursts_and_exits_on_eof() {
        use std::io::Write;
        let (mut host_tx, viewer_rx) = UnixStream::pair().unwrap();
        let (stop_tx, stop_rx) = UnixStream::pair().unwrap();
        let pending = Arc::new(AtomicBool::new(false));
        let (wake_tx, wake_rx) = channel();
        let (eof_tx, eof_rx) = channel();
        let p = pending.clone();
        let t = std::thread::spawn(move || {
            watch_present_wake(
                OwnedFd::from(viewer_rx),
                stop_rx,
                p,
                move || wake_tx.send(()).is_ok(),
                move || {
                    let _ = eof_tx.send(());
                },
            );
        });

        // A burst of 100 writes while `pending` stays true coalesces to a single wake notification.
        host_tx.write_all(&[1u8; 100]).unwrap();
        wake_rx.recv_timeout(Duration::from_millis(500)).expect("initial wake");
        assert!(wake_rx.recv_timeout(Duration::from_millis(40)).is_err(), "burst coalesced while pending");

        // Clearing `pending` (as redraw_present does) allows the next publication to wake immediately.
        pending.swap(false, Ordering::SeqCst);
        let t0 = Instant::now();
        host_tx.write_all(&[1]).unwrap();
        wake_rx.recv_timeout(Duration::from_millis(500)).expect("second wake");
        assert!(t0.elapsed() < Duration::from_millis(100));

        // Closing the host write end triggers `on_eof` and exits cleanly.
        drop(host_tx);
        eof_rx.recv_timeout(Duration::from_millis(500)).expect("eof signaled");
        drop(stop_tx);
        t.join().unwrap();

        // Dropping `stop_tx` (as `WakeGuard::drop` does) wakes `poll` via POLLHUP and exits without `on_eof`.
        let (_host_tx2, viewer_rx2) = UnixStream::pair().unwrap();
        let (stop_tx2, stop_rx2) = UnixStream::pair().unwrap();
        let (eof_tx2, eof_rx2) = channel();
        let t2 = std::thread::spawn(move || {
            watch_present_wake(
                OwnedFd::from(viewer_rx2),
                stop_rx2,
                Arc::new(AtomicBool::new(false)),
                || true,
                move || {
                    let _ = eof_tx2.send(());
                },
            );
        });
        drop(stop_tx2);
        t2.join().unwrap();
        assert!(eof_rx2.try_recv().is_err(), "stopping via stop_tx close does not fire on_eof");
    }

    #[test]
    fn same_kind_wake_survives_transient_present_disabled_present() {
        let present = Mode { width: 1024, height: 768, stride: 15360, offset: 65536, big_endian: false, present: true };
        let bochs = Mode { width: 1024, height: 768, stride: 4096, offset: 0, big_endian: false, present: false };
        // Transient `present -> disabled`: keep wake guard alive while reporting wake inactive during blanking.
        assert_eq!(same_kind_wake_transition(None, Some(present), true), (true, false));
        // Re-enable `disabled -> present`: guard is still alive -> event-driven wake resumes immediately!
        assert_eq!(same_kind_wake_transition(Some(present), Some(present), true), (true, true));
        // Resize `present -> present`: stays active.
        assert_eq!(same_kind_wake_transition(Some(present), Some(present), true), (true, true));
        // If wake thread previously closed (EOF), do not report wake active.
        assert_eq!(same_kind_wake_transition(Some(present), Some(present), false), (true, false));
        // Bochs mode drops any wake guard and keeps wake off.
        assert_eq!(same_kind_wake_transition(Some(bochs), Some(bochs), true), (false, false));
        assert_eq!(same_kind_wake_transition(None, Some(bochs), true), (false, false));
    }
}
