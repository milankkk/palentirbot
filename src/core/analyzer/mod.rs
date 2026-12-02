//! Native Rust osu! Replay & Miss Analyzer shared by Discord and Web endpoints.

pub mod beatmap;
pub mod fail;
pub mod lazer;
pub mod render_png;
pub mod simulate;

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, LazyLock, RwLock},
};

use osu_db::{Mode, Replay};
use rosu_v2::prelude::{GameMode, GameModsLegacy, Grade};
use serde::Serialize;

use crate::{
    commands::danser::render_score::ParsedScoreUrl,
    core::{
        BotConfig, Context,
        replay_queue::{
            ReplaySlim,
            mapset::{BeatmapResolveError, resolve_and_ensure_beatmap},
        },
    },
};

use self::{
    beatmap::{BreakPeriod, HitObject, ParsedBeatmap},
    fail::FailKind,
    lazer::LazerRulesetConfig,
    render_png::{MissRenderOptions, render_miss_png},
    simulate::{
        ClickEvent, DiagnosticsSummary, HitResult, HitStats, MissRecord, ReplayFrame, StrainPoint,
        compute_strain_timeline, simulate_replay_with_config,
    },
};

const MAX_CACHED_SESSIONS: usize = 64;
const SESSION_TTL_SECS: i64 = 24 * 60 * 60;

#[derive(Clone, Debug, Serialize)]
pub struct ReplaySummary {
    pub player: String,
    pub mods: String,
    pub mods_bits: u32,
    pub grade: String,
    pub score: u32,
    pub max_combo: u32,
    pub accuracy: f64,
    pub count_300: u16,
    pub count_100: u16,
    pub count_50: u16,
    pub count_miss: u16,
    pub is_lazer: bool,
    pub clock_rate: f64,
    pub duration_ms: f64,
    pub map_duration_ms: f64,
    pub fail_kind: FailKind,
    pub fail_time_ms: Option<f64>,
    pub fail_display_time_ms: Option<f64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct BeatmapSummary {
    pub map_id: u32,
    pub mapset_id: u32,
    pub title: String,
    pub artist: String,
    pub version: String,
    pub creator: String,
    pub full_title: String,
    pub beatmap_url: Option<String>,
    pub cs: f64,
    pub ar: f64,
    pub od: f64,
    pub hp: f64,
    pub radius: f32,
    pub preempt_ms: f64,
    pub fade_in_ms: f64,
    pub hit_window_300: f64,
    pub hit_window_100: f64,
    pub hit_window_50: f64,
    pub combo_colors: Vec<[u8; 3]>,
    pub breaks: Vec<BreakPeriod>,
    pub bg_url: Option<String>,
    pub audio_url: Option<String>,
}

/// Compact parallel-array representation of replay frames for fast JSON transport & Canvas scrubbing.
#[derive(Clone, Debug, Serialize)]
pub struct PackedFrames {
    pub t: Vec<i32>,
    pub x: Vec<f32>,
    pub y: Vec<f32>,
    pub k: Vec<u8>,
}

#[derive(Clone, Debug, Serialize)]
pub struct AnalysisPayload {
    pub session_id: String,
    pub replay: ReplaySummary,
    pub beatmap: BeatmapSummary,
    pub objects: Vec<HitObject>,
    pub frames: PackedFrames,
    pub clicks: Vec<ClickEvent>,
    pub hits: Vec<HitResult>,
    pub misses: Vec<MissRecord>,
    pub stats: HitStats,
    pub diagnostics: DiagnosticsSummary,
    pub strains: Vec<StrainPoint>,
}

pub struct CachedAnalysis {
    pub id: String,
    pub created_at: i64,
    pub map: ParsedBeatmap,
    pub frames: Vec<ReplayFrame>,
    pub clicks: Vec<ClickEvent>,
    pub payload: AnalysisPayload,
    #[cfg_attr(not(feature = "web"), allow(dead_code))]
    pub bg_path: Option<PathBuf>,
    #[cfg_attr(not(feature = "web"), allow(dead_code))]
    pub audio_path: Option<PathBuf>,
}

impl CachedAnalysis {
    pub fn render_miss_png_by_index(
        &self,
        miss_idx: usize,
        dark_mode: bool,
    ) -> eyre::Result<Vec<u8>> {
        let miss = self
            .payload
            .misses
            .get(miss_idx)
            .ok_or_else(|| eyre::eyre!("miss index {miss_idx} out of range"))?;
        render_miss_png(
            &self.map,
            &self.frames,
            &self.clicks,
            miss,
            self.payload.misses.len(),
            Some(&self.payload.beatmap.full_title),
            MissRenderOptions {
                dark_mode,
                ..MissRenderOptions::default()
            },
        )
    }
}

static ANALYZER_SESSIONS: LazyLock<RwLock<HashMap<String, Arc<CachedAnalysis>>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

pub fn public_analyzer_base_url() -> String {
    if let Ok(explicit) = std::env::var("ANALYZER_PUBLIC_BASE_URL") {
        let trimmed = explicit.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    if let Ok(base) = std::env::var("PUBLIC_BASE_URL") {
        let trimmed = base.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            return format!("{trimmed}/analyzer");
        }
    }
    if let Ok(base) = std::env::var("PUBLIC_REPLAY_BASE_URL") {
        let trimmed = base.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            return format!("{trimmed}/analyzer");
        }
    }
    "http://localhost:8085/analyzer".to_owned()
}

pub fn get_cached_session(id: &str) -> Option<Arc<CachedAnalysis>> {
    if !is_valid_session_id(id) {
        return None;
    }
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let guard = ANALYZER_SESSIONS.read().unwrap_or_else(|p| p.into_inner());
    let entry = guard.get(id)?;
    if now.saturating_sub(entry.created_at) > SESSION_TTL_SECS {
        return None;
    }
    Some(Arc::clone(entry))
}

fn estimate_objects_bytes(objects: &[beatmap::HitObject]) -> usize {
    objects.iter().fold(0usize, |acc, o| {
        acc.saturating_add(192)
            .saturating_add(
                o.curve
                    .capacity()
                    .saturating_mul(std::mem::size_of::<beatmap::Point>()),
            )
            .saturating_add(
                o.curve_cum_len
                    .capacity()
                    .saturating_mul(std::mem::size_of::<f32>()),
            )
            .saturating_add(
                o.ticks
                    .capacity()
                    .saturating_mul(std::mem::size_of::<beatmap::SliderTick>()),
            )
            .saturating_add(o.edge_sounds.capacity())
    })
}

fn estimate_session_bytes(entry: &CachedAnalysis) -> usize {
    let p = &entry.payload;
    let click_sz = std::mem::size_of::<simulate::ClickEvent>();
    64 * 1024
        + p.frames.t.len().saturating_mul(24)
        + p.hits.len().saturating_mul(64)
        + p.misses.len().saturating_mul(160)
        + entry.clicks.capacity().saturating_mul(click_sz)
        + p.clicks.capacity().saturating_mul(click_sz)
        + estimate_objects_bytes(&p.objects)
        + estimate_objects_bytes(&entry.map.objects)
        + entry.frames.len().saturating_mul(24)
}

