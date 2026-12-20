use super::*;

impl ProvidesRegistryState for AppData {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.host.as_mut().expect("host must exist").registry_state
    }
    registry_handlers!(OutputState, SeatState);
}

impl CompositorHandler for AppData {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        new_factor: i32,
    ) {
        let Some(host) = self.host.as_mut() else {
            return;
        };
        if let Some(id) = host.window_id_for_wl_surface(surface) {
            if let Some(att) = host.attached.get_mut(&id) {
                att.scale = new_factor.max(1);
                att.needs_redraw = true;
            }
            self.compositor.set_window_scale(id, f64::from(new_factor.max(1)));
            self.redraw_attached_windows();
        }
    }

    fn transform_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_transform: wl_output::Transform,
    ) {
    }

    fn frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        _time: u32,
    ) {
        if let Some(host) = self.host.as_mut() {
            if let Some(id) = host.window_id_for_wl_surface(surface) {
                if let Some(att) = host.attached.get_mut(&id) {
                    att.frame_pending = false;
                }
            }
        }
        self.redraw_attached_windows();
    }

    fn surface_enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for AppData {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.host.as_mut().expect("host must exist").output_state
    }

    fn new_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
        if let Some((w, h, hz)) = self.host.as_ref().and_then(|h| h.primary_output_mode()) {
            self.compositor.sync_virtual_output_mode(w, h, hz);
        }
    }

    fn update_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
        if let Some((w, h, hz)) = self.host.as_ref().and_then(|h| h.primary_output_mode()) {
            self.compositor.sync_virtual_output_mode(w, h, hz);
        }
    }

    fn output_destroyed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
        if let Some(host) = self.host.as_mut() {
            if let Some((w, h, hz)) = host.primary_output_mode() {
                self.compositor.sync_virtual_output_mode(w, h, hz);
            }
        }
    }
}

impl ShmHandler for AppData {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.host.as_mut().expect("host must exist").shm
    }
}

impl WindowHandler for AppData {
    fn request_close(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, window: &Window) {
        let action = self.host.as_mut().and_then(|h| {
            h.window_id_for_window(window)
                .and_then(|id| h.attached.get(&id).map(|w| (id, w.on_close)))
        });
        if let Some((id, action)) = action {
            match action {
                AttachCloseAction::Detach => {
                    if let Some(win) = self.compositor.find_window_mut(id) {
                        win.attached = false;
                        win.needs_frame_callback = true;
                        win.dirty = true;
                    }
                    if let Some(host) = self.host.as_mut() {
                        let _ = host.detach_window(id);
                    }
                    self.compositor.on_window_detached(id);
                    self.compositor.send_window_frame(id);
                }
                AttachCloseAction::Close => {
                    let _ = self.compositor.close_window(id);
                }
            }
        }
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        window: &Window,
        configure: WindowConfigure,
        _serial: u32,
    ) {
        let Some(id) = self.host.as_ref().and_then(|h| h.window_id_for_window(window)) else {
            return;
        };
        let (new_w, new_h) = {
            let att = self.host.as_ref().unwrap().attached.get(&id).unwrap();
            let w = configure.new_size.0.map(|n| n.get() as i32).unwrap_or(att.width);
            let h = configure.new_size.1.map(|n| n.get() as i32).unwrap_or(att.height);
            (w.max(100), h.max(100))
        };
        let is_fs = configure.is_fullscreen();
        if let Some(att) = self.host.as_mut().and_then(|h| h.attached.get_mut(&id)) {
            att.width = new_w;
            att.height = new_h;
            att.configured = true;
            att.needs_redraw = true;
        }
        self.compositor.set_window_fullscreen_state(id, is_fs);
        let _ = self.compositor.resize_window(id, new_w as u32, new_h as u32);
        self.redraw_attached_windows();
    }
}

