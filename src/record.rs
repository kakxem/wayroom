mod canvas;
mod damage;
mod deferred;
mod live;
mod grid;
mod patch;
mod source;
mod stream;
mod transition;

pub(crate) use deferred::InputLog;
pub(crate) use source::SourceCache;

use crate::{protocol::{Pixels, WindowInfo}, IpcData, IpcRequest};
use anyhow::{bail, Context, Result};
use std::{
    os::unix::process::CommandExt,
    path::PathBuf,
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

const DEFAULT_DEVICE: &str = "/dev/dri/renderD128";
// A client may commit just after a poll. Retry once halfway through a
// recently active slot, without delaying slow frame rates by more than 9 ms.
fn retry_delay(fps: u64) -> Duration {
    Duration::from_micros((500_000 / fps).min(9_000))
}

fn wait_until(stop: &AtomicBool, deadline: Instant) {
    while !stop.load(Ordering::Relaxed) {
        let wait = deadline.saturating_duration_since(Instant::now());
        if wait.is_zero() {
            break;
        }
        std::thread::sleep(wait.min(Duration::from_millis(40)));
    }
}

#[derive(PartialEq)]
struct Revision {
    id: u64,
    commit: u64,
    popups: Vec<[i32; 4]>,
}

impl Revision {
    fn matches(&self, win: &WindowInfo) -> bool {
        self.id == win.id && self.commit == win.commit_seq && self.popups == win.popups
    }

    fn new(win: &WindowInfo) -> Self {
        Self { id: win.id, commit: win.commit_seq, popups: win.popups.clone() }
    }
}

struct Source {
    socket: PathBuf,
    path: String,
    size: crate::protocol::CaptureSize,
}

impl Source {
    fn poll(&self, after: Option<u64>, live: bool) -> Result<IpcData> {
        crate::mcp::ipc_at(&self.socket, &IpcRequest::RecordPoll { after, live }, false)
    }

    fn capture(&self, id: u64) -> Result<Option<Pixels>> {
        let req = IpcRequest::RecordSource { id, path: self.path.clone(), size: self.size };
        match crate::mcp::ipc_at(&self.socket, &req, false)? {
            IpcData::RecordPixels(pixels) => Ok(Some(pixels)),
            IpcData::FramePending => Ok(None),
            _ => bail!("unexpected recording response"),
        }
    }
}

static STOP: AtomicBool = AtomicBool::new(false);
extern "C" fn stop(_: i32) {
    STOP.store(true, Ordering::Relaxed);
}

#[derive(clap::Args)]
pub struct Options {
    /// Compose all windows, recently active windows, or comma-separated window IDs.
    #[arg(long, conflicts_with_all=["id","deferred"])]
    windows: Option<grid::Selection>,
    /// Fit grid resolution to the initial windows, up to 1920x1080.
    #[arg(long, requires="windows")]
    adaptive: bool,
    /// Retain recently used windows in the active grid.
    #[arg(long, default_value_t=2200, value_parser=clap::value_parser!(u64).range(1..))]
    active_ms: u64,
    /// Only draw this seat's cursor in a grid.
    #[arg(long, requires="windows",value_parser=clap::value_parser!(u32).range(0..32))]
    cursor: Option<u32>,
    id: Option<u64>,
    #[arg(short, long)]
    pub(crate) output: PathBuf,
    #[arg(long,value_parser=clap::value_parser!(u32).range(1..=120),default_value_t=60)]
    fps: u32,
    #[arg(long,value_parser=clap::value_parser!(u64).range(1..=86400))]
    duration: Option<u64>,
    /// Record just the app, without the window label, agent cursor or action indicators.
    #[arg(long)]
    clean: bool,
    /// Cut directly between windows and skip cursor handoffs in grids.
    #[arg(long)]
    no_transitions: bool,
    /// Render overlays after capture. Uses temporary disk space until export finishes.
    #[arg(long)]
    deferred: bool,
    #[command(flatten)]
    overlays: crate::protocol::RecordingOverlays,
    #[arg(long,value_parser=["auto","vaapi","vulkan","nvenc","v4l2","cpu"],default_value="auto")]
    encoder: String,
    /// AV1 requires a compatible hardware encoder.
    #[arg(long, value_parser = ["h264", "av1"], default_value = "h264")]
    codec: String,
    #[arg(long, default_value = DEFAULT_DEVICE)]
    device: String,
}
impl Options {
    fn announce(&self, ready: Option<std::sync::mpsc::Sender<&'static str>>, kind: &'static str) {
        if let Some(tx) = ready {
            let _ = tx.send(kind);
        } else {
            let suffix = if self.deferred { " (deferred)" } else { "" };
            eprintln!("Recording with {kind}{suffix}");
        }
    }

    fn window<'a>(&self, windows: &'a [WindowInfo], previous: Option<u64>, wait_for_exit: bool) -> Option<&'a WindowInfo> {
        if let Some(id) = self.id {
            return windows.iter().find(|w| w.id == id);
        }
        let last = previous.and_then(|id| windows.iter().find(|w| w.id == id));
        last.filter(|w| wait_for_exit && w.cursor_exiting)
            .or_else(|| windows.iter().find(|w| w.focused))
            .or_else(|| windows.iter().find(|w| w.popup_count > 0))
            .or(last)
            .or(windows.last())
    }

    pub(crate) fn from_mcp(args: &serde_json::Value) -> Result<Self> {
        use clap::Parser;
        // Parse through the CLI to keep defaults, ranges and encoder choices identical.
        let mut argv = vec!["wayroom".to_owned(), "record".to_owned()];
        let path = args["path"].as_str().context("missing output path")?;
        argv.push(format!("--output={path}"));
        for key in ["adaptive", "deferred", "clean", "no_cursor", "no_actions", "no_title", "no_transitions"] {
            if let Some(value) = args.get(key) {
                if value.as_bool().with_context(|| format!("{key} must be a boolean"))? {
                    argv.push(format!("--{}", key.replace('_', "-")));
                }
            }
        }
        for key in ["encoder", "codec", "device", "windows"] {
            if let Some(v) = args.get(key) {
                argv.push(format!(
                    "--{key}={}",
                    v.as_str().context("expected string")?
                ));
            }
        }
        for key in ["fps", "duration", "cursor", "active_ms"] {
            if let Some(v) = args.get(key) {
                argv.push(format!(
                    "--{}={}", key.replace('_', "-"),
                    v.as_u64().context("expected integer")?
                ));
            }
        }
        if let Some(id) = args.get("id") {
            argv.push(
                id.as_u64()
                    .filter(|n| *n > 0)
                    .context("invalid window id")?
                    .to_string(),
            )
        }
        let crate::Commands::Control(crate::control::Control::Record(options)) =
            crate::Cli::try_parse_from(argv)?.command
        else {
            unreachable!()
        };
        Ok(options)
    }

    fn encoder_cmd(&self, kind: &str, output: Option<&std::path::Path>) -> Command {
        let mut c = Command::new("ffmpeg");
        c.process_group(0).args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-filter_threads",
            "1",
        ]);
        if kind == "vaapi" {
            c.args(["-vaapi_device", &self.device]);
        }
        if kind == "vulkan" {
            c.env("MANGOHUD", "0").args([
                "-init_hw_device",
                "vulkan=vk",
                "-filter_hw_device",
                "vk",
            ]);
        }
        c.args([
            "-f", "matroska", "-probesize", "32", "-analyzeduration", "1",
            "-threads", "1", "-i", "pipe:0", "-fps_mode", "vfr",
        ])
        .stdin(Stdio::piped());
        let (backend, format) = match kind {
            "vaapi" | "vulkan" => (kind, "format=nv12,hwupload"),
            "nvenc" => ("nvenc", "format=nv12"),
            "v4l2" => ("v4l2m2m", "format=yuv420p"),
            _ => ("cpu", "format=yuv420p"),
        };
        let codec = if kind == "cpu" {
            "libx264".to_owned()
        } else {
            format!("{}_{backend}", self.codec)
        };
        c.args(["-vf", format, "-c:v", &codec]);
        if kind == "v4l2" || self.codec == "av1" {
            c.args(["-b:v", "4M"]);
        }
        if kind == "vaapi" && self.codec == "h264" {
            c.args(["-bf", "0"]);
        }
        if kind == "cpu" {
            // Preserve fine gradients and antialiased text after 4:2:0 conversion.
            c.args([
                "-preset",
                "ultrafast",
                "-tune",
                "zerolatency",
                "-threads",
                "2",
                "-crf",
                "19",
            ]);
        }
        if let Some(path) = output {
            // Deferred exports write only to a private, pre-created tempfile.
            c.arg(if self.deferred { "-y" } else { "-n" })
                .args(["-movflags", "+faststart", "-f", "mp4"])
                .arg(path);
        } else {
            c.args(["-f", "null", "-"]).stderr(Stdio::null());
        }
        c
    }

    fn encode(
        &self,
        kind: &str,
        output: Option<&std::path::Path>,
        write: impl FnOnce(&mut std::process::ChildStdin) -> Result<()>,
    ) -> Result<bool> {
        let mut child = self.encoder_cmd(kind, output).spawn().context("install ffmpeg to record")?;
        // Closing stdin signals EOF. Reap the child even when writing fails.
        let result = write(&mut child.stdin.take().unwrap());
        let status = child.wait()?;
        if output.is_none() {
            return Ok(result.is_ok() && status.success());
        }
        result?;
        if !status.success() {
            bail!("ffmpeg failed: {status}")
        }
        Ok(true)
    }

    // Exercise the same demuxer, pixel format and nonuniform timestamps as recording.
    fn probe_encoder(&self, kind: &str) -> Result<bool> {
        self.encode(kind, None, |pipe| {
            let canvas = canvas::Canvas::new();
            stream::header(pipe, self.fps)?;
            for tick in [0, 1, 3] {
                stream::frame(pipe, tick, self.fps, canvas.planes())?;
            }
            Ok(())
        })
    }

    pub fn run(self) -> Result<()> {
        self.record(&crate::protocol::default_ipc_socket_path(), &STOP, None)
    }

    pub(crate) fn record(
        mut self,
        socket: &std::path::Path,
        stop_flag: &AtomicBool,
        ready: Option<std::sync::mpsc::Sender<&'static str>>,
    ) -> Result<()> {
        self.deferred &= !self.clean;
        if !self.output.is_absolute() && ready.is_some() {
            bail!("recording path must be absolute")
        }
        if ready.is_some() && !self.output.parent().is_some_and(|p| p.is_dir()) {
            bail!("recording directory does not exist")
        }
        if self.output.try_exists()? {
            bail!("output exists")
        }
        if self.output.extension().is_some_and(|s| s == "png") && self.windows.is_some() {
            anyhow::ensure!(ready.is_none(), "use wayroom_capture with windows for a PNG");
            return self.grid_snapshot(socket).map(|_| ());
        }
        let mut chosen = None;
        for k in ["vaapi", "nvenc", "vulkan", "v4l2", "cpu"] {
            if (self.encoder != "auto" && self.encoder != k)
                || (self.codec == "av1" && matches!(k, "cpu" | "v4l2"))
            {
                continue;
            }
            if self.probe_encoder(k)? {
                chosen = Some(k);
                break;
            }
        }
        let kind = chosen
            .with_context(|| format!("no usable {} encoder for {}", self.codec, self.encoder))?;
        let IpcData::Status(initial) =
            crate::mcp::ipc_at(socket, &IpcRequest::Status, ready.is_none())?
        else {
            bail!("missing status")
        };
        if self.windows.is_none() && !initial.windows.iter().any(|w| self.id.is_none_or(|id| w.id == id))
        {
            bail!("no matching window")
        }
        if ready.is_none() {
            unsafe {
                for sig in [libc::SIGINT, libc::SIGTERM] {
                    libc::signal(sig, stop as *const () as libc::sighandler_t);
                }
            }
        }
        if self.deferred {
            return self.record_deferred(socket, stop_flag, ready, kind);
        }
        self.encode(kind, Some(&self.output), |pipe| {
            if self.windows.is_some() {
                return self.record_grid(socket, stop_flag, ready, kind, pipe);
            }
            self.record_live(socket, stop_flag, ready, kind, pipe, &initial.windows)
        })?;
        Ok(())
    }
}

