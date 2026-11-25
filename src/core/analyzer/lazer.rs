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

const MAX_LAZER_JSON_BYTES: usize = 1024 * 1024; // 1 MiB safety cap against malformed payloads
const MOD_NF: u32 = 1 << 0;
const MOD_EZ: u32 = 1 << 1;
const MOD_RX: u32 = 1 << 7;
const MOD_AT: u32 = 1 << 11;
const MOD_AP: u32 = 1 << 13;
const MOD_CN: u32 = 1 << 22;
const MOD_SCORE_V2: u32 = 1 << 29;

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
        let Some(info) = parse_lazer_score_info(osr_bytes) else {
            return cfg;
        };

        // ScoreInfo is authoritative over the legacy bitmask heuristic for Classic mod.
        cfg.has_classic_mod = false;
        cfg.classic_notelock = false;
        cfg.no_slider_head_accuracy = false;
        cfg.classic_health = false;

        if let Some(rank) = info.rank {
            let trimmed = rank.trim();
            if !trimmed.is_empty() {
                cfg.lazer_rank = Some(trimmed.to_ascii_uppercase());
            }
        }

        if let Some(max_stats) = info.maximum_statistics {
            if let Some(g) = max_stats.great {
                if g > 0 {
                    cfg.max_great_objects = Some(g);
                }
            }
        }

        if let Some(stats) = info.statistics {
            let sum = stats.great.unwrap_or(0)
                + stats.ok.unwrap_or(0)
                + stats.meh.unwrap_or(0)
                + stats.miss.unwrap_or(0);
            if sum > 0 {
                cfg.judged_objects = Some(sum);
            }
        }

        for m in info.mods {
            let ac = m.acronym.trim().to_ascii_uppercase();
            if ac.is_empty() {
                continue;
            }
            let mut display_ac = ac.clone();
            let settings = m.settings.as_ref().and_then(|v| v.as_object());

            match ac.as_str() {
                "CL" => {
                    cfg.has_classic_mod = true;
                    cfg.classic_notelock = settings
                        .and_then(|s| s.get("classic_note_lock"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(true);
                    cfg.no_slider_head_accuracy = settings
                        .and_then(|s| s.get("no_slider_head_accuracy"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(true);
                    cfg.classic_health = settings
                        .and_then(|s| s.get("classic_health"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(true);
                }
                "DT" | "NC" => {
                    let rate = settings
                        .and_then(|s| s.get("speed_change"))
                        .and_then(|v| v.as_f64())
                        .filter(|v| v.is_finite() && *v > 0.1 && *v <= 4.0)
                        .unwrap_or(1.5);
                    cfg.custom_speed_rate = Some(rate);
                    if (rate - 1.5).abs() > 0.005 {
                        display_ac = format!("{ac}({rate:.2}x)");
                    }
                }
                "HT" | "DC" => {
                    let rate = settings
                        .and_then(|s| s.get("speed_change"))
                        .and_then(|v| v.as_f64())
                        .filter(|v| v.is_finite() && *v > 0.1 && *v <= 4.0)
                        .unwrap_or(0.75);
                    cfg.custom_speed_rate = Some(rate);
                    if (rate - 0.75).abs() > 0.005 {
                        display_ac = format!("{ac}({rate:.2}x)");
                    }
                }
                "DA" => {
                    if let Some(s) = settings {
                        cfg.da_cs = s.get("circle_size").and_then(|v| v.as_f64()).filter(|v| v.is_finite());
                        cfg.da_ar = s.get("approach_rate").and_then(|v| v.as_f64()).filter(|v| v.is_finite());
                        cfg.da_od = s
                            .get("overall_difficulty")
                            .and_then(|v| v.as_f64())
                            .filter(|v| v.is_finite());
                        cfg.da_hp = s.get("drain_rate").and_then(|v| v.as_f64()).filter(|v| v.is_finite());
                    }
                }
                "NF" => cfg.has_no_fail = true,
                "EZ" => {
                    cfg.has_easy = true;
                    cfg.easy_retries = settings
                        .and_then(|s| s.get("retries"))
                        .and_then(|v| v.as_u64())
                        .map(|v| v.min(100) as u32)
                        .unwrap_or(2);
                }
                "RX" | "AP" | "AT" | "CN" => cfg.has_auto_or_relax = true,
                "MR" => {
                    let refl = settings
                        .and_then(|s| s.get("reflection"))
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    cfg.mirror_axis = Some(match refl {
                        1 => MirrorAxis::Vertical,
                        2 => MirrorAxis::Both,
                        _ => MirrorAxis::Horizontal,
                    });
                }
                _ => {}
            }

            cfg.mod_acronyms.push(display_ac);
        }

        cfg
    }

    /// Format mods string preferring authoritative lazer acronyms when available.
    pub fn format_mods_display(&self, legacy_fallback: &str) -> String {
        if self.is_lazer && !self.mod_acronyms.is_empty() {
            self.mod_acronyms.join("")
        } else {
            legacy_fallback.to_owned()
        }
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

    let stream = Stream::new_lzma_decoder(64 * 1024 * 1024).ok()?;
    let mut decoder = XzDecoder::new_stream(compressed, stream);
    let mut out = Vec::new();
    let mut limited = (&mut decoder).take((MAX_LAZER_JSON_BYTES + 1) as u64);
    limited.read_to_end(&mut out).ok()?;
    if out.is_empty() || out.len() > MAX_LAZER_JSON_BYTES {
        return None;
    }

    serde_json::from_slice::<LazerScoreInfo>(&out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use xz2::stream::LzmaOptions;
    use xz2::write::XzEncoder;

    fn make_lazer_osr_with_json(version: u32, legacy_mods: u32, score_info_json: Option<&str>) -> Vec<u8> {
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
}
