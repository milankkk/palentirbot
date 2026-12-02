//! Discord Miss Analyzer commands (`/miss`, `!miss`), passive `.osr` paste prompt
//! ("Miss Analyzer" vs "Render Replay"), and interactive miss pagination buttons.

use std::{
    collections::HashMap,
    fmt::Write as _,
    slice,
    sync::{Arc, LazyLock, RwLock},
};

use command_macros::SlashCommand;
use eyre::Result;
use osu_db::{Mode, Replay};
use rosu_v2::prelude::{GameMode, Grade};
use twilight_interactions::command::{CommandModel, CommandOption, CreateCommand, CreateOption};
use twilight_model::{
    channel::{
        Attachment, Message,
        message::{Component, component::ButtonStyle},
    },
    http::attachment::Attachment as HttpAttachment,
    id::{
        Id,
        marker::{ChannelMarker, GuildMarker, MessageMarker, UserMarker},
    },
};

use crate::{
    commands::danser::render_score::{
        EmbedRenderOutcome, ParsedScoreUrl, check_render_access, check_user_queue_limit,
        enqueue_replay_in_channel, parse_osu_score_ref, render_score_from_message,
        sanitize_filename,
    },
    core::{
        BotConfig, Context,
        analyzer::{
            CachedAnalysis, analyze_osr_bytes, analyze_score_ref, fail::FailKind,
            get_cached_session, public_analyzer_base_url, render_png::format_timestamp_ms,
        },
        commands::checks::check_authority_with_perms,
        events::interaction::spawn_interaction_component_expiry,
        replay_queue::{RenderOptions, ReplayData, ReplaySlim, is_lazer_replay},
    },
    database::BlacklistHit,
    util::{
        Authored, ChannelExt, ComponentExt, InteractionCommandExt,
        builder::{EmbedBuilder, MessageBuilder, action_row, button, button_disabled, link_button},
        interaction::{InteractionCommand, InteractionComponent},
    },
};

const MAX_OSR_BYTES: u64 = 10 * 1024 * 1024;
const PENDING_PROMPT_TTL_SECS: i64 = 10 * 60;
const MAX_PENDING_PROMPTS: usize = 64;
const MAX_PENDING_PROMPT_TOTAL_BYTES: usize = 48 * 1024 * 1024;
const MAX_PENDING_PROMPTS_PER_USER: usize = 2;
const MISSES_PER_PAGE: usize = 15;

struct PendingOsrPrompt {
    owner_id: Id<UserMarker>,
    channel_id: Id<ChannelMarker>,
    guild_id: Option<Id<GuildMarker>>,
    filename: String,
    osr_bytes: Vec<u8>,
    created_at: i64,
}

static PENDING_PROMPTS: LazyLock<RwLock<HashMap<String, Arc<PendingOsrPrompt>>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

fn generate_prompt_id() -> String {
    if let Ok(hex) = crate::core::web_auth::generate_random_hex_32() {
        return hex[..16].to_owned();
    }
    format!(
        "{:016x}",
        time::OffsetDateTime::now_utc().unix_timestamp_nanos() as u64
    )
}

fn store_pending_prompt(id: String, prompt: PendingOsrPrompt) {
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let mut guard = PENDING_PROMPTS.write().unwrap_or_else(|p| p.into_inner());
    guard.retain(|_, v| now.saturating_sub(v.created_at) <= PENDING_PROMPT_TTL_SECS);
    // Keep at most MAX_PENDING_PROMPTS_PER_USER per uploader
    let owner = prompt.owner_id;
    while guard.values().filter(|v| v.owner_id == owner).count() >= MAX_PENDING_PROMPTS_PER_USER {
        if let Some(old_k) = guard
            .iter()
            .filter(|(_, v)| v.owner_id == owner)
            .min_by_key(|(_, v)| v.created_at)
            .map(|(k, _)| k.clone())
        {
            guard.remove(&old_k);
        } else {
            break;
        }
    }
    let incoming_len = prompt.osr_bytes.len();
    while guard.len() >= MAX_PENDING_PROMPTS
        || guard
            .values()
            .map(|v| v.osr_bytes.len())
            .sum::<usize>()
            .saturating_add(incoming_len)
            > MAX_PENDING_PROMPT_TOTAL_BYTES
    {
        if let Some(old_k) = guard
            .iter()
            .min_by_key(|(_, v)| v.created_at)
            .map(|(k, _)| k.clone())
        {
            guard.remove(&old_k);
        } else {
            break;
        }
    }
    guard.insert(id, Arc::new(prompt));
}

fn get_pending_prompt(id: &str) -> Option<Arc<PendingOsrPrompt>> {
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let guard = PENDING_PROMPTS.read().unwrap_or_else(|p| p.into_inner());
    let entry = guard.get(id)?;
    if now.saturating_sub(entry.created_at) > PENDING_PROMPT_TTL_SECS {
        return None;
    }
    Some(Arc::clone(entry))
}

