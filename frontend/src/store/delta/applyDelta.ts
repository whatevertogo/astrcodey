import type {
  AgentSessionLink,
  ConversationBlock,
  ConversationControlState,
  ConversationDelta,
} from '../../services/types'
import { toolCallIsTerminal } from '../../services/types'
import type { AppState } from '../types'
import { applyAgentSessionUpdate, mergeBlock } from './blockHelpers'
import {
  LazyBlockIndex,
  applyCoalescedDeltas,
  coalesceDeltas,
  type CoalescedDelta,
} from './coalesce'
import { applyConversationDeltaEffects } from './effects'

type BlockDelta = Exclude<CoalescedDelta, { kind: 'other' }>

function isWorkspaceMutatingTool(name: string): boolean {
  return (
    name === 'write' || name === 'edit' || name === 'patch' || name === 'shell'
  )
}

export type ConversationRenderState = Pick<
  AppState,
  | 'blocks'
  | 'transientBlockOwners'
  | 'control'
  | 'cursor'
  | 'compactSubmitting'
  | 'agentSessions'
  | 'transientHint'
  | 'timelineDetachedFromLatest'
> & {
  settledToolCount?: number
  settledMutationCount?: number
}

type ConversationRenderPatch = Partial<ConversationRenderState>

function sameControlState(
  left: ConversationControlState | null,
  right: ConversationControlState
): boolean {
  return (
    left !== null &&
    left.phase === right.phase &&
    left.canSubmitPrompt === right.canSubmitPrompt &&
    left.canRequestCompact === right.canRequestCompact &&
    left.activeTurnId === right.activeTurnId &&
    left.retryStatus?.status === right.retryStatus?.status &&
    left.retryStatus?.attempt === right.retryStatus?.attempt &&
    left.retryStatus?.maxRetries === right.retryStatus?.maxRetries &&
    left.retryStatus?.delayMs === right.retryStatus?.delayMs
  )
}

function sameAgentSession(
  left: AgentSessionLink,
  right: AgentSessionLink
): boolean {
  return (
    left.childSessionId === right.childSessionId &&
    left.toolCallId === right.toolCallId &&
    left.agentName === right.agentName &&
    left.task === right.task &&
    left.status === right.status &&
    left.summary === right.summary &&
    left.error === right.error &&
    left.phase === right.phase &&
    left.currentTool === right.currentTool
  )
}

/**
 * Applies one animation frame worth of conversation changes without notifying
 * subscribers between individual deltas.
 */
