use crate::render::pixels;
use anyhow::Result;
use resvg::tiny_skia::Pixmap;
use std::time::Instant;

pub(super) const FADE: f64 = 0.2;

pub(super) struct Transition {
    previous: Pixmap,
    start: Instant,
}

impl Transition {
    pub fn new(previous: Pixmap) -> Self {
        Self {
            previous,
            start: Instant::now(),
        }
    }

    // Let the new pointer grow after the blend, even when the host only
    // manages a couple of frames during the transition.
    pub fn cursor_scale(&self) -> f32 {
        ((self.start.elapsed().as_secs_f64() - FADE) / 0.28).clamp(0., 1.) as f32
    }

    // Work on the video clock. Slow machines skip intermediate frames
    // instead of pausing the recording or delaying live input.
    pub fn frame(&mut self, current: &mut Pixmap) -> Result<Option<Pixmap>> {
        let t = self.start.elapsed().as_secs_f64() / FADE;
        if t >= 1. {
            return Ok(None);
        }
        blend(&mut self.previous, current, t as f32).map(Some)
    }
}

pub(super) fn blend(old: &mut Pixmap, new: &mut Pixmap, t: f32) -> Result<Pixmap> {
    let mut frame = Pixmap::new(1280, 720).unwrap();
    pixels::zoom(old.as_mut(), frame.as_mut(), 1. - 0.045 * t as f64)?;
    let weight = (256. * t).round() as u16;
    if weight > 0 {
        let mut incoming = Pixmap::new(1280, 720).unwrap();
        pixels::zoom(new.as_mut(), incoming.as_mut(), 0.955 + 0.045 * t as f64)?;
        // Both images are premultiplied. This is additive blending over
        // black, with the same opacity and zoom curves as the cursor handoff.
        for (dst, src) in frame.data_mut().iter_mut().zip(incoming.data()) {
            *dst = ((u16::from(*dst) * (256 - weight) + u16::from(*src) * weight + 128) >> 8) as u8;
        }
    }
    Ok(frame)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn crossfade_keeps_both_centres_and_zooms_toward_the_incoming_window() {
        let mut old = Pixmap::new(1280, 720).unwrap();
        old.fill(resvg::tiny_skia::Color::from_rgba8(252, 0, 0, 255));
        let mut new = Pixmap::new(640, 360).unwrap();
        new.fill(resvg::tiny_skia::Color::from_rgba8(0, 0, 240, 255));
        for (time, expected) in [(0., [252, 0, 0]), (0.5, [126, 0, 120]), (1., [0, 0, 240])] {
            let frame = blend(&mut old, &mut new, time).unwrap();
            let centre = (360 * 1280 + 640) * 4;
            assert_eq!(frame.data()[centre..centre + 3], expected);
            if time == 0.5 {
                assert_eq!(frame.data()[0..3], [0, 0, 0]);
            }
        }
    }
}
