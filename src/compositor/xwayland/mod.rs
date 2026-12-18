mod socket;

use super::*;
use calloop::{generic::Generic, EventLoop, Mode as PollMode, PostAction};
use smithay::{
    wayland::{
        selection::data_device::{
            clear_data_device_selection, current_data_device_selection_userdata,
            request_data_device_client_selection,
        },
        xwayland_shell::{XWaylandShellHandler, XWaylandShellState},
    },
    xwayland::{
        xwm::{Reorder, ResizeEdge, XwmId},
        X11Surface, X11Wm, XWayland, XWaylandEvent, XwmHandler,
    },
};
use std::process::Stdio;


pub(super) struct XWaylandState {
    sockets: socket::X11Connection,
    watchers: Vec<calloop::RegistrationToken>,
    pub(super) running: bool,
    server: Option<std::sync::Arc<OwnedFd>>,
    checking: std::sync::Arc<std::sync::atomic::AtomicBool>,
    idle_since: Option<Instant>,
    disconnected: bool,
}

fn stop_if_unused(display: &str, server: &OwnedFd) -> Result<()> {
    use smithay::reexports::x11rb::{connect, protocol::res::ConnectionExt};
    let (conn, _) = connect(Some(display))?;
    let clients = conn.res_query_clients()?.reply()?.clients;
    // Resource base zero belongs to the server. Smithay and this probe
    // account for two more connections. Any other client keeps the server alive.
    if clients.iter().filter(|c| c.resource_base != 0).count() == 2 {
        rustix::process::pidfd_send_signal(server, rustix::process::Signal::TERM)?;
    }
    Ok(())
}

impl XWaylandState {
    fn reject_pending(&self) {
        for fd in std::iter::once(&self.sockets.unix_fd).chain(self.sockets.abstract_fd.iter()) {
            if let Ok(copy) = rustix::io::dup(fd) {
                socket::clear_out_pending_connections(copy);
            }
        }
    }
}

