mod handlers;

use std::collections::HashMap;
use std::fs::File;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Instant;

use anyhow::{Context, Result};
use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::allocator::{Buffer as AllocBuffer, Fourcc, Modifier};
use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState, FrameCallbackData};
use smithay_client_toolkit::data_device_manager::data_device::{DataDevice, DataDeviceHandler};
use smithay_client_toolkit::data_device_manager::data_offer::{
    DataOfferHandler, DragOffer, SelectionOffer,
};
use smithay_client_toolkit::data_device_manager::data_source::{CopyPasteSource, DataSourceHandler};
use smithay_client_toolkit::data_device_manager::{DataDeviceManagerState, WritePipe};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::seat::keyboard::{
    KeyEvent, KeyboardHandler, Keymap, Modifiers as SctkModifiers, RawModifiers, RepeatInfo,
};
use smithay_client_toolkit::seat::pointer::{
    CursorIcon, PointerEvent, PointerEventKind, PointerHandler, ThemeSpec, ThemedPointer,
};
use smithay_client_toolkit::seat::{Capability, SeatHandler, SeatState};
use smithay_client_toolkit::shell::xdg::window::{
    Window, WindowConfigure, WindowDecorations, WindowHandler,
};
use smithay_client_toolkit::shell::xdg::XdgShell;
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shm::slot::SlotPool;
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use smithay_client_toolkit::{delegate_registry, registry_handlers};
use tracing::{debug, info, warn};
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::{
    wl_buffer, wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface,
};
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1::{self, ZwpLinuxBufferParamsV1},
    zwp_linux_dmabuf_v1::{self, ZwpLinuxDmabufV1},
};

use crate::daemon::AppData;
use crate::protocol::{
    discover_host_wayland_display, runtime_dir, AttachCloseAction,
};
use crate::render::attach_pill_logical_size;

fn format_attached_title(inner_id: u64, title: &str) -> String {
    if title.is_empty() {
        format!("[wayroom] window {inner_id}")
    } else if title.starts_with("[wayroom] ") {
        title.to_string()
    } else {
        format!("[wayroom] {title}")
    }
}

#[derive(Debug, Clone, Copy)]
pub struct DmabufBufferTag {
    pub inner_id: u64,
    pub generation: u64,
    pub slot_idx: usize,
}

pub struct DmabufSlot {
    pub dmabuf: Dmabuf,
    pub wl_buffer: wl_buffer::WlBuffer,
    pub in_use: bool,
}

pub struct AttachedHostWindow {
    pub inner_id: u64,
    pub window: Window,
    pub pool: SlotPool,
    pub dmabuf_slots: Vec<DmabufSlot>,
    pub dmabuf_size: (i32, i32),
    pub dmabuf_generation: u64,
    pub dmabuf_disabled: bool,
    pub title: String,
    pub app_id: String,
    pub width: i32,
    pub height: i32,
    pub scale: i32,
    pub configured: bool,
    pub frame_pending: bool,
    pub needs_redraw: bool,
    pub on_close: AttachCloseAction,
    pub pointer_inside: bool,
    pub pill_pos: Option<(f64, f64)>,
    pub pill_dragging: Option<(f64, f64)>,
    pub pill_hovered: bool,
    pub detach_hovered: bool,
    pub detach_hover_t: f32,
    pub detach_hover_last_tick: Option<Instant>,
}

impl AttachedHostWindow {
    pub fn effective_pill_pos(&self, ui_scale: f64) -> (f64, f64) {
        let (pw, ph) = attach_pill_logical_size(self.inner_id, ui_scale);
        let max_x = (f64::from(self.width) - pw).max(0.0);
        let max_y = (f64::from(self.height) - ph).max(0.0);
        let (x, y) = self
            .pill_pos
            .unwrap_or((((f64::from(self.width) - pw) * 0.5).max(0.0), 6.0 * ui_scale.clamp(1.0, 1.75)));
        (x.clamp(0.0, max_x), y.clamp(0.0, max_y))
    }

