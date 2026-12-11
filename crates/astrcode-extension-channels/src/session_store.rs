//! Multi-channel UMO session mapping store with legacy Telegram state migration.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use astrcode_extension_sdk::extension::ExtensionError;
use parking_lot::Mutex as ParkingMutex;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;

const CHANNEL_SESSIONS_FILE: &str = "channel-sessions.json";
const LEGACY_TELEGRAM_SESSIONS_FILE: &str = "telegram-sessions.json";
const CURRENT_STORE_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ChannelSessionsState {
    #[serde(default = "default_store_version")]
    version: u32,
    #[serde(default)]
    by_account: HashMap<String, HashMap<String, String>>,
}

impl Default for ChannelSessionsState {
    fn default() -> Self {
        Self {
            version: CURRENT_STORE_VERSION,
            by_account: HashMap::new(),
        }
    }
}

const fn default_store_version() -> u32 {
    CURRENT_STORE_VERSION
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LegacyTelegramSessionsState {
    #[serde(default)]
    by_bot: HashMap<String, HashMap<String, String>>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ChannelSessionBinding {
    pub(crate) account_scope: String,
    pub(crate) umo: String,
    pub(crate) session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) platform: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) instance_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) chat_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) chat_id: Option<String>,
}

pub(crate) struct SessionStore {
    state: ParkingMutex<ChannelSessionsState>,
    // Serializes snapshot + disk write in `persist_account` so concurrent origins under the same
    // account cannot overwrite newer bindings out of order. Lock order: `persist_lock` -> `state`.
    persist_lock: AsyncMutex<()>,
    sessions_path: Option<PathBuf>,
}

impl SessionStore {
    pub(crate) fn load(data_dir: Option<&Path>) -> Result<Self, ExtensionError> {
        let Some(dir) = data_dir else {
            return Ok(Self {
                state: ParkingMutex::new(ChannelSessionsState::default()),
                persist_lock: AsyncMutex::new(()),
                sessions_path: None,
            });
        };

        let sessions_path = dir.join(CHANNEL_SESSIONS_FILE);
        let state =
            match astrcode_extension_sdk::hostpaths::read_json_state::<ChannelSessionsState>(
                &sessions_path,
            )
            .map_err(|error| ExtensionError::Internal(format!("load channel sessions: {error}")))?
            {
                Some(existing) => existing,
                None => load_legacy_telegram_state(&dir.join(LEGACY_TELEGRAM_SESSIONS_FILE))?,
            };

        Ok(Self {
            state: ParkingMutex::new(state),
            persist_lock: AsyncMutex::new(()),
            sessions_path: Some(sessions_path),
        })
    }

    pub(crate) fn get(
        &self,
        account_scope: &str,
        umo: &str,
        legacy_key: Option<&str>,
    ) -> Option<String> {
        let guard = self.state.lock();
        let account_sessions = guard.by_account.get(account_scope)?;
        account_sessions
            .get(umo)
            .or_else(|| legacy_key.and_then(|key| account_sessions.get(key)))
            .cloned()
    }

    pub(crate) fn set(
        &self,
        account_scope: &str,
        umo: &str,
        legacy_key: Option<&str>,
        session_id: String,
    ) {
        let mut guard = self.state.lock();
        let account_sessions = guard
            .by_account
            .entry(account_scope.to_owned())
            .or_default();
        if let Some(legacy_key) = legacy_key
            && legacy_key != umo
        {
            account_sessions.remove(legacy_key);
        }
        account_sessions.insert(umo.to_owned(), session_id);
    }

    pub(crate) fn migrate_legacy_key(
        &self,
        account_scope: &str,
        umo: &str,
        legacy_key: &str,
    ) -> bool {
        if legacy_key == umo {
            return false;
        }
        let mut guard = self.state.lock();
        let Some(account_sessions) = guard.by_account.get_mut(account_scope) else {
            return false;
        };
        let Some(session_id) = account_sessions.remove(legacy_key) else {
            return false;
        };
        account_sessions.entry(umo.to_owned()).or_insert(session_id);
        true
    }

