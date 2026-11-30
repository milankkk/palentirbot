//! HTTP API handlers for the Web Replay Analyzer and Web Miss Analyzer.
//! Served on `127.0.0.1:5556` under `/api/analyzer/*`.

use serde::{Deserialize, Serialize};

use crate::{
    commands::danser::render_score::parse_osu_score_ref,
    core::{
        analyzer::{
            analyze_osr_bytes, analyze_score_ref, get_cached_session, is_valid_session_id,
            skin::{
                build_skin_manifest_async, get_query_param, list_installed_skins_async,
                read_skin_asset,
            },
            AnalysisPayload,
        },
        web_auth::passes_same_origin_check,
        web_render::{decode_base64_limited, HttpRequest, HttpResponse},
        Context,
    },
};

#[derive(Serialize)]
struct AnalysisOkResponse<'a> {
    ok: bool,
    analysis: &'a AnalysisPayload,
}

const MAX_ANALYZE_OSR_BYTES: usize = 5 * 1024 * 1024;
const MAX_MEDIA_BYTES: u64 = 24 * 1024 * 1024;

#[derive(Deserialize)]
struct AnalyzeRequest {
    #[serde(default)]
    filename: String,
    #[serde(default)]
    osr_base64: String,
    #[serde(default)]
    score_url: String,
}

pub(crate) async fn handle_analyze(ctx: &Context, req: &HttpRequest) -> HttpResponse {
    if !passes_same_origin_check(req) {
        return HttpResponse::json(
            403,
            &serde_json::json!({ "ok": false, "error": "Cross-origin request rejected." }),
        );
    }

    let body: AnalyzeRequest = match serde_json::from_slice(&req.body) {
        Ok(v) => v,
        Err(_) => {
            return HttpResponse::json(
                400,
                &serde_json::json!({ "ok": false, "error": "Invalid JSON body." }),
            );
        }
    };

    let result = if !body.osr_base64.trim().is_empty() {
        match decode_base64_limited(&body.osr_base64, MAX_ANALYZE_OSR_BYTES) {
            Ok(bytes) => {
                let name = if body.filename.trim().is_empty() {
                    "replay.osr".to_owned()
                } else {
                    body.filename.chars().take(120).collect()
                };
                analyze_osr_bytes(ctx, bytes, name).await
            }
            Err(msg) => Err(msg.to_owned()),
        }
    } else if !body.score_url.trim().is_empty() {
        match parse_osu_score_ref(&body.score_url) {
            Some(sr) => analyze_score_ref(ctx, sr).await,
            None => Err(
                "Invalid osu! score URL or ID. Example: https://osu.ppy.sh/scores/1234567890"
                    .to_owned(),
            ),
        }
    } else {
        Err("Upload a .osr replay file or paste an osu! score URL.".to_owned())
    };

    match result {
        Ok(analysis) => HttpResponse::json_serializable(
            200,
            &AnalysisOkResponse {
                ok: true,
                analysis: &analysis.payload,
            },
        ),
        Err(msg) => {
            tracing::warn!(error = %msg, "Web analyzer request failed");
            HttpResponse::json(400, &serde_json::json!({ "ok": false, "error": msg }))
        }
    }
}

pub(crate) async fn handle_get_session(session_id: &str) -> HttpResponse {
    if !is_valid_session_id(session_id) {
        return HttpResponse::json(
            400,
            &serde_json::json!({ "ok": false, "error": "Invalid session ID." }),
        );
    }
    let Some(analysis) = get_cached_session(session_id) else {
        return HttpResponse::json(
            404,
            &serde_json::json!({ "ok": false, "error": "Analysis session not found or expired. Re-upload the .osr file." }),
        );
    };
    HttpResponse::json_serializable(
        200,
        &AnalysisOkResponse {
            ok: true,
            analysis: &analysis.payload,
        },
    )
}

