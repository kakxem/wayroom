mod overlay;
pub(crate) mod pixels;
mod shm;

pub(crate) use overlay::{header_rows, warmup_font, OverlayCache, OverlayTarget};
pub(crate) use shm::capture as capture_shm;

pub use overlay::{attach_pill_logical_size, detach_start};
use overlay::{build_ai_cursor_buffer, build_attach_pill_buffer, build_detach_tooltip_buffer};

use std::fs::File;
use std::os::fd::OwnedFd;
use std::path::PathBuf;

use anyhow::{anyhow, bail, Context, Result};
use smithay::backend::allocator::dmabuf::{AsDmabuf, Dmabuf};
use smithay::backend::allocator::gbm::{GbmAllocator, GbmBufferFlags, GbmDevice};
use smithay::backend::allocator::{Allocator, Fourcc, Modifier};
use smithay::backend::drm::{DrmDeviceFd, DrmNode};
use smithay::backend::egl::native::EGLSurfacelessDisplay;
use smithay::backend::egl::{EGLContext, EGLDevice, EGLDisplay};
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::element::memory::{
    MemoryRenderBuffer, MemoryRenderBufferRenderElement,
};
use smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement;
use smithay::backend::renderer::element::utils::{Relocate, RelocateRenderElement, RescaleRenderElement};
use smithay::backend::renderer::element::{AsRenderElements, Element, Kind};
use smithay::backend::renderer::gles::{GlesRenderer, GlesTarget, GlesTexture};
use smithay::backend::renderer::{
    Bind, Color32F, ExportMem, ImportAll, ImportDma, ImportEgl, ImportMem, Offscreen, Renderer,
};
use smithay::desktop::Window;
type PopupLayers = [(Window, Point<i32, smithay::utils::Logical>)];
use smithay::reexports::wayland_server::DisplayHandle;
use smithay::utils::{
    Buffer as BufferCoords, DeviceFd, Physical, Point, Rectangle, Scale, Size, Transform,
};
use smithay::wayland::dmabuf::{DmabufFeedbackBuilder, DmabufGlobal, DmabufState};
use tracing::{debug, info, warn};

smithay::backend::renderer::element::render_elements! {
    pub HostRenderElement<R> where R: ImportAll + ImportMem;
    Surface = WaylandSurfaceRenderElement<R>,
    Memory = MemoryRenderBufferRenderElement<R>,
}

pub use crate::protocol::AiCursorOverlay;
use crate::protocol::CaptureSize;

impl CaptureSize {
    fn dimensions(self, w: u32, h: u32) -> (u32, u32) {
        let title = match self {
            Self::Native => return (w, h),
            Self::Limit(max) => return crate::protocol::compute_scaled_dims(w, h, Some(max)),
            Self::Video { title } => title,
        };
        // At native size the recorder can resample only the changed strips.
        // On a large input, avoid moving an entire HD or 4K frame across
        // processes. Fit once, reserving the caption at output resolution.
        if u64::from(w) * u64::from(h) < u64::from(pixels::W * pixels::H * 2) {
            return (w, h);
        }
        let rows = |width| {
            if title {
                overlay::caption_height(width)
            } else {
                0
            }
        };
        let area = pixels::fit(w, h.saturating_add(rows(w)));
        let out_h = area.h.saturating_sub(rows(area.w));
        if area.w < 240 || out_h < 2 {
            return (w, h);
        }
        (area.w, out_h)
    }
}

