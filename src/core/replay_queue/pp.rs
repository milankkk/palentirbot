use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use eyre::{Context as _, Result};
use rosu_pp::Beatmap;
use tokio::{
    sync::{OnceCell, Semaphore},
    time::Duration,
};

static DOTNET_SIM_SEM: Semaphore = Semaphore::const_new(3);

use crate::core::analyzer::lazer::LazerModSpec;

use super::{PpTriple, adaptive::show_pp_select_menu, data::ReplaySlim};

pub(crate) struct TitleResult {
    pub title: String,
    pub stars: f64,
    pub is_fc: bool,
    pub pp_v4: PpTriple,
    pub pp_latest: Option<PpTriple>,
    pub pp_2025: Option<PpTriple>,
    pub pp_2024: Option<PpTriple>,
    pub pp_2022: Option<PpTriple>,
    pub pp_2021: Option<PpTriple>,
    pub max_possible_combo: u32,
    pub map_first_obj_ms: f64,
    pub map_last_obj_ms: f64,
}

#[derive(Copy, Clone)]
struct LatestSimResult {
    pp: f64,
    stars: Option<f64>,
    max_combo: Option<u32>,
    aim_pp: Option<f64>,
    speed_pp: Option<f64>,
    acc_pp: Option<f64>,
    reading_pp: Option<f64>,
}

#[derive(Copy, Clone)]
enum SimulateMode {
    Actual,
    NoChoke,
    Max,
}

const LEGACY_MOD_FLAGS: &[(u32, &str)] = &[
    (1, "nf"),
    (2, "ez"),
    (4, "td"),
    (8, "hd"),
    (16, "hr"),
    (128, "rx"),
    (256, "ht"),
    (1024, "fl"),
    (4096, "so"),
    (8192, "ap"),
    (1 << 23, "tp"),
    (1 << 29, "sv2"),
];

fn perf_calc_mod_arg(acronym: &str) -> Option<&'static str> {
    match acronym {
        "NF" => Some("nf"),
        "EZ" => Some("ez"),
        "TD" => Some("td"),
        "HD" => Some("hd"),
        "HR" => Some("hr"),
        "SD" => Some("sd"),
        "DT" => Some("dt"),
        "RX" => Some("rx"),
        "HT" => Some("ht"),
        "NC" => Some("nc"),
        "FL" => Some("fl"),
        "SO" => Some("so"),
        "AP" => Some("ap"),
        "PF" => Some("pf"),
        "TP" => Some("tp"),
        "V2" | "SV2" => Some("sv2"),
        "DC" => Some("dc"),
        "CL" => Some("cl"),
        "DA" => Some("da"),
        "MR" => Some("mr"),
        "TC" => Some("tc"),
        "BL" => Some("bl"),
        "ST" => Some("st"),
        "AC" => Some("ac"),
        "RD" => Some("rd"),
        "WU" => Some("wu"),
        "WD" => Some("wd"),
        "AS" => Some("as"),
        _ => None,
    }
}