fn store_cached_session(entry: Arc<CachedAnalysis>) {
    const MAX_CACHED_SESSION_BYTES: usize = 96 * 1024 * 1024;
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let incoming_bytes = estimate_session_bytes(&entry);
    let mut guard = ANALYZER_SESSIONS.write().unwrap_or_else(|p| p.into_inner());
    guard.retain(|_, v| now.saturating_sub(v.created_at) <= SESSION_TTL_SECS);
    loop {
        let total_bytes: usize = guard.values().map(|v| estimate_session_bytes(v)).sum();
        if guard.len() < MAX_CACHED_SESSIONS
            && (guard.is_empty()
                || total_bytes.saturating_add(incoming_bytes) <= MAX_CACHED_SESSION_BYTES)
        {
            break;
        }
        if let Some(oldest_key) = guard
            .iter()
            .min_by_key(|(_, v)| v.created_at)
            .map(|(k, _)| k.clone())
        {
            guard.remove(&oldest_key);
        } else {
            break;
        }
    }
    guard.insert(entry.id.clone(), entry);
}

pub fn is_valid_session_id(id: &str) -> bool {
    (12..=48).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_hexdigit())
}

fn generate_session_id() -> String {
    if let Ok(hex) = crate::core::web_auth::generate_random_hex_32() {
        return hex[..24].to_owned();
    }
    format!(
        "{:024x}",
        time::OffsetDateTime::now_utc().unix_timestamp_nanos() as u128
    )
}

fn extract_osu_media_filenames(osu_bytes: &[u8]) -> (Option<String>, Option<String>) {
    let text = String::from_utf8_lossy(osu_bytes);
    let mut section = "";
    let mut audio: Option<String> = None;
    let mut bg: Option<String> = None;

    for raw in text.lines() {
        let line = raw.trim_start_matches('\u{feff}').trim();
        if line.is_empty() || line.starts_with("//") {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = &line[1..line.len() - 1];
            if section == "TimingPoints" || section == "HitObjects" {
                break;
            }
            continue;
        }
        match section {
            "General" => {
                if audio.is_none()
                    && let Some((k, v)) = line.split_once(':')
                    && k.trim() == "AudioFilename"
                {
                    let val = v.trim();
                    if !val.is_empty() {
                        audio = Some(val.to_owned());
                    }
                }
            }
            "Events" if bg.is_none() => {
                let mut parts = line.split(',');
                let ev_type = parts.next().map(str::trim).unwrap_or("");
                if ev_type == "0" || ev_type.eq_ignore_ascii_case("Background") {
                    let _ = parts.next();
                    if let Some(fname_raw) = parts.next() {
                        let fname = fname_raw.trim().trim_matches('"');
                        if !fname.is_empty() && !fname.contains("..") {
                            bg = Some(fname.to_owned());
                        }
                    }
                }
            }
            _ => {}
        }
        if audio.is_some() && bg.is_some() {
            break;
        }
    }
    (bg, audio)
}

/// Resolve a safe child file inside a beatmap directory (no path traversal, allowlisted extension,
/// case-insensitive segment fallback for subdirectories).
async fn resolve_mapset_asset(
    mapset_dir: &std::path::Path,
    rel_name: &str,
    allowed_exts: &[&str],
) -> Option<PathBuf> {
    let trimmed = rel_name.trim().replace('\\', "/");
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.contains("..")
        || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return None;
    }
    let has_allowed_ext = |p: &std::path::Path| -> bool {
        p.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| allowed_exts.iter().any(|a| ext.eq_ignore_ascii_case(a)))
    };

    let canonical_root = tokio::fs::canonicalize(mapset_dir).await.ok()?;
    let direct = mapset_dir.join(&trimmed);
    if let Ok(canon) = tokio::fs::canonicalize(&direct).await
        && canon.starts_with(&canonical_root)
        && has_allowed_ext(&canon)
        && tokio::fs::metadata(&canon).await.is_ok_and(|m| m.is_file())
    {
        return Some(canon);
    }

    // Case-insensitive segment-by-segment lookup (supports nested `sb/bg.jpg` on Linux)
    let segments: Vec<&str> = trimmed
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    if segments.is_empty() || segments.len() > 6 {
        return None;
    }
    let mut cur = canonical_root.clone();
    for seg in segments {
        let target_lower = seg.to_ascii_lowercase();
        let mut entries = tokio::fs::read_dir(&cur).await.ok()?;
        let mut next_path = None;
        while let Ok(Some(entry)) = entries.next_entry().await {
            if entry.file_name().to_string_lossy().to_ascii_lowercase() == target_lower {
                next_path = Some(entry.path());
                break;
            }
        }
        cur = next_path?;
    }
    let canon = tokio::fs::canonicalize(&cur).await.ok()?;
    if canon.starts_with(&canonical_root)
        && has_allowed_ext(&canon)
        && tokio::fs::metadata(&canon).await.is_ok_and(|m| m.is_file())
    {
        return Some(canon);
    }
    None
}

