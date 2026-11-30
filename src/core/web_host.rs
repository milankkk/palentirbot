use std::{
    collections::hash_map::RandomState,
    hash::{BuildHasher, Hasher},
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

use eyre::Result;
use osu_db::{Mode, Replay};
use palentir_web_api::{
    AnalysisMediaKind, BoxFuture, SubmitWebRenderInput, SubmitWebRenderOk, WebBackendHost,
    WebDanserSettings, WebJobSnapshot,
};
use rosu_v2::prelude::{GameModsLegacy, Grade};
use tokio::sync::RwLock;

use crate::{
    commands::danser::{
        render_score::parse_osu_score_ref,
        settings::{
            current_skin_basename, default_settings_path, resolve_skin_name,
            rewrite_current_skin_path,
        },
    },
    core::{
        analyzer::{
            analyze_osr_bytes as core_analyze_osr_bytes,
            analyze_score_ref as core_analyze_score_ref, get_cached_session, is_valid_session_id,
        },
        replay_queue::{
            is_lazer_replay, RenderOptions, ReplayData, ReplaySlim, TimePoints, WebJobHandle,
            WebJobState,
        },
        settings::{DanserSettings, RenderQuality},
        BotConfig, Context,
    },
    util::fs::write_json_atomic,
};

const MAX_WEB_JOBS_PER_IP: usize = 2;
const MAX_TOTAL_QUEUE_LEN: usize = 15;

static TOKEN_SEQ: AtomicU64 = AtomicU64::new(1);

pub(crate) struct WebHost<'a>(pub &'a Context);

