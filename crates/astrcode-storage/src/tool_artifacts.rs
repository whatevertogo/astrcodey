//! Tool result artifact file helpers.

use std::{
    cell::RefCell,
    fs::{self, File},
    io::{BufReader, Cursor, ErrorKind, Read, Seek, SeekFrom, Write},
    path::{Component, Path},
};

use astrcode_core::{hostpaths::sync_directory, tool::ToolResultArtifactSlice};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

#[cfg(test)]
use crate::zstd_file::ZSTD_COMPRESSION_LEVEL;
use crate::{
    ToolResultArtifactInput, ToolResultArtifactRef,
    zstd_file::{is_zstd_path, open_zstd_reader},
};

/// 同一工具结果文件名碰撞时的最大尝试后缀数（磁盘与内存实现共享）。
pub(crate) const MAX_ARTIFACT_NAME_COLLISIONS: usize = 1000;
/// 工具结果超过该字节阈值时采用 zstd 压缩落盘（`.txt.zst`）；小文件保持明文 `.txt` 以便 O(1) seek。
pub(crate) const TOOL_RESULT_COMPRESS_THRESHOLD_BYTES: usize = 16 * 1024;
/// 工具结果热路径使用 level 1 优先写吞吐，不改动冷归档（compact-snapshots/.recycled）的 level 3。
const ARTIFACT_ZSTD_COMPRESSION_LEVEL: i32 = 1;
/// 单个压缩工具结果解压上限（防 zip bomb）。
const MAX_DECOMPRESSED_TOOL_RESULT_BYTES: u64 = 64 * 1024 * 1024;
/// 超过该阈值的 `.txt.zst` 按 RFC 8878 Zstd Seekable Format 分帧，分页读取任意偏移仅解压 1~2 帧。
const SEEKABLE_FRAME_RAW_BYTES: usize = 128 * 1024;
const ZSTD_FRAME_MAGIC: u32 = 0xFD2F_B528;
const ZSTD_SKIPPABLE_SEEK_MAGIC: u32 = 0x184D_2A5E;
const ZSTD_SEEKABLE_FOOTER_MAGIC: u32 = 0x8F92_EAB1;
const SEEKABLE_ENTRY_BYTES: usize = 8;
const SEEKABLE_FOOTER_BYTES: usize = 9;
/// 单帧产物整文件缓冲到内存走线程复用解压器的阈值；更大的历史单帧文件按流式解压。
const SINGLE_FRAME_IN_MEMORY_LIMIT_BYTES: usize = SEEKABLE_FRAME_RAW_BYTES * 2;

thread_local! {
    static ZSTD_COMPRESSOR: RefCell<Option<zstd::bulk::Compressor<'static>>> =
        const { RefCell::new(None) };
    static ZSTD_DECOMPRESSOR: RefCell<Option<zstd::bulk::Decompressor<'static>>> =
        const { RefCell::new(None) };
}

