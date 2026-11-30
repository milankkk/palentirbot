use std::sync::Arc;

use eyre::Result;

use crate::{
    core::Context,
    util::{builder::MessageBuilder, interaction::InteractionCommand, InteractionCommandExt},
};

use super::{require_guild_admin, SetupAiChannel};

/// Configure a dedicated channel where messages trigger the AI without needing a prefix.
pub async fn aichannel(
    ctx: Arc<Context>,
    command: InteractionCommand,
    args: SetupAiChannel,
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
        "You need **Administrator** permission to configure the AI channel.",
    )
    .await?
    else {
        return Ok(());
    };

    let SetupAiChannel { channel } = args;
    let removed_block = match ctx.upsert_guild_settings(guild_id, |s| {
        s.ai_channel = channel;
        channel.is_some_and(|ch| s.no_ai_channels.remove(&ch))
    }) {
        Ok(val) => val,
        Err(err) => {
            tracing::warn!(?err, "failed to save ai_channel setting");
            let _ = command
                .error_callback(&ctx, "Failed to save server settings.", true)
                .await;
            return Err(err);
        }
    };

    let mut content = match channel {
        Some(ch) => format!(
            "Successfully set <#{ch}> as the AI chat channel.\nMessages sent there (and `@mention`s anywhere) will talk to the AI without needing a prefix."
        ),
        None => "Cleared the dedicated AI chat channel. Users can still use `/ask`, prefix `ask`, replies, DMs, or `@mention`s.".to_owned(),
    };
    if removed_block {
        content.push_str("\n(Also lifted the AI restriction on this channel.)");
    }
    command
        .callback(&ctx, MessageBuilder::new().embed(content), false)
        .await?;

    Ok(())
}
