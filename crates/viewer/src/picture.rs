//! The guest's picture: the framebuffer mapped read-only, the mode the guest shows in it, a copy of that picture (which
//! the window compares with the last one, to draw only when something changed), and the drawing of a copy into the
//! window's pixels, scaled to fit with its shape kept.
//!
//! With virtio-gpu the framebuffer is natemu's present object (`kind` `present`, docs/guide/control-api.md): a header
//! under a seqlock says when the guest flushed, which rectangle changed, and where its hardware cursor is
//! ([`Framebuffer::header`]); the window then reads nothing while `seq` stands still.
use serde_json::Value;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicU64, Ordering, fence};

/// A picture's geometry in the framebuffer (`framebuffer`'s answer and `display_changed`, docs/guide/control-api.md).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mode {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub offset: u64,
    /// `b8g8r8x8`: the unused byte, R, G, B in memory (else `x8r8g8b8`: B, G, R, unused).
    pub big_endian: bool,
    /// The framebuffer is the present object (`"kind": "present"`, version 1): its header says what changed.
    pub present: bool,
}

impl Mode {
    /// The mode a `framebuffer` answer or a `display_changed` notification describes; `None` when the display is off
    /// or the description is not one this viewer can show (an unknown format, or rows not 4-byte aligned).
    pub fn parse(v: &Value) -> Option<Mode> {
        if v.get("enabled").and_then(Value::as_bool) == Some(false) {
            return None;
        }
        let num = |k: &str| v.get(k).and_then(Value::as_u64);
        let big_endian = match v.get("format").and_then(Value::as_str)? {
            "x8r8g8b8" => false,
            "b8g8r8x8" => true,
            _ => return None,
        };
        let present = match v.get("kind").and_then(Value::as_str) {
            None => false,
            Some("present") if num("version") == Some(PRESENT_VERSION) => true,
            Some(_) => return None,
        };
        let mode = Mode {
            width: u32::try_from(num("width")?).ok()?,
            height: u32::try_from(num("height")?).ok()?,
            stride: u32::try_from(num("stride")?).ok()?,
            offset: num("offset")?,
            big_endian,
            present,
        };
        (mode.width > 0 && mode.height > 0 && mode.stride % 4 == 0 && mode.offset % 4 == 0).then_some(mode)
    }
}

/// The framebuffer, mapped read-only. The guest writes it while we read: a copy may show part of two frames (as a real
/// scan-out would), which the next copy corrects.
pub struct Framebuffer {
    base: *const u32,
    words: usize,
}

// The mapping is shared memory this process only reads.
unsafe impl Send for Framebuffer {}
unsafe impl Sync for Framebuffer {}

impl Framebuffer {
    pub fn map(fd: &OwnedFd, size: u64) -> io::Result<Framebuffer> {
        let size = usize::try_from(size).map_err(|_| io::Error::other("framebuffer size does not fit"))?;
        if size == 0 || size % 4 != 0 {
            return Err(io::Error::other(format!("framebuffer size {size} is not a positive multiple of 4")));
        }
        let p = unsafe { libc::mmap(std::ptr::null_mut(), size, libc::PROT_READ, libc::MAP_SHARED, fd.as_raw_fd(), 0) };
        if p == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Framebuffer { base: p.cast(), words: size / 4 })
    }

    /// Whether `mode`'s visible picture is word for word `last` (a [`Framebuffer::copy`] of the same mode): compared in
    /// place, so an unchanged picture costs one read of it and no copy.
    pub fn same(&self, mode: &Mode, last: &[u32]) -> bool {
        let (w, h) = (mode.width as usize, mode.height as usize);
        if last.len() != w * h {
            return false;
        }
        let first = (mode.offset / 4) as usize;
        let row_words = (mode.stride / 4) as usize;
        last.chunks_exact(w).enumerate().all(|(y, row)| {
            let start = first.saturating_add(y.saturating_mul(row_words));
            let n = w.min(self.words.saturating_sub(start));
            // Raw memcmp, not a slice: the guest may write the mapping meanwhile.
            (n == 0 || unsafe { libc::memcmp(self.base.add(start).cast(), row.as_ptr().cast(), n * 4) } == 0)
                && row[n..].iter().all(|&v| v == 0)
        })
    }

    /// Copies `mode`'s visible picture into `out` (`width` x `height` words, rows packed), as raw framebuffer words; a
    /// part that lies outside the framebuffer is 0. One plain copy per row: the words are read once, so another
    /// process writing them meanwhile cannot make this process see two values for one word.
    pub fn copy(&self, mode: &Mode, out: &mut Vec<u32>) {
        let (w, h) = (mode.width as usize, mode.height as usize);
        out.clear();
        out.resize(w * h, 0);
        let first = (mode.offset / 4) as usize;
        let row_words = (mode.stride / 4) as usize;
        for (y, row) in out.chunks_exact_mut(w).enumerate() {
            let start = first.saturating_add(y.saturating_mul(row_words));
            let n = w.min(self.words.saturating_sub(start));
            if n > 0 {
                unsafe { std::ptr::copy_nonoverlapping(self.base.add(start), row.as_mut_ptr(), n) };
            }
        }
    }
}

