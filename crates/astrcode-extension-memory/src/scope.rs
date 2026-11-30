//! User vs project memory scopes within the runtime-attributed extension data root.

use std::sync::Arc;

use crate::{
    index::MemorySource,
    store::{AppendResult, MemoryEntry, MemoryStore},
};

pub(crate) const USER_CATEGORY: &str = "user_pref";

fn push_unique_labeled(
    seen: &mut std::collections::HashSet<String>,
    out: &mut Vec<String>,
    prefix: &str,
    line: String,
) {
    let key = crate::index::normalize_content(&line);
    if key.is_empty() || !seen.insert(key) {
        return;
    }
    out.push(format!("[{prefix}] {line}"));
}

/// Project-scoped store plus the shared user memory store.
pub(crate) struct ScopedMemoryStores {
    pub user: Arc<MemoryStore>,
    pub project: Arc<MemoryStore>,
}

impl ScopedMemoryStores {
    pub(crate) fn store_for_category(&self, category: &str) -> &MemoryStore {
        if category == USER_CATEGORY {
            &self.user
        } else {
            &self.project
        }
    }

    pub(crate) fn append(&self, category: &str, content: &str) -> std::io::Result<AppendResult> {
        self.store_for_category(category).append(category, content)
    }

    pub(crate) fn upsert(
        &self,
        category: &str,
        content: &str,
        replaces: Option<&str>,
    ) -> std::io::Result<bool> {
        self.store_for_category(category)
            .upsert(category, content, replaces)
    }

    pub(crate) fn delete_by_content(&self, pattern: &str) -> std::io::Result<Vec<String>> {
        let mut removed = self.user.delete_by_content(pattern)?;
        removed.extend(self.project.delete_by_content(pattern)?);
        Ok(removed)
    }

    pub(crate) fn all_user_preference_lines(&self) -> std::io::Result<Vec<String>> {
        self.user.all_user_preference_lines()
    }

    pub(crate) fn list_entries(&self, limit: usize) -> std::io::Result<Vec<String>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for line in self.user.list_entries(limit)? {
            out.push(format!("[user] {line}"));
        }
        for line in self.project.list_entries(limit)? {
            out.push(format!("[project] {line}"));
        }
        out.truncate(limit);
        Ok(out)
    }

    pub(crate) fn search(&self, query: &str, limit: usize) -> std::io::Result<Vec<String>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();

        for line in self.user.search(query, limit)? {
            push_unique_labeled(&mut seen, &mut out, "user", line);
        }
        for line in self.project.search(query, limit)? {
            push_unique_labeled(&mut seen, &mut out, "project", line);
        }
        out.truncate(limit);
        Ok(out)
    }

    pub(crate) fn ingest_extracted_entries(
        &self,
        entries: &[MemoryEntry],
        source: MemorySource,
        session_id: Option<&str>,
    ) -> std::io::Result<usize> {
        let mut user_entries = Vec::new();
        let mut project_entries = Vec::new();
        for entry in entries {
            if entry.category == USER_CATEGORY {
                user_entries.push(entry.clone());
            } else {
                project_entries.push(entry.clone());
            }
        }
        let mut added = 0;
        if !user_entries.is_empty() {
            added += self
                .user
                .ingest_extracted_entries(&user_entries, source.clone(), None)?;
        }
        if !project_entries.is_empty() {
            added += self
                .project
                .ingest_extracted_entries(&project_entries, source, session_id)?;
        }
        Ok(added)
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use crate::store::MemoryStorePool;

    #[test]
    fn list_and_search_fill_limit_when_one_scope_is_empty() {
        let temp = TempDir::new().unwrap();
        let pool = MemoryStorePool::new();
        pool.set_root(temp.path().join("memory")).unwrap();
        let scoped = pool.get_scoped("/project-alpha").unwrap();

        for item in [
            "Alpha routing table",
            "Beta storage engine",
            "Gamma worker pool",
            "Delta retry policy",
        ] {
            scoped
                .project
                .append("decision", &format!("{item} uses shared telemetry"))
                .unwrap();
        }

        let listed = scoped.list_entries(4).unwrap();
        assert_eq!(listed.len(), 4);
        assert!(listed.iter().all(|entry| entry.starts_with("[project]")));

        let searched = scoped.search("telemetry", 4).unwrap();
        assert_eq!(searched.len(), 4);
        assert!(searched.iter().all(|entry| entry.starts_with("[project]")));
    }
}
