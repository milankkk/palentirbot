//! Thread-safe `.osu` beatmap parser with accurate slider curves, ticks,
//! mod scaling (HR/EZ/DT/NC/HT), and Format v3–v14 stack leniency.

use serde::Serialize;

pub const PLAYFIELD_WIDTH: f32 = 512.0;
pub const PLAYFIELD_HEIGHT: f32 = 384.0;

pub const MOD_EZ: u32 = 1 << 1;
pub const MOD_HR: u32 = 1 << 4;
pub const MOD_DT: u32 = 1 << 6;
pub const MOD_HT: u32 = 1 << 8;
pub const MOD_NC: u32 = 1 << 9;

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Point {
    pub x: f32,
    pub y: f32,
}

impl Point {
    #[inline]
    pub const fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }

    #[inline]
    pub fn dist(self, other: Self) -> f32 {
        let dx = self.x - other.x;
        let dy = self.y - other.y;
        (dx * dx + dy * dy).sqrt()
    }

    #[inline]
    pub fn dist_sq(self, other: Self) -> f32 {
        let dx = self.x - other.x;
        let dy = self.y - other.y;
        dx * dx + dy * dy
    }

    #[inline]
    pub fn lerp(self, other: Self, t: f32) -> Self {
        Self {
            x: self.x + (other.x - self.x) * t,
            y: self.y + (other.y - self.y) * t,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct TimingPoint {
    pub time: f64,
    pub beat_length: f64,
    pub uninherited: bool,
    pub sample_set: u8,
    pub volume: u8,
}

#[derive(Clone, Debug, Serialize)]
pub struct BreakPeriod {
    pub start: f64,
    pub end: f64,
}

#[derive(Clone, Debug, Serialize)]
pub struct SliderTick {
    pub time: f64,
    pub x: f32,
    pub y: f32,
    pub is_repeat: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HitObjectKind {
    Circle,
    Slider,
    Spinner,
}

#[derive(Clone, Debug, Serialize)]
pub struct HitObject {
    pub index: usize,
    pub kind: HitObjectKind,
    pub x: f32,
    pub y: f32,
    pub end_x: f32,
    pub end_y: f32,
    pub start_time: f64,
    pub end_time: f64,
    pub combo_number: u32,
    pub combo_color_idx: u8,
    pub new_combo: bool,
    pub stack_height: i32,
    pub slides: u32,
    pub pixel_length: f64,
    /// Resampled slider curve points in final (post-stack, post-HR) osu! coordinates.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub curve: Vec<Point>,
    /// Cumulative arc length at each point in `curve` (same length as `curve`).
    #[serde(skip)]
    pub curve_cum_len: Vec<f32>,
    /// Slider ticks and repeat points (excluding head & final end).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ticks: Vec<SliderTick>,
    /// Hit sound bitmask (2=whistle, 4=finish, 8=clap; normal is always implied).
    pub hit_sound: u8,
    /// Primary sample set (1=normal, 2=soft, 3=drum).
    pub sample_set: u8,
    /// Addition sample set (1=normal, 2=soft, 3=drum).
    pub addition_set: u8,
    /// Sample volume 1..=100.
    pub sample_volume: u8,
    /// Per-edge slider hitsound bitmasks (head, repeats..., tail).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub edge_sounds: Vec<u8>,
}

impl HitObject {
    /// Sample position along slider at progress `u` in `0.0..=1.0` (single span forward).
    pub fn slider_pos_at_progress(&self, u: f32) -> Point {
        if self.curve.is_empty() {
            return Point::new(self.x, self.y);
        }
        if self.curve.len() == 1 || self.curve_cum_len.len() != self.curve.len() {
            return self.curve[0];
        }
        let u = u.clamp(0.0, 1.0);
        let total = *self.curve_cum_len.last().unwrap_or(&0.0);
        if total <= 1e-4 {
            return self.curve[0];
        }
        let target = u * total;
        let idx = self
            .curve_cum_len
            .partition_point(|&d| d < target)
            .clamp(1, self.curve.len() - 1);
        let d0 = self.curve_cum_len[idx - 1];
        let d1 = self.curve_cum_len[idx];
        let frac = if (d1 - d0).abs() > 1e-5 {
            ((target - d0) / (d1 - d0)).clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.curve[idx - 1].lerp(self.curve[idx], frac)
    }

    /// Sample sliderball position at timestamp `time_ms` (handles multiple reverse spans).
    pub fn slider_pos_at_time(&self, time_ms: f64) -> Point {
        if !matches!(self.kind, HitObjectKind::Slider) || self.slides == 0 {
            return Point::new(self.x, self.y);
        }
        let total_dur = (self.end_time - self.start_time).max(1.0);
        let span_dur = total_dur / f64::from(self.slides);
        let elapsed = (time_ms - self.start_time).clamp(0.0, total_dur);
        let raw_span = (elapsed / span_dur).floor() as u32;
        let span = raw_span.min(self.slides.saturating_sub(1));
        let mut frac = ((elapsed - f64::from(span) * span_dur) / span_dur).clamp(0.0, 1.0) as f32;
        if span % 2 == 1 {
            frac = 1.0 - frac;
        }
        self.slider_pos_at_progress(frac)
    }
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct ParsedBeatmap {
    pub format_version: i32,
    pub audio_filename: String,
    pub background_filename: Option<String>,
    pub stack_leniency: f64,
    pub title: String,
    pub artist: String,
    pub creator: String,
    pub version: String,
    pub beatmap_id: u32,
    pub beatmapset_id: u32,
    pub hp: f64,
    pub cs: f64,
    pub od: f64,
    pub ar: f64,
    pub slider_multiplier: f64,
    pub slider_tick_rate: f64,
    pub radius: f32,
    pub preempt_ms: f64,
    pub fade_in_ms: f64,
    pub hit_window_300: f64,
    pub hit_window_100: f64,
    pub hit_window_50: f64,
    pub clock_rate: f64,
    pub combo_colors: Vec<[u8; 3]>,
    pub breaks: Vec<BreakPeriod>,
    pub timing_points: Vec<TimingPoint>,
    pub objects: Vec<HitObject>,
}

use super::lazer::{LazerRulesetConfig, MirrorAxis};

impl ParsedBeatmap {
    #[allow(dead_code)]
    pub fn parse(osu_bytes: &[u8], mods: u32) -> eyre::Result<Self> {
        let cfg = LazerRulesetConfig::stable(mods);
        Self::parse_with_lazer(osu_bytes, mods, &cfg)
    }

    pub fn parse_with_lazer(
        osu_bytes: &[u8],
        mods: u32,
        lazer: &LazerRulesetConfig,
    ) -> eyre::Result<Self> {
        let text = String::from_utf8_lossy(osu_bytes);
        let mut format_version = 14i32;
        let mut audio_filename = String::new();
        let mut background_filename: Option<String> = None;
        let mut default_sample_set: u8 = 1; // 1=Normal, 2=Soft, 3=Drum
        let mut stack_leniency: f64 = 0.7;
        let mut title = String::new();
        let mut artist = String::new();
        let mut creator = String::new();
        let mut version = String::new();
        let mut beatmap_id: u32 = 0;
        let mut beatmapset_id: u32 = 0;
        let mut hp: f64 = 5.0;
        let mut cs: f64 = 5.0;
        let mut od: f64 = 5.0;
        let mut ar: Option<f64> = None;
        let mut slider_multiplier: f64 = 1.4;
        let mut slider_tick_rate: f64 = 1.0;
        let mut combo_colors: Vec<[u8; 3]> = Vec::new();
        let mut breaks: Vec<BreakPeriod> = Vec::new();
        let mut timing_points: Vec<TimingPoint> = Vec::new();
        let mut raw_objects: Vec<String> = Vec::new();

        let mut section = "";
        for raw_line in text.lines() {
            let line = raw_line.trim().trim_start_matches('\u{feff}');
            if line.is_empty() || line.starts_with("//") {
                continue;
            }
            if let Some(ver_str) = line.strip_prefix("osu file format v") {
                if let Ok(v) = ver_str.trim().parse::<i32>() {
                    format_version = v;
                }
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                section = &line[1..line.len() - 1];
                continue;
            }

            match section {
                "General" => {
                    if let Some((k, v)) = split_kv(line) {
                        match k {
                            "AudioFilename" => audio_filename = v.to_owned(),
                            "SampleSet" => {
                                default_sample_set = match v.trim().to_ascii_lowercase().as_str() {
                                    "soft" => 2,
                                    "drum" => 3,
                                    _ => 1,
                                };
                            }
                            "StackLeniency" => {
                                if let Ok(sl) = v.parse::<f64>() {
                                    if sl.is_finite() {
                                        stack_leniency = sl.clamp(0.0, 1.0);
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                "Metadata" => {
                    if let Some((k, v)) = split_kv(line) {
                        match k {
                            "Title" => title = v.to_owned(),
                            "Artist" => artist = v.to_owned(),
                            "Creator" => creator = v.to_owned(),
                            "Version" => version = v.to_owned(),
                            "BeatmapID" => beatmap_id = v.parse().unwrap_or(0),
                            "BeatmapSetID" => beatmapset_id = v.parse().unwrap_or(0),
                            _ => {}
                        }
                    }
                }
                "Difficulty" => {
                    if let Some((k, v)) = split_kv(line) {
                        if let Ok(val) = v.parse::<f64>() {
                            if val.is_finite() {
                                match k {
                                    "HPDrainRate" => hp = val.clamp(0.0, 11.0),
                                    "CircleSize" => cs = val.clamp(0.0, 11.0),
                                    "OverallDifficulty" => od = val.clamp(0.0, 11.0),
                                    "ApproachRate" => ar = Some(val.clamp(0.0, 11.0)),
                                    "SliderMultiplier" => slider_multiplier = val.clamp(0.1, 100.0),
                                    "SliderTickRate" => slider_tick_rate = val.clamp(0.1, 100.0),
                                    _ => {}
                                }
                            }
                        }
                    }
                }
                "Events" => {
                    let parts: Vec<&str> = line.split(',').collect();
                    if parts.len() >= 3 {
                        let ev_type = parts[0].trim();
                        if (ev_type == "0" || ev_type.eq_ignore_ascii_case("Background"))
                            && background_filename.is_none()
                        {
                            let fname = parts[2].trim().trim_matches('"');
                            if !fname.is_empty() && !fname.contains("..") {
                                background_filename = Some(fname.to_owned());
                            }
                        } else if ev_type == "2" || ev_type.eq_ignore_ascii_case("Break") {
                            if let (Ok(s), Ok(e)) =
                                (parts[1].trim().parse::<f64>(), parts[2].trim().parse::<f64>())
                            {
                                if s.is_finite() && e.is_finite() && e > s {
                                    breaks.push(BreakPeriod { start: s, end: e });
                                }
                            }
                        }
                    }
                }
                "TimingPoints" => {
                    let parts: Vec<&str> = line.split(',').collect();
                    if parts.len() >= 2 {
                        if let (Ok(time), Ok(bl)) =
                            (parts[0].trim().parse::<f64>(), parts[1].trim().parse::<f64>())
                        {
                            if time.is_finite() && bl.is_finite() && bl != 0.0 {
                                let uninherited = if parts.len() >= 7 {
                                    parts[6].trim() != "0" && bl > 0.0
                                } else {
                                    bl > 0.0
                                };
                                let sample_set = parts
                                    .get(3)
                                    .and_then(|s| s.trim().parse::<u8>().ok())
                                    .filter(|&v| v <= 3)
                                    .unwrap_or(0);
                                let volume = parts
                                    .get(5)
                                    .and_then(|s| s.trim().parse::<u8>().ok())
                                    .map_or(100, |v| v.clamp(1, 100));
                                timing_points.push(TimingPoint {
                                    time,
                                    beat_length: bl,
                                    uninherited,
                                    sample_set,
                                    volume,
                                });
                            }
                        }
                    }
                }
                "Colours" => {
                    if let Some((k, v)) = split_kv(line) {
                        if k.starts_with("Combo") {
                            let rgb: Vec<u8> = v
                                .split(',')
                                .filter_map(|p| p.trim().parse::<u8>().ok())
                                .collect();
                            if rgb.len() >= 3 {
                                combo_colors.push([rgb[0], rgb[1], rgb[2]]);
                            }
                        }
                    }
                }
                "HitObjects" => {
                    raw_objects.push(line.to_owned());
                }
                _ => {}
            }
        }

        if combo_colors.is_empty() {
            combo_colors = vec![
                [136, 192, 208],
                [163, 190, 140],
                [235, 203, 139],
                [180, 142, 173],
            ];
        }

        timing_points.sort_by(|a, b| {
            a.time
                .total_cmp(&b.time)
                .then_with(|| b.uninherited.cmp(&a.uninherited))
        });

        let is_hr = (mods & MOD_HR) != 0;
        let is_ez = (mods & MOD_EZ) != 0;
        let is_dt = (mods & (MOD_DT | MOD_NC)) != 0;
        let is_ht = (mods & MOD_HT) != 0;
        let clock_rate = if let Some(custom) = lazer.custom_speed_rate {
            custom.clamp(0.25, 4.0)
        } else if is_dt {
            1.5
        } else if is_ht {
            0.75
        } else {
            1.0
        };

        let mut base_ar = ar.unwrap_or(od);
        if is_hr {
            cs = (cs * 1.3).min(10.0);
            base_ar = (base_ar * 1.4).min(10.0);
            od = (od * 1.4).min(10.0);
            hp = (hp * 1.4).min(10.0);
        } else if is_ez {
            cs *= 0.5;
            base_ar *= 0.5;
            od *= 0.5;
            hp *= 0.5;
        }
        // Apply osu!lazer Difficulty Adjust (DA) overrides if present
        if let Some(v) = lazer.da_cs {
            cs = v.clamp(0.0, 11.0);
        }
        if let Some(v) = lazer.da_ar {
            base_ar = v.clamp(0.0, 11.0);
        }
        if let Some(v) = lazer.da_od {
            od = v.clamp(0.0, 11.0);
        }
        if let Some(v) = lazer.da_hp {
            hp = v.clamp(0.0, 11.0);
        }

        let radius = (54.4 - 4.48 * cs as f32).max(4.0);
        let preempt_ms = if base_ar < 5.0 {
            1800.0 - 120.0 * base_ar
        } else {
            1950.0 - 150.0 * base_ar
        };
        let fade_in_ms = if base_ar < 5.0 {
            1200.0 - 80.0 * base_ar
        } else {
            1300.0 - 100.0 * base_ar
        };

        // osu!lazer uses exact unrounded floating hit windows (80/140/200 - 6/8/10*OD),
        // while osu!stable uses integer-truncated windows (79.5/139.5/199.5 - 6/8/10*OD).
        let (hit_window_300, hit_window_100, hit_window_50) = if lazer.is_lazer {
            (
                (80.0 - 6.0 * od).max(1.0),
                (140.0 - 8.0 * od).max(1.0),
                (200.0 - 10.0 * od).max(1.0),
            )
        } else {
            (
                (79.5 - 6.0 * od).max(1.0),
                (139.5 - 8.0 * od).max(1.0),
                (199.5 - 10.0 * od).max(1.0),
            )
        };

        let mut objects = Vec::with_capacity(raw_objects.len());
        let color_count = combo_colors.len().max(1);
        let mut combo_num: u32 = 0;
        let mut color_idx: usize = 0;

        for raw in &raw_objects {
            let parts: Vec<&str> = raw.split(',').collect();
            if parts.len() < 5 {
                continue;
            }
            let Ok(x) = parts[0].trim().parse::<f32>() else {
                continue;
            };
            let Ok(y) = parts[1].trim().parse::<f32>() else {
                continue;
            };
            let Ok(start_time) = parts[2].trim().parse::<f64>() else {
                continue;
            };
            if !x.is_finite() || !y.is_finite() || !start_time.is_finite() {
                continue;
            }
            let x = x.clamp(-10_000.0, 10_000.0);
            let y = y.clamp(-10_000.0, 10_000.0);
            let start_time = start_time.clamp(-1e9, 1e9);
            let Ok(obj_type) = parts[3].trim().parse::<u32>() else {
                continue;
            };

            let new_combo = (obj_type & 4) != 0 || objects.is_empty();
            let color_skip = ((obj_type >> 4) & 7) as usize;
            if new_combo {
                combo_num = 1;
                if !objects.is_empty() {
                    color_idx = (color_idx + 1 + color_skip) % color_count;
                }
            } else {
                combo_num += 1;
            }

            let hit_sound = parts
                .get(4)
                .and_then(|s| s.trim().parse::<u8>().ok())
                .unwrap_or(0);
            let (tp_sample_set, tp_volume) =
                sample_timing_at(&timing_points, start_time, default_sample_set);
            let index = objects.len();

            if (obj_type & 8) != 0 {
                // Spinner
                let end_time = parts
                    .get(5)
                    .and_then(|s| s.trim().parse::<f64>().ok())
                    .filter(|v| v.is_finite())
                    .map(|v| v.clamp(-1e9, 1e9))
                    .unwrap_or(start_time + 1000.0)
                    .max(start_time);
                let (sample_set, addition_set, sample_volume) =
                    parse_hit_sample(parts.get(6).copied(), tp_sample_set, tp_volume);
                objects.push(HitObject {
                    index,
                    kind: HitObjectKind::Spinner,
                    x: PLAYFIELD_WIDTH / 2.0,
                    y: PLAYFIELD_HEIGHT / 2.0,
                    end_x: PLAYFIELD_WIDTH / 2.0,
                    end_y: PLAYFIELD_HEIGHT / 2.0,
                    start_time,
                    end_time,
                    combo_number: 0,
                    combo_color_idx: color_idx as u8,
                    new_combo,
                    stack_height: 0,
                    slides: 1,
                    pixel_length: 0.0,
                    curve: Vec::new(),
                    curve_cum_len: Vec::new(),
                    ticks: Vec::new(),
                    hit_sound,
                    sample_set,
                    addition_set,
                    sample_volume,
                    edge_sounds: Vec::new(),
                });
            } else if (obj_type & 2) != 0 && parts.len() >= 8 {
                // Slider
                let curve_field = parts[5].trim();
                let slides = parts[6].trim().parse::<u32>().unwrap_or(1).clamp(1, 256);
                let pixel_length = parts[7]
                    .trim()
                    .parse::<f64>()
                    .ok()
                    .filter(|v| v.is_finite())
                    .unwrap_or(100.0)
                    .clamp(1.0, 200_000.0);

                let (beat_len, sv_mult) = timing_at(&timing_points, start_time);
                let px_per_beat = (slider_multiplier * 100.0 * sv_mult).max(1.0);
                let span_dur = ((pixel_length / px_per_beat) * beat_len).max(1.0);
                let end_time = start_time + span_dur * f64::from(slides);

                let edge_sounds: Vec<u8> = parts
                    .get(8)
                    .map(|s| {
                        s.trim()
                            .split('|')
                            .filter_map(|p| p.trim().parse::<u8>().ok())
                            .collect()
                    })
                    .unwrap_or_default();
                let (sample_set, addition_set, sample_volume) =
                    parse_hit_sample(parts.get(10).copied(), tp_sample_set, tp_volume);

                let (curve, curve_cum_len) = build_slider_curve(Point::new(x, y), curve_field, pixel_length as f32);
                let curve_end = curve.last().copied().unwrap_or(Point::new(x, y));
                let end_pt = if slides % 2 == 1 {
                    curve_end
                } else {
                    Point::new(x, y)
                };

                let mut obj = HitObject {
                    index,
                    kind: HitObjectKind::Slider,
                    x,
                    y,
                    end_x: end_pt.x,
                    end_y: end_pt.y,
                    start_time,
                    end_time,
                    combo_number: combo_num,
                    combo_color_idx: color_idx as u8,
                    new_combo,
                    stack_height: 0,
                    slides,
                    pixel_length,
                    curve,
                    curve_cum_len,
                    ticks: Vec::new(),
                    hit_sound: edge_sounds.first().copied().unwrap_or(hit_sound),
                    sample_set,
                    addition_set,
                    sample_volume,
                    edge_sounds,
                };

                // Compute slider ticks & repeat points
                let tick_dist = (px_per_beat / slider_tick_rate).max(1.0);
                let min_dist_from_end = (px_per_beat / beat_len) * 10.0;
                'span_loop: for span in 0..slides {
                    let span_start = start_time + f64::from(span) * span_dur;
                    let mut d = tick_dist;
                    while d < pixel_length - min_dist_from_end {
                        if obj.ticks.len() >= 256 {
                            break 'span_loop;
                        }
                        let frac = d / pixel_length;
                        let u = frac as f32;
                        let time_frac = if span % 2 == 1 { 1.0 - frac } else { frac };
                        let tick_time = span_start + time_frac * span_dur;
                        let pt = obj.slider_pos_at_progress(u);
                        obj.ticks.push(SliderTick {
                            time: tick_time,
                            x: pt.x,
                            y: pt.y,
                            is_repeat: false,
                        });
                        d += tick_dist;
                    }
                    if span + 1 < slides {
                        if obj.ticks.len() >= 256 {
                            break 'span_loop;
                        }
                        let rep_time = start_time + f64::from(span + 1) * span_dur;
                        let u = if span % 2 == 0 { 1.0 } else { 0.0 };
                        let pt = obj.slider_pos_at_progress(u);
                        obj.ticks.push(SliderTick {
                            time: rep_time,
                            x: pt.x,
                            y: pt.y,
                            is_repeat: true,
                        });
                    }
                }
                obj.ticks.sort_by(|a, b| a.time.total_cmp(&b.time));
                objects.push(obj);
            } else {
                // Hit circle
                let (sample_set, addition_set, sample_volume) =
                    parse_hit_sample(parts.get(5).copied(), tp_sample_set, tp_volume);
                objects.push(HitObject {
                    index,
                    kind: HitObjectKind::Circle,
                    x,
                    y,
                    end_x: x,
                    end_y: y,
                    start_time,
                    end_time: start_time,
                    combo_number: combo_num,
                    combo_color_idx: color_idx as u8,
                    new_combo,
                    stack_height: 0,
                    slides: 1,
                    pixel_length: 0.0,
                    curve: Vec::new(),
                    curve_cum_len: Vec::new(),
                    ticks: Vec::new(),
                    hit_sound,
                    sample_set,
                    addition_set,
                    sample_volume,
                    edge_sounds: Vec::new(),
                });
            }
        }

        objects.sort_by(|a, b| a.start_time.total_cmp(&b.start_time));
        for (i, obj) in objects.iter_mut().enumerate() {
            obj.index = i;
        }

        // Reflect coordinates for HR / Mirror FIRST, then apply stacking so stack offsets
        // always point up-left (-s, -s) in post-reflection space (matching osu! and rosu-pp).
        let flip_y = is_hr
            ^ matches!(
                lazer.mirror_axis,
                Some(MirrorAxis::Vertical | MirrorAxis::Both)
            );
        let flip_x = matches!(
            lazer.mirror_axis,
            Some(MirrorAxis::Horizontal | MirrorAxis::Both)
        );
        if flip_y || flip_x {
            for obj in &mut objects {
                if matches!(obj.kind, HitObjectKind::Spinner) {
                    continue;
                }
                if flip_x {
                    obj.x = PLAYFIELD_WIDTH - obj.x;
                    obj.end_x = PLAYFIELD_WIDTH - obj.end_x;
                    for pt in &mut obj.curve {
                        pt.x = PLAYFIELD_WIDTH - pt.x;
                    }
                    for tick in &mut obj.ticks {
                        tick.x = PLAYFIELD_WIDTH - tick.x;
                    }
                }
                if flip_y {
                    obj.y = PLAYFIELD_HEIGHT - obj.y;
                    obj.end_y = PLAYFIELD_HEIGHT - obj.end_y;
                    for pt in &mut obj.curve {
                        pt.y = PLAYFIELD_HEIGHT - pt.y;
                    }
                    for tick in &mut obj.ticks {
                        tick.y = PLAYFIELD_HEIGHT - tick.y;
                    }
                }
            }
        }

        apply_stacking(&mut objects, format_version, preempt_ms, stack_leniency, radius);

        Ok(Self {
            format_version,
            audio_filename,
            background_filename,
            stack_leniency,
            title,
            artist,
            creator,
            version,
            beatmap_id,
            beatmapset_id,
            hp,
            cs,
            od,
            ar: base_ar,
            slider_multiplier,
            slider_tick_rate,
            radius,
            preempt_ms,
            fade_in_ms,
            hit_window_300,
            hit_window_100,
            hit_window_50,
            clock_rate,
            combo_colors,
            breaks,
            timing_points,
            objects,
        })
    }
}

fn split_kv(line: &str) -> Option<(&str, &str)> {
    let (k, v) = line.split_once(':')?;
    Some((k.trim(), v.trim()))
}

fn timing_at(points: &[TimingPoint], time: f64) -> (f64, f64) {
    let mut beat_length = 600.0;
    let mut sv_mult = 1.0;
    let mut found_red = false;

    for tp in points {
        if tp.time > time + 1e-6 {
            break;
        }
        if tp.uninherited && tp.beat_length > 0.0 {
            beat_length = tp.beat_length;
            sv_mult = 1.0;
            found_red = true;
        } else if !tp.uninherited && tp.beat_length < 0.0 {
            sv_mult = (-100.0 / tp.beat_length).clamp(0.1, 10.0);
        }
    }

    if !found_red {
        if let Some(first_red) = points.iter().find(|tp| tp.uninherited && tp.beat_length > 0.0) {
            beat_length = first_red.beat_length;
        }
    }

    (beat_length.clamp(1.0, 60_000.0), sv_mult)
}

fn sample_timing_at(points: &[TimingPoint], time: f64, default_set: u8) -> (u8, u8) {
    let mut sample_set = default_set;
    let mut volume = 100u8;
    for tp in points {
        if tp.time > time + 1e-6 {
            break;
        }
        if tp.sample_set > 0 {
            sample_set = tp.sample_set;
        }
        if tp.volume > 0 {
            volume = tp.volume;
        }
    }
    (sample_set, volume)
}

fn parse_hit_sample(raw: Option<&str>, tp_set: u8, tp_vol: u8) -> (u8, u8, u8) {
    let Some(s) = raw else {
        return (tp_set, tp_set, tp_vol);
    };
    let parts: Vec<&str> = s.trim().split(':').collect();
    let normal = parts
        .first()
        .and_then(|p| p.trim().parse::<u8>().ok())
        .filter(|&v| (1..=3).contains(&v))
        .unwrap_or(tp_set);
    let addition = parts
        .get(1)
        .and_then(|p| p.trim().parse::<u8>().ok())
        .filter(|&v| (1..=3).contains(&v))
        .unwrap_or(normal);
    let vol = parts
        .get(3)
        .and_then(|p| p.trim().parse::<u8>().ok())
        .filter(|&v| v > 0)
        .map_or(tp_vol, |v| v.clamp(1, 100));
    (normal, addition, vol)
}

fn apply_stacking(
    objects: &mut [HitObject],
    format_version: i32,
    preempt_ms: f64,
    stack_leniency: f64,
    radius: f32,
) {
    const STACK_DISTANCE: f32 = 3.0;
    let len = objects.len();
    if len < 2 {
        return;
    }
    let stack_threshold = preempt_ms * stack_leniency;

    if format_version >= 6 {
        let mut extended_end = len - 1;
        for i in (1..len).rev() {
            if objects[i].stack_height != 0 || matches!(objects[i].kind, HitObjectKind::Spinner) {
                continue;
            }
            let mut n = i;
            if matches!(objects[n].kind, HitObjectKind::Circle) {
                let mut j = n;
                while j > 0 {
                    j -= 1;
                    if matches!(objects[j].kind, HitObjectKind::Spinner) {
                        continue;
                    }
                    if objects[n].start_time - objects[j].end_time > stack_threshold {
                        break;
                    }
                    let obj_n_pos = Point::new(objects[n].x, objects[n].y);
                    let obj_j_end = Point::new(objects[j].end_x, objects[j].end_y);
                    let obj_j_pos = Point::new(objects[j].x, objects[j].y);

                    if matches!(objects[j].kind, HitObjectKind::Slider)
                        && obj_j_end.dist(obj_n_pos) < STACK_DISTANCE
                    {
                        let offset = objects[n].stack_height - objects[j].stack_height + 1;
                        for obj_k in &mut objects[(j + 1)..=i] {
                            let obj_k_pos = Point::new(obj_k.x, obj_k.y);
                            if obj_j_end.dist(obj_k_pos) < STACK_DISTANCE {
                                obj_k.stack_height -= offset;
                            }
                        }
                        break;
                    }
                    if obj_j_pos.dist(obj_n_pos) < STACK_DISTANCE {
                        objects[j].stack_height = objects[n].stack_height + 1;
                        n = j;
                    }
                }
            } else if matches!(objects[n].kind, HitObjectKind::Slider) {
                let mut j = n;
                while j > 0 {
                    j -= 1;
                    if matches!(objects[j].kind, HitObjectKind::Spinner) {
                        continue;
                    }
                    if objects[n].start_time - objects[j].start_time > stack_threshold {
                        break;
                    }
                    let obj_n_pos = Point::new(objects[n].x, objects[n].y);
                    let obj_j_end = Point::new(objects[j].end_x, objects[j].end_y);
                    if obj_j_end.dist(obj_n_pos) < STACK_DISTANCE {
                        objects[j].stack_height = objects[n].stack_height + 1;
                        n = j;
                    }
                }
            }
            if extended_end > 0 {
                extended_end = i - 1;
            }
        }
    } else {
        // Legacy forward stacking (Format < 6)
        for i in 0..len {
            if objects[i].stack_height != 0 || matches!(objects[i].kind, HitObjectKind::Spinner) {
                continue;
            }
            let mut stack = 0;
            let mut prev_time = objects[i].end_time;
            let base_pos = Point::new(objects[i].x, objects[i].y);
            let base_end = Point::new(objects[i].end_x, objects[i].end_y);
            let is_slider = matches!(objects[i].kind, HitObjectKind::Slider);

            for obj_j in &mut objects[(i + 1)..len] {
                if obj_j.stack_height != 0 || matches!(obj_j.kind, HitObjectKind::Spinner) {
                    continue;
                }
                if obj_j.start_time - prev_time > stack_threshold {
                    break;
                }
                let pos_j = Point::new(obj_j.x, obj_j.y);
                let matches_stack = pos_j.dist(base_pos) < STACK_DISTANCE
                    || (is_slider && pos_j.dist(base_end) < STACK_DISTANCE);
                if matches_stack {
                    stack += 1;
                    obj_j.stack_height = stack;
                    prev_time = obj_j.end_time;
                }
            }
        }
    }

    let stack_offset = radius / 10.0;
    for obj in objects.iter_mut() {
        if obj.stack_height == 0 || matches!(obj.kind, HitObjectKind::Spinner) {
            continue;
        }
        let delta = -(obj.stack_height as f32) * stack_offset;
        obj.x += delta;
        obj.y += delta;
        obj.end_x += delta;
        obj.end_y += delta;
        for pt in &mut obj.curve {
            pt.x += delta;
            pt.y += delta;
        }
        for tick in &mut obj.ticks {
            tick.x += delta;
            tick.y += delta;
        }
    }
}

fn build_slider_curve(start: Point, curve_field: &str, pixel_length: f32) -> (Vec<Point>, Vec<f32>) {
    let mut parts = curve_field.split('|');
    let curve_type = parts.next().unwrap_or("L");
    let mut control_pts = Vec::with_capacity(8);
    control_pts.push(start);
    const MAX_SLIDER_CONTROL_PTS: usize = 2048;
    for tok in parts {
        if control_pts.len() >= MAX_SLIDER_CONTROL_PTS {
            break;
        }
        if let Some((xs, ys)) = tok.split_once(':') {
            if let (Ok(px), Ok(py)) = (xs.trim().parse::<f32>(), ys.trim().parse::<f32>()) {
                if px.is_finite() && py.is_finite() {
                    control_pts.push(Point::new(
                        px.clamp(-10_000.0, 10_000.0),
                        py.clamp(-10_000.0, 10_000.0),
                    ));
                }
            }
        }
    }

    if control_pts.len() < 2 {
        return (vec![start], vec![0.0]);
    }

    let raw_poly: Vec<Point> = match curve_type {
        "P" if control_pts.len() == 3 => {
            if let Some(arc) = eval_perfect_circle(control_pts[0], control_pts[1], control_pts[2]) {
                arc
            } else {
                eval_bezier_segments(&control_pts)
            }
        }
        "L" => control_pts,
        "C" => eval_catmull(&control_pts),
        _ => eval_bezier_segments(&control_pts),
    };

    resample_polyline(&raw_poly, pixel_length.max(1.0))
}

const MAX_POLYLINE_POINTS: usize = 16_384;

fn eval_bezier_segments(points: &[Point]) -> Vec<Point> {
    let mut out = Vec::new();
    let mut seg_start = 0usize;
    for i in 1..points.len() {
        if out.len() >= MAX_POLYLINE_POINTS {
            break;
        }
        let is_red = points[i].dist_sq(points[i - 1]) < 1e-4;
        if is_red {
            append_bezier_piece(&points[seg_start..i], &mut out);
            seg_start = i;
        }
    }
    if out.len() < MAX_POLYLINE_POINTS {
        append_bezier_piece(&points[seg_start..], &mut out);
    }
    if out.is_empty() {
        out.push(points[0]);
    }
    out
}

fn append_bezier_piece(ctrl: &[Point], out: &mut Vec<Point>) {
    if ctrl.is_empty() || out.len() >= MAX_POLYLINE_POINTS {
        return;
    }
    if ctrl.len() == 1 {
        push_dedup(out, ctrl[0]);
        return;
    }
    if ctrl.len() == 2 || ctrl.len() > 64 {
        // Linear or pathological high-degree aspire slider: connect control polyline directly
        for &p in ctrl {
            push_dedup(out, p);
        }
        return;
    }
    let mut approx_len = 0.0f32;
    for w in ctrl.windows(2) {
        approx_len += w[0].dist(w[1]);
    }
    let steps = ((approx_len / 5.0).ceil() as usize).clamp(8, 128);
    let mut scratch = vec![Point::new(0.0, 0.0); ctrl.len()];
    for s in 0..=steps {
        let t = s as f32 / steps as f32;
        scratch.copy_from_slice(ctrl);
        for level in (1..ctrl.len()).rev() {
            for k in 0..level {
                scratch[k] = scratch[k].lerp(scratch[k + 1], t);
            }
        }
        push_dedup(out, scratch[0]);
    }
}

fn eval_perfect_circle(a: Point, b: Point, c: Point) -> Option<Vec<Point>> {
    let d = 2.0 * (a.x * (b.y - c.y) + b.x * (c.y - a.y) + c.x * (a.y - b.y));
    if d.abs() < 1e-3 {
        return None;
    }
    let a2 = a.x * a.x + a.y * a.y;
    let b2 = b.x * b.x + b.y * b.y;
    let c2 = c.x * c.x + c.y * c.y;
    let ux = (a2 * (b.y - c.y) + b2 * (c.y - a.y) + c2 * (a.y - b.y)) / d;
    let uy = (a2 * (c.x - b.x) + b2 * (a.x - c.x) + c2 * (b.x - a.x)) / d;
    if !ux.is_finite() || !uy.is_finite() {
        return None;
    }
    let center = Point::new(ux, uy);
    let r = center.dist(a);
    if !r.is_finite() || !(1.0..=50_000.0).contains(&r) {
        return None;
    }

    let theta_a = (a.y - uy).atan2(a.x - ux);
    let theta_b = (b.y - uy).atan2(b.x - ux);
    let theta_c = (c.y - uy).atan2(c.x - ux);

    let two_pi = std::f32::consts::TAU;
    let mut ab = (theta_b - theta_a).rem_euclid(two_pi);
    let mut ac = (theta_c - theta_a).rem_euclid(two_pi);
    let sweep = if ab < ac {
        ac
    } else {
        ab = (theta_a - theta_b).rem_euclid(two_pi);
        ac = (theta_a - theta_c).rem_euclid(two_pi);
        let _ = ab;
        -ac
    };

    let arc_len = r * sweep.abs();
    let steps = ((arc_len / 5.0).ceil() as usize).clamp(12, 160);
    let mut out = Vec::with_capacity(steps + 1);
    for i in 0..=steps {
        let ang = theta_a + sweep * (i as f32 / steps as f32);
        out.push(Point::new(ux + r * ang.cos(), uy + r * ang.sin()));
    }
    Some(out)
}

fn eval_catmull(pts: &[Point]) -> Vec<Point> {
    let n = pts.len();
    if n < 2 {
        return pts.to_vec();
    }
    let mut out = Vec::new();
    for i in 0..(n - 1) {
        if out.len() >= MAX_POLYLINE_POINTS {
            break;
        }
        let p0 = if i == 0 { pts[0] } else { pts[i - 1] };
        let p1 = pts[i];
        let p2 = pts[i + 1];
        let p3 = if i + 2 < n { pts[i + 2] } else { pts[n - 1] };
        let steps = ((p1.dist(p2) / 5.0).ceil() as usize).clamp(6, 48);
        for s in 0..=steps {
            let t = s as f32 / steps as f32;
            let t2 = t * t;
            let t3 = t2 * t;
            let x = 0.5
                * ((2.0 * p1.x)
                    + (-p0.x + p2.x) * t
                    + (2.0 * p0.x - 5.0 * p1.x + 4.0 * p2.x - p3.x) * t2
                    + (-p0.x + 3.0 * p1.x - 3.0 * p2.x + p3.x) * t3);
            let y = 0.5
                * ((2.0 * p1.y)
                    + (-p0.y + p2.y) * t
                    + (2.0 * p0.y - 5.0 * p1.y + 4.0 * p2.y - p3.y) * t2
                    + (-p0.y + 3.0 * p1.y - 3.0 * p2.y + p3.y) * t3);
            push_dedup(&mut out, Point::new(x, y));
        }
    }
    out
}

fn push_dedup(out: &mut Vec<Point>, p: Point) {
    if !p.x.is_finite() || !p.y.is_finite() {
        return;
    }
    if out.last().is_none_or(|prev| prev.dist_sq(p) > 1e-4) {
        out.push(p);
    }
}

/// Trim or extend `poly` to `target_len` and downsample to keep smooth curves & compact JSON.
fn resample_polyline(poly: &[Point], target_len: f32) -> (Vec<Point>, Vec<f32>) {
    if poly.is_empty() {
        return (Vec::new(), Vec::new());
    }
    if poly.len() == 1 {
        return (vec![poly[0]], vec![0.0]);
    }

    let mut clipped = Vec::with_capacity(poly.len());
    let mut cum = Vec::with_capacity(poly.len());
    clipped.push(poly[0]);
    cum.push(0.0);

    let mut acc = 0.0f32;
    for w in poly.windows(2) {
        let seg = w[0].dist(w[1]);
        if !seg.is_finite() || seg < 1e-4 {
            continue;
        }
        if acc + seg >= target_len {
            let frac = ((target_len - acc) / seg).clamp(0.0, 1.0);
            let end_pt = w[0].lerp(w[1], frac);
            clipped.push(end_pt);
            cum.push(target_len);
            acc = target_len;
            break;
        }
        acc += seg;
        clipped.push(w[1]);
        cum.push(acc);
    }

    // Extend along final tangent if curve is slightly shorter than pixel_length
    if acc + 0.5 < target_len && clipped.len() >= 2 {
        let p_last = clipped[clipped.len() - 1];
        let p_prev = clipped[clipped.len() - 2];
        let seg = p_prev.dist(p_last);
        if seg > 1e-4 {
            let rem = target_len - acc;
            let dx = (p_last.x - p_prev.x) / seg;
            let dy = (p_last.y - p_prev.y) / seg;
            clipped.push(Point::new(p_last.x + dx * rem, p_last.y + dy * rem));
            cum.push(target_len);
        }
    }

    // Downsample gently if polyline has >180 points so JSON stays small while staying smooth
    if clipped.len() > 180 {
        let max_pts = 160usize;
        let total = *cum.last().unwrap_or(&0.0);
        let mut ds_pts = Vec::with_capacity(max_pts + 1);
        let mut ds_cum = Vec::with_capacity(max_pts + 1);
        for i in 0..=max_pts {
            let d = total * (i as f32 / max_pts as f32);
            let idx = cum.partition_point(|&c| c < d).clamp(1, clipped.len() - 1);
            let d0 = cum[idx - 1];
            let d1 = cum[idx];
            let frac = if (d1 - d0).abs() > 1e-5 {
                ((d - d0) / (d1 - d0)).clamp(0.0, 1.0)
            } else {
                0.0
            };
            ds_pts.push(clipped[idx - 1].lerp(clipped[idx], frac));
            ds_cum.push(d);
        }
        return (ds_pts, ds_cum);
    }

    (clipped, cum)
}
