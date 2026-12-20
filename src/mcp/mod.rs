mod gesture;
mod tools;
mod management;
mod seats;

use tools::{call_mcp_tool, mcp_tool_definitions};

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::protocol::{
    default_ipc_socket_path, resolve_keycode, AttachCloseAction, CaptureResult, DaemonInstance, IpcData,
    IpcRequest, IpcResponse, Modifiers, PointerButton, WindowInputEvent,
};

#[derive(Default)]
struct McpSessionCache {
    seats: seats::Seats,
    instance: Option<DaemonInstance>,
    last_window_captures: HashMap<u64, CaptureResult>,
    last_focus: Option<(usize, u64)>,
    next_capture_seq: u64,
    management: management::Management,
}

impl McpSessionCache {
    fn next_tmp_path(&mut self, prefix: &str) -> String {
        self.next_capture_seq += 1;
        crate::protocol::cache_dir()
            .join(format!(
                "wayroom-{prefix}-{}-{}.png",
                std::process::id(),
                self.next_capture_seq
            ))
            .to_string_lossy()
            .into_owned()
    }
}

pub(crate) fn seat_id() -> Result<usize> {
    match std::env::var("WAYROOM_SEAT") {
        Ok(value) => value.parse().context("WAYROOM_SEAT must be a seat number"),
        Err(_) => Ok(0),
    }
}

pub fn send_ipc(req: &IpcRequest) -> Result<IpcData> {
    send_ipc_with_autostart(req, true)
}

pub fn send_ipc_with_autostart(req: &IpcRequest, auto_start: bool) -> Result<IpcData> {
    ipc_at(&management::socket(), req, auto_start)
}

pub(crate) fn ipc_at(sock: &std::path::Path, req: &IpcRequest, auto_start: bool) -> Result<IpcData> {
    request(sock, req, auto_start, None).map(|(data, _)| data)
}

pub(crate) fn disconnected(stream: &UnixStream) -> bool {
    use rustix::event::{poll, PollFd, PollFlags, Timespec};
    // Poll only for hangup/errors. Clients may close their write half while
    // waiting for a delayed reply, which also makes the socket readable.
    let mut fds = [PollFd::new(stream, PollFlags::empty())];
    matches!(poll(&mut fds, Some(&Timespec::default())), Ok(1))
}

fn peer(stream: &UnixStream) -> Result<rustix::process::Pid> {
    Ok(rustix::net::sockopt::socket_peercred(stream)?.pid)
}

fn request(sock: &std::path::Path, req: &IpcRequest, auto_start: bool, lease: Option<&UnixStream>) -> Result<(IpcData, UnixStream)> {
    let stream = match UnixStream::connect(sock) {
        Ok(s) => s,
        Err(_) if auto_start && lease.is_none() => {
            spawn_detached_daemon(sock)?;
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match UnixStream::connect(sock) {
                    Ok(s) => break s,
                    Err(err) => {
                        if Instant::now() >= deadline {
                            return Err(err).with_context(|| {
                                format!(
                                    "timed out waiting for wayroom daemon at {}",
                                    sock.display()
                                )
                            });
                        }
                        std::thread::sleep(Duration::from_millis(30));
                    }
                }
            }
        }
        Err(err) => {
            return Err(err).with_context(|| {
                format!("failed connecting to wayroom IPC socket {}", sock.display())
            });
        }
    };

    stream.set_read_timeout(Some(match req {
        IpcRequest::WaitDetach { timeout_ms, .. } => Duration::from_millis((*timeout_ms).into()),
        _ => Duration::from_secs(15),
    }))?;
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    // A restart can reuse a seat ID even before the batch reads its first status.
    if let Some(lease) = lease {
        anyhow::ensure!(!disconnected(lease) && peer(lease)? == peer(&stream)?, "session restarted after seat acquisition");
    }
    if let IpcRequest::WindowInput { instance: Some(id), .. }
        | IpcRequest::CaptureWindow { instance: Some(id), .. } = req
    {
        anyhow::ensure!(id.peer == Some(peer(&stream)?),
            "session restarted during input");
    }
    let mut line = serde_json::to_string(req)?;
    line.push('\n');
    let mut writer = stream.try_clone()?;
    writer.write_all(line.as_bytes())?;
    writer.flush()?;

    let mut reader = BufReader::new(stream);
    let mut resp_line = String::new();
    let n = match reader.read_line(&mut resp_line) {
        Err(err) if matches!(req, IpcRequest::WaitDetach { .. })
            && matches!(err.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock) =>
            bail!("timed out waiting for detach"),
        result => result?,
    };
    if n == 0 {
        bail!("wayroom daemon closed IPC connection without response");
    }

    let resp: IpcResponse = serde_json::from_str(resp_line.trim())
        .with_context(|| format!("invalid IPC JSON response: {}", resp_line.trim()))?;
    match resp {
        IpcResponse::Ok { mut result, .. } => {
            let instance = match &mut result {
                IpcData::Status(st) => &mut st.instance,
                IpcData::Capture(cap) => &mut cap.instance,
                _ => return Ok((result, writer)),
            };
            instance.get_or_insert_default().peer = Some(peer(&writer)?);
            Ok((result, writer))
        }
        IpcResponse::Err { ok: _, error } => bail!("{error}"),
    }
}

