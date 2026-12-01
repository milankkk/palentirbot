use std::sync::Arc;

use eyre::{Context as _, Result};
use tokio::fs;

use crate::{
    core::{BotConfig, Context},
    util::{
        builder::MessageBuilder,
        constants::GENERAL_ISSUE,
        interaction::InteractionCommand,
        InteractionCommandExt,
    },
};

use super::SkinRemove;

pub async fn remove(
    ctx: Arc<Context>,
    command: InteractionCommand,
    args: SkinRemove,
) -> Result<()> {
    if !super::ensure_owner(&ctx, &command).await? {
        return Ok(());
    }

    command.defer(&ctx, false).await?;

    let _skin_guard = super::SKIN_MUTATION_LOCK.lock().await;
    let skin_path = BotConfig::get().paths.skins();
    let lookup_res: Result<(Option<std::ffi::OsString>, usize)> = {
        let mut skin_list = ctx.skin_list();
        skin_list.get().map(|skins| {
            (
                usize::try_from(args.index)
                    .ok()
                    .and_then(|idx| idx.checked_sub(1))
                    .and_then(|idx| skins.get(idx))
                    .cloned(),
                skins.len(),
            )
        })
    };
    let (skin_to_remove, total_len) = match lookup_res {
        Ok(res) => res,
        Err(err) => {
            let _ = command.error(&ctx, GENERAL_ISSUE).await;
            return Err(err.wrap_err("failed reading skin list"));
        }
    };

    let Some(skin) = skin_to_remove else {
        let msg = if total_len == 0 {
            "There are no skins installed to remove.".to_owned()
        } else {
            format!("Invalid skin index, must be between 1 and {total_len}")
        };
        command.error(&ctx, msg).await?;
        return Ok(());
    };

    let target = skin_path.join(&skin);
    if target.parent() != Some(skin_path.as_path()) {
        command.error(&ctx, "Invalid skin directory path.").await?;
        return Ok(());
    }
    let remove_res = fs::remove_dir_all(&target).await;
    ctx.skin_list().clear();
    drop(_skin_guard);
    if let Err(err) = remove_res {
        let _ = command.error(&ctx, GENERAL_ISSUE).await;
        return Err(err).context("failed to delete skin directory");
    }

    let content = format!("Successfully deleted skin `{}`", skin.to_string_lossy());
    command
        .update(&ctx, &MessageBuilder::new().embed(content))
        .await?;

    Ok(())
}
