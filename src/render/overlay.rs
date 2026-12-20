use super::pixels::Rect;
use ab_glyph::{point, Font, FontVec};
use std::path::PathBuf;

use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::element::memory::MemoryRenderBuffer;
use smithay::utils::Transform;

pub(super) const DETACH_MARGIN: f64 = 17.0;
const DETACH_AREA: f64 = DETACH_MARGIN + 10.;
const WINDOW_BADGE: [u8; 3] = [21, 37, 51];

fn pill_width(id: u64) -> f64 {
    68.0 + 7.0 * f64::from(id.max(1).ilog10())
}

pub fn attach_pill_logical_size(id: u64, ui_scale: f64) -> (f64, f64) {
    let s = ui_scale.clamp(1.0, 1.75);
    ((pill_width(id) * s).round(), (30.0 * s).round())
}

pub fn detach_start(id: u64, ui_scale: f64) -> f64 {
    let width = attach_pill_logical_size(id, ui_scale).0;
    width - DETACH_AREA * width / pill_width(id)
}

/// Signed distance to a closed 2D polygon (negative inside, positive outside).
fn sd_polygon(px: f32, py: f32, verts: &[(f32, f32)]) -> f32 {
    let n = verts.len();
    let mut min_d2 = f32::INFINITY;
    let mut sign = 1.0f32;
    let mut j = n - 1;
    for i in 0..n {
        let (ax, ay) = verts[j];
        let (bx, by) = verts[i];
        let ex = bx - ax;
        let ey = by - ay;
        let wx = px - ax;
        let wy = py - ay;
        let denom = (ex * ex + ey * ey).max(1e-6);
        let t = ((wx * ex + wy * ey) / denom).clamp(0.0, 1.0);
        let dx = wx - ex * t;
        let dy = wy - ey * t;
        let d2 = dx * dx + dy * dy;
        if d2 < min_d2 {
            min_d2 = d2;
        }
        let cond1 = py >= ay;
        let cond2 = py < by;
        let cond3 = ex * wy > ey * wx;
        if (cond1 && cond2 && cond3) || (!cond1 && !cond2 && !cond3) {
            sign = -sign;
        }
        j = i;
    }
    sign * min_d2.sqrt()
}

fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Accumulate layers in straight RGBA and premultiply once on output.
#[derive(Default)]
struct Layers {
    rgb: [f32; 3],
    alpha: f32,
}

impl Layers {
    fn over(&mut self, r: f32, g: f32, b: f32, alpha: f32) {
        let a = alpha.clamp(0., 1.);
        if a <= 1e-4 {
            return;
        }
        let total = a + self.alpha * (1. - a);
        for (dst, src) in self.rgb.iter_mut().zip([r, g, b]) {
            *dst = (src * a + *dst * self.alpha * (1. - a)) / total;
        }
        self.alpha = total;
    }

    fn pixel(self) -> [u8; 4] {
        let [r, g, b] = self.rgb;
        [r, g, b, 255.].map(|v| (v * self.alpha.clamp(0., 1.)).round() as u8)
    }
}

fn blend_pixel(dst: &mut [u8], src: &[u8], opacity: f32) {
    let inv = 1. - opacity * src[3] as f32 / 255.;
    for (d, s) in dst.iter_mut().zip(src) {
        *d = (*d as f32 * inv + *s as f32 * opacity).round() as u8;
    }
}

/// Builds a crisp 72x72 (@2x => 36x36 logical) premultiplied ABGR8888 (RGBA byte order)
/// minimalist dart cursor with an antialiased outline.
/// The logical pointer tip (hotspot) is at `(10.0, 10.0)`.
fn build_ai_cursor_rgba(id: u64, active: bool, clicking: bool) -> Vec<u8> {
    cursor_rgba(id, None, active, clicking)
}

// Assign by seat number so colors survive window changes and reconnects.
const SEAT_COLORS: [u32; 32] = [
    0xffcf38, 0x3995ff, 0xb179ff, 0x36d68a, 0xff5964, 0x24d4e5, 0xff9635, 0xfa72c9,
    0x9aca38, 0x727dff, 0x00b59a, 0xf06e37, 0xc76cdb, 0x62c3ff, 0xf7a4aa, 0xacda7a,
    0xcf9d30, 0x386fd5, 0x9d49cf, 0x1aa651, 0xd83955, 0x009dbb, 0xe8750c, 0xde389c,
    0xe2ed59, 0xa2acff, 0x71efd7, 0xffba93, 0xe3aaff, 0x9fe5ff, 0xff89a4, 0x77ed70,
];

pub(crate) fn cursor_rgba(id: u64, seat: Option<u64>, active: bool, clicking: bool) -> Vec<u8> {
    let [r, g, b] = match seat {
        Some(n @ 0..32) => {
            let [_, r, g, b] = SEAT_COLORS[n as usize].to_be_bytes();
            [r, g, b]
        }
        _ => window_palette(id).accent,
    }.map(f32::from);
    let rim = |channel: f32| 255. - (255. - channel) * if clicking { 0.65 } else { 0.22 };
    const W: usize = 72;
    const H: usize = 72;
    const SCALE: f32 = 2.0;
    const TIP_X: f32 = 10.0;
    const TIP_Y: f32 = 10.0;
    const CORNER_R: f32 = 1.85;

    // Sleek minimalist swept dart polygon (inset by CORNER_R so rounded tip lands at TIP_X, TIP_Y).
    let poly: [(f32, f32); 4] = [
        (TIP_X + 1.5, TIP_Y + 1.5),
        (TIP_X + 4.8, TIP_Y + 13.8),
        (TIP_X + 7.7, TIP_Y + 9.4),
        (TIP_X + 13.6, TIP_Y + 6.9),
    ];

    let mut data = vec![0u8; W * H * 4];

    for y in 0..H {
        for x in 0..W {
            let lx = (x as f32 + 0.5) / SCALE;
            let ly = (y as f32 + 0.5) / SCALE;

            // Rounded dart SDF (negative inside, 0 on smooth rounded perimeter, positive outside).
            let d = sd_polygon(lx, ly, &poly) - CORNER_R;

            let mut layers = Layers::default();

            // The click ring is transient. Keep the pointer silhouette sharp.
            if clicking {
                let tip_dist = ((lx - TIP_X).powi(2) + (ly - TIP_Y).powi(2)).sqrt();
                let ring = (-(tip_dist - 6.8).powi(2) / (2.0 * 1.15 * 1.15)).exp();
                layers.over(r, g, b, ring * 0.85);
            }

            // Antialiased rim and fill.
            let body_cov = 1.0 - smoothstep(-0.35, 0.35, d);
            if body_cov > 1e-4 {
                let rim_t = smoothstep(-1.15, -0.35, d);
                let sheen = (1.0 - ((lx - TIP_X + ly - TIP_Y) / 18.0).clamp(0.0, 1.0)) * 0.25;
                let (base_r, base_g, base_b, rim_r, rim_g, rim_b) = if seat.is_some() {
                    (r, g, b, 25., 30., 42.)
                } else if active || clicking {
                    (
                        12.0 + 38.0 * sheen,
                        17.0 + 52.0 * sheen,
                        30.0 + 75.0 * sheen,
                        rim(r), rim(g), rim(b),
                    )
                } else {
                    (
                        38.0 + 20.0 * sheen,
                        44.0 + 22.0 * sheen,
                        56.0 + 24.0 * sheen,
                        176.0,
                        186.0,
                        204.0,
                    )
                };

                let cr = base_r * (1.0 - rim_t) + rim_r * rim_t;
                let cg = base_g * (1.0 - rim_t) + rim_g * rim_t;
                let cb = base_b * (1.0 - rim_t) + rim_b * rim_t;
                layers.over(cr, cg, cb, body_cov);
            }

            let idx = (y * W + x) * 4;
            data[idx..idx + 4].copy_from_slice(&layers.pixel());
        }
    }

    data
}

