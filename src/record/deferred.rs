//! Deferred recordings keep application frames separate from sanitized input.
//! All times originate in the compositor, including the individual drag steps.
use super::{patch::Patch, *};
use crate::{
    protocol::{CaptureResult, RecordedInput},
    render::{self, pixels::Rect, AiCursorOverlay, RenderedCapture},
};
use resvg::tiny_skia::{Pixmap, PixmapMut};
use std::{
    collections::{BTreeMap, VecDeque},
    fs,
    io::Write,
    path::Path,
    sync::mpsc::Sender,
};

#[derive(Default)]
pub(crate) struct InputLog {
    last_poll: Option<Instant>,
    queue: VecDeque<RecordedInput>,
    dropped: u64,
}
impl InputLog {
    pub fn active(&self) -> bool {
        self.last_poll
            .is_some_and(|t| t.elapsed() < Duration::from_secs(5))
    }
    pub fn push(&mut self, input: RecordedInput) {
        if self.queue.len() >= 1024 {
            self.dropped = self.queue.pop_front().unwrap().micros;
        }
        self.queue.push_back(input)
    }
    pub fn poll(&mut self, after: Option<u64>) -> Result<Vec<RecordedInput>> {
        if after.is_some_and(|t| t < self.dropped || !self.active()) {
            bail!("recording input history expired")
        }
        if !self.active() {
            self.queue.clear();
        }
        self.last_poll = Some(Instant::now());
        Ok(self
            .queue
            .iter()
            .filter(|e| after.is_some_and(|t| e.micros > t))
            .cloned()
            .collect())
    }
}

struct Frame {
    win: WindowInfo,
    cap: CaptureResult,
    patch: Patch,
}
type Frames = BTreeMap<u64, Frame>;

impl Options {
    pub(super) fn record_deferred(
        &self,
        socket: &Path,
        stop: &AtomicBool,
        mut ready: Option<Sender<&'static str>>,
        kind: &'static str,
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let raw = dir.path().join("source.rgba");
        let title = !self.overlays.no_title && render::warmup_font();
        let input = Source {
            socket: socket.to_owned(), path: raw.to_string_lossy().into_owned(),
            size: crate::protocol::CaptureSize::Video { title },
        };
        let mut frames = Frames::new();
        let mut inputs = Vec::new();
        let mut after = None;
        let mut first = None;
        let mut last = None;
        let start = Instant::now();
        let fps = u64::from(self.fps);
        let at = |tick: u64| (tick * 1_000_000).div_ceil(fps);
        let mut seq = 0;
        let elapsed = loop {
            // Poll once after stop to include the last committed app frame.
            let stopping = stop.load(Ordering::Relaxed);
            let IpcData::RecordPoll { now, windows, inputs: batch, .. } = input.poll(after, false)? else {
                bail!("missing recording metadata")
            };
            let received = Instant::now();
            after = Some(now);
            let elapsed = now - first.unwrap_or(now);
            let index = elapsed * fps / 1_000_000;
            inputs.extend(
                batch
                    .into_iter()
                    .filter(|e| self.id.is_none_or(|id| id == e.id)),
            );
            if first.is_some() && self.duration.is_some_and(|s| elapsed >= s * 1_000_000) {
                break elapsed;
            }
            let previous_id = frames.last_key_value().map(|(_, f)| f.win.id);
            let win = self.window(&windows, previous_id, false);
            if let Some(w) = win {
                let key = (
                    Revision::new(w),
                    title.then(|| (w.title.clone(), w.app_id.clone())),
                );
                if last.as_ref() != Some(&key) {
                    let path = dir.path().join(format!("src{seq}.lz4"));
                    seq += 1;
                    if let Some(Pixels { capture: mut cap, changes }) = input.capture(w.id)? {
                        // SourceCache already checks geometry. Replacing a tick or a
                        // caption still requires a frame independent of the previous image.
                        let same = frames.last_key_value().is_some_and(|(tick, f)| {
                            *tick < index && f.win.id == w.id
                                && (!title || (f.win.title == w.title && f.win.app_id == w.app_id))
                        });
                        let changes = if same { changes } else { None };
                        if let Some(patch) = Patch::capture(&path, &cap, changes)? {
                            cap.path = path.to_string_lossy().into_owned();
                            let frame = Frame { win: w.clone(), cap, patch };
                            if let Some(old) = frames.insert(index, frame) {
                                fs::remove_file(old.cap.path)?;
                            }
                        }
                        last = Some(key);
                        if first.is_none() {
                            first = Some(now);
                            self.announce(ready.take(), kind);
                        }
                    }
                }
            } else if self.id.is_some() || first.is_none() {
                break elapsed;
            }
            if stopping {
                break elapsed;
            }
            if first.is_none() && start.elapsed() > Duration::from_secs(3) {
                bail!("first frame timeout")
            }
            // Stay on the compositor clock, even after slow captures. A client
            // can submit just after the poll. Only retry in a newly empty slot
            // following an actual change, at most once per slot.
            let mut next = at(index + 1);
            if frames
                .last_key_value()
                .is_some_and(|(tick, _)| *tick + 1 == index)
            {
                let retry = at(index) + retry_delay(fps).as_micros() as u64;
                if elapsed < retry {
                    next = retry;
                }
            }
            wait_until(stop, received + Duration::from_micros(next - elapsed));
        };
        let origin = first.context("no frames captured")?;
        fs::remove_file(raw)?;
        let end = self
            .duration
            .map_or(elapsed, |limit| elapsed.min(limit * 1_000_000));
        let ticks = (end * self.fps as u64)
            .div_ceil(1_000_000)
            .max(frames.last_key_value().map_or(1, |(k, _)| k + 1));
        let output =
            tempfile::NamedTempFile::new_in(self.output.parent().context("invalid output path")?)?;
        self.encode(kind, Some(output.path()), |pipe| {
            self.export(pipe, frames, inputs, origin, ticks)
        })?;
        output.persist_noclobber(&self.output)?;
        Ok(())
    }
}

