use std::{
    borrow::Cow,
    fmt::{Display, Formatter, Result as FmtResult, Write},
    sync::Arc,
};

use command_macros::SlashCommand;
use eyre::Result;
use std::time::Duration;
use time::OffsetDateTime;
use twilight_interactions::command::{CommandModel, CreateCommand};
use twilight_model::channel::message::{
    Message,
    embed::{Embed, EmbedField},
};
use twilight_model::id::{
    Id,
    marker::{ChannelMarker, MessageMarker},
};

use crate::{
    core::{Context, ReplayData, ReplayStatus},
    util::{
        Authored,
        InteractionCommandExt, // re-export path, not util::interaction
        builder::{EmbedBuilder, MessageBuilder},
        interaction::InteractionCommand,
        str::truncate_chars,
    },
};

#[derive(CreateCommand, CommandModel, SlashCommand)]
#[command(name = "queue")]
#[flags(SKIP_DEFER)]
/// Displays the current replay queue
pub struct Queue;

fn entry_display_label(entry: &ReplayData, max_chars: usize) -> Cow<'_, str> {
    match entry.title.as_deref() {
        Some(t) => Cow::Borrowed(truncate_chars(t, max_chars)),
        None => {
            let name = entry.replay_name();
            let len = truncate_chars(&name, max_chars).len();
            let mut owned = name;
            owned.truncate(len);
            Cow::Owned(owned)
        }
    }
}

pub async fn build_queue_embed(ctx: &Context, viewer_channel: Id<ChannelMarker>) -> EmbedBuilder {
    build_queue_embed_with_scope(ctx, viewer_channel, None)
        .await
        .0
}

async fn build_queue_embed_with_scope(
    ctx: &Context,
    viewer_channel: Id<ChannelMarker>,
    explicit_guild: Option<twilight_model::id::Id<twilight_model::id::marker::GuildMarker>>,
) -> (EmbedBuilder, bool) {
    let viewer_guild = explicit_guild.or_else(|| {
        ctx.cache
            .channel(viewer_channel, |c| c.guild_id)
            .ok()
            .flatten()
    });
    let same_scope = |entry_channel: Id<ChannelMarker>| -> bool {
        if entry_channel == viewer_channel {
            return true;
        }
        let Some(vg) = viewer_guild else {
            return false;
        };
        ctx.cache
            .channel(entry_channel, |c| c.guild_id)
            .ok()
            .flatten()
            == Some(vg)
    };

    let queue_guard = ctx.replay_queue.queue.lock().await;
    let status = *ctx.replay_queue.status.lock().await;

    let mut embed = EmbedBuilder::new()
        .title("Current queue")
        .timestamp(OffsetDateTime::now_utc());

    let visible_count = queue_guard
        .iter()
        .filter(|entry| same_scope(entry.input_channel))
        .count();

    if queue_guard.is_empty() {
        return (embed.description("The queue is empty"), false);
    }
    if visible_count == 0 {
        return (
            embed.description("No replays queued for this server."),
            false,
        );
    }

    let mut iter = queue_guard.iter();
    if let Some(data) = iter.next() {
        let mut fields = Vec::with_capacity(2);
        if same_scope(data.input_channel) {
            let map = entry_display_label(data, 250);
            let value = format!(
                "**<@{user}>**\n`{map}`\n\
                Downloading: {downloading}\n\
                Rendering: {rendering}\n\
                Uploading: {uploading}",
                user = data.user,
                downloading = match status {
                    ReplayStatus::Waiting => ProcessStatus::Waiting,
                    ReplayStatus::Downloading => ProcessStatus::Running(None),
                    ReplayStatus::MapFound => ProcessStatus::MapFound,
                    _ => ProcessStatus::Done,
                },
                rendering = match status {
                    ReplayStatus::Waiting | ReplayStatus::Downloading | ReplayStatus::MapFound =>
                        ProcessStatus::Waiting,
                    ReplayStatus::Rendering(p) => ProcessStatus::Running(Some(p)),
                    _ => ProcessStatus::Done,
                },
                uploading = match status {
                    ReplayStatus::Uploading => ProcessStatus::Running(None),
                    _ => ProcessStatus::Waiting,
                },
            );
            fields.push(EmbedField {
                inline: false,
                name: "Progress".to_owned(),
                value,
            });
        } else {
            let msg = if data.web.is_some() {
                "A web render is currently processing."
            } else {
                "Another server's replay is currently processing."
            };
            fields.push(EmbedField {
                inline: false,
                name: "Progress".to_owned(),
                value: msg.to_owned(),
            });
        }

        let mut upcoming_val = String::with_capacity(128);
        const MAX_FIELD_LEN: usize = 980;
        let mut remaining = 0usize;

        for (entry, pos) in iter.zip(2usize..) {
            if !same_scope(entry.input_channel) {
                continue;
            }
            let title = entry_display_label(entry, 120);
            let line = format!("`#{pos}` <@{}>: {title}\n", entry.user);
            if upcoming_val.len() + line.len() > MAX_FIELD_LEN {
                remaining += 1;
            } else {
                upcoming_val.push_str(&line);
            }
        }
        if remaining > 0 {
            let _ = write!(upcoming_val, "...and {remaining} more");
        }
        if !upcoming_val.is_empty() {
            fields.push(EmbedField {
                inline: false,
                name: "Upcoming".to_owned(),
                value: upcoming_val,
            });
        }

        embed = embed.fields(fields);
    }

    (embed, true)
}

