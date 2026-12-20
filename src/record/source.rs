//! Keep the last unannotated image so a tiny change need not cross
//! the process boundary as a full screen. Fallbacks always rewrite the file.
use super::damage;
use crate::{
    protocol::{CaptureResult, IpcData},
    render::RenderedCapture,
};
use anyhow::{Context, Result};
use resvg::tiny_skia::{IntSize, Pixmap};
use std::{
    collections::VecDeque,
    fs::File,
    io::Write,
    os::unix::fs::FileExt,
    time::{Duration, Instant},
};

struct Source {
    id: u64,
    cap: CaptureResult,
    image: Pixmap,
    last: Instant,
}

#[derive(Default)]
pub(crate) struct SourceCache(VecDeque<Source>);

impl SourceCache {
    pub fn expire(&mut self) {
        self.0.retain(|s| {
            s.last.elapsed() <= Duration::from_secs(2) && std::path::Path::new(&s.cap.path).exists()
        });
    }

    pub fn write(&mut self, id: u64, path: String, frame: RenderedCapture) -> Result<IpcData> {
        let cap = CaptureResult {
            instance: None,
            path,
            width: frame.width,
            height: frame.height,
            logical_width: frame.logical_width,
            logical_height: frame.logical_height,
            scale: f64::from(frame.width) / frame.logical_width,
            origin_x: frame.origin_x,
            origin_y: frame.origin_y,
        };
        let dim = IntSize::from_wh(frame.width, frame.height).context("invalid image size")?;
        let image = Pixmap::from_vec(frame.rgba, dim).context("invalid pixel buffer")?;
        let mut file = File::options()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&cap.path)?;
        // A recorder owns one path. Remove its old baseline before writing so
        // a partial write can never be used as the basis for the next delta.
        let old = self
            .0
            .iter()
            .position(|s| s.cap.path == cap.path)
            .and_then(|i| self.0.remove(i))
            .filter(|s| s.id == id && s.cap == cap)
            .filter(|_| {
                file.metadata()
                    .is_ok_and(|m| m.len() == image.data().len() as u64)
            });
        let changes = if let Some(previous) = old {
            let regions = damage::between(&image, &previous.image);
            let stride = image.width() as usize * 4;
            for range in ranges(&regions, stride) {
                let offset = range.start as u64;
                file.write_all_at(&image.data()[range], offset)?;
            }
            Some(regions)
        } else {
            file.write_all(image.data())?;
            file.set_len(image.data().len() as u64)?;
            None
        };
        // Share a fixed budget across concurrent recorders. Bound the entry
        // count as well, even for tiny windows.
        const BUDGET: usize = 32 * 1024 * 1024;
        if image.data().len() <= BUDGET {
            let mut used = self.0.iter().map(|s| s.image.data().len()).sum::<usize>();
            while self.0.len() >= 8 || used + image.data().len() > BUDGET {
                used -= self.0.pop_front().unwrap().image.data().len();
            }
            self.0.push_back(Source {
                id,
                cap: cap.clone(),
                image,
                last: Instant::now(),
            });
        }
        Ok(IpcData::RecordPixels {
            capture: cap,
            changes,
        })
    }
}

// A small cursor or narrow animated widget should not copy the full
// row across processes. On wide updates prefer a single contiguous I/O.
fn ranges(
    rects: &[crate::render::pixels::Rect],
    stride: usize,
) -> impl Iterator<Item = std::ops::Range<usize>> + '_ {
    rects.iter().flat_map(move |r| {
        let mut r = *r;
        let width = (stride / 4) as u32;
        if r.w >= width.div_ceil(2) {
            r.x = 0;
            r.w = width;
        }
        damage::byte_ranges(r, stride)
    })
}