// Keep shared edges and popup offsets identical across software and GL capture.
fn capture_elements<E: Element>(
    elements: &[E],
    scale: Scale<f64>,
    bounds: Rectangle<i32, Physical>,
    size: Size<i32, Physical>,
) -> Vec<RelocateRenderElement<RescaleRenderElement<&E>>> {
    let ratio = Scale {
        x: f64::from(size.w) / f64::from(bounds.size.w),
        y: f64::from(size.h) / f64::from(bounds.size.h),
    };
    // Round shared edges only once. Rounding each width independently
    // would open seams between adjacent subsurfaces at fractional scales.
    let edge = |p: Point<i32, Physical>| {
        (p - bounds.loc)
            .to_f64()
            .upscale(ratio)
            .to_i32_round::<i32>()
    };
    elements
        .iter()
        .filter_map(|elem| {
            let geo = elem.geometry(scale);
            let start = edge(geo.loc);
            let end = edge(geo.loc + geo.size.to_point());
            let dst = end - start;
            if dst.x <= 0 || dst.y <= 0 {
                return None;
            }
            let factor = Scale {
                x: f64::from(dst.x) / f64::from(geo.size.w),
                y: f64::from(dst.y) / f64::from(geo.size.h),
            };
            let element = RescaleRenderElement::from_element(elem, geo.loc, factor);
            Some(RelocateRenderElement::from_element(
                element,
                start,
                Relocate::Absolute,
            ))
        })
        .collect()
}

pub struct GpuContext {
    pub renderer: GlesRenderer,
    pub render_node: Option<DrmNode>,
    pub gbm_allocator: Option<GbmAllocator<DrmDeviceFd>>,
    pub backend_name: String,
    pub dmabuf_global: Option<DmabufGlobal>,
}

#[derive(Default)]
struct OverlayBuffers {
    ai_cursor_parked: Option<MemoryRenderBuffer>,
    ai_cursor_idle: Option<MemoryRenderBuffer>,
    ai_cursor_click: Option<MemoryRenderBuffer>,
    attach_pill_idle: Option<MemoryRenderBuffer>,
    attach_pill_active: Option<MemoryRenderBuffer>,
    attach_pill_hover: Option<MemoryRenderBuffer>,
    detach_tooltip: Option<MemoryRenderBuffer>,
    attach_pill_scale: f64,
}

#[derive(Clone, Copy)]
pub(crate) struct HostView {
    pub width: i32,
    pub height: i32,
    pub pill_pos: (f64, f64),
    pub detach_hover_t: f32,
    pub ui_scale: f64,
}

pub(crate) struct HostScene {
    pub window: Window,
    pub layers: Vec<(Window, Point<i32, smithay::utils::Logical>)>,
    pub scale: f64,
    pub id: u64,
    pub cursor: Option<AiCursorOverlay>,
    pub view: HostView,
}

pub struct WindowRenderCache {
    pub texture: GlesTexture,
    pub damage_tracker: OutputDamageTracker,
    pub size: Size<i32, Physical>,
    pub scale: f64,
    pub has_rendered: bool,
}

pub struct RenderedCapture {
    pub width: u32,
    pub height: u32,
    pub logical_width: f64,
    pub logical_height: f64,
    pub scale: f64,
    pub origin_x: f64,
    pub origin_y: f64,
    pub rgba: Vec<u8>,
}

fn scene_bounds<E: Element>(elements: &[E], scale: Scale<f64>) -> Option<Rectangle<i32, Physical>> {
    elements.iter().map(|e| e.geometry(scale)).reduce(|a, b| a.merge(b))
}

impl RenderedCapture {
    // Keep input coordinates relative to the original scene even when readback is scaled.
    fn from_scene(bounds: Rectangle<i32, Physical>, scale: Scale<f64>, size: CaptureSize) -> Self {
        let (width, height) = size.dimensions(bounds.size.w as u32, bounds.size.h as u32);
        Self {
            width, height, rgba: Vec::new(),
            logical_width: f64::from(bounds.size.w) / scale.x,
            logical_height: f64::from(bounds.size.h) / scale.y,
            scale: scale.x,
            origin_x: f64::from(bounds.loc.x) / scale.x,
            origin_y: f64::from(bounds.loc.y) / scale.y,
        }
    }
}

pub(crate) fn find_render_node_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/dev/dri") {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                if name.starts_with("renderD") {
                    paths.push(entry.path());
                }
            }
        }
    }
    paths.sort();
    paths
}

