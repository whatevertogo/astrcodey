use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    error::Error,
    fmt::Write as _,
    fs, io,
    path::{Path, PathBuf},
};

use astrcode_protocol::{
    agent_session_link::{AgentSessionLinkDto, AgentSessionUpdateDto},
    http::*,
    wire::*,
};
use serde::Serialize;
use ts_rs::{Config, TS};

const GENERATED_RELATIVE_DIR: &str = "frontend/src/services/generated";
const STAGING_RELATIVE_DIR: &str = "target/protocol-types";

fn main() -> Result<(), Box<dyn Error>> {
    let check = parse_check_arg()?;
    let workspace_root = workspace_root()?;
    let generated_dir = workspace_root.join(GENERATED_RELATIVE_DIR);
    let staging_dir = workspace_root.join(STAGING_RELATIVE_DIR);

    recreate_dir(&staging_dir)?;
    export_types(&staging_dir)?;
    write_wire_values(&staging_dir)?;
    write_index(&staging_dir)?;
    normalize_generated_files(&staging_dir)?;

    if check {
        check_generated_files(&staging_dir, &generated_dir)?;
        println!("TypeScript protocol bindings are up to date");
    } else {
        replace_generated_files(&staging_dir, &generated_dir)?;
        println!("Generated TypeScript protocol bindings in {GENERATED_RELATIVE_DIR}");
    }
    Ok(())
}

fn parse_check_arg() -> Result<bool, io::Error> {
    let mut args = env::args().skip(1);
    match (args.next().as_deref(), args.next()) {
        (None, None) => Ok(false),
        (Some("--check"), None) => Ok(true),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "usage: generate-typescript [--check]",
        )),
    }
}

fn workspace_root() -> Result<PathBuf, io::Error> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .ok_or_else(|| io::Error::other("protocol crate is not inside the workspace"))
}

fn recreate_dir(path: &Path) -> Result<(), io::Error> {
    if path.exists() {
        fs::remove_dir_all(path)?;
    }
    fs::create_dir_all(path)
}

fn export_types(output_dir: &Path) -> Result<(), Box<dyn Error>> {
    // HTTP/SSE JSON numbers arrive in JavaScript as `number`; emitting `bigint`
    // would describe a runtime value that JSON.parse never produces.
    let config = Config::new()
        .with_out_dir(output_dir)
        .with_large_int("number");

    macro_rules! export {
        ($($ty:ty),+ $(,)?) => {
            $(<$ty as TS>::export_all(&config)?;)+
        };
    }

    export!(
        CreateSessionRequest,
        CreateSessionResponseDto,
        DaemonModeDto,
        DaemonClientKindDto,
        DaemonClientCountDto,
        DaemonStatusResponseDto,
        DaemonLeaseEventDto,
        ToolSelectionDto,
        ConfigureSessionToolsRequest,
        ConfigureSessionToolsResponse,
        PromptAttachmentDto,
        PromptRequest,
        ToolApprovalRequest,
        ToolApprovalDto,
        PromptSubmitResponse,
        CompactSessionRequest,
        CompactSessionResponse,
        CommandInvokeRequest,
        CommandInvokeResponse,
        CommandCompletionRequest,
        CommandCompletionResponse,
        CommandCompletionItemDto,
        SlashCommandListResponseDto,
        KeybindingDto,
        SlashCommandInfoDto,
        ForkSessionRequest,
        SessionListItemDto,
        SessionListResponseDto,
        ConversationCursorDto,
        ConversationTimelineCursorDto,
        ConversationStateResponseDto,
        ConversationItemsPageResponseDto,
        ConversationControlStateDto,
        LlmRetryStatusDto,
        ConversationBlockDto,
        ConversationBlockStatusDto,
        ToolCallStatusDto,
        ConversationStreamEnvelopeDto,
        ConversationDeltaDto,
        ConversationErrorEnvelopeDto,
        DeleteProjectResponseDto,
        ConfigViewResponseDto,
        ExtensionStateDto,
        CustomEventDeclarationDto,
        CustomEventSourceFilterDto,
        CustomEventSubscriptionDto,
        CustomEventConsumerActionDto,
        CustomEventConsumerControlRequest,
        CustomEventConsumerStatusDto,
        CustomEventConsumerListResponseDto,
        ExtensionDeclarationDto,
        ExtensionServiceDependencyDto,
        ExtensionDependencyKindDto,
        ExtensionServiceBlockDto,
        ToolDefinitionDto,
        ExtensionHttpRouteDto,
        WorkbenchViewDto,
        WorkbenchViewSurfaceDto,
        ExtensionDiagnosticsDto,
        ExtensionStageDiagnosticsDto,
        ExtensionListResponseDto,
        ExtensionReloadResponseDto,
        SetExtensionEnabledRequest,
        SetExtensionEnabledResponseDto,
        ProfileCapabilitiesDto,
        ProfileDto,
        ProfileModelInputDto,
        UpsertProfileRequest,
        UpsertProfileResponseDto,
        FetchProfileModelsRequest,
        RemoteModelDto,
        FetchProfileModelsResponseDto,
        ProviderCatalogResponseDto,
        ProviderSpecDto,
        ProviderEndpointPresetDto,
        ProviderSpecCapabilitiesDto,
        RemoveProfileRequest,
        RemoveProfileResponseDto,
        ModelLimitSourceDto,
        ModelOptionsDto,
        ModelDto,
        ThinkingConfigDto,
        ThinkingCapabilityDto,
        UpdateModelOptionsRequest,
        UpdateModelOptionsResponseDto,
        UpdateActiveSelectionRequest,
        UpdateActiveSelectionResponseDto,
        ConfigureSessionModelRequest,
        SessionModelResponseDto,
        ConfigReloadResponseDto,
        CurrentModelResponseDto,
        AvailableModelDto,
        ModelListResponseDto,
        ModelTestRequest,
        ModelTestResponseDto,
        AgentSessionLinkDto,
        AgentSessionUpdateDto,
        PhaseDto,
        ToolOutputStreamDto,
        ApprovalDecisionDto,
        ApprovalModeDto,
        CommandAvailabilityDto,
        ExtensionSourceDto,
        ExtensionStageStatusDto,
        ExtensionHttpMethodDto,
        ProviderWireFormatDto,
        ProviderAuthSchemeDto,
        PromptCacheRetentionDto,
        AgentSessionStatusDto,
        ExtensionCapabilityDto,
        ToolOriginDto,
        DirectoryEntryDto,
        DirectoryRootDto,
        ListDirectoriesResponseDto,
        CreateDirectoryRequest,
        CreateDirectoryResponseDto,
        WorkspaceTreeEntryKindDto,
        WorkspaceTreeEntryDto,
        WorkspaceTreeResponseDto,
        WorkspaceFileResponseDto,
        WriteWorkspaceFileRequest,
        WriteWorkspaceFileResponseDto,
        WorkspaceSearchItemDto,
        WorkspaceSearchResponseDto,
        WorkspaceChangeSourceDto,
        WorkspaceChangeStatusDto,
        WorkspaceFileChangeDto,
        WorkspaceChangesResponseDto,
        WorkspaceFileDiffResponseDto,
        WorkbenchPlacementDto,
    );
    Ok(())
}

