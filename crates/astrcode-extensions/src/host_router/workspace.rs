//! 工作区文件读写边界。

use std::{
    ffi::{OsStr, OsString},
    io::Read,
    path::{Component, Path, PathBuf},
};

use astrcode_core::{
    hostpaths::{
        has_sensitive_path_component, is_sensitive_path_component,
        pattern_explicitly_targets_sensitive_path,
    },
    tool::{FileObservation, FileObservationStore, access::ResourceAccess},
};
use astrcode_extension_sdk::{
    extension::{ExtensionCapability, ExtensionTasks},
    host::{
        HOST_WORKSPACE_GLOB_DEFAULT_MAX_MATCHES, HOST_WORKSPACE_GREP_DEFAULT_MAX_BYTES,
        HOST_WORKSPACE_GREP_DEFAULT_MAX_LINE_CHARS, HOST_WORKSPACE_GREP_DEFAULT_MAX_MATCHES,
        HOST_WORKSPACE_LIST_DEFAULT_LIMIT, HOST_WORKSPACE_MAX_DIFF_BYTES,
        HOST_WORKSPACE_MAX_FILE_BYTES, HOST_WORKSPACE_MAX_IMAGE_BYTES,
        HOST_WORKSPACE_MAX_TEXT_OUTPUT_BYTES, HostOperation, HostWorkspaceEditOutput,
        HostWorkspaceEditRequest, HostWorkspaceGlobOutput, HostWorkspaceGlobRequest,
        HostWorkspaceGrepContextLine, HostWorkspaceGrepEntry, HostWorkspaceGrepMode,
        HostWorkspaceGrepOutput, HostWorkspaceGrepRequest, HostWorkspaceListEntry,
        HostWorkspaceListOutput, HostWorkspaceListRequest, HostWorkspaceReadOutput,
        HostWorkspaceReadRequest, HostWorkspaceTextChange, HostWorkspaceTextEdit,
        HostWorkspaceWriteOutput, HostWorkspaceWriteRequest, analyze_unified_diff_paths,
        internal::{HostOperationGroup, operations},
    },
    hostpaths::write_file_atomic_bytes,
    wire::{ErrorPayload, WireErrorCode},
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use globset::{Glob, GlobMatcher};
use ignore::{DirEntry, WalkBuilder};
use regex::{Regex, RegexBuilder};
use sha2::{Digest, Sha256};
use similar::{ChangeTag, TextDiff};

use super::{
    HostPayload, InvokeContext, backend_unavailable, enforce_resource_lease, io_error,
    path::{
        canonicalize_host_path, canonicalize_workspace_path, validate_absolute_path_components,
        validate_relative_path_components,
    },
    route_ops, run_blocking_io, run_blocking_io_to_completion,
};

const MAX_WALK_ENTRIES: usize = 5_000;
const MAX_SEARCH_SCAN_BYTES: usize = 64 * 1024 * 1024;
const IGNORED_DIRECTORIES: &[&str] = &[".git", "node_modules"];
const SEARCH_VCS_DIRECTORIES: &[&str] = &[".git", ".svn", ".hg", ".bzr", ".jj", ".sl"];
const SEARCH_BUILD_DIRECTORIES: &[&str] = &[
    "target",
    "node_modules",
    "__pycache__",
    ".gradle",
    ".dart_tool",
    "Pods",
    ".swiftbuild",
];

pub(super) struct WorkspaceGroup {
    default_working_dir: Option<String>,
}

impl WorkspaceGroup {
    pub(super) fn new(default_working_dir: Option<String>) -> Self {
        Self {
            default_working_dir,
        }
    }

    pub(super) async fn invoke(
        &self,
        operation: HostOperation,
        input: HostPayload,
        context: &InvokeContext,
    ) -> Result<HostPayload, ErrorPayload> {
        let root = self.root(context.working_dir.as_deref())?.to_owned();
        // 敏感路径绕过只随已批准的 resource lease 生效,且必须显式声明
        // workspace_sensitive_paths capability。
        let allow_sensitive_paths = context.resource_lease.is_some()
            && context
                .declared_capabilities
                .contains(&ExtensionCapability::WorkspaceSensitivePaths);
        let check_lease = |accesses: &[ResourceAccess]| -> Result<(), ErrorPayload> {
            enforce_resource_lease(operation, context, accesses)
        };
        let workspace_path = |base: &str, path: &str| PathBuf::from(base).join(path);

        route_ops!(
            operation,
            input,
            HostOperationGroup::Workspace,
            WorkspaceApplyPatch => operations::WorkspaceApplyPatch => |request| async move {
                if context.resource_lease.is_some() {
                    let paths = analyze_unified_diff_paths(&request.patch).map_err(|error| {
                        ErrorPayload::new(WireErrorCode::InvalidInput, error.to_string())
                    })?;
                    let accesses = paths
                        .into_iter()
                        .flat_map(|paths| [paths.old_path, paths.new_path])
                        .flatten()
                        .map(|path| ResourceAccess::read_write_file(workspace_path(&root, &path)))
                        .collect::<Vec<_>>();
                    check_lease(&accesses)?;
                }
                let observations = context.file_observation_store.clone();
                run_persistent_workspace_request(
                    context.tasks.as_ref(),
                    "workspace-apply-patch",
                    operation,
                    request,
                    root,
                    move |root, request, name| {
                        super::workspace_patch::apply_patch_with_access(
                            root,
                            request,
                            name,
                            observations.as_ref(),
                            allow_sensitive_paths,
                        )
                    },
                )
                .await
            },
            WorkspaceRead => operations::WorkspaceRead => |request| async move {
                check_lease(&[ResourceAccess::read_file(workspace_path(&root, &request.path))])?;
                let observations = context.file_observation_store.clone();
                run_workspace_request(operation, request, root, move |root, request, name| {
                    read_with_access(
                        root,
                        request,
                        name,
                        observations.as_ref(),
                        allow_sensitive_paths,
                    )
                })
                .await
            },
            WorkspaceList => operations::WorkspaceList => |request| async move {
                check_lease(&[ResourceAccess::search_file(
                    workspace_path(&root, &request.path),
                    true,
                )])?;
                run_workspace_request(operation, request, root, move |root, request, name| {
                    list_with_access(root, request, name, allow_sensitive_paths)
                })
                .await
            },
            WorkspaceGrep => operations::WorkspaceGrep => |request| async move {
                check_lease(&[ResourceAccess::search_file(
                    workspace_path(&root, request.path.as_deref().unwrap_or(".")),
                    true,
                )])?;
                run_workspace_request(operation, request, root, move |root, request, name| {
                    grep_with_access(root, request, name, allow_sensitive_paths)
                })
                .await
            },
            WorkspaceGlob => operations::WorkspaceGlob => |request| async move {
                check_lease(&[ResourceAccess::search_file(
                    workspace_path(&root, request.root.as_deref().unwrap_or(".")),
                    true,
                )])?;
                run_workspace_request(operation, request, root, move |root, request, name| {
                    glob_with_access(root, request, name, allow_sensitive_paths)
                })
                .await
            },
            WorkspaceWrite => operations::WorkspaceWrite => |request| async move {
                check_lease(&[ResourceAccess::write_file(workspace_path(&root, &request.path))])?;
                let observations = context.file_observation_store.clone();
                run_persistent_workspace_request(
                    context.tasks.as_ref(),
                    "workspace-write",
                    operation,
                    request,
                    root,
                    move |root, request, name| {
                        write_with_access(
                            root,
                            request,
                            name,
                            observations.as_ref(),
                            allow_sensitive_paths,
                        )
                    },
                )
                .await
            },
            WorkspaceEdit => operations::WorkspaceEdit => |request| async move {
                check_lease(&[ResourceAccess::read_write_file(workspace_path(
                    &root,
                    &request.path,
                ))])?;
                let observations = context.file_observation_store.clone();
                run_persistent_workspace_request(
                    context.tasks.as_ref(),
                    "workspace-edit",
                    operation,
                    request,
                    root,
                    move |root, request, name| {
                        edit_with_access(
                            root,
                            request,
                            name,
                            observations.as_ref(),
                            allow_sensitive_paths,
                        )
                    },
                )
                .await
            },
        )
    }

    pub(super) fn has_root(&self, working_dir: Option<&str>) -> bool {
        working_dir.is_some() || self.default_working_dir.is_some()
    }

    fn root<'a>(&'a self, working_dir: Option<&'a str>) -> Result<&'a str, ErrorPayload> {
        working_dir
            .or(self.default_working_dir.as_deref())
            .ok_or_else(|| backend_unavailable("working_dir not set"))
    }
}

async fn run_workspace_request<Request, Output>(
    operation: HostOperation,
    request: Request,
    root: String,
    handler: impl FnOnce(&str, Request, &'static str) -> Result<Output, ErrorPayload> + Send + 'static,
) -> Result<Output, ErrorPayload>
where
    Request: Send + 'static,
    Output: Send + 'static,
{
    let name = operation.wire_name();
    run_blocking_io(move || handler(&root, request, name)).await
}

async fn run_persistent_workspace_request<Request, Output, F>(
    tasks: Option<&ExtensionTasks>,
    name: &'static str,
    operation: HostOperation,
    request: Request,
    root: String,
    handler: F,
) -> Result<Output, ErrorPayload>
where
    Request: Send + 'static,
    Output: Send + 'static,
    F: FnOnce(&str, Request, &'static str) -> Result<Output, ErrorPayload> + Send + 'static,
{
    let wire_name = operation.wire_name();
    run_blocking_io_to_completion(tasks, name, move || handler(&root, request, wire_name)).await
}

fn read_with_access(
    root: &str,
    request: HostWorkspaceReadRequest,
    capability: &'static str,
    observations: Option<&std::sync::Arc<dyn FileObservationStore>>,
    allow_sensitive_paths: bool,
) -> Result<HostWorkspaceReadOutput, ErrorPayload> {
    let relative_path = required_non_empty(&request.path, "path")?;
    enforce_sensitive_path(relative_path, allow_sensitive_paths)?;
    let path = resolve_existing_path(root, relative_path, capability)?;
    let metadata = std::fs::metadata(&path).map_err(io_error)?;
    if !metadata.is_file() {
        return Err(ErrorPayload::new(
            WireErrorCode::InvalidInput,
            format!("{capability} path must be a regular file"),
        ));
    }
    let max_bytes = request
        .max_bytes
        .unwrap_or(HOST_WORKSPACE_MAX_FILE_BYTES as u64);
    let paginated = request.line_offset > 0 || request.line_limit.is_some();
    if metadata.len() > max_bytes && !paginated {
        return Err(ErrorPayload::new(
            WireErrorCode::FileTooLarge,
            format!("file size {} exceeds max_bytes {max_bytes}", metadata.len()),
        ));
    }
    if let Some(media_type) = image_media_type(&path) {
        if metadata.len() > HOST_WORKSPACE_MAX_IMAGE_BYTES as u64 {
            return Err(ErrorPayload::new(
                WireErrorCode::FileTooLarge,
                format!(
                    "image size {} exceeds {HOST_WORKSPACE_MAX_IMAGE_BYTES} bytes",
                    metadata.len()
                ),
            ));
        }
        let data = read_bounded_file(&path, HOST_WORKSPACE_MAX_IMAGE_BYTES)
            .map_err(io_error)?
            .ok_or_else(|| {
                ErrorPayload::new(WireErrorCode::FileTooLarge, "image grew while being read")
            })?;
        remember_observation(observations, &path)?;
        return Ok(HostWorkspaceReadOutput::Image {
            media_type: media_type.into(),
            data_base64: BASE64.encode(&data),
            bytes: data.len(),
        });
    }
    if paginated && metadata.len() > max_bytes {
        let output_limit = usize::try_from(max_bytes)
            .unwrap_or(usize::MAX)
            .min(HOST_WORKSPACE_MAX_TEXT_OUTPUT_BYTES);
        let Some(page) =
            read_paginated_text(&path, request.line_offset, request.line_limit, output_limit)?
        else {
            return Ok(HostWorkspaceReadOutput::Binary {
                bytes: usize::try_from(metadata.len()).unwrap_or(usize::MAX),
            });
        };
        remember_observation(observations, &path)?;
        return Ok(HostWorkspaceReadOutput::Text {
            content: page.content,
            bytes: page.bytes,
            total_lines: page.total_lines,
            line_offset: request.line_offset.min(page.total_lines),
            returned_lines: page.returned_lines,
            has_more_lines: page.has_more_lines,
        });
    }
    let bytes = read_bounded_file(&path, max_bytes as usize)
        .map_err(io_error)?
        .ok_or_else(|| {
            ErrorPayload::new(
                WireErrorCode::FileTooLarge,
                format!("file size exceeds max_bytes {max_bytes}"),
            )
        })?;
    remember_observation(observations, &path)?;
    let byte_count = bytes.len();
    Ok(match String::from_utf8(bytes) {
        Ok(content) => {
            let (content, total_lines, line_offset, returned_lines, has_more_lines) =
                bounded_text_lines(
                    &content,
                    request.line_offset,
                    request.line_limit,
                    HOST_WORKSPACE_MAX_TEXT_OUTPUT_BYTES,
                )?;
            HostWorkspaceReadOutput::Text {
                content,
                bytes: byte_count,
                total_lines,
                line_offset,
                returned_lines,
                has_more_lines,
            }
        },
        Err(_) => HostWorkspaceReadOutput::Binary { bytes: byte_count },
    })
}

struct PaginatedText {
    content: String,
    bytes: usize,
    total_lines: usize,
    returned_lines: usize,
    has_more_lines: bool,
}

fn read_paginated_text(
    path: &Path,
    requested_offset: usize,
    line_limit: Option<usize>,
    max_output_bytes: usize,
) -> Result<Option<PaginatedText>, ErrorPayload> {
    let mut options = no_follow_options();
    options.read(true);
    let mut file = options.open(path).map_err(io_error)?;
    let mut buffer = [0_u8; 64 * 1024];
    let mut utf8_tail = Vec::new();
    let mut collector = PaginatedLineCollector::new(requested_offset, line_limit, max_output_bytes);
    let mut total_lines = 0usize;
    let mut bytes = 0usize;
    let mut line_has_bytes = false;

    loop {
        let read = file.read(&mut buffer).map_err(io_error)?;
        if read == 0 {
            break;
        }
        bytes = bytes.saturating_add(read);
        if !validate_utf8_chunk(&mut utf8_tail, &buffer[..read]) {
            return Ok(None);
        }
        for byte in &buffer[..read] {
            if *byte == b'\n' {
                collector.finish_line(total_lines)?;
                total_lines = total_lines.saturating_add(1);
                line_has_bytes = false;
            } else {
                line_has_bytes = true;
                collector.push_byte(total_lines, *byte)?;
            }
        }
    }
    if !utf8_tail.is_empty() {
        return Ok(None);
    }
    if line_has_bytes {
        collector.finish_line(total_lines)?;
        total_lines = total_lines.saturating_add(1);
    }
    let line_offset = requested_offset.min(total_lines);
    let content = String::from_utf8(collector.output)
        .map_err(|error| io_error(std::io::Error::new(std::io::ErrorKind::InvalidData, error)))?;
    Ok(Some(PaginatedText {
        content,
        bytes,
        total_lines,
        returned_lines: collector.returned_lines,
        has_more_lines: line_offset.saturating_add(collector.returned_lines) < total_lines,
    }))
}

struct PaginatedLineCollector {
    output: Vec<u8>,
    selected_line: Vec<u8>,
    returned_lines: usize,
    output_full: bool,
    requested_offset: usize,
    line_limit: usize,
    max_output_bytes: usize,
}

impl PaginatedLineCollector {
    fn new(requested_offset: usize, line_limit: Option<usize>, max_output_bytes: usize) -> Self {
        Self {
            output: Vec::new(),
            selected_line: Vec::new(),
            returned_lines: 0,
            output_full: false,
            requested_offset,
            line_limit: line_limit.unwrap_or(usize::MAX),
            max_output_bytes,
        }
    }

    fn is_in_window(&self, line_index: usize) -> bool {
        line_index >= self.requested_offset
            && line_index < self.requested_offset.saturating_add(self.line_limit)
    }

    fn push_byte(&mut self, line_index: usize, byte: u8) -> Result<(), ErrorPayload> {
        if !self.output_full && self.is_in_window(line_index) {
            self.selected_line.push(byte);
            if self.selected_line.len() > self.max_output_bytes {
                if self.returned_lines == 0 {
                    return Err(line_too_large(line_index, self.max_output_bytes));
                }
                self.selected_line.clear();
                self.output_full = true;
            }
        }
        Ok(())
    }

    fn finish_line(&mut self, line_index: usize) -> Result<(), ErrorPayload> {
        if !self.is_in_window(line_index) || self.output_full {
            self.selected_line.clear();
            return Ok(());
        }
        if self.selected_line.last() == Some(&b'\r') {
            self.selected_line.pop();
        }
        let separator_bytes = usize::from(self.returned_lines > 0);
        if self
            .output
            .len()
            .saturating_add(separator_bytes)
            .saturating_add(self.selected_line.len())
            > self.max_output_bytes
        {
            if self.output.is_empty() {
                return Err(line_too_large(line_index, self.max_output_bytes));
            }
            self.output_full = true;
            self.selected_line.clear();
            return Ok(());
        }
        if self.returned_lines > 0 {
            self.output.push(b'\n');
        }
        self.output.append(&mut self.selected_line);
        self.returned_lines = self.returned_lines.saturating_add(1);
        Ok(())
    }
}

fn line_too_large(line_index: usize, max_output_bytes: usize) -> ErrorPayload {
    ErrorPayload::new(
        WireErrorCode::FileTooLarge,
        format!(
            "line {} exceeds the {max_output_bytes}-byte workspace read output limit",
            line_index + 1
        ),
    )
    .with_hint("use grep or a process tool to inspect an exceptionally long line")
}

fn validate_utf8_chunk(incomplete: &mut Vec<u8>, chunk: &[u8]) -> bool {
    if incomplete.is_empty() {
        return match std::str::from_utf8(chunk) {
            Ok(_) => true,
            Err(error) if error.error_len().is_none() => {
                incomplete.extend_from_slice(&chunk[error.valid_up_to()..]);
                true
            },
            Err(_) => false,
        };
    }
    incomplete.extend_from_slice(chunk);
    match std::str::from_utf8(incomplete) {
        Ok(_) => {
            incomplete.clear();
            true
        },
        Err(error) if error.error_len().is_none() => {
            let valid = error.valid_up_to();
            if valid > 0 {
                incomplete.drain(..valid);
            }
            true
        },
        Err(_) => false,
    }
}

fn bounded_text_lines(
    content: &str,
    requested_offset: usize,
    line_limit: Option<usize>,
    max_output_bytes: usize,
) -> Result<(String, usize, usize, usize, bool), ErrorPayload> {
    let total_lines = content.lines().count();
    let line_offset = requested_offset.min(total_lines);
    let line_limit = line_limit.unwrap_or(usize::MAX);
    let mut output = String::new();
    let mut returned_lines = 0usize;
    for line in content.lines().skip(line_offset).take(line_limit) {
        let separator_bytes = usize::from(!output.is_empty());
        if output
            .len()
            .saturating_add(separator_bytes)
            .saturating_add(line.len())
            > max_output_bytes
        {
            if output.is_empty() {
                return Err(line_too_large(line_offset, max_output_bytes));
            }
            break;
        }
        if !output.is_empty() {
            output.push('\n');
        }
        output.push_str(line);
        returned_lines += 1;
    }
    let has_more_lines = line_offset.saturating_add(returned_lines) < total_lines;
    Ok((
        output,
        total_lines,
        line_offset,
        returned_lines,
        has_more_lines,
    ))
}

fn image_media_type(path: &Path) -> Option<&'static str> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    match extension.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "ico" => Some("image/x-icon"),
        "bmp" => Some("image/bmp"),
        _ => None,
    }
}

fn list_with_access(
    root: &str,
    request: HostWorkspaceListRequest,
    capability: &'static str,
    approved_sensitive_access: bool,
) -> Result<HostWorkspaceListOutput, ErrorPayload> {
    let relative_path = request.path.as_str();
    let allow_sensitive_paths = approved_sensitive_access && is_sensitive_path(relative_path);
    enforce_sensitive_path(relative_path, allow_sensitive_paths)?;
    let path = resolve_existing_path(root, relative_path, capability)?;
    if !path.is_dir() {
        return Err(ErrorPayload::new(
            WireErrorCode::InvalidInput,
            format!("{capability} path must be a directory"),
        ));
    }
    let depth = request.depth;
    let limit = request.limit.unwrap_or(HOST_WORKSPACE_LIST_DEFAULT_LIMIT);
    let canonical_root = canonical_root(root)?;
    let filter_root = canonical_root.clone();
    let mut entries = Vec::new();
    let mut scanned = 0usize;
    let mut truncated = false;
    let mut walker = WalkBuilder::new(&path);
    walker
        .hidden(false)
        .git_ignore(false)
        .git_exclude(false)
        .git_global(false)
        .ignore(false)
        .parents(false)
        .require_git(false)
        .follow_links(false)
        .max_depth(Some(depth))
        .filter_entry(move |entry| traversable_entry(&filter_root, entry, allow_sensitive_paths));
    for entry in walker.build() {
        let entry = entry.map_err(io_error)?;
        if entry.depth() == 0 {
            continue;
        }
        scanned += 1;
        if scanned > MAX_WALK_ENTRIES || entries.len() >= limit {
            truncated = true;
            break;
        }
        let file_type = entry.file_type();
        let kind = if file_type.is_some_and(|kind| kind.is_dir()) {
            "directory"
        } else if file_type.is_some_and(|kind| kind.is_file()) {
            "file"
        } else if file_type.is_some_and(|kind| kind.is_symlink()) {
            "symlink"
        } else {
            "other"
        };
        let bytes = file_type
            .is_some_and(|kind| kind.is_file())
            .then(|| entry.metadata().ok().map(|metadata| metadata.len()))
            .flatten();
        entries.push(HostWorkspaceListEntry {
            name: entry.file_name().to_string_lossy().into_owned(),
            path: relative_path_string(&canonical_root, entry.path()),
            kind: kind.into(),
            bytes,
        });
    }
    entries.sort_by(|left, right| left.path.cmp(&right.path));
    let returned_entries = entries.len();
    Ok(HostWorkspaceListOutput {
        path: relative_path_string(&canonical_root, &path),
        entries,
        returned_entries,
        truncated,
    })
}

fn grep_with_access(
    root: &str,
    request: HostWorkspaceGrepRequest,
    capability: &'static str,
    approved_sensitive_access: bool,
) -> Result<HostWorkspaceGrepOutput, ErrorPayload> {
    let pattern = required_non_empty(&request.pattern, "pattern")?;
    let regex = RegexBuilder::new(pattern)
        .multi_line(request.multiline)
        .dot_matches_new_line(request.multiline)
        .build()
        .map_err(|error| {
            ErrorPayload::new(
                WireErrorCode::InvalidInput,
                format!("invalid regex: {error}"),
            )
        })?;
    let path_filters = compile_path_filters(&request.path_filters)?;
    let relative_path = request.path.as_deref().unwrap_or(".");
    let allow_sensitive_paths = approved_sensitive_access
        && (is_sensitive_path(relative_path)
            || request
                .path_filters
                .iter()
                .any(|filter| pattern_explicitly_targets_sensitive_path(filter)));
    enforce_sensitive_path(relative_path, allow_sensitive_paths)?;
    let search_root = resolve_existing_path(root, relative_path, capability)?;
    let canonical_root = canonical_root(root)?;
    let max_matches = request
        .max_matches
        .unwrap_or(HOST_WORKSPACE_GREP_DEFAULT_MAX_MATCHES);
    let max_bytes = request
        .max_bytes
        .unwrap_or(HOST_WORKSPACE_GREP_DEFAULT_MAX_BYTES);
    let max_line_chars = request
        .max_line_chars
        .unwrap_or(HOST_WORKSPACE_GREP_DEFAULT_MAX_LINE_CHARS);
    let offset = request.offset;
    let searchable = searchable_files_with_limit(
        &canonical_root,
        &search_root,
        MAX_WALK_ENTRIES,
        request.recursive,
        &path_filters,
        allow_sensitive_paths,
    )?;
    let mut entries = Vec::new();
    let mut output_bytes = 0usize;
    let mut output_truncated = false;
    let mut scanned_bytes = 0usize;
    let mut scan_truncated = false;
    let mut skipped_files = 0usize;
    let mut logical_entries = 0usize;
    'files: for path in searchable.files {
        let content = match read_bounded_file(&path, HOST_WORKSPACE_MAX_FILE_BYTES) {
            Ok(Some(content)) => content,
            Ok(None) => {
                skipped_files += 1;
                scan_truncated = true;
                continue;
            },
            Err(_) => {
                skipped_files += 1;
                continue;
            },
        };
        if scanned_bytes.saturating_add(content.len()) > MAX_SEARCH_SCAN_BYTES {
            scan_truncated = true;
            break;
        }
        scanned_bytes += content.len();
        let Ok(content) = String::from_utf8(content) else {
            skipped_files += 1;
            continue;
        };
        let relative = relative_path_string(&canonical_root, &path);
        let file_entries = grep_file_entries(&relative, &content, &regex, &request, max_line_chars);
        for entry in file_entries {
            if logical_entries < offset {
                logical_entries += 1;
                continue;
            }
            let entry_bytes = grep_entry_bytes(&entry);
            if entries.len() >= max_matches || output_bytes.saturating_add(entry_bytes) > max_bytes
            {
                if entries.is_empty() && entry_bytes > max_bytes {
                    return Err(ErrorPayload::new(
                        WireErrorCode::InvalidInput,
                        format!(
                            "one search result requires {entry_bytes} bytes, exceeding max_bytes \
                             {max_bytes}"
                        ),
                    )
                    .with_hint("increase max_bytes or reduce context and max_line_chars"));
                }
                output_truncated = true;
                break 'files;
            }
            logical_entries += 1;
            output_bytes = output_bytes.saturating_add(entry_bytes);
            entries.push(entry);
        }
    }
    Ok(HostWorkspaceGrepOutput {
        pattern: pattern.to_owned(),
        root: relative_path_string(&canonical_root, &search_root),
        entries,
        has_more: output_truncated,
        scan_truncated: searchable.truncated || scan_truncated,
        skipped_files,
    })
}

