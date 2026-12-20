use super::*;

impl CompositorHandler for WayroomState {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        if let Some(data) = client.get_data::<smithay::xwayland::XWaylandClientData>() {
            return &data.compositor_state;
        }
        &client
            .get_data::<InnerClientData>()
            .expect("client missing InnerClientData")
            .compositor_state
    }

    fn new_surface(&mut self, surface: &WlSurface) {
        self.add_dmabuf_hook(surface);
    }

    fn commit(&mut self, surface: &WlSurface) {
        smithay::backend::renderer::utils::on_commit_buffer_handler::<Self>(surface);
        self.popups.commit(surface);

        if let Some(PopupKind::Xdg(ref popup)) = self.popups.find_popup(surface) {
            if !popup.is_initial_configure_sent() {
                self.unconstrain_popup(popup);
                if let Err(err) = popup.send_configure() {
                    warn!("failed sending initial popup configure: {err:?}");
                }
            }
        }

        let mut ready_auto_attach: Option<(u64, Option<u64>)> = None;
        if let Some(win) = self.windows.iter_mut().find(|w| w.wl_surface() == surface) {
            if win
                .window
                .toplevel()
                .is_none_or(|top| top.is_initial_configure_sent())
            {
                win.window.on_commit();
                let geo = win.window.geometry();
                if geo.size.w > 0 && geo.size.h > 0 {
                    if let Some(parent_hint) = win.pending_auto_attach.take() {
                        win.logical_size = geo.size;
                        ready_auto_attach = Some((win.id, parent_hint));
                    }
                }
            } else {
                let top = win.window.toplevel().unwrap();
                let size = win.logical_size;
                let has_parent = top.parent().is_some();
                top.with_pending_state(|s| {
                    if has_parent || win.pending_auto_attach.is_some() {
                        s.size = None;
                    } else {
                        s.size = Some(size);
                        s.states.set(xdg_toplevel::State::TiledTop);
                        s.states.set(xdg_toplevel::State::TiledBottom);
                        s.states.set(xdg_toplevel::State::TiledLeft);
                        s.states.set(xdg_toplevel::State::TiledRight);
                    }
                    s.states.set(xdg_toplevel::State::Activated);
                });
                top.send_configure();
                win.window
                    .output_enter(&self.output, Rectangle::from_size(size));
            }
        }
        if let Some((id, parent_hint)) = ready_auto_attach {
            let resolved_parent = parent_hint.or_else(|| self.window_parent_attached_id(id));
            self.auto_attach_windows.push((id, resolved_parent));
        }

        self.mark_surface_dirty(surface);
    }

    fn destroyed(&mut self, surface: &WlSurface) {
        if let Some(hook) = self.dmabuf_hooks.remove(&surface.id()) {
            remove_pre_commit_hook(surface, &hook);
        }
    }
}

impl BufferHandler for WayroomState {
    fn buffer_destroyed(&mut self, _buffer: &wl_buffer::WlBuffer) {}
}

impl ShmHandler for WayroomState {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}

impl DmabufHandler for WayroomState {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.dmabuf_state
    }

    fn dmabuf_imported(
        &mut self,
        _global: &DmabufGlobal,
        dmabuf: Dmabuf,
        notifier: ImportNotifier,
    ) {
        if self.ensure_gpu().is_ok_and(|g| g.import_dmabuf(&dmabuf)) {
            let _ = notifier.successful::<Self>();
        } else {
            notifier.failed();
        }
    }
}

impl XdgShellHandler for WayroomState {
    fn move_request(&mut self, surface: ToplevelSurface, _: WlSeat, serial: Serial) {
        if let Some(win) = self.windows.iter().find(|w| w.wl_surface() == surface.wl_surface()) {
            self.request_host_move(win.id, Some(serial));
        }
    }

    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell_state
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        let wl_surface = surface.wl_surface().clone();
        let client_pid = self.surface_pid(&wl_surface);