    pub fn hit_test_pill(&self, x: f64, y: f64, ui_scale: f64) -> bool {
        let (pw, ph) = attach_pill_logical_size(self.inner_id, ui_scale);
        let (px, py) = self.effective_pill_pos(ui_scale);
        let s = ui_scale.clamp(1.0, 1.75);
        x >= px + 6.0 * s && x <= px + pw - 6.0 * s && y >= py + 4.0 * s && y <= py + ph - 4.0 * s
    }

    pub fn hit_test_detach_button(&self, x: f64, y: f64, ui_scale: f64) -> bool {
        if !self.hit_test_pill(x, y, ui_scale) {
            return false;
        }
        let (px, _) = self.effective_pill_pos(ui_scale);
        x >= px + crate::render::detach_start(self.inner_id, ui_scale)
    }

    pub fn clear_dmabuf_slots(&mut self) {
        for slot in self.dmabuf_slots.drain(..) {
            slot.wl_buffer.destroy();
        }
        self.dmabuf_size = (0, 0);
        self.dmabuf_generation = self.dmabuf_generation.wrapping_add(1);
    }
}

impl Drop for AttachedHostWindow {
    fn drop(&mut self) {
        self.clear_dmabuf_slots();
    }
}

pub struct HostState {
    pub host_display: String,
    pub conn: Connection,
    pub qh: QueueHandle<AppData>,

    pub registry_state: RegistryState,
    pub seat_state: SeatState,
    pub output_state: OutputState,
    pub compositor_state: CompositorState,
    pub shm: Shm,
    pub dmabuf_manager: Option<ZwpLinuxDmabufV1>,
    pub dmabuf_argb_modifiers: Vec<Modifier>,
    pub xdg_shell: XdgShell,
    pub data_device_manager: Option<DataDeviceManagerState>,
    pub data_device: Option<DataDevice>,

    pub host_seat: Option<wl_seat::WlSeat>,
    pub themed_pointer: Option<ThemedPointer>,
    pub keyboard: Option<wl_keyboard::WlKeyboard>,
    pub focused_attached_id: Option<u64>,
    pub cursor_surface: wl_surface::WlSurface,
    pub latest_serial: u32,

    pub attached: HashMap<u64, AttachedHostWindow>,

    pub current_host_offer: Option<SelectionOffer>,
    pub active_copy_source: Option<CopyPasteSource>,
    pub inner_clipboard_tx: calloop::channel::Sender<(String, OwnedFd)>,
}

impl HostState {
    pub fn connect(
        inner_clipboard_tx: calloop::channel::Sender<(String, OwnedFd)>,
    ) -> Result<(Self, EventQueue<AppData>)> {
        let host_display = discover_host_wayland_display()
            .context("no host Wayland display socket found in XDG_RUNTIME_DIR")?;
        let socket_path = if std::path::Path::new(&host_display).is_absolute() {
            PathBuf::from(&host_display)
        } else {
            runtime_dir().join(&host_display)
        };
        let stream = UnixStream::connect(&socket_path)
            .with_context(|| format!("failed connecting to host Wayland display {}", socket_path.display()))?;
        let conn = Connection::from_socket(stream)
            .context("failed wrapping host Wayland UnixSocket as Connection")?;

        let (globals, event_queue) =
            registry_queue_init::<AppData>(&conn).context("host Wayland registry init failed")?;
        let qh = event_queue.handle();

        let registry_state = RegistryState::new(&globals);
        let seat_state = SeatState::new(&globals, &qh);
        let output_state = OutputState::new(&globals, &qh);
        let compositor_state = CompositorState::bind(&globals, &qh)
            .context("host compositor missing wl_compositor")?;
        let shm = Shm::bind(&globals, &qh).context("host compositor missing wl_shm")?;
        let xdg_shell = XdgShell::bind(&globals, &qh)
            .context("host compositor missing xdg_wm_base")?;
        let data_device_manager = DataDeviceManagerState::bind(&globals, &qh).ok();

        // Bind v3 specifically so the host emits `modifier` events during initial roundtrip.
        let dmabuf_manager = globals
            .bind::<ZwpLinuxDmabufV1, _, _>(&qh, 3..=3, ())
            .or_else(|_| globals.bind::<ZwpLinuxDmabufV1, _, _>(&qh, 2..=2, ()))
            .ok();

        let cursor_surface = compositor_state.create_surface(&qh);

        let mut host = Self {
            host_display,
            conn: conn.clone(),
            qh: qh.clone(),
            registry_state,
            seat_state,
            output_state,
            compositor_state,
            shm,
            dmabuf_manager,
            dmabuf_argb_modifiers: Vec::new(),
            xdg_shell,
            data_device_manager,
            data_device: None,
            host_seat: None,
            themed_pointer: None,
            keyboard: None,
            focused_attached_id: None,
            cursor_surface,
            latest_serial: 1,
            attached: HashMap::new(),
            current_host_offer: None,
            active_copy_source: None,
            inner_clipboard_tx,
        };

        host.bind_initial_seat();
        let _ = event_queue.flush();
        Ok((host, event_queue))
    }