fn compile_path_filters(filters: &[String]) -> Result<Vec<GlobMatcher>, ErrorPayload> {
    filters
        .iter()
        .map(|filter| {
            let filter = required_non_empty(filter, "path filter")?;
            Glob::new(filter)
                .map(|pattern| pattern.compile_matcher())
                .map_err(|error| {
                    ErrorPayload::new(
                        WireErrorCode::InvalidInput,
                        format!("invalid path filter {filter:?}: {error}"),
                    )
                })
        })
        .collect()
}

fn grep_file_entries(
    path: &str,
    content: &str,
    regex: &Regex,
    request: &HostWorkspaceGrepRequest,
    max_line_chars: usize,
) -> Vec<HostWorkspaceGrepEntry> {
    if request.multiline {
        if !regex.is_match(content) {
            return Vec::new();
        }
        return match request.mode {
            HostWorkspaceGrepMode::FilesWithMatches => {
                vec![HostWorkspaceGrepEntry::File { path: path.into() }]
            },
            HostWorkspaceGrepMode::Count => {
                let matching_lines = multiline_matches(content, regex);
                vec![HostWorkspaceGrepEntry::Count {
                    path: path.into(),
                    count: matching_lines.len(),
                }]
            },
            HostWorkspaceGrepMode::Content => {
                let matching_lines = multiline_matches(content, regex);
                let lines = content.lines().collect::<Vec<_>>();
                matching_lines
                    .into_iter()
                    .map(|(start, end)| {
                        let matched = lines
                            .get(start..=end.min(lines.len().saturating_sub(1)))
                            .unwrap_or_default()
                            .join("\n");
                        let (line, line_truncated) = truncate_chars(&matched, max_line_chars);
                        HostWorkspaceGrepEntry::Content {
                            path: path.into(),
                            line_number: start + 1,
                            line,
                            line_truncated,
                            before_context: context_lines(
                                &lines,
                                start.saturating_sub(request.before_context),
                                start,
                                max_line_chars,
                            ),
                            after_context: context_lines(
                                &lines,
                                (end + 1).min(lines.len()),
                                (end + 1)
                                    .saturating_add(request.after_context)
                                    .min(lines.len()),
                                max_line_chars,
                            ),
                        }
                    })
                    .collect()
            },
        };
    }

    match request.mode {
        HostWorkspaceGrepMode::FilesWithMatches => {
            if content.lines().any(|line| regex.is_match(line)) {
                vec![HostWorkspaceGrepEntry::File { path: path.into() }]
            } else {
                Vec::new()
            }
        },
        HostWorkspaceGrepMode::Count => {
            let count = content.lines().filter(|line| regex.is_match(line)).count();
            if count == 0 {
                Vec::new()
            } else {
                vec![HostWorkspaceGrepEntry::Count {
                    path: path.into(),
                    count,
                }]
            }
        },
        HostWorkspaceGrepMode::Content => {
            if request.before_context == 0 && request.after_context == 0 {
                return content
                    .lines()
                    .enumerate()
                    .filter(|(_, line)| regex.is_match(line))
                    .map(|(index, line)| {
                        let (line, line_truncated) = truncate_chars(line, max_line_chars);
                        HostWorkspaceGrepEntry::Content {
                            path: path.into(),
                            line_number: index + 1,
                            line,
                            line_truncated,
                            before_context: Vec::new(),
                            after_context: Vec::new(),
                        }
                    })
                    .collect();
            }
            let matching_indices: Vec<usize> = content
                .lines()
                .enumerate()
                .filter_map(|(index, line)| regex.is_match(line).then_some(index))
                .collect();
            if matching_indices.is_empty() {
                return Vec::new();
            }
            let lines = content.lines().collect::<Vec<_>>();
            matching_indices
                .into_iter()
                .map(|index| {
                    let (line, line_truncated) = truncate_chars(lines[index], max_line_chars);
                    HostWorkspaceGrepEntry::Content {
                        path: path.into(),
                        line_number: index + 1,
                        line,
                        line_truncated,
                        before_context: context_lines(
                            &lines,
                            index.saturating_sub(request.before_context),
                            index,
                            max_line_chars,
                        ),
                        after_context: context_lines(
                            &lines,
                            (index + 1).min(lines.len()),
                            (index + 1)
                                .saturating_add(request.after_context)
                                .min(lines.len()),
                            max_line_chars,
                        ),
                    }
                })
                .collect()
        },
    }
}

