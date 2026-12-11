import { create } from 'zustand'
import * as api from '../services/api'
import {
  startWebDaemonLease,
  type ActiveDaemonLease,
} from '../services/daemonLease'
import { resolveHostBridge, shouldExpectTauriHost } from '../lib/hostBridge'
import { errorMessage } from '../lib/utils'
import type { ConversationDelta, PromptAttachment } from '../services/types'
import {
  applyDeltaToState,
  mergePendingAskUserSnapshot,
} from './delta/applyDelta'
import { isRegisteredSlashCommand } from '../lib/keybindings'
import {
  attachmentToWire,
  revokeAttachmentPreviews,
} from '../lib/composerAttachments'
import { isCompactCommand, withTimeout } from './delta/blockHelpers'
import {
  applyPromptSubmitResponse,
  PendingQueueFlusher,
  type PromptSubmitFollowUp,
} from './pendingQueue'
import { startSessionStream } from './stream'
import { useWorkspaceStore } from './workspace'
import {
  PendingAskUserPoller,
  type PendingAskUserPollScheduler,
} from './pendingAskUserPoller'
import {
  canInjectMidTurn,
  effectiveConversationPhase,
  isExecutionPhase,
} from './phaseHelpers'
import {
  computeInitialProjectFolderOrder,
  syncProjectFolderOrder,
} from '../components/Sidebar/projectFolderOrder'
import type { AppState, PromptDelivery } from './types'
import {
  buildConversationView,
  prependTimelinePage,
} from './conversationHistory'

let commandRefreshGeneration = 0
let sessionSwitchGeneration = 0
let conversationRefreshGeneration = 0
let conversationRehydrateGeneration = 0
let pendingAskRefreshGeneration = 0
let pendingAskUserPoller: PendingAskUserPoller | null = null
let pendingQueueFlusher: PendingQueueFlusher | null = null
let webDaemonLease: ActiveDaemonLease | null = null
let desktopDaemonEventUnlisten: (() => void) | null = null
let initServerPromise: Promise<void> | null = null
let serverInitialized = false
const injectingPendingIds = new Set<string>()

const DAEMON_RECONNECTED_EVENT = 'astrcode://daemon-reconnected'

function createPromptSubmitFollowUp(get: () => AppState): PromptSubmitFollowUp {
  return {
    refreshSessions: () => get().refreshSessions(),
    rehydrateSameSession: () => get().returnToLatestConversation(),
    switchSession: (sessionId) => get().switchSession(sessionId),
  }
}

const PENDING_ASK_USER_REFRESH_TIMEOUT_MS = 10_000

const pendingAskUserPollScheduler: PendingAskUserPollScheduler = {
  schedule: (callback, delayMs) => window.setTimeout(callback, delayMs),
  cancel: (timer) => window.clearTimeout(timer as number),
}

// ask-user pending、刷新状态和事件版本均为跨会话状态，不随单会话视图重置。
const DEFAULT_SESSION_STATE = {
  activeSessionId: null,
  activeSessionTitle: null,
  blocks: [],
  settledToolCount: 0,
  settledMutationCount: 0,
  transientBlockOwners: {},
  control: null,
  cursor: null,
  timelineOlderCursor: null,
  timelineHasOlder: false,
  timelineLoading: false,
  timelinePageBlockIds: [],
  timelineDetachedFromLatest: false,
  compactSubmitting: false,
  sessionStream: null,
  sessionStreamStatus: 'disconnected',
  sessionStreamError: null,
  workingDir: null,
  agentSessions: [],
  pendingMessages: [],
  composerDeliveryMode: 'queued',
  slashCommands: [],
  keybindings: [],
  transientHint: null,
} as const satisfies Partial<AppState>

function resetSessionView(
  pendingMessages: AppState['pendingMessages']
): Partial<AppState> {
  for (const message of pendingMessages) {
    revokeAttachmentPreviews(message.attachments)
  }
  return { ...DEFAULT_SESSION_STATE }
}

