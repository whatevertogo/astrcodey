//! Mode state and plan artifact persistence.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use astrcode_extension_sdk::hostpaths;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct PendingModeTransition {
    pub id: String,
    pub context: String,
}

/// Per-session mode state persisted to disk.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct ModeState {
    pub current_mode: String,
    pub previous_mode: Option<String>,
    /// Transition context remains pending until its provider cycle is durably committed.
    pub pending_transition: Option<PendingModeTransition>,
    /// True if the user entered plan mode (slash command / keybinding).
    /// False if the LLM entered plan mode via `switchMode` tool call.
    /// Controls whether exiting plan mode requires user approval.
    pub user_initiated: bool,
}

impl ModeState {
    pub(crate) fn initial() -> Self {
        Self {
            current_mode: "code".into(),
            previous_mode: None,
            pending_transition: None,
            user_initiated: false,
        }
    }

    pub(crate) fn replace_pending_transition(&mut self, context: Option<String>) {
        self.pending_transition = context.map(|context| PendingModeTransition {
            id: uuid::Uuid::new_v4().to_string(),
            context,
        });
    }

    fn acknowledge_transition(&mut self, contribution_id: &str) -> bool {
        let matches = self
            .pending_transition
            .as_ref()
            .is_some_and(|pending| pending.id == contribution_id);
        if matches {
            self.pending_transition = None;
        }
        matches
    }
}

const MODE_STATE_FILE: &str = "mode-state.json";
const PLAN_FILE: &str = "plan.md";

/// Compute the mode state storage root from a known session base directory.
pub(crate) fn mode_dir_from_base(base: &Path) -> PathBuf {
    base.join("mode")
}

/// Compute the plan artifact directory from a known session base directory.
pub(crate) fn plan_dir_from_base(base: &Path) -> PathBuf {
    base.join("plan")
}

/// Session-scoped in-memory cache for mode state to avoid re-reading `mode-state.json` on every
/// `PreToolUse` check. All writes go through `ModeStateCache` so disk and cache stay consistent.
#[derive(Default)]
pub(crate) struct ModeStateCache {
    entries: Mutex<HashMap<PathBuf, (u64, Option<ModeState>)>>,
    next_seq: AtomicU64,
}

impl ModeStateCache {
    pub(crate) async fn get_or_load(&self, mode_root: &Path) -> Result<ModeState, String> {
        let start_seq = {
            let guard = self
                .entries
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some((_, Some(cached))) = guard.get(mode_root) {
                return Ok(cached.clone());
            }
            guard.get(mode_root).map(|(seq, _)| *seq).unwrap_or(0)
        };
        let loaded = load_mode_state(mode_root).await?;
        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = guard.entry(mode_root.to_path_buf()).or_insert((0, None));
        if entry.0 == start_seq && entry.1.is_none() {
            entry.1 = Some(loaded.clone());
        }
        Ok(entry.1.clone().unwrap_or(loaded))
    }

    pub(crate) async fn update<R, F>(&self, mode_root: &Path, update: F) -> Result<R, String>
    where
        R: Send + 'static,
        F: FnOnce(&mut ModeState) -> Result<(bool, R), String> + Send + 'static,
    {
        let seq = self.next_seq.fetch_add(1, Ordering::AcqRel) + 1;
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(mode_root.to_path_buf(), (seq, None));
        let (latest_state, output) = update_mode_state_snapshot(mode_root, update).await?;
        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = guard.get_mut(mode_root)
            && entry.0 == seq
        {
            entry.1 = Some(latest_state);
        }
        Ok(output)
    }

    pub(crate) async fn acknowledge(
        &self,
        mode_root: &Path,
        contribution_id: &str,
    ) -> Result<(), String> {
        let seq = self.next_seq.fetch_add(1, Ordering::AcqRel) + 1;
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(mode_root.to_path_buf(), (seq, None));
        if let Some(updated) = acknowledge_mode_transition(mode_root, contribution_id).await? {
            let mut guard = self
                .entries
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(entry) = guard.get_mut(mode_root)
                && entry.0 == seq
            {
                entry.1 = Some(updated);
            }
        }
        Ok(())
    }

    pub(crate) fn evict(&self, mode_root: &Path) {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(mode_root);
    }
}

