// HTTP wire contracts come from Rust-generated bindings. Local interfaces are
// limited to frontend state and the strictly decoded conversation/SSE model.

import type {
  AgentSessionLinkDto,
  AgentSessionStatusDto,
  AgentSessionUpdateDto,
  ApprovalDecisionDto,
  ApprovalModeDto,
  AvailableModelDto,
  CommandCompletionItemDto,
  CommandCompletionResponse as CommandCompletionResponseDto,
  CommandInvokeResponse,
  ConfigViewResponseDto,
  ConfigureSessionModelRequest,
  ConversationBlockStatusDto,
  ConversationCursorDto,
  ConversationTimelineCursorDto,
  CreateDirectoryRequest,
  CreateDirectoryResponseDto,
  CreateSessionResponseDto,
  CurrentModelResponseDto,
  DirectoryEntryDto,
  DirectoryRootDto,
  ExtensionStateDto,
  FetchProfileModelsResponseDto,
  KeybindingDto,
  ListDirectoriesResponseDto,
  LlmRetryStatusDto,
  ModelDto,
  ModelTestRequest,
  ModelTestResponseDto,
  PhaseDto,
  ProfileCapabilitiesDto,
  ProfileDto,
  ProfileModelInputDto,
  PromptAttachmentDto,
  PromptSubmitResponse as PromptSubmitResponseDto,
  ProviderAuthSchemeDto,
  ProviderCatalogResponseDto,
  ProviderSpecDto,
  ProviderWireFormatDto,
  RemoteModelDto,
  RemoveProfileResponseDto,
  SessionListItemDto,
  SessionListResponseDto,
  SessionModelResponseDto,
  SlashCommandInfoDto,
  SlashCommandListResponseDto,
  ToolCallStatusDto,
  ToolApprovalDto,
  ToolOutputStreamDto,
  UpdateModelOptionsRequest,
  UpdateWebSearchConfigRequest,
  UpsertProfileRequest,
  UpsertProfileResponseDto,
  WebSearchConfigViewDto,
  WorkbenchViewDto,
  WorkbenchViewSurfaceDto,
} from './generated'

export {
  AGENT_SESSION_STATUSES,
  APPROVAL_DECISIONS,
  BLOCK_STATUSES,
  PHASES,
  TOOL_CALL_STATUSES,
  TOOL_OUTPUT_STREAMS,
} from './generated'

export type Phase = PhaseDto
export type ToolOutputStream = ToolOutputStreamDto
type BlockStatus = ConversationBlockStatusDto
export type ToolCallStatus = ToolCallStatusDto
export type ApprovalMode = ApprovalModeDto
type ApprovalDecision = ApprovalDecisionDto
export type ToolApproval = ToolApprovalDto

export function toolCallHasError(status: ToolCallStatus): boolean {
  return status === 'failed' || status === 'interrupted'
}

export function toolCallIsTerminal(status: ToolCallStatus): boolean {
  return (
    status === 'complete' ||
    status === 'failed' ||
    status === 'cancelled' ||
    status === 'interrupted'
  )
}

export type {
  CommandInvokeResponse,
  ConfigureSessionModelRequest,
  CreateDirectoryRequest,
  FetchProfileModelsResponseDto,
  ModelDto,
  ModelTestRequest,
  ProfileCapabilitiesDto,
  ProfileModelInputDto,
  RemoteModelDto,
  UpdateModelOptionsRequest,
  UpdateWebSearchConfigRequest,
  UpsertProfileRequest,
  UpsertProfileResponseDto,
}

// ── Request/Response ──

export type CreateSessionResponse = CreateSessionResponseDto

export type PromptAttachmentWire = PromptAttachmentDto

export interface PromptAttachment {
  id: string
  file: File
  filename: string
  mediaType: string
  previewUrl: string
}

export type PromptSubmitResponse = PromptSubmitResponseDto

export type SlashCommandInfo = SlashCommandInfoDto

export type CommandCompletionItem = CommandCompletionItemDto

export type CommandCompletionResponse = CommandCompletionResponseDto

export type KeybindingInfo = KeybindingDto

export type SlashCommandListResponse = SlashCommandListResponseDto

// ── Session List ──

export type SessionListItem = SessionListItemDto

export type SessionListResponse = SessionListResponseDto

export interface SessionListQuery {
  q?: string
  workingDir?: string
  parentSessionId?: string
  modelId?: string
  phase?: Phase
  includeSubagents?: boolean
  limit?: number
  offset?: number
}

// ── Conversation Snapshot ──

export type AgentSessionStatus = AgentSessionStatusDto

export type AgentSessionLink = AgentSessionLinkDto & {
  phase?: Phase
  currentTool?: string
}

export type AgentSessionUpdate = AgentSessionUpdateDto

export type ConversationCursor = ConversationCursorDto

export interface ConversationControlState {
  phase: Phase
  canSubmitPrompt: boolean
  canRequestCompact: boolean
  activeTurnId?: string
  retryStatus?: LlmRetryStatusDto
}

