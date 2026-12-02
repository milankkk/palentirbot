//! Pure-Rust MissAnalyzer PNG renderer using `tiny-skia` + `ab_glyph`.
//! Faithfully reproduces `osuMissAnalyzer`'s visual design (playfield border,
//! translucent sliders, faded neighbor notes, highlighted miss circle, hit-window
//! colored cursor trail, directional arrowheads, red exact-time marker, click
//! rings, and corner telemetry overlays).

use std::sync::OnceLock;

use ab_glyph::{Font, FontRef, PxScale, ScaleFont};
use tiny_skia::{
    Color, FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Stroke, Transform,
};

use super::{
    beatmap::{HitObjectKind, PLAYFIELD_HEIGHT, PLAYFIELD_WIDTH, ParsedBeatmap, Point},
    simulate::{ClickEvent, MissRecord, ReplayFrame},
};

const FONT_BYTES: &[u8] = include_bytes!("../../../assets/fonts/Roboto-Regular.ttf");

fn font() -> &'static FontRef<'static> {
    static FONT: OnceLock<FontRef<'static>> = OnceLock::new();
    FONT.get_or_init(|| FontRef::try_from_slice(FONT_BYTES).expect("valid bundled Roboto font"))
}

#[derive(Clone, Copy, Debug)]
pub struct MissRenderOptions {
    pub size: u32,
    pub scale: f32,
    pub dark_mode: bool,
    pub time_window_ms: f64,
}

impl Default for MissRenderOptions {
    fn default() -> Self {
        Self {
            size: 520,
            scale: 0.78,
            dark_mode: true,
            time_window_ms: 1000.0,
        }
    }
}

