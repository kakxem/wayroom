use super::*;

pub(super) fn write_ipc_response(mut stream: UnixStream, resp: &IpcResponse) {
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    if let Ok(mut line) = serde_json::to_string(resp) {
        line.push('\n');
        let _ = stream.write_all(line.as_bytes());
        let _ = stream.flush();
    }
}

const MAX_IPC_LINE_BYTES: u64 = 256 * 1024;

fn cancelled(app: &mut AppData, seat: usize, generation: u64, stream: &mut Option<UnixStream>, drag: Option<u64>) -> bool {
    app.compositor.reap_seat(seat);
    if app.compositor.seat_generation(seat) != generation {
        if let Some(s) = stream.take() {
            write_ipc_response(s, &IpcResponse::err("seat released"));
        }
    } else if stream.as_ref().is_some_and(crate::mcp::disconnected) {
        // A manual CLI seat has no lease. Release its drag without moving focus.
        if let Some(i) = drag.and_then(|id| app.compositor.windows.iter().position(|w| w.id == id)) {
            app.compositor.release_current(seat, i);
        }
    } else {
        return false;
    }
    app.flush_side_effects();
    true
}

pub(super) fn handle_ipc_connection(app: &mut AppData, stream: UnixStream) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    let Ok(cloned) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(cloned).take(MAX_IPC_LINE_BYTES);
    let mut line = String::new();
    match reader.read_line(&mut line) {
        Ok(0) => return,
        Ok(n) if (n as u64) >= MAX_IPC_LINE_BYTES && !line.ends_with('\n') => {
            write_ipc_response(stream, &IpcResponse::err("IPC request exceeds 256 KiB limit"));
            return;
        }
        Err(err) => {
            write_ipc_response(stream, &IpcResponse::err(format!("read error: {err}")));
            return;
        }
        Ok(_) => {}
    }

    let req: IpcRequest = match serde_json::from_str(line.trim()) {
        Ok(req) => req,
        Err(err) => {
            write_ipc_response(stream, &IpcResponse::err(format!("invalid JSON request: {err}")));
            return;
        }
    };

    // Keep inner client state up-to-date before handling any request.
    let _ = app.display.dispatch_clients(&mut app.compositor);

    match req {
        IpcRequest::WaitDetach { id, .. } if app.compositor.find_window(id).is_some_and(|w| w.attached) => {
            app.detach_waiters.push((id, stream));
        }
        IpcRequest::WindowInput { instance: Some(instance), .. }
        | IpcRequest::CaptureWindow { instance: Some(instance), .. } if instance != app.compositor.instance => {
            write_ipc_response(stream, &IpcResponse::err("session restarted during input"));
        }
        IpcRequest::WindowInput {
            instance: _,
            seat,
            id,
            event:
                crate::protocol::WindowInputEvent::PointerClick {
                    x,
                    y,
                    button,
                    count,
                },
        } if app.compositor.find_window(id).is_some_and(|w| w.attached) => {
            // When attached to the host desktop, glide the visual AI cursor to (x, y) first
            // so the user sees where it moves & hovers before the click closes a popup/menu.
            let result = app.compositor.entry_result(seat, id);
            if let Err(err) = app.compositor.inject_seat_input(seat,
                id,
                crate::protocol::WindowInputEvent::PointerMotion { x, y },
            ) {
                write_ipc_response(stream, &IpcResponse::err(format!("{err:#}")));
                return;
            }
            app.flush_side_effects();

            // Concurrent IPC clients can request a short glide after a long one.
            // Keep clicks in request order across the shared pointer seat.
            let arrival = app.compositor.find_window(id).unwrap().cursor_arrival();
            app.attached_click_deadline = arrival.max(app.attached_click_deadline + Duration::from_millis(1));
            let generation = app.compositor.seat_generation(seat);
            let mut stream_opt = Some(stream);
            if let Err(err) = app.loop_handle.insert_source(
                Timer::from_deadline(app.attached_click_deadline),
                move |_, _, app: &mut AppData| {
                    if cancelled(app, seat, generation, &mut stream_opt, None) {
                        return TimeoutAction::Drop;
                    }
                    let res = app.compositor.inject_seat_input(seat,
                        id,
                        crate::protocol::WindowInputEvent::PointerClick {
                            x,
                            y,
                            button,
                            count,
                        },
                    );
                    app.flush_side_effects();
                    if let Some(s) = stream_opt.take() {
                        match res {
                            Ok(()) => write_ipc_response(s, &IpcResponse::ok(result.clone())),
                            Err(err) => {
                                write_ipc_response(s, &IpcResponse::err(format!("{err:#}")))
                            }
                        }
                    }
                    TimeoutAction::Drop
                },
            ) {
                warn!("failed inserting glide-click timer: {err:?}");
                let _ = app.compositor.inject_seat_input(seat,
                    id,
                    crate::protocol::WindowInputEvent::PointerClick {
                        x,
                        y,
                        button,
                        count,
                    },
                );
                app.flush_side_effects();
            }
        }
        IpcRequest::WindowInput {
            instance: _,
            seat,
            id,
            event:
                crate::protocol::WindowInputEvent::PointerDrag {
                    from_x,
                    from_y,
                    to_x,
                    to_y,
                    button,
                    steps,
                    step_delay_ms,
                },
        } => {
            let result = app.compositor.entry_result(seat, id);
            if let Err(err) = app.compositor.inject_seat_input(seat,
                id,
                crate::protocol::WindowInputEvent::PointerButton {
                    x: from_x,
                    y: from_y,
                    button,
                    state: KeyState::Pressed,
                },
            ) {
                write_ipc_response(stream, &IpcResponse::err(format!("{err:#}")));
                return;
            }
            app.compositor.mark_drag_step(id);
            app.flush_side_effects();

            let total_steps = steps.clamp(1, 60);
            let delay = Duration::from_millis(step_delay_ms.clamp(1, 50));
            let mut step = 1u32;
            let generation = app.compositor.seat_generation(seat);
            let mut stream_opt = Some(stream);
            if let Err(err) = app.loop_handle.insert_source(
                Timer::from_duration(delay),
                move |_, _, app: &mut AppData| {
                    if cancelled(app, seat, generation, &mut stream_opt, Some(id)) {
                        return TimeoutAction::Drop;
                    }
                    let t = f64::from(step) / f64::from(total_steps);
                    let cur_x = from_x + (to_x - from_x) * t;
                    let cur_y = from_y + (to_y - from_y) * t;
                    if let Err(err) = app.compositor.inject_seat_input(seat,
                        id,
                        crate::protocol::WindowInputEvent::PointerMotion { x: cur_x, y: cur_y },
                    ) {
                        let _ = app.compositor.inject_seat_input(seat,
                            id,
                            crate::protocol::WindowInputEvent::PointerButton {
                                x: cur_x,
                                y: cur_y,
                                button,
                                state: KeyState::Released,
                            },
                        );
                        app.flush_side_effects();
                        if let Some(s) = stream_opt.take() {
                            write_ipc_response(s, &IpcResponse::err(format!("{err:#}")));
                        }
                        return TimeoutAction::Drop;
                    }
                    app.flush_side_effects();
                    if step >= total_steps {
                        let res = app.compositor.inject_seat_input(seat,
                            id,
                            crate::protocol::WindowInputEvent::PointerButton {
                                x: to_x,
                                y: to_y,
                                button,
                                state: KeyState::Released,
                            },
                        );
                        app.flush_side_effects();
                        if let Some(s) = stream_opt.take() {
                            match res {
                                Ok(()) => write_ipc_response(s, &IpcResponse::ok(result.clone())),
                                Err(err) => {
                                    write_ipc_response(s, &IpcResponse::err(format!("{err:#}")))
                                }
                            }
                        }
                        return TimeoutAction::Drop;
                    }
                    step += 1;
                    TimeoutAction::ToDuration(delay)
                },
            ) {
                let _ = app.compositor.inject_seat_input(seat,
                    id,
                    crate::protocol::WindowInputEvent::PointerButton {
                        x: from_x,
                        y: from_y,
                        button,
                        state: KeyState::Released,
                    },
                );
                app.flush_side_effects();
                warn!("failed inserting window drag timer: {err:?}");
            }
        }
        other => {
            let resp = match handle_sync_request(app, other, &stream) {
                Ok(data) => IpcResponse::ok(data),
                Err(err) => IpcResponse::err(format!("{err:#}")),
            };
            app.flush_side_effects();
            write_ipc_response(stream, &resp);
        }
    }
}