pub(crate) fn action_label(event: &crate::protocol::WindowInputEvent) -> Option<String> {
    use crate::protocol::WindowInputEvent::*;
    match event {
        Key { keycode, state: crate::protocol::KeyState::Pressed } => Some(crate::protocol::key_label(*keycode, false)),
        PointerClick { button, .. }
        | PointerButton {
            button,
            state: crate::protocol::KeyState::Pressed,
            ..
        } => Some(format!("{button:?} click")),
        PointerScroll { .. } => Some("Scroll".into()),
        TypeText { .. } => Some("Typing".into()),
        KeyCombo { keycode, modifiers: m } => {
            let key = crate::protocol::key_label(*keycode, m.ctrl || m.alt || m.logo);
            if key == "Typing" {
                return Some(key);
            }
            let mut parts = Vec::new();
            for (on, label) in [(m.ctrl, "Ctrl"), (m.alt, "Alt"), (m.logo, "Super"), (m.shift, "Shift")] {
                if on { parts.push(label); }
            }
            parts.push(&key);
            Some(parts.join(" + "))
        }
        _ => None,
    }
}

#[cfg(test)]
mod fixture {
    use super::*;
    use resvg::tiny_skia::Pixmap;

    pub fn window(width: u32, height: u32) -> WindowInfo {
        serde_json::from_value(serde_json::json!({
            "id":1,"title":"Test","app_id":"Files","width":width,"height":height,
            "attached":false,"focused":true,"popup_count":0
        })).unwrap()
    }

