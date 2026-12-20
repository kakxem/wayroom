use crate::{
    protocol::CaptureResult,
    render::pixels::{self, Rect},
};
use anyhow::{Context, Result};
use resvg::tiny_skia::Pixmap;
use std::io::Read;
use yuv::{
    rgba_to_yuv420, BufferStoreMut::Borrowed, YuvConversionMode, YuvPlanarImageMut, YuvRange,
    YuvStandardMatrix,
};

use pixels::{H, W};
#[cfg(test)]
const AREA: usize = (W * H) as usize;
// The YUV converter borrows height * stride bytes from the first pixel.
// An x offset can borrow into the next row except at the bottom of the
// unpadded RGBA image. There, convert the full width of the final strip.
fn rgba_span(clip: Rect, area: Rect) -> (u32, u32) {
    if clip.y + clip.h == area.h {
        (0, area.w)
    } else {
        (clip.x, clip.w)
    }
}

pub(super) fn read_frame(
    cap: &CaptureResult,
    rows: u32,
    previous: Option<Pixmap>,
) -> Result<Pixmap> {
    let height = cap
        .height
        .checked_add(rows)
        .context("frame height overflow")?;
    let mut frame = previous
        .filter(|p| p.width() == cap.width && p.height() == height)
        .or_else(|| Pixmap::new(cap.width, height))
        .context("invalid frame size")?;
    std::fs::File::open(&cap.path)?
        .read_exact(&mut frame.data_mut()[(rows * cap.width * 4) as usize..])?;
    Ok(frame)
}

// Reserve an extra stride so an offset, bottom-edge region can borrow
// whole rows without crossing a plane boundary. Send only the visible rows.
pub(super) struct Canvas {
    width: u32,
    height: u32,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
    scaled: Option<Pixmap>,
    area: Rect,
}
impl Canvas {
    pub fn new() -> Self {
        Self::sized(W, H)
    }

    pub fn sized(width: u32, height: u32) -> Self {
        let area = (width * height) as usize;
        Self {
            width,
            height,
            y: vec![16; area + width as usize],
            u: vec![128; area / 4 + width as usize / 2],
            v: vec![128; area / 4 + width as usize / 2],
            scaled: None,
            area: Rect::full(width, height),
        }
    }

    pub fn planes(&self) -> [&[u8]; 3] {
        let area = (self.width * self.height) as usize;
        [&self.y[..area], &self.u[..area / 4], &self.v[..area / 4]]
    }

    pub fn update(&mut self, frame: &mut Pixmap) -> Result<bool> {
        let full = Rect::full(frame.width(), frame.height());
        self.repaint(frame, &[full])
    }

    pub fn repaint(&mut self, frame: &mut Pixmap, changed: &[Rect]) -> Result<bool> {
        if changed.is_empty() {
            return Ok(false);
        }
        let (w, h) = (frame.width(), frame.height());
        let area = if (w, h) == (self.width, self.height) {
            Rect::full(w, h)
        } else {
            anyhow::ensure!(
                (self.width, self.height) == (W, H),
                "grid resolution changed"
            );
            fit(w, h)
        };
        let regions = super::damage::scaled(changed, w, h, area);
        if self.area != area {
            self.y.fill(16);
            self.u.fill(128);
            self.v.fill(128);
            self.scaled = None;
            self.area = area;
        }
        let source = if (w, h) == (area.w, area.h) {
            frame
        } else {
            let scaled = self
                .scaled
                .get_or_insert_with(|| Pixmap::new(area.w, area.h).unwrap());
            pixels::blit(
                frame.as_mut(),
                scaled.as_mut(),
                Rect::full(area.w, area.h),
                &regions,
            )?;
            scaled
        };
        for clip in regions {
            let y = area.y + clip.y;
            let h = clip.h;
            let (left, w) = rgba_span(clip, area);
            let x = area.x + left;
            let p = (y * self.width + x) as usize;
            let c = (y / 2 * (self.width / 2) + x / 2) as usize;
            let count = (h * self.width) as usize;
            let mut dst = YuvPlanarImageMut {
                y_plane: Borrowed(&mut self.y[p..p + count]),
                y_stride: self.width,
                u_plane: Borrowed(&mut self.u[c..c + count / 4]),
                u_stride: self.width / 2,
                v_plane: Borrowed(&mut self.v[c..c + count / 4]),
                v_stride: self.width / 2,
                width: w,
                height: h,
            };
            let begin = ((clip.y * area.w + left) * 4) as usize;
            let data = &source.data()[begin..begin + (h * area.w * 4) as usize];
            rgba_to_yuv420(
                &mut dst,
                data,
                area.w * 4,
                YuvRange::Limited,
                YuvStandardMatrix::Bt601,
                YuvConversionMode::Balanced,
            )?;
        }
        Ok(true)
    }
}

