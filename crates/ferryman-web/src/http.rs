//! HTTP error mapping, proxy identity extraction, security/caching headers, and Lazycat tickets.

use super::AppState;
use axum::Json;
use axum::body::Body;
use axum::extract::Request;
#[cfg(feature = "lazycat")]
use axum::extract::State;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use ferryman::error::CoreError;
use futures::StreamExt;
use serde_json::json;
use sha2::{Digest, Sha256};
#[cfg(feature = "lazycat")]
use std::time::Duration;

pub(crate) type AppResult = std::result::Result<Response, AppError>;

#[derive(Debug)]
pub(crate) struct AppError(pub(crate) StatusCode, pub(crate) String);

impl AppError {
    pub(crate) fn new(s: StatusCode, m: impl Into<String>) -> Self {
        Self(s, m.into())
    }
    pub(crate) fn bad(m: impl std::fmt::Display) -> Self {
        Self(StatusCode::BAD_REQUEST, format!("{m:#}"))
    }
    pub(crate) fn conflict(m: impl std::fmt::Display) -> Self {
        Self(StatusCode::CONFLICT, format!("{m:#}"))
    }
    pub(crate) fn not_found(m: impl std::fmt::Display) -> Self {
        Self(StatusCode::NOT_FOUND, format!("{m:#}"))
    }
    pub(crate) fn internal(m: impl std::fmt::Display) -> Self {
        Self(StatusCode::INTERNAL_SERVER_ERROR, m.to_string())
    }
}

impl From<CoreError> for AppError {
    fn from(e: CoreError) -> Self {
        Self(StatusCode::BAD_REQUEST, e.to_string())
    }
}