pub fn render_miss_png(
    map: &ParsedBeatmap,
    frames: &[ReplayFrame],
    clicks: &[ClickEvent],
    miss: &MissRecord,
    total_misses: usize,
    title_override: Option<&str>,
    opts: MissRenderOptions,
) -> eyre::Result<Vec<u8>> {
    let size = opts.size.clamp(256, 1024);
    let mut pixmap = Pixmap::new(size, size)
        .ok_or_else(|| eyre::eyre!("failed to allocate {size}x{size} pixmap"))?;

    let bg = if opts.dark_mode {
        Color::from_rgba8(22, 26, 34, 255)
    } else {
        Color::from_rgba8(248, 250, 252, 255)
    };
    pixmap.fill(bg);

    // Viewport mapping: square canvas shows `view_span` osu!px centered on `(miss.x, miss.y)`
    let view_span = 480.0 * opts.scale.clamp(0.25, 1.8);
    let half = view_span * 0.5;
    let min_x = miss.x - half;
    let min_y = miss.y - half;
    let px_per_osu = size as f32 / view_span;

    let to_px =
        |p: Point| -> (f32, f32) { ((p.x - min_x) * px_per_osu, (p.y - min_y) * px_per_osu) };
    let in_bounds = |p: Point, margin: f32| -> bool {
        p.x >= min_x - margin
            && p.x <= min_x + view_span + margin
            && p.y >= min_y - margin
            && p.y <= min_y + view_span + margin
    };

    // 1. Playfield border (512 x 384)
    {
        let (x0, y0) = to_px(Point::new(0.0, 0.0));
        let (x1, y1) = to_px(Point::new(PLAYFIELD_WIDTH, PLAYFIELD_HEIGHT));
        let mut pb = PathBuilder::new();
        pb.move_to(x0, y0);
        pb.line_to(x1, y0);
        pb.line_to(x1, y1);
        pb.line_to(x0, y1);
        pb.close();
        if let Some(path) = pb.finish() {
            let mut paint = Paint::default();
            paint.set_color(if opts.dark_mode {
                Color::from_rgba8(110, 120, 140, 160)
            } else {
                Color::from_rgba8(130, 140, 155, 190)
            });
            paint.anti_alias = true;
            let stroke = Stroke {
                width: 1.5,
                ..Stroke::default()
            };
            pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
        }
    }

    // Collect visible neighbor objects within ±time_window_ms (including long active sliders)
    let focus_t = miss.time;
    let max_dt = if opts.time_window_ms.is_finite() {
        opts.time_window_ms.clamp(50.0, 10_000.0)
    } else {
        1000.0
    };
    let mut visible_objs: Vec<usize> = Vec::new();
    for (idx, obj) in map.objects.iter().enumerate() {
        if matches!(obj.kind, HitObjectKind::Spinner) {
            continue;
        }
        let overlaps_window =
            obj.start_time <= focus_t + max_dt && obj.end_time >= focus_t - max_dt;
        if overlaps_window
            && (in_bounds(Point::new(obj.x, obj.y), map.radius * 1.5)
                || in_bounds(Point::new(obj.end_x, obj.end_y), map.radius * 1.5))
        {
            visible_objs.push(idx);
        }
    }
    // Ensure focused object is always included in chronological order
    if !visible_objs.contains(&miss.object_index) && miss.object_index < map.objects.len() {
        visible_objs.push(miss.object_index);
        visible_objs.sort_unstable();
    }

    let r_px = map.radius * px_per_osu;

    // 2. Slider bodies (translucent goldenrod matching osuMissAnalyzer)
    for &idx in visible_objs.iter().rev() {
        let obj = &map.objects[idx];
        if !matches!(obj.kind, HitObjectKind::Slider) || obj.curve.len() < 2 {
            continue;
        }
        let mut pb = PathBuilder::new();
        let (sx, sy) = to_px(obj.curve[0]);
        pb.move_to(sx, sy);
        for &pt in &obj.curve[1..] {
            let (px, py) = to_px(pt);
            pb.line_to(px, py);
        }
        if let Some(path) = pb.finish() {
            let mut paint = Paint::default();
            let is_focus = idx == miss.object_index;
            paint.set_color(if is_focus {
                Color::from_rgba8(218, 165, 32, 110)
            } else {
                Color::from_rgba8(184, 134, 11, 75)
            });
            paint.anti_alias = true;
            let stroke = Stroke {
                width: r_px * 2.0,
                line_cap: LineCap::Round,
                line_join: LineJoin::Round,
                ..Stroke::default()
            };
            pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
        }
    }

    // 3. Hit circles & slider heads (reverse chronological so earlier notes appear on top)
    for &idx in visible_objs.iter().rev() {
        let obj = &map.objects[idx];
        let (cx, cy) = to_px(Point::new(obj.x, obj.y));
        let is_focus = idx == miss.object_index;
        let frac = ((obj.start_time - focus_t).abs() / max_dt).clamp(0.0, 1.0) as f32;

        let fill_color = if is_focus {
            if miss.is_sliderbreak {
                Color::from_rgba8(190, 128, 70, 215)
            } else {
                Color::from_rgba8(168, 92, 98, 225)
            }
        } else if opts.dark_mode {
            let v = (128.0 - 92.0 * frac).round().clamp(24.0, 140.0) as u8;
            Color::from_rgba8(v, v.saturating_add(4), v.saturating_add(12), 185)
        } else {
            let v = (105.0 + 105.0 * frac).round().clamp(90.0, 220.0) as u8;
            Color::from_rgba8(v, v, v, 195)
        };

        fill_circle(&mut pixmap, cx, cy, r_px, fill_color);
        let border_col = if is_focus {
            Color::from_rgba8(255, 160, 165, 240)
        } else if opts.dark_mode {
            Color::from_rgba8(200, 210, 225, 120)
        } else {
            Color::from_rgba8(70, 80, 95, 120)
        };
        stroke_circle(&mut pixmap, cx, cy, r_px, 1.5, border_col);

        // If this is a sliderbreak on a mid-slider tick, also mark the exact sliderbreak tick!
        if is_focus
            && miss.is_sliderbreak
            && Point::new(miss.x, miss.y).dist(Point::new(obj.x, obj.y)) > 2.0
        {
            let (tx, ty) = to_px(Point::new(miss.x, miss.y));
            stroke_circle(
                &mut pixmap,
                tx,
                ty,
                r_px * 2.4,
                1.5,
                Color::from_rgba8(235, 203, 139, 150),
            );
            fill_circle(
                &mut pixmap,
                tx,
                ty,
                5.0,
                Color::from_rgba8(235, 203, 139, 240),
            );
        }
    }

    // 4. Cursor trail colored by hit-window timing relative to miss.time + directional arrowheads
    let f_start = frames.partition_point(|f| f.time < focus_t - max_dt);
    let f_end = frames.partition_point(|f| f.time <= focus_t + max_dt);
    let mut dist_since_arrow = 0.0f32;

    if f_end > f_start + 1 {
        for i in f_start..(f_end - 1) {
            let a = frames[i];
            let b = frames[i + 1];
            let pa = Point::new(a.x, a.y);
            let pb_pt = Point::new(b.x, b.y);
            if !in_bounds(pa, 60.0) && !in_bounds(pb_pt, 60.0) {
                continue;
            }
            let mid_t = (a.time + b.time) * 0.5;
            let dt_abs = (mid_t - focus_t).abs();
            let col = timing_color(dt_abs, map, opts.dark_mode);
            let (ax, ay) = to_px(pa);
            let (bx, by) = to_px(pb_pt);
            draw_line(&mut pixmap, ax, ay, bx, by, 1.8, col);

            let seg_osu = pa.dist(pb_pt);
            dist_since_arrow += seg_osu;
            if dist_since_arrow >= 12.0 && dt_abs > 50.0 && seg_osu > 0.5 {
                dist_since_arrow = 0.0;
                draw_arrowhead(
                    &mut pixmap,
                    ax,
                    ay,
                    bx,
                    by,
                    4.5 * px_per_osu.clamp(1.0, 1.6),
                    col,
                );
            }
        }
    }

    // 5. Click markers (hollow rings colored by hit-window timing)
    let c_start = clicks.partition_point(|c| c.time < focus_t - max_dt);
    let c_end = clicks.partition_point(|c| c.time <= focus_t + max_dt);
    for c in &clicks[c_start..c_end] {
        let pt = Point::new(c.x, c.y);
        if !in_bounds(pt, 20.0) {
            continue;
        }
        let col = timing_color((c.time - focus_t).abs(), map, opts.dark_mode);
        let (cx, cy) = to_px(pt);
        stroke_circle(
            &mut pixmap,
            cx,
            cy,
            (3.2 * px_per_osu).clamp(4.0, 9.0),
            2.0,
            col,
        );
    }

    // 6. Red perfect-timing interpolated cursor dot at t = miss.time
    {
        let (rx, ry) = to_px(Point::new(miss.cursor_at_time_x, miss.cursor_at_time_y));
        stroke_circle(
            &mut pixmap,
            rx,
            ry,
            (2.2 * px_per_osu).clamp(3.0, 6.0),
            2.0,
            Color::from_rgba8(248, 81, 73, 255),
        );
    }

    // 7. Corner HUD text overlays (matching osuMissAnalyzer layout with subtle legibility pills)
    let text_col = if opts.dark_mode {
        (236, 239, 244)
    } else {
        (30, 36, 48)
    };
    let dim_col = if opts.dark_mode {
        (178, 190, 210)
    } else {
        (80, 92, 110)
    };
    let accent_col = match miss.verdict {
        super::simulate::MissVerdict::Misaim => (248, 113, 133),
        super::simulate::MissVerdict::Misclick => (251, 191, 36),
        super::simulate::MissVerdict::Notelock => (192, 132, 252),
        super::simulate::MissVerdict::Sliderbreak => (235, 203, 139),
    };

    let map_label = if let Some(t) = title_override {
        truncate_chars(t, 54)
    } else {
        truncate_chars(
            &format!("{} - {} [{}]", map.artist, map.title, map.version),
            54,
        )
    };
    let kind_lbl = if miss.is_sliderbreak {
        "Sliderbreak"
    } else {
        "Miss"
    };
    let counter_line = format!("{kind_lbl} {} of {}", miss.miss_index + 1, total_misses);

    draw_text_with_shadow(
        &mut pixmap,
        &map_label,
        10.0,
        22.0,
        15.0,
        text_col,
        opts.dark_mode,
    );
    draw_text_with_shadow(
        &mut pixmap,
        &counter_line,
        10.0,
        41.0,
        14.0,
        dim_col,
        opts.dark_mode,
    );

    // Bottom-left: Timestamp
    let time_line = format!("Time: {}", format_timestamp_ms(miss.display_time_ms));
    draw_text_with_shadow(
        &mut pixmap,
        &time_line,
        10.0,
        size as f32 - 12.0,
        14.0,
        text_col,
        opts.dark_mode,
    );

    // Bottom-right: Verdict + Closest click
    let verdict_line = format!("Verdict: {}", miss.verdict.label());
    let click_line = match (miss.closest_click_ms, miss.closest_distance_off) {
        (Some(ms), Some(dist)) if dist > 0.05 => {
            let dir = if ms < 0.0 { "early" } else { "late" };
            format!(
                "Closest click: {:.0}ms {dir}, {:.1} units off",
                ms.abs(),
                dist
            )
        }
        (Some(ms), _) => {
            let dir = if ms < 0.0 { "early" } else { "late" };
            format!("Closest click: {:.0}ms {dir}", ms.abs())
        }
        (None, Some(dist)) if dist > 0.05 => format!("Cursor {:.1} units off", dist),
        _ => miss.detail.clone(),
    };

    let vw = measure_text(&verdict_line, 14.0);
    let cw = measure_text(&click_line, 13.0);
    draw_text_with_shadow(
        &mut pixmap,
        &verdict_line,
        (size as f32 - vw - 10.0).max(10.0),
        size as f32 - 30.0,
        14.0,
        accent_col,
        opts.dark_mode,
    );
    draw_text_with_shadow(
        &mut pixmap,
        &click_line,
        (size as f32 - cw - 10.0).max(10.0),
        size as f32 - 12.0,
        13.0,
        dim_col,
        opts.dark_mode,
    );

    pixmap
        .encode_png()
        .map_err(|err| eyre::eyre!("PNG encode failed: {err}"))
}