fn spawn_detached_daemon(sock: &std::path::Path) -> Result<()> {
    let exe = std::env::current_exe().context("failed resolving current executable path")?;
    let mut cmd = Command::new(exe);
    if sock != default_ipc_socket_path() {
        cmd.env("WAYROOM_SOCKET", sock).env("WAYROOM_NAMED", "1");
    }
    cmd.arg("daemon")
        .env("XDG_RUNTIME_DIR", crate::protocol::runtime_dir())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Put daemon into its own process group so MCP stdin EOF / SIGINT does not kill it unintentionally.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = cmd
        .spawn()
        .context("failed auto-spawning detached wayroom daemon")?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[derive(Deserialize)]
struct JsonRpcRequest {
    #[allow(dead_code)]
    jsonrpc: String,
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Option<Value>,
}

#[derive(Serialize)]
struct JsonRpcResponse {
    jsonrpc: &'static str,
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<JsonRpcError>,
}

#[derive(Serialize)]
struct JsonRpcError {
    code: i32,
    message: String,
}

pub fn run_mcp() -> Result<()> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = stdout.lock();
    let mut cache = McpSessionCache::default();
    cache.seats.automatic = std::env::var_os("WAYROOM_SEAT").is_none();

    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let req: JsonRpcRequest = match serde_json::from_str(trimmed) {
            Ok(r) => r,
            Err(err) => {
                let err_resp = JsonRpcResponse {
                    jsonrpc: "2.0",
                    id: Value::Null,
                    result: None,
                    error: Some(JsonRpcError {
                        code: -32700,
                        message: format!("parse error: {err}"),
                    }),
                };
                serde_json::to_writer(&mut writer, &err_resp)?;
                writer.write_all(b"\n")?;
                writer.flush()?;
                continue;
            }
        };

        let Some(id) = req.id.clone() else {
            // JSON-RPC notification (e.g., notifications/initialized): do not write a response.
            continue;
        };

        let resp = match dispatch_mcp_method(&mut cache, &req.method, req.params.unwrap_or(json!({})))
        {
            Ok(result) => JsonRpcResponse {
                jsonrpc: "2.0",
                id,
                result: Some(result),
                error: None,
            },
            Err(err) => JsonRpcResponse {
                jsonrpc: "2.0",
                id,
                result: None,
                error: Some(JsonRpcError {
                    code: -32000,
                    message: format!("{err:#}"),
                }),
            },
        };

        serde_json::to_writer(&mut writer, &resp)?;
        writer.write_all(b"\n")?;
        writer.flush()?;
    }

    Ok(())
}

