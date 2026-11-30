use std::{
    collections::{HashMap, VecDeque},
    net::IpAddr,
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};

use eyre::Result;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Semaphore,
};

use crate::core::{replay_queue::ReplayStatus, Context};

const DEFAULT_BIND: &str = "127.0.0.1:5556";
const MAX_CONCURRENT_HTTP_CONNS: usize = 64;
const MAX_HEADER_BYTES: usize = 32 * 1024;
const MAX_SMALL_BODY_BYTES: usize = 16 * 1024;
#[cfg(feature = "web")]
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
const RATE_WINDOW: Duration = Duration::from_secs(60);
const MAX_RATE_TRACKED_KEYS: usize = 4096;

struct IpRateLimiter {
    buckets: StdMutex<HashMap<(String, &'static str), VecDeque<Instant>>>,
}

impl IpRateLimiter {
    fn new() -> Self {
        Self {
            buckets: StdMutex::new(HashMap::new()),
        }
    }

    fn check_and_record(&self, client_ip: &str, scope: &'static str, max_hits: usize) -> bool {
        let now = Instant::now();
        let mut map = self.buckets.lock().unwrap_or_else(|p| p.into_inner());
        let key = (client_ip.to_owned(), scope);

        if map.len() >= MAX_RATE_TRACKED_KEYS && !map.contains_key(&key) {
            map.retain(|_, q| {
                while q
                    .front()
                    .is_some_and(|t| now.saturating_duration_since(*t) >= RATE_WINDOW)
                {
                    q.pop_front();
                }
                !q.is_empty()
            });
            if map.len() >= MAX_RATE_TRACKED_KEYS {
                if let Some(oldest_key) = map
                    .iter()
                    .min_by_key(|(_, q)| q.back().copied().unwrap_or(now))
                    .map(|(k, _)| k.clone())
                {
                    map.remove(&oldest_key);
                }
            }
        }

        let q = map.entry(key).or_default();
        while q
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) >= RATE_WINDOW)
        {
            q.pop_front();
        }
        if q.len() >= max_hits {
            return false;
        }
        q.push_back(now);
        true
    }
}

fn is_trusted_proxy_peer(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private(),
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6
                    .to_ipv4_mapped()
                    .is_some_and(|v4| v4.is_loopback() || v4.is_private())
                || (v6.segments()[0] & 0xfe00) == 0xfc00
        }
    }
}

