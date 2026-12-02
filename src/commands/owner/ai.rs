use std::sync::Arc;

use eyre::Result;
use twilight_interactions::command::{
    AutocompleteValue, CommandModel, CommandOption, CreateCommand, CreateOption,
};
use twilight_model::{
    application::command::{CommandOptionChoice, CommandOptionChoiceValue},
    id::{Id, marker::ChannelMarker},
};

use crate::{
    core::{
        BotConfig, Context,
        ai::{
            AiPersonaMode, AiThinkDepth, DEFAULT_NUM_CTX, RuntimeAiConfig, normalize_num_predict,
        },
    },
    util::{
        Authored, InteractionCommandExt,
        builder::{EmbedBuilder, MessageBuilder},
        interaction::InteractionCommand,
    },
};

#[derive(CommandModel, CreateCommand)]
#[command(name = "ai")]
/// Manage Ollama AI runtime configuration and per-channel persona
pub enum OwnerAi {
    #[command(name = "status")]
    Status(OwnerAiStatus),
    #[command(name = "model")]
    Model(OwnerAiModel),
    #[command(name = "think")]
    Think(OwnerAiThink),
    #[command(name = "depth")]
    Depth(OwnerAiDepth),
    #[command(name = "predict")]
    Predict(OwnerAiPredict),
    #[command(name = "temp")]
    Temp(OwnerAiTemp),
    #[command(name = "ctx")]
    Ctx(OwnerAiCtx),
    #[command(name = "reload_prompt")]
    ReloadPrompt(OwnerAiReloadPrompt),
    #[command(name = "channel_mode")]
    ChannelMode(OwnerAiChannelMode),
}

#[derive(CommandModel)]
#[allow(dead_code)]
pub enum OwnerAiParsable {
    #[command(name = "status")]
    Status(OwnerAiStatus),
    #[command(name = "model")]
    Model(OwnerAiModelAutocomplete),
    #[command(name = "think")]
    Think(OwnerAiThink),
    #[command(name = "depth")]
    Depth(OwnerAiDepth),
    #[command(name = "predict")]
    Predict(OwnerAiPredict),
    #[command(name = "temp")]
    Temp(OwnerAiTemp),
    #[command(name = "ctx")]
    Ctx(OwnerAiCtx),
    #[command(name = "reload_prompt")]
    ReloadPrompt(OwnerAiReloadPrompt),
    #[command(name = "channel_mode")]
    ChannelMode(OwnerAiChannelMode),
}

#[derive(CommandModel, CreateCommand)]
#[command(name = "status")]
/// Inspect current AI runtime settings and channel overrides
pub struct OwnerAiStatus;

#[derive(CommandModel, CreateCommand)]
#[command(name = "model")]
/// Switch the active Ollama model at runtime
pub struct OwnerAiModel {
    /// Model name installed in Ollama
    #[command(autocomplete = true)]
    pub name: String,
}

#[derive(CommandModel)]
#[command(autocomplete = true)]
pub struct OwnerAiModelAutocomplete {
    pub name: AutocompleteValue<String>,
}

#[derive(CommandModel, CreateCommand)]
#[command(name = "think")]
/// Toggle reasoning pass (think=true/false) on Ollama requests
pub struct OwnerAiThink {
    /// Whether extended thinking is enabled before responding
    pub enabled: bool,
}

#[derive(Clone, Copy, CommandOption, CreateOption)]
pub enum SlashThinkDepth {
    #[option(name = "Low (quick sanity check)", value = "low")]
    Low,
    #[option(name = "Medium (balanced reasoning)", value = "medium")]
    Medium,
    #[option(name = "High (extended deep thinking)", value = "high")]
    High,
}

impl From<SlashThinkDepth> for AiThinkDepth {
    fn from(depth: SlashThinkDepth) -> Self {
        match depth {
            SlashThinkDepth::Low => Self::Low,
            SlashThinkDepth::Medium => Self::Medium,
            SlashThinkDepth::High => Self::High,
        }
    }
}