/// The present object's layout (natemu's `display::virtio_gpu`, version 1): the helper's words, then the kind's.
const PRESENT_VERSION: u64 = 1;
const MAGIC: u64 = u64::from_le_bytes(*b"NTMSHM01");
const KIND_PRESENT: u64 = 2;
mod field {
    pub const MAGIC: usize = 0;
    pub const KIND_VERSION: usize = 8;
    pub const SEQ: usize = 24;
    pub const ENABLED: usize = 32;
    pub const WIDTH: usize = 40;
    pub const HEIGHT: usize = 48;
    pub const FORMAT: usize = 56;
    pub const STRIDE: usize = 64;
    pub const DAMAGE: usize = 72; // since, x, y, w, h
    pub const CURSOR: usize = 112; // shape, visible, x, y, hot_x, hot_y
    pub const MAX: usize = 160; // max_width, max_height
    pub const CURSOR_IMAGE: usize = 4096;
}
/// The cursor image's side (64 x 64 pixels, B, G, R, A).
pub const CURSOR: usize = 64;
/// How often one [`Framebuffer::header`] call retries a read the writer overtook before it gives up for this tick.
const HEADER_TRIES: usize = 8;

/// The guest's hardware cursor as the present object's header gives it: `x`, `y` the hot spot's place in the picture.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cursor {
    /// Counts image changes: the image is copied only when this moved.
    pub shape: u64,
    pub visible: bool,
    pub x: i64,
    pub y: i64,
    pub hot_x: u32,
    pub hot_y: u32,
}

/// One consistent read of the present object's header ([`Framebuffer::header`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Header {
    pub seq: u64,
    pub enabled: bool,
    pub width: u32,
    pub height: u32,
    pub big_endian: bool,
    pub stride: u32,
    /// The bounding rectangle of every flush published after sequence `since`: (since, x, y, w, h).
    pub damage: (u64, u32, u32, u32, u32),
    pub cursor: Cursor,
    pub max: (u32, u32),
}

impl Header {
    /// The mode it describes (pixels at `offset`), or None while the virtio picture is off.
    pub fn mode(&self, offset: u64) -> Option<Mode> {
        (self.enabled && self.width > 0 && self.height > 0).then_some(Mode {
            width: self.width,
            height: self.height,
            stride: self.stride,
            offset,
            big_endian: self.big_endian,
            present: true,
        })
    }
    /// What a reader that last used sequence `last` must copy for this header: the whole picture (`None`) when it used
    /// none, when the mode changed (`mode` is the one it used), or when the damage union began after it; otherwise the
    /// damage rectangle (x, y, w, h), clipped to the picture.
    pub fn area(&self, last: Option<u64>, mode: Option<&Mode>) -> Option<(u32, u32, u32, u32)> {
        let (since, x, y, w, h) = self.damage;
        let same = mode.is_some_and(|m| (m.width, m.height, m.big_endian) == (self.width, self.height, self.big_endian));
        match last {
            Some(last) if same && last >= since => {
                let x = x.min(self.width);
                let y = y.min(self.height);
                Some((x, y, w.min(self.width - x), h.min(self.height - y)))
            }
            _ => None,
        }
    }
}