pub fn spawn(ctx: Arc<Context>) {
    let bind = std::env::var("WEB_RENDER_BIND")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_BIND.to_owned());

    let web_enabled = ctx.web_enabled();

    tokio::spawn(async move {
        let mut bound_listener = None;
        for attempt in 1..=10u8 {
            match TcpListener::bind(&bind).await {
                Ok(l) => {
                    bound_listener = Some(l);
                    break;
                }
                Err(err) if attempt < 10 => {
                    warn!(%bind, attempt, ?err, "HTTP API bind busy; retrying in 500ms");
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                Err(err) => {
                    error!(%bind, ?err, "Failed to bind HTTP API after 10 attempts; exiting");
                    std::process::exit(1);
                }
            }
        }
        let Some(listener) = bound_listener else {
            std::process::exit(1);
        };
        if web_enabled {
            info!(%bind, "Web render HTTP API listening");
        } else {
            info!(
                %bind,
                "Core HTTP API listening (web backend disabled; serving health, queue, and unified osu! OAuth only)"
            );
        }

        let conn_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_HTTP_CONNS));
        let busy_sem = Arc::new(Semaphore::new(16));
        let limiter = Arc::new(IpRateLimiter::new());
        #[cfg(feature = "web")]
        let web_router = web_enabled.then(|| Arc::new(palentir_web_api::WebApiRouter::new()));

        loop {
            match listener.accept().await {
                Ok((mut stream, peer)) => {
                    let permit = match conn_sem.clone().try_acquire_owned() {
                        Ok(p) => p,
                        Err(_) => {
                            if let Ok(busy_permit) = busy_sem.clone().try_acquire_owned() {
                                let busy = HttpResponse::json(
                                    429,
                                    &serde_json::json!({ "ok": false, "error": "Server is busy. Please try again in a moment." }),
                                );
                                tokio::spawn(async move {
                                    let _busy_permit = busy_permit;
                                    let _ = write_http_response(&mut stream, &busy).await;
                                });
                            }
                            continue;
                        }
                    };
                    let ctx_clone = Arc::clone(&ctx);
                    let limiter_clone = Arc::clone(&limiter);
                    #[cfg(feature = "web")]
                    let web_router_clone = web_router.clone();
                    let peer_ip = peer.ip();
                    tokio::spawn(async move {
                        let _permit = permit;
                        if let Err(err) = handle_connection(
                            ctx_clone,
                            limiter_clone,
                            #[cfg(feature = "web")]
                            web_router_clone,
                            stream,
                            peer_ip,
                        )
                        .await
                        {
                            tracing::debug!(?err, "HTTP connection closed with error");
                        }
                    });
                }
                Err(err) => {
                    warn!(?err, "Failed to accept HTTP connection");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    });
}

pub(crate) struct HttpRequest {
    pub method: String,
    pub path: String,
    pub query: String,
    pub client_ip: String,
    pub via_proxy: bool,
    pub cookie: Option<String>,
    pub origin: Option<String>,
    pub host: Option<String>,
    pub forwarded_proto: Option<String>,
    pub sec_fetch_site: Option<String>,
    #[cfg_attr(not(feature = "web"), allow(dead_code))]
    pub range: Option<String>,
    pub body: Vec<u8>,
}

pub(crate) struct HttpResponse {
    pub status: u16,
    pub content_type: &'static str,
    pub location: Option<String>,
    pub set_cookies: Vec<String>,
    pub accept_ranges: bool,
    pub content_range: Option<String>,
    pub cache_control: Option<&'static str>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn json(status: u16, value: &serde_json::Value) -> Self {
        Self::json_serializable(status, value)
    }

    pub fn json_serializable<T: serde::Serialize + ?Sized>(status: u16, value: &T) -> Self {
        let (actual_status, body) = match serde_json::to_vec(value) {
            Ok(bytes) => (status, bytes),
            Err(err) => {
                error!(?err, status, "Failed to serialize HTTP JSON response");
                (
                    500,
                    b"{\"ok\":false,\"error\":\"Internal serialization error.\"}".to_vec(),
                )
            }
        };
        Self {
            status: actual_status,
            content_type: "application/json; charset=utf-8",
            location: None,
            set_cookies: Vec::new(),
            accept_ranges: false,
            content_range: None,
            cache_control: None,
            body,
        }
    }

    pub fn bytes(status: u16, content_type: &'static str, body: Vec<u8>) -> Self {
        Self {
            status,
            content_type,
            location: None,
            set_cookies: Vec::new(),
            accept_ranges: false,
            content_range: None,
            cache_control: None,
            body,
        }
    }

    pub fn redirect(location: String, set_cookies: Vec<String>) -> Self {
        Self {
            status: 302,
            content_type: "text/plain; charset=utf-8",
            location: Some(location),
            set_cookies,
            accept_ranges: false,
            content_range: None,
            cache_control: None,
            body: Vec::new(),
        }
    }
}

#[cfg(feature = "web")]
impl From<palentir_web_api::ApiResponse> for HttpResponse {
    fn from(resp: palentir_web_api::ApiResponse) -> Self {
        Self {
            status: resp.status,
            content_type: resp.content_type,
            location: None,
            set_cookies: Vec::new(),
            accept_ranges: resp.accept_ranges,
            content_range: resp.content_range,
            cache_control: resp.cache_control,
            body: resp.body,
        }
    }
}

fn max_body_for_request(method: &str, trimmed_path: &str, web_enabled: bool) -> usize {
    #[cfg(feature = "web")]
    if web_enabled && method == "POST" && palentir_web_api::is_large_body_path(trimmed_path) {
        return MAX_BODY_BYTES;
    }
    #[cfg(not(feature = "web"))]
    let _ = (method, trimmed_path, web_enabled);
    MAX_SMALL_BODY_BYTES
}

