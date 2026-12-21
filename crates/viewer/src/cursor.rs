//! Scaled native macOS hardware cursor (`NSCursor`) for virtio-gpu absolute pointer mode.
//!
//! `winit::window::CustomCursor::from_rgba` hardcodes 1 point = 1 pixel, making a 64 x 64 guest cursor 2x too large
//! at `--zoom 100` on a Retina display. Building `NSBitmapImageRep` (64 x 64 px) + `NSImage` sized in points to
//! `64 * (ow / mode.width) / scale_factor` with a matching point hot spot keeps the Mac pointer aligned with the
//! rendered guest picture across Retina scales, zoom levels, and arbitrary window sizes.
//!
//! Guest cursor bitmaps (Linux DRM ARGB8888 and Windows WDDM Alpha) are premultiplied BGRA; swizzling to RGBA matches
//! `NSBitmapImageRep`'s default premultiplied RGBA format (`bitmapFormat == 0`).
use crate::app::Pointer;
use crate::picture::{self, Cursor, Mode};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject};
use objc2::{ClassType, DeclaredClass, declare_class, msg_send_id, mutability};
use objc2_app_kit::{
    NSBitmapImageRep, NSCursor, NSDeviceRGBColorSpace, NSEvent, NSImage, NSTrackingArea, NSTrackingAreaOptions, NSView,
};
use objc2_foundation::{MainThreadMarker, NSPoint, NSRect, NSSize};
use std::cell::RefCell;
use std::ffi::c_uchar;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{CursorIcon, Window};

/// Point dimensions and hot spot of a 64 x 64 guest cursor displayed inside a `dw` x `dh` physical-pixel window
/// showing a `mw` x `mh` guest picture at display scale factor `scale_factor`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CursorMetrics {
    pub size_pts: f64,
    pub hot_x_pts: f64,
    pub hot_y_pts: f64,
    /// Picture rectangle inside the view in macOS points `(x, y, w, h)` (top-left origin, matching flipped `WinitView`).
    pub picture_pts: (f64, f64, f64, f64),
}

/// Computes the point-space size, hot spot, and picture rectangle for a 64 x 64 guest cursor rendered in a `dw` x `dh`
/// physical-pixel window at `scale_factor`. Returns `None` when no picture is drawn or `scale_factor` is invalid.
pub fn cursor_metrics(
    mw: u32,
    mh: u32,
    dw: u32,
    dh: u32,
    scale_factor: f64,
    hot_x: u32,
    hot_y: u32,
) -> Option<CursorMetrics> {
    if mw == 0 || mh == 0 || dw == 0 || dh == 0 || !scale_factor.is_finite() || scale_factor <= 0.0 {
        return None;
    }
    let (ox, oy, ow, oh) = picture::fit(mw, mh, dw, dh);
    if ow == 0 || oh == 0 {
        return None;
    }
    let pts_per_guest_px = (f64::from(ow) / f64::from(mw)) / scale_factor;
    let side = picture::CURSOR as f64;
    let size_pts = (side * pts_per_guest_px).max(1.0);
    let max_hot = picture::CURSOR as u32 - 1;
    let hot_x_pts = (f64::from(hot_x.min(max_hot)) * pts_per_guest_px).clamp(0.0, size_pts);
    let hot_y_pts = (f64::from(hot_y.min(max_hot)) * pts_per_guest_px).clamp(0.0, size_pts);
    let picture_pts = (
        f64::from(ox) / scale_factor,
        f64::from(oy) / scale_factor,
        f64::from(ow) / scale_factor,
        f64::from(oh) / scale_factor,
    );
    Some(CursorMetrics { size_pts, hot_x_pts, hot_y_pts, picture_pts })
}

/// What the Mac cursor should show over the viewer window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorAction {
    /// OS default arrow (unfocused, disengaged `Pointer::Free`, or hovering over letterbox bars).
    DefaultArrow,
    /// Hidden (`Pointer::Captured`, or `Pointer::Absolute` inside the picture with a guest software cursor).
    Hidden,
    /// Scaled guest hardware `NSCursor` (`focused && Pointer::Absolute && inside && has_hw_cursor`).
    Hardware,
}

