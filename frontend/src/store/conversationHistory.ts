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
  const currentIds = new Set<string>()
  for (let i = 0; i < current.blocks.length; i += 1) {
    currentIds.add(current.blocks[i].id)
  }

  const uniqueOlder: ConversationBlock[] = []
  const uniqueOlderIds: string[] = []
  for (let i = 0; i < older.length; i += 1) {
    const block = older[i]
    if (!currentIds.has(block.id)) {
      uniqueOlder.push(block)
      uniqueOlderIds.push(block.id)
    }
  }

  const pageBlockIds = [uniqueOlderIds, ...current.pageBlockIds]
  if (pageBlockIds.length <= MAX_TIMELINE_PAGES) {
    const blocks = uniqueOlder.slice()
    for (let i = 0; i < current.blocks.length; i += 1) {
      blocks.push(current.blocks[i])
    }
    return {
      blocks,
      pageBlockIds,
      detachedFromLatest: current.detachedFromLatest,
    }
  }

  pageBlockIds.pop()
  const retainedIds = new Set<string>()
  for (let p = 0; p < pageBlockIds.length; p += 1) {
    const ids = pageBlockIds[p]
    for (let j = 0; j < ids.length; j += 1) {
      retainedIds.add(ids[j])
    }
  }

  // `uniqueOlder` is `pageBlockIds[0]` so every element is guaranteed retained.
  const blocks = uniqueOlder.slice()
  for (let i = 0; i < current.blocks.length; i += 1) {
    const block = current.blocks[i]
    if (retainedIds.has(block.id)) {
      blocks.push(block)
    }
  }
  return {
    blocks,
    pageBlockIds,
    detachedFromLatest: true,
  }
}

function mergeById(
  stable: ConversationBlock[],
  updates: ConversationBlock[]
): ConversationBlock[] {
  if (updates.length === 0) return stable.slice()

  const merged = stable.slice()
  let idIndex: Map<string, number> | null = null
  if (updates.length > 1 && merged.length > 16) {
    idIndex = new Map<string, number>()
    for (let i = 0; i < merged.length; i += 1) {
      if (!idIndex.has(merged[i].id)) {
        idIndex.set(merged[i].id, i)
      }
    }
  }

  for (let u = 0; u < updates.length; u += 1) {
    const update = updates[u]
    let index = -1
    if (idIndex !== null) {
      index = idIndex.get(update.id) ?? -1
    } else {
      for (let i = 0; i < merged.length; i += 1) {
        if (merged[i].id === update.id) {
          index = i
          break
        }
      }
    }
    if (index === -1) {
      merged.push(update)
      if (idIndex !== null) idIndex.set(update.id, merged.length - 1)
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
