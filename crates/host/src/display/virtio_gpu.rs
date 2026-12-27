//! The virtio-gpu device in 2D mode (OASIS virtio 1.2 §5.7, device ID 16; `[display] device = "virtio-gpu"`), the
//! virtio half of the VGA-compatible display function ([`super::Display::virtio`]); the design is
//! docs/superpowers/specs/2026-12-18-virtio-gpu-2d-design.md. Written from the virtio specification; the structure
//! layouts follow §5.7.6 (crosvm's `protocol.rs` and virtio-win's `viogpu.h`, both BSD-3, were read as references; no
//! GPL or LGPL code is adapted).
//!
//! **Model.** Queue 0 `controlq` (DeviceReads, 256): one command per chain, answered synchronously in order, so a
//! fence completes with its reply (`VIRTIO_GPU_FLAG_FENCE` and `fence_id` echoed). Queue 1 `cursorq` (DeviceReads, 16):
//! `UPDATE_CURSOR` and `MOVE_CURSOR`, answered only when the chain has room. Features: VERSION_1 and
//! `VIRTIO_GPU_F_EDID`. Configuration: `events_read`, `events_clear` (write 1s to clear), `num_scanouts` 1,
//! `num_capsets` 0.
//!
//! **Resources describe guest backing.** A 2D resource is its format, size and backing list (guest-physical addresses
//! and lengths, kept as numbers: the one exception to "a device never holds guest addresses", revalidated against
//! installed RAM at every read). `TRANSFER_TO_HOST_2D` only validates; `RESOURCE_FLUSH` reads the flushed rectangle
//! from guest RAM through the request's [`GuestReader`] (windowless read-only copies) into the scanout's [`Present`]
//! object, which the viewer maps read-only. Deviations from the specification's host copy (design 3.2): a flush shows
//! the backing as it is at flush time, and a flush of a resource whose backing is gone reads nothing (the picture
//! stays).
//!
//! **Caps.** 1024 live resources; 2^20 backing entries over all resources, per resource at most
//! [`MAX_RESOURCE_ENTRIES`] (QEMU's limit: viogpudo attaches its whole frame segment, one entry per 4 KiB page of
//! `vram_mib`, even to a 1024 x 768 resource, so the backing may be far larger than the picture; the 64 MiB default is
//! 16384 pages, the cap itself, and a larger `vram_mib` leaves Windows unable to show anything); a request's readable part at most [`MAX_REQUEST`] bytes. Over a cap:
//! `ERR_OUT_OF_MEMORY`.
//!
//! **3D.** With `display.acceleration` the scanout may show a blob, which the 3D thread copies ([`Screen`], [`super::venus`]).
//!
//! **Threads and locks.** Requests run on the device's owner thread under the model's own lock ([`Owner`]), which
//! reads guest RAM (the virtio state lock) while held. [`Model::reset`] runs under the virtio state lock after every
//! request of the closed incarnation retired: it only bumps the incarnation (the owner forgets resources at its next
//! request), clears `events_read` and publishes the reset (the picture back to the fallback, the cursor hidden) under
//! the present object's writer lock. `set_size` runs on the control thread and calls the port's `config_changed` with
//! no lock of the model held. Lock order: model owner lock, then virtio state lock, then the screen's turn, then the
//! present writer lock, then the display's published mode; nothing takes them the other way.
use super::{Mode, edid, venus::{self, Venus}};
use crate::execution::io::MAX_BYTES;
use crate::pci::{configuration::PciClassCode, live::LiveMemory};
use crate::shared::{KIND_PRESENT, PAGE, Shared};
use crate::virtio::{Direction, GuestReader, Model, ModelPort, QueueSpec, Read, Reply};
use std::collections::HashMap;
use std::io::{ErrorKind, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::{Relaxed, Release, SeqCst}, fence};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// virtio-gpu's device ID (virtio 1.2 §5).
pub const DEVICE_ID: u32 = 16;
/// `VIRTIO_GPU_F_EDID` (§5.7.3).
pub const F_EDID: u64 = 1 << 1;
pub const CONTROLQ: u16 = 0;
pub const CURSORQ: u16 = 1;
/// `VIRTIO_GPU_F_VIRGL`, `_RESOURCE_BLOB` and `_CONTEXT_INIT`, offered with 3D ([`super::venus`]).
const F_3D: u64 = 1 << 0 | 1 << 3 | 1 << 4;
/// `VIRTIO_GPU_FLAG_INFO_RING_IDX`: the header names the ring its fence is on.
pub(super) const FLAG_RING: u32 = 2;
/// `VIRTIO_GPU_EVENT_DISPLAY` (§5.7.4).
pub const EVENT_DISPLAY: u32 = 1;

/// Command and response types (§5.7.6.7).
pub mod cmd {
    pub const GET_DISPLAY_INFO: u32 = 0x0100;
    pub const RESOURCE_CREATE_2D: u32 = 0x0101;
    pub const RESOURCE_UNREF: u32 = 0x0102;
    pub const SET_SCANOUT: u32 = 0x0103;
    pub const RESOURCE_FLUSH: u32 = 0x0104;
    pub const TRANSFER_TO_HOST_2D: u32 = 0x0105;
    pub const RESOURCE_ATTACH_BACKING: u32 = 0x0106;
    pub const RESOURCE_DETACH_BACKING: u32 = 0x0107;
    pub const GET_EDID: u32 = 0x010a;
    pub const SET_SCANOUT_BLOB: u32 = 0x010d;
    pub const UPDATE_CURSOR: u32 = 0x0300;
    pub const MOVE_CURSOR: u32 = 0x0301;
    pub const OK_NODATA: u32 = 0x1100;
    pub const OK_DISPLAY_INFO: u32 = 0x1101;
    pub const OK_EDID: u32 = 0x1104;
    pub const ERR_UNSPEC: u32 = 0x1200;
    pub const ERR_OUT_OF_MEMORY: u32 = 0x1201;
    pub const ERR_INVALID_SCANOUT_ID: u32 = 0x1202;
    pub const ERR_INVALID_RESOURCE_ID: u32 = 0x1203;
    pub const ERR_INVALID_PARAMETER: u32 = 0x1205;
    /// `VIRTIO_GPU_FLAG_FENCE`.
    pub const FLAG_FENCE: u32 = 1;
}
/// Resource formats (§5.7.6.8) the device takes: the two byte orders the viewer shows, with or without alpha.
pub mod format {
    pub const B8G8R8A8: u32 = 1;
    pub const B8G8R8X8: u32 = 2;
    pub const A8R8G8B8: u32 = 3;
    pub const X8R8G8B8: u32 = 4;
    pub const R8G8B8A8: u32 = 67;
    pub const R8G8B8X8: u32 = 134;
}
/// `struct virtio_gpu_ctrl_hdr`'s length.
pub const HDR: usize = 24;
/// The largest readable part of a request the model takes: an `ATTACH_BACKING` of [`MAX_RESOURCE_ENTRIES`].
pub const MAX_REQUEST: usize = HDR + 8 + 16 * MAX_RESOURCE_ENTRIES;
pub const MAX_RESOURCES: usize = 1024;
pub const MAX_ENTRIES: usize = 1 << 20;
/// The most backing entries one resource takes (QEMU's `virtio_gpu_create_mapping_iov` limit).
pub const MAX_RESOURCE_ENTRIES: usize = 16384;
/// The largest side of a 2D resource.
pub const MAX_SIDE: u32 = 16384;
/// The cursor image's side, and its length.
pub const CURSOR: u32 = 64;
pub const CURSOR_BYTES: u64 = 4 * (CURSOR * CURSOR) as u64;

/// The present object (shared kind [`KIND_PRESENT`], version [`VERSION`]): a 64 KiB header, then the pixels, rows
/// `max_width x 4` bytes apart. Header words (u64, little-endian) after the common 32 bytes, at these offsets:
pub mod field {
    /// 1 while the virtio picture shows, 0 for the fallback (no flush yet, or a device reset).
    pub const ENABLED: u64 = 32;
    pub const WIDTH: u64 = 40;
    pub const HEIGHT: u64 = 48;
    /// 0: `x8r8g8b8` (B, G, R, X in memory); 1: `b8g8r8x8` (X, R, G, B).
    pub const FORMAT: u64 = 56;
    /// The pixel rows' stride: `max_width x 4`, fixed.
    pub const STRIDE: u64 = 64;
    /// Damage: the bounding rectangle of every flush published after sequence `DAMAGE_SINCE`.
    pub const DAMAGE_SINCE: u64 = 72;
    pub const DAMAGE_X: u64 = 80;
    pub const DAMAGE_Y: u64 = 88;
    pub const DAMAGE_W: u64 = 96;
    pub const DAMAGE_H: u64 = 104;
    /// Counts cursor image changes: a reader copies the image only when it moved.
    pub const CURSOR_SHAPE: u64 = 112;
    pub const CURSOR_VISIBLE: u64 = 120;
    /// The cursor image's top-left corner in the picture (i64).
    pub const CURSOR_X: u64 = 128;
    pub const CURSOR_Y: u64 = 136;
    pub const CURSOR_HOT_X: u64 = 144;
    pub const CURSOR_HOT_Y: u64 = 152;
    pub const MAX_WIDTH: u64 = 160;
    pub const MAX_HEIGHT: u64 = 168;
    /// Counts picture publications (`publish_flush` and `publish_disabled`); cursor-only updates leave it unchanged.
    pub const FLUSH_SEQ: u64 = 176;
    /// The 64 x 64 cursor image, B, G, R, A in memory (alpha as the guest wrote it, in an X format as well).
    pub const CURSOR_IMAGE: u64 = 4096;
}
pub const VERSION: u32 = 1;
/// The header's length: where the pixels start.
pub const HEADER_LEN: u64 = 4 * PAGE;
/// A new damage union starts when the current one began longer ago than this.
pub const UNION_AGE: Duration = Duration::from_millis(100);
/// The most concurrent `framebuffer {"wake": true}` subscribers kept on one present object.
const MAX_WAKERS: usize = 16;

fn no_sigpipe(stream: &UnixStream) -> std::io::Result<()> {
    let one: libc::c_int = 1;
    let ok = unsafe {
        libc::setsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_NOSIGPIPE,
            &one as *const _ as *const libc::c_void,
            std::mem::size_of_val(&one) as libc::socklen_t,
        )
    };
    if ok == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

