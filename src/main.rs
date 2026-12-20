#![recursion_limit = "256"]

mod bridge;
mod control;
mod record;
mod compositor;
mod daemon;
mod mcp;
mod protocol;
mod render;
mod skill;

use std::collections::HashMap;
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};

use crate::protocol::{AttachCloseAction, IpcData, IpcRequest};

#[derive(Parser)]
#[command(
    name = "wayroom",
    version,
    about = "Attachable headless<->host Wayland mini-compositor and MCP server for AI computer-use agents"
)]
struct Cli {
    #[arg(long, global=true)]
    session: Option<String>,
    /// Native input seat for CLI actions or this MCP connection.
    #[arg(long, global=true, value_parser=clap::value_parser!(u8).range(0..32))]
    seat: Option<u8>,
    /// Request reduced GTK animations for new sessions or a specific launch.
    #[arg(long, global=true)]
    reduce_motion: bool,
    #[command(subcommand)]
    command: Commands,
}

#[derive(clap::Args)]
struct Launch {
    /// Initial window width in logical pixels.
    #[arg(long)]
    width: Option<u32>,
    /// Initial window height in logical pixels.
    #[arg(long)]
    height: Option<u32>,
    /// Use the shared private Wayroom session bus (for GTK single-instance apps like Nautilus).
    #[arg(long)]
    isolate_dbus: bool,
    /// Generic isolation preset (none, dbus, ephemeral).
    #[arg(long, default_value = "dbus")]
    preset: String,
    /// Extra environment variables (KEY=VALUE).
    #[arg(long = "env")]
    envs: Vec<String>,
    /// Command and arguments to execute.
    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
    command: Vec<String>,
}

impl Launch {
    fn request(self, reduce_motion: bool) -> Result<IpcRequest> {
        let mut env = parse_env_pairs(self.envs)?;
        if reduce_motion {
            env.insert("WAYROOM_REDUCE_MOTION".into(), "1".into());
        }
        Ok(IpcRequest::Spawn {
            command: self.command,
            env,
            width: self.width,
            height: self.height,
            isolate_dbus: self.isolate_dbus,
            preset: Some(self.preset),
        })
    }
}

fn spawn(request: IpcRequest) -> Result<protocol::SpawnResult> {
    match mcp::send_ipc(&request)? {
        IpcData::Spawn(result) => Ok(result),
        _ => bail!("unexpected IPC response for Spawn"),
    }
}

#[derive(Subcommand)]
enum Commands {
    /// Manage the bundled agent skill without starting a compositor.
    Skill(skill::Args),
    #[command(flatten)]
    Control(control::Control),
    /// Run the long-lived wayroom mini-compositor and IPC daemon.
    Daemon,
    /// Run the stdio JSON-RPC 2.0 MCP server (auto-spawns daemon if needed).
    Mcp,
    /// Query current daemon status and managed windows.
    Status,
    /// Spawn a GUI command inside the isolated Wayland session.
    Spawn(Launch),
    /// Spawn a GUI command inside Wayroom and immediately attach it natively to your host desktop.
    Run {
        #[command(flatten)]
        launch: Launch,
        /// Action when host window is closed via compositor close (detach or close).
        #[arg(long, default_value = "detach")]
        on_host_close: String,
        /// Timeout in ms to wait for the first window to map before attaching.
        #[arg(long, default_value_t = 8000)]
        timeout_ms: u64,
    },
    /// Promote a Wayroom window onto the host Wayland desktop as a native window.
    Attach {
        /// Managed Wayroom window ID.
        id: u64,
        /// Action when user closes the attached host window (detach or close).
        #[arg(long, default_value = "detach")]
        on_host_close: String,
    },
    /// Detach a window from the host Wayland desktop back into the headless compositor.
    Detach {
        /// Managed window ID.
        id: u64,
    },
    /// Check host Wayland, GPU render node, XWayland, D-Bus, and AT-SPI2 prerequisites.
    Doctor {
        /// Output machine-readable JSON instead of human-readable text.
        #[arg(long)]
        json: bool,
    },
}

