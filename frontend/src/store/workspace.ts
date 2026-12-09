import { create } from 'zustand'
import * as api from '../services/api'
import type {
  WorkspaceChangesResponseDto,
  WorkspaceFileDiffResponseDto,
} from '../services/generated'
import { basenameOf } from '../lib/workspacePaths'
import type { DockTab } from '../components/WorkspaceDock/dockRegistry'
import { useNavigationStore } from './navigation'

export interface WorkspaceRevealRange {
  lineStart: number
  lineEnd?: number
  nonce: number
}

export interface WorkspaceFileDoc {
  path: string
  content: string
  savedContent: string
  etag: string
  bytes: number
  totalLines: number
  isBinary: boolean
  truncated: boolean
  loading: boolean
  saving: boolean
  error: string | null
  externalModified: boolean
  conflictEtag: string | null
  revealRange?: WorkspaceRevealRange
}

export interface WorkspaceDiffDoc {
  path: string
  diff: WorkspaceFileDiffResponseDto | null
  loading: boolean
  error: string | null
}

export interface SessionWorkspaceState {
  tabs: DockTab[]
  activeTabId: string | null
  filesByPath: Record<string, WorkspaceFileDoc>
  changes: WorkspaceChangesResponseDto | null
  changesLoading: boolean
  changesError: string | null
  diffsByPath: Record<string, WorkspaceDiffDoc>
  selectedDiffPath: string | null
}

const EMPTY_SESSION_WORKSPACE: SessionWorkspaceState = {
  tabs: [],
  activeTabId: null,
  filesByPath: {},
  changes: null,
  changesLoading: false,
  changesError: null,
  diffsByPath: {},
  selectedDiffPath: null,
}

let revealNonceCounter = 0
const changesRefreshTimers = new Map<string, number>()
const changesRequestAbort = new Map<string, AbortController>()
const changesRequestSeq = new Map<string, number>()
const diffRequestAbort = new Map<string, AbortController>()
const diffRequestSeq = new Map<string, number>()

function diffRequestKey(sessionId: string, path: string): string {
  return `${sessionId}\0${path}`
}

function isAbortError(error: unknown): boolean {
  return error instanceof DOMException && error.name === 'AbortError'
}

const EMPTY_TABS: readonly DockTab[] = EMPTY_SESSION_WORKSPACE.tabs
const EMPTY_DIFFS: Readonly<Record<string, WorkspaceDiffDoc>> =
  EMPTY_SESSION_WORKSPACE.diffsByPath

function fileTabId(path: string): string {
  return `file:${path}`
}

const DIFF_TAB_ID = 'diff:review'

function extensionTabId(extensionId: string, viewId: string): string {
  return `ext:${extensionId}:${viewId}`
}

function getSessionState(
  bySession: Record<string, SessionWorkspaceState>,
  sessionId: string
): SessionWorkspaceState {
  return bySession[sessionId] ?? EMPTY_SESSION_WORKSPACE
}

function updateSessionState(
  bySession: Record<string, SessionWorkspaceState>,
  sessionId: string,
  updater: (current: SessionWorkspaceState) => SessionWorkspaceState
): Record<string, SessionWorkspaceState> {
  const current = getSessionState(bySession, sessionId)
  return {
    ...bySession,
    [sessionId]: updater(current),
  }
}

export interface WorkspaceStoreState {
  bySession: Record<string, SessionWorkspaceState>

  openFile: (
    sessionId: string,
    path: string,
    range?: { lineStart?: number; lineEnd?: number }
  ) => Promise<void>
  reloadFile: (sessionId: string, path: string) => Promise<void>
  updateDraft: (sessionId: string, path: string, content: string) => void
  saveFile: (
    sessionId: string,
    path: string,
    force?: boolean
  ) => Promise<boolean>
  openDiff: (sessionId: string, path?: string) => Promise<void>
  selectDiffFile: (
    sessionId: string,
    path: string,
    force?: boolean
  ) => Promise<void>
  loadFileDiff: (
    sessionId: string,
    path: string,
    force?: boolean
  ) => Promise<void>
  openExtensionDockTab: (
    sessionId: string,
    extensionId: string,
    viewId: string,
    title: string,
    icon?: string | null
  ) => void
  selectTab: (sessionId: string, tabId: string) => void
  openLauncher: (sessionId: string) => void
  closeTab: (sessionId: string, tabId: string) => void
  refreshChanges: (sessionId: string) => Promise<void>
  scheduleWorkspaceRefresh: (sessionId: string) => void
  disposeSessionWorkspace: (sessionId: string) => void
}

