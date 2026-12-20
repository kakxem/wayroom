use super::{default_ipc_socket_path, ipc_at, text_json, IpcRequest, McpSessionCache};
use crate::{control, record::Options};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::{
    cell::RefCell,
    collections::HashMap,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread::JoinHandle,
};

pub(super) fn session_schema() -> Value {
    json!({
        "name":"wayroom_session",
        "description":"List named sessions, create and select one, select an existing one, or stop a named session and its apps. Omit name on select to restore the initial connection. Window IDs belong to one session. Check status after switching.",
        "inputSchema":{"type":"object","required":["action"],"additionalProperties":false,
          "properties":{"action":{"type":"string","enum":["list","create","select","stop"]},
          "name":{"type":"string","pattern":"^[a-zA-Z0-9_-]{1,40}$"}}}
    })
}

pub(super) fn record_schema() -> Value {
    json!({
        "name":"wayroom_record",
        "description":"Record a background MP4 at up to 60 fps by default. Supply a new absolute path. The default follows focus and needs an open window. Use windows=all or active to start a grid before apps open. Check status or stop to finalize before reading the file. One recording per session per MCP connection.",
        "inputSchema":{"type":"object","required":["action"],"additionalProperties":false,
          "properties":{"action":{"type":"string","enum":["start","status","stop"]},
          "path":{"type":"string","description":"Absolute local output path, required on start"},
          "id":{"type":"integer","minimum":1},
          "windows":{"type":"string","description":"Grid of all, active or comma-separated IDs. Excludes id."},
          "adaptive":{"type":"boolean","default":false,"description":"Fit grid resolution to the initial windows, up to 1920x1080."},
          "active_ms":{"type":"integer","minimum":1},
          "cursor":{"type":"integer","minimum":0,"maximum":31,"description":"Only show this cursor in grid mode."},
          "no_cursor":{"type":"boolean","default":false,"description":"Hide the agent pointer and click effects. In grids also hide seat labels and actions."},
          "no_actions":{"type":"boolean","default":false,"description":"Hide action labels and icons."},
          "deferred":{"type":"boolean","default":false,"description":"Render indicators and transitions after capture. Stop waits for export. Uses temporary disk space. Unavailable for grids."},
          "no_transitions":{"type":"boolean","default":false,"description":"Disable window transitions and cursor handoffs."},
          "no_title":{"type":"boolean","default":false,"description":"Hide the window number and title."},
          "clean":{"type":"boolean","default":false,"description":"Omit the window label, agent cursor and action indicators."},
          "fps":{"type":"integer","minimum":1,"maximum":120,"default":60},
          "duration":{"type":"integer","minimum":1,"maximum":86400,"description":"Seconds, otherwise record until stopped"},
          "codec":{"type":"string","enum":["h264","av1"],"default":"h264","description":"AV1 requires hardware support."},
          "encoder":{"type":"string","enum":["auto","vaapi","nvenc","vulkan","v4l2","cpu"],"default":"auto"},
          "device":{"type":"string","description":"VA-API render node"}}}
    })
}

// The stdio dispatcher processes one request at a time. Never mutate the
// environment while worker threads are running. Each recorder owns its socket.
thread_local! {
    static SELECTED: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}
pub(super) fn socket() -> PathBuf {
    SELECTED
        .with(|s| s.borrow().clone())
        .unwrap_or_else(default_ipc_socket_path)
}

fn current_name() -> Option<String> {
    let path = socket();
    let name = path
        .file_name()?
        .to_str()?
        .strip_prefix("wayroom-session-")?
        .strip_suffix(".sock")?;
    (control::session_path(name).ok()? == path).then(|| name.to_owned())
}

fn switch(cache: &mut McpSessionCache, path: Option<PathBuf>) {
    let previous = socket();
    SELECTED.with(|s| s.replace(path));
    if socket() != previous { cache.seats.clear(); }
    cache.last_window_captures.clear();
    cache.last_focus = None;
}