fn peer_closed(stream: &UnixStream) -> bool {
    // On macOS (poll over kqueue), `events: 0` registers no kevent filter and always returns 0; `POLLIN` reports
    // `POLLHUP` once the peer closes its end.
    let mut pfd = libc::pollfd { fd: stream.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    let n = unsafe { libc::poll(&mut pfd, 1, 0) };
    n > 0 && (pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A rectangle (§5.7.6.8 `virtio_gpu_rect`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}
impl Rect {
    fn right(&self) -> u64 {
        u64::from(self.x) + u64::from(self.w)
    }
    fn bottom(&self) -> u64 {
        u64::from(self.y) + u64::from(self.h)
    }
    /// Inside a `w` x `h` area.
    fn inside(&self, w: u32, h: u32) -> bool {
        self.right() <= u64::from(w) && self.bottom() <= u64::from(h)
    }
    fn intersect(&self, o: &Rect) -> Option<Rect> {
        let (x, y) = (self.x.max(o.x), self.y.max(o.y));
        let (r, b) = (self.right().min(o.right()), self.bottom().min(o.bottom()));
        (u64::from(x) < r && u64::from(y) < b).then(|| Rect { x, y, w: (r - u64::from(x)) as u32, h: (b - u64::from(y)) as u32 })
    }
    fn empty(&self) -> bool {
        self.w == 0 || self.h == 0
    }
    fn union(&self, o: &Rect) -> Rect {
        let (x, y) = (self.x.min(o.x), self.y.min(o.y));
        let (r, b) = (self.right().max(o.right()), self.bottom().max(o.bottom()));
        Rect { x, y, w: (r - u64::from(x)) as u32, h: (b - u64::from(y)) as u32 }
    }
}

/// The present object's writer (design 4.5): the owner thread and a reset publish through it, one at a time.
pub struct Present {
    shared: Shared,
    max: (u32, u32),
    writer: Mutex<Writer>,
}
#[derive(Default)]
struct Writer {
    seq: u64,
    flush_seq: u64,
    /// The damage union: the sequence before it began, when it began, its rectangle.
    since: u64,
    began: Option<Instant>,
    rect: Rect,
    /// The published mode (width, height, big-endian) while enabled.
    mode: Option<(u32, u32, bool)>,
    shape: u64,
    /// Non-blocking write ends of `framebuffer {"wake": true}` subscribers; notified on every `end()`.
    wakers: Vec<UnixStream>,
}

impl Writer {
    fn wake(&mut self) {
        if self.wakers.is_empty() {
            return;
        }
        self.wakers.retain_mut(|tx| match tx.write(&[1]) {
            Ok(1) => true,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => true,
            _ => false,
        });
    }
}
/// A cursor publication.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cursor {
    pub visible: bool,
    pub x: i32,
    pub y: i32,
    pub hot_x: u32,
    pub hot_y: u32,
}

impl Present {
    /// A present object for pictures up to `max` (width, height).
    pub fn new(max: (u32, u32)) -> crate::Result<Present> {
        let stride = u64::from(max.0) * 4;
        let shared = Shared::new(KIND_PRESENT, VERSION, HEADER_LEN, stride * u64::from(max.1))?;
        shared.word(field::STRIDE).store(stride, Relaxed);
        shared.word(field::MAX_WIDTH).store(max.0.into(), Relaxed);
        shared.word(field::MAX_HEIGHT).store(max.1.into(), Relaxed);
        Ok(Present { shared, max, writer: Mutex::new(Writer::default()) })
    }
    pub fn shared(&self) -> &Shared {
        &self.shared
    }
    /// Returns a readable descriptor that receives a byte whenever the present header's `seq` advances (flush, cursor,
    /// or reset). Writes are non-blocking and coalesced by the kernel socket buffer; closed subscribers are pruned.
    pub fn subscribe(&self) -> std::io::Result<OwnedFd> {
        let (tx, rx) = UnixStream::pair()?;
        tx.set_nonblocking(true)?;
        no_sigpipe(&tx)?;
        let mut w = lock(&self.writer);
        w.wakers.retain(|s| !peer_closed(s));
        if w.wakers.len() >= MAX_WAKERS {
            w.wakers.remove(0);
        }
        w.wakers.push(tx);
        Ok(OwnedFd::from(rx))
    }
    /// The pixel rows' stride in bytes.
    pub fn stride(&self) -> u64 {
        u64::from(self.max.0) * 4
    }
    /// The display [`Mode`] of a published picture: rows in the object from [`HEADER_LEN`].
    pub fn mode(&self, width: u32, height: u32, big_endian: bool) -> Mode {
        Mode { width, height, stride: self.stride() as u32, offset: HEADER_LEN, big_endian, present: true }
    }
    /// Pixels at (`x`, `y`) of the picture (the owner thread, or the 3D thread as [`Screen`] orders them; outside the seqlock: a
    /// reader may see them torn, and the next flush heals them).
    fn write_pixels(&self, x: u32, y: u32, bytes: &[u8]) {
        self.shared.write_data(u64::from(y) * self.stride() + u64::from(x) * 4, bytes);
    }
    fn begin(&self, w: &mut Writer) {
        w.seq += 1;
        self.shared.seq().store(w.seq, Relaxed);
        fence(Release);
    }
    fn end(&self, w: &mut Writer) {
        w.seq += 1;
        self.shared.seq().store(w.seq, Release);
        w.wake();
    }
    fn word(&self, offset: u64, v: u64) {
        self.shared.word(offset).store(v, Relaxed);
    }
    /// Publishes a flush of `damage` (in picture coordinates) to a `width` x `height` picture; the mode, if it changed
    /// (a first flush after the fallback included).
    pub fn publish_flush(&self, width: u32, height: u32, big_endian: bool, damage: Rect, now: Instant) -> Option<Mode> {
        let mut w = lock(&self.writer);
        let mode = (width, height, big_endian);
        let changed = w.mode != Some(mode);
        let whole = Rect { x: 0, y: 0, w: width, h: height };
        let fresh = changed
            || w.began.is_none_or(|t| now.duration_since(t) > UNION_AGE)
            || w.rect == whole;
        if fresh {
            w.since = w.seq;
            w.began = Some(now);
            w.rect = if changed { whole } else { damage };
        } else {
            w.rect = w.rect.union(&damage);
        }
        w.mode = Some(mode);
        w.flush_seq += 1;
        self.begin(&mut w);
        self.word(field::ENABLED, 1);
        self.word(field::WIDTH, width.into());
        self.word(field::HEIGHT, height.into());
        self.word(field::FORMAT, big_endian.into());
        self.word(field::DAMAGE_SINCE, w.since);
        let r = w.rect;
        for (f, v) in [(field::DAMAGE_X, r.x), (field::DAMAGE_Y, r.y), (field::DAMAGE_W, r.w), (field::DAMAGE_H, r.h)] {
            self.word(f, v.into());
        }
        self.word(field::FLUSH_SEQ, w.flush_seq);
        self.end(&mut w);
        changed.then(|| self.mode(width, height, big_endian))
    }
    /// Publishes that the virtio picture is gone (a device reset): disabled, the cursor hidden. True if it was shown.
    pub fn publish_disabled(&self) -> bool {
        let mut w = lock(&self.writer);
        let was = w.mode.take().is_some();
        w.began = None;
        w.flush_seq += 1;
        self.begin(&mut w);
        self.word(field::ENABLED, 0);
        self.word(field::CURSOR_VISIBLE, 0);
        self.word(field::FLUSH_SEQ, w.flush_seq);
        self.end(&mut w);
        was
    }
    /// Publishes the cursor; `image` (64 x 64 x 4 bytes, B, G, R, A) on a shape change.
    pub fn publish_cursor(&self, c: Cursor, image: Option<&[u8]>) {
        let mut w = lock(&self.writer);
        self.begin(&mut w);
        if let Some(image) = image {
            assert_eq!(image.len(), (CURSOR * CURSOR * 4) as usize);
            for (k, chunk) in image.chunks_exact(8).enumerate() {
                self.word(field::CURSOR_IMAGE + 8 * k as u64, u64::from_le_bytes(chunk.try_into().unwrap()));
            }
            w.shape += 1;
            self.word(field::CURSOR_SHAPE, w.shape);
        }
        self.word(field::CURSOR_VISIBLE, c.visible.into());
        self.word(field::CURSOR_X, c.x as i64 as u64);
        self.word(field::CURSOR_Y, c.y as i64 as u64);
        self.word(field::CURSOR_HOT_X, c.hot_x.into());
        self.word(field::CURSOR_HOT_Y, c.hot_y.into());
        self.end(&mut w);
    }
    /// `words` 8-byte words of the object from byte `at` (8-aligned, past the header): a snapshot's reads.
    pub fn read_words(&self, at: u64, words: &mut [u64]) {
        let bytes = self.shared.read_data(at - self.shared.header_len(), 8 * words.len());
        for (w, b) in words.iter_mut().zip(bytes.chunks_exact(8)) {
            *w = u64::from_le_bytes(b.try_into().unwrap());
        }
    }
}

/// How a blob holds a picture (`SET_SCANOUT_BLOB`), checked against the blob's size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub offset: u32,
    pub big_endian: bool,
    /// Red is each pixel's first byte: the copy to the present object, which has no such order, swaps red and blue.
    pub red_first: bool,
}
impl Layout {
    /// Where the picture ends in the blob.
    pub fn end(&self) -> u64 {
        u64::from(self.offset) + u64::from(self.stride) * u64::from(self.height - 1) + u64::from(self.width) * 4
    }
}
/// A flush of a blob, for the 3D thread: `area` of the blob's picture, of which the screen shows `rect`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Show {
    layout: Layout,
    rect: Rect,
    area: Rect,
    turn: u64,
}
impl Show {
    pub fn end(&self) -> u64 {
        self.layout.end()
    }
    /// Nothing of `earlier` would be left on the screen after this one.
    pub fn replaces(&self, earlier: &Show) -> bool {
        self.turn == earlier.turn && self.area == self.rect
    }
}
/// The present object as the 3D thread writes it. The owner thread writes it too, for 2D resources: a turn is a stretch in which the
/// scanout shows blobs, and once it is over (another scanout, or a reset) a flush still queued writes nothing more.
pub struct Screen {
    present: Arc<Present>,
    shown: Shown,
    stats: Arc<Stats>,
    turn: Mutex<Turn>,
    /// How many wait for `turn`: a copy lets them go first between two of its bands (the lock alone would mostly go back to it).
    waiting: AtomicU32,
    /// Tests only: runs on the copying thread at the end of a flush's next band but the last, `turn` still locked.
    #[cfg(test)]
    pub band: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}
#[derive(Default)]
struct Turn {
    number: u64,
    cursor: Cursor,
    /// The cursor to show once the 3D thread has its image from a blob, and which of them it is.
    next: Option<(u64, Cursor)>,
    cursors: u64,
}
/// Told the shown virtio mode, or `None` when the picture returns to the fallback.
type Shown = Arc<dyn Fn(Option<Mode>) + Send + Sync>;
/// The most a blob's flush copies before it lets another take the screen's lock.
const BAND: u64 = 1 << 20;
impl Screen {
    /// The screen's lock, for all but the copy: at most one band's wait.
    fn turn(&self) -> MutexGuard<'_, Turn> {
        self.waiting.fetch_add(1, SeqCst);
        let turn = lock(&self.turn);
        self.waiting.fetch_sub(1, SeqCst);
        turn
    }
    #[cfg(test)]
    pub fn waiting(&self) -> u32 {
        self.waiting.load(SeqCst)
    }
    fn end_turn(&self) {
        self.turn().number += 1;
    }
    /// A device reset: the picture and the cursor go, with all that is queued for them.
    fn reset(&self) {
        let mut turn = self.turn();
        *turn = Turn { number: turn.number + 1, cursors: turn.cursors, ..Turn::default() };
        if self.present.publish_disabled() {
            (self.shown)(None);
        }
    }
    fn move_cursor(&self, x: i32, y: i32) {
        let mut turn = self.turn();
        (turn.cursor.x, turn.cursor.y) = (x, y);
        if let Some((_, next)) = &mut turn.next {
            (next.x, next.y) = (x, y);
        }
        self.present.publish_cursor(turn.cursor, None);
    }
    /// Shows `cursor` with a new image, or hides it.
    fn set_cursor(&self, cursor: Cursor, image: Option<&[u8]>) {
        let mut turn = self.turn();
        (turn.cursor, turn.next) = (cursor, None);
        self.present.publish_cursor(cursor, image);
    }
    /// Shows `cursor` once [`Screen::cursor_image`] brings its image; its number.
    fn next_cursor(&self, cursor: Cursor) -> u64 {
        let mut turn = self.turn();
        turn.cursors += 1;
        turn.next = Some((turn.cursors, cursor));
        turn.cursors
    }
    /// The image of cursor `number`, from the start of its blob, at least [`CURSOR_BYTES`] long: Linux sends neither its stride nor
    /// its format, which are those of its cursor plane, 64 pixels of B8G8R8A8 a row. Not shown if another has come since.
    pub fn cursor_image(&self, number: u64, memory: &LiveMemory) {
        let mut image = [0u8; CURSOR_BYTES as usize];
        memory.read(0, &mut image);
        let mut turn = self.turn();
        if let Some((_, cursor)) = turn.next.take_if(|n| n.0 == number) {
            turn.cursor = cursor;
            self.present.publish_cursor(cursor, Some(&image));
        }
    }
    /// Copies and publishes a flush, `memory` being its blob's, at least [`Layout::end`] long. False: its turn is over.
    pub fn show(&self, s: &Show, memory: &LiveMemory) -> bool {
        let (row, stride) = (u64::from(s.area.w) * 4, u64::from(s.layout.stride));
        let mut buf = vec![0u8; row as usize];
        let (mut y, end) = (s.area.y, s.area.y + s.area.h);
        loop {
            while self.waiting.load(SeqCst) != 0 {
                std::thread::yield_now();
            }
            let turn = lock(&self.turn);
            if turn.number != s.turn {
                return false;
            }
            for _ in 0..(BAND / row).max(1).min(u64::from(end - y)) {
                memory.read(u64::from(s.layout.offset) + u64::from(y) * stride + u64::from(s.area.x) * 4, &mut buf);
                if s.layout.red_first {
                    buf.chunks_exact_mut(4).for_each(|p| p.swap(0, 2));
                }
                self.present.write_pixels(s.area.x - s.rect.x, y - s.rect.y, &buf);
                y += 1;
            }
            if y == end {
                self.stats.bytes.fetch_add(row * u64::from(s.area.h), Relaxed);
                self.stats.flushes.fetch_add(1, Relaxed);
                let damage = Rect { x: s.area.x - s.rect.x, y: s.area.y - s.rect.y, ..s.area };
                if let Some(mode) = self.present.publish_flush(s.rect.w, s.rect.h, s.layout.big_endian, damage, Instant::now()) {
                    (self.shown)(Some(mode));
                }
                return true;
            }
            #[cfg(test)]
            {
                let f = lock(&self.band).take();
                f.into_iter().for_each(|f| f());
            }
        }
    }
}

