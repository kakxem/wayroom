use super::*;
use crate::protocol::SeatPosition;

pub(super) struct InputSeat {
    pub generation: u64,
    pub presses: std::collections::VecDeque<(Serial, ClientId, Instant)>,
    pub lease: Option<std::os::unix::net::UnixStream>,
    pub preallocated: bool,
    pub name: Option<String>,
    pub device: Seat<WayroomState>,
    pub cursor: Option<Cursor>,
}

pub(super) struct Cursor {
    window: u64,
    point: Option<(f64, f64)>,
    updated: Instant,
    click: Option<Instant>,
    action: Option<(Instant, String)>,
}

impl InputSeat {
    // Activation tokens must belong to a real press on this seat.
    pub(super) fn input_serial(&mut self, pressed: bool) -> Serial {
        let serial = SERIAL_COUNTER.next_serial();
        if pressed {
            let focus = self.device.get_keyboard().and_then(|k| k.current_focus());
            if let Some(client) = focus.and_then(|s| s.client()) {
                // Both presses of a double click can precede the first token request.
                self.presses.truncate(7);
                self.presses
                    .push_front((serial, client.id(), Instant::now()));
            }
        }
        serial
    }

    pub(super) fn active(&self) -> bool {
        self.device.get_keyboard().is_some()
    }

    pub(super) fn forget_window(&mut self, id: u64) {
        if self.cursor.as_ref().is_some_and(|c| c.window == id) {
            self.cursor = None;
        }
    }
}

impl WayroomState {
    pub(super) fn multiseat(&self) -> bool {
        self.seats.iter().skip(1).any(InputSeat::active)
    }

    pub fn seat_generation(&self, id: usize) -> u64 {
        self.seats[id].generation
    }

    // Check at dispatch time so two clients arriving together see each other.
    pub fn entry_result(&self, seat: usize, id: u64) -> crate::IpcData {
        use crate::IpcData::{Handled, SharedWindow};
        let present = |s: &InputSeat| s.cursor.as_ref().is_some_and(|c| c.window == id);
        if self.seats.get(seat).is_some_and(present) {
            return Handled;
        }
        let seats: Vec<_> = self
            .seats
            .iter()
            .enumerate()
            .filter_map(|(id, s)| present(s).then_some(id))
            .collect();
        if seats.is_empty() {
            Handled
        } else {
            SharedWindow { seats }
        }
    }

    pub fn inject_seat_input(
        &mut self,
        seat: usize,
        id: u64,
        event: WindowInputEvent,
    ) -> Result<()> {
        anyhow::ensure!(
            self.seats.get(seat).is_some_and(InputSeat::active),
            "seat {seat} is not active"
        );
        let index = self
            .windows
            .iter()
            .position(|w| w.id == id)
            .context("unknown window")?;
        let input = self.inject_window_input(seat, id, event)?;
        let cursor = &mut self.seats[seat].cursor;
        if let Some(old) = cursor.as_ref().filter(|c| c.window != id) {
            self.dirty_attached_windows.push(old.window);
            *cursor = None;
        }
        let now = Instant::now();
        let current = cursor.get_or_insert(Cursor {
            window: id,
            point: None,
            updated: now,
            click: None,
            action: None,
        });
        current.updated = now;
        if let Some(label) = input.label {
            self.windows[index].action_seat = seat;
            current.action = Some((now, label));
        }
        if let Some(p) = input.point {
            self.windows[index].cursor_seat = seat;
            current.point = Some(p);
        }
        if input.click {
            current.click = Some(now);
        }
        Ok(())
    }

    pub(super) fn positions(&self, id: u64) -> impl Iterator<Item = SeatPosition> + '_ {
        self.seats.iter().enumerate().filter_map(move |(i, a)| {
            let c = a.cursor.as_ref().filter(|c| c.window == id)?;
            Some(SeatPosition {
                name: a.name.clone(),
                seat: i,
                x: c.point.map(|p| p.0),
                y: c.point.map(|p| p.1),
                action: c
                    .action
                    .as_ref()
                    .filter(|(at, _)| at.elapsed() < std::time::Duration::from_millis(1400))
                    .map(|(_, label)| label.clone()),
                age_ms: c.updated.elapsed().as_millis() as u64,
            })
        })
    }

    pub(super) fn seat_cursors(&self, id: u64) -> Option<Vec<(u64, AiCursorOverlay)>> {
        if !self.multiseat() {
            return None;
        }
        Some(
            self.positions(id)
                .filter_map(|p| {
                    let clicked = self.seats[p.seat].cursor.as_ref().and_then(|c| c.click);
                    Some((
                        p.seat as u64,
                        AiCursorOverlay {
                            x: p.x?,
                            y: p.y?,
                            alpha: 1.,
                            size: 36,
                            active: p.age_ms < 1500,
                            clicking: clicked.is_some_and(|t| t.elapsed().as_millis() < 350),
                        },
                    ))
                })
                .collect(),
        )
    }
}

impl WayroomState {
    // A client holds this socket open for its lifetime, including long idle periods.
    pub fn acquire_seat(
        &mut self,
        stream: std::os::unix::net::UnixStream,
    ) -> Result<crate::IpcData> {
        self.reap_seats();
        let id = match self.seats.iter().position(|s| {
            s.preallocated
                && s.lease.is_none()
                && s.active()
                && s.cursor.is_none()
                && s.name.is_none()
        }) {
            Some(id) => id,
            None => self.create_seat()?,
        };
        self.seats[id].lease = Some(stream);
        Ok(crate::IpcData::Seats(vec![id]))
    }

