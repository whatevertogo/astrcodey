//! Tool result artifact file helpers.

use std::{
    fs::{self, File},
    io::{ErrorKind, Read, Seek, SeekFrom, Write},
    path::{Component, Path},
};

use astrcode_core::tool::ToolResultArtifactSlice;
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

use crate::{
    ToolResultArtifactInput, ToolResultArtifactRef,
    durable_write::sync_directory,
    zstd_file::{ZSTD_COMPRESSION_LEVEL, is_zstd_path, open_zstd_reader},
};

/// 同一工具结果文件名碰撞时的最大尝试后缀数（磁盘与内存实现共享）。
pub(crate) const MAX_ARTIFACT_NAME_COLLISIONS: usize = 1000;
/// 工具结果超过该字节阈值时采用 zstd 压缩落盘（`.txt.zst`）；小文件保持明文 `.txt` 以便 O(1) seek。
pub(crate) const TOOL_RESULT_COMPRESS_THRESHOLD_BYTES: usize = 16 * 1024;
/// 单个压缩工具结果解压上限（防 zip bomb）。
const MAX_DECOMPRESSED_TOOL_RESULT_BYTES: u64 = 64 * 1024 * 1024;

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

fn tool_result_artifact_id_for_format(
    tool_name: &str,
    call_id: &str,
    suffix: usize,
    compressed: bool,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(tool_name.as_bytes());
    hasher.update([0]);
    hasher.update(call_id.as_bytes());
    let digest = astrcode_core::types::encode_lower_hex(&hasher.finalize());
    let ext = if compressed { "txt.zst" } else { "txt" };
    if suffix == 0 {
        format!("result-{digest}.{ext}")
    } else {
        format!("result-{digest}-{suffix}.{ext}")
    }
}

pub(crate) fn write_tool_result_file(
    dir: &Path,
    input: &ToolResultArtifactInput,
) -> std::io::Result<ToolResultArtifactRef> {
    std::fs::create_dir_all(dir)?;
    let content_bytes = input.content.as_bytes();
    let compressed = content_bytes.len() >= TOOL_RESULT_COMPRESS_THRESHOLD_BYTES;

    let mut temporary = NamedTempFile::new_in(dir)?;
    if compressed {
        let mut encoder =
            zstd::stream::write::Encoder::new(temporary.as_file_mut(), ZSTD_COMPRESSION_LEVEL)?;
        encoder.write_all(content_bytes)?;
        encoder.finish()?;
    } else {
        temporary.write_all(content_bytes)?;
    }
    temporary.as_file().sync_all()?;

    for suffix in 0..MAX_ARTIFACT_NAME_COLLISIONS {
        let file_name = tool_result_artifact_id_for_format(
            &input.tool_name,
            &input.call_id,
            suffix,
            compressed,
        );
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
                if existing_artifact_matches(&path, content_bytes, compressed)? {
                    std::fs::OpenOptions::new()
                        .write(true)
                        .open(&path)?
                        .sync_all()?;
                    sync_artifact_directories(dir)?;
                    return Ok(ToolResultArtifactRef {
                        bytes: content_bytes.len(),
                        artifact_id: file_name,
                    });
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

fn existing_artifact_matches(
    path: &Path,
    expected: &[u8],
    compressed: bool,
) -> std::io::Result<bool> {
    if !compressed {
        return Ok(
            fs::metadata(path)?.len() == expected.len() as u64 && fs::read(path)? == expected
        );
    }
    let mut reader = match open_zstd_reader(path, expected.len() as u64) {
        Ok(reader) => reader,
        Err(_) => return Ok(false),
    };
    let mut decoded = Vec::with_capacity(expected.len().min(64 * 1024));
    match reader.read_to_end(&mut decoded) {
        Ok(_) => Ok(decoded == expected),
        Err(error) if error.kind() == ErrorKind::InvalidData => Ok(false),
        Err(error) => Err(error),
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

/// 流式解压 `.txt.zst` 并按 `byte_offset..byte_offset+max_bytes` 切片，内存占用仅 O(max_bytes)。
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

    let mut reader = open_zstd_reader(path, MAX_DECOMPRESSED_TOOL_RESULT_BYTES)?;
    let mut scratch = [0u8; 16 * 1024];
    let mut total_bytes = 0usize;

    // 1. 跳过前 byte_offset 个解压字节。
    while total_bytes < byte_offset {
        let want = (byte_offset - total_bytes).min(scratch.len());
        let read = reader.read(&mut scratch[..want])?;
        if read == 0 {
            return Err(std::io::Error::new(
                ErrorKind::InvalidInput,
                "byte_offset exceeds the artifact length",
            ));
        }
        total_bytes = total_bytes.checked_add(read).ok_or_else(|| {
            std::io::Error::new(ErrorKind::InvalidData, "artifact length overflow")
        })?;
    }

    // 2. 捕获最多 max_bytes 个目标窗口字节。
    let mut buffer = Vec::with_capacity(max_bytes.min(64 * 1024));
    while buffer.len() < max_bytes {
        let want = (max_bytes - buffer.len()).min(scratch.len());
        let read = reader.read(&mut scratch[..want])?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&scratch[..read]);
        total_bytes = total_bytes.checked_add(read).ok_or_else(|| {
            std::io::Error::new(ErrorKind::InvalidData, "artifact length overflow")
        })?;
    }
    validate_slice_start_boundary(byte_offset, &buffer)?;

    // 3. 流式排空剩余字节以得到精确总长度，并触发 zstd 帧校验与 zip-bomb 上限检查。
    loop {
        let read = reader.read(&mut scratch)?;
        if read == 0 {
            break;
        }
        total_bytes = total_bytes.checked_add(read).ok_or_else(|| {
            std::io::Error::new(ErrorKind::InvalidData, "artifact length overflow")
        })?;
    }

    build_tool_result_slice(artifact_id, total_bytes, byte_offset, buffer)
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
    fn slices_text_and_reports_the_next_offset() {
        let slice = slice_tool_result_content("call.txt", "a界bcdef", 1, 4).unwrap();
        assert_eq!(slice.content, "界b");
        assert_eq!(slice.returned_bytes, 4);
        assert_eq!(slice.next_byte_offset, Some(5));
        assert!(slice.has_more);

        assert!(slice_tool_result_content("call.txt", "a界", 2, 4).is_err());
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
    }
}
