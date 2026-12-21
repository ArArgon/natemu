//! Metal presentation on macOS: a persistent guest-resolution `MTLTexture` (`MTLStorageModeShared`, `BGRA8Unorm`)
//! updated in place via `replaceRegion` for only the damaged rectangle (virtio-gpu) or dirty row span (Bochs), drawn
//! onto the window's `CAMetalLayer` with a fullscreen triangle (nearest-neighbour scaling, `x8r8g8b8`/`b8g8r8x8`
//! swizzle, black letterbox) and an optional alpha-blended 64 x 64 hardware cursor quad in captured mode.
use crate::picture::{self, Cursor, Framebuffer, Mode};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_app_kit::NSView;
use objc2_foundation::{CGSize, NSString};
use objc2_metal::{
    MTLBlendFactor, MTLBlendOperation, MTLClearColor, MTLCommandBuffer, MTLCommandEncoder, MTLCommandQueue,
    MTLCreateSystemDefaultDevice, MTLDevice, MTLLibrary, MTLLoadAction, MTLOrigin, MTLPixelFormat, MTLPrimitiveType,
    MTLRegion, MTLRenderCommandEncoder, MTLRenderPassDescriptor, MTLRenderPipelineDescriptor, MTLRenderPipelineState,
    MTLSamplerAddressMode, MTLSamplerDescriptor, MTLSamplerMinMagFilter, MTLSamplerState, MTLSize, MTLStorageMode,
    MTLStoreAction, MTLTexture, MTLTextureDescriptor, MTLTextureUsage, MTLViewport,
};
use objc2_quartz_core::{CAMetalDrawable, CAMetalLayer};
use std::ffi::c_void;
use std::ptr::NonNull;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

const SHADER_SOURCE: &str = r#"
#include <metal_stdlib>
using namespace metal;

struct VertexOut {
    float4 position [[position]];
    float2 uv;
};

struct PictureUniforms {
    uint big_endian;
};

struct CursorUniforms {
    // (x0, y0, x1, y1) in clip space of the picture viewport: (x0, y0) top-left, (x1, y1) bottom-right.
    float4 rect_ndc;
};

vertex VertexOut picture_vertex(uint vid [[vertex_id]]) {
    constexpr float2 pos[3] = {
        float2(-1.0,  1.0),
        float2( 3.0,  1.0),
        float2(-1.0, -3.0),
    };
    constexpr float2 uv[3] = {
        float2(0.0, 0.0),
        float2(2.0, 0.0),
        float2(0.0, 2.0),
    };
    VertexOut out;
    out.position = float4(pos[vid], 0.0, 1.0);
    out.uv = uv[vid];
    return out;
}

fragment float4 picture_fragment(
    VertexOut in [[stage_in]],
    texture2d<float> tex [[texture(0)]],
    sampler samp [[sampler(0)]],
    constant PictureUniforms& u [[buffer(0)]]
) {
    float4 c = tex.sample(samp, in.uv);
    // Texture is BGRA8Unorm: byte0=b, byte1=g, byte2=r, byte3=a.
    // x8r8g8b8 (little-endian): bytes [B, G, R, X] -> (c.r, c.g, c.b, 1).
    // b8g8r8x8 (big-endian):    bytes [X, R, G, B] -> (c.g, c.r, c.a, 1).
    if (u.big_endian != 0u) {
        return float4(c.g, c.r, c.a, 1.0);
    }
    return float4(c.r, c.g, c.b, 1.0);
}

vertex VertexOut cursor_vertex(
    uint vid [[vertex_id]],
    constant CursorUniforms& u [[buffer(0)]]
) {
    float x = (vid & 1u) != 0u ? u.rect_ndc.z : u.rect_ndc.x;
    float y = (vid & 2u) != 0u ? u.rect_ndc.w : u.rect_ndc.y;
    float2 uv = float2((vid & 1u) != 0u ? 1.0 : 0.0, (vid & 2u) != 0u ? 1.0 : 0.0);
    VertexOut out;
    out.position = float4(x, y, 0.0, 1.0);
    out.uv = uv;
    return out;
}

fragment float4 cursor_fragment(
    VertexOut in [[stage_in]],
    texture2d<float> tex [[texture(0)]],
    sampler samp [[sampler(0)]]
) {
    return tex.sample(samp, in.uv);
}
"#;

/// Whether the 64 x 64 cursor at `c` (top-left corner at `(c.x, c.y)`) overlaps a `sw` x `sh` guest picture.
pub fn cursor_overlaps_picture(c: &Cursor, sw: u32, sh: u32) -> bool {
    if sw == 0 || sh == 0 {
        return false;
    }
    let left = c.x;
    let top = c.y;
    let side = picture::CURSOR as i64;
    left < i64::from(sw) && top < i64::from(sh) && left.saturating_add(side) > 0 && top.saturating_add(side) > 0
}

