//! Trust-boundary validation and OS-native launching for external URLs.
//!
//! All external URL openings — whether initiated from frontend IPC (`open_external_url`),
//! WebView new-window requests (`on_new_window`), or unexpected top-level navigations
//! (`on_navigation`) — funnel through [`ValidatedExternalUrl`] so only vetted `http`,
//! `https`, and `mailto` targets ever reach the OS shell launcher.

use std::{fmt, time::Duration};

use url::{Host, Url};

/// Caps serialized UTF-8 URL length before handing off to OS shell launchers (e.g. Win32
/// `ShellExecuteExW`).
const MAX_EXTERNAL_URL_LEN: usize = 8192;

/// Bounds how long IPC waits for an OS URL launcher before reporting failure to the UI.
const OPEN_URL_TIMEOUT: Duration = Duration::from_secs(5);

#[cfg(debug_assertions)]
const DEV_SERVER_PORT: u16 = 5173;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExternalUrlError {
    Empty,
    TooLong { max: usize },
    ControlCharacters,
    InvalidUrl(url::ParseError),
    UnsupportedScheme(String),
    MissingHost,
    InternalHost(String),
    EmptyMailtoTarget,
}

impl fmt::Display for ExternalUrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("外部链接不能为空"),
            Self::TooLong { max } => write!(f, "外部链接长度超过上限 ({max} 字节)"),
            Self::ControlCharacters => f.write_str("外部链接包含非法控制字符"),
            Self::InvalidUrl(err) => write!(f, "外部链接格式无效: {err}"),
            Self::UnsupportedScheme(scheme) => {
                write!(
                    f,
                    "不支持打开 `{scheme}:` 协议链接，仅允许 http/https/mailto"
                )
            },
            Self::MissingHost => f.write_str("外部链接缺少有效主机名"),
            Self::InternalHost(host) => write!(f, "禁止在外部浏览器打开应用内部主机 `{host}`"),
            Self::EmptyMailtoTarget => f.write_str("mailto 链接缺少收件人或参数"),
        }
    }
}

impl std::error::Error for ExternalUrlError {}

/// A parsed URL guaranteed to satisfy AstrCode's external-launch allowlist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedExternalUrl(Url);