fn multiline_matches(content: &str, regex: &Regex) -> Vec<(usize, usize)> {
    let mut line_starts = vec![0usize];
    line_starts.extend(
        content
            .bytes()
            .enumerate()
            .filter_map(|(index, byte)| (byte == b'\n').then_some(index + 1)),
    );
    regex
        .find_iter(content)
        .map(|matched| {
            let start = line_starts.partition_point(|offset| *offset <= matched.start()) - 1;
            let end_byte = matched.end().saturating_sub(1).max(matched.start());
            let end = line_starts.partition_point(|offset| *offset <= end_byte) - 1;
            (start, end)
        })
        .collect()
}

fn context_lines(
    lines: &[&str],
    start: usize,
    end: usize,
    max_line_chars: usize,
) -> Vec<HostWorkspaceGrepContextLine> {
    lines[start..end]
        .iter()
        .enumerate()
        .map(|(index, line)| {
            let (line, line_truncated) = truncate_chars(line, max_line_chars);
            HostWorkspaceGrepContextLine {
                line_number: start + index + 1,
                line,
                line_truncated,
            }
        })
        .collect()
}

fn grep_entry_bytes(entry: &HostWorkspaceGrepEntry) -> usize {
    match entry {
        HostWorkspaceGrepEntry::Content {
            path,
            line,
            before_context,
            after_context,
            ..
        } => path.len().saturating_add(line.len()).saturating_add(
            before_context
                .iter()
                .chain(after_context)
                .map(|context| context.line.len())
                .sum::<usize>(),
        ),
        HostWorkspaceGrepEntry::File { path } => path.len(),
        HostWorkspaceGrepEntry::Count { path, .. } => path.len().saturating_add(20),
    }
}

fn glob_with_access(
    root: &str,
    request: HostWorkspaceGlobRequest,
    capability: &'static str,
    approved_sensitive_access: bool,
) -> Result<HostWorkspaceGlobOutput, ErrorPayload> {
    let pattern = required_non_empty(&request.pattern, "pattern")?;
    if Path::new(pattern).is_absolute() {
        return Err(ErrorPayload::new(
            WireErrorCode::PermissionDenied,
            "glob pattern must be relative to the workspace",
        ));
    }
    let matcher = Glob::new(pattern)
        .map_err(|error| ErrorPayload::new(WireErrorCode::InvalidInput, error.to_string()))?
        .compile_matcher();
    let relative_root = request.root.as_deref().unwrap_or(".");
    let allow_sensitive_paths = approved_sensitive_access
        && (is_sensitive_path(relative_root) || pattern_explicitly_targets_sensitive_path(pattern));
    if is_overly_broad_glob(pattern, relative_root) {
        return Err(ErrorPayload::new(
            WireErrorCode::InvalidInput,
            format!(
                "Use {} to inspect workspace structure; {capability} is for targeted file \
                 discovery (for example **/*.rs or crates/astrcode-core/**)",
                HostOperation::WorkspaceList.wire_name(),
            ),
        ));
    }
    enforce_sensitive_path(relative_root, allow_sensitive_paths)?;
    let search_root = resolve_existing_path(root, relative_root, capability)?;
    if !search_root.is_dir() {
        return Err(ErrorPayload::new(
            WireErrorCode::InvalidInput,
            format!("{capability} root must be a directory"),
        ));
    }
    let canonical_root = canonical_root(root)?;
    let max_matches = request
        .max_matches
        .unwrap_or(HOST_WORKSPACE_GLOB_DEFAULT_MAX_MATCHES);
    let offset = request.offset;
    let include_hidden = request.include_hidden;
    let include_directories = request.include_directories;
    let mut matching_paths = Vec::new();
    let mut scanned = 0usize;
    let mut walk_truncated = false;
    let walker = workspace_search_walker(
        &canonical_root,
        &search_root,
        include_hidden,
        request.respect_gitignore,
        allow_sensitive_paths,
    );
    for entry in walker.build().skip(1) {
        let entry = entry.map_err(|error| io_error(std::io::Error::other(error)))?;
        scanned += 1;
        if scanned > MAX_WALK_ENTRIES {
            walk_truncated = true;
            break;
        }
        let relative_to_search = entry
            .path()
            .strip_prefix(&search_root)
            .unwrap_or(entry.path());
        let file_type = entry.file_type();
        if (file_type.is_some_and(|kind| kind.is_file())
            || (include_directories && file_type.is_some_and(|kind| kind.is_dir())))
            && matcher.is_match(relative_to_search)
        {
            let mut path = relative_path_string(&canonical_root, entry.path());
            if file_type.is_some_and(|kind| kind.is_dir()) {
                path.push('/');
            }
            matching_paths.push(path);
        }
    }
    matching_paths.sort();
    let total_matches = (!walk_truncated).then_some(matching_paths.len());
    let has_more = offset.saturating_add(max_matches) < matching_paths.len();
    let search_root_rel = relative_path_string(&canonical_root, &search_root);
    let mut paths: Vec<String> = if matching_paths.len() > max_matches {
        order_paths_balanced(matching_paths, &search_root_rel)
            .into_iter()
            .skip(offset)
            .take(max_matches)
            .collect()
    } else {
        matching_paths
            .into_iter()
            .skip(offset)
            .take(max_matches)
            .collect()
    };
    paths.sort();
    Ok(HostWorkspaceGlobOutput {
        pattern: pattern.to_owned(),
        root: search_root_rel,
        paths,
        total_matches,
        has_more,
        scan_truncated: walk_truncated,
    })
}