    pub fn reap_seats(&mut self) {
        for id in 0..self.seats.len() {
            self.reap_seat(id);
        }
    }

    pub fn reap_seat(&mut self, id: usize) {
        if self.seats[id]
            .lease
            .as_ref()
            .is_some_and(crate::mcp::disconnected)
        {
            self.seats[id].lease = None;
            self.clear_seat(id, !self.seats[id].preallocated);
        }
    }

    fn clear_seat(&mut self, id: usize, remove: bool) {
        for index in 0..self.windows.len() {
            self.release_current(id, index);
            let win = &mut self.windows[index];
            let clear_pointer = win.cursor_seat == id && win.ai_cursor_pos.take().is_some();
            let clear_action = win.action_seat == id && win.action_label.take().is_some();
            if clear_pointer {
                win.ai_cursor_from = None;
                win.ai_cursor_moved_at = None;
                win.ai_cursor_last_active = None;
                win.ai_cursor_last_click = None;
                win.cursor_entered = None;
                win.cursor_exited = None;
            }
            if clear_pointer || clear_action {
                win.dirty = true;
                self.dirty_attached_windows.push(win.id);
            }
        }
        let serial = SERIAL_COUNTER.next_serial();
        if let Some(kbd) = self.seats[id].device.get_keyboard() {
            kbd.unset_grab(self);
            kbd.set_focus(self, None, serial);
            kbd.with_xkb_state(self, |mut ctx| ctx.set_modifier_mask(0, 0, 0, 0));
        }
        if let Some(ptr) = self.seats[id].device.get_pointer() {
            let time = InputTime::now();
            ptr.unset_grab(self, serial, time);
            ptr.motion(
                self,
                None,
                &MotionEvent {
                    location: ptr.current_location(),
                    serial,
                    time,
                },
            );
            ptr.frame(self);
        }
        let slot = &mut self.seats[id];
        slot.generation = slot.generation.wrapping_add(1);
        slot.presses.clear();
        // The wl_seat global survives reuse. Its activation tokens must not.
        self.xdg_activation_state
            .retain_tokens(|_, data| match &data.serial {
                Some((_, resource)) => {
                    Seat::<Self>::from_resource(resource).as_ref() != Some(&slot.device)
                }
                None => id != 0,
            });
        slot.name = None;
        if let Some(cursor) = slot.cursor.take() {
            self.dirty_attached_windows.push(cursor.window);
        }
        if !remove {
            return;
        }
        slot.device.remove_pointer();
        slot.device.remove_keyboard();
        // Single-seat rendering resumes at seat 0's own position.
        if self.multiseat() {
            return;
        }
        let Some(c) = self.seats[0].cursor.as_ref().filter(|c| c.point.is_some()) else {
            return;
        };
        if let Some(win) = self.windows.iter_mut().find(|w| w.id == c.window) {
            win.cursor_seat = 0;
            win.ai_cursor_pos = c.point;
            win.ai_cursor_last_active = Some(c.updated);
            win.cursor_exited = None;
            win.dirty = true;
            self.dirty_attached_windows.push(win.id);
        }
    }

    fn create_seat(&mut self) -> Result<usize> {
        let id = self
            .seats
            .iter()
            .position(|s| !s.active())
            .unwrap_or(self.seats.len());
        anyhow::ensure!(id < 32, "all 32 seats are active");
        if id == self.seats.len() {
            let device = self
                .seat_state
                .new_wl_seat(&self.display_handle, format!("seat{id}"));
            self.seats.push(InputSeat {
                device,
                generation: 0,
                presses: Default::default(),
                lease: None,
                preallocated: false,
                name: None,
                cursor: None,
            });
            for window in &mut self.windows {
                window.held.push(HeldInputs::default());
            }
        }
        let device = &mut self.seats[id].device;
        device.add_keyboard(Default::default(), 200, 25)?;
        device.add_pointer();
        Ok(id)
    }

    pub fn manage_seats(&mut self, command: crate::control::SeatCommand) -> Result<crate::IpcData> {
        use crate::control::SeatCommand::*;
        self.reap_seats();
        let ids = match command {
            List => self
                .seats
                .iter()
                .enumerate()
                .filter(|(_, s)| s.active())
                .map(|(i, _)| i)
                .collect(),
            Create => vec![self.create_seat()?],
            Name { id, name } => {
                let slot = self
                    .seats
                    .get_mut(id)
                    .filter(|s| s.active())
                    .context("seat is not active")?;
                let name = name.trim();
                anyhow::ensure!(
                    name.chars().count() <= 32 && !name.chars().any(char::is_control),
                    "seat names must be at most 32 characters without controls"
                );
                slot.name = (!name.is_empty()).then(|| name.to_owned());
                vec![id]
            }
            Remove { id } => {
                anyhow::ensure!(id != 0, "seat0 is permanent");
                anyhow::ensure!(
                    self.seats.get(id).is_some_and(InputSeat::active),
                    "seat {id} is not active"
                );
                anyhow::ensure!(
                    self.seats[id].lease.is_none(),
                    "seat is in use by an MCP connection"
                );
                self.seats[id].preallocated = false;
                self.clear_seat(id, true);
                vec![id]
            }
        };
        Ok(crate::IpcData::Seats(ids))
    }
}