fn dispatch_mcp_method(cache: &mut McpSessionCache, method: &str, params: Value) -> Result<Value> {
    match method {
        "initialize" => {
            let client_ver = params
                .get("protocolVersion")
                .and_then(|v| v.as_str())
                .unwrap_or("2024-11-05");
            Ok(json!({
                "protocolVersion": client_ver,
                "capabilities": {
                    "tools": {}
                },
                "serverInfo": {
                    "name": "wayroom",
                    "version": env!("CARGO_PKG_VERSION"),
                },
                "instructions": "Wayroom runs Linux apps in the background. Check window IDs with wayroom_status. Keep windows detached unless asked to show them. Use wayroom_capture with id for a window and image_px actions, or windows for a grid overview. Use a filtered wayroom_observe for a known named control, especially for repeated tasks or changing layouts. Click a ref only for one unambiguous enabled match. On missing, ambiguous, stale or failed results, take a fresh screenshot immediately. Check the effect before retrying an action. If accessibility fails in this view, continue visually. wayroom_act returns a PNG by default. Use image_px for screenshot coordinates, capture=false to skip the PNG, and include_elements=true to request accessibility data. Use wayroom_seat to name your automatic seat or create additional seats for a shared connection. Use wayroom_session to manage named sessions and wayroom_record to start, check or stop an MP4 in the selected session. Sessions share user files."
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": mcp_tool_definitions() })),
        "tools/call" => {
            let name = params
                .get("name")
                .and_then(|v| v.as_str())
                .context("missing tools/call params.name")?;
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            match call_mcp_tool(cache, name, args) {
                Ok(content) => Ok(json!({
                    "content": content,
                    "isError": false
                })),
                Err(err) => Ok(json!({
                    "content": [{ "type": "text", "text": format!("error: {err:#}") }],
                    "isError": true
                })),
            }
        }
        other => bail!("unsupported MCP method: {other}"),
    }
}


/// When jumping to a window that wasn't the last focused target before clicking/dragging,
/// focus it cleanly via PointerMotion + 60ms settle so GTK4/Qt/Electron processes
/// wl_keyboard.enter & wl_pointer.enter before a right-click or drag lands.
fn ensure_window_focus_settled(
    cache: &McpSessionCache,
    gesture: &mut gesture::Gesture,
    lx: f64,
    ly: f64,
) -> Result<()> {
    if cache.last_focus != Some((gesture.seat, gesture.id)) {
        gesture.send(WindowInputEvent::PointerMotion { x: lx, y: ly })?;
        std::thread::sleep(Duration::from_millis(60));
    }
    Ok(())
}

fn maybe_capture_after(
    cache: &mut McpSessionCache,
    id: u64,
    args: &Value,
    content: &mut Vec<Value>,
) -> Result<()> {
    let Some(delay_ms) = args.get("capture_after_ms").and_then(|v| v.as_u64()) else {
        return Ok(());
    };
    if delay_ms > 0 {
        std::thread::sleep(Duration::from_millis(delay_ms.min(5000)));
    }
    let path = cache.next_tmp_path(&format!("win-{id}"));
    let max_dim = Some(opt_u32(args, "max_dim")?.unwrap_or(1280));
    let IpcData::Capture(cap) = send_ipc(&IpcRequest::CaptureWindow { id, path, max_dim, instance: None })? else {
        bail!("unexpected IPC response for auto CaptureWindow");
    };
    cache.last_window_captures.insert(id, cap.clone());
    content.extend(capture_to_mcp_content(&cap)?);
    Ok(())
}

fn capture_to_mcp_content(cap: &CaptureResult) -> Result<Vec<Value>> {
    png_content(&cap.path, text_json(cap))
}

fn png_content(path: &str, metadata: Value) -> Result<Vec<Value>> {
    let bytes = std::fs::read(path)
        .with_context(|| format!("failed reading captured PNG at {path}"))?;
    let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
    Ok(vec![
        metadata,
        json!({
            "type": "image",
            "data": b64,
            "mimeType": "image/png"
        }),
    ])
}

fn text_json<T: Serialize>(v: &T) -> Value {
    json!({
        "type": "text",
        "text": serde_json::to_string(v).unwrap_or_default()
    })
}

fn req_u64(args: &Value, key: &str) -> Result<u64> {
    args.get(key)
        .and_then(|v| v.as_u64())
        .with_context(|| format!("missing or invalid integer argument: {key}"))
}

fn req_u32(args: &Value, key: &str) -> Result<u32> {
    let v = req_u64(args, key)?;
    u32::try_from(v).with_context(|| format!("argument out of u32 range: {key}"))
}

fn opt_u32(args: &Value, key: &str) -> Result<Option<u32>> {
    args.get(key)
        .map(|v| {
            let n = v
                .as_u64()
                .with_context(|| format!("invalid integer argument: {key}"))?;
            u32::try_from(n).with_context(|| format!("argument out of u32 range: {key}"))
        })
        .transpose()
}

fn req_f64(args: &Value, key: &str) -> Result<f64> {
    args.get(key)
        .and_then(|v| v.as_f64())
        .with_context(|| format!("missing or invalid number argument: {key}"))
}

fn parse_button(args: &Value) -> Result<PointerButton> {
    match args.get("button").and_then(|v| v.as_str()) {
        Some(s) => PointerButton::from_str_opt(s),
        None => Ok(PointerButton::Left),
    }
}

fn map_window_coords(cache: &McpSessionCache, id: u64, args: &Value) -> Result<(f64, f64)> {
    map_window_coords_xy(cache, id, args, "x", "y")
}

fn map_window_coords_xy(
    cache: &McpSessionCache,
    id: u64,
    args: &Value,
    x_key: &str,
    y_key: &str,
) -> Result<(f64, f64)> {
    let raw_x = req_f64(args, x_key)?;
    let raw_y = req_f64(args, y_key)?;
    let space = args
        .get("coord_space")
        .and_then(|v| v.as_str())
        .unwrap_or("image_px");
    if space == "logical" {
        return Ok((raw_x, raw_y));
    }
    if space != "image_px" {
        bail!("unknown coord_space: {space}");
    }
    if let Some(cap) = cache.last_window_captures.get(&id) {
        anyhow::ensure!(cap.instance == cache.instance, "session restarted. Capture window {id} again before using image_px");
        if cap.width > 0 && cap.height > 0 {
            let sx = cap.logical_width / f64::from(cap.width);
            let sy = cap.logical_height / f64::from(cap.height);
            return Ok((raw_x * sx + cap.origin_x, raw_y * sy + cap.origin_y));
        }
    }
    Ok((raw_x, raw_y))
}


pub fn cli_call(name: &str, args: Value) -> Result<()> {
    cli_call_with_instance(name, args).map(drop)
}

pub fn cli_call_with_instance(name: &str, args: Value) -> Result<Option<DaemonInstance>> {
    let mut cache = McpSessionCache::default();
    for block in call_mcp_tool(&mut cache, name, args)? {
        if let Some(text) = block["text"].as_str() {
            println!("{text}");
        }
    }
    Ok(cache.instance)
}