fn take_pending_prompt(
    id: &str,
    clicker: Id<UserMarker>,
    is_admin: bool,
) -> std::result::Result<Arc<PendingOsrPrompt>, &'static str> {
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let mut guard = PENDING_PROMPTS.write().unwrap_or_else(|p| p.into_inner());
    let Some(entry) = guard.get(id) else {
        return Err("expired");
    };
    if now.saturating_sub(entry.created_at) > PENDING_PROMPT_TTL_SECS {
        guard.remove(id);
        return Err("expired");
    }
    if clicker != entry.owner_id && !is_admin {
        return Err("forbidden");
    }
    guard.remove(id).ok_or("expired")
}

fn remove_pending_prompt(id: &str) {
    let mut guard = PENDING_PROMPTS.write().unwrap_or_else(|p| p.into_inner());
    guard.remove(id);
}

#[derive(CreateOption, CommandOption, Copy, Clone)]
pub enum MissScoreKind {
    #[option(name = "Recent plays", value = "recent")]
    Recent,
    #[option(name = "Best plays (Top)", value = "best")]
    Best,
}

#[derive(CreateCommand, CommandModel, SlashCommand)]
#[command(name = "miss")]
/// Analyze misses & sliderbreaks in an osu! replay (.osr, score URL, or player play)
pub struct Miss {
    #[command(rename = "replay")]
    /// Upload a .osr replay file
    attachment: Option<Attachment>,
    /// Paste an osu! score URL (https://osu.ppy.sh/scores/...) or score ID
    score_url: Option<String>,
    /// Look up a player's recent or top play (defaults to your /link account)
    user: Option<String>,
    /// Choose Recent or Best plays when looking up a player
    score_type: Option<MissScoreKind>,
    #[command(min_value = 1, max_value = 50)]
    /// Play index (1 = most recent / #1 top play)
    index: Option<i64>,
}

pub async fn slash_miss(ctx: Arc<Context>, mut command: InteractionCommand) -> Result<()> {
    let args = Miss::from_interaction(command.input_data())?;
    let user_id = command.user_id()?;

    if let Err(err_msg) = check_analyze_blacklist(&ctx, user_id, command.guild_id).await {
        command.error(&ctx, err_msg).await?;
        return Ok(());
    }

    let analysis_res = if let Some(att) = args.attachment.as_ref() {
        match download_osr_attachment(&ctx, att).await {
            Ok(bytes) => analyze_osr_bytes(&ctx, bytes, att.filename.clone()).await,
            Err(e) => Err(e),
        }
    } else if let Some(url_str) = args
        .score_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        match parse_osu_score_ref(url_str) {
            Some(sr) => analyze_score_ref(&ctx, sr).await,
            None => Err("Could not parse osu! score URL or ID.".to_owned()),
        }
    } else {
        let kind = args.score_type.unwrap_or(MissScoreKind::Recent);
        let idx = args.index.unwrap_or(1).clamp(1, 50) as usize;
        resolve_and_analyze_player_score(&ctx, user_id, args.user.as_deref(), kind, idx).await
    };

    match analysis_res {
        Ok(analysis) => {
            send_miss_view_interaction(&ctx, &command.token, &analysis, 0, true).await?;
            spawn_interaction_component_expiry(Arc::clone(&ctx), command.token);
        }
        Err(err_msg) => {
            let _ = command.error(&ctx, err_msg).await;
        }
    }

    Ok(())
}

/// Prefix `!miss` / `!ma` handler.
pub async fn handle_prefix_miss(ctx: Arc<Context>, msg: &Message, args_str: &str) {
    if let Err(err_msg) = check_analyze_blacklist(&ctx, msg.author.id, msg.guild_id).await {
        let _ = msg.error(&ctx, err_msg).await;
        return;
    }

    let status_msg = msg
        .channel_id
        .create_message(
            &ctx,
            &MessageBuilder::new()
                .embed("🔍 Analyzing replay misses…")
                .reply(msg.id),
        )
        .await
        .ok();

    let analysis_res = resolve_prefix_miss_source(&ctx, msg, args_str).await;

    match analysis_res {
        Ok(analysis) => {
            if let Some(ref sent) = status_msg {
                if let Err(err) =
                    update_miss_view_channel_msg(&ctx, sent.channel_id, sent.id, &analysis, 0, true)
                        .await
                {
                    tracing::warn!(?err, "failed updating prefix miss message");
                }
            } else if let Err(err) =
                send_miss_view_channel(&ctx, msg.channel_id, Some(msg.id), &analysis, 0, true).await
            {
                tracing::warn!(?err, "failed sending prefix miss message");
            }
        }
        Err(err_msg) => {
            if let Some(ref sent) = status_msg {
                let _ = ctx
                    .http
                    .update_message(sent.channel_id, sent.id)
                    .embeds(Some(slice::from_ref(
                        &EmbedBuilder::new().description(err_msg).build(),
                    )))
                    .await;
            } else {
                let _ = msg.error(&ctx, err_msg).await;
            }
        }
    }
}

