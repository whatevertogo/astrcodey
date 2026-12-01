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

#[derive(Debug, Clone)]
struct ChannelMetrics {
    state: ChannelHealthStateDto,
    inbound_count: u64,
    outbound_count: u64,
    rejected_count: u64,
    last_inbound_at_ms: Option<u64>,
    last_outbound_at_ms: Option<u64>,
    last_error: Option<String>,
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
struct TelegramStatusData {
    enabled: bool,
    metrics: ChannelMetrics,
    bot_username: Option<String>,
    commands_registered: bool,
}

#[derive(Debug, Clone)]
struct QqStatusData {
    enabled: bool,
    instance_id: String,
    mode: &'static str,
    endpoint: String,
    metrics: ChannelMetrics,
}

#[derive(Debug, Clone)]
struct QqOfficialStatusData {
    enabled: bool,
    instance_id: String,
    mode: &'static str,
    sandbox: bool,
    webhook_endpoint: Option<String>,
    bot_id: Option<String>,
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
    pub(crate) state: ChannelHealthStateDto,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) bot_username: Option<String>,
    pub(crate) commands_registered: bool,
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

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct QqRuntimeStatusDto {
    pub(crate) enabled: bool,
    pub(crate) state: ChannelHealthStateDto,
    pub(crate) instance_id: String,
    pub(crate) mode: &'static str,
    pub(crate) endpoint: String,
    pub(crate) active_connections: usize,
    pub(crate) connected_self_ids: Vec<String>,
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

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct QqOfficialRuntimeStatusDto {
    pub(crate) enabled: bool,
    pub(crate) state: ChannelHealthStateDto,
    pub(crate) instance_id: String,
    pub(crate) mode: &'static str,
    pub(crate) sandbox: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) webhook_endpoint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) bot_id: Option<String>,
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
    telegram: ParkingMutex<TelegramStatusData>,
    qq: ParkingMutex<QqStatusData>,
    qq_official: ParkingMutex<QqOfficialStatusData>,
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
            QqTransportMode::ForwardWs => ("forwardWs", cfg.qq.ws_url.clone().unwrap_or_default()),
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
            telegram: ParkingMutex::new(TelegramStatusData {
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
            qq_official: ParkingMutex::new(QqOfficialStatusData {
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

    pub(crate) fn set_telegram_state(&self, state: ChannelHealthStateDto) {
        self.telegram.lock().metrics.state = state;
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

    pub(crate) fn set_telegram_error(&self, error: Option<String>) {
        self.telegram.lock().metrics.last_error = error;
    }

    pub(crate) fn set_qq_state(&self, state: ChannelHealthStateDto) {
        self.qq.lock().metrics.state = state;
    }

    pub(crate) fn set_qq_error(&self, error: Option<String>) {
        self.qq.lock().metrics.last_error = error;
    }

    pub(crate) fn set_qq_official_state(&self, state: ChannelHealthStateDto) {
        self.qq_official.lock().metrics.state = state;
    }

    pub(crate) fn set_qq_official_bot_id(&self, bot_id: String) {
        self.qq_official.lock().bot_id = Some(bot_id);
    }

    pub(crate) fn set_qq_official_error(&self, error: Option<String>) {
        self.qq_official.lock().metrics.last_error = error;
    }

    pub(crate) fn record_inbound(&self, platform: ChannelPlatform) {
        match platform {
            ChannelPlatform::Telegram => self.telegram.lock().metrics.record_inbound(),
            ChannelPlatform::Qq => self.qq.lock().metrics.record_inbound(),
            ChannelPlatform::QqOfficial => self.qq_official.lock().metrics.record_inbound(),
        }
    }

    pub(crate) fn record_outbound(&self, platform: ChannelPlatform) {
        match platform {
            ChannelPlatform::Telegram => self.telegram.lock().metrics.record_outbound(),
            ChannelPlatform::Qq => self.qq.lock().metrics.record_outbound(),
            ChannelPlatform::QqOfficial => self.qq_official.lock().metrics.record_outbound(),
        }
    }

    pub(crate) fn record_rejected(&self, envelope: &InboundEnvelope) {
        match envelope.origin.platform {
            ChannelPlatform::Telegram => self.telegram.lock().metrics.record_rejected(),
            ChannelPlatform::Qq => self.qq.lock().metrics.record_rejected(),
            ChannelPlatform::QqOfficial => self.qq_official.lock().metrics.record_rejected(),
        }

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

        let qq_state = if qq.mode == "reverseWs"
            && qq.metrics.state == ChannelHealthStateDto::Listening
            && active_connections > 0
        {
            ChannelHealthStateDto::Connected
        } else {
            qq.metrics.state
        };

        ChannelsRuntimeStatusDto {
            enabled: true,
            active_session_bindings,
            rejected_count,
            telegram: TelegramRuntimeStatusDto {
                enabled: telegram.enabled,
                state: telegram.metrics.state,
                bot_username: telegram.bot_username,
                commands_registered: telegram.commands_registered,
                inbound_count: telegram.metrics.inbound_count,
                outbound_count: telegram.metrics.outbound_count,
                rejected_count: telegram.metrics.rejected_count,
                last_inbound_at_ms: telegram.metrics.last_inbound_at_ms,
                last_outbound_at_ms: telegram.metrics.last_outbound_at_ms,
                last_error: telegram.metrics.last_error,
            },
            qq: QqRuntimeStatusDto {
                enabled: qq.enabled,
                state: qq_state,
                instance_id: qq.instance_id,
                mode: qq.mode,
                endpoint: qq.endpoint,
                active_connections,
                connected_self_ids,
                inbound_count: qq.metrics.inbound_count,
                outbound_count: qq.metrics.outbound_count,
                rejected_count: qq.metrics.rejected_count,
                last_inbound_at_ms: qq.metrics.last_inbound_at_ms,
                last_outbound_at_ms: qq.metrics.last_outbound_at_ms,
                last_error: qq.metrics.last_error,
            },
            qq_official: QqOfficialRuntimeStatusDto {
                enabled: qq_official.enabled,
                state: qq_official.metrics.state,
                instance_id: qq_official.instance_id,
                mode: qq_official.mode,
                sandbox: qq_official.sandbox,
                webhook_endpoint: qq_official.webhook_endpoint,
                bot_id: qq_official.bot_id,
                inbound_count: qq_official.metrics.inbound_count,
                outbound_count: qq_official.metrics.outbound_count,
                rejected_count: qq_official.metrics.rejected_count,
                last_inbound_at_ms: qq_official.metrics.last_inbound_at_ms,
                last_outbound_at_ms: qq_official.metrics.last_outbound_at_ms,
                last_error: qq_official.metrics.last_error,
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
                tokio::select! {
                    () = shutdown.cancelled() => {
                        return Err(std::io::Error::new(
                            ErrorKind::Interrupted,
                            "listener bind cancelled",
                        ));
                    },
                    () = tokio::time::sleep(delay) => {},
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