impl SeatHandler for AppData {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.host.as_mut().expect("host must exist").seat_state
    }

    fn new_seat(&mut self, _conn: &Connection, qh: &QueueHandle<Self>, seat: wl_seat::WlSeat) {
        if let Some(host) = self.host.as_mut() {
            if host.host_seat.is_none() {
                if let Some(ddm) = &host.data_device_manager {
                    host.data_device = Some(ddm.get_data_device(qh, &seat));
                }
                host.host_seat = Some(seat);
            }
        }
    }

    fn new_capability(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        let Some(host) = self.host.as_mut() else {
            return;
        };
        if host.host_seat.as_ref() != Some(&seat) {
            if host.host_seat.is_none() {
                if let Some(ddm) = &host.data_device_manager {
                    host.data_device = Some(ddm.get_data_device(qh, &seat));
                }
                host.host_seat = Some(seat.clone());
            } else {
                return;
            }
        }

        match capability {
            Capability::Keyboard if host.keyboard.is_none() => {
                match host.seat_state.get_keyboard(qh, &seat, None) {
                    Ok(kbd) => host.keyboard = Some(kbd),
                    Err(err) => warn!("failed creating host wl_keyboard: {err:?}"),
                }
            }
            Capability::Pointer if host.themed_pointer.is_none() => {
                match host.seat_state.get_pointer_with_theme::<Self, ()>(
                    qh,
                    &seat,
                    host.shm.wl_shm(),
                    host.cursor_surface.clone(),
                    ThemeSpec::System,
                ) {
                    Ok(tp) => host.themed_pointer = Some(tp),
                    Err(err) => warn!("failed creating host themed pointer: {err:?}"),
                }
            }
            _ => {}
        }
    }

    fn remove_capability(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        let Some(host) = self.host.as_mut() else {
            return;
        };
        if host.host_seat.as_ref() != Some(&seat) {
            return;
        }
        match capability {
            Capability::Keyboard => {
                if let Some(kbd) = host.keyboard.take() {
                    kbd.release();
                }
            }
            Capability::Pointer => {
                host.themed_pointer = None;
            }
            _ => {}
        }
    }

    fn remove_seat(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, seat: wl_seat::WlSeat) {
        if let Some(host) = self.host.as_mut() {
            if host.host_seat.as_ref() == Some(&seat) {
                host.host_seat = None;
                host.keyboard = None;
                host.themed_pointer = None;
                host.data_device = None;
            }
        }
    }
}