impl Framebuffer {
    fn word(&self, at: usize) -> &AtomicU64 {
        assert!(at % 8 == 0 && at + 8 <= self.words * 4);
        // An aligned word of the read-only shared mapping; natemu stores it atomically.
        unsafe { &*self.base.cast::<u8>().add(at).cast::<AtomicU64>() }
    }

    /// Whether this is a present object this viewer reads (magic, kind and version).
    pub fn is_present(&self) -> bool {
        self.words * 4 >= field::CURSOR_IMAGE + CURSOR * CURSOR * 4
            && self.word(field::MAGIC).load(Ordering::Relaxed) == MAGIC
            && self.word(field::KIND_VERSION).load(Ordering::Relaxed) == KIND_PRESENT | PRESENT_VERSION << 32
    }

    /// The present object's sequence word: a reader whose last used sequence equals it has nothing to do.
    pub fn seq(&self) -> u64 {
        self.word(field::SEQ).load(Ordering::Acquire)
    }

    /// One consistent read of the present object's header (seqlock: `seq` even and the same before and after the
    /// fields), with the cursor image copied into `image` (`CURSOR` x `CURSOR` B, G, R, A) when its shape is not
    /// `shape`. None when the writer overtook every try, or the object is not a present object.
    pub fn header(&self, shape: u64, image: &mut Vec<u8>) -> Option<Header> {
        if !self.is_present() {
            return None;
        }
        let w = |at: usize| self.word(at).load(Ordering::Relaxed);
        for _ in 0..HEADER_TRIES {
            let s1 = self.seq();
            if s1 % 2 == 1 {
                std::hint::spin_loop();
                continue;
            }
            let h = Header {
                seq: s1,
                enabled: w(field::ENABLED) != 0,
                width: w(field::WIDTH) as u32,
                height: w(field::HEIGHT) as u32,
                big_endian: w(field::FORMAT) == 1,
                stride: w(field::STRIDE) as u32,
                damage: (
                    w(field::DAMAGE),
                    w(field::DAMAGE + 8) as u32,
                    w(field::DAMAGE + 16) as u32,
                    w(field::DAMAGE + 24) as u32,
                    w(field::DAMAGE + 32) as u32,
                ),
                cursor: Cursor {
                    shape: w(field::CURSOR),
                    visible: w(field::CURSOR + 8) != 0,
                    x: w(field::CURSOR + 16) as i64,
                    y: w(field::CURSOR + 24) as i64,
                    hot_x: w(field::CURSOR + 32) as u32,
                    hot_y: w(field::CURSOR + 40) as u32,
                },
                max: (w(field::MAX) as u32, w(field::MAX + 8) as u32),
            };
            let copied = h.cursor.shape != shape;
            if copied {
                image.clear();
                for k in 0..CURSOR * CURSOR / 2 {
                    image.extend_from_slice(&w(field::CURSOR_IMAGE + 8 * k).to_le_bytes());
                }
            }
            fence(Ordering::Acquire);
            if self.word(field::SEQ).load(Ordering::Relaxed) == s1 {
                return Some(h);
            }
        }
        None
    }

