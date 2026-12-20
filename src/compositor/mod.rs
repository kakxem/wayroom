pub mod a11y;
mod handlers;
pub(crate) mod xwayland;

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::time::Instant;

use anyhow::{bail, Context, Result};
use calloop::{Interest, LoopHandle};
use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::input::{
    Axis, AxisSource, InputTime, ButtonState, KeyState as BackendKeyState, Keycode,
};
use smithay::desktop::space::SpaceElement;
use smithay::desktop::utils::{send_frames_surface_tree, with_surfaces_surface_tree};
use smithay::desktop::{
    find_popup_root_surface, get_popup_toplevel_coords, PopupKeyboardGrab, PopupKind, PopupManager,
    PopupPointerGrab, PopupUngrabStrategy, Window, WindowSurfaceType,
};
use smithay::input::dnd::{self, DnDGrab, DndGrabHandler};
use smithay::input::keyboard::{xkb, FilterResult, Layout};
use smithay::input::pointer::{
    AxisFrame, ButtonEvent, CursorIcon, CursorImageStatus, Focus, MotionEvent,
};
use smithay::input::{Seat, SeatHandler, SeatState};
use smithay::output::{Mode, Output, PhysicalProperties, Subpixel};
use smithay::reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::reexports::wayland_server::backend::{
    ClientData, ClientId, DisconnectReason, ObjectId,
};
use smithay::reexports::wayland_server::protocol::wl_buffer;
use smithay::reexports::wayland_server::protocol::wl_output::WlOutput;
use smithay::reexports::wayland_server::protocol::wl_seat::WlSeat;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{Client, DisplayHandle, Resource};
use smithay::utils::{Logical, Point, Rectangle, Serial, Size, Transform, SERIAL_COUNTER};
use smithay::wayland::buffer::BufferHandler;
use smithay::wayland::compositor::{
    add_blocker, add_pre_commit_hook, remove_pre_commit_hook, send_surface_state, with_states,
    BufferAssignment, CompositorClientState, CompositorHandler, CompositorState, HookId,
    SurfaceAttributes,
};
use smithay::wayland::cursor_shape::CursorShapeManagerState;
use smithay::wayland::dmabuf::{
    get_dmabuf, DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier,
};
use smithay::wayland::fractional_scale::{
    with_fractional_scale, FractionalScaleHandler, FractionalScaleManagerState,
};
use smithay::wayland::output::{OutputHandler, OutputManagerState};
use smithay::wayland::seat::WaylandFocus;
use smithay::wayland::selection::data_device::{
    set_data_device_focus, set_data_device_selection, DataDeviceHandler, DataDeviceState,
    WaylandDndGrabHandler,
};
use smithay::wayland::selection::primary_selection::{
    set_primary_focus, PrimarySelectionHandler, PrimarySelectionState,
};
use smithay::wayland::selection::{SelectionHandler, SelectionSource, SelectionTarget};
use smithay::wayland::shell::xdg::decoration::{XdgDecorationHandler, XdgDecorationState};
use smithay::wayland::shell::xdg::{
    PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
    XdgToplevelSurfaceData,
};
use smithay::wayland::shm::{ShmHandler, ShmState};
use smithay::wayland::single_pixel_buffer::SinglePixelBufferState;
use smithay::wayland::socket::ListeningSocketSource;
use smithay::input::tablet::TabletSeatHandler;
use smithay::wayland::viewporter::ViewporterState;
use smithay::wayland::xdg_activation::{
    XdgActivationHandler, XdgActivationState, XdgActivationToken, XdgActivationTokenData,
};
use tracing::{debug, trace, warn};

use crate::daemon::AppData;
use crate::protocol::{CaptureSize, KeyState, Modifiers, WindowInfo, WindowInputEvent};
use crate::render::{AiCursorOverlay, GpuContext, HostScene, HostView, RenderedCapture, WindowRenderCache};

#[derive(Default)]
pub struct InnerClientData {
    disconnected: std::sync::atomic::AtomicBool,
    pub compositor_state: CompositorClientState,
}

impl ClientData for InnerClientData {
    fn initialized(&self, _client_id: ClientId) {}
    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {
        self.disconnected.store(true, std::sync::atomic::Ordering::Release);
    }
}

#[derive(Clone)]
pub enum ClipboardSource {
    Host(calloop::channel::Sender<(String, OwnedFd)>),
    X11,
}

pub struct InnerWindow {
    pub id: u64,
    pub window: Window,
    x11_pid: Option<u32>,
    x11_popups: Vec<smithay::xwayland::X11Surface>,
    surface: WlSurface,
    pub logical_size: Size<i32, Logical>,
    pub pre_fullscreen_size: Option<Size<i32, Logical>>,
    pub scale: f64,
    pub dirty: bool,
    pub needs_frame_callback: bool,
    pub attached: bool,
    pub pending_auto_attach: Option<Option<u64>>,
    pub commit_seq: u64,
    pub render_cache: Option<WindowRenderCache>,
    pub ai_cursor_from: Option<(f64, f64)>,
    held: Vec<HeldInputs>,
    pub cursor_entered: Option<Instant>,
    pub cursor_exited: Option<Instant>,
    // Single-window capture tracks the last pointer and action independently.
    cursor_seat: usize,
    action_seat: usize,
    pub ai_cursor_pos: Option<(f64, f64)>,
    pub ai_cursor_moved_at: Option<Instant>,
    pub ai_cursor_last_active: Option<Instant>,
    pub ai_cursor_last_click: Option<Instant>,
    pub ai_cursor_visible_last_tick: bool,
    pub action_label: Option<(Instant, String)>,
}

#[derive(Default)]
struct HeldInputs {
    button: Option<crate::protocol::PointerButton>,
    keys: Vec<u32>,
    touched: Option<Instant>,
}

const HANDOFF: f64 = 0.20;
const ENTRY: f64 = 0.25;

pub(crate) fn glide_seconds(distance: f64) -> f64 {
    (0.08 + distance * 0.00042).min(0.35)
}

impl InnerWindow {
    pub fn recent_action(&self) -> Option<&str> {
        if let Some(button) = self.held[self.action_seat].button {
            if self.action_label.as_ref().is_some_and(|(_, label)| label == "Drag") {
                return Some("Drag");
            }
            return Some(match button {
                crate::protocol::PointerButton::Left => "Left held",
                crate::protocol::PointerButton::Right => "Right held",
                crate::protocol::PointerButton::Middle => "Middle held",
                _ => "Button held",
            });
        }
        self.action_label.as_ref().filter(|(at, _)| Instant::now().checked_duration_since(*at).is_some_and(|age| age.as_millis() < 950)).map(|(_, label)| label.as_str())
    }

    pub fn ai_cursor_overlay(&self) -> Option<AiCursorOverlay> {
        let (tx, ty) = self.ai_cursor_pos?;
        let active_at = self.ai_cursor_last_active?;
        let elapsed = active_at.elapsed().as_secs_f32();
        const ACTIVE_SECS: f32 = 1.8;
        const SETTLE_END: f32 = 2.3;
        const PARKED_ALPHA: f32 = 0.58;
        let active = elapsed < ACTIVE_SECS;
        let alpha = if elapsed <= ACTIVE_SECS {
            1.0
        } else if elapsed < SETTLE_END {
            let t = ((elapsed - ACTIVE_SECS) / (SETTLE_END - ACTIVE_SECS)).clamp(0.0, 1.0);
            let ease = 1.0 - (1.0 - t).powi(2);
            1.0 - (1.0 - PARKED_ALPHA) * ease
        } else {
            PARKED_ALPHA
        };
        let (x, y) = if let (Some((fx, fy)), Some(moved_at)) =
            (self.ai_cursor_from, self.ai_cursor_moved_at)
        {
            let duration = glide_seconds((tx - fx).hypot(ty - fy));
            let raw_t = (moved_at.elapsed().as_secs_f64() / duration).clamp(0.0, 1.0);
            let ease = raw_t * raw_t * (3. - 2. * raw_t);
            (fx + (tx - fx) * ease, fy + (ty - fy) * ease)
        } else {
            (tx, ty)
        };
        let visibility = if let Some(at) = self.cursor_exited {
            1. - at.elapsed().as_secs_f64() / HANDOFF
        } else {
            self.cursor_entered.map_or(1., |at| at.elapsed().as_secs_f64() / ENTRY)
        }.clamp(0., 1.);
        if visibility == 0. && self.cursor_exited.is_some() { return None; }
        let clicking = self
            .ai_cursor_last_click
            .is_some_and(|t| Instant::now().checked_duration_since(t).is_some_and(|d| d.as_secs_f32() < 0.35));
        Some(AiCursorOverlay {
            x,
            y,
            alpha: if visibility == 0. { 0. } else { alpha },
            size: (36. * visibility).round().max(1.) as i32,
            active,
            clicking,
        })
    }