/// Orders sorted paths round-robin across distinguishing directory buckets so truncated pages
/// show workspace breadth rather than exhausting the budget inside one deep subdirectory.
fn order_paths_balanced(paths: Vec<String>, search_root_rel: &str) -> Vec<String> {
    if paths.len() <= 1 {
        return paths;
    }
    let root_prefix = if search_root_rel == "." || search_root_rel.is_empty() {
        ""
    } else {
        search_root_rel
    };
    fn relative_segments<'a>(path: &'a str, root_prefix: &str) -> Vec<&'a str> {
        let stripped = if !root_prefix.is_empty() {
            path.strip_prefix(root_prefix)
                .and_then(|rest| rest.strip_prefix('/'))
                .unwrap_or(path)
        } else {
            path
        };
        stripped
            .trim_end_matches('/')
            .split('/')
            .filter(|segment| !segment.is_empty())
            .collect()
    }

    // Walk down shared single-prefix directory segments (e.g. `crates/<crate>/...`) so workspaces
    // where all matches live under one root directory still distribute fairly across subtrees.
    let mut bucket_depth = 0usize;
    let max_depth = paths
        .iter()
        .map(|path| relative_segments(path, root_prefix).len().saturating_sub(1))
        .max()
        .unwrap_or(0);
    while bucket_depth < max_depth {
        let mut distinct = std::collections::BTreeSet::new();
        for path in &paths {
            let segs = relative_segments(path, root_prefix);
            let key = segs.get(bucket_depth).copied().unwrap_or("");
            distinct.insert(key);
            if distinct.len() > 1 {
                break;
            }
        }
        if distinct.len() > 1 {
            break;
        }
        bucket_depth += 1;
    }

    let mut buckets: std::collections::BTreeMap<String, std::collections::VecDeque<String>> =
        std::collections::BTreeMap::new();
    for path in paths {
        let segs = relative_segments(&path, root_prefix);
        let key = if segs.len() > bucket_depth + 1 {
            segs[..=bucket_depth].join("/")
        } else {
            String::new()
        };
        buckets.entry(key).or_default().push_back(path);
    }

    if buckets.len() <= 1 {
        return buckets
            .into_values()
            .flat_map(std::collections::VecDeque::into_iter)
            .collect();
    }

    let mut queues: Vec<std::collections::VecDeque<String>> = buckets.into_values().collect();
    let total: usize = queues.iter().map(std::collections::VecDeque::len).sum();
    let mut ordered = Vec::with_capacity(total);
    let mut remaining = total;
    while remaining > 0 {
        for queue in &mut queues {
            if let Some(path) = queue.pop_front() {
                ordered.push(path);
                remaining -= 1;
            }
        }
    }
    ordered
}

fn workspace_search_walker(
    workspace_root: &Path,
    search_root: &Path,
    include_hidden: bool,
    respect_gitignore: bool,
    allow_sensitive_paths: bool,
) -> WalkBuilder {
    let skip_build_directories = !path_contains_component(search_root, SEARCH_BUILD_DIRECTORIES);
    let workspace_root = workspace_root.to_owned();
    let mut builder = WalkBuilder::new(search_root);
    builder
        .hidden(!include_hidden)
        .git_ignore(respect_gitignore)
        .git_exclude(respect_gitignore)
        .git_global(respect_gitignore)
        .ignore(respect_gitignore)
        .parents(respect_gitignore)
        .require_git(false)
        .follow_links(false)
        .filter_entry(move |entry| {
            workspace_search_entry_allowed(
                &workspace_root,
                entry,
                skip_build_directories,
                allow_sensitive_paths,
            )
        });
    builder
}

fn workspace_search_entry_allowed(
    workspace_root: &Path,
    entry: &DirEntry,
    skip_build_directories: bool,
    allow_sensitive_paths: bool,
) -> bool {
    if entry.depth() == 0 {
        return true;
    }
    let relative = entry
        .path()
        .strip_prefix(workspace_root)
        .unwrap_or(entry.path());
    for component in relative.components() {
        let Component::Normal(name) = component else {
            continue;
        };
        if (!allow_sensitive_paths && name.to_str().is_some_and(is_sensitive_component))
            || SEARCH_VCS_DIRECTORIES
                .iter()
                .any(|ignored| name == *ignored)
            || (skip_build_directories
                && SEARCH_BUILD_DIRECTORIES
                    .iter()
                    .any(|ignored| name == *ignored))
        {
            return false;
        }
    }
    true
}

fn path_contains_component(path: &Path, names: &[&str]) -> bool {
    path.components().any(|component| {
        component
            .as_os_str()
            .to_str()
            .is_some_and(|name| names.contains(&name))
    })
}

fn is_overly_broad_glob(pattern: &str, relative_root: &str) -> bool {
    let normalized_root = normalize_relative_pattern(relative_root);
    if normalized_root != "." && !normalized_root.is_empty() {
        return false;
    }

    let normalized_pattern = normalize_relative_pattern(pattern);
    !normalized_pattern.split('/').any(segment_has_literal)
}

fn normalize_relative_pattern(value: &str) -> &str {
    let value = value.trim();
    value.strip_prefix("./").unwrap_or(value)
}

fn segment_has_literal(segment: &str) -> bool {
    let mut chars = segment.chars();
    while let Some(character) = chars.next() {
        match character {
            '*' | '?' => {},
            '[' => {
                for class_character in chars.by_ref() {
                    if class_character == ']' {
                        break;
                    }
                }
            },
            _ if character.is_alphanumeric() => return true,
            _ => {},
        }
    }
    false
}

fn write_with_access(
    root: &str,
    request: HostWorkspaceWriteRequest,
    capability: &'static str,
    observations: Option<&std::sync::Arc<dyn FileObservationStore>>,
    allow_sensitive_paths: bool,
) -> Result<HostWorkspaceWriteOutput, ErrorPayload> {
    let relative_path = required_non_empty(&request.path, "path")?;
    let content = request.content.as_str();
    enforce_content_limit(content)?;
    enforce_sensitive_path(relative_path, allow_sensitive_paths)?;
    let (parent, file_name) =
        resolve_write_target(root, relative_path, capability, request.create_dirs)?;
    let path = parent.join(file_name);
    reject_symlink_target(&path, capability)?;
    let previous_bytes = std::fs::metadata(&path)
        .map(|metadata| metadata.len())
        .map(Some)
        .or_else(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                Ok(None)
            } else {
                Err(error)
            }
        })
        .map_err(io_error)?;
    if previous_bytes.is_some() {
        // 与 write 工具契约对齐：覆写既有文件前必须已读取且未发生外部漂移。
        let canonical_existing = std::fs::canonicalize(&path).map_err(io_error)?;
        ensure_observation_current(observations, &canonical_existing)?;
    }
    let previous_content = previous_bytes
        .filter(|bytes| *bytes <= HOST_WORKSPACE_MAX_FILE_BYTES as u64)
        .and_then(|_| std::fs::read_to_string(&path).ok());
    write_file_atomic_bytes(&path, content.as_bytes()).map_err(io_error)?;
    let canonical_written = std::fs::canonicalize(&path).unwrap_or(path);
    remember_observation(observations, &canonical_written)?;
    Ok(HostWorkspaceWriteOutput {
        path: relative_path.to_owned(),
        created: previous_bytes.is_none(),
        change: summarize_text_change(
            relative_path,
            previous_bytes,
            previous_content.as_deref(),
            content,
        ),
    })
}

fn edit_with_access(
    root: &str,
    request: HostWorkspaceEditRequest,
    capability: &'static str,
    observations: Option<&std::sync::Arc<dyn FileObservationStore>>,
    allow_sensitive_paths: bool,
) -> Result<HostWorkspaceEditOutput, ErrorPayload> {
    let relative_path = required_non_empty(&request.path, "path")?;
    let operations = normalize_edits(&request)?;
    enforce_sensitive_path(relative_path, allow_sensitive_paths)?;
    let path = resolve_existing_path(root, relative_path, capability)?;
    ensure_observation_current(observations, &path)?;
    let content = read_bounded_utf8_file(&path, capability)?;
    // read 工具对模型统一返回 LF 换行；匹配与替换在 LF 视图上执行，落盘时还原原始换行风格。
    let uses_crlf = content.contains("\r\n");
    let mut edited_lf = if uses_crlf {
        content.replace("\r\n", "\n")
    } else {
        content.clone()
    };
    let mut replacements = 0usize;
    for operation in &operations {
        let old_text = operation.old_text.replace("\r\n", "\n");
        let new_text = operation.new_text.replace("\r\n", "\n");
        let matches = edited_lf.matches(&old_text).count();
        if matches == 0 {
            let mut error = ErrorPayload::new(
                WireErrorCode::InvalidInput,
                format!("old_text not found in {relative_path}"),
            );
            if let Some(hint) = missing_old_text_hint(&edited_lf, &old_text, relative_path) {
                error = error.with_hint(hint);
            }
            return Err(error);
        }
        if !operation.replace_all && matches > 1 {
            let line_summary = format_match_line_numbers(&edited_lf, &old_text);
            return Err(ErrorPayload::new(
                WireErrorCode::InvalidInput,
                format!(
                    "old_text matched {matches} times in {relative_path} ({line_summary}); set \
                     replace_all=true or provide more context"
                ),
            ));
        }
        edited_lf = if operation.replace_all {
            edited_lf.replace(&old_text, &new_text)
        } else {
            edited_lf.replacen(&old_text, &new_text, 1)
        };
        replacements += if operation.replace_all { matches } else { 1 };
    }
    let edited = if uses_crlf {
        edited_lf.replace('\n', "\r\n")
    } else {
        edited_lf
    };
    enforce_content_limit(&edited)?;
    write_file_atomic_bytes(&path, edited.as_bytes()).map_err(io_error)?;
    remember_observation(observations, &path)?;
    Ok(HostWorkspaceEditOutput {
        path: relative_path.to_owned(),
        operation_count: operations.len(),
        replacements,
        change: summarize_text_change(
            relative_path,
            Some(content.len() as u64),
            Some(&content),
            &edited,
        ),
    })
}

fn format_match_line_numbers(content_lf: &str, needle_lf: &str) -> String {
    const MAX_REPORTED_LINES: usize = 10;
    let mut line_numbers = Vec::new();
    let mut total = 0usize;
    let mut line = 1usize;
    let mut prev_pos = 0usize;
    for (match_pos, _) in content_lf.match_indices(needle_lf) {
        line += content_lf[prev_pos..match_pos]
            .bytes()
            .filter(|byte| *byte == b'\n')
            .count();
        prev_pos = match_pos;
        total += 1;
        if line_numbers.len() < MAX_REPORTED_LINES {
            line_numbers.push(line.to_string());
        }
    }
    let joined = line_numbers.join(", ");
    if total > MAX_REPORTED_LINES {
        format!("lines {joined}, ... (+{} more)", total - MAX_REPORTED_LINES)
    } else {
        format!("lines {joined}")
    }
}

fn missing_old_text_hint(
    content_lf: &str,
    old_text_lf: &str,
    relative_path: &str,
) -> Option<String> {
    if let Some(anchor) = old_text_lf
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        && let Some(line_no) = content_lf
            .lines()
            .enumerate()
            .find_map(|(index, line)| (line.trim() == anchor).then_some(index + 1))
    {
        return Some(format!(
            "line {line_no} of {relative_path} matches the first non-empty line ignoring \
             indentation; check whitespace or surrounding lines and re-read before retrying"
        ));
    }
    Some(format!(
        "re-read {relative_path} to verify the exact text before retrying"
    ))
}