fn with_thread_compressor<T>(
    f: impl FnOnce(&mut zstd::bulk::Compressor<'static>) -> std::io::Result<T>,
) -> std::io::Result<T> {
    ZSTD_COMPRESSOR.with(|cell| {
        let mut slot = cell.borrow_mut();
        let compressor = match slot.as_mut() {
            Some(existing) => existing,
            None => slot.insert(zstd::bulk::Compressor::new(
                ARTIFACT_ZSTD_COMPRESSION_LEVEL,
            )?),
        };
        f(compressor)
    })
}

fn with_thread_decompressor<T>(
    f: impl FnOnce(&mut zstd::bulk::Decompressor<'static>) -> std::io::Result<T>,
) -> std::io::Result<T> {
    ZSTD_DECOMPRESSOR.with(|cell| {
        let mut slot = cell.borrow_mut();
        let decompressor = match slot.as_mut() {
            Some(existing) => existing,
            None => slot.insert(zstd::bulk::Decompressor::new()?),
        };
        f(decompressor)
    })
}

pub(crate) fn validate_tool_result_artifact_id(artifact_id: &str) -> Result<(), &'static str> {
    let mut components = Path::new(artifact_id).components();
    if artifact_id.is_empty()
        || artifact_id.len() > 255
        || !matches!(components.next(), Some(Component::Normal(_)))
        || components.next().is_some()
    {
        return Err("artifact id must be one non-empty file-name component");
    }
    let Some(stem) = artifact_id.strip_prefix("result-").and_then(|value| {
        value
            .strip_suffix(".txt.zst")
            .or_else(|| value.strip_suffix(".txt"))
    }) else {
        return Err("artifact id has an invalid format");
    };
    let (digest, suffix) = stem
        .split_once('-')
        .map_or((stem, None), |(digest, suffix)| (digest, Some(suffix)));
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        || suffix.is_some_and(|suffix| {
            suffix.is_empty() || !suffix.bytes().all(|byte| byte.is_ascii_digit())
        })
    {
        return Err("artifact id has an invalid format");
    }
    Ok(())
}

#[cfg(any(test, feature = "testing"))]
pub(crate) fn tool_result_artifact_id(tool_name: &str, call_id: &str, suffix: usize) -> String {
    tool_result_artifact_id_for_format(tool_name, call_id, suffix, false)
}

fn tool_result_artifact_digest(tool_name: &str, call_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(tool_name.as_bytes());
    hasher.update([0]);
    hasher.update(call_id.as_bytes());
    astrcode_core::types::encode_lower_hex(&hasher.finalize())
}

fn format_artifact_file_name(digest: &str, suffix: usize, compressed: bool) -> String {
    let ext = if compressed { "txt.zst" } else { "txt" };
    if suffix == 0 {
        format!("result-{digest}.{ext}")
    } else {
        format!("result-{digest}-{suffix}.{ext}")
    }
}

#[cfg(any(test, feature = "testing"))]
fn tool_result_artifact_id_for_format(
    tool_name: &str,
    call_id: &str,
    suffix: usize,
    compressed: bool,
) -> String {
    format_artifact_file_name(
        &tool_result_artifact_digest(tool_name, call_id),
        suffix,
        compressed,
    )
}

fn compress_tool_result_bytes(content_bytes: &[u8]) -> std::io::Result<Vec<u8>> {
    with_thread_compressor(|compressor| {
        if content_bytes.len() <= SEEKABLE_FRAME_RAW_BYTES {
            return compressor.compress(content_bytes);
        }

        let frame_count = content_bytes.len().div_ceil(SEEKABLE_FRAME_RAW_BYTES);
        let mut out = Vec::with_capacity(
            (content_bytes.len() / 4)
                .saturating_add(frame_count * SEEKABLE_ENTRY_BYTES + SEEKABLE_FOOTER_BYTES + 64),
        );
        let mut table = Vec::with_capacity(frame_count);
        let mut frame_buf = vec![0u8; zstd::zstd_safe::compress_bound(SEEKABLE_FRAME_RAW_BYTES)];

        for chunk in content_bytes.chunks(SEEKABLE_FRAME_RAW_BYTES) {
            let written = compressor.compress_to_buffer(chunk, &mut frame_buf)?;
            let comp_len = u32::try_from(written).map_err(|_| {
                std::io::Error::new(ErrorKind::InvalidData, "compressed frame exceeds u32")
            })?;
            let raw_len = u32::try_from(chunk.len()).map_err(|_| {
                std::io::Error::new(ErrorKind::InvalidData, "raw frame exceeds u32")
            })?;
            out.extend_from_slice(&frame_buf[..written]);
            table.push((comp_len, raw_len));
        }

        let num_frames = u32::try_from(table.len()).map_err(|_| {
            std::io::Error::new(ErrorKind::InvalidData, "seekable frame count exceeds u32")
        })?;
        let payload_len = u32::try_from(
            table
                .len()
                .saturating_mul(SEEKABLE_ENTRY_BYTES)
                .saturating_add(SEEKABLE_FOOTER_BYTES),
        )
        .map_err(|_| std::io::Error::new(ErrorKind::InvalidData, "seek table exceeds u32"))?;

        out.extend_from_slice(&ZSTD_SKIPPABLE_SEEK_MAGIC.to_le_bytes());
        out.extend_from_slice(&payload_len.to_le_bytes());
        for (comp_len, raw_len) in table {
            out.extend_from_slice(&comp_len.to_le_bytes());
            out.extend_from_slice(&raw_len.to_le_bytes());
        }
        out.extend_from_slice(&num_frames.to_le_bytes());
        out.push(0);
        out.extend_from_slice(&ZSTD_SEEKABLE_FOOTER_MAGIC.to_le_bytes());
        Ok(out)
    })
}

pub(crate) fn write_tool_result_file(
    dir: &Path,
    input: &ToolResultArtifactInput,
) -> std::io::Result<ToolResultArtifactRef> {
    std::fs::create_dir_all(dir)?;
    let content_bytes = input.content.as_bytes();
    let compressed = content_bytes.len() >= TOOL_RESULT_COMPRESS_THRESHOLD_BYTES;
    let digest = tool_result_artifact_digest(&input.tool_name, &input.call_id);

    let initial_file_name = format_artifact_file_name(&digest, 0, compressed);
    let initial_path = dir.join(&initial_file_name);
    match existing_artifact_matches(&initial_path, content_bytes, compressed) {
        Ok(true) => {
            sync_existing_artifact(&initial_path, dir)?;
            return Ok(ToolResultArtifactRef {
                bytes: content_bytes.len(),
                artifact_id: initial_file_name,
            });
        },
        Ok(false) => {},
        Err(error) if error.kind() == ErrorKind::NotFound => {},
        Err(error) => return Err(error),
    }

    let mut temporary = NamedTempFile::new_in(dir)?;
    if compressed {
        let encoded = compress_tool_result_bytes(content_bytes)?;
        temporary.write_all(&encoded)?;
    } else {
        temporary.write_all(content_bytes)?;
    }
    temporary.as_file().sync_all()?;

    for suffix in 0..MAX_ARTIFACT_NAME_COLLISIONS {
        let file_name = format_artifact_file_name(&digest, suffix, compressed);
        let path = dir.join(&file_name);
        match temporary.persist_noclobber(&path) {
            Ok(_file) => {
                sync_artifact_directories(dir)?;
                return Ok(ToolResultArtifactRef {
                    bytes: content_bytes.len(),
                    artifact_id: file_name,
                });
            },
            Err(error) if error.error.kind() == ErrorKind::AlreadyExists => {
                temporary = error.file;
                match existing_artifact_matches(&path, content_bytes, compressed) {
                    Ok(true) => {
                        sync_existing_artifact(&path, dir)?;
                        return Ok(ToolResultArtifactRef {
                            bytes: content_bytes.len(),
                            artifact_id: file_name,
                        });
                    },
                    Ok(false) => {},
                    Err(error) if error.kind() == ErrorKind::NotFound => {},
                    Err(error) => return Err(error),
                }
            },
            Err(error) => return Err(error.error),
        }
    }
    Err(std::io::Error::new(
        ErrorKind::AlreadyExists,
        "too many tool result artifact filename collisions",
    ))
}

fn sync_existing_artifact(path: &Path, dir: &Path) -> std::io::Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)?
        .sync_all()?;
    sync_artifact_directories(dir)
}

