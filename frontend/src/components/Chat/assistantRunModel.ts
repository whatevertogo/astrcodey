import {
  toolCallHasError,
  toolCallIsTerminal,
  type ConversationBlock,
  type ExtensionStateView,
  type WorkbenchViewInfo,
} from '../../services/types'
import {
  cachedThinkingExtraction,
  extractThinkingBlocks,
  type ThinkingExtraction,
} from './thinkingExtraction'
import {
  boolValue,
  compactPreviewLine,
  numberValue,
  pathFor,
  stringValue,
  toolArgs,
  toolMeta,
  truncateMiddle,
} from './tools/helpers'

export type AssistantLikeBlock = Extract<
  ConversationBlock,
  { kind: 'assistant' | 'toolCall' }
>
export type ToolBlock = Extract<ConversationBlock, { kind: 'toolCall' }>
export type AssistantBlock = Extract<ConversationBlock, { kind: 'assistant' }>

export type MessageListItem =
  | {
      type: 'assistantRun'
      id: string
      blocks: AssistantLikeBlock[]
      actionBlocks: AssistantLikeBlock[] | null
      index: number
    }
  | {
      type: 'block'
      id: string
      block: Exclude<ConversationBlock, AssistantLikeBlock>
      index: number
    }
  | {
      type: 'forkRow'
      id: string
    }
  | {
      type: 'compacting'
      id: string
      manual: boolean
    }

export type ActivityKind =
  | 'created'
  | 'edited'
  | 'read'
  | 'command'
  | 'searched'
  | 'tool'

export interface ToolWorkbenchViewRef {
  extensionId: string
  viewId: string
  label?: string
}

export interface ResolvedToolWorkbenchView {
  extensionId: string
  view: WorkbenchViewInfo
  label: string
}

export interface ToolActivity {
  kind: ActivityKind
  toolName: string
  label: string
  fullPath?: string
  lineRange?: string
  lineStart?: number
  lineEnd?: number
  detail?: string
  exitStatus?: string
  insertions?: number
  deletions?: number
  workbenchView?: ToolWorkbenchViewRef
  block: ToolBlock
}

export type ProcessTimelineNode =
  | {
      type: 'thinking'
      id: string
      entry: ThinkingEntry
    }
  | {
      type: 'toolGroup'
      id: string
      summary: string
      activities: ToolActivity[]
      hasError: boolean
      hasStreamingWork: boolean
    }

export interface ThinkingEntry {
  key: string
  blockId: string
  text: string
  streaming: boolean
}

export type ProcessEntry =
  | {
      type: 'thinking'
      id: string
      entry: ThinkingEntry
    }
  | {
      type: 'tool'
      id: string
      activity: ToolActivity
    }

export type AssistantRunSegment =
  | {
      type: 'process'
      id: string
      entries: ProcessEntry[]
      durationSeconds: number
      hasAttention: boolean
      hasStreamingWork: boolean
    }
  | {
      type: 'content'
      id: string
      block: AssistantBlock
    }

export interface AssistantRunModel {
  segments: AssistantRunSegment[]
  processEntries: ProcessEntry[]
  finalReplyBlock: AssistantBlock | null
  status: 'streaming' | 'complete' | 'error' | 'cancelled'
  durationSeconds: number
  hasAttention: boolean
  hasStreamingWork: boolean
}

function isAssistantLike(
  block: ConversationBlock
): block is AssistantLikeBlock {
  return block.kind === 'assistant' || block.kind === 'toolCall'
}

// One logical turn can contain hundreds of progress and tool blocks; keep each virtual row bounded.
const ASSISTANT_RUN_CHUNK_BLOCK_LIMIT = 32

