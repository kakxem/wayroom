mod dispatch;
mod session;
use session::{Clipboard, SessionBus};

use dispatch::handle_ipc_connection;

use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use calloop::channel::{self, Channel};
use calloop::generic::Generic;
use calloop::signals::{Signal, Signals};
use calloop::timer::{TimeoutAction, Timer};
use calloop::{EventLoop, Interest, LoopHandle, LoopSignal, Mode, PostAction};
use calloop_wayland_source::WaylandSource;
use tracing::{info, warn};
use wayland_server::Display;

use crate::bridge::HostState;
use crate::compositor::a11y::A11yBus;
use crate::compositor::{WayroomState, InnerClientData};
use crate::protocol::{
    cache_dir, default_ipc_socket_path, discover_host_wayland_display, write_png_rgba8,
    AttachCloseAction, DaemonStatus, IpcData, IpcRequest, IpcResponse, KeyState, SpawnResult,
};

pub struct AppData {
    pub loop_handle: LoopHandle<'static, AppData>,
    pub loop_signal: LoopSignal,
    pub display: Display<WayroomState>,
    pub compositor: WayroomState,
    pub host: Option<HostState>,
    pub host_registered: bool,
    pub inner_clipboard_tx: channel::Sender<(String, OwnedFd)>,
    pub a11y_bus: Option<A11yBus>,
    session_bus: Option<SessionBus>,
    clipboard: Clipboard,
    pub children: Vec<Child>,
    pub spawned_pgids: Vec<u32>,
    pub ipc_socket_path: PathBuf,
    detach_waiters: Vec<(u64, UnixStream)>,
    pub fast_tick_running: bool,
    attached_click_deadline: std::time::Instant,
    motion_config: Option<tempfile::TempDir>,
    source: crate::record::SourceCache,
}

impl AppData {
    pub(crate) fn clipboard_shared(&self) -> bool {
        matches!(self.clipboard, Clipboard::Shared)
    }

    pub fn ensure_host(&mut self) -> Result<&mut HostState> {
        if self.host.is_none() {
            let (host, mut eq) = HostState::connect(self.inner_clipboard_tx.clone())?;
            self.host = Some(host);
            if let Err(err) = HostState::perform_initial_roundtrip(&mut eq, self) {
                self.host = None;
                return Err(err);
            }
            if let Some((w, h, hz)) = self.host.as_ref().and_then(|h| h.primary_output_mode()) {
                self.compositor.sync_virtual_output_mode(w, h, hz);
            }
            let conn = self.host.as_ref().unwrap().conn.clone();
            WaylandSource::new(conn, eq)
                .insert(self.loop_handle.clone())
                .map_err(|e| anyhow::anyhow!("failed inserting host WaylandSource: {e:?}"))?;
            self.host_registered = true;
            info!(
                "connected lazily to host Wayland display {}",
                self.host.as_ref().unwrap().host_display
            );
        }
        Ok(self.host.as_mut().unwrap())
    }

    fn fast_tick_interval(&self) -> Duration {
        let attached_anim = self.compositor.has_attached_overlay_animation()
            || self
                .host
                .as_ref()
                .is_some_and(|h| h.has_attached_overlay_animation());
        if attached_anim {
            let refresh_mhz = self
                .host
                .as_ref()
                .and_then(|h| h.primary_output_mode())
                .map(|(_, _, hz)| hz)
                .unwrap_or(60_000)
                .clamp(60_000, 240_000) as u64;
            Duration::from_micros(1_000_000_000 / refresh_mhz)
        } else {
            Duration::from_millis(16)
        }
    }

