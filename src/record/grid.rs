//! Live grid using the same raw compositor sources and Matroska writer as live video.
use super::{
    live::{Frame, Writer},
    *,
};
use crate::protocol::{SeatPosition, GRID_BATCH};
use crate::render::{
    cursor_rgba,
    pixels::{blit, Rect, H, W},
    OverlayCache,
};
use resvg::tiny_skia::{Color, FilterQuality, Pixmap, PixmapPaint, Transform};
use std::{collections::HashMap, path::Path};

#[derive(Clone, Debug)]
pub(super) enum Selection {
    All,
    Active,
    Ids(Vec<u64>),
}
impl std::str::FromStr for Selection {
    type Err = &'static str;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "all" => Ok(Self::All),
            "active" => Ok(Self::Active),
            _ => {
                let mut ids = Vec::new();
                for token in s.split(',') {
                    let id = token
                        .parse::<u64>()
                        .ok()
                        .filter(|n| *n > 0)
                        .ok_or("expected all, active or positive IDs")?;
                    if !ids.contains(&id) {
                        ids.push(id)
                    }
                }
                Ok(Self::Ids(ids))
            }
        }
    }
}

// Keep the departing pointer at its last position. Input itself is never delayed.
struct Pointer {
    window: u64,
    position: SeatPosition,
    departure: Option<(Instant, u64, SeatPosition)>,
}

impl Pointer {
    fn sample(
        &mut self,
        now: Instant,
        window: u64,
        position: &SeatPosition,
    ) -> (u64, &SeatPosition, f32) {
        if self.window != window {
            self.departure = Some((now, self.window, self.position.clone()));
            self.window = window;
        }
        self.position.clone_from(position);
        if self
            .departure
            .as_ref()
            .is_some_and(|(start, _, _)| now.duration_since(*start).as_millis() >= 360)
        {
            self.departure = None;
        }
        let Some((start, old, previous)) = &self.departure else {
            return (window, &self.position, 1.);
        };
        let t = now.duration_since(*start).as_secs_f32() / 0.18;
        let x = (t - 1.).abs().min(1.);
        // Keep one visible pointer even at the handoff midpoint.
        let scale = 0.45 + 0.55 * x * x * (3. - 2. * x);
        if t < 1. {
            (*old, previous, scale)
        } else {
            (window, &self.position, scale)
        }
    }
}

// Keep each window's identity while the active grid reflows.
#[derive(Default)]
struct Pop {
    areas: HashMap<u64, Rect>,
    from: HashMap<u64, Rect>,
    leaving: Vec<(Rect, Pixmap)>,
    start: Option<Instant>,
}

fn interpolate(a: Rect, b: Rect, t: f32) -> Rect {
    let mix = |x: u32, y: u32| (x as f32 + (y as f32 - x as f32) * t).round() as u32;
    Rect {
        x: mix(a.x, b.x),
        y: mix(a.y, b.y),
        w: mix(a.w, b.w),
        h: mix(a.h, b.h),
    }
}

fn center(r: Rect) -> Rect {
    Rect {
        x: r.x + r.w / 2,
        y: r.y + r.h / 2,
        w: 0,
        h: 0,
    }
}

impl Pop {
    fn begin(&mut self, layout: &[u64], background: &Pixmap, now: Instant) {
        let interrupted = self.start.replace(now).is_some();
        self.from = std::mem::take(&mut self.areas);
        self.leaving.clear();
        // A reflow in progress may already contain overlapping windows.
        if interrupted {
            return;
        }
        for (&id, &area) in &self.from {
            if layout.contains(&id) {
                continue;
            }
            let crop = resvg::tiny_skia::IntRect::from_xywh(
                area.x as i32 - 4,
                area.y as i32 - 4,
                area.w + 8,
                area.h + 8,
            );
            if let Some(tile) = crop.and_then(|r| background.clone_rect(r)) {
                self.leaving.push((
                    Rect {
                        x: area.x.saturating_sub(4),
                        y: area.y.saturating_sub(4),
                        w: tile.width(),
                        h: tile.height(),
                    },
                    tile,
                ));
            }
        }
    }