async fn read_http_request(
    stream: &mut TcpStream,
    peer_ip: IpAddr,
    web_enabled: bool,
) -> std::result::Result<HttpRequest, (u16, &'static str)> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];

    let header_deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let header_end = loop {
        let n = tokio::time::timeout_at(header_deadline, stream.read(&mut tmp))
            .await
            .map_err(|_| (408, "Request timeout"))?
            .map_err(|_| (400, "Failed reading request"))?;
        if n == 0 {
            return Err((400, "Empty request"));
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
        if buf.len() > MAX_HEADER_BYTES {
            return Err((431, "Request headers too large"));
        }
    };

    let header_str =
        std::str::from_utf8(&buf[..header_end]).map_err(|_| (400, "Invalid UTF-8 headers"))?;
    let mut lines = header_str.split("\r\n");
    let request_line = lines.next().ok_or((400, "Missing request line"))?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().ok_or((400, "Missing method"))?.to_owned();
    let raw_target = parts.next().ok_or((400, "Missing target"))?;
    let http_version = parts.next().ok_or((400, "Missing HTTP version"))?;
    if !matches!(http_version, "HTTP/1.1" | "HTTP/1.0") || parts.next().is_some() {
        return Err((400, "Malformed request line"));
    }
    let (path, query) = match raw_target.split_once('?') {
        Some((p, q)) => (p.to_owned(), q.to_owned()),
        None => (raw_target.to_owned(), String::new()),
    };

    let peer_trusted = is_trusted_proxy_peer(peer_ip);
    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    let mut client_ip = peer_ip.to_string();
    let mut via_proxy = false;
    let mut cookies: Vec<String> = Vec::new();
    let mut origin: Option<String> = None;
    let mut host: Option<String> = None;
    let mut forwarded_proto: Option<String> = None;
    let mut sec_fetch_site: Option<String> = None;
    let mut range: Option<String> = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            if key.eq_ignore_ascii_case("transfer-encoding") {
                if !val.eq_ignore_ascii_case("chunked") {
                    return Err((501, "Transfer-Encoding is not supported"));
                }
                is_chunked = true;
            } else if key.eq_ignore_ascii_case("content-length") {
                let parsed = val
                    .parse::<usize>()
                    .map_err(|_| (400, "Invalid Content-Length"))?;
                if let Some(prev) = content_length {
                    if prev != parsed {
                        return Err((400, "Conflicting Content-Length headers"));
                    }
                }
                content_length = Some(parsed);
            } else if key.eq_ignore_ascii_case("x-real-ip") && peer_trusted && !val.is_empty() {
                client_ip = val.chars().take(64).collect();
                via_proxy = true;
            } else if key.eq_ignore_ascii_case("cookie") && !val.is_empty() {
                cookies.push(val.to_owned());
            } else if key.eq_ignore_ascii_case("origin") && !val.is_empty() {
                if origin.is_some() {
                    return Err((400, "Duplicate Origin header"));
                }
                origin = Some(val.chars().take(256).collect());
            } else if key.eq_ignore_ascii_case("host") && !val.is_empty() {
                if host.is_some() {
                    return Err((400, "Duplicate Host header"));
                }
                host = Some(val.chars().take(256).collect());
            } else if key.eq_ignore_ascii_case("x-forwarded-proto")
                && peer_trusted
                && !val.is_empty()
            {
                forwarded_proto = Some(val.chars().take(16).collect());
                via_proxy = true;
            } else if key.eq_ignore_ascii_case("sec-fetch-site") && !val.is_empty() {
                if sec_fetch_site.is_some() {
                    return Err((400, "Duplicate Sec-Fetch-Site header"));
                }
                sec_fetch_site = Some(val.chars().take(32).collect());
            } else if key.eq_ignore_ascii_case("range") && !val.is_empty() {
                range = Some(val.chars().take(64).collect());
            }
        }
    }
    if is_chunked && content_length.is_some() {
        return Err((400, "Conflicting Transfer-Encoding and Content-Length"));
    }

    let trimmed_path = path.trim_end_matches('/');
    let max_body = max_body_for_request(&method, trimmed_path, web_enabled);

    let body_start = header_end + 4;
    let body_deadline = tokio::time::Instant::now() + Duration::from_secs(45);
    let body = if is_chunked {
        let initial = if buf.len() > body_start {
            &buf[body_start..]
        } else {
            &[]
        };
        read_chunked_body(stream, initial, max_body, body_deadline).await?
    } else {
        let content_length = content_length.unwrap_or(0);
        if content_length > max_body {
            return Err((413, "Payload too large"));
        }
        let mut body = Vec::with_capacity(content_length.min(64 * 1024));
        if buf.len() > body_start {
            let take = (buf.len() - body_start).min(content_length);
            body.extend_from_slice(&buf[body_start..body_start + take]);
        }
        while body.len() < content_length {
            let remaining = content_length - body.len();
            let to_read = remaining.min(tmp.len());
            let n = tokio::time::timeout_at(body_deadline, stream.read(&mut tmp[..to_read]))
                .await
                .map_err(|_| (408, "Body read timeout"))?
                .map_err(|_| (400, "Failed reading request body"))?;
            if n == 0 {
                return Err((400, "Truncated request body"));
            }
            body.extend_from_slice(&tmp[..n]);
        }
        body
    };

    let cookie = if cookies.is_empty() {
        None
    } else {
        Some(cookies.join("; "))
    };

    Ok(HttpRequest {
        method,
        path,
        query,
        client_ip,
        via_proxy,
        cookie,
        origin,
        host,
        forwarded_proto,
        sec_fetch_site,
        range,
        body,
    })
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

