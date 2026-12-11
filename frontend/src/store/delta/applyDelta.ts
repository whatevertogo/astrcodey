import type {
  AgentSessionLink,
  ConversationBlock,
  ConversationControlState,
  ConversationDelta,
  PendingAskUserQuestion,
} from '../../services/types'
import { toolCallIsTerminal } from '../../services/types'
import { decodeAskUserCustomEvent } from '../../services/protocol'
import type { AppState } from '../types'
import { applyAgentSessionUpdate, upsertBlock } from './blockHelpers'
import {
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

function findBlockIndexFromTail(
  blocks: ConversationBlock[],
  blockId: string
): number {
  for (let i = blocks.length - 1; i >= 0; i -= 1) {
    if (blocks[i].id === blockId) return i
  }
  return -1
}

function findToolCallIndexFromTail(
  blocks: ConversationBlock[],
  callId: string
): number {
  for (let i = blocks.length - 1; i >= 0; i -= 1) {
    const block = blocks[i]
    if (block.kind === 'toolCall' && block.id === callId) return i
  }
  return -1
}

function isNewlySettledToolCall(
  blocks: ConversationBlock[],
  block: Extract<ConversationBlock, { kind: 'toolCall' }>
): boolean {
  if (!toolCallIsTerminal(block.status)) {
    return false
  }
  const existingIdx = findToolCallIndexFromTail(blocks, block.id)
  if (existingIdx === -1) return true
  const existing = blocks[existingIdx]
  return existing.kind !== 'toolCall' || !toolCallIsTerminal(existing.status)
}

export type ConversationRenderState = Pick<
  AppState,
  | 'blocks'
  | 'transientBlockOwners'
  | 'control'
  | 'cursor'
  | 'compactSubmitting'
  | 'agentSessions'
  | 'pendingAskUserQuestions'
  | 'resolvedAskUserCallIds'
  | 'pendingAskUserRefreshInFlight'
  | 'askUserEventRevision'
  | 'transientHint'
  | 'timelineDetachedFromLatest'
> & {
  settledToolCount?: number
  settledMutationCount?: number
}

type ConversationRenderPatch = Partial<ConversationRenderState>

/** 审批与提问属于会话，pending map 用 sessionId+运行时 callId 索引。 */
export function pendingAskUserKey(sessionId: string, callId: string): string {
  return `${sessionId}:${callId}`
}

export function mergePendingAskUserSnapshot(
  currentPending: Record<string, PendingAskUserQuestion>,
  resolvedCallIds: Record<string, string>,
  snapshot: PendingAskUserQuestion[],
  pendingAtStart: Readonly<Record<string, PendingAskUserQuestion>>,
  eventsArrivedDuringRequest: boolean
): Pick<
  ConversationRenderState,
  'pendingAskUserQuestions' | 'resolvedAskUserCallIds'
> {
  const pending: Record<string, PendingAskUserQuestion> = {}
  // 全局快照是权威基线；请求期间已 resolved 的条目不能被旧快照复活。
  for (const question of snapshot) {
    const key = pendingAskUserKey(question.sessionId, question.callId)
    if (eventsArrivedDuringRequest && resolvedCallIds[key]) continue
    pending[key] = question
  }
  // 请求期间经 SSE 新到达的 pending 比快照新，不能被旧快照丢弃。
  if (eventsArrivedDuringRequest) {
    for (const [key, question] of Object.entries(currentPending)) {
      // 对象身份区分请求开始时的条目与请求期间新解码的 SSE 条目。
      if (pendingAtStart[key] !== question && !resolvedCallIds[key]) {
        pending[key] = question
      }
    }
  }

  return {
    pendingAskUserQuestions: pending,
    resolvedAskUserCallIds: {},
  }
}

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
    left.finalSessionId === right.finalSessionId &&
    left.summary === right.summary &&
    left.error === right.error &&
    left.phase === right.phase &&
    left.currentTool === right.currentTool
  )
}

