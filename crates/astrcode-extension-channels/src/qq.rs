//! QQ OneBot v11 outbound channel sink and transport entry point.

pub(crate) mod protocol;
pub(crate) mod transport;

use std::{sync::Arc, time::Duration};

use astrcode_extension_sdk::extension::{ExtensionError, ExtensionTasks};
use protocol::{build_send_action, extract_action_message_id};
use tokio_util::sync::CancellationToken;
use transport::{OneBotConnectionHub, QqDispatchContext, run_forward_ws, run_reverse_ws};
use uuid::Uuid;

use crate::{
    EXTENSION_ID,
    config::{QqChannelConfig, QqTransportMode},
    origin::{ChannelPlatform, ReplyTarget},
    router::{AccessPolicy, ChannelRouter, ChannelSink},
    status::{ChannelHealthStateDto, ChannelStatusTracker},
};

pub(crate) struct QqSink {
    hub: Arc<OneBotConnectionHub>,
    cfg: QqChannelConfig,
    shutdown: CancellationToken,
}

impl QqSink {
    pub(crate) fn new(
        hub: Arc<OneBotConnectionHub>,
        cfg: QqChannelConfig,
        shutdown: CancellationToken,
    ) -> Self {
        Self { hub, cfg, shutdown }
    }
}

#[async_trait::async_trait]
impl ChannelSink for QqSink {
    fn max_reply_chars(&self) -> usize {
        self.cfg.max_reply_chars.max(1)
    }

    fn chunk_delay(&self) -> Duration {
        Duration::from_millis(self.cfg.chunk_delay_ms)
    }

    async fn send_reply(
        &self,
        target: &ReplyTarget,
        text: &str,
        chunk_index: usize,
    ) -> Result<Option<String>, ExtensionError> {
        let echo = Uuid::new_v4().to_string();
        let action = build_send_action(target, text, chunk_index, &self.cfg, &echo)
            .map_err(|error| ExtensionError::Internal(error.to_string()))?;
        let payload = serde_json::to_string(&action).map_err(|error| {
            ExtensionError::Internal(format!("serialize onebot action: {error}"))
        })?;
        let timeout = Duration::from_secs(self.cfg.action_timeout_secs.max(1));
        let data = self
            .hub
            .call_action(
                target.self_id.as_deref(),
                echo,
                payload,
                timeout,
                &self.shutdown,
            )
            .await
            .map_err(|error| ExtensionError::Internal(error.to_string()))?;
        Ok(extract_action_message_id(data.as_ref()))
    }
}

pub(crate) async fn run_qq(
    cfg: QqChannelConfig,
    hub: Arc<OneBotConnectionHub>,
    router: Arc<ChannelRouter>,
    status: Arc<ChannelStatusTracker>,
    tasks: ExtensionTasks,
    shutdown: CancellationToken,
) {
    let access_token = match cfg.resolve_access_token() {
        Ok(token) => token,
        Err(error) => {
            status.set_state_and_error(
                ChannelPlatform::Qq,
                ChannelHealthStateDto::Error,
                Some(error.to_string()),
            );
            tracing::warn!(
                extension_id = EXTENSION_ID,
                error = %error,
                "qq access token is not available"
            );
            return;
        },
    };

    let sink: Arc<dyn ChannelSink> =
        Arc::new(QqSink::new(Arc::clone(&hub), cfg.clone(), shutdown.clone()));
    let policy = AccessPolicy::from_qq(&cfg);
    let ctx = QqDispatchContext {
        cfg: cfg.clone(),
        hub,
        router,
        policy,
        sink,
        status: Arc::clone(&status),
        tasks,
    };

    match cfg.mode {
        QqTransportMode::ReverseWs => {
            run_reverse_ws(ctx, access_token, shutdown).await;
        },
        QqTransportMode::ForwardWs => {
            let Some(ws_url) = cfg
                .ws_url
                .as_deref()
                .map(str::trim)
                .filter(|url| !url.is_empty())
                .map(str::to_owned)
            else {
                status.set_state_and_error(
                    ChannelPlatform::Qq,
                    ChannelHealthStateDto::Error,
                    Some("qq forwardWs mode requires wsUrl".to_owned()),
                );
                tracing::warn!(
                    extension_id = EXTENSION_ID,
                    "qq forwardWs mode requires wsUrl"
                );
                return;
            };
            run_forward_ws(ctx, ws_url, access_token, shutdown).await;
        },
    }
}
