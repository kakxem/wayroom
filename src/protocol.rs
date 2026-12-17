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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", content = "args")]
pub enum IpcRequest {
    RecordFrame {
        id: u64,
        path: String,
        #[serde(default)]
        overlays: RecordingOverlays,
    },
    StopSession,
    Status,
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
    Detach {
        id: u64,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowInfo {
    #[serde(default)]
    pub overlay_active: bool,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonStatus {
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureResult {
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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data")]
pub enum IpcData {
    FramePending,
    Handled,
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

pub fn downscale_rgba8_bilinear(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> Vec<u8> {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return Vec::new();
    }
    if src_w == dst_w && src_h == dst_h {
        return src.to_vec();
    }
    let Some(expected) = (src_w as usize)
        .checked_mul(src_h as usize)
        .and_then(|n| n.checked_mul(4))
    else {
        return Vec::new();
    };
    if src.len() < expected {
        return Vec::new();
    }

    let Some(dst_len) = (dst_w as usize)
        .checked_mul(dst_h as usize)
        .and_then(|n| n.checked_mul(4))
    else {
        return Vec::new();
    };
    let mut dst = vec![0u8; dst_len];
    let sw = src_w as usize;
    let max_x = (src_w - 1) as usize;
    let max_y = (src_h - 1) as usize;
    let sx_ratio = f64::from(src_w) / f64::from(dst_w);
    let sy_ratio = f64::from(src_h) / f64::from(dst_h);

    for dy in 0..(dst_h as usize) {
        let fy = ((dy as f64 + 0.5) * sy_ratio - 0.5).clamp(0.0, max_y as f64);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(max_y);
        let wy = fy - (y0 as f64);
        let wy0 = 1.0 - wy;

        for dx in 0..(dst_w as usize) {
            let fx = ((dx as f64 + 0.5) * sx_ratio - 0.5).clamp(0.0, max_x as f64);
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min(max_x);
            let wx = fx - (x0 as f64);
            let wx0 = 1.0 - wx;

            let w00 = wx0 * wy0;
            let w10 = wx * wy0;
            let w01 = wx0 * wy;
            let w11 = wx * wy;

            let i00 = (y0 * sw + x0) * 4;
            let i10 = (y0 * sw + x1) * 4;
            let i01 = (y1 * sw + x0) * 4;
            let i11 = (y1 * sw + x1) * 4;
            let out = (dy * (dst_w as usize) + dx) * 4;

            for c in 0..4 {
                let val = f64::from(src[i00 + c]) * w00
                    + f64::from(src[i10 + c]) * w10
                    + f64::from(src[i01 + c]) * w01
                    + f64::from(src[i11 + c]) * w11;
                dst[out + c] = val.round().clamp(0.0, 255.0) as u8;
            }
        }
    }

    dst
}

pub fn write_png_rgba8(
    path: &Path,
    src_w: u32,
    src_h: u32,
    rgba: &[u8],
    max_dim: Option<u32>,
) -> Result<(u32, u32)> {
    if !path.is_absolute() {
        bail!("capture path must be absolute: {}", path.display());
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed creating parent directory {}", parent.display()))?;
        }
    }

    let (out_w, out_h) = compute_scaled_dims(src_w, src_h, max_dim);
    let tmp_pixels;
    let pixels: &[u8] = if out_w != src_w || out_h != src_h {
        tmp_pixels = downscale_rgba8_bilinear(rgba, src_w, src_h, out_w, out_h);
        &tmp_pixels
    } else {
        rgba
    };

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

    Ok((out_w, out_h))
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
    let code = match norm {
        "esc" | "escape" => 1,
        "1" => 2,
        "2" => 3,
        "3" => 4,
        "4" => 5,
        "5" => 6,
        "6" => 7,
        "7" => 8,
        "8" => 9,
        "9" => 10,
        "0" => 11,
        "minus" | "-" => 12,
        "equal" | "=" => 13,
        "backspace" => 14,
        "tab" => 15,
        "q" => 16,
        "w" => 17,
        "e" => 18,
        "r" => 19,
        "t" => 20,
        "y" => 21,
        "u" => 22,
        "i" => 23,
        "o" => 24,
        "p" => 25,
        "leftbrace" | "[" => 26,
        "rightbrace" | "]" => 27,
        "enter" | "return" => 28,
        "leftctrl" | "ctrl" => 29,
        "a" => 30,
        "s" => 31,
        "d" => 32,
        "f" => 33,
        "g" => 34,
        "h" => 35,
        "j" => 36,
        "k" => 37,
        "l" => 38,
        "semicolon" | ";" => 39,
        "apostrophe" | "'" => 40,
        "grave" | "`" => 41,
        "leftshift" | "shift" => 42,
        "backslash" | "\\" => 43,
        "z" => 44,
        "x" => 45,
        "c" => 46,
        "v" => 47,
        "b" => 48,
        "n" => 49,
        "m" => 50,
        "comma" | "," => 51,
        "dot" | "period" | "." => 52,
        "slash" | "/" => 53,
        "rightshift" => 54,
        "leftalt" | "alt" => 56,
        "space" | " " => 57,
        "capslock" => 58,
        "f1" => 59,
        "f2" => 60,
        "f3" => 61,
        "f4" => 62,
        "f5" => 63,
        "f6" => 64,
        "f7" => 65,
        "f8" => 66,
        "f9" => 67,
        "f10" => 68,
        "f11" => 87,
        "f12" => 88,
        "rightctrl" => 97,
        "rightalt" => 100,
        "home" => 102,
        "up" => 103,
        "pageup" | "prior" => 104,
        "left" => 105,
        "right" => 106,
        "end" => 107,
        "down" => 108,
        "pagedown" | "next" => 109,
        "insert" => 110,
        "delete" | "del" => 111,
        "super" | "meta" | "leftmeta" => 125,
        "menu" => 139,
        _ => bail!(
            "unknown key name {trimmed:?}; pass an evdev keycode or standard name (Return, Escape, Tab, BackSpace, Space, Left/Right/Up/Down, F1-F12, a-z, 0-9)"
        ),
    };
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipc_roundtrip() {
        let reqs = vec![
            IpcRequest::Status,
            IpcRequest::Spawn {
                command: vec!["ghostty".into()],
                env: HashMap::new(),
                width: Some(1280),
                height: Some(800),
                isolate_dbus: true,
                preset: Some("none".into()),
            },
            IpcRequest::Attach {
                id: 3,
                on_host_close: AttachCloseAction::Detach,
            },
            IpcRequest::WindowInput {
                id: 3,
                event: WindowInputEvent::TypeText {
                    text: "hello".into(),
                    submit: true,
                },
            },
            IpcRequest::WindowInput {
                id: 3,
                event: WindowInputEvent::PointerDrag {
                    from_x: 10.0,
                    from_y: 20.0,
                    to_x: 100.0,
                    to_y: 200.0,
                    button: PointerButton::Left,
                    steps: 10,
                    step_delay_ms: 8,
                },
            },
        ];

        for req in reqs {
            let s = serde_json::to_string(&req).unwrap();
            let parsed: IpcRequest = serde_json::from_str(&s).unwrap();
            let s2 = serde_json::to_string(&parsed).unwrap();
            assert_eq!(s, s2);
        }
    }

    #[test]
    fn downscale_preserves_solid_color() {
        let src: Vec<u8> = [10u8, 120, 240, 255].into_iter().cycle().take(80 * 40 * 4).collect();
        let out = downscale_rgba8_bilinear(&src, 80, 40, 20, 10);
        assert_eq!(out.len(), 20 * 10 * 4);
        for px in out.chunks_exact(4) {
            assert_eq!(px, [10, 120, 240, 255]);
        }
    }

    #[test]
    fn keycode_resolution() {
        assert_eq!(resolve_keycode(&serde_json::json!("Return")).unwrap(), 28);
        assert_eq!(resolve_keycode(&serde_json::json!("KEY_A")).unwrap(), 30);
        assert_eq!(resolve_keycode(&serde_json::json!(15)).unwrap(), 15);
    }
}