async fn read_chunked_body(
    stream: &mut TcpStream,
    initial: &[u8],
    max_body: usize,
    deadline: tokio::time::Instant,
) -> std::result::Result<Vec<u8>, (u16, &'static str)> {
    const MAX_CHUNK_LINE_BYTES: usize = 1024;
    let mut pending = Vec::with_capacity(initial.len().max(4096));
    pending.extend_from_slice(initial);
    let mut pos = 0usize;
    let mut out = Vec::new();
    let mut tmp = [0u8; 8192];

    loop {
        if pos >= 4096 {
            pending.drain(..pos);
            pos = 0;
        }

        let line_end = loop {
            let slice = &pending[pos..];
            if let Some(rel) = slice.windows(2).position(|w| w == b"\r\n") {
                break pos + rel;
            }
            if slice.len() > MAX_CHUNK_LINE_BYTES {
                return Err((400, "Malformed chunked header"));
            }
            let n = tokio::time::timeout_at(deadline, stream.read(&mut tmp))
                .await
                .map_err(|_| (408, "Body read timeout"))?
                .map_err(|_| (400, "Failed reading request body"))?;
            if n == 0 {
                return Err((400, "Truncated chunked body"));
            }
            pending.extend_from_slice(&tmp[..n]);
        };

        let line = std::str::from_utf8(&pending[pos..line_end])
            .map_err(|_| (400, "Invalid chunk size header"))?;
        let size_hex = line.split(';').next().unwrap_or("").trim();
        if size_hex.is_empty() {
            return Err((400, "Missing chunk size"));
        }
        let chunk_size =
            usize::from_str_radix(size_hex, 16).map_err(|_| (400, "Invalid chunk size"))?;
        pos = line_end + 2;

        if chunk_size == 0 {
            break;
        }
        if out
            .len()
            .checked_add(chunk_size)
            .is_none_or(|n| n > max_body)
        {
            return Err((413, "Payload too large"));
        }

        let need = chunk_size
            .checked_add(2)
            .ok_or((413, "Payload too large"))?;
        while pending.len() - pos < need {
            let n = tokio::time::timeout_at(deadline, stream.read(&mut tmp))
                .await
                .map_err(|_| (408, "Body read timeout"))?
                .map_err(|_| (400, "Failed reading request body"))?;
            if n == 0 {
                return Err((400, "Truncated chunked body"));
            }
            pending.extend_from_slice(&tmp[..n]);
        }

        if &pending[pos + chunk_size..pos + chunk_size + 2] != b"\r\n" {
            return Err((400, "Malformed chunked body"));
        }
        out.extend_from_slice(&pending[pos..pos + chunk_size]);
        pos += need;
    }

    Ok(out)
}

