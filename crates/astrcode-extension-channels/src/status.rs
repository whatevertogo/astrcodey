//! Channel runtime health tracking, secret-safe error scrubbing, rejected origin log, and bind
//! retry.

use std::{
    collections::VecDeque,
    io::ErrorKind,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use parking_lot::Mutex as ParkingMutex;
use serde::Serialize;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::{
    config::{ChannelsConfig, QqOfficialTransportMode, QqTransportMode},
    origin::{ChannelPlatform, InboundEnvelope},
    qq::transport::OneBotConnectionHub,
};

const MAX_REJECTED_ENTRIES: usize = 50;
const MAX_REJECTED_PREVIEW_CHARS: usize = 80;
const INITIAL_BIND_RETRY_MS: u64 = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ChannelHealthStateDto {
    Disabled,
    Starting,
    Listening,
    Polling,
    Connected,
    Reconnecting,
    Error,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ChannelMetrics {
    pub(crate) state: ChannelHealthStateDto,
    pub(crate) inbound_count: u64,
    pub(crate) outbound_count: u64,
    pub(crate) rejected_count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) last_inbound_at_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) last_outbound_at_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) last_error: Option<String>,
}

impl ChannelMetrics {
    fn new(enabled: bool) -> Self {
        Self {
            state: if enabled {
                ChannelHealthStateDto::Starting
            } else {
                ChannelHealthStateDto::Disabled
            },
            inbound_count: 0,
            outbound_count: 0,
            rejected_count: 0,
            last_inbound_at_ms: None,
            last_outbound_at_ms: None,
            last_error: None,
        }
    }

    fn record_inbound(&mut self) {
        self.inbound_count = self.inbound_count.saturating_add(1);
        self.last_inbound_at_ms = Some(now_epoch_ms());
    }

    fn record_outbound(&mut self) {
        self.outbound_count = self.outbound_count.saturating_add(1);
        self.last_outbound_at_ms = Some(now_epoch_ms());
    }

    fn record_rejected(&mut self) {
        self.rejected_count = self.rejected_count.saturating_add(1);
    }
}

