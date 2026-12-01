use eyre::{Context, Report, Result};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

use crate::{
    core::{replay_queue::process::extract_zip_safely, BotConfig, Context as TwilightContext},
    custom_client::MAX_SKIN_BYTES,
    util::{
        builder::MessageBuilder,
        constants::GENERAL_ISSUE,
        interaction::InteractionCommand,
        ssrf::validate_and_resolve_url,
        str::percent_decode_utf8,
        InteractionCommandExt,
    },
};

use super::SkinAdd;

static FLATTEN_SEQ: AtomicU64 = AtomicU64::new(1);

pub(crate) fn sanitize_skin_dir_name(raw: &str) -> String {
    let decoded = percent_decode_utf8(raw.trim());
    let lower = decoded.to_ascii_lowercase();
    let stripped = if lower.ends_with(".osk") || lower.ends_with(".zip") {
        &decoded[..decoded.len() - 4]
    } else {
        decoded.as_str()
    };

    let mut cleaned: String = stripped
        .chars()
        .map(|c| {
            if c.is_control()
                || matches!(
                    c,
                    '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\0'
                )
            {
                '_'
            } else {
                c
            }
        })
        .collect();

    while cleaned.contains("..") {
        cleaned = cleaned.replace("..", "_");
    }

    let trimmed = cleaned.trim_matches(|c: char| c.is_whitespace() || c == '.' || c == '_');
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return "skin".to_owned();
    }

    let mut byte_end = trimmed.len().min(80);
    while byte_end > 0 && !trimmed.is_char_boundary(byte_end) {
        byte_end -= 1;
    }
    let clamped = &trimmed[..byte_end];
    let final_trimmed = clamped.trim_matches(|c: char| c.is_whitespace() || c == '.' || c == '_');
    if final_trimmed.is_empty() || final_trimmed == "." || final_trimmed == ".." {
        "skin".to_owned()
    } else {
        final_trimmed.to_owned()
    }
}

