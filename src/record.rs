use crate::{IpcData, IpcRequest};
use anyhow::{bail, Context, Result};
use std::{
    io::Write,
    os::unix::process::CommandExt,
    path::PathBuf,
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
static STOP: AtomicBool = AtomicBool::new(false);
extern "C" fn stop(_: i32) {
    STOP.store(true, Ordering::Relaxed);
}

#[derive(clap::Args)]
pub struct Options {
    id: Option<u64>,
    #[arg(short, long)]
    pub(crate) output: PathBuf,
    #[arg(long,value_parser=clap::value_parser!(u32).range(1..=60),default_value_t=30)]
    fps: u32,
    #[arg(long,value_parser=clap::value_parser!(u64).range(1..=86400))]
    duration: Option<u64>,
    /// Record just the app, without the window label, agent cursor or action indicators.
    #[arg(long)]
    clean: bool,
    #[command(flatten)]
    overlays: crate::protocol::RecordingOverlays,
    #[arg(long,value_parser=["auto","vaapi","vulkan","nvenc","cpu"],default_value="auto")]
    encoder: String,
    #[arg(long, default_value = "/dev/dri/renderD128")]
    device: String,
}
impl Options {
    pub(crate) fn from_mcp(args: &serde_json::Value) -> Result<Self> {
        use clap::Parser;
        // Parse through the CLI to keep defaults, ranges and encoder choices identical.
        let mut argv = vec!["wayroom".to_owned(), "record".to_owned()];
        let path = args["path"].as_str().context("missing output path")?;
        argv.push(format!("--output={path}"));
        for key in ["clean", "no_cursor", "no_actions", "no_title"] {
            if let Some(value) = args.get(key) {
                if value.as_bool().with_context(|| format!("{key} must be a boolean"))? {
                    argv.push(format!("--{}", key.replace('_', "-")));
                }
            }
        }
        for key in ["encoder", "device"] {
            if let Some(v) = args.get(key) {
                argv.push(format!(
                    "--{key}={}",
                    v.as_str().context("expected string")?
                ));
            }
        }
        for key in ["fps", "duration"] {
            if let Some(v) = args.get(key) {
                argv.push(format!(
                    "--{key}={}",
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

    fn encoder_cmd(&self, kind: &str, probe: bool) -> Command {
        let mut c = Command::new("ffmpeg");
        c.process_group(0)
            .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-n"]);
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
        if probe {
            c.args([
                "-f",
                "lavfi",
                "-i",
                "color=size=1280x720:rate=15",
                "-frames:v",
                "3",
            ]);
        } else {
            c.args([
                "-f",
                "image2pipe",
                "-framerate",
                &self.fps.to_string(),
                "-vcodec",
                "pam",
                "-i",
                "pipe:0",
            ]);
        }
        let (codec, format) = match kind {
            "vaapi" => ("h264_vaapi", "format=nv12,hwupload"),
            "vulkan" => ("h264_vulkan", "format=nv12,hwupload"),
            "nvenc" => ("h264_nvenc", "format=nv12"),
            _ => ("libx264", "format=yuv420p"),
        };
        c.args(["-vf",&format!("scale=1280:720:force_original_aspect_ratio=decrease:force_divisible_by=2,pad=1280:720:(ow-iw)/2:(oh-ih)/2,setsar=1,{format}"),"-c:v",codec]);
        if kind == "cpu" {
            c.args(["-preset", "veryfast"]);
        }
        if probe {
            c.args(["-f", "null", "-"]);
        } else {
            c.args(["-movflags", "+faststart", "-f", "mp4"])
                .arg(&self.output)
                .stdin(Stdio::piped());
        }
        c
    }
    pub fn run(self) -> Result<()> {
        self.record(&crate::protocol::default_ipc_socket_path(), &STOP, None)
    }

    pub(crate) fn record(
        self,
        socket: &std::path::Path,
        stop_flag: &AtomicBool,
        mut ready: Option<std::sync::mpsc::Sender<&'static str>>,
    ) -> Result<()> {
        let request = |req: &IpcRequest| crate::mcp::ipc_at(socket, req, false);
        if !self.output.is_absolute() && ready.is_some() {
            bail!("recording path must be absolute")
        }
        if ready.is_some() && !self.output.parent().is_some_and(|p| p.is_dir()) {
            bail!("recording directory does not exist")
        }
        if self.output.try_exists()? {
            bail!("output exists")
        }
        let mut chosen = None;
        for k in ["vaapi", "nvenc", "vulkan", "cpu"] {
            if self.encoder != "auto" && self.encoder != k {
                continue;
            }
            if self
                .encoder_cmd(k, true)
                .output()
                .context("install ffmpeg to record")?
                .status
                .success()
            {
                chosen = Some(k);
                break;
            }
        }
        let kind = chosen.context("no usable encoder")?;
        let IpcData::Status(initial) =
            crate::mcp::ipc_at(socket, &IpcRequest::Status, ready.is_none())?
        else {
            bail!("missing status")
        };
        if !initial
            .windows
            .iter()
            .any(|w| self.id.is_none_or(|id| w.id == id))
        {
            bail!("no matching window")
        }
        let dir = tempfile::tempdir_in(crate::protocol::runtime_dir())?;
        let path = dir.path().join("frame.pam");
        let mut child = self.encoder_cmd(kind, false).spawn()?;
        let mut pipe = child.stdin.take().unwrap();
        if ready.is_none() {
            unsafe {
                for sig in [libc::SIGINT, libc::SIGTERM] {
                    libc::signal(sig, stop as *const () as libc::sighandler_t);
                }
            }
            eprintln!("Recording with {kind}");
        }
        let start = Instant::now();
        let result = (|| -> Result<()> {
            let mut n = 0u64;
            let mut last = None;
            let mut bytes = Vec::new();
            while !stop_flag.load(Ordering::Relaxed)
                && self.duration.is_none_or(|s| start.elapsed().as_secs() < s)
            {
                let IpcData::Status(st) = request(&IpcRequest::Status)? else {
                    bail!("missing status")
                };
                let win = match self.id {
                    Some(id) => st.windows.iter().find(|w| w.id == id),
                    None => st
                        .windows
                        .iter()
                        .find(|w| w.focused)
                        .or_else(|| st.windows.iter().find(|w| w.popup_count > 0))
                        .or_else(|| {
                            st.windows
                                .iter()
                                .find(|w| Some(w.id) == last.map(|(id, _, _)| id))
                        })
                        .or(st.windows.last()),
                };
                if let Some(w) = win {
                    let animate = !self.clean && (!self.overlays.no_cursor || !self.overlays.no_actions)
                        && w.overlay_active;
                    let key = (w.id, w.commit_seq, animate);
                    if last != Some(key) || animate || w.popup_count > 0 {
                        let result = request(&IpcRequest::RecordFrame {
                            id: w.id,
                            overlays: if self.clean {
                                crate::protocol::RecordingOverlays { no_cursor: true, no_actions: true, no_title: true }
                            } else { self.overlays },
                            path: path.to_string_lossy().into_owned(),
                        })?;
                        match result {
                            IpcData::Handled => {
                                bytes = std::fs::read(&path)?;
                                last = Some(key);
                            }
                            // Hold the previous frame at the normal cadence during a window switch.
                            IpcData::FramePending if !bytes.is_empty() => last = None,
                            IpcData::FramePending if start.elapsed() < Duration::from_secs(3) => {
                                std::thread::sleep(Duration::from_millis(16));
                                continue;
                            }
                            IpcData::FramePending => bail!("timed out waiting for the first frame"),
                            _ => bail!("unexpected recording response"),
                        }
                    }
                } else if self.id.is_some() || n == 0 {
                    if n == 0 {
                        bail!("no matching window")
                    }
                    break;
                }
                pipe.write_all(&bytes)?;
                if let Some(tx) = ready.take() {
                    let _ = tx.send(kind);
                }
                n += 1;
                std::thread::sleep(
                    Duration::from_secs_f64(n as f64 / self.fps as f64)
                        .saturating_sub(start.elapsed()),
                );
            }
            Ok(())
        })();
        drop(pipe);
        let status = child.wait()?;
        result?;
        if !status.success() {
            bail!("ffmpeg failed: {status}")
        }
        Ok(())
    }
}

pub(crate) fn action_label(event: &crate::protocol::WindowInputEvent) -> Option<String> {
    use crate::protocol::WindowInputEvent::*;
    match event {
        PointerClick { button, .. }
        | PointerButton {
            button,
            state: crate::protocol::KeyState::Pressed,
            ..
        } => Some(format!("{button:?} click")),
        PointerScroll { .. } => Some("Scroll".into()),
        TypeText { .. } => Some("Typing".into()),
        KeyCombo {
            keycode,
            modifiers: m,
        } if m.ctrl || m.alt || m.logo => {
            let key = "ABCDEFGHIJKLMNOPQRSTUVWXYZ".chars().find(|c| {
                crate::protocol::resolve_keycode(&serde_json::json!(c.to_string())).ok()
                    == Some(*keycode)
            });
            let mut parts = Vec::new();
            for (on, label) in [
                (m.ctrl, "Ctrl"),
                (m.alt, "Alt"),
                (m.logo, "Super"),
                (m.shift, "Shift"),
            ] {
                if on {
                    parts.push(label)
                }
            }
            Some(format!(
                "{} + {}",
                parts.join(" + "),
                key.map(|c| c.to_string()).unwrap_or_else(|| "Key".into())
            ))
        }
        KeyCombo { keycode: code @ 59..=68, .. } => Some(format!("F{}", code - 58)),
        KeyCombo { keycode: code @ 87..=88, .. } => Some(format!("F{}", code - 76)),
        KeyCombo { keycode, .. } => Some(
            match keycode {
                28 => "Enter",
                1 => "Esc",
                15 => "Tab",
                14 => "Backspace",
                _ => "Typing",
            }
            .into(),
        ),
        _ => None,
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
    fn function_keys_are_not_typing() {
        for n in 1..=12 {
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