/// Passive listener: when someone uploads/pastes a `.osr` file in any readable channel
/// (without an explicit command), ask whether to run Miss Analyzer or Render Replay.
/// Returns `true` if a `.osr` attachment was handled.
pub async fn maybe_handle_passive_osr_upload(ctx: Arc<Context>, msg: &Message) -> bool {
    let Some(att) = msg
        .attachments
        .iter()
        .find(|a| is_osr_filename(&a.filename))
    else {
        return false;
    };

    let required_perms = ctx.cache.required_send_permissions(msg.channel_id);
    if !crate::commands::utility::bot_has_channel_perms(
        &ctx,
        msg.channel_id,
        ctx.bot_user_id(),
        required_perms,
    ) {
        return false;
    }

    if check_analyze_blacklist(&ctx, msg.author.id, msg.guild_id)
        .await
        .is_err()
    {
        return false;
    }

    let Ok(bytes) = download_osr_attachment(&ctx, att).await else {
        return false;
    };
    let Ok(replay) = Replay::from_bytes(&bytes) else {
        return false;
    };
    if replay.mode != Mode::Standard {
        return false;
    }

    let slim = ReplaySlim::from_replay_and_bytes(replay, &bytes);
    let mods_formatted = slim.format_mods();
    let mods_str = if mods_formatted == "NM" {
        mods_formatted
    } else {
        format!("+{mods_formatted}")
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

    let map_title = if let Some(ref hash) = slim.beatmap_hash {
        crate::osu_call!(&ctx, |osu| osu.beatmap().checksum(hash))
            .ok()
            .map(|m| {
                if let Some(ms) = m.mapset {
                    format!("{} - {} [{}]", ms.artist, ms.title, m.version)
                } else {
                    m.version
                }
            })
    } else {
        None
    }
    .unwrap_or_else(|| att.filename.clone());

    let prompt_id = generate_prompt_id();
    store_pending_prompt(
        prompt_id.clone(),
        PendingOsrPrompt {
            owner_id: msg.author.id,
            channel_id: msg.channel_id,
            guild_id: msg.guild_id,
            filename: att.filename.clone(),
            osr_bytes: bytes,
            created_at: time::OffsetDateTime::now_utc().unix_timestamp(),
        },
    );

    let player = slim.player_name.as_deref().unwrap_or("Unknown");
    let desc = format!(
        "**{map_title}**\n\
         `{player}` · `{mods_str}` · **{grade_str}** · `{:.2}%` · `{}/{}/{}/{}`\n\n\
         Would you like to **analyze misses** or **render** this replay?",
        slim.accuracy(),
        slim.count_300,
        slim.count_100,
        slim.count_50,
        slim.count_miss,
    );
    let embed = EmbedBuilder::new()
        .title("Replay Detected")
        .description(desc)
        .build();

    let row = action_row(vec![
        button(
            format!("anl_miss:{prompt_id}"),
            "🎯 Miss Analyzer",
            ButtonStyle::Primary,
        ),
        button(
            format!("anl_render:{prompt_id}"),
            "🎬 Render Replay",
            ButtonStyle::Success,
        ),
        button(
            format!("anl_dismiss:{prompt_id}:{}", msg.author.id.get()),
            "Dismiss",
            ButtonStyle::Secondary,
        ),
    ]);

    let builder = MessageBuilder::new()
        .embed(embed)
        .components(vec![row])
        .reply(msg.id);

    let sent = match msg.channel_id.create_message(&ctx, &builder).await {
        Ok(m) => m,
        Err(err) => {
            remove_pending_prompt(&prompt_id);
            tracing::warn!(?err, "failed sending passive .osr prompt");
            return false;
        }
    };

    let ctx_exp = Arc::clone(&ctx);
    let prompt_id_exp = prompt_id;
    let sent_channel = sent.channel_id;
    let sent_id = sent.id;
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(
            PENDING_PROMPT_TTL_SECS as u64,
        ))
        .await;
        if remove_pending_prompt_if_present(&prompt_id_exp) {
            let _ = ctx_exp
                .http
                .update_message(sent_channel, sent_id)
                .components(Some(&[]))
                .await;
        }
    });
    true
}

fn remove_pending_prompt_if_present(id: &str) -> bool {
    let mut guard = PENDING_PROMPTS.write().unwrap_or_else(|p| p.into_inner());
    guard.remove(id).is_some()
}

