//! Security controls for Kiln:
//! 1. Strict same-origin CORS (no `Access-Control-Allow-Origin: *`) & Host/Origin DNS-rebinding guard.
//! 2. Persistent first-run authentication token (`~/.config/kiln/token`, mode `0600` / Windows ACL)
//!    required on `/kiln/*` & `/mcp`, and optionally (or on non-loopback binds) on `/v1/*`, `/api/*`, `/metrics`.
//! 3. DNS-pinning SSRF protection (`FilteringDnsResolver`) blocking private, loopback, `0.0.0.0/8`,
//!    link-local, CGNAT, NAT64, IPv4-compatible IPv6, and cloud metadata IPs across redirects.
//! 4. Deny-by-default Apple Seatbelt (`sandbox-exec -p`) profile generation for opted-in sandbox execution.
//! 5. Strict allowlist validation for `llama-server` `extra_args` set via HTTP API.

use crate::{oai_error, AppState};
use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderValue, Method, Request, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use kiln_core::registry::sha256_hex;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Load an existing token from `$KILN_AUTH_TOKEN` or `path`, or generate & persist a fresh 256-bit hex token.
pub fn load_or_create_token(path: &Path) -> String {
    if let Ok(env_tok) = std::env::var("KILN_AUTH_TOKEN") {
        let t = env_tok.trim();
        if t.len() >= 16 {
            return t.to_string();
        }
    }
    if let Ok(raw) = std::fs::read_to_string(path) {
        let t = raw.trim();
        if t.len() >= 16 {
            return t.to_string();
        }
    }
    let token = generate_token_hex();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("tmp");
    if write_secret_file(&tmp, &format!("{token}\n")).is_ok() {
        let _ = std::fs::rename(&tmp, path);
        restrict_windows_acl(path);
    }
    token
}

fn generate_token_hex() -> String {
    let mut seed = Vec::with_capacity(128);
    // Prefer OS CSPRNG (/dev/urandom on Unix).
    #[cfg(unix)]
    {
        use std::io::Read;
        if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
            let mut buf = [0u8; 32];
            if f.read_exact(&mut buf).is_ok() {
                return buf.iter().map(|b| format!("{b:02x}")).collect();
            }
        }
    }
    // Cross-platform fallback (Windows BCryptGenRandom via std RandomState + SHA-256).
    for i in 0..8u64 {
        let rs = RandomState::new();
        let mut h = rs.build_hasher();
        h.write_u64(i);
        seed.extend_from_slice(&h.finish().to_le_bytes());
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    seed.extend_from_slice(&nanos.to_le_bytes());
    seed.extend_from_slice(&std::process::id().to_le_bytes());
    sha256_hex(&seed)
}

fn write_secret_file(path: &Path, content: &str) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(content.as_bytes())?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, content)?;
        restrict_windows_acl(path);
        Ok(())
    }
}

#[cfg(windows)]
fn restrict_windows_acl(path: &Path) {
    if let Ok(user) = std::env::var("USERNAME") {
        let user = user.trim();
        if !user.is_empty() {
            let _ = std::process::Command::new("icacls")
                .arg(path)
                .args(["/inheritance:r", "/grant:r", &format!("{user}:F")])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
}

#[cfg(not(windows))]
fn restrict_windows_acl(_path: &Path) {}

/// Constant-time string comparison to avoid timing side-channels on bearer token checks.
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn strip_port(host: &str) -> &str {
    let h = host.trim();
    if let Some(rest) = h.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            return &rest[..end];
        }
    }
    match h.rsplit_once(':') {
        Some((name, port)) if !name.contains(':') && port.chars().all(|c| c.is_ascii_digit()) => {
            name
        }
        _ => h,
    }
}

fn host_port(host: &str) -> Option<&str> {
    let h = host.trim();
    if let Some(rest) = h.strip_prefix('[') {
        let after = rest.split_once(']')?.1;
        return after.strip_prefix(':');
    }
    let (name, port) = h.rsplit_once(':')?;
    if !name.contains(':') && !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) {
        Some(port)
    } else {
        None
    }
}

/// Returns true if a bind host string refers strictly to loopback (`127.0.0.1`, `localhost`, `::1`).
pub fn is_loopback_host(host: &str) -> bool {
    let name = strip_port(host).to_ascii_lowercase();
    if matches!(name.as_str(), "127.0.0.1" | "localhost" | "::1") {
        return true;
    }
    name.parse::<IpAddr>().is_ok_and(is_loopback_ip)
}