export function reduceConversationDeltas(
  current: ConversationRenderState,
  deltas: ConversationDelta[],
  cursor?: string | null
): ConversationRenderPatch {
  let blocks = current.blocks
  let blocksOwned = false
  const blockIndex = new LazyBlockIndex()

  const ensureMutableBlocks = () => {
    if (!blocksOwned) {
      blocks = blocks.slice()
      blocksOwned = true
    }
  }

  const isNewlySettledToolCall = (
    block: Extract<ConversationBlock, { kind: 'toolCall' }>
  ): boolean => {
    if (!toolCallIsTerminal(block.status)) return false
    const existingIdx = blockIndex.findToolCallIndex(blocks, block.id)
    if (existingIdx === -1) return true
    const existing = blocks[existingIdx]
    return existing.kind !== 'toolCall' || !toolCallIsTerminal(existing.status)
  }

  const upsertBlockInPlace = (block: ConversationBlock) => {
    const existingIdx = blockIndex.findBlockIndex(blocks, block.id)
    ensureMutableBlocks()
    if (existingIdx === -1) {
      blocks.push(block)
      blockIndex.recordPush(block, blocks.length - 1)
      return
    }
    const merged = mergeBlock(blocks[existingIdx], block)
    blocks[existingIdx] = merged
    blockIndex.recordReplace(merged, existingIdx)
  }

  const updateToolCallInPlace = (
    callId: string,
    update: (
      block: Extract<ConversationBlock, { kind: 'toolCall' }>
    ) => Extract<ConversationBlock, { kind: 'toolCall' }>
  ) => {
    const existingIdx = blockIndex.findToolCallIndex(blocks, callId)
    if (existingIdx === -1) return
    const existing = blocks[existingIdx]
    if (existing.kind !== 'toolCall') return
    const updated = update(existing)
    if (updated === existing) return
    ensureMutableBlocks()
    blocks[existingIdx] = updated
  }

  const initialSettledToolCount = current.settledToolCount ?? 0
  let settledToolCount = initialSettledToolCount
  const initialSettledMutationCount = current.settledMutationCount ?? 0
  let settledMutationCount = initialSettledMutationCount
  const detachedToolNames = new Map<string, string>()
  const recordSettledTool = (name: string) => {
    settledToolCount += 1
    if (isWorkspaceMutatingTool(name)) {
      settledMutationCount += 1
    }
  }
  const initialTransientBlockOwners = current.transientBlockOwners ?? {}
  let transientBlockOwners = initialTransientBlockOwners
  let transientOwnersOwned = false
  let control = current.control
  let agentSessions = current.agentSessions
  let agentSessionsOwned = false
  let transientHint = current.transientHint
  let pendingBlockDeltas: BlockDelta[] = []
  const updateVisibleBlocks = !current.timelineDetachedFromLatest

  const ensureMutableTransientOwners = () => {
    if (!transientOwnersOwned) {
      transientBlockOwners = { ...transientBlockOwners }
      transientOwnersOwned = true
    }
  }

  const flushBlockDeltas = () => {
    if (pendingBlockDeltas.length === 0) return
    const nextBlocks = applyCoalescedDeltas(
      blocks,
      pendingBlockDeltas,
      blockIndex,
      blocksOwned
    )
    if (nextBlocks !== blocks) {
      blocks = nextBlocks
      blocksOwned = true
    }
    pendingBlockDeltas = []
  }

  const promoteTransientBlock = (blockId: string) => {
    if (transientBlockOwners[blockId] === undefined) return
    ensureMutableTransientOwners()
    delete transientBlockOwners[blockId]
  }

  const coalescedList = coalesceDeltas(deltas)
  for (let i = 0; i < coalescedList.length; i += 1) {
    const coalesced = coalescedList[i]
    if (coalesced.kind !== 'other') {
      if (updateVisibleBlocks) pendingBlockDeltas.push(coalesced)
      continue
    }

    const delta = coalesced.delta
    switch (delta.kind) {
      // These fields are independent of the visible blocks.
      case 'updateControlState':
      case 'agentSessionUpdated':
      case 'agentSessionRemoved':
      case 'extensionRegistryChanged':
      case 'sessionDeleted':
        break
      default:
        flushBlockDeltas()
    }

    switch (delta.kind) {
      case 'toolCallPreviewDiscarded':
        if (
          !updateVisibleBlocks ||
          transientBlockOwners[delta.callId] === undefined
        )
          break
        blocks = blocks.filter((block) => block.id !== delta.callId)
        blocksOwned = true
        blockIndex.invalidate()
        promoteTransientBlock(delta.callId)
        break

      case 'toolExecutionStarted':
        if (!updateVisibleBlocks) break
        updateToolCallInPlace(delta.callId, (block) =>
          block.status === 'preparing' || block.status === 'pending'
            ? { ...block, status: 'running' }
            : block
        )
        break

      case 'toolCallSettled': {
        const existingIndex = blockIndex.findToolCallIndex(blocks, delta.callId)
        if (existingIndex !== -1) {
          const existingTool = blocks[existingIndex]
          if (existingTool.kind === 'toolCall') {
            if (
              !toolCallIsTerminal(existingTool.status) &&
              toolCallIsTerminal(delta.status)
            ) {
              recordSettledTool(existingTool.name)
            }
            if (updateVisibleBlocks) {
              ensureMutableBlocks()
              blocks[existingIndex] = {
                ...existingTool,
                status: delta.status,
                text: delta.text,
                metadata: delta.metadata,
                approval: undefined,
              }
              promoteTransientBlock(delta.callId)
            }
          }
        } else if (!updateVisibleBlocks && toolCallIsTerminal(delta.status)) {
          const detachedName = detachedToolNames.get(delta.callId)
          if (detachedName !== undefined) {
            recordSettledTool(detachedName)
            detachedToolNames.delete(delta.callId)
          } else {
            // While detached, the start block may not be in the visible window;
            // bump both counters conservatively so workspace refresh stays fresh.
            settledToolCount += 1
            settledMutationCount += 1
          }
        }
        break
      }
      case 'appendBlock': {
        if (delta.block.kind === 'toolCall') {
          if (isNewlySettledToolCall(delta.block)) {
            recordSettledTool(delta.block.name)
          } else if (
            !updateVisibleBlocks &&
            !toolCallIsTerminal(delta.block.status)
          ) {
            detachedToolNames.set(delta.block.id, delta.block.name)
          }
        }
        if (!updateVisibleBlocks) break
        if (delta.block.kind === 'compactSummary') {
          blocks = blocks.filter((block) => block.kind !== 'compactSummary')
          blocksOwned = true
          blockIndex.invalidate()
        }
        upsertBlockInPlace(delta.block)
        promoteTransientBlock(delta.block.id)
        break
      }

      case 'appendTransientBlock': {
        if (!updateVisibleBlocks) {
          if (
            delta.block.kind === 'toolCall' &&
            !toolCallIsTerminal(delta.block.status)
          ) {
            detachedToolNames.set(delta.block.id, delta.block.name)
          }
          break
        }
        const existingIndex = blockIndex.findBlockIndex(blocks, delta.block.id)
        const existing =
          existingIndex !== -1 ? blocks[existingIndex] : undefined
        if (
          existing?.kind === 'toolCall' &&
          toolCallIsTerminal(existing.status)
        )
          break
        upsertBlockInPlace(delta.block)
        if (transientBlockOwners[delta.block.id] !== delta.turnId) {
          ensureMutableTransientOwners()
          transientBlockOwners[delta.block.id] = delta.turnId
        }
        break
      }

      case 'clearTransientBlocks': {
        if (!updateVisibleBlocks) break
        const owned = new Set<string>()
        for (const [blockId, turnId] of Object.entries(transientBlockOwners)) {
          if (turnId === delta.turnId) {
            owned.add(blockId)
          }
        }
        if (owned.size === 0) break
        blocks = blocks.filter((block) => !owned.has(block.id))
        blocksOwned = true
        blockIndex.invalidate()
        ensureMutableTransientOwners()
        for (const blockId of owned) delete transientBlockOwners[blockId]
        break
      }

      case 'finalizeBlock':
        if (
          delta.block.kind === 'toolCall' &&
          isNewlySettledToolCall(delta.block)
        ) {
          recordSettledTool(delta.block.name)
        }
        if (!updateVisibleBlocks) break
        upsertBlockInPlace(delta.block)
        promoteTransientBlock(delta.block.id)
        break

      case 'updateControlState': {
        if (!sameControlState(control, delta.control)) {
          control = delta.control
        }
        break
      }

      case 'agentSessionUpdated': {
        const update = delta.agentSession
        const index = agentSessions.findIndex(
          (session) => session.childSessionId === update.childSessionId
        )
        if (index === -1) {
          const nextSession = applyAgentSessionUpdate(undefined, update)
          if (!nextSession) break
          if (!agentSessionsOwned) {
            agentSessions = agentSessions.slice()
            agentSessionsOwned = true
          }
          agentSessions.push(nextSession)
          break
        }

        const currentSession = agentSessions[index]
        const nextSession = applyAgentSessionUpdate(currentSession, update)
        if (!nextSession) break
        if (sameAgentSession(currentSession, nextSession)) break

        if (!agentSessionsOwned) {
          agentSessions = agentSessions.slice()
          agentSessionsOwned = true
        }
        agentSessions[index] = nextSession
        break
      }

      case 'agentSessionRemoved': {
        const next = agentSessions.filter(
          (session) => session.childSessionId !== delta.childSessionId
        )
        if (next.length !== agentSessions.length) {
          agentSessions = next
          agentSessionsOwned = true
        }
        break
      }

      case 'extensionRegistryChanged':
        transientHint = '扩展已更新'
        break

      case 'toolApprovalRequested':
        if (!updateVisibleBlocks) break
        updateToolCallInPlace(delta.approval.callId, (block) => ({
          ...block,
          approval: delta.approval,
        }))
        break

      case 'toolApprovalResolved':
        if (!updateVisibleBlocks) break
        updateToolCallInPlace(delta.callId, (block) => {
          const next = { ...block }
          delete next.approval
          return next
        })
        break

      case 'rehydrateRequired':
      case 'sessionDeleted':
        break

      case 'patchBlock':
      case 'thinkingDelta':
      case 'toolOutput':
      case 'toolArgumentsDelta':
        // These variants were converted to BlockDelta by coalesceDeltas.
        break
    }
  }

  flushBlockDeltas()

  const patch: ConversationRenderPatch = {}
  if (blocks !== current.blocks) patch.blocks = blocks
  if (settledToolCount !== initialSettledToolCount) {
    patch.settledToolCount = settledToolCount
  }
  if (settledMutationCount !== initialSettledMutationCount) {
    patch.settledMutationCount = settledMutationCount
  }
  if (transientBlockOwners !== initialTransientBlockOwners) {
    patch.transientBlockOwners = transientBlockOwners
  }
  if (control !== current.control) patch.control = control
  if (agentSessions !== current.agentSessions) {
    patch.agentSessions = agentSessions
  }
  if (transientHint !== current.transientHint) {
    patch.transientHint = transientHint
  }
  if (cursor !== undefined && cursor !== current.cursor) {
    patch.cursor = cursor
  }
  return patch
}

export function applyDeltasToState(
  deltas: ConversationDelta[],
  get: () => AppState,
  set: (
    partial: Partial<AppState> | ((current: AppState) => Partial<AppState>)
  ) => void,
  cursor?: string | null
): void {
  if (deltas.length === 0 && cursor === undefined) return

  set((current) => {
    const patch = reduceConversationDeltas(current, deltas, cursor)
    return Object.keys(patch).length > 0 ? patch : current
  })
  applyConversationDeltaEffects(deltas, get)
}

export function applyDeltaToState(
  delta: ConversationDelta,
  get: () => AppState,
  set: (
    partial: Partial<AppState> | ((current: AppState) => Partial<AppState>)
  ) => void
): void {
  applyDeltasToState([delta], get, set)
}
