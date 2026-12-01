use std::sync::Arc;

use eyre::Result;
use tokio::fs;

use crate::{
    core::{settings::DanserSettings, Context},
    util::{
        builder::MessageBuilder, interaction::InteractionCommand, Authored, InteractionCommandExt,
    },
};

use super::{
    default_settings_path, lock_user_settings, save_user_settings, user_settings_path,
    SettingsConfirm, SettingsDefault,
};

pub async fn default(
    ctx: Arc<Context>,
    command: InteractionCommand,
    args: SettingsDefault,
) -> Result<()> {
    if matches!(args.confirm, SettingsConfirm::Cancel) {
        let content = "Restoring default settings was cancelled.\n\
            Be sure to confirm if you want to overwrite your current settings with default values.";

        let builder = MessageBuilder::new().embed(content);
        command.callback(&ctx, builder, true).await?;

        return Ok(());
    }

    let author = command.user_id()?;
    let from = default_settings_path();

    let bytes = match fs::read(&from).await {
        Ok(b) => b,
        Err(_) => {
            let _ = command
                .error_callback(&ctx, "Could not find default settings", false)
                .await;

            bail!("No default settings found at {from:?}");
        }
    };
    let mut settings: DanserSettings = match serde_json::from_slice(&bytes) {
        Ok(s) => s,
        Err(err) => {
            let _ = command
                .error_callback(&ctx, "Default settings file is invalid JSON", false)
                .await;
            return Err(eyre::Report::from(err).wrap_err("failed to parse default.json"));
        }
    };

    let is_linked = ctx
        .psql()
        .get_linked_osu_user(author)
        .await
        .ok()
        .flatten()
        .is_some();
    settings.clamp_render_quality(is_linked);

    let user_lock = lock_user_settings(author).await;
    let _user_guard = user_lock.lock().await;
    let to = user_settings_path(author);
    if let Err(err) = save_user_settings(&to, &settings).await {
        let _ = command
            .error_callback(&ctx, "Failed to set default values", false)
            .await;

        return Err(err.wrap_err(format!("failed to restore default settings for {author}")));
    }

    let builder = MessageBuilder::new().embed("Successfully restored default settings!");
    command.callback(&ctx, builder, false).await?;

    Ok(())
}
