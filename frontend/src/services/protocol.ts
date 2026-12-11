import type { ConversationBlockDto, ConversationDeltaDto } from './generated'
import {
  AGENT_SESSION_STATUSES,
  APPROVAL_DECISIONS,
  BLOCK_STATUSES,
  PHASES,
  TOOL_CALL_STATUSES,
  TOOL_OUTPUT_STREAMS,
} from './types'
import type {
  AgentSessionLink,
  AgentSessionUpdate,
  AskUserOption,
  AskUserQuestion,
  ConversationBlock,
  ConversationControlState,
  ConversationCursor,
  ConversationDelta,
  ConversationItemsPage,
  ConversationState,
  ConversationStreamEnvelope,
  PendingAskUserQuestion,
  PendingAskUserQuestionsResponse,
  PromptAttachmentWire,
  ToolApproval,
} from './types'

type AssertNever<T extends never> = T

export interface ConversationKindSyncCheck {
  extraBlock: AssertNever<
    Exclude<ConversationBlock['kind'], ConversationBlockDto['kind']>
  >
  missingBlock: AssertNever<
    Exclude<ConversationBlockDto['kind'], ConversationBlock['kind']>
  >
  extraDelta: AssertNever<
    Exclude<ConversationDelta['kind'], ConversationDeltaDto['kind']>
  >
  missingDelta: AssertNever<
    Exclude<ConversationDeltaDto['kind'], ConversationDelta['kind']>
  >
}

type JsonObject = Record<string, unknown>

export class ProtocolDecodeError extends Error {
  constructor(message: string) {
    super(message)
    this.name = 'ProtocolDecodeError'
  }
}