#[derive(Debug, Clone)]
struct QqStatusData {
    enabled: bool,
    instance_id: String,
    mode: &'static str,
    endpoint: String,
    metrics: ChannelMetrics,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ChannelsRuntimeStatusDto {
    pub(crate) enabled: bool,
    pub(crate) active_session_bindings: usize,
    pub(crate) rejected_count: usize,
    pub(crate) telegram: TelegramRuntimeStatusDto,
    pub(crate) qq: QqRuntimeStatusDto,
    pub(crate) qq_official: QqOfficialRuntimeStatusDto,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TelegramRuntimeStatusDto {
    pub(crate) enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) bot_username: Option<String>,
    pub(crate) commands_registered: bool,
    #[serde(flatten)]
    pub(crate) metrics: ChannelMetrics,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct QqRuntimeStatusDto {
    pub(crate) enabled: bool,
    pub(crate) instance_id: String,
    pub(crate) mode: &'static str,
    pub(crate) endpoint: String,
    pub(crate) active_connections: usize,
    pub(crate) connected_self_ids: Vec<String>,
    #[serde(flatten)]
    pub(crate) metrics: ChannelMetrics,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct QqOfficialRuntimeStatusDto {
    pub(crate) enabled: bool,
    pub(crate) instance_id: String,
    pub(crate) mode: &'static str,
    pub(crate) sandbox: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) webhook_endpoint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) bot_id: Option<String>,
    #[serde(flatten)]
    pub(crate) metrics: ChannelMetrics,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RejectedOriginEntry {
    pub(crate) platform: String,
    pub(crate) instance_id: String,
    pub(crate) chat_kind: String,
    pub(crate) chat_id: String,
    pub(crate) sender_id: String,
    pub(crate) umo: String,
    pub(crate) preview: String,
    pub(crate) last_seen_at_ms: u64,
    pub(crate) count: u64,
}

pub(crate) struct ChannelStatusTracker {
    telegram: ParkingMutex<TelegramRuntimeStatusDto>,
    qq: ParkingMutex<QqStatusData>,
    qq_official: ParkingMutex<QqOfficialRuntimeStatusDto>,
    rejected: ParkingMutex<VecDeque<RejectedOriginEntry>>,
}

impl Default for ChannelStatusTracker {
    fn default() -> Self {
        Self::new(&ChannelsConfig::default())
    }
}

impl ChannelStatusTracker {
    pub(crate) fn new(cfg: &ChannelsConfig) -> Self {
        let (qq_mode, qq_endpoint) = match cfg.qq.mode {
            QqTransportMode::ReverseWs => (
                "reverseWs",
                format!(
                    "ws://{}{}",
                    format_host_port(&cfg.qq.listen_host, cfg.qq.listen_port),
                    cfg.qq.ws_path
                ),
            ),
            QqTransportMode::ForwardWs => (
                "forwardWs",
                sanitize_url_for_display(cfg.qq.ws_url.as_deref().unwrap_or_default()),
            ),
        };
        let (official_mode, official_endpoint) = match cfg.qq_official.mode {
            QqOfficialTransportMode::Webhook => (
                "webhook",
                Some(format!(
                    "http://{}{}",
                    format_host_port(&cfg.qq_official.listen_host, cfg.qq_official.listen_port),
                    cfg.qq_official.webhook_path
                )),
            ),
            QqOfficialTransportMode::Websocket => ("websocket", None),
        };

        Self {
            telegram: ParkingMutex::new(TelegramRuntimeStatusDto {
                enabled: cfg.telegram.enabled,
                metrics: ChannelMetrics::new(cfg.telegram.enabled),
                bot_username: None,
                commands_registered: false,
            }),
            qq: ParkingMutex::new(QqStatusData {
                enabled: cfg.qq.enabled,
                instance_id: cfg.qq.instance_id.clone(),
                mode: qq_mode,
                endpoint: qq_endpoint,
                metrics: ChannelMetrics::new(cfg.qq.enabled),
            }),
            qq_official: ParkingMutex::new(QqOfficialRuntimeStatusDto {
                enabled: cfg.qq_official.enabled,
                instance_id: cfg.qq_official.instance_id.clone(),
                mode: official_mode,
                sandbox: cfg.qq_official.sandbox,
                webhook_endpoint: official_endpoint,
                bot_id: None,
                metrics: ChannelMetrics::new(cfg.qq_official.enabled),
            }),
            rejected: ParkingMutex::new(VecDeque::with_capacity(MAX_REJECTED_ENTRIES)),
        }
    }

    fn with_metrics(&self, platform: ChannelPlatform, f: impl FnOnce(&mut ChannelMetrics)) {
        match platform {
            ChannelPlatform::Telegram => f(&mut self.telegram.lock().metrics),
            ChannelPlatform::Qq => f(&mut self.qq.lock().metrics),
            ChannelPlatform::QqOfficial => f(&mut self.qq_official.lock().metrics),
        }
    }

    pub(crate) fn set_state(&self, platform: ChannelPlatform, state: ChannelHealthStateDto) {
        self.with_metrics(platform, |m| m.state = state);
    }

    pub(crate) fn set_state_and_error(
        &self,
        platform: ChannelPlatform,
        state: ChannelHealthStateDto,
        error: Option<String>,
    ) {
        self.with_metrics(platform, |m| {
            m.state = state;
            m.last_error = error;
        });
    }

    pub(crate) fn set_telegram_metadata(
        &self,
        bot_username: Option<String>,
        commands_registered: bool,
    ) {
        let mut guard = self.telegram.lock();
        if bot_username.is_some() {
            guard.bot_username = bot_username;
        }
        guard.commands_registered = commands_registered;
    }

    pub(crate) fn set_qq_official_bot_id(&self, bot_id: String) {
        self.qq_official.lock().bot_id = Some(bot_id);
    }

    pub(crate) fn record_inbound(&self, platform: ChannelPlatform) {
        self.with_metrics(platform, ChannelMetrics::record_inbound);
    }

    pub(crate) fn record_outbound(&self, platform: ChannelPlatform) {
        self.with_metrics(platform, ChannelMetrics::record_outbound);
    }

    pub(crate) fn record_rejected(&self, envelope: &InboundEnvelope) {
        self.with_metrics(envelope.origin.platform, ChannelMetrics::record_rejected);

        let umo = envelope.origin.umo();
        let entry_preview = truncate_preview(&envelope.text, MAX_REJECTED_PREVIEW_CHARS);
        let now = now_epoch_ms();

        let mut queue = self.rejected.lock();
        let count = if let Some(pos) = queue.iter().position(|item| item.umo == umo) {
            queue
                .remove(pos)
                .map_or(1, |prev| prev.count.saturating_add(1))
        } else {
            1
        };

        queue.push_front(RejectedOriginEntry {
            platform: envelope.origin.platform.as_str().to_owned(),
            instance_id: envelope.origin.instance_id.clone(),
            chat_kind: envelope.origin.chat_kind.as_str().to_owned(),
            chat_id: envelope.origin.chat_id.clone(),
            sender_id: envelope.sender_id.clone(),
            umo,
            preview: entry_preview,
            last_seen_at_ms: now,
            count,
        });
        while queue.len() > MAX_REJECTED_ENTRIES {
            queue.pop_back();
        }
    }

    pub(crate) fn list_rejected(&self) -> Vec<RejectedOriginEntry> {
        self.rejected.lock().iter().cloned().collect()
    }

    pub(crate) fn clear_rejected(&self) -> usize {
        let mut queue = self.rejected.lock();
        let len = queue.len();
        queue.clear();
        len
    }

    pub(crate) fn snapshot(
        &self,
        qq_hub: &OneBotConnectionHub,
        active_session_bindings: usize,
    ) -> ChannelsRuntimeStatusDto {
        let telegram = self.telegram.lock().clone();
        let qq = self.qq.lock().clone();
        let qq_official = self.qq_official.lock().clone();
        let rejected_count = self.rejected.lock().len();
        let (active_connections, connected_self_ids) = qq_hub.connection_snapshot();

        let mut qq_metrics = qq.metrics;
        if qq.mode == "reverseWs"
            && qq_metrics.state == ChannelHealthStateDto::Listening
            && active_connections > 0
        {
            qq_metrics.state = ChannelHealthStateDto::Connected;
        }

        ChannelsRuntimeStatusDto {
            enabled: true,
            active_session_bindings,
            rejected_count,
            telegram,
            qq: QqRuntimeStatusDto {
                enabled: qq.enabled,
                instance_id: qq.instance_id,
                mode: qq.mode,
                endpoint: qq.endpoint,
                active_connections,
                connected_self_ids,
                metrics: qq_metrics,
            },
            qq_official,
        }
    }

    pub(crate) async fn bind_channel_listener(
        &self,
        platform: ChannelPlatform,
        label: &str,
        host: &str,
        port: u16,
        retry_secs: u64,
        shutdown: &CancellationToken,
    ) -> Option<(TcpListener, String)> {
        let bind_addr = format_host_port(host, port);
        match bind_tcp_listener_with_retry(host, port, retry_secs, shutdown, |error| {
            self.set_state_and_error(
                platform,
                ChannelHealthStateDto::Reconnecting,
                Some(format!("bind {bind_addr}: {error}")),
            );
            tracing::warn!(
                extension_id = crate::EXTENSION_ID,
                bind_addr = %bind_addr,
                error = %error,
                "{label} bind address in use; retrying"
            );
        })
        .await
        {
            Ok(listener) => {
                self.set_state_and_error(platform, ChannelHealthStateDto::Listening, None);
                Some((listener, bind_addr))
            },
            Err(error) => {
                if !shutdown.is_cancelled() {
                    self.set_state_and_error(
                        platform,
                        ChannelHealthStateDto::Error,
                        Some(format!("bind {bind_addr}: {error}")),
                    );
                    tracing::error!(
                        extension_id = crate::EXTENSION_ID,
                        bind_addr = %bind_addr,
                        error = %error,
                        "{label} bind failed"
                    );
                }
                None
            },
        }
    }
}

pub(crate) fn clean_bind_host(raw: &str) -> &str {
    raw.trim().trim_start_matches('[').trim_end_matches(']')
}

pub(crate) fn format_host_port(host: &str, port: u16) -> String {
    let clean = clean_bind_host(host);
    if clean.contains(':') {
        format!("[{clean}]:{port}")
    } else {
        format!("{clean}:{port}")
    }
}

/// Sleeps for `delay` unless `shutdown` is cancelled first.
/// Returns `true` when the delay elapsed, or `false` if cancelled.
pub(crate) async fn sleep_or_cancel(shutdown: &CancellationToken, delay: Duration) -> bool {
    tokio::select! {
        () = shutdown.cancelled() => false,
        () = tokio::time::sleep(delay) => true,
    }
}

/// Bind a TCP listener, retrying `AddrInUse` briefly so hot-reload candidate tasks
/// can seamlessly take over a listening port once the retiring generation closes it.
pub(crate) async fn bind_tcp_listener_with_retry(
    host: &str,
    port: u16,
    max_retry_secs: u64,
    shutdown: &CancellationToken,
    mut on_addr_in_use: impl FnMut(&std::io::Error),
) -> Result<TcpListener, std::io::Error> {
    let clean = clean_bind_host(host);
    let max_delay = Duration::from_secs(max_retry_secs.max(1));
    let mut delay = Duration::from_millis(INITIAL_BIND_RETRY_MS);

    loop {
        if shutdown.is_cancelled() {
            return Err(std::io::Error::new(
                ErrorKind::Interrupted,
                "listener bind cancelled",
            ));
        }

        match TcpListener::bind((clean, port)).await {
            Ok(listener) => return Ok(listener),
            Err(error) if error.kind() == ErrorKind::AddrInUse => {
                on_addr_in_use(&error);
                if !sleep_or_cancel(shutdown, delay).await {
                    return Err(std::io::Error::new(
                        ErrorKind::Interrupted,
                        "listener bind cancelled",
                    ));
                }
                delay = delay.saturating_mul(2).min(max_delay);
            },
            Err(error) => return Err(error),
        }
    }
}

pub(crate) fn sanitize_secret(text: &str, secret: &str) -> String {
    let trimmed = secret.trim();
    if trimmed.is_empty() {
        return text.to_owned();
    }
    text.replace(trimmed, "***")
}

fn is_sensitive_query_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    [
        "token",
        "secret",
        "key",
        "auth",
        "pass",
        "pwd",
        "sig",
        "credential",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Scrub userinfo credentials and sensitive query parameters from a URL for safe logging/display.
///
/// URLs without userinfo or sensitive query parameters are returned unchanged.
pub(crate) fn sanitize_url_for_display(raw_url: &str) -> String {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let Ok(mut parsed) = url::Url::parse(trimmed) else {
        // Fallback for malformed URLs: drop query/fragment and mask any userinfo prefix.
        let without_qf = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
        if let Some((scheme_and_sep, rest)) = without_qf.split_once("://")
            && let Some((_, host_part)) = rest.split_once('@')
        {
            return format!("{scheme_and_sep}://***@{host_part}");
        }
        return without_qf.to_owned();
    };

    let mut modified = false;
    if !parsed.username().is_empty() {
        let _ = parsed.set_username("redacted");
        modified = true;
    }
    if parsed.password().is_some() {
        let _ = parsed.set_password(Some("redacted"));
        modified = true;
    }

    let pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if pairs
        .iter()
        .any(|(k, v)| !v.is_empty() && is_sensitive_query_key(k))
    {
        modified = true;
        let mut serializer = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in pairs {
            if !v.is_empty() && is_sensitive_query_key(&k) {
                serializer.append_pair(&k, "redacted");
            } else {
                serializer.append_pair(&k, &v);
            }
        }
        let encoded = serializer.finish();
        parsed.set_query(Some(&encoded));
    }

    if modified {
        parsed.into()
    } else {
        trimmed.to_owned()
    }
}

/// Scrub explicit secrets plus any credentials embedded in `raw_url` from a diagnostic message.
pub(crate) fn sanitize_url_and_secrets(
    text: &str,
    raw_url: &str,
    extra_secrets: &[&str],
) -> String {
    let mut scrubbed = text.to_owned();
    let trimmed_url = raw_url.trim();
    let safe_url = sanitize_url_for_display(trimmed_url);
    if !trimmed_url.is_empty() && safe_url != trimmed_url {
        scrubbed = scrubbed.replace(trimmed_url, &safe_url);
    }
    if let Ok(parsed) = url::Url::parse(trimmed_url) {
        if let Some(password) = parsed.password().filter(|p| !p.is_empty()) {
            scrubbed = sanitize_secret(&scrubbed, password);
        }
        for (key, value) in parsed.query_pairs() {
            if !value.is_empty() && is_sensitive_query_key(&key) {
                scrubbed = sanitize_secret(&scrubbed, &value);
            }
        }
    }
    for secret in extra_secrets {
        scrubbed = sanitize_secret(&scrubbed, secret);
    }
    scrubbed
}

fn truncate_preview(text: &str, max_chars: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    let truncated: String = collapsed.chars().take(max_chars).collect();
    format!("{truncated}...")
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|dur| u64::try_from(dur.as_millis()).ok())
        .unwrap_or(0)
}
