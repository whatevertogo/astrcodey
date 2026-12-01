//! Multi-channel UMO session mapping store with legacy Telegram state migration.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use astrcode_extension_sdk::extension::ExtensionError;
use parking_lot::Mutex as ParkingMutex;
use serde::{Deserialize, Serialize};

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

pub(crate) struct SessionStore {
    state: ParkingMutex<ChannelSessionsState>,
    sessions_path: Option<PathBuf>,
}

impl SessionStore {
    pub(crate) fn load(data_dir: Option<&Path>) -> Result<Self, ExtensionError> {
        let Some(dir) = data_dir else {
            return Ok(Self {
                state: ParkingMutex::new(ChannelSessionsState::default()),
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

    pub(crate) async fn persist_account(
        &self,
        account_scope: String,
    ) -> Result<(), ExtensionError> {
        let Some(path) = &self.sessions_path else {
            return Ok(());
        };
        let path = path.clone();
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