fn write_wire_values(output_dir: &Path) -> Result<(), Box<dyn Error>> {
    let mut output = String::from("// This file is generated. Do not edit.\n\n");
    push_wire_values(&mut output, "PHASES", PhaseDto::ALL)?;
    push_wire_values(&mut output, "TOOL_OUTPUT_STREAMS", ToolOutputStreamDto::ALL)?;
    push_wire_values(&mut output, "APPROVAL_DECISIONS", ApprovalDecisionDto::ALL)?;
    push_wire_values(&mut output, "APPROVAL_MODES", ApprovalModeDto::ALL)?;
    push_wire_values(
        &mut output,
        "COMMAND_AVAILABILITIES",
        CommandAvailabilityDto::ALL,
    )?;
    push_wire_values(&mut output, "EXTENSION_SOURCES", ExtensionSourceDto::ALL)?;
    push_wire_values(
        &mut output,
        "EXTENSION_STAGE_STATUSES",
        ExtensionStageStatusDto::ALL,
    )?;
    push_wire_values(
        &mut output,
        "EXTENSION_HTTP_METHODS",
        ExtensionHttpMethodDto::ALL,
    )?;
    push_wire_values(
        &mut output,
        "PROVIDER_WIRE_FORMATS",
        ProviderWireFormatDto::ALL,
    )?;
    push_wire_values(
        &mut output,
        "PROVIDER_AUTH_SCHEMES",
        ProviderAuthSchemeDto::ALL,
    )?;
    push_wire_values(
        &mut output,
        "PROMPT_CACHE_RETENTIONS",
        PromptCacheRetentionDto::ALL,
    )?;
    push_wire_values(
        &mut output,
        "AGENT_SESSION_STATUSES",
        AgentSessionStatusDto::ALL,
    )?;
    push_wire_values(
        &mut output,
        "EXTENSION_CAPABILITIES",
        ExtensionCapabilityDto::ALL,
    )?;
    push_wire_values(&mut output, "TOOL_ORIGINS", ToolOriginDto::ALL)?;
    push_wire_values(
        &mut output,
        "BLOCK_STATUSES",
        ConversationBlockStatusDto::ALL,
    )?;
    push_wire_values(&mut output, "TOOL_CALL_STATUSES", ToolCallStatusDto::ALL)?;
    fs::write(output_dir.join("wire-values.ts"), output)?;
    Ok(())
}

