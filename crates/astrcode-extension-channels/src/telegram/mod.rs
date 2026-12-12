//! Telegram polling loop and outbound channel sink.

pub(crate) mod api;

use std::{collections::hash_map::RandomState, hash::BuildHasher, sync::Arc, time::Duration};

use api::{TelegramApi, TelegramBotCommand, inbound_message, telegram_bot_fingerprint};
use astrcode_extension_sdk::extension::{ExtensionError, ExtensionTasks};
use tokio_util::sync::CancellationToken;

use crate::{
    EXTENSION_ID,
    config::TelegramChannelConfig,
    origin::{ChannelPlatform, ReplyTarget},
    router::{AccessPolicy, ChannelRouter, ChannelSink},
    status::{ChannelHealthStateDto, ChannelStatusTracker, sanitize_secret, sleep_or_cancel},
};

const CONFIG_SLEEP_SECS: u64 = 5;

#[derive(Default)]
struct TelegramPollState {
    token_hasher: RandomState,
    token_fingerprint: Option<u64>,
    account_scope: String,
    offset: Option<i64>,
    commands_registered: bool,
    bot_username: Option<String>,
    bot_username_checked: bool,
    streaming_warned: bool,
}

impl TelegramPollState {
    fn activate(&mut self, bot_token: &str) {
        let fingerprint = self.token_hasher.hash_one(bot_token);
        if self.token_fingerprint != Some(fingerprint) {
            self.token_fingerprint = Some(fingerprint);
            self.account_scope = telegram_bot_fingerprint(bot_token);
            self.offset = None;
            self.commands_registered = false;
            self.bot_username = None;
            self.bot_username_checked = false;
            self.streaming_warned = false;
        }
    }

    fn observe(&mut self, update_id: i64) {
        self.offset = Some(self.offset.unwrap_or(update_id).max(update_id + 1));
    }
}

pub(crate) struct TelegramSink {
    api: Arc<dyn TelegramApi>,
    bot_token: String,
    cfg: TelegramChannelConfig,
}

impl TelegramSink {
    pub(crate) fn new(
        api: Arc<dyn TelegramApi>,
        bot_token: String,
        cfg: TelegramChannelConfig,
    ) -> Self {
        Self {
            api,
            bot_token,
            cfg,
        }
    }
}

#[async_trait::async_trait]
impl ChannelSink for TelegramSink {
    fn max_reply_chars(&self) -> usize {
        self.cfg.max_reply_chars.max(1)
    }

    async fn send_reply(
        &self,
        target: &ReplyTarget,
        text: &str,
        _chunk_index: usize,
    ) -> Result<Option<String>, ExtensionError> {
        self.api
            .send_message(
                &self.bot_token,
                &target.origin.chat_id,
                text,
                self.cfg.request_timeout_secs,
            )
            .await
            .map_err(|error| {
                let detail = sanitize_secret(&error.to_string(), &self.bot_token);
                ExtensionError::Internal(format!("telegram sendMessage: {detail}"))
            })
    }

    async fn send_typing(&self, target: &ReplyTarget) -> Result<(), ExtensionError> {
        if !self.cfg.send_typing {
            return Ok(());
        }
        self.api
            .send_chat_action(
                &self.bot_token,
                &target.origin.chat_id,
                "typing",
                self.cfg.request_timeout_secs,
            )
            .await
            .map_err(|error| {
                let detail = sanitize_secret(&error.to_string(), &self.bot_token);
                ExtensionError::Internal(format!("telegram sendChatAction: {detail}"))
            })
    }
}

pub(crate) fn telegram_commands() -> Vec<TelegramBotCommand> {
    vec![
        TelegramBotCommand {
            command: "start",
            description: "Start using AstrCode in this chat",
        },
        TelegramBotCommand {
            command: "help",
            description: "Show AstrCode Telegram usage",
        },
        TelegramBotCommand {
            command: "sid",
            description: "Show current channel origin and session ID",
        },
        TelegramBotCommand {
            command: "new",
            description: "Reset and start a fresh AstrCode session",
        },
        TelegramBotCommand {
            command: "status",
            description: "Show active AstrCode session status",
        },
        TelegramBotCommand {
            command: "fork",
            description: "Fork the current AstrCode session",
        },
    ]
}

async fn sync_bot_metadata(
    api: &dyn TelegramApi,
    cfg: &TelegramChannelConfig,
    bot_token: &str,
    state: &mut TelegramPollState,
    status: &ChannelStatusTracker,
    shutdown: &CancellationToken,
) {
    if cfg.streaming && !state.streaming_warned {
        state.streaming_warned = true;
        tracing::warn!(
            extension_id = EXTENSION_ID,
            "telegram streaming=true is accepted but not active yet; replies are sent after the \
             AstrCode turn completes"
        );
    }
    if !state.bot_username_checked {
        let get_me_result = tokio::select! {
            biased;
            () = shutdown.cancelled() => return,
            result = api.get_me(bot_token, cfg.request_timeout_secs) => result,
        };
        match get_me_result {
            Ok(username) => {
                state.bot_username = username;
                state.bot_username_checked = true;
                status.set_telegram_metadata(state.bot_username.clone(), state.commands_registered);
                status.set_state_and_error(
                    ChannelPlatform::Telegram,
                    ChannelHealthStateDto::Polling,
                    None,
                );
            },
            Err(error) => {
                let safe_error = sanitize_secret(&error.to_string(), bot_token);
                tracing::warn!(
                    extension_id = EXTENSION_ID,
                    error = %safe_error,
                    "telegram getMe failed; group @mention detection unavailable until retry"
                );
            },
        }
    }
    if cfg.register_commands && !state.commands_registered {
        let set_cmd_result = tokio::select! {
            biased;
            () = shutdown.cancelled() => return,
            result = api.set_commands(bot_token, telegram_commands(), cfg.request_timeout_secs) => result,
        };
        match set_cmd_result {
            Ok(()) => {
                state.commands_registered = true;
                status.set_telegram_metadata(state.bot_username.clone(), true);
            },
            Err(error) => {
                let safe_error = sanitize_secret(&error.to_string(), bot_token);
                tracing::warn!(
                    extension_id = EXTENSION_ID,
                    error = %safe_error,
                    "telegram setMyCommands failed"
                );
            },
        }
    }
}