/// Handle `anl_miss:<prompt_id>`, `anl_render:<prompt_id>`, `anl_dismiss:<prompt_id>`.
pub async fn handle_prompt_button(
    ctx: Arc<Context>,
    component: InteractionComponent,
) -> Result<()> {
    let cid = component.data.custom_id.as_str();
    let clicker = component.user_id()?;

    if let Some(rest) = cid.strip_prefix("anl_dismiss:") {
        let (prompt_id, encoded_owner) = match rest.split_once(':') {
            Some((id, owner_str)) => (id, owner_str.parse::<u64>().ok().and_then(Id::new_checked)),
            None => (rest, None),
        };
        let member_perms = component.member.as_ref().and_then(|m| m.permissions);
        let is_admin = check_authority_with_perms(
            &ctx,
            clicker,
            component.message.channel_id,
            component.guild_id,
            member_perms,
        )
        .is_none();
        let owner_id = get_pending_prompt(prompt_id)
            .map(|p| p.owner_id)
            .or(encoded_owner);
        if !is_admin && owner_id != Some(clicker) {
            component
                .ephemeral_text(
                    &ctx,
                    "Only the user who uploaded this replay can dismiss it.",
                )
                .await?;
            return Ok(());
        }
        remove_pending_prompt(prompt_id);
        let _ = component.defer(&ctx).await;
        let _ = ctx
            .http
            .delete_message(component.message.channel_id, component.message.id)
            .await;
        return Ok(());
    }

    if let Some(prompt_id) = cid.strip_prefix("anl_miss:") {
        let member_perms = component.member.as_ref().and_then(|m| m.permissions);
        let is_admin = check_authority_with_perms(
            &ctx,
            clicker,
            component.message.channel_id,
            component.guild_id,
            member_perms,
        )
        .is_none();
        let Some(peeked) = get_pending_prompt(prompt_id) else {
            component
                .ephemeral_text(
                    &ctx,
                    "This replay prompt has expired. Please re-upload the `.osr` file.",
                )
                .await?;
            return Ok(());
        };
        if clicker != peeked.owner_id && !is_admin {
            component
                .ephemeral_text(
                    &ctx,
                    "Only the user who uploaded this replay can trigger this.",
                )
                .await?;
            return Ok(());
        }
        if let Err(err_msg) = check_analyze_blacklist(&ctx, clicker, component.guild_id).await {
            component.ephemeral_text(&ctx, err_msg).await?;
            return Ok(());
        }
        let prompt = match take_pending_prompt(prompt_id, clicker, is_admin) {
            Ok(p) => p,
            Err("forbidden") => {
                component
                    .ephemeral_text(
                        &ctx,
                        "Only the user who uploaded this replay can trigger this.",
                    )
                    .await?;
                return Ok(());
            }
            Err(_) => {
                component
                    .ephemeral_text(
                        &ctx,
                        "This replay prompt has expired. Please re-upload the `.osr` file.",
                    )
                    .await?;
                return Ok(());
            }
        };

        component.defer(&ctx).await?;
        let loading_embed = EmbedBuilder::new()
            .description("🔍 Downloading beatmap & analyzing misses…")
            .build();
        let _ = ctx
            .interaction()
            .update_response(&component.token)
            .embeds(Some(slice::from_ref(&loading_embed)))
            .components(Some(&[]))
            .await;

        match analyze_osr_bytes(&ctx, prompt.osr_bytes.clone(), prompt.filename.clone()).await {
            Ok(analysis) => {
                send_miss_view_interaction(&ctx, &component.token, &analysis, 0, true).await?;
            }
            Err(err_msg) => {
                let err_embed = EmbedBuilder::new().description(err_msg).build();
                let _ = ctx
                    .interaction()
                    .update_response(&component.token)
                    .embeds(Some(slice::from_ref(&err_embed)))
                    .components(Some(&[]))
                    .await;
            }
        }
        return Ok(());
    }

    if let Some(prompt_id) = cid.strip_prefix("anl_render:") {
        let member_perms = component.member.as_ref().and_then(|m| m.permissions);
        let is_admin = check_authority_with_perms(
            &ctx,
            clicker,
            component.message.channel_id,
            component.guild_id,
            member_perms,
        )
        .is_none();
        let Some(peeked) = get_pending_prompt(prompt_id) else {
            component
                .ephemeral_text(
                    &ctx,
                    "This replay prompt has expired. Please re-upload the `.osr` file.",
                )
                .await?;
            return Ok(());
        };
        if clicker != peeked.owner_id && !is_admin {
            component
                .ephemeral_text(
                    &ctx,
                    "Only the user who uploaded this replay can trigger this.",
                )
                .await?;
            return Ok(());
        }
        if let Err(err_msg) = check_render_access(&ctx, clicker, peeked.guild_id).await {
            component.ephemeral_text(&ctx, err_msg).await?;
            return Ok(());
        }
        if let Err(err_msg) = check_user_queue_limit(&ctx, clicker).await {
            component.ephemeral_text(&ctx, err_msg).await?;
            return Ok(());
        }
        let prompt = match take_pending_prompt(prompt_id, clicker, is_admin) {
            Ok(p) => p,
            Err("forbidden") => {
                component
                    .ephemeral_text(
                        &ctx,
                        "Only the user who uploaded this replay can trigger this.",
                    )
                    .await?;
                return Ok(());
            }
            Err(_) => {
                component
                    .ephemeral_text(
                        &ctx,
                        "This replay prompt has expired. Please re-upload the `.osr` file.",
                    )
                    .await?;
                return Ok(());
            }
        };

        let replay = match Replay::from_bytes(&prompt.osr_bytes) {
            Ok(r) => r,
            Err(_) => {
                component
                    .ephemeral_text(&ctx, "Failed to parse `.osr` replay.")
                    .await?;
                return Ok(());
            }
        };

        let mut replay_file = BotConfig::get().paths.downloads();
        let safe_name = sanitize_filename(&prompt.filename);
        let raw_stem = safe_name
            .rsplit_once('.')
            .map(|(s, _)| s)
            .unwrap_or(&safe_name);
        let clamped_stem = crate::core::replay_queue::process::clamp_utf8_bytes(raw_stem, 72);
        let stem = if clamped_stem.is_empty() {
            "replay"
        } else {
            clamped_stem
        };
        replay_file.push(format!("{}_{stem}.osr", component.id));

        if let Err(err) = tokio::fs::write(&replay_file, &prompt.osr_bytes).await {
            tracing::error!(?err, ?replay_file, "failed saving prompt .osr for render");
            component
                .ephemeral_text(&ctx, "Failed to store replay file for rendering.")
                .await?;
            return Ok(());
        }

        let is_lazer = is_lazer_replay(replay.version);
        let data = ReplayData::from_options(
            prompt.channel_id,
            replay_file,
            ReplaySlim::from_replay_and_bytes(replay, &prompt.osr_bytes),
            clicker,
            is_lazer,
            RenderOptions::default(),
        );

        let queued =
            enqueue_replay_in_channel(Arc::clone(&ctx), prompt.channel_id, data, None).await;
        if queued {
            let queued_embed = EmbedBuilder::new()
                .description(format!(
                    "🎬 Render requested by <@{clicker}> — added to queue!"
                ))
                .build();
            let _ = component
                .callback(
                    &ctx,
                    MessageBuilder::new().embed(queued_embed).components(vec![]),
                )
                .await;
        } else {
            let _ = component
                .ephemeral_text(&ctx, "Could not add render to queue (queue limit reached).")
                .await;
        }
    }

    Ok(())
}

