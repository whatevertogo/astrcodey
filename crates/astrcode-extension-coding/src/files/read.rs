use std::{collections::BTreeMap, fmt::Write as _, path::Path};

use astrcode_extension_sdk::{
    WireErrorCode,
    extension::{ExtensionCall, ExtensionError, ToolContext, ToolHandler, ToolPlanContext},
    host::{
        HOST_WORKSPACE_MAX_FILE_BYTES, HostWorkspaceListRequest, HostWorkspaceReadOutput,
        HostWorkspaceReadRequest,
    },
    hostpaths::resolve_path,
    tool::{
        ReadToolInlinePayload, ResourceAccess, ToolDefinition, ToolExecutionResult, ToolOrigin,
        ToolPlan, ToolResult,
    },
};
use serde::Deserialize;

use crate::invalid_input;

const DEFAULT_MAX_CHARS: usize = 20_000;
const MAX_RETURNED_CHARS: usize = 30_000;
const DIRECTORY_LIST_DEPTH: usize = 2;
const DIRECTORY_LIST_LIMIT: usize = 200;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReadArgs {
    path: String,
    #[serde(default)]
    max_chars: Option<usize>,
    #[serde(default)]
    char_offset: Option<usize>,
    #[serde(default)]
    start_line: Option<usize>,
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    limit: Option<usize>,
}

impl ReadArgs {
    fn effective_line_offset(&self) -> usize {
        self.start_line
            .map(|line| line.saturating_sub(1))
            .or(self.offset)
            .unwrap_or(0)
    }
}

pub(super) struct ReadHandler;

#[async_trait::async_trait]
impl ToolHandler for ReadHandler {
    async fn plan(&self, context: ToolPlanContext) -> Result<ToolPlan, ExtensionError> {
        reject_max_bytes(context.raw_arguments())?;
        let args: ReadArgs = context.arguments()?;
        validate(&args)?;
        let path = resolve_path(context.working_dir(), Path::new(&args.path));
        Ok(ToolPlan::new([
            ResourceAccess::read_file(path.clone()),
            ResourceAccess::search_file(path, true),
        ]))
    }

    async fn execute(&self, context: ToolContext) -> Result<ToolExecutionResult, ExtensionError> {
        reject_max_bytes(context.raw_arguments())?;
        let args: ReadArgs = context.arguments()?;
        validate(&args)?;
        let result = read_workspace(&context, &args).await?;
        Ok(result.into())
    }
}

fn reject_max_bytes(arguments: &serde_json::Value) -> Result<(), ExtensionError> {
    if arguments.get("maxBytes").is_some() {
        return Err(invalid_input(
            "maxBytes is not a read argument",
            "use maxChars for workspace files; use read_tool_result with artifactId and maxBytes \
             for persisted tool results",
        ));
    }
    Ok(())
}

async fn read_workspace(
    context: &ToolContext,
    args: &ReadArgs,
) -> Result<ToolResult, ExtensionError> {
    let workspace = context.host().workspace()?;
    let output = match workspace
        .read(HostWorkspaceReadRequest {
            path: args.path.clone(),
            max_bytes: Some(HOST_WORKSPACE_MAX_FILE_BYTES as u64),
            line_offset: args.effective_line_offset(),
            line_limit: args.limit,
        })
        .await
    {
        Ok(output) => output,
        Err(error) if error.code_enum() == Some(WireErrorCode::InvalidInput) => match workspace
            .list(HostWorkspaceListRequest {
                path: args.path.clone(),
                depth: DIRECTORY_LIST_DEPTH,
                limit: Some(DIRECTORY_LIST_LIMIT),
            })
            .await
        {
            Ok(listed) => return Ok(render_directory_listing(listed)),
            Err(list_error) if list_error.code_enum() == Some(WireErrorCode::InvalidInput) => {
                return Ok(
                    ToolResult::error(error.message).with_metadata(BTreeMap::from([(
                        "path".into(),
                        serde_json::json!(args.path),
                    )])),
                );
            },
            Err(list_error) => return Err(list_error.into()),
        },
        Err(error) => return Err(error.into()),
    };
    match output {
        HostWorkspaceReadOutput::Text {
            content,
            bytes,
            total_lines,
            line_offset,
            returned_lines,
            has_more_lines,
        } => Ok(render_text(
            args,
            TextReadOutput {
                content,
                bytes,
                total_lines,
                line_offset,
                returned_lines,
                has_more_lines,
            },
        )),
        HostWorkspaceReadOutput::Image {
            media_type,
            data_base64,
            bytes,
        } => {
            let content = ReadToolInlinePayload::image(&media_type, data_base64)
                .to_content_string()
                .map_err(|error| ExtensionError::Internal(error.to_string()))?;
            Ok(ToolResult::success(content).with_metadata(BTreeMap::from([
                ("path".into(), serde_json::json!(args.path)),
                ("bytes".into(), serde_json::json!(bytes)),
                ("fileType".into(), serde_json::json!("image")),
                ("mediaType".into(), serde_json::json!(media_type)),
            ])))
        },
        HostWorkspaceReadOutput::Binary { bytes } => Ok(ToolResult::success(format!(
            "Binary file: {}",
            args.path
        ))
        .with_metadata(BTreeMap::from([
            ("path".into(), serde_json::json!(args.path)),
            ("bytes".into(), serde_json::json!(bytes)),
            ("binary".into(), serde_json::json!(true)),
        ]))),
    }
}

