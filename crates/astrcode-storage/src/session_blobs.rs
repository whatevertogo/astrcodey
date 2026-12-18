//! Content-addressed session blob file helpers (`<session>/blobs/sha256-<hex>`).

use std::{
    fs::{self, File},
    io::{ErrorKind, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use astrcode_core::{
    blob::{BLOB_ID_PREFIX, MAX_SESSION_BLOB_BYTES, SessionBlobRef, validate_blob_id},
    hostpaths::{sync_directory, write_file_atomic_bytes},
};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

use crate::StorageError;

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

    // Fast path: if the content-addressed file already exists, compare directly against `bytes`
    // (stricter than re-hashing and avoids a second SHA-256 pass); repair atomically if corrupt.
    match fs::metadata(&path) {
        Ok(meta) => {
            if meta.len() == byte_len && existing_blob_bytes_equal(&path, bytes) {
                return Ok(SessionBlobRef { blob_id, byte_len });
            }
            write_file_atomic_bytes(&path, bytes)?;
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
            if !existing_blob_matches(&path, bytes, byte_len) {
                write_file_atomic_bytes(&path, bytes)?;
            }
            sync_blob_directories(dir)?;
        },
        Err(error) => return Err(StorageError::Io(error.error)),
    }

    Ok(SessionBlobRef { blob_id, byte_len })
}

fn existing_blob_matches(path: &Path, expected_bytes: &[u8], expected_byte_len: u64) -> bool {
    fs::metadata(path)
        .ok()
        .is_some_and(|meta| meta.len() == expected_byte_len)
        && existing_blob_bytes_equal(path, expected_bytes)
}

fn existing_blob_bytes_equal(path: &Path, expected: &[u8]) -> bool {
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut buf = [0u8; 64 * 1024];
    let mut offset = 0usize;
    loop {
        match file.read(&mut buf) {
            Ok(0) => return offset == expected.len(),
            Ok(read) => {
                let end = offset.saturating_add(read);
                if end > expected.len() || buf[..read] != expected[offset..end] {
                    return false;
                }
                offset = end;
            },
            Err(_) => return false,
        }
    }
}

fn verify_blob_file_digest(
    file: &mut File,
    expected_blob_id: &str,
    buf: &mut [u8],
) -> Result<(), StorageError> {
    let mut hasher = Sha256::new();
    let mut total = 0usize;
    loop {
        let read = file.read(buf)?;
        if read == 0 {
            break;
        }
        total = total.saturating_add(read);
        if total > MAX_SESSION_BLOB_BYTES {
            return Err(StorageError::CorruptLog(format!(
                "session blob `{expected_blob_id}` exceeds maximum size of \
                 {MAX_SESSION_BLOB_BYTES} bytes"
            )));
        }
        hasher.update(&buf[..read]);
    }
    let actual_id = format!(
        "{BLOB_ID_PREFIX}{}",
        astrcode_core::types::encode_lower_hex(&hasher.finalize())
    );
    if actual_id != expected_blob_id {
        return Err(StorageError::CorruptLog(format!(
            "session blob `{expected_blob_id}` digest mismatch (actual `{actual_id}`)"
        )));
    }
    Ok(())
}

fn resolve_verified_blob_path(
    canonical_session_dir: &Path,
    blob_id: &str,
) -> Result<PathBuf, StorageError> {
    validate_blob_id(blob_id).map_err(|message| StorageError::InvalidId(message.into()))?;
    let expected_blobs_dir = canonical_session_dir.join(SESSION_BLOBS_DIR);
    let canonical_path = canonicalize_blob_path(&expected_blobs_dir.join(blob_id), blob_id)?;
    if canonical_path.parent() != Some(expected_blobs_dir.as_path()) {
        return Err(StorageError::InvalidId(
            "session blob resolves outside this session blobs directory".into(),
        ));
    }
    Ok(canonical_path)
}

fn canonicalize_blob_path(path: &Path, blob_id: &str) -> Result<PathBuf, StorageError> {
    match fs::canonicalize(path) {
        Ok(canonical) => Ok(canonical),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            Err(StorageError::Io(std::io::Error::new(
                ErrorKind::NotFound,
                format!("session blob `{blob_id}` not found"),
            )))
        },
        Err(error) => Err(StorageError::Io(error)),
    }
}