#[derive(CommandModel, CreateCommand)]
#[command(name = "depth")]
/// Set how deeply the AI thinks internally when thinking is enabled
pub struct OwnerAiDepth {
    /// Desired internal reasoning depth
    pub level: SlashThinkDepth,
}

#[derive(CommandModel, CreateCommand)]
#[command(name = "predict")]
/// Set max generated tokens (thinking + answer combined; -1 for unlimited)
pub struct OwnerAiPredict {
    #[command(min_value = -1, max_value = 32768)]
    /// Token budget (256-32768, or -1 for unlimited)
    pub tokens: i64,
}

#[derive(CommandModel, CreateCommand)]
#[command(name = "temp")]
/// Set sampling temperature (0.0 - 2.0)
pub struct OwnerAiTemp {
    #[command(min_value = 0.0, max_value = 2.0)]
    /// Sampling temperature
    pub value: f64,
}

#[derive(CommandModel, CreateCommand)]
#[command(name = "ctx")]
/// Set Ollama context window token limit (num_ctx)
pub struct OwnerAiCtx {
    #[command(min_value = 2048, max_value = 131072)]
    /// Context window size in tokens
    pub tokens: i64,
}

#[derive(CommandModel, CreateCommand)]
#[command(name = "reload_prompt")]
/// Reload prompt.txt from disk without restarting the bot
pub struct OwnerAiReloadPrompt;

#[derive(Clone, Copy, CommandOption, CreateOption)]
pub enum SlashPersonaMode {
    #[option(name = "Default (prompt.txt)", value = "default")]
    Default,
    #[option(name = "Helpful (clear & direct)", value = "helpful")]
    Helpful,
    #[option(name = "Brainrot (extra chaotic)", value = "brainrot")]
    Brainrot,
}

impl From<SlashPersonaMode> for AiPersonaMode {
    fn from(mode: SlashPersonaMode) -> Self {
        match mode {
            SlashPersonaMode::Default => Self::Default,
            SlashPersonaMode::Helpful => Self::Helpful,
            SlashPersonaMode::Brainrot => Self::Brainrot,
        }
    }
}

#[derive(CommandModel, CreateCommand)]
#[command(name = "channel_mode")]
/// Set AI personality override for a channel (defaults to current channel)
pub struct OwnerAiChannelMode {
    /// Persona mode to apply
    pub mode: SlashPersonaMode,
    /// Target channel (omit to apply to current channel)
    pub channel: Option<Id<ChannelMarker>>,
}

fn format_num_predict(num_predict: i32, backtick_num: bool) -> String {
    if num_predict < 0 {
        "unlimited".to_owned()
    } else if backtick_num {
        format!("`{num_predict}` tokens")
    } else {
        format!("{num_predict} tokens")
    }
}

fn format_runtime_summary(
    cfg: &RuntimeAiConfig,
    channel_mode: AiPersonaMode,
    queue_len: usize,
    prompt_chars: usize,
) -> String {
    let predict_display = format_num_predict(cfg.num_predict, false);
    format!(
        "• **Model:** `{}`\n\
         • **Thinking:** `{}` (depth: `{}`)\n\
         • **Max Output Budget (`num_predict`):** `{predict_display}`\n\
         • **Temperature:** `{:.2}`\n\
         • **Context Window (`num_ctx`):** `{}` tokens\n\
         • **This Channel Mode:** `{channel_mode}`\n\
         • **Channel Overrides:** `{}` active\n\
         • **System Prompt Length:** `{prompt_chars}` chars\n\
         • **Queue:** `{queue_len}` waiting/active",
        cfg.model,
        if cfg.think_enabled {
            "Enabled"
        } else {
            "Disabled"
        },
        cfg.think_depth,
        cfg.temperature,
        cfg.num_ctx,
        cfg.channel_modes.len(),
    )
}

async fn reply_embed(
    ctx: &Context,
    command: &InteractionCommand,
    title: impl Into<String>,
    description: impl Into<String>,
    footer: Option<&str>,
) -> Result<()> {
    let mut builder = EmbedBuilder::new().title(title).description(description);
    if let Some(f) = footer {
        builder = builder.footer(f);
    }
    command
        .callback(ctx, MessageBuilder::new().embed(builder.build()), true)
        .await?;
    Ok(())
}