/// Pure, synchronous analyzer used by both production code and unit tests.
#[allow(clippy::too_many_arguments)]
pub fn analyze_osr_with_beatmap(
    session_id: String,
    osr_bytes: Vec<u8>,
    filename: String,
    osu_bytes: &[u8],
    mapset_id: u32,
    map_id: u32,
    title_override: Option<String>,
    version_override: Option<String>,
    bg_path: Option<PathBuf>,
    audio_path: Option<PathBuf>,
) -> std::result::Result<CachedAnalysis, String> {
    let raw_replay = Replay::from_bytes(&osr_bytes).map_err(|_| {
        "Could not parse .osr replay file. Make sure it is a valid osu! replay.".to_owned()
    })?;
    if raw_replay.mode != Mode::Standard {
        return Err("Only osu!standard replays are supported.".to_owned());
    }

    let lazer_cfg = LazerRulesetConfig::from_osr(&raw_replay, &osr_bytes);
    let is_lazer = lazer_cfg.is_lazer;
    let mods_bits = raw_replay.mods.bits();
    let map = ParsedBeatmap::parse_with_lazer(osu_bytes, mods_bits, &lazer_cfg)
        .map_err(|e| format!("Failed to parse beatmap .osu file: {e}"))?;

    let sim = simulate_replay_with_config(&map, &raw_replay, &lazer_cfg, Some(&osr_bytes))?;
    let mut strains = compute_strain_timeline(osu_bytes, mods_bits, &map);

    let slim = ReplaySlim::from_replay_and_bytes(raw_replay, &osr_bytes);
    let legacy_mods = GameModsLegacy::from_bits(mods_bits);
    let legacy_mods_str = if legacy_mods.is_empty() {
        "NM".to_owned()
    } else {
        legacy_mods.to_string()
    };
    let mods_str = lazer_cfg.format_mods_display(&legacy_mods_str);
    let grade_str: String = if sim.fail.kind == FailKind::NormalFail {
        "F".to_owned()
    } else if let Some(ref lz_rank) = lazer_cfg.lazer_rank {
        match lz_rank.as_str() {
            "XH" => "SSH".to_owned(),
            "X" => "SS".to_owned(),
            other => other.to_owned(),
        }
    } else {
        match slim.grade {
            Grade::XH => "SSH",
            Grade::X => "SS",
            Grade::SH => "SH",
            Grade::S => "S",
            Grade::A => "A",
            Grade::B => "B",
            Grade::C => "C",
            Grade::D => "D",
            Grade::F => "F",
        }
        .to_owned()
    };

    let last_obj_ms = map.objects.last().map_or(0.0, |o| o.end_time);
    let last_frame_ms = sim.frames.last().map_or(0.0, |f| f.time);
    let map_duration_ms = last_obj_ms.max(last_frame_ms).max(1000.0);
    let duration_ms = if sim.fail.kind == FailKind::NormalFail {
        sim.fail
            .cutoff_time_ms
            .unwrap_or(last_frame_ms)
            .max(1000.0)
            .min(map_duration_ms)
    } else {
        map_duration_ms
    };
    let fail_time_ms = sim.fail.fail_time_ms.map(|t| (t * 10.0).round() / 10.0);
    let fail_display_time_ms = fail_time_ms.map(|t| ((t / map.clock_rate) * 10.0).round() / 10.0);

    // On NormalFail, trim strain graph and unreached tail objects (keeping approaching notes within
    // preempt_ms so the playfield right before death looks authentic, while preserving indices).
    let mut payload_objects = map.objects.clone();
    if sim.fail.kind == FailKind::NormalFail {
        strains.retain(|s| s.time_ms <= duration_ms + 400.0);
        let max_hit_idx = sim.hits.iter().map(|h| h.object_index).max().unwrap_or(0);
        let keep_horizon = duration_ms + map.preempt_ms;
        while payload_objects
            .last()
            .is_some_and(|o| o.start_time > keep_horizon && o.index > max_hit_idx)
        {
            payload_objects.pop();
        }
    }

    let mut packed_t = Vec::with_capacity(sim.frames.len());
    let mut packed_x = Vec::with_capacity(sim.frames.len());
    let mut packed_y = Vec::with_capacity(sim.frames.len());
    let mut packed_k = Vec::with_capacity(sim.frames.len());
    for f in &sim.frames {
        packed_t.push(f.time.round().clamp(i32::MIN as f64, i32::MAX as f64) as i32);
        packed_x.push((f.x * 10.0).round() / 10.0);
        packed_y.push((f.y * 10.0).round() / 10.0);
        packed_k.push(f.keys);
    }

    let eff_map_id = if map_id > 0 { map_id } else { map.beatmap_id };
    let eff_mapset_id = if mapset_id > 0 {
        mapset_id
    } else {
        map.beatmapset_id
    };
    let eff_version = version_override
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| map.version.clone());
    let full_title = if let Some(t) = title_override.filter(|s| !s.is_empty()) {
        format!("{t} [{eff_version}]")
    } else if !map.artist.is_empty() || !map.title.is_empty() {
        format!("{} - {} [{eff_version}]", map.artist, map.title)
    } else {
        filename.clone()
    };

    let bg_url = bg_path
        .as_ref()
        .map(|_| format!("/api/analyzer/bg/{session_id}"));
    let audio_url = audio_path
        .as_ref()
        .map(|_| format!("/api/analyzer/audio/{session_id}"));

    let payload = AnalysisPayload {
        session_id: session_id.clone(),
        replay: ReplaySummary {
            player: slim
                .player_name
                .clone()
                .unwrap_or_else(|| "Unknown".to_owned()),
            mods: mods_str,
            mods_bits,
            grade: grade_str,
            score: slim.score,
            max_combo: u32::from(slim.max_combo),
            accuracy: (f64::from(slim.accuracy()) * 100.0).round() / 100.0,
            count_300: slim.count_300,
            count_100: slim.count_100,
            count_50: slim.count_50,
            count_miss: slim.count_miss,
            is_lazer,
            clock_rate: map.clock_rate,
            duration_ms,
            map_duration_ms,
            fail_kind: sim.fail.kind,
            fail_time_ms,
            fail_display_time_ms,
        },
        beatmap: BeatmapSummary {
            map_id: eff_map_id,
            mapset_id: eff_mapset_id,
            title: map.title.clone(),
            artist: map.artist.clone(),
            version: eff_version,
            creator: map.creator.clone(),
            full_title,
            beatmap_url: (eff_map_id > 0).then(|| format!("https://osu.ppy.sh/b/{eff_map_id}")),
            cs: (map.cs * 100.0).round() / 100.0,
            ar: (map.ar * 100.0).round() / 100.0,
            od: (map.od * 100.0).round() / 100.0,
            hp: (map.hp * 100.0).round() / 100.0,
            radius: (map.radius * 100.0).round() / 100.0,
            preempt_ms: map.preempt_ms.round(),
            fade_in_ms: map.fade_in_ms.round(),
            hit_window_300: map.hit_window_300,
            hit_window_100: map.hit_window_100,
            hit_window_50: map.hit_window_50,
            combo_colors: map.combo_colors.clone(),
            breaks: map.breaks.clone(),
            bg_url,
            audio_url,
        },
        objects: payload_objects,
        frames: PackedFrames {
            t: packed_t,
            x: packed_x,
            y: packed_y,
            k: packed_k,
        },
        clicks: sim.clicks.clone(),
        hits: sim.hits,
        misses: sim.misses,
        stats: sim.stats,
        diagnostics: sim.diagnostics,
        strains,
    };

    Ok(CachedAnalysis {
        id: session_id,
        created_at: time::OffsetDateTime::now_utc().unix_timestamp(),
        map,
        frames: sim.frames,
        clicks: sim.clicks,
        payload,
        bg_path,
        audio_path,
    })
}