function appendAssistantRunItems(
  items: MessageListItem[],
  blocks: AssistantLikeBlock[],
  firstIndex: number,
  actionBlocks: AssistantLikeBlock[] | null
) {
  for (
    let offset = 0;
    offset < blocks.length;
    offset += ASSISTANT_RUN_CHUNK_BLOCK_LIMIT
  ) {
    const chunk = blocks.slice(offset, offset + ASSISTANT_RUN_CHUNK_BLOCK_LIMIT)
    const isLastChunk = offset + chunk.length === blocks.length
    items.push({
      type: 'assistantRun',
      id: `assistant-run:${chunk[0].id}`,
      blocks: chunk,
      actionBlocks: isLastChunk ? actionBlocks : null,
      index: firstIndex + offset,
    })
  }
}

export interface BuildMessageListOptions {
  isCompacting?: boolean
  manualCompact?: boolean
}

export function buildMessageListItems(
  blocks: ConversationBlock[],
  assistantRunBreaks: ReadonlySet<string> = new Set(),
  options: BuildMessageListOptions = {}
): MessageListItem[] {
  const items: MessageListItem[] = []
  let index = 0

  while (index < blocks.length) {
    const block = blocks[index]
    if (isAssistantLike(block)) {
      const runBlocks: AssistantLikeBlock[] = []
      const firstIndex = index
      while (index < blocks.length && isAssistantLike(blocks[index])) {
        runBlocks.push(blocks[index] as AssistantLikeBlock)
        index += 1
      }
      let segmentStart = 0
      for (let offset = 1; offset <= runBlocks.length; offset += 1) {
        const atRunEnd = offset === runBlocks.length
        if (!atRunEnd && !assistantRunBreaks.has(runBlocks[offset].id)) {
          continue
        }
        appendAssistantRunItems(
          items,
          runBlocks.slice(segmentStart, offset),
          firstIndex + segmentStart,
          atRunEnd ? runBlocks : null
        )
        segmentStart = offset
      }
      continue
    }

    items.push({
      type: 'block',
      id: block.id,
      block: block as Exclude<ConversationBlock, AssistantLikeBlock>,
      index,
    })
    index += 1
  }

  const lastItem = items[items.length - 1]
  const completedReply =
    lastItem?.type === 'assistantRun'
      ? assistantRunCompletedReply(lastItem.blocks)
      : null
  const hasInlineForkAction =
    completedReply != null && completedReply.storageSeq != null
  if (options.isCompacting) {
    items.push({
      type: 'compacting',
      id: 'compacting-indicator',
      manual: Boolean(options.manualCompact),
    })
  } else if (items.length > 0 && !hasInlineForkAction) {
    items.push({ type: 'forkRow', id: 'fork-row' })
  }

  return items
}

export function streamingMessageListItemId(
  items: MessageListItem[]
): string | null {
  // 会话级分叉入口和压缩态占位仅在末尾出现，跳过后检查真实末项。
  for (let index = items.length - 1; index >= 0; index -= 1) {
    const item = items[index]
    if (item.type === 'forkRow' || item.type === 'compacting') continue
    if (item.type !== 'assistantRun') return null
    return item.blocks.some((block) =>
      block.kind === 'toolCall'
        ? !toolCallIsTerminal(block.status)
        : block.status === 'streaming'
    )
      ? item.id
      : null
  }
  return null
}

function assistantExtractionFor(block: AssistantBlock): ThinkingExtraction {
  if (block.reasoningContent) {
    return {
      visibleText: block.text,
      thinkingBlocks: [block.reasoningContent],
    }
  }
  if (block.status === 'streaming') {
    return {
      visibleText: cachedThinkingExtraction(block.id, block.text).visibleText,
      thinkingBlocks: [],
    }
  }
  return extractThinkingBlocks(block.text)
}

export function assistantThinkingBlocks(block: AssistantBlock): string[] {
  return assistantExtractionFor(block).thinkingBlocks
}

export function assistantVisibleText(block: AssistantBlock): string {
  return assistantExtractionFor(block).visibleText
}

export function assistantRunCopyText(blocks: AssistantLikeBlock[]): string {
  return blocks
    .filter((block): block is AssistantBlock => block.kind === 'assistant')
    .map(assistantVisibleText)
    .map((text) => text.trim())
    .filter(Boolean)
    .join('\n\n')
}