fn sd_rounded_box(px: f32, py: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = px.abs() - hx + r;
    let qy = py.abs() - hy + r;
    let ox = qx.max(0.0);
    let oy = qy.max(0.0);
    (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - r
}

// Keep the font file and rasterize only glyphs that appear on screen.
// The UI uses pixels per em, while ab_glyph scales by ascent minus descent.
struct UiFont {
    face: FontVec,
    units: f32,
}

impl UiFont {
    fn load() -> Option<Self> {
        let fonts = [
            "sans-serif:weight=medium",
            "sans-serif:weight=regular",
            "sans-serif",
        ]
        .into_iter()
        .filter_map(|pattern| {
            let output = std::process::Command::new("fc-match")
                .args(["-f", "%{file}", pattern])
                .output()
                .ok()?;
            output
                .status
                .success()
                .then(|| PathBuf::from(String::from_utf8_lossy(&output.stdout).trim()))
        })
        .chain(
            [
                "/usr/share/fonts/noto/NotoSans-Medium.ttf",
                "/usr/share/fonts/noto/NotoSans-Regular.ttf",
                "/usr/share/fonts/TTF/DejaVuSans.ttf",
                "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
                "/usr/share/fonts/cantarell/Cantarell-Regular.otf",
            ]
            .map(PathBuf::from),
        )
        .chain(std::env::var_os("WAYROOM_FALLBACK_FONT").map(PathBuf::from));
        for path in fonts {
            let Some(face) = std::fs::read(&path)
                .ok()
                .and_then(|b| FontVec::try_from_vec(b).ok())
            else {
                continue;
            };
            let Some(units) = face.units_per_em() else {
                continue;
            };
            if units > 0. && face.height_unscaled() > 0. {
                return Some(Self { face, units });
            }
        }
        None
    }

    fn advance(&self, c: char, px: f32) -> f32 {
        self.face.h_advance_unscaled(self.face.glyph_id(c)) * (px / self.units)
    }
}

fn ui_font() -> Option<&'static UiFont> {
    static FONT: std::sync::OnceLock<Option<UiFont>> = std::sync::OnceLock::new();
    FONT.get_or_init(UiFont::load).as_ref()
}

/// Draws smooth anti-aliased TrueType text centered horizontally inside a premultiplied RGBA8888 buffer.
fn draw_smooth_text_rgba(
    data: &mut [u8],
    buf_w: usize,
    buf_h: usize,
    text: &str,
    px_size: f32,
    center_x: f32,
    baseline_y: f32,
    color: (f32, f32, f32, f32),
) -> bool {
    let Some(font) = ui_font() else {
        return false;
    };
    let total_w: f32 = text.chars().map(|c| font.advance(c, px_size)).sum();
    let mut pen_x = center_x - total_w * 0.5;
    let scale = px_size * font.face.height_unscaled() / font.units;
    let (cr, cg, cb, ca_mul) = color;
    for c in text.chars() {
        let origin = point(pen_x.round(), baseline_y.round());
        pen_x += font.advance(c, px_size);
        let glyph = font.face.glyph_id(c).with_scale_and_position(scale, origin);
        let Some(glyph) = font.face.outline_glyph(glyph) else {
            continue;
        };
        let corner = glyph.px_bounds().min;
        glyph.draw(|x, y, coverage| {
            let x = corner.x as i32 + x as i32;
            let y = corner.y as i32 + y as i32;
            if x < 0 || y < 0 || x >= buf_w as i32 || y >= buf_h as i32 {
                return;
            }
            let alpha = coverage.min(1.) * ca_mul;
            let i = (y as usize * buf_w + x as usize) * 4;
            for (dst, src) in data[i..i + 4].iter_mut().zip([cr, cg, cb, 255.]) {
                *dst = (src * alpha + f32::from(*dst) * (1. - alpha)).round() as u8;
            }
        });
    }
    true
}

const ICON_DETACH_SVG: &[u8] = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/assets/icons/detach.svg"));