impl GpuContext {
    pub fn new(dh: &DisplayHandle) -> Result<Self> {
        let (display, render_node, backend_name) = Self::init_egl_display()?;
        let context = EGLContext::new(&display).context("failed creating configless EGLContext")?;
        let mut renderer =
            unsafe { GlesRenderer::new(context) }.context("failed creating GlesRenderer")?;

        if let Err(err) = renderer.bind_wl_display(dh) {
            debug!(
                "eglBindWaylandDisplayWL skipped/unsupported ({err:?}); using zwp_linux_dmabuf_v1"
            );
        }

        let gbm_allocator = render_node.as_ref().and_then(|node| {
            let path = node.dev_path()?;
            let file = File::options().read(true).write(true).open(&path).ok()?;
            let fd = DrmDeviceFd::new(DeviceFd::from(OwnedFd::from(file)));
            let gbm = GbmDevice::new(fd).ok()?;
            Some(GbmAllocator::new(gbm, GbmBufferFlags::RENDERING))
        });

        info!(
            backend = %backend_name,
            render_node = ?render_node,
            dmabuf_export = gbm_allocator.is_some(),
            "initialized headless GPU renderer"
        );

        Ok(Self {
            renderer,
            render_node,
            gbm_allocator,
            backend_name,
            dmabuf_global: None,
        })
    }

    pub fn release_overlay_buffers(&mut self) {
        let _ = self.renderer.cleanup_texture_cache();
    }

    fn init_egl_display() -> Result<(EGLDisplay, Option<DrmNode>, String)> {
        // 1. Prefer hardware EGLDevice with a DRM render node.
        match EGLDevice::enumerate() {
            Ok(devices) => {
                for device in devices {
                    if device.is_software() {
                        continue;
                    }
                    let node = match device.try_get_render_node() {
                        Ok(Some(node)) => node,
                        _ => continue,
                    };
                    match unsafe { EGLDisplay::new(device) } {
                        Ok(display) => {
                            let name = format!("egl-device({})", node);
                            return Ok((display, Some(node), name));
                        }
                        Err(err) => {
                            debug!("EGLDevice for {node} failed: {err:?}");
                        }
                    }
                }
            }
            Err(err) => {
                debug!("EGLDevice::enumerate failed: {err:?}");
            }
        }

        // 2. Fallback: GBM device on /dev/dri/renderD*.
        for path in find_render_node_paths() {
            let Ok(file) = File::options().read(true).write(true).open(&path) else {
                continue;
            };
            let fd = DrmDeviceFd::new(DeviceFd::from(OwnedFd::from(file)));
            let Ok(gbm) = GbmDevice::new(fd) else {
                continue;
            };
            let node = DrmNode::from_path(&path).ok();
            match unsafe { EGLDisplay::new(gbm) } {
                Ok(display) => {
                    let name = format!("gbm({})", path.display());
                    return Ok((display, node, name));
                }
                Err(err) => {
                    debug!("GBM EGLDisplay on {} failed: {err:?}", path.display());
                }
            }
        }

        // 3. Last resort: EGLSurfacelessDisplay (software / llvmpipe).
        let display = unsafe { EGLDisplay::new(EGLSurfacelessDisplay) }
            .context("all headless EGLDisplay backends failed (device, gbm, surfaceless)")?;
        Ok((display, None, "surfaceless".to_string()))
    }

    pub fn setup_dmabuf(&mut self, dh: &DisplayHandle, dmabuf_state: &mut DmabufState) {
        let formats = self.renderer.dmabuf_formats();
        // GTK 4.18 binds v6 but still expects main_device. Smithay offers v3
        // without feedback or v6 with feedback (niri-wm/niri#4586).
        let legacy = std::env::var("WAYROOM_DMABUF_VERSION").as_deref() == Ok("3");
        let global = if let Some(node) = self.render_node.filter(|_| !legacy) {
            match DmabufFeedbackBuilder::new(node.dev_id(), formats.clone()).build() {
                Ok(feedback) => dmabuf_state
                    .create_global_with_default_feedback::<crate::compositor::WayroomState>(
                        dh, &feedback,
                    ),
                Err(err) => {
                    warn!("failed building dmabuf feedback, falling back to v3: {err:?}");
                    dmabuf_state.create_global::<crate::compositor::WayroomState>(dh, formats)
                }
            }
        } else {
            dmabuf_state.create_global::<crate::compositor::WayroomState>(dh, formats)
        };
        self.dmabuf_global = Some(global);
    }