fn existing_artifact_matches(
    path: &Path,
    expected: &[u8],
    compressed: bool,
) -> std::io::Result<bool> {
    let metadata = fs::metadata(path)?;
    if !metadata.is_file() {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            format!("artifact path '{}' is not a regular file", path.display()),
        ));
    }
    if !compressed {
        if metadata.len() != expected.len() as u64 {
            return Ok(false);
        }
        let mut file = File::open(path)?;
        return stream_bytes_equal(&mut file, expected);
    }
    let mut reader = open_zstd_reader(path, expected.len() as u64)?;
    match stream_bytes_equal(&mut reader, expected) {
        Ok(matches) => Ok(matches),
        Err(error)
            if error.raw_os_error().is_none()
                && matches!(
                    error.kind(),
                    ErrorKind::InvalidData | ErrorKind::UnexpectedEof | ErrorKind::Other
                ) =>
        {
            Ok(false)
        },
        Err(error) => Err(error),
    }
}

fn stream_bytes_equal(reader: &mut impl Read, expected: &[u8]) -> std::io::Result<bool> {
    let mut buf = [0u8; 16 * 1024];
    let mut offset = 0usize;
    loop {
        let read = reader.read(&mut buf)?;
        if read == 0 {
            return Ok(offset == expected.len());
        }
        let end = offset.saturating_add(read);
        if end > expected.len() || buf[..read] != expected[offset..end] {
            return Ok(false);
        }
        offset = end;
    }
}

fn sync_artifact_directories(dir: &Path) -> std::io::Result<()> {
    sync_directory(Some(dir))?;
    // Always retry the parent fsync. If the first attempt failed after create_dir_all,
    // directory existence alone cannot prove that its parent entry is durable.
    sync_directory(dir.parent())
}

#[cfg(any(test, feature = "testing"))]
pub(crate) fn slice_tool_result_content(
    artifact_id: &str,
    content: &str,
    byte_offset: usize,
    max_bytes: usize,
) -> std::io::Result<ToolResultArtifactSlice> {
    validate_slice_request(
        content.len(),
        content.is_char_boundary(byte_offset),
        byte_offset,
        max_bytes,
    )?;
    let slice = astrcode_core::types::utf8_prefix(&content[byte_offset..], max_bytes);
    let end = byte_offset + slice.len();
    Ok(ToolResultArtifactSlice {
        artifact_id: artifact_id.to_string(),
        bytes: content.len(),
        byte_offset,
        returned_bytes: slice.len(),
        next_byte_offset: (end < content.len()).then_some(end),
        has_more: end < content.len(),
        content: slice.to_owned(),
    })
}

pub(crate) fn read_tool_result_file(
    path: &Path,
    artifact_id: &str,
    byte_offset: usize,
    max_bytes: usize,
) -> std::io::Result<ToolResultArtifactSlice> {
    if is_zstd_path(path) {
        return read_compressed_tool_result_file(path, artifact_id, byte_offset, max_bytes);
    }

    let mut file = File::open(path)?;
    let bytes = usize::try_from(file.metadata()?.len()).map_err(|_| {
        std::io::Error::new(ErrorKind::InvalidData, "tool result artifact is too large")
    })?;
    validate_slice_request(bytes, true, byte_offset, max_bytes)?;
    let read_limit = max_bytes.min(bytes - byte_offset);
    let mut buffer = vec![0; read_limit];
    if read_limit > 0 {
        if byte_offset > 0 {
            file.seek(SeekFrom::Start(byte_offset as u64))?;
        }
        file.read_exact(&mut buffer)?;
        validate_slice_start_boundary(byte_offset, &buffer)?;
    }
    build_tool_result_slice(artifact_id, bytes, byte_offset, buffer)
}

struct SeekFrame {
    comp_offset: u64,
    comp_len: usize,
    raw_offset: usize,
    raw_len: usize,
}

struct SeekableIndex {
    total_bytes: usize,
    frames: Vec<SeekFrame>,
}

enum SeekableProbe {
    Valid(SeekableIndex),
    InvalidSeekable,
    NotSeekable,
}