    pub fn cursor_arrival(&self) -> Instant {
        let mut end = Instant::now();
        if let Some(at) = self.cursor_entered {
            end = end.max(at + std::time::Duration::from_secs_f64(ENTRY));
        }
        if let (Some((x, y)), Some((fx, fy)), Some(at)) =
            (self.ai_cursor_pos, self.ai_cursor_from, self.ai_cursor_moved_at)
        {
            let duration = glide_seconds((x - fx).hypot(y - fy));
            end = end.max(at + std::time::Duration::from_secs_f64(duration));
        }
        end
    }

    /// Returns `true` only while the AI cursor is actively gliding, clicking, or transitioning
    /// from its glowing active state to its settled parked state (~2.35s total). Once parked,
    /// returns `false` so the daemon drops back to 0.0% idle CPU while keeping the cursor visible.
    pub fn ai_cursor_is_animating(&self) -> bool {
        if self.ai_cursor_pos.is_none() {
            return false;
        }
        if let Some(at) = self.cursor_exited {
            return at.elapsed().as_secs_f64() < HANDOFF;
        }
        self.cursor_arrival() > Instant::now()
            || self
                .ai_cursor_last_click
                .is_some_and(|t| t.elapsed().as_secs_f32() < 0.38)
            || self
                .ai_cursor_last_active
                .is_some_and(|t| t.elapsed().as_secs_f32() < 2.35)
    }

    pub fn wl_surface(&self) -> &WlSurface {
        &self.surface
    }

    pub fn action_alpha(&self) -> f32 {
        if self.held[self.action_seat].button.is_some() { return 1.; }
        self.action_label.as_ref().map_or(0., |(at, _)| {
            ((0.8 - at.elapsed().as_secs_f32()) / 0.18).clamp(0., 1.)
        })
    }

    fn info(&self, focused: bool, dh: &DisplayHandle) -> WindowInfo {
        let (title, app_id, pid) = if let Some(x) = self.window.x11_surface() {
            (
                x.title(),
                x.class(),
                self.x11_pid.and_then(|p| i32::try_from(p).ok()),
            )
        } else {
            let (title, app_id) = with_states(self.wl_surface(), |states| {
                let guard = states
                    .data_map
                    .get::<XdgToplevelSurfaceData>()
                    .expect("xdg_toplevel missing role data")
                    .lock()
                    .unwrap();
                (
                    guard.title.clone().unwrap_or_default(),
                    guard.app_id.clone().unwrap_or_default(),
                )
            });
            let pid = dh
                .get_client(self.wl_surface().id())
                .ok()
                .and_then(|c| c.get_credentials(dh).ok())
                .map(|cred| cred.pid);
            (title, app_id, pid)
        };
        let geo = self.window.geometry();
        let width = if geo.size.w > 0 {
            geo.size.w
        } else {
            self.logical_size.w
        };
        let height = if geo.size.h > 0 {
            geo.size.h
        } else {
            self.logical_size.h
        };
        let mut popups: Vec<[i32; 4]> = PopupManager::popups_for_surface(self.wl_surface())
            .filter_map(|(popup, loc)| {
                let pgeo = popup.geometry();
                if pgeo.size.w > 0 && pgeo.size.h > 0 {
                    Some([loc.x, loc.y, pgeo.size.w, pgeo.size.h])
                } else {
                    None
                }
            })
            .collect();
        popups.extend(self.popup_layers().into_iter().map(|(popup, loc)| {
            let popup_geo = popup.geometry();
            let pos = loc + popup_geo.loc - geo.loc;
            [pos.x, pos.y, popup_geo.size.w, popup_geo.size.h]
        }));
        let popup_count = popups.len();
        WindowInfo {
            seats: vec![],
            pointer: self.ai_cursor_pos.filter(|_| self.cursor_exited.is_none()),
            cursor_exiting: self.cursor_exited.is_some_and(|at| at.elapsed().as_secs_f64() < HANDOFF),
            overlay_active: self.ai_cursor_is_animating() || self.recent_action().is_some(),
            id: self.id,
            title,
            app_id,
            pid,
            width,
            height,
            attached: self.attached,
            focused,
            popup_count,
            popups,
            commit_seq: self.commit_seq,
        }
    }
}

mod seats;
use seats::InputSeat;

pub struct WayroomState {
    pub display_handle: DisplayHandle,
    pub loop_handle: LoopHandle<'static, AppData>,
    pub start_time: Instant,
    pub instance: crate::protocol::DaemonInstance,
    pub(crate) recording: crate::record::InputLog,
    pub socket_name: String,
    pub gpu: Option<GpuContext>,
    pub clients: Vec<std::sync::Weak<InnerClientData>>,
    gpu_idle_since: Option<Instant>,
    x11_shell: smithay::wayland::xwayland_shell::XWaylandShellState,
    xwm: Option<smithay::xwayland::X11Wm>,
    xwayland: Option<xwayland::XWaylandState>,

    pub compositor_state: CompositorState,
    pub xdg_shell_state: XdgShellState,
    pub popups: PopupManager,
    pub shm_state: ShmState,
    pub dmabuf_state: DmabufState,
    #[allow(dead_code)]
    pub output_manager_state: OutputManagerState,
    pub output: Output,
    pub seat_state: SeatState<Self>,
    pub seat: Seat<Self>,
    seats: Vec<InputSeat>,
    pub data_device_state: DataDeviceState,
    pub primary_selection_state: PrimarySelectionState,
    #[allow(dead_code)]
    pub viewporter_state: ViewporterState,
    #[allow(dead_code)]
    pub fractional_scale_state: FractionalScaleManagerState,
    #[allow(dead_code)]
    pub xdg_decoration_state: XdgDecorationState,
    pub xdg_activation_state: XdgActivationState,
    #[allow(dead_code)]
    pub cursor_shape_state: CursorShapeManagerState,
    #[allow(dead_code)]
    pub single_pixel_buffer_state: SinglePixelBufferState,

    next_window_id: u64,
    pub windows: Vec<InnerWindow>,
    // First window of each live launcher group, with its optional requested size.
    pub pending_headless_spawns: HashMap<u32, Option<Size<i32, Logical>>>,
    pub dmabuf_hooks: HashMap<ObjectId, HookId>,
    pub current_cursor: CursorIcon,
    pub cursor_dirty: bool,
    // Window, inner seat serial and host seat serial for a physical left press.
    host_press: Option<(u64, Serial, u32)>,
    pub pending_move: Option<(u64, u32)>,
    pub closed_attached_windows: Vec<u64>,
    pub dirty_attached_windows: Vec<u64>,
    pub auto_attach_windows: Vec<(u64, Option<u64>)>,
    pub fullscreen_changed: Vec<(u64, bool)>,
    pub clipboard_updated_mimes: Option<Vec<String>>,
    pub setting_host_selection: bool,
    pub host_held_keys: Vec<u32>,
}