const initialExpectsDesktopHost = shouldExpectTauriHost()
if (!initialExpectsDesktopHost && typeof window !== 'undefined') {
  api.initBaseUrl()
}

export const useAppStore = create<AppState>((set, get) => {
  const teardownActiveSession = (overrides?: Partial<AppState>): number => {
    const switchGeneration = ++sessionSwitchGeneration
    conversationRehydrateGeneration += 1
    commandRefreshGeneration += 1
    const state = get()
    state.sessionStream?.stop()
    set({
      ...resetSessionView(state.pendingMessages),
      ...overrides,
    })
    return switchGeneration
  }

  const attachSessionStream = (
    sessionId: string,
    cursor: string,
    isCurrent: () => boolean
  ): boolean => {
    const sessionStream = startSessionStream(sessionId, cursor, get, set)
    if (!isCurrent()) {
      sessionStream.stop()
      return false
    }
    const previousStream = get().sessionStream
    if (previousStream && previousStream !== sessionStream) {
      previousStream.stop()
    }
    set({ sessionStream })
    return true
  }

  const enqueuePendingMessage = (
    text: string,
    attachments: PromptAttachment[],
    transientHint?: string
  ) => {
    set((current) => ({
      pendingMessages: [
        ...current.pendingMessages,
        {
          id: crypto.randomUUID(),
          text,
          delivery: 'queued',
          attachments,
        },
      ],
      ...(transientHint !== undefined ? { transientHint } : {}),
    }))
  }

  return {
    serverPort: null,
    connectionStatus: initialExpectsDesktopHost ? 'connecting' : 'connected',
    connectionError: null,
    sessions: [],
    unsupportedLogCount: 0,
    corruptLogCount: 0,
    ...DEFAULT_SESSION_STATE,
    modelRefreshKey: 0,
    extensions: [],
    pendingAskUserQuestions: {},
    resolvedAskUserCallIds: {},
    pendingAskUserRefreshInFlight: false,
    askUserEventRevision: 0,
    askUserExtensionAvailable: null,
    projectFolderOrder: [],

    initServer: async () => {
      if (serverInitialized && get().connectionStatus === 'connected') {
        return
      }
      if (initServerPromise) {
        return initServerPromise
      }

      const runInit = async () => {
        let isDesktopHost = false
        if (shouldExpectTauriHost()) {
          set({ connectionStatus: 'connecting', connectionError: null })

          const bridge = await resolveHostBridge()
          isDesktopHost = bridge.isDesktopHost

          if (bridge.isDesktopHost) {
            if (!desktopDaemonEventUnlisten) {
              try {
                const { listen } = await import('@tauri-apps/api/event')
                const unlisten = await listen<{ port: number }>(
                  DAEMON_RECONNECTED_EVENT,
                  (event) => {
                    const port = event.payload?.port
                    if (!Number.isInteger(port) || port <= 0) {
                      return
                    }
                    api.setServerPort(port)
                    serverInitialized = true
                    set({
                      serverPort: port,
                      connectionStatus: 'connected',
                      connectionError: null,
                    })
                    if (!pendingAskUserPoller) {
                      pendingAskUserPoller = new PendingAskUserPoller({
                        readState: get,
                        refresh: () =>
                          void get().refreshPendingAskUserQuestions(),
                        scheduler: pendingAskUserPollScheduler,
                      })
                      pendingAskUserPoller.start()
                    }
                    void get().refreshExtensionData()
                    void get().refreshPendingAskUserQuestions()
                    void get().refreshSessions()
                    const activeSessionId = get().activeSessionId
                    if (activeSessionId) {
                      void get().switchSession(activeSessionId)
                    }
                  }
                )
                desktopDaemonEventUnlisten = unlisten
              } catch (err) {
                console.warn(
                  'Failed to register daemon reconnect listener:',
                  err
                )
              }
            }

            try {
              const { invoke } = await import('@tauri-apps/api/core')
              const result = await withTimeout(
                invoke<{ port: number }>('start_server'),
                15_000,
                '连接或启动 AstrCode 后台服务超时，请检查后台服务日志后重试'
              )
              api.setServerPort(result.port)
              set({ serverPort: result.port })
            } catch (err) {
              set({
                connectionStatus: 'error',
                connectionError: errorMessage(err),
              })
              return
            }
          } else {
            api.initBaseUrl()
          }
        } else {
          api.initBaseUrl()
        }

        webDaemonLease?.stop()
        webDaemonLease = isDesktopHost
          ? null
          : startWebDaemonLease(api.getBaseUrl())

        serverInitialized = true
        set({ connectionStatus: 'connected', connectionError: null })
        pendingAskUserPoller?.stop()
        pendingAskUserPoller = new PendingAskUserPoller({
          readState: get,
          refresh: () => void get().refreshPendingAskUserQuestions(),
          scheduler: pendingAskUserPollScheduler,
        })
        pendingAskUserPoller.start()
        void get().refreshExtensionData()
        const pendingRefresh = get().refreshPendingAskUserQuestions()
        await Promise.all([get().refreshSessions(), pendingRefresh])
      }

      initServerPromise = runInit().finally(() => {
        initServerPromise = null
      })
      return initServerPromise
    },

    refreshSessions: async () => {
      try {
        const response = await api.listSessions()
        set((current) => ({
          sessions: response.sessions,
          unsupportedLogCount: response.unsupportedLogCount ?? 0,
          corruptLogCount: response.corruptLogCount ?? 0,
          projectFolderOrder:
            current.projectFolderOrder.length === 0
              ? computeInitialProjectFolderOrder(response.sessions)
              : syncProjectFolderOrder(
                  current.projectFolderOrder,
                  response.sessions
                ),
        }))
      } catch (err) {
        console.error('Failed to refresh sessions:', err)
        set({
          transientHint:
            err instanceof Error ? err.message : '刷新会话列表失败',
        })
      }
    },

    createSession: async (workingDir: string) => {
      try {
        const response = await api.createSession(workingDir)
        await get().refreshSessions()
        await get().switchSession(response.sessionId)
        return true
      } catch (err) {
        console.error('Failed to create session:', err)
        set({
          transientHint:
            err instanceof Error ? err.message : '创建会话失败，请重试',
        })
        return false
      }
    },

    deleteSession: async (sessionId: string) => {
      try {
        await api.deleteSession(sessionId)
      } catch (err) {
        console.error('Failed to delete session:', err)
        set({
          transientHint:
            err instanceof Error ? err.message : '删除会话失败，请重试',
        })
        return
      }
      const state = get()
      useWorkspaceStore.getState().disposeSessionWorkspace(sessionId)
      if (state.activeSessionId === sessionId) {
        teardownActiveSession()
      }
      await Promise.all([
        get().refreshSessions(),
        get().refreshPendingAskUserQuestions(),
      ])
    },

    forkSession: async (sourceSessionId: string, storageSeq?: number) => {
      try {
        const response = await api.forkSession(sourceSessionId, storageSeq)
        await get().refreshSessions()
        await get().switchSession(response.sessionId)
      } catch (err) {
        console.error('Failed to fork session:', err)
        set({
          transientHint:
            err instanceof Error ? err.message : 'Fork 会话失败，请重试',
        })
      }
    },

    deleteProject: async (workingDir: string) => {
      try {
        await api.deleteProject(workingDir)
      } catch (err) {
        console.error('Failed to delete project:', err)
        set({
          transientHint:
            err instanceof Error ? err.message : '删除项目失败，请重试',
        })
        return
      }
      const state = get()
      const workspaceStore = useWorkspaceStore.getState()
      const deletedSessions = state.sessions.filter(
        (s) => s.workingDir === workingDir
      )
      for (const session of deletedSessions) {
        workspaceStore.disposeSessionWorkspace(session.sessionId)
      }
      const activeSession = state.sessions.find(
        (s) => s.sessionId === state.activeSessionId
      )
      if (
        state.activeSessionId &&
        (activeSession?.workingDir === workingDir ||
          state.workingDir === workingDir)
      ) {
        workspaceStore.disposeSessionWorkspace(state.activeSessionId)
        teardownActiveSession()
      }
      await Promise.all([
        get().refreshSessions(),
        get().refreshPendingAskUserQuestions(),
      ])
    },

    bumpModelRefreshKey: () => {
      set((s) => ({ modelRefreshKey: s.modelRefreshKey + 1 }))
    },

    switchSession: async (sessionId: string) => {
      const switchGeneration = teardownActiveSession({
        activeSessionId: sessionId,
        sessionStreamStatus: 'connecting',
      })

      try {
        const [conversationState, timelinePage] = await Promise.all([
          api.getConversationState(sessionId),
          api.getConversationItems(sessionId),
        ])
        if (
          get().activeSessionId !== sessionId ||
          switchGeneration !== sessionSwitchGeneration
        ) {
          return
        }
        const sessions = get().sessions
        const sessionItem = sessions.find((s) => s.sessionId === sessionId)

        const view = buildConversationView(conversationState, timelinePage)
        set({
          ...view,
          workingDir: sessionItem?.workingDir ?? null,
        })

        if (
          !attachSessionStream(
            sessionId,
            view.cursor,
            () =>
              get().activeSessionId === sessionId &&
              switchGeneration === sessionSwitchGeneration
          )
        ) {
          return
        }
        void get().refreshCommands()
      } catch (err) {
        console.error('Failed to switch session:', err)
        if (
          get().activeSessionId !== sessionId ||
          switchGeneration !== sessionSwitchGeneration
        ) {
          return
        }
        set({
          sessionStreamStatus: 'degraded',
          sessionStreamError: errorMessage(err),
          transientHint:
            err instanceof Error ? err.message : '加载会话失败，请重试',
        })
      }
    },

    refreshConversationSnapshot: async () => {
      const { activeSessionId } = get()
      if (!activeSessionId) return null
      const switchGeneration = sessionSwitchGeneration
      const refreshGeneration = ++conversationRefreshGeneration

      try {
        const [conversationState, timelinePage] = await Promise.all([
          api.getConversationState(activeSessionId),
          api.getConversationItems(activeSessionId),
        ])
        if (
          get().activeSessionId !== activeSessionId ||
          switchGeneration !== sessionSwitchGeneration ||
          refreshGeneration !== conversationRefreshGeneration
        ) {
          return null
        }
        const view = buildConversationView(conversationState, timelinePage)
        set(view)
        return view.cursor
      } catch (err) {
        console.error('Failed to refresh conversation snapshot:', err)
        if (
          get().activeSessionId !== activeSessionId ||
          switchGeneration !== sessionSwitchGeneration ||
          refreshGeneration !== conversationRefreshGeneration
        ) {
          return null
        }
        set({
          transientHint:
            err instanceof Error ? err.message : '刷新会话快照失败',
        })
        return null
      }
    },

    loadOlderConversationItems: async () => {
      const current = get()
      if (
        !current.activeSessionId ||
        !current.timelineHasOlder ||
        !current.timelineOlderCursor ||
        current.timelineLoading
      ) {
        return
      }
      const sessionId = current.activeSessionId
      const before = current.timelineOlderCursor
      const switchGeneration = sessionSwitchGeneration
      set({ timelineLoading: true })

      try {
        const page = await api.getConversationItems(sessionId, before)
        if (
          get().activeSessionId !== sessionId ||
          switchGeneration !== sessionSwitchGeneration
        ) {
          return
        }
        set((state) => {
          const timeline = prependTimelinePage(
            {
              blocks: state.blocks,
              pageBlockIds: state.timelinePageBlockIds,
              detachedFromLatest: state.timelineDetachedFromLatest,
            },
            page.items
          )
          return {
            blocks: timeline.blocks,
            transientBlockOwners: timeline.detachedFromLatest
              ? {}
              : state.transientBlockOwners,
            timelineOlderCursor: page.olderCursor?.value ?? null,
            timelineHasOlder: page.hasOlder,
            timelineLoading: false,
            timelinePageBlockIds: timeline.pageBlockIds,
            timelineDetachedFromLatest: timeline.detachedFromLatest,
          }
        })
      } catch (err) {
        console.error('Failed to load older conversation items:', err)
        if (
          get().activeSessionId !== sessionId ||
          switchGeneration !== sessionSwitchGeneration
        ) {
          return
        }
        set({
          timelineLoading: false,
          transientHint:
            err instanceof Error ? err.message : '加载更早会话历史失败',
        })
      }
    },

    returnToLatestConversation: async () => {
      const current = get()
      const sessionId = current.activeSessionId
      if (!sessionId) return

      const switchGeneration = sessionSwitchGeneration
      const rehydrateGeneration = ++conversationRehydrateGeneration
      const fallbackCursor = current.cursor
      current.sessionStream?.stop()
      set({ sessionStream: null, sessionStreamStatus: 'connecting' })

      const snapshotCursor = await get().refreshConversationSnapshot()
      if (
        get().activeSessionId !== sessionId ||
        switchGeneration !== sessionSwitchGeneration ||
        rehydrateGeneration !== conversationRehydrateGeneration
      ) {
        return
      }
      const resumeCursor = snapshotCursor ?? fallbackCursor
      if (resumeCursor == null) {
        set({ sessionStreamStatus: 'degraded' })
        return
      }

      attachSessionStream(
        sessionId,
        resumeCursor,
        () =>
          get().activeSessionId === sessionId &&
          switchGeneration === sessionSwitchGeneration &&
          rehydrateGeneration === conversationRehydrateGeneration
      )
    },

    refreshPendingAskUserQuestions: async () => {
      const refreshGeneration = ++pendingAskRefreshGeneration
      const abortController = new AbortController()
      const timeout = window.setTimeout(
        () => abortController.abort(),
        PENDING_ASK_USER_REFRESH_TIMEOUT_MS
      )
      set({ pendingAskUserRefreshInFlight: true })
      const pendingAtStart = get().pendingAskUserQuestions
      const revisionAtStart = get().askUserEventRevision

      try {
        const response = await api.listPendingAskUserQuestions(
          abortController.signal
        )
        if (refreshGeneration !== pendingAskRefreshGeneration) {
          return
        }
        set((current) => ({
          ...mergePendingAskUserSnapshot(
            current.pendingAskUserQuestions,
            current.resolvedAskUserCallIds,
            response.questions,
            pendingAtStart,
            current.askUserEventRevision !== revisionAtStart
          ),
          pendingAskUserRefreshInFlight: false,
        }))
      } catch (error) {
        console.debug('Failed to refresh pending ask-user questions:', error)
        if (refreshGeneration === pendingAskRefreshGeneration) {
          set({
            pendingAskUserRefreshInFlight: false,
            resolvedAskUserCallIds: {},
          })
        }
      } finally {
        window.clearTimeout(timeout)
      }
    },

    refreshExtensionData: async (options?: { rethrow?: boolean }) => {
      try {
        const extensions = await api.listExtensions()
        const askUser = extensions.find(
          (extension) => extension.extensionId === 'astrcode-ask-user'
        )
        const askUserExtensionAvailable =
          askUser !== undefined && askUser.enabled && askUser.loaded
        if (!askUserExtensionAvailable) {
          pendingAskRefreshGeneration += 1
          set({
            extensions,
            askUserExtensionAvailable,
            pendingAskUserQuestions: {},
            resolvedAskUserCallIds: {},
            pendingAskUserRefreshInFlight: false,
          })
          return
        }
        set({ extensions, askUserExtensionAvailable })
      } catch (err) {
        console.error('Failed to refresh extensions:', err)
        if (options?.rethrow) {
          throw err
        }
        set({
          transientHint:
            err instanceof Error ? err.message : '刷新扩展数据失败',
        })
      }
    },

    executeExtensionCommand: async (command: string, argumentsText = '') => {
      const { activeSessionId } = get()
      if (!activeSessionId) return false

      try {
        await api.executeExtensionCommand(
          activeSessionId,
          command,
          argumentsText
        )
        // Display 类扩展命令由 SSE ExtensionCommandResult → appendBlock 展示，勿重复写入。
        return true
      } catch (err) {
        console.error('executeExtensionCommand failed:', err)
        set({
          transientHint: err instanceof Error ? err.message : '命令执行失败',
        })
        return false
      }
    },

    refreshCommands: async () => {
      const { activeSessionId } = get()
      if (!activeSessionId) return
      const generation = ++commandRefreshGeneration

      try {
        const response = await api.listCommands(activeSessionId)
        if (
          get().activeSessionId !== activeSessionId ||
          generation !== commandRefreshGeneration
        ) {
          return
        }
        set({
          slashCommands: response.commands,
          keybindings: response.keybindings,
        })
      } catch (err) {
        if (
          get().activeSessionId !== activeSessionId ||
          generation !== commandRefreshGeneration
        ) {
          return
        }
        console.error('Failed to refresh commands:', err)
        set({
          transientHint:
            err instanceof Error ? err.message : '刷新命令列表失败',
        })
      }
    },

    submitPrompt: async (
      text: string,
      attachments: PromptAttachment[] = []
    ): Promise<PromptDelivery | false> => {
      const state = get()
      const { activeSessionId } = state
      if (!activeSessionId) {
        return false
      }

      const compactCommand = isCompactCommand(text, state.slashCommands)
      if (compactCommand) {
        set({ compactSubmitting: true })
      }

      const busy = isExecutionPhase(
        effectiveConversationPhase(state.control, state.compactSubmitting)
      )
      const slashCommand = isRegisteredSlashCommand(text, state.slashCommands)
      const injectable = canInjectMidTurn(
        state.control,
        state.compactSubmitting
      )

      try {
        if (busy && !compactCommand && !slashCommand) {
          if (state.composerDeliveryMode === 'inject') {
            if (!injectable) {
              enqueuePendingMessage(
                text,
                attachments,
                '当前无法 inject，已改为加入队列'
              )
              return 'queued'
            }
            const wire = await Promise.all(attachments.map(attachmentToWire))
            await api.injectMessage(activeSessionId, text, wire)
            return 'injected'
          }

          enqueuePendingMessage(text, attachments)
          return 'queued'
        }

        const wire = await Promise.all(attachments.map(attachmentToWire))
        const response = await api.submitPrompt(activeSessionId, text, wire)
        return await applyPromptSubmitResponse(
          response,
          {
            submittedSessionId: activeSessionId,
            compactCommand,
            slashCommand,
          },
          get,
          set,
          createPromptSubmitFollowUp(get)
        )
      } catch (err) {
        console.error('submitPrompt failed:', err)
        set({
          transientHint:
            err instanceof Error ? err.message : '发送失败，请重试',
        })
        return false
      } finally {
        if (compactCommand && get().activeSessionId === activeSessionId) {
          set({ compactSubmitting: false })
        }
      }
    },

    toggleComposerDeliveryMode: () => {
      set((current) => ({
        composerDeliveryMode:
          current.composerDeliveryMode === 'queued' ? 'inject' : 'queued',
      }))
    },

    injectPendingMessage: async (id: string) => {
      if (injectingPendingIds.has(id)) return
      const state = get()
      const sessionId = state.activeSessionId
      const message = state.pendingMessages.find((item) => item.id === id)
      if (!message || !sessionId) return

      if (!canInjectMidTurn(state.control, state.compactSubmitting)) {
        set({
          transientHint: '当前 turn 已结束，无法 inject；消息会保留在 queue 中',
        })
        return
      }

      injectingPendingIds.add(id)
      try {
        const wire = await Promise.all(
          message.attachments.map(attachmentToWire)
        )
        if (
          get().activeSessionId !== sessionId ||
          !get().pendingMessages.some((item) => item.id === id)
        ) {
          return
        }
        await api.injectMessage(sessionId, message.text, wire)
        revokeAttachmentPreviews(message.attachments)
        if (get().activeSessionId === sessionId) {
          set((current) => ({
            pendingMessages: current.pendingMessages.filter(
              (item) => item.id !== id
            ),
          }))
        }
      } catch (err) {
        console.error('injectMessage failed:', err)
        if (get().activeSessionId === sessionId) {
          set({
            transientHint:
              err instanceof Error ? err.message : 'Inject 失败，请重试',
          })
        }
      } finally {
        injectingPendingIds.delete(id)
      }
    },

    removePendingMessage: (id: string) => {
      set((current) => {
        const target = current.pendingMessages.find((item) => item.id === id)
        if (target) revokeAttachmentPreviews(target.attachments)
        return {
          pendingMessages: current.pendingMessages.filter(
            (item) => item.id !== id
          ),
        }
      })
    },

    resendPendingMessage: async (id: string) => {
      const state = get()
      const message = state.pendingMessages.find((item) => item.id === id)
      const sessionId = state.activeSessionId
      if (!message || !sessionId) return
      const compactCommand = isCompactCommand(message.text, state.slashCommands)
      const slashCommand = isRegisteredSlashCommand(
        message.text,
        state.slashCommands
      )
      set((current) => ({
        pendingMessages: current.pendingMessages.filter(
          (item) => item.id !== id
        ),
        ...(compactCommand ? { compactSubmitting: true } : {}),
      }))
      try {
        const wire = await Promise.all(
          message.attachments.map(attachmentToWire)
        )
        const response = await api.submitPrompt(sessionId, message.text, wire)
        revokeAttachmentPreviews(message.attachments)
        await applyPromptSubmitResponse(
          response,
          {
            submittedSessionId: sessionId,
            compactCommand,
            slashCommand,
          },
          get,
          set,
          createPromptSubmitFollowUp(get)
        )
      } catch (err) {
        console.error('resendPendingMessage failed:', err)
        if (get().activeSessionId === sessionId) {
          set((current) => ({
            pendingMessages: [...current.pendingMessages, message],
            transientHint:
              err instanceof Error ? err.message : '重发失败，请重试',
          }))
        } else {
          revokeAttachmentPreviews(message.attachments)
        }
      } finally {
        if (compactCommand && get().activeSessionId === sessionId) {
          set({ compactSubmitting: false })
        }
      }
    },

    restorePendingMessage: (id: string) => {
      const state = get()
      const message = state.pendingMessages.find((item) => item.id === id)
      if (!message) return null
      // 预览 URL 随消息一起转回 composer，不在此处 revoke。
      set((current) => ({
        pendingMessages: current.pendingMessages.filter(
          (item) => item.id !== id
        ),
      }))
      return message
    },

    flushPendingQueued: async () => {
      if (!pendingQueueFlusher) {
        pendingQueueFlusher = new PendingQueueFlusher({
          get,
          set,
          attachmentToWire,
          submitPrompt: api.submitPrompt,
          revokeAttachmentPreviews,
          followUp: createPromptSubmitFollowUp(get),
        })
      }
      await pendingQueueFlusher.flush()
    },

    abortCurrentTurn: async () => {
      const { activeSessionId } = get()
      if (!activeSessionId) return
      await api.abortSession(activeSessionId)
    },

    applyDelta: (delta: ConversationDelta) => {
      applyDeltaToState(delta, get, set)
    },

    clearTransientHint: () => {
      set({ transientHint: null })
    },
  }
})