/// 探测文件尾部是否携带 RFC 8878 Zstd Seekable Format 索引帧并校验总长度与边界。
fn probe_seekable_index(file: &mut File, file_len: u64) -> std::io::Result<SeekableProbe> {
    let min_seekable_len = (8 + SEEKABLE_ENTRY_BYTES + SEEKABLE_FOOTER_BYTES) as u64;
    if file_len < min_seekable_len {
        return Ok(SeekableProbe::NotSeekable);
    }

    let mut footer = [0u8; SEEKABLE_FOOTER_BYTES];
    file.seek(SeekFrom::Start(file_len - SEEKABLE_FOOTER_BYTES as u64))?;
    file.read_exact(&mut footer)?;
    if u32::from_le_bytes([footer[5], footer[6], footer[7], footer[8]])
        != ZSTD_SEEKABLE_FOOTER_MAGIC
    {
        return Ok(SeekableProbe::NotSeekable);
    }

    let descriptor = footer[4];
    let num_frames = u32::from_le_bytes([footer[0], footer[1], footer[2], footer[3]]) as u64;
    if descriptor != 0 || num_frames == 0 {
        return Ok(SeekableProbe::InvalidSeekable);
    }

    let entries_bytes = match num_frames.checked_mul(SEEKABLE_ENTRY_BYTES as u64) {
        Some(len) => len,
        None => return Ok(SeekableProbe::InvalidSeekable),
    };
    let payload_len = match entries_bytes.checked_add(SEEKABLE_FOOTER_BYTES as u64) {
        Some(len) if len <= u64::from(u32::MAX) => len,
        _ => return Ok(SeekableProbe::InvalidSeekable),
    };
    let skippable_len = match payload_len.checked_add(8) {
        Some(len) if len <= file_len => len,
        _ => return Ok(SeekableProbe::InvalidSeekable),
    };
    let header_and_entries = match usize::try_from(8 + entries_bytes) {
        Ok(len) if len <= 4 * 1024 * 1024 => len,
        _ => return Ok(SeekableProbe::InvalidSeekable),
    };

    let skippable_start = file_len - skippable_len;
    file.seek(SeekFrom::Start(skippable_start))?;
    let mut table_bytes = vec![0u8; header_and_entries];
    file.read_exact(&mut table_bytes)?;

    if u32::from_le_bytes([
        table_bytes[0],
        table_bytes[1],
        table_bytes[2],
        table_bytes[3],
    ]) != ZSTD_SKIPPABLE_SEEK_MAGIC
        || u64::from(u32::from_le_bytes([
            table_bytes[4],
            table_bytes[5],
            table_bytes[6],
            table_bytes[7],
        ])) != payload_len
    {
        return Ok(SeekableProbe::InvalidSeekable);
    }

    let mut frames = Vec::with_capacity(num_frames as usize);
    let mut comp_offset = 0u64;
    let mut raw_offset_u64 = 0u64;
    for chunk in table_bytes[8..].as_chunks::<SEEKABLE_ENTRY_BYTES>().0 {
        let comp_len_u32 = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let raw_len_u32 = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        if comp_len_u32 == 0 || raw_len_u32 == 0 {
            return Ok(SeekableProbe::InvalidSeekable);
        }
        let next_comp = match comp_offset.checked_add(u64::from(comp_len_u32)) {
            Some(next) if next <= skippable_start => next,
            _ => return Ok(SeekableProbe::InvalidSeekable),
        };
        let next_raw = match raw_offset_u64.checked_add(u64::from(raw_len_u32)) {
            Some(next) if next <= MAX_DECOMPRESSED_TOOL_RESULT_BYTES => next,
            _ => return Ok(SeekableProbe::InvalidSeekable),
        };
        let (Ok(comp_len), Ok(raw_offset), Ok(raw_len)) = (
            usize::try_from(comp_len_u32),
            usize::try_from(raw_offset_u64),
            usize::try_from(raw_len_u32),
        ) else {
            return Ok(SeekableProbe::InvalidSeekable);
        };
        frames.push(SeekFrame {
            comp_offset,
            comp_len,
            raw_offset,
            raw_len,
        });
        comp_offset = next_comp;
        raw_offset_u64 = next_raw;
    }

    if comp_offset != skippable_start {
        return Ok(SeekableProbe::InvalidSeekable);
    }
    let Ok(total_bytes) = usize::try_from(raw_offset_u64) else {
        return Ok(SeekableProbe::InvalidSeekable);
    };
    Ok(SeekableProbe::Valid(SeekableIndex {
        total_bytes,
        frames,
    }))
}

/// 读取 `.txt.zst` 的 `[byte_offset..byte_offset+max_bytes]` 切片：
/// - 新格式（>128 KiB）按 RFC 8878 Zstd Seekable Format 仅解压命中的 1~2 帧（O(1)）；
/// - 小文件及历史单帧格式在单次文件读取内完成帧头完整性校验并解压，避免逐块 seek 系统调用。
fn read_compressed_tool_result_file(
    path: &Path,
    artifact_id: &str,
    byte_offset: usize,
    max_bytes: usize,
) -> std::io::Result<ToolResultArtifactSlice> {
    if max_bytes < 4 {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "max_bytes must be at least 4",
        ));
    }

    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();

    match probe_seekable_index(&mut file, file_len)? {
        SeekableProbe::Valid(index) => {
            read_seekable_tool_result_slice(&mut file, artifact_id, &index, byte_offset, max_bytes)
        },
        SeekableProbe::InvalidSeekable => Err(std::io::Error::new(
            ErrorKind::InvalidData,
            "corrupt seekable zstd tool result artifact",
        )),
        SeekableProbe::NotSeekable => read_single_frame_tool_result_slice(
            &mut file,
            file_len,
            artifact_id,
            byte_offset,
            max_bytes,
        ),
    }
}

fn read_seekable_tool_result_slice(
    file: &mut File,
    artifact_id: &str,
    index: &SeekableIndex,
    byte_offset: usize,
    max_bytes: usize,
) -> std::io::Result<ToolResultArtifactSlice> {
    if byte_offset > index.total_bytes {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "byte_offset exceeds the artifact length",
        ));
    }
    let expected_window = max_bytes.min(index.total_bytes - byte_offset);
    if expected_window == 0 {
        return build_tool_result_slice(artifact_id, index.total_bytes, byte_offset, Vec::new());
    }

    let first_frame = index
        .frames
        .partition_point(|frame| frame.raw_offset.saturating_add(frame.raw_len) <= byte_offset);
    let mut buffer = Vec::with_capacity(expected_window.min(64 * 1024));
    let mut comp_buf = Vec::new();
    let mut raw_buf = Vec::new();

    with_thread_decompressor(|decompressor| {
        for frame in &index.frames[first_frame..] {
            if buffer.len() >= expected_window {
                break;
            }
            comp_buf.resize(frame.comp_len, 0);
            file.seek(SeekFrom::Start(frame.comp_offset))?;
            file.read_exact(&mut comp_buf)?;

            raw_buf.resize(frame.raw_len, 0);
            let decoded = decompressor
                .decompress_to_buffer(&comp_buf, &mut raw_buf)
                .map_err(|error| {
                    std::io::Error::new(
                        ErrorKind::InvalidData,
                        format!("failed to decompress seekable zstd frame: {error}"),
                    )
                })?;
            if decoded != frame.raw_len {
                return Err(std::io::Error::new(
                    ErrorKind::InvalidData,
                    "seekable zstd frame decompressed length mismatch",
                ));
            }

            let start = byte_offset.saturating_sub(frame.raw_offset);
            let remaining = expected_window - buffer.len();
            let end = start.saturating_add(remaining).min(frame.raw_len);
            buffer.extend_from_slice(&raw_buf[start..end]);
        }
        Ok(())
    })?;

    if buffer.len() != expected_window {
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            "compressed tool result artifact ended before pledged size",
        ));
    }
    validate_slice_start_boundary(byte_offset, &buffer)?;
    build_tool_result_slice(artifact_id, index.total_bytes, byte_offset, buffer)
}

