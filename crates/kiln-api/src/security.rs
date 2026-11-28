//! Security controls for Kiln:
//! 1. Strict same-origin CORS (no `Access-Control-Allow-Origin: *`) & Host/Origin DNS-rebinding guard.
//! 2. Persistent first-run authentication token (`~/.config/kiln/token`, mode `0600`) required on `/kiln/*` & `/mcp`.
//! 3. SSRF protection blocking private, loopback, link-local, CGNAT, and cloud metadata IPs in `web_fetch` / URL ingest.
//! 4. macOS kernel Seatbelt (`sandbox-exec`) profile generation for opted-in sandbox shell execution.

use crate::{oai_error, AppState};
use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderValue, Method, Request, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use kiln_core::registry::sha256_hex;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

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
        std::fs::write(path, content)
    }
}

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

/// Validate `Host` header against DNS rebinding (only loopback or explicitly configured bind host).
pub fn is_allowed_host(host: &str, configured_bind_host: Option<&str>) -> bool {
    let name = strip_port(host).to_ascii_lowercase();
    if matches!(name.as_str(), "127.0.0.1" | "localhost" | "::1") {
        return true;
    }
    if let Some(cfg) = configured_bind_host {
        let cfg_low = cfg.trim().to_ascii_lowercase();
        if !cfg_low.is_empty() && cfg_low != "0.0.0.0" && cfg_low != "::" && name == cfg_low {
            return true;
        }
    }
    false
}

/// Validate browser `Origin` header: ONLY Kiln's own loopback origin (same port as request Host).
pub fn is_allowed_origin(
    origin: &str,
    req_host: Option<&str>,
    configured_bind_host: Option<&str>,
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
    if !is_allowed_host(clean_host, configured_bind_host) {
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

fn requires_token(path: &str, method: &Method) -> bool {
    if path == "/mcp" || path.starts_with("/mcp/") {
        return true;
    }
    if path.starts_with("/kiln/") {
        // Sandboxed preview assets are read-only static files served inside `sandbox="allow-scripts"`
        // with `connect-src 'none'`; they have an opaque null origin and cannot access `/kiln/*`.
        if *method == Method::GET && path.contains("/preview") && path.starts_with("/kiln/sandbox/")
        {
            return false;
        }
        return true;
    }
    false
}

/// Core security middleware:
/// - Blocks DNS rebinding via strict `Host` validation
/// - Replaces wildcard CORS with strict same-origin reflection
/// - Blocks cross-origin mutating requests (`POST`/`PUT`/`PATCH`/`DELETE`)
/// - Requires bearer/header/cookie token on `/kiln/*` and `/mcp`
pub async fn security_middleware(
    State(st): State<Arc<AppState>>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let bind_host = st.sup.config_snapshot().server.host;
    let host_hdr = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(String::from);

    if let Some(ref h) = host_hdr {
        if !is_allowed_host(h, bind_host.as_deref()) {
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
        Some(o) => is_allowed_origin(o, host_hdr.as_deref(), bind_host.as_deref()),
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
    if requires_token(path, req.method())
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

/// Returns true if an IP address is private, loopback, link-local, CGNAT, multicast, or cloud metadata.
pub fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_blocked_v4(v4);
            }
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || is_ipv6_ula(v6)
                || is_ipv6_link_local(v6)
        }
    }
}

fn is_blocked_v4(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    v4.is_loopback()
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

/// Validate a URL for SSRF safety before fetching: blocks non-HTTP(S), localhost, private/internal
/// hostnames, and resolves DNS to ensure every target IP is publicly routable.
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
    let mut resolved_any = false;
    for sa in addrs {
        resolved_any = true;
        if is_blocked_ip(sa.ip()) {
            return Err(format!(
                "blocked host '{host}' resolving to private/loopback IP {} (SSRF protection)",
                sa.ip()
            ));
        }
    }
    if !resolved_any {
        return Err(format!("DNS returned no addresses for '{host}'"));
    }
    Ok(url)
}

/// Build an Apple Seatbelt SBPL profile for `/usr/bin/sandbox-exec` restricting writes to the
/// sandbox directory, blocking all network access, and denying reads to sensitive credential folders.
pub fn macos_seatbelt_profile(root: &Path, env_dir: &Path, home: &Path) -> String {
    let esc = |p: &Path| {
        p.to_string_lossy()
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
    };
    let root_s = esc(root);
    let env_s = esc(env_dir);
    let ssh_s = esc(&home.join(".ssh"));
    let aws_s = esc(&home.join(".aws"));
    let gnupg_s = esc(&home.join(".gnupg"));
    let kiln_cfg_s = esc(&home.join(".config").join("kiln"));
    let keychains_s = esc(&home.join("Library").join("Keychains"));
    format!(
        "(version 1)\n\
         (allow default)\n\
         (deny network*)\n\
         (deny file-write*)\n\
         (allow file-write* (subpath \"{root_s}\") (subpath \"{env_s}\") (literal \"/dev/null\") (literal \"/dev/tty\"))\n\
         (deny file-read* (subpath \"{ssh_s}\") (subpath \"{aws_s}\") (subpath \"{gnupg_s}\") (subpath \"{kiln_cfg_s}\") (subpath \"{keychains_s}\"))\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_loopback_hosts_and_origins() {
        assert!(is_allowed_host("127.0.0.1:11435", None));
        assert!(is_allowed_host("localhost:11435", None));
        assert!(is_allowed_host("[::1]:11435", None));
        assert!(!is_allowed_host("evil.com:11435", None));
        assert!(!is_allowed_host("127.0.0.1.evil.com:11435", None));

        assert!(is_allowed_origin(
            "http://127.0.0.1:11435",
            Some("127.0.0.1:11435"),
            None
        ));
        assert!(is_allowed_origin(
            "http://localhost:11435",
            Some("127.0.0.1:11435"),
            None
        ));
        // Foreign site or different local port MUST be rejected!
        assert!(!is_allowed_origin(
            "https://evil.com",
            Some("127.0.0.1:11435"),
            None
        ));
        assert!(!is_allowed_origin(
            "http://127.0.0.1:3000",
            Some("127.0.0.1:11435"),
            None
        ));
    }

    #[test]
    fn constant_time_token_check_and_ip_blocking() {
        assert!(constant_time_eq("abc123", "abc123"));
        assert!(!constant_time_eq("abc123", "abc124"));
        assert!(!constant_time_eq("abc123", "abc12"));

        assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))));
        assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10))));
        assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5))));
        assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))));
        assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))));
        assert!(is_blocked_ip(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert!(!is_blocked_ip(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));
        assert!(!is_blocked_ip(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))));
    }

    #[tokio::test]
    async fn blocks_ssrf_private_and_loopback_urls() {
        assert!(validate_public_url("http://127.0.0.1:11435/health")
            .await
            .is_err());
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

    #[test]
    fn generates_seatbelt_profile() {
        let prof = macos_seatbelt_profile(
            Path::new("/tmp/sb/work"),
            Path::new("/tmp/sb/env"),
            Path::new("/Users/tester"),
        );
        assert!(prof.contains("(deny network*)"));
        assert!(prof.contains("(deny file-write*)"));
        assert!(prof.contains("/tmp/sb/work"));
        assert!(prof.contains("/Users/tester/.ssh"));
        assert!(prof.contains("/Users/tester/.config/kiln"));
    }
}