export function assistantRunCompletedReply(
  blocks: AssistantLikeBlock[]
): AssistantBlock | null {
  const finalBlock = blocks[blocks.length - 1]
  if (
    finalBlock?.kind !== 'assistant' ||
    finalBlock.status !== 'complete' ||
    !assistantRunCopyText(blocks)
  ) {
    return null
  }
  return finalBlock
}

function filenameFor(path: string): string {
  const normalized = path.replace(/\\/g, '/')
  const filename = normalized.split('/').filter(Boolean).pop()
  return truncateMiddle(filename || normalized || '文件', 72)
}

function durationLabel(meta: Record<string, unknown>): string {
  const durationMs = numberValue(meta, 'durationMs', 'duration_ms')
  if (durationMs != null)
    return `${Math.max(1, Math.round(durationMs / 1000))}s`
  const durationSeconds = numberValue(meta, 'duration', 'durationSeconds')
  if (durationSeconds != null)
    return `${Math.max(1, Math.round(durationSeconds))}s`
  return ''
}

function commandLabel(block: ToolBlock): string {
  const args = toolArgs(block)
  const meta = toolMeta(block)
  const intent = stringValue(meta, 'intent') || stringValue(args, 'intent')
  if (intent) return compactPreviewLine(intent, 144)
  const command = stringValue(meta, 'command') || stringValue(args, 'command')
  if (command) return compactPreviewLine(command, 144)
  const shellId = stringValue(meta, 'shellId') || stringValue(args, 'shellId')
  if (shellId) {
    const action = boolValue(args, 'kill')
      ? 'kill'
      : stringValue(args, 'stdin')
        ? 'stdin'
        : 'poll'
    return `${action} ${compactPreviewLine(shellId, 120)}`
  }
  return compactPreviewLine(block.name, 144)
}

function readLineRange(
  args: Record<string, unknown>,
  meta: Record<string, unknown>
): { lineStart?: number; lineEnd?: number; lineRange?: string } {
  const metaStart = numberValue(meta, 'startLine')
  const metaOffset = numberValue(meta, 'offset')
  const argStart = numberValue(args, 'startLine')
  const argOffset = numberValue(args, 'offset')
  const startLine =
    metaStart ??
    (metaOffset != null ? metaOffset + 1 : undefined) ??
    argStart ??
    (argOffset != null ? argOffset + 1 : undefined)
  if (startLine == null || startLine < 1) return {}
  const shownLines = numberValue(meta, 'shownLines')
  if (shownLines != null && shownLines > 0) {
    const lineEnd = startLine + shownLines - 1
    return {
      lineStart: startLine,
      lineEnd,
      lineRange:
        lineEnd > startLine ? `#L${startLine}-${lineEnd}` : `#L${startLine}`,
    }
  }
  return { lineStart: startLine, lineRange: `#L${startLine}` }
}

function shellExitStatus(
  meta: Record<string, unknown>,
  block: ToolBlock
): string | undefined {
  if (boolValue(meta, 'timedOut') === true) return 'Timed out'
  const executionStatus = stringValue(meta, 'executionStatus')
  if (executionStatus === 'killed') return 'Killed'
  const exitCode = numberValue(meta, 'exitCode')
  if (exitCode != null && exitCode !== 0) {
    return `Exited with code ${exitCode}`
  }
  if (toolCallHasError(block.status)) return 'Failed'
  return undefined
}

function kindFromPresentation(
  meta: Record<string, unknown>
): ActivityKind | null {
  const presentation = stringValue(meta, 'presentation')
  switch (presentation) {
    case 'read':
      return 'read'
    case 'diff':
      return 'edited'
    case 'terminal':
      return 'command'
    case 'search':
      return 'searched'
    default:
      return null
  }
}

export function workbenchViewFor(
  meta: Record<string, unknown>
): ToolWorkbenchViewRef | undefined {
  const raw = meta.workbenchView
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return undefined
  const record = raw as Record<string, unknown>
  const extensionId =
    typeof record.extensionId === 'string' ? record.extensionId.trim() : ''
  const viewId = typeof record.viewId === 'string' ? record.viewId.trim() : ''
  if (!extensionId || !viewId) return undefined
  const label =
    typeof record.label === 'string' && record.label.trim()
      ? record.label.trim()
      : undefined
  return label ? { extensionId, viewId, label } : { extensionId, viewId }
}