async fn write_http_response(stream: &mut TcpStream, resp: &HttpResponse) -> Result<()> {
    let reason = match resp.status {
        200 => "OK",
        206 => "Partial Content",
        302 => "Found",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        413 => "Payload Too Large",
        416 => "Range Not Satisfiable",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    };
    let cache_headers = if let Some(cc) = resp.cache_control {
        format!("Cache-Control: {cc}\r\n")
    } else {
        "Cache-Control: private, no-store, no-cache, must-revalidate\r\n\
         Pragma: no-cache\r\n\
         CDN-Cache-Control: no-store\r\n\
         Cloudflare-CDN-Cache-Control: no-store\r\n"
            .to_owned()
    };
    let mut header = format!(
        "HTTP/1.1 {} {reason}\r\n\
         Content-Type: {}\r\n\
         X-Content-Type-Options: nosniff\r\n\
         {cache_headers}\
         Content-Length: {}\r\n",
        resp.status,
        resp.content_type,
        resp.body.len()
    );
    if resp.content_type.starts_with("text/html") {
        header.push_str("X-Frame-Options: DENY\r\nContent-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'\r\n");
    }
    if resp.accept_ranges {
        header.push_str("Accept-Ranges: bytes\r\n");
    }
    if let Some(ref cr) = resp.content_range {
        let safe_cr = cr.replace(['\r', '\n'], "");
        header.push_str("Content-Range: ");
        header.push_str(&safe_cr);
        header.push_str("\r\n");
    }
    if let Some(ref loc) = resp.location {
        let safe_loc = loc.replace(['\r', '\n'], "");
        header.push_str("Location: ");
        header.push_str(&safe_loc);
        header.push_str("\r\n");
    }
    for cookie in &resp.set_cookies {
        let safe_cookie = cookie.replace(['\r', '\n'], "");
        header.push_str("Set-Cookie: ");
        header.push_str(&safe_cookie);
        header.push_str("\r\n");
    }
    header.push_str("Connection: close\r\n\r\n");
    let write_deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    tokio::time::timeout_at(write_deadline, async {
        stream.write_all(header.as_bytes()).await?;
        if !resp.body.is_empty() {
            stream.write_all(&resp.body).await?;
        }
        stream.shutdown().await?;
        Ok::<(), std::io::Error>(())
    })
    .await
    .map_err(|_| eyre::eyre!("HTTP response write timed out"))??;
    Ok(())
}

async fn handle_connection(
    ctx: Arc<Context>,
    limiter: Arc<IpRateLimiter>,
    #[cfg(feature = "web")] web_router: Option<Arc<palentir_web_api::WebApiRouter>>,
    mut stream: TcpStream,
    peer_ip: IpAddr,
) -> Result<()> {
    let req = match read_http_request(&mut stream, peer_ip, ctx.web_enabled()).await {
        Ok(r) => r,
        Err((code, msg)) => {
            let resp = HttpResponse::json(code, &serde_json::json!({ "ok": false, "error": msg }));
            let _ = write_http_response(&mut stream, &resp).await;
            return Ok(());
        }
    };

    let resp = route_request(
        ctx,
        &limiter,
        #[cfg(feature = "web")]
        web_router.as_deref(),
        req,
    )
    .await;
    write_http_response(&mut stream, &resp).await
}