export function selectSessionWorkspace(
  state: WorkspaceStoreState,
  sessionId: string | null
): SessionWorkspaceState {
  if (!sessionId) return EMPTY_SESSION_WORKSPACE
  return state.bySession[sessionId] ?? EMPTY_SESSION_WORKSPACE
}

export function selectSessionTabs(
  state: WorkspaceStoreState,
  sessionId: string | null
): readonly DockTab[] {
  if (!sessionId) return EMPTY_TABS
  return state.bySession[sessionId]?.tabs ?? EMPTY_TABS
}

export function selectSessionActiveTabId(
  state: WorkspaceStoreState,
  sessionId: string | null
): string | null {
  if (!sessionId) return null
  return state.bySession[sessionId]?.activeTabId ?? null
}

export function selectSessionChanges(
  state: WorkspaceStoreState,
  sessionId: string | null
): WorkspaceChangesResponseDto | null {
  if (!sessionId) return null
  return state.bySession[sessionId]?.changes ?? null
}

export function selectSessionChangesLoading(
  state: WorkspaceStoreState,
  sessionId: string | null
): boolean {
  if (!sessionId) return false
  return state.bySession[sessionId]?.changesLoading ?? false
}

export function selectSessionChangesError(
  state: WorkspaceStoreState,
  sessionId: string | null
): string | null {
  if (!sessionId) return null
  return state.bySession[sessionId]?.changesError ?? null
}

export function selectSessionSelectedDiffPath(
  state: WorkspaceStoreState,
  sessionId: string | null
): string | null {
  if (!sessionId) return null
  return state.bySession[sessionId]?.selectedDiffPath ?? null
}

export function selectSessionDiffsByPath(
  state: WorkspaceStoreState,
  sessionId: string | null
): Readonly<Record<string, WorkspaceDiffDoc>> {
  if (!sessionId) return EMPTY_DIFFS
  return state.bySession[sessionId]?.diffsByPath ?? EMPTY_DIFFS
}

export function selectSessionFileDoc(
  state: WorkspaceStoreState,
  sessionId: string | null,
  path: string
): WorkspaceFileDoc | undefined {
  if (!sessionId) return undefined
  return state.bySession[sessionId]?.filesByPath[path]
}

export function selectSessionFileDirty(
  state: WorkspaceStoreState,
  sessionId: string | null,
  path: string
): boolean {
  if (!sessionId) return false
  const tab = state.bySession[sessionId]?.tabs.find(
    (item) => item.kind === 'file' && item.path === path
  )
  return tab?.kind === 'file' ? Boolean(tab.dirty) : false
}

