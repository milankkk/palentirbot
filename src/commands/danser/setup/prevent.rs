use std::sync::Arc;

use eyre::Result;

use crate::{
    core::Context,
    util::{InteractionCommandExt, builder::MessageBuilder, interaction::InteractionCommand},
};

use super::{PreventAiMode, SetupPreventAi, require_guild_admin};

/// Block or re-enable all AI commands and passive AI triggers in a channel (and its threads).
pub async fn prevent_ai(
    ctx: Arc<Context>,
    command: InteractionCommand,
    args: SetupPreventAi,
) -> Result<()> {
    if !ctx.ai_enabled() {
        command
            .error_callback(&ctx, "AI features are disabled (`ENABLE_AI=false`).", true)
            .await?;
        return Ok(());
    }
    let Some(guild_id) = require_guild_admin(
        &ctx,
        &command,
        "You need **Administrator** permission to configure AI channel restrictions.",
    )
    .await?
    else {
        return Ok(());
    };

    let target_channel = args.channel.unwrap_or(command.channel_id);

    let (now_blocked, changed, cleared_ai_channel) =
        match ctx.upsert_guild_settings(guild_id, |s| {
            let should_block = match args.mode {
                Some(PreventAiMode::Block) => true,
                Some(PreventAiMode::Allow) => false,
                None => !s.no_ai_channels.contains(&target_channel),
            };

            if should_block {
                let inserted = s.no_ai_channels.insert(target_channel);
                let cleared = if s.ai_channel == Some(target_channel) {
                    s.ai_channel = None;
                    true
                } else {
                    false
                };
                (true, inserted, cleared)
            } else {
                let removed = s.no_ai_channels.remove(&target_channel);
                (false, removed, false)
            }
        }) {
            Ok(res) => res,
            Err(err) => {
                tracing::warn!(?err, "failed to save no_ai_channels setting");
                let _ = command
                    .error_callback(&ctx, "Failed to update server settings.", true)
                    .await;
                return Err(err);
            }
        };

    let mut content = match (now_blocked, changed) {
        (true, true) => format!(
            "AI features are now **disabled** in <#{target_channel}> (including its threads).\n\
             `/ask`, prefix `ask`/`ai`/`a`, `aicontext`, `aiclear`, `@mention`s, and AI replies will not work there.\n\
             Run `/setup prevent ai` again to re-enable."
        ),
        (true, false) => format!("AI features are already disabled in <#{target_channel}>."),
        (false, true) => format!("AI features are now **re-enabled** in <#{target_channel}>."),
        (false, false) => format!("AI features are already enabled in <#{target_channel}>."),
    };

    if cleared_ai_channel {
        content.push_str("\n(Also cleared this channel as the dedicated `/setup aichannel`.)");
    }

    command
        .callback(&ctx, MessageBuilder::new().embed(content), false)
        .await?;

    Ok(())
}
