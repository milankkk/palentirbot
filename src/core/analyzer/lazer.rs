//! osu!lazer `.osr` `ScoreInfo` JSON footer parser and ruleset configuration.
//!
//! osu!lazer (`version >= 30_000_000`) appends a 4-byte length prefix followed by an LZMA1-compressed
//! UTF-8 JSON `ScoreInfo` object after the standard 8-byte `online_score_id` field. Parsing it gives
//! authoritative lazer rank, Classic (`CL`) sub-settings, custom DT/NC/HT/DC `speed_change`,
//! Difficulty Adjust (`DA`) overrides, Mirror (`MR`) reflection, and lazer-only mods.

use std::io::Read;

use osu_db::Replay;
use serde::Deserialize;
use xz2::read::XzDecoder;
use xz2::stream::Stream;

use crate::core::replay_queue::is_lazer_replay;

use super::simulate::ReplayFrame;

const MAX_LAZER_JSON_BYTES: usize = 1024 * 1024; // 1 MiB safety cap against malformed payloads
const MAX_REPLAY_FRAME_TEXT_BYTES: usize = 64 * 1024 * 1024; // 64 MiB cap (supports 1h+ marathons)
const MOD_NF: u32 = 1 << 0;
const MOD_EZ: u32 = 1 << 1;
const MOD_RX: u32 = 1 << 7;
const MOD_AT: u32 = 1 << 11;
const MOD_AP: u32 = 1 << 13;
const MOD_CN: u32 = 1 << 22;
const MOD_SCORE_V2: u32 = 1 << 29;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LazerModSpec {
    pub acronym: String,
    pub speed_change: Option<f64>,
    pub da_cs: Option<f64>,
    pub da_ar: Option<f64>,
    pub da_od: Option<f64>,
    pub da_hp: Option<f64>,
    pub da_extended_limits: Option<bool>,
    pub classic_no_slider_head_accuracy: Option<bool>,
    pub classic_note_lock: Option<bool>,
    pub classic_health: Option<bool>,
    pub ez_retries: Option<u32>,
    pub mirror_reflection: Option<u8>,
    pub hd_only_fade_approach_circles: Option<bool>,
    pub rd_seed: Option<i64>,
    pub rd_angle_sharpness: Option<f64>,
    pub tp_seed: Option<i64>,
}

fn json_as_u32(v: &serde_json::Value) -> Option<u32> {
    v.as_u64().and_then(|n| u32::try_from(n).ok()).or_else(|| {
        v.as_f64()
            .filter(|f| f.is_finite() && *f >= 0.0 && *f <= f64::from(u32::MAX))
            .map(|f| f.round() as u32)
    })
}

fn json_as_i64(v: &serde_json::Value) -> Option<i64> {
    v.as_i64()
        .or_else(|| v.as_u64().and_then(|n| i64::try_from(n).ok()))
        .or_else(|| {
            v.as_f64()
                .filter(|f| f.is_finite() && *f >= i32::MIN as f64 && *f <= i32::MAX as f64)
                .map(|f| f.round() as i64)
        })
}

impl LazerModSpec {
    fn from_entry(
        acronym: &str,
        settings: Option<&serde_json::Map<String, serde_json::Value>>,
    ) -> Option<Self> {
        let ac = acronym.trim().to_ascii_uppercase();
        if ac.is_empty() {
            return None;
        }
        let mut spec = Self {
            acronym: ac.clone(),
            ..Default::default()
        };

        let Some(s) = settings else {
            return Some(spec);
        };

        match ac.as_str() {
            "DT" | "NC" | "HT" | "DC" => {
                spec.speed_change = s
                    .get("speed_change")
                    .and_then(|v| v.as_f64())
                    .filter(|v| v.is_finite() && *v > 0.1 && *v <= 4.0);
            }
            "DA" => {
                spec.da_cs = s
                    .get("circle_size")
                    .and_then(|v| v.as_f64())
                    .filter(|v| v.is_finite());
                spec.da_ar = s
                    .get("approach_rate")
                    .and_then(|v| v.as_f64())
                    .filter(|v| v.is_finite());
                spec.da_od = s
                    .get("overall_difficulty")
                    .and_then(|v| v.as_f64())
                    .filter(|v| v.is_finite());
                spec.da_hp = s
                    .get("drain_rate")
                    .and_then(|v| v.as_f64())
                    .filter(|v| v.is_finite());
                spec.da_extended_limits = s.get("extended_limits").and_then(|v| v.as_bool());
            }
            "CL" => {
                spec.classic_no_slider_head_accuracy =
                    s.get("no_slider_head_accuracy").and_then(|v| v.as_bool());
                spec.classic_note_lock = s.get("classic_note_lock").and_then(|v| v.as_bool());
                spec.classic_health = s.get("classic_health").and_then(|v| v.as_bool());
            }
            "EZ" => {
                spec.ez_retries = s.get("retries").and_then(json_as_u32).map(|v| v.min(100));
            }
            "MR" => {
                spec.mirror_reflection = s.get("reflection").and_then(|v| {
                    json_as_u32(v).map(|n| n.min(2) as u8).or_else(|| {
                        v.as_str()
                            .map(|raw| match raw.trim().to_ascii_lowercase().as_str() {
                                "1" | "vertical" => 1,
                                "2" | "both" => 2,
                                _ => 0,
                            })
                    })
                });
            }
            "HD" => {
                spec.hd_only_fade_approach_circles = s
                    .get("only_fade_approach_circles")
                    .and_then(|v| v.as_bool());
            }
            "RD" => {
                spec.rd_seed = s.get("seed").and_then(json_as_i64);
                spec.rd_angle_sharpness = s
                    .get("angle_sharpness")
                    .and_then(|v| v.as_f64())
                    .filter(|v| v.is_finite() && *v >= 1.0 && *v <= 10.0);
            }
            "TP" => {
                spec.tp_seed = s.get("seed").and_then(json_as_i64);
            }
            _ => {}
        }

        Some(spec)
    }

