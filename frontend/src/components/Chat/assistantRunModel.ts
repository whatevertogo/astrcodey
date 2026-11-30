import {
  toolCallHasError,
  toolCallIsTerminal,
  type ConversationBlock,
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

export type ActivityKind =
  | 'created'
  | 'edited'
  | 'read'
  | 'command'
  | 'searched'
  | 'tool'

export interface ToolActivity {
  kind: ActivityKind
  title: string
  label: string
  detail?: string
  insertions?: number
  deletions?: number
  block: ToolBlock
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

export function buildMessageListItems(
  blocks: ConversationBlock[],
  assistantRunBreaks: ReadonlySet<string> = new Set()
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
  if (items.length > 0 && !hasInlineForkAction) {
    items.push({ type: 'forkRow', id: 'fork-row' })
  }

  return items
}

export function streamingMessageListItemId(
  items: MessageListItem[]
): string | null {
  // 会话级分叉入口仅在没有末尾 assistant run 时出现，跳过后检查真实末项。
  for (let index = items.length - 1; index >= 0; index -= 1) {
    const item = items[index]
    if (item.type === 'forkRow') continue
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
  const command = stringValue(meta, 'command') || stringValue(args, 'command')
  const intent = stringValue(meta, 'intent') || stringValue(args, 'intent')
  return compactPreviewLine(command || intent || block.name, 144)
}

export function toolActivityFor(block: ToolBlock): ToolActivity {
  const meta = toolMeta(block)
  const path = pathFor(block)
  const insertions = numberValue(meta, 'insertions')
  const deletions = numberValue(meta, 'deletions')

  if (block.name === 'write') {
    const created = boolValue(meta, 'created')
    return {
      kind: created === true ? 'created' : 'edited',
      title: created === true ? '创建文件' : '编辑文件',
      label: filenameFor(path),
      insertions,
      deletions,
      block,
    }
  }

  if (block.name === 'edit' || block.name === 'patch') {
    return {
      kind: 'edited',
      title: block.name === 'patch' ? '应用补丁' : '编辑文件',
      label: filenameFor(path || 'patch'),
      insertions,
      deletions,
      block,
    }
  }

  if (block.name === 'read') {
    return {
      kind: 'read',
      title: '读取文件',
      label: filenameFor(path),
      block,
    }
  }

  if (block.name === 'shell') {
    return {
      kind: 'command',
      title: '运行命令',
      label: commandLabel(block),
      detail: durationLabel(meta),
      block,
    }
  }

  if (block.name === 'grep' || block.name === 'find') {
    const args = toolArgs(block)
    const pattern = stringValue(meta, 'pattern') || stringValue(args, 'pattern')
    return {
      kind: 'searched',
      title: '搜索',
      label: truncateMiddle(pattern || path || block.name, 72),
      block,
    }
  }

  return {
    kind: 'tool',
    title: '工具调用',
    label: block.name || '工具',
    block,
  }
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