impl WebBackendHost for WebHost<'_> {
    fn skins_dir(&self) -> PathBuf {
        BotConfig::get().paths.skins()
    }

    fn danser_dir(&self) -> PathBuf {
        BotConfig::get().paths.danser().clone()
    }

    fn list_installed_skin_ids(&self) -> std::result::Result<Vec<String>, String> {
        let mut guard = self.0.skin_list();
        guard
            .get()
            .map(|list| {
                list.iter()
                    .map(|os| os.to_string_lossy().into_owned())
                    .collect()
            })
            .map_err(|err| err.to_string())
    }

    fn queue_length<'a>(&'a self) -> BoxFuture<'a, usize> {
        Box::pin(async move { self.0.replay_queue.queue.lock().await.len() })
    }

    fn default_web_settings<'a>(&'a self) -> BoxFuture<'a, WebDanserSettings> {
        Box::pin(async move {
            match load_default_danser_settings().await {
                Ok(d) => web_settings_from_danser(&d),
                Err(_) => WebDanserSettings::default(),
            }
        })
    }

    fn inspect_osr_bytes<'a>(
        &'a self,
        osr_bytes: Vec<u8>,
        filename: String,
    ) -> BoxFuture<'a, std::result::Result<serde_json::Value, (u16, String)>> {
        Box::pin(async move {
            let raw_replay = Replay::from_bytes(&osr_bytes).map_err(|_| {
                (
                    400,
                    "Could not parse .osr replay file. Make sure it is a valid osu! replay."
                        .to_owned(),
                )
            })?;

            if raw_replay.mode != Mode::Standard {
                return Err((400, "Only osu!standard replays are supported.".to_owned()));
            }

            let is_lazer = is_lazer_replay(raw_replay.version);
            let slim = ReplaySlim::from(raw_replay);
            let legacy_mods = GameModsLegacy::from_bits(slim.mods);
            let mods_str = if legacy_mods.is_empty() {
                "NM".to_owned()
            } else {
                legacy_mods.to_string()
            };
            let grade_str = match slim.grade {
                Grade::XH => "SSH",
                Grade::X => "SS",
                Grade::SH => "SH",
                Grade::S => "S",
                Grade::A => "A",
                Grade::B => "B",
                Grade::C => "C",
                Grade::D => "D",
                Grade::F => "F",
            };

            let mut map_title: Option<String> = None;
            let mut stars: Option<f64> = None;
            let mut beatmap_id: Option<u32> = None;
            let mut mapset_id: Option<u32> = None;
            let mut map_max_combo: Option<u32> = None;
            let mut beatmap_url: Option<String> = None;

            if let Some(ref hash) = slim.beatmap_hash {
                if let Ok(map) = crate::osu_call!(self.0, |osu| osu.beatmap().checksum(hash)) {
                    beatmap_id = Some(map.map_id);
                    mapset_id = Some(map.mapset_id);
                    stars = Some((f64::from(map.stars) * 100.0).round() / 100.0);
                    map_max_combo = map.max_combo;
                    beatmap_url = Some(format!("https://osu.ppy.sh/b/{}", map.map_id));
                    if let Some(ref ms) = map.mapset {
                        map_title = Some(format!("{} - {} [{}]", ms.artist, ms.title, map.version));
                    } else {
                        map_title = Some(map.version);
                    }
                }
            }

            Ok(serde_json::json!({
                "filename": filename,
                "player": slim.player_name.as_deref().unwrap_or("Unknown"),
                "map_title": map_title,
                "stars": stars,
                "mods": mods_str,
                "accuracy": slim.accuracy(),
                "grade": grade_str,
                "score": slim.score,
                "max_combo": slim.max_combo,
                "map_max_combo": map_max_combo,
                "count_300": slim.count_300,
                "count_100": slim.count_100,
                "count_50": slim.count_50,
                "count_miss": slim.count_miss,
                "is_lazer": is_lazer,
                "beatmap_id": beatmap_id,
                "mapset_id": mapset_id,
                "beatmap_url": beatmap_url,
                "has_beatmap_hash": slim.beatmap_hash.as_deref().is_some_and(|h| !h.is_empty()),
            }))
        })
    }

    fn submit_web_render<'a>(
        &'a self,
        input: SubmitWebRenderInput,
    ) -> BoxFuture<'a, std::result::Result<SubmitWebRenderOk, (u16, String)>> {
        Box::pin(async move {
            let ctx = self.0;
            let raw_replay = Replay::from_bytes(&input.osr_bytes)
                .map_err(|_| (400, "Could not parse .osr replay file.".to_owned()))?;
            if raw_replay.mode != Mode::Standard {
                return Err((400, "Only osu!standard replays are supported.".to_owned()));
            }

            let is_lazer = is_lazer_replay(raw_replay.version);
            let slim = ReplaySlim::from(raw_replay);
            if slim.beatmap_hash.as_deref().is_none_or(str::is_empty) {
                return Err((400, "Replay file is missing a beatmap hash.".to_owned()));
            }

            let start_secs = match input
                .options
                .start
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "0")
            {
                Some(s) => TimePoints::parse_single(s)
                    .map_err(|msg| (400, format!("Start time: {msg}")))?,
                None => 0,
            };
            let end_secs = match input
                .options
                .end
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "0")
            {
                Some(s) => TimePoints::parse_single(s)
                    .map_err(|msg| (400, format!("End time: {msg}")))?,
                None => 0,
            };
            if end_secs > 0 && end_secs <= start_secs {
                return Err((
                    400,
                    "End timestamp must be greater than start timestamp.".to_owned(),
                ));
            }
            let offset_ms = input.options.offset_ms.map(|v| v.clamp(-5000, 5000));
            let override_skin = match input
                .options
                .skin
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(s) => match resolve_skin_name(ctx, s) {
                    Ok(Some(resolved)) => Some(resolved),
                    Ok(None) => return Err((400, format!("Skin `{s}` not found on server."))),
                    Err(_) => return Err((500, "Failed to read installed skins.".to_owned())),
                },
                None => None,
            };

            let mut danser_settings = load_default_danser_settings().await.map_err(|err| {
                warn!(?err, "Failed loading default.json for web render");
                (500, "Server default settings are unavailable.".to_owned())
            })?;

            if let Some(ref raw_json) = input.raw_settings_json {
                if !raw_json.trim().is_empty() {
                    let uploaded: DanserSettings = serde_json::from_str(raw_json).map_err(|err| {
                        (400, format!("Invalid imported Danser JSON: {err}"))
                    })?;
                    danser_settings.merge_sanitized_user_settings(uploaded);
                }
            }

            if let Some(ref ws) = input.settings {
                apply_web_settings_to_danser(ws, ctx, &mut danser_settings, input.can_use_900p)
                    .map_err(|msg| (400, msg))?;
            }
            danser_settings.clamp_safe_user_fields();
            danser_settings.clamp_render_quality(input.can_use_900p);

            let token = generate_token();
            let config = BotConfig::get();
            let settings_name = format!("web_{token}");
            let settings_path = config
                .paths
                .danser()
                .join(format!("settings/{settings_name}.json"));

            if let Err(err) = write_json_atomic(&settings_path, &danser_settings, true).await {
                warn!(?err, "Failed writing temporary web render settings");
                return Err((500, "Failed preparing render settings.".to_owned()));
            }

            let safe_base = sanitize_filename(&input.filename);
            let osr_path: PathBuf = config
                .paths
                .downloads()
                .join(format!("web_{token}_{safe_base}.osr"));
            if let Err(err) = tokio::fs::write(&osr_path, &input.osr_bytes).await {
                let _ = tokio::fs::remove_file(&settings_path).await;
                warn!(?err, "Failed writing web render .osr file");
                return Err((500, "Failed saving uploaded replay.".to_owned()));
            }

            let now = time::OffsetDateTime::now_utc().unix_timestamp();
            let handle = Arc::new(WebJobHandle {
                token: token.clone(),
                client_ip: input.client_ip,
                settings_name,
                settings_path: settings_path.clone(),
                state: RwLock::new(WebJobState::new_queued(None, now)),
            });

            let opts = RenderOptions {
                start: start_secs,
                end: end_secs,
                pitch: input.options.pitch,
                skin: override_skin,
                skip_intro: input.options.skip_intro,
                offset_ms,
                force_rerender: input.options.force_rerender,
                skip_info_embed: true,
            };

            let replay_data =
                ReplayData::for_web(osr_path.clone(), slim, is_lazer, opts, Arc::clone(&handle));
            match ctx
                .replay_queue
                .push_web(
                    replay_data,
                    handle,
                    MAX_WEB_JOBS_PER_IP,
                    MAX_TOTAL_QUEUE_LEN,
                )
                .await
            {
                Ok((position, queue_length)) => {
                    let token_prefix = &token[..token.len().min(8)];
                    info!(
                        token_prefix = %token_prefix,
                        position,
                        queue_length,
                        "Enqueued web replay render"
                    );
                    Ok(SubmitWebRenderOk {
                        job_id: token,
                        position,
                        queue_length,
                    })
                }
                Err(msg) => {
                    let _ = tokio::fs::remove_file(&osr_path).await;
                    let _ = tokio::fs::remove_file(&settings_path).await;
                    Err((429, msg))
                }
            }
        })
    }

    fn get_web_job<'a>(&'a self, token: &'a str) -> BoxFuture<'a, Option<WebJobSnapshot>> {
        Box::pin(async move {
            let handle = self.0.replay_queue.get_web_job(token).await?;
            let (position, queue_length) = self.0.replay_queue.web_job_queue_info(token).await;
            let st = handle.state.read().await.clone();
            Some(WebJobSnapshot {
                job_id: handle.token.clone(),
                position,
                queue_length,
                status: st.status,
                progress: st.progress,
                title: st.title,
                watch_url: st.watch_url,
                watch_path: st.watch_path,
                video_url: st.video_url,
                thumbnail_url: st.thumbnail_url,
                error: st.error,
                created_at: st.created_at,
                finished_at: st.finished_at,
            })
        })
    }

    fn cancel_web_job<'a>(&'a self, token: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async move { self.0.replay_queue.cancel_web_job(token).await })
    }

    fn analyze_osr_bytes<'a>(
        &'a self,
        bytes: Vec<u8>,
        filename: String,
    ) -> BoxFuture<'a, std::result::Result<serde_json::Value, String>> {
        Box::pin(async move {
            let analysis = core_analyze_osr_bytes(self.0, bytes, filename).await?;
            serde_json::to_value(&analysis.payload)
                .map_err(|err| format!("Failed serializing analysis payload: {err}"))
        })
    }

    fn analyze_score_url<'a>(
        &'a self,
        score_url: &'a str,
    ) -> BoxFuture<'a, std::result::Result<serde_json::Value, String>> {
        Box::pin(async move {
            let sr = parse_osu_score_ref(score_url).ok_or_else(|| {
                "Invalid osu! score URL or ID. Example: https://osu.ppy.sh/scores/1234567890"
                    .to_owned()
            })?;
            let analysis = core_analyze_score_ref(self.0, sr).await?;
            serde_json::to_value(&analysis.payload)
                .map_err(|err| format!("Failed serializing analysis payload: {err}"))
        })
    }

    fn get_analysis_session<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, std::result::Result<Option<serde_json::Value>, String>> {
        Box::pin(async move {
            if !is_valid_session_id(session_id) {
                return Err("Invalid session ID.".to_owned());
            }
            let Some(analysis) = get_cached_session(session_id) else {
                return Ok(None);
            };
            serde_json::to_value(&analysis.payload)
                .map(Some)
                .map_err(|err| format!("Failed serializing analysis payload: {err}"))
        })
    }

    fn get_analysis_media_path<'a>(
        &'a self,
        session_id: &'a str,
        kind: AnalysisMediaKind,
    ) -> BoxFuture<'a, Option<PathBuf>> {
        Box::pin(async move {
            let analysis = get_cached_session(session_id)?;
            match kind {
                AnalysisMediaKind::Bg => analysis.bg_path.clone(),
                AnalysisMediaKind::Audio => analysis.audio_path.clone(),
            }
        })
    }

    fn render_analysis_miss_png<'a>(
        &'a self,
        session_id: &'a str,
        idx: usize,
        dark_mode: bool,
    ) -> BoxFuture<'a, std::result::Result<Vec<u8>, (u16, String)>> {
        Box::pin(async move {
            let analysis =
                get_cached_session(session_id).ok_or_else(|| (404, "Not found".to_owned()))?;
            match tokio::task::spawn_blocking(move || {
                analysis.render_miss_png_by_index(idx, dark_mode)
            })
            .await
            {
                Ok(Ok(png)) => Ok(png),
                Ok(Err(err)) => Err((404, err.to_string())),
                Err(_) => Err((500, "Failed rendering miss image.".to_owned())),
            }
        })
    }
}