    pub fn import_dmabuf(&mut self, dmabuf: &Dmabuf) -> bool {
        self.renderer.import_dmabuf(dmabuf, None).is_ok()
    }

    fn window_elements(
        &mut self,
        window: &Window,
        layers: &PopupLayers,
        loc: Point<i32, Physical>,
        scale: Scale<f64>,
    ) -> Vec<WaylandSurfaceRenderElement<GlesRenderer>> {
        let mut elements = Vec::new();
        for (popup, offset) in layers {
            let pos = loc + offset.to_physical_precise_round(scale);
            let layer: Vec<WaylandSurfaceRenderElement<GlesRenderer>> =
                popup.render_elements(&mut self.renderer, pos, scale, 1.0);
            elements.extend(layer);
        }
        let base: Vec<WaylandSurfaceRenderElement<GlesRenderer>> =
            window.render_elements(&mut self.renderer, loc, scale, 1.0);
        elements.extend(base);
        elements
    }

    // A native-sized, untransformed texture already contains the result of
    // composing a single opaque layer over transparent black. Some imported
    // textures cannot be bound as a framebuffer; fall back in that case.
    fn read_single_texture(
        &mut self,
        elements: &[WaylandSurfaceRenderElement<GlesRenderer>],
        width: u32,
        height: u32,
    ) -> Option<Vec<u8>> {
        use smithay::backend::renderer::{element::surface::WaylandSurfaceTexture, Texture};
        let [layer] = elements else { return None };
        let WaylandSurfaceTexture::Texture(texture) = layer.texture() else {
            return None;
        };
        let rect = Rectangle::from_size(texture.size());
        if layer.transform() != Transform::Normal
            || layer.alpha() != 1.0
            || texture.is_y_inverted()
            || texture.width() != width
            || texture.height() != height
            || layer.src() != rect.to_f64()
        {
            return None;
        }
        let opaque = match texture.format()? {
            Fourcc::Abgr8888 | Fourcc::Argb8888 => false,
            Fourcc::Xbgr8888 | Fourcc::Xrgb8888 => true,
            _ => return None,
        };
        let mapping = self
            .renderer
            .copy_texture(texture, rect, Fourcc::Abgr8888)
            .ok()?;
        let mut pixels = self.renderer.map_texture(&mapping).ok()?.to_vec();
        if opaque {
            for p in pixels.as_chunks_mut::<4>().0 {
                p[3] = 255;
            }
        }
        Some(pixels)
    }

    pub fn render_window_capture(
        &mut self,
        window: &Window,
        layers: &PopupLayers,
        scale_f: f64,
        capture_size: CaptureSize,
    ) -> Result<Option<RenderedCapture>> {
        let scale = Scale::from(scale_f);
        let geo = window.geometry();
        let loc = Point::from((-geo.loc.x, -geo.loc.y)).to_physical_precise_round(scale);
        let elements = self.window_elements(window, layers, loc, scale);

        let Some(bounds) = scene_bounds(&elements, scale) else {
            return Ok(None);
        };

        if bounds.size.w <= 0 || bounds.size.h <= 0 {
            bail!("window has empty rendered bounds: {:?}", bounds.size);
        }

        let mut capture = RenderedCapture::from_scene(bounds, scale, capture_size);
        let (width, height) = (capture.width, capture.height);
        if (width, height) == (bounds.size.w as u32, bounds.size.h as u32) {
            if let Some(bytes) = self.read_single_texture(&elements, width, height) {
                let _ = self.renderer.cleanup_texture_cache();
                capture.rgba = bytes;
                return Ok(Some(capture));
            }
        }
        let size = Size::<i32, Physical>::from((width as i32, height as i32));
        let relocated = capture_elements(&elements, scale, bounds, size);

        let buf_size: Size<i32, BufferCoords> = size.to_logical(1).to_buffer(1, Transform::Normal);
        let mut texture: GlesTexture = self
            .renderer
            .create_buffer(Fourcc::Abgr8888, buf_size)
            .context("failed creating capture GlesTexture")?;
        let rgba = {
            let mut target: GlesTarget<'_> = self
                .renderer
                .bind(&mut texture)
                .context("failed binding capture GlesTexture")?;
            let mut tracker = OutputDamageTracker::new(size, scale, Transform::Normal);
            tracker
                .render_output(
                    &mut self.renderer,
                    &mut target,
                    0,
                    &relocated,
                    Color32F::TRANSPARENT,
                )
                .map_err(|err| anyhow!("capture render_output failed: {err:?}"))?;

            let mapping = self
                .renderer
                .copy_framebuffer(&target, Rectangle::from_size(buf_size), Fourcc::Abgr8888)
                .context("copy_framebuffer(Abgr8888) failed")?;
            self.renderer
                .map_texture(&mapping)
                .context("map_texture failed")?
                .to_vec()
        };

        let _ = self.renderer.cleanup_texture_cache();

        capture.rgba = rgba;
        Ok(Some(capture))
    }