/// Returns true if an `IpAddr` is loopback, including IPv4-mapped IPv6 loopback (`::ffff:127.x.x.x`).
pub fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

/// Validate `Host` header against DNS rebinding (loopback, configured bind host, or `server.allowed_hosts`).
pub fn is_allowed_host(
    host: &str,
    configured_bind_host: Option<&str>,
    allowed_hosts: &[String],
) -> bool {
    let name = strip_port(host).to_ascii_lowercase();
    if matches!(name.as_str(), "127.0.0.1" | "localhost" | "::1") {
        return true;
    }
    if let Some(cfg) = configured_bind_host {
        let cfg_low = strip_port(cfg).to_ascii_lowercase();
        if !cfg_low.is_empty() && cfg_low != "0.0.0.0" && cfg_low != "::" && name == cfg_low {
            return true;
        }
    }
    for extra in allowed_hosts {
        let ex = strip_port(extra).to_ascii_lowercase();
        if !ex.is_empty() && ex != "*" && name == ex {
            return true;
        }
    }
    false
}

/// Validate browser `Origin` header: ONLY Kiln's own origin (same port as request Host).
pub fn is_allowed_origin(
    origin: &str,
    req_host: Option<&str>,
    configured_bind_host: Option<&str>,
    allowed_hosts: &[String],
) -> bool {
    let Ok(url) = reqwest::Url::parse(origin.trim()) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    let Some(host_str) = url.host_str() else {
        return false;
    };
    let clean_host = host_str.trim_matches(|c| c == '[' || c == ']');
    if !is_allowed_host(clean_host, configured_bind_host, allowed_hosts) {
        return false;
    }
    // Enforce matching port when Host specifies one (prevents another local web app on :3000 from calling Kiln).
    if let Some(rh) = req_host {
        if let Some(rp) = host_port(rh) {
            let op = url.port_or_known_default().map(|p| p.to_string());
            if op.as_deref() != Some(rp) {
                return false;
            }
        }
    }
    true
}

fn extract_cookie<'a>(cookie_header: &'a str, name: &str) -> Option<&'a str> {
    for part in cookie_header.split(';') {
        let trimmed = part.trim();
        if let Some((k, v)) = trimmed.split_once('=') {
            if k.trim() == name {
                return Some(v.trim());
            }
        }
    }
    None
}

fn request_has_valid_token(req: &Request<Body>, expected: &str, origin_ok: bool) -> bool {
    if let Some(auth) = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        if let Some(bearer) = auth
            .strip_prefix("Bearer ")
            .or_else(|| auth.strip_prefix("bearer "))
        {
            if constant_time_eq(bearer.trim(), expected) {
                return true;
            }
        }
    }
    if let Some(hdr) = req
        .headers()
        .get("x-kiln-token")
        .and_then(|v| v.to_str().ok())
    {
        if constant_time_eq(hdr.trim(), expected) {
            return true;
        }
    }
    // Accept HttpOnly SameSite=Strict session cookie ONLY when not cross-site.
    let fetch_site = req
        .headers()
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if origin_ok && !fetch_site.eq_ignore_ascii_case("cross-site") {
        if let Some(cookie) = req
            .headers()
            .get(header::COOKIE)
            .and_then(|v| v.to_str().ok())
        {
            if let Some(val) = extract_cookie(cookie, "kiln_session") {
                if constant_time_eq(val, expected) {
                    return true;
                }
            }
        }
    }
    false
}

fn requires_token(path: &str, method: &Method, require_api_auth: bool) -> bool {
    if path == "/mcp" || path.starts_with("/mcp/") {
        return true;
    }
    if path.starts_with("/kiln/") {
        // Sandboxed preview assets are read-only static files served with `sandbox allow-scripts`
        // in their CSP header (`connect-src 'none'`), so they execute in a unique opaque origin
        // even if opened directly in a top-level browser tab.
        let is_preview = (*method == Method::GET || *method == Method::HEAD)
            && path.contains("/preview")
            && path.starts_with("/kiln/sandbox/");
        return !is_preview;
    }
    require_api_auth
        && (path.starts_with("/v1/")
            || path == "/v1"
            || path.starts_with("/api/")
            || path == "/api"
            || path == "/metrics"
            || matches!(path, "/rerank" | "/tokenize" | "/detokenize" | "/infill"))
}

