//! Replay fail classification shared by the Replay/Miss Analyzer and the Danser render queue.
//!
//! Distinguishes between:
//! - [`FailKind::None`]: completed plays, NoFail/Relax/Autoplay plays, and EZ extra-life revives.
//! - [`FailKind::NormalFail`]: normal solo plays where the player died/stopped mid-map.
//!   Analyzer cuts off cleanly at `cutoff_time_ms` (eliminating post-fail phantom misses and
//!   trailing dead animation frames) and Danser limits the render instead of rendering the
//!   remainder of the beatmap.
//! - [`FailKind::MultiplayerFail`]: multiplayer plays where HP reached 0 without NoFail, yet the
//!   player recovered or continued playing through the map. Analyzer and Danser both preserve the
//!   entire map while surfacing the fail timestamp as informational metadata.

use osu_db::Replay;
use serde::Serialize;

use super::{
    beatmap::ParsedBeatmap,
    lazer::LazerRulesetConfig,
    simulate::{ClickEvent, ReplayFrame, decode_replay_frames_from_osr, extract_clicks_and_holds},
};

const MOD_NF: u32 = 1 << 0;
const MOD_EZ: u32 = 1 << 1;
const MOD_RX: u32 = 1 << 7;
const MOD_AT: u32 = 1 << 11;
const MOD_AP: u32 = 1 << 13;
const MOD_CN: u32 = 1 << 22;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FailKind {
    None,
    NormalFail,
    MultiplayerFail,
}

impl FailKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::NormalFail => "normal_fail",
            Self::MultiplayerFail => "multiplayer_fail",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FailInfo {
    pub kind: FailKind,
    /// Unscaled beatmap timestamp (ms) where the player failed (set for both NormalFail & MultiplayerFail).
    pub fail_time_ms: Option<f64>,
    /// Unscaled beatmap cutoff timestamp (ms) for NormalFail (trim frames & stop simulating misses past this).
    pub cutoff_time_ms: Option<f64>,
    /// Upper bound on evaluated hit-object count for NormalFail when `.osr` judged counts stopped early.
    pub max_objects: Option<usize>,
    /// Clock rate of the play (1.5 DT/NC, 0.75 HT, 1.0 otherwise) for downstream time scaling.
    pub clock_rate: f64,
}

impl FailInfo {
    pub const fn none(clock_rate: f64) -> Self {
        Self {
            kind: FailKind::None,
            fail_time_ms: None,
            cutoff_time_ms: None,
            max_objects: None,
            clock_rate,
        }
    }
}

/// Parse `.osr` `life_graph` (`"time|hp,time|hp,..."`) into sorted `(time_ms, hp)` points.
pub fn parse_life_graph(raw: Option<&str>) -> Vec<(f64, f32)> {
    let Some(s) = raw else {
        return Vec::new();
    };
    let mut pts = Vec::new();
    for seg in s.split(',') {
        let seg = seg.trim();
        if seg.is_empty() {
            continue;
        }
        let Some((t_str, hp_str)) = seg.split_once('|') else {
            continue;
        };
        let Ok(t) = t_str.trim().parse::<f64>() else {
            continue;
        };
        let Ok(hp) = hp_str.trim().parse::<f32>() else {
            continue;
        };
        if t.is_finite() && hp.is_finite() {
            pts.push((t, hp));
        }
    }
    pts.sort_by(|a, b| a.0.total_cmp(&b.0));
    pts
}