    pub fn has_dmabuf_export(&self) -> bool {
        self.gbm_allocator.is_some()
    }

    pub fn allocate_dmabuf(
        &mut self,
        width: u32,
        height: u32,
        fourcc: Fourcc,
        host_modifiers: &[Modifier],
    ) -> Result<Dmabuf> {
        let allocator = self
            .gbm_allocator
            .as_mut()
            .context("no GBM allocator available for DMA-BUF export")?;

        let render_mods = self.renderer.dmabuf_formats();
        let modifiers: Vec<Modifier> = if host_modifiers.is_empty() {
            // Host did not advertise explicit modifiers (e.g. dmabuf v2); only allow Linear if renderer supports it.
            render_mods
                .iter()
                .filter(|f| f.code == fourcc && f.modifier == Modifier::Linear)
                .map(|f| f.modifier)
                .collect()
        } else {
            host_modifiers
                .iter()
                .copied()
                .filter(|m| {
                    render_mods
                        .iter()
                        .any(|f| f.code == fourcc && f.modifier == *m)
                })
                .collect()
        };

        if modifiers.is_empty() {
            bail!(
                "no common DMA-BUF modifiers between host ({} mods) and GPU renderer for {fourcc:?}; falling back to SHM",
                host_modifiers.len()
            );
        }

        let bo = allocator
            .create_buffer(width, height, fourcc, &modifiers)
            .with_context(|| {
                format!(
                    "GBM create_buffer({width}x{height}, {fourcc:?}, {} modifiers) failed",
                    modifiers.len()
                )
            })?;
        bo.export().context("failed exporting GBM buffer to Dmabuf")
    }