fn append_lazer_mod_args(cmd: &mut tokio::process::Command, mods: &[LazerModSpec]) {
    for m in mods {
        let Some(flag) = perf_calc_mod_arg(&m.acronym) else {
            continue;
        };
        cmd.args(["-m", flag]);
        match m.acronym.as_str() {
            "DT" | "NC" | "HT" | "DC" => {
                if let Some(rate) = m.speed_change {
                    cmd.args(["-o", &format!("{}_speed_change={rate}", m.acronym)]);
                }
            }
            "DA" => {
                if let Some(cs) = m.da_cs {
                    cmd.args(["-o", &format!("DA_circle_size={cs}")]);
                }
                if let Some(ar) = m.da_ar {
                    cmd.args(["-o", &format!("DA_approach_rate={ar}")]);
                }
                if let Some(od) = m.da_od {
                    cmd.args(["-o", &format!("DA_overall_difficulty={od}")]);
                }
                if let Some(hp) = m.da_hp {
                    cmd.args(["-o", &format!("DA_drain_rate={hp}")]);
                }
                if let Some(true) = m.da_extended_limits {
                    cmd.args(["-o", "DA_extended_limits=True"]);
                }
            }
            "CL" => {
                if let Some(v) = m.classic_no_slider_head_accuracy {
                    cmd.args(["-o", &format!("CL_no_slider_head_accuracy={v}")]);
                }
                if let Some(v) = m.classic_note_lock {
                    cmd.args(["-o", &format!("CL_classic_note_lock={v}")]);
                }
                if let Some(v) = m.classic_health {
                    cmd.args(["-o", &format!("CL_classic_health={v}")]);
                }
            }
            "MR" => {
                if let Some(r) = m.mirror_reflection {
                    cmd.args(["-o", &format!("MR_reflection={r}")]);
                }
            }
            "EZ" => {
                if let Some(r) = m.ez_retries {
                    cmd.args(["-o", &format!("EZ_retries={r}")]);
                }
            }
            "HD" => {
                if let Some(v) = m.hd_only_fade_approach_circles {
                    cmd.args(["-o", &format!("HD_only_fade_approach_circles={v}")]);
                }
            }
            "RD" => {
                if let Some(seed) = m.rd_seed {
                    cmd.args(["-o", &format!("RD_seed={seed}")]);
                }
                if let Some(sharpness) = m.rd_angle_sharpness {
                    cmd.args(["-o", &format!("RD_angle_sharpness={sharpness}")]);
                }
            }
            "TP" => {
                if let Some(seed) = m.tp_seed {
                    cmd.args(["-o", &format!("TP_seed={seed}")]);
                }
            }
            _ => {}
        }
    }
}

fn has_lazer_slider_misses(
    replay: &ReplaySlim,
    is_lazer: bool,
    n_large_ticks: Option<u32>,
    n_sliders: Option<u32>,
) -> bool {
    replay.uses_lazer_slider_accuracy(is_lazer)
        && (replay.large_tick_misses.is_some_and(|m| m > 0)
            || n_large_ticks
                .zip(replay.large_tick_hits)
                .is_some_and(|(total, hits)| hits < total)
            || n_sliders
                .zip(replay.slider_end_hits)
                .is_some_and(|(total, hits)| hits < total))
}