export const useWorkspaceStore = create<WorkspaceStoreState>((set, get) => ({
  bySession: {},

  async openFile(sessionId, path, range) {
    const tabId = fileTabId(path)
    const revealRange =
      range?.lineStart != null
        ? {
            lineStart: range.lineStart,
            lineEnd: range.lineEnd,
            nonce: ++revealNonceCounter,
          }
        : undefined

    useNavigationStore.getState().setDockOpen(true)

    const existingDoc = getSessionState(get().bySession, sessionId).filesByPath[
      path
    ]
    const shouldFetch =
      !existingDoc || (!existingDoc.loading && Boolean(existingDoc.error))

    set((state) => ({
      bySession: updateSessionState(state.bySession, sessionId, (session) => {
        const hasTab = session.tabs.some((tab) => tab.id === tabId)
        const nextTabs: DockTab[] = hasTab
          ? session.tabs.map((tab) =>
              tab.id === tabId && tab.kind === 'file'
                ? {
                    ...tab,
                    lineStart: range?.lineStart ?? tab.lineStart,
                    lineEnd: range?.lineEnd ?? tab.lineEnd,
                  }
                : tab
            )
          : [
              ...session.tabs,
              {
                kind: 'file',
                id: tabId,
                path,
                title: basenameOf(path),
                lineStart: range?.lineStart,
                lineEnd: range?.lineEnd,
                dirty: false,
              },
            ]
        const prevDoc = session.filesByPath[path]
        const nextDoc: WorkspaceFileDoc = prevDoc
          ? {
              ...prevDoc,
              loading: shouldFetch ? true : prevDoc.loading,
              error: shouldFetch ? null : prevDoc.error,
              revealRange: revealRange ?? prevDoc.revealRange,
            }
          : {
              path,
              content: '',
              savedContent: '',
              etag: '',
              bytes: 0,
              totalLines: 0,
              isBinary: false,
              truncated: false,
              loading: true,
              saving: false,
              error: null,
              externalModified: false,
              conflictEtag: null,
              revealRange,
            }
        return {
          ...session,
          tabs: nextTabs,
          activeTabId: tabId,
          filesByPath: {
            ...session.filesByPath,
            [path]: nextDoc,
          },
        }
      }),
    }))

    if (shouldFetch) {
      await get().reloadFile(sessionId, path)
    }
  },

  async reloadFile(sessionId, path) {
    const tabId = fileTabId(path)
    set((state) => ({
      bySession: updateSessionState(state.bySession, sessionId, (session) => {
        const existing = session.filesByPath[path]
        return {
          ...session,
          filesByPath: {
            ...session.filesByPath,
            [path]: existing
              ? { ...existing, loading: true, error: null }
              : {
                  path,
                  content: '',
                  savedContent: '',
                  etag: '',
                  bytes: 0,
                  totalLines: 0,
                  isBinary: false,
                  truncated: false,
                  loading: true,
                  saving: false,
                  error: null,
                  externalModified: false,
                  conflictEtag: null,
                },
          },
        }
      }),
    }))

    try {
      const response = await api.readWorkspaceFile(sessionId, path)
      set((state) => ({
        bySession: updateSessionState(state.bySession, sessionId, (session) => {
          const existing = session.filesByPath[path]
          return {
            ...session,
            tabs: session.tabs.map((tab) =>
              tab.id === tabId && tab.kind === 'file'
                ? { ...tab, dirty: false }
                : tab
            ),
            filesByPath: {
              ...session.filesByPath,
              [path]: {
                path: response.path,
                content: response.content,
                savedContent: response.content,
                etag: response.etag,
                bytes: response.bytes,
                totalLines: response.totalLines,
                isBinary: response.isBinary,
                truncated: response.truncated,
                loading: false,
                saving: false,
                error: null,
                externalModified: false,
                conflictEtag: null,
                revealRange: existing?.revealRange,
              },
            },
          }
        }),
      }))
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error)
      set((state) => ({
        bySession: updateSessionState(state.bySession, sessionId, (session) => {
          const existing = session.filesByPath[path]
          if (!existing) return session
          return {
            ...session,
            filesByPath: {
              ...session.filesByPath,
              [path]: {
                ...existing,
                loading: false,
                error: message,
              },
            },
          }
        }),
      }))
    }
  },

  updateDraft(sessionId, path, content) {
    const tabId = fileTabId(path)
    set((state) => ({
      bySession: updateSessionState(state.bySession, sessionId, (session) => {
        const existing = session.filesByPath[path]
        if (!existing || existing.content === content) return session
        const dirty = content !== existing.savedContent
        const tabDirtyChanged = session.tabs.some(
          (tab) =>
            tab.id === tabId &&
            tab.kind === 'file' &&
            Boolean(tab.dirty) !== dirty
        )
        return {
          ...session,
          tabs: tabDirtyChanged
            ? session.tabs.map((tab) =>
                tab.id === tabId && tab.kind === 'file'
                  ? { ...tab, dirty }
                  : tab
              )
            : session.tabs,
          filesByPath: {
            ...session.filesByPath,
            [path]: {
              ...existing,
              content,
            },
          },
        }
      }),
    }))
  },

  async saveFile(sessionId, path, force = false) {
    const current = getSessionState(get().bySession, sessionId).filesByPath[
      path
    ]
    if (!current || current.saving || current.isBinary || current.truncated) {
      return false
    }
    const tabId = fileTabId(path)
    set((state) => ({
      bySession: updateSessionState(state.bySession, sessionId, (session) => {
        const doc = session.filesByPath[path]
        if (!doc) return session
        return {
          ...session,
          filesByPath: {
            ...session.filesByPath,
            [path]: { ...doc, saving: true, error: null },
          },
        }
      }),
    }))

    try {
      const saved = await api.writeWorkspaceFile(sessionId, {
        path,
        content: current.content,
        expectedEtag: force ? undefined : current.etag || undefined,
      })
      set((state) => ({
        bySession: updateSessionState(state.bySession, sessionId, (session) => {
          const doc = session.filesByPath[path]
          if (!doc) return session
          const stillDirty = doc.content !== current.content
          return {
            ...session,
            tabs: session.tabs.map((tab) =>
              tab.id === tabId && tab.kind === 'file'
                ? { ...tab, dirty: stillDirty }
                : tab
            ),
            filesByPath: {
              ...session.filesByPath,
              [path]: {
                ...doc,
                savedContent: current.content,
                etag: saved.etag,
                bytes: saved.bytes,
                totalLines: saved.totalLines,
                saving: false,
                error: null,
                externalModified: false,
                conflictEtag: null,
              },
            },
          }
        }),
      }))
      void get().refreshChanges(sessionId)
      return true
    } catch (error) {
      if (error instanceof api.WorkspaceConflictError) {
        set((state) => ({
          bySession: updateSessionState(
            state.bySession,
            sessionId,
            (session) => {
              const doc = session.filesByPath[path]
              if (!doc) return session
              return {
                ...session,
                filesByPath: {
                  ...session.filesByPath,
                  [path]: {
                    ...doc,
                    saving: false,
                    externalModified: true,
                    conflictEtag: error.currentEtag ?? null,
                    error: null,
                  },
                },
              }
            }
          ),
        }))
        return false
      }
      const message = error instanceof Error ? error.message : String(error)
      set((state) => ({
        bySession: updateSessionState(state.bySession, sessionId, (session) => {
          const doc = session.filesByPath[path]
          if (!doc) return session
          return {
            ...session,
            filesByPath: {
              ...session.filesByPath,
              [path]: {
                ...doc,
                saving: false,
                error: message,
              },
            },
          }
        }),
      }))
      return false
    }
  },

  async openDiff(sessionId, path) {
    useNavigationStore.getState().setDockOpen(true)
    set((state) => ({
      bySession: updateSessionState(state.bySession, sessionId, (session) => {
        const hasDiffTab = session.tabs.some((tab) => tab.id === DIFF_TAB_ID)
        const nextTabs: DockTab[] = hasDiffTab
          ? session.tabs
          : [
              ...session.tabs,
              {
                kind: 'diff',
                id: DIFF_TAB_ID,
                path,
                title: 'Review',
              },
            ]
        return {
          ...session,
          tabs: nextTabs,
          activeTabId: DIFF_TAB_ID,
          selectedDiffPath: path ?? session.selectedDiffPath,
        }
      }),
    }))

    await get().refreshChanges(sessionId)
    const session = getSessionState(get().bySession, sessionId)
    const targetPath =
      path ??
      session.selectedDiffPath ??
      session.changes?.files[0]?.path ??
      null
    if (targetPath) {
      await get().selectDiffFile(sessionId, targetPath, true)
    }
  },

  async selectDiffFile(sessionId, path, force = false) {
    set((state) => ({
      bySession: updateSessionState(state.bySession, sessionId, (session) => ({
        ...session,
        selectedDiffPath: path,
      })),
    }))
    await get().loadFileDiff(sessionId, path, force)
  },

  async loadFileDiff(sessionId, path, force = false) {
    const existing = getSessionState(get().bySession, sessionId).diffsByPath[
      path
    ]
    if (!force && existing && (existing.loading || existing.diff != null)) {
      return
    }
    const reqKey = diffRequestKey(sessionId, path)
    diffRequestAbort.get(reqKey)?.abort()
    const controller = new AbortController()
    diffRequestAbort.set(reqKey, controller)
    const seq = (diffRequestSeq.get(reqKey) ?? 0) + 1
    diffRequestSeq.set(reqKey, seq)

    set((state) => ({
      bySession: updateSessionState(state.bySession, sessionId, (session) => ({
        ...session,
        diffsByPath: {
          ...session.diffsByPath,
          [path]: {
            path,
            diff: session.diffsByPath[path]?.diff ?? null,
            loading: true,
            error: null,
          },
        },
      })),
    }))

    try {
      const diff = await api.getWorkspaceFileDiff(
        sessionId,
        path,
        controller.signal
      )
      if (diffRequestSeq.get(reqKey) !== seq) return
      diffRequestAbort.delete(reqKey)
      set((state) => ({
        bySession: updateSessionState(
          state.bySession,
          sessionId,
          (session) => ({
            ...session,
            diffsByPath: {
              ...session.diffsByPath,
              [path]: {
                path,
                diff,
                loading: false,
                error: null,
              },
            },
          })
        ),
      }))
    } catch (error) {
      if (isAbortError(error) || diffRequestSeq.get(reqKey) !== seq) return
      diffRequestAbort.delete(reqKey)
      const message = error instanceof Error ? error.message : String(error)
      set((state) => ({
        bySession: updateSessionState(
          state.bySession,
          sessionId,
          (session) => ({
            ...session,
            diffsByPath: {
              ...session.diffsByPath,
              [path]: {
                path,
                diff: null,
                loading: false,
                error: message,
              },
            },
          })
        ),
      }))
    }
  },

  openExtensionDockTab(sessionId, extensionId, viewId, title, icon) {
    const id = extensionTabId(extensionId, viewId)
    useNavigationStore.getState().setDockOpen(true)
    set((state) => ({
      bySession: updateSessionState(state.bySession, sessionId, (session) => {
        const exists = session.tabs.some((tab) => tab.id === id)
        const nextTabs: DockTab[] = exists
          ? session.tabs
          : [
              ...session.tabs,
              {
                kind: 'extension',
                id,
                extensionId,
                viewId,
                title,
                icon,
              },
            ]
        return {
          ...session,
          tabs: nextTabs,
          activeTabId: id,
        }
      }),
    }))
  },

  selectTab(sessionId, tabId) {
    set((state) => ({
      bySession: updateSessionState(state.bySession, sessionId, (session) => ({
        ...session,
        activeTabId: tabId,
      })),
    }))
  },

  openLauncher(sessionId) {
    useNavigationStore.getState().setDockOpen(true)
    set((state) => ({
      bySession: updateSessionState(state.bySession, sessionId, (session) => ({
        ...session,
        activeTabId: null,
      })),
    }))
  },

  closeTab(sessionId, tabId) {
    set((state) => ({
      bySession: updateSessionState(state.bySession, sessionId, (session) => {
        const index = session.tabs.findIndex((tab) => tab.id === tabId)
        if (index < 0) return session
        const nextTabs = session.tabs.filter((tab) => tab.id !== tabId)
        let nextActive = session.activeTabId
        if (session.activeTabId === tabId) {
          nextActive =
            nextTabs[Math.min(index, nextTabs.length - 1)]?.id ?? null
        }
        return {
          ...session,
          tabs: nextTabs,
          activeTabId: nextActive,
        }
      }),
    }))
  },

  async refreshChanges(sessionId) {
    changesRequestAbort.get(sessionId)?.abort()
    const controller = new AbortController()
    changesRequestAbort.set(sessionId, controller)
    const seq = (changesRequestSeq.get(sessionId) ?? 0) + 1
    changesRequestSeq.set(sessionId, seq)

    set((state) => ({
      bySession: updateSessionState(state.bySession, sessionId, (session) => ({
        ...session,
        changesLoading: true,
        changesError: null,
      })),
    }))

    try {
      const changes = await api.getWorkspaceChanges(
        sessionId,
        controller.signal
      )
      if (changesRequestSeq.get(sessionId) !== seq) return
      changesRequestAbort.delete(sessionId)
      set((state) => ({
        bySession: updateSessionState(state.bySession, sessionId, (session) => {
          const validSelected =
            session.selectedDiffPath &&
            changes.files.some((f) => f.path === session.selectedDiffPath)
              ? session.selectedDiffPath
              : (changes.files[0]?.path ?? null)
          return {
            ...session,
            changes,
            changesLoading: false,
            changesError: null,
            selectedDiffPath: validSelected,
          }
        }),
      }))
    } catch (error) {
      if (isAbortError(error) || changesRequestSeq.get(sessionId) !== seq) {
        return
      }
      changesRequestAbort.delete(sessionId)
      const message = error instanceof Error ? error.message : String(error)
      set((state) => ({
        bySession: updateSessionState(
          state.bySession,
          sessionId,
          (session) => ({
            ...session,
            changesLoading: false,
            changesError: message,
          })
        ),
      }))
    }
  },

  scheduleWorkspaceRefresh(sessionId) {
    const existingTimer = changesRefreshTimers.get(sessionId)
    if (existingTimer != null) {
      window.clearTimeout(existingTimer)
    }
    const timer = window.setTimeout(() => {
      changesRefreshTimers.delete(sessionId)
      void get().refreshChanges(sessionId)

      if (!useNavigationStore.getState().dockOpen) return

      const session = getSessionState(get().bySession, sessionId)
      const activeTab = session.tabs.find((t) => t.id === session.activeTabId)
      if (!activeTab) return

      if (activeTab.kind === 'diff' && session.selectedDiffPath) {
        void get().loadFileDiff(sessionId, session.selectedDiffPath, true)
        return
      }

      // Only sync the currently visible file tab to avoid an N-request fan-out across background tabs.
      if (activeTab.kind === 'file') {
        const doc = session.filesByPath[activeTab.path]
        if (!doc || doc.loading || doc.saving) return
        if (!activeTab.dirty) {
          void get().reloadFile(sessionId, activeTab.path)
        } else {
          void api
            .readWorkspaceFile(sessionId, activeTab.path)
            .then((latest) => {
              if (latest.etag && latest.etag !== doc.etag) {
                set((state) => ({
                  bySession: updateSessionState(
                    state.bySession,
                    sessionId,
                    (s) => {
                      const cur = s.filesByPath[activeTab.path]
                      if (!cur) return s
                      return {
                        ...s,
                        filesByPath: {
                          ...s.filesByPath,
                          [activeTab.path]: {
                            ...cur,
                            externalModified: true,
                            conflictEtag: latest.etag,
                          },
                        },
                      }
                    }
                  ),
                }))
              }
            })
            .catch(() => {})
        }
      }
    }, 320)
    changesRefreshTimers.set(sessionId, timer)
  },

  disposeSessionWorkspace(sessionId) {
    const timer = changesRefreshTimers.get(sessionId)
    if (timer != null) {
      window.clearTimeout(timer)
      changesRefreshTimers.delete(sessionId)
    }
    changesRequestAbort.get(sessionId)?.abort()
    changesRequestAbort.delete(sessionId)
    changesRequestSeq.delete(sessionId)
    const keyPrefix = `${sessionId}\0`
    for (const [key, controller] of diffRequestAbort.entries()) {
      if (key.startsWith(keyPrefix)) {
        controller.abort()
        diffRequestAbort.delete(key)
        diffRequestSeq.delete(key)
      }
    }
    set((state) => {
      if (!(sessionId in state.bySession)) return state
      const nextBySession = { ...state.bySession }
      delete nextBySession[sessionId]
      return { bySession: nextBySession }
    })
  },
}))