export function resolveToolWorkbenchView(
  extensions: readonly ExtensionStateView[],
  ref: ToolWorkbenchViewRef | undefined
): ResolvedToolWorkbenchView | null {
  if (!ref) return null
  const extension = extensions.find(
    (entry) =>
      entry.extensionId === ref.extensionId && entry.enabled && entry.loaded
  )
  if (!extension) return null
  const view = extension.declaration?.workbenchViews?.find(
    (candidate) => candidate.id === ref.viewId
  )
  if (!view) return null
  return {
    extensionId: extension.extensionId,
    view,
    label: ref.label || view.title,
  }
}

export function collectResolvedWorkbenchViews(
  activities: readonly ToolActivity[],
  extensions: readonly ExtensionStateView[]
): ResolvedToolWorkbenchView[] {
  const byKey = new Map<string, ResolvedToolWorkbenchView>()
  for (const activity of activities) {
    const resolved = resolveToolWorkbenchView(
      extensions,
      activity.workbenchView
    )
    if (!resolved) continue
    byKey.set(`${resolved.extensionId}:${resolved.view.id}`, resolved)
  }
  return [...byKey.values()]
}

export function toolActivityFor(block: ToolBlock): ToolActivity {
  const args = toolArgs(block)
  const meta = toolMeta(block)
  const path = pathFor(block)
  const toolName = block.name || 'tool'
  const insertions = numberValue(meta, 'insertions')
  const deletions = numberValue(meta, 'deletions')
  const workbenchView = workbenchViewFor(meta)

  if (block.name === 'write') {
    const created = boolValue(meta, 'created')
    return {
      kind: created === true ? 'created' : 'edited',
      toolName,
      label: filenameFor(path),
      fullPath: path || undefined,
      insertions,
      deletions,
      block,
    }
  }

  if (block.name === 'edit' || block.name === 'patch') {
    const applied = numberValue(meta, 'filesApplied', 'filesChanged')
    return {
      kind: 'edited',
      toolName,
      label: path
        ? filenameFor(path)
        : applied != null
          ? `${applied} ${applied === 1 ? 'file' : 'files'}`
          : 'patch',
      fullPath: path || undefined,
      insertions,
      deletions,
      block,
    }
  }

  if (block.name === 'read') {
    const { lineStart, lineEnd, lineRange } = readLineRange(args, meta)
    return {
      kind: 'read',
      toolName,
      label: filenameFor(path),
      fullPath: path || undefined,
      lineStart,
      lineEnd,
      lineRange,
      block,
    }
  }

  if (block.name === 'shell' || block.name === 'shell_poll') {
    return {
      kind: 'command',
      toolName,
      label: commandLabel(block),
      detail: durationLabel(meta) || undefined,
      exitStatus: shellExitStatus(meta, block),
      block,
    }
  }

  if (block.name === 'grep' || block.name === 'glob' || block.name === 'find') {
    const pattern = stringValue(meta, 'pattern') || stringValue(args, 'pattern')
    const count = numberValue(meta, 'returned', 'count')
    return {
      kind: 'searched',
      toolName,
      label: truncateMiddle(pattern || path || toolName, 72),
      fullPath: path || undefined,
      detail:
        count != null
          ? `${count} ${block.name === 'grep' ? (count === 1 ? 'match' : 'matches') : count === 1 ? 'file' : 'files'}`
          : undefined,
      block,
    }
  }

  const intentKind = kindFromPresentation(meta)
  if (intentKind === 'command') {
    return {
      kind: 'command',
      toolName,
      label: commandLabel(block),
      detail: durationLabel(meta) || undefined,
      exitStatus: shellExitStatus(meta, block),
      workbenchView,
      block,
    }
  }
  if (intentKind === 'read' || intentKind === 'edited') {
    const range = intentKind === 'read' ? readLineRange(args, meta) : {}
    return {
      kind: intentKind,
      toolName,
      label: path ? filenameFor(path) : toolName,
      fullPath: path || undefined,
      ...range,
      insertions,
      deletions,
      workbenchView,
      block,
    }
  }
  if (intentKind === 'searched') {
    const pattern = stringValue(meta, 'pattern') || stringValue(args, 'pattern')
    return {
      kind: 'searched',
      toolName,
      label: truncateMiddle(pattern || path || toolName, 72),
      fullPath: path || undefined,
      workbenchView,
      block,
    }
  }

  const fallbackSummary =
    workbenchView?.label ||
    stringValue(meta, 'intent') ||
    stringValue(args, 'intent') ||
    (path ? filenameFor(path) : '')
  return {
    kind: 'tool',
    toolName,
    label: fallbackSummary || toolName,
    fullPath: path || undefined,
    detail: durationLabel(meta) || undefined,
    exitStatus: toolCallHasError(block.status) ? 'Failed' : undefined,
    workbenchView,
    block,
  }
}

