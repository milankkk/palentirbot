use std::fmt::Write;

use eyre::{ContextCompat, Result};
use twilight_interactions::command::ApplicationCommandData;
use twilight_model::{
    application::command::{CommandOption, CommandOptionType},
    id::{Id, marker::UserMarker},
};

use crate::{
    core::{
        BotConfig, Context,
        commands::slash::{Command, Commands},
    },
    util::{
        Authored, ComponentExt,
        builder::{EmbedBuilder, MessageBuilder},
        constants::NOT_OWNER,
        interaction::InteractionComponent,
    },
};

use super::{generate_menus, option_fields};

const AUTHORITY_STATUS: &str = "Requires authority status";

async fn send_help_view(
    ctx: &Context,
    component: &InteractionComponent,
    user_id: Id<UserMarker>,
    title: String,
    description: String,
    options: Vec<CommandOption>,
    authority: bool,
) -> Result<()> {
    let mut embed = EmbedBuilder::new()
        .title(title)
        .description(description)
        .fields(option_fields(&options));

    if authority {
        embed = embed.footer(AUTHORITY_STATUS);
    }

    let components = generate_menus(user_id, &options);
    let builder = MessageBuilder::new().embed(embed).components(components);
    component.callback(ctx, builder).await
}

pub async fn handle_help_basecommand(ctx: &Context, component: InteractionComponent) -> Result<()> {
    let name = component
        .data
        .values
        .first()
        .context("no menu option was selected")?;

    let cmd = Commands::get()
        .command(name)
        .and_then(|cmd| match cmd {
            Command::Slash(cmd) => Some(cmd),
            Command::Message(_) => None,
        })
        .with_context(|| format!("missing slash command `{name}`"))?;

    let user_id = component.user_id()?;
    if cmd.flags.only_owner() && !BotConfig::get().owners.contains(&user_id) {
        let builder = MessageBuilder::new().embed(NOT_OWNER);
        return component.callback(ctx, builder).await;
    }

    let ApplicationCommandData {
        name,
        description,
        mut options,
        ..
    } = (cmd.create)();

    filter_command_options(&name, &mut options, ctx.ai_enabled());

    let description = super::command_help(&name).map_or(description, str::to_owned);
    send_help_view(
        ctx,
        &component,
        user_id,
        name,
        description,
        options,
        cmd.flags.authority(),
    )
    .await
}

pub async fn handle_help_subcommand(
    ctx: &Context,
    mut component: InteractionComponent,
) -> Result<()> {
    let mut title = component
        .message
        .embeds
        .pop()
        .context("missing embed")?
        .title
        .context("missing embed title")?;

    let selected = component
        .data
        .values
        .first()
        .with_context(|| format!("missing subcommand for `{title}`"))?;

    let (help, options, authority) = resolve_subcommand(&mut title, selected, ctx.ai_enabled())?;
    let user_id = component.user_id()?;
    send_help_view(ctx, &component, user_id, title, help, options, authority).await
}

fn filter_command_options(base_name: &str, options: &mut Vec<CommandOption>, ai_enabled: bool) {
    if !ai_enabled {
        if base_name == "setup" {
            options.retain(|opt| !matches!(opt.name.as_str(), "aichannel" | "prevent"));
        } else if base_name == "owner" {
            options.retain(|opt| opt.name != "ai");
        }
    }
}

pub(super) fn resolve_subcommand(
    title: &mut String,
    selected: &str,
    ai_enabled: bool,
) -> Result<(String, Vec<CommandOption>, bool)> {
    let mut names = title.split(' ');
    let base = names.next().context("missing embed title")?;

    let command = Commands::get()
        .command(base)
        .and_then(|cmd| match cmd {
            Command::Slash(cmd) => Some(cmd),
            Command::Message(_) => None,
        })
        .context("unknown command")?;

    let authority = command.flags.authority();
    let mut options = (command.create)().options;
    filter_command_options(base, &mut options, ai_enabled);
    let mut found = None;

    for segment in names.chain(std::iter::once(selected)) {
        let opt = options
            .into_iter()
            .find(|o| o.name == segment)
            .context("unknown command")?;

        options = match opt.kind {
            CommandOptionType::SubCommand | CommandOptionType::SubCommandGroup => {
                opt.options.unwrap_or_default()
            }
            _ => Vec::new(),
        };
        found = Some((opt.name, opt.description));
    }

    let (leaf_name, description) = found.context("unknown command")?;
    let _ = write!(title, " {leaf_name}");
    let help = super::command_help(title.as_str()).map_or(description, str::to_owned);

    Ok((help, options, authority))
}