    fn build_host_elements(
        &mut self,
        scene: &HostScene,
        scale: Scale<f64>,
    ) -> Vec<HostRenderElement<GlesRenderer>> {
        let HostView { pill_pos, detach_hover_t, ui_scale, .. } = scene.view;
        let (window, id, ai_cursor) = (&scene.window, scene.id, scene.cursor);
        let mut buffers = window.user_data().get_or_insert(WindowOverlays::default).borrow_mut();
        buffers.ensure_pill_buffers(id, ui_scale);
        let mut out: Vec<HostRenderElement<GlesRenderer>> = Vec::new();
        let hover_t = detach_hover_t.clamp(0.0, 1.0);
        let mut overlay = |buffer: Option<&MemoryRenderBuffer>, pos, alpha, size, kind| {
            if let Some(buf) = buffer {
                if let Ok(elem) = MemoryRenderBufferRenderElement::from_buffer(
                    &mut self.renderer, pos, buf, Some(alpha), None, size, kind,
                ) {
                    out.push(HostRenderElement::Memory(elem));
                }
            }
        };

        // 1. Topmost: persistent floating AI cursor (glowing when active/clicking, muted when parked).
        if let Some(cur) = ai_cursor {
            if cur.alpha > 0.02 {
                let buf = if cur.clicking {
                    buffers.ai_cursor_click.as_ref()
                } else if cur.active {
                    buffers.ai_cursor_idle.as_ref()
                } else {
                    buffers.ai_cursor_parked.as_ref()
                };
                // Hotspot is at (10, 10) logical inside the 36x36 (72x72@2x) SDF cursor bitmap.
                let offset = 10. * f64::from(cur.size) / 36.;
                let tip_phys =
                    Point::from((cur.x - offset, cur.y - offset)).to_physical_precise_round(scale);
                overlay(buf, tip_phys, cur.alpha.clamp(0., 1.), Some((cur.size, cur.size).into()), Kind::Cursor);
            }
        }

        // 2. Smoothly animated glassmorphic popover ("Detach") centered under the Detach button.
        if hover_t > 0.01 {
            let ease = 1.0 - (1.0 - hover_t).powi(3);
            let (pw, ph) = attach_pill_logical_size(id, ui_scale);
            let s = ui_scale.clamp(1.0, 1.75);
            let tip_w = (58.0 * s).round();
            let btn_cx = pill_pos.0 + pw - overlay::DETACH_MARGIN * s;
            let tip_x = (btn_cx - tip_w * 0.5).max(0.0);
            let slide_y = f64::from(1.0 - ease) * (-4.0 * s);
            let tip_y = pill_pos.1 + ph - 3.5 * s + slide_y;
            let tip_phys = Point::from((tip_x, tip_y)).to_physical_precise_round(scale);
            overlay(buffers.detach_tooltip.as_ref(), tip_phys, ease, None, Kind::Unspecified);
        }

        // 3. Draggable minimalist floating compositor pill with soft glow + Detach button.
        let pill_buf = if hover_t > 0.25 {
            buffers.attach_pill_hover.as_ref()
        } else if ai_cursor.is_some_and(|c| c.active) {
            buffers.attach_pill_active.as_ref()
        } else {
            buffers.attach_pill_idle.as_ref()
        };
        let pill_phys = Point::from((pill_pos.0, pill_pos.1)).to_physical_precise_round(scale);
        overlay(pill_buf, pill_phys, 1., None, Kind::Unspecified);

        // 4. Underneath: the actual inner Wayland window surfaces & popups.
        let geo = window.geometry();
        let loc = Point::from((-geo.loc.x, -geo.loc.y)).to_physical_precise_round(scale);
        let surfaces = self.window_elements(window, &scene.layers, loc, scale);
        out.extend(surfaces.into_iter().map(HostRenderElement::Surface));

        out
    }

    /// Zero-copy GPU presentation: renders the window directly into an exported DMA-BUF.
    pub fn render_window_to_dmabuf(
        &mut self,
        scene: HostScene,
        dmabuf: &mut Dmabuf,
    ) -> Result<()> {
        let HostView { width, height, .. } = scene.view;
        let scale_f = scene.scale;
        if width <= 0 || height <= 0 {
            bail!("invalid DMA-BUF presentation dimensions: {width}x{height}");
        }
        let scale = Scale::from(scale_f);
        let phys_size = Size::<i32, Physical>::from((width, height));
        let elements = self.build_host_elements(&scene, scale);

        {
            let mut target: GlesTarget<'_> = self
                .renderer
                .bind(dmabuf)
                .context("failed binding Dmabuf as GlesTarget")?;
            let mut tracker = OutputDamageTracker::new(phys_size, scale, Transform::Normal);
            tracker
                .render_output(
                    &mut self.renderer,
                    &mut target,
                    0,
                    &elements,
                    Color32F::TRANSPARENT,
                )
                .map_err(|err| anyhow!("dmabuf render_output failed: {err:?}"))?;
            let _ = self.renderer.with_context(|gl| unsafe {
                gl.Flush();
            });
        }

        let _ = self.renderer.cleanup_texture_cache();
        Ok(())
    }