fn web_settings_from_danser(s: &DanserSettings) -> WebDanserSettings {
    WebDanserSettings {
        skin: current_skin_basename(s),
        dim: (s.playfield.background.dim.normal * 100.0)
            .round()
            .clamp(0.0, 100.0) as u8,
        cursor_scale: (s.skin.cursor.scale * 100.0).round() / 100.0,
        cursor_ripples: s.cursor.cursor_ripples,
        storyboard: s.playfield.background.load_storyboards,
        video: s.playfield.background.load_videos,
        motion_blur: s.recording.motion_blur.enabled,
        pp: s.gameplay.pp_counter.show,
        pp_decimals: s.gameplay.pp_counter.decimals.min(3),
        hit_error_meter: s.gameplay.hit_error_meter.show,
        hit_error_decimals: s.gameplay.hit_error_meter.unstable_rate_decimals.min(3),
        aim_error_meter: s.gameplay.aim_error_meter.show,
        aim_error_decimals: s.gameplay.aim_error_meter.unstable_rate_decimals.min(3),
        hit_counter: s.gameplay.hit_counter.show,
        sliderbreaks: s.gameplay.hit_counter.show_sliderbreaks,
        strain_graph: s.gameplay.strain_graph.show,
        strain_graph_outline: s.gameplay.strain_graph.outline.show,
        leaderboard: s.gameplay.score_board.show,
        key_overlay: s.gameplay.key_overlay.show,
        music_volume: (s.audio.music_volume * 100.0).round().clamp(0.0, 100.0) as u8,
        hitsound_volume: (s.audio.sample_volume * 100.0).round().clamp(0.0, 100.0) as u8,
        beatmap_hitsounds: !s.audio.ignore_beatmap_samples,
        skip_intro: s.gameplay.always_skip_intro,
        results_screen: s.gameplay.show_results_screen,
        resolution: s.current_render_quality().code().to_owned(),
    }
}

