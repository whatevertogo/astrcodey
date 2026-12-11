//! Repository 门面实现:[`SessionStore`](consumer 状态、checkpoint、生命周期、compact 快照)。

use std::{
    ffi::OsStr,
    io::Write as _,
    path::{Path, PathBuf},
    sync::Arc,
};

use astrcode_core::{hostpaths::sync_directory, time::format_rfc3339, types::SessionId};
use jiff::Timestamp;
use serde::Serialize;
use uuid::Uuid;

use super::{
    FileSystemSessionRepository,
    consumer_state::{event_consumer_state_path, read_event_consumer_state},
    dir_scan::is_subagent_dir,
    validate_storage_session_id,
};
use crate::{
    CompactSnapshotInput, EventConsumerCheckpointOutcome, EventConsumerCheckpointReset,
    EventConsumerFailureOutcome, EventConsumerState, SessionEventJournal, SessionStore,
    StorageError,
    durable_write::spawn_blocking_storage,
    event_consumer::validate_quarantine_after,
    event_log::MAX_DECOMPRESSED_RECYCLED_LOG_BYTES,
    zstd_file::{
        compress_file_to_zstd_and_remove, decompress_zstd_file_to_plain_and_remove,
        with_zstd_extension, write_zstd_atomic,
    },
};

#[derive(Serialize)]
struct CompactSnapshotMetadataLine<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    session_id: &'a SessionId,
    trigger: &'a str,
    created_at: &'a str,
    model_id: &'a str,
    working_dir: &'a str,
    system_prompt: Option<&'a str>,
    message_count: usize,
}

#[derive(Serialize)]
struct CompactSnapshotMessageLine<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    index: usize,
    message: &'a astrcode_core::llm::LlmMessage,
}

impl FileSystemSessionRepository {
    /// 从内存缓存摘除位于 `dir` 子树下的所有会话元数据(含子 agent 会话),
    /// 并在锁外关闭其事件日志句柄。
    async fn evict_cached_sessions_under(&self, dir: &Path) {
        let evicted = {
            let mut sessions = self.sessions.write();
            let mut evicted = Vec::new();
            sessions.retain(|_, meta| {
                if meta.dir.starts_with(dir) {
                    evicted.push(Arc::clone(meta));
                    false
                } else {
                    true
                }
            });
            evicted
        };
        self.cold_summaries
            .write()
            .retain(|_, (session_dir, _, _)| !session_dir.starts_with(dir));
        for meta in evicted {
            meta.close_for_removal().await;
        }
    }

    async fn remove_session_dir_and_index(&self, dir: PathBuf) -> Result<(), StorageError> {
        tokio::fs::remove_dir_all(&dir).await?;
        let index = Arc::clone(&self.index);
        let _ = spawn_blocking_storage("session index remove", move || {
            index.remove_under_dir(&dir);
            Ok(())
        })
        .await;
        Ok(())
    }
}

#[async_trait::async_trait]
impl SessionStore for FileSystemSessionRepository {
    async fn event_consumer_state(
        &self,
        session_id: &SessionId,
        consumer_id: &str,
    ) -> Result<EventConsumerState, StorageError> {
        let meta = self.get_or_open_meta(session_id).await?;
        let path = event_consumer_state_path(&meta.dir, consumer_id)?;
        read_event_consumer_state(path).await
    }

    async fn checkpoint_event_consumer(
        &self,
        session_id: &SessionId,
        consumer_id: &str,
        expected_revision: u64,
        seq: u64,
    ) -> Result<EventConsumerCheckpointOutcome, StorageError> {
        let meta = self.get_or_open_meta(session_id).await?;
        meta.edit_consumer_state(
            session_id,
            consumer_id,
            Some(("checkpoint", seq)),
            move |state, _| state.checkpoint(expected_revision, seq),
        )
        .await
    }

    async fn record_event_consumer_failure(
        &self,
        session_id: &SessionId,
        consumer_id: &str,
        expected_revision: u64,
        seq: u64,
        error: &str,
        quarantine_after: u32,
    ) -> Result<EventConsumerFailureOutcome, StorageError> {
        validate_quarantine_after(quarantine_after)?;
        let meta = self.get_or_open_meta(session_id).await?;
        let error = error.to_owned();
        meta.edit_consumer_state(
            session_id,
            consumer_id,
            Some(("failure seq", seq)),
            move |state, _| state.record_failure(expected_revision, seq, &error, quarantine_after),
        )
        .await
    }