    pub fn perform_initial_roundtrip(
        event_queue: &mut EventQueue<AppData>,
        app: &mut AppData,
    ) -> Result<()> {
        event_queue
            .roundtrip(app)
            .context("host Wayland initial roundtrip 1 failed")?;
        if let Some(host) = app.host.as_mut() {
            host.select_preferred_seat();
        }
        event_queue
            .roundtrip(app)
            .context("host Wayland initial roundtrip 2 failed")?;
        Ok(())
    }

    fn bind_initial_seat(&mut self) {
        if self.host_seat.is_none() {
            if let Some(seat) = self.seat_state.seats().next() {
                if let Some(ddm) = &self.data_device_manager {
                    self.data_device = Some(ddm.get_data_device(&self.qh, &seat));
                }
                self.host_seat = Some(seat);
            }
        }
    }

    fn select_preferred_seat(&mut self) {
        let Ok(wanted) = std::env::var("WAYROOM_HOST_SEAT") else {
            return;
        };
        if wanted.is_empty() {
            return;
        }
        let matched = self.seat_state.seats().find(|s| {
            self.seat_state
                .info(s)
                .and_then(|i| i.name)
                .is_some_and(|n| n == wanted)
        });
        if let Some(seat) = matched {
            if self.host_seat.as_ref() != Some(&seat) {
                if let Some(ddm) = &self.data_device_manager {
                    self.data_device = Some(ddm.get_data_device(&self.qh, &seat));
                }
                self.host_seat = Some(seat);
            }
        }
    }

    pub fn flush(&self) {
        let _ = self.conn.flush();
    }

    pub fn window_id_for_wl_surface(&self, surface: &wl_surface::WlSurface) -> Option<u64> {
        self.attached
            .values()
            .find(|w| w.window.wl_surface() == surface)
            .map(|w| w.inner_id)
    }

    pub fn window_id_for_window(&self, window: &Window) -> Option<u64> {
        self.attached
            .values()
            .find(|w| &w.window == window)
            .map(|w| w.inner_id)
    }