/// Full async entry point: parses `.osr`, downloads/caches beatmap via osu! API + mirrors,
/// locates BG & audio files, runs analysis on a blocking worker, and caches the session.
pub async fn analyze_osr_bytes(
    ctx: &Context,
    osr_bytes: Vec<u8>,
    filename: String,
) -> std::result::Result<Arc<CachedAnalysis>, String> {
    let raw_replay = Replay::from_bytes(&osr_bytes).map_err(|_| {
        "Could not parse .osr replay file. Make sure it is a valid osu! replay.".to_owned()
    })?;
    if raw_replay.mode != Mode::Standard {
        return Err("Only osu!standard replays are supported.".to_owned());
    }
    let Some(hash) = raw_replay
        .beatmap_hash
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .map(str::to_owned)
    else {
        return Err("Replay file is missing a beatmap hash.".to_owned());
    };
    drop(raw_replay);

    let resolved = resolve_and_ensure_beatmap(ctx, Some(&hash), false, None)
        .await
        .map_err(|err| match err {
            BeatmapResolveError::Cancelled => "Beatmap download cancelled.".to_owned(),
            BeatmapResolveError::Failure { user_msg, .. } => user_msg.to_owned(),
        })?;

    let mapset_dir = BotConfig::get()
        .paths
        .songs()
        .join(resolved.mapset_id.to_string());

    // Lightweight header-only scan for background & audio filenames (avoids parsing HitObjects twice)
    let (raw_bg, raw_audio) = extract_osu_media_filenames(&resolved.osu_bytes);
    let bg_path = match raw_bg.as_deref() {
        Some(bg) => {
            resolve_mapset_asset(
                &mapset_dir,
                bg,
                &["jpg", "jpeg", "png", "webp", "gif", "bmp"],
            )
            .await
        }
        None => None,
    };
    let audio_path = match raw_audio.as_deref() {
        Some(aud) if !aud.is_empty() => {
            resolve_mapset_asset(&mapset_dir, aud, &["mp3", "ogg", "wav", "flac"]).await
        }
        _ => None,
    };

    let session_id = generate_session_id();
    let osu_bytes = resolved.osu_bytes;
    let mapset_id = resolved.mapset_id;
    let map_id = resolved.map_id;
    let mapset_title = resolved.mapset_title;
    let map_version = resolved.map_version;

    let analysis = tokio::task::spawn_blocking(move || {
        analyze_osr_with_beatmap(
            session_id,
            osr_bytes,
            filename,
            &osu_bytes,
            mapset_id,
            map_id,
            Some(mapset_title),
            Some(map_version),
            bg_path,
            audio_path,
        )
    })
    .await
    .map_err(|_| "Analysis task failed unexpectedly.".to_owned())??;

    let arc = Arc::new(analysis);
    store_cached_session(Arc::clone(&arc));
    Ok(arc)
}

