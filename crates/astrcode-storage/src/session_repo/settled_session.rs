use std::{
    fs,
    io::Write as _,
    path::{Path, PathBuf},
};

use astrcode_core::{
    event::{EVENT_FORMAT_VERSION, Phase},
    types::SessionId,
};
use astrcode_session_projection::SessionSummary;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::durable_write::spawn_blocking_storage;

pub(super) const FILE_NAME: &str = "settled-session.json";
// Bump when summary projection or startup settlement rules change.
const VERSION: u32 = 2;

#[derive(Deserialize)]
struct RawCacheRecord<'a> {
    #[serde(borrow)]
    session: &'a serde_json::value::RawValue,
    checksum: &'a str,
}

#[derive(Serialize)]
struct CacheRecordRef<'a> {
    session: &'a serde_json::value::RawValue,
    checksum: &'a str,
}

#[derive(Serialize, Deserialize)]
struct SettledSession {
    version: u32,
    event_format_version: u32,
    log: LogStamp,
    summary: SessionSummary,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LogStamp {
    len: u64,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    modified: (i64, i64),
    #[cfg(unix)]
    changed: (i64, i64),
    #[cfg(windows)]
    volume: u64,
    #[cfg(windows)]
    id: [u8; 16],
    #[cfg(windows)]
    modified: i64,
    #[cfg(windows)]
    changed: i64,
}

impl LogStamp {
    #[cfg(unix)]
    fn from_metadata(meta: &fs::Metadata, len_override: Option<u64>) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;

        meta.is_file().then(|| Self {
            len: len_override.unwrap_or(meta.len()),
            device: meta.dev(),
            inode: meta.ino(),
            modified: (meta.mtime(), meta.mtime_nsec()),
            changed: (meta.ctime(), meta.ctime_nsec()),
        })
    }

    #[cfg(unix)]
    pub(crate) fn from_file(file: &fs::File, len_override: Option<u64>) -> Option<Self> {
        Self::from_metadata(&file.metadata().ok()?, len_override)
    }

    #[cfg(unix)]
    pub(crate) fn read(path: &Path) -> Option<Self> {
        Self::from_metadata(&fs::metadata(path).ok()?, None)
    }

    #[cfg(windows)]
    pub(crate) fn from_file(file: &fs::File, len_override: Option<u64>) -> Option<Self> {
        use std::os::windows::io::AsRawHandle;

        use windows_sys::Win32::Storage::FileSystem::{
            FILE_BASIC_INFO, FILE_ID_INFO, FileBasicInfo, FileIdInfo, GetFileInformationByHandleEx,
        };

        let meta = file.metadata().ok()?;
        if !meta.is_file() {
            return None;
        }
        let mut basic = FILE_BASIC_INFO::default();
        let mut identity = FILE_ID_INFO::default();
        // SAFETY: both output buffers match the requested information classes and the file owns
        // the handle for both calls.
        let available = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileBasicInfo,
                std::ptr::from_mut(&mut basic).cast(),
                std::mem::size_of::<FILE_BASIC_INFO>() as u32,
            ) != 0
                && GetFileInformationByHandleEx(
                    file.as_raw_handle(),
                    FileIdInfo,
                    std::ptr::from_mut(&mut identity).cast(),
                    std::mem::size_of::<FILE_ID_INFO>() as u32,
                ) != 0
        };
        (available && basic.ChangeTime != 0 && identity.FileId.Identifier != [0; 16]).then_some(
            Self {
                len: len_override.unwrap_or(meta.len()),
                volume: identity.VolumeSerialNumber,
                id: identity.FileId.Identifier,
                modified: basic.LastWriteTime,
                changed: basic.ChangeTime,
            },
        )
    }

    #[cfg(windows)]
    pub(crate) fn read(path: &Path) -> Option<Self> {
        let file = fs::File::open(path).ok()?;
        Self::from_file(&file, None)
    }

    #[cfg(not(any(unix, windows)))]
    pub(crate) fn from_file(_file: &fs::File, _len_override: Option<u64>) -> Option<Self> {
        None
    }

    #[cfg(not(any(unix, windows)))]
    pub(crate) fn read(_path: &Path) -> Option<Self> {
        None
    }
}