/// Rasterizes an embedded SVG at exact pixel size `(icon_px x icon_px)` and alpha-blends it
/// centered at `(center_x, center_y)` inside a premultiplied RGBA8888 buffer with optional opacity.
fn blit_svg_icon_rgba(
    data: &mut [u8],
    buf_w: usize,
    buf_h: usize,
    svg_bytes: &[u8],
    icon_px: u32,
    center_x: f32,
    center_y: f32,
    opacity: f32,
) {
    if icon_px == 0 {
        return;
    }
    let opt = resvg::usvg::Options::default();
    let Ok(tree) = resvg::usvg::Tree::from_data(svg_bytes, &opt, &resvg::usvg::Resolvers::default()) else {
        return;
    };
    let Some(mut pixmap) = resvg::tiny_skia::Pixmap::new(icon_px, icon_px) else {
        return;
    };
    let size = tree.size();
    let sx = icon_px as f32 / size.width().max(1.0);
    let sy = icon_px as f32 / size.height().max(1.0);
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::from_scale(sx, sy),
        &mut pixmap.as_mut(),
    );
    let src = pixmap.data();
    let x0 = (center_x - icon_px as f32 * 0.5).round() as i32;
    let y0 = (center_y - icon_px as f32 * 0.5).round() as i32;
    let op = opacity.clamp(0.0, 1.0);

    for sy in 0..icon_px as usize {
        let dy = y0 + sy as i32;
        if dy < 0 || dy >= buf_h as i32 {
            continue;
        }
        for sx in 0..icon_px as usize {
            let dx = x0 + sx as i32;
            if dx < 0 || dx >= buf_w as i32 {
                continue;
            }
            let sidx = (sy * icon_px as usize + sx) * 4;
            let sa = (src[sidx + 3] as f32 / 255.0) * op;
            if sa <= 1e-4 {
                continue;
            }
            // resvg tiny-skia Pixmap is premultiplied RGBA8888
            let sr = src[sidx] as f32 * op;
            let sg = src[sidx + 1] as f32 * op;
            let sb = src[sidx + 2] as f32 * op;

            let didx = (dy as usize * buf_w + dx as usize) * 4;
            let inv = 1.0 - sa;
            let da = data[didx + 3] as f32 / 255.0;
            data[didx] = (sr + data[didx] as f32 * inv).round().clamp(0.0, 255.0) as u8;
            data[didx + 1] = (sg + data[didx + 1] as f32 * inv).round().clamp(0.0, 255.0) as u8;
            data[didx + 2] = (sb + data[didx + 2] as f32 * inv).round().clamp(0.0, 255.0) as u8;
            data[didx + 3] = ((sa + da * inv) * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }
}

#[derive(Clone, Copy)]
enum Pill {
    Window,
    Action,
}

// Shared by the attached control and the recording caption.
#[derive(Clone, Copy, PartialEq)]
struct PillStyle {
    accent: [u8; 3],
    glow: [u8; 3],
    rim: [u8; 3],
    bright: bool,
}

const CYAN: PillStyle = PillStyle {
    accent: [56, 224, 255], glow: [56, 189, 248], rim: [96, 210, 255], bright: true,
};
const VIOLET: PillStyle = PillStyle {
    accent: [167, 139, 250], glow: [139, 92, 246], rim: [210, 200, 255], bright: false,
};

const fn window_style(accent: [u8; 3]) -> PillStyle {
    PillStyle { accent, glow: accent, rim: accent, bright: true }
}

const WINDOW_STYLES: [PillStyle; 8] = [
    CYAN, VIOLET,
    window_style([255, 183, 77]),  // amber
    window_style([66, 227, 157]),  // mint
    window_style([255, 120, 166]), // pink
    window_style([111, 159, 255]), // blue
    window_style([202, 231, 95]),  // lime
    window_style([255, 120, 94]),  // coral
];

fn window_palette(id: u64) -> PillStyle {
    WINDOW_STYLES[(id.saturating_sub(1) % WINDOW_STYLES.len() as u64) as usize]
}

fn pill_pixel(px: f32, py: f32, s: f32, half_w: f32, kind: Pill, style: PillStyle) -> [u8; 4] {
    let active = style.bright;
    let half_h = 10.0;
    let radius = half_h;
    let d_pill = sd_rounded_box(px, py, half_w, half_h, radius) * s;

    let mut layers = Layers::default();

    // 1. Soft diffused outer glow + subtle drop shadow for depth
    if d_pill > -0.5 {
        let gd = d_pill.max(0.0);
        let shadow_d = sd_rounded_box(px, py - 1.2, half_w, half_h, radius).max(0.0) * s;
        let shadow_a = 0.28 * (-((shadow_d / (3.2 * s)).powi(2))).exp();
        layers.over(4.0, 6.0, 14.0, shadow_a);

        let [gr, gg, gb] = style.glow.map(f32::from);
        let (strength, sigma) = if active { (0.48, 3.9 * s) } else { (0.30, 3.5 * s) };
        let glow_a = strength * (-((gd / sigma).powi(2))).exp();
        layers.over(gr, gg, gb, glow_a);
    }

    // 2. Sleek smoked-glass capsule with subtle top specular sheen + hairline border
    let pill_cov = 1.0 - smoothstep(-0.35, 0.35, d_pill);
    if pill_cov > 1e-4 {
        let top_sheen = ((1.0 - ((py + half_h) / (half_h * 1.15)).clamp(0.0, 1.0)).powi(2)) * 0.08;
        let (bg_r, bg_g, bg_b, bg_a) = if active {
            (14.0, 20.0, 34.0, 0.89)
        } else {
            (17.0, 20.0, 30.0, 0.86)
        };
        layers.over(
            bg_r + 255.0 * top_sheen,
            bg_g + 255.0 * top_sheen,
            bg_b + 255.0 * top_sheen,
            pill_cov * bg_a,
        );

        // Delicate 0.75px hairline rim
        let rim_t = smoothstep(-0.9 * s, -0.15, d_pill) * pill_cov;
        if rim_t > 1e-4 {
            let [rim_r, rim_g, rim_b] = style.rim.map(f32::from);
            let rim_a = if active { 0.55 } else { 0.22 };
            layers.over(rim_r, rim_g, rim_b, rim_t * rim_a);
        }

        if matches!(kind, Pill::Window) {
            let dot_d = (((px + half_w - 9.5).powi(2) + py.powi(2)).sqrt()) * s;
            let dot_glow =
                (-((dot_d / (3.4 * s)).powi(2))).exp() * if active { 0.55 } else { 0.28 };
            let [dr, dg, db] = style.accent.map(f32::from);
            layers.over(dr, dg, db, dot_glow);
            let dot_cov = 1.0 - smoothstep(1.9 * s, 2.45 * s, dot_d);
            layers.over(dr, dg, db, dot_cov);
        }
    }

    layers.pixel()
}

fn build_attach_pill_rgba(id: u64, detach_hovered: bool, ui_scale: f64) -> (Vec<u8>, i32, i32) {
    let (log_w, log_h) = attach_pill_logical_size(id, ui_scale);
    let w = (log_w as usize) * 2;
    let h = (log_h as usize) * 2;
    let width = pill_width(id) as f32;
    let s = w as f32 / width;
    let mid = h as f32 * 0.5;
    // Keep the number centered in the draggable area as the ID gains digits.
    let number_x = (6. + width - DETACH_AREA as f32) * 0.5;
    let button_x = width - DETACH_MARGIN as f32;
    let [r, g, b] = window_palette(id).accent.map(f32::from);
    let [nr, ng, nb] = WINDOW_BADGE.map(f32::from);
    let mut data = vec![0u8; w * h * 4];
    for (i, pixel) in data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let x = ((i % w) as f32 + 0.5) / s;
        let y = ((i / w) as f32 + 0.5 - mid) / s;
        let coverage = |cx, hw, hh, radius| 0.5 - sd_rounded_box(x - cx, y, hw, hh, radius) * s;
        let mut layers = Layers::default();
        layers.over(r, g, b, coverage(width / 2., width / 2. - 6., 11., 6.));
        layers.over(nr, ng, nb, coverage(number_x, number_x - 10., 8., 3.));
        if detach_hovered {
            layers.over(255., 255., 255., 0.45 * coverage(button_x, 8., 8., 3.).clamp(0., 1.));
        }
        *pixel = layers.pixel();
    }
    draw_smooth_text_rgba(
        &mut data, w, h, &id.to_string(), 11.5 * s,
        number_x * s, mid + 4. * s, (250., 250., 255., 1.),
    );
    blit_svg_icon_rgba(
        &mut data, w, h, ICON_DETACH_SVG, (13. * s).round() as u32, button_x * s, mid, 1.,
    );

    (data, w as i32, h as i32)
}