fn timing_color(dt_abs: f64, map: &ParsedBeatmap, dark_mode: bool) -> Color {
    if dt_abs < map.hit_window_300 {
        if dark_mode {
            Color::from_rgba8(120, 210, 245, 255)
        } else {
            Color::from_rgba8(23, 175, 235, 255)
        }
    } else if dt_abs < map.hit_window_100 {
        if dark_mode {
            Color::from_rgba8(80, 250, 145, 255)
        } else {
            Color::from_rgba8(0, 200, 70, 255)
        }
    } else if dt_abs < map.hit_window_50 {
        if dark_mode {
            Color::from_rgba8(216, 130, 248, 255)
        } else {
            Color::from_rgba8(148, 52, 204, 255)
        }
    } else if dark_mode {
        Color::from_rgba8(180, 190, 206, 220)
    } else {
        Color::from_rgba8(40, 45, 55, 220)
    }
}

fn fill_circle(pixmap: &mut Pixmap, cx: f32, cy: f32, r: f32, color: Color) {
    if let Some(path) = PathBuilder::from_circle(cx, cy, r) {
        let mut paint = Paint::default();
        paint.set_color(color);
        paint.anti_alias = true;
        pixmap.fill_path(
            &path,
            &paint,
            FillRule::Winding,
            Transform::identity(),
            None,
        );
    }
}