#[allow(clippy::too_many_arguments)]
async fn calc_single_latest_pp(
    dotnet_path: &str,
    perf_calc_path: &str,
    map_path: &Path,
    replay: &ReplaySlim,
    n_large_ticks: Option<u32>,
    n_sliders: Option<u32>,
    mode: SimulateMode,
    is_lazer: bool,
) -> Option<LatestSimResult> {
    let Ok(_dotnet_permit) = DOTNET_SIM_SEM.acquire().await else {
        return None;
    };
    let mut cmd = tokio::process::Command::new(dotnet_path);
    cmd.env("DOTNET_ROLL_FORWARD", "Major");
    if std::env::var_os("DOTNET_ROOT").is_none() {
        let resolved =
            std::fs::canonicalize(dotnet_path).unwrap_or_else(|_| PathBuf::from(dotnet_path));
        if let Some(parent) = resolved.parent()
            && parent.join("host").join("fxr").is_dir()
        {
            cmd.env("DOTNET_ROOT", parent);
        }
    }
    cmd.arg(perf_calc_path);
    cmd.arg("simulate").arg("osu").arg("-j");

    let use_lazer_slider_acc = replay.uses_lazer_slider_accuracy(is_lazer);
    let is_stable_score_v2 = !is_lazer && (replay.mods & (1 << 29)) != 0;
    match mode {
        SimulateMode::Max => {}
        SimulateMode::NoChoke => {
            // Omit --combo so OsuSimulateCommand defaults to osu!lazer's own GetMaxCombo().
            cmd.args(["--goods", &replay.count_100.to_string()]);
            cmd.args(["--mehs", &replay.count_50.to_string()]);
            cmd.args(["--misses", "0"]);
        }
        SimulateMode::Actual => {
            cmd.args(["--combo", &replay.max_combo.to_string()]);
            cmd.args(["--goods", &replay.count_100.to_string()]);
            cmd.args(["--mehs", &replay.count_50.to_string()]);
            cmd.args(["--misses", &replay.count_miss.to_string()]);
            if use_lazer_slider_acc {
                let lt_misses = match (
                    n_large_ticks,
                    replay.large_tick_misses,
                    replay.large_tick_hits,
                ) {
                    (Some(total_lt), Some(explicit), _) => Some(explicit.min(total_lt)),
                    (Some(total_lt), None, Some(hits_lt)) => Some(total_lt.saturating_sub(hits_lt)),
                    (None, Some(explicit), _) => Some(explicit),
                    _ => None,
                };
                if let Some(lt_misses) = lt_misses {
                    cmd.args(["--large-tick-misses", &lt_misses.to_string()]);
                }
                if let (Some(total_sl), Some(hits_sl)) = (n_sliders, replay.slider_end_hits) {
                    let tail_misses = total_sl.saturating_sub(hits_sl);
                    cmd.args(["--slider-tail-misses", &tail_misses.to_string()]);
                }
            } else if !is_lazer && !is_stable_score_v2 && replay.score > 0 {
                cmd.args(["-l", &replay.score.to_string()]);
            }
        }
    }

    if let Some(lazer_mods) = &replay.lazer_mods {
        append_lazer_mod_args(&mut cmd, lazer_mods);
    } else {
        let m = replay.mods;
        for &(bit, acronym) in LEGACY_MOD_FLAGS {
            if (m & bit) != 0 {
                cmd.args(["-m", acronym]);
            }
        }
        if (m & 16384) != 0 {
            cmd.args(["-m", "pf"]);
        } else if (m & 32) != 0 {
            cmd.args(["-m", "sd"]);
        }
        if (m & 512) != 0 {
            cmd.args(["-m", "nc"]);
        } else if (m & 64) != 0 {
            cmd.args(["-m", "dt"]);
        }
        if !is_lazer && !is_stable_score_v2 {
            cmd.args(["-m", "cl"]);
        }
    }

    cmd.kill_on_drop(true);
    cmd.arg(map_path);

    match tokio::time::timeout(Duration::from_secs(30), cmd.output()).await {
        Ok(Ok(output)) if output.status.success() => {
            if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&output.stdout) {
                if let Some(attrs) = json.get("performance_attributes")
                    && let Some(pp) = attrs.get("pp").and_then(|pp| pp.as_f64())
                {
                    let diff = json.get("difficulty_attributes");
                    let stars = diff
                        .and_then(|d| d.get("star_rating"))
                        .and_then(|v| v.as_f64());
                    let max_combo = diff
                        .and_then(|d| d.get("max_combo"))
                        .and_then(|v| v.as_u64())
                        .and_then(|v| u32::try_from(v).ok())
                        .filter(|&mc| mc > 0);
                    let aim_pp = attrs.get("aim").and_then(|v| v.as_f64());
                    let speed_pp = attrs.get("speed").and_then(|v| v.as_f64());
                    let acc_pp = attrs.get("accuracy").and_then(|v| v.as_f64());
                    let reading_pp = attrs.get("reading").and_then(|v| v.as_f64());
                    return Some(LatestSimResult {
                        pp,
                        stars,
                        max_combo,
                        aim_pp,
                        speed_pp,
                        acc_pp,
                        reading_pp,
                    });
                }
                tracing::warn!("Failed to parse PP from JSON: {:?}", json);
            } else {
                tracing::warn!(
                    "Failed to parse JSON: {}",
                    String::from_utf8_lossy(&output.stdout)
                );
            }
        }
        Ok(Ok(output)) => {
            tracing::warn!(
                "Command failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(Err(err)) => {
            tracing::warn!("Failed to spawn PerformanceCalculator command: {err}");
        }
        Err(_) => {
            tracing::warn!("PerformanceCalculator timed out after 30s");
        }
    }
    None
}