export function activityGroupSummary(activities: ToolActivity[]): string {
  const counts = new Map<string, number>()
  for (const activity of activities) {
    const name = activity.toolName || 'tool'
    counts.set(name, (counts.get(name) ?? 0) + 1)
  }
  return [...counts.entries()]
    .map(([name, count]) => (count > 1 ? `${name} ×${count}` : name))
    .join(' · ')
}

export function groupProcessEntries(
  entries: ProcessEntry[]
): ProcessTimelineNode[] {
  const nodes: ProcessTimelineNode[] = []
  let pendingTools: ToolActivity[] = []

  const flushTools = () => {
    if (pendingTools.length === 0) return
    const activities = pendingTools
    pendingTools = []
    nodes.push({
      type: 'toolGroup',
      id: `tool-group:${activities[0].block.id}`,
      summary: activityGroupSummary(activities),
      activities,
      hasError: activities.some((item) => toolCallHasError(item.block.status)),
      hasStreamingWork: activities.some(
        (item) => !toolCallIsTerminal(item.block.status)
      ),
    })
  }

  for (const entry of entries) {
    if (entry.type === 'tool') {
      pendingTools.push(entry.activity)
      continue
    }
    flushTools()
    nodes.push(entry)
  }

  flushTools()
  return nodes
}

export function durationSecondsFor(activity: ToolActivity): number {
  const meta = toolMeta(activity.block)
  const durationMs = numberValue(meta, 'durationMs', 'duration_ms')
  if (durationMs != null) return durationMs / 1000
  return numberValue(meta, 'duration', 'durationSeconds') ?? 0
}

export function formatRunDuration(seconds: number): string {
  if (!Number.isFinite(seconds) || seconds <= 0) return ''
  if (seconds < 60) return `${Math.max(1, Math.round(seconds))}s`
  const minutes = Math.floor(seconds / 60)
  const restSeconds = Math.round(seconds % 60)
  return restSeconds > 0 ? `${minutes}m ${restSeconds}s` : `${minutes}m`
}

export function processSummaryTitle({
  hasStreamingWork,
  durationSeconds,
}: {
  hasStreamingWork: boolean
  durationSeconds: number
}): string {
  if (hasStreamingWork) return '处理中'
  const durationLabel = formatRunDuration(durationSeconds)
  return durationLabel ? `已处理 ${durationLabel}` : '已处理'
}

export function thinkingEntriesFor(block: AssistantBlock): ThinkingEntry[] {
  return assistantThinkingBlocks(block).map((text, index) => ({
    key: `${block.id}:thinking:${index}`,
    blockId: block.id,
    text,
    streaming: block.status === 'streaming',
  }))
}

export function finalReplyBlockFor(
  blocks: AssistantLikeBlock[]
): AssistantBlock | null {
  for (let index = blocks.length - 1; index >= 0; index -= 1) {
    const block = blocks[index]
    if (block.kind !== 'assistant') continue
    if (assistantVisibleText(block).trim()) return block
  }
  return null
}

