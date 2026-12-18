mod overlay;
pub(crate) use overlay::{annotate, annotate_action, recording_header};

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
use smithay::backend::renderer::element::utils::{Relocate, RelocateRenderElement};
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

#[derive(Debug, Clone, Copy)]
pub struct AiCursorOverlay {
    pub x: f64,
    pub y: f64,
    pub alpha: f32,
    pub active: bool,
    pub clicking: bool,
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

    pub fn render_window_capture(
        &mut self,
        window: &Window,
        layers: &PopupLayers,
        scale_f: f64,
    ) -> Result<Option<RenderedCapture>> {
        let scale = Scale::from(scale_f);
        let geo = window.geometry();
        let loc = Point::from((-geo.loc.x, -geo.loc.y)).to_physical_precise_round(scale);
        let elements = self.window_elements(window, layers, loc, scale);

        if elements.is_empty() {
            return Ok(None);
        }

        let bounds: Rectangle<i32, Physical> = elements
            .iter()
            .map(|e| e.geometry(scale))
            .reduce(|a, b| a.merge(b))
            .unwrap_or_default();

        if bounds.size.w <= 0 || bounds.size.h <= 0 {
            bail!("window has empty rendered bounds: {:?}", bounds.size);
        }

        let relocated: Vec<_> = elements
            .iter()
            .map(|elem| {
                RelocateRenderElement::from_element(
                    elem,
                    bounds.loc.upscale(-1),
                    Relocate::Relative,
                )
            })
            .collect();

        let buf_size: Size<i32, BufferCoords> =
            bounds.size.to_logical(1).to_buffer(1, Transform::Normal);
        let mut texture: GlesTexture = self
            .renderer
            .create_buffer(Fourcc::Abgr8888, buf_size)
            .context("failed creating capture GlesTexture")?;
        let rgba = {
            let mut target: GlesTarget<'_> = self
                .renderer
                .bind(&mut texture)
                .context("failed binding capture GlesTexture")?;
            let mut tracker = OutputDamageTracker::new(bounds.size, scale, Transform::Normal);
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

        Ok(Some(RenderedCapture {
            width: bounds.size.w as u32,
            height: bounds.size.h as u32,
            logical_width: f64::from(bounds.size.w) / scale.x,
            logical_height: f64::from(bounds.size.h) / scale.y,
            scale: scale.x,
            origin_x: f64::from(bounds.loc.x) / scale.x,
            origin_y: f64::from(bounds.loc.y) / scale.y,
            rgba,
        }))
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
        window: &Window,
        layers: &PopupLayers,
        scale: Scale<f64>,
        id: u64,
        ai_cursor: Option<AiCursorOverlay>,
        pill_pos: (f64, f64),
        detach_hover_t: f32,
        ui_scale: f64,
    ) -> Vec<HostRenderElement<GlesRenderer>> {
        let mut buffers = window.user_data().get_or_insert(WindowOverlays::default).borrow_mut();
        buffers.ensure_pill_buffers(id, ui_scale);
        let mut out: Vec<HostRenderElement<GlesRenderer>> = Vec::new();
        let hover_t = detach_hover_t.clamp(0.0, 1.0);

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
                let tip_phys =
                    Point::from((cur.x - 10.0, cur.y - 10.0)).to_physical_precise_round(scale);
                if let Some(buf) = buf {
                    if let Ok(elem) = MemoryRenderBufferRenderElement::from_buffer(
                        &mut self.renderer,
                        tip_phys,
                        buf,
                        Some(cur.alpha.clamp(0.0, 1.0)),
                        None,
                        None,
                        Kind::Cursor,
                    ) {
                        out.push(HostRenderElement::Memory(elem));
                    }
                }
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
            if let Some(tip_buf) = buffers.detach_tooltip.as_ref() {
                if let Ok(elem) = MemoryRenderBufferRenderElement::from_buffer(
                    &mut self.renderer,
                    tip_phys,
                    tip_buf,
                    Some(ease),
                    None,
                    None,
                    Kind::Unspecified,
                ) {
                    out.push(HostRenderElement::Memory(elem));
                }
            }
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
        if let Some(pill_buf) = pill_buf {
            if let Ok(elem) = MemoryRenderBufferRenderElement::from_buffer(
                &mut self.renderer,
                pill_phys,
                pill_buf,
                Some(1.0),
                None,
                None,
                Kind::Unspecified,
            ) {
                out.push(HostRenderElement::Memory(elem));
            }
        }

        // 4. Underneath: the actual inner Wayland window surfaces & popups.
        let geo = window.geometry();
        let loc = Point::from((-geo.loc.x, -geo.loc.y)).to_physical_precise_round(scale);
        let surfaces = self.window_elements(window, layers, loc, scale);
        out.extend(surfaces.into_iter().map(HostRenderElement::Surface));

        out
    }

    /// Zero-copy GPU presentation: renders the window directly into an exported DMA-BUF.
    pub fn render_window_to_dmabuf(
        &mut self,
        window: &Window,
        layers: &PopupLayers,
        dmabuf: &mut Dmabuf,
        width: i32,
        height: i32,
        scale_f: f64,
        id: u64,
        ai_cursor: Option<AiCursorOverlay>,
        pill_pos: (f64, f64),
        detach_hover_t: f32,
        ui_scale: f64,
    ) -> Result<()> {
        if width <= 0 || height <= 0 {
            bail!("invalid DMA-BUF presentation dimensions: {width}x{height}");
        }
        let scale = Scale::from(scale_f);
        let phys_size = Size::<i32, Physical>::from((width, height));
        let elements = self.build_host_elements(
            window,
            layers,
            scale,
            id,
            ai_cursor,
            pill_pos,
            detach_hover_t,
            ui_scale,
        );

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
        window: &Window,
        layers: &PopupLayers,
        cache: &mut Option<WindowRenderCache>,
        width: i32,
        height: i32,
        scale_f: f64,
        id: u64,
        ai_cursor: Option<AiCursorOverlay>,
        pill_pos: (f64, f64),
        detach_hover_t: f32,
        ui_scale: f64,
    ) -> Result<Vec<u8>> {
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

        let elements = self.build_host_elements(
            window,
            layers,
            scale,
            id,
            ai_cursor,
            pill_pos,
            detach_hover_t,
            ui_scale,
        );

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
