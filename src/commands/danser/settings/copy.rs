use std::sync::Arc;

use eyre::Result;
use tokio::fs;

use crate::{
    core::{Context, settings::DanserSettings},
    util::{
        Authored, InteractionCommandExt, builder::MessageBuilder, interaction::InteractionCommand,
    },
};

use super::{
    SettingsCopy, default_settings_path, lock_user_settings, rewrite_current_skin_path,
    save_user_settings, user_settings_path,
};

pub async fn copy(
    ctx: Arc<Context>,
    command: InteractionCommand,
    args: SettingsCopy,
) -> Result<()> {
    let author = command.user_id()?;
    let SettingsCopy { user } = args;

    if author == user {
        command.error_callback(&ctx, ":clown:", false).await?;

        return Ok(());
    }

    let from = user_settings_path(user);
    if !fs::try_exists(&from).await.unwrap_or(false) {
        command
            .error_callback(
                &ctx,
                "That user has not configured their settings yet",
                false,
            )
            .await?;

        return Ok(());
    }

    // Acquire both per-user locks in deterministic ID order to prevent deadlocks.
    let (first_id, second_id) = if author.get() < user.get() {
        (author, user)
    } else {
        (user, author)
    };
    let first_lock = lock_user_settings(first_id).await;
    let second_lock = lock_user_settings(second_id).await;
    let _first_guard = first_lock.lock().await;
    let _second_guard = second_lock.lock().await;

    let default_bytes = match fs::read(default_settings_path()).await {
        Ok(b) => b,
        Err(err) => {
            let _ = command
                .error_callback(&ctx, "Could not load default settings", false)
                .await;
            return Err(eyre::Report::from(err).wrap_err("failed to read default.json for copy"));
        }
    };
    let mut merged: DanserSettings = match serde_json::from_slice(&default_bytes) {
        Ok(s) => s,
        Err(err) => {
            let _ = command
                .error_callback(&ctx, "Could not parse default settings", false)
                .await;
            return Err(eyre::Report::from(err).wrap_err("failed to parse default.json for copy"));
        }
    };

    let source_bytes = match fs::read(&from).await {
        Ok(b) => b,
        Err(err) => {
            let _ = command
                .error_callback(&ctx, "Failed to read that user's settings file", false)
                .await;
            return Err(
                eyre::Report::from(err).wrap_err(format!("failed to read settings from {user}"))
            );
        }
    };
    let mut source: DanserSettings = match serde_json::from_slice(&source_bytes) {
        Ok(s) => s,
        Err(err) => {
            let _ = command
                .error_callback(&ctx, "That user's settings file is invalid JSON", false)
                .await;
            return Err(
                eyre::Report::from(err).wrap_err(format!("failed to parse settings from {user}"))
            );
        }
    };

    source.normalize_current_skin();
    let copied_skin = source.skin.current_skin.clone();
    let copied_quality = source.current_render_quality();
    let copied_motion_blur = source.recording.motion_blur.enabled;
    merged.merge_sanitized_user_settings(source);
    if !copied_skin.is_empty() {
        rewrite_current_skin_path(&mut merged, &copied_skin);
    }
    merged.recording.motion_blur.enabled = copied_motion_blur;
    merged.apply_render_quality(copied_quality);

    let is_linked = ctx
        .psql()
        .get_linked_osu_user(author)
        .await
        .ok()
        .flatten()
        .is_some();
    merged.clamp_render_quality(is_linked);

    let to = user_settings_path(author);
    if let Err(err) = save_user_settings(&to, &merged).await {
        let _ = command
            .error_callback(&ctx, "Failed to copy the settings file", false)
            .await;

        return Err(err.wrap_err(format!("failed to copy settings from {user} for {author}")));
    }

    let builder = MessageBuilder::new().embed("Successfully copied settings!");
    command.callback(&ctx, builder, false).await?;

    Ok(())
}
