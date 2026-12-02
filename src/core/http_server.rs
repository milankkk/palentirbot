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
    sync::{Notify, Semaphore},
};

use crate::core::{Context, replay_queue::ReplayStatus};

const DEFAULT_BIND: &str = "127.0.0.1:5556";
const MAX_CONCURRENT_HTTP_CONNS: usize = 64;
const MAX_CONNS_PER_IP: usize = 16;
const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_HEADER_BYTES: usize = 32 * 1024;
const MAX_SMALL_BODY_BYTES: usize = 16 * 1024;
#[cfg(feature = "web")]
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
const RATE_WINDOW: Duration = Duration::from_secs(60);
const MAX_RATE_TRACKED_KEYS: usize = 4096;

struct PerIpConnTracker {
    counts: StdMutex<HashMap<String, usize>>,
}

struct IpConnGuard {
    tracker: Arc<PerIpConnTracker>,
    ip: String,
}

impl Drop for IpConnGuard {
    fn drop(&mut self) {
        let mut map = self
            .tracker
            .counts
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(count) = map.get_mut(&self.ip) {
            if *count <= 1 {
                map.remove(&self.ip);
            } else {
                *count -= 1;
            }
        }
    }
}

impl PerIpConnTracker {
    fn new() -> Self {
        Self {
            counts: StdMutex::new(HashMap::new()),
        }
    }

    fn try_acquire(self: &Arc<Self>, ip: &str, max_per_ip: usize) -> Option<IpConnGuard> {
        let mut map = self.counts.lock().unwrap_or_else(|p| p.into_inner());
        let entry = map.entry(ip.to_owned()).or_insert(0);
        if *entry >= max_per_ip {
            return None;
        }
        *entry += 1;
        Some(IpConnGuard {
            tracker: Arc::clone(self),
            ip: ip.to_owned(),
        })
    }
}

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
            if map.len() >= MAX_RATE_TRACKED_KEYS
                && let Some(oldest_key) = map
                    .iter()
                    .min_by_key(|(_, q)| q.back().copied().unwrap_or(now))
                    .map(|(k, _)| k.clone())
            {
                map.remove(&oldest_key);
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

fn configured_trusted_proxies() -> &'static Option<Vec<IpAddr>> {
    static TRUSTED: std::sync::LazyLock<Option<Vec<IpAddr>>> = std::sync::LazyLock::new(|| {
        let raw = std::env::var("TRUSTED_PROXY_IPS").ok()?;
        let parsed: Vec<IpAddr> = raw
            .split(',')
            .filter_map(|s| s.trim().parse::<IpAddr>().ok())
            .collect();
        (!parsed.is_empty()).then_some(parsed)
    });
    &TRUSTED
}

fn is_trusted_proxy_peer(ip: IpAddr, allow_private_peers: bool) -> bool {
    if let Some(list) = configured_trusted_proxies() {
        return list.contains(&ip);
    }
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || (allow_private_peers && v4.is_private()),
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6
                    .to_ipv4_mapped()
                    .is_some_and(|v4| v4.is_loopback() || (allow_private_peers && v4.is_private()))
                || (allow_private_peers && (v6.segments()[0] & 0xfe00) == 0xfc00)
        }
    }
}