    /// Renders a window at exact `(width, height)` in XRGB8888/ARGB8888 byte order (`[B, G, R, A]`) for host `wl_shm`.
    pub fn render_window_xrgb8(
        &mut self,
        scene: HostScene,
        cache: &mut Option<WindowRenderCache>,
    ) -> Result<Vec<u8>> {
        let HostView { width, height, .. } = scene.view;
        let scale_f = scene.scale;
        if width <= 0 || height <= 0 {
            bail!("invalid host presentation dimensions: {width}x{height}");
        }
        let scale = Scale::from(scale_f);
        let phys_size = Size::<i32, Physical>::from((width, height));

        let needs_recreate = cache
            .as_ref()
            .is_none_or(|c| c.size != phys_size || (c.scale - scale_f).abs() > f64::EPSILON);
        if needs_recreate {
            let buf_size: Size<i32, BufferCoords> =
                phys_size.to_logical(1).to_buffer(1, Transform::Normal);
            let texture: GlesTexture = self
                .renderer
                .create_buffer(Fourcc::Abgr8888, buf_size)
                .context("failed creating host presentation GlesTexture")?;
            let damage_tracker = OutputDamageTracker::new(phys_size, scale, Transform::Normal);
            *cache = Some(WindowRenderCache {
                texture,
                damage_tracker,
                size: phys_size,
                scale: scale_f,
                has_rendered: false,
            });
        }

        let elements = self.build_host_elements(&scene, scale);

        let c = cache.as_mut().unwrap();
        let age = if c.has_rendered { 1 } else { 0 };
        let bytes = {
            let mut target: GlesTarget<'_> = self
                .renderer
                .bind(&mut c.texture)
                .context("failed binding presentation GlesTexture")?;
            c.damage_tracker
                .render_output(
                    &mut self.renderer,
                    &mut target,
                    age,
                    &elements,
                    Color32F::TRANSPARENT,
                )
                .map_err(|err| anyhow!("presentation render_output failed: {err:?}"))?;
            c.has_rendered = true;

            let rect =
                Rectangle::from_size(phys_size.to_logical(1).to_buffer(1, Transform::Normal));
            if let Ok(mapping) = self
                .renderer
                .copy_framebuffer(&target, rect, Fourcc::Argb8888)
            {
                self.renderer
                    .map_texture(&mapping)
                    .context("map_texture(Argb8888) failed")?
                    .to_vec()
            } else {
                let mapping = self
                    .renderer
                    .copy_framebuffer(&target, rect, Fourcc::Abgr8888)
                    .context("copy_framebuffer(Abgr8888) failed")?;
                let mut rgba = self
                    .renderer
                    .map_texture(&mapping)
                    .context("map_texture(Abgr8888) failed")?
                    .to_vec();
                for px in rgba.chunks_exact_mut(4) {
                    px.swap(0, 2);
                }
                rgba
            }
        };

        let _ = self.renderer.cleanup_texture_cache();
        Ok(bytes)
    }
}

type WindowOverlays = std::cell::RefCell<OverlayBuffers>;

pub fn clear_window_overlays(window: &Window) {
    if let Some(cache) = window.user_data().get::<WindowOverlays>() {
        cache.take();
    }
}

impl OverlayBuffers {
    fn ensure_pill_buffers(&mut self, id: u64, ui_scale: f64) {
        let s = ui_scale.clamp(1.0, 1.75);
        if self.ai_cursor_idle.is_none() {
            self.ai_cursor_parked = Some(build_ai_cursor_buffer(id, false, false));
            self.ai_cursor_idle = Some(build_ai_cursor_buffer(id, true, false));
            self.ai_cursor_click = Some(build_ai_cursor_buffer(id, true, true));
        }
        if self.attach_pill_idle.is_none() || self.attach_pill_scale != s {
            self.attach_pill_idle = Some(build_attach_pill_buffer(id, false, false, s));
            self.attach_pill_active = Some(build_attach_pill_buffer(id, true, false, s));
            self.attach_pill_hover = Some(build_attach_pill_buffer(id, false, true, s));
            self.detach_tooltip = Some(build_detach_tooltip_buffer(s));
            self.attach_pill_scale = s;
        }
    }
}
