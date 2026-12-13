//! Fail-closed session ownership lineage, tool availability policy (§4.5), and scope ACL (§4.4).

use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

use astrcode_extension_sdk::{host::ExtensionHost, types::project_key_from_path};
use parking_lot::RwLock;

use crate::{
    config::{CHANNELS_EXTENSION_ID, EXTENSION_ID},
    model::{OwnerKind, Scope, ScopeKind, SessionBinding, SurfaceKind, now_rfc3339},
    store::{
        StoreManager,
        reader::{StoreError, get_session_binding},
        writer::WriteCommand,
    },
};

const MAX_PARENT_WALK_DEPTH: usize = 16;

#[derive(Debug, thiserror::Error)]
pub(crate) enum AccessError {
    #[error("permission denied: {0}")]
    Denied(String),
    #[error("invalid argument: {0}")]
    InvalidInput(String),
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// Resolved memory tool capabilities for a single session (§4.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionToolPolicy {
    pub readable_scopes: Vec<Scope>,
    pub writable_scopes: Vec<Scope>,
    pub can_search: bool,
    pub can_save: bool,
    pub can_forget: bool,
    pub can_history_search: bool,
    /// One-way read-only opt-in access to untrusted `person` / `group` scopes (`scope="social"` or
    /// explicit `person:...` / `group:...`). Granted ONLY to Owner root sessions.
    pub can_read_social: bool,
}

impl SessionToolPolicy {
    pub(crate) fn denied() -> Self {
        Self {
            readable_scopes: Vec::new(),
            writable_scopes: Vec::new(),
            can_search: false,
            can_save: false,
            can_forget: false,
            can_history_search: false,
            can_read_social: false,
        }
    }

    pub(crate) fn is_tool_visible(&self, tool_name: &str) -> bool {
        match tool_name {
            "memory_search" => self.can_search,
            "memory_save" => self.can_save,
            "memory_forget" => self.can_forget,
            "history_search" => self.can_history_search,
            _ => true,
        }
    }
}

pub(crate) struct AccessController {
    /// Hot in-memory session lineage cache; backed durably by global DB `session_bindings`.
    bindings: RwLock<HashMap<String, SessionBinding>>,
}

impl Default for AccessController {
    fn default() -> Self {
        Self {
            bindings: RwLock::new(HashMap::new()),
        }
    }
}

impl AccessController {
    /// Records session lineage during `PromptBuild` (§3.3).
    ///
    /// Order invariant: inspect `parent_session_id` FIRST; only consult `source_extension` on root
    /// sessions so a subagent spawned by an extension tool inside a user session inherits user
    /// ownership rather than being misclassified.
    ///
    /// Writes synchronously to the in-memory cache and persists asynchronously so `PromptBuild`
    /// never blocks on the single-writer queue.
    pub(crate) async fn record_prompt_build_lineage(
        &self,
        store: &StoreManager,
        host: Option<&ExtensionHost>,
        session_id: &str,
        working_dir: &Path,
        source_extension: Option<&str>,
        parent_session_id: Option<&str>,
    ) -> SessionBinding {
        let project_key = project_key_opt(working_dir);
        let now = now_rfc3339();

        let binding = if let Some(parent_id) = parent_session_id.filter(|s| !s.is_empty()) {
            let parent = self
                .resolve_session_binding(store, host, parent_id, Some(working_dir))
                .await;
            SessionBinding {
                session_id: session_id.to_owned(),
                root_session_id: parent.root_session_id,
                owner_kind: parent.owner_kind,
                surface: parent.surface,
                counterpart: parent.counterpart,
                project_key: parent.project_key.or(project_key),
                updated_at: now,
            }
        } else {
            // Preserve existing channels `context.bind` surface/counterpart if this is a post-compact
            // rebuild of an already-bound root session.
            let existing = self.lookup_cached_or_db(store, session_id).await;
            let owner_kind = match source_extension.map(str::trim).filter(|s| !s.is_empty()) {
                None => OwnerKind::User,
                Some(ext) => OwnerKind::Extension(ext.to_owned()),
            };
            SessionBinding {
                session_id: session_id.to_owned(),
                root_session_id: session_id.to_owned(),
                owner_kind,
                surface: existing.as_ref().and_then(|b| b.surface),
                counterpart: existing.as_ref().and_then(|b| b.counterpart.clone()),
                project_key: project_key.or_else(|| existing.and_then(|b| b.project_key)),
                updated_at: now,
            }
        };

        self.bindings
            .write()
            .insert(session_id.to_owned(), binding.clone());
        store
            .global()
            .writer()
            .try_send_fire_and_forget(WriteCommand::UpsertSessionBinding {
                binding: binding.clone(),
                reply: None,
            });
        binding
    }