/// Core security middleware:
/// - Blocks DNS rebinding via strict `Host` validation
/// - Replaces wildcard CORS with strict same-origin reflection
/// - Blocks cross-origin mutating requests (`POST`/`PUT`/`PATCH`/`DELETE`)
/// - Requires bearer/header/cookie token on `/kiln/*` & `/mcp`, and on `/v1/*`, `/api/*`, `/metrics`
///   when `server.require_api_auth = true` or bound to a non-loopback host.
pub async fn security_middleware(
    State(st): State<Arc<AppState>>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let srv = st.sup.config_snapshot().server;
    let bind_host = srv.host;
    let allowed_hosts = srv.allowed_hosts;
    let non_loopback_bind = bind_host.as_deref().is_some_and(|h| !is_loopback_host(h));
    let enforce_api_auth = srv.require_api_auth || non_loopback_bind;

    let host_hdr = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(String::from);

    if let Some(ref h) = host_hdr {
        if !is_allowed_host(h, bind_host.as_deref(), &allowed_hosts) {
            return oai_error(
                StatusCode::FORBIDDEN,
                "forbidden_host",
                "Refused request with disallowed Host header (DNS rebinding protection)",
            );
        }
    }

    let origin_hdr = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(String::from);

    let origin_allowed = match origin_hdr.as_deref() {
        None => true,
        Some(o) => is_allowed_origin(o, host_hdr.as_deref(), bind_host.as_deref(), &allowed_hosts),
    };

    if req.method() == Method::OPTIONS {
        if !origin_allowed {
            return oai_error(
                StatusCode::FORBIDDEN,
                "forbidden_origin",
                "Cross-origin preflight refused by Kiln security policy",
            );
        }
        let mut b = Response::builder()
            .status(StatusCode::NO_CONTENT)
            .header(
                header::ACCESS_CONTROL_ALLOW_METHODS,
                "GET, POST, PUT, PATCH, DELETE, OPTIONS",
            )
            .header(
                header::ACCESS_CONTROL_ALLOW_HEADERS,
                "Content-Type, Authorization, X-Kiln-Token, Accept",
            )
            .header(header::VARY, "Origin");
        if let Some(ref orig) = origin_hdr {
            if let Ok(val) = HeaderValue::from_str(orig) {
                b = b
                    .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, val)
                    .header(header::ACCESS_CONTROL_ALLOW_CREDENTIALS, "true");
            }
        }
        return b
            .body(Body::empty())
            .unwrap_or_else(|_| Response::new(Body::empty()));
    }

    let is_mutating = matches!(
        *req.method(),
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    );
    if is_mutating && !origin_allowed {
        return oai_error(
            StatusCode::FORBIDDEN,
            "forbidden_origin",
            "Cross-origin state-changing request blocked by Kiln Origin policy",
        );
    }

    let path = req.uri().path();
    if requires_token(path, req.method(), enforce_api_auth)
        && !request_has_valid_token(&req, &st.auth_token, origin_allowed)
    {
        return oai_error(
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "Missing or invalid Kiln auth token (send `Authorization: Bearer <token>` from ~/.config/kiln/token)",
        );
    }

    let mut resp = next.run(req).await;
    let h = resp.headers_mut();
    h.insert(header::VARY, HeaderValue::from_static("Origin"));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if origin_allowed {
        if let Some(ref orig) = origin_hdr {
            if let Ok(val) = HeaderValue::from_str(orig) {
                h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, val);
                h.insert(
                    header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
                    HeaderValue::from_static("true"),
                );
            }
        }
    }
    resp
}

/// Returns true if an IP address is private, loopback, `0.0.0.0/8`, link-local, CGNAT, NAT64,
/// IPv4-compatible IPv6, multicast, or cloud metadata.
pub fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_blocked_v4(v4);
            }
            let seg = v6.segments();
            // Deprecated IPv4-compatible IPv6 `::a.b.c.d` (also covers `::` and `::1`).
            if seg[0] == 0
                && seg[1] == 0
                && seg[2] == 0
                && seg[3] == 0
                && seg[4] == 0
                && seg[5] == 0
            {
                return true;
            }
            // NAT64 well-known prefix `64:ff9b::/96` (RFC 6052) and local-use `64:ff9b:1::/48` (RFC 8215).
            if seg[0] == 0x0064
                && seg[1] == 0xff9b
                && (seg[2] == 0x0001 || (seg[2] == 0 && seg[3] == 0 && seg[4] == 0 && seg[5] == 0))
            {
                return true;
            }
            // 6to4 `2002::/16` with embedded private/loopback IPv4.
            if seg[0] == 0x2002 {
                let embedded = Ipv4Addr::new(
                    (seg[1] >> 8) as u8,
                    (seg[1] & 0xff) as u8,
                    (seg[2] >> 8) as u8,
                    (seg[2] & 0xff) as u8,
                );
                if is_blocked_v4(embedded) {
                    return true;
                }
            }
            // Teredo `2001:0000::/32` — block tunneling bypasses.
            if seg[0] == 0x2001 && seg[1] == 0x0000 {
                return true;
            }
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || is_ipv6_ula(v6)
                || is_ipv6_link_local(v6)
                || is_ipv6_site_local(v6)
        }
    }
}

