use std::collections::HashMap;
use std::io::BufWriter;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

fn default_one() -> u32 {
    1
}

fn default_drag_steps() -> u32 {
    12
}

fn default_drag_delay() -> u64 {
    12
}

pub fn runtime_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    let uid = unsafe { libc::geteuid() };
    PathBuf::from(format!("/run/user/{uid}"))
}

/// Private per-user directory (`0700`) under `$XDG_RUNTIME_DIR/wayroom` for auto-generated
/// screenshots and ephemeral profiles (avoids world-writable `/tmp`).
pub fn cache_dir() -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let dir = runtime_dir().join("wayroom");
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    dir
}

pub fn default_ipc_socket_path() -> PathBuf {
    if let Some(sock) = std::env::var_os("WAYROOM_SOCKET") {
        if !sock.is_empty() {
            return PathBuf::from(sock);
        }
    }
    runtime_dir().join("wayroom.sock")
}

/// Discovers the user's host Wayland display socket without matching our own `wayroom-*` socket.
pub fn discover_host_wayland_display() -> Option<String> {
    if let Ok(explicit) = std::env::var("WAYROOM_HOST_WAYLAND_DISPLAY") {
        if !explicit.is_empty() {
            return Some(explicit);
        }
    }

    let rdir = runtime_dir();
    if let Ok(env_wd) = std::env::var("WAYLAND_DISPLAY") {
        if !env_wd.is_empty() && !env_wd.starts_with("wayroom") {
            let candidate = if Path::new(&env_wd).is_absolute() {
                PathBuf::from(&env_wd)
            } else {
                rdir.join(&env_wd)
            };
            if candidate.exists() {
                return Some(env_wd);
            }
        }
    }

    let entries = std::fs::read_dir(&rdir).ok()?;
    let mut candidates: Vec<(String, std::time::SystemTime)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with("wayland-")
            || name_str.ends_with(".lock")
            || name_str.starts_with("wayroom")
        {
            continue;
        }
        if let Ok(meta) = entry.metadata() {
            let mtime = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            candidates.push((name_str.to_string(), mtime));
        }
    }

    candidates.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    candidates.into_iter().next().map(|(name, _)| name)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PointerButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

impl PointerButton {
    pub fn from_str_opt(s: &str) -> Result<Self> {
        match s {
            "Left" | "left" => Ok(Self::Left),
            "Right" | "right" => Ok(Self::Right),
            "Middle" | "middle" => Ok(Self::Middle),
            "Back" | "back" => Ok(Self::Back),
            "Forward" | "forward" => Ok(Self::Forward),
            _ => bail!("unknown pointer button: {s}"),
        }
    }