fn record_source(
    app: &mut AppData,
    id: u64,
    path: String,
    size: crate::protocol::CaptureSize,
) -> Result<Option<crate::protocol::Pixels>> {
    if app.compositor.find_window(id).is_none() {
        return Ok(None);
    }
    app.compositor.sample_window(id, size)?
        .map(|frame| app.source.write(id, path, frame))
        .transpose()
}

fn handle_sync_request(app: &mut AppData, req: IpcRequest, stream: &UnixStream) -> Result<IpcData> {
    match req {
        IpcRequest::WaitDetach { id, .. } => {
            app.compositor.find_window(id).with_context(|| format!("window {id} not found"))?;
            Ok(IpcData::Handled)
        }
        IpcRequest::AcquireSeat => app.compositor.acquire_seat(stream.try_clone()?),
        IpcRequest::Seats(command) => app.compositor.manage_seats(command),
        IpcRequest::RecordSource { id, path, size } => Ok(record_source(app, id, path, size)?
            .map_or(IpcData::FramePending, IpcData::RecordPixels)),
        IpcRequest::RecordWindows => Ok(IpcData::RecordWindows(app.compositor.window_infos())),
        IpcRequest::RecordGrid { sources } => {
            anyhow::ensure!(sources.len() <= crate::protocol::GRID_BATCH, "grid batch too large");
            let mut frames = Vec::new();
            for (id, path) in sources {
                let size = crate::protocol::CaptureSize::Video { title: false };
                if let Some(frame) = record_source(app, id, path, size)? {
                    frames.push((id, frame));
                }
            }
            Ok(IpcData::RecordGrid(frames))
        }
        IpcRequest::RecordPoll { after, live } => {
            let state = &mut app.compositor;
            let now = state.start_time.elapsed().as_micros() as u64;
            let (inputs, overlays) = if live {
                let overlays = state
                    .windows
                    .iter()
                    .map(|w| crate::protocol::LiveOverlay {
                        id: w.id,
                        cursor: w.ai_cursor_overlay(),
                        action: w
                            .recent_action()
                            .map(|label| (label.to_owned(), w.action_alpha())),
                    })
                    .collect();
                (Vec::new(), overlays)
            } else {
                (state.recording.poll(after)?, Vec::new())
            };
            Ok(IpcData::RecordPoll {
                now,
                windows: state.window_infos(),
                inputs,
                overlays,
            })
        }
        IpcRequest::StopSession => {
            if std::env::var_os("WAYROOM_NAMED").is_none() {
                bail!("only named sessions can be stopped");
            }
            app.loop_signal.stop();
            Ok(IpcData::Handled)
        }
        IpcRequest::Status => {
            app.reap_children();
            let host_wayland_display = app
                .host
                .as_ref()
                .map(|h| h.host_display.clone())
                .or_else(discover_host_wayland_display);
            Ok(IpcData::Status(DaemonStatus {
                instance: Some(app.compositor.instance),
                wayland_display: app.compositor.socket_name.clone(),
                x11_display: app.compositor.x11_display(),
                host_wayland_display,
                gpu_backend: app.compositor.gpu_backend_name(),
                windows: app.compositor.window_infos(),
                a11y_bus_address: app.a11y_bus.as_ref().map(|b| b.address.clone()),
            }))
        }
        IpcRequest::Spawn {
            command,
            mut env,
            width,
            height,
            mut isolate_dbus,
            preset,
        } => {
            if command.is_empty() {
                bail!("spawn command cannot be empty");
            }
            let custom_config = env.contains_key("XDG_CONFIG_HOME");
            let reduce = env.get("WAYROOM_REDUCE_MOTION").cloned()
                .or_else(|| std::env::var("WAYROOM_REDUCE_MOTION").ok());
            let command = apply_spawn_preset(
                command,
                &mut env,
                &mut isolate_dbus,
                preset.as_deref(),
            );

            let separate = matches!(
                preset.unwrap_or_default().to_ascii_lowercase().as_str(),
                "ephemeral" | "isolated"
            );
            let mut cmd = if separate {
                let mut c = Command::new("dbus-run-session");
                c.arg("--");
                c.args(&command);
                c
            } else {
                let mut c = Command::new(&command[0]);
                c.args(&command[1..]);
                c
            };

            cmd.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .env_remove("WAYLAND_DISPLAY")
                .env_remove("WAYLAND_SOCKET")
                .env_remove("DISPLAY")
                .env_remove("WAYROOM_SOCKET")
                .env_remove("WAYROOM_HOST_WAYLAND_DISPLAY")
                .env_remove("GDK_BACKEND")
                .env_remove("QT_QPA_PLATFORM")
                .env_remove("SDL_VIDEODRIVER")
                .env_remove("NO_AT_BRIDGE")
                .env_remove("GTK_A11Y")
                .env("WAYLAND_DISPLAY", &app.compositor.socket_name)
                .env("XDG_SESSION_TYPE", "wayland")
                .env("GTK_A11Y", "atspi")
                .env("QT_ACCESSIBILITY", "1")
                .env("ACCESSIBILITY_ENABLED", "1");

            if let Some(ref a11y) = app.a11y_bus {
                cmd.env("AT_SPI_BUS_ADDRESS", &a11y.address);
            }

            let x11_display = app.compositor.x11_display();
            if let Some(ref disp) = x11_display {
                cmd.env("DISPLAY", disp);
            }

            // GTK reads the desktop preference via GSettings. Only write
            // inside a fresh profile owned by Wayroom, never the user's config.
            if reduce.as_deref() == Some("1") && !custom_config {
                if separate {
                    if let Some(dir) = env.get("XDG_CONFIG_HOME") {
                        reduced_motion_config(Path::new(dir))?;
                    }
                } else {
                    if app.motion_config.is_none() {
                        let dir = tempfile::tempdir_in(cache_dir())?;
                        reduced_motion_config(dir.path())?;
                        app.motion_config = Some(dir);
                    }
                    cmd.env("XDG_CONFIG_HOME", app.motion_config.as_ref().unwrap().path());
                }
                cmd.env("GSETTINGS_BACKEND", "keyfile");
            }
            for (k, v) in env {
                cmd.env(k, v);
            }

            if (isolate_dbus || std::env::var_os("WAYROOM_NAMED").is_some()) && !separate {
                let running = match app.session_bus.as_mut() {
                    Some(bus) => bus.running()?,
                    None => false,
                };
                if !running {
                    app.session_bus = Some(super::SessionBus::start(
                        &app.compositor.socket_name,
                        x11_display.as_deref(),
                    )?);
                }
                cmd.env_remove("DBUS_STARTER_ADDRESS")
                    .env_remove("DBUS_STARTER_BUS_TYPE")
                    .env(
                        "DBUS_SESSION_BUS_ADDRESS",
                        &app.session_bus.as_ref().unwrap().address,
                    );
            }

            session::child_group(&mut cmd);
            let child = cmd
                .spawn()
                .with_context(|| format!("failed spawning command {:?}", command))?;
            let pid = child.id();
            let size = width.zip(height).map(|(w, h)| (w as i32, h as i32).into());
            app.compositor.pending_headless_spawns.insert(pid, size);
            app.spawned_pgids.push(pid);
            app.children.push(child);

            Ok(IpcData::Spawn(SpawnResult {
                pid,
                wayland_display: app.compositor.socket_name.clone(),
                x11_display,
            }))
        }
        IpcRequest::CaptureWindow { id, path, max_dim, .. } => {
            let cap = app.compositor.capture_window(id, max_dim)?
                .context("window has no renderable elements yet")?;
            write_png_rgba8(Path::new(&path), cap.width, cap.height, &cap.rgba)?;
            Ok(IpcData::Capture(crate::protocol::CaptureResult {
                instance: Some(app.compositor.instance),
                path,
                width: cap.width,
                height: cap.height,
                logical_width: cap.logical_width,
                logical_height: cap.logical_height,
                scale: cap.scale,
                origin_x: cap.origin_x,
                origin_y: cap.origin_y,
            }))
        }
        IpcRequest::WindowElements { .. } => {
            // AT-SPI2 queries must never block the compositor event loop (re-entrant Wayland/D-Bus deadlock).
            // Clients query AT-SPI2 out-of-process using `DaemonStatus.a11y_bus_address` + `WindowInfo.pid`.
            Ok(IpcData::Elements(Vec::new()))
        }
        IpcRequest::WindowInput { seat, id, event, .. } => {
            let result = app.compositor.entry_result(seat, id);
            app.compositor.inject_seat_input(seat, id, event)?;
            Ok(result)
        }
        IpcRequest::WindowResize { id, width, height } => {
            app.compositor.resize_window(id, width, height)?;
            if let Some(host) = app.host.as_mut() {
                if let Some(att) = host.attached.get_mut(&id) {
                    att.width = (width as i32).max(100);
                    att.height = (height as i32).max(100);
                    att.needs_redraw = true;
                }
            }
            Ok(IpcData::Handled)
        }
        IpcRequest::WindowClose { id } => {
            let pgid = app
                .compositor
                .window_infos()
                .into_iter()
                .find(|w| w.id == id)
                .and_then(|w| w.pid)
                .and_then(|pid| app.find_spawned_pgid_for_pid(pid));
            app.compositor.close_window(id)?;
            if let Some(pgid) = pgid {
                let _ = app.loop_handle.insert_source(
                    Timer::from_duration(Duration::from_millis(700)),
                    move |_, _, app: &mut AppData| {
                        let still_has_window = app.compositor.window_infos().into_iter().any(|w| {
                            w.pid
                                .and_then(|p| app.find_spawned_pgid_for_pid(p))
                                == Some(pgid)
                        });
                        if !still_has_window && app.spawned_pgids.contains(&pgid) {
                            unsafe {
                                libc::kill(-(pgid as i32), libc::SIGTERM);
                            }
                            app.spawned_pgids.retain(|&p| p != pgid);
                        }
                        TimeoutAction::Drop
                    },
                );
            }
            Ok(IpcData::Handled)
        }
        IpcRequest::Attach { id, on_host_close } => {
            let (title, app_id, width, height) = {
                let info = app
                    .compositor
                    .window_infos()
                    .into_iter()
                    .find(|w| w.id == id)
                    .with_context(|| format!("window {id} not found"))?;
                (info.title, info.app_id, info.width, info.height)
            };
            let parent_id = app.compositor.window_parent_attached_id(id);
            let (min_sz, max_sz) = app.compositor.window_size_constraints(id);
            app.ensure_host()?.attach_window(
                id,
                title,
                app_id,
                width,
                height,
                on_host_close,
                parent_id,
                min_sz,
                max_sz,
            )?;
            if let Some(win) = app.compositor.find_window_mut(id) {
                win.attached = true;
                win.dirty = true;
            }
            Ok(IpcData::Handled)
        }
        IpcRequest::Detach { id } => {
            if let Some(host) = app.host.as_mut() {
                host.detach_window(id)?;
            }
            if let Some(win) = app.compositor.find_window_mut(id) {
                win.attached = false;
                win.needs_frame_callback = true;
                win.dirty = true;
            }
            app.compositor.on_window_detached(id);
            app.compositor.send_window_frame(id);
            Ok(IpcData::Handled)
        }
    }
}