#[derive(Default)]
struct Indicator {
    point: Option<(f64, f64)>,
    glide: Option<(f64, f64, (f64, f64))>,
    action: Option<(String, f64)>,
    click_until: f64,
    held: bool,
}
impl Indicator {
    fn position(&self, t: f64) -> Option<(f64, f64)> {
        let (x, y) = self.point?;
        let Some((at, d, (a, b))) = self.glide else {
            return self.point;
        };
        let u = ((t - at) / d).clamp(0., 1.);
        let u = u * u * (3. - 2. * u);
        Some((a + u * (x - a), b + u * (y - b)))
    }
    fn apply(&mut self, t: f64, e: &RecordedInput) {
        if let Some((x, y)) = e.point {
            self.glide = self.position(t).filter(|_| e.glide).map(|(a, b)| {
                (
                    t,
                    crate::compositor::glide_seconds((x - a).hypot(y - b)),
                    (a, b),
                )
            });
            self.point = e.point;
        }
        if e.click {
            self.click_until = t + 0.35;
        }
        if self.held && !e.held {
            self.action = None;
            self.click_until = t;
        }
        self.held = e.held;
        if let Some(s) = &e.label {
            self.action = Some((s.clone(), t));
        }
    }
    // A direct click has no intermediate motion events. Only use idle time
    // before the press. Never replace the actual samples of a held gesture.
    fn approach(&self, t: f64, next: Option<(&RecordedInput, f64)>) -> Option<(i32, i32)> {
        let (e, remaining) = next?;
        if self.held || !e.click || self.glide.is_some_and(|(at, d, _)| t < at + d) {
            return None;
        }
        let (x, y) = self.point?;
        let (a, b) = e.point?;
        let d = crate::compositor::glide_seconds((a - x).hypot(b - y));
        if remaining >= d {
            return None;
        }
        let u = (1. - remaining / d).clamp(0., 1.);
        let u = u * u * (3. - 2. * u);
        Some((
            (x + (a - x) * u).round() as i32,
            (y + (b - y) * u).round() as i32,
        ))
    }
    fn visible(&self, t: f64, size: i32, opts: crate::protocol::RecordingOverlays) -> Visual<'_> {
        let action = self
            .action
            .as_ref()
            .filter(|_| !opts.no_actions)
            .and_then(|(label, at)| {
                let alpha = if self.held {
                    1.
                } else {
                    ((0.8 - (t - at)) / 0.18).clamp(0., 1.)
                };
                (alpha > 0.).then_some((label.as_str(), (alpha * 255.).round() as u8))
            });
        Visual {
            pos: if !opts.no_cursor || action.is_some() {
                self.position(t)
                    .map(|(x, y)| (x.round() as i32, y.round() as i32))
            } else {
                None
            },
            size: if opts.no_cursor { 0 } else { size },
            click: !opts.no_cursor && t < self.click_until,
            action,
        }
    }
}
#[derive(PartialEq, Debug)]
struct Visual<'a> {
    pos: Option<(i32, i32)>,
    size: i32,
    click: bool,
    action: Option<(&'a str, u8)>,
}