        let parent_attached_id = surface.parent().and_then(|parent_wl| {
            self.windows
                .iter()
                .find(|w| w.attached && w.wl_surface() == &parent_wl)
                .map(|w| w.id)
        });
        let same_client_attached = self
            .windows
            .iter()
            .any(|w| w.attached && w.wl_surface().same_client_as(&wl_surface.id()));
        let descendant_attached = client_pid.is_some_and(|cpid| {
            self.windows.iter().any(|w| {
                w.attached
                    && self
                        .surface_pid(w.wl_surface())
                        .is_some_and(|wpid| pid_is_descendant_of(cpid, wpid))
            })
        });
        let any_attached = self.windows.iter().any(|w| w.attached);

        // A launcher may exit without ever mapping a window. Never consume a
        // different launcher's request just because it happened to run first.
        let launch = self.take_launch(client_pid);
        // Single-instance apps can forward a launch to an existing Wayland client.
        let existing_client = self
            .windows
            .iter()
            .any(|w| w.wl_surface().same_client_as(&wl_surface.id()));
        let should_auto_attach = parent_attached_id.is_some()
            || same_client_attached
            || descendant_attached
            || (any_attached && launch.is_none() && !existing_client);
        let logical_size = launch.flatten().unwrap_or_else(|| Size::from((1280, 900)));

        let id = self.next_window_id;
        self.next_window_id += 1;

        let has_parent = surface.parent().is_some();
        surface.with_pending_state(|s| {
            if should_auto_attach || has_parent {
                // Let auto-attached dialogs/windows choose their natural size first so we can
                // forward their real dimensions + min/max constraints to the host compositor.
                s.size = None;
            } else {
                s.size = Some(logical_size);
                s.states.set(xdg_toplevel::State::TiledTop);
                s.states.set(xdg_toplevel::State::TiledBottom);
                s.states.set(xdg_toplevel::State::TiledLeft);
                s.states.set(xdg_toplevel::State::TiledRight);
            }
            s.states.set(xdg_toplevel::State::Activated);
        });
        surface.send_configure();

