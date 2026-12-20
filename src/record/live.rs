//! Sample application pixels on commits. An animated pointer, label or
//! transition can be drawn repeatedly from the same unannotated source.
use super::*;
use crate::{
    protocol::{CaptureResult, LiveOverlay, RecordingOverlays},
    render::{header_rows, pixels::Rect, OverlayCache, OverlayTarget},
};
use resvg::tiny_skia::Pixmap;
use std::{
    path::Path,
    process::ChildStdin,
    sync::mpsc::{sync_channel, Receiver, Sender, SyncSender},
};

#[derive(PartialEq)]
enum Change {
    Delta(Vec<Rect>),
    Indicators,
    Pixels,
    Switch,
}

struct Live {
    options: RecordingOverlays,
    overlays: OverlayCache,
    covered: Vec<Rect>,
    current: Option<Pixmap>,
    transition: Option<transition::Transition>,
    blended: bool,
}

impl Live {
    fn new(options: RecordingOverlays) -> Self {
        Self {
            options,
            overlays: OverlayCache::default(),
            covered: Vec::new(),
            current: None,
            transition: None,
            blended: false,
        }
    }
    fn draw(
        &mut self,
        win: &WindowInfo,
        cap: &CaptureResult,
        visual: &LiveOverlay,
        change: Change,
        final_frame: bool,
    ) -> Result<Option<Frame>> {
        if change == Change::Switch {
            self.transition = self.current.take().map(transition::Transition::new);
        }
        if final_frame {
            self.transition = None;
        }
        let rows = if self.options.no_title {
            0
        } else {
            header_rows(cap.width)
        };
        let reuse = matches!(change, Change::Indicators | Change::Delta(_))
            && !self.blended
            && self.transition.is_none();
        let mut damage = Vec::new();
        let mut image = if reuse {
            let mut image = self.current.take().context("missing live image")?;
            if let Change::Delta(regions) = change {
                damage = regions;
            }
            damage.append(&mut self.covered);
            source::restore_regions(&mut image, &cap.path, rows, &damage)?;
            image
        } else {
            canvas::read_frame(cap, rows, self.current.take())?
        };
        self.covered.clear();
        let (header, rgba) = image
            .data_mut()
            .split_at_mut((cap.width * rows * 4) as usize);
        let mut target = OverlayTarget {
            width: cap.width,
            height: cap.height,
            origin_x: cap.origin_x,
            origin_y: cap.origin_y,
            scale: cap.scale,
            rgba,
        };
        let mut cursor = visual.cursor;
        let action = visual
            .action
            .as_ref()
            .map(|(label, a)| (label.as_str(), *a));
        let anchor = cursor.map(|c| (c.x, c.y)).or_else(|| {
            self.options
                .no_title
                .then_some((cap.origin_x + cap.logical_width / 2., cap.origin_y))
        });
        let mut entering = false;
        if !self.options.no_cursor {
            if let (Some(c), Some(fade)) = (&mut cursor, &self.transition) {
                let scale = fade.cursor_scale();
                entering = scale < 1.;
                c.size = (c.size as f32 * scale).round() as i32;
                if c.size == 0 {
                    c.alpha = 0.;
                }
            }
        } else {
            cursor = None;
        }
        let header_action = self.overlays.draw_indicators(
            &mut target, win, cursor, anchor, action, &mut self.covered,
        );
        if reuse {
            damage.extend_from_slice(&self.covered);
            for rect in &mut damage {
                rect.y += rows;
            }
        }
        if rows > 0 {
            let next = self
                .overlays
                .header(cap.width, win, header_action);
            if header != next {
                header.copy_from_slice(next);
                if reuse {
                    damage.push(Rect::full(cap.width, rows));
                }
            }
        }
        if !reuse {
            let blend = self
                .transition
                .as_mut()
                .map(|fade| fade.frame(&mut image))
                .transpose()?
                .flatten();
            self.blended = blend.is_some();
            if !self.blended && !entering {
                self.transition = None;
            }
            if let Some(blended) = blend {
                self.current = Some(image);
                image = blended;
            }
            damage.push(Rect::full(image.width(), image.height()));
        }
        if damage.is_empty() {
            self.current = Some(image);
            return Ok(None);
        }
        Ok(Some(Frame { image, damage }))
    }
}

pub(super) struct Frame {
    pub image: Pixmap,
    pub damage: Vec<Rect>,
}