    pub fn parse_json_array(value: &serde_json::Value) -> Option<Vec<Self>> {
        let entries: Vec<LazerModEntry> = serde_json::from_value(value.clone()).ok()?;
        Some(
            entries
                .into_iter()
                .filter_map(|e| {
                    let obj = e.settings.as_ref().and_then(|v| v.as_object());
                    Self::from_entry(&e.acronym, obj)
                })
                .collect(),
        )
    }

    pub fn display_token(&self) -> String {
        match self.acronym.as_str() {
            "DT" | "NC" => {
                if let Some(rate) = self.speed_change
                    && (rate - 1.5).abs() > 0.005
                {
                    return format!("{}({rate:.2}x)", self.acronym);
                }
            }
            "HT" | "DC" => {
                if let Some(rate) = self.speed_change
                    && (rate - 0.75).abs() > 0.005
                {
                    return format!("{}({rate:.2}x)", self.acronym);
                }
            }
            _ => {}
        }
        self.acronym.clone()
    }

    pub fn legacy_bit(&self) -> u32 {
        match self.acronym.as_str() {
            "NF" => 1 << 0,
            "EZ" => 1 << 1,
            "TD" => 1 << 2,
            "HD" => 1 << 3,
            "HR" => 1 << 4,
            "SD" => 1 << 5,
            "DT" => 1 << 6,
            "RX" => 1 << 7,
            "HT" => 1 << 8,
            "NC" => (1 << 9) | (1 << 6),
            "FL" => 1 << 10,
            "AT" => 1 << 11,
            "SO" => 1 << 12,
            "AP" => 1 << 13,
            "PF" => (1 << 14) | (1 << 5),
            "TP" => 1 << 23,
            "V2" | "SV2" => 1 << 29,
            _ => 0,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct LazerScoreMeta {
    pub rank: Option<String>,
    pub mods: Vec<LazerModSpec>,
    pub legacy_mod_bits: u32,
    pub large_tick_hits: Option<u32>,
    pub large_tick_misses: Option<u32>,
    pub small_tick_hits: Option<u32>,
    pub slider_end_hits: Option<u32>,
    pub max_great_objects: Option<usize>,
    pub judged_objects: Option<usize>,
    pub lazer_accuracy_pct: Option<f32>,
}

fn resolve_tick_hits(
    hit: Option<u32>,
    miss: Option<u32>,
    max_hit: Option<u32>,
    is_fail: bool,
) -> Option<u32> {
    // On failed scores `maximum_statistics` still contains full-map totals while zero-valued
    // `statistics` entries are omitted; never fabricate hits via `max - missed`.
    if is_fail {
        return hit;
    }
    let max_val = max_hit.unwrap_or(0);
    if hit.is_some() || miss.is_some() || max_val > 0 {
        Some(hit.unwrap_or_else(|| miss.map_or(0, |missed| max_val.saturating_sub(missed))))
    } else {
        None
    }
}

/// Extract authoritative lazer `ScoreInfo` metadata (rank, mods + settings, slider stats, accuracy)
/// from raw `.osr` bytes.
pub fn extract_lazer_score_meta(osr_bytes: &[u8]) -> Option<LazerScoreMeta> {
    let info = parse_lazer_score_info(osr_bytes)?;
    let rank = info
        .rank
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_uppercase);
    let is_fail = rank.as_deref() == Some("F");

    let mods: Vec<LazerModSpec> = info
        .mods
        .iter()
        .filter_map(|m| {
            let obj = m.settings.as_ref().and_then(|v| v.as_object());
            LazerModSpec::from_entry(&m.acronym, obj)
        })
        .collect();
    let legacy_mod_bits = mods.iter().fold(0u32, |acc, m| acc | m.legacy_bit());
    let has_classic_no_slider_head_acc = mods
        .iter()
        .any(|m| m.acronym == "CL" && m.classic_no_slider_head_accuracy != Some(false));

    let stats = info.statistics.as_ref();
    let max_stats = info.maximum_statistics.as_ref();
    let max_great_objects = max_stats.and_then(|m| m.great).filter(|&g| g > 0);
    let judged_objects = stats
        .map(|s| {
            s.great
                .unwrap_or(0)
                .saturating_add(s.ok.unwrap_or(0))
                .saturating_add(s.meh.unwrap_or(0))
                .saturating_add(s.miss.unwrap_or(0))
        })
        .filter(|&sum| sum > 0);

    let max_lt = max_stats.and_then(|m| m.large_tick_hit);
    let max_st = max_stats.and_then(|m| m.small_tick_hit);
    let max_sl = max_stats.and_then(|m| m.slider_tail_hit);

    let large_tick_hits = resolve_tick_hits(
        stats.and_then(|s| s.large_tick_hit),
        stats.and_then(|s| s.large_tick_miss),
        max_lt,
        is_fail,
    );
    let large_tick_misses = stats.and_then(|s| s.large_tick_miss);
    let small_tick_hits = resolve_tick_hits(
        stats.and_then(|s| s.small_tick_hit),
        stats.and_then(|s| s.small_tick_miss),
        max_st,
        is_fail,
    );
    let slider_end_hits = if has_classic_no_slider_head_acc {
        None
    } else {
        resolve_tick_hits(
            stats.and_then(|s| s.slider_tail_hit),
            stats.and_then(|s| s.slider_tail_miss),
            max_sl,
            is_fail,
        )
    };

    let max_lt_val = max_lt.unwrap_or(0);
    let max_st_val = max_st.unwrap_or(0);
    let max_sl_val = if has_classic_no_slider_head_acc {
        0
    } else {
        max_sl.unwrap_or(0)
    };
    let lazer_accuracy_pct = if !is_fail
        && let (Some(s), Some(max_great), Some(judged)) = (stats, max_great_objects, judged_objects)
        && max_great == judged
        && (max_sl_val > 0 || max_lt_val > 0 || max_st_val > 0)
    {
        // Matches rosu-pp & osu!lazer:
        // - WithSliderAcc (no CL or CL with sliderhead acc): slider_tail (150) + large_tick (30)
        // - WithoutSliderAcc (CL default): large_tick (30) + small_tick (10)
        let num = (s.great.unwrap_or(0) as u64) * 300
            + (s.ok.unwrap_or(0) as u64) * 100
            + (s.meh.unwrap_or(0) as u64) * 50
            + u64::from(slider_end_hits.unwrap_or(0)) * 150
            + u64::from(large_tick_hits.unwrap_or(0)) * 30
            + u64::from(small_tick_hits.unwrap_or(0)) * 10;
        let den = (max_great as u64) * 300
            + u64::from(max_sl_val) * 150
            + u64::from(max_lt_val) * 30
            + u64::from(max_st_val) * 10;
        if den > 0 {
            Some(((10_000.0 * (num as f64) / (den as f64)).round() / 100.0) as f32)
        } else {
            None
        }
    } else {
        None
    };

    Some(LazerScoreMeta {
        rank,
        mods,
        legacy_mod_bits,
        large_tick_hits,
        large_tick_misses,
        small_tick_hits,
        slider_end_hits,
        max_great_objects,
        judged_objects,
        lazer_accuracy_pct,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MirrorAxis {
    Horizontal,
    Vertical,
    Both,
}

#[derive(Clone, Debug)]
pub struct LazerRulesetConfig {
    pub is_lazer: bool,
    pub has_classic_mod: bool,
    pub classic_notelock: bool,
    pub no_slider_head_accuracy: bool,
    pub classic_health: bool,
    pub custom_speed_rate: Option<f64>,
    pub da_cs: Option<f64>,
    pub da_ar: Option<f64>,
    pub da_od: Option<f64>,
    pub da_hp: Option<f64>,
    pub has_no_fail: bool,
    pub has_easy: bool,
    pub easy_retries: u32,
    pub has_auto_or_relax: bool,
    pub mirror_axis: Option<MirrorAxis>,
    pub lazer_rank: Option<String>,
    pub max_great_objects: Option<usize>,
    pub judged_objects: Option<usize>,
    pub has_score_info_mods: bool,
    pub mod_acronyms: Vec<String>,
}

impl Default for LazerRulesetConfig {
    fn default() -> Self {
        Self::stable(0)
    }
}

impl LazerRulesetConfig {
    /// Classic osu!stable ruleset configuration.
    pub fn stable(mods: u32) -> Self {
        Self {
            is_lazer: false,
            has_classic_mod: false,
            classic_notelock: true,
            no_slider_head_accuracy: true,
            classic_health: true,
            custom_speed_rate: None,
            da_cs: None,
            da_ar: None,
            da_od: None,
            da_hp: None,
            has_no_fail: (mods & MOD_NF) != 0,
            has_easy: (mods & MOD_EZ) != 0,
            easy_retries: if (mods & MOD_EZ) != 0 { 2 } else { 0 },
            has_auto_or_relax: (mods & (MOD_RX | MOD_AT | MOD_AP | MOD_CN)) != 0,
            mirror_axis: None,
            lazer_rank: None,
            max_great_objects: None,
            judged_objects: None,
            has_score_info_mods: false,
            mod_acronyms: Vec::new(),
        }
    }

    /// Derive ruleset configuration from replay header only (when raw `.osr` bytes aren't available).
    pub fn from_replay_header(replay: &Replay) -> Self {
        let mods = replay.mods.bits();
        if !is_lazer_replay(replay.version) {
            return Self::stable(mods);
        }
        let classic_fallback = (mods & MOD_SCORE_V2) != 0;
        Self {
            is_lazer: true,
            has_classic_mod: classic_fallback,
            classic_notelock: classic_fallback,
            no_slider_head_accuracy: classic_fallback,
            classic_health: classic_fallback,
            custom_speed_rate: None,
            da_cs: None,
            da_ar: None,
            da_od: None,
            da_hp: None,
            has_no_fail: (mods & MOD_NF) != 0,
            has_easy: (mods & MOD_EZ) != 0,
            easy_retries: if (mods & MOD_EZ) != 0 { 2 } else { 0 },
            has_auto_or_relax: (mods & (MOD_RX | MOD_AT | MOD_AP | MOD_CN)) != 0,
            mirror_axis: None,
            lazer_rank: None,
            max_great_objects: None,
            judged_objects: None,
            has_score_info_mods: false,
            mod_acronyms: Vec::new(),
        }
    }

    /// Derive authoritative ruleset configuration from both parsed `Replay` and raw `.osr` bytes
    /// (decoding osu!lazer's trailing LZMA `ScoreInfo` JSON footer when present).
    pub fn from_osr(replay: &Replay, osr_bytes: &[u8]) -> Self {
        let mut cfg = Self::from_replay_header(replay);
        if !cfg.is_lazer {
            return cfg;
        }
        let Some(meta) = extract_lazer_score_meta(osr_bytes) else {
            return cfg;
        };

        // ScoreInfo is authoritative over the legacy bitmask heuristic for Classic mod and mods list.
        cfg.has_classic_mod = false;
        cfg.classic_notelock = false;
        cfg.no_slider_head_accuracy = false;
        cfg.classic_health = false;
        cfg.has_score_info_mods = true;

        cfg.lazer_rank = meta.rank;
        cfg.max_great_objects = meta.max_great_objects;
        cfg.judged_objects = meta.judged_objects;

        for m in meta.mods {
            match m.acronym.as_str() {
                "CL" => {
                    cfg.has_classic_mod = true;
                    cfg.classic_notelock = m.classic_note_lock.unwrap_or(true);
                    cfg.no_slider_head_accuracy = m.classic_no_slider_head_accuracy.unwrap_or(true);
                    cfg.classic_health = m.classic_health.unwrap_or(true);
                }
                "DT" | "NC" => {
                    cfg.custom_speed_rate = Some(m.speed_change.unwrap_or(1.5));
                }
                "HT" | "DC" => {
                    cfg.custom_speed_rate = Some(m.speed_change.unwrap_or(0.75));
                }
                "DA" => {
                    cfg.da_cs = m.da_cs;
                    cfg.da_ar = m.da_ar;
                    cfg.da_od = m.da_od;
                    cfg.da_hp = m.da_hp;
                }
                "NF" => cfg.has_no_fail = true,
                "EZ" => {
                    cfg.has_easy = true;
                    cfg.easy_retries = m.ez_retries.unwrap_or(2);
                }
                "RX" | "AP" | "AT" | "CN" => cfg.has_auto_or_relax = true,
                "MR" => {
                    cfg.mirror_reflection_axis(m.mirror_reflection.unwrap_or(0));
                }
                _ => {}
            }

            cfg.mod_acronyms.push(m.display_token());
        }

        cfg
    }

    fn mirror_reflection_axis(&mut self, refl: u8) {
        self.mirror_axis = Some(match refl {
            1 => MirrorAxis::Vertical,
            2 => MirrorAxis::Both,
            _ => MirrorAxis::Horizontal,
        });
    }

    /// Format mods string preferring authoritative lazer acronyms when available.
    pub fn format_mods_display(&self, legacy_fallback: &str) -> String {
        if self.is_lazer && self.has_score_info_mods {
            if self.mod_acronyms.is_empty() {
                "NM".to_owned()
            } else {
                self.mod_acronyms.join("")
            }
        } else {
            legacy_fallback.to_owned()
        }
    }

    /// True when osu!lazer's authoritative `ScoreInfo.rank` indicates a passed score (not `F`).
    pub fn is_pass_rank(&self) -> bool {
        matches!(
            self.lazer_rank.as_deref(),
            Some("XH" | "X" | "SH" | "S" | "A" | "B" | "C" | "D")
        )
    }
}

#[derive(Debug, Deserialize)]
struct LazerScoreInfo {
    #[serde(default)]
    rank: Option<String>,
    #[serde(default)]
    mods: Vec<LazerModEntry>,
    #[serde(default)]
    statistics: Option<LazerStats>,
    #[serde(default)]
    maximum_statistics: Option<LazerStats>,
}

#[derive(Debug, Deserialize)]
struct LazerModEntry {
    #[serde(default)]
    acronym: String,
    #[serde(default)]
    settings: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct LazerStats {
    #[serde(default)]
    great: Option<usize>,
    #[serde(default)]
    ok: Option<usize>,
    #[serde(default)]
    meh: Option<usize>,
    #[serde(default)]
    miss: Option<usize>,
    #[serde(default)]
    large_tick_hit: Option<u32>,
    #[serde(default)]
    large_tick_miss: Option<u32>,
    #[serde(default)]
    small_tick_hit: Option<u32>,
    #[serde(default)]
    small_tick_miss: Option<u32>,
    #[serde(default)]
    slider_tail_hit: Option<u32>,
    #[serde(default)]
    slider_tail_miss: Option<u32>,
}

fn skip_uleb128(data: &[u8], pos: &mut usize) -> Option<usize> {
    let mut result: usize = 0;
    let mut shift: u32 = 0;
    loop {
        let b = *data.get(*pos)?;
        *pos += 1;
        if shift < usize::BITS {
            result |= ((b & 0x7f) as usize) << shift;
        }
        if (b & 0x80) == 0 {
            return Some(result);
        }
        shift = shift.saturating_add(7);
        if shift > 35 {
            return None;
        }
    }
}

fn skip_osu_string(data: &[u8], pos: &mut usize) -> Option<()> {
    let tag = *data.get(*pos)?;
    *pos += 1;
    match tag {
        0x00 => Some(()),
        0x0b => {
            let len = skip_uleb128(data, pos)?;
            if data.len().saturating_sub(*pos) < len {
                return None;
            }
            *pos += len;
            Some(())
        }
        _ => None,
    }
}

fn read_u32_le(data: &[u8], pos: &mut usize) -> Option<u32> {
    let slice = data.get(*pos..pos.checked_add(4)?)?;
    *pos += 4;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// Extract and parse the trailing LZMA-compressed osu!lazer `ScoreInfo` JSON block from raw `.osr` bytes.
fn parse_lazer_score_info(data: &[u8]) -> Option<LazerScoreInfo> {
    let mut pos = 0usize;
    // mode (1) + version (4)
    let _mode = *data.get(pos)?;
    pos += 1;
    let version = read_u32_le(data, &mut pos)?;
    if !is_lazer_replay(version) {
        return None;
    }

    // beatmap_md5, player_name, replay_md5
    skip_osu_string(data, &mut pos)?;
    skip_osu_string(data, &mut pos)?;
    skip_osu_string(data, &mut pos)?;

    // 6x u16 hit counts (12) + score (4) + max_combo (2) + perfect (1) + mods (4) = 23 bytes
    pos = pos.checked_add(23)?;
    if pos > data.len() {
        return None;
    }

    // life_graph string
    skip_osu_string(data, &mut pos)?;

    // timestamp (8)
    pos = pos.checked_add(8)?;
    if pos > data.len() {
        return None;
    }

    // compressed replay data: len (4) + payload
    let comp_len = read_u32_le(data, &mut pos)? as usize;
    pos = pos.checked_add(comp_len)?;
    if pos > data.len() {
        return None;
    }

    // online_score_id (8)
    pos = pos.checked_add(8)?;
    if pos + 4 > data.len() {
        return None;
    }

    // Lazer trailing ScoreInfo: extra_len (4) + LZMA1 stream
    let extra_len = read_u32_le(data, &mut pos)? as usize;
    if extra_len == 0 || data.len().saturating_sub(pos) < extra_len {
        return None;
    }
    let compressed = &data[pos..pos + extra_len];

    let stream = Stream::new_lzma_decoder(16 * 1024 * 1024).ok()?;
    let mut decoder = XzDecoder::new_stream(compressed, stream);
    let mut out = Vec::new();
    let mut limited = (&mut decoder).take((MAX_LAZER_JSON_BYTES + 1) as u64);
    limited.read_to_end(&mut out).ok()?;
    if out.is_empty() || out.len() > MAX_LAZER_JSON_BYTES {
        return None;
    }

    serde_json::from_slice::<LazerScoreInfo>(&out).ok()
}

/// Decode replay frames directly from raw `.osr` bytes using Rust's standard float parser.
///
/// Why this exists: `osu-db 0.3`'s nom-based `number()` parser does not support scientific
/// notation (e.g. `1.23E-05` or `-4.5e-06`), which osu!lazer's C# `float.ToString()` emits
/// whenever the cursor crosses very close to `0.0`. Because `osu-db` uses `many0`, it silently
/// truncates the entire remainder of the replay at the first scientific-notation frame.
pub fn decode_osr_frames(data: &[u8]) -> Option<Vec<ReplayFrame>> {
    let mut pos = 0usize;
    let _mode = *data.get(pos)?;
    pos += 1;
    let _version = read_u32_le(data, &mut pos)?;

    // beatmap_md5, player_name, replay_md5
    skip_osu_string(data, &mut pos)?;
    skip_osu_string(data, &mut pos)?;
    skip_osu_string(data, &mut pos)?;

    // 6x u16 hit counts (12) + score (4) + max_combo (2) + perfect (1) + mods (4) = 23 bytes
    pos = pos.checked_add(23)?;
    if pos > data.len() {
        return None;
    }

    // life_graph string
    skip_osu_string(data, &mut pos)?;

    // timestamp (8)
    pos = pos.checked_add(8)?;
    if pos > data.len() {
        return None;
    }

    // compressed replay data: len (4) + LZMA1 payload
    let comp_len = read_u32_le(data, &mut pos)? as usize;
    if comp_len == 0 || data.len().saturating_sub(pos) < comp_len {
        return Some(Vec::new());
    }
    let compressed = &data[pos..pos + comp_len];
    decode_lzma_frames(compressed)
}

/// Bounded LZMA1 replay frame decoder (16 MiB dict cap, 64 MiB text cap, 500k frame cap).
pub fn decode_lzma_frames(compressed: &[u8]) -> Option<Vec<ReplayFrame>> {
    if compressed.is_empty() {
        return Some(Vec::new());
    }
    const MAX_DECODED_FRAMES: usize = 500_000;
    let stream = Stream::new_lzma_decoder(16 * 1024 * 1024).ok()?;
    let mut decoder = XzDecoder::new_stream(compressed, stream);
    let mut raw = Vec::new();
    let mut limited = (&mut decoder).take((MAX_REPLAY_FRAME_TEXT_BYTES + 1) as u64);
    if let Err(err) = limited.read_to_end(&mut raw)
        && (raw.is_empty() || err.kind() != std::io::ErrorKind::UnexpectedEof)
    {
        return None;
    }
    if raw.len() > MAX_REPLAY_FRAME_TEXT_BYTES {
        return None;
    }

    let text = std::str::from_utf8(&raw).ok()?;
    let mut frames = Vec::with_capacity((text.len() / 20).min(MAX_DECODED_FRAMES));
    let mut cur_time: f64 = 0.0;

    for seg in text.split(',') {
        let seg = seg.trim();
        if seg.is_empty() {
            continue;
        }
        let mut parts = seg.split('|');
        let (Some(dt_s), Some(x_s), Some(y_s), Some(z_s)) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let Ok(dt_f) = dt_s.trim().parse::<f64>() else {
            continue;
        };
        if !dt_f.is_finite() {
            continue;
        }
        let delta = dt_f.round() as i64;
        if delta == -12345 {
            continue;
        }
        cur_time = (cur_time + delta as f64).clamp(-1e9, 1e9);

        let Ok(x) = x_s.trim().parse::<f32>() else {
            continue;
        };
        let Ok(y) = y_s.trim().parse::<f32>() else {
            continue;
        };
        if !x.is_finite() || !y.is_finite() {
            continue;
        }
        let x = x.clamp(-10_000.0, 10_000.0);
        let y = y.clamp(-10_000.0, 10_000.0);
        let keys_raw = z_s
            .trim()
            .parse::<i64>()
            .ok()
            .or_else(|| z_s.trim().parse::<f64>().ok().map(|v| v as i64))
            .unwrap_or(0);
        let bits = (keys_raw as u32 & 0x0f) as u8;

        // Strip leading osu!stable intro-skip sentinel frames at (256, -500) after accumulating cur_time.
        if frames.is_empty() && bits == 0 && (x - 256.0).abs() < 0.01 && (y + 500.0).abs() < 0.01 {
            continue;
        }

        if frames.len() >= MAX_DECODED_FRAMES {
            return None;
        }
        frames.push(ReplayFrame {
            time: cur_time,
            x,
            y,
            keys: bits,
        });
    }

    frames.sort_by(|a, b| a.time.total_cmp(&b.time));
    Some(frames)
}

#[cfg(test)]
mod tests {
    use super::*;
    use xz2::stream::LzmaOptions;
    use xz2::write::XzEncoder;

    fn make_lazer_osr_with_json(
        version: u32,
        legacy_mods: u32,
        score_info_json: Option<&str>,
    ) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.push(0u8); // mode = Standard
        buf.extend_from_slice(&version.to_le_bytes());
        buf.extend_from_slice(&[0x0b, 8]);
        buf.extend_from_slice(b"deadbeef");
        buf.extend_from_slice(&[0x0b, 6]);
        buf.extend_from_slice(b"Tester");
        buf.extend_from_slice(&[0x0b, 8]);
        buf.extend_from_slice(b"cafebabe");
        buf.extend_from_slice(&10u16.to_le_bytes()); // 300
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes()); // miss
        buf.extend_from_slice(&100000u32.to_le_bytes());
        buf.extend_from_slice(&10u16.to_le_bytes());
        buf.push(1u8);
        buf.extend_from_slice(&legacy_mods.to_le_bytes());
        buf.push(0x00); // empty life_graph
        buf.extend_from_slice(&638_000_000_000_000_000i64.to_le_bytes());
        const EMPTY_LZMA: &[u8] = &[
            93, 0, 0, 128, 0, 255, 255, 255, 255, 255, 255, 255, 255, 0, 24, 31, 31, 4, 89, 8, 63,
            255, 255, 255, 124, 0, 0, 0,
        ];
        buf.extend_from_slice(&(EMPTY_LZMA.len() as u32).to_le_bytes());
        buf.extend_from_slice(EMPTY_LZMA);
        buf.extend_from_slice(&123456u64.to_le_bytes()); // online_score_id

        if let Some(json_str) = score_info_json {
            let opts = LzmaOptions::new_preset(1).unwrap();
            let stream = Stream::new_lzma_encoder(&opts).unwrap();
            let mut enc = XzEncoder::new_stream(Vec::new(), stream);
            std::io::Write::write_all(&mut enc, json_str.as_bytes()).unwrap();
            let comp = enc.finish().unwrap();
            buf.extend_from_slice(&(comp.len() as u32).to_le_bytes());
            buf.extend_from_slice(&comp);
        }
        buf
    }

    #[test]
    fn test_parse_lazer_score_info_custom_dt_da_and_classic() {
        let json = r#"{
            "rank": "XH",
            "mods": [
                {"acronym": "HR"},
                {"acronym": "DT", "settings": {"speed_change": 2.0}},
                {"acronym": "DA", "settings": {"circle_size": 5.5, "overall_difficulty": 9.5}},
                {"acronym": "MR", "settings": {"reflection": 0}}
            ],
            "statistics": {"great": 19, "ok": 0, "meh": 0, "miss": 0},
            "maximum_statistics": {"great": 19}
        }"#;
        let bytes = make_lazer_osr_with_json(30_000_016, 80, Some(json));
        let replay = Replay::from_bytes(&bytes).expect("parse replay");
        let cfg = LazerRulesetConfig::from_osr(&replay, &bytes);
        assert!(cfg.is_lazer);
        assert!(!cfg.classic_notelock);
        assert!(!cfg.no_slider_head_accuracy);
        assert_eq!(cfg.custom_speed_rate, Some(2.0));
        assert_eq!(cfg.da_cs, Some(5.5));
        assert_eq!(cfg.da_od, Some(9.5));
        assert_eq!(cfg.mirror_axis, Some(MirrorAxis::Horizontal));
        assert_eq!(cfg.lazer_rank.as_deref(), Some("XH"));
        assert_eq!(cfg.format_mods_display("DTHR"), "HRDT(2.00x)DAMR");

        // Classic mod enables classic_notelock + no_slider_head_accuracy unless explicitly overridden
        let cl_json = r#"{
            "rank": "F",
            "mods": [{"acronym": "CL", "settings": {"no_slider_head_accuracy": false}}],
            "statistics": {"great": 50, "miss": 5},
            "maximum_statistics": {"great": 200}
        }"#;
        let cl_bytes = make_lazer_osr_with_json(30_000_019, 0, Some(cl_json));
        let cl_replay = Replay::from_bytes(&cl_bytes).unwrap();
        let cl_cfg = LazerRulesetConfig::from_osr(&cl_replay, &cl_bytes);
        assert!(cl_cfg.has_classic_mod);
        assert!(cl_cfg.classic_notelock);
        assert!(!cl_cfg.no_slider_head_accuracy);
        assert_eq!(cl_cfg.lazer_rank.as_deref(), Some("F"));
        assert_eq!(cl_cfg.judged_objects, Some(55));
        assert_eq!(cl_cfg.max_great_objects, Some(200));
    }

    #[test]
    fn test_lazer_cl_ticks_fail_no_fabrication_float_settings_and_nm() {
        // 1. Lazer +CL completed play keeps large/small ticks & WithoutSliderAcc accuracy, suppresses slider_end_hits
        let cl_done = r#"{
            "rank": "S",
            "mods": [
                {"acronym": "CL"},
                {"acronym": "EZ", "settings": {"retries": 3.0}},
                {"acronym": "RD", "settings": {"seed": 4242.0, "angle_sharpness": 7.5}},
                {"acronym": "TP", "settings": {"seed": 99}}
            ],
            "statistics": {"great": 100, "ok": 0, "meh": 0, "miss": 0, "large_tick_hit": 18, "large_tick_miss": 2, "small_tick_hit": 9},
            "maximum_statistics": {"great": 100, "large_tick_hit": 20, "small_tick_hit": 10, "slider_tail_hit": 10}
        }"#;
        let bytes = make_lazer_osr_with_json(30_000_019, 0, Some(cl_done));
        let meta = extract_lazer_score_meta(&bytes).expect("meta");
        assert_eq!(meta.large_tick_hits, Some(18));
        assert_eq!(meta.large_tick_misses, Some(2));
        assert_eq!(meta.small_tick_hits, Some(9));
        assert_eq!(meta.slider_end_hits, None);
        // (100*300 + 18*30 + 9*10) / (100*300 + 20*30 + 10*10) = 30630 / 30700 = 99.77%
        assert!((meta.lazer_accuracy_pct.unwrap() - 99.77).abs() < 0.01);
        assert_eq!(meta.mods[1].ez_retries, Some(3));
        assert_eq!(meta.mods[2].rd_seed, Some(4242));
        assert_eq!(meta.mods[2].rd_angle_sharpness, Some(7.5));
        assert_eq!(meta.mods[3].tp_seed, Some(99));

        // 2. Fail score with omitted hits and non-zero miss must NOT fabricate hits = max - miss
        let fail_json = r#"{
            "rank": "F",
            "mods": [],
            "statistics": {"great": 5, "miss": 3, "large_tick_miss": 1},
            "maximum_statistics": {"great": 200, "large_tick_hit": 80, "slider_tail_hit": 50}
        }"#;
        let fail_bytes = make_lazer_osr_with_json(30_000_019, 64, Some(fail_json));
        let fail_meta = extract_lazer_score_meta(&fail_bytes).expect("fail meta");
        assert_eq!(fail_meta.large_tick_hits, None);
        assert_eq!(fail_meta.large_tick_misses, Some(1));
        assert_eq!(fail_meta.slider_end_hits, None);
        assert_eq!(fail_meta.lazer_accuracy_pct, None);

        // 3. Authoritative empty mods[] formats as "NM" instead of falling back to stale legacy header bits
        let fail_replay = Replay::from_bytes(&fail_bytes).unwrap();
        let fail_cfg = LazerRulesetConfig::from_osr(&fail_replay, &fail_bytes);
        assert!(fail_cfg.has_score_info_mods);
        assert_eq!(fail_cfg.format_mods_display("DT"), "NM");
    }
}
