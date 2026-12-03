//! HTTP Bearer authentication and CORS origin collection.

use std::sync::Arc;

use axum::http::{HeaderMap, HeaderValue, header};
use subtle::ConstantTimeEq;

pub(super) const HTTP_AUTH_TOKEN_ENV: &str = "ASTRCODE_HTTP_TOKEN";

#[derive(Clone)]
pub(super) struct HttpAuth {
    token: Option<Arc<str>>,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum HttpAuthError {
    #[error("ASTRCODE_HTTP_TOKEN must be a non-empty HTTP Bearer token")]
    InvalidToken,
}

impl HttpAuth {
    pub(super) fn from_environment() -> Result<Self, HttpAuthError> {
        match std::env::var(HTTP_AUTH_TOKEN_ENV) {
            Ok(token) => Self::with_token(Some(token)),
            Err(std::env::VarError::NotPresent) => Ok(Self { token: None }),
            Err(std::env::VarError::NotUnicode(_)) => Err(HttpAuthError::InvalidToken),
        }
    }

    pub(super) fn with_token(token: Option<String>) -> Result<Self, HttpAuthError> {
        let Some(token) = token else {
            return Ok(Self { token: None });
        };
        if !valid_bearer_token(&token) {
            return Err(HttpAuthError::InvalidToken);
        }
        Ok(Self {
            token: Some(Arc::from(token)),
        })
    }

    pub(super) fn is_enabled(&self) -> bool {
        self.token.is_some()
    }

    pub(super) fn allows(&self, headers: &HeaderMap) -> bool {
        let Some(expected) = &self.token else {
            return true;
        };
        let mut authorization = headers.get_all(header::AUTHORIZATION).iter();
        let Some(value) = authorization.next() else {
            return false;
        };
        if authorization.next().is_some() {
            return false;
        }
        let Ok(value) = value.to_str() else {
            return false;
        };
        let Some((scheme, provided)) = value.split_once(' ') else {
            return false;
        };
        scheme.eq_ignore_ascii_case("Bearer")
            && bool::from(expected.as_bytes().ct_eq(provided.as_bytes()))
    }
}

fn valid_bearer_token(token: &str) -> bool {
    let unpadded = token.trim_end_matches('=');
    !unpadded.is_empty()
        && unpadded.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'+' | b'/')
        })
}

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
#[cfg(test)]
mod tests {
    use axum::http::{HeaderMap, HeaderValue, header};

    use super::HttpAuth;

    #[test]
    fn bearer_validation_requires_exactly_one_matching_authorization_header() {
        let auth = HttpAuth::with_token(Some("test-token".into())).unwrap();
        let mut headers = HeaderMap::new();

        assert!(!auth.allows(&headers));
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Basic test-token"),
        );
        assert!(!auth.allows(&headers));
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer wrong-token"),
        );
        assert!(!auth.allows(&headers));
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer test-token extra"),
        );
        assert!(!auth.allows(&headers));
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("bearer test-token"),
        );
        assert!(auth.allows(&headers));

        headers.append(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer test-token"),
        );
        assert!(!auth.allows(&headers));
    }
}
