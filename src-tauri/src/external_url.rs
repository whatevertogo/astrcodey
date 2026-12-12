//! Trust-boundary validation and OS-native launching for external URLs.
//!
//! All external URL openings — whether initiated from frontend IPC (`open_external_url`),
//! WebView new-window requests (`on_new_window`), or unexpected top-level navigations
//! (`on_navigation`) — funnel through [`ValidatedExternalUrl`] so only vetted `http`,
//! `https`, and `mailto` targets ever reach the OS shell launcher.

use std::fmt;

use url::{Host, Url};

/// Caps URL length before handing off to OS shell launchers (e.g. Win32 `ShellExecuteExW`).
const MAX_EXTERNAL_URL_LEN: usize = 8192;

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
        if trimmed.len() > MAX_EXTERNAL_URL_LEN {
            return Err(ExternalUrlError::TooLong {
                max: MAX_EXTERNAL_URL_LEN,
            });
        }
        // Check raw bytes before WHATWG parsing because `Url::parse` silently strips ASCII
        // tabs/newlines.
        if has_ascii_control_chars(trimmed) {
            return Err(ExternalUrlError::ControlCharacters);
        }

        let parsed = Url::parse(trimmed).map_err(ExternalUrlError::InvalidUrl)?;
        Self::from_url(&parsed)
    }

    /// Validates an already-parsed [`Url`] (e.g. from Tauri WebView navigation callbacks).
    pub fn from_url(url: &Url) -> Result<Self, ExternalUrlError> {
        let serialized = url.as_str();
        if serialized.len() > MAX_EXTERNAL_URL_LEN {
            return Err(ExternalUrlError::TooLong {
                max: MAX_EXTERNAL_URL_LEN,
            });
        }
        if has_ascii_control_chars(serialized) {
            return Err(ExternalUrlError::ControlCharacters);
        }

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

/// Decides how a top-level WebView navigation should be handled.
///
/// App-owned origins (`tauri:`, `tauri.localhost`, loopback dev/daemon servers, and
/// browser-internal `about:`/`blob:`) remain inside the WebView; external `http(s)`
/// and `mailto` URLs are redirected to the system handler instead of hijacking the app window.
pub fn classify_navigation(url: &Url) -> NavigationDecision {
    if is_webview_app_url(url) {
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
/// Unlike same-window navigation, explicit new-window requests to loopback ports such as
/// `http://127.0.0.1:3000` open in the external browser so users can preview local apps there.
pub fn classify_new_window(url: &Url) -> NewWindowDecision {
    match ValidatedExternalUrl::from_url(url) {
        Ok(validated) => NewWindowDecision::OpenExternal(validated),
        Err(_) => NewWindowDecision::Deny,
    }
}

/// Opens a validated external URL in the OS default handler on a blocking worker thread.
pub async fn open_url_async(url: ValidatedExternalUrl) -> Result<(), String> {
    let scheme = url.scheme().to_owned();
    let host = url.host_str().map(str::to_owned);
    let target = url.as_str().to_owned();

    tokio::task::spawn_blocking(move || open::that_detached(&target))
        .await
        .map_err(|error| {
            tracing::warn!(%error, %scheme, ?host, "external URL launcher task panicked or was cancelled");
            format!("打开外部链接任务异常: {error}")
        })?
        .map_err(|error| {
            tracing::warn!(%error, %scheme, ?host, "failed to launch external URL");
            format!("无法调用系统默认应用打开链接: {error}")
        })?;

    tracing::debug!(%scheme, ?host, "opened external URL via IPC");
    Ok(())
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

fn has_ascii_control_chars(value: &str) -> bool {
    value.bytes().any(|b| b <= 0x1f || b == 0x7f)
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

fn is_loopback_host(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        Some(Host::Domain(domain)) => {
            let normalized = domain.trim_end_matches('.');
            normalized.eq_ignore_ascii_case("localhost")
                || has_ascii_suffix_ignore_case(normalized, ".localhost")
        },
        None => false,
    }
}

fn is_webview_app_url(url: &Url) -> bool {
    match url.scheme() {
        "tauri" | "about" | "blob" => true,
        "http" | "https" => {
            url.host_str().is_some_and(is_tauri_internal_host) || is_loopback_host(url)
        },
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_http_https_and_mailto_urls() {
        let https = ValidatedExternalUrl::parse(
            "  https://matklad.github.io/2021/09/04/fast-rust-builds.html?a=1&b=2#top  ",
        )
        .unwrap();
        assert_eq!(https.scheme(), "https");
        assert_eq!(https.host_str(), Some("matklad.github.io"));

        let local = ValidatedExternalUrl::parse("http://127.0.0.1:3000/preview").unwrap();
        assert_eq!(local.scheme(), "http");
        assert_eq!(local.host_str(), Some("127.0.0.1"));

        let mailto = ValidatedExternalUrl::parse("mailto:dev@astrcode.dev?subject=Hi").unwrap();
        assert_eq!(mailto.scheme(), "mailto");

        let mailto_query_only = ValidatedExternalUrl::parse("mailto:?subject=Feedback").unwrap();
        assert_eq!(mailto_query_only.scheme(), "mailto");
    }

    #[test]
    fn rejects_unsafe_or_malformed_urls() {
        assert_eq!(
            ValidatedExternalUrl::parse("   "),
            Err(ExternalUrlError::Empty)
        );
        assert_eq!(
            ValidatedExternalUrl::parse("https://example.com/a\r\nb"),
            Err(ExternalUrlError::ControlCharacters)
        );
        assert_eq!(
            ValidatedExternalUrl::parse("https://example.com/\tfoo"),
            Err(ExternalUrlError::ControlCharacters)
        );
        assert_eq!(
            ValidatedExternalUrl::parse("https://example.com/\0"),
            Err(ExternalUrlError::ControlCharacters)
        );
        assert_eq!(
            ValidatedExternalUrl::parse("file:///C:/Windows/System32/calc.exe"),
            Err(ExternalUrlError::UnsupportedScheme("file".to_owned()))
        );
        assert_eq!(
            ValidatedExternalUrl::parse("javascript:alert(1)"),
            Err(ExternalUrlError::UnsupportedScheme("javascript".to_owned()))
        );
        assert_eq!(
            ValidatedExternalUrl::parse("ms-msdt:/id%20PCWDiagnostic"),
            Err(ExternalUrlError::UnsupportedScheme("ms-msdt".to_owned()))
        );
        assert_eq!(
            ValidatedExternalUrl::parse("tauri://localhost/index.html"),
            Err(ExternalUrlError::UnsupportedScheme("tauri".to_owned()))
        );
        assert_eq!(
            ValidatedExternalUrl::parse("http://tauri.localhost/index.html"),
            Err(ExternalUrlError::InternalHost("tauri.localhost".to_owned()))
        );
        assert_eq!(
            ValidatedExternalUrl::parse("https://app.TAURI.LOCALHOST/view"),
            Err(ExternalUrlError::InternalHost(
                "app.tauri.localhost".to_owned()
            ))
        );
        assert_eq!(
            ValidatedExternalUrl::parse("http://tauri.localhost./index.html"),
            Err(ExternalUrlError::InternalHost(
                "tauri.localhost.".to_owned()
            ))
        );
        assert_eq!(
            ValidatedExternalUrl::parse("mailto:"),
            Err(ExternalUrlError::EmptyMailtoTarget)
        );

        let oversized = format!("https://example.com/{}", "a".repeat(MAX_EXTERNAL_URL_LEN));
        assert_eq!(
            ValidatedExternalUrl::parse(&oversized),
            Err(ExternalUrlError::TooLong {
                max: MAX_EXTERNAL_URL_LEN,
            })
        );
    }

    #[test]
    fn navigation_policy_keeps_app_origins_inside_webview_and_redirects_external() {
        for internal in [
            "tauri://localhost/index.html",
            "http://tauri.localhost/",
            "https://tauri.localhost/assets/app.js",
            "http://127.0.0.1:5173/",
            "http://localhost:3847/extensions/demo",
            "http://[::1]:5173/",
            "about:blank",
            "blob:http://tauri.localhost/1234",
        ] {
            let url = Url::parse(internal).unwrap();
            assert_eq!(
                classify_navigation(&url),
                NavigationDecision::AllowInWebview,
                "expected {internal} to remain inside WebView"
            );
        }

        let external = Url::parse("https://doc.rust-lang.org/book/").unwrap();
        assert!(matches!(
            classify_navigation(&external),
            NavigationDecision::OpenExternal(validated) if validated.host_str() == Some("doc.rust-lang.org")
        ));

        let mailto = Url::parse("mailto:hello@example.com").unwrap();
        assert!(matches!(
            classify_navigation(&mailto),
            NavigationDecision::OpenExternal(validated) if validated.scheme() == "mailto"
        ));

        for blocked in ["file:///etc/passwd", "data:text/html,<h1>x</h1>"] {
            let url = Url::parse(blocked).unwrap();
            assert_eq!(
                classify_navigation(&url),
                NavigationDecision::Block,
                "expected {blocked} to be blocked"
            );
        }
    }

    #[test]
    fn new_window_policy_opens_external_and_loopback_apps_but_denies_internal_and_unsafe() {
        let external = Url::parse("https://github.com/whatevertogo/astrcodey").unwrap();
        assert!(matches!(
            classify_new_window(&external),
            NewWindowDecision::OpenExternal(validated) if validated.host_str() == Some("github.com")
        ));

        let local_dev = Url::parse("http://127.0.0.1:3000/dashboard").unwrap();
        assert!(matches!(
            classify_new_window(&local_dev),
            NewWindowDecision::OpenExternal(validated) if validated.host_str() == Some("127.0.0.1")
        ));

        for denied in [
            "http://tauri.localhost/index.html",
            "tauri://localhost/index.html",
            "file:///C:/Windows/notepad.exe",
            "javascript:void(0)",
            "about:blank",
        ] {
            let url = Url::parse(denied).unwrap();
            assert_eq!(
                classify_new_window(&url),
                NewWindowDecision::Deny,
                "expected {denied} to be denied as a new-window external launch"
            );
        }
    }
}