/// Handle interactive miss selector buttons:
/// - `anl_m:<session_id>:<miss_idx>:<dark_flag>`
/// - `anl_p:<session_id>:<page>:<dark_flag>`
/// - `anl_t:<session_id>:<miss_idx>:<dark_flag>` (toggle Dark/Light PNG)
pub async fn handle_miss_nav_button(
    ctx: Arc<Context>,
    component: InteractionComponent,
) -> Result<()> {
    let clicker = component.user_id()?;
    if let Err(err_msg) = check_analyze_blacklist(&ctx, clicker, component.guild_id).await {
        component.ephemeral_text(&ctx, err_msg).await?;
        return Ok(());
    }
    let cid = component.data.custom_id.as_str();
    let parts: Vec<&str> = cid.split(':').collect();
    if parts.len() < 4 {
        let _ = component
            .ephemeral_text(&ctx, "Invalid Miss Analyzer button.")
            .await;
        return Ok(());
    }
    let kind = parts[0];
    let session_id = parts[1];
    let num: usize = parts[2].parse().unwrap_or(0);
    let dark_mode = parts[3] != "0";

    let Some(analysis) = get_cached_session(session_id) else {
        component
            .ephemeral_text(
                &ctx,
                "This Miss Analyzer session has expired. Re-upload the `.osr` or run `/miss` again.",
            )
            .await?;
        return Ok(());
    };

    let target_idx = match kind {
        "anl_p" => num.saturating_mul(MISSES_PER_PAGE),
        "anl_m" | "anl_t" => num,
        _ => {
            let _ = component
                .ephemeral_text(&ctx, "Unknown Miss Analyzer action.")
                .await;
            return Ok(());
        }
    };
    let clamped_idx = target_idx.min(analysis.payload.misses.len().saturating_sub(1));

    component.defer(&ctx).await?;
    send_miss_view_interaction(&ctx, &component.token, &analysis, clamped_idx, dark_mode).await?;
    Ok(())
}

async fn check_analyze_blacklist(
    ctx: &Context,
    user_id: Id<UserMarker>,
    guild_id: Option<Id<GuildMarker>>,
) -> std::result::Result<(), String> {
    match ctx.psql().check_blacklisted(user_id, guild_id).await {
        Ok(Some(BlacklistHit::User(reason))) => {
            let mut msg = "You are blacklisted from using bot commands.".to_owned();
            if let Some(r) = reason {
                let _ = write!(msg, " Reason: {r}");
            }
            Err(msg)
        }
        Ok(Some(BlacklistHit::Server(reason))) => {
            let mut msg = "This server has been blacklisted.".to_owned();
            if let Some(r) = reason {
                let _ = write!(msg, " {r}");
            }
            Err(msg)
        }
        Ok(None) => Ok(()),
        Err(err) => {
            tracing::warn!(?err, "failed to check blacklist in miss analyzer");
            Err("Failed to check user/server status, try again later.".to_owned())
        }
    }
}