    /// Resolves a session's ownership binding from cache -> DB -> lazy `session_inspect.snapshot`
    /// fallback (handles `/fork` and `fork_context: true` subagents that bypass `PromptBuild`).
    /// Fails closed to `OwnerKind::Extension("unknown")` when ownership cannot be established.
    pub(crate) async fn resolve_session_binding(
        &self,
        store: &StoreManager,
        host: Option<&ExtensionHost>,
        session_id: &str,
        working_dir_hint: Option<&Path>,
    ) -> SessionBinding {
        if let Some(cached) = self.bindings.read().get(session_id).cloned() {
            return cached;
        }
        if let Some(from_db) = self.lookup_cached_or_db(store, session_id).await {
            self.bindings
                .write()
                .insert(session_id.to_owned(), from_db.clone());
            return from_db;
        }

        if let Some(host) = host
            && let Some(resolved) = self
                .resolve_via_session_inspect(store, host, session_id)
                .await
        {
            self.bindings
                .write()
                .insert(session_id.to_owned(), resolved.clone());
            store
                .global()
                .writer()
                .try_send_fire_and_forget(WriteCommand::UpsertSessionBinding {
                    binding: resolved.clone(),
                    reply: None,
                });
            return resolved;
        }

        // Fail-closed: never assume `OwnerKind::User` when lineage cannot be proven.
        SessionBinding {
            session_id: session_id.to_owned(),
            root_session_id: session_id.to_owned(),
            owner_kind: OwnerKind::Extension("unknown".to_owned()),
            surface: None,
            counterpart: None,
            project_key: working_dir_hint.and_then(project_key_opt),
            updated_at: now_rfc3339(),
        }
    }

    /// Persists a `memory.context.bind@2` binding synchronously (channels needs durability before
    /// submitting the first turn).
    pub(crate) async fn bind_channels_context(
        &self,
        store: &StoreManager,
        caller_extension_id: &str,
        session_id: &str,
        surface: SurfaceKind,
        counterpart: String,
    ) -> Result<SessionBinding, AccessError> {
        if caller_extension_id != CHANNELS_EXTENSION_ID && caller_extension_id != EXTENSION_ID {
            return Err(AccessError::Denied(format!(
                "caller `{caller_extension_id}` is not authorized to call memory.context.bind"
            )));
        }
        validate_counterpart(surface, &counterpart)?;

        let existing = self.lookup_cached_or_db(store, session_id).await;
        if let Some(ref ex) = existing
            && ex.owner_kind == OwnerKind::User
        {
            return Err(AccessError::Denied(
                "cannot rebind a user-owned session via channels context.bind".into(),
            ));
        }

        let binding = SessionBinding {
            session_id: session_id.to_owned(),
            root_session_id: existing
                .as_ref()
                .map(|b| b.root_session_id.clone())
                .unwrap_or_else(|| session_id.to_owned()),
            owner_kind: OwnerKind::Extension(caller_extension_id.to_owned()),
            surface: Some(surface),
            counterpart: Some(counterpart),
            project_key: existing.and_then(|b| b.project_key),
            updated_at: now_rfc3339(),
        };

        store
            .global()
            .writer()
            .send_and_wait(|reply| WriteCommand::UpsertSessionBinding {
                binding: binding.clone(),
                reply: Some(reply),
            })
            .await?;

        self.bindings
            .write()
            .insert(session_id.to_owned(), binding.clone());
        Ok(binding)
    }

