//! 日志文件印记（`LogStamp`），用于零扫描判断磁盘上的 `.jsonl` 是否自上次索引后发生变化。

use std::{fs, path::Path};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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