        let window = Window::new_wayland_window(surface.clone());
        self.register_window(
            id,
            window,
            wl_surface,
            logical_size,
            should_auto_attach,
            parent_attached_id,
        );
        trace!(id, should_auto_attach, "new inner toplevel window created");
    }

    fn new_popup(&mut self, surface: PopupSurface, _positioner: PositionerState) {
        self.unconstrain_popup(&surface);
        if let Err(err) = self.popups.track_popup(PopupKind::Xdg(surface)) {
            warn!("failed tracking popup: {err:?}");
        }
    }

    fn reposition_request(
        &mut self,
        surface: PopupSurface,
        positioner: PositionerState,
        token: u32,
    ) {
        surface.with_pending_state(|state| {
            state.positioner = positioner;
        });
        self.unconstrain_popup(&surface);
        surface.send_repositioned(token);
    }

    fn grab(&mut self, surface: PopupSurface, seat_res: WlSeat, serial: Serial) {
        let Some(seat) = Seat::<Self>::from_resource(&seat_res) else {
            return;
        };
        let kind = PopupKind::Xdg(surface);
        let Ok(root) = find_popup_root_surface(&kind) else {
            return;
        };
        if !self.windows.iter().any(|w| w.wl_surface() == &root) {
            return;
        }
        match self.popups.grab_popup(root, kind, &seat, serial) {
            Ok(mut grab) => {
                // Validate both keyboard and pointer grabs before installing either to prevent leaks.
                if let Some(keyboard) = seat.get_keyboard() {
                    if keyboard.is_grabbed()
                        && !(keyboard.has_grab(serial)
                            || keyboard.has_grab(grab.previous_serial().unwrap_or(serial)))
                    {
                        grab.ungrab(PopupUngrabStrategy::All);
                        return;
                    }
                }
                if let Some(pointer) = seat.get_pointer() {
                    if pointer.is_grabbed()
                        && !(pointer.has_grab(serial)
                            || pointer.has_grab(grab.previous_serial().unwrap_or(serial)))
                    {
                        grab.ungrab(PopupUngrabStrategy::All);
                        return;
                    }
                }
                if let Some(keyboard) = seat.get_keyboard() {
                    keyboard.set_focus(self, grab.current_grab(), serial);
                    keyboard.set_grab(self, PopupKeyboardGrab::new(&grab), serial);
                }
                if let Some(pointer) = seat.get_pointer() {
                    pointer.set_grab(self, PopupPointerGrab::new(&grab), serial, Focus::Keep);
                }
            }
            Err(err) => {
                debug!("popup grab ignored: {err:?}");
            }
        }
    }

    fn fullscreen_request(&mut self, surface: ToplevelSurface, _output: Option<WlOutput>) {
        let target = surface.wl_surface().clone();
        let raw_mode = self
            .output
            .current_mode()
            .map(|m| (m.size.w, m.size.h))
            .unwrap_or((1920, 1080));
        let mut out_size = Size::<i32, Logical>::from(raw_mode);
        let mut notify_id = None;
        if let Some(win) = self.windows.iter_mut().find(|w| w.wl_surface() == &target) {
            let sc = win.scale.max(1.0);
            out_size = Size::<i32, Logical>::from((
                (f64::from(raw_mode.0) / sc).round().max(100.0) as i32,
                (f64::from(raw_mode.1) / sc).round().max(100.0) as i32,
            ));
            if win.pre_fullscreen_size.is_none() {
                win.pre_fullscreen_size = Some(win.logical_size);
            }
            win.logical_size = out_size;
            win.dirty = true;
            if win.attached {
                notify_id = Some(win.id);
            }
        }
        surface.with_pending_state(|s| {
            s.states.set(xdg_toplevel::State::Fullscreen);
            s.states.set(xdg_toplevel::State::Activated);
            s.states.unset(xdg_toplevel::State::TiledTop);
            s.states.unset(xdg_toplevel::State::TiledBottom);
            s.states.unset(xdg_toplevel::State::TiledLeft);
            s.states.unset(xdg_toplevel::State::TiledRight);
            s.size = Some(out_size);
        });
        surface.send_configure();
        if let Some(id) = notify_id {
            self.fullscreen_changed.push((id, true));
        }
    }

    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        let target = surface.wl_surface().clone();
        let mut restore_size = None;
        let mut notify_id = None;
        if let Some(win) = self.windows.iter_mut().find(|w| w.wl_surface() == &target) {
            if let Some(prev) = win.pre_fullscreen_size.take() {
                win.logical_size = prev;
                restore_size = Some(prev);
            }
            win.dirty = true;
            if win.attached {
                notify_id = Some(win.id);
            }
        }
        surface.with_pending_state(|s| {
            s.states.unset(xdg_toplevel::State::Fullscreen);
            if let Some(sz) = restore_size {
                s.size = Some(sz);
            }
        });
        surface.send_configure();
        if let Some(id) = notify_id {
            self.fullscreen_changed.push((id, false));
        }
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        let target = surface.wl_surface().clone();
        if let Some(pos) = self.windows.iter().position(|w| w.wl_surface() == &target) {
            self.release_inputs(pos);
            let win = self.windows.remove(pos);
            if win.attached {
                self.closed_attached_windows.push(win.id);
            }
        }
        let next = self.windows.last().map(|w| w.wl_surface().clone());
        self.refocus_closed(&target, next);
        if !self.windows.iter().any(|w| w.attached) {
            if let Some(gpu) = self.gpu.as_mut() {
                gpu.release_overlay_buffers();
            }
        }
        self.reclaim_idle_xwayland();
        trim_heap();
    }

    fn popup_destroyed(&mut self, surface: PopupSurface) {
        let popup_surface = surface.wl_surface().clone();
        let popup = PopupKind::Xdg(surface.clone());
        let parent = surface.get_parent_surface();
        let root = find_popup_root_surface(&popup).ok();
        self.popups.cleanup();
        // Qt can set the clipboard immediately after destroying its menu. Restore
        // focus before processing that request, rather than waiting for more input.
        if let (Some(root), Some(parent)) = (root, parent) {
            if parent.is_alive() && self.windows.iter().any(|win| win.wl_surface() == &root) {
                self.refocus_closed(&popup_surface, Some(parent));
            }
        }
        let kind = PopupKind::Xdg(surface);
        if let Ok(root) = find_popup_root_surface(&kind) {
            for win in &mut self.windows {
                if win.wl_surface() == &root {
                    win.dirty = true;
                    if win.attached && !self.dirty_attached_windows.contains(&win.id) {
                        self.dirty_attached_windows.push(win.id);
                    }
                }
            }
        }
    }
}