    fn background(&mut self, now: Instant, frame: &mut Pixmap) -> Result<f32> {
        let Some(start) = self.start else {
            return Ok(1.);
        };
        let t = (now.duration_since(start).as_secs_f32() / 0.42).min(1.);
        if t >= 1. {
            self.leaving.clear();
            self.from.clear();
            self.start = None;
            return Ok(1.);
        }
        let eased = t * t * (3. - 2. * t);
        for (old, tile) in &mut self.leaving {
            let area = interpolate(*old, center(*old), eased.sqrt());
            if area.w > 0 && area.h > 0 {
                blit(
                    tile.as_mut(),
                    frame.as_mut(),
                    area,
                    &[Rect::full(area.w, area.h)],
                )?;
            }
        }
        Ok(eased)
    }
}

fn grid_shape(count: u32) -> (u32, u32) {
    let cols = (count as f64).sqrt().ceil() as u32;
    (cols, count.div_ceil(cols))
}

fn grid_cell(index: u32, count: u32, width: u32, height: u32) -> Rect {
    let (cols, rows) = grid_shape(count);
    let (w, h) = (width / cols, height / rows);
    let row = index / cols;
    // Center a short last row without resizing any of its windows.
    let occupied = (count - row * cols).min(cols);
    Rect {
        x: (width - occupied * w) / 2 + index % cols * w,
        y: row * h,
        w,
        h,
    }
}

// In a two-row grid, anchor pairs to the center seam. Keep each tile
// inside its damage cell, including when its aspect ratio changes.
fn tile_left(cell: Rect, count: u32, index: u32, width: f32) -> f32 {
    let spare = cell.w as f32 - width;
    cell.x as f32 + match (count, index) {
        (3 | 4, 0) | (4, 2) => spare - 5.,
        (3 | 4, 1) | (4, 3) => 5.,
        _ => spare / 2.,
    }
}

fn grid_size(wins: &[WindowInfo], selection: &Selection, title: bool) -> (u32, u32) {
    let mut count = 0u32;
    let (mut width, mut height) = (0., 0.);
    for win in wins {
        if matches!(selection, Selection::Ids(ids) if !ids.contains(&win.id)) {
            continue;
        }
        count += 1;
        width = f64::max(width, win.width as f64);
        height = f64::max(height, win.height as f64);
    }
    if count == 0 {
        return (W, H);
    }
    let (cols, rows) = grid_shape(count);
    let header = if title { width / 24. } else { 0. };
    let w = (width + 10.) * cols as f64;
    let h = (height + header + 10.) * rows as f64;
    let scale = (1920. / w).min(1080. / h).min(1.);
    let even = |n: f64| ((n * scale).ceil() as u32).max(64).next_multiple_of(2);
    (even(w), even(h))
}

// Retain the source only when it fits the cell's share of the memory budget.
// The composed background stays clean, even when a pointer spans two cells.
struct Tile {
    revision: Revision,
    cap: crate::protocol::CaptureResult,
    image: Option<Pixmap>,
    head: u32,
    title: String,
    app_id: String,
}

impl Tile {
    fn current(&self, win: &WindowInfo) -> bool {
        self.revision.matches(win)
            && (self.head == 0 || (self.title == win.title && self.app_id == win.app_id))
    }

    fn header_height(&self, area: Rect) -> f32 {
        self.head as f32 * area.h as f32 / (self.cap.height + self.head) as f32
    }

