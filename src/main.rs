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
    #[command(subcommand)]
    command: Commands,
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
    Spawn {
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
    },
    /// Spawn a GUI command inside Wayroom and immediately attach it natively to your host desktop.
    Run {
        /// Initial window width in logical pixels.
        #[arg(long)]
        width: Option<u32>,
        /// Initial window height in logical pixels.
        #[arg(long)]
        height: Option<u32>,
        /// Use the shared private Wayroom session bus.
        #[arg(long)]
        isolate_dbus: bool,
        /// Generic isolation preset (none, dbus, ephemeral).
        #[arg(long, default_value = "dbus")]
        preset: String,
        /// Action when host window is closed via compositor close (detach or close).
        #[arg(long, default_value = "detach")]
        on_host_close: String,
        /// Timeout in ms to wait for the first window to map before attaching.
        #[arg(long, default_value_t = 8000)]
        timeout_ms: u64,
        /// Extra environment variables (KEY=VALUE).
        #[arg(long = "env")]
        envs: Vec<String>,
        /// Command and arguments to execute.
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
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
    if let Some(name) = cli.session { control::select(&name)?; }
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
        Commands::Spawn {
            width,
            height,
            isolate_dbus,
            preset,
            envs,
            command,
        } => {
            let env_map = parse_env_pairs(envs)?;
            let IpcData::Spawn(res) = mcp::send_ipc(&IpcRequest::Spawn {
                command,
                env: env_map,
                width,
                height,
                isolate_dbus,
                preset: Some(preset),
            })?
            else {
                bail!("unexpected IPC response for Spawn");
            };
            println!("{}", serde_json::to_string_pretty(&res)?);
            Ok(())
        }
        Commands::Run {
            width,
            height,
            isolate_dbus,
            preset,
            on_host_close,
            timeout_ms,
            envs,
            command,
        } => {
            let env_map = parse_env_pairs(envs)?;
            let action = parse_close_action(&on_host_close)?;
            let prev_ids: Vec<u64> = match mcp::send_ipc(&IpcRequest::Status)? {
                IpcData::Status(st) => st.windows.into_iter().map(|w| w.id).collect(),
                _ => Vec::new(),
            };
            let IpcData::Spawn(spawn) = mcp::send_ipc(&IpcRequest::Spawn {
                command,
                env: env_map,
                width,
                height,
                isolate_dbus,
                preset: Some(preset),
            })?
            else {
                bail!("unexpected IPC response for Spawn");
            };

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
    let mut checks: Vec<DoctorCheck> = Vec::new();

    // 1. XDG_RUNTIME_DIR
    let rdir = crate::protocol::runtime_dir();
    if rdir.is_dir() {
        checks.push(DoctorCheck {
            name: "runtime_dir",
            status: "ok",
            detail: rdir.display().to_string(),
            hint: None,
        });
    } else {
        checks.push(DoctorCheck {
            name: "runtime_dir",
            status: "fail",
            detail: format!("{} does not exist", rdir.display()),
            hint: Some("Ensure XDG_RUNTIME_DIR is set and writable."),
        });
    }

    // 2. Host Wayland display (required for attach/detach; optional for pure headless)
    match crate::protocol::discover_host_wayland_display() {
        Some(disp) => checks.push(DoctorCheck {
            name: "host_wayland",
            status: "ok",
            detail: format!("WAYLAND_DISPLAY={disp}"),
            hint: None,
        }),
        None => checks.push(DoctorCheck {
            name: "host_wayland",
            status: "warn",
            detail: "no Wayland display socket found".into(),
            hint: Some("Headless mode works, but live attach/detach requires a Wayland session."),
        }),
    }

    // 3. GPU DRM render node (/dev/dri/renderD*)
    let mut render_nodes: Vec<std::path::PathBuf> = std::fs::read_dir("/dev/dri")
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("renderD"))
        })
        .collect();
    render_nodes.sort();
    if let Some(node) = render_nodes.first() {
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(node)
        {
            Ok(_) => checks.push(DoctorCheck {
                name: "gpu_render_node",
                status: "ok",
                detail: format!("{} (rw)", node.display()),
                hint: None,
            }),
            Err(err) => checks.push(DoctorCheck {
                name: "gpu_render_node",
                status: "warn",
                detail: format!("{} ({err})", node.display()),
                hint: Some(
                    "Add your user to the 'render' / 'video' group for GPU DMA-BUF acceleration.",
                ),
            }),
        }
    } else {
        checks.push(DoctorCheck {
            name: "gpu_render_node",
            status: "warn",
            detail: "no /dev/dri/renderD* found".into(),
            hint: Some("Will fall back to software wl_shm rendering."),
        });
    }

    match find_in_path("Xwayland") {
        Some(p) => checks.push(DoctorCheck {
            name: "xwayland",
            status: "ok",
            detail: p.display().to_string(),
            hint: None,
        }),
        None => checks.push(DoctorCheck {
            name: "xwayland",
            status: "warn",
            detail: "not found in PATH".into(),
            hint: Some("Install Xwayland for X11 apps."),
        }),
    }

    for (name, binary) in [
        ("dbus_daemon", "dbus-daemon"),
        ("dbus_run_session", "dbus-run-session"),
    ] {
        match find_in_path(binary) {
            Some(p) => checks.push(DoctorCheck {
                name,
                status: "ok",
                detail: p.display().to_string(),
                hint: None,
            }),
            None => checks.push(DoctorCheck {
                name,
                status: "warn",
                detail: "not found in PATH".into(),
                hint: Some(
                    "Install dbus for preset='dbus'/'ephemeral' single-instance app isolation.",
                ),
            }),
        }
    }

    // 6. AT-SPI2 accessibility bus / registry (optional, for include_elements)
    if let Ok(explicit) = std::env::var("AT_SPI_BUS_ADDRESS") {
        if !explicit.is_empty() {
            checks.push(DoctorCheck {
                name: "at_spi2",
                status: "ok",
                detail: format!("inherited AT_SPI_BUS_ADDRESS={explicit}"),
                hint: None,
            });
        } else if let Some(addr) = compositor::a11y::query_host_a11y_bus_address() {
            checks.push(DoctorCheck {
                name: "at_spi2",
                status: "ok",
                detail: format!("host org.a11y.Bus ({addr})"),
                hint: None,
            });
        } else if let Some(p) = compositor::a11y::find_atspi_registryd() {
            checks.push(DoctorCheck {
                name: "at_spi2",
                status: "ok",
                detail: p.display().to_string(),
                hint: None,
            });
        } else {
            checks.push(DoctorCheck {
                name: "at_spi2",
                status: "warn",
                detail: "host org.a11y.Bus unavailable and at-spi2-registryd not found".into(),
                hint: Some("Install at-spi2-core to enable AT-SPI2 UI element trees (include_elements=true)."),
            });
        }
    } else if let Some(addr) = compositor::a11y::query_host_a11y_bus_address() {
        checks.push(DoctorCheck {
            name: "at_spi2",
            status: "ok",
            detail: format!("host org.a11y.Bus ({addr})"),
            hint: None,
        });
    } else if let Some(p) = compositor::a11y::find_atspi_registryd() {
        checks.push(DoctorCheck {
            name: "at_spi2",
            status: "ok",
            detail: p.display().to_string(),
            hint: None,
        });
    } else {
        checks.push(DoctorCheck {
            name: "at_spi2",
            status: "warn",
            detail: "host org.a11y.Bus unavailable and at-spi2-registryd not found".into(),
            hint: Some(
                "Install at-spi2-core to enable AT-SPI2 UI element trees (include_elements=true).",
            ),
        });
    }

    // 7. fontconfig fc-match (optional, for smooth TrueType popover labels)
    match find_in_path("fc-match") {
        Some(p) => checks.push(DoctorCheck {
            name: "fontconfig",
            status: "ok",
            detail: p.display().to_string(),
            hint: None,
        }),
        None => checks.push(DoctorCheck {
            name: "fontconfig",
            status: "warn",
            detail: "fc-match not found in PATH".into(),
            hint: Some(
                "Install fontconfig for smooth TrueType labels in the attached pill popover.",
            ),
        }),
    }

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
