use crate::{
    core::{
        BotConfig,
        commands::slash::{Command, Commands},
    },
    util::builder::text_select_row,
};
use twilight_model::application::command::CommandOption;
use twilight_model::channel::message::component::{Component, SelectMenuOption};
use twilight_model::channel::message::embed::EmbedField;
use twilight_model::id::{Id, marker::UserMarker};

pub use self::{
    components::{handle_help_basecommand, handle_help_subcommand},
    interaction::{HELP_SLASH, Help},
};

mod components;
mod interaction;

/// Long-form help texts for commands that want more than their one-line description.
/// Keyed by the full space-separated command path (e.g. `"ping"` or `"settings edit"`).
pub(crate) fn command_help(path: &str) -> Option<&'static str> {
    match path {
        "ping" => Some(
            "Most basic command, generally used to check if the bot is online.\n\
            The displayed latency is the time it takes for the bot \
            to receive a response from discord after sending a message.",
        ),
        _ => None,
    }
}

fn generate_menus(user: Id<UserMarker>, options: &[CommandOption]) -> Vec<Component> {
    let config = BotConfig::get();
    let is_owner = config.owners.contains(&user);
    let ai_enabled = cfg!(feature = "ai") && config.enable_ai;
    let base_options: Vec<_> = Commands::get().filter_collect(|c| {
        let only_owner = match c {
            Command::Slash(slash) => slash.flags.only_owner(),
            Command::Message(_) => false,
        };
        let cmd = c.create();
        let name = cmd.name;
        let description = cmd.description;

        if description.is_empty()
            || ((only_owner || name == "owner") && !is_owner)
            || (!ai_enabled && matches!(name.as_str(), "ask" | "aicontext" | "aiclear"))
        {
            None
        } else {
            Some(SelectMenuOption {
                default: false,
                description: Some(description),
                emoji: None,
                label: name.clone(),
                value: name,
            })
        }
    });

    let base_menu = text_select_row("help_basecommand", "Select a base command", base_options);

    match parse_subcommand_menu(options) {
        Some(sub_menu) => vec![base_menu, sub_menu],
        None => vec![base_menu],
    }
}

fn parse_subcommand_menu(options: &[CommandOption]) -> Option<Component> {
    if options.is_empty() {
        return None;
    }

    let options: Vec<_> = options
        .iter()
        .filter_map(|option| {
            use twilight_model::application::command::CommandOptionType;
            match option.kind {
                CommandOptionType::SubCommand | CommandOptionType::SubCommandGroup => {
                    Some(SelectMenuOption {
                        default: false,
                        description: Some(option.description.clone()),
                        emoji: None,
                        label: option.name.clone(),
                        value: option.name.clone(),
                    })
                }
                _ => None,
            }
        })
        .collect();

    (!options.is_empty())
        .then(|| text_select_row("help_subcommand", "Select a subcommand", options))
}

fn option_fields(children: &[CommandOption]) -> Vec<EmbedField> {
    use twilight_model::application::command::CommandOptionType;

    children
        .iter()
        .filter_map(|child| {
            match child.kind {
                CommandOptionType::SubCommand | CommandOptionType::SubCommandGroup => return None,
                _ => {}
            }

            let mut name: String = child.name.to_owned();
            if child.required.unwrap_or(false) {
                name.push_str(" (required)");
            }

            let value: String = child.description.clone();

            Some(EmbedField {
                inline: value.len() <= 37,
                name,
                value,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_command_help_and_all_commands_metadata() {
        assert!(
            command_help("ping")
                .expect("ping help should exist")
                .contains("displayed latency")
        );
        assert!(command_help("nonexistent").is_none());

        let mut slash_count = 0usize;
        for cmd in Commands::get().collect(|c| c.create()) {
            assert!(
                !cmd.name.is_empty() && cmd.name.len() <= 32,
                "invalid command name {:?}",
                cmd.name
            );
            if matches!(
                cmd.kind,
                twilight_model::application::command::CommandType::ChatInput
            ) {
                slash_count += 1;
                assert!(
                    !cmd.description.is_empty() && cmd.description.chars().count() <= 100,
                    "invalid description length for slash command {}",
                    cmd.name
                );
            }
            assert!(
                cmd.options.len() <= 25,
                "too many top-level options on {}",
                cmd.name
            );
            let fields = option_fields(&cmd.options);
            assert!(fields.len() <= 25);
            let _ = parse_subcommand_menu(&cmd.options);
        }
        assert!(
            slash_count <= 25,
            "help base command menu cannot exceed 25 Discord select options (got {slash_count})"
        );
    }

    #[test]
    fn test_resolve_subcommand_paths() {
        let mut title = "settings".to_owned();
        let (desc, opts, _authority) =
            components::resolve_subcommand(&mut title, "edit", true).expect("settings edit");
        assert_eq!(title, "settings edit");
        assert!(!desc.is_empty());
        assert!(option_fields(&opts).len() <= 25);

        let mut group_title = "blacklist".to_owned();
        let (_, _, _) = components::resolve_subcommand(&mut group_title, "server", true)
            .expect("blacklist server");
        assert_eq!(group_title, "blacklist server");
        let (_, leaf_opts, _) = components::resolve_subcommand(&mut group_title, "add", true)
            .expect("blacklist server add");
        assert_eq!(group_title, "blacklist server add");
        assert_eq!(option_fields(&leaf_opts).len(), 2);

        let mut bad_title = "settings".to_owned();
        assert!(components::resolve_subcommand(&mut bad_title, "nope", true).is_err());

        let mut ai_hidden = "setup".to_owned();
        assert!(components::resolve_subcommand(&mut ai_hidden, "aichannel", false).is_err());
        let mut owner_ai_hidden = "owner".to_owned();
        assert!(components::resolve_subcommand(&mut owner_ai_hidden, "ai", false).is_err());
    }
}