fn push_wire_values<T: Serialize>(
    output: &mut String,
    name: &str,
    values: &[T],
) -> Result<(), Box<dyn Error>> {
    let values = serde_json::to_string(values)?;
    writeln!(output, "export const {name} = {values} as const")?;
    Ok(())
}

fn write_index(output_dir: &Path) -> Result<(), io::Error> {
    let files = directory_files(output_dir)?;
    let mut output = String::from("// This file is generated. Do not edit.\n\n");
    for name in files.keys() {
        if name.contains('/') {
            continue;
        }
        let Some(type_name) = name.strip_suffix(".ts") else {
            continue;
        };
        if type_name != "wire-values" {
            writeln!(output, "export type {{ {type_name} }} from './{type_name}'")
                .map_err(io::Error::other)?;
        }
    }
    output.push_str("export * from './wire-values'\n");
    fs::write(output_dir.join("index.ts"), output)
}

fn normalize_generated_files(output_dir: &Path) -> Result<(), io::Error> {
    for (name, bytes) in directory_files(output_dir)? {
        let source = String::from_utf8(bytes).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("generated TypeScript is not UTF-8: {name}: {error}"),
            )
        })?;
        let mut normalized = source
            .lines()
            .map(str::trim_end)
            .collect::<Vec<_>>()
            .join("\n");
        if source.ends_with('\n') {
            normalized.push('\n');
        }
        fs::write(output_dir.join(name), normalized)?;
    }
    Ok(())
}

fn check_generated_files(staging: &Path, committed: &Path) -> Result<(), io::Error> {
    let actual = directory_files(staging)?;
    let expected = directory_files(committed)?;
    if actual == expected {
        return Ok(());
    }

    let names: BTreeSet<_> = actual.keys().chain(expected.keys()).collect();
    let changed = names
        .into_iter()
        .filter(|name| actual.get(*name) != expected.get(*name))
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    Err(io::Error::other(format!(
        "generated TypeScript protocol bindings are stale: {changed}; run `npm run \
         generate:protocol`"
    )))
}

fn replace_generated_files(staging: &Path, committed: &Path) -> Result<(), io::Error> {
    let parent = committed
        .parent()
        .ok_or_else(|| io::Error::other("generated directory has no parent"))?;
    let dir_name = committed
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| io::Error::other("generated directory has invalid UTF-8 name"))?;
    fs::create_dir_all(parent)?;

    let pid = std::process::id();
    let temp_dir = parent.join(format!(".{dir_name}.tmp.{pid}"));
    let backup_dir = parent.join(format!(".{dir_name}.bak.{pid}"));

    // Stage into a sibling directory on the same filesystem so the final swap stays atomic
    // and never suffers cross-device rename failures after deleting committed files.
    recreate_dir(&temp_dir)?;
    let staged_files = directory_files(staging)?;
    for (relative_name, bytes) in staged_files {
        let dest = temp_dir.join(relative_name);
        if let Some(dest_parent) = dest.parent() {
            fs::create_dir_all(dest_parent)?;
        }
        if let Err(err) = fs::write(&dest, bytes) {
            let _ = fs::remove_dir_all(&temp_dir);
            return Err(err);
        }
    }

    if backup_dir.exists() {
        fs::remove_dir_all(&backup_dir)?;
    }

    let had_committed = committed.exists();
    if had_committed && let Err(err) = fs::rename(committed, &backup_dir) {
        let _ = fs::remove_dir_all(&temp_dir);
        return Err(err);
    }

    if let Err(err) = fs::rename(&temp_dir, committed) {
        if had_committed && backup_dir.exists() {
            let _ = fs::rename(&backup_dir, committed);
        }
        let _ = fs::remove_dir_all(&temp_dir);
        return Err(err);
    }

    if had_committed && backup_dir.exists() {
        fs::remove_dir_all(&backup_dir)?;
    }
    if staging.exists() {
        let _ = fs::remove_dir_all(staging);
    }
    Ok(())
}

fn directory_files(directory: &Path) -> Result<BTreeMap<String, Vec<u8>>, io::Error> {
    if !directory.is_dir() {
        return Ok(BTreeMap::new());
    }

    let mut files = BTreeMap::new();
    collect_directory_files(directory, directory, &mut files)?;
    Ok(files)
}

fn collect_directory_files(
    root: &Path,
    directory: &Path,
    files: &mut BTreeMap<String, Vec<u8>>,
) -> Result<(), io::Error> {
    for entry in fs::read_dir(directory)? {
        let path = entry?.path();
        if path.is_dir() {
            collect_directory_files(root, &path, files)?;
            continue;
        }
        if !path.is_file() {
            continue;
        }

        let relative = path
            .strip_prefix(root)
            .map_err(|_| io::Error::other("generated file is outside its output directory"))?;
        let name = relative
            .to_str()
            .ok_or_else(|| io::Error::other("generated filename is not UTF-8"))?
            .replace(std::path::MAIN_SEPARATOR, "/");
        files.insert(name, fs::read(path)?);
    }
    Ok(())
}