fn read_single_frame_tool_result_slice(
    file: &mut File,
    file_len: u64,
    artifact_id: &str,
    byte_offset: usize,
    max_bytes: usize,
) -> std::io::Result<ToolResultArtifactSlice> {
    let buffered = if file_len <= SINGLE_FRAME_IN_MEMORY_LIMIT_BYTES as u64 {
        let mut compressed = Vec::with_capacity(usize::try_from(file_len).unwrap_or(0));
        file.seek(SeekFrom::Start(0))?;
        file.take(SINGLE_FRAME_IN_MEMORY_LIMIT_BYTES as u64 + 1)
            .read_to_end(&mut compressed)?;
        (compressed.len() <= SINGLE_FRAME_IN_MEMORY_LIMIT_BYTES).then_some(compressed)
    } else {
        None
    };

    let pledged = match buffered.as_deref() {
        Some(bytes) => {
            parse_single_frame_pledged_size(&mut Cursor::new(bytes), bytes.len() as u64)?
        },
        None => parse_single_frame_pledged_size(file, file_len)?,
    }
    .ok_or_else(|| {
        std::io::Error::new(
            ErrorKind::InvalidData,
            "compressed tool result artifact must be a complete single-frame zstd stream with \
             pledged size",
        )
    })?;
    if pledged > MAX_DECOMPRESSED_TOOL_RESULT_BYTES {
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "decompressed zstd stream exceeds maximum size of \
                 {MAX_DECOMPRESSED_TOOL_RESULT_BYTES} bytes"
            ),
        ));
    }
    let total_bytes = usize::try_from(pledged).map_err(|_| {
        std::io::Error::new(ErrorKind::InvalidData, "tool result artifact is too large")
    })?;
    if byte_offset > total_bytes {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "byte_offset exceeds the artifact length",
        ));
    }
    let expected_window = max_bytes.min(total_bytes - byte_offset);
    if expected_window == 0 {
        return build_tool_result_slice(artifact_id, total_bytes, byte_offset, Vec::new());
    }

    let buffer = match buffered.as_deref() {
        Some(compressed) if total_bytes <= SINGLE_FRAME_IN_MEMORY_LIMIT_BYTES => {
            let mut raw = vec![0u8; total_bytes];
            let decoded = with_thread_decompressor(|decompressor| {
                decompressor
                    .decompress_to_buffer(compressed, &mut raw)
                    .map_err(|error| {
                        std::io::Error::new(
                            ErrorKind::InvalidData,
                            format!("failed to decompress zstd frame: {error}"),
                        )
                    })
            })?;
            if decoded != total_bytes {
                return Err(std::io::Error::new(
                    ErrorKind::InvalidData,
                    "compressed tool result artifact ended before pledged size",
                ));
            }
            raw[byte_offset..byte_offset + expected_window].to_vec()
        },
        Some(compressed) => {
            let mut decoder = zstd::stream::read::Decoder::with_buffer(Cursor::new(compressed))?;
            stream_tool_result_window(&mut decoder, byte_offset, expected_window)?
        },
        None => {
            file.seek(SeekFrom::Start(0))?;
            let mut decoder = zstd::stream::read::Decoder::with_buffer(BufReader::with_capacity(
                64 * 1024,
                file,
            ))?;
            stream_tool_result_window(&mut decoder, byte_offset, expected_window)?
        },
    };

    validate_slice_start_boundary(byte_offset, &buffer)?;
    build_tool_result_slice(artifact_id, total_bytes, byte_offset, buffer)
}

fn stream_tool_result_window(
    decoder: &mut impl Read,
    byte_offset: usize,
    expected_window: usize,
) -> std::io::Result<Vec<u8>> {
    let mut scratch = [0u8; 32 * 1024];
    let mut consumed = 0usize;
    while consumed < byte_offset {
        let want = (byte_offset - consumed).min(scratch.len());
        let read = decoder.read(&mut scratch[..want])?;
        if read == 0 {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                "compressed tool result artifact ended before pledged size",
            ));
        }
        consumed = consumed.checked_add(read).ok_or_else(|| {
            std::io::Error::new(ErrorKind::InvalidData, "artifact length overflow")
        })?;
    }
    let mut out = Vec::with_capacity(expected_window.min(64 * 1024));
    while out.len() < expected_window {
        let want = (expected_window - out.len()).min(scratch.len());
        let read = decoder.read(&mut scratch[..want])?;
        if read == 0 {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                "compressed tool result artifact ended before pledged size",
            ));
        }
        out.extend_from_slice(&scratch[..read]);
    }
    Ok(out)
}