fn is_osr_filename(name: &str) -> bool {
    matches!(
        name.rsplit_once('.').map(|(_, ext)| ext),
        Some(ext) if ext.eq_ignore_ascii_case("osr")
    )
}

async fn download_osr_attachment(
    ctx: &Context,
    att: &Attachment,
) -> std::result::Result<Vec<u8>, String> {
    if !is_osr_filename(&att.filename) {
        return Err("The attachment must be a `.osr` file.".to_owned());
    }
    if att.size > MAX_OSR_BYTES {
        return Err("The `.osr` file is too large (max 10 MB).".to_owned());
    }
    ctx.client()
        .get_discord_attachment_limited(att, MAX_OSR_BYTES as usize)
        .await
        .map(|b| b.to_vec())
        .map_err(|_| "Failed to download the `.osr` attachment.".to_owned())
}

async fn resolve_and_analyze_player_score(
    ctx: &Context,
    discord_user: Id<UserMarker>,
    user_arg: Option<&str>,
    kind: MissScoreKind,
    index_1based: usize,
) -> std::result::Result<Arc<CachedAnalysis>, String> {
    let osu_user_id: u32 = if let Some(raw_user) = user_arg.map(str::trim).filter(|s| !s.is_empty())
    {
        if let Ok(uid) = raw_user.parse::<u32>() {
            uid
        } else {
            let u = crate::osu_call!(ctx, |osu| osu.user(raw_user).mode(GameMode::Osu)).map_err(
                |_| {
                    let preview = crate::util::str::truncate_with_ellipsis(raw_user, 64, "...");
                    format!("Could not find osu! user `{preview}`.")
                },
            )?;
            u.user_id
        }
    } else if let Ok(Some(link)) = ctx.psql().get_linked_osu_user(discord_user).await {
        link.0
    } else {
        return Err(
            "Provide a `.osr` replay, a `score_url`, a `user`, or link your osu! account first with `/link`."
                .to_owned(),
        );
    };

    let scores = match kind {
        MissScoreKind::Recent => crate::osu_call!(ctx, |osu| {
            osu.user_scores(osu_user_id)
                .recent()
                .mode(GameMode::Osu)
                .include_fails(true)
                .limit(50)
        }),
        MissScoreKind::Best => crate::osu_call!(ctx, |osu| {
            osu.user_scores(osu_user_id)
                .best()
                .mode(GameMode::Osu)
                .limit(50)
        }),
    }
    .map_err(|_| "Failed to fetch scores from the osu! API.".to_owned())?;

    let Some(score) = scores.get(index_1based.saturating_sub(1)) else {
        return Err(format!(
            "No osu!standard play found at index #{index_1based}."
        ));
    };

    analyze_score_ref(ctx, ParsedScoreUrl::Id(score.id)).await
}

async fn resolve_prefix_miss_source(
    ctx: &Arc<Context>,
    msg: &Message,
    args_str: &str,
) -> std::result::Result<Arc<CachedAnalysis>, String> {
    // 1. Direct .osr attachment
    if let Some(att) = msg
        .attachments
        .iter()
        .find(|a| is_osr_filename(&a.filename))
    {
        let bytes = download_osr_attachment(ctx, att).await?;
        return analyze_osr_bytes(ctx, bytes, att.filename.clone()).await;
    }

    // 2. Score URL / ID argument
    let first_tok = args_str.split_whitespace().next().unwrap_or("");
    if let Some(sr) = parse_osu_score_ref(first_tok) {
        return analyze_score_ref(ctx, sr).await;
    }

    // 3. Replied message (either .osr attachment or Bathbot/Owobot score embed)
    if let Some(replied) = msg.referenced_message.as_deref() {
        if let Some(att) = replied
            .attachments
            .iter()
            .find(|a| is_osr_filename(&a.filename))
        {
            let bytes = download_osr_attachment(ctx, att).await?;
            return analyze_osr_bytes(ctx, bytes, att.filename.clone()).await;
        }
        match render_score_from_message(
            Arc::clone(ctx),
            replied,
            msg.channel_id,
            msg.author.id,
            RenderOptions::default(),
        )
        .await
        {
            Ok(EmbedRenderOutcome::Enqueued { data, .. }) => {
                let read_res = tokio::fs::read(&data.path).await;
                let _ = tokio::fs::remove_file(&data.path).await;
                let bytes = read_res.map_err(|_| "Failed reading downloaded replay.".to_owned())?;
                let fname = data
                    .path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("replay.osr")
                    .to_owned();
                return analyze_osr_bytes(ctx, bytes, fname).await;
            }
            Ok(EmbedRenderOutcome::ReplayUnavailable(reason)) => return Err(reason.to_owned()),
            Ok(EmbedRenderOutcome::NotScoreEmbed) | Err(_) => {}
        }
    }

    // 4. Optional player name (supports spaces) or linked account recent play
    let trimmed_args = args_str.trim();
    if !trimmed_args.is_empty() {
        return resolve_and_analyze_player_score(
            ctx,
            msg.author.id,
            Some(trimmed_args),
            MissScoreKind::Recent,
            1,
        )
        .await;
    }

    if let Ok(Some(_)) = ctx.psql().get_linked_osu_user(msg.author.id).await {
        return resolve_and_analyze_player_score(
            ctx,
            msg.author.id,
            None,
            MissScoreKind::Recent,
            1,
        )
        .await;
    }

    Err("Attach a `.osr` file, pass an osu! score URL or username, or reply to a score embed / `.osr` message.".to_owned())
}