// Allow at most one canvas conversion and pipe write to overlap the next
// compositor readback. The worker owns the pixels, never the scratch file.
// It returns the same image to the producer before another frame is drawn.
pub(super) struct Writer {
    send: SyncSender<(u64, Frame)>,
    done: Receiver<Result<Pixmap>>,
    pending: bool,
}

impl Writer {
    pub fn run<T>(
        pipe: &mut (impl std::io::Write + Send),
        fps: u32,
        canvas: &mut canvas::Canvas,
        f: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        std::thread::scope(|scope| {
            let (send, jobs) = sync_channel::<(u64, Frame)>(0);
            let (done_tx, done) = sync_channel(1);
            scope.spawn(move || {
                while let Ok((tick, mut frame)) = jobs.recv() {
                    let result = (|| -> Result<Pixmap> {
                        canvas.repaint(&mut frame.image, &frame.damage)?;
                        stream::frame(pipe, tick, fps, canvas.planes())?;
                        Ok(frame.image)
                    })();
                    if done_tx.send(result).is_err() {
                        break;
                    }
                }
            });
            f(&mut Writer {
                send,
                done,
                pending: false,
            })
        })
    }

    pub fn submit(&mut self, tick: u64, frame: Frame) -> Result<()> {
        debug_assert!(!self.pending);
        self.send
            .send((tick, frame))
            .map_err(|_| anyhow::anyhow!("recording writer stopped"))?;
        self.pending = true;
        Ok(())
    }

    pub fn take(&mut self) -> Result<Option<Pixmap>> {
        if !self.pending {
            return Ok(None);
        }
        self.pending = false;
        Ok(Some(self.done.recv()??))
    }

    fn finish(&mut self, live: &mut Live) -> Result<()> {
        if let Some(image) = self.take()? {
            if !live.blended {
                live.current = Some(image);
            }
        }
        Ok(())
    }
}

#[derive(PartialEq)]
struct Paint {
    visual: LiveOverlay,
    caption: Option<(String, String)>,
}

impl Paint {
    fn new(win: &WindowInfo, mut visual: LiveOverlay, options: RecordingOverlays) -> Self {
        if options.no_actions {
            visual.action = None;
        }
        // A hidden pointer can still anchor an action badge.
        if options.no_cursor && visual.action.is_none() {
            visual.cursor = None;
        }
        if !options.no_title && visual.cursor.is_none() {
            // The caption shows a fixed label until it expires.
            if let Some((_, alpha)) = &mut visual.action {
                *alpha = 1.;
            }
        }
        let caption = (!options.no_title).then(|| (win.title.clone(), win.app_id.clone()));
        Self { visual, caption }
    }
}

enum Sample {
    Frame(Frame),
    Unchanged,
    Pending,
    Missing,
}

struct Sampler<'a> {
    options: &'a Options,
    input: Source,
    source: Option<(Revision, CaptureResult)>,
    previous: Option<Paint>,
}