pub(super) fn build_attach_pill_buffer(id: u64, detach_hovered: bool, ui_scale: f64) -> MemoryRenderBuffer {
    let (data, w, h) = build_attach_pill_rgba(id, detach_hovered, ui_scale);
    MemoryRenderBuffer::from_slice(
        &data,
        Fourcc::Abgr8888,
        (w, h),
        2,
        Transform::Normal,
        None,
    )
}

/// Builds a smooth, glassmorphic @2x popover tooltip ("Detach") with a subtle upward pointer
/// caret, diffused drop shadow, hairline border, and real TrueType anti-aliased typography.
pub(super) fn build_detach_tooltip_buffer(ui_scale: f64) -> MemoryRenderBuffer {
    let s = ui_scale.clamp(1.0, 1.75) as f32;
    let log_w = (58.0 * s).round() as usize;
    let log_h = (26.0 * s).round() as usize;
    let w = log_w * 2;
    let h = log_h * 2;
    let mut data = vec![0u8; w * h * 4];

    let cx = log_w as f32 * 0.5;
    // Leave 3.5px top for the pointer caret, 5.5px bottom for soft drop shadow.
    let box_cy = (log_h as f32) * 0.5 + 0.8 * s;
    let hw = (log_w as f32 * 0.5) - 6.0 * s;
    let hh = 7.8 * s;
    let radius = 5.5 * s;
    let caret_tip_y = box_cy - hh - 3.0 * s;

    for y in 0..h {
        for x in 0..w {
            let lx = (x as f32 + 0.5) * 0.5;
            let ly = (y as f32 + 0.5) * 0.5;

            let d_box = sd_rounded_box(lx - cx, ly - box_cy, hw, hh, radius);
            // Smooth rotated diamond SDF for the tiny upward pointer caret
            let kx = (lx - cx).abs();
            let ky = (ly - (caret_tip_y + 3.4 * s)).abs();
            let d_caret = (kx + ky) * std::f32::consts::FRAC_1_SQRT_2 - 2.6 * s;
            // Smooth union of card + caret so the join is silky
            let k = 1.4 * s;
            let h_mix = (0.5 + 0.5 * (d_caret - d_box) / k).clamp(0.0, 1.0);
            let d = d_caret * (1.0 - h_mix) + d_box * h_mix - k * h_mix * (1.0 - h_mix);

            let mut layers = Layers::default();

            // Soft diffused drop shadow underneath
            let d_sh = sd_rounded_box(lx - cx, ly - (box_cy + 1.8 * s), hw, hh, radius).max(0.0);
            let sh_a = 0.36 * (-((d_sh / (3.8 * s)).powi(2))).exp();
            layers.over(4.0, 6.0, 14.0, sh_a);

            // Smoked dark glass body + subtle top sheen + hairline border
            let cov = 1.0 - smoothstep(-0.35, 0.35, d);
            if cov > 1e-4 {
                let sheen = ((1.0 - ((ly - (box_cy - hh)) / (hh * 1.4)).clamp(0.0, 1.0)).powi(2)) * 0.06;
                layers.over(
                    18.0 + 255.0 * sheen,
                    22.0 + 255.0 * sheen,
                    33.0 + 255.0 * sheen,
                    cov * 0.92,
                );
                let rim = smoothstep(-0.85 * s, -0.15, d) * cov;
                layers.over(255.0, 255.0, 255.0, rim * 0.16);
            }

            let idx = (y * w + x) * 4;
            data[idx..idx + 4].copy_from_slice(&layers.pixel());
        }
    }

    // Crisp anti-aliased TrueType "Detach" centered in the @2x card
    let font_px = 9.2 * s * 2.0; // 9.2pt logical rendered at @2x Retina
    let baseline_y = (box_cy * 2.0) + font_px * 0.34;
    let _ = draw_smooth_text_rgba(
        &mut data,
        w,
        h,
        "Detach",
        font_px,
        w as f32 * 0.5,
        baseline_y,
        (244.0, 247.0, 255.0, 0.96),
    );

    MemoryRenderBuffer::from_slice(
        &data,
        Fourcc::Abgr8888,
        (w as i32, h as i32),
        2,
        Transform::Normal,
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_badge_flips_vertically_and_clamps_at_horizontal_edges() {
        let size = (120, 30);
        let bounds = (500, 300);
        for (y, top) in [(100, 110), (260, 270), (261, 231), (299, 269)] {
            assert_eq!(badge_position((250, y), size, bounds), (190, top));
        }
        for x in 0..500 {
            let (left, top) = badge_position((x, 100), size, bounds);
            assert_eq!(top, 110);
            assert_eq!(left + 60, x.clamp(60, 440) as usize);
        }
    }

    #[test]
    fn window_palette_cycles_after_eight_distinct_windows() {
        let colors: std::collections::HashSet<_> = (1..=8).map(|id| window_palette(id).accent).collect();
        assert_eq!(colors.len(), 8);
        assert_eq!(window_palette(1).accent, CYAN.accent);
        assert_eq!(window_palette(2).accent, VIOLET.accent);
        assert_eq!(window_palette(9).accent, CYAN.accent);
    }

    #[test]
    fn action_icons_use_the_window_accent() {
        let Some(font) = ui_font() else { return };
        for accent in [CYAN.accent, VIOLET.accent] {
            let mut pixels = vec![0; 480 * 128 * 4];
            draw_action(&mut pixels, (480, 128), "Left click", 4., ActionAnchor::Center(240.), font, accent);
            assert!(pixels.as_chunks::<4>().0.iter().any(|p| p[..3] == accent && p[3] == 255));
        }
    }

    #[test]
    fn recording_actions_keep_the_window_caption_fixed() {
        let win: crate::protocol::WindowInfo = serde_json::from_value(serde_json::json!({
            "id": 1, "title": "Documents", "app_id": "Files", "width": 920, "height": 610,
            "attached": false, "focused": true, "popup_count": 0
        })).unwrap();
        let idle = recording_header(1020, &win, None);
        if idle.is_empty() {
            assert!(ui_font().is_none());
            return;
        }
        let mut icons = std::collections::HashSet::new();
        for action in ["Left click", "Right click", "Middle click", "Typing", "Scroll", "Drag", "Ctrl + C"] {
            let frame = recording_header(1020, &win, Some(action));
            assert_eq!(frame.len(), idle.len());
            for (a, b) in frame.as_chunks::<4080>().0.iter().zip(idle.as_chunks::<4080>().0.iter()) {
                assert_eq!(&a[..770 * 4], &b[..770 * 4]);
            }
            let icon: Vec<_> = frame.as_chunks::<4080>().0.iter()
                .flat_map(|row| row[810 * 4..838 * 4].iter().copied()).collect();
            icons.insert(icon);
        }
        assert_eq!(icons.len(), 6);
    }

    fn alpha_sum(image: &[u8]) -> u64 {
        image.as_chunks::<4>().0.iter().map(|p| u64::from(p[3])).sum()
    }

    #[test]
    fn cursor_colors_follow_seats_across_windows() {
        let colors: std::collections::HashSet<_> = SEAT_COLORS.into_iter().collect();
        assert_eq!(colors.len(), SEAT_COLORS.len());
        assert_eq!(cursor_rgba(1, Some(1), false, false), cursor_rgba(2, Some(1), false, false));
    }

    #[test]
    fn ai_cursor_bitmap_renders_visible_pixels_and_click_ring() {
        let parked = build_ai_cursor_rgba(1, false, false);
        let idle = build_ai_cursor_rgba(1, true, false);
        let click = build_ai_cursor_rgba(1, true, true);
        assert_ne!(click, build_ai_cursor_rgba(2, true, true));
        assert_eq!(click, build_ai_cursor_rgba(9, true, true));
        assert_eq!(idle.len(), 72 * 72 * 4);
        let pixels = idle.as_chunks::<4>().0;
        assert!(pixels.iter().filter(|p| p[3] > 200).count() > 200, "solid cursor");
        assert_ne!(idle, parked);
        assert!(pixels.iter().enumerate().all(|(i, p)| {
            ((18..=52).contains(&(i % 72)) && (18..=52).contains(&(i / 72))) || p[3] == 0
        }), "no halo outside the dart");
        assert!(alpha_sum(&click) > alpha_sum(&idle));
    }

    #[test]
    fn attach_pill_matches_window_and_only_highlights_detach_on_hover() {
        for (id, scale) in [(1, 1.), (2, 1.75), (123, 1.35)] {
            let (idle, w, h) = build_attach_pill_rgba(id, false, scale);
            let (hover, _, _) = build_attach_pill_rgba(id, true, scale);
            assert_eq!(attach_pill_logical_size(id, scale), ((w / 2) as f64, (h / 2) as f64));
            let pixels = idle.as_chunks::<4>().0;
            assert!(pixels.iter().any(|p| p[..3] == window_palette(id).accent));
            assert!(pixels.iter().any(|p| p[..3] == WINDOW_BADGE));
            let split = (2. * detach_start(id, scale)) as usize;
            assert_ne!(idle, hover);
            for (i, (a, b)) in pixels.iter().zip(hover.as_chunks::<4>().0).enumerate() {
                let x = i % w as usize;
                assert!(x >= split || a == b);
                assert!(x >= (10. * scale) as usize || a[3] == 0, "no halo");
            }
        }
    }
}

pub(crate) fn tile_title(
    frame: &mut resvg::tiny_skia::Pixmap,
    area: Rect,
    head: f32,
    win: &crate::protocol::WindowInfo,
) {
    use resvg::tiny_skia::{FillRule, Paint, PathBuilder, Transform};
    let Some(font) = ui_font() else { return };
    let (w, h) = (area.w as f32, area.h as f32);
    if head < 15. || h - head < 16. || w < 60. { return; }
    let size = (head * 0.51).min(18.);
    let measure = |s: &str| s.chars().map(|c| font.advance(c, size)).sum::<f32>();
    let title = if win.title.trim().is_empty() { &win.app_id } else { &win.title };
    let mut caption = String::new();
    let mut width = 0.;
    for c in title.chars().filter(|c| !c.is_control()).take(120) {
        width += font.advance(c, size);
        if width > w - 6. * size {
            caption.push('…');
            break;
        }
        caption.push(c);
    }
    let tab = (measure(&caption) + 4.5 * size).min(w - 18.);
    let top = head - 3.;
    let mut path = PathBuilder::new();
    // The tab and the frame share one continuous outer contour.
    path.move_to(-3., 6.);
    path.quad_to(-3., -2., 5., -2.);
    path.line_to(tab - 7., -2.);
    path.quad_to(tab, -2., tab, 5.);
    path.line_to(tab, top - 5.);
    path.quad_to(tab, top, tab + 5., top);
    path.line_to(w - 6., top);
    path.quad_to(w + 3., top, w + 3., head + 6.);
    path.line_to(w + 3., h - 6.);
    path.quad_to(w + 3., h + 3., w - 6., h + 3.);
    path.line_to(6., h + 3.);
    path.quad_to(-3., h + 3., -3., h - 6.);
    path.close();
    path.move_to(0., head + 6.);
    path.quad_to(0., head, 6., head);
    path.line_to(w - 6., head);
    path.quad_to(w, head, w, head + 6.);
    path.line_to(w, h - 6.);
    path.quad_to(w, h, w - 6., h);
    path.line_to(6., h);
    path.quad_to(0., h, 0., h - 6.);
    path.close();
    let mut pen = Paint::default();
    let [r, g, b] = window_palette(win.id).accent;
    pen.set_color_rgba8(r, g, b, 255);
    let (x, y) = (area.x as f32, area.y as f32);
    let transform = Transform::from_translate(x, y);
    frame.fill_path(&path.finish().unwrap(), &pen, FillRule::EvenOdd, transform, None);
    let mid = head * 0.5 - 1.;
    let [r, g, b] = WINDOW_BADGE;
    pen.set_color_rgba8(r, g, b, 255);
    let number = resvg::tiny_skia::Rect::from_xywh(size * 0.45, mid - size * 0.65, size * 2.1, size * 1.3).unwrap();
    frame.fill_rect(number, &pen, transform, None);
    let (fw, fh) = (frame.width() as usize, frame.height() as usize);
    draw_smooth_text_rgba(frame.data_mut(), fw, fh, &win.id.to_string(), size * 0.9,
        x + size * 1.5, y + mid + size * 0.32, (250., 250., 255., 1.));
    draw_smooth_text_rgba(frame.data_mut(), fw, fh, &caption, size,
        x + 3.2 * size + measure(&caption) / 2., y + mid + size * 0.35, (15., 22., 34., 1.));
}

fn action_icon(label: &str) -> &'static str {
    match label {
        "Left click" => include_str!("../../assets/icons/left-click.svg"),
        "Right click" => include_str!("../../assets/icons/right-click.svg"),
        "Drag" | "Left held" | "Right held" | "Middle held" | "Button held" => include_str!("../../assets/icons/drag.svg"),
        "Scroll" => include_str!("../../assets/icons/scroll.svg"),
        s if s.ends_with(" click") => include_str!("../../assets/icons/mouse.svg"),
        _ => include_str!("../../assets/icons/keyboard.svg"),
    }
}