/// A 2D resource: its format, size and backing (guest-physical address, length), with each entry's start in the
/// resource's bytes.
struct Resource {
    format: u32,
    width: u32,
    height: u32,
    backing: Vec<(u64, u32)>,
    starts: Vec<u64>,
    covered: u64,
}
impl Resource {
    fn stride(&self) -> u64 {
        u64::from(self.width) * 4
    }
    fn bytes(&self) -> u64 {
        self.stride() * u64::from(self.height)
    }
    fn backed(&self) -> bool {
        !self.backing.is_empty() && self.covered >= self.bytes()
    }
    /// The guest extents holding `len` bytes from byte `offset` of the resource: fewer bytes if its backing ends before.
    fn extents(&self, mut offset: u64, mut len: u64, out: &mut Vec<(u64, usize)>) {
        let mut i = self.starts.partition_point(|&s| s <= offset).saturating_sub(1);
        while len > 0 && i < self.backing.len() {
            let (gpa, n) = self.backing[i];
            let skip = offset - self.starts[i];
            let take = u64::from(n).saturating_sub(skip).min(len);
            if take > 0 {
                out.push((gpa + skip, take as usize));
            }
            offset += take;
            len -= take;
            i += 1;
        }
    }
    fn big_endian(&self) -> bool {
        matches!(self.format, format::X8R8G8B8 | format::A8R8G8B8)
    }
}

/// The scanout: the resource it shows and the rectangle of it, and whether the next flush reads all of it.
#[derive(Clone, Copy)]
struct Scanout {
    resource: u32,
    rect: Rect,
    needs_all: bool,
    /// The resource is a blob, and holds its picture so.
    blob: Option<Layout>,
}

/// What the owner thread keeps (under the model's owner lock).
#[derive(Default)]
struct Owner {
    incarnation: u64,
    resources: HashMap<u32, Resource>,
    entries: usize,
    scanout: Option<Scanout>,
    /// Each queue's request so far (pieces until the last), and whether it went past [`MAX_REQUEST`].
    pieces: [Vec<u8>; 2],
    overflow: [bool; 2],
    scratch: Vec<u8>,
}
impl Owner {
    fn forget(&mut self) {
        let incarnation = self.incarnation;
        let scratch = std::mem::take(&mut self.scratch);
        *self = Owner { incarnation, scratch, ..Owner::default() };
    }
}

/// Counters for the `--perf-log` line.
#[derive(Default)]
pub struct Stats {
    pub flushes: AtomicU64,
    pub bytes: AtomicU64,
    pub transfers: AtomicU64,
    pub cursor_updates: AtomicU64,
    pub cursor_moves: AtomicU64,
    pub display_events: AtomicU64,
}

/// Why `set_size` refused a size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SizeError {
    /// Outside 64..=max on a side, or a size the EDID cannot describe.
    Limits { max_width: u32, max_height: u32 },
}

/// The device model.
pub struct VirtioGpu {
    queues: [QueueSpec; 2],
    max: (u32, u32),
    /// The size display info and EDID report (the launch size until a client sets one).
    size: Mutex<(u32, u32)>,
    events: AtomicU32,
    port: Mutex<Option<ModelPort>>,
    incarnation: AtomicU64,
    owner: Mutex<Owner>,
    present: Arc<Present>,
    /// 3D commands' half (`display.acceleration`).
    venus: Option<Arc<Venus>>,
    screen: Arc<Screen>,
    shown: Shown,
    pub stats: Arc<Stats>,
    /// Tests only: the time flushes see (`None`, the default, is the clock), so a damage union's age is not wall time.
    #[cfg(test)]
    frozen: Mutex<Option<Instant>>,
}

pub(super) fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}
pub(super) fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}
fn rect_at(b: &[u8], at: usize) -> Rect {
    Rect { x: u32_at(b, at), y: u32_at(b, at + 4), w: u32_at(b, at + 8), h: u32_at(b, at + 12) }
}

impl VirtioGpu {
    /// The model for pictures up to `max`, reporting `size` until a client sets one; `shown` follows the picture.
    pub fn new(
        size: (u32, u32),
        max: (u32, u32),
        venus: Option<Arc<Venus>>,
        shown: Box<dyn Fn(Option<Mode>) + Send + Sync>,
    ) -> crate::Result<Arc<VirtioGpu>> {
        let queue = |max| QueueSpec { max, direction: Direction::DeviceReads, stream: false };
        let (present, stats, shown) = (Arc::new(Present::new(max)?), Arc::new(Stats::default()), Shown::from(shown));
        let screen = Screen {
            present: present.clone(),
            shown: shown.clone(),
            stats: stats.clone(),
            turn: Mutex::default(),
            waiting: AtomicU32::new(0),
            #[cfg(test)]
            band: Mutex::default(),
        };
        Ok(Arc::new(VirtioGpu {
            queues: [queue(256), queue(16)],
            max,
            size: Mutex::new(size),
            events: AtomicU32::new(0),
            port: Mutex::new(None),
            incarnation: AtomicU64::new(0),
            owner: Mutex::new(Owner::default()),
            present,
            venus,
            screen: Arc::new(screen),
            shown,
            stats,
            #[cfg(test)]
            frozen: Mutex::new(None),
        }))
    }
    /// What the 3D thread shows blobs on.
    pub fn screen(&self) -> &Arc<Screen> {
        &self.screen
    }
    /// The 3D half, whose thread the run starts ([`Venus::run`]).
    pub fn venus(&self) -> Option<&Arc<Venus>> {
        self.venus.as_ref()
    }
    pub fn present(&self) -> &Arc<Present> {
        &self.present
    }
    pub fn max(&self) -> (u32, u32) {
        self.max
    }
    pub fn size(&self) -> (u32, u32) {
        *lock(&self.size)
    }
    /// The size the guest is asked to take (`set_display_size`): sets `VIRTIO_GPU_EVENT_DISPLAY` and raises a
    /// configuration interrupt; the same size again changes nothing.
    pub fn set_size(&self, width: u32, height: u32) -> Result<(), SizeError> {
        let (mw, mh) = self.max;
        if !(64..=mw).contains(&width) || !(64..=mh).contains(&height) || !edid::fits(width, height) {
            return Err(SizeError::Limits { max_width: mw, max_height: mh });
        }
        {
            let mut size = lock(&self.size);
            if *size == (width, height) {
                return Ok(());
            }
            *size = (width, height);
        }
        self.events.fetch_or(EVENT_DISPLAY, SeqCst);
        self.stats.display_events.fetch_add(1, Relaxed);
        let port = lock(&self.port).clone();
        if let Some(port) = port {
            port.config_changed();
        }
        Ok(())
    }
    /// The `--perf-log` line's members.
    pub fn perf(&self) -> String {
        let s = &self.stats;
        format!(
            "gpu {{\"flushes\":{},\"bytes_read\":{},\"transfers\":{},\"cursor_updates\":{},\"cursor_moves\":{},\"display_events\":{}}}",
            s.flushes.load(Relaxed),
            s.bytes.load(Relaxed),
            s.transfers.load(Relaxed),
            s.cursor_updates.load(Relaxed),
            s.cursor_moves.load(Relaxed),
            s.display_events.load(Relaxed)
        )
    }

    /// One control command: the reply (header and body).
    fn control(&self, o: &mut Owner, b: &[u8], overflow: bool, guest: &mut dyn GuestReader) -> Vec<u8> {
        if b.len() < HDR {
            return reply(b, cmd::ERR_UNSPEC);
        }
        if overflow {
            return reply(b, cmd::ERR_OUT_OF_MEMORY);
        }
        let need = |n: usize| b.len() >= HDR + n;
        match u32_at(b, 0) {
            cmd::GET_DISPLAY_INFO => {
                let (w, h) = self.size();
                let mut r = reply(b, cmd::OK_DISPLAY_INFO);
                r.resize(HDR + 16 * 24, 0);
                for (i, v) in [0, 0, w, h, 1, 0].into_iter().enumerate() {
                    r[HDR + 4 * i..HDR + 4 * i + 4].copy_from_slice(&v.to_le_bytes());
                }
                r
            }
            cmd::GET_EDID if need(8) => {
                if u32_at(b, HDR) != 0 {
                    return reply(b, cmd::ERR_INVALID_SCANOUT_ID);
                }
                let (w, h) = self.size();
                let mut r = reply(b, cmd::OK_EDID);
                r.resize(HDR + 8 + 1024, 0);
                r[HDR..HDR + 4].copy_from_slice(&128u32.to_le_bytes());
                r[HDR + 8..HDR + 8 + 128].copy_from_slice(&edid::block(w, h));
                r
            }
            cmd::RESOURCE_CREATE_2D if need(16) => {
                let (id, fmt, width, height) = (u32_at(b, HDR), u32_at(b, HDR + 4), u32_at(b, HDR + 8), u32_at(b, HDR + 12));
                if id == 0 || o.resources.contains_key(&id) {
                    return reply(b, cmd::ERR_INVALID_RESOURCE_ID);
                }
                let formats = [format::B8G8R8A8, format::B8G8R8X8, format::A8R8G8B8, format::X8R8G8B8];
                if !formats.contains(&fmt) || !(1..=MAX_SIDE).contains(&width) || !(1..=MAX_SIDE).contains(&height) {
                    return reply(b, cmd::ERR_INVALID_PARAMETER);
                }
                if o.resources.len() >= MAX_RESOURCES {
                    return reply(b, cmd::ERR_OUT_OF_MEMORY);
                }
                o.resources.insert(id, Resource { format: fmt, width, height, backing: Vec::new(), starts: Vec::new(), covered: 0 });
                reply(b, cmd::OK_NODATA)
            }
            cmd::RESOURCE_UNREF if need(8) => {
                let id = u32_at(b, HDR);
                let Some(r) = o.resources.remove(&id) else { return reply(b, cmd::ERR_INVALID_RESOURCE_ID) };
                o.entries -= r.backing.len();
                if o.scanout.is_some_and(|s| s.resource == id) {
                    o.scanout = None;
                }
                reply(b, cmd::OK_NODATA)
            }
            cmd::RESOURCE_ATTACH_BACKING if need(8) => {
                let (id, n) = (u32_at(b, HDR), u32_at(b, HDR + 4) as usize);
                let Some(r) = o.resources.get(&id) else { return reply(b, cmd::ERR_INVALID_RESOURCE_ID) };
                if !r.backing.is_empty() {
                    return reply(b, cmd::ERR_UNSPEC);
                }
                if n > MAX_RESOURCE_ENTRIES || o.entries + n > MAX_ENTRIES {
                    return reply(b, cmd::ERR_OUT_OF_MEMORY);
                }
                if b.len() < HDR + 8 + 16 * n {
                    return reply(b, cmd::ERR_INVALID_PARAMETER);
                }
                let (mut backing, mut starts, mut at) = (Vec::with_capacity(n), Vec::with_capacity(n), 0u64);
                for k in 0..n {
                    let e = HDR + 8 + 16 * k;
                    let (gpa, len) = (u64_at(b, e), u32_at(b, e + 8));
                    if len == 0 || !guest.in_ram(gpa, len.into()) {
                        return reply(b, cmd::ERR_INVALID_PARAMETER);
                    }
                    backing.push((gpa, len));
                    starts.push(at);
                    at += u64::from(len);
                }
                o.entries += n;
                let r = o.resources.get_mut(&id).unwrap();
                (r.backing, r.starts, r.covered) = (backing, starts, at);
                reply(b, cmd::OK_NODATA)
            }
            cmd::RESOURCE_DETACH_BACKING if need(8) => {
                let id = u32_at(b, HDR);
                let Some(r) = o.resources.get_mut(&id) else { return reply(b, cmd::ERR_INVALID_RESOURCE_ID) };
                let n = r.backing.len();
                (r.backing, r.starts, r.covered) = (Vec::new(), Vec::new(), 0);
                o.entries -= n;
                reply(b, cmd::OK_NODATA)
            }
            cmd::SET_SCANOUT if need(24) => {
                let (rect, scanout, id) = (rect_at(b, HDR), u32_at(b, HDR + 16), u32_at(b, HDR + 20));
                if scanout != 0 {
                    return reply(b, cmd::ERR_INVALID_SCANOUT_ID);
                }
                if id == 0 {
                    o.scanout = None;
                    return reply(b, cmd::OK_NODATA);
                }
                let Some(r) = o.resources.get(&id) else { return reply(b, cmd::ERR_INVALID_RESOURCE_ID) };
                if rect.w == 0 || rect.h == 0 || !rect.inside(r.width, r.height) || rect.w > self.max.0 || rect.h > self.max.1 {
                    return reply(b, cmd::ERR_INVALID_PARAMETER);
                }
                o.scanout = Some(Scanout { resource: id, rect, needs_all: true, blob: None });
                reply(b, cmd::OK_NODATA)
            }
            cmd::TRANSFER_TO_HOST_2D if need(32) => {
                let (rect, offset, id) = (rect_at(b, HDR), u64_at(b, HDR + 16), u32_at(b, HDR + 24));
                let Some(r) = o.resources.get(&id) else { return reply(b, cmd::ERR_INVALID_RESOURCE_ID) };
                let expected = u64::from(rect.y) * r.stride() + u64::from(rect.x) * 4;
                if !rect.inside(r.width, r.height) || offset != expected || !r.backed() {
                    return reply(b, cmd::ERR_INVALID_PARAMETER);
                }
                self.stats.transfers.fetch_add(1, Relaxed);
                reply(b, cmd::OK_NODATA)
            }
            cmd::RESOURCE_FLUSH if need(24) => {
                let (rect, id) = (rect_at(b, HDR), u32_at(b, HDR + 16));
                let Some(r) = o.resources.get(&id) else { return reply(b, cmd::ERR_INVALID_RESOURCE_ID) };
                if !rect.inside(r.width, r.height) {
                    return reply(b, cmd::ERR_INVALID_PARAMETER);
                }
                self.flush(o, id, rect, guest);
                reply(b, cmd::OK_NODATA)
            }
            cmd::GET_DISPLAY_INFO..=0x01ff => reply(b, cmd::ERR_UNSPEC),
            _ => reply(b, cmd::ERR_UNSPEC),
        }
    }