    /// Copies the rectangle (`x`, `y`, `w`, `h`) of `mode`'s picture into `out` (`mode`'s width x height words, rows
    /// packed, as [`Framebuffer::copy`] leaves it): only the rows and columns the guest flushed.
    pub fn copy_rect(&self, mode: &Mode, (x, y, w, h): (u32, u32, u32, u32), out: &mut [u32]) {
        let (mw, mh) = (mode.width as usize, mode.height as usize);
        if out.len() != mw * mh {
            return;
        }
        let (x, y) = (x as usize, y as usize);
        let w = (w as usize).min(mw.saturating_sub(x));
        let h = (h as usize).min(mh.saturating_sub(y));
        let first = (mode.offset / 4) as usize;
        let row_words = (mode.stride / 4) as usize;
        for row in y..y + h {
            let start = first.saturating_add(row.saturating_mul(row_words)).saturating_add(x);
            let n = w.min(self.words.saturating_sub(start));
            if n > 0 {
                unsafe { std::ptr::copy_nonoverlapping(self.base.add(start), out[row * mw + x..].as_mut_ptr(), n) };
            }
        }
    }
}

impl Drop for Framebuffer {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.base as *mut _, self.words * 4) };
    }
}

/// Where the picture lands in a `dw` x `dh` window: (x, y, width, height), the largest scale that fits, centred.
pub fn fit(sw: u32, sh: u32, dw: u32, dh: u32) -> (u32, u32, u32, u32) {
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return (0, 0, 0, 0);
    }
    let scale = f64::min(dw as f64 / sw as f64, dh as f64 / sh as f64);
    let ow = ((sw as f64 * scale).floor() as u32).clamp(1, dw);
    let oh = ((sh as f64 * scale).floor() as u32).clamp(1, dh);
    ((dw - ow) / 2, (dh - oh) / 2, ow, oh)
}

/// Where a window point (`px`, `py`, in the window's pixels, the space [`fit`] works in) falls on a `sw` x `sh` picture
/// drawn by [`fit`] in a `dw` x `dh` window: fractions of the picture (0 its left/top edge, 1 its right/bottom),
/// clamped to 0..1, and whether the point is inside it. `None` while nothing is drawn.
pub fn to_picture(px: f64, py: f64, sw: u32, sh: u32, dw: u32, dh: u32) -> Option<(f64, f64, bool)> {
    let (ox, oy, ow, oh) = fit(sw, sh, dw, dh);
    if ow == 0 || oh == 0 {
        return None;
    }
    let fx = (px - f64::from(ox)) / f64::from(ow);
    let fy = (py - f64::from(oy)) / f64::from(oh);
    let inside = (0.0..1.0).contains(&fx) && (0.0..1.0).contains(&fy);
    Some((fx.clamp(0.0, 1.0), fy.clamp(0.0, 1.0), inside))
}

/// Draws a picture copied by [`Framebuffer::copy`] (`mode`'s width x height raw words) into `out` (`dw` x `dh` pixels,
/// 0RGB words), scaled to fit with its shape kept (nearest pixel, so integer scales stay sharp), black around it.
pub fn draw(src: &[u32], mode: &Mode, out: &mut [u32], dw: u32, dh: u32) {
    out.fill(0);
    let (sw, sh) = (mode.width as usize, mode.height as usize);
    let (ox, oy, ow, oh) = fit(mode.width, mode.height, dw, dh);
    if ow == 0 || src.len() < sw * sh {
        return;
    }
    let xs: Vec<usize> = (0..ow as usize).map(|x| x * sw / ow as usize).collect();
    for y in 0..oh as usize {
        let row = &src[(y * sh / oh as usize) * sw..][..sw];
        let start = (oy as usize + y) * dw as usize + ox as usize;
        let dst = &mut out[start..start + ow as usize];
        if mode.big_endian {
            for (d, &sx) in dst.iter_mut().zip(&xs) {
                *d = row[sx].swap_bytes() & 0x00ff_ffff;
            }
        } else {
            for (d, &sx) in dst.iter_mut().zip(&xs) {
                *d = row[sx] & 0x00ff_ffff;
            }
        }
    }
}

