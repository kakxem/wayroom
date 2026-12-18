//! CPU resampling for packed, premultiplied 32-bit images.
use anyhow::{ensure, Result};
use pixman::{Filter, FormatCode, Image, Operation, Repeat, Transform};
use resvg::tiny_skia::PixmapMut;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}
impl Rect {
    pub fn full(w: u32, h: u32) -> Self {
        Self { x: 0, y: 0, w, h }
    }
}
pub const W: u32 = 1280;
pub const H: u32 = 720;
pub fn fit(w: u32, h: u32) -> Rect {
    let scale = (W as f64 / w as f64).min(H as f64 / h as f64);
    let fit = |n: u32| ((n as f64 * scale).round() as u32 & !1).max(2);
    let (dw, dh) = (fit(w), fit(h));
    Rect {
        x: ((W - dw) / 2) & !1,
        y: ((H - dh) / 2) & !1,
        w: dw,
        h: dh,
    }
}

fn image<'a>(pixels: &'a mut PixmapMut<'_>) -> Result<Image<'a, 'static>> {
    let (w, h) = (pixels.width() as usize, pixels.height() as usize);
    ensure!(w <= 32767 && h <= 32767, "image too large to scale");
    let bytes = pixels.data_mut();
    ensure!(bytes.len() >= w * h * 4, "short pixel buffer");
    let words = bytemuck::try_cast_slice_mut(bytes)
        .map_err(|_| anyhow::anyhow!("unaligned pixel buffer"))?;
    // Src copies and filters all four channels independently. Use the same
    // native layout on both sides; no red/blue swap or alpha blending.
    Ok(Image::from_slice_mut(
        FormatCode::A8R8G8B8,
        w,
        h,
        words,
        w * 4,
        false,
    )?)
}

pub fn resize(src: PixmapMut<'_>, dst: PixmapMut<'_>) -> Result<()> {
    let area = Rect::full(dst.width(), dst.height());
    blit(src, dst, area, &[area])
}

pub fn blit(mut src: PixmapMut<'_>, dst: PixmapMut<'_>, area: Rect, clips: &[Rect]) -> Result<()> {
    let src = image(&mut src)?;
    blit_image(src, dst, area, clips)
}

pub(super) fn blit_image(
    mut src: Image<'_, '_>,
    mut dst: PixmapMut<'_>,
    area: Rect,
    clips: &[Rect],
) -> Result<()> {
    let sx = src.width() as f64 / area.w as f64;
    let sy = src.height() as f64 / area.h as f64;
    let mut dst = image(&mut dst)?;
    src.set_transform(Transform::from_scale(sx, sy))?;
    src.set_filter(Filter::Bilinear, &[])?;
    src.set_repeat(Repeat::Pad);
    for clip in clips {
        let at = (clip.x as i32, clip.y as i32);
        let dest = ((area.x + clip.x) as i32, (area.y + clip.y) as i32);
        dst.composite32(
            Operation::Src,
            &src,
            None,
            at,
            (0, 0),
            dest,
            (clip.w as i32, clip.h as i32),
        );
    }
    Ok(())
}

// A centred floating-point transform preserves the original 4.5% zoom.
// Pixels beyond the edges are transparent black.
pub fn zoom(mut src: PixmapMut<'_>, mut dst: PixmapMut<'_>, zoom: f64) -> Result<()> {
    let (w, h) = (src.width() as f64, src.height() as f64);
    let (dw, dh) = (dst.width() as f64, dst.height() as f64);
    let step = 1. / ((dw / w).min(dh / h) * zoom);
    let mut src = image(&mut src)?;
    let mut dst = image(&mut dst)?;
    src.set_transform(Transform::new([
        [step, 0., (w - dw * step) / 2.],
        [0., step, (h - dh * step) / 2.],
        [0., 0., 1.],
    ]))?;
    src.set_filter(Filter::Bilinear, &[])?;
    dst.composite32(
        Operation::Src,
        &src,
        None,
        (0, 0),
        (0, 0),
        (0, 0),
        (dw as i32, dh as i32),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use resvg::tiny_skia::Pixmap;

    #[test]
    fn video_readback_scales_at_most_once_and_reserves_caption_space() {
        use crate::protocol::CaptureSize;
        use crate::render::overlay::caption_height;
        for title in [false, true] {
            let target = CaptureSize::Video { title };
            assert_eq!(target.dimensions(1320, 760), (1320, 760));
            assert_eq!(
                target.dimensions(1920, 1080),
                if title { (1152, 648) } else { (1280, 720) }
            );
            for (w, h) in [
                (1920, 1080),
                (3840, 2160),
                (1553, 1284),
                (1299, 2019),
                (5120, 1440),
            ] {
                let (out_w, out_h) = target.dimensions(w, h);
                let caption = |width| if title { caption_height(width) } else { 0 };
                let full = fit(w, h + caption(w));
                assert_eq!((out_w, out_h + caption(out_w)), (full.w, full.h));
                assert_eq!(fit(out_w, out_h + caption(out_w)), full);
            }
        }
    }

    #[test]
    fn resampling_preserves_solid_channels_and_opacity() {
        let mut src = Pixmap::new(131, 83).unwrap();
        for color in [[255, 255, 255, 255], [67, 141, 230, 255], [16, 8, 2, 64]] {
            for p in src.data_mut().as_chunks_mut::<4>().0 {
                p.copy_from_slice(&color);
            }
            for (w, h) in [(127, 80), (257, 150), (32, 29)] {
                let mut dst = Pixmap::new(w, h).unwrap();
                resize(src.as_mut(), dst.as_mut()).unwrap();
                assert!(dst.data().as_chunks::<4>().0.iter().all(|p| *p == color));
            }
        }
    }
}
