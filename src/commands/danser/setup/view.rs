#[cfg(feature = "ai")]
use std::fmt::Write;
use std::sync::Arc;

use eyre::Result;

use crate::{
    core::Context,
    util::{builder::MessageBuilder, interaction::InteractionCommand, InteractionCommandExt},
};

pub async fn view(ctx: Arc<Context>, command: InteractionCommand) -> Result<()> {
    let Some(guild_id) = command.guild_id else {
        command
            .error_callback(&ctx, "This command can only be used in a server.", true)
            .await?;
        return Ok(());
    };

    #[cfg(feature = "ai")]
    let content = if ctx.ai_enabled() {
        let (prefix, ai_channel, no_ai_channels) = ctx
            .guild_settings(guild_id, |s| {
                let ai = s
                    .ai_channel
                    .map_or_else(|| "None".to_owned(), |ch| format!("<#{ch}>"));
                let mut blocked: Vec<_> = s.no_ai_channels.iter().copied().collect();
                blocked.sort_unstable_by_key(|id| id.get());
                let no_ai = if blocked.is_empty() {
                    "None".to_owned()
                } else {
                    const MAX_LIST_LEN: usize = 3200;
                    let mut text = String::new();
                    for (i, ch) in blocked.iter().enumerate() {
                        let piece = if i > 0 {
                            format!(", <#{ch}>")
                        } else {
                            format!("<#{ch}>")
                        };
                        if text.len() + piece.len() > MAX_LIST_LEN {
                            let remaining = blocked.len() - i;
                            let _ = write!(text, " ...and {remaining} more");
                            break;
                        }
                        text.push_str(&piece);
                    }
                    text
                };
                (s.effective_prefix().to_owned(), ai, no_ai)
            })
            .unwrap_or_else(|| ("!".to_owned(), "None".to_owned(), "None".to_owned()));

        format!(
            "Prefix: `{prefix}`\nChannels: All channels (unrestricted)\nOutput: Requesting channel\nAI chat channel: {ai_channel}\nAI-disabled channels: {no_ai_channels}"
        )
    } else {
        let prefix = ctx
            .guild_settings(guild_id, |s| s.effective_prefix().to_owned())
            .unwrap_or_else(|| "!".to_owned());

        format!(
            "Prefix: `{prefix}`\nChannels: All channels (unrestricted)\nOutput: Requesting channel"
        )
    };

    #[cfg(not(feature = "ai"))]
    let content = {
        let prefix = ctx
            .guild_settings(guild_id, |s| s.effective_prefix().to_owned())
            .unwrap_or_else(|| "!".to_owned());

        format!(
            "Prefix: `{prefix}`\nChannels: All channels (unrestricted)\nOutput: Requesting channel"
        )
    };

    let builder = MessageBuilder::new().embed(content);
    command.callback(&ctx, builder, false).await?;

    Ok(())
}
