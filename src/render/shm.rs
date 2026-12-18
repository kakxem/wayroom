//! Single-buffer capture and a software composition path for shared memory.
//! Any unsupported imports send the entire scene through GLES instead.
use super::{pixels, CaptureSize, RenderedCapture};
use resvg::tiny_skia::{IntSize, Pixmap};
use smithay::{
    backend::renderer::{
        damage::OutputDamageTracker,
        element::{surface::WaylandSurfaceRenderElement, AsRenderElements, Element},
        pixman::PixmanRenderer,
        utils::{with_renderer_surface_state, RendererSurfaceStateUserData},
        Bind, Color32F,
    },
    desktop::{PopupManager, Window},
    reexports::wayland_server::protocol::{wl_shm::Format, wl_surface::WlSurface},
    utils::{Point, Rectangle, Scale, Transform},
    wayland::{
        compositor::get_children,
        shm::{with_buffer_contents, BufferData},
    },
};

pub(crate) fn capture(window: &Window, scale: f64, size: CaptureSize) -> Option<RenderedCapture> {
    let geo = window.geometry().loc;
    if let Some(top) = window.toplevel() {
        let surface = top.wl_surface();
        if get_children(surface).is_empty()
            && PopupManager::popups_for_surface(surface).next().is_none()
        {
            if let Some((mut image, (w, h))) = read(surface, scale, size) {
                let (width, height) = size.dimensions(w, h);
                if (image.width(), image.height()) != (width, height) {
                    let mut scaled = Pixmap::new(width, height)?;
                    pixels::resize(image.as_mut(), scaled.as_mut()).ok()?;
                    image = scaled;
                }
                return Some(RenderedCapture {
                    width,
                    height,
                    logical_width: f64::from(w) / scale,
                    logical_height: f64::from(h) / scale,
                    scale,
                    origin_x: -f64::from(geo.x),
                    origin_y: -f64::from(geo.y),
                    rgba: image.take(),
                });
            }
        }
    }
    compose(window, scale, size)
}

// Use Smithay’s own placement and stacking for subsurfaces, viewports,
// transforms and nested menus. Do not map DMA-BUFs on the CPU or silently
// drop elements when an import fails.
fn compose(window: &Window, scale: f64, size: CaptureSize) -> Option<RenderedCapture> {
    let mut count = 0;
    let mut supported = true;
    window.with_surfaces(|_, states| {
        let Some(data) = states.data_map.get::<RendererSurfaceStateUserData>() else {
            return;
        };
        let state = data.lock().unwrap();
        let Some(buffer) = state.buffer() else {
            return;
        };
        count += 1;
        supported &= with_buffer_contents(buffer, |ptr, len, b| {
            if !matches!(
                b.format,
                Format::Argb8888 | Format::Xrgb8888 | Format::Abgr8888 | Format::Xbgr8888
            ) {
                return None;
            }
            let end = b.height.checked_mul(b.stride)?.checked_add(b.offset)?;
            Some(
                (1..=16384).contains(&b.width)
                    && (1..=16384).contains(&b.height)
                    && b.offset >= 0
                    && b.stride >= 4 * b.width
                    && b.stride % 4 == 0
                    && end as usize <= len
                    && ptr
                        .wrapping_add(b.offset as usize)
                        .cast::<u32>()
                        .is_aligned(),
            )
        })
        .ok()
        .flatten()
            == Some(true);
    });
    if !supported || count == 0 {
        return None;
    }
    let mut renderer = PixmanRenderer::new().ok()?;
    let scale = Scale::from(scale);
    let geo = window.geometry().loc;
    let loc = Point::from((-geo.x, -geo.y)).to_physical_precise_round(scale);
    let elements: Vec<WaylandSurfaceRenderElement<PixmanRenderer>> =
        window.render_elements(&mut renderer, loc, scale, 1.);
    if elements.len() != count {
        return None;
    }
    // Pixman rounds source rectangles outwards. Keep fractional viewport
    // crops on GLES so scaling does not pull in neighbouring pixels.
    for element in &elements {
        let src = element.src();
        if src != src.to_i32_up::<i32>().to_f64() {
            return None;
        }
    }
    let bounds = super::scene_bounds(&elements, scale)?;
    let (w, h) = (bounds.size.w, bounds.size.h);
    if !(1..=16384).contains(&w) || !(1..=16384).contains(&h) {
        return None;
    }
    let mut capture = RenderedCapture::from_scene(bounds, scale, size);
    let (width, height) = (capture.width, capture.height);
    let output = (width as i32, height as i32).into();
    let relocated = super::capture_elements(&elements, scale, bounds, output);
    let mut image = pixman::Image::new(
        pixman::FormatCode::A8R8G8B8,
        width as usize,
        height as usize,
        true,
    )
    .ok()?;
    {
        let mut target = renderer.bind(&mut image).ok()?;
        let mut tracker = OutputDamageTracker::new(output, scale, Transform::Normal);
        tracker
            .render_output(
                &mut renderer,
                &mut target,
                0,
                &relocated,
                Color32F::TRANSPARENT,
            )
            .ok()?;
    }
    let mut out = Pixmap::new(width, height)?;
    let area = pixels::Rect::full(width, height);
    pixels::blit_image(image, out.as_mut(), area, &[area]).ok()?;
    for p in out.data_mut().as_chunks_mut::<4>().0 {
        p.swap(0, 2);
    }
    capture.rgba = out.take();
    Some(capture)
}

