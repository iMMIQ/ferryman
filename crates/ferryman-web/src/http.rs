//! HTTP error mapping, proxy identity extraction, security/caching headers, and Lazycat tickets.

use super::AppState;
use axum::Json;
use axum::extract::Request;
#[cfg(feature = "lazycat")]
use axum::extract::State;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use ferryman::error::CoreError;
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
}