/// Draws the guest's cursor `image` (`CURSOR` x `CURSOR`, B, G, R, A) over a picture [`draw`] put in `out` (`dw` x
/// `dh`), at the cursor's place, scaled as the picture is and blended by its alpha (captured mode: the guest's
/// hardware cursor is not in its picture).
pub fn draw_cursor(image: &[u8], c: &Cursor, mode: &Mode, out: &mut [u32], dw: u32, dh: u32) {
    let (ox, oy, ow, oh) = fit(mode.width, mode.height, dw, dh);
    if ow == 0 || image.len() < CURSOR * CURSOR * 4 {
        return;
    }
    let (sx, sy) = (f64::from(ow) / f64::from(mode.width), f64::from(oh) / f64::from(mode.height));
    let (left, top) = (c.x - i64::from(c.hot_x), c.y - i64::from(c.hot_y));
    let (x0, y0) = (f64::from(ox) + left as f64 * sx, f64::from(oy) + top as f64 * sy);
    let (w, h) = ((CURSOR as f64 * sx).ceil() as i64, (CURSOR as f64 * sy).ceil() as i64);
    for dy in 0..h {
        let y = y0 as i64 + dy;
        if y < i64::from(oy) || y >= i64::from(oy + oh) {
            continue;
        }
        let iy = ((dy as f64 / sy) as usize).min(CURSOR - 1);
        for dx in 0..w {
            let x = x0 as i64 + dx;
            if x < i64::from(ox) || x >= i64::from(ox + ow) {
                continue;
            }
            let ix = ((dx as f64 / sx) as usize).min(CURSOR - 1);
            let p = &image[(iy * CURSOR + ix) * 4..][..4];
            let a = u32::from(p[3]);
            if a == 0 {
                continue;
            }
            let d = &mut out[y as usize * dw as usize + x as usize];
            let blend = |src: u8, shift: u32| (u32::from(src) * a + ((*d >> shift) & 0xff) * (255 - a)) / 255;
            *d = blend(p[2], 16) << 16 | blend(p[1], 8) << 8 | blend(p[0], 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_the_documented_modes() {
        let on = json!({"enabled":true,"width":640,"height":480,"stride":3200,"offset":51220,"format":"x8r8g8b8"});
        assert_eq!(
            Mode::parse(&on),
            Some(Mode { width: 640, height: 480, stride: 3200, offset: 51220, big_endian: false, present: false })
        );
        let answer = json!({"width":640,"height":480,"stride":3200,"offset":0,"format":"b8g8r8x8","size":16777216});
        assert!(Mode::parse(&answer).unwrap().big_endian);
        let off = json!({"enabled":false,"width":0,"height":0,"stride":0,"offset":0});
        assert_eq!(Mode::parse(&off), None);
        assert_eq!(Mode::parse(&json!({"width":640,"height":480,"stride":3200,"offset":0,"format":"rgb565"})), None);
    }

    #[test]
    fn fit_keeps_the_aspect_and_centres() {
        assert_eq!(fit(1024, 768, 2048, 1536), (0, 0, 2048, 1536));
        assert_eq!(fit(1024, 768, 2048, 1636), (0, 50, 2048, 1536));
        assert_eq!(fit(640, 480, 100, 480), (0, 202, 100, 75));
    }

    /// The inverse of `fit`: a window point to fractions of the picture, at scale 1, scaled, and letterboxed; outside
    /// the picture clamped and flagged.
    #[test]
    fn window_points_map_to_picture_fractions() {
        // 1024 x 768 in a 2048 x 1636 window: scale 2, 50 pixels of letterbox above and below.
        let at = |x, y| to_picture(x, y, 1024, 768, 2048, 1636).unwrap();
        assert_eq!(at(0.0, 50.0), (0.0, 0.0, true));
        assert_eq!(at(1024.0, 50.0 + 384.0), (0.5, 0.25, true));
        assert_eq!(at(2047.0, 1585.0), (2047.0 / 2048.0, 1535.0 / 1536.0, true));
        assert_eq!(at(1024.0, 10.0), (0.5, 0.0, false), "in the letterbox above");
        assert_eq!(at(3000.0, 2000.0), (1.0, 1.0, false));
        // Unscaled: guest pixel x at window pixel x.
        let (fx, fy, inside) = to_picture(640.0, 480.0, 1280, 960, 1280, 960).unwrap();
        assert_eq!(((fx * 32768.0) as u32, (fy * 32768.0) as u32, inside), (16384, 16384, true));
        assert_eq!(to_picture(1.0, 1.0, 0, 0, 100, 100), None);
    }

    #[test]
    fn copy_and_same_read_the_picture_where_the_mode_says() {
        use std::os::unix::fs::FileExt;
        // A 40-byte framebuffer (10 words); a 2 x 2 picture at word 1, rows 4 words apart: words 1, 2 and 5, 6.
        let path = std::env::temp_dir().join(format!("natemu-viewer-test-{}", std::process::id()));
        let file = std::fs::File::options().read(true).write(true).create(true).truncate(true).open(&path).unwrap();
        let words: Vec<u8> = (0u32..10).flat_map(|w| (w * 0x11).to_le_bytes()).collect();
        file.write_all_at(&words, 0).unwrap();
        let fb = Framebuffer::map(&OwnedFd::from(file.try_clone().unwrap()), 40).unwrap();
        let mode = Mode { width: 2, height: 2, stride: 16, offset: 4, big_endian: false, present: false };
        let mut copy = Vec::new();
        fb.copy(&mode, &mut copy);
        assert_eq!(copy, vec![0x11, 0x22, 0x55, 0x66]);
        assert!(fb.same(&mode, &copy));
        // A write inside the picture is a change; one outside it (word 3) is not.
        file.write_all_at(&0x33u32.to_le_bytes(), 12).unwrap();
        file.write_all_at(&0xEEu32.to_le_bytes(), 12).unwrap();
        assert!(fb.same(&mode, &copy));
        file.write_all_at(&0x77u32.to_le_bytes(), 20).unwrap();
        assert!(!fb.same(&mode, &copy));
        // Rows past the framebuffer's end are black (0) in a copy, and compare as such.
        let tall = Mode { height: 3, ..mode };
        fb.copy(&tall, &mut copy);
        assert_eq!(copy, vec![0x11, 0x22, 0x77, 0x66, 0x99, 0]);
        assert!(fb.same(&tall, &copy));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn draw_scales_by_nearest_pixel_and_keeps_the_colour_order() {
        // A 2 x 1 picture, x8r8g8b8 (red, then blue), drawn into 4 x 3: scaled 2x, centred, the last row black.
        let le = Mode { width: 2, height: 1, stride: 8, offset: 0, big_endian: false, present: false };
        let mut out = vec![7u32; 4 * 3];
        draw(&[0xAA_FF0000, 0xAA_0000FF], &le, &mut out, 4, 3);
        let (r, b) = (0xFF0000, 0x0000FF);
        assert_eq!(out, vec![r, r, b, b, r, r, b, b, 0, 0, 0, 0]);
        // b8g8r8x8 holds X, R, G, B in memory: the same red read as a little-endian word is 0x0000FFXX.
        let be = Mode { big_endian: true, ..le };
        let mut out = vec![0u32; 2];
        draw(&[0x0000_FFAA, 0xFF00_00AA], &be, &mut out, 2, 1);
        assert_eq!(out, vec![r, b]);
    }
    /// The present object's mode: `kind` present version 1 is read; another kind or version is not shown.
    #[test]
    fn parses_the_present_mode() {
        let v = json!({"enabled":true,"width":1600,"height":900,"stride":15360,"offset":65536,"format":"x8r8g8b8","kind":"present","version":1});
        assert!(Mode::parse(&v).unwrap().present);
        assert_eq!(Mode::parse(&json!({"kind":"present","version":2,"width":1,"height":1,"stride":4,"offset":0,"format":"x8r8g8b8"})), None);
        assert_eq!(Mode::parse(&json!({"kind":"audio","version":1,"width":1,"height":1,"stride":4,"offset":0,"format":"x8r8g8b8"})), None);
    }

    /// The captured-mode cursor: drawn at its place less its hot spot, scaled with the picture, blended by alpha.
    #[test]
    fn the_cursor_is_drawn_at_its_hot_spot() {
        let mode = Mode { width: 100, height: 100, stride: 400, offset: 0, big_endian: false, present: true };
        // A 64 x 64 image: pixel (0, 0) opaque red, (1, 0) half-transparent white, the rest transparent.
        let mut image = vec![0u8; CURSOR * CURSOR * 4];
        image[..8].copy_from_slice(&[0, 0, 255, 255, 255, 255, 255, 128]);
        let c = Cursor { visible: true, x: 12, y: 7, hot_x: 2, hot_y: 1, ..Cursor::default() };
        let mut out = vec![0u32; 200 * 200];
        draw_cursor(&image, &c, &mode, &mut out, 200, 200);
        // scale 2: (12 - 2, 7 - 1) = (10, 6) lands at window (20, 12), two pixels a side
        assert_eq!([out[12 * 200 + 20], out[13 * 200 + 21]], [0xff0000; 2]);
        assert_eq!(out[12 * 200 + 22], 0x808080);
        assert_eq!(out.iter().filter(|&&v| v != 0).count(), 8);
    }

    /// What a reader copies: the damage rectangle when it used a sequence at or after the union's start with the same
    /// mode; the whole picture otherwise.
    #[test]
    fn the_area_to_copy() {
        let h = Header { seq: 20, enabled: true, width: 100, height: 50, stride: 400, damage: (10, 90, 40, 30, 30), ..Header::default() };
        let m = h.mode(65536).unwrap();
        assert_eq!(h.area(Some(10), Some(&m)), Some((90, 40, 10, 10)), "clipped to the picture");
        assert_eq!(h.area(Some(18), Some(&m)), Some((90, 40, 10, 10)));
        assert_eq!(h.area(Some(8), Some(&m)), None, "the union began after the last read");
        assert_eq!(h.area(None, Some(&m)), None);
        assert_eq!(h.area(Some(18), Some(&Mode { width: 99, ..m })), None, "another mode");
        assert_eq!(h.area(Some(18), None), None);
        assert_eq!(Header { enabled: false, ..h }.mode(65536), None);
    }

    /// A temporary file of `len` bytes mapped read-only as a [`Framebuffer`], and a writable mapping of it (the writer).
    fn shared(len: usize, name: &str) -> (Framebuffer, *mut u8, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!("natemu-viewer-{name}-{}", std::process::id()));
        let file = std::fs::File::options().read(true).write(true).create(true).truncate(true).open(&path).unwrap();
        file.set_len(len as u64).unwrap();
        let fd = OwnedFd::from(file);
        let w = unsafe { libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd.as_raw_fd(), 0) };
        assert_ne!(w, libc::MAP_FAILED);
        (Framebuffer::map(&fd, len as u64).unwrap(), w.cast(), path)
    }

    #[test]
    fn copy_rect_updates_only_the_rectangle() {
        let (fb, w, path) = shared(65536 + 4 * 4 * 3, "rect");
        let words = unsafe { std::slice::from_raw_parts_mut(w.add(65536).cast::<u32>(), 12) };
        for (k, v) in words.iter_mut().enumerate() {
            *v = k as u32 + 1;
        }
        let mode = Mode { width: 3, height: 3, stride: 16, offset: 65536, big_endian: false, present: true };
        let mut out = vec![0u32; 9];
        fb.copy_rect(&mode, (1, 1, 2, 1), &mut out);
        assert_eq!(out, vec![0, 0, 0, 0, 6, 7, 0, 0, 0]);
        fb.copy_rect(&mode, (2, 2, 5, 5), &mut out);
        assert_eq!(out, vec![0, 0, 0, 0, 6, 7, 0, 0, 11], "clipped");
        let _ = std::fs::remove_file(path);
    }

    /// A writer publishing as natemu does (odd `seq`, release fence, the fields, even `seq` with release) 200 µs
    /// apart (5000 publications a second, more than any guest flushes), every field a function of one counter, the mode and the
    /// damage union changing each
    /// time, the cursor image every 16th; a reader never takes a header whose fields disagree, nor an image of another
    /// shape. The reader reads until the writer has published 3000 times and it has taken 100 headers and 6 images, or
    /// for at most 60 s, so a loaded machine that slows either thread only makes the test longer.
    #[test]
    fn the_header_reader_never_sees_a_torn_header() {
        use std::sync::atomic::AtomicBool;
        let len = 65536;
        let (fb, w, path) = shared(len, "seqlock");
        let addr = w as usize;
        let word = move |at: usize| unsafe { &*(addr as *mut u8).add(at).cast::<AtomicU64>() };
        word(field::MAGIC).store(MAGIC, Ordering::Relaxed);
        word(field::KIND_VERSION).store(KIND_PRESENT | PRESENT_VERSION << 32, Ordering::Relaxed);
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let published = std::sync::Arc::new(AtomicU64::new(0));
        let writer = {
            let (stop, published) = (stop.clone(), published.clone());
            std::thread::spawn(move || {
                let (mut seq, mut n) = (0u64, 0u64);
                while !stop.load(Ordering::Relaxed) {
                    n += 1;
                    word(field::SEQ).store(seq + 1, Ordering::Relaxed);
                    fence(Ordering::Release);
                    for (at, v) in [(field::ENABLED, 1), (field::WIDTH, n), (field::HEIGHT, n + 1), (field::FORMAT, n % 2),
                                    (field::STRIDE, 4 * n)] {
                        word(at).store(v, Ordering::Relaxed);
                    }
                    for k in 0..5 {
                        word(field::DAMAGE + 8 * k).store(n, Ordering::Relaxed);
                    }
                    for k in 1..6 {
                        word(field::CURSOR + 8 * k).store(n, Ordering::Relaxed);
                    }
                    // A new shape every 16th publication, its image written with it (as natemu does).
                    if n % 16 == 0 {
                        word(field::CURSOR).store(n / 16, Ordering::Relaxed);
                        for k in 0..CURSOR * CURSOR / 2 {
                            word(field::CURSOR_IMAGE + 8 * k).store(u64::from_le_bytes([(n / 16) as u8; 8]), Ordering::Relaxed);
                        }
                    }
                    seq += 2;
                    word(field::SEQ).store(seq, Ordering::Release);
                    published.store(n, Ordering::Relaxed);
                    std::thread::sleep(std::time::Duration::from_micros(200));
                }
            })
        };
        let (mut taken, mut images, mut shape, mut image, mut misses) = (0, 0, u64::MAX, Vec::new(), 0);
        let end = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !(published.load(Ordering::Relaxed) >= 3000 && taken > 100 && images > 5) && std::time::Instant::now() < end {
            let Some(h) = fb.header(shape, &mut image) else { misses += 1; continue };
            if h.seq == 0 {
                continue; // before the first publication
            }
            taken += 1;
            let n = u64::from(h.width);
            assert_eq!(h.seq % 2, 0);
            assert_eq!((u64::from(h.height), h.big_endian, u64::from(h.stride)), (n + 1, n % 2 == 1, 4 * n), "{h:?}");
            assert_eq!(h.damage, (n, n as u32, n as u32, n as u32, n as u32), "{h:?}");
            let c = h.cursor;
            assert_eq!((c.shape, c.visible, c.x as u64, c.y as u64, u64::from(c.hot_x), u64::from(c.hot_y)), (n / 16, true, n, n, n, n));
            if c.shape != shape {
                images += 1;
                assert!(image.len() == CURSOR * CURSOR * 4 && image.iter().all(|&b| b == c.shape as u8), "an image of another shape");
                shape = c.shape;
            }
        }
        stop.store(true, Ordering::Relaxed);
        writer.join().unwrap();
        assert!(taken > 100 && images > 5, "in 60 s: {taken} headers, {images} images taken, {misses} reads overtaken, seq {}", fb.seq());
        let _ = std::fs::remove_file(path);
    }
}