pub(crate) async fn handle_get_bg(session_id: &str) -> HttpResponse {
    let Some(analysis) = get_cached_session(session_id) else {
        return HttpResponse::json(404, &serde_json::json!({ "ok": false, "error": "Not found" }));
    };
    let Some(ref path) = analysis.bg_path else {
        return HttpResponse::json(404, &serde_json::json!({ "ok": false, "error": "No background" }));
    };
    let Ok(meta) = tokio::fs::metadata(path).await else {
        return HttpResponse::json(404, &serde_json::json!({ "ok": false, "error": "Background unavailable" }));
    };
    if !meta.is_file() {
        return HttpResponse::json(404, &serde_json::json!({ "ok": false, "error": "Background unavailable" }));
    }
    if meta.len() > MAX_MEDIA_BYTES {
        return HttpResponse::json(413, &serde_json::json!({ "ok": false, "error": "Background too large" }));
    }
    let Ok(bytes) = tokio::fs::read(path).await else {
        return HttpResponse::json(404, &serde_json::json!({ "ok": false, "error": "Background read failed" }));
    };
    let ct = match path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("png") => "image/png",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        _ => "image/jpeg",
    };
    HttpResponse::bytes(200, ct, bytes)
}

pub(crate) async fn handle_get_audio(session_id: &str, range_header: Option<&str>) -> HttpResponse {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};

    let Some(analysis) = get_cached_session(session_id) else {
        return HttpResponse::json(404, &serde_json::json!({ "ok": false, "error": "Not found" }));
    };
    let Some(ref path) = analysis.audio_path else {
        return HttpResponse::json(404, &serde_json::json!({ "ok": false, "error": "No audio" }));
    };
    let Ok(meta) = tokio::fs::metadata(path).await else {
        return HttpResponse::json(404, &serde_json::json!({ "ok": false, "error": "Audio unavailable" }));
    };
    if !meta.is_file() {
        return HttpResponse::json(404, &serde_json::json!({ "ok": false, "error": "Audio unavailable" }));
    }
    if meta.len() > MAX_MEDIA_BYTES {
        return HttpResponse::json(413, &serde_json::json!({ "ok": false, "error": "Audio file too large" }));
    }
    let total = meta.len() as usize;
    let ct = match path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("ogg") => "audio/ogg",
        Some("wav") => "audio/wav",
        Some("flac") => "audio/flac",
        _ => "audio/mpeg",
    };

    if let Some(raw_range) = range_header {
        let Some((start, end)) = parse_single_byte_range(raw_range, total) else {
            let mut resp = HttpResponse::bytes(416, "text/plain; charset=utf-8", Vec::new());
            resp.accept_ranges = true;
            resp.content_range = Some(format!("bytes */{total}"));
            return resp;
        };
        let Ok(mut file) = tokio::fs::File::open(path).await else {
            return HttpResponse::json(404, &serde_json::json!({ "ok": false, "error": "Audio read failed" }));
        };
        if file.seek(std::io::SeekFrom::Start(start as u64)).await.is_err() {
            return HttpResponse::json(500, &serde_json::json!({ "ok": false, "error": "Audio seek failed" }));
        }
        let len = end - start + 1;
        let mut slice = Vec::with_capacity(len);
        if file.take(len as u64).read_to_end(&mut slice).await.is_err() {
            return HttpResponse::json(500, &serde_json::json!({ "ok": false, "error": "Audio read failed" }));
        }
        let mut resp = HttpResponse::bytes(206, ct, slice);
        resp.accept_ranges = true;
        resp.content_range = Some(format!("bytes {start}-{end}/{total}"));
        return resp;
    }

    let Ok(bytes) = tokio::fs::read(path).await else {
        return HttpResponse::json(404, &serde_json::json!({ "ok": false, "error": "Audio read failed" }));
    };
    let mut resp = HttpResponse::bytes(200, ct, bytes);
    resp.accept_ranges = true;
    resp
}