async fn update_and_reply<F, M>(
    ctx: &Context,
    command: &InteractionCommand,
    title: &str,
    mutate: F,
    describe: M,
) -> Result<()>
where
    F: FnOnce(&mut RuntimeAiConfig),
    M: FnOnce(&RuntimeAiConfig) -> String,
{
    let Some(ai) = ctx.ai() else {
        command
            .error_callback(
                ctx,
                "AI features are currently disabled (`ENABLE_AI=false`).",
                true,
            )
            .await?;
        return Ok(());
    };
    let cfg = match ai.update_runtime_config(mutate).await {
        Ok(cfg) => cfg,
        Err(err) => {
            let _ = command
                .error_callback(ctx, format!("Failed to update AI settings: {err}"), true)
                .await;
            return Err(err);
        }
    };
    reply_embed(ctx, command, title, describe(&cfg), None).await
}

pub async fn handle_owner_ai(
    ctx: Arc<Context>,
    command: InteractionCommand,
    action: OwnerAi,
) -> Result<()> {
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
    match action {
        OwnerAi::Status(_) => {
            let cfg = ai.runtime_config();
            let ch_mode = cfg.channel_mode(command.channel_id);
            let queue_len = ai.queue_len().await;
            let prompt_chars = ai.prompt_metrics().await.0;
            let desc = format_runtime_summary(&cfg, ch_mode, queue_len, prompt_chars);
            reply_embed(
                &ctx,
                &command,
                "AI Runtime Status",
                desc,
                Some("Persisted in data/ai_runtime.json"),
            )
            .await
        }
        OwnerAi::Model(OwnerAiModel { name }) => {
            let next_model = name.trim().to_owned();
            if next_model.is_empty() {
                command
                    .error_callback(&ctx, "Model name cannot be empty.", true)
                    .await?;
                return Ok(());
            }

            command.defer(&ctx, true).await?;

            let installed = ai.list_models().await.unwrap_or_default();
            let cfg = match ai
                .update_runtime_config(|c| c.model = next_model.clone())
                .await
            {
                Ok(cfg) => cfg,
                Err(err) => {
                    let _ = command
                        .error(&ctx, format!("Failed to update AI model: {err}"))
                        .await;
                    return Err(err);
                }
            };

            let tag_matches = installed.is_empty()
                || installed.iter().any(|m| {
                    m == &cfg.model
                        || m.strip_suffix(":latest") == Some(cfg.model.as_str())
                        || cfg.model.strip_suffix(":latest") == Some(m.as_str())
                });
            let note = if !tag_matches {
                format!(
                    "Switched active model to `{}`.\n⚠️ Note: Ollama `/api/tags` did not list this exact tag right now — ensure it is pulled if requests fail.",
                    cfg.model
                )
            } else {
                format!("Switched active model to `{}`.", cfg.model)
            };
            let embed = EmbedBuilder::new()
                .title("AI Model Updated")
                .description(note)
                .build();
            command
                .update(&ctx, &MessageBuilder::new().embed(embed))
                .await?;
            Ok(())
        }
        OwnerAi::Think(OwnerAiThink { enabled }) => {
            update_and_reply(
                &ctx,
                &command,
                "AI Thinking Updated",
                |c| c.think_enabled = enabled,
                |cfg| {
                    format!(
                        "Reasoning (`think`) is now **{}**.",
                        if cfg.think_enabled {
                            "Enabled"
                        } else {
                            "Disabled"
                        }
                    )
                },
            )
            .await
        }
        OwnerAi::Depth(OwnerAiDepth { level }) => {
            let next_depth: AiThinkDepth = level.into();
            update_and_reply(
                &ctx,
                &command,
                "AI Thinking Depth Updated",
                |c| c.think_depth = next_depth,
                |cfg| format!("Internal reasoning depth set to **{}**.", cfg.think_depth),
            )
            .await
        }
        OwnerAi::Predict(OwnerAiPredict { tokens }) => {
            let normalized = normalize_num_predict(i32::try_from(tokens).unwrap_or(32_768));
            update_and_reply(
                &ctx,
                &command,
                "AI Generation Budget Updated",
                |c| c.num_predict = normalized,
                |cfg| {
                    format!(
                        "`num_predict` (thinking + reply budget) set to {}.",
                        format_num_predict(cfg.num_predict, true)
                    )
                },
            )
            .await
        }
        OwnerAi::Temp(OwnerAiTemp { value }) => {
            let temp = (value as f32).clamp(0.0, 2.0);
            update_and_reply(
                &ctx,
                &command,
                "AI Temperature Updated",
                |c| c.temperature = temp,
                |cfg| format!("Sampling temperature set to `{:.2}`.", cfg.temperature),
            )
            .await
        }
        OwnerAi::Ctx(OwnerAiCtx { tokens }) => {
            let ctx_size = u32::try_from(tokens)
                .unwrap_or(DEFAULT_NUM_CTX)
                .clamp(2_048, 131_072);
            update_and_reply(
                &ctx,
                &command,
                "AI Context Window Updated",
                |c| c.num_ctx = ctx_size,
                |cfg| format!("`num_ctx` set to `{}` tokens.", cfg.num_ctx),
            )
            .await
        }
        OwnerAi::ReloadPrompt(_) => {
            if let Err(err) = ai.reload_prompt().await {
                let _ = command
                    .error_callback(&ctx, format!("Failed to reload `prompt.txt`: {err}"), true)
                    .await;
                return Err(err);
            }
            let chars = ai.prompt_metrics().await.0;
            reply_embed(
                &ctx,
                &command,
                "System Prompt Reloaded",
                format!("Reloaded `prompt.txt` into memory (`{chars}` chars)."),
                None,
            )
            .await
        }
        OwnerAi::ChannelMode(OwnerAiChannelMode { mode, channel }) => {
            let target_channel = channel.unwrap_or(command.channel_id);
            let next_mode: AiPersonaMode = mode.into();
            update_and_reply(
                &ctx,
                &command,
                "Channel AI Persona Updated",
                |c| {
                    let key = target_channel.get().to_string();
                    if next_mode == AiPersonaMode::Default {
                        c.channel_modes.remove(&key);
                    } else {
                        c.channel_modes.insert(key, next_mode);
                    }
                },
                |_| format!("AI mode for <#{target_channel}> set to **{next_mode}**."),
            )
            .await
        }
    }
}