function toolHasAttention(block: ToolBlock): boolean {
  if (toolCallIsTerminal(block.status)) return false
  return block.approval != null || block.name === 'askUser'
}

export function buildAssistantRunModel(
  blocks: AssistantLikeBlock[]
): AssistantRunModel {
  const segments = buildRunSegments(blocks)
  let finalReplyBlock: AssistantBlock | null = null
  for (let index = segments.length - 1; index >= 0; index -= 1) {
    const segment = segments[index]
    if (segment.type === 'content') {
      finalReplyBlock = segment.block
      break
    }
  }
  const processEntries = segments.flatMap((segment) =>
    segment.type === 'process' ? segment.entries : []
  )
  const status = blocks.some((block) =>
    block.kind === 'toolCall'
      ? toolCallHasError(block.status)
      : block.status === 'error'
  )
    ? 'error'
    : blocks.some((block) =>
          block.kind === 'toolCall'
            ? !toolCallIsTerminal(block.status)
            : block.status === 'streaming'
        )
      ? 'streaming'
      : blocks.some(
            (block) =>
              block.kind === 'assistant' && block.status === 'cancelled'
          )
        ? 'cancelled'
        : 'complete'
  const hasStreamingWork = processEntries.some(
    (entry) =>
      (entry.type === 'thinking' && entry.entry.streaming) ||
      (entry.type === 'tool' &&
        !toolCallIsTerminal(entry.activity.block.status))
  )
  const durationSeconds = processEntries.reduce(
    (sum, entry) =>
      entry.type === 'tool' ? sum + durationSecondsFor(entry.activity) : sum,
    0
  )
  const hasAttention = processEntries.some(
    (entry) => entry.type === 'tool' && toolHasAttention(entry.activity.block)
  )

  return {
    segments,
    processEntries,
    finalReplyBlock,
    status,
    durationSeconds,
    hasAttention,
    hasStreamingWork,
  }
}

function processSegmentFor(entries: ProcessEntry[]): AssistantRunSegment {
  const durationSeconds = entries.reduce(
    (sum, entry) =>
      entry.type === 'tool' ? sum + durationSecondsFor(entry.activity) : sum,
    0
  )
  const hasAttention = entries.some(
    (entry) => entry.type === 'tool' && toolHasAttention(entry.activity.block)
  )
  const hasStreamingWork = entries.some(
    (entry) =>
      (entry.type === 'thinking' && entry.entry.streaming) ||
      (entry.type === 'tool' &&
        !toolCallIsTerminal(entry.activity.block.status))
  )

  return {
    type: 'process',
    id: `process:${entries[0].id}`,
    entries,
    durationSeconds,
    hasAttention,
    hasStreamingWork,
  }
}

function buildRunSegments(blocks: AssistantLikeBlock[]): AssistantRunSegment[] {
  const segments: AssistantRunSegment[] = []
  let pendingProcessEntries: ProcessEntry[] = []

  const flushProcess = () => {
    if (pendingProcessEntries.length === 0) return
    segments.push(processSegmentFor(pendingProcessEntries))
    pendingProcessEntries = []
  }

  for (const block of blocks) {
    if (block.kind === 'toolCall') {
      pendingProcessEntries.push({
        type: 'tool',
        id: block.id,
        activity: toolActivityFor(block),
      })
      continue
    }

    const extracted = assistantExtractionFor(block)
    const streaming = block.status === 'streaming'
    pendingProcessEntries.push(
      ...extracted.thinkingBlocks.map((text, index) => {
        const key = `${block.id}:thinking:${index}`
        return {
          type: 'thinking' as const,
          id: key,
          entry: {
            key,
            blockId: block.id,
            text,
            streaming,
          },
        }
      })
    )

    if (!extracted.visibleText.trim()) continue
    flushProcess()
    segments.push({
      type: 'content',
      id: `${block.id}:content`,
      block,
    })
  }

  flushProcess()
  return segments
}