/// Decides which cursor state applies given focus, pointer mode, picture hit-test, and hardware cursor availability.
pub fn cursor_action(focused: bool, mode: Pointer, inside_picture: bool, has_hw_cursor: bool) -> CursorAction {
    match mode {
        Pointer::Captured => CursorAction::Hidden,
        Pointer::Free => CursorAction::DefaultArrow,
        Pointer::Absolute => {
            if !focused || !inside_picture {
                CursorAction::DefaultArrow
            } else if has_hw_cursor {
                CursorAction::Hardware
            } else {
                CursorAction::Hidden
            }
        }
    }
}

/// Builds a point-scaled `NSCursor` from a 64 x 64 premultiplied BGRA guest cursor image and `metrics`.
pub fn build_ns_cursor(bgra: &[u8], metrics: CursorMetrics) -> Option<Retained<NSCursor>> {
    let bytes = picture::CURSOR * picture::CURSOR * 4;
    if bgra.len() < bytes {
        return None;
    }
    let side = picture::CURSOR as isize;
    // Default bitmapFormat (0) is premultiplied RGBA (alpha last), matching premultiplied guest cursor bitmaps.
    let bitmap = unsafe {
        NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(),
            std::ptr::null_mut::<*mut c_uchar>(),
            side,
            side,
            8,
            4,
            true,
            false,
            NSDeviceRGBColorSpace,
            side * 4,
            32,
        )?
    };
    let dst = unsafe { std::slice::from_raw_parts_mut(bitmap.bitmapData(), bytes) };
    for (d, s) in dst.chunks_exact_mut(4).zip(bgra[..bytes].chunks_exact(4)) {
        d[0] = s[2];
        d[1] = s[1];
        d[2] = s[0];
        d[3] = s[3];
    }
    let size = NSSize::new(metrics.size_pts, metrics.size_pts);
    unsafe { bitmap.setSize(size) };
    let image = unsafe { NSImage::initWithSize(NSImage::alloc(), size) };
    unsafe { image.addRepresentation(&bitmap) };
    let hotspot = NSPoint::new(metrics.hot_x_pts, metrics.hot_y_pts);
    Some(NSCursor::initWithImage_hotSpot(NSCursor::alloc(), &image, hotspot))
}

