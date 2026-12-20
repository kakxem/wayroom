use super::*;
use crate::protocol::DaemonStatus;

fn status(instance: Option<DaemonInstance>) -> Result<DaemonStatus> {
    let IpcData::Status(st) = send_ipc_with_autostart(&IpcRequest::Status, instance.is_none())? else {
        bail!("missing status")
    };
    anyhow::ensure!(instance.is_none() || instance == st.instance, "session restarted during input");
    Ok(st)
}

fn parse_key(key: &Value, explicit: Option<&Value>) -> Result<(u32, Modifiers)> {
    let Some((prefix, base)) = key.as_str().and_then(|s| s.rsplit_once('+')) else {
        let modifiers = explicit.cloned().map(serde_json::from_value).transpose()?.unwrap_or_default();
        return Ok((resolve_keycode(key)?, modifiers));
    };
    if explicit.is_some() {
        bail!("use either a shortcut string or the modifiers field");
    }
    let mut mods = Modifiers::default();
    for part in prefix.split('+') {
        match part.trim().to_ascii_lowercase().as_str() {
            "ctrl" => mods.ctrl = true,
            "shift" => mods.shift = true,
            "alt" => mods.alt = true,
            "super" | "logo" => mods.logo = true,
            _ => bail!("invalid shortcut modifier '{part}'"),
        }
    }
    Ok((resolve_keycode(&json!(base))?, mods))
}


const GRID_OPTIONS: &[&str] = &["windows", "adaptive", "active_ms", "cursor", "no_cursor", "no_actions", "no_title", "clean"];

fn capture_schema() -> Value {
    let mut properties = management::record_schema()["inputSchema"]["properties"].take();
    properties.as_object_mut().unwrap().retain(|k, _| GRID_OPTIONS.contains(&k.as_str()) || k == "id");
    properties["path"] = json!({"type":"string", "description":"Local PNG path. Use a new file for a grid."});
    properties["max_dim"] = json!({"type":"integer", "minimum":1, "description":"Single window only. Defaults to 1280."});
    json!({
        "name":"wayroom_capture",
        "description":"Capture a PNG without changing focus. Choose id for a single window with popups and image_px coordinates, or windows (all, active or comma-separated IDs) for a grid overview. Grid options only apply with windows. Use a single-window capture before acting on screenshot coordinates.",
        "inputSchema":{"type":"object", "properties":properties, "additionalProperties":false}
    })
}