enum ActionAnchor {
    Center(f32),
    AfterName(f32),
}

fn draw_action(
    bar: &mut [u8],
    (w, h): (usize, usize),
    label: &str,
    scale: f32,
    anchor: ActionAnchor,
    font: &UiFont,
    accent: [u8; 3],
) {
    let width = |size| label.chars().map(|c| font.advance(c, size)).sum::<f32>();
    let (icon_size, icon_x, text_x, size) = match anchor {
        ActionAnchor::Center(x) => (14., x - 36. * scale, x + 9. * scale, 9. * (68. / width(9.)).min(1.)),
        ActionAnchor::AfterName(end) => {
            let width = width(10.);
            (13., (end + 14.) * scale, (end + 23. + width.min(78.) / 2.) * scale, 10. * (78. / width).min(1.))
        }
    };
    let [r, g, b] = accent;
    let svg = action_icon(label).replace("currentColor", &format!("#{r:02x}{g:02x}{b:02x}"));
    let mid = h as f32 * 0.5;
    blit_svg_icon_rgba(bar, w, h, svg.as_bytes(), (icon_size * scale).round() as u32, icon_x, mid, 1.);
    draw_smooth_text_rgba(bar, w, h, label, size * scale, text_x, mid + size / 3. * scale,
        (245., 248., 255., 1.));
}