pub async fn add(
    ctx: Arc<TwilightContext>,
    command: InteractionCommand,
    args: SkinAdd,
) -> Result<()> {
    if !super::ensure_owner(&ctx, &command).await? {
        return Ok(());
    }

    let SkinAdd { skin, url } = args;

    let (bytes, filename) = match (skin, url) {
        (Some(skin), None) => {
            if !matches!(skin.filename.rsplit('.').next(), Some(ext) if ext.eq_ignore_ascii_case("osk")) {
                let content = "The attachment must be a .osk file!";
                command.error_callback(&ctx, content, true).await?;
                return Ok(());
            }
            if skin.size == 0 || skin.size > MAX_SKIN_BYTES as u64 {
                let content = format!(
                    "The `.osk` attachment must be between 1 byte and {} MB.",
                    MAX_SKIN_BYTES / (1024 * 1024)
                );
                command.error_callback(&ctx, content, true).await?;
                return Ok(());
            }
            let filename = sanitize_skin_dir_name(&skin.filename);
            let builder = MessageBuilder::new().embed("Downloading...");
            command.callback(&ctx, builder, false).await?;
            let bytes = match ctx
                .client()
                .get_discord_attachment_limited(&skin, MAX_SKIN_BYTES)
                .await
            {
                Ok(bytes) => bytes,
                Err(err) => {
                    let _ = command.error(&ctx, "Failed to download attachment").await;
                    return Err(err.wrap_err("failed to download skin attachment"));
                }
            };
            (bytes, filename)
        }
        (None, Some(url)) => {
            command.defer(&ctx, false).await?;

            let target = match validate_and_resolve_url(&url).await {
                Ok(t) => t,
                Err(err) => {
                    command
                        .error(&ctx, format!("Invalid or disallowed URL: {err}"))
                        .await?;
                    return Ok(());
                }
            };

            if !target.url.path().to_ascii_lowercase().ends_with(".osk") {
                command
                    .error(&ctx, "The URL must point to a .osk file!")
                    .await?;
                return Ok(());
            }

            let builder = MessageBuilder::new().embed("Downloading from URL...");
            command.update(&ctx, &builder).await?;

            let bytes = match ctx.client().get_skin_from_url(&url).await {
                Ok(b) => b,
                Err(err) => {
                    let _ = command.error(&ctx, "Failed to download from URL").await;
                    return Err(err.wrap_err("failed to download skin from url"));
                }
            };

            let raw_filename = target
                .url
                .path_segments()
                .and_then(|mut segs| segs.next_back())
                .unwrap_or("skin");
            let filename = sanitize_skin_dir_name(raw_filename);

            (bytes, filename)
        }
        (Some(_), Some(_)) => {
            command
                .error_callback(&ctx, "Provide either a file or a URL, not both!", true)
                .await?;
            return Ok(());
        }
        (None, None) => {
            command
                .error_callback(&ctx, "Provide either a .osk file or a direct URL!", true)
                .await?;
            return Ok(());
        }
    };

    let mut builder = MessageBuilder::new().embed("Extracting...");
    command.update(&ctx, &builder).await?;

    let skins_root = BotConfig::get().paths.skins();

    const MAX_UNCOMPRESSED_SKIN_BYTES: u64 = 512 * 1024 * 1024; // 512 MB
    const MAX_SKIN_ENTRIES: usize = 5_000;
    let staging_seq = FLATTEN_SEQ.fetch_add(1, Ordering::Relaxed);
    let staging_dir = skins_root.join(format!(".tmp_skin_{staging_seq}"));
    let staging_dir_clone = staging_dir.clone();
    let skins_root_clone = skins_root.clone();
    let extract_res = tokio::task::spawn_blocking(move || -> Result<bool, Report> {
        extract_zip_safely(
            &bytes,
            &staging_dir_clone,
            MAX_UNCOMPRESSED_SKIN_BYTES,
            MAX_SKIN_ENTRIES,
            None,
        )?;

        let mut skin_ini_path = staging_dir_clone.clone();
        skin_ini_path.push("skin.ini");

        if !(case_insensitive_exists(&skin_ini_path)?
            || move_directory(&skins_root_clone, &staging_dir_clone)?)
        {
            if staging_dir_clone.parent() == Some(skins_root_clone.as_path()) {
                fs::remove_dir_all(&staging_dir_clone).with_context(|| {
                    format!(
                        "failed to remove staging directory after failing to assure skin.ini for {staging_dir_clone:?}"
                    )
                })?;
            }
            return Ok(false);
        }

        Ok(true)
    })
    .await;

    if !matches!(extract_res, Ok(Ok(true))) && staging_dir.parent() == Some(skins_root.as_path()) {
        let _ = tokio::fs::remove_dir_all(&staging_dir).await;
    }

    match extract_res {
        Ok(Ok(true)) => {}
        Ok(Ok(false)) => {
            let content = "There was an error getting the folder containing the skin elements! \
                Try re-exporting the skin!";
            command.error(&ctx, content).await?;
            return Ok(());
        }
        Ok(Err(err)) => {
            let _ = command.error(&ctx, err.to_string()).await;
            return Err(err);
        }
        Err(err) => {
            let _ = command.error(&ctx, GENERAL_ISSUE).await;
            return Err(Report::from(err).wrap_err("extraction task panicked"));
        }
    }

    // Serialize target name allocation, atomic move into place, and skin cache refresh.
    let _skin_guard = super::SKIN_MUTATION_LOCK.lock().await;
    let existing_lower_res: Result<std::collections::HashSet<String>> = {
        let mut skin_list = ctx.skin_list();
        skin_list.get().map(|skins| {
            skins
                .iter()
                .map(|s| s.to_string_lossy().to_ascii_lowercase())
                .collect()
        })
    };
    let existing_lower = match existing_lower_res {
        Ok(set) => set,
        Err(err) => {
            let _ = tokio::fs::remove_dir_all(&staging_dir).await;
            let _ = command.error(&ctx, GENERAL_ISSUE).await;
            return Err(err.wrap_err("failed reading installed skin list"));
        }
    };

    let target_name = if !existing_lower.contains(&filename.to_ascii_lowercase())
        && !tokio::fs::try_exists(skins_root.join(&filename))
            .await
            .unwrap_or(false)
    {
        filename.clone()
    } else {
        let mut suffix = 1usize;
        loop {
            let candidate = format!("{filename}_{suffix}");
            if !existing_lower.contains(&candidate.to_ascii_lowercase())
                && !tokio::fs::try_exists(skins_root.join(&candidate))
                    .await
                    .unwrap_or(false)
            {
                break candidate;
            }
            suffix += 1;
        }
    };
    let skin_file = skins_root.join(&target_name);
    if skin_file.parent() != Some(skins_root.as_path()) {
        let _ = tokio::fs::remove_dir_all(&staging_dir).await;
        let _ = command.error(&ctx, "Invalid target skin directory.").await;
        eyre::bail!("resolved skin path {:?} escapes {:?}", skin_file, skins_root);
    }
    if let Err(err) = tokio::fs::rename(&staging_dir, &skin_file).await {
        let _ = tokio::fs::remove_dir_all(&staging_dir).await;
        let _ = command.error(&ctx, GENERAL_ISSUE).await;
        return Err(Report::from(err).wrap_err(format!(
            "failed moving validated skin from {staging_dir:?} to {skin_file:?}"
        )));
    }

    // Reset the skin list cache and look up the exact sorted 1-based index
    ctx.skin_list().clear();
    let idx = {
        let mut skin_list = ctx.skin_list();
        skin_list.get().ok().and_then(|skins| {
            skins
                .iter()
                .position(|s| s.to_string_lossy().eq_ignore_ascii_case(&target_name))
                .map(|i| i + 1)
        })
    };
    drop(_skin_guard);

    let content = match idx {
        Some(i) => format!("Added skin `{target_name}` to list at index `{i}`"),
        None => format!("Added skin `{target_name}` to list"),
    };
    builder = builder.embed(content);
    command.update(&ctx, &builder).await?;

    Ok(())
}

