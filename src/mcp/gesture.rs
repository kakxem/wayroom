use super::*;
use crate::protocol::KeyState::{Pressed, Released};

// A batch owns its presses. Never leave one behind after a failed step.
#[derive(Default)]
pub(super) struct Gesture {
    pub instance: Option<DaemonInstance>,
    pub id: u64,
    pub seat: usize,
    pub point: Option<(f64, f64)>,
    pub button: Option<PointerButton>,
    pub keys: Vec<u32>,
    pub warnings: Vec<String>,
}

impl Gesture {
    // An error in a later step must not hide a warning about input already sent.
    pub fn run<T>(batch: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let mut gesture = Self::default();
        let result = batch(&mut gesture);
        if gesture.warnings.is_empty() {
            result
        } else {
            result.with_context(|| gesture.warnings.join(" "))
        }
    }

    pub fn target(&mut self, id: u64) -> Result<()> {
        if self.id != id {
            if self.button.is_some() || !self.keys.is_empty() {
                bail!("release held inputs before changing windows");
            }
            self.point = None;
            self.id = id;
        }
        Ok(())
    }

    pub fn send(&mut self, event: WindowInputEvent) -> Result<()> {
        let id = self.id;
        let req = IpcRequest::WindowInput { instance: self.instance, seat: self.seat, id, event };
        if let IpcData::SharedWindow { seats } = send_ipc_with_autostart(&req, false)? {
            self.warnings.push(format!(
                "Window {id} is shared with seats {seats:?}. Input may interfere with their actions."
            ));
        }
        Ok(())
    }

    pub fn key(&mut self, keycode: u32, down: bool) -> Result<()> {
        if self.keys.contains(&keycode) == down {
            bail!("unmatched or repeated key press");
        }
        if down {
            self.keys.push(keycode);
        }
        self.send(WindowInputEvent::Key {
            keycode,
            state: if down { Pressed } else { Released },
        })?;
        if !down {
            self.keys.retain(|k| *k != keycode);
        }
        Ok(())
    }

    pub fn mouse(
        &mut self,
        button: PointerButton,
        down: bool,
        point: Option<(f64, f64)>,
    ) -> Result<()> {
        let (x, y) = point
            .or(self.point)
            .context("move the pointer first or provide x and y")?;
        if (down && self.button.is_some()) || (!down && self.button != Some(button)) {
            bail!("unmatched or repeated mouse press");
        }
        self.point = Some((x, y));
        if down {
            self.button = Some(button);
        }
        self.send(WindowInputEvent::PointerButton {
            x,
            y,
            button,
            state: if down { Pressed } else { Released },
        })?;
        if !down {
            self.button = None;
        }
        Ok(())
    }

    pub fn motion(&mut self, step: &Value, (x, y): (f64, f64)) -> Result<()> {
        let count = opt_u32(step, "steps")?.unwrap_or(1);
        let delay = opt_u32(step, "step_delay_ms")?.unwrap_or(12);
        if !(1..=60).contains(&count) || !(1..=50).contains(&delay) {
            bail!("move requires 1–60 steps and 1–50 ms per step");
        }
        let (sx, sy) = self.point.unwrap_or((x, y));
        if count == 1 || (sx, sy) == (x, y) {
            self.send(WindowInputEvent::PointerMotion { x, y })?;
            self.point = Some((x, y));
            return Ok(());
        }
        let start = Instant::now();
        for i in 1..=count {
            let at = Duration::from_millis(u64::from(delay * i));
            std::thread::sleep(at.saturating_sub(start.elapsed()));
            let t = f64::from(i) / f64::from(count);
            let (x, y) = (sx + (x - sx) * t, sy + (y - sy) * t);
            self.send(WindowInputEvent::PointerStep { x, y })?;
            self.point = Some((x, y));
        }
        Ok(())
    }

    pub fn release(&mut self) -> Result<()> {
        if let Some(b) = self.button {
            self.mouse(b, false, None)?;
        }
        while let Some(&k) = self.keys.last() {
            self.key(k, false)?;
        }
        Ok(())
    }
}

impl Drop for Gesture {
    fn drop(&mut self) {
        if let Some(b) = self.button {
            let _ = self.mouse(b, false, None);
        }
        while let Some(keycode) = self.keys.pop() {
            let _ = self.send(WindowInputEvent::Key {
                keycode,
                state: Released,
            });
        }
    }
}
