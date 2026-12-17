//! 冷产物（`compact-snapshots/`、大型 `tool-results/`、`.recycled/` 冷会话）的 zstd
//! 原子压缩与有界解压原语。
//!
//! 活跃 `session-*.jsonl` 保持明文以维持 `SparseOffsetIndex` 与 SWMR 尾部直读，不经过本模块。

use std::{
    ffi::OsString,
    fs::{self, File},
    io::{self, BufReader, BufWriter, ErrorKind, Read, Write},
    path::{Path, PathBuf},
};

use astrcode_core::hostpaths::sync_directory;
use tempfile::NamedTempFile;

pub(crate) const ZSTD_EXTENSION: &str = "zst";
pub(crate) const ZSTD_COMPRESSION_LEVEL: i32 = 3;

/// 判断路径是否带有 `.zst` 扩展名。
pub(crate) fn is_zstd_path(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case(ZSTD_EXTENSION))
}

/// 在原路径末尾追加 `.zst`（如 `session-1.jsonl` -> `session-1.jsonl.zst`）。
pub(crate) fn with_zstd_extension(path: &Path) -> PathBuf {
    let mut name = OsString::from(path.as_os_str());
    name.push(".zst");
    PathBuf::from(name)
}

/// 防止损坏或恶意压缩帧触发内存/磁盘放大（zip bomb）的有界读取包装器。
pub(crate) struct BoundedReader<R> {
    inner: R,
    remaining: u64,
    limit: u64,
}

impl<R> BoundedReader<R> {
    pub(crate) fn new(inner: R, max_bytes: u64) -> Self {
        Self {
            inner,
            remaining: max_bytes,
            limit: max_bytes,
        }
    }
}

impl<R: Read> Read for BoundedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.remaining == 0 {
            let mut probe = [0u8; 1];
            if self.inner.read(&mut probe)? > 0 {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    format!(
                        "decompressed zstd stream exceeds maximum size of {} bytes",
                        self.limit
                    ),
                ));
            }
            return Ok(0);
        }
        let max_read = usize::try_from(self.remaining)
            .unwrap_or(usize::MAX)
            .min(buf.len());
        let read = self.inner.read(&mut buf[..max_read])?;
        self.remaining = self.remaining.saturating_sub(read as u64);
        Ok(read)
    }
}

/// 打开 `.zst` 文件并返回一个带最大解压字节上限的流式缓冲读取器。
pub(crate) fn open_zstd_reader(
    path: &Path,
    max_decompressed_bytes: u64,
) -> io::Result<BufReader<BoundedReader<zstd::stream::read::Decoder<'static, BufReader<File>>>>> {
    let file = File::open(path)?;
    let decoder =
        zstd::stream::read::Decoder::with_buffer(BufReader::with_capacity(64 * 1024, file))?;
    Ok(BufReader::with_capacity(
        64 * 1024,
        BoundedReader::new(decoder, max_decompressed_bytes),
    ))
}

/// 将流式写入内容原子压缩为目标 `.zst` 文件（临时文件 + zstd finish + fsync + persist + dir
/// sync）。
pub(crate) fn write_zstd_atomic(
    path: &Path,
    write_fn: impl FnOnce(&mut zstd::stream::write::Encoder<'_, &mut File>) -> io::Result<()>,
) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            ErrorKind::InvalidInput,
            "zstd target path must have a parent directory",
        )
    })?;
    fs::create_dir_all(parent)?;

    let mut temporary = NamedTempFile::new_in(parent)?;
    {
        let mut encoder =
            zstd::stream::write::Encoder::new(temporary.as_file_mut(), ZSTD_COMPRESSION_LEVEL)?;
        write_fn(&mut encoder)?;
        encoder.finish()?;
    }
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    sync_directory(Some(parent))
}

/// 将明文文件原子压缩为 `.zst` 并在落盘确认后移除原明文文件。
pub(crate) fn compress_file_to_zstd_and_remove(
    plain_path: &Path,
    zst_path: &Path,
) -> io::Result<()> {
    let mut source = BufReader::with_capacity(64 * 1024, File::open(plain_path)?);
    write_zstd_atomic(zst_path, |encoder| {
        io::copy(&mut source, encoder)?;
        encoder.flush()
    })?;
    drop(source);
    fs::remove_file(plain_path)?;
    sync_directory(plain_path.parent())
}

/// 将 `.zst` 文件按字节上限原子解压回明文文件，并在落盘确认后移除 `.zst` 文件。
pub(crate) fn decompress_zstd_file_to_plain_and_remove(
    zst_path: &Path,
    plain_path: &Path,
    max_decompressed_bytes: u64,
) -> io::Result<()> {
    let parent = plain_path.parent().ok_or_else(|| {
        io::Error::new(
            ErrorKind::InvalidInput,
            "plain target path must have a parent directory",
        )
    })?;
    fs::create_dir_all(parent)?;

    let mut reader = open_zstd_reader(zst_path, max_decompressed_bytes)?;
    let mut temporary = NamedTempFile::new_in(parent)?;
    {
        let mut writer = BufWriter::with_capacity(64 * 1024, temporary.as_file_mut());
        io::copy(&mut reader, &mut writer)?;
        writer.flush()?;
    }
    temporary.as_file().sync_all()?;
    temporary.persist(plain_path).map_err(|error| error.error)?;
    sync_directory(Some(parent))?;
    drop(reader);

    fs::remove_file(zst_path)?;
    sync_directory(zst_path.parent())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_zstd_reader_rejects_streams_exceeding_limit() {
        let dir = tempfile::tempdir().unwrap();
        let zst_path = dir.path().join("payload.jsonl.zst");
        write_zstd_atomic(&zst_path, |encoder| encoder.write_all(&vec![b'a'; 4096])).unwrap();

        let mut ok_reader = open_zstd_reader(&zst_path, 4096).unwrap();
        let mut buf = Vec::new();
        ok_reader.read_to_end(&mut buf).unwrap();
        assert_eq!(buf.len(), 4096);

        let mut capped_reader = open_zstd_reader(&zst_path, 4095).unwrap();
        let mut overflow = Vec::new();
        let err = capped_reader.read_to_end(&mut overflow).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
    }
}