/// The cursor quad's corners `(x0, y0, x1, y1)` in clip space of the picture viewport (`[-1, 1]` left-to-right,
/// `[1, -1]` top-to-bottom). Both Linux `virtio_gpu` and Windows `viogpudo` report the cursor bitmap's top-left corner
/// in `(c.x, c.y)`. Hardware clip-space clipping keeps overhangs out of the letterbox bars.
pub fn cursor_ndc(c: &Cursor, sw: u32, sh: u32) -> [f32; 4] {
    let left = c.x as f64;
    let top = c.y as f64;
    let sw = f64::from(sw);
    let sh = f64::from(sh);
    let x0 = (left / sw) * 2.0 - 1.0;
    let x1 = ((left + picture::CURSOR as f64) / sw) * 2.0 - 1.0;
    let y0 = 1.0 - (top / sh) * 2.0;
    let y1 = 1.0 - ((top + picture::CURSOR as f64) / sh) * 2.0;
    [x0 as f32, y0 as f32, x1 as f32, y1 as f32]
}

/// Device-side Metal state shared by window rendering and offscreen tests.
struct MetalCore {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    picture_pipeline: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    cursor_pipeline: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    sampler: Retained<ProtocolObject<dyn MTLSamplerState>>,
    guest_tex: Option<Retained<ProtocolObject<dyn MTLTexture>>>,
    guest_size: Option<(u32, u32)>,
    cursor_tex: Retained<ProtocolObject<dyn MTLTexture>>,
    cursor_shape: Option<u64>,
    /// The previous frame's command buffer: awaited before CPU `replaceRegion` mutates a shared texture.
    in_flight: Option<Retained<ProtocolObject<dyn MTLCommandBuffer>>>,
    /// Scratch buffer used only when a damaged rectangle extends past the shm mapping or has `stride < w * 4`.
    scratch: Vec<u32>,
}

impl MetalCore {
    fn new() -> Result<Self, String> {
        let device = unsafe {
            let ptr = MTLCreateSystemDefaultDevice();
            Retained::from_raw(ptr)
        }
        .ok_or_else(|| "no Metal GPU device available".to_string())?;
        let queue = device.newCommandQueue().ok_or_else(|| "failed to create Metal command queue".to_string())?;
        let source = NSString::from_str(SHADER_SOURCE);
        let library = device
            .newLibraryWithSource_options_error(&source, None)
            .map_err(|e| format!("failed to compile Metal shader: {e}"))?;

        let picture_pipeline = make_pipeline(&device, &library, "picture_vertex", "picture_fragment", false)?;
        let cursor_pipeline = make_pipeline(&device, &library, "cursor_vertex", "cursor_fragment", true)?;

        let samp_desc = MTLSamplerDescriptor::new();
        samp_desc.setMinFilter(MTLSamplerMinMagFilter::Nearest);
        samp_desc.setMagFilter(MTLSamplerMinMagFilter::Nearest);
        samp_desc.setSAddressMode(MTLSamplerAddressMode::ClampToEdge);
        samp_desc.setTAddressMode(MTLSamplerAddressMode::ClampToEdge);
        let sampler = device
            .newSamplerStateWithDescriptor(&samp_desc)
            .ok_or_else(|| "failed to create Metal sampler state".to_string())?;

        let cursor_tex = make_shared_texture(&device, picture::CURSOR as u32, picture::CURSOR as u32)?;

        Ok(Self {
            device,
            queue,
            picture_pipeline,
            cursor_pipeline,
            sampler,
            guest_tex: None,
            guest_size: None,
            cursor_tex,
            cursor_shape: None,
            in_flight: None,
            scratch: Vec::new(),
        })
    }

    fn wait_for_gpu(&mut self) {
        if let Some(cmd) = self.in_flight.take() {
            unsafe { cmd.waitUntilCompleted() };
        }
    }

    fn guest_size(&self) -> Option<(u32, u32)> {
        self.guest_size
    }

    fn ensure_guest_texture(&mut self, width: u32, height: u32) -> Result<(), String> {
        if self.guest_size == Some((width, height)) && self.guest_tex.is_some() {
            return Ok(());
        }
        self.wait_for_gpu();
        let tex = make_shared_texture(&self.device, width, height)?;
        self.guest_tex = Some(tex);
        self.guest_size = Some((width, height));
        Ok(())
    }

