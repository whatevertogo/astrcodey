//! CORS 来源收集与 WebSocket Origin 校验。HTTP 鉴权已停用，token 管道已移除。

use axum::{
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::Response,
};

use super::{HttpState, error_response};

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
            if let Ok(hv) = origin.trim().parse::<HeaderValue>() {
                origins.push(hv);
            }
        }
    }
    origins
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