impl Sampler<'_> {
    // A poll may coincide with a new focus before the window has committed
    // its first buffer. Keep the previous source until a capture succeeds.
    fn refresh(&mut self, win: &WindowInfo) -> Result<Option<Change>> {
        if self.source.as_ref().is_some_and(|(s, _)| s.matches(win)) {
            return Ok(Some(Change::Indicators));
        }
        let Some(Pixels { capture, changes }) = self.input.capture(win.id)? else {
            return Ok(None);
        };
        self.source = Some((Revision::new(win), capture));
        Ok(Some(match changes {
            None => Change::Pixels,
            Some(regions) if regions.is_empty() => Change::Indicators,
            Some(regions) => Change::Delta(regions),
        }))
    }

    fn sample(
        &mut self,
        live: &mut Live,
        writer: &mut Writer,
        final_frame: bool,
    ) -> Result<Sample> {
        let IpcData::RecordPoll { windows, overlays, .. } = self.input.poll(None, true)? else {
            bail!("missing recording metadata")
        };
        let animate =
            self.options.id.is_none() && !self.options.clean && !self.options.no_transitions;
        let old = self.previous.as_ref().map(|p| p.visual.id);
        let Some(win) = self
            .options
            .window(&windows, old, animate && !live.options.no_cursor)
        else {
            return Ok(Sample::Missing);
        };
        let visual = overlays
            .into_iter()
            .find(|o| o.id == win.id)
            .context("missing live indicators. Use matching daemon and recorder versions")?;
        let paint = Paint::new(win, visual, live.options);
        let Some(mut change) = self.refresh(win)? else {
            return Ok(Sample::Pending);
        };
        writer.finish(live)?;
        if old.is_none() {
            change = Change::Pixels;
        } else if animate && old != Some(win.id) {
            change = Change::Switch;
        }
        if change == Change::Indicators
            && self.previous.as_ref() == Some(&paint)
            && live.transition.is_none()
        {
            return Ok(Sample::Unchanged);
        }
        let (_, cap) = self.source.as_ref().context("missing recording source")?;
        let changed = live.draw(win, cap, &paint.visual, change, final_frame)?;
        self.previous = Some(paint);
        Ok(changed.map_or(Sample::Unchanged, Sample::Frame))
    }

    // Return a final hold timestamp only when it extends the last packet.
    fn record(
        &mut self,
        live: &mut Live,
        writer: &mut Writer,
        stop: &AtomicBool,
        mut ready: Option<Sender<&'static str>>,
        kind: &'static str,
    ) -> Result<Option<u64>> {
        let fps = u64::from(self.options.fps);
        let limit = self
            .options
            .duration
            .map(|secs| secs * fps)
            .unwrap_or(u64::MAX);
        let at = |tick: u64| Duration::from_secs_f64(tick as f64 / fps as f64);
        let mut start = Instant::now();
        let mut tick = 0;
        let mut last_tick = None;
        let mut retried = false;
        while tick < limit && !stop.load(Ordering::Relaxed) {
            let sampled = Instant::now();
            match self.sample(live, writer, tick + 1 == limit)? {
                Sample::Frame(frame) => {
                    writer.submit(tick, frame)?;
                    if last_tick.is_none() {
                        writer.finish(live)?;
                        start = sampled;
                        self.options.announce(ready.take(), kind);
                    }
                    last_tick = Some(tick);
                }
                Sample::Pending if last_tick.is_none() => {
                    if start.elapsed() > Duration::from_secs(3) {
                        bail!("timed out waiting for the first frame")
                    }
                    std::thread::sleep(Duration::from_millis(16));
                    continue;
                }
                Sample::Missing if last_tick.is_none() => bail!("no matching window"),
                Sample::Missing if self.options.id.is_some() => break,
                _ => {}
            }
            // A client running at the capture rate may commit just after
            // our poll. Give a recently changing scene one more chance
            // within this tick, without waking twice on a static screen.
            if !retried && last_tick.is_some_and(|last| last + 1 == tick) {
                let deadline = at(tick) + retry_delay(fps);
                let wait = deadline.saturating_sub(start.elapsed());
                if !wait.is_zero() && !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(wait);
                    retried = true;
                    continue;
                }
            }
            retried = false;
            // Keep a single absolute clock and skip missed deadlines.
            tick += 1;
            wait_until(stop, start + at(tick));
            tick = tick.max((start.elapsed().as_nanos() * fps as u128 / 1_000_000_000) as u64);
        }

        // Time spent draining the last conversion belongs to export.
        let elapsed = start.elapsed();
        writer.finish(live)?;
        let Some(last) = last_tick else {
            return Ok(None);
        };
        let ticks = (elapsed.as_nanos() * u128::from(fps)).div_ceil(1_000_000_000) as u64;
        let end = ticks.min(limit).saturating_sub(1);
        // If stopped in mid-fade, always leave the incoming window visible.
        Ok(if live.blended && last + 1 < limit {
            Some(end.max(last + 1))
        } else {
            (end > last).then_some(end)
        })
    }
}