impl PointerHandler for AppData {
    fn pointer_frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _pointer: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for ev in events {
            let Some(id) = self
                .host
                .as_ref()
                .and_then(|h| h.window_id_for_wl_surface(&ev.surface))
            else {
                continue;
            };
            let (x, y) = ev.position;
            let time = self.compositor.elapsed_ms();
            match &ev.kind {
                PointerEventKind::Enter { serial } => {
                    if let Some(host) = self.host.as_mut() {
                        host.latest_serial = *serial;
                        if let Some(att) = host.attached.get_mut(&id) {
                            att.pointer_inside = true;
                        }
                        let icon = self.compositor.current_cursor;
                        host.sync_cursor(icon);
                    }
                    let _ = self.compositor.inject_host_pointer_motion(id, x, y, time);
                }
                PointerEventKind::Leave { .. } => {
                    let mut need_redraw = false;
                    if let Some(host) = self.host.as_mut() {
                        if let Some(att) = host.attached.get_mut(&id) {
                            att.pointer_inside = false;
                            att.pill_dragging = None;
                            att.pill_hovered = false;
                            if att.detach_hovered {
                                att.detach_hovered = false;
                                att.needs_redraw = true;
                                need_redraw = true;
                            }
                        }
                    }
                    if need_redraw {
                        self.redraw_attached_windows();
                        self.ensure_fast_tick();
                    }
                    self.compositor.end_host_press(id, time);
                    self.compositor.inject_host_pointer_leave(time);
                }
                PointerEventKind::Motion { time: ev_t } => {
                    let mut handled_by_pill = false;
                    let mut need_redraw = false;
                    let mut cursor_override: Option<CursorIcon> = None;
                    if let Some(host) = self.host.as_mut() {
                        let ui_scale = host.adaptive_ui_scale();
                        let (pw, ph) = attach_pill_logical_size(id, ui_scale);
                        if let Some(att) = host.attached.get_mut(&id) {
                            if let Some((ox, oy)) = att.pill_dragging {
                                let max_x = (f64::from(att.width) - pw).max(0.0);
                                let max_y = (f64::from(att.height) - ph).max(0.0);
                                att.pill_pos = Some(((x - ox).clamp(0.0, max_x), (y - oy).clamp(0.0, max_y)));
                                att.needs_redraw = true;
                                handled_by_pill = true;
                                need_redraw = true;
                            } else {
                                let over_pill = att.hit_test_pill(x, y, ui_scale);
                                let over_detach = att.hit_test_detach_button(x, y, ui_scale);
                                if over_detach != att.detach_hovered {
                                    att.detach_hovered = over_detach;
                                    att.needs_redraw = true;
                                    need_redraw = true;
                                }
                                if over_pill != att.pill_hovered || over_detach {
                                    att.pill_hovered = over_pill;
                                    cursor_override = Some(if over_detach {
                                        CursorIcon::Pointer
                                    } else if over_pill {
                                        CursorIcon::Grab
                                    } else {
                                        self.compositor.current_cursor
                                    });
                                }
                            }
                        }
                        if let Some(icon) = cursor_override {
                            host.sync_cursor(icon);
                        }
                    }
                    if need_redraw {
                        self.redraw_attached_windows();
                        self.ensure_fast_tick();
                    }
                    if !handled_by_pill {
                        let _ = self.compositor.inject_host_pointer_motion(id, x, y, *ev_t);
                    }
                }
                PointerEventKind::Press {
                    time: ev_t,
                    button,
                    serial,
                } => {
                    let mut grabbed_pill = false;
                    let mut clicked_detach = false;
                    if let Some(host) = self.host.as_mut() {
                        host.latest_serial = *serial;
                        let ui_scale = host.adaptive_ui_scale();
                        if *button == 0x110 {
                            if let Some(att) = host.attached.get_mut(&id) {
                                if att.hit_test_detach_button(x, y, ui_scale) {
                                    clicked_detach = true;
                                } else if att.hit_test_pill(x, y, ui_scale) {
                                    let (px, py) = att.effective_pill_pos(ui_scale);
                                    att.pill_dragging = Some((x - px, y - py));
                                    grabbed_pill = true;
                                }
                            }
                        }
                        if grabbed_pill {
                            host.sync_cursor(CursorIcon::Grabbing);
                        }
                    }
                    if clicked_detach {
                        if let Some(host) = self.host.as_mut() {
                            let _ = host.detach_window(id);
                        }
                        if let Some(win) = self.compositor.find_window_mut(id) {
                            win.attached = false;
                            win.needs_frame_callback = true;
                            win.dirty = true;
                        }
                        self.compositor.on_window_detached(id);
                        self.compositor.send_window_frame(id);
                    } else if !grabbed_pill {
                        let _ = self.compositor.inject_host_pointer_motion(id, x, y, *ev_t);
                        let _ = self.compositor.inject_host_pointer_button(id, *button, Some(*serial), *ev_t);
                    }
                }
                PointerEventKind::Release {
                    time: ev_t,
                    button,
                    serial,
                } => {
                    let mut released_pill = false;
                    if let Some(host) = self.host.as_mut() {
                        host.latest_serial = *serial;
                        let ui_scale = host.adaptive_ui_scale();
                        if let Some(att) = host.attached.get_mut(&id) {
                            if att.pill_dragging.take().is_some() {
                                released_pill = true;
                                att.pill_hovered = att.hit_test_pill(x, y, ui_scale);
                            }
                        }
                        if released_pill {
                            let over = host
                                .attached
                                .get(&id)
                                .is_some_and(|a| a.pill_hovered);
                            host.sync_cursor(if over {
                                CursorIcon::Grab
                            } else {
                                self.compositor.current_cursor
                            });
                        }
                    }
                    if !released_pill {
                        let _ = self.compositor.inject_host_pointer_button(id, *button, None, *ev_t);
                    }
                }
                PointerEventKind::Axis {
                    time: ev_t,
                    horizontal,
                    vertical,
                    ..
                } => {
                    let dx = if horizontal.absolute != 0.0 {
                        horizontal.absolute
                    } else {
                        f64::from(horizontal.discrete) * 15.0
                    };
                    let dy = if vertical.absolute != 0.0 {
                        vertical.absolute
                    } else {
                        f64::from(vertical.discrete) * 15.0
                    };
                    if dx != 0.0 || dy != 0.0 {
                        self.compositor.inject_host_pointer_axis(dx, dy, *ev_t);
                    }
                }
            }
        }
        self.flush_side_effects();
    }
}