    async fn set_event_consumer_paused(
        &self,
        session_id: &SessionId,
        consumer_id: &str,
        paused: bool,
    ) -> Result<EventConsumerState, StorageError> {
        let meta = self.get_or_open_meta(session_id).await?;
        meta.edit_consumer_state(session_id, consumer_id, None, move |state, _| {
            Ok(state.set_paused(paused))
        })
        .await
    }

    async fn reset_event_consumer_checkpoint(
        &self,
        session_id: &SessionId,
        consumer_id: &str,
        reset: EventConsumerCheckpointReset,
    ) -> Result<EventConsumerState, StorageError> {
        let meta = self.get_or_open_meta(session_id).await?;
        meta.edit_consumer_state(session_id, consumer_id, None, move |state, event_count| {
            state.reset_checkpoint(reset, event_count)
        })
        .await
    }

    async fn open_session(&self, session_id: &SessionId) -> Result<(), StorageError> {
        self.ensure_no_uncertain_durability(session_id).await
    }

    async fn delete_session(&self, session_id: &SessionId) -> Result<(), StorageError> {
        validate_storage_session_id(session_id)?;
        let lane = self.session_lifecycle_lane(session_id);
        let _permit = lane.lock().await;

        if let Some(dir) = self.find_session_dir(session_id).await {
            self.evict_cached_sessions_under(&dir).await;
            self.remove_session_dir_and_index(dir).await?;
        } else {
            let removed = self.sessions.write().remove(session_id);
            self.cold_summaries.write().remove(session_id);
            if let Some(meta) = removed {
                meta.close_for_removal().await;
            }
            let index = Arc::clone(&self.index);
            let session_id = session_id.clone();
            let _ = spawn_blocking_storage("session index remove", move || {
                index.remove_sessions(std::slice::from_ref(&session_id));
                Ok(())
            })
            .await;
        }
        self.catalog_sync
            .write()
            .invalidate_if_diagnostics_present();
        Ok(())
    }

    async fn recycle_session(&self, session_id: &SessionId) -> Result<(), StorageError> {
        validate_storage_session_id(session_id)?;
        let lane = self.session_lifecycle_lane(session_id);
        let _permit = lane.lock().await;

        let dir = self
            .find_session_dir(session_id)
            .await
            .ok_or_else(|| StorageError::NotFound(session_id.clone()))?;

        self.evict_cached_sessions_under(&dir).await;

        // 结构：subagents/{extension}/{child_id}/
        // 回收到：subagents/.recycled/{extension}/{child_id}/
        // 这样 restore 时能直接 rename 回原位。
        let extension_dir = dir.parent(); // subagents/{extension}/
        let subagents_dir = extension_dir.and_then(|p| p.parent()); // subagents/

        if let (Some(extension_dir), Some(subagents_dir)) = (extension_dir, subagents_dir)
            && is_subagent_dir(&dir, &self.projects_base)
            && subagents_dir.file_name() == Some(OsStr::new("subagents"))
            && extension_dir
                .file_name()
                .is_some_and(|name| name != OsStr::new(".recycled"))
        {
            let extension_name = extension_dir
                .file_name()
                .ok_or_else(|| StorageError::InvalidId("unexpected session dir path".into()))?;
            let recycled = subagents_dir.join(".recycled").join(extension_name);
            tokio::fs::create_dir_all(&recycled).await?;
            let dir_name = dir
                .file_name()
                .ok_or_else(|| StorageError::InvalidId("unexpected session dir path".into()))?;
            let dest = recycled.join(dir_name);
            tokio::fs::rename(&dir, &dest).await?;
            // 回收后的冷会话日志改为 zstd 压缩存储（活跃会话日志保持明文与 SparseOffsetIndex）。
            let recycled_log = Self::event_log_path(&dest, session_id);
            let recycled_log_zst = with_zstd_extension(&recycled_log);
            spawn_blocking_storage("compress recycled event log", move || {
                if recycled_log.is_file() {
                    compress_file_to_zstd_and_remove(&recycled_log, &recycled_log_zst)?;
                }
                Ok(())
            })
            .await?;
            let index = Arc::clone(&self.index);
            let updated = spawn_blocking_storage("session index recycle", move || {
                Ok(index.move_subtree(&dir, &dest, true))
            })
            .await
            .unwrap_or(0);
            if updated == 0 {
                self.catalog_sync.write().invalidate_all();
            }
            return Ok(());
        }

        // 非子 session 或非标准目录结构，回退到删除
        self.remove_session_dir_and_index(dir).await?;
        self.catalog_sync
            .write()
            .invalidate_if_diagnostics_present();
        Ok(())
    }