    /// `RESOURCE_FLUSH` of `rect` of resource `id`: the part the scanout shows (all of it if it needs all) read from
    /// the backing into the present object, then published, unless a reset overtook the request.
    fn flush(&self, o: &mut Owner, id: u32, rect: Rect, guest: &mut dyn GuestReader) {
        // (The scanout may be left from a blob of this number that the renderer refused: its rectangle is not this resource's.)
        let Some(sc) = o.scanout.filter(|s| s.resource == id && s.blob.is_none()) else { return };
        let r = &o.resources[&id];
        let area = if sc.needs_all { Some(sc.rect) } else { rect.intersect(&sc.rect) };
        let Some(area) = area else { return };
        if !r.backed() {
            return;
        }
        let row = u64::from(area.w) * 4;
        let rows = (MAX_BYTES as u64 / row).max(1) as u32;
        let mut extents = Vec::new();
        let mut y = area.y;
        let end = area.y + area.h;
        o.scratch.resize((u64::from(rows) * row) as usize, 0);
        while y < end {
            let n = rows.min(end - y);
            extents.clear();
            for k in 0..n {
                r.extents(u64::from(y + k) * r.stride() + u64::from(area.x) * 4, row, &mut extents);
            }
            let buf = &mut o.scratch[..(u64::from(n) * row) as usize];
            match guest.read(&extents, buf) {
                Ok(Read::Done) => {}
                _ => return,
            }
            for k in 0..n {
                let at = (u64::from(k) * row) as usize;
                self.present.write_pixels(area.x - sc.rect.x, y + k - sc.rect.y, &buf[at..at + row as usize]);
            }
            self.stats.bytes.fetch_add(u64::from(n) * row, Relaxed);
            y += n;
        }
        if !guest.current() {
            return;
        }
        if let Some(s) = o.scanout.as_mut() {
            s.needs_all = false;
        }
        self.stats.flushes.fetch_add(1, Relaxed);
        let damage = Rect { x: area.x - sc.rect.x, y: area.y - sc.rect.y, w: area.w, h: area.h };
        let big = o.resources[&id].big_endian();
        if let Some(mode) = self.present.publish_flush(sc.rect.w, sc.rect.h, big, damage, self.now()) {
            (self.shown)(Some(mode));
        }
    }

    /// `SET_SCANOUT_BLOB`: rectangle, scanout, resource, width, height, format, padding, four strides, four offsets.
    fn set_scanout_blob(&self, v: &Venus, o: &mut Owner, b: &[u8]) -> Result<(), venus::Refusal> {
        let refuse = |kind, why: String| Err(venus::Refusal::new(kind, why));
        if b.len() < HDR + 72 {
            return refuse(cmd::ERR_INVALID_PARAMETER, format!("{} bytes of 72", b.len() - HDR));
        }
        let word = |at| u32_at(b, HDR + at);
        let (rect, id, format) = (rect_at(b, HDR), word(20), word(32));
        if word(16) != 0 {
            return refuse(cmd::ERR_INVALID_SCANOUT_ID, format!("scanout {}", word(16)));
        }
        if id == 0 {
            o.scanout = None;
            self.screen.end_turn();
            return Ok(());
        }
        let Some(size) = v.blob_size(id) else { return refuse(cmd::ERR_INVALID_RESOURCE_ID, format!("no blob {id}")) };
        let (big_endian, red_first) = match format {
            format::B8G8R8A8 | format::B8G8R8X8 => (false, false),
            format::A8R8G8B8 | format::X8R8G8B8 => (true, false),
            format::R8G8B8A8 | format::R8G8B8X8 => (false, true),
            _ => return refuse(cmd::ERR_INVALID_PARAMETER, format!("format {format}")),
        };
        let l = Layout { width: word(24), height: word(28), stride: word(40), offset: word(56), big_endian, red_first };
        let sides = (1..=MAX_SIDE).contains(&l.width) && (1..=MAX_SIDE).contains(&l.height);
        if !sides || l.stride % 4 != 0 || l.offset % 4 != 0 || l.stride < l.width * 4 || l.end() > size {
            return refuse(cmd::ERR_INVALID_PARAMETER, format!("{l:?} in blob {id} of {size:#x} bytes"));
        }
        if rect.empty() || !rect.inside(l.width, l.height) || rect.w > self.max.0 || rect.h > self.max.1 {
            return refuse(cmd::ERR_INVALID_PARAMETER, format!("{rect:?} of {}x{}", l.width, l.height));
        }
        o.scanout = Some(Scanout { resource: id, rect, needs_all: true, blob: Some(l) });
        Ok(())
    }
    /// `RESOURCE_FLUSH` of a blob: what the 3D thread is to copy, if the scanout shows any of it.
    fn flush_blob(&self, o: &mut Owner, id: u32, rect: Rect) -> Result<Option<Show>, venus::Refusal> {
        let Some(sc) = o.scanout.as_mut().filter(|s| s.resource == id) else { return Ok(None) };
        let Some(layout) = sc.blob else { return Ok(None) };
        if !rect.inside(layout.width, layout.height) {
            return Err(venus::Refusal::new(cmd::ERR_INVALID_PARAMETER, format!("{rect:?} of {}x{}", layout.width, layout.height)));
        }
        let area = if std::mem::take(&mut sc.needs_all) { Some(sc.rect) } else { rect.intersect(&sc.rect) };
        let turn = self.screen.turn().number;
        Ok(area.map(|area| Show { layout, rect: sc.rect, area, turn }))
    }

    /// One control command with 3D offered: a 3D one, or a blob's unref, goes to the 3D thread, which answers it; the rest is
    /// [`VirtioGpu::control`]'s, answered at once unless its fence must wait for 3D commands before it.
    fn control_3d(&self, v: &Arc<Venus>, o: &mut Owner, b: &[u8], overflow: bool, guest: &mut dyn GuestReader) -> Reply {
        if b.len() < HDR || overflow {
            return Reply::Done(Some(self.control(o, b, overflow, guest)));
        }
        let (kind, id) = (u32_at(b, 0), b.get(HDR..HDR + 4).map_or(0, |w| u32_at(w, 0)));
        let command = match venus::parse(b, v.window()) {
            // Linux attaches each buffer of a file to the file's context: a 2D one means nothing there.
            Some(Ok(venus::Command::Attach { .. } | venus::Command::Detach { .. })) if o.resources.contains_key(&id) => {
                venus::Command::Done(reply(b, cmd::OK_NODATA))
            }
            Some(Ok(venus::Command::CreateBlob { .. })) if o.resources.contains_key(&id) => {
                venus::Command::Done(reply(b, cmd::ERR_INVALID_RESOURCE_ID))
            }
            Some(Ok(command)) => command,
            Some(Err(refusal)) => venus::Command::Done(v.refused(b, &refusal)),
            None if kind == cmd::RESOURCE_UNREF && v.is_blob(id) => {
                // (What of it is flushed already is still shown: that is queued before this.)
                o.scanout = o.scanout.filter(|s| s.resource != id);
                venus::Command::Unref { resource: id }
            }
            None if kind == cmd::SET_SCANOUT_BLOB => venus::Command::Done(match self.set_scanout_blob(v, o, b) {
                Ok(()) => reply(b, cmd::OK_NODATA),
                Err(refusal) => v.refused(b, &refusal),
            }),
            None if kind == cmd::RESOURCE_FLUSH && b.len() >= HDR + 24 && v.is_blob(u32_at(b, HDR + 16)) => {
                match self.flush_blob(o, u32_at(b, HDR + 16), rect_at(b, HDR)) {
                    Ok(Some(show)) => venus::Command::Show { resource: u32_at(b, HDR + 16), show },
                    Ok(None) => venus::Command::Done(reply(b, cmd::OK_NODATA)),
                    Err(refusal) => venus::Command::Done(v.refused(b, &refusal)),
                }
            }
            None if kind == cmd::SET_SCANOUT => {
                let r = self.control(o, b, false, guest);
                if o.scanout.is_none_or(|s| s.blob.is_none()) {
                    self.screen.end_turn();
                }
                venus::Command::Done(r)
            }
            None if kind == cmd::RESOURCE_CREATE_2D && v.is_blob(id) => venus::Command::Done(reply(b, cmd::ERR_INVALID_RESOURCE_ID)),
            None => venus::Command::Done(self.control(o, b, false, guest)),
        };
        match command {
            // (One on a ring may have to wait for others there: the 3D thread knows.)
            venus::Command::Done(r) if match u32_at(b, 4) & (cmd::FLAG_FENCE | FLAG_RING) {
                cmd::FLAG_FENCE => !v.after_queued(),
                flags => flags & cmd::FLAG_FENCE == 0,
            } => return Reply::Done(Some(r)),
            command => {
                let (port, ticket) = (lock(&self.port).clone(), guest.ticket());
                v.submit(b, command, Box::new(move |r| {
                    if let Some(port) = port {
                        port.complete(ticket, Some(r));
                    }
                }));
            }
        }
        Reply::Later
    }