impl WayroomState {
    pub fn new(
        dh: DisplayHandle,
        loop_handle: LoopHandle<'static, AppData>,
    ) -> Result<(Self, ListeningSocketSource)> {
        let start_time = Instant::now();
        let socket_name = format!("wayroom-{}", std::process::id());
        let socket = ListeningSocketSource::with_name(&socket_name)
            .with_context(|| format!("failed binding inner Wayland socket {socket_name}"))?;

        let compositor_state = CompositorState::new::<Self>(&dh);
        let xdg_shell_state = XdgShellState::new::<Self>(&dh);
        let shm_state = ShmState::new::<Self>(
            &dh,
            vec![
                smithay::reexports::wayland_server::protocol::wl_shm::Format::Xbgr8888,
                smithay::reexports::wayland_server::protocol::wl_shm::Format::Abgr8888,
            ],
        );
        let dmabuf_state = DmabufState::new();

        let output_manager_state = OutputManagerState::new_with_xdg_output::<Self>(&dh);
        let output = Output::new(
            "wayroom-1".to_string(),
            PhysicalProperties {
                size: (510, 290).into(),
                subpixel: Subpixel::Unknown,
                make: "wayroom".to_string(),
                model: "virtual".to_string(),
                serial_number: "1".to_string(),
            },
        );
        let mode = Mode {
            size: (1920, 1080).into(),
            refresh: 60_000,
        };
        output.change_current_state(
            Some(mode),
            Some(Transform::Normal),
            None,
            Some((0, 0).into()),
        );
        output.set_preferred(mode);
        let _output_global = output.create_global::<Self>(&dh);

        let mut seat_state = SeatState::new();
        let mut seat = seat_state.new_wl_seat(&dh, "seat0");
        seat.add_keyboard(Default::default(), 200, 25)
            .context("failed adding virtual keyboard to inner seat0")?;
        seat.add_pointer();
        let count = std::env::var("WAYROOM_SEATS").unwrap_or_else(|_| "1".into()).parse::<usize>()?;
        anyhow::ensure!((1..=32).contains(&count), "WAYROOM_SEATS must be 1..32");
        let mut seats = Vec::new();
        for index in 0..count {
            let device = if index == 0 { seat.clone() } else {
                let mut extra = seat_state.new_wl_seat(&dh, format!("seat{index}"));
                extra.add_keyboard(Default::default(), 200, 25)?;
                extra.add_pointer();
                extra
            };
            seats.push(InputSeat { generation: 0, presses: Default::default(), device, cursor: None, name: None, lease: None, preallocated: true });
        }

        let data_device_state = DataDeviceState::new::<Self>(&dh);
        let primary_selection_state = PrimarySelectionState::new::<Self>(&dh);
        let viewporter_state = ViewporterState::new::<Self>(&dh);
        let fractional_scale_state = FractionalScaleManagerState::new::<Self>(&dh);
        let xdg_decoration_state = XdgDecorationState::new::<Self>(&dh);
        let xdg_activation_state = XdgActivationState::new::<Self>(&dh);
        let cursor_shape_state = CursorShapeManagerState::new::<Self>(&dh);
        let single_pixel_buffer_state = SinglePixelBufferState::new::<Self>(&dh);

        let state = Self {
            x11_shell: smithay::wayland::xwayland_shell::XWaylandShellState::new::<Self>(&dh),
            xwm: None,
            xwayland: None,
            display_handle: dh,
            loop_handle,
            start_time,
            instance: crate::protocol::DaemonInstance {
                started: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_micros() as u64,
                peer: None,
            },
            recording: Default::default(),
            socket_name,
            gpu: None,
            clients: Vec::new(),
            gpu_idle_since: None,
            compositor_state,
            xdg_shell_state,
            popups: PopupManager::default(),
            shm_state,
            dmabuf_state,
            output_manager_state,
            output,
            seat_state,
            seats,
            seat,
            data_device_state,
            primary_selection_state,
            viewporter_state,
            fractional_scale_state,
            xdg_decoration_state,
            xdg_activation_state,
            cursor_shape_state,
            single_pixel_buffer_state,
            next_window_id: 1,
            windows: Vec::new(),
            pending_headless_spawns: HashMap::new(),
            dmabuf_hooks: HashMap::new(),
            current_cursor: CursorIcon::Default,
            cursor_dirty: false,
            host_press: None,
            pending_move: None,
            closed_attached_windows: Vec::new(),
            dirty_attached_windows: Vec::new(),
            auto_attach_windows: Vec::new(),
            fullscreen_changed: Vec::new(),
            clipboard_updated_mimes: None,
            setting_host_selection: false,
            host_held_keys: Vec::new(),
        };

        Ok((state, socket))
    }

    pub fn ensure_gpu(&mut self) -> Result<&mut GpuContext> {
        self.gpu_idle_since = None;
        if self.gpu.is_none() {
            let mut gpu = GpuContext::new(&self.display_handle)?;
            gpu.setup_dmabuf(&self.display_handle, &mut self.dmabuf_state);
            self.gpu = Some(gpu);
        }
        Ok(self.gpu.as_mut().expect("gpu just initialized"))
    }

    pub fn gpu_backend_name(&self) -> String {
        self.gpu
            .as_ref()
            .map(|g| g.backend_name.clone())
            .unwrap_or_else(|| "lazy(idle)".to_string())
    }

    /// Returns `true` only when a fast tick is actually needed (AI cursor animation or pending
    /// headless frame callback). When `false`, the daemon idles at 0.0% CPU.
    pub fn needs_fast_tick(&self) -> bool {
        self.windows.iter().any(|w| {
            (w.attached && (w.ai_cursor_is_animating() || w.ai_cursor_visible_last_tick))
                || (!w.attached && w.needs_frame_callback)
        })
    }

    pub fn has_attached_overlay_animation(&self) -> bool {
        self.windows
            .iter()
            .any(|w| w.attached && (w.ai_cursor_is_animating() || w.ai_cursor_visible_last_tick))
    }

    pub fn on_window_detached(&mut self, id: u64) {
        self.end_host_press(id, self.elapsed_ms());
        if let Some(win) = self.find_window_mut(id) {
            win.render_cache = None;
            crate::render::clear_window_overlays(&win.window);
        }
        if !self.windows.iter().any(|w| w.attached) {
            if let Some(gpu) = self.gpu.as_mut() {
                gpu.release_overlay_buffers();
            }
        }
        trim_heap();
    }

    /// Syncs the virtual `wl_output` (`wayroom-1`) to match the real host monitor's resolution
    /// and refresh rate so games, XWayland/Proton, and native apps see the true display mode.
    pub fn sync_virtual_output_mode(&mut self, width: i32, height: i32, refresh_mhz: i32) {
        let w = width.max(640);
        let h = height.max(480);
        let hz = if refresh_mhz >= 24_000 {
            refresh_mhz
        } else {
            60_000
        };
        let mode = Mode {
            size: (w, h).into(),
            refresh: hz,
        };
        if self.output.current_mode() == Some(mode) {
            return;
        }
        self.output.add_mode(mode);
        self.output.set_preferred(mode);
        self.output.change_current_state(
            Some(mode),
            Some(Transform::Normal),
            None,
            Some((0, 0).into()),
        );
        tracing::info!(
            width = w,
            height = h,
            refresh_hz = hz / 1000,
            "synced virtual output (wayroom-1) to host monitor"
        );
    }

    pub fn set_window_fullscreen_state(&mut self, id: u64, fullscreen: bool) {
        let Some(win) = self.find_window_mut(id) else {
            return;
        };
        if let Some(x) = win.window.x11_surface() {
            let _ = x.set_fullscreen(fullscreen);
            return;
        }
        let top = win.window.toplevel().unwrap();
        top.with_pending_state(|s| {
            if fullscreen {
                s.states.set(xdg_toplevel::State::Fullscreen);
            } else {
                s.states.unset(xdg_toplevel::State::Fullscreen);
            }
        });
        top.send_pending_configure();
    }

    pub fn elapsed_ms(&self) -> u32 {
        self.start_time.elapsed().as_millis() as u32
    }

    pub fn window_infos(&self) -> Vec<WindowInfo> {
        let focused = self.seat.get_keyboard().and_then(|k| k.current_focus());
        self.windows
            .iter()
            .map(|w| {
                let is_focused = focused.as_ref().is_some_and(|f| f == w.wl_surface());
                let mut info = w.info(is_focused, &self.display_handle);
                info.seats = self.positions(w.id).collect();
                info
            })
            .collect()
    }

    pub fn find_window(&self, id: u64) -> Option<&InnerWindow> {
        self.windows.iter().find(|w| w.id == id)
    }

    pub fn find_window_mut(&mut self, id: u64) -> Option<&mut InnerWindow> {
        self.windows.iter_mut().find(|w| w.id == id)
    }

    pub fn window_parent_attached_id(&self, id: u64) -> Option<u64> {
        let win = self.find_window(id)?;
        if let Some(x) = win.window.x11_surface() {
            return self.x11_parent(x).filter(|w| w.attached).map(|w| w.id);
        }
        let parent_wl = win.window.toplevel()?.parent()?;
        self.windows
            .iter()
            .find(|w| w.attached && w.wl_surface() == &parent_wl)
            .map(|w| w.id)
    }

    fn surface_pid(&self, surface: &WlSurface) -> Option<u32> {
        self.display_handle
            .get_client(surface.id())
            .ok()
            .and_then(|c| c.get_credentials(&self.display_handle).ok())
            .and_then(|cred| u32::try_from(cred.pid).ok())
    }