    pub(crate) fn evict_session(&self, session_id: &str) {
        self.bindings.write().remove(session_id);
    }

    /// Fail-closed injection gate (§3.3): memory only auto-injects for user-owned sessions and
    /// their descendants. Channels and all other extensions control their own hooks.
    pub(crate) fn should_memory_auto_inject(binding: &SessionBinding) -> bool {
        binding.owner_kind == OwnerKind::User
    }

    /// Memory only auto-extracts on root user sessions (not child subagents or extension sessions).
    pub(crate) fn should_memory_auto_extract(binding: &SessionBinding) -> bool {
        binding.owner_kind == OwnerKind::User && binding.session_id == binding.root_session_id
    }

    /// True ONLY for Owner root sessions: direct user-created root sessions (`OwnerKind::User`)
    /// and `astrcode-channels` root sessions bound as `direct` + `owner` (never subagents,
    /// group chats, non-owner DMs, or other extensions).
    pub(crate) fn is_owner_root_session(binding: &SessionBinding) -> bool {
        if binding.session_id != binding.root_session_id {
            return false;
        }
        match &binding.owner_kind {
            OwnerKind::User => true,
            OwnerKind::Extension(ext) if ext == CHANNELS_EXTENSION_ID => {
                binding.surface == Some(SurfaceKind::Direct)
                    && binding.counterpart.as_deref() == Some("owner")
            },
            OwnerKind::Extension(_) => false,
        }
    }

    /// True for sessions where `MemoryTurnEndHandler` should persist "别记住 / off the record"
    /// turns into `suppressed_ranges` (coding root sessions AND channels Owner DM root sessions).
    pub(crate) fn should_record_do_not_remember(binding: &SessionBinding) -> bool {
        Self::is_owner_root_session(binding)
    }

    /// Computes exact per-session tool availability and scope boundaries (§4.5).
    pub(crate) fn tool_policy(
        binding: &SessionBinding,
        working_dir: Option<&Path>,
    ) -> SessionToolPolicy {
        let is_subagent = binding.session_id != binding.root_session_id;
        match &binding.owner_kind {
            OwnerKind::User => {
                let mut scopes = vec![Scope::owner()];
                let project_key = binding
                    .project_key
                    .clone()
                    .or_else(|| working_dir.and_then(project_key_opt));
                if let Some(pk) = project_key {
                    scopes.push(Scope::project(pk));
                }
                if is_subagent {
                    SessionToolPolicy {
                        readable_scopes: scopes,
                        writable_scopes: Vec::new(),
                        can_search: true,
                        can_save: false,
                        can_forget: false,
                        can_history_search: true,
                        can_read_social: false,
                    }
                } else {
                    SessionToolPolicy {
                        readable_scopes: scopes.clone(),
                        writable_scopes: scopes,
                        can_search: true,
                        can_save: true,
                        can_forget: true,
                        can_history_search: true,
                        can_read_social: true,
                    }
                }
            },
            OwnerKind::Extension(ext) if ext == CHANNELS_EXTENSION_ID => {
                let (Some(surface), Some(counterpart)) =
                    (binding.surface, binding.counterpart.as_deref())
                else {
                    return SessionToolPolicy::denied();
                };
                match surface {
                    SurfaceKind::Direct if counterpart == "owner" => {
                        if is_subagent {
                            SessionToolPolicy {
                                readable_scopes: vec![Scope::owner()],
                                writable_scopes: Vec::new(),
                                can_search: true,
                                can_save: false,
                                can_forget: false,
                                can_history_search: true,
                                can_read_social: false,
                            }
                        } else {
                            SessionToolPolicy {
                                readable_scopes: vec![Scope::owner()],
                                writable_scopes: vec![Scope::owner()],
                                can_search: true,
                                can_save: true,
                                can_forget: true,
                                can_history_search: true,
                                can_read_social: true,
                            }
                        }
                    },
                    SurfaceKind::Direct => {
                        let Ok(scope) = Scope::parse_wire(counterpart) else {
                            return SessionToolPolicy::denied();
                        };
                        if scope.kind != ScopeKind::Person {
                            return SessionToolPolicy::denied();
                        }
                        SessionToolPolicy {
                            readable_scopes: vec![scope],
                            writable_scopes: Vec::new(),
                            can_search: true,
                            can_save: false,
                            can_forget: false,
                            can_history_search: false,
                            can_read_social: false,
                        }
                    },
                    SurfaceKind::Group => {
                        let Ok(scope) = Scope::parse_wire(counterpart) else {
                            return SessionToolPolicy::denied();
                        };
                        if scope.kind != ScopeKind::Group {
                            return SessionToolPolicy::denied();
                        }
                        SessionToolPolicy {
                            readable_scopes: vec![scope],
                            writable_scopes: Vec::new(),
                            can_search: true,
                            can_save: false,
                            can_forget: false,
                            can_history_search: false,
                            can_read_social: false,
                        }
                    },
                }
            },
            OwnerKind::Extension(_) => SessionToolPolicy::denied(),
        }
    }