    /// An `UPDATE_CURSOR` to a blob, whose image the 3D thread is to fetch.
    fn blob_cursor(&self, v: &Venus, b: &[u8]) -> Option<venus::Command> {
        if b.len() < HDR + 28 || u32_at(b, 0) != cmd::UPDATE_CURSOR || u32_at(b, HDR) != 0 {
            return None;
        }
        let resource = u32_at(b, HDR + 16);
        if !v.is_blob(resource) {
            return None;
        }
        self.stats.cursor_updates.fetch_add(1, Relaxed);
        let (x, y) = (u32_at(b, HDR + 4) as i32, u32_at(b, HDR + 8) as i32);
        let number = self.screen.next_cursor(Cursor { visible: true, x, y, hot_x: u32_at(b, HDR + 20), hot_y: u32_at(b, HDR + 24) });
        Some(venus::Command::Cursor { resource, number })
    }
    /// One cursor command (no reply body).
    fn cursor(&self, o: &mut Owner, b: &[u8], guest: &mut dyn GuestReader) -> u32 {
        if b.len() < HDR + 16 {
            return cmd::ERR_UNSPEC;
        }
        let scanout = u32_at(b, HDR);
        let (x, y) = (u32_at(b, HDR + 4) as i32, u32_at(b, HDR + 8) as i32);
        match u32_at(b, 0) {
            cmd::MOVE_CURSOR => {
                if scanout != 0 {
                    return cmd::ERR_INVALID_SCANOUT_ID;
                }
                self.stats.cursor_moves.fetch_add(1, Relaxed);
                self.screen.move_cursor(x, y);
                cmd::OK_NODATA
            }
            cmd::UPDATE_CURSOR if b.len() >= HDR + 28 => {
                if scanout != 0 {
                    return cmd::ERR_INVALID_SCANOUT_ID;
                }
                let (id, hot_x, hot_y) = (u32_at(b, HDR + 16), u32_at(b, HDR + 20), u32_at(b, HDR + 24));
                self.stats.cursor_updates.fetch_add(1, Relaxed);
                if id == 0 {
                    let last = self.screen.turn().cursor;
                    self.screen.set_cursor(Cursor { visible: false, x, y, ..last }, None);
                    return cmd::OK_NODATA;
                }
                let Some(r) = o.resources.get(&id) else { return cmd::ERR_INVALID_RESOURCE_ID };
                if !r.backed() {
                    return cmd::ERR_INVALID_PARAMETER;
                }
                let (w, h) = (r.width.min(CURSOR), r.height.min(CURSOR));
                let mut extents = Vec::new();
                for row in 0..h {
                    r.extents(u64::from(row) * r.stride(), u64::from(w) * 4, &mut extents);
                }
                let mut rows = vec![0u8; (w * h * 4) as usize];
                if guest.read(&extents, &mut rows) != Ok(Read::Done) || !guest.current() {
                    return cmd::ERR_UNSPEC;
                }
                let mut image = vec![0u8; (CURSOR * CURSOR * 4) as usize];
                for row in 0..h as usize {
                    for col in 0..w as usize {
                        let p = &rows[(row * w as usize + col) * 4..][..4];
                        // The fourth byte is alpha even in an X format: Linux's virtio_gpu makes every dumb buffer,
                        // its cursor's too, B8G8R8X8 and puts ARGB8888 pixels in it (QEMU keeps the byte as well).
                        let bgra = match r.format {
                            format::B8G8R8A8 | format::B8G8R8X8 => [p[0], p[1], p[2], p[3]],
                            _ => [p[3], p[2], p[1], p[0]],
                        };
                        image[(row * CURSOR as usize + col) * 4..][..4].copy_from_slice(&bgra);
                    }
                }
                self.screen.set_cursor(Cursor { visible: true, x, y, hot_x, hot_y }, Some(&image));
                cmd::OK_NODATA
            }
            _ => cmd::ERR_UNSPEC,
        }
    }
}

/// A reply header of `kind` for request `b` (its fence flag, fence id, context and ring echoed).
pub(super) fn reply(b: &[u8], kind: u32) -> Vec<u8> {
    let mut r = vec![0u8; HDR];
    r[..4].copy_from_slice(&kind.to_le_bytes());
    if b.len() >= HDR {
        let flags = u32_at(b, 4) & cmd::FLAG_FENCE;
        r[4..8].copy_from_slice(&flags.to_le_bytes());
        r[8..24].copy_from_slice(&b[8..24]);
    }
    r
}

impl VirtioGpu {
    fn now(&self) -> Instant {
        #[cfg(test)]
        if let Some(t) = *lock(&self.frozen) {
            return t;
        }
        Instant::now()
    }
}

