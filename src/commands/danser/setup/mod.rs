use std::sync::Arc;

use command_macros::SlashCommand;
use eyre::Result;
use twilight_interactions::command::{CommandModel, CreateCommand};
#[cfg(feature = "ai")]
use twilight_interactions::command::{CommandOption, CreateOption};
#[cfg(feature = "ai")]
use twilight_model::id::marker::ChannelMarker;
use twilight_model::{
    guild::Permissions,
    id::{Id, marker::GuildMarker},
};

use crate::{
    Context,
    util::{InteractionCommandExt, interaction::InteractionCommand},
};

use self::view::*;
#[cfg(feature = "ai")]
use self::{aichannel::*, prevent::*};

#[cfg(feature = "ai")]
mod aichannel;
#[cfg(feature = "ai")]
mod prevent;
mod setprefix;
mod view;

pub(super) async fn require_guild_admin(
    ctx: &Context,
    command: &InteractionCommand,
    deny_msg: &str,
) -> Result<Option<Id<GuildMarker>>> {
    let (Some(member), Some(guild_id)) = (command.member.as_ref(), command.guild_id) else {
        command
            .error_callback(ctx, "This command can only be used in a server.", true)
            .await?;
        return Ok(None);
    };

    let permissions = member.permissions.unwrap_or_else(Permissions::empty);
    if !permissions.contains(Permissions::ADMINISTRATOR) {
        command.error_callback(ctx, deny_msg, true).await?;
        return Ok(None);
    }

    Ok(Some(guild_id))
}

#[derive(CommandModel, CreateCommand, SlashCommand)]
#[command(name = "setup", dm_permission = false)]
#[flags(SKIP_DEFER)]
/// Server settings setup for the bot
pub enum Setup {
    #[command(name = "view")]
    View(SetupView),
    #[command(name = "setprefix")]
    SetPrefix(SetupSetPrefix),
    #[cfg(feature = "ai")]
    #[command(name = "aichannel")]
    AiChannel(SetupAiChannel),
    #[cfg(feature = "ai")]
    #[command(name = "prevent")]
    Prevent(SetupPrevent),
}

#[derive(CommandModel, CreateCommand)]
#[command(name = "view")]
/// Shows the current server configuration
pub struct SetupView;

#[derive(CommandModel, CreateCommand)]
#[command(name = "setprefix")]
/// Set a custom prefix for text commands in this server
pub struct SetupSetPrefix {
    /// The new prefix (e.g. `!`, `?`, `>>`) — max 16 characters
    pub prefix: String,
}

#[cfg(feature = "ai")]
#[derive(CommandModel, CreateCommand)]
#[command(name = "aichannel")]
/// Set a dedicated AI chat channel where no prefix is required (omit to clear)
pub struct SetupAiChannel {
    #[command(channel_types = "guild_text guild_announcement")]
    /// Channel for prefixless AI chat (leave empty to clear)
    pub channel: Option<Id<ChannelMarker>>,
}

#[cfg(feature = "ai")]
#[derive(CommandModel, CreateCommand)]
#[command(name = "prevent")]
/// Restrict features in specific channels
pub enum SetupPrevent {
    #[command(name = "ai")]
    Ai(SetupPreventAi),
}

#[cfg(feature = "ai")]
#[derive(CommandModel, CreateCommand)]
#[command(name = "ai")]
/// Block or re-enable all AI features in this channel (or a chosen channel)
pub struct SetupPreventAi {
    /// Block or allow AI (omit to toggle)
    pub mode: Option<PreventAiMode>,
    #[command(
        channel_types = "guild_text guild_announcement guild_forum guild_public_thread guild_private_thread"
    )]
    /// Target channel (defaults to the current channel)
    pub channel: Option<Id<ChannelMarker>>,
}

#[cfg(feature = "ai")]
#[derive(Copy, Clone, CommandOption, CreateOption, Eq, PartialEq)]
pub enum PreventAiMode {
    #[option(name = "block (disable AI)", value = "block")]
    Block,
    #[option(name = "allow (re-enable AI)", value = "allow")]
    Allow,
}

async fn slash_setup(ctx: Arc<Context>, mut command: InteractionCommand) -> Result<()> {
    match Setup::from_interaction(command.input_data())? {
        Setup::View(_) => view(ctx, command).await,
        Setup::SetPrefix(args) => setprefix::set_prefix(ctx, command, args).await,
        #[cfg(feature = "ai")]
        Setup::AiChannel(args) => aichannel(ctx, command, args).await,
        #[cfg(feature = "ai")]
        Setup::Prevent(SetupPrevent::Ai(args)) => prevent_ai(ctx, command, args).await,
    }
}