    /// Uploads a rectangle `(x, y, w, h)` directly from the mapped framebuffer `fb` into the persistent guest texture,
    /// falling back to a clamped packed copy if any row extends past `fb` or `stride < w * 4`.
    fn upload_fb_rect(&mut self, fb: &Framebuffer, mode: &Mode, (x, y, w, h): (u32, u32, u32, u32)) {
        let Some((gw, gh)) = self.guest_size else { return };
        let x = x.min(gw);
        let y = y.min(gh);
        let w = w.min(gw - x);
        let h = h.min(gh - y);
        if w == 0 || h == 0 {
            return;
        }
        self.wait_for_gpu();
        let Some(tex) = self.guest_tex.as_ref() else { return };
        let region = MTLRegion {
            origin: MTLOrigin { x: x as usize, y: y as usize, z: 0 },
            size: MTLSize { width: w as usize, height: h as usize, depth: 1 },
        };
        if let Some((ptr, bytes_per_row)) = fb.direct_rect(mode, (x, y, w, h)) {
            if let Some(nn) = NonNull::new(ptr as *mut c_void) {
                unsafe { tex.replaceRegion_mipmapLevel_withBytes_bytesPerRow(region, 0, nn, bytes_per_row) };
            }
        } else {
            fb.copy_rect_packed(mode, (x, y, w, h), &mut self.scratch);
            if let Some(nn) = NonNull::new(self.scratch.as_ptr() as *mut c_void) {
                unsafe { tex.replaceRegion_mipmapLevel_withBytes_bytesPerRow(region, 0, nn, w as usize * 4) };
            }
        }
    }

    /// Uploads packed rows `y_min..y_max` from a full `width` x `height` packed CPU buffer (`last`) into the guest
    /// texture (Bochs path).
    fn upload_packed_rows(&mut self, width: u32, y_min: u32, y_max: u32, packed: &[u32]) {
        let Some((gw, gh)) = self.guest_size else { return };
        let y_min = y_min.min(gh);
        let y_max = y_max.min(gh);
        let w = width.min(gw) as usize;
        if w == 0 || y_min >= y_max {
            return;
        }
        let rows = (y_max - y_min) as usize;
        let start = y_min as usize * width as usize;
        let end = start.saturating_add(rows.saturating_mul(width as usize));
        if end > packed.len() {
            return;
        }
        self.wait_for_gpu();
        let Some(tex) = self.guest_tex.as_ref() else { return };
        let region = MTLRegion {
            origin: MTLOrigin { x: 0, y: y_min as usize, z: 0 },
            size: MTLSize { width: w, height: rows, depth: 1 },
        };
        if let Some(nn) = NonNull::new(packed[start..].as_ptr() as *mut c_void) {
            unsafe { tex.replaceRegion_mipmapLevel_withBytes_bytesPerRow(region, 0, nn, width as usize * 4) };
        }
    }

    /// Uploads the 64 x 64 BGRA hardware cursor image when `shape` changed.
    fn upload_cursor(&mut self, shape: u64, bgra: &[u8]) {
        if self.cursor_shape == Some(shape) || bgra.len() < picture::CURSOR * picture::CURSOR * 4 {
            return;
        }
        self.wait_for_gpu();
        let region = MTLRegion {
            origin: MTLOrigin { x: 0, y: 0, z: 0 },
            size: MTLSize { width: picture::CURSOR, height: picture::CURSOR, depth: 1 },
        };
        if let Some(nn) = NonNull::new(bgra.as_ptr() as *mut c_void) {
            unsafe {
                self.cursor_tex.replaceRegion_mipmapLevel_withBytes_bytesPerRow(region, 0, nn, picture::CURSOR * 4);
            }
            self.cursor_shape = Some(shape);
        }
    }