fn move_directory(skins_root: &Path, to: &Path) -> Result<bool> {
    let entries = fs::read_dir(to).with_context(|| format!("failed to read directory at {to:?}"))?;

    let mut inner_dir: Option<PathBuf> = None;
    for res in entries {
        let entry = res.with_context(|| format!("failed to read entry of directory at {to:?}"))?;
        let name = entry.file_name();
        let lossy = name.to_string_lossy();
        if lossy == "__MACOSX" || lossy.starts_with('.') {
            continue;
        }
        let path = entry.path();
        if path.is_dir() && case_insensitive_exists(path.join("skin.ini"))? {
            inner_dir = Some(path);
            break;
        }
    }

    let Some(from) = inner_dir else {
        return Ok(false);
    };

    let seq = FLATTEN_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_dir = skins_root.join(format!(".flatten_tmp_{seq}"));
    fs::rename(&from, &tmp_dir)
        .with_context(|| format!("failed to move {from:?} to temp flatten path {tmp_dir:?}"))?;

    if let Err(err) = fs::remove_dir_all(to) {
        let _ = fs::rename(&tmp_dir, &from);
        return Err(err).with_context(|| format!("failed to remove outer directory at {to:?}"));
    }

    if let Err(err) = fs::rename(&tmp_dir, to) {
        let _ = fs::remove_dir_all(&tmp_dir);
        return Err(err).with_context(|| format!("failed to rename {tmp_dir:?} into {to:?}"));
    }

    case_insensitive_exists(to.join("skin.ini"))
}

fn case_insensitive_exists(path_with_file: impl AsRef<Path>) -> Result<bool> {
    let path_with_file = path_with_file.as_ref();

    // remove skin.ini from path
    let path = match path_with_file.ancestors().nth(1) {
        Some(path) => path,
        None => return Ok(false),
    };

    let file_name_as_lower = match path_with_file.file_name() {
        Some(name) => name.to_ascii_lowercase(),
        None => return Ok(false),
    };

    let folder =
        fs::read_dir(path).with_context(|| format!("failed to read directory at {path:?}"))?;

    for res in folder {
        let mut entry_as_lower = res
            .with_context(|| format!("failed to read entry of directory at {path:?}"))?
            .file_name();

        entry_as_lower.make_ascii_lowercase();

        if file_name_as_lower == entry_as_lower {
            return Ok(true);
        }
    }

    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::sanitize_skin_dir_name;

    #[test]
    fn test_sanitize_skin_dir_name() {
        assert_eq!(sanitize_skin_dir_name("...osk"), "skin");
        assert_eq!(sanitize_skin_dir_name("..osk"), "skin");
        assert_eq!(
            sanitize_skin_dir_name("My%20Custom%20Skin.osk"),
            "My Custom Skin"
        );
        assert_eq!(
            sanitize_skin_dir_name("../../etc/passwd.osk"),
            "etc_passwd"
        );
        assert_eq!(sanitize_skin_dir_name("clean_skin.ZIP"), "clean_skin");
    }
}