    async fn restore_session(&self, session_id: &SessionId) -> Result<(), StorageError> {
        validate_storage_session_id(session_id)?;
        let lane = self.session_lifecycle_lane(session_id);
        let _permit = lane.lock().await;

        // 在所有 .recycled/{extension}/{session_id} 目录中搜索
        let recycled_path = self
            .find_recycled_session_dir(session_id)
            .await
            .ok_or_else(|| StorageError::NotFound(session_id.clone()))?;

        // 结构：subagents/.recycled/{extension}/{session_id}
        // 还原到：subagents/{extension}/{session_id}
        if recycled_path.file_name() != Some(OsStr::new(session_id.as_str())) {
            return Err(StorageError::InvalidId("unexpected recycled path".into()));
        }
        let extension_dir = recycled_path
            .parent() // .recycled/{extension}/
            .ok_or_else(|| StorageError::InvalidId("unexpected recycled path".into()))?;
        let extension_name = extension_dir
            .file_name()
            .filter(|name| *name != OsStr::new(".recycled"))
            .ok_or_else(|| StorageError::InvalidId("unexpected recycled path".into()))?;
        let recycled_root = extension_dir
            .parent() // .recycled/
            .filter(|dir| dir.file_name() == Some(OsStr::new(".recycled")))
            .ok_or_else(|| StorageError::InvalidId("unexpected recycled path".into()))?;
        let subagents_dir = recycled_root
            .parent() // subagents/
            .filter(|dir| {
                dir.file_name() == Some(OsStr::new("subagents")) && dir.parent().is_some()
            })
            .ok_or_else(|| StorageError::InvalidId("unexpected recycled path".into()))?;

        let dest_parent = subagents_dir.join(extension_name);
        tokio::fs::create_dir_all(&dest_parent).await?;
        let dest = dest_parent.join(session_id.as_str());

        // 恢复前将 `.jsonl.zst` 解压回明文 `.jsonl`，确保活跃会话继续走明文 EventLog 路径。
        let recycled_log = Self::event_log_path(&recycled_path, session_id);
        let recycled_log_zst = with_zstd_extension(&recycled_log);
        spawn_blocking_storage("decompress restored event log", move || {
            if !recycled_log.is_file() && recycled_log_zst.is_file() {
                decompress_zstd_file_to_plain_and_remove(
                    &recycled_log_zst,
                    &recycled_log,
                    MAX_DECOMPRESSED_RECYCLED_LOG_BYTES,
                )?;
            }
            Ok(())
        })
        .await?;

        tokio::fs::rename(&recycled_path, &dest).await?;
        let index = Arc::clone(&self.index);
        let updated = spawn_blocking_storage("session index restore", move || {
            Ok(index.move_subtree(&recycled_path, &dest, false))
        })
        .await
        .unwrap_or(0);
        if updated == 0 {
            self.catalog_sync.write().invalidate_all();
        }

        Ok(())
    }

    async fn write_compact_snapshot(
        &self,
        session_id: &SessionId,
        snapshot: CompactSnapshotInput,
    ) -> Result<Option<String>, StorageError> {
        let meta = self.get_or_open_meta(session_id).await?;
        meta.ensure_no_uncertain_durability(session_id)?;

        let dir = meta.dir.join("compact-snapshots");
        let session_id = session_id.clone();
        spawn_blocking_storage("compact snapshot writer", move || {
            std::fs::create_dir_all(&dir)?;

            let created_at = Timestamp::now();
            let path = dir.join(format!(
                "compact-{}-{}.jsonl.zst",
                created_at.as_millisecond(),
                Uuid::new_v4()
            ));
            let created_at_rfc3339 = format_rfc3339(created_at);

            write_zstd_atomic(&path, |encoder| {
                let mut writer = std::io::BufWriter::with_capacity(64 * 1024, encoder);
                let metadata = CompactSnapshotMetadataLine {
                    kind: "metadata",
                    session_id: &session_id,
                    trigger: &snapshot.trigger,
                    created_at: &created_at_rfc3339,
                    model_id: &snapshot.model_id,
                    working_dir: &snapshot.working_dir,
                    system_prompt: snapshot.system_prompt.as_deref(),
                    message_count: snapshot.provider_messages.len(),
                };
                serde_json::to_writer(&mut writer, &metadata)?;
                writer.write_all(b"\n")?;
                for (index, message) in snapshot.provider_messages.iter().enumerate() {
                    let line = CompactSnapshotMessageLine {
                        kind: "message",
                        index,
                        message,
                    };
                    serde_json::to_writer(&mut writer, &line)?;
                    writer.write_all(b"\n")?;
                }
                writer.flush()
            })?;
            sync_directory(dir.parent())?;

            Ok(Some(path.to_string_lossy().to_string()))
        })
        .await
    }
}