    pub fn window_size_constraints(&self, id: u64) -> (Option<(u32, u32)>, Option<(u32, u32)>) {
        let Some(win) = self.find_window(id) else {
            return (None, None);
        };
        if let Some(x) = win.window.x11_surface() {
            // Smithay converts WM_NORMAL_HINTS to logical units. An unset
            // axis is represented by zero in xdg_toplevel.
            let constraint = |size: Size<i32, Logical>| {
                (size.w.max(0) as u32, size.h.max(0) as u32)
            };
            let min = x.min_size().map(constraint);
            let max = x.max_size().map(constraint);
            return (min, max);
        }
        with_states(win.wl_surface(), |states| {
            let mut cached = states
                .cached_state
                .get::<smithay::wayland::shell::xdg::SurfaceCachedState>();
            let cur = cached.current();
            let min_sz = if cur.min_size.w > 0 || cur.min_size.h > 0 {
                Some((cur.min_size.w.max(0) as u32, cur.min_size.h.max(0) as u32))
            } else {
                None
            };
            let max_sz = if cur.max_size.w > 0 || cur.max_size.h > 0 {
                Some((cur.max_size.w.max(0) as u32, cur.max_size.h.max(0) as u32))
            } else {
                None
            };
            (min_sz, max_sz)
        })
    }

    pub fn resize_window(&mut self, id: u64, width: u32, height: u32) -> Result<()> {
        let w = i32::try_from(width).context("width out of range")?.max(64);
        let h = i32::try_from(height)
            .context("height out of range")?
            .max(64);
        let output = self.output.clone();
        let Some(win) = self.find_window_mut(id) else {
            bail!("window {id} not found");
        };
        if let Some(x) = win.window.x11_surface() {
            // X11 configures include the frame, while the host sizes the visible area.
            let mut geometry = x.last_configure();
            let visible = Rectangle::from_size((w, h).into());
            geometry.size = (visible + x.frame_extents()).size;
            x.configure(geometry)?;
            win.logical_size = visible.size;
            win.dirty = true;
            return Ok(());
        }
        let top = win.window.toplevel().unwrap();
        let has_parent = top.parent().is_some();
        win.logical_size = (w, h).into();
        top.with_pending_state(|s| {
            s.size = Some((w, h).into());
            s.states.set(xdg_toplevel::State::Activated);
            let is_fs = s.states.contains(xdg_toplevel::State::Fullscreen);
            if has_parent || is_fs {
                s.states.unset(xdg_toplevel::State::TiledTop);
                s.states.unset(xdg_toplevel::State::TiledBottom);
                s.states.unset(xdg_toplevel::State::TiledLeft);
                s.states.unset(xdg_toplevel::State::TiledRight);
            } else {
                s.states.set(xdg_toplevel::State::TiledTop);
                s.states.set(xdg_toplevel::State::TiledBottom);
                s.states.set(xdg_toplevel::State::TiledLeft);
                s.states.set(xdg_toplevel::State::TiledRight);
            }
        });
        top.send_pending_configure();
        win.window
            .output_enter(&output, Rectangle::from_size(Size::from((w, h))));
        win.dirty = true;
        Ok(())
    }

    pub fn set_window_scale(&mut self, id: u64, scale_f: f64) {
        let Some(win) = self.find_window_mut(id) else {
            return;
        };
        if (win.scale - scale_f).abs() < 1e-4 {
            return;
        }
        win.scale = scale_f;
        // A scale change affects capture geometry even before the next client commit.
        win.commit_seq = win.commit_seq.wrapping_add(1);
        let surface = win.wl_surface().clone();
        let integer_scale = scale_f.ceil().max(1.0) as i32;
        with_surfaces_surface_tree(&surface, |s, data| {
            send_surface_state(s, data, integer_scale, Transform::Normal);
            with_fractional_scale(data, |fs| {
                fs.set_preferred_scale(scale_f);
            });
        });
        for (popup, _) in PopupManager::popups_for_surface(&surface) {
            with_surfaces_surface_tree(popup.wl_surface(), |s, data| {
                send_surface_state(s, data, integer_scale, Transform::Normal);
                with_fractional_scale(data, |fs| {
                    fs.set_preferred_scale(scale_f);
                });
            });
        }
        win.dirty = true;
    }

    pub fn close_window(&mut self, id: u64) -> Result<()> {
        let Some(win) = self.find_window(id) else {
            bail!("window {id} not found");
        };
        if let Some(x) = win.window.x11_surface() {
            x.close()?;
        } else if let Some(top) = win.window.toplevel() {
            top.send_close();
        }
        Ok(())
    }

    pub fn send_window_frame(&mut self, id: u64) {
        let now = self.start_time.elapsed();
        let output = self.output.clone();
        if let Some(win) = self.find_window_mut(id) {
            win.needs_frame_callback = false;
            for popup in win.x11_popups.iter().filter_map(|x| x.wl_surface()) {
                send_frames_surface_tree(&popup, &output, now, None, |_, _| Some(output.clone()));
            }
            let s = win.wl_surface().clone();
            send_frames_surface_tree(&s, &output, now, None, |_, _| Some(output.clone()));
            for (popup, _) in PopupManager::popups_for_surface(&s) {
                send_frames_surface_tree(popup.wl_surface(), &output, now, None, |_, _| {
                    Some(output.clone())
                });
            }
        }
    }

    pub fn tick_headless_frames(&mut self) {
        let now = self.start_time.elapsed();
        let output = self.output.clone();
        let mut to_flush = Vec::new();
        let mut dirty_cursor_ids = Vec::new();
        for win in &mut self.windows {
            if !win.attached && (win.needs_frame_callback || win.dirty) {
                win.needs_frame_callback = false;
                win.dirty = false;
                to_flush.push(win.wl_surface().clone());
                to_flush.extend(win.x11_popups.iter().filter_map(|x| x.wl_surface()));
            } else if win.attached {
                let animating = win.ai_cursor_is_animating();
                if animating || win.ai_cursor_visible_last_tick {
                    dirty_cursor_ids.push(win.id);
                }
                win.ai_cursor_visible_last_tick = animating;
            }
        }
        for id in dirty_cursor_ids {
            if !self.dirty_attached_windows.contains(&id) {
                self.dirty_attached_windows.push(id);
            }
        }
        for s in to_flush {
            send_frames_surface_tree(&s, &output, now, None, |_, _| Some(output.clone()));
            for (popup, _) in PopupManager::popups_for_surface(&s) {
                send_frames_surface_tree(popup.wl_surface(), &output, now, None, |_, _| {
                    Some(output.clone())
                });
            }
        }
    }

    pub fn capture_window(
        &mut self,
        id: u64,
        max_dim: Option<u32>,
    ) -> Result<Option<RenderedCapture>> {
        let Some(win) = self.find_window_mut(id) else {
            bail!("window {id} not found");
        };
        win.needs_frame_callback = true;
        let surface = win.wl_surface().clone();
        let now = self.start_time.elapsed();
        let output = self.output.clone();
        send_frames_surface_tree(&surface, &output, now, None, |_, _| Some(output.clone()));
        self.sample_window(id, max_dim.map_or(CaptureSize::Native, CaptureSize::Limit))
    }

    // Recording observes the scene on its own clock. Frame callbacks already
    // run on the output clock, independent of the number of recorders.
    pub fn sample_window(&mut self, id: u64, size: CaptureSize) -> Result<Option<RenderedCapture>> {
        let Some(win) = self.find_window(id) else {
            bail!("window {id} not found");
        };
        let (window, scale, layers) = (win.window.clone(), win.scale, win.popup_layers());
        if layers.is_empty() {
            if let Some(frame) = crate::render::capture_shm(&window, scale, size) {
                return Ok(Some(frame));
            }
        }
        self.ensure_gpu()?
            .render_window_capture(&window, &layers, scale, size)
    }

    fn host_scene(&self, id: u64, view: HostView) -> Result<(usize, HostScene)> {
        let idx = self.windows.iter().position(|w| w.id == id)
            .with_context(|| format!("window {id} not found"))?;
        let win = &self.windows[idx];
        Ok((idx, HostScene {
            window: win.window.clone(),
            layers: win.popup_layers(),
            scale: win.scale,
            id,
            cursors: match self.seat_cursors(id) {
                Some(seats) => seats.into_iter().map(|(seat, cur)| (Some(seat), cur)).collect(),
                None => win.ai_cursor_overlay().map(|cur| (None, cur)).into_iter().collect(),
            },
            view,
        }))
    }

    pub fn render_attached_window_xrgb8(&mut self, id: u64, view: HostView) -> Result<Vec<u8>> {
        let (idx, scene) = self.host_scene(id, view)?;
        let mut cache = self.windows[idx].render_cache.take();
        let pixels = self.ensure_gpu().and_then(|gpu| gpu.render_window_xrgb8(scene, &mut cache));
        self.windows[idx].render_cache = cache;
        let pixels = pixels?;
        self.windows[idx].dirty = false;
        Ok(pixels)
    }

