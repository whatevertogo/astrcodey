import { create } from 'zustand'
import * as api from '../services/api'
import type {
  WorkspaceChangesResponseDto,
  WorkspaceFileDiffResponseDto,
} from '../services/generated'
import { errorMessage } from '../lib/utils'
import { basenameOf } from '../lib/workspacePaths'
import { useNavigationStore } from './navigation'

export const WORKSPACE_CHANGE_STATUS_BADGE: Readonly<
  Record<string, { label: string; color: string }>
> = {
  added: { label: 'A', color: 'text-success' },
  untracked: { label: 'U', color: 'text-success' },
  modified: { label: 'M', color: 'text-warning' },
  deleted: { label: 'D', color: 'text-danger' },
  renamed: { label: 'R', color: 'text-link' },
}

export type DockTab =
  | {
      kind: 'file'
      id: string
      path: string
      title: string
      lineStart?: number
      lineEnd?: number
      dirty?: boolean
    }
  | {
      kind: 'diff'
      id: string
      path?: string
      title: string
    }
  | {
      kind: 'extension'
      id: string
      extensionId: string
      viewId: string
      title: string
      icon?: string | null
    }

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
  externalRevision: number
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

const EMPTY_TABS: readonly DockTab[] = EMPTY_SESSION_WORKSPACE.tabs
const EMPTY_DIFFS: Readonly<Record<string, WorkspaceDiffDoc>> =
  EMPTY_SESSION_WORKSPACE.diffsByPath
const DIFF_TAB_ID = 'diff:review'

class KeyedRequestGate {
  private readonly controllers = new Map<string, AbortController>()
  private readonly sequences = new Map<string, number>()

  begin(key: string): { signal: AbortSignal; seq: number } {
    this.controllers.get(key)?.abort()
    const controller = new AbortController()
    this.controllers.set(key, controller)
    const seq = (this.sequences.get(key) ?? 0) + 1
    this.sequences.set(key, seq)
    return { signal: controller.signal, seq }
  }

  isCurrent(key: string, seq: number): boolean {
    return this.sequences.get(key) === seq
  }

  finish(key: string, seq: number): void {
    if (this.sequences.get(key) === seq) {
      this.controllers.delete(key)
    }
  }

  abort(key: string): void {
    this.controllers.get(key)?.abort()
    this.controllers.delete(key)
    this.sequences.delete(key)
  }

  abortByPrefix(prefix: string): void {
    for (const [key, controller] of this.controllers.entries()) {
      if (key.startsWith(prefix)) {
        controller.abort()
        this.controllers.delete(key)
      }
    }
    for (const key of this.sequences.keys()) {
      if (key.startsWith(prefix)) {
        this.sequences.delete(key)
      }
    }
  }
}

let revealNonceCounter = 0
let fileExternalRevisionCounter = 0
const changesRefreshTimers = new Map<string, number>()
const changesRequests = new KeyedRequestGate()
const diffRequests = new KeyedRequestGate()
const fileRequests = new KeyedRequestGate()
const fileProbeRequests = new KeyedRequestGate()

function sessionPathKey(sessionId: string, path: string): string {
  return `${sessionId}\0${path}`
}

function isAbortError(error: unknown): boolean {
  return error instanceof DOMException && error.name === 'AbortError'
}

function fileTabId(path: string): string {
  return `file:${path}`
}

function extensionTabId(extensionId: string, viewId: string): string {
  return `ext:${extensionId}:${viewId}`
}

function getSessionState(
  bySession: Record<string, SessionWorkspaceState>,
  sessionId: string
): SessionWorkspaceState {
  return bySession[sessionId] ?? EMPTY_SESSION_WORKSPACE
}

function createLoadingFileDoc(
  path: string,
  revealRange?: WorkspaceRevealRange
): WorkspaceFileDoc {
  return {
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
    externalRevision: 0,
    revealRange,
  }
}

