//! Content-addressed session blob file helpers (`<session>/blobs/sha256-<hex>`).

use std::{
    fs::{self, File},
    io::{ErrorKind, Read, Write},
    path::Path,
};

use astrcode_core::blob::{
    BLOB_ID_PREFIX, MAX_SESSION_BLOB_BYTES, SessionBlobRef, validate_blob_id,
};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

use crate::{
    StorageError,
    durable_write::{replace_durable_file, sync_directory},
};

pub(crate) const SESSION_BLOBS_DIR: &str = "blobs";

/// Compute the deterministic content-addressed blob ID (`sha256-<lower hex>`) for `bytes`.
pub(crate) fn blob_id_for_bytes(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    format!(
        "{BLOB_ID_PREFIX}{}",
        astrcode_core::types::encode_lower_hex(&digest)
    )
}

/// Durably write raw `bytes` into `dir/<blob_id>` with content-addressed deduplication.
pub(crate) fn write_session_blob_file(
    dir: &Path,
    bytes: &[u8],
) -> Result<SessionBlobRef, StorageError> {
    if bytes.len() > MAX_SESSION_BLOB_BYTES {
        return Err(StorageError::InvalidEvent(format!(
            "session blob size {} exceeds maximum of {MAX_SESSION_BLOB_BYTES} bytes",
            bytes.len()
        )));
    }
    let blob_id = blob_id_for_bytes(bytes);
    let byte_len = u64::try_from(bytes.len())
        .map_err(|_| StorageError::InvalidEvent("session blob size exceeds u64 range".into()))?;
    let path = dir.join(&blob_id);

    // Fast path: if the content-addressed file already exists, verify integrity instead of
    // writing and discarding a duplicate temporary file; repair atomically if truncated/corrupt.
    match fs::metadata(&path) {
        Ok(meta) => {
            if meta.len() == byte_len && existing_blob_digest_matches(&path, &blob_id) {
                return Ok(SessionBlobRef { blob_id, byte_len });
            }
            replace_durable_file(&path, bytes)?;
            sync_blob_directories(dir)?;
            return Ok(SessionBlobRef { blob_id, byte_len });
        },
        Err(error) if error.kind() == ErrorKind::NotFound => {},
        Err(error) => return Err(StorageError::Io(error)),
    }

    fs::create_dir_all(dir)?;
    let mut temporary = NamedTempFile::new_in(dir)?;
    temporary.write_all(bytes)?;
    temporary.as_file().sync_all()?;

    match temporary.persist_noclobber(&path) {
        Ok(_file) => {
            sync_blob_directories(dir)?;
        },
        Err(error) if error.error.kind() == ErrorKind::AlreadyExists => {
            drop(error.file);
            // Concurrent writer raced us: verify integrity, repair if corrupt, and sync dir.
            if !existing_blob_matches(&path, &blob_id, byte_len) {
                replace_durable_file(&path, bytes)?;
            }
            sync_blob_directories(dir)?;
        },
        Err(error) => return Err(StorageError::Io(error.error)),
    }

    Ok(SessionBlobRef { blob_id, byte_len })
}

fn existing_blob_matches(path: &Path, expected_blob_id: &str, expected_byte_len: u64) -> bool {
    fs::metadata(path)
        .ok()
        .is_some_and(|meta| meta.len() == expected_byte_len)
        && existing_blob_digest_matches(path, expected_blob_id)
}

fn existing_blob_digest_matches(path: &Path, expected_blob_id: &str) -> bool {
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(read) => hasher.update(&buf[..read]),
            Err(_) => return false,
        }
    }
    let actual_id = format!(
        "{BLOB_ID_PREFIX}{}",
        astrcode_core::types::encode_lower_hex(&hasher.finalize())
    );
    actual_id == expected_blob_id
}

/// Read and verify one content-addressed blob from `<canonical_session_dir>/blobs/<blob_id>`.
pub(crate) fn read_session_blob_file(
    canonical_session_dir: &Path,
    blob_id: &str,
) -> Result<Vec<u8>, StorageError> {
    validate_blob_id(blob_id).map_err(|message| StorageError::InvalidId(message.into()))?;
    let blobs_dir = match fs::canonicalize(canonical_session_dir.join(SESSION_BLOBS_DIR)) {
        Ok(dir) => dir,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Err(StorageError::Io(std::io::Error::new(
                ErrorKind::NotFound,
                format!("session blob `{blob_id}` not found"),
            )));
        },
        Err(error) => return Err(StorageError::Io(error)),
    };
    let path = blobs_dir.join(blob_id);
    let canonical_path = match fs::canonicalize(&path) {
        Ok(path) => path,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Err(StorageError::Io(std::io::Error::new(
                ErrorKind::NotFound,
                format!("session blob `{blob_id}` not found"),
            )));
        },
        Err(error) => return Err(StorageError::Io(error)),
    };
    if !blobs_dir.starts_with(canonical_session_dir) || !canonical_path.starts_with(&blobs_dir) {
        return Err(StorageError::InvalidId(
            "session blob resolves outside this session blobs directory".into(),
        ));
    }

    let file = File::open(&canonical_path)?;
    let capacity = file
        .metadata()
        .ok()
        .and_then(|meta| usize::try_from(meta.len()).ok())
        .map(|len| len.min(MAX_SESSION_BLOB_BYTES))
        .unwrap_or(0);
    let mut bytes = Vec::with_capacity(capacity);
    file.take((MAX_SESSION_BLOB_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_SESSION_BLOB_BYTES {
        return Err(StorageError::CorruptLog(format!(
            "session blob `{blob_id}` exceeds maximum size of {MAX_SESSION_BLOB_BYTES} bytes"
        )));
    }
    let actual_id = blob_id_for_bytes(&bytes);
    if actual_id != blob_id {
        return Err(StorageError::CorruptLog(format!(
            "session blob `{blob_id}` digest mismatch (actual `{actual_id}`)"
        )));
    }
    Ok(bytes)
}

fn sync_blob_directories(dir: &Path) -> std::io::Result<()> {
    sync_directory(Some(dir))?;
    sync_directory(dir.parent())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blob_write_deduplicates_repairs_corrupt_and_verifies_digest_on_read() {
        let session_dir = tempfile::tempdir().unwrap();
        let canonical = fs::canonicalize(session_dir.path()).unwrap();
        let blobs_dir = canonical.join(SESSION_BLOBS_DIR);

        let payload = b"hello png binary bytes \x89PNG\r\n";
        let first = write_session_blob_file(&blobs_dir, payload).unwrap();
        let second = write_session_blob_file(&blobs_dir, payload).unwrap();
        assert_eq!(first, second);
        assert_eq!(first.byte_len, payload.len() as u64);

        let read_back = read_session_blob_file(&canonical, &first.blob_id).unwrap();
        assert_eq!(read_back, payload);

        // Corrupt on disk: read fails with CorruptLog, rewrite repairs atomically.
        fs::write(blobs_dir.join(&first.blob_id), b"corrupted").unwrap();
        assert!(matches!(
            read_session_blob_file(&canonical, &first.blob_id),
            Err(StorageError::CorruptLog(_))
        ));
        let repaired = write_session_blob_file(&blobs_dir, payload).unwrap();
        assert_eq!(repaired, first);
        assert_eq!(
            read_session_blob_file(&canonical, &first.blob_id).unwrap(),
            payload
        );
    }
}