fn parse_env_pairs(envs: Vec<String>) -> Result<HashMap<String, String>> {
    let mut env_map = HashMap::new();
    for item in envs {
        let Some((k, v)) = item.split_once('=') else {
            bail!("invalid --env entry '{item}', expected KEY=VALUE");
        };
        env_map.insert(k.to_string(), v.to_string());
    }
    Ok(env_map)
}

fn parse_close_action(s: &str) -> Result<AttachCloseAction> {
    match s {
        "close" | "Close" => Ok(AttachCloseAction::Close),
        "detach" | "Detach" => Ok(AttachCloseAction::Detach),
        other => bail!("invalid --on-host-close '{other}', expected detach or close"),
    }
}

fn main() -> Result<()> {
    if std::env::args_os()
        .next()
        .is_some_and(|p| std::path::Path::new(&p).file_name() == Some("Xwayland".as_ref()))
    {
        return compositor::xwayland::exec_server();
    }
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    if let Some(id) = cli.seat { std::env::set_var("WAYROOM_SEAT", id.to_string()); }
    if let Some(name) = cli.session { control::select(&name)?; }
    if cli.reduce_motion && !matches!(cli.command, Commands::Spawn(_) | Commands::Run {..}) {
        std::env::set_var("WAYROOM_REDUCE_MOTION","1");
    }
    match cli.command {
        Commands::Skill(args) => args.run(),
        Commands::Control(cmd) => cmd.run(),
        Commands::Daemon => daemon::run_daemon(),
        Commands::Mcp => mcp::run_mcp(),
        Commands::Status => {
            let IpcData::Status(status) = mcp::send_ipc(&IpcRequest::Status)? else {
                bail!("unexpected IPC response for Status");
            };
            println!("{}", serde_json::to_string_pretty(&status)?);
            Ok(())
        }
        Commands::Spawn(launch) => {
            let res = spawn(launch.request(cli.reduce_motion)?)?;
            println!("{}", serde_json::to_string_pretty(&res)?);
            Ok(())
        }
        Commands::Run { launch, on_host_close, timeout_ms } => {
            let action = parse_close_action(&on_host_close)?;
            let request = launch.request(cli.reduce_motion)?;
            let prev_ids: Vec<u64> = match mcp::send_ipc(&IpcRequest::Status)? {
                IpcData::Status(st) => st.windows.into_iter().map(|w| w.id).collect(),
                _ => Vec::new(),
            };
            let spawn = spawn(request)?;

            let deadline = Instant::now() + Duration::from_millis(timeout_ms);
            let win_id = loop {
                if let Ok(IpcData::Status(st)) = mcp::send_ipc(&IpcRequest::Status) {
                    if let Some(w) = st
                        .windows
                        .into_iter()
                        .find(|w| !prev_ids.contains(&w.id) && w.width > 0 && w.height > 0)
                    {
                        break w.id;
                    }
                }
                if Instant::now() >= deadline {
                    bail!(
                        "timed out waiting for spawned window to map (pid={})",
                        spawn.pid
                    );
                }
                std::thread::sleep(Duration::from_millis(50));
            };

            let _ = mcp::send_ipc(&IpcRequest::Attach {
                id: win_id,
                on_host_close: action,
            })?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "ok": true,
                    "id": win_id,
                    "pid": spawn.pid,
                    "attached": true,
                }))?
            );
            Ok(())
        }
        Commands::Attach { id, on_host_close } => {
            let action = parse_close_action(&on_host_close)?;
            let _ = mcp::send_ipc(&IpcRequest::Attach {
                id,
                on_host_close: action,
            })?;
            println!("{{\"ok\":true,\"id\":{id},\"attached\":true}}");
            Ok(())
        }
        Commands::Detach { id } => {
            let _ = mcp::send_ipc(&IpcRequest::Detach { id })?;
            println!("{{\"ok\":true,\"id\":{id},\"attached\":false}}");
            Ok(())
        }
        Commands::Doctor { json } => run_doctor(json),
    }
}

#[derive(serde::Serialize)]
struct DoctorCheck {
    name: &'static str,
    status: &'static str, // "ok" | "warn" | "fail"
    detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    hint: Option<&'static str>,
}

impl DoctorCheck {
    fn ok(name: &'static str, detail: String) -> Self {
        Self { name, status: "ok", detail, hint: None }
    }