fn stroke_circle(pixmap: &mut Pixmap, cx: f32, cy: f32, r: f32, width: f32, color: Color) {
    if let Some(path) = PathBuilder::from_circle(cx, cy, r) {
        let mut paint = Paint::default();
        paint.set_color(color);
        paint.anti_alias = true;
        let stroke = Stroke {
            width,
            ..Stroke::default()
        };
        pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
}

fn draw_line(pixmap: &mut Pixmap, x0: f32, y0: f32, x1: f32, y1: f32, width: f32, color: Color) {
    let mut pb = PathBuilder::new();
    pb.move_to(x0, y0);
    pb.line_to(x1, y1);
    if let Some(path) = pb.finish() {
        let mut paint = Paint::default();
        paint.set_color(color);
        paint.anti_alias = true;
        let stroke = Stroke {
            width,
            line_cap: LineCap::Round,
            ..Stroke::default()
        };
        pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
}

fn draw_arrowhead(pixmap: &mut Pixmap, x0: f32, y0: f32, x1: f32, y1: f32, arm: f32, color: Color) {
    let dx = x1 - x0;
    let dy = y1 - y0;
    let len = (dx * dx + dy * dy).sqrt();
    if len < 1e-4 {
        return;
    }
    let ux = dx / len;
    let uy = dy / len;
    // Rotate ±145 degrees from forward vector
    let cos_a = -0.819_152f32;
    let sin_a = 0.573_576f32;
    let lx = x1 + (ux * cos_a - uy * sin_a) * arm;
    let ly = y1 + (ux * sin_a + uy * cos_a) * arm;
    let rx = x1 + (ux * cos_a + uy * sin_a) * arm;
    let ry = y1 + (-ux * sin_a + uy * cos_a) * arm;

    let mut pb = PathBuilder::new();
    pb.move_to(lx, ly);
    pb.line_to(x1, y1);
    pb.line_to(rx, ry);
    if let Some(path) = pb.finish() {
        let mut paint = Paint::default();
        paint.set_color(color);
        paint.anti_alias = true;
        let stroke = Stroke {
            width: 1.5,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Stroke::default()
        };
        pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
}

fn measure_text(text: &str, size_px: f32) -> f32 {
    let f = font().as_scaled(PxScale::from(size_px));
    let mut x = 0.0f32;
    let mut prev = None;
    for ch in text.chars() {
        let gid = f.glyph_id(ch);
        if let Some(p) = prev {
            x += f.kern(p, gid);
        }
        x += f.h_advance(gid);
        prev = Some(gid);
    }
    x
}

fn draw_text_with_shadow(
    pixmap: &mut Pixmap,
    text: &str,
    x: f32,
    y: f32,
    size_px: f32,
    rgb: (u8, u8, u8),
    dark_mode: bool,
) {
    let shadow = if dark_mode {
        (0, 0, 0)
    } else {
        (255, 255, 255)
    };
    draw_text_raw(pixmap, text, x + 1.0, y + 1.0, size_px, shadow, 190);
    draw_text_raw(pixmap, text, x, y, size_px, rgb, 255);
}

fn draw_text_raw(
    pixmap: &mut Pixmap,
    text: &str,
    start_x: f32,
    baseline_y: f32,
    size_px: f32,
    rgb: (u8, u8, u8),
    alpha_scale: u8,
) {
    let f = font();
    let scaled = f.as_scaled(PxScale::from(size_px));
    let pw = pixmap.width() as i32;
    let ph = pixmap.height() as i32;
    let pixels = pixmap.pixels_mut();

    let mut caret_x = start_x;
    let mut prev = None;
    for ch in text.chars() {
        let gid = scaled.glyph_id(ch);
        if let Some(p) = prev {
            caret_x += scaled.kern(p, gid);
        }
        let glyph = gid
            .with_scale_and_position(PxScale::from(size_px), ab_glyph::point(caret_x, baseline_y));
        if let Some(outlined) = f.outline_glyph(glyph) {
            let bounds = outlined.px_bounds();
            let ox = bounds.min.x.floor() as i32;
            let oy = bounds.min.y.floor() as i32;
            outlined.draw(|gx, gy, cov| {
                let px = ox + gx as i32;
                let py = oy + gy as i32;
                if px < 0 || py < 0 || px >= pw || py >= ph {
                    return;
                }
                let a = (cov * f32::from(alpha_scale)).round().clamp(0.0, 255.0) as u32;
                if a == 0 {
                    return;
                }
                let idx = (py as usize) * (pw as usize) + (px as usize);
                let dst = pixels[idx];
                let inv_a = 255 - a;
                let out_r = (u32::from(rgb.0) * a + u32::from(dst.red()) * inv_a) / 255;
                let out_g = (u32::from(rgb.1) * a + u32::from(dst.green()) * inv_a) / 255;
                let out_b = (u32::from(rgb.2) * a + u32::from(dst.blue()) * inv_a) / 255;
                let out_a = (a + (u32::from(dst.alpha()) * inv_a) / 255).min(255);
                if let Some(pm) = tiny_skia::PremultipliedColorU8::from_rgba(
                    out_r.min(out_a) as u8,
                    out_g.min(out_a) as u8,
                    out_b.min(out_a) as u8,
                    out_a as u8,
                ) {
                    pixels[idx] = pm;
                }
            });
        }
        caret_x += scaled.h_advance(gid);
        prev = Some(gid);
    }
}

pub fn format_timestamp_ms(ms: f64) -> String {
    let total_ms = ms.max(0.0).round() as u64;
    let mins = total_ms / 60_000;
    let secs = (total_ms % 60_000) / 1000;
    let rem = total_ms % 1000;
    format!("{mins:02}:{secs:02}.{rem:03}")
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}