impl From<anyhow::Error> for AppError {
    fn from(e: anyhow::Error) -> Self {
        Self(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

pub(crate) struct UserIdentity {
    pub(crate) uid: String,
    pub(crate) owner: String,
}

pub(crate) fn user_identity(
    h: &HeaderMap,
    allow_local: bool,
) -> std::result::Result<UserIdentity, StatusCode> {
    #[cfg(feature = "lazycat")]
    let hdr = h
        .get("x-hc-user-id")
        .or_else(|| h.get("safe_uid"))
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.is_empty());
    #[cfg(not(feature = "lazycat"))]
    let hdr = h
        .get("safe_uid")
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.is_empty());
    let uid = hdr
        .map(str::to_owned)
        .or_else(|| allow_local.then(|| "local-development-user".into()))
        .ok_or(StatusCode::UNAUTHORIZED)?;
    if matches!(uid.as_str(), "." | "..") || uid.contains(['/', '\\', '\0']) {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(UserIdentity {
        owner: hex::encode(&Sha256::digest(uid.as_bytes())[..16]),
        uid,
    })
}

impl axum::extract::FromRequestParts<AppState> for UserIdentity {
    type Rejection = AppError;
    async fn from_request_parts(
        p: &mut axum::http::request::Parts,
        s: &AppState,
    ) -> std::result::Result<Self, Self::Rejection> {
        user_identity(&p.headers, s.config.allow_local_user)
            .map_err(|c| AppError::new(c, "missing or invalid user identity"))
    }
}

/// Block cross-origin browser state-changing requests (CSRF protection).
///
/// Enforces `Sec-Fetch-Site` (`same-origin`/`none`) and `Origin`/`Referer` host matching on
/// non-safe HTTP methods while allowing direct non-browser API clients that omit browser headers.
pub(crate) async fn csrf_protect(req: Request, next: Next) -> Response {
    if matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS) {
        return next.run(req).await;
    }
    let headers = req.headers();
    if let Some(sfs) = headers
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        && !sfs.eq_ignore_ascii_case("same-origin")
        && !sfs.eq_ignore_ascii_case("none")
    {
        return AppError::new(StatusCode::FORBIDDEN, "cross-origin request blocked")
            .into_response();
    }
    let expected_hosts = expected_request_hosts(headers);
    if let Some(origin) = headers.get(header::ORIGIN) {
        let ok = origin
            .to_str()
            .ok()
            .is_some_and(|o| url_matches_hosts(o, &expected_hosts));
        if !ok {
            return AppError::new(StatusCode::FORBIDDEN, "cross-origin request blocked")
                .into_response();
        }
    } else if let Some(referer) = headers.get(header::REFERER) {
        let ok = referer
            .to_str()
            .ok()
            .is_some_and(|r| url_matches_hosts(r, &expected_hosts));
        if !ok {
            return AppError::new(StatusCode::FORBIDDEN, "cross-origin request blocked")
                .into_response();
        }
    }
    next.run(req).await
}

fn expected_request_hosts(headers: &HeaderMap) -> Vec<String> {
    let mut hosts = Vec::new();
    for name in [HeaderName::from_static("x-forwarded-host"), header::HOST] {
        if let Some(val) = headers.get(&name).and_then(|v| v.to_str().ok()) {
            let candidate = val.split(',').next().unwrap_or("").trim();
            if !candidate.is_empty() {
                hosts.push(candidate.to_ascii_lowercase());
            }
        }
    }
    hosts
}

fn url_matches_hosts(raw_url: &str, expected_hosts: &[String]) -> bool {
    if expected_hosts.is_empty() {
        return false;
    }
    let Ok(url) = reqwest::Url::parse(raw_url.trim()) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let host_lc = host.to_ascii_lowercase();
    let default_port: u16 = if url.scheme() == "https" { 443 } else { 80 };
    let port = url.port();
    expected_hosts.iter().any(|expected| match port {
        Some(p) => *expected == format!("{host_lc}:{p}"),
        None => *expected == host_lc || *expected == format!("{host_lc}:{default_port}"),
    })
}

const MAX_MULTIPART_CONTROL_BYTES: usize = 64 * 1024;

/// Bound multipart preamble, part-header, and epilogue bytes before `multer` buffers them in RAM.
pub(crate) async fn guard_multipart_framing(req: Request, next: Next) -> Response {
    if *req.method() != Method::POST {
        return next.run(req).await;
    }
    let Some(boundary) = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(extract_multipart_boundary)
    else {
        return next.run(req).await;
    };
    let (parts, body) = req.into_parts();
    let mut guard = MultipartFramingGuard::new(boundary);
    let stream = body.into_data_stream().map(move |item| match item {
        Ok(bytes) => {
            guard
                .feed(&bytes)
                .map_err(|msg| axum::Error::new(std::io::Error::other(msg)))?;
            Ok(bytes)
        }
        Err(e) => Err(e),
    });
    next.run(Request::from_parts(parts, Body::from_stream(stream)))
        .await
}

fn extract_multipart_boundary(content_type: &str) -> Option<String> {
    let lower = content_type.to_ascii_lowercase();
    if !lower.trim_start().starts_with("multipart/") {
        return None;
    }
    for param in content_type.split(';').skip(1) {
        let Some((k, v)) = param.split_once('=') else {
            continue;
        };
        if k.trim().eq_ignore_ascii_case("boundary") {
            let trimmed = v.trim();
            let unquoted = trimmed
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or(trimmed);
            if !unquoted.is_empty() && unquoted.len() <= 256 {
                return Some(unquoted.to_owned());
            }
        }
    }
    None
}

enum MpStage {
    FindingFirst,
    AfterBoundary,
    ReadingHeaders,
    InBody,
    Epilogue,
}

struct MultipartFramingGuard {
    first_marker: Vec<u8>,
    body_marker: Vec<u8>,
    stage: MpStage,
    stage_bytes: usize,
    tail: Vec<u8>,
}

impl MultipartFramingGuard {
    fn new(boundary: String) -> Self {
        let first_marker = format!("--{boundary}").into_bytes();
        let body_marker = format!("\n--{boundary}").into_bytes();
        Self {
            first_marker,
            body_marker,
            stage: MpStage::FindingFirst,
            stage_bytes: 0,
            tail: Vec::new(),
        }
    }