pub(crate) async fn handle_get_miss_png(
    session_id: &str,
    idx_str: &str,
    query: &str,
) -> HttpResponse {
    let Some(analysis) = get_cached_session(session_id) else {
        return HttpResponse::json(404, &serde_json::json!({ "ok": false, "error": "Not found" }));
    };
    let Ok(idx) = idx_str.parse::<usize>() else {
        return HttpResponse::json(400, &serde_json::json!({ "ok": false, "error": "Invalid miss index" }));
    };
    let dark_mode = !query.contains("theme=light");
    match tokio::task::spawn_blocking(move || analysis.render_miss_png_by_index(idx, dark_mode)).await {
        Ok(Ok(png)) => HttpResponse::bytes(200, "image/png", png),
        Ok(Err(err)) => {
            HttpResponse::json(404, &serde_json::json!({ "ok": false, "error": err.to_string() }))
        }
        Err(_) => HttpResponse::json(
            500,
            &serde_json::json!({ "ok": false, "error": "Failed rendering miss image." }),
        ),
    }
}

pub(crate) async fn handle_list_skins(ctx: &Context) -> HttpResponse {
    let skins = list_installed_skins_async(ctx).await;
    HttpResponse::json(
        200,
        &serde_json::json!({
            "ok": true,
            "skins": skins,
        }),
    )
}

pub(crate) async fn handle_get_skin_manifest(ctx: &Context, query: &str) -> HttpResponse {
    let Some(skin_id) = get_query_param(query, "skin") else {
        return HttpResponse::json(
            400,
            &serde_json::json!({ "ok": false, "error": "Missing skin parameter." }),
        );
    };
    match build_skin_manifest_async(ctx, &skin_id).await {
        Ok(manifest) => {
            let mut resp = HttpResponse::json(
                200,
                &serde_json::json!({
                    "ok": true,
                    "skin": manifest,
                }),
            );
            resp.cache_control = Some("public, max-age=300");
            resp
        }
        Err(msg) => HttpResponse::json(404, &serde_json::json!({ "ok": false, "error": msg })),
    }
}

pub(crate) async fn handle_get_skin_asset(ctx: &Context, query: &str) -> HttpResponse {
    let Some(skin_id) = get_query_param(query, "skin") else {
        return HttpResponse::json(
            400,
            &serde_json::json!({ "ok": false, "error": "Missing skin parameter." }),
        );
    };
    let Some(file) = get_query_param(query, "file") else {
        return HttpResponse::json(
            400,
            &serde_json::json!({ "ok": false, "error": "Missing file parameter." }),
        );
    };
    match read_skin_asset(ctx, &skin_id, &file).await {
        Ok((ct, bytes)) => {
            let mut resp = HttpResponse::bytes(200, ct, bytes);
            resp.cache_control = Some("public, max-age=3600");
            resp
        }
        Err((status, msg)) => {
            HttpResponse::json(status, &serde_json::json!({ "ok": false, "error": msg }))
        }
    }
}

fn parse_single_byte_range(header: &str, total: usize) -> Option<(usize, usize)> {
    if total == 0 {
        return None;
    }
    let spec = header.trim().strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (start_s, end_s) = spec.split_once('-')?;
    if start_s.is_empty() {
        let suffix: usize = end_s.trim().parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = total.saturating_sub(suffix);
        return Some((start, total - 1));
    }
    let start: usize = start_s.trim().parse().ok()?;
    if start >= total {
        return None;
    }
    let end = if end_s.trim().is_empty() {
        total - 1
    } else {
        end_s.trim().parse::<usize>().ok()?.min(total - 1)
    };
    if end < start {
        return None;
    }
    Some((start, end))
}

#[cfg(test)]
mod tests {
    use super::parse_single_byte_range;

    #[test]
    fn test_parse_single_byte_range() {
        assert_eq!(parse_single_byte_range("bytes=0-99", 1000), Some((0, 99)));
        assert_eq!(parse_single_byte_range("bytes=500-", 1000), Some((500, 999)));
        assert_eq!(parse_single_byte_range("bytes=500-2000", 1000), Some((500, 999)));
        assert_eq!(parse_single_byte_range("bytes=-100", 1000), Some((900, 999)));
        assert_eq!(parse_single_byte_range("bytes=1000-", 1000), None);
        assert_eq!(parse_single_byte_range("bytes=200-100", 1000), None);
        assert_eq!(parse_single_byte_range("bytes=0-10, 20-30", 1000), None);
    }
}
