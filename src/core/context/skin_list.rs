use std::{ffi::OsString, fs};

use eyre::{Context as _, Result};

use crate::core::BotConfig;

/// Cache skin names to avoid IO interactions
#[derive(Default)]
pub struct SkinList {
    skins: Option<Vec<OsString>>,
}

impl SkinList {
    pub fn get(&mut self) -> Result<&[OsString]> {
        if let Some(ref skins) = self.skins {
            return Ok(skins);
        }

        let path = BotConfig::get().paths.skins();

        let mut skins = fs::read_dir(&path)
            .context("failed to read skins folder")?
            .filter_map(|res| match res {
                Ok(entry) => {
                    let is_dir = entry.file_type().is_ok_and(|ft| ft.is_dir());
                    let name = entry.file_name();
                    let hidden = name.to_string_lossy().starts_with('.');
                    (is_dir && !hidden).then_some(Ok(name))
                }
                Err(err) => Some(Err(err)),
            })
            .collect::<Result<Vec<_>, _>>()
            .context("failed to read entry of skins folder")?;

        skins.sort_unstable_by(|a, b| {
            a.as_encoded_bytes()
                .iter()
                .map(u8::to_ascii_lowercase)
                .cmp(b.as_encoded_bytes().iter().map(u8::to_ascii_lowercase))
        });

        info!("Repopulated skin list cache");

        Ok(self.skins.insert(skins))
    }

    pub fn clear(&mut self) {
        self.skins = None;
        #[cfg(feature = "web")]
        palentir_web_api::clear_skin_caches();

        info!("Cleared skin list cache");
    }
}
