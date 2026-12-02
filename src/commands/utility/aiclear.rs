use std::sync::Arc;

use command_macros::SlashCommand;
use eyre::Result;
use twilight_interactions::command::{CommandModel, CommandOption, CreateCommand, CreateOption};

use crate::{
    core::{BotConfig, Context},
    util::{
        Authored, InteractionCommandExt, builder::MessageBuilder, interaction::InteractionCommand,
    },
};

#[derive(Copy, Clone, CommandOption, CreateOption, Eq, PartialEq)]
pub enum AiClearAction {
    #[option(name = "Clear context and reload prompt", value = "both")]
    Both,
    #[option(name = "Clear context only", value = "context")]
    ContextOnly,
    #[option(name = "Reload prompt only", value = "prompt")]
    PromptOnly,
}

#[derive(CommandModel, CreateCommand, SlashCommand)]
#[command(name = "aiclear", dm_permission = false)]
#[flags(AUTHORITY, SKIP_DEFER)]
/// Clear the AI's conversation context or reload the prompt (admins & owner)
pub struct AiClear {
    /// What action to perform (defaults to clearing context and reloading prompt)
    action: Option<AiClearAction>,
}

async fn slash_aiclear(ctx: Arc<Context>, mut command: InteractionCommand) -> Result<()> {
    let Some(ai) = ctx.ai() else {
        command
            .error_callback(
                &ctx,
                "AI features are currently disabled (`ENABLE_AI=false`).",
                true,
            )
            .await?;
        return Ok(());
    };
    let AiClear { action } = AiClear::from_interaction(command.input_data())?;
    let user_id = command.user_id()?;
    let is_owner = BotConfig::get().owners.contains(&user_id);
    let channel_id = command.channel_id;

    if matches!(action, Some(AiClearAction::PromptOnly)) && !is_owner {
        command
            .error_callback(&ctx, "Only the bot owner can reload `prompt.txt`.", true)
            .await?;
        return Ok(());
    }

    let is_prompt_only = matches!(action, Some(AiClearAction::PromptOnly));
    if !is_prompt_only
        && super::ask::is_ai_disabled_in_channel_with_parent(
            &ctx,
            command.guild_id,
            channel_id,
            command.channel_parent_id,
        )
    {
        command
            .error_callback(&ctx, super::ask::AI_DISABLED_IN_CHANNEL_MSG, true)
            .await?;
        return Ok(());
    }

    let do_context = !matches!(action, Some(AiClearAction::PromptOnly));
    let do_prompt = is_owner && !matches!(action, Some(AiClearAction::ContextOnly));

    if do_context {
        // Set context cutoff for this channel so older messages are ignored
        ai.clear_context(channel_id).await;
    }

    let mut response = String::new();

    if do_context {
        response.push_str("🧹 AI conversation context cleared for this channel.\n");
    }

    if do_prompt {
        match ai.reload_prompt().await {
            Ok(()) => {
                response.push_str("🔄 System prompt successfully reloaded from file.");
            }
            Err(err) => {
                tracing::error!(?err, "failed to reload AI prompt");
                response.push_str("⚠️ Failed to reload system prompt from file.");
            }
        }
    } else if matches!(action, None | Some(AiClearAction::Both)) {
        response.push_str("ℹ️ System prompt reload is restricted to the bot owner.");
    }

    let queued = ai.queue_len().await;
    if queued > 0 {
        response.push_str(&format!(
            "\nℹ️ Note: {queued} request(s) currently in the AI queue."
        ));
    }

    let builder = MessageBuilder::new().content(response.trim_end());
    command.callback(&ctx, builder, true).await?;

    Ok(())
}