fn badge_position(
    point: (i32, i32),
    size: (i32, i32),
    bounds: (i32, i32),
) -> (usize, usize) {
    let (x, y) = point;
    let (w, h) = size;
    let left = (x - w / 2).clamp(0, bounds.0 - w);
    let below = y + h / 3;
    let top = if below <= bounds.1 - h { below } else { y - h };
    (left as usize, top.clamp(0, bounds.1 - h) as usize)
}

pub(crate) struct OverlayTarget<'a> {
    pub width: u32,
    pub height: u32,
    pub origin_x: f64,
    pub origin_y: f64,
    pub scale: f64,
    pub rgba: &'a mut [u8],
}

type HeaderKey = (u32, u64, String, String, Option<String>);
type Cached<K> = Option<(K, Vec<u8>)>;

// Position and opacity change much more often than the artwork. Retain
// only the last rasterized item of each kind, local to this recording.
#[derive(Default)]
pub(crate) struct OverlayCache {
    header: Cached<HeaderKey>,
    action: Cached<(u32, PillStyle, String, String, usize)>,
    pub(crate) animating: bool,
    expansion: Option<(bool, std::time::Instant)>,
    last_action_width: f32,
    cursor: Cached<(u64, bool, bool)>,
}

fn cached<K: PartialEq>(entry: &mut Cached<K>, key: K, draw: impl FnOnce() -> Vec<u8>) -> &[u8] {
    if entry.as_ref().is_none_or(|(old, _)| old != &key) {
        *entry = Some((key, draw()));
    }
    &entry.as_ref().unwrap().1
}

pub(crate) fn warmup_font() -> bool {
    ui_font().is_some()
}

pub(super) fn caption_height(width: u32) -> u32 {
    if width < 240 {
        0
    } else {
        (32. * (width as f32 / 510.)).round() as u32
    }
}

pub(crate) fn header_rows(width: u32) -> u32 {
    if ui_font().is_some() {
        caption_height(width)
    } else {
        0
    }
}

#[derive(Default)]
pub(crate) struct SeatOverlays(std::collections::HashMap<usize, OverlayCache>);

pub(crate) struct SeatLayer<'a> {
    pub seat: usize,
    pub arrow: bool,
    pub x: i32,
    pub y: i32,
    pub scale: f32,
    pub image: resvg::tiny_skia::PixmapRef<'a>,
    pub changed: bool,
}