    pub fn ensure_fast_tick(&mut self) {
        if self.fast_tick_running {
            return;
        }
        let needs =
            self.compositor.needs_fast_tick() || self.host.as_ref().is_some_and(|h| h.needs_fast_tick());
        if !needs {
            return;
        }
        let interval = self.fast_tick_interval();
        if let Err(err) = self.loop_handle.insert_source(
            Timer::from_duration(interval),
            |_, _, app: &mut AppData| {
                let _ = app.display.dispatch_clients(&mut app.compositor);
                app.compositor.tick_headless_frames();
                if let Some(host) = app.host.as_mut() {
                    host.tick_attached_overlays();
                }
                app.flush_side_effects();
                let still_needs = app.compositor.needs_fast_tick()
                    || app.host.as_ref().is_some_and(|h| h.needs_fast_tick());
                if still_needs {
                    TimeoutAction::ToDuration(app.fast_tick_interval())
                } else {
                    app.fast_tick_running = false;
                    TimeoutAction::Drop
                }
            },
        ) {
            warn!("failed inserting fast tick timer: {err:?}");
        } else {
            self.fast_tick_running = true;
        }
    }

    pub fn flush_side_effects(&mut self) {
        if let Some((id, serial)) = self.compositor.pending_move.take() {
            if let Some(host) = self.host.as_mut() {
                if let (Some(att), Some(seat)) = (host.attached.get(&id), host.host_seat.as_ref()) {
                    att.window.move_(seat, serial);
                    // The host compositor takes the grab and may consume the release.
                    self.compositor.end_host_press(id, self.compositor.elapsed_ms());
                }
            }
        }
        let auto_attach = std::mem::take(&mut self.compositor.auto_attach_windows);
        for (id, parent_hint) in auto_attach {
            let already_attached = self.compositor.find_window(id).is_some_and(|w| w.attached);
            if already_attached {
                continue;
            }
            let Some(info) = self.compositor.window_infos().into_iter().find(|w| w.id == id) else {
                continue;
            };
            let parent_id = parent_hint.or_else(|| self.compositor.window_parent_attached_id(id));
            let (min_sz, max_sz) = self.compositor.window_size_constraints(id);
            match self.ensure_host().and_then(|host| {
                host.attach_window(
                    id,
                    info.title.clone(),
                    info.app_id.clone(),
                    info.width,
                    info.height,
                    AttachCloseAction::Close,
                    parent_id,
                    min_sz,
                    max_sz,
                )
            }) {
                Ok(()) => {
                    if let Some(win) = self.compositor.find_window_mut(id) {
                        win.attached = true;
                        win.dirty = true;
                    }
                    info!(
                        id,
                        ?parent_id,
                        app_id = %info.app_id,
                        title = %info.title,
                        "auto-attached secondary window to host desktop"
                    );
                }
                Err(err) => {
                    warn!(id, "failed auto-attaching secondary window: {err:#}");
                }
            }
        }

        let dirty_ids = std::mem::take(&mut self.compositor.dirty_attached_windows);
        let closed_ids = std::mem::take(&mut self.compositor.closed_attached_windows);
        let fs_changes = std::mem::take(&mut self.compositor.fullscreen_changed);
        let cursor_changed = std::mem::replace(&mut self.compositor.cursor_dirty, false);
        let cursor_icon = self.compositor.current_cursor;
        let clip_mimes = self
            .compositor
            .clipboard_updated_mimes
            .take()
            .filter(|_| self.clipboard_shared());

        if !dirty_ids.is_empty() && self.host.is_some() {
            let infos = self.compositor.window_infos();
            let constraints: Vec<(u64, Option<(u32, u32)>, Option<(u32, u32)>)> = dirty_ids
                .iter()
                .map(|id| {
                    let (mn, mx) = self.compositor.window_size_constraints(*id);
                    (*id, mn, mx)
                })
                .collect();
            if let Some(host) = self.host.as_mut() {
                for (id, min_sz, max_sz) in constraints {
                    if let Some(info) = infos.iter().find(|w| w.id == id) {
                        host.sync_window_metadata(id, &info.title, &info.app_id, min_sz, max_sz);
                    }
                }
            }
        }

        if let Some(host) = self.host.as_mut() {
            for id in dirty_ids {
                host.mark_attached_dirty(id);
            }
            for id in closed_ids {
                let _ = host.detach_window(id);
            }
            for (id, fs) in fs_changes {
                host.set_attached_fullscreen(id, fs);
            }
            if cursor_changed {
                host.sync_cursor(cursor_icon);
            }
            if let Some(mimes) = clip_mimes {
                host.set_clipboard_from_inner(mimes);
            }
        }

        let compositor = &self.compositor;
        for (id, stream) in self.detach_waiters.extract_if(.., |(id, _)| {
            !compositor.find_window(*id).is_some_and(|w| w.attached)
        }) {
            let response = if compositor.find_window(id).is_some() {
                IpcResponse::ok(IpcData::Handled)
            } else {
                IpcResponse::err(format!("window {id} closed before detaching"))
            };
            dispatch::write_ipc_response(stream, &response);
        }
        self.redraw_attached_windows();
        self.ensure_fast_tick();
        let _ = self.display.flush_clients();
        if let Some(host) = &self.host {
            host.flush();
        }
    }