    fn feed(&mut self, chunk: &[u8]) -> Result<(), &'static str> {
        let mut data = std::mem::take(&mut self.tail);
        data.extend_from_slice(chunk);
        let mut pos = 0usize;
        loop {
            let rem = &data[pos..];
            match self.stage {
                MpStage::FindingFirst => {
                    if let Some(idx) = find_bytes(rem, &self.first_marker) {
                        if self.stage_bytes + idx > MAX_MULTIPART_CONTROL_BYTES {
                            return Err("multipart preamble exceeds limit");
                        }
                        pos += idx + self.first_marker.len();
                        self.stage = MpStage::AfterBoundary;
                        self.stage_bytes = 0;
                    } else {
                        let keep = self.first_marker.len().saturating_sub(1).min(rem.len());
                        self.stage_bytes += rem.len() - keep;
                        if self.stage_bytes + keep > MAX_MULTIPART_CONTROL_BYTES {
                            return Err("multipart preamble exceeds limit");
                        }
                        self.tail = rem[rem.len() - keep..].to_vec();
                        return Ok(());
                    }
                }
                MpStage::AfterBoundary => {
                    if rem.len() < 2 {
                        self.tail = rem.to_vec();
                        return Ok(());
                    }
                    if rem.starts_with(b"--") {
                        pos += 2;
                        self.stage = MpStage::Epilogue;
                        self.stage_bytes = 0;
                    } else {
                        self.stage = MpStage::ReadingHeaders;
                        self.stage_bytes = 0;
                    }
                }
                MpStage::ReadingHeaders => {
                    let end = find_bytes(rem, b"\r\n\r\n")
                        .map(|i| (i, 4))
                        .into_iter()
                        .chain(find_bytes(rem, b"\n\n").map(|i| (i, 2)))
                        .min_by_key(|&(i, _)| i);
                    if let Some((idx, sep_len)) = end {
                        if self.stage_bytes + idx + sep_len > MAX_MULTIPART_CONTROL_BYTES {
                            return Err("multipart part headers exceed limit");
                        }
                        pos += idx + sep_len;
                        self.stage = MpStage::InBody;
                        self.stage_bytes = 0;
                    } else {
                        let keep = 3usize.min(rem.len());
                        self.stage_bytes += rem.len() - keep;
                        if self.stage_bytes + keep > MAX_MULTIPART_CONTROL_BYTES {
                            return Err("multipart part headers exceed limit");
                        }
                        self.tail = rem[rem.len() - keep..].to_vec();
                        return Ok(());
                    }
                }
                MpStage::InBody => {
                    if let Some(idx) = find_bytes(rem, &self.body_marker) {
                        pos += idx + self.body_marker.len();
                        self.stage = MpStage::AfterBoundary;
                        self.stage_bytes = 0;
                    } else {
                        let keep = self.body_marker.len().saturating_sub(1).min(rem.len());
                        self.tail = rem[rem.len() - keep..].to_vec();
                        return Ok(());
                    }
                }
                MpStage::Epilogue => {
                    self.stage_bytes += rem.len();
                    if self.stage_bytes > MAX_MULTIPART_CONTROL_BYTES {
                        return Err("multipart epilogue exceeds limit");
                    }
                    return Ok(());
                }
            }
        }
    }
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Apply baseline security headers and content-hashed asset caching.
///
/// Vite emits immutable content-hashed bundles under `/assets/*`; all HTML and
/// API responses remain `no-cache` so updates take effect immediately.
pub(crate) async fn response_headers(req: Request, next: Next) -> Response {
    let is_hashed_asset = req.uri().path().starts_with("/assets/");
    let mut res = next.run(req).await;
    let cache_control = if is_hashed_asset && res.status().is_success() {
        HeaderValue::from_static("public, max-age=31536000, immutable")
    } else {
        HeaderValue::from_static("no-cache")
    };
    let headers = res.headers_mut();
    headers.insert(header::CACHE_CONTROL, cache_control);
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    headers.insert(
        HeaderName::from_static("x-frame-options"),
        HeaderValue::from_static("SAMEORIGIN"),
    );
    res
}

#[cfg(feature = "lazycat")]
pub(crate) async fn capture_ticket(
    State(s): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    if let (Ok(id), Some(t)) = (
        user_identity(req.headers(), s.config.allow_local_user),
        req.headers()
            .get("x-hc-user-ticket")
            .filter(|v| v.to_str().is_ok_and(|s| !s.trim().is_empty())),
    ) {
        let mut map = s.delegate_tickets.lock().await;
        map.retain(|_, (_, ts)| ts.elapsed() < Duration::from_secs(900));
        if map.len() < 1024 || map.contains_key(&id.owner) {
            let mut tok = t.clone();
            tok.set_sensitive(true);
            map.insert(id.owner, (tok, std::time::Instant::now()));
        }
    }
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, middleware, routing::get};