pub async fn handle_owner_model_autocomplete(
    ctx: &Context,
    command: &InteractionCommand,
    focused_input: &str,
) -> Result<()> {
    let user_id = command.user_id()?;
    if !BotConfig::get().owners.contains(&user_id) {
        command.autocomplete(ctx, Vec::new()).await?;
        return Ok(());
    }

    let Some(ai) = ctx.ai() else {
        command.autocomplete(ctx, Vec::new()).await?;
        return Ok(());
    };
    let needle = focused_input.trim().to_ascii_lowercase();
    let models = tokio::time::timeout(std::time::Duration::from_secs(2), ai.list_models())
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    let choices: Vec<CommandOptionChoice> = models
        .into_iter()
        .filter(|m| {
            m.len() <= 100 && (needle.is_empty() || m.to_ascii_lowercase().contains(&needle))
        })
        .take(25)
        .map(|m| CommandOptionChoice {
            name: m.clone(),
            name_localizations: None,
            value: CommandOptionChoiceValue::String(m),
        })
        .collect();

    command.autocomplete(ctx, choices).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use twilight_interactions::command::CreateCommand as _;

    #[test]
    fn test_owner_command_schema_valid() {
        let cmd = super::super::Owner::create_command().into();
        let built: twilight_model::application::command::Command = cmd;
        assert_eq!(built.name, "owner");
        assert_eq!(built.options.len(), 3);
    }
}