    /// Encodes a render pass into `target` (`dw` x `dh`), clearing to black and optionally drawing the guest texture
    /// (with `big_endian` swizzle) and captured-mode cursor quad. Returns the committed command buffer.
    fn encode_and_commit(
        &mut self,
        target: &ProtocolObject<dyn MTLTexture>,
        dw: u32,
        dh: u32,
        mode: Option<&Mode>,
        cursor: Option<Cursor>,
        drawable: Option<&ProtocolObject<dyn CAMetalDrawable>>,
    ) -> bool {
        let Some(cmd) = self.queue.commandBuffer() else { return false };
        let pass = MTLRenderPassDescriptor::renderPassDescriptor();
        let attachment = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
        attachment.setTexture(Some(target));
        attachment.setLoadAction(MTLLoadAction::Clear);
        attachment.setStoreAction(MTLStoreAction::Store);
        attachment.setClearColor(MTLClearColor { red: 0.0, green: 0.0, blue: 0.0, alpha: 1.0 });

        let Some(encoder) = cmd.renderCommandEncoderWithDescriptor(&pass) else { return false };
        if let (Some(mode), Some(guest_tex)) = (mode, self.guest_tex.as_ref()) {
            let (ox, oy, ow, oh) = picture::fit(mode.width, mode.height, dw, dh);
            if ow > 0 && oh > 0 {
                encoder.setViewport(MTLViewport {
                    originX: f64::from(ox),
                    originY: f64::from(oy),
                    width: f64::from(ow),
                    height: f64::from(oh),
                    znear: 0.0,
                    zfar: 1.0,
                });
                encoder.setRenderPipelineState(&self.picture_pipeline);
                unsafe {
                    encoder.setFragmentTexture_atIndex(Some(guest_tex), 0);
                    encoder.setFragmentSamplerState_atIndex(Some(&self.sampler), 0);
                    let big_endian: u32 = u32::from(mode.big_endian);
                    encoder.setFragmentBytes_length_atIndex(
                        NonNull::from(&big_endian).cast(),
                        std::mem::size_of::<u32>(),
                        0,
                    );
                    encoder.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::Triangle, 0, 3);
                }
                if let Some(c) = cursor {
                    if self.cursor_shape.is_some() && cursor_overlaps_picture(&c, mode.width, mode.height) {
                        let rect = cursor_ndc(&c, mode.width, mode.height);
                        encoder.setRenderPipelineState(&self.cursor_pipeline);
                        unsafe {
                            encoder.setVertexBytes_length_atIndex(
                                NonNull::from(&rect).cast(),
                                std::mem::size_of_val(&rect),
                                0,
                            );
                            encoder.setFragmentTexture_atIndex(Some(&self.cursor_tex), 0);
                            encoder.setFragmentSamplerState_atIndex(Some(&self.sampler), 0);
                            encoder.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::TriangleStrip, 0, 4);
                        }
                    }
                }
            }
        }
        encoder.endEncoding();
        if let Some(d) = drawable {
            cmd.presentDrawable(ProtocolObject::from_ref(d));
        }
        cmd.commit();
        self.in_flight = Some(cmd);
        true
    }
}

fn make_pipeline(
    device: &ProtocolObject<dyn MTLDevice>,
    library: &ProtocolObject<dyn MTLLibrary>,
    vertex: &str,
    fragment: &str,
    alpha_blend: bool,
) -> Result<Retained<ProtocolObject<dyn MTLRenderPipelineState>>, String> {
    let vfn = library
        .newFunctionWithName(&NSString::from_str(vertex))
        .ok_or_else(|| format!("missing Metal vertex function `{vertex}`"))?;
    let ffn = library
        .newFunctionWithName(&NSString::from_str(fragment))
        .ok_or_else(|| format!("missing Metal fragment function `{fragment}`"))?;

    let desc = MTLRenderPipelineDescriptor::new();
    desc.setVertexFunction(Some(&vfn));
    desc.setFragmentFunction(Some(&ffn));
    let color = unsafe { desc.colorAttachments().objectAtIndexedSubscript(0) };
    color.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
    if alpha_blend {
        // Premultiplied src-over: guest cursor bitmaps (Linux DRM ARGB8888 and Windows WDDM Alpha) are premultiplied.
        color.setBlendingEnabled(true);
        color.setRgbBlendOperation(MTLBlendOperation::Add);
        color.setSourceRGBBlendFactor(MTLBlendFactor::One);
        color.setDestinationRGBBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
        color.setAlphaBlendOperation(MTLBlendOperation::Add);
        color.setSourceAlphaBlendFactor(MTLBlendFactor::Zero);
        color.setDestinationAlphaBlendFactor(MTLBlendFactor::One);
    }
    device
        .newRenderPipelineStateWithDescriptor_error(&desc)
        .map_err(|e| format!("failed to build Metal render pipeline `{fragment}`: {e}"))
}

fn make_shared_texture(
    device: &ProtocolObject<dyn MTLDevice>,
    width: u32,
    height: u32,
) -> Result<Retained<ProtocolObject<dyn MTLTexture>>, String> {
    let desc = unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
            MTLPixelFormat::BGRA8Unorm,
            width as usize,
            height as usize,
            false,
        )
    };
    desc.setStorageMode(MTLStorageMode::Shared);
    desc.setUsage(MTLTextureUsage::ShaderRead);
    device
        .newTextureWithDescriptor(&desc)
        .ok_or_else(|| format!("failed to create {width} x {height} Metal texture"))
}

/// Window-backed Metal renderer attached to a winit `Window`'s `NSView` via `CAMetalLayer`.
pub struct Renderer {
    core: MetalCore,
    layer: Retained<CAMetalLayer>,
    drawable_size: (u32, u32),
    contents_scale: f64,
}