    pub fn attach_window(
        &mut self,
        inner_id: u64,
        title: String,
        app_id: String,
        width: i32,
        height: i32,
        on_close: AttachCloseAction,
        parent_inner_id: Option<u64>,
        min_size: Option<(u32, u32)>,
        max_size: Option<(u32, u32)>,
    ) -> Result<()> {
        if self.attached.contains_key(&inner_id) {
            return Ok(());
        }

        let w = width.max(100);
        let h = height.max(100);
        let surface = self.compositor_state.create_surface(&self.qh);
        let window = self
            .xdg_shell
            .create_window(surface, WindowDecorations::RequestServer, &self.qh);
        let initial_title = format_attached_title(inner_id, &title);
        window.set_title(initial_title.clone());
        if !app_id.is_empty() {
            window.set_app_id(app_id.clone());
        }
        if let Some(parent_id) = parent_inner_id {
            if let Some(parent) = self.attached.get(&parent_id) {
                window
                    .xdg_toplevel()
                    .set_parent(Some(parent.window.xdg_toplevel()));
            }
        }
        if let Some(min_sz) = min_size {
            window.set_min_size(Some(min_sz));
        }
        if let Some(max_sz) = max_size {
            window.set_max_size(Some(max_sz));
        }
        window.commit();

        let pool = SlotPool::new((w * h * 4).max(4096) as usize, &self.shm)
            .context("failed creating host SlotPool for attached window")?;

        self.attached.insert(
            inner_id,
            AttachedHostWindow {
                inner_id,
                window,
                pool,
                dmabuf_slots: Vec::new(),
                dmabuf_size: (0, 0),
                dmabuf_generation: 0,
                dmabuf_disabled: false,
                title: initial_title,
                app_id,
                width: w,
                height: h,
                scale: 1,
                configured: false,
                frame_pending: false,
                needs_redraw: true,
                on_close,
                pointer_inside: false,
                pill_pos: None,
                pill_dragging: None,
                pill_hovered: false,
                detach_hovered: false,
                detach_hover_t: 0.0,
                detach_hover_last_tick: None,
            },
        );
        self.flush();
        Ok(())
    }

    pub fn sync_window_metadata(
        &mut self,
        inner_id: u64,
        title: &str,
        app_id: &str,
        min_size: Option<(u32, u32)>,
        max_size: Option<(u32, u32)>,
    ) {
        let Some(att) = self.attached.get_mut(&inner_id) else {
            return;
        };
        if !title.is_empty() {
            let formatted = format_attached_title(inner_id, title);
            if att.title != formatted {
                att.title = formatted.clone();
                att.window.set_title(formatted);
            }
        }
        if !app_id.is_empty() && att.app_id != app_id {
            att.app_id = app_id.to_string();
            att.window.set_app_id(app_id);
        }
        if min_size.is_some() {
            att.window.set_min_size(min_size);
        }
        if max_size.is_some() {
            att.window.set_max_size(max_size);
        }
    }

    pub fn detach_window(&mut self, inner_id: u64) -> Result<bool> {
        let removed = self.attached.remove(&inner_id);
        self.flush();
        Ok(removed.is_some())
    }

    pub fn mark_attached_dirty(&mut self, inner_id: u64) {
        if let Some(att) = self.attached.get_mut(&inner_id) {
            att.needs_redraw = true;
        }
    }

    pub fn sync_cursor(&mut self, icon: CursorIcon) {
        if let Some(tp) = &self.themed_pointer {
            let _ = tp.set_cursor(&self.conn, icon);
            self.flush();
        }
    }

    pub fn adaptive_ui_scale(&self) -> f64 {
        let max_h = self
            .output_state
            .outputs()
            .filter_map(|wl_out| self.output_state.info(&wl_out))
            .map(|info| {
                let scale = info.scale_factor.max(1);
                let ph = info
                    .modes
                    .iter()
                    .find(|m| m.current)
                    .or_else(|| info.modes.first())
                    .map(|m| m.dimensions.1)
                    .unwrap_or(1080);
                info.logical_size.map(|(_, h)| h).unwrap_or(ph / scale)
            })
            .max()
            .unwrap_or(1080);
        (f64::from(max_h) / 1080.0).clamp(1.0, 1.75)
    }

    /// Returns `(physical_width, physical_height, refresh_mhz)` of the largest active host monitor.
    pub fn primary_output_mode(&self) -> Option<(i32, i32, i32)> {
        let mut best: Option<(i32, i32, i32)> = None;
        for wl_out in self.output_state.outputs() {
            let Some(info) = self.output_state.info(&wl_out) else {
                continue;
            };
            let Some(mode) = info
                .modes
                .iter()
                .find(|m| m.current)
                .or_else(|| info.modes.first())
            else {
                continue;
            };
            let (pw, ph) = mode.dimensions;
            let hz = mode.refresh_rate;
            if pw <= 0 || ph <= 0 {
                continue;
            }
            let area = i64::from(pw) * i64::from(ph);
            let best_area = best.map(|(bw, bh, _)| i64::from(bw) * i64::from(bh)).unwrap_or(0);
            if area > best_area {
                best = Some((pw, ph, hz));
            }
        }
        best
    }