fn summarize_text_change(
    path: &str,
    old_bytes: Option<u64>,
    old_content: Option<&str>,
    new_content: &str,
) -> HostWorkspaceTextChange {
    let Some(old_content) = old_content else {
        return HostWorkspaceTextChange {
            old_bytes,
            new_bytes: new_content.len() as u64,
            unified_diff: None,
            insertions: 0,
            deletions: 0,
            diff_truncated: false,
        };
    };

    let diff = TextDiff::from_lines(old_content, new_content);
    let mut insertions = 0;
    let mut deletions = 0;
    for change in diff.iter_all_changes() {
        match change.tag() {
            ChangeTag::Insert => insertions += 1,
            ChangeTag::Delete => deletions += 1,
            ChangeTag::Equal => {},
        }
    }
    let unified_diff = diff
        .unified_diff()
        .context_radius(3)
        .header(path, path)
        .to_string();
    let (unified_diff, diff_truncated) = bounded_diff(unified_diff);

    HostWorkspaceTextChange {
        old_bytes,
        new_bytes: new_content.len() as u64,
        unified_diff: (!unified_diff.is_empty()).then_some(unified_diff),
        insertions,
        deletions,
        diff_truncated,
    }
}

fn bounded_diff(mut diff: String) -> (String, bool) {
    if diff.len() <= HOST_WORKSPACE_MAX_DIFF_BYTES {
        return (diff, false);
    }

    const SUFFIX: &str = "\n... (diff truncated)\n";
    let mut prefix_bytes = HOST_WORKSPACE_MAX_DIFF_BYTES - SUFFIX.len();
    while !diff.is_char_boundary(prefix_bytes) {
        prefix_bytes -= 1;
    }
    diff.truncate(prefix_bytes);
    diff.push_str(SUFFIX);
    (diff, true)
}

fn normalize_edits(
    request: &HostWorkspaceEditRequest,
) -> Result<Vec<HostWorkspaceTextEdit>, ErrorPayload> {
    let has_top_level = request.old_text.is_some() || request.new_text.is_some();
    if has_top_level && !request.edits.is_empty() {
        return Err(ErrorPayload::new(
            WireErrorCode::InvalidInput,
            "use either old_text/new_text or edits, not both",
        ));
    }
    let edits = if request.edits.is_empty() {
        vec![HostWorkspaceTextEdit {
            old_text: request.old_text.clone().ok_or_else(|| {
                ErrorPayload::new(WireErrorCode::InvalidInput, "old_text is required")
            })?,
            new_text: request.new_text.clone().ok_or_else(|| {
                ErrorPayload::new(WireErrorCode::InvalidInput, "new_text is required")
            })?,
            replace_all: request.replace_all,
        }]
    } else {
        request.edits.clone()
    };
    if edits.iter().any(|edit| edit.old_text.is_empty()) {
        return Err(ErrorPayload::new(
            WireErrorCode::InvalidInput,
            "old_text must not be empty",
        ));
    }
    Ok(edits)
}

pub(super) fn resolve_existing_path(
    root: &str,
    relative_path: &str,
    capability: &str,
) -> Result<PathBuf, ErrorPayload> {
    if Path::new(relative_path).is_absolute() {
        // 绝对路径由作者显式命名，没有工作区根可逃逸；`..`/NUL 校验在 path.rs。
        return canonicalize_host_path(root, relative_path);
    }
    let canonical_root = canonical_root(root)?;
    reject_symlink_components(&canonical_root, Path::new(relative_path), capability)?;
    canonicalize_workspace_path(root, relative_path)
}

/// 仅校验新建文件目标路径的合法性与符号链接约束，不在磁盘上提前创建缺失父目录。
///
/// 供 multi-file patch 预检阶段使用，确保任一文件失败时磁盘保持零副作用。
pub(super) fn validate_create_target_without_mutating(
    root: &str,
    relative_path: &str,
    capability: &str,
) -> Result<PathBuf, ErrorPayload> {
    let target = Path::new(relative_path);
    if target.is_absolute() {
        if relative_path.contains('\0') {
            return Err(ErrorPayload::new(
                WireErrorCode::InvalidInput,
                "path contains NUL",
            ));
        }
        validate_absolute_path_components(target)?;
        target
            .file_name()
            .filter(|name| *name != OsStr::new(".."))
            .ok_or_else(|| {
                ErrorPayload::new(WireErrorCode::InvalidInput, "path must reference a file")
            })?;
        reject_symlink_target(target, capability)?;
        return Ok(target.to_path_buf());
    }
    validate_relative_path_components(target)?;
    target
        .file_name()
        .filter(|name| *name != OsStr::new(".."))
        .ok_or_else(|| {
            ErrorPayload::new(WireErrorCode::InvalidInput, "path must reference a file")
        })?;
    let canonical_root = std::fs::canonicalize(root).map_err(io_error)?;
    reject_symlink_components(&canonical_root, target, capability)?;
    Ok(canonical_root.join(target))
}

pub(super) fn resolve_write_target(
    root: &str,
    relative_path: &str,
    capability: &str,
    create_dirs: bool,
) -> Result<(PathBuf, OsString), ErrorPayload> {
    let relative = Path::new(relative_path);
    if relative.is_absolute() {
        return resolve_absolute_write_target(relative_path, create_dirs);
    }
    validate_relative_path_components(relative)?;
    let file_name = relative
        .file_name()
        .filter(|name| *name != OsStr::new(".."))
        .ok_or_else(|| {
            ErrorPayload::new(WireErrorCode::InvalidInput, "path must reference a file")
        })?
        .to_owned();
    let canonical_root = std::fs::canonicalize(root).map_err(io_error)?;
    let relative_parent = relative.parent().unwrap_or_else(|| Path::new(""));
    reject_symlink_components(&canonical_root, relative_parent, capability)?;
    let parent = canonical_root.join(relative_parent);
    if !parent.exists() {
        if !create_dirs {
            return Err(ErrorPayload::new(
                WireErrorCode::InvalidInput,
                "parent directory does not exist; set create_dirs=true to create it",
            ));
        }
        std::fs::create_dir_all(&parent).map_err(io_error)?;
    }
    let canonical_parent = std::fs::canonicalize(parent).map_err(io_error)?;
    if !canonical_parent.starts_with(&canonical_root) {
        return Err(ErrorPayload::new(
            WireErrorCode::PermissionDenied,
            "path escapes the workspace root",
        ));
    }
    Ok((canonical_parent, file_name))
}

/// 绝对路径写入目标：作者显式命名，无工作区根约束；仍拒绝 NUL、`..` 与空文件名。
/// 中间符号链接按文件系统原样解析（如 macOS 的 /tmp -> /private/tmp）。
fn resolve_absolute_write_target(
    relative_path: &str,
    create_dirs: bool,
) -> Result<(PathBuf, OsString), ErrorPayload> {
    if relative_path.contains('\0') {
        return Err(ErrorPayload::new(
            WireErrorCode::InvalidInput,
            "path contains NUL",
        ));
    }
    let absolute = Path::new(relative_path);
    validate_absolute_path_components(absolute)?;
    let file_name = absolute
        .file_name()
        .filter(|name| *name != OsStr::new(".."))
        .ok_or_else(|| {
            ErrorPayload::new(WireErrorCode::InvalidInput, "path must reference a file")
        })?
        .to_owned();
    let parent = absolute.parent().unwrap_or_else(|| Path::new(""));
    if !parent.exists() {
        if !create_dirs {
            return Err(ErrorPayload::new(
                WireErrorCode::InvalidInput,
                "parent directory does not exist; set create_dirs=true to create it",
            ));
        }
        std::fs::create_dir_all(parent).map_err(io_error)?;
    }
    let canonical_parent = std::fs::canonicalize(parent).map_err(io_error)?;
    Ok((canonical_parent, file_name))
}

fn reject_symlink_components(
    canonical_root: &Path,
    relative_path: &Path,
    capability: &str,
) -> Result<(), ErrorPayload> {
    let mut current = canonical_root.to_path_buf();
    for component in relative_path.components() {
        match component {
            Component::CurDir => continue,
            Component::Normal(name) => current.push(name),
            Component::Prefix(_) | Component::RootDir | Component::ParentDir => {
                return Err(ErrorPayload::new(
                    WireErrorCode::PermissionDenied,
                    "path must be relative to the workspace",
                ));
            },
        }
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(ErrorPayload::new(
                    WireErrorCode::PermissionDenied,
                    format!("symlink paths are not accessible via {capability}"),
                ));
            },
            Ok(_) => {},
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => {
                return Err(io_error(error));
            },
        }
    }
    Ok(())
}

pub(super) fn reject_symlink_target(path: &Path, capability: &str) -> Result<(), ErrorPayload> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(ErrorPayload::new(
            WireErrorCode::PermissionDenied,
            format!("symlink paths are not writable via {capability}"),
        )),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_error(error)),
    }
}

pub(super) fn reject_sensitive_path(relative_path: &str) -> Result<(), ErrorPayload> {
    if is_sensitive_path(relative_path) {
        return Err(ErrorPayload::new(
            WireErrorCode::PermissionDenied,
            "workspace access to sensitive files is not allowed",
        ));
    }
    Ok(())
}

fn is_sensitive_path(path: &str) -> bool {
    has_sensitive_path_component(Path::new(path))
}

fn enforce_sensitive_path(
    relative_path: &str,
    allow_sensitive_paths: bool,
) -> Result<(), ErrorPayload> {
    if allow_sensitive_paths {
        Ok(())
    } else {
        reject_sensitive_path(relative_path)
    }
}

fn is_sensitive_component(component: &str) -> bool {
    is_sensitive_path_component(component)
}

fn required_non_empty<'a>(value: &'a str, key: &str) -> Result<&'a str, ErrorPayload> {
    if value.is_empty() {
        Err(ErrorPayload::new(
            WireErrorCode::InvalidInput,
            format!("{key} must not be empty"),
        ))
    } else {
        Ok(value)
    }
}

pub(super) fn enforce_content_limit(content: &str) -> Result<(), ErrorPayload> {
    if content.len() > HOST_WORKSPACE_MAX_FILE_BYTES {
        return Err(ErrorPayload::new(
            WireErrorCode::FileTooLarge,
            format!("workspace writes are limited to {HOST_WORKSPACE_MAX_FILE_BYTES} bytes"),
        ));
    }
    Ok(())
}

pub(super) fn read_bounded_utf8_file(
    path: &Path,
    capability: &str,
) -> Result<String, ErrorPayload> {
    let metadata = std::fs::metadata(path).map_err(io_error)?;
    if !metadata.is_file() || metadata.len() > HOST_WORKSPACE_MAX_FILE_BYTES as u64 {
        return Err(ErrorPayload::new(
            WireErrorCode::FileTooLarge,
            format!(
                "{capability} supports regular files up to {HOST_WORKSPACE_MAX_FILE_BYTES} bytes"
            ),
        ));
    }
    let bytes = read_bounded_file(path, HOST_WORKSPACE_MAX_FILE_BYTES)
        .map_err(io_error)?
        .ok_or_else(|| {
            ErrorPayload::new(
                WireErrorCode::FileTooLarge,
                format!(
                    "{capability} supports regular files up to {HOST_WORKSPACE_MAX_FILE_BYTES} \
                     bytes"
                ),
            )
        })?;
    String::from_utf8(bytes).map_err(io_error)
}

fn canonical_root(root: &str) -> Result<PathBuf, ErrorPayload> {
    std::fs::canonicalize(root).map_err(io_error)
}

fn relative_path_string(root: &Path, path: &Path) -> String {
    let relative = path
        .strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/");
    if relative.is_empty() {
        ".".into()
    } else {
        relative
    }
}