// Keep one sampled source and one fitted image. Each patch updates both
// before any transient action or cursor is painted.
struct Replay {
    source: Option<Pixmap>,
    base: RenderedCapture,
}

impl Replay {
    fn new() -> Self {
        Self {
            source: None,
            base: RenderedCapture {
                width: 1280,
                height: 720,
                origin_x: 0.,
                origin_y: 0.,
                scale: 1.,
                logical_width: 1280.,
                logical_height: 720.,
                rgba: vec![0; 1280 * 720 * 4],
            },
        }
    }

    fn apply(
        &mut self,
        frame: &Frame,
        title: bool,
        cache: &mut render::OverlayCache,
    ) -> Result<Vec<Rect>> {
        let cap = &frame.cap;
        let width = cap.width;
        let header = if title {
            cache.header(width, &frame.win, None)
        } else {
            &[]
        };
        let rows = header.len() as u32 / (width * 4);
        let height = cap.height + rows;
        let area = canvas::fit(width, height);
        let complete = frame.patch.complete();
        if self
            .source
            .as_ref()
            .is_none_or(|s| s.width() != width || s.height() != height)
        {
            if !complete {
                bail!("missing deferred source image")
            }
            self.source = Pixmap::new(width, height);
            self.base.rgba.fill(0);
        }
        let source = self
            .source
            .as_mut()
            .context("invalid deferred image size")?;
        let damage = frame.patch.apply(Path::new(&cap.path), source, rows)?;
        let clips = if complete {
            source.data_mut()[..header.len()].copy_from_slice(header);
            vec![Rect::full(area.w, area.h)]
        } else {
            damage::scaled(&damage, width, height, area)
        };
        let dest = PixmapMut::from_bytes(&mut self.base.rgba, 1280, 720).unwrap();
        render::pixels::blit(source.as_mut(), dest, area, &clips)?;
        let fit = (1280. / width as f64).min(720. / height as f64);
        let scale = fit * width as f64 / cap.logical_width;
        let y = area.y as f64 + rows as f64 * area.h as f64 / height as f64;
        self.base.scale = scale;
        self.base.origin_x = cap.origin_x - area.x as f64 / scale;
        self.base.origin_y = cap.origin_y - y / scale;
        self.base.logical_width = 1280. / scale;
        self.base.logical_height = 720. / scale;
        if complete {
            // Include the old letterbox when the source dimensions change.
            return Ok(vec![Rect::full(1280, 720)]);
        }
        Ok(clips
            .into_iter()
            .map(|r| Rect {
                x: r.x + area.x,
                y: r.y + area.y,
                ..r
            })
            .collect())
    }