/// Download a replay from an osu! score URL / ID and analyze it.
pub async fn analyze_score_ref(
    ctx: &Context,
    score_ref: ParsedScoreUrl,
) -> std::result::Result<Arc<CachedAnalysis>, String> {
    let score = match score_ref {
        ParsedScoreUrl::UnsupportedMode => {
            return Err("Only osu!standard plays are supported.".to_owned());
        }
        ParsedScoreUrl::Osu(id) => {
            match crate::osu_call!(ctx, |osu| osu.score(id).mode(GameMode::Osu)) {
                Ok(s) => s,
                Err(_) => crate::osu_call!(ctx, |osu| osu.score(id))
                    .map_err(|_| "Could not find that osu! score.".to_owned())?,
            }
        }
        ParsedScoreUrl::Id(id) => match crate::osu_call!(ctx, |osu| osu.score(id)) {
            Ok(s) => s,
            Err(_) => crate::osu_call!(ctx, |osu| osu.score(id).mode(GameMode::Osu))
                .map_err(|_| "Could not find that osu! score.".to_owned())?,
        },
    };

    if score.mode != GameMode::Osu {
        return Err("Only osu!standard plays are supported.".to_owned());
    }

    let score_id = score.id;
    let mut replay_res = crate::osu_call!(ctx, |osu| osu.replay_raw(score_id));
    if replay_res.is_err()
        && let Some(legacy_id) = score.legacy_score_id
    {
        replay_res = crate::osu_call!(ctx, |osu| osu.replay_raw(legacy_id).mode(GameMode::Osu));
    }
    let replay_bytes = replay_res.map_err(|_| {
        "Replay is not available from osu! for this score (only top leaderboard / saved replays can be downloaded).".to_owned()
    })?;

    analyze_osr_bytes(ctx, replay_bytes, format!("score_{score_id}.osr")).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::analyzer::beatmap::HitObjectKind;
    use osu_db::ModSet;
    use osu_db::replay::Action;

    const SAMPLE_OSU: &str = "\
osu file format v14

[General]
AudioFilename: audio.mp3
StackLeniency: 0.7

[Metadata]
Title:Test Song
Artist:Test Artist
Creator:Mapper
Version:Insane
BeatmapID:12345
BeatmapSetID:6789

[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1

[Events]
0,0,\"bg.jpg\",0,0

[TimingPoints]
0,500,4,1,0,100,1,0

[HitObjects]
256,192,1000,1,0,0:0:0:0:
356,192,1500,1,0,0:0:0:0:
156,192,2000,2,0,L|256:192,1,100
";

    fn compress_test_actions(actions: &[Action]) -> Vec<u8> {
        use std::fmt::Write as _;
        use xz2::stream::{LzmaOptions, Stream};
        use xz2::write::XzEncoder;
        let mut text = String::new();
        for a in actions {
            let _ = write!(text, "{}|{}|{}|{},", a.delta, a.x, a.y, a.z);
        }
        let opts = LzmaOptions::new_preset(1).unwrap();
        let stream = Stream::new_lzma_encoder(&opts).unwrap();
        let mut enc = XzEncoder::new_stream(Vec::new(), stream);
        std::io::Write::write_all(&mut enc, text.as_bytes()).unwrap();
        enc.finish().unwrap()
    }

    fn make_test_replay(mods: u32, actions: Vec<Action>) -> Vec<u8> {
        let mut raw_header = Vec::new();
        raw_header.push(0u8); // mode = Standard
        raw_header.extend_from_slice(&20240101u32.to_le_bytes());
        raw_header.extend_from_slice(&[0x0b, 8]);
        raw_header.extend_from_slice(b"deadbeef");
        raw_header.extend_from_slice(&[0x0b, 6]);
        raw_header.extend_from_slice(b"Tester");
        raw_header.extend_from_slice(&[0x0b, 8]);
        raw_header.extend_from_slice(b"cafebabe");
        raw_header.extend_from_slice(&2u16.to_le_bytes()); // 300
        raw_header.extend_from_slice(&0u16.to_le_bytes()); // 100
        raw_header.extend_from_slice(&0u16.to_le_bytes()); // 50
        raw_header.extend_from_slice(&0u16.to_le_bytes()); // geki
        raw_header.extend_from_slice(&0u16.to_le_bytes()); // katsu
        raw_header.extend_from_slice(&1u16.to_le_bytes()); // miss
        raw_header.extend_from_slice(&10000u32.to_le_bytes()); // score
        raw_header.extend_from_slice(&2u16.to_le_bytes()); // max_combo
        raw_header.push(0u8); // perfect
        raw_header.extend_from_slice(&mods.to_le_bytes()); // mods
        raw_header.push(0x00); // empty life_graph
        raw_header.extend_from_slice(&638_000_000_000_000_000i64.to_le_bytes()); // Windows ticks
        let comp = compress_test_actions(&actions);
        raw_header.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        raw_header.extend_from_slice(&comp);
        raw_header.extend_from_slice(&0u64.to_le_bytes()); // online_score_id
        raw_header
    }

    #[test]
    fn test_parse_beatmap_and_hr_scaling() {
        let nm = ParsedBeatmap::parse(SAMPLE_OSU.as_bytes(), 0).unwrap();
        assert_eq!(nm.background_filename.as_deref(), Some("bg.jpg"));
        assert_eq!(nm.audio_filename, "audio.mp3");
        assert_eq!(nm.objects.len(), 3);
        assert!(matches!(nm.objects[2].kind, HitObjectKind::Slider));
        assert!(nm.objects[2].curve.len() >= 2);
        assert!((nm.cs - 4.0).abs() < 1e-6);

        let hr = ParsedBeatmap::parse(SAMPLE_OSU.as_bytes(), beatmap::MOD_HR).unwrap();
        assert!((hr.cs - 5.2).abs() < 1e-6);
        assert!((hr.od - 10.0).abs() < 1e-6);
        assert!((hr.ar - 10.0).abs() < 1e-6);
        // Verify OD hit window uses post-HR OD (10 -> 199.5 - 100 = 99.5)
        assert!((hr.hit_window_50 - 99.5).abs() < 1e-6);
    }

    #[test]
    fn test_simulate_hit_misaim_and_render_png() {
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
            }, // K1 hit circle 0 @ 1000ms (0ms err)
            Action {
                delta: 30,
                x: 256.0,
                y: 192.0,
                z: 0.0,
            }, // release
            Action {
                delta: 470,
                x: 420.0,
                y: 192.0,
                z: 8.0,
            }, // K2 click @ 1500ms, 64px off circle 1 (radius ~36.5) -> Misaim!
            Action {
                delta: 30,
                x: 420.0,
                y: 192.0,
                z: 0.0,
            },
            Action {
                delta: 470,
                x: 156.0,
                y: 192.0,
                z: 4.0,
            }, // K1 slider head @ 2000ms
            Action {
                delta: 400,
                x: 256.0,
                y: 192.0,
                z: 4.0,
            }, // hold through slider end
            Action {
                delta: 50,
                x: 256.0,
                y: 192.0,
                z: 0.0,
            },
        ];
        let osr = make_test_replay(0, actions);
        let analysis = analyze_osr_with_beatmap(
            "00112233445566778899aabb".to_owned(),
            osr,
            "test.osr".to_owned(),
            SAMPLE_OSU.as_bytes(),
            6789,
            12345,
            None,
            None,
            None,
            None,
        )
        .expect("analysis ok");

        assert_eq!(analysis.payload.misses.len(), 1);
        let m = &analysis.payload.misses[0];
        assert_eq!(m.object_index, 1);
        assert_eq!(m.verdict, simulate::MissVerdict::Misaim);
        assert!(m.closest_distance_off.unwrap_or(0.0) > 20.0);

        let png = analysis
            .render_miss_png_by_index(0, true)
            .expect("render png");
        assert!(png.len() > 2000);
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");

        let light_png = analysis
            .render_miss_png_by_index(0, false)
            .expect("render light png");
        assert_eq!(&light_png[..8], b"\x89PNG\r\n\x1a\n");
    }

    #[test]
    fn test_sliderbreak_and_hr_alignment() {
        // Test sliderbreak when releasing/leaving slider before repeat + true HR vertical flip (y=100 -> 284).
        let hr_osu = "\
osu file format v14

[General]
AudioFilename: audio.mp3
StackLeniency: 0.7

[Metadata]
Title:HR Test
Artist:Tester
Creator:Mapper
Version:HR
BeatmapID:54321
BeatmapSetID:9876

[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1

[TimingPoints]
0,500,4,1,0,100,1,0

[HitObjects]
256,100,1000,1,0,0:0:0:0:
156,100,2000,2,0,L|356:100,2,200
";
        let actions = vec![
            Action {
                delta: 995,
                x: 256.0,
                y: 284.0,
                z: 0.0,
            },
            Action {
                delta: 5,
                x: 256.0,
                y: 284.0,
                z: 4.0,
            }, // hit circle 0 at flipped Y=284
            Action {
                delta: 30,
                x: 256.0,
                y: 284.0,
                z: 0.0,
            },
            Action {
                delta: 970,
                x: 156.0,
                y: 284.0,
                z: 4.0,
            }, // hit slider head @ 2000ms at flipped Y=284
            Action {
                delta: 50,
                x: 156.0,
                y: 284.0,
                z: 0.0,
            }, // release early at 2050ms -> misses tick & repeat -> sliderbreak!
            Action {
                delta: 1500,
                x: 40.0,
                y: 40.0,
                z: 0.0,
            }, // far away through slider end
        ];
        let osr = make_test_replay(beatmap::MOD_HR, actions);
        let analysis = analyze_osr_with_beatmap(
            "aabbccddeeff001122334455".to_owned(),
            osr,
            "hr_sb.osr".to_owned(),
            hr_osu.as_bytes(),
            9876,
            54321,
            None,
            None,
            None,
            None,
        )
        .expect("hr analysis ok");

        assert_eq!(analysis.payload.stats.count_miss, 0);
        assert_eq!(analysis.payload.stats.count_sliderbreak, 1);
        assert_eq!(analysis.payload.misses.len(), 1);
        assert!(analysis.payload.misses[0].is_sliderbreak);
        assert_eq!(
            analysis.payload.misses[0].verdict,
            simulate::MissVerdict::Sliderbreak
        );
        // Verify circle 0 was flipped vertically to y = 384 - 100 = 284
        assert!((analysis.payload.objects[0].y - 284.0).abs() < 0.01);
    }

    fn make_versioned_replay(
        version: u32,
        mods: u32,
        c300: u16,
        cmiss: u16,
        actions: Vec<Action>,
        lazer_json: Option<&str>,
    ) -> Vec<u8> {
        let mut raw_header = Vec::new();
        raw_header.push(0u8);
        raw_header.extend_from_slice(&version.to_le_bytes());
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
        raw_header.extend_from_slice(&10000u32.to_le_bytes());
        raw_header.extend_from_slice(&2u16.to_le_bytes());
        raw_header.push(0u8);
        raw_header.extend_from_slice(&mods.to_le_bytes());
        raw_header.push(0x00);
        raw_header.extend_from_slice(&638_000_000_000_000_000i64.to_le_bytes());
        let comp = compress_test_actions(&actions);
        raw_header.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        raw_header.extend_from_slice(&comp);
        raw_header.extend_from_slice(&0u64.to_le_bytes());

        let mut r = Replay::from_bytes(&raw_header).expect("parse seed");
        r.version = version;
        r.mods = ModSet::from_bits(mods);
        r.raw_replay_data = Some(comp);
        let mut buf = Vec::new();
        r.to_writer(&mut buf, None).expect("serialize");

        if let Some(json) = lazer_json {
            use xz2::stream::{LzmaOptions, Stream};
            use xz2::write::XzEncoder;
            let opts = LzmaOptions::new_preset(1).unwrap();
            let stream = Stream::new_lzma_encoder(&opts).unwrap();
            let mut enc = XzEncoder::new_stream(Vec::new(), stream);
            std::io::Write::write_all(&mut enc, json.as_bytes()).unwrap();
            let comp = enc.finish().unwrap();
            buf.extend_from_slice(&(comp.len() as u32).to_le_bytes());
            buf.extend_from_slice(&comp);
        }
        buf
    }

    #[test]
    fn test_lazer_vs_stable_notelock_and_slider_head_accuracy() {
        // Two closely spaced circles (1000ms, 1080ms) + a slider at 2000ms (OD 8 -> hit300=32, hit100=76, hit50=120).
        // Player skips circle 0 (@1000), clicks circle 1 (@1080) 30ms EARLY at t=1050 (which is >= 1000 and < 1000+120),
        // then clicks the slider head at t=2090 (+90ms = Hit50 on lazer, Hit300 on stable/classic) and holds to end.
        let osu = "\
osu file format v14

[General]
AudioFilename: audio.mp3
StackLeniency: 0.7

[Metadata]
Title:Lazer Rules Test
Artist:Tester
Creator:Mapper
Version:Diff
BeatmapID:33333
BeatmapSetID:44444

[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1

[TimingPoints]
0,500,4,1,0,100,1,0

[HitObjects]
100,192,1000,1,0,0:0:0:0:
256,192,1080,1,0,0:0:0:0:
156,192,2000,2,0,L|256:192,1,100
";
        let actions = vec![
            Action {
                delta: 1045,
                x: 256.0,
                y: 192.0,
                z: 0.0,
            },
            Action {
                delta: 5,
                x: 256.0,
                y: 192.0,
                z: 4.0,
            }, // t=1050: clicks circle 1 (-30ms early, while circle 0 @1000 still in late window!)
            Action {
                delta: 20,
                x: 256.0,
                y: 192.0,
                z: 0.0,
            },
            Action {
                delta: 1020,
                x: 156.0,
                y: 192.0,
                z: 4.0,
            }, // t=2090: slider head +90ms late (inside hit50=120, outside hit100=76)
            Action {
                delta: 350,
                x: 256.0,
                y: 192.0,
                z: 4.0,
            }, // hold to slider end (~2357ms)
            Action {
                delta: 100,
                x: 256.0,
                y: 192.0,
                z: 0.0,
            },
        ];

        // 1) osu!stable: circle 1 is NOTELOCKED (miss!), slider head gets Hit300 (classic leniency)
        let stable_osr = make_versioned_replay(20240101, 0, 1, 2, actions.clone(), None);
        let stable = analyze_osr_with_beatmap(
            "111111111111111111111111".to_owned(),
            stable_osr,
            "stable.osr".to_owned(),
            osu.as_bytes(),
            44444,
            33333,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert!(!stable.payload.replay.is_lazer);
        assert_eq!(stable.payload.hits[1].judgment, simulate::Judgment::Miss);
        assert_eq!(stable.payload.misses.len(), 2);
        assert_eq!(
            stable.payload.misses[1].verdict,
            simulate::MissVerdict::Notelock
        );
        assert_eq!(stable.payload.hits[2].judgment, simulate::Judgment::Hit300);

        // 2) Modern osu!lazer (no Classic): circle 1 HITS cleanly (no notelock!), slider head gets Hit50 (slider head acc!)
        let lazer_json = r#"{"rank":"B","mods":[],"statistics":{"great":1,"ok":0,"meh":1,"miss":1},"maximum_statistics":{"great":3}}"#;
        let lazer_osr =
            make_versioned_replay(30_000_019, 0, 1, 1, actions.clone(), Some(lazer_json));
        let lazer = analyze_osr_with_beatmap(
            "222222222222222222222222".to_owned(),
            lazer_osr,
            "lazer.osr".to_owned(),
            osu.as_bytes(),
            44444,
            33333,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert!(lazer.payload.replay.is_lazer);
        assert_eq!(lazer.payload.hits[1].judgment, simulate::Judgment::Hit300);
        assert_eq!(lazer.payload.misses.len(), 1); // only circle 0 missed!
        assert_eq!(lazer.payload.hits[2].judgment, simulate::Judgment::Hit50);

        // 3) osu!lazer WITH Classic (CL): restores classic notelock + classic slider head leniency!
        let cl_json = r#"{"rank":"C","mods":[{"acronym":"CL"}],"statistics":{"great":1,"miss":2},"maximum_statistics":{"great":3}}"#;
        let cl_osr = make_versioned_replay(30_000_019, 0, 1, 2, actions, Some(cl_json));
        let cl = analyze_osr_with_beatmap(
            "333333333333333333333333".to_owned(),
            cl_osr,
            "lazer_cl.osr".to_owned(),
            osu.as_bytes(),
            44444,
            33333,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert!(cl.payload.replay.is_lazer);
        assert_eq!(cl.payload.replay.mods, "CL");
        assert_eq!(cl.payload.hits[1].judgment, simulate::Judgment::Miss);
        assert_eq!(cl.payload.hits[2].judgment, simulate::Judgment::Hit300);
    }

    #[test]
    fn test_lazer_fail_slowdown_tail_and_rank_f() {
        // Simulates real osu!lazer fail (like Guest_playing_Hearts2Hearts): empty life_graph,
        // ScoreInfo rank="F", and dt collapsing to 2->1->0->0->0 during fail animation after last click.
        let osu = "\
osu file format v14

[General]
AudioFilename: audio.mp3
StackLeniency: 0.7

[Metadata]
Title:Lazer Fail Test
Artist:Tester
Creator:Mapper
Version:Diff
BeatmapID:55555
BeatmapSetID:66666

[Difficulty]
HPDrainRate:6
CircleSize:4
OverallDifficulty:8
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
256,192,30000,1,0,0:0:0:0:
";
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
            }, // t=2000 hit obj 2 (last click!)
            Action {
                delta: 20,
                x: 380.0,
                y: 192.0,
                z: 0.0,
            },
            // Lazer fail slowdown tail (dt collapsing to 2, 1, 0, 0, 0, 0)
            Action {
                delta: 100,
                x: 380.0,
                y: 200.0,
                z: 0.0,
            },
            Action {
                delta: 100,
                x: 380.0,
                y: 205.0,
                z: 0.0,
            },
            Action {
                delta: 50,
                x: 380.0,
                y: 208.0,
                z: 0.0,
            },
            Action {
                delta: 10,
                x: 380.0,
                y: 210.0,
                z: 0.0,
            },
            Action {
                delta: 4,
                x: 380.0,
                y: 211.0,
                z: 0.0,
            },
            Action {
                delta: 2,
                x: 380.0,
                y: 211.0,
                z: 0.0,
            },
            Action {
                delta: 1,
                x: 380.0,
                y: 211.0,
                z: 0.0,
            },
            Action {
                delta: 1,
                x: 380.0,
                y: 211.0,
                z: 0.0,
            },
            Action {
                delta: 0,
                x: 380.0,
                y: 211.0,
                z: 0.0,
            },
            Action {
                delta: 0,
                x: 380.0,
                y: 211.0,
                z: 0.0,
            },
            Action {
                delta: 0,
                x: 380.0,
                y: 211.0,
                z: 0.0,
            },
        ];
        let json = r#"{"rank":"F","mods":[],"statistics":{"great":2,"miss":1},"maximum_statistics":{"great":5}}"#;
        let osr = make_versioned_replay(30_000_019, 0, 2, 1, actions, Some(json));
        let res = analyze_osr_with_beatmap(
            "444444444444444444444444".to_owned(),
            osr,
            "lazer_fail.osr".to_owned(),
            osu.as_bytes(),
            66666,
            55555,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(res.payload.replay.fail_kind, FailKind::NormalFail);
        assert_eq!(res.payload.replay.grade, "F");
        assert_eq!(res.payload.misses.len(), 1);
        assert_eq!(res.payload.misses[0].object_index, 1);
        assert!(res.payload.replay.duration_ms < 2300.0);
    }

    #[test]
    fn test_lazer_scientific_notation_cursor_coords_not_truncated() {
        // Reproduces real osu!lazer bug where C# float.ToString() writes `1.23E-05` when cursor
        // crosses x=0, which caused `osu-db` 0.3's nom parser to silently truncate all later frames.
        use xz2::stream::{LzmaOptions, Stream};
        use xz2::write::XzEncoder;

        let frame_text = "0|100|192|0,\
            500|1.23E-05|192|0,\
            500|256|-4.5e-06|0,\
            0|256|192|4,\
            20|256|192|0,\
            480|356|192|8,\
            20|356|192|0,\
            480|156|192|4,\
            380|256|192|4,\
            120|256|192|0,\
            -12345|0|0|0,";

        let opts = LzmaOptions::new_preset(1).unwrap();
        let stream = Stream::new_lzma_encoder(&opts).unwrap();
        let mut enc = XzEncoder::new_stream(Vec::new(), stream);
        std::io::Write::write_all(&mut enc, frame_text.as_bytes()).unwrap();
        let comp_frames = enc.finish().unwrap();

        let score_json = r#"{"rank":"SH","mods":[{"acronym":"HD"}],"statistics":{"great":3,"ok":0,"meh":0,"miss":0},"maximum_statistics":{"great":3}}"#;
        let stream2 = Stream::new_lzma_encoder(&opts).unwrap();
        let mut enc2 = XzEncoder::new_stream(Vec::new(), stream2);
        std::io::Write::write_all(&mut enc2, score_json.as_bytes()).unwrap();
        let comp_json = enc2.finish().unwrap();

        let mut osr = Vec::new();
        osr.push(0u8);
        osr.extend_from_slice(&30_000_019u32.to_le_bytes());
        osr.extend_from_slice(&[0x0b, 8]);
        osr.extend_from_slice(b"deadbeef");
        osr.extend_from_slice(&[0x0b, 6]);
        osr.extend_from_slice(b"Tester");
        osr.extend_from_slice(&[0x0b, 8]);
        osr.extend_from_slice(b"cafebabe");
        osr.extend_from_slice(&3u16.to_le_bytes()); // 300
        osr.extend_from_slice(&0u16.to_le_bytes());
        osr.extend_from_slice(&0u16.to_le_bytes());
        osr.extend_from_slice(&0u16.to_le_bytes());
        osr.extend_from_slice(&0u16.to_le_bytes());
        osr.extend_from_slice(&0u16.to_le_bytes());
        osr.extend_from_slice(&1_000_000u32.to_le_bytes());
        osr.extend_from_slice(&4u16.to_le_bytes());
        osr.push(1u8);
        osr.extend_from_slice(&8u32.to_le_bytes()); // HD
        osr.push(0x00); // empty life_graph
        osr.extend_from_slice(&638_000_000_000_000_000i64.to_le_bytes());
        osr.extend_from_slice(&(comp_frames.len() as u32).to_le_bytes());
        osr.extend_from_slice(&comp_frames);
        osr.extend_from_slice(&7724112626u64.to_le_bytes());
        osr.extend_from_slice(&(comp_json.len() as u32).to_le_bytes());
        osr.extend_from_slice(&comp_json);

        // Verify osu-db does not decompress frames (preventing unbounded LZMA bombs),
        // while our bounded scientific-notation-safe decoder gets ALL 10 frames!
        let parsed = Replay::from_bytes(&osr).unwrap();
        assert!(parsed.replay_data.is_none());
        let full_frames = lazer::decode_osr_frames(&osr).unwrap();
        assert_eq!(full_frames.len(), 10);
        assert!((full_frames.last().unwrap().time - 2500.0).abs() < 1.0);

        let analysis = analyze_osr_with_beatmap(
            "555555555555555555555555".to_owned(),
            osr.clone(),
            "sci.osr".to_owned(),
            SAMPLE_OSU.as_bytes(),
            6789,
            12345,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(analysis.payload.replay.fail_kind, FailKind::None);
        assert_eq!(analysis.payload.replay.grade, "SH");
        assert_eq!(analysis.payload.misses.len(), 0);
        assert_eq!(analysis.payload.frames.t.len(), 10);

        let fi = fail::detect_osr_fail_for_render(&osr, SAMPLE_OSU.as_bytes()).unwrap();
        assert_eq!(fi.kind, FailKind::None);
    }

    #[test]
    fn test_physical_key_separation_and_hold_frametime_strain_fixes() {
        // Beatmap with a 30s intro, 6 circles, and 2 long sliders so we simultaneously verify:
        // 1. K1 (bit 4|1=5) and K2 (bit 8|2=10) never trigger/double-count M1/M2 holds or clicks.
        // 2. Long slider holds (450ms) do NOT create a 200ms+ peak in hold_histogram.
        // 3. Frametimes > 20ms (24ms, 33ms, 45ms, 60ms->50ms+) appear in frametime_histogram (0..=50ms).
        // 4. Strain timeline aligns to the 30s intro and reaches the end of the map even with 2.0x DT.
        let osu = r"osu file format v14

[General]
AudioFilename: audio.mp3
Mode: 0

[Metadata]
Title:DiagTest
Artist:Tester
Creator:Tester
Version:Insane

[Difficulty]
HPDrainRate:5
CircleSize:4
OverallDifficulty:8
ApproachRate:9
SliderMultiplier:1.4
SliderTickRate:1

[TimingPoints]
0,500,4,1,0,100,1,0

[HitObjects]
120,192,30000,1,0,0:0:0:0:
200,192,30500,1,0,0:0:0:0:
280,192,31000,1,0,0:0:0:0:
360,192,31500,1,0,0:0:0:0:
440,192,32000,1,0,0:0:0:0:
320,192,32500,1,0,0:0:0:0:
150,192,33000,2,0,L|290:192,1,140
350,192,34000,2,0,L|210:192,1,140
256,192,36000,1,0,0:0:0:0:
";
        // Build replay with K1 (5), K2 (10), pure M1 (1), pure M2 (2), >20ms frametime deltas, and 450ms slider holds
        let actions = vec![
            Action {
                delta: 29990,
                x: 120.0,
                y: 192.0,
                z: 0.0,
            },
            Action {
                delta: 10,
                x: 120.0,
                y: 192.0,
                z: 5.0,
            }, // 30000 K1 (5 = K1|M1)
            Action {
                delta: 24,
                x: 120.0,
                y: 192.0,
                z: 5.0,
            }, // +24ms ft
            Action {
                delta: 36,
                x: 120.0,
                y: 192.0,
                z: 0.0,
            }, // 30060 release K1 (60ms hold, +36ms ft)
            Action {
                delta: 440,
                x: 200.0,
                y: 192.0,
                z: 10.0,
            }, // 30500 K2 (10 = K2|M2)
            Action {
                delta: 33,
                x: 200.0,
                y: 192.0,
                z: 10.0,
            }, // +33ms ft
            Action {
                delta: 27,
                x: 200.0,
                y: 192.0,
                z: 0.0,
            }, // 30560 release K2 (60ms hold)
            Action {
                delta: 440,
                x: 280.0,
                y: 192.0,
                z: 5.0,
            }, // 31000 K1
            Action {
                delta: 45,
                x: 280.0,
                y: 192.0,
                z: 5.0,
            }, // +45ms ft
            Action {
                delta: 15,
                x: 280.0,
                y: 192.0,
                z: 0.0,
            }, // 31060 release K1 (60ms hold)
            Action {
                delta: 440,
                x: 360.0,
                y: 192.0,
                z: 10.0,
            }, // 31500 K2
            Action {
                delta: 60,
                x: 360.0,
                y: 192.0,
                z: 0.0,
            }, // 31560 release K2 (+60ms ft -> 50ms+ bucket)
            Action {
                delta: 440,
                x: 440.0,
                y: 192.0,
                z: 1.0,
            }, // 32000 pure M1
            Action {
                delta: 60,
                x: 440.0,
                y: 192.0,
                z: 0.0,
            }, // 32060 release M1 (60ms)
            Action {
                delta: 440,
                x: 320.0,
                y: 192.0,
                z: 2.0,
            }, // 32500 pure M2
            Action {
                delta: 60,
                x: 320.0,
                y: 192.0,
                z: 0.0,
            }, // 32560 release M2 (60ms)
            // Slider 1 at 33000..33500: hold K1 for 450ms
            Action {
                delta: 440,
                x: 150.0,
                y: 192.0,
                z: 5.0,
            },
            Action {
                delta: 450,
                x: 290.0,
                y: 192.0,
                z: 0.0,
            },
            // Slider 2 at 34000..34500: hold K2 for 450ms
            Action {
                delta: 550,
                x: 350.0,
                y: 192.0,
                z: 10.0,
            },
            Action {
                delta: 450,
                x: 210.0,
                y: 192.0,
                z: 0.0,
            },
            // Final circle at 36000
            Action {
                delta: 1550,
                x: 256.0,
                y: 192.0,
                z: 5.0,
            },
            Action {
                delta: 60,
                x: 256.0,
                y: 192.0,
                z: 0.0,
            },
        ];
        let osr = make_versioned_replay(20250401, 0, 9, 0, actions, None);
        let res = analyze_osr_with_beatmap(
            "666666666666666666666666".to_owned(),
            osr,
            "diag.osr".to_owned(),
            osu.as_bytes(),
            77777,
            88888,
            None,
            None,
            None,
            None,
        )
        .unwrap();

        // 1. Key discernment: 4 K1, 3 K2, 1 M1, 1 M2 (K1/K2 did NOT increment M1/M2!)
        assert_eq!(res.payload.stats.k1_presses, 4);
        assert_eq!(res.payload.stats.k2_presses, 3);
        assert_eq!(res.payload.stats.m1_presses, 1);
        assert_eq!(res.payload.stats.m2_presses, 1);

        // 2. Hold histogram: 7 pure circle taps of 60ms each, ZERO 200ms+ slider-hold spike!
        let hold_200 = res
            .payload
            .diagnostics
            .hold_histogram
            .iter()
            .find(|b| b.ms == 200)
            .unwrap()
            .count;
        let hold_60 = res
            .payload
            .diagnostics
            .hold_histogram
            .iter()
            .find(|b| b.ms == 60)
            .unwrap()
            .count;
        assert_eq!(hold_200, 0, "slider holds must not pile into 200ms bucket");
        assert_eq!(
            hold_60, 7,
            "all 7 circle taps (no K1/M1 duplication) should land in 60ms bucket"
        );
        assert!((res.payload.diagnostics.avg_hold_ms - 60.0).abs() < 0.5);

        // 3. Frametime histogram spans 0..=50ms and records >20ms frames
        assert_eq!(res.payload.diagnostics.frametime_histogram.len(), 51);
        assert!(res.payload.diagnostics.frametime_histogram[24].count >= 1);
        assert!(res.payload.diagnostics.frametime_histogram[33].count >= 1);
        assert!(res.payload.diagnostics.frametime_histogram[45].count >= 1);
        assert!(res.payload.diagnostics.frametime_histogram[50].count >= 1);

        // 4. Strain timeline starts around the 30s intro (NOT t=0) and spans to the end (~36000ms)
        let first_nonzero = res
            .payload
            .strains
            .iter()
            .find(|s| s.total > 0.0)
            .expect("should have non-zero strains");
        let last_strain = res.payload.strains.last().unwrap();
        assert!(
            first_nonzero.time_ms >= 29500.0 && first_nonzero.time_ms <= 31000.0,
            "first non-zero strain should align with 30s intro, got {}",
            first_nonzero.time_ms
        );
        assert!(
            last_strain.time_ms >= 35200.0 && last_strain.time_ms <= 36100.0,
            "last strain should reach end of beatmap (~36000ms), got {}",
            last_strain.time_ms
        );

        // Also check 2.0x lazer DT custom clock_rate strain alignment!
        let lazer_cfg_2x = lazer::LazerRulesetConfig {
            is_lazer: true,
            custom_speed_rate: Some(2.0),
            ..Default::default()
        };
        let map_2x = beatmap::ParsedBeatmap::parse_with_lazer(
            osu.as_bytes(),
            beatmap::MOD_DT,
            &lazer_cfg_2x,
        )
        .unwrap();
        let strains_2x =
            simulate::compute_strain_timeline(osu.as_bytes(), beatmap::MOD_DT, &map_2x);
        let first_nz_2x = strains_2x.iter().find(|s| s.total > 0.0).unwrap();
        let last_2x = strains_2x.last().unwrap();
        assert!(
            first_nz_2x.time_ms >= 29500.0 && first_nz_2x.time_ms <= 31200.0,
            "2.0x DT first non-zero strain misaligned: {}",
            first_nz_2x.time_ms
        );
        assert!(
            last_2x.time_ms >= 35000.0 && last_2x.time_ms <= 36100.0,
            "2.0x DT last strain misaligned: {}",
            last_2x.time_ms
        );
    }
}
