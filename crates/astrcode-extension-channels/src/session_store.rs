//! Multi-channel UMO session mapping store.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use astrcode_extension_sdk::extension::ExtensionError;
use parking_lot::Mutex as ParkingMutex;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;

const CHANNEL_SESSIONS_FILE: &str = "channel-sessions.json";
const CURRENT_STORE_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ChannelSessionsState {
    version: u32,
    #[serde(default)]
    by_account: HashMap<String, HashMap<String, String>>,
    /// Tracks whether each persisted channel session was created with owner-DM privileges so
    /// edits to `ownerIdentities` rotate sessions safely across reloads and restarts.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    owner_dm_sessions: HashMap<String, bool>,
}

impl Default for ChannelSessionsState {
    fn default() -> Self {
        Self {
            version: CURRENT_STORE_VERSION,
            by_account: HashMap::new(),
            owner_dm_sessions: HashMap::new(),
        }
    }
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
        let state = astrcode_extension_sdk::hostpaths::read_json_state::<ChannelSessionsState>(
            &sessions_path,
        )
        .map_err(|error| ExtensionError::Internal(format!("load channel sessions: {error}")))?
        .unwrap_or_default();

        Ok(Self {
            state: ParkingMutex::new(state),
            persist_lock: AsyncMutex::new(()),
            sessions_path: Some(sessions_path),
        })
    }

    pub(crate) fn get(&self, account_scope: &str, umo: &str) -> Option<String> {
        let guard = self.state.lock();
        guard.by_account.get(account_scope)?.get(umo).cloned()
    }

    pub(crate) fn set(&self, account_scope: &str, umo: &str, session_id: String) {
        self.set_with_owner_dm(account_scope, umo, session_id, false);
    }

    pub(crate) fn set_with_owner_dm(
        &self,
        account_scope: &str,
        umo: &str,
        session_id: String,
        is_owner_dm: bool,
    ) {
        let mut guard = self.state.lock();
        if let Some(old_id) = guard
            .by_account
            .entry(account_scope.to_owned())
            .or_default()
            .insert(umo.to_owned(), session_id.clone())
            && old_id != session_id
        {
            guard.owner_dm_sessions.remove(&old_id);
        }
        guard.owner_dm_sessions.insert(session_id, is_owner_dm);
    }

    pub(crate) fn owner_dm_flag(&self, session_id: &str) -> Option<bool> {
        self.state.lock().owner_dm_sessions.get(session_id).copied()
    }

    pub(crate) fn remove(&self, account_scope: &str, umo: &str) -> Option<String> {
        let mut guard = self.state.lock();
        let removed = guard.by_account.get_mut(account_scope)?.remove(umo);
        if let Some(ref sid) = removed {
            guard.owner_dm_sessions.remove(sid);
        }
        removed
    }

    pub(crate) fn remove_by_session_id(&self, session_id: &str) -> Vec<String> {
        let mut guard = self.state.lock();
        guard.owner_dm_sessions.remove(session_id);
        let mut affected = Vec::new();
        for (account_scope, entries) in &mut guard.by_account {
            let before = entries.len();
            entries.retain(|_, bound_id| bound_id != session_id);
            if entries.len() != before {
                affected.push(account_scope.clone());
            }
        }
        guard.by_account.retain(|_, entries| !entries.is_empty());
        affected.sort();
        affected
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
        let (sessions, owner_flags) = {
            let guard = self.state.lock();
            let sessions = guard
                .by_account
                .get(&account_scope)
                .cloned()
                .unwrap_or_default();
            let flags: HashMap<String, bool> = sessions
                .values()
                .filter_map(|sid| {
                    guard
                        .owner_dm_sessions
                        .get(sid)
                        .copied()
                        .map(|v| (sid.clone(), v))
                })
                .collect();
            (sessions, flags)
        };
        astrcode_extension_sdk::hostpaths::update_json_state_async(
            path,
            move |state: Option<ChannelSessionsState>| {
                let mut state = state.unwrap_or_default();
                state.version = CURRENT_STORE_VERSION;
                if let Some(previous) = state.by_account.get(&account_scope) {
                    for sid in previous.values() {
                        state.owner_dm_sessions.remove(sid);
                    }
                }
                if sessions.is_empty() {
                    state.by_account.remove(&account_scope);
                } else {
                    state.by_account.insert(account_scope, sessions);
                    state.owner_dm_sessions.extend(owner_flags);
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