    pub fn to_evdev_code(self) -> u32 {
        match self {
            Self::Left => 0x110,    // BTN_LEFT
            Self::Right => 0x111,   // BTN_RIGHT
            Self::Middle => 0x112,  // BTN_MIDDLE
            Self::Back => 0x113,    // BTN_SIDE
            Self::Forward => 0x114, // BTN_EXTRA
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeyState {
    Pressed,
    Released,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Modifiers {
    #[serde(default)]
    pub ctrl: bool,
    #[serde(default)]
    pub shift: bool,
    #[serde(default)]
    pub alt: bool,
    #[serde(default)]
    pub logo: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum AttachCloseAction {
    #[default]
    Detach,
    Close,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload")]
pub enum WindowInputEvent {
    PointerStep { x: f64, y: f64 },
    PointerMotion {
        x: f64,
        y: f64,
    },
    PointerButton {
        x: f64,
        y: f64,
        button: PointerButton,
        state: KeyState,
    },
    PointerClick {
        x: f64,
        y: f64,
        button: PointerButton,
        #[serde(default = "default_one")]
        count: u32,
    },
    PointerDrag {
        from_x: f64,
        from_y: f64,
        to_x: f64,
        to_y: f64,
        button: PointerButton,
        #[serde(default = "default_drag_steps")]
        steps: u32,
        #[serde(default = "default_drag_delay")]
        step_delay_ms: u64,
    },
    PointerScroll {
        x: f64,
        y: f64,
        #[serde(default)]
        dx: f64,
        #[serde(default)]
        dy: f64,
    },
    Key {
        keycode: u32,
        state: KeyState,
    },
    KeyCombo {
        keycode: u32,
        #[serde(default)]
        modifiers: Modifiers,
    },
    TypeText {
        text: String,
        #[serde(default)]
        submit: bool,
    },
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, clap::Args)]
#[serde(default)]
pub struct RecordingOverlays {
    /// Hide the agent pointer and click effects.
    #[arg(long)]
    pub no_cursor: bool,
    /// Hide action labels and icons.
    #[arg(long)]
    pub no_actions: bool,
    /// Hide the current window number and title.
    #[arg(long)]
    pub no_title: bool,
}

/// Screenshot limits are independent of the video canvas. Both recording
/// modes may fit large inputs before readback and reserve space for a title.
#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize)]
pub enum CaptureSize {
    #[default]
    Native,
    Limit(u32),
    Video { title: bool },
}

// The daemon checks its start time. The client also binds input to the
// kernel-reported peer, including for old daemons that ignore new JSON fields.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DaemonInstance {
    pub started: u64,
    #[serde(skip)]
    pub peer: Option<rustix::process::Pid>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", content = "args")]
pub enum IpcRequest {
    RecordWindows,
    RecordGrid {
        sources: Vec<(u64, String)>,
    },
    RecordSource {
        id: u64,
        path: String,
        #[serde(default)]
        size: CaptureSize,
    },
    RecordPoll {
        after: Option<u64>,
        #[serde(default)]
        live: bool,
    },
    StopSession,
    Status,
    AcquireSeat,
    Seats(crate::control::SeatCommand),
    Spawn {
        command: Vec<String>,
        #[serde(default)]
        env: HashMap<String, String>,
        #[serde(default)]
        width: Option<u32>,
        #[serde(default)]
        height: Option<u32>,
        #[serde(default)]
        isolate_dbus: bool,
        #[serde(default)]
        preset: Option<String>,
    },
    CaptureWindow {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instance: Option<DaemonInstance>,
        id: u64,
        path: String,
        #[serde(default)]
        max_dim: Option<u32>,
    },
    WindowElements {
        id: u64,
        #[serde(default)]
        max_elements: Option<usize>,
    },
    WindowInput {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instance: Option<DaemonInstance>,
        #[serde(default, skip_serializing_if = "is_default_seat")]
        seat: usize,
        id: u64,
        event: WindowInputEvent,
    },
    WindowResize {
        id: u64,
        width: u32,
        height: u32,
    },
    WindowClose {
        id: u64,
    },
    Attach {
        id: u64,
        #[serde(default)]
        on_host_close: AttachCloseAction,
    },
    WaitDetach { id: u64, timeout_ms: u32 },
    Detach {
        id: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SeatPosition {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub seat: usize,
    pub x: Option<f64>,
    pub y: Option<f64>,
    pub age_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
}

fn is_default_seat(id: &usize) -> bool { *id == 0 }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowInfo {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub seats: Vec<SeatPosition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pointer: Option<(f64,f64)>,
    #[serde(default)]
    pub overlay_active: bool,
    #[serde(default)]
    pub cursor_exiting: bool,
    pub id: u64,
    pub title: String,
    pub app_id: String,
    pub pid: Option<i32>,
    pub width: i32,
    pub height: i32,
    pub attached: bool,
    pub focused: bool,
    pub popup_count: usize,
    #[serde(default)]
    pub popups: Vec<[i32; 4]>,
    #[serde(default)]
    pub commit_seq: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct AiCursorOverlay {
    pub x: f64,
    pub y: f64,
    pub alpha: f32,
    pub active: bool,
    pub clicking: bool,
    pub size: i32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LiveOverlay {
    pub id: u64,
    pub cursor: Option<AiCursorOverlay>,
    pub action: Option<(String, f32)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordedInput {
    pub micros: u64,
    pub id: u64,
    pub point: Option<(f64, f64)>,
    pub glide: bool,
    pub held: bool,
    pub click: bool,
    pub label: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<DaemonInstance>,
    pub wayland_display: String,
    pub x11_display: Option<String>,
    pub host_wayland_display: Option<String>,
    pub gpu_backend: String,
    pub windows: Vec<WindowInfo>,
    #[serde(default)]
    pub a11y_bus_address: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpawnResult {
    pub pid: u32,
    pub wayland_display: String,
    pub x11_display: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CaptureResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<DaemonInstance>,
    pub path: String,
    pub width: u32,
    pub height: u32,
    pub logical_width: f64,
    pub logical_height: f64,
    pub scale: f64,
    pub origin_x: f64,
    pub origin_y: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccessibleElement {
    #[serde(rename="ref", default)]
    pub reference: String,
    pub name: String,
    pub role: String,
    pub enabled: bool,
    pub rect: [i32; 4],
}

// Keep each synchronous compositor request short, even on large grids.
pub(crate) const GRID_BATCH: usize = 4;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pixels {
    pub capture: CaptureResult,
    // Missing means a complete replacement. An empty list means no visible change.
    pub changes: Option<Vec<crate::render::pixels::Rect>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data")]
pub enum IpcData {
    Seats(Vec<usize>),
    RecordWindows(Vec<WindowInfo>),
    RecordPoll {
        now: u64,
        windows: Vec<WindowInfo>,
        inputs: Vec<RecordedInput>,
        #[serde(default)]
        overlays: Vec<LiveOverlay>,
    },
    RecordPixels(Pixels),
    RecordGrid(Vec<(u64, Pixels)>),
    FramePending,
    Handled,
    SharedWindow { seats: Vec<usize> },
    Status(DaemonStatus),
    Spawn(SpawnResult),
    Capture(CaptureResult),
    Elements(Vec<AccessibleElement>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum IpcResponse {
    Ok { ok: bool, result: IpcData },
    Err { ok: bool, error: String },
}

impl IpcResponse {
    pub fn ok(result: IpcData) -> Self {
        Self::Ok { ok: true, result }
    }

    pub fn err(msg: impl Into<String>) -> Self {
        Self::Err {
            ok: false,
            error: msg.into(),
        }
    }
}

pub fn compute_scaled_dims(src_w: u32, src_h: u32, max_dim: Option<u32>) -> (u32, u32) {
    match max_dim.filter(|&m| m > 0 && src_w.max(src_h) > m) {
        Some(max_d) => {
            let ratio = f64::from(max_d) / f64::from(src_w.max(src_h));
            let dst_w = (f64::from(src_w) * ratio).round().max(1.0) as u32;
            let dst_h = (f64::from(src_h) * ratio).round().max(1.0) as u32;
            (dst_w, dst_h)
        }
        None => (src_w, src_h),
    }
}

pub fn write_png_rgba8(
    path: &Path,
    out_w: u32,
    out_h: u32,
    pixels: &[u8],
) -> Result<()> {
    if !path.is_absolute() {
        bail!("capture path must be absolute: {}", path.display());
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed creating parent directory {}", parent.display()))?;
        }
    }

    let file = std::fs::File::create(path)
        .with_context(|| format!("failed creating PNG at {}", path.display()))?;
    let writer = BufWriter::new(file);
    let mut encoder = png::Encoder::new(writer, out_w, out_h);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    encoder.set_filter(png::Filter::Sub);
    let mut png_writer = encoder.write_header()?;
    png_writer.write_image_data(pixels)?;
    png_writer.finish()?;

    Ok(())
}

const NAMED_KEYS: &[(u32, &str)] = &[
    (1,"Esc"), (14,"Backspace"), (15,"Tab"), (28,"Enter"), (29,"Ctrl"),
    (42,"Shift"), (54,"RightShift"), (56,"Alt"), (57,"Space"), (58,"CapsLock"),
    (69,"NumLock"), (70,"ScrollLock"), (71,"KP7"), (72,"KP8"), (73,"KP9"),
    (74,"KPMinus"), (75,"KP4"), (76,"KP5"), (77,"KP6"), (78,"KPPlus"),
    (79,"KP1"), (80,"KP2"), (81,"KP3"), (82,"KP0"), (83,"KPDot"), (55,"KPAsterisk"),
    (96,"KPEnter"), (97,"RightCtrl"), (98,"KPSlash"), (99,"PrintScreen"), (100,"RightAlt"),
    (102,"Home"), (103,"Up"), (104,"PageUp"), (105,"Left"), (106,"Right"),
    (107,"End"), (108,"Down"), (109,"PageDown"), (110,"Insert"), (111,"Delete"),
    (113,"Mute"), (114,"VolumeDown"), (115,"VolumeUp"), (119,"Pause"),
    (125,"Super"), (126,"RightMeta"), (127,"Compose"), (139,"Menu"),
    (158,"Back"), (159,"Forward"), (163,"NextSong"), (164,"PlayPause"),
    (165,"PreviousSong"), (166,"StopCD"), (224,"BrightnessDown"), (225,"BrightnessUp"),
];

const KEY_ROWS: &[(u32, &[u8])] = &[
    (2, b"1234567890-="),
    (16, b"QWERTYUIOP[]"),
    (30, b"ASDFGHJKL;'`"),
    (43, b"\\ZXCVBNM,./"),
];
const FUNCTION_KEYS: &[(u32, u32, u32)] = &[(1, 10, 59), (11, 12, 87), (13, 24, 183)];

pub fn key_label(code: u32, shortcut: bool) -> String {
    if !shortcut && matches!(code, 55 | 71..=83 | 98 | 117 | 121) {
        return "Typing".into();
    }
    if let Some((_, name)) = NAMED_KEYS.iter().find(|(k, _)| *k == code) {
        return name.to_string();
    }
    for &(first, last, start) in FUNCTION_KEYS {
        if (start..=start + last - first).contains(&code) {
            return format!("F{}", first + code - start);
        }
    }
    if !shortcut {
        return "Typing".into();
    }
    for &(start, row) in KEY_ROWS {
        if let Some(key) = code.checked_sub(start).and_then(|i| row.get(i as usize)) {
            return char::from(*key).to_string();
        }
    }
    format!("Key {code}")
}

pub fn resolve_keycode(key: &serde_json::Value) -> Result<u32> {
    if let Some(n) = key.as_u64() {
        let code = u32::try_from(n).context("keycode out of range")?;
        if code == 0 {
            bail!("evdev keycode must be > 0");
        }
        return Ok(code);
    }
    let Some(s) = key.as_str() else {
        bail!("key must be a string name or positive integer evdev keycode");
    };
    let trimmed = s.trim();
    if trimmed.chars().all(|c| c.is_ascii_digit()) && trimmed.len() > 1 {
        let code: u32 = trimmed.parse()?;
        if code == 0 {
            bail!("evdev keycode must be > 0");
        }
        return Ok(code);
    }

    let norm = trimmed.to_ascii_lowercase();
    let norm = norm.strip_prefix("key_").unwrap_or(&norm);
    if let Some((code, _)) = NAMED_KEYS.iter().find(|(_, name)| name.eq_ignore_ascii_case(norm)) {
        return Ok(*code);
    }
    if let Some(n) = norm.strip_prefix('f').and_then(|s| s.parse::<u32>().ok()) {
        for &(first, last, start) in FUNCTION_KEYS {
            if (first..=last).contains(&n) && (n >= 13 || norm == format!("f{n}")) {
                return Ok(start + n - first);
            }
        }
    }
    if let [key] = norm.as_bytes() {
        for &(start, row) in KEY_ROWS {
            if let Some(i) = row.iter().position(|k| k.eq_ignore_ascii_case(key)) {
                return Ok(start + i as u32);
            }
        }
    }
    let code = match norm {
        "escape" => 1,
        "minus" => 12,
        "equal" => 13,
        "leftbrace" => 26,
        "rightbrace" => 27,
        "return" => 28,
        "leftctrl" => 29,
        "semicolon" => 39,
        "apostrophe" => 40,
        "grave" => 41,
        "leftshift" => 42,
        "backslash" => 43,
        "comma" => 51,
        "dot" | "period" => 52,
        "slash" => 53,
        "leftalt" => 56,
        "prior" => 104,
        "next" => 109,
        "del" => 111,
        "meta" | "leftmeta" => 125,
        _ => bail!(
            "unknown key name {trimmed:?}; pass an evdev keycode or standard name (Return, Escape, Tab, BackSpace, Space, Left/Right/Up/Down, F1-F24, a-z, 0-9)"
        ),
    };
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipc_roundtrip() {
        use serde_json::json;
        for value in [
            json!({"op":"Status"}),
            json!({"op":"Spawn","args":{"command":["ghostty"],"env":{},"width":1280,
                "height":800,"isolate_dbus":true,"preset":"none"}}),
            json!({"op":"Attach","args":{"id":3,"on_host_close":"Detach"}}),
            json!({"op":"WindowInput","args":{"id":3,"event":{"kind":"TypeText",
                "payload":{"text":"hello","submit":true}}}}),
            json!({"op":"WindowInput","args":{"id":3,"seat":4,"event":{"kind":"PointerDrag",
                "payload":{"from_x":10.0,"from_y":20.0,"to_x":100.0,"to_y":200.0,
                    "button":"Left","steps":10,"step_delay_ms":8}}}}),
        ] {
            let req: IpcRequest = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(serde_json::to_value(req).unwrap(), value);
        }
    }

    #[test]
    fn keycode_resolution() {
        assert_eq!(resolve_keycode(&serde_json::json!("Return")).unwrap(), 28);
        assert_eq!(resolve_keycode(&serde_json::json!("KEY_A")).unwrap(), 30);
        assert_eq!(resolve_keycode(&serde_json::json!(15)).unwrap(), 15);
        for code in (2..=13).chain(16..=27).chain(30..=41).chain(43..=53)
            .chain(59..=68).chain(87..=88).chain(183..=194)
        {
            assert_eq!(resolve_keycode(&key_label(code, true).into()).unwrap(), code);
        }
    }
}