impl Renderer {
    pub fn new(window: &Window) -> Result<Self, String> {
        let core = MetalCore::new()?;
        let handle = window.window_handle().map_err(|e| format!("cannot read window handle: {e}"))?;
        let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
            return Err("window is not backed by AppKit".into());
        };
        let size = window.inner_size();
        let scale = window.scale_factor();
        let layer = unsafe { CAMetalLayer::new() };
        unsafe {
            layer.setDevice(Some(&core.device));
            layer.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
            layer.setFramebufferOnly(true);
            layer.setOpaque(true);
            // Triple-buffered async presentation (default displaySyncEnabled = true paces to 60/120 Hz VSync
            // without tearing or runaway >refresh GPU passes, while 3 drawables absorb 64 Hz DWM phase jitter).
            layer.setMaximumDrawableCount(3);
            layer.setPresentsWithTransaction(false);
            layer.setContentsScale(scale);
            layer.setDrawableSize(CGSize::new(size.width.max(1) as f64, size.height.max(1) as f64));
            let view: &NSView = &*appkit.ns_view.as_ptr().cast::<NSView>();
            view.setLayer(Some(&layer));
            view.setWantsLayer(true);
        }
        Ok(Self { core, layer, drawable_size: (size.width, size.height), contents_scale: scale })
    }

    pub fn guest_size(&self) -> Option<(u32, u32)> {
        self.core.guest_size()
    }

    pub fn ensure_guest_texture(&mut self, width: u32, height: u32) -> Result<(), String> {
        self.core.ensure_guest_texture(width, height)
    }

    pub fn upload_fb_rect(&mut self, fb: &Framebuffer, mode: &Mode, rect: (u32, u32, u32, u32)) {
        self.core.upload_fb_rect(fb, mode, rect);
    }

    pub fn upload_packed_rows(&mut self, width: u32, y_min: u32, y_max: u32, packed: &[u32]) {
        self.core.upload_packed_rows(width, y_min, y_max, packed);
    }

    pub fn upload_cursor(&mut self, shape: u64, bgra: &[u8]) {
        self.core.upload_cursor(shape, bgra);
    }

    fn sync_layer(&mut self, dw: u32, dh: u32, scale: f64) {
        if self.contents_scale != scale {
            self.layer.setContentsScale(scale);
            self.contents_scale = scale;
        }
        if self.drawable_size != (dw, dh) {
            unsafe { self.layer.setDrawableSize(CGSize::new(dw as f64, dh as f64)) };
            self.drawable_size = (dw, dh);
        }
    }

    /// Renders and presents the current persistent guest texture (with optional captured-mode cursor) to the window.
    pub fn present_picture(&mut self, mode: &Mode, cursor: Option<Cursor>, dw: u32, dh: u32, scale: f64) -> bool {
        self.sync_layer(dw, dh, scale);
        autoreleasepool(|_| {
            let Some(drawable) = (unsafe { self.layer.nextDrawable() }) else { return false };
            let target = unsafe { drawable.texture() };
            self.core.encode_and_commit(&target, dw, dh, Some(mode), cursor, Some(&drawable))
        })
    }

    /// Clears the window drawable to black (display off).
    pub fn present_black(&mut self, dw: u32, dh: u32, scale: f64) -> bool {
        self.sync_layer(dw, dh, scale);
        autoreleasepool(|_| {
            let Some(drawable) = (unsafe { self.layer.nextDrawable() }) else { return false };
            let target = unsafe { drawable.texture() };
            self.core.encode_and_commit(&target, dw, dh, None, None, Some(&drawable))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::{AsRawFd, OwnedFd};

    fn make_render_target(
        device: &ProtocolObject<dyn MTLDevice>,
        width: u32,
        height: u32,
    ) -> Retained<ProtocolObject<dyn MTLTexture>> {
        let desc = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                MTLPixelFormat::BGRA8Unorm,
                width as usize,
                height as usize,
                false,
            )
        };
        desc.setStorageMode(MTLStorageMode::Shared);
        desc.setUsage(MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead);
        device.newTextureWithDescriptor(&desc).expect("offscreen render target")
    }

    fn read_target(tex: &ProtocolObject<dyn MTLTexture>, width: u32, height: u32) -> Vec<u32> {
        let mut out = vec![0u32; width as usize * height as usize];
        let region = MTLRegion {
            origin: MTLOrigin { x: 0, y: 0, z: 0 },
            size: MTLSize { width: width as usize, height: height as usize, depth: 1 },
        };
        unsafe {
            tex.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                NonNull::new(out.as_mut_ptr().cast()).unwrap(),
                width as usize * 4,
                region,
                0,
            );
        }
        out
    }

    fn shared_fb(len: usize, name: &str) -> (Framebuffer, *mut u8, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!("natemu-viewer-metal-{name}-{}", std::process::id()));
        let file = std::fs::File::options().read(true).write(true).create(true).truncate(true).open(&path).unwrap();
        file.set_len(len as u64).unwrap();
        let fd = OwnedFd::from(file);
        let w = unsafe {
            libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd.as_raw_fd(), 0)
        };
        assert_ne!(w, libc::MAP_FAILED);
        (Framebuffer::map(&fd, len as u64).unwrap(), w.cast(), path)
    }

    #[test]
    fn cursor_ndc_maps_top_left_and_clips_offscreen() {
        // Nonzero hot_x/hot_y must NOT be subtracted from top-left (x, y).
        let c = Cursor { visible: true, x: 10, y: 6, hot_x: 4, hot_y: 5, ..Cursor::default() };
        assert!(cursor_overlaps_picture(&c, 100, 100));
        let [x0, y0, x1, y1] = cursor_ndc(&c, 100, 100);
        assert!((x0 - (-0.8)).abs() < 1e-6);
        assert!((y0 - 0.88).abs() < 1e-6);
        assert!((x1 - 0.48).abs() < 1e-6);
        assert!((y1 - (-0.40)).abs() < 1e-6);

        let off_right = Cursor { x: 100, y: 10, hot_x: 10, hot_y: 10, ..Cursor::default() };
        assert!(!cursor_overlaps_picture(&off_right, 100, 100));
        let off_left = Cursor { x: -64, y: 10, hot_x: 10, hot_y: 10, ..Cursor::default() };
        assert!(!cursor_overlaps_picture(&off_left, 100, 100));
        let partial = Cursor { x: -63, y: 10, hot_x: 10, hot_y: 10, ..Cursor::default() };
        assert!(cursor_overlaps_picture(&partial, 100, 100));
    }

    /// End-to-end Metal pipeline test on real hardware (skips only if no Metal device exists):
    /// verifies `x8r8g8b8` & `b8g8r8x8` swizzle, nearest-neighbour scaling + black letterbox, partial `replaceRegion`
    /// preserving untouched pixels, Bochs dirty-row upload, alpha-blended cursor quad + viewport clipping, and black
    /// display-off clear.
    #[test]
    fn offscreen_metal_renders_formats_partial_updates_and_cursor() {
        let Ok(mut core) = MetalCore::new() else {
            eprintln!("skipping Metal offscreen render test: no Metal device");
            return;
        };

        // 1. 2 x 1 x8r8g8b8 (red, blue) into 4 x 3 target: 2x nearest scale, last row black letterbox.
        let target = make_render_target(&core.device, 4, 3);
        let le = Mode { width: 2, height: 1, stride: 8, offset: 0, big_endian: false, present: false };
        core.ensure_guest_texture(2, 1).unwrap();
        core.upload_packed_rows(2, 0, 1, &[0xAA_FF0000, 0x55_0000FF]);
        assert!(core.encode_and_commit(&target, 4, 3, Some(&le), None, None));
        core.wait_for_gpu();
        let (r, b, k) = (0xFF_FF0000u32, 0xFF_0000FFu32, 0xFF_000000u32);
        assert_eq!(read_target(&target, 4, 3), vec![r, r, b, b, r, r, b, b, k, k, k, k]);

        // 2. b8g8r8x8 ([X, R, G, B] in memory): red = 0x0000FFAA, green = 0x00FF00AA, blue = 0xFF0000AA.
        let target3 = make_render_target(&core.device, 3, 1);
        let be = Mode { width: 3, height: 1, stride: 12, offset: 0, big_endian: true, present: false };
        core.ensure_guest_texture(3, 1).unwrap();
        core.upload_packed_rows(3, 0, 1, &[0x0000_FFAA, 0x00FF_00AA, 0xFF00_00AA]);
        assert!(core.encode_and_commit(&target3, 3, 1, Some(&be), None, None));
        core.wait_for_gpu();
        let g = 0xFF_00FF00u32;
        assert_eq!(read_target(&target3, 3, 1), vec![r, g, b]);

        // 3. Direct partial replaceRegion from mapped shm preserves untouched pixels and handles clamped fallback.
        let (fb, wptr, path) = shared_fb(4 * 4 * 4, "partial");
        let words = unsafe { std::slice::from_raw_parts_mut(wptr.cast::<u32>(), 16) };
        words.fill(0x00_00FF00); // all green
        let mode4 = Mode { width: 4, height: 4, stride: 16, offset: 0, big_endian: false, present: true };
        let target4 = make_render_target(&core.device, 4, 4);
        core.ensure_guest_texture(4, 4).unwrap();
        core.upload_fb_rect(&fb, &mode4, (0, 0, 4, 4));
        // Overwrite only (1, 2, 2, 1) to red in shm and upload only that rect.
        words[2 * 4 + 1] = 0x00_FF0000;
        words[2 * 4 + 2] = 0x00_FF0000;
        // Also change (0, 0) in shm WITHOUT uploading it: the texture must keep green there!
        words[0] = 0x00_0000FF;
        core.upload_fb_rect(&fb, &mode4, (1, 2, 2, 1));
        assert!(core.encode_and_commit(&target4, 4, 4, Some(&mode4), None, None));
        core.wait_for_gpu();
        let px = read_target(&target4, 4, 4);
        assert_eq!(px[0], g, "untouched texel kept previous value");
        assert_eq!(px[2 * 4 + 1], r);
        assert_eq!(px[2 * 4 + 2], r);
        assert_eq!(px[2 * 4 + 3], g);
        let _ = std::fs::remove_file(path);

        // 4. Display off clears drawable to opaque black.
        assert!(core.encode_and_commit(&target4, 4, 4, None, None, None));
        core.wait_for_gpu();
        assert!(read_target(&target4, 4, 4).iter().all(|&p| p == k));

        // 5. Captured-mode hardware cursor quad: 100x100 dark-blue picture scaled 2x into 200x200,
        //    cursor top-left at (10, 6) with nonzero hot spot (4, 5) that must NOT shift the quad,
        //    verifying premultiplied src-over blending (`One` + `OneMinusSourceAlpha`).
        let bg = 0xFF_0000C8u32; // opaque dark blue (R=0, G=0, B=200)
        let mode_c = Mode { width: 100, height: 100, stride: 400, offset: 0, big_endian: false, present: true };
        let target_c = make_render_target(&core.device, 200, 200);
        core.ensure_guest_texture(100, 100).unwrap();
        core.upload_packed_rows(100, 0, 100, &vec![bg; 100 * 100]);
        let mut cursor_img = vec![0u8; picture::CURSOR * picture::CURSOR * 4];
        // Pixel (0,0) opaque red [B=0,G=0,R=255,A=255];
        // Pixel (1,0) premultiplied 50% white [B=128,G=128,R=128,A=128] -> over (0,0,200):
        //   R = 128, G = 128, B = 128 + round(200 * (1 - 128/255)) = 228 (0xE4), A = 0xFF.
        //   (Under straight-alpha SourceAlpha, R would be 64 instead of 128.)
        cursor_img[..8].copy_from_slice(&[0, 0, 255, 255, 128, 128, 128, 128]);
        core.upload_cursor(1, &cursor_img);
        let c = Cursor { shape: 1, visible: true, x: 10, y: 6, hot_x: 4, hot_y: 5 };
        assert!(core.encode_and_commit(&target_c, 200, 200, Some(&mode_c), Some(c), None));
        core.wait_for_gpu();
        let out_c = read_target(&target_c, 200, 200);
        assert_eq!(out_c[12 * 200 + 20], 0xFF_FF0000);
        assert_eq!(out_c[13 * 200 + 21], 0xFF_FF0000);
        let blended = out_c[12 * 200 + 22];
        let (ba, br, bg_c, bb) = ((blended >> 24) & 0xff, (blended >> 16) & 0xff, (blended >> 8) & 0xff, blended & 0xff);
        assert_eq!(ba, 0xFF);
        assert!((br as i32 - 128).abs() <= 1, "premultiplied R={br:#x}");
        assert!((bg_c as i32 - 128).abs() <= 1, "premultiplied G={bg_c:#x}");
        assert!((bb as i32 - 228).abs() <= 1, "premultiplied B={bb:#x}");
        assert_eq!(out_c.iter().filter(|&&v| v != bg).count(), 8);

        // 6. Cursor overhanging the picture right/bottom edge must be clipped to the picture viewport, not letterbox!
        let target_lb = make_render_target(&core.device, 200, 240); // fit(100,100,200,240) = (0, 20, 200, 200)
        let c_edge = Cursor { shape: 1, visible: true, x: 99, y: 99, hot_x: 4, hot_y: 5 };
        assert!(core.encode_and_commit(&target_lb, 200, 240, Some(&mode_c), Some(c_edge), None));
        core.wait_for_gpu();
        let out_lb = read_target(&target_lb, 200, 240);
        // Bottom letterbox rows 220..240 must stay pure black!
        assert!(out_lb[220 * 200..].iter().all(|&v| v == k));
        // Inside picture at (198, 218) (corresponding to guest (99,99)): cursor texel (0,0) opaque red.
        assert_eq!(out_lb[218 * 200 + 198], 0xFF_FF0000);
    }

    /// Timing & minor page fault comparison at 1080p@200% (1920x1080 guest -> 3840x2160 physical):
    /// compares the old softbuffer-style per-frame CPU path (allocate+zero 3840x2160 u32 buffer + CPU nearest scale)
    /// against Metal partial redraw (`replaceRegion` + GPU blit to 3840x2160 target).
    #[test]
    #[ignore = "timing check; run with `cargo test --release -p natemu-viewer bench_partial_redraw -- --ignored --nocapture`"]
    fn bench_partial_redraw_1080p_200pct() {
        fn rusage() -> (u64, i64) {
            let mut ru = std::mem::MaybeUninit::<libc::rusage>::zeroed();
            unsafe { libc::getrusage(libc::RUSAGE_SELF, ru.as_mut_ptr()) };
            let ru = unsafe { ru.assume_init() };
            let cpu_us = (ru.ru_utime.tv_sec as u64 + ru.ru_stime.tv_sec as u64) * 1_000_000
                + ru.ru_utime.tv_usec as u64
                + ru.ru_stime.tv_usec as u64;
            (cpu_us, ru.ru_minflt)
        }

        let (sw, sh, dw, dh) = (1920u32, 1080u32, 3840u32, 2160u32);
        let (fb, wptr, path) = shared_fb(sw as usize * sh as usize * 4, "bench");
        let words = unsafe { std::slice::from_raw_parts_mut(wptr.cast::<u32>(), (sw * sh) as usize) };
        for (i, p) in words.iter_mut().enumerate() {
            *p = (i as u32).wrapping_mul(2654435761);
        }
        let mode = Mode { width: sw, height: sh, stride: sw * 4, offset: 0, big_endian: false, present: true };
        let iters = 60u32;

        // Baseline: simulate softbuffer macOS per-frame Vec<u32> alloc+zero + picture::draw 2x CPU scale.
        let mut src_copy = Vec::new();
        fb.copy(&mode, &mut src_copy);
        let xs: Vec<usize> = (0..dw as usize).map(|x| x * sw as usize / dw as usize).collect();
        let t0 = std::time::Instant::now();
        let (cpu0, flt0) = rusage();
        let mut checksum = 0u64;
        for _ in 0..iters {
            let mut out = vec![0u32; (dw * dh) as usize]; // softbuffer allocates & zeroes every frame
            out.fill(0); // picture::draw zeroed a second time
            for y in 0..dh as usize {
                let row = &src_copy[(y * sh as usize / dh as usize) * sw as usize..][..sw as usize];
                let dst = &mut out[y * dw as usize..(y + 1) * dw as usize];
                for (d, &sx) in dst.iter_mut().zip(&xs) {
                    *d = row[sx] & 0x00ff_ffff;
                }
            }
            checksum = checksum.wrapping_add(u64::from(out[0]) + u64::from(out[out.len() - 1]));
        }
        let (cpu1, flt1) = rusage();
        let wall_old = t0.elapsed();
        eprintln!(
            "old CPU softbuffer-style 1080p@200% ({iters} frames, sum={checksum}): wall={:.2} ms/f, cpu={:.2} ms/f, minflt={}/f",
            wall_old.as_secs_f64() * 1000.0 / f64::from(iters),
            (cpu1 - cpu0) as f64 / 1000.0 / f64::from(iters),
            (flt1 - flt0) as f64 / f64::from(iters),
        );

        let mut core = MetalCore::new().expect("Metal device");
        let target = make_render_target(&core.device, dw, dh);
        core.ensure_guest_texture(sw, sh).unwrap();
        core.upload_fb_rect(&fb, &mode, (0, 0, sw, sh));
        assert!(core.encode_and_commit(&target, dw, dh, Some(&mode), None, None));
        core.wait_for_gpu();

        for (label, rect) in [
            ("Metal 0.05% damage (40x26)", Some((500u32, 400u32, 40u32, 26u32))),
            ("Metal 13% damage (690x390)", Some((300, 200, 690, 390))),
            ("Metal 100% full frame (1920x1080)", Some((0, 0, sw, sh))),
            ("Metal resize-only (0% upload)", None),
        ] {
            let t0 = std::time::Instant::now();
            let (cpu0, flt0) = rusage();
            for _ in 0..iters {
                if let Some(r) = rect {
                    core.upload_fb_rect(&fb, &mode, r);
                }
                assert!(core.encode_and_commit(&target, dw, dh, Some(&mode), None, None));
            }
            core.wait_for_gpu();
            let (cpu1, flt1) = rusage();
            let wall = t0.elapsed();
            eprintln!(
                "{label} ({iters} frames): wall={:.2} ms/f, cpu={:.2} ms/f, minflt={:.1}/f",
                wall.as_secs_f64() * 1000.0 / f64::from(iters),
                (cpu1 - cpu0) as f64 / 1000.0 / f64::from(iters),
                (flt1 - flt0) as f64 / f64::from(iters),
            );
        }
        let _ = std::fs::remove_file(path);
    }
}