    #[tokio::test]
    async fn response_headers_distinguish_hashed_assets_and_apply_security_headers() {
        let app = Router::new()
            .route("/assets/app-abc123.js", get(|| async { "console.log(1)" }))
            .route("/api/config", get(|| async { "{}" }))
            .layer(middleware::from_fn(response_headers));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        ferryman::engine::ensure_tls_provider();
        let client = reqwest::Client::new();

        let asset = client
            .get(format!("http://{addr}/assets/app-abc123.js"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            asset.headers().get(header::CACHE_CONTROL).unwrap(),
            "public, max-age=31536000, immutable"
        );
        assert_eq!(
            asset.headers().get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
            "nosniff"
        );
        assert_eq!(
            asset.headers().get(header::REFERRER_POLICY).unwrap(),
            "same-origin"
        );
        assert_eq!(
            asset.headers().get("x-frame-options").unwrap(),
            "SAMEORIGIN"
        );

        let api = client
            .get(format!("http://{addr}/api/config"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            api.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-cache"
        );

        let missing = client
            .get(format!("http://{addr}/assets/missing.js"))
            .send()
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            missing.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-cache"
        );

        server.abort();
    }

    #[tokio::test]
    async fn csrf_and_multipart_framing_guard_reject_abuses() {
        use axum::routing::post;

        let app = Router::new()
            .route(
                "/api/jobs",
                post(|mut mp: axum::extract::Multipart| async move {
                    while let Some(field) = mp
                        .next_field()
                        .await
                        .map_err(|e| AppError::bad(e.to_string()))?
                    {
                        let _ = field.bytes().await;
                    }
                    Ok::<_, AppError>("ok")
                })
                .layer::<_, std::convert::Infallible>(middleware::from_fn(guard_multipart_framing)),
            )
            .layer(middleware::from_fn(csrf_protect));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        ferryman::engine::ensure_tls_provider();
        let client = reqwest::Client::new();
        let url = format!("http://{addr}/api/jobs");

        // Cross-site Sec-Fetch-Site and mismatched Origin are blocked with 403.
        let cross = client
            .post(&url)
            .header("Sec-Fetch-Site", "cross-site")
            .header("Origin", "https://evil.example")
            .send()
            .await
            .unwrap();
        assert_eq!(cross.status(), StatusCode::FORBIDDEN);

        let bad_origin = client
            .post(&url)
            .header("Origin", "null")
            .send()
            .await
            .unwrap();
        assert_eq!(bad_origin.status(), StatusCode::FORBIDDEN);

        // Oversized multipart preamble without boundary is rejected instead of buffered unboundedly.
        let preamble_attack = client
            .post(&url)
            .header("Origin", format!("http://{addr}"))
            .header("Sec-Fetch-Site", "same-origin")
            .header("Content-Type", "multipart/form-data; boundary=TESTBOUND")
            .body(vec![b'A'; MAX_MULTIPART_CONTROL_BYTES + 4096])
            .send()
            .await
            .unwrap();
        assert_eq!(preamble_attack.status(), StatusCode::BAD_REQUEST);

        // Oversized part headers without CRLFCRLF are rejected.
        let mut hdr_attack = b"--TESTBOUND\r\nContent-Disposition: ".to_vec();
        hdr_attack.extend(std::iter::repeat_n(
            b'B',
            MAX_MULTIPART_CONTROL_BYTES + 4096,
        ));
        let hdr_resp = client
            .post(&url)
            .header("Content-Type", "multipart/form-data; boundary=TESTBOUND")
            .body(hdr_attack)
            .send()
            .await
            .unwrap();
        assert_eq!(hdr_resp.status(), StatusCode::BAD_REQUEST);

        // Legitimate same-origin multipart upload succeeds.
        let valid_body = "--TESTBOUND\r\nContent-Disposition: form-data; name=\"target\"\r\n\r\nzh\r\n--TESTBOUND--\r\n";
        let ok = client
            .post(&url)
            .header("Origin", format!("http://{addr}"))
            .header("Sec-Fetch-Site", "same-origin")
            .header("Content-Type", "multipart/form-data; boundary=TESTBOUND")
            .body(valid_body)
            .send()
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);

        server.abort();
    }
}