function setFileTabDirty(
  tabs: DockTab[],
  tabId: string,
  dirty: boolean
): DockTab[] {
  const changed = tabs.some(
    (tab) =>
      tab.id === tabId && tab.kind === 'file' && Boolean(tab.dirty) !== dirty
  )
  if (!changed) return tabs
  return tabs.map((tab) =>
    tab.id === tabId && tab.kind === 'file' ? { ...tab, dirty } : tab
  )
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

export const useWorkspaceStore = create<WorkspaceStoreState>((set, get) => {
  const mutateSession = (
    sessionId: string,
    updater: (current: SessionWorkspaceState) => SessionWorkspaceState
  ) => {
    set((state) => {
      const current = getSessionState(state.bySession, sessionId)
      const next = updater(current)
      if (next === current) return state
      return { bySession: { ...state.bySession, [sessionId]: next } }
    })
  }

  const mutateExistingSession = (
    sessionId: string,
    updater: (current: SessionWorkspaceState) => SessionWorkspaceState
  ) => {
    set((state) => {
      const current = state.bySession[sessionId]
      if (!current) return state
      const next = updater(current)
      if (next === current) return state
      return { bySession: { ...state.bySession, [sessionId]: next } }
    })
  }

  const patchFileDoc = (
    sessionId: string,
    path: string,
    updater: (doc: WorkspaceFileDoc) => WorkspaceFileDoc
  ) => {
    mutateExistingSession(sessionId, (session) => {
      const existing = session.filesByPath[path]
      if (!existing) return session
      const next = updater(existing)
      if (next === existing) return session
      return {
        ...session,
        filesByPath: { ...session.filesByPath, [path]: next },
      }
    })
  }

  const setDiffDoc = (
    sessionId: string,
    path: string,
    doc: WorkspaceDiffDoc,
    onlyIfExisting = false
  ) => {
    const apply = onlyIfExisting ? mutateExistingSession : mutateSession
    apply(sessionId, (session) => ({
      ...session,
      diffsByPath: { ...session.diffsByPath, [path]: doc },
    }))
  }

  return {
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

      const existingDoc = getSessionState(get().bySession, sessionId)
        .filesByPath[path]
      const shouldFetch =
        !existingDoc || (!existingDoc.loading && Boolean(existingDoc.error))

      mutateSession(sessionId, (session) => {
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
          : createLoadingFileDoc(path, revealRange)
        return {
          ...session,
          tabs: nextTabs,
          activeTabId: tabId,
          filesByPath: { ...session.filesByPath, [path]: nextDoc },
        }
      })

      if (shouldFetch) {
        await get().reloadFile(sessionId, path)
      }
    },

    async reloadFile(sessionId, path) {
      const tabId = fileTabId(path)
      const reqKey = sessionPathKey(sessionId, path)
      fileProbeRequests.abort(reqKey)
      const { signal, seq } = fileRequests.begin(reqKey)

      mutateSession(sessionId, (session) => {
        const existing = session.filesByPath[path]
        return {
          ...session,
          filesByPath: {
            ...session.filesByPath,
            [path]: existing
              ? { ...existing, loading: true, error: null }
              : createLoadingFileDoc(path),
          },
        }
      })

      try {
        const response = await api.readWorkspaceFile(sessionId, path, signal)
        if (!fileRequests.isCurrent(reqKey, seq)) return
        fileRequests.finish(reqKey, seq)
        if (!(sessionId in get().bySession)) return
        const nextRevision = ++fileExternalRevisionCounter
        mutateExistingSession(sessionId, (session) => ({
          ...session,
          tabs: setFileTabDirty(session.tabs, tabId, false),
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
              externalRevision: nextRevision,
              revealRange: session.filesByPath[path]?.revealRange,
            },
          },
        }))
      } catch (error) {
        if (isAbortError(error) || !fileRequests.isCurrent(reqKey, seq)) return
        fileRequests.finish(reqKey, seq)
        patchFileDoc(sessionId, path, (doc) => ({
          ...doc,
          loading: false,
          error: errorMessage(error),
        }))
      }
    },

    updateDraft(sessionId, path, content) {
      const tabId = fileTabId(path)
      fileRequests.abort(sessionPathKey(sessionId, path))
      mutateExistingSession(sessionId, (session) => {
        const existing = session.filesByPath[path]
        if (!existing || existing.content === content) return session
        const dirty = content !== existing.savedContent
        return {
          ...session,
          tabs: setFileTabDirty(session.tabs, tabId, dirty),
          filesByPath: {
            ...session.filesByPath,
            [path]: { ...existing, content },
          },
        }
      })
    },

    async saveFile(sessionId, path, force = false) {
      const current = getSessionState(get().bySession, sessionId).filesByPath[
        path
      ]
      if (!current || current.saving || current.isBinary || current.truncated) {
        return false
      }
      const tabId = fileTabId(path)
      const reqKey = sessionPathKey(sessionId, path)
      fileRequests.abort(reqKey)
      fileProbeRequests.abort(reqKey)
      patchFileDoc(sessionId, path, (doc) => ({
        ...doc,
        saving: true,
        error: null,
      }))

      try {
        const saved = await api.writeWorkspaceFile(sessionId, {
          path,
          content: current.content,
          expectedEtag: force ? undefined : current.etag || undefined,
        })
        if (!(sessionId in get().bySession)) return false
        mutateExistingSession(sessionId, (session) => {
          const doc = session.filesByPath[path]
          if (!doc) return session
          const stillDirty = doc.content !== current.content
          return {
            ...session,
            tabs: setFileTabDirty(session.tabs, tabId, stillDirty),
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
        })
        void get().refreshChanges(sessionId)
        return true
      } catch (error) {
        if (error instanceof api.WorkspaceConflictError) {
          patchFileDoc(sessionId, path, (doc) => ({
            ...doc,
            saving: false,
            externalModified: true,
            conflictEtag: error.currentEtag ?? null,
            error: null,
          }))
          return false
        }
        patchFileDoc(sessionId, path, (doc) => ({
          ...doc,
          saving: false,
          error: errorMessage(error),
        }))
        return false
      }
    },

    async openDiff(sessionId, path) {
      useNavigationStore.getState().setDockOpen(true)
      mutateSession(sessionId, (session) => {
        const hasDiffTab = session.tabs.some((tab) => tab.id === DIFF_TAB_ID)
        const nextTabs: DockTab[] = hasDiffTab
          ? session.tabs
          : [
              ...session.tabs,
              { kind: 'diff', id: DIFF_TAB_ID, path, title: 'Review' },
            ]
        return {
          ...session,
          tabs: nextTabs,
          activeTabId: DIFF_TAB_ID,
          selectedDiffPath: path ?? session.selectedDiffPath,
        }
      })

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
      mutateSession(sessionId, (session) => ({
        ...session,
        selectedDiffPath: path,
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
      const reqKey = sessionPathKey(sessionId, path)
      const { signal, seq } = diffRequests.begin(reqKey)

      setDiffDoc(sessionId, path, {
        path,
        diff: existing?.diff ?? null,
        loading: true,
        error: null,
      })

      try {
        const diff = await api.getWorkspaceFileDiff(sessionId, path, signal)
        if (!diffRequests.isCurrent(reqKey, seq)) return
        diffRequests.finish(reqKey, seq)
        setDiffDoc(
          sessionId,
          path,
          {
            path,
            diff,
            loading: false,
            error: null,
          },
          true
        )
      } catch (error) {
        if (isAbortError(error) || !diffRequests.isCurrent(reqKey, seq)) return
        diffRequests.finish(reqKey, seq)
        setDiffDoc(
          sessionId,
          path,
          {
            path,
            diff: null,
            loading: false,
            error: errorMessage(error),
          },
          true
        )
      }
    },

    openExtensionDockTab(sessionId, extensionId, viewId, title, icon) {
      const id = extensionTabId(extensionId, viewId)
      useNavigationStore.getState().setDockOpen(true)
      mutateSession(sessionId, (session) => {
        const exists = session.tabs.some((tab) => tab.id === id)
        const nextTabs: DockTab[] = exists
          ? session.tabs
          : [
              ...session.tabs,
              { kind: 'extension', id, extensionId, viewId, title, icon },
            ]
        return { ...session, tabs: nextTabs, activeTabId: id }
      })
    },

    selectTab(sessionId, tabId) {
      mutateSession(sessionId, (session) => ({
        ...session,
        activeTabId: tabId,
      }))
    },

    openLauncher(sessionId) {
      useNavigationStore.getState().setDockOpen(true)
      mutateSession(sessionId, (session) => ({ ...session, activeTabId: null }))
    },

    closeTab(sessionId, tabId) {
      const existingSession = get().bySession[sessionId]
      const closingTab = existingSession?.tabs.find((tab) => tab.id === tabId)
      if (!closingTab) return

      if (closingTab.kind === 'file') {
        const reqKey = sessionPathKey(sessionId, closingTab.path)
        fileRequests.abort(reqKey)
        fileProbeRequests.abort(reqKey)
      } else if (closingTab.kind === 'diff') {
        diffRequests.abortByPrefix(`${sessionId}\0`)
      }

      mutateExistingSession(sessionId, (session) => {
        const index = session.tabs.findIndex((tab) => tab.id === tabId)
        if (index < 0) return session
        const removed = session.tabs[index]
        const nextTabs = session.tabs.filter((tab) => tab.id !== tabId)
        const nextActive =
          session.activeTabId === tabId
            ? (nextTabs[Math.min(index, nextTabs.length - 1)]?.id ?? null)
            : session.activeTabId

        let nextFilesByPath = session.filesByPath
        let nextDiffsByPath = session.diffsByPath
        let nextSelectedDiffPath = session.selectedDiffPath

        if (
          removed.kind === 'file' &&
          !nextTabs.some(
            (tab) => tab.kind === 'file' && tab.path === removed.path
          ) &&
          removed.path in session.filesByPath
        ) {
          nextFilesByPath = { ...session.filesByPath }
          delete nextFilesByPath[removed.path]
        } else if (
          removed.kind === 'diff' &&
          !nextTabs.some((tab) => tab.kind === 'diff')
        ) {
          nextDiffsByPath = {}
          nextSelectedDiffPath = null
        }

        return {
          ...session,
          tabs: nextTabs,
          activeTabId: nextActive,
          filesByPath: nextFilesByPath,
          diffsByPath: nextDiffsByPath,
          selectedDiffPath: nextSelectedDiffPath,
        }
      })
    },

    async refreshChanges(sessionId) {
      const { signal, seq } = changesRequests.begin(sessionId)

      mutateSession(sessionId, (session) => ({
        ...session,
        changesLoading: true,
        changesError: null,
      }))

      try {
        const changes = await api.getWorkspaceChanges(sessionId, signal)
        if (!changesRequests.isCurrent(sessionId, seq)) return
        changesRequests.finish(sessionId, seq)
        mutateExistingSession(sessionId, (session) => {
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
        })
      } catch (error) {
        if (isAbortError(error) || !changesRequests.isCurrent(sessionId, seq)) {
          return
        }
        changesRequests.finish(sessionId, seq)
        mutateExistingSession(sessionId, (session) => ({
          ...session,
          changesLoading: false,
          changesError: errorMessage(error),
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

        const session = get().bySession[sessionId]
        if (!session) return
        const activeTab = session.tabs.find((t) => t.id === session.activeTabId)
        if (!activeTab) return

        if (activeTab.kind === 'diff' && session.selectedDiffPath) {
          void get().loadFileDiff(sessionId, session.selectedDiffPath, true)
          return
        }

        // Only sync the currently visible file tab to avoid an N-request fan-out across background tabs.
        if (activeTab.kind === 'file') {
          const targetPath = activeTab.path
          const doc = session.filesByPath[targetPath]
          if (!doc || doc.loading || doc.saving) return
          if (!activeTab.dirty) {
            void get().reloadFile(sessionId, targetPath)
          } else {
            const reqKey = sessionPathKey(sessionId, targetPath)
            const { signal, seq } = fileProbeRequests.begin(reqKey)
            void api
              .readWorkspaceFile(sessionId, targetPath, signal)
              .then((latest) => {
                if (!fileProbeRequests.isCurrent(reqKey, seq)) return
                fileProbeRequests.finish(reqKey, seq)
                const latestSession = get().bySession[sessionId]
                if (!latestSession) return
                const latestTab = latestSession.tabs.find(
                  (tab) => tab.kind === 'file' && tab.path === targetPath
                )
                const latestDoc = latestSession.filesByPath[targetPath]
                if (
                  !latestTab ||
                  latestTab.kind !== 'file' ||
                  !latestTab.dirty ||
                  !latestDoc ||
                  latestDoc.loading ||
                  latestDoc.saving
                ) {
                  return
                }
                if (latest.etag && latest.etag !== latestDoc.etag) {
                  patchFileDoc(sessionId, targetPath, (cur) =>
                    cur.loading || cur.saving || cur.etag === latest.etag
                      ? cur
                      : {
                          ...cur,
                          externalModified: true,
                          conflictEtag: latest.etag,
                        }
                  )
                }
              })
              .catch(() => {
                fileProbeRequests.finish(reqKey, seq)
              })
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
      changesRequests.abort(sessionId)
      diffRequests.abortByPrefix(`${sessionId}\0`)
      fileRequests.abortByPrefix(`${sessionId}\0`)
      fileProbeRequests.abortByPrefix(`${sessionId}\0`)
      set((state) => {
        if (!(sessionId in state.bySession)) return state
        const nextBySession = { ...state.bySession }
        delete nextBySession[sessionId]
        return { bySession: nextBySession }
      })
    },
  }
})