    fn update(
        win: &WindowInfo,
        old: Option<Self>,
        pixels: Pixels,
        title: bool,
    ) -> Result<(Self, Option<Vec<Rect>>)> {
        let Pixels {
            capture: cap,
            changes,
        } = pixels;
        let head = if title { (cap.width / 24).max(1) } else { 0 };
        let delta = changes.filter(|_| {
            old.as_ref().is_some_and(|t| {
                t.cap == cap
                    && t.image.is_some()
                    && (!title || (t.title == win.title && t.app_id == win.app_id))
            })
        });
        let mut image = old.and_then(|tile| tile.image);
        if let (Some(image), Some(regions)) = (&mut image, &delta) {
            source::restore_regions(image, &cap.path, head, regions)?;
        } else {
            image = Some(canvas::read_frame(&cap, head, image)?);
        }
        Ok((
            Self {
                revision: Revision::new(win),
                cap,
                image,
                head,
                title: win.title.clone(),
                app_id: win.app_id.clone(),
            },
            delta,
        ))
    }
    // During a reflow cells overlap. The caller has already cleared the canvas.
    fn paint(
        &mut self,
        win: &WindowInfo,
        frame: &mut Pixmap,
        area: Rect,
        cell: Option<Rect>,
        delta: Option<Vec<Rect>>,
    ) -> Result<Vec<Rect>> {
        let head = self.header_height(area);
        if let Some(mut changes) = delta.filter(|_| cell.is_some()) {
            if changes.is_empty() {
                return Ok(changes);
            }
            for r in &mut changes {
                r.y += self.head;
            }
            let mut clips =
                damage::scaled(&changes, self.cap.width, self.cap.height + self.head, area);
            // Redraw the frame if filtering would overwrite the title or rounded corners.
            let top = head.ceil() as u32;
            if self.head == 0
                || clips
                    .iter()
                    .all(|r| r.y > top + 6 && r.y + r.h + 6 < area.h)
            {
                let src = self.image.as_mut().context("missing grid source")?;
                blit(src.as_mut(), frame.as_mut(), area, &clips)?;
                for r in &mut clips {
                    r.x += area.x;
                    r.y += area.y;
                }
                return Ok(clips);
            }
        }
        if let Some(cell) = cell {
            let width = frame.width() as usize;
            let black = Color::BLACK.premultiply().to_color_u8();
            for row in frame
                .pixels_mut()
                .chunks_exact_mut(width)
                .skip(cell.y as usize)
                .take(cell.h as usize)
            {
                row[cell.x as usize..(cell.x + cell.w) as usize].fill(black);
            }
        }
        let src = self.image.as_mut().context("missing grid source")?;
        blit(
            src.as_mut(),
            frame.as_mut(),
            area,
            &[Rect::full(area.w, area.h)],
        )?;
        if self.head > 0 {
            crate::render::tile_title(frame, area, head, win);
        }
        Ok(cell.into_iter().collect())
    }
}

struct GridInput {
    socket: PathBuf,
    dir: tempfile::TempDir,
}

impl GridInput {
    fn grid_batch(
        &self,
        wins: &[WindowInfo],
        tiles: &HashMap<u64, Tile>,
        reflow: bool,
    ) -> Result<HashMap<u64, Pixels>> {
        // A window keeps the same delta baseline across batches and reflows.
        let sources: Vec<_> = wins
            .iter()
            .filter(|w| {
                !tiles
                    .get(&w.id)
                    .is_some_and(|t| t.current(w) && (!reflow || t.image.is_some()))
            })
            .map(|w| (w.id, format!("{}/{}.rgba", self.dir.path().display(), w.id)))
            .collect();
        if sources.is_empty() {
            return Ok(HashMap::new());
        }
        match crate::mcp::ipc_at(&self.socket, &IpcRequest::RecordGrid { sources }, false)? {
            IpcData::RecordGrid(frames) => Ok(frames.into_iter().collect()),
            _ => bail!("unexpected grid response"),
        }
    }
}