impl KeyboardHandler for AppData {
    fn enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        surface: &wl_surface::WlSurface,
        serial: u32,
        _raw: &[u32],
        _keysyms: &[smithay_client_toolkit::seat::keyboard::Keysym],
    ) {
        if let Some(host) = self.host.as_mut() {
            host.latest_serial = serial;
            if let Some(id) = host.window_id_for_wl_surface(surface) {
                host.focused_attached_id = Some(id);
                let _ = self.compositor.focus_window_on_seat(0, id);
                let _ = self.display.flush_clients();
            }
        }
    }

    fn leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _surface: &wl_surface::WlSurface,
        _serial: u32,
    ) {
        if let Some(host) = self.host.as_mut() {
            host.focused_attached_id = None;
        }
        self.compositor.release_host_held_keys();
        let _ = self.display.flush_clients();
    }

    fn press_key(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        serial: u32,
        event: KeyEvent,
    ) {
        let Some(host) = self.host.as_mut() else {
            return;
        };
        host.latest_serial = serial;
        let target_id = host
            .focused_attached_id
            .or_else(|| host.attached.values().find(|w| w.pointer_inside).map(|w| w.inner_id))
            .or_else(|| host.attached.keys().next().copied());
        let Some(target_id) = target_id else {
            return;
        };
        let _ = self
            .compositor
            .inject_host_key(target_id, event.raw_code + 8, true, event.time);
        self.flush_side_effects();
    }

    fn release_key(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        serial: u32,
        event: KeyEvent,
    ) {
        let Some(host) = self.host.as_mut() else {
            return;
        };
        host.latest_serial = serial;
        let target_id = host
            .focused_attached_id
            .or_else(|| host.attached.keys().next().copied());
        let Some(target_id) = target_id else {
            return;
        };
        let _ = self
            .compositor
            .inject_host_key(target_id, event.raw_code + 8, false, event.time);
        self.flush_side_effects();
    }

    // The nested client handles repeats using the forwarded repeat info.
    fn repeat_key(
        &mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard,
        _: u32, _: KeyEvent,
    ) {}

    fn update_modifiers(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        serial: u32,
        modifiers: SctkModifiers,
        _raw: RawModifiers,
        layout: u32,
    ) {
        if let Some(host) = self.host.as_mut() {
            host.latest_serial = serial;
        }
        let mut depressed = 0u32;
        if modifiers.shift {
            depressed |= 1;
        }
        if modifiers.ctrl {
            depressed |= 4;
        }
        if modifiers.alt {
            depressed |= 8;
        }
        if modifiers.logo {
            depressed |= 64;
        }
        let mut locked = 0u32;
        if modifiers.caps_lock {
            locked |= 2;
        }
        if modifiers.num_lock {
            locked |= 16;
        }
        self.compositor.update_host_modifiers(depressed, 0, locked, layout);
    }

    fn update_repeat_info(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        info: RepeatInfo,
    ) {
        match info {
            RepeatInfo::Repeat { rate, delay } => {
                self.compositor
                    .update_host_repeat_info(rate.get() as i32, delay as i32);
            }
            RepeatInfo::Disable => {
                self.compositor.update_host_repeat_info(0, 0);
            }
        }
    }

    fn update_keymap(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        keymap: Keymap<'_>,
    ) {
        self.compositor.update_host_keymap(keymap.as_string());
    }
}