impl Model for VirtioGpu {
    fn device_id(&self) -> u32 {
        DEVICE_ID
    }
    fn features(&self) -> u64 {
        F_EDID | if self.venus.is_some() { F_3D } else { 0 }
    }
    fn accepts(&self, _: u64) -> bool {
        true
    }
    /// `events_read`, `events_clear` (reads 0), `num_scanouts` 1, `num_capsets` 0 (with 3D, one for each of Venus and Neptune that is on).
    fn config(&self) -> Vec<u8> {
        let mut c = vec![0u8; 16];
        c[..4].copy_from_slice(&self.events.load(SeqCst).to_le_bytes());
        c[8..12].copy_from_slice(&1u32.to_le_bytes());
        c[12] = self.venus.as_ref().map_or(0, |v| v.capsets().len() as u8);
        c
    }
    /// `events_clear` (offset 4): each 1 bit written clears that bit of `events_read`; other fields are read-only.
    fn config_write(&self, offset: u64, bytes: &[u8]) {
        for (i, &v) in bytes.iter().enumerate() {
            let at = offset + i as u64;
            if (4..8).contains(&at) {
                self.events.fetch_and(!(u32::from(v) << (8 * (at - 4))), SeqCst);
            }
        }
    }
    fn queues(&self) -> &[QueueSpec] {
        &self.queues
    }
    /// Display controller (03H), VGA compatible (00H): the virtio-vga shape (design 3.1).
    fn pci_class(&self) -> (PciClassCode, u8) {
        (PciClassCode::DisplayController, 0x00)
    }
    fn request(&self, _: u16, _: &[u8], _: bool, _: usize) -> Reply {
        unreachable!("the owner calls request_with")
    }
    fn request_with(&self, queue: u16, readable: &[u8], last: bool, writable: usize, guest: &mut dyn GuestReader) -> Reply {
        let mut o = lock(&self.owner);
        let incarnation = self.incarnation.load(SeqCst);
        if o.incarnation != incarnation {
            o.incarnation = incarnation;
            o.forget();
        }
        let q = usize::from(queue).min(1);
        if o.pieces[q].len() + readable.len() > MAX_REQUEST {
            o.overflow[q] = true;
        } else {
            o.pieces[q].extend_from_slice(readable);
        }
        if !last {
            return Reply::Done(None);
        }
        let bytes = std::mem::take(&mut o.pieces[q]);
        let overflow = std::mem::take(&mut o.overflow[q]);
        if queue == CURSORQ {
            let blob = self.venus.as_ref().filter(|_| !overflow).and_then(|v| Some((v, self.blob_cursor(v, &bytes)?)));
            if let Some((v, command)) = blob {
                let (port, ticket) = (lock(&self.port).clone(), guest.ticket());
                v.submit(&bytes, command, Box::new(move |r| {
                    if let Some(port) = port {
                        port.complete(ticket, (writable >= HDR).then_some(r));
                    }
                }));
                return Reply::Later;
            }
            let kind = self.cursor(&mut o, &bytes, guest);
            return Reply::Done((writable >= HDR).then(|| reply(&bytes, kind)));
        }
        if let Some(v) = &self.venus {
            return self.control_3d(v, &mut o, &bytes, overflow, guest);
        }
        Reply::Done(Some(self.control(&mut o, &bytes, overflow, guest)))
    }
    fn started(&self, port: ModelPort) {
        *lock(&self.port) = Some(port);
    }
    /// Records only: the owner forgets the resources at its next request; the picture returns to the fallback now.
    fn reset(&self) {
        self.incarnation.fetch_add(1, SeqCst);
        self.events.store(0, SeqCst);
        *lock(&self.port) = None;
        if let Some(v) = &self.venus {
            v.reset();
        }
        self.screen.reset();
    }
    fn drain(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::COMMON_LEN;
    use std::sync::atomic::{AtomicBool, Ordering::Acquire};

    /// Guest RAM for the tests: `ram` at guest-physical `BASE`; reads count, and a reset can be scripted to overtake
    /// the request after a number of reads.
    const BASE: u64 = 0x10_0000;
    struct Ram {
        ram: Vec<u8>,
        reads: usize,
        cancel_after: Option<usize>,
        current: bool,
    }
    impl Ram {
        fn new(len: usize) -> Ram {
            Ram { ram: vec![0; len], reads: 0, cancel_after: None, current: true }
        }
        fn poke(&mut self, gpa: u64, bytes: &[u8]) {
            let at = (gpa - BASE) as usize;
            self.ram[at..at + bytes.len()].copy_from_slice(bytes);
        }
    }
    impl GuestReader for Ram {
        fn read(&mut self, extents: &[(u64, usize)], bytes: &mut [u8]) -> crate::Result<Read> {
            if !extents.iter().all(|&(g, n)| self.in_ram(g, n as u64)) {
                return Ok(Read::Outside);
            }
            if self.cancel_after.is_some_and(|n| self.reads >= n) {
                self.current = false;
                return Ok(Read::Canceled);
            }
            self.reads += 1;
            let mut at = 0;
            for &(g, n) in extents {
                let s = (g - BASE) as usize;
                bytes[at..at + n].copy_from_slice(&self.ram[s..s + n]);
                at += n;
            }
            Ok(Read::Done)
        }
        fn in_ram(&self, gpa: u64, len: u64) -> bool {
            gpa >= BASE && gpa + len <= BASE + self.ram.len() as u64
        }
        fn current(&self) -> bool {
            self.current
        }
        fn ticket(&self) -> crate::virtio::Ticket {
            crate::virtio::Ticket::test(0)
        }
    }

    struct Rig {
        gpu: Arc<VirtioGpu>,
        ram: Ram,
        shown: Arc<Mutex<Vec<Option<Mode>>>>,
        fence: u64,
    }
    fn rig(max: (u32, u32)) -> Rig {
        let shown = Arc::new(Mutex::new(Vec::new()));
        let s = shown.clone();
        let gpu = VirtioGpu::new((1024, 768), max, None, Box::new(move |m| s.lock().unwrap().push(m))).unwrap();
        Rig { gpu, ram: Ram::new(4 << 20), shown, fence: 0 }
    }
    fn hdr(kind: u32, fence: Option<u64>) -> Vec<u8> {
        let mut b = vec![0u8; HDR];
        b[..4].copy_from_slice(&kind.to_le_bytes());
        if let Some(f) = fence {
            b[4..8].copy_from_slice(&cmd::FLAG_FENCE.to_le_bytes());
            b[8..16].copy_from_slice(&f.to_le_bytes());
        }
        b[16..20].copy_from_slice(&7u32.to_le_bytes());
        b
    }
    fn words(b: &mut Vec<u8>, ws: &[u32]) {
        for w in ws {
            b.extend(w.to_le_bytes());
        }
    }
    impl Rig {
        /// A control command; its reply.
        fn ctl(&mut self, kind: u32, body: &[u32]) -> Vec<u8> {
            let mut b = hdr(kind, None);
            words(&mut b, body);
            self.raw(CONTROLQ, &b)
        }
        fn raw(&mut self, q: u16, b: &[u8]) -> Vec<u8> {
            match self.gpu.request_with(q, b, true, 4096, &mut self.ram) {
                Reply::Done(r) => r.unwrap_or_default(),
                Reply::Busy | Reply::Later => panic!("no answer"),
            }
        }
        fn ok(&mut self, kind: u32, body: &[u32]) {
            let r = self.ctl(kind, body);
            assert_eq!(u32_at(&r, 0), cmd::OK_NODATA, "{kind:#x} {body:?}");
        }
        fn err(&mut self, kind: u32, body: &[u32]) -> u32 {
            u32_at(&self.ctl(kind, body), 0)
        }
        /// A `w` x `h` B8G8R8X8 resource `id` backed by 4 KiB pages from `gpa`, pixel (x, y) = `px(x, y)`.
        fn resource(&mut self, id: u32, w: u32, h: u32, gpa: u64, px: impl Fn(u32, u32) -> u32) {
            self.ok(cmd::RESOURCE_CREATE_2D, &[id, format::B8G8R8X8, w, h]);
            let bytes = u64::from(w) * u64::from(h) * 4;
            let pages = bytes.div_ceil(4096);
            let mut b = hdr(cmd::RESOURCE_ATTACH_BACKING, None);
            words(&mut b, &[id, pages as u32]);
            for p in 0..pages {
                b.extend((gpa + 4096 * p).to_le_bytes());
                b.extend(4096u32.to_le_bytes());
                b.extend(0u32.to_le_bytes());
            }
            assert_eq!(u32_at(&self.raw(CONTROLQ, &b), 0), cmd::OK_NODATA);
            self.paint(w, h, gpa, px);
        }
        fn paint(&mut self, w: u32, h: u32, gpa: u64, px: impl Fn(u32, u32) -> u32) {
            for y in 0..h {
                let row: Vec<u8> = (0..w).flat_map(|x| px(x, y).to_le_bytes()).collect();
                self.ram.poke(gpa + u64::from(y * w * 4), &row);
            }
        }
        fn word(&self, f: u64) -> u64 {
            self.gpu.present.shared.word(f).load(Relaxed)
        }
        fn pixel(&self, x: u32, y: u32) -> u32 {
            let b = self.gpu.present.shared.read_data(u64::from(y) * self.gpu.present.stride() + u64::from(x) * 4, 4);
            u32::from_le_bytes(b.try_into().unwrap())
        }
        fn fence(&mut self) -> u64 {
            self.fence += 1;
            self.fence
        }
    }
    fn pat(x: u32, y: u32) -> u32 {
        x * 3 + y * 1000 + 0x0100_0000
    }

    /// The configuration space and its `events_clear`; identity; queues.
    #[test]
    fn config_and_identity() {
        let r = rig((3840, 2160));
        let g = &r.gpu;
        assert_eq!((g.device_id(), g.features()), (16, F_EDID));
        assert_eq!(g.pci_class().1, 0);
        assert_eq!(g.config(), [0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(g.queues().iter().map(|q| q.max).collect::<Vec<_>>(), [256, 16]);
        g.set_size(1600, 900).unwrap();
        assert_eq!(u32_at(&g.config(), 0), EVENT_DISPLAY);
        g.config_write(0, &[0]);
        assert_eq!(u32_at(&g.config(), 0), EVENT_DISPLAY, "events_read is read-only");
        g.config_write(4, &1u32.to_le_bytes());
        assert_eq!(u32_at(&g.config(), 0), 0, "events_clear clears");
        g.set_size(1600, 900).unwrap();
        assert_eq!(u32_at(&g.config(), 0), 0, "the same size again changes nothing");
        // limits
        for (w, h) in [(63, 900), (1600, 63), (3841, 900), (1600, 2161)] {
            assert_eq!(g.set_size(w, h), Err(SizeError::Limits { max_width: 3840, max_height: 2160 }), "{w} x {h}");
        }
        assert_eq!(g.size(), (1600, 900));
    }

    /// Display info and EDID report the requested size; fences and context are echoed.
    #[test]
    fn display_info_edid_and_fences() {
        let mut r = rig((3840, 2160));
        let info = r.ctl(cmd::GET_DISPLAY_INFO, &[]);
        assert_eq!(info.len(), HDR + 16 * 24);
        assert_eq!(u32_at(&info, 0), cmd::OK_DISPLAY_INFO);
        assert_eq!((0..6).map(|i| u32_at(&info, HDR + 4 * i)).collect::<Vec<_>>(), [0, 0, 1024, 768, 1, 0]);
        assert!(info[HDR + 24..].iter().all(|&b| b == 0), "other scanouts disabled");
        r.gpu.set_size(1280, 720).unwrap();
        let edid = r.ctl(cmd::GET_EDID, &[0, 0]);
        assert_eq!(u32_at(&edid, 0), cmd::OK_EDID);
        assert_eq!(u32_at(&edid, HDR), 128);
        assert_eq!(&edid[HDR + 8..HDR + 8 + 128], &edid::block(1280, 720)[..]);
        assert_eq!(r.err(cmd::GET_EDID, &[1, 0]), cmd::ERR_INVALID_SCANOUT_ID);
        let f = r.fence();
        let mut b = hdr(cmd::GET_DISPLAY_INFO, Some(f));
        b[20] = 3;
        let reply = r.raw(CONTROLQ, &b);
        assert_eq!((u32_at(&reply, 4), u64_at(&reply, 8), u32_at(&reply, 16), reply[20]), (1, f, 7, 3), "fence echoed");
        assert_eq!(u32_at(&r.ctl(cmd::GET_DISPLAY_INFO, &[]), 4), 0, "no fence flag without one");
        // unknown and 3D commands, a short request
        assert_eq!(r.err(0x0200, &[]), cmd::ERR_UNSPEC);
        assert_eq!(r.err(0x0108, &[0]), cmd::ERR_UNSPEC);
        assert_eq!(u32_at(&r.raw(CONTROLQ, &[1, 2, 3]), 0), cmd::ERR_UNSPEC);
    }

    /// Resource validation: ids, formats, sides, backing in RAM, transfer offsets and coverage, the scanout's bounds.
    #[test]
    fn validation() {
        let mut r = rig((1920, 1080));
        assert_eq!(r.err(cmd::RESOURCE_CREATE_2D, &[0, format::B8G8R8X8, 64, 64]), cmd::ERR_INVALID_RESOURCE_ID);
        assert_eq!(r.err(cmd::RESOURCE_CREATE_2D, &[1, 67, 64, 64]), cmd::ERR_INVALID_PARAMETER, "R8G8B8A8");
        assert_eq!(r.err(cmd::RESOURCE_CREATE_2D, &[1, format::B8G8R8X8, 0, 64]), cmd::ERR_INVALID_PARAMETER);
        assert_eq!(r.err(cmd::RESOURCE_CREATE_2D, &[1, format::B8G8R8X8, 64, 16385]), cmd::ERR_INVALID_PARAMETER);
        r.ok(cmd::RESOURCE_CREATE_2D, &[1, format::X8R8G8B8, 64, 64]);
        assert_eq!(r.err(cmd::RESOURCE_CREATE_2D, &[1, format::B8G8R8X8, 64, 64]), cmd::ERR_INVALID_RESOURCE_ID, "in use");
        // backing outside RAM, of zero length, too many entries, a short list
        let attach = |r: &mut Rig, id: u32, entries: &[(u64, u32)], n: u32| {
            let mut b = hdr(cmd::RESOURCE_ATTACH_BACKING, None);
            words(&mut b, &[id, n]);
            for &(g, l) in entries {
                b.extend(g.to_le_bytes());
                b.extend(l.to_le_bytes());
                b.extend(0u32.to_le_bytes());
            }
            u32_at(&r.raw(CONTROLQ, &b), 0)
        };
        assert_eq!(attach(&mut r, 9, &[(BASE, 4096)], 1), cmd::ERR_INVALID_RESOURCE_ID);
        assert_eq!(attach(&mut r, 1, &[(0x1000, 4096)], 1), cmd::ERR_INVALID_PARAMETER, "outside RAM");
        assert_eq!(attach(&mut r, 1, &[(BASE, 0)], 1), cmd::ERR_INVALID_PARAMETER, "empty entry");
        assert_eq!(attach(&mut r, 1, &[(BASE, 4096)], 2), cmd::ERR_INVALID_PARAMETER, "list shorter than nr_entries");
        assert_eq!(attach(&mut r, 1, &[(BASE, 8192)], 1), cmd::OK_NODATA);
        assert_eq!(attach(&mut r, 1, &[(BASE, 16384)], 1), cmd::ERR_UNSPEC, "already backed");
        // transfer: covered? (8 KiB of 16 KiB)
        assert_eq!(r.err(cmd::TRANSFER_TO_HOST_2D, &[0, 0, 64, 64, 0, 0, 1, 0]), cmd::ERR_INVALID_PARAMETER, "backing short");
        r.ok(cmd::RESOURCE_DETACH_BACKING, &[1, 0]);
        assert_eq!(attach(&mut r, 1, &[(BASE, 16384)], 1), cmd::OK_NODATA);
        r.ok(cmd::TRANSFER_TO_HOST_2D, &[0, 0, 64, 64, 0, 0, 1, 0]);
        r.ok(cmd::TRANSFER_TO_HOST_2D, &[4, 2, 8, 8, 2 * 256 + 16, 0, 1, 0]);
        assert_eq!(r.err(cmd::TRANSFER_TO_HOST_2D, &[4, 2, 8, 8, 0, 0, 1, 0]), cmd::ERR_INVALID_PARAMETER, "offset");
        assert_eq!(r.err(cmd::TRANSFER_TO_HOST_2D, &[60, 0, 8, 8, 240, 0, 1, 0]), cmd::ERR_INVALID_PARAMETER, "outside");
        assert_eq!(r.err(cmd::TRANSFER_TO_HOST_2D, &[0, 0, 8, 8, 0, 0, 2, 0]), cmd::ERR_INVALID_RESOURCE_ID);
        // scanout
        assert_eq!(r.err(cmd::SET_SCANOUT, &[0, 0, 64, 64, 1, 1]), cmd::ERR_INVALID_SCANOUT_ID);
        assert_eq!(r.err(cmd::SET_SCANOUT, &[0, 0, 64, 64, 0, 5]), cmd::ERR_INVALID_RESOURCE_ID);
        assert_eq!(r.err(cmd::SET_SCANOUT, &[1, 0, 64, 64, 0, 1]), cmd::ERR_INVALID_PARAMETER, "past the resource");
        assert_eq!(r.err(cmd::SET_SCANOUT, &[0, 0, 0, 64, 0, 1]), cmd::ERR_INVALID_PARAMETER, "empty");
        r.ok(cmd::SET_SCANOUT, &[0, 0, 64, 64, 0, 1]);
        r.ok(cmd::SET_SCANOUT, &[0, 0, 0, 0, 0, 0]);
        assert_eq!(r.err(cmd::RESOURCE_FLUSH, &[0, 0, 65, 64, 1, 0]), cmd::ERR_INVALID_PARAMETER);
        r.ok(cmd::RESOURCE_UNREF, &[1, 0]);
        assert_eq!(r.err(cmd::RESOURCE_UNREF, &[1, 0]), cmd::ERR_INVALID_RESOURCE_ID);
        assert_eq!(r.err(cmd::RESOURCE_DETACH_BACKING, &[1, 0]), cmd::ERR_INVALID_RESOURCE_ID);
    }

    /// `SET_SCANOUT` larger than `max_width x max_height` is refused and the picture stays.
    #[test]
    fn scanout_beyond_the_maximum() {
        let mut r = rig((640, 480));
        r.resource(1, 640, 480, BASE, pat);
        r.ok(cmd::SET_SCANOUT, &[0, 0, 640, 480, 0, 1]);
        r.ok(cmd::RESOURCE_FLUSH, &[0, 0, 640, 480, 1, 0]);
        let seq = r.word(8 * 3);
        r.resource(2, 800, 600, BASE + (2 << 20), |_, _| 0);
        assert_eq!(r.err(cmd::SET_SCANOUT, &[0, 0, 800, 600, 0, 2]), cmd::ERR_INVALID_PARAMETER);
        r.ok(cmd::RESOURCE_FLUSH, &[0, 0, 640, 480, 1, 0]);
        assert_eq!((r.word(field::WIDTH), r.word(field::HEIGHT)), (640, 480), "the previous scanout stays");
        assert!(r.word(8 * 3) > seq);
        assert_eq!(r.pixel(5, 5), pat(5, 5));
        r.ok(cmd::SET_SCANOUT, &[100, 50, 640, 430, 0, 2]);
    }

    /// A flush shows the scanout's part of the resource; the first after SET_SCANOUT reads all of it (needs all),
    /// later ones only their rectangle; damage unions and restarts; the shown mode is reported once.
    #[test]
    fn flush_needs_all_and_damage() {
        let mut r = rig((1024, 768));
        r.resource(1, 300, 200, BASE, pat);
        assert_eq!(r.word(field::ENABLED), 0);
        // a scanout at (10, 20) of the resource, 256 x 128
        r.ok(cmd::SET_SCANOUT, &[10, 20, 256, 128, 0, 1]);
        assert_eq!(r.word(field::ENABLED), 0, "nothing new until a flush");
        // a partial first flush still reads the whole scanout
        assert_eq!(r.word(field::FLUSH_SEQ), 0);
        r.ok(cmd::RESOURCE_FLUSH, &[15, 25, 2, 2, 1, 0]);
        assert_eq!(r.word(field::ENABLED), 1);
        assert_eq!(r.word(field::FLUSH_SEQ), 1);
        assert_eq!((r.word(field::WIDTH), r.word(field::HEIGHT), r.word(field::FORMAT)), (256, 128, 0));
        for (x, y) in [(0, 0), (255, 127), (100, 64)] {
            assert_eq!(r.pixel(x, y), pat(x + 10, y + 20), "({x}, {y})");
        }
        assert_eq!(r.word(field::STRIDE), 4096);
        let damage = |r: &Rig| [field::DAMAGE_SINCE, field::DAMAGE_X, field::DAMAGE_Y, field::DAMAGE_W, field::DAMAGE_H].map(|f| r.word(f));
        assert_eq!(damage(&r), [0, 0, 0, 256, 128], "a mode change damages all");
        assert_eq!(r.shown.lock().unwrap().as_slice(), [Some(r.gpu.present.mode(256, 128, false))]);
        // the guest changes pixels everywhere; a flush of a small rectangle copies only it
        r.paint(300, 200, BASE, |x, y| pat(x, y) ^ 0xff);
        let t0 = Instant::now();
        *r.gpu.frozen.lock().unwrap() = Some(t0);
        let seq = r.word(24);
        r.ok(cmd::RESOURCE_FLUSH, &[20, 30, 4, 3, 1, 0]);
        assert_eq!(r.pixel(10, 10), pat(20, 30) ^ 0xff);
        assert_eq!(r.pixel(0, 0), pat(10, 20), "outside the flush: old");
        assert_eq!(r.word(24), seq + 2, "one publication");
        assert_eq!(damage(&r), [seq, 10, 10, 4, 3], "the old union covered all: a new one starts");
        // within 100 ms the union grows; `since` stays
        r.ok(cmd::RESOURCE_FLUSH, &[200, 100, 10, 10, 1, 0]);
        assert_eq!(damage(&r), [seq, 10, 10, 190, 80], "grows");
        assert_eq!(r.shown.lock().unwrap().len(), 1, "the same mode is not reported again");
        // a flush outside the scanout publishes nothing
        let seq = r.word(24);
        let flush_seq = r.word(field::FLUSH_SEQ);
        r.ok(cmd::RESOURCE_FLUSH, &[280, 180, 10, 10, 1, 0]);
        assert_eq!((r.word(24), r.word(field::FLUSH_SEQ)), (seq, flush_seq));
        // after 100 ms a new union starts at this flush
        *r.gpu.frozen.lock().unwrap() = Some(t0 + UNION_AGE + Duration::from_millis(1));
        let seq = r.word(24);
        r.ok(cmd::RESOURCE_FLUSH, &[20, 30, 4, 3, 1, 0]);
        assert_eq!(damage(&r), [seq, 10, 10, 4, 3]);
        r.ok(cmd::RESOURCE_FLUSH, &[40, 40, 2, 2, 1, 0]);
        assert_eq!(damage(&r), [seq, 10, 10, 22, 12], "the union of both");
        // a flush of another resource does not show
        r.resource(2, 64, 64, BASE + (1 << 20), |_, _| 0xdead);
        r.ok(cmd::RESOURCE_FLUSH, &[0, 0, 64, 64, 2, 0]);
        assert_eq!(r.pixel(0, 0), pat(10, 20));
        // rebinding (a flip) to resource 2 at its size: the mode changes, all read
        r.ok(cmd::SET_SCANOUT, &[0, 0, 64, 64, 0, 2]);
        r.ok(cmd::RESOURCE_FLUSH, &[0, 0, 1, 1, 2, 0]);
        assert_eq!(r.pixel(63, 63), 0xdead);
        assert_eq!(r.shown.lock().unwrap().last().copied().flatten().map(|m| (m.width, m.height)), Some((64, 64)));
        let s = &r.gpu.stats;
        assert!(s.flushes.load(Relaxed) >= 6 && s.bytes.load(Relaxed) > 0);
    }

    /// Detach or unref: the picture keeps its last state; a flush of an unbacked resource reads nothing.
    #[test]
    fn detached_resources_keep_the_picture() {
        let mut r = rig((640, 480));
        r.resource(1, 64, 64, BASE, pat);
        r.ok(cmd::SET_SCANOUT, &[0, 0, 64, 64, 0, 1]);
        r.ok(cmd::RESOURCE_FLUSH, &[0, 0, 64, 64, 1, 0]);
        let reads = r.ram.reads;
        r.ok(cmd::RESOURCE_DETACH_BACKING, &[1, 0]);
        let seq = r.word(24);
        r.ok(cmd::RESOURCE_FLUSH, &[0, 0, 64, 64, 1, 0]);
        assert_eq!((r.word(24), r.ram.reads), (seq, reads), "nothing read or published");
        assert_eq!(r.pixel(3, 3), pat(3, 3));
        r.ok(cmd::RESOURCE_UNREF, &[1, 0]);
        assert_eq!(r.word(field::ENABLED), 1);
    }

    /// A reset during a flush: the copy is canceled and nothing is published; the reset publishes the fallback, and
    /// the next request forgets every resource.
    #[test]
    fn reset_during_a_flush() {
        let mut r = rig((2048, 2048));
        // 2048 x 1024: 8 MiB, more than one batch
        r.ram = Ram::new(9 << 20);
        r.resource(1, 1024, 1024, BASE, pat);
        r.ok(cmd::SET_SCANOUT, &[0, 0, 1024, 1024, 0, 1]);
        r.ok(cmd::RESOURCE_FLUSH, &[0, 0, 1024, 1024, 1, 0]);
        assert_eq!(r.shown.lock().unwrap().len(), 1);
        r.paint(1024, 1024, BASE, |_, _| 0x55);
        r.ram.cancel_after = Some(r.ram.reads + 1);
        let seq = r.word(24);
        r.ok(cmd::RESOURCE_FLUSH, &[0, 0, 1024, 1024, 1, 0]);
        assert_eq!(r.word(24), seq, "no publication for the overtaken flush");
        assert_eq!(r.pixel(0, 0), 0x55, "the first batch landed");
        assert_eq!(r.pixel(0, 1023), pat(0, 1023), "the rest did not");
        let flush_seq = r.word(field::FLUSH_SEQ);
        r.gpu.reset();
        assert_eq!((r.word(field::ENABLED), r.word(field::CURSOR_VISIBLE)), (0, 0));
        assert_eq!(r.word(field::FLUSH_SEQ), flush_seq + 1, "publish_disabled bumps flush_seq");
        assert_eq!(r.word(24) % 2, 0);
        assert_eq!(r.shown.lock().unwrap().last(), Some(&None), "back to the fallback");
        r.ram.cancel_after = None;
        r.ram.current = true;
        assert_eq!(r.err(cmd::RESOURCE_FLUSH, &[0, 0, 1, 1, 1, 0]), cmd::ERR_INVALID_RESOURCE_ID, "forgotten");
        assert_eq!(u32_at(&r.gpu.config(), 0), 0);
        // a reset with nothing shown reports nothing
        let n = r.shown.lock().unwrap().len();
        r.gpu.reset();
        assert_eq!(r.shown.lock().unwrap().len(), n);
    }

    #[test]
    fn extents_end_with_the_backing() {
        let (backing, starts) = (vec![(BASE, 100), (BASE + 4096, 60)], vec![0, 100]);
        let r = Resource { format: format::B8G8R8X8, width: 4, height: 4, backing, starts, covered: 160 };
        let of = |offset, len| {
            let mut out = Vec::new();
            r.extents(offset, len, &mut out);
            out
        };
        assert_eq!(of(90, 20), [(BASE + 90, 10), (BASE + 4096, 10)]);
        assert_eq!(of(150, 20), [(BASE + 4096 + 50, 10)]);
        assert_eq!((of(160, 4), of(400, 4)), (vec![], vec![]));
    }

    /// Caps: resources and backing entries; a request past MAX_REQUEST.
    #[test]
    fn caps() {
        let mut r = rig((640, 480));
        for id in 1..=MAX_RESOURCES as u32 {
            r.ok(cmd::RESOURCE_CREATE_2D, &[id, format::B8G8R8X8, 1, 1]);
        }
        assert_eq!(r.err(cmd::RESOURCE_CREATE_2D, &[5000, format::B8G8R8X8, 1, 1]), cmd::ERR_OUT_OF_MEMORY);
        r.ok(cmd::RESOURCE_UNREF, &[1, 0]);
        r.ok(cmd::RESOURCE_CREATE_2D, &[5000, format::B8G8R8X8, 16384, 16384]);
        // nr_entries over a resource's cap
        assert_eq!(r.err(cmd::RESOURCE_ATTACH_BACKING, &[5000, MAX_RESOURCE_ENTRIES as u32 + 1]), cmd::ERR_OUT_OF_MEMORY);
        // a backing larger than the picture (viogpudo attaches its whole frame segment)
        r.ok(cmd::RESOURCE_UNREF, &[2, 0]);
        r.ok(cmd::RESOURCE_CREATE_2D, &[2, format::B8G8R8X8, 1, 1]);
        let mut b = hdr(cmd::RESOURCE_ATTACH_BACKING, None);
        words(&mut b, &[2, 4]);
        for k in 0..4u64 {
            b.extend((BASE + 4096 * k).to_le_bytes());
            b.extend(4096u32.to_le_bytes());
            b.extend(0u32.to_le_bytes());
        }
        assert_eq!(u32_at(&r.raw(CONTROLQ, &b), 0), cmd::OK_NODATA);
        // pieces past MAX_REQUEST
        let piece = vec![0u8; 1 << 16];
        let g = &r.gpu;
        for _ in 0..MAX_REQUEST / piece.len() + 1 {
            assert!(matches!(g.request_with(CONTROLQ, &piece, false, 64, &mut r.ram), Reply::Done(None)));
        }
        let mut last = hdr(cmd::GET_DISPLAY_INFO, None);
        last.truncate(8);
        let Reply::Done(Some(reply)) = g.request_with(CONTROLQ, &last, true, 64, &mut r.ram) else { panic!() };
        assert_eq!(u32_at(&reply, 0), cmd::ERR_OUT_OF_MEMORY);
        // the next request is whole again, and pieces join
        let b = hdr(cmd::GET_DISPLAY_INFO, None);
        assert!(matches!(g.request_with(CONTROLQ, &b[..10], false, 512, &mut r.ram), Reply::Done(None)));
        let Reply::Done(Some(reply)) = g.request_with(CONTROLQ, &b[10..], true, 512, &mut r.ram) else { panic!() };
        assert_eq!(u32_at(&reply, 0), cmd::OK_DISPLAY_INFO);
    }

    /// The cursor queue: update reads the image (converted to B, G, R, A), move only moves, resource 0 hides; replies
    /// only where the chain has room.
    #[test]
    fn cursor() {
        let mut r = rig((640, 480));
        r.ok(cmd::RESOURCE_CREATE_2D, &[3, format::A8R8G8B8, 64, 64]);
        let mut b = hdr(cmd::RESOURCE_ATTACH_BACKING, None);
        words(&mut b, &[3, 1]);
        b.extend(BASE.to_le_bytes());
        b.extend(16384u32.to_le_bytes());
        b.extend(0u32.to_le_bytes());
        r.raw(CONTROLQ, &b);
        // A, R, G, B bytes: pixel (x, y) = [0x80, x, y, 7]
        let image: Vec<u8> = (0..64u8).flat_map(|y| (0..64u8).flat_map(move |x| [0x80, x, y, 7])).collect();
        r.ram.poke(BASE, &image);
        let cur_on = |kind: u32, scanout: u32, x: u32, y: u32, id: u32, hx: u32, hy: u32| {
            let mut b = hdr(kind, None);
            words(&mut b, &[scanout, x, y, 0, id, hx, hy, 0]);
            b
        };
        let cur = |kind: u32, x: u32, y: u32, id: u32, hx: u32, hy: u32| cur_on(kind, 0, x, y, id, hx, hy);
        // Nonzero scanout_id is rejected on both MOVE_CURSOR and UPDATE_CURSOR without publishing.
        let seq0 = r.word(24);
        assert_eq!(u32_at(&r.raw(CURSORQ, &cur_on(cmd::UPDATE_CURSOR, 1, 10, 20, 3, 0, 0)), 0), cmd::ERR_INVALID_SCANOUT_ID);
        assert_eq!(u32_at(&r.raw(CURSORQ, &cur_on(cmd::MOVE_CURSOR, 2, 10, 20, 3, 0, 0)), 0), cmd::ERR_INVALID_SCANOUT_ID);
        assert_eq!(r.word(24), seq0, "invalid scanout publishes nothing");
        assert_eq!((r.gpu.stats.cursor_updates.load(Relaxed), r.gpu.stats.cursor_moves.load(Relaxed)), (0, 0));

        // Publish a flush first so FLUSH_SEQ is nonzero, then verify cursor updates/moves leave FLUSH_SEQ untouched.
        r.resource(1, 64, 64, BASE + 32768, pat);
        r.ok(cmd::SET_SCANOUT, &[0, 0, 64, 64, 0, 1]);
        r.ok(cmd::RESOURCE_FLUSH, &[0, 0, 64, 64, 1, 0]);
        let flush_seq = r.word(field::FLUSH_SEQ);
        assert_eq!(flush_seq, 1);

        let shape = r.word(field::CURSOR_SHAPE);
        let Reply::Done(none) = r.gpu.request_with(CURSORQ, &cur(cmd::UPDATE_CURSOR, 100, 50, 3, 4, 5), true, 0, &mut r.ram) else { panic!() };
        assert!(none.is_none(), "no room: no reply");
        assert_eq!(r.word(field::CURSOR_SHAPE), shape + 1);
        assert_eq!(r.word(field::FLUSH_SEQ), flush_seq, "UPDATE_CURSOR leaves flush_seq unchanged");
        assert_eq!(
            [field::CURSOR_VISIBLE, field::CURSOR_X, field::CURSOR_Y, field::CURSOR_HOT_X, field::CURSOR_HOT_Y].map(|f| r.word(f)),
            [1, 100, 50, 4, 5]
        );
        let px = |r: &Rig, x: u64, y: u64| r.word(field::CURSOR_IMAGE + (y * 64 + x) * 4 & !7).to_le_bytes();
        assert_eq!(&px(&r, 2, 3)[..4], [7, 3, 2, 0x80], "B, G, R, A");
        // move: position only, the same shape, flush_seq unchanged
        let seq_before_move = r.word(24);
        let reply = r.raw(CURSORQ, &cur(cmd::MOVE_CURSOR, (-3i32) as u32, 9, 3, 0, 0));
        assert_eq!(u32_at(&reply, 0), cmd::OK_NODATA);
        assert_eq!(r.word(24), seq_before_move + 2);
        assert_eq!(r.word(field::FLUSH_SEQ), flush_seq, "MOVE_CURSOR leaves flush_seq unchanged");
        assert_eq!((r.word(field::CURSOR_X) as i64, r.word(field::CURSOR_Y), r.word(field::CURSOR_SHAPE)), (-3, 9, shape + 1));
        assert_eq!(r.word(field::CURSOR_HOT_X), 4);
        // hide (resource_id == 0): leaves flush_seq unchanged
        r.raw(CURSORQ, &cur(cmd::UPDATE_CURSOR, 0, 0, 0, 0, 0));
        assert_eq!(r.word(field::CURSOR_VISIBLE), 0);
        assert_eq!(r.word(field::FLUSH_SEQ), flush_seq, "hide leaves flush_seq unchanged");
        assert_eq!(u32_at(&r.raw(CURSORQ, &cur(cmd::UPDATE_CURSOR, 0, 0, 77, 0, 0)), 0), cmd::ERR_INVALID_RESOURCE_ID);
        assert_eq!(r.gpu.stats.cursor_updates.load(Relaxed), 3);
        assert_eq!(r.gpu.stats.cursor_moves.load(Relaxed), 1);
        assert!(r.gpu.perf().contains("\"cursor_moves\":1"));
        // an X format keeps the fourth byte as alpha (Linux's cursor: ARGB8888 pixels in a B8G8R8X8 dumb buffer)
        r.ok(cmd::RESOURCE_CREATE_2D, &[4, format::B8G8R8X8, 64, 64]);
        let mut b = hdr(cmd::RESOURCE_ATTACH_BACKING, None);
        words(&mut b, &[4, 1]);
        b.extend((BASE + 16384).to_le_bytes());
        b.extend(16384u32.to_le_bytes());
        b.extend(0u32.to_le_bytes());
        r.raw(CONTROLQ, &b);
        r.ram.poke(BASE + 16384, &[1, 2, 3, 0x80].repeat(64 * 64));
        r.raw(CURSORQ, &cur(cmd::UPDATE_CURSOR, 0, 0, 4, 0, 0));
        assert_eq!(&px(&r, 2, 3)[..4], [1, 2, 3, 0x80]);
    }

    /// Field offsets are the documented ones, the common header is the helper's, and the object is readable through
    /// its read-only descriptor at the documented sizes.
    #[test]
    fn layout() {
        let p = Present::new((3840, 2160)).unwrap();
        assert_eq!(p.shared().header_len(), 65536);
        assert_eq!(p.shared().len(), 65536 + 3840 * 4 * 2160);
        assert_eq!(p.shared().word(16).load(Relaxed), 65536);
        assert_eq!(p.shared().word(8).load(Relaxed), u64::from(KIND_PRESENT) | 1 << 32);
        assert_eq!((p.shared().word(field::STRIDE).load(Relaxed), p.shared().word(field::MAX_WIDTH).load(Relaxed)), (15360, 3840));
        assert_eq!(field::ENABLED, COMMON_LEN);
        assert_eq!(field::FLUSH_SEQ, 176);
        assert!(field::FLUSH_SEQ + 8 <= field::CURSOR_IMAGE);
        assert!(field::CURSOR_IMAGE + u64::from(CURSOR * CURSOR * 4) <= HEADER_LEN);
        let m = p.mode(1600, 900, true);
        assert_eq!((m.stride, m.offset, m.present, m.big_endian), (15360, 65536, true, true));
    }

    /// The seqlock (design 4.5): a reader following the documented steps through the read-only descriptor never uses a
    /// half-written header while a writer restarts the damage union, changes the cursor shape and the mode as fast as
    /// it can. Each publication writes fields that agree with each other (width = height = damage w = h = cursor x,
    /// the cursor image's every word = its shape), so a torn read shows as a disagreement.
    #[test]
    fn seqlock_reader_never_sees_a_torn_header() {
        use std::os::fd::AsRawFd;
        let p = Arc::new(Present::new((512, 512)).unwrap());
        let len = p.shared().len() as usize;
        let base = unsafe {
            libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ, libc::MAP_SHARED, p.shared().fd().as_raw_fd(), 0)
        };
        assert_ne!(base, libc::MAP_FAILED);
        let base = base as usize;
        let done = Arc::new(AtomicBool::new(false));
        let reader = {
            let done = done.clone();
            std::thread::spawn(move || {
                let word = |f: u64| unsafe { &*((base + f as usize) as *const AtomicU64) };
                let (mut used, mut retries, mut last) = (0u64, 0u64, 0u64);
                while !done.load(SeqCst) {
                    let s1 = word(24).load(Acquire);
                    if s1 == last {
                        continue;
                    }
                    if s1 % 2 == 1 {
                        retries += 1;
                        continue;
                    }
                    let (w, h) = (word(field::WIDTH).load(Relaxed), word(field::HEIGHT).load(Relaxed));
                    let (dw, dh) = (word(field::DAMAGE_W).load(Relaxed), word(field::DAMAGE_H).load(Relaxed));
                    let (cx, hx) = (word(field::CURSOR_X).load(Relaxed), word(field::CURSOR_HOT_X).load(Relaxed));
                    let shape = word(field::CURSOR_SHAPE).load(Relaxed);
                    let image: Vec<u64> = (0..2048).map(|k| word(field::CURSOR_IMAGE + 8 * k).load(Relaxed)).collect();
                    fence(Acquire);
                    if word(24).load(Relaxed) != s1 {
                        retries += 1;
                        continue;
                    }
                    assert_eq!((w, dw, dh, cx), (h, w, w, hx), "seq {s1}");
                    assert!(image.iter().all(|&v| v == shape), "seq {s1}: image of shape {shape}");
                    last = s1;
                    used += 1;
                }
                (used, retries)
            })
        };
        let start = Instant::now();
        let mut n = 0u32;
        while start.elapsed() < Duration::from_millis(500) {
            n += 1;
            let side = 64 + n % 400;
            // a mode change (union restart), then the cursor's shape and position
            p.publish_flush(side, side, false, Rect { x: 0, y: 0, w: side, h: side }, Instant::now());
            let shape = lock(&p.writer).shape + 1;
            let image: Vec<u8> = (0..2048).flat_map(|_| shape.to_le_bytes()).collect();
            p.publish_cursor(Cursor { visible: true, x: side as i32, y: 0, hot_x: side, hot_y: 0 }, Some(&image));
        }
        done.store(true, SeqCst);
        let (used, retries) = reader.join().unwrap();
        unsafe { libc::munmap(base as *mut _, len) };
        assert!(used > 100, "the reader used {used} publications ({retries} retries)");
    }

    /// `Present::subscribe` wakes immediately on flush, cursor, and reset publications, never blocks when a subscriber
    /// stops draining, and prunes closed subscribers automatically.
    #[test]
    fn present_wake_notifies_and_prunes_closed_subscribers() {
        use std::io::Read;
        // Not at once: a process another test is just starting holds copies of our descriptors for a moment.
        let until = |done: &dyn Fn() -> bool| {
            let end = Instant::now() + Duration::from_secs(10);
            while !done() {
                assert!(Instant::now() < end);
            }
        };
        let p = Present::new((256, 256)).unwrap();
        let rx_fd = p.subscribe().unwrap();
        let mut rx = UnixStream::from(rx_fd);
        rx.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
        let mut buf = [0u8; 64];

        // Flush wakes subscriber.
        p.publish_flush(128, 128, false, Rect { x: 0, y: 0, w: 128, h: 128 }, Instant::now());
        assert_eq!(rx.read(&mut buf).unwrap(), 1);

        // Cursor update wakes subscriber.
        p.publish_cursor(Cursor { visible: true, x: 10, y: 20, hot_x: 1, hot_y: 2 }, None);
        assert_eq!(rx.read(&mut buf).unwrap(), 1);

        // Device reset (publish_disabled) wakes subscriber.
        p.publish_disabled();
        assert_eq!(rx.read(&mut buf).unwrap(), 1);

        // Burst of 500 publishes without draining never blocks (`WouldBlock` coalesced).
        for i in 0..500 {
            p.publish_cursor(Cursor { visible: true, x: i, y: i, hot_x: 0, hot_y: 0 }, None);
        }
        assert_eq!(lock(&p.writer).wakers.len(), 1);

        // Closing the subscriber drops its write end on the next publication.
        drop(rx);
        until(&|| {
            p.publish_cursor(Cursor { visible: false, x: 0, y: 0, hot_x: 0, hot_y: 0 }, None);
            lock(&p.writer).wakers.is_empty()
        });

        // Regression test: >MAX_WAKERS subscribe-and-drop cycles with NO intervening publish must prune dead wakers via
        // `peer_closed()` without evicting an earlier live subscriber.
        let live_fd = p.subscribe().unwrap();
        let mut live_rx = UnixStream::from(live_fd);
        live_rx.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
        for _ in 0..(MAX_WAKERS + 8) {
            let transient = p.subscribe().unwrap();
            drop(transient);
        }
        // Only the live ones and the last closed one remain: closed subscribers are pruned before capping.
        let live2_fd = p.subscribe().unwrap();
        until(&|| {
            drop(p.subscribe().unwrap());
            lock(&p.writer).wakers.len() == 3
        });
        p.publish_flush(128, 128, false, Rect { x: 0, y: 0, w: 8, h: 8 }, Instant::now());
        assert_eq!(live_rx.read(&mut buf).unwrap(), 1, "earlier live subscriber still receives wake");
        drop(live2_fd);
    }
}