pub(super) fn call_mcp_tool(cache: &mut McpSessionCache, name: &str, args: Value) -> Result<Vec<Value>> {
    match name {
        "wayroom_seat" => {
            if args["action"] == "release" { cache.last_focus = None; }
            cache.seats.call(&args)
        },
        "wayroom_session" => management::session(cache, &args),
        "wayroom_record" => cache.management.record(&args),
        "wayroom_observe" => {
            let id=req_u64(&args,"id")?;
            Ok(vec![text_json(&json!({"id":id,"elements":observe(&status(None)?,id,&args)?}))])
        }
        "wayroom_status" => Ok(vec![text_json(&status(None)?)]),
        "wayroom_spawn" => {
            let command: Vec<String> = serde_json::from_value(
                args.get("command")
                    .cloned()
                    .context("wayroom_spawn requires command: string[]")?,
            )?;
            let mut env: HashMap<String, String> = args
                .get("env")
                .cloned()
                .map(serde_json::from_value)
                .transpose()?
                .unwrap_or_default();
            if let Some(v) = args.get("reduce_motion") {
                let on = v.as_bool().context("reduce_motion must be boolean")?;
                env.insert("WAYROOM_REDUCE_MOTION".into(), u8::from(on).to_string());
            }
            let width = opt_u32(&args, "width")?;
            let height = opt_u32(&args, "height")?;
            let isolate_dbus = args
                .get("isolate_dbus")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let preset = args
                .get("preset")
                .and_then(|v| v.as_str())
                .map(ToString::to_string);
            if let Some(p) = preset.as_deref() {
                if !matches!(
                    p.to_ascii_lowercase().as_str(),
                    "none" | "" | "dbus" | "ephemeral" | "isolated"
                ) {
                    bail!("unknown wayroom_spawn preset '{p}' (expected: none, dbus, ephemeral)");
                }
            }
            let wait_ms = args
                .get("wait_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(500)
                .min(30_000);

            let seat = cache.seats.current()?;
            let prev_ids: Vec<_> = cache.seats.status(seat)?.windows.into_iter().map(|w| w.id).collect();

            let IpcData::Spawn(spawn) = cache.seats.send(seat, &IpcRequest::Spawn {
                command,
                env,
                width,
                height,
                isolate_dbus,
                preset,
            })?
            else {
                bail!("unexpected IPC response for Spawn");
            };

            let mut new_windows = Vec::new();
            if wait_ms > 0 {
                let deadline = Instant::now() + Duration::from_millis(wait_ms);
                loop {
                    new_windows = cache.seats.status(seat)?.windows
                        .into_iter()
                        .filter(|w| !prev_ids.contains(&w.id) && w.width > 0 && w.height > 0)
                        .collect();
                    if !new_windows.is_empty() || Instant::now() >= deadline {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }

            Ok(vec![text_json(&json!({
                "spawn": spawn,
                "new_windows": new_windows,
            }))])
        }
        "wayroom_wait_window" => {
            let pid = args.get("pid").and_then(|v| v.as_i64()).map(|p| p as i32);
            let title_contains = args.get("title_contains").and_then(|v| v.as_str());
            let app_id = args.get("app_id").and_then(|v| v.as_str());
            let timeout_ms = args
                .get("timeout_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(5000)
                .min(30_000);
            let deadline = Instant::now() + Duration::from_millis(timeout_ms);

            loop {
                let st = status(None)?;
                let matched = st.windows.iter().find(|w| {
                    w.width > 0
                        && w.height > 0
                        && pid.is_none_or(|p| w.pid == Some(p))
                        && title_contains.is_none_or(|sub| w.title.contains(sub))
                        && app_id.is_none_or(|a| w.app_id == a)
                });
                if let Some(win) = matched.cloned() {
                    return Ok(vec![text_json(&json!({
                        "window": win,
                        "windows": st.windows,
                    }))]);
                }
                if Instant::now() >= deadline {
                    bail!(
                        "timed out after {timeout_ms}ms waiting for matching window (current windows: {:?})",
                        st.windows
                    );
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        "wayroom_capture" => {
            let id = match (args.get("id"), args.get("windows")) {
                (Some(_), None) => Some(req_u64(&args, "id")?),
                (None, Some(_)) => None,
                _ => bail!("supply exactly one of id or windows"),
            };
            let allowed = if id.is_some() { &["id", "max_dim"][..] } else { GRID_OPTIONS };
            for key in args.as_object().context("expected capture options")?.keys() {
                if key != "path" && !allowed.contains(&key.as_str()) {
                    bail!("invalid capture option {key}. Use id with max_dim or windows with grid options");
                }
            }
            let prefix = id.map_or_else(|| "grid".into(), |id| format!("win-{id}"));
            let path = match args.get("path") {
                Some(path) => path.as_str().context("expected PNG path")?.to_owned(),
                None => cache.next_tmp_path(&prefix),
            };
            let path = std::path::absolute(path)?.to_string_lossy().into_owned();
            let Some(id) = id else {
                // A composite has no single image_px transform. Keep the per-window cache intact.
                let mut args = args;
                args["path"] = json!(path);
                let options = crate::record::Options::from_mcp(&args)?;
                let (width, height, windows) = options.grid_snapshot(&management::socket())?;
                return png_content(&path, text_json(&json!({ "path":path,"width":width,"height":height,"windows":windows })));
            };
            let max_dim = Some(opt_u32(&args, "max_dim")?.unwrap_or(1280));
            let IpcData::Capture(cap) = send_ipc(&IpcRequest::CaptureWindow { id, path, max_dim, instance: None })?
            else {
                bail!("unexpected IPC response for CaptureWindow");
            };
            cache.last_window_captures.insert(id, cap.clone());
            capture_to_mcp_content(&cap)
        }
        "wayroom_act" => gesture::Gesture::run(|gesture| {
            let default_id = args.get("id").and_then(|v| v.as_u64());
            let steps = args
                .get("actions")
                .or_else(|| args.get("steps"))
                .and_then(|v| v.as_array())
                .context("missing required array argument: actions")?;
            let seat = match opt_u32(&args, "seat")? {
                Some(id) => id as usize,
                None => cache.seats.current()?,
            };
            gesture.seat = seat;
            let mut pointers = HashMap::new();
            let st = cache.seats.status(seat)?;
            let legacy = st.instance.is_none_or(|i| i.started == 0);
            anyhow::ensure!(seat == 0 || !legacy,
                "restart the Wayroom session before using additional seats");
            if cache.instance != st.instance {
                cache.instance = st.instance;
                cache.last_focus = None;
            }
            gesture.instance = st.instance;
            let mut prev_commit_seqs = HashMap::new();
            for w in st.windows {
                let point = if legacy {
                    w.pointer.filter(|_| !w.cursor_exiting)
                } else {
                    w.seats.iter().find(|p| p.seat == seat).and_then(|p| p.x.zip(p.y))
                };
                if let Some(point) = point {
                    pointers.insert(w.id, point);
                }
                prev_commit_seqs.insert(w.id, w.commit_seq);
            }
            let mut last_id = default_id;
            let mut executed = 0usize;
            for (idx, step) in steps.iter().enumerate() {
                let action = step
                    .get("action")
                    .and_then(|v| v.as_str())
                    .with_context(|| format!("actions[{idx}] missing 'action'"))?;
                if matches!(action, "wait" | "wait_ms" | "sleep") {
                    let ms = step
                        .get("ms")
                        .or_else(|| step.get("wait_ms"))
                        .and_then(|v| v.as_u64())
                        .unwrap_or(100)
                        .min(30_000);
                    if ms > 0 {
                        std::thread::sleep(Duration::from_millis(ms));
                    }
                    executed += 1;
                    continue;
                }
                let id = step
                    .get("id")
                    .and_then(|v| v.as_u64())
                    .or(default_id)
                    .with_context(|| format!("actions[{idx}] ('{action}') missing window 'id'"))?;
                if gesture.id != id {
                    if let Some(point) = gesture.point { pointers.insert(gesture.id, point); }
                }
                gesture.target(id)?;
                if gesture.point.is_none() { gesture.point = pointers.remove(&id); }
                if gesture.button.is_some() && matches!(action, "click" | "drag" | "scroll") {
                    bail!("release the mouse button first");
                }
                last_id = Some(id);
                match action {
                    "wait_for" | "expect" => {
                        let timeout=if action=="expect"{0}else{step["timeout_ms"].as_u64().unwrap_or(5000).min(30000)};
                        let end=Instant::now()+Duration::from_millis(timeout);
                        loop{
                            if condition_met(&status(gesture.instance)?,id,step)? { break; }
                            if Instant::now()>=end{bail!("actions[{idx}] condition not met in window {id}")}
                            std::thread::sleep(Duration::from_millis(80));
                        }
                    }
                    "click" => {
                        let (lx, ly) = if step.get("ref").is_some(){
                            let elements=observe(&status(gesture.instance)?,id,&json!({"ref":step["ref"]}))?;
                            let e=elements.iter().find(|e|Some(e.reference.as_str())==step["ref"].as_str()).context("unknown or stale reference; observe again")?;
                            if !e.enabled {bail!("disabled control")}
                            let [x,y,w,h]=e.rect;
                            (x as f64+w as f64/2.,y as f64+h as f64/2.)
                        }else{map_window_coords(cache, id, step)?};
                        gesture.point = Some((lx,ly));
                        let button = parse_button(step)?;
                        let count = opt_u32(step, "count")?.unwrap_or(1);
                        ensure_window_focus_settled(cache, gesture, lx, ly)?;
                        gesture.send(WindowInputEvent::PointerClick {
                            x: lx,
                            y: ly,
                            button,
                            count,
                        })?;
                    }
                    "move" => gesture.motion(step, map_window_coords(cache,id,step)?)?,
                    "mouse_down" | "mouse_up" => {
                        let point = if step.get("x").is_some() || step.get("y").is_some() {
                            Some(map_window_coords(cache, id, step)?)
                        } else { None };
                        gesture.mouse(parse_button(step)?, action == "mouse_down", point)?;
                    }
                    "key_down" | "key_up" => {
                        let code = resolve_keycode(&step["key"])?;
                        if code > 767 { bail!("invalid evdev keycode"); }
                        gesture.key(code, action == "key_down")?;
                    }
                    "drag" => {
                        let (fx, fy) =
                            map_window_coords_xy(cache, id, step, "from_x", "from_y")?;
                        let (tx, ty) = map_window_coords_xy(cache, id, step, "to_x", "to_y")?;
                        let button = parse_button(step)?;
                        gesture.point = Some((tx,ty));
                        let drag_steps = opt_u32(step, "steps")?.unwrap_or(12);
                        let step_delay_ms = step
                            .get("step_delay_ms")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(12);
                        ensure_window_focus_settled(cache, gesture, fx, fy)?;
                        gesture.send(WindowInputEvent::PointerDrag {
                            from_x: fx,
                            from_y: fy,
                            to_x: tx,
                            to_y: ty,
                            button,
                            steps: drag_steps,
                            step_delay_ms,
                        })?;
                    }
                    "scroll" => {
                        let (lx, ly) = map_window_coords(cache, id, step)?;
                        gesture.point = Some((lx,ly));
                        let dx = step.get("dx").and_then(|v| v.as_f64()).unwrap_or(0.0);
                        let dy = step.get("dy").and_then(|v| v.as_f64()).unwrap_or(0.0);
                        gesture.send(WindowInputEvent::PointerScroll { x: lx, y: ly, dx, dy })?;
                    }
                    "key" => {
                        let key_val = step
                            .get("key")
                            .with_context(|| format!("actions[{idx}] missing 'key'"))?;
                        let (keycode, modifiers) = parse_key(key_val, step.get("modifiers"))?;
                        if keycode > 767 { bail!("invalid evdev keycode"); }
                        if gesture.keys.contains(&keycode)
                            || (!gesture.keys.is_empty() && modifiers != Modifiers::default())
                        {
                            bail!("key conflicts with held keys");
                        }
                        gesture.send(WindowInputEvent::KeyCombo { keycode, modifiers })?;
                    }
                    "type" => {
                        if !gesture.keys.is_empty() { bail!("release held keys before typing text"); }
                        let text = step
                            .get("text")
                            .and_then(|v| v.as_str())
                            .with_context(|| format!("actions[{idx}] missing 'text'"))?
                            .to_string();
                        let submit = step.get("submit").and_then(|v| v.as_bool()).unwrap_or(false);
                        gesture.send(WindowInputEvent::TypeText { text, submit })?;
                    }
                    other => bail!("actions[{idx}] unknown wayroom_act action: '{other}'"),
                }
                if !matches!(action, "wait_for" | "expect") {
                    cache.last_focus = Some((seat, id));
                }
                executed += 1;
            }

            gesture.release()?;
            let want_capture = args
                .get("capture")
                .and_then(|v| v.as_bool())
                .unwrap_or(true)
                && args.get("capture_after_ms").and_then(|v| v.as_u64()) != Some(0);
            let include_elements = args
                .get("include_elements")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

            if want_capture || include_elements {
                if let Some(cap_id) = last_id {
                    if let Some(delay_ms) = args
                        .get("capture_after_ms")
                        .and_then(|v| v.as_u64())
                        .filter(|&ms| ms > 0)
                    {
                        std::thread::sleep(Duration::from_millis(delay_ms.min(5000)));
                    } else {
                        // Smart frame-commit wait: return as soon as the app commits a new frame (+55ms settle), max 280ms.
                        let prev_seq = prev_commit_seqs.get(&cap_id).copied().unwrap_or(0);
                        let deadline = Instant::now() + Duration::from_millis(280);
                        while Instant::now() < deadline {
                            if status(gesture.instance)?.windows.iter().any(|w| w.id == cap_id && w.commit_seq != prev_seq) {
                                std::thread::sleep(Duration::from_millis(55));
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(15));
                        }
                    }
                }
            }

            let st = status(gesture.instance)?;
            let win_state = last_id.and_then(|id| st.windows.into_iter().find(|w| w.id == id));
            let a11y_addr = st.a11y_bus_address;
            // Query AT-SPI2 out-of-process from the MCP server (never inside the compositor daemon
            // thread) so GTK4/Wayland popups can never deadlock waiting on the compositor!
            let elements = if include_elements {
                match (win_state.as_ref().and_then(|w| w.pid), a11y_addr.as_deref()) {
                    (Some(pid), Some(addr)) => crate::compositor::a11y::query_elements_for_pid(addr, pid, &win_state.as_ref().unwrap().title, win_state.as_ref().unwrap().id, 45, |_|true),
                    _ => Vec::new(),
                }
            } else {
                Vec::new()
            };
            let mut summary = if let Some(ref w) = win_state {
                let mut obj = json!({
                    "ok": true,
                    "executed": executed,
                    "window_id": w.id,
                    "popup_count": w.popup_count,
                    "popup_rects": w.popups,
                });
                if !elements.is_empty() {
                    obj["elements_coord_space"] = json!("logical");
                    obj["elements"] = json!(elements);
                }
                obj
            } else {
                json!({ "ok": true, "executed": executed })
            };
            if cache.seats.automatic { summary["seat"] = json!(seat); }
            if !gesture.warnings.is_empty() {
                summary["warnings"] = json!(gesture.warnings);
            }
            let mut content = vec![text_json(&summary)];
            if want_capture {
                if let Some(cap_id) = last_id {
                    let path = args
                        .get("path")
                        .and_then(|v| v.as_str())
                        .map(ToString::to_string)
                        .unwrap_or_else(|| cache.next_tmp_path(&format!("win-{cap_id}")));
                    let max_dim = Some(opt_u32(&args, "max_dim")?.unwrap_or(1280));
                    match send_ipc_with_autostart(&IpcRequest::CaptureWindow {
                        instance: gesture.instance,
                        id: cap_id,
                        path,
                        max_dim,
                    }, false) {
                        Ok(IpcData::Capture(cap)) => {
                            anyhow::ensure!(cap.instance == gesture.instance, "session restarted during capture");
                            cache.last_window_captures.insert(cap_id, cap.clone());
                            content.extend(capture_to_mcp_content(&cap)?);
                        }
                        Ok(_) => {}
                        Err(err) => {
                            status(gesture.instance)?;
                            content.push(text_json(&json!({ "capture_error": format!("{err:#}") })));
                        }
                    }
                }
            }
            Ok(content)
        }),
        "wayroom_resize" => {
            let id = req_u64(&args, "id")?;
            let width = req_u32(&args, "width")?;
            let height = req_u32(&args, "height")?;
            send_ipc(&IpcRequest::WindowResize { id, width, height })?;
            cache.last_window_captures.remove(&id);
            let mut content = vec![text_json(&json!({ "ok": true, "width": width, "height": height }))];
            maybe_capture_after(cache, id, &args, &mut content)?;
            Ok(content)
        }
        "wayroom_close" => {
            let id = req_u64(&args, "id")?;
            send_ipc(&IpcRequest::WindowClose { id })?;
            cache.last_window_captures.remove(&id);
            if cache.last_focus.is_some_and(|(_, window)| window == id) {
                cache.last_focus = None;
            }
            Ok(vec![text_json(&json!({ "ok": true }))])
        }
        "wayroom_attach" => {
            let id = req_u64(&args, "id")?;
            let on_host_close = match args.get("on_host_close").and_then(|v| v.as_str()) {
                Some("Close") | Some("close") => AttachCloseAction::Close,
                _ => AttachCloseAction::Detach,
            };
            send_ipc(&IpcRequest::Attach { id, on_host_close })?;
            Ok(vec![text_json(&json!({ "ok": true, "attached": true, "id": id }))])
        }
        "wayroom_wait_for_detach" => {
            let id = req_u64(&args, "id")?;
            let timeout_ms = opt_u32(&args, "timeout_ms")?.unwrap_or(60_000);
            anyhow::ensure!((1..=3_600_000).contains(&timeout_ms), "timeout_ms must be 1..3600000");
            send_ipc_with_autostart(&IpcRequest::WaitDetach { id, timeout_ms }, false)?;
            cache.last_window_captures.remove(&id);
            cache.last_focus = None;
            Ok(vec![text_json(&json!({ "ok": true, "attached": false, "id": id }))])
        }
        "wayroom_detach" => {
            let id = req_u64(&args, "id")?;
            send_ipc(&IpcRequest::Detach { id })?;
            Ok(vec![text_json(&json!({ "ok": true, "attached": false, "id": id }))])
        }
        other => bail!("unknown tool: {other}"),
    }
}


pub(super) fn mcp_tool_definitions() -> Value {
    let modifiers_schema = json!({
        "type": "object",
        "properties": {
            "ctrl": { "type": "boolean" },
            "shift": { "type": "boolean" },
            "alt": { "type": "boolean" },
            "logo": { "type": "boolean" }
        }
    });
    let button_schema = json!({
        "type": "string",
        "enum": ["Left", "Right", "Middle", "Back", "Forward"],
        "default": "Left"
    });
    let coord_space_schema = json!({
        "type": "string",
        "enum": ["image_px", "logical"],
        "default": "image_px",
        "description": "Coordinate space for x/y ('image_px' scales from latest capture pixels; 'logical' uses raw compositor logical units)."
    });

    json!([
        management::session_schema(),
        seats::schema(),
        management::record_schema(),
        {"name":"wayroom_observe","description":"Read AT-SPI controls. Combine exact name, role, enabled and case-sensitive text substring filters. Pass ref to click.","inputSchema":{"type":"object","properties":{"id":{"type":"integer"},"name":{"type":"string"},"text":{"type":"string","minLength":1},"role":{"type":"string"},"enabled":{"type":"boolean"}},"required":["id"]}},
        {
            "name": "wayroom_status",
            "description": "Inspect wayroom daemon status, inner Wayland/XWayland sockets, GPU backend, and all managed windows.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "wayroom_spawn",
            "description": "Launch an app inside the Wayroom compositor with clean inner WAYLAND_DISPLAY and XWayland DISPLAY (without stealing host focus).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "command": { "type": "array", "items": { "type": "string" } },
                    "reduce_motion": {"type":"boolean","description":"Use a temporary GTK configuration with animations disabled."},
                    "env": { "type": "object", "additionalProperties": { "type": "string" } },
                    "width": { "type": "integer", "minimum": 100 },
                    "height": { "type": "integer", "minimum": 100 },
                    "isolate_dbus": { "type": "boolean", "default": false, "description": "Use the shared private Wayroom bus even with preset none." },
                    "preset": { "type": "string", "enum": ["none", "dbus", "ephemeral"], "default": "dbus", "description": "dbus shares a private session across Wayroom apps (default), none inherits the host bus, ephemeral creates a separate bus and temporary XDG profile." },
                    "wait_ms": { "type": "integer", "default": 500, "description": "Wait up to N ms for a new window to map and report it." }
                },
                "required": ["command"]
            }
        },
        {
            "name": "wayroom_wait_window",
            "description": "Wait until a window matching pid/title_contains/app_id maps inside Wayroom with non-zero dimensions.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pid": { "type": "integer" },
                    "title_contains": { "type": "string" },
                    "app_id": { "type": "string" },
                    "timeout_ms": { "type": "integer", "default": 5000 }
                }
            }
        },
        capture_schema(),
        {
            "name": "wayroom_act",
            "description": "Execute one or more actions (click, move, drag, scroll, key, type, wait, mouse_down/up, key_down/up. Pair presses in one call on one window. Unreleased inputs are released at batch end) inside isolated compositor windows in a single call. Returns updated PNG capture + popup_count/popup_rects by default (set capture=false or capture_after_ms=0 to skip).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "seat": {"type":"integer","minimum":0,"maximum":31,"description":"Override the connection seat for this batch."},
                    "id": { "type": "integer", "description": "Default target window ID for actions that omit 'id'." },
                    "actions": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "action": { "type": "string", "enum": ["click", "move", "mouse_down", "mouse_up", "key_down", "key_up", "drag", "scroll", "key", "type", "wait","wait_for","expect"] },
                                "id": { "type": "integer" },
                                "x": { "type": "number" },
                                "y": { "type": "number" },
                                "ref":{"type":"string","description":"Element reference from observe for click or wait_for/expect"},
                                "role":{"type":"string"},
                                "name":{"type":"string"},
                                "enabled":{"type":"boolean"},
                                "timeout_ms":{"type":"integer"},
                                "popup_count":{"type":"integer","minimum":0},
                                "from_x": { "type": "number" },
                                "from_y": { "type": "number" },
                                "to_x": { "type": "number" },
                                "to_y": { "type": "number" },
                                "button": button_schema,
                                "count": { "type": "integer", "default": 1 },
                                "steps": { "type": "integer", "minimum":1, "maximum":60, "description":"Real pointer steps from current position. Default 1 for move, 12 for drag." },
                                "step_delay_ms": { "type": "integer", "default": 12 },
                                "dx": { "type": "number" },
                                "dy": { "type": "number" },
                                "key": { "description": "For key, use Ctrl+Shift+S or a single key with modifiers. For key_down and key_up use one key only.", "oneOf": [{ "type": "string" }, { "type": "integer" }] },
                                "modifiers": modifiers_schema,
                                "text": { "type": "string" },
                                "submit": { "type": "boolean" },
                                "ms": { "type": "integer", "description": "Wait duration in milliseconds for action='wait'." },
                                "coord_space": coord_space_schema
                            },
                            "required": ["action"]
                        }
                    },
                    "capture": { "type": "boolean", "default": true, "description": "Return an updated PNG capture after actions (default true; waits smartly for next surface commit)." },
                    "capture_after_ms": { "type": "integer", "description": "Override smart commit-wait with a fixed delay (ms); set 0 to disable capture." },
                    "include_elements": { "type": "boolean", "default": false, "description": "Include visible AT-SPI2 accessible elements (name, role, enabled, logical rect [x,y,w,h]) in the JSON response when available." },
                    "max_dim": { "type": "integer", "default": 1280 }
                },
                "required": ["actions"]
            }
        },
        {
            "name": "wayroom_resize",
            "description": "Resize a Wayroom window logically.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "integer" },
                    "width": { "type": "integer", "minimum": 100 },
                    "height": { "type": "integer", "minimum": 100 },
                    "capture_after_ms": { "type": "integer" }
                },
                "required": ["id", "width", "height"]
            }
        },
        {
            "name": "wayroom_close",
            "description": "Request closing a Wayroom window.",
            "inputSchema": {
                "type": "object",
                "properties": { "id": { "type": "integer" } },
                "required": ["id"]
            }
        },
        {
            "name": "wayroom_attach",
            "description": "Promote a live sandbox window onto the user's host Wayland desktop as a native interactive window without restarting the app.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "integer" },
                    "on_host_close": { "type": "string", "enum": ["Detach", "Close"], "default": "Detach" }
                },
                "required": ["id"]
            }
        },
        {
            "name": "wayroom_wait_for_detach",
            "description": "Wait for the user to return an attached window. Already detached returns immediately. Closure or timeout is an error. Capture again before resuming input.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "integer" },
                    "timeout_ms": { "type": "integer", "minimum": 1, "maximum": 3600000, "default": 60000 }
                },
                "required": ["id"]
            }
        },
        {
            "name": "wayroom_detach",
            "description": "Pull an attached window back off the user's host desktop into the background headless compositor without killing or resetting the app.",
            "inputSchema": {
                "type": "object",
                "properties": { "id": { "type": "integer" } },
                "required": ["id"]
            }
        }
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcut_strings_match_explicit_modifiers() {
        let shortcut = parse_key(&json!("Ctrl+Shift+S"), None).unwrap();
        assert_eq!(shortcut, parse_key(&json!("s"), Some(&json!({"ctrl":true,"shift":true}))).unwrap());
        assert_eq!(shortcut.0, 31);
        assert!(parse_key(&json!("Super + E"), None).unwrap().1.logo);
        assert!(parse_key(&json!("Ctrl+L"), Some(&json!({"alt":true}))).is_err());
        assert!(parse_key(&json!("Unknown+L"), None).is_err());
        assert!(parse_key(&json!("Ctrl+"), None).is_err());
    }

    #[test]
    fn map_window_coords_applies_negative_csd_origin() {
        let mut cache = McpSessionCache::default();
        cache.last_window_captures.insert(
            1,
            CaptureResult {
                instance: None,
                path: "/tmp/test.png".into(),
                width: 620,
                height: 420,
                logical_width: 1240.0,
                logical_height: 840.0,
                scale: 1.0,
                origin_x: -20.0,
                origin_y: -20.0,
            },
        );
        // Pixel (10, 10) in half-scaled PNG => (20, 20) in bounds => (0, 0) in window geometry!
        let (lx, ly) = map_window_coords(&cache, 1, &json!({ "x": 10.0, "y": 10.0 })).unwrap();
        assert!((lx - 0.0).abs() < 1e-6, "expected 0.0, got {lx}");
        assert!((ly - 0.0).abs() < 1e-6, "expected 0.0, got {ly}");

        // Pixel (50, 250) in half-scaled PNG => (100, 500) in bounds => (80, 480) in window geometry!
        let (lx2, ly2) = map_window_coords(&cache, 1, &json!({ "x": 50.0, "y": 250.0 })).unwrap();
        assert!((lx2 - 80.0).abs() < 1e-6, "expected 80.0, got {lx2}");
        assert!((ly2 - 480.0).abs() < 1e-6, "expected 480.0, got {ly2}");
    }
}