    pub fn render_attached_window_dmabuf(
        &mut self,
        id: u64,
        view: HostView,
        dmabuf: &mut smithay::backend::allocator::dmabuf::Dmabuf,
    ) -> Result<()> {
        let (idx, scene) = self.host_scene(id, view)?;
        self.ensure_gpu()?.render_window_to_dmabuf(scene, dmabuf)?;
        self.windows[idx].dirty = false;
        Ok(())
    }

    pub fn focus_window_on_seat(&mut self, seat: usize, id: u64) -> Result<()> {
        let Some(win) = self.find_window(id) else {
            bail!("window {id} not found");
        };
        let target_surface = win.wl_surface().clone();
        let serial = SERIAL_COUNTER.next_serial();
        let time = InputTime::now();
        for w in &self.windows {
            let is_target = w.id == id || self.seats.iter().any(|a| {
                a.device != self.seats[seat].device && a.device.get_keyboard().and_then(|k| k.current_focus())
                    .is_some_and(|s| s == *w.wl_surface())
            });
            if let Some(x) = w.window.x11_surface() {
                // X11 routes pointer input by stacking order even for separate host windows.
                if is_target && w.x11_popups.is_empty() {
                    if let Some(wm) = self.xwm.as_mut() {
                        wm.raise_window(x)?;
                    }
                }
                let _ = x.set_activated(is_target);
                continue;
            }
            let top = w.window.toplevel().unwrap();
            top.with_pending_state(|s| {
                if is_target {
                    s.states.set(xdg_toplevel::State::Activated);
                } else {
                    s.states.unset(xdg_toplevel::State::Activated);
                }
            });
            top.send_pending_configure();
        }
        if let Some(pointer) = self.seats[seat].device.get_pointer() {
            if pointer.is_grabbed() {
                // Smithay clears pointer focus during native drag-and-drop.
                // Keep the grab while routing input to its originating client.
                let owner = pointer.current_focus().or_else(|| {
                    pointer.grab_start_data()?.focus.map(|(surface, _)| surface)
                });
                if !owner.is_some_and(|f| f.same_client_as(&target_surface.id())) {
                    pointer.unset_grab(self, serial, time);
                }
            }
        }
        if let Some(kbd) = self.seats[seat].device.get_keyboard() {
            let same_client = kbd
                .current_focus()
                .as_ref()
                .is_some_and(|f| f.same_client_as(&target_surface.id()));
            if kbd.is_grabbed() && !same_client {
                kbd.unset_grab(self);
            }
            if !(kbd.is_grabbed() && same_client) {
                kbd.set_focus(self, Some(target_surface), serial);
            }
        }
        Ok(())
    }

    fn hit_test_window(
        &self,
        seat: usize,
        id: u64,
        x: f64,
        y: f64,
    ) -> Result<(
        Point<f64, Logical>,
        Option<(WlSurface, Point<f64, Logical>)>,
    )> {
        let Some(win) = self.find_window(id) else {
            bail!("window {id} not found");
        };
        let geo = win.window.geometry();
        let pt = Point::from((x, y)) + geo.loc.to_f64();
        for (popup, offset) in win.popup_layers() {
            if let Some((surface, loc)) =
                popup.surface_under(pt - offset.to_f64(), WindowSurfaceType::ALL)
            {
                return Ok((pt, Some((surface, (loc + offset).to_f64()))));
            }
        }
        let mut under = win
            .window
            .surface_under(pt, WindowSurfaceType::ALL)
            .map(|(s, loc)| (s, loc.to_f64()));

        // Chromium/Electron fallback if hit inside window geometry without active popup grab
        let has_grab = self.seats[seat].device.get_pointer().is_some_and(|p| p.is_grabbed());
        if under.is_none()
            && !has_grab
            && x >= 0.0
            && y >= 0.0
            && x < f64::from(geo.size.w.max(win.logical_size.w))
            && y < f64::from(geo.size.h.max(win.logical_size.h))
        {
            under = Some((win.wl_surface().clone(), Point::from((0.0, 0.0))));
        }

        Ok((pt, under))
    }

    pub fn inject_host_pointer_motion(
        &mut self,
        id: u64,
        x: f64,
        y: f64,
        time_msec: u32,
    ) -> Result<()> {
        let (pt, under) = self.hit_test_window(0, id, x, y)?;
        let serial = SERIAL_COUNTER.next_serial();
        let pointer = self.seat.get_pointer().unwrap();
        pointer.motion(
            self,
            under,
            &MotionEvent {
                location: pt,
                serial,
                time: InputTime::from_millis(time_msec),
            },
        );
        pointer.frame(self);
        Ok(())
    }

    pub fn end_host_press(&mut self, id: u64, time: u32) {
        if self.host_press.is_some_and(|press| press.0 == id) {
            let _ = self.inject_host_pointer_button(id, 0x110, None, time);
        }
    }

    fn request_host_move(&mut self, id: u64, serial: Option<Serial>) {
        if let Some((target, inner, host)) = self.host_press {
            if target == id && serial.is_none_or(|s| s == inner) {
                self.pending_move = Some((id, host));
            }
        }
    }

    pub fn inject_host_pointer_button(
        &mut self,
        id: u64,
        button_code: u32,
        press_serial: Option<u32>,
        time_msec: u32,
    ) -> Result<()> {
        let pressed = press_serial.is_some();
        if pressed {
            let _ = self.focus_window_on_seat(0, id);
        }
        let serial = self.seats[0].input_serial(pressed);
        if button_code == 0x110 {
            self.host_press = press_serial.map(|host| (id, serial, host));
            self.pending_move = None;
        }
        let pointer = self.seat.get_pointer().unwrap();
        pointer.button(
            self,
            &ButtonEvent {
                button: button_code,
                state: if pressed {
                    ButtonState::Pressed
                } else {
                    ButtonState::Released
                },
                serial,
                time: InputTime::from_millis(time_msec),
            },
        );
        pointer.frame(self);
        Ok(())
    }

    pub fn inject_host_pointer_axis(&mut self, dx: f64, dy: f64, time_msec: u32) {
        let pointer = self.seat.get_pointer().unwrap();
        let mut frame = AxisFrame::new(InputTime::from_millis(time_msec)).source(AxisSource::Wheel);
        if dy.abs() > f64::EPSILON {
            frame = frame.value(Axis::Vertical, dy);
        }
        if dx.abs() > f64::EPSILON {
            frame = frame.value(Axis::Horizontal, dx);
        }
        pointer.axis(self, frame);
        pointer.frame(self);
    }

    pub fn inject_host_pointer_leave(&mut self, time_msec: u32) {
        let serial = SERIAL_COUNTER.next_serial();
        let pointer = self.seat.get_pointer().unwrap();
        let loc = pointer.current_location();
        pointer.motion(
            self,
            None,
            &MotionEvent {
                location: loc,
                serial,
                time: InputTime::from_millis(time_msec),
            },
        );
        pointer.frame(self);
    }

    pub fn update_host_keymap(&mut self, keymap_str: String) {
        if let Some(kbd) = self.seat.get_keyboard() {
            if let Err(err) = kbd.set_keymap_from_string(self, keymap_str) {
                warn!("failed syncing host XKB keymap to inner seat: {err:?}");
            }
        }
    }

    pub fn update_host_repeat_info(&mut self, rate: i32, delay: i32) {
        if let Some(kbd) = self.seat.get_keyboard() {
            kbd.change_repeat_info(rate, delay);
        }
    }

    pub fn update_host_modifiers(
        &mut self,
        depressed: u32,
        latched: u32,
        locked: u32,
        layout: u32,
    ) {
        if let Some(kbd) = self.seat.get_keyboard() {
            kbd.with_xkb_state(self, |mut ctx| {
                ctx.set_layout(Layout(layout));
            });
            let _ = (depressed, latched, locked);
        }
    }

    pub fn inject_host_key(
        &mut self,
        id: u64,
        xkb_keycode: u32,
        pressed: bool,
        time_msec: u32,
    ) -> Result<()> {
        if pressed {
            let _ = self.focus_window_on_seat(0, id);
            if !self.host_held_keys.contains(&xkb_keycode) {
                self.host_held_keys.push(xkb_keycode);
            }
        } else {
            self.host_held_keys.retain(|&k| k != xkb_keycode);
        }
        let serial = self.seats[0].input_serial(pressed);
        let kbd = self.seat.get_keyboard().unwrap();
        let state = if pressed {
            BackendKeyState::Pressed
        } else {
            BackendKeyState::Released
        };
        kbd.input(
            self,
            Keycode::new(xkb_keycode),
            state,
            serial,
            InputTime::from_millis(time_msec),
            |_, _, _| FilterResult::<()>::Forward,
        );
        Ok(())
    }