    /// Service-layer scope ACL (§4.4).
    ///
    /// - `astrcode.memory`: R/W all scopes.
    /// - `astrcode-channels`: R `owner` + R/W `person` / `group`. Cannot read/write `project`.
    ///   Direct `record.upsert` cannot write `owner`; channels `ingest` enforces §8.4 trust gate.
    /// - Any other caller: denied.
    pub(crate) fn check_service_read(
        caller_extension_id: &str,
        scope: &Scope,
    ) -> Result<(), AccessError> {
        if caller_extension_id == EXTENSION_ID {
            return Ok(());
        }
        if caller_extension_id == CHANNELS_EXTENSION_ID {
            return match scope.kind {
                ScopeKind::Owner | ScopeKind::Person | ScopeKind::Group => Ok(()),
                ScopeKind::Project => Err(AccessError::Denied(
                    "channels cannot access project memory scopes".into(),
                )),
            };
        }
        Err(AccessError::Denied(format!(
            "caller `{caller_extension_id}` is not authorized to read memory scope `{}`",
            scope.display_label()
        )))
    }

    pub(crate) fn check_service_direct_write(
        caller_extension_id: &str,
        scope: &Scope,
    ) -> Result<(), AccessError> {
        if caller_extension_id == EXTENSION_ID {
            return Ok(());
        }
        if caller_extension_id == CHANNELS_EXTENSION_ID {
            return match scope.kind {
                ScopeKind::Person | ScopeKind::Group => Ok(()),
                ScopeKind::Owner | ScopeKind::Project => Err(AccessError::Denied(format!(
                    "channels cannot directly write trusted scope `{}` via record.upsert; use ingest",
                    scope.display_label()
                ))),
            };
        }
        Err(AccessError::Denied(format!(
            "caller `{caller_extension_id}` is not authorized to write memory scope `{}`",
            scope.display_label()
        )))
    }

    pub(crate) fn check_service_ingest_scope(
        caller_extension_id: &str,
        scope: &Scope,
    ) -> Result<(), AccessError> {
        if caller_extension_id == EXTENSION_ID {
            return Ok(());
        }
        if caller_extension_id == CHANNELS_EXTENSION_ID {
            return match scope.kind {
                // `owner` is allowed as an ingest target, subject to §8.4 structural evidence +
                // group-chat trust gates inside the extraction pipeline.
                ScopeKind::Owner | ScopeKind::Person | ScopeKind::Group => Ok(()),
                ScopeKind::Project => Err(AccessError::Denied(
                    "channels cannot ingest into project memory scopes".into(),
                )),
            };
        }
        Err(AccessError::Denied(format!(
            "caller `{caller_extension_id}` is not authorized to ingest into scope `{}`",
            scope.display_label()
        )))
    }