    pub fn set_attached_fullscreen(&mut self, id: u64, fullscreen: bool) {
        if let Some(att) = self.attached.get(&id) {
            if fullscreen {
                att.window.set_fullscreen(None);
            } else {
                att.window.unset_fullscreen();
            }
            self.flush();
        }
    }


    pub fn has_attached_overlay_animation(&self) -> bool {
        self.attached.values().any(|att| {
            let target = if att.detach_hovered { 1.0f32 } else { 0.0f32 };
            (att.detach_hover_t - target).abs() > 0.005
        })
    }

    pub fn needs_fast_tick(&self) -> bool {
        self.has_attached_overlay_animation()
    }

    pub fn tick_attached_overlays(&mut self) {
        // Smoothly animate attached pill Detach hover popover using real elapsed `dt` (~135ms)
        // so it runs natively at 60Hz / 120Hz / 144Hz / 240Hz without speed drift.
        let now = Instant::now();
        for att in self.attached.values_mut() {
            let target = if att.detach_hovered { 1.0f32 } else { 0.0f32 };
            let diff = target - att.detach_hover_t;
            if diff.abs() > 0.005 {
                let dt = att
                    .detach_hover_last_tick
                    .map(|prev| now.duration_since(prev).as_secs_f32().clamp(0.001, 0.05))
                    .unwrap_or(0.008);
                att.detach_hover_last_tick = Some(now);
                let step = dt / 0.135;
                att.detach_hover_t = if diff > 0.0 {
                    (att.detach_hover_t + step).min(1.0)
                } else {
                    (att.detach_hover_t - step).max(0.0)
                };
                att.needs_redraw = true;
            } else {
                att.detach_hover_last_tick = None;
                if (att.detach_hover_t - target).abs() > f32::EPSILON {
                    att.detach_hover_t = target;
                    att.needs_redraw = true;
                }
            }
        }
    }

    pub fn set_clipboard_from_inner(&mut self, mime_types: Vec<String>) {
        // Only publish selection to host when an attached host window holds focus with a valid serial;
        // otherwise host compositors silently ignore set_selection and never emit `cancelled`.
        if self.focused_attached_id.is_none() {
            return;
        }
        if let (Some(ddm), Some(dd)) = (&self.data_device_manager, &self.data_device) {
            let source = ddm.create_copy_paste_source(&self.qh, mime_types);
            source.set_selection(dd, self.latest_serial);
            self.active_copy_source = Some(source);
            self.flush();
        }
    }

    pub fn receive_host_clipboard(&self, mime: String, write_fd: OwnedFd) {
        let Some(offer) = &self.current_host_offer else {
            return;
        };
        match offer.receive(mime) {
            Ok(mut read_pipe) => {
                std::thread::spawn(move || {
                    let mut dst = File::from(write_fd);
                    let _ = std::io::copy(&mut read_pipe, &mut dst);
                });
            }
            Err(err) => {
                debug!("host clipboard receive failed: {err}");
            }
        }
        self.flush();
    }
}