    fn restore(&self, image: &mut Pixmap, changed: &[Rect]) {
        let pixels = image.data_mut();
        for r in changed {
            for y in r.y..r.y + r.h {
                let start = ((y * self.base.width + r.x) * 4) as usize;
                let range = start..start + r.w as usize * 4;
                pixels[range.clone()].copy_from_slice(&self.base.rgba[range]);
            }
        }
    }
}

impl Options {
    fn export(
        &self,
        pipe: &mut impl Write,
        frames: Frames,
        inputs: Vec<RecordedInput>,
        origin: u64,
        ticks: u64,
    ) -> Result<()> {
        stream::header(pipe, self.fps)?;
        let mut events = inputs.iter().peekable();
        let mut states = std::collections::HashMap::<u64, Indicator>::new();
        let mut previous = None;
        let mut outgoing = None;
        let mut switch = None;
        let fps = self.fps as f64;
        let mut changes = frames
            .iter()
            .take_while(|(k, _)| **k + 1 < ticks)
            .filter(|(_, f)| {
                let changed = previous.replace(f.win.id).is_some_and(|id| id != f.win.id);
                changed && !self.no_transitions
            })
            .map(|(k, _)| *k)
            .peekable();
        // Keep only the canvas and the outgoing image in memory.
        let mut replay = Replay::new();
        let mut canvas = canvas::Canvas::new();
        let mut rendered = Pixmap::new(1280, 720).unwrap();
        let mut covered = Vec::new();
        let mut blended_last = false;
        let mut cache = render::OverlayCache::default();
        let mut sources = frames.iter().peekable();
        while let Some((&index, frame)) = sources.next() {
            if index >= ticks {
                break;
            }
            let end = sources.peek().map_or(ticks, |(k, _)| ticks.min(**k));
            if changes.peek() == Some(&index) {
                changes.next();
                switch = Some(index);
                outgoing = Some(rendered.clone());
            }
            covered.extend(replay.apply(frame, !self.overlays.no_title, &mut cache)?);
            let base = &replay.base;
            fs::remove_file(&frame.cap.path)?;
            let id = frame.win.id;
            let mut prior = None;
            let state = states.entry(id).or_default();
            state.point = state.point.or(frame.win.pointer);
            for k in index..end {
                let t = k as f64 / fps;
                while let Some(e) = events
                    .next_if(|e| e.micros.saturating_sub(origin) * self.fps as u64 / 1_000_000 <= k)
                {
                    states.entry(e.id).or_default().apply(t, e);
                }
                let state = &states[&id];
                // Always finish on the incoming window, even if stop interrupts a fade.
                let age = switch
                    .filter(|_| k + 1 < ticks)
                    .map_or(1., |s| (k - s) as f64 / fps);
                let enter = ((age - transition::FADE) / 0.25).clamp(0., 1.);
                let exit = changes
                    .peek()
                    .map_or(1., |s| ((*s - k - 1) as f64 / fps / transition::FADE).min(1.));
                let mut v = state.visible(t, (44. * enter.min(exit)).round() as i32, self.overlays);
                if !self.overlays.no_cursor {
                    let next = events
                        .peek()
                        .filter(|e| e.id == id)
                        .map(|e| (*e, e.micros.saturating_sub(origin) as f64 / 1e6 - t));
                    v.pos = state.approach(t, next).or(v.pos);
                }
                let key = (
                    v.pos,
                    if v.pos.is_some() { v.size } else { 0 },
                    v.click,
                    v.action.map(|(s, a)| (s.to_owned(), a)),
                );
                if (switch.is_none() || age >= transition::FADE + 1. / fps)
                    && prior.as_ref() == Some(&key)
                    && k + 1 < ticks
                {
                    continue;
                }
                prior = Some(key);
                // Only the new source strips and the last overlay bounds
                // have to be restored from the fitted image.
                let mut damage = std::mem::take(&mut covered);
                replay.restore(&mut rendered, &damage);
                let mut target = render::OverlayTarget {
                    width: base.width,
                    height: base.height,
                    origin_x: base.origin_x,
                    origin_y: base.origin_y,
                    scale: base.scale,
                    rgba: rendered.data_mut(),
                };
                let point = v.pos.map(|(x, y)| (x as f64, y as f64));
                let anchor = point.unwrap_or((
                    base.origin_x + base.logical_width / 2.,
                    base.origin_y + 80. / base.scale,
                ));
                let cursor = point.filter(|_| v.size > 0).map(|(x, y)| AiCursorOverlay {
                    x,
                    y,
                    alpha: 1.,
                    size: v.size,
                    active: true,
                    clicking: v.click,
                });
                cache.draw_indicators(
                    &mut target,
                    &frame.win,
                    cursor,
                    Some(anchor),
                    v.action.map(|(label, a)| (label, a as f32 / 255.)),
                    &mut covered,
                );
                if age >= transition::FADE {
                    outgoing = None;
                }
                let mut blended = outgoing
                    .as_mut()
                    .map(|old| transition::blend(old, &mut rendered, (age / transition::FADE) as f32))
                    .transpose()?;
                if blended.is_some() || blended_last {
                    canvas.update(blended.as_mut().unwrap_or(&mut rendered))?;
                } else {
                    damage.extend_from_slice(&covered);
                    canvas.repaint(&mut rendered, &damage)?;
                }
                blended_last = blended.is_some();
                stream::frame(pipe, k, self.fps, canvas.planes())?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn deferred_patches_restore_the_same_canvas_as_fresh_full_frames() {
        let dir = tempfile::tempdir().unwrap();
        let mut win = fixture::window(703, 431);
        for title in [false, true] {
            let mut replay = Replay::new();
            let mut cache = render::OverlayCache::default();
            let mut output = Pixmap::new(1280, 720).unwrap();
            for (w, h) in [(703, 431), (1279, 761), (777, 933)] {
                let mut image = fixture::image(w, h);
                for n in 0..3 {
                    let old = image.clone();
                    let changes = if n == 1 {
                        let len = image.data().len();
                        for i in [3, (w * 42 * 4 + 88) as usize, len - 3] {
                            image.data_mut()[i] ^= 105;
                        }
                        Some(damage::between(&image, &old))
                    } else {
                        win.title = format!("Window {w} {n}");
                        None
                    };
                    let frame = |name: &str, changes| {
                        let path = dir.path().join(name);
                        let patch = patch::save_for_test(&path, &image, changes)
                            .unwrap()
                            .unwrap();
                        Frame { win: win.clone(), cap: fixture::capture(&path, &image), patch }
                    };
                    let changed = frame("patch", changes);
                    assert_eq!(changed.patch.complete(), n != 1);
                    let mut damage = replay.apply(&changed, title, &mut cache).unwrap();
                    // Simulate an indicator covering the previous frame.
                    output.data_mut()[..48].fill(42);
                    damage.push(Rect::full(12, 1));
                    replay.restore(&mut output, &damage);
                    let mut reference = Replay::new();
                    reference
                        .apply(
                            &frame("complete", None),
                            title,
                            &mut render::OverlayCache::default(),
                        )
                        .unwrap();
                    assert!(output.data() == reference.base.rgba, "{w}x{h} step {n}, title {title}");
                    assert_eq!(reference.base.origin_y, replay.base.origin_y);
                    assert_eq!(reference.base.origin_x, replay.base.origin_x);
                }
            }
        }
    }

    #[test]
    fn drag_samples_are_not_interpolated_or_anticipated() {
        let mut indicator = Indicator::default();
        let mut step = RecordedInput {
            micros: 1,
            id: 1,
            point: Some((25., 40.)),
            held: true,
            click: false,
            glide: false,
            label: Some("Drag".into()),
        };
        indicator.apply(0., &step);
        step.point = Some((93., 12.));
        indicator.apply(0.1, &step);
        assert_eq!(indicator.position(0.1), step.point);
        step.click = true;
        step.point = Some((400., 80.));
        assert_eq!(indicator.approach(0.15, Some((&step, 0.1))), None);
    }
}