impl DataDeviceHandler for AppData {
    fn enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _data_device: &wayland_client::protocol::wl_data_device::WlDataDevice,
        _x: f64,
        _y: f64,
        _wl_surface: &wl_surface::WlSurface,
    ) {
    }

    fn leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _data_device: &wayland_client::protocol::wl_data_device::WlDataDevice,
    ) {
    }

    fn motion(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _data_device: &wayland_client::protocol::wl_data_device::WlDataDevice,
        _x: f64,
        _y: f64,
    ) {
    }

    fn selection(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        data_device: &wayland_client::protocol::wl_data_device::WlDataDevice,
    ) {
        if !self.clipboard_shared() {
            return;
        }
        let Some(host) = self.host.as_mut() else {
            return;
        };
        // If we currently own the host selection (pushed from an inner compositor client),
        // never mirror our own echo back into the inner compositor — doing so would overwrite
        // the inner client's live selection and break Paste between compositor windows!
        if host.active_copy_source.is_some() {
            return;
        }
        let offer = data_device.data::<smithay_client_toolkit::data_device_manager::data_device::DataDeviceData>().and_then(|d| d.selection_offer());
        let Some(offer) = offer else {
            host.current_host_offer = None;
            return;
        };
        let mimes = offer.with_mime_types(|m| m.to_vec());
        host.current_host_offer = Some(offer);
        let tx = host.inner_clipboard_tx.clone();
        self.compositor.set_host_clipboard(mimes, tx);
        let _ = self.display.flush_clients();
    }

    fn drop_performed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _data_device: &wayland_client::protocol::wl_data_device::WlDataDevice,
    ) {
    }
}

impl DataOfferHandler for AppData {
    fn source_actions(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _offer: &mut DragOffer,
        _actions: wayland_client::protocol::wl_data_device_manager::DndAction,
    ) {
    }

    fn selected_action(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _offer: &mut DragOffer,
        _actions: wayland_client::protocol::wl_data_device_manager::DndAction,
    ) {
    }
}

impl DataSourceHandler for AppData {
    fn accept_mime(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _source: &wayland_client::protocol::wl_data_source::WlDataSource,
        _mime: Option<String>,
    ) {
    }

    fn send_request(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _source: &wayland_client::protocol::wl_data_source::WlDataSource,
        mime: String,
        fd: WritePipe,
    ) {
        let owned_fd: OwnedFd = fd.into();
        self.compositor.export_clipboard(mime, owned_fd);
        let _ = self.display.flush_clients();
    }

    fn cancelled(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        source: &wayland_client::protocol::wl_data_source::WlDataSource,
    ) {
        if let Some(host) = self.host.as_mut() {
            if host
                .active_copy_source
                .as_ref()
                .is_some_and(|s| s.inner() == source)
            {
                host.active_copy_source = None;
            }
        }
    }

    fn dnd_dropped(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _source: &wayland_client::protocol::wl_data_source::WlDataSource,
    ) {
    }

    fn dnd_finished(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _source: &wayland_client::protocol::wl_data_source::WlDataSource,
    ) {
    }

    fn action(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _source: &wayland_client::protocol::wl_data_source::WlDataSource,
        _action: wayland_client::protocol::wl_data_device_manager::DndAction,
    ) {
    }
}


smithay_client_toolkit::delegate_dispatch2!(AppData);
delegate_registry!(AppData);

impl Dispatch<ZwpLinuxDmabufV1, ()> for AppData {
    fn event(
        state: &mut Self,
        _proxy: &ZwpLinuxDmabufV1,
        event: zwp_linux_dmabuf_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        let Some(host) = state.host.as_mut() else {
            return;
        };
        if let zwp_linux_dmabuf_v1::Event::Modifier {
            format,
            modifier_hi,
            modifier_lo,
        } = event
        {
            if format == Fourcc::Argb8888 as u32 {
                let raw = (u64::from(modifier_hi) << 32) | u64::from(modifier_lo);
                let modifier = Modifier::from(raw);
                if !host.dmabuf_argb_modifiers.contains(&modifier) {
                    host.dmabuf_argb_modifiers.push(modifier);
                }
            }
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, DmabufBufferTag> for AppData {
    fn event(
        state: &mut Self,
        _proxy: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        tag: &DmabufBufferTag,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            let mut should_redraw = false;
            if let Some(host) = state.host.as_mut() {
                if let Some(att) = host.attached.get_mut(&tag.inner_id) {
                    if att.dmabuf_generation == tag.generation {
                        if let Some(slot) = att.dmabuf_slots.get_mut(tag.slot_idx) {
                            slot.in_use = false;
                        }
                        if att.needs_redraw && !att.frame_pending {
                            should_redraw = true;
                        }
                    }
                }
            }
            if should_redraw {
                state.redraw_attached_windows();
            }
        }
    }
}


delegate_noop!(AppData: ignore ZwpLinuxBufferParamsV1);
delegate_noop!(AppData: ignore wl_buffer::WlBuffer);