// Read the changed strips or erase transient overlays from the
// unannotated source. The file is unchanged until the next RecordSource.
pub(super) fn restore_regions(
    frame: &mut Pixmap,
    path: &str,
    rows: u32,
    covered: &[crate::render::pixels::Rect],
) -> Result<()> {
    if covered.is_empty() {
        return Ok(());
    }
    let file = std::fs::File::open(path)?;
    let stride = frame.width() as usize * 4;
    let pixels = &mut frame.data_mut()[rows as usize * stride..];
    for range in ranges(covered, stride) {
        let offset = range.start as u64;
        file.read_exact_at(&mut pixels[range], offset)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::pixels::Rect;

    #[test]
    fn narrow_changes_copy_only_the_selected_pixels() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source");
        let (w, h) = (19, 13);
        let mut frame = Pixmap::new(w, h + 3).unwrap();
        let pixels: Vec<_> = (0..w * h * 4).map(|p| (p % 251 + 1) as u8).collect();
        std::fs::write(&path, &pixels).unwrap();
        let narrow = Rect {
            x: 15,
            y: 9,
            w: 4,
            h: 4,
        };
        let wide = Rect {
            x: 1,
            y: 0,
            w: 10,
            h: 2,
        };
        assert_eq!(ranges(&[narrow], 76).map(|r| r.len()).sum::<usize>(), 64);
        assert!(ranges(&[wide], 76).eq(std::iter::once(0..152)));
        restore_regions(&mut frame, path.to_str().unwrap(), 3, &[narrow, wide]).unwrap();
        let data = frame.data();
        assert!(data[..3 * 76].iter().all(|&b| b == 0));
        for (i, &value) in data[3 * 76..].iter().enumerate() {
            let inside = i / 76 < 2 || (i / 76 >= 9 && i % 76 >= 60);
            assert_eq!(value, if inside { pixels[i] } else { 0 });
        }
    }

    #[test]
    fn only_a_matching_recent_recording_can_receive_deltas() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first").to_string_lossy().into_owned();
        let next = dir.path().join("second").to_string_lossy().into_owned();
        let (w, h) = (331, 129);
        let mut pixels = vec![0; (w * h * 4) as usize];
        let mut cache = SourceCache::default();
        let save = |cache: &mut SourceCache, id, path: &str, pixels: &[u8], origin_x| {
            let frame = RenderedCapture {
                width: w,
                height: h,
                logical_width: f64::from(w),
                logical_height: f64::from(h),
                origin_x,
                origin_y: -4.,
                scale: 1.,
                rgba: pixels.to_vec(),
            };
            let IpcData::RecordPixels { changes, .. } =
                cache.write(id, path.to_owned(), frame).unwrap()
            else {
                panic!()
            };
            assert_eq!(
                std::fs::read(path)
                    .unwrap()
                    .iter()
                    .zip(pixels)
                    .position(|(a, b)| a != b),
                None
            );
            changes
        };
        assert_eq!(save(&mut cache, 1, &first, &pixels, 0.), None);
        assert_eq!(save(&mut cache, 1, &first, &pixels, 0.), Some(vec![]));
        std::fs::remove_file(&first).unwrap();
        assert_eq!(save(&mut cache, 1, &first, &pixels, 0.), None);
        let p = ((w * 20 + 137) * 4) as usize;
        pixels[p] = 35;
        let delta = save(&mut cache, 1, &first, &pixels, 0.).unwrap();
        assert_eq!(
            delta,
            [Rect {
                x: 128,
                y: 16,
                w: 64,
                h: 16
            }]
        );
        let mut restored = Pixmap::new(w, h + 5).unwrap();
        restore_regions(&mut restored, &first, 5, &delta).unwrap();
        assert_eq!(restored.data()[(w * 5 * 4) as usize + p], 35);
        assert_eq!(save(&mut cache, 2, &first, &pixels, 0.), None);
        assert_eq!(save(&mut cache, 2, &first, &pixels, -1.), None);
        assert_eq!(save(&mut cache, 2, &next, &pixels, -1.), None);
        assert_eq!(save(&mut cache, 2, &first, &pixels, -1.), Some(vec![]));
        cache.0.front_mut().unwrap().last -= Duration::from_secs(3);
        cache.expire();
        assert_eq!(save(&mut cache, 2, &first, &pixels, -1.), Some(vec![]));
        assert_eq!(save(&mut cache, 2, &next, &pixels, -1.), None);
    }
}
