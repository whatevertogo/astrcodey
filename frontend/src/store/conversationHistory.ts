import type {
  AgentSessionLink,
  ConversationBlock,
  ConversationControlState,
  ConversationItemsPage,
  ConversationState,
} from '../services/types'

export const MAX_TIMELINE_PAGES = 8
export const MAX_TIMELINE_BLOCKS = 1_300

export interface TimelineWindow {
  blocks: ConversationBlock[]
  pageBlockIds: string[][]
  detachedFromLatest: boolean
}

function parseCursorBigInt(value: string): bigint | null {
  const trimmed = value.trim()
  if (!/^-?\d+$/.test(trimmed)) return null
  try {
    return BigInt(trimmed)
  } catch {
    return null
  }
}

export function earliestConversationCursor(
  left: string,
  right: string
): string {
  const leftNum = parseCursorBigInt(left)
  const rightNum = parseCursorBigInt(right)
  if (leftNum !== null && rightNum !== null) {
    return leftNum <= rightNum ? left : right
  }
  if (leftNum !== null) return left
  if (rightNum !== null) return right
  return left <= right ? left : right
}

export function latestTimelineWindow(
  durable: ConversationBlock[],
  transient: ConversationBlock[]
): TimelineWindow {
  const blocks = mergeById(durable, transient)
  return {
    blocks,
    pageBlockIds: [durable.map((block) => block.id)],
    detachedFromLatest: false,
  }
}

export interface ConversationViewHydration {
  blocks: ConversationBlock[]
  transientBlockOwners: Record<string, string>
  control: ConversationControlState | null
  cursor: string
  timelineOlderCursor: string | null
  timelineHasOlder: boolean
  timelineLoading: false
  timelinePageBlockIds: string[][]
  timelineDetachedFromLatest: false
  activeSessionTitle: string | null
  agentSessions: AgentSessionLink[]
}

export function buildConversationView(
  state: ConversationState,
  page: ConversationItemsPage
): ConversationViewHydration {
  const timeline = latestTimelineWindow(page.items, state.transientBlocks)
  const transientBlockOwners: Record<string, string> = {}
  const activeTurnId = state.control.activeTurnId
  if (activeTurnId && state.transientBlocks.length > 0) {
    const durableIds = new Set(page.items.map((block) => block.id))
    for (const block of state.transientBlocks) {
      if (!durableIds.has(block.id)) {
        transientBlockOwners[block.id] = activeTurnId
      }
    }
  }
  return {
    blocks: timeline.blocks,
    transientBlockOwners,
    control: state.control,
    cursor: earliestConversationCursor(
      state.cursor.value,
      page.snapshotCursor.value
    ),
    timelineOlderCursor: page.olderCursor?.value ?? null,
    timelineHasOlder: page.hasOlder,
    timelineLoading: false,
    timelinePageBlockIds: timeline.pageBlockIds,
    timelineDetachedFromLatest: false,
    activeSessionTitle: state.sessionTitle,
    agentSessions: state.agentSessions,
  }
}

export function prependTimelinePage(
  current: TimelineWindow,
  older: ConversationBlock[]
): TimelineWindow {
  const currentIds = new Set(current.blocks.map((block) => block.id))
  const uniqueOlder = older.filter((block) => !currentIds.has(block.id))
  const pageBlockIds = [
    uniqueOlder.map((block) => block.id),
    ...current.pageBlockIds,
  ]
  const blocks = [...uniqueOlder, ...current.blocks]

  if (pageBlockIds.length <= MAX_TIMELINE_PAGES) {
    return {
      blocks,
      pageBlockIds,
      detachedFromLatest: current.detachedFromLatest,
    }
  }

  pageBlockIds.pop()
  const retainedIds = new Set(pageBlockIds.flat())
  return {
    blocks: blocks.filter((block) => retainedIds.has(block.id)),
    pageBlockIds,
    detachedFromLatest: true,
  }
}

function mergeById(
  stable: ConversationBlock[],
  updates: ConversationBlock[]
): ConversationBlock[] {
  const merged = [...stable]
  for (const update of updates) {
    const index = merged.findIndex((block) => block.id === update.id)
    if (index === -1) {
      merged.push(update)
      continue
    }

    const existing = merged[index]
    // The durable page can include a settlement before the live preview is cleared.
    if (
      existing.kind === 'assistant' &&
      existing.status !== 'streaming' &&
      update.kind === 'assistant' &&
      update.status === 'streaming'
    ) {
      continue
    }
    merged[index] = update
  }
  return merged
}