/// Read and verify one content-addressed blob from `<canonical_session_dir>/blobs/<blob_id>`.
pub(crate) fn read_session_blob_file(
    canonical_session_dir: &Path,
    blob_id: &str,
) -> Result<Vec<u8>, StorageError> {
    let canonical_path = resolve_verified_blob_path(canonical_session_dir, blob_id)?;
    let file = File::open(&canonical_path)?;
    let capacity = file
        .metadata()
        .ok()
        .and_then(|meta| usize::try_from(meta.len()).ok())
        .map(|len| len.min(MAX_SESSION_BLOB_BYTES))
        .unwrap_or(0);
    // Reserve +1 byte so `read_to_end`'s trailing EOF probe never doubles a full-size buffer.
    let mut bytes = Vec::with_capacity(capacity.saturating_add(1));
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

fn copy_blob_streaming_atomic(
    src_file: &mut File,
    dst_dir: &Path,
    dst_path: &Path,
    buf: &mut [u8],
) -> Result<(), StorageError> {
    src_file.seek(SeekFrom::Start(0))?;
    let mut temporary = NamedTempFile::new_in(dst_dir)?;
    loop {
        let read = src_file.read(buf)?;
        if read == 0 {
            break;
        }
        temporary.write_all(&buf[..read])?;
    }
    temporary.as_file().sync_all()?;
    temporary
        .persist(dst_path)
        .map_err(|error| StorageError::Io(error.error))?;
    Ok(())
}

/// Copy content-addressed blobs between two sessions in a single blocking pass:
/// verifies each source blob's SHA-256 once via streaming I/O, links immutable inodes via
/// `hard_link` (falling back to atomic streaming copy across filesystems), and fsyncs target
/// directories once for the whole batch.
pub(crate) fn copy_session_blobs_files(
    canonical_source_dir: &Path,
    canonical_target_dir: &Path,
    blob_ids: &[String],
) -> Result<(), StorageError> {
    if blob_ids.is_empty() {
        return Ok(());
    }
    let dst_blobs_dir = canonical_target_dir.join(SESSION_BLOBS_DIR);
    fs::create_dir_all(&dst_blobs_dir)?;

    let mut scratch = vec![0u8; 64 * 1024];
    let mut mutated_dir = false;
    for blob_id in blob_ids {
        let canonical_src = resolve_verified_blob_path(canonical_source_dir, blob_id)?;
        let mut src_file = File::open(&canonical_src)?;
        verify_blob_file_digest(&mut src_file, blob_id, &mut scratch)?;

        let dst_path = dst_blobs_dir.join(blob_id);
        match fs::hard_link(&canonical_src, &dst_path) {
            Ok(()) => {
                mutated_dir = true;
            },
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                let dst_valid = File::open(&dst_path).ok().is_some_and(|mut existing| {
                    verify_blob_file_digest(&mut existing, blob_id, &mut scratch).is_ok()
                });
                if !dst_valid {
                    copy_blob_streaming_atomic(
                        &mut src_file,
                        &dst_blobs_dir,
                        &dst_path,
                        &mut scratch,
                    )?;
                    mutated_dir = true;
                }
            },
            Err(_) => {
                copy_blob_streaming_atomic(&mut src_file, &dst_blobs_dir, &dst_path, &mut scratch)?;
                mutated_dir = true;
            },
        }
    }
    if mutated_dir {
        sync_blob_directories(&dst_blobs_dir)?;
    }
    Ok(())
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

    #[test]
    fn copy_session_blobs_verifies_survives_source_delete_and_repairs_corrupt_target() {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        let src_canon = fs::canonicalize(src_dir.path()).unwrap();
        let dst_canon = fs::canonicalize(dst_dir.path()).unwrap();

        let payload_a = vec![0xAB; 128 * 1024];
        let payload_b = vec![0xCD; 64 * 1024];
        let ref_a =
            write_session_blob_file(&src_canon.join(SESSION_BLOBS_DIR), &payload_a).unwrap();
        let ref_b =
            write_session_blob_file(&src_canon.join(SESSION_BLOBS_DIR), &payload_b).unwrap();

        // Pre-seed a corrupt file at target for ref_b to verify repair.
        fs::create_dir_all(dst_canon.join(SESSION_BLOBS_DIR)).unwrap();
        fs::write(
            dst_canon.join(SESSION_BLOBS_DIR).join(&ref_b.blob_id),
            b"bad",
        )
        .unwrap();

        copy_session_blobs_files(
            &src_canon,
            &dst_canon,
            &[ref_a.blob_id.clone(), ref_b.blob_id.clone()],
        )
        .unwrap();

        // Deleting source files must leave hard-linked target blobs intact.
        fs::remove_dir_all(src_canon.join(SESSION_BLOBS_DIR)).unwrap();
        assert_eq!(
            read_session_blob_file(&dst_canon, &ref_a.blob_id).unwrap(),
            payload_a
        );
        assert_eq!(
            read_session_blob_file(&dst_canon, &ref_b.blob_id).unwrap(),
            payload_b
        );

        // Corrupt source blob must be rejected before linking.
        let bad_dir = tempfile::tempdir().unwrap();
        let bad_canon = fs::canonicalize(bad_dir.path()).unwrap();
        fs::create_dir_all(bad_canon.join(SESSION_BLOBS_DIR)).unwrap();
        fs::write(
            bad_canon.join(SESSION_BLOBS_DIR).join(&ref_a.blob_id),
            b"corrupt-source",
        )
        .unwrap();
        assert!(matches!(
            copy_session_blobs_files(&bad_canon, &dst_canon, std::slice::from_ref(&ref_a.blob_id)),
            Err(StorageError::CorruptLog(_))
        ));
    }
}