pub(crate) async fn poll_telegram(
    cfg: TelegramChannelConfig,
    api: Arc<dyn TelegramApi>,
    router: Arc<ChannelRouter>,
    status: Arc<ChannelStatusTracker>,
    tasks: ExtensionTasks,
    shutdown: CancellationToken,
) {
    let mut state = TelegramPollState::default();
    let policy = AccessPolicy::from_telegram(&cfg);
    let retry_delay = Duration::from_secs(CONFIG_SLEEP_SECS);
    let mut cached_sink: Option<(Option<u64>, Arc<dyn ChannelSink>)> = None;

    loop {
        if shutdown.is_cancelled() {
            break;
        }
        let bot_token = match cfg.active_bot_token() {
            Ok(Some(token)) => token,
            Ok(None) => {
                status.set_state_and_error(
                    ChannelPlatform::Telegram,
                    ChannelHealthStateDto::Error,
                    Some("telegram botToken or botTokenEnv is not configured".to_owned()),
                );
                if !sleep_or_cancel(&shutdown, retry_delay).await {
                    break;
                }
                continue;
            },
            Err(error) => {
                status.set_state_and_error(
                    ChannelPlatform::Telegram,
                    ChannelHealthStateDto::Error,
                    Some(error.to_string()),
                );
                tracing::warn!(
                    extension_id = EXTENSION_ID,
                    error = %error,
                    "telegram bot token is not available"
                );
                if !sleep_or_cancel(&shutdown, retry_delay).await {
                    break;
                }
                continue;
            },
        };

        state.activate(&bot_token);
        sync_bot_metadata(
            api.as_ref(),
            &cfg,
            &bot_token,
            &mut state,
            &status,
            &shutdown,
        )
        .await;
        if shutdown.is_cancelled() {
            break;
        }

        let updates = tokio::select! {
            biased;
            () = shutdown.cancelled() => break,
            result = api.get_updates(
                &bot_token,
                state.offset,
                cfg.poll_timeout_secs,
                cfg.request_timeout_secs,
            ) => result,
        };

        match updates {
            Ok(updates) => {
                status.set_state_and_error(
                    ChannelPlatform::Telegram,
                    ChannelHealthStateDto::Polling,
                    None,
                );
                if updates.is_empty() {
                    continue;
                }
                let sink = match &cached_sink {
                    Some((fp, existing)) if *fp == state.token_fingerprint => Arc::clone(existing),
                    _ => {
                        let created: Arc<dyn ChannelSink> =
                            Arc::new(TelegramSink::new(Arc::clone(&api), bot_token, cfg.clone()));
                        cached_sink = Some((state.token_fingerprint, Arc::clone(&created)));
                        created
                    },
                };
                for update in updates {
                    state.observe(update.update_id);
                    if let Some(envelope) =
                        inbound_message(update, state.bot_username.as_deref(), &state.account_scope)
                    {
                        router.dispatch_background(
                            &tasks,
                            policy.clone(),
                            Arc::clone(&sink),
                            envelope,
                        );
                    }
                }
            },
            Err(error) => {
                let safe_error = sanitize_secret(&error.to_string(), &bot_token);
                status.set_state_and_error(
                    ChannelPlatform::Telegram,
                    ChannelHealthStateDto::Reconnecting,
                    Some(safe_error.clone()),
                );
                tracing::warn!(
                    extension_id = EXTENSION_ID,
                    error = %safe_error,
                    "telegram getUpdates failed"
                );
                if !sleep_or_cancel(&shutdown, retry_delay).await {
                    break;
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poll_state_resets_cursor_only_when_bot_changes() {
        let mut state = TelegramPollState::default();

        state.activate("first");
        let first_fingerprint = state.token_fingerprint;
        state.observe(4);
        state.observe(2);
        state.commands_registered = true;
        state.bot_username = Some("first_bot".into());
        state.activate("first");
        assert_eq!(state.token_fingerprint, first_fingerprint);
        assert_eq!(state.offset, Some(5));
        assert!(state.commands_registered);
        assert_eq!(state.bot_username.as_deref(), Some("first_bot"));

        state.activate("second");
        assert_ne!(state.token_fingerprint, first_fingerprint);
        assert_eq!(state.offset, None);
        assert!(!state.commands_registered);
        assert_eq!(state.bot_username, None);
    }
}