    async fn lookup_cached_or_db(
        &self,
        store: &StoreManager,
        session_id: &str,
    ) -> Option<SessionBinding> {
        if let Some(hit) = self.bindings.read().get(session_id).cloned() {
            return Some(hit);
        }
        let sid = session_id.to_owned();
        store
            .read_global(move |conn| get_session_binding(conn, &sid))
            .await
            .ok()
            .flatten()
    }

    async fn resolve_via_session_inspect(
        &self,
        store: &StoreManager,
        host: &ExtensionHost,
        session_id: &str,
    ) -> Option<SessionBinding> {
        let inspect = host.session_inspect().ok()?;
        let mut cursor_id = session_id.to_owned();
        let mut visited = HashSet::new();
        let mut leaf_working_dir: Option<String> = None;

        for _ in 0..MAX_PARENT_WALK_DEPTH {
            if !visited.insert(cursor_id.clone()) {
                return None;
            }
            let snap = inspect.snapshot(&cursor_id).await.ok()?.snapshot;
            if leaf_working_dir.is_none() && !snap.working_dir.is_empty() {
                leaf_working_dir = Some(snap.working_dir.clone());
            }
            if let Some(parent_id) = snap.parent_session_id.filter(|p| !p.is_empty()) {
                // Short-circuit if parent is already cached/persisted.
                if let Some(parent_binding) = self.lookup_cached_or_db(store, &parent_id).await {
                    return Some(SessionBinding {
                        session_id: session_id.to_owned(),
                        root_session_id: parent_binding.root_session_id,
                        owner_kind: parent_binding.owner_kind,
                        surface: parent_binding.surface,
                        counterpart: parent_binding.counterpart,
                        project_key: parent_binding.project_key.or_else(|| {
                            leaf_working_dir
                                .as_deref()
                                .and_then(|d| project_key_opt(Path::new(d)))
                        }),
                        updated_at: now_rfc3339(),
                    });
                }
                cursor_id = parent_id;
                continue;
            }

            // Reached the root session.
            let root_existing = self.lookup_cached_or_db(store, &snap.session_id).await;
            let owner_kind = match snap
                .source_extension
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                None => OwnerKind::User,
                Some(ext) => OwnerKind::Extension(ext.to_owned()),
            };
            let project_key = root_existing
                .as_ref()
                .and_then(|b| b.project_key.clone())
                .or_else(|| {
                    leaf_working_dir
                        .as_deref()
                        .and_then(|d| project_key_opt(Path::new(d)))
                })
                .or_else(|| project_key_opt(Path::new(&snap.working_dir)));
            return Some(SessionBinding {
                session_id: session_id.to_owned(),
                root_session_id: snap.session_id,
                owner_kind,
                surface: root_existing.as_ref().and_then(|b| b.surface),
                counterpart: root_existing.and_then(|b| b.counterpart),
                project_key,
                updated_at: now_rfc3339(),
            });
        }
        None
    }
}

pub(crate) fn project_key_opt(working_dir: &Path) -> Option<String> {
    let s = working_dir.to_string_lossy();
    if s.trim().is_empty() {
        return None;
    }
    let key = project_key_from_path(working_dir);
    (!key.trim().is_empty()).then_some(key)
}