impl AppData {
    fn try_redraw_attached_dmabuf(
        &mut self,
        id: u64,
        phys_w: i32,
        phys_h: i32,
        scale: i32,
    ) -> Option<bool> {
        let has_dmabuf = self.compositor.ensure_gpu().is_ok_and(|g| g.has_dmabuf_export());
        let (dmabuf_mgr, host_mods, need_realloc, dmabuf_disabled) = {
            let host = self.host.as_ref()?;
            let att = host.attached.get(&id)?;
            if att.dmabuf_disabled || !has_dmabuf {
                return None;
            }
            let mgr = host.dmabuf_manager.as_ref()?.clone();
            let need_realloc =
                att.dmabuf_slots.is_empty() || att.dmabuf_size != (phys_w, phys_h);
            (
                mgr,
                host.dmabuf_argb_modifiers.clone(),
                need_realloc,
                att.dmabuf_disabled,
            )
        };
        if dmabuf_disabled {
            return None;
        }

        if need_realloc {
            let generation = {
                let host = self.host.as_mut()?;
                let att = host.attached.get_mut(&id)?;
                att.clear_dmabuf_slots();
                att.dmabuf_generation
            };

            let mut new_slots: Vec<DmabufSlot> = Vec::with_capacity(2);
            for slot_idx in 0..2 {
                let dmabuf = match self.compositor.ensure_gpu().and_then(|g| {
                    g.allocate_dmabuf(
                        phys_w as u32,
                        phys_h as u32,
                        Fourcc::Argb8888,
                        &host_mods,
                    )
                }) {
                    Ok(db) => db,
                    Err(err) => {
                        warn!(id, "DMA-BUF allocation failed, falling back to SHM: {err:#}");
                        for s in new_slots {
                            s.wl_buffer.destroy();
                        }
                        if let Some(att) = self.host.as_mut().and_then(|h| h.attached.get_mut(&id)) {
                            att.dmabuf_disabled = true;
                        }
                        return None;
                    }
                };

                let qh = self.host.as_ref()?.qh.clone();
                let params = dmabuf_mgr.create_params(&qh, ());
                let modifier: u64 = dmabuf.format().modifier.into();
                let mod_hi = (modifier >> 32) as u32;
                let mod_lo = (modifier & 0xffff_ffff) as u32;
                for (plane_idx, ((fd, offset), stride)) in dmabuf
                    .handles()
                    .zip(dmabuf.offsets())
                    .zip(dmabuf.strides())
                    .enumerate()
                {
                    params.add(fd, plane_idx as u32, offset, stride, mod_hi, mod_lo);
                }
                let wl_buffer = params.create_immed(
                    phys_w,
                    phys_h,
                    Fourcc::Argb8888 as u32,
                    zwp_linux_buffer_params_v1::Flags::empty(),
                    &qh,
                    DmabufBufferTag {
                        inner_id: id,
                        generation,
                        slot_idx,
                    },
                );
                params.destroy();
                new_slots.push(DmabufSlot {
                    dmabuf,
                    wl_buffer,
                    in_use: false,
                });
            }

            if let Some(att) = self.host.as_mut().and_then(|h| h.attached.get_mut(&id)) {
                att.dmabuf_slots = new_slots;
                att.dmabuf_size = (phys_w, phys_h);
                info!(
                    id,
                    width = phys_w,
                    height = phys_h,
                    "using zero-copy GPU DMA-BUF presentation for attached window"
                );
            }
        }

        let free_idx = {
            let host = self.host.as_ref()?;
            let att = host.attached.get(&id)?;
            att.dmabuf_slots.iter().position(|s| !s.in_use)
        };
        let Some(slot_idx) = free_idx else {
            // Both DMA-BUF slots are currently scanned out by host; wait for wl_buffer::release.
            return Some(false);
        };

        let (mut dmabuf, pill_pos, detach_hover_t, ui_scale) = {
            let host = self.host.as_ref()?;
            let ui_scale = host.adaptive_ui_scale();
            let att = host.attached.get(&id)?;
            (
                att.dmabuf_slots.get(slot_idx)?.dmabuf.clone(),
                att.effective_pill_pos(ui_scale),
                att.detach_hover_t,
                ui_scale,
            )
        };

        if let Err(err) = self.compositor.render_attached_window_dmabuf(
            id,
            &mut dmabuf,
            phys_w,
            phys_h,
            pill_pos,
            detach_hover_t,
            ui_scale,
        )
        {
            warn!(
                id,
                "DMA-BUF GPU render failed, falling back to SHM: {err:#}"
            );
            if let Some(att) = self.host.as_mut().and_then(|h| h.attached.get_mut(&id)) {
                att.clear_dmabuf_slots();
                att.dmabuf_disabled = true;
            }
            return None;
        }

        let host = self.host.as_mut()?;
        let att = host.attached.get_mut(&id)?;
        let slot = att.dmabuf_slots.get_mut(slot_idx)?;
        let wl_surf = att.window.wl_surface();
        wl_surf.set_buffer_scale(scale);
        wl_surf.attach(Some(&slot.wl_buffer), 0, 0);
        wl_surf.damage_buffer(0, 0, phys_w, phys_h);
        wl_surf.frame(&host.qh, FrameCallbackData(wl_surf.clone()));
        att.window.commit();
        slot.in_use = true;
        att.frame_pending = true;
        att.needs_redraw = false;
        self.compositor.send_window_frame(id);
        Some(true)
    }