    pub fn release_host_held_keys(&mut self) {
        let held = std::mem::take(&mut self.host_held_keys);
        let time = InputTime::now();
        let kbd = self.seat.get_keyboard().unwrap();
        for xkb_kc in held {
            let serial = SERIAL_COUNTER.next_serial();
            kbd.input(
                self,
                Keycode::new(xkb_kc),
                BackendKeyState::Released,
                serial,
                time,
                |_, _, _| FilterResult::<()>::Forward,
            );
        }
    }

    fn record_ai_pointer(&mut self, id: u64, x: f64, y: f64, clicked: bool) {
        let now = Instant::now();
        let fade = std::time::Duration::from_secs_f64(HANDOFF);
        let mut enter_at = now;
        let mut cleared_attached = Vec::new();
        for other in &mut self.windows {
            if other.id != id && other.ai_cursor_pos.is_some() && other.cursor_exited.is_none() {
                // Reverse an unfinished entrance from its current visibility.
                let visible = other.cursor_entered.map_or(fade, |at| fade.mul_f64((now.saturating_duration_since(at).as_secs_f64()/ENTRY).min(1.)));
                other.cursor_exited = Some(now - (fade - visible));
                other.action_label = None;
                other.dirty = true;
                if other.attached {
                    cleared_attached.push(other.id);
                }
            }
            if let Some(at) = other.cursor_exited.filter(|_| other.id != id) {
                enter_at = enter_at.max(at + fade);
            }
        }
        for cid in cleared_attached {
            if !self.dirty_attached_windows.contains(&cid) {
                self.dirty_attached_windows.push(cid);
            }
        }

        let mut is_attached = false;
        if let Some(win) = self.find_window_mut(id) {
            // Input is immediate. Only the presentation and click feedback glide.
            if let Some(cur) = win.ai_cursor_overlay().filter(|_| win.cursor_exited.is_none()) {
                if win.ai_cursor_pos != Some((x, y)) {
                    win.ai_cursor_from = Some((cur.x, cur.y));
                    win.ai_cursor_moved_at = Some(now);
                    if let Some(click) = win.ai_cursor_last_click.take() {
                        if win.action_label.as_ref().is_some_and(|(at, _)| *at == click) {
                            win.action_label = None;
                        }
                    }
                }
            } else {
                win.cursor_entered = Some(enter_at);
                win.cursor_exited = None;
                win.ai_cursor_from = None;
                win.ai_cursor_moved_at = None;
                win.ai_cursor_last_click = None;
            }
            win.ai_cursor_pos = Some((x, y));
            win.ai_cursor_last_active = Some(now);
            if clicked {
                let arrival = win.cursor_arrival();
                win.ai_cursor_last_click = Some(arrival);
                if let Some((at, _)) = &mut win.action_label {
                    *at = arrival;
                }
            }
            win.ai_cursor_visible_last_tick = true;
            is_attached = win.attached;
        }
        if is_attached && !self.dirty_attached_windows.contains(&id) {
            self.dirty_attached_windows.push(id);
        }
    }

    // The timer sends a drag as separate press, motion and release events.
    // Refresh the label on each step so long drags outlast the normal fade.
    pub fn mark_drag_step(&mut self, id: u64) {
        if let Some(win) = self.find_window_mut(id) {
            // The drag timer already interpolates each position.
            win.ai_cursor_from = None;
            win.ai_cursor_moved_at = None;
            win.ai_cursor_last_click = None;
            match &mut win.action_label {
                Some((at, label)) if label == "Drag" => *at = Instant::now(),
                slot => *slot = Some((Instant::now(), "Drag".into())),
            }
        }
    }

    // A killed CLI cannot run its batch cleanup. Release the seat even when
    // the target has disappeared, without focusing a different window.
    pub fn expire_inputs(&mut self) {
        self.reap_seats();
        for i in 0..self.windows.len() {
            for seat in 0..self.seats.len() {
                let held = &self.windows[i].held[seat];
                if held.touched.is_some_and(|at| at.elapsed().as_secs() >= 60) {
                    self.release_current(seat, i);
                }
            }
        }
    }

    fn refocus_closed(&mut self, closed: &WlSurface, next: Option<WlSurface>) {
        for i in 0..self.seats.len() {
            if let Some(kbd) = self.seats[i].device.get_keyboard() {
                if kbd.current_focus().as_ref() == Some(closed) {
                    kbd.set_focus(self, next.clone(), SERIAL_COUNTER.next_serial());
                }
            }
        }
    }

    fn release_inputs(&mut self, index: usize) {
        let id = self.windows[index].id;
        for seat in 0..self.seats.len() {
            self.seats[seat].forget_window(id);
            self.release_current(seat, index);
        }
    }

    pub(crate) fn release_current(&mut self, seat: usize, index: usize) {
        let held = std::mem::take(&mut self.windows[index].held[seat]);
        if let Some(button) = held.button {
            let win = &mut self.windows[index];
            if win.action_seat == seat { win.action_label = None; }
            if win.cursor_seat == seat { win.ai_cursor_last_click = None; }
            if self.recording.active() {
                self.recording.push(crate::protocol::RecordedInput {
                    micros: self.start_time.elapsed().as_micros() as u64,
                    id: win.id, point: None, glide: false, held: false, click: false, label: None,
                });
            }
            let pointer = self.seats[seat].device.get_pointer().unwrap();
            pointer.button(self, &ButtonEvent {
                button: button.to_evdev_code(), state: ButtonState::Released,
                serial: SERIAL_COUNTER.next_serial(), time: InputTime::now(),
            });
            pointer.frame(self);
        }
        for code in held.keys.into_iter().rev() {
            self.seats[seat].device.get_keyboard().unwrap().input(self, Keycode::new(code + 8),
                BackendKeyState::Released, SERIAL_COUNTER.next_serial(), InputTime::now(),
                |_, _, _| FilterResult::<()>::Forward);
        }
    }

