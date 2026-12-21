//! CORS 来源收集、HTTP/WebSocket Origin 校验与 JSON Content-Type 校验。HTTP 鉴权已停用，token
//! 管道已移除。

use axum::{
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::Next,
    response::Response,
};

use crate::http::{HttpState, daemon::is_loopback_host_header, error_response};

pub(super) fn collect_allowed_origins() -> Vec<HeaderValue> {
    let mut origins = vec![
        "http://localhost:5173",
        "http://localhost:3000",
        "http://127.0.0.1:5173",
        "http://127.0.0.1:3000",
        "tauri://localhost",
        "http://tauri.localhost",
        "https://tauri.localhost",
    ]
    .into_iter()
    .filter_map(|s| s.parse::<HeaderValue>().ok())
    .collect::<Vec<_>>();
    if let Ok(extra) = std::env::var("ASTRCODE_CORS_ORIGINS") {
        for origin in extra.split(',') {
            let trimmed = origin.trim();
            if !trimmed.is_empty()
                && let Ok(hv) = trimmed.parse::<HeaderValue>()
            {
                origins.push(hv);
            }
        }
    }
    origins
}

fn is_loopback_http_origin(raw_origin: &str) -> bool {
    let Some((scheme, authority)) = raw_origin.trim().split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
    if authority.is_empty()
        || authority
            .bytes()
            .any(|b| matches!(b, b'/' | b'?' | b'#' | b'@') || b.is_ascii_whitespace())
    {
        return false;
    }
    is_loopback_host_header(authority)
}

fn is_allowed_http_origin(state: &HttpState, origin: &HeaderValue) -> bool {
    state.allowed_origins.contains(origin) || origin.to_str().is_ok_and(is_loopback_http_origin)
}

/// Blocks cross-site browser requests with a disallowed `Origin` header on all state-mutating
/// HTTP methods (`POST`, `PUT`, `PATCH`, `DELETE`), including CORS simple requests that skip
/// preflight. Native clients that omit `Origin` are allowed.
pub(super) async fn enforce_allowed_http_origin(
    State(state): State<HttpState>,
    request: Request,
    next: Next,
) -> Response {
    if matches!(
        *request.method(),
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    ) && let Some(origin) = request.headers().get(header::ORIGIN)
        && !is_allowed_http_origin(&state, origin)
    {
        return error_response(
            StatusCode::FORBIDDEN,
            "origin_not_allowed",
            "HTTP origin is not allowed",
        );
    }
    next.run(request).await
}

/// Rejects requests whose `Content-Type` header is missing or not `application/json`, preventing
/// CORS simple-request CSRF against handlers that extract raw `Bytes`.
pub(in crate::http) fn require_json_content_type(headers: &HeaderMap) -> Option<Response> {
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|raw| raw.split(';').next())
        .map(str::trim)
        .is_some_and(|essence| essence.eq_ignore_ascii_case("application/json"));
    if is_json {
        return None;
    }
    Some(error_response(
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        "unsupported_media_type",
        "Content-Type must be application/json",
    ))
}

/// Browsers skip CORS preflight before WebSocket upgrades. Enforce the same Origin allowlist as
/// `CorsLayer` while allowing native clients that omit `Origin`.
pub(super) fn reject_disallowed_ws_origin(
    state: &HttpState,
    headers: &HeaderMap,
) -> Option<Response> {
    let origin = headers.get(header::ORIGIN)?;
    if state.allowed_origins.contains(origin) {
        return None;
    }
    Some(error_response(
        StatusCode::FORBIDDEN,
        "origin_not_allowed",
        "WebSocket origin is not allowed",
    ))
}