export type ConversationBlock =
  | {
      kind: 'user'
      id: string
      text: string
      attachments: PromptAttachmentWire[]
    }
  | {
      kind: 'assistant'
      id: string
      text: string
      reasoningContent?: string
      storageSeq?: number
      status: BlockStatus
    }
  | {
      kind: 'toolCall'
      id: string
      name: string
      arguments: string
      argumentsJson?: Record<string, unknown>
      text: string
      status: ToolCallStatus
      metadata?: Record<string, unknown>
      approval?: ToolApproval
    }
  | { kind: 'error'; id: string; message: string }
  | { kind: 'recap'; id: string; text: string; source: string }
  | { kind: 'systemNote'; id: string; text: string }
  | {
      kind: 'compactSummary'
      id: string
      summary: string
      trigger: string
      preTokens: number
      postTokens: number
      transcriptPath?: string
    }

export interface ConversationSnapshot {
  sessionId: string
  sessionTitle: string
  cursor: ConversationCursor
  control: ConversationControlState
  blocks: ConversationBlock[]
  agentSessions: AgentSessionLink[]
}

export interface ConversationState {
  sessionId: string
  sessionTitle: string
  cursor: ConversationCursor
  control: ConversationControlState
  transientBlocks: ConversationBlock[]
  agentSessions: AgentSessionLink[]
}

export interface ConversationItemsPage {
  items: ConversationBlock[]
  olderCursor?: ConversationTimelineCursorDto
  hasOlder: boolean
  snapshotCursor: ConversationCursor
}

// ── SSE Stream ──

export interface ConversationStreamEnvelope {
  sessionId: string
  cursor: ConversationCursor
  delta: ConversationDelta
}

export interface AskUserOption {
  label: string
  description: string
  preview?: string
  recommended?: boolean
}

export interface AskUserQuestion {
  question: string
  header: string
  options: AskUserOption[]
  multiSelect?: boolean
}

export interface PendingAskUserQuestion {
  sessionId: string
  callId: string
  questions: AskUserQuestion[]
  metadata?: { source?: string }
  autoSelectAt?: number
  serverTime?: number
  receivedAtMonotonic: number
}

export interface PendingAskUserQuestionsResponse {
  questions: PendingAskUserQuestion[]
}

export type ConversationDelta =
  | { kind: 'toolArgumentsDelta'; callId: string; delta: string }
  | { kind: 'toolExecutionStarted'; callId: string }
  | { kind: 'toolCallPreviewDiscarded'; callId: string }
  | {
      kind: 'toolCallSettled'
      callId: string
      status: ToolCallStatus
      text: string
      metadata?: Record<string, unknown>
    }
  | { kind: 'appendBlock'; block: ConversationBlock }
  | {
      kind: 'appendTransientBlock'
      turnId: string
      block: ConversationBlock
    }
  | { kind: 'clearTransientBlocks'; turnId: string }
  | { kind: 'patchBlock'; blockId: string; textDelta: string }
  | { kind: 'finalizeBlock'; block: ConversationBlock }
  | { kind: 'updateControlState'; control: ConversationControlState }
  | { kind: 'rehydrateRequired' }
  | {
      kind: 'toolOutput'
      callId: string
      stream: ToolOutputStream
      delta: string
    }
  | { kind: 'thinkingDelta'; blockId: string; delta: string }
  | {
      kind: 'patchArguments'
      blockId: string
      arguments: string
      argumentsJson?: Record<string, unknown>
    }
  | { kind: 'agentSessionUpdated'; agentSession: AgentSessionUpdate }
  | { kind: 'agentSessionRemoved'; childSessionId: string }
  | { kind: 'statusItemUpdate'; id: string; text: string }
  | { kind: 'extensionRegistryChanged' }
  | {
      kind: 'customEvent'
      extensionId: string
      eventType: string
      schemaVersion: number
      payload: unknown
    }
  | {
      kind: 'toolApprovalRequested'
      approval: ToolApproval
    }
  | {
      kind: 'toolApprovalResolved'
      callId: string
      decision: ApprovalDecision
    }

// ── Config / Models ──

export type ProfileView = ProfileDto

export type ProviderWireFormat = ProviderWireFormatDto
export type ProviderAuthScheme = ProviderAuthSchemeDto

export type ConfigView = ConfigViewResponseDto

export type WebSearchConfigView = WebSearchConfigViewDto

export type ProviderCatalogView = ProviderCatalogResponseDto

export type ProviderSpecView = ProviderSpecDto

export type RemoveProfileResponse = RemoveProfileResponseDto

export type ExtensionStateView = ExtensionStateDto

export type CurrentModelInfo = CurrentModelResponseDto
export type SessionModelInfo = SessionModelResponseDto
export type AvailableModel = AvailableModelDto
export type ModelTestResult = ModelTestResponseDto

// ── Filesystem ──

export type DirectoryEntry = DirectoryEntryDto
export type DirectoryRoot = DirectoryRootDto
export type ListDirectoriesResponse = ListDirectoriesResponseDto
export type CreateDirectoryResponse = CreateDirectoryResponseDto

// ── Extension Workbench ──

export type WorkbenchViewInfo = WorkbenchViewDto
export type WorkbenchViewSurface = WorkbenchViewSurfaceDto