fn reduced_motion_config(root: &Path) -> Result<()> {
    for (file, settings) in [
        ("glib-2.0/settings/keyfile", "[org/gnome/desktop/interface]\nenable-animations=false\n"),
        ("gtk-4.0/settings.ini", "[Settings]\ngtk-enable-animations=false\n"),
        ("gtk-3.0/settings.ini", "[Settings]\ngtk-enable-animations=false\n"),
    ] {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().unwrap())?;
        std::fs::write(path, settings)?;
    }
    Ok(())
}

fn apply_spawn_preset(
    command: Vec<String>,
    env: &mut std::collections::HashMap<String, String>,
    isolate_dbus: &mut bool,
    preset: Option<&str>,
) -> Vec<String> {
    if command.is_empty() {
        return command;
    }
    let raw_preset = preset.unwrap_or("dbus");
    match raw_preset.to_ascii_lowercase().as_str() {
        "none" | "" => {}
        "dbus" => {
            *isolate_dbus = true;
        }
        "ephemeral" | "isolated" => {
            *isolate_dbus = true;
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let root = cache_dir()
                .join(format!("wayroom-profile-{}-{ts}", std::process::id()))
                .to_string_lossy()
                .into_owned();
            for (var, sub) in [
                ("XDG_CONFIG_HOME", "config"),
                ("XDG_DATA_HOME", "data"),
                ("XDG_CACHE_HOME", "cache"),
                ("XDG_STATE_HOME", "state"),
            ] {
                if !env.contains_key(var) {
                    let dir = format!("{root}/{sub}");
                    let _ = std::fs::create_dir_all(&dir);
                    env.insert(var.to_string(), dir);
                }
            }
        }
        _ => {}
    }
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generic_isolation_presets_have_no_app_hardcoding() {
        for preset in ["none", "dbus", "ephemeral"] {
            let mut env = std::collections::HashMap::new();
            let mut isolated = false;
            let cmd = apply_spawn_preset(vec!["any-app".into()], &mut env, &mut isolated, Some(preset));
            assert_eq!(cmd, ["any-app"]);
            assert_eq!(isolated, preset != "none");
            if preset == "ephemeral" {
                for key in ["XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME"] {
                    assert!(env[key].contains("/wayroom-profile-"));
                }
            } else {
                assert!(env.is_empty());
            }
        }
    }
}