async fn route_request(
    ctx: Arc<Context>,
    limiter: &IpRateLimiter,
    #[cfg(feature = "web")] web_router: Option<&palentir_web_api::WebApiRouter>,
    req: HttpRequest,
) -> HttpResponse {
    let path = req.path.trim_end_matches('/');
    match (req.method.as_str(), path) {
        ("GET", "/api/auth/osu/login") => {
            if !limiter.check_and_record(&req.client_ip, "auth_oauth", 15) {
                return crate::core::web_auth::auth_outcome_response(
                    &ctx,
                    "/config?auth_error=rate_limited",
                    429,
                    "Too Many Requests",
                    "Too many login attempts. Please wait a moment and try again.",
                    Vec::new(),
                );
            }
            crate::core::web_auth::handle_osu_login(&req).await
        }
        ("GET", "/api/auth/osu/discord-link") => {
            if !limiter.check_and_record(&req.client_ip, "auth_oauth", 15) {
                return crate::core::web_auth::auth_outcome_response(
                    &ctx,
                    "/config?auth_error=rate_limited",
                    429,
                    "Too Many Requests",
                    "Too many verification attempts. Please wait a moment and try again.",
                    Vec::new(),
                );
            }
            crate::core::web_auth::handle_discord_link_page(&ctx, &req).await
        }
        ("POST", "/api/auth/osu/discord-link") => {
            if !crate::core::web_auth::passes_same_origin_check(&req) {
                return HttpResponse::json(
                    403,
                    &serde_json::json!({ "ok": false, "error": "Cross-origin request rejected." }),
                );
            }
            if !limiter.check_and_record(&req.client_ip, "auth_oauth", 15) {
                return crate::core::web_auth::auth_outcome_response(
                    &ctx,
                    "/config?auth_error=rate_limited",
                    429,
                    "Too Many Requests",
                    "Too many verification attempts. Please wait a moment and try again.",
                    Vec::new(),
                );
            }
            crate::core::web_auth::handle_discord_link_confirm(&ctx, &req).await
        }
        ("GET", "/api/auth/osu/callback") => {
            if !limiter.check_and_record(&req.client_ip, "auth_oauth", 15) {
                return crate::core::web_auth::auth_outcome_response(
                    &ctx,
                    "/config?auth_error=rate_limited",
                    429,
                    "Too Many Requests",
                    "Too many OAuth callback attempts. Please wait a moment and try again.",
                    Vec::new(),
                );
            }
            crate::core::web_auth::handle_osu_callback(Arc::clone(&ctx), &req).await
        }
        ("GET", "/api/auth/me") => {
            if !limiter.check_and_record(&req.client_ip, "auth_me", 60) {
                return HttpResponse::json(
                    429,
                    &serde_json::json!({ "ok": false, "error": "Too many requests." }),
                );
            }
            crate::core::web_auth::handle_auth_me(&ctx, &req).await
        }
        ("POST", "/api/auth/theme") => {
            if !limiter.check_and_record(&req.client_ip, "auth_theme", 30) {
                return HttpResponse::json(
                    429,
                    &serde_json::json!({ "ok": false, "error": "Too many theme updates. Please wait a moment." }),
                );
            }
            crate::core::web_auth::handle_set_theme(&ctx, &req).await
        }
        ("POST", "/api/auth/logout") => {
            if !limiter.check_and_record(&req.client_ip, "auth_logout", 20) {
                return HttpResponse::json(
                    429,
                    &serde_json::json!({ "ok": false, "error": "Too many logout requests." }),
                );
            }
            crate::core::web_auth::handle_logout(&ctx, &req).await
        }
        ("GET", "/api/web-render/health") => {
            let idle_secs = crate::core::events::seconds_since_gateway_event();
            let healthy = idle_secs < 360;
            HttpResponse::json(
                if healthy { 200 } else { 503 },
                &serde_json::json!({
                    "ok": healthy,
                    "gateway_idle_secs": idle_secs,
                }),
            )
        }
        ("GET", "/api/web-render/queue") => {
            let (s, v) = handle_get_queue(&ctx).await;
            HttpResponse::json(s, &v)
        }
        _ => {
            let is_web_path =
                path.starts_with("/api/web-render/") || path.starts_with("/api/analyzer/");
            #[cfg(feature = "web")]
            if let Some(router) = web_router {
                let same_origin_ok = crate::core::web_auth::passes_same_origin_check(&req);
                let needs_auth = matches!(
                    (req.method.as_str(), path),
                    ("GET", "/api/web-render/config") | ("POST", "/api/web-render/submit")
                );
                let authenticated_osu_id = if needs_auth {
                    crate::core::web_auth::resolve_web_session_osu_id(&ctx, &req).await
                } else {
                    None
                };
                let api_req = palentir_web_api::ApiRequest {
                    method: req.method,
                    path: req.path,
                    query: req.query,
                    client_ip: req.client_ip,
                    range: req.range,
                    body: req.body,
                    authenticated_osu_id,
                    same_origin_ok,
                };
                let host = crate::core::web_host::WebHost(&ctx);
                if let Some(resp) = router.handle(&host, &api_req).await {
                    return resp.into();
                }
            }
            if !ctx.web_enabled() && is_web_path {
                return HttpResponse::json(
                    404,
                    &serde_json::json!({ "ok": false, "error": "Web features are disabled" }),
                );
            }
            HttpResponse::json(404, &serde_json::json!({ "ok": false, "error": "Not found" }))
        }
    }
}

async fn handle_get_queue(ctx: &Context) -> (u16, serde_json::Value) {
    let queue_length = ctx.replay_queue.queue.lock().await.len();
    let st = *ctx.replay_queue.status.lock().await;
    let (status, progress) = match st {
        ReplayStatus::Waiting => ("idle", 0u8),
        ReplayStatus::Downloading => ("downloading", 0),
        ReplayStatus::MapFound => ("map_found", 0),
        ReplayStatus::Rendering(p) => ("rendering", p),
        ReplayStatus::Uploading => ("uploading", 100),
    };
    (
        200,
        serde_json::json!({
            "ok": true,
            "queue_length": queue_length,
            "status": status,
            "progress": progress,
        }),
    )
}