/// Trim trailing off-playfield dead frames (`keys == 0` well past the last click) on a NormalFail.
fn trim_trailing_offscreen_dead_tail(
    frames: &[ReplayFrame],
    last_click_time: Option<f64>,
    cutoff: f64,
    clock_rate: f64,
    is_auto_or_rx: bool,
) -> f64 {
    if is_auto_or_rx || frames.is_empty() {
        return cutoff;
    }
    let Some(lc) = last_click_time else {
        return cutoff;
    };
    let min_tail_start = lc + 250.0 * clock_rate;
    if cutoff <= min_tail_start {
        return cutoff;
    }

    // Walk backwards from `cutoff` while frames have zero keys held and lie outside the playfield
    // (cursor dropped off-screen / moved to Retry/Quit after player stopped playing).
    let end_idx = frames.partition_point(|f| f.time <= cutoff + 1.0);
    if end_idx == 0 {
        return cutoff;
    }
    let mut idx = end_idx;
    while idx > 0 {
        let f = frames[idx - 1];
        if f.time <= min_tail_start {
            break;
        }
        let offscreen = f.y > 390.0 || f.y < -10.0 || f.x < -10.0 || f.x > 522.0;
        if f.keys == 0 && offscreen {
            idx -= 1;
        } else {
            break;
        }
    }
    if idx < end_idx && idx > 0 {
        frames[idx - 1].time.min(cutoff)
    } else {
        cutoff
    }
}

/// Trim osu!lazer's fail-animation clock-slowdown tail (`dt` collapsing to `3 -> 2 -> 1 -> 0`
/// with `keys == 0` past the last click) on a `NormalFail`.
fn trim_lazer_fail_slowdown_tail(
    frames: &[ReplayFrame],
    last_click_time: Option<f64>,
    cutoff: f64,
    is_lazer: bool,
    is_auto_or_rx: bool,
) -> f64 {
    if !is_lazer || is_auto_or_rx || frames.len() < 12 {
        return cutoff;
    }
    let Some(lc) = last_click_time else {
        return cutoff;
    };
    let end_idx = frames.partition_point(|f| f.time <= cutoff + 1.0);
    if end_idx < 12 || frames[end_idx - 1].time <= lc + 200.0 {
        return cutoff;
    }
    // Check if the final >=6 frame deltas collapsed to <=2.5ms with keys == 0 (lazer fail slowdown).
    let tail_check_start = end_idx - 6;
    let collapsed = (tail_check_start..end_idx)
        .all(|i| frames[i].keys == 0 && (frames[i].time - frames[i - 1].time) <= 2.5);
    if !collapsed {
        return cutoff;
    }
    // Walk backwards while keys == 0 and dt remains compressed (<= 6ms) past last_click_time.
    let mut idx = end_idx - 1;
    while idx > 1 && frames[idx].time > lc + 120.0 {
        let dt = frames[idx].time - frames[idx - 1].time;
        if frames[idx].keys == 0 && dt <= 6.0 {
            idx -= 1;
        } else {
            break;
        }
    }
    frames[idx].time.min(cutoff)
}