fn apply_web_settings_to_danser(
    ws: &WebDanserSettings,
    ctx: &Context,
    target: &mut DanserSettings,
    can_use_900p: bool,
) -> std::result::Result<(), String> {
    if !ws.skin.trim().is_empty() {
        match resolve_skin_name(ctx, &ws.skin) {
            Ok(Some(resolved)) => rewrite_current_skin_path(target, &resolved),
            Ok(None) => return Err(format!("Unknown skin `{}`.", ws.skin)),
            Err(err) => {
                warn!(?err, "Failed resolving skin list");
                return Err("Failed to load available skins.".to_owned());
            }
        }
    }

    target.playfield.background.dim.normal = f64::from(ws.dim.min(100)) / 100.0;
    let cs = if ws.cursor_scale.is_finite() {
        ws.cursor_scale.clamp(0.1, 2.0)
    } else {
        1.0
    };
    target.skin.cursor.scale = cs;
    target.cursor.cursor_ripples = ws.cursor_ripples;
    target.playfield.background.load_storyboards = ws.storyboard;
    target.playfield.background.load_videos = ws.video;
    target.recording.motion_blur.enabled = ws.motion_blur;

    target.gameplay.pp_counter.show = ws.pp;
    target.gameplay.pp_counter.decimals = ws.pp_decimals.min(3);
    target.gameplay.hit_error_meter.show = ws.hit_error_meter;
    target.gameplay.hit_error_meter.unstable_rate_decimals = ws.hit_error_decimals.min(3);
    target.gameplay.aim_error_meter.show = ws.aim_error_meter;
    target.gameplay.aim_error_meter.unstable_rate_decimals = ws.aim_error_decimals.min(3);
    target.gameplay.hit_counter.show = ws.hit_counter;
    target.gameplay.hit_counter.show_sliderbreaks = ws.sliderbreaks;
    target.gameplay.strain_graph.show = ws.strain_graph;
    target.gameplay.strain_graph.outline.show = ws.strain_graph_outline;
    target.gameplay.score_board.show = ws.leaderboard;
    target.gameplay.key_overlay.show = ws.key_overlay;

    target.audio.music_volume = f64::from(ws.music_volume.min(100)) / 100.0;
    target.audio.sample_volume = f64::from(ws.hitsound_volume.min(100)) / 100.0;
    target.audio.ignore_beatmap_samples = !ws.beatmap_hitsounds;
    target.gameplay.always_skip_intro = ws.skip_intro;
    target.gameplay.show_results_screen = ws.results_screen;

    let requested = RenderQuality::from_code(&ws.resolution).unwrap_or(if can_use_900p {
        RenderQuality::HdPlus900p60
    } else {
        RenderQuality::Hd720p60
    });
    target.apply_render_quality(requested.cap_for_entitlement(can_use_900p));
    Ok(())
}