    fn inject_window_input(&mut self, seat: usize, id: u64, event: WindowInputEvent) -> Result<crate::protocol::RecordedInput> {
        self.focus_window_on_seat(seat, id)?;
        let win = self.find_window_mut(id).unwrap();
        if win.held[seat].button.is_some() || !win.held[seat].keys.is_empty() {
            win.held[seat].touched = Some(Instant::now());
        }
        let label = if let WindowInputEvent::KeyCombo { keycode, mut modifiers } = event {
            for code in &win.held[seat].keys {
                match code {
                    29 | 97 => modifiers.ctrl = true,
                    42 | 54 => modifiers.shift = true,
                    56 => modifiers.alt = true,
                    125 | 126 => modifiers.logo = true,
                    _ => {}
                }
            }
            crate::record::action_label(&WindowInputEvent::KeyCombo { keycode, modifiers })
        } else {
            crate::record::action_label(&event)
        };
        let held = win.held[seat].button.is_some();
        let input = {
            use WindowInputEvent::*;
            let point = match &event {
                PointerStep{x,y} | PointerMotion{x,y} | PointerButton{x,y,..}
                | PointerClick{x,y,..} | PointerScroll{x,y,..} => Some((*x,*y)),
                _ => None,
            };
            let pressed = matches!(event, PointerButton{state:KeyState::Pressed,..});
            let down = pressed || (held && !matches!(event,PointerButton{state:KeyState::Released,..}));
            crate::protocol::RecordedInput {
                micros:self.start_time.elapsed().as_micros() as u64, id, point,
                glide: !held && matches!(event,PointerMotion{..}),
                held:down, click:pressed || matches!(event,PointerClick{..}),
                label:if held && point.is_some() && down { Some("Drag".into()) } else { label.clone() },
            }
        };
        if let Some(label) = label {
            let win = self.find_window_mut(id).unwrap();
            win.action_label = Some((Instant::now(), label));
        }
        let time = InputTime::now();
        let pointer = self.seats[seat].device.get_pointer().unwrap();

        match event {
            WindowInputEvent::PointerMotion { x, y } | WindowInputEvent::PointerStep { x, y } => {
                self.record_ai_pointer(id, x, y, false);
                let win = self.find_window_mut(id).unwrap();
                if held {
                    self.mark_drag_step(id);
                } else if matches!(event, WindowInputEvent::PointerStep { .. }) {
                    win.ai_cursor_from = None;
                    win.ai_cursor_moved_at = None;
                }
                let (pt, under) = self.hit_test_window(seat, id, x, y)?;
                let serial = SERIAL_COUNTER.next_serial();
                pointer.motion(
                    self,
                    under,
                    &MotionEvent {
                        location: pt,
                        serial,
                        time,
                    },
                );
                pointer.frame(self);
            }
            WindowInputEvent::PointerButton {
                x,
                y,
                button,
                state,
            } => {
                self.record_ai_pointer(id, x, y, false);
                let (pt, under) = self.hit_test_window(seat, id, x, y)?;
                let serial1 = SERIAL_COUNTER.next_serial();
                pointer.motion(
                    self,
                    under,
                    &MotionEvent {
                        location: pt,
                        serial: serial1,
                        time,
                    },
                );
                pointer.frame(self);

                let win = self.find_window_mut(id).unwrap();
                win.held[seat].button = matches!(state, KeyState::Pressed).then_some(button);
                win.held[seat].touched = Some(Instant::now());
                win.ai_cursor_from = None;
                win.ai_cursor_moved_at = None;
                win.ai_cursor_last_click = win.held[seat].button.map(|_| win.cursor_arrival());
                win.action_label = None;
                let serial2 = self.seats[seat].input_serial(matches!(state, KeyState::Pressed));
                pointer.button(
                    self,
                    &ButtonEvent {
                        button: button.to_evdev_code(),
                        state: match state {
                            KeyState::Pressed => ButtonState::Pressed,
                            KeyState::Released => ButtonState::Released,
                        },
                        serial: serial2,
                        time: InputTime::now(),
                    },
                );
                pointer.frame(self);
            }
            WindowInputEvent::PointerClick {
                x,
                y,
                button,
                count,
            } => {
                self.record_ai_pointer(id, x, y, true);
                let (pt, under) = self.hit_test_window(seat, id, x, y)?;
                let serial1 = SERIAL_COUNTER.next_serial();
                pointer.motion(
                    self,
                    under,
                    &MotionEvent {
                        location: pt,
                        serial: serial1,
                        time,
                    },
                );
                pointer.frame(self);

                let code = button.to_evdev_code();
                for _ in 0..count.max(1) {
                    let s_press = self.seats[seat].input_serial(true);
                    pointer.button(
                        self,
                        &ButtonEvent {
                            button: code,
                            state: ButtonState::Pressed,
                            serial: s_press,
                            time: InputTime::now(),
                        },
                    );
                    pointer.frame(self);

                    let s_rel = SERIAL_COUNTER.next_serial();
                    pointer.button(
                        self,
                        &ButtonEvent {
                            button: code,
                            state: ButtonState::Released,
                            serial: s_rel,
                            time: InputTime::now(),
                        },
                    );
                    pointer.frame(self);
                }
            }
            WindowInputEvent::PointerDrag {
                from_x,
                from_y,
                to_x,
                to_y,
                button,
                ..
            } => {
                // Synchronous fallback; daemon handles PointerDrag smoothly with a calloop Timer.
                self.inject_window_input(
                    seat, id,
                    WindowInputEvent::PointerButton {
                        x: from_x,
                        y: from_y,
                        button,
                        state: KeyState::Pressed,
                    },
                )?;
                self.mark_drag_step(id);
                self.inject_window_input(seat, id, WindowInputEvent::PointerMotion { x: to_x, y: to_y })?;
                self.inject_window_input(
                    seat, id,
                    WindowInputEvent::PointerButton {
                        x: to_x,
                        y: to_y,
                        button,
                        state: KeyState::Released,
                    },
                )?;
            }
            WindowInputEvent::PointerScroll { x, y, dx, dy } => {
                self.record_ai_pointer(id, x, y, false);
                let (pt, under) = self.hit_test_window(seat, id, x, y)?;
                let serial1 = SERIAL_COUNTER.next_serial();
                pointer.motion(
                    self,
                    under,
                    &MotionEvent {
                        location: pt,
                        serial: serial1,
                        time,
                    },
                );
                pointer.frame(self);

                let mut frame = AxisFrame::new(InputTime::now()).source(AxisSource::Wheel);
                if dy.abs() > f64::EPSILON {
                    frame = frame
                        .value(Axis::Vertical, dy * 15.0)
                        .v120(Axis::Vertical, (dy * 120.0).round() as i32);
                }
                if dx.abs() > f64::EPSILON {
                    frame = frame
                        .value(Axis::Horizontal, dx * 15.0)
                        .v120(Axis::Horizontal, (dx * 120.0).round() as i32);
                }
                pointer.axis(self, frame);
                pointer.frame(self);
            }
            WindowInputEvent::Key { keycode, state } => {
                if keycode > 767 { bail!("invalid keycode"); }
                let win = self.find_window_mut(id).unwrap();
                win.held[seat].touched = Some(Instant::now());
                match state {
                    KeyState::Pressed => win.held[seat].keys.push(keycode),
                    KeyState::Released => win.held[seat].keys.retain(|k| *k != keycode),
                }
                let serial = self.seats[seat].input_serial(matches!(state, KeyState::Pressed));
                let kbd = self.seats[seat].device.get_keyboard().unwrap();
                kbd.input(
                    self,
                    Keycode::new(keycode + 8),
                    match state {
                        KeyState::Pressed => BackendKeyState::Pressed,
                        KeyState::Released => BackendKeyState::Released,
                    },
                    serial,
                    time,
                    |_, _, _| FilterResult::<()>::Forward,
                );
            }
            WindowInputEvent::KeyCombo { keycode, modifiers } => {
                self.send_key_combo_evdev(seat, keycode, modifiers)?;
            }
            WindowInputEvent::TypeText { text, submit } => {
                self.type_text(seat, &text)?;
                if submit {
                    self.send_key_combo_evdev(seat, 28, Modifiers::default())?;
                }
            }
        }

        if self.recording.active() {
            self.recording.push(input.clone());
        }
        if let Some(win) = self.find_window_mut(id) {
            win.dirty = true;
            win.needs_frame_callback = true;
        }
        Ok(input)
    }

    fn send_key_combo_evdev(&mut self, seat: usize, evdev_keycode: u32, mods: Modifiers) -> Result<()> {
        let mut mod_codes = Vec::new();
        if mods.ctrl {
            mod_codes.push(29 + 8);
        }
        if mods.shift {
            mod_codes.push(42 + 8);
        }
        if mods.alt {
            mod_codes.push(56 + 8);
        }
        if mods.logo {
            mod_codes.push(125 + 8);
        }

        let kbd = self.seats[seat].device.get_keyboard().unwrap();
        for &mc in &mod_codes {
            let s = SERIAL_COUNTER.next_serial();
            kbd.input(
                self,
                Keycode::new(mc),
                BackendKeyState::Pressed,
                s,
                InputTime::now(),
                |_, _, _| FilterResult::<()>::Forward,
            );
        }
        let s_press = self.seats[seat].input_serial(true);
        kbd.input(
            self,
            Keycode::new(evdev_keycode + 8),
            BackendKeyState::Pressed,
            s_press,
            InputTime::now(),
            |_, _, _| FilterResult::<()>::Forward,
        );
        let s_rel = SERIAL_COUNTER.next_serial();
        kbd.input(
            self,
            Keycode::new(evdev_keycode + 8),
            BackendKeyState::Released,
            s_rel,
            InputTime::now(),
            |_, _, _| FilterResult::<()>::Forward,
        );
        for &mc in mod_codes.iter().rev() {
            let s = SERIAL_COUNTER.next_serial();
            kbd.input(
                self,
                Keycode::new(mc),
                BackendKeyState::Released,
                s,
                InputTime::now(),
                |_, _, _| FilterResult::<()>::Forward,
            );
        }
        Ok(())
    }