fn is_blocked_v4(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    // 0.0.0.0/8 ("this host on this network") — reaches loopback on macOS & Linux!
    o[0] == 0
        || v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_broadcast()
        || v4.is_documentation()
        || v4.is_unspecified()
        || v4.is_multicast()
        // CGNAT 100.64.0.0/10
        || (o[0] == 100 && (o[1] & 0b1100_0000) == 64)
        // Reserved / benchmark 198.18.0.0/15
        || (o[0] == 198 && (o[1] == 18 || o[1] == 19))
        // Future/reserved 240.0.0.0/4
        || o[0] >= 240
}

fn is_ipv6_ula(v6: Ipv6Addr) -> bool {
    (v6.segments()[0] & 0xfe00) == 0xfc00
}

fn is_ipv6_link_local(v6: Ipv6Addr) -> bool {
    (v6.segments()[0] & 0xffc0) == 0xfe80
}

fn is_ipv6_site_local(v6: Ipv6Addr) -> bool {
    (v6.segments()[0] & 0xffc0) == 0xfec0
}

/// Filter a resolved set of `SocketAddr`s, rejecting if ANY address is blocked or empty.
pub fn filter_resolved_addrs(
    host: &str,
    addrs: impl IntoIterator<Item = SocketAddr>,
) -> io::Result<Vec<SocketAddr>> {
    let mut allowed = Vec::new();
    for sa in addrs {
        if is_blocked_ip(sa.ip()) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "blocked host '{host}' resolving to private/loopback IP {} (SSRF protection)",
                    sa.ip()
                ),
            ));
        }
        allowed.push(sa);
    }
    if allowed.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("DNS returned no addresses for '{host}'"),
        ));
    }
    Ok(allowed)
}

/// Default OS DNS resolver used underneath `FilteringDnsResolver`.
pub struct SystemDnsResolver;

impl Resolve for SystemDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let addrs = tokio::net::lookup_host((name.as_str(), 0)).await?;
            let list: Vec<SocketAddr> = addrs.collect();
            let iter: Addrs = Box::new(list.into_iter());
            Ok(iter)
        })
    }
}

/// Connect-time DNS-filtering resolver installed on `reqwest::ClientBuilder::dns_resolver`.
/// Eliminates DNS-rebinding TOCTOU and validates every resolved IP on initial requests AND redirects.
pub struct FilteringDnsResolver<R = SystemDnsResolver> {
    inner: R,
}

impl FilteringDnsResolver<SystemDnsResolver> {
    pub fn system() -> Self {
        Self {
            inner: SystemDnsResolver,
        }
    }
}

impl<R: Resolve> FilteringDnsResolver<R> {
    pub fn new(inner: R) -> Self {
        Self { inner }
    }
}

impl<R: Resolve + 'static> Resolve for FilteringDnsResolver<R> {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        let low = host
            .trim_matches(|c| c == '[' || c == ']')
            .to_ascii_lowercase();
        if low == "localhost"
            || low.ends_with(".localhost")
            || low.ends_with(".local")
            || low.ends_with(".internal")
            || low == "metadata.google.internal"
        {
            return Box::pin(async move {
                Err(Box::new(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("blocked private/local host '{host}' (SSRF protection)"),
                ))
                    as Box<dyn std::error::Error + Send + Sync>)
            });
        }
        let fut = self.inner.resolve(name);
        Box::pin(async move {
            let addrs = fut.await?;
            let allowed = filter_resolved_addrs(&host, addrs)
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;
            let iter: Addrs = Box::new(allowed.into_iter());
            Ok(iter)
        })
    }
}

