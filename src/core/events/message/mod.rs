use std::{borrow::Cow, sync::Arc};

use twilight_model::channel::Message;

use crate::{core::Context, util::ChannelExt};

const DEFAULT_PREFIX: &str = "!";

pub async fn handle_message(ctx: Arc<Context>, msg: Message) {
    // Ignore bots
    if msg.author.bot {
        return;
    }

    // Resolve per-guild prefix (and AI channel/disabled state when the `ai` feature is enabled).
    #[cfg(feature = "ai")]
    let (prefix, ai_channel, ai_disabled) = {
        let thread_parent = ctx.cache.thread_parent_id(msg.channel_id);
        msg.guild_id
            .and_then(|gid| {
                ctx.guild_settings(gid, |s| {
                    let p = s
                        .prefix
                        .as_ref()
                        .map_or(Cow::Borrowed(DEFAULT_PREFIX), |p| Cow::Owned(p.clone()));
                    let disabled = s.no_ai_channels.contains(&msg.channel_id)
                        || thread_parent.is_some_and(|parent| s.no_ai_channels.contains(&parent));
                    (p, s.ai_channel, disabled)
                })
            })
            .unwrap_or((Cow::Borrowed(DEFAULT_PREFIX), None, false))
    };

    #[cfg(not(feature = "ai"))]
    let prefix = msg
        .guild_id
        .and_then(|gid| {
            ctx.guild_settings(gid, |s| {
                s.prefix
                    .as_ref()
                    .map_or(Cow::Borrowed(DEFAULT_PREFIX), |p| Cow::Owned(p.clone()))
            })
        })
        .unwrap_or(Cow::Borrowed(DEFAULT_PREFIX));

    #[cfg(feature = "ai")]
    let (bot_id, is_reply_to_bot, is_dm, is_ai_channel, ai_passive_eligible) = {
        let ai_active = ctx.ai_enabled() && !ai_disabled;
        let bot_id = ctx.bot_user_id();
        // Check if the message is a direct reply to a conversational AI message sent by the bot
        let is_reply_to_bot = ai_active
            && msg
                .referenced_message
                .as_deref()
                .map(|replied| {
                    replied.author.id == bot_id
                        && crate::commands::utility::is_conversational_ai_message(replied)
                })
                .unwrap_or(false);

        let is_dm = msg.guild_id.is_none();
        let is_ai_channel = ai_active && ai_channel == Some(msg.channel_id);
        let ai_passive_eligible = ai_active && (is_reply_to_bot || is_dm || is_ai_channel);
        (
            bot_id,
            is_reply_to_bot,
            is_dm,
            is_ai_channel,
            ai_passive_eligible,
        )
    };

    let trimmed_start = msg.content.trim_start();
    let content = match trimmed_start.strip_prefix(prefix.as_ref()) {
        Some(rest) => rest.trim_start(),
        None => {
            if let Some((typed_prefix, cmd_name)) =
                detect_other_prefix_command(trimmed_start, prefix.as_ref())
            {
                tracing::debug!(
                    user = %msg.author.name,
                    guild_id = msg.guild_id.map(|g| g.get()),
                    channel_id = msg.channel_id.get(),
                    typed_prefix,
                    expected_prefix = %prefix,
                    command = %cmd_name,
                    "Ignoring message using non-configured prefix"
                );
            }
            if crate::commands::danser::miss::maybe_handle_passive_osr_upload(
                Arc::clone(&ctx),
                &msg,
            )
            .await
            {
                return;
            }
            #[cfg(feature = "ai")]
            if ctx.ai_enabled() && !ai_disabled {
                let trimmed = msg.content.trim();
                if is_reply_to_bot
                    && (!trimmed.is_empty() || !msg.attachments.is_empty())
                    && !crate::commands::utility::is_non_ai_command_with_prefix(
                        trimmed,
                        Some(&prefix),
                    )
                {
                    crate::commands::utility::handle_prefix_ask(ctx, &msg, &msg.content, &prefix)
                        .await;
                    return;
                }
                if let Some(stripped) =
                    crate::commands::utility::strip_bot_mention(&msg.content, bot_id)
                {
                    if !crate::commands::utility::is_non_ai_command_with_prefix(
                        &stripped,
                        Some(&prefix),
                    ) {
                        crate::commands::utility::handle_prefix_ask(ctx, &msg, &stripped, &prefix)
                            .await;
                    }
                    return;
                }
                forward_passive_ai_if_eligible(ctx, &msg, &prefix, is_dm || is_ai_channel).await;
            }
            return;
        }
    };
    if content.is_empty() {
        #[cfg(feature = "ai")]
        forward_passive_ai_if_eligible(ctx, &msg, &prefix, ai_passive_eligible).await;
        return;
    }

    let (cmd_name, args_str) = split_command_and_args(content);

    if is_known_prefix_command(&cmd_name, ctx.ai_enabled()) {
        tracing::info!(
            user = %msg.author.name,
            guild_id = msg.guild_id.map(|g| g.get()),
            channel_id = msg.channel_id.get(),
            prefix = %prefix,
            command = %cmd_name,
            "Handling prefix command"
        );
    }

    match cmd_name.as_str() {
        // ── ask / ai ──────────────────────────────────────────────────────────
        #[cfg(feature = "ai")]
        "ask" | "ai" | "a" if ctx.ai_enabled() => {
            crate::commands::utility::handle_prefix_ask(ctx, &msg, args_str, &prefix).await;
        }

        // ── aicontext / context ───────────────────────────────────────────────
        #[cfg(feature = "ai")]
        "aicontext" | "context" | "aic" if ctx.ai_enabled() => {
            if let Err(reason) = crate::commands::utility::check_ai_access(
                &ctx,
                msg.author.id,
                msg.guild_id,
                msg.channel_id,
            )
            .await
            {
                send_prefix_error(&ctx, &msg, reason, "aicontext").await;
                return;
            }
            use crate::util::builder::MessageBuilder;
            let embed =
                crate::commands::utility::create_context_embed(&ctx, msg.guild_id, msg.channel_id)
                    .await;
            send_prefix_message(&ctx, &msg, &MessageBuilder::new().embed(embed), "aicontext").await;
        }

        // ── ping ──────────────────────────────────────────────────────────────
        "ping" => {
            use crate::util::MessageExt as _;
            use crate::util::builder::MessageBuilder;
            let start = std::time::Instant::now();
            let builder = MessageBuilder::new().content("Pong!");
            match msg.channel_id.create_message(&ctx, &builder).await {
                Ok(sent) => {
                    let elapsed = start.elapsed().as_millis();
                    let update = MessageBuilder::new().content(format!("🏓 Pong! ({elapsed}ms)"));
                    let _ = (sent.id, sent.channel_id).update(&ctx, &update).await;
                }
                Err(err) => tracing::error!(?err, "prefix ping failed"),
            }
        }

        // ── kys ───────────────────────────────────────────────────────────────
        "kys" => {
            use crate::util::builder::MessageBuilder;
            let builder = MessageBuilder::new().content("https://klipy.com/gifs/finnish-hospital");
            if let Err(err) = msg.channel_id.create_message(&ctx, &builder).await {
                tracing::error!(?err, "prefix kys failed");
            }
        }

        // ── render ────────────────────────────────────────────────────────────
        "render" => {
            use crate::commands::danser::render_score::{
                check_render_access, check_user_queue_limit, enqueue_replay_in_channel,
                parse_prefix_render_args, resolve_prefix_replay_input,
            };

            if let Err(err_msg) = check_render_access(&ctx, msg.author.id, msg.guild_id).await {
                send_prefix_error(&ctx, &msg, err_msg, "render").await;
                return;
            }

            if let Err(err_msg) = check_user_queue_limit(&ctx, msg.author.id).await {
                send_prefix_error(&ctx, &msg, err_msg, "render").await;
                return;
            }

            let (opts, score_id_opt) = match parse_prefix_render_args(&ctx, args_str) {
                Ok(parsed) => parsed,
                Err(err_msg) => {
                    send_prefix_error(&ctx, &msg, err_msg, "render").await;
                    return;
                }
            };

            let (replay_data, warning) = match resolve_prefix_replay_input(
                &ctx,
                &msg,
                score_id_opt,
                opts,
                "Attach a `.osr` replay file, pass an osu! score URL, or reply to a Bathbot/Owobot-style score embed with this command.",
            )
            .await
            {
                Ok(res) => res,
                Err(err_msg) => {
                    send_prefix_error(&ctx, &msg, err_msg, "render").await;
                    return;
                }
            };

            enqueue_replay_in_channel(ctx, msg.channel_id, replay_data, warning).await;
        }

        // ── rr / rtop / rrn / link ────────────────────────────────────────────
        "rr" => {
            crate::commands::danser::profile_render::handle_prefix_rr(ctx, &msg, args_str, &prefix)
                .await;
        }
        "rtop" => {
            crate::commands::danser::profile_render::handle_prefix_rtop(
                ctx, &msg, args_str, &prefix,
            )
            .await;
        }
        "rrn" => {
            crate::commands::danser::profile_render::handle_prefix_rrn(
                ctx, &msg, args_str, &prefix,
            )
            .await;
        }
        "link" => {
            crate::commands::danser::profile_render::handle_prefix_link(
                ctx, &msg, args_str, &prefix,
            )
            .await;
        }

        // ── screenshot ────────────────────────────────────────────────────────
        "ss" | "screenshot" => {
            crate::commands::danser::screenshot::handle_prefix_screenshot(ctx, &msg, args_str)
                .await;
        }

        // ── miss analyzer ─────────────────────────────────────────────────────
        "miss" | "ma" => {
            crate::commands::danser::miss::handle_prefix_miss(ctx, &msg, args_str).await;
        }

        // ── queue ─────────────────────────────────────────────────────────────
        "queue" => {
            use crate::util::builder::MessageBuilder;
            let embed = crate::commands::danser::build_queue_embed(&ctx, msg.channel_id)
                .await
                .build();
            send_prefix_message(&ctx, &msg, &MessageBuilder::new().embed(embed), "queue").await;
        }

        // ── help ──────────────────────────────────────────────────────────────
        "help" => {
            use crate::util::builder::{EmbedBuilder, MessageBuilder};
            let p = prefix.as_ref();

            let description = if ctx.ai_enabled() {
                format!(
                    "**Prefix commands** (current prefix: `{p}`)\n\n\
                     `{p}ask <question>` — Ask the AI (also works by `@mention`, DM, reply, or in `/setup aichannel`)\n\
                     `{p}aicontext` — Show context window usage & engine stats (aliases: `{p}context`, `{p}aic`)\n\
                     `{p}ping` — Check latency\n\
                     `{p}kys` — Finnish hospital GIF\n\
                     `{p}render` — Render a replay (attach `.osr`, pass an osu! score URL, or reply to a score embed). Args: `start=MM:SS` `end=MM:SS` `pitch=<float>` `skin=\"<name>\"` `skip` `offset=<ms>` `force`\n\
                     `{p}rr [user]` — List renderable recent osu!standard plays with render buttons\n\
                     `{p}rtop [user]` — List renderable osu!standard plays from a player's top 200 (paginated)\n\
                     `{p}rrn [user]` — Analyze and immediately render the most recent osu!standard play\n\
                     `{p}link <user>` — Link your osu! profile for `{p}rr`, `{p}rtop`, and `{p}rrn`\n\
                     `{p}ss <time>` — Snap a PNG screenshot from an `.osr`, score URL, or replied score embed (`{p}screenshot`)\n\
                     `{p}miss` — Analyze misses & sliderbreaks from an `.osr`, score URL, username, or replied play (`{p}ma`)\n\
                     `{p}queue` — Show the render queue\n\
                     `{p}skinlist` — List available skins\n\
                     `{p}invite` — Bot invite link\n\
                     `{p}help` — Show this message\n\n\
                     Slash commands are also available — type `/` to browse them.\n\
                     Server admins can configure prefix/AI channel with `/setup`."
                )
            } else {
                format!(
                    "**Prefix commands** (current prefix: `{p}`)\n\n\
                     `{p}ping` — Check latency\n\
                     `{p}kys` — Finnish hospital GIF\n\
                     `{p}render` — Render a replay (attach `.osr`, pass an osu! score URL, or reply to a score embed). Args: `start=MM:SS` `end=MM:SS` `pitch=<float>` `skin=\"<name>\"` `skip` `offset=<ms>` `force`\n\
                     `{p}rr [user]` — List renderable recent osu!standard plays with render buttons\n\
                     `{p}rtop [user]` — List renderable osu!standard plays from a player's top 200 (paginated)\n\
                     `{p}rrn [user]` — Analyze and immediately render the most recent osu!standard play\n\
                     `{p}link <user>` — Link your osu! profile for `{p}rr`, `{p}rtop`, and `{p}rrn`\n\
                     `{p}ss <time>` — Snap a PNG screenshot from an `.osr`, score URL, or replied score embed (`{p}screenshot`)\n\
                     `{p}miss` — Analyze misses & sliderbreaks from an `.osr`, score URL, username, or replied play (`{p}ma`)\n\
                     `{p}queue` — Show the render queue\n\
                     `{p}skinlist` — List available skins\n\
                     `{p}invite` — Bot invite link\n\
                     `{p}help` — Show this message\n\n\
                     Slash commands are also available — type `/` to browse them.\n\
                     Server admins can configure prefix with `/setup`."
                )
            };
            let embed = EmbedBuilder::new()
                .title("Help")
                .description(description)
                .build();
            if let Err(err) = msg
                .channel_id
                .create_message(&ctx, &MessageBuilder::new().embed(embed))
                .await
            {
                tracing::warn!(?err, "prefix help failed");
            }
        }

        // ── invite ────────────────────────────────────────────────────────────
        "invite" => {
            use crate::util::builder::{EmbedBuilder, MessageBuilder};
            let embed = EmbedBuilder::new()
                .description(ctx.invite_url())
                .title("Invite me to your server!")
                .build();
            send_prefix_message(&ctx, &msg, &MessageBuilder::new().embed(embed), "invite").await;
        }

        // ── skinlist ──────────────────────────────────────────────────────────
        "skinlist" | "skins" => {
            use crate::util::builder::{EmbedBuilder, MessageBuilder};
            use std::fmt::Write as _;

            enum SkinListFormat {
                Empty,
                Ok(String),
                Err(eyre::Report),
            }

            let formatted = {
                let mut skin_list = ctx.skin_list();
                match skin_list.get() {
                    Ok([]) => SkinListFormat::Empty,
                    Ok(skins) => {
                        let mut list = String::new();
                        for (i, skin) in skins.iter().enumerate() {
                            let prev_len = list.len();
                            let _ = writeln!(list, "{}. {}", i + 1, skin.to_string_lossy());
                            if list.len() > 3800 {
                                list.truncate(prev_len);
                                let _ = write!(
                                    list,
                                    "...and {} more (use `/skin list` for all)",
                                    skins.len() - i
                                );
                                break;
                            }
                        }
                        SkinListFormat::Ok(list)
                    }
                    Err(err) => SkinListFormat::Err(err),
                }
            };

            match formatted {
                SkinListFormat::Empty => {
                    send_prefix_error(&ctx, &msg, "No skins available.", "skinlist").await;
                }
                SkinListFormat::Ok(list) => {
                    let embed = EmbedBuilder::new()
                        .title("Available skins")
                        .description(list)
                        .build();

                    let builder = MessageBuilder::new().embed(embed);
                    send_prefix_message(&ctx, &msg, &builder, "skinlist").await;
                }
                SkinListFormat::Err(err) => {
                    tracing::error!(?err, "failed to load skin list");
                    send_prefix_error(&ctx, &msg, "Failed to load skin list.", "skinlist").await;
                }
            }
        }

        // ── unknown: forward to passive AI if eligible ────────────────────────
        _ => {
            #[cfg(feature = "ai")]
            forward_passive_ai_if_eligible(ctx, &msg, &prefix, ai_passive_eligible).await;
        }
    }
}