// Smithay owns the privileged Wayland client and WM connection, but currently
// cannot take pre-bound listeners. Its two configurable stdio slots carry our
// sockets across exec without clearing CLOEXEC in the multi-threaded daemon.
pub(crate) fn exec_server() -> Result<()> {
    use std::os::unix::process::CommandExt;
    use std::process::Command;
    // calloop blocks these signals in the daemon. The server needs SIGTERM
    // unblocked for a normal shutdown rather than a broken Wayland connection.
    unsafe {
        let mut mask = std::mem::zeroed();
        libc::sigemptyset(&mut mask);
        libc::sigaddset(&mut mask, libc::SIGTERM);
        if libc::sigprocmask(libc::SIG_UNBLOCK, &mask, std::ptr::null_mut()) != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    let mut args = std::env::args_os().skip(2);
    let mut command =
        Command::new(std::env::var_os("WAYROOM_XSERVER").context("missing Xwayland path")?);
    command.arg(std::env::var_os("WAYROOM_DISPLAY").context("missing display")?);
    let mut sockets = [1, 2].into_iter();
    while let Some(arg) = args.next() {
        command.arg(&arg);
        if arg == "-listenfd" {
            let fd = args.next().context("missing listener")?;
            let dst: i32 = fd.to_str().context("invalid fd")?.parse()?;
            anyhow::ensure!(dst > 2);
            // SAFETY: replace only the listening descriptors inherited from Smithay.
            if unsafe { libc::dup2(sockets.next().context("extra listener")?, dst) } < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            command.arg(fd);
        }
    }
    anyhow::ensure!(sockets.next().is_none(), "missing X11 listener");
    Err(command
        .env_remove("WAYROOM_DISPLAY")
        .env_remove("WAYROOM_XSERVER")
        .env("PATH", std::env::var_os("WAYROOM_PATH").unwrap_or_default())
        .env_remove("WAYROOM_PATH")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .exec()
        .into())
}

impl InnerWindow {
    pub(super) fn popup_layers(&self) -> Vec<(Window, Point<i32, Logical>)> {
        let Some(parent) = self.window.x11_surface() else {
            return Vec::new();
        };
        self.x11_popups
            .iter()
            .rev()
            .map(|x| {
                (
                    Window::new_x11_window(x.clone()),
                    // Popup layers use X11 root positions relative to the parent buffer.
                    x.last_configure().loc - parent.last_configure().loc,
                )
            })
            .collect()
    }
}

impl WayroomState {
    fn popup_owner(&self, x: &X11Surface) -> Option<u64> {
        if let Some(parent) = self.x11_parent(x) {
            return Some(parent.id);
        }
        let focus = self.seat.get_keyboard()?.current_focus()?;
        self.windows
            .iter()
            .find(|w| {
                w.wl_surface() == &focus
                    && w.window
                        .x11_surface()
                        .is_some_and(|p| x.pid().is_none() || p.pid() == x.pid())
            })
            .map(|w| w.id)
    }

    pub fn x11_display(&self) -> Option<String> {
        self.xwayland.as_ref().map(|d| d.sockets.display_name.clone())
    }

    pub fn init_xwayland(&mut self) -> Result<()> {
        let sockets = socket::setup_connection(10)?;
        let mut watchers = Vec::new();
        for (index, fd) in std::iter::once(&sockets.unix_fd)
            .chain(sockets.abstract_fd.iter())
            .enumerate()
        {
            watchers.push(
                self.loop_handle
                    .insert_source(
                        Generic::new(rustix::io::dup(fd)?, Interest::READ, PollMode::Level),
                        move |_, _, app| {
                            let compositor = &mut app.compositor;
                            if !compositor.xwayland.as_ref().unwrap().running {
                                if let Err(err) = compositor.launch_xwayland() {
                                    warn!("launch Xwayland: {err:#}");
                                    compositor.xwayland.as_ref().unwrap().reject_pending();
                                    return Ok(PostAction::Continue);
                                }
                                for (i, watcher) in
                                    compositor.xwayland.as_ref().unwrap().watchers.iter().enumerate()
                                {
                                    if i != index {
                                        compositor.loop_handle
                                            .disable(watcher)
                                            .map_err(std::io::Error::other)?;
                                    }
                                }
                            }
                            Ok(PostAction::Disable)
                        },
                    )
                    .map_err(|e| anyhow::anyhow!("watch X11 socket: {e:?}"))?,
            );
        }
        self.xwayland = Some(XWaylandState {
            sockets,
            watchers,
            running: false,
            server: None,
            checking: Default::default(),
            idle_since: None,
            disconnected: false,
        });
        Ok(())
    }

    pub fn reclaim_idle_xwayland(&mut self) {
        let Some(d) = self.xwayland.as_mut() else {
            return;
        };
        if self.xwm.is_none()
            || self
                .windows
                .iter()
                .any(|w| w.window.x11_surface().is_some())
        {
            d.idle_since = None;
            return;
        }
        // Allow a client to replace its last window without restarting the server.
        if d.idle_since
            .get_or_insert_with(Instant::now)
            .elapsed()
            .as_secs()
            < 2
        {
            return;
        }
        // A hidden app or clipboard owner may have no mapped windows. Ask
        // XRes off the compositor thread, since Xwayland can round-trip to us.
        let Some(server) = d.server.clone() else {
            return;
        };
        use std::sync::atomic::Ordering;
        if d.checking.swap(true, Ordering::AcqRel) {
            return;
        }
        let checking = d.checking.clone();
        let display = d.sockets.display_name.clone();
        std::thread::spawn(move || {
            if let Err(e) = stop_if_unused(&display, &server) {
                warn!("X11 idle check: {e}");
            }
            checking.store(false, Ordering::Release);
        });
    }

    fn launch_xwayland(&mut self) -> Result<()> {
        self.ensure_gpu()?;
        let dh = self.display_handle.clone();
        let sockets = &self.xwayland.as_ref().unwrap().sockets;
        let launcher = tempfile::tempdir_in(
            std::env::var_os("XDG_RUNTIME_DIR").context("missing runtime directory")?,
        )?;
        std::os::unix::fs::symlink("/proc/self/exe", launcher.path().join("Xwayland"))?;
        let (server, client) = XWayland::spawn(
            &dh,
            None,
            [
                ("PATH", launcher.path().as_os_str().to_owned()),
                ("WAYROOM_PATH", std::env::var_os("PATH").unwrap_or_default()),
                ("WAYROOM_DISPLAY", sockets.display_name.clone().into()),
                (
                    "WAYROOM_XSERVER",
                    crate::find_in_path("Xwayland")
                        .context("missing Xwayland")?
                        .into_os_string(),
                ),
            ],
            std::iter::empty::<&str>(),
            true,
            Stdio::from(rustix::io::dup(&sockets.unix_fd)?),
            Stdio::from(rustix::io::dup(
                sockets
                    .abstract_fd
                    .as_ref()
                    .context("missing abstract socket")?,
            )?),
            |_| (),
        )?;
        // X11Wm dispatches against the Wayland state, while the outer loop owns AppData.
        let mut events: EventLoop<'static, WayroomState> = EventLoop::try_new()?;
        let handle = events.handle().downgrade();
        let source = events
            .handle()
            .insert_source(server, move |event, _, state| match event {
                XWaylandEvent::Ready { x11_socket, .. } => match X11Wm::start_wm(
                    handle.upgrade().unwrap(),
                    &dh,
                    x11_socket,
                    client.clone(),
                ) {
                    Ok(wm) => {
                        state.xwayland.as_mut().unwrap().server = client
                            .get_data::<smithay::xwayland::XWaylandClientData>()
                            .and_then(|data| data.pidfd())
                            .and_then(|fd| rustix::io::dup(fd).ok())
                            .map(std::sync::Arc::new);
                        state.xwm = Some(wm);
                        tracing::info!(display = ?state.x11_display(), "XWayland ready");
                    }
                    Err(err) => {
                        state.xwayland.as_mut().unwrap().disconnected = true;
                        warn!("X11 WM failed: {err}");
                    }
                },
                XWaylandEvent::Error => {
                    state.xwayland.as_mut().unwrap().disconnected = true;
                    warn!("XWayland startup failed");
                }
            })
            .map_err(|e| anyhow::anyhow!("register XWayland: {e:?}"))?;
        let fd = rustix::io::dup(&events)?;

        self.loop_handle
            .insert_source(
                Generic::new(fd, Interest::READ, PollMode::Level),
                move |_, _, app| {
                    events
                        .dispatch(std::time::Duration::ZERO, &mut app.compositor)
                        .map_err(std::io::Error::other)?;
                    app.display.flush_clients()?;
                    let d = app.compositor.xwayland.as_mut().unwrap();
                    if d.disconnected {
                        if app.compositor.xwm.is_none() {
                            d.reject_pending();
                        }
                        d.disconnected = false;
                        d.running = false;
                        d.server = None;
                        d.idle_since = None;
                        app.compositor.xwm = None;
                        // Smithay disables the startup source after Ready/Error.
                        // calloop expects a registered source when removing it.
                        let _ = events.handle().enable(&source);
                        events.handle().remove(source);
                        for watcher in &d.watchers {
                            app.compositor
                                .loop_handle
                                .enable(watcher)
                                .map_err(std::io::Error::other)?;
                        }
                        return Ok(PostAction::Remove);
                    }
                    Ok(PostAction::Continue)
                },
            )
            .map_err(|e| anyhow::anyhow!("register X11 event loop: {e:?}"))?;
        self.xwayland.as_mut().unwrap().running = true;
        Ok(())
    }

    pub(super) fn x11_parent(&self, x: &X11Surface) -> Option<&InnerWindow> {
        let id = x.is_transient_for()?;
        self.windows
            .iter()
            .find(|w| w.window.x11_surface().is_some_and(|s| s.window_id() == id))
    }

    fn remove_x11(&mut self, x: &X11Surface) {
        if let Some(parent) = self.windows.iter_mut().find(|w| w.x11_popups.contains(x)) {
            parent.x11_popups.retain(|p| p != x);
            let root = parent.wl_surface().clone();
            self.mark_surface_dirty(&root);
            return;
        }
        let Some(idx) = self
            .windows
            .iter()
            .position(|w| w.window.x11_surface() == Some(x))
        else {
            return;
        };
        self.release_inputs(idx);
        let win = self.windows.remove(idx);
        if win.attached {
            self.closed_attached_windows.push(win.id);
        }
        if let Some(kbd) = self.seat.get_keyboard() {
            if kbd.current_focus().as_ref() == Some(win.wl_surface()) {
                let next = self
                    .x11_parent(x)
                    .or_else(|| self.windows.last())
                    .map(|w| w.wl_surface().clone());
                kbd.set_focus(self, next, SERIAL_COUNTER.next_serial());
            }
        }
    }

    pub fn export_clipboard(&mut self, mime: String, fd: OwnedFd) {
        if matches!(
            current_data_device_selection_userdata(&self.seat).as_deref(),
            Some(ClipboardSource::X11)
        ) {
            if let Some(wm) = self.xwm.as_mut() {
                let _ = wm.send_selection(SelectionTarget::Clipboard, mime, fd);
            }
        } else {
            let _ = request_data_device_client_selection(&self.seat, mime, fd);
        }
    }
}

impl XWaylandShellHandler for WayroomState {
    fn xwayland_shell_state(&mut self) -> &mut XWaylandShellState {
        &mut self.x11_shell
    }
    fn surface_associated(&mut self, _: XwmId, surface: WlSurface, x: X11Surface) {
        if self.windows.iter().any(|w| w.wl_surface() == &surface) {
            return;
        }
        if x.is_override_redirect() {
            if let Some(id) = self.popup_owner(&x) {
                let popup = Window::new_x11_window(x.clone());
                popup.output_enter(&self.output, Rectangle::from_size(x.last_configure().size));
                if let Some(parent) = self.find_window_mut(id) {
                    parent.x11_popups.push(x);
                }
                self.mark_surface_dirty(&surface);
                return;
            }
        }
        let parent = self.x11_parent(&x).filter(|w| w.attached).map(|w| w.id);
        // XRes identifies the local connection even when _NET_WM_PID is absent
        // or supplied by an unrelated client. Never use a window hint for cleanup.
        let pid = x
            .get_client_pid()
            .ok()
            .filter(|p| *p > 0 && *p <= i32::MAX as u32);
        let launch = self.take_launch(pid);
        let from_visible = pid.is_some_and(|p| {
            self.windows.iter().any(|w| {
                let owner = if w.window.x11_surface().is_some() {
                    w.x11_pid
                } else {
                    self.surface_pid(w.wl_surface())
                };
                w.attached && owner.is_some_and(|root| pid_is_descendant_of(p, root))
            })
        });
        let attached =
            parent.is_some() || (launch.is_none() && !x.is_override_redirect() && from_visible);
        let mut geo = x.last_configure();
        if let Some(size) = launch.flatten().filter(|_| !x.is_override_redirect()) {
            geo.size = (Rectangle::from_size(size) + x.frame_extents()).size;
            let _ = x.configure(geo);
        }
        let id = self.next_window_id;
        self.next_window_id += 1;
        let window = Window::new_x11_window(x.clone());
        self.register_window(id, window, surface, (geo - x.frame_extents()).size, attached, parent);
        if let Some(win) = self.find_window_mut(id) {
            win.x11_pid = pid;
        }
        if !x.is_override_redirect() {
            let _ = x.set_activated(true);
        }
    }
}

impl XwmHandler for WayroomState {
    fn disconnected(&mut self, _: XwmId) {
        self.xwayland.as_mut().unwrap().disconnected = true;
    }
    fn xwm_state(&mut self, _: XwmId) -> &mut X11Wm {
        self.xwm.as_mut().expect("X11 WM not ready")
    }
    fn new_window(&mut self, _: XwmId, _: X11Surface) {}
    fn new_override_redirect_window(&mut self, _: XwmId, _: X11Surface) {}
    fn map_window_request(&mut self, _: XwmId, x: X11Surface) {
        self.xwayland.as_mut().unwrap().idle_since = None;
        if let Err(e) = x.set_mapped(true) {
            warn!("map X11: {e}");
        }
        let _ = x.configure(x.last_configure());
    }
    fn mapped_override_redirect_window(&mut self, _: XwmId, _: X11Surface) {}
    fn unmapped_window(&mut self, _: XwmId, x: X11Surface) {
        self.remove_x11(&x);
        if !x.is_override_redirect() {
            let _ = x.set_mapped(false);
        }
    }
    fn destroyed_window(&mut self, _: XwmId, x: X11Surface) {
        self.remove_x11(&x);
    }
    fn configure_request(
        &mut self,
        _: XwmId,
        x: X11Surface,
        _: Option<i32>,
        _: Option<i32>,
        w: Option<u32>,
        h: Option<u32>,
        _: Option<Reorder>,
    ) {
        let mut geo = x.last_configure();
        if let Some(w) = w {
            geo.size.w = w as i32;
        }
        if let Some(h) = h {
            geo.size.h = h as i32;
        }
        let _ = x.configure(geo);
    }
    fn configure_notify(
        &mut self,
        _: XwmId,
        x: X11Surface,
        geo: Rectangle<i32, Logical>,
        _: Option<u32>,
    ) {
        if let Some(win) = self
            .windows
            .iter_mut()
            .find(|w| w.window.x11_surface() == Some(&x))
        {
            win.logical_size = (geo - x.frame_extents()).size;
            win.dirty = true;
        }
    }
    fn resize_request(&mut self, _: XwmId, _: X11Surface, _: u32, _: ResizeEdge) {}
    fn move_request(&mut self, _: XwmId, x: X11Surface, button: u32) {
        if button <= 1 {
            if let Some(win) = self.windows.iter().find(|w| w.window.x11_surface() == Some(&x)) {
                self.request_host_move(win.id, None);
            }
        }
    }
    fn allow_selection_access(&mut self, _: XwmId, ty: SelectionTarget) -> bool {
        ty == SelectionTarget::Clipboard
            && self
                .seat
                .get_keyboard()
                .and_then(|k| k.current_focus())
                .is_some_and(|s| {
                    self.windows
                        .iter()
                        .any(|w| w.wl_surface() == &s && w.window.x11_surface().is_some())
                })
    }
    fn send_selection(&mut self, _: XwmId, _: SelectionTarget, mime: String, fd: OwnedFd) {
        if let Some(ClipboardSource::Host(tx)) =
            current_data_device_selection_userdata(&self.seat).as_deref()
        {
            let _ = tx.send((mime, fd));
        } else {
            let _ = request_data_device_client_selection(&self.seat, mime, fd);
        }
    }
    fn new_selection(&mut self, _: XwmId, ty: SelectionTarget, mimes: Vec<String>) {
        if ty == SelectionTarget::Clipboard {
            self.clipboard_updated_mimes = Some(mimes.clone());
            set_data_device_selection(
                &self.display_handle,
                &self.seat,
                mimes,
                ClipboardSource::X11,
            );
        }
    }
    fn cleared_selection(&mut self, _: XwmId, ty: SelectionTarget) {
        if ty == SelectionTarget::Clipboard
            && matches!(
                current_data_device_selection_userdata(&self.seat).as_deref(),
                Some(ClipboardSource::X11)
            )
        {
            clear_data_device_selection(&self.display_handle, &self.seat);
        }
    }
}
