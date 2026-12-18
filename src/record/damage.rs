//! GUI clients often mark the entire surface as damaged. Compare actual
//! bytes instead. The same spans drive live conversion and lossless storage.
use crate::render::pixels::Rect;
use resvg::tiny_skia::Pixmap;

pub(super) fn between(frame: &Pixmap, previous: &Pixmap) -> Vec<Rect> {
    const LINES: usize = 16;
    const BLOCK: usize = 64 * 4;
    let stride = frame.width() as usize * 4;
    let old = previous.data();
    let mut result: Vec<Rect> = Vec::new();
    for (i, (a, b)) in frame
        .data()
        .chunks(stride * LINES)
        .zip(old.chunks(stride * LINES))
        .enumerate()
    {
        if a == b {
            continue;
        }
        let (mut lo, mut hi) = (stride, 0usize);
        for (row, last) in a.chunks_exact(stride).zip(b.chunks_exact(stride)) {
            if lo == 0 && hi == stride {
                break;
            }
            if row == last {
                continue;
            }
            let mut spans = row
                .chunks(BLOCK)
                .zip(last.chunks(BLOCK))
                .enumerate()
                .filter(|(_, (r, s))| r != s);
            if let Some((l, _)) = spans.next() {
                let r = spans.next_back().map_or(l, |(i, _)| i);
                lo = lo.min(l * BLOCK);
                hi = hi.max(((r + 1) * BLOCK).min(stride));
            }
        }
        let x = (lo / 4) as u32;
        let y = (i * LINES) as u32;
        let w = ((hi - lo) / 4) as u32;
        let h = (a.len() / stride) as u32;
        if let Some(prev) = result
            .last_mut()
            .filter(|p| p.x == x && p.w == w && p.y + p.h == y)
        {
            prev.h += h;
        } else {
            result.push(Rect { x, y, w, h });
        }
    }
    result
}

// Include bilinear neighbours on each side. Align the output to chroma
// pairs and SIMD blocks, then join strips that touch in output space.
pub(super) fn scaled(regions: &[Rect], w: u32, h: u32, area: Rect) -> Vec<Rect> {
    let mut result: Vec<Rect> = Vec::new();
    let begin = |n: u32, d: u32, s: u32, round: u32| {
        ((u64::from(n.saturating_sub(2)) * u64::from(d) / u64::from(s)) as u32) / round * round
    };
    let end = |n: u32, d: u32, s: u32, round: u32| {
        let end = ((u64::from(n) + 2) * u64::from(d)).div_ceil(u64::from(s)) as u32;
        (end.div_ceil(round) * round).min(d)
    };
    for r in regions {
        let x = begin(r.x, area.w, w, 64);
        let right = end(r.x + r.w, area.w, w, 64);
        let y = begin(r.y, area.h, h, 2);
        let bottom = end(r.y + r.h, area.h, h, 2);
        if let Some(prev) = result
            .last_mut()
            .filter(|p| p.x == x && p.w == right - x && p.y + p.h >= y && p.y <= bottom)
        {
            let top = prev.y.min(y);
            prev.h = (prev.y + prev.h).max(bottom) - top;
            prev.y = top;
        } else {
            result.push(Rect {
                x,
                y,
                w: right - x,
                h: bottom - y,
            });
        }
    }
    result
}

// Coalesce contiguous rows for full-width updates.
pub(super) fn byte_ranges(
    span: Rect,
    stride: usize,
) -> impl Iterator<Item = std::ops::Range<usize>> {
    let len = span.w as usize * 4;
    let start = span.y as usize * stride + span.x as usize * 4;
    let count = if len == stride { 1 } else { span.h as usize };
    let width = if len == stride {
        len * span.h as usize
    } else {
        len
    };
    (0..count).map(move |row| {
        let p = start + stride * row;
        p..p + width
    })
}