struct Grid {
    tiles: HashMap<u64, Tile>,
    background: Option<Pixmap>,
    covered: Vec<Rect>,
    visible: Vec<(u64, SeatPosition, f32)>,
    animating: bool,
    pointers: HashMap<usize, Pointer>,
    layout: Vec<u64>,
    pop: Option<Pop>,
    input: GridInput,
    recent: HashMap<u64, Instant>,
    cursors: HashMap<usize, Pixmap>,
    badges: HashMap<usize, OverlayCache>,
}
impl Grid {
    fn new(socket: &Path) -> Result<Self> {
        Ok(Self {
            tiles: HashMap::new(),
            background: None,
            covered: vec![],
            visible: vec![],
            animating: false,
            pointers: HashMap::new(),
            layout: Vec::new(),
            pop: None,
            input: GridInput {
                socket: socket.into(),
                dir: tempfile::tempdir_in(crate::protocol::runtime_dir())?,
            },
            recent: HashMap::new(),
            cursors: HashMap::new(),
            badges: HashMap::new(),
        })
    }
    fn select(
        &mut self,
        options: &Options,
        wins: &mut Vec<WindowInfo>,
        now: Instant,
    ) -> Option<Vec<(u64, SeatPosition, f32)>> {
        match options.windows.as_ref().unwrap() {
            Selection::All => wins.sort_by_key(|w| w.id),
            Selection::Ids(ids) => {
                wins.retain(|w| ids.contains(&w.id));
                wins.sort_by_key(|w| ids.iter().position(|id| *id == w.id));
                if wins.is_empty() {
                    return None;
                }
            }
            Selection::Active => {
                let tail = Duration::from_millis(options.active_ms);
                self.recent.retain(|_, t| now.duration_since(*t) <= tail);
                wins.retain(|w| {
                    if let Some(age) = w.seats.iter().map(|a| a.age_ms).min() {
                        if let Some(t) = now
                            .checked_sub(Duration::from_millis(age))
                            .filter(|t| now.duration_since(*t) <= tail)
                        {
                            self.recent.insert(w.id, t);
                        }
                    }
                    self.recent.contains_key(&w.id)
                });
            }
        }
        let mut visible = Vec::new();
        if !options.clean && !options.overlays.no_cursor {
            self.pointers
                .retain(|id, p| {
                    wins.iter().any(|w| w.seats.iter().any(|a| a.seat == *id))
                        && wins.iter().any(|w| w.id == p.window)
                        && p.departure.as_ref().is_none_or(|(_, old, _)| wins.iter().any(|w| w.id == *old))
                });
            for w in wins.iter() {
                for a in &w.seats {
                    if options.cursor.is_some_and(|id| id as usize != a.seat) {
                        continue;
                    }
                    if options.no_transitions {
                        visible.push((w.id, a.clone(), 1.));
                        continue;
                    }
                    let pointer = self.pointers.entry(a.seat).or_insert_with(|| Pointer {
                        window: w.id,
                        position: a.clone(),
                        departure: None,
                    });
                    let (id, pos, factor) = pointer.sample(now, w.id, a);
                    visible.push((id, pos.clone(), factor));
                }
            }
        }
        for (_, seat, _) in &mut visible {
            // Age affects the active selection above, never the artwork.
            seat.age_ms = 0;
            if options.overlays.no_actions {
                seat.action = None;
            }
        }
        Some(visible)
    }

