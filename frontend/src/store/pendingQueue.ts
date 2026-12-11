import type {
  PromptAttachmentWire,
  PromptSubmitResponse,
} from '../services/types'
import { isRegisteredSlashCommand } from '../lib/keybindings'
import { commandNoteBlock, isCompactCommand } from './delta/blockHelpers'
import { effectiveConversationPhase, isExecutionPhase } from './phaseHelpers'
import type { AppState, PendingMessage, PromptDelivery } from './types'

type StoreStateSlice = Pick<
  AppState,
  | 'activeSessionId'
  | 'blocks'
  | 'compactSubmitting'
  | 'control'
  | 'pendingMessages'
  | 'slashCommands'
  | 'transientHint'
>

type StorePatch<S extends StoreStateSlice> =
  | Partial<S>
  | ((current: S) => Partial<S>)

export interface PromptSubmitFollowUp {
  refreshSessions: () => Promise<void>
  rehydrateSameSession: () => Promise<void>
  switchSession: (sessionId: string) => Promise<void>
}

function compactSkipHint(message: string): string | null {
  const trimmed = message.trim()
  if (!trimmed || trimmed.startsWith('compact completed')) {
    return null
  }
  if (trimmed === 'compact skipped: Empty') {
    return '当前会话暂无可压缩的对话内容。'
  }
  if (trimmed === 'compact skipped: NothingToCompact') {
    return '当前对话内容较少，暂无需压缩上下文。'
  }
  if (trimmed.startsWith('compact skipped:')) {
    const reason = trimmed.slice('compact skipped:'.length).trim()
    return reason ? `未执行上下文压缩：${reason}` : '未执行上下文压缩。'
  }
  if (trimmed.startsWith('compact cancelled')) {
    return '上下文压缩已取消。'
  }
  return trimmed
}

export async function applyPromptSubmitResponse<S extends StoreStateSlice>(
  response: PromptSubmitResponse,
  options: {
    submittedSessionId: string
    compactCommand: boolean
    slashCommand: boolean
  },
  get: () => S,
  set: (patch: StorePatch<S>) => void,
  followUp: PromptSubmitFollowUp
): Promise<Exclude<PromptDelivery, 'queued' | 'injected'>> {
  if (response.kind === 'accepted') {
    if (get().activeSessionId === response.sessionId) {
      set(
        (current) =>
          ({
            control: {
              phase: 'thinking',
              canSubmitPrompt: false,
              canRequestCompact: current.control?.canRequestCompact ?? false,
              activeTurnId: response.turnId,
            },
          }) as Partial<S>
      )
    }
    return 'sent'
  }

  if (get().activeSessionId !== response.sessionId) {
    return 'handled'
  }

  if (options.compactCommand) {
    const skipHint = compactSkipHint(response.message)
    await followUp.refreshSessions()
    if (get().activeSessionId !== response.sessionId) {
      return 'handled'
    }
    if (response.sessionId === options.submittedSessionId) {
      await followUp.rehydrateSameSession()
    } else {
      await followUp.switchSession(response.sessionId)
    }
    if (skipHint && get().activeSessionId === response.sessionId) {
      set({ transientHint: skipHint } as Partial<S>)
    }
    return 'handled'
  }

  if (
    !options.slashCommand &&
    response.message.trim() &&
    response.message !== 'command handled'
  ) {
    set(
      (current) =>
        ({
          blocks: [...current.blocks, commandNoteBlock(response.message)],
        }) as Partial<S>
    )
  }
  return 'handled'
}

export interface PendingQueueFlusherDeps<S extends StoreStateSlice> {
  get: () => S
  set: (patch: StorePatch<S>) => void
  attachmentToWire: (
    attachment: PendingMessage['attachments'][number]
  ) => Promise<PromptAttachmentWire>
  submitPrompt: (
    sessionId: string,
    text: string,
    attachments: PromptAttachmentWire[]
  ) => Promise<PromptSubmitResponse>
  revokeAttachmentPreviews: (attachments: PendingMessage['attachments']) => void
  followUp: PromptSubmitFollowUp
}

export class PendingQueueFlusher<S extends StoreStateSlice = AppState> {
  private inFlight = false
  private readonly deps: PendingQueueFlusherDeps<S>

  constructor(deps: PendingQueueFlusherDeps<S>) {
    this.deps = deps
  }

  async flush(): Promise<void> {
    if (this.inFlight) return

    const initial = this.deps.get()
    const sessionId = initial.activeSessionId
    if (!sessionId || initial.pendingMessages.length === 0) return
    if (
      isExecutionPhase(
        effectiveConversationPhase(initial.control, initial.compactSubmitting)
      )
    ) {
      return
    }

    this.inFlight = true
    try {
      while (true) {
        const current = this.deps.get()
        if (current.activeSessionId !== sessionId) break
        if (
          isExecutionPhase(
            effectiveConversationPhase(
              current.control,
              current.compactSubmitting
            )
          )
        ) {
          break
        }

        const head = current.pendingMessages[0]
        if (!head) break

        const message: PendingMessage =
          head.delivery === 'inject' ? { ...head, delivery: 'queued' } : head

        this.deps.set(
          (state) =>
            ({
              pendingMessages: state.pendingMessages.filter(
                (item) => item.id !== message.id
              ),
            }) as Partial<S>
        )

        const compactCommand = isCompactCommand(
          message.text,
          current.slashCommands
        )
        const slashCommand = isRegisteredSlashCommand(
          message.text,
          current.slashCommands
        )
        if (compactCommand) {
          this.deps.set({ compactSubmitting: true } as Partial<S>)
        }

        try {
          const wire = await Promise.all(
            message.attachments.map(this.deps.attachmentToWire)
          )
          const response = await this.deps.submitPrompt(
            sessionId,
            message.text,
            wire
          )
          this.deps.revokeAttachmentPreviews(message.attachments)
          await applyPromptSubmitResponse(
            response,
            {
              submittedSessionId: sessionId,
              compactCommand,
              slashCommand,
            },
            this.deps.get,
            this.deps.set,
            this.deps.followUp
          )
          if (response.kind === 'accepted') {
            break
          }
        } catch (err) {
          if (this.deps.get().activeSessionId === sessionId) {
            this.deps.set(
              (state) =>
                ({
                  pendingMessages: [
                    message,
                    ...state.pendingMessages.filter(
                      (item) => item.id !== message.id
                    ),
                  ],
                  transientHint:
                    err instanceof Error ? err.message : '排队消息发送失败',
                }) as Partial<S>
            )
          } else {
            this.deps.revokeAttachmentPreviews(message.attachments)
          }
          break
        } finally {
          if (compactCommand && this.deps.get().activeSessionId === sessionId) {
            this.deps.set({ compactSubmitting: false } as Partial<S>)
          }
        }
      }
    } finally {
      this.inFlight = false
    }
  }
}