impl Options {
    pub(super) fn record_live(
        &self,
        socket: &Path,
        stop: &AtomicBool,
        ready: Option<Sender<&'static str>>,
        kind: &'static str,
        pipe: &mut ChildStdin,
        initial: &[WindowInfo],
    ) -> Result<()> {
        let dir = tempfile::tempdir_in(crate::protocol::runtime_dir())?;
        let path = dir.path().join("frame.rgba").to_string_lossy().into_owned();
        let options = if self.clean {
            RecordingOverlays {
                no_cursor: true,
                no_actions: true,
                no_title: true,
            }
        } else {
            self.overlays
        };
        let mut live = Live::new(options);
        stream::header(pipe, self.fps)?;
        let font = (!options.no_title || !options.no_actions) && crate::render::warmup_font();
        let mut sampler = Sampler {
            options: self,
            input: Source {
                socket: socket.to_owned(), path,
                size: crate::protocol::CaptureSize::Video { title: font && !options.no_title },
            },
            source: None,
            previous: None,
        };
        // Prime imports and the capture target while FFmpeg is starting.
        // Frame zero still polls for the latest commit, focus and indicators.
        if let Some(win) = self.window(initial, None, false) {
            sampler.refresh(win)?;
        }
        let mut canvas = canvas::Canvas::new();
        let tail = Writer::run(pipe, self.fps, &mut canvas, |writer| {
            sampler.record(&mut live, writer, stop, ready, kind)
        })?;
        if let Some(tick) = tail {
            if live.blended {
                let frame = live.current.as_mut().context("missing incoming window")?;
                canvas.update(frame)?;
            }
            stream::frame(pipe, tick, self.fps, canvas.planes())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::AiCursorOverlay;

    fn test_frame() -> Frame {
        Frame {
            image: Pixmap::new(80, 60).unwrap(),
            damage: vec![Rect::full(80, 60)],
        }
    }

    #[test]
    fn writer_drains_the_last_frame_and_returns_its_pixels() {
        let mut bytes = Vec::new();
        let mut canvas = canvas::Canvas::new();
        let mut live = Live::new(RecordingOverlays::default());
        let frame = test_frame();
        Writer::run(&mut bytes, 30, &mut canvas, |writer| {
            writer.submit(7, frame)?;
            writer.finish(&mut live)
        })
        .unwrap();
        assert!(live.current.is_some());
        let mut expected = Vec::new();
        stream::frame(&mut expected, 7, 30, canvas.planes()).unwrap();
        assert!(bytes == expected);
    }

    #[test]
    fn writer_propagates_a_broken_pipe() {
        struct Broken;
        impl std::io::Write for Broken {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut canvas = canvas::Canvas::new();
        let mut live = Live::new(RecordingOverlays::default());
        let err = Writer::run(&mut Broken, 30, &mut canvas, |writer| {
            writer.submit(0, test_frame())?;
            writer.finish(&mut live)
        })
        .unwrap_err();
        assert_eq!(
            err.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::BrokenPipe
        );
        assert!(live.current.is_none());
    }

    #[test]
    fn incremental_overlays_and_source_updates_match_redrawing_the_original() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source");
        let (width, height) = (733, 417);
        let mut image = fixture::image(width, height);
        std::fs::write(&path, image.data()).unwrap();
        let cap = fixture::capture(&path, &image);
        let win = fixture::window(width, height);
        for no_title in [true, false] {
            let options = RecordingOverlays {
                no_title,
                ..Default::default()
            };
            let mut updates = Live::new(options);
            let mut actual = canvas::Canvas::new();
            let mut expected = canvas::Canvas::new();
            for (i, (x, y, alpha)) in [
                (None, 0., 0.),
                (Some(-12.), -7., 1.),
                (Some(490.), 399., 1.),
                (Some(730.), 400., 0.4),
                (Some(200.), 315., 1.),
                (None, 0., 1.),
                (None, 0., 0.),
            ]
            .into_iter()
            .enumerate()
            {
                let visual = LiveOverlay {
                    id: 1,
                    cursor: x.map(|x| AiCursorOverlay {
                        x,
                        y,
                        alpha,
                        size: 36,
                        active: true,
                        clicking: i == 2,
                    }),
                    action: (alpha > 0.).then_some(("Scroll".into(), alpha)),
                };
                let change = match i {
                    0 => Change::Pixels,
                    2 | 4 => {
                        let old = image.clone();
                        for (x, y) in [(723, 400), (570, 58), (501, 365), (0, 0)] {
                            image.data_mut()[((y * width + x) * 4) as usize] ^= 202;
                        }
                        std::fs::write(&path, image.data()).unwrap();
                        Change::Delta(damage::between(&image, &old))
                    }
                    _ => Change::Indicators,
                };
                let mut reference = Live::new(options);
                let mut whole = reference
                    .draw(&win, &cap, &visual, Change::Pixels, false)
                    .unwrap()
                    .unwrap();
                expected.update(&mut whole.image).unwrap();
                if let Some(mut item) = updates.draw(&win, &cap, &visual, change, false).unwrap() {
                    actual.repaint(&mut item.image, &item.damage).unwrap();
                    updates.current = Some(item.image);
                }
                assert!(actual.planes() == expected.planes(), "step {i}, no_title {no_title}");
            }
        }
    }
}