impl XdgDecorationHandler for WayroomState {
    fn decoration_destroyed(&mut self, toplevel: ToplevelSurface) {
        toplevel.with_pending_state(|state| state.decoration_mode = None);
    }

    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(zxdg_toplevel_decoration_v1::Mode::ServerSide);
        });
        if toplevel.is_initial_configure_sent() {
            toplevel.send_configure();
        }
    }

    fn request_mode(
        &mut self,
        toplevel: ToplevelSurface,
        _mode: zxdg_toplevel_decoration_v1::Mode,
    ) {
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(zxdg_toplevel_decoration_v1::Mode::ServerSide);
        });
        if toplevel.is_initial_configure_sent() {
            toplevel.send_configure();
        }
    }

    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(zxdg_toplevel_decoration_v1::Mode::ServerSide);
        });
        if toplevel.is_initial_configure_sent() {
            toplevel.send_configure();
        }
    }
}

impl XdgActivationHandler for WayroomState {
    fn activation_state(&mut self) -> &mut XdgActivationState {
        &mut self.xdg_activation_state
    }

    fn token_created(&mut self, _: XdgActivationToken, data: XdgActivationTokenData) -> bool {
        let Some((serial, resource)) = data.serial else { return !self.multiseat() };
        let Some(seat) = Seat::<Self>::from_resource(&resource) else { return false };
        self.seats.iter().filter(|s| s.device == seat).flat_map(|s| &s.presses)
            .any(|(press, client, at)| {
                serial == *press && data.client_id.as_ref() == Some(client) && at.elapsed().as_secs() < 5
            })
    }

    fn request_activation(
        &mut self,
        token: XdgActivationToken,
        token_data: XdgActivationTokenData,
        surface: WlSurface,
    ) {
        let seat = match token_data.serial {
            Some((_, resource)) => Seat::<Self>::from_resource(&resource),
            None if !self.multiseat() => Some(self.seat.clone()),
            None => None,
        };
        if token_data.timestamp.elapsed().as_secs() < 5
            && self.windows.iter().any(|w| w.wl_surface() == &surface) {
            if let Some(kbd) = seat.and_then(|s| s.get_keyboard()) {
                kbd.set_focus(self, Some(surface), SERIAL_COUNTER.next_serial());
            }
        }
        self.xdg_activation_state.remove_token(&token);
    }
}

impl OutputHandler for WayroomState {
    fn output_bound(&mut self, _output: Output, _wl_output: WlOutput) {}
}

impl SeatHandler for WayroomState {
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }

    fn cursor_image(&mut self, _seat: &Seat<Self>, image: CursorImageStatus) {
        let icon = match image {
            CursorImageStatus::Named(icon) => icon,
            _ => CursorIcon::Default,
        };
        if self.current_cursor != icon {
            self.current_cursor = icon;
            self.cursor_dirty = true;
        }
    }

    fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&WlSurface>) {
        let dh = &self.display_handle;
        let client = focused.and_then(|s| dh.get_client(s.id()).ok());
        set_data_device_focus(dh, seat, client.clone());
        set_primary_focus(dh, seat, client);
    }
}

impl TabletSeatHandler for WayroomState {
    type ToolFocus = WlSurface;
}
impl smithay::wayland::pointer_constraints::PointerConstraintsHandler for WayroomState {}
smithay::delegate_dispatch2!(WayroomState);

impl SelectionHandler for WayroomState {
    type SelectionUserData = ClipboardSource;

    fn new_selection(
        &mut self,
        ty: SelectionTarget,
        source: Option<SelectionSource>,
        _seat: Seat<Self>,
    ) {
        if ty == SelectionTarget::Clipboard && !self.setting_host_selection {
            if let Some(wm) = self.xwm.as_mut() {
                let _ = wm.new_selection(ty, source.as_ref().map(|src| src.mime_types()));
            }
            if let Some(src) = source {
                self.clipboard_updated_mimes = Some(src.mime_types());
            }
        }
    }