fn read(surface: &WlSurface, scale: f64, size: CaptureSize) -> Option<(Pixmap, (u32, u32))> {
    with_renderer_surface_state(surface, |state| {
        let view = state.view()?;
        if state.buffer_transform() != Transform::Normal
            || f64::from(state.buffer_scale()) != scale
            || view.offset != Point::default()
            || view.dst != state.buffer_size()?
            || view.src != Rectangle::from_size(view.dst.to_f64())
        {
            return None;
        }
        with_buffer_contents(state.buffer()?, |pool, len, data| {
            let width = u32::try_from(data.width).ok()?;
            let height = u32::try_from(data.height).ok()?;
            if f64::from(width) != f64::from(view.dst.w) * scale
                || f64::from(height) != f64::from(view.dst.h) * scale
            {
                return None;
            }
            let dest = size.dimensions(width, height);
            // SAFETY: the pool mapping is valid for this callback only.
            let image = unsafe { copy_rgba(pool, len, data, dest) }?;
            Some((image, (width, height)))
        })
        .ok()?
    })?
}

// The caller must keep the entire shm pool mapped for the duration of this call.
unsafe fn copy_rgba(
    pool: *const u8,
    len: usize,
    data: BufferData,
    dest: (u32, u32),
) -> Option<Pixmap> {
    let (bgr, opaque) = match data.format {
        Format::Argb8888 => (true, false),
        Format::Xrgb8888 => (true, true),
        Format::Abgr8888 => (false, false),
        Format::Xbgr8888 => (false, true),
        _ => return None,
    };
    let offset = usize::try_from(data.offset).ok()?;
    let stride = usize::try_from(data.stride).ok()?;
    let row = usize::try_from(data.width).ok()?.checked_mul(4)?;
    let height = usize::try_from(data.height).ok()?;
    if row == 0
        || stride < row
        || height == 0
        || offset
            .checked_add((height - 1).checked_mul(stride)?)?
            .checked_add(row)?
            > len
    {
        return None;
    }
    if cfg!(target_endian = "big") || data.width > 16384 || height > 16384 {
        return None;
    }
    let width = row / 4;
    let alpha = if opaque { 0xff00_0000 } else { 0 };
    let convert = |value: u32| {
        let value = value | alpha;
        if bgr {
            value & 0xff00_ff00 | value.rotate_left(16) & 0x00ff_00ff
        } else {
            value
        }
    };
    // Unaligned buffers can still be copied and then scaled outside
    // the callback. A direct Pixman view requires whole aligned rows.
    let start = unsafe { pool.add(offset).cast::<u32>() };
    if (width as u32, height as u32) != dest
        && start.is_aligned()
        && stride.is_multiple_of(4)
        && height
            .checked_mul(stride)
            .is_some_and(|bytes| bytes <= i32::MAX as usize && bytes <= len - offset)
    {
        // SAFETY: Pixman reads the validated, aligned rows synchronously.
        // Never create a Rust reference to a client buffer, clear it or
        // use it as a destination. The source cannot outlive this call.
        let src = unsafe {
            pixman::Image::from_raw_mut(
                pixman::FormatCode::A8R8G8B8,
                width,
                height,
                start.cast_mut(),
                stride,
                false,
            )
            .ok()?
        };
        let mut out = Pixmap::new(dest.0, dest.1)?;
        let area = pixels::Rect::full(dest.0, dest.1);
        pixels::blit_image(src, out.as_mut(), area, &[area]).ok()?;
        // Do the channel exchange on the smaller image.
        if opaque || bgr {
            for word in bytemuck::try_cast_slice_mut::<_, u32>(out.data_mut()).ok()? {
                *word = convert(*word);
            }
        }
        return Some(out);
    }
    let mut pixels = Vec::with_capacity(width * height);
    for y in 0..height {
        // SAFETY: the last byte of each row was checked against the pool
        // length above. Read words without forming references to the
        // client's mutable mapping. Neither offset nor stride needs alignment.
        let src = unsafe { pool.add(offset + y * stride).cast::<u32>() };
        pixels.extend(
            (0..width).map(|x| convert(unsafe { src.add(x).read_unaligned() }).to_le_bytes()),
        );
    }
    Pixmap::from_vec(
        pixels.into_flattened(),
        IntSize::from_wh(width as u32, height as u32)?,
    )
}

