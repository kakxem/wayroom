//! Lossless storage for deferred capture. Pack changed strips into one LZ4 block
//! per sample. Positions stay in memory and never come from the file.
use super::damage;
use crate::protocol::CaptureResult;
use crate::render::pixels::Rect;
use anyhow::{ensure, Result};
use resvg::tiny_skia::Pixmap;
use std::{fs, os::unix::fs::FileExt, path::Path};

pub(super) enum Patch {
    Full,
    Delta(Vec<Rect>),
}

impl Patch {
    pub fn capture(
        path: &Path,
        cap: &CaptureResult,
        changes: Option<Vec<Rect>>,
    ) -> Result<Option<Patch>> {
        let full = Rect::full(cap.width, cap.height);
        let spans = changes.unwrap_or_else(|| vec![full]);
        if spans.is_empty() {
            return Ok(None);
        }
        let count = size(&spans);
        let stride = cap.width as usize * 4;
        let len = stride * cap.height as usize;
        let (patch, pixels) = if count >= len / 2 {
            let mut pixels = fs::read(&cap.path)?;
            ensure!(pixels.len() == len, "invalid deferred source size");
            predict::<false>(&mut pixels, stride);
            (Patch::Full, pixels)
        } else {
            let file = fs::File::open(&cap.path)?;
            let mut pixels = vec![0; count];
            let mut cursor = 0;
            for span in &spans {
                for range in damage::byte_ranges(*span, stride) {
                    let end = cursor + range.len();
                    file.read_exact_at(&mut pixels[cursor..end], range.start as u64)?;
                    cursor = end;
                }
            }
            (Patch::Delta(spans), pixels)
        };
        fs::write(path, lz4_flex::compress(&pixels))?;
        Ok(Some(patch))
    }

    pub fn apply(&self, path: &Path, frame: &mut Pixmap, rows: u32) -> Result<Vec<Rect>> {
        let w = frame.width();
        let stride = w as usize * 4;
        let h = frame.height() - rows;
        let pixels = &mut frame.data_mut()[rows as usize * stride..];
        // Expected sizes come from the in-memory manifest, not the file.
        let compressed = fs::read(path)?;
        match self {
            Self::Full => {
                unpack(&compressed, pixels)?;
                predict::<true>(pixels, stride);
                Ok(vec![Rect {
                    x: 0,
                    y: rows,
                    w,
                    h,
                }])
            }
            Self::Delta(spans) => {
                let size = size(spans);
                let mut data = vec![0; size];
                unpack(&compressed, &mut data)?;
                let mut cursor = 0;
                for span in spans {
                    for range in damage::byte_ranges(*span, stride) {
                        let end = cursor + range.len();
                        pixels[range].copy_from_slice(&data[cursor..end]);
                        cursor = end;
                    }
                }
                Ok(spans
                    .iter()
                    .map(|s| Rect {
                        y: s.y + rows,
                        ..*s
                    })
                    .collect())
            }
        }
    }

    pub fn complete(&self) -> bool {
        matches!(self, Self::Full)
    }
}

fn unpack(compressed: &[u8], data: &mut [u8]) -> Result<()> {
    let count = lz4_flex::decompress_into(compressed, data)?;
    ensure!(count == data.len(), "incomplete deferred pixels");
    Ok(())
}

// A vertical difference makes repeated gradients inexpensive for LZ4.
// Transform from bottom to top, then reconstruct from top to bottom.
fn predict<const UNDO: bool>(data: &mut [u8], stride: usize) {
    for step in (stride..data.len()).step_by(stride) {
        let pos = if UNDO { step } else { data.len() - step };
        let (before, after) = data.split_at_mut(pos);
        for (byte, &above) in after[..stride].iter_mut().zip(&before[pos - stride..]) {
            *byte = if UNDO {
                byte.wrapping_add(above)
            } else {
                byte.wrapping_sub(above)
            };
        }
    }
}

fn size(spans: &[Rect]) -> usize {
    spans.iter().map(|s| s.w as usize * s.h as usize * 4).sum()
}

#[cfg(test)]
pub(super) fn save_for_test(
    path: &Path,
    frame: &Pixmap,
    changes: Option<Vec<Rect>>,
) -> Result<Option<Patch>> {
    let raw = path.with_extension("rgba");
    fs::write(&raw, frame.data())?;
    let source = super::fixture::capture(&raw, frame);
    Patch::capture(path, &source, changes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_incomplete_and_truncated_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("frame.lz4");
        let mut frame = Pixmap::new(280, 192).unwrap();
        let full = save_for_test(&path, &frame, None).unwrap().unwrap();
        fs::write(&path, lz4_flex::compress(&[42; 21])).unwrap();
        assert!(full.apply(&path, &mut frame, 0).is_err());
        let prior = frame.clone();
        frame.data_mut()[9] ^= 1;
        let delta = save_for_test(&path, &frame, Some(damage::between(&frame, &prior)))
            .unwrap()
            .unwrap();
        assert!(!delta.complete());
        let mut data = fs::read(&path).unwrap();
        data.truncate(data.len() / 2);
        fs::write(&path, data).unwrap();
        assert!(delta.apply(&path, &mut frame, 0).is_err());
    }

    #[test]
    fn replays_exact_bytes_with_padding_transparency_and_odd_edges() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("frame.lz4");
        let (w, h) = (319, 197);
        let mut image = Pixmap::new(w, h).unwrap();
        for (i, p) in image.data_mut().as_chunks_mut::<4>().0.iter_mut().enumerate() {
            p.copy_from_slice(&[i as u8, (i >> 8) as u8, 91, 144]);
        }
        let mut out = Pixmap::new(w, h + 7).unwrap();
        let start = (w * 7 * 4) as usize;
        out.data_mut()[..start].fill(42);
        let first = save_for_test(&path, &image, None).unwrap().unwrap();
        assert!(first.complete());
        first.apply(&path, &mut out, 7).unwrap();
        assert_eq!(&out.data()[start..], image.data());
        assert!(
            save_for_test(&path, &image, Some(damage::between(&image, &image)))
                .unwrap()
                .is_none()
        );
        let old = image.clone();
        let end = image.data().len();
        for index in [0, 59, 1702, end - 5, end - 1] {
            image.data_mut()[index] ^= 1;
        }
        let delta = save_for_test(&path, &image, Some(damage::between(&image, &old)))
            .unwrap()
            .unwrap();
        assert!(!delta.complete());
        delta.apply(&path, &mut out, 7).unwrap();
        assert_eq!(&out.data()[start..], image.data());
        assert!(out.data()[..start].iter().all(|&b| b == 42));
    }
}