fn observe(st:&DaemonStatus, id:u64, selector:&Value)->Result<Vec<crate::protocol::AccessibleElement>>{
    let w=st.windows.iter().find(|w|w.id==id).context("unknown window")?;
    Ok(crate::compositor::a11y::query_elements_for_pid(st.a11y_bus_address.as_deref().context("no AT-SPI bus")?,w.pid.context("missing pid")?,&w.title,id,150,|e|matches_element(e,selector)))
}
fn matches_element(e:&crate::protocol::AccessibleElement,s:&Value)->bool{
    s.get("ref").is_none_or(|v|v==&e.reference)
    && s.get("name").is_none_or(|v|v==&e.name)
    && s.get("role").is_none_or(|v|v==&e.role)
    && s.get("enabled").is_none_or(|v|v==e.enabled)
    && s.get("text").is_none_or(|v|v.as_str().is_some_and(|t|!t.is_empty()&&e.name.contains(t)))
}

fn condition_met(st:&DaemonStatus,id:u64,s:&Value)->Result<bool>{
    if let Some(count)=s.get("popup_count"){
        let w=st.windows.iter().find(|w|w.id==id).context("unknown window")?;
        if count.as_u64()!=Some(w.popup_count as u64){return Ok(false)}
        if !["ref","name","text","role","enabled"].iter().any(|k|s.get(k).is_some()){return Ok(true)}
    }
    if !["ref","name","text","role","enabled"].iter().any(|k|s.get(k).is_some()){bail!("missing condition")}
    Ok(!observe(st,id,s)?.is_empty())
}