    pub(crate) fn remove(
        &self,
        account_scope: &str,
        umo: &str,
        legacy_key: Option<&str>,
    ) -> Option<String> {
        let mut guard = self.state.lock();
        let account_sessions = guard.by_account.get_mut(account_scope)?;
        let removed_umo = account_sessions.remove(umo);
        let removed_legacy = legacy_key.and_then(|key| account_sessions.remove(key));
        removed_umo.or(removed_legacy)
    }

    pub(crate) fn list_all(&self) -> Vec<ChannelSessionBinding> {
        let guard = self.state.lock();
        let mut bindings = Vec::new();
        for (account_scope, entries) in &guard.by_account {
            for (umo, session_id) in entries {
                let parsed = parse_canonical_umo(umo);
                bindings.push(ChannelSessionBinding {
                    account_scope: account_scope.clone(),
                    umo: umo.clone(),
                    session_id: session_id.clone(),
                    platform: parsed.map(|parts| parts.0.to_owned()),
                    instance_id: parsed.map(|parts| parts.1.to_owned()),
                    chat_kind: parsed.map(|parts| parts.2.to_owned()),
                    chat_id: parsed.map(|parts| parts.3.to_owned()),
                });
            }
        }
        bindings.sort_by(|left, right| {
            (&left.account_scope, &left.umo).cmp(&(&right.account_scope, &right.umo))
        });
        bindings
    }

    pub(crate) fn len(&self) -> usize {
        self.state
            .lock()
            .by_account
            .values()
            .map(HashMap::len)
            .sum()
    }

    pub(crate) async fn persist_account(
        &self,
        account_scope: String,
    ) -> Result<(), ExtensionError> {
        let Some(path) = &self.sessions_path else {
            return Ok(());
        };
        let path = path.clone();
        let _persist_guard = self.persist_lock.lock().await;
        let sessions = self
            .state
            .lock()
            .by_account
            .get(&account_scope)
            .cloned()
            .unwrap_or_default();
        astrcode_extension_sdk::hostpaths::update_json_state_async(
            path,
            move |state: Option<ChannelSessionsState>| {
                let mut state = state.unwrap_or_default();
                state.version = CURRENT_STORE_VERSION;
                if sessions.is_empty() {
                    state.by_account.remove(&account_scope);
                } else {
                    state.by_account.insert(account_scope, sessions);
                }
                Ok((Some(state), ()))
            },
        )
        .await
        .map_err(|error| ExtensionError::Internal(format!("persist channel sessions: {error}")))
    }
}

fn parse_canonical_umo(umo: &str) -> Option<(&str, &str, &str, &str)> {
    let mut parts = umo.splitn(4, ':');
    let platform = parts.next()?;
    let instance_id = parts.next()?;
    let chat_kind = parts.next()?;
    let chat_id = parts.next()?;
    if !matches!(platform, "telegram" | "qq" | "qq_official")
        || instance_id.is_empty()
        || !matches!(chat_kind, "direct" | "group" | "channel" | "guild_dm")
        || chat_id.is_empty()
    {
        return None;
    }
    Some((platform, instance_id, chat_kind, chat_id))
}

fn load_legacy_telegram_state(legacy_path: &Path) -> Result<ChannelSessionsState, ExtensionError> {
    let legacy = astrcode_extension_sdk::hostpaths::read_json_state::<LegacyTelegramSessionsState>(
        legacy_path,
    )
    .map_err(|error| ExtensionError::Internal(format!("load legacy telegram sessions: {error}")))?;
    Ok(ChannelSessionsState {
        version: CURRENT_STORE_VERSION,
        by_account: legacy.map(|state| state.by_bot).unwrap_or_default(),
    })
}