    fn type_text(&mut self, seat: usize, text: &str) -> Result<()> {
        let kbd = self.seats[seat].device.get_keyboard().unwrap();
        let char_map: HashMap<char, (u32, bool, bool)> = kbd.with_xkb_state(self, |ctx| {
            let xkb = ctx.xkb().lock().unwrap();
            let layout = xkb.active_layout().0;
            let keymap = unsafe { xkb.keymap() };
            let mut map = HashMap::new();
            map.insert('\n', (28 + 8, false, false));
            map.insert('\t', (15 + 8, false, false));
            map.insert(' ', (57 + 8, false, false));
            map.insert('\x08', (14 + 8, false, false));
            for level in 0..4u32 {
                let shift = (level & 1) != 0;
                let altgr = (level & 2) != 0;
                for kc in 9..=255u32 {
                    let syms = keymap.key_get_syms_by_level(Keycode::new(kc), layout, level);
                    if syms.len() != 1 {
                        continue;
                    }
                    let cp = xkb::keysym_to_utf32(syms[0]);
                    if cp == 0 {
                        continue;
                    }
                    if let Some(ch) = char::from_u32(cp) {
                        if !ch.is_control() {
                            map.entry(ch).or_insert((kc, shift, altgr));
                        }
                    }
                }
            }
            map
        });

        let mut strokes = Vec::with_capacity(text.len());
        let mut chars = text.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\r' {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                strokes.push((28 + 8, false, false));
                continue;
            }
            let Some(&stroke) = char_map.get(&ch) else {
                bail!("unmappable character {:?} for active XKB keymap", ch);
            };
            strokes.push(stroke);
        }

        for (xkb_kc, shift, altgr) in strokes {
            if shift {
                let s = SERIAL_COUNTER.next_serial();
                kbd.input(
                    self,
                    Keycode::new(42 + 8),
                    BackendKeyState::Pressed,
                    s,
                    InputTime::now(),
                    |_, _, _| FilterResult::<()>::Forward,
                );
            }
            if altgr {
                let s = SERIAL_COUNTER.next_serial();
                kbd.input(
                    self,
                    Keycode::new(100 + 8),
                    BackendKeyState::Pressed,
                    s,
                    InputTime::now(),
                    |_, _, _| FilterResult::<()>::Forward,
                );
            }
            let s1 = self.seats[seat].input_serial(true);
            kbd.input(
                self,
                Keycode::new(xkb_kc),
                BackendKeyState::Pressed,
                s1,
                InputTime::now(),
                |_, _, _| FilterResult::<()>::Forward,
            );
            let s2 = SERIAL_COUNTER.next_serial();
            kbd.input(
                self,
                Keycode::new(xkb_kc),
                BackendKeyState::Released,
                s2,
                InputTime::now(),
                |_, _, _| FilterResult::<()>::Forward,
            );
            if altgr {
                let s = SERIAL_COUNTER.next_serial();
                kbd.input(
                    self,
                    Keycode::new(100 + 8),
                    BackendKeyState::Released,
                    s,
                    InputTime::now(),
                    |_, _, _| FilterResult::<()>::Forward,
                );
            }
            if shift {
                let s = SERIAL_COUNTER.next_serial();
                kbd.input(
                    self,
                    Keycode::new(42 + 8),
                    BackendKeyState::Released,
                    s,
                    InputTime::now(),
                    |_, _, _| FilterResult::<()>::Forward,
                );
            }
        }
        Ok(())
    }

    pub fn set_host_clipboard(
        &mut self,
        mime_types: Vec<String>,
        tx: calloop::channel::Sender<(String, OwnedFd)>,
    ) {
        if let Some(wm) = self.xwm.as_mut() {
            let _ = wm.new_selection(SelectionTarget::Clipboard, Some(mime_types.clone()));
        }
        self.setting_host_selection = true;
        set_data_device_selection(
            &self.display_handle,
            &self.seat,
            mime_types,
            ClipboardSource::Host(tx),
        );
        self.setting_host_selection = false;
    }

    fn add_dmabuf_hook(&mut self, surface: &WlSurface) {
        let hook = add_pre_commit_hook::<Self, _>(surface, |state, _dh, surface| {
            let maybe_dmabuf = with_states(surface, |surface_data| {
                surface_data
                    .cached_state
                    .get::<SurfaceAttributes>()
                    .pending()
                    .buffer
                    .as_ref()
                    .and_then(|assignment| match assignment {
                        BufferAssignment::NewBuffer(buffer) => get_dmabuf(buffer).cloned().ok(),
                        _ => None,
                    })
            });
            if let Some(dmabuf) = maybe_dmabuf {
                if let Ok((blocker, source)) = dmabuf.generate_blocker(Interest::READ) {
                    if let Some(client) = surface.client() {
                        let res = state.loop_handle.insert_source(
                            source,
                            move |_, _, app: &mut AppData| {
                                let dh = app.compositor.display_handle.clone();
                                app.compositor
                                    .client_compositor_state(&client)
                                    .blocker_cleared(&mut app.compositor, &dh);
                                app.flush_side_effects();
                                Ok(())
                            },
                        );
                        if res.is_ok() {
                            add_blocker(surface, blocker);
                        }
                    }
                }
            }
        });
        let prev = self.dmabuf_hooks.insert(surface.id(), hook);
        if let Some(prev) = prev {
            remove_pre_commit_hook(surface, &prev);
        }
    }

    fn unconstrain_popup(&self, popup: &PopupSurface) {
        let kind = PopupKind::Xdg(popup.clone());
        let Ok(root) = find_popup_root_surface(&kind) else {
            return;
        };
        let Some(win) = self.windows.iter().find(|w| w.wl_surface() == &root) else {
            return;
        };
        let mut target = Rectangle::from_size(win.logical_size);
        target.loc -= get_popup_toplevel_coords(&kind);
        popup.with_pending_state(|state| {
            state.geometry = state.positioner.get_unconstrained_geometry(target);
        });
    }

    fn mark_surface_dirty(&mut self, surface: &WlSurface) {
        let mut root = surface.clone();
        while let Some(parent) = smithay::wayland::compositor::get_parent(&root) {
            root = parent;
        }
        if let Some(popup) = self.popups.find_popup(&root) {
            if let Ok(popup_root) = find_popup_root_surface(&popup) {
                root = popup_root;
            }
        }
        for win in &mut self.windows {
            if win.wl_surface() == &root
                || win
                    .x11_popups
                    .iter()
                    .any(|x| x.wl_surface().as_ref() == Some(&root))
            {
                win.window.on_commit();
                win.dirty = true;
                win.needs_frame_callback = true;
                win.commit_seq = win.commit_seq.wrapping_add(1);
                if win.attached && !self.dirty_attached_windows.contains(&win.id) {
                    self.dirty_attached_windows.push(win.id);
                }
                break;
            }
        }
    }
}

fn parse_proc_stat_ppid(stat: &str) -> Option<u32> {
    let close_paren = stat.rfind(')')?;
    let rest = stat.get(close_paren + 1..)?.trim_start();
    // Fields after `(comm)`: state (0), ppid (1), ...
    let mut parts = rest.split_whitespace();
    let _state = parts.next()?;
    parts.next()?.parse::<u32>().ok()
}

fn pid_is_descendant_of(pid: u32, ancestor_pid: u32) -> bool {
    if pid == 0 || ancestor_pid == 0 {
        return false;
    }
    let mut cur = pid;
    for _ in 0..32 {
        if cur == ancestor_pid {
            return true;
        }
        if cur <= 1 {
            break;
        }
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{cur}/stat")) else {
            break;
        };
        let Some(ppid) = parse_proc_stat_ppid(&stat) else {
            break;
        };
        if ppid == 0 || ppid == cur {
            break;
        }
        cur = ppid;
    }
    false
}

/// Returns freed heap pages back to the OS immediately on glibc Linux so idle RSS stays minimal.
pub fn trim_heap() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        libc::malloc_trim(0);
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_proc_stat_ppid, pid_is_descendant_of};

    #[test]
    fn parse_proc_stat_handles_spaces_and_parens_in_comm() {
        let stat = "12345 (Web Content (1)) S 6789 12345 6789 0 -1 4194304";
        assert_eq!(parse_proc_stat_ppid(stat), Some(6789));
        assert_eq!(parse_proc_stat_ppid("1 (systemd) S 0 1 1"), Some(0));
        assert_eq!(parse_proc_stat_ppid("malformed"), None);
    }

    #[test]
    fn pid_is_descendant_of_self_and_not_zero() {
        let me = std::process::id();
        assert!(pid_is_descendant_of(me, me));
        assert!(!pid_is_descendant_of(me, 0));
        assert!(!pid_is_descendant_of(0, me));
    }
}

impl WayroomState {
    /// A client without a mapped window may still hold DMA-BUF feedback.
    pub fn reclaim_idle_gpu(&mut self) {
        if self.gpu.is_none() {
            return;
        }
        self.clients.retain(|client| {
            client
                .upgrade()
                .is_some_and(|c| !c.disconnected.load(std::sync::atomic::Ordering::Acquire))
        });
        if !self.clients.is_empty()
            || !self.windows.is_empty()
            || self.xwayland.as_ref().is_some_and(|d| d.running)
        {
            self.gpu_idle_since = None;
            return;
        }
        if self
            .gpu_idle_since
            .get_or_insert_with(Instant::now)
            .elapsed()
            .as_secs()
            < 10
        {
            return;
        }
        if let Some(mut gpu) = self.gpu.take() {
            if let Some(global) = gpu.dmabuf_global.take() {
                self.dmabuf_state
                    .destroy_global::<Self>(&self.display_handle, global);
            }
        }
        self.gpu_idle_since = None;
        trim_heap();
    }
}