    fn draw(
        &mut self,
        options: &Options,
        previous: impl FnOnce() -> Result<Option<Pixmap>>,
    ) -> Result<Option<Frame>> {
        let IpcData::RecordWindows(mut wins) =
            crate::mcp::ipc_at(&self.input.socket, &IpcRequest::RecordWindows, false)?
        else {
            bail!("missing recording metadata")
        };
        let now = Instant::now();
        // A video track keeps the same dimensions through subsequent layout changes.
        let started = self.background.is_some();
        let background = self.background.get_or_insert_with(|| {
            let (width, height) = if options.adaptive {
                grid_size(
                    &wins,
                    options.windows.as_ref().unwrap(),
                    !options.clean && !options.overlays.no_title,
                )
            } else {
                (W, H)
            };
            Pixmap::new(width, height).unwrap()
        });
        let (width, height) = (background.width(), background.height());
        let Some(visible) = self.select(options, &mut wins, now) else {
            return Ok(None);
        };
        let background = self.background.as_mut().unwrap();
        let layout: Vec<_> = wins.iter().map(|w| w.id).collect();
        let reflow = !started
            || self.layout != layout
            || self.pop.as_ref().is_some_and(|p| p.start.is_some());
        if self.layout != layout {
            if let Some(pop) = self.pop.as_mut().filter(|_| started) {
                pop.begin(&layout, background, now);
            }
            self.tiles.retain(|id, tile| {
                let keep = layout.contains(id);
                if !keep {
                    let _ = std::fs::remove_file(&tile.cap.path);
                }
                keep
            });
            self.layout = layout;
        }
        let mut damage = Vec::new();
        if reflow {
            background.fill(Color::BLACK);
            damage.push(Rect::full(width, height));
        }
        let progress = match &mut self.pop {
            Some(pop) => pop.background(now, background)?,
            None => 1.,
        };
        let count = wins.len().max(1) as u32;
        let mut overlays = Vec::new();
        let title = !options.clean && !options.overlays.no_title;
        for (batch, group) in wins.chunks(GRID_BATCH).enumerate() {
            let mut fresh = self.input.grid_batch(group, &self.tiles, reflow)?;
            for (slot, w) in group.iter().enumerate() {
                let i = (batch * GRID_BATCH + slot) as u32;
                let old = self.tiles.remove(&w.id);
                let (mut tile, delta) = if let Some(pixels) = fresh.remove(&w.id) {
                    Tile::update(w, old, pixels, title)?
                } else if let Some(tile) = old.filter(|t| !reflow || t.image.is_some()) {
                    (tile, Some(Vec::new()))
                } else {
                    continue;
                };
                let cap = &tile.cap;
                let head = tile.head;
                let tile_height = cap.height + head;
                let cell = grid_cell(i, count, width, height);
                let scale = (cell.w.saturating_sub(10) as f32 / cap.width as f32)
                    .min(cell.h.saturating_sub(10) as f32 / tile_height as f32);
                let left = tile_left(cell, count, i, cap.width as f32 * scale);
                let top = cell.y as f32 + (cell.h as f32 - tile_height as f32 * scale) / 2.;
                let mut area = Rect {
                    x: left.round() as u32,
                    y: top.round() as u32,
                    w: (cap.width as f32 * scale).round().max(1.) as u32,
                    h: (tile_height as f32 * scale).round().max(1.) as u32,
                };
                let mut growth = 1.;
                if let Some(pop) = &mut self.pop {
                    if let Some(&old) = pop.from.get(&w.id) {
                        area = interpolate(old, area, progress);
                    } else if progress < 1. {
                        growth = 1. - (1. - progress).sqrt();
                        area = interpolate(center(area), area, growth);
                    }
                    pop.areas.insert(w.id, area);
                }
                if area.w > 0 && area.h > 0 {
                    damage.extend(tile.paint(
                        w,
                        background,
                        area,
                        (!reflow).then_some(cell),
                        delta,
                    )?);
                    if !visible.is_empty() {
                        overlays.push((w.id, area, growth));
                    }
                }
                if tile
                    .image
                    .as_ref()
                    .is_some_and(|p| p.data().len() > source::BUDGET / count as usize)
                {
                    tile.image = None;
                    let _ = std::fs::remove_file(&tile.cap.path);
                }
                self.tiles.insert(w.id, tile);
            }
        }
        let mut frame = previous()?.unwrap_or_else(|| Pixmap::new(width, height).unwrap());
        if damage.is_empty() && visible == self.visible && !self.animating {
            return Ok(Some(Frame {
                image: frame,
                damage,
            }));
        }
        self.animating = false;
        self.visible = visible;
        if !reflow {
            damage.append(&mut self.covered);
        }
        self.covered.clear();
        for r in &damage {
            for span in damage::byte_ranges(*r, width as usize * 4) {
                frame.data_mut()[span.clone()].copy_from_slice(&background.data()[span]);
            }
        }
        self.draw_overlays(&mut frame, overlays);
        if !reflow {
            damage.extend_from_slice(&self.covered);
        }
        Ok(Some(Frame {
            image: frame,
            damage,
        }))
    }