    pub fn image(w: u32, h: u32) -> Pixmap {
        let mut image = Pixmap::new(w, h).unwrap();
        for (i, p) in image.data_mut().as_chunks_mut::<4>().0.iter_mut().enumerate() {
            p.copy_from_slice(&[i as u8, (i >> 5) as u8, (i >> 9) as u8, 255]);
        }
        image
    }

    pub fn capture(path: &std::path::Path, image: &Pixmap) -> crate::protocol::CaptureResult {
        let (width, height) = (image.width(), image.height());
        crate::protocol::CaptureResult {
            instance: None,
            width, height, scale: 1., origin_x: -8., origin_y: -9.,
            logical_width: width.into(), logical_height: height.into(),
            path: path.to_string_lossy().into_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Modifiers, WindowInputEvent};
    #[test]
    fn clean_recording_is_opt_in() {
        use serde_json::json;
        let mut args = json!({"path": "/tmp/test.mp4"});
        assert!(!Options::from_mcp(&args).unwrap().clean);
        for value in [true, false] {
            args["clean"] = json!(value);
            assert_eq!(Options::from_mcp(&args).unwrap().clean, value);
        }
        args["no_transitions"] = json!(true);
        assert!(Options::from_mcp(&args).unwrap().no_transitions);
        args["clean"] = json!("false");
        assert!(Options::from_mcp(&args).is_err());
    }

    #[test]
    fn overlay_switches_are_independent() {
        for mask in 0..8 {
            let args = serde_json::json!({
                "path": "/tmp/test.mp4",
                "no_cursor": mask & 1 != 0,
                "no_actions": mask & 2 != 0,
                "no_title": mask & 4 != 0,
            });
            let flags = Options::from_mcp(&args).unwrap().overlays;
            assert_eq!(flags.no_cursor, mask & 1 != 0);
            assert_eq!(flags.no_actions, mask & 2 != 0);
            assert_eq!(flags.no_title, mask & 4 != 0);
        }
    }

    #[test]
    fn navigation_labels_and_shortcuts() {
        for (name, expected) in [
            ("Left", 105), ("Right", 106), ("Up", 103), ("Down", 108),
            ("Home", 102), ("End", 107), ("PageUp", 104), ("PageDown", 109),
            ("Delete", 111), ("Space", 57), ("KPEnter", 96), ("PrintScreen", 99),
        ] {
            let code = crate::protocol::resolve_keycode(&serde_json::json!(name)).unwrap();
            assert_eq!(code, expected);
            assert_eq!(crate::protocol::key_label(code, false), name);
        }
        let key = WindowInputEvent::KeyCombo {
            keycode: 105,
            modifiers: Modifiers { ctrl: true, shift: true, ..Default::default() },
        };
        assert_eq!(action_label(&key).as_deref(), Some("Ctrl + Shift + Left"));
        for keycode in [30, 71, 79, 82, 83, 86, 118, 179] {
            let input = WindowInputEvent::KeyCombo { keycode, modifiers: Modifiers::default() };
            assert_eq!(action_label(&input).as_deref(), Some("Typing"));
        }
    }

    #[test]
    fn function_keys_are_not_typing() {
        for n in 1..=24 {
            let name = format!("F{n}");
            let key = WindowInputEvent::KeyCombo {
                keycode: crate::protocol::resolve_keycode(&serde_json::json!(name)).unwrap(),
                modifiers: Modifiers::default(),
            };
            assert_eq!(action_label(&key), Some(name));
        }
    }

    #[test]
    fn labels_do_not_echo_typed_text() {
        let input = WindowInputEvent::TypeText {
            text: "private".into(),
            submit: true,
        };
        assert_eq!(action_label(&input).as_deref(), Some("Typing"));
        let shortcut = WindowInputEvent::KeyCombo {
            keycode: 46,
            modifiers: Modifiers {
                ctrl: true,
                ..Default::default()
            },
        };
        assert_eq!(action_label(&shortcut).as_deref(), Some("Ctrl + C"));
    }
}
