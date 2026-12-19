//! The window (macOS): see the crate root.
use crate::{audio, control, keys, menu, picture};
use control::{Connection, describe_error};
use picture::{Framebuffer, Header, Mode};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{DeviceEvent, DeviceId, ElementState, KeyEvent, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::PhysicalKey;
use winit::window::{CursorGrabMode, CustomCursor, Window, WindowId};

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
enum Pointer {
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
    /// The mode changed (or the framebuffer was mapped): resize the window to it.
    Mode(Option<Mode>),
    /// The run ended (`Ok`: natemu stopped, the reason) or the viewer cannot go on (`Err`): say so and exit.
    Gone(Result<String, String>),
    /// The tablet's liveness changed (or was first learnt).
    Tablet(bool),
    /// A `send_input` failed with `code` (for -32001, the device named in `data`); it held a position (`position`) or
    /// a button, wheel or motion event (`mouse`).
    Failed { code: i64, device: Option<String>, position: bool, mouse: bool },
    /// A `send_input` with a position was answered `{}`.
    PositionTaken,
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

/// `Ok(Some(why))` when the VM stopped, `Ok(None)` when the window was closed, `Err` when the viewer could not go on.
fn run(args: &Args) -> Result<Option<String>, String> {
    let socket = &args.socket;
    let what = |e: std::io::Error| format!("control socket {}: {e}", socket.display());
    let display = Connection::open(socket).map_err(what)?;
    let resize = display.try_clone().map_err(what)?.ids_from(RESIZE_IDS);
    let input = Connection::open(socket).map_err(what)?;
    let sound = Connection::open(socket).map_err(what)?;
    std::thread::spawn(move || {
        if let Err(e) = play_audio(sound) {
            eprintln!("natemu-viewer: audio: {e}; no sound");
        }
    });

    let event_loop = EventLoop::<Note>::with_user_event().build().map_err(|e| e.to_string())?;
    let picture = Arc::new(Mutex::new(Picture::default()));
    let proxy = event_loop.create_proxy();
    {
        let picture = picture.clone();
        std::thread::spawn(move || {
            let end = follow_display(display, &picture, &proxy);
            let _ = proxy.send_event(Note::Gone(end));
        });
    }
    let (tx, rx) = channel();
    let input_proxy = event_loop.create_proxy();
    std::thread::spawn(move || {
        if let Err(e) = send_input(input, rx, input_proxy) {
            eprintln!("natemu-viewer: input connection: {e}; keyboard and mouse no longer reach the guest");
        }
    });

    let mut app = App::new(picture, tx, args.zoom, resize, event_loop.create_proxy());
    event_loop.run_app(&mut app).map_err(|e| e.to_string())?;
    app.gone.transpose()
}

/// The display connection: map the framebuffer once the guest shows a picture, then follow its mode. Returns the
/// reason natemu stopped (`Ok`), or why the viewer cannot go on.
///
/// natemu computes an answer on the client's reader thread and announces mode changes from another, so a
/// `display_changed` can arrive before the answer to a `framebuffer` asked earlier, with the answer's mode (or its
/// -32004) already stale. A change seen while the request is pending therefore asks again once the answer is in.
fn follow_display(mut c: Connection, picture: &Mutex<Picture>, proxy: &EventLoopProxy<Note>) -> Result<String, String> {
    let io = |e: std::io::Error| format!("display connection: {e}");
    // The tablet's liveness at connect; `tablet_changed` (on this connection) follows it.
    let status = c.request("query_status", None).map_err(io)?;
    let mut pending = Some(c.request("framebuffer", None).map_err(io)?);
    let mut changed_while_pending = false;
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
                let size = result.get("size").and_then(Value::as_u64).ok_or("`framebuffer` answer without size")?;
                let fb = Framebuffer::map(&fd, size).map_err(|e| format!("mapping the framebuffer: {e}"))?;
                let mode = Mode::parse(result);
                let mut p = picture.lock().unwrap();
                p.framebuffer = Some(fb);
                p.mode = mode;
                p.kind = mode;
                drop(p);
                let _ = proxy.send_event(Note::Mode(mode));
            } else if let Some(err) = msg.get("error") {
                match err.get("code").and_then(Value::as_i64) {
                    // The guest shows no picture yet: wait for display_changed.
                    Some(-32004) => {}
                    Some(-32001) => return Err("this VM has no display (`[display]` in its configuration)".into()),
                    _ => return Err(format!("framebuffer: {}", describe_error(err))),
                }
            }
            if std::mem::take(&mut changed_while_pending) {
                pending = Some(c.request("framebuffer", None).map_err(io)?);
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
                    drop(p);
                    let _ = proxy.send_event(Note::Mode(mode));
                } else if mode.is_some() {
                    drop(p);
                    pending = Some(c.request("framebuffer", None).map_err(io)?);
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

/// The input connection: send what the window queued, one `send_input` at a time, waiting for each answer, so input
/// piles up here (where pointer motion merges) rather than in natemu. A reader thread drains the connection all the
/// time: natemu sends every client its notifications and disconnects one that does not read them within a second.
///
/// When a request fails, natemu has dropped its events from the first one the guest did not take, so a release among
/// them never reached the guest and the key would stay held: the releases of that request are sent again on their own
/// (a release of something not held changes nothing). Every failure goes to the window ([`Note::Failed`]), which
/// decides: with the mouse captured, -32003 lets it go, since the keyboard and mouse share one queue (as on a real
/// 8042) and mouse bytes a guest never reads (no mouse driver) would hold up every key after them; in absolute mode
/// -32003 (the tablet not drained) or -32001 on a position (no tablet driver) leave absolute mode.
fn send_input(c: Connection, rx: Receiver<Value>, proxy: EventLoopProxy<Note>) -> std::io::Result<()> {
    let (answers_tx, answers) = channel();
    let mut reader = c.try_clone()?;
    std::thread::spawn(move || {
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
    let mut quiet_until = Instant::now();
    while let Ok(first) = rx.recv() {
        let mut events: Vec<Value> = std::iter::once(first).chain(rx.try_iter()).collect();
        if Instant::now() < quiet_until {
            events.retain(|e| !is_mouse_motion(e));
        }
        for batch in merge_motion(events).chunks(EVENTS_PER_REQUEST) {
            let batch: Vec<Value> = if Instant::now() < quiet_until {
                batch.iter().filter(|e| !is_mouse_motion(e)).cloned().collect()
            } else {
                batch.to_vec()
            };
            if batch.is_empty() {
                continue;
            }
            let position = batch.iter().any(|e| e["type"] == "pointer_position");
            let Some(err) = call(&batch)? else {
                if position {
                    let _ = proxy.send_event(Note::PositionTaken);
                }
                continue;
            };
            eprintln!("natemu-viewer: send_input: {}", describe_error(&err));
            let code = err.get("code").and_then(Value::as_i64).unwrap_or(0);
            let mouse = batch.iter().any(|e| e["type"] != "key" && e["type"] != "pointer_position");
            if code == -32003 && mouse {
                quiet_until = Instant::now() + MOUSE_QUIET;
            }
            let device = err.pointer("/data/device").and_then(Value::as_str).map(str::to_owned);
            let _ = proxy.send_event(Note::Failed { code, device, position, mouse });
            let releases = final_releases(&batch);
            if !releases.is_empty() {
                if let Some(err) = call(&releases)? {
                    eprintln!("natemu-viewer: send_input (releases): {}", describe_error(&err));
                }
            }
        }
    }
    Ok(())
}

fn is_mouse_motion(e: &Value) -> bool {
    e["type"] == "pointer_motion" || e["type"] == "scroll"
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

/// Adjacent `pointer_motion` events as one (within the per-event bound), adjacent `pointer_position` events as the last.
fn merge_motion(events: Vec<Value>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::with_capacity(events.len());
    for e in events {
        if e["type"] == "pointer_position" {
            if let Some(last) = out.last_mut().filter(|l| l["type"] == "pointer_position") {
                *last = e;
                continue;
            }
        }
        if e["type"] == "pointer_motion" {
            if let Some(last) = out.last_mut().filter(|l| l["type"] == "pointer_motion") {
                let dx = last["dx"].as_i64().unwrap_or(0) + e["dx"].as_i64().unwrap_or(0);
                let dy = last["dy"].as_i64().unwrap_or(0) + e["dy"].as_i64().unwrap_or(0);
                if dx.abs() <= MAX_STEP && dy.abs() <= MAX_STEP {
                    *last = json!({"type": "pointer_motion", "dx": dx, "dy": dy});
                    continue;
                }
            }
        }
        out.push(e);
    }
    out
}

struct App {
    picture: Arc<Mutex<Picture>>,
    input: Sender<Value>,
    window: Option<Rc<Window>>,
    surface: Option<softbuffer::Surface<Rc<Window>, Rc<Window>>>,
    shown: Option<(u32, u32)>,
    /// Absolute, free or captured, and the tablet's liveness.
    handover: Handover,
    /// The Mac cursor is hidden over the picture (absolute mode).
    cursor_hidden: bool,
    /// The pointer's last place in the window (physical pixels), while it is in the window.
    cursor: Option<PhysicalPosition<f64>>,
    /// Control and Option are down together with nothing else since (a release of either lets the mouse go).
    release_armed: bool,
    keys: HashSet<&'static str>,
    /// Command (the guest's Windows or Super key) pressed with nothing else since: not yet sent (see [`App::key`]).
    meta_held: HashSet<&'static str>,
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
    /// The picture copied for this frame, and the one last presented with its mode and window size.
    copy: Vec<u32>,
    last: Vec<u32>,
    drawn: Option<(Option<Mode>, NonZeroU32, NonZeroU32)>,
    /// When the picture last changed or input last went out (the window then checks at full rate).
    active: Instant,
    gone: Option<Result<String, String>>,
    /// The present object's last header used (its `seq` the last used sequence), and the cursor image of its shape.
    header: Option<Header>,
    cursor_image: Vec<u8>,
    /// The Mac pointer made from the guest's cursor image, and the shape it shows.
    mac_cursor: Option<(u64, CustomCursor)>,
    /// The display takes the window's size: after the first mode the window keeps the user's size, and a resize goes to
    /// the guest once [`RESIZE_DEBOUNCE`] passed since the last one.
    resizable: bool,
    sized: bool,
    resize_at: Option<Instant>,
    resize: Connection,
}

impl App {
    fn new(picture: Arc<Mutex<Picture>>, input: Sender<Value>, zoom: Option<u32>, resize: Connection, proxy: EventLoopProxy<Note>) -> App {
        App {
            picture,
            input,
            window: None,
            surface: None,
            shown: None,
            handover: Handover::new(),
            cursor_hidden: false,
            cursor: None,
            release_armed: false,
            keys: HashSet::new(),
            meta_held: HashSet::new(),
            buttons: HashSet::new(),
            motion: (0.0, 0.0),
            scroll: 0.0,
            next_frame: Instant::now(),
            zoom: 100,
            requested_zoom: zoom,
            menu: None,
            proxy,
            copy: Vec::new(),
            last: Vec::new(),
            drawn: None,
            active: Instant::now(),
            gone: None,
            header: None,
            cursor_image: Vec::new(),
            mac_cursor: None,
            resizable: false,
            sized: false,
            resize_at: None,
            resize,
        }
    }

    fn send(&mut self, event: Value) {
        self.active = Instant::now();
        // Back to full rate at once, so the guest's answer (a typed character's echo) shows within a frame.
        self.next_frame = self.next_frame.min(self.active + FRAME);
        let _ = self.input.send(event);
    }

    fn title(&self) -> String {
        let size = match self.shown {
            Some((w, h)) => format!("{w} x {h} at {}%", self.zoom),
            None => "no picture".into(),
        };
        let hint = match self.handover.mode {
            Pointer::Captured => "Control-Option releases the mouse",
            Pointer::Free => "click to capture the mouse",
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
            w.set_cursor_visible(false);
        } else {
            let _ = w.set_cursor_grab(CursorGrabMode::None);
            w.set_cursor_visible(true);
            for b in std::mem::take(&mut self.buttons) {
                self.send(json!({"type": "button", "button": b, "pressed": false}));
            }
        }
        self.handover.mode = if on { Pointer::Captured } else { Pointer::Free };
        self.motion = (0.0, 0.0);
        w.set_title(&self.title());
    }

    /// Shows or hides the Mac cursor (absolute mode hides it over the picture: the guest draws its own).
    fn show_cursor(&mut self, show: bool) {
        if self.cursor_hidden == show {
            if let Some(w) = &self.window {
                w.set_cursor_visible(show);
            }
            self.cursor_hidden = !show;
        }
    }

    /// Lets go of the buttons held in absolute mode.
    fn release_buttons(&mut self) {
        for b in std::mem::take(&mut self.buttons) {
            self.send(json!({"type": "button", "button": b, "pressed": false}));
        }
    }

    /// Applies a hand-over change: `before` is the mode it left. Leaving absolute mode lets the buttons go and shows
    /// the cursor; entering it from capture releases the capture first.
    fn handed_over(&mut self, before: Pointer) {
        let now = self.handover.mode;
        if before == now {
            return;
        }
        if before == Pointer::Captured {
            // Release the capture (and the buttons it held), then take up the mode the hand-over chose.
            self.set_captured(false);
            self.handover.mode = now;
        }
        if before == Pointer::Absolute {
            self.release_buttons();
            self.show_cursor(true);
        }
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
    /// picture the Mac cursor hides in absolute mode; outside it (letterbox, title bar) it shows, and nothing is sent
    /// unless a button is held (then the clamped position, so drags reach the edges) or `force` asks for it.
    fn pointer_at(&mut self, p: PhysicalPosition<f64>, force: bool) {
        self.cursor = Some(p);
        if !self.handover.sends_positions(Instant::now()) {
            return;
        }
        let (Some(window), Some((mw, mh))) = (self.window.as_ref(), self.picture.lock().unwrap().mode.map(|m| (m.width, m.height))) else {
            return;
        };
        let size = window.inner_size();
        let Some((fx, fy, inside)) = picture::to_picture(p.x, p.y, mw, mh, size.width, size.height) else { return };
        if self.handover.mode == Pointer::Absolute {
            // Over the picture the guest's cursor shows: its image as the Mac pointer, or the guest draws its own.
            self.show_cursor(!inside || self.mac_cursor.is_some());
        }
        if inside || force || !self.buttons.is_empty() {
            self.send(json!({"type": "pointer_position", "x": fx, "y": fy}));
        }
    }

    /// Lets go of every key and button this window holds in the guest (focus lost: the releases would go elsewhere).
    fn release_all(&mut self) {
        self.release_armed = false;
        for k in std::mem::take(&mut self.meta_held) {
            self.keys.remove(k);
        }
        for k in std::mem::take(&mut self.keys) {
            self.send(json!({"type": "key", "code": k, "pressed": false}));
        }
        if self.captured() {
            self.set_captured(false);
        }
        self.release_buttons();
    }

    fn key(&mut self, event: &KeyEvent) {
        let PhysicalKey::Code(code) = event.physical_key else { return };
        let pressed = event.state == ElementState::Pressed;
        let Some(name) = keys::name(code) else {
            self.release_armed = false;
            return;
        };
        // Command is the guest's Windows (Super) key, and also the viewer's menu shortcuts (⌘0, ⌘=, ⌘-, ⌘Q), whose
        // other key the menu takes before the window sees it. So a Command press waits: the next key or button sends it
        // first; its release alone sends it as a tap (Windows opens Start); a shortcut drops it (App::set_zoom), so the
        // guest never sees a lone tap it did not get.
        let meta = matches!(name, "MetaLeft" | "MetaRight");
        if pressed {
            // A held key's auto-repeat is the guest's to make; send each press once.
            if !self.keys.insert(name) {
                return;
            }
            if meta {
                self.meta_held.insert(name);
                self.release_armed = false;
                return;
            }
            self.send_held_meta();
        } else if !self.keys.remove(name) {
            return;
        } else if self.meta_held.remove(name) {
            self.send(json!({"type": "key", "code": name, "pressed": true}));
        }
        self.send(json!({"type": "key", "code": name, "pressed": pressed}));
        // Control-Option on its own lets the mouse go, when the pair is let go with no other key pressed meanwhile, so
        // the guest still gets Control-Alt-F2 or Control-Alt-Delete with the mouse captured.
        let pair = |k: &str| matches!(k, "ControlLeft" | "ControlRight" | "AltLeft" | "AltRight");
        if pressed {
            let control = self.keys.contains("ControlLeft") || self.keys.contains("ControlRight");
            let option = self.keys.contains("AltLeft") || self.keys.contains("AltRight");
            self.release_armed = pair(name) && control && option && self.keys.iter().all(|k| pair(k));
        } else if pair(name) && std::mem::take(&mut self.release_armed) && self.captured() {
            self.set_captured(false);
        }
    }

    /// Sends the Command presses held back (see [`App::key`]): another key or a button follows them.
    fn send_held_meta(&mut self) {
        for k in std::mem::take(&mut self.meta_held) {
            self.send(json!({"type": "key", "code": k, "pressed": true}));
        }
    }

    /// Copies the guest's picture and, when it, its mode or the window's size changed since the last frame, draws and
    /// presents it. Presenting is most of the cost (Core Animation copies the whole image), so an unchanged picture
    /// costs only the copy and a comparison.
    fn redraw(&mut self, event_loop: &ActiveEventLoop) {
        if self.picture.lock().unwrap().mode.is_some_and(|m| m.present) {
            return self.redraw_present(event_loop);
        }
        if self.header.take().is_some() {
            self.set_hardware_cursor(event_loop, None);
        }
        let (Some(window), Some(surface)) = (self.window.as_ref(), self.surface.as_mut()) else { return };
        let size = window.inner_size();
        let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else { return };
        let p = self.picture.lock().unwrap();
        let mode = p.mode.filter(|_| p.framebuffer.is_some());
        let frame = (mode, w, h);
        if self.drawn == Some(frame) && p.framebuffer.as_ref().zip(mode).is_none_or(|(fb, m)| fb.same(&m, &self.last)) {
            return;
        }
        match (&p.framebuffer, &mode) {
            (Some(fb), Some(mode)) => fb.copy(mode, &mut self.copy),
            _ => self.copy.clear(),
        }
        drop(p);
        if surface.resize(w, h).is_err() {
            return;
        }
        let Ok(mut buffer) = surface.buffer_mut() else { return };
        match &mode {
            Some(mode) => picture::draw(&self.copy, mode, &mut buffer, w.get(), h.get()),
            None => buffer.fill(0),
        }
        if buffer.present().is_ok() {
            self.active = Instant::now();
            self.drawn = Some(frame);
            std::mem::swap(&mut self.copy, &mut self.last);
        }
    }

    /// A frame tick on the present object: nothing while `seq` stands still and the window kept its size; else copy
    /// what the guest flushed into the kept picture, draw it, and apply the cursor rule.
    fn redraw_present(&mut self, event_loop: &ActiveEventLoop) {
        let Some(window) = self.window.as_ref() else { return };
        let size = window.inner_size();
        let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else { return };
        let mut p = self.picture.lock().unwrap();
        let Some(fb) = p.framebuffer.as_ref() else { return };
        let used = self.header;
        if used.is_some_and(|u| u.seq == fb.seq()) && self.drawn.is_some_and(|d| (d.1, d.2) == (w, h)) {
            return;
        }
        let shape = used.map_or(u64::MAX, |u| u.cursor.shape);
        let Some(header) = fb.header(shape, &mut self.cursor_image) else { return };
        let offset = p.mode.map_or(0, |m| m.offset);
        // Off: the virtio picture is gone; display_changed brings the fallback's mode and descriptor.
        let Some(mode) = header.mode(offset) else { return };
        let kept = used.and_then(|u| u.mode(offset));
        match header.area(used.map(|u| u.seq), kept.as_ref()).filter(|_| self.last.len() == (mode.width * mode.height) as usize) {
            Some(rect) => fb.copy_rect(&mode, rect, &mut self.last),
            None => fb.copy(&mode, &mut self.last),
        }
        // The header is the newer word on the mode: display_changed may still be on its way.
        p.mode = Some(mode);
        drop(p);
        self.header = Some(header);
        let cursor = header.cursor.visible.then_some(header.cursor);
        if cursor.is_none_or(|c| self.mac_cursor.as_ref().is_none_or(|(s, _)| *s != c.shape)) {
            self.set_hardware_cursor(event_loop, cursor);
        }
        let Some(surface) = self.surface.as_mut() else { return };
        if surface.resize(w, h).is_err() {
            return;
        }
        let Ok(mut buffer) = surface.buffer_mut() else { return };
        picture::draw(&self.last, &mode, &mut buffer, w.get(), h.get());
        if self.handover.mode == Pointer::Captured {
            if let Some(c) = cursor {
                picture::draw_cursor(&self.cursor_image, &c, &mode, &mut buffer, w.get(), h.get());
            }
        }
        if buffer.present().is_ok() {
            self.active = Instant::now();
            self.drawn = Some((Some(mode), w, h));
        }
    }

    /// The cursor rule for the guest's hardware cursor: in absolute mode its image (with its hot spot) is the Mac
    /// pointer over the picture, so the pointer never lags; without one (`None`) the Mac pointer hides over the picture
    /// and the guest draws its own. Captured, the picture carries it ([`picture::draw_cursor`]).
    fn set_hardware_cursor(&mut self, event_loop: &ActiveEventLoop, cursor: Option<picture::Cursor>) {
        self.mac_cursor = cursor.and_then(|c| {
            let rgba: Vec<u8> = self.cursor_image.chunks_exact(4).flat_map(|p| [p[2], p[1], p[0], p[3]]).collect();
            let (hx, hy) = (c.hot_x.min(picture::CURSOR as u32 - 1) as u16, c.hot_y.min(picture::CURSOR as u32 - 1) as u16);
            let source = CustomCursor::from_rgba(rgba, picture::CURSOR as u16, picture::CURSOR as u16, hx, hy).ok()?;
            Some((c.shape, event_loop.create_custom_cursor(source)))
        });
        let Some(window) = self.window.clone() else { return };
        match &self.mac_cursor {
            Some((_, custom)) => window.set_cursor(custom.clone()),
            None => window.set_cursor(winit::window::CursorIcon::Default),
        }
        if self.handover.mode == Pointer::Absolute {
            if let Some(p) = self.cursor {
                let inside = self.over_picture(p);
                self.show_cursor(!inside || self.mac_cursor.is_some());
            }
        }
    }

    /// A new zoom. With virtio-gpu the window keeps its size and the guest is asked for the size that fills it at the new
    /// zoom; otherwise the window takes the picture's size at it.
    fn set_zoom(&mut self, zoom: u32) {
        // The shortcut's Command press was the window's, never the guest's: its release sends nothing.
        for k in std::mem::take(&mut self.meta_held) {
            self.keys.remove(k);
        }
        if zoom == self.zoom {
            return;
        }
        self.zoom = zoom;
        if let Some(m) = &self.menu {
            m.show(zoom);
        }
        if self.resizable && self.sized {
            self.resize_at = Some(Instant::now());
        } else if let (Some(w), Some(shown)) = (&self.window, self.shown) {
            let _ = w.request_inner_size(window_pixels(shown, zoom));
        }
        if let Some(w) = &self.window {
            w.set_title(&self.title());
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
        let surface = softbuffer::Context::new(window.clone()).and_then(|cx| softbuffer::Surface::new(&cx, window.clone()));
        match surface {
            Ok(s) => self.surface = Some(s),
            Err(e) => {
                self.gone = Some(Err(format!("cannot draw in the window: {e}")));
                return event_loop.exit();
            }
        }
        self.zoom = self.requested_zoom.unwrap_or_else(|| (window.scale_factor() * 100.0).round() as u32);
        if self.requested_zoom.is_some() {
            let _ = window.request_inner_size(window_pixels((FIRST_SIZE.0 as u32, FIRST_SIZE.1 as u32), self.zoom));
        }
        window.set_title(&self.title());
        self.window = Some(window);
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
            Note::Mode(mode) => {
                let shown = mode.map(|m| (m.width, m.height));
                if shown != self.shown {
                    self.shown = shown;
                    // Resizable: only the first mode sizes the window; then the window's size is the user's.
                    if let (Some(w), Some((mw, mh)), false) = (&self.window, shown, self.resizable && self.sized) {
                        let _ = w.request_inner_size(window_pixels((mw, mh), self.zoom));
                        self.sized = true;
                    }
                    if let Some(w) = &self.window {
                        w.set_title(&self.title());
                    }
                }
            }
            Note::Tablet(live) => {
                let before = self.handover.mode;
                self.handover.tablet(live);
                self.handed_over(before);
            }
            Note::Failed { code, device, position, mouse } => {
                let before = self.handover.mode;
                match (before, code) {
                    (Pointer::Captured, -32003) if mouse => {
                        eprintln!("natemu-viewer: the guest is not reading the mouse (no mouse driver?); mouse released");
                        self.set_captured(false);
                    }
                    (Pointer::Absolute, -32003) if mouse => {
                        eprintln!("natemu-viewer: the guest is not draining the tablet; click to capture the mouse");
                        self.handover.stalled(Instant::now());
                    }
                    // Only a refusal naming the tablet ends absolute mode (a key batched with a position on a
                    // machine without PS/2 names ps2).
                    (_, -32001) if position && device.as_deref() == Some("tablet") => self.handover.position_refused(),
                    _ => {}
                }
                self.handed_over(before);
            }
            Note::Resizable(on) => self.resizable = on,
            Note::Zoom(tag) => self.set_zoom(zoom_after(self.zoom, tag)),
            Note::PositionTaken => {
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
            WindowEvent::RedrawRequested => self.redraw(event_loop),
            WindowEvent::Resized(_) if self.resizable && self.sized => self.resize_at = Some(Instant::now() + RESIZE_DEBOUNCE),
            WindowEvent::Focused(false) => self.release_all(),
            WindowEvent::KeyboardInput { event, is_synthetic: false, .. } => self.key(&event),
            WindowEvent::CursorMoved { position, .. } => self.pointer_at(position, false),
            WindowEvent::CursorLeft { .. } => {
                self.cursor = None;
                self.show_cursor(true);
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if self.handover.mode == Pointer::Free {
                    if state == ElementState::Pressed && button == MouseButton::Left {
                        self.set_captured(true);
                    }
                    return;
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
            WindowEvent::MouseWheel { delta, .. } if self.handover.mode != Pointer::Free => {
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
            if !self.captured() {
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
        if now >= self.next_frame {
            if let Some(w) = &self.window {
                w.request_redraw();
            }
            self.next_frame = now + if now.duration_since(self.active) > QUIET_AFTER { QUIET_FRAME } else { FRAME };
        }
        let wake = self.resize_at.map_or(self.next_frame, |t| t.min(self.next_frame));
        event_loop.set_control_flow(ControlFlow::WaitUntil(wake));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let m = |dx: i64, dy: i64| json!({"type": "pointer_motion", "dx": dx, "dy": dy});
        let click = json!({"type": "button", "button": "left", "pressed": true});
        let out = merge_motion(vec![m(1, 2), m(3, -1), click.clone(), m(5, 5), m(MAX_STEP, 0)]);
        assert_eq!(out, vec![m(4, 1), click, m(5, 5), m(MAX_STEP, 0)]);
    }

    #[test]
    fn positions_merge_to_the_last() {
        let p = |x: f64| json!({"type": "pointer_position", "x": x, "y": 0.5});
        let click = json!({"type": "button", "button": "left", "pressed": true});
        assert_eq!(merge_motion(vec![p(0.1), p(0.2), click.clone(), p(0.3)]), vec![p(0.2), click, p(0.3)]);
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
        // A stall: free; no positions until the interval passed; then the first one taken goes absolute.
        h.tablet(true);
        h.stalled(t0);
        assert_eq!(h.mode, Pointer::Free);
        assert!(!h.sends_positions(t0 + Duration::from_secs(9)));
        h.position_taken(t0 + Duration::from_secs(9));
        assert_eq!(h.mode, Pointer::Free, "an answer before the interval does not count");
        assert!(h.sends_positions(t0 + ABSOLUTE_RETRY));
        h.position_taken(t0 + ABSOLUTE_RETRY);
        assert_eq!(h.mode, Pointer::Absolute);
        // A stall, then tablet_changed live: absolute at once.
        h.stalled(t0);
        h.tablet(true);
        assert_eq!(h.mode, Pointer::Absolute);
        // A stall while captured changes nothing here (the window lets the capture go).
        h.mode = Pointer::Captured;
        h.stalled(t0);
        assert_eq!(h.mode, Pointer::Captured);
    }

    #[test]
    fn a_failed_request_resends_its_final_releases() {
        let k = |code: &str, pressed: bool| json!({"type": "key", "code": code, "pressed": pressed});
        let b = |pressed: bool| json!({"type": "button", "button": "left", "pressed": pressed});
        let motion = json!({"type": "pointer_motion", "dx": 1, "dy": 0});
        let batch = [k("KeyB", true), motion, k("ShiftLeft", false), b(true), k("KeyA", false), b(false), k("KeyB", false), k("KeyA", true)];
        assert_eq!(final_releases(&batch), vec![k("KeyB", false), k("ShiftLeft", false), b(false)]);
    }
}