    fn reap_children(&mut self) {
        self.children.retain_mut(|child| match child.try_wait() {
            Ok(Some(_)) => false,
            Ok(None) => true,
            Err(_) => false,
        });
        // Only evict a PGID once the entire process group is gone (ESRCH) so wrapper launchers
        // that fork and exit still get their remaining helpers cleaned up on WindowClose/shutdown.
        self.spawned_pgids
            .retain(|&pgid| unsafe { libc::kill(-(pgid as i32), 0) } == 0);
        self.compositor
            .pending_headless_spawns
            .retain(|pid, _| self.spawned_pgids.contains(pid));
    }

    fn find_spawned_pgid_for_pid(&self, pid: i32) -> Option<u32> {
        let mut cur = pid;
        for _ in 0..12 {
            if cur <= 1 {
                break;
            }
            if self.spawned_pgids.contains(&(cur as u32)) {
                return Some(cur as u32);
            }
            cur = read_parent_pid(cur)?;
        }
        None
    }
}

fn read_parent_pid(pid: i32) -> Option<i32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rparen = stat.rfind(')')?;
    let mut fields = stat.get(rparen + 2..)?.split_whitespace();
    let _state = fields.next()?;
    fields.next()?.parse::<i32>().ok()
}

fn cleanup_stale_tmp_artifacts() {
    let dir = crate::protocol::cache_dir();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let path = entry.path();
        if let Some(rest) = name_str.strip_prefix("wayroom-profile-") {
            if let Some(pid_str) = rest.split('-').next() {
                if let Ok(pid) = pid_str.parse::<u32>() {
                    if !Path::new(&format!("/proc/{pid}")).exists() {
                        let _ = std::fs::remove_dir_all(&path);
                    }
                }
            }
        } else if name_str.starts_with("wayroom-") && name_str.ends_with(".png") {
            let stale = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| now.duration_since(t).ok())
                .is_some_and(|age| age > Duration::from_secs(1800));
            if stale {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

// MCP launchers can strip desktop search paths. Recover only the icon and
// application data search path, leaving explicit overrides and private buses alone.
fn restore_data_dirs() {
    if std::env::var_os("XDG_DATA_DIRS").is_some_and(|v| !v.is_empty()) {
        return;
    }
    let Ok(result) = std::process::Command::new("systemctl")
        .args(["--user", "show-environment"])
        .output()
    else {
        return;
    };
    if result.status.success() {
        if let Some(value) = String::from_utf8_lossy(&result.stdout)
            .lines()
            .find_map(|line| line.strip_prefix("XDG_DATA_DIRS="))
            .filter(|value| value.starts_with('/'))
        {
            // Called before starting any daemon threads.
            std::env::set_var("XDG_DATA_DIRS", value);
        }
    }
}

pub fn run_daemon() -> Result<()> {
    restore_data_dirs();
    cleanup_stale_tmp_artifacts();
    let ipc_socket_path = default_ipc_socket_path();
    if let Some(parent) = ipc_socket_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    // Hold an exclusive flock around socket check/unlink/bind to prevent concurrent auto-start races.
    let lock_path = ipc_socket_path.with_extension("lock");
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| format!("failed opening daemon lock {}", lock_path.display()))?;
    {
        use std::os::fd::AsRawFd;
        let rc = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            bail!(
                "wayroom daemon is already running or starting on {}",
                ipc_socket_path.display()
            );
        }
    }

    if ipc_socket_path.exists() {
        match UnixStream::connect(&ipc_socket_path) {
            Ok(_) => {
                bail!(
                    "wayroom daemon is already running on {}",
                    ipc_socket_path.display()
                );
            }
            Err(_) => {
                let _ = std::fs::remove_file(&ipc_socket_path);
            }
        }
    }

    let listener = UnixListener::bind(&ipc_socket_path)
        .with_context(|| format!("failed binding IPC socket at {}", ipc_socket_path.display()))?;
    listener.set_nonblocking(true)?;

    let mut event_loop: EventLoop<'static, AppData> =
        EventLoop::try_new().context("failed creating calloop event loop")?;
    let loop_handle = event_loop.handle();
    let loop_signal = event_loop.get_signal();

    let mut display: Display<WayroomState> =
        Display::new().context("failed creating inner Wayland display")?;
    let display_poll_fd = rustix::io::dup(display.backend().poll_fd())
        .context("failed duping inner Wayland poll fd")?;

    let (compositor, wayland_socket) = WayroomState::new(display.handle(), loop_handle.clone())?;

    let (clip_tx, clip_rx): (_, Channel<(String, OwnedFd)>) = channel::channel();
    let a11y_bus = A11yBus::init();

    let mut app = AppData {
        loop_handle: loop_handle.clone(),
        loop_signal: loop_signal.clone(),
        display,
        compositor,
        host: None,
        host_registered: false,
        inner_clipboard_tx: clip_tx,
        a11y_bus,
        session_bus: None,
        clipboard: match std::env::var("WAYROOM_CLIPBOARD") {
            Ok(value) => <Clipboard as clap::ValueEnum>::from_str(&value, false)
                .map_err(|_| anyhow::anyhow!("invalid WAYROOM_CLIPBOARD: {value}"))?,
            Err(_) => Clipboard::Isolated,
        },
        children: Vec::new(),
        spawned_pgids: Vec::new(),
        ipc_socket_path: ipc_socket_path.clone(),
        detach_waiters: Vec::new(),
        fast_tick_running: false,
        attached_click_deadline: std::time::Instant::now(),
        motion_config: None,
        source: Default::default(),
    };

    // Best-effort connect to the host Wayland display at startup so our virtual output
    // (`wayroom-1`) inherits the real monitor's resolution & refresh rate before XWayland/apps launch.
    let _ = app.ensure_host();
    if crate::find_in_path("Xwayland").is_some() {
        app.compositor.init_xwayland()?;
    } else {
        tracing::warn!("Xwayland not found, only Wayland apps are available");
    }

    // Inner Wayland client socket accept source.
    loop_handle
        .insert_source(wayland_socket, |stream, _, app: &mut AppData| {
            // Advertise DMA-BUF before the client's initial registry roundtrip
            // when render nodes are available. On hosts without DRM devices,
            // plain shm windows can run without loading a software GL stack.
            if app.compositor.gpu.is_none() && !crate::render::find_render_node_paths().is_empty() {
                if let Err(err) = app.compositor.ensure_gpu() {
                    warn!("lazy GPU init failed on client connect: {err:#}");
                }
            }
            let client = Arc::new(InnerClientData::default());
            app.compositor.clients.push(Arc::downgrade(&client));
            let res = app
                .display
                .handle()
                .insert_client(stream, client);
            if let Err(err) = res {
                warn!("failed inserting inner Wayland client: {err}");
            }
            let _ = app.display.flush_clients();
        })
        .map_err(|e| anyhow::anyhow!("failed registering inner Wayland listening socket: {e:?}"))?;

    // Inner Wayland display client request dispatch source.
    loop_handle
        .insert_source(
            Generic::new(display_poll_fd, Interest::READ, Mode::Level),
            |_, _, app: &mut AppData| {
                if let Err(err) = app.display.dispatch_clients(&mut app.compositor) {
                    warn!("error dispatching inner Wayland clients: {err}");
                }
                app.flush_side_effects();
                Ok(PostAction::Continue)
            },
        )
        .map_err(|e| anyhow::anyhow!("failed registering inner Wayland display fd: {e:?}"))?;

    // Clipboard pipe pump from host -> inner client.
    loop_handle
        .insert_source(clip_rx, |event, _, app: &mut AppData| {
            if let channel::Event::Msg((mime, write_fd)) = event {
                if let Some(host) = &app.host {
                    host.receive_host_clipboard(mime, write_fd);
                }
            }
        })
        .map_err(|e| anyhow::anyhow!("failed registering clipboard channel: {e:?}"))?;

    // Low-frequency idle housekeeping timer (1Hz -> 0.0% idle CPU).
    // 60Hz ticks are spawned on-demand via `ensure_fast_tick()` only during active animations/frames.
    loop_handle
        .insert_source(
            Timer::from_duration(Duration::from_secs(1)),
            |_, _, app: &mut AppData| {
                app.reap_children();
                app.detach_waiters.retain(|(_, stream)| !crate::mcp::disconnected(stream));
                app.compositor.expire_inputs();
                app.compositor.reclaim_idle_xwayland();
                app.compositor.reclaim_idle_gpu();
                app.source.expire();
                if let Some(host) = app.host.as_mut() {
                    host.tick_attached_overlays();
                }
                app.ensure_fast_tick();
                TimeoutAction::ToDuration(Duration::from_secs(1))
            },
        )
        .map_err(|e| anyhow::anyhow!("failed registering idle timer: {e:?}"))?;

    // Clean shutdown on SIGINT / SIGTERM.
    let signals = Signals::new(&[Signal::SIGINT, Signal::SIGTERM])
        .context("failed registering SIGINT/SIGTERM handlers")?;
    loop_handle
        .insert_source(signals, |_, _, app: &mut AppData| {
            info!("received shutdown signal, stopping wayroom daemon");
            app.loop_signal.stop();
        })
        .map_err(|e| anyhow::anyhow!("failed registering signals source: {e:?}"))?;

    // IPC Unix listener.
    loop_handle
        .insert_source(
            Generic::new(listener, Interest::READ, Mode::Level),
            |_, listener, app: &mut AppData| {
                loop {
                    match listener.accept() {
                        Ok((stream, _)) => handle_ipc_connection(app, stream),
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(err) => {
                            warn!("IPC accept error: {err}");
                            break;
                        }
                    }
                }
                Ok(PostAction::Continue)
            },
        )
        .map_err(|e| anyhow::anyhow!("failed registering IPC listener source: {e:?}"))?;

    info!(
        "wayroom daemon listening on IPC={}, WAYLAND_DISPLAY={}, DISPLAY={:?}",
        ipc_socket_path.display(),
        app.compositor.socket_name,
        app.compositor.x11_display(),
    );

    event_loop
        .run(Some(Duration::from_millis(250)), &mut app, |app| {
            let _ = app.display.dispatch_clients(&mut app.compositor);
            app.flush_side_effects();
        })
        .context("calloop event loop exited with error")?;

    // Clean up any spawned application process groups on daemon shutdown so no orphans remain.
    for pgid in app.spawned_pgids.drain(..) {
        unsafe {
            libc::kill(-(pgid as i32), libc::SIGTERM);
        }
    }
    let _ = std::fs::remove_file(&app.ipc_socket_path);
    drop(lock_file);
    let _ = std::fs::remove_file(&lock_path);
    Ok(())
}
