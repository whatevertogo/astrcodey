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
        sync_directory(parent.parent().filter(|p| !p.as_os_str().is_empty()))?;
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
    if let Some(directory) = directory.filter(|d| !d.as_os_str().is_empty()) {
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

    for attempt in 0..MAX_ATTEMPTS {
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
        if attempt + 1 < MAX_ATTEMPTS && retryable {
            std::thread::sleep(std::time::Duration::from_millis(
                (attempt as u64 + 1).min(10),
            ));
            continue;
        }
        return Err(error);
    }
    unreachable!("loop always returns on the final attempt")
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