/// 校验 RFC 8878 §3.1.1 单帧头与块头链：仅当流精确由单个完整 zstd 帧构成且携带
/// 精确内容长度时返回 `Ok(Some(size))`；多帧拼接、截断、含尾随字节或缺少帧长度时返回 `Ok(None)`。
fn parse_single_frame_pledged_size(
    reader: &mut (impl Read + Seek),
    total_len: u64,
) -> std::io::Result<Option<u64>> {
    reader.seek(SeekFrom::Start(0))?;
    let mut header = [0u8; 18];
    let mut filled = 0usize;
    while filled < header.len() {
        let read = reader.read(&mut header[filled..])?;
        if read == 0 {
            break;
        }
        filled += read;
    }
    let header = &header[..filled];
    let pledged = match zstd::zstd_safe::get_frame_content_size(header) {
        Ok(Some(size)) => size,
        Ok(None) | Err(_) => return Ok(None),
    };
    if header.len() < 5
        || u32::from_le_bytes([header[0], header[1], header[2], header[3]]) != ZSTD_FRAME_MAGIC
    {
        return Ok(None);
    }

    let fhd = header[4];
    let fcs_flag = fhd >> 6;
    let single_segment = (fhd & 0x20) != 0;
    let checksum_flag = (fhd & 0x04) != 0;
    let dict_id_size = match fhd & 0x03 {
        0 => 0u64,
        1 => 1,
        2 => 2,
        _ => 4,
    };
    let window_desc_size = u64::from(!single_segment);
    let fcs_size = match (fcs_flag, single_segment) {
        (0, false) => 0u64,
        (0, true) => 1,
        (1, _) => 2,
        (2, _) => 4,
        _ => 8,
    };
    let header_len = 5 + window_desc_size + dict_id_size + fcs_size;
    if header_len > total_len {
        return Ok(None);
    }

    let mut pos = header_len;
    loop {
        if pos.checked_add(3).is_none_or(|end| end > total_len) {
            return Ok(None);
        }
        reader.seek(SeekFrom::Start(pos))?;
        let mut block_header = [0u8; 3];
        match reader.read_exact(&mut block_header) {
            Ok(()) => {},
            Err(error) if error.kind() == ErrorKind::UnexpectedEof => return Ok(None),
            Err(error) => return Err(error),
        }
        let raw = u32::from_le_bytes([block_header[0], block_header[1], block_header[2], 0]);
        let last_block = (raw & 1) != 0;
        let block_type = (raw >> 1) & 3;
        let block_size = u64::from(raw >> 3);
        let payload_len = match block_type {
            0 | 2 => block_size,
            1 => 1,
            _ => return Ok(None),
        };
        let Some(next_pos) = pos.checked_add(3).and_then(|p| p.checked_add(payload_len)) else {
            return Ok(None);
        };
        if next_pos > total_len {
            return Ok(None);
        }
        pos = next_pos;
        if last_block {
            let checksum = if checksum_flag { 4 } else { 0 };
            return Ok(pos
                .checked_add(checksum)
                .is_some_and(|end| end == total_len)
                .then_some(pledged));
        }
    }
}

#[cfg(test)]
fn read_zstd_pledged_size(path: &Path) -> std::io::Result<Option<u64>> {
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    match probe_seekable_index(&mut file, file_len)? {
        SeekableProbe::Valid(index) => Ok(Some(index.total_bytes as u64)),
        SeekableProbe::InvalidSeekable => Ok(None),
        SeekableProbe::NotSeekable => parse_single_frame_pledged_size(&mut file, file_len),
    }
}

fn validate_slice_start_boundary(byte_offset: usize, buffer: &[u8]) -> std::io::Result<()> {
    if byte_offset > 0
        && buffer
            .first()
            .is_some_and(|byte| byte & 0b1100_0000 == 0b1000_0000)
    {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "byte_offset is not on a UTF-8 boundary",
        ));
    }
    Ok(())
}

fn build_tool_result_slice(
    artifact_id: &str,
    total_bytes: usize,
    byte_offset: usize,
    buffer: Vec<u8>,
) -> std::io::Result<ToolResultArtifactSlice> {
    let content = match String::from_utf8(buffer) {
        Ok(content) => content,
        Err(error) if error.utf8_error().error_len().is_none() => {
            let valid_up_to = error.utf8_error().valid_up_to();
            let mut bytes = error.into_bytes();
            bytes.truncate(valid_up_to);
            String::from_utf8(bytes).map_err(|utf8_error| {
                std::io::Error::new(
                    ErrorKind::InvalidData,
                    format!("invalid UTF-8 artifact: {utf8_error}"),
                )
            })?
        },
        Err(error) => {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                format!(
                    "tool result artifact contains invalid UTF-8: {}",
                    error.utf8_error()
                ),
            ));
        },
    };
    let valid_bytes = content.len();
    let next_byte_offset = byte_offset + valid_bytes;
    Ok(ToolResultArtifactSlice {
        artifact_id: artifact_id.to_owned(),
        bytes: total_bytes,
        byte_offset,
        returned_bytes: valid_bytes,
        next_byte_offset: (next_byte_offset < total_bytes).then_some(next_byte_offset),
        has_more: next_byte_offset < total_bytes,
        content,
    })
}