impl SeatOverlays {
    // All destinations use physical pixels. Emit labels first so nearby arrows stay visible.
    pub fn draw<'a>(
        &mut self,
        seats: impl Iterator<Item = (&'a crate::protocol::SeatPosition, f32)> + Clone,
        bounds: Rect,
        origin: (f64, f64),
        logical: (f64, f64),
        scale: f32,
        mut paint: impl FnMut(SeatLayer<'_>),
    ) -> bool {
        use resvg::tiny_skia::PixmapRef;
        let mut parked = 0;
        let seats = seats.map(move |(a, factor)| {
            let (u, v) = match a.x.zip(a.y) {
                Some((x, y)) => ((x - origin.0) / logical.0, (y - origin.1) / logical.1),
                // Keyboard-only input has no pointer. Park it without moving the Wayland seat.
                None => {
                    let spot = (0.15 + 0.23 * (parked % 4) as f64, 0.82 - 0.1 * (parked / 4) as f64);
                    parked += 1;
                    spot
                }
            };
            let x = bounds.x as f64 + u * bounds.w as f64;
            let y = bounds.y as f64 + v * bounds.h as f64;
            (a, (x, y), scale * factor)
        });
        let mut animating = false;
        for (seat, point, size) in seats.clone() {
            let cache = self.0.entry(seat.seat).or_default();
            if let Some((pixels, rect, changed)) = cache.seat_badge(seat, point, bounds, size) {
                paint(SeatLayer {
                    seat: seat.seat, arrow: false, x: rect.x as i32, y: rect.y as i32,
                    scale: 1., image: PixmapRef::from_bytes(pixels, rect.w, rect.h).unwrap(), changed,
                });
            }
            animating |= cache.animating;
        }
        for (seat, (x, y), size) in seats {
            let scale = 0.44 * size;
            let cache = &mut self.0.get_mut(&seat.seat).unwrap().cursor;
            let changed = cache.is_none();
            let pixels = cached(cache, (0, true, false), || cursor_rgba(0, Some(seat.seat as u64), true, false));
            paint(SeatLayer {
                seat: seat.seat, arrow: true,
                x: (x as f32 - 20. * scale).round() as i32,
                y: (y as f32 - 20. * scale).round() as i32,
                scale, image: PixmapRef::from_bytes(pixels, 72, 72).unwrap(), changed,
            });
        }
        animating
    }
}

impl OverlayCache {
    pub fn header(
        &mut self,
        w: u32,
        win: &crate::protocol::WindowInfo,
        action: Option<&str>,
    ) -> &[u8] {
        let key = (
            w,
            win.id,
            win.title.clone(),
            win.app_id.clone(),
            action.map(str::to_owned),
        );
        cached(&mut self.header, key, || {
            recording_header(w as usize, win, action)
        })
    }

    // Restore these bounds on the next frame. An action that cannot be
    // drawn beside the cursor may still be shown in the live header.
    pub fn draw_indicators<'a>(
        &mut self,
        frame: &mut OverlayTarget<'_>,
        win: &crate::protocol::WindowInfo,
        cursor: Option<super::AiCursorOverlay>,
        anchor: Option<(f64, f64)>,
        action: Option<(&'a str, f32)>,
        covered: &mut Vec<Rect>,
    ) -> Option<&'a str> {
        let badge = action.zip(anchor).and_then(|((label, alpha), point)| {
            let point = ((point.0 - frame.origin_x) * frame.scale, (point.1 - frame.origin_y) * frame.scale);
            let bounds = Rect::full(frame.width, frame.height);
            let (bar, rect, _) = self.action_bitmap(point, window_palette(win.id), label, "", bounds, frame.width as f32 / 630.)?;
            for (i, pixel) in bar.as_chunks::<4>().0.iter().enumerate() {
                let x = rect.x as usize + i % rect.w as usize;
                let y = rect.y as usize + i / rect.w as usize;
                let idx = (y * frame.width as usize + x) * 4;
                blend_pixel(&mut frame.rgba[idx..idx + 4], pixel, alpha);
            }
            Some(rect)
        });
        covered.extend(badge);
        covered.extend(self.annotate(win.id, frame, cursor));
        action.filter(|_| badge.is_none()).map(|(label, _)| label)
    }

    fn seat_badge(
        &mut self,
        seat: &crate::protocol::SeatPosition,
        point: (f64, f64),
        bounds: Rect,
        scale: f32,
    ) -> Option<(&[u8], Rect, bool)> {
        self.animating = false;
        let label = seat.action.as_deref().unwrap_or("");
        let fallback;
        let name = match seat.name.as_deref() {
            Some(name) => name,
            None => {
                fallback = format!("Seat {}", seat.seat);
                &fallback
            }
        };
        let [_, r, g, b] = SEAT_COLORS[seat.seat % SEAT_COLORS.len()].to_be_bytes();
        self.action_bitmap(point, window_style([r, g, b]), label, name, bounds, scale)
    }