async fn resolve_dotnet_path() -> Option<String> {
    if let Ok(custom) = std::env::var("DOTNET_PATH")
        && (custom == "dotnet" || tokio::fs::try_exists(&custom).await.unwrap_or(false))
    {
        return Some(custom);
    }
    let mut cmd = tokio::process::Command::new("dotnet");
    cmd.arg("--version").kill_on_drop(true);
    if let Ok(Ok(output)) = tokio::time::timeout(Duration::from_secs(5), cmd.output()).await
        && output.status.success()
    {
        return Some("dotnet".to_owned());
    }
    if let Ok(home) = std::env::var("HOME") {
        let user_dotnet = std::path::PathBuf::from(home).join(".dotnet/dotnet");
        if tokio::fs::try_exists(&user_dotnet).await.unwrap_or(false) {
            return Some(user_dotnet.to_string_lossy().into_owned());
        }
    }
    for p in [
        "/usr/bin/dotnet",
        "/usr/local/bin/dotnet",
        "/app/dotnet/dotnet",
    ] {
        if tokio::fs::try_exists(p).await.unwrap_or(false) {
            return Some(p.to_owned());
        }
    }
    None
}

async fn resolve_perf_calc_path() -> Option<String> {
    let candidate = if let Ok(custom) = std::env::var("PERF_CALC_PATH") {
        custom
    } else {
        let base = crate::core::BotConfig::get().paths.folders();
        let net10 = base
            .join("osu-tools/PerformanceCalculator/bin/Release/net10.0/PerformanceCalculator.dll");
        if tokio::fs::try_exists(&net10).await.unwrap_or(false) {
            net10.to_string_lossy().into_owned()
        } else {
            base.join(
                "osu-tools/PerformanceCalculator/bin/Release/net8.0/PerformanceCalculator.dll",
            )
            .to_string_lossy()
            .into_owned()
        }
    };
    tokio::fs::try_exists(&candidate)
        .await
        .unwrap_or(false)
        .then_some(candidate)
}

async fn resolve_perf_calc_tools() -> Option<(&'static str, &'static str)> {
    static DOTNET_PATH: OnceCell<String> = OnceCell::const_new();
    static PERF_CALC_PATH: OnceCell<String> = OnceCell::const_new();

    let (dotnet_path, perf_calc_path) = tokio::join!(
        DOTNET_PATH.get_or_try_init(|| async { resolve_dotnet_path().await.ok_or(()) }),
        PERF_CALC_PATH.get_or_try_init(|| async { resolve_perf_calc_path().await.ok_or(()) }),
    );
    Some((dotnet_path.ok()?.as_str(), perf_calc_path.ok()?.as_str()))
}

async fn calc_latest_stars_and_combo(
    map_path: &Path,
    replay: &ReplaySlim,
    is_lazer: bool,
) -> Option<(Option<f64>, Option<u32>)> {
    let (dotnet_path, perf_calc_path) = resolve_perf_calc_tools().await?;
    let max_res = calc_single_latest_pp(
        dotnet_path,
        perf_calc_path,
        map_path,
        replay,
        None,
        None,
        SimulateMode::Max,
        is_lazer,
    )
    .await?;
    Some((max_res.stars, max_res.max_combo))
}

