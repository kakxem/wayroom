use std::path::PathBuf;

use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::element::memory::MemoryRenderBuffer;
use smithay::utils::Transform;

pub(super) const DETACH_MARGIN: f64 = 17.0;
const DIVIDER_MARGIN: f64 = DETACH_MARGIN + 10.0;

fn pill_width(id: u64) -> f64 {
    68.0 + 7.0 * f64::from(id.max(1).ilog10())
}

pub fn attach_pill_logical_size(id: u64, ui_scale: f64) -> (f64, f64) {
    let s = ui_scale.clamp(1.0, 1.75);
    ((pill_width(id) * s).round(), (30.0 * s).round())
}

pub fn detach_start(id: u64, ui_scale: f64) -> f64 {
    let width = attach_pill_logical_size(id, ui_scale).0;
    width - DIVIDER_MARGIN * width / pill_width(id)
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

/// Builds a crisp 72x72 (@2x => 36x36 logical) premultiplied ABGR8888 (RGBA byte order)
/// minimalist rounded-dart AI cursor with smooth SDF anti-aliasing and a futuristic soft glow.
/// The logical pointer tip (hotspot) is at `(10.0, 10.0)`.
fn build_ai_cursor_rgba(id: u64, active: bool, clicking: bool) -> Vec<u8> {
    let [r, g, b] = window_palette(id).accent.map(f32::from);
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

            // Layer accumulation in straight RGBA, then premultiply at end.
            let mut out_r = 0.0f32;
            let mut out_g = 0.0f32;
            let mut out_b = 0.0f32;
            let mut out_a = 0.0f32;

            let mut over = |sr: f32, sg: f32, sb: f32, sa: f32| {
                let sa = sa.clamp(0.0, 1.0);
                if sa <= 1e-4 {
                    return;
                }
                let new_a = sa + out_a * (1.0 - sa);
                if new_a > 1e-4 {
                    out_r = (sr * sa + out_r * out_a * (1.0 - sa)) / new_a;
                    out_g = (sg * sa + out_g * out_a * (1.0 - sa)) / new_a;
                    out_b = (sb * sa + out_b * out_a * (1.0 - sa)) / new_a;
                    out_a = new_a;
                }
            };

            // 1. Ambient glow when active/clicking, or subtle neutral drop shadow when parked/idle.
            if d > -1.0 {
                let gd = d.max(0.0);
                if active || clicking {
                    let sigma = if clicking { 4.8 } else { 3.6 };
                    let glow_strength = if clicking { 0.72 } else { 0.52 };
                    let glow_a = glow_strength * (-((gd / sigma).powi(2))).exp();
                    over(r, g, b, glow_a);
                } else {
                    // Subtle soft neutral shadow (no neon glow) when parked
                    let sh_a = 0.26 * (-((gd / 2.2).powi(2))).exp();
                    over(10.0, 14.0, 22.0, sh_a);
                }
            }

            // 2. Smooth glowing click ripple ring centered on the tip.
            if clicking {
                let tip_dist = ((lx - TIP_X).powi(2) + (ly - TIP_Y).powi(2)).sqrt();
                let ring = (-(tip_dist - 6.8).powi(2) / (2.0 * 1.15 * 1.15)).exp();
                over(r, g, b, ring * 0.85);
            }

            // 3. Anti-aliased luminous rim + sleek dark minimalist body (muted slate when parked).
            let body_cov = 1.0 - smoothstep(-0.35, 0.35, d);
            if body_cov > 1e-4 {
                let rim_t = smoothstep(-1.15, -0.35, d);
                let sheen = (1.0 - ((lx - TIP_X + ly - TIP_Y) / 18.0).clamp(0.0, 1.0)) * 0.25;
                let (base_r, base_g, base_b, rim_r, rim_g, rim_b) = if active || clicking {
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
                over(cr, cg, cb, body_cov);
            }

            let idx = (y * W + x) * 4;
            let a = out_a.clamp(0.0, 1.0);
            data[idx] = (out_r * a).round().clamp(0.0, 255.0) as u8;
            data[idx + 1] = (out_g * a).round().clamp(0.0, 255.0) as u8;
            data[idx + 2] = (out_b * a).round().clamp(0.0, 255.0) as u8;
            data[idx + 3] = (a * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }

    data
}

pub(super) fn build_ai_cursor_buffer(id: u64, active: bool, clicking: bool) -> MemoryRenderBuffer {
    let data = build_ai_cursor_rgba(id, active, clicking);
    MemoryRenderBuffer::from_slice(
        &data,
        Fourcc::Abgr8888,
        (72, 72),
        2,
        Transform::Normal,
        None,
    )
}

fn sd_rounded_box(px: f32, py: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = px.abs() - hx + r;
    let qy = py.abs() - hy + r;
    let ox = qx.max(0.0);
    let oy = qy.max(0.0);
    (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - r
}

fn sd_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let pax = px - ax;
    let pay = py - ay;
    let bax = bx - ax;
    let bay = by - ay;
    let denom = (bax * bax + bay * bay).max(1e-6);
    let h = ((pax * bax + pay * bay) / denom).clamp(0.0, 1.0);
    let dx = pax - bax * h;
    let dy = pay - bay * h;
    (dx * dx + dy * dy).sqrt()
}

/// Finds the system sans-serif UI font path once and loads it transiently so parsed TrueType
/// tables are freed immediately after rasterization (zero permanent font RAM overhead).
fn load_system_sans_font() -> Option<fontdue::Font> {
    static FONT_PATH: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    let path = FONT_PATH.get_or_init(|| {
        let mut candidates: Vec<PathBuf> = Vec::new();
        for pattern in [
            "sans-serif:weight=medium",
            "sans-serif:weight=regular",
            "sans-serif",
        ] {
            if let Ok(out) = std::process::Command::new("fc-match")
                .args(["-f", "%{file}", pattern])
                .output()
            {
                if out.status.success() {
                    let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    if !p.is_empty() {
                        candidates.push(PathBuf::from(p));
                    }
                }
            }
        }
        for fallback in [
            "/usr/share/fonts/noto/NotoSans-Medium.ttf",
            "/usr/share/fonts/noto/NotoSans-Regular.ttf",
            "/usr/share/fonts/TTF/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/cantarell/Cantarell-Regular.otf",
        ] {
            candidates.push(PathBuf::from(fallback));
        }
        candidates.extend(std::env::var_os("WAYROOM_FALLBACK_FONT").map(PathBuf::from));
        candidates.into_iter().find(|p| p.is_file())
    });
    let bytes = std::fs::read(path.as_ref()?).ok()?;
    fontdue::Font::from_bytes(bytes, fontdue::FontSettings::default()).ok()
}

fn ui_font() -> Option<&'static fontdue::Font> {
    static FONT: std::sync::OnceLock<Option<fontdue::Font>> = std::sync::OnceLock::new();
    FONT.get_or_init(load_system_sans_font).as_ref()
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
    let glyphs: Vec<(fontdue::Metrics, Vec<u8>)> = text
        .chars()
        .map(|ch| font.rasterize(ch, px_size))
        .collect();
    let total_w: f32 = glyphs.iter().map(|(m, _)| m.advance_width).sum();
    let mut pen_x = center_x - total_w * 0.5;
    let (cr, cg, cb, ca_mul) = color;

    for (metrics, bitmap) in glyphs {
        let gx0 = (pen_x + metrics.xmin as f32).round() as i32;
        let gy0 = (baseline_y - metrics.height as f32 - metrics.ymin as f32).round() as i32;
        for gy in 0..metrics.height {
            let py = gy0 + gy as i32;
            if py < 0 || py >= buf_h as i32 {
                continue;
            }
            for gx in 0..metrics.width {
                let px = gx0 + gx as i32;
                if px < 0 || px >= buf_w as i32 {
                    continue;
                }
                let cov = (bitmap[gy * metrics.width + gx] as f32 / 255.0) * ca_mul;
                if cov <= 1e-4 {
                    continue;
                }
                let idx = (py as usize * buf_w + px as usize) * 4;
                let dst_a = data[idx + 3] as f32 / 255.0;
                let inv = 1.0 - cov;
                let out_r = cr * cov + (data[idx] as f32) * inv;
                let out_g = cg * cov + (data[idx + 1] as f32) * inv;
                let out_b = cb * cov + (data[idx + 2] as f32) * inv;
                let out_a = cov + dst_a * inv;
                data[idx] = out_r.round().clamp(0.0, 255.0) as u8;
                data[idx + 1] = out_g.round().clamp(0.0, 255.0) as u8;
                data[idx + 2] = out_b.round().clamp(0.0, 255.0) as u8;
                data[idx + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
        pen_x += metrics.advance_width;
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
    Attached { hovered: bool },
    Window,
    Action,
}

// Shared by the attached control and the recording caption.
#[derive(Clone, Copy)]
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

    let mut out_r = 0.0f32;
    let mut out_g = 0.0f32;
    let mut out_b = 0.0f32;
    let mut out_a = 0.0f32;

    let mut over = |sr: f32, sg: f32, sb: f32, sa: f32| {
        let sa = sa.clamp(0.0, 1.0);
        if sa <= 1e-4 {
            return;
        }
        let new_a = sa + out_a * (1.0 - sa);
        if new_a > 1e-4 {
            out_r = (sr * sa + out_r * out_a * (1.0 - sa)) / new_a;
            out_g = (sg * sa + out_g * out_a * (1.0 - sa)) / new_a;
            out_b = (sb * sa + out_b * out_a * (1.0 - sa)) / new_a;
            out_a = new_a;
        }
    };

    // 1. Soft diffused outer glow + subtle drop shadow for depth
    if d_pill > -0.5 {
        let gd = d_pill.max(0.0);
        let shadow_d = sd_rounded_box(px, py - 1.2, half_w, half_h, radius).max(0.0) * s;
        let shadow_a = 0.28 * (-((shadow_d / (3.2 * s)).powi(2))).exp();
        over(4.0, 6.0, 14.0, shadow_a);

        let [gr, gg, gb] = style.glow.map(f32::from);
        let (strength, sigma) = if active { (0.48, 3.9 * s) } else { (0.30, 3.5 * s) };
        let glow_a = strength * (-((gd / sigma).powi(2))).exp();
        over(gr, gg, gb, glow_a);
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
        over(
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
            over(rim_r, rim_g, rim_b, rim_t * rim_a);
        }

        if !matches!(kind, Pill::Action) {
            let dot_d = (((px + half_w - 9.5).powi(2) + py.powi(2)).sqrt()) * s;
            let dot_glow =
                (-((dot_d / (3.4 * s)).powi(2))).exp() * if active { 0.55 } else { 0.28 };
            let [dr, dg, db] = style.accent.map(f32::from);
            over(dr, dg, db, dot_glow);
            let dot_cov = 1.0 - smoothstep(1.9 * s, 2.45 * s, dot_d);
            over(dr, dg, db, dot_cov);
        }
        if matches!(kind, Pill::Attached { .. }) {
            let div_d = (sd_segment(px - half_w + DIVIDER_MARGIN as f32 - 7., py, 0., -4.6, 0., 4.6) - 0.32) * s;
            let div_cov = 1.0 - smoothstep(-0.2, 0.35, div_d);
            over(255.0, 255.0, 255.0, div_cov * 0.24);
        }
        if matches!(kind, Pill::Attached { hovered: true }) {
            let bx = px - half_w + DETACH_MARGIN as f32 - 7.;
            let by = py;
            let btn_r = 7.2f32;
            let btn_d = ((bx * bx + by * by).sqrt() - btn_r) * s;
            let btn_cov = 1.0 - smoothstep(-0.35, 0.35, btn_d);
            if btn_cov > 1e-4 {
                over(255.0, 255.0, 255.0, btn_cov * 0.16);
                let btn_rim = smoothstep(-0.75 * s, -0.15, btn_d) * btn_cov;
                over(255.0, 255.0, 255.0, btn_rim * 0.18);
            }
        }
    }

    let a = out_a.clamp(0., 1.);
    [out_r, out_g, out_b, 255.].map(|v| (v * a).round() as u8)
}

fn build_attach_pill_rgba(id: u64, active: bool, detach_hovered: bool, ui_scale: f64) -> (Vec<u8>, i32, i32) {
    let (log_w, log_h) = attach_pill_logical_size(id, ui_scale);
    let w = (log_w as usize) * 2;
    let h = (log_h as usize) * 2;
    let s = (log_w / pill_width(id)) as f32;
    let style = PillStyle { bright: active, ..window_palette(id) };
    let half_w = (pill_width(id) * 0.5 - 7.) as f32;
    let cx = (log_w as f32) * 0.5;
    let cy = (log_h as f32) * 0.5;
    let mut data = vec![0u8; w * h * 4];
    for (i, pixel) in data.chunks_exact_mut(4).enumerate() {
        let px = ((i % w) as f32 * 0.5 + 0.25 - cx) / s;
        let py = ((i / w) as f32 * 0.5 + 0.25 - cy) / s;
        pixel.copy_from_slice(&pill_pixel(
            px,
            py,
            s,
            half_w,
            Pill::Attached {
                hovered: detach_hovered,
            },
            style,
        ));
    }
    draw_smooth_text_rgba(
        &mut data, w, h, &format!("#{id}"), 20. * s,
        23. * s + detach_start(id, ui_scale) as f32, cy * 2. + 7. * s,
        (240., 245., 255., 1.),
    );
    let detach_px = (11.5 * s * 2.0).round() as u32;
    let detach_cx = (log_w as f32 - DETACH_MARGIN as f32 * s) * 2.0;
    let detach_cy = cy * 2.0;
    let detach_op = if detach_hovered { 1.0 } else { 0.78 };
    blit_svg_icon_rgba(
        &mut data,
        w,
        h,
        ICON_DETACH_SVG,
        detach_px,
        detach_cx,
        detach_cy,
        detach_op,
    );

    (data, w as i32, h as i32)
}

pub(super) fn build_attach_pill_buffer(id: u64, active: bool, detach_hovered: bool, ui_scale: f64) -> MemoryRenderBuffer {
    let (data, w, h) = build_attach_pill_rgba(id, active, detach_hovered, ui_scale);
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

            let mut out_r = 0.0f32;
            let mut out_g = 0.0f32;
            let mut out_b = 0.0f32;
            let mut out_a = 0.0f32;

            let mut over = |sr: f32, sg: f32, sb: f32, sa: f32| {
                let sa = sa.clamp(0.0, 1.0);
                if sa <= 1e-4 {
                    return;
                }
                let new_a = sa + out_a * (1.0 - sa);
                if new_a > 1e-4 {
                    out_r = (sr * sa + out_r * out_a * (1.0 - sa)) / new_a;
                    out_g = (sg * sa + out_g * out_a * (1.0 - sa)) / new_a;
                    out_b = (sb * sa + out_b * out_a * (1.0 - sa)) / new_a;
                    out_a = new_a;
                }
            };

            // Soft diffused drop shadow underneath
            let d_sh = sd_rounded_box(lx - cx, ly - (box_cy + 1.8 * s), hw, hh, radius).max(0.0);
            let sh_a = 0.36 * (-((d_sh / (3.8 * s)).powi(2))).exp();
            over(4.0, 6.0, 14.0, sh_a);

            // Smoked dark glass body + subtle top sheen + hairline border
            let cov = 1.0 - smoothstep(-0.35, 0.35, d);
            if cov > 1e-4 {
                let sheen = ((1.0 - ((ly - (box_cy - hh)) / (hh * 1.4)).clamp(0.0, 1.0)).powi(2)) * 0.06;
                over(
                    18.0 + 255.0 * sheen,
                    22.0 + 255.0 * sheen,
                    33.0 + 255.0 * sheen,
                    cov * 0.92,
                );
                let rim = smoothstep(-0.85 * s, -0.15, d) * cov;
                over(255.0, 255.0, 255.0, rim * 0.16);
            }

            let idx = (y * w + x) * 4;
            let a = out_a.clamp(0.0, 1.0);
            data[idx] = (out_r * a).round().clamp(0.0, 255.0) as u8;
            data[idx + 1] = (out_g * a).round().clamp(0.0, 255.0) as u8;
            data[idx + 2] = (out_b * a).round().clamp(0.0, 255.0) as u8;
            data[idx + 3] = (a * 255.0).round().clamp(0.0, 255.0) as u8;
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
    fn action_badge_flips_only_when_it_no_longer_fits_below() {
        let size = (120, 30);
        let bounds = (500, 300);
        assert_eq!(badge_position((250, 100), size, bounds), (190, 110));
        assert_eq!(badge_position((250, 260), size, bounds), (190, 270));
        assert_eq!(badge_position((250, 261), size, bounds), (190, 231));
        assert_eq!(badge_position((250, 299), size, bounds), (190, 269));
    }

    #[test]
    fn action_badge_clamps_only_at_horizontal_edges() {
        let size = (120, 30);
        let bounds = (500, 300);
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
        for label in ["Left click", "Right click", "Middle click", "Typing", "Drag", "Scroll"] {
            for style in WINDOW_STYLES {
                let mut pixels = vec![0; 480 * 128 * 4];
                let accent = style.accent;
                draw_action(&mut pixels, 480, 128, label, 4., 240., font, accent);
                assert!(pixels.chunks_exact(4).any(|p| p[..3] == accent && p[3] == 255), "{label}: {accent:?}");
            }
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
            for (a, b) in frame.chunks_exact(4080).zip(idle.chunks_exact(4080)) {
                assert_eq!(&a[..770 * 4], &b[..770 * 4]);
            }
            let icon: Vec<_> = frame.chunks_exact(4080)
                .flat_map(|row| row[810 * 4..838 * 4].iter().copied()).collect();
            icons.insert(icon);
        }
        assert_eq!(icons.len(), 6);
    }


    #[test]
    fn ai_cursor_bitmap_renders_visible_pixels_and_click_ring() {
        let parked = build_ai_cursor_rgba(1, false, false);
        let idle = build_ai_cursor_rgba(1, true, false);
        let click = build_ai_cursor_rgba(1, true, true);
        assert_ne!(click, build_ai_cursor_rgba(2, true, true));
        assert_eq!(click, build_ai_cursor_rgba(9, true, true));
        assert_eq!(idle.len(), 72 * 72 * 4);
        let parked_energy: u64 = parked.chunks_exact(4).map(|p| u64::from(p[3])).sum();
        let idle_opaque = idle.chunks_exact(4).filter(|p| p[3] > 200).count();
        let idle_glow = idle.chunks_exact(4).filter(|p| p[3] > 10 && p[3] <= 200).count();
        let click_energy: u64 = click.chunks_exact(4).map(|p| u64::from(p[3])).sum();
        let idle_energy: u64 = idle.chunks_exact(4).map(|p| u64::from(p[3])).sum();
        assert!(idle_opaque > 200, "expected solid rounded dart pixels, got {idle_opaque}");
        assert!(idle_glow > 200, "expected smooth outer glow pixels, got {idle_glow}");
        assert!(
            idle_energy > parked_energy,
            "expected active cursor glow to exceed parked state ({idle_energy} vs {parked_energy})"
        );
        assert!(
            click_energy > idle_energy,
            "expected click ring to add glow energy ({click_energy} vs {idle_energy})"
        );
    }

    #[test]
    fn attach_pill_bitmap_scales_adaptively_and_glows() {
        let (idle, w1, h1) = build_attach_pill_rgba(1, false, false, 1.0);
        let (active, _, _) = build_attach_pill_rgba(1, true, false, 1.0);
        let (_scaled_4k, w4k, h4k) = build_attach_pill_rgba(1, false, false, 1.65);
        let (second, _, _) = build_attach_pill_rgba(2, false, false, 1.);
        assert_ne!(idle, second);
        assert!(attach_pill_logical_size(10, 1.).0 > attach_pill_logical_size(9, 1.).0);
        assert!(w4k > w1 && h4k > h1, "4K pill should be larger than 1080p pill");
        let idle_energy: u64 = idle.chunks_exact(4).map(|p| u64::from(p[3])).sum();
        let active_energy: u64 = active.chunks_exact(4).map(|p| u64::from(p[3])).sum();
        assert!(idle_energy > 150_000, "expected visible pill pixels");
        assert!(
            active_energy > idle_energy,
            "expected active pill glow to increase energy ({active_energy} vs {idle_energy})"
        );
    }
}

fn action_icon(label: &str) -> &'static str {
    match label {
        "Left click" => include_str!("../../assets/icons/left-click.svg"),
        "Right click" => include_str!("../../assets/icons/right-click.svg"),
        "Drag" => include_str!("../../assets/icons/drag.svg"),
        "Scroll" => include_str!("../../assets/icons/scroll.svg"),
        s if s.ends_with(" click") => include_str!("../../assets/icons/mouse.svg"),
        _ => include_str!("../../assets/icons/keyboard.svg"),
    }
}

fn draw_action(
    bar: &mut [u8],
    w: usize,
    h: usize,
    label: &str,
    scale: f32,
    action_x: f32,
    font: &fontdue::Font,
    accent: [u8; 3],
) {
    let [r, g, b] = accent;
    let svg = action_icon(label).replace("currentColor", &format!("#{r:02x}{g:02x}{b:02x}"));
    blit_svg_icon_rgba(
        bar,
        w,
        h,
        svg.as_bytes(),
        (14. * scale).round() as u32,
        action_x - 36. * scale,
        h as f32 * 0.5,
        1.,
    );
    let width: f32 = label
        .chars()
        .map(|c| font.metrics(c, 9.).advance_width)
        .sum();
    let size = 9. * (68. / width).min(1.);
    draw_smooth_text_rgba(
        bar,
        w,
        h,
        label,
        size * scale,
        action_x + 9. * scale,
        (16. + size / 3.) * scale,
        (245., 248., 255., 1.),
    );
}

// Keep the badge below the pointer when space permits.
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

pub(crate) fn annotate_action(
    frame: &mut super::RenderedCapture,
    anchor: (f64, f64),
    win: &crate::protocol::WindowInfo,
    label: &str,
    alpha: f32,
) -> bool {
    let Some(font) = ui_font() else {
        return false;
    };
    let scale = frame.width as f32 / 510.;
    let w = (120. * scale).round() as usize;
    let h = (32. * scale).round() as usize;
    if frame.width < 240 || h > frame.height as usize {
        return false;
    }
    let mut bar = vec![0u8; w * h * 4];
    let style = window_palette(win.id);
    let action_x = w as f32 * 0.5;
    for (i, pixel) in bar.chunks_exact_mut(4).enumerate() {
        let x = ((i % w) as f32 + 0.5 - action_x) / scale;
        let y = ((i / w) as f32 + 0.5 - h as f32 * 0.5) / scale;
        pixel.copy_from_slice(&pill_pixel(x, y, scale, 52., Pill::Action, style));
    }
    draw_action(&mut bar, w, h, label, scale, action_x, font, style.accent);

    let x = ((anchor.0 - frame.origin_x) * frame.scale).round() as i32;
    let y = ((anchor.1 - frame.origin_y) * frame.scale).round() as i32;
    let (left, top) = badge_position(
        (x, y),
        (w as i32, h as i32),
        (frame.width as i32, frame.height as i32),
    );
    for (i, pixel) in bar.chunks_exact(4).enumerate() {
        let idx = ((top + i / w) * frame.width as usize + left + i % w) * 4;
        let inv = 1. - alpha * pixel[3] as f32 / 255.;
        for (dst, src) in frame.rgba[idx..idx + 4].iter_mut().zip(pixel) {
            *dst = (*dst as f32 * inv + *src as f32 * alpha).round() as u8;
        }
    }
    true
}

// Write this strip separately so the recording never obscures app controls.
pub(crate) fn recording_header(
    w: usize,
    win: &crate::protocol::WindowInfo,
    action: Option<&str>,
) -> Vec<u8> {
    if w < 240 {
        return Vec::new();
    }
    let Some(font) = ui_font() else {
        return Vec::new();
    };
    let scale = w as f32 / 510.;
    let h = (32. * scale).round() as usize;
    let mut bar = [0, 0, 0, 255].repeat(w * h);
    let name = if win.title.trim().is_empty() {
        &win.app_id
    } else {
        &win.title
    };
    let mut caption = format!("#{}   ", win.id);
    let mut width: f32 = caption
        .chars()
        .map(|c| font.metrics(c, 9.).advance_width)
        .sum();
    for c in name.chars().take(100).filter(|c| !c.is_control()) {
        width += font.metrics(c, 9.).advance_width;
        if width > 210. {
            caption.push('…');
            break;
        }
        caption.push(c);
    }
    // Reserve the right edge even when idle. Neither pill depends on the other's width.
    let half = caption
        .chars()
        .map(|c| font.metrics(c, 9.).advance_width)
        .sum::<f32>()
        * 0.5
        + 13.;
    let cx = w as f32 * 0.5;
    let style = window_palette(win.id);
    let action_x = cx + 193. * scale;
    for (i, pixel) in bar.chunks_exact_mut(4).enumerate() {
        let x = (i % w) as f32 + 0.5;
        let py = ((i / w) as f32 + 0.5 - h as f32 * 0.5) / scale;
        let (origin, radius, kind) = if (x - cx).abs() <= (half + 8.) * scale {
            (cx, half, Pill::Window)
        } else if action.is_some() && (x - action_x).abs() <= 60. * scale {
            (action_x, 52., Pill::Action)
        } else {
            continue;
        };
        let color = pill_pixel(
            (x - origin) / scale,
            py,
            scale,
            radius,
            kind,
            style,
        );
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
        draw_action(&mut bar, w, h, label, scale, action_x, font, style.accent);
    }
    bar
}

pub(crate) fn annotate(id: u64, frame: &mut super::RenderedCapture, cursor: Option<super::AiCursorOverlay>) {
    let (w, h) = (frame.width as usize, frame.height as usize);
    if let Some(c) = cursor {
        let pixels = build_ai_cursor_rgba(id, c.active, c.clicking);
        // Match the attached cursor's logical dimensions and hotspot at any output scale.
        let side = (36.0 * frame.scale).round().clamp(1., 576.) as usize;
        let x0 = ((c.x - frame.origin_x - 10.) * frame.scale).round() as i64;
        let y0 = ((c.y - frame.origin_y - 10.) * frame.scale).round() as i64;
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
            let inv = 1. - c.alpha * p[3] as f32 / 255.;
            for (dst, src) in frame.rgba[idx..idx + 4].iter_mut().zip(p) {
                *dst = (*dst as f32 * inv + *src as f32 * c.alpha).round() as u8;
            }
        }
    }
}