pub(super) use pixels::fit;

#[cfg(test)]
mod tests {
    use super::super::damage;
    use super::*;

    #[test]
    fn unchanged_pixels_and_black_bars() {
        let mut frame = Pixmap::new(319, 323).unwrap();
        frame.fill(resvg::tiny_skia::Color::WHITE);
        let mut canvas = Canvas::new();
        assert!(canvas.update(&mut frame).unwrap());
        assert_eq!(canvas.planes()[0][0], 16);
        assert_eq!(canvas.planes()[0][AREA / 2 + W as usize / 2], 235);
        assert!(canvas
            .planes()
            .into_iter()
            .skip(1)
            .flatten()
            .all(|&b| b == 128));
        let prior = frame.clone();
        let changes = damage::between(&frame, &prior);
        assert!(!canvas.repaint(&mut frame, &changes).unwrap());
        let mut full = Pixmap::new(W, H).unwrap();
        full.fill(resvg::tiny_skia::Color::WHITE);
        assert!(canvas.update(&mut full).unwrap());
        assert!(canvas.planes()[0].iter().all(|&v| v == 235));
        canvas.update(&mut frame).unwrap();
        assert_eq!(canvas.planes()[0][0], 16);
    }

    #[test]
    fn fitted_planes_match_a_padded_rgba_image() {
        for (w, h) in [(1152, 720), (1280, 640), (558, 720), (1280, 82)] {
            let area = fit(w, h);
            assert_eq!((w, h), (area.w, area.h));
            let mut raw = super::super::fixture::image(w, h);
            let mut padded = Pixmap::new(W, H).unwrap();
            pixels::blit(raw.as_mut(), padded.as_mut(), area, &[Rect::full(w, h)]).unwrap();
            let mut direct = Canvas::new();
            let mut reference = Canvas::new();
            direct.update(&mut raw).unwrap();
            reference.update(&mut padded).unwrap();
            assert!(direct.planes() == reference.planes(), "{w}x{h}");
        }
    }

    #[test]
    fn adaptive_damage_uses_the_canvas_chroma_stride() {
        for (w, h) in [(1162, 778), (1920, 644)] {
            let mut frame = Pixmap::new(w, h).unwrap();
            let mut incremental = Canvas::sized(w, h);
            incremental.update(&mut frame).unwrap();
            let old = frame.clone();
            let p = ((h - 12) * w + 320) as usize * 4;
            frame.data_mut()[p..p + 4].copy_from_slice(&[255, 0, 0, 255]);
            let changes = damage::between(&frame, &old);
            incremental.repaint(&mut frame, &changes).unwrap();
            let mut full = Canvas::sized(w, h);
            full.update(&mut frame).unwrap();
            assert!(incremental.planes() == full.planes());
        }
    }

    #[test]
    fn incremental_update_matches_a_complete_render() {
        let mut incremental = Canvas::new();
        let mut reference = Canvas::new();
        for (w, h) in [
            (1320, 843),
            (641, 361),
            (1920, 1080),
            (1280, 720),
            (55, 187),
            (1171, 97),
            (1152, 720),
            (1280, 660),
            (600, 720),
            (19, 89),
        ] {
            let mut frame = super::super::fixture::image(w, h);
            incremental.update(&mut frame).unwrap();
            let old = frame.clone();
            for (x, y) in [
                (0, 0),
                (w / 3, 31),
                (w / 2, 32),
                (w - 1, h - 1),
                (w / 2, h - 2),
                (w - 1, h / 2),
            ] {
                let p = ((y * w + x) * 4) as usize;
                frame.data_mut()[p..p + 3].fill(255);
            }
            let changes = damage::between(&frame, &old);
            assert!(incremental.repaint(&mut frame, &changes).unwrap());
            reference.update(&mut frame).unwrap();
            assert!(
                reference.planes() == incremental.planes(),
                "incomplete update for {w}x{h}"
            );
        }
    }
}