async fn calc_latest_pp(
    map_path: &Path,
    replay: &ReplaySlim,
    rosu_max_combo: u32,
    n_large_ticks: Option<u32>,
    n_sliders: Option<u32>,
    is_lazer: bool,
) -> Option<(PpTriple, Option<f64>, Option<u32>)> {
    let (dotnet_path, perf_calc_path) = resolve_perf_calc_tools().await?;

    let slider_misses = has_lazer_slider_misses(replay, is_lazer, n_large_ticks, n_sliders);
    let is_fc =
        replay.count_miss == 0 && u32::from(replay.max_combo) == rosu_max_combo && !slider_misses;
    let is_ss = is_fc && replay.count_100 == 0 && replay.count_50 == 0;
    let is_stable_score_v2 = !is_lazer && (replay.mods & (1 << 29)) != 0;
    let same_actual_nochoke = is_fc && (is_lazer || is_stable_score_v2 || replay.score == 0);
    let skip_max = is_ss && same_actual_nochoke;
    let skip_nochoke = same_actual_nochoke || is_ss;

    let opt_sim = |skip: bool, mode: SimulateMode| async move {
        if skip {
            None
        } else {
            calc_single_latest_pp(
                dotnet_path,
                perf_calc_path,
                map_path,
                replay,
                n_large_ticks,
                n_sliders,
                mode,
                is_lazer,
            )
            .await
        }
    };

    let (actual_res, max_res, nochoke_res) = tokio::join!(
        calc_single_latest_pp(
            dotnet_path,
            perf_calc_path,
            map_path,
            replay,
            n_large_ticks,
            n_sliders,
            SimulateMode::Actual,
            is_lazer,
        ),
        opt_sim(skip_max, SimulateMode::Max),
        opt_sim(skip_nochoke, SimulateMode::NoChoke),
    );

    let actual = actual_res?;
    // If official osu!lazer max_combo differs from rosu-pp (e.g. 2B maps) and invalidates
    // our optimistic FC shortcut, fetch the missing Max/NoChoke simulation(s).
    let authoritative_mc = actual.max_combo.unwrap_or(rosu_max_combo);
    let true_is_fc =
        replay.count_miss == 0 && u32::from(replay.max_combo) == authoritative_mc && !slider_misses;
    let true_is_ss = true_is_fc && replay.count_100 == 0 && replay.count_50 == 0;
    let true_same_actual_nochoke =
        true_is_fc && (is_lazer || is_stable_score_v2 || replay.score == 0);

    let max_pp = if let Some(res) = max_res {
        res.pp
    } else if true_is_ss && true_same_actual_nochoke {
        actual.pp
    } else {
        calc_single_latest_pp(
            dotnet_path,
            perf_calc_path,
            map_path,
            replay,
            n_large_ticks,
            n_sliders,
            SimulateMode::Max,
            is_lazer,
        )
        .await?
        .pp
    };
    let nochoke_pp = if let Some(res) = nochoke_res {
        res.pp
    } else if true_same_actual_nochoke {
        actual.pp
    } else if true_is_ss {
        max_pp
    } else {
        calc_single_latest_pp(
            dotnet_path,
            perf_calc_path,
            map_path,
            replay,
            n_large_ticks,
            n_sliders,
            SimulateMode::NoChoke,
            is_lazer,
        )
        .await?
        .pp
    };

    Some((
        PpTriple {
            pp: actual.pp,
            nochoke_pp,
            max_pp,
            aim_pp: actual.aim_pp,
            speed_pp: actual.speed_pp,
            acc_pp: actual.acc_pp,
            reading_pp: actual.reading_pp,
        },
        actual.stars,
        actual.max_combo,
    ))
}

macro_rules! calc_historical_pp {
    (
        $krate:ident,
        $bytes:expr,
        $mods:expr,
        $c300:expr,
        $c100:expr,
        $c50:expr,
        $cmiss:expr,
        $combo:expr,
        $nc300:expr,
        $max_combo:expr
    ) => {
        $krate::Beatmap::from_bytes($bytes).ok().map(|map| {
            let diff = $krate::Difficulty::new().mods($mods).calculate(&map);
            let pp = $krate::Performance::new(diff.clone())
                .mods($mods)
                .n300($c300)
                .n100($c100)
                .n50($c50)
                .misses($cmiss)
                .combo($combo)
                .calculate()
                .pp();
            let max_pp = $krate::Performance::new(diff.clone())
                .mods($mods)
                .calculate()
                .pp();
            let nochoke_pp = $krate::Performance::new(diff)
                .mods($mods)
                .n300($nc300)
                .n100($c100)
                .n50($c50)
                .misses(0)
                .combo($max_combo)
                .calculate()
                .pp();
            PpTriple::basic(pp, nochoke_pp, max_pp)
        })
    };
}