    fn draw_overlays(&mut self, frame: &mut Pixmap, overlays: Vec<(u64, Rect, f32)>) {
        let (width, height) = (frame.width(), frame.height());
        let paint = PixmapPaint {
            quality: FilterQuality::Bilinear,
            ..Default::default()
        };
        for (id, area, growth) in overlays {
            let tile = &self.tiles[&id];
            let cap = &tile.cap;
            let head = f64::from(tile.header_height(area));
            // A reflow can stretch each axis differently. Use the same output
            // point for both overlays, including popup and decoration offsets.
            // Keyboard input has a target but no pointer coordinates. Park the
            // overlay in that window without moving the real Wayland pointer.
            let seats = self.visible.iter().filter(|(window, _, _)| *window == id);
            let mut parked = 0;
            let seats = seats.map(move |(_, a, factor)| {
                let (u, v) = match a.x.zip(a.y) {
                    Some((x, y)) => ((x - cap.origin_x) / cap.logical_width,
                                     (y - cap.origin_y) / cap.logical_height),
                    None => {
                        let spot = (0.15 + 0.23 * (parked % 4) as f64, 0.82 - 0.1 * (parked / 4) as f64);
                        parked += 1;
                        spot
                    }
                };
                let x = area.x as f64 + u * area.w as f64;
                let y = area.y as f64 + head + v * (area.h as f64 - head);
                (a, *factor, (x, y))
            });
            // Draw both overlays in output pixels, independent of the window zoom.
            let ui_scale = (area.w as f32 / 520.).clamp(0.75, 1.2).min(growth * 1.2);
            if ui_scale < 0.12 {
                continue;
            }
            let inset = head.round() as u32;
            let bounds = Rect {
                y: area.y + inset,
                h: area.h.saturating_sub(inset),
                ..area
            };
            let mut target = crate::render::OverlayTarget {
                width,
                height,
                origin_x: 0.,
                origin_y: 0.,
                scale: 1.,
                rgba: frame.data_mut(),
            };
            for (a, factor, point) in seats.clone() {
                let badge = self.badges.entry(a.seat).or_default();
                self.covered.extend(badge.seat_badge(
                    &mut target,
                    a,
                    point,
                    bounds,
                    ui_scale * factor,
                ));
                self.animating |= badge.animating;
            }
            for (a, factor, (x, y)) in seats {
                let arrow_scale = 0.44 * ui_scale * factor;
                let icon = self.cursors.entry(a.seat).or_insert_with(|| {
                    Pixmap::from_vec(
                        cursor_rgba(id, Some(a.seat as u64), true, false),
                        resvg::tiny_skia::IntSize::from_wh(72, 72).unwrap(),
                    )
                    .unwrap()
                });
                let (x, y) = (
                    (x as f32 - 20. * arrow_scale).round(),
                    (y as f32 - 20. * arrow_scale).round(),
                );
                let side = (72. * arrow_scale).ceil() + 1.;
                let (l, t) = ((x as u32).saturating_sub(1), (y as u32).saturating_sub(1));
                let (r, b) = (
                    ((x + side) as u32).min(width),
                    ((y + side) as u32).min(height),
                );
                if l < r && t < b {
                    self.covered.push(Rect {
                        x: l,
                        y: t,
                        w: r - l,
                        h: b - t,
                    });
                }
                frame.draw_pixmap(
                    0,
                    0,
                    icon.as_ref(),
                    &paint,
                    Transform::from_row(arrow_scale, 0., 0., arrow_scale, x, y),
                    None,
                );
            }
        }
    }
}

impl Options {
    fn grid_transition(&self) -> Option<Pop> {
        (!self.clean && !self.no_transitions).then(Pop::default)
    }