function updateToolCall(
  blocks: ConversationBlock[],
  blockId: string,
  update: (
    block: Extract<ConversationBlock, { kind: 'toolCall' }>
  ) => Extract<ConversationBlock, { kind: 'toolCall' }>
): ConversationBlock[] {
  const index = findToolCallIndexFromTail(blocks, blockId)
  if (index === -1) return blocks

  const block = blocks[index]
  if (block.kind !== 'toolCall') return blocks

  const updated = update(block)
  if (updated === block) return blocks

  const next = [...blocks]
  next[index] = updated
  return next
}

/**
 * Applies one animation frame worth of conversation changes without notifying
 * subscribers between individual deltas.
 */
export function reduceConversationDeltas(
  current: ConversationRenderState,
  deltas: ConversationDelta[],
  cursor?: string | null,
  nowMs: number = performance.now()
): ConversationRenderPatch {
  let blocks = current.blocks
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
  let control = current.control
  let agentSessions = current.agentSessions
  let pendingAskUserQuestions = current.pendingAskUserQuestions
  let resolvedAskUserCallIds = current.resolvedAskUserCallIds
  let askUserEventRevision = current.askUserEventRevision
  let transientHint = current.transientHint
  let pendingBlockDeltas: BlockDelta[] = []
  const updateVisibleBlocks = !current.timelineDetachedFromLatest

  const flushBlockDeltas = () => {
    if (pendingBlockDeltas.length === 0) return
    blocks = applyCoalescedDeltas(blocks, pendingBlockDeltas)
    pendingBlockDeltas = []
  }

  const promoteTransientBlock = (blockId: string) => {
    if (transientBlockOwners[blockId] === undefined) return
    transientBlockOwners = { ...transientBlockOwners }
    delete transientBlockOwners[blockId]
  }

  for (const coalesced of coalesceDeltas(deltas)) {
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
        promoteTransientBlock(delta.callId)
        break

      case 'toolExecutionStarted':
        if (!updateVisibleBlocks) break
        blocks = updateToolCall(blocks, delta.callId, (block) =>
          block.status === 'preparing' || block.status === 'pending'
            ? { ...block, status: 'running' }
            : block
        )
        break

      case 'toolCallSettled': {
        const existingIndex = findToolCallIndexFromTail(blocks, delta.callId)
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
              const next = [...blocks]
              next[existingIndex] = {
                ...existingTool,
                status: delta.status,
                text: delta.text,
                metadata: delta.metadata,
                approval: undefined,
              }
              blocks = next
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
          if (isNewlySettledToolCall(blocks, delta.block)) {
            recordSettledTool(delta.block.name)
          } else if (
            !updateVisibleBlocks &&
            !toolCallIsTerminal(delta.block.status)
          ) {
            detachedToolNames.set(delta.block.id, delta.block.name)
          }
        }
        if (!updateVisibleBlocks) break
        const baseBlocks =
          delta.block.kind === 'compactSummary'
            ? blocks.filter((block) => block.kind !== 'compactSummary')
            : blocks
        blocks = upsertBlock(baseBlocks, delta.block)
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
        const existingIndex = findBlockIndexFromTail(blocks, delta.block.id)
        const existing =
          existingIndex !== -1 ? blocks[existingIndex] : undefined
        if (
          existing?.kind === 'toolCall' &&
          toolCallIsTerminal(existing.status)
        )
          break
        blocks = upsertBlock(blocks, delta.block)
        if (transientBlockOwners[delta.block.id] !== delta.turnId) {
          transientBlockOwners = {
            ...transientBlockOwners,
            [delta.block.id]: delta.turnId,
          }
        }
        break
      }

      case 'clearTransientBlocks': {
        if (!updateVisibleBlocks) break
        const ownedIds = Object.entries(transientBlockOwners)
          .filter(([, turnId]) => turnId === delta.turnId)
          .map(([blockId]) => blockId)
        if (ownedIds.length === 0) break
        const owned = new Set(ownedIds)
        blocks = blocks.filter((block) => !owned.has(block.id))
        transientBlockOwners = { ...transientBlockOwners }
        for (const blockId of ownedIds) delete transientBlockOwners[blockId]
        break
      }

      case 'finalizeBlock':
        if (
          delta.block.kind === 'toolCall' &&
          isNewlySettledToolCall(blocks, delta.block)
        ) {
          recordSettledTool(delta.block.name)
        }
        if (!updateVisibleBlocks) break
        blocks = upsertBlock(blocks, delta.block)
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
          agentSessions = [...agentSessions, nextSession]
          break
        }

        const current = agentSessions[index]
        const nextSession = applyAgentSessionUpdate(current, update)
        if (!nextSession) break
        if (sameAgentSession(current, nextSession)) break

        const next = [...agentSessions]
        next[index] = nextSession
        agentSessions = next
        break
      }

      case 'agentSessionRemoved': {
        const next = agentSessions.filter(
          (session) => session.childSessionId !== delta.childSessionId
        )
        if (next.length !== agentSessions.length) {
          agentSessions = next
        }
        break
      }

      case 'extensionRegistryChanged':
        transientHint = '扩展已更新'
        break

      case 'customEvent': {
        if (delta.extensionId !== 'astrcode-ask-user') break
        try {
          const decoded = decodeAskUserCustomEvent(
            delta.eventType,
            delta.payload,
            nowMs
          )
          if (!decoded) break
          if (decoded.kind === 'pending') {
            const pending = decoded.question
            const key = pendingAskUserKey(pending.sessionId, pending.callId)
            if (pendingAskUserQuestions[key]) {
              break
            }
            if (resolvedAskUserCallIds[key]) {
              const nextResolved = { ...resolvedAskUserCallIds }
              delete nextResolved[key]
              resolvedAskUserCallIds = nextResolved
            }
            pendingAskUserQuestions = {
              ...pendingAskUserQuestions,
              [key]: pending,
            }
            askUserEventRevision += 1
            break
          }

          const { sessionId, callId } = decoded
          const key = pendingAskUserKey(sessionId, callId)
          const wasPending = pendingAskUserQuestions[key] !== undefined
          const trackResolution = current.pendingAskUserRefreshInFlight
          if (
            !wasPending &&
            (!trackResolution || resolvedAskUserCallIds[key] === sessionId)
          ) {
            break
          }
          if (wasPending) {
            const nextPending = { ...pendingAskUserQuestions }
            delete nextPending[key]
            pendingAskUserQuestions = nextPending
          }
          if (trackResolution) {
            resolvedAskUserCallIds = {
              ...resolvedAskUserCallIds,
              [key]: sessionId,
            }
          }
          askUserEventRevision += 1
        } catch (error) {
          console.warn('Ignoring invalid ask-user event', error)
        }
        break
      }

      case 'toolApprovalRequested':
        if (!updateVisibleBlocks) break
        blocks = updateToolCall(blocks, delta.approval.callId, (block) => ({
          ...block,
          approval: delta.approval,
        }))
        break

      case 'toolApprovalResolved':
        if (!updateVisibleBlocks) break
        blocks = updateToolCall(blocks, delta.callId, (block) => {
          const next = { ...block }
          delete next.approval
          return next
        })
        break

      case 'rehydrateRequired':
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
  if (pendingAskUserQuestions !== current.pendingAskUserQuestions) {
    patch.pendingAskUserQuestions = pendingAskUserQuestions
  }
  if (resolvedAskUserCallIds !== current.resolvedAskUserCallIds) {
    patch.resolvedAskUserCallIds = resolvedAskUserCallIds
  }
  if (askUserEventRevision !== current.askUserEventRevision) {
    patch.askUserEventRevision = askUserEventRevision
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
  cursor?: string | null,
  nowMs: number = performance.now()
): void {
  if (deltas.length === 0 && cursor === undefined) return

  set((current) => {
    const patch = reduceConversationDeltas(current, deltas, cursor, nowMs)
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