async fn load_default_danser_settings() -> Result<DanserSettings> {
    let bytes = tokio::fs::read(default_settings_path()).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn generate_token() -> String {
    if let Ok(csprng_hex) = crate::core::web_auth::generate_random_hex_32() {
        return csprng_hex;
    }
    let seq = TOKEN_SEQ.fetch_add(1, Ordering::Relaxed);
    let now = time::OffsetDateTime::now_utc().unix_timestamp_nanos();
    let mut h1 = RandomState::new().build_hasher();
    h1.write_u64(seq);
    h1.write_i128(now);
    let a = h1.finish();
    let mut h2 = RandomState::new().build_hasher();
    h2.write_u64(a);
    h2.write_u64(seq.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let b = h2.finish();
    format!("{a:016x}{b:016x}")
}

fn sanitize_filename(name: &str) -> String {
    let stem = name.rsplit(['/', '\\']).next().unwrap_or("replay");
    let stem = stem
        .strip_suffix(".osr")
        .or_else(|| stem.strip_suffix(".OSR"))
        .unwrap_or(stem);
    let mut out = String::with_capacity(stem.len().min(48));
    for c in stem.chars() {
        if out.len() >= 48 {
            break;
        }
        if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
            out.push(c);
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "replay".to_owned()
    } else {
        trimmed.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sanitize_filename_token_and_skin_normalization() {
        assert_eq!(sanitize_filename("../weird name (1).osr"), "weird_name__1");
        let tok = generate_token();
        assert_eq!(tok.len(), 64);
        assert!(tok.bytes().all(|b| b.is_ascii_hexdigit()));

        let mut ds = DanserSettings::default();
        ds.skin.current_skin = "..".to_owned();
        ds.normalize_current_skin();
        assert_eq!(ds.skin.current_skin, "default");
        assert!(ds.has_normalized_skin());
    }
}