struct TextReadOutput {
    content: String,
    bytes: usize,
    total_lines: usize,
    line_offset: usize,
    returned_lines: usize,
    has_more_lines: bool,
}

fn render_text(args: &ReadArgs, text: TextReadOutput) -> ToolResult {
    let TextReadOutput {
        content,
        bytes,
        total_lines,
        line_offset,
        returned_lines,
        has_more_lines,
    } = text;
    let max_chars = args.max_chars.unwrap_or(DEFAULT_MAX_CHARS);
    let char_offset = args.char_offset.unwrap_or(0);
    let (mut content, returned_chars, char_more) =
        render_numbered_window(&content, line_offset, char_offset, max_chars);
    let next_char_offset = char_more.then_some(char_offset.saturating_add(returned_chars));
    let next_line_offset = has_more_lines.then_some(line_offset.saturating_add(returned_lines));
    if let Some(next_char_offset) = next_char_offset {
        let _ = write!(
            content,
            "\n\n[Output truncated. Continue with read using charOffset={next_char_offset}.]"
        );
    } else if let Some(next_line_offset) = next_line_offset {
        let next_start_line = next_line_offset.saturating_add(1);
        let _ = write!(
            content,
            "\n\n[More lines are available. Continue with read using startLine={next_start_line} \
             and charOffset=0.]"
        );
    }
    ToolResult::success(content).with_metadata(BTreeMap::from([
        ("path".into(), serde_json::json!(args.path)),
        ("bytes".into(), serde_json::json!(bytes)),
        ("totalLines".into(), serde_json::json!(total_lines)),
        ("shownLines".into(), serde_json::json!(returned_lines)),
        (
            "startLine".into(),
            serde_json::json!(line_offset.saturating_add(1)),
        ),
        ("offset".into(), serde_json::json!(line_offset)),
        ("nextOffset".into(), serde_json::json!(next_line_offset)),
        (
            "nextStartLine".into(),
            serde_json::json!(next_line_offset.map(|value| value.saturating_add(1))),
        ),
        ("charOffset".into(), serde_json::json!(char_offset)),
        ("maxChars".into(), serde_json::json!(max_chars)),
        ("returnedChars".into(), serde_json::json!(returned_chars)),
        ("nextCharOffset".into(), serde_json::json!(next_char_offset)),
        (
            "hasMore".into(),
            serde_json::json!(char_more || has_more_lines),
        ),
        (
            "truncated".into(),
            serde_json::json!(char_more || has_more_lines),
        ),
        ("lineTruncated".into(), serde_json::json!(has_more_lines)),
        ("charTruncated".into(), serde_json::json!(char_more)),
    ]))
}