declare_class!(
    struct CursorTarget;

    unsafe impl ClassType for CursorTarget {
        type Super = NSObject;
        type Mutability = mutability::MainThreadOnly;
        const NAME: &'static str = "NatemuViewerCursorTarget";
    }

    impl DeclaredClass for CursorTarget {
        type Ivars = RefCell<Option<Retained<NSCursor>>>;
    }

    unsafe impl CursorTarget {
        #[method(cursorUpdate:)]
        fn cursor_update(&self, _event: &NSEvent) {
            if let Some(c) = self.ivars().borrow().as_ref() {
                unsafe { c.set() };
            }
        }
    }
);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CursorKey {
    shape: u64,
    hot_x: u32,
    hot_y: u32,
    size_bits: u64,
    hot_x_bits: u64,
    hot_y_bits: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Applied {
    DefaultArrow,
    Hidden,
    Hardware(CursorKey),
}

type RectBits = (u64, u64, u64, u64);

fn rect_bits((x, y, w, h): (f64, f64, f64, f64)) -> RectBits {
    (x.to_bits(), y.to_bits(), w.to_bits(), h.to_bits())
}

/// Manages the cached point-scaled `NSCursor` and its picture-scoped `NSTrackingArea` on the winit `NSView`.
#[derive(Default)]
pub struct CursorManager {
    cached: Option<(CursorKey, Retained<NSCursor>)>,
    target: Option<Retained<CursorTarget>>,
    view: Option<Retained<NSView>>,
    tracking: Option<(RectBits, Retained<NSTrackingArea>)>,
    applied: Option<Applied>,
}

impl CursorManager {
    /// Rebuilds the cached `NSCursor` only when cursor visibility, shape, hot spot, or rendered point scale changed.
    /// Skips all work when `cursor.is_none()` and no cursor is currently cached.
    pub fn sync_image(
        &mut self,
        cursor: Option<Cursor>,
        bgra: &[u8],
        mode: Option<Mode>,
        dw: u32,
        dh: u32,
        scale: f64,
    ) -> bool {
        let Some(c) = cursor else {
            return self.cached.take().is_some();
        };
        let Some(mode) = mode else {
            return self.cached.take().is_some();
        };
        let Some(metrics) = cursor_metrics(mode.width, mode.height, dw, dh, scale, c.hot_x, c.hot_y) else {
            return self.cached.take().is_some();
        };
        let key = CursorKey {
            shape: c.shape,
            hot_x: c.hot_x,
            hot_y: c.hot_y,
            size_bits: metrics.size_pts.to_bits(),
            hot_x_bits: metrics.hot_x_pts.to_bits(),
            hot_y_bits: metrics.hot_y_pts.to_bits(),
        };
        if self.cached.as_ref().is_some_and(|(k, _)| *k == key) {
            return false;
        }
        self.cached = build_ns_cursor(bgra, metrics).map(|ns| (key, ns));
        true
    }

    /// Clears the cached hardware cursor (for example when leaving virtio-gpu present mode).
    pub fn clear(&mut self) -> bool {
        self.cached.take().is_some()
    }

    /// Applies the active cursor policy to `window` (and its `NSView` tracking area), restoring `CursorIcon::Default`
    /// whenever unfocused, in `Pointer::Free`, or over letterbox bars.
    pub fn apply(
        &mut self,
        window: &Window,
        focused: bool,
        mode: Pointer,
        inside_picture: bool,
        picture_pts: Option<(f64, f64, f64, f64)>,
        cursor_hidden: &mut bool,
    ) {
        let action = cursor_action(focused, mode, inside_picture, self.cached.is_some());

        // Visibility first: `window.set_cursor_visible` invalidates WinitView's cursor rects, so we update our
        // tracking area afterwards.
        let want_visible = action != CursorAction::Hidden;
        let visibility_changed = *cursor_hidden == want_visible;
        if visibility_changed {
            window.set_cursor_visible(want_visible);
            *cursor_hidden = !want_visible;
        }

        // Keep the picture-scoped `NSTrackingArea` installed only while focused in Absolute mode with a hardware cursor.
        let tracking_rect = (focused && mode == Pointer::Absolute)
            .then(|| self.cached.as_ref().and(picture_pts))
            .flatten();
        self.sync_tracking_area(window, tracking_rect, visibility_changed);

        match action {
            CursorAction::Hidden => {
                self.applied = Some(Applied::Hidden);
            }
            CursorAction::DefaultArrow => {
                window.set_cursor(CursorIcon::Default);
                if matches!(self.applied, Some(Applied::Hardware(_))) {
                    unsafe { NSCursor::arrowCursor().set() };
                }
                self.applied = Some(Applied::DefaultArrow);
            }
            CursorAction::Hardware => {
                if let Some((key, ns_cursor)) = &self.cached {
                    if self.applied != Some(Applied::Hardware(*key)) || visibility_changed {
                        unsafe { ns_cursor.set() };
                        self.applied = Some(Applied::Hardware(*key));
                    }
                }
            }
        }
    }

    fn sync_tracking_area(&mut self, window: &Window, picture_pts: Option<(f64, f64, f64, f64)>, force_reinstall: bool) {
        if let Some(target) = &self.target {
            *target.ivars().borrow_mut() = picture_pts.and_then(|_| self.cached.as_ref().map(|(_, c)| c.clone()));
        }
        let Some(rect) = picture_pts else {
            self.remove_tracking_area();
            return;
        };
        let bits = rect_bits(rect);
        if !force_reinstall && self.tracking.as_ref().is_some_and(|(r, _)| *r == bits) {
            return;
        }
        self.remove_tracking_area();
        let Some(mtm) = MainThreadMarker::new() else { return };
        let Some(view) = self.ensure_view(window) else { return };
        let target = self.target.get_or_insert_with(|| {
            let this = mtm.alloc().set_ivars(RefCell::new(None));
            unsafe { msg_send_id![super(this), init] }
        });
        *target.ivars().borrow_mut() = self.cached.as_ref().map(|(_, c)| c.clone());
        let ns_rect = NSRect::new(NSPoint::new(rect.0, rect.1), NSSize::new(rect.2, rect.3));
        let options = NSTrackingAreaOptions::NSTrackingCursorUpdate | NSTrackingAreaOptions::NSTrackingActiveInKeyWindow;
        let owner: &AnyObject = target.as_ref();
        let area = unsafe {
            NSTrackingArea::initWithRect_options_owner_userInfo(
                NSTrackingArea::alloc(),
                ns_rect,
                options,
                Some(owner),
                None,
            )
        };
        unsafe { view.addTrackingArea(&area) };
        self.tracking = Some((bits, area));
    }

    fn ensure_view(&mut self, window: &Window) -> Option<Retained<NSView>> {
        if let Some(v) = &self.view {
            return Some(v.clone());
        }
        let handle = window.window_handle().ok()?;
        let RawWindowHandle::AppKit(appkit) = handle.as_raw() else { return None };
        let view = unsafe { Retained::retain(appkit.ns_view.as_ptr().cast::<NSView>()) }?;
        self.view = Some(view.clone());
        Some(view)
    }

    fn remove_tracking_area(&mut self) {
        if let (Some(view), Some((_, area))) = (self.view.as_ref(), self.tracking.take()) {
            unsafe { view.removeTrackingArea(&area) };
        }
    }
}

impl Drop for CursorManager {
    fn drop(&mut self) {
        self.remove_tracking_area();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_metrics_scales_for_retina_and_zoom_levels() {
        let (mw, mh) = (1024u32, 768u32);
        let (hx, hy) = (4u32, 5u32);
        for scale in [1.0f64, 2.0] {
            for zoom in [50u32, 100, 150, 200] {
                let dw = (mw * zoom) / 100;
                let dh = (mh * zoom) / 100;
                let m = cursor_metrics(mw, mh, dw, dh, scale, hx, hy).expect("valid metrics");
                let expected_pts_per_px = (zoom as f64 / 100.0) / scale;
                let expected_size = 64.0 * expected_pts_per_px;
                assert!(
                    (m.size_pts - expected_size).abs() < 1e-6,
                    "scale={scale} zoom={zoom}: got {}, expected {expected_size}",
                    m.size_pts
                );
                assert!((m.hot_x_pts - hx as f64 * expected_pts_per_px).abs() < 1e-6);
                assert!((m.hot_y_pts - hy as f64 * expected_pts_per_px).abs() < 1e-6);
                assert_eq!(m.picture_pts, (0.0, 0.0, dw as f64 / scale, dh as f64 / scale));
            }
        }
        // Letterboxed window: 1024x768 in 2048x1636 on Retina (scale 2.0) -> fit = (0, 50, 2048, 1536),
        // picture_pts = (0, 25, 1024, 768), pts_per_px = 2.0 / 2.0 = 1.0 -> 64x64 pts.
        let lb = cursor_metrics(1024, 768, 2048, 1636, 2.0, 10, 12).unwrap();
        assert!((lb.size_pts - 64.0).abs() < 1e-6);
        assert!((lb.hot_x_pts - 10.0).abs() < 1e-6);
        assert!((lb.hot_y_pts - 12.0).abs() < 1e-6);
        assert_eq!(lb.picture_pts, (0.0, 25.0, 1024.0, 768.0));

        // Invalid inputs return None.
        assert_eq!(cursor_metrics(0, 768, 1024, 768, 2.0, 0, 0), None);
        assert_eq!(cursor_metrics(1024, 768, 1024, 768, 0.0, 0, 0), None);
        assert_eq!(cursor_metrics(1024, 768, 1024, 768, f64::NAN, 0, 0), None);
    }

    #[test]
    fn cursor_action_scopes_hardware_cursor_to_focused_absolute_inside_picture() {
        // Free mode always restores the default arrow (even when focused, inside, with hardware cursor).
        for focused in [false, true] {
            for inside in [false, true] {
                for hw in [false, true] {
                    assert_eq!(cursor_action(focused, Pointer::Free, inside, hw), CursorAction::DefaultArrow);
                }
            }
        }
        // Captured mode always hides the OS cursor (Metal draws the cursor quad).
        for focused in [false, true] {
            for inside in [false, true] {
                for hw in [false, true] {
                    assert_eq!(cursor_action(focused, Pointer::Captured, inside, hw), CursorAction::Hidden);
                }
            }
        }
        // Absolute mode: custom hardware cursor ONLY when focused && inside && has_hw_cursor.
        assert_eq!(cursor_action(true, Pointer::Absolute, true, true), CursorAction::Hardware);
        assert_eq!(cursor_action(true, Pointer::Absolute, true, false), CursorAction::Hidden);
        // Letterbox bars (!inside) and unfocused windows always show the default Mac arrow.
        assert_eq!(cursor_action(true, Pointer::Absolute, false, true), CursorAction::DefaultArrow);
        assert_eq!(cursor_action(true, Pointer::Absolute, false, false), CursorAction::DefaultArrow);
        assert_eq!(cursor_action(false, Pointer::Absolute, true, true), CursorAction::DefaultArrow);
        assert_eq!(cursor_action(false, Pointer::Absolute, true, false), CursorAction::DefaultArrow);
    }

    #[test]
    fn build_ns_cursor_applies_point_size_and_hotspot() {
        let mut bgra = vec![0u8; picture::CURSOR * picture::CURSOR * 4];
        // Premultiplied opaque white pixel at (0, 0)
        bgra[..4].copy_from_slice(&[255, 255, 255, 255]);
        // Retina 2.0 at zoom 100% -> 32x32 points, hot spot (4, 5) -> (2.0, 2.5) points.
        let m = cursor_metrics(1024, 768, 1024, 768, 2.0, 4, 5).unwrap();
        let cur = build_ns_cursor(&bgra, m).expect("NSCursor created");
        let img = unsafe { cur.image() };
        let sz = unsafe { img.size() };
        let hot = unsafe { cur.hotSpot() };
        assert!((sz.width - 32.0).abs() < 1e-6 && (sz.height - 32.0).abs() < 1e-6, "got {sz:?}");
        assert!((hot.x - 2.0).abs() < 1e-6 && (hot.y - 2.5).abs() < 1e-6, "got {hot:?}");
    }

    #[test]
    fn sync_image_skips_redundant_none_and_rebuilds_on_scale_or_shape_change() {
        let mut mgr = CursorManager::default();
        let mut bgra = vec![0u8; picture::CURSOR * picture::CURSOR * 4];
        bgra[..4].copy_from_slice(&[255, 255, 255, 255]);
        let mode = Mode { width: 1024, height: 768, stride: 4096, offset: 65536, big_endian: false, present: true };
        // Redundant None when nothing is cached -> returns false (no work).
        assert!(!mgr.sync_image(None, &bgra, Some(mode), 1024, 768, 2.0));
        let cur = Cursor { shape: 1, visible: true, x: 10, y: 20, hot_x: 4, hot_y: 5 };
        // First visible cursor -> builds NSCursor (returns true).
        assert!(mgr.sync_image(Some(cur), &bgra, Some(mode), 1024, 768, 2.0));
        // Same shape/hotspot/window/scale (e.g. MOVE_CURSOR only changed x/y) -> skips rebuild.
        let moved = Cursor { x: 50, y: 60, ..cur };
        assert!(!mgr.sync_image(Some(moved), &bgra, Some(mode), 1024, 768, 2.0));
        // Window resize (zoom 200%) -> rebuilds at 64x64 pts.
        assert!(mgr.sync_image(Some(moved), &bgra, Some(mode), 2048, 1536, 2.0));
        // ScaleFactorChanged (2.0 -> 1.0) -> rebuilds at 128x128 pts.
        assert!(mgr.sync_image(Some(moved), &bgra, Some(mode), 2048, 1536, 1.0));
        // Guest mode size change -> rebuilds.
        let mode2 = Mode { width: 1280, height: 960, ..mode };
        assert!(mgr.sync_image(Some(moved), &bgra, Some(mode2), 2048, 1536, 1.0));
        // Hiding cursor clears cache once; subsequent None is a no-op.
        assert!(mgr.sync_image(None, &bgra, Some(mode2), 2048, 1536, 1.0));
        assert!(!mgr.sync_image(None, &bgra, Some(mode2), 2048, 1536, 1.0));
    }
}