    fn send_selection(
        &mut self,
        ty: SelectionTarget,
        mime_type: String,
        fd: OwnedFd,
        _seat: Seat<Self>,
        user_data: &Self::SelectionUserData,
    ) {
        if ty == SelectionTarget::Clipboard {
            match user_data {
                ClipboardSource::Host(tx) => {
                    let _ = tx.send((mime_type, fd));
                }
                ClipboardSource::X11 => {
                    if let Some(wm) = self.xwm.as_mut() {
                        let _ = wm.send_selection(ty, mime_type, fd);
                    }
                }
            }
        }
    }
}

impl DataDeviceHandler for WayroomState {
    fn data_device_state(&mut self) -> &mut DataDeviceState {
        &mut self.data_device_state
    }
}

impl WaylandDndGrabHandler for WayroomState {
    fn dnd_requested<S: dnd::Source>(
        &mut self,
        source: S,
        _icon: Option<WlSurface>,
        seat: Seat<Self>,
        serial: Serial,
        type_: dnd::GrabType,
    ) {
        if let dnd::GrabType::Pointer = type_ {
            let pointer = seat.get_pointer().unwrap();
            if let Some(start_data) = pointer.grab_start_data() {
                let grab = DnDGrab::new_pointer(&self.display_handle, start_data, source, seat);
                pointer.set_grab(self, grab, serial, Focus::Keep);
            }
        }
    }
}

impl DndGrabHandler for WayroomState {}

impl PrimarySelectionHandler for WayroomState {
    fn primary_selection_state(&mut self) -> &mut PrimarySelectionState {
        &mut self.primary_selection_state
    }
}

impl FractionalScaleHandler for WayroomState {}


impl WayroomState {
    pub(super) fn take_launch(
        &mut self,
        client_pid: Option<u32>,
    ) -> Option<Option<Size<i32, Logical>>> {
        client_pid.and_then(|pid| {
            let group = unsafe { libc::getpgid(pid as libc::pid_t) };
            let launcher =
                if group > 0 && self.pending_headless_spawns.contains_key(&(group as u32)) {
                    group as u32
                } else {
                    self.pending_headless_spawns
                        .keys()
                        .copied()
                        .find(|&root| pid_is_descendant_of(pid, root))?
                };
            self.pending_headless_spawns.remove(&launcher)
        })
    }
    pub(super) fn register_window(
        &mut self,
        id: u64,
        window: Window,
        wl_surface: WlSurface,
        logical_size: Size<i32, Logical>,
        should_auto_attach: bool,
        parent_attached_id: Option<u64>,
    ) {
        window.output_enter(&self.output, Rectangle::from_size(logical_size));

        self.windows.push(InnerWindow {
            id,
            window,
            surface: wl_surface.clone(),
            x11_pid: None,
            x11_popups: Vec::new(),
            logical_size,
            pre_fullscreen_size: None,
            scale: 1.0,
            dirty: true,
            needs_frame_callback: true,
            attached: false,
            pending_auto_attach: if should_auto_attach {
                Some(parent_attached_id)
            } else {
                None
            },
            commit_seq: 0,
            render_cache: None,
            ai_cursor_from: None,
            held: self.seats.iter().map(|_| HeldInputs::default()).collect(),
            cursor_entered: None,
            cursor_exited: None,
            cursor_seat: 0,
            action_seat: 0,
            ai_cursor_pos: None,
            ai_cursor_moved_at: None,
            ai_cursor_last_active: None,
            ai_cursor_last_click: None,
            ai_cursor_visible_last_tick: false,
            action_label: None,
        });

        let serial = SERIAL_COUNTER.next_serial();
        if let Some(kbd) = self.seat.get_keyboard() {
            if !self.multiseat() || kbd.current_focus().is_none() {
                kbd.set_focus(self, Some(wl_surface), serial);
            }
        }
    }
}
