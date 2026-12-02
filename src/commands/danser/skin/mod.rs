use std::sync::Arc;

use command_macros::SlashCommand;
use eyre::Result;
use twilight_interactions::command::{CommandModel, CreateCommand};
use twilight_model::channel::Attachment;

use crate::{
    core::{BotConfig, Context},
    util::{
        Authored, InteractionCommandExt,
        constants::{GENERAL_ISSUE, NOT_OWNER},
        interaction::InteractionCommand,
    },
};

use self::{add::*, list::*, remove::*};

pub(super) static SKIN_MUTATION_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

mod add;
mod list;
mod remove;

#[derive(CommandModel, CreateCommand, SlashCommand)]
#[command(name = "skin")]
#[flags(SKIP_DEFER)]
/// Skinlist configuration
pub enum Skin {
    #[command(name = "add")]
    Add(Box<SkinAdd>),
    #[command(name = "remove")]
    Remove(SkinRemove),
    #[command(name = "list")]
    List(SkinList),
}

#[derive(CommandModel, CreateCommand)]
#[command(name = "add")]
/// Add a skin to the skinlist
pub struct SkinAdd {
    /// Skin that you want to add
    skin: Option<Attachment>,
    /// Direct URL
    url: Option<String>,
}

#[derive(CommandModel, CreateCommand)]
#[command(name = "remove")]
/// Remove a skin to the skinlist
pub struct SkinRemove {
    /// Index of the skin that you want to remove
    #[command(min_value = 1, max_value = 65_535)]
    index: i64,
}

#[derive(CommandModel, CreateCommand)]
#[command(name = "list")]
/// View the available skins
pub struct SkinList;

pub(super) async fn ensure_owner(ctx: &Context, command: &InteractionCommand) -> Result<bool> {
    let user = match command.user() {
        Ok(user) => user,
        Err(err) => {
            command.error_callback(ctx, GENERAL_ISSUE, false).await?;
            return Err(err.wrap_err("failed to get user from command"));
        }
    };

    if !BotConfig::get().owners.contains(&user.id) {
        command.error_callback(ctx, NOT_OWNER, true).await?;
        return Ok(false);
    }

    Ok(true)
}

pub async fn slash_skin(ctx: Arc<Context>, mut command: InteractionCommand) -> Result<()> {
    match Skin::from_interaction(command.input_data())? {
        Skin::Add(args) => add(ctx, command, *args).await,
        Skin::Remove(args) => remove(ctx, command, args).await,
        Skin::List(_) => list(ctx, command).await,
    }
}