/// Classify fail kind using both parsed `.osr` data and osu!lazer `ScoreInfo` ruleset metadata.
pub fn detect_replay_fail_with_config(
    map: &ParsedBeatmap,
    replay: &Replay,
    frames: &[ReplayFrame],
    clicks: &[ClickEvent],
    cfg: &LazerRulesetConfig,
) -> FailInfo {
    let clock_rate = map.clock_rate.clamp(0.25, 4.0);
    let map_obj_count = map.objects.len();
    if map_obj_count == 0 || frames.is_empty() {
        return FailInfo::none(clock_rate);
    }

    let mods = replay.mods.bits();
    let cannot_fail = cfg.has_no_fail
        || cfg.has_auto_or_relax
        || (mods & (MOD_NF | MOD_RX | MOD_AT | MOD_AP | MOD_CN)) != 0;
    if cannot_fail {
        return FailInfo::none(clock_rate);
    }

    let is_auto_or_rx = cfg.has_auto_or_relax || (mods & (MOD_RX | MOD_AT | MOD_AP | MOD_CN)) != 0;
    let has_ez = cfg.has_easy || (mods & MOD_EZ) != 0;
    let easy_max_revives = if has_ez {
        if cfg.is_lazer {
            cfg.easy_retries as usize
        } else {
            cfg.easy_retries.max(2) as usize
        }
    } else {
        0
    };

    let map_first_obj_start = map.objects[0].start_time;
    let map_last_obj_start = map.objects[map_obj_count - 1].start_time;
    let map_last_obj_end = map.objects[map_obj_count - 1].end_time;

    let header_judged = replay.count_300 as usize
        + replay.count_100 as usize
        + replay.count_50 as usize
        + replay.count_miss as usize;
    let judged_total = cfg.judged_objects.unwrap_or(header_judged);
    let has_incomplete_judgments = judged_total > 0 && judged_total < map_obj_count;
    let judged_cap = has_incomplete_judgments
        .then(|| map.objects[judged_total - 1].end_time + map.hit_window_50);

    let last_frame_time = frames.last().map_or(0.0, |f| f.time);
    let last_click_time = clicks.last().map(|c| c.time);

    let life_pts = parse_life_graph(replay.life_graph.as_deref());
    let first_zero_time = life_pts
        .iter()
        .find(|&&(_, hp)| hp <= 0.001)
        .map(|&(t, _)| t);
    let zero_count = life_pts.iter().filter(|&&(_, hp)| hp <= 0.001).count();
    let last_life = life_pts.last().copied();
    let ends_at_zero = last_life.is_some_and(|(_, hp)| hp <= 0.001);
    let recovered_after_zero =
        first_zero_time.is_some_and(|fz| life_pts.iter().any(|&(t, hp)| t > fz && hp > 0.01));

    let terminal_zero_start = if ends_at_zero {
        let mut start_t = last_life.unwrap().0;
        for &(t, hp) in life_pts.iter().rev() {
            if hp <= 0.001 {
                start_t = t;
            } else {
                break;
            }
        }
        Some(start_t)
    } else {
        None
    };

    let terminal_zero_span_ms = match (terminal_zero_start, last_life) {
        (Some(tzs), Some((last_lt, _))) => (last_lt - tzs).max(0.0),
        _ => 0.0,
    };

    let finalize_normal_cutoff = |mut cutoff: f64| -> FailInfo {
        if let Some(jcap) = judged_cap {
            cutoff = cutoff.min(jcap);
        }
        cutoff = trim_lazer_fail_slowdown_tail(
            frames,
            last_click_time,
            cutoff,
            cfg.is_lazer,
            is_auto_or_rx,
        );
        cutoff = trim_trailing_offscreen_dead_tail(
            frames,
            last_click_time,
            cutoff,
            clock_rate,
            is_auto_or_rx,
        );
        cutoff = cutoff.max(map_first_obj_start.min(last_frame_time));
        FailInfo {
            kind: FailKind::NormalFail,
            fail_time_ms: Some(cutoff),
            cutoff_time_ms: Some(cutoff),
            max_objects: has_incomplete_judgments.then_some(judged_total),
            clock_rate,
        }
    };

    // Case 1: Life graph recorded at least one HP == 0 point.
    if let Some(first_zero) = first_zero_time {
        let ref_zero = terminal_zero_start.unwrap_or(first_zero);

        let clicks_continued_past_zero =
            !is_auto_or_rx && last_click_time.is_some_and(|c| c > ref_zero + 2500.0 * clock_rate);
        let frames_continued_past_zero = last_frame_time > ref_zero + 3500.0 * clock_rate;
        let life_continued_at_zero = terminal_zero_span_ms > 3500.0 * clock_rate;
        let reached_map_end_long_after_zero = last_frame_time
            >= map_last_obj_start - 1500.0 * clock_rate
            && ref_zero < map_last_obj_start - 4000.0 * clock_rate;

        let continued_past_terminal_zero = clicks_continued_past_zero
            || frames_continued_past_zero
            || life_continued_at_zero
            || reached_map_end_long_after_zero;

        if ends_at_zero && !continued_past_terminal_zero {
            let tzs = terminal_zero_start.unwrap_or(first_zero);
            let mut cutoff = last_frame_time.min(tzs);
            if let Some(lc) = last_click_time
                && lc <= tzs + 500.0 * clock_rate
                && lc <= last_frame_time
                && lc > cutoff
            {
                cutoff = lc;
            }
            return finalize_normal_cutoff(cutoff);
        }

        // HP hit 0, but play continued or recovered.
        // EZ mod grants extra lives with instant HP recovery — not a multiplayer fail.
        if has_ez && recovered_after_zero && !ends_at_zero && zero_count <= easy_max_revives {
            return FailInfo::none(clock_rate);
        }

        return FailInfo {
            kind: FailKind::MultiplayerFail,
            fail_time_ms: Some(first_zero),
            cutoff_time_ms: None,
            max_objects: None,
            clock_rate,
        };
    }

    // Case 2: Authoritative osu!lazer ScoreInfo rank.
    // A lazer pass rank (XH/X/SH/S/A/B/C/D) with no HP=0 life_graph points is NEVER a NormalFail.
    if cfg.is_pass_rank() {
        return FailInfo::none(clock_rate);
    }
    if cfg.lazer_rank.as_deref() == Some("F") {
        let played_to_end = !has_incomplete_judgments
            && last_frame_time >= map_last_obj_start - 1500.0 * clock_rate;
        if played_to_end {
            return FailInfo {
                kind: FailKind::MultiplayerFail,
                fail_time_ms: last_click_time.or(Some(last_frame_time)),
                cutoff_time_ms: None,
                max_objects: None,
                clock_rate,
            };
        }
        return finalize_normal_cutoff(last_frame_time);
    }

    // Case 3: No `0.0` in life_graph (either life_graph is absent — API/lazer — or play ended early).
    // Never classify a completed replay (all beatmap objects judged) as a NormalFail when life_graph is empty.
    if judged_total >= map_obj_count {
        return FailInfo::none(clock_rate);
    }
    let ended_early_by_frames = last_frame_time < map_last_obj_start - 2500.0 * clock_rate;
    let ended_early_with_incomplete_hits = has_incomplete_judgments
        && (last_frame_time < map_last_obj_start - 500.0 * clock_rate
            || (!is_auto_or_rx
                && last_click_time.is_some_and(|c| c < map_last_obj_start - 1500.0 * clock_rate)
                && last_frame_time < map_last_obj_end));

    if ended_early_with_incomplete_hits || (life_pts.is_empty() && ended_early_by_frames) {
        return finalize_normal_cutoff(last_frame_time);
    }

    FailInfo::none(clock_rate)
}