fn split_command_and_args(content: &str) -> (String, &str) {
    let mut parts = content.splitn(2, char::is_whitespace);
    let cmd_name = parts.next().unwrap_or("").to_ascii_lowercase();
    let args_str = parts.next().unwrap_or("").trim();
    (cmd_name, args_str)
}

fn is_known_prefix_command(cmd: &str, ai_enabled: bool) -> bool {
    #[cfg(feature = "ai")]
    if ai_enabled && matches!(cmd, "ask" | "ai" | "a" | "aicontext" | "context" | "aic") {
        return true;
    }
    #[cfg(not(feature = "ai"))]
    let _ = ai_enabled;
    matches!(
        cmd,
        "ping"
            | "kys"
            | "render"
            | "rr"
            | "rtop"
            | "rrn"
            | "link"
            | "ss"
            | "screenshot"
            | "miss"
            | "ma"
            | "queue"
            | "help"
            | "invite"
            | "skinlist"
            | "skins"
    )
}

fn detect_other_prefix_command(
    trimmed_start: &str,
    expected_prefix: &str,
) -> Option<(&'static str, String)> {
    for candidate in ["!", "<", "?"] {
        if candidate == expected_prefix {
            continue;
        }
        if let Some(rest) = trimmed_start.strip_prefix(candidate) {
            let (cmd, _) = split_command_and_args(rest.trim_start());
            if is_known_prefix_command(&cmd, true) {
                return Some((candidate, cmd));
            }
        }
    }
    None
}

