//! Atomic file replacement and directory fsync primitives shared across workspace crates.

use std::{
    fs::{File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

/// Atomically replace `path` with `content` (`write -> flush -> sync_all -> rename -> dir sync`),
/// optionally applying a Unix permission mode (`0o600`, etc.) to the temporary file before commit.
pub fn write_file_atomic_bytes_with_mode(
    path: &Path,
    content: &[u8],
    unix_mode: Option<u32>,
) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent_created = !parent.exists();
    std::fs::create_dir_all(parent)?;
    if parent_created {
        sync_directory(parent.parent())?;
    }
    let (mut temporary, temporary_path) = create_atomic_write_file(parent, unix_mode)?;
    let write_result = temporary
        .write_all(content)
        .and_then(|()| temporary.flush())
        .and_then(|()| temporary.sync_all());
    drop(temporary);
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&temporary_path);
        return Err(error);
    }
    if let Err(error) = replace_file(&temporary_path, path) {
        let _ = std::fs::remove_file(temporary_path);
        return Err(error);
    }
    sync_directory(Some(parent))
}

#[cfg(unix)]
pub fn sync_directory(directory: Option<&Path>) -> io::Result<()> {
    if let Some(directory) = directory {
        let directory = if directory.as_os_str().is_empty() {
            Path::new(".")
        } else {
            directory
        };
        File::open(directory)?.sync_all()?;
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn sync_directory(_directory: Option<&Path>) -> io::Result<()> {
    Ok(())
}

#[cfg(not(windows))]
fn replace_file(source: &Path, destination: &Path) -> io::Result<()> {
    std::fs::rename(source, destination)
}

#[cfg(windows)]
fn replace_file(source: &Path, destination: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt as _;

    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };

    // Windows MoveFileExW can report transient ERROR_ACCESS_DENIED (5) or
    // ERROR_SHARING_VIOLATION (32) under concurrent replacements on the same target path.
    const MAX_ATTEMPTS: usize = 20;
    const ERROR_SHARING_VIOLATION: i32 = 32;

    let source = source
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let destination = destination
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();

    let mut attempt = 0usize;
    loop {
        // SAFETY: both paths are owned, NUL-terminated UTF-16 buffers that remain alive for the
        // call.
        let replaced = unsafe {
            MoveFileExW(
                source.as_ptr(),
                destination.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if replaced != 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        let retryable = error.kind() == io::ErrorKind::PermissionDenied
            || error.raw_os_error() == Some(ERROR_SHARING_VIOLATION);
        attempt += 1;
        if attempt < MAX_ATTEMPTS && retryable {
            std::thread::sleep(std::time::Duration::from_millis((attempt as u64).min(10)));
            continue;
        }
        return Err(error);
    }
}

static NEXT_ATOMIC_WRITE_ID: AtomicU64 = AtomicU64::new(0);

fn create_atomic_write_file(parent: &Path, unix_mode: Option<u32>) -> io::Result<(File, PathBuf)> {
    #[cfg(not(unix))]
    let _ = unix_mode;

    for _ in 0..100 {
        let id = NEXT_ATOMIC_WRITE_ID.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!(".astrcode-write-{}-{id}.tmp", std::process::id()));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        if let Some(mode) = unix_mode {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(mode);
        }
        match options.open(&path) {
            Ok(file) => return Ok((file, path)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {},
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "failed to allocate a unique atomic-write temporary file",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_creates_file_and_nested_parents() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("a").join("b").join("data.bin");

        write_file_atomic_bytes_with_mode(&target, b"hello", Some(0o600)).unwrap();

        assert_eq!(std::fs::read(&target).unwrap(), b"hello");
        assert_eq!(
            std::fs::read_dir(target.parent().unwrap()).unwrap().count(),
            1
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn atomic_write_overwrites_existing_file_without_leaving_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("state.json");

        write_file_atomic_bytes_with_mode(&target, b"initial-content", None).unwrap();
        write_file_atomic_bytes_with_mode(&target, b"new", None).unwrap();

        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("state.json")]);
    }

    #[test]
    fn atomic_write_cleans_up_temp_file_when_replace_fails() {
        let dir = tempfile::tempdir().unwrap();
        // Attempting to atomically replace an existing directory fails on rename/MoveFileExW.
        let target_dir = dir.path().join("existing-dir");
        std::fs::create_dir(&target_dir).unwrap();

        let err = write_file_atomic_bytes_with_mode(&target_dir, b"payload", None).unwrap_err();
        assert!(err.raw_os_error().is_some() || err.kind() != io::ErrorKind::Other);

        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("existing-dir")]);
    }

    #[test]
    fn sync_directory_accepts_none_and_empty_path() {
        sync_directory(None).unwrap();
        sync_directory(Some(Path::new(""))).unwrap();
    }
}
