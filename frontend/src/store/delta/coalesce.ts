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

function formatToolOutputParts(
  parts: { stream: ToolOutputStream; delta: string }[]
): string {
  let out = ''
  for (let i = 0; i < parts.length; i += 1) {
    const part = parts[i]
    out += (part.stream === 'stderr' ? '\n[stderr] ' : '\n') + part.delta
  }
  return out
}

export function coalesceDeltas(deltas: ConversationDelta[]): CoalescedDelta[] {
  const result: CoalescedDelta[] = []
  for (let i = 0; i < deltas.length; i += 1) {
    const delta = deltas[i]
    const last = result[result.length - 1]
    switch (delta.kind) {
      case 'toolArgumentsDelta':
        if (
          last?.kind === 'toolArgumentsDelta' &&
          last.callId === delta.callId
        ) {
          last.delta += delta.delta
        } else {
          result.push({
            kind: 'toolArgumentsDelta',
            callId: delta.callId,
            delta: delta.delta,
          })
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

const TAIL_PROBE_LIMIT = 32

/**
 * Tail-first lazy exact index over `blocks`: resolves active-tail lookups in O(1) without
 * scanning history, and builds an exact full-history `Map` on the first lookup that misses
 * the tail window (no fixed capacity limit, exact last-occurrence semantics).
 */
export class LazyBlockIndex {
  private blockIndex: Map<string, number> | null = null
  private toolCallIndex: Map<string, number> | null = null

  private buildFullIndex(blocks: ConversationBlock[]): void {
    const byBlock = new Map<string, number>()
    const byTool = new Map<string, number>()
    for (let i = 0; i < blocks.length; i += 1) {
      const block = blocks[i]
      byBlock.set(block.id, i)
      if (block.kind === 'toolCall') {
        byTool.set(block.id, i)
      }
    }
    this.blockIndex = byBlock
    this.toolCallIndex = byTool
  }

  findBlockIndex(blocks: ConversationBlock[], blockId: string): number {
    if (this.blockIndex !== null) {
      return this.blockIndex.get(blockId) ?? -1
    }
    const stop = Math.max(0, blocks.length - TAIL_PROBE_LIMIT)
    for (let i = blocks.length - 1; i >= stop; i -= 1) {
      if (blocks[i].id === blockId) return i
    }
    if (stop === 0) return -1
    this.buildFullIndex(blocks)
    return this.blockIndex!.get(blockId) ?? -1
  }

  findToolCallIndex(blocks: ConversationBlock[], callId: string): number {
    if (this.toolCallIndex !== null) {
      return this.toolCallIndex.get(callId) ?? -1
    }
    const stop = Math.max(0, blocks.length - TAIL_PROBE_LIMIT)
    for (let i = blocks.length - 1; i >= stop; i -= 1) {
      const block = blocks[i]
      if (block.kind === 'toolCall' && block.id === callId) return i
    }
    if (stop === 0) return -1
    this.buildFullIndex(blocks)
    return this.toolCallIndex!.get(callId) ?? -1
  }

  recordPush(block: ConversationBlock, index: number): void {
    if (this.blockIndex !== null) {
      this.blockIndex.set(block.id, index)
      if (block.kind === 'toolCall') {
        this.toolCallIndex!.set(block.id, index)
      }
    }
  }

  recordReplace(block: ConversationBlock, index: number): void {
    if (this.blockIndex !== null) {
      this.blockIndex.set(block.id, index)
      if (block.kind === 'toolCall') {
        this.toolCallIndex!.set(block.id, index)
      }
    }
  }

  invalidate(): void {
    this.blockIndex = null
    this.toolCallIndex = null
  }
}

export function applyCoalescedDeltas(
  blocks: ConversationBlock[],
  coalesced: CoalescedDelta[],
  sharedIndex?: LazyBlockIndex,
  alreadyOwned = false
): ConversationBlock[] {
  if (coalesced.length === 0) return blocks

  const index = sharedIndex ?? new LazyBlockIndex()
  let targetBlocks = blocks
  let owned = alreadyOwned
  const ensureOwned = () => {
    if (!owned) {
      targetBlocks = targetBlocks.slice()
      owned = true
    }
  }

  for (let i = 0; i < coalesced.length; i += 1) {
    const c = coalesced[i]
    switch (c.kind) {
      case 'toolArgumentsDelta': {
        const idx = index.findToolCallIndex(targetBlocks, c.callId)
        if (idx === -1) break
        const block = targetBlocks[idx]
        if (block.kind !== 'toolCall' || block.status !== 'preparing') break
        ensureOwned()
        targetBlocks[idx] = { ...block, arguments: block.arguments + c.delta }
        break
      }
      case 'patchBlock': {
        const idx = index.findBlockIndex(targetBlocks, c.blockId)
        if (idx === -1) break
        const block = targetBlocks[idx]
        if (block.kind !== 'assistant' && block.kind !== 'toolCall') break
        ensureOwned()
        targetBlocks[idx] = { ...block, text: (block.text ?? '') + c.textDelta }
        break
      }
      case 'thinkingDelta': {
        const idx = index.findBlockIndex(targetBlocks, c.blockId)
        if (idx === -1) break
        const block = targetBlocks[idx]
        if (block.kind !== 'assistant') break
        ensureOwned()
        targetBlocks[idx] = {
          ...block,
          reasoningContent: (block.reasoningContent ?? '') + c.delta,
        }
        break
      }
      case 'toolOutput': {
        const idx = index.findToolCallIndex(targetBlocks, c.callId)
        if (idx === -1) break
        const block = targetBlocks[idx]
        if (block.kind !== 'toolCall' || toolCallIsTerminal(block.status)) break
        const output = formatToolOutputParts(c.parts)
        const prefix =
          output.startsWith('\n') && !block.text ? output.slice(1) : output
        ensureOwned()
        targetBlocks[idx] = {
          ...block,
          text: block.text + prefix,
          status: 'running',
        }
        break
      }
      case 'other':
        break
    }
  }

  return targetBlocks
}