type MissViewPayload = (
    twilight_model::channel::message::embed::Embed,
    Vec<Component>,
    Option<(String, Vec<u8>)>,
);

fn build_miss_embed_and_components(
    analysis: &CachedAnalysis,
    miss_idx: usize,
    dark_mode: bool,
) -> MissViewPayload {
    let p = &analysis.payload;
    let base_url = public_analyzer_base_url();
    let replay_url = format!("{base_url}/replay?id={}", analysis.id);
    let miss_url = format!("{base_url}/miss?id={}", analysis.id);
    let mods_display = if p.replay.mods == "NM" {
        "NM".to_owned()
    } else {
        format!("+{}", p.replay.mods)
    };

    let fail_tag = match (p.replay.fail_kind, p.replay.fail_display_time_ms) {
        (FailKind::NormalFail, Some(t)) => format!(" · Failed @ `{}`", format_timestamp_ms(t)),
        (FailKind::MultiplayerFail, Some(t)) => {
            format!(" · Multi Fail @ `{}` (continued)", format_timestamp_ms(t))
        }
        _ => String::new(),
    };

    if p.misses.is_empty() {
        let status_line = match (p.replay.fail_kind, p.replay.fail_display_time_ms) {
            (FailKind::NormalFail, Some(t)) => {
                format!(
                    "No misses recorded before fail at `{}`.",
                    format_timestamp_ms(t)
                )
            }
            _ => "✅ **No misses or sliderbreaks detected!**".to_owned(),
        };
        let desc = format!(
            "**{}**\n\
             `{}` · `{mods_display}` · **{}** · `{:.2}%` · `{}/{}/{}/0`{fail_tag}\n\n\
             {status_line}\n\
             UR: `{:.2}` (cvUR `{:.2}`) · Avg Offset: `{:+.1}ms` · Alt: `{:.1}%`",
            p.beatmap.full_title,
            p.replay.player,
            p.replay.grade,
            p.replay.accuracy,
            p.replay.count_300,
            p.replay.count_100,
            p.replay.count_50,
            p.stats.ur,
            p.stats.cv_ur,
            p.stats.avg_offset_ms,
            p.stats.alternation_pct,
        );
        let title = if p.replay.fail_kind == FailKind::NormalFail {
            "Miss Analyzer — Failed Replay"
        } else {
            "Miss Analyzer — Clean Play"
        };
        let embed = EmbedBuilder::new().title(title).description(desc).build();
        let row = action_row(vec![link_button("▶ Open Replay Analyzer", replay_url)]);
        return (embed, vec![row], None);
    }

    let total = p.misses.len();
    let idx = miss_idx.min(total - 1);
    let m = &p.misses[idx];
    let fname = format!("miss_{}_{}.png", idx + 1, if dark_mode { "d" } else { "l" });
    let png = analysis.render_miss_png_by_index(idx, dark_mode).ok();

    let kind_lbl = if m.is_sliderbreak {
        "Sliderbreak"
    } else {
        "Miss"
    };
    let click_info = match (m.closest_click_ms, m.closest_distance_off) {
        (Some(ms), Some(dist)) if dist > 0.05 => {
            format!("`{:+.0}ms` · `{:.1}px off`", ms, dist)
        }
        (Some(ms), _) => format!("`{:+.0}ms`", ms),
        (None, Some(dist)) if dist > 0.05 => format!("`{:.1}px off`", dist),
        _ => "`—`".to_owned(),
    };

    let desc = format!(
        "**{}**\n\
         `{}` · `{mods_display}` · **{}** (`{:.2}%`) · UR `{:.2}` (cvUR `{:.2}`){fail_tag}\n\
         **{kind_lbl} {} / {}** @ `{}` · Verdict: **{}** ({click_info})\n\
         *{}*",
        p.beatmap.full_title,
        p.replay.player,
        p.replay.grade,
        p.replay.accuracy,
        p.stats.ur,
        p.stats.cv_ur,
        idx + 1,
        total,
        format_timestamp_ms(m.display_time_ms),
        m.verdict.label(),
        m.detail,
    );

    let mut eb = EmbedBuilder::new()
        .title(format!(
            "Miss Analyzer · {} miss{}, {} SB",
            p.stats.count_miss,
            if p.stats.count_miss == 1 { "" } else { "es" },
            p.stats.count_sliderbreak
        ))
        .description(desc);
    if png.is_some() {
        eb = eb.image(format!("attachment://{fname}"));
    }

    let mut rows: Vec<Component> = Vec::new();
    let dark_bit = u8::from(dark_mode);
    let page = idx / MISSES_PER_PAGE;
    let total_pages = total.div_ceil(MISSES_PER_PAGE);
    let page_start = page * MISSES_PER_PAGE;
    let page_end = (page_start + MISSES_PER_PAGE).min(total);

    if total > 1 {
        let mut current_row = Vec::with_capacity(5);
        for (i, miss) in p.misses[page_start..page_end]
            .iter()
            .enumerate()
            .map(|(off, m)| (page_start + off, m))
        {
            let is_cur = i == idx;
            let lbl = if miss.is_sliderbreak {
                format!("{} SB", i + 1)
            } else {
                format!("{}", i + 1)
            };
            let style = if is_cur {
                ButtonStyle::Primary
            } else {
                ButtonStyle::Secondary
            };
            current_row.push(button_disabled(
                format!("anl_m:{}:{i}:{dark_bit}", analysis.id),
                lbl,
                style,
                is_cur,
            ));
            if current_row.len() == 5 {
                rows.push(action_row(std::mem::take(&mut current_row)));
            }
        }
        if !current_row.is_empty() {
            rows.push(action_row(current_row));
        }
    }

    // Bottom navigation & web deep-link row
    let mut ctrl_row: Vec<Component> = Vec::new();
    if total_pages > 1 {
        ctrl_row.push(button_disabled(
            format!(
                "anl_p:{}:{}:{dark_bit}",
                analysis.id,
                page.saturating_sub(1)
            ),
            "◀ Prev",
            ButtonStyle::Secondary,
            page == 0,
        ));
        ctrl_row.push(button_disabled(
            format!(
                "anl_p:{}:{}:{dark_bit}",
                analysis.id,
                (page + 1).min(total_pages - 1)
            ),
            "Next ▶",
            ButtonStyle::Secondary,
            page + 1 >= total_pages,
        ));
    }
    ctrl_row.push(button(
        format!("anl_t:{}:{idx}:{}", analysis.id, u8::from(!dark_mode)),
        if dark_mode { "☀ Light" } else { "☾ Dark" },
        ButtonStyle::Secondary,
    ));
    ctrl_row.push(link_button(format!("🎯 All {total} on Web"), miss_url));
    ctrl_row.push(link_button("▶ Replay Player", replay_url));
    rows.push(action_row(ctrl_row));

    (eb.build(), rows, png.map(|b| (fname, b)))
}