pub(crate) async fn load_mode_state(root: &Path) -> Result<ModeState, String> {
    Ok(hostpaths::read_json_state_async(root.join(MODE_STATE_FILE))
        .await
        .map_err(|e| format!("read mode state: {e}"))?
        .unwrap_or_else(ModeState::initial))
}

async fn update_mode_state_snapshot<R, F>(root: &Path, update: F) -> Result<(ModeState, R), String>
where
    R: Send + 'static,
    F: FnOnce(&mut ModeState) -> Result<(bool, R), String> + Send + 'static,
{
    hostpaths::update_json_state_async(
        root.join(MODE_STATE_FILE),
        move |state: Option<ModeState>| {
            let mut state = state.unwrap_or_else(ModeState::initial);
            match update(&mut state) {
                Ok((true, output)) => {
                    let snapshot = state.clone();
                    Ok((Some(state), Ok((snapshot, output))))
                },
                Ok((false, output)) => Ok((None, Ok((state, output)))),
                Err(error) => Ok((None, Err(error))),
            }
        },
    )
    .await
    .map_err(|error| format!("update mode state: {error}"))?
}

pub(crate) async fn acknowledge_mode_transition(
    root: &Path,
    contribution_id: &str,
) -> Result<Option<ModeState>, String> {
    let contribution_id = contribution_id.to_owned();
    hostpaths::update_json_state_async(
        root.join(MODE_STATE_FILE),
        move |state: Option<ModeState>| {
            let Some(mut state) = state else {
                return Ok((None, None));
            };
            if !state.acknowledge_transition(&contribution_id) {
                return Ok((None, None));
            }
            let snapshot = state.clone();
            Ok((Some(state), Some(snapshot)))
        },
    )
    .await
    .map_err(|error| format!("ack mode transition: {error}"))
}

fn plan_file_path(plan_dir: &Path) -> PathBuf {
    plan_dir.join(PLAN_FILE)
}

pub(crate) async fn load_plan_async(plan_dir: &Path) -> Result<Option<String>, String> {
    let plan_dir = plan_dir.to_path_buf();
    tokio::task::spawn_blocking(move || load_plan(&plan_dir))
        .await
        .map_err(|error| format!("plan read task failed: {error}"))?
}

pub(crate) fn load_plan(plan_dir: &Path) -> Result<Option<String>, String> {
    let path = plan_file_path(plan_dir);
    match std::fs::read_to_string(&path) {
        Ok(content) => Ok(Some(content)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("read plan artifact: {e}")),
    }
}

pub(crate) fn save_plan(plan_dir: &Path, content: &str) -> Result<String, String> {
    std::fs::create_dir_all(plan_dir).map_err(|e| format!("create plan directory: {e}"))?;
    let path = plan_file_path(plan_dir);
    hostpaths::write_file_atomic(&path, content).map_err(|e| format!("save plan artifact: {e}"))?;
    Ok(path.to_string_lossy().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn save_mode_state(root: &Path, state: &ModeState) -> Result<(), String> {
        hostpaths::write_json_state_async(root.join(MODE_STATE_FILE), state)
            .await
            .map_err(|e| format!("save mode state: {e}"))
    }

    #[tokio::test]
    async fn transition_is_retryable_and_old_ack_cannot_clear_a_newer_transition() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut state = ModeState::initial();
        state.replace_pending_transition(Some("enter plan".into()));
        let first_id = state.pending_transition.as_ref().unwrap().id.clone();
        save_mode_state(root, &state).await.unwrap();

        let prepared_again = load_mode_state(root).await.unwrap();
        assert_eq!(
            prepared_again.pending_transition.as_ref().unwrap().id,
            first_id,
            "preparing again after failure must retain the same contribution"
        );

        state.replace_pending_transition(Some("return to code".into()));
        let newer = state.pending_transition.clone().unwrap();
        save_mode_state(root, &state).await.unwrap();
        acknowledge_mode_transition(root, &first_id).await.unwrap();
        assert_eq!(
            load_mode_state(root)
                .await
                .unwrap()
                .pending_transition
                .as_ref(),
            Some(&newer)
        );
        acknowledge_mode_transition(root, &newer.id).await.unwrap();
        assert!(
            load_mode_state(root)
                .await
                .unwrap()
                .pending_transition
                .is_none()
        );
    }
}