fn traversable_entry(root: &Path, entry: &DirEntry, allow_sensitive_paths: bool) -> bool {
    if entry.depth() == 0 {
        return true;
    }
    let relative = entry.path().strip_prefix(root).unwrap_or(entry.path());
    for component in relative.components() {
        let Component::Normal(name) = component else {
            continue;
        };
        if (!allow_sensitive_paths && name.to_str().is_some_and(is_sensitive_component))
            || IGNORED_DIRECTORIES.iter().any(|ignored| name == *ignored)
        {
            return false;
        }
    }
    true
}

struct SearchableFiles {
    files: Vec<PathBuf>,
    truncated: bool,
}

fn searchable_files_with_limit(
    root: &Path,
    search_root: &Path,
    max_entries: usize,
    recursive: bool,
    path_filters: &[GlobMatcher],
    allow_sensitive_paths: bool,
) -> Result<SearchableFiles, ErrorPayload> {
    if search_root.is_file() {
        let relative = search_root
            .file_name()
            .map(Path::new)
            .unwrap_or(search_root);
        return Ok(SearchableFiles {
            files: path_filters
                .iter()
                .all(|filter| filter.is_match(relative))
                .then(|| search_root.to_path_buf())
                .into_iter()
                .collect(),
            truncated: false,
        });
    }
    let mut files = Vec::new();
    let mut scanned = 0usize;
    let mut truncated = false;
    let mut walk = workspace_search_walker(root, search_root, true, true, allow_sensitive_paths);
    if !recursive {
        walk.max_depth(Some(1));
    }
    for entry in walk.build().skip(1) {
        let entry = entry.map_err(|error| io_error(std::io::Error::other(error)))?;
        scanned += 1;
        if scanned > max_entries {
            truncated = true;
            break;
        }
        let relative = entry
            .path()
            .strip_prefix(search_root)
            .unwrap_or(entry.path());
        if entry.file_type().is_some_and(|kind| kind.is_file())
            && path_filters.iter().all(|filter| filter.is_match(relative))
        {
            files.push(entry.into_path());
        }
    }
    files.sort();
    Ok(SearchableFiles { files, truncated })
}

fn read_bounded_file(path: &Path, max_bytes: usize) -> std::io::Result<Option<Vec<u8>>> {
    let mut options = no_follow_options();
    options.read(true);
    let file = options.open(path)?;
    let mut bytes = Vec::new();
    file.take(max_bytes as u64 + 1).read_to_end(&mut bytes)?;
    Ok((bytes.len() <= max_bytes).then_some(bytes))
}

#[cfg(unix)]
fn no_follow_options() -> std::fs::OpenOptions {
    use std::os::unix::fs::OpenOptionsExt;

    let mut options = std::fs::OpenOptions::new();
    options.custom_flags(libc::O_NOFOLLOW);
    options
}

#[cfg(not(unix))]
fn no_follow_options() -> std::fs::OpenOptions {
    std::fs::OpenOptions::new()
}

fn truncate_chars(value: &str, max_chars: usize) -> (String, bool) {
    let mut chars = value.chars();
    let truncated: String = chars.by_ref().take(max_chars).collect();
    let was_truncated = chars.next().is_some();
    (truncated, was_truncated)
}

pub(super) fn remember_observation(
    store: Option<&std::sync::Arc<dyn FileObservationStore>>,
    path: &Path,
) -> Result<(), ErrorPayload> {
    if let Some(store) = store {
        store.remember(capture_observation(path)?);
    }
    Ok(())
}

pub(super) fn ensure_observation_current(
    store: Option<&std::sync::Arc<dyn FileObservationStore>>,
    path: &Path,
) -> Result<(), ErrorPayload> {
    let Some(store) = store else {
        return Ok(());
    };
    let key = path.to_string_lossy();
    let Some(previous) = store.load(&key) else {
        return Err(ErrorPayload::new(
            WireErrorCode::StaleFile,
            format!("read {} before editing it", path.display()),
        )
        .with_hint("read the current file content, then retry the edit")
        .with_details(serde_json::json!({
            "path": path.display().to_string(),
            "reason": "not_observed"
        })));
    };
    let current = capture_observation(path)?;
    if observations_match(&previous, &current) {
        Ok(())
    } else {
        Err(ErrorPayload::new(
            WireErrorCode::StaleFile,
            format!(
                "{} changed after the last read; read it again before editing",
                path.display()
            ),
        )
        .with_hint("read the current file content, then retry the edit")
        .with_details(serde_json::json!({
            "path": path.display().to_string(),
            "reason": "changed"
        })))
    }
}

fn capture_observation(path: &Path) -> Result<FileObservation, ErrorPayload> {
    let metadata = std::fs::metadata(path).map_err(io_error)?;
    let modified_unix_nanos = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::SystemTime::UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos().min(u64::MAX as u128) as u64);
    let mut file = std::fs::File::open(path).map_err(io_error)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(io_error)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(FileObservation {
        path: path.to_string_lossy().into_owned(),
        bytes: metadata.len(),
        modified_unix_nanos,
        content_fingerprint: astrcode_core::types::encode_lower_hex(&hasher.finalize()),
    })
}