fn validate_slice_request(
    bytes: usize,
    known_boundary: bool,
    byte_offset: usize,
    max_bytes: usize,
) -> std::io::Result<()> {
    if max_bytes < 4 {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "max_bytes must be at least 4",
        ));
    }
    if byte_offset > bytes {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "byte_offset exceeds the artifact length",
        ));
    }
    if !known_boundary {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "byte_offset is not on a UTF-8 boundary",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artifact_ids_are_opaque_deterministic_and_strictly_validated() {
        let first = tool_result_artifact_id("shell/../../bad", "../call", 0);
        let retry = tool_result_artifact_id("shell/../../bad", "../call", 0);
        let collision = tool_result_artifact_id("shell/../../bad", "../call", 1);

        assert_eq!(first, retry);
        assert_ne!(first, collision);
        assert!(!first.contains("shell"));
        assert!(!first.contains("call"));
        assert!(validate_tool_result_artifact_id(&first).is_ok());
        assert!(validate_tool_result_artifact_id(&collision).is_ok());
        for invalid in [
            "../result.txt",
            "shell-call.txt",
            "result-ABC.txt",
            "result-.txt",
        ] {
            assert!(
                validate_tool_result_artifact_id(invalid).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn writing_same_result_reuses_file_and_collision_uses_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let input = ToolResultArtifactInput {
            call_id: "call-1".into(),
            tool_name: "shell".into(),
            content: "a界bcdef".into(),
        };

        let first = write_tool_result_file(dir.path(), &input).unwrap();
        let second = write_tool_result_file(dir.path(), &input).unwrap();
        assert_eq!(first.artifact_id, second.artifact_id);

        let changed = ToolResultArtifactInput {
            content: "changed".into(),
            ..input
        };
        let third = write_tool_result_file(dir.path(), &changed).unwrap();
        assert_ne!(first.artifact_id, third.artifact_id);

        let first_path = dir.path().join(&first.artifact_id);
        let third_path = dir.path().join(&third.artifact_id);
        assert_eq!(std::fs::read_to_string(&first_path).unwrap(), "a界bcdef");
        assert_eq!(std::fs::read_to_string(&third_path).unwrap(), "changed");
        assert!(
            std::fs::read_dir(dir.path()).unwrap().all(|entry| !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with('.')),
            "successful writes must not leave temporary files"
        );

        let page = read_tool_result_file(&first_path, &first.artifact_id, 1, 4).unwrap();
        assert_eq!(page.content, "界b");
        assert_eq!(page.next_byte_offset, Some(5));
        assert!(read_tool_result_file(&first_path, &first.artifact_id, 2, 4).is_err());
    }

    #[test]
    fn large_tool_results_compress_to_zstd_dedup_and_stream_slice_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let line = "log entry: 界 repeated payload line 0123456789\n";
        let large_text = line.repeat((TOOL_RESULT_COMPRESS_THRESHOLD_BYTES / line.len()) + 32);
        let input = ToolResultArtifactInput {
            call_id: "call-big".into(),
            tool_name: "shell".into(),
            content: large_text.clone(),
        };

        let first = write_tool_result_file(dir.path(), &input).unwrap();
        assert!(first.artifact_id.ends_with(".txt.zst"));
        assert!(validate_tool_result_artifact_id(&first.artifact_id).is_ok());
        assert_eq!(first.bytes, large_text.len());

        let disk_len = fs::metadata(dir.path().join(&first.artifact_id))
            .unwrap()
            .len() as usize;
        assert!(
            disk_len < large_text.len() / 5,
            "expected strong zstd compression on repetitive text ({disk_len} vs {})",
            large_text.len()
        );

        // Retrying the identical large payload reuses the same compressed artifact.
        let retry = write_tool_result_file(dir.path(), &input).unwrap();
        assert_eq!(retry, first);

        // Distinct large payload with same (tool, call) gets suffix -1.txt.zst.
        let collision = write_tool_result_file(
            dir.path(),
            &ToolResultArtifactInput {
                content: format!("{large_text}tail"),
                ..input
            },
        )
        .unwrap();
        assert_ne!(collision.artifact_id, first.artifact_id);
        assert!(collision.artifact_id.ends_with("-1.txt.zst"));

        // Stream-slice the full compressed file in small pages and verify exact reconstruction.
        let zst_path = dir.path().join(&first.artifact_id);
        let mut rebuilt = String::new();
        let mut offset = 0usize;
        loop {
            let page = read_tool_result_file(&zst_path, &first.artifact_id, offset, 2048).unwrap();
            assert_eq!(page.bytes, large_text.len());
            rebuilt.push_str(&page.content);
            match page.next_byte_offset {
                Some(next) => offset = next,
                None => {
                    assert!(!page.has_more);
                    break;
                },
            }
        }
        assert_eq!(rebuilt, large_text);

        // Reject mid-UTF-8-char offset inside compressed artifact.
        let cjk_offset = large_text.find('界').unwrap();
        assert!(read_tool_result_file(&zst_path, &first.artifact_id, cjk_offset + 1, 64).is_err());

        // Newly written compressed artifacts carry exact pledged frame content size.
        assert_eq!(
            read_zstd_pledged_size(&zst_path).unwrap(),
            Some(large_text.len() as u64)
        );
    }

    #[test]
    fn truncated_and_unpledged_zstd_artifacts_return_invalid_data() {
        let dir = tempfile::tempdir().unwrap();

        let unpledged_id = tool_result_artifact_id_for_format("shell", "call-unpledged", 0, true);
        let unpledged_path = dir.path().join(&unpledged_id);
        let payload = "unpledged-zstd-line-0123456789\n".repeat(1024);
        {
            let mut file = File::create(&unpledged_path).unwrap();
            let mut encoder =
                zstd::stream::write::Encoder::new(&mut file, ZSTD_COMPRESSION_LEVEL).unwrap();
            encoder.write_all(payload.as_bytes()).unwrap();
            encoder.finish().unwrap();
        }
        assert_eq!(read_zstd_pledged_size(&unpledged_path).unwrap(), None);
        assert_eq!(
            read_tool_result_file(&unpledged_path, &unpledged_id, 0, 64)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidData
        );

        let trunc_id = tool_result_artifact_id_for_format("shell", "call-trunc", 0, true);
        let trunc_path = dir.path().join(&trunc_id);
        let payload = "truncated-frame-line-0123456789\n".repeat(1200);
        {
            let mut file = File::create(&trunc_path).unwrap();
            let mut encoder =
                zstd::stream::write::Encoder::new(&mut file, ZSTD_COMPRESSION_LEVEL).unwrap();
            encoder
                .set_pledged_src_size(Some(payload.len() as u64))
                .unwrap();
            encoder.write_all(payload.as_bytes()).unwrap();
            encoder.finish().unwrap();
        }
        let disk_len = fs::metadata(&trunc_path).unwrap().len();
        let truncated_file = fs::OpenOptions::new()
            .write(true)
            .open(&trunc_path)
            .unwrap();
        truncated_file.set_len(disk_len - 8).unwrap();

        assert_eq!(read_zstd_pledged_size(&trunc_path).unwrap(), None);
        assert_eq!(
            read_tool_result_file(&trunc_path, &trunc_id, 0, 64)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidData
        );
    }

    #[test]
    fn existing_artifact_matches_propagates_io_errors_and_handles_corrupt_zstd_collision() {
        let dir = tempfile::tempdir().unwrap();
        let payload = "large payload line 0123456789\n".repeat(1024);
        let input = ToolResultArtifactInput {
            call_id: "call-io-err".into(),
            tool_name: "shell".into(),
            content: payload.clone(),
        };
        let suffix0 = tool_result_artifact_id_for_format(&input.tool_name, &input.call_id, 0, true);
        let suffix0_path = dir.path().join(&suffix0);

        // Missing file surfaces NotFound rather than Ok(false).
        assert_eq!(
            existing_artifact_matches(&suffix0_path, payload.as_bytes(), true)
                .unwrap_err()
                .kind(),
            ErrorKind::NotFound
        );

        // A directory colliding with suffix-0 must fail immediately instead of spinning 1,000
        // retries.
        fs::create_dir(&suffix0_path).unwrap();
        assert!(existing_artifact_matches(&suffix0_path, payload.as_bytes(), true).is_err());
        assert!(write_tool_result_file(dir.path(), &input).is_err());
        let suffix1 = tool_result_artifact_id_for_format(&input.tool_name, &input.call_id, 1, true);
        assert!(!dir.path().join(&suffix1).exists());
        fs::remove_dir(&suffix0_path).unwrap();

        // Corrupt zstd bytes at suffix-0 are treated as content mismatch (Ok(false)), advancing to
        // -1.
        fs::write(&suffix0_path, b"not-valid-zstd-frame").unwrap();
        assert!(!existing_artifact_matches(&suffix0_path, payload.as_bytes(), true).unwrap());
        let written = write_tool_result_file(dir.path(), &input).unwrap();
        assert_eq!(written.artifact_id, suffix1);
    }

    #[test]
    fn multi_frame_seekable_zstd_slices_across_frame_boundaries_and_rejects_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let unit = "seekable-log-界-0123456789abcdef-payload-line\n";
        let payload = unit.repeat((SEEKABLE_FRAME_RAW_BYTES * 3 / unit.len()) + 17);
        assert!(payload.len() > SEEKABLE_FRAME_RAW_BYTES * 3);

        let input = ToolResultArtifactInput {
            call_id: "call-seekable".into(),
            tool_name: "shell".into(),
            content: payload.clone(),
        };
        let written = write_tool_result_file(dir.path(), &input).unwrap();
        assert!(written.artifact_id.ends_with(".txt.zst"));
        let zst_path = dir.path().join(&written.artifact_id);

        assert_eq!(
            read_zstd_pledged_size(&zst_path).unwrap(),
            Some(payload.len() as u64)
        );

        // Standard streaming zstd decoder reads seekable files seamlessly.
        let mut streamed = String::new();
        open_zstd_reader(&zst_path, MAX_DECOMPRESSED_TOOL_RESULT_BYTES)
            .unwrap()
            .read_to_string(&mut streamed)
            .unwrap();
        assert_eq!(streamed, payload);

        // Cross-frame-boundary random-access slices & full pagination match exactly.
        let mut rebuilt = String::new();
        let mut offset = 0usize;
        loop {
            let page =
                read_tool_result_file(&zst_path, &written.artifact_id, offset, 20_000).unwrap();
            assert_eq!(page.bytes, payload.len());
            rebuilt.push_str(&page.content);
            match page.next_byte_offset {
                Some(next) => offset = next,
                None => break,
            }
        }
        assert_eq!(rebuilt, payload);

        // Mid-UTF-8-char offset inside a later frame is rejected.
        let cjk_in_frame2 = payload[SEEKABLE_FRAME_RAW_BYTES..]
            .find('界')
            .map(|rel| SEEKABLE_FRAME_RAW_BYTES + rel)
            .unwrap();
        assert_eq!(
            read_tool_result_file(&zst_path, &written.artifact_id, cjk_in_frame2 + 1, 64)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput
        );

        // Retrying the identical seekable payload deduplicates cleanly.
        assert_eq!(write_tool_result_file(dir.path(), &input).unwrap(), written);

        // Truncating the seek table footer fails with InvalidData.
        let disk_len = fs::metadata(&zst_path).unwrap().len();
        fs::OpenOptions::new()
            .write(true)
            .open(&zst_path)
            .unwrap()
            .set_len(disk_len - 4)
            .unwrap();
        assert_eq!(read_zstd_pledged_size(&zst_path).unwrap(), None);
        assert_eq!(
            read_tool_result_file(&zst_path, &written.artifact_id, 0, 64)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidData
        );
    }

    #[test]
    fn large_legacy_single_frame_zstd_streams_slices_accurately() {
        let dir = tempfile::tempdir().unwrap();
        // Pseudo-random ASCII ensures compressed size exceeds SINGLE_FRAME_IN_MEMORY_LIMIT_BYTES.
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        let payload_len = SINGLE_FRAME_IN_MEMORY_LIMIT_BYTES + 128 * 1024;
        let mut payload = String::with_capacity(payload_len);
        for _ in 0..payload_len {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            payload.push((b'!' + ((state >> 33) % 94) as u8) as char);
        }

        let artifact_id = tool_result_artifact_id_for_format("shell", "legacy-big", 0, true);
        let zst_path = dir.path().join(&artifact_id);
        let mut file = File::create(&zst_path).unwrap();
        let mut encoder =
            zstd::stream::write::Encoder::new(&mut file, ZSTD_COMPRESSION_LEVEL).unwrap();
        encoder
            .set_pledged_src_size(Some(payload.len() as u64))
            .unwrap();
        encoder.write_all(payload.as_bytes()).unwrap();
        encoder.finish().unwrap();
        assert!(fs::metadata(&zst_path).unwrap().len() > SINGLE_FRAME_IN_MEMORY_LIMIT_BYTES as u64);

        let offset = SINGLE_FRAME_IN_MEMORY_LIMIT_BYTES + 1024;
        let slice = read_tool_result_file(&zst_path, &artifact_id, offset, 4096).unwrap();
        assert_eq!(slice.bytes, payload.len());
        assert_eq!(slice.content, &payload[offset..offset + 4096]);
    }
}