#[cfg(all(test, target_endian = "little"))]
mod tests {
    use super::*;

    const DATA: BufferData = BufferData {
        width: 1,
        height: 2,
        stride: 8,
        offset: 1,
        format: Format::Argb8888,
    };
    const POOL: [u8; 13] = [99, 1, 2, 3, 4, 0, 0, 0, 0, 10, 20, 30, 40];

    fn copy(data: BufferData) -> Option<Vec<u8>> {
        // SAFETY: the entire pool lives for this call.
        unsafe {
            copy_rgba(
                POOL.as_ptr(),
                POOL.len(),
                data,
                (data.width as u32, data.height as u32),
            )
        }
        .map(Pixmap::take)
    }

    #[test]
    fn copy_observes_offset_stride_channel_order_and_alpha() {
        for (format, want) in [
            (Format::Argb8888, [3, 2, 1, 4, 30, 20, 10, 40]),
            (Format::Xrgb8888, [3, 2, 1, 255, 30, 20, 10, 255]),
            (Format::Abgr8888, [1, 2, 3, 4, 10, 20, 30, 40]),
            (Format::Xbgr8888, [1, 2, 3, 255, 10, 20, 30, 255]),
        ] {
            assert_eq!(copy(BufferData { format, ..DATA }).unwrap(), want);
        }
    }

    #[test]
    fn scaling_from_a_padded_mapping_matches_scaling_a_copy() {
        let (w, h) = (701usize, 432usize);
        let mut pool = vec![0u32; (w + 5) * h + 9];
        for (i, p) in pool.iter_mut().enumerate() {
            *p = (i as u32).wrapping_mul(12345);
        }
        for format in [
            Format::Argb8888,
            Format::Abgr8888,
            Format::Xrgb8888,
            Format::Xbgr8888,
        ] {
            let data = BufferData {
                width: w as i32,
                height: h as i32,
                stride: ((w + 5) * 4) as i32,
                offset: 28,
                format,
            };
            let read = |size| {
                unsafe { copy_rgba(pool.as_ptr().cast(), pool.len() * 4, data, size) }.unwrap()
            };
            let mut raw = read((w as u32, h as u32));
            for size in [(500, 308), (327, 202)] {
                let direct = read(size);
                let mut expected = Pixmap::new(size.0, size.1).unwrap();
                pixels::resize(raw.as_mut(), expected.as_mut()).unwrap();
                assert_eq!(
                    direct
                        .data()
                        .iter()
                        .zip(expected.data())
                        .position(|(a, b)| a != b),
                    None,
                    "{format:?}"
                );
            }
        }
    }

    #[test]
    fn invalid_or_unsupported_layouts_fall_back() {
        for data in [
            BufferData { offset: -1, ..DATA },
            BufferData { offset: 2, ..DATA },
            BufferData {
                height: i32::MAX,
                ..DATA
            },
            BufferData { stride: 3, ..DATA },
            BufferData { width: 0, ..DATA },
            BufferData {
                format: Format::Rgb565,
                ..DATA
            },
        ] {
            assert!(copy(data).is_none());
        }
    }
}