pub async fn start(ctx: Arc<Context>, shutdown: Arc<Notify>) -> Result<()> {
    let bind = std::env::var("WEB_RENDER_BIND")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_BIND.to_owned());

    let allow_private_peers = bind
        .parse::<std::net::SocketAddr>()
        .map(|addr| !addr.ip().is_loopback())
        .unwrap_or(false);

    let web_enabled = ctx.web_enabled();

    let mut bound_listener = None;
    let mut last_err = None;
    for attempt in 1..=10u8 {
        match TcpListener::bind(&bind).await {
            Ok(l) => {
                bound_listener = Some(l);
                break;
            }
            Err(err) if attempt < 10 => {
                warn!(%bind, attempt, ?err, "HTTP API bind busy; retrying in 500ms");
                last_err = Some(err);
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            Err(err) => {
                last_err = Some(err);
            }
        }
    }
    let Some(listener) = bound_listener else {
        let err = last_err
            .map(eyre::Report::from)
            .unwrap_or_else(|| eyre::eyre!("unknown bind error"));
        return Err(err.wrap_err(format!(
            "Failed to bind HTTP API on {bind} after 10 attempts"
        )));
    };

    if web_enabled {
        info!(%bind, "Web render HTTP API listening");
    } else {
        info!(
            %bind,
            "Core HTTP API listening (web backend disabled; serving health, queue, and unified osu! OAuth only)"
        );
    }

    tokio::spawn(async move {
        let conn_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_HTTP_CONNS));
        let busy_sem = Arc::new(Semaphore::new(16));
        let peer_tracker = Arc::new(PerIpConnTracker::new());
        let client_tracker = Arc::new(PerIpConnTracker::new());
        let limiter = Arc::new(IpRateLimiter::new());
        #[cfg(feature = "web")]
        let web_router = web_enabled.then(|| Arc::new(palentir_web_api::WebApiRouter::new()));

        loop {
            let accepted = tokio::select! {
                biased;
                _ = shutdown.notified() => {
                    info!("HTTP API server shutting down");
                    break;
                }
                res = listener.accept() => res,
            };
            match accepted {
                Ok((mut stream, peer)) => {
                    let peer_ip = peer.ip();
                    let peer_trusted = is_trusted_proxy_peer(peer_ip, allow_private_peers);
                    let peer_guard = if !peer_trusted {
                        match peer_tracker.try_acquire(&peer_ip.to_string(), MAX_CONNS_PER_IP) {
                            Some(g) => Some(g),
                            None => {
                                if let Ok(busy_permit) = busy_sem.clone().try_acquire_owned() {
                                    let busy = HttpResponse::json(
                                        429,
                                        &serde_json::json!({ "ok": false, "error": "Too many concurrent connections." }),
                                    );
                                    tokio::spawn(async move {
                                        let _busy_permit = busy_permit;
                                        let _ = write_http_response(&mut stream, &busy).await;
                                    });
                                }
                                continue;
                            }
                        }
                    } else {
                        None
                    };
                    let permit = match conn_sem.clone().try_acquire_owned() {
                        Ok(p) => p,
                        Err(_) => {
                            drop(peer_guard);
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
                    let client_tracker_clone = Arc::clone(&client_tracker);
                    #[cfg(feature = "web")]
                    let web_router_clone = web_router.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        let _peer_guard = peer_guard;
                        if let Err(err) = handle_connection(
                            ctx_clone,
                            limiter_clone,
                            client_tracker_clone,
                            #[cfg(feature = "web")]
                            web_router_clone,
                            stream,
                            peer_ip,
                            peer_trusted,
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
    Ok(())
}

pub(crate) struct HttpRequest {
    pub method: String,
    pub path: String,
    pub query: String,
    pub client_ip: String,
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

async fn read_with_idle_timeout(
    stream: &mut TcpStream,
    buf: &mut [u8],
    overall_deadline: tokio::time::Instant,
) -> std::result::Result<usize, (u16, &'static str)> {
    let step_deadline = overall_deadline.min(tokio::time::Instant::now() + READ_IDLE_TIMEOUT);
    tokio::time::timeout_at(step_deadline, stream.read(buf))
        .await
        .map_err(|_| (408, "Request timeout"))?
        .map_err(|_| (400, "Failed reading request"))
}

fn is_valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

async fn read_http_request(
    stream: &mut TcpStream,
    peer_ip: IpAddr,
    peer_trusted: bool,
    web_enabled: bool,
    client_tracker: &Arc<PerIpConnTracker>,
    limiter: &IpRateLimiter,
) -> std::result::Result<(HttpRequest, IpConnGuard), (u16, &'static str)> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];

    let header_deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let header_end = loop {
        let n = read_with_idle_timeout(stream, &mut tmp, header_deadline).await?;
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
    if request_line.bytes().any(|b| b == b'\r' || b == b'\n') {
        return Err((400, "Malformed request line"));
    }
    let mut parts = request_line.split(' ');
    let method = parts.next().ok_or((400, "Missing method"))?.to_owned();
    let raw_target = parts.next().ok_or((400, "Missing target"))?;
    let http_version = parts.next().ok_or((400, "Missing HTTP version"))?;
    if method.is_empty()
        || raw_target.is_empty()
        || !matches!(http_version, "HTTP/1.1" | "HTTP/1.0")
        || parts.next().is_some()
    {
        return Err((400, "Malformed request line"));
    }
    let (path, query) = match raw_target.split_once('?') {
        Some((p, q)) => (p.to_owned(), q.to_owned()),
        None => (raw_target.to_owned(), String::new()),
    };

    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    let mut real_ip_seen = false;
    let mut client_ip = peer_ip.to_string();
    let mut cookies: Vec<String> = Vec::new();
    let mut origin: Option<String> = None;
    let mut host: Option<String> = None;
    let mut forwarded_proto: Option<String> = None;
    let mut sec_fetch_site: Option<String> = None;
    let mut range: Option<String> = None;
    for line in lines {
        if line.bytes().any(|b| b == b'\r' || b == b'\n') {
            return Err((400, "Malformed header line"));
        }
        let Some((key, v)) = line.split_once(':') else {
            return Err((400, "Malformed header line"));
        };
        if !is_valid_header_name(key) {
            return Err((400, "Invalid header name"));
        }
        let val = v.trim();
        if key.eq_ignore_ascii_case("transfer-encoding") {
            if !val.eq_ignore_ascii_case("chunked") {
                return Err((501, "Transfer-Encoding is not supported"));
            }
            is_chunked = true;
        } else if key.eq_ignore_ascii_case("content-length") {
            if val.is_empty() || !val.bytes().all(|b| b.is_ascii_digit()) {
                return Err((400, "Invalid Content-Length"));
            }
            let parsed = val
                .parse::<usize>()
                .map_err(|_| (400, "Invalid Content-Length"))?;
            if let Some(prev) = content_length
                && prev != parsed
            {
                return Err((400, "Conflicting Content-Length headers"));
            }
            content_length = Some(parsed);
        } else if key.eq_ignore_ascii_case("x-real-ip") && peer_trusted && !val.is_empty() {
            if real_ip_seen {
                return Err((400, "Duplicate X-Real-IP header"));
            }
            let parsed_ip = val
                .parse::<IpAddr>()
                .map_err(|_| (400, "Invalid X-Real-IP header"))?;
            client_ip = parsed_ip.to_string();
            real_ip_seen = true;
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
        } else if key.eq_ignore_ascii_case("x-forwarded-proto") && peer_trusted && !val.is_empty() {
            if forwarded_proto.is_some() {
                return Err((400, "Duplicate X-Forwarded-Proto header"));
            }
            forwarded_proto = Some(val.chars().take(16).collect());
        } else if key.eq_ignore_ascii_case("sec-fetch-site") && !val.is_empty() {
            if sec_fetch_site.is_some() {
                return Err((400, "Duplicate Sec-Fetch-Site header"));
            }
            sec_fetch_site = Some(val.chars().take(32).collect());
        } else if key.eq_ignore_ascii_case("range") && !val.is_empty() {
            range = Some(val.chars().take(64).collect());
        }
    }
    if is_chunked && content_length.is_some() {
        return Err((400, "Conflicting Transfer-Encoding and Content-Length"));
    }

    let Some(client_guard) = client_tracker.try_acquire(&client_ip, MAX_CONNS_PER_IP) else {
        return Err((429, "Too many concurrent requests from your IP."));
    };

    let trimmed_path = path.trim_end_matches('/');
    let max_body = max_body_for_request(&method, trimmed_path, web_enabled);

    // Rate-limit large body POSTs before buffering megabytes into memory.
    if max_body > MAX_SMALL_BODY_BYTES
        && !limiter.check_and_record(&client_ip, "large_body_pre", 30)
    {
        return Err((429, "Too many requests. Please wait a moment."));
    }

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
            let n = read_with_idle_timeout(stream, &mut tmp[..to_read], body_deadline).await?;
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

    Ok((
        HttpRequest {
            method,
            path,
            query,
            client_ip,
            cookie,
            origin,
            host,
            forwarded_proto,
            sec_fetch_site,
            range,
            body,
        },
        client_guard,
    ))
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
    const MAX_CHUNKS: usize = 8192;
    const MAX_TRAILER_BYTES: usize = 8192;
    let max_wire_bytes = max_body.saturating_add(256 * 1024);
    let mut wire_bytes = initial.len();
    if wire_bytes > max_wire_bytes {
        return Err((413, "Payload too large"));
    }

    let mut pending = Vec::with_capacity(initial.len().max(4096));
    pending.extend_from_slice(initial);
    let mut pos = 0usize;
    let mut out = Vec::new();
    let mut tmp = [0u8; 8192];
    let mut chunks = 0usize;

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
            let n = read_with_idle_timeout(stream, &mut tmp, deadline).await?;
            if n == 0 {
                return Err((400, "Truncated chunked body"));
            }
            wire_bytes = wire_bytes.saturating_add(n);
            if wire_bytes > max_wire_bytes {
                return Err((413, "Payload too large"));
            }
            pending.extend_from_slice(&tmp[..n]);
        };

        let line = std::str::from_utf8(&pending[pos..line_end])
            .map_err(|_| (400, "Invalid chunk size header"))?;
        let size_hex = line.split(';').next().unwrap_or("").trim();
        if size_hex.is_empty() || !size_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err((400, "Invalid chunk size"));
        }
        let chunk_size =
            usize::from_str_radix(size_hex, 16).map_err(|_| (400, "Invalid chunk size"))?;
        pos = line_end + 2;

        if chunk_size == 0 {
            // Consume mandatory terminating CRLF (and optional trailer headers) so closing does not RST.
            let mut trailer_bytes = 0usize;
            loop {
                if pos >= 4096 {
                    pending.drain(..pos);
                    pos = 0;
                }
                let t_end = loop {
                    let slice = &pending[pos..];
                    if let Some(rel) = slice.windows(2).position(|w| w == b"\r\n") {
                        break pos + rel;
                    }
                    if trailer_bytes + slice.len() > MAX_TRAILER_BYTES {
                        return Err((400, "Malformed chunked trailers"));
                    }
                    let n = read_with_idle_timeout(stream, &mut tmp, deadline).await?;
                    if n == 0 {
                        return Err((400, "Truncated chunked body"));
                    }
                    pending.extend_from_slice(&tmp[..n]);
                };
                let t_len = t_end - pos;
                pos = t_end + 2;
                if t_len == 0 {
                    break;
                }
                trailer_bytes = trailer_bytes.saturating_add(t_len + 2);
                if trailer_bytes > MAX_TRAILER_BYTES {
                    return Err((400, "Malformed chunked trailers"));
                }
            }
            break;
        }

        chunks += 1;
        if chunks > MAX_CHUNKS {
            return Err((413, "Too many request chunks"));
        }
        if out
            .len()
            .checked_add(chunk_size)
            .is_none_or(|n| n > max_body)
        {
            return Err((413, "Payload too large"));
        }

        // Stream chunk payload directly into `out` to avoid buffering the full chunk twice.
        let mut remaining = chunk_size;
        while remaining > 0 {
            if pos < pending.len() {
                let avail = (pending.len() - pos).min(remaining);
                out.extend_from_slice(&pending[pos..pos + avail]);
                pos += avail;
                remaining -= avail;
                if pos == pending.len() {
                    pending.clear();
                    pos = 0;
                }
                continue;
            }
            let n = read_with_idle_timeout(stream, &mut tmp, deadline).await?;
            if n == 0 {
                return Err((400, "Truncated chunked body"));
            }
            wire_bytes = wire_bytes.saturating_add(n);
            if wire_bytes > max_wire_bytes {
                return Err((413, "Payload too large"));
            }
            let take = n.min(remaining);
            out.extend_from_slice(&tmp[..take]);
            remaining -= take;
            if take < n {
                pending.extend_from_slice(&tmp[take..n]);
            }
        }

        while pending.len() - pos < 2 {
            let n = read_with_idle_timeout(stream, &mut tmp, deadline).await?;
            if n == 0 {
                return Err((400, "Truncated chunked body"));
            }
            wire_bytes = wire_bytes.saturating_add(n);
            if wire_bytes > max_wire_bytes {
                return Err((413, "Payload too large"));
            }
            pending.extend_from_slice(&tmp[..n]);
        }
        if &pending[pos..pos + 2] != b"\r\n" {
            return Err((400, "Malformed chunked body"));
        }
        pos += 2;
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
        header.push_str(
            "X-Frame-Options: DENY\r\n\
             Referrer-Policy: no-referrer\r\n\
             Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; form-action 'self' https://osu.ppy.sh; frame-ancestors 'none'\r\n",
        );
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
    client_tracker: Arc<PerIpConnTracker>,
    #[cfg(feature = "web")] web_router: Option<Arc<palentir_web_api::WebApiRouter>>,
    mut stream: TcpStream,
    peer_ip: IpAddr,
    peer_trusted: bool,
) -> Result<()> {
    let (req, _client_guard) = match read_http_request(
        &mut stream,
        peer_ip,
        peer_trusted,
        ctx.web_enabled(),
        &client_tracker,
        &limiter,
    )
    .await
    {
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
            crate::core::web_auth::handle_osu_login(&ctx, &req).await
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
            let is_web_path = path.starts_with("/api/web-render/")
                || path.starts_with("/api/analyzer/")
                || path == "/api/auth/theme";
            #[cfg(feature = "web")]
            if let Some(router) = web_router {
                let same_origin_ok = crate::core::web_auth::passes_same_origin_check(&req);
                let needs_auth = matches!(
                    (req.method.as_str(), path),
                    ("GET", "/api/web-render/config")
                        | ("POST", "/api/web-render/submit")
                        | ("POST", "/api/auth/theme")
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
            HttpResponse::json(
                404,
                &serde_json::json!({ "ok": false, "error": "Not found" }),
            )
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