pub(crate) async fn create_title(
    replay: &ReplaySlim,
    map_path: PathBuf,
    osu_bytes: Arc<[u8]>,
    map_title: &str,
    is_lazer: bool,
    include_historical_pp: bool,
) -> Result<TitleResult> {
    let osu_bytes_v4 = Arc::clone(&osu_bytes);
    let map_path_v4 = map_path.clone();
    let rosu_mods = replay.to_rosu_mods();
    let legacy_mods_val = replay.mods;
    let count_300 = replay.count_300 as u32;
    let count_100 = replay.count_100 as u32;
    let count_50 = replay.count_50 as u32;
    let count_miss = replay.count_miss as u32;
    let max_combo = replay.max_combo as u32;
    let total_300_nochoke = count_300 + count_miss;
    let score_val = replay.score;
    let large_tick_hits = replay.large_tick_hits;
    let small_tick_hits = replay.small_tick_hits;
    let slider_end_hits = replay.slider_end_hits;
    let use_lazer_slider_acc = replay.uses_lazer_slider_accuracy(is_lazer);

    let total_hits = replay.total_hits();
    let is_grade_f = replay.grade == rosu_v2::prelude::Grade::F;

    let (
        pp_v4,
        rosu_stars,
        max_possible_combo,
        map_first_obj_ms,
        map_last_obj_ms,
        is_partial_fail,
        n_large_ticks,
        n_sliders,
    ) = tokio::task::spawn_blocking(move || -> Result<_> {
        let map = Beatmap::from_bytes(&osu_bytes_v4)
            .with_context(|| format!("failed to parse map at {map_path_v4:?}"))?;

        let map_first_obj_ms = map.hit_objects.first().map_or(0.0, |o| o.start_time);
        let map_last_obj_ms = map
            .hit_objects
            .iter()
            .map(|o| {
                use rosu_pp::model::hit_object::{HitObjectKind, HoldNote, Spinner};
                match &o.kind {
                    HitObjectKind::Spinner(Spinner { duration })
                    | HitObjectKind::Hold(HoldNote { duration }) => o.start_time + *duration,
                    _ => o.start_time,
                }
            })
            .fold(0.0_f64, f64::max);

        let diff_attrs = rosu_pp::Difficulty::new()
            .mods(rosu_mods.clone())
            .lazer(is_lazer)
            .calculate(&map);

        let rosu_stars = diff_attrs.stars();
        let max_possible_combo = diff_attrs.max_combo();
        let (n_large_ticks, n_sliders) = match &diff_attrs {
            rosu_pp::any::DifficultyAttributes::Osu(osu) => {
                (Some(osu.n_large_ticks), Some(osu.n_sliders))
            }
            _ => (None, None),
        };
        let is_partial_fail =
            is_grade_f && total_hits > 0 && (total_hits as usize) < map.hit_objects.len();

        let actual_diff_attrs = if is_partial_fail {
            rosu_pp::Difficulty::new()
                .mods(rosu_mods.clone())
                .lazer(is_lazer)
                .passed_objects(total_hits)
                .calculate(&map)
        } else {
            diff_attrs.clone()
        };

        let mut perf = rosu_pp::Performance::new(actual_diff_attrs)
            .mods(rosu_mods.clone())
            .n300(count_300)
            .n100(count_100)
            .n50(count_50)
            .misses(count_miss)
            .combo(max_combo)
            .lazer(is_lazer);
        if is_partial_fail {
            perf = perf.passed_objects(total_hits);
        }

        if is_lazer {
            if let Some(v) = large_tick_hits {
                perf = perf.large_tick_hits(v);
            }
            if let Some(v) = small_tick_hits {
                perf = perf.small_tick_hits(v);
            }
            if use_lazer_slider_acc && let Some(v) = slider_end_hits {
                perf = perf.slider_end_hits(v);
            }
        } else if (legacy_mods_val & (1 << 29)) == 0 && score_val > 0 {
            perf = perf.legacy_total_score(score_val);
        }
        let actual_attrs = perf.calculate();
        let pp = actual_attrs.pp();
        let (aim_pp, speed_pp, acc_pp) = match &actual_attrs {
            rosu_pp::any::PerformanceAttributes::Osu(osu) => {
                (Some(osu.pp_aim), Some(osu.pp_speed), Some(osu.pp_acc))
            }
            _ => (None, None, None),
        };

        let max_pp = rosu_pp::Performance::new(diff_attrs.clone())
            .mods(rosu_mods.clone())
            .lazer(is_lazer)
            .calculate()
            .pp();

        let nochoke_pp = rosu_pp::Performance::new(diff_attrs)
            .mods(rosu_mods)
            .n300(total_300_nochoke)
            .n100(count_100)
            .n50(count_50)
            .misses(0)
            .combo(max_possible_combo)
            .lazer(is_lazer)
            .calculate()
            .pp();

        Ok((
            PpTriple {
                pp,
                nochoke_pp,
                max_pp,
                aim_pp,
                speed_pp,
                acc_pp,
                reading_pp: None,
            },
            rosu_stars,
            max_possible_combo,
            map_first_obj_ms,
            map_last_obj_ms,
            is_partial_fail,
            n_large_ticks,
            n_sliders,
        ))
    })
    .await
    .context("rosu_pp calculation task panicked")??;

    let latest_fut = async {
        if !is_partial_fail {
            calc_latest_pp(
                &map_path,
                replay,
                max_possible_combo,
                n_large_ticks,
                n_sliders,
                is_lazer,
            )
            .await
            .map(|(triple, stars, mc)| (Some(triple), stars, mc))
        } else {
            calc_latest_stars_and_combo(&map_path, replay, is_lazer)
                .await
                .map(|(stars, mc)| (None, stars, mc))
        }
    };

    let hist_fut = async {
        if include_historical_pp && !is_lazer && show_pp_select_menu() {
            tokio::task::spawn_blocking(move || {
                let pp_2025 = calc_historical_pp!(
                    rosu_pp_2025,
                    &osu_bytes,
                    legacy_mods_val,
                    count_300,
                    count_100,
                    count_50,
                    count_miss,
                    max_combo,
                    total_300_nochoke,
                    max_possible_combo
                );
                let pp_2024 = calc_historical_pp!(
                    rosu_pp_2024,
                    &osu_bytes,
                    legacy_mods_val,
                    count_300,
                    count_100,
                    count_50,
                    count_miss,
                    max_combo,
                    total_300_nochoke,
                    max_possible_combo
                );
                let pp_2022 = rosu_pp_2022::Beatmap::from_bytes(&osu_bytes)
                    .ok()
                    .map(|map_2022| {
                        let max_attrs = rosu_pp_2022::AnyPP::new(&map_2022)
                            .mods(legacy_mods_val)
                            .calculate();
                        let max_pp = max_attrs.pp();
                        let actual_attrs = rosu_pp_2022::AnyPP::new(&map_2022)
                            .attributes(max_attrs)
                            .mods(legacy_mods_val)
                            .n300(count_300 as usize)
                            .n100(count_100 as usize)
                            .n50(count_50 as usize)
                            .n_misses(count_miss as usize)
                            .combo(max_combo as usize)
                            .calculate();
                        let pp = actual_attrs.pp();
                        let nochoke_pp = rosu_pp_2022::AnyPP::new(&map_2022)
                            .attributes(actual_attrs)
                            .mods(legacy_mods_val)
                            .n300(total_300_nochoke as usize)
                            .n100(count_100 as usize)
                            .n50(count_50 as usize)
                            .n_misses(0)
                            .combo(max_possible_combo as usize)
                            .calculate()
                            .pp();
                        PpTriple::basic(pp, nochoke_pp, max_pp)
                    });
                let pp_2021 = calc_historical_pp!(
                    rosu_pp_2021,
                    &osu_bytes,
                    legacy_mods_val,
                    count_300,
                    count_100,
                    count_50,
                    count_miss,
                    max_combo,
                    total_300_nochoke,
                    max_possible_combo
                );
                (pp_2025, pp_2024, pp_2022, pp_2021)
            })
            .await
            .context("historical rosu_pp task panicked")
        } else {
            Ok((None, None, None, None))
        }
    };

    let (latest_res, hist_res) = tokio::join!(latest_fut, hist_fut);
    let (pp_latest, latest_stars, latest_max_combo) = match latest_res {
        Some((triple_opt, stars_opt, mc_opt)) => (triple_opt, stars_opt, mc_opt),
        None => (None, None, None),
    };
    let (pp_2025, pp_2024, pp_2022, pp_2021) = hist_res?;

    let max_possible_combo = latest_max_combo.unwrap_or(max_possible_combo);
    let stars = crate::util::numbers::round_2_decimals(latest_stars.unwrap_or(rosu_stars));
    let is_fc = count_miss == 0
        && max_combo == max_possible_combo
        && !has_lazer_slider_misses(replay, is_lazer, n_large_ticks, n_sliders);

    let player = replay.player_name.as_deref().unwrap_or("Unknown player");
    let acc = replay.accuracy();
    let mods_display = replay.format_mods();
    let mods = if mods_display == "NM" {
        String::new()
    } else {
        format!(" +{mods_display}")
    };
    let active_pp = pp_latest.unwrap_or(pp_v4).pp;
    let pp_suffix = if active_pp.is_finite() && active_pp > 0.0 {
        format!(" • {}pp", active_pp.round() as u64)
    } else {
        String::new()
    };

    Ok(TitleResult {
        title: format!("[{stars}⭐] {player} | {map_title}{mods} ({acc}%){pp_suffix}"),
        stars,
        is_fc,
        pp_v4,
        pp_latest,
        pp_2025,
        pp_2024,
        pp_2022,
        pp_2021,
        max_possible_combo,
        map_first_obj_ms,
        map_last_obj_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rosu_v2::prelude::Grade;

    fn sample_replay_slim(mods: u32, lazer_mods: Option<Vec<LazerModSpec>>) -> ReplaySlim {
        ReplaySlim {
            beatmap_hash: None,
            count_300: 100,
            count_100: 0,
            count_50: 0,
            count_miss: 0,
            max_combo: 150,
            mods,
            player_name: Some("Tester".to_owned()),
            replay_hash: None,
            score: 0,
            timestamp: None,
            grade: Grade::S,
            accuracy_override: None,
            large_tick_hits: Some(10),
            large_tick_misses: None,
            small_tick_hits: Some(5),
            slider_end_hits: Some(20),
            lazer_mods,
        }
    }

    #[test]
    fn test_has_lazer_slider_misses_respects_classic() {
        let non_classic = sample_replay_slim(0, Some(vec![]));
        assert!(has_lazer_slider_misses(
            &non_classic,
            true,
            Some(10),
            Some(25)
        ));
        assert!(!has_lazer_slider_misses(
            &non_classic,
            false,
            Some(10),
            Some(25)
        ));

        let classic_default = sample_replay_slim(
            0,
            Some(vec![LazerModSpec {
                acronym: "CL".to_owned(),
                ..Default::default()
            }]),
        );
        assert!(!has_lazer_slider_misses(
            &classic_default,
            true,
            Some(10),
            Some(25)
        ));

        let classic_lazer_slider_acc = sample_replay_slim(
            0,
            Some(vec![LazerModSpec {
                acronym: "CL".to_owned(),
                classic_no_slider_head_accuracy: Some(false),
                ..Default::default()
            }]),
        );
        assert!(has_lazer_slider_misses(
            &classic_lazer_slider_acc,
            true,
            Some(10),
            Some(25)
        ));
    }

    #[test]
    fn test_append_lazer_mod_args_custom_settings() {
        let specs = LazerModSpec::parse_json_array(&serde_json::json!([
            {"acronym": "HD"},
            {"acronym": "DT", "settings": {"speed_change": 1.1}},
            {"acronym": "CL"},
            {"acronym": "DA", "settings": {"circle_size": 5.5, "extended_limits": true}},
            {"acronym": "RD", "settings": {"seed": 123, "angle_sharpness": 5.0}},
            {"acronym": "TP", "settings": {"seed": 77}},
            {"acronym": "SV2"},
            {"acronym": "UNKNOWN"}
        ]))
        .unwrap();
        let mut cmd = tokio::process::Command::new("echo");
        append_lazer_mod_args(&mut cmd, &specs);
        let args: Vec<String> = cmd
            .as_std()
            .get_args()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            vec![
                "-m",
                "hd",
                "-m",
                "dt",
                "-o",
                "DT_speed_change=1.1",
                "-m",
                "cl",
                "-m",
                "da",
                "-o",
                "DA_circle_size=5.5",
                "-o",
                "DA_extended_limits=True",
                "-m",
                "rd",
                "-o",
                "RD_seed=123",
                "-o",
                "RD_angle_sharpness=5",
                "-m",
                "tp",
                "-o",
                "TP_seed=77",
                "-m",
                "sv2",
            ]
        );
    }
}