fn sha256_hex(bytes: &[u8]) -> [u8; 64] {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut hex = [0u8; 64];
    for (index, byte) in digest.iter().enumerate() {
        hex[index * 2] = HEX[(byte >> 4) as usize];
        hex[index * 2 + 1] = HEX[(byte & 0x0f) as usize];
    }
    hex
}

fn load(path: &Path, session_id: &SessionId) -> Option<SettledSession> {
    let bytes = fs::read(path).ok()?;
    let RawCacheRecord { session, checksum } = serde_json::from_slice(&bytes).ok()?;
    if sha256_hex(session.get().as_bytes()).as_slice() != checksum.as_bytes() {
        return None;
    }
    let session: SettledSession = serde_json::from_str(session.get()).ok()?;
    (session.version == VERSION
        && session.event_format_version == EVENT_FORMAT_VERSION
        && &session.summary.session_id == session_id
        && matches!(session.summary.phase, Phase::Idle | Phase::Error)
        && session.summary.latest_cursor.parse::<u64>().is_ok())
    .then_some(session)
}

pub(super) fn read_with_stamp(
    dir: &Path,
    log_path: &Path,
    session_id: &SessionId,
    known_stamp: Option<&LogStamp>,
) -> Option<(LogStamp, SessionSummary)> {
    let entry = load(&dir.join(FILE_NAME), session_id)?;
    match known_stamp {
        Some(stamp) => (*stamp == entry.log).then(|| (stamp.clone(), entry.summary)),
        None => {
            let stamp = LogStamp::read(log_path)?;
            (stamp == entry.log).then_some((stamp, entry.summary))
        },
    }
}

pub(crate) fn write_if_stale_blocking(dir: &Path, log: LogStamp, summary: SessionSummary) -> bool {
    match write_settled_session(dir, log, summary, true) {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(%error, "could not record settled session");
            false
        },
    }
}

pub(super) fn record_blocking(
    dir: &Path,
    log_path: &Path,
    summary: SessionSummary,
    known_stamp: Option<LogStamp>,
) -> bool {
    let Some(stamp) = known_stamp.or_else(|| LogStamp::read(log_path)) else {
        return false;
    };
    match write_settled_session(dir, stamp, summary, false) {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(%error, "could not record settled session");
            false
        },
    }
}

pub(super) async fn record_current(
    dir: &Path,
    log_path: PathBuf,
    summary: SessionSummary,
    known_stamp: Option<LogStamp>,
) -> bool {
    let dir = dir.to_path_buf();
    let result = spawn_blocking_storage("settled session write", move || {
        Ok(record_blocking(&dir, &log_path, summary, known_stamp))
    })
    .await;
    match result {
        Ok(recorded) => recorded,
        Err(error) => {
            tracing::warn!(%error, "could not record settled session");
            false
        },
    }
}

fn write_settled_session(
    dir: &Path,
    log: LogStamp,
    summary: SessionSummary,
    check_existing: bool,
) -> Result<(), crate::StorageError> {
    let path = dir.join(FILE_NAME);
    if check_existing && load(&path, &summary.session_id).is_some_and(|entry| entry.log == log) {
        return Ok(());
    }
    let session = SettledSession {
        version: VERSION,
        event_format_version: EVENT_FORMAT_VERSION,
        log,
        summary,
    };
    let session_json = serde_json::to_string(&session)?;
    let checksum_bytes = sha256_hex(session_json.as_bytes());
    let checksum = std::str::from_utf8(&checksum_bytes)
        .map_err(|error| std::io::Error::other(format!("invalid sha256 hex: {error}")))?;
    let raw_session = serde_json::value::RawValue::from_string(session_json)?;
    let entry = CacheRecordRef {
        session: &raw_session,
        checksum,
    };
    // This cache is rebuildable; the log was already synced before recording.
    let mut temporary = tempfile::NamedTempFile::new_in(dir)?;
    temporary.write_all(&serde_json::to_vec(&entry)?)?;
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(())
}
