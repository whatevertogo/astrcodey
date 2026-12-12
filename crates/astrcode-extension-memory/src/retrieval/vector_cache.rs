//! Lazy per-DB in-memory int8 vector cache for millisecond-scale brute-force cosine search (§6.2).

use std::collections::HashMap;

use parking_lot::RwLock;

use crate::{
    embedding::{cosine_i8, l2_norm},
    model::{Scope, ScopeKind},
};

#[derive(Debug, Clone)]
pub(crate) struct CachedVector {
    pub record_id: String,
    pub scope: Scope,
    pub is_active: bool,
    pub scale: f32,
    pub bytes: Vec<u8>,
}

#[derive(Default)]
struct CacheInner {
    loaded_model_id: Option<String>,
    /// Keyed by `record_id` for O(1) incremental updates on writer commit.
    entries: HashMap<String, CachedVector>,
}

/// Thread-safe per-database vector cache synchronized by the database's single writer.
#[derive(Default)]
pub(crate) struct VectorCache {
    inner: RwLock<CacheInner>,
}

impl VectorCache {
    pub(crate) fn is_loaded_for(&self, model_id: &str) -> bool {
        self.inner.read().loaded_model_id.as_deref() == Some(model_id)
    }

    pub(crate) fn replace_all(&self, model_id: String, entries: Vec<CachedVector>) {
        let mut guard = self.inner.write();
        guard.loaded_model_id = Some(model_id);
        guard.entries.clear();
        guard.entries.reserve(entries.len());
        for entry in entries {
            guard.entries.insert(entry.record_id.clone(), entry);
        }
    }

    pub(crate) fn upsert(&self, model_id: &str, entry: CachedVector) {
        let mut guard = self.inner.write();
        if guard.loaded_model_id.as_deref() != Some(model_id) {
            return;
        }
        guard.entries.insert(entry.record_id.clone(), entry);
    }

    pub(crate) fn set_active(&self, record_id: &str, is_active: bool) {
        let mut guard = self.inner.write();
        if let Some(entry) = guard.entries.get_mut(record_id) {
            entry.is_active = is_active;
        }
    }

    pub(crate) fn remove(&self, record_id: &str) {
        self.inner.write().entries.remove(record_id);
    }

    pub(crate) fn clear(&self) {
        let mut guard = self.inner.write();
        guard.loaded_model_id = None;
        guard.entries.clear();
    }

    /// Brute-force top-K cosine similarity filtered by allowed scopes and `active` flag.
    pub(crate) fn top_k(
        &self,
        model_id: &str,
        query: &[f32],
        allowed_scopes: &[Scope],
        include_inactive: bool,
        k: usize,
    ) -> Vec<(String, f32)> {
        if query.is_empty() || k == 0 || allowed_scopes.is_empty() {
            return Vec::new();
        }
        let q_norm = l2_norm(query);
        if q_norm <= f32::EPSILON {
            return Vec::new();
        }
        let guard = self.inner.read();
        if guard.loaded_model_id.as_deref() != Some(model_id) {
            return Vec::new();
        }

        let mut scored: Vec<(&str, f32)> = Vec::new();
        for entry in guard.entries.values() {
            if !include_inactive && !entry.is_active {
                continue;
            }
            if !scope_matches(&entry.scope, allowed_scopes) {
                continue;
            }
            let sim = cosine_i8(query, q_norm, &entry.bytes, entry.scale);
            if sim.is_finite() {
                scored.push((entry.record_id.as_str(), sim));
            }
        }
        if scored.len() > k {
            scored.select_nth_unstable_by(k - 1, |a, b| b.1.total_cmp(&a.1));
            scored.truncate(k);
        }
        scored.sort_by(|a, b| b.1.total_cmp(&a.1));
        scored
            .into_iter()
            .map(|(id, sim)| (id.to_owned(), sim))
            .collect()
    }
}

fn scope_matches(scope: &Scope, allowed: &[Scope]) -> bool {
    allowed.iter().any(|candidate| {
        candidate.kind == scope.kind
            && (candidate.kind == ScopeKind::Owner || candidate.id == scope.id)
    })
}