/// Fast standalone helper for the Danser render queue (`process.rs`) using the exact same
/// fail classifier and osu!lazer `ScoreInfo` parser as the Replay/Miss Analyzer.
pub fn detect_osr_fail_for_render(osr_bytes: &[u8], osu_bytes: &[u8]) -> Option<FailInfo> {
    let replay = Replay::from_bytes(osr_bytes).ok()?;
    if replay.mode != osu_db::Mode::Standard {
        return None;
    }
    let cfg = LazerRulesetConfig::from_osr(&replay, osr_bytes);
    let map = ParsedBeatmap::parse_with_lazer(osu_bytes, replay.mods.bits(), &cfg).ok()?;
    let frames = decode_replay_frames_from_osr(&replay, Some(osr_bytes)).ok()?;
    if frames.is_empty() {
        return None;
    }
    let (clicks, _, _, _) = extract_clicks_and_holds(&frames);
    Some(detect_replay_fail_with_config(
        &map, &replay, &frames, &clicks, &cfg,
    ))
}

/// Compute a safe unscaled beatmap `-end` ceiling (in seconds) for Danser on a `NormalFail`.
///
/// Danser's `-end` flag operates in unscaled beatmap seconds (same clock as hit objects).
/// With `IgnoreFailsInReplays: false`, Danser runs the ~2.4s real-time fail animation and stops
/// natively; this ceiling guarantees Danser still stops shortly after fail even if internal HP
/// simulation diverges slightly from osu!.
pub fn compute_normal_fail_render_end_secs(
    fail: &FailInfo,
    map_last_obj_ms: f64,
    user_start_sec: u32,
    user_end_sec: u32,
) -> Option<u32> {
    if user_end_sec > 0 || fail.kind != FailKind::NormalFail {
        return None;
    }
    let fail_ms = fail.cutoff_time_ms.or(fail.fail_time_ms)?;
    if !fail_ms.is_finite() || fail_ms <= 0.0 {
        return None;
    }
    // Give ~4.0 real seconds (~4.0 * clock_rate beatmap seconds) after fail so Danser's native
    // 2.4s fail animation completes smoothly without clipping, while capping runaway renders.
    let grace_ms = 4000.0 * fail.clock_rate.clamp(0.5, 2.0);
    let target_secs = ((fail_ms + grace_ms) / 1000.0).ceil().max(1.0) as u32;
    if target_secs <= user_start_sec.saturating_add(1) {
        return None;
    }
    if map_last_obj_ms > 0.0 {
        let map_end_secs = (map_last_obj_ms / 1000.0).ceil() as u32;
        if target_secs >= map_end_secs {
            return None;
        }
    }
    Some(target_secs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::analyzer::{analyze_osr_with_beatmap, simulate::simulate_replay};
    use osu_db::{ModSet, Mode, replay::Action};

    const MULTI_NOTE_OSU: &str = "\
osu file format v14

[General]
AudioFilename: audio.mp3
StackLeniency: 0.7

[Metadata]
Title:Fail Test Song
Artist:Tester
Creator:Mapper
Version:Extra
BeatmapID:11111
BeatmapSetID:22222

[Difficulty]
HPDrainRate:6
CircleSize:4
OverallDifficulty:9
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1

[TimingPoints]
0,500,4,1,0,100,1,0

[HitObjects]
256,192,1000,1,0,0:0:0:0:
320,192,1500,1,0,0:0:0:0:
380,192,2000,1,0,0:0:0:0:
256,192,2500,1,0,0:0:0:0:
200,192,3000,1,0,0:0:0:0:
150,192,3500,1,0,0:0:0:0:
256,192,10000,1,0,0:0:0:0:
320,192,20000,1,0,0:0:0:0:
380,192,30000,1,0,0:0:0:0:
256,192,40000,1,0,0:0:0:0:
";

    fn build_replay(
        mods: u32,
        c300: u16,
        cmiss: u16,
        life_graph: Option<&str>,
        actions: Vec<Action>,
    ) -> Vec<u8> {
        let mut raw_header = Vec::new();
        raw_header.push(0u8);
        raw_header.extend_from_slice(&20240101u32.to_le_bytes());
        raw_header.extend_from_slice(&[0x0b, 8]);
        raw_header.extend_from_slice(b"deadbeef");
        raw_header.extend_from_slice(&[0x0b, 6]);
        raw_header.extend_from_slice(b"Tester");
        raw_header.extend_from_slice(&[0x0b, 8]);
        raw_header.extend_from_slice(b"cafebabe");
        raw_header.extend_from_slice(&c300.to_le_bytes());
        raw_header.extend_from_slice(&0u16.to_le_bytes());
        raw_header.extend_from_slice(&0u16.to_le_bytes());
        raw_header.extend_from_slice(&0u16.to_le_bytes());
        raw_header.extend_from_slice(&0u16.to_le_bytes());
        raw_header.extend_from_slice(&cmiss.to_le_bytes());
        raw_header.extend_from_slice(&50000u32.to_le_bytes());
        raw_header.extend_from_slice(&2u16.to_le_bytes());
        raw_header.push(0u8);
        raw_header.extend_from_slice(&mods.to_le_bytes());
        raw_header.push(0x00); // overwritten below
        raw_header.extend_from_slice(&638_000_000_000_000_000i64.to_le_bytes());
        let comp = {
            use std::fmt::Write as _;
            use xz2::stream::{LzmaOptions, Stream};
            use xz2::write::XzEncoder;
            let mut text = String::new();
            for a in &actions {
                let _ = write!(text, "{}|{}|{}|{},", a.delta, a.x, a.y, a.z);
            }
            let opts = LzmaOptions::new_preset(1).unwrap();
            let stream = Stream::new_lzma_encoder(&opts).unwrap();
            let mut enc = XzEncoder::new_stream(Vec::new(), stream);
            std::io::Write::write_all(&mut enc, text.as_bytes()).unwrap();
            enc.finish().unwrap()
        };
        raw_header.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        raw_header.extend_from_slice(&comp);
        raw_header.extend_from_slice(&0u64.to_le_bytes());

        let mut r = Replay::from_bytes(&raw_header).expect("parse seed");
        assert_eq!(r.mode, Mode::Standard);
        r.mods = ModSet::from_bits(mods);
        r.life_graph = life_graph.map(str::to_owned);
        r.raw_replay_data = Some(comp);
        let mut buf = Vec::new();
        r.to_writer(&mut buf, None).expect("serialize");
        buf
    }

    #[test]
    fn test_normal_solo_fail_with_life_graph_eliminates_post_fail_misses_and_caps_render() {
        // Simulates osu!stable normal fail: hit obj 0 (@1000), miss obj 1 (@1500), hit obj 2 (@2000),
        // frames stop at 2050, life_graph writes 0.0 at 2450 (400ms later during fail slowdown),
        // while objs 3 (@2500), 4 (@3000), 5 (@3500) .. 9 (@40000) were NOT played.
        let actions = vec![
            Action {
                delta: 0,
                x: 256.0,
                y: -500.0,
                z: 0.0,
            }, // intro sentinel (must be stripped!)
            Action {
                delta: 5000,
                x: 256.0,
                y: -500.0,
                z: 0.0,
            }, // intro sentinel (must be stripped!)
            Action {
                delta: -4005,
                x: 256.0,
                y: 192.0,
                z: 0.0,
            }, // t=995
            Action {
                delta: 5,
                x: 256.0,
                y: 192.0,
                z: 4.0,
            }, // t=1000 hit obj 0
            Action {
                delta: 20,
                x: 256.0,
                y: 192.0,
                z: 0.0,
            },
            Action {
                delta: 480,
                x: 450.0,
                y: 192.0,
                z: 8.0,
            }, // t=1500 misaim obj 1
            Action {
                delta: 20,
                x: 450.0,
                y: 192.0,
                z: 0.0,
            },
            Action {
                delta: 480,
                x: 380.0,
                y: 192.0,
                z: 4.0,
            }, // t=2000 hit obj 2
            Action {
                delta: 50,
                x: 380.0,
                y: 192.0,
                z: 0.0,
            }, // t=2050 last frame at death
        ];
        let osr = build_replay(0, 2, 2, Some("1000|1,2000|0.2,2450|0,"), actions);

        let analysis = analyze_osr_with_beatmap(
            "00112233445566778899aabb".to_owned(),
            osr.clone(),
            "fail.osr".to_owned(),
            MULTI_NOTE_OSU.as_bytes(),
            22222,
            11111,
            None,
            None,
            None,
            None,
        )
        .expect("analysis ok");

        assert_eq!(analysis.payload.replay.fail_kind, FailKind::NormalFail);
        assert_eq!(analysis.payload.replay.grade, "F");
        assert!((analysis.payload.replay.fail_time_ms.unwrap() - 2050.0).abs() < 1.0);
        assert!(analysis.payload.replay.duration_ms < 2500.0);
        assert!(analysis.payload.replay.map_duration_ms >= 40000.0);
        // Leading (256, -500) sentinel frames must be stripped!
        assert!(analysis.frames.iter().all(|f| f.y > -400.0));
        // Only the genuine miss on obj 1 (@1500) is recorded; objs 3..9 are NOT phantom misses!
        assert_eq!(analysis.payload.misses.len(), 1);
        assert_eq!(analysis.payload.misses[0].object_index, 1);

        // Render helper returns a safe end cap (~6-7s instead of 40s!)
        let fi = detect_osr_fail_for_render(&osr, MULTI_NOTE_OSU.as_bytes()).unwrap();
        assert_eq!(fi.kind, FailKind::NormalFail);
        let end_sec = compute_normal_fail_render_end_secs(&fi, 40000.0, 0, 0).unwrap();
        assert!((6..=8).contains(&end_sec), "unexpected end_sec={end_sec}");
        // Explicit user `-end` override is always respected
        assert!(compute_normal_fail_render_end_secs(&fi, 40000.0, 0, 15).is_none());
    }

    #[test]
    fn test_normal_fail_trims_post_fail_lazer_cursor_drop_frames_and_misses() {
        // Simulates osu!lazer normal fail where frames keep recording for 2.2s after death at t=2100
        // while cursor falls down (y -> 450) with keys=0 and objs 3 (@2500), 4 (@3000), 5 (@3500) fly by.
        let actions = vec![
            Action {
                delta: 995,
                x: 256.0,
                y: 192.0,
                z: 0.0,
            },
            Action {
                delta: 5,
                x: 256.0,
                y: 192.0,
                z: 4.0,
            }, // t=1000 hit obj 0
            Action {
                delta: 20,
                x: 256.0,
                y: 192.0,
                z: 0.0,
            },
            Action {
                delta: 480,
                x: 450.0,
                y: 192.0,
                z: 8.0,
            }, // t=1500 miss obj 1
            Action {
                delta: 20,
                x: 450.0,
                y: 192.0,
                z: 0.0,
            },
            Action {
                delta: 480,
                x: 380.0,
                y: 192.0,
                z: 4.0,
            }, // t=2000 hit obj 2
            Action {
                delta: 100,
                x: 380.0,
                y: 240.0,
                z: 0.0,
            }, // t=2100 fail!
            // Post-fail cursor drop frames (2.2s after fail with keys=0)
            Action {
                delta: 500,
                x: 380.0,
                y: 340.0,
                z: 0.0,
            }, // t=2600
            Action {
                delta: 500,
                x: 380.0,
                y: 410.0,
                z: 0.0,
            }, // t=3100
            Action {
                delta: 500,
                x: 380.0,
                y: 460.0,
                z: 0.0,
            }, // t=3600
            Action {
                delta: 700,
                x: 380.0,
                y: 480.0,
                z: 0.0,
            }, // t=4300
        ];
        // Both WITH life_graph (0 at 2100) AND WITHOUT life_graph (judged_total = 3 < 10)
        for lg in [Some("1000|1,2100|0,2800|0,"), None] {
            let osr = build_replay(0, 2, 1, lg, actions.clone());
            let replay = Replay::from_bytes(&osr).unwrap();
            let map = ParsedBeatmap::parse(MULTI_NOTE_OSU.as_bytes(), 0).unwrap();
            let sim = simulate_replay(&map, &replay);
            assert_eq!(sim.fail.kind, FailKind::NormalFail, "lg={lg:?}");
            assert_eq!(
                sim.misses.len(),
                1,
                "should keep only real miss on obj 1, lg={lg:?}"
            );
            assert_eq!(sim.misses[0].object_index, 1);
            assert!(
                sim.frames.last().unwrap().time <= 2150.0,
                "post-fail cursor-drop frames should be trimmed (got {}, lg={lg:?})",
                sim.frames.last().unwrap().time
            );
        }
    }

    #[test]
    fn test_multiplayer_fail_recovered_and_unrecovered_preserve_full_map() {
        // Multiplayer fail WITHOUT NoFail: HP hits 0 at t=2000, yet player keeps playing all the way to t=40000!
        let actions = vec![
            Action {
                delta: 1000,
                x: 256.0,
                y: 192.0,
                z: 4.0,
            },
            Action {
                delta: 20,
                x: 256.0,
                y: 192.0,
                z: 0.0,
            },
            Action {
                delta: 980,
                x: 380.0,
                y: 192.0,
                z: 4.0,
            }, // t=2000
            Action {
                delta: 20,
                x: 380.0,
                y: 192.0,
                z: 0.0,
            },
            Action {
                delta: 7980,
                x: 256.0,
                y: 192.0,
                z: 4.0,
            }, // t=10000
            Action {
                delta: 20,
                x: 256.0,
                y: 192.0,
                z: 0.0,
            },
            Action {
                delta: 9980,
                x: 320.0,
                y: 192.0,
                z: 4.0,
            }, // t=20000
            Action {
                delta: 20,
                x: 320.0,
                y: 192.0,
                z: 0.0,
            },
            Action {
                delta: 9980,
                x: 380.0,
                y: 192.0,
                z: 4.0,
            }, // t=30000
            Action {
                delta: 20,
                x: 380.0,
                y: 192.0,
                z: 0.0,
            },
            Action {
                delta: 9980,
                x: 256.0,
                y: 192.0,
                z: 4.0,
            }, // t=40000
            Action {
                delta: 500,
                x: 256.0,
                y: 192.0,
                z: 0.0,
            }, // t=40500
        ];
        // Case A: HP recovered after 0 (like real multiplayer revive)
        // Case B: HP stayed 0 all the way to map end in multiplayer
        for lg in [
            "1000|1,2000|0,10000|0,20000|0.5,40000|1,",
            "1000|1,2000|0,10000|0,20000|0,30000|0,40000|0,",
        ] {
            let osr = build_replay(0, 6, 4, Some(lg), actions.clone());
            let analysis = analyze_osr_with_beatmap(
                "00112233445566778899aabb".to_owned(),
                osr.clone(),
                "multi.osr".to_owned(),
                MULTI_NOTE_OSU.as_bytes(),
                22222,
                11111,
                None,
                None,
                None,
                None,
            )
            .expect("analysis ok");

            assert_eq!(
                analysis.payload.replay.fail_kind,
                FailKind::MultiplayerFail,
                "lg={lg}"
            );
            assert_eq!(analysis.payload.replay.fail_time_ms, Some(2000.0));
            // Entire map is preserved!
            assert!(analysis.payload.replay.duration_ms >= 40000.0);
            assert_eq!(analysis.payload.hits.len(), 10);
            assert_eq!(analysis.payload.objects.len(), 10);

            // Render end cap must NOT cut off multiplayer fail!
            let fi = detect_osr_fail_for_render(&osr, MULTI_NOTE_OSU.as_bytes()).unwrap();
            assert_eq!(fi.kind, FailKind::MultiplayerFail);
            assert!(compute_normal_fail_render_end_secs(&fi, 40000.0, 0, 0).is_none());
        }
    }

    #[test]
    fn test_nofail_and_ez_revive_are_not_classified_as_normal_fail() {
        let actions = vec![
            Action {
                delta: 1000,
                x: 256.0,
                y: 192.0,
                z: 4.0,
            },
            Action {
                delta: 39500,
                x: 256.0,
                y: 192.0,
                z: 0.0,
            },
        ];
        // NoFail with HP hitting 0 -> FailKind::None
        let nf_osr = build_replay(
            MOD_NF,
            5,
            5,
            Some("1000|1,15000|0,40000|0.2,"),
            actions.clone(),
        );
        let nf_fi = detect_osr_fail_for_render(&nf_osr, MULTI_NOTE_OSU.as_bytes()).unwrap();
        assert_eq!(nf_fi.kind, FailKind::None);

        // EZ extra-life revive (1 zero point then recovered, finished map) -> FailKind::None
        let ez_osr = build_replay(
            MOD_EZ,
            8,
            2,
            Some("1000|1,15000|0,17000|0.8,40000|1,"),
            actions,
        );
        let ez_fi = detect_osr_fail_for_render(&ez_osr, MULTI_NOTE_OSU.as_bytes()).unwrap();
        assert_eq!(ez_fi.kind, FailKind::None);
    }

    #[test]
    fn test_dt_normal_fail_render_end_uses_unscaled_beatmap_seconds() {
        // DT mod (64): clock_rate = 1.5; failed at 20,000ms beatmap time on a 40,000ms map.
        let actions = vec![
            Action {
                delta: 1000,
                x: 256.0,
                y: 192.0,
                z: 4.0,
            },
            Action {
                delta: 19000,
                x: 320.0,
                y: 192.0,
                z: 4.0,
            }, // t=20000
            Action {
                delta: 50,
                x: 320.0,
                y: 192.0,
                z: 0.0,
            },
        ];
        let osr = build_replay(64, 7, 1, Some("1000|1,20300|0,"), actions);
        let fi = detect_osr_fail_for_render(&osr, MULTI_NOTE_OSU.as_bytes()).unwrap();
        assert_eq!(fi.kind, FailKind::NormalFail);
        assert!((fi.clock_rate - 1.5).abs() < 1e-6);
        // 20.05s + 4.0*1.5s = 26.05s -> ceil = 27s (unscaled beatmap seconds!)
        let end_sec = compute_normal_fail_render_end_secs(&fi, 40000.0, 0, 0).unwrap();
        assert_eq!(end_sec, 27);
    }
}