/// Build an SSRF-hardened `reqwest::Client` that filters DNS at connect time across all redirects.
pub fn build_ssrf_safe_client(timeout_secs: u64) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(timeout_secs))
        .user_agent(format!("kiln/{}", crate::VERSION))
        .dns_resolver(Arc::new(FilteringDnsResolver::system()))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 5 {
                return attempt.error("too many redirects");
            }
            let u = attempt.url();
            if !matches!(u.scheme(), "http" | "https") {
                return attempt.error("blocked non-http redirect");
            }
            if !u.username().is_empty() || u.password().is_some() {
                return attempt.error("blocked redirect with embedded credentials");
            }
            if let Some(h) = u.host_str() {
                let low = h
                    .trim_matches(|c| c == '[' || c == ']')
                    .to_ascii_lowercase();
                if low == "localhost"
                    || low.ends_with(".localhost")
                    || low.ends_with(".local")
                    || low.ends_with(".internal")
                    || low == "metadata.google.internal"
                    || low.parse::<IpAddr>().is_ok_and(is_blocked_ip)
                {
                    return attempt.error("blocked redirect to private/local address");
                }
            }
            // Note: hostname redirects are also DNS-filtered at connect time by `FilteringDnsResolver`.
            attempt.follow()
        }))
        .build()
        .map_err(|e| format!("http client error: {e}"))
}