    pub(crate) fn grid_snapshot(&self, socket: &Path) -> Result<(u32, u32, Vec<u64>)> {
        use std::io::Write;
        let mut grid = Grid::new(socket)?;
        // A window can be listed before its first buffer arrives. Don't
        // report a successful PNG with a blank tile for a pending window.
        let start = Instant::now();
        let mut previous = None;
        let frame = loop {
            let frame = grid
                .draw(self, || Ok(previous.take()))?
                .context("no matching windows")?
                .image;
            if grid.tiles.len() == grid.layout.len() {
                break frame;
            }
            if start.elapsed() >= Duration::from_millis(250) {
                bail!("a selected window has no renderable elements yet");
            }
            previous = Some(frame);
            std::thread::sleep(Duration::from_millis(16));
        };
        let png = frame.encode_png()?;
        std::fs::File::create_new(&self.output)?.write_all(&png)?;
        Ok((frame.width(), frame.height(), grid.layout))
    }

    pub(super) fn record_grid(
        &self,
        socket: &Path,
        stop: &AtomicBool,
        mut ready: Option<std::sync::mpsc::Sender<&'static str>>,
        kind: &'static str,
        pipe: &mut std::process::ChildStdin,
    ) -> Result<()> {
        let mut grid = Grid::new(socket)?;
        grid.pop = self.grid_transition();
        let mut frame = grid
            .draw(self, || Ok(None))?
            .context("no matching windows")?;
        let (width, height) = (frame.image.width(), frame.image.height());
        stream::sized_header(pipe, self.fps, width, height)?;
        let mut canvas = canvas::Canvas::sized(width, height);
        let fps = self.fps as u64;
        let end = self.duration.map(|s| s * fps).unwrap_or(u64::MAX);
        let tail = Writer::run(pipe, self.fps, &mut canvas, |writer| {
            let mut tick = 0;
            let start = Instant::now();
            let mut last = 0;
            loop {
                let mut spare = None;
                if frame.damage.is_empty() {
                    spare = Some(frame.image);
                } else {
                    writer.submit(tick, frame)?;
                    last = tick;
                }
                if tick == 0 {
                    spare = writer.take()?;
                    self.announce(ready.take(), kind);
                }
                tick = (tick + 1)
                    .max((start.elapsed().as_secs_f64() * fps as f64) as u64)
                    .min(end);
                wait_until(
                    stop,
                    start + Duration::from_secs_f64(tick as f64 / fps as f64),
                );
                if stop.load(Ordering::Relaxed) || tick == end {
                    break;
                }
                // Read the next sources while the writer converts and sends this frame.
                let Some(next) = grid.draw(self, || Ok(writer.take()?.or(spare)))? else {
                    break;
                };
                frame = next;
            }
            writer.take()?;
            Ok((tick > last + 1).then_some(tick - 1))
        })?;
        if let Some(tick) = tail {
            stream::frame(pipe, tick, self.fps, canvas.planes())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_row_centers_and_makes_room_for_the_next_window() {
        let third = grid_cell(2, 3, W, H);
        assert_eq!((third.x, third.y, third.w, third.h), (320, 360, 640, 360));
        for i in 0..2 {
            assert_eq!(grid_cell(i, 3, W, H), grid_cell(i, 4, W, H));
        }
        let left = grid_cell(2, 4, W, H);
        assert_eq!(left, Rect { x: 0, ..third });
        assert_eq!(grid_cell(3, 4, W, H), Rect { x: 640, ..third });
        assert_eq!(interpolate(third, left, 0.5).x, 160);
        assert_eq!(grid_cell(3, 5, W, H).x, 214);
        assert_eq!(grid_cell(4, 5, W, H).x, 640);
    }

    #[test]
    fn narrow_windows_meet_at_the_seam_without_changing_the_two_window_layout() {
        let left = |n, i| tile_left(grid_cell(i, n, W, H), n, i, 400.);
        assert_eq!(left(2, 0), 120.);
        assert_eq!(left(3, 2), 440.);
        for (n, i) in [(3, 0), (4, 0), (4, 2)] {
            assert_eq!(left(n, i + 1) - left(n, i) - 400., 10.);
        }
    }

    #[test]
    fn adaptive_grid_uses_selected_windows_and_even_video_dimensions() {
        let first = fixture::window(1152, 720);
        let mut second = first.clone();
        second.id = 2;
        let windows = [first, second];
        assert_eq!(
            grid_size(&windows, &Selection::Ids(vec![1]), true),
            (1162, 778)
        );
        assert_eq!(grid_size(&windows, &Selection::All, true), (1920, 644));
        assert_eq!(grid_size(&[], &Selection::Active, true), (W, H));
        assert!(
            Options::from_mcp(&serde_json::json!({"path":"/tmp/test.mp4","adaptive":true}))
                .is_err()
        );
    }

    #[test]
    fn tile_deltas_match_a_fresh_grid_including_corners_and_titles() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("slot");
        let mut win = fixture::window(641, 361);
        let mut raw = fixture::image(641, 361);
        let capture = fixture::capture(&path, &raw);
        let cell = Rect {
            x: 510,
            y: 0,
            w: 510,
            h: 312,
        };
        let area = Rect {
            x: 517,
            y: 6,
            w: 496,
            h: 300,
        };
        let mut frame = Pixmap::new(1020, 312).unwrap();
        let mut previous = None;
        for (x, y) in [(0, 0), (129, 200), (640, 360), (0, 12), (129, 200)] {
            let before = raw.clone();
            raw.data_mut()[4 * (y * 641 + x)] ^= 255;
            if x == 0 && y == 12 {
                win.title = "Renamed".into();
            }
            std::fs::write(&path, raw.data()).unwrap();
            let pixels = Pixels {
                capture: capture.clone(),
                changes: Some(damage::between(&raw, &before)),
            };
            let (mut tile, delta) = Tile::update(&win, previous, pixels.clone(), true).unwrap();
            let damage = tile
                .paint(&win, &mut frame, area, Some(cell), delta)
                .unwrap();
            if x == 129 {
                assert!(damage[0].w < cell.w);
            }
            let mut reference = Pixmap::new(1020, 312).unwrap();
            let (mut fresh, _) = Tile::update(&win, None, pixels, true).unwrap();
            fresh
                .paint(&win, &mut reference, area, Some(cell), None)
                .unwrap();
            assert!(reference.data() == frame.data(), "mismatch at {x},{y}");
            previous = Some(tile);
        }
    }

    #[test]
    fn pointer_changes_window_at_minimum_size() {
        let start = Instant::now();
        let pos = SeatPosition {
            seat: 1,
            name: None,
            x: Some(50.),
            y: Some(40.),
            age_ms: 0,
            action: None,
        };
        let mut pointer = Pointer {
            window: 1,
            position: pos.clone(),
            departure: None,
        };
        let next = SeatPosition {
            x: Some(300.),
            ..pos
        };
        for (ms, id, x, scale) in [
            (0, 1, 50., 1.),
            (90, 1, 50., 0.725),
            (180, 2, 300., 0.45),
            (270, 2, 300., 0.725),
            (360, 2, 300., 1.),
        ] {
            let (window, at, size) = pointer.sample(start + Duration::from_millis(ms), 2, &next);
            assert_eq!((window, at.x), (id, Some(x)));
            assert!((size - scale).abs() < 0.001);
        }
    }

    #[test]
    fn grid_options() {
        let defaults = serde_json::json!({"path":"/tmp/test.mp4","windows":"active","active_ms":500,"cursor":31});
        let options = Options::from_mcp(&defaults).unwrap();
        assert_eq!(options.fps, 60);
        assert!(options.grid_transition().is_some());
        for flag in ["clean", "no_transitions"] {
            let mut args = defaults.clone();
            args[flag] = true.into();
            let options = Options::from_mcp(&args).unwrap();
            assert!(options.grid_transition().is_none());
        }
        for fps in [0, 1, 60, 120, 121] {
            let args = serde_json::json!({"path":"/tmp/test.mp4","windows":"all","fps":fps});
            assert_eq!(Options::from_mcp(&args).is_ok(), (1..=120).contains(&fps));
        }
    }

    #[test]
    fn selection() {
        assert!(matches!("4,1,4".parse(),Ok(Selection::Ids(ids)) if ids==[4,1]));
        for bad in ["", "1,", "0", "all,1"] {
            assert!(bad.parse::<Selection>().is_err());
        }
    }
}
