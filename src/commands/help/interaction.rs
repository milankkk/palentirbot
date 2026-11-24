use std::sync::Arc;

use command_macros::SlashCommand;
use eyre::Result;
use twilight_interactions::command::CreateCommand;
use twilight_model::channel::message::embed::EmbedField;

use crate::{
    core::Context,
    util::{
        builder::{EmbedBuilder, MessageBuilder},
        constants::{SHISHABOT_DISCORD, SHISHABOT_GITHUB},
        datetime::how_long_ago_dynamic,
        interaction::InteractionCommand,
        numbers::with_comma_int,
        Authored, InteractionCommandExt,
    },
};

use super::generate_menus;

#[derive(CreateCommand, SlashCommand)]
#[flags(SKIP_DEFER)]
#[command(name = "help")]
/// Display general help or help for specific commands
pub struct Help;

pub async fn slash_help(ctx: Arc<Context>, command: InteractionCommand) -> Result<()> {
    let id = ctx.bot_user_id();

    let description = format!(
        "<@{id}> is a shishabot rewrite by [milan.be(claude)](https://osu.ppy.sh/u/Milan) \
        which allows you render osu! replays and upload them"
    );

    let view_replays = EmbedField {
        inline: false,
        name: "Do you want to view your replays?".to_owned(),
        value: "Rendered replays are uploaded and linked directly in the channel where you requested them.".to_owned(),
    };

    let join_server = EmbedField {
        inline: false,
        name: "Got a question, suggestion, bug, or are interested in the development?".to_owned(),
        value: format!("Feel free to join the [discord server]({SHISHABOT_DISCORD})"),
    };

    let invite_url = ctx.invite_url();

    let invite = EmbedField {
        inline: false,
        name: "Want to invite the bot to your server?".to_owned(),
        value: format!("Try using this [**invite link**]({invite_url})"),
    };

    let servers = EmbedField {
        inline: true,
        name: "Servers".to_owned(),
        value: with_comma_int(ctx.cache.stats().guilds()).to_string(),
    };

    let boot_time = ctx.stats.start_time;

    let boot_up = EmbedField {
        inline: true,
        name: "Boot-up".to_owned(),
        value: how_long_ago_dynamic(&boot_time).to_string(),
    };

    let github = EmbedField {
        inline: false,
        name: "Interested in the code?".to_owned(),
        value: format!("The source code can be found over at [Github]({SHISHABOT_GITHUB})"),
    };

    let prefix = ctx.guild_prefix(command.guild_id);
    let prefix_cmds = EmbedField {
        inline: false,
        name: format!("Prefix commands (server prefix: `{prefix}`)"),
        value: format!(
            "`{prefix}render`, `{prefix}rr`, `{prefix}rtop`, `{prefix}rrn`, `{prefix}link`, \
             `{prefix}miss` (`{prefix}ma`), `{prefix}ss`, `{prefix}queue`, `{prefix}ask`, \
             `{prefix}ping`, `{prefix}kys`, `{prefix}skinlist`, `{prefix}help`"
        ),
    };

    let fields = vec![
        prefix_cmds,
        view_replays,
        join_server,
        invite,
        servers,
        boot_up,
        github,
    ];

    let embed = EmbedBuilder::new().description(description).fields(fields);

    let menus = generate_menus(command.user_id()?, &[]);

    let builder = MessageBuilder::new().embed(embed).components(menus);

    command.callback(&ctx, builder, true).await?;
    crate::core::events::interaction::spawn_interaction_component_expiry(
        Arc::clone(&ctx),
        command.token,
    );

    Ok(())
}
