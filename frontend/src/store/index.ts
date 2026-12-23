import { create } from 'zustand'
import * as api from '../services/api'
import {
  startWebDaemonLease,
  type ActiveDaemonLease,
} from '../services/daemonLease'
import { resolveHostBridge, shouldExpectTauriHost } from '../lib/hostBridge'
import { errorMessage } from '../lib/utils'
import { isSameWorkspaceDir } from '../lib/workspacePaths'
import type {
  ConversationDelta,
  GlobalRuntimeEvent,
  PromptAttachment,
} from '../services/types'
import { applyDeltaToState } from './delta/applyDelta'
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
import { startGlobalEventsStream, startSessionStream } from './stream'
import { useWorkspaceStore } from './workspace'
import { useNavigationStore } from './navigation'
import {
  canInjectMidTurn,
  effectiveConversationPhase,
  isExecutionPhase,
} from './phaseHelpers'
import {
  compareSessionsByLastUsed,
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
let sessionsRefreshGeneration = 0
let conversationRefreshGeneration = 0
let conversationRehydrateGeneration = 0
let pendingQueueFlusher: PendingQueueFlusher | null = null
let webDaemonLease: ActiveDaemonLease | null = null
let globalEventsStream: { stop: () => void } | null = null
let desktopDaemonEventUnlisten: (() => void) | null = null
let initServerPromise: Promise<void> | null = null
let serverInitialized = false
const injectingPendingIds = new Set<string>()
const locallyDeletingSessionIds = new Set<string>()
const LOCAL_DELETE_ECHO_GRACE_MS = 2000
const GLOBAL_SYNC_DEBOUNCE_MS = 120

interface DebouncedTask {
  schedule: () => void
  cancel: () => void
}

function createDebouncedTask(delayMs: number, run: () => void): DebouncedTask {
  let timer: number | null = null
  return {
    schedule: () => {
      if (typeof window === 'undefined') {
        run()
        return
      }
      if (timer !== null) return
      timer = window.setTimeout(() => {
        timer = null
        run()
      }, delayMs)
    },
    cancel: () => {
      if (timer !== null && typeof window !== 'undefined') {
        window.clearTimeout(timer)
      }
      timer = null
    },
  }
}

function markLocallyDeletingSessions(sessionIds: readonly string[]): void {
  for (const id of sessionIds) {
    locallyDeletingSessionIds.add(id)
  }
}

function unmarkLocallyDeletingSessionsLater(
  sessionIds: readonly string[]
): void {
  const clear = () => {
    for (const id of sessionIds) {
      locallyDeletingSessionIds.delete(id)
    }
  }
  if (typeof window === 'undefined') {
    clear()
    return
  }
  window.setTimeout(clear, LOCAL_DELETE_ECHO_GRACE_MS)
}

const DAEMON_RECONNECTED_EVENT = 'astrcode://daemon-reconnected'

function createPromptSubmitFollowUp(get: () => AppState): PromptSubmitFollowUp {
  return {
    refreshSessions: () => get().refreshSessions(),
    rehydrateSameSession: () => get().returnToLatestConversation(),
    switchSession: (sessionId) => get().switchSession(sessionId),
  }
}

const DEFAULT_SESSION_STATE = {
  activeSessionId: null,
  draftSession: null,
  composerKey: null,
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

  const restartGlobalEventsStream = () => {
    globalEventsStream?.stop()
    globalEventsStream = startGlobalEventsStream(get)
  }

  const sessionsRefreshTask = createDebouncedTask(
    GLOBAL_SYNC_DEBOUNCE_MS,
    () => {
      void get().refreshSessions()
    }
  )
  const configRefreshTask = createDebouncedTask(GLOBAL_SYNC_DEBOUNCE_MS, () => {
    void get().refreshWorkspaceConfig()
    get().bumpModelRefreshKey()
    set((s) => ({ configRefreshKey: s.configRefreshKey + 1 }))
  })
  const extensionsRefreshTask = createDebouncedTask(
    GLOBAL_SYNC_DEBOUNCE_MS,
    () => {
      void get().refreshExtensionData()
      void get().refreshCommands()
    }
  )

  const disposeDeletedSessionsLocally = (
    sessionIds: readonly string[],
    options?: { invalidateInFlightRefresh?: boolean }
  ): void => {
    if (sessionIds.length === 0) return
    if (options?.invalidateInFlightRefresh !== false) {
      sessionsRefreshGeneration += 1
    }
    const idSet = new Set(sessionIds)
    const workspaceStore = useWorkspaceStore.getState()
    const navigationStore = useNavigationStore.getState()
    for (const id of idSet) {
      workspaceStore.disposeSessionWorkspace(id)
      navigationStore.pruneDeletedSession(id)
    }
    set((current) => {
      const nextSessions = current.sessions.filter(
        (s) => !idSet.has(s.sessionId)
      )
      if (nextSessions.length === current.sessions.length) {
        return current
      }
      return {
        sessions: nextSessions,
        projectFolderOrder: syncProjectFolderOrder(
          current.projectFolderOrder,
          nextSessions
        ),
      }
    })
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
    workspaceConfig: null,
    modelRefreshKey: 0,
    configRefreshKey: 0,
    extensions: [],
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
                    void get().refreshExtensionData()
                    void get().refreshWorkspaceConfig()
                    void get().refreshSessions()
                    void get().refreshCommands()
                    get().bumpModelRefreshKey()
                    set((s) => ({ configRefreshKey: s.configRefreshKey + 1 }))
                    restartGlobalEventsStream()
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
        restartGlobalEventsStream()
        void get().refreshExtensionData()
        await Promise.all([
          get().refreshWorkspaceConfig(),
          get().refreshSessions(),
        ])
      }

      initServerPromise = runInit().finally(() => {
        initServerPromise = null
      })
      return initServerPromise
    },

    refreshSessions: async () => {
      sessionsRefreshTask.cancel()
      const requestGeneration = ++sessionsRefreshGeneration
      try {
        const response = await api.listSessions()
        if (requestGeneration !== sessionsRefreshGeneration) {
          return
        }
        const sortedSessions = [...response.sessions].sort(
          compareSessionsByLastUsed
        )
        let externallyDeletedActiveSessionId: string | null = null
        set((current) => {
          const activeId = current.activeSessionId
          const hadActiveRootBefore = Boolean(
            activeId && current.sessions.some((s) => s.sessionId === activeId)
          )
          const activeItem = activeId
            ? sortedSessions.find((s) => s.sessionId === activeId)
            : undefined
          if (
            activeId &&
            hadActiveRootBefore &&
            !response.hasMore &&
            !activeItem
          ) {
            externallyDeletedActiveSessionId = activeId
          }
          return {
            sessions: sortedSessions,
            unsupportedLogCount: response.unsupportedLogCount ?? 0,
            corruptLogCount: response.corruptLogCount ?? 0,
            ...(activeItem ? { workingDir: activeItem.workingDir } : {}),
            projectFolderOrder:
              current.projectFolderOrder.length === 0
                ? computeInitialProjectFolderOrder(sortedSessions)
                : syncProjectFolderOrder(
                    current.projectFolderOrder,
                    sortedSessions
                  ),
          }
        })
        if (externallyDeletedActiveSessionId) {
          get().handleSessionDeleted(externallyDeletedActiveSessionId, {
            notifyUser: true,
          })
        }
      } catch (err) {
        if (requestGeneration !== sessionsRefreshGeneration) {
          return
        }
        console.error('Failed to refresh sessions:', err)
        set({
          transientHint:
            err instanceof Error ? err.message : '刷新会话列表失败',
        })
      }
    },

    refreshWorkspaceConfig: async () => {
      configRefreshTask.cancel()
      try {
        const config = await api.getConfig()
        set({ workspaceConfig: config.workspace })
      } catch (err) {
        console.error('Failed to refresh workspace config:', err)
      }
    },

    setWorkspaceConfig: (workspaceConfig) => {
      set({ workspaceConfig })
    },

    startNewSession: async (workingDir, options) => {
      let normalizedDir = workingDir?.trim() ? workingDir.trim() : null
      if (normalizedDir && options?.validateDirectory) {
        try {
          const listing = await api.listDirectories(normalizedDir, false)
          normalizedDir = listing.currentPath
        } catch (err) {
          console.error('Failed to validate project directory:', err)
          set({
            transientHint:
              err instanceof Error
                ? err.message
                : '无法打开项目目录，请检查路径后重试',
          })
          return false
        }
      }
      const defaultDir =
        get().workspaceConfig?.effectiveDefaultWorkspaceDir ?? null
      const isProjectless =
        !normalizedDir || isSameWorkspaceDir(normalizedDir, defaultDir)
      const draftId = crypto.randomUUID()
      teardownActiveSession({
        draftSession: {
          draftId,
          workingDir: isProjectless ? null : normalizedDir,
          modelOverride: null,
        },
        composerKey: draftId,
        workingDir: isProjectless ? defaultDir : normalizedDir,
      })
      void get().refreshCommands()
      return true
    },

    setDraftModelOverride: (selection) => {
      set((current) =>
        current.draftSession
          ? {
              draftSession: {
                ...current.draftSession,
                modelOverride: selection,
              },
            }
          : {}
      )
    },

    deleteSession: async (sessionId: string) => {
      markLocallyDeletingSessions([sessionId])
      try {
        await api.deleteSession(sessionId)
      } catch (err) {
        if (!api.isSessionNotFoundError(err)) {
          locallyDeletingSessionIds.delete(sessionId)
          console.error('Failed to delete session:', err)
          set({
            transientHint:
              err instanceof Error ? err.message : '删除会话失败，请重试',
          })
          return
        }
      }
      disposeDeletedSessionsLocally([sessionId])
      if (get().activeSessionId === sessionId) {
        teardownActiveSession()
      }
      unmarkLocallyDeletingSessionsLater([sessionId])
      await get().refreshSessions()
    },

    handleSessionDeleted: (
      sessionId: string,
      options?: { notifyUser?: boolean }
    ) => {
      const isLocalDelete = locallyDeletingSessionIds.has(sessionId)
      disposeDeletedSessionsLocally([sessionId], {
        invalidateInFlightRefresh: !isLocalDelete,
      })

      if (get().activeSessionId === sessionId) {
        const shouldNotify = Boolean(options?.notifyUser && !isLocalDelete)
        teardownActiveSession(
          shouldNotify ? { transientHint: '当前会话已在其他端删除' } : undefined
        )
      }

      if (!isLocalDelete) {
        sessionsRefreshTask.schedule()
      }
    },

    handleGlobalRuntimeEvent: (event: GlobalRuntimeEvent) => {
      switch (event.kind) {
        case 'sessionCreated':
          sessionsRefreshTask.schedule()
          break
        case 'sessionDeleted':
          get().handleSessionDeleted(event.sessionId, { notifyUser: true })
          break
        case 'sessionUpdated':
          sessionsRefreshTask.schedule()
          if (event.modelChanged && get().activeSessionId === event.sessionId) {
            get().bumpModelRefreshKey()
          }
          break
        case 'configChanged':
          configRefreshTask.schedule()
          break
        case 'extensionRegistryChanged':
          extensionsRefreshTask.schedule()
          break
        case 'resyncRequired':
          get().reconcileRemoteState()
          break
      }
    },

    reconcileRemoteState: () => {
      sessionsRefreshTask.schedule()
      configRefreshTask.schedule()
      extensionsRefreshTask.schedule()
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
      const initialState = get()
      const preDeleteIds = initialState.sessions
        .filter((s) => s.workingDir === workingDir)
        .map((s) => s.sessionId)
      if (
        initialState.activeSessionId &&
        initialState.workingDir === workingDir &&
        !preDeleteIds.includes(initialState.activeSessionId)
      ) {
        preDeleteIds.push(initialState.activeSessionId)
      }
      markLocallyDeletingSessions(preDeleteIds)
      try {
        await api.deleteProject(workingDir)
      } catch (err) {
        for (const id of preDeleteIds) {
          locallyDeletingSessionIds.delete(id)
        }
        console.error('Failed to delete project:', err)
        set({
          transientHint:
            err instanceof Error ? err.message : '删除项目失败，请重试',
        })
        return
      }
      const state = get()
      const deletedIds = state.sessions
        .filter((s) => s.workingDir === workingDir)
        .map((s) => s.sessionId)
      const activeSession = state.sessions.find(
        (s) => s.sessionId === state.activeSessionId
      )
      const shouldTeardownActive = Boolean(
        state.activeSessionId &&
        (activeSession?.workingDir === workingDir ||
          state.workingDir === workingDir)
      )
      if (
        shouldTeardownActive &&
        state.activeSessionId &&
        !deletedIds.includes(state.activeSessionId)
      ) {
        deletedIds.push(state.activeSessionId)
      }
      disposeDeletedSessionsLocally(deletedIds)
      if (
        shouldTeardownActive ||
        (!state.activeSessionId &&
          state.draftSession?.workingDir &&
          isSameWorkspaceDir(state.draftSession.workingDir, workingDir))
      ) {
        teardownActiveSession()
      }
      unmarkLocallyDeletingSessionsLater(preDeleteIds)
      await get().refreshSessions()
    },

    bumpModelRefreshKey: () => {
      set((s) => ({ modelRefreshKey: s.modelRefreshKey + 1 }))
    },

    switchSession: async (sessionId: string) => {
      const switchGeneration = teardownActiveSession({
        activeSessionId: sessionId,
        composerKey: sessionId,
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
        if (api.isSessionNotFoundError(err)) {
          get().handleSessionDeleted(sessionId, { notifyUser: true })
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
        if (api.isSessionNotFoundError(err)) {
          get().handleSessionDeleted(activeSessionId, { notifyUser: true })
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

    refreshExtensionData: async (options?: { rethrow?: boolean }) => {
      extensionsRefreshTask.cancel()
      try {
        const extensions = await api.listExtensions()
        set({ extensions })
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
      const { activeSessionId, draftSession } = get()
      if (!activeSessionId && !draftSession) return
      const generation = ++commandRefreshGeneration

      try {
        if (activeSessionId) {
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
          return
        }

        const targetDraftId = draftSession!.draftId
        const response = await api.listCommandsForWorkingDir(
          draftSession!.workingDir
        )
        if (
          get().activeSessionId !== null ||
          get().draftSession?.draftId !== targetDraftId ||
          generation !== commandRefreshGeneration
        ) {
          return
        }
        set({
          slashCommands: response.commands,
          keybindings: response.keybindings,
        })
      } catch (err) {
        const stillSameTarget = activeSessionId
          ? get().activeSessionId === activeSessionId
          : get().activeSessionId === null &&
            get().draftSession?.draftId === draftSession?.draftId
        if (!stillSameTarget || generation !== commandRefreshGeneration) {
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
        const draft = state.draftSession
        if (!draft) {
          return false
        }
        const expectedSwitchGen = sessionSwitchGeneration
        let createdSessionId: string | null = null
        let promotedDraft = false
        try {
          const wire = await Promise.all(attachments.map(attachmentToWire))
          const created = await api.createSession(draft.workingDir)
          createdSessionId = created.sessionId

          if (draft.modelOverride) {
            await api.configureSessionModel(createdSessionId, {
              profileName: draft.modelOverride.profileName,
              modelId: draft.modelOverride.modelId,
            })
          }

          const [conversationState, timelinePage, commandsResponse] =
            await Promise.all([
              api.getConversationState(createdSessionId),
              api.getConversationItems(createdSessionId),
              api.listCommands(createdSessionId).catch(() => null),
            ])

          const slashCommands =
            commandsResponse?.commands ?? get().slashCommands
          const keybindings = commandsResponse?.keybindings ?? get().keybindings
          const compactCommand = isCompactCommand(text, slashCommands)
          const slashCommand = isRegisteredSlashCommand(text, slashCommands)

          const stillOnDraft =
            sessionSwitchGeneration === expectedSwitchGen &&
            get().activeSessionId === null &&
            get().draftSession?.draftId === draft.draftId

          if (stillOnDraft) {
            const view = buildConversationView(conversationState, timelinePage)
            const defaultDir =
              get().workspaceConfig?.effectiveDefaultWorkspaceDir ?? null
            promotedDraft = true
            set({
              ...view,
              activeSessionId: createdSessionId,
              draftSession: null,
              composerKey: draft.draftId,
              workingDir: draft.workingDir ?? defaultDir,
              slashCommands,
              keybindings,
              ...(compactCommand ? { compactSubmitting: true } : {}),
            })
            const targetId = createdSessionId
            attachSessionStream(
              targetId,
              view.cursor,
              () =>
                get().activeSessionId === targetId &&
                sessionSwitchGeneration === expectedSwitchGen
            )
          }

          try {
            const response = await api.submitPrompt(
              createdSessionId,
              text,
              wire
            )
            const delivery = await applyPromptSubmitResponse(
              response,
              {
                submittedSessionId: createdSessionId,
                compactCommand,
                slashCommand,
              },
              get,
              set,
              createPromptSubmitFollowUp(get)
            )
            void get().refreshSessions()
            return delivery
          } finally {
            if (compactCommand && get().activeSessionId === createdSessionId) {
              set({ compactSubmitting: false })
            }
          }
        } catch (err) {
          console.error('lazy session creation / submitPrompt failed:', err)
          const hint =
            err instanceof Error ? err.message : '创建会话或发送失败，请重试'
          if (createdSessionId) {
            void api.deleteSession(createdSessionId).catch(() => {})
          }
          if (
            promotedDraft &&
            createdSessionId &&
            get().activeSessionId === createdSessionId
          ) {
            const defaultDir =
              get().workspaceConfig?.effectiveDefaultWorkspaceDir ?? null
            teardownActiveSession({
              draftSession: draft,
              composerKey: draft.draftId,
              workingDir: draft.workingDir ?? defaultDir,
              transientHint: hint,
            })
          } else {
            set({ transientHint: hint })
          }
          return false
        }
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