    pub fn redraw_attached_windows(&mut self) {
        let Some(host) = self.host.as_mut() else {
            return;
        };
        let ids: Vec<u64> = host
            .attached
            .iter()
            .filter(|(_, w)| w.configured && !w.frame_pending && w.needs_redraw)
            .map(|(id, _)| *id)
            .collect();

        for id in ids {
            // An X11 dialog can resize itself after mapping, e.g. when
            // expanding a conflict dialog. Present its latest committed extent.
            if let Some(win) = self.compositor.find_window(id) {
                if win.window.x11_surface().is_some_and(|x| {
                    x.window_type() == Some(smithay::xwayland::xwm::WmWindowType::Dialog)
                }) {
                    let size = win.window.geometry().size;
                    if let Some(att) = self.host.as_mut().and_then(|h| h.attached.get_mut(&id)) {
                        if size.w > 0 && size.h > 0 {
                            att.width = size.w;
                            att.height = size.h;
                        }
                    }
                }
            }
            let (width, height, scale) = {
                let Some(att) = self.host.as_ref().and_then(|h| h.attached.get(&id)) else {
                    continue;
                };
                (att.width.max(1), att.height.max(1), att.scale.max(1))
            };
            let phys_w = (width * scale).max(1);
            let phys_h = (height * scale).max(1);

            if self
                .try_redraw_attached_dmabuf(id, phys_w, phys_h, scale)
                .is_some()
            {
                continue;
            }

            let (pill_pos, detach_hover_t, ui_scale) = self
                .host
                .as_ref()
                .map(|h| {
                    let s = h.adaptive_ui_scale();
                    let (p, dh) = h
                        .attached
                        .get(&id)
                        .map(|att| (att.effective_pill_pos(s), att.detach_hover_t))
                        .unwrap_or(((0.0, 6.0), 0.0));
                    (p, dh, s)
                })
                .unwrap_or(((0.0, 6.0), 0.0, 1.0));
            let pixels = match self.compositor.render_attached_window_xrgb8(
                id,
                phys_w,
                phys_h,
                pill_pos,
                detach_hover_t,
                ui_scale,
            ) {
                Ok(px) => px,
                Err(err) => {
                    debug!("failed rendering attached window {id}: {err}");
                    continue;
                }
            };

            let Some(host) = self.host.as_mut() else {
                continue;
            };
            let Some(att) = host.attached.get_mut(&id) else {
                continue;
            };

            let stride = phys_w * 4;
            let needed = (phys_h as usize) * (stride as usize);
            if needed == 0 || pixels.len() < needed {
                continue;
            }
            if let Ok((buffer, canvas)) =
                att.pool
                    .create_buffer(phys_w, phys_h, stride, wl_shm::Format::Argb8888)
            {
                canvas[..needed].copy_from_slice(&pixels[..needed]);
                let wl_surf = att.window.wl_surface();
                wl_surf.set_buffer_scale(scale);
                let _ = buffer.attach_to(wl_surf);
                wl_surf.damage_buffer(0, 0, phys_w, phys_h);
                wl_surf.frame(&host.qh, FrameCallbackData(wl_surf.clone()));
                att.window.commit();
                att.frame_pending = true;
                att.needs_redraw = false;
                // Keep buffer alive until compositor releases it.
                let _ = buffer;
                self.compositor.send_window_frame(id);
            }
        }
        if let Some(host) = &self.host {
            host.flush();
        }
    }
}
