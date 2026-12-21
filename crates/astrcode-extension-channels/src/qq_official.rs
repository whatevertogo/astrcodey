//! QQ Official Bot outbound channel sink and transport entry point.

pub(crate) mod api;
pub(crate) mod crypto;
pub(crate) mod protocol;
pub(crate) mod transport;

use std::{sync::Arc, time::Duration};

use api::{HttpQqOfficialApi, QqOfficialApi};
use astrcode_extension_sdk::extension::{ExtensionError, ExtensionTasks};
use parking_lot::Mutex as ParkingMutex;
use protocol::build_send_request;
use tokio_util::sync::CancellationToken;
use transport::{QqOfficialDispatchContext, run_webhook, run_websocket};

use crate::{
    EXTENSION_ID,
    config::{QqOfficialChannelConfig, QqOfficialTransportMode},
    origin::{ChannelPlatform, ReplyTarget},
    router::{AccessPolicy, ChannelRouter, ChannelSink},
    status::{ChannelHealthStateDto, ChannelStatusTracker},
};

pub(crate) struct QqOfficialSink {
    api: Arc<dyn QqOfficialApi>,
    cfg: QqOfficialChannelConfig,
}

impl QqOfficialSink {
    pub(crate) fn new(api: Arc<dyn QqOfficialApi>, cfg: QqOfficialChannelConfig) -> Self {
        Self { api, cfg }
    }
}

#[async_trait::async_trait]
impl ChannelSink for QqOfficialSink {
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
        let (path, body) = build_send_request(target, text, chunk_index)
            .map_err(|error| ExtensionError::Internal(error.to_string()))?;
        self.api
            .send_message(&path, &body)
            .await
            .map_err(|error| ExtensionError::Internal(error.to_string()))
    }
}

pub(crate) async fn run_qq_official(
    cfg: QqOfficialChannelConfig,
    router: Arc<ChannelRouter>,
    status: Arc<ChannelStatusTracker>,
    tasks: ExtensionTasks,
    shutdown: CancellationToken,
) {
    let app_id = match cfg.resolve_app_id() {
        Ok(id) => id,
        Err(error) => {
            status.set_state_and_error(
                ChannelPlatform::QqOfficial,
                ChannelHealthStateDto::Error,
                Some(error.to_string()),
            );
            tracing::warn!(
                extension_id = EXTENSION_ID,
                error = %error,
                "qq official appId is not available"
            );
            return;
        },
    };
    let client_secret = match cfg.resolve_client_secret() {
        Ok(secret) => secret,
        Err(error) => {
            status.set_state_and_error(
                ChannelPlatform::QqOfficial,
                ChannelHealthStateDto::Error,
                Some(error.to_string()),
            );
            tracing::warn!(
                extension_id = EXTENSION_ID,
                error = %error,
                "qq official clientSecret is not available"
            );
            return;
        },
    };

    let api: Arc<dyn QqOfficialApi> = Arc::new(HttpQqOfficialApi::new(
        app_id.clone(),
        client_secret.clone(),
        cfg.sandbox,
        cfg.request_timeout_secs,
    ));
    let sink: Arc<dyn ChannelSink> = Arc::new(QqOfficialSink::new(Arc::clone(&api), cfg.clone()));
    let policy = AccessPolicy::from_qq_official(&cfg);
    let ctx = QqOfficialDispatchContext {
        cfg: cfg.clone(),
        app_id,
        client_secret,
        api,
        router,
        policy,
        sink,
        status: Arc::clone(&status),
        tasks,
        bot_id: Arc::new(ParkingMutex::new(None)),
    };

    match cfg.mode {
        QqOfficialTransportMode::Webhook => run_webhook(ctx, shutdown).await,
        QqOfficialTransportMode::Websocket => run_websocket(ctx, shutdown).await,
    }
}