async fn send_miss_view_interaction(
    ctx: &Context,
    token: &str,
    analysis: &CachedAnalysis,
    miss_idx: usize,
    dark_mode: bool,
) -> Result<()> {
    let (embed, rows, png_opt) = build_miss_embed_and_components(analysis, miss_idx, dark_mode);
    let client = ctx.interaction();
    let mut req = client
        .update_response(token)
        .embeds(Some(slice::from_ref(&embed)))
        .components(Some(&rows))
        .keep_attachment_ids(&[]);

    let attachments: Vec<HttpAttachment> = png_opt
        .into_iter()
        .map(|(name, bytes)| HttpAttachment::from_bytes(name, bytes, 1))
        .collect();
    if !attachments.is_empty() {
        req = req.attachments(&attachments);
    }
    req.await?;
    Ok(())
}

async fn send_miss_view_channel(
    ctx: &Context,
    channel_id: Id<ChannelMarker>,
    reply_to: Option<Id<MessageMarker>>,
    analysis: &CachedAnalysis,
    miss_idx: usize,
    dark_mode: bool,
) -> Result<()> {
    let (embed, rows, png_opt) = build_miss_embed_and_components(analysis, miss_idx, dark_mode);
    let mut builder = MessageBuilder::new().embed(embed).components(rows);
    if let Some((name, bytes)) = png_opt {
        builder = builder.attachment(name, bytes);
    }
    if let Some(mid) = reply_to {
        builder = builder.reply(mid);
    }
    channel_id.create_message(ctx, &builder).await?;
    Ok(())
}

async fn update_miss_view_channel_msg(
    ctx: &Context,
    channel_id: Id<ChannelMarker>,
    message_id: Id<MessageMarker>,
    analysis: &CachedAnalysis,
    miss_idx: usize,
    dark_mode: bool,
) -> Result<()> {
    let (embed, rows, png_opt) = build_miss_embed_and_components(analysis, miss_idx, dark_mode);
    let mut req = ctx
        .http
        .update_message(channel_id, message_id)
        .embeds(Some(slice::from_ref(&embed)))
        .components(Some(&rows))
        .keep_attachment_ids(&[]);
    let attachments: Vec<HttpAttachment> = png_opt
        .into_iter()
        .map(|(name, bytes)| HttpAttachment::from_bytes(name, bytes, 1))
        .collect();
    if !attachments.is_empty() {
        req = req.attachments(&attachments);
    }
    req.await?;
    Ok(())
}