function isObject(value: unknown): value is JsonObject {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function arrayField(source: JsonObject, name: string): unknown[] {
  const value = source[name]
  if (!Array.isArray(value))
    throw new ProtocolDecodeError(`expected array ${name}`)
  return value
}

function requiredString(source: JsonObject, name: string): string {
  const value = source[name]
  if (typeof value !== 'string')
    throw new ProtocolDecodeError(`expected string ${name}`)
  return value
}

function optionalString(source: JsonObject, name: string): string | undefined {
  return source[name] == null ? undefined : requiredString(source, name)
}

function requiredBoolean(source: JsonObject, name: string): boolean {
  const value = source[name]
  if (typeof value !== 'boolean') {
    throw new ProtocolDecodeError(`expected boolean ${name}`)
  }
  return value
}

function optionalBoolean(
  source: JsonObject,
  name: string
): boolean | undefined {
  return source[name] == null ? undefined : requiredBoolean(source, name)
}

function optionalObject(
  source: JsonObject,
  name: string
): Record<string, unknown> | undefined {
  const value = source[name]
  if (value == null) return undefined
  if (!isObject(value)) throw new ProtocolDecodeError(`expected object ${name}`)
  return value as Record<string, unknown>
}

/**
 * Accepts any JSON value matching Rust `ts-rs` `JsonValue | null` fields:
 * preserves plain objects for structured frontend consumers and ignores
 * non-object JSON without failing stream decoding.
 */
function optionalJsonObject(
  source: JsonObject,
  name: string
): Record<string, unknown> | undefined {
  const value = source[name]
  if (value == null) return undefined
  return isObject(value) ? value : undefined
}

function optionalNumber(source: JsonObject, name: string): number | undefined {
  return source[name] == null ? undefined : requiredNumber(source, name)
}

function requiredNumber(source: JsonObject, name: string): number {
  const value = source[name]
  if (typeof value !== 'number') {
    throw new ProtocolDecodeError(`expected number ${name}`)
  }
  return value
}

function decodeObject(value: unknown, context: string): JsonObject {
  if (!isObject(value))
    throw new ProtocolDecodeError(`expected object ${context}`)
  return value
}

function stringEnumDecoder<const Values extends readonly string[]>(
  context: string,
  values: Values
): (value: unknown) => Values[number] {
  const members = new Set<string>(values)
  return (value) => {
    if (typeof value === 'string' && members.has(value)) {
      return value as Values[number]
    }
    throw new ProtocolDecodeError(`invalid ${context} ${String(value)}`)
  }
}

const decodePhase = stringEnumDecoder('phase', PHASES)
const decodeBlockStatus = stringEnumDecoder('block status', BLOCK_STATUSES)
const decodeToolCallStatus = stringEnumDecoder(
  'tool call status',
  TOOL_CALL_STATUSES
)
const decodeToolOutputStream = stringEnumDecoder(
  'tool output stream',
  TOOL_OUTPUT_STREAMS
)
const decodeAgentSessionStatus = stringEnumDecoder(
  'agent session status',
  AGENT_SESSION_STATUSES
)
const decodeApprovalDecision = stringEnumDecoder(
  'approval decision',
  APPROVAL_DECISIONS
)

function decodeToolApproval(value: unknown): ToolApproval {
  const object = decodeObject(value, 'tool approval')
  if (!('effectiveArguments' in object))
    throw new ProtocolDecodeError('missing effectiveArguments')
  return {
    callId: requiredString(object, 'callId'),
    effectiveArguments:
      object.effectiveArguments as ToolApproval['effectiveArguments'],
    prompt: requiredString(object, 'prompt'),
    ruleKey: optionalString(object, 'ruleKey'),
  }
}

export function decodeConversationCursor(value: unknown): ConversationCursor {
  const object = decodeObject(value, 'cursor')
  return { value: requiredString(object, 'value') }
}

function decodePromptAttachmentWire(value: unknown): PromptAttachmentWire {
  const object = decodeObject(value, 'prompt attachment')
  return {
    filename: requiredString(object, 'filename'),
    content: requiredString(object, 'content'),
    mediaType: requiredString(object, 'mediaType'),
  }
}

export function decodeConversationBlock(value: unknown): ConversationBlock {
  const object = decodeObject(value, 'conversation block')
  const kind = requiredString(object, 'kind')
  const id = requiredString(object, 'id')

  switch (kind) {
    case 'user': {
      return {
        kind,
        id,
        text: requiredString(object, 'text'),
        attachments: arrayField(object, 'attachments').map(
          decodePromptAttachmentWire
        ),
      }
    }
    case 'assistant':
      return {
        kind,
        id,
        text: requiredString(object, 'text'),
        reasoningContent: optionalString(object, 'reasoningContent'),
        storageSeq: optionalNumber(object, 'storageSeq'),
        status: decodeBlockStatus(object.status),
      }
    case 'toolCall': {
      const metadata = optionalJsonObject(object, 'metadata')
      const approval =
        object.approval == null
          ? undefined
          : decodeToolApproval(object.approval)
      const argumentsJson = optionalJsonObject(object, 'argumentsJson')
      return {
        kind,
        id,
        name: requiredString(object, 'name'),
        arguments: requiredString(object, 'arguments'),
        text: requiredString(object, 'text'),
        status: decodeToolCallStatus(object.status),
        ...(metadata ? { metadata } : {}),
        ...(approval ? { approval } : {}),
        ...(argumentsJson ? { argumentsJson } : {}),
      }
    }
    case 'error':
      return { kind, id, message: requiredString(object, 'message') }
    case 'recap':
      return {
        kind,
        id,
        text: requiredString(object, 'text'),
        source: requiredString(object, 'source'),
      }
    case 'systemNote':
      return { kind, id, text: requiredString(object, 'text') }
    case 'compactSummary':
      return {
        kind,
        id,
        summary: requiredString(object, 'summary'),
        trigger: requiredString(object, 'trigger'),
        preTokens: requiredNumber(object, 'preTokens'),
        postTokens: requiredNumber(object, 'postTokens'),
        transcriptPath: optionalString(object, 'transcriptPath'),
      }
    default:
      throw new ProtocolDecodeError(`invalid block kind ${kind}`)
  }
}

export function decodeConversationControlState(
  value: unknown
): ConversationControlState {
  const object = decodeObject(value, 'control')
  const retryStatus = optionalObject(object, 'retryStatus')
  return {
    phase: decodePhase(object.phase),
    canSubmitPrompt: requiredBoolean(object, 'canSubmitPrompt'),
    canRequestCompact: requiredBoolean(object, 'canRequestCompact'),
    activeTurnId: optionalString(object, 'activeTurnId'),
    retryStatus: retryStatus
      ? {
          status: optionalNumber(retryStatus, 'status'),
          attempt: requiredNumber(retryStatus, 'attempt'),
          maxRetries: requiredNumber(retryStatus, 'maxRetries'),
          delayMs: requiredNumber(retryStatus, 'delayMs'),
        }
      : undefined,
  }
}

export function decodeConversationDelta(value: unknown): ConversationDelta {
  const object = decodeObject(value, 'conversation delta')
  const kind = requiredString(object, 'kind')

  switch (kind) {
    case 'appendBlock':
      return { kind, block: decodeConversationBlock(object.block) }
    case 'appendTransientBlock':
      return {
        kind,
        turnId: requiredString(object, 'turnId'),
        block: decodeConversationBlock(object.block),
      }
    case 'clearTransientBlocks':
      return { kind, turnId: requiredString(object, 'turnId') }
    case 'patchBlock':
      return {
        kind,
        blockId: requiredString(object, 'blockId'),
        textDelta: requiredString(object, 'textDelta'),
      }
    case 'finalizeBlock':
      return { kind, block: decodeConversationBlock(object.block) }
    case 'updateControlState':
      return { kind, control: decodeConversationControlState(object.control) }
    case 'rehydrateRequired':
      return { kind }
    case 'toolArgumentsDelta':
      return {
        kind,
        callId: requiredString(object, 'callId'),
        delta: requiredString(object, 'delta'),
      }
    case 'toolExecutionStarted':
    case 'toolCallPreviewDiscarded':
      return {
        kind,
        callId: requiredString(object, 'callId'),
      }
    case 'toolCallSettled': {
      const metadata = optionalJsonObject(object, 'metadata')
      return {
        kind,
        callId: requiredString(object, 'callId'),
        status: decodeToolCallStatus(object.status),
        text: requiredString(object, 'text'),
        ...(metadata ? { metadata } : {}),
      }
    }
    case 'toolOutput':
      return {
        kind,
        callId: requiredString(object, 'callId'),
        stream: decodeToolOutputStream(object.stream),
        delta: requiredString(object, 'delta'),
      }
    case 'thinkingDelta':
      return {
        kind,
        blockId: requiredString(object, 'blockId'),
        delta: requiredString(object, 'delta'),
      }
    case 'agentSessionUpdated':
      return {
        kind,
        agentSession: decodeAgentSessionUpdate(object.agentSession),
      }
    case 'agentSessionRemoved':
      return {
        kind,
        childSessionId: requiredString(object, 'childSessionId'),
      }
    case 'extensionRegistryChanged':
      return { kind }
    case 'customEvent':
      if (!('payload' in object)) {
        throw new ProtocolDecodeError('missing payload')
      }
      return {
        kind,
        extensionId: requiredString(object, 'extensionId'),
        eventType: requiredString(object, 'eventType'),
        schemaVersion: requiredNumber(object, 'schemaVersion'),
        payload: object.payload,
      }
    case 'toolApprovalRequested':
      return {
        kind,
        approval: decodeToolApproval(object.approval),
      }
    case 'toolApprovalResolved':
      return {
        kind,
        callId: requiredString(object, 'callId'),
        decision: decodeApprovalDecision(object.decision),
      }
    default:
      throw new ProtocolDecodeError(`invalid delta kind ${kind}`)
  }
}

export function decodeAskUserOption(value: unknown): AskUserOption {
  const object = decodeObject(value, 'ask-user option')
  const preview = optionalString(object, 'preview')
  return {
    label: requiredString(object, 'label'),
    description: requiredString(object, 'description'),
    preview: preview?.trim() ? preview : undefined,
    recommended: optionalBoolean(object, 'recommended'),
  }
}

export function decodeAskUserQuestion(value: unknown): AskUserQuestion {
  const object = decodeObject(value, 'ask-user question')
  return {
    question: requiredString(object, 'question'),
    header: requiredString(object, 'header'),
    options: arrayField(object, 'options').map(decodeAskUserOption),
    multiSelect: optionalBoolean(object, 'multiSelect'),
  }
}

export function decodePendingAskUserQuestion(
  value: unknown,
  nowMs: number = performance.now()
): PendingAskUserQuestion {
  const object = decodeObject(value, 'pending ask-user question')
  const metadata = optionalObject(object, 'metadata')
  return {
    sessionId: requiredString(object, 'sessionId'),
    callId: requiredString(object, 'callId'),
    questions: arrayField(object, 'questions').map(decodeAskUserQuestion),
    autoSelectAt: optionalNumber(object, 'autoSelectAt'),
    metadata: metadata
      ? { source: optionalString(metadata, 'source') }
      : undefined,
    serverTime: optionalNumber(object, 'serverTime'),
    receivedAtMonotonic: nowMs,
  }
}

export type DecodedAskUserCustomEvent =
  | { kind: 'pending'; question: PendingAskUserQuestion }
  | { kind: 'resolved'; sessionId: string; callId: string }

export function decodeAskUserCustomEvent(
  eventType: string,
  payload: unknown,
  nowMs: number
): DecodedAskUserCustomEvent | null {
  if (eventType === 'ask_user.pending') {
    return {
      kind: 'pending',
      question: decodePendingAskUserQuestion(payload, nowMs),
    }
  }
  if (eventType === 'ask_user.resolved') {
    if (!isObject(payload)) return null
    const sessionId = payload.sessionId
    const callId = payload.callId
    if (typeof sessionId !== 'string' || typeof callId !== 'string') {
      return null
    }
    return { kind: 'resolved', sessionId, callId }
  }
  return null
}

export function decodePendingAskUserQuestionsResponse(
  value: unknown,
  nowMs: number = performance.now()
): PendingAskUserQuestionsResponse {
  const object = decodeObject(value, 'pending ask-user questions response')
  return {
    questions: arrayField(object, 'questions').map((item) =>
      decodePendingAskUserQuestion(item, nowMs)
    ),
  }
}

export function decodeConversationStreamEnvelope(
  value: unknown
): ConversationStreamEnvelope {
  const object = decodeObject(value, 'conversation stream envelope')
  return {
    sessionId: requiredString(object, 'sessionId'),
    cursor: decodeConversationCursor(object.cursor),
    delta: decodeConversationDelta(object.delta),
  }
}

export function decodeConversationState(value: unknown): ConversationState {
  const object = decodeObject(value, 'conversation state')
  return {
    sessionId: requiredString(object, 'sessionId'),
    sessionTitle: requiredString(object, 'sessionTitle'),
    cursor: decodeConversationCursor(object.cursor),
    control: decodeConversationControlState(object.control),
    transientBlocks: arrayField(object, 'transientBlocks').map(
      decodeConversationBlock
    ),
    agentSessions: arrayField(object, 'agentSessions').map(
      decodeAgentSessionLink
    ),
  }
}

export function decodeConversationItemsPage(
  value: unknown
): ConversationItemsPage {
  const object = decodeObject(value, 'conversation items page')
  const olderCursor = optionalObject(object, 'olderCursor')
  return {
    items: arrayField(object, 'items').map(decodeConversationBlock),
    olderCursor: olderCursor
      ? decodeConversationCursor(olderCursor)
      : undefined,
    hasOlder: requiredBoolean(object, 'hasOlder'),
    snapshotCursor: decodeConversationCursor(object.snapshotCursor),
  }
}

function decodeAgentSessionLink(value: unknown): AgentSessionLink {
  const object = decodeObject(value, 'agent session link')
  return {
    childSessionId: requiredString(object, 'childSessionId'),
    toolCallId: optionalString(object, 'toolCallId'),
    agentName: requiredString(object, 'agentName'),
    task: requiredString(object, 'task'),
    status: decodeAgentSessionStatus(object.status),
    finalSessionId: optionalString(object, 'finalSessionId'),
    summary: optionalString(object, 'summary'),
    error: optionalString(object, 'error'),
  }
}

function decodeAgentSessionUpdate(value: unknown): AgentSessionUpdate {
  const object = decodeObject(value, 'agent session update')
  const kind = requiredString(object, 'kind')
  const childSessionId = requiredString(object, 'childSessionId')
  switch (kind) {
    case 'spawned':
      return {
        kind,
        childSessionId,
        toolCallId: optionalString(object, 'toolCallId'),
        agentName: requiredString(object, 'agentName'),
        task: requiredString(object, 'task'),
      }
    case 'completed':
      return {
        kind,
        childSessionId,
        finalSessionId: requiredString(object, 'finalSessionId'),
        summary: requiredString(object, 'summary'),
      }
    case 'failed':
      return {
        kind,
        childSessionId,
        finalSessionId: requiredString(object, 'finalSessionId'),
        error: requiredString(object, 'error'),
      }
    case 'progress':
      return {
        kind,
        childSessionId,
        phase: decodePhase(object.phase),
        currentTool: optionalString(object, 'currentTool'),
      }
    default:
      throw new ProtocolDecodeError(`invalid agent session update kind ${kind}`)
  }
}