fn validate_counterpart(surface: SurfaceKind, counterpart: &str) -> Result<(), AccessError> {
    match surface {
        SurfaceKind::Direct => {
            if counterpart == "owner" {
                return Ok(());
            }
            let scope = Scope::parse_wire(counterpart).map_err(AccessError::InvalidInput)?;
            if scope.kind != ScopeKind::Person {
                return Err(AccessError::InvalidInput(
                    "direct surface counterpart must be `owner` or `person:<platform>:<id>`".into(),
                ));
            }
            Ok(())
        },
        SurfaceKind::Group => {
            let scope = Scope::parse_wire(counterpart).map_err(AccessError::InvalidInput)?;
            if scope.kind != ScopeKind::Group {
                return Err(AccessError::InvalidInput(
                    "group surface counterpart must be `group:<platform>:<id>`".into(),
                ));
            }
            Ok(())
        },
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[tokio::test]
    async fn prompt_build_lineage_is_fail_closed_and_checks_parent_before_source_extension() {
        let dir = TempDir::new().unwrap();
        let store = StoreManager::open(dir.path().to_path_buf()).unwrap();
        let access = AccessController::default();

        // 1. User root session -> auto-inject + full tools.
        let user_root = access
            .record_prompt_build_lineage(&store, None, "u-root", Path::new("/repo"), None, None)
            .await;
        assert!(AccessController::should_memory_auto_inject(&user_root));
        assert!(AccessController::should_memory_auto_extract(&user_root));
        let user_policy = AccessController::tool_policy(&user_root, Some(Path::new("/repo")));
        assert!(user_policy.can_search && user_policy.can_save && user_policy.can_forget);
        assert_eq!(user_policy.readable_scopes.len(), 2);

        // 2. Child of user root carrying an extension's `source_extension` MUST still inherit
        //    User ownership (parent checked FIRST!), while disabling write tools.
        let child = access
            .record_prompt_build_lineage(
                &store,
                None,
                "u-child",
                Path::new("/repo"),
                Some("astrcode-subagent"),
                Some("u-root"),
            )
            .await;
        assert_eq!(child.owner_kind, OwnerKind::User);
        assert!(AccessController::should_memory_auto_inject(&child));
        assert!(!AccessController::should_memory_auto_extract(&child));
        let child_policy = AccessController::tool_policy(&child, Some(Path::new("/repo")));
        assert!(child_policy.can_search);
        assert!(!child_policy.can_save);
        assert!(!child_policy.can_forget);

        // 3. Channels root session -> NO memory auto-injection even before `context.bind`!
        let chan_root = access
            .record_prompt_build_lineage(
                &store,
                None,
                "c-group",
                Path::new("/repo"),
                Some(CHANNELS_EXTENSION_ID),
                None,
            )
            .await;
        assert!(!AccessController::should_memory_auto_inject(&chan_root));
        assert!(!AccessController::should_memory_auto_extract(&chan_root));
        // Unbound channels session denies all memory tools (fail-closed).
        assert!(!AccessController::tool_policy(&chan_root, None).can_search);

        // 4. Binding group chat grants group-only search, no writes.
        let bound_group = access
            .bind_channels_context(
                &store,
                CHANNELS_EXTENSION_ID,
                "c-group",
                SurfaceKind::Group,
                "group:telegram:999".into(),
            )
            .await
            .unwrap();
        let group_policy = AccessController::tool_policy(&bound_group, None);
        assert!(group_policy.can_search);
        assert!(!group_policy.can_save);
        assert!(!group_policy.can_forget);
        assert_eq!(
            group_policy.readable_scopes,
            vec![Scope::group("telegram", "999").unwrap()]
        );

        // 5. Binding owner DM grants owner search + save + forget (no project).
        let bound_owner_dm = access
            .bind_channels_context(
                &store,
                CHANNELS_EXTENSION_ID,
                "c-owner-dm",
                SurfaceKind::Direct,
                "owner".into(),
            )
            .await
            .unwrap();
        let dm_policy = AccessController::tool_policy(&bound_owner_dm, None);
        assert!(dm_policy.can_search && dm_policy.can_save && dm_policy.can_forget);
        assert_eq!(dm_policy.readable_scopes, vec![Scope::owner()]);

        // 6. Scope ACL rejects project access by channels and any access by random extensions.
        assert!(
            AccessController::check_service_read(CHANNELS_EXTENSION_ID, &Scope::project("repo"))
                .is_err()
        );
        assert!(
            AccessController::check_service_direct_write(CHANNELS_EXTENSION_ID, &Scope::owner())
                .is_err()
        );
        assert!(AccessController::check_service_read("other-ext", &Scope::owner()).is_err());

        store.shutdown().await;
    }
}
