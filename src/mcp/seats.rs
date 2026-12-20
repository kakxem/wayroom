use super::*;
use crate::control::SeatCommand;

pub(super) fn schema() -> Value {
    json!({
        "name":"wayroom_seat",
        "description":"Acquire or name this connection's seat. Create extra seats for wayroom_act(seat=...) on a shared connection. Release leased seats by ID or omit id for the default. Disconnecting releases all leases.",
        "inputSchema":{"type":"object","required":["action"],"additionalProperties":false,
          "properties":{"action":{"type":"string","enum":["list","acquire","create","name","release"]},
          "id":{"type":"integer","minimum":0,"maximum":31},"name":{"type":"string","maxLength":32}}}
    })
}

#[derive(Default)]
pub(super) struct Seats {
    pub automatic: bool,
    default: Option<usize>,
    leases: HashMap<usize, UnixStream>,
}

impl Seats {
    pub fn clear(&mut self) {
        self.leases.clear();
        self.default = None;
    }

    fn refresh(&mut self) {
        self.leases.retain(|_, s| !disconnected(s));
        self.default = self.default.filter(|i| self.leases.contains_key(i));
    }

    fn acquire(&mut self) -> Result<usize> {
        let (IpcData::Seats(ids), stream) =
            request(&management::socket(), &IpcRequest::AcquireSeat, true, None)?
        else {
            bail!("missing seat response")
        };
        let id = *ids.first().context("missing seat")?;
        self.refresh();
        self.leases.insert(id, stream);
        // Existing Wayland clients need a registry round trip before their first key.
        if id != 0 {
            std::thread::sleep(Duration::from_millis(60));
        }
        Ok(id)
    }

    pub fn send(&self, id: usize, req: &IpcRequest) -> Result<IpcData> {
        request(&management::socket(), req, true, self.leases.get(&id)).map(|(data, _)| data)
    }

    pub fn status(&self, id: usize) -> Result<crate::protocol::DaemonStatus> {
        let IpcData::Status(st) = self.send(id, &IpcRequest::Status)? else {
            bail!("missing status")
        };
        Ok(st)
    }

    pub fn current(&mut self) -> Result<usize> {
        if !self.automatic {
            return seat_id();
        }
        self.refresh();
        if let Some(id) = self.default {
            return Ok(id);
        }
        let id = self.acquire()?;
        self.default = Some(id);
        Ok(id)
    }

    pub fn call(&mut self, args: &Value) -> Result<Vec<Value>> {
        let action = args["action"].as_str().context("missing seat action")?;
        let name = args
            .get("name")
            .map(|v| v.as_str().context("expected name"))
            .transpose()?;
        if let Some(n) = name {
            anyhow::ensure!(
                n.chars().count() <= 32 && !n.chars().any(char::is_control),
                "invalid seat name"
            );
        }
        let id = opt_u32(args, "id")?.map(|n| n as usize);
        let id = match action {
            "list" => {
                let IpcData::Seats(ids) = send_ipc(&IpcRequest::Seats(SeatCommand::List))? else {
                    bail!("missing seat list")
                };
                self.refresh();
                let current = if self.automatic {
                    self.default
                } else {
                    Some(seat_id()?)
                };
                return Ok(vec![text_json(
                    &json!({"seats":ids,"current":current,"leased":self.leases.keys().collect::<Vec<_>>()}),
                )]);
            }
            "acquire" => self.current()?,
            "create" => self.acquire()?,
            "name" => {
                name.context("expected name")?;
                match id {
                    Some(id) => id,
                    None => self.current()?,
                }
            }
            "release" => {
                let id = id.or(self.default).context("no default lease")?;
                self.leases
                    .remove(&id)
                    .context("seat not leased by this connection")?;
                if self.default == Some(id) {
                    self.default = None;
                }
                return Ok(vec![text_json(&json!({"released":id}))]);
            }
            _ => bail!("unknown seat action"),
        };
        if let Some(name) = name {
            self.send(id, &IpcRequest::Seats(SeatCommand::Name {
                id,
                name: name.to_owned(),
            }))?;
        }
        Ok(vec![text_json(&json!({"seat":id}))])
    }
}