    fn action_bitmap(
        &mut self,
        anchor: (f64, f64),
        style: PillStyle,
        label: &str,
        name: &str,
        bounds: Rect,
        scale: f32,
    ) -> Option<(&[u8], Rect, bool)> {
        let font = ui_font()?;
        let measure = |s: &str| s.chars().map(|c| font.advance(c, 10.)).sum::<f32>();
        let name_width = measure(name);
        let expanded = !label.is_empty();
        let progress = if name.is_empty() {
            1.
        } else {
            // A snapshot starts fully drawn. Repeated keystrokes keep the pill open.
            let now = std::time::Instant::now();
            let state = self.expansion.get_or_insert((expanded, now.checked_sub(std::time::Duration::from_secs(1)).unwrap_or(now)));
            if state.0 != expanded { *state = (expanded, now); }
            let t = smoothstep(0., 0.19, now.duration_since(state.1).as_secs_f32());
            self.animating = t < 1.;
            if expanded { t } else { 1. - t }
        };
        let name_end = 24. + name_width;
        if expanded {
            self.last_action_width = measure(label).min(78.);
        }
        let action_width = self.last_action_width;
        let width = if name.is_empty() { 120. } else { name_end + 6. + (32. + action_width) * progress };
        let w = (width * scale).round() as usize;
        let h = (32. * scale).round() as usize;
        if (name.is_empty() && bounds.w < 240) || w == 0 || h == 0 || w > bounds.w as usize || h > bounds.h as usize {
            return None;
        }
        let key = (scale.to_bits(), style, label.to_owned(), name.to_owned(), w);
        let changed = self.action.as_ref().is_none_or(|(old, _)| old != &key);
        let bar = cached(&mut self.action, key, || {
            let mut bar = vec![0u8; w * h * 4];
            let center = w as f32 * 0.5;
            for (i, pixel) in bar.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let x = ((i % w) as f32 + 0.5 - center) / scale;
                let y = ((i / w) as f32 + 0.5 - h as f32 * 0.5) / scale;
                if name.is_empty() {
                    pixel.copy_from_slice(&pill_pixel(x, y, scale, width / 2. - 8., Pill::Action, style));
                } else {
                    let outer = sd_rounded_box(x, y, width / 2. - 5., 11.5, 6.) * scale;
                    let tag = sd_rounded_box(x + (width - name_end - 5.) / 2., y,
                        (name_end - 5.) / 2., 11.5, 6.) * scale;
                    let mut layers = Layers::default();
                    layers.over(75., 79., 90., 0.5 - outer);
                    layers.over(18., 22., 31., -0.5 - outer);
                    let [r, g, b] = style.accent.map(f32::from);
                    layers.over(r, g, b, 0.5 - tag);
                    pixel.copy_from_slice(&layers.pixel());
                }
            }
            if name.is_empty() {
                draw_action(&mut bar, (w, h), label, scale, ActionAnchor::Center(center), font, style.accent);
            } else {
                let [r, g, b] = style.accent;
                let ink = if 299 * r as u32 + 587 * g as u32 + 114 * b as u32 > 125000 { 14. } else { 255. };
                draw_smooth_text_rgba(&mut bar, w, h, name, 10. * scale,
                    (14.5 + name_width / 2.) * scale, 19.5 * scale, (ink, ink, ink, 1.));
                if expanded && progress > 0.9 {
                    draw_action(&mut bar, (w, h), label, scale, ActionAnchor::AfterName(name_end), font, style.accent);
                }
            }
            bar
        });
        let x = anchor.0.round() as i32;
        let y = anchor.1.round() as i32;
        let gap = if name.is_empty() { 0 } else { h as i32 / 9 };
        let x = x - bounds.x as i32;
        let y = y - bounds.y as i32;
        let (left, top) = badge_position(
            (x, y + gap),
            (w as i32, h as i32),
            (bounds.w as i32, bounds.h as i32),
        );
        let top = if (top as i32) < y { top.saturating_sub(gap as usize) } else { top };
        let (left, top) = (left + bounds.x as usize, top + bounds.y as usize);
        Some((bar, Rect { x: left as u32, y: top as u32, w: w as u32, h: h as u32 }, changed))
    }

    fn annotate(
        &mut self,
        id: u64,
        frame: &mut OverlayTarget<'_>,
        cursor: Option<super::AiCursorOverlay>,
    ) -> Option<Rect> {
        let (w, h) = (frame.width as usize, frame.height as usize);
        if let Some(c) = cursor.filter(|c| c.alpha > 0.02) {
            let key = (id, c.active, c.clicking);
            let pixels = cached(&mut self.cursor, key, || {
                build_ai_cursor_rgba(id, c.active, c.clicking)
            });
            // Match the attached cursor's logical dimensions and hotspot at any output scale.
            let offset = 10. * f64::from(c.size) / 36.;
            let side = (f64::from(c.size) * frame.scale).round().clamp(1., 576.) as usize;
            let x0 = ((c.x - frame.origin_x - offset) * frame.scale).round() as i64;
            let y0 = ((c.y - frame.origin_y - offset) * frame.scale).round() as i64;
            for i in 0..side * side {
                let x = x0.saturating_add((i % side) as i64);
                let y = y0.saturating_add((i / side) as i64);
                let sample = |v: usize| (2 * v + 1) * 36 / side;
                let src = (sample(i / side) * 72 + sample(i % side)) * 4;
                let p = &pixels[src..src + 4];
                if !(0..w as i64).contains(&x) || !(0..h as i64).contains(&y) {
                    continue;
                }
                let idx = (y as usize * w + x as usize) * 4;
                blend_pixel(&mut frame.rgba[idx..idx + 4], p, c.alpha);
            }
            let x = x0.clamp(0, w as i64);
            let y = y0.clamp(0, h as i64);
            let right = x0.saturating_add(side as i64).clamp(0, w as i64);
            let bottom = y0.saturating_add(side as i64).clamp(0, h as i64);
            if right > x && bottom > y {
                return Some(Rect {
                    x: x as u32,
                    y: y as u32,
                    w: (right - x) as u32,
                    h: (bottom - y) as u32,
                });
            }
        }
        None
    }
}

// Write this strip separately so the recording never obscures app controls.
fn recording_header(w: usize, win: &crate::protocol::WindowInfo, action: Option<&str>) -> Vec<u8> {
    if w < 240 {
        return Vec::new();
    }
    let Some(font) = ui_font() else {
        return Vec::new();
    };
    let scale = w as f32 / 510.;
    let h = caption_height(w as u32) as usize;
    let mut bar = [0, 0, 0, 255].repeat(w * h);
    let name = if win.title.trim().is_empty() {
        &win.app_id
    } else {
        &win.title
    };
    let mut caption = format!("#{}   ", win.id);
    let mut width: f32 = caption.chars().map(|c| font.advance(c, 9.)).sum();
    for c in name.chars().take(100).filter(|c| !c.is_control()) {
        width += font.advance(c, 9.);
        if width > 210. {
            caption.push('…');
            break;
        }
        caption.push(c);
    }
    // Reserve the right edge even when idle. Neither pill depends on the other's width.
    let half = caption.chars().map(|c| font.advance(c, 9.)).sum::<f32>() * 0.5 + 13.;
    let cx = w as f32 * 0.5;
    let style = window_palette(win.id);
    let action_x = cx + 193. * scale;
    for (i, pixel) in bar.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let x = (i % w) as f32 + 0.5;
        let py = ((i / w) as f32 + 0.5 - h as f32 * 0.5) / scale;
        let (origin, radius, kind) = if (x - cx).abs() <= (half + 8.) * scale {
            (cx, half, Pill::Window)
        } else if action.is_some() && (x - action_x).abs() <= 60. * scale {
            (action_x, 52., Pill::Action)
        } else {
            continue;
        };
        let color = pill_pixel((x - origin) / scale, py, scale, radius, kind, style);
        pixel[..3].copy_from_slice(&color[..3]);
    }
    let light = (245., 248., 255., 1.);
    draw_smooth_text_rgba(
        &mut bar,
        w,
        h,
        &caption,
        9. * scale,
        cx + 3. * scale,
        19. * scale,
        light,
    );
    if let Some(label) = action {
        draw_action(&mut bar, (w, h), label, scale, ActionAnchor::Center(action_x), font, style.accent);
    }
    bar
}
