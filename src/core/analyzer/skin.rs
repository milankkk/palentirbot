//! Read-only osu! skin manifest & asset resolver for the Web Replay Analyzer.
//! Supports `skin.ini` parsing, `@2x` HD sprites, subfolder font prefixes,
//! case-insensitive Linux lookup, and automatic fallback to danser's `default-skin`.

use std::{
    collections::HashMap,
    path::{Component, Path, PathBuf},
};

use serde::Serialize;

use crate::core::{web_render::url_decode_display, BotConfig, Context};

pub const DEFAULT_SKIN_ID: &str = "__default__";
const MAX_SKIN_ASSET_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Clone, Debug, Serialize)]
pub struct SkinListItem {
    pub id: String,
    pub label: String,
    pub ini_name: Option<String>,
    pub author: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct SkinAssetRef {
    pub url: String,
    pub is_2x: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct SkinGeneral {
    pub name: String,
    pub author: String,
    pub version: f64,
    pub cursor_rotate: bool,
    pub cursor_expand: bool,
    pub cursor_centre: bool,
    pub cursor_trail_rotate: bool,
    pub hit_circle_overlay_above_number: bool,
    pub allow_slider_ball_tint: bool,
    pub slider_ball_flip: bool,
}

impl Default for SkinGeneral {
    fn default() -> Self {
        Self {
            name: String::new(),
            author: String::new(),
            version: 2.7,
            cursor_rotate: true,
            cursor_expand: true,
            cursor_centre: true,
            cursor_trail_rotate: false,
            hit_circle_overlay_above_number: true,
            allow_slider_ball_tint: false,
            slider_ball_flip: true,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct SkinColours {
    pub combos: Vec<[u8; 3]>,
    pub slider_border: Option<[u8; 3]>,
    pub slider_track_override: Option<[u8; 3]>,
    pub slider_ball: Option<[u8; 3]>,
}

#[derive(Clone, Debug, Serialize)]
pub struct SkinFonts {
    pub hit_circle_prefix: String,
    pub hit_circle_overlap: i32,
}

impl Default for SkinFonts {
    fn default() -> Self {
        Self {
            hit_circle_prefix: "default".to_owned(),
            hit_circle_overlap: -2,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ParsedSkinIni {
    pub general: SkinGeneral,
    pub colours: SkinColours,
    pub fonts: SkinFonts,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct SkinSprites {
    pub hitcircle: Option<SkinAssetRef>,
    pub hitcircleoverlay: Option<SkinAssetRef>,
    pub approachcircle: Option<SkinAssetRef>,
    pub cursor: Option<SkinAssetRef>,
    pub cursormiddle: Option<SkinAssetRef>,
    pub cursortrail: Option<SkinAssetRef>,
    pub sliderb: Option<SkinAssetRef>,
    pub sliderfollowcircle: Option<SkinAssetRef>,
    pub reversearrow: Option<SkinAssetRef>,
    pub sliderscorepoint: Option<SkinAssetRef>,
    pub followpoint: Option<SkinAssetRef>,
    pub hit0: Option<SkinAssetRef>,
    pub hit50: Option<SkinAssetRef>,
    pub hit100: Option<SkinAssetRef>,
    pub hit300: Option<SkinAssetRef>,
    pub digits: HashMap<String, SkinAssetRef>,
}

#[derive(Clone, Debug, Serialize)]
pub struct SkinManifest {
    pub id: String,
    pub label: String,
    pub general: SkinGeneral,
    pub colours: SkinColours,
    pub fonts: SkinFonts,
    pub sprites: SkinSprites,
    pub sounds: HashMap<String, String>,
}

/// Strip inline `//` comments from a `skin.ini` value.
fn strip_ini_comment(v: &str) -> &str {
    match v.find("//") {
        Some(idx) => v[..idx].trim(),
        None => v.trim(),
    }
}

fn parse_ini_bool(v: &str, default: bool) -> bool {
    let s = strip_ini_comment(v);
    if s == "1" || s.eq_ignore_ascii_case("true") {
        true
    } else if s == "0" || s.eq_ignore_ascii_case("false") {
        false
    } else {
        default
    }
}

fn parse_ini_rgb(v: &str) -> Option<[u8; 3]> {
    let s = strip_ini_comment(v);
    let mut nums = s.split(',').filter_map(|p| p.trim().parse::<u8>().ok());
    let r = nums.next()?;
    let g = nums.next()?;
    let b = nums.next()?;
    Some([r, g, b])
}

/// Parse an osu! `skin.ini` file into structured gameplay visuals & font settings.
pub fn parse_skin_ini(text: &str) -> ParsedSkinIni {
    let mut out = ParsedSkinIni::default();
    let mut section = String::new();
    let mut numbered_combos: Vec<(u8, [u8; 3])> = Vec::new();

    for raw_line in text.lines() {
        let line = raw_line.trim().trim_start_matches('\u{feff}');
        if line.is_empty() || line.starts_with("//") {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim().to_ascii_lowercase();
            continue;
        }
        let Some((k_raw, v_raw)) = line.split_once(':') else {
            continue;
        };
        let key = k_raw.trim().to_ascii_lowercase();
        let val = v_raw.trim();

        match section.as_str() {
            "general" => match key.as_str() {
                "name" => out.general.name = val.to_owned(),
                "author" => out.general.author = val.to_owned(),
                "version" => {
                    let s = strip_ini_comment(val);
                    if s.eq_ignore_ascii_case("latest") {
                        out.general.version = 2.7;
                    } else if let Ok(v) = s.parse::<f64>() {
                        if v.is_finite() {
                            out.general.version = v;
                        }
                    }
                }
                "cursorrotate" => out.general.cursor_rotate = parse_ini_bool(val, true),
                "cursorexpand" => out.general.cursor_expand = parse_ini_bool(val, true),
                "cursorcentre" => out.general.cursor_centre = parse_ini_bool(val, true),
                "cursortrailrotate" => out.general.cursor_trail_rotate = parse_ini_bool(val, false),
                // Classic osu! quirk: skins frequently spell this "HitCircleOverlayAboveNumer"
                "hitcircleoverlayabovenumber" | "hitcircleoverlayabovenumer" => {
                    out.general.hit_circle_overlay_above_number = parse_ini_bool(val, true);
                }
                "allowsliderballtint" => {
                    out.general.allow_slider_ball_tint = parse_ini_bool(val, false);
                }
                "sliderballflip" => out.general.slider_ball_flip = parse_ini_bool(val, true),
                _ => {}
            },
            "colours" | "colors" => {
                if let Some(num_str) = key.strip_prefix("combo") {
                    if let Ok(idx) = num_str.parse::<u8>() {
                        if (1..=8).contains(&idx) {
                            if let Some(rgb) = parse_ini_rgb(val) {
                                numbered_combos.push((idx, rgb));
                            }
                        }
                    }
                } else if key == "sliderborder" {
                    out.colours.slider_border = parse_ini_rgb(val);
                } else if key == "slidertrackoverride" {
                    out.colours.slider_track_override = parse_ini_rgb(val);
                } else if key == "sliderball" {
                    out.colours.slider_ball = parse_ini_rgb(val);
                }
            }
            "fonts" => match key.as_str() {
                "hitcircleprefix" => {
                    let clean = strip_ini_comment(val).replace('\\', "/");
                    if !clean.is_empty() && !clean.contains("..") && !clean.starts_with('/') {
                        out.fonts.hit_circle_prefix = clean;
                    }
                }
                "hitcircleoverlap" => {
                    if let Ok(ov) = strip_ini_comment(val).parse::<i32>() {
                        out.fonts.hit_circle_overlap = ov.clamp(-64, 64);
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }

    numbered_combos.sort_by_key(|(idx, _)| *idx);
    out.colours.combos = numbered_combos.into_iter().map(|(_, rgb)| rgb).collect();
    out
}

pub fn default_skin_dir() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("OSU_DEFAULT_SKIN_DIR") {
        let p = PathBuf::from(explicit.trim());
        if p.is_dir() {
            return Some(p);
        }
    }
    let danser_dir = BotConfig::get().paths.danser();
    for anc in danser_dir.ancestors().take(4) {
        let direct = anc.join("assets").join("default-skin");
        if direct.is_dir() {
            return Some(direct);
        }
        let sibling = anc.join("danser-go").join("assets").join("default-skin");
        if sibling.is_dir() {
            return Some(sibling);
        }
    }
    None
}

fn clean_skin_label(raw_id: &str) -> String {
    url_decode_display(raw_id)
        .replace(['_', '+'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Resolve a validated skin ID to its root directory on disk.
/// Accepts either `DEFAULT_SKIN_ID` or an exact member of `ctx.skin_list()`.
pub fn resolve_skin_dir(ctx: &Context, skin_id: &str) -> Option<PathBuf> {
    if skin_id == DEFAULT_SKIN_ID {
        return default_skin_dir();
    }
    if skin_id.is_empty()
        || skin_id.len() > 140
        || skin_id.contains('/')
        || skin_id.contains('\\')
        || skin_id.contains("..")
        || skin_id.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return None;
    }
    let allowed = {
        let mut guard = ctx.skin_list();
        guard
            .get()
            .ok()
            .is_some_and(|list| list.iter().any(|os| os.to_string_lossy() == skin_id))
    };
    if !allowed {
        return None;
    }
    let dir = BotConfig::get().paths.skins().join(skin_id);
    dir.is_dir().then_some(dir)
}

/// Case-insensitive safe relative path lookup inside `root`.
/// Returns the matched relative path (using actual on-disk casing and `/` separators) if found.
fn find_file_case_insensitive(root: &Path, rel: &str) -> Option<(PathBuf, String)> {
    let clean = rel.trim().replace('\\', "/");
    if clean.is_empty()
        || clean.len() > 180
        || clean.starts_with('/')
        || clean.contains("..")
        || clean.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return None;
    }
    let mut cur = root.to_path_buf();
    let mut matched_parts: Vec<String> = Vec::new();
    for seg in clean.split('/').filter(|s| !s.is_empty()) {
        if seg == "." || seg == ".." {
            return None;
        }
        let direct = cur.join(seg);
        if direct.exists() {
            cur = direct;
            matched_parts.push(seg.to_owned());
            continue;
        }
        let target_lower = seg.to_ascii_lowercase();
        let entries = std::fs::read_dir(&cur).ok()?;
        let mut found: Option<(PathBuf, String)> = None;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.to_ascii_lowercase() == target_lower {
                found = Some((entry.path(), name));
                break;
            }
        }
        let (next_path, actual_name) = found?;
        cur = next_path;
        matched_parts.push(actual_name);
    }

    if !cur.is_file() {
        return None;
    }
    let canon_root = std::fs::canonicalize(root).ok()?;
    let canon_file = std::fs::canonicalize(&cur).ok()?;
    if !canon_file.starts_with(&canon_root) {
        return None;
    }
    Some((canon_file, matched_parts.join("/")))
}

fn is_allowed_asset_ext(path: &Path) -> Option<&'static str> {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("png") => Some("image/png"),
        Some("jpg" | "jpeg") => Some("image/jpeg"),
        Some("webp") => Some("image/webp"),
        Some("wav") => Some("audio/wav"),
        Some("ogg") => Some("audio/ogg"),
        Some("mp3") => Some("audio/mpeg"),
        _ => None,
    }
}

pub fn percent_encode_query_value(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 12);
    for &b in s.as_bytes() {
        let safe = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
        if safe {
            out.push(b as char);
        } else {
            out.push('%');
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

pub fn percent_decode_query_value(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_owned())
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn get_query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k == key {
            return Some(percent_decode_query_value(v));
        }
    }
    None
}

fn make_asset_url(skin_id: &str, rel_file: &str) -> String {
    format!(
        "/api/analyzer/skin-asset?skin={}&file={}",
        percent_encode_query_value(skin_id),
        percent_encode_query_value(rel_file),
    )
}

fn resolve_sprite_in_dir(
    dir: &Path,
    skin_id: &str,
    candidates: &[&str],
) -> Option<SkinAssetRef> {
    for stem in candidates {
        let name_2x = format!("{stem}@2x.png");
        if let Some((_, rel)) = find_file_case_insensitive(dir, &name_2x) {
            return Some(SkinAssetRef {
                url: make_asset_url(skin_id, &rel),
                is_2x: true,
            });
        }
        let name_1x = format!("{stem}.png");
        if let Some((_, rel)) = find_file_case_insensitive(dir, &name_1x) {
            return Some(SkinAssetRef {
                url: make_asset_url(skin_id, &rel),
                is_2x: false,
            });
        }
    }
    None
}

fn resolve_sprite(
    skin_dir: &Path,
    skin_id: &str,
    fallback_dir: Option<&Path>,
    candidates: &[&str],
    allow_fallback: bool,
) -> Option<SkinAssetRef> {
    if let Some(found) = resolve_sprite_in_dir(skin_dir, skin_id, candidates) {
        return Some(found);
    }
    if allow_fallback && skin_id != DEFAULT_SKIN_ID {
        if let Some(fb) = fallback_dir {
            return resolve_sprite_in_dir(fb, DEFAULT_SKIN_ID, candidates);
        }
    }
    None
}

fn resolve_sound_in_dir(dir: &Path, skin_id: &str, stem: &str) -> Option<String> {
    for ext in ["wav", "ogg", "mp3"] {
        let name = format!("{stem}.{ext}");
        if let Some((_, rel)) = find_file_case_insensitive(dir, &name) {
            return Some(make_asset_url(skin_id, &rel));
        }
    }
    None
}

fn resolve_sound(
    skin_dir: &Path,
    skin_id: &str,
    fallback_dir: Option<&Path>,
    stem: &str,
) -> Option<String> {
    if let Some(found) = resolve_sound_in_dir(skin_dir, skin_id, stem) {
        return Some(found);
    }
    if skin_id != DEFAULT_SKIN_ID {
        if let Some(fb) = fallback_dir {
            return resolve_sound_in_dir(fb, DEFAULT_SKIN_ID, stem);
        }
    }
    None
}

fn read_skin_ini_from_dir(dir: &Path) -> ParsedSkinIni {
    let Some((ini_path, _)) = find_file_case_insensitive(dir, "skin.ini") else {
        return ParsedSkinIni::default();
    };
    let Ok(bytes) = std::fs::read(&ini_path) else {
        return ParsedSkinIni::default();
    };
    let text = String::from_utf8_lossy(&bytes);
    parse_skin_ini(&text)
}

static SKIN_LIST_CACHE: std::sync::LazyLock<std::sync::RwLock<Option<Vec<SkinListItem>>>> =
    std::sync::LazyLock::new(|| std::sync::RwLock::new(None));
static SKIN_MANIFEST_CACHE: std::sync::LazyLock<std::sync::RwLock<HashMap<String, SkinManifest>>> =
    std::sync::LazyLock::new(|| std::sync::RwLock::new(HashMap::new()));

/// Invalidate cached analyzer skin listings & manifests (called when skins are added/removed).
pub fn clear_skin_caches() {
    if let Ok(mut guard) = SKIN_LIST_CACHE.write() {
        *guard = None;
    }
    if let Ok(mut guard) = SKIN_MANIFEST_CACHE.write() {
        guard.clear();
    }
}

/// Return the list of selectable skins for the Replay Analyzer (cached in memory).
pub async fn list_installed_skins_async(ctx: &Context) -> Vec<SkinListItem> {
    if let Ok(guard) = SKIN_LIST_CACHE.read() {
        if let Some(ref cached) = *guard {
            return cached.clone();
        }
    }

    let raw_ids: Vec<String> = {
        let mut guard = ctx.skin_list();
        match guard.get() {
            Ok(list) => list
                .iter()
                .filter_map(|os| {
                    let s = os.to_string_lossy().into_owned();
                    (!s.is_empty() && s.len() <= 140).then_some(s)
                })
                .collect(),
            Err(_) => Vec::new(),
        }
    };

    let built = tokio::task::spawn_blocking(move || {
        let mut out = Vec::new();
        let skins_root = BotConfig::get().paths.skins();

        if default_skin_dir().is_some() {
            out.push(SkinListItem {
                id: DEFAULT_SKIN_ID.to_owned(),
                label: "osu! Default".to_owned(),
                ini_name: Some("osu! Default".to_owned()),
                author: Some("osu!".to_owned()),
            });
        }

        for id in raw_ids {
            let dir = skins_root.join(&id);
            let ini = read_skin_ini_from_dir(&dir);
            let label = clean_skin_label(&id);
            let ini_name = {
                let cleaned: String = ini.general.name.split_whitespace().collect::<Vec<_>>().join(" ");
                (!cleaned.is_empty()).then_some(cleaned)
            };
            let author =
                (!ini.general.author.trim().is_empty()).then(|| ini.general.author.trim().to_owned());
            out.push(SkinListItem {
                id,
                label,
                ini_name,
                author,
            });
        }
        out
    })
    .await
    .unwrap_or_default();

    if let Ok(mut guard) = SKIN_LIST_CACHE.write() {
        *guard = Some(built.clone());
    }
    built
}

/// Build (or return cached) resolved sprite + hitsound + `skin.ini` manifest for a single skin.
pub async fn build_skin_manifest_async(ctx: &Context, skin_id: &str) -> Result<SkinManifest, String> {
    if let Ok(guard) = SKIN_MANIFEST_CACHE.read() {
        if let Some(cached) = guard.get(skin_id) {
            return Ok(cached.clone());
        }
    }

    let skin_dir = resolve_skin_dir(ctx, skin_id)
        .ok_or_else(|| "Selected skin was not found.".to_owned())?;
    let skin_id_owned = skin_id.to_owned();
    let manifest = tokio::task::spawn_blocking(move || {
        build_skin_manifest_from_dir(&skin_dir, &skin_id_owned)
    })
    .await
    .map_err(|_| "Failed building skin manifest.".to_owned())?;

    if let Ok(mut guard) = SKIN_MANIFEST_CACHE.write() {
        if guard.len() >= 128 {
            guard.clear();
        }
        guard.insert(skin_id.to_owned(), manifest.clone());
    }
    Ok(manifest)
}

fn build_skin_manifest_from_dir(skin_dir: &Path, skin_id: &str) -> SkinManifest {
    let fb_owned = default_skin_dir();
    let fb = fb_owned.as_deref();
    let ini = read_skin_ini_from_dir(skin_dir);

    let has_custom_cursor = resolve_sprite_in_dir(skin_dir, skin_id, &["cursor"]).is_some();

    let mut digits: HashMap<String, SkinAssetRef> = HashMap::new();
    let prefix = ini.fonts.hit_circle_prefix.trim_end_matches('/');
    for d in 0..=9u8 {
        let pref_stem = format!("{prefix}-{d}");
        let def_stem = format!("default-{d}");
        let asset = resolve_sprite_in_dir(skin_dir, skin_id, &[&pref_stem])
            .or_else(|| {
                if prefix != "default" {
                    resolve_sprite_in_dir(skin_dir, skin_id, &[&def_stem])
                } else {
                    None
                }
            })
            .or_else(|| {
                if skin_id != DEFAULT_SKIN_ID {
                    fb.and_then(|f| resolve_sprite_in_dir(f, DEFAULT_SKIN_ID, &[&def_stem]))
                } else {
                    None
                }
            });
        if let Some(a) = asset {
            digits.insert(d.to_string(), a);
        }
    }

    let sprites = SkinSprites {
        hitcircle: resolve_sprite(skin_dir, skin_id, fb, &["hitcircle"], true),
        hitcircleoverlay: resolve_sprite(skin_dir, skin_id, fb, &["hitcircleoverlay"], true),
        approachcircle: resolve_sprite(skin_dir, skin_id, fb, &["approachcircle"], true),
        cursor: resolve_sprite(skin_dir, skin_id, fb, &["cursor"], true),
        // In osu!, `cursormiddle` is ONLY inherited from default skin if `cursor` itself wasn't skinned.
        cursormiddle: resolve_sprite(skin_dir, skin_id, fb, &["cursormiddle"], !has_custom_cursor),
        cursortrail: resolve_sprite(skin_dir, skin_id, fb, &["cursortrail"], true),
        sliderb: resolve_sprite(skin_dir, skin_id, fb, &["sliderb0", "sliderb", "sliderb-0"], true),
        sliderfollowcircle: resolve_sprite(
            skin_dir,
            skin_id,
            fb,
            &["sliderfollowcircle", "sliderfollowcircle-0"],
            true,
        ),
        reversearrow: resolve_sprite(skin_dir, skin_id, fb, &["reversearrow"], true),
        sliderscorepoint: resolve_sprite(skin_dir, skin_id, fb, &["sliderscorepoint"], true),
        followpoint: resolve_sprite(skin_dir, skin_id, fb, &["followpoint", "followpoint-0"], true),
        hit0: resolve_sprite(skin_dir, skin_id, fb, &["hit0", "hit0-0"], true),
        hit50: resolve_sprite(skin_dir, skin_id, fb, &["hit50", "hit50-0"], true),
        hit100: resolve_sprite(skin_dir, skin_id, fb, &["hit100", "hit100-0"], true),
        hit300: resolve_sprite(skin_dir, skin_id, fb, &["hit300", "hit300-0"], true),
        digits,
    };

    let mut sounds: HashMap<String, String> = HashMap::new();
    for set in ["normal", "soft", "drum"] {
        for kind in ["hitnormal", "hitwhistle", "hitfinish", "hitclap", "slidertick"] {
            let key = format!("{set}-{kind}");
            if let Some(url) = resolve_sound(skin_dir, skin_id, fb, &key) {
                sounds.insert(key, url);
            }
        }
    }
    if let Some(url) = resolve_sound(skin_dir, skin_id, fb, "combobreak") {
        sounds.insert("combobreak".to_owned(), url);
    }

    let label = if skin_id == DEFAULT_SKIN_ID {
        "osu! Default".to_owned()
    } else {
        clean_skin_label(skin_id)
    };

    SkinManifest {
        id: skin_id.to_owned(),
        label,
        general: ini.general,
        colours: ini.colours,
        fonts: ini.fonts,
        sprites,
        sounds,
    }
}

/// Safely read a single sprite or hitsound file from a validated skin directory.
pub async fn read_skin_asset(
    ctx: &Context,
    skin_id: &str,
    rel_file: &str,
) -> Result<(&'static str, Vec<u8>), (u16, &'static str)> {
    let skin_dir = resolve_skin_dir(ctx, skin_id).ok_or((404, "Skin not found"))?;

    // Strict structural check before filesystem access
    let clean = rel_file.trim().replace('\\', "/");
    if clean.is_empty() || clean.len() > 180 || clean.starts_with('/') {
        return Err((400, "Invalid asset path"));
    }
    for comp in Path::new(&clean).components() {
        if !matches!(comp, Component::Normal(_)) {
            return Err((400, "Invalid asset path"));
        }
    }

    let (canon_path, _) = tokio::task::spawn_blocking(move || find_file_case_insensitive(&skin_dir, &clean))
        .await
        .ok()
        .flatten()
        .ok_or((404, "Skin asset not found"))?;
    let content_type = is_allowed_asset_ext(&canon_path).ok_or((403, "Disallowed file type"))?;

    let meta = tokio::fs::metadata(&canon_path)
        .await
        .map_err(|_| (404, "Skin asset unavailable"))?;
    if !meta.is_file() {
        return Err((404, "Skin asset unavailable"));
    }
    if meta.len() > MAX_SKIN_ASSET_BYTES {
        return Err((413, "Skin asset too large"));
    }

    let bytes = tokio::fs::read(&canon_path)
        .await
        .map_err(|_| (404, "Failed to read skin asset"))?;
    Ok((content_type, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_skin_ini_comments_and_quirks() {
        let sample = r"
[General]
Name: Test Skin
Author: AuthorX
Version: latest
CursorRotate: 0 // off
CursorExpand: 0
CursorCentre: 1
HitCircleOverlayAboveNumer: 0
AllowSliderBallTint: 1
SliderBallFlip: 0

[Colours]
Combo2: 40, 101, 226 // #2865E2
Combo1: 216, 0, 0 // #D80000
SliderBorder: 150, 150, 150 // grey
SliderTrackOverride: 5, 5, 12

[Fonts]
HitCirclePrefix: FONTS\DEFAULT\default
HitCircleOverlap: 6
";
        let ini = parse_skin_ini(sample);
        assert_eq!(ini.general.name, "Test Skin");
        assert!(!ini.general.cursor_rotate);
        assert!(!ini.general.cursor_expand);
        assert!(ini.general.cursor_centre);
        assert!(!ini.general.hit_circle_overlay_above_number);
        assert!(ini.general.allow_slider_ball_tint);
        assert!(!ini.general.slider_ball_flip);
        assert_eq!(ini.colours.combos, vec![[216, 0, 0], [40, 101, 226]]);
        assert_eq!(ini.colours.slider_border, Some([150, 150, 150]));
        assert_eq!(ini.colours.slider_track_override, Some([5, 5, 12]));
        assert_eq!(ini.fonts.hit_circle_prefix, "FONTS/DEFAULT/default");
        assert_eq!(ini.fonts.hit_circle_overlap, 6);
    }

    #[test]
    fn test_query_roundtrip_special_skin_names() {
        for raw in [
            "Andros%202020-07-08",
            "%E2%80%B9%E2%82%9B%C2%A5%E1%B5%A5%E2%80%BA+Spodai+%E3%80%8ASpodai%E3%80%8B",
            "FONTS/DEFAULT/default-0@2x.png",
        ] {
            let enc = percent_encode_query_value(raw);
            assert_eq!(percent_decode_query_value(&enc), raw);
        }
    }

    #[test]
    fn test_asset_extension_allowlist() {
        assert_eq!(is_allowed_asset_ext(Path::new("hitcircle@2x.PNG")), Some("image/png"));
        assert_eq!(is_allowed_asset_ext(Path::new("normal-hitnormal.wav")), Some("audio/wav"));
        assert_eq!(is_allowed_asset_ext(Path::new("combobreak.mp3")), Some("audio/mpeg"));
        assert_eq!(is_allowed_asset_ext(Path::new("soft-hitclap.ogg")), Some("audio/ogg"));
        assert_eq!(is_allowed_asset_ext(Path::new("skin.ini")), None);
        assert_eq!(is_allowed_asset_ext(Path::new("payload.js")), None);
    }
}
