//! Tool result artifact 与 session blob 端口实现。

use astrcode_core::{
    blob::{SessionBlobRef, validate_blob_id},
    tool::ToolResultArtifactSlice,
    types::SessionId,
};

use super::FileSystemSessionRepository;
use crate::{
    SessionBlobStore, StorageError, ToolResultArtifactInput, ToolResultArtifactRef,
    ToolResultArtifactStore,
    session_blobs::{
        SESSION_BLOBS_DIR, copy_session_blobs_files, read_session_blob_file,
        write_session_blob_file,
    },
    tool_artifacts::{
        read_tool_result_file, validate_tool_result_artifact_id, write_tool_result_file,
    },
};

#[async_trait::async_trait]
impl ToolResultArtifactStore for FileSystemSessionRepository {
    async fn read_tool_result_artifact(
        &self,
        session_id: &SessionId,
        artifact_id: &str,
        byte_offset: usize,
        max_bytes: usize,
    ) -> Result<ToolResultArtifactSlice, StorageError> {
        let meta = self.get_or_open_meta(session_id).await?;
        validate_tool_result_artifact_id(artifact_id)
            .map_err(|message| StorageError::InvalidId(message.into()))?;
        let canonical_session_dir = meta.canonical_dir().to_path_buf();
        let session_id = session_id.clone();
        let artifact_id = artifact_id.to_owned();
        crate::durable_write::spawn_blocking_storage("tool result artifact reader", move || {
            let expected_dir = canonical_session_dir.join("tool-results");
            let canonical_path = match std::fs::canonicalize(expected_dir.join(&artifact_id)) {
                Ok(path) => path,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Err(StorageError::NotFound(session_id));
                },
                Err(error) => return Err(StorageError::Io(error)),
            };
            if canonical_path.parent() != Some(expected_dir.as_path()) {
                return Err(StorageError::InvalidId(
                    "tool result artifact resolves outside this session artifact directory".into(),
                ));
            }
            read_tool_result_file(&canonical_path, &artifact_id, byte_offset, max_bytes)
                .map_err(StorageError::Io)
        })
        .await
    }

    async fn write_tool_result_artifact(
        &self,
        session_id: &SessionId,
        artifact: ToolResultArtifactInput,
    ) -> Result<ToolResultArtifactRef, StorageError> {
        let meta = self.get_or_open_meta(session_id).await?;
        let dir = meta.dir.join("tool-results");
        crate::durable_write::spawn_blocking_storage("tool result artifact writer", move || {
            write_tool_result_file(&dir, &artifact).map_err(StorageError::Io)
        })
        .await
    }
}

#[async_trait::async_trait]
impl SessionBlobStore for FileSystemSessionRepository {
    async fn write_session_blob(
        &self,
        session_id: &SessionId,
        bytes: Vec<u8>,
    ) -> Result<SessionBlobRef, StorageError> {
        let meta = self.get_or_open_meta(session_id).await?;
        let dir = meta.dir.join(SESSION_BLOBS_DIR);
        crate::durable_write::spawn_blocking_storage("session blob writer", move || {
            write_session_blob_file(&dir, &bytes)
        })
        .await
    }

    async fn read_session_blob(
        &self,
        session_id: &SessionId,
        blob_id: &str,
    ) -> Result<Vec<u8>, StorageError> {
        validate_blob_id(blob_id).map_err(|message| StorageError::InvalidId(message.into()))?;
        let (session_dir, needs_canonicalize) = match self.get_or_open_meta(session_id).await {
            Ok(meta) => (meta.canonical_dir().to_path_buf(), false),
            Err(StorageError::NotFound(_)) => {
                let recycled_dir = self
                    .find_recycled_session_dir(session_id)
                    .await
                    .ok_or_else(|| StorageError::NotFound(session_id.clone()))?;
                (recycled_dir, true)
            },
            Err(error) => return Err(error),
        };
        let blob_id = blob_id.to_owned();
        crate::durable_write::spawn_blocking_storage("session blob reader", move || {
            let canonical_session_dir = if needs_canonicalize {
                std::fs::canonicalize(&session_dir)?
            } else {
                session_dir
            };
            read_session_blob_file(&canonical_session_dir, &blob_id)
        })
        .await
    }

    async fn copy_session_blobs(
        &self,
        source_session_id: &SessionId,
        target_session_id: &SessionId,
        blob_ids: &[String],
    ) -> Result<(), StorageError> {
        if blob_ids.is_empty() {
            return Ok(());
        }
        let (source_dir, source_needs_canonicalize) =
            match self.get_or_open_meta(source_session_id).await {
                Ok(meta) => (meta.canonical_dir().to_path_buf(), false),
                Err(StorageError::NotFound(_)) => {
                    let recycled_dir = self
                        .find_recycled_session_dir(source_session_id)
                        .await
                        .ok_or_else(|| StorageError::NotFound(source_session_id.clone()))?;
                    (recycled_dir, true)
                },
                Err(error) => return Err(error),
            };
        let target_meta = self.get_or_open_meta(target_session_id).await?;
        let canonical_target_dir = target_meta.canonical_dir().to_path_buf();
        let blob_ids = blob_ids.to_vec();
        crate::durable_write::spawn_blocking_storage("session blob copier", move || {
            let canonical_source_dir = if source_needs_canonicalize {
                std::fs::canonicalize(&source_dir)?
            } else {
                source_dir
            };
            copy_session_blobs_files(&canonical_source_dir, &canonical_target_dir, &blob_ids)
        })
        .await
    }
}
