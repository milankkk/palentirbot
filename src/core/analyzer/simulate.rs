//! Replay frame decoder, hit/miss/sliderbreak simulator, MissAnalyzer verdict engine,
//! hit-error/UR/alternation statistics, frame/input diagnostics, and difficulty strains.

use osu_db::Replay;
use serde::Serialize;

use super::{
    beatmap::{HitObject, HitObjectKind, ParsedBeatmap, Point},
    fail::{FailInfo, FailKind, detect_replay_fail_with_config},
    lazer::{LazerRulesetConfig, decode_lzma_frames, decode_osr_frames},
};

pub const KEY_M1: u8 = 1;
pub const KEY_M2: u8 = 2;
pub const KEY_K1: u8 = 4;
pub const KEY_K2: u8 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Judgment {
    Hit300,
    Hit100,
    Hit50,
    Miss,
    Sliderbreak,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MissVerdict {
    Misaim,
    Misclick,
    Notelock,
    Sliderbreak,
}

impl MissVerdict {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Misaim => "Misaim",
            Self::Misclick => "Misclick",
            Self::Notelock => "Notelock",
            Self::Sliderbreak => "Sliderbreak",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ReplayFrame {
    pub time: f64,
    pub x: f32,
    pub y: f32,
    pub keys: u8,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct ClickEvent {
    pub frame_idx: usize,
    pub time: f64,
    pub x: f32,
    pub y: f32,
    /// Bitmask of newly pressed key(s): M1=1, M2=2, K1=4, K2=8
    pub pressed: u8,
}

#[derive(Clone, Debug, Serialize)]
pub struct HitResult {
    pub object_index: usize,
    pub time: f64,
    pub judgment: Judgment,
    /// Signed hit error in beatmap ms (`click_time - object.start_time`). `None` on pure misses.
    pub hit_error_ms: Option<f64>,
    pub click_x: Option<f32>,
    pub click_y: Option<f32>,
    pub combo_after: u32,
}

#[derive(Clone, Debug, Serialize)]
pub struct MissRecord {
    pub miss_index: usize,
    pub object_index: usize,
    pub time: f64,
    /// Display timestamp adjusted by DT/HT clock rate (`time / clock_rate`).
    pub display_time_ms: f64,
    pub x: f32,
    pub y: f32,
    pub verdict: MissVerdict,
    pub detail: String,
    pub is_sliderbreak: bool,
    pub combo_before: u32,
    pub closest_click_ms: Option<f64>,
    pub closest_distance_off: Option<f32>,
    pub cursor_at_time_x: f32,
    pub cursor_at_time_y: f32,
}

#[derive(Clone, Debug, Serialize)]
pub struct HitStats {
    pub count_300: u32,
    pub count_100: u32,
    pub count_50: u32,
    pub count_miss: u32,
    pub count_sliderbreak: u32,
    pub max_combo: u32,
    pub ur: f64,
    pub cv_ur: f64,
    pub avg_offset_ms: f64,
    pub median_offset_ms: f64,
    pub k1_presses: u32,
    pub k2_presses: u32,
    pub m1_presses: u32,
    pub m2_presses: u32,
    /// Percentage of consecutive key presses that alternated fingers (0..100).
    pub alternation_pct: f64,
    pub misaim_count: u32,
    pub misclick_count: u32,
    pub notelock_count: u32,
    pub sliderbreak_count: u32,
}

#[derive(Clone, Debug, Serialize)]
pub struct HistogramBucket {
    pub ms: i32,
    pub count: u32,
}

#[derive(Clone, Debug, Serialize)]
pub struct DiagnosticsSummary {
    pub total_frames: usize,
    pub avg_frametime_ms: f64,
    pub median_frametime_ms: f64,
    pub scaled_avg_frametime_ms: f64,
    pub timewarp_flagged: bool,
    pub avg_hold_ms: f64,
    pub min_hold_ms: f64,
    pub short_hold_count: u32,
    pub cursor_teleport_count: u32,
    pub frametime_histogram: Vec<HistogramBucket>,
    pub hold_histogram: Vec<HistogramBucket>,
}

#[derive(Clone, Debug, Serialize)]
pub struct StrainPoint {
    pub time_ms: f64,
    pub aim: f32,
    pub speed: f32,
    pub total: f32,
}

pub struct SimulationOutput {
    pub frames: Vec<ReplayFrame>,
    pub clicks: Vec<ClickEvent>,
    pub hits: Vec<HitResult>,
    pub misses: Vec<MissRecord>,
    pub stats: HitStats,
    pub diagnostics: DiagnosticsSummary,
    pub fail: FailInfo,
}

pub fn decode_replay_frames(replay: &Replay) -> Vec<ReplayFrame> {
    let Some(ref actions) = replay.replay_data else {
        return Vec::new();
    };
    let mut frames = Vec::with_capacity(actions.len());
    let mut cur_time: f64 = 0.0;
    for act in actions {
        if act.delta == -12345 {
            continue;
        }
        cur_time += act.delta as f64;
        if !act.x.is_finite() || !act.y.is_finite() {
            continue;
        }
        let bits = (act.z as u32 & 0x0f) as u8;
        // osu!stable writes 1-2 leading intro-skip sentinel frames at (256, -500) before the
        // negative seek frame; keep accumulating `cur_time` above but do not emit them as real
        // cursor samples (otherwise sorting puts a y=-500 spike inside the playfield timeline).
        if frames.is_empty()
            && bits == 0
            && (act.x - 256.0).abs() < 0.01
            && (act.y + 500.0).abs() < 0.01
        {
            continue;
        }
        frames.push(ReplayFrame {
            time: cur_time,
            x: act.x,
            y: act.y,
            keys: bits,
        });
    }
    // Some replays contain an initial 0,-1 frame or negative seek before song start; ensure monotonic order
    frames.sort_by(|a, b| a.time.total_cmp(&b.time));
    frames
}

/// Prefer our scientific-notation-safe `.osr` LZMA decoder whenever raw `.osr` bytes are available,
/// falling back to `osu-db`'s pre-parsed actions for synthetic unit-test `Replay` structs.
pub fn decode_replay_frames_from_osr(
    replay: &Replay,
    osr_bytes: Option<&[u8]>,
) -> std::result::Result<Vec<ReplayFrame>, String> {
    if let Some(bytes) = osr_bytes {
        let decoded = decode_osr_frames(bytes).ok_or_else(|| {
            "Failed to decompress replay frames (corrupt or oversized LZMA stream).".to_owned()
        })?;
        if !decoded.is_empty() {
            return Ok(decoded);
        }
        if replay.replay_data.as_ref().is_some_and(|v| !v.is_empty()) {
            return Ok(decode_replay_frames(replay));
        }
        return Err("Replay file contains no cursor frames.".to_owned());
    }
    if let Some(raw) = replay.raw_replay_data.as_deref().filter(|b| !b.is_empty()) {
        let decoded = decode_lzma_frames(raw).ok_or_else(|| {
            "Failed to decompress replay frames (corrupt or oversized LZMA stream).".to_owned()
        })?;
        if decoded.is_empty() {
            return Err("Replay file contains no cursor frames.".to_owned());
        }
        return Ok(decoded);
    }
    Ok(decode_replay_frames(replay))
}

/// Convert raw osu! `.osr` key bitmask into physical pressed keys.
/// In osu!stable, pressing K1 sets both `KEY_K1 | KEY_M1` (5) and pressing K2 sets `KEY_K2 | KEY_M2` (10).
#[inline]
pub fn normalize_physical_keys(raw: u8) -> u8 {
    let k1 = raw & KEY_K1;
    let k2 = raw & KEY_K2;
    let m1 = if k1 != 0 { 0 } else { raw & KEY_M1 };
    let m2 = if k2 != 0 { 0 } else { raw & KEY_M2 };
    k1 | k2 | m1 | m2
}

pub(crate) type HoldSpan = (f64, f64);
pub(crate) type ExtractedClicks = (Vec<ClickEvent>, Vec<HoldSpan>, [u32; 4], f64);

/// Detect rising-edge key presses and physical hold spans `(press_time, release_time)`
/// matching osu! semantics (ignoring M1 while K1 held, M2 while K2 held).
pub(crate) fn extract_clicks_and_holds(frames: &[ReplayFrame]) -> ExtractedClicks {
    let mut clicks = Vec::with_capacity(frames.len() / 8);
    let mut hold_spans: Vec<(f64, f64)> = Vec::new();
    let mut key_down_time: [Option<f64>; 4] = [None; 4];
    let mut counts: [u32; 4] = [0; 4]; // [M1, M2, K1, K2]
    let mut prev_keys: u8 = 0;
    let mut prev_eff: u8 = 0;

    let mut prev_side: Option<u8> = None; // 0 = left (M1/K1), 1 = right (M2/K2)
    let mut alt_pairs: u32 = 0;
    let mut total_pairs: u32 = 0;

    for (idx, f) in frames.iter().enumerate() {
        let cur = f.keys;
        let cur_eff = normalize_physical_keys(cur);
        let rising = cur & !prev_keys;

        // Track hold spans per canonical physical key bit so K1 (KEY_K1 | KEY_M1) does NOT double-record M1.
        let eff_rising = cur_eff & !prev_eff;
        let eff_falling = prev_eff & !cur_eff;
        for bit_i in 0..4u8 {
            let mask = 1u8 << bit_i;
            if (eff_falling & mask) != 0
                && let Some(t0) = key_down_time[bit_i as usize].take()
            {
                let dur = f.time - t0;
                if dur > 0.0 && dur < 10_000.0 {
                    hold_spans.push((t0, f.time));
                }
            }
            if (eff_rising & mask) != 0 {
                // Guard against phantom M1/M2 start if K1/K2 just released while raw M1/M2 trailed by 1 frame.
                let phantom_m1 = mask == KEY_M1 && (prev_keys & KEY_K1) != 0;
                let phantom_m2 = mask == KEY_M2 && (prev_keys & KEY_K2) != 0;
                if !phantom_m1 && !phantom_m2 {
                    key_down_time[bit_i as usize] = Some(f.time);
                }
            }
        }

        // Ignore M1 rising edge if K1 is already held (osu! sets M1 whenever K1 is pressed), same for M2/K2.
        let mut effective: u8 = 0;
        if (rising & KEY_K1) != 0 {
            effective |= KEY_K1;
            counts[2] += 1;
        } else if (rising & KEY_M1) != 0 && (cur & KEY_K1) == 0 && (prev_keys & KEY_K1) == 0 {
            effective |= KEY_M1;
            counts[0] += 1;
        }

        if (rising & KEY_K2) != 0 {
            effective |= KEY_K2;
            counts[3] += 1;
        } else if (rising & KEY_M2) != 0 && (cur & KEY_K2) == 0 && (prev_keys & KEY_K2) == 0 {
            effective |= KEY_M2;
            counts[1] += 1;
        }

        if effective != 0 {
            // If both left and right are pressed on the exact same frame, emit two ClickEvents so streams/doubles work cleanly.
            let left_bits = effective & (KEY_M1 | KEY_K1);
            let right_bits = effective & (KEY_M2 | KEY_K2);
            if left_bits != 0 {
                if let Some(ps) = prev_side {
                    total_pairs += 1;
                    if ps != 0 {
                        alt_pairs += 1;
                    }
                }
                prev_side = Some(0);
                clicks.push(ClickEvent {
                    frame_idx: idx,
                    time: f.time,
                    x: f.x,
                    y: f.y,
                    pressed: left_bits,
                });
            }
            if right_bits != 0 {
                if let Some(ps) = prev_side {
                    total_pairs += 1;
                    if ps != 1 {
                        alt_pairs += 1;
                    }
                }
                prev_side = Some(1);
                clicks.push(ClickEvent {
                    frame_idx: idx,
                    time: f.time,
                    x: f.x,
                    y: f.y,
                    pressed: right_bits,
                });
            }
        }

        prev_keys = cur;
        prev_eff = cur_eff;
    }

    let alternation_pct = if total_pairs > 0 {
        (f64::from(alt_pairs) / f64::from(total_pairs)) * 100.0
    } else {
        0.0
    };

    (clicks, hold_spans, counts, alternation_pct)
}

/// Linearly interpolate cursor position and active key state at exact timestamp `time_ms`.
pub fn interpolate_cursor(frames: &[ReplayFrame], time_ms: f64) -> (Point, u8) {
    if frames.is_empty() {
        return (Point::new(256.0, 192.0), 0);
    }
    let idx = frames.partition_point(|f| f.time <= time_ms);
    if idx == 0 {
        return (Point::new(frames[0].x, frames[0].y), frames[0].keys);
    }
    let f0 = frames[idx - 1];
    if idx >= frames.len() || (f0.time - time_ms).abs() <= 1e-6 {
        return (Point::new(f0.x, f0.y), f0.keys);
    }
    let f1 = frames[idx];
    let span = f1.time - f0.time;
    let frac = if span > 1e-5 {
        ((time_ms - f0.time) / span).clamp(0.0, 1.0) as f32
    } else {
        0.0
    };
    let pt = Point::new(f0.x, f0.y).lerp(Point::new(f1.x, f1.y), frac);
    (pt, f0.keys)
}

#[cfg(test)]
pub fn simulate_replay(map: &ParsedBeatmap, replay: &Replay) -> SimulationOutput {
    let cfg = LazerRulesetConfig::from_replay_header(replay);
    simulate_replay_with_config(map, replay, &cfg, None).expect("valid test replay")
}

pub fn simulate_replay_with_config(
    map: &ParsedBeatmap,
    replay: &Replay,
    cfg: &LazerRulesetConfig,
    osr_bytes: Option<&[u8]>,
) -> std::result::Result<SimulationOutput, String> {
    let mut frames = decode_replay_frames_from_osr(replay, osr_bytes)?;
    let (mut clicks, mut hold_spans, mut key_counts, mut alternation_pct) =
        extract_clicks_and_holds(&frames);

    let fail = detect_replay_fail_with_config(map, replay, &frames, &clicks, cfg);
    let normal_fail_cutoff = if fail.kind == FailKind::NormalFail {
        let cutoff = fail
            .cutoff_time_ms
            .unwrap_or_else(|| frames.last().map_or(0.0, |f| f.time));
        // Trim any post-fail trailing frames (e.g. fail-animation cursor drift) so playback,
        // cursor trails, miss snapshots, click stats, and frametime diagnostics stay clean.
        let orig_len = frames.len();
        frames.retain(|f| f.time <= cutoff + 20.0);
        if frames.len() != orig_len {
            let (c, h, kc, alt) = extract_clicks_and_holds(&frames);
            clicks = c;
            hold_spans = h;
            key_counts = kc;
            alternation_pct = alt;
        }
        Some(cutoff)
    } else {
        None
    };

    let last_frame_time = frames.last().map_or(0.0, |f| f.time);
    let radius = map.radius;
    let radius_sq = radius * radius;
    let follow_radius = radius * 2.4;
    let follow_radius_sq = follow_radius * follow_radius;
    let hit300 = map.hit_window_300;
    let hit100 = map.hit_window_100;
    let hit50 = map.hit_window_50;
    let miss_window = 400.0f64;

    let mut click_used = vec![false; clicks.len()];
    let mut click_cursor: usize = 0;

    let mut hits: Vec<HitResult> = Vec::with_capacity(map.objects.len());
    let mut misses: Vec<MissRecord> = Vec::new();
    let mut hit_errors: Vec<f64> = Vec::with_capacity(map.objects.len());

    let mut combo: u32 = 0;
    let mut max_combo: u32 = 0;
    let mut count_300: u32 = 0;
    let mut count_100: u32 = 0;
    let mut count_50: u32 = 0;
    let mut count_miss: u32 = 0;
    let mut count_sliderbreak: u32 = 0;
    let mut misaim_count: u32 = 0;
    let mut misclick_count: u32 = 0;
    let mut notelock_count: u32 = 0;

    // Track last unhit object's start/lock boundary to simulate classic osu!stable notelock vs
    // modern osu!lazer (no classic notelock; only blocks clicks before prev_obj_start_time).
    let mut prev_obj_start_time: f64 = f64::NEG_INFINITY;
    let mut prev_obj_lock_until: f64 = f64::NEG_INFINITY;
    let mut prev_obj_missed = false;

    for obj in &map.objects {
        if let Some(cutoff) = normal_fail_cutoff {
            if fail.max_objects.is_some_and(|max_o| obj.index >= max_o) {
                break;
            }
            if obj.start_time > cutoff + 15.0 {
                break;
            }
        } else if last_frame_time > 0.0 && obj.start_time > last_frame_time + 250.0 {
            // Truncated non-fail replay (e.g. NF/RX cut short) — stop fabricating misses after replay end
            break;
        }

        if matches!(obj.kind, HitObjectKind::Spinner) {
            combo += 1;
            max_combo = max_combo.max(combo);
            count_300 += 1;
            hits.push(HitResult {
                object_index: obj.index,
                time: obj.start_time,
                judgment: Judgment::Hit300,
                hit_error_ms: None,
                click_x: None,
                click_y: None,
                combo_after: combo,
            });
            prev_obj_start_time = obj.start_time;
            prev_obj_lock_until = obj.end_time;
            prev_obj_missed = false;
            continue;
        }

        // Advance search floor to ignore clicks well before this object's miss window
        while click_cursor < clicks.len()
            && clicks[click_cursor].time < obj.start_time - miss_window
        {
            click_cursor += 1;
        }

        let obj_pos = Point::new(obj.x, obj.y);
        let max_click_time = match obj.kind {
            HitObjectKind::Slider => (obj.start_time + hit50).min(obj.end_time),
            _ => obj.start_time + hit50,
        };

        let mut matched_click: Option<usize> = None;
        let mut early_miss_click: Option<usize> = None;
        let mut was_notelocked = false;

        for ci in click_cursor..clicks.len() {
            let c = clicks[ci];
            if c.time > max_click_time {
                break;
            }
            if click_used[ci] {
                continue;
            }
            let dt = c.time - obj.start_time;
            if dt < -miss_window {
                continue;
            }
            // Stable / Classic notelock vs modern osu!lazer:
            // - Classic notelock blocks clicks on this object while the prior missed object's
            //   hit window is still open (`c.time < prev_obj_lock_until`).
            // - Modern osu!lazer (`!classic_notelock`) only prevents hitting note N before the
            //   previous unhit object's start time (`c.time < prev_obj_start_time`).
            if prev_obj_missed {
                let blocked_by_notelock = if cfg.classic_notelock {
                    c.time < prev_obj_lock_until
                } else {
                    c.time < prev_obj_start_time
                };
                if blocked_by_notelock {
                    if dt.abs() <= hit50 && Point::new(c.x, c.y).dist_sq(obj_pos) <= radius_sq {
                        was_notelocked = true;
                    }
                    continue;
                }
            }
            let inside = Point::new(c.x, c.y).dist_sq(obj_pos) <= radius_sq;
            if !inside {
                continue;
            }
            if dt.abs() <= hit50 {
                matched_click = Some(ci);
                break;
            } else if dt >= -miss_window && dt < -hit50 && matches!(obj.kind, HitObjectKind::Circle)
            {
                // Early miss inside 400ms notelock/miss window on a circle consumes the object as a miss
                early_miss_click = Some(ci);
                break;
            }
        }

        match obj.kind {
            HitObjectKind::Circle => {
                if let Some(ci) = matched_click {
                    click_used[ci] = true;
                    let c = clicks[ci];
                    let err = c.time - obj.start_time;
                    let abs_err = err.abs();
                    let judg = if abs_err <= hit300 {
                        count_300 += 1;
                        Judgment::Hit300
                    } else if abs_err <= hit100 {
                        count_100 += 1;
                        Judgment::Hit100
                    } else {
                        count_50 += 1;
                        Judgment::Hit50
                    };
                    hit_errors.push(err);
                    combo += 1;
                    max_combo = max_combo.max(combo);
                    hits.push(HitResult {
                        object_index: obj.index,
                        time: obj.start_time,
                        judgment: judg,
                        hit_error_ms: Some(round2(err)),
                        click_x: Some(c.x),
                        click_y: Some(c.y),
                        combo_after: combo,
                    });
                    prev_obj_missed = false;
                } else {
                    if let Some(cutoff) = normal_fail_cutoff {
                        // On a NormalFail, if this circle wasn't early-missed and its late hit
                        // window hadn't even closed before death, the player died before it could
                        // miss — stop cleanly instead of emitting a post-fail phantom miss.
                        if early_miss_click.is_none() && obj.start_time + hit50 > cutoff + 30.0 {
                            break;
                        }
                    }
                    if let Some(ci) = early_miss_click {
                        click_used[ci] = true;
                    }
                    let combo_before = combo;
                    combo = 0;
                    count_miss += 1;
                    let record = classify_miss(
                        misses.len(),
                        obj,
                        obj.start_time,
                        obj_pos,
                        false,
                        combo_before,
                        &frames,
                        &clicks,
                        &click_used,
                        was_notelocked,
                        map,
                        early_miss_click.map(|ci| clicks[ci]),
                        None,
                    );
                    match record.verdict {
                        MissVerdict::Misaim => misaim_count += 1,
                        MissVerdict::Misclick => misclick_count += 1,
                        MissVerdict::Notelock => notelock_count += 1,
                        MissVerdict::Sliderbreak => count_sliderbreak += 1,
                    }
                    misses.push(record);
                    hits.push(HitResult {
                        object_index: obj.index,
                        time: obj.start_time,
                        judgment: Judgment::Miss,
                        hit_error_ms: None,
                        click_x: None,
                        click_y: None,
                        combo_after: 0,
                    });
                    prev_obj_missed = true;
                }
            }
            HitObjectKind::Slider => {
                let mut head_hit = false;
                let mut head_err: Option<f64> = None;
                let mut head_click_xy: Option<(f32, f32)> = None;
                let mut slider_broke_at: Option<(f64, Point, &'static str, u32)> = None;

                if let Some(ci) = matched_click {
                    click_used[ci] = true;
                    let c = clicks[ci];
                    head_hit = true;
                    let err = c.time - obj.start_time;
                    head_err = Some(round2(err));
                    head_click_xy = Some((c.x, c.y));
                    hit_errors.push(err);
                } else {
                    if let Some(cutoff) = normal_fail_cutoff
                        && obj.start_time + hit50 > cutoff + 30.0
                    {
                        break;
                    }
                    // Missed slider head = sliderbreak at head! Snapshot combo BEFORE zeroing.
                    slider_broke_at = Some((obj.start_time, obj_pos, "Missed slider head", combo));
                }

                // Evaluate slider ticks & repeats (skip ticks occurring after a NormalFail cutoff)
                let mut tracking = head_hit;
                let mut parts_total: u32 = 1; // head
                let mut parts_hit: u32 = u32::from(head_hit);

                if head_hit {
                    combo += 1;
                    max_combo = max_combo.max(combo);
                } else {
                    combo = 0;
                }

                for tick in &obj.ticks {
                    if normal_fail_cutoff.is_some_and(|cutoff| tick.time > cutoff + 15.0) {
                        break;
                    }
                    parts_total += 1;
                    let (cur_pt, keys) = interpolate_cursor(&frames, tick.time);
                    let any_key = (keys & (KEY_M1 | KEY_M2 | KEY_K1 | KEY_K2)) != 0;
                    let tick_pt = Point::new(tick.x, tick.y);
                    let d_sq = cur_pt.dist_sq(tick_pt);
                    let in_zone = if tracking {
                        d_sq <= follow_radius_sq
                    } else {
                        d_sq <= radius_sq
                    };
                    if any_key && in_zone {
                        tracking = true;
                        parts_hit += 1;
                        combo += 1;
                        max_combo = max_combo.max(combo);
                    } else {
                        tracking = false;
                        if slider_broke_at.is_none() {
                            let reason = if !any_key {
                                "Released key early"
                            } else {
                                "Left slider follow circle"
                            };
                            slider_broke_at = Some((tick.time, tick_pt, reason, combo));
                        }
                        combo = 0;
                    }
                }

                // Slider end check (36ms classic leniency; skip if slider tail lies past NormalFail cutoff)
                let tail_check_t = (obj.end_time - 36.0)
                    .max(obj.start_time + (obj.end_time - obj.start_time) * 0.5);
                if normal_fail_cutoff.is_none_or(|cutoff| tail_check_t <= cutoff + 15.0) {
                    parts_total += 1;
                    let tail_pos = obj.slider_pos_at_time(tail_check_t);
                    let (cur_tail, tail_keys) = interpolate_cursor(&frames, tail_check_t);
                    let tail_held = (tail_keys & (KEY_M1 | KEY_M2 | KEY_K1 | KEY_K2)) != 0;
                    let tail_in = if tracking {
                        cur_tail.dist_sq(tail_pos) <= follow_radius_sq
                    } else {
                        cur_tail.dist_sq(tail_pos) <= radius_sq
                    };
                    if tail_held && tail_in {
                        parts_hit += 1;
                        combo += 1;
                        max_combo = max_combo.max(combo);
                    }
                }
                if parts_total == 0 {
                    parts_total = 1;
                }

                let judg = if !cfg.no_slider_head_accuracy {
                    // Modern osu!lazer: slider head timing determines 300/100/50 accuracy,
                    // dropping a slider tick/repeat or head breaks combo (Sliderbreak/Miss),
                    // and dropping only the slider tail does not downgrade a 300 head to 100.
                    if !head_hit && parts_hit == 0 {
                        count_miss += 1;
                        combo = 0;
                        Judgment::Miss
                    } else if slider_broke_at.is_some() {
                        count_sliderbreak += 1;
                        if let Some(err) = head_err {
                            let ae = err.abs();
                            if ae <= hit300 {
                                count_300 += 1;
                            } else if ae <= hit100 {
                                count_100 += 1;
                            } else {
                                count_50 += 1;
                            }
                        } else {
                            count_miss += 1;
                        }
                        Judgment::Sliderbreak
                    } else {
                        let ae = head_err.map_or(0.0, f64::abs);
                        if ae <= hit300 {
                            count_300 += 1;
                            Judgment::Hit300
                        } else if ae <= hit100 {
                            count_100 += 1;
                            Judgment::Hit100
                        } else {
                            count_50 += 1;
                            Judgment::Hit50
                        }
                    }
                } else if parts_hit == 0 {
                    // Classic / osu!stable: slider judgment depends purely on hit parts ratio
                    count_miss += 1;
                    combo = 0;
                    Judgment::Miss
                } else if slider_broke_at.is_some() {
                    count_sliderbreak += 1;
                    if parts_hit * 2 >= parts_total {
                        count_100 += 1;
                    } else {
                        count_50 += 1;
                    }
                    Judgment::Sliderbreak
                } else if parts_hit == parts_total {
                    count_300 += 1;
                    Judgment::Hit300
                } else if parts_hit * 2 >= parts_total {
                    count_100 += 1;
                    Judgment::Hit100
                } else {
                    count_50 += 1;
                    Judgment::Hit50
                };

                if let Some((sb_time, sb_pt, reason, combo_before)) = slider_broke_at {
                    let is_pure_miss = parts_hit == 0;
                    let record = classify_miss(
                        misses.len(),
                        obj,
                        sb_time,
                        sb_pt,
                        !is_pure_miss,
                        combo_before,
                        &frames,
                        &clicks,
                        &click_used,
                        was_notelocked && !head_hit,
                        map,
                        None,
                        Some(reason),
                    );
                    if is_pure_miss {
                        match record.verdict {
                            MissVerdict::Misaim => misaim_count += 1,
                            MissVerdict::Misclick => misclick_count += 1,
                            MissVerdict::Notelock => notelock_count += 1,
                            MissVerdict::Sliderbreak => count_sliderbreak += 1,
                        }
                    }
                    misses.push(record);
                }

                hits.push(HitResult {
                    object_index: obj.index,
                    time: obj.start_time,
                    judgment: judg,
                    hit_error_ms: head_err,
                    click_x: head_click_xy.map(|p| p.0),
                    click_y: head_click_xy.map(|p| p.1),
                    combo_after: combo,
                });
                prev_obj_missed = !head_hit;
            }
            HitObjectKind::Spinner => {}
        }

        prev_obj_start_time = obj.start_time;
        prev_obj_lock_until = match obj.kind {
            HitObjectKind::Slider => (obj.start_time + hit50).min(obj.end_time),
            _ => obj.start_time + hit50,
        };
    }

    let (ur, avg_offset, median_offset) = compute_ur_and_offsets(&hit_errors);
    let cv_ur = ur / map.clock_rate;

    let diagnostics = compute_diagnostics(&frames, &hold_spans, map);

    let stats = HitStats {
        count_300,
        count_100,
        count_50,
        count_miss,
        count_sliderbreak,
        max_combo,
        ur: round2(ur),
        cv_ur: round2(cv_ur),
        avg_offset_ms: round2(avg_offset),
        median_offset_ms: round2(median_offset),
        k1_presses: key_counts[2],
        k2_presses: key_counts[3],
        m1_presses: key_counts[0],
        m2_presses: key_counts[1],
        alternation_pct: round2(alternation_pct),
        misaim_count,
        misclick_count,
        notelock_count,
        sliderbreak_count: count_sliderbreak,
    };

    Ok(SimulationOutput {
        frames,
        clicks,
        hits,
        misses,
        stats,
        diagnostics,
        fail,
    })
}

#[allow(clippy::too_many_arguments)]
fn classify_miss(
    miss_index: usize,
    obj: &HitObject,
    event_time: f64,
    target_pt: Point,
    is_sliderbreak: bool,
    combo_before: u32,
    frames: &[ReplayFrame],
    clicks: &[ClickEvent],
    click_used: &[bool],
    was_notelocked: bool,
    map: &ParsedBeatmap,
    early_miss_click: Option<ClickEvent>,
    sb_reason: Option<&'static str>,
) -> MissRecord {
    let (cursor_at_time, _) = interpolate_cursor(frames, event_time);
    let radius = map.radius;
    let hit50 = map.hit_window_50;

    // Find closest unused rising-edge click within ±hit50 (matching osuMissAnalyzer),
    // falling back to ±400ms for informative early/late diagnosis.
    let mut best_in_50: Option<(f64, f32)> = None;
    let mut best_wide: Option<(f64, f32)> = None;

    let start_idx = clicks.partition_point(|c| c.time < event_time - 400.0);
    for (offset, c) in clicks[start_idx..].iter().enumerate() {
        let dt = c.time - event_time;
        if dt > 400.0 {
            break;
        }
        let ci = start_idx + offset;
        if click_used.get(ci).copied().unwrap_or(false) {
            continue;
        }
        let dist_off = Point::new(c.x, c.y).dist(target_pt) - radius;
        if dt.abs() <= hit50 && best_in_50.is_none_or(|(bdt, _)| dt.abs() < bdt.abs()) {
            best_in_50 = Some((dt, dist_off));
        }
        if best_wide.is_none_or(|(bdt, _)| dt.abs() < bdt.abs()) {
            best_wide = Some((dt, dist_off));
        }
    }

    let chosen = best_in_50
        .or_else(|| {
            early_miss_click.map(|c| {
                (
                    c.time - event_time,
                    Point::new(c.x, c.y).dist(target_pt) - radius,
                )
            })
        })
        .or(best_wide);

    let (verdict, detail, closest_click_ms, closest_distance_off) = if is_sliderbreak {
        let detail = if let Some(reason) = sb_reason {
            if let Some((dt, d_off)) = best_in_50 {
                if d_off > 0.0 {
                    format!("{reason} ({:+.0}ms, {:.1}px off)", dt, d_off)
                } else {
                    format!("{reason} ({:+.0}ms)", dt)
                }
            } else {
                reason.to_owned()
            }
        } else {
            "Sliderbreak".to_owned()
        };
        (
            MissVerdict::Sliderbreak,
            detail,
            chosen.map(|(dt, _)| round2(dt)),
            chosen.map(|(_, d)| round2_f32(d.max(0.0))),
        )
    } else if let Some((dt, dist_off)) = best_in_50 {
        if dist_off <= 0.0 && was_notelocked {
            (
                MissVerdict::Notelock,
                format!("Clicked inside circle ({:+.0}ms) while notelocked", dt),
                Some(round2(dt)),
                Some(0.0),
            )
        } else if dist_off <= 0.0 || cursor_at_time.dist(target_pt) <= radius {
            (
                MissVerdict::Misclick,
                format!(
                    "Cursor on note at hit time, clicked {:+.0}ms ({:.1}px off)",
                    dt,
                    dist_off.max(0.0)
                ),
                Some(round2(dt)),
                Some(round2_f32(dist_off.max(0.0))),
            )
        } else {
            (
                MissVerdict::Misaim,
                format!("Missed aim by {:.1}px ({:+.0}ms)", dist_off, dt),
                Some(round2(dt)),
                Some(round2_f32(dist_off)),
            )
        }
    } else if let Some((dt, dist_off)) = chosen {
        let on_note = cursor_at_time.dist(target_pt) <= radius;
        if on_note || dist_off <= 0.0 {
            let dir = if dt < 0.0 { "early" } else { "late" };
            (
                MissVerdict::Misclick,
                format!("Tapped {:.0}ms too {dir}", dt.abs()),
                Some(round2(dt)),
                Some(round2_f32(dist_off.max(0.0))),
            )
        } else {
            (
                MissVerdict::Misaim,
                format!("Missed aim by {:.1}px ({:+.0}ms)", dist_off, dt),
                Some(round2(dt)),
                Some(round2_f32(dist_off)),
            )
        }
    } else if cursor_at_time.dist(target_pt) <= radius {
        (
            MissVerdict::Misclick,
            "Cursor on circle, no click detected".to_owned(),
            None,
            None,
        )
    } else {
        let off = (cursor_at_time.dist(target_pt) - radius).max(0.0);
        (
            MissVerdict::Misaim,
            format!("Cursor {:.1}px outside circle at hit time", off),
            None,
            Some(round2_f32(off)),
        )
    };

    MissRecord {
        miss_index,
        object_index: obj.index,
        time: event_time,
        display_time_ms: (event_time / map.clock_rate).max(0.0),
        x: target_pt.x,
        y: target_pt.y,
        verdict,
        detail,
        is_sliderbreak,
        combo_before,
        closest_click_ms,
        closest_distance_off,
        cursor_at_time_x: cursor_at_time.x,
        cursor_at_time_y: cursor_at_time.y,
    }
}

fn compute_ur_and_offsets(errors: &[f64]) -> (f64, f64, f64) {
    if errors.is_empty() {
        return (0.0, 0.0, 0.0);
    }
    let n = errors.len() as f64;
    let mean = errors.iter().sum::<f64>() / n;
    let var = errors.iter().map(|&e| (e - mean).powi(2)).sum::<f64>() / n;
    let ur = var.sqrt() * 10.0;

    let mut sorted = errors.to_vec();
    sorted.sort_by(f64::total_cmp);
    let mid = sorted.len() / 2;
    let median = if sorted.len().is_multiple_of(2) {
        (sorted[mid - 1] + sorted[mid]) * 0.5
    } else {
        sorted[mid]
    };
    (ur, mean, median)
}

fn compute_diagnostics(
    frames: &[ReplayFrame],
    hold_spans: &[(f64, f64)],
    map: &ParsedBeatmap,
) -> DiagnosticsSummary {
    let mut deltas: Vec<f64> = Vec::with_capacity(frames.len());
    let mut ft_counts = [0u32; 51]; // 0..=50ms buckets (50 = 50ms+)
    let mut teleports: u32 = 0;

    let first_obj_t = map.objects.first().map_or(0.0, |o| o.start_time);
    let last_obj_t = map.objects.last().map_or(f64::MAX, |o| o.end_time);

    let in_break = |t: f64| map.breaks.iter().any(|b| t >= b.start && t <= b.end);

    for w in frames.windows(2) {
        let dt = w[1].time - w[0].time;
        if dt > 0.0 && w[0].time >= first_obj_t && w[1].time <= last_obj_t && !in_break(w[0].time) {
            if dt <= 100.0 {
                deltas.push(dt);
                let bucket = (dt.round() as usize).min(50);
                ft_counts[bucket] += 1;
            }
            if dt <= 12.0 {
                let d = Point::new(w[0].x, w[0].y).dist(Point::new(w[1].x, w[1].y));
                if d > 220.0 {
                    teleports += 1;
                }
            }
        }
    }

    let (avg_ft, median_ft) = if deltas.is_empty() {
        (0.0, 0.0)
    } else {
        let avg = deltas.iter().sum::<f64>() / deltas.len() as f64;
        deltas.sort_by(f64::total_cmp);
        let med = deltas[deltas.len() / 2];
        (avg, med)
    };
    let scaled_avg_ft = avg_ft / map.clock_rate;
    let timewarp_flagged = deltas.len() >= 100 && scaled_avg_ft > 0.0 && scaled_avg_ft < 12.5;

    // Exclude slider & spinner holds from tap hold-time analytics so intentional holds never create
    // a giant 200ms+ artificial spike or inflate average tap hold time.
    let hold_objects: Vec<(f64, f64)> = map
        .objects
        .iter()
        .filter(|o| matches!(o.kind, HitObjectKind::Slider | HitObjectKind::Spinner))
        .map(|o| (o.start_time, o.end_time))
        .collect();
    let hit50 = map.hit_window_50.max(120.0);
    let is_slider_or_spinner_hold = |t0: f64, t1: f64| -> bool {
        if hold_objects.is_empty() {
            return false;
        }
        // Check nearby slider/spinner objects whose start_time is around [t0 - 10s, t1]
        let idx = hold_objects.partition_point(|&(s_start, _)| s_start < t0 - hit50);
        // Check a few objects before idx in case a long slider/spinner started earlier and is still active
        let scan_start = idx.saturating_sub(4);
        for &(s_start, s_end) in &hold_objects[scan_start..] {
            if s_start > t1 {
                break;
            }
            if (t0 >= s_start - hit50 && t0 <= s_end + 50.0)
                || (t0 < s_start && t1 > s_start + 50.0)
            {
                return true;
            }
        }
        false
    };

    let clock_rate = map.clock_rate.max(0.1);
    let mut circle_holds_ms: Vec<f64> = Vec::with_capacity(hold_spans.len());
    let mut fallback_holds_ms: Vec<f64> = Vec::new();
    for &(t0, t1) in hold_spans {
        if t1 <= t0 || t0 < first_obj_t - 500.0 || t0 > last_obj_t + 500.0 || in_break(t0) {
            continue;
        }
        let dur_real = (t1 - t0) / clock_rate;
        if dur_real <= 0.0 || dur_real > 250.0 {
            continue;
        }
        fallback_holds_ms.push(dur_real);
        if !is_slider_or_spinner_hold(t0, t1) {
            circle_holds_ms.push(dur_real);
        }
    }
    let tap_holds = if circle_holds_ms.len() >= 5 {
        &circle_holds_ms
    } else {
        &fallback_holds_ms
    };

    let mut hold_buckets = [0u32; 41]; // 0..=200ms in 5ms steps (no overflow clamp into bucket 40)
    let mut short_holds: u32 = 0;
    let mut min_hold = f64::INFINITY;
    let mut hold_sum = 0.0f64;
    for &h in tap_holds {
        hold_sum += h;
        if h < min_hold {
            min_hold = h;
        }
        if h < 20.0 {
            short_holds += 1;
        }
        let b = (h / 5.0).floor() as usize;
        if b < hold_buckets.len() {
            hold_buckets[b] += 1;
        }
    }
    let avg_hold = if tap_holds.is_empty() {
        0.0
    } else {
        hold_sum / tap_holds.len() as f64
    };
    if !min_hold.is_finite() {
        min_hold = 0.0;
    }

    let frametime_histogram = ft_counts
        .iter()
        .enumerate()
        .map(|(ms, &count)| HistogramBucket {
            ms: ms as i32,
            count,
        })
        .collect();

    let hold_histogram = hold_buckets
        .iter()
        .enumerate()
        .map(|(idx, &count)| HistogramBucket {
            ms: (idx as i32) * 5,
            count,
        })
        .collect();

    DiagnosticsSummary {
        total_frames: frames.len(),
        avg_frametime_ms: round2(avg_ft),
        median_frametime_ms: round2(median_ft),
        scaled_avg_frametime_ms: round2(scaled_avg_ft),
        timewarp_flagged,
        avg_hold_ms: round2(avg_hold),
        min_hold_ms: round2(min_hold),
        short_hold_count: short_holds,
        cursor_teleport_count: teleports,
        frametime_histogram,
        hold_histogram,
    }
}

pub fn compute_strain_timeline(
    osu_bytes: &[u8],
    mods: u32,
    map: &ParsedBeatmap,
) -> Vec<StrainPoint> {
    let Ok(rosu_map) = rosu_pp_2025::Beatmap::from_bytes(osu_bytes) else {
        return Vec::new();
    };
    let clock_rate = map.clock_rate.max(0.1);
    let strains = rosu_pp_2025::Difficulty::new()
        .mods(mods)
        .clock_rate(clock_rate)
        .strains(&rosu_map);
    let rosu_pp_2025::any::Strains::Osu(osu) = strains else {
        return Vec::new();
    };

    let n = osu.aim.len().min(osu.speed.len());
    if n == 0 {
        return Vec::new();
    }

    // rosu-pp starts strain sections at `ceil((second_obj_start_time / clock_rate) / SECTION_LEN) * SECTION_LEN`
    // rather than t = 0, so include that exact intro offset to align the heatmap to actual beatmap time.
    let section_ms = rosu_pp_2025::osu::OsuStrains::SECTION_LEN;
    let first_obj_t = map.objects.first().map_or(0.0, |o| o.start_time);
    let last_obj_end = map
        .objects
        .last()
        .map_or(first_obj_t, |o| o.end_time)
        .max(first_obj_t);
    let first_diff_t = map
        .objects
        .get(1)
        .or_else(|| map.objects.first())
        .map_or(0.0, |o| o.start_time);
    let section_end_0 = ((first_diff_t / clock_rate) / section_ms).ceil() * section_ms;

    // Downsample to at most 180 points for smooth, compact scrubber graph
    let step = (n / 180).max(1);
    let mut out = Vec::with_capacity((n / step) + 3);

    let first_pt_t = ((section_end_0 - 0.5 * section_ms) * clock_rate)
        .clamp(first_obj_t, last_obj_end)
        .round();
    if first_pt_t > first_obj_t + 1.0 {
        out.push(StrainPoint {
            time_ms: first_obj_t.round(),
            aim: 0.0,
            speed: 0.0,
            total: 0.0,
        });
    } else if first_pt_t > 0.0 {
        let lead_in = (first_pt_t - section_ms * clock_rate).max(0.0).round();
        if lead_in < first_pt_t {
            out.push(StrainPoint {
                time_ms: lead_in,
                aim: 0.0,
                speed: 0.0,
                total: 0.0,
            });
        }
    }

    let mut i = 0;
    while i < n {
        let end = (i + step).min(n);
        let mut aim_max = 0.0f64;
        let mut spd_max = 0.0f64;
        for j in i..end {
            if osu.aim[j] > aim_max {
                aim_max = osu.aim[j];
            }
            if osu.speed[j] > spd_max {
                spd_max = osu.speed[j];
            }
        }
        let mid_idx = ((i + end - 1) as f64) * 0.5;
        let time_ms = ((section_end_0 + (mid_idx - 0.5) * section_ms) * clock_rate)
            .clamp(first_obj_t, last_obj_end)
            .round();
        out.push(StrainPoint {
            time_ms,
            aim: round2_f32(aim_max as f32),
            speed: round2_f32(spd_max as f32),
            total: round2_f32((aim_max + spd_max) as f32),
        });
        i = end;
    }

    if let Some(last) = out.last()
        && last.total > 0.0
    {
        let taper_t = (last.time_ms + section_ms * clock_rate)
            .min(last_obj_end)
            .round();
        if taper_t > last.time_ms {
            out.push(StrainPoint {
                time_ms: taper_t,
                aim: 0.0,
                speed: 0.0,
                total: 0.0,
            });
        }
    }

    out
}

#[inline]
fn round2(v: f64) -> f64 {
    if !v.is_finite() {
        return 0.0;
    }
    (v * 100.0).round() / 100.0
}

#[inline]
fn round2_f32(v: f32) -> f32 {
    if !v.is_finite() {
        return 0.0;
    }
    (v * 100.0).round() / 100.0
}
