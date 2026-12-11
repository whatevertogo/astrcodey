import type {
  ConversationBlock,
  ConversationDelta,
  ToolOutputStream,
} from '../../services/types'
import { toolCallIsTerminal } from '../../services/types'

export type CoalescedDelta =
  | { kind: 'toolArgumentsDelta'; callId: string; delta: string }
  | { kind: 'patchBlock'; blockId: string; textDelta: string }
  | { kind: 'thinkingDelta'; blockId: string; delta: string }
  | {
      kind: 'toolOutput'
      callId: string
      parts: { stream: ToolOutputStream; delta: string }[]
    }
  | { kind: 'other'; delta: ConversationDelta }

export function coalesceDeltas(deltas: ConversationDelta[]): CoalescedDelta[] {
  const result: CoalescedDelta[] = []
  for (const delta of deltas) {
    const last = result[result.length - 1]
    switch (delta.kind) {
      case 'toolArgumentsDelta':
        if (
          last?.kind === 'toolArgumentsDelta' &&
          last.callId === delta.callId
        ) {
          last.delta += delta.delta
        } else {
          result.push({ ...delta })
        }
        break
      case 'patchBlock':
        if (last?.kind === 'patchBlock' && last.blockId === delta.blockId) {
          last.textDelta += delta.textDelta
        } else {
          result.push({
            kind: 'patchBlock',
            blockId: delta.blockId,
            textDelta: delta.textDelta,
          })
        }
        break
      case 'thinkingDelta':
        if (last?.kind === 'thinkingDelta' && last.blockId === delta.blockId) {
          last.delta += delta.delta
        } else {
          result.push({
            kind: 'thinkingDelta',
            blockId: delta.blockId,
            delta: delta.delta,
          })
        }
        break
      case 'toolOutput':
        if (last?.kind === 'toolOutput' && last.callId === delta.callId) {
          last.parts.push({ stream: delta.stream, delta: delta.delta })
        } else {
          result.push({
            kind: 'toolOutput',
            callId: delta.callId,
            parts: [{ stream: delta.stream, delta: delta.delta }],
          })
        }
        break
      default:
        result.push({ kind: 'other', delta })
    }
  }

  return result
}

const FULL_INDEX_THRESHOLD = 8

export function applyCoalescedDeltas(
  blocks: ConversationBlock[],
  coalesced: CoalescedDelta[]
): ConversationBlock[] {
  if (coalesced.length === 0) return blocks

  const mutations = new Map<number, ConversationBlock>()
  let blockIndex: Map<string, number> | null = null
  let toolCallIndex: Map<string, number> | null = null
  const tailBlockCache = new Map<string, number>()
  const tailToolCallCache = new Map<string, number>()

  if (coalesced.length >= FULL_INDEX_THRESHOLD) {
    blockIndex = new Map<string, number>()
    toolCallIndex = new Map<string, number>()
    for (let index = 0; index < blocks.length; index += 1) {
      const block = blocks[index]
      if (!blockIndex.has(block.id)) {
        blockIndex.set(block.id, index)
      }
      if (block.kind === 'toolCall' && !toolCallIndex.has(block.id)) {
        toolCallIndex.set(block.id, index)
      }
    }
  }

  const resolveBlockIndex = (blockId: string): number | undefined => {
    if (blockIndex) return blockIndex.get(blockId)
    const cached = tailBlockCache.get(blockId)
    if (cached !== undefined) return cached === -1 ? undefined : cached
    for (let i = blocks.length - 1; i >= 0; i -= 1) {
      if (blocks[i].id === blockId) {
        tailBlockCache.set(blockId, i)
        return i
      }
    }
    tailBlockCache.set(blockId, -1)
    return undefined
  }

  const resolveToolCallIndex = (callId: string): number | undefined => {
    if (toolCallIndex) return toolCallIndex.get(callId)
    const cached = tailToolCallCache.get(callId)
    if (cached !== undefined) return cached === -1 ? undefined : cached
    for (let i = blocks.length - 1; i >= 0; i -= 1) {
      const block = blocks[i]
      if (block.kind === 'toolCall' && block.id === callId) {
        tailToolCallCache.set(callId, i)
        return i
      }
    }
    tailToolCallCache.set(callId, -1)
    return undefined
  }

  let changed = false

  for (const c of coalesced) {
    switch (c.kind) {
      case 'toolArgumentsDelta': {
        const idx = resolveToolCallIndex(c.callId)
        if (idx === undefined) break
        const block = mutations.get(idx) ?? blocks[idx]
        if (block.kind !== 'toolCall' || block.status !== 'preparing') break
        mutations.set(idx, { ...block, arguments: block.arguments + c.delta })
        changed = true
        break
      }
      case 'patchBlock': {
        const idx = resolveBlockIndex(c.blockId)
        if (idx === undefined) break
        const block = mutations.get(idx) ?? blocks[idx]
        if (block.kind !== 'assistant' && block.kind !== 'toolCall') break
        mutations.set(idx, { ...block, text: (block.text ?? '') + c.textDelta })
        changed = true
        break
      }
      case 'thinkingDelta': {
        const idx = resolveBlockIndex(c.blockId)
        if (idx === undefined) break
        const block = mutations.get(idx) ?? blocks[idx]
        if (block.kind !== 'assistant') break
        mutations.set(idx, {
          ...block,
          reasoningContent: (block.reasoningContent ?? '') + c.delta,
        })
        changed = true
        break
      }
      case 'toolOutput': {
        const output = c.parts
          .map((p) => (p.stream === 'stderr' ? '\n[stderr] ' : '\n') + p.delta)
          .join('')
        const idx = resolveToolCallIndex(c.callId)
        if (idx === undefined) break
        const block = mutations.get(idx) ?? blocks[idx]
        if (block.kind !== 'toolCall' || toolCallIsTerminal(block.status)) break
        const prefix =
          output.startsWith('\n') && !block.text ? output.slice(1) : output
        mutations.set(idx, {
          ...block,
          text: block.text + prefix,
          status: 'running',
        })
        changed = true
        break
      }
      case 'other':
        break
    }
  }

  let newBlocks = blocks
  if (changed) {
    newBlocks = [...blocks]
    for (const [idx, block] of mutations) {
      newBlocks[idx] = block
    }
  }

  return newBlocks
}
