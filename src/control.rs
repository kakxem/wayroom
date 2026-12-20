use crate::{mcp, protocol::runtime_dir};
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::path::PathBuf;

pub fn session_path(name: &str) -> Result<PathBuf> {
    if name.is_empty()
        || name.len() > 40
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        bail!("invalid session name")
    }
    Ok(runtime_dir().join(format!("wayroom-session-{name}.sock")))
}

pub fn select(name: &str) -> Result<()> {
    std::env::set_var("WAYROOM_SOCKET", session_path(name)?);
    std::env::set_var("WAYROOM_NAMED", "1");
    Ok(())
}
#[derive(clap::Subcommand)]
pub enum Session {
    Create {
        name: String,
    },
    /// End the named session and its applications.
    Stop {
        name: String,
    },
    List,
}
#[derive(Debug, Clone, clap::Subcommand, serde::Serialize, serde::Deserialize)]
pub enum SeatCommand {
    /// Set a display name for recordings. An empty name clears it.
    Name { id: usize, name: String },
    Create,
    List,
    Remove { id: usize },
}

#[derive(clap::Subcommand)]
pub enum Control {
    /// Manage virtual keyboards and pointers in this session.
    Seat {
        #[command(subcommand)]
        command: SeatCommand,
    },
    Observe {
        id:u64,
        #[arg(long)] name:Option<String>,
        #[arg(long)] text:Option<String>,
        #[arg(long)] role:Option<String>,
        #[arg(long)] enabled:Option<bool>,
    },
    WaitFor {id:u64, #[arg(long)]text:String,#[arg(long,default_value_t=5000)]timeout_ms:u64},
    Session {
        #[command(subcommand)]
        command: Session,
    },
    Capture {
        id: u64,
        #[arg(short, long, default_value = "capture.png")]
        output: PathBuf,
    },
    Click {
        id: u64,
        #[arg(required_unless_present="reference", conflicts_with="reference")]
        x: Option<f64>,
        #[arg(requires="x",required_unless_present="reference")]
        y: Option<f64>,
        #[arg(long="ref")]
        reference:Option<String>,
        #[arg(long, default_value = "left")]
        button: String,
    },
    Type {
        id: u64,
        text: String,
        #[arg(long)]
        submit: bool,
    },
    Key {
        id: u64,
        key: String,
    },
    /// Run a JSON action array, or - for stdin. Coordinates are logical.
    Act {
        id: u64,
        actions: String,
        #[arg(long)]
        capture: Option<PathBuf>,
    },
    Resize {
        id: u64,
        width: u32,
        height: u32,
    },
    Close {
        id: u64,
    },
    /// Wait for a matching window or for an attached window to return to the background.
    Wait {
        #[arg(long)]
        app_id: Option<String>,
        #[arg(long)]
        title: Option<String>,
        /// Wait until this window is detached. Does not detach it.
        #[arg(long, value_name = "ID", conflicts_with_all = ["app_id", "title"])]
        detached: Option<u64>,
        /// Timeout in milliseconds (60000 with --detached).
        #[arg(long, default_value_t = 5000, default_value_if("detached", clap::builder::ArgPredicate::IsPresent, "60000"))]
        timeout_ms: u64,
    },
    /// Record a window or follow the focused window in this session.
    Record(crate::record::Options),
}
fn capture(id: u64, path: PathBuf, instance: Option<crate::protocol::DaemonInstance>) -> Result<()> {
    let path = std::path::absolute(path)?;
    let data = mcp::send_ipc_with_autostart(&crate::IpcRequest::CaptureWindow {
        instance,
        id,
        path: path.to_string_lossy().into_owned(),
        max_dim: None,
    }, instance.is_none())?;
    println!("{}", serde_json::to_string(&data)?);
    Ok(())
}
impl Control {
    pub fn run(self) -> Result<()> {
        use Control::*;
        let (id, actions, out) = match self {
            Record(o) => return o.run(),
            Seat { command } => {
                let crate::IpcData::Seats(ids) = mcp::send_ipc(&crate::IpcRequest::Seats(command))? else {
                    bail!("unexpected seat response")
                };
                println!("{}", json!(ids));
                return Ok(());
            }
            Session { command } => {
                return match command {
                    self::Session::Create { name } => {
                        select(&name)?;
                        mcp::cli_call("wayroom_status", json!({}))
                    }
                    self::Session::Stop { name } => {
                        select(&name)?;
                        mcp::send_ipc_with_autostart(&crate::IpcRequest::StopSession, false)?;
                        Ok(())
                    }
                    self::Session::List => {
                        let names = sessions()?;
                        println!("{}", json!(names));
                        Ok(())
                    }
                }
            }
            Capture { id, output } => return capture(id, output, None),
            Close { id } => return mcp::cli_call("wayroom_close", json!({"id":id})),
            Resize { id, width, height } => {
                return mcp::cli_call(
                    "wayroom_resize",
                    json!({"id":id,"width":width,"height":height,"capture":false}),
                )
            }
            Wait { detached: Some(id), timeout_ms, .. } => {
                return mcp::cli_call("wayroom_wait_for_detach", json!({"id":id,"timeout_ms":timeout_ms}))
            }
            Wait {
                detached: None,
                app_id,
                title,
                timeout_ms,
            } => {
                return mcp::cli_call(
                    "wayroom_wait_window",
                    json!({"title_contains":title,"app_id":app_id,"timeout_ms":timeout_ms}),
                )
            }
            Observe{id,name,text,role,enabled}=>{
                let mut args=json!({"id":id,"name":name,"text":text,"role":role,"enabled":enabled});
                args.as_object_mut().unwrap().retain(|_,v|!v.is_null());
                return mcp::cli_call("wayroom_observe",args);
            },
            WaitFor{id,text,timeout_ms}=>(id,json!([{"action":"wait_for","text":text,"timeout_ms":timeout_ms}]),None),
            Click{id,x,y,button,reference}=>{let step=if let Some(r)=reference{json!({"action":"click","ref":r,"button":button})}else{json!({"action":"click","x":x,"y":y,"button":button})};(id,json!([step]),None)},
            Type { id, text, submit } => (
                id,
                json!([{"action":"type","text":text,"submit":submit}]),
                None,
            ),
            Key { id, key } => (id, json!([{"action":"key","key":key}]), None),
            Act {
                id,
                actions,
                capture,
            } => {
                let a: Value = if actions == "-" {
                    serde_json::from_reader(std::io::stdin())?
                } else {
                    serde_json::from_str(&actions)?
                };
                (id, a, capture)
            }
        };
        let instance = mcp::cli_call_with_instance(
            "wayroom_act",
            json!({"id":id,"actions":actions,"capture":false,"include_elements":false}),
        )?;
        if let Some(path) = out {
            capture(id, path, instance)?
        }
        Ok(())
    }
}

pub fn sessions() -> Result<Vec<String>> {
    let mut names = vec![];
    for entry in std::fs::read_dir(runtime_dir())? {
        let entry = entry?;
        let file = entry.file_name();
        let Some(name) = file.to_str().and_then(|s| s.strip_prefix("wayroom-session-"))
            .and_then(|s| s.strip_suffix(".sock")) else { continue };
        if session_path(name).is_ok() && std::os::unix::net::UnixStream::connect(entry.path()).is_ok() {
            names.push(name.to_owned());
        }
    }
    names.sort();
    Ok(names)
}