fn render_directory_listing(
    listed: astrcode_extension_sdk::host::HostWorkspaceListOutput,
) -> ToolResult {
    let mut lines = Vec::with_capacity(listed.entries.len() + 2);
    lines.push(format!(
        "Directory listing for {} (depth={DIRECTORY_LIST_DEPTH}, {} entries):",
        listed.path, listed.returned_entries
    ));
    for entry in &listed.entries {
        if entry.kind == "directory" {
            lines.push(format!("{}/", entry.path));
        } else if let Some(bytes) = entry.bytes {
            lines.push(format!("{} ({bytes} B)", entry.path));
        } else {
            lines.push(entry.path.clone());
        }
    }
    if listed.truncated {
        lines.push(
            "\n[Listing truncated; use `glob` or `read` on a subdirectory to narrow scope.]"
                .to_owned(),
        );
    }
    ToolResult::success(lines.join("\n")).with_metadata(BTreeMap::from([
        ("path".into(), serde_json::json!(listed.path)),
        ("fileType".into(), serde_json::json!("directory")),
        (
            "returnedEntries".into(),
            serde_json::json!(listed.returned_entries),
        ),
        ("truncated".into(), serde_json::json!(listed.truncated)),
    ]))
}

struct CharWindow {
    skip_remaining: usize,
    take_remaining: usize,
    output: String,
    returned_chars: usize,
    has_more: bool,
}

impl CharWindow {
    fn new(offset: usize, max: usize, capacity_hint: usize) -> Self {
        Self {
            skip_remaining: offset,
            take_remaining: max,
            output: String::with_capacity(capacity_hint),
            returned_chars: 0,
            has_more: false,
        }
    }

    /// Appends a slice into the `[offset, offset + max)` char window.
    /// Returns `true` once the window is full and at least one extra char was observed.
    fn push_str(&mut self, mut s: &str) -> bool {
        if self.has_more || s.is_empty() {
            return self.has_more;
        }
        if self.skip_remaining > 0 {
            if s.is_ascii() {
                if s.len() <= self.skip_remaining {
                    self.skip_remaining -= s.len();
                    return false;
                }
                s = &s[self.skip_remaining..];
                self.skip_remaining = 0;
            } else {
                let mut byte_start = None;
                for (byte_idx, _) in s.char_indices() {
                    if self.skip_remaining == 0 {
                        byte_start = Some(byte_idx);
                        break;
                    }
                    self.skip_remaining -= 1;
                }
                let Some(start) = byte_start else {
                    return false;
                };
                s = &s[start..];
            }
        }
        if s.is_empty() {
            return false;
        }
        if self.take_remaining == 0 {
            self.has_more = true;
            return true;
        }
        if s.is_ascii() {
            if s.len() <= self.take_remaining {
                self.output.push_str(s);
                self.take_remaining -= s.len();
                self.returned_chars += s.len();
                return false;
            }
            self.output.push_str(&s[..self.take_remaining]);
            self.returned_chars += self.take_remaining;
            self.take_remaining = 0;
            self.has_more = true;
            return true;
        }
        let mut taken = 0usize;
        for (byte_idx, _) in s.char_indices() {
            if taken == self.take_remaining {
                self.output.push_str(&s[..byte_idx]);
                self.returned_chars += taken;
                self.take_remaining = 0;
                self.has_more = true;
                return true;
            }
            taken += 1;
        }
        self.output.push_str(s);
        self.returned_chars += taken;
        self.take_remaining -= taken;
        false
    }
}

fn render_numbered_window(
    content: &str,
    line_offset: usize,
    char_offset: usize,
    max_chars: usize,
) -> (String, usize, bool) {
    let mut window = CharWindow::new(
        char_offset,
        max_chars,
        content.len().min(max_chars.saturating_mul(2)),
    );
    let mut prefix = String::with_capacity(16);
    for (index, line) in content.lines().enumerate() {
        if index > 0 && window.push_str("\n") {
            break;
        }
        prefix.clear();
        let _ = write!(&mut prefix, "{:>6}\t", line_offset + index + 1);
        if window.push_str(&prefix) || window.push_str(line) {
            break;
        }
    }
    (window.output, window.returned_chars, window.has_more)
}