pub(super) fn session(cache: &mut McpSessionCache, args: &Value) -> Result<Vec<Value>> {
    let action = args["action"].as_str().context("missing action")?;
    let path = args
        .get("name")
        .map(|n| control::session_path(n.as_str().context("expected name")?))
        .transpose()?;
    match action {
        "list" => (),
        "select" if path.is_none() => switch(cache, None),
        "create" | "select" => {
            let path = path.context("missing session name")?;
            ipc_at(&path, &IpcRequest::Status, action == "create")?;
            switch(cache, Some(path));
        }
        "stop" => {
            let path = path.context("stop requires a named session")?;
            if let Some(recording) = cache.management.jobs.get_mut(&path) {
                recording.refresh()?;
                if recording.worker.is_some() {
                    bail!("stop the recording in that session first")
                }
            }
            ipc_at(&path, &IpcRequest::StopSession, false)?;
            // StopSession acknowledges the request before the event loop unlinks
            // the socket. Wait for teardown before returning an updated list.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while path.exists() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            cache.management.jobs.remove(&path);
            if path == socket() {
                switch(cache, None)
            }
            if path.exists() {
                bail!("session shutdown requested but socket still present")
            }
        }
        _ => bail!("unknown session action"),
    }
    Ok(vec![text_json(
        &json!({"selected":current_name(),"sessions":control::sessions()?}),
    )])
}

#[derive(Default)]
pub(super) struct Management {
    jobs: HashMap<PathBuf, Recording>,
}

struct Recording {
    path: PathBuf,
    encoder: &'static str,
    cancel: Arc<AtomicBool>,
    worker: Option<JoinHandle<Result<()>>>,
    error: Option<String>,
}

impl Recording {
    fn finish(&mut self) -> Result<()> {
        if let Some(worker) = self.worker.take() {
            self.cancel.store(true, Ordering::Relaxed);
            if let Err(e) = worker
                .join()
                .unwrap_or_else(|_| Err(anyhow::anyhow!("recorder panicked")))
            {
                self.error = Some(format!("{e:#}"));
                return Err(e);
            }
        }
        Ok(())
    }

    fn refresh(&mut self) -> Result<()> {
        if self.worker.as_ref().is_some_and(JoinHandle::is_finished) {
            self.finish()?
        }
        Ok(())
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

impl Management {
    pub(super) fn record(&mut self, args: &Value) -> Result<Vec<Value>> {
        let path = socket();
        let action = args["action"].as_str().context("missing action")?;
        if let Some(job) = self.jobs.get_mut(&path) {
            job.refresh()?
        }
        match action {
            "start" => {
                if self.jobs.get(&path).is_some_and(|job| job.worker.is_some()) {
                    bail!("already recording")
                }
                let options = Options::from_mcp(args)?;
                let output = options.output.clone();
                let cancel = Arc::new(AtomicBool::new(false));
                let flag = cancel.clone();
                let target = path.clone();
                let (tx, rx) = mpsc::channel();
                let worker = std::thread::Builder::new()
                    .name("wayroom-record".into())
                    .spawn(move || options.record(&target, &flag, Some(tx)))?;
                let mut job = Recording {
                    path: output,
                    encoder: "",
                    cancel,
                    worker: Some(worker),
                    error: None,
                };
                job.encoder = match rx.recv() {
                    Ok(encoder) => encoder,
                    Err(_) => {
                        job.finish()?;
                        bail!("recording ended before the first frame")
                    }
                };
                self.jobs.insert(path.clone(), job);
            }
            "status" => (),
            "stop" => self
                .jobs
                .get_mut(&path)
                .context("no recording in this session")?
                .finish()?,
            _ => bail!("unknown recording action"),
        }
        let result = match self.jobs.get(&path) {
            None => json!({"recording":false,"state":"idle"}),
            Some(job) => {
                json!({"recording":job.worker.is_some(),"path":job.path,"encoder":job.encoder,
                "state":if job.worker.is_some(){"recording"}else if job.error.is_some(){"failed"}else{"finished"},
                "error":job.error})
            }
        };
        Ok(vec![text_json(&result)])
    }
}