async fn send_prefix_message(
    ctx: &Context,
    msg: &Message,
    builder: &crate::util::builder::MessageBuilder<'_>,
    command: &str,
) {
    if let Err(err) = msg.channel_id.create_message(ctx, builder).await {
        tracing::warn!(
            ?err,
            channel_id = msg.channel_id.get(),
            guild_id = msg.guild_id.map(|g| g.get()),
            command,
            "prefix command reply failed"
        );
    }
}

async fn send_prefix_error(
    ctx: &Context,
    msg: &Message,
    err_msg: impl Into<String>,
    command: &str,
) {
    if let Err(err) = msg.error(ctx, err_msg).await {
        tracing::warn!(
            ?err,
            channel_id = msg.channel_id.get(),
            guild_id = msg.guild_id.map(|g| g.get()),
            command,
            "prefix error reply failed"
        );
    }
}

#[cfg(feature = "ai")]
async fn forward_passive_ai_if_eligible(
    ctx: Arc<Context>,
    msg: &Message,
    prefix: &str,
    eligible: bool,
) {
    let trimmed = msg.content.trim();
    if eligible
        && (!trimmed.is_empty() || !msg.attachments.is_empty())
        && !crate::commands::utility::is_non_ai_command_with_prefix(trimmed, Some(prefix))
    {
        crate::commands::utility::handle_prefix_ask(ctx, msg, &msg.content, prefix).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_command_handles_whitespace_and_case() {
        assert_eq!(split_command_and_args("HELP"), ("help".to_owned(), ""));
        assert_eq!(
            split_command_and_args("Render   skin=\"foo\"  "),
            ("render".to_owned(), "skin=\"foo\"")
        );
        assert_eq!(split_command_and_args("kys"), ("kys".to_owned(), ""));
    }

    #[test]
    fn detect_other_prefix_flags_mismatched_known_commands_only() {
        assert_eq!(
            detect_other_prefix_command("!kys", "<"),
            Some(("!", "kys".to_owned()))
        );
        assert_eq!(
            detect_other_prefix_command("< help", "!"),
            Some(("<", "help".to_owned()))
        );
        assert_eq!(detect_other_prefix_command("<kys", "<"), None);
        assert_eq!(detect_other_prefix_command("!notacommand", "<"), None);
        assert_eq!(detect_other_prefix_command("<3", "!"), None);
    }
}