impl ValidatedExternalUrl {
    /// Parses and validates a raw URL string received across an untrusted boundary (such as IPC).
    pub fn parse(raw: &str) -> Result<Self, ExternalUrlError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(ExternalUrlError::Empty);
        }
        // Check raw bytes before WHATWG parsing because `Url::parse` silently strips ASCII
        // tabs/newlines.
        validate_url_str_bounds(trimmed)?;
        let parsed = Url::parse(trimmed).map_err(ExternalUrlError::InvalidUrl)?;
        Self::from_url(&parsed)
    }

    /// Validates an already-parsed [`Url`] (e.g. from Tauri WebView navigation callbacks).
    pub fn from_url(url: &Url) -> Result<Self, ExternalUrlError> {
        validate_url_str_bounds(url.as_str())?;

        match url.scheme() {
            "http" | "https" => {
                let host = url
                    .host_str()
                    .filter(|h| !h.is_empty())
                    .ok_or(ExternalUrlError::MissingHost)?;
                if is_tauri_internal_host(host) {
                    return Err(ExternalUrlError::InternalHost(host.to_owned()));
                }
                Ok(Self(url.clone()))
            },
            "mailto" => {
                let has_recipient = !url.path().trim().is_empty();
                let has_query = url.query().is_some_and(|q| !q.trim().is_empty());
                if !has_recipient && !has_query {
                    return Err(ExternalUrlError::EmptyMailtoTarget);
                }
                Ok(Self(url.clone()))
            },
            other => Err(ExternalUrlError::UnsupportedScheme(other.to_owned())),
        }
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    pub fn scheme(&self) -> &str {
        self.0.scheme()
    }

    pub fn host_str(&self) -> Option<&str> {
        self.0.host_str()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NavigationDecision {
    AllowInWebview,
    OpenExternal(ValidatedExternalUrl),
    Block,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NewWindowDecision {
    OpenExternal(ValidatedExternalUrl),
    Deny,
}

/// Decides how a WebView navigation should be handled.
///
/// Only AstrCode's own origins (`tauri:`, `tauri.localhost`, browser-internal `about:`/`blob:`,
/// the attached local daemon port for extension iframes, and the Vite dev server in debug builds)
/// stay in the WebView. All other HTTP(S) destinations — including unrelated loopback services —
/// and `mailto:` links are sent to the system handler instead of replacing the app UI.
pub fn classify_navigation(url: &Url, allowed_daemon_port: Option<u16>) -> NavigationDecision {
    if is_webview_app_url(url, allowed_daemon_port) {
        return NavigationDecision::AllowInWebview;
    }
    match ValidatedExternalUrl::from_url(url) {
        Ok(validated) => NavigationDecision::OpenExternal(validated),
        Err(_) => NavigationDecision::Block,
    }
}

/// Decides how a WebView new-window request (`target="_blank"`, `window.open`, or native
/// "Open in new window") should be handled.
///
/// Explicit new-window requests to loopback ports such as `http://127.0.0.1:3000` open in the
/// external browser so users can preview local apps there.
pub fn classify_new_window(url: &Url) -> NewWindowDecision {
    match ValidatedExternalUrl::from_url(url) {
        Ok(validated) => NewWindowDecision::OpenExternal(validated),
        Err(_) => NewWindowDecision::Deny,
    }
}

/// Opens a validated external URL in the OS default handler on a bounded blocking task.
pub async fn open_url_async(url: ValidatedExternalUrl) -> Result<(), String> {
    let scheme = url.scheme().to_owned();
    let host = url.host_str().map(str::to_owned);
    let target = url.as_str().to_owned();

    let launch_task = tokio::task::spawn_blocking(move || open::that_detached(&target));
    match tokio::time::timeout(OPEN_URL_TIMEOUT, launch_task).await {
        Ok(Ok(Ok(()))) => {
            tracing::debug!(%scheme, ?host, "opened external URL via IPC");
            Ok(())
        },
        Ok(Ok(Err(error))) => {
            tracing::warn!(%error, %scheme, ?host, "failed to launch external URL");
            Err(format!("无法调用系统默认应用打开链接: {error}"))
        },
        Ok(Err(error)) => {
            tracing::warn!(
                %error,
                %scheme,
                ?host,
                "external URL launcher task panicked or was cancelled"
            );
            Err(format!("打开外部链接任务异常: {error}"))
        },
        Err(_) => {
            tracing::warn!(
                timeout_secs = OPEN_URL_TIMEOUT.as_secs(),
                %scheme,
                ?host,
                "external URL launcher timed out"
            );
            Err(format!(
                "调用系统默认应用超时 ({}s)，请复制链接后在浏览器打开",
                OPEN_URL_TIMEOUT.as_secs()
            ))
        },
    }
}

/// Launches a validated external URL without blocking WebView event callbacks.
pub fn open_url_in_background(url: ValidatedExternalUrl, source: &'static str) {
    let scheme = url.scheme().to_owned();
    let host = url.host_str().map(str::to_owned);
    let target = url.as_str().to_owned();

    tauri::async_runtime::spawn_blocking(move || match open::that_detached(&target) {
        Ok(()) => {
            tracing::debug!(%source, %scheme, ?host, "opened external URL from WebView callback");
        },
        Err(error) => {
            tracing::warn!(
                %source,
                %scheme,
                ?host,
                %error,
                "failed to open external URL from WebView callback"
            );
        },
    });
}

fn validate_url_str_bounds(value: &str) -> Result<(), ExternalUrlError> {
    if value.len() > MAX_EXTERNAL_URL_LEN {
        return Err(ExternalUrlError::TooLong {
            max: MAX_EXTERNAL_URL_LEN,
        });
    }
    if value.bytes().any(|b| b <= 0x1f || b == 0x7f) {
        return Err(ExternalUrlError::ControlCharacters);
    }
    Ok(())
}

fn has_ascii_suffix_ignore_case(value: &str, suffix: &str) -> bool {
    value.len() > suffix.len()
        && value.as_bytes()[value.len() - suffix.len()..].eq_ignore_ascii_case(suffix.as_bytes())
}

fn is_tauri_internal_host(host: &str) -> bool {
    let normalized = host.trim_end_matches('.');
    normalized.eq_ignore_ascii_case("tauri.localhost")
        || has_ascii_suffix_ignore_case(normalized, ".tauri.localhost")
}

fn is_allowed_local_service(url: &Url, allowed_daemon_port: Option<u16>) -> bool {
    if url.scheme() != "http" {
        return false;
    }
    let is_localhost_ipv4 =
        matches!(url.host(), Some(Host::Ipv4(ip)) if ip == std::net::Ipv4Addr::LOCALHOST);
    if !is_localhost_ipv4 {
        return false;
    }
    let Some(port) = url.port_or_known_default() else {
        return false;
    };
    if allowed_daemon_port == Some(port) {
        return true;
    }
    #[cfg(debug_assertions)]
    if port == DEV_SERVER_PORT {
        return true;
    }
    false
}

fn is_webview_app_url(url: &Url, allowed_daemon_port: Option<u16>) -> bool {
    match url.scheme() {
        "tauri" | "about" | "blob" => true,
        "http" | "https" => {
            url.host_str().is_some_and(is_tauri_internal_host)
                || is_allowed_local_service(url, allowed_daemon_port)
        },
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_allowed_urls_and_rejects_boundary_violations() {
        for (raw, expected_scheme, expected_host) in [
            (
                "  https://matklad.github.io/2021/09/04/fast-rust-builds.html?a=1&b=2#top  ",
                "https",
                Some("matklad.github.io"),
            ),
            ("http://127.0.0.1:3000/preview", "http", Some("127.0.0.1")),
            ("mailto:dev@astrcode.dev?subject=Hi", "mailto", None),
            ("mailto:?subject=Feedback", "mailto", None),
        ] {
            let validated = ValidatedExternalUrl::parse(raw).unwrap();
            assert_eq!(validated.scheme(), expected_scheme);
            assert_eq!(validated.host_str(), expected_host);
        }

        let oversized = format!("https://example.com/{}", "a".repeat(MAX_EXTERNAL_URL_LEN));
        for (raw, expected) in [
            ("   ", ExternalUrlError::Empty),
            (
                "https://example.com/a\r\nb",
                ExternalUrlError::ControlCharacters,
            ),
            (
                "https://example.com/\tfoo",
                ExternalUrlError::ControlCharacters,
            ),
            (
                "file:///C:/Windows/System32/calc.exe",
                ExternalUrlError::UnsupportedScheme("file".to_owned()),
            ),
            (
                "javascript:alert(1)",
                ExternalUrlError::UnsupportedScheme("javascript".to_owned()),
            ),
            (
                "ms-msdt:/id%20PCWDiagnostic",
                ExternalUrlError::UnsupportedScheme("ms-msdt".to_owned()),
            ),
            (
                "tauri://localhost/index.html",
                ExternalUrlError::UnsupportedScheme("tauri".to_owned()),
            ),
            (
                "http://tauri.localhost/index.html",
                ExternalUrlError::InternalHost("tauri.localhost".to_owned()),
            ),
            (
                "https://app.TAURI.LOCALHOST./view",
                ExternalUrlError::InternalHost("app.tauri.localhost.".to_owned()),
            ),
            ("mailto:", ExternalUrlError::EmptyMailtoTarget),
            (
                oversized.as_str(),
                ExternalUrlError::TooLong {
                    max: MAX_EXTERNAL_URL_LEN,
                },
            ),
        ] {
            assert_eq!(
                ValidatedExternalUrl::parse(raw),
                Err(expected),
                "unexpected result for {raw:?}"
            );
        }
    }

    #[test]
    fn navigation_and_new_window_policies_enforce_app_and_loopback_boundaries() {
        let daemon_port = Some(3847);

        for allowed in [
            "tauri://localhost/index.html",
            "http://tauri.localhost/",
            "http://127.0.0.1:3847/extensions/demo",
            "about:blank",
            "blob:http://tauri.localhost/1234",
        ] {
            let url = Url::parse(allowed).unwrap();
            assert_eq!(
                classify_navigation(&url, daemon_port),
                NavigationDecision::AllowInWebview,
                "expected {allowed} to stay in WebView"
            );
        }

        // Unrelated loopback services must not replace the main WebView UI.
        for redirected in [
            "https://doc.rust-lang.org/book/",
            "http://127.0.0.1:8080/other-app",
            "http://localhost:3847/spoof",
            "mailto:hello@example.com",
        ] {
            let url = Url::parse(redirected).unwrap();
            assert!(
                matches!(
                    classify_navigation(&url, daemon_port),
                    NavigationDecision::OpenExternal(_)
                ),
                "expected {redirected} to redirect externally"
            );
        }

        for blocked in ["file:///etc/passwd", "data:text/html,<h1>x</h1>"] {
            let url = Url::parse(blocked).unwrap();
            assert_eq!(
                classify_navigation(&url, daemon_port),
                NavigationDecision::Block,
                "expected {blocked} to be blocked"
            );
        }

        // Explicit new-window requests open both remote URLs and local dev previews externally.
        let local_dev = Url::parse("http://127.0.0.1:3000/dashboard").unwrap();
        assert!(matches!(
            classify_new_window(&local_dev),
            NewWindowDecision::OpenExternal(validated) if validated.host_str() == Some("127.0.0.1")
        ));

        for denied in ["http://tauri.localhost/index.html", "about:blank"] {
            let url = Url::parse(denied).unwrap();
            assert_eq!(classify_new_window(&url), NewWindowDecision::Deny);
        }
    }
}