    fn warn(name: &'static str, detail: impl Into<String>, hint: &'static str) -> Self {
        Self { name, status: "warn", detail: detail.into(), hint: Some(hint) }
    }

    fn binary(name: &'static str, bin: &str, hint: &'static str) -> Self {
        match find_in_path(bin) {
            Some(p) => Self::ok(name, p.display().to_string()),
            None => Self::warn(name, if bin == "fc-match" { "fc-match not found in PATH" } else { "not found in PATH" }, hint),
        }
    }
}

fn find_in_path(bin: &str) -> Option<std::path::PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(bin);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

fn run_doctor(as_json: bool) -> Result<()> {
    let rdir = protocol::runtime_dir();
    let mut checks = vec![if rdir.is_dir() {
        DoctorCheck::ok("runtime_dir", rdir.display().to_string())
    } else {
        DoctorCheck {
            name: "runtime_dir",
            status: "fail",
            detail: format!("{} does not exist", rdir.display()),
            hint: Some("Ensure XDG_RUNTIME_DIR is set and writable."),
        }
    }];
    checks.push(match protocol::discover_host_wayland_display() {
        Some(disp) => DoctorCheck::ok("host_wayland", format!("WAYLAND_DISPLAY={disp}")),
        None => DoctorCheck::warn("host_wayland", "no Wayland display socket found",
            "Headless mode works, but live attach/detach requires a Wayland session."),
    });
    checks.push(match render::find_render_node_paths().first() {
        Some(node) => match std::fs::OpenOptions::new().read(true).write(true).open(node) {
            Ok(_) => DoctorCheck::ok("gpu_render_node", format!("{} (rw)", node.display())),
            Err(err) => DoctorCheck::warn("gpu_render_node", format!("{} ({err})", node.display()),
                "Add your user to the 'render' / 'video' group for GPU DMA-BUF acceleration."),
        },
        None => DoctorCheck::warn("gpu_render_node", "no /dev/dri/renderD* found",
            "Will fall back to software wl_shm rendering."),
    });
    let dbus = "Install dbus for preset='dbus'/'ephemeral' single-instance app isolation.";
    for (name, binary, hint) in [
        ("xwayland", "Xwayland", "Install Xwayland for X11 apps."),
        ("dbus_daemon", "dbus-daemon", dbus),
        ("dbus_run_session", "dbus-run-session", dbus),
    ] {
        checks.push(DoctorCheck::binary(name, binary, hint));
    }
    let bus = std::env::var("AT_SPI_BUS_ADDRESS").ok()
        .filter(|s| !s.is_empty())
        .map(|s| format!("inherited AT_SPI_BUS_ADDRESS={s}"))
        .or_else(|| compositor::a11y::query_host_a11y_bus_address().map(|s| format!("host org.a11y.Bus ({s})")))
        .or_else(|| compositor::a11y::find_atspi_registryd().map(|p| p.display().to_string()));
    checks.push(match bus {
        Some(detail) => DoctorCheck::ok("at_spi2", detail),
        None => DoctorCheck::warn("at_spi2", "host org.a11y.Bus unavailable and at-spi2-registryd not found",
            "Install at-spi2-core to enable AT-SPI2 UI element trees (include_elements=true)."),
    });
    checks.push(DoctorCheck::binary("fontconfig", "fc-match",
        "Install fontconfig for smooth TrueType labels in the attached pill popover."));

    checks.push(skill::doctor_check());

    let has_fail = checks.iter().any(|c| c.status == "fail");
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "ok": !has_fail,
                "version": env!("CARGO_PKG_VERSION"),
                "checks": checks,
            }))?
        );
    } else {
        println!("wayroom {} doctor", env!("CARGO_PKG_VERSION"));
        for c in &checks {
            let tag = match c.status {
                "ok" => "OK  ",
                "warn" => "WARN",
                _ => "FAIL",
            };
            println!("  [{tag}] {:<20} {}", c.name, c.detail);
            if let Some(hint) = c.hint {
                println!("         -> {hint}");
            }
        }
    }

    if has_fail {
        bail!("one or more required doctor checks failed");
    }
    Ok(())
}