fn observations_match(left: &FileObservation, right: &FileObservation) -> bool {
    left.path == right.path
        && left.bytes == right.bytes
        && left.modified_unix_nanos == right.modified_unix_nanos
        && left.content_fingerprint == right.content_fingerprint
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    fn read(
        root: &str,
        request: HostWorkspaceReadRequest,
        capability: &'static str,
        observations: Option<&std::sync::Arc<dyn FileObservationStore>>,
    ) -> Result<HostWorkspaceReadOutput, ErrorPayload> {
        read_with_access(root, request, capability, observations, false)
    }

    fn list(
        root: &str,
        request: HostWorkspaceListRequest,
        capability: &'static str,
    ) -> Result<HostWorkspaceListOutput, ErrorPayload> {
        list_with_access(root, request, capability, false)
    }

    fn grep(
        root: &str,
        request: HostWorkspaceGrepRequest,
        capability: &'static str,
    ) -> Result<HostWorkspaceGrepOutput, ErrorPayload> {
        grep_with_access(root, request, capability, false)
    }

    fn glob(
        root: &str,
        request: HostWorkspaceGlobRequest,
        capability: &'static str,
    ) -> Result<HostWorkspaceGlobOutput, ErrorPayload> {
        glob_with_access(root, request, capability, false)
    }

    fn write(
        root: &str,
        request: HostWorkspaceWriteRequest,
        capability: &'static str,
        observations: Option<&std::sync::Arc<dyn FileObservationStore>>,
    ) -> Result<HostWorkspaceWriteOutput, ErrorPayload> {
        write_with_access(root, request, capability, observations, false)
    }

    fn edit(
        root: &str,
        request: HostWorkspaceEditRequest,
        capability: &'static str,
        observations: Option<&std::sync::Arc<dyn FileObservationStore>>,
    ) -> Result<HostWorkspaceEditOutput, ErrorPayload> {
        edit_with_access(root, request, capability, observations, false)
    }

    fn glob_request(pattern: &str) -> HostWorkspaceGlobRequest {
        HostWorkspaceGlobRequest {
            pattern: pattern.into(),
            root: None,
            offset: 0,
            max_matches: None,
            respect_gitignore: true,
            include_hidden: true,
            include_directories: true,
        }
    }

    fn grep_request(pattern: &str, path: Option<&str>) -> HostWorkspaceGrepRequest {
        HostWorkspaceGrepRequest {
            pattern: pattern.into(),
            path: path.map(str::to_owned),
            offset: 0,
            max_matches: None,
            max_bytes: None,
            max_line_chars: None,
            recursive: true,
            multiline: false,
            path_filters: Vec::new(),
            before_context: 0,
            after_context: 0,
            mode: HostWorkspaceGrepMode::Content,
        }
    }

    #[test]
    fn write_and_edit_nested_workspace_file() {
        let workspace = tempdir().expect("workspace");
        let root = workspace.path().to_str().expect("utf-8 workspace");

        let written = write(
            root,
            HostWorkspaceWriteRequest {
                path: "src/example.txt".into(),
                content: "old value\n".into(),
                create_dirs: true,
            },
            HostOperation::WorkspaceWrite.wire_name(),
            None,
        )
        .expect("write nested file");
        assert!(written.created);
        assert_eq!(written.change.old_bytes, None);
        assert_eq!(written.change.new_bytes, 10);
        assert_eq!(written.change.unified_diff, None);

        let overwritten = write(
            root,
            HostWorkspaceWriteRequest {
                path: "src/example.txt".into(),
                content: "new value\n".into(),
                create_dirs: false,
            },
            HostOperation::WorkspaceWrite.wire_name(),
            None,
        )
        .expect("overwrite file");
        assert!(!overwritten.created);
        assert_eq!(overwritten.change.old_bytes, Some(10));
        assert_eq!(overwritten.change.insertions, 1);
        assert_eq!(overwritten.change.deletions, 1);
        assert!(!overwritten.change.diff_truncated);
        assert!(
            overwritten
                .change
                .unified_diff
                .as_deref()
                .is_some_and(|diff| diff.contains("-old value") && diff.contains("+new value"))
        );

        let edited = edit(
            root,
            HostWorkspaceEditRequest {
                path: "src/example.txt".into(),
                old_text: Some("new".into()),
                new_text: Some("final".into()),
                replace_all: false,
                edits: Vec::new(),
            },
            HostOperation::WorkspaceEdit.wire_name(),
            None,
        )
        .expect("edit file");
        assert_eq!(edited.replacements, 1);
        assert_eq!(edited.change.old_bytes, Some(10));
        assert_eq!(edited.change.new_bytes, 12);
        assert_eq!(edited.change.insertions, 1);
        assert_eq!(edited.change.deletions, 1);
        assert_eq!(
            std::fs::read_to_string(workspace.path().join("src/example.txt"))
                .expect("read edited file"),
            "final value\n"
        );

        let old = "old line\n".repeat(20_000);
        let new = "new line\n".repeat(20_000);
        let bounded = summarize_text_change("large.txt", Some(old.len() as u64), Some(&old), &new);
        assert!(bounded.diff_truncated);
        assert_eq!(
            bounded.unified_diff.as_deref().map(str::len),
            Some(HOST_WORKSPACE_MAX_DIFF_BYTES)
        );
        assert_eq!(bounded.insertions, 20_000);
        assert_eq!(bounded.deletions, 20_000);
    }

    #[test]
    fn workspace_read_preserves_text_image_and_binary_semantics() {
        let workspace = tempdir().expect("workspace");
        let root = workspace.path().to_str().expect("utf-8 workspace");
        std::fs::write(workspace.path().join("note.txt"), "hello").expect("write text");
        std::fs::write(workspace.path().join("pixel.png"), [0x89, b'P', b'N', b'G'])
            .expect("write image");
        std::fs::write(workspace.path().join("data.bin"), [0xff, 0x00]).expect("write binary");

        let read_file = |path: &str| {
            read(
                root,
                HostWorkspaceReadRequest {
                    path: path.into(),
                    max_bytes: None,
                    line_offset: 0,
                    line_limit: None,
                },
                HostOperation::WorkspaceRead.wire_name(),
                None,
            )
            .expect("read workspace file")
        };

        assert_eq!(
            read_file("note.txt"),
            HostWorkspaceReadOutput::Text {
                content: "hello".into(),
                bytes: 5,
                total_lines: 1,
                line_offset: 0,
                returned_lines: 1,
                has_more_lines: false,
            }
        );
        assert!(matches!(
            read_file("pixel.png"),
            HostWorkspaceReadOutput::Image {
                media_type,
                data_base64,
                bytes: 4,
            } if media_type == "image/png" && data_base64 == "iVBORw=="
        ));
        assert_eq!(
            read_file("data.bin"),
            HostWorkspaceReadOutput::Binary { bytes: 2 }
        );

        assert_eq!(
            bounded_text_lines("aa\nbb\ncc", 1, None, 2).expect("bounded text page"),
            ("bb".into(), 3, 1, 1, true)
        );
        assert_eq!(
            bounded_text_lines("aa\nbb\ncc", 1, Some(2), 5).expect("explicit line page"),
            ("bb\ncc".into(), 3, 1, 2, false)
        );
        assert!(bounded_text_lines("oversized", 0, None, 4).is_err());
    }

    #[test]
    fn workspace_read_paginates_text_larger_than_the_whole_file_limit() {
        let workspace = tempdir().expect("workspace");
        let root = workspace.path().to_str().expect("utf-8 workspace");
        let line = "0123456789abcdef\n";
        let content = line.repeat(HOST_WORKSPACE_MAX_FILE_BYTES / line.len() + 2);
        std::fs::write(workspace.path().join("large.txt"), &content).expect("write large text");
        let offset = content.lines().count() - 2;

        let output = read(
            root,
            HostWorkspaceReadRequest {
                path: "large.txt".into(),
                max_bytes: None,
                line_offset: offset,
                line_limit: Some(1),
            },
            HostOperation::WorkspaceRead.wire_name(),
            None,
        )
        .expect("read a page from large text");

        assert!(matches!(
            output,
            HostWorkspaceReadOutput::Text {
                content,
                bytes,
                line_offset,
                returned_lines: 1,
                has_more_lines: true,
                ..
            } if content == "0123456789abcdef"
                && bytes > HOST_WORKSPACE_MAX_FILE_BYTES
                && line_offset == offset
        ));
    }

    #[test]
    fn write_rejects_escape_and_sensitive_files() {
        let workspace = tempdir().expect("workspace");
        let root = workspace.path().to_str().expect("utf-8 workspace");

        let escape = write(
            root,
            HostWorkspaceWriteRequest {
                path: "../escape".into(),
                content: "x".into(),
                create_dirs: false,
            },
            HostOperation::WorkspaceWrite.wire_name(),
            None,
        )
        .expect_err("parent traversal must fail");
        assert_eq!(escape.code_enum(), Some(WireErrorCode::PermissionDenied));

        let sensitive = write(
            root,
            HostWorkspaceWriteRequest {
                path: ".env".into(),
                content: "SECRET=x".into(),
                create_dirs: false,
            },
            HostOperation::WorkspaceWrite.wire_name(),
            None,
        )
        .expect_err("sensitive file must fail");
        assert_eq!(sensitive.code_enum(), Some(WireErrorCode::PermissionDenied));

        std::fs::write(workspace.path().join("secret.pem"), "private")
            .expect("seed sensitive file");
        let sensitive_read = read(
            root,
            HostWorkspaceReadRequest {
                path: "secret.pem".into(),
                max_bytes: None,
                line_offset: 0,
                line_limit: None,
            },
            HostOperation::WorkspaceRead.wire_name(),
            None,
        )
        .expect_err("sensitive reads must fail");
        assert_eq!(
            sensitive_read.code_enum(),
            Some(WireErrorCode::PermissionDenied)
        );
    }

    #[test]
    fn write_edit_and_read_absolute_paths_outside_the_workspace() {
        let workspace = tempdir().expect("workspace");
        let outside = tempdir().expect("outside scratch");
        let root = workspace.path().to_str().expect("utf-8 workspace");
        let target = outside.path().join("scratch/note.txt");
        let target = target.to_str().expect("utf-8 target");

        let written = write(
            root,
            HostWorkspaceWriteRequest {
                path: target.into(),
                content: "hello\n".into(),
                create_dirs: true,
            },
            HostOperation::WorkspaceWrite.wire_name(),
            None,
        )
        .expect("absolute write outside the workspace");
        assert!(written.created);

        let read_result = read(
            root,
            HostWorkspaceReadRequest {
                path: target.into(),
                max_bytes: None,
                line_offset: 0,
                line_limit: None,
            },
            HostOperation::WorkspaceRead.wire_name(),
            None,
        )
        .expect("absolute read outside the workspace");
        let HostWorkspaceReadOutput::Text { content, .. } = read_result else {
            panic!("expected text output");
        };
        assert_eq!(content, "hello");

        let edited = edit(
            root,
            HostWorkspaceEditRequest {
                path: target.into(),
                old_text: Some("hello".into()),
                new_text: Some("world".into()),
                replace_all: false,
                edits: Vec::new(),
            },
            HostOperation::WorkspaceEdit.wire_name(),
            None,
        )
        .expect("absolute edit outside the workspace");
        assert_eq!(edited.replacements, 1);

        let traversal = outside.path().join("sub").join("..").join("note.txt");
        let error = write(
            root,
            HostWorkspaceWriteRequest {
                path: traversal.to_str().expect("utf-8 traversal").into(),
                content: "x".into(),
                create_dirs: false,
            },
            HostOperation::WorkspaceWrite.wire_name(),
            None,
        )
        .expect_err("absolute parent traversal must fail");
        assert_eq!(error.code_enum(), Some(WireErrorCode::InvalidInput));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_ancestors_before_reading_or_creating_paths() {
        use std::os::unix::fs::symlink;

        let workspace = tempdir().expect("workspace");
        let outside = tempdir().expect("outside");
        let root = workspace.path().to_str().expect("utf-8 workspace");

        std::fs::create_dir(workspace.path().join(".ssh")).expect("create sensitive directory");
        std::fs::write(workspace.path().join(".ssh/config"), "secret")
            .expect("seed sensitive file");
        symlink(
            workspace.path().join(".ssh"),
            workspace.path().join("alias"),
        )
        .expect("create internal symlink");
        symlink(outside.path(), workspace.path().join("outside")).expect("create external symlink");

        let read_error = read(
            root,
            HostWorkspaceReadRequest {
                path: "alias/config".into(),
                max_bytes: None,
                line_offset: 0,
                line_limit: None,
            },
            HostOperation::WorkspaceRead.wire_name(),
            None,
        )
        .expect_err("intermediate symlink read must fail");
        assert_eq!(
            read_error.code_enum(),
            Some(WireErrorCode::PermissionDenied)
        );

        let write_error = write(
            root,
            HostWorkspaceWriteRequest {
                path: "outside/new/file.txt".into(),
                content: "x".into(),
                create_dirs: true,
            },
            HostOperation::WorkspaceWrite.wire_name(),
            None,
        )
        .expect_err("intermediate symlink write must fail");
        assert_eq!(
            write_error.code_enum(),
            Some(WireErrorCode::PermissionDenied)
        );
        assert!(!outside.path().join("new").exists());
    }

    #[test]
    fn searchable_files_reports_walk_truncation() {
        let workspace = tempdir().expect("workspace");
        for name in ["a.txt", "b.txt", "c.txt"] {
            std::fs::write(workspace.path().join(name), name).expect("seed searchable file");
        }

        let result =
            searchable_files_with_limit(workspace.path(), workspace.path(), 2, true, &[], false)
                .expect("collect searchable files");

        assert!(result.truncated);
        assert!(result.files.len() < 3);
    }

    #[test]
    fn list_grep_and_glob_are_bounded_and_hide_sensitive_paths() {
        let workspace = tempdir().expect("workspace");
        let root = workspace.path().to_str().expect("utf-8 workspace");
        std::fs::create_dir_all(workspace.path().join("src")).expect("create src");
        std::fs::write(
            workspace.path().join("src/lib.rs"),
            "fn alpha() {}\nfn beta() {}\n",
        )
        .expect("write source");
        std::fs::write(workspace.path().join("src/main.rs"), "fn main() {}\n")
            .expect("write second source");
        std::fs::write(
            workspace.path().join("src/multiline.txt"),
            "before\nalpha()\nbeta()\nafter\n",
        )
        .expect("write multiline source");
        std::fs::create_dir(workspace.path().join(".hidden")).expect("create hidden directory");
        std::fs::write(workspace.path().join(".hidden/note.secret"), "alpha")
            .expect("write hidden file");
        std::fs::write(workspace.path().join(".env"), "TOKEN=secret").expect("write secret");
        std::fs::write(workspace.path().join(".gitignore"), "ignored.log\n")
            .expect("write gitignore");
        std::fs::write(workspace.path().join("ignored.log"), "alpha").expect("write ignored file");

        let listed = list(
            root,
            HostWorkspaceListRequest {
                path: ".".into(),
                depth: 2,
                limit: None,
            },
            HostOperation::WorkspaceList.wire_name(),
        )
        .expect("list workspace");
        assert!(
            listed
                .entries
                .iter()
                .any(|entry| entry.path == "src/lib.rs")
        );
        assert!(listed.entries.iter().all(|entry| entry.path != ".env"));

        let matches = grep(
            root,
            grep_request("fn (alpha|beta)", Some("src")),
            HostOperation::WorkspaceGrep.wire_name(),
        )
        .expect("grep workspace");
        assert_eq!(matches.entries.len(), 2);

        let grep_page = grep(
            root,
            HostWorkspaceGrepRequest {
                offset: 1,
                max_matches: Some(1),
                ..grep_request("fn", Some("src"))
            },
            HostOperation::WorkspaceGrep.wire_name(),
        )
        .expect("page grep results");
        assert!(matches!(
            &grep_page.entries[0],
            HostWorkspaceGrepEntry::Content { line, .. } if line == "fn beta() {}"
        ));
        assert!(grep_page.has_more);
        assert!(!grep_page.scan_truncated);

        let filtered_files = grep(
            root,
            HostWorkspaceGrepRequest {
                pattern: "fn".into(),
                path_filters: vec!["**/main.rs".into()],
                mode: HostWorkspaceGrepMode::FilesWithMatches,
                ..grep_request("fn", Some("src"))
            },
            HostOperation::WorkspaceGrep.wire_name(),
        )
        .expect("grep files with matches");
        assert_eq!(
            filtered_files.entries,
            [HostWorkspaceGrepEntry::File {
                path: "src/main.rs".into()
            }]
        );

        let multiline = grep(
            root,
            HostWorkspaceGrepRequest {
                pattern: "alpha\\(\\).*beta".into(),
                path_filters: vec!["**/multiline.txt".into()],
                multiline: true,
                before_context: 1,
                after_context: 1,
                ..grep_request("unused", Some("src"))
            },
            HostOperation::WorkspaceGrep.wire_name(),
        )
        .expect("multiline grep with context");
        assert!(matches!(
            &multiline.entries[0],
            HostWorkspaceGrepEntry::Content {
                line_number: 2,
                line,
                before_context,
                after_context,
                ..
            } if line == "alpha()\nbeta()"
                && before_context[0].line == "before"
                && after_context[0].line == "after"
        ));

        let first_path = glob(
            root,
            HostWorkspaceGlobRequest {
                max_matches: Some(1),
                ..glob_request("**/*.rs")
            },
            HostOperation::WorkspaceGlob.wire_name(),
        )
        .expect("glob workspace");
        assert_eq!(first_path.paths, ["src/lib.rs"]);
        assert_eq!(first_path.total_matches, Some(2));
        assert!(first_path.has_more);
        assert!(!first_path.scan_truncated);
        let second_path = glob(
            root,
            HostWorkspaceGlobRequest {
                offset: 1,
                max_matches: Some(1),
                ..glob_request("**/*.rs")
            },
            HostOperation::WorkspaceGlob.wire_name(),
        )
        .expect("page glob results");
        assert_eq!(second_path.paths, ["src/main.rs"]);
        assert!(!second_path.has_more);
        assert!(!second_path.scan_truncated);
        assert_eq!(second_path.total_matches, Some(2));

        let ignored = glob(
            root,
            glob_request("*.log"),
            HostOperation::WorkspaceGlob.wire_name(),
        )
        .expect("glob respects gitignore");
        assert!(ignored.paths.is_empty());
        let included_ignored = glob(
            root,
            HostWorkspaceGlobRequest {
                respect_gitignore: false,
                ..glob_request("*.log")
            },
            HostOperation::WorkspaceGlob.wire_name(),
        )
        .expect("glob can opt out of gitignore");
        assert_eq!(included_ignored.paths, ["ignored.log"]);

        let hidden = glob(
            root,
            HostWorkspaceGlobRequest {
                include_hidden: false,
                ..glob_request("**/*.secret")
            },
            HostOperation::WorkspaceGlob.wire_name(),
        )
        .expect("glob without hidden paths");
        assert!(hidden.paths.is_empty());
        let directory = glob(
            root,
            HostWorkspaceGlobRequest {
                include_directories: true,
                ..glob_request("src")
            },
            HostOperation::WorkspaceGlob.wire_name(),
        )
        .expect("glob directories");
        assert_eq!(directory.paths, ["src/"]);

        let untargeted_sensitive = grep_with_access(
            root,
            grep_request("TOKEN", None),
            HostOperation::WorkspaceGrep.wire_name(),
            true,
        )
        .expect("approved broad grep still hides sensitive paths");
        assert!(untargeted_sensitive.entries.is_empty());
        let targeted_sensitive = grep_with_access(
            root,
            HostWorkspaceGrepRequest {
                path_filters: vec!["**/.env".into()],
                ..grep_request("TOKEN", None)
            },
            HostOperation::WorkspaceGrep.wire_name(),
            true,
        )
        .expect("approved targeted grep reads sensitive paths");
        assert_eq!(
            targeted_sensitive.entries,
            [HostWorkspaceGrepEntry::Content {
                path: ".env".into(),
                line_number: 1,
                line: "TOKEN=secret".into(),
                before_context: Vec::new(),
                after_context: Vec::new(),
                line_truncated: false,
            }]
        );
        let targeted_sensitive = glob_with_access(
            root,
            glob_request(".env"),
            HostOperation::WorkspaceGlob.wire_name(),
            true,
        )
        .expect("approved targeted glob lists sensitive paths");
        assert_eq!(targeted_sensitive.paths, [".env"]);

        for pattern in [
            "*", "**/*", "**/**", "*/*", "./**/*", "**/?*", "[a-z]*", "**/*.*",
        ] {
            let error = glob(
                root,
                glob_request(pattern),
                HostOperation::WorkspaceGlob.wire_name(),
            )
            .expect_err("root catch-all glob must be rejected");
            assert_eq!(
                error.code_enum(),
                Some(WireErrorCode::InvalidInput),
                "pattern: {pattern}"
            );
            assert!(error.message.contains("workspace.list"));
        }

        for pattern in ["*.rs", "**/*.rs", "**/*.toml", "src/**"] {
            glob(
                root,
                glob_request(pattern),
                HostOperation::WorkspaceGlob.wire_name(),
            )
            .unwrap_or_else(|error| panic!("pattern {pattern} should pass: {error:?}"));
        }

        glob(
            root,
            HostWorkspaceGlobRequest {
                root: Some("src".into()),
                ..glob_request("*")
            },
            HostOperation::WorkspaceGlob.wire_name(),
        )
        .expect("catch-all glob under an explicit subdirectory");
        let normalized_root_error = glob(
            root,
            HostWorkspaceGlobRequest {
                root: Some("./".into()),
                ..glob_request("*")
            },
            HostOperation::WorkspaceGlob.wire_name(),
        )
        .expect_err("root ./ must not bypass the catch-all guard");
        assert_eq!(
            normalized_root_error.code_enum(),
            Some(WireErrorCode::InvalidInput)
        );

        let limited = list(
            root,
            HostWorkspaceListRequest {
                path: ".".into(),
                depth: 2,
                limit: Some(1),
            },
            HostOperation::WorkspaceList.wire_name(),
        )
        .expect("limited list");
        assert_eq!(limited.returned_entries, 1);
        assert!(limited.truncated);
    }

    #[test]
    fn edit_preserves_crlf_line_endings_and_returns_helpful_mismatch_hint() {
        let workspace = tempdir().expect("workspace");
        let root = workspace.path().to_str().expect("utf-8 workspace");
        let file = workspace.path().join("windows.rs");
        std::fs::write(
            &file,
            "fn main() {\r\n    let x = 1;\r\n    let y = 2;\r\n}\r\n",
        )
        .expect("seed CRLF file");

        // read 对模型输出 LF 换行；随后模型以 LF old_text/new_text 调用 edit 应命中并保留 CRLF。
        let read_out = read(
            root,
            HostWorkspaceReadRequest {
                path: "windows.rs".into(),
                max_bytes: None,
                line_offset: 0,
                line_limit: None,
            },
            HostOperation::WorkspaceRead.wire_name(),
            None,
        )
        .expect("read CRLF file");
        let HostWorkspaceReadOutput::Text { content, .. } = read_out else {
            panic!("expected text output");
        };
        assert!(!content.contains('\r'));

        let edited = edit(
            root,
            HostWorkspaceEditRequest {
                path: "windows.rs".into(),
                old_text: Some("    let x = 1;\n    let y = 2;".into()),
                new_text: Some("    let x = 10;\n    let y = 20;".into()),
                replace_all: false,
                edits: Vec::new(),
            },
            HostOperation::WorkspaceEdit.wire_name(),
            None,
        )
        .expect("CRLF multiline edit must succeed");
        assert_eq!(edited.replacements, 1);
        assert_eq!(
            std::fs::read_to_string(&file).expect("read back edited file"),
            "fn main() {\r\n    let x = 10;\r\n    let y = 20;\r\n}\r\n"
        );

        let mismatch = edit(
            root,
            HostWorkspaceEditRequest {
                path: "windows.rs".into(),
                old_text: Some("  let x = 10;\n  let y = 999;".into()),
                new_text: Some("x".into()),
                replace_all: false,
                edits: Vec::new(),
            },
            HostOperation::WorkspaceEdit.wire_name(),
            None,
        )
        .expect_err("wrong indentation/context must still fail");
        assert_eq!(mismatch.code_enum(), Some(WireErrorCode::InvalidInput));
        assert!(
            mismatch
                .hint
                .as_deref()
                .is_some_and(|hint| hint.contains("line 2")),
            "mismatch hint should point to the nearest matching line: {mismatch:?}"
        );
    }

    #[test]
    fn write_enforces_observation_check_when_overwriting_existing_file() {
        use std::{collections::HashMap, sync::Mutex};

        #[derive(Default)]
        struct TestObservationStore(Mutex<HashMap<String, FileObservation>>);

        impl FileObservationStore for TestObservationStore {
            fn remember(&self, observation: FileObservation) {
                self.0
                    .lock()
                    .unwrap()
                    .insert(observation.path.clone(), observation);
            }

            fn load(&self, path: &str) -> Option<FileObservation> {
                self.0.lock().unwrap().get(path).cloned()
            }
        }

        let workspace = tempdir().expect("workspace");
        let root = workspace.path().to_str().expect("utf-8 workspace");
        let store: std::sync::Arc<dyn FileObservationStore> =
            std::sync::Arc::new(TestObservationStore::default());

        // 新建文件不要求先 read，但落盘后会登记 observation。
        let created = write(
            root,
            HostWorkspaceWriteRequest {
                path: "created.txt".into(),
                content: "v1\n".into(),
                create_dirs: false,
            },
            HostOperation::WorkspaceWrite.wire_name(),
            Some(&store),
        )
        .expect("create new file without prior read");
        assert!(created.created);

        // 外部预置的既有文件未经 read 直接覆写必须拒绝。
        let existing = workspace.path().join("existing.txt");
        std::fs::write(&existing, "before\n").expect("seed existing");
        let stale = write(
            root,
            HostWorkspaceWriteRequest {
                path: "existing.txt".into(),
                content: "clobber\n".into(),
                create_dirs: false,
            },
            HostOperation::WorkspaceWrite.wire_name(),
            Some(&store),
        )
        .expect_err("overwriting unread existing file must fail with StaleFile");
        assert_eq!(stale.code_enum(), Some(WireErrorCode::StaleFile));
        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "before\n");

        // read 后即可覆写。
        read(
            root,
            HostWorkspaceReadRequest {
                path: "existing.txt".into(),
                max_bytes: None,
                line_offset: 0,
                line_limit: None,
            },
            HostOperation::WorkspaceRead.wire_name(),
            Some(&store),
        )
        .expect("read existing file");
        let updated = write(
            root,
            HostWorkspaceWriteRequest {
                path: "existing.txt".into(),
                content: "after\n".into(),
                create_dirs: false,
            },
            HostOperation::WorkspaceWrite.wire_name(),
            Some(&store),
        )
        .expect("overwrite observed existing file");
        assert!(!updated.created);
        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "after\n");

        // 外部变更后再次覆写必须再次拒绝。
        std::fs::write(&existing, "external change\n").expect("external write");
        let drifted = write(
            root,
            HostWorkspaceWriteRequest {
                path: "existing.txt".into(),
                content: "stale write\n".into(),
                create_dirs: false,
            },
            HostOperation::WorkspaceWrite.wire_name(),
            Some(&store),
        )
        .expect_err("externally modified file must fail observation check");
        assert_eq!(drifted.code_enum(), Some(WireErrorCode::StaleFile));
        assert_eq!(
            std::fs::read_to_string(&existing).unwrap(),
            "external change\n"
        );
    }

    #[test]
    fn edit_multi_match_reports_exact_one_based_line_numbers() {
        let workspace = tempdir().expect("workspace");
        let root = workspace.path().to_str().expect("utf-8 workspace");
        std::fs::write(
            workspace.path().join("dup.rs"),
            "fn a() {\n    let x = 1;\n}\nfn b() {\n    let x = 1;\n}\nfn c() {\n    let x = \
             1;\n}\n",
        )
        .expect("write dup.rs");

        let error = edit(
            root,
            HostWorkspaceEditRequest {
                path: "dup.rs".into(),
                old_text: Some("let x = 1;".into()),
                new_text: Some("let x = 2;".into()),
                replace_all: false,
                edits: Vec::new(),
            },
            HostOperation::WorkspaceEdit.wire_name(),
            None,
        )
        .expect_err("ambiguous match should fail with line numbers");
        assert!(
            error.message.contains("lines 2, 5, 8"),
            "unexpected error message: {}",
            error.message
        );
    }

    #[test]
    fn glob_samples_balanced_across_subtrees_with_disjoint_pagination() {
        let workspace = tempdir().expect("workspace");
        let root = workspace.path().to_str().expect("utf-8 workspace");
        for dir in ["crates/alpha", "crates/beta", "crates/gamma"] {
            std::fs::create_dir_all(workspace.path().join(dir)).expect("create crate dir");
            for idx in 1..=4 {
                std::fs::write(workspace.path().join(format!("{dir}/f{idx}.rs")), "")
                    .expect("write rs file");
            }
        }

        let page1 = glob(
            root,
            HostWorkspaceGlobRequest {
                max_matches: Some(6),
                ..glob_request("**/*.rs")
            },
            HostOperation::WorkspaceGlob.wire_name(),
        )
        .expect("page 1");
        assert_eq!(page1.total_matches, Some(12));
        assert!(page1.has_more);
        assert_eq!(page1.paths.len(), 6);
        assert!(page1.paths.iter().any(|p| p.starts_with("crates/alpha/")));
        assert!(page1.paths.iter().any(|p| p.starts_with("crates/beta/")));
        assert!(page1.paths.iter().any(|p| p.starts_with("crates/gamma/")));

        let page2 = glob(
            root,
            HostWorkspaceGlobRequest {
                offset: 6,
                max_matches: Some(6),
                ..glob_request("**/*.rs")
            },
            HostOperation::WorkspaceGlob.wire_name(),
        )
        .expect("page 2");
        assert!(!page2.has_more);
        assert_eq!(page2.paths.len(), 6);
        let combined: std::collections::BTreeSet<_> = page1
            .paths
            .iter()
            .chain(page2.paths.iter())
            .cloned()
            .collect();
        assert_eq!(
            combined.len(),
            12,
            "pages must form a disjoint complete partition"
        );
    }
}