fn validate(args: &ReadArgs) -> Result<(), ExtensionError> {
    if args.path.trim().is_empty() {
        return Err(invalid_input(
            "path cannot be empty",
            "follow the read tool parameter schema",
        ));
    }
    if args
        .max_chars
        .is_some_and(|value| value == 0 || value > MAX_RETURNED_CHARS)
    {
        return Err(invalid_input(
            "maxChars must be between 1 and 30000",
            "follow the read tool parameter schema",
        ));
    }
    if args.start_line == Some(0) {
        return Err(invalid_input(
            "startLine must be at least 1",
            "startLine is 1-based to match displayed line numbers (use 1 for the first line)",
        ));
    }
    if args.start_line.is_some() && args.offset.is_some() {
        return Err(invalid_input(
            "use either startLine or offset, not both",
            "prefer startLine (1-based) to match displayed line numbers",
        ));
    }
    if args.limit == Some(0) {
        return Err(invalid_input(
            "limit must be greater than zero",
            "follow the read tool parameter schema",
        ));
    }
    Ok(())
}

pub(super) fn definition() -> ToolDefinition {
    ToolDefinition {
        name: "read".into(),
        description: concat!(
            "Read a file with 1-based line numbers, or list a directory (2 levels). MUST `read` \
             before `edit`.\n\n",
            "When NOT to use:\n- Repo-wide content search → `grep` first\n\n",
            "Tips:\n- Use `read_tool_result` for a persisted result artifact ID\n",
            "- Copy text without line-number prefixes; paginate large files via `startLine` \
             (1-based) and `limit`."
        )
        .into(),
        strict: true,
        origin: ToolOrigin::Bundled,
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Workspace file or directory path." },
                "maxChars": { "type": "integer", "minimum": 1, "maximum": 30000, "description": "Maximum returned characters." },
                "charOffset": { "type": "integer", "minimum": 0, "description": "Character offset for pagination." },
                "startLine": { "type": "integer", "minimum": 1, "description": "Start line, 1-based (matches displayed line numbers)." },
                "limit": { "type": "integer", "minimum": 1, "description": "Maximum lines to return." }
            },
            "required": ["path"],
            "additionalProperties": false
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn max_bytes_reports_the_correct_reader_and_unit() {
        let error = reject_max_bytes(&serde_json::json!({
            "path": "result-deadbeef.txt",
            "maxBytes": 30_000
        }))
        .expect_err("read must not reinterpret a byte budget as characters");

        let ExtensionError::InvalidInput {
            message,
            hint: Some(hint),
            ..
        } = error
        else {
            panic!("expected structured invalid input");
        };
        assert!(message.contains("maxBytes"));
        assert!(hint.contains("maxChars"));
        assert!(hint.contains("read_tool_result"));
    }

    #[test]
    fn start_line_is_one_based_and_mutually_exclusive_with_offset() {
        let one_based = ReadArgs {
            path: "src/lib.rs".into(),
            max_chars: None,
            char_offset: None,
            start_line: Some(10),
            offset: None,
            limit: Some(5),
        };
        assert!(validate(&one_based).is_ok());
        assert_eq!(one_based.effective_line_offset(), 9);

        let zero_start = ReadArgs {
            start_line: Some(0),
            ..one_based
        };
        assert!(validate(&zero_start).is_err());

        let both = ReadArgs {
            path: "src/lib.rs".into(),
            max_chars: None,
            char_offset: None,
            start_line: Some(1),
            offset: Some(0),
            limit: None,
        };
        assert!(validate(&both).is_err());

        let schema_props = &definition().parameters["properties"];
        assert_eq!(schema_props["startLine"]["minimum"], 1);
        assert!(schema_props.get("offset").is_none());
    }

    #[test]
    fn render_numbered_window_matches_full_render_and_slice() {
        let input = "alpha\n界beta\ngamma\n";
        let full = input
            .lines()
            .enumerate()
            .map(|(i, line)| format!("{:>6}\t{line}", 10 + i + 1))
            .collect::<Vec<_>>()
            .join("\n");
        let full_chars: Vec<char> = full.chars().collect();
        for offset in [0, 3, 7, 13, 15, full_chars.len(), full_chars.len() + 5] {
            for max in [1, 5, 10, 100] {
                let expected: String = full_chars.iter().skip(offset).take(max).collect();
                let expected_returned = expected.chars().count();
                let expected_more = full_chars.len() > offset + expected_returned;
                let (actual, returned, more) = render_numbered_window(input, 10, offset, max);
                assert_eq!(actual, expected, "offset={offset}, max={max}");
                assert_eq!(returned, expected_returned, "offset={offset}, max={max}");
                assert_eq!(more, expected_more, "offset={offset}, max={max}");
            }
        }
    }
}