fn is_terminal_discord_error(err: &twilight_http::Error) -> bool {
    matches!(
        err.kind(),
        twilight_http::error::ErrorType::Response { status, .. }
            if matches!(status.get(), 403 | 404)
    )
}

struct UpdaterGuard {
    ctx: Arc<Context>,
    channel_id: Id<ChannelMarker>,
    armed: bool,
}

impl UpdaterGuard {
    fn new(ctx: Arc<Context>, channel_id: Id<ChannelMarker>) -> Self {
        Self {
            ctx,
            channel_id,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for UpdaterGuard {
    fn drop(&mut self) {
        if self.armed {
            self.ctx
                .replay_queue
                .finish_channel_updater(self.channel_id);
        }
    }
}

pub async fn send_queue_status(ctx: Arc<Context>, channel_id: Id<ChannelMarker>) -> Result<()> {
    if !ctx.replay_queue.try_start_channel_updater(channel_id) {
        return Ok(());
    }
    let mut guard = UpdaterGuard::new(Arc::clone(&ctx), channel_id);
    if ctx
        .replay_queue
        .finish_channel_updater_if_idle(channel_id)
        .await
    {
        guard.disarm();
        return Ok(());
    }

    let embed = build_queue_embed(&ctx, channel_id).await.build();

    let msg: Message = ctx
        .http
        .create_message(channel_id)
        .embeds(&[embed])
        .await?
        .model()
        .await?;

    let message_id = msg.id;
    spawn_channel_queue_updater(ctx, channel_id, message_id, guard);
    Ok(())
}

enum QueueUpdateOutcome {
    Ok,
    TransientErr,
    TerminalErr,
}

type QueueEmbedFingerprint = (Option<String>, Vec<(String, String)>);

fn queue_embed_fingerprint(embed: &Embed) -> QueueEmbedFingerprint {
    let fields = embed
        .fields
        .iter()
        .map(|f| (f.name.clone(), f.value.clone()))
        .collect();
    (embed.description.clone(), fields)
}

static SLASH_QUEUE_GENERATION: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<Id<ChannelMarker>, u64>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

async fn update_queue_embed_msg(
    ctx: &Context,
    channel_id: Id<ChannelMarker>,
    message_id: Id<MessageMarker>,
    embed: Embed,
) -> QueueUpdateOutcome {
    match ctx
        .http
        .update_message(channel_id, message_id)
        .embeds(Some(&[embed]))
        .await
    {
        Ok(_) => QueueUpdateOutcome::Ok,
        Err(err) if is_terminal_discord_error(&err) => QueueUpdateOutcome::TerminalErr,
        Err(_) => QueueUpdateOutcome::TransientErr,
    }
}

fn spawn_channel_queue_updater(
    ctx: Arc<Context>,
    channel_id: Id<ChannelMarker>,
    message_id: Id<MessageMarker>,
    mut guard: UpdaterGuard,
) {
    tokio::spawn(async move {
        const MIN_EDIT_INTERVAL: Duration = Duration::from_millis(1500);
        const MAX_CONSECUTIVE_ERRORS: u32 = 5;
        let notify = Arc::clone(&ctx.replay_queue.notify);
        let mut last_edit = tokio::time::Instant::now()
            .checked_sub(MIN_EDIT_INTERVAL)
            .unwrap_or_else(tokio::time::Instant::now);
        let mut last_fp: Option<QueueEmbedFingerprint> = None;
        let mut consecutive_errors = 0u32;

        loop {
            let _ = tokio::time::timeout(Duration::from_secs(3), notify.notified()).await;

            let min_wait = if consecutive_errors == 0 {
                MIN_EDIT_INTERVAL
            } else {
                Duration::from_millis(1500u64.saturating_mul(1u64 << consecutive_errors.min(4)))
            };
            let elapsed = last_edit.elapsed();
            if elapsed < min_wait {
                tokio::time::sleep(min_wait - elapsed).await;
            }

            if ctx
                .replay_queue
                .finish_channel_updater_if_idle(channel_id)
                .await
            {
                guard.disarm();
                let _ = ctx.http.delete_message(channel_id, message_id).await;
                break;
            }

            let embed = build_queue_embed(&ctx, channel_id).await.build();
            let fp = queue_embed_fingerprint(&embed);
            if last_fp.as_ref() == Some(&fp) {
                continue;
            }
            match update_queue_embed_msg(&ctx, channel_id, message_id, embed).await {
                QueueUpdateOutcome::Ok => {
                    consecutive_errors = 0;
                    last_fp = Some(fp);
                }
                QueueUpdateOutcome::TransientErr => {
                    consecutive_errors += 1;
                    if consecutive_errors >= MAX_CONSECUTIVE_ERRORS {
                        break;
                    }
                }
                QueueUpdateOutcome::TerminalErr => break,
            }
            last_edit = tokio::time::Instant::now();
        }
    });
}

fn spawn_slash_queue_updater(
    ctx: Arc<Context>,
    channel_id: Id<ChannelMarker>,
    guild_id: Option<twilight_model::id::Id<twilight_model::id::marker::GuildMarker>>,
    message_id: Id<MessageMarker>,
    initial_fp: QueueEmbedFingerprint,
) {
    let my_gen = {
        let mut map = SLASH_QUEUE_GENERATION
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let g = map.entry(channel_id).or_insert(0);
        *g = g.wrapping_add(1);
        *g
    };

    tokio::spawn(async move {
        const MIN_EDIT_INTERVAL: Duration = Duration::from_millis(1500);
        const MAX_WATCH_DURATION: Duration = Duration::from_secs(300);
        const MAX_CONSECUTIVE_ERRORS: u32 = 5;
        let notify = Arc::clone(&ctx.replay_queue.notify);
        let deadline = tokio::time::Instant::now() + MAX_WATCH_DURATION;
        let mut last_edit = tokio::time::Instant::now()
            .checked_sub(MIN_EDIT_INTERVAL)
            .unwrap_or_else(tokio::time::Instant::now);
        let mut last_fp = initial_fp;
        let mut consecutive_errors = 0u32;

        loop {
            let superseded = {
                let map = SLASH_QUEUE_GENERATION
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                map.get(&channel_id).copied() != Some(my_gen)
            };
            if superseded {
                break;
            }

            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            let wait = remaining.min(Duration::from_secs(3));
            let _ = tokio::time::timeout(wait, notify.notified()).await;

            let min_wait = if consecutive_errors == 0 {
                MIN_EDIT_INTERVAL
            } else {
                Duration::from_millis(1500u64.saturating_mul(1u64 << consecutive_errors.min(4)))
            };
            let elapsed = last_edit.elapsed();
            if elapsed < min_wait {
                let step = (min_wait - elapsed)
                    .min(deadline.saturating_duration_since(tokio::time::Instant::now()));
                if !step.is_zero() {
                    tokio::time::sleep(step).await;
                }
            }

            let (embed_builder, still_visible) =
                build_queue_embed_with_scope(&ctx, channel_id, guild_id).await;
            let embed = embed_builder.build();
            let fp = queue_embed_fingerprint(&embed);
            if last_fp == fp && still_visible {
                continue;
            }
            match update_queue_embed_msg(&ctx, channel_id, message_id, embed).await {
                QueueUpdateOutcome::Ok => {
                    consecutive_errors = 0;
                    last_fp = fp;
                    if !still_visible {
                        break;
                    }
                }
                QueueUpdateOutcome::TransientErr => {
                    consecutive_errors += 1;
                    if consecutive_errors >= MAX_CONSECUTIVE_ERRORS || !still_visible {
                        break;
                    }
                }
                QueueUpdateOutcome::TerminalErr => break,
            }
            last_edit = tokio::time::Instant::now();
        }

        let mut map = SLASH_QUEUE_GENERATION
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if map.get(&channel_id).copied() == Some(my_gen) {
            map.remove(&channel_id);
        }
    });
}

async fn slash_queue(ctx: Arc<Context>, command: InteractionCommand) -> Result<()> {
    let caller = command.user_id()?;
    if let Err(msg) =
        crate::commands::danser::render_score::check_render_access(&ctx, caller, command.guild_id)
            .await
    {
        command.error_callback(&ctx, msg, true).await?;
        return Ok(());
    }

    let (embed_builder, has_visible) =
        build_queue_embed_with_scope(&ctx, command.channel_id, command.guild_id).await;
    let built_embed = embed_builder.build();
    let initial_fp = queue_embed_fingerprint(&built_embed);
    let builder = MessageBuilder::new().embed(built_embed);
    command.callback(&ctx, builder, false).await?;

    if !has_visible {
        return Ok(());
    }

    let msg: Message = ctx
        .interaction()
        .response(&command.token)
        .await?
        .model()
        .await?;

    spawn_slash_queue_updater(ctx, msg.channel_id, command.guild_id, msg.id, initial_fp);

    Ok(())
}

enum ProcessStatus {
    Done,
    Running(Option<u8>),
    Waiting,
    MapFound,
}

impl Display for ProcessStatus {
    #[inline]
    // Fix 4: explicit lifetime on Formatter
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        match self {
            ProcessStatus::Done => write!(f, "✅"),
            ProcessStatus::Running(Some(progress)) => write!(f, "🏃 {progress}%"),
            ProcessStatus::Running(None) => write!(f, "🏃"),
            ProcessStatus::Waiting => write!(f, "🛜"),
            ProcessStatus::MapFound => write!(f, "⬇️"),
        }
    }
}