/// Validate a URL syntactically and reject local/private literals before passing to `build_ssrf_safe_client`.
/// Connect-time DNS resolution is additionally guarded by `FilteringDnsResolver` (zero TOCTOU).
pub async fn validate_public_url(raw: &str) -> Result<reqwest::Url, String> {
    let url = reqwest::Url::parse(raw.trim()).map_err(|e| format!("invalid URL: {e}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("only http:// and https:// URLs are allowed".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("URLs with embedded credentials are not allowed".into());
    }
    let host = url
        .host_str()
        .ok_or_else(|| "URL is missing a host".to_string())?;
    let low = host
        .trim_matches(|c| c == '[' || c == ']')
        .to_ascii_lowercase();
    if low == "localhost"
        || low.ends_with(".localhost")
        || low.ends_with(".local")
        || low.ends_with(".internal")
        || low == "metadata.google.internal"
    {
        return Err(format!(
            "blocked private/local host '{host}' (SSRF protection)"
        ));
    }
    if let Ok(ip) = low.parse::<IpAddr>() {
        if is_blocked_ip(ip) {
            return Err(format!(
                "blocked private/loopback IP '{ip}' (SSRF protection)"
            ));
        }
        return Ok(url);
    }
    let port = url.port_or_known_default().unwrap_or(80);
    let addrs = tokio::net::lookup_host((low.as_str(), port))
        .await
        .map_err(|e| format!("DNS resolution failed for '{host}': {e}"))?;
    filter_resolved_addrs(host, addrs).map_err(|e| e.to_string())?;
    Ok(url)
}

/// Discover safe read-only developer toolchain installation prefixes (e.g. fnm/nvm/pyenv/rustup
/// directories hosting `node`, `python3`, `cargo` on `PATH`) without ever exposing `$HOME` or
/// sensitive dotfolders.
fn safe_toolchain_prefixes(home: &Path) -> Vec<PathBuf> {
    let canon_home = std::fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
    let mut out = Vec::new();
    let Some(path_var) = std::env::var_os("PATH") else {
        return out;
    };
    let tools = ["node", "python3", "cargo"];
    let mut push_safe = |dir: PathBuf| {
        let canon = std::fs::canonicalize(&dir).unwrap_or(dir);
        // Never widen access to `/` or `$HOME` or `$HOME/.config` / `$HOME/.ssh` / `$HOME/Library/Keychains`.
        if !canon.starts_with(&canon_home) || canon == canon_home {
            return;
        }
        let Ok(rel) = canon.strip_prefix(&canon_home) else {
            return;
        };
        let depth = rel.components().count();
        if depth < 2 {
            return;
        }
        let first = rel
            .components()
            .next()
            .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        if matches!(
            first.as_str(),
            ".ssh" | ".aws" | ".gnupg" | ".config" | ".docker" | ".kube"
        ) {
            return;
        }
        let rel_str = rel.to_string_lossy().to_ascii_lowercase();
        if rel_str.contains("keychain") || rel_str.contains("cookies") {
            return;
        }
        if !out.contains(&canon) {
            out.push(canon);
        }
    };

    for dir in std::env::split_paths(&path_var) {
        for tool in tools {
            let cand = dir.join(tool);
            if cand.is_file() {
                push_safe(dir.clone());
                if let Ok(target) = std::fs::canonicalize(&cand) {
                    if let Some(bin_dir) = target.parent() {
                        push_safe(bin_dir.to_path_buf());
                        // Allow the versioned toolchain root (e.g. `.../v22.0.0/` containing `bin/` and `lib/`).
                        if bin_dir.file_name().and_then(|n| n.to_str()) == Some("bin") {
                            if let Some(prefix) = bin_dir.parent() {
                                push_safe(prefix.to_path_buf());
                            }
                        }
                    }
                }
            }
        }
    }
    out
}

/// Build a **deny-by-default** Apple Seatbelt SBPL profile for `/usr/bin/sandbox-exec -p`.
/// - Starts from `(deny default)` (no `$HOME` reads, no LaunchServices/AppleEvents/XPC, no network).
/// - Allows reading only OS/runtime paths, detected dev toolchain dirs, `root`, and `env_dir`.
/// - Allows writing ONLY inside `root`, `env_dir`, `/dev/null`, and `/dev/tty`.
/// - Explicitly denies `/usr/bin/open`, `/usr/bin/osascript`, `/bin/launchctl`, `/usr/sbin/diskutil`,
///   and all network access.
pub fn macos_seatbelt_profile(root: &Path, env_dir: &Path, home: &Path) -> String {
    let esc = |p: &Path| p.to_string_lossy().replace('\\', "/").replace('"', "\\\"");
    let root_s = esc(root);
    let env_s = esc(env_dir);
    let ssh_s = esc(&home.join(".ssh"));
    let aws_s = esc(&home.join(".aws"));
    let gnupg_s = esc(&home.join(".gnupg"));
    let cfg_s = esc(&home.join(".config"));
    let docker_s = esc(&home.join(".docker"));
    let kube_s = esc(&home.join(".kube"));
    let keychains_s = esc(&home.join("Library").join("Keychains"));
    let netrc_s = esc(&home.join(".netrc"));
    let npmrc_s = esc(&home.join(".npmrc"));

    let extra_tool_rules: String = safe_toolchain_prefixes(home)
        .iter()
        .map(|p| format!(" (subpath \"{}\")", esc(p)))
        .collect();

    format!(
        "(version 1)\n\
         (deny default)\n\
         (allow process-fork)\n\
         (allow signal (target self))\n\
         (allow signal (target same-sandbox))\n\
         (allow sysctl-read)\n\
         (allow file-read-metadata)\n\
         (allow process-exec (subpath \"/bin\") (subpath \"/sbin\") (subpath \"/usr/bin\") (subpath \"/usr/sbin\") (subpath \"/usr/libexec\") (subpath \"/usr/local\") (subpath \"/opt/homebrew\") (subpath \"/System\") (subpath \"/Library\") (subpath \"{root_s}\") (subpath \"{env_s}\"){extra_tool_rules})\n\
         (allow file-read* (subpath \"/System\") (subpath \"/usr\") (subpath \"/bin\") (subpath \"/sbin\") (subpath \"/Library\") (subpath \"/opt/homebrew\") (subpath \"/usr/local\") (subpath \"/private/etc\") (subpath \"/private/var/db\") (subpath \"/private/var/select\") (subpath \"/dev\") (literal \"/\") (literal \"/private\") (literal \"/private/tmp\") (literal \"/private/var\") (subpath \"{root_s}\") (subpath \"{env_s}\"){extra_tool_rules})\n\
         (allow file-write* (subpath \"{root_s}\") (subpath \"{env_s}\") (literal \"/dev/null\") (literal \"/dev/tty\"))\n\
         (allow file-ioctl (literal \"/dev/null\") (literal \"/dev/tty\"))\n\
         (deny process-exec (literal \"/usr/bin/open\") (literal \"/usr/bin/osascript\") (literal \"/bin/launchctl\") (literal \"/usr/sbin/diskutil\"))\n\
         (deny file-read* (subpath \"{ssh_s}\") (subpath \"{aws_s}\") (subpath \"{gnupg_s}\") (subpath \"{cfg_s}\") (subpath \"{docker_s}\") (subpath \"{kube_s}\") (subpath \"{keychains_s}\") (literal \"{netrc_s}\") (literal \"{npmrc_s}\"))\n\
         (deny network*)\n"
    )
}

/// Validate `extra_args` supplied via `PUT /kiln/config/model` against a strict allowlist of
/// safe `llama-server` tuning flags (prevents arbitrary file reads/writes or network rebinds).
pub fn validate_llama_extra_args(args: &[String]) -> Result<(), String> {
    if args.len() > 32 {
        return Err("too many extra_args (max 32 tokens)".into());
    }
    const BOOL_FLAGS: &[&str] = &[
        "--no-op-offload",
        "--swa-full",
        "--no-mmap",
        "--mlock",
        "--no-kv-offload",
        "--cont-batching",
        "--jinja",
        "--no-jinja",
    ];
    const VALUE_FLAGS: &[&str] = &[
        "-fa",
        "--flash-attn",
        "-b",
        "--batch-size",
        "-ub",
        "--ubatch-size",
        "-t",
        "--threads",
        "-tb",
        "--threads-batch",
        "-ngl",
        "--n-gpu-layers",
        "--cache-reuse",
        "--cache-ram",
        "--ctx-checkpoints",
        "--checkpoint-min-step",
        "--reasoning-budget",
        "--reasoning-effort",
        "--n-cpu-moe",
        "-ncmoe",
        "--temp",
        "--top-p",
        "--top-k",
        "--min-p",
        "--repeat-penalty",
        "--presence-penalty",
        "--frequency-penalty",
        "--prio",
        "--prio-batch",
        "--seed",
        "--draft-max",
        "--draft-min",
        "--draft-p-min",
    ];

    let is_safe_value = |v: &str| -> bool {
        !v.is_empty()
            && v.len() <= 48
            && v.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    };

    let mut i = 0;
    while i < args.len() {
        let tok = args[i].trim();
        if tok.is_empty() {
            return Err("empty argument in extra_args".into());
        }
        // Support `--flag=value` syntax for allowlisted value flags.
        if let Some((flag, val)) = tok.split_once('=') {
            if !VALUE_FLAGS.contains(&flag) {
                return Err(format!(
                    "disallowed llama-server flag '{flag}' in extra_args"
                ));
            }
            if !is_safe_value(val) {
                return Err(format!("invalid value '{val}' for flag '{flag}'"));
            }
            i += 1;
            continue;
        }
        if BOOL_FLAGS.contains(&tok) {
            i += 1;
            continue;
        }
        if VALUE_FLAGS.contains(&tok) {
            let Some(val) = args.get(i + 1).map(|s| s.trim()) else {
                return Err(format!("flag '{tok}' requires a value"));
            };
            if !is_safe_value(val) {
                return Err(format!("invalid value '{val}' for flag '{tok}'"));
            }
            i += 2;
            continue;
        }
        return Err(format!(
            "disallowed llama-server flag '{tok}' in extra_args (only safe numeric/tuning flags are permitted via HTTP API)"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn validates_loopback_hosts_and_origins() {
        assert!(is_allowed_host("127.0.0.1:11435", None, &[]));
        assert!(is_allowed_host("localhost:11435", None, &[]));
        assert!(is_allowed_host("[::1]:11435", None, &[]));
        assert!(!is_allowed_host("evil.com:11435", None, &[]));
        assert!(!is_allowed_host("127.0.0.1.evil.com:11435", None, &[]));
        assert!(is_allowed_host(
            "kiln.lan:11435",
            Some("0.0.0.0"),
            &["kiln.lan".into()]
        ));
        assert!(!is_allowed_host(
            "evil.com:11435",
            Some("0.0.0.0"),
            &["kiln.lan".into()]
        ));

        assert!(is_allowed_origin(
            "http://127.0.0.1:11435",
            Some("127.0.0.1:11435"),
            None,
            &[]
        ));
        assert!(is_allowed_origin(
            "http://localhost:11435",
            Some("127.0.0.1:11435"),
            None,
            &[]
        ));
        // Foreign site or different local port MUST be rejected!
        assert!(!is_allowed_origin(
            "https://evil.com",
            Some("127.0.0.1:11435"),
            None,
            &[]
        ));
        assert!(!is_allowed_origin(
            "http://127.0.0.1:3000",
            Some("127.0.0.1:11435"),
            None,
            &[]
        ));
    }

    #[test]
    fn constant_time_token_check_and_ip_blocking() {
        assert!(constant_time_eq("abc123", "abc123"));
        assert!(!constant_time_eq("abc123", "abc124"));
        assert!(!constant_time_eq("abc123", "abc12"));

        // Loopback, private, link-local, CGNAT, and 0.0.0.0/8
        assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))));
        assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0))));
        assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(0, 0, 0, 1))));
        assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(0, 42, 0, 1))));
        assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10))));
        assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5))));
        assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))));
        assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))));

        // IPv6 loopback, mapped, IPv4-compatible, NAT64, 6to4 private
        assert!(is_blocked_ip(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert!(is_blocked_ip("::ffff:127.0.0.1".parse().unwrap()));
        assert!(is_blocked_ip("::127.0.0.1".parse().unwrap()));
        assert!(is_blocked_ip("::10.0.0.1".parse().unwrap()));
        assert!(is_blocked_ip("64:ff9b::127.0.0.1".parse().unwrap()));
        assert!(is_blocked_ip("64:ff9b::169.254.169.254".parse().unwrap()));
        assert!(is_blocked_ip("64:ff9b:1::1".parse().unwrap()));
        assert!(is_blocked_ip("2002:7f00:0001::1".parse().unwrap()));

        // Public IPs remain allowed
        assert!(!is_blocked_ip(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));
        assert!(!is_blocked_ip(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))));
        assert!(!is_blocked_ip("2606:4700:4700::1111".parse().unwrap()));
    }

    #[tokio::test]
    async fn blocks_ssrf_private_and_loopback_urls() {
        assert!(validate_public_url("http://127.0.0.1:11435/health")
            .await
            .is_err());
        assert!(validate_public_url("http://0.0.0.1:11435/health")
            .await
            .is_err());
        assert!(validate_public_url("http://[64:ff9b::127.0.0.1]/")
            .await
            .is_err());
        assert!(validate_public_url("http://[::127.0.0.1]/").await.is_err());
        assert!(validate_public_url("http://localhost:8080/admin")
            .await
            .is_err());
        assert!(
            validate_public_url("http://169.254.169.254/latest/meta-data/")
                .await
                .is_err()
        );
        assert!(validate_public_url("http://192.168.1.1/").await.is_err());
        assert!(validate_public_url("http://metadata.google.internal/")
            .await
            .is_err());
        assert!(validate_public_url("file:///etc/passwd").await.is_err());
        assert!(validate_public_url("https://1.1.1.1/").await.is_ok());
    }

    #[tokio::test]
    async fn filtering_dns_resolver_blocks_dns_rebinding_attack() {
        struct RebindingStub(AtomicUsize);
        impl Resolve for RebindingStub {
            fn resolve(&self, _name: Name) -> Resolving {
                let n = self.0.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    let ip = if n == 0 {
                        IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))
                    } else {
                        IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))
                    };
                    let iter: Addrs = Box::new(vec![SocketAddr::new(ip, 80)].into_iter());
                    Ok(iter)
                })
            }
        }

        let resolver = FilteringDnsResolver::new(RebindingStub(AtomicUsize::new(0)));
        // 1st lookup returns public 1.1.1.1 -> allowed
        let first = resolver
            .resolve("rebind.attacker.example".parse().unwrap())
            .await;
        assert!(first.is_ok(), "first public lookup should succeed");
        // 2nd lookup (DNS rebind) returns 127.0.0.1 -> BLOCKED at connect time!
        let second = resolver
            .resolve("rebind.attacker.example".parse().unwrap())
            .await;
        assert!(
            second.is_err(),
            "rebound lookup to 127.0.0.1 must be blocked"
        );
    }

    #[test]
    fn generates_deny_by_default_seatbelt_profile() {
        let prof = macos_seatbelt_profile(
            Path::new("/tmp/sb/work"),
            Path::new("/tmp/sb/env"),
            Path::new("/Users/tester"),
        );
        assert!(prof.contains("(deny default)"));
        assert!(!prof.contains("(allow default)"));
        assert!(prof.contains("(deny network*)"));
        assert!(prof.contains("/usr/bin/open"));
        assert!(prof.contains("/usr/bin/osascript"));
        assert!(prof.contains("/tmp/sb/work"));
        assert!(prof.contains("/Users/tester/.ssh"));
        assert!(prof.contains("/Users/tester/.config"));
    }

    #[test]
    fn validates_llama_extra_args_allowlist() {
        assert!(validate_llama_extra_args(&[]).is_ok());
        assert!(validate_llama_extra_args(&["-fa".into(), "off".into()]).is_ok());
        assert!(validate_llama_extra_args(&[
            "--reasoning-effort".into(),
            "low".into(),
            "--no-op-offload".into()
        ])
        .is_ok());
        assert!(validate_llama_extra_args(&["--threads=8".into()]).is_ok());
        // Dangerous flags MUST be rejected
        assert!(
            validate_llama_extra_args(&["--chat-template-file".into(), "/etc/passwd".into()])
                .is_err()
        );
        assert!(validate_llama_extra_args(&["--slot-save-path".into(), "/tmp".into()]).is_err());
        assert!(validate_llama_extra_args(&["--host".into(), "0.0.0.0".into()]).is_err());
        assert!(validate_llama_extra_args(&["--lora".into(), "/tmp/evil.gguf".into()]).is_err());
    }
}
